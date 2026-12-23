//! Unified popup menu engine (`Overlay::ContextMenu`) shared by the top menu bar
//! dropdowns and right-click context menus.
//!
//! Supports 1-level click-driven submenus, pointer-hover highlighting (DEC mode 1003 while
//! open), toggle checkmarks (`✓`), dimmed disabled items, viewport edge clamping, keyboard/mouse
//! navigation, and `Esc` / click-outside dismissal.

use std::borrow::Cow;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;

use super::super::scrollbar::{ScrollbarHit, ScrollbarId};
use super::graph::GraphCanvasState;
use super::menu_bar::MenuBarItem;
use super::mouse::{HitTarget, Region};
use super::{App, Focus, Level, Overlay, Prompt, PromptKind, SideTab, Tab};
use crate::graph::export::ExportFormat;
use crate::graph::model::{CallDir, GraphKind, MAX_DEPTH, MIN_DEPTH, UmlDetail};
use crate::text;
use crate::tui::keys::Action;

/// Action executed when a menu item is activated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MenuCommand {
    /// Standard keyboard action routed through [`App::do_action`].
    Action(Action),
    /// Reload the active file from disk (`:e!`).
    ReloadFile,
    /// Re-index the workspace (`:reindex`).
    Reindex,
    /// Search for the active visual selection (literal single-line text, or word fallback).
    SearchSelection,
    /// Clear active search highlights (`:noh`).
    ClearSearchHighlight,
    /// Open the Go-to-Line prompt (`:N`).
    GotoLinePrompt,
    /// Assign the next unused bookmark slot `a..=z` to the current cursor line.
    AddBookmark,
    /// Remove any bookmark(s) on the current file and line.
    RemoveBookmarkHere,
    /// Remove all bookmarks.
    ClearBookmarks,
    /// Toggle sticky scope headers (`:sticky`).
    ToggleSticky,
    /// Toggle relative line numbers (`:rnu` / `:nornu`).
    ToggleRelativeNumbers,
    /// Toggle top menu bar visibility (`:menubar`).
    ToggleMenuBar,
    /// Toggle vertical scrollbars visibility (`:scrollbars`).
    ToggleScrollbars,
    /// Toggle the bottom results drawer.
    ToggleDrawer,
    /// Toggle the AI assistant panel visibility (strict open/close, unlike focus-or-close `Space i`).
    ToggleAiPanel,
    /// Open/toggle the currently selected file-tree or outline row.
    SidebarActivate,
    /// Copy the selected file-tree entry's path (or active file's path).
    CopyPath,
    /// Switch between Files and Outline tabs in the sidebar.
    SidebarToggleTab,
    /// Collapse all expanded directories in the file tree.
    TreeCollapseAll,
    /// Open the selected drawer reference/grep row.
    DrawerOpenSelected,
    /// Open the `/` live-filter prompt for the active drawer tab.
    DrawerFilter,
    /// Clear the active drawer tab's text filter.
    DrawerClearFilter,
    /// Cycle `All` / `Writes [W]` / `Reads [R]` in the References tab.
    DrawerCycleRefFilter,
    /// Copy the active mouse selection from the `[Commit]` diff tab.
    CommitCopySelection,
    /// Clear the active mouse selection in the `[Commit]` diff tab.
    CommitClearSelection,
    /// Toggle whether `[Commit]` diff selection includes leading `+`/`-`/` ` markers.
    CommitToggleDiffMarkers,
    /// Close the Commit tab and bottom drawer (matching `q` in `commit_key`).
    CommitClose,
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
    /// Set Call Graph direction directly (`Callers`, `Callees`, `Both`).
    GraphSetDir(CallDir),
    /// Set UML detail level directly (`Names`, `Methods`, `All`).
    GraphSetUmlDetail(UmlDetail),
    /// Adjust graph traversal depth by `delta` (`+1` / `-1`).
    GraphDepth { tab: Tab, delta: isize },
    /// Reset 2D canvas pan to `(0, 0)`.
    GraphResetView { tab: Tab },
    /// Copy the graph to the clipboard in the chosen export format.
    GraphYank { tab: Tab, fmt: ExportFormat },
    /// Pre-fill `:export-graph mermaid ` in the command prompt.
    GraphExportPrompt,
    /// Toggle workspace LSP trust (`:trust` / `:untrust`).
    LspToggleTrust,
    /// Start the language server for the active file (`:lsp start`).
    LspStart,
    /// Restart active language servers (`:lsp restart`).
    LspRestart,
    /// Stop all language servers (`:lsp stop`).
    LspStop,
    /// Regenerate the latest AI reply.
    AiRegenerate,
    /// Copy the latest AI reply to the clipboard.
    AiCopyReply,
    /// Clear the active AI conversation thread.
    AiClearThread,
    /// Cancel an in-flight AI request.
    AiCancel,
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

/// One row inside a menu popup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MenuEntry {
    Item {
        label: Cow<'static, str>,
        shortcut: Cow<'static, str>,
        command: MenuCommand,
        enabled: bool,
        checked: Option<bool>,
    },
    Submenu {
        label: Cow<'static, str>,
        entries: Vec<MenuEntry>,
        enabled: bool,
    },
    Separator,
}

impl MenuEntry {
    pub fn is_selectable(&self) -> bool {
        matches!(self, MenuEntry::Item { enabled: true, .. } | MenuEntry::Submenu { enabled: true, .. })
    }
}

pub(super) const fn item(label: &'static str, shortcut: &'static str, command: MenuCommand) -> MenuEntry {
    MenuEntry::Item {
        label: Cow::Borrowed(label),
        shortcut: Cow::Borrowed(shortcut),
        command,
        enabled: true,
        checked: None,
    }
}

pub(super) const fn item_if(
    label: &'static str,
    shortcut: &'static str,
    command: MenuCommand,
    enabled: bool,
) -> MenuEntry {
    MenuEntry::Item { label: Cow::Borrowed(label), shortcut: Cow::Borrowed(shortcut), command, enabled, checked: None }
}

