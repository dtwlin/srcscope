//! Rendering: layout, code view, side panes, overlays, and the status bar.

use std::time::Instant;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};

use crate::git::{self, BLAME_GUTTER_WIDTH};
use crate::graph::model::{GraphKind, RowKind};
use crate::index::search::RefKind;
use crate::index::walker::Phase;
use crate::model::{LanguageId, SymbolKind};
use crate::nav::buffer::SourceBuffer;
use crate::syntax::highlight::{self, HlSpan};
use crate::text;
use crate::tui::app::ai::AI_SIDE_MIN_TOTAL_WIDTH;
use crate::tui::app::{
    App, Edge, Focus, HitTarget, HlCache, Level, MenuBarItem, Overlay, PickerKind, PreviewFile, PromptKind, Region,
    SideTab, SyntaxInfo, Tab, WHICH_KEY_DELAY, preview_window,
};
use crate::tui::keys::{BINDINGS, Category};
use crate::tui::markdown;
use crate::tui::scrollbar::{ScrollbarId, ScrollbarMetrics, draw_scrollbar};
use crate::tui::theme::{THEME_PICKER_WIDTH, Theme};
use crate::tui::view::{self, Cursor};

/// Screen regions for one frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Panes {
    pub menubar: Option<Rect>,
    pub sidebar: Option<Rect>,
    pub code: Rect,
    pub preview: Option<Rect>,
    pub drawer: Option<Rect>,
    pub drawer_preview: Option<Rect>,
    pub ai: Option<Rect>,
    pub status: Rect,
}

pub const MIN_WIDTH: u16 = 40;
pub const MIN_HEIGHT: u16 = 12;
const MIN_CODE_WIDTH: u16 = 50;
const MIN_AI_WIDTH: u16 = 36;
const MIN_CODE_HEIGHT: u16 = 12;

/// Computes pane rectangles, protecting a minimum code viewport.
pub fn compute_layout(area: Rect, app: &App) -> Panes {
    let (menubar, body) = if app.cfg.ui.menu_bar && area.height >= 3 {
        let [bar, rest] = Layout::vertical([Constraint::Length(1), Constraint::Min(2)]).areas(area);
        (Some(bar), rest)
    } else {
        (None, area)
    };
    let [main, status] = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(body);
    let mut p = Panes { menubar, status, code: main, ..Default::default() };
    if app.layout.zoom {
        match app.focus {
            Focus::Sidebar if app.layout.sidebar => p.sidebar = Some(main),
            Focus::Drawer if app.layout.drawer => p.drawer = Some(main),
            Focus::Ai if app.layout.ai => p.ai = Some(main),
            _ => p.code = main,
        }
        if p.sidebar.is_some() || p.drawer.is_some() || p.ai.is_some() {
            p.code = Rect::default();
        }
        return p;
    }
    let mut work = main;
    // On `>= 86` cols, `AiPanel` sits on the right; below 86 cols it docks in the bottom slot.
    let ai_bottom = app.layout.ai && main.width < AI_SIDE_MIN_TOTAL_WIDTH;
    if app.layout.ai && !ai_bottom {
        let max_ai = (((main.width as usize) * 45) / 100) as u16;
        let max_ai = max_ai.max(MIN_AI_WIDTH).min(main.width.saturating_sub(MIN_CODE_WIDTH));
        let ai_w = app.layout.ai_width.clamp(MIN_AI_WIDTH, max_ai.max(MIN_AI_WIDTH));
        if main.width >= ai_w.saturating_add(MIN_CODE_WIDTH) {
            let [l, a] = Layout::horizontal([Constraint::Min(1), Constraint::Length(ai_w)]).areas(main);
            p.ai = Some(a);
            work = l;
        }
    }
    let mut right = work;
    let side_w = app.layout.sidebar_width.min((((work.width as usize) * 2) / 5) as u16);
    if app.layout.sidebar && work.width >= side_w.saturating_add(MIN_CODE_WIDTH) {
        let [s, r] = Layout::horizontal([Constraint::Length(side_w), Constraint::Min(1)]).areas(work);
        p.sidebar = Some(s);
        right = r;
    }
    if ai_bottom {
        let desired = ((right.height as usize * 45) / 100).max(4) as u16;
        let max_h = right.height.saturating_sub(4);
        let h = desired.min(max_h);
        if h >= 4 {
            let [c, a] = Layout::vertical([Constraint::Min(4), Constraint::Length(h)]).areas(right);
            p.code = c;
            p.ai = Some(a);
        } else {
            p.code = right;
        }
        return p;
    }
    let code_min = MIN_CODE_HEIGHT.max(right.height / 2);
    let spare = right.height.saturating_sub(code_min);
    let mut bottom = 0;
    if app.layout.drawer {
        let h = app.layout.drawer_height.min(spare);
        if h >= 5 {
            bottom = h;
        }
    } else if app.layout.preview {
        let h = 9.min(spare);
        if h >= 4 {
            bottom = h;
        }
    }
    if bottom > 0 {
        let [c, b] = Layout::vertical([Constraint::Min(1), Constraint::Length(bottom)]).areas(right);
        p.code = c;
        if app.layout.drawer {
            if app.layout.preview && b.width >= 100 {
                let [l, r] = Layout::horizontal([Constraint::Percentage(55), Constraint::Percentage(45)]).areas(b);
                p.drawer = Some(l);
                p.drawer_preview = Some(r);
            } else {
                p.drawer = Some(b);
            }
        } else {
            p.preview = Some(b);
        }
    } else {
        p.code = right;
    }
    p
}

pub fn draw(f: &mut Frame, app: &mut App) {
    let area = f.area();
    app.last_width = area.width;
    app.last_height = area.height;
    // Clickable regions, in drawing order: later entries (overlays) are on top.
    let mut hits: Vec<Region> = Vec::new();
    f.render_widget(Block::default().style(app.theme.base), area);
    if area.width < MIN_WIDTH || area.height < MIN_HEIGHT {
        let msg = format!("Terminal too small (min {MIN_WIDTH}x{MIN_HEIGHT})");
        f.render_widget(Paragraph::new(msg).style(app.theme.warn), area);
        app.hits = hits;
        return;
    }
    let panes = compute_layout(area, app);
    if let Some(r) = panes.menubar {
        draw_menu_bar(f, app, r, &mut hits);
    }
    if let Some(r) = panes.sidebar {
        draw_sidebar(f, app, r, &mut hits);
    }
    if panes.code.width > 0 {
        draw_code(f, app, panes.code, &mut hits);
    }
    if let Some(r) = panes.preview {
        draw_definition_preview(f, app, r);
        hits.push(Region::new(r, HitTarget::DefinitionPreview));
    }
    if let Some(r) = panes.drawer {
        draw_drawer(f, app, r, &mut hits);
    }
    if let Some(r) = panes.drawer_preview {
        // Context-sensitive: browsing results shows the selected hit; reading code shows
        // the definition under the cursor (Space p).
        if app.focus == Focus::Drawer {
            draw_hit_preview(f, app, r);
            hits.push(Region::new(r, HitTarget::HitPreview));
        } else {
            draw_definition_preview(f, app, r);
            hits.push(Region::new(r, HitTarget::DefinitionPreview));
        }
    }
    if let Some(r) = panes.ai {
        super::render_ai::draw_ai_panel(f, app, r, &mut hits);
    }
    if !app.layout.zoom {
        push_divider_regions(&panes, &mut hits);
    }
    draw_status(f, app, panes.status, &mut hits);
    draw_which_key(f, app, panes.status);
    match &app.overlay {
        Some(Overlay::Picker(_)) => draw_picker(f, app, area, &mut hits),
        Some(Overlay::Hover(_)) => draw_hover(f, app, panes.code, &mut hits),
        Some(Overlay::Help { .. }) => draw_help(f, app, area, &mut hits),
        Some(Overlay::LspStatus { .. }) => draw_lsp_status(f, app, area, &mut hits),
        Some(Overlay::ConfirmExport(_)) => draw_confirm_export(f, app, area, &mut hits),
        Some(Overlay::ModelPicker(_)) => super::render_ai::draw_model_picker(f, app, area, &mut hits),
        Some(Overlay::ConfirmAiSend(_)) => super::render_ai::draw_confirm_ai_send(f, app, area, &mut hits),
        Some(Overlay::Settings(_)) => super::render_ai::draw_settings_modal(f, app, area, &mut hits),
        Some(Overlay::GraphCanvas(st)) => {
            let tab = st.tab;
            super::render_graph::draw_graph_canvas_overlay(f, app, area, tab, &mut hits);
        }
        Some(Overlay::ContextMenu(_)) => {
            if let Some(Overlay::ContextMenu(mut menu)) = app.overlay.take() {
                if let Some(c) = menu.prior_canvas {
                    super::render_graph::draw_graph_canvas_overlay(f, app, area, c.tab, &mut hits);
                }
                let top_reserved = if panes.menubar.is_some() && menu.prior_canvas.is_none() { 1 } else { 0 };
                let dragging_depth = if app.is_dragging_scrollbar(ScrollbarId::ContextMenu { depth: 0 }) {
                    Some(0)
                } else if app.is_dragging_scrollbar(ScrollbarId::ContextMenu { depth: 1 }) {
                    Some(1)
                } else {
                    None
                };
                super::render_graph::draw_context_menu(
                    f,
                    &app.theme,
                    &mut menu,
                    area,
                    top_reserved,
                    app.cfg.ui.scrollbars,
                    dragging_depth,
                    &mut hits,
                );
                app.overlay = Some(Overlay::ContextMenu(menu));
            }
        }
        None => {}
    }
    app.hits = hits;
}

/// Draws the quiet 1-row top menu bar (`File  Go  Search  View  Tools  Help`).
fn draw_menu_bar(f: &mut Frame, app: &App, area: Rect, hits: &mut Vec<Region>) {
    let t = &app.theme;
    let active = match &app.overlay {
        Some(Overlay::ContextMenu(m)) => m.bar,
        _ => None,
    };
    let mut spans = Vec::with_capacity(MenuBarItem::ALL.len());
    let mut x = area.x;
    for item in MenuBarItem::ALL {
        let lbl = item.label();
        let st = if active == Some(item) { t.list_selected } else { t.dim };
        spans.push(Span::styled(lbl, st));
        let w = text::line_width(lbl, 4) as u16;
        let r = Rect::new(x, area.y, w, 1).intersection(area);
        if !r.is_empty() {
            hits.push(Region::new(r, HitTarget::MenuBar(item)));
        }
        x = x.saturating_add(w);
    }
    f.render_widget(Paragraph::new(Line::from(spans)).style(t.base), area);
}

/// Records draggable pane-border seams for sidebar, drawer, and side-docked AI resizing.
///
/// Drawer's own top border is recorded inside [`draw_drawer`] *before* `push_tab_regions` so
/// drawer tab labels always take precedence over dragging; here we add the complementary
/// borders (code's bottom border above the drawer, drawer-preview's top border, and the
/// vertical seams for sidebar and side-docked AI).
fn push_divider_regions(panes: &Panes, hits: &mut Vec<Region>) {
    if let Some(s) = panes.sidebar
        && panes.code.width > 0
        && s.right() == panes.code.x
    {
        if s.height > 2 {
            hits.push(Region::new(
                Rect::new(s.right().saturating_sub(1), s.y + 1, 1, s.height - 2),
                HitTarget::Divider(Edge::Sidebar),
            ));
        }
        if panes.code.height > 2 {
            hits.push(Region::new(
                Rect::new(panes.code.x, panes.code.y + 1, 1, panes.code.height - 2),
                HitTarget::Divider(Edge::Sidebar),
            ));
        }
        if let Some(d) = panes.drawer
            && d.x == s.right()
            && d.height > 2
        {
            hits.push(Region::new(Rect::new(d.x, d.y + 1, 1, d.height - 2), HitTarget::Divider(Edge::Sidebar)));
        }
    }
    if panes.drawer.is_some() && panes.code.width > 0 && panes.code.height > 0 {
        hits.push(Region::new(
            Rect::new(panes.code.x, panes.code.bottom().saturating_sub(1), panes.code.width, 1),
            HitTarget::Divider(Edge::Drawer),
        ));
    }
    if let Some(dp) = panes.drawer_preview
        && dp.width > 0
        && dp.height > 0
    {
        hits.push(Region::new(Rect::new(dp.x, dp.y, dp.width, 1), HitTarget::Divider(Edge::Drawer)));
    }
    if let Some(a) = panes.ai
        && panes.code.width > 0
        && a.x > panes.code.x
        && a.height > 2
    {
        hits.push(Region::new(Rect::new(a.x, a.y + 1, 1, a.height - 2), HitTarget::Divider(Edge::Ai)));
        if a.x > 0 {
            hits.push(Region::new(Rect::new(a.x - 1, a.y + 1, 1, a.height - 2), HitTarget::Divider(Edge::Ai)));
        }
    }
}

