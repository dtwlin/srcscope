//! End-to-end headless verification for minimal auto-hiding vertical scrollbars across
//! window panels (`Code`, Markdown preview, `Sidebar`, `Drawer`, `AI Panel`, `Graph`) and
//! scrollable modals (`Picker` list/preview, `ModelPicker`, `Settings`, `Help`, `Hover`,
//! `LspStatus`, `ContextMenu`).

mod common;

use std::sync::mpsc;

use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEventKind};
use ratatui::layout::Rect;
use srcscope::ai::ModelInfo;
use srcscope::config::Config;
use srcscope::tui::app::context_menu::MenuEntry;
use srcscope::tui::app::settings::SettingField;
use srcscope::tui::app::{
    App, AppEvent, AppOptions, Edge, Focus, HitTarget, Hover, MenuBarItem, Overlay, ScrollbarHit, ScrollbarId, SideTab,
    Tab,
};
use srcscope::workspace::resolve_target;

const W: u16 = 120;
const H: u16 = 24;

fn find_sb(f: &common::Fixture, pred: impl Fn(ScrollbarId) -> bool) -> Option<(Rect, ScrollbarHit)> {
    f.app.hits.iter().rev().find_map(|r| match r.target {
        HitTarget::Scrollbar(sb) if pred(sb.id) => Some((r.rect, sb)),
        _ => None,
    })
}

fn drag_v(f: &mut common::Fixture, x: u16, y0: u16, y1: u16) {
    f.mouse(MouseEventKind::Down(MouseButton::Left), x, y0, KeyModifiers::NONE);
    f.mouse(MouseEventKind::Drag(MouseButton::Left), x.saturating_sub(6), y1, KeyModifiers::NONE);
    f.mouse(MouseEventKind::Up(MouseButton::Left), x.saturating_sub(6), y1, KeyModifiers::NONE);
}

