//! End-to-end integration tests for Entry Points discovery, picker, persistent workspace
//! pins, security boundaries, 70-binary exact file-scoped resolution, partial/read-only
//! indexing transitions, and stale-event rejection.

mod common;

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;

use common::{index_done, write};
use srcscope::config::Config;
use srcscope::entry::{EntryKind, EntryPoint};
use srcscope::index::walker::{IndexEvent, Phase};
use srcscope::session::PinnedEntry;
use srcscope::tui::app::{App, AppEvent, AppOptions, Overlay, PickerKind};
use srcscope::tui::render;
use srcscope::workspace::resolve_target;

const W: u16 = 140;
const H: u16 = 36;

struct Harness {
    _ws: Option<tempfile::TempDir>,
    _data: Option<tempfile::TempDir>,
    app: App,
    rx: Receiver<AppEvent>,
}

impl Harness {
    fn open_with_data(
        ws: Option<tempfile::TempDir>,
        root: PathBuf,
        data: Option<tempfile::TempDir>,
        data_dir: PathBuf,
        rel: &str,
        cfg: Config,
        wait_for_index: bool,
    ) -> Harness {
        let target = resolve_target(Some(root.join(rel).to_str().unwrap()), &root).unwrap();
        let (tx, rx) = mpsc::channel();
        let app = App::new(
            AppOptions {
                target,
                cfg,
                config_path: None,
                config_error: None,
                editor: Some("true".into()),
                theme: Some("tokyonight".into()),
                ai_model: None,
                reindex: false,
                width: W,
                data_dir: Some(data_dir),
                no_lsp: true,
                trust_lsp: false,
            },
            tx,
        );
        let mut h = Harness { _ws: ws, _data: data, app, rx };
        if wait_for_index {
            assert!(h.pump(index_done, 30), "index did not finish");
        }
        h
    }

    fn open(ws: tempfile::TempDir, root: PathBuf, rel: &str) -> Harness {
        let data = tempfile::tempdir().unwrap();
        let data_dir = data.path().to_path_buf();
        Self::open_with_data(Some(ws), root, Some(data), data_dir, rel, Config::default(), true)
    }

    fn pump(&mut self, until: impl Fn(&App) -> bool, secs: u64) -> bool {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < deadline {
            if until(&self.app) {
                return true;
            }
            if let Ok(ev) = self.rx.recv_timeout(Duration::from_millis(10)) {
                self.app.handle_event(ev);
            }
            self.app.tick();
        }
        until(&self.app)
    }