// ----- shared helpers -----------------------------------------------------------------

pub(super) fn pane_block<'a>(theme: &Theme, title: Vec<Span<'a>>, right: Option<Line<'a>>, focused: bool) -> Block<'a> {
    let (border, ty) =
        if focused { (theme.border_focus, BorderType::Thick) } else { (theme.border, BorderType::Plain) };
    let mut b = Block::default()
        .borders(Borders::ALL)
        .border_type(ty)
        .border_style(border)
        .style(theme.base)
        .title(Line::from(title));
    if let Some(r) = right {
        b = b.title_top(r.right_aligned());
    }
    b
}

pub(super) fn title_style(theme: &Theme, focused: bool) -> Style {
    if focused { theme.title_focus } else { theme.title }
}

/// Regions for tab labels drawn as consecutive spans in a pane's top border, which
/// starts one cell after the corner.
fn push_tab_regions(hits: &mut Vec<Region>, area: Rect, labels: &[(String, HitTarget)]) {
    let mut x = area.x + 1;
    for (label, target) in labels {
        let w = text::line_width(label, 4) as u16;
        let r = Rect::new(x, area.y, w, 1).intersection(area);
        if !r.is_empty() {
            hits.push(Region::new(r, *target));
        }
        x = x.saturating_add(w);
    }
}

pub(super) fn spinner() -> char {
    const FRAMES: [char; 4] = ['-', '\\', '|', '/'];
    let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    FRAMES[(ms / 120 % 4) as usize]
}

pub(super) fn clip(s: &str, max: usize) -> String {
    let fits = text::line_width(s, 4) <= max;
    let limit = if fits { max } else { max.saturating_sub(1) };
    let mut out = String::new();
    let mut w = 0;
    for c in s.chars() {
        let cw = text::cells(c, w, 4);
        if w + cw > limit {
            break;
        }
        match text::special(c) {
            Some(rep) => out.push_str(&rep),
            None if c == '\t' => out.push(' '),
            None => out.push(c),
        }
        w += cw;
    }
    if !fits && max > 0 {
        out.push('…');
    }
    out
}

/// Renders one source line with syntax spans and overlays, clipped to the viewport.
/// Work is proportional to the visible columns plus the overlays that intersect them.
#[allow(clippy::too_many_arguments)]
fn styled_line(
    textline: &str,
    spans: &[HlSpan],
    theme: &Theme,
    base: Style,
    left: usize,
    width: usize,
    tab: usize,
    overlays: &[(usize, usize, Style)],
) -> Vec<Span<'static>> {
    let vis = text::visible_bytes(textline, left, width, tab);
    styled_line_vis(textline, vis, spans, theme, base, left, width, tab, overlays)
}

#[allow(clippy::too_many_arguments)]
fn styled_line_vis(
    textline: &str,
    vis: (usize, usize, usize),
    spans: &[HlSpan],
    theme: &Theme,
    base: Style,
    left: usize,
    width: usize,
    tab: usize,
    overlays: &[(usize, usize, Style)],
) -> Vec<Span<'static>> {
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut cur = String::new();
    let mut cur_style = base;
    let push = |s: &str, st: Style, out: &mut Vec<Span<'static>>, cur: &mut String, cur_style: &mut Style| {
        if st != *cur_style && !cur.is_empty() {
            out.push(Span::styled(std::mem::take(cur), *cur_style));
        }
        *cur_style = st;
        cur.push_str(s);
    };
    let (first, last, mut col) = vis;
    let overlays: Vec<(usize, usize, Style)> =
        overlays.iter().copied().filter(|&(s, e, _)| s < last && e > first).collect();
    let mut si = spans.partition_point(|sp| (sp.end as usize) <= first);
    let mut used = 0usize;
    for (off, c) in textline[first..].char_indices() {
        let b = first + off;
        if used >= width {
            break;
        }
        while si < spans.len() && (spans[si].end as usize) <= b {
            si += 1;
        }
        let mut st = base;
        if let Some(sp) = spans.get(si)
            && (sp.start as usize) <= b
        {
            st = st.patch(theme.syntax(sp.kind));
        }
        for &(s, e, o) in &overlays {
            if s <= b && b < e {
                st = st.patch(o);
            }
        }
        let w = text::cells(c, col, tab);
        let visible = (col + w).min(left.saturating_add(width)) - col.max(left);
        let shown: String = if c == '\t' || col < left {
            " ".repeat(visible)
        } else if let Some(rep) = text::special(c) {
            st = st.patch(theme.suspicious);
            rep.chars().take(visible).collect()
        } else if visible < w {
            " ".repeat(visible)
        } else {
            c.to_string()
        };
        push(&shown, st, &mut out, &mut cur, &mut cur_style);
        used += visible;
        col += w;
    }
    if !cur.is_empty() {
        out.push(Span::styled(cur, cur_style));
    }
    if used < width {
        out.push(Span::styled(" ".repeat(width - used), base));
    }
    out
}

/// Highlights `[first, first+count)` of a buffer with whatever syntax data is cached.
fn spans_for(buf: &SourceBuffer, syn: Option<&SyntaxInfo>, first: usize, count: usize) -> Vec<Vec<HlSpan>> {
    let last = (first + count).min(buf.line_count());
    match syn {
        Some(s) if s.tree.is_some() => highlight::highlight_tree(buf.lang, s.tree.as_ref().unwrap(), buf, first, last),
        Some(s) if s.asm.is_some() => {
            let (d, states) = s.asm.as_ref().unwrap();
            highlight::highlight_asm(buf, *d, states, first, last)
        }
        _ => vec![Vec::new(); last.saturating_sub(first)],
    }
}

/// Lines of a buffer for previews, with an optional emphasized line.
fn preview_lines(
    app: &App,
    buf: &SourceBuffer,
    first: usize,
    rows: usize,
    width: usize,
    mark: Option<usize>,
) -> Vec<Line<'static>> {
    let syn = app.syntax_for(buf).map(|a| a.as_ref());
    let spans = spans_for(buf, syn, first, rows);
    let digits = (first + rows).to_string().len().max(3);
    let tab = app.tab_width();
    (0..rows)
        .map(|i| {
            let l = first + i;
            if l >= buf.line_count() {
                return Line::from("");
            }
            let is_mark = mark == Some(l);
            let base = if is_mark { app.theme.base.patch(app.theme.cursor_line) } else { app.theme.base };
            let gutter = if is_mark { app.theme.gutter_current } else { app.theme.gutter };
            let mut v = vec![Span::styled(format!("{:>digits$} ", l + 1), gutter)];
            let empty = Vec::new();
            v.extend(styled_line(
                buf.line(l),
                spans.get(i).unwrap_or(&empty),
                &app.theme,
                base,
                0,
                width.saturating_sub(digits + 1),
                tab,
                &[],
            ));
            Line::from(v)
        })
        .collect()
}

// ----- code view ----------------------------------------------------------------------

fn breadcrumb(app: &App, buf: &SourceBuffer) -> String {
    let Some(syn) = app.syntax_for(buf) else { return String::new() };
    let line = app.code.cur.line as u32;
    syn.extract
        .symbols
        .iter()
        .filter(|s| s.kind != SymbolKind::Field && s.start_line <= line && line <= s.end_line)
        .min_by_key(|s| s.end_line - s.start_line)
        .map(|s| format!(" › {}", s.qualified_name))
        .unwrap_or_default()
}

fn sticky_lines(app: &App, buf: &SourceBuffer, top: usize, max: usize) -> Vec<usize> {
    if max == 0 || top == 0 {
        return Vec::new();
    }
    let Some(syn) = app.syntax_for(buf) else { return Vec::new() };
    if let Some(tree) = &syn.tree {
        return highlight::sticky_headers(buf.lang, tree, buf, top, max);
    }
    if buf.lang == LanguageId::Assembly {
        let t = top as u32;
        return syn
            .extract
            .symbols
            .iter()
            .filter(|s| s.start_line < t && t <= s.end_line)
            .min_by_key(|s| s.end_line - s.start_line)
            .map(|s| vec![s.start_line as usize])
            .unwrap_or_default();
    }
    Vec::new()
}

/// [`sticky_lines`], memoized per buffer revision, parse result, and window top.
fn sticky_lines_cached(app: &mut App, buf: &SourceBuffer, top: usize, max: usize) -> Vec<usize> {
    let syntax = app.syntax_id(buf);
    if let Some(lines) = app.sticky_cache.headers(buf.rev, syntax, (top, max)) {
        return lines;
    }
    let lines = sticky_lines(app, buf, top, max);
    app.sticky_cache.store_headers((top, max), lines.clone());
    lines
}

/// Highlight spans of one sticky header line, memoized per buffer revision and parse result.
fn sticky_spans_cached(app: &mut App, buf: &SourceBuffer, line: usize) -> Vec<HlSpan> {
    let syntax = app.syntax_id(buf);
    if let Some(spans) = app.sticky_cache.spans(buf.rev, syntax, line) {
        return spans;
    }
    let spans = spans_for(buf, app.syntax_for(buf).map(|a| a.as_ref()), line, 1).pop().unwrap_or_default();
    app.sticky_cache.store_spans(line, spans.clone());
    spans
}

