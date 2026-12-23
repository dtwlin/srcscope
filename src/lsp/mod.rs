//! Workspace-trust-gated Language Server Protocol manager and typed request helpers.
//!
//! No language server subprocess is ever spawned until the workspace is explicitly trusted
//! (see [`crate::trust`]). While a server is untrusted, disabled, missing, starting, or
//! indexing, [`LspManager::ready_client`] returns `None` so callers serve local index
//! results at 0ms.

pub mod client;
pub mod proto;
pub mod registry;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::json;

use crate::config::LspConfig;
use crate::graph::model::{
    CallDir, DEFAULT_FANOUT, Graph, GraphEdge, GraphEdgeKind, GraphKind, GraphNode, MAX_EXPANDED_FANOUT, MAX_NODES,
    NodeTarget,
};
use crate::lsp::client::{LspClient, LspError, ServerState, StatusCallback};
use crate::lsp::proto::{
    HierarchyItem, LspHover, LspLocation, PositionEncoding, byte_col_to_lsp, lsp_col_to_byte, lsp_symbol_kind,
    parse_call_hierarchy_neighbors, parse_hierarchy_items, parse_hover, parse_locations, path_to_uri,
};
use crate::lsp::registry::{LspServerId, ServerResolution, is_server_available, resolve_server};
use crate::model::{LanguageId, Visibility};
use crate::nav::buffer::{MAX_PARSE_BYTES, SourceBuffer};
use crate::trust::{TrustStatus, TrustStore, evaluate};
use crate::workspace::rel_path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavQueryKind {
    Definition,
    Declaration,
    TypeDefinition,
    Implementation,
    References,
}

