//! End-to-end headless verification for mouse-driven menus, 1-level submenus,
//! pane-border drag resizing, clickable chrome (jumps, LSP badge, Help), and
//! `ConfirmExport` mouse buttons.

mod common;

use std::sync::mpsc;

use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEventKind};
use ratatui::layout::Rect;
use srcscope::config::Config;
use srcscope::graph::model::{CallDir, GraphKind, UmlDetail};
use srcscope::tui::app::context_menu::MenuEntry;
use srcscope::tui::app::settings::SettingField;
use srcscope::tui::app::{App, AppEvent, AppOptions, Edge, Focus, HitTarget, MenuBarItem, Overlay, SideTab, Tab};
use srcscope::tui::render::compute_layout;
use srcscope::workspace::resolve_target;

const W: u16 = 160;
const H: u16 = 40;

fn open_bar(f: &mut common::Fixture, item: MenuBarItem) {
    f.render(W, H);
    let (r, _) = f.region(|t| *t == HitTarget::MenuBar(item));
    f.click(r.x + 1, r.y);
}

fn click_menu_label(f: &mut common::Fixture, depth: usize, want: &str) {
    f.render(W, H);
    let idx = match &f.app.overlay {
        Some(Overlay::ContextMenu(m)) => {
            let entries = if depth == 0 { &m.entries } else { &m.sub.as_ref().expect("submenu open").entries };
            entries
                .iter()
                .position(|e| match e {
                    MenuEntry::Item { label, .. } | MenuEntry::Submenu { label, .. } => label == want,
                    MenuEntry::Separator => false,
                })
                .unwrap_or_else(|| panic!("menu entry {want:?} not found at depth {depth}"))
        }
        _ => panic!("expected Overlay::ContextMenu"),
    };
    let (list_rect, target) = f.region(|t| matches!(t, HitTarget::ContextMenuList { depth: d, .. } if *d == depth));
    let HitTarget::ContextMenuList { first, .. } = target else { unreachable!() };
    assert!(idx >= first, "row {idx} scrolled above first {first}");
    f.click(list_rect.x + 2, list_rect.y + (idx - first) as u16);
}

#[test]
fn top_menu_bar_click_switch_toggle_and_f10_navigation() {
    let mut f = common::fixture("src/main.c");
    f.wait_parsed();
    let screen = f.render(W, H);
    assert!(screen.lines().next().unwrap().contains("File"));
    assert!(screen.lines().next().unwrap().contains("Help"));

    // Click each of the 6 top-level menus directly in sequence (switching while open).
    for item in MenuBarItem::ALL {
        let (r, _) = f.region(|t| *t == HitTarget::MenuBar(item));
        f.click(r.x + 1, r.y);
        assert!(
            matches!(&f.app.overlay, Some(Overlay::ContextMenu(m)) if m.bar == Some(item) && !m.entries.is_empty()),
            "menu {item:?} should open"
        );
        f.render(W, H);
    }

    // Clicking the currently open menu label toggles it closed.
    let (r, _) = f.region(|t| *t == HitTarget::MenuBar(MenuBarItem::Help));
    f.click(r.x + 1, r.y);
    assert!(f.app.overlay.is_none());

    // F10 opens File, Right/Left cycles across menus, F10 again closes it.
    f.key(KeyCode::F(10));
    assert!(matches!(&f.app.overlay, Some(Overlay::ContextMenu(m)) if m.bar == Some(MenuBarItem::File)));
    f.key(KeyCode::Right);
    assert!(matches!(&f.app.overlay, Some(Overlay::ContextMenu(m)) if m.bar == Some(MenuBarItem::Go)));
    f.key(KeyCode::Left);
    assert!(matches!(&f.app.overlay, Some(Overlay::ContextMenu(m)) if m.bar == Some(MenuBarItem::File)));
    f.key(KeyCode::F(10));
    assert!(f.app.overlay.is_none());

    // All 6 labels fit cleanly at 40x12 (MIN_WIDTH x MIN_HEIGHT).
    let small = f.render(40, 12);
    let top = small.lines().next().unwrap();
    for name in ["File", "Go", "Search", "View", "Tools", "Help"] {
        assert!(top.contains(name), "missing {name} in 40-col menu bar: {top:?}");
    }
}

