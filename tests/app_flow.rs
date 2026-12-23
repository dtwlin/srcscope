//! End-to-end tests of the application state machine and rendering (headless).

mod common;

use std::time::{Duration, Instant};

use crossterm::event::KeyCode;

use common::{fixture, index_done, write};
use srcscope::tui::app::{Focus, Overlay};

#[test]
fn renders_at_supported_sizes_without_panicking() {
    let mut f = fixture("src/main.c");
    f.wait_parsed();
    let small = f.render(39, 11);
    assert!(small.contains("Terminal too small"));
    for (w, h) in [(40, 12), (80, 24), (160, 48)] {
        let screen = f.render(w, h);
        assert!(screen.contains("NORMAL"), "{w}x{h}:\n{screen}");
        if w >= 80 {
            assert!(screen.contains("src/main.c"), "{w}x{h}:\n{screen}");
            assert!(screen.contains("int main(void)"), "{w}x{h}:\n{screen}");
        }
    }
}

#[test]
fn search_motions_and_visual_yank() {
    let mut f = fixture("src/main.c");
    f.key(KeyCode::Char('/'));
    f.keys("total");
    f.key(KeyCode::Enter);
    assert_eq!((f.app.code.cur.line, f.app.code.cur.col), (3, 8));
    f.keys("n");
    assert_eq!(f.app.code.cur.line, 4);
    assert_eq!(f.app.search_position().map(|p| p.1), Some(3));
    f.key(KeyCode::Esc);
    assert!(f.app.search_position().is_none());
    f.keys("ggVjy");
    let copied = f.app.clipboard_request.take().unwrap();
    assert_eq!(copied, "#include \"util.h\"\n\n");
    f.keys("5G");
    assert_eq!(f.app.code.cur.line, 4);
    f.ctrl('o');
    assert_eq!(f.app.code.cur.line, 0);
}

#[test]
fn file_picker_and_help_overlay() {
    let mut f = fixture("src/main.c");
    f.key(KeyCode::Char(' '));
    f.key(KeyCode::Char('f'));
    assert!(matches!(f.app.overlay, Some(Overlay::Picker(_))));
    f.keys("utilc");
    assert!(f.pump(|a| matches!(&a.overlay, Some(Overlay::Picker(p)) if !p.busy && !p.items.is_empty()), 10));
    let screen = f.render(160, 48);
    assert!(screen.contains("src/util.c"), "{screen}");
    f.key(KeyCode::Enter);
    assert_eq!(f.current_file(), "src/util.c");

    f.key(KeyCode::F(1));
    assert!(f.render(120, 40).contains("Key bindings"));
    f.key(KeyCode::Esc);
    assert!(f.app.overlay.is_none());

    // which-key appears after a prefix key and the delay.
    f.keys("g");
    std::thread::sleep(Duration::from_millis(200));
    f.app.tick();
    let screen = f.render(120, 40);
    assert!(screen.contains("go to definition"), "{screen}");
    f.key(KeyCode::Esc);
}

#[test]
fn references_land_in_drawer_without_comment_hits() {
    let mut f = fixture("src/main.c");
    f.keys("5G");
    f.app.code.cur.col = 13; // on `helper`
    f.keys("gr");
    assert_eq!(f.app.focus, Focus::Drawer);
    assert!(f.pump(|a| !a.drawer.refs.busy, 20));
    let refs = &f.app.drawer.refs;
    let files: Vec<String> = refs.view.iter().map(|&i| refs.hits[i].rel_path.to_string()).collect();
    assert!(files.contains(&"src/util.c".to_string()), "{files:?}");
    assert!(files.contains(&"src/util.h".to_string()), "{files:?}");
    assert_eq!(refs.hidden, 1, "the comment mention must be hidden");
    let screen = f.render(160, 48);
    assert!(screen.contains("References"), "{screen}");
    f.key(KeyCode::Char('/'));
    f.keys("util.h");
    f.key(KeyCode::Enter);
    assert_eq!(f.app.drawer.refs.view.len(), 1);
    f.key(KeyCode::Char('q'));
    assert!(!f.app.layout.drawer);
}

#[test]
fn sticky_headers_show_enclosing_scopes() {
    let mut f = fixture("lib/long.rs");
    f.wait_parsed();
    f.keys("40G");
    let screen = f.render(100, 30);
    let content: Vec<&str> = screen.lines().collect();
    assert!(content[2].contains("fn long_function"), "{screen}");
    assert!(content[3].contains("for x in v"), "{screen}");
}

