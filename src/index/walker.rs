//! Background index service: parallel workspace walk, extraction, and the single SQLite writer.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ignore::{WalkBuilder, WalkState};

use crate::index::arena::{Arena, ArenaSym, FileUpdate};
use crate::index::store::{FileRow, IndexReader, IndexedFile, Store, Writer};
use crate::model::{FileExtract, LanguageId, MacroRule, SymbolKind, Visibility};
use crate::nav::buffer::DiskStamp;
use crate::syntax::{self, languages};

/// Files per write transaction (also the arena publishing granularity). Short
/// transactions keep the walker threads busy while the writer commits.
const BATCH_FILES: usize = 1000;
/// Extracted rows (symbols, calls, imports) per write transaction; bounds memory when
/// files are large (generated bindings, amalgamated sources).
const BATCH_ROWS: usize = 200_000;
/// Extracted files that may wait for the writer; walker threads block beyond this.
const IN_FLIGHT_FILES: usize = 2048;
/// Extracted rows that may wait for the writer (memory bound for dense files); walker
/// threads block beyond this. Larger than `BATCH_ROWS` plus the largest possible file, so
/// the writer can always reach its next flush.
const IN_FLIGHT_ROWS: usize = 2 * BATCH_ROWS;
/// Maximum delay before a partial batch is written, so results appear quickly.
const BATCH_INTERVAL: Duration = Duration::from_millis(400);

/// Counts work admitted into the walker-to-writer pipeline and blocks producers while it
/// exceeds a capacity. An item larger than the capacity is admitted when the pipeline is
/// empty, so progress never stalls.
struct WeightGate {
    used: Mutex<usize>,
    freed: Condvar,
    capacity: usize,
}

impl WeightGate {
    fn new(capacity: usize) -> WeightGate {
        WeightGate { used: Mutex::new(0), freed: Condvar::new(), capacity }
    }

    /// Waits until `weight` fits. Returns `false` (admitting nothing) if `stopped()`
    /// becomes true while waiting.
    fn acquire(&self, weight: usize, stopped: impl Fn() -> bool) -> bool {
        let mut used = self.used.lock().unwrap_or_else(|e| e.into_inner());
        while *used > 0 && used.saturating_add(weight) > self.capacity {
            if stopped() {
                return false;
            }
            used = self.freed.wait_timeout(used, Duration::from_millis(20)).unwrap_or_else(|e| e.into_inner()).0;
        }
        *used = used.saturating_add(weight);
        true
    }

    fn release(&self, weight: usize) {
        let mut used = self.used.lock().unwrap_or_else(|e| e.into_inner());
        *used = used.saturating_sub(weight);
        self.freed.notify_all();
    }
}

/// Pipeline weight of an extracted file: its rows plus one for the file itself.
fn weight(f: &IndexedFile) -> usize {
    1 + f.extract.symbols.len() + f.extract.calls.len() + f.extract.imports.len() + f.extract.type_relations.len()
}

/// Back-pressure and batching of the walker-to-writer pipeline in `full_walk`. Production
/// uses `Pipeline::default()`; tests pass a tiny gate and a short interval to exercise
/// back-pressure on a few small files.
struct Pipeline {
    /// Bounds the rows waiting for the writer (`IN_FLIGHT_ROWS`).
    gate: Arc<WeightGate>,
    /// Maximum delay before a partial batch is written (`BATCH_INTERVAL`).
    batch_interval: Duration,
}

impl Default for Pipeline {
    fn default() -> Pipeline {
        Pipeline { gate: Arc::new(WeightGate::new(IN_FLIGHT_ROWS)), batch_interval: BATCH_INTERVAL }
    }
}

#[derive(Clone, Debug)]
pub struct IndexSettings {
    pub root: PathBuf,
    pub max_file_size: u64,
    pub excludes: Vec<String>,
    pub macro_rules: Vec<MacroRule>,
    pub threads: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Phase {
    Starting = 0,
    Loading = 1,
    Walking = 2,
    Done = 3,
    ReadOnly = 4,
    Failed = 5,
}

/// Counters read by the status bar.
#[derive(Debug, Default)]
pub struct Progress {
    pub phase: AtomicU8,
    pub seen: AtomicUsize,
    pub indexed: AtomicUsize,
    pub unchanged: AtomicUsize,
}

impl Progress {
    pub fn phase(&self) -> Phase {
        match self.phase.load(Ordering::Relaxed) {
            1 => Phase::Loading,
            2 => Phase::Walking,
            3 => Phase::Done,
            4 => Phase::ReadOnly,
            5 => Phase::Failed,
            _ => Phase::Starting,
        }
    }

    fn set(&self, p: Phase) {
        self.phase.store(p as u8, Ordering::Relaxed);
    }
}

pub enum IndexEvent {
    /// Arena loaded from the persistent index.
    Loaded(Box<Arena>),
    Batch(Vec<FileUpdate>),
    Removed(Vec<u32>),
    /// More workspace file paths (all files, not only indexed ones).
    Files(Vec<Arc<str>>),
    Done {
        indexed: usize,
        unchanged: usize,
        removed: usize,
        elapsed: Duration,
    },
    /// Initial read-only arena load and workspace file listing completed.
    ReadOnlyReady,
    Error(String),
}

pub type Notify = Arc<dyn Fn(IndexEvent) + Send + Sync>;

enum Command {
    Files(Vec<PathBuf>),
    Shutdown,
}

pub struct IndexService {
    cmd: Sender<Command>,
    cancel: Arc<AtomicBool>,
    interrupts: Arc<Mutex<Vec<rusqlite::InterruptHandle>>>,
    pub progress: Arc<Progress>,
    pub read_only: bool,
    reader: IndexReader,
    handle: Option<JoinHandle<()>>,
}

impl IndexService {
    pub fn start(settings: IndexSettings, store: Store, notify: Notify) -> IndexService {
        let (tx, rx) = mpsc::channel();
        let progress = Arc::new(Progress::default());
        let cancel = Arc::new(AtomicBool::new(false));
        let interrupts = Arc::new(Mutex::new(Vec::new()));
        let read_only = store.read_only;
        let reader = store.reader();
        let (p, c, ir) = (progress.clone(), cancel.clone(), interrupts.clone());
        let handle = std::thread::Builder::new()
            .name("srcscope-index".into())
            .spawn(move || run(settings, store, notify, rx, p, c, ir))
            .expect("spawn index thread");
        IndexService { cmd: tx, cancel, interrupts, progress, read_only, reader, handle: Some(handle) }
    }

    /// Read-only queries (call sites, imports) against this service's index.
    pub fn reader(&self) -> IndexReader {
        self.reader.clone()
    }

    /// Re-indexes specific files (after an external edit).
    pub fn reindex(&self, paths: Vec<PathBuf>) {
        let _ = self.cmd.send(Command::Files(paths));
    }

    fn interrupt_handles(&self) {
        let handles = self.interrupts.lock().unwrap_or_else(|e| e.into_inner());
        for h in handles.iter() {
            h.interrupt();
        }
    }

    fn request_stop(&self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.interrupt_handles();
        let _ = self.cmd.send(Command::Shutdown);
    }

    /// Stops the service, waiting briefly for the current transaction to finish.
    pub fn shutdown(&mut self) {
        self.request_stop();
        if let Some(h) = self.handle.take() {
            let deadline = Instant::now() + Duration::from_millis(800);
            while !h.is_finished() && Instant::now() < deadline {
                self.interrupt_handles();
                std::thread::sleep(Duration::from_millis(10));
            }
            if h.is_finished() {
                let _ = h.join();
            }
        }
    }

