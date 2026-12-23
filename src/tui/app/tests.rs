use super::navigation::local_label_at;
use super::*;
use crate::index::search::Hit;
use crate::index::walker::Phase;
use crate::model::LanguageId;

#[test]
fn detects_local_label_tokens() {
    assert_eq!(local_label_at("  b.ne 1f", 8), Some((7, 9)));
    assert_eq!(local_label_at("  cbnz x0, 12b", 12), Some((11, 14)));
    assert_eq!(local_label_at("  bl foo", 6), None);
    // A cursor past (or inside) a trailing multi-byte character must not panic.
    assert_eq!(local_label_at("start:\t# café", 14), None);
    assert_eq!(local_label_at("start:\t# café", 13), None);
    assert_eq!(local_label_at("", 3), None);
}

#[test]
fn result_list_filters_and_hides_comments() {
    use crate::index::search::RefKind;
    let hit = |p: &str, text: &str, c: Option<bool>, rk: Option<RefKind>| Hit {
        rel_path: Arc::from(p),
        line: 0,
        col: 0,
        text: text.into(),
        in_comment_or_string: c,
        ref_kind: rk,
    };
    let mut l = ResultList {
        hits: vec![
            hit("src/a.c", "foo = 1", Some(false), Some(RefKind::Write)),
            hit("tests/t.c", "foo()", None, None),
            hit("src/b.c", "// foo", Some(true), None),
            hit("src/c.c", "x = foo", Some(false), Some(RefKind::Read)),
        ],
        ..Default::default()
    };
    l.rebuild_view(true);
    assert_eq!(l.view, vec![0, 1, 3]);
    assert_eq!(l.hidden, 1);
    l.ref_filter = RefFilter::Writes;
    l.rebuild_view(true);
    assert_eq!(l.view, vec![0]);
    l.ref_filter = RefFilter::Reads;
    l.rebuild_view(true);
    assert_eq!(l.view, vec![3]);
    l.ref_filter = RefFilter::All;
    l.filter = "!tests/".into();
    l.rebuild_view(true);
    assert_eq!(l.view, vec![0, 3]);
    l.filter = "b.c".into();
    l.rebuild_view(false);
    assert_eq!(l.view, vec![2]);
}

#[test]
fn index_done_compacts_off_ui_thread_and_replays_concurrent_updates() {
    use crate::index::arena::{ArenaSym, FileUpdate};
    use crate::model::{SymbolKind, Visibility};
    use std::sync::mpsc;

    let ws = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let root = ws.path().canonicalize().unwrap();
    std::fs::create_dir(root.join(".git")).unwrap();
    std::fs::write(root.join("a.c"), "int a(void) { return 0; }\n").unwrap();
    let target = crate::workspace::resolve_target(Some(root.to_str().unwrap()), &root).unwrap();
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
    // Drain the initial index, including every queued event: the progress flag reads Done
    // before the last batches (and the final `Done` event) are delivered.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !(matches!(app.index_progress(), Some((Phase::Done, ..))) && app.index_summary.is_some())
        && Instant::now() < deadline
    {
        if let Ok(ev) = rx.recv_timeout(Duration::from_millis(10)) {
            app.handle_event(ev);
        }
    }
    let mk_sym = |name: String, line: u32| ArenaSym {
        name,
        owner: None,
        kind: SymbolKind::Function,
        visibility: Visibility::Public,
        is_declaration: false,
        line,
        col: 0,
    };
    let mk_update = |id: u32, path: &str, prefix: &str, count: usize| FileUpdate {
        file_id: id,
        rel_path: Arc::from(path),
        lang: LanguageId::C,
        symbols: (0..count).map(|i| mk_sym(format!("{prefix}_{i}"), i as u32)).collect(),
    };
    // Populate > 50,000 dead entries so `needs_compaction()` triggers on `Done`.
    for id in 10..60u32 {
        app.arena.apply(vec![mk_update(id, &format!("f{id}.c"), &format!("dead_{id}"), 1_200)]);
    }
    let remove_ids: Vec<u32> = (10..60u32).collect();
    app.arena.remove(&remove_ids);
    app.arena.apply(vec![mk_update(100, "live.c", "kept", 500)]);
    assert!(app.arena.needs_compaction());

    let cur_gen = app.index_gen;
    let t = Instant::now();
    app.handle_event(AppEvent::Index(
        cur_gen,
        IndexEvent::Done { indexed: 1, unchanged: 0, removed: 50, elapsed: Duration::from_millis(10) },
    ));
    let stall = Duration::from_millis(if cfg!(debug_assertions) { 500 } else { 100 });
    assert!(t.elapsed() < stall, "Done stalled UI thread: {:?}", t.elapsed());
    assert!(app.compact_pending.is_some(), "expected background compaction to start");

    // Stale events from an older generation are ignored.
    app.handle_event(AppEvent::Index(
        cur_gen.saturating_sub(1),
        IndexEvent::Batch(vec![mk_update(200, "stale.c", "stale_sym", 1)]),
    ));
    assert!(app.arena.lookup("stale_sym_0").is_empty());

    // An update arriving while compaction is in flight must survive the swap.
    app.handle_event(AppEvent::Index(cur_gen, IndexEvent::Batch(vec![mk_update(101, "during.c", "concurrent", 2)])));

    let deadline = Instant::now() + Duration::from_secs(10);
    while app.compact_pending.is_some() && Instant::now() < deadline {
        if let Ok(ev) = rx.recv_timeout(Duration::from_millis(10)) {
            app.handle_event(ev);
        }
    }
    assert!(app.compact_pending.is_none(), "background compaction did not finish");
    assert!(!app.arena.needs_compaction());
    assert_eq!(app.arena.lookup("kept_0").len(), 1);
    assert_eq!(app.arena.lookup("concurrent_0").len(), 1);
    assert!(app.arena.lookup("dead_10_0").is_empty());
}

