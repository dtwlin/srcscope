//! Data-driven right-click context menu (`Overlay::ContextMenu`).
//!
//! Maps each [`HitTarget`] (code, active visual selection, sidebar, drawer, graph tree /
//! 2D canvas, preview, and AI panel) to a static table of contextual commands backed by
//! [`crate::tui::keys::Action`] and pane-local helpers, with viewport edge clamping,
//! keyboard/mouse navigation, and `Esc` / click-outside dismissal.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;

use super::graph::GraphCanvasState;
use super::mouse::{HitTarget, Region};
use super::{App, Focus, Level, Overlay, Prompt, PromptKind, SideTab, Tab};
use crate::graph::export::ExportFormat;
use crate::text;
use crate::tui::keys::Action;

/// Action executed when a context-menu row is activated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MenuCommand {
    /// Standard keyboard action routed through [`App::do_action`].
    Action(Action),
    /// Open/toggle the currently selected file-tree or outline row.
    SidebarActivate,
    /// Copy the selected file-tree entry's path (or active file's path).
    CopyPath,
    /// Switch between Files and Outline tabs in the sidebar.
    SidebarToggleTab,
    /// Open the selected drawer reference/grep row.
    DrawerOpenSelected,
    /// Open the `/` live-filter prompt for the active drawer tab.
    DrawerFilter,
    /// Cycle `All` / `Writes [W]` / `Reads [R]` in the References tab.
    DrawerCycleRefFilter,
    /// Copy the active mouse selection from the `[Commit]` diff tab.
    CommitCopySelection,
    /// Clear the active mouse selection in the `[Commit]` diff tab.
    CommitClearSelection,
    /// Toggle whether `[Commit]` diff selection includes leading `+`/`-`/` ` markers.
    CommitToggleDiffMarkers,
    /// Jump to the selected/focused graph node.
    GraphJump { tab: Tab, full_screen: bool },
    /// Re-center the graph on the selected/focused node.
    GraphRecenter { tab: Tab, full_screen: bool },
    /// Expand the selected/focused graph node.
    GraphExpand { tab: Tab, full_screen: bool },
    /// Toggle Compact Unicode Tree vs. 2D Box-and-Arrow Canvas.
    GraphToggleView { tab: Tab, full_screen: bool },
    /// Expand a drawer graph tab into the full-screen `Space G` 2D canvas.
    GraphOpenFullScreen(Tab),
    /// Cycle `Callers` / `Callees` / `Both` on the Call Graph tab.
    GraphCycleDir,
    /// Cycle `Names` / `Methods` / `All` on the UML tab.
    GraphCycleUmlDetail,
    /// Copy the graph to the clipboard in the chosen export format.
    GraphYank { tab: Tab, fmt: ExportFormat },
    /// Pre-fill `:export-graph mermaid ` in the command prompt.
    GraphExportPrompt,
    /// Regenerate the latest AI reply.
    AiRegenerate,
    /// Copy the latest AI reply to the clipboard.
    AiCopyReply,
    /// Clear the active AI conversation thread.
    AiClearThread,
    /// Pin the enclosing function as a workspace entry point.
    EntryPin,
    /// Unpin the enclosing function from workspace entry points.
    EntryUnpin,
    /// Open pinned Startup Flow for the enclosing function or top entry.
    EntryFlow,
    /// Toggle Call Graph drawer pin.
    GraphTogglePin,
    /// Toggle utility-noise filtering in the Call Graph.
    GraphToggleNoise,
    /// Rebuild the active graph with its saved request and options.
    GraphRefresh(Tab),
    /// Switch Entry Path route (`-1` previous, `+1` next).
    GraphRouteStep(isize),
    /// Open the Call-Site Chooser for the active Entry Path hop.
    GraphChooseCallSite { full_screen: bool },
    /// Pre-fill `:export-routes mermaid ` in the command prompt.
    GraphExportAllRoutesPrompt,
    /// Copy all Entry Path routes to clipboard in the chosen format.
    GraphYankAllRoutes(ExportFormat),
    /// Close the currently focused/targeted pane or overlay.
    CloseTarget(CloseKind),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseKind {
    Sidebar,
    Drawer,
    Ai,
    Canvas,
    Preview,
}

