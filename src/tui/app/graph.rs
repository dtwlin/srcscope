use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::{App, AppEvent, Focus, Level, Overlay, Prompt, PromptKind, Tab};
use crate::graph::export::{self, ExportFormat};
use crate::graph::layout::CanvasLayout;
use crate::graph::model::{
    self, CallDir, DEFAULT_DEPTH, Graph, GraphKind, GraphRequest, GraphRow, MAX_DEPTH, MIN_DEPTH, RowKind, UmlDetail,
};

/// Minimum outer drawer height (rows) required to render the 2D box-and-arrow canvas inline.
pub const DRAWER_CANVAS_MIN_HEIGHT: u16 = 18;
/// Columns panned per horizontal key press (`h`/`l`/arrows) in the 2D canvas.
const CANVAS_PAN_X_STEP: isize = 6;
/// Rows panned per vertical key press (`j`/`k`/arrows) in the 2D canvas.
const CANVAS_PAN_Y_STEP: isize = 3;

/// Active presentation mode for a graph pane.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GraphViewMode {
    #[default]
    Tree,
    Canvas,
}

/// State of the full-screen `Space G` graph canvas overlay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GraphCanvasState {
    pub tab: Tab,
    pub prior_focus: Focus,
    pub prior_drawer: bool,
}

/// State for one graph tab (`CallGraph` or `Uml`) inside the bottom drawer (and `Space G`).
#[derive(Default)]
pub struct GraphPaneState {
    pub graph: Option<Graph>,
    pub rows: Vec<GraphRow>,
    pub sel: usize,
    pub tree_top: Option<usize>,
    pub view_mode: GraphViewMode,
    pub canvas: Option<CanvasLayout>,
    pub canvas_focus: Option<usize>,
    pub canvas_pan: (usize, usize),
    pub canvas_auto_center: bool,
    /// Inner canvas viewport `(width, height)` from the most recent render.
    pub canvas_view: (u16, u16),
    /// Outer drawer rectangle height from the most recent render (`0` before first draw).
    pub last_drawer_height: u16,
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
        self.tree_top = None;
    }

    pub fn selected(&self) -> Option<&GraphRow> {
        self.rows.get(self.sel)
    }

    /// Returns true if the bottom drawer is tall enough (or zoomed) to render the 2D canvas.
    pub fn drawer_can_show_canvas(&self, configured_height: u16, zoomed: bool) -> bool {
        zoomed
            || self.last_drawer_height >= DRAWER_CANVAS_MIN_HEIGHT
            || (self.last_drawer_height == 0 && configured_height >= DRAWER_CANVAS_MIN_HEIGHT)
    }

    /// Rebuilds the cached Sugiyama 2D layout from the active graph and focus state.
    pub fn rebuild_canvas(&mut self) {
        let Some(g) = &self.graph else {
            self.canvas = None;
            self.canvas_focus = None;
            return;
        };
        let valid_focus = self.canvas_focus.filter(|&id| id < g.nodes.len());
        let focus = valid_focus.or_else(|| g.roots.first().copied().filter(|&id| id < g.nodes.len()));
        self.canvas_focus = focus;
        let lay = CanvasLayout::build(g, &self.expanded, focus);
        if let Some(fid) = focus
            && lay.box_for(fid).is_none()
        {
            self.canvas_focus = lay.boxes.first().map(|b| b.node_id);
        }
        self.canvas = Some(lay);
        self.clamp_pan();
    }

    /// Clamps `canvas_pan` to the current canvas and viewport dimensions.
    pub fn clamp_pan(&mut self) {
        let Some(lay) = &self.canvas else {
            self.canvas_pan = (0, 0);
            return;
        };
        let max_x = lay.width.saturating_sub(self.canvas_view.0 as usize);
        let max_y = lay.height.saturating_sub(self.canvas_view.1 as usize);
        self.canvas_pan.0 = self.canvas_pan.0.min(max_x);
        self.canvas_pan.1 = self.canvas_pan.1.min(max_y);
    }

    /// Pans the 2D canvas by `(dx, dy)` terminal cells and clamps to bounds.
    pub fn pan_by(&mut self, dx: isize, dy: isize) {
        self.canvas_auto_center = false;
        self.canvas_pan.0 = (self.canvas_pan.0 as isize + dx).max(0) as usize;
        self.canvas_pan.1 = (self.canvas_pan.1 as isize + dy).max(0) as usize;
        self.clamp_pan();
    }

    /// Centers `canvas_pan` around `canvas_focus` inside `canvas_view` and clears `canvas_auto_center`.
    pub fn center_on_focus(&mut self) {
        self.canvas_auto_center = false;
        let (Some(lay), Some(fid)) = (&self.canvas, self.canvas_focus) else {
            self.clamp_pan();
            return;
        };
        if let Some(b) = lay.box_for(fid) {
            let cx = b.x + b.width / 2;
            let cy = b.y + b.height / 2;
            let vw = self.canvas_view.0 as usize;
            let vh = self.canvas_view.1 as usize;
            self.canvas_pan.0 = cx.saturating_sub(vw / 2);
            self.canvas_pan.1 = cy.saturating_sub(vh / 2);
        }
        self.clamp_pan();
    }

    /// Sets the focused node box (rebuilding the canvas when UML detail can expand/collapse).
    pub fn set_canvas_focus(&mut self, nid: usize) {
        if self.canvas_focus == Some(nid) {
            return;
        }
        self.canvas_focus = Some(nid);
        if self.graph.is_some() {
            self.rebuild_canvas();
        }
    }

    /// Cycles the focused node box in layout order and requests auto-centering.
    pub fn cycle_canvas_focus(&mut self, delta: isize) {
        if self.canvas.is_none() && self.graph.is_some() {
            self.rebuild_canvas();
        }
        let Some(lay) = &self.canvas else { return };
        if lay.boxes.is_empty() {
            return;
        }
        let cur = self.canvas_focus.and_then(|fid| lay.boxes.iter().position(|b| b.node_id == fid)).unwrap_or(0);
        let len = lay.boxes.len() as isize;
        let next = ((cur as isize + delta).rem_euclid(len)) as usize;
        let next_id = lay.boxes[next].node_id;
        self.set_canvas_focus(next_id);
        self.canvas_auto_center = true;
    }
}