#[test]
fn code_scrollbar_auto_hides_pages_drags_shifts_and_survives_sticky_and_zt() {
    // 1. Auto-hidden on short file at top=0, appears when `zt` scrolls past top.
    let mut f = common::fixture("src/main.c");
    f.wait_parsed();
    f.render(W, H);
    assert!(find_sb(&f, |id| matches!(id, ScrollbarId::Code { .. })).is_none(), "short file must hide scrollbar");
    f.keys("5Gzt");
    assert_eq!(f.app.code.top, 4);
    f.render(W, H);
    let (sb_r, sb) = find_sb(&f, |id| matches!(id, ScrollbarId::Code { .. })).expect("zt must show scrollbar");
    // Drag thumb back to top restores top == 0.
    drag_v(&mut f, sb_r.x, sb_r.y + sb.thumb_offset, sb_r.y);
    assert_eq!(f.app.code.top, 0);

    // 2. Long file: verify full-inner track stability across sticky scopes, zero click-jump,
    //    grab-offset drag, track page up/down, Shift+Click jump, wheel & non-destructive right-click.
    let long_path = f.root.join("lib/long.rs");
    f.app.open_path(&long_path, None, false);
    f.wait_parsed();
    let screen = f.render(W, H);
    assert!(screen.contains('█') && screen.contains('│'));
    let (sb_r0, sb0) = find_sb(&f, |id| matches!(id, ScrollbarId::Code { .. })).expect("long file shows scrollbar");
    assert_eq!(sb0.thumb_offset, 0);

    // Clicking the thumb without moving must NOT jump `code.top`.
    f.app.code.top = 1;
    f.app.code.cur.line = 1;
    f.render(W, H);
    let (sb_r, sb) = find_sb(&f, |id| matches!(id, ScrollbarId::Code { .. })).unwrap();
    let click_y = sb_r.y + sb.thumb_offset + sb.thumb_len.saturating_sub(1);
    f.click(sb_r.x, click_y);
    assert_eq!(f.app.code.top, 1, "clicking thumb without dragging must not jump");

    // Track click below thumb pages down; track click above thumb pages up.
    f.render(W, H);
    let (sb_r, sb) = find_sb(&f, |id| matches!(id, ScrollbarId::Code { .. })).unwrap();
    let below_y = (sb_r.y + sb.thumb_offset + sb.thumb_len + 1).min(sb_r.bottom() - 1);
    f.click(sb_r.x, below_y);
    let after_pgdn = f.app.code.top;
    assert!(after_pgdn > 10, "track click below thumb must page down (got {after_pgdn})");
    f.render(W, H);
    // Track height must stay constant even after sticky headers appear!
    let (sb_r_sticky, sb_sticky) = find_sb(&f, |id| matches!(id, ScrollbarId::Code { .. })).unwrap();
    assert_eq!(sb_r_sticky, sb_r0, "Code scrollbar track must span full inner height regardless of sticky scopes");
    assert!(sb_sticky.thumb_offset > 0);
    f.click(sb_r_sticky.x, sb_r_sticky.y); // above thumb -> page up
    assert!(f.app.code.top < after_pgdn, "track click above thumb must page up");

    // Drag thumb to bottom (even with horizontal drift) reaches max_scroll and keeps cursor visible.
    f.render(W, H);
    let (sb_r, sb) = find_sb(&f, |id| matches!(id, ScrollbarId::Code { .. })).unwrap();
    drag_v(&mut f, sb_r.x, sb_r.y + sb.thumb_offset, sb_r.bottom() - 1);
    assert_eq!(f.app.code.top, sb.max_scroll);
    assert!(f.app.code.cur.line >= f.app.code.top);

    // Shift+Click jumps thumb directly near the top.
    f.render(W, H);
    let (sb_r, _) = find_sb(&f, |id| matches!(id, ScrollbarId::Code { .. })).unwrap();
    f.mouse(MouseEventKind::Down(MouseButton::Left), sb_r.x, sb_r.y, KeyModifiers::SHIFT);
    f.mouse(MouseEventKind::Up(MouseButton::Left), sb_r.x, sb_r.y, KeyModifiers::SHIFT);
    assert_eq!(f.app.code.top, 0, "Shift+Click at top of track jumps to top");

    // Wheel over scrollbar passes through to Code; right-click over scrollbar preserves visual selection.
    f.render(W, H);
    let (sb_r, _) = find_sb(&f, |id| matches!(id, ScrollbarId::Code { .. })).unwrap();
    f.wheel(true, sb_r.x, sb_r.y + 2);
    assert_eq!(f.app.code.top, 3, "wheel over scrollbar must scroll Code");
    f.keys("V");
    assert!(f.app.code.visual.is_some());
    f.render(W, H);
    let (sb_r, _) = find_sb(&f, |id| matches!(id, ScrollbarId::Code { .. })).unwrap();
    f.right_click(sb_r.x, sb_r.y + 3);
    assert!(matches!(&f.app.overlay, Some(Overlay::ContextMenu(m)) if m.title == "Code"));
    assert!(f.app.code.visual.is_some(), "right-clicking scrollbar must not clear active visual selection");
    f.key(KeyCode::Esc);

    // Stale rev drag aborts cleanly across a file switch.
    f.render(W, H);
    let (sb_r, sb) = find_sb(&f, |id| matches!(id, ScrollbarId::Code { .. })).unwrap();
    f.mouse(MouseEventKind::Down(MouseButton::Left), sb_r.x, sb_r.y + sb.thumb_offset, KeyModifiers::NONE);
    let main_c = f.root.join("src/main.c");
    f.app.open_path(&main_c, None, false);
    f.mouse(MouseEventKind::Drag(MouseButton::Left), sb_r.x, sb_r.bottom() - 1, KeyModifiers::NONE);
    f.mouse(MouseEventKind::Up(MouseButton::Left), sb_r.x, sb_r.bottom() - 1, KeyModifiers::NONE);
    assert_eq!(f.app.code.top, 0, "stale buffer rev drag must abort safely");
}

#[test]
fn markdown_preview_scrollbar_drags_pages_and_syncs_source_line() {
    let mut f = common::fixture("src/main.c");
    let mut md = String::from("# Long Guide\n\n");
    for i in 1..=80 {
        md.push_str(&format!("## Section {i}\n\nParagraph text for section {i}.\n\n"));
    }
    common::write(&f.root, "docs/guide.md", &md);
    let md_path = f.root.join("docs/guide.md");
    f.app.open_path(&md_path, None, false);
    assert!(f.app.is_markdown_preview());
    f.render(W, H);

    let (sb_r, sb) = find_sb(&f, |id| matches!(id, ScrollbarId::Markdown { .. })).expect("long MD shows scrollbar");
    assert_eq!(f.app.code.md_scroll, 0);
    // Drag thumb to bottom.
    drag_v(&mut f, sb_r.x, sb_r.y + sb.thumb_offset, sb_r.bottom() - 1);
    assert_eq!(f.app.code.md_scroll, sb.max_scroll);
    assert!(f.app.code.cur.line > 50, "Markdown scrollbar drag must sync source line");
    // Page up via track click above thumb.
    f.render(W, H);
    let (sb_r, _) = find_sb(&f, |id| matches!(id, ScrollbarId::Markdown { .. })).unwrap();
    f.click(sb_r.x, sb_r.y);
    assert!(f.app.code.md_scroll < sb.max_scroll);
}

