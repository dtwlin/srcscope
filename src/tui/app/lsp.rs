//! Hybrid LSP orchestration in `App`: trust commands, async definition/declaration/type
//! definition/implementation/reference/hover/preview queries, exact cancellation, off-UI
//! candidate/SQLite resolution, staleness guards, and seamless 0ms local fallback.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::{
    Alternates, App, AppEvent, Focus, Hover, Level, Overlay, PickItem, Picker, PickerKind, PreviewTarget, ResultList,
    Tab,
};
use crate::index::search::{self, SearchKind};
use crate::intel::{self, Candidate, Provenance};
use crate::lsp::client::{LspError, ServerState};
use crate::lsp::proto::{LspHover, LspLocation, PositionEncoding};
use crate::lsp::registry::LspServerId;
use crate::lsp::{self, NavQueryKind, ServerSlotStatus, TextPosition};
use crate::model::{LanguageId, RelationKind, SymbolKind, Visibility};
use crate::nav::buffer::SourceBuffer;

pub(super) struct PendingLspNav {
    pub req: u64,
    pub name: String,
    pub path: PathBuf,
    pub rev: u64,
    pub line: usize,
    pub byte_col: usize,
    pub ident_start: usize,
    pub cancel: Arc<AtomicBool>,
}

pub(super) struct PendingLspHover {
    pub req: u64,
    pub name: String,
    pub path: PathBuf,
    pub rev: u64,
    pub line: usize,
    pub byte_col: usize,
    pub lang: LanguageId,
}

pub(super) struct PendingLspPreview {
    pub req: u64,
    pub name: String,
    pub key: (PathBuf, u64, usize, usize),
    pub cancel: Arc<AtomicBool>,
}

pub(super) struct PendingLocalImpl {
    pub req: u64,
    pub path: PathBuf,
    pub rev: u64,
    pub line: usize,
    pub byte_col: usize,
}

impl App {
    // ----- status and commands (:trust, :untrust, :lsp) --------------------------------

    pub(super) fn handle_lsp_status(&mut self, id: LspServerId, generation: u64, seq: u64, state: ServerState) {
        if !self.lsp.on_server_state(id, generation, seq, state.clone()) {
            return;
        }
        match state {
            ServerState::Ready => {
                self.toast(Level::Info, format!("LSP ready: {}", id.name()));
            }
            ServerState::Failed(msg) => {
                self.toast(Level::Warn, format!("LSP {} failed: {msg} (using local index)", id.name()));
            }
            _ => {}
        }
        self.dirty = true;
    }

    pub(super) fn cmd_trust(&mut self, arg: &str) {
        let arg = arg.trim();
        if arg.eq_ignore_ascii_case("off") || arg.eq_ignore_ascii_case("revoke") {
            return self.cmd_untrust();
        }
        if let Err(e) = self.lsp.trust_workspace() {
            return self.toast(Level::Warn, e);
        }
        let target_server = if !arg.is_empty() {
            match LspServerId::from_name(arg) {
                Some(id) => Some(id),
                None => {
                    return self.toast(
                        Level::Warn,
                        format!(
                            "trusted workspace, but unknown server '{arg}' (try clangd, rust-analyzer, gopls, jdtls, pyright, typescript, bash)"
                        ),
                    );
                }
            }
        } else {
            self.code.buf.as_ref().and_then(|b| LspServerId::for_language(b.lang))
        };

        let Some(id) = target_server else {
            return self.toast(Level::Info, "workspace trusted for language servers".into());
        };
        match self.lsp.ensure_started(id, true) {
            Ok(client) => {
                if let Some(buf) = self.code.buf.clone()
                    && LspServerId::for_language(buf.lang) == Some(id)
                {
                    client.did_open(&buf.path, buf.lang, &buf.text);
                }
                self.toast(Level::Info, format!("workspace trusted · starting {}", id.name()));
            }
            Err(e) => {
                self.toast(Level::Warn, format!("workspace trusted ({e}; staying on Local)"));
            }
        }
    }

    pub(super) fn cmd_untrust(&mut self) {
        self.cancel_lsp_requests();
        match self.lsp.untrust_workspace() {
            Ok(msg) => self.toast(Level::Info, msg),
            Err(e) => self.toast(Level::Error, e),
        }
    }