pub(super) const fn toggle(
    label: &'static str,
    shortcut: &'static str,
    command: MenuCommand,
    checked: bool,
    enabled: bool,
) -> MenuEntry {
    MenuEntry::Item {
        label: Cow::Borrowed(label),
        shortcut: Cow::Borrowed(shortcut),
        command,
        enabled,
        checked: Some(checked),
    }
}

pub(super) const fn act(label: &'static str, shortcut: &'static str, action: Action) -> MenuEntry {
    item(label, shortcut, MenuCommand::Action(action))
}

pub(super) const fn act_if(label: &'static str, shortcut: &'static str, action: Action, enabled: bool) -> MenuEntry {
    item_if(label, shortcut, MenuCommand::Action(action), enabled)
}

pub(super) const fn act_toggle(
    label: &'static str,
    shortcut: &'static str,
    action: Action,
    checked: bool,
    enabled: bool,
) -> MenuEntry {
    toggle(label, shortcut, MenuCommand::Action(action), checked, enabled)
}

pub(super) fn submenu(label: &'static str, entries: Vec<MenuEntry>, enabled: bool) -> MenuEntry {
    MenuEntry::Submenu { label: Cow::Borrowed(label), entries, enabled }
}

/// An open 1-level child submenu anchored to a parent row.
#[derive(Clone, Debug)]
pub struct MenuPopup {
    pub title: Cow<'static, str>,
    pub parent_rect: Rect,
    pub parent_row_y: u16,
    pub parent_idx: usize,
    pub entries: Vec<MenuEntry>,
    pub sel: usize,
    pub scroll: usize,
    pub manual_scroll: bool,
    pub last_rect: Rect,
}

impl MenuPopup {
    pub fn step(&mut self, delta: isize) {
        self.manual_scroll = false;
        step_entries(&self.entries, &mut self.sel, delta);
    }

    pub fn first_item(&self) -> usize {
        first_selectable(&self.entries)
    }

    pub fn last_item(&self) -> usize {
        last_selectable(&self.entries)
    }
}

/// State of an open popup menu (top menu bar dropdown or right-click context menu),
/// optionally with one open 1-level submenu.
#[derive(Clone, Debug)]
pub struct ContextMenuState {
    pub title: &'static str,
    /// Set when opened from the top menu bar (enables `Left`/`Right` cycling & `F10` toggle).
    pub bar: Option<MenuBarItem>,
    pub anchor_x: u16,
    pub anchor_y: u16,
    pub entries: Vec<MenuEntry>,
    pub sel: usize,
    pub scroll: usize,
    pub manual_scroll: bool,
    /// Last rendered rectangle of the root popup (used to anchor submenus).
    pub last_rect: Rect,
    /// Optional 1-level cascading submenu.
    pub sub: Option<MenuPopup>,
    /// When the menu was opened on top of the full-screen `Space G` graph canvas, dismissing
    /// or running an in-canvas command restores it.
    pub prior_canvas: Option<GraphCanvasState>,
}

impl ContextMenuState {
    pub fn new(
        title: &'static str,
        bar: Option<MenuBarItem>,
        anchor_x: u16,
        anchor_y: u16,
        entries: Vec<MenuEntry>,
        prior_canvas: Option<GraphCanvasState>,
    ) -> ContextMenuState {
        let sel = first_selectable(&entries);
        ContextMenuState {
            title,
            bar,
            anchor_x,
            anchor_y,
            entries,
            sel,
            scroll: 0,
            manual_scroll: false,
            last_rect: Rect::default(),
            sub: None,
            prior_canvas,
        }
    }

    pub fn step(&mut self, delta: isize) {
        self.manual_scroll = false;
        step_entries(&self.entries, &mut self.sel, delta);
    }

    pub fn first_item(&self) -> usize {
        first_selectable(&self.entries)
    }

    pub fn last_item(&self) -> usize {
        last_selectable(&self.entries)
    }
}

fn step_entries(entries: &[MenuEntry], sel: &mut usize, delta: isize) {
    let len = entries.len();
    if len == 0 || !entries.iter().any(MenuEntry::is_selectable) {
        return;
    }
    let step = if delta >= 0 { 1isize } else { -1 };
    let mut idx = (*sel).min(len - 1) as isize;
    for _ in 0..len {
        idx = (idx + step).rem_euclid(len as isize);
        if entries[idx as usize].is_selectable() {
            *sel = idx as usize;
            return;
        }
    }
}

fn first_selectable(entries: &[MenuEntry]) -> usize {
    entries.iter().position(MenuEntry::is_selectable).unwrap_or(0)
}

fn last_selectable(entries: &[MenuEntry]) -> usize {
    entries.iter().rposition(MenuEntry::is_selectable).unwrap_or(0)
}

/// Returns true if any row in `entries` displays a `✓` toggle mark.
pub fn has_toggle_column(entries: &[MenuEntry]) -> bool {
    entries.iter().any(|e| matches!(e, MenuEntry::Item { checked: Some(_), .. }))
}

fn popup_dimensions(area: Rect, entries: &[MenuEntry], top_reserved: u16, scrollbars: bool) -> (u16, u16, u16, u16) {
    let min_y = if area.height > top_reserved.saturating_add(3) { area.y.saturating_add(top_reserved) } else { area.y };
    let bottom = if area.height > 3 { area.y + area.height - 1 } else { area.y + area.height };
    let usable_h = bottom.saturating_sub(min_y).max(3.min(area.height));
    let height = (entries.len().saturating_add(2).min(u16::MAX as usize) as u16).min(usable_h).max(3);
    let has_sb = scrollbars && entries.len() > usize::from(height.saturating_sub(2)) && height >= 4;
    let check_w = if has_toggle_column(entries) { 2 } else { 0 };
    let content_w = entries
        .iter()
        .map(|e| match e {
            MenuEntry::Separator => 0,
            MenuEntry::Item { label, shortcut, .. } => {
                let lw = check_w + text::line_width(label, 4);
                let sw = text::line_width(shortcut, 4);
                if sw == 0 { lw + 2 } else { lw + sw + 4 }
            }
            MenuEntry::Submenu { label, .. } => check_w + text::line_width(label, 4) + 5,
        })
        .max()
        .unwrap_or(14)
        .saturating_add(usize::from(has_sb));
    let max_w = area.width.saturating_sub(2).max(4);
    let width = (content_w.saturating_add(2).min(u16::MAX as usize) as u16).max(18.min(max_w)).min(max_w);
    (width, height, min_y, bottom)
}