    /// Stops the service and waits until its thread exits, guaranteeing `index.lock` is
    /// released before the same process reopens the store (e.g. `:reindex`).
    pub fn shutdown_and_join(&mut self) {
        self.request_stop();
        if let Some(h) = self.handle.take() {
            // Re-fire SQLite interrupts periodically in case a statement started right
            // after the initial signal (e.g. inside `busy_timeout` or `wal_checkpoint`).
            while !h.is_finished() {
                self.interrupt_handles();
                std::thread::sleep(Duration::from_millis(5));
            }
            let _ = h.join();
        }
    }
}

impl Drop for IndexService {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Ignore files (`.gitignore`, `.ignore`, `.srcscopeignore`) larger than this are not read.
const MAX_IGNORE_FILE_BYTES: u64 = 4 << 20;
const IGNORE_FILE_NAMES: [&str; 3] = [".gitignore", ".ignore", ".srcscopeignore"];

fn safe_optional_ignore_file(path: &Path) -> bool {
    match std::fs::metadata(path) {
        Ok(m) => m.is_file() && m.len() <= MAX_IGNORE_FILE_BYTES,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

fn single_utf8_line(bytes: &[u8]) -> Option<&str> {
    let text = std::str::from_utf8(bytes).ok()?;
    // Match `BufRead::lines()`, which only strips `\r\n` or `\n` (never a bare trailing `\r`).
    let text = text.strip_suffix("\r\n").or_else(|| text.strip_suffix('\n')).unwrap_or(text);
    (!text.contains('\n') && !text.contains('\r')).then_some(text)
}

fn validate_gitdir_candidate(gd: &Path) -> bool {
    if !safe_optional_ignore_file(&gd.join("info/exclude")) {
        return false;
    }
    let commondir_file = gd.join("commondir");
    if std::fs::symlink_metadata(&commondir_file).is_ok() {
        if !safe_optional_ignore_file(&commondir_file) {
            return false;
        }
        let Ok(Some((cbytes, _))) = crate::nav::buffer::read_regular_text(&commondir_file, 65_536) else {
            return false;
        };
        let Some(craw) = single_utf8_line(&cbytes) else {
            return false;
        };
        if craw.is_empty() || craw != craw.trim() {
            return false;
        }
        // Check both `ignore` 0.4's resolution (`starts_with('.')` -> relative to gitdir,
        // else process-CWD-relative) and standard gitdir-relative resolution.
        let ignore_common = if craw.starts_with('.') { gd.join(craw) } else { PathBuf::from(craw) };
        if !safe_optional_ignore_file(&ignore_common.join("info/exclude")) {
            return false;
        }
        let rel_common = gd.join(craw);
        if rel_common != ignore_common && !safe_optional_ignore_file(&rel_common.join("info/exclude")) {
            return false;
        }
    }
    true
}

/// Checks `.git` (directory or worktree file), its `info/exclude`, and any worktree
/// `commondir/info/exclude` so `ignore`'s `git_exclude` cannot open a FIFO or device.
/// Mirrors `ignore` 0.4's `resolve_git_commondir` (including CWD-relative resolution) and
/// rejects ambiguous multi-line or non-UTF-8 `.git`/`commondir` files conservatively.
fn git_exclude_safe(dir: &Path) -> bool {
    let git_path = dir.join(".git");
    if std::fs::symlink_metadata(&git_path).is_err() {
        return true;
    }
    let Ok(meta) = std::fs::metadata(&git_path) else {
        return false;
    };
    if meta.is_dir() {
        return safe_optional_ignore_file(&git_path.join("info/exclude"));
    }
    if !meta.is_file() || meta.len() > MAX_IGNORE_FILE_BYTES {
        return false;
    }
    let Ok(Some((bytes, _))) = crate::nav::buffer::read_regular_text(&git_path, 65_536) else {
        return false;
    };
    let Some(first) = single_utf8_line(&bytes) else {
        return false;
    };
    let Some(raw) = first.strip_prefix("gitdir: ") else {
        return !first.trim_start().starts_with("gitdir:");
    };
    if raw.is_empty() || raw != raw.trim() {
        return false;
    }
    // Check both `ignore` 0.4's process-CWD-relative resolution and standard dir-relative.
    let cwd_gd = PathBuf::from(raw);
    if !validate_gitdir_candidate(&cwd_gd) {
        return false;
    }
    let dir_gd = dir.join(raw);
    dir_gd == cwd_gd || validate_gitdir_candidate(&dir_gd)
}

/// True when the ignore and git-exclude files in `dir` are safe to read. The walker reads
/// them without size limits, and a repository can commit `.gitignore -> /dev/zero`,
/// `.git/info/exclude` as a FIFO, or a `.git` worktree pointing to a FIFO, which would
/// hang or exhaust memory.
pub fn ignore_files_safe(dir: &Path) -> bool {
    IGNORE_FILE_NAMES.iter().all(|name| safe_optional_ignore_file(&dir.join(name))) && git_exclude_safe(dir)
}

/// Walk configuration shared by indexing, search, and the file tree.
pub fn walk_builder(root: &Path, excludes: &[String], threads: usize) -> WalkBuilder {
    let mut b = WalkBuilder::new(root);
    b.hidden(true).follow_links(false).require_git(false).git_global(true).threads(threads.max(1));
    if root.ancestors().all(ignore_files_safe) {
        b.git_ignore(true).git_exclude(true).add_custom_ignore_filename(".srcscopeignore");
    } else {
        // Unsafe ignore or git-exclude files at the root or above it: read no repo ignore files.
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            log::warn!(
                "ignore files at or above {} are not regular files of reasonable size; .gitignore rules are not applied",
                root.display()
            );
        });
        b.git_ignore(false).git_exclude(false).ignore(false).parents(false);
    }
    // Never descend into a directory whose ignore or git-exclude files are unsafe to read.
    b.filter_entry(|e| {
        let safe = !e.file_type().is_some_and(|t| t.is_dir()) || ignore_files_safe(e.path());
        if !safe {
            log::debug!("skipping {}: unsafe ignore or git-exclude file", e.path().display());
        }
        safe
    });
    if !excludes.is_empty() {
        let mut ob = ignore::overrides::OverrideBuilder::new(root);
        for g in excludes {
            let _ = ob.add(&format!("!{g}"));
        }
        if let Ok(o) = ob.build() {
            b.overrides(o);
        }
    }
    b
}

enum WritableAttempt {
    Done(Writer),
    Cancelled,
    Corrupt(anyhow::Error),
    Failed { msg: String, list_files: bool },
}

fn run_writable_once(
    settings: &IndexSettings,
    store: &Store,
    notify: &Notify,
    progress: &Arc<Progress>,
    cancel: &Arc<AtomicBool>,
    interrupts: &Arc<Mutex<Vec<rusqlite::InterruptHandle>>>,
) -> WritableAttempt {
    let mut writer = match store.writer_cancellable(cancel.clone()) {
        Ok(w) => w,
        Err(e) if cancel.load(Ordering::Relaxed) || crate::index::store::is_interrupted_sqlite_error(&e) => {
            return WritableAttempt::Cancelled;
        }
        Err(e) if crate::index::store::is_corrupt_sqlite_error(&e) => return WritableAttempt::Corrupt(e),
        Err(e) => return WritableAttempt::Failed { msg: format!("index unavailable: {e:#}"), list_files: true },
    };
    {
        let mut slot = interrupts.lock().unwrap_or_else(|e| e.into_inner());
        slot.push(writer.interrupt_handle());
        if cancel.load(Ordering::Relaxed) {
            for h in slot.iter() {
                h.interrupt();
            }
            return WritableAttempt::Cancelled;
        }
    }
    let started = Instant::now();
    let existing = match writer.existing_files() {
        Ok(m) => m,
        Err(e) if cancel.load(Ordering::Relaxed) || crate::index::store::is_interrupted_sqlite_error(&e) => {
            return WritableAttempt::Cancelled;
        }
        Err(e) if crate::index::store::is_corrupt_sqlite_error(&e) => return WritableAttempt::Corrupt(e),
        Err(e) => return WritableAttempt::Failed { msg: format!("index read failed: {e:#}"), list_files: true },
    };
    if !existing.is_empty() {
        match load_arena_cancellable(store, cancel, interrupts) {
            Ok(Some(arena)) => notify(IndexEvent::Loaded(Box::new(arena))),
            Ok(None) => return WritableAttempt::Cancelled,
            Err(e) if crate::index::store::is_corrupt_sqlite_error(&e) => return WritableAttempt::Corrupt(e),
            Err(e) => {
                // Never proceed into `full_walk` with a non-empty `existing` map when the
                // arena failed to load, or unchanged files would leave the arena empty.
                return WritableAttempt::Failed { msg: format!("index read failed: {e:#}"), list_files: true };
            }
        }
    } else {
        notify(IndexEvent::Loaded(Box::default()));
    }
    if cancel.load(Ordering::Relaxed) {
        return WritableAttempt::Cancelled;
    }
    progress.set(Phase::Walking);
    let walked = full_walk(settings, &mut writer, existing, notify, progress, cancel, Pipeline::default());
    let (indexed, unchanged, removed) = match walked {
        Ok(stats) => stats,
        Err(e) if cancel.load(Ordering::Relaxed) || crate::index::store::is_interrupted_sqlite_error(&e) => {
            return WritableAttempt::Cancelled;
        }
        Err(e) if crate::index::store::is_corrupt_sqlite_error(&e) => return WritableAttempt::Corrupt(e),
        Err(e) => return WritableAttempt::Failed { msg: format!("indexing failed: {e:#}"), list_files: false },
    };
    if cancel.load(Ordering::Relaxed) {
        return WritableAttempt::Cancelled;
    }
    if let Err(e) = writer.finish() {
        if cancel.load(Ordering::Relaxed) || crate::index::store::is_interrupted_sqlite_error(&e) {
            return WritableAttempt::Cancelled;
        }
        if crate::index::store::is_corrupt_sqlite_error(&e) {
            return WritableAttempt::Corrupt(e);
        }
        return WritableAttempt::Failed { msg: format!("index finalize failed: {e:#}"), list_files: false };
    }
    progress.set(Phase::Done);
    notify(IndexEvent::Done { indexed, unchanged, removed, elapsed: started.elapsed() });
    WritableAttempt::Done(writer)
}

fn run(
    settings: IndexSettings,
    store: Store,
    notify: Notify,
    rx: Receiver<Command>,
    progress: Arc<Progress>,
    cancel: Arc<AtomicBool>,
    interrupts: Arc<Mutex<Vec<rusqlite::InterruptHandle>>>,
) {
    // This thread is the single SQLite writer; background work yields to the UI.
    crate::util::lower_thread_priority();
    progress.set(Phase::Loading);
    if store.read_only {
        match load_arena_cancellable(&store, &cancel, &interrupts) {
            Ok(Some(arena)) => notify(IndexEvent::Loaded(Box::new(arena))),
            Ok(None) => return,
            Err(e) => {
                progress.set(Phase::Failed);
                notify(IndexEvent::Error(format!("index read failed: {e:#}")));
                list_files(&settings, &notify, &cancel);
                if !cancel.load(Ordering::Relaxed) {
                    wait_for_shutdown(rx);
                }
                return;
            }
        }
        list_files(&settings, &notify, &cancel);
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        progress.set(Phase::ReadOnly);
        notify(IndexEvent::ReadOnlyReady);
        wait_for_shutdown(rx);
        return;
    }
    let mut writer = match run_writable_once(&settings, &store, &notify, &progress, &cancel, &interrupts) {
        WritableAttempt::Done(w) => w,
        WritableAttempt::Cancelled => return,
        WritableAttempt::Corrupt(first_err) => {
            log::warn!("index database is corrupt; rebuilding it: {first_err:#}");
            // Self-heal once when a data or index page outside page 1 is corrupted.
            if let Err(reset_err) = store.reset_corrupt() {
                progress.set(Phase::Failed);
                notify(IndexEvent::Error(format!("index corrupt ({first_err:#}); reset failed: {reset_err:#}")));
                list_files(&settings, &notify, &cancel);
                if !cancel.load(Ordering::Relaxed) {
                    wait_for_shutdown(rx);
                }
                return;
            }
            progress.seen.store(0, Ordering::Relaxed);
            progress.indexed.store(0, Ordering::Relaxed);
            progress.unchanged.store(0, Ordering::Relaxed);
            progress.set(Phase::Loading);
            match run_writable_once(&settings, &store, &notify, &progress, &cancel, &interrupts) {
                WritableAttempt::Done(w) => w,
                WritableAttempt::Cancelled => return,
                WritableAttempt::Corrupt(e) => {
                    progress.set(Phase::Failed);
                    notify(IndexEvent::Error(format!("indexing failed: {e:#}")));
                    if !cancel.load(Ordering::Relaxed) {
                        wait_for_shutdown(rx);
                    }
                    return;
                }
                WritableAttempt::Failed { msg, list_files: should_list } => {
                    progress.set(Phase::Failed);
                    notify(IndexEvent::Error(msg));
                    if should_list {
                        list_files(&settings, &notify, &cancel);
                    }
                    if !cancel.load(Ordering::Relaxed) {
                        wait_for_shutdown(rx);
                    }
                    return;
                }
            }
        }
        WritableAttempt::Failed { msg, list_files: should_list } => {
            progress.set(Phase::Failed);
            notify(IndexEvent::Error(msg));
            if should_list {
                list_files(&settings, &notify, &cancel);
            }
            if !cancel.load(Ordering::Relaxed) {
                wait_for_shutdown(rx);
            }
            return;
        }
    };
    // Serve single-file re-index requests until shutdown.
    let mut parsers = Parsers::default();
    while let Ok(cmd) = rx.recv() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        match cmd {
            Command::Shutdown => break,
            Command::Files(paths) => {
                if let Err(e) = reindex_files(&settings, &mut writer, &paths, &mut parsers, &notify, &cancel) {
                    if cancel.load(Ordering::Relaxed) || crate::index::store::is_interrupted_sqlite_error(&e) {
                        break;
                    }
                    notify(IndexEvent::Error(format!("re-index failed: {e:#}")));
                }
            }
        }
    }
}

fn wait_for_shutdown(rx: Receiver<Command>) {
    while let Ok(cmd) = rx.recv() {
        if matches!(cmd, Command::Shutdown) {
            break;
        }
    }
}

/// Builds the arena from the persistent index in a single consistent transaction.
/// Returns `Ok(None)` if `cancel` is signalled while reading.
fn load_arena_cancellable(
    store: &Store,
    cancel: &Arc<AtomicBool>,
    interrupts: &Mutex<Vec<rusqlite::InterruptHandle>>,
) -> anyhow::Result<Option<Arena>> {
    let mut arena = Arena::default();
    let mut batch: Vec<FileUpdate> = Vec::new();
    let mut current: Option<FileUpdate> = None;
    let mut pending = 0usize;
    let flush_file = |cur: &mut Option<FileUpdate>, batch: &mut Vec<FileUpdate>| {
        if let Some(u) = cur.take() {
            batch.push(u);
        }
    };
    let Some(files) = store.read_all_cancellable(cancel, interrupts, |files, row| {
        let id = row.file_id as u32;
        if current.as_ref().map(|c| c.file_id) != Some(id) {
            flush_file(&mut current, &mut batch);
            // Apply in chunks, but only between files: all of a file's symbols must arrive
            // in one update, because a second update for the same file id bumps its
            // generation and would hide the first part.
            if pending >= 65_536 {
                arena.apply(std::mem::take(&mut batch));
                pending = 0;
            }
            if let Some(f) = files.get(&row.file_id) {
                current = Some(FileUpdate {
                    file_id: id,
                    rel_path: Arc::from(f.rel_path.as_str()),
                    lang: f.lang,
                    symbols: Vec::new(),
                });
            }
        }
        if let Some(cur) = current.as_mut()
            && let Some(kind) = SymbolKind::from_u8(row.kind)
        {
            cur.symbols.push(ArenaSym {
                name: row.name,
                owner: row.owner_type,
                kind,
                visibility: Visibility::from_u8(row.visibility),
                is_declaration: row.is_declaration,
                line: row.line,
                col: row.col,
            });
            pending += 1;
        }
    })?
    else {
        return Ok(None);
    };
    flush_file(&mut current, &mut batch);
    // Files without symbols still need entries so the path maps to an id.
    let with_symbols: HashSet<u32> = batch.iter().map(|u| u.file_id).collect();
    for f in files.values() {
        let id = f.id as u32;
        if arena.file_id(&f.rel_path).is_none() && !with_symbols.contains(&id) {
            batch.push(FileUpdate {
                file_id: id,
                rel_path: Arc::from(f.rel_path.as_str()),
                lang: f.lang,
                symbols: Vec::new(),
            });
        }
    }
    arena.apply(batch);
    Ok(Some(arena))
}

#[cfg(test)]
fn load_arena(store: &Store) -> anyhow::Result<Arena> {
    let cancel = Arc::new(AtomicBool::new(false));
    let interrupts = Mutex::new(Vec::new());
    Ok(load_arena_cancellable(store, &cancel, &interrupts)?.unwrap_or_default())
}

enum Work {
    Indexed(IndexedFile),
    Unchanged(i64),
    Files(Vec<Arc<str>>),
}

fn full_walk(
    settings: &IndexSettings,
    writer: &mut Writer,
    existing: HashMap<String, FileRow>,
    notify: &Notify,
    progress: &Arc<Progress>,
    cancel: &Arc<AtomicBool>,
    pipeline: Pipeline,
) -> anyhow::Result<(usize, usize, usize)> {
    let Pipeline { gate, batch_interval } = pipeline;
    let existing = Arc::new(existing);
    let (tx, rx) = mpsc::sync_channel::<Work>(IN_FLIGHT_FILES);
    // Walk-local stop flag so a flush error halts worker threads without mutating the
    // service-wide `cancel` flag (which would suppress corrupt-DB self-healing).
    let walk_stop = Arc::new(AtomicBool::new(false));
    let walker = {
        let (settings, existing, progress, cancel, walk_stop, gate) =
            (settings.clone(), existing.clone(), progress.clone(), cancel.clone(), walk_stop.clone(), gate.clone());
        std::thread::Builder::new()
            .name("srcscope-walk".into())
            .spawn(move || walk(&settings, &existing, tx, &progress, &cancel, &walk_stop, &gate))?
    };
    let mut seen: HashSet<i64> = HashSet::new();
    let mut pending: Vec<IndexedFile> = Vec::new();
    let mut last_flush = Instant::now();
    let (mut indexed, mut unchanged) = (0usize, 0usize);
    let mut pending_rows = 0usize;
    let mut pending_weight = 0usize;
    loop {
        if cancel.load(Ordering::Relaxed) {
            drop(rx);
            let _ = walker.join();
            return Ok((indexed, unchanged, 0));
        }
        match rx.recv_timeout(batch_interval) {
            Ok(Work::Indexed(f)) => {
                pending_rows += f.extract.symbols.len()
                    + f.extract.calls.len()
                    + f.extract.imports.len()
                    + f.extract.type_relations.len();
                pending_weight += weight(&f);
                pending.push(f);
            }
            Ok(Work::Unchanged(id)) => {
                seen.insert(id);
                unchanged += 1;
            }
            Ok(Work::Files(list)) => notify(IndexEvent::Files(list)),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        if cancel.load(Ordering::Relaxed) {
            drop(rx);
            let _ = walker.join();
            return Ok((indexed, unchanged, 0));
        }
        if pending.len() >= BATCH_FILES
            || pending_rows >= BATCH_ROWS
            || (!pending.is_empty() && last_flush.elapsed() >= batch_interval)
        {
            match flush(writer, &mut pending, &mut seen, notify) {
                Ok(n) => indexed += n,
                Err(e) => {
                    walk_stop.store(true, Ordering::Relaxed);
                    drop(rx);
                    let _ = walker.join();
                    return Err(e);
                }
            }
            gate.release(std::mem::take(&mut pending_weight));
            pending_rows = 0;
            last_flush = Instant::now();
        }
    }
    if cancel.load(Ordering::Relaxed) {
        let _ = walker.join();
        return Ok((indexed, unchanged, 0));
    }
    match flush(writer, &mut pending, &mut seen, notify) {
        Ok(n) => indexed += n,
        Err(e) => {
            walk_stop.store(true, Ordering::Relaxed);
            let _ = walker.join();
            return Err(e);
        }
    }
    // A walker panic means the walk is incomplete: files it never reached must not be
    // treated as deleted.
    let walk_complete = walker.join().is_ok();
    if cancel.load(Ordering::Relaxed) || !walk_complete {
        return Ok((indexed, unchanged, 0));
    }
    let removed: Vec<i64> = existing.values().map(|f| f.id).filter(|id| !seen.contains(id)).collect();
    if !removed.is_empty() {
        writer.delete_files(&removed)?;
        notify(IndexEvent::Removed(removed.iter().map(|&id| id as u32).collect()));
    }
    Ok((indexed, unchanged, removed.len()))
}

fn flush(
    writer: &mut Writer,
    pending: &mut Vec<IndexedFile>,
    seen: &mut HashSet<i64>,
    notify: &Notify,
) -> anyhow::Result<usize> {
    if pending.is_empty() {
        return Ok(0);
    }
    let files = std::mem::take(pending);
    let ids = writer.write_batch(&files)?;
    seen.extend(ids.iter().copied());
    let updates = files.into_iter().zip(ids).map(|(f, id)| to_update(f, id)).collect::<Vec<_>>();
    let n = updates.len();
    notify(IndexEvent::Batch(updates));
    Ok(n)
}

fn to_update(f: IndexedFile, id: i64) -> FileUpdate {
    FileUpdate {
        file_id: id as u32,
        rel_path: Arc::from(f.rel_path.as_str()),
        lang: f.lang,
        symbols: f
            .extract
            .symbols
            .into_iter()
            .map(|s| ArenaSym {
                name: s.name,
                owner: s.owner_type,
                kind: s.kind,
                visibility: s.visibility,
                is_declaration: s.is_declaration,
                line: s.line,
                col: s.col,
            })
            .collect(),
    }
}

/// Tree-sitter parsers reused by one worker thread.
#[derive(Default)]
pub struct Parsers {
    map: HashMap<LanguageId, tree_sitter::Parser>,
}

impl Parsers {
    pub fn parse(&mut self, lang: LanguageId, src: &[u8]) -> Option<tree_sitter::Tree> {
        self.parse_cancellable(lang, src, None)
    }

    pub fn parse_cancellable(
        &mut self,
        lang: LanguageId,
        src: &[u8],
        cancel: Option<&AtomicBool>,
    ) -> Option<tree_sitter::Tree> {
        let parser = match self.map.entry(lang) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(v) => {
                let mut p = tree_sitter::Parser::new();
                p.set_language(&languages::ts_language(lang)?).ok()?;
                v.insert(p)
            }
        };
        languages::parse_with_deadline(parser, lang, src, Instant::now() + languages::DEFAULT_PARSE_BUDGET, cancel)
    }
}

/// Extracts symbols from file text, if the language is indexed.
pub fn extract_text(
    lang: LanguageId,
    text: &str,
    rules: &[MacroRule],
    parsers: &mut Parsers,
) -> (Option<tree_sitter::Tree>, FileExtract) {
    extract_text_cancellable(lang, text, rules, parsers, None)
}

fn extract_text_cancellable(
    lang: LanguageId,
    text: &str,
    rules: &[MacroRule],
    parsers: &mut Parsers,
    cancel: Option<&AtomicBool>,
) -> (Option<tree_sitter::Tree>, FileExtract) {
    if lang == LanguageId::Assembly {
        return (None, syntax::asm::scan(text));
    }
    if !lang.has_tree_sitter() {
        return (None, FileExtract::default());
    }
    let Some(tree) = parsers.parse_cancellable(lang, text.as_bytes(), cancel) else {
        log::debug!("{} parse skipped (time budget, cancellation, or unsafe input)", lang.name());
        return (None, FileExtract::default());
    };
    let extract = if lang.is_indexed() {
        syntax::extract::extract(lang, &tree, text.as_bytes(), &syntax::extract::ExtractOptions { macro_rules: rules })
    } else {
        FileExtract::default()
    };
    (Some(tree), extract)
}

/// True when the file name (or a 2-byte shebang sniff on extensionless files) could be an
/// indexed language (cheap pre-filter before reading the full file).
fn maybe_indexed(path: &Path) -> bool {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    if ext == "inc" || languages::from_extension(ext).is_some_and(LanguageId::is_indexed) {
        return true;
    }
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if matches!(name, ".bashrc" | ".bash_profile" | ".bash_aliases" | ".profile" | ".zshrc" | "PKGBUILD") {
        return true;
    }
    if ext.is_empty()
        && let Ok((mut file, meta)) = crate::nav::buffer::open_regular(path)
        && meta.len() >= 2
    {
        use std::io::Read;
        let mut head = [0u8; 2];
        return file.read_exact(&mut head).is_ok() && &head == b"#!";
    }
    false
}

enum ExtractResult {
    Indexed(IndexedFile),
    Skip,
    Cancelled,
}

fn read_and_extract(
    path: &Path,
    rel: &str,
    settings: &IndexSettings,
    parsers: &mut Parsers,
    cancel: Option<&AtomicBool>,
) -> ExtractResult {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return ExtractResult::Cancelled;
    }
    let Some((bytes, stamp)) = crate::nav::buffer::read_regular_text(path, settings.max_file_size).ok().flatten()
    else {
        return ExtractResult::Skip;
    };
    let head = &bytes[..bytes.len().min(8192)];
    let lang = languages::detect(path, head);
    if !lang.is_indexed() {
        return ExtractResult::Skip;
    }
    let text = String::from_utf8_lossy(&bytes);
    let (_, extract) = extract_text_cancellable(lang, &text, &settings.macro_rules, parsers, cancel);
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return ExtractResult::Cancelled;
    }
    let line_count = u32::try_from(text.lines().count().max(1)).unwrap_or(u32::MAX);
    ExtractResult::Indexed(IndexedFile { rel_path: rel.to_string(), lang, stamp, line_count, extract })
}