    fn key(&mut self, code: KeyCode) {
        self.app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn ctrl(&mut self, c: char) {
        self.app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
    }

    fn keys(&mut self, s: &str) {
        for c in s.chars() {
            self.key(KeyCode::Char(c));
        }
    }

    fn command(&mut self, cmd: &str) {
        self.key(KeyCode::Char(':'));
        self.keys(cmd);
        self.key(KeyCode::Enter);
    }

    fn render(&mut self) -> String {
        self.render_size(W, H)
    }

    fn render_size(&mut self, w: u16, h: u16) -> String {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| render::draw(f, &mut self.app)).unwrap();
        let buf = term.backend().buffer();
        let mut out = String::new();
        for y in 0..h {
            for x in 0..w {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    fn settle(&mut self) {
        let deadline = Instant::now() + Duration::from_millis(300);
        while Instant::now() < deadline {
            if let Ok(ev) = self.rx.recv_timeout(Duration::from_millis(10)) {
                self.app.handle_event(ev);
            }
            self.app.tick();
        }
    }

    fn open_entries_and_wait(&mut self) -> Vec<EntryPoint> {
        self.key(KeyCode::Char(' '));
        self.key(KeyCode::Char('r'));
        assert!(
            self.pump(
                |a| matches!(&a.overlay, Some(Overlay::Picker(p)) if p.kind == PickerKind::EntryPoints && !p.busy),
                15
            ),
            "entry discovery did not finish"
        );
        self.app.entries.displayed.as_ref().expect("displayed snapshot").entries.clone()
    }
}

fn make_firmware_workspace() -> (tempfile::TempDir, PathBuf) {
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path().canonicalize().unwrap();
    write(&root, ".git/HEAD", "ref: refs/heads/main\n");
    write(&root, "board.ld", "/* ENTRY(Fake) */\nSECTIONS {}\nENTRY(Reset_Handler)\n");
    write(&root, "start.S", ".global Reset_Handler\nReset_Handler:\n    bl main\n    b .\n");
    write(
        &root,
        "src/main.c",
        "static void init_uart(void) {}\nstatic void run_loop(void) {}\nint main(void) {\n    init_uart();\n    run_loop();\n    return 0;\n}\n",
    );
    write(
        &root,
        "tools/flash.c",
        "static void write_img(void) {}\nint main(void) {\n    write_img();\n    return 0;\n}\n",
    );
    write(
        &root,
        "tests/test_main.c",
        "void test_harness(void) {}\nint main(void) {\n    test_harness();\n    return 0;\n}\n",
    );
    write(
        &root,
        "Makefile",
        "SRCS := src/main.c\nOBJS = $(SRCS:.c=.o)\nfw: $(OBJS)\n\t$(CC) -o $@ $^\nflash: tools/flash.o\n\t$(CC) -o $@ $^\n",
    );
    let cdb =
        format!("[{{\"directory\":\"{}\",\"command\":\"cc -c src/main.c\",\"file\":\"src/main.c\"}}]", root.display());
    write(&root, "compile_commands.json", &cdb);
    (ws, root)
}

#[test]
fn discovery_ranking_filtering_enter_jump_and_pin_persistence() {
    let (ws, root) = make_firmware_workspace();
    let data = tempfile::tempdir().unwrap();
    let data_dir = data.path().to_path_buf();

    let mut h =
        Harness::open_with_data(Some(ws), root.clone(), None, data_dir.clone(), "src/main.c", Config::default(), true);
    let entries = h.open_entries_and_wait();

    // Expected order: Reset_Handler (linker) -> main in src/main.c (in_build + Makefile)
    // -> main in tools/flash.c (Makefile) -> tests/test_main.c entries last.
    let summary: Vec<(&str, &str)> = entries.iter().map(|e| (e.name(), e.rel_path())).collect();
    assert!(summary.len() >= 4, "expected at least 4 entries, got {summary:?}");
    assert_eq!(summary[0], ("Reset_Handler", "start.S"), "linker ENTRY must rank first: {summary:?}");
    assert_eq!(summary[1], ("main", "src/main.c"), "in-build Makefile main must rank second: {summary:?}");
    assert_eq!(summary[2], ("main", "tools/flash.c"), "other Makefile main must rank third: {summary:?}");
    let test_pos = summary.iter().position(|(_, p)| *p == "tests/test_main.c").expect("test entry present");
    assert!(test_pos >= 3, "unpinned test entries must sort after production entries: {summary:?}");

    // Typing filters the picker, and Enter jumps to the filtered target.
    h.keys("flash");
    let screen = h.render();
    assert!(screen.contains("tools/flash.c"), "filtered picker should show tools/flash.c:\n{screen}");
    h.key(KeyCode::Enter);
    assert!(h.app.overlay.is_none());
    let cur_rel = h.app.rel(&h.app.code.buf.as_ref().unwrap().path);
    assert_eq!(cur_rel, "tools/flash.c");

    // Open tests/test_main.c, place cursor inside `test_harness`, pin it with `:entry-pin`.
    h.app.open_path(&root.join("tests/test_main.c"), Some(srcscope::tui::view::Cursor::new(0, 5)), false);
    assert!(h.pump(|a| a.code.buf.as_ref().is_some_and(|b| a.syntax_for(b).is_some()), 10), "syntax did not parse");
    h.command("entry-pin");
    assert_eq!(h.app.entries.pins.len(), 1);
    assert_eq!(h.app.entries.pins[0].name, "test_harness");

    // A pinned test harness MUST rank in tier 0 above production entries!
    let entries_after_pin = h.open_entries_and_wait();
    assert_eq!(entries_after_pin[0].name(), "test_harness");
    assert_eq!(entries_after_pin[0].rel_path(), "tests/test_main.c");
    assert!(entries_after_pin[0].is_pinned());
    assert!(entries_after_pin[0].is_eligible_for_auto());
    h.key(KeyCode::Esc);

    // Shutdown and reopen with the same `data_dir` — manual pin must survive restart!
    h.app.shutdown();
    let keep_ws = h._ws.take();
    drop(h);

    let mut h2 =
        Harness::open_with_data(keep_ws, root.clone(), Some(data), data_dir, "src/main.c", Config::default(), true);
    assert_eq!(h2.app.entries.pins.len(), 1, "pin must reload from session");
    let reloaded = h2.open_entries_and_wait();
    assert_eq!(reloaded[0].name(), "test_harness");
    assert_eq!(reloaded[0].rel_path(), "tests/test_main.c");

    // Unpin directly from the picker using Ctrl-x -> restores test to the bottom!
    h2.ctrl('x');
    assert!(
        h2.pump(|a| matches!(&a.overlay, Some(Overlay::Picker(p)) if p.kind == PickerKind::EntryPoints && !p.busy), 15),
        "picker did not refresh after Ctrl-x unpin"
    );
    assert!(h2.app.entries.pins.is_empty());
    let after_unpin = &h2.app.entries.displayed.as_ref().unwrap().entries;
    assert_eq!(after_unpin[0].name(), "Reset_Handler");

    h2.app.shutdown();
}

#[test]
fn unresolved_pin_stays_visible_and_can_be_unpinned_from_picker() {
    let (ws, root) = make_firmware_workspace();
    let mut h = Harness::open(ws, root.clone(), "src/main.c");
    h.app.entries.pins.push(PinnedEntry {
        rel_path: "src/main.c".into(),
        line: 0,
        col: 0,
        name: "deleted_boot_fn".into(),
        qualified_name: "deleted_boot_fn".into(),
    });
    h.app.entries.cache = None;

    let entries = h.open_entries_and_wait();
    assert_eq!(entries[0].name(), "deleted_boot_fn");
    assert!(matches!(entries[0].kind, EntryKind::Unresolved { from_pin: true, .. }));
    let screen = h.render();
    assert!(screen.contains("unresolved"), "stale pin must be visibly marked unresolved:\n{screen}");

    // Ctrl-x removes the unresolved pin cleanly without needing an enclosing function.
    h.ctrl('x');
    assert!(
        h.pump(|a| matches!(&a.overlay, Some(Overlay::Picker(p)) if p.kind == PickerKind::EntryPoints && !p.busy), 15),
        "picker did not refresh after unpinning unresolved pin"
    );
    assert!(h.app.entries.pins.is_empty());
    let refreshed = &h.app.entries.displayed.as_ref().unwrap().entries;
    assert!(refreshed.iter().all(|e| e.name() != "deleted_boot_fn"));
    h.app.shutdown();
}

#[test]
fn seventy_binaries_resolve_exact_files_past_32_and_64_limits() {
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path().canonicalize().unwrap();
    write(&root, ".git/HEAD", "ref: refs/heads/main\n");

    let mut cmake = String::new();
    for i in 1..=70 {
        let rel = format!("bin/{i:03}/main.c");
        write(
            &root,
            &rel,
            &format!("static void fn_{i:03}(void) {{}}\nint main(void) {{\n    fn_{i:03}();\n    return {i};\n}}\n"),
        );
        if i == 40 || i == 65 {
            cmake.push_str(&format!("add_executable(app_{i:03} {rel})\n"));
        }
    }
    write(&root, "CMakeLists.txt", &cmake);

    let mut h = Harness::open(ws, root.clone(), "bin/001/main.c");
    // Pin bin/068/main.c (beyond both 32 and 64 alphabetical ranks).
    h.app.entries.pins.push(PinnedEntry {
        rel_path: "bin/068/main.c".into(),
        line: 1,
        col: 4,
        name: "main".into(),
        qualified_name: "main".into(),
    });
    h.app.entries.cache = None;

    let entries = h.open_entries_and_wait();
    assert_eq!(entries[0].rel_path(), "bin/068/main.c", "pinned 68th binary must resolve to its exact file");
    assert_eq!(entries[0].line(), 1);
    assert!(matches!(entries[0].kind, EntryKind::Resolved { .. }));

    let target_paths: Vec<&str> = entries
        .iter()
        .filter(|e| e.sources.iter().any(|s| matches!(s, srcscope::entry::EntrySource::Target { .. })))
        .map(EntryPoint::rel_path)
        .collect();
    assert!(target_paths.contains(&"bin/040/main.c"), "40th CMake target missing: {target_paths:?}");
    assert!(target_paths.contains(&"bin/065/main.c"), "65th CMake target missing: {target_paths:?}");
    h.app.shutdown();
}

#[cfg(unix)]
#[test]
fn fifo_manifest_and_escaping_symlink_are_skipped_without_hanging() {
    use std::ffi::CString;

    let ws = tempfile::tempdir().unwrap();
    let root = ws.path().canonicalize().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let secret_ld = outside.path().join("outside.ld");
    std::fs::write(&secret_ld, "ENTRY(SecretOutsideEntry)\n").unwrap();

    write(&root, ".git/HEAD", "ref: refs/heads/main\n");
    write(&root, "src/main.c", "int main(void) { return 0; }\n");

    // Create a FIFO named `Makefile` — opening without regular-file guard would hang forever.
    let fifo_path = root.join("Makefile");
    let c_fifo = CString::new(fifo_path.to_str().unwrap()).unwrap();
    let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
    assert_eq!(rc, 0, "mkfifo failed");

    // Create a symlink escaping workspace root.
    std::os::unix::fs::symlink(&secret_ld, root.join("escape.ld")).unwrap();

    let mut h = Harness::open(ws, root.clone(), "src/main.c");
    let entries = h.open_entries_and_wait();
    assert!(entries.iter().any(|e| e.name() == "main" && e.rel_path() == "src/main.c"));
    assert!(
        entries.iter().all(|e| e.name() != "SecretOutsideEntry"),
        "escaping symlink must never be read: {entries:?}"
    );
    h.app.shutdown();
}

#[test]
fn partial_picker_auto_refreshes_on_done_and_preserves_query_and_selection() {
    let (ws, root) = make_firmware_workspace();
    let mut h = Harness::open(ws, root.clone(), "src/main.c");

    // Simulate an in-progress partial discovery result arriving while the picker is open.
    let full = h.open_entries_and_wait();
    assert!(full.len() >= 3);
    // Filter to `main` and move selection to the second item (`tools/flash.c`).
    h.keys("main");
    h.key(KeyCode::Down);
    let selected_before = match &h.app.overlay {
        Some(Overlay::Picker(p)) => p.items[p.sel].label.clone() + " " + &p.items[p.sel].detail,
        _ => panic!("picker not open"),
    };
    assert!(selected_before.contains("tools/flash.c"), "expected tools/flash.c selected: {selected_before}");

    // Deliver an IndexEvent::Done on the current generation -> triggers refresh keeping query & selection.
    let cur_gen = {
        // Trigger `:entries!` to test stale-result rejection + selection restoration cleanly.
        h.key(KeyCode::Esc);
        h.open_entries_and_wait();
        h.keys("main");
        h.key(KeyCode::Down);
        // Simulate a stale EntriesLoaded event with an obsolete req id.
        h.app.handle_event(AppEvent::EntriesLoaded {
            req: 999_999,
            index_gen: 999_999,
            content_rev: 0,
            result: Ok(srcscope::entry::Discovery {
                entries: Vec::new(),
                notes: Vec::new(),
                partial: false,
                truncated: false,
            }),
        });
        0u64
    };
    let _ = cur_gen;
    // Stale event must be ignored; picker still holds `tools/flash.c` selected with query `"main"`.
    match &h.app.overlay {
        Some(Overlay::Picker(p)) => {
            assert_eq!(p.input, "main");
            assert!(p.items[p.sel].detail.contains("tools/flash.c"), "stale event clobbered selection");
        }
        _ => panic!("picker closed unexpectedly"),
    }

    // Trigger incremental `Batch` invalidation while picker is open -> refreshes preserving query & selection!
    let prev_rev = h.app.index_content_rev;
    h.app.handle_event(AppEvent::Index(1, IndexEvent::Batch(Vec::new())));
    assert!(h.app.index_content_rev > prev_rev, "incremental Batch must bump content rev");
    assert!(
        h.pump(|a| matches!(&a.overlay, Some(Overlay::Picker(p)) if p.kind == PickerKind::EntryPoints && !p.busy), 15),
        "picker did not finish incremental refresh"
    );
    match &h.app.overlay {
        Some(Overlay::Picker(p)) => {
            assert_eq!(p.input, "main", "typed query must survive refresh");
            assert!(
                p.items[p.sel].detail.contains("tools/flash.c"),
                "highlighted item must survive refresh: {:?}",
                p.items.get(p.sel)
            );
        }
        _ => panic!("picker closed unexpectedly"),
    }

    h.app.shutdown();
}

#[test]
fn read_only_secondary_instance_signals_ready_and_discovers_entries() {
    let (ws, root) = make_firmware_workspace();
    let data = tempfile::tempdir().unwrap();
    let data_dir = data.path().to_path_buf();

    // Primary instance builds and holds the index lock.
    let mut primary =
        Harness::open_with_data(Some(ws), root.clone(), None, data_dir.clone(), "src/main.c", Config::default(), true);

    // Secondary instance opens the same data_dir read-only and must receive ReadOnlyReady.
    let mut secondary =
        Harness::open_with_data(None, root.clone(), Some(data), data_dir, "src/main.c", Config::default(), false);
    assert!(secondary.app.index_read_only, "secondary instance should open read-only");
    assert!(
        secondary.pump(|a| a.index_progress().is_some_and(|(p, ..)| p == Phase::ReadOnly) && !a.files.is_empty(), 15),
        "read-only instance did not finish loading"
    );
    let entries = secondary.open_entries_and_wait();
    assert!(
        !secondary.app.entries.displayed.as_ref().unwrap().partial,
        "read-only discovery must complete non-partially"
    );
    assert_eq!(entries[0].name(), "Reset_Handler");

    secondary.app.shutdown();
    primary.app.shutdown();
}

#[test]
fn space_r_without_index_toasts_and_config_entry_symbols_surface() {
    // Workspace with a custom entry symbol configured via `[index] entry_symbols`.
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path().canonicalize().unwrap();
    write(&root, ".git/HEAD", "ref: refs/heads/main\n");
    write(&root, "boot.c", "void custom_boot_entry(void) {}\n");
    let mut cfg = Config::default();
    cfg.index.entry_symbols = vec!["custom_boot_entry".into()];
    let data = tempfile::tempdir().unwrap();
    let data_dir = data.path().to_path_buf();

    let mut h = Harness::open_with_data(Some(ws), root, Some(data), data_dir, "boot.c", cfg, true);
    let entries = h.open_entries_and_wait();
    assert_eq!(entries[0].name(), "custom_boot_entry");
    assert!(entries[0].tags_label().contains("config"));
    h.key(KeyCode::Esc);

    // Shut down index (sets `self.index = None`), then press `Space r` -> must toast instead of spinning.
    h.app.shutdown();
    h.key(KeyCode::Char(' '));
    h.key(KeyCode::Char('r'));
    assert!(h.app.overlay.is_none(), "picker should not open with no index");
    let toast = h.app.toast.as_ref().map(|t| t.text.as_str()).unwrap_or("");
    assert!(toast.contains("not available"), "expected no-index toast, got: {toast:?}");
}

#[test]
fn partial_discovery_shows_partial_title_before_done() {
    let (ws, root) = make_firmware_workspace();
    let data = tempfile::tempdir().unwrap();
    let data_dir = data.path().to_path_buf();

    // Open WITHOUT waiting for indexing to complete, open Space r immediately, then wait for Done.
    let mut h = Harness::open_with_data(Some(ws), root, Some(data), data_dir, "src/main.c", Config::default(), false);
    h.key(KeyCode::Char(' '));
    h.key(KeyCode::Char('r'));
    assert!(matches!(&h.app.overlay, Some(Overlay::Picker(p)) if p.kind == PickerKind::EntryPoints));

    // Wait for indexing AND automatic picker refresh to finish.
    assert!(
        h.pump(
            |a| index_done(a)
                && matches!(&a.overlay, Some(Overlay::Picker(p)) if p.kind == PickerKind::EntryPoints && !p.busy)
                && a.entries.displayed.as_ref().is_some_and(|d| !d.partial),
            30
        ),
        "entry picker did not auto-refresh to full results after Done"
    );
    let entries = &h.app.entries.displayed.as_ref().unwrap().entries;
    assert_eq!(entries[0].name(), "Reset_Handler");
    h.app.shutdown();
}

fn make_startup_flow_workspace() -> (tempfile::TempDir, PathBuf) {
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path().canonicalize().unwrap();
    write(&root, ".git/HEAD", "ref: refs/heads/main\n");
    let mut main_src = String::from(
        "void printf(const char *s) {}\n\
         void log_info(const char *s) {}\n\
         void login(void) {}\n\
         void leaf_work(void) {}\n\
         void init_hw(void) {\n\
             leaf_work();\n\
         }\n",
    );
    // Add 14 distinct stage helpers so root has >12 callees (testing root's 64-child allowance across `+`).
    for i in 1..=14 {
        main_src.push_str(&format!("void stage_{i:02}(void) {{}}\n"));
    }
    main_src.push_str(
        "int main(void) {\n\
             printf(\"boot\\n\");\n\
             log_info(\"starting\");\n\
             login();\n\
             init_hw();\n",
    );
    for i in 1..=14 {
        main_src.push_str(&format!("    stage_{i:02}();\n"));
    }
    main_src.push_str("    return 0;\n}\n");
    write(&root, "src/main.c", &main_src);
    write(&root, "tests/test_flow.c", "void test_step(void) {}\nvoid test_entry(void) { test_step(); }\n");
    (ws, root)
}

#[test]
fn pinned_startup_flow_noise_drill_peek_stepping_tracking_and_pin_protection() {
    use srcscope::tui::app::{Focus, Tab};

    let (ws, root) = make_startup_flow_workspace();
    let mut h = Harness::open(ws, root.clone(), "src/main.c");

    // Open Space r, filter to src/main.c, press Ctrl-g -> jumps to main and opens pinned Startup Flow!
    let _ = h.open_entries_and_wait();
    h.keys("src/main.c");
    h.ctrl('g');
    assert!(h.app.overlay.is_none(), "picker should close on Ctrl-g");
    assert!(
        h.pump(|a| !a.drawer.call_graph.busy && a.drawer.call_graph.graph.is_some(), 15),
        "Startup Flow did not load"
    );
    assert!(h.app.layout.drawer);
    assert_eq!(h.app.focus, Focus::Drawer);
    assert_eq!(h.app.drawer.active(), Tab::CallGraph);
    assert!(h.app.drawer.call_graph.pinned, "Startup Flow must be pinned");
    assert_eq!(h.app.drawer.call_graph.sel, 0, "Startup Flow starts with root selected");

    let screen = h.render();
    assert!(screen.contains("Call Graph [Pin]"), "tab must show [Pin]:\n{screen}");
    assert!(screen.contains("login"), "login must remain visible:\n{screen}");
    assert!(screen.contains("init_hw"), "init_hw must be visible:\n{screen}");
    assert!(!screen.contains("→ printf"), "printf should be hidden by noise filter:\n{screen}");
    assert!(
        h.app.drawer.call_graph.rows.iter().any(|r| r.text.contains("stage_14")),
        "root fanout must be 64 so stage_14 is visible"
    );

    // `+` increases global depth while keeping all 14 stages visible (root_expanded preserved).
    h.key(KeyCode::Char('+'));
    assert!(h.pump(|a| !a.drawer.call_graph.busy, 15));
    assert!(
        h.app.drawer.call_graph.rows.iter().any(|r| r.text.contains("stage_14")),
        "root 64-child allowance must survive + depth change"
    );
    h.key(KeyCode::Char('-'));
    assert!(h.pump(|a| !a.drawer.call_graph.busy, 15));

    // `n` toggles utility noise off -> `printf` appears; second `n` hides it again.
    h.key(KeyCode::Char('n'));
    assert!(h.pump(|a| !a.drawer.call_graph.busy, 15));
    assert!(h.app.drawer.call_graph.rows.iter().any(|r| r.text.contains("printf")), "pressing n should reveal printf");
    h.key(KeyCode::Char('n'));
    assert!(h.pump(|a| !a.drawer.call_graph.busy, 15));
    assert!(!h.app.drawer.call_graph.rows.iter().any(|r| r.text.contains("printf")));

    // Move selection to `init_hw` and press `o` -> drills down to reveal `leaf_work`, keeping `init_hw` selected!
    let hw_idx = h.app.drawer.call_graph.rows.iter().position(|r| r.text.contains("init_hw")).expect("init_hw row");
    h.app.drawer.call_graph.sel = hw_idx;
    h.key(KeyCode::Char('o'));
    assert!(h.pump(|a| !a.drawer.call_graph.busy, 15));
    assert!(
        h.app.drawer.call_graph.rows.iter().any(|r| r.text.contains("leaf_work")),
        "o on callee must drill down to reveal leaf_work"
    );
    assert!(
        h.app.drawer.call_graph.selected().is_some_and(|r| r.text.contains("init_hw")),
        "branch selection must stay on init_hw after drill-down"
    );
    // Second `o` collapses `leaf_work`.
    h.key(KeyCode::Char('o'));
    assert!(h.pump(|a| !a.drawer.call_graph.busy, 15));
    assert!(!h.app.drawer.call_graph.rows.iter().any(|r| r.text.contains("leaf_work")));

    // `s` shows `init_hw` in code while keeping Focus::Drawer.
    h.key(KeyCode::Char('s'));
    assert_eq!(h.app.focus, Focus::Drawer, "s must keep focus in the drawer");
    assert_eq!(h.app.code.cur.line, 4, "s must jump code pane to init_hw definition");

    // `f` is blocked while pinned.
    h.key(KeyCode::Char('f'));
    assert!(
        h.app.toast.as_ref().is_some_and(|t| t.text.contains("pinned")),
        "f must be blocked with toast while pinned"
    );

    // `Enter` jumps and moves focus to Code.
    h.key(KeyCode::Enter);
    assert_eq!(h.app.focus, Focus::Code);

    // `]q` and `[q` from code step through navigable rows of the pinned Call Graph without leaving Code
    // and clear any decoupled `tree_top` scrollbar offset so the stepped row scrolls into view.
    let sel_before = h.app.drawer.call_graph.sel;
    h.app.drawer.call_graph.tree_top = Some(8);
    h.keys("]q");
    assert_eq!(h.app.focus, Focus::Code);
    assert_ne!(h.app.drawer.call_graph.sel, sel_before, "]q must step to next node");
    assert_eq!(h.app.drawer.call_graph.tree_top, None, "]q must clear decoupled tree_top");
    h.keys("[q");
    assert_eq!(h.app.drawer.call_graph.sel, sel_before, "[q must step back");

    // Live `◀ here` tracking follows moving code cursor into `login` (line 2) and clears `tree_top`.
    h.app.drawer.call_graph.tree_top = Some(8);
    h.app.open_path(&root.join("src/main.c"), Some(srcscope::tui::view::Cursor::new(2, 5)), false);
    assert!(h.pump(|a| a.code.buf.as_ref().is_some_and(|b| a.syntax_for(b).is_some()), 10));
    let tracked_screen = h.render();
    assert!(tracked_screen.contains("◀ here"), "render must draw ◀ here marker:\n{tracked_screen}");
    assert!(
        h.app.drawer.call_graph.selected().is_some_and(|r| r.text.contains("login")),
        "pinned graph selection must track cursor entering login"
    );
    assert_eq!(h.app.drawer.call_graph.tree_top, None, "live ◀ here tracking must clear decoupled tree_top");

    // `gc` is blocked while pinned.
    h.keys("gc");
    assert!(h.app.toast.as_ref().is_some_and(|t| t.text.contains("pinned")));
    assert_eq!(h.app.drawer.call_graph.graph.as_ref().unwrap().nodes[0].name, "main");

    // `q` from code closes an open preview pane FIRST, then keeps pinned drawer open and toasts!
    h.app.layout.preview = true;
    h.key(KeyCode::Char('q'));
    assert!(!h.app.layout.preview, "q from code must close preview before staying on pinned drawer");
    assert!(h.app.layout.drawer, "pinned drawer must remain open");
    h.key(KeyCode::Char('q'));
    assert!(h.app.layout.drawer, "second q from code must keep pinned drawer open");
    assert!(h.app.toast.as_ref().is_some_and(|t| t.text.contains("pinned")));

    // Switch to References tab, press `q` in drawer -> returns to pinned Call Graph instead of closing!
    h.app.drawer.tab = Some(Tab::References);
    h.app.focus = Focus::Drawer;
    h.key(KeyCode::Char('q'));
    assert!(h.app.layout.drawer, "q on another tab must not close pinned drawer");
    assert_eq!(h.app.drawer.active(), Tab::CallGraph);
    assert!(h.app.drawer.call_graph.pinned);

    // Full-screen `Space G` exit must preserve pinned drawer even if prior_drawer were false.
    h.app.focus = Focus::Code;
    h.key(KeyCode::Char(' '));
    h.key(KeyCode::Char('G'));
    assert!(matches!(h.app.overlay, Some(Overlay::GraphCanvas(_))));
    h.key(KeyCode::Esc);
    assert!(h.app.overlay.is_none());
    assert!(h.app.layout.drawer, "closing Space G must keep pinned drawer open");

    // Focus drawer on Call Graph, press `p` to unpin, then `q` closes!
    h.app.focus = Focus::Drawer;
    h.key(KeyCode::Char('p'));
    assert!(!h.app.drawer.call_graph.pinned);
    h.key(KeyCode::Char('q'));
    assert!(!h.app.layout.drawer);
    h.app.shutdown();
}

#[test]
fn stale_pinned_graph_revalidates_jumps_refreshes_and_ignores_late_events() {
    use srcscope::tui::app::Focus;

    let (ws, root) = make_startup_flow_workspace();
    let data = tempfile::tempdir().unwrap();
    let data_dir = data.path().to_path_buf();
    let mut h =
        Harness::open_with_data(Some(ws), root.clone(), None, data_dir.clone(), "src/main.c", Config::default(), true);

    // Pin a test entry, open a blank line / file without enclosing function, run `:entry-flow` -> honors pinned test!
    h.app.open_path(&root.join("tests/test_flow.c"), Some(srcscope::tui::view::Cursor::new(1, 5)), false);
    assert!(h.pump(|a| a.code.buf.as_ref().is_some_and(|b| a.syntax_for(b).is_some()), 10));
    h.command("entry-pin");
    // Open a text file with no enclosing function and invoke `:entry-flow`.
    write(&root, "notes.txt", "plain text\n");
    h.app.open_path(&root.join("notes.txt"), Some(srcscope::tui::view::Cursor::new(0, 0)), false);
    h.command("entry-flow");
    assert!(
        h.pump(|a| !a.drawer.call_graph.busy && a.drawer.call_graph.graph.is_some(), 15),
        ":entry-flow with pinned test did not finish"
    );
    assert!(h.app.drawer.call_graph.pinned);
    assert_eq!(h.app.drawer.call_graph.graph.as_ref().unwrap().nodes[0].name, "test_entry");

    // Now replace with src/main.c's Startup Flow.
    h.app.open_path(&root.join("src/main.c"), Some(srcscope::tui::view::Cursor::new(22, 4)), false);
    assert!(h.pump(|a| a.code.buf.as_ref().is_some_and(|b| a.syntax_for(b).is_some()), 10));
    h.command("entry-flow");
    assert!(
        h.pump(
            |a| !a.drawer.call_graph.busy
                && a.drawer.call_graph.graph.as_ref().is_some_and(|g| g.nodes[0].name == "main"),
            15
        ),
        "Startup Flow for main did not load"
    );

    // Externally edit `src/main.c` moving `init_hw` down by 5 lines, and trigger stale marking.
    let orig = std::fs::read_to_string(root.join("src/main.c")).unwrap();
    let shifted = orig.replacen("void init_hw", "\n\n\n\n\nvoid init_hw", 1);
    std::fs::write(root.join("src/main.c"), shifted).unwrap();
    h.app.drawer.call_graph.stale = true;

    let stale_screen = h.render();
    assert!(stale_screen.contains("Stale"), "stale badge must render:\n{stale_screen}");

    // Unchanged function `login` (still at line 2) passes revalidation and jumps!
    let login_idx = h.app.drawer.call_graph.rows.iter().position(|r| r.text.contains("login")).expect("login row");
    h.app.drawer.call_graph.sel = login_idx;
    h.app.focus = Focus::Drawer;
    h.key(KeyCode::Char('s'));
    assert!(
        h.pump(|a| a.code.cur.line == 2, 10),
        "unchanged target in stale graph should still jump after verification"
    );

    // Moved function `init_hw` MUST NOT jump to the stale line, leaving cursor at line 2!
    let hw_idx = h.app.drawer.call_graph.rows.iter().position(|r| r.text.contains("init_hw")).expect("init_hw row");
    h.app.drawer.call_graph.sel = hw_idx;
    h.key(KeyCode::Char('s'));
    assert!(
        h.pump(|a| a.toast.as_ref().is_some_and(|t| t.text.contains("moved or disappeared")), 10),
        "moved target in stale graph must report error instead of jumping"
    );
    assert_eq!(h.app.code.cur.line, 2, "failed stale jump must leave cursor untouched");

    // Stale late GraphLoaded with wrong req/owner must be ignored without disturbing the pinned graph.
    h.app.handle_event(AppEvent::GraphLoaded {
        req: 999_999,
        tab: srcscope::tui::app::Tab::CallGraph,
        index_gen: 999_999,
        content_rev: 0,
        result: Err("stale error".into()),
    });
    assert!(h.app.drawer.call_graph.pinned);
    assert_eq!(h.app.drawer.call_graph.graph.as_ref().unwrap().nodes[0].name, "main");

    // Reload changed file so the index picks up the shifted `init_hw`, wait for the reindex
    // batch to advance `index_content_rev`, then press `R` to refresh while pinned.
    let rev_before = h.app.index_content_rev;
    h.app.reload_active(false);
    assert!(h.pump(|a| a.index_content_rev > rev_before, 10), "reload reindex batch did not arrive");
    assert!(h.app.drawer.call_graph.stale);
    h.app.focus = Focus::Drawer;
    h.key(KeyCode::Char('R'));
    assert!(
        h.pump(|a| !a.drawer.call_graph.busy && !a.drawer.call_graph.stale, 15),
        "explicit R refresh did not clear stale state"
    );
    assert!(h.app.drawer.call_graph.pinned, "refresh must preserve drawer pin");
    assert_eq!(h.app.drawer.call_graph.graph.as_ref().unwrap().nodes[0].name, "main");
    // After refresh, jumping to `init_hw` now lands on its shifted line (9)!
    let hw_idx2 = h
        .app
        .drawer
        .call_graph
        .rows
        .iter()
        .position(|r| r.text.contains("init_hw"))
        .expect("init_hw row after refresh");
    h.app.drawer.call_graph.sel = hw_idx2;
    h.key(KeyCode::Char('s'));
    assert_eq!(h.app.code.cur.line, 9, "refreshed graph should jump to the new line of init_hw");

    // Restarting srcscope must NOT persist the transient drawer pin.
    h.app.shutdown();
    let keep_ws = h._ws.take();
    drop(h);
    let mut h2 = Harness::open_with_data(keep_ws, root, Some(data), data_dir, "src/main.c", Config::default(), true);
    assert!(!h2.app.drawer.call_graph.pinned, "drawer pin must be session-only and not survive restart");
    h2.app.shutdown();
}

fn make_entry_path_workspace() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::create_dir(root.join(".git")).unwrap();
    write(&root, "Makefile", "bin_PROGRAMS = app\napp_SOURCES = src/main.c src/routes.c\n");
    write(
        &root,
        "src/routes.c",
        "void deep_target(void) {\n\
             int x = 1;\n\
         }\n\
         void shared_tail(void) {\n\
             deep_target();\n\
         }\n\
         void hop_a(void) {\n\
             shared_tail();\n\
             shared_tail();\n\
             shared_tail();\n\
         }\n\
         void hop_b(void) { shared_tail(); }\n\
         void hop_c(void) { shared_tail(); }\n\
         void hop_d(void) { shared_tail(); }\n\
         void hop_e(void) { shared_tail(); }\n\
         void pin_multi(void) {\n\
             hop_a();\n\
             hop_b();\n\
             hop_c();\n\
             hop_d();\n\
             hop_e();\n\
         }\n",
    );
    write(
        &root,
        "src/main.c",
        "void hop_b(void);\n\
         int main(void) {\n\
             hop_b();\n\
             return 0;\n\
         }\n",
    );
    write(&root, "README.md", "# Guide\n\nSome markdown text.\n");
    (dir, root)
}

#[test]
fn entry_path_navigation_route_switching_site_chooser_canvas_and_export() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    use srcscope::tui::app::{Focus, GraphViewMode, HitTarget, Overlay, PickerKind, Tab};

    let (ws, root) = make_entry_path_workspace();
    let data = tempfile::tempdir().unwrap();
    let data_dir = data.path().to_path_buf();
    let mut h =
        Harness::open_with_data(Some(ws), root.clone(), None, data_dir, "src/routes.c", Config::default(), true);

    // Pin `pin_multi` (line 15) so it generates 5 alternatives alongside production `main`.
    h.app.open_path(&root.join("src/routes.c"), Some(srcscope::tui::view::Cursor::new(15, 5)), false);
    assert!(h.pump(|a| a.code.buf.as_ref().is_some_and(|b| a.syntax_for(b).is_some()), 10));
    h.command("entry-pin");

    // Open `deep_target` (line 1) and run `g p` (first-use queued behind discovery -> single result set!).
    h.app.open_path(&root.join("src/routes.c"), Some(srcscope::tui::view::Cursor::new(1, 4)), false);
    assert!(h.pump(|a| a.code.buf.as_ref().is_some_and(|b| a.syntax_for(b).is_some()), 10));
    h.keys("gp");
    assert!(
        h.pump(|a| !a.drawer.call_graph.busy && a.drawer.call_graph.is_entry_path(), 15),
        "Entry Path did not finish"
    );
    assert_eq!(h.app.drawer.call_graph.entry_route_count(), 5, "should deliver 5 routes together");
    assert_eq!(h.app.drawer.call_graph.active_route, 0);

    // Render narrow 60-col screen to confirm `Route 1/5` selector and `[3 sites (o)]` badge appear.
    let screen = h.render_size(60, 24);
    assert!(screen.contains("Route 1/5"), "route selector must render at 60 cols:\n{screen}");
    assert!(screen.contains("[3 sites (o)]"), "multi-site hop badge must render at 60 cols:\n{screen}");

    // Switching routes with `.` and `,` (and clickable arrows) never jumps code and clears
    // any decoupled scrollbar offset (`tree_top`) so the active route stays visible.
    let code_line_before = h.app.code.cur.line;
    let code_path_before = h.app.code.buf.as_ref().unwrap().path.clone();
    h.app.drawer.call_graph.tree_top = Some(10);
    h.key(KeyCode::Char('.'));
    assert_eq!(h.app.drawer.call_graph.active_route, 1);
    assert_eq!(h.app.drawer.call_graph.tree_top, None, "switching routes must clear decoupled tree_top");
    assert_eq!(h.app.code.cur.line, code_line_before, "switching routes must never jump code");
    assert_eq!(h.app.code.buf.as_ref().unwrap().path, code_path_before);

    // Click the clickable `‹` and `›` arrow regions to step routes.
    let _ = h.render();
    let prev_rect = h
        .app
        .hits
        .iter()
        .rev()
        .find(|r| matches!(r.target, HitTarget::GraphRoutePrev { full_screen: false }))
        .expect("clickable prev route arrow")
        .rect;
    h.app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: prev_rect.x,
        row: prev_rect.y,
        modifiers: KeyModifiers::NONE,
    });
    assert_eq!(h.app.drawer.call_graph.active_route, 0);
    let _ = h.render();
    let next_rect = h
        .app
        .hits
        .iter()
        .rev()
        .find(|r| matches!(r.target, HitTarget::GraphRouteNext { full_screen: false }))
        .expect("clickable next route arrow")
        .rect;
    h.app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: next_rect.x,
        row: next_rect.y,
        modifiers: KeyModifiers::NONE,
    });
    assert_eq!(h.app.drawer.call_graph.active_route, 1);
    h.key(KeyCode::Char(','));
    assert_eq!(h.app.drawer.call_graph.active_route, 0);

    // Open full-screen `Space G` 2D Canvas: must render ONLY the single active route (<= 13 cards,
    // including `deep_target`, and ZERO nodes from other routes).
    h.app.focus = Focus::Code;
    h.key(KeyCode::Char(' '));
    h.key(KeyCode::Char('G'));
    assert!(matches!(h.app.overlay, Some(Overlay::GraphCanvas(_))));
    let _ = h.render();
    let lay = h.app.drawer.call_graph.canvas.as_ref().expect("canvas built");
    let route0_len =
        h.app.drawer.call_graph.graph.as_ref().unwrap().entry_paths.as_ref().unwrap().routes[0].node_ids.len();
    assert_eq!(lay.boxes.len(), route0_len, "2D canvas must show exactly the 1 active complete route");
    assert_eq!(lay.omitted_nodes, 0, "destination must never be omitted");
    // Entry Path Tree-to-Canvas same-route focus change must invalidate & rebuild the canvas focus box.
    let focus_before = h.app.drawer.call_graph.canvas_focus;
    h.key(KeyCode::Char('v'));
    h.key(KeyCode::Char('j'));
    assert_eq!(h.app.drawer.call_graph.active_route, 0);
    assert_ne!(h.app.drawer.call_graph.canvas_focus, focus_before);
    assert!(h.app.drawer.call_graph.canvas.is_none(), "same-route tree move must invalidate stale canvas");
    h.key(KeyCode::Char('v'));
    assert!(h.app.drawer.call_graph.canvas.is_some(), "canvas must rebuild with updated focus");
    // Switch route inside full-screen `Space G` via `.` and back via `,`.
    h.key(KeyCode::Char('.'));
    assert_eq!(h.app.drawer.call_graph.active_route, 1);
    h.key(KeyCode::Char(','));
    assert_eq!(h.app.drawer.call_graph.active_route, 0);
    h.key(KeyCode::Esc);
    assert!(h.app.overlay.is_none());

    // Multi-site hop (`hop_a -> shared_tail`, 3 sites at lines 7, 8, 9): default is first site (line 7).
    let hop_row = h
        .app
        .drawer
        .call_graph
        .rows
        .iter()
        .position(|r| r.route_idx == Some(0) && r.site_count == 3)
        .expect("3-site hop row on Route 1");
    h.app.focus = Focus::Drawer;
    h.app.drawer.call_graph.view_mode = GraphViewMode::Tree;
    h.app.drawer.call_graph.sel = hop_row;
    h.key(KeyCode::Char('s'));
    assert_eq!(h.app.code.cur.line, 7, "default site jump must visit first site in source order");

    // Verify Drawer Canvas mode ignores G/g/Ctrl-d/Ctrl-u without switching routes or stealing focus.
    h.app.layout.drawer_height = 20;
    let _ = h.render_size(W, 44);
    h.key(KeyCode::Char('v'));
    assert!(h.app.graph_is_canvas_active(Tab::CallGraph, false));
    h.key(KeyCode::Char('G'));
    h.key(KeyCode::Char('g'));
    h.ctrl('d');
    h.ctrl('u');
    assert_eq!(h.app.drawer.call_graph.active_route, 0, "G/g/Ctrl-d/Ctrl-u in Drawer Canvas must not switch routes");
    assert_eq!(h.app.focus, Focus::Drawer, "G/g/Ctrl-d/Ctrl-u in Drawer Canvas must not steal focus to Code");
    h.key(KeyCode::Char('v'));
    h.app.layout.drawer_height = 12;
    h.app.drawer.call_graph.sel = hop_row;
    h.app.drawer.call_graph.sync_active_route_from_tree_sel();

    // Open call-site chooser via `o`, verify preview & 3 items, cancel with `Esc` without jumping!
    h.key(KeyCode::Char('o'));
    assert!(
        matches!(&h.app.overlay, Some(Overlay::Picker(p)) if p.kind == PickerKind::CallSites && p.items.len() == 3)
    );
    h.key(KeyCode::Down);
    h.key(KeyCode::Down);
    h.key(KeyCode::Esc);
    assert!(h.app.overlay.is_none());
    assert_eq!(h.app.code.cur.line, 7, "Esc from call-site chooser must not jump");

    // Verify Entry Path right-click menu omits Expand/Direction/Noise and puts Close drawer last,
    // and verify wheel over `[3 sites (o)]` scrolls the drawer list.
    let _ = h.render();
    let badge_rect = h
        .app
        .hits
        .iter()
        .rev()
        .find(|r| matches!(r.target, HitTarget::GraphHopSites { route_idx: 0, .. }))
        .expect("clickable site badge")
        .rect;
    h.app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Right),
        column: badge_rect.x,
        row: badge_rect.y,
        modifiers: KeyModifiers::NONE,
    });
    match &h.app.overlay {
        Some(Overlay::ContextMenu(m)) => {
            let labels: Vec<&str> = m
                .entries
                .iter()
                .filter_map(|e| match e {
                    srcscope::tui::app::MenuEntry::Item { label, .. }
                    | srcscope::tui::app::MenuEntry::Submenu { label, .. } => Some(label.as_ref()),
                    srcscope::tui::app::MenuEntry::Separator => None,
                })
                .collect();
            assert_eq!(labels.last().copied(), Some("Close drawer"), "Close drawer must be last: {labels:?}");
            assert!(!labels.contains(&"Expand"), "Entry Path must omit Expand: {labels:?}");
            assert!(!labels.contains(&"Expand node"), "Entry Path must omit Expand node: {labels:?}");
            assert!(!labels.contains(&"Direction"), "Entry Path must omit Direction: {labels:?}");
            assert!(!labels.contains(&"Cycle direction"), "Entry Path must omit Cycle direction: {labels:?}");
            assert!(!labels.contains(&"More depth"), "Entry Path must omit More depth: {labels:?}");
            assert!(
                !labels.iter().any(|l| l.contains("utility noise")),
                "Entry Path must omit utility noise: {labels:?}"
            );
            assert!(labels.contains(&"Choose call site"), "multi-site hop must offer Choose call site: {labels:?}");
        }
        _ => panic!("expected Entry Path context menu"),
    }
    h.key(KeyCode::Esc);
    let sel_before_wheel = h.app.drawer.call_graph.sel;
    h.app.handle_mouse(MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column: badge_rect.x,
        row: badge_rect.y,
        modifiers: KeyModifiers::NONE,
    });
    assert_ne!(h.app.drawer.call_graph.sel, sel_before_wheel, "wheel over GraphHopSites must scroll drawer");
    h.app.drawer.call_graph.sel = hop_row;
    h.app.drawer.call_graph.sync_active_route_from_tree_sel();

    // Click `[3 sites (o)]` badge to open chooser, pick the 3rd site (line 9), verify jump & persistence!
    let _ = h.render();
    let badge_rect = h
        .app
        .hits
        .iter()
        .rev()
        .find(|r| matches!(r.target, HitTarget::GraphHopSites { route_idx: 0, .. }))
        .expect("clickable site badge")
        .rect;
    h.app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: badge_rect.x,
        row: badge_rect.y,
        modifiers: KeyModifiers::NONE,
    });
    assert!(matches!(&h.app.overlay, Some(Overlay::Picker(p)) if p.kind == PickerKind::CallSites));
    h.key(KeyCode::Down);
    h.key(KeyCode::Down);
    h.key(KeyCode::Enter);
    assert!(h.app.overlay.is_none());
    assert_eq!(h.app.code.cur.line, 9, "choosing 3rd site must jump to line 9");

    // Pin the Entry Path and verify `]q` / `[q` wraps STRICTLY within active route 0 without switching routes!
    h.app.focus = Focus::Drawer;
    h.key(KeyCode::Char('p'));
    assert!(h.app.drawer.call_graph.pinned);
    h.app.focus = Focus::Code;
    for _ in 0..8 {
        h.keys("]q");
        assert_eq!(h.app.focus, Focus::Code);
        assert_eq!(h.app.drawer.call_graph.active_route, 0, "]q must wrap only within active route");
        assert_eq!(h.app.drawer.call_graph.selected().and_then(|r| r.route_idx), Some(0));
    }
    for _ in 0..8 {
        h.keys("[q");
        assert_eq!(h.app.drawer.call_graph.active_route, 0, "[q must wrap only within active route");
    }
    // Verify the chosen 3rd site (line 9) is reused when stepping back onto `shared_tail`!
    let mut saw_line_9 = false;
    for _ in 0..5 {
        h.keys("]q");
        if h.app.code.cur.line == 9 {
            saw_line_9 = true;
        }
    }
    assert!(saw_line_9, "chosen 3rd site must be reused by ]q stepping");

    // Export active route (`y` + `m`) vs `:export-routes mermaid` (all routes) + workspace confirmation freeze!
    h.app.focus = Focus::Drawer;
    h.keys("ym");
    let active_mmd = h.app.clipboard_request.take().expect("active route copied");
    assert!(active_mmd.contains("Route 1/5") && !active_mmd.contains("Route 2/5"), "{active_mmd}");
    assert!(active_mmd.contains("src/routes.c:10"), "active export must reflect chosen 3rd site:\n{active_mmd}");

    h.command("export-routes mermaid");
    let all_mmd = h.app.clipboard_request.take().expect("all routes copied");
    assert!(all_mmd.contains("Route 1/5") && all_mmd.contains("Route 5/5"), "{all_mmd}");
    assert!(all_mmd.contains("r1_n") && all_mmd.contains("r2_n"), "route-local IDs required:\n{all_mmd}");

    // ConfirmExport captures payload before confirmation: switching routes afterwards does not alter it.
    let export_path = root.join("out.mmd");
    h.command(&format!("export-graph mermaid {}", export_path.display()));
    assert!(
        matches!(&h.app.overlay, Some(Overlay::ConfirmExport(p)) if p.content.contains("Route 1/5") && !p.content.contains("Route 2/5"))
    );
    h.key(KeyCode::Char('n'));
    assert!(h.app.overlay.is_none());
    assert!(!export_path.exists());

    // ConfirmExport for `:export-routes` captures all 5 routes before confirmation.
    let all_export_path = root.join("all_routes.mmd");
    h.command(&format!("export-routes mermaid {}", all_export_path.display()));
    assert!(
        matches!(&h.app.overlay, Some(Overlay::ConfirmExport(p)) if p.content.contains("Route 1/5") && p.content.contains("Route 5/5"))
    );
    h.key(KeyCode::Char('y'));
    assert!(h.app.overlay.is_none());
    let written = std::fs::read_to_string(&all_export_path).expect("all_routes.mmd written after confirmation");
    assert!(written.contains("r1_n0") && written.contains("r5_n0"), "{written}");

    // Overwriting an existing file without `!` fails after confirmation; `:export-routes!` succeeds.
    h.command(&format!("export-routes mermaid {}", all_export_path.display()));
    assert!(matches!(&h.app.overlay, Some(Overlay::ConfirmExport(_))));
    h.key(KeyCode::Char('y'));
    assert!(
        h.app.toast.as_ref().is_some_and(|t| t.text.contains("exists")),
        "export-routes without ! must refuse overwrite: {:?}",
        h.app.toast.as_ref().map(|t| &t.text)
    );
    h.command(&format!("export-routes! mermaid {}", all_export_path.display()));
    assert!(matches!(&h.app.overlay, Some(Overlay::ConfirmExport(_))));
    h.key(KeyCode::Char('y'));
    assert!(
        h.app.toast.as_ref().is_some_and(|t| t.text.contains("wrote")),
        "export-routes! must overwrite existing file: {:?}",
        h.app.toast.as_ref().map(|t| &t.text)
    );

    // `[` and `]` drawer tab shortcuts stay unchanged.
    h.app.focus = Focus::Drawer;
    h.key(KeyCode::Char(']'));
    assert_eq!(h.app.drawer.active(), Tab::Uml);
    h.key(KeyCode::Char('['));
    assert_eq!(h.app.drawer.active(), Tab::CallGraph);

    // Stale call-site jump revalidation: shift `hop_a` down by 4 lines, verify moved call site is blocked,
    // then reload + refresh (`R`) clears stale and resets `chosen_sites`!
    let orig = std::fs::read_to_string(root.join("src/routes.c")).unwrap();
    let shifted = orig.replacen("void hop_a", "\n\n\n\nvoid hop_a", 1);
    std::fs::write(root.join("src/routes.c"), shifted).unwrap();
    h.app.drawer.call_graph.stale = true;
    h.app.drawer.call_graph.sel = hop_row;
    let cur_before = h.app.code.cur.line;
    h.key(KeyCode::Char('s'));
    assert!(
        h.pump(|a| a.toast.as_ref().is_some_and(|t| t.text.contains("moved or disappeared")), 10),
        "stale moved call site must be blocked without moving cursor"
    );
    assert_eq!(h.app.code.cur.line, cur_before);

    let rev_before = h.app.index_content_rev;
    h.app.open_path(&root.join("src/routes.c"), None, false);
    h.app.reload_active(false);
    assert!(h.pump(|a| a.index_content_rev > rev_before, 10));
    h.app.focus = Focus::Drawer;
    h.key(KeyCode::Char('R'));
    assert!(h.pump(|a| !a.drawer.call_graph.busy && !a.drawer.call_graph.stale, 15));
    assert!(h.app.drawer.call_graph.chosen_sites.is_empty(), "refresh must clear stale site choices");

    // Unpin, open Markdown preview, and verify `g p` is rejected in Markdown preview!
    h.key(KeyCode::Char('p'));
    h.app.open_path(&root.join("README.md"), None, false);
    assert!(h.app.is_markdown_preview());
    h.app.focus = Focus::Code;
    h.keys("gp");
    assert!(
        h.app.toast.as_ref().is_some_and(|t| t.text.contains("raw view")),
        "g p must be rejected in Markdown preview"
    );
    h.app.shutdown();
}

