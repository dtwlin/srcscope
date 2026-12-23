//! Entry Points picker controller, per-workspace manual pin management, and discovery
//! lifecycle (`Space r`, `:entries`, `:entries!`, `:entry-pin`, `:entry-unpin`).

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::{App, AppEvent, Focus, Level, Overlay, PickItem, Picker, PickerKind, Tab};
use crate::entry::{self, DefKey, DiscoverInput, Discovery, EntryKind, EntryPoint};
use crate::index::walker::Phase;
use crate::model::LanguageId;
use crate::nav::buffer::SourceBuffer;
use crate::session::{MAX_PINNED_ENTRIES, PinnedEntry};
use crate::text;
use crate::tui::render::clip;
use crate::tui::view::Cursor;

/// Pending `:entry-flow` waiting for index completion and/or full discovery before launching
/// the Startup Flow.
#[derive(Clone, Debug)]
pub(super) struct PendingEntryFlow {
    pub owner_token: u64,
    pub index_gen: u64,
    pub waiting_for_index: bool,
}

/// Pending `g p` / `:entry-path` (or Entry Path `:graph-refresh`) waiting for index
/// completion and/or full entry discovery before launching the single bounded route search.
#[derive(Clone, Debug)]
pub(super) struct PendingEntryPath {
    pub owner_token: u64,
    pub index_gen: u64,
    pub strict_target: Option<DefKey>,
    pub rel_path: String,
    pub line: u32,
    pub lang: LanguageId,
    pub is_refresh: bool,
    pub preserve_route_keys: Option<Vec<DefKey>>,
    pub preserve_node_key: Option<DefKey>,
    pub waiting_for_index: bool,
}

#[derive(Default)]
pub struct EntriesState {
    /// Reusable completed discovery cache (never stores partial results).
    pub cache: Option<Arc<Discovery>>,
    /// Content revision at which `cache` was computed.
    pub cache_rev: u64,
    /// Displayed snapshot backing the currently open `EntryPoints` picker (may be partial).
    pub displayed: Option<Arc<Discovery>>,
    /// True while a discovery job is running on `App::pool`.
    pub busy: bool,
    /// Last discovery error (distinguished from an empty workspace).
    pub error: Option<String>,
    /// Coalesces incremental refreshes requested while a job is already running.
    refresh_queued: bool,
    /// Pending `:entry-flow` waiting on discovery.
    pub(super) pending_flow: Option<PendingEntryFlow>,
    /// Pending `g p` / `:entry-path` waiting on index completion and/or full discovery.
    pub(super) pending_path: Option<PendingEntryPath>,
    /// Per-workspace manual entry pins persisted in `Session`.
    pub pins: Vec<PinnedEntry>,
    req: u64,
    pub(super) cancel: Option<Arc<AtomicBool>>,
}

impl App {
    /// True when the current index has finished its initial load/walk and the UI has processed
    /// its `Done` / `ReadOnlyReady` event (avoiding races against the walker's progress atomic).
    pub(super) fn index_ready_for_full_discovery(&self) -> bool {
        self.index_initial_done
    }

    /// Cancels any in-flight discovery job without dropping the currently displayed snapshot.
    pub(super) fn cancel_entries(&mut self) {
        if let Some(c) = self.entries.cancel.take() {
            c.store(true, Ordering::Relaxed);
        }
        self.entries.busy = false;
        self.entries.refresh_queued = false;
        if let Some(pf) = self.entries.pending_flow.take()
            && self.drawer.call_graph.owner_token == pf.owner_token
        {
            self.drawer.call_graph.busy = false;
            self.drawer.call_graph.busy_label = None;
        }
        if let Some(pp) = self.entries.pending_path.take()
            && self.drawer.call_graph.owner_token == pp.owner_token
        {
            self.drawer.call_graph.busy = false;
            self.drawer.call_graph.busy_label = None;
        }
        self.entries.req = self.entries.req.wrapping_add(1);
        if let Some(Overlay::Picker(p)) = &mut self.overlay
            && p.kind == PickerKind::EntryPoints
        {
            p.busy = false;
        }
    }

    /// Invalidates cached discovery results and obsolete in-flight requests.
    /// Keeps any currently displayed picker rows intact while starting a refresh if open.
    pub(super) fn invalidate_entries(&mut self, refresh_if_open: bool) {
        self.entries.cache = None;
        self.index_content_rev = self.index_content_rev.wrapping_add(1);
        if let Some(c) = self.entries.cancel.take() {
            c.store(true, Ordering::Relaxed);
        }
        self.entries.busy = false;
        self.entries.refresh_queued = false;
        if let Some(pf) = self.entries.pending_flow.take()
            && self.drawer.call_graph.owner_token == pf.owner_token
        {
            self.drawer.call_graph.busy = false;
            self.drawer.call_graph.busy_label = None;
        }
        if let Some(pp) = self.entries.pending_path.take()
            && self.drawer.call_graph.owner_token == pp.owner_token
        {
            self.drawer.call_graph.busy = false;
            self.drawer.call_graph.busy_label = None;
        }
        self.entries.req = self.entries.req.wrapping_add(1);
        let picker_open = matches!(&self.overlay, Some(Overlay::Picker(p)) if p.kind == PickerKind::EntryPoints);
        if refresh_if_open && picker_open && self.index.is_some() {
            if let Some(Overlay::Picker(p)) = &mut self.overlay {
                p.busy = true;
            }
            self.start_entries_discovery();
        }
    }