/// Computes the viewport-clamped popup rectangle anchored at `(anchor_x, anchor_y)`,
/// staying below `top_reserved` (the top menu bar) and above the bottom status line.
pub fn compute_menu_rect(
    area: Rect,
    anchor_x: u16,
    anchor_y: u16,
    entries: &[MenuEntry],
    top_reserved: u16,
    scrollbars: bool,
) -> Rect {
    if area.width < 4 || area.height < 3 {
        return Rect::default();
    }
    let (width, height, min_y, bottom) = popup_dimensions(area, entries, top_reserved, scrollbars);
    let x = if anchor_x.saturating_add(width) <= area.x + area.width {
        anchor_x
    } else {
        anchor_x.saturating_sub(width.saturating_sub(1))
    }
    .clamp(area.x, area.x + area.width.saturating_sub(width));

    let max_y = bottom.saturating_sub(height).max(min_y);
    let y = if anchor_y.saturating_add(height) <= bottom {
        anchor_y
    } else {
        anchor_y.saturating_sub(height.saturating_sub(1))
    }
    .clamp(min_y, max_y);

    Rect::new(x, y, width, height)
}

/// Computes the viewport-clamped rectangle for a 1-level child submenu anchored to the right
/// of `parent_rect` at `parent_row_y`, flipping left when space on the right is insufficient.
pub fn compute_submenu_rect(
    area: Rect,
    parent_rect: Rect,
    parent_row_y: u16,
    entries: &[MenuEntry],
    top_reserved: u16,
    scrollbars: bool,
) -> Rect {
    if area.width < 4 || area.height < 3 {
        return Rect::default();
    }
    let (width, height, min_y, bottom) = popup_dimensions(area, entries, top_reserved, scrollbars);
    let right_x = parent_rect.x.saturating_add(parent_rect.width);
    let x = if right_x.saturating_add(width) <= area.x + area.width {
        right_x
    } else {
        parent_rect.x.saturating_sub(width)
    }
    .clamp(area.x, area.x + area.width.saturating_sub(width));

    let max_y = bottom.saturating_sub(height).max(min_y);
    let y = parent_row_y.saturating_sub(1).clamp(min_y, max_y);
    Rect::new(x, y, width, height)
}

