use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::{App, AppEvent, Focus, Level, Overlay, Prompt, PromptKind, Tab};
use crate::graph::export::{self, ExportFormat};
use crate::graph::model::{
    self, CallDir, DEFAULT_DEPTH, Graph, GraphKind, GraphRequest, GraphRow, MAX_DEPTH, MIN_DEPTH, RowKind, UmlDetail,
};

/// State for one graph tab (`CallGraph` or `Uml`) inside the bottom drawer.
#[derive(Default)]
pub struct GraphPaneState {
    pub graph: Option<Graph>,
    pub rows: Vec<GraphRow>,
    pub sel: usize,
    pub busy: bool,
    pub req: u64,
    pub error: Option<String>,
    pub request: Option<GraphRequest>,
    pub expanded: HashSet<usize>,
    /// True after pressing `y` in the graph pane while waiting for `m`/`p`/`d`/`u`.
    pub awaiting_yank_format: bool,
    pub(super) cancel: Option<Arc<AtomicBool>>,
}

impl GraphPaneState {
    pub fn rebuild_rows(&mut self) {
        self.rows = match &self.graph {
            Some(g) => g.to_tree_rows(&self.expanded),
            None => Vec::new(),
        };
        self.sel = self.sel.min(self.rows.len().saturating_sub(1));
    }

    pub fn selected(&self) -> Option<&GraphRow> {
        self.rows.get(self.sel)
    }
}

/// Pending `:export-graph` write targeting a path inside the active workspace (requires confirmation).
#[derive(Clone, Debug)]
pub struct PendingExport {
    pub dest: PathBuf,
    pub content: String,
    pub force: bool,
    pub format_label: &'static str,
}

impl App {
    pub(super) fn open_call_graph(&mut self, dir_override: Option<CallDir>) {
        let Some(buf) = self.code.buf.clone() else {
            return self.toast(Level::Info, "no file open".into());
        };
        let cur_col = self.code.cur.col;
        let (name, query_col) = match self.ident_under_cursor() {
            Some((b, s, e)) => {
                let qcol = if cur_col >= s && cur_col < e { cur_col } else { s };
                (b.line(self.code.cur.line)[s..e].to_string(), qcol)
            }
            None => (String::new(), cur_col),
        };
        let dir = dir_override.unwrap_or(match self.drawer.call_graph.request {
            Some(GraphRequest::CallGraph { dir, .. }) => dir,
            _ => CallDir::Both,
        });
        let depth = match self.drawer.call_graph.request {
            Some(GraphRequest::CallGraph { depth, .. }) => depth,
            _ => DEFAULT_DEPTH,
        };
        let req = GraphRequest::CallGraph {
            name,
            rel_path: self.rel(&buf.path),
            line: self.code.cur.line as u32,
            col: query_col as u32,
            lang: buf.lang,
            symbol_id: None,
            dir,
            depth,
            expanded: HashSet::new(),
        };
        self.drawer.call_graph.expanded.clear();
        self.start_graph(Tab::CallGraph, req);
    }

    pub(super) fn open_uml_symbol(&mut self) {
        let Some(buf) = self.code.buf.clone() else {
            return self.toast(Level::Info, "no file open".into());
        };
        let cur_col = self.code.cur.col;
        let (name, query_col) = match self.ident_under_cursor() {
            Some((b, s, e)) => {
                let qcol = if cur_col >= s && cur_col < e { cur_col } else { s };
                (b.line(self.code.cur.line)[s..e].to_string(), qcol)
            }
            None => (String::new(), cur_col),
        };
        let detail = match self.drawer.uml.request {
            Some(GraphRequest::UmlSymbol { detail, .. } | GraphRequest::UmlFile { detail, .. }) => detail,
            _ => UmlDetail::Methods,
        };
        let depth = match self.drawer.uml.request {
            Some(GraphRequest::UmlSymbol { depth, .. } | GraphRequest::UmlFile { depth, .. }) => depth,
            _ => DEFAULT_DEPTH,
        };
        let req = GraphRequest::UmlSymbol {
            name,
            rel_path: self.rel(&buf.path),
            line: self.code.cur.line as u32,
            col: query_col as u32,
            lang: buf.lang,
            symbol_id: None,
            detail,
            depth,
            expanded: HashSet::new(),
        };
        self.drawer.uml.expanded.clear();
        self.start_graph(Tab::Uml, req);
    }

