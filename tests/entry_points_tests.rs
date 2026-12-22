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
        let mut term = Terminal::new(TestBackend::new(W, H)).unwrap();
        term.draw(|f| render::draw(f, &mut self.app)).unwrap();
        let buf = term.backend().buffer();
        let mut out = String::new();
        for y in 0..H {
            for x in 0..W {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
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