/// Builds the data-driven right-click context menu for `target`. Returns `None` for targets
/// that have no contextual menu (such as modal overlays).
pub fn build_menu(app: &App, target: HitTarget, on_selection: bool) -> Option<(&'static str, Vec<MenuEntry>)> {
    let mut built = match target {
        HitTarget::MarkdownBody { .. }
        | HitTarget::CodeModeBadge
        | HitTarget::JumpBack
        | HitTarget::JumpForward
        | HitTarget::CodeFrame
        | HitTarget::CodeText { .. }
        | HitTarget::Sticky { .. }
            if app.is_markdown_preview() =>
        {
            (
                "Markdown",
                vec![
                    act("Show raw Markdown", "Space M", Action::ToggleMarkdownPreview),
                    act("Open link…", "gf", Action::OpenReference),
                    MenuEntry::Separator,
                    act("Explain file with AI", "Space A", Action::AiExplainFile),
                    MenuEntry::Separator,
                    item("Copy file path", "", MenuCommand::CopyPath),
                    act("Open in editor", "Space E", Action::Edit),
                ],
            )
        }
        HitTarget::CodeText { .. } if on_selection => (
            "Selection",
            vec![
                act("Copy selection", "y", Action::Yank),
                act("Explain selection with AI", "ge", Action::AiExplain),
                act("Ask AI…", "Space q", Action::AiAsk),
                item("Search selection", "", MenuCommand::SearchSelection),
            ],
        ),
        HitTarget::CodeText { .. }
        | HitTarget::Sticky { .. }
        | HitTarget::CodeFrame
        | HitTarget::CodeModeBadge
        | HitTarget::JumpBack
        | HitTarget::JumpForward
        | HitTarget::MarkdownBody { .. }
            if app.code.buf.is_some() =>
        {
            let mut v = Vec::new();
            if app.is_markdown_file() {
                v.push(act("Show Markdown preview", "Space M", Action::ToggleMarkdownPreview));
                v.push(MenuEntry::Separator);
            }
            let goto_sub = vec![
                act("Declaration", "gD", Action::Declaration),
                act("Type definition", "gt", Action::TypeDefinition),
                act("Implementations", "gI", Action::Implementation),
                act("Include / import", "gf", Action::OpenReference),
                act("Header / source", "ga", Action::ToggleHeader),
            ];
            v.extend([
                act("Go to definition", "gd", Action::Definition),
                act("Find references", "gr", Action::References),
                act("Hover", "K", Action::Hover),
                submenu("Go to", goto_sub, true),
                MenuEntry::Separator,
                act("Call graph", "gc", Action::CallGraph),
                act("UML diagram", "gu", Action::UmlSymbol),
                act("Show commit for line", "gB", Action::ShowCommit),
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
                act("Explain with AI", "ge", Action::AiExplain),
                act("Search word", "*", Action::SearchWord(true)),
                MenuEntry::Separator,
                act("Copy line", "yy", Action::YankLine),
                item("Copy file path", "", MenuCommand::CopyPath),
                act("Open in editor", "Space E", Action::Edit),
                item("Add bookmark", "m", MenuCommand::AddBookmark),
            ]);
            ("Code", v)
        }
        HitTarget::CodeFrame
        | HitTarget::CodeText { .. }
        | HitTarget::Sticky { .. }
        | HitTarget::CodeModeBadge
        | HitTarget::JumpBack
        | HitTarget::JumpForward
        | HitTarget::MarkdownBody { .. } => (
            "Workspace",
            vec![
                act("Find file…", "Space f", Action::FindFile),
                act("Find symbol…", "Space s", Action::FindSymbol),
                act("Grep workspace…", "Space /", Action::GrepPrompt),
                act("Entry points…", "Space r", Action::EntryPoints),
                act("Key bindings", "F1", Action::Help),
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
                    item("Collapse all", "", MenuCommand::TreeCollapseAll),
                    item("Close sidebar", "q", MenuCommand::CloseTarget(CloseKind::Sidebar)),
                ],
            ),
            SideTab::Outline => (
                "Outline",
                vec![
                    item("Jump to symbol", "Enter", MenuCommand::SidebarActivate),
                    MenuEntry::Separator,
                    item("Switch to Files", "Tab", MenuCommand::SidebarToggleTab),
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
            Tab::References => {
                let mut v = vec![
                    item("Open result", "Enter", MenuCommand::DrawerOpenSelected),
                    item("Filter…", "/", MenuCommand::DrawerFilter),
                    item("Show: All / Writes / Reads", "w", MenuCommand::DrawerCycleRefFilter),
                ];
                if !app.drawer.refs.filter.is_empty() {
                    v.push(item("Clear filter", "", MenuCommand::DrawerClearFilter));
                }
                v.push(MenuEntry::Separator);
                v.push(item("Close drawer", "q", MenuCommand::CloseTarget(CloseKind::Drawer)));
                ("References", v)
            }
            Tab::Grep => {
                let mut v = vec![
                    item("Open result", "Enter", MenuCommand::DrawerOpenSelected),
                    item("Filter…", "/", MenuCommand::DrawerFilter),
                ];
                if !app.drawer.grep.filter.is_empty() {
                    v.push(item("Clear filter", "", MenuCommand::DrawerClearFilter));
                }
                v.push(MenuEntry::Separator);
                v.push(item("Close drawer", "q", MenuCommand::CloseTarget(CloseKind::Drawer)));
                ("Grep", v)
            }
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
                v.push(item("Close drawer", "q", MenuCommand::CommitClose));
                ("Commit", v)
            }
        },
        HitTarget::AiFrame | HitTarget::AiBody { .. } | HitTarget::AiModelBadge | HitTarget::AiInput => {
            let mut v = vec![
                act("Ask follow-up…", "Space q", Action::AiAsk),
                item("Regenerate", "r", MenuCommand::AiRegenerate),
                item("Copy reply", "y", MenuCommand::AiCopyReply),
                item("Clear conversation", "c", MenuCommand::AiClearThread),
            ];
            if app.ai.busy {
                v.push(item("Cancel request", "Esc", MenuCommand::AiCancel));
            }
            v.extend([
                MenuEntry::Separator,
                act("AI model…", "m", Action::AiModelPicker),
                item("Close panel", "q", MenuCommand::CloseTarget(CloseKind::Ai)),
            ]);
            ("AI Panel", v)
        }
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

    // Contextual mouse recovery: only while the top menu bar is hidden, expose "Show menu bar"
    // at the bottom of pane context menus (omitted on full-screen `Space G` canvas).
    let is_full_screen_canvas = matches!(target, HitTarget::GraphCanvas { full_screen: true, .. });
    if !app.cfg.ui.menu_bar && !is_full_screen_canvas {
        built.1.push(MenuEntry::Separator);
        built.1.push(item("Show menu bar", "", MenuCommand::ToggleMenuBar));
    }

    Some(built)
}

fn graph_menu(app: &App, tab: Tab, full_screen: bool) -> (&'static str, Vec<MenuEntry>) {
    let title = if tab == Tab::Uml { "UML" } else { "Call Graph" };
    let is_entry_path = tab == Tab::CallGraph && app.drawer.call_graph.is_entry_path();
    let pane = app.drawer.graph(tab);
    let in_canvas = app.graph_is_canvas_active(tab, full_screen);
    let depth = pane.graph.as_ref().map(|g| g.depth).unwrap_or(2);
    let has_graph = pane.graph.is_some();

    let mut v = vec![
        item("Jump to symbol", "Enter", MenuCommand::GraphJump { tab, full_screen }),
        item("Re-center here", "f", MenuCommand::GraphRecenter { tab, full_screen }),
    ];
    if is_entry_path {
        if app.drawer.call_graph.active_entry_hop_has_multiple_sites(in_canvas) {
            v.push(item("Choose call site", "o", MenuCommand::GraphChooseCallSite { full_screen }));
        }
        if app.drawer.call_graph.entry_route_count() > 1 {
            v.push(item("Previous route", ",", MenuCommand::GraphRouteStep(-1)));
            v.push(item("Next route", ".", MenuCommand::GraphRouteStep(1)));
        }
    } else {
        v.push(item("Expand", "o", MenuCommand::GraphExpand { tab, full_screen }));
    }
    v.extend([
        MenuEntry::Separator,
        item(
            if in_canvas { "Show as tree" } else { "Show as canvas" },
            "v",
            MenuCommand::GraphToggleView { tab, full_screen },
        ),
    ]);
    if !full_screen {
        v.push(item("Full screen", "Space G", MenuCommand::GraphOpenFullScreen(tab)));
    }
    if !is_entry_path {
        v.push(item_if("More depth", "+", MenuCommand::GraphDepth { tab, delta: 1 }, has_graph && depth < MAX_DEPTH));
        v.push(item_if("Less depth", "-", MenuCommand::GraphDepth { tab, delta: -1 }, has_graph && depth > MIN_DEPTH));
    }

    if tab == Tab::CallGraph {
        if !is_entry_path {
            let cur_dir = match pane.graph.as_ref().map(|g| g.kind) {
                Some(GraphKind::CallGraph { dir }) => dir,
                _ => CallDir::Both,
            };
            let dir_entries = vec![
                toggle(
                    "Callers",
                    "",
                    MenuCommand::GraphSetDir(CallDir::Callers),
                    cur_dir == CallDir::Callers,
                    has_graph,
                ),
                toggle(
                    "Callees",
                    "",
                    MenuCommand::GraphSetDir(CallDir::Callees),
                    cur_dir == CallDir::Callees,
                    has_graph,
                ),
                toggle("Both", "", MenuCommand::GraphSetDir(CallDir::Both), cur_dir == CallDir::Both, has_graph),
            ];
            v.push(submenu("Direction", dir_entries, has_graph));
        }
    } else {
        let cur_detail = match pane.graph.as_ref().map(|g| g.kind) {
            Some(GraphKind::Uml { detail, .. }) => detail,
            _ => UmlDetail::Methods,
        };
        let detail_entries = vec![
            toggle(
                "Names",
                "",
                MenuCommand::GraphSetUmlDetail(UmlDetail::Names),
                cur_detail == UmlDetail::Names,
                has_graph,
            ),
            toggle(
                "Methods",
                "",
                MenuCommand::GraphSetUmlDetail(UmlDetail::Methods),
                cur_detail == UmlDetail::Methods,
                has_graph,
            ),
            toggle("All", "", MenuCommand::GraphSetUmlDetail(UmlDetail::All), cur_detail == UmlDetail::All, has_graph),
        ];
        v.push(submenu("Detail", detail_entries, has_graph));
    }

    if in_canvas {
        v.push(item("Reset view", "0", MenuCommand::GraphResetView { tab }));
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

    let copy_as = vec![
        item_if("Mermaid", "ym", MenuCommand::GraphYank { tab, fmt: ExportFormat::Mermaid }, has_graph),
        item_if("PlantUML", "yp", MenuCommand::GraphYank { tab, fmt: ExportFormat::PlantUml }, has_graph),
        item_if("DOT", "yd", MenuCommand::GraphYank { tab, fmt: ExportFormat::Dot }, has_graph),
        item_if("Unicode", "yu", MenuCommand::GraphYank { tab, fmt: ExportFormat::Unicode }, has_graph),
    ];
    v.extend([
        MenuEntry::Separator,
        submenu("Copy as", copy_as, has_graph),
        item_if("Export…", "x", MenuCommand::GraphExportPrompt, has_graph),
    ]);
    if is_entry_path {
        v.push(item_if(
            "Copy all routes (Mermaid)",
            "",
            MenuCommand::GraphYankAllRoutes(ExportFormat::Mermaid),
            has_graph,
        ));
        v.push(item_if("Export all routes…", ":export-routes", MenuCommand::GraphExportAllRoutesPrompt, has_graph));
    }
    v.extend([
        MenuEntry::Separator,
        item(
            if full_screen { "Close" } else { "Close drawer" },
            if full_screen { "Esc" } else { "q" },
            MenuCommand::CloseTarget(if full_screen { CloseKind::Canvas } else { CloseKind::Drawer }),
        ),
    ]);
    (title, v)
}

impl App {
    pub(super) fn context_menu_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let in_sub = matches!(&self.overlay, Some(Overlay::ContextMenu(m)) if m.sub.is_some());
        let bar = match &self.overlay {
            Some(Overlay::ContextMenu(m)) => m.bar,
            _ => return,
        };

        if key.code == KeyCode::F(10) {
            if bar.is_some() {
                self.dismiss_context_menu();
            } else if matches!(&self.overlay, Some(Overlay::ContextMenu(m)) if m.prior_canvas.is_none()) {
                self.open_bar_menu(MenuBarItem::File, None);
            }
            return;
        }
        if key.code == KeyCode::Char('q') || (key.code == KeyCode::Char('c') && ctrl) {
            self.dismiss_context_menu();
            return;
        }
        if key.code == KeyCode::Esc {
            if in_sub {
                self.clear_submenu_hits();
                if let Some(Overlay::ContextMenu(m)) = &mut self.overlay {
                    m.sub = None;
                }
            } else {
                self.dismiss_context_menu();
            }
            return;
        }

        if in_sub {
            match key.code {
                KeyCode::Char('j') | KeyCode::Down | KeyCode::Tab => {
                    if let Some(Overlay::ContextMenu(m)) = &mut self.overlay
                        && let Some(sub) = &mut m.sub
                    {
                        sub.step(1);
                    }
                }
                KeyCode::Char('k') | KeyCode::Up | KeyCode::BackTab => {
                    if let Some(Overlay::ContextMenu(m)) = &mut self.overlay
                        && let Some(sub) = &mut m.sub
                    {
                        sub.step(-1);
                    }
                }
                KeyCode::Char('g') | KeyCode::Home => {
                    if let Some(Overlay::ContextMenu(m)) = &mut self.overlay
                        && let Some(sub) = &mut m.sub
                    {
                        sub.sel = sub.first_item();
                        sub.manual_scroll = false;
                    }
                }
                KeyCode::Char('G') | KeyCode::End => {
                    if let Some(Overlay::ContextMenu(m)) = &mut self.overlay
                        && let Some(sub) = &mut m.sub
                    {
                        sub.sel = sub.last_item();
                        sub.manual_scroll = false;
                    }
                }
                KeyCode::Char('h') | KeyCode::Left => {
                    self.clear_submenu_hits();
                    if let Some(Overlay::ContextMenu(m)) = &mut self.overlay {
                        m.sub = None;
                    }
                }
                KeyCode::Enter | KeyCode::Char(' ') => self.activate_context_menu_item(),
                _ => {}
            }
            return;
        }

        match key.code {
            KeyCode::Char('j') | KeyCode::Down | KeyCode::Tab => {
                if let Some(Overlay::ContextMenu(m)) = &mut self.overlay {
                    m.step(1);
                }
            }
            KeyCode::Char('k') | KeyCode::Up | KeyCode::BackTab => {
                if let Some(Overlay::ContextMenu(m)) = &mut self.overlay {
                    m.step(-1);
                }
            }
            KeyCode::Char('g') | KeyCode::Home => {
                if let Some(Overlay::ContextMenu(m)) = &mut self.overlay {
                    m.sel = m.first_item();
                    m.manual_scroll = false;
                }
            }
            KeyCode::Char('G') | KeyCode::End => {
                if let Some(Overlay::ContextMenu(m)) = &mut self.overlay {
                    m.sel = m.last_item();
                    m.manual_scroll = false;
                }
            }
            KeyCode::Char('l') | KeyCode::Right => {
                let opened = self.open_selected_submenu(None);
                if !opened && let Some(b) = bar {
                    let prior = self.dismiss_context_menu_returning_canvas();
                    self.open_bar_menu(b.next(), prior);
                }
            }
            KeyCode::Char('h') | KeyCode::Left => {
                if let Some(b) = bar {
                    let prior = self.dismiss_context_menu_returning_canvas();
                    self.open_bar_menu(b.prev(), prior);
                }
            }
            KeyCode::Enter | KeyCode::Char(' ') => self.activate_context_menu_item(),
            _ => {}
        }
    }

    pub(super) fn context_menu_mouse(&mut self, ev: MouseEvent, hit: Option<Region>) {
        match ev.kind {
            MouseEventKind::Moved | MouseEventKind::Drag(MouseButton::Left | MouseButton::Right) => {
                if let Some(r) = hit
                    && let HitTarget::ContextMenuList { depth, first } = r.target
                {
                    let idx = first + r.row_index(ev.row);
                    if let Some(Overlay::ContextMenu(m)) = &mut self.overlay {
                        if depth == 0 {
                            if m.entries.get(idx).is_some_and(MenuEntry::is_selectable) && m.sel != idx {
                                m.sel = idx;
                                self.dirty = true;
                            }
                        } else if let Some(sub) = &mut m.sub
                            && sub.entries.get(idx).is_some_and(MenuEntry::is_selectable)
                            && sub.sel != idx
                        {
                            sub.sel = idx;
                            self.dirty = true;
                        }
                    }
                }
            }
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                let delta = if matches!(ev.kind, MouseEventKind::ScrollDown) { 1 } else { -1 };
                let target_depth = match hit.map(|r| r.target) {
                    Some(HitTarget::ContextMenuList { depth, .. }) => depth,
                    _ => match &self.overlay {
                        Some(Overlay::ContextMenu(m)) if m.sub.is_some() => 1,
                        _ => 0,
                    },
                };
                if target_depth == 0 {
                    self.clear_submenu_hits();
                }
                if let Some(Overlay::ContextMenu(m)) = &mut self.overlay {
                    if target_depth > 0
                        && let Some(sub) = &mut m.sub
                    {
                        sub.step(delta);
                    } else {
                        m.sub = None;
                        m.step(delta);
                    }
                }
            }
            MouseEventKind::Down(MouseButton::Left) => match hit.map(|r| r.target) {
                Some(HitTarget::MenuBar(which)) => {
                    let cur_bar = match &self.overlay {
                        Some(Overlay::ContextMenu(m)) => m.bar,
                        _ => None,
                    };
                    if cur_bar == Some(which) {
                        self.dismiss_context_menu();
                    } else {
                        let prior = self.dismiss_context_menu_returning_canvas();
                        self.open_bar_menu(which, prior);
                    }
                }
                Some(HitTarget::ContextMenuList { depth, first }) => {
                    let row = hit.unwrap().row_index(ev.row);
                    let idx = first + row;
                    if depth == 0 {
                        let kind = match &self.overlay {
                            Some(Overlay::ContextMenu(m)) => match m.entries.get(idx) {
                                Some(MenuEntry::Item { enabled: true, .. }) => Some(false),
                                Some(MenuEntry::Submenu { enabled: true, .. }) => Some(true),
                                _ => None,
                            },
                            _ => None,
                        };
                        match kind {
                            Some(false) => {
                                if let Some(Overlay::ContextMenu(m)) = &mut self.overlay {
                                    m.sel = idx;
                                    m.sub = None;
                                }
                                self.activate_context_menu_item();
                            }
                            Some(true) => {
                                let already = matches!(
                                    &self.overlay,
                                    Some(Overlay::ContextMenu(m))
                                        if m.sub.as_ref().is_some_and(|s| s.parent_idx == idx)
                                );
                                if let Some(Overlay::ContextMenu(m)) = &mut self.overlay {
                                    m.sel = idx;
                                }
                                if already {
                                    self.clear_submenu_hits();
                                    if let Some(Overlay::ContextMenu(m)) = &mut self.overlay {
                                        m.sub = None;
                                    }
                                } else {
                                    self.open_selected_submenu(Some(ev.row));
                                }
                            }
                            None => {}
                        }
                    } else {
                        let ok = matches!(
                            &self.overlay,
                            Some(Overlay::ContextMenu(m))
                                if m.sub
                                    .as_ref()
                                    .and_then(|s| s.entries.get(idx))
                                    .is_some_and(|e| matches!(e, MenuEntry::Item { enabled: true, .. }))
                        );
                        if ok {
                            if let Some(Overlay::ContextMenu(m)) = &mut self.overlay
                                && let Some(sub) = &mut m.sub
                            {
                                sub.sel = idx;
                            }
                            self.activate_context_menu_item();
                        }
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
        self.hits.retain(|r| {
            !matches!(
                r.target,
                HitTarget::ContextMenuFrame
                    | HitTarget::ContextMenuList { .. }
                    | HitTarget::Scrollbar(ScrollbarHit { id: ScrollbarId::ContextMenu { .. }, .. })
            )
        });
    }

    fn clear_submenu_hits(&mut self) {
        self.hits.retain(|r| {
            !matches!(
                r.target,
                HitTarget::ContextMenuList { depth: 1.., .. }
                    | HitTarget::Scrollbar(ScrollbarHit { id: ScrollbarId::ContextMenu { depth: 1.. }, .. })
            )
        });
    }

    fn open_selected_submenu(&mut self, click_row_y: Option<u16>) -> bool {
        self.clear_submenu_hits();
        let Some(Overlay::ContextMenu(m)) = &mut self.overlay else { return false };
        let idx = m.sel;
        let Some(MenuEntry::Submenu { label, entries, enabled: true }) = m.entries.get(idx).cloned() else {
            return false;
        };
        let parent_rect = if m.last_rect.width > 0 {
            m.last_rect
        } else {
            let area = Rect::new(0, 0, self.last_width.max(40), self.last_height.max(12));
            let top_reserved = if self.cfg.ui.menu_bar && m.prior_canvas.is_none() { 1 } else { 0 };
            compute_menu_rect(area, m.anchor_x, m.anchor_y, &m.entries, top_reserved, self.cfg.ui.scrollbars)
        };
        let row_y = click_row_y
            .unwrap_or_else(|| parent_rect.y.saturating_add(1).saturating_add(idx.saturating_sub(m.scroll) as u16));
        let sel = first_selectable(&entries);
        m.sub = Some(MenuPopup {
            title: label,
            parent_rect,
            parent_row_y: row_y,
            parent_idx: idx,
            entries,
            sel,
            scroll: 0,
            manual_scroll: false,
            last_rect: Rect::default(),
        });
        true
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
        // If focused on a root submenu row (keyboard Enter/Space), open it rather than closing.
        let is_root_submenu = matches!(
            &self.overlay,
            Some(Overlay::ContextMenu(m))
                if m.sub.is_none()
                    && matches!(m.entries.get(m.sel), Some(MenuEntry::Submenu { enabled: true, .. }))
        );
        if is_root_submenu {
            self.open_selected_submenu(None);
            self.dirty = true;
            return;
        }
        self.clear_context_menu_hits();
        let Some(Overlay::ContextMenu(m)) = self.overlay.take() else { return };
        let prior_canvas = m.prior_canvas;
        let selected_entry =
            if let Some(sub) = m.sub { sub.entries.into_iter().nth(sub.sel) } else { m.entries.into_iter().nth(m.sel) };
        let Some(MenuEntry::Item { command, enabled: true, .. }) = selected_entry else {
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
                | MenuCommand::GraphSetDir(_)
                | MenuCommand::GraphSetUmlDetail(_)
                | MenuCommand::GraphDepth { .. }
                | MenuCommand::GraphResetView { .. }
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
            MenuCommand::Action(a) => {
                if self.focus != Focus::Code
                    && (super::actions::is_code_action(&a)
                        || matches!(a, Action::JumpBack | Action::JumpForward | Action::GotoMark(_)))
                {
                    self.focus = Focus::Code;
                    self.ai.input_focused = false;
                }
                self.do_action(a, None);
            }
            MenuCommand::ReloadFile => self.reload_active(true),
            MenuCommand::Reindex => self.restart_index(false),
            MenuCommand::SearchSelection => self.search_selection(),
            MenuCommand::ClearSearchHighlight => {
                if let Some(s) = &mut self.search {
                    s.show = false;
                }
            }
            MenuCommand::GotoLinePrompt => {
                self.cancel_cursor_lsp_requests();
                self.prompt = Some(Prompt::new(PromptKind::GotoLine));
            }
            MenuCommand::AddBookmark => {
                if self.code.buf.is_none() {
                    return self.toast(Level::Info, "no file open".into());
                }
                if let Some(slot) = ('a'..='z').find(|c| !self.marks.contains_key(c)) {
                    self.do_action(Action::SetMark(slot), None);
                } else {
                    self.toast(Level::Warn, "all 26 bookmarks (a-z) are in use — clear one first".into());
                }
            }
            MenuCommand::RemoveBookmarkHere => {
                let Some(path) = self.code.buf.as_ref().map(|b| b.path.clone()) else { return };
                let line = self.code.cur.line;
                let removed: Vec<char> =
                    self.marks.iter().filter(|(_, m)| m.path == path && m.line == line).map(|(&c, _)| c).collect();
                for c in &removed {
                    self.marks.remove(c);
                }
                if removed.is_empty() {
                    self.toast(Level::Info, "no bookmark on this line".into());
                } else {
                    let list: String = removed.iter().map(|c| format!("'{c}")).collect::<Vec<_>>().join(", ");
                    self.toast(Level::Info, format!("removed bookmark {list}"));
                }
            }
            MenuCommand::ClearBookmarks => {
                let n = self.marks.len();
                self.marks.clear();
                self.toast(Level::Info, format!("cleared {n} bookmark(s)"));
            }
            MenuCommand::ToggleSticky => {
                self.cfg.ui.sticky_headers = !self.cfg.ui.sticky_headers;
                let state = if self.cfg.ui.sticky_headers { "on" } else { "off" };
                self.toast(Level::Info, format!("sticky scope headers {state}"));
            }
            MenuCommand::ToggleRelativeNumbers => {
                self.cfg.ui.relative_line_numbers = !self.cfg.ui.relative_line_numbers;
                let state = if self.cfg.ui.relative_line_numbers { "on" } else { "off" };
                self.toast(Level::Info, format!("relative line numbers {state}"));
            }
            MenuCommand::ToggleMenuBar => self.set_menu_bar_mode("toggle"),
            MenuCommand::ToggleScrollbars => self.set_scrollbars_mode("toggle"),
            MenuCommand::ToggleDrawer => {
                self.layout.drawer = !self.layout.drawer;
                if self.layout.drawer {
                    self.cancel_cursor_lsp_requests();
                    self.focus = Focus::Drawer;
                    self.ai.input_focused = false;
                } else {
                    self.cancel_lsp_refs();
                    if self.layout.zoom && self.focus == Focus::Drawer {
                        self.layout.zoom = false;
                    }
                    if self.focus == Focus::Drawer {
                        self.focus = Focus::Code;
                    }
                }
            }
            MenuCommand::ToggleAiPanel => {
                if self.layout.ai {
                    self.close_ai_panel();
                } else {
                    self.open_ai_panel(true);
                }
            }
            MenuCommand::SidebarActivate => match self.layout.side_tab {
                SideTab::Files => self.click_sidebar_item(self.tree.sel),
                SideTab::Outline => self.click_sidebar_item(self.outline_sel),
            },
            MenuCommand::CopyPath => {
                let path = if self.focus == Focus::Sidebar && self.layout.side_tab == SideTab::Files {
                    self.tree
                        .rows
                        .get(self.tree.sel)
                        .map(|r| r.path.clone())
                        .or_else(|| self.code.buf.as_ref().map(|b| b.path.clone()))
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
            MenuCommand::TreeCollapseAll => {
                self.tree.expanded.clear();
                self.rebuild_tree();
            }
            MenuCommand::DrawerOpenSelected => self.open_selected_hit(true),
            MenuCommand::DrawerFilter => {
                let tab = self.drawer.active();
                if matches!(tab, Tab::References | Tab::Grep) {
                    let text = self.drawer.list(tab).filter.clone();
                    self.prompt = Some(Prompt::with_text(PromptKind::Filter, text));
                }
            }
            MenuCommand::DrawerClearFilter => {
                let tab = self.drawer.active();
                if matches!(tab, Tab::References | Tab::Grep) {
                    self.apply_filter(String::new());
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
            MenuCommand::CommitClose => {
                self.commit_clear_selection();
                self.drawer.commit.open = false;
                if !self.drawer.call_graph.pinned {
                    self.drawer.tab = Some(Tab::References);
                }
                self.close_drawer(true);
            }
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
            MenuCommand::GraphSetDir(dir) => self.graph_set_dir(dir),
            MenuCommand::GraphSetUmlDetail(detail) => self.graph_set_uml_detail(detail),
            MenuCommand::GraphDepth { tab, delta } => self.adjust_graph_depth(tab, delta),
            MenuCommand::GraphResetView { tab } => {
                let p = self.drawer.graph_mut(tab);
                p.canvas_auto_center = false;
                p.canvas_pan = (0, 0);
            }
            MenuCommand::GraphYank { tab, fmt } => self.yank_graph(tab, fmt),
            MenuCommand::GraphExportPrompt => {
                self.prompt = Some(Prompt::with_text(PromptKind::Command, "export-graph mermaid ".into()));
            }
            MenuCommand::LspToggleTrust => {
                if self.lsp.is_trusted() {
                    self.cmd_untrust();
                } else {
                    self.cmd_trust("");
                }
            }
            MenuCommand::LspStart => self.cmd_lsp("start"),
            MenuCommand::LspRestart => self.cmd_lsp("restart"),
            MenuCommand::LspStop => self.cmd_lsp("stop"),
            MenuCommand::AiRegenerate => self.ai_regenerate(),
            MenuCommand::AiCopyReply => self.ai_copy_latest_reply(),
            MenuCommand::AiClearThread => self.ai_clear_thread(),
            MenuCommand::AiCancel => {
                if self.ai.busy {
                    self.ai_cancel();
                    self.toast(Level::Info, "AI request cancelled".into());
                }
            }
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
                    if self.layout.zoom && self.focus == Focus::Sidebar {
                        self.layout.zoom = false;
                    }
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
            act("Open in editor", "Space E", Action::Edit),
        ];
        // Bottom-right corner flips left & up and stays above status line (row 23).
        let br = compute_menu_rect(area, 79, 22, &entries, 1, true);
        assert!(br.x + br.width <= area.width);
        assert!(br.y + br.height < area.height);
        assert!(br.y >= 1, "must stay below top menu bar");
        // Top-left stays below menu bar when top_reserved == 1.
        let tl = compute_menu_rect(area, 0, 0, &entries, 1, true);
        assert_eq!((tl.x, tl.y), (0, 1));
        // Tiny terminal clamps gracefully.
        let tiny = compute_menu_rect(Rect::new(0, 0, 40, 12), 39, 11, &entries, 1, true);
        assert!(tiny.x + tiny.width <= 40);
        assert!(tiny.y + tiny.height <= 11);
    }

    #[test]
    fn submenu_flips_left_near_right_edge_and_clamps_at_40x12() {
        let area = Rect::new(0, 0, 40, 12);
        let entries = vec![act("Callers", "", Action::Help), act("Callees", "", Action::Quit)];
        let parent = Rect::new(25, 2, 14, 6);
        let sub = compute_submenu_rect(area, parent, 4, &entries, 1, true);
        assert!(sub.x + sub.width <= 40);
        assert!(sub.x < parent.x, "expected submenu to flip left of parent, got {sub:?}");
        assert!(sub.y >= 1 && sub.y + sub.height < 12);
    }

    #[test]
    fn step_skips_separators_and_disabled_items_and_handles_all_disabled() {
        let mut m = ContextMenuState::new(
            "T",
            None,
            0,
            0,
            vec![
                act("A", "", Action::Help),
                MenuEntry::Separator,
                act_if("Disabled", "", Action::Edit, false),
                act("B", "", Action::Quit),
            ],
            None,
        );
        assert_eq!(m.sel, 0);
        m.step(1);
        assert_eq!(m.sel, 3);
        m.step(1);
        assert_eq!(m.sel, 0);
        m.step(-1);
        assert_eq!(m.sel, 3);

        let mut all_off = ContextMenuState::new(
            "Empty",
            None,
            0,
            0,
            vec![
                act_if("Off1", "", Action::Help, false),
                MenuEntry::Separator,
                act_if("Off2", "", Action::Quit, false),
            ],
            None,
        );
        all_off.step(1);
        all_off.step(-1);
        assert_eq!(all_off.sel, 0);
    }
}