#[test]
fn giant_and_minified_files_render_quickly() {
    let mut f = fixture("src/main.c");
    let mut big = String::with_capacity(2_000_000);
    for i in 0..100_000 {
        big.push_str(&format!("int v{i} = {i};\n"));
    }
    write(&f.root, "gen/big.c", &big);
    write(&f.root, "gen/min.js", &format!("var a=[{}];\n", "1,".repeat(250_000)));
    for rel in ["gen/big.c", "gen/min.js"] {
        let path = f.root.join(rel);
        f.app.open_path(&path, None, false);
        f.wait_parsed();
        f.keys("G");
        let mut worst = Duration::ZERO;
        for _ in 0..5 {
            let t = Instant::now();
            f.render(160, 48);
            worst = worst.max(t.elapsed());
            f.ctrl('u');
        }
        eprintln!("{rel}: worst frame {worst:?}");
        // Generous bound for unoptimized test builds; release builds are far faster.
        assert!(worst < Duration::from_millis(500), "{rel}: frame took {worst:?}");
    }
    // The cursor far right on a minified line with thousands of highlighted occurrences
    // (search matches and the word under the cursor).
    write(&f.root, "gen/bundle.min.js", &format!("{}\n", "function a(){return 1};".repeat(5_000)));
    f.app.open_path(&f.root.join("gen/bundle.min.js"), None, false);
    f.render(160, 48);
    f.key(KeyCode::Char('/'));
    f.keys("function");
    f.key(KeyCode::Enter);
    f.render(160, 48);
    f.keys("$b");
    let t = Instant::now();
    f.render(160, 48);
    let frame = t.elapsed();
    assert!(frame < Duration::from_millis(500), "minified line at its end: frame took {frame:?}");
}

/// Visual check: `cargo test --test app_flow screenshot_dump -- --ignored --nocapture`.
#[test]
#[ignore]
fn screenshot_dump() {
    let mut f = fixture("src/main.c");
    f.wait_parsed();
    f.app.layout.sidebar = true;
    f.keys("5G");
    f.app.code.cur.col = 13;
    f.keys("gr");
    f.pump(|a| !a.drawer.refs.busy, 20);
    f.key(KeyCode::Esc);
    f.key(KeyCode::Char(' '));
    f.key(KeyCode::Char('p'));
    std::thread::sleep(Duration::from_millis(200));
    f.app.tick();
    println!("{}", f.render(120, 32));
    f.key(KeyCode::Char('K'));
    println!("{}", f.render(120, 32));
}

#[test]
fn goto_definition_prefers_definition_over_prototype() {
    let mut f = fixture("src/main.c");
    f.wait_parsed();
    f.settle();
    f.keys("5G");
    f.app.code.cur.col = 13; // on `helper`
    f.keys("gd");
    assert_eq!(f.current_file(), "src/util.c");
    assert_eq!(f.app.code.cur.line, 2);
    f.ctrl('o');
    assert_eq!(f.current_file(), "src/main.c");
    f.app.code.cur.col = 13;
    f.keys("gD");
    assert_eq!(f.current_file(), "src/util.h");
    f.ctrl('o');
    f.keys("gg");
    f.keys("ga");
    assert_eq!(f.current_file(), "src/main.c", "main.c has no header counterpart");
    f.keys("gf");
    assert_eq!(f.current_file(), "src/util.h");
    f.keys("ga");
    assert_eq!(f.current_file(), "src/util.c");
}

#[test]
fn huge_counts_do_not_freeze_search_or_symbol_motions() {
    let mut f = fixture("src/main.c");
    let mut text = String::new();
    for i in 0..10_000 {
        text.push_str(&format!("int x{i}(void) {{ return {i}; }}\n"));
    }
    write(&f.root, "gen/many.c", &text);
    f.app.open_path(&f.root.join("gen/many.c"), None, false);
    f.wait_parsed();
    f.key(KeyCode::Char('/'));
    f.keys("int");
    f.key(KeyCode::Enter);
    assert_eq!(f.app.search_position().map(|p| p.1), Some(10_000));
    let t = Instant::now();
    f.keys("99999999999n"); // the count saturates at 1,000,000
    assert!(t.elapsed() < Duration::from_secs(1), "n blocked for {:?}", t.elapsed());
    // `/int` from (0,0) lands on match 2 (line 1); 1,000,000 more steps wrap back to it.
    assert_eq!(f.app.code.cur.line, 1);
    f.keys("3N");
    assert_eq!(f.app.code.cur.line, 9_998, "backward steps wrap to the bottom");
    let t = Instant::now();
    f.keys("gg99999999999]]");
    assert!(t.elapsed() < Duration::from_secs(1), "]] blocked for {:?}", t.elapsed());
    assert_eq!(f.app.code.cur.line, 9_999, "]] stops at the last definition");
    f.keys("2[[");
    assert_eq!(f.app.code.cur.line, 9_997);
}