/// One row inside [`ContextMenuState`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MenuEntry {
    Item { label: &'static str, shortcut: &'static str, command: MenuCommand },
    Separator,
}

const fn item(label: &'static str, shortcut: &'static str, command: MenuCommand) -> MenuEntry {
    MenuEntry::Item { label, shortcut, command }
}

const fn act(label: &'static str, shortcut: &'static str, action: Action) -> MenuEntry {
    MenuEntry::Item { label, shortcut, command: MenuCommand::Action(action) }
}

/// State of an open right-click context menu.
#[derive(Clone, Debug)]
pub struct ContextMenuState {
    pub title: &'static str,
    pub anchor_x: u16,
    pub anchor_y: u16,
    pub entries: Vec<MenuEntry>,
    pub sel: usize,
    pub scroll: usize,
    /// When the menu was opened on top of the full-screen `Space G` graph canvas, dismissing
    /// or running an in-canvas command restores it.
    pub prior_canvas: Option<GraphCanvasState>,
}

impl ContextMenuState {
    pub fn step(&mut self, delta: isize) {
        let len = self.entries.len();
        if len == 0 {
            return;
        }
        let step = if delta >= 0 { 1isize } else { -1 };
        let mut idx = self.sel as isize;
        for _ in 0..len {
            idx = (idx + step).rem_euclid(len as isize);
            if matches!(self.entries[idx as usize], MenuEntry::Item { .. }) {
                self.sel = idx as usize;
                return;
            }
        }
    }

    pub fn first_item(&self) -> usize {
        self.entries.iter().position(|e| matches!(e, MenuEntry::Item { .. })).unwrap_or(0)
    }

    pub fn last_item(&self) -> usize {
        self.entries.iter().rposition(|e| matches!(e, MenuEntry::Item { .. })).unwrap_or(0)
    }
}

/// Computes the viewport-clamped popup rectangle for a context menu anchored at
/// `(anchor_x, anchor_y)`, staying above the bottom status line when space permits.
pub fn compute_menu_rect(area: Rect, anchor_x: u16, anchor_y: u16, entries: &[MenuEntry]) -> Rect {
    if area.width < 4 || area.height < 3 {
        return Rect::default();
    }
    let usable_h = if area.height > 3 { area.height - 1 } else { area.height };
    let content_w = entries
        .iter()
        .map(|e| match e {
            MenuEntry::Separator => 0,
            MenuEntry::Item { label, shortcut, .. } => {
                let lw = text::line_width(label, 4);
                let sw = text::line_width(shortcut, 4);
                if sw == 0 { lw + 2 } else { lw + sw + 4 }
            }
        })
        .max()
        .unwrap_or(14);
    let max_w = area.width.saturating_sub(2).max(4);
    let width = ((content_w + 2) as u16).max(18.min(max_w)).min(max_w);
    let height = ((entries.len() as u16) + 2).min(usable_h).max(3);

    let x = if anchor_x.saturating_add(width) <= area.x + area.width {
        anchor_x
    } else {
        anchor_x.saturating_sub(width.saturating_sub(1))
    }
    .clamp(area.x, area.x + area.width.saturating_sub(width));

    let max_y = area.y + usable_h.saturating_sub(height);
    let y = if anchor_y.saturating_add(height) <= area.y + usable_h {
        anchor_y
    } else {
        anchor_y.saturating_sub(height.saturating_sub(1))
    }
    .clamp(area.y, max_y);

    Rect::new(x, y, width, height)
}

