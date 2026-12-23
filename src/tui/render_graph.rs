//! Rendering for the 2D box-and-arrow graph canvas (both inside a tall drawer and in the
//! full-screen `Space G` overlay) and the right-click context menu.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use unicode_width::UnicodeWidthChar;

use super::render::{clip, draw_drawer_graph_tree, entry_route_selector_spans, pane_block, spinner};
use super::scrollbar::{ScrollbarId, ScrollbarMetrics, draw_scrollbar};
use crate::graph::layout::{CanvasLayout, CellStyle, WIDE_CONT};
use crate::graph::model::GraphKind;
use crate::text;
use crate::tui::app::context_menu::{
    ContextMenuState, MenuEntry, compute_menu_rect, compute_submenu_rect, has_toggle_column,
};
use crate::tui::app::{App, GraphViewMode, HitTarget, Region, Tab};
use crate::tui::theme::Theme;

/// Formats the compact `[x/W, y/H]` pan indicator (plus focus index and omitted count).
pub(super) fn canvas_indicator(
    lay: &CanvasLayout,
    pan: (usize, usize),
    view: (u16, u16),
    focus: Option<usize>,
) -> String {
    let max_x = lay.width.saturating_sub(view.0 as usize);
    let max_y = lay.height.saturating_sub(view.1 as usize);
    let mut parts = Vec::new();
    if let Some(fid) = focus
        && let Some(pos) = lay.boxes.iter().position(|b| b.node_id == fid)
    {
        parts.push(format!("{}/{}", pos + 1, lay.boxes.len()));
    } else if !lay.boxes.is_empty() {
        parts.push(format!("{} nodes", lay.boxes.len()));
    }
    if lay.omitted_nodes > 0 {
        parts.push(format!("+{} omitted", lay.omitted_nodes));
    }
    parts.push(format!("[{}/{}, {}/{}]", pan.0.min(max_x), max_x, pan.1.min(max_y), max_y));
    parts.join(" · ")
}

