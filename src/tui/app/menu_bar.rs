//! Quiet 6-item top menu bar (`File  Go  Search  View  Tools  Help`) and shared
//! dynamic submenu builders (Bookmarks, Language servers).
//!
//! Global menu dropdowns keep a stable item order and dim inapplicable actions instead
//! of hiding them; all `enabled` and `checked` flags derive purely from in-memory state
//! with zero filesystem I/O.

use std::borrow::Cow;

use super::context_menu::{
    ContextMenuState, MenuCommand, MenuEntry, act, act_if, act_toggle, item, item_if, submenu, toggle,
};
use super::graph::GraphCanvasState;
use super::{App, Focus, Level, Overlay, SideTab, Tab};
use crate::lsp::registry::LspServerId;
use crate::text;
use crate::tui::keys::Action;
use crate::tui::render::clip;

/// Top-level items in the 1-row application menu bar (total width: 37 columns).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuBarItem {
    File,
    Go,
    Search,
    View,
    Tools,
    Help,
}

impl MenuBarItem {
    pub const ALL: [MenuBarItem; 6] = [
        MenuBarItem::File,
        MenuBarItem::Go,
        MenuBarItem::Search,
        MenuBarItem::View,
        MenuBarItem::Tools,
        MenuBarItem::Help,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            MenuBarItem::File => " File ",
            MenuBarItem::Go => " Go ",
            MenuBarItem::Search => " Search ",
            MenuBarItem::View => " View ",
            MenuBarItem::Tools => " Tools ",
            MenuBarItem::Help => " Help ",
        }
    }

    pub const fn title(self) -> &'static str {
        match self {
            MenuBarItem::File => "File",
            MenuBarItem::Go => "Go",
            MenuBarItem::Search => "Search",
            MenuBarItem::View => "View",
            MenuBarItem::Tools => "Tools",
            MenuBarItem::Help => "Help",
        }
    }

    /// Column offset of this menu label from the left edge of the menu bar.
    pub fn x_offset(self) -> u16 {
        let mut x = 0u16;
        for m in Self::ALL {
            if m == self {
                return x;
            }
            x += m.label().len() as u16;
        }
        x
    }

    pub const fn next(self) -> MenuBarItem {
        match self {
            MenuBarItem::File => MenuBarItem::Go,
            MenuBarItem::Go => MenuBarItem::Search,
            MenuBarItem::Search => MenuBarItem::View,
            MenuBarItem::View => MenuBarItem::Tools,
            MenuBarItem::Tools => MenuBarItem::Help,
            MenuBarItem::Help => MenuBarItem::File,
        }
    }

    pub const fn prev(self) -> MenuBarItem {
        match self {
            MenuBarItem::File => MenuBarItem::Help,
            MenuBarItem::Go => MenuBarItem::File,
            MenuBarItem::Search => MenuBarItem::Go,
            MenuBarItem::View => MenuBarItem::Search,
            MenuBarItem::Tools => MenuBarItem::View,
            MenuBarItem::Help => MenuBarItem::Tools,
        }
    }
}