    pub(super) fn open_uml_file(&mut self) {
        let Some(buf) = self.code.buf.clone() else {
            return self.toast(Level::Info, "no file open".into());
        };
        let detail = match self.drawer.uml.request {
            Some(GraphRequest::UmlSymbol { detail, .. } | GraphRequest::UmlFile { detail, .. }) => detail,
            _ => UmlDetail::Methods,
        };
        let depth = match self.drawer.uml.request {
            Some(GraphRequest::UmlSymbol { depth, .. } | GraphRequest::UmlFile { depth, .. }) => depth,
            _ => DEFAULT_DEPTH,
        };
        let req = GraphRequest::UmlFile {
            rel_path: self.rel(&buf.path),
            lang: buf.lang,
            detail,
            depth,
            expanded: HashSet::new(),
        };
        self.drawer.uml.expanded.clear();
        self.start_graph(Tab::Uml, req);
    }

    pub(super) fn start_graph(&mut self, tab: Tab, request: GraphRequest) {
        let Some(reader) = self.index.as_ref().map(|svc| svc.reader()) else {
            return self.toast(Level::Warn, "index is not available for graphs".into());
        };
        let req_id = self.next_req();
        let cancel = Arc::new(AtomicBool::new(false));
        let pane = self.drawer.graph_mut(tab);
        if let Some(old) = pane.cancel.take() {
            old.store(true, Ordering::Relaxed);
        }
        pane.busy = true;
        pane.req = req_id;
        pane.error = None;
        pane.awaiting_yank_format = false;
        pane.request = Some(request.clone());
        pane.cancel = Some(cancel.clone());
        self.drawer.tab = Some(tab);
        self.drawer.last_graph_tab = Some(tab);
        self.layout.drawer = true;
        self.focus = Focus::Drawer;
        let tx = self.tx.clone();
        let root = self.root.clone();
        let req_lang = match &request {
            GraphRequest::CallGraph { lang, .. }
            | GraphRequest::UmlSymbol { lang, .. }
            | GraphRequest::UmlFile { lang, .. } => *lang,
        };
        let lsp_client = self.lsp.ready_client(req_lang);
        let lsp_timeout = self.lsp.request_timeout();
        let cursor_ctx = self.code.buf.as_ref().map(|b| {
            let line = self.code.cur.line;
            (b.path.clone(), line, self.code.cur.col, b.line(line).to_string())
        });
        self.pool.spawn(move || {
            let result =
                build_graph_hybrid(&reader, &request, &root, lsp_client.as_deref(), cursor_ctx, lsp_timeout, &cancel);
            if !cancel.load(Ordering::Relaxed) {
                let _ = tx.send(AppEvent::GraphLoaded { req: req_id, tab, result });
            }
        });
        self.dirty = true;
    }

    pub(super) fn handle_graph_loaded(&mut self, req: u64, tab: Tab, result: Result<Graph, String>) {
        let pane = self.drawer.graph_mut(tab);
        if pane.req != req {
            return;
        }
        pane.busy = false;
        match result {
            Ok(graph) => {
                pane.graph = Some(graph);
                pane.error = None;
                pane.rebuild_rows();
            }
            Err(e) => {
                pane.error = Some(e);
            }
        }
        self.dirty = true;
    }

    pub(super) fn open_selected_graph_row(&mut self, tab: Tab, focus_code: bool) {
        let row = self.drawer.graph(tab).selected().cloned();
        let Some(row) = row else { return };
        if matches!(row.kind, RowKind::More | RowKind::Ambiguous)
            && let Some(nid) = row.expand_node
        {
            self.expand_graph_node(tab, nid);
            return;
        }
        if let Some(target) = row.target {
            let path = self.root.join(&target.rel_path);
            self.jump_to(&path, target.line as usize, target.col as usize);
            if focus_code {
                self.focus = Focus::Code;
            }
        }
    }

