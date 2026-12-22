//! Index integration tests: concurrent readers during bulk writes, a read-only second
//! instance, end-to-end multi-language indexing and ranking, fuzzy-search cancellation,
//! and an ignored scale benchmark:
//!
//! ```text
//! cargo test --release --test index_tests scale_benchmark -- --ignored --nocapture
//! ```

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use srcscope::index::arena::{Arena, ArenaSym, FileUpdate, fuzzy_symbols};
use srcscope::index::store::{IndexedFile, Store};
use srcscope::index::walker::{IndexEvent, IndexService, IndexSettings, Notify, Phase};
use srcscope::intel::{Role, Site, find_definitions};
use srcscope::model::{ExtractedSymbol, FileExtract, LanguageId, SymbolKind, Visibility, default_macro_rules};
use srcscope::nav::buffer::DiskStamp;

// ----- helpers ----------------------------------------------------------------------------

#[derive(Default)]
struct Collected {
    arena: Arena,
    files: usize,
    done: Option<(usize, usize, usize, Duration)>,
    errors: Vec<String>,
}

fn collector() -> (Notify, Arc<Mutex<Collected>>) {
    let state = Arc::new(Mutex::new(Collected::default()));
    let s = state.clone();
    let notify: Notify = Arc::new(move |e| {
        let mut st = s.lock().unwrap();
        match e {
            IndexEvent::Loaded(a) => st.arena = *a,
            IndexEvent::Batch(u) => st.arena.apply(u),
            IndexEvent::Removed(ids) => st.arena.remove(&ids),
            IndexEvent::Files(f) => st.files += f.len(),
            IndexEvent::Done { indexed, unchanged, removed, elapsed } => {
                st.done = Some((indexed, unchanged, removed, elapsed))
            }
            IndexEvent::ReadOnlyReady => {}
            IndexEvent::Error(e) => st.errors.push(e),
        }
    });
    (notify, state)
}

fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    cond()
}

fn settings(root: &Path) -> IndexSettings {
    IndexSettings {
        root: root.to_path_buf(),
        max_file_size: 4 << 20,
        excludes: Vec::new(),
        macro_rules: default_macro_rules(),
        threads: 4,
    }
}

fn write(root: &Path, rel: &str, text: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

fn synthetic_file(i: usize, syms: usize) -> IndexedFile {
    let symbols = (0..syms)
        .map(|j| ExtractedSymbol {
            name: format!("f{i}_{j}"),
            qualified_name: format!("f{i}_{j}"),
            kind: SymbolKind::Function,
            visibility: Visibility::Public,
            is_declaration: false,
            owner_type: None,
            line: j as u32 * 3,
            col: 4,
            start_line: j as u32 * 3,
            end_line: j as u32 * 3 + 2,
            signature: format!("int f{i}_{j}(int x)"),
            parent: None,
        })
        .collect();
    IndexedFile {
        rel_path: format!("d{}/f{i}.c", i % 16),
        lang: LanguageId::C,
        stamp: DiskStamp { mtime_ns: 1, size: 100 },
        line_count: (syms * 3) as u32,
        extract: FileExtract { symbols, calls: Vec::new(), imports: Vec::new(), type_relations: Vec::new() },
    }
}

/// Peak resident set size in KiB (Linux only).
fn peak_rss_kib() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|l| l.starts_with("VmHWM:"))?;
    line.split_whitespace().nth(1)?.parse().ok()
}

// ----- SQLite WAL: readers during bulk writes ---------------------------------------------

#[test]
fn readers_see_consistent_snapshots_during_bulk_writes() {
    const BATCHES: usize = 30;
    const FILES_PER_BATCH: usize = 40;
    const SYMS: usize = 12;
    let cache = tempfile::tempdir().unwrap();
    let store = Store::open_in(cache.path(), 4).unwrap();
    let mut writer = store.writer().unwrap();
    assert!(writer.is_bulk(), "an empty database starts in bulk-load mode");
    let pool = store.readers();
    let stop = Arc::new(AtomicBool::new(false));
    let readers: Vec<_> = (0..4)
        .map(|_| {
            let (pool, stop) = (pool.clone(), stop.clone());
            std::thread::spawn(move || {
                let (mut reads, mut last) = (0usize, 0i64);
                while !stop.load(Ordering::Relaxed) {
                    let conn = pool.get().unwrap().expect("database exists");
                    // One read transaction = one WAL snapshot: both counts must agree.
                    let tx = conn.unchecked_transaction().unwrap();
                    let files: i64 = tx.query_row("SELECT count(*) FROM files", [], |r| r.get(0)).unwrap();
                    let syms: i64 = tx.query_row("SELECT count(*) FROM symbols", [], |r| r.get(0)).unwrap();
                    tx.finish().unwrap();
                    assert_eq!(syms, files * SYMS as i64, "torn read: {files} files, {syms} symbols");
                    assert!(files >= last, "snapshot went backwards: {last} -> {files}");
                    last = files;
                    reads += 1;
                }
                reads
            })
        })
        .collect();
    for b in 0..BATCHES {
        let batch: Vec<IndexedFile> =
            (0..FILES_PER_BATCH).map(|k| synthetic_file(b * FILES_PER_BATCH + k, SYMS)).collect();
        writer.write_batch(&batch).unwrap();
    }
    writer.finish().unwrap();
    stop.store(true, Ordering::Relaxed);
    let reads: usize = readers.into_iter().map(|h| h.join().expect("reader panicked")).sum();
    assert!(reads > 0, "readers never ran");
    assert_eq!(writer.foreign_key_violations().unwrap(), 0);
    assert_eq!(store.load_files().unwrap().len(), BATCHES * FILES_PER_BATCH);
    let mut n = 0usize;
    store.for_each_symbol(|_| n += 1).unwrap();
    assert_eq!(n, BATCHES * FILES_PER_BATCH * SYMS);
}