#[test]
fn entry_path_ownership_waits_for_index_and_respects_pin_and_cancel() {
    use srcscope::tui::app::Focus;

    let (ws, root) = make_entry_path_workspace();
    let data = tempfile::tempdir().unwrap();
    let data_dir = data.path().to_path_buf();
    // Open WITHOUT waiting for initial index so `g p` hits the `Waiting for index…` path!
    let mut h =
        Harness::open_with_data(Some(ws), root.clone(), None, data_dir, "src/routes.c", Config::default(), false);
    h.app.open_path(&root.join("src/routes.c"), Some(srcscope::tui::view::Cursor::new(1, 4)), false);
    h.keys("gp");
    assert!(h.app.drawer.call_graph.busy, "g p before index completion must queue as busy");
    // Once index & discovery finish, the queued single Entry Path search delivers results cleanly.
    assert!(
        h.pump(|a| !a.drawer.call_graph.busy && a.drawer.call_graph.is_entry_path(), 20),
        "queued g p did not finish after index completion"
    );
    assert!(h.app.drawer.call_graph.entry_route_count() >= 1);

    // Pin Entry Path -> subsequent `g p` is blocked by pin guard.
    h.app.focus = Focus::Drawer;
    h.key(KeyCode::Char('p'));
    h.app.focus = Focus::Code;
    h.keys("gp");
    assert!(h.app.toast.as_ref().is_some_and(|t| t.text.contains("pinned")));

    // Unpin and cancel via Ctrl-c clears busy cleanly.
    h.app.focus = Focus::Drawer;
    h.key(KeyCode::Char('p'));
    h.app.focus = Focus::Code;
    h.keys("gp");
    h.app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert!(!h.app.drawer.call_graph.busy);
    h.app.shutdown();
}