/// Builds the data-driven menu entries for `target`. Returns `None` for targets that have
/// no contextual menu (such as modal overlays).
pub fn build_menu(app: &App, target: HitTarget, on_selection: bool) -> Option<(&'static str, Vec<MenuEntry>)> {
    let entries = match target {
        HitTarget::MarkdownBody { .. }
        | HitTarget::CodeModeBadge
        | HitTarget::CodeFrame
        | HitTarget::CodeText { .. }
        | HitTarget::Sticky { .. }
            if app.is_markdown_preview() =>
        {
            (
                "Markdown",
                vec![
                    act("Show raw Markdown", "Space M", Action::ToggleMarkdownPreview),
                    act("Open link (links picker)", "gf", Action::OpenReference),
                    MenuEntry::Separator,
                    act("AI explain file", "Space A", Action::AiExplainFile),
                    act("Ask AI", "Space q", Action::AiAsk),
                    MenuEntry::Separator,
                    item("Copy file path", "", MenuCommand::CopyPath),
                    act("Open in $EDITOR", "Space E", Action::Edit),
                    act("Settings", ":settings", Action::OpenSettings),
                ],
            )
        }
        HitTarget::CodeText { .. } if on_selection => (
            "Selection",
            vec![
                act("Copy selection", "y", Action::Yank),
                act("AI explain selection", "ge", Action::AiExplain),
                act("Ask AI", "Space q", Action::AiAsk),
                MenuEntry::Separator,
                act("Search word", "*", Action::SearchWord(true)),
                act("Open in $EDITOR", "Space E", Action::Edit),
            ],
        ),
        HitTarget::CodeText { .. }
        | HitTarget::Sticky { .. }
        | HitTarget::CodeFrame
        | HitTarget::CodeModeBadge
        | HitTarget::MarkdownBody { .. }
            if app.code.buf.is_some() =>
        {
            let mut v = Vec::new();
            if app.is_markdown_file() {
                v.push(act("Show Markdown preview", "Space M", Action::ToggleMarkdownPreview));
                v.push(MenuEntry::Separator);
            }
            v.extend([
                act("Go to definition", "gd", Action::Definition),
                act("Go to declaration", "gD", Action::Declaration),
                act("Go to type definition", "gt", Action::TypeDefinition),
                act("Go to implementations", "gI", Action::Implementation),
                act("Find references", "gr", Action::References),
                act("Hover", "K", Action::Hover),
                MenuEntry::Separator,
                act("Call graph", "gc", Action::CallGraph),
                act("UML diagram", "gu", Action::UmlSymbol),
                act("2D graph canvas", "Space G", Action::GraphCanvas),
                act("Toggle git blame", "gb", Action::ToggleBlame),
                MenuEntry::Separator,
                act("Entry points", "Space r", Action::EntryPoints),
                item("Startup flow", ":entry-flow", MenuCommand::EntryFlow),
                act("Path from entry point", "gp", Action::EntryPath),
                if app.is_current_entry_pinned() {
                    item("Unpin entry point", ":entry-unpin", MenuCommand::EntryUnpin)
                } else {
                    item("Pin as entry point", ":entry-pin", MenuCommand::EntryPin)
                },
                MenuEntry::Separator,
                act("AI explain symbol", "ge", Action::AiExplain),
                act("AI explain file", "Space A", Action::AiExplainFile),
                act("Ask AI", "Space q", Action::AiAsk),
                MenuEntry::Separator,
                act("Copy line", "yy", Action::YankLine),
                item("Copy file path", "", MenuCommand::CopyPath),
                act("Open in $EDITOR", "Space E", Action::Edit),
                act("Settings", ":settings", Action::OpenSettings),
            ]);
            ("Code", v)
        }
        HitTarget::CodeFrame
        | HitTarget::CodeText { .. }
        | HitTarget::Sticky { .. }
        | HitTarget::CodeModeBadge
        | HitTarget::MarkdownBody { .. } => (
            "Workspace",
            vec![
                act("Find file", "Space f", Action::FindFile),
                act("Find symbol", "Space s", Action::FindSymbol),
                act("Grep workspace", "Space /", Action::GrepPrompt),
                act("Choose theme", "Space T", Action::ThemePicker),
                act("Settings", ":settings", Action::OpenSettings),
                act("Help", "F1", Action::Help),
                MenuEntry::Separator,
                act("Entry points", "Space r", Action::EntryPoints),
            ],
        ),
        HitTarget::SidebarFrame | HitTarget::SidebarTab(_) | HitTarget::SidebarList { .. } => match app.layout.side_tab
        {
            SideTab::Files => (
                "Files",
                vec![
                    item("Open / toggle", "Enter", MenuCommand::SidebarActivate),
                    item("Copy path", "", MenuCommand::CopyPath),
                    MenuEntry::Separator,
                    item("Switch to Outline", "Tab", MenuCommand::SidebarToggleTab),
                    act("Find file", "Space f", Action::FindFile),
                    act("Settings", ":settings", Action::OpenSettings),
                    item("Close sidebar", "q", MenuCommand::CloseTarget(CloseKind::Sidebar)),
                ],
            ),
            SideTab::Outline => (
                "Outline",
                vec![
                    item("Jump to symbol", "Enter", MenuCommand::SidebarActivate),
                    MenuEntry::Separator,
                    item("Switch to Files", "Tab", MenuCommand::SidebarToggleTab),
                    act("Find symbol", "Space s", Action::FindSymbol),
                    act("Settings", ":settings", Action::OpenSettings),
                    item("Close sidebar", "q", MenuCommand::CloseTarget(CloseKind::Sidebar)),
                ],
            ),
        },
        HitTarget::GraphCanvas { tab, full_screen, .. } => graph_menu(app, tab, full_screen),
        HitTarget::DrawerFrame
        | HitTarget::DrawerTab(_)
        | HitTarget::DrawerList { .. }
        | HitTarget::CommitText { .. } => match app.drawer.active() {
            tab @ (Tab::CallGraph | Tab::Uml) => graph_menu(app, tab, false),
            Tab::References => (
                "References",
                vec![
                    item("Open result", "Enter", MenuCommand::DrawerOpenSelected),
                    item("Filter results", "/", MenuCommand::DrawerFilter),
                    item("Cycle All/W/R", "w", MenuCommand::DrawerCycleRefFilter),
                    MenuEntry::Separator,
                    act("Settings", ":settings", Action::OpenSettings),
                    item("Close drawer", "q", MenuCommand::CloseTarget(CloseKind::Drawer)),
                ],
            ),
            Tab::Grep => (
                "Grep",
                vec![
                    item("Open result", "Enter", MenuCommand::DrawerOpenSelected),
                    item("Filter results", "/", MenuCommand::DrawerFilter),
                    act("New grep", "Space /", Action::GrepPrompt),
                    MenuEntry::Separator,
                    item("Close drawer", "q", MenuCommand::CloseTarget(CloseKind::Drawer)),
                ],
            ),
            Tab::Commit => {
                let marker_label = if app.drawer.commit.include_diff_markers {
                    "[x] Include +/- markers"
                } else {
                    "[ ] Include +/- markers"
                };
                let mut v = Vec::new();
                if app.drawer.commit.selected_text().is_some() {
                    v.push(item("Copy selection", "y", MenuCommand::CommitCopySelection));
                }
                if app.drawer.commit.selection.is_some() {
                    v.push(item("Clear selection", "Esc", MenuCommand::CommitClearSelection));
                    v.push(MenuEntry::Separator);
                }
                v.push(item(marker_label, "m", MenuCommand::CommitToggleDiffMarkers));
                v.push(MenuEntry::Separator);
                v.push(item("Close drawer", "q", MenuCommand::CloseTarget(CloseKind::Drawer)));
                ("Commit", v)
            }
        },
        HitTarget::AiFrame | HitTarget::AiBody { .. } | HitTarget::AiModelBadge | HitTarget::AiInput => (
            "AI Panel",
            vec![
                act("Ask follow-up", "Space q", Action::AiAsk),
                act("Choose model", "m", Action::AiModelPicker),
                item("Regenerate reply", "r", MenuCommand::AiRegenerate),
                item("Copy latest reply", "y", MenuCommand::AiCopyReply),
                item("Clear conversation", "c", MenuCommand::AiClearThread),
                MenuEntry::Separator,
                act("Settings", "S", Action::OpenSettings),
                item("Close AI panel", "q", MenuCommand::CloseTarget(CloseKind::Ai)),
            ],
        ),
        HitTarget::DefinitionPreview => (
            "Preview",
            vec![
                act("Go to definition", "gd", Action::Definition),
                item("Close preview", "Space p", MenuCommand::CloseTarget(CloseKind::Preview)),
            ],
        ),
        HitTarget::HitPreview => (
            "Preview",
            vec![
                item("Open result", "Enter", MenuCommand::DrawerOpenSelected),
                item("Close preview", "Space p", MenuCommand::CloseTarget(CloseKind::Preview)),
            ],
        ),
        _ => return None,
    };
    Some(entries)
}