#[test]
fn rewriting_a_file_replaces_its_rows() {
    let cache = tempfile::tempdir().unwrap();
    let store = Store::open_in(cache.path(), 2).unwrap();
    let mut writer = store.writer().unwrap();
    writer.write_batch(&[synthetic_file(1, 5), synthetic_file(2, 5)]).unwrap();
    writer.finish().unwrap();
    // A second writer on a non-empty database runs in incremental mode.
    drop(writer);
    let mut writer = store.writer().unwrap();
    assert!(!writer.is_bulk());
    writer.write_batch(&[synthetic_file(1, 2)]).unwrap();
    let mut n = 0usize;
    store.for_each_symbol(|_| n += 1).unwrap();
    assert_eq!(n, 7, "file 1 shrank from 5 to 2 symbols; file 2 kept 5");
    assert_eq!(writer.foreign_key_violations().unwrap(), 0);
}

// ----- shared read-only instance -----------------------------------------------------------

#[test]
fn second_instance_serves_the_index_read_only() {
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path().canonicalize().unwrap();
    write(&root, "src/a.c", "int alpha(void) { return 1; }\n");
    write(&root, "src/b.rs", "pub fn beta() {}\n");
    let cache = tempfile::tempdir().unwrap();

    let (notify, first) = collector();
    let owner = IndexService::start(settings(&root), Store::open_in(cache.path(), 2).unwrap(), notify);
    assert!(!owner.read_only);
    assert!(wait_until(Duration::from_secs(20), || first.lock().unwrap().done.is_some()), "indexing timed out");
    assert!(first.lock().unwrap().errors.is_empty(), "{:?}", first.lock().unwrap().errors);

    // While the owner is alive, a second instance must not write but can read.
    let (notify, second) = collector();
    let viewer = IndexService::start(settings(&root), Store::open_in(cache.path(), 2).unwrap(), notify);
    assert!(viewer.read_only);
    assert!(
        wait_until(Duration::from_secs(20), || viewer.progress.phase() == Phase::ReadOnly),
        "read-only instance did not settle"
    );
    let st = second.lock().unwrap();
    assert!(st.errors.is_empty(), "{:?}", st.errors);
    assert_eq!(st.files, 2, "read-only instances still list workspace files");
    assert!(st.arena.file_id("src/a.c").is_some());
    assert!(st.arena.file_id("src/b.rs").is_some());
    assert!(st.done.is_none(), "read-only instances never run an indexing pass");
}

// ----- end-to-end: real extractors, real walker, ranking -----------------------------------

fn multi_language_workspace(root: &Path) {
    write(root, "src/util.h", "#ifndef UTIL_H\n#define UTIL_H\nint helper(int x);\n#endif\n");
    write(root, "src/util.c", "#include \"util.h\"\n\nint helper(int x) {\n    return x * 2;\n}\n");
    write(
        root,
        "src/main.c",
        "#include \"util.h\"\nextern void asm_entry(void);\n\nint main(void) {\n    asm_entry();\n    return helper(2);\n}\n",
    );
    write(
        root,
        "arch/entry.S",
        "    .text\n    .globl asm_entry\n    .type asm_entry, @function\nasm_entry:\n    call helper\n1:\n    jmp 1b\n    ret\n",
    );
    write(
        root,
        "rust/lib.rs",
        "pub struct Parser {\n    pos: usize,\n}\n\nimpl Parser {\n    pub fn parse(&mut self) -> usize {\n        self.pos\n    }\n}\n\npub fn run() -> usize {\n    let mut p = Parser { pos: 0 };\n    p.parse()\n}\n",
    );
    write(
        root,
        "golang/server.go",
        "package server\n\ntype Server struct {\n\tport int\n}\n\nfunc (s *Server) Start() error {\n\treturn nil\n}\n\nfunc NewServer() *Server {\n\treturn &Server{}\n}\n",
    );
    write(
        root,
        "java/App.java",
        "package demo;\n\npublic class App {\n    private int count;\n\n    public void run() {\n        helperMethod();\n    }\n\n    void helperMethod() {}\n}\n",
    );
}

struct Found {
    rel: String,
    kind: SymbolKind,
    owner: Option<String>,
    decl: bool,
    line: u32,
}

fn lookup(arena: &Arena, name: &str) -> Vec<Found> {
    arena
        .lookup(name)
        .into_iter()
        .map(|(_, chunk, e)| Found {
            rel: arena.file(e.file_id).map(|f| f.rel_path.to_string()).unwrap_or_default(),
            kind: e.kind,
            owner: chunk.owner(e).map(str::to_string),
            decl: e.is_declaration,
            line: e.line,
        })
        .collect()
}