fn draw_code(f: &mut Frame, app: &mut App, area: Rect, hits: &mut Vec<Region>) {
    hits.push(Region::new(area, HitTarget::CodeFrame));
    let focused = app.focus == Focus::Code && app.overlay.is_none() && app.prompt.is_none();
    let theme = app.theme.clone();
    let Some(buf) = app.code.buf.clone() else {
        let block = pane_block(&theme, vec![Span::styled(" srcscope ", title_style(&theme, focused))], None, focused);
        let inner = block.inner(area);
        f.render_widget(block, area);
        draw_welcome(f, app, inner);
        return;
    };
    // Update the Markdown document cache and resolve any pending line-targeted jump BEFORE
    // building the title bar so an auto-fallback to Raw mode renders `[MD Raw]` and raw code
    // on the same frame with zero flicker.
    let inner_w = area.width.saturating_sub(2);
    let inner_h = area.height.saturating_sub(2);
    if !buf.binary && !buf.too_large && app.is_markdown_preview() && inner_w > 0 && inner_h > 0 {
        let margin_x: usize = if inner_w >= 48 { 2 } else { 1 };
        let render_w = (inner_w as usize).saturating_sub(margin_x * 2).max(8);
        app.code.md_cache.update(&buf, render_w, app.theme_gen, &theme);
        if let Some(target_line) = app.code.md_pending_line.take() {
            match app.code.md_cache.rendered_row_for_source(target_line) {
                Some(row) => {
                    app.code.md_scroll = row.saturating_sub((inner_h as usize) / 3);
                }
                None => {
                    app.code.md_preview = false;
                    app.code.cur = view::clamp(&buf, Cursor::new(target_line, 0));
                    app.code.top = target_line.saturating_sub((inner_h as usize) / 3);
                    app.code.left = 0;
                    if let Some(s) = &mut app.search {
                        s.rev = 0;
                        s.rendered_width = None;
                        s.active_idx = None;
                    }
                    app.toast(Level::Info, "target past preview limit — switched to raw view".into());
                }
            }
        }
        if app.is_markdown_preview()
            && app.search.as_ref().is_some_and(|s| s.show && (s.rev != buf.rev || s.rendered_width != Some(render_w)))
        {
            app.search_refresh();
        }
    }

    let rel = app.rel(&buf.path);
    let crumb = breadcrumb(app, &buf);
    let (back, fwd) = app.jumps.depth();
    let is_md = app.is_markdown_file();
    let mut right = vec![];
    let jump_parts = if back + fwd > 0 {
        let b_str = format!(" [←{back}");
        let sep = " | ";
        let f_str = format!("→{fwd}] ");
        right.push(Span::styled(b_str.clone(), theme.dim));
        right.push(Span::styled(sep, theme.dim));
        right.push(Span::styled(f_str.clone(), theme.dim));
        Some((b_str, sep, f_str))
    } else {
        None
    };
    let md_badge = if is_md {
        let label = if app.code.md_preview { " [MD Preview] " } else { " [MD Raw] " };
        let style = if app.code.md_preview { theme.matched } else { theme.dim };
        right.push(Span::styled(label, style));
        Some(label)
    } else {
        None
    };
    right.push(Span::styled(" RO ", theme.dim));
    let mut right_cursor = area.right().saturating_sub(1).saturating_sub(4); // skip " RO "
    if let Some(label) = md_badge {
        let badge_w = text::line_width(label, 4) as u16;
        let badge_start = right_cursor.saturating_sub(badge_w).max(area.x + 1);
        let badge_rect = Rect::new(badge_start, area.y, right_cursor.saturating_sub(badge_start), 1).intersection(area);
        if !badge_rect.is_empty() {
            hits.push(Region::new(badge_rect, HitTarget::CodeModeBadge));
        }
        right_cursor = badge_start;
    }
    if let Some((b_str, sep, f_str)) = jump_parts {
        let fw = text::line_width(&f_str, 4) as u16;
        let sw = text::line_width(sep, 4) as u16;
        let bw = text::line_width(&b_str, 4) as u16;
        let fwd_start = right_cursor.saturating_sub(fw).max(area.x + 1);
        let fwd_rect = Rect::new(fwd_start, area.y, right_cursor.saturating_sub(fwd_start), 1).intersection(area);
        if !fwd_rect.is_empty() {
            hits.push(Region::new(fwd_rect, HitTarget::JumpForward));
        }
        let back_end = fwd_start.saturating_sub(sw);
        let back_start = back_end.saturating_sub(bw).max(area.x + 1);
        let back_rect = Rect::new(back_start, area.y, back_end.saturating_sub(back_start), 1).intersection(area);
        if !back_rect.is_empty() {
            hits.push(Region::new(back_rect, HitTarget::JumpBack));
        }
    }
    let title = vec![Span::styled(
        format!(" {}{} ", text::sanitize_inline(&rel), text::sanitize_inline(&crumb)),
        title_style(&theme, focused),
    )];
    let block = pane_block(&theme, title, Some(Line::from(right)), focused);
    let inner = block.inner(area);
    f.render_widget(block, area);
    if buf.binary || buf.too_large {
        let msg = if buf.binary { "binary file — not displayed" } else { "file too large to display" };
        f.render_widget(Paragraph::new(format!("{msg} ({} bytes)", buf.stamp.size)).style(theme.dim), inner);
        return;
    }
    if app.is_markdown_preview() {
        draw_markdown_preview(f, app, &buf, inner, &theme, hits);
        return;
    }
    if app.search.as_ref().is_some_and(|s| s.show && (s.rev != buf.rev || s.rendered_width.is_some())) {
        app.search_refresh();
    }
    let digits = buf.line_count().to_string().len().max(3);
    let show_blame = app.blame.enabled && inner.width as usize >= digits + 2 + BLAME_GUTTER_WIDTH + 12;
    let blame_w = if show_blame { BLAME_GUTTER_WIDTH + 1 } else { 0 };
    let gutter = blame_w + digits + 2;
    let sb_enabled = app.cfg.ui.scrollbars && inner.width >= 12 && inner.height >= 2;
    let est_sb = sb_enabled && (buf.line_count() > inner.height as usize || app.code.top > 0);
    let est_content_w = (inner.width as usize).saturating_sub(gutter + usize::from(est_sb));
    let max_sticky = if !app.cfg.ui.sticky_headers || inner.height < 14 {
        0
    } else if inner.height <= 24 {
        2
    } else {
        3
    };
    let height = inner.height as usize;
    let mut sticky = sticky_lines_cached(app, &buf, app.code.top, max_sticky);
    app.scroll_to_cursor(height - sticky.len(), est_content_w);
    let again = sticky_lines_cached(app, &buf, app.code.top, max_sticky);
    let len_changed = again.len() != sticky.len();
    sticky = again;
    if len_changed {
        app.scroll_to_cursor(height - sticky.len(), est_content_w);
    }
    // Re-sync inline git blame AFTER `scroll_to_cursor` finalizes `code.top` / `code.rows`
    // (covers cursor-driven scrolling like `G`/`gg`/`100j`/`}` and terminal resizes).
    app.sync_blame_viewport();
    let rows = height - sticky.len();
    let eff_total = buf.line_count().max(app.code.top.saturating_add(rows));
    let sb = ScrollbarMetrics::compute(sb_enabled, inner, eff_total, rows, app.code.top);
    let content_w = (inner.width as usize).saturating_sub(gutter + usize::from(sb.is_some()));
    app.code.cols = content_w;
    let top = app.code.top;
    let tab = app.tab_width();
    let left = app.code.left;
    let cur = app.code.cur;
    for (i, &line) in sticky.iter().enumerate() {
        hits.push(Region::new(
            Rect::new(inner.x, inner.y + i as u16, inner.width, 1),
            HitTarget::Sticky { line, rev: buf.rev },
        ));
    }
    if rows > 0 {
        let text_rows = Rect::new(inner.x, inner.y + sticky.len() as u16, inner.width, rows as u16);
        hits.push(Region::new(text_rows, HitTarget::CodeText { gutter: gutter as u16, rev: buf.rev }));
    }

    // Highlight spans for the visible window (cached per buffer revision, parse result, and
    // window).
    let syntax = app.syntax_id(&buf);
    let valid =
        app.hl_cache.as_ref().is_some_and(|c| c.rev == buf.rev && c.syntax == syntax && c.top == top && c.rows == rows);
    if !valid {
        let syn = app.syntax_for(&buf).cloned();
        let lines = spans_for(&buf, syn.as_deref(), top, rows);
        app.hl_cache = Some(HlCache { rev: buf.rev, syntax, top, rows, lines });
    }
    let sticky_spans: Vec<Vec<HlSpan>> = sticky.iter().map(|&h| sticky_spans_cached(app, &buf, h)).collect();

    // Overlays: selection, search matches, other occurrences of the word under the cursor.
    let visual = app.code.visual.map(|(a, lw)| if a <= cur { (a, cur, lw) } else { (cur, a, lw) });
    let word = text::ident_at(buf.line(cur.line), cur.col, buf.lang)
        .map(|(s, e)| buf.line(cur.line)[s..e].to_string())
        .filter(|w| w.len() >= 2);
    let search = app.search.as_ref().filter(|s| s.show && s.rev == buf.rev && s.rendered_width.is_none());
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(height);
    for (&h, spans) in sticky.iter().zip(&sticky_spans) {
        let mut v = Vec::new();
        if blame_w > 0 {
            v.push(Span::styled(" ".repeat(blame_w), theme.gutter.patch(theme.sticky)));
        }
        v.push(Span::styled(format!("{:>digits$}  ", h + 1), theme.gutter.patch(theme.sticky)));
        v.extend(styled_line(buf.line(h), spans, &theme, theme.base.patch(theme.sticky), 0, content_w, tab, &[]));
        lines.push(Line::from(v));
    }
    let hl = app.hl_cache.as_ref().map(|c| &c.lines);
    let empty = Vec::new();
    let blame_active_file = show_blame && app.blame.path.as_ref() == Some(&buf.path) && app.blame.rev == buf.rev;
    for i in 0..rows {
        let l = top + i;
        if l >= buf.line_count() {
            lines.push(Line::from(Span::styled(format!("{}{:>digits$}", " ".repeat(blame_w), "~"), theme.dim)));
            continue;
        }
        let textline = buf.line(l);
        let is_cur = l == cur.line;
        let base = if is_cur && focused { theme.base.patch(theme.cursor_line) } else { theme.base };
        let num = if app.cfg.ui.relative_line_numbers && !is_cur { l.abs_diff(cur.line) } else { l + 1 };
        let mark = app.marks.iter().find(|(_, m)| m.path == buf.path && m.line == l).map(|(c, _)| *c).unwrap_or(' ');
        let gstyle = if is_cur { theme.gutter_current } else { theme.gutter };
        let mut overlays: Vec<(usize, usize, Style)> = Vec::new();
        // Only occurrences that can intersect the visible columns: a minified line can
        // hold tens of thousands of them.
        let vis @ (vis_first, vis_last, _) = buf.visible_bytes(l, left, content_w, tab);
        if let Some(w) = &word {
            let lo = text::clamp_to_boundary(textline, vis_first.saturating_sub(w.len()));
            let mut hi = (vis_last + w.len()).min(textline.len());
            while !textline.is_char_boundary(hi) {
                hi += 1;
            }
            let mut from = lo;
            while let Some(off) = textline[from..hi].find(w.as_str()) {
                let s = from + off;
                let e = s + w.len();
                let ok = textline[..s].chars().next_back().is_none_or(|c| !text::is_ident_char(buf.lang, c))
                    && textline[e..].chars().next().is_none_or(|c| !text::is_ident_char(buf.lang, c));
                if ok {
                    overlays.push((s, e, theme.word));
                }
                from = e;
            }
        }
        if let Some(s) = search {
            // Matches are sorted and non-overlapping, so their ends are sorted too.
            let start = s.matches.partition_point(|m| (m.0, m.2) <= (l, vis_first));
            for m in s.matches[start..].iter().take_while(|m| m.0 == l && m.1 < vis_last) {
                overlays.push((m.1, m.2, theme.search));
            }
        }
        if let Some((a, b, lw)) = visual
            && a.line <= l
            && l <= b.line
        {
            let (s, e) = if lw {
                (0, usize::MAX)
            } else {
                let s = if l == a.line { text::clamp_to_boundary(textline, a.col) } else { 0 };
                let e = if l == b.line {
                    let bc = text::clamp_to_boundary(textline, b.col);
                    bc + textline[bc..].chars().next().map(char::len_utf8).unwrap_or(1)
                } else {
                    usize::MAX
                };
                (s, e)
            };
            overlays.push((s, e, theme.selection));
        }
        let mut v = Vec::new();
        if show_blame {
            let cell = if blame_active_file && let Some(bl) = app.blame.lines.get(&l) {
                git::format_blame_cell(bl, app.blame.now_secs, BLAME_GUTTER_WIDTH)
            } else if app.blame.busy {
                format!("{:<w$}", spinner(), w = BLAME_GUTTER_WIDTH)
            } else {
                " ".repeat(BLAME_GUTTER_WIDTH)
            };
            let bstyle = if is_cur { gstyle } else { theme.dim };
            v.push(Span::styled(format!("{cell}│"), bstyle));
        }
        v.push(Span::styled(format!("{num:>digits$}{mark} "), gstyle));
        v.extend(styled_line_vis(
            textline,
            vis,
            hl.and_then(|h| h.get(i)).unwrap_or(&empty),
            &theme,
            base,
            left,
            content_w,
            tab,
            &overlays,
        ));
        lines.push(Line::from(v));
    }
    let text_area = Rect::new(inner.x, inner.y, inner.width.saturating_sub(u16::from(sb.is_some())), inner.height);
    f.render_widget(Paragraph::new(lines).style(theme.base), text_area);
    if let Some(m) = sb {
        let id = ScrollbarId::Code { rev: buf.rev };
        draw_scrollbar(f, &theme, theme.base, id, m, app.is_dragging_scrollbar(id), hits);
    }
    if focused && cur.line >= top && cur.line < top + rows {
        let x = buf.display_col(cur.line, cur.col, tab).saturating_sub(left);
        if x < content_w {
            let y = inner.y + (sticky.len() + cur.line - top) as u16;
            f.set_cursor_position((inner.x + (gutter + x) as u16, y));
        }
    }
}

