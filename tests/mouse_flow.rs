//! Mouse support, driven headlessly: wheel, clicks, Ctrl/Alt+click, drag selection,
//! overlays, and the `:mouse` toggle.

mod common;

use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEventKind};

use common::fixture;
use srcscope::tui::app::{Focus, HitTarget, Overlay, SideTab, Tab};

const W: u16 = 160;
const H: u16 = 40;

#[test]
fn wheel_scrolls_code_and_keeps_the_cursor_visible() {
    let mut f = fixture("lib/long.rs");
    f.wait_parsed();
    f.render(W, H);
    let (r, _) = f.region(|t| matches!(t, HitTarget::CodeText { .. }));
    let (x, y) = (r.x + 10, r.y + 2);
    for _ in 0..5 {
        f.wheel(true, x, y);
        f.render(W, H);
    }
    let top = f.app.code.top;
    assert_eq!(top, 15, "5 notches x 3 lines");
    assert_eq!(f.app.code.cur.line, top, "the cursor is pushed to the first visible line");
    f.wheel(false, x, y);
    f.render(W, H);
    assert_eq!(f.app.code.top, 12);
    assert_eq!(f.app.code.cur.line, 15, "the cursor stays while it is still visible");
}

#[test]
fn click_places_the_cursor_and_drag_selects_text() {
    let mut f = fixture("src/main.c");
    f.wait_parsed();
    f.render(W, H);
    // Line 5 (index 4) is "    total += helper(2);".
    let (x, y) = f.code_cell(4, 4);
    f.mouse(MouseEventKind::Down(MouseButton::Left), x, y, KeyModifiers::NONE);
    assert_eq!((f.app.code.cur.line, f.app.code.cur.col), (4, 4));
    assert_eq!(f.app.focus, Focus::Code);
    assert!(f.app.code.visual.is_none(), "a plain click does not select");
    let (x2, _) = f.code_cell(4, 9);
    f.mouse(MouseEventKind::Drag(MouseButton::Left), x2, y, KeyModifiers::NONE);
    f.mouse(MouseEventKind::Up(MouseButton::Left), x2, y, KeyModifiers::NONE);
    assert_eq!(f.app.code.visual.map(|(a, _)| (a.line, a.col)), Some((4, 4)));
    assert_eq!(f.app.code.cur.col, 9);
    assert!(f.render(W, H).contains("VISUAL"));
    f.keys("y");
    assert_eq!(f.app.clipboard_request.take().as_deref(), Some("total "));
    // A click in the gutter goes to the start of that line and clears the selection.
    let (r, t) = f.region(|t| matches!(t, HitTarget::CodeText { .. }));
    let HitTarget::CodeText { gutter, .. } = t else { unreachable!() };
    assert!(gutter > 0);
    f.click(r.x, r.y + 2);
    assert_eq!((f.app.code.cur.line, f.app.code.cur.col), (2, 0));
    assert!(f.app.code.visual.is_none());
}

#[test]
fn drag_past_the_bottom_edge_scrolls() {
    let mut f = fixture("lib/long.rs");
    f.wait_parsed();
    f.render(W, H);
    let (r, _) = f.region(|t| matches!(t, HitTarget::CodeText { .. }));
    let (x, y) = f.code_cell(1, 4);
    f.mouse(MouseEventKind::Down(MouseButton::Left), x, y, KeyModifiers::NONE);
    for _ in 0..3 {
        f.mouse(MouseEventKind::Drag(MouseButton::Left), x, r.y + r.height + 2, KeyModifiers::NONE);
    }
    f.mouse(MouseEventKind::Up(MouseButton::Left), x, r.y + r.height + 2, KeyModifiers::NONE);
    assert_eq!(f.app.code.top, 3, "one line per reported move");
    assert_eq!(f.app.code.visual.map(|(a, _)| a.line), Some(1));
    assert!(f.app.code.cur.line >= r.height as usize, "the selection follows the scroll");
}