// ----- helpers for the tests below ------------------------------------------------------

struct TestApp {
    _ws: tempfile::TempDir,
    data: tempfile::TempDir,
    root: PathBuf,
    app: App,
    rx: std::sync::mpsc::Receiver<AppEvent>,
}

/// An app over a fresh workspace holding `files`, opened at `open`, after the initial index
/// finished and every queued event was handled.
fn test_app(files: &[(&str, &str)], open: &str) -> TestApp {
    let ws = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let root = ws.path().canonicalize().unwrap();
    std::fs::create_dir(root.join(".git")).unwrap();
    for (rel, text) in files {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }
    let target = crate::workspace::resolve_target(Some(root.join(open).to_str().unwrap()), &root).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let app = App::new(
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
    let mut t = TestApp { _ws: ws, data, root, app, rx };
    assert!(
        t.pump(|a| matches!(a.index_progress(), Some((Phase::Done, ..))) && a.index_summary.is_some()),
        "index did not finish"
    );
    t
}

impl TestApp {
    fn pump(&mut self, until: impl Fn(&App) -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if until(&self.app) {
                return true;
            }
            if let Ok(ev) = self.rx.recv_timeout(Duration::from_millis(10)) {
                self.app.handle_event(ev);
            }
        }
        until(&self.app)
    }

    fn screen(&mut self, w: u16, h: u16) -> String {
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
        term.draw(|f| crate::tui::render::draw(f, &mut self.app)).unwrap();
        let buf = term.backend().buffer().clone();
        (0..h).map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>() + "\n").collect()
    }
}

// ----- caches, background work, and :reindex -------------------------------------------

#[test]
fn sticky_cache_hits_invalidates_and_stays_bounded() {
    let mut c = StickyCache::default();
    assert_eq!(c.headers(1, 7, (0, 3)), None);
    c.store_headers((0, 3), vec![2]);
    assert_eq!(c.headers(1, 7, (0, 3)), Some(vec![2]), "same revision and parse result: hit");
    assert_eq!(c.headers(1, 7, (5, 3)), None, "another window: miss");
    assert_eq!(c.headers(1, 8, (0, 3)), None, "a re-parse of the same revision invalidates");
    c.store_headers((0, 3), vec![4]);
    assert_eq!(c.headers(2, 8, (0, 3)), None, "a new buffer revision invalidates");
    c.store_spans(4, Vec::new());
    assert!(c.spans(2, 8, 4).is_some());
    assert!(c.spans(2, 0, 4).is_none(), "losing the parse result invalidates");
    for i in 0..=StickyCache::LIMIT {
        c.store_headers((i, 3), vec![i]);
        c.store_spans(i, Vec::new());
    }
    assert_eq!(c.headers(2, 0, (0, 3)), None, "the oldest window is evicted first");
    assert_eq!(c.headers(2, 0, (StickyCache::LIMIT, 3)), Some(vec![StickyCache::LIMIT]));
    assert!(c.spans(2, 0, 0).is_none());
    assert!(c.spans(2, 0, StickyCache::LIMIT).is_some());
    assert!(c.headers.len() <= StickyCache::LIMIT && c.spans.len() <= StickyCache::LIMIT);
}