fn draw_markdown_preview(
    f: &mut Frame,
    app: &mut App,
    buf: &SourceBuffer,
    inner: Rect,
    theme: &Theme,
    hits: &mut Vec<Region>,
) {
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let height = inner.height as usize;
    let margin_x: usize = if inner.width >= 48 { 2 } else { 1 };
    let render_w = (inner.width as usize).saturating_sub(margin_x * 2).max(8);
    app.code.md_cache.update(buf, render_w, app.theme_gen, theme);
    let total = app.code.md_cache.total_lines();
    let max_scroll = total.saturating_sub(height);
    app.code.md_scroll = app.code.md_scroll.min(max_scroll);
    app.code.rows = height;
    app.code.cols = render_w;
    app.code.md_cache.highlight_visible(app.code.md_scroll, height, theme);
    hits.push(Region::new(inner, HitTarget::MarkdownBody { max_scroll, margin_x: margin_x as u16, rev: buf.rev }));

    let scroll = app.code.md_scroll;
    let search = app.search.as_ref().filter(|s| s.show && s.rev == buf.rev && s.rendered_width == Some(render_w));
    let active_match = search.and_then(|s| s.active_idx.and_then(|i| s.matches.get(i).copied()));
    let pad = " ".repeat(margin_x);
    let mut rendered: Vec<Line<'static>> = Vec::with_capacity(height);
    for (idx, line) in app.code.md_cache.slice(scroll, height).iter().enumerate() {
        let row = scroll + idx;
        let mut styled = if let Some(s) = search {
            let start = s.matches.partition_point(|m| m.0 < row);
            let row_ranges: Vec<(usize, usize)> =
                s.matches[start..].iter().take_while(|m| m.0 == row).map(|m| (m.1, m.2)).collect();
            let mut l = if row_ranges.is_empty() {
                line.clone()
            } else {
                markdown::highlight_rendered_line(line, &row_ranges, theme.search)
            };
            if let Some((mr, ms, me)) = active_match
                && mr == row
            {
                l = markdown::highlight_rendered_line(&l, &[(ms, me)], theme.search.add_modifier(Modifier::REVERSED));
            }
            l
        } else {
            line.clone()
        };
        if margin_x > 0 {
            let mut spans = Vec::with_capacity(styled.spans.len() + 1);
            spans.push(Span::styled(pad.clone(), theme.base));
            spans.extend(std::mem::take(&mut styled.spans));
            styled = Line::from(spans);
        }
        rendered.push(styled);
    }
    f.render_widget(Paragraph::new(rendered).style(theme.base), inner);
    let sb_id = ScrollbarId::Markdown { rev: buf.rev };
    if let Some(m) = ScrollbarMetrics::compute(app.cfg.ui.scrollbars, inner, total, height, scroll) {
        draw_scrollbar(f, theme, theme.base, sb_id, m, app.is_dragging_scrollbar(sb_id), hits);
    }
}

fn draw_welcome(f: &mut Frame, app: &App, area: Rect) {
    let t = &app.theme;
    let mut lines = vec![
        Line::from(Span::styled("srcscope — read-only source explorer", t.base.add_modifier(Modifier::BOLD))),
        Line::from(Span::styled(text::sanitize_inline(&app.root.display().to_string()), t.dim)),
        Line::from(""),
        Line::from(index_text(app)),
        Line::from(""),
    ];
    for (k, d) in [
        ("Space f / Ctrl-p", "find file"),
        ("Space s", "find symbol"),
        ("Space r", "entry points (main, _start)"),
        ("Space /", "grep the workspace"),
        ("Space e", "file tree"),
        ("F1", "all key bindings"),
        (":q", "quit"),
    ] {
        lines.push(Line::from(vec![Span::styled(format!("{k:>18}  "), t.matched), Span::styled(d, t.base)]));
    }
    let h = lines.len() as u16;
    let y = area.y + area.height.saturating_sub(h) / 3;
    let r = Rect { y, height: h.min(area.height), ..area };
    f.render_widget(Paragraph::new(lines).alignment(ratatui::layout::Alignment::Center), r);
}

fn index_text(app: &App) -> String {
    if app.index_restarting() {
        return format!("{} restarting index", spinner());
    }
    if app.index_read_only {
        return format!("index: shared read-only · {} files", app.arena.live_files());
    }
    match app.index_progress() {
        None => "index: disabled".into(),
        Some((Phase::Starting | Phase::Loading, ..)) => format!("{} loading index", spinner()),
        Some((Phase::Walking, seen, indexed, unchanged)) => {
            format!("{} indexing: {seen} files seen, {indexed} parsed, {unchanged} unchanged", spinner())
        }
        Some((Phase::Done, ..)) => app.index_summary.clone().unwrap_or_else(|| "index ready".into()),
        Some((Phase::ReadOnly, ..)) => format!("index: shared read-only · {} files", app.arena.live_files()),
        Some((Phase::Failed, ..)) => "index: failed (see message)".into(),
    }
}

// ----- side panes ---------------------------------------------------------------------

fn list_window(sel: usize, len: usize, height: usize) -> usize {
    if height == 0 || len <= height { 0 } else { sel.saturating_sub(height / 2).min(len - height) }
}

fn list_start(view_top: Option<usize>, sel: usize, len: usize, height: usize) -> usize {
    if height == 0 || len <= height {
        0
    } else {
        match view_top {
            Some(t) => t.min(len - height),
            None => list_window(sel, len, height),
        }
    }
}

fn draw_sidebar(f: &mut Frame, app: &App, area: Rect, hits: &mut Vec<Region>) {
    let t = &app.theme;
    let focused = app.focus == Focus::Sidebar && app.overlay.is_none();
    let tab =
        |name: &str, on: bool| Span::styled(format!(" {name} "), if on { title_style(t, focused) } else { t.dim });
    let title = vec![
        tab("Files", app.layout.side_tab == SideTab::Files),
        tab("Outline", app.layout.side_tab == SideTab::Outline),
    ];
    hits.push(Region::new(area, HitTarget::SidebarFrame));
    push_tab_regions(
        hits,
        area,
        &[
            (" Files ".into(), HitTarget::SidebarTab(SideTab::Files)),
            (" Outline ".into(), HitTarget::SidebarTab(SideTab::Outline)),
        ],
    );
    let hint = focused.then(|| Line::from(Span::styled(" Tab:switch q:close ", t.dim)));
    let block = pane_block(t, title, None, focused).title_bottom(hint.unwrap_or_default());
    let inner = block.inner(area);
    f.render_widget(block, area);
    let width = inner.width as usize;
    let height = inner.height as usize;
    let mut sb_draw: Option<(ScrollbarId, ScrollbarMetrics)> = None;
    let lines: Vec<Line> = match app.layout.side_tab {
        SideTab::Files => {
            let current = app.code.buf.as_ref().map(|b| b.path.clone());
            let start = list_start(app.tree.view_top, app.tree.sel, app.tree.rows.len(), height);
            let sb = ScrollbarMetrics::compute(app.cfg.ui.scrollbars, inner, app.tree.rows.len(), height, start);
            let text_w = width.saturating_sub(usize::from(sb.is_some()));
            if let Some(m) = sb {
                sb_draw = Some((ScrollbarId::SidebarFiles, m));
            }
            hits.push(Region::new(inner, HitTarget::SidebarList { first: start }));
            app.tree
                .rows
                .iter()
                .enumerate()
                .skip(start)
                .take(height)
                .map(|(i, r)| {
                    let label = if r.more > 0 {
                        format!("{}… {} more", "  ".repeat(r.depth), r.more)
                    } else {
                        let icon = if r.dir {
                            if app.tree.expanded.contains(&r.path) { "▾ " } else { "▸ " }
                        } else {
                            "  "
                        };
                        format!("{}{icon}{}", "  ".repeat(r.depth), r.name)
                    };
                    let mut st = if r.dir { t.base.add_modifier(Modifier::BOLD) } else { t.base };
                    if current.as_ref() == Some(&r.path) {
                        st = st.patch(t.matched);
                    }
                    if i == app.tree.sel {
                        st = st.patch(t.list_selected);
                    }
                    Line::from(Span::styled(format!("{:<text_w$}", clip(&label, text_w)), st))
                })
                .collect()
        }
        SideTab::Outline => {
            let outline = app.outline();
            if outline.is_empty() {
                vec![Line::from(Span::styled(" no symbols", t.dim))]
            } else {
                let start = list_start(app.outline_top, app.outline_sel, outline.len(), height);
                let sb = ScrollbarMetrics::compute(app.cfg.ui.scrollbars, inner, outline.len(), height, start);
                let text_w = width.saturating_sub(usize::from(sb.is_some()));
                if let Some(m) = sb {
                    sb_draw = Some((ScrollbarId::SidebarOutline, m));
                }
                hits.push(Region::new(inner, HitTarget::SidebarList { first: start }));
                outline
                    .iter()
                    .enumerate()
                    .skip(start)
                    .take(height)
                    .map(|(i, (d, s))| {
                        let label = format!("{}{} {}", "  ".repeat(*d), s.kind.icon(), s.name);
                        let st = if i == app.outline_sel { t.list_selected } else { t.base };
                        Line::from(Span::styled(format!("{:<text_w$}", clip(&label, text_w)), st))
                    })
                    .collect()
            }
        }
    };
    let text_area = Rect::new(inner.x, inner.y, inner.width.saturating_sub(u16::from(sb_draw.is_some())), inner.height);
    f.render_widget(Paragraph::new(lines), text_area);
    if let Some((id, m)) = sb_draw {
        draw_scrollbar(f, t, t.base, id, m, app.is_dragging_scrollbar(id), hits);
    }
}

fn draw_drawer(f: &mut Frame, app: &mut App, area: Rect, hits: &mut Vec<Region>) {
    app.sync_call_graph_here();
    let t = &app.theme;
    let focused = app.focus == Focus::Drawer && app.overlay.is_none() && app.prompt.is_none();
    let active = app.drawer.active();
    let visible_tabs = app.drawer.visible_tabs();
    let labels: Vec<(String, Tab)> = visible_tabs
        .into_iter()
        .map(|tb| {
            let text = match tb {
                Tab::References | Tab::Grep => {
                    let name = if tb == Tab::References { "References" } else { "Grep" };
                    let l = app.drawer.list(tb);
                    let count = if l.busy {
                        format!(" {}", spinner())
                    } else if l.hits.is_empty() {
                        String::new()
                    } else {
                        format!(" ({})", l.view.len())
                    };
                    format!(" {name}{count} ")
                }
                Tab::CallGraph => {
                    let p = &app.drawer.call_graph;
                    let pin = if p.pinned { " [Pin]" } else { "" };
                    let badge = if p.busy {
                        format!(" {}", spinner())
                    } else if p.graph.is_some() {
                        format!(" ({})", p.rows.len())
                    } else {
                        String::new()
                    };
                    format!(" Call Graph{pin}{badge} ")
                }
                Tab::Uml => {
                    let p = &app.drawer.uml;
                    let badge = if p.busy {
                        format!(" {}", spinner())
                    } else if p.graph.is_some() {
                        format!(" ({})", p.rows.len())
                    } else {
                        String::new()
                    };
                    format!(" UML{badge} ")
                }
                Tab::Commit => {
                    let badge = if app.drawer.commit.busy { format!(" {}", spinner()) } else { String::new() };
                    format!(" Commit{badge} ")
                }
            };
            (text, tb)
        })
        .collect();
    let title: Vec<Span> = labels
        .iter()
        .map(|(s, tb)| Span::styled(s.clone(), if *tb == active { title_style(t, focused) } else { t.dim }))
        .collect();
    hits.push(Region::new(area, HitTarget::DrawerFrame));
    if !app.layout.zoom && area.width > 0 && area.height > 0 {
        hits.push(Region::new(Rect::new(area.x, area.y, area.width, 1), HitTarget::Divider(Edge::Drawer)));
    }
    let tab_regions: Vec<(String, HitTarget)> =
        labels.into_iter().map(|(s, tb)| (s, HitTarget::DrawerTab(tb))).collect();
    push_tab_regions(hits, area, &tab_regions);
    let hint = if app.layout.preview && area.width < 100 {
        Line::from(Span::styled(" preview needs a wider terminal while the drawer is open ", t.warn))
    } else if focused {
        let text = match active {
            Tab::References => {
                format!(" Enter:open /:filter w:{} [ ]:tab ]q [q:step q:close ", app.drawer.refs.ref_filter.label())
            }
            Tab::Grep => " Enter:open /:filter [ ]:tab ]q [q:step q:close ".into(),
            Tab::CallGraph if app.drawer.call_graph.awaiting_yank_format => {
                " yank: m:Mermaid p:PlantUML d:DOT u:Unicode Esc:cancel ".into()
            }
            Tab::Uml if app.drawer.uml.awaiting_yank_format => {
                " yank: m:Mermaid p:PlantUML d:DOT u:Unicode Esc:cancel ".into()
            }
            Tab::CallGraph
                if app.drawer.call_graph.is_entry_path() && app.graph_is_canvas_active(Tab::CallGraph, false) =>
            {
                " ,/.:route Tab:node hjkl/drag:pan Enter:jump s:show o:sites p:pin v:tree R:refresh ".into()
            }
            Tab::CallGraph if app.drawer.call_graph.is_entry_path() => {
                " ,/.:route Enter:jump s:show o:sites p:pin v:canvas y:yank x:export R:refresh q:close ".into()
            }
            Tab::CallGraph if app.graph_is_canvas_active(Tab::CallGraph, false) => {
                " Tab:node hjkl/drag:pan Enter:jump s:show p:pin n:noise v:tree R:refresh [ ]:tab ".into()
            }
            Tab::Uml if app.graph_is_canvas_active(Tab::Uml, false) => {
                " Tab:node hjkl/drag:pan Enter:jump v:tree m:detail +/-:depth f:center o:expand [ ]:tab ".into()
            }
            Tab::CallGraph => {
                " Enter:jump s:show p:pin n:noise o:drill v:canvas d:dir +/-:depth R:refresh q:close ".into()
            }
            Tab::Uml => {
                " Enter:jump v:canvas m:detail +/-:depth f:center o:expand y:yank x:export [ ]:tab q:close ".into()
            }
            Tab::Commit if app.drawer.commit.selection.is_some() => {
                " y:copy Esc:clear m:toggle +/- j/k:scroll h/l:pan [ ]:tab q:close ".into()
            }
            Tab::Commit => " drag:select y:copy m:toggle +/- j/k:scroll h/l:pan [ ]:tab q:close ".into(),
        };
        Line::from(Span::styled(text, t.dim))
    } else {
        Line::default()
    };
    let block = pane_block(t, title, None, focused).title_bottom(hint);
    let inner = block.inner(area);
    f.render_widget(block, area);
    match active {
        Tab::CallGraph | Tab::Uml => draw_drawer_graph(f, app, active, inner, area.height, hits),
        Tab::Commit => draw_drawer_commit(f, app, inner, hits),
        Tab::References | Tab::Grep => draw_drawer_list(f, app, active, inner, hits),
    }
}