#[test]
fn gd_after_a_search_match_at_a_line_break_does_not_panic() {
    let mut f = fixture("src/main.c");
    write(&f.root, "arch/start.S", "start:\t# caf\u{e9}\n\tjmp start\n");
    f.app.open_path(&f.root.join("arch/start.S"), None, false);
    f.key(KeyCode::Char('/'));
    f.keys("\\s+");
    f.key(KeyCode::Enter);
    for _ in 0..6 {
        let buf = f.app.code.buf.clone().unwrap();
        let line = buf.line(f.app.code.cur.line);
        assert!(f.app.code.cur.col < line.len().max(1), "cursor past the end of {line:?}");
        assert!(line.is_char_boundary(f.app.code.cur.col));
        f.keys("gd");
        f.ctrl('o');
        f.keys("n");
    }
}

#[test]
fn reindex_full_after_deletion_leaves_no_stale_or_duplicate_symbols() {
    let mut f = fixture("src/main.c");
    write(&f.root, "src/extra.c", "int extra_unique_fn(void) { return 7; }\n");
    f.keys(":reindex!");
    f.key(KeyCode::Enter);
    assert!(f.pump(index_done, 20));
    assert_eq!(f.app.arena.lookup("extra_unique_fn").len(), 1);

    // Delete the highest-id file (`extra.c`) and a middle file (`util.c`), then `:reindex!`.
    std::fs::remove_file(f.root.join("src/extra.c")).unwrap();
    std::fs::remove_file(f.root.join("src/util.c")).unwrap();
    f.keys(":reindex!");
    f.key(KeyCode::Enter);
    assert!(f.pump(index_done, 20), "full reindex did not complete");
    assert!(f.app.arena.lookup("extra_unique_fn").is_empty(), "deleted file symbol survived :reindex!");
    assert_eq!(f.app.arena.lookup("helper").len(), 1, "only util.h declaration should remain");
    assert_eq!(f.app.arena.lookup("main").len(), 1, "live symbol must not be duplicated");
    assert_eq!(f.app.arena.file_id("src/extra.c"), None);
    assert_eq!(f.app.arena.file_id("src/util.c"), None);
}

#[test]
fn far_right_on_a_long_line_stays_responsive() {
    let mut f = fixture("src/main.c");
    let big = format!("{}\n", "var x=1;".repeat(1_000_000)); // 8 MiB single line
    write(&f.root, "gen/wide.js", &big);
    f.app.open_path(&f.root.join("gen/wide.js"), None, false);
    f.render(160, 40);
    f.keys("$");
    f.render(160, 40); // warms LineIndex once
    let mut worst = Duration::ZERO;
    for _ in 0..5 {
        let t = Instant::now();
        f.keys("h");
        f.render(160, 40);
        worst = worst.max(t.elapsed());
    }
    assert!(worst < Duration::from_millis(250), "long-line step+frame stalled for {worst:?}");
}

#[test]
fn opening_a_deeply_nested_file_does_not_freeze_the_ui() {
    let mut f = fixture("src/main.c");
    write(&f.root, ".gitignore", "ignored_dir/\n*.ign\n");
    write(&f.root, "ignored_dir/secret.c", "int x;\n");
    // Deep nesting with short names: macOS limits paths to 1,024 bytes (PATH_MAX), and the
    // canonical temp root on CI runners is already about 70 bytes long.
    let rel = "d/".repeat(220);
    write(&f.root, &format!("{rel}leaf.c"), "int deep_leaf(void) { return 1; }\n");
    write(&f.root, &format!("{rel}skip.ign"), "ignored\n");
    f.app.layout.sidebar = true;
    let t = Instant::now();
    f.app.open_path(&f.root.join(format!("{rel}leaf.c")), None, false);
    f.app.rebuild_tree();
    let took = t.elapsed();
    assert!(took < Duration::from_secs(2), "deeply nested tree took {took:?}");
    assert!(f.app.tree.rows.iter().any(|r| r.name == "leaf.c"), "leaf missing from file tree");
    assert!(!f.app.tree.rows.iter().any(|r| r.name == "ignored_dir"), ".gitignore dir not filtered");
    assert!(!f.app.tree.rows.iter().any(|r| r.name == "skip.ign"), ".gitignore glob not filtered");
}