/// A parse result cut short by its deadline has no tree, so no sticky headers. When a full
/// parse of the same buffer revision replaces it, the headers must appear without waiting
/// for the window to move.
#[test]
fn a_reparse_of_the_same_revision_refreshes_sticky_headers() {
    let mut body = String::from("fn long_function(v: &[u32]) -> u32 {\n    let mut acc = 0;\n");
    for i in 0..60 {
        body.push_str(&format!("    acc += v[0] * {i};\n"));
    }
    body.push_str("    acc\n}\n");
    let mut t = test_app(&[("lib/long.rs", &body)], "lib/long.rs");
    let buf = t.app.code.buf.clone().unwrap();
    // Let the initial parse land (so no parse of this revision is still in flight), then
    // replace it with a tree-less result for the same revision.
    assert!(t.pump(|a| a.syntax_for(&buf).is_some_and(|s| s.tree.is_some())), "parse did not finish");
    t.app.insert_syntax(
        buf.path.clone(),
        Arc::new(SyntaxInfo {
            id: SyntaxInfo::next_id(),
            rev: buf.rev,
            tree: None,
            extract: Default::default(),
            asm: None,
            imported: HashSet::new(),
            approx_bytes: 0,
        }),
    );
    t.app.code.top = 30;
    t.app.code.cur = Cursor::new(31, 4);
    let screen = t.screen(100, 20);
    assert!(!screen.contains("fn long_function"), "no tree, so no sticky header yet:\n{screen}");
    // The full parse arrives for the same revision.
    t.app.remove_syntax(&buf.path);
    t.app.ensure_syntax(&buf);
    assert!(t.pump(|a| a.syntax_for(&buf).is_some_and(|s| s.tree.is_some())), "parse did not finish");
    let screen = t.screen(100, 20);
    assert!(screen.contains("fn long_function"), "the sticky header must follow the new parse:\n{screen}");
}

#[test]
fn tick_keeps_redrawing_while_the_index_restarts() {
    let mut t = test_app(&[("a.c", "int a(void) { return 0; }\n")], "a.c");
    t.app.restart_index(false);
    assert!(t.app.index_restarting());
    t.app.dirty = false;
    t.app.tick();
    assert!(t.app.dirty, "the status-bar spinner must keep moving during a restart");
    let s = t.screen(200, 20);
    assert!(s.contains("restarting index"), "{s}");
    assert!(t.pump(|a| !a.index_restarting() && a.index_summary.is_some()), "restart did not finish");
}

#[test]
fn large_file_lists_are_sorted_off_the_ui_thread_and_stale_results_are_ignored() {
    let mut t = test_app(&[("a.c", "int a(void) { return 0; }\n")], "a.c");
    let index_gen = t.app.index_gen;
    let mut list: Vec<Arc<str>> = (0..20_500).rev().map(|i| Arc::from(format!("gen/f{i:05}.c").as_str())).collect();
    list.push(Arc::from("gen/f00007.c"));
    t.app.handle_event(AppEvent::Index(index_gen, IndexEvent::Files(list)));
    assert!(!t.app.files_sorted);
    let done = IndexEvent::Done { indexed: 0, unchanged: 1, removed: 0, elapsed: Duration::ZERO };
    t.app.handle_event(AppEvent::Index(index_gen, done));
    assert!(!t.app.files_sorted, "more than 20,000 files are sorted on the background pool");
    assert!(t.pump(|a| a.files_sorted), "background sort did not report back");
    assert!(t.app.files.windows(2).all(|w| w[0] < w[1]), "sorted and deduplicated");
    assert!(t.app.files.iter().any(|f| f.as_ref() == "a.c"));
    let count = t.app.files.len();

    // A result for another generation, or for a list that has grown since, is dropped.
    t.app.handle_event(AppEvent::Index(
        index_gen,
        IndexEvent::Files(vec![Arc::from("zz/new.c"), Arc::from("aa/new.c")]),
    ));
    assert!(!t.app.files_sorted);
    let stale = |n| (0..n).map(|i| Arc::from(format!("stale{i}").as_str())).collect::<Vec<Arc<str>>>();
    t.app.handle_event(AppEvent::FilesSorted { index_gen, count, files: stale(count) });
    t.app.handle_event(AppEvent::FilesSorted { index_gen: index_gen + 1, count: count + 2, files: stale(count + 2) });
    assert!(!t.app.files_sorted && t.app.files.iter().all(|f| !f.starts_with("stale")), "stale results ignored");
    assert_eq!(t.app.files.last().map(|f| f.as_ref()), Some("aa/new.c"), "the unsorted list is kept");
}