impl NavQueryKind {
    pub fn method(self) -> &'static str {
        match self {
            NavQueryKind::Definition => "textDocument/definition",
            NavQueryKind::Declaration => "textDocument/declaration",
            NavQueryKind::TypeDefinition => "textDocument/typeDefinition",
            NavQueryKind::Implementation => "textDocument/implementation",
            NavQueryKind::References => "textDocument/references",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            NavQueryKind::Definition => "definition",
            NavQueryKind::Declaration => "declaration",
            NavQueryKind::TypeDefinition => "type definition",
            NavQueryKind::Implementation => "implementations",
            NavQueryKind::References => "references",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServerSlotStatus {
    Disabled,
    NotInstalled(String),
    InvalidConfig(String),
    Live(ServerState),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusBadge {
    pub text: String,
    pub exact: bool,
    pub busy: bool,
}

pub struct LspManager {
    root: PathBuf,
    cfg: LspConfig,
    data_dir: Option<PathBuf>,
    trust_path: Option<PathBuf>,
    trust_store: TrustStore,
    trust_status: TrustStatus,
    cli_no_lsp: bool,
    cli_trust_lsp: bool,
    next_gen: u64,
    clients: HashMap<LspServerId, Arc<LspClient>>,
    client_gens: HashMap<LspServerId, u64>,
    client_seqs: HashMap<LspServerId, u64>,
    slots: HashMap<LspServerId, ServerSlotStatus>,
    availability: HashMap<LspServerId, bool>,
    pending_shutdowns: Vec<std::thread::JoinHandle<()>>,
    on_status: StatusCallback,
}

impl LspManager {
    pub fn new(
        root: PathBuf,
        cfg: LspConfig,
        data_dir: Option<PathBuf>,
        cli_no_lsp: bool,
        cli_trust_lsp: bool,
        on_status: StatusCallback,
    ) -> LspManager {
        let trust_path = TrustStore::path_for(data_dir.as_deref());
        let trust_store = trust_path.as_deref().map(TrustStore::load).unwrap_or_default();
        let trust_status = evaluate(&root, cfg.enabled, cli_no_lsp, cli_trust_lsp, &cfg.trusted_prefixes, &trust_store);
        LspManager {
            root,
            cfg,
            data_dir,
            trust_path,
            trust_store,
            trust_status,
            cli_no_lsp,
            cli_trust_lsp,
            next_gen: 0,
            clients: HashMap::new(),
            client_gens: HashMap::new(),
            client_seqs: HashMap::new(),
            slots: HashMap::new(),
            availability: HashMap::new(),
            pending_shutdowns: Vec::new(),
            on_status,
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn request_timeout(&self) -> Duration {
        self.cfg.request_timeout()
    }

    pub fn trust_status(&self) -> &TrustStatus {
        &self.trust_status
    }

    pub fn is_trusted(&self) -> bool {
        self.trust_status.is_trusted()
    }

    pub fn is_disabled(&self) -> bool {
        matches!(self.trust_status, TrustStatus::Disabled)
    }

    /// Updates `[lsp].enabled` live (e.g. from Settings modal), stopping active servers when disabled.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.cfg.enabled = enabled;
        if !enabled {
            self.stop_all_async();
        }
        self.trust_status = evaluate(
            &self.root,
            self.cfg.enabled,
            self.cli_no_lsp,
            self.cli_trust_lsp,
            &self.cfg.trusted_prefixes,
            &self.trust_store,
        );
    }

    /// Updates cached slot state when a client's status callback fires on the UI thread.
    /// Returns `false` if `(id, generation, seq)` belongs to a stopped/superseded server
    /// instance, arrived out of order, or would overwrite a terminal `Failed`/`Stopped` state.
    pub fn on_server_state(&mut self, id: LspServerId, generation: u64, seq: u64, state: ServerState) -> bool {
        if self.client_gens.get(&id) != Some(&generation) {
            return false;
        }
        let Some(client) = self.clients.get(&id) else {
            return false;
        };
        if self.client_seqs.get(&id).is_some_and(|&prev| seq <= prev) {
            return false;
        }
        // Never allow a stale non-terminal event to overwrite an already-failed/stopped client.
        if !matches!(state, ServerState::Failed(_) | ServerState::Stopped)
            && matches!(client.state(), ServerState::Failed(_) | ServerState::Stopped)
        {
            return false;
        }
        let is_failed = matches!(state, ServerState::Failed(_));
        self.client_seqs.insert(id, seq);
        self.slots.insert(id, ServerSlotStatus::Live(state));
        // Retire failed clients immediately so their subprocess group is killed/reaped and
        // helper threads are joined off the UI thread (while keeping `slots[id] = Failed`
        // so non-forced `ensure_started` does not respawn a broken server).
        if is_failed {
            self.client_gens.remove(&id);
            self.client_seqs.remove(&id);
            if let Some(old) = self.clients.remove(&id) {
                self.spawn_async_shutdown(vec![old]);
            }
        }
        true
    }

    /// Persists trust for the active workspace and refreshes [`TrustStatus`].
    pub fn trust_workspace(&mut self) -> Result<String, String> {
        if self.is_disabled() {
            return Err("LSP is disabled (--no-lsp or [lsp] enabled = false)".into());
        }
        if let Err(e) = self.trust_store.trust(&self.root, self.trust_path.as_deref()) {
            return Err(format!("could not persist workspace trust: {e}"));
        }
        self.trust_status = evaluate(
            &self.root,
            self.cfg.enabled,
            self.cli_no_lsp,
            self.cli_trust_lsp,
            &self.cfg.trusted_prefixes,
            &self.trust_store,
        );
        Ok(format!("trusted {} for language servers", self.root.display()))
    }

    /// Revokes persisted workspace trust and stops all running language servers off the UI thread.
    pub fn untrust_workspace(&mut self) -> Result<String, String> {
        self.stop_all_async();
        let save_err = self.trust_store.untrust(&self.root, self.trust_path.as_deref()).err();
        self.cli_trust_lsp = false;
        self.trust_status = evaluate(
            &self.root,
            self.cfg.enabled,
            self.cli_no_lsp,
            self.cli_trust_lsp,
            &self.cfg.trusted_prefixes,
            &self.trust_store,
        );
        if let Some(e) = save_err {
            return Err(format!("servers stopped, but could not update workspace trust file: {e}"));
        }
        if let TrustStatus::PrefixTrusted(p) = &self.trust_status {
            Ok(format!("stopped servers (note: still trusted via [lsp].trusted_prefixes: {})", p.display()))
        } else {
            Ok("workspace untrusted; language servers stopped".into())
        }
    }

    /// Starts `id` if the workspace is trusted and no attempt has been made yet (or if `force`
    /// retries a previously failed/missing server). Never spawns when untrusted or disabled.
    /// When `force == false` and a previous instance failed, returns `Err` immediately
    /// without respawning or blocking.
    pub fn ensure_started(&mut self, id: LspServerId, force: bool) -> Result<Arc<LspClient>, String> {
        if !self.is_trusted() {
            return Err(if self.is_disabled() {
                "LSP is disabled".into()
            } else {
                format!("workspace is untrusted — run :trust to start {}", id.name())
            });
        }
        if let Some(c) = self.clients.get(&id) {
            if !force {
                return match c.state() {
                    ServerState::Failed(msg) => {
                        self.slots.insert(id, ServerSlotStatus::Live(ServerState::Failed(msg.clone())));
                        self.client_gens.remove(&id);
                        self.client_seqs.remove(&id);
                        if let Some(old) = self.clients.remove(&id) {
                            self.spawn_async_shutdown(vec![old]);
                        }
                        Err(msg)
                    }
                    ServerState::Stopped => Err(format!("{} is stopped", id.name())),
                    _ => Ok(c.clone()),
                };
            }
            if let Some(old) = self.clients.remove(&id) {
                self.client_gens.remove(&id);
                self.client_seqs.remove(&id);
                self.spawn_async_shutdown(vec![old]);
            }
        } else if !force && let Some(prev) = self.slots.get(&id) {
            return Err(match prev {
                ServerSlotStatus::Disabled => format!("{} is disabled in config.toml", id.name()),
                ServerSlotStatus::NotInstalled(bin) => format!("{} not found on PATH ({bin})", id.name()),
                ServerSlotStatus::InvalidConfig(e) => e.clone(),
                ServerSlotStatus::Live(ServerState::Failed(e)) => e.clone(),
                ServerSlotStatus::Live(_) => format!("{} is not running", id.name()),
            });
        }

        match resolve_server(id, &self.cfg, &self.root, self.data_dir.as_deref()) {
            ServerResolution::Ready(spec) => {
                self.availability.insert(id, true);
                self.next_gen += 1;
                let generation = self.next_gen;
                match LspClient::spawn(&spec, generation, &self.root, self.on_status.clone()) {
                    Ok(client) => {
                        let client = Arc::new(client);
                        self.slots.insert(id, ServerSlotStatus::Live(ServerState::Starting));
                        self.client_gens.insert(id, generation);
                        self.client_seqs.insert(id, 0);
                        self.clients.insert(id, client.clone());
                        Ok(client)
                    }
                    Err(e) => {
                        self.slots.insert(id, ServerSlotStatus::Live(ServerState::Failed(e.clone())));
                        Err(e)
                    }
                }
            }
            ServerResolution::Disabled => {
                self.availability.insert(id, false);
                self.slots.insert(id, ServerSlotStatus::Disabled);
                Err(format!("{} is disabled in config.toml", id.name()))
            }
            ServerResolution::NotInstalled(bin) => {
                self.availability.insert(id, false);
                self.slots.insert(id, ServerSlotStatus::NotInstalled(bin.clone()));
                Err(format!("{} not found on PATH ({bin})", id.name()))
            }
            ServerResolution::InvalidConfig(e) => {
                self.availability.insert(id, false);
                self.slots.insert(id, ServerSlotStatus::InvalidConfig(e.clone()));
                Err(e)
            }
        }
    }

    /// Returns a running, `Ready` client for `lang`, or `None` for immediate 0ms local fallback.
    pub fn ready_client(&self, lang: LanguageId) -> Option<Arc<LspClient>> {
        if !self.is_trusted() {
            return None;
        }
        let id = LspServerId::for_language(lang)?;
        let client = self.clients.get(&id)?;
        client.state().is_ready().then(|| client.clone())
    }

    /// Returns any currently running client for `id` (even while starting/indexing).
    pub fn running_client(&self, id: LspServerId) -> Option<Arc<LspClient>> {
        self.clients.get(&id).cloned()
    }

    /// Returns the server's live state for `lang` if any slot exists.
    pub fn slot_for_language(&self, lang: LanguageId) -> Option<(LspServerId, &ServerSlotStatus)> {
        let id = LspServerId::for_language(lang)?;
        Some((id, self.slots.get(&id)?))
    }

    /// Lazily starts the language server for `buf.lang` (when trusted) and sends `didOpen`.
    pub fn did_open(&mut self, buf: &SourceBuffer) {
        if !self.is_trusted() || buf.binary || buf.too_large {
            return;
        }
        let Some(id) = LspServerId::for_language(buf.lang) else { return };
        if let Ok(client) = self.ensure_started(id, false) {
            client.did_open(&buf.path, buf.lang, &buf.text);
        }
    }

    /// Sends `didClose` for an evicted or closed buffer to every running server that tracks it.
    pub fn did_close(&self, path: &Path) {
        for client in self.clients.values() {
            client.did_close(path);
        }
    }

    /// Sends `didClose` + `didOpen` for a buffer reloaded from disk (e.g. after `$EDITOR`).
    /// If the reloaded file became binary or oversized, closes it on the server without reopening.
    pub fn reopen(&mut self, buf: &SourceBuffer) {
        if !self.is_trusted() {
            return;
        }
        if buf.binary || buf.too_large || buf.text.len() > MAX_PARSE_BYTES {
            self.did_close(&buf.path);
            return;
        }
        let Some(id) = LspServerId::for_language(buf.lang) else {
            self.did_close(&buf.path);
            return;
        };
        if let Some(client) = self.clients.get(&id) {
            client.reopen(&buf.path, buf.lang, &buf.text);
        }
    }

    /// Cancels an in-flight application request on any running server that owns it.
    pub fn cancel(&self, app_req_id: u64) {
        for client in self.clients.values() {
            client.cancel(app_req_id);
        }
    }

    pub fn any_starting_or_indexing(&self) -> bool {
        self.clients.values().any(|c| matches!(c.state(), ServerState::Starting | ServerState::Indexing { .. }))
    }

    fn spawn_async_shutdown(&mut self, clients: Vec<Arc<LspClient>>) {
        self.pending_shutdowns.retain(|h| !h.is_finished());
        if let Some(handle) = shutdown_clients_async(clients) {
            self.pending_shutdowns.push(handle);
        }
    }

    /// Stops and reaps a failed/timed-out server synchronously (used by `srcscope eval`),
    /// recording `Failed(reason)` in `slots` so sibling languages sharing `id` do not respawn it.
    pub fn retire_failed_sync(&mut self, id: LspServerId, reason: String) {
        self.client_gens.remove(&id);
        self.client_seqs.remove(&id);
        self.slots.insert(id, ServerSlotStatus::Live(ServerState::Failed(reason)));
        if let Some(old) = self.clients.remove(&id) {
            old.shutdown();
        }
    }

    /// Stops all running servers asynchronously (never blocks the UI thread).
    pub fn stop_all_async(&mut self) {
        let old: Vec<Arc<LspClient>> = self.clients.drain().map(|(_, c)| c).collect();
        self.client_gens.clear();
        self.client_seqs.clear();
        self.slots.clear();
        self.spawn_async_shutdown(old);
    }

    /// Stops all running servers synchronously with bounded shutdown (used on process exit & `eval`),
    /// and joins any in-flight async teardown threads so no language server subprocess is orphaned.
    pub fn shutdown_all(&mut self) {
        let old: Vec<Arc<LspClient>> = self.clients.drain().map(|(_, c)| c).collect();
        self.client_gens.clear();
        self.client_seqs.clear();
        self.slots.clear();
        for c in old {
            c.shutdown();
        }
        for h in self.pending_shutdowns.drain(..) {
            let _ = h.join();
        }
    }

    /// Restarts all previously active servers (or the server for `active_buf`) without blocking
    /// the UI thread on old server teardown.
    pub fn restart(&mut self, active_buf: Option<&SourceBuffer>) -> Result<String, String> {
        if !self.is_trusted() {
            return Err("workspace is untrusted — run :trust first".into());
        }
        let mut ids: Vec<LspServerId> = self.clients.keys().copied().collect();
        for (&id, slot) in &self.slots {
            if matches!(slot, ServerSlotStatus::Live(ServerState::Failed(_))) && !ids.contains(&id) {
                ids.push(id);
            }
        }
        if ids.is_empty()
            && let Some(buf) = active_buf
            && let Some(id) = LspServerId::for_language(buf.lang)
        {
            ids.push(id);
        }
        self.stop_all_async();
        if ids.is_empty() {
            return Ok("no active language server to restart".into());
        }
        let mut started = Vec::new();
        let mut errs = Vec::new();
        for id in ids {
            match self.ensure_started(id, true) {
                Ok(client) => {
                    if let Some(buf) = active_buf
                        && LspServerId::for_language(buf.lang) == Some(id)
                    {
                        client.did_open(&buf.path, buf.lang, &buf.text);
                    }
                    started.push(id.name());
                }
                Err(e) => errs.push(e),
            }
        }
        if !errs.is_empty() && started.is_empty() {
            Err(errs.join("; "))
        } else if !errs.is_empty() {
            Ok(format!("restarted {} ({})", started.join(", "), errs.join("; ")))
        } else {
            Ok(format!("restarted {}", started.join(", ")))
        }
    }

    /// Checks (cached) whether a server executable exists on PATH for `id`.
    pub fn is_available(&mut self, id: LspServerId) -> bool {
        if let Some(&cached) = self.availability.get(&id) {
            return cached;
        }
        let avail = is_server_available(id, &self.cfg, &self.root, self.data_dir.as_deref());
        self.availability.insert(id, avail);
        avail
    }

    /// Concise status-bar provenance/LSP badge for the active buffer's language.
    /// Does zero blocking I/O on draw after the first cached availability lookup.
    pub fn status_badge(&self, lang: Option<LanguageId>) -> StatusBadge {
        let Some(lang) = lang else {
            return StatusBadge { text: " Local ".into(), exact: false, busy: false };
        };
        let Some(id) = LspServerId::for_language(lang) else {
            return StatusBadge { text: " Local ".into(), exact: false, busy: false };
        };
        match &self.trust_status {
            TrustStatus::Disabled => StatusBadge { text: " Local ".into(), exact: false, busy: false },
            TrustStatus::Untrusted => {
                if self.availability.get(&id).copied().unwrap_or(false) {
                    StatusBadge { text: format!(" Local (:trust {}) ", id.name()), exact: false, busy: false }
                } else {
                    StatusBadge { text: " Local ".into(), exact: false, busy: false }
                }
            }
            _ => match self.slots.get(&id) {
                Some(ServerSlotStatus::Live(ServerState::Ready)) => {
                    StatusBadge { text: format!(" LSP: {} ", id.name()), exact: true, busy: false }
                }
                Some(ServerSlotStatus::Live(ServerState::Starting)) => {
                    StatusBadge { text: format!(" Local ({} starting…) ", id.name()), exact: false, busy: true }
                }
                Some(ServerSlotStatus::Live(ServerState::Indexing { detail })) => {
                    StatusBadge { text: format!(" Local ({}: {}) ", id.name(), detail), exact: false, busy: true }
                }
                Some(ServerSlotStatus::Live(ServerState::Failed(_))) => {
                    StatusBadge { text: format!(" Local ({} failed) ", id.name()), exact: false, busy: false }
                }
                Some(ServerSlotStatus::NotInstalled(_)) => {
                    StatusBadge { text: format!(" Local ({} not found) ", id.name()), exact: false, busy: false }
                }
                _ => StatusBadge { text: " Local ".into(), exact: false, busy: false },
            },
        }
    }

    /// Pre-warms cached binary availability for `lang` (called on `open_path`, never inside `draw`).
    pub fn probe_availability(&mut self, lang: LanguageId) {
        if !self.is_disabled()
            && let Some(id) = LspServerId::for_language(lang)
        {
            let _ = self.is_available(id);
        }
    }

    /// Multi-line summary for `:lsp` / `:lsp status`.
    pub fn status_lines(&mut self, active_lang: Option<LanguageId>) -> Vec<String> {
        let mut lines =
            vec![format!("Workspace: {}", self.root.display()), format!("Trust:     {}", self.trust_status.label())];
        if let TrustStatus::PrefixTrusted(p) = &self.trust_status {
            lines.push(format!("Prefix:    {}", p.display()));
        }
        lines.push(String::new());
        lines.push("Language servers:".into());
        let active_id = active_lang.and_then(LspServerId::for_language);
        for id in LspServerId::ALL {
            let marker = if Some(id) == active_id { "*" } else { " " };
            let state_text = match self.slots.get(&id) {
                Some(ServerSlotStatus::Live(ServerState::Ready)) => {
                    let docs = self.clients.get(&id).map_or(0, |c| c.open_doc_count());
                    let enc = self.clients.get(&id).map_or("utf-16", |c| c.position_encoding().as_str());
                    format!("ready (encoding={enc}, open_docs={docs})")
                }
                Some(ServerSlotStatus::Live(ServerState::Starting)) => "starting…".into(),
                Some(ServerSlotStatus::Live(ServerState::Indexing { detail })) => format!("indexing ({detail})"),
                Some(ServerSlotStatus::Live(ServerState::Failed(e))) => format!("failed: {e}"),
                Some(ServerSlotStatus::Live(ServerState::Stopped)) => "stopped".into(),
                Some(ServerSlotStatus::Disabled) => "disabled in config.toml".into(),
                Some(ServerSlotStatus::NotInstalled(b)) => format!("not installed ({b})"),
                Some(ServerSlotStatus::InvalidConfig(e)) => format!("invalid config: {e}"),
                None => {
                    if self.is_available(id) {
                        if self.is_trusted() {
                            "installed (idle — starts when a matching file opens)".into()
                        } else {
                            "installed (untrusted — run :trust to enable)".into()
                        }
                    } else {
                        format!("not installed ({})", id.default_binary_hint())
                    }
                }
            };
            lines.push(format!("{marker} {:<14} {state_text}", id.name()));
        }
        lines.push(String::new());
        lines.push("Commands: :trust [server] · :untrust · :lsp start|stop|restart".into());
        lines
    }
}

impl Drop for LspManager {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}

fn shutdown_clients_async(clients: Vec<Arc<LspClient>>) -> Option<std::thread::JoinHandle<()>> {
    if clients.is_empty() {
        return None;
    }
    std::thread::Builder::new()
        .name("srcscope-lsp-stop".into())
        .spawn(move || {
            for c in clients {
                c.shutdown();
            }
        })
        .ok()
}

/// Builds LSP `TextDocumentPositionParams` (and optional `context` for `references`).
pub fn position_params(
    path: &Path,
    line: usize,
    byte_col: usize,
    line_text: &str,
    enc: PositionEncoding,
    include_declaration: Option<bool>,
) -> serde_json::Value {
    let character = byte_col_to_lsp(line_text, byte_col, enc);
    let mut params = json!({
        "textDocument": { "uri": path_to_uri(path) },
        "position": { "line": line, "character": character },
    });
    if let Some(inc) = include_declaration
        && let Some(obj) = params.as_object_mut()
    {
        obj.insert("context".into(), json!({ "includeDeclaration": inc }));
    }
    params
}

/// Converts a batch of LSP locations into [`crate::intel::Candidate`]s with bounded `O(1 file)`
/// peak memory and `O(1)` per-hit line lookup (grouping by file, splitting lines once per file,
/// and checking `cancel`). Run on a worker thread (never the UI thread).
pub fn resolve_locations_to_candidates(
    root: &Path,
    locs: &[LspLocation],
    enc: PositionEncoding,
    name: &str,
    cached_lines: &HashMap<PathBuf, Arc<SourceBuffer>>,
    cancel: &AtomicBool,
) -> Vec<crate::intel::Candidate> {
    use crate::model::SymbolKind;
    use crate::syntax::languages;

    if locs.is_empty() || cancel.load(Ordering::Relaxed) {
        return Vec::new();
    }

    // Group location indices by raw path so each unique file is canonicalized and read at most
    // once into a local buffer dropped immediately after its hits finish (peak RAM <= 2 MiB).
    let mut by_raw: HashMap<&Path, Vec<usize>> = HashMap::new();
    for (idx, loc) in locs.iter().enumerate() {
        by_raw.entry(loc.path.as_path()).or_default().push(idx);
    }

    let mut slots: Vec<Option<crate::intel::Candidate>> = vec![None; locs.len()];
    for (raw_path, idxs) in by_raw {
        if cancel.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let path = raw_path.canonicalize().unwrap_or_else(|_| raw_path.to_path_buf());
        let buf_hint = cached_lines.get(&path);
        let rel: Arc<str> = Arc::from(rel_path(root, &path).as_str());
        let lang = buf_hint.map(|b| b.lang).unwrap_or_else(|| languages::detect(&path, &[]));

        let disk_text: Option<String> = if enc != PositionEncoding::Utf8 && buf_hint.is_none() {
            crate::nav::buffer::read_regular_text(&path, 2 * 1024 * 1024)
                .ok()
                .flatten()
                .map(|(b, _)| String::from_utf8_lossy(&b).into_owned())
        } else {
            None
        };
        let disk_lines: Vec<&str> = disk_text.as_deref().map(|s| s.lines().collect()).unwrap_or_default();

        for idx in idxs {
            let loc = &locs[idx];
            let col = if enc == PositionEncoding::Utf8 {
                loc.lsp_col as usize
            } else if let Some(buf) = buf_hint {
                lsp_col_to_byte(buf.line(loc.line as usize), loc.lsp_col, enc)
            } else {
                disk_lines
                    .get(loc.line as usize)
                    .map(|l| lsp_col_to_byte(l.strip_suffix('\r').unwrap_or(l), loc.lsp_col, enc))
                    .unwrap_or(loc.lsp_col as usize)
            };
            slots[idx] = Some(crate::intel::Candidate {
                path: path.clone(),
                rel_path: rel.clone(),
                line: loc.line as usize,
                col,
                name: name.to_string(),
                owner: None,
                kind: SymbolKind::Function,
                visibility: Visibility::Unknown,
                is_declaration: false,
                lang,
                score: 100,
            });
        }
    }
    slots.into_iter().flatten().collect()
}

/// Resolves 0-based UTF-8 byte columns for a batch of LSP locations grouped by file so each
/// file is read at most once into a temporary local buffer (`O(1 file)` peak RAM, cancellable).
fn resolve_batch_cols(locs: &[&LspLocation], enc: PositionEncoding, cancel: &AtomicBool) -> Vec<usize> {
    if locs.is_empty() {
        return Vec::new();
    }
    if enc == PositionEncoding::Utf8 {
        return locs.iter().map(|l| l.lsp_col as usize).collect();
    }
    let mut by_path: HashMap<&Path, Vec<usize>> = HashMap::new();
    for (i, loc) in locs.iter().enumerate() {
        by_path.entry(loc.path.as_path()).or_default().push(i);
    }
    let mut cols: Vec<usize> = locs.iter().map(|l| l.lsp_col as usize).collect();
    for (path, idxs) in by_path {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let Ok(Some((bytes, _))) = crate::nav::buffer::read_regular_text(path, 2 * 1024 * 1024) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = text.lines().collect();
        for i in idxs {
            let loc = locs[i];
            if let Some(l) = lines.get(loc.line as usize) {
                cols[i] = lsp_col_to_byte(l.strip_suffix('\r').unwrap_or(l), loc.lsp_col, enc);
            }
        }
    }
    cols
}

/// Converts an LSP column on `line` of `path` to a 0-based UTF-8 byte column.
pub fn resolve_location_col(loc: &LspLocation, enc: PositionEncoding, buf_hint: Option<&SourceBuffer>) -> usize {
    if enc == PositionEncoding::Utf8 {
        return loc.lsp_col as usize;
    }
    if let Some(buf) = buf_hint {
        let loc_canon = loc.path.canonicalize().unwrap_or_else(|_| loc.path.clone());
        if buf.path == loc.path || buf.path == loc_canon {
            return lsp_col_to_byte(buf.line(loc.line as usize), loc.lsp_col, enc);
        }
    }
    if let Ok(Some((bytes, _))) = crate::nav::buffer::read_regular_text(&loc.path, 2 * 1024 * 1024) {
        let text = String::from_utf8_lossy(&bytes);
        if let Some(line_str) = text.lines().nth(loc.line as usize) {
            let clean = line_str.strip_suffix('\r').unwrap_or(line_str);
            return lsp_col_to_byte(clean, loc.lsp_col, enc);
        }
    }
    loc.lsp_col as usize
}

/// Checks if a server supports the requested [`NavQueryKind`].
pub fn supports_nav_query(client: &LspClient, kind: NavQueryKind) -> bool {
    let c = client.capabilities();
    match kind {
        NavQueryKind::Definition => c.definition,
        NavQueryKind::Declaration => c.declaration,
        NavQueryKind::TypeDefinition => c.type_definition,
        NavQueryKind::Implementation => c.implementation,
        NavQueryKind::References => c.references,
    }
}

/// Cursor site in a document for LSP position-based queries.
pub struct TextPosition<'a> {
    pub path: &'a Path,
    pub line: usize,
    pub byte_col: usize,
    pub line_text: &'a str,
}

/// Dispatches an async navigation query (`definition`, `declaration`, `typeDefinition`,
/// `implementation`, `references`) and forwards parsed locations via `on_done`.
pub fn query_locations_async(
    client: &LspClient,
    app_req_id: u64,
    kind: NavQueryKind,
    pos: TextPosition<'_>,
    timeout: Duration,
    on_done: impl FnOnce(Result<Vec<LspLocation>, LspError>) + Send + 'static,
) {
    if !supports_nav_query(client, kind) {
        on_done(Err(LspError::Unsupported(kind.label())));
        return;
    }
    let enc = client.position_encoding();
    let inc = (kind == NavQueryKind::References).then_some(true);
    let params = position_params(pos.path, pos.line, pos.byte_col, pos.line_text, enc, inc);
    client.request(
        Some(app_req_id),
        kind.method(),
        params,
        timeout,
        Box::new(move |res| on_done(res.map(|v| parse_locations(&v)))),
    );
}

/// Dispatches an async `textDocument/hover` query.
pub fn query_hover_async(
    client: &LspClient,
    app_req_id: u64,
    pos: TextPosition<'_>,
    timeout: Duration,
    on_done: impl FnOnce(Result<Option<LspHover>, LspError>) + Send + 'static,
) {
    if !client.capabilities().hover {
        on_done(Err(LspError::Unsupported("hover")));
        return;
    }
    let enc = client.position_encoding();
    let params = position_params(pos.path, pos.line, pos.byte_col, pos.line_text, enc, None);
    client.request(
        Some(app_req_id),
        "textDocument/hover",
        params,
        timeout,
        Box::new(move |res| on_done(res.map(|v| parse_hover(&v)))),
    );
}

/// Builds a Call Graph using LSP `callHierarchy` when the server supports it, bounded by a
/// single overall wall-clock deadline (`timeout`) and cooperative cancellation (`cancel`).
/// Returns `Ok(None)` if unsupported or empty so callers fall back seamlessly to SQLite.
#[allow(clippy::too_many_arguments)]
pub fn build_lsp_call_graph(
    client: &LspClient,
    root: &Path,
    path: &Path,
    line: usize,
    byte_col: usize,
    line_text: &str,
    lang: LanguageId,
    dir: CallDir,
    depth: usize,
    expanded: &HashSet<usize>,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<Option<Graph>, String> {
    if !client.capabilities().call_hierarchy || cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }
    let total_deadline = Instant::now() + timeout;
    let remaining = |deadline: Instant| -> Option<Duration> { deadline.checked_duration_since(Instant::now()) };
    let enc = client.position_encoding();
    let params = position_params(path, line, byte_col, line_text, enc, None);
    let Some(rem) = remaining(total_deadline) else { return Ok(None) };
    let Ok(val) = client.request_blocking_cancellable("textDocument/prepareCallHierarchy", params, rem, cancel) else {
        return Ok(None);
    };
    let items = parse_hierarchy_items(&val);
    let Some(root_item) = items.into_iter().next() else {
        return Ok(None);
    };
    let mut nodes: Vec<GraphNode> = Vec::new();
    let mut edges: Vec<GraphEdge> = Vec::new();
    let mut edge_seen: HashSet<(usize, usize, GraphEdgeKind)> = HashSet::new();
    let mut by_key: HashMap<(PathBuf, u32, String), usize> = HashMap::new();
    let mut items_by_id: HashMap<usize, HierarchyItem> = HashMap::new();
    let mut capped: HashMap<usize, usize> = HashMap::new();
    let mut truncated = false;
    let mut timed_out = false;
    let mut transport_failed = false;
    let mut server_failed = false;
    let mut server_aborted = false;

    let make_node = |id: usize, item: &HierarchyItem, col: u32| {
        let rel = rel_path(root, &item.location.path);
        GraphNode {
            id,
            symbol_id: None,
            name: item.name.clone(),
            qualified_name: match &item.detail {
                Some(d) if !d.is_empty() => format!("{d}::{}", item.name),
                _ => item.name.clone(),
            },
            kind: lsp_symbol_kind(item.lsp_kind),
            visibility: Visibility::Unknown,
            lang,
            target: Some(NodeTarget { rel_path: rel, line: item.location.line, col, symbol_id: None }),
            fields: Vec::new(),
            methods: Vec::new(),
            candidates: Vec::new(),
            external: false,
        }
    };

    let root_col = resolve_location_col(&root_item.location, enc, None) as u32;
    let root_key = (root_item.location.path.clone(), root_item.location.line, root_item.name.clone());
    nodes.push(make_node(0, &root_item, root_col));
    by_key.insert(root_key, 0);
    items_by_id.insert(0, root_item);

    // Outgoing (callees) BFS
    if matches!(dir, CallDir::Callees | CallDir::Both) {
        let mut q = VecDeque::from([(0usize, 0usize)]);
        let mut visited: HashSet<usize> = HashSet::from([0]);
        while let Some((nid, d)) = q.pop_front() {
            if cancel.load(Ordering::Relaxed) || d >= depth {
                continue;
            }
            let Some(rem) = remaining(total_deadline) else {
                timed_out = true;
                break;
            };
            let Some(item) = items_by_id.get(&nid).cloned() else { continue };
            let res = match client.request_blocking_cancellable(
                "callHierarchy/outgoingCalls",
                json!({ "item": item.raw }),
                rem,
                cancel,
            ) {
                Ok(v) => v,
                Err(LspError::Timeout) => {
                    timed_out = true;
                    break;
                }
                Err(LspError::Transport(_) | LspError::NotReady) => {
                    transport_failed = true;
                    break;
                }
                Err(LspError::Cancelled) => {
                    if !cancel.load(Ordering::Relaxed) {
                        server_failed = true;
                        server_aborted = true;
                    }
                    break;
                }
                Err(_) => {
                    server_failed = true;
                    if nid == 0 {
                        server_aborted = true;
                        break;
                    }
                    continue;
                }
            };
            let callees = parse_call_hierarchy_neighbors(&res, "to");
            let cap = if expanded.contains(&nid) { MAX_EXPANDED_FANOUT } else { DEFAULT_FANOUT };
            let mut new_nodes: Vec<(usize, HierarchyItem)> = Vec::new();
            let mut shown = 0usize;
            for callee in callees {
                if shown >= cap {
                    *capped.entry(nid).or_insert(0) += 1;
                    continue;
                }
                let key = (callee.location.path.clone(), callee.location.line, callee.name.clone());
                let to_id = if let Some(&existing) = by_key.get(&key) {
                    existing
                } else {
                    if nodes.len() + new_nodes.len() >= MAX_NODES {
                        truncated = true;
                        *capped.entry(nid).or_insert(0) += 1;
                        continue;
                    }
                    let next_id = nodes.len() + new_nodes.len();
                    by_key.insert(key, next_id);
                    new_nodes.push((next_id, callee));
                    next_id
                };
                if edge_seen.insert((nid, to_id, GraphEdgeKind::Calls)) {
                    edges.push(GraphEdge {
                        from: nid,
                        to: to_id,
                        kind: GraphEdgeKind::Calls,
                        label: None,
                        heuristic: false,
                        call_site: None,
                    });
                    shown += 1;
                }
                if visited.insert(to_id) && d + 1 < depth {
                    q.push_back((to_id, d + 1));
                }
            }
            if !new_nodes.is_empty() {
                let loc_refs: Vec<&LspLocation> = new_nodes.iter().map(|(_, it)| &it.location).collect();
                let cols = resolve_batch_cols(&loc_refs, enc, cancel);
                for ((next_id, callee), col) in new_nodes.into_iter().zip(cols) {
                    nodes.push(make_node(next_id, &callee, col as u32));
                    items_by_id.insert(next_id, callee);
                }
            }
        }
    }

    // Incoming (callers) BFS
    if matches!(dir, CallDir::Callers | CallDir::Both)
        && !timed_out
        && !transport_failed
        && !server_aborted
        && !cancel.load(Ordering::Relaxed)
    {
        let mut q = VecDeque::from([(0usize, 0usize)]);
        let mut visited: HashSet<usize> = HashSet::from([0]);
        while let Some((nid, d)) = q.pop_front() {
            if cancel.load(Ordering::Relaxed) || d >= depth {
                continue;
            }
            let Some(rem) = remaining(total_deadline) else {
                timed_out = true;
                break;
            };
            let Some(item) = items_by_id.get(&nid).cloned() else { continue };
            let res = match client.request_blocking_cancellable(
                "callHierarchy/incomingCalls",
                json!({ "item": item.raw }),
                rem,
                cancel,
            ) {
                Ok(v) => v,
                Err(LspError::Timeout) => {
                    timed_out = true;
                    break;
                }
                Err(LspError::Transport(_) | LspError::NotReady) => {
                    transport_failed = true;
                    break;
                }
                Err(LspError::Cancelled) => {
                    if !cancel.load(Ordering::Relaxed) {
                        server_failed = true;
                    }
                    break;
                }
                Err(_) => {
                    server_failed = true;
                    if nid == 0 {
                        break;
                    }
                    continue;
                }
            };
            let callers = parse_call_hierarchy_neighbors(&res, "from");
            let cap = if expanded.contains(&nid) { MAX_EXPANDED_FANOUT } else { DEFAULT_FANOUT };
            let mut new_nodes: Vec<(usize, HierarchyItem)> = Vec::new();
            let mut shown = 0usize;
            for caller in callers {
                if shown >= cap {
                    *capped.entry(nid).or_insert(0) += 1;
                    continue;
                }
                let key = (caller.location.path.clone(), caller.location.line, caller.name.clone());
                let from_id = if let Some(&existing) = by_key.get(&key) {
                    existing
                } else {
                    if nodes.len() + new_nodes.len() >= MAX_NODES {
                        truncated = true;
                        *capped.entry(nid).or_insert(0) += 1;
                        continue;
                    }
                    let next_id = nodes.len() + new_nodes.len();
                    by_key.insert(key, next_id);
                    new_nodes.push((next_id, caller));
                    next_id
                };
                if edge_seen.insert((from_id, nid, GraphEdgeKind::Calls)) {
                    edges.push(GraphEdge {
                        from: from_id,
                        to: nid,
                        kind: GraphEdgeKind::Calls,
                        label: None,
                        heuristic: false,
                        call_site: None,
                    });
                    shown += 1;
                }
                if visited.insert(from_id) && d + 1 < depth {
                    q.push_back((from_id, d + 1));
                }
            }
            if !new_nodes.is_empty() {
                let loc_refs: Vec<&LspLocation> = new_nodes.iter().map(|(_, it)| &it.location).collect();
                let cols = resolve_batch_cols(&loc_refs, enc, cancel);
                for ((next_id, caller), col) in new_nodes.into_iter().zip(cols) {
                    nodes.push(make_node(next_id, &caller, col as u32));
                    items_by_id.insert(next_id, caller);
                }
            }
        }
    }

    if cancel.load(Ordering::Relaxed) {
        return Err("cancelled".into());
    }
    let incomplete = transport_failed || timed_out || server_failed;
    if incomplete && edges.is_empty() {
        return Ok(None);
    }
    let mut notes = if !incomplete {
        vec![format!("Exact (LSP: {})", client.id().name())]
    } else if transport_failed {
        vec![format!("Partial (LSP: {} disconnected)", client.id().name())]
    } else if timed_out {
        vec![format!("Partial (LSP: {} time budget reached)", client.id().name())]
    } else {
        vec![format!("Partial (LSP: {} returned error)", client.id().name())]
    };
    if truncated {
        notes.push(format!("capped at {MAX_NODES} nodes"));
    }
    Ok(Some(Graph {
        kind: GraphKind::CallGraph { dir },
        title: format!("Call Graph: {}", nodes[0].qualified_name),
        roots: vec![0],
        depth,
        nodes,
        edges,
        capped,
        notes,
        exact_server: (!incomplete).then_some(client.id().name()),
        deepened: HashSet::new(),
        collapsed: HashSet::new(),
        entry_paths: None,
    }))
}

/// Queries LSP `textDocument/implementation` (cancellable, capped at `max_results` before any
/// disk I/O) to enrich a UML diagram (for example, Go's structural interface satisfaction via `gopls`).
#[allow(clippy::too_many_arguments)]
pub fn query_lsp_implementations(
    client: &LspClient,
    path: &Path,
    line: usize,
    byte_col: usize,
    line_text: &str,
    max_results: usize,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Vec<(PathBuf, u32, u32)> {
    if !client.capabilities().implementation || max_results == 0 || cancel.load(Ordering::Relaxed) {
        return Vec::new();
    }
    let enc = client.position_encoding();
    let params = position_params(path, line, byte_col, line_text, enc, None);
    let Ok(val) = client.request_blocking_cancellable("textDocument/implementation", params, timeout, cancel) else {
        return Vec::new();
    };
    let locs: Vec<LspLocation> = parse_locations(&val).into_iter().take(max_results).collect();
    if locs.is_empty() || cancel.load(Ordering::Relaxed) {
        return Vec::new();
    }
    let loc_refs: Vec<&LspLocation> = locs.iter().collect();
    let cols = resolve_batch_cols(&loc_refs, enc, cancel);
    if cancel.load(Ordering::Relaxed) {
        return Vec::new();
    }
    locs.into_iter().zip(cols).map(|(loc, col)| (loc.path, loc.line, col as u32)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::LspServerOverride;

    #[test]
    fn failed_server_is_not_respawned_without_force_and_stale_status_events_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        let count_file = dir.path().join("spawns");
        let bin = dir.path().join("crash_lsp.sh");
        std::fs::write(&bin, format!("#!/bin/sh\necho x >> {}\nexit 1\n", count_file.display())).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut cfg = LspConfig::default();
        cfg.servers.insert(
            "clangd".into(),
            LspServerOverride {
                command: Some(bin.display().to_string()),
                disabled: false,
                initialization_options: None,
            },
        );
        let mut mgr =
            LspManager::new(root, cfg, Some(dir.path().to_path_buf()), false, true, Arc::new(|_, _, _, _| {}));
        let c1 = mgr.ensure_started(LspServerId::Clangd, false).unwrap();
        let g1 = c1.generation();
        let st = c1.wait_until_ready(Duration::from_secs(2));
        assert!(matches!(st, ServerState::Failed(_)), "{st:?}");

        // Out-of-order non-terminal status event for an already-failed server must be ignored.
        assert!(!mgr.on_server_state(LspServerId::Clangd, g1, 1, ServerState::Ready));
        assert!(mgr.on_server_state(LspServerId::Clangd, g1, 2, ServerState::Failed("exited".into())));
        // Failed client is retired & reaped off-thread while Failed status remains cached in slots.
        assert!(mgr.running_client(LspServerId::Clangd).is_none());
        // Older or later events for the retired generation must also be rejected.
        assert!(!mgr.on_server_state(LspServerId::Clangd, g1, 1, ServerState::Failed("stale".into())));
        assert!(!mgr.on_server_state(LspServerId::Clangd, g1, 3, ServerState::Ready));

        // Subsequent non-forced `ensure_started` must fail immediately without respawning!
        let t0 = Instant::now();
        assert!(mgr.ensure_started(LspServerId::Clangd, false).is_err());
        assert!(mgr.ensure_started(LspServerId::Clangd, false).is_err());
        assert!(t0.elapsed() < Duration::from_millis(200));
        let spawns = std::fs::read_to_string(&count_file).unwrap().lines().count();
        assert_eq!(spawns, 1, "broken server must not respawn on non-forced ensure_started");

        // Forced retry starts generation 2; stale gen-1 status events must be ignored.
        let c2 = mgr.ensure_started(LspServerId::Clangd, true).unwrap();
        assert!(c2.generation() > g1);
        assert!(!mgr.on_server_state(LspServerId::Clangd, g1, 99, ServerState::Ready));
        mgr.shutdown_all();
    }

    #[test]
    fn resolve_locations_to_candidates_groups_by_file_preserves_order_and_respects_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let f1 = root.join("u.rs");
        // Line 0 has a 4-byte emoji (2 UTF-16 code units) before `foo`, line 1 has `bar` at col 4.
        std::fs::write(&f1, "let \u{1F600}foo = 1;\n    bar();\n").unwrap();
        let locs = vec![
            LspLocation { path: f1.clone(), line: 1, lsp_col: 4, end_line: 1, end_lsp_col: 7 },
            LspLocation { path: f1.clone(), line: 0, lsp_col: 6, end_line: 0, end_lsp_col: 9 },
        ];
        let never = AtomicBool::new(false);
        let cands =
            resolve_locations_to_candidates(&root, &locs, PositionEncoding::Utf16, "sym", &HashMap::new(), &never);
        assert_eq!(cands.len(), 2);
        assert_eq!((cands[0].line, cands[0].col), (1, 4));
        assert_eq!((cands[1].line, cands[1].col), (0, 8));

        let cancelled = AtomicBool::new(true);
        let empty =
            resolve_locations_to_candidates(&root, &locs, PositionEncoding::Utf16, "sym", &HashMap::new(), &cancelled);
        assert!(empty.is_empty());
    }

    #[test]
    fn manager_set_enabled_retire_restart_reopen_and_status_lines() {
        let dir = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        let bin = dir.path().join("hold_lsp.sh");
        std::fs::write(&bin, "#!/bin/sh\nexec sleep 30\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut cfg = LspConfig::default();
        cfg.servers.insert(
            "clangd".into(),
            LspServerOverride {
                command: Some(bin.display().to_string()),
                disabled: false,
                initialization_options: None,
            },
        );
        let mut mgr =
            LspManager::new(root.clone(), cfg, Some(dir.path().to_path_buf()), false, true, Arc::new(|_, _, _, _| {}));
        assert!(mgr.is_trusted());
        let c1 = mgr.ensure_started(LspServerId::Clangd, false).unwrap();
        assert!(mgr.any_starting_or_indexing());
        assert!(!mgr.status_badge(Some(LanguageId::C)).text.is_empty());
        assert!(!mgr.status_lines(Some(LanguageId::C)).is_empty());

        // `reopen` with a binary buffer calls `did_close` without panicking.
        let bin_buf = SourceBuffer::from_bytes(
            &root.join("a.c"),
            LanguageId::C,
            b"abc\0def",
            crate::nav::buffer::DiskStamp { mtime_ns: 1, size: 7 },
        );
        mgr.reopen(&bin_buf);

        // `restart` replaces running server with a new generation.
        let c_buf = SourceBuffer::from_bytes(
            &root.join("a.c"),
            LanguageId::C,
            b"int main(void) { return 0; }\n",
            crate::nav::buffer::DiskStamp { mtime_ns: 2, size: 29 },
        );
        let _ = mgr.restart(Some(&c_buf));
        let c2 = mgr.running_client(LspServerId::Clangd).unwrap();
        assert!(c2.generation() > c1.generation());

        // `retire_failed_sync` stops synchronously and caches Failed slot.
        mgr.retire_failed_sync(LspServerId::Clangd, "timed out".into());
        assert!(mgr.running_client(LspServerId::Clangd).is_none());
        assert!(mgr.ensure_started(LspServerId::Clangd, false).is_err());

        // `set_enabled(false)` disables LSP and tears down active servers; `set_enabled(true)` restores trust.
        let _ = mgr.ensure_started(LspServerId::Clangd, true).unwrap();
        mgr.set_enabled(false);
        assert!(mgr.is_disabled());
        assert!(mgr.running_client(LspServerId::Clangd).is_none());
        mgr.set_enabled(true);
        assert!(mgr.is_trusted());
        mgr.shutdown_all();
    }

    #[test]
    fn build_lsp_call_graph_handles_outgoing_incoming_cycles_caps_and_partial_errors() {
        use serde_json::Value;
        use std::io::BufReader;
        use std::net::{TcpListener, TcpStream};

        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        let f_a = root.join("a.rs");
        std::fs::write(&f_a, "fn root_fn() { child_fn(); }\nfn child_fn() { root_fn(); }\n").unwrap();
        let uri_a = path_to_uri(&f_a);

        let mk_item = |name: &str, line: u32| {
            json!({
                "name": name,
                "kind": 12,
                "uri": uri_a,
                "range": {"start": {"line": line, "character": 0}, "end": {"line": line, "character": 5}},
                "selectionRange": {"start": {"line": line, "character": 0}, "end": {"line": line, "character": 5}}
            })
        };
        let root_item = mk_item("root_fn", 0);
        let child_item = mk_item("child_fn", 1);
        let fanout_items: Vec<Value> = (0..20).map(|i| json!({"to": mk_item(&format!("leaf_{i}"), i + 2)})).collect();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut r = BufReader::new(stream.try_clone().unwrap());
            let mut w = stream;
            while let Ok(Some(msg)) = crate::lsp::proto::read_message(&mut r) {
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => {
                        crate::lsp::proto::write_message(
                            &mut w,
                            &json!({"jsonrpc": "2.0", "id": id, "result": {"capabilities": {"callHierarchyProvider": true}}}),
                        )
                        .unwrap();
                    }
                    "textDocument/prepareCallHierarchy" => {
                        crate::lsp::proto::write_message(
                            &mut w,
                            &json!({"jsonrpc": "2.0", "id": id, "result": [root_item]}),
                        )
                        .unwrap();
                    }
                    "callHierarchy/outgoingCalls" => {
                        let name = msg["params"]["item"]["name"].as_str().unwrap_or("");
                        let res = if name == "root_fn" {
                            let mut all = vec![json!({"to": child_item})];
                            all.extend(fanout_items.iter().cloned());
                            json!(all)
                        } else if name == "child_fn" {
                            // Cycle back to root_fn.
                            json!([{"to": root_item}])
                        } else {
                            // Server error on deep leaf -> produces partial graph note without failing whole graph.
                            crate::lsp::proto::write_message(
                                &mut w,
                                &json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32603, "message": "boom"}}),
                            )
                            .unwrap();
                            continue;
                        };
                        crate::lsp::proto::write_message(&mut w, &json!({"jsonrpc": "2.0", "id": id, "result": res}))
                            .unwrap();
                    }
                    "callHierarchy/incomingCalls" => {
                        crate::lsp::proto::write_message(
                            &mut w,
                            &json!({"jsonrpc": "2.0", "id": id, "result": [{"from": child_item}]}),
                        )
                        .unwrap();
                    }
                    "shutdown" => {
                        crate::lsp::proto::write_message(&mut w, &json!({"jsonrpc": "2.0", "id": id, "result": null}))
                            .unwrap();
                    }
                    "exit" => break,
                    _ => {}
                }
            }
        });

        let stream = TcpStream::connect(addr).unwrap();
        let client = LspClient::start_with_io(
            LspServerId::RustAnalyzer,
            1,
            Box::new(stream.try_clone().unwrap()),
            Box::new(stream),
            None,
            None,
            &root,
            None,
            Arc::new(|_, _, _, _| {}),
        );
        assert_eq!(client.wait_until_ready(Duration::from_secs(3)), ServerState::Ready);

        let never = AtomicBool::new(false);
        // Depth 1: clean exact graph (leaves at depth 2 are not queried, so no server error).
        let g1 = build_lsp_call_graph(
            &client,
            &root,
            &f_a,
            0,
            3,
            "fn root_fn() { child_fn(); }",
            LanguageId::Rust,
            CallDir::Both,
            1,
            &HashSet::new(),
            Duration::from_secs(3),
            &never,
        )
        .unwrap()
        .expect("depth-1 call graph built");
        assert_eq!(g1.exact_server, Some("rust-analyzer"));
        assert!(g1.notes.iter().any(|n| n.contains("Exact (LSP: rust-analyzer)")), "{:?}", g1.notes);
        assert!(g1.nodes.iter().any(|n| n.name == "root_fn"));
        assert!(g1.nodes.iter().any(|n| n.name == "child_fn"));
        assert!(g1.capped.get(&0).copied().unwrap_or(0) > 0, "default fanout cap should record capped callees");

        // Depth 2: traverses child_fn cycle back to root_fn AND hits leaf -32603 error -> Partial graph.
        let g2 = build_lsp_call_graph(
            &client,
            &root,
            &f_a,
            0,
            3,
            "fn root_fn() { child_fn(); }",
            LanguageId::Rust,
            CallDir::Both,
            2,
            &HashSet::new(),
            Duration::from_secs(3),
            &never,
        )
        .unwrap()
        .expect("depth-2 partial call graph built");
        assert_eq!(g2.exact_server, None, "partial graph with leaf server error must not claim exact_server");
        assert!(g2.notes.iter().any(|n| n.contains("Partial (LSP: rust-analyzer returned error)")), "{:?}", g2.notes);
        assert!(g2.edges.iter().any(|e| e.from == 1 && e.to == 0), "cycle edge child_fn -> root_fn expected");

        // Pre-cancelled returns Ok(None).
        let cancelled = AtomicBool::new(true);
        assert!(
            build_lsp_call_graph(
                &client,
                &root,
                &f_a,
                0,
                3,
                "fn root_fn()",
                LanguageId::Rust,
                CallDir::Callees,
                2,
                &HashSet::new(),
                Duration::from_secs(3),
                &cancelled,
            )
            .unwrap()
            .is_none()
        );

        client.shutdown();
        server.join().unwrap();
    }
}