    fn expand_graph_node(&mut self, tab: Tab, nid: usize) {
        let is_ambig = self
            .drawer
            .graph(tab)
            .graph
            .as_ref()
            .and_then(|g| g.nodes.get(nid))
            .is_some_and(|n| !n.candidates.is_empty());
        if is_ambig {
            let pane = self.drawer.graph_mut(tab);
            if !pane.expanded.insert(nid) {
                pane.expanded.remove(&nid);
            }
            pane.rebuild_rows();
            self.dirty = true;
            return;
        }
        let next_req = {
            let pane = self.drawer.graph_mut(tab);
            pane.expanded.insert(nid);
            let mut req = pane.request.clone();
            if let Some(r) = &mut req {
                match r {
                    GraphRequest::CallGraph { expanded, .. }
                    | GraphRequest::UmlSymbol { expanded, .. }
                    | GraphRequest::UmlFile { expanded, .. } => {
                        expanded.insert(nid);
                    }
                }
            }
            req
        };
        if let Some(req) = next_req {
            self.start_graph(tab, req);
        }
    }

    fn recenter_graph_node(&mut self, tab: Tab, nid: usize) {
        let node = match self.drawer.graph(tab).graph.as_ref().and_then(|g| g.nodes.get(nid)) {
            Some(n) if !n.external && n.candidates.is_empty() => n.clone(),
            _ => return self.toast(Level::Info, "select a resolved symbol to re-center".into()),
        };
        let Some(target) = node.target else { return };
        let req = match tab {
            Tab::CallGraph => {
                let (dir, depth) = match self.drawer.call_graph.request {
                    Some(GraphRequest::CallGraph { dir, depth, .. }) => (dir, depth),
                    _ => (CallDir::Both, DEFAULT_DEPTH),
                };
                GraphRequest::CallGraph {
                    name: node.name,
                    rel_path: target.rel_path,
                    line: target.line,
                    col: target.col,
                    lang: node.lang,
                    symbol_id: node.symbol_id,
                    dir,
                    depth,
                    expanded: HashSet::new(),
                }
            }
            _ => {
                let (detail, depth) = match self.drawer.uml.request {
                    Some(
                        GraphRequest::UmlSymbol { detail, depth, .. } | GraphRequest::UmlFile { detail, depth, .. },
                    ) => (detail, depth),
                    _ => (UmlDetail::Methods, DEFAULT_DEPTH),
                };
                GraphRequest::UmlSymbol {
                    name: node.name,
                    rel_path: target.rel_path,
                    line: target.line,
                    col: target.col,
                    lang: node.lang,
                    symbol_id: node.symbol_id,
                    detail,
                    depth,
                    expanded: HashSet::new(),
                }
            }
        };
        self.drawer.graph_mut(tab).expanded.clear();
        self.start_graph(tab, req);
    }