#[test]
fn ctrl_or_alt_click_goes_to_definition() {
    for mods in [KeyModifiers::CONTROL, KeyModifiers::ALT] {
        let mut f = fixture("src/main.c");
        f.wait_parsed();
        f.settle();
        f.render(W, H);
        let (x, y) = f.code_cell(4, 14); // inside `helper`
        f.mouse(MouseEventKind::Down(MouseButton::Left), x, y, mods);
        f.mouse(MouseEventKind::Up(MouseButton::Left), x, y, mods);
        assert_eq!(f.current_file(), "src/util.c", "{mods:?}");
        assert_eq!(f.app.code.cur.line, 2);
        f.ctrl('o');
        assert_eq!(f.current_file(), "src/main.c");
        assert_eq!(f.app.code.cur.line, 4, "Ctrl-o returns to the clicked call");
    }
}

#[test]
fn sticky_header_click_jumps_to_the_scope() {
    let mut f = fixture("lib/long.rs");
    f.wait_parsed();
    f.keys("40G");
    f.render(100, 30);
    f.region(|t| matches!(t, HitTarget::Sticky { line: 2, .. }));
    let (r, _) = f.region(|t| matches!(t, HitTarget::Sticky { line: 0, .. }));
    f.click(r.x + 5, r.y);
    assert_eq!(f.app.code.cur.line, 0);
    f.ctrl('o');
    assert_eq!(f.app.code.cur.line, 39);
}

#[test]
fn sidebar_tabs_and_items_respond_to_clicks() {
    let mut f = fixture("src/main.c");
    f.wait_parsed();
    f.render(W, H);
    assert!(f.app.layout.sidebar, "a 160-column terminal shows the sidebar");
    let (r, _) = f.region(|t| *t == HitTarget::SidebarTab(SideTab::Outline));
    f.click(r.x + 1, r.y);
    assert_eq!(f.app.layout.side_tab, SideTab::Outline);
    assert_eq!(f.app.focus, Focus::Sidebar);
    f.render(W, H);
    let (r, _) = f.region(|t| *t == HitTarget::SidebarTab(SideTab::Files));
    f.click(r.x + 1, r.y);
    assert_eq!(f.app.layout.side_tab, SideTab::Files);
    f.render(W, H);
    // Rows: "lib", "src", then the files of the expanded "src".
    let row_of = |f: &common::Fixture, name: &str| f.app.tree.rows.iter().position(|r| r.name == name).unwrap();
    let (list, t) = f.region(|t| matches!(t, HitTarget::SidebarList { .. }));
    let HitTarget::SidebarList { first } = t else { unreachable!() };
    let util_h = row_of(&f, "util.h");
    f.click(list.x + 4, list.y + (util_h - first) as u16);
    assert_eq!(f.current_file(), "src/util.h");
    assert_eq!(f.app.focus, Focus::Sidebar, "a click opens the file but keeps the tree focused");
    f.render(W, H);
    let lib = row_of(&f, "lib");
    let expanded_before = f.app.tree.rows.len();
    f.click(list.x + 4, list.y + (lib - first) as u16);
    assert!(f.app.tree.rows.len() > expanded_before, "clicking a folder expands it");
    // The wheel moves the tree selection like j/k.
    f.render(W, H);
    let sel = f.app.tree.sel;
    f.wheel(true, list.x + 4, list.y);
    assert_eq!(f.app.tree.sel, (sel + 3).min(f.app.tree.rows.len() - 1));
}

#[test]
fn drawer_results_and_tabs_respond_to_clicks() {
    let mut f = fixture("src/main.c");
    f.keys("5G");
    f.app.code.cur.col = 13;
    f.keys("gr");
    assert!(f.pump(|a| !a.drawer.refs.busy, 20));
    f.render(W, H);
    let (list, t) = f.region(|t| matches!(t, HitTarget::DrawerList { .. }));
    let HitTarget::DrawerList { first } = t else { unreachable!() };
    assert_eq!(first, 0);
    f.click(list.x + 3, list.y + 1);
    assert_eq!(f.app.drawer.refs.sel, 1);
    let hit = f.app.drawer.refs.selected().unwrap().clone();
    assert_eq!(f.current_file(), hit.rel_path.as_ref());
    assert_eq!(f.app.code.cur.line, hit.line as usize);
    assert_eq!(f.app.focus, Focus::Drawer, "results stay focused for the next click");
    f.render(W, H);
    let (r, _) = f.region(|t| *t == HitTarget::DrawerTab(Tab::Grep));
    f.click(r.x + 1, r.y);
    assert_eq!(f.app.drawer.active(), Tab::Grep);
}