    /// Called when initial indexing finishes (`IndexEvent::Done` or `IndexEvent::ReadOnlyReady`).
    pub(super) fn on_entries_index_ready(&mut self) {
        self.index_initial_done = true;
        self.entries.error = None;
        self.mark_call_graph_stale();
        let pending_path = self.entries.pending_path.take().filter(|pp| {
            pp.index_gen == self.index_gen
                && pp.owner_token == self.drawer.call_graph.owner_token
                && (pp.is_refresh || !self.drawer.call_graph.pinned)
        });
        let pending_flow = self
            .entries
            .pending_flow
            .take()
            .filter(|pf| pf.index_gen == self.index_gen && pf.owner_token == self.drawer.call_graph.owner_token);
        self.invalidate_entries(true);
        if let Some(mut pp) = pending_path
            && self.index.is_some()
        {
            pp.waiting_for_index = false;
            self.entries.pending_path = Some(pp);
            self.drawer.call_graph.busy = true;
            self.drawer.call_graph.busy_label = Some("Finding routes…");
            if !self.entries.busy {
                self.start_entries_discovery();
            }
        } else if let Some(mut pf) = pending_flow
            && self.index.is_some()
        {
            pf.waiting_for_index = false;
            self.entries.pending_flow = Some(pf);
            self.drawer.call_graph.busy = true;
            self.drawer.call_graph.busy_label = None;
            if !self.entries.busy {
                self.start_entries_discovery();
            }
        }
    }

    /// Called on post-startup incremental `Batch`/`Removed` index updates.
    pub(super) fn on_entries_incremental_update(&mut self) {
        if !self.index_initial_done {
            return;
        }
        self.entries.cache = None;
        self.index_content_rev = self.index_content_rev.wrapping_add(1);
        self.mark_call_graph_stale();
        let picker_open = matches!(&self.overlay, Some(Overlay::Picker(p)) if p.kind == PickerKind::EntryPoints);
        if picker_open && self.index.is_some() {
            if self.entries.busy {
                self.entries.refresh_queued = true;
            } else {
                if let Some(Overlay::Picker(p)) = &mut self.overlay {
                    p.busy = true;
                }
                self.start_entries_discovery();
            }
        }
    }

    /// Called when indexing reports an error (`IndexEvent::Error`).
    pub(super) fn on_entries_index_error(&mut self, msg: &str) {
        if let Some(c) = self.entries.cancel.take() {
            c.store(true, Ordering::Relaxed);
        }
        self.entries.busy = false;
        self.entries.refresh_queued = false;
        if let Some(pf) = self.entries.pending_flow.take()
            && self.drawer.call_graph.owner_token == pf.owner_token
        {
            self.drawer.call_graph.busy = false;
            self.drawer.call_graph.busy_label = None;
            if self.drawer.call_graph.graph.is_none() {
                self.drawer.call_graph.error = Some(format!("index failed: {msg}"));
            }
        }
        if let Some(pp) = self.entries.pending_path.take()
            && self.drawer.call_graph.owner_token == pp.owner_token
        {
            self.drawer.call_graph.busy = false;
            self.drawer.call_graph.busy_label = None;
            if self.drawer.call_graph.graph.is_none() {
                self.drawer.call_graph.error = Some(format!("index failed: {msg}"));
            }
        }
        self.entries.error = Some(msg.to_string());
        if let Some(Overlay::Picker(p)) = &mut self.overlay
            && p.kind == PickerKind::EntryPoints
        {
            p.busy = false;
            if p.items.is_empty() {
                p.title = "Entry Points (index unavailable)".into();
            }
        }
    }

    /// Opens the Entry Points picker (`Space r`, `:entries`, `:entries!`).
    pub(super) fn open_entries_picker(&mut self, force_refresh: bool) {
        if self.index.is_none() {
            return self.toast(Level::Warn, "index is not available for entry points".into());
        }
        if self.index_progress().is_some_and(|(p, ..)| p == Phase::Failed) {
            return self.toast(Level::Warn, "index failed — entry discovery unavailable".into());
        }
        if force_refresh {
            self.entries.cache = None;
            self.entries.error = None;
        }
        if !force_refresh
            && let Some(cached) = self.entries.cache.clone()
            && !cached.partial
            && self.entries.cache_rev == self.index_content_rev
        {
            self.entries.displayed = Some(cached.clone());
            let items = build_entry_pick_items(&self.root, &cached);
            let title = entry_picker_title(&cached);
            self.overlay = Some(Overlay::Picker(Picker {
                kind: PickerKind::EntryPoints,
                title,
                input: String::new(),
                items: items.clone(),
                all: items,
                sel: 0,
                view_top: None,
                req: 0,
                busy: false,
                preview_scroll: 0,
                original_theme: None,
                call_site_ctx: None,
            }));
            self.dirty = true;
            return;
        }

        let already_open = matches!(&self.overlay, Some(Overlay::Picker(p)) if p.kind == PickerKind::EntryPoints);
        if already_open {
            if let Some(Overlay::Picker(p)) = &mut self.overlay {
                p.busy = true;
            }
        } else {
            self.entries.displayed = None;
            self.overlay = Some(Overlay::Picker(Picker {
                kind: PickerKind::EntryPoints,
                title: "Entry Points".into(),
                input: String::new(),
                items: Vec::new(),
                all: Vec::new(),
                sel: 0,
                view_top: None,
                req: 0,
                busy: true,
                preview_scroll: 0,
                original_theme: None,
                call_site_ctx: None,
            }));
        }
        self.start_entries_discovery();
        self.dirty = true;
    }