#[test]
fn quitting_during_a_reindex_tells_the_helper_not_to_reopen_the_store() {
    let mut t = test_app(&[("a.c", "int a(void) { return 0; }\n")], "a.c");
    t.app.restart_index(true);
    let abort = t.app.restart.as_ref().map(|r| r.abort.clone()).expect("a restart is in flight");
    t.app.shutdown();
    // The helper checks this flag after stopping the old service (`reopen_after_stop`).
    assert!(abort.load(std::sync::atomic::Ordering::Relaxed), "shutdown must abort the in-flight restart");
    assert!(!t.app.index_restarting());
    assert!(t.app.index_progress().is_none(), "no index service is left running");
}

/// A second srcscope on the same workspace cannot write the index; it opens it read-only
/// and says so instead of failing.
#[test]
fn a_second_instance_opens_the_index_read_only_and_says_so() {
    let first = test_app(&[("a.c", "int alpha(void) { return 1; }\n")], "a.c");
    let target = crate::workspace::resolve_target(Some(first.root.join("a.c").to_str().unwrap()), &first.root).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let mut second = App::new(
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
            data_dir: Some(first.data.path().to_path_buf()),
            no_lsp: false,
            trust_lsp: false,
        },
        tx,
    );
    assert!(second.index_read_only);
    assert_eq!(
        second.toast.as_ref().map(|t| (t.level, t.text.as_str())),
        Some((Level::Warn, "another srcscope owns this index; opened read-only"))
    );
    // It still loads what the first instance indexed.
    let deadline = Instant::now() + Duration::from_secs(20);
    while second.arena.lookup("alpha").is_empty() && Instant::now() < deadline {
        if let Ok(ev) = rx.recv_timeout(Duration::from_millis(10)) {
            second.handle_event(ev);
        }
    }
    assert_eq!(second.arena.lookup("alpha").len(), 1);
}

#[test]
fn entry_path_refresh_guards_phase_failed_and_index_ready_ignores_racy_atomic() {
    use std::sync::atomic::Ordering;

    let mut t = test_app(&[("a.c", "void leaf(void) {}\nint main(void) { leaf(); return 0; }\n")], "a.c");

    // #7.6: `index_ready_for_full_discovery` must NOT trust the racy `Progress` atomic
    // before the UI has processed `IndexEvent::Done` / `ReadOnlyReady`.
    assert_eq!(t.app.index_progress().unwrap().0, Phase::Done);
    t.app.index_initial_done = false;
    assert!(
        !t.app.index_ready_for_full_discovery(),
        "must rely on index_initial_done rather than the racy Progress atomic"
    );

    // #7.4: `queue_entry_path_refresh` must bail out on `Phase::Failed` instead of hanging
    // permanently on `"Waiting for index…"`.
    t.app.entries.cache = None;
    t.app.index.as_ref().unwrap().progress.phase.store(Phase::Failed as u8, Ordering::Relaxed);
    t.app.queue_entry_path_refresh(None, "a.c".into(), 0, LanguageId::C, None, None);
    assert!(!t.app.drawer.call_graph.busy, "failed index must not leave drawer stuck busy");
    assert!(t.app.entries.pending_path.is_none(), "failed index must not queue pending_path");
    assert!(
        t.app.toast.as_ref().is_some_and(|m| m.text.contains("index failed")),
        "expected failed-index toast, got: {:?}",
        t.app.toast.as_ref().map(|m| &m.text)
    );

    // `:entry-flow` also guards `Phase::Failed` and `IndexEvent::Error` clears waiting_for_index flow.
    t.app.entry_flow_command();
    assert!(!t.app.drawer.call_graph.busy);
    assert!(t.app.entries.pending_flow.is_none());
    assert!(t.app.toast.as_ref().is_some_and(|m| m.text.contains("index failed")));

    t.app.index.as_ref().unwrap().progress.phase.store(Phase::Walking as u8, Ordering::Relaxed);
    t.app.layout.drawer = true;
    t.app.drawer.tab = Some(Tab::CallGraph);
    let err_tok = t.app.reserve_call_graph_owner();
    t.app.entries.pending_flow =
        Some(entries::PendingEntryFlow { owner_token: err_tok, index_gen: t.app.index_gen, waiting_for_index: true });
    t.app.drawer.call_graph.busy = true;
    t.app.drawer.call_graph.busy_label = Some("Waiting for index…");
    t.app.handle_event(AppEvent::Index(t.app.index_gen, IndexEvent::Error("boom".into())));
    assert!(!t.app.drawer.call_graph.busy, "IndexEvent::Error must clear waiting_for_index pending_flow");
    assert!(t.app.drawer.call_graph.busy_label.is_none());
    assert!(t.app.entries.pending_flow.is_none());
    assert!(t.app.drawer.call_graph.error.as_deref().is_some_and(|e| e.contains("boom")));

    // #7.3: `on_entries_index_ready` must preserve an active `pending_flow` across
    // `invalidate_entries(true)` and complete Startup Flow.
    t.app.index.as_ref().unwrap().progress.phase.store(Phase::Done as u8, Ordering::Relaxed);
    t.app.drawer.call_graph.error = None;
    let tok = t.app.reserve_call_graph_owner();
    t.app.entries.pending_flow =
        Some(entries::PendingEntryFlow { owner_token: tok, index_gen: t.app.index_gen, waiting_for_index: true });
    t.app.drawer.call_graph.busy = true;
    t.app.on_entries_index_ready();
    assert!(
        t.app.entries.pending_flow.as_ref().is_some_and(|pf| !pf.waiting_for_index),
        "on_entries_index_ready must preserve pending_flow and clear waiting_for_index"
    );
    assert!(t.app.drawer.call_graph.busy);
    assert!(
        t.pump(|a| !a.drawer.call_graph.busy && a.drawer.call_graph.graph.is_some()),
        "preserved pending_flow did not complete after index ready"
    );
    assert!(t.app.drawer.call_graph.pinned);
    t.app.shutdown();
}