/// Draws the 2D canvas inside `inner` (used both by the full-screen overlay and by a tall
/// drawer with height `>= DRAWER_CANVAS_MIN_HEIGHT`).
pub(super) fn draw_graph_canvas_inner(
    f: &mut Frame,
    app: &mut App,
    tab: Tab,
    inner: Rect,
    full_screen: bool,
    hits: &mut Vec<Region>,
) {
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let [status_rect, body_rect] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(inner);
    let width = status_rect.width as usize;

    {
        let pane = app.drawer.graph_mut(tab);
        pane.canvas_view = (body_rect.width, body_rect.height);
        if pane.graph.is_some() && pane.canvas.is_none() {
            pane.rebuild_canvas();
        }
        if pane.canvas_auto_center {
            pane.center_on_focus();
        } else {
            pane.clamp_pan();
        }
    }

    let t = &app.theme;
    let pane = app.drawer.graph(tab);
    let status = if pane.busy {
        format!("{} {}", spinner(), pane.busy_label.unwrap_or("building graph…"))
    } else if let Some(e) = &pane.error {
        format!("error: {e}")
    } else if let Some(g) = &pane.graph {
        let mode = match g.kind {
            GraphKind::CallGraph { dir } => format!("dir:{} · depth:{}", dir.label(), g.depth),
            GraphKind::Uml { detail, .. } => format!("detail:{} · depth:{}", detail.label(), g.depth),
            GraphKind::EntryPath => "static paths".into(),
        };
        let notes = if g.notes.is_empty() { String::new() } else { format!(" · {}", g.notes.join(" · ")) };
        format!("{} · {mode}{notes}", g.title)
    } else if tab == Tab::CallGraph {
        "gc builds a call graph · gp traces paths from entry points".into()
    } else {
        "gu on a type (or Space g for the file) builds a UML class diagram".into()
    };
    let right_ind = if !full_screen && let Some(lay) = &pane.canvas {
        format!("  {}", canvas_indicator(lay, pane.canvas_pan, pane.canvas_view, pane.canvas_focus))
    } else {
        String::new()
    };
    let stale_badge = if pane.stale && pane.graph.is_some() { "  [Stale · Refresh (R)]" } else { "" };
    let stale_w = text::line_width(stale_badge, 4).min(width / 3);
    let ind_w = text::line_width(&right_ind, 4).min(width.saturating_sub(stale_w) / 2);
    let route_count = if tab == Tab::CallGraph && !pane.busy { pane.entry_route_count() } else { 0 };
    let route_right_x = status_rect.x.saturating_add(status_rect.width).saturating_sub((stale_w + ind_w) as u16);
    let (route_spans, route_w) = if route_count > 0 && width >= stale_w + ind_w + 18 {
        entry_route_selector_spans(t, pane.active_route, route_count, status_rect, route_right_x, full_screen, hits)
    } else {
        (Vec::new(), 0)
    };
    let has_route = !route_spans.is_empty();
    let left_w = width.saturating_sub(ind_w + stale_w + route_w);
    let left_txt = clip(&status, left_w);
    let left_used = text::line_width(&left_txt, 4);
    let mut status_spans = vec![Span::styled(left_txt, t.dim)];
    if has_route {
        let pad = width.saturating_sub(left_used + route_w + stale_w + ind_w);
        if pad > 0 {
            status_spans.push(Span::styled(" ".repeat(pad), t.dim));
        }
        status_spans.extend(route_spans);
    }
    if !stale_badge.is_empty() && stale_w > 0 {
        status_spans.push(Span::styled(clip(stale_badge, stale_w), t.warn));
    }
    if ind_w > 0 {
        if !has_route {
            let pad = width.saturating_sub(left_used + stale_w + ind_w);
            if pad > 0 {
                status_spans.push(Span::styled(" ".repeat(pad), t.dim));
            }
        }
        status_spans.push(Span::styled(clip(&right_ind, ind_w), t.info));
    }
    f.render_widget(Paragraph::new(Line::from(status_spans)), status_rect);

    if body_rect.width == 0 || body_rect.height == 0 {
        return;
    }
    let (pan_x, pan_y) = pane.canvas_pan;
    hits.push(Region::new(body_rect, HitTarget::GraphCanvas { tab, full_screen, pan_x, pan_y }));

    let Some(lay) = &pane.canvas else { return };
    let lay_h = lay.height;
    let buf = f.buffer_mut();
    let vw = body_rect.width as usize;
    let vh = body_rect.height as usize;
    let base_style = t.base;
    for vy in 0..vh {
        let cy = pan_y + vy;
        let row = lay.row_slice(cy);
        let sy = body_rect.y + vy as u16;
        let mut vx = 0usize;
        while vx < vw {
            let cx = pan_x + vx;
            let sx = body_rect.x + vx as u16;
            if let Some(cell) = row.get(cx) {
                if cell.ch == WIDE_CONT {
                    if let Some(dst) = buf.cell_mut((sx, sy)) {
                        dst.set_char(' ').set_style(base_style);
                    }
                    vx += 1;
                    continue;
                }
                let cw = cell.ch.width().unwrap_or(1).max(1);
                if cw == 2 && vx + 1 >= vw {
                    // Wide glyph straddles the right viewport edge; draw a space instead.
                    if let Some(dst) = buf.cell_mut((sx, sy)) {
                        dst.set_char(' ').set_style(base_style);
                    }
                    vx += 1;
                    continue;
                }
                let st = map_cell_style(t, cell.style);
                if let Some(dst) = buf.cell_mut((sx, sy)) {
                    dst.set_char(cell.ch).set_style(st);
                }
                vx += cw;
            } else {
                if let Some(dst) = buf.cell_mut((sx, sy)) {
                    dst.set_char(' ').set_style(base_style);
                }
                vx += 1;
            }
        }
    }
    // Draw live `◀` cursor-location marker one column right of the matching node box.
    if tab == Tab::CallGraph
        && let Some(here_nid) = pane.here.and_then(|orig| pane.canvas_node_for_original(orig))
        && let Some(b) = lay.box_for(here_nid)
    {
        let mx = b.x + b.width;
        let my = b.y;
        if mx >= pan_x && my >= pan_y {
            let vx = mx - pan_x;
            let vy = my - pan_y;
            if vx < vw
                && vy < vh
                && let Some(dst) = buf.cell_mut((body_rect.x + vx as u16, body_rect.y + vy as u16))
            {
                dst.set_char('◀').set_style(t.base.patch(t.matched));
            }
        }
    }
    if let Some(m) = ScrollbarMetrics::compute(app.cfg.ui.scrollbars, body_rect, lay_h, vh, pan_y) {
        let id = ScrollbarId::GraphCanvas(tab);
        draw_scrollbar(f, t, t.base, id, m, app.is_dragging_scrollbar(id), hits);
    }
}