fn draw_drawer_list(f: &mut Frame, app: &App, active: Tab, inner: Rect, hits: &mut Vec<Region>) {
    let t = &app.theme;
    let list = app.drawer.list(active);
    let width = inner.width as usize;
    let mut status = if list.busy {
        format!("{} searching for '{}'…", spinner(), list.query)
    } else if let Some(e) = &list.error {
        format!("error: {e}")
    } else if list.query.is_empty() {
        match active {
            Tab::References => "gr on an identifier lists its references".into(),
            _ => "Space / searches the workspace".into(),
        }
    } else {
        let mut s = format!("'{}': {} result(s)", list.query, list.view.len());
        if list.hidden > 0 {
            s.push_str(&format!(" · {} in comments/strings hidden", list.hidden));
        }
        if list.truncated {
            s.push_str(" · truncated at 2000");
        }
        if active == Tab::References {
            if list.ref_filter != crate::tui::app::RefFilter::All {
                s.push_str(&format!(" · showing {}", list.ref_filter.label()));
            }
            match list.exact_server {
                Some(srv) => s.push_str(&format!(" · Exact (LSP: {srv})")),
                None => s.push_str(" · Heuristic (text match)"),
            }
        }
        s
    };
    if !list.filter.is_empty() {
        status.push_str(&format!(" · filter: {}", list.filter));
    }
    let mut lines = vec![Line::from(Span::styled(clip(&status, width), t.dim))];
    let height = (inner.height as usize).saturating_sub(1);
    let start = list_start(list.view_top, list.sel, list.view.len(), height);
    let mut sb = None;
    if height > 0 {
        let rows = Rect::new(inner.x, inner.y + 1, inner.width, height as u16);
        hits.push(Region::new(rows, HitTarget::DrawerList { first: start }));
        sb = ScrollbarMetrics::compute(app.cfg.ui.scrollbars, rows, list.view.len(), height, start);
    }
    let row_w = width.saturating_sub(usize::from(sb.is_some()));
    let re = list.highlight.as_ref();
    for (row, &hi) in list.view.iter().enumerate().skip(start).take(height) {
        let h = &list.hits[hi];
        let loc = format!("{}:{}:{} ", h.rel_path, u64::from(h.line) + 1, u64::from(h.col) + 1);
        let sel = row == list.sel;
        let base = if sel { t.base.patch(t.list_selected) } else { t.base };
        let (badge, badge_style) = if active == Tab::References {
            match h.ref_kind {
                Some(RefKind::Write) => ("[W] ", base.patch(t.warn)),
                Some(RefKind::Call) => ("[C] ", base.patch(t.matched)),
                Some(RefKind::Read) => ("[R] ", base.patch(t.dim)),
                None => ("[?] ", base.patch(t.heuristic)),
            }
        } else {
            ("", base)
        };
        let mut v = vec![Span::styled(clip(&loc, row_w / 2), base.patch(t.dim)), Span::styled(badge, badge_style)];
        let used = loc.chars().count().min(row_w / 2) + badge.len();
        let text_w = row_w.saturating_sub(used);
        let body = h.text.trim_start();
        let trim = h.text.len() - body.len();
        let overlays: Vec<(usize, usize, Style)> =
            re.map(|r| r.find_iter(&h.text).map(|m| (m.start(), m.end(), t.matched)).collect()).unwrap_or_default();
        let shifted: Vec<(usize, usize, Style)> =
            overlays.iter().filter(|o| o.0 >= trim).map(|o| (o.0 - trim, o.1 - trim, o.2)).collect();
        v.extend(styled_line(body, &[], t, base, 0, text_w, app.tab_width(), &shifted));
        lines.push(Line::from(v));
    }
    f.render_widget(Paragraph::new(lines), inner);
    if let Some(m) = sb {
        let id = ScrollbarId::DrawerList(active);
        draw_scrollbar(f, t, t.base, id, m, app.is_dragging_scrollbar(id), hits);
    }
}

fn draw_drawer_graph(f: &mut Frame, app: &mut App, tab: Tab, inner: Rect, drawer_height: u16, hits: &mut Vec<Region>) {
    app.drawer.graph_mut(tab).last_drawer_height = drawer_height;
    // When the full-screen `Space G` overlay covers this graph tab, skip drawing the hidden
    // drawer copy so it cannot overwrite `canvas_view` or consume `canvas_auto_center` first.
    let covered_by_overlay = match &app.overlay {
        Some(Overlay::GraphCanvas(st)) => st.tab == tab,
        Some(Overlay::ContextMenu(m)) => m.prior_canvas.is_some_and(|st| st.tab == tab),
        _ => false,
    };
    if covered_by_overlay {
        return;
    }
    if app.graph_is_canvas_active(tab, false) {
        super::render_graph::draw_graph_canvas_inner(f, app, tab, inner, false, hits);
    } else {
        draw_drawer_graph_tree(f, app, tab, inner, false, hits);
    }
}

/// Renders an Entry Path `‹ Route X/N ›` selector (with clickable arrows when `total > 1`)
/// at the end of `status_rect`, returning `(spans, total_width)`.
pub(super) fn entry_route_selector_spans(
    theme: &Theme,
    active_route: usize,
    total_routes: usize,
    status_rect: Rect,
    right_x: u16,
    full_screen: bool,
    hits: &mut Vec<Region>,
) -> (Vec<Span<'static>>, usize) {
    if total_routes == 0 {
        return (Vec::new(), 0);
    }
    let ord = active_route.min(total_routes - 1) + 1;
    let label = format!("Route {ord}/{total_routes}");
    if total_routes > 1 {
        let prev = " ‹ ";
        let next = " › ";
        let pw = text::line_width(prev, 4);
        let lw = text::line_width(&label, 4);
        let nw = text::line_width(next, 4);
        let total_w = 1 + pw + lw + nw;
        if right_x as usize >= status_rect.x as usize + total_w {
            let start_x = right_x - total_w as u16 + 1;
            hits.push(Region::new(
                Rect::new(start_x, status_rect.y, pw as u16, 1),
                HitTarget::GraphRoutePrev { full_screen },
            ));
            hits.push(Region::new(
                Rect::new(start_x + (pw + lw) as u16, status_rect.y, nw as u16, 1),
                HitTarget::GraphRouteNext { full_screen },
            ));
        }
        (
            vec![
                Span::styled(" ", theme.dim),
                Span::styled(prev, theme.matched.add_modifier(Modifier::BOLD)),
                Span::styled(label, theme.info),
                Span::styled(next, theme.matched.add_modifier(Modifier::BOLD)),
            ],
            total_w,
        )
    } else {
        let text = format!("  {label}");
        let w = text::line_width(&text, 4);
        (vec![Span::styled(text, theme.dim)], w)
    }
}

pub(super) fn draw_drawer_graph_tree(
    f: &mut Frame,
    app: &App,
    tab: Tab,
    inner: Rect,
    full_screen: bool,
    hits: &mut Vec<Region>,
) {
    let t = &app.theme;
    let pane = app.drawer.graph(tab);
    let width = inner.width as usize;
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
    let status_rect = Rect::new(inner.x, inner.y, inner.width, 1);
    let stale_badge = if pane.stale && pane.graph.is_some() { "  [Stale · Refresh (R)]" } else { "" };
    let route_count = if tab == Tab::CallGraph && !pane.busy { pane.entry_route_count() } else { 0 };
    let stale_w = text::line_width(stale_badge, 4).min(width / 2);
    let route_right_x = status_rect.x.saturating_add(inner.width).saturating_sub(stale_w as u16);
    let (route_spans, route_w) = if route_count > 0 && width >= stale_w + 18 {
        entry_route_selector_spans(t, pane.active_route, route_count, status_rect, route_right_x, full_screen, hits)
    } else {
        (Vec::new(), 0)
    };
    let status_w = width.saturating_sub(stale_w + route_w);
    let left_txt = clip(&status, status_w);
    let left_used = text::line_width(&left_txt, 4);
    let mut status_spans = vec![Span::styled(left_txt, t.dim)];
    if !route_spans.is_empty() {
        let pad = width.saturating_sub(left_used + route_w + stale_w);
        if pad > 0 {
            status_spans.push(Span::styled(" ".repeat(pad), t.dim));
        }
        status_spans.extend(route_spans);
    }
    if !stale_badge.is_empty() && stale_w > 0 {
        status_spans.push(Span::styled(clip(stale_badge, stale_w), t.warn));
    }
    let mut lines = vec![Line::from(status_spans)];
    let height = (inner.height as usize).saturating_sub(1);
    let start = list_start(pane.tree_top, pane.sel, pane.rows.len(), height);
    let mut sb = None;
    if height > 0 {
        let rows = Rect::new(inner.x, inner.y + 1, inner.width, height as u16);
        hits.push(Region::new(rows, HitTarget::DrawerList { first: start }));
        sb = ScrollbarMetrics::compute(app.cfg.ui.scrollbars, rows, pane.rows.len(), height, start);
    }
    let row_w = width.saturating_sub(usize::from(sb.is_some()));
    for (vis_idx, (row_idx, row)) in pane.rows.iter().enumerate().skip(start).take(height).enumerate() {
        let sel = row_idx == pane.sel;
        let base = if sel { t.base.patch(t.list_selected) } else { t.base };
        let main_style = match row.kind {
            RowKind::Root => base.add_modifier(Modifier::BOLD),
            RowKind::Section => {
                if row.ambiguous_hop {
                    base.patch(t.heuristic)
                } else {
                    base.patch(t.dim)
                }
            }
            RowKind::Ambiguous => base.patch(t.heuristic),
            RowKind::Cycle => base.patch(t.warn),
            RowKind::Member => base.patch(t.dim),
            RowKind::More => base.patch(t.matched),
            RowKind::Node => {
                if row.ambiguous_hop {
                    base.patch(t.heuristic)
                } else {
                    base
                }
            }
        };
        let is_here = tab == Tab::CallGraph && pane.here.is_some() && row.focus_node == pane.here;
        let here_badge = if is_here { " ◀ here" } else { "" };
        let here_w = if is_here { text::line_width(here_badge, 4).min(row_w / 3) } else { 0 };
        let sites_badge = if row.site_count > 1 {
            let plus = if row.sites_truncated { "+" } else { "" };
            format!(" [{}{plus} sites (o)]", row.site_count)
        } else {
            String::new()
        };
        let sites_w = if !sites_badge.is_empty() {
            text::line_width(&sites_badge, 4).min(row_w.saturating_sub(here_w) / 2)
        } else {
            0
        };
        let detail = if row.detail.is_empty() { String::new() } else { format!("  {}", row.detail) };
        let detail_w = text::line_width(&detail, 4).min(row_w.saturating_sub(here_w + sites_w) / 2);
        let main_w = row_w.saturating_sub(detail_w + here_w + sites_w);
        let main_txt = clip(&row.text, main_w);
        let mut cur_x = text::line_width(&main_txt, 4);
        let mut spans = vec![Span::styled(main_txt, main_style)];
        if !detail.is_empty() && detail_w > 0 {
            let dtxt = clip(&detail, detail_w);
            cur_x += text::line_width(&dtxt, 4);
            let dstyle = if row.ambiguous_hop { base.patch(t.heuristic) } else { base.patch(t.dim) };
            spans.push(Span::styled(dtxt, dstyle));
        }
        if !sites_badge.is_empty() && sites_w > 0 {
            let stxt = clip(&sites_badge, sites_w);
            let sw = text::line_width(&stxt, 4);
            if let (Some(route_idx), Some(hop_idx)) = (row.route_idx, row.hop_idx)
                && cur_x < row_w
            {
                hits.push(Region::new(
                    Rect::new(
                        inner.x.saturating_add(cur_x as u16),
                        inner.y.saturating_add(1 + vis_idx as u16),
                        (sw.min(row_w - cur_x)) as u16,
                        1,
                    ),
                    HitTarget::GraphHopSites { route_idx, hop_idx, full_screen },
                ));
            }
            spans.push(Span::styled(stxt, base.patch(t.matched)));
        }
        if is_here && here_w > 0 {
            spans.push(Span::styled(clip(here_badge, here_w), base.patch(t.matched)));
        }
        lines.push(Line::from(spans));
    }
    f.render_widget(Paragraph::new(lines), inner);
    if let Some(m) = sb {
        let id = ScrollbarId::DrawerGraphTree(tab);
        draw_scrollbar(f, t, t.base, id, m, app.is_dragging_scrollbar(id), hits);
    }
}