fn walk(
    settings: &IndexSettings,
    existing: &HashMap<String, FileRow>,
    tx: SyncSender<Work>,
    progress: &Progress,
    cancel: &AtomicBool,
    walk_stop: &AtomicBool,
    gate: &WeightGate,
) {
    let mut builder = VisitorBuilder { settings, existing, tx, progress, cancel, walk_stop, gate };
    walk_builder(&settings.root, &settings.excludes, settings.threads).build_parallel().visit(&mut builder);
}

struct VisitorBuilder<'s> {
    settings: &'s IndexSettings,
    existing: &'s HashMap<String, FileRow>,
    tx: SyncSender<Work>,
    progress: &'s Progress,
    cancel: &'s AtomicBool,
    walk_stop: &'s AtomicBool,
    gate: &'s WeightGate,
}

impl<'s> ignore::ParallelVisitorBuilder<'s> for VisitorBuilder<'s> {
    fn build(&mut self) -> Box<dyn ignore::ParallelVisitor + 's> {
        Box::new(Visitor {
            settings: self.settings,
            existing: self.existing,
            tx: self.tx.clone(),
            progress: self.progress,
            cancel: self.cancel,
            walk_stop: self.walk_stop,
            gate: self.gate,
            parsers: Parsers::default(),
            listed: Vec::new(),
            lowered: false,
        })
    }
}