/// Draws the full-screen `Space G` graph overlay (supports both 2D Canvas and Tree via `v`).
pub(super) fn draw_graph_canvas_overlay(f: &mut Frame, app: &mut App, area: Rect, tab: Tab, hits: &mut Vec<Region>) {
    if tab == Tab::CallGraph {
        app.sync_call_graph_here();
    }
    let main = Rect::new(area.x, area.y, area.width, area.height.saturating_sub(1));
    if main.width < 10 || main.height < 5 {
        return;
    }
    f.render_widget(Clear, main);
    hits.push(Region::new(main, HitTarget::GraphCanvasFrame));

    // Pre-update canvas view & auto-center so the top-right `[x/W, y/H]` indicator matches
    // the exact pan coordinates rendered on this frame.
    let inner_w = main.width.saturating_sub(2);
    let inner_h = main.height.saturating_sub(3);
    let mode = {
        let pane = app.drawer.graph_mut(tab);
        pane.canvas_view = (inner_w, inner_h);
        if pane.view_mode == GraphViewMode::Canvas {
            if pane.graph.is_some() && pane.canvas.is_none() {
                pane.rebuild_canvas();
            }
            if pane.canvas_auto_center {
                pane.center_on_focus();
            } else {
                pane.clamp_pan();
            }
        }
        pane.view_mode
    };

    let t = &app.theme;
    let pane = app.drawer.graph(tab);
    let kind_label = if tab == Tab::Uml { "UML" } else { "Call Graph" };
    let mode_label = if mode == GraphViewMode::Canvas { "2D Canvas" } else { "Tree" };
    let right = if mode == GraphViewMode::Canvas
        && let Some(lay) = &pane.canvas
    {
        Some(Line::from(Span::styled(
            format!(" {} ", canvas_indicator(lay, pane.canvas_pan, pane.canvas_view, pane.canvas_focus)),
            t.info,
        )))
    } else {
        None
    };
    let hint_text = if pane.awaiting_yank_format {
        " yank: m:Mermaid p:PlantUML d:DOT u:Unicode Esc:cancel "
    } else if tab == Tab::CallGraph && pane.is_entry_path() {
        if mode == GraphViewMode::Canvas {
            " ,/.:route Tab:node hjkl/drag:pan Enter:jump o:sites v:tree R:refresh y:yank x:export Esc:close "
        } else {
            " ,/.:route j/k:move Enter:jump o:sites v:canvas R:refresh y:yank x:export Esc:close "
        }
    } else if mode == GraphViewMode::Canvas {
        match tab {
            Tab::Uml => {
                " Tab:node hjkl/drag:pan Enter:jump v:tree m:detail +/-:depth f:center o:expand y:yank x:export Esc:close "
            }
            _ => {
                " Tab:node hjkl/drag:pan Enter:jump v:tree d:dir n:noise R:refresh +/-:depth f:center o:expand Esc:close "
            }
        }
    } else {
        " j/k:move Enter:jump v:canvas d/m:mode +/-:depth f:center o:expand y:yank x:export Esc:close "
    };
    let block = pane_block(t, vec![Span::styled(format!(" {kind_label} — {mode_label} "), t.title_focus)], right, true)
        .title_bottom(Line::from(Span::styled(clip(hint_text, inner_w as usize), t.dim)));
    let inner = block.inner(main);
    f.render_widget(block, main);

    if mode == GraphViewMode::Canvas {
        draw_graph_canvas_inner(f, app, tab, inner, true, hits);
    } else {
        draw_drawer_graph_tree(f, app, tab, inner, true, hits);
    }
}