    pub(super) fn cmd_lsp(&mut self, arg: &str) {
        let mut parts = arg.split_whitespace();
        let sub = parts.next().unwrap_or("status");
        let rest = parts.next();
        match sub.to_ascii_lowercase().as_str() {
            "" | "status" => self.open_lsp_status(),
            "stop" => {
                self.cancel_lsp_requests();
                self.lsp.stop_all_async();
                self.toast(Level::Info, "stopped language servers".into());
            }
            "restart" => {
                self.cancel_lsp_requests();
                let active = self.code.buf.clone();
                match self.lsp.restart(active.as_deref()) {
                    Ok(msg) => self.toast(Level::Info, msg),
                    Err(e) => self.toast(Level::Warn, e),
                }
            }
            "start" => {
                let id = match rest {
                    Some(name) => match LspServerId::from_name(name) {
                        Some(id) => Some(id),
                        None => return self.toast(Level::Warn, format!("unknown server '{name}'")),
                    },
                    None => self.code.buf.as_ref().and_then(|b| LspServerId::for_language(b.lang)),
                };
                let Some(id) = id else {
                    return self.toast(Level::Info, "no language server for this file".into());
                };
                match self.lsp.ensure_started(id, true) {
                    Ok(client) => {
                        if let Some(buf) = self.code.buf.clone()
                            && LspServerId::for_language(buf.lang) == Some(id)
                        {
                            client.did_open(&buf.path, buf.lang, &buf.text);
                        }
                        self.toast(Level::Info, format!("starting {}", id.name()));
                    }
                    Err(e) => self.toast(Level::Warn, e),
                }
            }
            other => {
                self.toast(Level::Warn, format!("usage: :lsp [status|start [server]|stop|restart] (got '{other}')"))
            }
        }
    }

    pub(super) fn open_lsp_status(&mut self) {
        self.cancel_cursor_lsp_requests();
        let lang = self.code.buf.as_ref().map(|b| b.lang);
        let lines = self.lsp.status_lines(lang);
        self.overlay = Some(Overlay::LspStatus { lines, scroll: 0 });
        self.dirty = true;
    }

    pub(super) fn lsp_status_key(&mut self, key: KeyEvent) {
        let Some(Overlay::LspStatus { lines, scroll }) = &mut self.overlay else { return };
        let max_scroll = lines.len().saturating_sub(1);
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match (key.code, ctrl) {
            (KeyCode::Esc | KeyCode::Char('q'), false) => self.overlay = None,
            (KeyCode::Char('j') | KeyCode::Down, false) => *scroll = (*scroll + 1).min(max_scroll),
            (KeyCode::Char('k') | KeyCode::Up, false) => *scroll = scroll.saturating_sub(1),
            (KeyCode::Char('d'), true) => *scroll = (*scroll + 8).min(max_scroll),
            (KeyCode::Char('u'), true) => *scroll = scroll.saturating_sub(8),
            (KeyCode::Char('g'), false) => *scroll = 0,
            (KeyCode::Char('G'), false) => *scroll = max_scroll,
            _ => {}
        }
    }

    /// Cancels cursor-bound navigation/hover requests (e.g. when the user moves the cursor,
    /// switches buffers, zooms, or opens an overlay) without touching a running `gr` search.
    pub(super) fn cancel_cursor_lsp_requests(&mut self) {
        if let Some(p) = self.lsp_nav.take() {
            p.cancel.store(true, Ordering::Relaxed);
            self.lsp.cancel(p.req);
        }
        if let Some(p) = self.lsp_hover.take() {
            self.lsp.cancel(p.req);
        }
        self.local_impl_req = None;
    }

    pub(super) fn cancel_lsp_requests(&mut self) {
        self.cancel_cursor_lsp_requests();
        self.cancel_lsp_refs();
        self.cancel_lsp_preview();
    }

    pub(super) fn cancel_lsp_preview(&mut self) {
        if let Some(p) = self.lsp_preview.take() {
            p.cancel.store(true, Ordering::Relaxed);
            self.lsp.cancel(p.req);
        }
    }

    pub(super) fn cancel_lsp_refs(&mut self) {
        if let Some(req) = self.lsp_refs_req.take() {
            self.lsp.cancel(req);
            if self.drawer.refs.req == req {
                self.drawer.refs.busy = false;
            }
        }
    }

    fn cursor_still_matches(&self, path: &PathBuf, rev: u64, line: usize, byte_col: usize) -> bool {
        self.overlay.is_none()
            && self.prompt.is_none()
            && self.focus == Focus::Code
            && self.code.buf.as_ref().is_some_and(|b| &b.path == path && b.rev == rev)
            && self.code.cur.line == line
            && self.code.cur.col == byte_col
    }