/// Per-thread walker state: its own parsers and a buffer of listed paths that is
/// flushed in batches and when the thread finishes.
struct Visitor<'s> {
    settings: &'s IndexSettings,
    existing: &'s HashMap<String, FileRow>,
    tx: SyncSender<Work>,
    progress: &'s Progress,
    cancel: &'s AtomicBool,
    walk_stop: &'s AtomicBool,
    gate: &'s WeightGate,
    parsers: Parsers,
    listed: Vec<Arc<str>>,
    /// `build()` runs on the spawning thread, so priority is lowered on the first visit.
    lowered: bool,
}

impl Visitor<'_> {
    fn stopped(&self) -> bool {
        self.cancel.load(Ordering::Relaxed) || self.walk_stop.load(Ordering::Relaxed)
    }

    fn send(&self, w: Work) -> WalkState {
        if self.tx.send(w).is_ok() { WalkState::Continue } else { WalkState::Quit }
    }
}

impl ignore::ParallelVisitor for Visitor<'_> {
    fn visit(&mut self, entry: Result<ignore::DirEntry, ignore::Error>) -> WalkState {
        if !self.lowered {
            self.lowered = true;
            crate::util::lower_thread_priority();
        }
        if self.stopped() {
            return WalkState::Quit;
        }
        let Ok(entry) = entry else { return WalkState::Continue };
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            return WalkState::Continue;
        }
        let path = entry.path();
        let rel = crate::workspace::rel_path(&self.settings.root, path);
        self.progress.seen.fetch_add(1, Ordering::Relaxed);
        self.listed.push(Arc::from(rel.as_str()));
        if self.listed.len() >= 4096 {
            let list = std::mem::take(&mut self.listed);
            if self.send(Work::Files(list)) == WalkState::Quit {
                return WalkState::Quit;
            }
        }
        if !maybe_indexed(path) {
            return WalkState::Continue;
        }
        let Ok(meta) = entry.metadata() else { return WalkState::Continue };
        let stamp = DiskStamp::from_meta(&meta);
        if stamp.size > self.settings.max_file_size {
            return WalkState::Continue;
        }
        if let Some(row) = self.existing.get(&rel)
            && row.stamp == stamp
        {
            self.progress.unchanged.fetch_add(1, Ordering::Relaxed);
            return self.send(Work::Unchanged(row.id));
        }
        match read_and_extract(path, &rel, self.settings, &mut self.parsers, Some(self.cancel)) {
            ExtractResult::Indexed(f) if !self.stopped() => {
                let w = weight(&f);
                if !self.gate.acquire(w, || self.stopped()) {
                    return WalkState::Quit;
                }
                self.progress.indexed.fetch_add(1, Ordering::Relaxed);
                let state = self.send(Work::Indexed(f));
                if state == WalkState::Quit {
                    self.gate.release(w);
                }
                state
            }
            ExtractResult::Indexed(_) | ExtractResult::Cancelled => WalkState::Quit,
            ExtractResult::Skip => WalkState::Continue,
        }
    }
}