    pub(super) fn graph_key(&mut self, tab: Tab, key: KeyEvent, page: usize) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if self.drawer.graph(tab).awaiting_yank_format {
            self.drawer.graph_mut(tab).awaiting_yank_format = false;
            let fmt = match key.code {
                KeyCode::Char('m') => Some(ExportFormat::Mermaid),
                KeyCode::Char('p') => Some(ExportFormat::PlantUml),
                KeyCode::Char('d') => Some(ExportFormat::Dot),
                KeyCode::Char('u') => Some(ExportFormat::Unicode),
                _ => None,
            };
            if let Some(fmt) = fmt {
                self.yank_graph(tab, fmt);
            } else {
                self.toast(Level::Info, "graph yank cancelled".into());
            }
            self.dirty = true;
            return true;
        }
        let n = self.drawer.graph(tab).rows.len();
        match (key.code, ctrl) {
            (KeyCode::Char('j') | KeyCode::Down, false) => {
                let p = self.drawer.graph_mut(tab);
                p.sel = (p.sel + 1).min(n.saturating_sub(1));
            }
            (KeyCode::Char('k') | KeyCode::Up, false) => {
                let p = self.drawer.graph_mut(tab);
                p.sel = p.sel.saturating_sub(1);
            }
            (KeyCode::Char('d'), true) => {
                let p = self.drawer.graph_mut(tab);
                p.sel = (p.sel + page.max(1) / 2).min(n.saturating_sub(1));
            }
            (KeyCode::Char('u'), true) => {
                let p = self.drawer.graph_mut(tab);
                p.sel = p.sel.saturating_sub(page.max(1) / 2);
            }
            (KeyCode::Char('g'), false) => self.drawer.graph_mut(tab).sel = 0,
            (KeyCode::Char('G'), false) => self.drawer.graph_mut(tab).sel = n.saturating_sub(1),
            (KeyCode::Enter, false) => self.open_selected_graph_row(tab, true),
            (KeyCode::Char('d'), false) if tab == Tab::CallGraph => {
                if let Some(GraphRequest::CallGraph {
                    name, rel_path, line, col, lang, symbol_id, dir, depth, ..
                }) = self.drawer.call_graph.request.clone()
                {
                    self.drawer.call_graph.expanded.clear();
                    self.start_graph(
                        Tab::CallGraph,
                        GraphRequest::CallGraph {
                            name,
                            rel_path,
                            line,
                            col,
                            lang,
                            symbol_id,
                            dir: dir.next(),
                            depth,
                            expanded: HashSet::new(),
                        },
                    );
                }
            }
            (KeyCode::Char('m'), false) if tab == Tab::Uml => {
                let pane = self.drawer.graph_mut(Tab::Uml);
                if let Some(g) = &mut pane.graph
                    && let GraphKind::Uml { detail, file_scope } = g.kind
                {
                    let next = detail.next();
                    g.kind = GraphKind::Uml { detail: next, file_scope };
                    if let Some(GraphRequest::UmlSymbol { detail: rd, .. } | GraphRequest::UmlFile { detail: rd, .. }) =
                        &mut pane.request
                    {
                        *rd = next;
                    }
                    pane.rebuild_rows();
                }
            }
            (KeyCode::Char('+' | '='), false) => self.adjust_graph_depth(tab, 1),
            (KeyCode::Char('-'), false) => self.adjust_graph_depth(tab, -1),
            (KeyCode::Char('f'), false) => {
                if let Some(nid) = self.drawer.graph(tab).selected().and_then(|r| r.focus_node) {
                    self.recenter_graph_node(tab, nid);
                }
            }
            (KeyCode::Char('o'), false) => {
                if let Some(nid) = self.drawer.graph(tab).selected().and_then(|r| r.expand_node) {
                    self.expand_graph_node(tab, nid);
                }
            }
            (KeyCode::Char('y'), false) => {
                if self.drawer.graph(tab).graph.is_none() {
                    self.toast(Level::Info, "no graph to copy yet".into());
                } else {
                    self.drawer.graph_mut(tab).awaiting_yank_format = true;
                    self.toast(Level::Info, "yank format: m:Mermaid  p:PlantUML  d:DOT  u:Unicode  Esc:cancel".into());
                }
            }
            (KeyCode::Char('x'), false) => {
                self.prompt = Some(Prompt { kind: PromptKind::Command, text: "export-graph mermaid ".into() });
            }
            (KeyCode::Char('['), false) => self.switch_drawer_tab(-1),
            (KeyCode::Char(']'), false) => self.switch_drawer_tab(1),
            (KeyCode::Esc, false) => self.focus = Focus::Code,
            (KeyCode::Char('q'), false) => {
                self.layout.drawer = false;
                self.cancel_lsp_refs();
                self.focus = Focus::Code;
            }
            _ => return false,
        }
        self.dirty = true;
        true
    }

    fn adjust_graph_depth(&mut self, tab: Tab, delta: isize) {
        let Some(mut req) = self.drawer.graph(tab).request.clone() else { return };
        let (depth_ref, expanded_ref) = match &mut req {
            GraphRequest::CallGraph { depth, expanded, .. }
            | GraphRequest::UmlSymbol { depth, expanded, .. }
            | GraphRequest::UmlFile { depth, expanded, .. } => (depth, expanded),
        };
        let next = (*depth_ref as isize + delta).clamp(MIN_DEPTH as isize, MAX_DEPTH as isize) as usize;
        if next == *depth_ref {
            return;
        }
        *depth_ref = next;
        expanded_ref.clear();
        self.drawer.graph_mut(tab).expanded.clear();
        self.start_graph(tab, req);
    }

    fn yank_graph(&mut self, tab: Tab, fmt: ExportFormat) {
        let Some(g) = self.drawer.graph(tab).graph.as_ref() else {
            return self.toast(Level::Info, "no graph to copy".into());
        };
        let text = export::render(g, fmt);
        self.clipboard_request = Some(text);
        self.toast(Level::Info, format!("copied {} diagram to clipboard", fmt.label()));
    }

    pub(super) fn export_graph_command(&mut self, arg: &str, force: bool) {
        let active_tab = match self.drawer.active() {
            Tab::CallGraph if self.drawer.call_graph.graph.is_some() => Some(Tab::CallGraph),
            Tab::Uml if self.drawer.uml.graph.is_some() => Some(Tab::Uml),
            _ => self
                .drawer
                .last_graph_tab
                .filter(|&t| self.drawer.graph(t).graph.is_some())
                .or_else(|| self.drawer.call_graph.graph.is_some().then_some(Tab::CallGraph))
                .or_else(|| self.drawer.uml.graph.is_some().then_some(Tab::Uml)),
        };
        let Some(tab) = active_tab else {
            return self.toast(Level::Warn, "no graph open — press gc, gu, or Space g first".into());
        };
        let (fmt, path_arg) = match export::parse_export_args(arg) {
            Ok(v) => v,
            Err(e) => return self.toast(Level::Warn, e),
        };
        let Some(g) = self.drawer.graph(tab).graph.as_ref() else { return };
        let content = export::render(g, fmt);
        let Some(raw_path) = path_arg else {
            self.clipboard_request = Some(content);
            return self.toast(Level::Info, format!("copied {} diagram to clipboard", fmt.label()));
        };
        let cwd = std::env::current_dir().unwrap_or_else(|_| self.root.clone());
        let dest = match export::resolve_export_path(&raw_path, &cwd) {
            Ok(p) => p,
            Err(e) => return self.toast(Level::Error, format!("export-graph: {e}")),
        };
        if export::is_inside_workspace(&dest, &self.root) {
            self.overlay =
                Some(Overlay::ConfirmExport(PendingExport { dest, content, force, format_label: fmt.label() }));
            return;
        }
        match export::write_export_file(&dest, &content, force) {
            Ok(()) => self.toast(Level::Info, format!("wrote {} diagram to {}", fmt.label(), dest.display())),
            Err(e) => self.toast(Level::Error, format!("export-graph: {e}")),
        }
    }

    pub(super) fn confirm_export_key(&mut self, key: KeyEvent) {
        let Some(Overlay::ConfirmExport(pending)) = &self.overlay else { return };
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                let p = pending.clone();
                self.overlay = None;
                match export::write_export_file(&p.dest, &p.content, p.force) {
                    Ok(()) => {
                        self.toast(Level::Info, format!("wrote {} diagram to {}", p.format_label, p.dest.display()))
                    }
                    Err(e) => self.toast(Level::Error, format!("export-graph: {e}")),
                }
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc | KeyCode::Char('q') => {
                self.overlay = None;
                self.toast(Level::Info, "export cancelled".into());
            }
            _ => {}
        }
    }
}