#[test]
fn indexes_all_core_languages_and_ranks_definitions() {
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path().canonicalize().unwrap();
    multi_language_workspace(&root);
    let cache = tempfile::tempdir().unwrap();
    let (notify, state) = collector();
    let mut svc = IndexService::start(settings(&root), Store::open_in(cache.path(), 2).unwrap(), notify);
    assert!(wait_until(Duration::from_secs(30), || state.lock().unwrap().done.is_some()), "indexing timed out");
    // Call sites are queryable while the service owns the index.
    let sites = svc.reader().call_sites("helper", 10).unwrap();
    assert!(sites.iter().any(|c| c.rel_path == "src/main.c" && c.caller.as_deref() == Some("main")), "{sites:?}");
    assert!(sites.iter().any(|c| c.rel_path == "arch/entry.S"), "assembly calls are recorded: {sites:?}");
    let imports = svc.reader().imports("src/main.c").unwrap();
    assert_eq!(imports.iter().map(|i| i.raw_path.as_str()).collect::<Vec<_>>(), vec!["util.h"]);
    svc.shutdown();
    let st = state.lock().unwrap();
    assert!(st.errors.is_empty(), "{:?}", st.errors);
    let arena = &st.arena;
    let summary = |name: &str| {
        lookup(arena, name)
            .iter()
            .map(|f| format!("{}:{} {:?} {:?} decl={}", f.rel, f.line, f.kind, f.owner, f.decl))
            .collect::<Vec<_>>()
    };

    // C: definition and prototype are both indexed and told apart.
    let helper = lookup(arena, "helper");
    assert!(helper.iter().any(|f| f.rel == "src/util.c" && !f.decl && f.line == 2), "{:?}", summary("helper"));
    assert!(helper.iter().any(|f| f.rel == "src/util.h" && f.decl), "{:?}", summary("helper"));
    // Assembly: the global label is a definition.
    let entry = lookup(arena, "asm_entry");
    assert!(
        entry
            .iter()
            .any(|f| f.rel == "arch/entry.S" && !f.decl && matches!(f.kind, SymbolKind::Function | SymbolKind::Label)),
        "{:?}",
        summary("asm_entry")
    );
    // Rust: struct and method with its owner type.
    assert!(
        lookup(arena, "Parser").iter().any(|f| f.rel == "rust/lib.rs" && f.kind == SymbolKind::Struct),
        "{:?}",
        summary("Parser")
    );
    assert!(
        lookup(arena, "parse").iter().any(|f| f.kind == SymbolKind::Method && f.owner.as_deref() == Some("Parser")),
        "{:?}",
        summary("parse")
    );
    // Go: receiver methods are owned by the receiver type.
    assert!(
        lookup(arena, "Start").iter().any(|f| f.rel == "golang/server.go" && f.owner.as_deref() == Some("Server")),
        "{:?}",
        summary("Start")
    );
    assert!(lookup(arena, "NewServer").iter().any(|f| f.kind == SymbolKind::Function), "{:?}", summary("NewServer"));
    // Java: class and owned methods.
    assert!(lookup(arena, "App").iter().any(|f| f.kind == SymbolKind::Class), "{:?}", summary("App"));
    assert!(
        lookup(arena, "run").iter().any(|f| f.rel == "java/App.java" && f.owner.as_deref() == Some("App")),
        "{:?}",
        summary("run")
    );

    // Ranking: a C call site resolves to the definition, not the imported prototype.
    let imported: HashSet<Arc<str>> = [Arc::from("src/util.h")].into_iter().collect();
    let site = |name: &'static str, from: &'static str, lang: LanguageId, decl: bool| Site {
        name,
        qualifier: None,
        role: Role::Call,
        from_rel: from,
        from_lang: lang,
        imported: &imported,
        want_declaration: decl,
    };
    let best =
        |s: Site| find_definitions(arena, &root, &s).into_iter().next().map(|c| (c.rel_path.to_string(), c.line));
    assert_eq!(best(site("helper", "src/main.c", LanguageId::C, false)), Some(("src/util.c".into(), 2)));
    assert_eq!(best(site("helper", "src/main.c", LanguageId::C, true)).map(|b| b.0), Some("src/util.h".into()));
    // C -> Assembly and Assembly -> C cross the language boundary.
    assert_eq!(best(site("asm_entry", "src/main.c", LanguageId::C, false)).map(|b| b.0), Some("arch/entry.S".into()));
    assert_eq!(
        best(site("helper", "arch/entry.S", LanguageId::Assembly, false)).map(|b| b.0),
        Some("src/util.c".into())
    );
    // Unrelated languages never answer for each other.
    let java_run = find_definitions(arena, &root, &site("run", "java/App.java", LanguageId::Java, false));
    assert!(java_run.iter().all(|c| c.lang == LanguageId::Java), "{java_run:?}");

    // The persisted index is referentially intact.
    drop(st);
    drop(svc);
    let store = Store::open_in(cache.path(), 1).unwrap();
    assert!(!store.read_only);
    assert_eq!(store.writer().unwrap().foreign_key_violations().unwrap(), 0);
}

