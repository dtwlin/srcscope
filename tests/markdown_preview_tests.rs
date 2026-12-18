//! Integration tests for default Markdown preview, toggle controls, headings outline,
//! rendered-row search, cursor-key hints, Settings persistence, and large-file fallbacks.

mod common;

use std::sync::mpsc;

use crossterm::event::{KeyCode, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use srcscope::config::{Config, parse_tolerant};
use srcscope::tui::app::context_menu::MenuEntry;
use srcscope::tui::app::settings::SettingField;
use srcscope::tui::app::{App, AppEvent, AppOptions, Focus, HitTarget, Overlay, SideTab};
use srcscope::tui::render;
use srcscope::workspace::resolve_target;

fn make_md_app(
    files: &[(&str, &str)],
    open: &str,
    cfg: Config,
    config_path: Option<std::path::PathBuf>,
) -> (tempfile::TempDir, tempfile::TempDir, App, mpsc::Receiver<AppEvent>) {
    let ws = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let root = ws.path().canonicalize().unwrap();
    std::fs::create_dir(root.join(".git")).unwrap();
    for (rel, body) in files {
        common::write(&root, rel, body);
    }
    let target = resolve_target(Some(root.join(open).to_str().unwrap()), &root).unwrap();
    let (tx, rx) = mpsc::channel();
    let app = App::new(
        AppOptions {
            target,
            cfg,
            config_path,
            config_error: None,
            editor: Some("true".into()),
            theme: Some("ansi".into()),
            ai_model: None,
            reindex: false,
            width: 120,
            data_dir: Some(data.path().to_path_buf()),
            no_lsp: true,
            trust_lsp: false,
        },
        tx,
    );
    (ws, data, app, rx)
}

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

fn send_keys(app: &mut App, s: &str) {
    for c in s.chars() {
        app.handle_key(crossterm::event::KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
    }
}

fn send_key(app: &mut App, code: KeyCode) {
    app.handle_key(crossterm::event::KeyEvent::new(code, KeyModifiers::NONE));
}

fn pump_until(app: &mut App, rx: &mpsc::Receiver<AppEvent>, pred: impl Fn(&App) -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        if pred(app) {
            return;
        }
        if let Ok(ev) = rx.recv_timeout(std::time::Duration::from_millis(10)) {
            app.handle_event(ev);
        }
        app.tick();
    }
}

#[test]
fn markdown_opens_in_preview_by_default_and_toggles_via_key_command_badge_and_menu() {
    let mut md = String::from("# Welcome\n\nIntro paragraph.\n\n");
    for i in 0..60 {
        md.push_str(&format!("## Section {i}\n\nBody text for section {i} with **bold** and `code`.\n\n"));
    }
    let (_ws, _data, mut app, _rx) =
        make_md_app(&[("README.md", &md), ("src/main.rs", "fn main() {}\n")], "README.md", Config::default(), None);

    assert!(app.is_markdown_preview(), ".md files must default to preview");
    let frame = draw(&mut app, 120, 30);
    assert!(frame.contains("[MD Preview]"), "title badge missing:\n{frame}");
    assert!(frame.contains("PREVIEW"), "status bar mode missing:\n{frame}");
    assert!(frame.contains("Markdown"), "status bar language label missing:\n{frame}");
    assert!(frame.contains("═══"), "H1 underline missing:\n{frame}");

    // Scroll down in preview, then toggle to Raw via `Space M` and verify reading position is preserved.
    send_keys(&mut app, "25j");
    draw(&mut app, 120, 30);
    assert!(app.code.md_scroll > 0);
    send_keys(&mut app, " M");
    assert!(!app.is_markdown_preview());
    assert!(app.code.cur.line > 5, "raw cursor should reflect preview scroll position, got {}", app.code.cur.line);
    let raw_frame = draw(&mut app, 120, 30);
    assert!(raw_frame.contains("[MD Raw]"), "raw badge missing:\n{raw_frame}");
    assert!(raw_frame.contains("NORMAL"), "raw status mode missing:\n{raw_frame}");

    // Toggle back via `:markdown preview`.
    send_keys(&mut app, ":markdown preview");
    send_key(&mut app, KeyCode::Enter);
    assert!(app.is_markdown_preview());
    draw(&mut app, 120, 30);
    assert!(app.code.md_scroll > 0, "preview scroll should track raw cursor line");

    // Toggle via clicking `[MD Preview]` badge.
    let badge = app
        .hits
        .iter()
        .rev()
        .find(|r| r.target == HitTarget::CodeModeBadge)
        .expect("CodeModeBadge hit region missing")
        .rect;
    app.handle_event(AppEvent::Input(crossterm::event::Event::Mouse(crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
        column: badge.x + 1,
        row: badge.y,
        modifiers: KeyModifiers::NONE,
    })));
    assert!(!app.is_markdown_preview(), "clicking CodeModeBadge should switch to raw");
    draw(&mut app, 120, 30);

    // Right-click in Raw mode offers "Show Markdown preview" and activates it.
    let code_area =
        app.hits.iter().rev().find(|r| matches!(r.target, HitTarget::CodeText { .. })).expect("CodeText region").rect;
    app.handle_event(AppEvent::Input(crossterm::event::Event::Mouse(crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Right),
        column: code_area.x + 6,
        row: code_area.y + 2,
        modifiers: KeyModifiers::NONE,
    })));
    let menu_has_preview = matches!(
        &app.overlay,
        Some(Overlay::ContextMenu(m))
            if m.entries.iter().any(|e| matches!(e, MenuEntry::Item { label, .. } if label.contains("Show Markdown preview")))
    );
    assert!(menu_has_preview, "raw Markdown context menu must offer Show Markdown preview");
    send_key(&mut app, KeyCode::Esc);

    // Opening a `.rs` file stays raw and does not show a Markdown badge.
    let rs_path = app.root.join("src/main.rs");
    app.open_path(&rs_path, None, false);
    assert!(!app.is_markdown_preview());
    let rs_frame = draw(&mut app, 120, 30);
    assert!(!rs_frame.contains("[MD Preview]") && !rs_frame.contains("[MD Raw]"));
}

