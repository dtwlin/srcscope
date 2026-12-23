//! Mouse support: regions recorded by the renderer for hit-testing, and the handler.
//!
//! Every mouse action maps to something the keyboard can already do (no mouse-only
//! features): the wheel scrolls like `Ctrl-e`/`Ctrl-y` or moves list selections like
//! `j`/`k`, a click focuses a pane and places the cursor or opens an item, Ctrl+click
//! or Alt+click is `gd`, and a drag selects text like `v` (copy with `y`).

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;

use super::super::scrollbar::{ScrollbarHit, ScrollbarId, offset_to_scroll};
use super::context_menu::{ContextMenuState, build_menu};
use super::graph::{GraphCanvasState, GraphViewMode};
use super::menu_bar::MenuBarItem;
use super::picker::scroll_preview;
use super::{App, Focus, Level, Overlay, PromptKind, SideTab, Tab};
use crate::tui::keys::Action;
use crate::tui::view::{self, Cursor};

/// Lines (or list rows) per wheel notch.
const WHEEL_LINES: isize = 3;
/// Columns per horizontal wheel notch (touchpads, or Shift+wheel).
const WHEEL_COLS: isize = 6;

/// Resizable border between two adjacent panes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edge {
    Sidebar,
    Drawer,
    Ai,
}

/// What a screen region shows. The renderer records one `Region` per clickable area
/// each frame; later regions (overlays) are on top.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HitTarget {
    /// One top-level item in the 1-row application menu bar.
    MenuBar(MenuBarItem),
    /// Code pane border, title, or the welcome screen.
    CodeFrame,
    /// Clickable `[←N` back badge in the code pane top border.
    JumpBack,
    /// Clickable `→M]` forward badge in the code pane top border.
    JumpForward,
    /// Clickable `[MD Preview]` / `[MD Raw]` badge in the code pane top border.
    CodeModeBadge,
    /// Rendered Markdown document body (main code pane in preview mode).
    MarkdownBody {
        max_scroll: usize,
        margin_x: u16,
        rev: u64,
    },
    /// Code text rows; `gutter` columns of line numbers precede the text.
    CodeText {
        gutter: u16,
        rev: u64,
    },
    /// A sticky scope header showing `line`.
    Sticky {
        line: usize,
        rev: u64,
    },
    SidebarFrame,
    SidebarTab(SideTab),
    /// Sidebar rows; the first row shows item `first`.
    SidebarList {
        first: usize,
    },
    DrawerFrame,
    DrawerTab(Tab),
    /// Drawer result rows; the first row shows result `first` of the filtered view.
    DrawerList {
        first: usize,
    },
    /// Selectable commit diff text rows in the `[Commit]` drawer tab.
    CommitText {
        req: u64,
    },
    /// The definition preview (`Space p`).
    DefinitionPreview,
    /// The drawer's preview of the selected result.
    HitPreview,
    PickerFrame,
    PickerList {
        first: usize,
    },
    PickerPreview,
    Hover {
        max_scroll: usize,
    },
    Help {
        max_scroll: usize,
    },
    LspStatus {
        max_scroll: usize,
    },
    ConfirmExport,
    ConfirmExportWrite,
    ConfirmExportCancel,
    /// Clickable LSP badge in the bottom status bar.
    StatusLsp,
    /// Clickable `F1 help` badge in the bottom status bar.
    StatusHelp,
    /// Draggable seam between two adjacent panes (left-drag resizes; wheel/right-click pass through).
    Divider(Edge),
    /// Minimal 1-column vertical scrollbar (drag thumb, page track, Shift+Click jump; wheel/right-click pass through).
    Scrollbar(ScrollbarHit),
    AiFrame,
    AiModelBadge,
    AiBody {
        max_scroll: usize,
    },
    AiInput,
    ModelPickerFrame,
    ModelPickerRefresh,
    ModelPickerList {
        first: usize,
    },
    ConfirmAiFrame,
    ConfirmAiAlways,
    ConfirmAiSession,
    ConfirmAiCancel,
    SettingsFrame,
    SettingsRow {
        row: usize,
    },
    SettingsSave,
    SettingsCancel,
    GraphCanvasFrame,
    /// Interactive 2D box-and-arrow graph canvas viewport (drawer or full-screen `Space G`).
    GraphCanvas {
        tab: Tab,
        full_screen: bool,
        pan_x: usize,
        pan_y: usize,
    },
    /// Clickable previous-route arrow (`‹`) in the Entry Path status bar.
    GraphRoutePrev {
        full_screen: bool,
    },
    /// Clickable next-route arrow (`›`) in the Entry Path status bar.
    GraphRouteNext {
        full_screen: bool,
    },
    /// Clickable multi-site count badge (`[N sites (o)]`) on an Entry Path tree row.
    GraphHopSites {
        route_idx: usize,
        hop_idx: usize,
        full_screen: bool,
    },
    ContextMenuFrame,
    ContextMenuList {
        depth: usize,
        first: usize,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    pub rect: Rect,
    pub target: HitTarget,
}

impl Region {
    pub fn new(rect: Rect, target: HitTarget) -> Region {
        Region { rect, target }
    }

    fn contains(&self, x: u16, y: u16) -> bool {
        x >= self.rect.x && x < self.rect.x + self.rect.width && y >= self.rect.y && y < self.rect.y + self.rect.height
    }

    /// Row of `y` inside the region.
    pub(super) fn row_index(&self, y: u16) -> usize {
        self.row(y)
    }

    fn row(&self, y: u16) -> usize {
        y.saturating_sub(self.rect.y) as usize
    }
}

/// An active left-button drag (text selection in code or commit diff view, 2D canvas pan,
/// pane border resize, or scrollbar thumb).
#[derive(Clone, Copy, Debug)]
pub(super) enum DragState {
    Code {
        anchor: Cursor,
        rect: Rect,
        gutter: u16,
        rev: u64,
    },
    Commit {
        anchor: Cursor,
        rect: Rect,
        req: u64,
    },
    Canvas {
        tab: Tab,
        last_x: u16,
        last_y: u16,
    },
    Resize {
        edge: Edge,
    },
    Scrollbar {
        id: ScrollbarId,
        track_y: u16,
        track_h: u16,
        thumb_len: u16,
        grab_offset: u16,
        max_scroll: usize,
        start_y: u16,
        moved: bool,
    },
}

fn step(sel: usize, delta: isize, len: usize) -> usize {
    if len == 0 { 0 } else { (sel as isize + delta).clamp(0, len as isize - 1) as usize }
}

fn is_panel_scrollbar(id: ScrollbarId) -> bool {
    matches!(
        id,
        ScrollbarId::Code { .. }
            | ScrollbarId::Markdown { .. }
            | ScrollbarId::SidebarFiles
            | ScrollbarId::SidebarOutline
            | ScrollbarId::DrawerList(_)
            | ScrollbarId::DrawerGraphTree(_)
            | ScrollbarId::DrawerCommit
            | ScrollbarId::GraphCanvas(_)
            | ScrollbarId::Ai
    )
}

impl App {
    /// Topmost region under `(x, y)`.
    fn hit(&self, x: u16, y: u16) -> Option<Region> {
        self.hits.iter().rev().find(|r| r.contains(x, y)).copied()
    }

    /// Topmost non-divider, non-scrollbar region under `(x, y)` so wheel scrolling passes through.
    fn hit_passthrough(&self, x: u16, y: u16) -> Option<Region> {
        self.hits
            .iter()
            .rev()
            .find(|r| r.contains(x, y) && !matches!(r.target, HitTarget::Divider(_) | HitTarget::Scrollbar(_)))
            .copied()
    }

    /// True while the user is actively dragging `id`'s scrollbar thumb.
    pub fn is_dragging_scrollbar(&self, id: ScrollbarId) -> bool {
        matches!(self.drag, Some(DragState::Scrollbar { id: cur, .. }) if cur == id)
    }

    /// Turns mouse support on or off (`:mouse [on|off]`); the run loop applies it.
    pub(super) fn set_mouse_mode(&mut self, arg: &str) {
        let on = match arg {
            "" | "toggle" => !self.mouse,
            "on" | "1" | "true" => true,
            "off" | "0" | "false" => false,
            other => return self.toast(Level::Warn, format!("usage: :mouse [on|off] (got '{other}')")),
        };
        self.mouse = on;
        self.mouse_request = Some(on);
        self.drag = None;
        let msg = if on {
            "mouse on: hold Shift to select text with the terminal (set [ui] mouse in config.toml to keep it)"
        } else {
            "mouse off: the terminal's own text selection works directly"
        };
        self.toast(Level::Info, msg.into());
    }