// ----- fuzzy search cancellation -----------------------------------------------------------

fn big_arena(files: usize, per_file: usize) -> Arena {
    let mut arena = Arena::default();
    let updates = (0..files)
        .map(|i| FileUpdate {
            file_id: i as u32 + 1,
            rel_path: Arc::from(format!("d{}/f{i}.c", i % 64).as_str()),
            lang: LanguageId::C,
            symbols: (0..per_file)
                .map(|j| ArenaSym {
                    name: format!("subsystem_{i}_handler_{j}"),
                    owner: None,
                    kind: SymbolKind::Function,
                    visibility: Visibility::Public,
                    is_declaration: false,
                    line: j as u32,
                    col: 0,
                })
                .collect(),
        })
        .collect();
    arena.apply(updates);
    arena
}

#[test]
fn fuzzy_symbol_search_cancels_promptly() {
    let arena = big_arena(20_000, 10); // 200k symbols
    let snap = arena.snapshot();
    let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build().unwrap();
    let full = pool.install(|| fuzzy_symbols(&snap, "sub99hand", 50, &AtomicBool::new(false))).expect("not cancelled");
    assert!(!full.is_empty());

    let cancel = Arc::new(AtomicBool::new(false));
    let (snap2, c2) = (snap.clone(), cancel.clone());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let r = pool.install(|| fuzzy_symbols(&snap2, "sbhndlr", 50, &c2));
        let _ = tx.send((r.is_none(), Instant::now()));
    });
    std::thread::sleep(Duration::from_millis(2));
    let cancelled_at = Instant::now();
    cancel.store(true, Ordering::Relaxed);
    let (was_cancelled, returned_at) = rx.recv_timeout(Duration::from_secs(10)).expect("search hung");
    let latency = returned_at.saturating_duration_since(cancelled_at);
    eprintln!("fuzzy cancel latency: {latency:?} (cancelled={was_cancelled})");
    // A search that finished before the flag was set is fine; otherwise it must stop quickly.
    assert!(latency < Duration::from_millis(250), "cancellation took {latency:?}");
}

// ----- scale benchmark ---------------------------------------------------------------------

/// Prints ranked `gd` candidates for probes on a real tree, e.g.:
///
/// ```text
/// SRCSCOPE_PROBE_ROOT=~/src/project \
/// SRCSCOPE_PROBES='helper@src/main.c,asm_entry@src/main.c' \
///   cargo test --release --test index_tests probe_definitions -- --ignored --nocapture
/// ```
#[test]
#[ignore]
fn probe_definitions() {
    let Some(root) = std::env::var_os("SRCSCOPE_PROBE_ROOT") else {
        eprintln!("set SRCSCOPE_PROBE_ROOT and SRCSCOPE_PROBES=name@from_rel,...");
        return;
    };
    let root = std::path::PathBuf::from(root).canonicalize().unwrap();
    let probes = std::env::var("SRCSCOPE_PROBES").unwrap_or_default();
    let cache = tempfile::tempdir().unwrap();
    let (notify, state) = collector();
    let start = Instant::now();
    let mut svc = IndexService::start(settings(&root), Store::open_in(cache.path(), 2).unwrap(), notify);
    assert!(wait_until(Duration::from_secs(1800), || state.lock().unwrap().done.is_some()), "index timed out");
    svc.shutdown();
    let st = state.lock().unwrap();
    eprintln!("indexed {:?} in {:?}; {} symbols", st.done.map(|d| d.0), start.elapsed(), st.arena.live_symbols());
    for probe in probes.split(',').filter(|p| !p.is_empty()) {
        let (name, from) = probe.split_once('@').expect("probe is name@from_rel");
        let lang = srcscope::syntax::languages::detect(Path::new(from), b"");
        let imported = HashSet::new();
        let site = Site {
            name,
            qualifier: None,
            role: Role::Call,
            from_rel: from,
            from_lang: lang,
            imported: &imported,
            want_declaration: false,
        };
        let cands = find_definitions(&st.arena, &root, &site);
        let jump = srcscope::intel::should_jump(&cands);
        eprintln!(
            "{name} from {from} ({lang:?}): {} candidate(s), {}",
            cands.len(),
            if jump { "jump" } else { "picker" }
        );
        for c in cands.iter().take(5) {
            eprintln!(
                "    {:>4}  {}:{}  {:?}{}",
                c.score,
                c.rel_path,
                c.line + 1,
                c.kind,
                if c.is_declaration { " (declaration)" } else { "" }
            );
        }
    }
}

fn synth_c(i: usize, funcs: usize) -> String {
    let mut s = String::with_capacity(funcs * 64 + 64);
    s.push_str(&format!("#include \"mod{}.h\"\n\n", i % 100));
    for j in 0..funcs {
        let call = if j > 0 { format!("f{i}_{}(x)", j - 1) } else { "x".to_string() };
        s.push_str(&format!("int f{i}_{j}(int x) {{\n    return {call} + {j};\n}}\n\n"));
    }
    s
}

