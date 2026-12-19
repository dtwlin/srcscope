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

#[test]
fn clicking_markdown_links_and_gf_picker_follow_local_targets_and_block_escapes() {
    let index_md = "\
# Home

Open [Guide](docs/guide.md#deep-section) or jump to [Second Notes](#notes-1).

External: [Web](https://example.com/docs), [Mail](mailto:dev@example.com), [File](file:///etc/passwd), [JS](javascript:alert(1)).

Bad: [Up](../../etc/passwd) and [Abs](/etc/passwd) and [Sym](escape.md).

## Notes

first notes body

## Notes

second notes body
";
    let mut guide_md = String::from("# Guide\n\n");
    for i in 0..40 {
        guide_md.push_str(&format!("Filler line {i}.\n\n"));
    }
    guide_md.push_str("## Deep Section\n\nReached deep section!\n");

    let outside = tempfile::tempdir().unwrap();
    let secret = outside.path().join("secret.md");
    std::fs::write(&secret, "# Secret outside workspace\n").unwrap();

    let (_ws, _data, mut app, _rx) = make_md_app(
        &[("README.md", index_md), ("docs/guide.md", &guide_md), ("plain.md", "# No Links Here\n")],
        "README.md",
        Config::default(),
        None,
    );
    #[cfg(unix)]
    std::os::unix::fs::symlink(&secret, app.root.join("escape.md")).unwrap();

    draw(&mut app, 120, 30);

    // 1) Click `#notes-1` (duplicate heading anchor) in the rendered body (accounting for margin_x).
    let (body_rect, margin_x) = app
        .hits
        .iter()
        .rev()
        .find_map(|r| match r.target {
            HitTarget::MarkdownBody { margin_x, .. } => Some((r.rect, margin_x)),
            _ => None,
        })
        .expect("MarkdownBody region");
    let link_row = app
        .code
        .md_cache
        .lines()
        .iter()
        .position(|l| srcscope::tui::markdown::line_plain_text(l).contains("Second Notes"))
        .unwrap();
    let row_plain = srcscope::tui::markdown::line_plain_text(&app.code.md_cache.lines()[link_row]);
    let col = row_plain.find("Second Notes").unwrap() as u16;
    app.handle_event(AppEvent::Input(crossterm::event::Event::Mouse(crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
        column: body_rect.x + margin_x + col + 1,
        row: body_rect.y + link_row as u16,
        modifiers: KeyModifiers::NONE,
    })));
    assert_eq!(app.code.cur.line, 12, "#notes-1 must jump to the second '## Notes' heading (line 12)");
    draw(&mut app, 120, 30);

    // 2) Click `docs/guide.md#deep-section` -> opens `docs/guide.md` scrolled to Deep Section; Ctrl-o returns.
    let guide_col = row_plain.find("Guide").unwrap() as u16;
    app.handle_event(AppEvent::Input(crossterm::event::Event::Mouse(crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
        column: body_rect.x + margin_x + guide_col + 1,
        row: body_rect.y + link_row as u16,
        modifiers: KeyModifiers::NONE,
    })));
    assert!(
        app.code.buf.as_ref().unwrap().path.ends_with("docs/guide.md"),
        "clicking relative link must open docs/guide.md"
    );
    assert!(app.is_markdown_preview());
    draw(&mut app, 120, 30);
    assert!(app.code.md_scroll > 10, "fragment #deep-section must scroll down to heading");

    // Ctrl-o returns to README.md.
    app.handle_key(crossterm::event::KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
    assert!(app.code.buf.as_ref().unwrap().path.ends_with("README.md"));
    draw(&mut app, 120, 30);

    // 3) `gf` opens MarkdownLinks picker; filtering + Enter on external URL toasts only (no navigation).
    send_keys(&mut app, "gf");
    assert!(matches!(
        &app.overlay,
        Some(Overlay::Picker(p)) if p.kind == srcscope::tui::app::PickerKind::MarkdownLinks
    ));
    send_keys(&mut app, "Web");
    send_key(&mut app, KeyCode::Enter);
    assert!(app.code.buf.as_ref().unwrap().path.ends_with("README.md"));
    assert!(
        app.toast.as_ref().is_some_and(|t| t.text.contains("external link:") && t.text.contains("https://example.com")),
        "external link must toast URL without navigating: {:?}",
        app.toast.as_ref().map(|t| &t.text)
    );

    // 4) External schemes (`mailto:`, `file://`, `javascript:`) toast only; traversal & symlink blocked.
    for (filter, expected) in [
        ("Mail", "external link:"),
        ("File", "external link:"),
        ("JS", "external link:"),
        ("Up", "blocked link outside workspace"),
        ("Abs", "blocked link outside workspace"),
    ] {
        app.toast = None;
        send_keys(&mut app, "gf");
        send_keys(&mut app, filter);
        send_key(&mut app, KeyCode::Enter);
        assert!(app.code.buf.as_ref().unwrap().path.ends_with("README.md"), "{filter} must stay on README.md");
        let msg = app.toast.as_ref().map(|t| t.text.as_str()).unwrap_or("");
        assert!(msg.contains(expected), "{filter}: expected {expected:?}, got {msg:?}");
    }

    #[cfg(unix)]
    {
        app.toast = None;
        send_keys(&mut app, "gf");
        send_keys(&mut app, "Sym");
        send_key(&mut app, KeyCode::Enter);
        assert!(app.code.buf.as_ref().unwrap().path.ends_with("README.md"), "external symlink must be blocked");
        let msg = app.toast.as_ref().map(|t| t.text.as_str()).unwrap_or("");
        assert!(msg.contains("blocked link outside workspace"), "symlink toast: {msg:?}");
    }

    // 5) `gf` on a Markdown file with no links toasts cleanly without opening an empty picker.
    let plain_path = app.root.join("plain.md");
    app.open_path(&plain_path, None, false);
    draw(&mut app, 120, 30);
    app.toast = None;
    send_keys(&mut app, "gf");
    assert!(app.overlay.is_none(), "no-link file must not open empty picker");
    assert!(app.toast.as_ref().is_some_and(|t| t.text.contains("no links in this document")));
}

#[test]
fn right_click_markdown_preview_focuses_code_before_copy_path() {
    let (_ws, _data, mut app, _rx) = make_md_app(
        &[("README.md", "# Hello\n\nBody.\n"), ("src/main.rs", "fn main() {}\n")],
        "README.md",
        Config::default(),
        None,
    );
    draw(&mut app, 120, 30);
    // Focus Sidebar and select another entry (`src`).
    app.focus = Focus::Sidebar;
    app.layout.side_tab = SideTab::Files;
    app.tree.sel = 0;

    let body =
        app.hits.iter().rev().find(|r| matches!(r.target, HitTarget::MarkdownBody { .. })).expect("MarkdownBody").rect;
    app.handle_event(AppEvent::Input(crossterm::event::Event::Mouse(crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Right),
        column: body.x + 4,
        row: body.y + 1,
        modifiers: KeyModifiers::NONE,
    })));
    assert_eq!(app.focus, Focus::Code, "right-clicking MarkdownBody must focus Code");

    // Activate "Copy file path" in the context menu.
    let copy_idx = match &app.overlay {
        Some(Overlay::ContextMenu(m)) => {
            m.entries.iter().position(|e| matches!(e, MenuEntry::Item { label, .. } if *label == "Copy file path"))
        }
        _ => None,
    }
    .expect("Copy file path entry");
    if let Some(Overlay::ContextMenu(m)) = &mut app.overlay {
        m.sel = copy_idx;
    }
    send_key(&mut app, KeyCode::Enter);
    assert_eq!(
        app.clipboard_request.take().as_deref(),
        Some("README.md"),
        "Copy file path from Markdown context menu must copy README.md, not Sidebar selection"
    );
}