    // ----- hybrid navigation queries (gd, gD, gt, gI, gr, K, Space p) ------------------

    /// Dispatches `gd`/`gD`/`gt`/`gI` via a ready trusted LSP server. Returns `true` if
    /// dispatched asynchronously, or `false` when callers should serve local results at 0ms.
    pub(super) fn dispatch_lsp_nav(&mut self, kind: NavQueryKind) -> bool {
        let Some((buf, s, e)) = self.ident_under_cursor() else {
            return false;
        };
        let Some(client) = self.lsp.ready_client(buf.lang) else {
            return false;
        };
        if !lsp::supports_nav_query(&client, kind) {
            return false;
        }
        self.cancel_cursor_lsp_requests();
        let req = self.next_req();
        let line = self.code.cur.line;
        let line_text = buf.line(line).to_string();
        let name = line_text[s..e].to_string();
        let byte_col = self.code.cur.col;
        let query_col = if byte_col >= s && byte_col < e { byte_col } else { s };
        client.did_open(&buf.path, buf.lang, &buf.text);
        self.lsp_nav = Some(PendingLspNav {
            req,
            name,
            path: buf.path.clone(),
            rev: buf.rev,
            line,
            byte_col,
            ident_start: s,
            cancel: Arc::new(AtomicBool::new(false)),
        });
        let tx = self.tx.clone();
        let server = client.id();
        let enc = client.position_encoding();
        let timeout = self.lsp.request_timeout();
        lsp::query_locations_async(
            &client,
            req,
            kind,
            TextPosition { path: &buf.path, line, byte_col: query_col, line_text: &line_text },
            timeout,
            move |result| {
                let _ = tx.send(AppEvent::LspLocations { req, kind, server, enc, result });
            },
        );
        self.dirty = true;
        true
    }

    pub(super) fn goto_type_definition(&mut self) {
        let Some((buf, _, _)) = self.ident_under_cursor() else {
            return self.toast(Level::Info, "no identifier under the cursor".into());
        };
        if self.dispatch_lsp_nav(NavQueryKind::TypeDefinition) {
            return;
        }
        let msg = self.explain_lsp_unavailable(buf.lang, "type definition");
        self.toast(Level::Info, msg);
    }

    pub(super) fn goto_implementations(&mut self) {
        let Some((buf, s, e)) = self.ident_under_cursor() else {
            return self.toast(Level::Info, "no identifier under the cursor".into());
        };
        if self.dispatch_lsp_nav(NavQueryKind::Implementation) {
            return;
        }
        let name = buf.line(self.code.cur.line)[s..e].to_string();
        let fallback_msg = self.explain_lsp_unavailable(buf.lang, "implementations");
        self.dispatch_local_implementations(name, buf.lang, fallback_msg);
    }

    /// Best-effort local heuristic lookup for `gI` using SQLite `type_relations`, dispatched
    /// off the UI thread on `self.pool` so `ReaderPool::get` never blocks rendering.
    fn dispatch_local_implementations(&mut self, name: String, lang: LanguageId, fallback_msg: String) {
        let Some(buf) = self.code.buf.clone() else { return };
        let Some(reader) = self.index.as_ref().map(|svc| svc.reader()) else {
            return self.toast(Level::Info, fallback_msg);
        };
        let req = self.next_req();
        self.local_impl_req = Some(PendingLocalImpl {
            req,
            path: buf.path.clone(),
            rev: buf.rev,
            line: self.code.cur.line,
            byte_col: self.code.cur.col,
        });
        let root = self.root.clone();
        let tx = self.tx.clone();
        self.pool.spawn(move || {
            let mut cands = Vec::new();
            if let Ok(rels) = reader.type_relations_to(&name, lang, 64) {
                for r in rels {
                    if !matches!(r.kind, RelationKind::Implements | RelationKind::Extends) {
                        continue;
                    }
                    let path = root.join(&r.rel_path);
                    cands.push(Candidate {
                        path,
                        rel_path: Arc::from(r.rel_path.as_str()),
                        line: r.line as usize,
                        col: 0,
                        name: r.source_type,
                        owner: r.source_qualifier,
                        kind: SymbolKind::Struct,
                        visibility: Visibility::Unknown,
                        is_declaration: false,
                        lang: r.lang,
                        score: 100,
                    });
                }
            }
            let _ = tx.send(AppEvent::LocalImplsLoaded { req, name, cands, fallback_msg });
        });
    }