    /// True when the terminal should report pointer hover motion (DEC mode 1003), currently
    /// enabled only while a right-click context menu is open so normal browsing stays quiet.
    pub fn wants_mouse_hover(&self) -> bool {
        self.mouse && matches!(self.overlay, Some(Overlay::ContextMenu(_)))
    }

    pub fn handle_mouse(&mut self, ev: MouseEvent) {
        if !self.mouse {
            return;
        }
        let (x, y) = (ev.column, ev.row);
        let in_context_menu = matches!(self.overlay, Some(Overlay::ContextMenu(_)));
        match ev.kind {
            // Pointer hover updates context-menu selection without dirtying unless the row changes.
            MouseEventKind::Moved if in_context_menu => {
                let hit = self.hit(x, y);
                return self.context_menu_mouse(ev, hit);
            }
            // Plain motion is not requested outside context menus; ignore without redrawing.
            MouseEventKind::Moved => return,
            MouseEventKind::Up(_) => return self.end_drag(),
            // Active drags (e.g. ContextMenu scrollbar thumb) take precedence over menu hover-drag.
            MouseEventKind::Drag(MouseButton::Left) if self.drag.is_some() => return self.drag_to(x, y),
            MouseEventKind::Drag(MouseButton::Left | MouseButton::Right) if in_context_menu => {
                let hit = self.hit(x, y);
                return self.context_menu_mouse(ev, hit);
            }
            MouseEventKind::Drag(_) => return,
            _ => {}
        }
        self.dirty = true;
        self.keys.clear();
        let hit = self.hit(x, y);
        let is_wheel = matches!(
            ev.kind,
            MouseEventKind::ScrollDown
                | MouseEventKind::ScrollUp
                | MouseEventKind::ScrollLeft
                | MouseEventKind::ScrollRight
        );
        let overlay_hit = if is_wheel { self.hit_passthrough(x, y) } else { hit };
        let down = matches!(ev.kind, MouseEventKind::Down(_));
        if down && let Some(p) = self.prompt.take() {
            // A click leaves the command line: a live filter keeps what was typed,
            // other prompts are cancelled (like Esc).
            if p.kind == PromptKind::Filter {
                self.apply_filter(p.text);
            }
        }
        if matches!(ev.kind, MouseEventKind::Down(MouseButton::Left))
            && let Some(Region { rect, target: HitTarget::Scrollbar(sb) }) = hit
        {
            if self.scrollbar_belongs_to_overlay(sb.id) {
                self.scrollbar_down(sb, rect, y, ev.modifiers);
                return;
            }
            if matches!(self.overlay, None | Some(Overlay::Hover(_))) && is_panel_scrollbar(sb.id) {
                self.overlay = None;
                self.scrollbar_down(sb, rect, y, ev.modifiers);
                self.preview_touch();
                self.sync_blame_viewport();
                return;
            }
        }
        match &self.overlay {
            Some(Overlay::Picker(_)) => return self.picker_mouse(ev, overlay_hit),
            Some(Overlay::Help { .. }) => return self.help_mouse(ev, overlay_hit),
            Some(Overlay::LspStatus { .. }) => return self.lsp_status_mouse(ev, overlay_hit),
            Some(Overlay::ConfirmExport(_)) => {
                if down {
                    let left = matches!(ev.kind, MouseEventKind::Down(MouseButton::Left));
                    match hit.map(|r| r.target) {
                        Some(HitTarget::ConfirmExportWrite) if left => self.confirm_export_accept(),
                        Some(HitTarget::ConfirmExportCancel) if left => self.confirm_export_cancel(),
                        Some(
                            HitTarget::ConfirmExport | HitTarget::ConfirmExportWrite | HitTarget::ConfirmExportCancel,
                        ) => {}
                        _ => self.confirm_export_cancel(),
                    }
                }
                return;
            }
            Some(Overlay::ModelPicker(_)) => return self.model_picker_mouse(ev, overlay_hit),
            Some(Overlay::ConfirmAiSend(_)) => return self.confirm_ai_mouse(ev, overlay_hit),
            Some(Overlay::Settings(_)) => return self.settings_mouse(ev, overlay_hit),
            Some(Overlay::GraphCanvas(state)) => {
                let state = *state;
                return self.graph_canvas_mouse(ev, overlay_hit, state);
            }
            Some(Overlay::ContextMenu(_)) => return self.context_menu_mouse(ev, overlay_hit),
            Some(Overlay::Hover(_)) => {
                if let Some(Region { target: HitTarget::Hover { max_scroll }, .. }) = overlay_hit {
                    return self.hover_mouse(ev, max_scroll);
                }
                // Like any key, using the mouse elsewhere closes the hover.
                self.overlay = None;
            }
            None => {}
        }
        let shift = ev.modifiers.contains(KeyModifiers::SHIFT);
        match ev.kind {
            MouseEventKind::ScrollDown if shift => self.wheel_cols(self.hit_passthrough(x, y), WHEEL_COLS),
            MouseEventKind::ScrollUp if shift => self.wheel_cols(self.hit_passthrough(x, y), -WHEEL_COLS),
            MouseEventKind::ScrollDown => self.wheel(self.hit_passthrough(x, y), WHEEL_LINES),
            MouseEventKind::ScrollUp => self.wheel(self.hit_passthrough(x, y), -WHEEL_LINES),
            MouseEventKind::ScrollRight => self.wheel_cols(self.hit_passthrough(x, y), WHEEL_COLS),
            MouseEventKind::ScrollLeft => self.wheel_cols(self.hit_passthrough(x, y), -WHEEL_COLS),
            MouseEventKind::Down(MouseButton::Left) => self.click(hit, x, y, ev.modifiers),
            MouseEventKind::Down(MouseButton::Right) => self.open_context_menu_at(x, y, None),
            _ => {}
        }
        self.preview_touch();
        self.sync_blame_viewport();
    }

    // ----- wheel -----------------------------------------------------------------------

    fn raw_code_rev_matches(&self, rev: u64) -> bool {
        !self.is_markdown_preview() && self.code.buf.as_ref().is_some_and(|b| b.rev == rev && !b.binary && !b.too_large)
    }

    fn commit_text_req_matches(&self, req: u64) -> bool {
        self.layout.drawer
            && self.drawer.active() == Tab::Commit
            && self.drawer.commit.req == req
            && !self.drawer.commit.busy
            && !self.drawer.commit.lines.is_empty()
    }