#[test]
fn sidebar_drawer_scrollbars_decouple_viewport_and_coexist_with_dividers() {
    let mut f = common::fixture("src/main.c");
    for i in 0..45 {
        common::write(&f.root, &format!("pkg/file_{i:02}.c"), &format!("int hit_token_{i}(void) {{ return {i}; }}\n"));
    }
    f.app.rebuild_tree();
    f.app.tree.expanded.insert(f.root.join("pkg"));
    f.app.rebuild_tree();
    f.app.layout.sidebar = true;
    f.app.tree.sel = 0;
    f.render(W, H);

    // 1. Sidebar Files scrollbar scrolls viewport without changing `tree.sel` or snapping back.
    let (sb_r, sb) = find_sb(&f, |id| id == ScrollbarId::SidebarFiles).expect("long tree shows scrollbar");
    drag_v(&mut f, sb_r.x, sb_r.y + sb.thumb_offset, sb_r.bottom() - 1);
    assert_eq!(f.app.tree.sel, 0, "dragging sidebar scrollbar must not mutate sel");
    assert_eq!(f.app.tree.view_top, Some(sb.max_scroll));
    f.render(W, H);
    let (_, list_t) = f.region(|t| matches!(t, HitTarget::SidebarList { .. }));
    let HitTarget::SidebarList { first } = list_t else { unreachable!() };
    assert_eq!(first, sb.max_scroll, "re-render must keep scrolled viewport without snapping back");

    // Adjacent `Divider(Edge::Sidebar)` sits strictly to the right of `SidebarFiles` scrollbar and still resizes.
    let (div_r, _) = f.region(|t| *t == HitTarget::Divider(Edge::Sidebar));
    assert!(div_r.x > sb_r.x, "sidebar divider must not overlap inner scrollbar");
    f.mouse(MouseEventKind::Down(MouseButton::Left), div_r.x, div_r.y + 1, KeyModifiers::NONE);
    f.mouse(MouseEventKind::Drag(MouseButton::Left), 38, div_r.y + 1, KeyModifiers::NONE);
    f.mouse(MouseEventKind::Up(MouseButton::Left), 38, div_r.y + 1, KeyModifiers::NONE);
    assert_eq!(f.app.layout.sidebar_width, 38);

    // Pressing `j` in Sidebar clears `view_top` and resumes normal selection tracking.
    f.app.focus = Focus::Sidebar;
    f.keys("j");
    assert_eq!(f.app.tree.sel, 1);
    assert_eq!(f.app.tree.view_top, None);

    // 2. Drawer Grep scrollbar scrolls results without mutating `sel` or snapping back.
    f.app.focus = Focus::Code;
    f.keys(" /");
    f.keys("hit_token_");
    f.key(KeyCode::Enter);
    assert!(f.pump(|a| !a.drawer.grep.busy && a.drawer.grep.view.len() >= 40, 20));
    f.render(W, H);
    let (dr_sb_r, dr_sb) =
        find_sb(&f, |id| id == ScrollbarId::DrawerList(Tab::Grep)).expect("long grep results show scrollbar");
    drag_v(&mut f, dr_sb_r.x, dr_sb_r.y + dr_sb.thumb_offset, dr_sb_r.bottom() - 1);
    assert_eq!(f.app.drawer.grep.sel, 0);
    assert_eq!(f.app.drawer.grep.view_top, Some(dr_sb.max_scroll));
    f.render(W, H);
    let (_, dr_t) = f.region(|t| matches!(t, HitTarget::DrawerList { .. }));
    let HitTarget::DrawerList { first: dr_first } = dr_t else { unreachable!() };
    assert_eq!(dr_first, dr_sb.max_scroll);

    // 3. Drawer Commit scrollbar scrolls `commit.scroll`.
    f.app.drawer.commit.open = true;
    f.app.drawer.commit.title = "commit abc123".into();
    f.app.drawer.commit.lines = (0..60).map(|i| format!("+line {i}")).collect();
    f.app.drawer.tab = Some(Tab::Commit);
    f.render(W, H);
    let (cm_r, cm_sb) = find_sb(&f, |id| id == ScrollbarId::DrawerCommit).expect("long commit shows scrollbar");
    drag_v(&mut f, cm_r.x, cm_r.y + cm_sb.thumb_offset, cm_r.bottom() - 1);
    assert_eq!(f.app.drawer.commit.scroll, cm_sb.max_scroll);
}