#[test]
fn syntax_cache_stays_bounded_when_browsing_many_large_files() {
    let mut f = fixture("src/main.c");
    let body = "int f(int a) { return a + 1; }\n".repeat(5_000); // ~155 KiB (~7.4 MiB est tree each)
    let mut paths = Vec::new();
    for i in 0..20 {
        let rel = format!("many/m{i}.c");
        write(&f.root, &rel, &body);
        paths.push(f.root.join(rel));
    }
    for p in &paths {
        f.app.open_path(p, None, false);
        f.wait_parsed();
    }
    assert!(
        f.app.syntax_bytes() <= 96 * 1024 * 1024,
        "syntax cache exceeded budget: {} bytes ({} entries)",
        f.app.syntax_bytes(),
        f.app.syntax.len()
    );
    assert!(f.app.syntax.len() < 20, "older syntax trees were not evicted: {}", f.app.syntax.len());
    let cur = f.app.code.buf.clone().unwrap();
    assert!(f.app.syntax_for(&cur).is_some(), "active file syntax was evicted");
}

#[test]
fn references_columns_match_buffer_in_bom_file() {
    let mut f = fixture("src/main.c");
    write(&f.root, "src/bom.c", "\u{feff}int bom_sym(void) { return 0; }\nint use_bom(void) { return bom_sym(); }\n");
    f.app.open_path(&f.root.join("src/bom.c"), None, false);
    // Move onto `bom_sym` on line 0 (byte offset 7 after 3-byte BOM + "int ").
    f.app.code.cur.line = 0;
    f.app.code.cur.col = 7;
    f.keys("gr");
    assert!(f.pump(|a| !a.drawer.refs.busy, 20));
    assert_eq!(f.app.drawer.refs.view.len(), 2);
    let first_hit = &f.app.drawer.refs.hits[f.app.drawer.refs.view[0]];
    assert_eq!(first_hit.line, 0);
    assert_eq!(first_hit.col, 7, "UTF-8 BOM must not shift line-0 hit columns");
}

#[test]
fn bash_high_unicode_file_opens_and_parses_safely() {
    let mut f = fixture("src/main.c");
    write(&f.root, "scripts/hostile.sh", "#!/usr/bin/env bash\necho {\u{10ffff}}\necho ok\n");
    f.app.open_path(&f.root.join("scripts/hostile.sh"), None, false);
    f.wait_parsed();
    let screen = f.render(120, 30);
    assert!(screen.contains("echo ok"), "{screen}");
}

#[test]
fn huge_count_word_end_does_not_freeze_on_trailing_whitespace() {
    let mut f = fixture("src/main.c");
    let mut content = String::from("int x = 1;\n");
    for _ in 0..2_000 {
        content.push('\n');
    }
    write(&f.root, "src/trailing.c", &content);
    f.app.open_path(&f.root.join("src/trailing.c"), None, false);
    let t = Instant::now();
    f.keys("999999999e");
    assert!(t.elapsed() < Duration::from_secs(1), "999999999e froze UI thread for {:?}", t.elapsed());
}