fn map_cell_style(t: &Theme, style: CellStyle) -> Style {
    match style {
        CellStyle::Empty => t.base,
        CellStyle::Edge => t.base.patch(t.border_focus.remove_modifier(Modifier::BOLD)),
        CellStyle::EdgeHeuristic => t.base.patch(t.dim),
        CellStyle::EdgeArrow => t.base.patch(t.info.remove_modifier(Modifier::BOLD)),
        CellStyle::BoxBorder => t.base.patch(t.border),
        CellStyle::BoxBorderRoot => t.base.patch(t.border_focus),
        CellStyle::BoxBorderFocus => t.base.patch(t.matched),
        CellStyle::BoxTitle => t.base.add_modifier(Modifier::BOLD),
        CellStyle::BoxTitleRoot => t.base.patch(t.info).add_modifier(Modifier::BOLD),
        CellStyle::BoxTitleFocus => t.base.patch(t.list_selected).add_modifier(Modifier::BOLD),
        CellStyle::BoxBody => t.base,
        CellStyle::BoxDim => t.base.patch(t.dim),
        CellStyle::BoxCycle => t.base.patch(t.warn),
        CellStyle::BoxWarn => t.base.patch(t.heuristic),
    }
}

/// Draws `Overlay::ContextMenu` (root popup plus optional 1-level submenu) clamped between
/// `top_reserved` (the top menu bar) and the bottom status line.
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_context_menu(
    f: &mut Frame,
    theme: &Theme,
    menu: &mut ContextMenuState,
    area: Rect,
    top_reserved: u16,
    scrollbars: bool,
    dragging_depth: Option<usize>,
    hits: &mut Vec<Region>,
) {
    let root_rect = compute_menu_rect(area, menu.anchor_x, menu.anchor_y, &menu.entries, top_reserved, scrollbars);
    menu.last_rect = root_rect;
    draw_menu_popup(
        f,
        theme,
        menu.title,
        root_rect,
        &menu.entries,
        menu.sel,
        &mut menu.scroll,
        menu.manual_scroll,
        0,
        scrollbars,
        dragging_depth == Some(0),
        hits,
    );
    if let Some(sub) = &mut menu.sub {
        sub.parent_rect = root_rect;
        let row_y = root_rect.y.saturating_add(1).saturating_add(sub.parent_idx.saturating_sub(menu.scroll) as u16);
        sub.parent_row_y = row_y;
        let sub_rect = compute_submenu_rect(area, root_rect, row_y, &sub.entries, top_reserved, scrollbars);
        sub.last_rect = sub_rect;
        draw_menu_popup(
            f,
            theme,
            &sub.title,
            sub_rect,
            &sub.entries,
            sub.sel,
            &mut sub.scroll,
            sub.manual_scroll,
            1,
            scrollbars,
            dragging_depth == Some(1),
            hits,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_menu_popup(
    f: &mut Frame,
    theme: &Theme,
    title: &str,
    rect: Rect,
    entries: &[MenuEntry],
    sel: usize,
    scroll: &mut usize,
    manual_scroll: bool,
    depth: usize,
    scrollbars: bool,
    sb_active: bool,
    hits: &mut Vec<Region>,
) {
    if rect.width < 4 || rect.height < 3 {
        return;
    }
    f.render_widget(Clear, rect);
    hits.push(Region::new(rect, HitTarget::ContextMenuFrame));
    let block = pane_block(
        theme,
        vec![Span::styled(format!(" {} ", text::sanitize_inline(title)), theme.title_focus)],
        None,
        true,
    )
    .style(theme.popup);
    let inner = block.inner(rect);
    f.render_widget(block, rect);
    let vh = inner.height as usize;
    if vh == 0 || inner.width == 0 {
        return;
    }
    if !manual_scroll {
        if sel < *scroll {
            *scroll = sel;
        } else if sel >= *scroll + vh {
            *scroll = sel + 1 - vh;
        }
    }
    *scroll = (*scroll).min(entries.len().saturating_sub(vh));
    hits.push(Region::new(inner, HitTarget::ContextMenuList { depth, first: *scroll }));

    let sb = ScrollbarMetrics::compute(scrollbars, inner, entries.len(), vh, *scroll);
    let iw = (inner.width as usize).saturating_sub(usize::from(sb.is_some()));
    if iw == 0 {
        return;
    }

    let show_checks = has_toggle_column(entries);
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(vh);
    for (idx, entry) in entries.iter().enumerate().skip(*scroll).take(vh) {
        match entry {
            MenuEntry::Separator => {
                lines.push(Line::from(Span::styled("─".repeat(iw), theme.dim)));
            }
            MenuEntry::Item { label, shortcut, enabled, checked, .. } => {
                let selected = idx == sel && *enabled;
                let st = if selected {
                    theme.popup.patch(theme.list_selected)
                } else if !*enabled {
                    theme.popup.patch(theme.dim)
                } else {
                    theme.popup
                };
                let sc_style = if selected { st } else { theme.popup.patch(theme.dim) };
                let prefix = if show_checks { if *checked == Some(true) { "✓ " } else { "  " } } else { "" };
                let pw = text::line_width(prefix, 4);
                let sc_w = if shortcut.is_empty() { 0 } else { text::line_width(shortcut, 4) + 2 };
                let avail_label = iw.saturating_sub(pw + sc_w + 2);
                let clipped = clip(label, avail_label);
                let lw = pw + text::line_width(&clipped, 4);
                let gap =
                    iw.saturating_sub(1 + lw + if shortcut.is_empty() { 0 } else { text::line_width(shortcut, 4) } + 1);
                let mut spans = vec![Span::styled(format!(" {prefix}{clipped}"), st)];
                if gap > 0 {
                    spans.push(Span::styled(" ".repeat(gap), st));
                }
                if !shortcut.is_empty() && iw > lw + 2 {
                    spans.push(Span::styled(format!("{shortcut} "), sc_style));
                } else if 1 + lw + gap < iw {
                    spans.push(Span::styled(" ", st));
                }
                lines.push(Line::from(spans));
            }
            MenuEntry::Submenu { label, enabled, .. } => {
                let selected = idx == sel && *enabled;
                let st = if selected {
                    theme.popup.patch(theme.list_selected)
                } else if !*enabled {
                    theme.popup.patch(theme.dim)
                } else {
                    theme.popup
                };
                let arrow_style = if selected { st } else { theme.popup.patch(theme.dim) };
                let prefix = if show_checks { "  " } else { "" };
                let pw = text::line_width(prefix, 4);
                let avail_label = iw.saturating_sub(pw + 5);
                let clipped = clip(label, avail_label);
                let lw = pw + text::line_width(&clipped, 4);
                let gap = iw.saturating_sub(1 + lw + 2);
                let mut spans = vec![Span::styled(format!(" {prefix}{clipped}"), st)];
                if gap > 0 {
                    spans.push(Span::styled(" ".repeat(gap), st));
                }
                if iw > lw + 2 {
                    spans.push(Span::styled("▸ ", arrow_style));
                }
                lines.push(Line::from(spans));
            }
        }
    }
    let text_area = Rect::new(inner.x, inner.y, iw as u16, inner.height);
    f.render_widget(Paragraph::new(lines), text_area);
    if let Some(m) = sb {
        draw_scrollbar(f, theme, theme.popup, ScrollbarId::ContextMenu { depth }, m, sb_active, hits);
    }
}