#[test]
fn picker_supports_wheel_click_and_click_outside() {
    let mut f = fixture("src/main.c");
    f.key(KeyCode::Char(' '));
    f.key(KeyCode::Char('f'));
    f.keys("u");
    assert!(f.pump(|a| matches!(&a.overlay, Some(Overlay::Picker(p)) if !p.busy && p.items.len() >= 2), 10));
    f.render(W, H);
    let (list, t) = f.region(|t| matches!(t, HitTarget::PickerList { .. }));
    let HitTarget::PickerList { first } = t else { unreachable!() };
    f.wheel(true, list.x + 2, list.y);
    let (sel, n) = match &f.app.overlay {
        Some(Overlay::Picker(p)) => (p.sel, p.items.len()),
        _ => panic!("picker closed"),
    };
    assert_eq!(sel, 3.min(n - 1));
    f.render(W, H);
    let want = match &f.app.overlay {
        Some(Overlay::Picker(p)) => p.items[first].path.clone().unwrap(),
        _ => unreachable!(),
    };
    f.click(list.x + 2, list.y);
    assert!(f.app.overlay.is_none());
    assert_eq!(f.app.code.buf.as_ref().unwrap().path, want);
    // Clicking outside a picker cancels it like Esc.
    f.key(KeyCode::Char(' '));
    f.key(KeyCode::Char('f'));
    f.render(W, H);
    f.click(0, H - 1);
    assert!(f.app.overlay.is_none());
}

#[test]
fn help_scrolls_and_closes_on_outside_click() {
    let mut f = fixture("src/main.c");
    f.key(KeyCode::F(1));
    f.render(W, 30);
    let (r, t) = f.region(|t| matches!(t, HitTarget::Help { .. }));
    let HitTarget::Help { max_scroll } = t else { unreachable!() };
    assert!(max_scroll > 0, "the key list is longer than 30 rows");
    for _ in 0..100 {
        f.wheel(true, r.x + 2, r.y + 2);
    }
    assert!(matches!(f.app.overlay, Some(Overlay::Help { scroll }) if scroll == max_scroll), "clamped");
    f.click(0, 0);
    assert!(f.app.overlay.is_none());
}

#[test]
fn hover_scrolls_under_the_mouse_and_closes_on_click_elsewhere() {
    let mut f = fixture("src/main.c");
    f.wait_parsed();
    f.settle();
    f.keys("5G");
    f.app.code.cur.col = 13;
    f.keys("K");
    assert!(matches!(f.app.overlay, Some(Overlay::Hover(_))));
    f.render(W, H);
    let (r, _) = f.region(|t| matches!(t, HitTarget::Hover { .. }));
    f.click(r.x + 2, r.y + 1);
    assert!(matches!(&f.app.overlay, Some(Overlay::Hover(h)) if h.focused), "a click focuses the hover");
    let (x, y) = f.code_cell(2, 0);
    f.click(x, y);
    assert!(f.app.overlay.is_none());
    assert_eq!(f.app.code.cur.line, 2, "the click also lands in the code");
}

#[test]
fn mouse_can_be_turned_off_and_motion_is_ignored() {
    let mut f = fixture("src/main.c");
    f.wait_parsed();
    f.render(W, H);
    f.app.dirty = false;
    f.mouse(MouseEventKind::Moved, 50, 10, KeyModifiers::NONE);
    assert!(!f.app.dirty, "plain motion does not redraw");
    f.keys(":mouse");
    f.key(KeyCode::Enter);
    assert!(!f.app.mouse);
    assert_eq!(f.app.mouse_request.take(), Some(false));
    let before = f.app.code.cur;
    let (x, y) = f.code_cell(4, 4);
    f.click(x, y);
    assert_eq!(f.app.code.cur, before, "events are ignored while mouse support is off");
    f.keys(":mouse on");
    f.key(KeyCode::Enter);
    assert!(f.app.mouse);
    assert_eq!(f.app.mouse_request.take(), Some(true));
}