#[test]
fn reindex_during_active_index_does_not_demote_sole_process_to_read_only() {
    use crossterm::event::{KeyEvent, KeyModifiers};
    use srcscope::config::Config;
    use srcscope::index::store::{IndexedFile, Store};
    use srcscope::index::walker::Phase;
    use srcscope::model::{EdgeKind, ExtractedCall, ExtractedSymbol, FileExtract, LanguageId, SymbolKind, Visibility};
    use srcscope::nav::buffer::DiskStamp;
    use srcscope::tui::app::{App, AppOptions};
    use srcscope::workspace::resolve_target;
    use std::sync::mpsc;

    let ws = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let root = ws.path().canonicalize().unwrap();
    std::fs::create_dir(root.join(".git")).unwrap();
    write(&root, "a.c", "int alpha(void) { return 1; }\n");

    // Seed an interrupted initial index (300k symbols, no lookup indexes) so loading/finishing
    // would exceed 800ms if cancellation did not interrupt SQLite and join cleanly.
    {
        let store = Store::open_in(&data.path().join("index"), 1).unwrap();
        let mut w = store.writer().unwrap();
        let batch: Vec<IndexedFile> = (0..1000)
            .map(|i| IndexedFile {
                rel_path: format!("d{}/f{i}.c", i % 16),
                lang: LanguageId::C,
                stamp: DiskStamp { mtime_ns: 1, size: 100 },
                line_count: 600,
                extract: FileExtract {
                    symbols: (0..300)
                        .map(|j| ExtractedSymbol {
                            name: format!("sym_{i}_{j}"),
                            qualified_name: format!("sym_{i}_{j}"),
                            kind: SymbolKind::Function,
                            visibility: Visibility::Public,
                            is_declaration: false,
                            owner_type: None,
                            line: j as u32,
                            col: 0,
                            start_line: j as u32,
                            end_line: j as u32,
                            signature: String::new(),
                            parent: None,
                        })
                        .collect(),
                    calls: (0..300)
                        .map(|j| ExtractedCall {
                            callee: format!("callee_{j}"),
                            qualifier: None,
                            line: j as u32,
                            col: 0,
                            kind: EdgeKind::Call,
                            enclosing: Some(j as u32),
                        })
                        .collect(),
                    imports: Vec::new(),
                    type_relations: Vec::new(),
                },
            })
            .collect();
        w.write_batch(&batch).unwrap();
    }

    let target = resolve_target(Some(root.join("a.c").to_str().unwrap()), &root).unwrap();
    let (tx, rx) = mpsc::channel();
    let mut app = App::new(
        AppOptions {
            target,
            cfg: Config::default(),
            config_path: None,
            config_error: None,
            editor: Some("true".into()),
            theme: Some("ansi".into()),
            ai_model: None,
            reindex: false,
            width: 120,
            data_dir: Some(data.path().to_path_buf()),
            no_lsp: false,
            trust_lsp: false,
        },
        tx,
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if matches!(app.index_progress(), Some((Phase::Loading | Phase::Walking, ..))) {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(50));
    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE));
    for c in "reindex!".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
    }
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(
        !app.index_read_only,
        ":reindex! demoted the sole srcscope instance to read-only (toast={:?})",
        app.toast.as_ref().map(|t| &t.text)
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    while !index_done(&app) && Instant::now() < deadline {
        if let Ok(ev) = rx.recv_timeout(Duration::from_millis(10)) {
            app.handle_event(ev);
        }
    }
    // The store is reopened asynchronously, so check the outcome after the restart, too.
    assert!(index_done(&app), "the re-index did not finish");
    assert!(
        !app.index_read_only,
        ":reindex! demoted the sole srcscope instance to read-only (toast={:?})",
        app.toast.as_ref().map(|t| &t.text)
    );
    assert_eq!(app.arena.lookup("alpha").len(), 1);
    assert!(app.arena.lookup("sym_0_0").is_empty(), "wiped symbols must not survive :reindex!");
}