impl Drop for Visitor<'_> {
    fn drop(&mut self) {
        if !self.listed.is_empty() {
            let _ = self.tx.send(Work::Files(std::mem::take(&mut self.listed)));
        }
    }
}

/// Lists workspace files without indexing (read-only and degraded modes).
fn list_files(settings: &IndexSettings, notify: &Notify, cancel: &AtomicBool) {
    let mut list = Vec::new();
    for entry in walk_builder(&settings.root, &settings.excludes, 1).build() {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let Ok(entry) = entry else { continue };
        if entry.file_type().is_some_and(|t| t.is_file()) {
            list.push(Arc::from(crate::workspace::rel_path(&settings.root, entry.path()).as_str()));
            if list.len() >= 8192 {
                notify(IndexEvent::Files(std::mem::take(&mut list)));
            }
        }
    }
    notify(IndexEvent::Files(list));
}

fn reindex_files(
    settings: &IndexSettings,
    writer: &mut Writer,
    paths: &[PathBuf],
    parsers: &mut Parsers,
    notify: &Notify,
    cancel: &AtomicBool,
) -> anyhow::Result<()> {
    let existing = writer.existing_files()?;
    let mut files = Vec::new();
    let mut removed = Vec::new();
    for path in paths {
        if cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
        let rel = crate::workspace::rel_path(&settings.root, path);
        if path.strip_prefix(&settings.root).is_err() {
            continue;
        }
        match read_and_extract(path, &rel, settings, parsers, Some(cancel)) {
            ExtractResult::Indexed(f) => files.push(f),
            ExtractResult::Skip => {
                if let Some(row) = existing.get(&rel) {
                    removed.push(row.id);
                }
            }
            ExtractResult::Cancelled => return Ok(()),
        }
    }
    if cancel.load(Ordering::Relaxed) {
        return Ok(());
    }
    if !files.is_empty() {
        let ids = writer.write_batch(&files)?;
        notify(IndexEvent::Batch(files.into_iter().zip(ids).map(|(f, id)| to_update(f, id)).collect()));
    }
    if cancel.load(Ordering::Relaxed) {
        return Ok(());
    }
    if !removed.is_empty() {
        writer.delete_files(&removed)?;
        notify(IndexEvent::Removed(removed.iter().map(|&id| id as u32).collect()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    #[derive(Default)]
    struct Collected {
        arena: Arena,
        files: Vec<Arc<str>>,
        /// Number of files in each `Batch` event, in order.
        batch_sizes: Vec<usize>,
        done: bool,
        errors: Vec<String>,
    }

    fn collector() -> (Notify, Arc<StdMutex<Collected>>) {
        let state = Arc::new(StdMutex::new(Collected::default()));
        let s = state.clone();
        let notify: Notify = Arc::new(move |e| {
            let mut st = s.lock().unwrap();
            match e {
                IndexEvent::Loaded(a) => st.arena = *a,
                IndexEvent::Batch(u) => {
                    st.batch_sizes.push(u.len());
                    st.arena.apply(u)
                }
                IndexEvent::Removed(ids) => st.arena.remove(&ids),
                IndexEvent::Files(f) => st.files.extend(f),
                IndexEvent::Done { .. } | IndexEvent::ReadOnlyReady => st.done = true,
                IndexEvent::Error(e) => st.errors.push(e),
            }
        });
        (notify, state)
    }

    fn wait_done(state: &Arc<StdMutex<Collected>>) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !state.lock().unwrap().done {
            assert!(Instant::now() < deadline, "indexing timed out");
            std::thread::sleep(Duration::from_millis(20));
        }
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

    fn settings(root: &Path, threads: usize) -> IndexSettings {
        IndexSettings {
            root: root.to_path_buf(),
            max_file_size: 1 << 20,
            excludes: Vec::new(),
            macro_rules: Vec::new(),
            threads,
        }
    }

    /// A workspace of C files `f{i}.c`, each defining `funcs` functions `f{i}_{j}` that
    /// call their predecessor, plus one include.
    fn heavy_workspace(files: usize, funcs: usize) -> (tempfile::TempDir, PathBuf) {
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        for i in 0..files {
            let mut src = format!("#include \"mod{i}.h\"\n\n");
            for j in 0..funcs {
                let call = if j > 0 { format!("f{i}_{}(x)", j - 1) } else { "x".to_string() };
                src.push_str(&format!("int f{i}_{j}(int x) {{\n    return {call} + {j};\n}}\n\n"));
            }
            std::fs::write(root.join(format!("f{i}.c")), src).unwrap();
        }
        (ws, root)
    }

    type WalkOutcome = (anyhow::Result<(usize, usize, usize)>, Store);

    /// Runs `full_walk` into an empty `store` on its own thread, so a stalled pipeline fails
    /// the test instead of hanging it.
    fn spawn_full_walk(
        settings: IndexSettings,
        store: Store,
        pipeline: Pipeline,
        notify: Notify,
        progress: Arc<Progress>,
        cancel: Arc<AtomicBool>,
    ) -> mpsc::Receiver<WalkOutcome> {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let result = store.writer_cancellable(cancel.clone()).and_then(|mut writer| {
                full_walk(&settings, &mut writer, HashMap::new(), &notify, &progress, &cancel, pipeline)
            });
            let _ = tx.send((result, store));
        });
        rx
    }

    #[test]
    fn load_arena_keeps_symbols_of_a_file_straddling_the_flush_boundary() {
        use crate::model::ExtractedSymbol;
        let file = |rel: &str, n: usize| IndexedFile {
            rel_path: rel.into(),
            lang: LanguageId::C,
            stamp: DiskStamp { mtime_ns: 1, size: 1 },
            line_count: n as u32,
            extract: FileExtract {
                symbols: (0..n)
                    .map(|j| ExtractedSymbol {
                        name: format!("{}_{j}", rel.trim_end_matches(".c")),
                        qualified_name: String::new(),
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
                calls: Vec::new(),
                imports: Vec::new(),
                type_relations: Vec::new(),
            },
        };
        let cache = tempfile::tempdir().unwrap();
        let store = Store::open_in(cache.path(), 2).unwrap();
        let mut w = store.writer().unwrap();
        // 65,000 symbols in a.c, then 1,000 in b.c: the 65,536-row chunk boundary is inside b.c.
        w.write_batch(&[file("a.c", 65_000), file("b.c", 1_000)]).unwrap();
        w.finish().unwrap();
        drop(w);
        let arena = load_arena(&store).unwrap();
        let missing = (0..1_000).filter(|j| arena.lookup(&format!("b_{j}")).is_empty()).count();
        assert_eq!(missing, 0, "symbols of b.c lost on warm start");
        assert_eq!(arena.live_symbols(), 66_000);
    }

    /// A repository can commit `.gitignore -> /dev/zero` or a FIFO named `.ignore`; walks
    /// (indexing, grep, and the file tree) must neither block nor read them.
    #[cfg(unix)]
    #[test]
    fn unsafe_ignore_files_are_never_read() {
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("evil")).unwrap();
        std::fs::write(root.join("src/a.c"), "int a;\n").unwrap();
        std::fs::write(root.join("evil/b.c"), "int b;\n").unwrap();
        let fifo = std::ffi::CString::new(root.join(".gitignore").as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        std::os::unix::fs::symlink("/dev/zero", root.join("evil/.ignore")).unwrap();
        assert!(!ignore_files_safe(&root) && !ignore_files_safe(&root.join("evil")));
        assert!(ignore_files_safe(&root.join("src")));
        let (tx, rx) = mpsc::channel();
        let r = root.clone();
        std::thread::spawn(move || {
            let mut seen: Vec<String> = walk_builder(&r, &[], 1)
                .build()
                .flatten()
                .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
                .map(|e| crate::workspace::rel_path(&r, e.path()))
                .collect();
            seen.sort();
            let _ = tx.send(seen);
        });
        let seen = rx.recv_timeout(Duration::from_secs(10));
        if seen.is_err() {
            // Unblock a reader stuck on the FIFO so the test process can exit.
            let _ = std::fs::OpenOptions::new().write(true).open(root.join(".gitignore"));
        }
        assert_eq!(seen.expect("walk blocked on an ignore file"), vec!["src/a.c"]);
    }

    #[test]
    fn walk_lists_all_files_honors_ignores_and_reindexes() {
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("vendor")).unwrap();
        std::fs::write(root.join("README.md"), "hello").unwrap();
        std::fs::write(root.join(".gitignore"), "build/\n").unwrap();
        std::fs::create_dir_all(root.join("build")).unwrap();
        std::fs::write(root.join("build/gen.rs"), "fn gen() {}").unwrap();
        std::fs::write(root.join("vendor/v.rs"), "fn v() {}").unwrap();
        std::fs::write(root.join("src/a.rs"), "fn a() {}").unwrap();
        let cache = tempfile::tempdir().unwrap();
        let settings = IndexSettings {
            root: root.clone(),
            max_file_size: 1 << 20,
            excludes: vec!["vendor/".into()],
            macro_rules: Vec::new(),
            threads: 2,
        };
        let (notify, state) = collector();
        let mut svc = IndexService::start(settings.clone(), Store::open_in(cache.path(), 1).unwrap(), notify);
        wait_done(&state);
        {
            let st = state.lock().unwrap();
            assert!(st.errors.is_empty(), "{:?}", st.errors);
            let mut files: Vec<&str> = st.files.iter().map(|f| f.as_ref()).collect();
            files.sort();
            assert_eq!(files, vec!["README.md", "src/a.rs"]);
            assert!(st.arena.file_id("src/a.rs").is_some());
        }
        // External edit then single-file re-index.
        std::fs::write(root.join("src/a.rs"), "fn a2() {}").unwrap();
        svc.reindex(vec![root.join("src/a.rs")]);
        let deadline = Instant::now() + Duration::from_secs(10);
        while state.lock().unwrap().arena.live_files() == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        svc.shutdown();

        // Warm start: unchanged files are not re-extracted; deleted files are removed.
        std::fs::remove_file(root.join("src/a.rs")).unwrap();
        let (notify, state) = collector();
        let _svc = IndexService::start(settings, Store::open_in(cache.path(), 1).unwrap(), notify);
        wait_done(&state);
        assert!(state.lock().unwrap().arena.file_id("src/a.rs").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn reindex_files_refuses_fifo_and_device_without_blocking() {
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        let a = root.join("a.c");
        std::fs::write(&a, "int alive_fn(void) { return 1; }\n").unwrap();
        let cache = tempfile::tempdir().unwrap();
        let settings = IndexSettings {
            root: root.clone(),
            max_file_size: 1 << 20,
            excludes: Vec::new(),
            macro_rules: Vec::new(),
            threads: 1,
        };
        let (notify, state) = collector();
        let mut svc = IndexService::start(settings, Store::open_in(cache.path(), 1).unwrap(), notify);
        wait_done(&state);
        assert!(!state.lock().unwrap().arena.lookup("alive_fn").is_empty());

        // Replace a.c with a FIFO and add a symlink to /dev/zero, then re-index both.
        std::fs::remove_file(&a).unwrap();
        let c = std::ffi::CString::new(a.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let zero = root.join("zero.c");
        std::os::unix::fs::symlink("/dev/zero", &zero).unwrap();

        let t = Instant::now();
        svc.reindex(vec![a.clone(), zero]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !state.lock().unwrap().arena.lookup("alive_fn").is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(t.elapsed() < Duration::from_secs(5), "reindex blocked on FIFO/device");
        assert!(state.lock().unwrap().arena.lookup("alive_fn").is_empty(), "stale symbol was not removed");
        svc.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn walk_builder_does_not_hang_on_unsafe_git_exclude_or_worktree() {
        // Case 1: `.git/info/exclude` is a FIFO.
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join(".git/info")).unwrap();
        std::fs::write(root.join("a.c"), "int a;\n").unwrap();
        let fifo = root.join(".git/info/exclude");
        let c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        assert!(!ignore_files_safe(&root));

        let (tx, rx) = mpsc::channel();
        let r = root.clone();
        std::thread::spawn(move || {
            let mut seen: Vec<String> = walk_builder(&r, &[], 1)
                .build()
                .flatten()
                .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
                .map(|e| crate::workspace::rel_path(&r, e.path()))
                .collect();
            seen.sort();
            let _ = tx.send(seen);
        });
        let seen = rx.recv_timeout(Duration::from_secs(5));
        if seen.is_err() {
            let _ = std::fs::OpenOptions::new().write(true).open(&fifo);
        }
        assert_eq!(seen.expect("walk_builder blocked on .git/info/exclude FIFO"), vec!["a.c"]);

        // Case 2: `.git` worktree file pointing to a gitdir with a FIFO `commondir`.
        let ws2 = tempfile::tempdir().unwrap();
        let root2 = ws2.path().canonicalize().unwrap();
        let gd = root2.join("fake_gitdir");
        std::fs::create_dir_all(&gd).unwrap();
        std::fs::write(root2.join(".git"), "gitdir: fake_gitdir\n").unwrap();
        std::fs::write(root2.join("b.c"), "int b;\n").unwrap();
        let common_fifo = gd.join("commondir");
        let c2 = std::ffi::CString::new(common_fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c2.as_ptr(), 0o600) }, 0);
        assert!(!ignore_files_safe(&root2));

        let (tx, rx) = mpsc::channel();
        let r2 = root2.clone();
        std::thread::spawn(move || {
            let mut seen: Vec<String> = walk_builder(&r2, &[], 1)
                .build()
                .flatten()
                .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
                .map(|e| crate::workspace::rel_path(&r2, e.path()))
                .collect();
            seen.sort();
            let _ = tx.send(seen);
        });
        let seen = rx.recv_timeout(Duration::from_secs(5));
        if seen.is_err() {
            let _ = std::fs::OpenOptions::new().write(true).open(&common_fifo);
        }
        assert_eq!(seen.expect("walk_builder blocked on worktree commondir FIFO"), vec!["b.c"]);

        // Case 3: `.git` file with relative `gitdir:` that resolves against process CWD
        // (matching `ignore 0.4`'s `resolve_git_commondir`), not the `.git` file's parent dir.
        let ws3 = tempfile::tempdir().unwrap();
        let root3 = ws3.path().canonicalize().unwrap();
        let sub3 = root3.join("deep/sub");
        std::fs::create_dir_all(&sub3).unwrap();
        let trap3 = tempfile::tempdir().unwrap();
        let trap_gd = trap3.path().canonicalize().unwrap().join("cwd_gd");
        std::fs::create_dir_all(trap_gd.join("info")).unwrap();
        let fifo3 = trap_gd.join("info/exclude");
        let c3 = std::ffi::CString::new(fifo3.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c3.as_ptr(), 0o600) }, 0);
        // Build a relative path from `current_dir()` to `trap_gd`.
        let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
        let ups = cwd.components().filter(|c| matches!(c, std::path::Component::Normal(_))).count();
        let mut rel = PathBuf::new();
        for _ in 0..ups {
            rel.push("..");
        }
        rel.push(trap_gd.strip_prefix("/").unwrap());
        assert!(rel.is_relative());
        std::fs::write(sub3.join(".git"), format!("gitdir: {}\n", rel.display())).unwrap();
        assert!(!git_exclude_safe(&sub3), "CWD-relative gitdir FIFO trap must be rejected");
    }

    #[test]
    fn weight_gate_blocks_producers_until_the_writer_releases() {
        let gate = Arc::new(WeightGate::new(10));
        assert!(gate.acquire(6, || false));
        assert!(gate.acquire(4, || false), "exactly at capacity");
        let (tx, rx) = mpsc::channel();
        let g = gate.clone();
        let h = std::thread::spawn(move || {
            let ok = g.acquire(3, || false);
            let _ = tx.send(ok);
        });
        assert!(rx.recv_timeout(Duration::from_millis(150)).is_err(), "a full pipeline must block producers");
        gate.release(6);
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(true), "release must wake blocked producers");
        h.join().unwrap();

        // An item larger than the capacity is admitted on its own; a stop request abandons the wait.
        let gate = WeightGate::new(10);
        assert!(gate.acquire(25, || false), "oversized items pass when the pipeline is empty");
        let stop = AtomicBool::new(false);
        let t = Instant::now();
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(50));
                stop.store(true, Ordering::Relaxed);
            });
            assert!(!gate.acquire(1, || stop.load(Ordering::Relaxed)), "a stopped walk must not wait forever");
        });
        assert!(t.elapsed() < Duration::from_secs(2));
    }

    /// A gate smaller than one file's weight (and than a batch) admits each file alone into
    /// an empty pipeline, so the walk finishes only if every flush releases what it wrote.
    #[test]
    fn full_walk_indexes_every_file_through_a_gate_smaller_than_one_file() {
        const FILES: usize = 32;
        const FUNCS: usize = 16;
        // Below any file's weight (more than FUNCS rows) and far below a batch.
        const CAPACITY: usize = 4;
        let (_ws, root) = heavy_workspace(FILES, FUNCS);
        let cache = tempfile::tempdir().unwrap();
        let store = Store::open_in(cache.path(), 1).unwrap();
        let (notify, state) = collector();
        // With one file in flight no batch fills up, so the timed flush must release it; a
        // short interval keeps the test fast.
        let pipeline = Pipeline { gate: Arc::new(WeightGate::new(CAPACITY)), batch_interval: Duration::from_millis(1) };
        let progress = Arc::new(Progress::default());
        let cancel = Arc::new(AtomicBool::new(false));
        let done = spawn_full_walk(settings(&root, 4), store, pipeline, notify, progress.clone(), cancel.clone());
        let Ok((result, store)) = done.recv_timeout(Duration::from_secs(10)) else {
            cancel.store(true, Ordering::Relaxed);
            panic!("walk stalled after admitting {} of {FILES} files", progress.indexed.load(Ordering::Relaxed));
        };
        assert_eq!(result.unwrap(), (FILES, 0, 0));
        let st = state.lock().unwrap();
        assert!(st.errors.is_empty(), "{:?}", st.errors);
        assert_eq!(st.batch_sizes, vec![1; FILES], "the gate lets one file at a time into the pipeline");
        let missing: Vec<String> = (0..FILES)
            .flat_map(|i| (0..FUNCS).map(move |j| format!("f{i}_{j}")))
            .filter(|name| st.arena.lookup(name).is_empty())
            .collect();
        assert!(missing.is_empty(), "symbols missing from the arena: {missing:?}");
        assert_eq!(st.arena.live_symbols(), FILES * FUNCS);
        assert_eq!(store.load_files().unwrap().len(), FILES);
        let mut stored = 0;
        store.for_each_symbol(|_| stored += 1).unwrap();
        assert_eq!(stored, FILES * FUNCS);
    }

    /// Cancelling while every walker thread waits on a full gate ends the walk promptly, and
    /// the refused producers neither take capacity nor send their files.
    #[test]
    fn cancel_while_producers_wait_on_the_gate_ends_the_walk_without_leaking_capacity() {
        const THREADS: usize = 2;
        const CAPACITY: usize = 4;
        let (_ws, root) = heavy_workspace(8, 4);
        let cache = tempfile::tempdir().unwrap();
        let store = Store::open_in(cache.path(), 1).unwrap();
        let (notify, state) = collector();
        let gate = Arc::new(WeightGate::new(CAPACITY));
        // Stands in for rows the writer has not flushed yet: no file fits until they are released.
        assert!(gate.acquire(CAPACITY, || false));
        let pipeline = Pipeline { gate: gate.clone(), batch_interval: BATCH_INTERVAL };
        let progress = Arc::new(Progress::default());
        let cancel = Arc::new(AtomicBool::new(false));
        let done = spawn_full_walk(settings(&root, THREADS), store, pipeline, notify, progress.clone(), cancel.clone());
        // Each walker thread takes one file, extracts it, and then waits on the gate. `seen`
        // counts a file before its extraction, so leave the threads time to reach the gate.
        assert!(wait_until(Duration::from_secs(10), || progress.seen.load(Ordering::Relaxed) >= THREADS));
        std::thread::sleep(Duration::from_millis(100));

        let t = Instant::now();
        cancel.store(true, Ordering::Relaxed);
        let finished = done.recv_timeout(Duration::from_secs(5));
        let elapsed = t.elapsed();
        if finished.is_err() {
            // Let a walk wedged on the gate drain so its threads do not outlive the test.
            gate.release(CAPACITY);
        }
        let (result, store) = finished.expect("walk deadlocked after cancel");
        assert!(elapsed < Duration::from_secs(2), "cancelling took {elapsed:?}");
        assert_eq!(result.unwrap(), (0, 0, 0));
        assert_eq!(progress.indexed.load(Ordering::Relaxed), 0, "a refused producer sent its file");
        assert_eq!(*gate.used.lock().unwrap(), CAPACITY, "refused producers changed the admitted weight");
        assert!(state.lock().unwrap().errors.is_empty());
        assert!(store.load_files().unwrap().is_empty());
    }

    /// A producer whose send fails because the writer stopped receiving gives back exactly
    /// the weight it took and stops the walk.
    #[test]
    fn visitor_returns_its_weight_when_the_writer_stopped_receiving() {
        let (_ws, root) = heavy_workspace(1, 4);
        let settings = settings(&root, 1);
        let entry =
            walk_builder(&root, &[], 1).build().flatten().find(|e| e.file_type().is_some_and(|t| t.is_file())).unwrap();
        let (tx, rx) = mpsc::sync_channel(1);
        drop(rx);
        let existing = HashMap::new();
        let progress = Progress::default();
        let (cancel, walk_stop) = (AtomicBool::new(false), AtomicBool::new(false));
        let gate = WeightGate::new(1_000);
        // Weight of other work in flight, which the failed send must leave alone.
        assert!(gate.acquire(1, || false));
        let mut visitor = Visitor {
            settings: &settings,
            existing: &existing,
            tx,
            progress: &progress,
            cancel: &cancel,
            walk_stop: &walk_stop,
            gate: &gate,
            parsers: Parsers::default(),
            listed: Vec::new(),
            // Keeps the test thread's priority.
            lowered: true,
        };
        assert_eq!(ignore::ParallelVisitor::visit(&mut visitor, Ok(entry)), WalkState::Quit);
        assert_eq!(progress.indexed.load(Ordering::Relaxed), 1, "the file was admitted before its send failed");
        assert_eq!(*gate.used.lock().unwrap(), 1, "a failed send must return exactly its own weight");
    }

    #[test]
    fn read_only_load_error_sets_failed_and_never_emits_read_only_ready() {
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        std::fs::write(root.join("a.c"), "int main(void) { return 0; }\n").unwrap();
        let cache = tempfile::tempdir().unwrap();

        // Primary store holds `index.lock`; overwrite the DB file with invalid bytes so a
        // secondary read-only reader fails `load_arena_cancellable`.
        let primary = Store::open_in(cache.path(), 1).unwrap();
        assert!(!primary.read_only);
        std::fs::write(&primary.db_path, b"corrupt sqlite header").unwrap();

        let secondary = Store::open_in(cache.path(), 1).unwrap();
        assert!(secondary.read_only);

        #[derive(Default)]
        struct RoState {
            errors: Vec<String>,
            files: Vec<Arc<str>>,
            files_seen: bool,
            read_only_ready: bool,
            loaded: bool,
        }
        let state = Arc::new(StdMutex::new(RoState::default()));
        let s = state.clone();
        let notify: Notify = Arc::new(move |ev| {
            let mut st = s.lock().unwrap();
            match ev {
                IndexEvent::Loaded(_) => st.loaded = true,
                IndexEvent::Files(f) => {
                    st.files.extend(f);
                    st.files_seen = true;
                }
                IndexEvent::ReadOnlyReady => st.read_only_ready = true,
                IndexEvent::Error(e) => st.errors.push(e),
                _ => {}
            }
        });

        let mut svc = IndexService::start(settings(&root, 1), secondary, notify);
        assert!(
            wait_until(Duration::from_secs(10), || {
                let st = state.lock().unwrap();
                st.files_seen && !st.errors.is_empty()
            }),
            "read-only error path did not emit Error and Files"
        );
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(svc.progress.phase(), Phase::Failed);
        {
            let st = state.lock().unwrap();
            assert!(!st.read_only_ready, "ReadOnlyReady must not be emitted after load failure");
            assert!(!st.loaded, "Loaded must not be emitted after load failure");
            assert!(st.files.iter().any(|f| f.as_ref() == "a.c"), "degraded file listing must still run");
        }
        svc.shutdown_and_join();
        drop(primary);
    }
}