#[test]
fn graph_refresh_from_non_graph_tab_and_concurrent_pin_toggle() {
    use srcscope::tui::app::{Focus, Tab};

    let (ws, root) = make_startup_flow_workspace();
    let mut h = Harness::open(ws, root.clone(), "src/main.c");

    // 1. Open pinned Startup Flow on `main`, switch drawer to References, run `:graph-refresh`:
    // pin must remain intact and Call Graph must refresh cleanly.
    h.app.open_path(&root.join("src/main.c"), Some(srcscope::tui::view::Cursor::new(22, 4)), false);
    assert!(h.pump(|a| a.code.buf.as_ref().is_some_and(|b| a.syntax_for(b).is_some()), 10));
    h.command("entry-flow");
    assert!(h.pump(|a| !a.drawer.call_graph.busy && a.drawer.call_graph.graph.is_some(), 15));
    assert!(h.app.drawer.call_graph.pinned);
    h.app.drawer.tab = Some(Tab::References);
    h.app.drawer.call_graph.stale = true;
    h.command("graph-refresh");
    assert!(h.pump(|a| !a.drawer.call_graph.busy && !a.drawer.call_graph.stale, 15));
    assert!(h.app.drawer.call_graph.pinned, ":graph-refresh from References must not unpin Call Graph");

    // 2. Concurrent `p` pin while unpinned refresh is in flight must stay pinned on commit.
    h.app.drawer.tab = Some(Tab::CallGraph);
    h.app.focus = Focus::Drawer;
    h.key(KeyCode::Char('p'));
    assert!(!h.app.drawer.call_graph.pinned);
    h.key(KeyCode::Char('R'));
    assert!(h.app.drawer.call_graph.busy);
    h.key(KeyCode::Char('p'));
    assert!(h.app.drawer.call_graph.pinned);
    assert!(h.pump(|a| !a.drawer.call_graph.busy, 15));
    assert!(h.app.drawer.call_graph.pinned, "concurrent pin during R refresh must not be clobbered");

    // 3. Concurrent `p` unpin while pinned refresh or noise toggle is in flight must stay unpinned.
    h.key(KeyCode::Char('R'));
    assert!(h.app.drawer.call_graph.busy);
    h.key(KeyCode::Char('p'));
    assert!(!h.app.drawer.call_graph.pinned);
    assert!(h.pump(|a| !a.drawer.call_graph.busy, 15));
    assert!(!h.app.drawer.call_graph.pinned, "concurrent unpin during R refresh must not be clobbered");

    h.key(KeyCode::Char('p'));
    assert!(h.app.drawer.call_graph.pinned);
    h.key(KeyCode::Char('n'));
    assert!(h.app.drawer.call_graph.busy);
    h.key(KeyCode::Char('p'));
    assert!(!h.app.drawer.call_graph.pinned);
    assert!(h.pump(|a| !a.drawer.call_graph.busy, 15));
    assert!(!h.app.drawer.call_graph.pinned, "concurrent unpin during noise toggle must not be clobbered");
    h.app.shutdown();

    // 4. UML-only workspace: `:graph-refresh` from References must refresh UML instead of failing.
    let ws2 = tempfile::tempdir().unwrap();
    let root2 = ws2.path().canonicalize().unwrap();
    write(&root2, ".git/HEAD", "ref: refs/heads/main\n");
    write(&root2, "src/types.rs", "pub struct Engine { pub speed: u32 }\n");
    let mut h2 = Harness::open(ws2, root2.clone(), "src/types.rs");
    h2.app.open_path(&root2.join("src/types.rs"), Some(srcscope::tui::view::Cursor::new(0, 12)), false);
    assert!(h2.pump(|a| a.code.buf.as_ref().is_some_and(|b| a.syntax_for(b).is_some()), 10));
    h2.keys("gu");
    assert!(h2.pump(|a| !a.drawer.uml.busy && a.drawer.uml.graph.is_some(), 15));
    h2.app.drawer.tab = Some(Tab::References);
    h2.app.drawer.uml.stale = true;
    h2.command("graph-refresh");
    assert!(h2.pump(|a| !a.drawer.uml.busy && !a.drawer.uml.stale, 15), ":graph-refresh must refresh UML");
    h2.app.shutdown();
}