    pub(super) fn handle_local_impls_loaded(
        &mut self,
        req: u64,
        name: String,
        cands: Vec<Candidate>,
        fallback_msg: String,
    ) {
        if self.local_impl_req.as_ref().is_none_or(|p| p.req != req) {
            return;
        }
        let Some(pending) = self.local_impl_req.take() else { return };
        if !self.cursor_still_matches(&pending.path, pending.rev, pending.line, pending.byte_col) {
            return;
        }
        if cands.is_empty() {
            self.toast(Level::Info, fallback_msg);
            return;
        }
        if cands.len() == 1 {
            let c = cands[0].clone();
            self.alternates = Some(Alternates { name, cands, idx: 0 });
            self.jump_to(&c.path, c.line, c.col);
            self.toast(
                Level::Info,
                format!("{} — :trust for exact LSP implementations", Provenance::Heuristic.label()),
            );
        } else {
            self.alternates = Some(Alternates { name: name.clone(), cands: cands.clone(), idx: 0 });
            self.open_candidates_picker(
                format!("{} implementations of '{name}' — {}", cands.len(), Provenance::Heuristic.label()),
                cands,
            );
        }
        self.dirty = true;
    }

    fn explain_lsp_unavailable(&mut self, lang: LanguageId, feature: &str) -> String {
        let Some(id) = LspServerId::for_language(lang) else {
            return format!("{feature} has no language server for {}", lang.name());
        };
        if self.lsp.is_disabled() {
            return format!("{feature} requires LSP (currently disabled by --no-lsp / config)");
        }
        if !self.lsp.is_trusted() {
            return format!("{feature} requires a trusted language server — run :trust ({})", id.name());
        }
        match self.lsp.slot_for_language(lang).map(|(_, s)| s.clone()) {
            Some(ServerSlotStatus::Live(ServerState::Ready)) => {
                format!("{} does not advertise {feature} support", id.name())
            }
            Some(ServerSlotStatus::Live(ServerState::Starting | ServerState::Indexing { .. })) => {
                format!("{} is still starting/indexing; try again shortly", id.name())
            }
            Some(ServerSlotStatus::NotInstalled(bin)) => {
                format!("{feature} requires {} (not found on PATH: {bin})", id.name())
            }
            Some(ServerSlotStatus::Live(ServerState::Failed(e))) => {
                format!("{} failed ({e}) — :lsp restart to retry", id.name())
            }
            _ => format!("{feature} requires {} — run :lsp start", id.name()),
        }
    }

    /// Dispatches `gr` via a ready trusted LSP server; returns `true` when dispatched.
    pub(super) fn dispatch_lsp_references(&mut self) -> bool {
        let Some((buf, s, e)) = self.ident_under_cursor() else {
            return false;
        };
        let Some(client) = self.lsp.ready_client(buf.lang) else {
            return false;
        };
        if !lsp::supports_nav_query(&client, NavQueryKind::References) {
            return false;
        }
        if let Some(c) = self.search_cancel.take() {
            c.store(true, Ordering::Relaxed);
        }
        if let Some(old_req) = self.lsp_refs_req.take() {
            self.lsp.cancel(old_req);
        }
        self.drawer.grep.busy = false;
        let req = self.next_req();
        let line = self.code.cur.line;
        let line_text = buf.line(line).to_string();
        let query = line_text[s..e].to_string();
        let highlight = regex::RegexBuilder::new(&format!(r"\b{}\b", regex::escape(&query)))
            .size_limit(4 << 20)
            .dfa_size_limit(4 << 20)
            .build()
            .ok();
        let server = client.id();
        self.drawer.refs =
            ResultList { query, highlight, busy: true, req, exact_server: Some(server.name()), ..Default::default() };
        self.drawer.tab = Some(Tab::References);
        self.layout.drawer = true;
        self.focus = Focus::Drawer;
        self.lsp_refs_req = Some(req);
        client.did_open(&buf.path, buf.lang, &buf.text);
        let tx = self.tx.clone();
        let enc = client.position_encoding();
        let timeout = self.lsp.request_timeout();
        let cur_col = self.code.cur.col;
        let query_col = if cur_col >= s && cur_col < e { cur_col } else { s };
        lsp::query_locations_async(
            &client,
            req,
            NavQueryKind::References,
            TextPosition { path: &buf.path, line, byte_col: query_col, line_text: &line_text },
            timeout,
            move |result| {
                let _ = tx.send(AppEvent::LspLocations { req, kind: NavQueryKind::References, server, enc, result });
            },
        );
        self.dirty = true;
        true
    }