/// Builds the stable dropdown entries for a top-level menu bar item.
pub fn build_bar_menu(app: &App, which: MenuBarItem) -> Vec<MenuEntry> {
    let has_file = app.code.buf.is_some();
    let is_md = app.is_markdown_file();
    let md_preview = app.is_markdown_preview();
    let raw_code = app.code.buf.as_ref().is_some_and(|b| !b.binary && !b.too_large) && !md_preview;
    let can_copy_path = has_file
        || (app.focus == Focus::Sidebar
            && app.layout.side_tab == SideTab::Files
            && app.tree.rows.get(app.tree.sel).is_some());

    match which {
        MenuBarItem::File => vec![
            item_if("Reload", ":e!", MenuCommand::ReloadFile, has_file),
            act_if("Open in editor", "Space E", Action::Edit, has_file),
            item_if("Copy path", "", MenuCommand::CopyPath, can_copy_path),
            MenuEntry::Separator,
            act("Settings…", ":settings", Action::OpenSettings),
            item("Re-index", ":reindex", MenuCommand::Reindex),
            act_if("Cancel running tasks", "Ctrl-c", Action::Cancel, app.has_cancellable_work()),
            MenuEntry::Separator,
            act("Quit", ":q", Action::Quit),
        ],
        MenuBarItem::Go => {
            let (back, fwd) = app.jumps.depth();
            let has_alt = app.alternates.as_ref().is_some_and(|a| !a.cands.is_empty());
            vec![
                act_if("Back", "Ctrl-o", Action::JumpBack, back > 0),
                act_if("Forward", "Tab", Action::JumpForward, fwd > 0),
                MenuEntry::Separator,
                act_if("Definition", "gd", Action::Definition, raw_code),
                act_if("Declaration", "gD", Action::Declaration, raw_code),
                act_if("Type definition", "gt", Action::TypeDefinition, raw_code),
                act_if("Implementations", "gI", Action::Implementation, raw_code),
                act_if("Other definitions…", "gL", Action::Alternates, has_alt),
                act_if("Include / import", "gf", Action::OpenReference, has_file),
                act_if("Header / source", "ga", Action::ToggleHeader, has_file),
                MenuEntry::Separator,
                item_if("Line…", ":N", MenuCommand::GotoLinePrompt, has_file),
                submenu("Bookmarks", bookmarks_submenu(app), true),
            ]
        }
        MenuBarItem::Search => {
            let has_search = app.search.is_some();
            let search_shown = app.search.as_ref().is_some_and(|s| s.show);
            let has_hits = !app.drawer.refs.view.is_empty()
                || !app.drawer.grep.view.is_empty()
                || (app.drawer.active() == Tab::CallGraph && app.drawer.call_graph.pinned);
            vec![
                act("Find file…", "Space f", Action::FindFile),
                act("Find symbol…", "Space s", Action::FindSymbol),
                act_if("Symbols in file…", "Space o", Action::FindOutline, has_file),
                act("Grep workspace…", "Space /", Action::GrepPrompt),
                act_if("Find in file…", "/", Action::SearchPrompt(true), has_file),
                MenuEntry::Separator,
                act_if("Next match", "n", Action::SearchNext, has_search),
                act_if("Previous match", "N", Action::SearchPrev, has_search),
                item_if("Clear highlights", ":noh", MenuCommand::ClearSearchHighlight, search_shown),
                MenuEntry::Separator,
                act_if("Find references", "gr", Action::References, raw_code),
                act_if("Next result", "]q", Action::NextHit, has_hits),
                act_if("Previous result", "[q", Action::PrevHit, has_hits),
            ]
        }
        MenuBarItem::View => vec![
            act_toggle(
                "File tree",
                "Space e",
                Action::ToggleFiles,
                app.layout.sidebar && app.layout.side_tab == SideTab::Files,
                true,
            ),
            act_toggle(
                "Outline",
                "Space t",
                Action::ToggleOutline,
                app.layout.sidebar && app.layout.side_tab == SideTab::Outline,
                true,
            ),
            toggle("Results drawer", "", MenuCommand::ToggleDrawer, app.layout.drawer, true),
            act_toggle("Definition preview", "Space p", Action::TogglePreview, app.layout.preview, true),
            toggle("AI panel", "Space i", MenuCommand::ToggleAiPanel, app.layout.ai, true),
            MenuEntry::Separator,
            act_toggle("Markdown preview", "Space M", Action::ToggleMarkdownPreview, md_preview, is_md),
            act_toggle("Git blame", "gb", Action::ToggleBlame, app.blame.enabled, raw_code),
            toggle("Sticky headers", "", MenuCommand::ToggleSticky, app.cfg.ui.sticky_headers, true),
            toggle(
                "Relative line numbers",
                "",
                MenuCommand::ToggleRelativeNumbers,
                app.cfg.ui.relative_line_numbers,
                true,
            ),
            MenuEntry::Separator,
            act_toggle("Zoom pane", "Ctrl-w z", Action::Zoom, app.layout.zoom, true),
            act("Theme…", "Space T", Action::ThemePicker),
            toggle("Menu bar", "", MenuCommand::ToggleMenuBar, app.cfg.ui.menu_bar, true),
            toggle("Scrollbars", "", MenuCommand::ToggleScrollbars, app.cfg.ui.scrollbars, true),
        ],
        MenuBarItem::Tools => {
            let has_graph = app.drawer.call_graph.graph.is_some() || app.drawer.uml.graph.is_some();
            vec![
                act_if("Call graph", "gc", Action::CallGraph, raw_code),
                act_if("UML for symbol", "gu", Action::UmlSymbol, raw_code),
                act_if("UML for file", "Space g", Action::UmlFile, has_file),
                act_if("Graph canvas", "Space G", Action::GraphCanvas, raw_code || has_graph),
                act_if("Show commit for line", "gB", Action::ShowCommit, raw_code),
                MenuEntry::Separator,
                act("Entry points…", "Space r", Action::EntryPoints),
                item("Startup flow", ":entry-flow", MenuCommand::EntryFlow),
                act_if("Path from entry point", "gp", Action::EntryPath, raw_code),
                MenuEntry::Separator,
                act_if("Explain with AI", "ge", Action::AiExplain, raw_code),
                act_if("Explain file with AI", "Space A", Action::AiExplainFile, has_file),
                act("Ask AI…", "Space q", Action::AiAsk),
                act("AI model…", "Space m", Action::AiModelPicker),
                MenuEntry::Separator,
                submenu("Language servers", lsp_submenu(app), true),
            ]
        }
        MenuBarItem::Help => vec![act("Key bindings", "F1", Action::Help), act("Command line…", ":", Action::Command)],
    }
}