#[test]
fn reindex_recovers_from_corrupted_sqlite_index_db() {
    use srcscope::config::Config;
    use srcscope::tui::app::{App, AppOptions};
    use srcscope::workspace::resolve_target;
    use std::sync::mpsc;

    let ws = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let root = ws.path().canonicalize().unwrap();
    std::fs::create_dir(root.join(".git")).unwrap();
    write(&root, "a.c", "int alpha(void) { return 1; }\n");

    let idx_dir = data.path().join("index");
    std::fs::create_dir_all(&idx_dir).unwrap();
    let db_name =
        format!("index-v{}-{}.db", srcscope::index::store::SCHEMA_VERSION, srcscope::index::store::EXTRACTOR_VERSION);
    std::fs::write(idx_dir.join(db_name), b"corrupted sqlite database bytes").unwrap();

    let target = resolve_target(Some(root.join("a.c").to_str().unwrap()), &root).unwrap();
    let (tx, rx) = mpsc::channel();
    let mut app = App::new(
        AppOptions {
            target,
            cfg: Config::default(),
            config_path: None,
            config_error: None,
            editor: Some("true".into()),
            theme: Some("ansi".into()),
            ai_model: None,
            reindex: true,
            width: 120,
            data_dir: Some(data.path().to_path_buf()),
            no_lsp: false,
            trust_lsp: false,
        },
        tx,
    );
    assert!(
        app.index_progress().is_some(),
        "--reindex failed to wipe corrupted DB: toast={:?}",
        app.toast.as_ref().map(|t| &t.text)
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while !index_done(&app) && Instant::now() < deadline {
        if let Ok(ev) = rx.recv_timeout(Duration::from_millis(10)) {
            app.handle_event(ev);
        }
    }
    assert_eq!(app.arena.lookup("alpha").len(), 1);
}

/// The index service sets its progress flag to Done before the app has handled the queued
/// batches. Waiting must use `index_done`, which also requires the final `Done` event.
#[test]
fn index_done_waits_for_queued_batches_not_just_the_progress_flag() {
    use srcscope::config::Config;
    use srcscope::index::walker::Phase;
    use srcscope::tui::app::{App, AppOptions};
    use srcscope::workspace::resolve_target;

    let ws = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let root = ws.path().canonicalize().unwrap();
    std::fs::create_dir(root.join(".git")).unwrap();
    write(&root, "a.c", "int alpha(void) { return 1; }\n");
    let target = resolve_target(Some(root.join("a.c").to_str().unwrap()), &root).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = App::new(
        AppOptions {
            target,
            cfg: Config::default(),
            config_path: None,
            config_error: None,
            editor: Some("true".into()),
            theme: Some("ansi".into()),
            ai_model: None,
            reindex: false,
            width: 120,
            data_dir: Some(data.path().to_path_buf()),
            no_lsp: false,
            trust_lsp: false,
        },
        tx,
    );
    // The test thread falls behind: the walker finishes before any event is handled.
    let t = Instant::now();
    while !matches!(app.index_progress(), Some((Phase::Done, ..))) && t.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(matches!(app.index_progress(), Some((Phase::Done, ..))), "the walker did not finish");
    assert!(!index_done(&app), "no event handled yet, so indexing is not done for the app");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !index_done(&app) && Instant::now() < deadline {
        if let Ok(ev) = rx.recv_timeout(Duration::from_millis(10)) {
            app.handle_event(ev);
        }
    }
    assert_eq!(app.arena.lookup("alpha").len(), 1);
}

#[test]
fn backward_search_question_and_hash_search_backward() {
    let mut f = fixture("src/main.c");
    // Line 6 is `    return total;` (`total` at col 11); line 4 is `    total += helper(2);`;
    // line 3 is `    int total = 0;`.
    f.keys("7G");
    assert_eq!(f.app.code.cur.line, 6);
    f.key(KeyCode::Char('?'));
    f.keys("total");
    f.key(KeyCode::Enter);
    assert_eq!(f.app.code.cur.line, 4, "?total from line 7 must jump backward to line 5");
    f.keys("n");
    assert_eq!(f.app.code.cur.line, 3, "n in backward search must step backward to line 4");
    f.keys("N");
    assert_eq!(f.app.code.cur.line, 4, "N in backward search must step forward to line 5");

    // `#` pressed mid-word on `total` at line 4 must jump to the previous match (line 3),
    // not re-match the current word on line 4.
    f.app.code.cur.col = 6;
    f.keys("#");
    assert_eq!(f.app.code.cur.line, 3, "# mid-word must jump to previous occurrence");
    assert_eq!(f.app.code.cur.col, 8);

    // Ctrl-c inside the theme picker must restore the original theme just like Esc.
    f.app.color_mode = srcscope::tui::theme::ColorMode::TrueColor;
    f.app.theme = srcscope::tui::theme::Theme::named("ansi", f.app.color_mode).0;
    let before = f.app.theme.name.clone();
    f.keys(" T");
    assert!(matches!(f.app.overlay, Some(Overlay::Picker(_))));
    f.key(KeyCode::Down);
    assert_ne!(f.app.theme.name, before, "theme preview should change when moving selection");
    f.ctrl('c');
    assert!(f.app.overlay.is_none());
    assert_eq!(f.app.theme.name, before, "Ctrl-c in theme picker must restore original theme");
}

/// Path of the picker's selected item.
fn picker_selection(app: &srcscope::tui::app::App) -> Option<std::path::PathBuf> {
    match &app.overlay {
        Some(Overlay::Picker(p)) => p.items.get(p.sel).and_then(|i| i.path.clone()),
        _ => None,
    }
}

fn preview_of(app: &srcscope::tui::app::App, path: &std::path::Path) -> Option<&'static str> {
    use srcscope::tui::app::PreviewFile;
    let pv = app.picker_preview.as_ref().filter(|pv| pv.path == path)?;
    Some(match pv.file {
        PreviewFile::Loading => "loading",
        PreviewFile::Ready(_) => "ready",
        PreviewFile::TooLarge => "too large",
        PreviewFile::Failed(_) => "failed",
    })
}