fn draw_drawer_commit(f: &mut Frame, app: &mut App, inner: Rect, hits: &mut Vec<Region>) {
    let t = &app.theme;
    let width = inner.width as usize;
    let height = (inner.height as usize).saturating_sub(1);
    app.drawer.commit.rows = height;
    let max_scroll = app.drawer.commit.max_scroll(Some(height));
    let start = app.drawer.commit.scroll.min(max_scroll);
    app.drawer.commit.scroll = start;
    let c = &app.drawer.commit;
    let status = if c.busy {
        format!("{} loading {}…", spinner(), c.title)
    } else if let Some(e) = &c.error {
        format!("error: {e}")
    } else {
        let trunc = if c.truncated { " · truncated" } else { "" };
        let markers = if c.include_diff_markers { " · copy:+/-" } else { " · copy:code" };
        format!("{} ({} lines{trunc}{markers})", c.title, c.lines.len())
    };
    let mut lines = vec![Line::from(Span::styled(clip(&status, width), t.dim))];
    let mut sb = None;
    if height > 0 {
        let rows = Rect::new(inner.x, inner.y + 1, inner.width, height as u16);
        if !c.busy && !c.lines.is_empty() {
            hits.push(Region::new(rows, HitTarget::CommitText { req: c.req }));
            sb = ScrollbarMetrics::compute(app.cfg.ui.scrollbars, rows, c.lines.len(), height, start);
        } else {
            hits.push(Region::new(rows, HitTarget::DrawerList { first: start }));
        }
    }
    let row_w = width.saturating_sub(usize::from(sb.is_some()));
    let tab = app.tab_width();
    let left = c.left;
    for (offset, line) in c.lines.iter().skip(start).take(height).enumerate() {
        let line_idx = start + offset;
        let st = if line.starts_with("+++") || line.starts_with("---") || line.starts_with("diff ") {
            t.base.add_modifier(Modifier::BOLD)
        } else if line.starts_with('+') {
            t.info
        } else if line.starts_with('-') {
            t.error
        } else if line.starts_with("@@") {
            t.matched
        } else {
            t.base
        };
        let mut overlays: Vec<(usize, usize, Style)> = Vec::new();
        if let Some((s, e)) = c.selection_line_range(line_idx)
            && s < e
        {
            overlays.push((s, e, t.selection));
        }
        lines.push(Line::from(styled_line(line, &[], t, st, left, row_w, tab, &overlays)));
    }
    f.render_widget(Paragraph::new(lines), inner);
    if let Some(m) = sb {
        let id = ScrollbarId::DrawerCommit;
        draw_scrollbar(f, t, t.base, id, m, app.is_dragging_scrollbar(id), hits);
    }
}

fn draw_hit_preview(f: &mut Frame, app: &App, area: Rect) {
    let t = &app.theme;
    let active = app.drawer.active();
    let target: Option<(String, usize)> = match active {
        Tab::References | Tab::Grep => {
            app.drawer.list(active).selected().map(|h| (h.rel_path.to_string(), h.line as usize))
        }
        Tab::CallGraph | Tab::Uml => app
            .drawer
            .graph(active)
            .selected()
            .and_then(|r| r.target.as_ref())
            .map(|tgt| (tgt.rel_path.clone(), tgt.line as usize)),
        Tab::Commit => None,
    };
    let title = target.as_ref().map(|(p, l)| format!(" {p}:{} ", l + 1)).unwrap_or_else(|| " preview ".into());
    let block = pane_block(t, vec![Span::styled(text::sanitize_inline(&title), t.title)], None, false);
    let inner = block.inner(area);
    f.render_widget(block, area);
    let Some((rel, line)) = target else { return };
    let Some(buf) = app.buffers.peek(&app.root.join(&rel)) else {
        f.render_widget(Paragraph::new("press Enter to open").style(t.dim), inner);
        return;
    };
    let rows = inner.height as usize;
    let first = line.saturating_sub(rows / 3);
    f.render_widget(Paragraph::new(preview_lines(app, &buf, first, rows, inner.width as usize, Some(line))), inner);
}

fn draw_definition_preview(f: &mut Frame, app: &App, area: Rect) {
    let t = &app.theme;
    let target = app.preview.target.clone();
    let title = match &target {
        Some(p) => {
            let n = if p.total > 1 { format!(" 1/{}", p.total) } else { String::new() };
            format!(
                " {} {} — {}:{} · {}{n} ",
                p.cand.kind.label(),
                p.cand.display_name(),
                p.cand.rel_path,
                p.cand.line + 1,
                p.provenance.label()
            )
        }
        None => " definition preview ".into(),
    };
    let block = pane_block(
        t,
        vec![Span::styled(text::sanitize_inline(&title), t.title)],
        Some(Line::from(Span::styled(" Space p:close ", t.dim))),
        false,
    );
    let inner = block.inner(area);
    f.render_widget(block, area);
    let Some(p) = target else {
        f.render_widget(Paragraph::new("move the cursor onto an identifier").style(t.dim), inner);
        return;
    };
    let Some(buf) = app.buffers.peek(&p.cand.path) else {
        let msg = match &app.preview.error {
            Some(e) => format!("preview unavailable: {}", text::sanitize_inline(e)),
            None => "loading preview…".into(),
        };
        f.render_widget(Paragraph::new(msg).style(t.dim), inner);
        return;
    };
    let first = p.cand.line.saturating_sub(1);
    f.render_widget(
        Paragraph::new(preview_lines(app, &buf, first, inner.height as usize, inner.width as usize, Some(p.cand.line))),
        inner,
    );
}

// ----- status bar, prompt, which-key ----------------------------------------------------

fn draw_status(f: &mut Frame, app: &App, area: Rect, hits: &mut Vec<Region>) {
    let t = &app.theme;
    let width = area.width as usize;
    if let Some(p) = &app.prompt {
        let prefix = match p.kind {
            PromptKind::Command => ":",
            PromptKind::Search(true) => "/",
            PromptKind::Search(false) => "?",
            PromptKind::Grep => "grep (regex)> ",
            PromptKind::Filter => "filter (!x excludes)> ",
            PromptKind::GotoLine => "goto line> ",
        };
        let shown = format!("{prefix}{}", text::sanitize_inline(&p.text));
        let cur = text::clamp_to_boundary(&p.text, p.cursor);
        let before = text::sanitize_inline(&p.text[..cur]);
        let x = (text::line_width(prefix, 4) + text::line_width(&before, 4)).min(width.saturating_sub(1));
        f.render_widget(Paragraph::new(clip(&shown, width)).style(t.status), area);
        f.set_cursor_position((area.x + x as u16, area.y));
        return;
    }
    let mode = if app.focus == Focus::Drawer
        && app.layout.drawer
        && app.drawer.active() == Tab::Commit
        && app.drawer.commit.selection.is_some()
    {
        " VISUAL "
    } else if app.is_markdown_preview() {
        " PREVIEW "
    } else {
        match app.code.visual {
            Some((_, true)) => " V-LINE ",
            Some((_, false)) => " VISUAL ",
            None => " NORMAL ",
        }
    };
    // (priority, text, style): lower priority numbers are dropped first.
    let mut left: Vec<(u8, String, Style)> = vec![(9, mode.into(), t.status_mode)];
    if let Some(buf) = &app.code.buf {
        if app.is_markdown_preview() {
            let total = app.code.md_cache.total_lines();
            let rows = app.code.rows.max(1);
            let max_scroll = total.saturating_sub(rows);
            let pos = if max_scroll == 0 {
                "All".to_string()
            } else if app.code.md_scroll == 0 {
                "Top".to_string()
            } else if app.code.md_scroll >= max_scroll {
                "Bot".to_string()
            } else {
                let pct = ((app.code.md_scroll * 100) / max_scroll).clamp(1, 99);
                format!("{pct}%")
            };
            left.push((
                8,
                format!(" {}  L{}  {} ", text::sanitize_inline(&app.rel(&buf.path)), app.code.cur.line + 1, pos),
                t.status,
            ));
        } else {
            left.push((
                8,
                format!(
                    " {}:{}:{} ",
                    text::sanitize_inline(&app.rel(&buf.path)),
                    app.code.cur.line + 1,
                    buf.char_col_1based(app.code.cur.line, app.code.cur.col, app.tab_width())
                ),
                t.status,
            ));
        }
        let lang_name = if app.is_markdown_file() { "Markdown" } else { buf.lang.name() };
        left.push((3, format!(" {lang_name} "), t.status));
    }
    if !app.keys.pending.is_empty() || app.keys.count.is_some() {
        let c = app.keys.count.map(|c| c.to_string()).unwrap_or_default();
        left.push((7, format!(" {c}{} ", app.keys.pending.join("")), t.info));
    }
    if let Some(toast) = &app.toast {
        let st = match toast.level {
            Level::Info => t.info,
            Level::Warn => t.warn,
            Level::Error => t.error,
        };
        left.push((7, format!(" {} ", toast.text), st));
    }
    let mut right: Vec<(u8, String, Style, Option<HitTarget>)> = Vec::new();
    if let Some((i, n)) = app.search_position() {
        right.push((6, format!(" [{i}/{n}] "), t.info, None));
    }
    right.push((4, format!(" {} ", index_text(app)), t.dim.patch(t.status), None));
    let badge = app.lsp.status_badge(app.code.buf.as_ref().map(|b| b.lang));
    let badge_text = if badge.busy { format!(" {} {} ", spinner(), badge.text.trim()) } else { badge.text };
    let badge_style = if badge.exact {
        t.matched.patch(t.status)
    } else if badge.busy {
        t.info
    } else {
        t.heuristic
    };
    right.push((5, badge_text, badge_style, Some(HitTarget::StatusLsp)));
    right.push((1, " F1 help ".into(), t.dim.patch(t.status), Some(HitTarget::StatusHelp)));
    let left_total = |v: &[(u8, String, Style)]| v.iter().map(|s| text::line_width(&s.1, 4)).sum::<usize>();
    let right_total =
        |v: &[(u8, String, Style, Option<HitTarget>)]| v.iter().map(|s| text::line_width(&s.1, 4)).sum::<usize>();
    while left_total(&left) + right_total(&right) > width {
        let lowest = left.iter().map(|s| s.0).chain(right.iter().map(|s| s.0)).min().unwrap_or(9);
        if lowest >= 9 {
            break;
        }
        if let Some(i) = right.iter().position(|s| s.0 == lowest) {
            right.remove(i);
        } else if let Some(i) = left.iter().position(|s| s.0 == lowest) {
            left.remove(i);
        }
    }
    let lw = left_total(&left);
    let rw = right_total(&right);
    let pad = width.saturating_sub(lw + rw);
    let mut rx = area.x.saturating_add((lw + pad) as u16);
    for (_, s, _, target) in &right {
        let sw = text::line_width(s, 4) as u16;
        if let Some(tgt) = *target {
            let r = Rect::new(rx, area.y, sw, 1).intersection(area);
            if !r.is_empty() {
                hits.push(Region::new(r, tgt));
            }
        }
        rx = rx.saturating_add(sw);
    }
    let mut spans: Vec<Span> = left.into_iter().map(|(_, s, st)| Span::styled(s, st)).collect();
    spans.push(Span::styled(" ".repeat(pad), t.status));
    spans.extend(right.into_iter().map(|(_, s, st, _)| Span::styled(s, st)));
    f.render_widget(Paragraph::new(Line::from(spans)).style(t.status), area);
}