    pub(super) fn handle_lsp_locations(
        &mut self,
        req: u64,
        kind: NavQueryKind,
        server: LspServerId,
        enc: PositionEncoding,
        result: Result<Vec<LspLocation>, LspError>,
    ) {
        if kind == NavQueryKind::References {
            if self.lsp_refs_req != Some(req) || self.drawer.refs.req != req {
                return;
            }
            self.lsp_refs_req = None;
            match result {
                Ok(locs) => {
                    let cancel = Arc::new(AtomicBool::new(false));
                    if let Some(old) = self.search_cancel.replace(cancel.clone()) {
                        old.store(true, Ordering::Relaxed);
                    }
                    let root = self.root.clone();
                    let max_bytes = self.cfg.index.max_file_size_bytes;
                    let tx = self.tx.clone();
                    let srv_name = server.name();
                    self.pool.spawn(move || {
                        let res = search::hits_from_lsp_locations(&root, &locs, enc, srv_name, max_bytes, &cancel);
                        if !cancel.load(Ordering::Relaxed) {
                            let _ = tx.send(AppEvent::Searched { req, tab: Tab::References, result: Ok(res) });
                        }
                    });
                }
                Err(LspError::Cancelled) => {
                    // Server-initiated `-32800` cancel (client cancels already cleared `lsp_refs_req`):
                    // fall back cleanly to local search only if the References drawer is still open.
                    if self.layout.drawer
                        && self.drawer.active() == Tab::References
                        && !self.drawer.refs.query.is_empty()
                    {
                        let query = self.drawer.refs.query.clone();
                        self.start_search(Tab::References, SearchKind::Word(query));
                    } else {
                        self.drawer.refs.busy = false;
                    }
                }
                Err(e) => {
                    log::debug!("LSP references fell back to local search: {e}");
                    if self.layout.drawer
                        && self.drawer.active() == Tab::References
                        && !self.drawer.refs.query.is_empty()
                    {
                        let query = self.drawer.refs.query.clone();
                        self.start_search(Tab::References, SearchKind::Word(query));
                    } else {
                        self.drawer.refs.busy = false;
                    }
                }
            }
            self.dirty = true;
            return;
        }

        if self.lsp_nav.as_ref().is_none_or(|p| p.req != req) {
            return;
        }
        let still_at_cursor =
            self.lsp_nav.as_ref().is_some_and(|p| self.cursor_still_matches(&p.path, p.rev, p.line, p.byte_col));
        if !still_at_cursor {
            self.lsp_nav = None;
            return;
        }
        match result {
            Err(LspError::Cancelled) => {
                self.lsp_nav = None;
            }
            Err(e) => {
                let Some(pending) = self.lsp_nav.take() else { return };
                log::debug!("LSP {} failed ({e}); falling back", kind.label());
                match kind {
                    NavQueryKind::Definition => self.goto_definition_local(false),
                    NavQueryKind::Declaration => self.goto_definition_local(true),
                    NavQueryKind::Implementation => {
                        let lang = self.code.buf.as_ref().map_or(LanguageId::PlainText, |b| b.lang);
                        self.dispatch_local_implementations(
                            pending.name,
                            lang,
                            format!("{} failed: {e}", kind.label()),
                        );
                    }
                    NavQueryKind::TypeDefinition => {
                        self.toast(Level::Warn, format!("type definition failed: {e}"));
                    }
                    NavQueryKind::References => {}
                }
            }
            Ok(locs) => {
                // Convert LSP locations -> Candidates off the UI thread (UTF-16 column conversion
                // and `canonicalize()` may touch the filesystem for uncached files).
                let (name, cancel) = match &self.lsp_nav {
                    Some(p) => (p.name.clone(), p.cancel.clone()),
                    None => return,
                };
                let root = self.root.clone();
                let mut cached_lines: HashMap<PathBuf, Arc<SourceBuffer>> = HashMap::new();
                if let Some(buf) = self.code.buf.clone() {
                    cached_lines.insert(buf.path.clone(), buf);
                }
                for loc in &locs {
                    if let Some(b) = self.buffers.peek(&loc.path) {
                        cached_lines.insert(b.path.clone(), b);
                    }
                }
                let tx = self.tx.clone();
                self.pool.spawn(move || {
                    let cands = lsp::resolve_locations_to_candidates(&root, &locs, enc, &name, &cached_lines, &cancel);
                    if !cancel.load(Ordering::Relaxed) {
                        let _ = tx.send(AppEvent::LspNavResolved { req, kind, server, cands });
                    }
                });
            }
        }
        self.dirty = true;
    }