    pub(super) fn start_entries_discovery(&mut self) {
        let Some(reader) = self.index.as_ref().map(|svc| svc.reader()) else {
            return;
        };
        if let Some(old) = self.entries.cancel.take() {
            old.store(true, Ordering::Relaxed);
        }
        let req = self.next_req();
        let index_gen = self.index_gen;
        let content_rev = self.index_content_rev;
        let cancel = Arc::new(AtomicBool::new(false));
        self.entries.req = req;
        self.entries.busy = true;
        self.entries.error = None;
        self.entries.refresh_queued = false;
        self.entries.cancel = Some(cancel.clone());

        let use_partial = !self.index_ready_for_full_discovery();
        let arena_snapshot = use_partial.then(|| self.arena.snapshot());
        let input = DiscoverInput {
            root: self.root.clone(),
            files: self.files.clone(),
            reader,
            arena_snapshot,
            pins: self.entries.pins.clone(),
            config_symbols: self.cfg.index.normalized_entry_symbols(),
        };
        let tx = self.tx.clone();
        self.pool.spawn(move || {
            let result = entry::discover(&input, &cancel);
            if !cancel.load(Ordering::Relaxed) {
                let _ = tx.send(AppEvent::EntriesLoaded { req, index_gen, content_rev, result });
            }
        });
    }

