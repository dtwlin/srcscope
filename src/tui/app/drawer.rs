use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use regex::Regex;

use super::{App, AppEvent, CommitView, Focus, GraphPaneState, Level, Prompt, PromptKind};
use crate::index::search::{self, Hit, RefKind, SearchKind, SearchRequest, SearchResult};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RefFilter {
    #[default]
    All,
    Writes,
    Reads,
}

impl RefFilter {
    pub fn next(self) -> RefFilter {
        match self {
            RefFilter::All => RefFilter::Writes,
            RefFilter::Writes => RefFilter::Reads,
            RefFilter::Reads => RefFilter::All,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            RefFilter::All => "All",
            RefFilter::Writes => "Writes [W]",
            RefFilter::Reads => "Reads [R]",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    References,
    CallGraph,
    Uml,
    Grep,
    Commit,
}

#[derive(Default)]
pub struct ResultList {
    pub query: String,
    /// Highlights matches of `query` in result lines; compiled once per search.
    pub highlight: Option<Regex>,
    pub hits: Vec<Hit>,
    pub view: Vec<usize>,
    pub hidden: usize,
    pub sel: usize,
    pub view_top: Option<usize>,
    pub filter: String,
    pub ref_filter: RefFilter,
    pub busy: bool,
    pub truncated: bool,
    pub error: Option<String>,
    pub req: u64,
    /// Set when results came from a trusted language server (`Exact (LSP: <name>)`).
    pub exact_server: Option<&'static str>,
}

impl ResultList {
    pub(super) fn rebuild_view(&mut self, hide_comments: bool) {
        let (neg, needle) = match self.filter.strip_prefix('!') {
            Some(n) => (true, n),
            None => (false, self.filter.as_str()),
        };
        self.hidden = 0;
        self.view.clear();
        for (i, h) in self.hits.iter().enumerate() {
            if hide_comments && h.in_comment_or_string == Some(true) {
                self.hidden += 1;
                continue;
            }
            if hide_comments {
                match self.ref_filter {
                    RefFilter::All => {}
                    RefFilter::Writes if h.ref_kind != Some(RefKind::Write) => continue,
                    RefFilter::Reads if h.ref_kind != Some(RefKind::Read) => continue,
                    _ => {}
                }
            }
            if !needle.is_empty() {
                let hit = h.rel_path.contains(needle) || h.text.contains(needle);
                if hit == neg {
                    continue;
                }
            }
            self.view.push(i);
        }
        self.sel = self.sel.min(self.view.len().saturating_sub(1));
        self.view_top = None;
    }

    pub fn selected(&self) -> Option<&Hit> {
        self.view.get(self.sel).and_then(|&i| self.hits.get(i))
    }
}

#[derive(Default)]
pub struct Drawer {
    pub tab: Option<Tab>,
    pub last_graph_tab: Option<Tab>,
    pub refs: ResultList,
    pub grep: ResultList,
    pub call_graph: GraphPaneState,
    pub uml: GraphPaneState,
    pub commit: CommitView,
}

impl Drawer {
    pub fn active(&self) -> Tab {
        match self.tab {
            Some(Tab::Commit) if !self.commit.open => Tab::References,
            Some(t) => t,
            None => Tab::References,
        }
    }

    pub fn visible_tabs(&self) -> Vec<Tab> {
        let mut tabs = vec![Tab::References, Tab::CallGraph, Tab::Uml, Tab::Grep];
        if self.commit.open {
            tabs.push(Tab::Commit);
        }
        tabs
    }

    pub fn any_busy(&self) -> bool {
        self.refs.busy || self.grep.busy || self.call_graph.busy || self.uml.busy || self.commit.busy
    }

    pub fn list(&self, tab: Tab) -> &ResultList {
        match tab {
            Tab::Grep => &self.grep,
            _ => &self.refs,
        }
    }

    pub(super) fn list_mut(&mut self, tab: Tab) -> &mut ResultList {
        match tab {
            Tab::Grep => &mut self.grep,
            _ => &mut self.refs,
        }
    }

    pub fn graph(&self, tab: Tab) -> &GraphPaneState {
        match tab {
            Tab::Uml => &self.uml,
            _ => &self.call_graph,
        }
    }

    pub fn graph_mut(&mut self, tab: Tab) -> &mut GraphPaneState {
        match tab {
            Tab::Uml => &mut self.uml,
            _ => &mut self.call_graph,
        }
    }
}

impl App {
    pub(super) fn find_references(&mut self) {
        if self.dispatch_lsp_references() {
            return;
        }
        let Some((buf, s, e)) = self.ident_under_cursor() else {
            return self.toast(Level::Info, "no identifier under the cursor".into());
        };
        let name = buf.line(self.code.cur.line)[s..e].to_string();
        self.start_search(Tab::References, SearchKind::Word(name));
    }

    pub(super) fn start_search(&mut self, tab: Tab, kind: SearchKind) {
        if let Some(c) = self.search_cancel.take() {
            c.store(true, Ordering::Relaxed);
        }
        // Cancel any in-flight LSP references request too so `Space /` Grep never races a
        // late LSP References callback sharing `search_cancel`.
        if let Some(old_req) = self.lsp_refs_req.take() {
            self.lsp.cancel(old_req);
        }
        self.drawer.refs.busy = false;
        self.drawer.grep.busy = false;
        let req = self.next_req();
        let query = match &kind {
            SearchKind::Word(w) | SearchKind::Regex(w) => w.clone(),
        };
        let highlight = match &kind {
            SearchKind::Word(w) => format!(r"\b{}\b", regex::escape(w)),
            SearchKind::Regex(r) if r.chars().any(char::is_uppercase) => r.clone(),
            SearchKind::Regex(r) => format!("(?i){r}"),
        };
        let highlight = regex::RegexBuilder::new(&highlight).size_limit(4 << 20).dfa_size_limit(4 << 20).build().ok();
        let list = self.drawer.list_mut(tab);
        *list = ResultList { query, highlight, busy: true, req, ..Default::default() };
        self.drawer.tab = Some(tab);
        self.layout.drawer = true;
        self.focus = Focus::Drawer;
        let cancel = Arc::new(AtomicBool::new(false));
        self.search_cancel = Some(cancel.clone());
        let request = SearchRequest {
            root: self.root.clone(),
            kind,
            excludes: self.cfg.index.exclude.clone(),
            threads: self.cfg.performance.grep_threads(),
            max_total: 2000,
            max_per_file: 50,
        };
        let tx = self.tx.clone();
        let max_bytes = self.cfg.index.max_file_size_bytes;
        let _ = std::thread::Builder::new().name("srcscope-search".into()).spawn(move || {
            let mut result = search::search(&request, &cancel);
            if tab == Tab::References
                && let Ok(r) = &mut result
            {
                search::classify_hits(&request.root, &mut r.hits, 150, max_bytes, Duration::from_millis(400), &cancel);
            }
            if !cancel.load(Ordering::Relaxed) {
                let _ = tx.send(AppEvent::Searched { req, tab, result });
            }
        });
    }

    pub(super) fn handle_search_result(&mut self, req: u64, tab: Tab, result: Result<SearchResult, String>) {
        let list = self.drawer.list_mut(tab);
        if list.req != req {
            return;
        }
        list.busy = false;
        match result {
            Ok(r) => {
                list.hits = r.hits;
                list.truncated = r.truncated;
                list.exact_server = r.exact_server;
                list.sel = 0;
                list.rebuild_view(tab == Tab::References);
            }
            Err(e) => list.error = Some(e),
        }
        self.dirty = true;
    }

    /// Unified drawer close honoring a pinned Call Graph tab.
    /// Returns `true` when the drawer closed or switched back to the pinned Call Graph,
    /// and `false` when `explicit == false` left the pinned Call Graph open.
    pub(super) fn close_drawer(&mut self, explicit: bool) -> bool {
        let pinned = self.drawer.call_graph.pinned;
        let active = self.drawer.active();
        if !pinned {
            let _ = self.reserve_call_graph_owner();
            self.layout.drawer = false;
            self.cancel_lsp_refs();
            if self.layout.zoom && self.focus == Focus::Drawer {
                self.layout.zoom = false;
            }
            if self.focus == Focus::Drawer {
                self.focus = Focus::Code;
            }
            self.dirty = true;
            return true;
        }
        if active != Tab::CallGraph {
            if active == Tab::Commit {
                self.commit_clear_selection();
                self.drawer.commit.open = false;
            }
            self.cancel_lsp_refs();
            self.drawer.tab = Some(Tab::CallGraph);
            self.drawer.last_graph_tab = Some(Tab::CallGraph);
            self.dirty = true;
            return true;
        }
        if explicit {
            self.drawer.call_graph.pinned = false;
            let _ = self.reserve_call_graph_owner();
            self.layout.drawer = false;
            self.cancel_lsp_refs();
            if self.layout.zoom && self.focus == Focus::Drawer {
                self.layout.zoom = false;
            }
            if self.focus == Focus::Drawer {
                self.focus = Focus::Code;
            }
            self.dirty = true;
            return true;
        }
        false
    }

    pub(super) fn step_hit(&mut self, delta: isize) {
        if self.drawer.active() == Tab::CallGraph && self.drawer.call_graph.pinned {
            self.step_graph_row(delta);
            return;
        }
        let tab = match self.drawer.active() {
            Tab::Grep => Tab::Grep,
            Tab::References => Tab::References,
            _ if !self.drawer.refs.view.is_empty() => Tab::References,
            _ if !self.drawer.grep.view.is_empty() => Tab::Grep,
            _ => Tab::References,
        };
        self.drawer.tab = Some(tab);
        let list = self.drawer.list_mut(tab);
        if list.view.is_empty() {
            return self.toast(Level::Info, "no results in the drawer".into());
        }
        let len = list.view.len() as isize;
        list.sel = ((list.sel as isize + delta).rem_euclid(len)) as usize;
        list.view_top = None;
        self.layout.drawer = true;
        self.open_selected_hit(false);
    }

    pub(super) fn open_selected_hit(&mut self, focus_code: bool) {
        let tab = self.drawer.active();
        if matches!(tab, Tab::CallGraph | Tab::Uml) {
            self.open_selected_graph_row(tab, focus_code);
            return;
        }
        if tab == Tab::Commit {
            return;
        }
        let Some(hit) = self.drawer.list(tab).selected().cloned() else { return };
        let path = self.root.join(hit.rel_path.as_ref());
        self.jump_to(&path, hit.line as usize, hit.col as usize);
        if focus_code {
            self.focus = Focus::Code;
        }
    }

    pub(super) fn switch_drawer_tab(&mut self, delta: isize) {
        self.drag = None;
        let tabs = self.drawer.visible_tabs();
        let cur = self.drawer.active();
        let idx = tabs.iter().position(|&t| t == cur).unwrap_or(0) as isize;
        let next = tabs[(idx + delta).rem_euclid(tabs.len() as isize) as usize];
        self.drawer.tab = Some(next);
        if matches!(next, Tab::CallGraph | Tab::Uml) {
            self.drawer.last_graph_tab = Some(next);
        }
        self.dirty = true;
    }

    // ----- drawer ------------------------------------------------------------------------

    pub(super) fn drawer_key(&mut self, key: KeyEvent) -> bool {
        let tab = self.drawer.active();
        let page = (self.layout.drawer_height as usize).saturating_sub(4).max(1);
        match tab {
            Tab::CallGraph | Tab::Uml => return self.graph_key(tab, key, page),
            Tab::Commit => return self.commit_key(key, page),
            Tab::References | Tab::Grep => {}
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let list = self.drawer.list_mut(tab);
        let n = list.view.len();
        match (key.code, ctrl) {
            (KeyCode::Char('j') | KeyCode::Down, false) => {
                list.sel = (list.sel + 1).min(n.saturating_sub(1));
                list.view_top = None;
            }
            (KeyCode::Char('k') | KeyCode::Up, false) => {
                list.sel = list.sel.saturating_sub(1);
                list.view_top = None;
            }
            (KeyCode::Char('d'), true) => {
                list.sel = (list.sel + page / 2).min(n.saturating_sub(1));
                list.view_top = None;
            }
            (KeyCode::Char('u'), true) => {
                list.sel = list.sel.saturating_sub(page / 2);
                list.view_top = None;
            }
            (KeyCode::Char('g'), false) => {
                list.sel = 0;
                list.view_top = None;
            }
            (KeyCode::Char('G'), false) => {
                list.sel = n.saturating_sub(1);
                list.view_top = None;
            }
            (KeyCode::Enter, false) => self.open_selected_hit(true),
            (KeyCode::Char('/'), false) => {
                let text = list.filter.clone();
                self.prompt = Some(Prompt::with_text(PromptKind::Filter, text));
            }
            (KeyCode::Char('w'), false) if tab == Tab::References => {
                list.ref_filter = list.ref_filter.next();
                list.rebuild_view(true);
            }
            (KeyCode::Char('['), false) => self.switch_drawer_tab(-1),
            (KeyCode::Char(']'), false) => self.switch_drawer_tab(1),
            (KeyCode::Esc, false) => self.focus = Focus::Code,
            (KeyCode::Char('q'), false) => {
                self.close_drawer(true);
            }
            _ => return false,
        }
        self.dirty = true;
        true
    }

    pub(super) fn apply_filter(&mut self, filter: String) {
        let tab = self.drawer.active();
        let list = self.drawer.list_mut(tab);
        list.filter = filter;
        list.rebuild_view(tab == Tab::References);
    }
}