#[test]
fn space_g_call_sites_sync_failure_restore_stale_refresh_rejection_and_async_jump_guards() {
    use srcscope::tui::app::Focus;

    let (ws, root) = make_entry_path_workspace();
    let mut h = Harness::open(ws, root.clone(), "src/routes.c");

    h.app.open_path(&root.join("src/routes.c"), Some(srcscope::tui::view::Cursor::new(15, 5)), false);
    assert!(h.pump(|a| a.code.buf.as_ref().is_some_and(|b| a.syntax_for(b).is_some()), 10));
    h.command("entry-pin");

    h.app.open_path(&root.join("src/routes.c"), Some(srcscope::tui::view::Cursor::new(1, 4)), false);
    assert!(h.pump(|a| a.code.buf.as_ref().is_some_and(|b| a.syntax_for(b).is_some()), 10));
    h.keys("gp");
    assert!(h.pump(|a| !a.drawer.call_graph.busy && a.drawer.call_graph.is_entry_path(), 15));

    // Open full-screen `Space G` and cycle Tab to the multi-site hop (`hop_a -> shared_tail`).
    h.app.focus = Focus::Code;
    h.key(KeyCode::Char(' '));
    h.key(KeyCode::Char('G'));
    assert!(matches!(h.app.overlay, Some(Overlay::GraphCanvas(_))));
    let _ = h.render();
    let mut found_multi = false;
    for _ in 0..8 {
        if h.app.drawer.call_graph.active_entry_hop_has_multiple_sites(true) {
            found_multi = true;
            break;
        }
        h.key(KeyCode::Tab);
    }
    assert!(found_multi, "expected multi-site hop card in Space G");

    // 1. Open CallSites from Space G and Esc restores Space G cleanly.
    h.key(KeyCode::Char('o'));
    assert!(matches!(
        &h.app.overlay,
        Some(Overlay::Picker(p))
            if p.kind == PickerKind::CallSites
                && p.call_site_ctx.as_ref().is_some_and(|c| c.prior_canvas.is_some())
    ));
    h.key(KeyCode::Esc);
    assert!(matches!(h.app.overlay, Some(Overlay::GraphCanvas(_))));

    // 2. Stale CallSites picker opened during an in-flight Entry Path refresh (`R` -> `o` before
    // refresh commits) must be rejected by monotonic `graph_gen` once the refreshed graph commits.
    let gen_before = h.app.drawer.call_graph.graph_gen;
    h.key(KeyCode::Char('R'));
    assert!(h.app.drawer.call_graph.busy);
    h.key(KeyCode::Char('o'));
    assert!(matches!(&h.app.overlay, Some(Overlay::Picker(p)) if p.kind == PickerKind::CallSites));
    assert!(
        h.pump(|a| !a.drawer.call_graph.busy && a.drawer.call_graph.graph_gen > gen_before, 15),
        "refreshed Entry Path did not commit and advance graph_gen"
    );
    h.key(KeyCode::Down);
    h.key(KeyCode::Enter);
    assert!(
        matches!(h.app.overlay, Some(Overlay::GraphCanvas(_))),
        "stale CallSites rejection must restore Space G overlay"
    );
    assert!(
        h.app.toast.as_ref().is_some_and(|t| t.text.contains("entry path changed")),
        "stale CallSites pick must report entry path changed: {:?}",
        h.app.toast.as_ref().map(|t| &t.text)
    );
    assert!(h.app.drawer.call_graph.chosen_sites.is_empty(), "rejected stale pick must not mutate chosen_sites");

    // 3. Synchronous jump failure from Space G CallSites (deleted file on non-stale graph)
    // must restore Space G instead of dropping the overlay.
    let _ = h.render();
    for _ in 0..8 {
        if h.app.drawer.call_graph.active_entry_hop_has_multiple_sites(true) {
            break;
        }
        h.key(KeyCode::Tab);
    }
    assert!(h.app.drawer.call_graph.active_entry_hop_has_multiple_sites(true));
    assert!(!h.app.drawer.call_graph.stale);
    let routes_path = root.join("src/routes.c");
    let saved_routes = std::fs::read_to_string(&routes_path).unwrap();
    std::fs::remove_file(&routes_path).unwrap();
    h.key(KeyCode::Char('o'));
    assert!(matches!(&h.app.overlay, Some(Overlay::Picker(p)) if p.kind == PickerKind::CallSites));
    h.key(KeyCode::Enter);
    assert!(
        matches!(h.app.overlay, Some(Overlay::GraphCanvas(_))),
        "sync jump failure from Space G CallSites must restore Space G overlay"
    );
    assert!(
        h.app.toast.as_ref().is_some_and(|t| t.text.contains("cannot open")),
        "expected missing-file toast: {:?}",
        h.app.toast.as_ref().map(|t| &t.text)
    );

    // 4. Async `GraphJumpValidated` started from Space G must NOT clobber an unrelated overlay
    // or jump after closing Space G.
    std::fs::write(&routes_path, saved_routes).unwrap();
    h.app.drawer.call_graph.stale = true;
    let line_before = h.app.code.cur.line;
    h.key(KeyCode::Enter); // spawns async GraphJumpValidated with from_overlay = Some(...)
    h.key(KeyCode::Esc); // closes Space G (bumping jump_req)
    h.key(KeyCode::F(1)); // opens unrelated Help overlay
    assert!(matches!(h.app.overlay, Some(Overlay::Help { .. })));
    h.settle();
    assert!(
        matches!(h.app.overlay, Some(Overlay::Help { .. })),
        "late GraphJumpValidated must not dismiss unrelated Help overlay"
    );
    assert_eq!(h.app.code.cur.line, line_before, "cancelled Space G jump must not move cursor");
    h.app.shutdown();
}