/// Dynamic 1-level Bookmarks submenu shared by `Go → Bookmarks ▸`.
pub fn bookmarks_submenu(app: &App) -> Vec<MenuEntry> {
    let has_file = app.code.buf.is_some();
    let has_here = app
        .code
        .buf
        .as_ref()
        .is_some_and(|b| app.marks.values().any(|m| m.path == b.path && m.line == app.code.cur.line));
    let mut entries = vec![item_if("Add bookmark", "m", MenuCommand::AddBookmark, has_file)];
    if !app.marks.is_empty() {
        entries.push(MenuEntry::Separator);
        for (&c, loc) in &app.marks {
            let rel = text::sanitize_inline(&app.rel(&loc.path));
            let label = format!("'{c}  {}:{}", clip(&rel, 28), loc.line + 1);
            entries.push(MenuEntry::Item {
                label: Cow::Owned(label),
                shortcut: Cow::Borrowed(""),
                command: MenuCommand::Action(Action::GotoMark(c)),
                enabled: true,
                checked: None,
            });
        }
    }
    entries.push(MenuEntry::Separator);
    entries.push(item_if("Remove bookmark here", "", MenuCommand::RemoveBookmarkHere, has_here));
    entries.push(item_if("Clear all", "", MenuCommand::ClearBookmarks, !app.marks.is_empty()));
    entries
}

/// Dynamic 1-level Language servers menu shared by `Tools → Language servers ▸` and
/// clicking the status bar LSP badge.
pub fn lsp_submenu(app: &App) -> Vec<MenuEntry> {
    let disabled = app.lsp.is_disabled();
    let trusted = app.lsp.is_trusted();
    let has_server_for_file = app.code.buf.as_ref().and_then(|b| LspServerId::for_language(b.lang)).is_some();
    vec![
        act("Status", ":lsp", Action::LspStatus),
        toggle(
            "Trust workspace",
            if trusted { ":untrust" } else { ":trust" },
            MenuCommand::LspToggleTrust,
            trusted,
            !disabled,
        ),
        MenuEntry::Separator,
        item_if("Start for this file", "", MenuCommand::LspStart, trusted && has_server_for_file),
        item_if("Restart", "", MenuCommand::LspRestart, trusted),
        item_if("Stop", "", MenuCommand::LspStop, trusted),
    ]
}