#[test]
fn picker_preview_loads_off_the_render_path_and_follows_the_selection() {
    use srcscope::tui::app::{AppEvent, PreviewFile};
    let mut f = fixture("src/main.c");
    f.key(KeyCode::Char(' '));
    f.key(KeyCode::Char('f'));
    f.keys("util");
    // `pump` stops right after the results arrive, before the preview load reports back.
    assert!(f.pump(|a| matches!(&a.overlay, Some(Overlay::Picker(p)) if !p.busy && p.items.len() >= 2), 10));
    let first = picker_selection(&f.app).unwrap();
    assert!(f.app.buffers.peek(&first).is_none(), "the previewed file is not in the buffer cache");
    assert_eq!(preview_of(&f.app, &first), Some("loading"));
    let screen = f.render(160, 48);
    assert!(screen.contains("loading…"), "{screen}");
    assert!(f.app.buffers.peek(&first).is_none(), "drawing must not load files");
    assert!(f.pump(|a| preview_of(a, &first) == Some("ready"), 10));
    let text = |p: &std::path::Path| if p.ends_with("util.c") { "return x * 2;" } else { "int helper(int x);" };
    let screen = f.render(160, 48);
    assert!(screen.contains(text(&first)), "{screen}");

    // Moving the selection previews the other file; a late result for the first is ignored.
    f.key(KeyCode::Down);
    let second = picker_selection(&f.app).unwrap();
    assert_ne!(first, second);
    assert_eq!(preview_of(&f.app, &second), Some("loading"));
    f.app.handle_event(AppEvent::PreviewLoaded { path: first.clone(), file: PreviewFile::Failed("stale".into()) });
    assert_eq!(preview_of(&f.app, &second), Some("loading"), "a stale result must not replace the preview");
    assert!(f.pump(|a| preview_of(a, &second) == Some("ready"), 10));
    let screen = f.render(160, 48);
    assert!(screen.contains(text(&second)), "{screen}");
    f.key(KeyCode::Esc);
    assert!(f.app.picker_preview.is_none(), "closing the picker drops the preview");
}

#[test]
fn picker_preview_reports_large_and_unreadable_files() {
    let mut f = fixture("src/main.c");
    write(&f.root, "gen/huge.txt", &"x".repeat((1 << 20) + 1));
    write(&f.root, "gen/gone.txt", "soon deleted\n");
    f.keys(":reindex");
    f.key(KeyCode::Enter);
    assert!(f.pump(|a| !a.index_restarting() && index_done(a), 30), "re-index did not finish");
    let open_on = |f: &mut common::Fixture, query: &str| {
        f.key(KeyCode::Char(' '));
        f.key(KeyCode::Char('f'));
        f.keys(query);
        assert!(f.pump(|a| picker_selection(a).is_some_and(|p| p.ends_with(query)), 10), "{query} not listed");
    };

    open_on(&mut f, "huge.txt");
    let huge = picker_selection(&f.app).unwrap();
    assert!(f.pump(|a| preview_of(a, &huge) == Some("too large"), 10));
    let screen = f.render(160, 48);
    assert!(screen.contains("large file: press Enter to open"), "{screen}");
    f.key(KeyCode::Esc);

    std::fs::remove_file(f.root.join("gen/gone.txt")).unwrap();
    open_on(&mut f, "gone.txt");
    let gone = picker_selection(&f.app).unwrap();
    assert!(f.pump(|a| preview_of(a, &gone) == Some("failed"), 10));
    let screen = f.render(160, 48);
    assert!(screen.contains("cannot read:"), "{screen}");
}