    pub(super) fn handle_lsp_nav_resolved(
        &mut self,
        req: u64,
        kind: NavQueryKind,
        server: LspServerId,
        mut cands: Vec<Candidate>,
    ) {
        if self.lsp_nav.as_ref().is_none_or(|p| p.req != req) {
            return;
        }
        let Some(pending) = self.lsp_nav.take() else { return };
        if !self.cursor_still_matches(&pending.path, pending.rev, pending.line, pending.byte_col) {
            return;
        }
        // Drop the exact cursor/identifier location if other targets exist.
        if cands.len() > 1 {
            let filtered: Vec<Candidate> = cands
                .iter()
                .filter(|c| {
                    !(c.path == pending.path
                        && c.line == pending.line
                        && (c.col == pending.byte_col || c.col == pending.ident_start))
                })
                .cloned()
                .collect();
            if !filtered.is_empty() {
                cands = filtered;
            }
        }
        let mut merged_asm = false;
        if kind == NavQueryKind::Definition && server == LspServerId::Clangd {
            let (merged, did_merge) =
                intel::merge_clangd_header_with_asm(&self.arena, &self.root, &pending.name, cands);
            cands = merged;
            merged_asm = did_merge;
        }
        if cands.is_empty() {
            match kind {
                NavQueryKind::Definition => self.goto_definition_local(false),
                NavQueryKind::Declaration => self.goto_definition_local(true),
                NavQueryKind::Implementation => {
                    let lang = self.code.buf.as_ref().map_or(LanguageId::PlainText, |b| b.lang);
                    let fallback = format!(
                        "no implementations found for '{}' ({})",
                        pending.name,
                        Provenance::Exact(server.name()).label()
                    );
                    self.dispatch_local_implementations(pending.name, lang, fallback);
                }
                NavQueryKind::TypeDefinition => {
                    self.toast(
                        Level::Info,
                        format!(
                            "no type definition found for '{}' ({})",
                            pending.name,
                            Provenance::Exact(server.name()).label()
                        ),
                    );
                }
                NavQueryKind::References => {}
            }
            return;
        }

        let prov_label = if merged_asm {
            format!("Exact (LSP: {}) + Assembly", server.name())
        } else {
            Provenance::Exact(server.name()).label().into_owned()
        };
        if cands.len() == 1 || (merged_asm && intel::should_jump(&cands)) {
            let c = cands[0].clone();
            let total = cands.len();
            self.alternates = Some(Alternates { name: pending.name, cands, idx: 0 });
            self.jump_to(&c.path, c.line, c.col);
            let extra = if total > 1 { format!(" 1/{total} — gL for alternates") } else { String::new() };
            self.toast(Level::Info, format!("{prov_label}{extra}"));
        } else {
            self.alternates = Some(Alternates { name: pending.name.clone(), cands: cands.clone(), idx: 0 });
            let title = format!("{} {} for '{}' — {prov_label}", cands.len(), kind.label(), pending.name);
            self.open_candidates_picker(title, cands);
        }
        self.dirty = true;
    }

    pub(super) fn dispatch_lsp_hover(&mut self) -> bool {
        let Some((buf, s, e)) = self.ident_under_cursor() else {
            return false;
        };
        let Some(client) = self.lsp.ready_client(buf.lang) else {
            return false;
        };
        if !client.capabilities().hover {
            return false;
        }
        if let Some(old) = self.lsp_hover.take() {
            self.lsp.cancel(old.req);
        }
        let req = self.next_req();
        let line = self.code.cur.line;
        let line_text = buf.line(line).to_string();
        let name = line_text[s..e].to_string();
        let byte_col = self.code.cur.col;
        let query_col = if byte_col >= s && byte_col < e { byte_col } else { s };
        client.did_open(&buf.path, buf.lang, &buf.text);
        self.lsp_hover =
            Some(PendingLspHover { req, name, path: buf.path.clone(), rev: buf.rev, line, byte_col, lang: buf.lang });
        let tx = self.tx.clone();
        let server = client.id();
        let timeout = self.lsp.request_timeout();
        lsp::query_hover_async(
            &client,
            req,
            TextPosition { path: &buf.path, line, byte_col: query_col, line_text: &line_text },
            timeout,
            move |result| {
                let _ = tx.send(AppEvent::LspHover { req, server, result });
            },
        );
        self.dirty = true;
        true
    }