    pub(super) fn handle_entries_loaded(
        &mut self,
        req: u64,
        index_gen: u64,
        content_rev: u64,
        result: Result<Discovery, String>,
    ) {
        if req != self.entries.req || index_gen != self.index_gen {
            return;
        }
        self.entries.busy = false;
        self.entries.cancel = None;

        // If incremental edits bumped `index_content_rev` while this job ran, refresh instead
        // of caching stale data.
        if content_rev != self.index_content_rev {
            let picker_open = matches!(&self.overlay, Some(Overlay::Picker(p)) if p.kind == PickerKind::EntryPoints);
            let has_pending_path = self.entries.pending_path.as_ref().is_some_and(|pp| !pp.waiting_for_index);
            let has_pending_flow = self.entries.pending_flow.as_ref().is_some_and(|pf| !pf.waiting_for_index);
            self.entries.refresh_queued = false;
            if (picker_open || has_pending_path || has_pending_flow) && self.index.is_some() {
                if let Some(Overlay::Picker(p)) = &mut self.overlay
                    && p.kind == PickerKind::EntryPoints
                {
                    p.busy = true;
                }
                self.start_entries_discovery();
            } else if self.index.is_none() {
                if let Some(pf) = self.entries.pending_flow.take()
                    && self.drawer.call_graph.owner_token == pf.owner_token
                {
                    self.drawer.call_graph.busy = false;
                    self.drawer.call_graph.busy_label = None;
                }
                if let Some(pp) = self.entries.pending_path.take()
                    && self.drawer.call_graph.owner_token == pp.owner_token
                {
                    self.drawer.call_graph.busy = false;
                    self.drawer.call_graph.busy_label = None;
                }
                if let Some(Overlay::Picker(p)) = &mut self.overlay
                    && p.kind == PickerKind::EntryPoints
                {
                    p.busy = false;
                }
            }
            self.dirty = true;
            return;
        }

        let requeue = std::mem::take(&mut self.entries.refresh_queued);
        match result {
            Ok(disc) => {
                self.entries.error = None;
                let arc = Arc::new(disc);
                if !arc.partial {
                    self.entries.cache = Some(arc.clone());
                    self.entries.cache_rev = content_rev;
                }
                let is_open = matches!(&self.overlay, Some(Overlay::Picker(p)) if p.kind == PickerKind::EntryPoints);
                if is_open {
                    let prev_id = match &self.overlay {
                        Some(Overlay::Picker(p)) => p
                            .items
                            .get(p.sel)
                            .and_then(|it| it.entry_idx)
                            .and_then(|idx| self.entries.displayed.as_ref()?.entries.get(idx))
                            .map(EntryPoint::stable_id),
                        _ => None,
                    };
                    let new_all = build_entry_pick_items(&self.root, &arc);
                    let new_title = entry_picker_title(&arc);
                    // Swap displayed snapshot and picker items together atomically.
                    self.entries.displayed = Some(arc.clone());
                    if let Some(Overlay::Picker(p)) = &mut self.overlay {
                        p.all = new_all;
                        p.title = new_title;
                        p.busy = false;
                    }
                    self.picker_query_changed();
                    if let Some(want_id) = prev_id
                        && let Some(Overlay::Picker(p)) = &mut self.overlay
                        && let Some(pos) = p.items.iter().position(|it| {
                            it.entry_idx
                                .and_then(|idx| arc.entries.get(idx))
                                .is_some_and(|ep| ep.stable_id() == want_id)
                        })
                    {
                        p.sel = pos;
                        p.view_top = None;
                    }
                }
                if !arc.partial
                    && let Some(pf) = self.entries.pending_flow.take()
                {
                    if pf.index_gen == self.index_gen
                        && pf.owner_token == self.drawer.call_graph.owner_token
                        && self.layout.drawer
                    {
                        self.drawer.call_graph.busy = false;
                        self.drawer.call_graph.busy_label = None;
                        if let Some(ep) = arc.entries.iter().find(|e| e.is_eligible_for_auto())
                            && let Some(def) = ep.def_key().cloned()
                        {
                            self.launch_entry_flow_for_def(def, true, Some(pf.owner_token));
                        } else {
                            self.toast(Level::Info, "no function-level entry point found".into());
                        }
                    } else if pf.owner_token == self.drawer.call_graph.owner_token {
                        self.drawer.call_graph.busy = false;
                        self.drawer.call_graph.busy_label = None;
                    }
                }
                if !arc.partial
                    && let Some(pp) = self.entries.pending_path.take()
                {
                    let in_overlay = matches!(self.overlay, Some(Overlay::GraphCanvas(s)) if s.tab == Tab::CallGraph);
                    let visible = self.layout.drawer || in_overlay;
                    let pin_ok = pp.is_refresh || !self.drawer.call_graph.pinned;
                    if pp.index_gen == self.index_gen
                        && pp.owner_token == self.drawer.call_graph.owner_token
                        && visible
                        && pin_ok
                    {
                        let keys = entry::entry_keys_for_path(&arc);
                        self.start_entry_path_job(
                            pp.strict_target,
                            pp.rel_path,
                            pp.line,
                            pp.lang,
                            keys,
                            pp.is_refresh,
                            pp.preserve_route_keys,
                            pp.preserve_node_key,
                            Some(pp.owner_token),
                            false,
                        );
                    } else if pp.owner_token == self.drawer.call_graph.owner_token {
                        self.drawer.call_graph.busy = false;
                        self.drawer.call_graph.busy_label = None;
                    }
                }
                if requeue
                    && matches!(&self.overlay, Some(Overlay::Picker(p)) if p.kind == PickerKind::EntryPoints)
                    && self.index.is_some()
                {
                    if let Some(Overlay::Picker(p)) = &mut self.overlay {
                        p.busy = true;
                    }
                    self.start_entries_discovery();
                }
            }
            Err(e) => {
                if let Some(pf) = self.entries.pending_flow.take()
                    && pf.owner_token == self.drawer.call_graph.owner_token
                {
                    self.drawer.call_graph.busy = false;
                    self.drawer.call_graph.busy_label = None;
                }
                if let Some(pp) = self.entries.pending_path.take()
                    && pp.owner_token == self.drawer.call_graph.owner_token
                {
                    self.drawer.call_graph.busy = false;
                    self.drawer.call_graph.busy_label = None;
                    if self.drawer.call_graph.graph.is_none() && e != "cancelled" {
                        self.drawer.call_graph.error = Some(format!("entry discovery failed: {e}"));
                    }
                }
                if e != "cancelled" {
                    self.entries.error = Some(e.clone());
                }
                if let Some(Overlay::Picker(p)) = &mut self.overlay
                    && p.kind == PickerKind::EntryPoints
                {
                    p.busy = false;
                    if e != "cancelled" && p.items.is_empty() {
                        p.title = "Entry Points (discovery failed)".into();
                    }
                }
                if e != "cancelled" {
                    self.toast(Level::Warn, format!("entry discovery failed: {e}"));
                }
            }
        }
        self.dirty = true;
    }

    /// Accepts the selected item in `PickerKind::EntryPoints`, verifying the workspace boundary.
    pub(super) fn accept_entry_picker_item(&mut self, item: &PickItem) {
        let ep = item.entry_idx.and_then(|idx| self.entries.displayed.as_ref()?.entries.get(idx)).cloned();
        let Some(ep) = ep else {
            return self.toast(Level::Warn, "selected entry is no longer available — refresh with :entries!".into());
        };
        let Some(canon) = entry::confined_workspace_file(&self.root, ep.rel_path()) else {
            return self.toast(
                Level::Warn,
                format!("cannot open {}: file is missing or outside workspace", text::sanitize_inline(ep.rel_path())),
            );
        };
        let pos = match &ep.kind {
            EntryKind::FileOnly { .. } => None,
            _ => Some(Cursor::new(ep.line() as usize, ep.col() as usize)),
        };
        self.open_path(&canon, pos, true);
        self.center_if_offscreen();
        self.focus = Focus::Code;
    }

