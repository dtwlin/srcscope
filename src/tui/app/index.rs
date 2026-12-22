use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::{App, AppEvent, ArenaDelta, Level};
use crate::index::arena::Arena;
use crate::index::store::Store;
use crate::index::walker::{IndexEvent, IndexService, IndexSettings, Phase};
use crate::session::Session;
use crate::tui::view::{self, Cursor};
use crate::workspace::Target;

impl App {
    // ----- startup, index, session -------------------------------------------------

    /// Starts the background indexer at startup. Returns `true` when a normal writable
    /// index started without emitting a warning or error toast.
    pub(super) fn start_index(&mut self, wipe: bool) -> bool {
        self.index_gen += 1;
        self.index_initial_done = false;
        self.invalidate_entries(false);
        let _ = self.reserve_call_graph_owner();
        self.mark_call_graph_stale();
        self.compact_pending = None;
        if !self.indexable_root() {
            return false;
        }
        let conns = self.cfg.performance.sqlite_reader_conns();
        let opened = open_store(self.data_dir.as_deref(), &self.root, conns, wipe).map_err(|e| format!("{e:#}"));
        self.install_index(opened, wipe)
    }

    /// Indexing a whole home directory or `/` is never intended (and can mean millions of
    /// files); files can still be opened and browsed.
    fn indexable_root(&mut self) -> bool {
        let home = crate::config::home_dir().and_then(|h| h.canonicalize().ok());
        if self.root.parent().is_none() || home.as_deref() == Some(self.root.as_path()) {
            self.toast(
                Level::Warn,
                format!("not indexing {}: start srcscope inside a project directory", self.root.display()),
            );
            return false;
        }
        true
    }

    /// `:reindex` / `:reindex!`: stops the running service and reopens (or wipes) the
    /// store on a helper thread, so the UI never waits for an in-flight transaction or for
    /// `index.lock` to be released. A request made while one is running is queued.
    pub(super) fn restart_index(&mut self, wipe: bool) {
        if let Some(r) = &mut self.restart {
            r.queued = Some(r.queued.unwrap_or(false) || wipe);
            return self.toast(Level::Info, "re-index queued".into());
        }
        if !self.indexable_root() {
            return;
        }
        let old = self.index.take();
        self.index_gen += 1;
        self.index_initial_done = false;
        self.invalidate_entries(false);
        let _ = self.reserve_call_graph_owner();
        self.mark_call_graph_stale();
        self.compact_pending = None;
        self.index_summary = None;
        let abort = Arc::new(AtomicBool::new(false));
        let (tx, index_gen, abort_bg) = (self.tx.clone(), self.index_gen, abort.clone());
        let (data_dir, root, conns) =
            (self.data_dir.clone(), self.root.clone(), self.cfg.performance.sqlite_reader_conns());
        let spawned = std::thread::Builder::new().name("srcscope-reindex".into()).spawn(move || {
            let opened = reopen_after_stop(old, &abort_bg, || open_store(data_dir.as_deref(), &root, conns, wipe));
            if let Some(store) = opened {
                let _ = tx.send(AppEvent::IndexReopened { index_gen, wipe, store });
            }
        });
        match spawned {
            Ok(_) => {
                self.restart = Some(IndexRestart { abort, queued: None });
                self.toast(Level::Info, "re-indexing".into());
            }
            Err(e) => self.toast(Level::Error, format!("cannot restart the index: {e}")),
        }
    }

    pub(super) fn finish_restart(&mut self, index_gen: u64, wipe: bool, store: Result<Store, String>) {
        if index_gen != self.index_gen {
            return;
        }
        let queued = self.restart.take().and_then(|r| r.queued);
        self.install_index(store, wipe);
        if let Some(wipe) = queued {
            self.restart_index(wipe);
        }
    }

    /// Starts an index service on an opened store. Returns `true` for a normal writable
    /// index (no warning or error toast).
    fn install_index(&mut self, opened: Result<Store, String>, wipe: bool) -> bool {
        let store = match opened {
            Ok(s) => s,
            Err(e) => {
                self.toast(Level::Error, format!("index disabled: {e}"));
                return false;
            }
        };
        if wipe && !store.read_only {
            let old = std::mem::take(&mut self.arena);
            if old.total_symbols() > 50_000 {
                self.drop_arena_async(old);
            }
            self.index_summary = None;
        }
        self.index_read_only = store.read_only;
        let normal = !store.read_only && !store.ephemeral;
        if store.read_only {
            self.toast(Level::Warn, "another srcscope owns this index; opened read-only".into());
        }
        if store.ephemeral {
            self.toast(Level::Warn, "cache directory unavailable: using a temporary index for this run".into());
        }
        let settings = IndexSettings {
            root: self.root.clone(),
            max_file_size: self.cfg.index.max_file_size_bytes,
            excludes: self.cfg.index.exclude.clone(),
            macro_rules: (*self.macro_rules).clone(),
            threads: self.cfg.performance.index_threads(),
        };
        let tx = self.tx.clone();
        let index_gen = self.index_gen;
        let notify: crate::index::walker::Notify = Arc::new(move |e| {
            let _ = tx.send(AppEvent::Index(index_gen, e));
        });
        self.files = Arc::new(Vec::new());
        self.files_sorted = true;
        self.index = Some(IndexService::start(settings, store, notify));
        normal
    }