#[test]
fn cursor_dependent_keys_in_preview_toast_raw_hint_without_flipping_mode() {
    let md = "# Title\n\nSome `symbol_name` in prose.\n";
    let (_ws, _data, mut app, _rx) = make_md_app(&[("doc.md", md)], "doc.md", Config::default(), None);
    draw(&mut app, 100, 24);
    assert!(app.is_markdown_preview());

    for seq in ["yy", "gd", "gr", "K", "*", "gc", "gB", "ge", "v", "V", "gb"] {
        app.toast = None;
        send_keys(&mut app, seq);
        assert!(app.is_markdown_preview(), "key '{seq}' must not auto-switch out of preview");
        let msg = app.toast.as_ref().map(|t| t.text.as_str()).unwrap_or("");
        assert!(msg.contains("switch to raw view (Space M)"), "key '{seq}' should toast raw hint, got: {msg:?}");
    }
}

#[test]
fn rendered_row_search_matches_across_inline_markup_highlights_and_clears() {
    let md = "# Guide\n\nFirst foo **bar** match.\n\nSecond `foo` *bar* match.\n";
    let (_ws, _data, mut app, _rx) = make_md_app(&[("guide.md", md)], "guide.md", Config::default(), None);
    draw(&mut app, 100, 24);

    send_keys(&mut app, "/foo bar");
    send_key(&mut app, KeyCode::Enter);
    assert_eq!(app.search_position(), Some((1, 2)), "expected 2 rendered-row matches across markup");
    let frame1 = draw(&mut app, 100, 24);
    assert!(frame1.contains("[1/2]"), "status bar should show [1/2]:\n{frame1}");

    send_keys(&mut app, "n");
    assert_eq!(app.search_position(), Some((2, 2)));
    let frame2 = draw(&mut app, 100, 24);
    assert!(frame2.contains("[2/2]"), "status bar should show [2/2]:\n{frame2}");

    send_keys(&mut app, ":noh");
    send_key(&mut app, KeyCode::Enter);
    assert_eq!(app.search_position(), None, ":noh must clear rendered search highlight");
}

#[test]
fn oversized_markdown_and_truncated_tail_jump_auto_fallback_to_raw() {
    // 1) File > 1 MiB opens directly in Raw with a toast.
    let huge = "a".repeat(1024 * 1024 + 128);
    let (_ws1, _data1, app1, _rx1) = make_md_app(&[("huge.md", &huge)], "huge.md", Config::default(), None);
    assert!(!app1.is_markdown_preview(), "> 1 MiB markdown must auto-open raw");
    assert!(app1.toast.as_ref().is_some_and(|t| t.text.contains("1 MiB")));

    // 2) File under 1 MiB exceeding 50,000 rendered rows: jumping past the tail switches to Raw.
    let mut long_md = String::with_capacity(55_000 * 9);
    for i in 0..55_000 {
        long_md.push_str(&format!("- L{i:05}\n"));
    }
    let (_ws2, _data2, mut app2, _rx2) = make_md_app(&[("long.md", &long_md)], "long.md", Config::default(), None);
    assert!(app2.is_markdown_preview());
    draw(&mut app2, 100, 24);
    assert!(app2.code.md_cache.is_truncated());

    send_keys(&mut app2, ":54500");
    send_key(&mut app2, KeyCode::Enter);
    let frame = draw(&mut app2, 100, 24);
    assert!(!app2.is_markdown_preview(), "jumping past 50k-row tail must switch to raw");
    assert!(frame.contains("[MD Raw]"), "auto-fallback must render [MD Raw] on the same frame:\n{frame}");
    assert!(app2.toast.as_ref().is_some_and(|t| t.text.contains("switched to raw view")));
}