/// Pending `:export-graph` write targeting a path inside the active workspace (requires confirmation).
#[derive(Clone, Debug)]
pub struct PendingExport {
    pub dest: PathBuf,
    pub content: String,
    pub force: bool,
    pub format_label: &'static str,
    /// Restored when confirmation completes/cancels if `:export-graph` was launched from `Space G`.
    pub prior_canvas: Option<GraphCanvasState>,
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
        if !matches!(self.overlay, Some(Overlay::GraphCanvas(_))) {
            self.layout.drawer = true;
            self.focus = Focus::Drawer;
        }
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
        let in_overlay = matches!(self.overlay, Some(Overlay::GraphCanvas(s)) if s.tab == tab);
        let pane = self.drawer.graph_mut(tab);
        if pane.req != req {
            return;
        }
        pane.busy = false;
        match result {
            Ok(graph) => {
                pane.canvas_focus = graph.roots.first().copied();
                pane.canvas_auto_center = true;
                pane.graph = Some(graph);
                pane.error = None;
                pane.rebuild_rows();
                if in_overlay || pane.view_mode == GraphViewMode::Canvas {
                    pane.rebuild_canvas();
                } else {
                    pane.canvas = None;
                }
            }
            Err(e) => {
                pane.error = Some(e);
            }
        }
        self.dirty = true;
    }

    /// Opens `Space G`: expands the active graph in a full-screen 2D canvas, or builds a
    /// Call Graph / UML diagram for the symbol under the cursor when none is loaded yet.
    pub(super) fn open_graph_canvas(&mut self) {
        let prior_focus = self.focus;
        let prior_drawer = self.layout.drawer;
        let existing = match self.drawer.active() {
            t @ (Tab::CallGraph | Tab::Uml)
                if prior_focus == Focus::Drawer
                    && (self.drawer.graph(t).graph.is_some() || self.drawer.graph(t).busy) =>
            {
                Some(t)
            }
            _ => self
                .drawer
                .last_graph_tab
                .filter(|&t| self.drawer.graph(t).graph.is_some() || self.drawer.graph(t).busy)
                .or_else(|| {
                    (self.drawer.call_graph.graph.is_some() || self.drawer.call_graph.busy).then_some(Tab::CallGraph)
                })
                .or_else(|| (self.drawer.uml.graph.is_some() || self.drawer.uml.busy).then_some(Tab::Uml)),
        };

        let tab = if let Some(t) = existing {
            self.overlay = Some(Overlay::GraphCanvas(GraphCanvasState { tab: t, prior_focus, prior_drawer }));
            t
        } else {
            let Some(buf) = self.code.buf.clone() else {
                return self.toast(Level::Info, "no file open".into());
            };
            if self.index.is_none() {
                return self.toast(Level::Warn, "index is not available for graphs".into());
            }
            let prefer_uml = self.cursor_is_type(&buf);
            let tab = if prefer_uml { Tab::Uml } else { Tab::CallGraph };
            // Set `Overlay::GraphCanvas` BEFORE calling `open_*` so `start_graph` sees the active
            // overlay and does not force the bottom drawer open or steal `self.focus`.
            self.overlay = Some(Overlay::GraphCanvas(GraphCanvasState { tab, prior_focus, prior_drawer }));
            if prefer_uml {
                self.open_uml_symbol();
            } else {
                self.open_call_graph(None);
            }
            tab
        };

        let pane = self.drawer.graph_mut(tab);
        pane.view_mode = GraphViewMode::Canvas;
        pane.canvas_auto_center = true;
        if pane.graph.is_some() && pane.canvas.is_none() {
            pane.rebuild_canvas();
        }
        self.dirty = true;
    }

    /// Opens the full-screen 2D canvas for a specific graph tab.
    pub(super) fn open_graph_canvas_for_tab(&mut self, tab: Tab) {
        let prior_focus = self.focus;
        let prior_drawer = self.layout.drawer;
        let pane = self.drawer.graph_mut(tab);
        pane.view_mode = GraphViewMode::Canvas;
        pane.canvas_auto_center = true;
        if pane.graph.is_some() && pane.canvas.is_none() {
            pane.rebuild_canvas();
        }
        self.overlay = Some(Overlay::GraphCanvas(GraphCanvasState { tab, prior_focus, prior_drawer }));
        self.dirty = true;
    }

    pub(super) fn close_graph_canvas(&mut self, state: GraphCanvasState) {
        self.layout.drawer = state.prior_drawer;
        self.focus =
            if state.prior_focus == Focus::Drawer && !state.prior_drawer { Focus::Code } else { state.prior_focus };
        self.dirty = true;
    }

    fn cursor_is_type(&self, buf: &crate::nav::buffer::SourceBuffer) -> bool {
        let line = self.code.cur.line as u32;
        if let Some(syn) = self.syntax_for(buf)
            && syn.extract.symbols.iter().any(|s| s.kind.is_type() && s.start_line == line)
        {
            return true;
        }
        if let Some((b, s, e)) = self.ident_under_cursor() {
            let name = &b.line(self.code.cur.line)[s..e];
            let hits = self.arena.lookup(name);
            let has_type = hits.iter().any(|(_, _, sym)| sym.kind.is_type());
            let has_call = hits.iter().any(|(_, _, sym)| sym.kind.is_callable());
            if has_type && !has_call {
                return true;
            }
        }
        false
    }

    pub(super) fn toggle_graph_view_mode(&mut self, tab: Tab, full_screen: bool) {
        let zoomed = self.layout.zoom;
        let cfg_h = self.layout.drawer_height;
        let pane = self.drawer.graph_mut(tab);
        if !full_screen && pane.view_mode == GraphViewMode::Tree && !pane.drawer_can_show_canvas(cfg_h, zoomed) {
            self.toast(
                Level::Info,
                format!("2D canvas needs drawer height >= {DRAWER_CANVAS_MIN_HEIGHT} (Ctrl-w + or Space G)"),
            );
            return;
        }
        pane.view_mode = match pane.view_mode {
            GraphViewMode::Tree => GraphViewMode::Canvas,
            GraphViewMode::Canvas => GraphViewMode::Tree,
        };
        if pane.view_mode == GraphViewMode::Canvas {
            pane.canvas_auto_center = true;
            if pane.graph.is_some() && pane.canvas.is_none() {
                pane.rebuild_canvas();
            }
        }
        self.dirty = true;
    }

    /// Jumps to the currently focused node in the 2D canvas. Returns true when a jump occurred.
    pub(super) fn graph_jump_canvas(&mut self, tab: Tab, focus_code: bool) -> bool {
        let target = {
            let pane = self.drawer.graph(tab);
            let Some(fid) = pane.canvas_focus else { return false };
            pane.graph.as_ref().and_then(|g| g.nodes.get(fid)).and_then(|n| n.target.clone())
        };
        let Some(target) = target else { return false };
        let path = self.root.join(&target.rel_path);
        self.jump_to(&path, target.line as usize, target.col as usize);
        if focus_code {
            self.focus = Focus::Code;
        }
        true
    }

    pub(super) fn graph_recenter_active(&mut self, tab: Tab, full_screen: bool) {
        let use_canvas = self.graph_is_canvas_active(tab, full_screen);
        let nid = if use_canvas {
            self.drawer.graph(tab).canvas_focus
        } else {
            self.drawer.graph(tab).selected().and_then(|r| r.focus_node)
        };
        if let Some(nid) = nid {
            self.recenter_graph_node(tab, nid);
        }
    }

    pub(super) fn graph_expand_active(&mut self, tab: Tab, full_screen: bool) {
        let use_canvas = self.graph_is_canvas_active(tab, full_screen);
        let nid = if use_canvas {
            self.drawer.graph(tab).canvas_focus
        } else {
            self.drawer.graph(tab).selected().and_then(|r| r.expand_node)
        };
        if let Some(nid) = nid {
            self.expand_graph_node(tab, nid);
        }
    }

    pub fn graph_is_canvas_active(&self, tab: Tab, full_screen: bool) -> bool {
        let pane = self.drawer.graph(tab);
        pane.view_mode == GraphViewMode::Canvas
            && (full_screen || pane.drawer_can_show_canvas(self.layout.drawer_height, self.layout.zoom))
    }

    pub(super) fn graph_cycle_dir(&mut self) {
        if let Some(GraphRequest::CallGraph { dir, .. }) = self.drawer.call_graph.request {
            self.graph_set_dir(dir.next());
        }
    }

    pub(super) fn graph_set_dir(&mut self, next_dir: CallDir) {
        if let Some(GraphRequest::CallGraph { name, rel_path, line, col, lang, symbol_id, dir, depth, .. }) =
            self.drawer.call_graph.request.clone()
        {
            if dir == next_dir {
                return;
            }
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
                    dir: next_dir,
                    depth,
                    expanded: HashSet::new(),
                },
            );
        }
    }

    pub(super) fn graph_cycle_uml_detail(&mut self) {
        let next = match self.drawer.uml.graph.as_ref().map(|g| g.kind) {
            Some(GraphKind::Uml { detail, .. }) => Some(detail.next()),
            _ => None,
        };
        if let Some(d) = next {
            self.graph_set_uml_detail(d);
        }
    }

    pub(super) fn graph_set_uml_detail(&mut self, next: UmlDetail) {
        let pane = self.drawer.graph_mut(Tab::Uml);
        if let Some(g) = &mut pane.graph
            && let GraphKind::Uml { detail, file_scope } = g.kind
        {
            if detail == next {
                return;
            }
            g.kind = GraphKind::Uml { detail: next, file_scope };
            if let Some(GraphRequest::UmlSymbol { detail: rd, .. } | GraphRequest::UmlFile { detail: rd, .. }) =
                &mut pane.request
            {
                *rd = next;
            }
            pane.rebuild_rows();
            if pane.canvas.is_some() {
                pane.rebuild_canvas();
            }
        }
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
            if pane.canvas.is_some() {
                pane.rebuild_canvas();
            }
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

    pub(super) fn graph_canvas_key(&mut self, key: KeyEvent) {
        let Some(Overlay::GraphCanvas(state)) = &self.overlay else { return };
        let state = *state;
        let tab = state.tab;
        if self.drawer.graph(tab).awaiting_yank_format {
            self.handle_yank_format_key(tab, key);
            return;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let in_canvas = self.drawer.graph(tab).view_mode == GraphViewMode::Canvas;
        match (key.code, ctrl) {
            (KeyCode::Esc | KeyCode::Char('q'), false) | (KeyCode::Char('c'), true) => {
                self.overlay = None;
                self.close_graph_canvas(state);
                return;
            }
            (KeyCode::Char('v'), false) => self.toggle_graph_view_mode(tab, true),
            (KeyCode::Enter, false) => {
                if in_canvas {
                    if self.graph_jump_canvas(tab, true) {
                        self.overlay = None;
                        self.layout.drawer = state.prior_drawer;
                        self.focus = Focus::Code;
                    }
                } else {
                    let prev_loc = self.current_location();
                    self.open_selected_graph_row(tab, true);
                    if self.current_location() != prev_loc {
                        self.overlay = None;
                        self.layout.drawer = state.prior_drawer;
                        self.focus = Focus::Code;
                    }
                }
            }
            (KeyCode::Tab, false) if in_canvas => self.drawer.graph_mut(tab).cycle_canvas_focus(1),
            (KeyCode::BackTab, _) if in_canvas => self.drawer.graph_mut(tab).cycle_canvas_focus(-1),
            (KeyCode::Char('h') | KeyCode::Left, false) if in_canvas => {
                self.drawer.graph_mut(tab).pan_by(-CANVAS_PAN_X_STEP, 0);
            }
            (KeyCode::Char('l') | KeyCode::Right, false) if in_canvas => {
                self.drawer.graph_mut(tab).pan_by(CANVAS_PAN_X_STEP, 0);
            }
            (KeyCode::Char('j') | KeyCode::Down, false) if in_canvas => {
                self.drawer.graph_mut(tab).pan_by(0, CANVAS_PAN_Y_STEP);
            }
            (KeyCode::Char('k') | KeyCode::Up, false) if in_canvas => {
                self.drawer.graph_mut(tab).pan_by(0, -CANVAS_PAN_Y_STEP);
            }
            (KeyCode::Char('0') | KeyCode::Home, false) if in_canvas => {
                let p = self.drawer.graph_mut(tab);
                p.canvas_auto_center = false;
                p.canvas_pan = (0, 0);
            }
            (KeyCode::Char('c'), false) if in_canvas => {
                self.drawer.graph_mut(tab).canvas_auto_center = true;
            }
            (KeyCode::Char('j') | KeyCode::Down, false) => {
                let n = self.drawer.graph(tab).rows.len();
                let p = self.drawer.graph_mut(tab);
                p.sel = (p.sel + 1).min(n.saturating_sub(1));
                p.tree_top = None;
            }
            (KeyCode::Char('k') | KeyCode::Up, false) => {
                let p = self.drawer.graph_mut(tab);
                p.sel = p.sel.saturating_sub(1);
                p.tree_top = None;
            }
            (KeyCode::Char('g'), false) if !in_canvas => {
                let p = self.drawer.graph_mut(tab);
                p.sel = 0;
                p.tree_top = None;
            }
            (KeyCode::Char('G'), false) if !in_canvas => {
                let n = self.drawer.graph(tab).rows.len();
                let p = self.drawer.graph_mut(tab);
                p.sel = n.saturating_sub(1);
                p.tree_top = None;
            }
            (KeyCode::Char('d'), false) if tab == Tab::CallGraph => self.graph_cycle_dir(),
            (KeyCode::Char('m'), false) if tab == Tab::Uml => self.graph_cycle_uml_detail(),
            (KeyCode::Char('+' | '='), false) => self.adjust_graph_depth(tab, 1),
            (KeyCode::Char('-'), false) => self.adjust_graph_depth(tab, -1),
            (KeyCode::Char('f'), false) => self.graph_recenter_active(tab, true),
            (KeyCode::Char('o'), false) => self.graph_expand_active(tab, true),
            (KeyCode::Char('y'), false) => self.begin_graph_yank(tab),
            (KeyCode::Char('x'), false) => {
                self.prompt = Some(Prompt::with_text(PromptKind::Command, "export-graph mermaid ".into()));
            }
            _ => {}
        }
        self.dirty = true;
    }

    fn handle_yank_format_key(&mut self, tab: Tab, key: KeyEvent) {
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
    }

    fn begin_graph_yank(&mut self, tab: Tab) {
        if self.drawer.graph(tab).graph.is_none() {
            self.toast(Level::Info, "no graph to copy yet".into());
        } else {
            self.drawer.graph_mut(tab).awaiting_yank_format = true;
            self.toast(Level::Info, "yank format: m:Mermaid  p:PlantUML  d:DOT  u:Unicode  Esc:cancel".into());
        }
    }

    pub(super) fn graph_key(&mut self, tab: Tab, key: KeyEvent, page: usize) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if self.drawer.graph(tab).awaiting_yank_format {
            self.handle_yank_format_key(tab, key);
            return true;
        }
        let in_canvas = self.graph_is_canvas_active(tab, false);
        let n = self.drawer.graph(tab).rows.len();
        match (key.code, ctrl) {
            (KeyCode::Char('v'), false) => self.toggle_graph_view_mode(tab, false),
            (KeyCode::Tab, false) if in_canvas => self.drawer.graph_mut(tab).cycle_canvas_focus(1),
            (KeyCode::BackTab, _) if in_canvas => self.drawer.graph_mut(tab).cycle_canvas_focus(-1),
            (KeyCode::Char('h') | KeyCode::Left, false) if in_canvas => {
                self.drawer.graph_mut(tab).pan_by(-CANVAS_PAN_X_STEP, 0);
            }
            (KeyCode::Char('l') | KeyCode::Right, false) if in_canvas => {
                self.drawer.graph_mut(tab).pan_by(CANVAS_PAN_X_STEP, 0);
            }
            (KeyCode::Char('j') | KeyCode::Down, false) if in_canvas => {
                self.drawer.graph_mut(tab).pan_by(0, CANVAS_PAN_Y_STEP);
            }
            (KeyCode::Char('k') | KeyCode::Up, false) if in_canvas => {
                self.drawer.graph_mut(tab).pan_by(0, -CANVAS_PAN_Y_STEP);
            }
            (KeyCode::Char('0') | KeyCode::Home, false) if in_canvas => {
                let p = self.drawer.graph_mut(tab);
                p.canvas_auto_center = false;
                p.canvas_pan = (0, 0);
            }
            (KeyCode::Char('c'), false) if in_canvas => {
                self.drawer.graph_mut(tab).canvas_auto_center = true;
            }
            (KeyCode::Enter, false) if in_canvas => {
                self.graph_jump_canvas(tab, true);
            }
            (KeyCode::Char('j') | KeyCode::Down, false) => {
                let p = self.drawer.graph_mut(tab);
                p.sel = (p.sel + 1).min(n.saturating_sub(1));
                p.tree_top = None;
            }
            (KeyCode::Char('k') | KeyCode::Up, false) => {
                let p = self.drawer.graph_mut(tab);
                p.sel = p.sel.saturating_sub(1);
                p.tree_top = None;
            }
            (KeyCode::Char('d'), true) => {
                let p = self.drawer.graph_mut(tab);
                p.sel = (p.sel + page.max(1) / 2).min(n.saturating_sub(1));
                p.tree_top = None;
            }
            (KeyCode::Char('u'), true) => {
                let p = self.drawer.graph_mut(tab);
                p.sel = p.sel.saturating_sub(page.max(1) / 2);
                p.tree_top = None;
            }
            (KeyCode::Char('g'), false) => {
                let p = self.drawer.graph_mut(tab);
                p.sel = 0;
                p.tree_top = None;
            }
            (KeyCode::Char('G'), false) => {
                let p = self.drawer.graph_mut(tab);
                p.sel = n.saturating_sub(1);
                p.tree_top = None;
            }
            (KeyCode::Enter, false) => self.open_selected_graph_row(tab, true),
            (KeyCode::Char('d'), false) if tab == Tab::CallGraph => self.graph_cycle_dir(),
            (KeyCode::Char('m'), false) if tab == Tab::Uml => self.graph_cycle_uml_detail(),
            (KeyCode::Char('+' | '='), false) => self.adjust_graph_depth(tab, 1),
            (KeyCode::Char('-'), false) => self.adjust_graph_depth(tab, -1),
            (KeyCode::Char('f'), false) => self.graph_recenter_active(tab, false),
            (KeyCode::Char('o'), false) => self.graph_expand_active(tab, false),
            (KeyCode::Char('y'), false) => self.begin_graph_yank(tab),
            (KeyCode::Char('x'), false) => {
                self.prompt = Some(Prompt::with_text(PromptKind::Command, "export-graph mermaid ".into()));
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

    pub(super) fn adjust_graph_depth(&mut self, tab: Tab, delta: isize) {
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

    pub(super) fn yank_graph(&mut self, tab: Tab, fmt: ExportFormat) {
        let Some(g) = self.drawer.graph(tab).graph.as_ref() else {
            return self.toast(Level::Info, "no graph to copy".into());
        };
        let text = export::render(g, fmt);
        self.clipboard_request = Some(text);
        self.toast(Level::Info, format!("copied {} diagram to clipboard", fmt.label()));
    }

    pub(super) fn export_graph_command(&mut self, arg: &str, force: bool) {
        let prior_canvas = match self.overlay {
            Some(Overlay::GraphCanvas(st)) => Some(st),
            _ => None,
        };
        let active_tab =
            prior_canvas.map(|st| st.tab).filter(|&t| self.drawer.graph(t).graph.is_some()).or_else(|| {
                match self.drawer.active() {
                    Tab::CallGraph if self.drawer.call_graph.graph.is_some() => Some(Tab::CallGraph),
                    Tab::Uml if self.drawer.uml.graph.is_some() => Some(Tab::Uml),
                    _ => self
                        .drawer
                        .last_graph_tab
                        .filter(|&t| self.drawer.graph(t).graph.is_some())
                        .or_else(|| self.drawer.call_graph.graph.is_some().then_some(Tab::CallGraph))
                        .or_else(|| self.drawer.uml.graph.is_some().then_some(Tab::Uml)),
                }
            });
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
        let dest = match export::resolve_export_path_in_workspace(&raw_path, &cwd, Some(&self.root)) {
            Ok(p) => p,
            Err(e) => return self.toast(Level::Error, format!("export-graph: {e}")),
        };
        if export::is_inside_workspace(&dest, &self.root) {
            self.overlay = Some(Overlay::ConfirmExport(PendingExport {
                dest,
                content,
                force,
                format_label: fmt.label(),
                prior_canvas,
            }));
            return;
        }
        match export::write_export_file(&dest, &content, force) {
            Ok(()) => self.toast(Level::Info, format!("wrote {} diagram to {}", fmt.label(), dest.display())),
            Err(e) => self.toast(Level::Error, format!("export-graph: {e}")),
        }
    }

    pub(super) fn confirm_export_accept(&mut self) {
        let Some(Overlay::ConfirmExport(p)) = self.overlay.take() else { return };
        self.overlay = p.prior_canvas.map(Overlay::GraphCanvas);
        match export::write_export_file(&p.dest, &p.content, p.force) {
            Ok(()) => self.toast(Level::Info, format!("wrote {} diagram to {}", p.format_label, p.dest.display())),
            Err(e) => self.toast(Level::Error, format!("export-graph: {e}")),
        }
        self.dirty = true;
    }

    pub(super) fn confirm_export_cancel(&mut self) {
        let Some(Overlay::ConfirmExport(p)) = self.overlay.take() else { return };
        self.overlay = p.prior_canvas.map(Overlay::GraphCanvas);
        self.toast(Level::Info, "export cancelled".into());
        self.dirty = true;
    }

    pub(super) fn confirm_export_key(&mut self, key: KeyEvent) {
        if !matches!(self.overlay, Some(Overlay::ConfirmExport(_))) {
            return;
        }
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => self.confirm_export_accept(),
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc | KeyCode::Char('q') => self.confirm_export_cancel(),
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