#[test]
fn raw_mode_never_applies_stale_rendered_search_coordinates() {
    let cfg_dir = tempfile::tempdir().unwrap();
    let cfg_path = cfg_dir.path().join("config.toml");
    let md = "# Title\n\nline with **needle** here\n";
    let (_ws, _data, mut app, _rx) = make_md_app(
        &[("README.md", md), ("other.rs", "fn other() {}\n")],
        "README.md",
        Config::default(),
        Some(cfg_path),
    );
    draw(&mut app, 120, 30);
    // Search in Preview mode -> `rendered_width == Some(...)`.
    send_keys(&mut app, "/needle");
    send_key(&mut app, KeyCode::Enter);
    assert!(app.search.as_ref().is_some_and(|s| s.rendered_width.is_some()));

    // Disable `markdown_preview` in Settings, switch away, and `Ctrl-o` back (same cached `buf.rev`).
    send_keys(&mut app, ":settings");
    send_key(&mut app, KeyCode::Enter);
    let idx = SettingField::ALL.iter().position(|&f| f == SettingField::MarkdownPreview).unwrap();
    for _ in 0..idx {
        send_key(&mut app, KeyCode::Char('j'));
    }
    send_key(&mut app, KeyCode::Char(' '));
    app.handle_key(crossterm::event::KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
    let other = app.root.join("other.rs");
    app.open_path(&other, None, true);
    app.handle_key(crossterm::event::KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));

    assert!(!app.is_markdown_preview(), "reopened README.md should now be Raw");
    // Before draw refreshes search, Raw `search_position()` must never collide with rendered coords.
    app.code.cur = srcscope::tui::view::Cursor::new(
        app.search.as_ref().unwrap().matches[0].0,
        app.search.as_ref().unwrap().matches[0].1,
    );
    assert_eq!(app.search_position(), None, "Raw search_position must ignore rendered_width=Some matches");

    // Drawing in Raw mode refreshes search to Raw coordinates cleanly.
    draw(&mut app, 120, 30);
    let s = app.search.as_ref().unwrap();
    assert!(s.rendered_width.is_none(), "draw_code Raw must refresh search to raw coordinates");
    assert_eq!(s.matches, vec![(2, 12, 18)]);
}