#[test]
fn menu_bar_operations_and_bookmarks_submenu() {
    let mut f = common::fixture("src/main.c");
    f.wait_parsed();
    f.render(W, H);

    // File -> Reload
    let (file_r, _) = f.region(|t| *t == HitTarget::MenuBar(MenuBarItem::File));
    f.click(file_r.x + 1, file_r.y);
    click_menu_label(&mut f, 0, "Reload");
    assert!(f.app.toast.as_ref().is_some_and(|t| t.text.contains("unchanged")));

    // Go -> Line… -> type 5 + Enter
    f.render(W, H);
    let (go_r, _) = f.region(|t| *t == HitTarget::MenuBar(MenuBarItem::Go));
    f.click(go_r.x + 1, go_r.y);
    click_menu_label(&mut f, 0, "Line…");
    assert!(f.app.prompt.is_some());
    f.keys("5");
    f.key(KeyCode::Enter);
    assert_eq!(f.app.code.cur.line, 4);

    // Go -> Bookmarks ▸ -> Add bookmark, move away, jump back via 'a, remove & clear.
    f.render(W, H);
    f.click(go_r.x + 1, go_r.y);
    click_menu_label(&mut f, 0, "Bookmarks");
    click_menu_label(&mut f, 1, "Add bookmark");
    assert!(f.app.marks.contains_key(&'a'));

    f.keys("gg");
    assert_eq!(f.app.code.cur.line, 0);
    f.render(W, H);
    f.click(go_r.x + 1, go_r.y);
    click_menu_label(&mut f, 0, "Bookmarks");
    // Click the live `'a  src/main.c:5` entry.
    click_menu_label(&mut f, 1, "'a  src/main.c:5");
    assert_eq!(f.app.code.cur.line, 4);

    // Remove bookmark here
    f.render(W, H);
    f.click(go_r.x + 1, go_r.y);
    click_menu_label(&mut f, 0, "Bookmarks");
    click_menu_label(&mut f, 1, "Remove bookmark here");
    assert!(f.app.marks.is_empty());

    // Search -> Find in file… -> Next match -> Clear highlights
    f.render(W, H);
    let (search_r, _) = f.region(|t| *t == HitTarget::MenuBar(MenuBarItem::Search));
    f.click(search_r.x + 1, search_r.y);
    click_menu_label(&mut f, 0, "Find in file…");
    f.keys("total");
    f.key(KeyCode::Enter);
    let first_line = f.app.code.cur.line;
    f.render(W, H);
    f.click(search_r.x + 1, search_r.y);
    click_menu_label(&mut f, 0, "Next match");
    assert_ne!(f.app.code.cur.line, first_line);
    f.render(W, H);
    f.click(search_r.x + 1, search_r.y);
    click_menu_label(&mut f, 0, "Clear highlights");
    assert!(f.app.search.as_ref().is_some_and(|s| !s.show));

    // View -> Sticky headers & Relative line numbers
    let sticky0 = f.app.cfg.ui.sticky_headers;
    let rnu0 = f.app.cfg.ui.relative_line_numbers;
    f.render(W, H);
    let (view_r, _) = f.region(|t| *t == HitTarget::MenuBar(MenuBarItem::View));
    f.click(view_r.x + 1, view_r.y);
    click_menu_label(&mut f, 0, "Sticky headers");
    assert_eq!(f.app.cfg.ui.sticky_headers, !sticky0);
    f.render(W, H);
    f.click(view_r.x + 1, view_r.y);
    click_menu_label(&mut f, 0, "Relative line numbers");
    assert_eq!(f.app.cfg.ui.relative_line_numbers, !rnu0);

    // Tools -> UML for file & Language servers ▸ -> Trust workspace
    f.render(W, H);
    let (tools_r, _) = f.region(|t| *t == HitTarget::MenuBar(MenuBarItem::Tools));
    f.click(tools_r.x + 1, tools_r.y);
    click_menu_label(&mut f, 0, "UML for file");
    assert!(f.pump(|a| !a.drawer.uml.busy, 10));
    assert_eq!(f.app.drawer.active(), Tab::Uml);

    f.render(W, H);
    f.click(tools_r.x + 1, tools_r.y);
    click_menu_label(&mut f, 0, "Language servers");
    click_menu_label(&mut f, 1, "Trust workspace");
    assert!(f.app.lsp.is_trusted());

    // Bookmark labels sanitize control/BiDi characters.
    let weird = f.root.join("bad\u{202e}name.c");
    f.app.marks.insert('z', srcscope::nav::jump_stack::Location { path: weird, line: 0, col: 0, top: 0 });
    let sub = srcscope::tui::app::menu_bar::bookmarks_submenu(&f.app);
    assert!(sub.iter().any(|e| matches!(e, MenuEntry::Item { label, .. } if label.contains("<U+202E>"))));

    // File -> Quit
    f.render(W, H);
    f.click(file_r.x + 1, file_r.y);
    click_menu_label(&mut f, 0, "Quit");
    assert!(f.app.quit);
}