/// Cold/warm indexing at scale. Generates `SRCSCOPE_BENCH_FILES` (default 50,000) C files
/// with 10 functions each, or indexes an existing tree given by `SRCSCOPE_BENCH_ROOT`.
/// Uses the application's default thread budget.
#[test]
#[ignore]
fn scale_benchmark() {
    let funcs = 10;
    let mut _ws = None;
    let (root, generated) = match std::env::var_os("SRCSCOPE_BENCH_ROOT") {
        Some(r) => (std::path::PathBuf::from(r).canonicalize().unwrap(), None),
        None => {
            let files: usize =
                std::env::var("SRCSCOPE_BENCH_FILES").ok().and_then(|v| v.parse().ok()).unwrap_or(50_000);
            let ws = tempfile::tempdir().unwrap();
            let root = ws.path().canonicalize().unwrap();
            let t = Instant::now();
            for i in 0..files {
                let dir = root.join(format!("pkg{}", i / 100));
                if i % 100 == 0 {
                    std::fs::create_dir_all(&dir).unwrap();
                }
                std::fs::write(dir.join(format!("file{i}.c")), synth_c(i, funcs)).unwrap();
            }
            eprintln!("generated {files} files in {:?}", t.elapsed());
            _ws = Some(ws);
            (root, Some(files))
        }
    };
    let cache = tempfile::tempdir().unwrap();
    let perf = srcscope::config::PerformanceConfig::default();
    let threads = perf.index_threads();
    let mut s = settings(&root);
    s.threads = threads;

    // Cold index.
    let (notify, state) = collector();
    let start = Instant::now();
    let mut svc = IndexService::start(s.clone(), Store::open_in(cache.path(), 2).unwrap(), notify);
    assert!(wait_until(Duration::from_secs(1800), || state.lock().unwrap().done.is_some()), "cold index timed out");
    let cold = start.elapsed();
    svc.shutdown();
    let st = state.lock().unwrap();
    assert!(st.errors.is_empty(), "{:?}", st.errors);
    let (indexed, _, _, _) = st.done.unwrap();
    let symbols = st.arena.live_symbols();
    drop(st);
    let db_bytes: u64 = std::fs::read_dir(cache.path())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("index-v"))
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.len())
        .sum();

    // Warm start: nothing changed, so nothing is re-extracted.
    let (notify, state) = collector();
    let start = Instant::now();
    let mut svc = IndexService::start(s, Store::open_in(cache.path(), 2).unwrap(), notify);
    assert!(wait_until(Duration::from_secs(600), || state.lock().unwrap().done.is_some()), "warm start timed out");
    let warm = start.elapsed();
    svc.shutdown();
    let st = state.lock().unwrap();
    let (re_indexed, unchanged, _, _) = st.done.unwrap();

    // Interactive queries on the full arena (interactive pool size, as in the app).
    let snap = st.arena.snapshot();
    let pool = rayon::ThreadPoolBuilder::new().num_threads(perf.interactive_threads()).build().unwrap();
    let t = Instant::now();
    let hits = pool.install(|| fuzzy_symbols(&snap, "f4242_7", 50, &AtomicBool::new(false))).unwrap();
    let fuzzy = t.elapsed();
    let imported = HashSet::new();
    let t = Instant::now();
    let cands = find_definitions(
        &st.arena,
        &root,
        &Site {
            name: "f123_4",
            qualifier: None,
            role: Role::Call,
            from_rel: "pkg1/file123.c",
            from_lang: LanguageId::C,
            imported: &imported,
            want_declaration: false,
        },
    );
    let gd = t.elapsed();

    eprintln!("--- srcscope scale benchmark ({threads} index threads) ---");
    eprintln!("files indexed:   {indexed}");
    eprintln!("symbols:         {symbols}");
    eprintln!("cold index:      {cold:?} ({:.0} files/s)", indexed as f64 / cold.as_secs_f64());
    eprintln!("warm start:      {warm:?} (re-indexed {re_indexed}, unchanged {unchanged})");
    eprintln!("index on disk:   {:.1} MiB", db_bytes as f64 / (1024.0 * 1024.0));
    eprintln!("fuzzy symbol:    {fuzzy:?} ({} hits)", hits.len());
    eprintln!("gd lookup:       {gd:?} ({} candidates)", cands.len());
    if let Some(kib) = peak_rss_kib() {
        eprintln!("peak RSS:        {:.0} MiB (whole test process)", kib as f64 / 1024.0);
    }
    assert_eq!(re_indexed, 0);
    let Some(files) = generated else { return };
    assert_eq!(indexed, files);
    assert_eq!(symbols, files * funcs);
    assert_eq!(unchanged, files);
    assert_eq!(cands.first().map(|c| c.rel_path.to_string()), Some("pkg1/file123.c".into()));
}

#[cfg(unix)]
fn mkfifo(path: &Path) {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p).unwrap();
    }
    let c = CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: valid NUL-terminated path and mode bits.
    let rc = unsafe { libc::mkfifo(c.as_ptr(), 0o600) };
    assert_eq!(rc, 0, "mkfifo({}): {}", path.display(), std::io::Error::last_os_error());
}