    pub(super) fn handle_lsp_hover(
        &mut self,
        req: u64,
        server: LspServerId,
        result: Result<Option<LspHover>, LspError>,
    ) {
        if self.lsp_hover.as_ref().is_none_or(|p| p.req != req) {
            return;
        }
        let Some(pending) = self.lsp_hover.take() else { return };
        if !self.cursor_still_matches(&pending.path, pending.rev, pending.line, pending.byte_col) {
            return;
        }
        match result {
            Ok(Some(h)) => {
                self.overlay = Some(Overlay::Hover(Hover {
                    title: format!("{} · {}", pending.name, Provenance::Exact(server.name()).label()),
                    doc: h.doc,
                    sig: h.sig,
                    lang: pending.lang,
                    scroll: 0,
                    focused: false,
                }));
            }
            Err(LspError::Cancelled) => {}
            Ok(None) | Err(_) => self.hover_local(),
        }
        self.dirty = true;
    }

    pub(super) fn dispatch_lsp_preview(&mut self, key: (PathBuf, u64, usize, usize)) {
        self.cancel_lsp_preview();
        let Some((buf, s, e)) = self.ident_under_cursor() else {
            return;
        };
        let Some(client) = self.lsp.ready_client(buf.lang) else {
            return;
        };
        if !client.capabilities().definition {
            return;
        }
        let req = self.next_req();
        let line = self.code.cur.line;
        let line_text = buf.line(line).to_string();
        let name = line_text[s..e].to_string();
        client.did_open(&buf.path, buf.lang, &buf.text);
        self.lsp_preview = Some(PendingLspPreview { req, name, key, cancel: Arc::new(AtomicBool::new(false)) });
        let tx = self.tx.clone();
        let server = client.id();
        let enc = client.position_encoding();
        let timeout = self.lsp.request_timeout();
        let cur_col = self.code.cur.col;
        let query_col = if cur_col >= s && cur_col < e { cur_col } else { s };
        lsp::query_locations_async(
            &client,
            req,
            NavQueryKind::Definition,
            TextPosition { path: &buf.path, line, byte_col: query_col, line_text: &line_text },
            timeout,
            move |result| {
                let _ = tx.send(AppEvent::LspPreview { req, server, enc, result });
            },
        );
    }

    pub(super) fn handle_lsp_preview(
        &mut self,
        req: u64,
        server: LspServerId,
        enc: PositionEncoding,
        result: Result<Vec<LspLocation>, LspError>,
    ) {
        if self.lsp_preview.as_ref().is_none_or(|p| p.req != req) {
            return;
        }
        let key_ok =
            self.layout.preview && self.lsp_preview.as_ref().is_some_and(|p| self.preview.key.as_ref() == Some(&p.key));
        if !key_ok {
            self.lsp_preview = None;
            return;
        }
        let Ok(locs) = result else {
            self.lsp_preview = None;
            return;
        };
        let Some(first) = locs.first().cloned() else {
            self.lsp_preview = None;
            return;
        };
        let total = locs.len();
        let (name, cancel) = match &self.lsp_preview {
            Some(p) => (p.name.clone(), p.cancel.clone()),
            None => return,
        };
        let root = self.root.clone();
        let mut cached_lines: HashMap<PathBuf, Arc<SourceBuffer>> = HashMap::new();
        if let Some(buf) = self.code.buf.clone() {
            cached_lines.insert(buf.path.clone(), buf);
        }
        if let Some(buf) = self.buffers.peek(&first.path) {
            cached_lines.insert(buf.path.clone(), buf);
        }
        let tx = self.tx.clone();
        self.pool.spawn(move || {
            let cand = lsp::resolve_locations_to_candidates(&root, &[first], enc, &name, &cached_lines, &cancel)
                .into_iter()
                .next();
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let buf = cand.as_ref().map(|c| {
                if let Some(b) = cached_lines.get(&c.path) {
                    Ok(b.clone())
                } else {
                    SourceBuffer::load(&c.path).map(Arc::new).map_err(|e| e.to_string())
                }
            });
            if !cancel.load(Ordering::Relaxed) {
                let _ = tx.send(AppEvent::LspPreviewResolved { req, server, cand, total, buf });
            }
        });
    }

