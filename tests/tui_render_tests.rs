//! Milestone 5 verification for full theming (8 built-in themes, custom TOML themes,
//! `[ui.theme_overrides]`, xterm-256 contrast guard, `NO_COLOR`, compact 34-col top-right
//! live switcher), right-click context menus (all pane `HitTarget`s, viewport edge
//! clamping, keyboard/mouse dispatch, `Esc`/outside-click dismissal), sticky scope headers,
//! `Space p` sticky preview, and narrow/wide/giant-file rendering frame bounds.

mod common;

use std::collections::HashMap;
use std::ffi::OsString;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEventKind};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::style::Color;
use srcscope::config::{Config, parse_tolerant};
use srcscope::model::HighlightKind;
use srcscope::tui::app::{App, AppEvent, AppOptions, Focus, HitTarget, Overlay, PickerKind, SideTab};
use srcscope::tui::render;
use srcscope::tui::theme::{ColorMode, THEME_NAMES, THEME_PICKER_WIDTH, Theme};
use srcscope::workspace::resolve_target;

fn draw(app: &mut App, w: u16, h: u16) -> String {
    let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
    term.draw(|f| render::draw(f, app)).unwrap();
    let buf = term.backend().buffer().clone();
    let mut out = String::new();
    for y in 0..h {
        for x in 0..w {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

#[test]
fn all_eight_themes_custom_toml_overrides_and_compact_top_right_switcher() {
    assert_eq!(
        THEME_NAMES,
        [
            "ansi",
            "tokyonight",
            "catppuccin-latte",
            "catppuccin-mocha",
            "gruvbox-dark",
            "nord",
            "solarized-light",
            "high-contrast",
        ]
    );

    // Every built-in theme renders cleanly in TrueColor and Ansi256 (strictly 16..=255, fg != bg).
    for name in THEME_NAMES {
        let (tc, note) = Theme::named(name, ColorMode::TrueColor);
        assert!(note.is_none(), "{name}: {note:?}");
        assert_eq!(tc.name, name);
        let (c256, note) = Theme::named(name, ColorMode::Ansi256);
        assert!(note.is_none(), "{name}: {note:?}");
        for s in c256.syntax_styles() {
            if let (Some(fg), Some(bg)) = (s.fg, s.bg.or(c256.base.bg)) {
                assert_ne!(fg, bg, "{name}: 256-color fg == bg");
            }
            for c in [s.fg, s.bg].into_iter().flatten() {
                if let Color::Indexed(i) = c {
                    assert!(i >= 16, "{name}: remappable ANSI-16 index {i}");
                }
            }
        }
    }

    // `NO_COLOR=""` does NOT suppress color; `NO_COLOR="1"` forces Mono.
    let empty_nc = |k: &str| match k {
        "NO_COLOR" => Some(OsString::new()),
        "TERM" => Some(OsString::from("xterm-256color")),
        _ => None,
    };
    assert_eq!(ColorMode::detect_with("auto", &empty_nc), ColorMode::Ansi256);
    let set_nc = |k: &str| match k {
        "NO_COLOR" => Some(OsString::from("1")),
        "COLORTERM" => Some(OsString::from("truecolor")),
        _ => None,
    };
    assert_eq!(ColorMode::detect_with("truecolor", &set_nc), ColorMode::Mono);

    // Tolerant config parses `[ui.theme_overrides]` while skipping bad non-string entries.
    let (cfg, warns) =
        parse_tolerant("[ui]\ntheme = \"nord\"\n[ui.theme_overrides]\nkeyword = \"#ff0088 bold\"\nbad_entry = 123\n");
    assert_eq!(cfg.ui.theme, "nord");
    assert_eq!(cfg.ui.theme_overrides.get("keyword").map(String::as_str), Some("#ff0088 bold"));
    assert_eq!(warns.len(), 1);

    // Custom TOML theme sibling of `--config PATH` + live top-right 34-col switcher.
    let ws = tempfile::tempdir().unwrap();
    let cfg_dir = tempfile::tempdir().unwrap();
    let root = ws.path().canonicalize().unwrap();
    common::write(&root, "Cargo.toml", "[package]\nname = \"demo\"\n");
    common::write(&root, "src/main.rs", "fn main() {}\n");
    let themes_dir = cfg_dir.path().join("themes");
    std::fs::create_dir_all(&themes_dir).unwrap();
    std::fs::write(
        themes_dir.join("midnight.toml"),
        "base = \"catppuccin-mocha\"\n[palette]\nbg = \"#05070a\"\n[syntax]\nfunction = \"#00e5ff\"\n",
    )
    .unwrap();
    let cfg_path = cfg_dir.path().join("config.toml");
    let mut app_cfg = Config::default();
    app_cfg.ui.color_mode = "truecolor".into();
    app_cfg.ui.theme_overrides = HashMap::from([("keyword".into(), "#ff3366".into())]);
    let target = resolve_target(Some(root.join("src/main.rs").to_str().unwrap()), &root).unwrap();
    let (tx, _rx) = mpsc::channel::<AppEvent>();
    let mut app = App::new(
        AppOptions {
            target,
            cfg: app_cfg,
            config_path: Some(cfg_path),
            config_error: None,
            editor: Some("true".into()),
            theme: Some("midnight".into()),
            ai_model: None,
            reindex: false,
            width: 140,
            data_dir: Some(cfg_dir.path().join("data")),
            no_lsp: true,
            trust_lsp: false,
        },
        tx,
    );
    assert_eq!(app.theme.name, "midnight");
    assert_eq!(app.theme.base.bg, Some(Color::Rgb(0x05, 0x07, 0x0a)));
    assert_eq!(app.theme.syntax(HighlightKind::Function).fg, Some(Color::Rgb(0x00, 0xe5, 0xff)));
    assert_eq!(app.theme.syntax(HighlightKind::Keyword).fg, Some(Color::Rgb(0xff, 0x33, 0x66)));

    // Open live theme switcher via `Space T`: verify compact 34-col top-right popup and `Esc` revert.
    let gen0 = app.theme_gen;
    app.handle_key(crossterm::event::KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
    app.handle_key(crossterm::event::KeyEvent::new(KeyCode::Char('T'), KeyModifiers::NONE));
    assert!(matches!(&app.overlay, Some(Overlay::Picker(p)) if p.kind == PickerKind::Themes));
    let _ = draw(&mut app, 140, 36);
    let frame = app.hits.iter().rev().find(|r| r.target == HitTarget::PickerFrame).unwrap().rect;
    assert_eq!(frame.width, THEME_PICKER_WIDTH);
    assert!(frame.x >= 100, "theme picker should anchor top-right, got x={}", frame.x);
    assert!(frame.y <= 2);

    // Move to preview `tokyonight`, then `Esc` restores `midnight`.
    app.handle_key(crossterm::event::KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(app.theme.name, "tokyonight");
    assert!(app.theme_gen > gen0);
    app.handle_key(crossterm::event::KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(app.theme.name, "midnight");
    app.shutdown();
}

#[test]
fn right_click_context_menus_cover_all_panes_and_clamp_to_edges() {
    let mut f = common::fixture("src/main.c");
    f.app.layout.ai = true;
    f.app.layout.sidebar = true;
    let _ = f.render(160, 40);

    // 1. Code pane (normal) -> right-click moves cursor and shows "Go to definition".
    let (cx, cy) = f.code_cell(4, 15); // on `helper`
    f.right_click(cx, cy);
    assert!(matches!(&f.app.overlay, Some(Overlay::ContextMenu(m)) if m.title == "Code"));
    let screen = f.render(160, 40);
    assert!(screen.contains("Go to definition"), "{screen}");
    // Left-click "Go to definition" (first row of ContextMenuList).
    let (list_rect, _) = f.region(|t| matches!(t, HitTarget::ContextMenuList { .. }));
    f.click(list_rect.x + 1, list_rect.y);
    assert!(f.app.overlay.is_none());
    assert_eq!(f.current_file(), "src/util.c");

    // 2. Active visual selection -> right-click inside preserves selection and shows "Selection".
    f.ctrl('o');
    assert_eq!(f.current_file(), "src/main.c");
    let _ = f.render(160, 40);
    f.keys("5G0V");
    assert!(f.app.code.visual.is_some());
    let (sx, sy) = f.code_cell(4, 6);
    f.right_click(sx, sy);
    assert!(f.app.code.visual.is_some(), "right-click inside selection must keep it");
    assert!(matches!(&f.app.overlay, Some(Overlay::ContextMenu(m)) if m.title == "Selection"));
    // Activate "Copy selection" via Enter.
    f.key(KeyCode::Enter);
    assert!(f.app.clipboard_request.as_deref().is_some_and(|s| s.contains("helper(2)")));

    // 3. Sidebar (Files) -> "Files" menu; keyboard navigation + "Switch to Outline".
    let (side_rect, _) = f.region(|t| matches!(t, HitTarget::SidebarList { .. }));
    f.right_click(side_rect.x + 1, side_rect.y);
    assert!(matches!(&f.app.overlay, Some(Overlay::ContextMenu(m)) if m.title == "Files"));
    // Step down 2 items (skipping separator) to "Switch to Outline".
    f.key(KeyCode::Down);
    f.key(KeyCode::Down);
    f.key(KeyCode::Enter);
    assert_eq!(f.app.layout.side_tab, SideTab::Outline);

    // 4. AI panel -> "AI Panel" menu; clicking near bottom-right corner clamps inside viewport.
    let (ai_rect, _) = f.region(|t| matches!(t, HitTarget::AiBody { .. } | HitTarget::AiFrame));
    f.right_click(ai_rect.x + ai_rect.width - 1, ai_rect.y + ai_rect.height - 1);
    assert!(matches!(&f.app.overlay, Some(Overlay::ContextMenu(m)) if m.title == "AI Panel"));
    let _ = f.render(160, 40);
    let (menu_rect, _) = f.region(|t| matches!(t, HitTarget::ContextMenuFrame));
    assert!(menu_rect.x + menu_rect.width <= 160);
    assert!(menu_rect.y + menu_rect.height < 40, "must stay above status line");
    // Clicking outside dismisses the context menu.
    f.click(menu_rect.x.saturating_sub(2), menu_rect.y.saturating_sub(2));
    assert!(f.app.overlay.is_none());

    // 5. Drawer (References) -> open via `gr`, right-click shows "References", `Esc` dismisses.
    f.app.layout.ai = false;
    f.app.focus = Focus::Code;
    f.keys("5G0www");
    f.keys("gr");
    assert!(f.pump(|a| !a.drawer.refs.busy, 10));
    let _ = f.render(160, 40);
    let (dr_rect, _) = f.region(|t| matches!(t, HitTarget::DrawerFrame));
    f.right_click(dr_rect.x + 2, dr_rect.y + 1);
    assert!(matches!(&f.app.overlay, Some(Overlay::ContextMenu(m)) if m.title == "References"));
    f.key(KeyCode::Esc);
    assert!(f.app.overlay.is_none());

    // 6. Right-click while a context menu is already open repositions to the new target.
    f.right_click(dr_rect.x + 2, dr_rect.y + 1);
    let _ = f.render(160, 40);
    let (cx2, cy2) = f.code_cell(2, 5);
    f.mouse(MouseEventKind::Down(MouseButton::Right), cx2, cy2, KeyModifiers::NONE);
    assert!(matches!(&f.app.overlay, Some(Overlay::ContextMenu(m)) if m.title == "Code"));
    f.app.shutdown();
}

#[test]
fn context_menu_hover_moves_highlight_skips_separators_and_toggles_hover_mode() {
    use srcscope::tui::app::MenuEntry;

    let mut f = common::fixture("src/main.c");
    let _ = f.render(160, 40);

    // Outside context menus, hover tracking is off and plain motion is ignored without redrawing.
    assert!(!f.app.wants_mouse_hover());
    f.app.dirty = false;
    f.mouse(MouseEventKind::Moved, 10, 5, KeyModifiers::NONE);
    assert!(!f.app.dirty, "plain motion outside context menu must not dirty the frame");

    // Opening a right-click context menu enables pointer-hover tracking.
    let (cx, cy) = f.code_cell(4, 15);
    f.right_click(cx, cy);
    assert!(f.app.wants_mouse_hover(), "open context menu must request pointer hover tracking");
    let _ = f.render(160, 40);
    let (list_rect, _) = f.region(|t| matches!(t, HitTarget::ContextMenuList { .. }));
    let (menu_rect, _) = f.region(|t| matches!(t, HitTarget::ContextMenuFrame));

    // Find a valid item row past index 0 and a separator row in the Code menu.
    let (target_idx, sep_idx) = match &f.app.overlay {
        Some(Overlay::ContextMenu(m)) => {
            assert_eq!(m.sel, 0);
            let sep = m.entries.iter().position(|e| matches!(e, MenuEntry::Separator)).expect("separator in Code menu");
            let item_after_sep = m
                .entries
                .iter()
                .enumerate()
                .skip(sep + 1)
                .find_map(|(i, e)| matches!(e, MenuEntry::Item { .. }).then_some(i))
                .expect("item after separator");
            (item_after_sep, sep)
        }
        _ => panic!("expected Code context menu"),
    };

    // Hovering over `target_idx` moves the highlight and marks dirty.
    f.app.dirty = false;
    f.mouse(MouseEventKind::Moved, list_rect.x + 2, list_rect.y + target_idx as u16, KeyModifiers::NONE);
    assert!(f.app.dirty, "hovering a new menu item must mark dirty");
    assert!(matches!(&f.app.overlay, Some(Overlay::ContextMenu(m)) if m.sel == target_idx));

    // Hovering horizontally on the same row must NOT trigger redundant redraws.
    f.app.dirty = false;
    f.mouse(MouseEventKind::Moved, list_rect.x + 5, list_rect.y + target_idx as u16, KeyModifiers::NONE);
    assert!(!f.app.dirty, "moving within the same hovered row must not dirty");

    // Hovering over a separator keeps the previous valid selection intact.
    f.app.dirty = false;
    f.mouse(MouseEventKind::Moved, list_rect.x + 2, list_rect.y + sep_idx as u16, KeyModifiers::NONE);
    assert!(!f.app.dirty);
    assert!(matches!(&f.app.overlay, Some(Overlay::ContextMenu(m)) if m.sel == target_idx));

    // Hovering on the menu border or outside keeps the menu open and selection intact.
    f.app.dirty = false;
    f.mouse(MouseEventKind::Moved, menu_rect.x, menu_rect.y, KeyModifiers::NONE);
    f.mouse(MouseEventKind::Moved, menu_rect.x.saturating_sub(2), menu_rect.y.saturating_sub(2), KeyModifiers::NONE);
    assert!(!f.app.dirty);
    assert!(matches!(&f.app.overlay, Some(Overlay::ContextMenu(m)) if m.sel == target_idx));

    // Right-button drag (hold RMB and sweep over menu) also moves the highlight.
    f.mouse(MouseEventKind::Drag(MouseButton::Right), list_rect.x + 2, list_rect.y + 1, KeyModifiers::NONE);
    assert!(matches!(&f.app.overlay, Some(Overlay::ContextMenu(m)) if m.sel == 1));

    // Short terminal (`>= MIN_HEIGHT = 12`) with scrolled context menu: hover maps using `first = menu.scroll`.
    let _ = f.render(160, 12);
    f.key(KeyCode::Char('G')); // jump selection to last item so menu scrolls down (`scroll > 0`)
    let _ = f.render(160, 12);
    let (short_list, first_scrolled) = match f.region(|t| matches!(t, HitTarget::ContextMenuList { depth: 0, .. })) {
        (rect, HitTarget::ContextMenuList { first, .. }) => (rect, first),
        _ => unreachable!(),
    };
    assert!(first_scrolled > 0, "short viewport must scroll the Code context menu");
    let visible_item_offset = match &f.app.overlay {
        Some(Overlay::ContextMenu(m)) => (0..short_list.height as usize)
            .find(|&row| {
                let idx = first_scrolled + row;
                idx != m.sel && matches!(m.entries.get(idx), Some(MenuEntry::Item { .. }))
            })
            .expect("another visible item in scrolled menu"),
        _ => unreachable!(),
    };
    f.mouse(MouseEventKind::Moved, short_list.x + 2, short_list.y + visible_item_offset as u16, KeyModifiers::NONE);
    assert!(matches!(
        &f.app.overlay,
        Some(Overlay::ContextMenu(m)) if m.sel == first_scrolled + visible_item_offset
    ));

    // Dismissing the menu turns hover tracking back off and ignores subsequent motion.
    f.key(KeyCode::Esc);
    assert!(f.app.overlay.is_none());
    assert!(!f.app.wants_mouse_hover(), "closing context menu must disable hover tracking");
    f.app.dirty = false;
    f.mouse(MouseEventKind::Moved, list_rect.x + 2, list_rect.y + 1, KeyModifiers::NONE);
    assert!(!f.app.dirty);
    f.app.shutdown();
}

#[test]
fn sticky_headers_preview_and_viewport_sizes_including_giant_and_minified_files() {
    let mut f = common::fixture("lib/long.rs");
    f.wait_parsed();
    f.keys("40G");
    // Tall viewport: sticky scope header pins `fn long_function`.
    let tall = f.render(120, 30);
    assert!(tall.contains("fn long_function"), "sticky header missing on tall viewport");
    // Very short viewport (code height < 14): sticky scope header auto-hides.
    f.app.code.top = 35;
    let short = f.render(80, 12);
    assert!(!short.contains("fn long_function"), "sticky header should auto-hide below 14 rows");

    // `Space p` Sticky Context Preview does not alter the jump stack.
    f.keys("gg");
    let before_jumps = f.app.jumps.depth();
    f.keys(" p");
    assert!(f.app.layout.preview);
    f.settle();
    assert_eq!(f.app.jumps.depth(), before_jumps);
    f.keys(" p");
    f.app.shutdown();

    // 200k-line file and 500 KB single-line file render quickly at 40x12, 80x24, 160x48.
    let ws = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let root = ws.path().canonicalize().unwrap();
    std::fs::create_dir(root.join(".git")).unwrap();
    let mut big = String::with_capacity(200_000 * 16);
    for i in 0..200_000 {
        big.push_str(&format!("let v_{i} = {i};\n"));
    }
    let mini = "const x = 1; ".repeat(40_000);
    common::write(&root, "big.rs", &big);
    common::write(&root, "mini.js", &mini);

    for rel in ["big.rs", "mini.js"] {
        let target = resolve_target(Some(root.join(rel).to_str().unwrap()), &root).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(
            AppOptions {
                target,
                cfg: Config::default(),
                config_path: None,
                config_error: None,
                editor: Some("true".into()),
                theme: Some("tokyonight".into()),
                ai_model: None,
                reindex: false,
                width: 160,
                data_dir: Some(data.path().join(rel)),
                no_lsp: true,
                trust_lsp: false,
            },
            tx,
        );
        for (w, h) in [(40, 12), (80, 24), (160, 48)] {
            let t0 = Instant::now();
            let _ = draw(&mut app, w, h);
            let elapsed = t0.elapsed();
            let limit = Duration::from_millis(if cfg!(debug_assertions) { 1000 } else { 150 });
            assert!(elapsed < limit, "{rel} at {w}x{h} took {elapsed:?} (limit {limit:?})");
        }
        app.shutdown();
    }
}

#[test]
fn custom_theme_override_with_multibyte_hash_color_does_not_panic() {
    let mut overrides = std::collections::HashMap::new();
    // 3-byte UTF-8 character after `#` used to panic slicing `&hex[0..1]` inside `parse_color`.
    overrides.insert("keyword".into(), "#漢".into());
    overrides.insert("bg".into(), "#日本語".into());
    overrides.insert("string".into(), "fg:#漢 bg:#日本語".into());
    let (theme, warn) = Theme::resolve("ansi", ColorMode::TrueColor, None, &overrides);
    assert!(warn.is_some(), "invalid non-ASCII hex overrides must report warnings");
    let _ = theme.base;
}

#[test]
fn layout_and_picker_survive_extreme_dimensions_without_overflow() {
    let mut f = common::fixture("src/main.c");
    f.wait_parsed();
    f.app.layout.ai = true;
    f.app.layout.sidebar = true;
    f.app.layout.drawer = true;

    // `compute_layout` previously overflowed `u16` on `main.width * 45` (>= 1457) or `work.width * 2` (>= 32768).
    for (w, h) in [(1, 1), (2, 2), (3, 3), (1500, 40), (40_000, 200), (u16::MAX, u16::MAX)] {
        let panes = srcscope::tui::render::compute_layout(ratatui::layout::Rect::new(0, 0, w, h), &f.app);
        assert!(panes.status.height <= h);
    }

    // Open Theme Picker and File Picker and draw at tiny widths (including `width <= 2` where `input.width == 0`).
    f.keys(" T");
    assert!(matches!(f.app.overlay, Some(Overlay::Picker(_))));
    for (w, h) in [(1, 1), (2, 2), (3, 3), (4, 4), (10, 4)] {
        let _ = f.render(w, h);
    }
    f.key(KeyCode::Esc);

    f.keys(" f");
    assert!(matches!(f.app.overlay, Some(Overlay::Picker(_))));
    for (w, h) in [(1, 1), (2, 2), (3, 3), (10, 4)] {
        let _ = f.render(w, h);
    }
    f.key(KeyCode::Esc);
    f.app.shutdown();
}

#[test]
fn context_menu_hit_clearing_hover_edge_cases_and_scroll_clamp() {
    use srcscope::tui::app::MenuEntry;

    let mut f = common::fixture("src/main.c");
    f.app.layout.sidebar = true;
    let _ = f.render(160, 40);

    // 1. Open Code menu: verify ordering (Go to definition first, Add bookmark last),
    // `:mouse off` disables `wants_mouse_hover`, and Left-drag moves highlight.
    let (cx, cy) = f.code_cell(4, 15);
    f.right_click(cx, cy);
    assert!(f.app.wants_mouse_hover());
    match &f.app.overlay {
        Some(Overlay::ContextMenu(m)) => {
            let labels: Vec<&str> = m
                .entries
                .iter()
                .filter_map(|e| match e {
                    MenuEntry::Item { label, .. } => Some(label.as_ref()),
                    _ => None,
                })
                .collect();
            assert_eq!(labels.first().copied(), Some("Go to definition"));
            assert_eq!(labels.last().copied(), Some("Add bookmark"), "Add bookmark should be last: {labels:?}");
        }
        _ => panic!("expected Code context menu"),
    }
    f.app.mouse = false;
    assert!(!f.app.wants_mouse_hover(), ":mouse off must disable hover tracking even while menu is open");
    f.app.mouse = true;
    assert!(f.app.wants_mouse_hover());

    let _ = f.render(160, 40);
    let (code_list_rect, _) = f.region(|t| matches!(t, HitTarget::ContextMenuList { .. }));
    f.mouse(MouseEventKind::Drag(MouseButton::Left), code_list_rect.x + 2, code_list_rect.y + 2, KeyModifiers::NONE);
    assert!(matches!(&f.app.overlay, Some(Overlay::ContextMenu(m)) if m.sel == 2));

    // 2. Rapid right-click replacement in the same event batch (NO render in between):
    // stale ContextMenuFrame / ContextMenuList regions must be purged so Moved cannot
    // corrupt the replacement menu using the old menu's rect.
    let (side_rect, _) = f.region(|t| matches!(t, HitTarget::SidebarList { .. }));
    f.mouse(MouseEventKind::Down(MouseButton::Right), side_rect.x + 1, side_rect.y, KeyModifiers::NONE);
    assert!(matches!(&f.app.overlay, Some(Overlay::ContextMenu(m)) if m.title == "Files" && m.sel == 0));
    assert!(
        !f.app.hits.iter().any(|r| matches!(r.target, HitTarget::ContextMenuFrame | HitTarget::ContextMenuList { .. })),
        "replacing a context menu must clear stale menu hit regions"
    );
    f.mouse(MouseEventKind::Moved, code_list_rect.x + 2, code_list_rect.y + 1, KeyModifiers::NONE);
    assert!(
        matches!(&f.app.overlay, Some(Overlay::ContextMenu(m)) if m.title == "Files" && m.sel == 0),
        "hover over old menu rect before redraw must not mutate replacement menu"
    );

    // 3. Rapid Esc + left-click in the same event batch (NO render in between):
    // stale menu hits are cleared so the click reaches the code pane underneath.
    let _ = f.render(160, 40);
    let (click_x, click_y) = f.code_cell(4, 4);
    f.key(KeyCode::Esc);
    assert!(f.app.overlay.is_none());
    assert!(
        !f.app.hits.iter().any(|r| matches!(r.target, HitTarget::ContextMenuFrame | HitTarget::ContextMenuList { .. })),
        "dismissing a context menu must clear stale menu hit regions"
    );
    f.click(click_x, click_y);
    assert_eq!(f.app.focus, Focus::Code);
    assert_eq!(f.app.code.cur.line, 4);

    // 4. Scroll clamp when a scrolled short terminal grows taller.
    let (cx2, cy2) = f.code_cell(4, 15);
    f.right_click(cx2, cy2);
    let _ = f.render(160, 12);
    f.key(KeyCode::Char('G'));
    let _ = f.render(160, 12);
    assert!(
        matches!(&f.app.overlay, Some(Overlay::ContextMenu(m)) if m.scroll > 0),
        "expected non-zero scroll in short 12-row terminal"
    );
    let _ = f.render(160, 40);
    assert!(
        matches!(&f.app.overlay, Some(Overlay::ContextMenu(m)) if m.scroll == 0),
        "growing viewport taller must clamp menu.scroll to 0"
    );

    // 5. Activating "Open in editor" with detached editor closes menu, clears menu hits,
    // turns wants_mouse_hover() off, and requests detached editor launch.
    f.app.cfg.editor.detached = true;
    let edit_idx = match &f.app.overlay {
        Some(Overlay::ContextMenu(m)) => m
            .entries
            .iter()
            .position(|e| matches!(e, MenuEntry::Item { label, .. } if label == "Open in editor"))
            .expect("Open in editor menu item"),
        _ => unreachable!(),
    };
    if let Some(Overlay::ContextMenu(m)) = &mut f.app.overlay {
        m.sel = edit_idx;
    }
    f.key(KeyCode::Enter);
    assert!(f.app.overlay.is_none());
    assert!(!f.app.wants_mouse_hover());
    assert!(f.app.editor_request.as_ref().is_some_and(|r| r.cmd.detached));
    assert!(
        !f.app.hits.iter().any(|r| matches!(r.target, HitTarget::ContextMenuFrame | HitTarget::ContextMenuList { .. })),
        "activating a menu item must clear stale menu hit regions"
    );
    f.app.editor_request = None;

    // 6. Hovering a context menu opened over full-screen `Space G` (`prior_canvas.is_some()`),
    // hovering a 1-level submenu (`depth: 1`), and verifying `Close` sits at the bottom of `graph_menu`.
    f.keys("3G0w"); // on `main`
    f.keys("gc");
    assert!(f.pump(|a| a.drawer.call_graph.graph.is_some() && !a.drawer.call_graph.busy, 15));
    f.app.focus = Focus::Code;
    f.keys(" G");
    assert!(matches!(f.app.overlay, Some(Overlay::GraphCanvas(_))));
    let _ = f.render(160, 40);
    f.right_click(40, 12);
    assert!(f.app.wants_mouse_hover());
    match &f.app.overlay {
        Some(Overlay::ContextMenu(m)) => {
            assert!(m.prior_canvas.is_some());
            assert_eq!(m.title, "Call Graph");
            let last_label = m.entries.iter().rev().find_map(|e| match e {
                MenuEntry::Item { label, .. } => Some(label.as_ref()),
                _ => None,
            });
            assert_eq!(last_label, Some("Close"), "Close must be last in graph_menu");
        }
        _ => panic!("expected Call Graph context menu over Space G"),
    }
    let _ = f.render(160, 40);
    let (g_list, _) = f.region(|t| matches!(t, HitTarget::ContextMenuList { depth: 0, .. }));
    f.mouse(MouseEventKind::Moved, g_list.x + 2, g_list.y + 1, KeyModifiers::NONE);
    assert!(matches!(&f.app.overlay, Some(Overlay::ContextMenu(m)) if m.sel == 1));
    // Open `Copy as` submenu and verify hover moves selection in depth-1 submenu too.
    let copy_idx = match &f.app.overlay {
        Some(Overlay::ContextMenu(m)) => {
            m.entries.iter().position(|e| matches!(e, MenuEntry::Submenu { label, .. } if label == "Copy as")).unwrap()
        }
        _ => unreachable!(),
    };
    if let Some(Overlay::ContextMenu(m)) = &mut f.app.overlay {
        m.sel = copy_idx;
    }
    f.key(KeyCode::Right);
    let _ = f.render(160, 40);
    let (sub_list, _) = f.region(|t| matches!(t, HitTarget::ContextMenuList { depth: 1, .. }));
    f.mouse(MouseEventKind::Moved, sub_list.x + 2, sub_list.y + 2, KeyModifiers::NONE);
    assert!(
        matches!(&f.app.overlay, Some(Overlay::ContextMenu(m)) if m.sub.as_ref().is_some_and(|s| s.sel == 2)),
        "hovering depth-1 submenu row must update sub.sel"
    );
    f.key(KeyCode::Esc); // close submenu
    f.key(KeyCode::Esc); // close root menu -> back to GraphCanvas
    assert!(matches!(f.app.overlay, Some(Overlay::GraphCanvas(_))));
    assert!(!f.app.wants_mouse_hover());
    f.key(KeyCode::Esc);
    f.app.shutdown();
}

#[test]
fn space_g_markdown_preview_guard_blocks_empty_graph_launch() {
    let ws = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let root = ws.path().canonicalize().unwrap();
    std::fs::create_dir(root.join(".git")).unwrap();
    common::write(&root, "README.md", "# Title\n\nSome prose.\n");

    let target = resolve_target(Some(root.join("README.md").to_str().unwrap()), &root).unwrap();
    let (tx, rx) = mpsc::channel();
    let mut app = App::new(
        AppOptions {
            target,
            cfg: Config::default(),
            config_path: None,
            config_error: None,
            editor: Some("true".into()),
            theme: Some("tokyonight".into()),
            ai_model: None,
            reindex: false,
            width: 120,
            data_dir: Some(data.path().to_path_buf()),
            no_lsp: true,
            trust_lsp: false,
        },
        tx,
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    while !common::index_done(&app) && Instant::now() < deadline {
        if let Ok(ev) = rx.recv_timeout(Duration::from_millis(10)) {
            app.handle_event(ev);
        }
    }
    assert!(app.is_markdown_preview());
    app.handle_key(crossterm::event::KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
    app.handle_key(crossterm::event::KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE));
    assert!(app.overlay.is_none(), "Space G with no graph in Markdown preview must not open empty canvas");
    assert!(
        app.toast.as_ref().is_some_and(|t| t.text.contains("raw view")),
        "expected raw view toast, got: {:?}",
        app.toast.as_ref().map(|t| &t.text)
    );
    assert!(!app.drawer.call_graph.busy && app.drawer.call_graph.graph.is_none());
    app.shutdown();
}

#[test]
fn hit_preview_wide_cjk_right_edge_clip_narrow_status_and_binary_preview() {
    let mut f = common::fixture("src/main.c");
    f.wait_parsed();

    // 1. `draw_hit_preview` renders selected grep/ref result preview when drawer + preview are open at width >= 100,
    //    and clicking `HitPreview` jumps to the hit and focuses Code.
    f.keys("5G");
    f.app.code.cur.col = 14; // `helper`
    f.keys("gr");
    assert!(f.pump(|a| !a.drawer.refs.busy && !a.drawer.refs.view.is_empty(), 10));
    f.app.layout.preview = true;
    let screen = f.render(160, 40);
    let (hp_r, _) = f.region(|t| *t == HitTarget::HitPreview);
    assert!(hp_r.width > 10 && hp_r.height > 3);
    assert!(screen.contains("helper"), "HitPreview must render preview context");
    // Right-click on HitPreview opens Preview context menu.
    f.right_click(hp_r.x + 2, hp_r.y + 1);
    assert!(matches!(&f.app.overlay, Some(Overlay::ContextMenu(m)) if m.title == "Preview"));
    f.key(KeyCode::Esc);
    // Left-click on HitPreview opens selected hit and focuses Code.
    f.click(hp_r.x + 2, hp_r.y + 1);
    assert_eq!(f.app.focus, Focus::Code);
    f.app.layout.drawer = false;
    f.app.layout.preview = false;

    // 2. Right-edge wide CJK glyph clip in `styled_line` (`visible < w` branch at narrow widths)
    //    and narrow status bar truncation at 20x12 and 40x12.
    common::write(&f.root, "src/cjk_clip.c", "/* a日本語漢字テスト日本語漢字 */\nint x = 1;\n");
    f.app.open_path(&f.root.join("src/cjk_clip.c"), None, false);
    f.wait_parsed();
    for w in [20u16, 21, 22, 23, 24, 40] {
        let out = f.render(w, 12);
        assert_eq!(out.lines().count(), 12, "render at width {w} must keep exact row count");
    }

    // 3. Binary file rendering in both Code pane and Picker preview.
    std::fs::write(f.root.join("src/blob.bin"), b"\x00\x01\x02binary\x00data\xff").unwrap();
    f.app.open_path(&f.root.join("src/blob.bin"), None, false);
    let bin_screen = f.render(100, 24);
    assert!(bin_screen.contains("binary") || bin_screen.contains("Binary"), "binary notice missing:\n{bin_screen}");
    f.keys(" f");
    f.keys("blob.bin");
    assert!(f.pump(|a| matches!(&a.overlay, Some(Overlay::Picker(p)) if !p.busy), 10));
    let _ = f.render(120, 24);
    f.key(KeyCode::Esc);
    f.app.shutdown();
}