#[cfg(unix)]
#[test]
fn git_exclude_safe_blocks_multiline_and_whitespace_worktree_fifo_traps() {
    // 1. Multi-line `.git` file pointing at a gitdir with a FIFO `info/exclude`.
    let ws1 = tempfile::tempdir().unwrap();
    let root1 = ws1.path().canonicalize().unwrap();
    let trap1 = tempfile::tempdir().unwrap();
    let gitdir1 = trap1.path().canonicalize().unwrap().join("gitdir");
    mkfifo(&gitdir1.join("info/exclude"));
    write(&root1, ".git", &format!("gitdir: {}\nextra line\n", gitdir1.display()));
    write(&root1, "a.c", "int one(void) { return 1; }\n");

    // 2. Trailing-space `.git` file pointing at a gitdir with a FIFO `info/exclude`.
    let ws2 = tempfile::tempdir().unwrap();
    let root2 = ws2.path().canonicalize().unwrap();
    let trap2 = tempfile::tempdir().unwrap();
    let gitdir2 = trap2.path().canonicalize().unwrap().join("gitdir");
    mkfifo(&gitdir2.join("info/exclude"));
    write(&root2, ".git", &format!("gitdir: {} \n", gitdir2.display()));
    write(&root2, "a.c", "int two(void) { return 2; }\n");

    // 3. Multi-line `commondir` file pointing at a common dir with a FIFO `info/exclude`.
    let ws3 = tempfile::tempdir().unwrap();
    let root3 = ws3.path().canonicalize().unwrap();
    let trap3 = tempfile::tempdir().unwrap();
    let gitdir3 = trap3.path().canonicalize().unwrap().join("worktree_gitdir");
    let common3 = trap3.path().canonicalize().unwrap().join("common_gitdir");
    mkfifo(&common3.join("info/exclude"));
    std::fs::create_dir_all(&gitdir3).unwrap();
    std::fs::write(gitdir3.join("commondir"), format!("{}\nsecond\n", common3.display())).unwrap();
    write(&root3, ".git", &format!("gitdir: {}\n", gitdir3.display()));
    write(&root3, "a.c", "int three(void) { return 3; }\n");

    for (label, root, sym) in [
        ("multiline .git", root1, "one"),
        ("trailing space .git", root2, "two"),
        ("multiline commondir", root3, "three"),
    ] {
        let cache = tempfile::tempdir().unwrap();
        let (notify, state) = collector();
        let mut svc = IndexService::start(settings(&root), Store::open_in(cache.path(), 2).unwrap(), notify);
        assert!(
            wait_until(Duration::from_secs(10), || state.lock().unwrap().done.is_some()),
            "{label}: indexing deadlocked on FIFO exclude"
        );
        svc.shutdown_and_join();
        let st = state.lock().unwrap();
        assert!(st.errors.is_empty(), "{label}: {:?}", st.errors);
        assert_eq!(st.arena.lookup(sym).len(), 1, "{label}: missing symbol {sym}");
    }
}

#[test]
fn cancel_during_single_file_reindex_does_not_delete_file_from_persistent_index() {
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path().canonicalize().unwrap();
    write(&root, "a.c", "int stable_fn(void) { return 1; }\n");
    // Make `big.c` large enough that extraction takes noticeable time, so shutdown cancels it mid-flight.
    let mut big = String::new();
    for i in 0..8_000 {
        big.push_str(&format!("int big_v1_{i}(int x) {{ return x + {i}; }}\n"));
    }
    write(&root, "big.c", &big);

    let cache = tempfile::tempdir().unwrap();
    let (notify, state) = collector();
    let mut svc = IndexService::start(settings(&root), Store::open_in(cache.path(), 2).unwrap(), notify);
    assert!(wait_until(Duration::from_secs(30), || state.lock().unwrap().done.is_some()), "initial index timed out");
    assert_eq!(state.lock().unwrap().arena.lookup("big_v1_0").len(), 1);

    let mut big2 = String::new();
    for i in 0..8_000 {
        big2.push_str(&format!("int big_v2_{i}(int x) {{ return x + {i}; }}\n"));
    }
    write(&root, "big.c", &big2);
    svc.reindex(vec![root.join("big.c")]);
    std::thread::sleep(Duration::from_millis(10));
    svc.shutdown_and_join();

    // The cancelled reindex must NEVER have deleted `big.c` from SQLite: either v1 survived
    // untouched or v2 finished atomically.
    let store = Store::open_in(cache.path(), 1).unwrap();
    let files = store.load_files().unwrap();
    assert!(files.iter().any(|f| f.rel_path == "big.c"), "cancelled reindex deleted big.c from persistent store");
    let mut syms = 0usize;
    store
        .for_each_symbol(|s| {
            if s.name == "big_v1_0" || s.name == "big_v2_0" {
                syms += 1;
            }
        })
        .unwrap();
    assert_eq!(syms, 1, "expected either old or new big.c symbols to remain intact in store");
    assert_eq!(store.writer().unwrap().foreign_key_violations().unwrap(), 0);
}