fn resolve_request_target(
    root: &std::path::Path,
    rel_path: &str,
    line: u32,
    col: u32,
    lang: crate::model::LanguageId,
    client: &crate::lsp::client::LspClient,
    cursor_ctx: Option<&(PathBuf, usize, usize, String)>,
) -> Option<(PathBuf, usize, usize, String)> {
    if let Some((p, l, _, t)) = cursor_ctx
        && crate::workspace::rel_path(root, p) == rel_path
        && *l == line as usize
    {
        return Some((p.clone(), *l, col as usize, t.clone()));
    }
    let raw_path = root.join(rel_path);
    let path = raw_path.canonicalize().unwrap_or(raw_path);
    let (bytes, _) =
        crate::nav::buffer::read_regular_text(&path, crate::nav::buffer::MAX_PARSE_BYTES as u64).ok()??;
    let text_str = String::from_utf8_lossy(&bytes);
    let normalized: Arc<str> = if text_str.contains("\r\n") {
        Arc::from(text_str.replace("\r\n", "\n"))
    } else {
        Arc::from(text_str.as_ref())
    };
    // Ensure the language server knows about this document when recentering onto a file
    // not currently open in the editor.
    client.did_open(&path, lang, &normalized);
    let line_text = normalized.lines().nth(line as usize).unwrap_or("").to_string();
    Some((path, line as usize, col as usize, line_text))
}