#[test]
fn follow_markdown_link_does_not_apply_fragment_after_failed_or_binary_open() {
    let md = "# Top\n\n[Locked](locked.md#keephere) [Bin](bin.md#missing)\n\n## KeepHere\n\nStay away.\n";
    let (_ws, _data, mut app, _rx) = make_md_app(&[("README.md", md)], "README.md", Config::default(), None);
    std::fs::write(app.root.join("bin.md"), b"\x00\x01\x02binary").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let locked = app.root.join("locked.md");
        std::fs::write(&locked, "# Secret\n").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();

        draw(&mut app, 120, 30);
        send_keys(&mut app, "gf");
        send_keys(&mut app, "Locked");
        send_key(&mut app, KeyCode::Enter);

        // Must stay on README.md, NOT jump to README.md's `#KeepHere`, and keep the open-error toast.
        assert!(app.code.buf.as_ref().unwrap().path.ends_with("README.md"));
        assert_eq!(app.code.cur.line, 0, "failed open_path must not jump inside previous document");
        let msg = app.toast.as_ref().map(|t| t.text.as_str()).unwrap_or("");
        assert!(!msg.contains("heading not found"), "error toast overwritten by fragment check: {msg:?}");

        // Restore permissions so TempDir cleanup succeeds cleanly.
        let _ = std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o600));
    }

    // Binary target with `#missing` must not emit a spurious "heading not found" warning.
    draw(&mut app, 120, 30);
    app.toast = None;
    send_keys(&mut app, "gf");
    send_keys(&mut app, "Bin");
    send_key(&mut app, KeyCode::Enter);
    assert!(app.code.buf.as_ref().unwrap().path.ends_with("bin.md"));
    let msg = app.toast.as_ref().map(|t| t.text.as_str()).unwrap_or("");
    assert!(!msg.contains("heading not found"), "binary .md must not run heading lookup: {msg:?}");
}