    /// Launches pinned Startup Flow for the highlighted Entry Points picker row (`Ctrl-g`).
    /// Reads from the currently displayed snapshot even while a refresh is in flight.
    pub(super) fn entry_flow_from_picker(&mut self) {
        let ep = match &self.overlay {
            Some(Overlay::Picker(p)) if p.kind == PickerKind::EntryPoints => p
                .items
                .get(p.sel)
                .and_then(|it| it.entry_idx)
                .and_then(|idx| self.entries.displayed.as_ref()?.entries.get(idx))
                .cloned(),
            _ => None,
        };
        let Some(ep) = ep else {
            return self.toast(Level::Info, "no entry selected yet".into());
        };
        let Some(canon) = entry::confined_workspace_file(&self.root, ep.rel_path()) else {
            return self.toast(
                Level::Warn,
                format!("cannot open {}: file is missing or outside workspace", text::sanitize_inline(ep.rel_path())),
            );
        };
        match &ep.kind {
            EntryKind::Resolved { def, .. } => {
                let def = def.clone();
                self.overlay = None;
                let opened = self.open_path(&canon, Some(Cursor::new(def.line as usize, def.col as usize)), true);
                if !opened {
                    return;
                }
                self.center_if_offscreen();
                self.launch_entry_flow_for_def(def, false, None);
            }
            EntryKind::FileOnly { .. } => {
                self.overlay = None;
                if self.open_path(&canon, None, true) {
                    self.center_if_offscreen();
                    self.focus = Focus::Code;
                }
                self.toast(Level::Info, "file-level entry — no function-level startup flow".into());
            }
            EntryKind::Unresolved { line, col, ambiguous, .. } => {
                self.overlay = None;
                if self.open_path(&canon, Some(Cursor::new(*line as usize, *col as usize)), true) {
                    self.center_if_offscreen();
                    self.focus = Focus::Code;
                }
                let reason = if *ambiguous {
                    "ambiguous entry definition — refresh with :entries!"
                } else {
                    "unresolved entry — no function-level startup flow (refresh with :entries!)"
                };
                self.toast(Level::Info, reason.into());
            }
        }
    }

    /// Launches pinned Startup Flow (`:entry-flow`): uses the enclosing function if present,
    /// otherwise the highest-ranked auto-eligible entry (including pinned tests).
    pub(super) fn entry_flow_command(&mut self) {
        if self.is_markdown_preview() {
            return self.toast(Level::Info, "switch to raw view (Space M) for this action".into());
        }
        if self.index.is_none() {
            return self.toast(Level::Warn, "index is not available for graphs".into());
        }
        if self.index_progress().is_some_and(|(p, ..)| p == Phase::Failed) {
            return self.toast(Level::Warn, "index failed — startup flow unavailable".into());
        }
        if let Some(def) = self.code_here_def() {
            self.launch_entry_flow_for_def(def, false, None);
            return;
        }
        if let Some(buf) = &self.code.buf
            && buf.lang.is_indexed()
            && buf.parseable()
            && self.syntax_for(buf).is_none()
            && self.parsing.contains(&(buf.path.clone(), buf.rev))
        {
            return self.toast(Level::Info, "parsing file — try again in a moment".into());
        }
        // No enclosing function: pick the top-ranked auto-eligible entry.
        if self.index_ready_for_full_discovery()
            && let Some(cached) = self.entries.cache.clone()
            && !cached.partial
            && self.entries.cache_rev == self.index_content_rev
        {
            if let Some(ep) = cached.entries.iter().find(|e| e.is_eligible_for_auto())
                && let Some(def) = ep.def_key().cloned()
            {
                self.launch_entry_flow_for_def(def, true, None);
            } else {
                self.toast(Level::Info, "no function-level entry point found".into());
            }
            return;
        }
        // Cache missing or stale: reserve Call Graph owner token and queue behind index/discovery.
        let owner_token = self.reserve_call_graph_owner();
        let waiting_for_index = !self.index_ready_for_full_discovery();
        self.entries.pending_flow =
            Some(PendingEntryFlow { owner_token, index_gen: self.index_gen, waiting_for_index });
        self.drawer.tab = Some(Tab::CallGraph);
        self.drawer.last_graph_tab = Some(Tab::CallGraph);
        self.drawer.call_graph.busy = true;
        self.drawer.call_graph.busy_label = waiting_for_index.then_some("Waiting for index…");
        if self.drawer.call_graph.graph.is_none() {
            self.drawer.call_graph.error = None;
        }
        self.layout.drawer = true;
        self.focus = Focus::Drawer;
        if !waiting_for_index {
            self.start_entries_discovery();
        }
        self.dirty = true;
    }

    fn launch_entry_flow_for_def(&mut self, def: DefKey, jump_first: bool, existing_owner: Option<u64>) {
        if jump_first {
            let Some(canon) = entry::confined_workspace_file(&self.root, &def.rel_path) else {
                return self.toast(
                    Level::Warn,
                    format!(
                        "cannot open {}: file is missing or outside workspace",
                        text::sanitize_inline(&def.rel_path)
                    ),
                );
            };
            if !self.open_path(&canon, Some(Cursor::new(def.line as usize, def.col as usize)), true) {
                return;
            }
            self.center_if_offscreen();
        }
        self.start_entry_flow(def, existing_owner);
    }