    pub(super) fn handle_lsp_preview_resolved(
        &mut self,
        req: u64,
        server: LspServerId,
        cand: Option<Candidate>,
        total: usize,
        buf: Option<Result<Arc<SourceBuffer>, String>>,
    ) {
        if self.lsp_preview.as_ref().is_none_or(|p| p.req != req) {
            return;
        }
        let Some(pending) = self.lsp_preview.take() else { return };
        if !self.layout.preview || self.preview.key.as_ref() != Some(&pending.key) {
            return;
        }
        let Some(first) = cand else { return };
        self.preview.target =
            Some(PreviewTarget { cand: first.clone(), provenance: Provenance::Exact(server.name()), total });
        match buf {
            Some(Ok(b)) => {
                self.preview.error = None;
                self.install_preview_buffer(b);
            }
            Some(Err(e)) if self.buffers.peek(&first.path).is_none() => {
                self.preview.error = Some(e);
            }
            Some(Err(_)) | None => {}
        }
        self.dirty = true;
    }

    /// Loads an uncached definition-preview buffer off the UI thread so `Space p` never
    /// blocks rendering on large files.
    pub(super) fn ensure_preview_buffer_async(&mut self, path: PathBuf) {
        if let Some(b) = self.buffers.peek(&path) {
            self.preview.error = None;
            self.ensure_syntax(&b);
            return;
        }
        if self.preview_loading.as_ref() == Some(&path) {
            return;
        }
        self.preview_loading = Some(path.clone());
        let tx = self.tx.clone();
        self.pool.spawn(move || {
            let result = SourceBuffer::load(&path).map(Arc::new).map_err(|e| e.to_string());
            let _ = tx.send(AppEvent::DefPreviewBufferLoaded { path, result });
        });
    }

    pub(super) fn handle_def_preview_buffer(&mut self, path: PathBuf, result: Result<Arc<SourceBuffer>, String>) {
        if self.preview_loading.as_ref() == Some(&path) {
            self.preview_loading = None;
        }
        if self.layout.preview && self.preview.target.as_ref().is_some_and(|t| t.cand.path == path) {
            match result {
                Ok(buf) => {
                    self.preview.error = None;
                    self.install_preview_buffer(buf);
                }
                Err(e) => {
                    if self.buffers.peek(&path).is_none() {
                        self.preview.error = Some(e);
                    }
                }
            }
            self.dirty = true;
        }
    }

    fn install_preview_buffer(&mut self, buf: Arc<SourceBuffer>) {
        // Never overwrite an active or already-cached buffer (regardless of `rev`, because a
        // background preview load started earlier can finish later with a higher `NEXT_REV`
        // and desync `code.buf.rev` from `buffers` and `syntax`).
        if let Some(cur) = self.code.buf.as_ref().filter(|cur| cur.path == buf.path).cloned() {
            self.ensure_syntax(&cur);
            return;
        }
        if let Some(cur) = self.buffers.peek(&buf.path) {
            self.ensure_syntax(&cur);
            return;
        }
        let mut pins: Vec<PathBuf> = self.code.buf.iter().map(|b| b.path.clone()).collect();
        pins.push(buf.path.clone());
        let pin_refs: Vec<&std::path::Path> = pins.iter().map(PathBuf::as_path).collect();
        self.buffers.insert(buf.clone(), &pin_refs);
        for evicted in self.buffers.take_evicted() {
            self.lsp.did_close(&evicted);
        }
        self.ensure_syntax(&buf);
    }

    pub(super) fn open_candidates_picker(&mut self, title: String, cands: Vec<Candidate>) {
        let items: Vec<PickItem> = cands
            .iter()
            .map(|c| PickItem {
                label: format!("{} {}", c.kind.label(), c.display_name()),
                detail: format!(
                    "{}:{}{}",
                    c.rel_path,
                    c.line + 1,
                    if c.is_declaration { " (declaration)" } else { "" }
                ),
                path: Some(c.path.clone()),
                pos: Some((c.line, c.col)),
                theme: None,
                link_dest: None,
                entry_idx: None,
                site_idx: None,
                matches: Vec::new(),
            })
            .collect();
        self.overlay = Some(Overlay::Picker(Picker {
            kind: PickerKind::Definitions,
            title,
            input: String::new(),
            all: items.clone(),
            items,
            sel: 0,
            view_top: None,
            req: 0,
            busy: false,
            preview_scroll: 0,
            original_theme: None,
            call_site_ctx: None,
        }));
    }
}