#[test]
fn stale_markdown_body_hits_ignored_across_file_switch_reload_resize_and_toggle() {
    let index_md = "[Guide](sub/guide.md)\n";
    let guide_md = "# Guide\n\nArrived!\n";
    let (_ws, _data, mut app, _rx) = make_md_app(
        &[("docs/index.md", index_md), ("docs/sub/guide.md", guide_md)],
        "docs/index.md",
        Config::default(),
        None,
    );
    draw(&mut app, 120, 30);
    let (body_rect, margin_x) = app
        .hits
        .iter()
        .rev()
        .find_map(|r| match r.target {
            HitTarget::MarkdownBody { margin_x, .. } => Some((r.rect, margin_x)),
            _ => None,
        })
        .expect("MarkdownBody region");
    let click_link = crossterm::event::Event::Mouse(crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
        column: body_rect.x + margin_x + 1,
        row: body_rect.y,
        modifiers: KeyModifiers::NONE,
    });

    // 1) Double-click burst without redraw: Click 1 opens `docs/sub/guide.md` & clears md_cache;
    //    Click 2 must NOT re-follow `sub/guide.md` relative to `docs/sub/`.
    app.handle_event(AppEvent::Input(click_link.clone()));
    assert!(app.code.buf.as_ref().unwrap().path.ends_with("docs/sub/guide.md"));
    app.toast = None;
    app.handle_event(AppEvent::Input(click_link.clone()));
    assert!(app.code.buf.as_ref().unwrap().path.ends_with("docs/sub/guide.md"));
    assert!(app.toast.is_none(), "stale second click must not fire toast: {:?}", app.toast.as_ref().map(|t| &t.text));

    // 2) FocusGained reload burst: edit `docs/index.md` on disk removing the link, fire
    //    FocusGained + click before redraw -> stale rev must ignore old link.
    let idx_path = app.root.join("docs/index.md");
    app.open_path(&idx_path, None, false);
    draw(&mut app, 120, 30);
    std::fs::write(&idx_path, "Plain text only — link removed!\n").unwrap();
    app.handle_event(AppEvent::Input(crossterm::event::Event::FocusGained));
    app.handle_event(AppEvent::Input(click_link.clone()));
    assert!(app.code.buf.as_ref().unwrap().path.ends_with("docs/index.md"), "reloaded file must ignore ghost link");

    // 3) Resize + click burst: restore link, render, fire Resize + click before redraw -> ignored.
    std::fs::write(&idx_path, index_md).unwrap();
    app.handle_event(AppEvent::Input(crossterm::event::Event::FocusGained));
    draw(&mut app, 120, 30);
    app.handle_event(AppEvent::Input(crossterm::event::Event::Resize(50, 20)));
    app.handle_event(AppEvent::Input(click_link));
    assert!(app.code.buf.as_ref().unwrap().path.ends_with("docs/index.md"), "post-resize stale click must be ignored");

    // 4) Mode toggle (Preview -> Raw) + wheel burst before redraw scrolls Raw `code.top`, not `md_scroll`.
    let long_md = (0..80).map(|i| format!("Line {i}\n")).collect::<String>();
    std::fs::write(&idx_path, &long_md).unwrap();
    app.handle_event(AppEvent::Input(crossterm::event::Event::FocusGained));
    draw(&mut app, 120, 30);
    send_keys(&mut app, " M");
    assert!(!app.is_markdown_preview());
    let wheel_down = crossterm::event::Event::Mouse(crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::ScrollDown,
        column: body_rect.x + 4,
        row: body_rect.y + 2,
        modifiers: KeyModifiers::NONE,
    });
    app.handle_event(AppEvent::Input(wheel_down));
    assert!(app.code.top > 0, "wheel after Preview->Raw toggle before redraw must scroll raw code.top");
    assert_eq!(app.code.md_scroll, 0, "wheel after Preview->Raw must not mutate md_scroll");
}