    /// Launches Entry Path (`g p` / `:entry-path`) for the enclosing function under the cursor.
    pub(super) fn open_entry_path(&mut self) {
        if self.is_markdown_preview() {
            return self.toast(Level::Info, "switch to raw view (Space M) for this action".into());
        }
        if self.guard_pinned_call_graph() {
            return;
        }
        if self.index.is_none() {
            return self.toast(Level::Warn, "index is not available for entry paths".into());
        }
        if self.index_progress().is_some_and(|(p, ..)| p == Phase::Failed) {
            return self.toast(Level::Warn, "index failed — entry paths unavailable".into());
        }
        let Some(buf) = self.code.buf.clone() else {
            return self.toast(Level::Info, "no file open".into());
        };
        if !buf.lang.is_indexed() {
            return self.toast(Level::Info, "entry paths require an indexed language".into());
        }
        let strict_target = self.code_here_def();
        if strict_target.is_none() && self.syntax_for(&buf).is_some() {
            return self.toast(
                Level::Info,
                "no enclosing function under the cursor — move inside a function to trace entry paths".into(),
            );
        }
        let rel_path = self.rel(&buf.path);
        let line = self.code.cur.line as u32;
        let lang = buf.lang;

        // If full index & fresh completed discovery cache exist, launch one bounded search immediately.
        if self.index_ready_for_full_discovery()
            && let Some(cached) = self.entries.cache.clone()
            && !cached.partial
            && self.entries.cache_rev == self.index_content_rev
        {
            let keys = entry::entry_keys_for_path(&cached);
            self.start_entry_path_job(strict_target, rel_path, line, lang, keys, false, None, None, None, true);
            return;
        }

        // Otherwise reserve the Call Graph tab owner and queue behind index/discovery completion.
        let owner_token = self.reserve_call_graph_owner();
        let waiting_for_index = !self.index_ready_for_full_discovery();
        self.entries.pending_path = Some(PendingEntryPath {
            owner_token,
            index_gen: self.index_gen,
            strict_target,
            rel_path,
            line,
            lang,
            is_refresh: false,
            preserve_route_keys: None,
            preserve_node_key: None,
            waiting_for_index,
        });
        self.drawer.tab = Some(Tab::CallGraph);
        self.drawer.last_graph_tab = Some(Tab::CallGraph);
        self.drawer.call_graph.busy = true;
        self.drawer.call_graph.busy_label =
            Some(if waiting_for_index { "Waiting for index…" } else { "Finding routes…" });
        if self.drawer.call_graph.graph.is_none() {
            self.drawer.call_graph.error = None;
        }
        if !matches!(self.overlay, Some(Overlay::GraphCanvas(_))) {
            self.layout.drawer = true;
            self.focus = Focus::Drawer;
        }
        if !waiting_for_index {
            self.start_entries_discovery();
        }
        self.dirty = true;
    }