#[test]
fn headings_outline_picker_and_section_motions_work_in_preview_and_raw() {
    let md = "# Alpha\n\nline 1\n\n## Beta\n\nline 2\n\n## Gamma\n\nline 3\n";
    let (_ws, _data, mut app, rx) = make_md_app(&[("doc.md", md)], "doc.md", Config::default(), None);
    pump_until(&mut app, &rx, |a| a.code.buf.as_ref().is_some_and(|b| a.syntax_for(b).is_some()));
    draw(&mut app, 120, 30);

    // Outline sidebar (`Space t`) displays Markdown headings.
    send_keys(&mut app, " t");
    assert_eq!(app.layout.side_tab, SideTab::Outline);
    let frame = draw(&mut app, 120, 30);
    assert!(frame.contains("Alpha") && frame.contains("Beta") && frame.contains("Gamma"), "outline:\n{frame}");

    // `Space o` outline picker lists Markdown headings too.
    send_keys(&mut app, " o");
    assert!(matches!(app.overlay, Some(Overlay::Picker(_))));
    let picker_frame = draw(&mut app, 120, 30);
    assert!(picker_frame.contains("Gamma"), "Space o picker missing heading:\n{picker_frame}");
    send_key(&mut app, KeyCode::Esc);

    // `]]` jumps across headings in Preview mode, and also in Raw mode.
    app.focus = Focus::Code;
    send_keys(&mut app, "]]");
    draw(&mut app, 120, 30);
    assert!(app.code.cur.line >= 4, "]] should advance to Beta (line 4), got {}", app.code.cur.line);
    send_keys(&mut app, " M");
    assert!(!app.is_markdown_preview());
    send_keys(&mut app, "]]");
    assert_eq!(app.code.cur.line, 8, "]] in raw mode should advance to Gamma (line 8)");
}

#[test]
fn settings_persists_markdown_preview_preference_and_governs_new_files() {
    let cfg_dir = tempfile::tempdir().unwrap();
    let cfg_path = cfg_dir.path().join("config.toml");
    let (_ws, _data, mut app, _rx) =
        make_md_app(&[("a.md", "# A\n"), ("b.md", "# B\n")], "a.md", Config::default(), Some(cfg_path.clone()));
    assert!(app.cfg.ui.markdown_preview);
    assert!(app.is_markdown_preview());

    // Open Settings (`:settings`), navigate to `SettingField::MarkdownPreview`, toggle off, save.
    send_keys(&mut app, ":settings");
    send_key(&mut app, KeyCode::Enter);
    let idx = SettingField::ALL.iter().position(|&f| f == SettingField::MarkdownPreview).unwrap();
    for _ in 0..idx {
        send_key(&mut app, KeyCode::Char('j'));
    }
    send_key(&mut app, KeyCode::Char(' '));
    app.handle_key(crossterm::event::KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));

    assert!(!app.cfg.ui.markdown_preview, "in-memory config must reflect toggled setting");
    let raw_toml = std::fs::read_to_string(&cfg_path).unwrap();
    let (loaded, warns) = parse_tolerant(&raw_toml);
    assert!(warns.is_empty(), "unexpected warnings: {warns:?}");
    assert!(!loaded.ui.markdown_preview, "config.toml must persist markdown_preview = false");

    // Opening another Markdown file now defaults to Raw.
    let b_path = app.root.join("b.md");
    app.open_path(&b_path, None, false);
    assert!(!app.is_markdown_preview(), "new .md files must honor markdown_preview = false");
}

#[test]
fn readme_renders_without_panics_across_extreme_viewports() {
    let readme = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/README.md")).unwrap();
    let (_ws, _data, mut app, _rx) = make_md_app(&[("README.md", &readme)], "README.md", Config::default(), None);
    for (w, h) in [(40, 12), (80, 24), (160, 48)] {
        let out = draw(&mut app, w, h);
        assert!(out.contains("srcscope"), "viewport {w}x{h} missing README title");
    }
}