fn graph_menu(app: &App, tab: Tab, full_screen: bool) -> (&'static str, Vec<MenuEntry>) {
    let title = if tab == Tab::Uml { "UML" } else { "Call Graph" };
    let is_entry_path = tab == Tab::CallGraph && app.drawer.call_graph.is_entry_path();
    let mut v = vec![
        item("Jump to symbol", "Enter", MenuCommand::GraphJump { tab, full_screen }),
        item("Re-center on node", "f", MenuCommand::GraphRecenter { tab, full_screen }),
    ];
    if is_entry_path {
        let in_canvas = app.graph_is_canvas_active(Tab::CallGraph, full_screen);
        if app.drawer.call_graph.active_entry_hop_has_multiple_sites(in_canvas) {
            v.push(item("Choose call site", "o", MenuCommand::GraphChooseCallSite { full_screen }));
        }
        if app.drawer.call_graph.entry_route_count() > 1 {
            v.push(item("Previous route", ",", MenuCommand::GraphRouteStep(-1)));
            v.push(item("Next route", ".", MenuCommand::GraphRouteStep(1)));
        }
    } else {
        v.push(item("Expand node", "o", MenuCommand::GraphExpand { tab, full_screen }));
    }
    v.push(item("Toggle Tree / Canvas", "v", MenuCommand::GraphToggleView { tab, full_screen }));
    if !full_screen {
        v.push(item("Full-screen canvas", "Space G", MenuCommand::GraphOpenFullScreen(tab)));
    }
    if tab == Tab::CallGraph {
        if !is_entry_path {
            v.push(item("Cycle direction", "d", MenuCommand::GraphCycleDir));
        }
    } else {
        v.push(item("Cycle UML detail", "m", MenuCommand::GraphCycleUmlDetail));
    }
    v.push(MenuEntry::Separator);
    if tab == Tab::CallGraph {
        if !full_screen {
            v.push(item(
                if app.drawer.call_graph.pinned { "Unpin call graph" } else { "Pin call graph" },
                "p",
                MenuCommand::GraphTogglePin,
            ));
        }
        if !is_entry_path {
            let hide_noise = matches!(
                app.drawer.call_graph.request,
                Some(crate::graph::model::GraphRequest::CallGraph { ref opts, .. }) if opts.hide_noise
            );
            v.push(item(
                if hide_noise { "Show utility noise" } else { "Hide utility noise" },
                "n",
                MenuCommand::GraphToggleNoise,
            ));
        }
    }
    v.push(item("Refresh graph", "R", MenuCommand::GraphRefresh(tab)));
    v.extend([
        MenuEntry::Separator,
        item("Copy Mermaid", "ym", MenuCommand::GraphYank { tab, fmt: ExportFormat::Mermaid }),
        item("Copy PlantUML", "yp", MenuCommand::GraphYank { tab, fmt: ExportFormat::PlantUml }),
        item("Copy DOT", "yd", MenuCommand::GraphYank { tab, fmt: ExportFormat::Dot }),
        item("Export to file…", "x", MenuCommand::GraphExportPrompt),
    ]);
    if is_entry_path {
        v.push(item("Copy all routes (Mermaid)", "", MenuCommand::GraphYankAllRoutes(ExportFormat::Mermaid)));
        v.push(item("Export all routes…", ":export-routes", MenuCommand::GraphExportAllRoutesPrompt));
    }
    v.extend([
        MenuEntry::Separator,
        item(
            if full_screen { "Close canvas" } else { "Close drawer" },
            if full_screen { "Esc" } else { "q" },
            MenuCommand::CloseTarget(if full_screen { CloseKind::Canvas } else { CloseKind::Drawer }),
        ),
    ]);
    (title, v)
}