    /// Queues an explicit `:graph-refresh` / `R` for a saved Entry Path target without
    /// substituting the current cursor, refreshing discovery first when its cache is stale.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn queue_entry_path_refresh(
        &mut self,
        strict_target: Option<DefKey>,
        rel_path: String,
        line: u32,
        lang: LanguageId,
        preserve_route_keys: Option<Vec<DefKey>>,
        preserve_node_key: Option<DefKey>,
    ) {
        if self.index.is_none() {
            return self.toast(Level::Warn, "index is not available for entry paths".into());
        }
        if self.index_progress().is_some_and(|(p, ..)| p == Phase::Failed) {
            return self.toast(Level::Warn, "index failed — entry paths unavailable".into());
        }
        if self.index_ready_for_full_discovery()
            && let Some(cached) = self.entries.cache.clone()
            && !cached.partial
            && self.entries.cache_rev == self.index_content_rev
        {
            let keys = entry::entry_keys_for_path(&cached);
            self.start_entry_path_job(
                strict_target,
                rel_path,
                line,
                lang,
                keys,
                true,
                preserve_route_keys,
                preserve_node_key,
                None,
                false,
            );
            return;
        }
        let owner_token = self.reserve_call_graph_owner();
        let waiting_for_index = !self.index_ready_for_full_discovery();
        self.entries.pending_path = Some(PendingEntryPath {
            owner_token,
            index_gen: self.index_gen,
            strict_target,
            rel_path,
            line,
            lang,
            is_refresh: true,
            preserve_route_keys,
            preserve_node_key,
            waiting_for_index,
        });
        self.drawer.call_graph.busy = true;
        self.drawer.call_graph.busy_label =
            Some(if waiting_for_index { "Waiting for index…" } else { "Finding routes…" });
        if !waiting_for_index {
            self.start_entries_discovery();
        }
        self.dirty = true;
    }

    fn on_pins_changed(&mut self) {
        self.save_session();
        self.invalidate_entries(true);
        if self.drawer.call_graph.is_entry_path() {
            self.mark_call_graph_stale();
        }
    }

    fn buffer_entry_defs(&self, buf: &SourceBuffer) -> Vec<(DefKey, Option<i64>)> {
        let Some(syn) = self.syntax_for(buf) else { return Vec::new() };
        let rel = self.rel(&buf.path);
        syn.extract
            .symbols
            .iter()
            .filter(|s| !s.is_declaration && entry::is_entry_symbol_kind(s.kind))
            .map(|s| (def_key_for_sym(rel.clone(), buf.lang, s), None))
            .collect()
    }

    /// Removes the highlighted pinned entry (including an unresolved pin) directly from the picker.
    pub(super) fn unpin_selected_entry_in_picker(&mut self) {
        let ep = match &self.overlay {
            Some(Overlay::Picker(p)) if p.kind == PickerKind::EntryPoints => p
                .items
                .get(p.sel)
                .and_then(|it| it.entry_idx)
                .and_then(|idx| self.entries.displayed.as_ref()?.entries.get(idx))
                .cloned(),
            _ => None,
        };
        let Some(ep) = ep else { return };
        if !ep.is_pinned() {
            return self.toast(Level::Info, "selected entry is not pinned".into());
        }
        let mut removed = false;
        match &ep.kind {
            EntryKind::Resolved { def, .. } => {
                if let Some(canon) = entry::confined_workspace_file(&self.root, &def.rel_path)
                    && let Some(buf) = self.buffers.peek(&canon)
                {
                    let defs = self.buffer_entry_defs(&buf);
                    if !defs.is_empty() {
                        let before = self.entries.pins.len();
                        self.entries.pins.retain(|p| !pin_matches_def(p, def, &defs));
                        removed = self.entries.pins.len() != before;
                    }
                }
                if !removed {
                    removed = self.remove_pin_matching(
                        &def.rel_path,
                        &def.name,
                        Some(&def.qualified_name),
                        def.line as usize,
                    );
                }
            }
            EntryKind::Unresolved { rel_path, line, col, name, .. } => {
                if let Some(idx) = self.entries.pins.iter().position(|p| {
                    p.rel_path == *rel_path && p.name == *name && p.line == *line as usize && p.col == *col as usize
                }) {
                    self.entries.pins.remove(idx);
                    removed = true;
                } else {
                    removed = self.remove_pin_matching(rel_path, name, None, *line as usize);
                }
            }
            EntryKind::FileOnly { .. } => {}
        }
        if removed {
            self.on_pins_changed();
            self.toast(Level::Info, format!("unpinned '{}'", text::sanitize_inline(ep.name())));
        }
    }

    /// Pins the enclosing entry-eligible function under the cursor (`:entry-pin`).
    pub(super) fn entry_pin_current(&mut self) {
        if self.is_markdown_preview() {
            return self.toast(Level::Info, "switch to raw view (Space M) for this action".into());
        }
        let Some(buf) = self.code.buf.clone() else {
            return self.toast(Level::Info, "no file open".into());
        };
        let rel = self.rel(&buf.path);
        if entry::confined_workspace_file(&self.root, &rel).is_none() {
            return self.toast(Level::Warn, "cannot pin entry outside the active workspace".into());
        }
        let Some(sym) = self.enclosing_entry_symbol(&buf, self.code.cur.line) else {
            let msg = if buf.lang.is_indexed()
                && buf.parseable()
                && self.syntax_for(&buf).is_none()
                && self.parsing.contains(&(buf.path.clone(), buf.rev))
            {
                "parsing file — try again in a moment"
            } else {
                "no function under the cursor"
            };
            return self.toast(Level::Info, msg.into());
        };
        let sym_def = def_key_for_sym(rel.clone(), buf.lang, &sym);
        let defs = self.buffer_entry_defs(&buf);
        let pin = PinnedEntry {
            rel_path: rel,
            line: sym.line as usize,
            col: sym.col as usize,
            name: sym.name.clone(),
            qualified_name: sym.qualified_name.clone(),
        };
        let matching_indices: Vec<usize> = self
            .entries
            .pins
            .iter()
            .enumerate()
            .filter_map(|(i, p)| pin_matches_def(p, &sym_def, &defs).then_some(i))
            .collect();
        if let Some(&first) = matching_indices.first() {
            let mut updated = false;
            if self.entries.pins[first] != pin {
                self.entries.pins[first] = pin;
                updated = true;
            }
            for &dup in matching_indices[1..].iter().rev() {
                self.entries.pins.remove(dup);
                updated = true;
            }
            if updated {
                self.save_session();
                self.invalidate_entries(true);
            }
            return self.toast(Level::Info, format!("'{}' is already pinned as an entry point", sym.name));
        }
        if self.entries.pins.len() >= MAX_PINNED_ENTRIES {
            return self.toast(Level::Warn, format!("entry pin limit reached ({MAX_PINNED_ENTRIES}); unpin one first"));
        }
        self.entries.pins.push(pin);
        self.on_pins_changed();
        self.toast(Level::Info, format!("pinned '{}' as entry point", sym.name));
    }

    /// Unpins the enclosing function (or a pin at the cursor line) (`:entry-unpin`).
    pub(super) fn entry_unpin_current(&mut self) {
        if self.is_markdown_preview() {
            return self.toast(Level::Info, "switch to raw view (Space M) for this action".into());
        }
        let Some(buf) = self.code.buf.clone() else {
            return self.toast(Level::Info, "no file open".into());
        };
        let rel = self.rel(&buf.path);
        if let Some(sym) = self.enclosing_entry_symbol(&buf, self.code.cur.line) {
            let sym_def = def_key_for_sym(rel.clone(), buf.lang, &sym);
            let defs = self.buffer_entry_defs(&buf);
            let before = self.entries.pins.len();
            self.entries.pins.retain(|p| !pin_matches_def(p, &sym_def, &defs));
            if self.entries.pins.len() != before {
                self.on_pins_changed();
                return self.toast(Level::Info, format!("unpinned '{}'", sym.name));
            }
            return self.toast(Level::Info, format!("'{}' is not pinned as an entry point", sym.name));
        }
        // Fallback: allow unpinning a stale/unresolved pin directly on its saved line.
        let cur_line = self.code.cur.line;
        if let Some(idx) = self.entries.pins.iter().position(|p| p.rel_path == rel && p.line == cur_line) {
            let removed = self.entries.pins.remove(idx);
            self.on_pins_changed();
            return self.toast(Level::Info, format!("unpinned '{}'", removed.name));
        }
        self.toast(Level::Info, "no pinned entry point under the cursor".into());
    }

    /// True when the enclosing entry-eligible function under the cursor is pinned.
    pub fn is_current_entry_pinned(&self) -> bool {
        let Some(buf) = &self.code.buf else { return false };
        let rel = self.rel(&buf.path);
        if let Some(sym) = self.enclosing_entry_symbol(buf, self.code.cur.line) {
            let sym_def = def_key_for_sym(rel, buf.lang, &sym);
            let defs = self.buffer_entry_defs(buf);
            return self.entries.pins.iter().any(|p| pin_matches_def(p, &sym_def, &defs));
        }
        self.entries.pins.iter().any(|p| p.rel_path == rel && p.line == self.code.cur.line)
    }

    fn remove_pin_matching(&mut self, rel_path: &str, name: &str, qname: Option<&str>, line: usize) -> bool {
        // Exact match first, then unique/nearest by qualified name or compatible name in the same file.
        if let Some(idx) = self.entries.pins.iter().position(|p| {
            p.rel_path == rel_path
                && p.name == name
                && p.line == line
                && (qname.is_none() || p.qualified_name.is_empty() || Some(p.qualified_name.as_str()) == qname)
        }) {
            self.entries.pins.remove(idx);
            return true;
        }
        if let Some(qn) = qname
            && !qn.is_empty()
            && let Some((idx, _)) = self
                .entries
                .pins
                .iter()
                .enumerate()
                .filter(|(_, p)| p.rel_path == rel_path && !p.qualified_name.is_empty() && p.qualified_name == qn)
                .min_by_key(|(_, p)| p.line.abs_diff(line))
        {
            self.entries.pins.remove(idx);
            return true;
        }
        if let Some((idx, _)) = self
            .entries
            .pins
            .iter()
            .enumerate()
            .filter(|(_, p)| {
                p.rel_path == rel_path
                    && p.name == name
                    && (qname.is_none() || p.qualified_name.is_empty() || Some(p.qualified_name.as_str()) == qname)
            })
            .min_by_key(|(_, p)| p.line.abs_diff(line))
        {
            self.entries.pins.remove(idx);
            return true;
        }
        false
    }
}