    pub(super) fn open_initial(&mut self, target: &Target) {
        let session = match &self.session_path {
            Some(p) => Session::load(p, &self.root),
            None => Session::default(),
        };
        self.marks = session.bookmarks.clone();
        self.jumps = session.jump_stack();
        self.entries.pins = session.pinned_entries.clone();
        if let Some(file) = &target.file {
            let line = target.line.map(|l| l - 1).unwrap_or(0);
            let col = target.col.map(|c| c - 1).unwrap_or(0);
            self.open_path(file, Some(Cursor::new(line, col)), false);
            if let Some(buf) = &self.code.buf {
                let text = buf.line(self.code.cur.line);
                // Command-line columns count characters; convert to a byte offset and clamp.
                let byte = text.char_indices().nth(col).map(|(i, _)| i).unwrap_or(text.len());
                self.code.cur = view::clamp(buf, Cursor::new(self.code.cur.line, byte));
            }
        } else if let Some(last) = session.last {
            self.open_path(&last.path.clone(), Some(Cursor::new(last.line, last.col)), false);
            let max_top = self.code.buf.as_ref().map_or(0, |b| b.line_count().saturating_sub(1));
            self.code.top = last.top.min(max_top);
        }
    }

    pub fn save_session(&self) {
        let last = self.current_location();
        let s = Session {
            version: 1,
            last,
            bookmarks: self.marks.clone(),
            jumps: self.jumps.entries().to_vec(),
            jump_idx: self.jumps.index(),
            pinned_entries: self.entries.pins.clone(),
        };
        if let Some(p) = &self.session_path
            && let Err(e) = s.save(p, &self.root)
        {
            log::warn!("cannot save the session to {}: {e}", p.display());
        }
    }

    pub fn shutdown(&mut self) {
        // Stop background work first; saving the session touches the disk.
        for c in [
            self.search_cancel.as_ref(),
            self.blame.cancel.as_ref(),
            self.entries.cancel.as_ref(),
            self.drawer.commit.cancel.as_ref(),
            self.drawer.call_graph.cancel.as_ref(),
            self.drawer.uml.cancel.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            c.store(true, Ordering::Relaxed);
        }
        if let Some(r) = self.restart.take() {
            r.abort.store(true, Ordering::Relaxed);
        }
        self.ai_cancel();
        self.ai_cancel_models();
        if let Some(mut svc) = self.index.take() {
            svc.shutdown();
        }
        self.cancel_lsp_requests();
        self.lsp.shutdown_all();
        self.save_session();
    }

    /// True while `:reindex` waits for the previous index service to stop.
    pub fn index_restarting(&self) -> bool {
        self.restart.is_some()
    }

    pub fn index_progress(&self) -> Option<(Phase, usize, usize, usize)> {
        let svc = self.index.as_ref()?;
        let p = &svc.progress;
        Some((
            p.phase(),
            p.seen.load(Ordering::Relaxed),
            p.indexed.load(Ordering::Relaxed),
            p.unchanged.load(Ordering::Relaxed),
        ))
    }

    pub(super) fn indexing(&self) -> bool {
        self.index_progress().is_some_and(|(p, ..)| matches!(p, Phase::Starting | Phase::Loading | Phase::Walking))
    }