fn draw_which_key(f: &mut Frame, app: &App, status: Rect) {
    if app.keys.pending.is_empty() || app.keys.since.is_none_or(|s| Instant::now().duration_since(s) < WHICH_KEY_DELAY)
    {
        return;
    }
    let items = app.keys.continuations();
    if items.is_empty() {
        return;
    }
    let t = &app.theme;
    let cell = 30usize;
    let cols = (status.width as usize / cell).max(1);
    let rows = items.len().div_ceil(cols).min(8);
    let area =
        Rect { x: status.x, y: status.y.saturating_sub(rows as u16 + 2), width: status.width, height: rows as u16 + 2 };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(t.border_focus)
        .style(t.popup)
        .title(Span::styled(format!(" {} … ", app.keys.pending.join(" ")), t.title_focus));
    let inner = block.inner(area);
    f.render_widget(Clear, area);
    f.render_widget(block, area);
    let mut lines = Vec::new();
    for r in 0..rows {
        let mut spans = Vec::new();
        for c in 0..cols {
            if let Some((k, d)) = items.get(c * rows + r) {
                spans.push(Span::styled(format!("{k:>9} "), t.matched));
                spans.push(Span::styled(format!("{:<width$}", clip(d, cell - 10), width = cell - 10), t.popup));
            }
        }
        lines.push(Line::from(spans));
    }
    f.render_widget(Paragraph::new(lines), inner);
}

// ----- overlays -------------------------------------------------------------------------

pub(super) fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width.saturating_sub(2));
    let h = h.min(area.height.saturating_sub(2));
    Rect { x: area.x + (area.width - w) / 2, y: area.y + (area.height - h) / 2, width: w, height: h }
}

fn draw_picker(f: &mut Frame, app: &App, area: Rect, hits: &mut Vec<Region>) {
    let Some(Overlay::Picker(p)) = &app.overlay else { return };
    let t = &app.theme;
    let is_themes = p.kind == PickerKind::Themes;
    let box_area = if is_themes {
        let w = THEME_PICKER_WIDTH.min(area.width.saturating_sub(2)).max(20.min(area.width));
        let h = u16::try_from(p.all.len())
            .unwrap_or(u16::MAX)
            .saturating_add(4)
            .min(area.height.saturating_sub(3))
            .max(6.min(area.height));
        let x = area.x + area.width.saturating_sub(w + 1);
        let y = area.y + u16::from((app.cfg.ui.menu_bar && area.height >= 3) || area.height > h.saturating_add(2));
        Rect::new(x, y, w, h).intersection(area)
    } else {
        let pw = 140.min((((area.width as usize) * 9) / 10) as u16);
        let ph = 34.min((((area.height as usize) * 8) / 10) as u16);
        centered(area, pw, ph)
    };
    f.render_widget(Clear, box_area);
    hits.push(Region::new(box_area, HitTarget::PickerFrame));
    let show_preview = box_area.width >= 90 && !is_themes && p.kind != PickerKind::MarkdownLinks;
    let (list_area, prev_area) = if show_preview {
        let [l, r] = Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(box_area);
        (l, Some(r))
    } else {
        (box_area, None)
    };
    let busy = if p.busy { format!(" {}", spinner()) } else { String::new() };
    let bottom_hint = if is_themes {
        " Enter:keep Esc:revert "
    } else if p.kind == PickerKind::MarkdownLinks {
        " Enter:follow Esc:cancel Ctrl-j/k:move "
    } else if p.kind == PickerKind::EntryPoints {
        " Enter:open Ctrl-g:flow Ctrl-x:unpin Esc:cancel Ctrl-j/k:move "
    } else if p.kind == PickerKind::CallSites {
        " Enter:use site Esc:cancel Ctrl-j/k:move Alt-j/k:scroll preview "
    } else {
        " Enter:open Esc:cancel Ctrl-j/k:move Alt-j/k:scroll preview "
    };
    let block = pane_block(
        t,
        vec![Span::styled(format!(" {}{busy} ", text::sanitize_inline(&p.title)), t.title_focus)],
        None,
        true,
    )
    .title_bottom(Line::from(Span::styled(bottom_hint, t.dim)));
    let inner = block.inner(list_area);
    f.render_widget(block, list_area);
    let [input, list] = Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(inner);
    let prompt = format!("> {}", text::sanitize_inline(&p.input));
    f.render_widget(Paragraph::new(prompt.clone()).style(t.base.add_modifier(Modifier::BOLD)), input);
    if input.width > 0 {
        f.set_cursor_position((
            input.x + text::line_width(&prompt, 4).min(input.width.saturating_sub(1) as usize) as u16,
            input.y,
        ));
    }
    let width = list.width as usize;
    let height = list.height as usize;
    let start = list_start(p.view_top, p.sel, p.items.len(), height);
    let sb = ScrollbarMetrics::compute(app.cfg.ui.scrollbars, list, p.items.len(), height, start);
    let row_w = width.saturating_sub(usize::from(sb.is_some()));
    hits.push(Region::new(list, HitTarget::PickerList { first: start }));
    let mut lines = Vec::new();
    if p.items.is_empty() {
        let msg = match p.kind {
            PickerKind::Symbols if p.input.is_empty() => "type to search indexed symbols",
            PickerKind::Files if p.input.is_empty() => "type to search files (recent files appear here)",
            PickerKind::EntryPoints if p.busy => "discovering entry points…",
            PickerKind::EntryPoints if app.entries.error.is_some() => "entry discovery unavailable (index error)",
            PickerKind::EntryPoints if p.input.is_empty() => "no entry points found",
            _ if p.busy => "searching…",
            _ => "no matches",
        };
        lines.push(Line::from(Span::styled(msg, t.dim)));
    }
    for (i, item) in p.items.iter().enumerate().skip(start).take(height) {
        let sel = i == p.sel;
        let base = if sel { t.base.patch(t.list_selected) } else { t.base };
        let label = clip(&item.label, row_w.saturating_sub(2));
        let mut spans = vec![Span::styled(if sel { "▌" } else { " " }, base.patch(t.matched))];
        let (dir_end, _) = label.rfind('/').map(|i| (i + 1, ())).unwrap_or((0, ()));
        for (byte, ch) in label.char_indices() {
            let mut st = if p.kind == PickerKind::Files && byte < dir_end { base.patch(t.dim) } else { base };
            if item.matches.contains(&byte) {
                st = st.patch(t.matched);
            }
            spans.push(Span::styled(ch.to_string(), st));
        }
        let used = label.chars().count() + 1;
        if !item.detail.is_empty() && used + 2 < row_w {
            spans.push(Span::styled(format!("  {}", clip(&item.detail, row_w - used - 2)), base.patch(t.dim)));
        }
        lines.push(Line::from(spans));
    }
    let list_text = Rect::new(list.x, list.y, row_w as u16, list.height);
    f.render_widget(Paragraph::new(lines), list_text);
    if let Some(m) = sb {
        let id = ScrollbarId::PickerList;
        draw_scrollbar(f, t, t.base, id, m, app.is_dragging_scrollbar(id), hits);
    }
    if let Some(r) = prev_area {
        hits.push(Region::new(r, HitTarget::PickerPreview));
        draw_picker_preview(f, app, r, hits);
    }
}

fn draw_picker_preview(f: &mut Frame, app: &App, area: Rect, hits: &mut Vec<Region>) {
    let Some(Overlay::Picker(p)) = &app.overlay else { return };
    let t = &app.theme;
    let block = pane_block(t, vec![Span::styled(" preview ", t.title)], None, false);
    let inner = block.inner(area);
    f.render_widget(block, area);
    let Some(item) = p.items.get(p.sel) else { return };
    let Some(path) = &item.path else { return };
    // Files are loaded off the UI thread (`App::sync_picker_preview`); drawing never
    // touches the file system.
    let message = |text: String, style| Paragraph::new(text::sanitize_inline(&text)).style(style);
    let buf = match app.buffers.peek(path) {
        Some(b) => b,
        None => match app.picker_preview.as_ref().filter(|pv| &pv.path == path).map(|pv| &pv.file) {
            Some(PreviewFile::Ready(b)) => b.clone(),
            Some(PreviewFile::TooLarge) => {
                f.render_widget(message("large file: press Enter to open".into(), t.dim), inner);
                return;
            }
            Some(PreviewFile::Failed(e)) => {
                f.render_widget(message(format!("cannot read: {e}"), t.error), inner);
                return;
            }
            Some(PreviewFile::Loading) | None => {
                f.render_widget(message("loading…".into(), t.dim), inner);
                return;
            }
        },
    };
    if buf.binary {
        f.render_widget(Paragraph::new("binary file").style(t.dim), inner);
        return;
    }
    let rows = inner.height as usize;
    let target = item.pos.map(|(l, _)| l);
    let (first, _) = preview_window(target, rows, buf.line_count(), p.preview_scroll);
    let eff_total = buf.line_count().max(first.saturating_add(rows));
    let sb = ScrollbarMetrics::compute(app.cfg.ui.scrollbars, inner, eff_total, rows, first);
    let text_w = (inner.width as usize).saturating_sub(usize::from(sb.is_some()));
    let text_area = Rect::new(inner.x, inner.y, text_w as u16, inner.height);
    f.render_widget(Paragraph::new(preview_lines(app, &buf, first, rows, text_w, target)), text_area);
    if let Some(m) = sb {
        let id = ScrollbarId::PickerPreview;
        draw_scrollbar(f, t, t.base, id, m, app.is_dragging_scrollbar(id), hits);
    }
}

fn draw_hover(f: &mut Frame, app: &App, code: Rect, hits: &mut Vec<Region>) {
    let Some(Overlay::Hover(h)) = &app.overlay else { return };
    if code.width < 24 || code.height < 5 {
        return;
    }
    let t = &app.theme;
    let width = 90.min(code.width.saturating_sub(4)).max(20);
    let body: Vec<(String, bool)> =
        h.doc.iter().map(|d| (d.clone(), true)).chain(h.sig.iter().map(|s| (s.clone(), false))).collect();
    let height =
        (body.len().min(u16::MAX as usize) as u16).saturating_add(2).min(16).min(code.height.saturating_sub(2)).max(3);
    let rel_line = app.code.cur.line.saturating_sub(app.code.top).min(code.height as usize) as u16;
    let cursor_row = code.y.saturating_add(1).saturating_add(rel_line);
    let y = if cursor_row.saturating_add(1).saturating_add(height) <= code.y.saturating_add(code.height) {
        cursor_row.saturating_add(1)
    } else {
        cursor_row.saturating_sub(height).max(code.y)
    };
    let area = Rect { x: code.x.saturating_add(2), y, width, height }.intersection(f.area());
    if area.width < 6 || area.height < 3 {
        return;
    }
    f.render_widget(Clear, area);
    let hint = if h.focused { " j/k:scroll Esc:close " } else { " K:focus Esc:close " };
    let block = pane_block(
        t,
        vec![Span::styled(format!(" {} ", clip(&h.title, area.width as usize - 4)), t.title_focus)],
        None,
        h.focused,
    )
    .style(t.popup)
    .title_bottom(Line::from(Span::styled(hint, t.dim)));
    let inner = block.inner(area);
    f.render_widget(block, area);
    let vh = inner.height as usize;
    let max_scroll = body.len().saturating_sub(vh);
    let cur_scroll = h.scroll.min(max_scroll);
    hits.push(Region::new(area, HitTarget::Hover { max_scroll }));
    let sb = ScrollbarMetrics::compute(app.cfg.ui.scrollbars, inner, body.len(), vh, cur_scroll);
    let text_w = (inner.width as usize).saturating_sub(usize::from(sb.is_some()));
    let lines: Vec<Line> = body
        .iter()
        .skip(cur_scroll)
        .take(vh)
        .map(|(s, doc)| {
            let st = if *doc {
                t.popup.patch(t.syntax(crate::model::HighlightKind::DocComment))
            } else {
                t.popup.add_modifier(Modifier::BOLD)
            };
            Line::from(Span::styled(clip(s.trim_end(), text_w), st))
        })
        .collect();
    let _ = h.lang;
    let text_area = Rect::new(inner.x, inner.y, text_w as u16, inner.height);
    f.render_widget(Paragraph::new(lines), text_area);
    if let Some(m) = sb {
        let id = ScrollbarId::Hover;
        draw_scrollbar(f, t, t.popup, id, m, app.is_dragging_scrollbar(id), hits);
    }
}