#[test]
fn round6_stale_raw_hits_and_drag_blocked_in_preview_and_menus_match_mode() {
    let mut md = String::from("# Intro\n\n[Top](README.md)\n\n");
    for i in 0..80 {
        md.push_str(&format!("Paragraph line {i} with searchable content.\n\n"));
    }
    let (_ws, _data, mut app, _rx) = make_md_app(&[("README.md", &md)], "README.md", Config::default(), None);
    draw(&mut app, 120, 30);

    // Switch to Raw mode and draw so `hits` contains `HitTarget::CodeText`.
    send_keys(&mut app, " M");
    assert!(!app.is_markdown_preview());
    draw(&mut app, 120, 30);
    let code_rect =
        app.hits.iter().rev().find(|r| matches!(r.target, HitTarget::CodeText { .. })).expect("CodeText region").rect;
    let cx = code_rect.x + 8;
    let cy = code_rect.y + 3;

    // Toggle Raw -> Preview WITHOUT redrawing; stale `CodeText` region is still in `app.hits`.
    send_keys(&mut app, " M");
    assert!(app.is_markdown_preview());
    let pending_before = app.code.md_pending_line;

    // 1. Left-click + drag on stale `CodeText` must NOT create a drag or invisible VISUAL selection.
    app.handle_event(AppEvent::Input(crossterm::event::Event::Mouse(crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
        column: cx,
        row: cy,
        modifiers: KeyModifiers::NONE,
    })));
    draw(&mut app, 120, 30);
    app.handle_event(AppEvent::Input(crossterm::event::Event::Mouse(crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::Drag(crossterm::event::MouseButton::Left),
        column: cx + 6,
        row: cy + 2,
        modifiers: KeyModifiers::NONE,
    })));
    assert!(app.code.visual.is_none(), "stale CodeText click/drag must not create VISUAL state in Preview");

    // 2. Back to Raw, redraw, toggle Raw -> Preview without redrawing, test wheel + right-click.
    send_keys(&mut app, " M");
    draw(&mut app, 120, 30);
    let raw_top_before = app.code.top;
    let raw_left_before = app.code.left;
    send_keys(&mut app, " M");
    assert!(app.is_markdown_preview());
    app.handle_event(AppEvent::Input(crossterm::event::Event::Mouse(crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::ScrollDown,
        column: cx,
        row: cy,
        modifiers: KeyModifiers::NONE,
    })));
    app.handle_event(AppEvent::Input(crossterm::event::Event::Mouse(crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::ScrollRight,
        column: cx,
        row: cy,
        modifiers: KeyModifiers::NONE,
    })));
    assert_eq!(app.code.top, raw_top_before, "stale CodeText vertical wheel must not mutate raw code.top in Preview");
    assert_eq!(app.code.left, raw_left_before, "stale CodeText horizontal wheel must not mutate raw code.left");
    assert_eq!(app.code.md_pending_line, pending_before, "stale wheel must not clobber md_pending_line");

    // Right-click stale `CodeText` in Preview must open the "Markdown" menu (not "Code").
    app.handle_event(AppEvent::Input(crossterm::event::Event::Mouse(crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Right),
        column: cx,
        row: cy,
        modifiers: KeyModifiers::NONE,
    })));
    let menu_screen = draw(&mut app, 120, 30);
    assert!(menu_screen.contains("Show raw Markdown"), "expected Markdown menu, got:\n{menu_screen}");
    send_key(&mut app, KeyCode::Esc);

    // 3. Draw in Preview (recording `MarkdownBody`), toggle Preview -> Raw without redrawing,
    //    and right-click stale `MarkdownBody`: must open "Code" menu (not "Workspace").
    draw(&mut app, 120, 30);
    let body_rect = app
        .hits
        .iter()
        .rev()
        .find(|r| matches!(r.target, HitTarget::MarkdownBody { .. }))
        .expect("MarkdownBody region")
        .rect;
    send_keys(&mut app, " M");
    assert!(!app.is_markdown_preview());
    app.handle_event(AppEvent::Input(crossterm::event::Event::Mouse(crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Right),
        column: body_rect.x + 4,
        row: body_rect.y + 2,
        modifiers: KeyModifiers::NONE,
    })));
    let raw_menu = draw(&mut app, 120, 30);
    assert!(raw_menu.contains("Show Markdown preview"), "expected Code menu, got:\n{raw_menu}");
    send_key(&mut app, KeyCode::Esc);

    // 4. Starting a raw drag then opening an overlay must abort the drag on subsequent Drag events.
    draw(&mut app, 120, 30);
    let code_rect =
        app.hits.iter().rev().find(|r| matches!(r.target, HitTarget::CodeText { .. })).expect("CodeText region").rect;
    app.handle_event(AppEvent::Input(crossterm::event::Event::Mouse(crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
        column: code_rect.x + 8,
        row: code_rect.y + 1,
        modifiers: KeyModifiers::NONE,
    })));
    send_key(&mut app, KeyCode::F(1)); // open Help overlay
    app.handle_event(AppEvent::Input(crossterm::event::Event::Mouse(crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::Drag(crossterm::event::MouseButton::Left),
        column: code_rect.x + 15,
        row: code_rect.y + 3,
        modifiers: KeyModifiers::NONE,
    })));
    assert!(app.code.visual.is_none(), "drag behind a modal overlay must be aborted");
}