fn def_key_for_sym(rel_path: String, lang: LanguageId, sym: &crate::model::ExtractedSymbol) -> DefKey {
    DefKey {
        rel_path,
        lang,
        qualified_name: sym.qualified_name.clone(),
        name: sym.name.clone(),
        kind: sym.kind,
        line: sym.line,
        col: sym.col,
    }
}

fn pin_matches_def(pin: &PinnedEntry, def: &DefKey, defs: &[(DefKey, Option<i64>)]) -> bool {
    if pin.rel_path != def.rel_path || pin.name != def.name {
        return false;
    }
    if !pin.qualified_name.is_empty() && !def.qualified_name.is_empty() && pin.qualified_name != def.qualified_name {
        return false;
    }
    if pin.line == def.line as usize && pin.col == def.col as usize {
        return true;
    }
    matches!(entry::match_pin_in_defs(pin, defs), entry::FileDefMatch::Found(matched, _) if matched == *def)
}

fn entry_picker_title(disc: &Discovery) -> String {
    let n = disc.entries.len();
    if disc.partial {
        format!("Entry Points ({n} — partial, indexing…)")
    } else if disc.truncated {
        format!("Entry Points ({n}+)")
    } else {
        format!("Entry Points ({n})")
    }
}

fn build_entry_pick_items(root: &Path, disc: &Discovery) -> Vec<PickItem> {
    disc.entries
        .iter()
        .enumerate()
        .map(|(idx, ep)| {
            let label = clip(&text::sanitize_inline(ep.name()), 120);
            let path_clean = text::sanitize_inline(ep.rel_path());
            let loc = match &ep.kind {
                EntryKind::FileOnly { .. } => path_clean,
                _ => format!("{path_clean}:{}", u64::from(ep.line()) + 1),
            };
            let tags = clip(&text::sanitize_inline(&ep.tags_label()), 80);
            let calls = if disc.partial || ep.def_key().is_none() {
                String::new()
            } else if ep.call_sites == 1 {
                " · 1 call site".into()
            } else {
                format!(" · {} call sites", ep.call_sites)
            };
            let detail = format!("{loc}  [{tags}]{calls}");
            let (path, pos) = match entry::confined_workspace_file(root, ep.rel_path()) {
                Some(p) => (
                    Some(p),
                    match &ep.kind {
                        EntryKind::FileOnly { .. } => None,
                        _ => Some((ep.line() as usize, ep.col() as usize)),
                    },
                ),
                None => (None, None),
            };
            PickItem {
                label,
                detail,
                path,
                pos,
                theme: None,
                link_dest: None,
                entry_idx: Some(idx),
                site_idx: None,
                matches: Vec::new(),
            }
        })
        .collect()
}
