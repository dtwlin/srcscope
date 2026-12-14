//! Mouse support: regions recorded by the renderer for hit-testing, and the handler.
//!
//! Every mouse action maps to something the keyboard can already do (no mouse-only
//! features): the wheel scrolls like `Ctrl-e`/`Ctrl-y` or moves list selections like
//! `j`/`k`, a click focuses a pane and places the cursor or opens an item, Ctrl+click
//! or Alt+click is `gd`, and a drag selects text like `v` (copy with `y`).

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;

use super::picker::scroll_preview;
use super::{App, Focus, Level, Overlay, PromptKind, SideTab, Tab};
use crate::tui::view::{self, Cursor};

/// Lines (or list rows) per wheel notch.
const WHEEL_LINES: isize = 3;
/// Columns per horizontal wheel notch (touchpads, or Shift+wheel).
const WHEEL_COLS: isize = 6;

/// What a screen region shows. The renderer records one `Region` per clickable area
/// each frame; later regions (overlays) are on top.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HitTarget {
    /// Code pane border, title, or the welcome screen.
    CodeFrame,
    /// Code text rows; `gutter` columns of line numbers precede the text.
    CodeText {
        gutter: u16,
    },
    /// A sticky scope header showing `line`.
    Sticky {
        line: usize,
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
    fn row(&self, y: u16) -> usize {
        y.saturating_sub(self.rect.y) as usize
    }
}

/// A left-button drag that started on code text.
#[derive(Clone, Copy, Debug)]
pub(super) struct DragState {
    anchor: Cursor,
    rect: Rect,
    gutter: u16,
    rev: u64,
}

fn step(sel: usize, delta: isize, len: usize) -> usize {
    if len == 0 { 0 } else { (sel as isize + delta).clamp(0, len as isize - 1) as usize }
}