#[test]
fn menu_bar_visibility_hiding_recovery_and_settings() {
    let mut f = common::fixture("src/main.c");
    f.wait_parsed();

    // Menu bar stays visible down to 12 rows and when mouse is off.
    assert!(compute_layout(Rect::new(0, 0, 40, 12), &f.app).menubar.is_some());
    f.keys(":mouse off");
    f.key(KeyCode::Enter);
    assert!(!f.app.mouse);
    assert!(compute_layout(Rect::new(0, 0, 120, 30), &f.app).menubar.is_some());
    f.keys(":mouse on");
    f.key(KeyCode::Enter);

    // Hide via View -> Menu bar: row 0 disappears, and right-click context menu offers "Show menu bar".
    f.render(W, H);
    let (view_r, _) = f.region(|t| *t == HitTarget::MenuBar(MenuBarItem::View));
    f.click(view_r.x + 1, view_r.y);
    click_menu_label(&mut f, 0, "Menu bar");
    assert!(!f.app.cfg.ui.menu_bar);
    assert!(compute_layout(Rect::new(0, 0, W, H), &f.app).menubar.is_none());

    // F10 still opens menus while hidden.
    f.key(KeyCode::F(10));
    assert!(matches!(&f.app.overlay, Some(Overlay::ContextMenu(m)) if m.bar == Some(MenuBarItem::File)));
    f.key(KeyCode::Esc);

    // Right-click in code offers "Show menu bar" and clicking it restores the top bar.
    f.render(W, H);
    let (cx, cy) = f.code_cell(2, 4);
    f.right_click(cx, cy);
    click_menu_label(&mut f, 0, "Show menu bar");
    assert!(f.app.cfg.ui.menu_bar);
    assert!(compute_layout(Rect::new(0, 0, W, H), &f.app).menubar.is_some());

    // Settings modal persists `[ui] menu_bar = false`.
    let cfg_dir = tempfile::tempdir().unwrap();
    let cfg_path = cfg_dir.path().join("config.toml");
    let target = resolve_target(Some(f.root.join("src/main.c").to_str().unwrap()), &f.root).unwrap();
    let (tx, _rx) = mpsc::channel::<AppEvent>();
    let mut app = App::new(
        AppOptions {
            target,
            cfg: Config::default(),
            config_path: Some(cfg_path.clone()),
            config_error: None,
            editor: Some("true".into()),
            theme: Some("ansi".into()),
            ai_model: None,
            reindex: false,
            width: 140,
            data_dir: Some(cfg_dir.path().join("data")),
            no_lsp: true,
            trust_lsp: false,
        },
        tx,
    );
    app.handle_key(crossterm::event::KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE));
    for c in "settings".chars() {
        app.handle_key(crossterm::event::KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
    }
    app.handle_key(crossterm::event::KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let idx = SettingField::ALL.iter().position(|&sf| sf == SettingField::MenuBar).unwrap();
    for _ in 0..idx {
        app.handle_key(crossterm::event::KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    }
    app.handle_key(crossterm::event::KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    app.handle_key(crossterm::event::KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
    assert!(!app.cfg.ui.menu_bar);
    assert!(std::fs::read_to_string(&cfg_path).unwrap().contains("menu_bar = false"));
    app.shutdown();
}

#[test]
fn context_menus_are_trimmed_and_contextual() {
    let mut f = common::fixture("src/main.c");
    f.wait_parsed();
    f.app.layout.ai = true;
    f.app.layout.sidebar = true;
    f.render(W, H);

    // Code context menu: no "Settings", has "Go to" submenu.
    let (cx, cy) = f.code_cell(4, 14);
    f.right_click(cx, cy);
    let has_settings = match &f.app.overlay {
        Some(Overlay::ContextMenu(m)) => m
            .entries
            .iter()
            .any(|e| matches!(e, MenuEntry::Item { label, .. } if label.to_ascii_lowercase().contains("settings"))),
        _ => panic!("expected Code context menu"),
    };
    assert!(!has_settings, "Settings should not appear in Code context menu");
    f.key(KeyCode::Esc);

    // Open util.c and use Code -> Go to ▸ -> Header / source to switch to util.h.
    f.app.open_path(&f.root.join("src/util.c"), None, false);
    f.wait_parsed();
    f.render(W, H);
    let (cx, cy) = f.code_cell(2, 6);
    f.right_click(cx, cy);
    click_menu_label(&mut f, 0, "Go to");
    click_menu_label(&mut f, 1, "Header / source");
    assert_eq!(f.current_file(), "src/util.h");

    // Selection -> Search selection searches literal selected text.
    f.app.open_path(&f.root.join("src/main.c"), None, false);
    f.wait_parsed();
    f.render(W, H);
    // Line 5 (index 4): "    total += helper(2);"
    let (x1, y1) = f.code_cell(4, 13); // 'h' of helper
    let (x2, _) = f.code_cell(4, 21); // ')' of helper(2)
    f.mouse(MouseEventKind::Down(MouseButton::Left), x1, y1, KeyModifiers::NONE);
    f.mouse(MouseEventKind::Drag(MouseButton::Left), x2, y1, KeyModifiers::NONE);
    f.mouse(MouseEventKind::Up(MouseButton::Left), x2, y1, KeyModifiers::NONE);
    f.right_click(x1 + 2, y1);
    click_menu_label(&mut f, 0, "Search selection");
    assert!(f.app.search.as_ref().is_some_and(|s| s.show && s.pattern == r"helper\(2\)"));

    // AI Panel: idle has no "Cancel request"; busy includes "Cancel request".
    f.render(W, H);
    let (ai_r, _) = f.region(|t| matches!(t, HitTarget::AiBody { .. } | HitTarget::AiFrame));
    f.right_click(ai_r.x + 2, ai_r.y + 2);
    let has_cancel_idle = match &f.app.overlay {
        Some(Overlay::ContextMenu(m)) => {
            m.entries.iter().any(|e| matches!(e, MenuEntry::Item { label, .. } if label == "Cancel request"))
        }
        _ => panic!("expected AI Panel menu"),
    };
    assert!(!has_cancel_idle, "Cancel request must be hidden when AI is idle");
    f.key(KeyCode::Esc);

    f.app.ai.busy = true;
    f.right_click(ai_r.x + 2, ai_r.y + 2);
    click_menu_label(&mut f, 0, "Cancel request");
    assert!(!f.app.ai.busy);

    // Sidebar Files -> Collapse all; Outline has Jump to symbol & Switch to Files (no Collapse all).
    let (side_r, _) = f.region(|t| matches!(t, HitTarget::SidebarList { .. }));
    assert!(!f.app.tree.expanded.is_empty());
    f.right_click(side_r.x + 2, side_r.y);
    click_menu_label(&mut f, 0, "Collapse all");
    assert!(f.app.tree.expanded.is_empty());

    f.app.layout.side_tab = SideTab::Outline;
    f.render(W, H);
    let (side_r, _) = f.region(|t| matches!(t, HitTarget::SidebarList { .. } | HitTarget::SidebarFrame));
    f.right_click(side_r.x + 2, side_r.y + 1);
    let outline_ok = match &f.app.overlay {
        Some(Overlay::ContextMenu(m)) => {
            m.title == "Outline"
                && !m.entries.iter().any(|e| matches!(e, MenuEntry::Item { label, .. } if label == "Collapse all"))
        }
        _ => false,
    };
    assert!(outline_ok);
    f.key(KeyCode::Esc);
}

#[test]
fn graph_context_menu_submenus_depth_reset_and_full_screen() {
    let mut f = common::fixture("src/main.c");
    f.wait_parsed();
    f.keys("5G");
    f.app.code.cur.col = 14; // `helper`
    f.keys("gc");
    assert!(f.pump(|a| !a.drawer.call_graph.busy, 10));
    assert!(f.app.drawer.call_graph.graph.is_some());

    // Open full-screen 2D canvas (`Space G`) and verify it covers row 0.
    f.keys(" G");
    assert!(matches!(f.app.overlay, Some(Overlay::GraphCanvas(_))));
    f.render(W, H);
    let (frame_r, _) = f.region(|t| *t == HitTarget::GraphCanvasFrame);
    assert_eq!(frame_r.y, 0, "full-screen canvas covers the menu bar");

    // Pan away, then right-click -> Reset view keeps full-screen canvas active and resets pan.
    f.app.drawer.call_graph.canvas_auto_center = false;
    f.app.drawer.call_graph.canvas_pan = (4, 2);
    let (canvas_r, _) = f.region(|t| matches!(t, HitTarget::GraphCanvas { full_screen: true, .. }));
    f.right_click(canvas_r.x + 2, canvas_r.y + 1);
    click_menu_label(&mut f, 0, "Reset view");
    assert!(matches!(f.app.overlay, Some(Overlay::GraphCanvas(_))));
    assert_eq!(f.app.drawer.call_graph.canvas_pan, (0, 0));

    // Right-click -> Direction ▸ -> Callers sets CallDir::Callers directly and keeps canvas open.
    f.render(W, H);
    f.right_click(canvas_r.x + 2, canvas_r.y + 1);
    click_menu_label(&mut f, 0, "Direction");
    click_menu_label(&mut f, 1, "Callers");
    assert!(f.pump(|a| !a.drawer.call_graph.busy, 10));
    assert!(matches!(f.app.overlay, Some(Overlay::GraphCanvas(_))));
    assert!(matches!(
        f.app.drawer.call_graph.graph.as_ref().map(|g| g.kind),
        Some(GraphKind::CallGraph { dir: CallDir::Callers })
    ));

    // Right-click -> More depth increases depth and keeps canvas open.
    let d0 = f.app.drawer.call_graph.graph.as_ref().unwrap().depth;
    f.render(W, H);
    f.right_click(canvas_r.x + 2, canvas_r.y + 1);
    click_menu_label(&mut f, 0, "More depth");
    assert!(f.pump(|a| !a.drawer.call_graph.busy, 10));
    assert!(matches!(f.app.overlay, Some(Overlay::GraphCanvas(_))));
    assert_eq!(f.app.drawer.call_graph.graph.as_ref().unwrap().depth, d0 + 1);

    // Right-click -> Copy as ▸ -> Unicode copies Unicode diagram and keeps canvas open.
    f.render(W, H);
    f.right_click(canvas_r.x + 2, canvas_r.y + 1);
    click_menu_label(&mut f, 0, "Copy as");
    click_menu_label(&mut f, 1, "Unicode");
    assert!(matches!(f.app.overlay, Some(Overlay::GraphCanvas(_))));
    assert!(f.app.clipboard_request.take().is_some_and(|s| s.contains("helper")));

    // Close full-screen canvas, open a file with types, and verify UML Detail ▸ submenu selects directly.
    f.key(KeyCode::Esc);
    assert!(f.app.overlay.is_none());
    common::write(
        &f.root,
        "src/types.rs",
        concat!(
            "pub trait Runner {\n    fn run(&self);\n}\n",
            "pub struct Engine {\n    pub speed: u32,\n}\n",
            "impl Runner for Engine {\n    fn run(&self) {}\n}\n",
        ),
    );
    f.key(KeyCode::Char(':'));
    f.keys("reindex");
    f.key(KeyCode::Enter);
    assert!(f.pump(|a| !a.index_restarting() && common::index_done(a), 30));
    let types_path = f.root.join("src/types.rs");
    f.app.open_path(&types_path, None, false);
    f.wait_parsed();
    f.keys(" g"); // File UML
    assert!(f.pump(|a| !a.drawer.uml.busy && a.drawer.uml.graph.is_some(), 10));
    f.render(W, H);
    let (dr_r, _) = f.region(|t| *t == HitTarget::DrawerFrame);
    f.right_click(dr_r.x + 2, dr_r.y + 2);
    click_menu_label(&mut f, 0, "Detail");
    click_menu_label(&mut f, 1, "All");
    assert!(f.pump(|a| !a.drawer.uml.busy, 10));
    assert!(matches!(
        f.app.drawer.uml.graph.as_ref().map(|g| g.kind),
        Some(GraphKind::Uml { detail: UmlDetail::All, .. })
    ));
}

#[test]
fn pane_border_drag_resizes_and_passes_through_wheel_and_right_click() {
    let mut f = common::fixture("lib/long.rs");
    f.wait_parsed();
    f.app.layout.sidebar = true;
    f.app.layout.drawer = true;
    f.app.layout.ai = true;
    f.render(W, H);

    // 1. Drag sidebar divider to 42 (clamped to 16..=80).
    let (s_div, _) = f.region(|t| *t == HitTarget::Divider(Edge::Sidebar));
    f.mouse(MouseEventKind::Down(MouseButton::Left), s_div.x, s_div.y + 1, KeyModifiers::NONE);
    f.mouse(MouseEventKind::Drag(MouseButton::Left), 42, s_div.y + 1, KeyModifiers::NONE);
    f.mouse(MouseEventKind::Up(MouseButton::Left), 42, s_div.y + 1, KeyModifiers::NONE);
    assert_eq!(f.app.layout.sidebar_width, 42);

    // 2. Drag drawer divider up to resize height.
    f.render(W, H);
    let (d_div, _) = f.region(|t| *t == HitTarget::Divider(Edge::Drawer));
    f.mouse(MouseEventKind::Down(MouseButton::Left), d_div.x + d_div.width - 2, d_div.y, KeyModifiers::NONE);
    f.mouse(MouseEventKind::Drag(MouseButton::Left), d_div.x + d_div.width - 2, H - 1 - 18, KeyModifiers::NONE);
    f.mouse(MouseEventKind::Up(MouseButton::Left), d_div.x + d_div.width - 2, H - 1 - 18, KeyModifiers::NONE);
    assert_eq!(f.app.layout.drawer_height, 18);

    // Clicking a drawer tab label still switches tabs despite the drawer divider on the same row.
    f.render(W, H);
    let (grep_tab, _) = f.region(|t| *t == HitTarget::DrawerTab(Tab::Grep));
    f.click(grep_tab.x + 1, grep_tab.y);
    assert_eq!(f.app.drawer.active(), Tab::Grep);

    // 3. Drag side-docked AI divider to width 52.
    f.render(W, H);
    let (a_div, _) = f.region(|t| *t == HitTarget::Divider(Edge::Ai));
    f.mouse(MouseEventKind::Down(MouseButton::Left), a_div.x, a_div.y + 1, KeyModifiers::NONE);
    f.mouse(MouseEventKind::Drag(MouseButton::Left), W - 52, a_div.y + 1, KeyModifiers::NONE);
    f.mouse(MouseEventKind::Up(MouseButton::Left), W - 52, a_div.y + 1, KeyModifiers::NONE);
    assert_eq!(f.app.layout.ai_width, 52);

    // Bottom-docked AI (< 86 cols) must NOT emit an AI divider.
    f.app.layout.sidebar = false;
    f.app.layout.drawer = false;
    f.render(80, 30);
    assert!(!f.app.hits.iter().any(|r| r.target == HitTarget::Divider(Edge::Ai)));

    // 4. Wheel & right-click on a divider pass through to the pane beneath.
    f.app.layout.sidebar = true;
    f.app.layout.ai = false;
    f.render(W, H);
    let (s_div, _) = f.region(|t| *t == HitTarget::Divider(Edge::Sidebar));
    let top_before = f.app.code.top;
    f.wheel(true, s_div.x, s_div.y + 2);
    assert!(f.app.code.top > top_before, "wheel on Code-side sidebar divider should scroll code");
    f.right_click(s_div.x, s_div.y + 2);
    assert!(matches!(f.app.overlay, Some(Overlay::ContextMenu(_))), "right-click on divider must open context menu");
}

#[test]
fn clickable_chrome_jumps_lsp_badge_help_and_confirm_export() {
    let mut f = common::fixture("src/main.c");
    f.wait_parsed();
    f.keys("5G");
    f.app.code.cur.col = 14; // `helper`
    f.keys("gd");
    assert_eq!(f.current_file(), "src/util.c");
    f.render(W, H);

    // Click `[←1` jump back badge -> returns to src/main.c.
    let (back_r, _) = f.region(|t| *t == HitTarget::JumpBack);
    f.click(back_r.x + 1, back_r.y);
    assert_eq!(f.current_file(), "src/main.c");
    f.render(W, H);

    // Click `→1]` jump forward badge -> goes back to src/util.c.
    let (fwd_r, _) = f.region(|t| *t == HitTarget::JumpForward);
    f.click(fwd_r.x + 1, fwd_r.y);
    assert_eq!(f.current_file(), "src/util.c");

    // Click LSP badge in status bar -> opens Language servers popup menu; click Status -> opens LspStatus overlay.
    f.render(W, H);
    let (lsp_r, _) = f.region(|t| *t == HitTarget::StatusLsp);
    f.click(lsp_r.x + 1, lsp_r.y);
    assert!(matches!(&f.app.overlay, Some(Overlay::ContextMenu(m)) if m.title == "Language servers"));
    click_menu_label(&mut f, 0, "Status");
    assert!(matches!(f.app.overlay, Some(Overlay::LspStatus { .. })));
    f.key(KeyCode::Esc);

    // Click `F1 help` in status bar -> opens Help overlay.
    f.render(W, H);
    let (help_r, _) = f.region(|t| *t == HitTarget::StatusHelp);
    f.click(help_r.x + 1, help_r.y);
    assert!(matches!(f.app.overlay, Some(Overlay::Help { .. })));
    f.key(KeyCode::Esc);

    // ConfirmExport: `[Cancel]` cancels (restoring Space G canvas), `[Write]` writes file (and restores canvas).
    f.keys("gc");
    assert!(f.pump(|a| !a.drawer.call_graph.busy, 10));
    f.keys(" G");
    assert!(matches!(f.app.overlay, Some(Overlay::GraphCanvas(_))));
    let dest = f.root.join("out_diagram.mmd");
    f.keys("x");
    f.keys(&dest.to_string_lossy());
    f.key(KeyCode::Enter);
    assert!(matches!(f.app.overlay, Some(Overlay::ConfirmExport(_))));
    f.render(W, H);
    let (cancel_r, _) = f.region(|t| *t == HitTarget::ConfirmExportCancel);
    f.click(cancel_r.x + 1, cancel_r.y);
    assert!(!dest.exists());
    assert!(matches!(f.app.overlay, Some(Overlay::GraphCanvas(_))));

    f.keys("x");
    f.keys(&dest.to_string_lossy());
    f.key(KeyCode::Enter);
    assert!(matches!(f.app.overlay, Some(Overlay::ConfirmExport(_))));
    f.render(W, H);
    let (write_r, _) = f.region(|t| *t == HitTarget::ConfirmExportWrite);
    f.click(write_r.x + 1, write_r.y);
    assert!(dest.exists(), "clicking [y] Write must write the export file");
    assert!(matches!(f.app.overlay, Some(Overlay::GraphCanvas(_))));
    assert!(f.app.focus == Focus::Code || f.app.focus == Focus::Drawer);
}

#[test]
fn review_regressions_ai_toggle_zoom_focus_and_canvas_frame_menu() {
    let mut f = common::fixture("src/main.c");
    f.wait_parsed();

    // 1. View -> AI panel toggles AI panel closed even when Code (not AI) has focus.
    open_bar(&mut f, MenuBarItem::View);
    click_menu_label(&mut f, 0, "AI panel");
    assert!(f.app.layout.ai);
    f.app.focus = Focus::Code;
    open_bar(&mut f, MenuBarItem::View);
    click_menu_label(&mut f, 0, "AI panel");
    assert!(!f.app.layout.ai, "unchecking View -> AI panel must close AI even when Code is focused");

    // 2. Closing a zoomed Drawer via View -> Results drawer clears zoom and restores Code focus.
    open_bar(&mut f, MenuBarItem::View);
    click_menu_label(&mut f, 0, "Results drawer");
    assert!(f.app.layout.drawer && f.app.focus == Focus::Drawer);
    f.ctrl('w');
    f.keys("z");
    assert!(f.app.layout.zoom);
    open_bar(&mut f, MenuBarItem::View);
    click_menu_label(&mut f, 0, "Results drawer");
    assert!(!f.app.layout.drawer && !f.app.layout.zoom && f.app.focus == Focus::Code);

    // 3. Go -> Bookmarks ▸ 'a and Go -> Back focus Code even when Sidebar is focused.
    f.keys("5G");
    open_bar(&mut f, MenuBarItem::Go);
    click_menu_label(&mut f, 0, "Bookmarks");
    click_menu_label(&mut f, 1, "Add bookmark");
    f.keys("1G");
    f.app.focus = Focus::Sidebar;
    open_bar(&mut f, MenuBarItem::Go);
    click_menu_label(&mut f, 0, "Bookmarks");
    click_menu_label(&mut f, 1, "'a  src/main.c:5");
    assert_eq!(f.app.code.cur.line, 4);
    assert_eq!(f.app.focus, Focus::Code, "bookmark jump from menu must focus Code");

    // 4. Right-clicking `[←N` jump badge opens Code context menu.
    f.render(W, H);
    let (back_r, _) = f.region(|t| *t == HitTarget::JumpBack);
    f.right_click(back_r.x + 1, back_r.y);
    assert!(matches!(&f.app.overlay, Some(Overlay::ContextMenu(m)) if m.title == "Code"));
    f.key(KeyCode::Esc);

    // 5. Right-clicking full-screen `Space G` frame border opens the graph context menu.
    f.keys("5G");
    f.app.code.cur.col = 14;
    f.keys("gc");
    assert!(f.pump(|a| !a.drawer.call_graph.busy, 10));
    f.keys(" G");
    f.render(W, H);
    let (frame_r, _) = f.region(|t| *t == HitTarget::GraphCanvasFrame);
    f.right_click(frame_r.x + 2, frame_r.y);
    assert!(matches!(&f.app.overlay, Some(Overlay::ContextMenu(m)) if m.title == "Call Graph"));
    f.key(KeyCode::Esc);
    assert!(matches!(f.app.overlay, Some(Overlay::GraphCanvas(_))));
    f.key(KeyCode::Esc);

    // 6. Linewise (`V`) Search selection jumps to the next match when cursor col < first_non_blank.
    common::write(&f.root, "src/dup.c", "int f(void) {\n    int dup_val = 1;\n    int dup_val = 1;\n}\n");
    let dup_path = f.root.join("src/dup.c");
    f.app.open_path(&dup_path, None, false);
    f.wait_parsed();
    f.keys("2G0V");
    f.render(W, H);
    let (cx, cy) = f.code_cell(1, 5);
    f.right_click(cx, cy);
    click_menu_label(&mut f, 0, "Search selection");
    assert_eq!(f.app.code.cur.line, 2, "linewise Search selection should jump to the next occurrence");
}

#[test]
fn menu_keyboard_submenu_nav_wheel_scroll_bookmark_cap_and_special_menus() {
    let mut f = common::fixture("src/main.c");
    f.wait_parsed();
    f.render(W, H);

    // 1. F10 cycles all 6 top-level menus forward and wraps back to File, and backward with Left.
    f.key(KeyCode::F(10));
    let expected = [
        MenuBarItem::File,
        MenuBarItem::Go,
        MenuBarItem::Search,
        MenuBarItem::View,
        MenuBarItem::Tools,
        MenuBarItem::Help,
        MenuBarItem::File,
    ];
    for want in expected {
        assert!(matches!(&f.app.overlay, Some(Overlay::ContextMenu(m)) if m.bar == Some(want)));
        f.key(KeyCode::Right);
    }
    f.key(KeyCode::Left);
    assert!(matches!(&f.app.overlay, Some(Overlay::ContextMenu(m)) if m.bar == Some(MenuBarItem::File)));

    // 2. Keyboard 1-level submenu nav (Right opens, Down/Up/Home/End navigate, Left/Esc closes sub, wheel scrolls).
    f.key(KeyCode::Right); // Go menu
    let bm_idx = match &f.app.overlay {
        Some(Overlay::ContextMenu(m)) => m
            .entries
            .iter()
            .position(|e| matches!(e, MenuEntry::Submenu { label, .. } if label == "Bookmarks"))
            .unwrap(),
        _ => panic!("expected Go menu"),
    };
    if let Some(Overlay::ContextMenu(m)) = &mut f.app.overlay {
        m.sel = bm_idx;
    }
    f.key(KeyCode::Right); // open Bookmarks submenu
    assert!(matches!(&f.app.overlay, Some(Overlay::ContextMenu(m)) if m.sub.is_some()));
    f.render(W, H);
    let (sub_rect, _) = f.region(|t| matches!(t, HitTarget::ContextMenuList { depth: 1, .. }));
    let sub_sel0 = match &f.app.overlay {
        Some(Overlay::ContextMenu(m)) => m.sub.as_ref().unwrap().sel,
        _ => unreachable!(),
    };
    f.wheel(true, sub_rect.x + 1, sub_rect.y);
    f.key(KeyCode::End);
    f.key(KeyCode::Home);
    assert_eq!(
        match &f.app.overlay {
            Some(Overlay::ContextMenu(m)) => m.sub.as_ref().unwrap().sel,
            _ => unreachable!(),
        },
        sub_sel0
    );
    f.key(KeyCode::Left); // closes submenu, keeps root Go menu open
    assert!(
        matches!(&f.app.overlay, Some(Overlay::ContextMenu(m)) if m.sub.is_none() && m.bar == Some(MenuBarItem::Go))
    );
    // Wheel on root menu steps root selection.
    f.render(W, H);
    let (root_rect, _) = f.region(|t| matches!(t, HitTarget::ContextMenuList { depth: 0, .. }));
    let root_sel0 = match &f.app.overlay {
        Some(Overlay::ContextMenu(m)) => m.sel,
        _ => unreachable!(),
    };
    f.wheel(true, root_rect.x + 1, root_rect.y);
    let root_sel1 = match &f.app.overlay {
        Some(Overlay::ContextMenu(m)) => m.sel,
        _ => unreachable!(),
    };
    assert_ne!(root_sel1, root_sel0, "wheel inside menu must step selection");
    f.key(KeyCode::Esc);
    assert!(f.app.overlay.is_none());

    // 3. 26-bookmark cap warns cleanly when all a..=z slots are full.
    let main_c = f.root.join("src/main.c");
    for (i, ch) in ('a'..='z').enumerate() {
        f.app.marks.insert(ch, srcscope::nav::jump_stack::Location { path: main_c.clone(), line: i, col: 0, top: 0 });
    }
    open_bar(&mut f, MenuBarItem::Go);
    click_menu_label(&mut f, 0, "Bookmarks");
    click_menu_label(&mut f, 1, "Add bookmark");
    assert!(
        f.app.toast.as_ref().is_some_and(|t| t.text.contains("all 26 bookmarks")),
        "toast: {:?}",
        f.app.toast.as_ref().map(|t| &t.text)
    );

    // 4. Special context menus: Welcome ("Workspace"), DefinitionPreview ("Preview"), Commit ("Commit"),
    //    and full-screen `GraphJump` from `Space G` canvas context menu.
    // Full-screen GraphJump from canvas context menu closes canvas and jumps cursor to focused node.
    f.keys("5G");
    f.app.code.cur.col = 14; // `helper`
    f.keys("gc");
    assert!(f.pump(|a| !a.drawer.call_graph.busy && a.drawer.call_graph.graph.is_some(), 10));
    f.keys(" G");
    assert!(matches!(f.app.overlay, Some(Overlay::GraphCanvas(_))));
    f.render(W, H);
    // Focus `helper` (defined in `src/util.c`) before triggering Jump to symbol.
    if let Some(helper_id) =
        f.app.drawer.call_graph.graph.as_ref().and_then(|g| g.nodes.iter().find(|n| n.name == "helper").map(|n| n.id))
    {
        f.app.drawer.call_graph.canvas_focus = Some(helper_id);
    }
    let (canvas_r, _) = f.region(|t| matches!(t, HitTarget::GraphCanvas { full_screen: true, .. }));
    // Right-click empty canvas corner so `canvas_focus` remains on `helper`.
    f.right_click(canvas_r.right().saturating_sub(2), canvas_r.bottom().saturating_sub(2));
    click_menu_label(&mut f, 0, "Jump to symbol");
    assert!(f.app.overlay.is_none(), "GraphJump from full-screen canvas must close canvas");
    assert_eq!(f.current_file(), "src/util.c");

    // Commit drawer context menu -> Close drawer.
    f.app.drawer.commit.open = true;
    f.app.drawer.commit.title = "commit 1234567".into();
    f.app.drawer.commit.lines = vec!["+hello".into()];
    f.app.drawer.tab = Some(Tab::Commit);
    f.app.layout.drawer = true;
    f.render(W, H);
    let (dr_r, _) = f.region(|t| *t == HitTarget::DrawerFrame);
    f.right_click(dr_r.x + 2, dr_r.y + 1);
    assert!(matches!(&f.app.overlay, Some(Overlay::ContextMenu(m)) if m.title == "Commit"));
    click_menu_label(&mut f, 0, "Close drawer");
    assert!(!f.app.layout.drawer && !f.app.drawer.commit.open);

    // DefinitionPreview context menu -> Close preview.
    f.app.layout.preview = true;
    f.render(W, H);
    let (pv_r, _) = f.region(|t| *t == HitTarget::DefinitionPreview);
    f.right_click(pv_r.x + 2, pv_r.y + 1);
    assert!(matches!(&f.app.overlay, Some(Overlay::ContextMenu(m)) if m.title == "Preview"));
    click_menu_label(&mut f, 0, "Close preview");
    assert!(!f.app.layout.preview);

    // Welcome context menu ("Workspace") when no file buffer is open.
    f.app.code.buf = None;
    f.render(W, H);
    let (cf_r, _) = f.region(|t| *t == HitTarget::CodeFrame);
    f.right_click(cf_r.x + 4, cf_r.y + 2);
    assert!(matches!(&f.app.overlay, Some(Overlay::ContextMenu(m)) if m.title == "Workspace"));
    f.key(KeyCode::Esc);
}