#[test]
fn a_click_closes_the_command_line() {
    let mut f = fixture("src/main.c");
    f.wait_parsed();
    f.render(W, H);
    f.keys(":reind");
    assert!(f.app.prompt.is_some());
    let (x, y) = f.code_cell(3, 4);
    f.click(x, y);
    assert!(f.app.prompt.is_none(), "the prompt is cancelled, not executed");
    assert_eq!(f.app.code.cur.line, 3);
}

#[test]
fn sticky_header_click_after_the_file_shrank_stays_in_bounds() {
    let mut f = fixture("lib/long.rs");
    f.wait_parsed();
    f.keys("40G");
    f.render(100, 30);
    let (r, _) = f.region(|t| matches!(t, HitTarget::Sticky { line: 2, .. }));
    // The file shrinks on disk and the reload is handled before the click, in the same
    // event batch (the click's region is from the previous frame).
    common::write(&f.root, "lib/long.rs", "fn tiny() {}\n");
    f.app.reload_active(false);
    f.click(r.x + 5, r.y);
    let buf = f.app.code.buf.clone().unwrap();
    assert!(f.app.code.cur.line < buf.line_count());
    f.keys("yy"); // used to underflow
    assert_eq!(f.app.clipboard_request.take().as_deref(), Some("fn tiny() {}\n"));
}

#[test]
fn stale_drag_across_file_switch_does_not_panic_on_yank() {
    let mut f = fixture("lib/long.rs");
    f.wait_parsed();
    f.render(W, H);
    // Start a drag on a long line far into the file, without releasing the mouse button.
    let (x, y) = f.code_cell(20, 12);
    f.mouse(MouseEventKind::Down(MouseButton::Left), x, y, KeyModifiers::NONE);
    // Switch to a much shorter file while drag state is active.
    f.app.open_path(&f.root.join("src/util.h"), None, false);
    // A late drag event + yank must ignore the stale drag and never panic.
    f.mouse(MouseEventKind::Drag(MouseButton::Left), x + 5, y, KeyModifiers::NONE);
    assert!(f.app.code.visual.is_none(), "stale drag must not create a selection on the new buffer");
    f.keys("y");
    f.render(W, H);
}