impl App {
    pub(super) fn context_menu_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(Overlay::ContextMenu(m)) = &mut self.overlay else { return };
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.dismiss_context_menu(),
            KeyCode::Char('c') if ctrl => self.dismiss_context_menu(),
            KeyCode::Char('j') | KeyCode::Down | KeyCode::Tab => m.step(1),
            KeyCode::Char('k') | KeyCode::Up | KeyCode::BackTab => m.step(-1),
            KeyCode::Char('g') | KeyCode::Home => m.sel = m.first_item(),
            KeyCode::Char('G') | KeyCode::End => m.sel = m.last_item(),
            KeyCode::Enter | KeyCode::Char(' ') => self.activate_context_menu_item(),
            _ => {}
        }
    }

    pub(super) fn context_menu_mouse(&mut self, ev: MouseEvent, hit: Option<Region>) {
        match ev.kind {
            MouseEventKind::Moved | MouseEventKind::Drag(MouseButton::Left | MouseButton::Right) => {
                if let Some(r) = hit
                    && let HitTarget::ContextMenuList { first } = r.target
                {
                    let idx = first + r.row_index(ev.row);
                    if let Some(Overlay::ContextMenu(m)) = &mut self.overlay
                        && matches!(m.entries.get(idx), Some(MenuEntry::Item { .. }))
                        && m.sel != idx
                    {
                        m.sel = idx;
                        self.dirty = true;
                    }
                }
            }
            MouseEventKind::ScrollDown => {
                if let Some(Overlay::ContextMenu(m)) = &mut self.overlay {
                    m.step(1);
                }
            }
            MouseEventKind::ScrollUp => {
                if let Some(Overlay::ContextMenu(m)) = &mut self.overlay {
                    m.step(-1);
                }
            }
            MouseEventKind::Down(MouseButton::Left) => match hit.map(|r| r.target) {
                Some(HitTarget::ContextMenuList { first }) => {
                    let row = hit.unwrap().row_index(ev.row);
                    let idx = first + row;
                    let is_item = matches!(
                        &self.overlay,
                        Some(Overlay::ContextMenu(m)) if matches!(m.entries.get(idx), Some(MenuEntry::Item { .. }))
                    );
                    if is_item {
                        if let Some(Overlay::ContextMenu(m)) = &mut self.overlay {
                            m.sel = idx;
                        }
                        self.activate_context_menu_item();
                    }
                }
                Some(HitTarget::ContextMenuFrame) => {}
                _ => self.dismiss_context_menu(),
            },
            MouseEventKind::Down(MouseButton::Right) => {
                let prior = self.dismiss_context_menu_returning_canvas();
                self.open_context_menu_at(ev.column, ev.row, prior);
            }
            MouseEventKind::Down(_) => self.dismiss_context_menu(),
            _ => {}
        }
    }

    pub(super) fn clear_context_menu_hits(&mut self) {
        self.hits.retain(|r| !matches!(r.target, HitTarget::ContextMenuFrame | HitTarget::ContextMenuList { .. }));
    }

    pub(super) fn dismiss_context_menu(&mut self) {
        let prior = self.dismiss_context_menu_returning_canvas();
        if let Some(canvas) = prior {
            self.overlay = Some(Overlay::GraphCanvas(canvas));
        }
        self.dirty = true;
    }

    fn dismiss_context_menu_returning_canvas(&mut self) -> Option<GraphCanvasState> {
        self.clear_context_menu_hits();
        match self.overlay.take() {
            Some(Overlay::ContextMenu(m)) => m.prior_canvas,
            other => {
                self.overlay = other;
                None
            }
        }
    }

    fn activate_context_menu_item(&mut self) {
        self.clear_context_menu_hits();
        let Some(Overlay::ContextMenu(m)) = self.overlay.take() else { return };
        let prior_canvas = m.prior_canvas;
        let Some(MenuEntry::Item { command, .. }) = m.entries.into_iter().nth(m.sel) else {
            if let Some(c) = prior_canvas {
                self.overlay = Some(Overlay::GraphCanvas(c));
            }
            return;
        };
        let keep_canvas = matches!(
            command,
            MenuCommand::GraphRecenter { full_screen: true, .. }
                | MenuCommand::GraphExpand { full_screen: true, .. }
                | MenuCommand::GraphToggleView { full_screen: true, .. }
                | MenuCommand::GraphCycleDir
                | MenuCommand::GraphCycleUmlDetail
                | MenuCommand::GraphYank { .. }
                | MenuCommand::GraphExportPrompt
                | MenuCommand::GraphToggleNoise
                | MenuCommand::GraphRefresh(_)
                | MenuCommand::GraphRouteStep(_)
                | MenuCommand::GraphChooseCallSite { full_screen: true }
                | MenuCommand::GraphExportAllRoutesPrompt
                | MenuCommand::GraphYankAllRoutes(_)
        );
        if keep_canvas && let Some(c) = prior_canvas {
            self.overlay = Some(Overlay::GraphCanvas(c));
        }
        match command {
            MenuCommand::Action(a) => self.do_action(a, None),
            MenuCommand::SidebarActivate => match self.layout.side_tab {
                SideTab::Files => self.click_sidebar_item(self.tree.sel),
                SideTab::Outline => self.click_sidebar_item(self.outline_sel),
            },
            MenuCommand::CopyPath => {
                let path = if self.focus == Focus::Sidebar && self.layout.side_tab == SideTab::Files {
                    self.tree.rows.get(self.tree.sel).map(|r| r.path.clone())
                } else {
                    self.code.buf.as_ref().map(|b| b.path.clone())
                };
                if let Some(p) = path {
                    let s = self.rel(&p);
                    self.clipboard_request = Some(s.clone());
                    self.toast(Level::Info, format!("copied path: {s}"));
                }
            }
            MenuCommand::SidebarToggleTab => {
                self.layout.side_tab = match self.layout.side_tab {
                    SideTab::Files => {
                        self.sync_outline_selection();
                        SideTab::Outline
                    }
                    SideTab::Outline => SideTab::Files,
                };
            }
            MenuCommand::DrawerOpenSelected => self.open_selected_hit(true),
            MenuCommand::DrawerFilter => {
                let tab = self.drawer.active();
                if matches!(tab, Tab::References | Tab::Grep) {
                    let text = self.drawer.list(tab).filter.clone();
                    self.prompt = Some(Prompt::with_text(PromptKind::Filter, text));
                }
            }
            MenuCommand::DrawerCycleRefFilter => {
                let list = &mut self.drawer.refs;
                list.ref_filter = list.ref_filter.next();
                list.rebuild_view(true);
            }
            MenuCommand::CommitCopySelection => self.commit_yank_selection(),
            MenuCommand::CommitClearSelection => self.commit_clear_selection(),
            MenuCommand::CommitToggleDiffMarkers => self.commit_toggle_diff_markers(),
            MenuCommand::GraphJump { tab, full_screen } => {
                let overlay_for_jump = full_screen.then_some(prior_canvas).flatten();
                let jumped = if self.graph_is_canvas_active(tab, full_screen) {
                    self.graph_jump_canvas_with_overlay(tab, true, overlay_for_jump)
                } else {
                    self.open_selected_graph_row_with_overlay(tab, true, overlay_for_jump)
                };
                if full_screen
                    && !jumped
                    && let Some(c) = prior_canvas
                {
                    self.overlay = Some(Overlay::GraphCanvas(c));
                }
            }
            MenuCommand::GraphRecenter { tab, full_screen } => self.graph_recenter_active(tab, full_screen),
            MenuCommand::GraphExpand { tab, full_screen } => self.graph_expand_active(tab, full_screen),
            MenuCommand::GraphToggleView { tab, full_screen } => self.toggle_graph_view_mode(tab, full_screen),
            MenuCommand::GraphOpenFullScreen(tab) => self.open_graph_canvas_for_tab(tab),
            MenuCommand::GraphCycleDir => self.graph_cycle_dir(),
            MenuCommand::GraphCycleUmlDetail => self.graph_cycle_uml_detail(),
            MenuCommand::GraphYank { tab, fmt } => self.yank_graph(tab, fmt),
            MenuCommand::GraphExportPrompt => {
                self.prompt = Some(Prompt::with_text(PromptKind::Command, "export-graph mermaid ".into()));
            }
            MenuCommand::AiRegenerate => self.ai_regenerate(),
            MenuCommand::AiCopyReply => self.ai_copy_latest_reply(),
            MenuCommand::AiClearThread => self.ai_clear_thread(),
            MenuCommand::EntryPin => self.entry_pin_current(),
            MenuCommand::EntryUnpin => self.entry_unpin_current(),
            MenuCommand::EntryFlow => self.entry_flow_command(),
            MenuCommand::GraphTogglePin => self.toggle_graph_pin(),
            MenuCommand::GraphToggleNoise => self.toggle_graph_noise(),
            MenuCommand::GraphRefresh(tab) => self.refresh_graph(tab),
            MenuCommand::GraphRouteStep(delta) => self.select_entry_route(delta),
            MenuCommand::GraphChooseCallSite { full_screen } => self.graph_expand_active(Tab::CallGraph, full_screen),
            MenuCommand::GraphExportAllRoutesPrompt => {
                self.prompt = Some(Prompt::with_text(PromptKind::Command, "export-routes mermaid ".into()));
            }
            MenuCommand::GraphYankAllRoutes(fmt) => self.yank_all_routes(fmt),
            MenuCommand::CloseTarget(kind) => match kind {
                CloseKind::Sidebar => {
                    self.layout.sidebar = false;
                    if self.focus == Focus::Sidebar {
                        self.focus = Focus::Code;
                    }
                }
                CloseKind::Drawer => {
                    self.close_drawer(true);
                }
                CloseKind::Ai => self.close_ai_panel(),
                CloseKind::Canvas => {
                    if let Some(c) = prior_canvas {
                        self.close_graph_canvas(c);
                    }
                }
                CloseKind::Preview => {
                    self.layout.preview = false;
                    self.cancel_lsp_preview();
                }
            },
        }
        self.dirty = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_rect_clamps_to_all_viewport_edges() {
        let area = Rect::new(0, 0, 80, 24);
        let entries = vec![
            act("Go to definition", "gd", Action::Definition),
            act("Go to implementations", "gI", Action::Implementation),
            MenuEntry::Separator,
            act("Open in $EDITOR", "Space E", Action::Edit),
        ];
        // Bottom-right corner flips left & up and stays above status line (row 23).
        let br = compute_menu_rect(area, 79, 22, &entries);
        assert!(br.x + br.width <= area.width);
        assert!(br.y + br.height < area.height);
        // Top-left stays inside.
        let tl = compute_menu_rect(area, 0, 0, &entries);
        assert_eq!((tl.x, tl.y), (0, 0));
        // Tiny terminal clamps gracefully.
        let tiny = compute_menu_rect(Rect::new(0, 0, 40, 12), 39, 11, &entries);
        assert!(tiny.x + tiny.width <= 40);
        assert!(tiny.y + tiny.height <= 11);
    }

    #[test]
    fn step_skips_separators_and_wraps() {
        let mut m = ContextMenuState {
            title: "T",
            anchor_x: 0,
            anchor_y: 0,
            entries: vec![act("A", "", Action::Help), MenuEntry::Separator, act("B", "", Action::Quit)],
            sel: 0,
            scroll: 0,
            prior_canvas: None,
        };
        m.step(1);
        assert_eq!(m.sel, 2);
        m.step(1);
        assert_eq!(m.sel, 0);
        m.step(-1);
        assert_eq!(m.sel, 2);
    }
}