#[test]
fn corrupt_index_page_self_heals_instead_of_silently_finishing_empty() {
    for (target_obj, edit_file) in [("symbols", false), ("idx_symbols_file", true)] {
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        write(&root, "a.c", "int alpha(void) { return 1; }\n");
        write(&root, "b.c", "int beta(void) { return 2; }\n");

        let cache = tempfile::tempdir().unwrap();
        let (notify, state) = collector();
        let mut svc = IndexService::start(settings(&root), Store::open_in(cache.path(), 2).unwrap(), notify);
        assert!(
            wait_until(Duration::from_secs(20), || state.lock().unwrap().done.is_some()),
            "{target_obj}: cold index timed out"
        );
        svc.shutdown_and_join();
        drop(state);

        // Corrupt a non-header B-tree page while keeping page 1 intact, so `Store::open_in`
        // succeeds and corruption is discovered only during warm load or incremental update.
        let db_path = cache.path().join(format!(
            "index-v{}-{}.db",
            srcscope::index::store::SCHEMA_VERSION,
            srcscope::index::store::EXTRACTOR_VERSION
        ));
        let (page_size, rootpage): (i64, i64) = {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
            let ps: i64 = conn.query_row("PRAGMA page_size", [], |r| r.get(0)).unwrap();
            let rp: i64 = conn
                .query_row("SELECT rootpage FROM sqlite_master WHERE name = ?1", [target_obj], |r| r.get(0))
                .unwrap();
            (ps, rp)
        };
        assert!(rootpage > 1, "{target_obj}: expected non-header rootpage");
        let mut raw = std::fs::read(&db_path).unwrap();
        let start = ((rootpage - 1) * page_size) as usize;
        let end = (rootpage * page_size) as usize;
        assert!(end <= raw.len(), "{target_obj}: page out of range: {end} > {}", raw.len());
        raw[start..end].fill(0xFF);
        std::fs::write(&db_path, &raw).unwrap();

        if edit_file {
            write(&root, "a.c", "int alpha(void) { return 42; }\nint gamma(void) { return 3; }\n");
        }

        // Warm start must detect corruption, wipe and rebuild the DB, and restore all symbols.
        let (notify, state) = collector();
        let mut svc = IndexService::start(settings(&root), Store::open_in(cache.path(), 2).unwrap(), notify);
        assert!(
            wait_until(Duration::from_secs(20), || state.lock().unwrap().done.is_some()),
            "{target_obj}: self-heal timed out"
        );
        svc.shutdown_and_join();
        let st = state.lock().unwrap();
        assert!(st.errors.is_empty(), "{target_obj}: self-heal reported errors: {:?}", st.errors);
        assert_eq!(st.arena.lookup("alpha").len(), 1, "{target_obj}: alpha missing after self-heal");
        assert_eq!(st.arena.lookup("beta").len(), 1, "{target_obj}: beta missing after self-heal");
        if edit_file {
            assert_eq!(st.arena.lookup("gamma").len(), 1, "{target_obj}: gamma missing after self-heal");
        }
    }
}

#[test]
fn cancellable_writer_respects_cancel_before_write_batch_and_finish() {
    let cache = tempfile::tempdir().unwrap();
    let store = Store::open_in(cache.path(), 1).unwrap();
    let cancel = Arc::new(AtomicBool::new(false));
    let mut writer = store.writer_cancellable(cancel.clone()).unwrap();
    let batch: Vec<IndexedFile> = (0..400).map(|i| synthetic_file(i, 100)).collect();
    writer.write_batch(&batch).unwrap();

    cancel.store(true, Ordering::Relaxed);
    let t0 = Instant::now();
    let batch_err = writer.write_batch(&[synthetic_file(999, 10)]);
    assert!(batch_err.is_err(), "cancelled write_batch must fail immediately");
    assert!(t0.elapsed() < Duration::from_millis(200), "cancelled write_batch took {:?}", t0.elapsed());

    let t1 = Instant::now();
    let finish_err = writer.finish();
    assert!(finish_err.is_err(), "cancelled finish() must fail instead of building lookup indexes");
    assert!(t1.elapsed() < Duration::from_millis(200), "cancelled finish() took {:?}", t1.elapsed());
}