#[test]
fn ai_panel_scrollbar_toggles_stick_bottom_during_streaming() {
    let mut f = common::fixture("src/main.c");
    f.app.layout.ai = true;
    f.app.ai.busy = true;
    f.app.ai.stick_bottom = true;
    f.app.ai.streaming_text = (0..80).map(|i| format!("Line {i} of streamed AI explanation.\n")).collect();
    f.render(W, H);
    assert!(f.app.ai.scroll > 0);
    let (sb_r, sb) = find_sb(&f, |id| id == ScrollbarId::Ai).expect("overflowing AI transcript shows scrollbar");
    // Drag thumb to top -> pauses auto-follow (`stick_bottom == false`).
    drag_v(&mut f, sb_r.x, sb_r.y + sb.thumb_offset, sb_r.y);
    assert_eq!(f.app.ai.scroll, 0);
    assert!(!f.app.ai.stick_bottom, "dragging AI scrollbar up must disable stick_bottom");
    // Drag thumb back to bottom -> resumes auto-follow (`stick_bottom == true`).
    f.render(W, H);
    let (sb_r, sb) = find_sb(&f, |id| id == ScrollbarId::Ai).unwrap();
    drag_v(&mut f, sb_r.x, sb_r.y + sb.thumb_offset, sb_r.bottom() - 1);
    assert_eq!(f.app.ai.scroll, sb.max_scroll);
    assert!(f.app.ai.stick_bottom, "dragging AI scrollbar to bottom must re-enable stick_bottom");
}