    fn wheel(&mut self, hit: Option<Region>, delta: isize) {
        let Some(r) = hit else { return };
        match r.target {
            HitTarget::MarkdownBody { max_scroll, rev, .. }
                if self.is_markdown_preview()
                    && self.code.md_pending_line.is_none()
                    && self.code.buf.as_ref().is_some_and(|b| b.rev == rev)
                    && self.code.md_cache.rev() == rev =>
            {
                self.scroll_markdown_lines(max_scroll, delta)
            }
            HitTarget::CodeFrame | HitTarget::CodeModeBadge | HitTarget::JumpBack | HitTarget::JumpForward
                if self.is_markdown_preview() =>
            {
                if self.code.md_pending_line.is_some() {
                    return;
                }
                let cur_rev = self.code.buf.as_ref().map(|b| b.rev);
                let max = self
                    .last_frame(|t| match t {
                        HitTarget::MarkdownBody { max_scroll, rev, .. } if Some(rev) == cur_rev => Some(max_scroll),
                        _ => None,
                    })
                    .or_else(|| {
                        (Some(self.code.md_cache.rev()) == cur_rev)
                            .then(|| self.code.md_cache.total_lines().saturating_sub(self.code.rows.max(1)))
                    });
                if let Some(max) = max {
                    self.scroll_markdown_lines(max, delta);
                }
            }
            HitTarget::MarkdownBody { .. } | HitTarget::CodeText { .. } | HitTarget::Sticky { .. }
                if self.is_markdown_preview() => {}
            HitTarget::CodeText { rev, .. } | HitTarget::Sticky { rev, .. } | HitTarget::MarkdownBody { rev, .. } => {
                if self.raw_code_rev_matches(rev) {
                    self.scroll_code_lines(delta);
                }
            }
            HitTarget::CodeFrame | HitTarget::CodeModeBadge | HitTarget::JumpBack | HitTarget::JumpForward => {
                if self.code.buf.as_ref().is_some_and(|b| !b.binary && !b.too_large) {
                    self.scroll_code_lines(delta);
                }
            }
            HitTarget::SidebarFrame | HitTarget::SidebarTab(_) | HitTarget::SidebarList { .. } => {
                match self.layout.side_tab {
                    SideTab::Files => {
                        self.tree.sel = step(self.tree.sel, delta, self.tree.rows.len());
                        self.tree.view_top = None;
                    }
                    SideTab::Outline => {
                        let n = self.outline().len();
                        self.outline_sel = step(self.outline_sel, delta, n);
                        self.outline_top = None;
                    }
                }
            }
            HitTarget::DrawerFrame
            | HitTarget::DrawerTab(_)
            | HitTarget::DrawerList { .. }
            | HitTarget::CommitText { .. }
            | HitTarget::GraphHopSites { .. }
            | HitTarget::GraphRoutePrev { .. }
            | HitTarget::GraphRouteNext { .. } => match self.drawer.active() {
                Tab::References | Tab::Grep => {
                    let list = self.drawer.list_mut(self.drawer.active());
                    list.sel = step(list.sel, delta, list.view.len());
                    list.view_top = None;
                }
                t @ (Tab::CallGraph | Tab::Uml) => {
                    if self.graph_is_canvas_active(t, false) {
                        self.drawer.graph_mut(t).pan_by(0, delta);
                    } else {
                        let pane = self.drawer.graph_mut(t);
                        pane.sel = step(pane.sel, delta, pane.rows.len());
                        pane.tree_top = None;
                        pane.sync_active_route_from_tree_sel();
                    }
                }
                Tab::Commit => self.scroll_commit_lines(delta, None),
            },
            HitTarget::GraphCanvas { tab, .. } => self.drawer.graph_mut(tab).pan_by(0, delta),
            HitTarget::AiBody { max_scroll } => self.ai_wheel(max_scroll, delta),
            HitTarget::AiFrame | HitTarget::AiModelBadge | HitTarget::AiInput => {
                let max = self
                    .last_frame(|t| match t {
                        HitTarget::AiBody { max_scroll } => Some(max_scroll),
                        _ => None,
                    })
                    .unwrap_or(0);
                self.ai_wheel(max, delta);
            }
            _ => {}
        }
    }

    fn wheel_cols(&mut self, hit: Option<Region>, delta: isize) {
        match hit.map(|r| r.target) {
            Some(HitTarget::CodeFrame)
                if !self.is_markdown_preview() && self.code.buf.as_ref().is_some_and(|b| !b.binary && !b.too_large) =>
            {
                self.scroll_code_cols(delta);
            }
            Some(HitTarget::CodeText { rev, .. } | HitTarget::Sticky { rev, .. }) if self.raw_code_rev_matches(rev) => {
                self.scroll_code_cols(delta);
            }
            Some(HitTarget::CommitText { req }) if self.commit_text_req_matches(req) => {
                self.scroll_commit_cols(delta);
            }
            Some(HitTarget::DrawerFrame)
                if self.layout.drawer
                    && self.drawer.active() == Tab::Commit
                    && !self.drawer.commit.busy
                    && !self.drawer.commit.lines.is_empty() =>
            {
                self.scroll_commit_cols(delta);
            }
            Some(HitTarget::GraphCanvas { tab, .. }) => self.drawer.graph_mut(tab).pan_by(delta, 0),
            _ => {}
        }
    }

    /// Scrolls the Markdown preview body by `delta` rendered rows and keeps `code.cur.line`
    /// synced to the top visible source line.
    fn scroll_markdown_lines(&mut self, max_scroll: usize, delta: isize) {
        self.code.md_pending_line = None;
        let next = if delta >= 0 {
            self.code.md_scroll.saturating_add(delta as usize).min(max_scroll)
        } else {
            self.code.md_scroll.min(max_scroll).saturating_sub(delta.unsigned_abs())
        };
        self.code.md_scroll = next;
        if let Some(buf) = &self.code.buf
            && self.code.md_cache.rev() == buf.rev
        {
            let src = self.code.md_cache.source_line_for_row(next).min(buf.line_count().saturating_sub(1));
            self.code.cur = Cursor::new(src, 0);
        }
    }

    /// Scrolls the code view like `Ctrl-e`/`Ctrl-y`: the cursor stays on its line unless
    /// that line leaves the window.
    pub(super) fn scroll_code_lines(&mut self, delta: isize) {
        let Some(buf) = self.code.buf.as_ref() else { return };
        let last = buf.line_count().saturating_sub(1);
        let top = (self.code.top as isize + delta).clamp(0, last as isize) as usize;
        self.set_code_top(top);
    }

    /// Sets `code.top` directly (used by wheel scrolling and scrollbar drag/paging), clamping
    /// `code.cur` onto the nearest visible line if it leaves the viewport.
    fn set_code_top(&mut self, top: usize) {
        let Some(buf) = self.code.buf.clone() else { return };
        let last = buf.line_count().saturating_sub(1);
        let rows = self.code.rows.max(1);
        let top = top.min(last);
        self.code.top = top;
        let (lo, hi) = (top, (top + rows - 1).min(last));
        let c = self.code.cur;
        if c.line < lo || c.line > hi {
            let tab = self.tab_width();
            let want = self.code.want_x.unwrap_or_else(|| buf.display_col(c.line, c.col, tab));
            let delta = c.line.clamp(lo, hi) as isize - c.line as isize;
            self.code.cur = view::vertical(&buf, c, delta, want, tab);
            self.code.want_x = Some(want);
        }
    }

    /// Scrolls the code view sideways, keeping the cursor visible (like `zl`/`zh`).
    fn scroll_code_cols(&mut self, delta: isize) {
        let Some(buf) = self.code.buf.clone() else { return };
        let tab = self.tab_width();
        let cols = self.code.cols.max(1);
        let left = (self.code.left as isize + delta).max(0) as usize;
        self.code.left = left;
        let c = self.code.cur;
        let x = buf.display_col(c.line, c.col, tab);
        if x < left || x >= left + cols {
            let col = buf.byte_at_display_col(c.line, x.clamp(left, left + cols - 1), tab);
            self.code.cur = view::clamp(&buf, Cursor::new(c.line, col));
            self.code.want_x = None;
        }
    }

    // ----- clicks ----------------------------------------------------------------------