#[test]
fn lsp_backed_call_graph_stale_jump_validates_relaxed_name_and_line() {
    use crate::graph::model::{CallDir, Graph, GraphKind, GraphNode, NodeTarget};
    use crate::model::{SymbolKind, Visibility};

    let mut t =
        test_app(&[("a.c", "int alpha(void) { return 1; }\n"), ("b.c", "int beta(void) { return 2; }\n")], "b.c");

    // Simulate an LSP-backed Call Graph node whose `qualified_name`, `kind`, and `col`
    // differ from tree-sitter extraction (`detail::alpha`, `Method`, col 0 vs `alpha`, `Function`, col 4).
    let node = GraphNode {
        id: 0,
        symbol_id: None,
        name: "alpha".into(),
        qualified_name: "detail::alpha".into(),
        kind: SymbolKind::Method,
        visibility: Visibility::Unknown,
        lang: LanguageId::C,
        target: Some(NodeTarget { rel_path: "a.c".into(), line: 0, col: 0, symbol_id: None }),
        fields: Vec::new(),
        methods: Vec::new(),
        candidates: Vec::new(),
        external: false,
    };
    let graph = Graph {
        title: "Call Graph: alpha".into(),
        kind: GraphKind::CallGraph { dir: CallDir::Callees },
        depth: 1,
        roots: vec![0],
        nodes: vec![node],
        edges: Vec::new(),
        capped: HashMap::new(),
        notes: Vec::new(),
        exact_server: Some("clangd"),
        deepened: HashSet::new(),
        collapsed: HashSet::new(),
        entry_paths: None,
    };
    t.app.layout.drawer = true;
    t.app.drawer.tab = Some(Tab::CallGraph);
    t.app.drawer.call_graph.graph = Some(graph);
    t.app.drawer.call_graph.rebuild_rows();
    t.app.drawer.call_graph.stale = true;

    // Untouched LSP node must pass revalidation and jump despite metadata differences.
    t.app.open_selected_graph_row(Tab::CallGraph, false);
    assert!(
        t.pump(|a| a.code.buf.as_ref().is_some_and(|b| b.path.ends_with("a.c"))),
        "unchanged LSP-backed node must not be falsely rejected on stale jump"
    );

    // Shifting `alpha` down 4 lines must still be detected and blocked.
    std::fs::write(t.root.join("a.c"), "\n\n\n\nint alpha(void) { return 1; }\n").unwrap();
    t.app.open_path(&t.root.join("b.c"), None, false);
    t.app.toast = None;
    t.app.open_selected_graph_row(Tab::CallGraph, false);
    assert!(
        t.pump(|a| a.toast.as_ref().is_some_and(|m| m.text.contains("moved or disappeared"))),
        "moved LSP-backed node must still be rejected"
    );
    assert!(
        t.app.code.buf.as_ref().is_some_and(|b| b.path.ends_with("b.c")),
        "rejected stale LSP jump must leave cursor in b.c"
    );
    t.app.shutdown();
}