fn draw_help(f: &mut Frame, app: &App, area: Rect, hits: &mut Vec<Region>) {
    let Some(Overlay::Help { scroll }) = &app.overlay else { return };
    let t = &app.theme;
    let r = centered(area, HELP_WIDTH, area.height.saturating_sub(4));
    f.render_widget(Clear, r);
    let block = pane_block(t, vec![Span::styled(" Key bindings ", t.title_focus)], None, true)
        .style(t.popup)
        .title_bottom(Line::from(Span::styled(" j/k:scroll Esc:close ", t.dim)));
    let inner = block.inner(r);
    f.render_widget(block, r);
    let mut lines: Vec<Line> = Vec::new();
    for cat in [Category::Motion, Category::Navigate, Category::Search, Category::Panes, Category::Other] {
        lines.push(Line::from(Span::styled(cat.title(), t.matched.add_modifier(Modifier::UNDERLINED))));
        let mut seen: Vec<&str> = Vec::new();
        for b in BINDINGS.iter().filter(|b| b.category == cat) {
            if seen.contains(&b.desc) {
                continue;
            }
            seen.push(b.desc);
            let keys: Vec<String> = BINDINGS
                .iter()
                .filter(|o| o.desc == b.desc && o.category == cat)
                .map(|o| o.keys.replace(' ', ""))
                .collect();
            lines.push(Line::from(vec![
                Span::styled(format!("  {:<24}", keys.join(", ")), t.popup.add_modifier(Modifier::BOLD)),
                Span::styled(b.desc, t.popup),
            ]));
        }
        lines.push(Line::from(""));
    }
    lines.push(Line::from(Span::styled("In panes", t.matched.add_modifier(Modifier::UNDERLINED))));
    for s in PANE_HELP {
        lines.push(Line::from(Span::styled(s, t.popup)));
    }
    let vh = inner.height as usize;
    let total = lines.len();
    let max_scroll = total.saturating_sub(vh);
    hits.push(Region::new(r, HitTarget::Help { max_scroll }));
    let skip = (*scroll).min(max_scroll);
    let sb = ScrollbarMetrics::compute(app.cfg.ui.scrollbars, inner, total, vh, skip);
    let text_area = Rect::new(inner.x, inner.y, inner.width.saturating_sub(u16::from(sb.is_some())), inner.height);
    f.render_widget(Paragraph::new(lines.into_iter().skip(skip).take(vh).collect::<Vec<_>>()), text_area);
    if let Some(m) = sb {
        let id = ScrollbarId::Help;
        draw_scrollbar(f, t, t.popup, id, m, app.is_dragging_scrollbar(id), hits);
    }
}

fn draw_lsp_status(f: &mut Frame, app: &App, area: Rect, hits: &mut Vec<Region>) {
    let Some(Overlay::LspStatus { lines, scroll }) = &app.overlay else { return };
    let t = &app.theme;
    let w = 84.min(area.width.saturating_sub(4)).max(36);
    let h = (lines.len() as u16 + 2).min(area.height.saturating_sub(4)).max(6);
    let r = centered(area, w, h);
    f.render_widget(Clear, r);
    let block = pane_block(t, vec![Span::styled(" Language Servers (LSP) ", t.title_focus)], None, true)
        .style(t.popup)
        .title_bottom(Line::from(Span::styled(" j/k:scroll Esc/q:close ", t.dim)));
    let inner = block.inner(r);
    f.render_widget(block, r);
    let vh = inner.height as usize;
    let max_scroll = lines.len().saturating_sub(vh);
    hits.push(Region::new(r, HitTarget::LspStatus { max_scroll }));
    let skip = (*scroll).min(max_scroll);
    let sb = ScrollbarMetrics::compute(app.cfg.ui.scrollbars, inner, lines.len(), vh, skip);
    let text_w = (inner.width as usize).saturating_sub(usize::from(sb.is_some()));
    let body: Vec<Line> =
        lines.iter().skip(skip).take(vh).map(|s| Line::from(Span::styled(clip(s, text_w), t.popup))).collect();
    let text_area = Rect::new(inner.x, inner.y, text_w as u16, inner.height);
    f.render_widget(Paragraph::new(body), text_area);
    if let Some(m) = sb {
        let id = ScrollbarId::LspStatus;
        draw_scrollbar(f, t, t.popup, id, m, app.is_dragging_scrollbar(id), hits);
    }
}

fn draw_confirm_export(f: &mut Frame, app: &App, area: Rect, hits: &mut Vec<Region>) {
    let Some(Overlay::ConfirmExport(p)) = &app.overlay else { return };
    let t = &app.theme;
    let r = centered(area, 76.min(area.width.saturating_sub(4)).max(32), 7);
    f.render_widget(Clear, r);
    hits.push(Region::new(r, HitTarget::ConfirmExport));
    let block = pane_block(t, vec![Span::styled(" Confirm workspace write ", t.warn)], None, true)
        .style(t.popup)
        .title_bottom(Line::from(Span::styled(" y:Write  n/Esc:Cancel ", t.dim)));
    let inner = block.inner(r);
    f.render_widget(block, r);
    let w = inner.width as usize;
    let path = text::sanitize_inline(&p.dest.display().to_string());
    let b_write = " [y] Write ";
    let b_cancel = " [n] Cancel ";
    let lines = vec![
        Line::from(Span::styled(
            clip(&format!("Destination is inside the active workspace ({}):", p.format_label), w),
            t.popup,
        )),
        Line::from(Span::styled(clip(&path, w), t.warn.add_modifier(Modifier::BOLD))),
        Line::from(""),
        Line::from(vec![
            Span::styled(b_write, t.info.add_modifier(Modifier::BOLD)),
            Span::raw("  "),
            Span::styled(b_cancel, t.dim),
        ]),
    ];
    f.render_widget(Paragraph::new(lines), inner);
    if inner.height >= 4 {
        let btn_y = inner.y + 3;
        let ww = text::line_width(b_write, 4) as u16;
        let w_rect = Rect::new(inner.x, btn_y, ww, 1).intersection(inner);
        if !w_rect.is_empty() {
            hits.push(Region::new(w_rect, HitTarget::ConfirmExportWrite));
        }
        let cx = inner.x.saturating_add(ww + 2);
        let cw = text::line_width(b_cancel, 4) as u16;
        let c_rect = Rect::new(cx, btn_y, cw, 1).intersection(inner);
        if !c_rect.is_empty() {
            hits.push(Region::new(c_rect, HitTarget::ConfirmExportCancel));
        }
    }
}

/// Width of the help overlay, borders included.
const HELP_WIDTH: u16 = 100;

/// The help overlay's "In panes" section. Each line fits inside the overlay
/// (`HELP_WIDTH` minus the borders).
const PANE_HELP: [&str; 15] = [
    "  Files/Outline: j/k move · Enter/l open · h collapse · Tab switch · q close",
    "  Drawer: j/k move · Enter open · / filter (!x) · w All/W/R · [ ] tab · ]q [q step · q close",
    "  Graphs: d dir · m UML detail · +/- depth · f center · o drill/sites · n noise · p pin",
    "          ,/. route (Entry Path) · s show · R refresh · v canvas · y yank · x export · q close",
    "  2D Canvas (Space G): Tab/S-Tab node · hjkl/drag pan · ,/. route · Enter jump · Esc/q close",
    "  AI panel: j/k/G/g scroll · r regen · c clear · y copy · m model · S settings · i ask · q close",
    "  Pickers: type to filter · Ctrl-j/k move · Alt-j/k scroll preview · Enter open · Esc cancel",
    "  Mouse: wheel scrolls · click focuses/opens · right-click menu · Ctrl/Alt+click = gd · F10 bar",
    "         drag selects code/diff (y copies, m +/-), pans canvas, scrolls bars, or resizes borders",
    "  Commands: :N  :e(dit)  :reload  :reindex  :blame  :graph  :uml  :export-graph[!]  :q",
    "            :entries[!]  :entry-pin  :entry-unpin  :entry-flow  :entry-path  :export-routes[!]",
    "            :graph-pin  :graph-refresh  :trust  :untrust  :lsp  :ai-config  :settings",
    "            :model [id]  :ai-clear  :sticky  :rnu  :noh  :theme [name]  :mouse",
    "            :menubar  :scrollbars  :markdown",
    "  Entry Path (gp): static possible paths · ,/. switch route · o pick call site · ]q/[q wrap",
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::theme::{ColorMode, Theme};

    #[test]
    fn help_lines_fit_inside_the_help_overlay() {
        use unicode_width::UnicodeWidthStr;
        let inner = usize::from(HELP_WIDTH) - 2;
        for s in PANE_HELP {
            assert!(s.width() <= inner, "{} columns > {inner}: {s}", s.width());
        }
        for b in BINDINGS {
            // `draw_help` pads the keys to 24 columns after a 2-column indent.
            let row = 2 + b.keys.replace(' ', "").width().max(24) + b.desc.width();
            assert!(row <= inner, "{row} columns > {inner}: {} {}", b.keys, b.desc);
        }
    }

    #[test]
    fn styled_line_clips_and_sanitizes() {
        let (theme, _) = Theme::named("ansi", ColorMode::Ansi16);
        let spans = styled_line("\tab\u{1b}c漢d", &[], &theme, Style::default(), 0, 12, 4, &[]);
        let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "    ab^[c漢d");
        let spans = styled_line("abcdef", &[], &theme, Style::default(), 2, 3, 4, &[]);
        let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "cde");
        // A wide character straddling the left edge becomes a space.
        let spans = styled_line("漢x", &[], &theme, Style::default(), 1, 2, 4, &[]);
        let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, " x");
    }

    #[test]
    fn clip_respects_width() {
        assert_eq!(clip("hello world", 5), "hell…");
        assert_eq!(clip("hi", 5), "hi");
        assert_eq!(clip("a\u{202e}b", 20), "a<U+202E>b");
    }

    /// The viewport far right on a long line with thousands of overlays must not cost
    /// (columns left of the viewport) x (overlays).
    #[test]
    fn styled_line_far_right_with_many_overlays_is_fast() {
        let (theme, _) = Theme::named("ansi", ColorMode::Ansi16);
        let line = "function a(){return 1};".repeat(5_000);
        let overlays: Vec<(usize, usize, Style)> =
            line.match_indices("return").map(|(s, w)| (s, s + w.len(), theme.word)).collect();
        let t = std::time::Instant::now();
        let spans = styled_line(&line, &[], &theme, Style::default(), line.len() - 150, 150, 4, &overlays);
        let took = t.elapsed();
        assert_eq!(spans.iter().map(|s| s.content.chars().count()).sum::<usize>(), 150);
        assert!(
            took < std::time::Duration::from_millis(if cfg!(debug_assertions) { 500 } else { 100 }),
            "styled_line took {took:?}"
        );
        // Same text and styles as a straightforward render of the visible part.
        let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, &line[line.len() - 150..]);
        assert!(spans.iter().any(|s| s.content.contains("return") && s.style == Style::default().patch(theme.word)));
    }

    #[test]
    fn visible_bytes_maps_columns_with_tabs_and_wide_chars() {
        assert_eq!(text::visible_bytes("abcdef", 2, 3, 4), (2, 5, 2));
        assert_eq!(text::visible_bytes("\tab", 2, 3, 4), (0, 2, 0), "a tab straddling the left edge is visible");
        assert_eq!(text::visible_bytes("漢字x", 1, 2, 4), (0, 6, 0));
        assert_eq!(text::visible_bytes("ab", 5, 3, 4), (2, 2, 2), "nothing visible past the end");
    }
}