    fn click(&mut self, hit: Option<Region>, x: u16, y: u16, mods: KeyModifiers) {
        let Some(r) = hit else {
            self.ai.input_focused = false;
            return;
        };
        if r.target != HitTarget::AiInput {
            self.ai.input_focused = false;
        }
        if !matches!(r.target, HitTarget::MenuBar(_) | HitTarget::Divider(_) | HitTarget::StatusLsp) {
            self.cancel_cursor_lsp_requests();
        }
        match r.target {
            HitTarget::MenuBar(which) => self.open_bar_menu(which, None),
            HitTarget::CodeFrame => self.focus = Focus::Code,
            HitTarget::JumpBack => {
                self.focus = Focus::Code;
                self.do_action(Action::JumpBack, None);
            }
            HitTarget::JumpForward => {
                self.focus = Focus::Code;
                self.do_action(Action::JumpForward, None);
            }
            HitTarget::StatusLsp => self.open_lsp_badge_menu(r.rect.x, r.rect.y),
            HitTarget::StatusHelp => self.do_action(Action::Help, None),
            HitTarget::Divider(edge) => {
                if !self.layout.zoom {
                    self.drag = Some(DragState::Resize { edge });
                }
            }
            HitTarget::CodeModeBadge => {
                self.focus = Focus::Code;
                self.toggle_markdown_preview(None);
            }
            HitTarget::MarkdownBody { margin_x, rev, .. } => {
                self.focus = Focus::Code;
                let rel_x = x.saturating_sub(r.rect.x);
                if self.is_markdown_preview()
                    && self.code.md_pending_line.is_none()
                    && self.code.buf.as_ref().is_some_and(|b| b.rev == rev)
                    && self.code.md_cache.rev() == rev
                    && rel_x >= margin_x
                {
                    let col = usize::from(rel_x - margin_x);
                    let row = self.code.md_scroll.saturating_add(r.row(y));
                    if let Some(dest) = self.code.md_cache.link_at(row, col).map(str::to_string) {
                        self.follow_markdown_link(&dest);
                    }
                }
            }
            HitTarget::CodeText { gutter, rev } => {
                self.focus = Focus::Code;
                if !self.raw_code_rev_matches(rev) {
                    return;
                }
                let Some(pos) = self.code_pos(r.rect, gutter, x, y) else { return };
                self.code.cur = pos;
                self.code.want_x = None;
                self.code.visual = None;
                if mods.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) {
                    self.goto_definition(false);
                } else {
                    self.drag = Some(DragState::Code { anchor: pos, rect: r.rect, gutter, rev });
                }
            }
            HitTarget::Sticky { line, rev } => {
                self.focus = Focus::Code;
                if !self.raw_code_rev_matches(rev) {
                    return;
                }
                if let Some(buf) = self.code.buf.clone() {
                    self.record_jump();
                    self.code.visual = None;
                    let line = line.min(buf.line_count().saturating_sub(1));
                    self.code.cur = view::clamp(&buf, Cursor::new(line, view::first_non_blank(&buf, line)));
                    self.code.want_x = None;
                }
            }
            HitTarget::SidebarFrame => self.focus = Focus::Sidebar,
            HitTarget::SidebarTab(tab) => {
                self.focus = Focus::Sidebar;
                self.layout.side_tab = tab;
                if tab == SideTab::Outline {
                    self.sync_outline_selection();
                }
            }
            HitTarget::SidebarList { first } => {
                self.focus = Focus::Sidebar;
                self.click_sidebar_item(first + r.row(y));
            }
            HitTarget::DrawerFrame => self.focus = Focus::Drawer,
            HitTarget::DrawerTab(tab) => {
                self.focus = Focus::Drawer;
                self.drag = None;
                self.drawer.tab = Some(tab);
                if matches!(tab, Tab::CallGraph | Tab::Uml) {
                    self.drawer.last_graph_tab = Some(tab);
                }
            }
            HitTarget::CommitText { req } => {
                self.focus = Focus::Drawer;
                if !self.commit_text_req_matches(req) {
                    return;
                }
                self.drawer.commit.selection = None;
                let Some(pos) = self.commit_pos(r.rect, x, y) else { return };
                self.drag = Some(DragState::Commit { anchor: pos, rect: r.rect, req });
            }
            HitTarget::DrawerList { first } => {
                self.focus = Focus::Drawer;
                let active = self.drawer.active();
                let i = first + r.row(y);
                match active {
                    Tab::References | Tab::Grep => {
                        let list = self.drawer.list_mut(active);
                        if i < list.view.len() {
                            list.sel = i;
                            // Like `]q`: open the result but stay in the drawer for the next one.
                            self.open_selected_hit(false);
                        }
                    }
                    Tab::CallGraph | Tab::Uml => {
                        let len = self.drawer.graph(active).rows.len();
                        if i < len {
                            let pane = self.drawer.graph_mut(active);
                            pane.sel = i;
                            pane.sync_active_route_from_tree_sel();
                            self.open_selected_graph_row(active, false);
                        }
                    }
                    Tab::Commit => {}
                }
            }
            HitTarget::DefinitionPreview => {
                if let Some(t) = self.preview.target.clone() {
                    self.jump_to(&t.cand.path, t.cand.line, t.cand.col);
                    self.focus = Focus::Code;
                }
            }
            HitTarget::HitPreview => self.open_selected_hit(true),
            HitTarget::AiFrame | HitTarget::AiBody { .. } => self.focus = Focus::Ai,
            HitTarget::AiModelBadge => {
                self.focus = Focus::Ai;
                self.open_model_picker(false);
            }
            HitTarget::AiInput => {
                self.focus = Focus::Ai;
                self.ai.input_focused = true;
            }
            HitTarget::GraphCanvas { tab, pan_x, pan_y, .. } => {
                self.focus = Focus::Drawer;
                self.click_graph_canvas(tab, r.rect, pan_x, pan_y, x, y, mods, None);
            }
            HitTarget::GraphRoutePrev { .. } => {
                self.focus = Focus::Drawer;
                self.select_entry_route(-1);
            }
            HitTarget::GraphRouteNext { .. } => {
                self.focus = Focus::Drawer;
                self.select_entry_route(1);
            }
            HitTarget::GraphHopSites { route_idx, hop_idx, .. } => {
                self.focus = Focus::Drawer;
                if let Some(pos) = self
                    .drawer
                    .call_graph
                    .rows
                    .iter()
                    .position(|row| row.route_idx == Some(route_idx) && row.hop_idx == Some(hop_idx))
                {
                    let pane = &mut self.drawer.call_graph;
                    pane.sel = pos;
                    pane.sync_active_route_from_tree_sel();
                }
                self.open_call_site_chooser(route_idx, hop_idx, None);
            }
            HitTarget::PickerFrame
            | HitTarget::PickerList { .. }
            | HitTarget::PickerPreview
            | HitTarget::Scrollbar(_)
            | HitTarget::Hover { .. }
            | HitTarget::Help { .. }
            | HitTarget::LspStatus { .. }
            | HitTarget::ConfirmExport
            | HitTarget::ConfirmExportWrite
            | HitTarget::ConfirmExportCancel
            | HitTarget::ModelPickerFrame
            | HitTarget::ModelPickerRefresh
            | HitTarget::ModelPickerList { .. }
            | HitTarget::ConfirmAiFrame
            | HitTarget::ConfirmAiAlways
            | HitTarget::ConfirmAiSession
            | HitTarget::ConfirmAiCancel
            | HitTarget::SettingsFrame
            | HitTarget::SettingsRow { .. }
            | HitTarget::SettingsSave
            | HitTarget::SettingsCancel
            | HitTarget::GraphCanvasFrame
            | HitTarget::ContextMenuFrame
            | HitTarget::ContextMenuList { .. } => {}
        }
    }

    /// Buffer position under a point of the code text region.
    fn code_pos(&self, rect: Rect, gutter: u16, x: u16, y: u16) -> Option<Cursor> {
        let buf = self.code.buf.as_ref()?;
        let line = (self.code.top + y.saturating_sub(rect.y) as usize).min(buf.line_count().saturating_sub(1));
        let rel = x.saturating_sub(rect.x);
        let disp = if rel < gutter { 0 } else { (rel - gutter) as usize + self.code.left };
        let col = buf.byte_at_display_col(line, disp, self.tab_width());
        Some(view::clamp(buf, Cursor::new(line, col)))
    }

    /// Commit-diff line and byte column under a point of the `[Commit]` text region.
    fn commit_pos(&self, rect: Rect, x: u16, y: u16) -> Option<Cursor> {
        let c = &self.drawer.commit;
        if c.lines.is_empty() {
            return None;
        }
        let max_scroll = c.max_scroll(Some(rect.height as usize));
        let top = c.scroll.min(max_scroll);
        let line = (top + y.saturating_sub(rect.y) as usize).min(c.lines.len() - 1);
        let disp = x.saturating_sub(rect.x) as usize + c.left;
        let col = crate::text::byte_at_display_col(&c.lines[line], disp, self.tab_width());
        c.clamp_cursor(Cursor::new(line, col))
    }

    pub(super) fn click_sidebar_item(&mut self, i: usize) {
        match self.layout.side_tab {
            SideTab::Files => {
                let Some(row) = self.tree.rows.get(i).cloned() else { return };
                self.tree.sel = i;
                if row.more > 0 {
                    return;
                }
                if row.dir {
                    if !self.tree.expanded.remove(&row.path) {
                        self.tree.expanded.insert(row.path.clone());
                    }
                    self.rebuild_tree();
                } else {
                    // Focus stays in the tree (like a single click in an IDE's explorer).
                    self.open_path(&row.path, None, true);
                }
            }
            SideTab::Outline => {
                let target = self.outline().get(i).map(|(_, s)| (s.line as usize, s.col as usize));
                if let (Some((l, c)), Some(buf)) = (target, self.code.buf.clone()) {
                    self.outline_sel = i;
                    self.jump_to(&buf.path, l, c);
                }
            }
        }
    }

    // ----- drag selection ----------------------------------------------------------------

    fn drag_to(&mut self, x: u16, y: u16) {
        let Some(drag) = self.drag else { return };
        match drag {
            DragState::Code { anchor, rect, gutter, rev } => {
                if self.overlay.is_some() || !self.raw_code_rev_matches(rev) {
                    self.drag = None;
                    return;
                }
                if rect.height == 0 {
                    return;
                }
                // Dragging past the top or bottom edge scrolls one line per reported move.
                let y = if y < rect.y {
                    self.scroll_code_lines(-1);
                    rect.y
                } else if y >= rect.y + rect.height {
                    self.scroll_code_lines(1);
                    rect.y + rect.height - 1
                } else {
                    y
                };
                let Some(pos) = self.code_pos(rect, gutter, x, y) else { return };
                self.code.cur = pos;
                self.code.want_x = None;
                self.code.visual = (pos != anchor).then_some((anchor, false));
                self.dirty = true;
            }
            DragState::Commit { anchor, rect, req } => {
                if self.overlay.is_some() || !self.commit_text_req_matches(req) {
                    self.drag = None;
                    return;
                }
                if rect.height == 0 {
                    return;
                }
                // Dragging past the top or bottom edge scrolls one line per reported move.
                let y = if y < rect.y {
                    self.scroll_commit_lines(-1, Some(rect.height as usize));
                    rect.y
                } else if y >= rect.y + rect.height {
                    self.scroll_commit_lines(1, Some(rect.height as usize));
                    rect.y + rect.height - 1
                } else {
                    y
                };
                let Some(pos) = self.commit_pos(rect, x, y) else { return };
                self.drawer.commit.selection = (pos != anchor).then_some((anchor, pos));
                self.dirty = true;
            }
            DragState::Canvas { tab, last_x, last_y } => {
                if self.overlay.as_ref().is_some_and(|o| !matches!(o, Overlay::GraphCanvas(_))) {
                    self.drag = None;
                    return;
                }
                let dx = last_x as isize - x as isize;
                let dy = last_y as isize - y as isize;
                self.drag = Some(DragState::Canvas { tab, last_x: x, last_y: y });
                if dx != 0 || dy != 0 {
                    self.drawer.graph_mut(tab).pan_by(dx, dy);
                    self.dirty = true;
                }
            }
            DragState::Resize { edge } => {
                if self.overlay.is_some() || self.layout.zoom {
                    self.drag = None;
                    return;
                }
                match edge {
                    Edge::Sidebar => {
                        let next = x.clamp(16, 80);
                        if self.layout.sidebar_width != next {
                            self.layout.sidebar_width = next;
                            self.dirty = true;
                        }
                    }
                    Edge::Drawer => {
                        let status_y = self.last_height.saturating_sub(1);
                        let next = status_y.saturating_sub(y).clamp(5, 60);
                        if self.layout.drawer_height != next {
                            self.layout.drawer_height = next;
                            self.dirty = true;
                        }
                    }
                    Edge::Ai => {
                        let next = self.last_width.saturating_sub(x).clamp(36, 100);
                        if self.layout.ai_width != next {
                            self.layout.ai_width = next;
                            self.dirty = true;
                        }
                    }
                }
            }
            DragState::Scrollbar { id, track_y, track_h, thumb_len, grab_offset, max_scroll, start_y, moved } => {
                if !self.scrollbar_is_valid_for_drag(id) {
                    self.drag = None;
                    return;
                }
                if !moved && y == start_y {
                    return;
                }
                self.drag = Some(DragState::Scrollbar {
                    id,
                    track_y,
                    track_h,
                    thumb_len,
                    grab_offset,
                    max_scroll,
                    start_y,
                    moved: true,
                });
                let live_max = self.scrollbar_live_max(id, max_scroll);
                let pos = offset_to_scroll(track_y, track_h, thumb_len, grab_offset, y, live_max);
                self.set_scrollbar_pos(id, pos, live_max);
                if matches!(id, ScrollbarId::Code { .. }) {
                    self.sync_blame_viewport();
                }
                self.dirty = true;
            }
        }
    }

    fn end_drag(&mut self) {
        match self.drag.take() {
            Some(DragState::Code { .. }) if self.code.visual.is_some() => {
                // The status bar shows VISUAL; explain the keys once per session.
                if !self.drag_hint_shown {
                    self.drag_hint_shown = true;
                    self.toast(Level::Info, "selection: y copies, Esc clears".into());
                }
                self.dirty = true;
            }
            Some(DragState::Commit { .. }) if self.drawer.commit.selected_text().is_some() => {
                if !self.drag_hint_shown {
                    self.drag_hint_shown = true;
                    self.toast(Level::Info, "selection: y copies, Esc clears".into());
                }
                self.dirty = true;
            }
            Some(DragState::Scrollbar { .. }) => {
                self.dirty = true;
            }
            _ => {}
        }
    }

    // ----- scrollbars --------------------------------------------------------------------

    fn scrollbar_belongs_to_overlay(&self, id: ScrollbarId) -> bool {
        match (&self.overlay, id) {
            (Some(Overlay::Picker(_)), ScrollbarId::PickerList | ScrollbarId::PickerPreview) => true,
            (Some(Overlay::ModelPicker(_)), ScrollbarId::ModelPicker) => true,
            (Some(Overlay::Settings(_)), ScrollbarId::Settings) => true,
            (Some(Overlay::Help { .. }), ScrollbarId::Help) => true,
            (Some(Overlay::LspStatus { .. }), ScrollbarId::LspStatus) => true,
            (Some(Overlay::Hover(_)), ScrollbarId::Hover) => true,
            (Some(Overlay::ContextMenu(_)), ScrollbarId::ContextMenu { .. }) => true,
            (Some(Overlay::GraphCanvas(st)), ScrollbarId::GraphCanvas(t) | ScrollbarId::DrawerGraphTree(t)) => {
                st.tab == t
            }
            _ => false,
        }
    }

    fn scrollbar_is_valid_for_drag(&self, id: ScrollbarId) -> bool {
        let context_ok = match &self.overlay {
            None => is_panel_scrollbar(id),
            _ => self.scrollbar_belongs_to_overlay(id),
        };
        if !context_ok {
            return false;
        }
        match id {
            ScrollbarId::Code { rev } => self.raw_code_rev_matches(rev),
            ScrollbarId::Markdown { rev } => {
                self.is_markdown_preview()
                    && self.code.buf.as_ref().is_some_and(|b| b.rev == rev)
                    && self.code.md_cache.rev() == rev
            }
            _ => true,
        }
    }

    fn scrollbar_live_max(&self, id: ScrollbarId, captured_max: usize) -> usize {
        match id {
            ScrollbarId::Code { .. } => {
                self.code.buf.as_ref().map_or(0, |b| captured_max.min(b.line_count().saturating_sub(1)))
            }
            ScrollbarId::Markdown { .. } => {
                captured_max.min(self.code.md_cache.total_lines().saturating_sub(self.code.rows.max(1)))
            }
            ScrollbarId::SidebarFiles => captured_max.min(self.tree.rows.len().saturating_sub(1)),
            ScrollbarId::SidebarOutline => captured_max.min(self.outline().len().saturating_sub(1)),
            ScrollbarId::DrawerList(tab) => captured_max.min(self.drawer.list(tab).view.len().saturating_sub(1)),
            ScrollbarId::DrawerGraphTree(tab) => captured_max.min(self.drawer.graph(tab).rows.len().saturating_sub(1)),
            ScrollbarId::DrawerCommit => captured_max.min(self.drawer.commit.lines.len().saturating_sub(1)),
            ScrollbarId::GraphCanvas(tab) => self
                .drawer
                .graph(tab)
                .canvas
                .as_ref()
                .map_or(0, |lay| lay.height.saturating_sub(self.drawer.graph(tab).canvas_view.1 as usize)),
            _ => captured_max,
        }
    }

    fn scrollbar_current_pos(&self, id: ScrollbarId, max_scroll: usize) -> Option<usize> {
        match id {
            ScrollbarId::Code { rev } => self.raw_code_rev_matches(rev).then_some(self.code.top.min(max_scroll)),
            ScrollbarId::Markdown { rev } => (self.is_markdown_preview()
                && self.code.buf.as_ref().is_some_and(|b| b.rev == rev)
                && self.code.md_cache.rev() == rev)
                .then_some(self.code.md_scroll.min(max_scroll)),
            ScrollbarId::SidebarFiles => {
                let first = self.tree.view_top.or_else(|| {
                    self.last_frame(|t| match t {
                        HitTarget::SidebarList { first } => Some(first),
                        _ => None,
                    })
                });
                Some(first.unwrap_or(0).min(max_scroll))
            }
            ScrollbarId::SidebarOutline => {
                let first = self.outline_top.or_else(|| {
                    self.last_frame(|t| match t {
                        HitTarget::SidebarList { first } => Some(first),
                        _ => None,
                    })
                });
                Some(first.unwrap_or(0).min(max_scroll))
            }
            ScrollbarId::DrawerList(tab) => {
                let first = self.drawer.list(tab).view_top.or_else(|| {
                    self.last_frame(|t| match t {
                        HitTarget::DrawerList { first } => Some(first),
                        _ => None,
                    })
                });
                Some(first.unwrap_or(0).min(max_scroll))
            }
            ScrollbarId::DrawerGraphTree(tab) => {
                let first = self.drawer.graph(tab).tree_top.or_else(|| {
                    self.last_frame(|t| match t {
                        HitTarget::DrawerList { first } => Some(first),
                        _ => None,
                    })
                });
                Some(first.unwrap_or(0).min(max_scroll))
            }
            ScrollbarId::DrawerCommit => Some(self.drawer.commit.scroll.min(max_scroll)),
            ScrollbarId::GraphCanvas(tab) => Some(self.drawer.graph(tab).canvas_pan.1.min(max_scroll)),
            ScrollbarId::Ai => Some(self.ai.scroll.min(max_scroll)),
            ScrollbarId::PickerList => match &self.overlay {
                Some(Overlay::Picker(p)) => {
                    let first = p.view_top.or_else(|| {
                        self.last_frame(|t| match t {
                            HitTarget::PickerList { first } => Some(first),
                            _ => None,
                        })
                    });
                    Some(first.unwrap_or(0).min(max_scroll))
                }
                _ => None,
            },
            ScrollbarId::PickerPreview => {
                let (first, _) = self.picker_preview_pos_and_base()?;
                Some(first.min(max_scroll))
            }
            ScrollbarId::ModelPicker => match &self.overlay {
                Some(Overlay::ModelPicker(mp)) => Some(mp.scroll.min(max_scroll)),
                _ => None,
            },
            ScrollbarId::Settings => match &self.overlay {
                Some(Overlay::Settings(s)) => Some(s.scroll.min(max_scroll)),
                _ => None,
            },
            ScrollbarId::Help => match &self.overlay {
                Some(Overlay::Help { scroll }) => Some((*scroll).min(max_scroll)),
                _ => None,
            },
            ScrollbarId::LspStatus => match &self.overlay {
                Some(Overlay::LspStatus { scroll, .. }) => Some((*scroll).min(max_scroll)),
                _ => None,
            },
            ScrollbarId::Hover => match &self.overlay {
                Some(Overlay::Hover(h)) => Some(h.scroll.min(max_scroll)),
                _ => None,
            },
            ScrollbarId::ContextMenu { depth } => match &self.overlay {
                Some(Overlay::ContextMenu(m)) if depth == 0 => Some(m.scroll.min(max_scroll)),
                Some(Overlay::ContextMenu(m)) => m.sub.as_ref().map(|s| s.scroll.min(max_scroll)),
                _ => None,
            },
        }
    }

    fn picker_preview_pos_and_base(&self) -> Option<(usize, isize)> {
        let Some(Overlay::Picker(p)) = &self.overlay else { return None };
        let pane = self.hits.iter().rev().find(|r| r.target == HitTarget::PickerPreview)?;
        let rows = usize::from(pane.rect.height.saturating_sub(2));
        let item = p.items.get(p.sel)?;
        let path = item.path.as_ref()?;
        let buf = self.buffers.peek(path).or_else(|| match &self.picker_preview {
            Some(super::PickerPreview { path: pp, file: super::PreviewFile::Ready(b) }) if pp == path => {
                Some(b.clone())
            }
            _ => None,
        })?;
        if buf.binary {
            return None;
        }
        let target = item.pos.map(|(l, _)| l);
        let base = target.unwrap_or(0).saturating_sub(rows / 3) as isize;
        let (first, _) = super::preview_window(target, rows, buf.line_count(), p.preview_scroll);
        Some((first, base))
    }

    fn scrollbar_down(&mut self, sb: ScrollbarHit, rect: Rect, y: u16, mods: KeyModifiers) {
        self.ai.input_focused = false;
        match sb.id {
            ScrollbarId::Code { .. } | ScrollbarId::Markdown { .. } => self.focus = Focus::Code,
            ScrollbarId::SidebarFiles | ScrollbarId::SidebarOutline => self.focus = Focus::Sidebar,
            ScrollbarId::DrawerList(_) | ScrollbarId::DrawerCommit => self.focus = Focus::Drawer,
            ScrollbarId::DrawerGraphTree(_) | ScrollbarId::GraphCanvas(_)
                if !matches!(self.overlay, Some(Overlay::GraphCanvas(_))) =>
            {
                self.focus = Focus::Drawer;
            }
            ScrollbarId::Ai => self.focus = Focus::Ai,
            ScrollbarId::Hover => {
                if let Some(Overlay::Hover(h)) = &mut self.overlay {
                    h.focused = true;
                }
            }
            ScrollbarId::Settings => {
                if let Some(Overlay::Settings(s)) = &mut self.overlay {
                    s.editing = false;
                }
            }
            _ => {}
        }
        let Some(cur_pos) = self.scrollbar_current_pos(sb.id, sb.max_scroll) else { return };
        let rel_y = y.saturating_sub(rect.y);
        if mods.contains(KeyModifiers::SHIFT) {
            let grab_offset = sb.thumb_len / 2;
            let pos = offset_to_scroll(rect.y, rect.height, sb.thumb_len, grab_offset, y, sb.max_scroll);
            self.set_scrollbar_pos(sb.id, pos, sb.max_scroll);
            self.drag = Some(DragState::Scrollbar {
                id: sb.id,
                track_y: rect.y,
                track_h: rect.height,
                thumb_len: sb.thumb_len,
                grab_offset,
                max_scroll: sb.max_scroll,
                start_y: y,
                moved: true,
            });
        } else if rel_y >= sb.thumb_offset && rel_y < sb.thumb_offset.saturating_add(sb.thumb_len) {
            let grab_offset = rel_y.saturating_sub(sb.thumb_offset);
            self.drag = Some(DragState::Scrollbar {
                id: sb.id,
                track_y: rect.y,
                track_h: rect.height,
                thumb_len: sb.thumb_len,
                grab_offset,
                max_scroll: sb.max_scroll,
                start_y: y,
                moved: false,
            });
        } else if rel_y < sb.thumb_offset {
            let page = sb.viewport.saturating_sub(1).max(1);
            self.set_scrollbar_pos(sb.id, cur_pos.saturating_sub(page), sb.max_scroll);
        } else {
            let page = sb.viewport.saturating_sub(1).max(1);
            self.set_scrollbar_pos(sb.id, cur_pos.saturating_add(page).min(sb.max_scroll), sb.max_scroll);
        }
        self.dirty = true;
    }

    fn set_scrollbar_pos(&mut self, id: ScrollbarId, pos: usize, max_scroll: usize) {
        let pos = pos.min(max_scroll);
        match id {
            ScrollbarId::Code { rev } => {
                if self.raw_code_rev_matches(rev) {
                    self.set_code_top(pos);
                }
            }
            ScrollbarId::Markdown { rev } => {
                if self.is_markdown_preview()
                    && self.code.buf.as_ref().is_some_and(|b| b.rev == rev)
                    && self.code.md_cache.rev() == rev
                {
                    self.code.md_pending_line = None;
                    self.code.md_scroll = pos;
                    if let Some(buf) = &self.code.buf {
                        let src = self.code.md_cache.source_line_for_row(pos).min(buf.line_count().saturating_sub(1));
                        self.code.cur = Cursor::new(src, 0);
                    }
                }
            }
            ScrollbarId::SidebarFiles => self.tree.view_top = Some(pos),
            ScrollbarId::SidebarOutline => self.outline_top = Some(pos),
            ScrollbarId::DrawerList(tab) => self.drawer.list_mut(tab).view_top = Some(pos),
            ScrollbarId::DrawerGraphTree(tab) => self.drawer.graph_mut(tab).tree_top = Some(pos),
            ScrollbarId::DrawerCommit => self.drawer.commit.scroll = pos,
            ScrollbarId::GraphCanvas(tab) => {
                let pane = self.drawer.graph_mut(tab);
                pane.canvas_auto_center = false;
                pane.canvas_pan.1 = pos;
                pane.clamp_pan();
            }
            ScrollbarId::Ai => {
                self.ai.scroll = pos;
                self.ai.stick_bottom = pos >= max_scroll;
            }
            ScrollbarId::PickerList => {
                if let Some(Overlay::Picker(p)) = &mut self.overlay {
                    p.view_top = Some(pos);
                }
            }
            ScrollbarId::PickerPreview => {
                if let Some((_, base)) = self.picker_preview_pos_and_base()
                    && let Some(Overlay::Picker(p)) = &mut self.overlay
                {
                    p.preview_scroll = (pos as isize) - base;
                }
            }
            ScrollbarId::ModelPicker => {
                if let Some(Overlay::ModelPicker(mp)) = &mut self.overlay {
                    mp.scroll = pos;
                    mp.manual_scroll = true;
                }
            }
            ScrollbarId::Settings => {
                if let Some(Overlay::Settings(s)) = &mut self.overlay {
                    s.editing = false;
                    s.scroll = pos;
                    s.manual_scroll = true;
                }
            }
            ScrollbarId::Help => {
                if let Some(Overlay::Help { scroll }) = &mut self.overlay {
                    *scroll = pos;
                }
            }
            ScrollbarId::LspStatus => {
                if let Some(Overlay::LspStatus { scroll, .. }) = &mut self.overlay {
                    *scroll = pos;
                }
            }
            ScrollbarId::Hover => {
                if let Some(Overlay::Hover(h)) = &mut self.overlay {
                    h.scroll = pos;
                }
            }
            ScrollbarId::ContextMenu { depth } => {
                if let Some(Overlay::ContextMenu(m)) = &mut self.overlay {
                    if depth == 0 {
                        m.scroll = pos;
                        m.manual_scroll = true;
                    } else if let Some(sub) = &mut m.sub {
                        sub.scroll = pos;
                        sub.manual_scroll = true;
                    }
                }
            }
        }
    }

    // ----- 2D graph canvas & right-click context menu ------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn click_graph_canvas(
        &mut self,
        tab: Tab,
        rect: Rect,
        pan_x: usize,
        pan_y: usize,
        x: u16,
        y: u16,
        mods: KeyModifiers,
        overlay_state: Option<GraphCanvasState>,
    ) {
        let cx = pan_x + x.saturating_sub(rect.x) as usize;
        let cy = pan_y + y.saturating_sub(rect.y) as usize;
        let hit_node = self.drawer.graph(tab).canvas.as_ref().and_then(|lay| lay.node_at(cx, cy));
        if let Some(nid) = hit_node {
            self.drawer.graph_mut(tab).set_canvas_focus(nid);
            if mods.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) {
                self.graph_jump_canvas_with_overlay(tab, true, overlay_state);
                return;
            }
        }
        self.drag = Some(DragState::Canvas { tab, last_x: x, last_y: y });
    }

    fn graph_canvas_mouse(&mut self, ev: MouseEvent, hit: Option<Region>, state: GraphCanvasState) {
        let tab = state.tab;
        let shift = ev.modifiers.contains(KeyModifiers::SHIFT);
        let in_canvas = self.drawer.graph(tab).view_mode == GraphViewMode::Canvas;
        match ev.kind {
            MouseEventKind::ScrollDown if shift && in_canvas => self.drawer.graph_mut(tab).pan_by(WHEEL_COLS, 0),
            MouseEventKind::ScrollUp if shift && in_canvas => self.drawer.graph_mut(tab).pan_by(-WHEEL_COLS, 0),
            MouseEventKind::ScrollRight if in_canvas => self.drawer.graph_mut(tab).pan_by(WHEEL_COLS, 0),
            MouseEventKind::ScrollLeft if in_canvas => self.drawer.graph_mut(tab).pan_by(-WHEEL_COLS, 0),
            MouseEventKind::ScrollDown if in_canvas => self.drawer.graph_mut(tab).pan_by(0, WHEEL_LINES),
            MouseEventKind::ScrollUp if in_canvas => self.drawer.graph_mut(tab).pan_by(0, -WHEEL_LINES),
            MouseEventKind::ScrollDown => {
                let p = self.drawer.graph_mut(tab);
                p.sel = step(p.sel, WHEEL_LINES, p.rows.len());
                p.tree_top = None;
                p.sync_active_route_from_tree_sel();
            }
            MouseEventKind::ScrollUp => {
                let p = self.drawer.graph_mut(tab);
                p.sel = step(p.sel, -WHEEL_LINES, p.rows.len());
                p.tree_top = None;
                p.sync_active_route_from_tree_sel();
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(r) = hit {
                    match r.target {
                        HitTarget::GraphRoutePrev { .. } if tab == Tab::CallGraph => {
                            self.select_entry_route(-1);
                        }
                        HitTarget::GraphRouteNext { .. } if tab == Tab::CallGraph => {
                            self.select_entry_route(1);
                        }
                        HitTarget::GraphHopSites { route_idx, hop_idx, .. } if tab == Tab::CallGraph => {
                            if let Some(pos) = self
                                .drawer
                                .call_graph
                                .rows
                                .iter()
                                .position(|row| row.route_idx == Some(route_idx) && row.hop_idx == Some(hop_idx))
                            {
                                let pane = &mut self.drawer.call_graph;
                                pane.sel = pos;
                                pane.sync_active_route_from_tree_sel();
                            }
                            self.open_call_site_chooser(route_idx, hop_idx, Some(state));
                        }
                        HitTarget::GraphCanvas { tab: ht, pan_x, pan_y, .. } => {
                            self.click_graph_canvas(
                                ht,
                                r.rect,
                                pan_x,
                                pan_y,
                                ev.column,
                                ev.row,
                                ev.modifiers,
                                Some(state),
                            );
                        }
                        HitTarget::DrawerList { first } if !in_canvas => {
                            let i = first + r.row(ev.row);
                            if i < self.drawer.graph(tab).rows.len() {
                                let pane = self.drawer.graph_mut(tab);
                                pane.sel = i;
                                pane.sync_active_route_from_tree_sel();
                                self.open_selected_graph_row_with_overlay(tab, true, Some(state));
                            }
                        }
                        _ => {}
                    }
                }
            }
            MouseEventKind::Down(MouseButton::Right) => self.open_context_menu_at(ev.column, ev.row, Some(state)),
            _ => {}
        }
    }

    pub(super) fn open_context_menu_at(&mut self, x: u16, y: u16, prior_canvas: Option<GraphCanvasState>) {
        self.drag = None;
        // Clear any stale context-menu hit regions immediately so subsequent events in the same
        // input burst cannot match a previously rendered menu's rect before the next draw.
        self.clear_context_menu_hits();
        let on_scrollbar = self
            .hits
            .iter()
            .rev()
            .find(|r| r.contains(x, y))
            .is_some_and(|r| matches!(r.target, HitTarget::Scrollbar(_)));
        // Skip resize dividers and scrollbars so right-clicking always targets the pane beneath.
        let hit = self
            .hits
            .iter()
            .rev()
            .find(|r| r.contains(x, y) && !matches!(r.target, HitTarget::Divider(_) | HitTarget::Scrollbar(_)))
            .copied();
        let Some(r) = hit else {
            if let Some(c) = prior_canvas {
                self.overlay = Some(Overlay::GraphCanvas(c));
            }
            return;
        };
        let mut on_selection = false;
        self.ai.input_focused = false;
        match r.target {
            HitTarget::CodeText { gutter, rev } => {
                self.focus = Focus::Code;
                if !on_scrollbar
                    && self.raw_code_rev_matches(rev)
                    && let Some(pos) = self.code_pos(r.rect, gutter, x, y)
                {
                    if self.cursor_in_visual(pos) {
                        on_selection = true;
                    } else {
                        self.code.cur = pos;
                        self.code.want_x = None;
                        self.code.visual = None;
                    }
                }
            }
            HitTarget::CodeFrame
            | HitTarget::CodeModeBadge
            | HitTarget::JumpBack
            | HitTarget::JumpForward
            | HitTarget::MarkdownBody { .. }
            | HitTarget::Sticky { .. } => self.focus = Focus::Code,
            HitTarget::SidebarFrame | HitTarget::SidebarTab(_) => self.focus = Focus::Sidebar,
            HitTarget::SidebarList { first } => {
                self.focus = Focus::Sidebar;
                if !on_scrollbar {
                    let i = first + r.row(y);
                    match self.layout.side_tab {
                        SideTab::Files if i < self.tree.rows.len() => self.tree.sel = i,
                        SideTab::Outline if i < self.outline().len() => self.outline_sel = i,
                        _ => {}
                    }
                }
            }
            HitTarget::DrawerFrame | HitTarget::DrawerTab(_) => self.focus = Focus::Drawer,
            HitTarget::CommitText { .. } => {
                if prior_canvas.is_none() {
                    self.focus = Focus::Drawer;
                }
            }
            HitTarget::DrawerList { first } => {
                if prior_canvas.is_none() {
                    self.focus = Focus::Drawer;
                }
                if !on_scrollbar {
                    let active = prior_canvas.map(|c| c.tab).unwrap_or_else(|| self.drawer.active());
                    let i = first + r.row(y);
                    match active {
                        Tab::References | Tab::Grep => {
                            let list = self.drawer.list_mut(active);
                            if i < list.view.len() {
                                list.sel = i;
                            }
                        }
                        Tab::CallGraph | Tab::Uml => {
                            let pane = self.drawer.graph_mut(active);
                            if i < pane.rows.len() {
                                pane.sel = i;
                                pane.sync_active_route_from_tree_sel();
                            }
                        }
                        Tab::Commit => {}
                    }
                }
            }
            HitTarget::GraphHopSites { route_idx, hop_idx, .. } => {
                if prior_canvas.is_none() {
                    self.focus = Focus::Drawer;
                }
                if let Some(pos) = self
                    .drawer
                    .call_graph
                    .rows
                    .iter()
                    .position(|row| row.route_idx == Some(route_idx) && row.hop_idx == Some(hop_idx))
                {
                    let pane = &mut self.drawer.call_graph;
                    pane.sel = pos;
                    pane.sync_active_route_from_tree_sel();
                }
            }
            HitTarget::GraphRoutePrev { .. } | HitTarget::GraphRouteNext { .. } => {
                if prior_canvas.is_none() {
                    self.focus = Focus::Drawer;
                }
            }
            HitTarget::GraphCanvas { tab, full_screen, pan_x, pan_y } => {
                if !full_screen {
                    self.focus = Focus::Drawer;
                }
                if !on_scrollbar {
                    let cx = pan_x + x.saturating_sub(r.rect.x) as usize;
                    let cy = pan_y + y.saturating_sub(r.rect.y) as usize;
                    if let Some(nid) = self.drawer.graph(tab).canvas.as_ref().and_then(|lay| lay.node_at(cx, cy)) {
                        self.drawer.graph_mut(tab).set_canvas_focus(nid);
                    }
                }
            }
            HitTarget::AiFrame | HitTarget::AiBody { .. } | HitTarget::AiModelBadge | HitTarget::AiInput => {
                self.focus = Focus::Ai;
                self.ai.input_focused = false;
            }
            _ => {}
        }
        let target_for_menu = match r.target {
            HitTarget::DrawerList { .. }
            | HitTarget::DrawerFrame
            | HitTarget::GraphCanvasFrame
            | HitTarget::GraphRoutePrev { .. }
            | HitTarget::GraphRouteNext { .. }
            | HitTarget::GraphHopSites { .. }
                if prior_canvas.is_some() =>
            {
                let tab = prior_canvas.unwrap().tab;
                HitTarget::GraphCanvas { tab, full_screen: true, pan_x: 0, pan_y: 0 }
            }
            HitTarget::GraphRoutePrev { .. } | HitTarget::GraphRouteNext { .. } | HitTarget::GraphHopSites { .. } => {
                HitTarget::DrawerFrame
            }
            other => other,
        };
        let Some((title, entries)) = build_menu(self, target_for_menu, on_selection) else {
            if let Some(c) = prior_canvas {
                self.overlay = Some(Overlay::GraphCanvas(c));
            }
            return;
        };
        let menu = ContextMenuState::new(title, None, x, y, entries, prior_canvas);
        self.overlay = Some(Overlay::ContextMenu(menu));
        self.dirty = true;
    }

    fn cursor_in_visual(&self, pos: Cursor) -> bool {
        let (Some(buf), Some((anchor, linewise))) = (self.code.buf.as_ref(), self.code.visual) else {
            return false;
        };
        let anchor = view::clamp(buf, anchor);
        let cur = view::clamp(buf, self.code.cur);
        let (a, b) = if anchor <= cur { (anchor, cur) } else { (cur, anchor) };
        if linewise { pos.line >= a.line && pos.line <= b.line } else { pos >= a && pos <= b }
    }

    // ----- overlays ----------------------------------------------------------------------

    fn picker_mouse(&mut self, ev: MouseEvent, hit: Option<Region>) {
        let inside = hit.filter(|r| {
            matches!(r.target, HitTarget::PickerFrame | HitTarget::PickerList { .. } | HitTarget::PickerPreview)
        });
        let wheel = match ev.kind {
            MouseEventKind::ScrollDown => WHEEL_LINES,
            MouseEventKind::ScrollUp => -WHEEL_LINES,
            _ => 0,
        };
        let preview_range = self.picker_preview_range();
        let Some(Overlay::Picker(p)) = &mut self.overlay else { return };
        match (ev.kind, inside) {
            (_, Some(r)) if wheel != 0 && r.target == HitTarget::PickerPreview => {
                p.preview_scroll = scroll_preview(p.preview_scroll, wheel, preview_range);
            }
            (_, Some(_)) if wheel != 0 => {
                p.sel = step(p.sel, wheel, p.items.len());
                p.view_top = None;
                p.preview_scroll = 0;
                self.picker_preview_theme();
            }
            (MouseEventKind::Down(MouseButton::Left), Some(r)) => {
                if let HitTarget::PickerList { first } = r.target {
                    let i = first + r.row(ev.row);
                    if i < p.items.len() {
                        p.sel = i;
                        self.picker_accept();
                    }
                }
            }
            // Clicking outside the picker cancels it, exactly like Esc.
            (MouseEventKind::Down(_), None) => self.picker_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            _ => {}
        }
    }

    fn help_mouse(&mut self, ev: MouseEvent, hit: Option<Region>) {
        let max = match hit {
            Some(Region { target: HitTarget::Help { max_scroll }, .. }) => Some(max_scroll),
            _ => None,
        };
        let Some(Overlay::Help { scroll }) = &mut self.overlay else { return };
        match ev.kind {
            MouseEventKind::ScrollDown => *scroll = (*scroll + WHEEL_LINES as usize).min(max.unwrap_or(usize::MAX)),
            MouseEventKind::ScrollUp => *scroll = scroll.saturating_sub(WHEEL_LINES as usize),
            MouseEventKind::Down(_) if max.is_none() => self.overlay = None,
            _ => {}
        }
    }

    fn lsp_status_mouse(&mut self, ev: MouseEvent, hit: Option<Region>) {
        let max = match hit {
            Some(Region { target: HitTarget::LspStatus { max_scroll }, .. }) => Some(max_scroll),
            _ => None,
        };
        let Some(Overlay::LspStatus { scroll, .. }) = &mut self.overlay else { return };
        match ev.kind {
            MouseEventKind::ScrollDown => *scroll = (*scroll + WHEEL_LINES as usize).min(max.unwrap_or(usize::MAX)),
            MouseEventKind::ScrollUp => *scroll = scroll.saturating_sub(WHEEL_LINES as usize),
            MouseEventKind::Down(_) if max.is_none() => self.overlay = None,
            _ => {}
        }
    }

    fn hover_mouse(&mut self, ev: MouseEvent, max_scroll: usize) {
        let Some(Overlay::Hover(h)) = &mut self.overlay else { return };
        match ev.kind {
            MouseEventKind::ScrollDown => h.scroll = (h.scroll + 1).min(max_scroll),
            MouseEventKind::ScrollUp => h.scroll = h.scroll.saturating_sub(1),
            MouseEventKind::Down(MouseButton::Left) => h.focused = true,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regions_contain_only_their_cells() {
        let r = Region::new(Rect::new(2, 3, 4, 2), HitTarget::CodeFrame);
        assert!(r.contains(2, 3) && r.contains(5, 4));
        assert!(!r.contains(6, 3) && !r.contains(2, 5) && !r.contains(1, 3));
        assert_eq!(r.row(4), 1);
    }

    #[test]
    fn steps_clamp_to_the_list() {
        assert_eq!(step(0, -3, 10), 0);
        assert_eq!(step(8, 3, 10), 9);
        assert_eq!(step(4, 3, 10), 7);
        assert_eq!(step(5, 3, 0), 0);
    }
}