fn build_graph_hybrid(
    reader: &crate::index::store::IndexReader,
    request: &GraphRequest,
    root: &std::path::Path,
    lsp_client: Option<&crate::lsp::client::LspClient>,
    cursor_ctx: Option<(PathBuf, usize, usize, String)>,
    timeout: std::time::Duration,
    cancel: &AtomicBool,
) -> Result<Graph, String> {
    if let (GraphRequest::CallGraph { lang, dir, depth, expanded, rel_path, line, col, .. }, Some(client)) =
        (request, lsp_client)
        && let Some((path, cur_line, cur_col, line_text)) =
            resolve_request_target(root, rel_path, *line, *col, *lang, client, cursor_ctx.as_ref())
    {
        match crate::lsp::build_lsp_call_graph(
            client, root, &path, cur_line, cur_col, &line_text, *lang, *dir, *depth, expanded, timeout, cancel,
        ) {
            Ok(Some(exact_graph)) => return Ok(exact_graph),
            Err(e) if cancel.load(Ordering::Relaxed) => return Err(e),
            _ => {}
        }
    }

    if cancel.load(Ordering::Relaxed) {
        return Err("cancelled".into());
    }

    let mut graph = model::build(reader, request, cancel)?;

    // When `gopls` is ready, enrich Go UML diagrams with structural `implements` edges
    // resolved strictly from the graph's resolved root type (never an unrelated editor cursor
    // or a method cursor), preserving `concrete_type -> interface` edge direction.
    if let (GraphRequest::UmlSymbol { lang: crate::model::LanguageId::Go, rel_path, line, col, .. }, Some(client)) =
        (request, lsp_client)
        && let Some(&root_id) = graph.roots.first()
    {
        let (q_rel, q_line, q_col) = match graph.nodes.get(root_id).and_then(|n| n.target.as_ref()) {
            Some(t) => (t.rel_path.as_str(), t.line, t.col),
            None => (rel_path.as_str(), *line, *col),
        };
        if let Some((path, cur_line, cur_col, line_text)) = resolve_request_target(
            root,
            q_rel,
            q_line,
            q_col,
            crate::model::LanguageId::Go,
            client,
            cursor_ctx.as_ref(),
        ) {
            let impls = crate::lsp::query_lsp_implementations(
                client, &path, cur_line, cur_col, &line_text, 24, timeout, cancel,
            );
            let root_kind = graph.nodes[root_id].kind;
            let mut added_any = false;
            for (imp_path, imp_line, imp_col) in impls {
                let imp_canon = imp_path.canonicalize().unwrap_or(imp_path);
                let rel = crate::workspace::rel_path(root, &imp_canon);
                let Some(sym) = reader.enclosing_symbol(&rel, imp_line).ok().flatten() else { continue };
                if !sym.kind.is_type() {
                    continue;
                }
                let existing = graph
                    .nodes
                    .iter()
                    .position(|n| n.name == sym.name && n.target.as_ref().is_some_and(|t| t.rel_path == rel));
                let node_id = match existing {
                    Some(i) => i,
                    None if graph.nodes.len() < model::MAX_NODES => {
                        let id = graph.nodes.len();
                        graph.nodes.push(model::GraphNode {
                            id,
                            symbol_id: Some(sym.id),
                            name: sym.name.clone(),
                            qualified_name: sym.qualified_name.clone(),
                            kind: sym.kind,
                            visibility: sym.visibility,
                            lang: sym.lang,
                            target: Some(model::NodeTarget {
                                rel_path: rel,
                                line: imp_line,
                                col: imp_col,
                                symbol_id: Some(sym.id),
                            }),
                            fields: Vec::new(),
                            methods: Vec::new(),
                            candidates: Vec::new(),
                            external: false,
                        });
                        id
                    }
                    None => continue,
                };
                if node_id == root_id {
                    continue;
                }
                // `gopls` `textDocument/implementation` is bidirectional: on an interface it
                // returns concrete implementors (`node_id -> root_id`), while on a concrete
                // struct it returns satisfied interfaces (`root_id -> node_id`).
                let (from, to) = if root_kind != crate::model::SymbolKind::Interface
                    && sym.kind == crate::model::SymbolKind::Interface
                {
                    (root_id, node_id)
                } else {
                    (node_id, root_id)
                };
                if !graph
                    .edges
                    .iter()
                    .any(|e| e.from == from && e.to == to && e.kind == model::GraphEdgeKind::Implements)
                {
                    graph.edges.push(model::GraphEdge {
                        from,
                        to,
                        kind: model::GraphEdgeKind::Implements,
                        label: None,
                        heuristic: false,
                        call_site: None,
                    });
                    added_any = true;
                }
            }
            if added_any {
                graph.notes.retain(|n| !n.contains(":trust gopls"));
                graph.notes.push(format!("Go implements via LSP: {}", client.id().name()));
            }
        }
    }
    Ok(graph)
}