#[test]
fn modal_scrollbars_scroll_without_dismissal_and_respect_hover_routing() {
    let mut f = common::fixture("lib/long.rs");
    for i in 0..40 {
        common::write(&f.root, &format!("extra/m_{i:02}.rs"), "fn f() {}\n");
    }
    f.key(KeyCode::Char(':'));
    f.keys("reindex");
    f.key(KeyCode::Enter);
    assert!(f.pump(|a| !a.index_restarting() && common::index_done(a), 30));

    // 1. Help modal scrollbar scrolls without closing Help.
    f.key(KeyCode::F(1));
    f.render(W, H);
    let (h_r, h_sb) = find_sb(&f, |id| id == ScrollbarId::Help).expect("Help shows scrollbar");
    drag_v(&mut f, h_r.x, h_r.y + h_sb.thumb_offset, h_r.bottom() - 1);
    assert!(matches!(f.app.overlay, Some(Overlay::Help { scroll }) if scroll == h_sb.max_scroll));
    f.key(KeyCode::Esc);

    // 2. Settings modal scrollbar exits edit mode and does not snap back when sel == 0.
    f.key(KeyCode::Char(':'));
    f.keys("settings");
    f.key(KeyCode::Enter);
    f.key(KeyCode::Enter); // start editing ApiKey (row 0)
    f.render(W, 20);
    let (s_r, s_sb) = find_sb(&f, |id| id == ScrollbarId::Settings).expect("Settings shows scrollbar");
    drag_v(&mut f, s_r.x, s_r.y + s_sb.thumb_offset, s_r.bottom() - 1);
    f.render(W, 20);
    assert!(
        matches!(&f.app.overlay, Some(Overlay::Settings(s)) if !s.editing && s.sel == 0 && s.scroll == s_sb.max_scroll),
        "Settings scrollbar must stay scrolled without snapping back to sel=0"
    );
    f.key(KeyCode::Esc);

    // 3. LspStatus modal scrollbar scrolls long line lists.
    f.app.overlay =
        Some(Overlay::LspStatus { lines: (0..40).map(|i| format!("server detail line {i}")).collect(), scroll: 0 });
    f.render(W, H);
    let (l_r, l_sb) = find_sb(&f, |id| id == ScrollbarId::LspStatus).expect("LspStatus shows scrollbar");
    drag_v(&mut f, l_r.x, l_r.y + l_sb.thumb_offset, l_r.bottom() - 1);
    assert!(matches!(&f.app.overlay, Some(Overlay::LspStatus { scroll, .. }) if *scroll == l_sb.max_scroll));
    f.key(KeyCode::Esc);

    // 4. Picker list & preview scrollbars scroll without closing Picker; background Code scrollbar cancels Picker.
    f.keys(" f");
    f.keys("m_");
    assert!(f.pump(|a| matches!(&a.overlay, Some(Overlay::Picker(p)) if !p.busy && p.items.len() >= 30), 10));
    f.render(W, H);
    let (p_r, p_sb) = find_sb(&f, |id| id == ScrollbarId::PickerList).expect("PickerList shows scrollbar");
    drag_v(&mut f, p_r.x, p_r.y + p_sb.thumb_offset, p_r.bottom() - 1);
    assert!(matches!(&f.app.overlay, Some(Overlay::Picker(p)) if p.sel == 0 && p.view_top == Some(p_sb.max_scroll)));
    // Switch query to `long.rs` (already cached in buffers) so PickerPreview overflows and renders its scrollbar.
    f.key(KeyCode::Esc);
    f.keys(" f");
    f.keys("long.rs");
    assert!(f.pump(|a| matches!(&a.overlay, Some(Overlay::Picker(p)) if !p.busy && !p.items.is_empty()), 10));
    f.render(W, H);
    let (pp_r, pp_sb) = find_sb(&f, |id| id == ScrollbarId::PickerPreview).expect("PickerPreview shows scrollbar");
    drag_v(&mut f, pp_r.x, pp_r.y + pp_sb.thumb_offset, pp_r.bottom() - 1);
    assert!(
        matches!(&f.app.overlay, Some(Overlay::Picker(p)) if p.preview_scroll > 0),
        "dragging PickerPreview scrollbar must scroll preview without closing Picker"
    );
    // Clicking Code scrollbar outside Picker cancels Picker.
    let (code_r, _) = find_sb(&f, |id| matches!(id, ScrollbarId::Code { .. })).unwrap();
    f.click(code_r.x, code_r.y);
    assert!(f.app.overlay.is_none(), "clicking background scrollbar must cancel Picker");

    // 5. ModelPicker scrollbar scrolls without snapping back.
    f.app.ai.models_cache = Some(
        (0..30)
            .map(|i| ModelInfo {
                id: format!("gemini-model-{i:02}"),
                display_name: format!("Gemini Model {i}"),
                input_token_limit: Some(1_000_000),
                output_token_limit: Some(65_536),
            })
            .collect(),
    );
    f.keys(" m");
    f.render(W, H);
    let (m_r, m_sb) = find_sb(&f, |id| id == ScrollbarId::ModelPicker).expect("ModelPicker shows scrollbar");
    drag_v(&mut f, m_r.x, m_r.y + m_sb.thumb_offset, m_r.bottom() - 1);
    f.render(W, H);
    assert!(matches!(&f.app.overlay, Some(Overlay::ModelPicker(mp)) if mp.sel == 0 && mp.scroll == m_sb.max_scroll));
    f.key(KeyCode::Esc);

    // 6. Hover scrollbar focuses & scrolls Hover; clicking background Code scrollbar closes Hover AND scrolls Code.
    f.app.overlay = Some(Overlay::Hover(Hover {
        title: "long_function".into(),
        sig: vec!["fn long_function(v: &[u32]) -> u32".into()],
        doc: (0..30).map(|i| format!("Doc line {i}")).collect(),
        lang: srcscope::model::LanguageId::Rust,
        scroll: 0,
        focused: false,
    }));
    f.render(W, H);
    let (hv_r, hv_sb) = find_sb(&f, |id| id == ScrollbarId::Hover).expect("long Hover shows scrollbar");
    drag_v(&mut f, hv_r.x, hv_r.y + hv_sb.thumb_offset, hv_r.bottom() - 1);
    assert!(matches!(&f.app.overlay, Some(Overlay::Hover(h)) if h.focused && h.scroll == hv_sb.max_scroll));
    f.render(W, H);
    let (code_r, _) = find_sb(&f, |id| matches!(id, ScrollbarId::Code { .. })).unwrap();
    f.click(code_r.x, code_r.bottom() - 1); // page down Code while Hover is open
    assert!(f.app.overlay.is_none(), "clicking Code scrollbar closes Hover");
    assert!(f.app.code.top > 0, "clicking Code scrollbar also scrolls Code in the same click");

    // 7. Tall ContextMenu at 40x12 shows scrollbar and scrolls without dismissing.
    f.app.code.top = 0;
    f.app.code.cur.line = 0;
    f.key(KeyCode::F(10));
    f.key(KeyCode::Right); // Go menu (13 items > 8 inner rows at 40x12)
    f.render(40, 12);
    let (cm_r, cm_sb) =
        find_sb(&f, |id| id == ScrollbarId::ContextMenu { depth: 0 }).expect("tall menu shows scrollbar");
    drag_v(&mut f, cm_r.x, cm_r.y + cm_sb.thumb_offset, cm_r.bottom() - 1);
    f.render(40, 12);
    assert!(matches!(&f.app.overlay, Some(Overlay::ContextMenu(m)) if m.scroll == cm_sb.max_scroll));
    f.key(KeyCode::Esc);
}