#[test]
fn round6_pending_line_and_stale_cache_do_not_clobber_search_motions_or_toggle() {
    let mut doc_a = String::from("# Overview\n\nAlpha top marker.\n\n");
    for i in 1..=160 {
        doc_a.push_str(&format!("Section paragraph {i} body text.\n\n"));
    }
    let mut doc_b = String::from("# Second Doc\n\n");
    for i in 1..=160 {
        doc_b.push_str(&format!("Second doc paragraph {i}.\n\n"));
    }
    let (ws, _data, mut app, _rx) = make_md_app(&[("A.md", &doc_a), ("B.md", &doc_b)], "A.md", Config::default(), None);
    draw(&mut app, 120, 30);

    // 1. Set a pending jump to line 150 without redrawing, then search for "Alpha" (line 2).
    send_keys(&mut app, ":150");
    send_key(&mut app, KeyCode::Enter);
    assert!(app.code.md_pending_line.is_some());
    send_keys(&mut app, "/Alpha");
    send_key(&mut app, KeyCode::Enter);
    assert!(app.code.md_pending_line.is_none(), "search_step must clear stale md_pending_line");
    draw(&mut app, 120, 30);
    assert!(app.code.md_scroll < 10, "draw must not snap back to stale line 150; md_scroll={}", app.code.md_scroll);

    // 2. Set a pending jump to line 150 without redrawing, then press `gg`: must stay at top.
    send_keys(&mut app, ":150");
    send_key(&mut app, KeyCode::Enter);
    send_keys(&mut app, "gg");
    assert!(app.code.md_pending_line.is_none(), "gg must clear stale md_pending_line");
    draw(&mut app, 120, 30);
    assert_eq!(app.code.md_scroll, 0, "gg must stay at row 0 after draw");

    // 3. Pending jump to line 150 without redrawing, then toggle Preview -> Raw: must keep ~line 150.
    send_keys(&mut app, ":150");
    send_key(&mut app, KeyCode::Enter);
    send_keys(&mut app, " M");
    assert!(!app.is_markdown_preview());
    assert_eq!(app.code.cur.line, 149, "Preview->Raw must preserve unconsumed md_pending_line");

    // 4. Open B.md (`md_cache` cleared) and immediately press `G` before draw: must scroll to bottom.
    let doc_b_path = ws.path().canonicalize().unwrap().join("B.md");
    assert!(app.open_path(&doc_b_path, None, true));
    assert!(app.is_markdown_preview());
    send_keys(&mut app, "G");
    assert!(app.code.md_scroll > 50, "G before first draw must populate md_cache; md_scroll={}", app.code.md_scroll);
    assert!(app.code.cur.line > 50, "G before first draw must sync cur.line; cur={}", app.code.cur.line);
}

#[test]
fn round6_same_file_reopen_resets_scroll_and_clamps_pending_line() {
    let mut md = String::from("# Top\n\n");
    for i in 1..=120 {
        md.push_str(&format!("Paragraph {i} content.\n\n"));
    }
    md.push_str("[Back to top](README.md)\n");
    let (ws, _data, mut app, _rx) = make_md_app(&[("README.md", &md)], "README.md", Config::default(), None);
    let readme = ws.path().canonicalize().unwrap().join("README.md");
    draw(&mut app, 120, 30);
    send_keys(&mut app, "G");
    draw(&mut app, 120, 30);
    assert!(app.code.md_scroll > 50);
    assert!(app.code.cur.line > 50);

    // Reopening the same file with `at == None` (like `[Back to top](README.md)`) must reset both
    // `cur` and `md_scroll` to 0 and clear any pending line.
    assert!(app.open_path(&readme, None, true));
    assert_eq!(app.code.cur.line, 0);
    assert_eq!(app.code.md_scroll, 0, "same-file reopen with at=None must reset md_scroll to 0");
    assert!(app.code.md_pending_line.is_none());

    // Opening with an out-of-bounds target cursor must store the clamped line in `md_pending_line`.
    let last_line = app.code.buf.as_ref().unwrap().line_count() - 1;
    assert!(app.open_path(&readme, Some(srcscope::tui::view::Cursor::new(999_999, 0)), false));
    assert_eq!(app.code.md_pending_line, Some(last_line), "md_pending_line must be clamped to buf.line_count() - 1");
}