/// The preview pane's debounced load (`tick`) can evict the picker's file from the buffer
/// cache; the picker preview must then load it itself instead of showing "loading…" forever.
#[test]
fn picker_preview_resyncs_after_a_debounced_preview_load() {
    let mut f = fixture("src/main.c");
    f.key(KeyCode::Char(' '));
    f.key(KeyCode::Char('f'));
    f.keys("main.c");
    assert!(f.pump(|a| picker_selection(a).is_some_and(|p| p.ends_with("src/main.c")), 10));
    let main = picker_selection(&f.app).unwrap();
    assert!(f.app.buffers.peek(&main).is_some(), "the open file is cached, so no preview load starts");
    assert_eq!(preview_of(&f.app, &main), None);
    // Simulate the eviction, then let the debounce timer fire.
    f.app.buffers.remove(&main);
    f.app.preview.due = Some(Instant::now());
    f.app.tick();
    assert_eq!(preview_of(&f.app, &main), Some("loading"), "tick must re-sync the picker preview");
    assert!(f.pump(|a| preview_of(a, &main) == Some("ready"), 10));
}

#[test]
fn reindex_runs_off_the_ui_thread_and_queues_repeats() {
    let mut f = fixture("src/main.c");
    f.keys(":reindex");
    f.key(KeyCode::Enter);
    assert!(f.app.index_restarting(), "the old index service must be stopped off the UI thread");
    assert!(f.render(200, 30).contains("restarting index"));
    // Requests made meanwhile merge into one queued restart; a wipe requested by any of them
    // (`:reindex!`) survives a later plain `:reindex`.
    f.keys(":reindex!");
    f.key(KeyCode::Enter);
    assert_eq!(f.app.toast.as_ref().map(|t| t.text.as_str()), Some("re-index queued"));
    f.keys(":reindex");
    f.key(KeyCode::Enter);
    assert!(f.pump(|a| !a.index_restarting() && index_done(a), 30), "queued re-index did not complete");
    // Only a wipe re-parses files that did not change.
    let summary = f.app.index_summary.clone().unwrap_or_default();
    assert!(summary.contains(" 0 unchanged"), "the queued restart must wipe the index: {summary}");
    assert_eq!(f.app.arena.lookup("helper").len(), 2, "prototype and definition after the wipe");
    assert!(!f.app.index_read_only);
}

#[test]
fn cli_binary_eval_subcommand_and_error_exits() {
    let bin = env!("CARGO_BIN_EXE_srcscope");
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::write(root.join("readme.txt"), "plain text only\n").unwrap();
    let cfg = dir.path().join("warn.toml");
    std::fs::write(&cfg, "[ui]\nunknown_key = 1\n").unwrap();

    // Missing target exits non-zero with diagnostic on stderr.
    let bad = std::process::Command::new(bin).arg(root.join("no-such-file.rs")).output().unwrap();
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("cannot open"));

    // Unknown `--lang` fails cleanly before indexing.
    let bad_lang = std::process::Command::new(bin).args(["eval", "--lang", "cobol"]).arg(&root).output().unwrap();
    assert!(!bad_lang.status.success());
    assert!(String::from_utf8_lossy(&bad_lang.stderr).contains("unknown language 'cobol'"));

    // Untrusted workspace fails eval without `--trust-lsp`.
    let untrusted = std::process::Command::new(bin)
        .env("XDG_STATE_HOME", dir.path().join("state"))
        .args(["eval", "--config"])
        .arg(&cfg)
        .arg(&root)
        .output()
        .unwrap();
    assert!(!untrusted.status.success());
    assert!(String::from_utf8_lossy(&untrusted.stderr).contains("untrusted"));

    // Trusted empty-of-LSP-files workspace succeeds in both JSON and text table formats with `--lsp-timeout` clamped.
    let json_out = std::process::Command::new(bin)
        .env("XDG_STATE_HOME", dir.path().join("state"))
        .args(["eval", "--trust-lsp", "--json", "--lsp-timeout", "10", "--config"])
        .arg(&cfg)
        .arg(&root)
        .output()
        .unwrap();
    assert!(json_out.status.success(), "stderr={}", String::from_utf8_lossy(&json_out.stderr));
    let parsed: serde_json::Value = serde_json::from_slice(&json_out.stdout).expect("valid JSON eval report");
    assert_eq!(parsed["languages"].as_array().map(Vec::len), Some(0));
    assert!(String::from_utf8_lossy(&json_out.stderr).contains("warning:"));

    let text_out = std::process::Command::new(bin)
        .env("XDG_STATE_HOME", dir.path().join("state"))
        .args(["eval", "--trust-lsp", "--lang", "rust"])
        .arg(&root)
        .output()
        .unwrap();
    assert!(text_out.status.success(), "stderr={}", String::from_utf8_lossy(&text_out.stderr));
    assert!(String::from_utf8_lossy(&text_out.stdout).contains("No indexable LSP-backed files"));
}