#[test]
fn scrollbars_toggle_via_command_view_menu_and_settings_persistence() {
    let ws = tempfile::tempdir().unwrap();
    let cfg_dir = tempfile::tempdir().unwrap();
    let root = ws.path().canonicalize().unwrap();
    let long: String = (0..80).map(|i| format!("int v_{i} = {i};\n")).collect();
    common::write(&root, "src/big.c", &long);
    let cfg_path = cfg_dir.path().join("config.toml");
    let target = resolve_target(Some(root.join("src/big.c").to_str().unwrap()), &root).unwrap();
    let (tx, _rx) = mpsc::channel::<AppEvent>();
    let mut app = App::new(
        AppOptions {
            target,
            cfg: Config::default(),
            config_path: Some(cfg_path.clone()),
            config_error: None,
            editor: Some("true".into()),
            theme: Some("tokyonight".into()),
            ai_model: None,
            reindex: false,
            width: W,
            data_dir: Some(cfg_dir.path().join("data")),
            no_lsp: true,
            trust_lsp: false,
        },
        tx,
    );
    let draw = |app: &mut App| {
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(W, H)).unwrap();
        term.draw(|f| srcscope::tui::render::draw(f, app)).unwrap();
    };
    let has_sb = |app: &App| app.hits.iter().any(|r| matches!(r.target, HitTarget::Scrollbar(_)));

    draw(&mut app);
    assert!(app.cfg.ui.scrollbars && has_sb(&app));

    // `:scrollbars off` hides all scrollbars; `:scrollbars on` restores them.
    for cmd in [":scrollbars off", ":scrollbars on"] {
        for c in cmd.chars() {
            app.handle_key(crossterm::event::KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        app.handle_key(crossterm::event::KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        draw(&mut app);
        assert_eq!(has_sb(&app), cmd.ends_with("on"));
    }

    // View -> Scrollbars toggles off.
    let view_r = app.hits.iter().rev().find(|r| r.target == HitTarget::MenuBar(MenuBarItem::View)).unwrap().rect;
    app.handle_mouse(crossterm::event::MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: view_r.x + 1,
        row: view_r.y,
        modifiers: KeyModifiers::NONE,
    });
    draw(&mut app);
    let (idx, list_r, first) = match &app.overlay {
        Some(Overlay::ContextMenu(m)) => {
            let i = m
                .entries
                .iter()
                .position(|e| matches!(e, MenuEntry::Item { label, .. } if label == "Scrollbars"))
                .unwrap();
            let r = app
                .hits
                .iter()
                .rev()
                .find(|r| matches!(r.target, HitTarget::ContextMenuList { depth: 0, .. }))
                .unwrap();
            let HitTarget::ContextMenuList { first, .. } = r.target else { unreachable!() };
            (i, r.rect, first)
        }
        _ => panic!("expected View menu"),
    };
    app.handle_mouse(crossterm::event::MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: list_r.x + 2,
        row: list_r.y + (idx - first) as u16,
        modifiers: KeyModifiers::NONE,
    });
    draw(&mut app);
    assert!(!app.cfg.ui.scrollbars && !has_sb(&app));

    // Settings persistence (`SettingField::Scrollbars` toggled & saved to config.toml).
    app.cfg.ui.scrollbars = true;
    for c in ":settings".chars() {
        app.handle_key(crossterm::event::KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
    }
    app.handle_key(crossterm::event::KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let sb_idx = SettingField::ALL.iter().position(|&sf| sf == SettingField::Scrollbars).unwrap();
    if let Some(Overlay::Settings(s)) = &mut app.overlay {
        s.sel = sb_idx;
    }
    app.handle_key(crossterm::event::KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    app.handle_key(crossterm::event::KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
    assert!(!app.cfg.ui.scrollbars);
    let saved = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(saved.contains("scrollbars = false"), "saved:\n{saved}");
    assert_eq!(SettingField::ALL[11], SettingField::Mouse, "Mouse index 11 preserved");
    assert_eq!(*SettingField::ALL.last().unwrap(), SettingField::RepoAiConsent, "RepoAiConsent stays last");
    assert_eq!(app.layout.side_tab, SideTab::Files);
    app.shutdown();
}

#[test]
fn remaining_scrollbar_ids_shift_drag_stale_md_and_narrow_autohide() {
    let mut f = common::fixture("lib/long.rs");
    f.wait_parsed();

    // 1. `ScrollbarId::SidebarOutline`: 40 functions in a single C file -> Outline scrollbar drags `outline_top`.
    let many_fns: String = (0..40).map(|i| format!("int outline_fn_{i:02}(void) {{ return {i}; }}\n")).collect();
    common::write(&f.root, "src/many_fns.c", &many_fns);
    f.app.open_path(&f.root.join("src/many_fns.c"), None, false);
    f.wait_parsed();
    f.app.layout.sidebar = true;
    f.app.layout.side_tab = SideTab::Outline;
    f.app.outline_sel = 0;
    f.render(W, H);
    let (out_r, out_sb) = find_sb(&f, |id| id == ScrollbarId::SidebarOutline).expect("Outline shows scrollbar");
    drag_v(&mut f, out_r.x, out_r.y + out_sb.thumb_offset, out_r.bottom() - 1);
    assert_eq!(f.app.outline_sel, 0);
    assert_eq!(f.app.outline_top, Some(out_sb.max_scroll));

    // 2. `ScrollbarId::DrawerGraphTree` & `ScrollbarId::GraphCanvas` (both full-screen Space G and tall drawer).
    let mut chain = String::new();
    for i in 0..16 {
        chain.push_str(&format!("int leaf_{i:02}(void) {{ return {i}; }}\n"));
    }
    chain.push_str("int c3(void) { return leaf_00(); }\n");
    chain.push_str("int c2(void) { return c3(); }\n");
    chain.push_str("int c1(void) { return c2(); }\n");
    chain.push_str("int root_caller(void) {\n    int s = c1();\n");
    for i in 0..16 {
        chain.push_str(&format!("    s += leaf_{i:02}();\n"));
    }
    chain.push_str("    return s;\n}\n");
    common::write(&f.root, "src/big_graph.c", &chain);
    f.key(KeyCode::Char(':'));
    f.keys("reindex");
    f.key(KeyCode::Enter);
    assert!(f.pump(|a| !a.index_restarting() && common::index_done(a), 30));
    f.app.open_path(&f.root.join("src/big_graph.c"), None, false);
    f.wait_parsed();
    f.app.layout.sidebar = false;
    f.app.code.cur.line = 19; // `int root_caller(void)`
    f.app.code.cur.col = 5;
    f.keys("gc");
    assert!(f.pump(|a| !a.drawer.call_graph.busy && a.drawer.call_graph.graph.is_some(), 15));
    // Increase depth so the 2D canvas spans 4 vertical layers (height > 18).
    f.keys("++");
    assert!(f.pump(|a| !a.drawer.call_graph.busy && a.drawer.call_graph.graph.is_some(), 15));

    // Drawer tree mode scrollbar (`ScrollbarId::DrawerGraphTree`).
    f.app.layout.drawer_height = 10;
    f.render(W, H);
    let (gt_r, gt_sb) =
        find_sb(&f, |id| id == ScrollbarId::DrawerGraphTree(Tab::CallGraph)).expect("DrawerGraphTree shows scrollbar");
    drag_v(&mut f, gt_r.x, gt_r.y + gt_sb.thumb_offset, gt_r.bottom() - 1);
    assert_eq!(f.app.drawer.call_graph.tree_top, Some(gt_sb.max_scroll));

    // Drawer 2D canvas mode scrollbar (`ScrollbarId::GraphCanvas`) with tall drawer (height 18) and tall layout.
    f.app.layout.drawer_height = 18;
    f.render(W, 44);
    f.keys("v");
    f.app.drawer.call_graph.canvas_auto_center = false;
    f.app.drawer.call_graph.canvas_pan = (0, 0);
    f.render(W, 44);
    let (dc_r, dc_sb) =
        find_sb(&f, |id| id == ScrollbarId::GraphCanvas(Tab::CallGraph)).expect("Drawer GraphCanvas shows scrollbar");
    drag_v(&mut f, dc_r.x, dc_r.y + dc_sb.thumb_offset, dc_r.bottom() - 1);
    assert_eq!(f.app.drawer.call_graph.canvas_pan.1, dc_sb.max_scroll);

    // Full-screen `Space G` 2D canvas scrollbar at short viewport height.
    f.app.focus = Focus::Code;
    f.keys(" G");
    assert!(matches!(f.app.overlay, Some(Overlay::GraphCanvas(_))));
    f.app.drawer.call_graph.canvas_auto_center = false;
    f.app.drawer.call_graph.canvas_pan = (0, 0);
    f.render(100, 12);
    let (fc_r, fc_sb) = find_sb(&f, |id| id == ScrollbarId::GraphCanvas(Tab::CallGraph))
        .expect("Full-screen GraphCanvas shows scrollbar");
    drag_v(&mut f, fc_r.x, fc_r.y + fc_sb.thumb_offset, fc_r.bottom() - 1);
    assert_eq!(f.app.drawer.call_graph.canvas_pan.1, fc_sb.max_scroll);
    f.key(KeyCode::Esc);
    f.app.layout.drawer = false;

    // 3. `ScrollbarId::ContextMenu { depth: 1 }` on a tall Bookmarks submenu at 60x12.
    let main_c = f.root.join("src/main.c");
    for (i, ch) in ('a'..='o').enumerate() {
        f.app.marks.insert(ch, srcscope::nav::jump_stack::Location { path: main_c.clone(), line: i, col: 0, top: 0 });
    }
    f.render(60, 12);
    let (go_r, _) = f.region(|t| *t == HitTarget::MenuBar(MenuBarItem::Go));
    f.click(go_r.x + 1, go_r.y);
    f.render(60, 12);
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
    f.render(60, 12);
    let (sub_r, sub_sb) =
        find_sb(&f, |id| id == ScrollbarId::ContextMenu { depth: 1 }).expect("tall submenu shows depth-1 scrollbar");
    drag_v(&mut f, sub_r.x, sub_r.y + sub_sb.thumb_offset, sub_r.bottom() - 1);
    assert!(
        matches!(&f.app.overlay, Some(Overlay::ContextMenu(m)) if m.sub.as_ref().is_some_and(|s| s.scroll == sub_sb.max_scroll)),
        "depth-1 submenu scrollbar must scroll submenu"
    );
    f.key(KeyCode::Esc);
    f.key(KeyCode::Esc);

    // 4. Continuous `Shift+Click+Drag` thumb tracking on Code scrollbar.
    f.app.open_path(&f.root.join("lib/long.rs"), None, false);
    f.wait_parsed();
    f.render(W, H);
    let (sb_r, sb) = find_sb(&f, |id| matches!(id, ScrollbarId::Code { .. })).unwrap();
    let mid_y = sb_r.y + sb_r.height / 2;
    f.mouse(MouseEventKind::Down(MouseButton::Left), sb_r.x, mid_y, KeyModifiers::SHIFT);
    let mid = f.app.code.top;
    assert!(mid > 0 && mid < sb.max_scroll, "Shift+Click must jump partway (got {mid})");
    f.mouse(MouseEventKind::Drag(MouseButton::Left), sb_r.x, sb_r.bottom() - 1, KeyModifiers::SHIFT);
    f.mouse(MouseEventKind::Up(MouseButton::Left), sb_r.x, sb_r.bottom() - 1, KeyModifiers::SHIFT);
    assert_eq!(f.app.code.top, sb.max_scroll, "continuing drag after Shift+Click must reach max_scroll");

    // 5. Stale `ScrollbarId::Markdown { rev }` drag aborts cleanly across file switch.
    let md: String = (0..60).map(|i| format!("## Heading {i}\n\nBody text {i}.\n\n")).collect();
    common::write(&f.root, "docs/stale.md", &md);
    f.app.open_path(&f.root.join("docs/stale.md"), None, false);
    assert!(f.app.is_markdown_preview());
    f.render(W, H);
    let (md_r, md_sb) = find_sb(&f, |id| matches!(id, ScrollbarId::Markdown { .. })).expect("MD scrollbar");
    f.mouse(MouseEventKind::Down(MouseButton::Left), md_r.x, md_r.y + md_sb.thumb_offset, KeyModifiers::NONE);
    f.app.open_path(&main_c, None, false);
    f.mouse(MouseEventKind::Drag(MouseButton::Left), md_r.x, md_r.bottom() - 1, KeyModifiers::NONE);
    f.mouse(MouseEventKind::Up(MouseButton::Left), md_r.x, md_r.bottom() - 1, KeyModifiers::NONE);
    assert_eq!(f.app.code.md_scroll, 0, "stale Markdown rev drag must abort safely");

    // 6. Narrow pane (`inner.width < MIN_SCROLLBAR_WIDTH`) auto-hides the scrollbar.
    f.app.open_path(&f.root.join("lib/long.rs"), None, false);
    f.wait_parsed();
    f.render(8, H); // outer width 8 -> inner width 6 < 8 (MIN_SCROLLBAR_WIDTH)
    assert!(
        find_sb(&f, |id| matches!(id, ScrollbarId::Code { .. })).is_none(),
        "narrow pane (<8 inner cols) must auto-hide scrollbar"
    );
}