#[test]
fn horizontal_wheel_shift_wheel_top_edge_drag_and_divider_clamps_and_abort() {
    use srcscope::tui::app::Edge;

    let mut f = fixture("lib/long.rs");
    common::write(&f.root, "src/wide.c", &format!("const char *s = \"{}\";\n", "x".repeat(140)));
    f.app.open_path(&f.root.join("src/wide.c"), None, false);
    f.wait_parsed();
    f.render(80, 24);
    let (r, _) = f.region(|t| matches!(t, HitTarget::CodeText { .. }));
    let (x, y) = (r.x + 10, r.y);

    // 1. Horizontal wheel (`ScrollRight`/`ScrollLeft`) & `Shift+ScrollDown/Up` pan `code.left`.
    assert_eq!(f.app.code.left, 0);
    f.mouse(MouseEventKind::ScrollRight, x, y, KeyModifiers::NONE);
    assert_eq!(f.app.code.left, 6);
    f.mouse(MouseEventKind::ScrollLeft, x, y, KeyModifiers::NONE);
    assert_eq!(f.app.code.left, 0);
    f.mouse(MouseEventKind::ScrollDown, x, y, KeyModifiers::SHIFT);
    assert_eq!(f.app.code.left, 6);
    f.mouse(MouseEventKind::ScrollUp, x, y, KeyModifiers::SHIFT);
    assert_eq!(f.app.code.left, 0);

    // 2. Top-edge drag auto-scrolls upward one line per move while extending visual selection.
    f.app.open_path(&f.root.join("lib/long.rs"), None, false);
    f.wait_parsed();
    f.app.code.top = 10;
    f.app.code.cur.line = 12;
    f.render(W, H);
    let (r, _) = f.region(|t| matches!(t, HitTarget::CodeText { .. }));
    let (ax, ay) = f.code_cell(12, 4);
    f.mouse(MouseEventKind::Down(MouseButton::Left), ax, ay, KeyModifiers::NONE);
    for _ in 0..3 {
        f.mouse(MouseEventKind::Drag(MouseButton::Left), ax, r.y.saturating_sub(1), KeyModifiers::NONE);
    }
    f.mouse(MouseEventKind::Up(MouseButton::Left), ax, r.y.saturating_sub(1), KeyModifiers::NONE);
    assert_eq!(f.app.code.top, 7, "dragging above top edge must scroll up 1 line per move");
    assert!(f.app.code.visual.is_some());
    f.key(KeyCode::Esc);

    // 3. Divider drag clamps for Sidebar (16..=80), Drawer (5..=60), and AI (36..=100), plus overlay abort.
    f.app.layout.sidebar = true;
    f.app.layout.drawer = true;
    f.app.layout.ai = true;
    f.render(W, H);

    let (s_div, _) = f.region(|t| *t == HitTarget::Divider(Edge::Sidebar));
    f.mouse(MouseEventKind::Down(MouseButton::Left), s_div.x, s_div.y + 1, KeyModifiers::NONE);
    f.mouse(MouseEventKind::Drag(MouseButton::Left), 2, s_div.y + 1, KeyModifiers::NONE);
    assert_eq!(f.app.layout.sidebar_width, 16);
    f.mouse(MouseEventKind::Drag(MouseButton::Left), 150, s_div.y + 1, KeyModifiers::NONE);
    assert_eq!(f.app.layout.sidebar_width, 80);
    f.mouse(MouseEventKind::Up(MouseButton::Left), 150, s_div.y + 1, KeyModifiers::NONE);

    f.render(W, H);
    let (d_div, _) = f.region(|t| *t == HitTarget::Divider(Edge::Drawer));
    f.mouse(MouseEventKind::Down(MouseButton::Left), d_div.x + d_div.width - 2, d_div.y, KeyModifiers::NONE);
    f.mouse(MouseEventKind::Drag(MouseButton::Left), d_div.x + d_div.width - 2, H - 1, KeyModifiers::NONE);
    assert_eq!(f.app.layout.drawer_height, 5);
    f.mouse(MouseEventKind::Up(MouseButton::Left), d_div.x + d_div.width - 2, H - 1, KeyModifiers::NONE);

    f.render(W, H);
    let (a_div, _) = f.region(|t| *t == HitTarget::Divider(Edge::Ai));
    f.mouse(MouseEventKind::Down(MouseButton::Left), a_div.x, a_div.y + 1, KeyModifiers::NONE);
    f.mouse(MouseEventKind::Drag(MouseButton::Left), W - 5, a_div.y + 1, KeyModifiers::NONE);
    assert_eq!(f.app.layout.ai_width, 36);
    f.mouse(MouseEventKind::Drag(MouseButton::Left), 5, a_div.y + 1, KeyModifiers::NONE);
    assert_eq!(f.app.layout.ai_width, 100);
    f.mouse(MouseEventKind::Up(MouseButton::Left), 5, a_div.y + 1, KeyModifiers::NONE);

    // Opening an overlay mid-resize aborts the active divider drag cleanly.
    f.app.layout.sidebar_width = 30;
    f.render(W, H);
    let (s_div, _) = f.region(|t| *t == HitTarget::Divider(Edge::Sidebar));
    f.mouse(MouseEventKind::Down(MouseButton::Left), s_div.x, s_div.y + 1, KeyModifiers::NONE);
    f.key(KeyCode::F(1)); // Help overlay opens mid-drag
    assert!(matches!(f.app.overlay, Some(Overlay::Help { .. })));
    f.mouse(MouseEventKind::Drag(MouseButton::Left), 50, s_div.y + 1, KeyModifiers::NONE);
    assert_eq!(f.app.layout.sidebar_width, 30, "overlay mid-drag must abort divider resize");
    f.key(KeyCode::Esc);
}