    pub(super) fn handle_index(&mut self, e: IndexEvent) {
        match e {
            IndexEvent::Loaded(arena) => {
                let old = std::mem::replace(&mut self.arena, *arena);
                if old.total_symbols() > 50_000 {
                    self.drop_arena_async(old);
                }
                self.compact_pending = None;
            }
            IndexEvent::Batch(u) => {
                if let Some(pending) = &mut self.compact_pending {
                    pending.push(ArenaDelta::Batch(u.clone()));
                }
                self.arena.apply(u);
                self.on_entries_incremental_update();
            }
            IndexEvent::Removed(ids) => {
                if let Some(pending) = &mut self.compact_pending {
                    pending.push(ArenaDelta::Removed(ids.clone()));
                }
                self.arena.remove(&ids);
                self.on_entries_incremental_update();
            }
            IndexEvent::Files(list) => {
                Arc::make_mut(&mut self.files).extend(list);
                self.files_sorted = false;
            }
            IndexEvent::Done { indexed, unchanged, removed, elapsed } => {
                if !self.files_sorted && self.files.len() > 20_000 {
                    let files = self.files.clone();
                    let count = files.len();
                    let index_gen = self.index_gen;
                    let tx = self.tx.clone();
                    self.bg.spawn(move || {
                        let mut v = (*files).clone();
                        v.sort_unstable();
                        v.dedup();
                        let _ = tx.send(AppEvent::FilesSorted { index_gen, count, files: v });
                    });
                } else {
                    self.sort_files();
                }
                if self.arena.needs_compaction() && self.compact_pending.is_none() {
                    let snap = self.arena.snapshot();
                    let index_gen = self.index_gen;
                    let tx = self.tx.clone();
                    self.bg.spawn(move || {
                        let arena = Arena::from_snapshot(&snap);
                        let _ = tx.send(AppEvent::Compacted { index_gen, arena: Box::new(arena) });
                    });
                    self.compact_pending = Some(Vec::new());
                } else {
                    // Hand memory freed by the indexer's short-lived data back to the OS
                    // (off the UI thread; trimming a large heap takes a few milliseconds).
                    self.bg.spawn(crate::util::release_free_memory);
                }
                let summary = format!(
                    "indexed {} files ({indexed} parsed, {unchanged} unchanged, {removed} removed) in {:.1}s",
                    self.arena.live_files(),
                    elapsed.as_secs_f32()
                );
                log::info!("{summary}");
                self.index_summary = Some(summary);
                // Re-resolve imports of the open file now that the file list is complete.
                if let Some(buf) = self.code.buf.clone() {
                    self.remove_syntax(&buf.path);
                    self.ensure_syntax(&buf);
                }
                self.on_entries_index_ready();
            }
            IndexEvent::ReadOnlyReady => {
                if !self.files_sorted && self.files.len() > 20_000 {
                    let files = self.files.clone();
                    let count = files.len();
                    let index_gen = self.index_gen;
                    let tx = self.tx.clone();
                    self.bg.spawn(move || {
                        let mut v = (*files).clone();
                        v.sort_unstable();
                        v.dedup();
                        let _ = tx.send(AppEvent::FilesSorted { index_gen, count, files: v });
                    });
                } else {
                    self.sort_files();
                }
                self.on_entries_index_ready();
            }
            IndexEvent::Error(msg) => {
                self.on_entries_index_error(&msg);
                self.toast(Level::Error, msg);
            }
        }
        self.dirty = true;
    }

    pub(super) fn sort_files(&mut self) {
        if !self.files_sorted {
            let f = Arc::make_mut(&mut self.files);
            f.sort_unstable();
            f.dedup();
            self.files_sorted = true;
        }
    }
}

/// A `:reindex` in progress on a helper thread.
pub(super) struct IndexRestart {
    /// Set on quit: the helper must not reopen the store.
    pub(super) abort: Arc<AtomicBool>,
    /// A further `:reindex` requested meanwhile (`true` = wipe).
    queued: Option<bool>,
}

/// Body of the `srcscope-reindex` thread: stops the old service completely (so it releases
/// `index.lock`), then opens the store unless `abort` was set (`None`). It always returns
/// a result otherwise, also after a panic (which the panic hook reports), because the app
/// accepts no further `:reindex` until it hears back.
fn reopen_after_stop(
    old: Option<IndexService>,
    abort: &AtomicBool,
    open: impl FnOnce() -> anyhow::Result<Store>,
) -> Option<Result<Store, String>> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if let Some(mut old) = old {
            old.shutdown_and_join();
        }
        if abort.load(Ordering::Relaxed) {
            return None;
        }
        Some(open().map_err(|e| format!("{e:#}")))
    }))
    .unwrap_or_else(|_| Some(Err("internal error while restarting the index".into())))
}

fn open_store(data_dir: Option<&Path>, root: &Path, conns: usize, wipe: bool) -> anyhow::Result<Store> {
    match data_dir {
        Some(d) => Store::open_in_or_wipe(&d.join("index"), conns, wipe),
        None => Store::open_or_wipe(root, conns, wipe),
    }
}

/// Threads for low-priority housekeeping jobs (see `App::bg`).
pub(super) const BACKGROUND_THREADS: usize = 2;

impl App {
    /// Drops a large arena and releases its memory off the UI thread.
    pub(super) fn drop_arena_async(&self, old: Arena) {
        self.bg.spawn(move || {
            drop(old);
            crate::util::release_free_memory();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reindex_helper_skips_reopening_after_quit() {
        let opened = reopen_after_stop(None, &AtomicBool::new(true), || panic!("must not reopen after quit"));
        assert!(opened.is_none());
    }

    #[test]
    fn reindex_helper_reports_open_failures_and_panics() {
        let failed = reopen_after_stop(None, &AtomicBool::new(false), || anyhow::bail!("disk full"));
        assert_eq!(failed.map(|r| r.err()), Some(Some("disk full".to_string())));
        let panicked = reopen_after_stop(None, &AtomicBool::new(false), || panic!("boom"));
        assert_eq!(
            panicked.map(|r| r.err()),
            Some(Some("internal error while restarting the index".to_string())),
            "a panic must still report back, or the app would wait for this restart forever"
        );
    }
}