#[test]
fn corrupt_page_hit_during_full_walk_flush_still_self_heals() {
    for target_obj in ["idx_symbols_name", "call_edges", "file_imports"] {
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        write(&root, "a.c", "#include \"b.h\"\nint alpha(void) { return beta(); }\n");
        write(&root, "b.c", "int beta(void) { return 2; }\n");

        let cache = tempfile::tempdir().unwrap();
        let (notify, state) = collector();
        let mut svc = IndexService::start(settings(&root), Store::open_in(cache.path(), 2).unwrap(), notify);
        assert!(wait_until(Duration::from_secs(20), || state.lock().unwrap().done.is_some()));
        svc.shutdown_and_join();
        drop(state);

        let db_path = cache.path().join(format!(
            "index-v{}-{}.db",
            srcscope::index::store::SCHEMA_VERSION,
            srcscope::index::store::EXTRACTOR_VERSION
        ));
        let (page_size, rootpage): (i64, i64) = {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
            let ps: i64 = conn.query_row("PRAGMA page_size", [], |r| r.get(0)).unwrap();
            let rp: i64 = conn
                .query_row("SELECT rootpage FROM sqlite_master WHERE name = ?1", [target_obj], |r| r.get(0))
                .unwrap();
            (ps, rp)
        };
        assert!(rootpage > 1);
        let mut raw = std::fs::read(&db_path).unwrap();
        let start = ((rootpage - 1) * page_size) as usize;
        let end = (rootpage * page_size) as usize;
        raw[start..end].fill(0xFF);
        std::fs::write(&db_path, &raw).unwrap();

        // Modify a.c so warm start reaches `full_walk -> flush -> write_batch`.
        write(&root, "a.c", "#include \"b.h\"\nint alpha(void) { return beta(); }\nint gamma(void) { return 3; }\n");

        let (notify, state) = collector();
        let mut svc = IndexService::start(settings(&root), Store::open_in(cache.path(), 2).unwrap(), notify);
        let done = wait_until(Duration::from_secs(10), || state.lock().unwrap().done.is_some());
        let phase = svc.progress.phase();
        svc.shutdown_and_join();
        let st = state.lock().unwrap();
        assert!(done, "{target_obj}: self-heal did not run (phase={phase:?}, errors={:?})", st.errors);
        assert!(st.errors.is_empty(), "{target_obj}: unexpected errors: {:?}", st.errors);
        assert_eq!(st.arena.lookup("gamma").len(), 1, "{target_obj}: gamma missing after self-heal");
    }
}

#[test]
fn shutdown_and_join_cancels_promptly_while_wal_checkpoint_waits_on_reader() {
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path().canonicalize().unwrap();
    write(&root, "a.c", "int alpha(void) { return 1; }\n");

    let cache = tempfile::tempdir().unwrap();
    let store = Store::open_in(cache.path(), 2).unwrap();
    {
        let mut w = store.writer().unwrap();
        w.finish().unwrap();
    }
    // Hold an active WAL read transaction (like a second read-only srcscope instance).
    let reader =
        rusqlite::Connection::open_with_flags(&store.db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    reader.execute_batch("BEGIN DEFERRED; SELECT count(*) FROM files;").unwrap();

    let (notify, state) = collector();
    let mut svc = IndexService::start(settings(&root), store, notify);
    assert!(
        wait_until(Duration::from_secs(5), || !state.lock().unwrap().arena.lookup("alpha").is_empty()),
        "batch never flushed"
    );
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(svc.progress.phase(), Phase::Walking);

    let t0 = Instant::now();
    svc.shutdown_and_join();
    let elapsed = t0.elapsed();
    drop(reader);
    assert!(
        elapsed < Duration::from_millis(500),
        "shutdown_and_join blocked for {elapsed:?} while wal_checkpoint waited on an active reader"
    );
}

#[cfg(unix)]
#[test]
fn git_exclude_safe_blocks_bare_cr_worktree_and_commondir_fifo_traps() {
    use srcscope::index::walker::{ignore_files_safe, walk_builder};

    // 1. `.git` ending in bare `\r` (without `\n`).
    let ws1 = tempfile::tempdir().unwrap();
    let root1 = ws1.path().canonicalize().unwrap();
    let trap1 = tempfile::tempdir().unwrap();
    let gd1 = trap1.path().canonicalize().unwrap().join("gd_cr\r");
    mkfifo(&gd1.join("commondir"));
    std::fs::write(root1.join(".git"), format!("gitdir: {}", gd1.display())).unwrap();
    write(&root1, "a.c", "int one(void) { return 1; }\n");

    // 2. `commondir` ending in bare `\r` (without `\n`).
    let ws2 = tempfile::tempdir().unwrap();
    let root2 = ws2.path().canonicalize().unwrap();
    let trap2 = tempfile::tempdir().unwrap();
    let gd2 = trap2.path().canonicalize().unwrap().join("worktree_gd");
    let common2 = trap2.path().canonicalize().unwrap().join("common_cr\r");
    std::fs::create_dir_all(&gd2).unwrap();
    mkfifo(&common2.join("info/exclude"));
    std::fs::write(gd2.join("commondir"), format!("{}", common2.display())).unwrap();
    std::fs::write(root2.join(".git"), format!("gitdir: {}\n", gd2.display())).unwrap();
    write(&root2, "b.c", "int two(void) { return 2; }\n");

    for (label, root, fifo, expected) in [
        ("bare-CR .git", root1, gd1.join("commondir"), "a.c"),
        ("bare-CR commondir", root2, common2.join("info/exclude"), "b.c"),
    ] {
        let safe = ignore_files_safe(&root);
        let (tx, rx) = std::sync::mpsc::channel();
        let r = root.clone();
        std::thread::spawn(move || {
            let seen: Vec<String> = walk_builder(&r, &[], 1)
                .build()
                .flatten()
                .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
                .map(|e| srcscope::workspace::rel_path(&r, e.path()))
                .collect();
            let _ = tx.send(seen);
        });
        let res = rx.recv_timeout(Duration::from_secs(2));
        if res.is_err() {
            let _ = std::fs::OpenOptions::new().write(true).open(&fifo);
        }
        assert!(!safe, "{label}: ignore_files_safe wrongly returned true");
        assert_eq!(res.unwrap_or_else(|_| panic!("{label}: walk_builder hung on FIFO")), vec![expected]);
    }
}