impl App {
    /// Topmost region under `(x, y)`.
    fn hit(&self, x: u16, y: u16) -> Option<Region> {
        self.hits.iter().rev().find(|r| r.contains(x, y)).copied()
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

    pub fn handle_mouse(&mut self, ev: MouseEvent) {
        if !self.mouse {
            return;
        }
        let (x, y) = (ev.column, ev.row);
        match ev.kind {
            // Plain motion is not requested; ignore it without redrawing if it arrives.
            MouseEventKind::Moved => return,
            MouseEventKind::Up(_) => return self.end_drag(),
            MouseEventKind::Drag(MouseButton::Left) => return self.drag_to(x, y),
            MouseEventKind::Drag(_) => return,
            _ => {}
        }
        self.dirty = true;
        self.keys.clear();
        let hit = self.hit(x, y);
        let down = matches!(ev.kind, MouseEventKind::Down(_));
        if down && let Some(p) = self.prompt.take() {
            // A click leaves the command line: a live filter keeps what was typed,
            // other prompts are cancelled (like Esc).
            if p.kind == PromptKind::Filter {
                self.apply_filter(p.text);
            }
        }
        match &self.overlay {
            Some(Overlay::Picker(_)) => return self.picker_mouse(ev, hit),
            Some(Overlay::Help { .. }) => return self.help_mouse(ev, hit),
            Some(Overlay::LspStatus { .. }) => return self.lsp_status_mouse(ev, hit),
            Some(Overlay::ConfirmExport(_)) => {
                if down && hit.map(|r| r.target) != Some(HitTarget::ConfirmExport) {
                    self.overlay = None;
                    self.toast(Level::Info, "export cancelled".into());
                }
                return;
            }
            Some(Overlay::Hover(_)) => {
                if let Some(Region { target: HitTarget::Hover { max_scroll }, .. }) = hit {
                    return self.hover_mouse(ev, max_scroll);
                }
                // Like any key, using the mouse elsewhere closes the hover.
                self.overlay = None;
            }
            None => {}
        }
        let shift = ev.modifiers.contains(KeyModifiers::SHIFT);
        match ev.kind {
            MouseEventKind::ScrollDown if shift => self.wheel_cols(hit, WHEEL_COLS),
            MouseEventKind::ScrollUp if shift => self.wheel_cols(hit, -WHEEL_COLS),
            MouseEventKind::ScrollDown => self.wheel(hit, WHEEL_LINES),
            MouseEventKind::ScrollUp => self.wheel(hit, -WHEEL_LINES),
            MouseEventKind::ScrollRight => self.wheel_cols(hit, WHEEL_COLS),
            MouseEventKind::ScrollLeft => self.wheel_cols(hit, -WHEEL_COLS),
            MouseEventKind::Down(MouseButton::Left) => self.click(hit, x, y, ev.modifiers),
            _ => {}
        }
        self.preview_touch();
        self.sync_blame_viewport();
    }

    // ----- wheel -----------------------------------------------------------------------

    fn wheel(&mut self, hit: Option<Region>, delta: isize) {
        let Some(r) = hit else { return };
        match r.target {
            HitTarget::CodeFrame | HitTarget::CodeText { .. } | HitTarget::Sticky { .. } => {
                self.scroll_code_lines(delta)
            }
            HitTarget::SidebarFrame | HitTarget::SidebarTab(_) | HitTarget::SidebarList { .. } => {
                match self.layout.side_tab {
                    SideTab::Files => self.tree.sel = step(self.tree.sel, delta, self.tree.rows.len()),
                    SideTab::Outline => {
                        let n = self.outline().len();
                        self.outline_sel = step(self.outline_sel, delta, n);
                    }
                }
            }
            HitTarget::DrawerFrame | HitTarget::DrawerTab(_) | HitTarget::DrawerList { .. } => {
                match self.drawer.active() {
                    Tab::References | Tab::Grep => {
                        let list = self.drawer.list_mut(self.drawer.active());
                        list.sel = step(list.sel, delta, list.view.len());
                    }
                    t @ (Tab::CallGraph | Tab::Uml) => {
                        let pane = self.drawer.graph_mut(t);
                        pane.sel = step(pane.sel, delta, pane.rows.len());
                    }
                    Tab::Commit => {
                        let c = &mut self.drawer.commit;
                        c.scroll = step(c.scroll, delta, c.lines.len());
                    }
                }
            }
            _ => {}
        }
    }

    fn wheel_cols(&mut self, hit: Option<Region>, delta: isize) {
        if matches!(
            hit.map(|r| r.target),
            Some(HitTarget::CodeFrame | HitTarget::CodeText { .. } | HitTarget::Sticky { .. })
        ) {
            self.scroll_code_cols(delta);
        }
    }

    /// Scrolls the code view like `Ctrl-e`/`Ctrl-y`: the cursor stays on its line unless
    /// that line leaves the window.
    pub(super) fn scroll_code_lines(&mut self, delta: isize) {
        let Some(buf) = self.code.buf.clone() else { return };
        let last = buf.line_count().saturating_sub(1);
        let rows = self.code.rows.max(1);
        let top = (self.code.top as isize + delta).clamp(0, last as isize) as usize;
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
        let Some(r) = hit else { return };
        self.cancel_cursor_lsp_requests();
        match r.target {
            HitTarget::CodeFrame => self.focus = Focus::Code,
            HitTarget::CodeText { gutter } => {
                self.focus = Focus::Code;
                let Some(pos) = self.code_pos(r.rect, gutter, x, y) else { return };
                self.code.cur = pos;
                self.code.want_x = None;
                self.code.visual = None;
                if mods.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) {
                    self.goto_definition(false);
                } else if let Some(rev) = self.code.buf.as_ref().map(|b| b.rev) {
                    self.drag = Some(DragState { anchor: pos, rect: r.rect, gutter, rev });
                }
            }
            HitTarget::Sticky { line } => {
                self.focus = Focus::Code;
                if let Some(buf) = self.code.buf.clone() {
                    self.record_jump();
                    self.code.visual = None;
                    // The region is from the last frame; the buffer may have been reloaded
                    // (and shrunk) by an event handled since.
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
                self.drawer.tab = Some(tab);
                if matches!(tab, Tab::CallGraph | Tab::Uml) {
                    self.drawer.last_graph_tab = Some(tab);
                }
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
                            self.drawer.graph_mut(active).sel = i;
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
            HitTarget::PickerFrame
            | HitTarget::PickerList { .. }
            | HitTarget::PickerPreview
            | HitTarget::Hover { .. }
            | HitTarget::Help { .. }
            | HitTarget::LspStatus { .. }
            | HitTarget::ConfirmExport => {}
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

    fn click_sidebar_item(&mut self, i: usize) {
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
        let Some(d) = self.drag else { return };
        if self.code.buf.as_ref().map(|b| b.rev) != Some(d.rev) {
            self.drag = None;
            return;
        }
        let r = d.rect;
        if r.height == 0 {
            return;
        }
        // Dragging past the top or bottom edge scrolls one line per reported move.
        let y = if y < r.y {
            self.scroll_code_lines(-1);
            r.y
        } else if y >= r.y + r.height {
            self.scroll_code_lines(1);
            r.y + r.height - 1
        } else {
            y
        };
        let Some(pos) = self.code_pos(r, d.gutter, x, y) else { return };
        self.code.cur = pos;
        self.code.want_x = None;
        self.code.visual = (pos != d.anchor).then_some((d.anchor, false));
        self.dirty = true;
    }

    fn end_drag(&mut self) {
        if self.drag.take().is_some() && self.code.visual.is_some() {
            // The status bar shows VISUAL; explain the keys once per session.
            if !self.drag_hint_shown {
                self.drag_hint_shown = true;
                self.toast(Level::Info, "selection: y copies, Esc clears".into());
            }
            self.dirty = true;
        }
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