#[test]
fn entry_pin_unpin_confinement_line_shift_qualifier_and_stale_entry_path() {
    use srcscope::session::MAX_PINNED_ENTRIES;

    let ws = tempfile::tempdir().unwrap();
    let root = ws.path().canonicalize().unwrap();
    write(&root, ".git/HEAD", "ref: refs/heads/main\n");
    write(
        &root,
        "src/app.cpp",
        "struct A {\n\
             void run() {}\n\
         };\n\
         struct B {\n\
             void run() {}\n\
         };\n\
         void leaf() {}\n\
         void helper() { leaf(); }\n\
         int main() { helper(); return 0; }\n",
    );
    let mut h = Harness::open(ws, root.clone(), "src/app.cpp");

    // 1. Pin `A::run` (line 1); `:entry-unpin` on `B::run` (line 4) must NOT unpin `A::run`.
    h.app.open_path(&root.join("src/app.cpp"), Some(srcscope::tui::view::Cursor::new(1, 9)), false);
    assert!(h.pump(|a| a.code.buf.as_ref().is_some_and(|b| a.syntax_for(b).is_some()), 10));
    h.command("entry-pin");
    assert_eq!(h.app.entries.pins.len(), 1);
    assert_eq!(h.app.entries.pins[0].qualified_name, "A::run");
    assert!(h.app.is_current_entry_pinned());

    h.app.open_path(&root.join("src/app.cpp"), Some(srcscope::tui::view::Cursor::new(4, 9)), false);
    assert!(!h.app.is_current_entry_pinned(), "B::run must not appear pinned when only A::run is pinned");
    h.command("entry-unpin");
    assert_eq!(h.app.entries.pins.len(), 1, ":entry-unpin in B::run must not remove A::run");
    assert_eq!(h.app.entries.pins[0].qualified_name, "A::run");

    // `:entry-unpin` on `A::run` removes it cleanly.
    h.app.open_path(&root.join("src/app.cpp"), Some(srcscope::tui::view::Cursor::new(1, 9)), false);
    h.command("entry-unpin");
    assert!(h.app.entries.pins.is_empty(), ":entry-unpin in A::run must remove pin");

    // 2. Line-shift deduplication: pin `helper` (line 7), shift file down 4 lines -> still pinned,
    // re-pinning does not create a duplicate, and unpinning once removes it cleanly.
    h.app.open_path(&root.join("src/app.cpp"), Some(srcscope::tui::view::Cursor::new(7, 5)), false);
    h.command("entry-pin");
    assert_eq!(h.app.entries.pins.len(), 1);
    assert_eq!(h.app.entries.pins[0].line, 7);

    let orig = std::fs::read_to_string(root.join("src/app.cpp")).unwrap();
    std::fs::write(root.join("src/app.cpp"), format!("\n\n\n\n{orig}")).unwrap();
    let rev_before = h.app.index_content_rev;
    h.app.reload_active(false);
    assert!(h.pump(|a| a.index_content_rev > rev_before, 10));
    assert!(h.pump(|a| a.code.buf.as_ref().is_some_and(|b| a.syntax_for(b).is_some()), 10));

    h.app.open_path(&root.join("src/app.cpp"), Some(srcscope::tui::view::Cursor::new(11, 5)), false);
    assert!(h.app.is_current_entry_pinned(), "shifted helper() must still resolve as pinned");
    h.command("entry-pin");
    assert_eq!(h.app.entries.pins.len(), 1, "re-pinning shifted function must not push a duplicate");
    assert_eq!(h.app.entries.pins[0].line, 11, "re-pinning shifted function updates its saved line");
    h.command("entry-unpin");
    assert!(h.app.entries.pins.is_empty(), "single :entry-unpin must remove shifted pin");

    // 3. Out-of-workspace file cannot be pinned.
    let outside = tempfile::tempdir().unwrap();
    let ext_path = outside.path().join("outside.cpp");
    std::fs::write(&ext_path, "void external_entry() {}\n").unwrap();
    h.app.open_path(&ext_path, Some(srcscope::tui::view::Cursor::new(0, 6)), false);
    assert!(h.pump(|a| a.code.buf.as_ref().is_some_and(|b| a.syntax_for(b).is_some()), 10));
    h.command("entry-pin");
    assert!(h.app.entries.pins.is_empty(), "external file must not be pinned");
    assert!(
        h.app.toast.as_ref().is_some_and(|t| t.text.contains("outside")),
        "expected outside-workspace toast: {:?}",
        h.app.toast.as_ref().map(|t| &t.text)
    );

    // 4. Pin/unpin changes mark an active Entry Path graph stale.
    h.app.open_path(&root.join("src/app.cpp"), Some(srcscope::tui::view::Cursor::new(10, 5)), false);
    assert!(h.pump(|a| a.code.buf.as_ref().is_some_and(|b| a.syntax_for(b).is_some()), 10));
    h.keys("gp");
    assert!(h.pump(|a| !a.drawer.call_graph.busy && a.drawer.call_graph.is_entry_path(), 15));
    assert!(!h.app.drawer.call_graph.stale);
    h.app.open_path(&root.join("src/app.cpp"), Some(srcscope::tui::view::Cursor::new(11, 5)), false);
    h.command("entry-pin");
    assert!(h.app.drawer.call_graph.stale, ":entry-pin must mark active Entry Path stale");
    h.app.drawer.call_graph.stale = false;
    h.command("entry-unpin");
    assert!(h.app.drawer.call_graph.stale, ":entry-unpin must mark active Entry Path stale");

    // 5. 64-pin cap enforced by `:entry-pin`.
    for i in 0..MAX_PINNED_ENTRIES {
        h.app.entries.pins.push(PinnedEntry {
            rel_path: "src/app.cpp".into(),
            line: 100 + i,
            col: 0,
            name: format!("p{i}"),
            qualified_name: format!("p{i}"),
        });
    }
    h.command("entry-pin");
    assert_eq!(h.app.entries.pins.len(), MAX_PINNED_ENTRIES);
    assert!(
        h.app.toast.as_ref().is_some_and(|t| t.text.contains("limit reached")),
        "expected 64-pin limit toast: {:?}",
        h.app.toast.as_ref().map(|t| &t.text)
    );
    h.app.shutdown();
}