impl App {
    /// Opens a top-level menu bar dropdown anchored below its label (or at `(0, 0)` when the
    /// menu bar is hidden and opened via `F10`).
    pub(super) fn open_bar_menu(&mut self, which: MenuBarItem, prior_canvas: Option<GraphCanvasState>) {
        self.drag = None;
        self.clear_context_menu_hits();
        self.ai.input_focused = false;
        let anchor_x = if self.cfg.ui.menu_bar { which.x_offset() } else { 0 };
        let anchor_y = if self.cfg.ui.menu_bar { 1 } else { 0 };
        let entries = build_bar_menu(self, which);
        let menu = ContextMenuState::new(which.title(), Some(which), anchor_x, anchor_y, entries, prior_canvas);
        self.overlay = Some(Overlay::ContextMenu(menu));
        self.dirty = true;
    }

    /// Opens the standalone Language servers popup menu anchored at `(x, y)` (e.g. clicking
    /// the LSP badge in the status bar).
    pub(super) fn open_lsp_badge_menu(&mut self, anchor_x: u16, anchor_y: u16) {
        self.drag = None;
        self.clear_context_menu_hits();
        self.ai.input_focused = false;
        let entries = lsp_submenu(self);
        let menu = ContextMenuState::new("Language servers", None, anchor_x, anchor_y, entries, None);
        self.overlay = Some(Overlay::ContextMenu(menu));
        self.dirty = true;
    }

    /// Toggles or explicitly sets top menu bar visibility for this session (`:menubar [on|off]`).
    pub(super) fn set_menu_bar_mode(&mut self, arg: &str) {
        let on = match arg.to_ascii_lowercase().as_str() {
            "" | "toggle" => !self.cfg.ui.menu_bar,
            "on" | "1" | "true" => true,
            "off" | "0" | "false" => false,
            other => return self.toast(Level::Warn, format!("usage: :menubar [on|off] (got '{other}')")),
        };
        self.cfg.ui.menu_bar = on;
        let msg = if on {
            "menu bar on (save in :settings or [ui] menu_bar in config.toml to keep it)"
        } else {
            "menu bar hidden — F10 or right-click → Show menu bar to restore"
        };
        self.toast(Level::Info, msg.into());
        self.dirty = true;
    }

    /// Toggles or explicitly sets vertical scrollbars for this session (`:scrollbars [on|off]`).
    pub(super) fn set_scrollbars_mode(&mut self, arg: &str) {
        let on = match arg.to_ascii_lowercase().as_str() {
            "" | "toggle" => !self.cfg.ui.scrollbars,
            "on" | "1" | "true" => true,
            "off" | "0" | "false" => false,
            other => return self.toast(Level::Warn, format!("usage: :scrollbars [on|off] (got '{other}')")),
        };
        self.cfg.ui.scrollbars = on;
        let msg = if on {
            "scrollbars on (save in :settings or [ui] scrollbars in config.toml to keep it)"
        } else {
            "scrollbars off (:scrollbars on or View → Scrollbars to restore)"
        };
        self.toast(Level::Info, msg.into());
        self.dirty = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::render::MIN_WIDTH;

    #[test]
    fn menu_bar_fits_within_min_width() {
        let total: usize = MenuBarItem::ALL.iter().map(|m| m.label().len()).sum();
        assert!(total <= usize::from(MIN_WIDTH), "menu bar width {total} exceeds MIN_WIDTH {MIN_WIDTH}");
    }

    #[test]
    fn menu_bar_cycles_in_both_directions() {
        let mut cur = MenuBarItem::File;
        for expected in [
            MenuBarItem::Go,
            MenuBarItem::Search,
            MenuBarItem::View,
            MenuBarItem::Tools,
            MenuBarItem::Help,
            MenuBarItem::File,
        ] {
            cur = cur.next();
            assert_eq!(cur, expected);
        }
        assert_eq!(MenuBarItem::File.prev(), MenuBarItem::Help);
        assert_eq!(MenuBarItem::Help.prev(), MenuBarItem::Tools);
    }
}