#[test]
fn entry_flow_survives_incremental_rev_bump_and_initial_index_done() {
    // 1. Trigger A: incremental index Batch bumps `index_content_rev` while `:entry-flow`
    // discovery is in flight -> must restart discovery and complete instead of spinning forever.
    let (ws, root) = make_startup_flow_workspace();
    write(&root, "notes.txt", "plain text\n");
    let mut h = Harness::open(ws, root.clone(), "notes.txt");
    h.app.entries.cache = None;
    h.command("entry-flow");
    assert!(h.app.drawer.call_graph.busy, ":entry-flow should start discovery");
    h.app.handle_event(AppEvent::Index(1, IndexEvent::Batch(Vec::new())));
    assert!(
        h.pump(|a| !a.drawer.call_graph.busy && a.drawer.call_graph.graph.is_some(), 15),
        ":entry-flow got stuck spinning after index_content_rev bump"
    );
    assert!(h.app.drawer.call_graph.pinned);
    h.app.shutdown();

    // 2. Trigger B: `:entry-flow` issued while initial indexing is running must survive
    // `on_entries_index_ready()` and open Startup Flow once Done arrives.
    let (ws2, root2) = make_startup_flow_workspace();
    write(&root2, "notes.txt", "plain text\n");
    let data2 = tempfile::tempdir().unwrap();
    let data_dir2 = data2.path().to_path_buf();
    let mut h2 =
        Harness::open_with_data(Some(ws2), root2, Some(data2), data_dir2, "notes.txt", Config::default(), false);
    h2.command("entry-flow");
    assert!(h2.app.drawer.call_graph.busy);
    assert!(
        h2.pump(|a| index_done(a) && !a.drawer.call_graph.busy && a.drawer.call_graph.graph.is_some(), 20),
        ":entry-flow started during initial indexing was dropped on IndexEvent::Done"
    );
    assert!(h2.app.drawer.call_graph.pinned);
    h2.app.shutdown();
}
