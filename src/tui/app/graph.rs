use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::{App, AppEvent, Focus, Level, Overlay, Prompt, PromptKind, Tab};
use crate::entry::{self, DefKey};
use crate::graph::export::{self, ExportFormat};
use crate::graph::layout::CanvasLayout;
use crate::graph::model::{
    self, CallDir, CallOpts, DEFAULT_DEPTH, Graph, GraphKind, GraphRequest, GraphRow, MAX_BRANCH_OVERRIDES, MAX_DEPTH,
    MIN_DEPTH, RowKind, UmlDetail,
};
use crate::model::LanguageId;
use crate::nav::buffer::{MAX_PARSE_BYTES, read_regular_text};
use crate::syntax::{asm, extract, languages};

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

/// What an in-flight graph request intends to commit on success.
#[derive(Clone, Debug)]
pub enum PendingGraphIntent {
    /// Ordinary call graph / UML build or in-place adjustment (`d`, `+`/`-`, `o`, `n`, `f`).
    Standard { keep_pin: bool, preserve_branch: Option<Vec<(String, String)>> },
    /// Explicit Startup Flow (`Ctrl-g` / `:entry-flow`): pins the Call Graph tab on commit.
    StartupFlow,
    /// Explicit `:graph-refresh` (`R`): rebuilds saved request without disturbing pin or root.
    Refresh { keep_pin: bool, preserve_branch: Option<Vec<(String, String)>> },
}

/// In-flight graph job tracked separately from committed pane state so a failed or canceled
/// request never corrupts the previously displayed graph or pin.
#[derive(Clone, Debug)]
pub struct PendingGraphJob {
    pub req: u64,
    pub owner_token: u64,
    pub request: GraphRequest,
    pub expanded: HashSet<usize>,
    pub intent: PendingGraphIntent,
}

/// State for one graph tab (`CallGraph` or `Uml`) inside the bottom drawer (and `Space G`).
#[derive(Default)]
pub struct GraphPaneState {
    pub graph: Option<Graph>,
    pub rows: Vec<GraphRow>,
    pub sel: usize,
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
    /// True when the Call Graph tab is pinned in the bottom drawer (session-only).
    pub pinned: bool,
    /// True when external edits or index updates occurred since this graph was built.
    pub stale: bool,
    /// Content revision at which `graph` was built.
    pub built_rev: u64,
    /// Monotonic ownership token invalidated on new requests, cancel, close, or pin protection.
    pub owner_token: u64,
    /// Pending worker job (committed atomically on success).
    pub pending: Option<PendingGraphJob>,
    /// Node ID currently matching the code cursor's enclosing definition (`◀ here`).
    pub here: Option<usize>,
    /// Exact `(path, 0-based line)` of the most recent successful jump initiated from this graph
    /// (consumed once to prevent `◀ here` tracking from fighting stepping).
    pub last_jump: Option<(PathBuf, usize)>,
    /// Latest stale-jump validation request ID.
    pub jump_req: u64,
    /// True after pressing `y` in the graph pane while waiting for `m`/`p`/`d`/`u`.
    pub awaiting_yank_format: bool,
    pub(super) cancel: Option<Arc<AtomicBool>>,
}

impl GraphPaneState {
    /// Restores selection to the row whose `branch_path` matches `want`, falling back to its
    /// longest visible prefix ancestor, otherwise clamping `sel`.
    pub fn restore_branch_selection(&mut self, want: &[(String, String)]) {
        if want.is_empty() || self.rows.is_empty() {
            self.sel = self.sel.min(self.rows.len().saturating_sub(1));
            return;
        }
        if let Some(idx) = self.rows.iter().position(|r| r.branch_path == want) {
            self.sel = idx;
            return;
        }
        for len in (1..want.len()).rev() {
            let prefix = &want[..len];
            if let Some(idx) = self.rows.iter().position(|r| r.branch_path == prefix) {
                self.sel = idx;
                return;
            }
        }
        self.sel = self.sel.min(self.rows.len().saturating_sub(1));
    }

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
    /// Reserves a new Call Graph owner token, cancelling any obsolete in-flight job or pending
    /// `:entry-flow` discovery wait without disturbing the currently committed graph.
    pub(super) fn reserve_call_graph_owner(&mut self) -> u64 {
        let pane = &mut self.drawer.call_graph;
        pane.owner_token = pane.owner_token.wrapping_add(1);
        if let Some(old) = pane.cancel.take() {
            old.store(true, Ordering::Relaxed);
        }
        pane.pending = None;
        pane.busy = false;
        pane.jump_req = pane.jump_req.wrapping_add(1);
        self.entries.pending_flow = None;
        pane.owner_token
    }

    /// Marks the currently displayed Call Graph stale when index contents or edited files change.
    pub(super) fn mark_call_graph_stale(&mut self) {
        if self.drawer.call_graph.graph.is_some() {
            self.drawer.call_graph.stale = true;
            self.dirty = true;
        }
    }

    /// Guard shared by `gc`, `:graph`, and `f`: prevents replacing a pinned Call Graph.
    pub(super) fn guard_pinned_call_graph(&mut self) -> bool {
        if !self.drawer.call_graph.pinned {
            return false;
        }
        if !matches!(self.overlay, Some(Overlay::GraphCanvas(_))) {
            self.drawer.tab = Some(Tab::CallGraph);
            self.drawer.last_graph_tab = Some(Tab::CallGraph);
            self.layout.drawer = true;
        }
        self.toast(Level::Info, "call graph is pinned — press p in the drawer to unpin".into());
        true
    }

    pub(super) fn open_call_graph(&mut self, dir_override: Option<CallDir>) {
        if self.guard_pinned_call_graph() {
            return;
        }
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
            opts: CallOpts::default(),
        };
        self.start_graph_with_intent(
            Tab::CallGraph,
            req,
            HashSet::new(),
            PendingGraphIntent::Standard { keep_pin: false, preserve_branch: None },
            None,
            true,
        );
    }

    /// Starts a pinned Startup Flow for `def` (outgoing callees, depth 1, root fanout 64,
    /// utility noise hidden, strict file-scoped root identity).
    pub(super) fn start_entry_flow(&mut self, def: DefKey, existing_owner: Option<u64>) {
        let expanded = HashSet::from([0usize]);
        let req = GraphRequest::CallGraph {
            name: def.name.clone(),
            rel_path: def.rel_path.clone(),
            line: def.line,
            col: def.col,
            lang: def.lang,
            symbol_id: None,
            dir: CallDir::Callees,
            depth: 1,
            expanded: expanded.clone(),
            opts: CallOpts {
                hide_noise: true,
                root_expanded: true,
                strict_root: Some(def),
                branch_overrides: BTreeMap::new(),
            },
        };
        self.start_graph_with_intent(
            Tab::CallGraph,
            req,
            expanded,
            PendingGraphIntent::StartupFlow,
            existing_owner,
            true,
        );
    }

    /// Toggles pinning of the Call Graph drawer tab (`p` or `:graph-pin`).
    pub(super) fn toggle_graph_pin(&mut self) {
        if self.drawer.call_graph.graph.is_none() {
            return self.toast(Level::Info, "no call graph to pin".into());
        }
        let next = !self.drawer.call_graph.pinned;
        self.drawer.call_graph.pinned = next;
        if next {
            // Cancel any in-flight unpinned replacement so a late job cannot overwrite the pin.
            let should_cancel = self
                .drawer
                .call_graph
                .pending
                .as_ref()
                .is_some_and(|p| matches!(p.intent, PendingGraphIntent::Standard { keep_pin: false, .. }));
            if should_cancel {
                let _ = self.reserve_call_graph_owner();
            }
            self.toast(Level::Info, "call graph pinned".into());
        } else {
            self.toast(Level::Info, "call graph unpinned".into());
        }
        self.dirty = true;
    }

    /// Toggles utility-noise filtering (`n`) on the Call Graph tab (preserves root expansion,
    /// strict root, and branch overrides).
    pub(super) fn toggle_graph_noise(&mut self) {
        let Some(GraphRequest::CallGraph {
            name,
            rel_path,
            line,
            col,
            lang,
            symbol_id,
            dir,
            depth,
            expanded,
            mut opts,
        }) = self.drawer.call_graph.request.clone()
        else {
            return self.toast(Level::Info, "no call graph open".into());
        };
        opts.hide_noise = !opts.hide_noise;
        let next_expanded =
            if opts.root_expanded || expanded.contains(&0) { HashSet::from([0usize]) } else { HashSet::new() };
        let preserve_branch =
            self.drawer.call_graph.selected().map(|r| r.branch_path.clone()).filter(|p| !p.is_empty());
        let keep_pin = self.drawer.call_graph.pinned;
        let req = GraphRequest::CallGraph {
            name,
            rel_path,
            line,
            col,
            lang,
            symbol_id,
            dir,
            depth,
            expanded: next_expanded.clone(),
            opts,
        };
        self.start_graph_with_intent(
            Tab::CallGraph,
            req,
            next_expanded,
            PendingGraphIntent::Standard { keep_pin, preserve_branch },
            None,
            false,
        );
    }

    /// Rebuilds the currently displayed graph using its saved request and options (`:graph-refresh` / `R`).
    /// Allowed while pinned; never substitutes the current cursor position.
    pub(super) fn refresh_graph(&mut self, tab: Tab) {
        let Some(req) = self.drawer.graph(tab).request.clone() else {
            return self.toast(Level::Info, "no graph to refresh".into());
        };
        let expanded = self.drawer.graph(tab).expanded.clone();
        let keep_pin = tab == Tab::CallGraph && self.drawer.call_graph.pinned;
        let preserve_branch =
            self.drawer.graph(tab).selected().map(|r| r.branch_path.clone()).filter(|p| !p.is_empty());
        self.start_graph_with_intent(
            tab,
            req,
            expanded,
            PendingGraphIntent::Refresh { keep_pin, preserve_branch },
            None,
            false,
        );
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
        let expanded = self.drawer.graph(tab).expanded.clone();
        let keep_pin = tab == Tab::CallGraph && self.drawer.call_graph.pinned;
        self.start_graph_with_intent(
            tab,
            request,
            expanded,
            PendingGraphIntent::Standard { keep_pin, preserve_branch: None },
            None,
            true,
        );
    }

    pub(super) fn start_graph_with_intent(
        &mut self,
        tab: Tab,
        request: GraphRequest,
        expanded: HashSet<usize>,
        intent: PendingGraphIntent,
        existing_owner: Option<u64>,
        open_and_focus: bool,
    ) {
        let Some(reader) = self.index.as_ref().map(|svc| svc.reader()) else {
            return self.toast(Level::Warn, "index is not available for graphs".into());
        };
        let req_id = self.next_req();
        let index_gen = self.index_gen;
        let content_rev = self.index_content_rev;
        let cancel = Arc::new(AtomicBool::new(false));
        if tab == Tab::CallGraph {
            self.entries.pending_flow = None;
        }
        let pane = self.drawer.graph_mut(tab);
        if let Some(old) = pane.cancel.take() {
            old.store(true, Ordering::Relaxed);
        }
        let owner_token = match existing_owner {
            Some(tok) if tok == pane.owner_token => tok,
            _ => {
                pane.owner_token = pane.owner_token.wrapping_add(1);
                pane.owner_token
            }
        };
        pane.busy = true;
        pane.req = req_id;
        pane.jump_req = pane.jump_req.wrapping_add(1);
        pane.awaiting_yank_format = false;
        if pane.graph.is_none() {
            pane.error = None;
            pane.request = Some(request.clone());
        }
        pane.pending = Some(PendingGraphJob { req: req_id, owner_token, request: request.clone(), expanded, intent });
        pane.cancel = Some(cancel.clone());
        if open_and_focus {
            self.drawer.tab = Some(tab);
            self.drawer.last_graph_tab = Some(tab);
            if !matches!(self.overlay, Some(Overlay::GraphCanvas(_))) {
                self.layout.drawer = true;
                self.focus = Focus::Drawer;
            }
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
                let _ = tx.send(AppEvent::GraphLoaded { req: req_id, tab, index_gen, content_rev, result });
            }
        });
        self.dirty = true;
    }

    pub(super) fn handle_graph_loaded(
        &mut self,
        req: u64,
        tab: Tab,
        index_gen: u64,
        content_rev: u64,
        result: Result<Graph, String>,
    ) {
        if index_gen != self.index_gen {
            return;
        }
        let in_overlay = matches!(self.overlay, Some(Overlay::GraphCanvas(s)) if s.tab == tab);
        let pane = self.drawer.graph_mut(tab);
        let Some(job) = pane.pending.as_ref() else {
            return;
        };
        if job.req != req || job.owner_token != pane.owner_token {
            return;
        }
        let job = pane.pending.take().unwrap();
        pane.busy = false;
        pane.cancel = None;

        // Re-check pin policy before committing: never let a non-StartupFlow, non-Refresh
        // unpinned replacement overwrite a graph that was pinned while this job ran.
        if tab == Tab::CallGraph
            && pane.pinned
            && matches!(job.intent, PendingGraphIntent::Standard { keep_pin: false, .. })
        {
            return;
        }

        match result {
            Ok(graph) => {
                let (new_pin, preserve_branch, reset_sel_to_root) = match &job.intent {
                    PendingGraphIntent::StartupFlow => (true, None, true),
                    PendingGraphIntent::Standard { keep_pin, preserve_branch } => {
                        (*keep_pin && tab == Tab::CallGraph, preserve_branch.clone(), false)
                    }
                    PendingGraphIntent::Refresh { keep_pin, preserve_branch } => {
                        (*keep_pin && tab == Tab::CallGraph, preserve_branch.clone(), false)
                    }
                };
                pane.request = Some(job.request);
                pane.expanded = job.expanded;
                pane.pinned = new_pin;
                pane.built_rev = content_rev;
                pane.stale = content_rev != self.index_content_rev;
                pane.here = None;
                pane.last_jump = None;
                pane.canvas_focus = graph.roots.first().copied();
                pane.canvas_auto_center = true;
                pane.graph = Some(graph);
                pane.error = None;
                pane.rebuild_rows();
                if reset_sel_to_root {
                    pane.sel = 0;
                } else if let Some(want_path) = preserve_branch {
                    pane.restore_branch_selection(&want_path);
                }
                if in_overlay || pane.view_mode == GraphViewMode::Canvas {
                    pane.rebuild_canvas();
                } else {
                    pane.canvas = None;
                }
                if matches!(job.intent, PendingGraphIntent::Refresh { .. }) {
                    self.toast(Level::Info, "graph refreshed".into());
                }
            }
            Err(e) => {
                if pane.graph.is_some() {
                    // Preserve the previously displayed graph and its pin intact on failure.
                    if e != "cancelled" {
                        self.toast(Level::Warn, format!("graph update failed: {e}"));
                    }
                } else {
                    pane.pinned = false;
                    pane.error = Some(e);
                }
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

    pub(super) fn restore_drawer_after_canvas(&mut self, prior_drawer: bool) {
        self.layout.drawer = prior_drawer || self.drawer.call_graph.pinned;
    }

    pub(super) fn close_graph_canvas(&mut self, state: GraphCanvasState) {
        self.restore_drawer_after_canvas(state.prior_drawer);
        self.focus =
            if state.prior_focus == Focus::Drawer && !self.layout.drawer { Focus::Code } else { state.prior_focus };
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

    /// Jumps to the currently focused node in the 2D canvas. Returns true when a jump
    /// completed synchronously (returns false when deferred for stale revalidation or invalid).
    pub(super) fn graph_jump_canvas(&mut self, tab: Tab, focus_code: bool) -> bool {
        self.graph_jump_canvas_with_overlay(tab, focus_code, None)
    }

    pub(super) fn graph_jump_canvas_with_overlay(
        &mut self,
        tab: Tab,
        focus_code: bool,
        from_overlay: Option<GraphCanvasState>,
    ) -> bool {
        let (target, def_key, expected_focus) = {
            let pane = self.drawer.graph(tab);
            let Some(fid) = pane.canvas_focus else { return false };
            let Some(node) = pane.graph.as_ref().and_then(|g| g.nodes.get(fid)) else { return false };
            if !node.candidates.is_empty() {
                self.toast(Level::Info, "ambiguous node — switch to tree (v) and press o to choose".into());
                return false;
            }
            let Some(t) = node.target.clone() else { return false };
            (t, node.def_key(), Some(fid))
        };
        self.execute_graph_jump(tab, target, def_key, focus_code, expected_focus, from_overlay)
    }

    pub(super) fn graph_recenter_active(&mut self, tab: Tab, full_screen: bool) {
        if tab == Tab::CallGraph && self.guard_pinned_call_graph() {
            return;
        }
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
        if use_canvas {
            if let Some(nid) = self.drawer.graph(tab).canvas_focus {
                self.expand_graph_node(tab, nid);
            }
            return;
        }
        let row = self.drawer.graph(tab).selected().cloned();
        let Some(row) = row else { return };
        match row.kind {
            RowKind::More | RowKind::Ambiguous => {
                if let Some(nid) = row.expand_node {
                    self.expand_graph_node(tab, nid);
                }
            }
            RowKind::Node if tab == Tab::CallGraph => {
                if let Some(nid) = row.expand_node {
                    self.toggle_branch_override(nid, row.depth, row.branch_path);
                }
            }
            _ => {}
        }
    }

    fn toggle_branch_override(&mut self, nid: usize, row_depth: usize, branch_path: Vec<(String, String)>) {
        let (node_key, root_def, graph_depth, is_lsp, has_outgoing) = {
            let pane = &self.drawer.call_graph;
            let Some(g) = &pane.graph else { return };
            let Some(node) = g.nodes.get(nid) else { return };
            let Some(key) = node.branch_key() else { return };
            let root_def = g.roots.first().and_then(|&rid| g.nodes.get(rid)).and_then(|n| n.def_key());
            let has_out = g.edges.iter().any(|e| e.from == nid);
            (key, root_def, g.depth, g.exact_server.is_some(), has_out)
        };
        let Some(GraphRequest::CallGraph {
            name,
            rel_path,
            line,
            col,
            lang,
            symbol_id,
            dir,
            depth,
            expanded,
            mut opts,
        }) = self.drawer.call_graph.request.clone()
        else {
            return;
        };

        // When drilling down from an LSP-backed graph, translate the root to a strict local
        // definition first so the local rebuild cannot silently root on a different file.
        if is_lsp && opts.strict_root.is_none() {
            let Some(local_root) = root_def else {
                return self.toast(
                    Level::Warn,
                    "cannot drill down locally: LSP root has no local workspace definition".into(),
                );
            };
            if entry::confined_workspace_file(&self.root, &local_root.rel_path).is_none() {
                return self.toast(Level::Warn, "cannot drill down locally: LSP root is outside this workspace".into());
            }
            opts.strict_root = Some(local_root);
        }

        match opts.branch_overrides.get(&node_key).copied() {
            Some(_) => {
                opts.branch_overrides.remove(&node_key);
            }
            None => {
                if opts.branch_overrides.len() >= MAX_BRANCH_OVERRIDES {
                    return self.toast(Level::Warn, format!("branch override limit reached ({MAX_BRANCH_OVERRIDES})"));
                }
                // Inside global depth with visible outgoing edges: collapse; otherwise drill down.
                let next_val = !(row_depth < graph_depth && has_outgoing);
                opts.branch_overrides.insert(node_key, next_val);
            }
        }
        let next_expanded =
            if opts.root_expanded || expanded.contains(&0) { HashSet::from([0usize]) } else { HashSet::new() };
        let keep_pin = self.drawer.call_graph.pinned;
        let req = GraphRequest::CallGraph {
            name,
            rel_path,
            line,
            col,
            lang,
            symbol_id: if opts.strict_root.is_some() { None } else { symbol_id },
            dir,
            depth,
            expanded: next_expanded.clone(),
            opts,
        };
        self.start_graph_with_intent(
            Tab::CallGraph,
            req,
            next_expanded,
            PendingGraphIntent::Standard {
                keep_pin,
                preserve_branch: (!branch_path.is_empty()).then_some(branch_path),
            },
            None,
            false,
        );
    }

    pub fn graph_is_canvas_active(&self, tab: Tab, full_screen: bool) -> bool {
        let pane = self.drawer.graph(tab);
        pane.view_mode == GraphViewMode::Canvas
            && (full_screen || pane.drawer_can_show_canvas(self.layout.drawer_height, self.layout.zoom))
    }

    pub(super) fn graph_cycle_dir(&mut self) {
        if let Some(GraphRequest::CallGraph { name, rel_path, line, col, lang, symbol_id, dir, depth, opts, .. }) =
            self.drawer.call_graph.request.clone()
        {
            let next_expanded = if opts.root_expanded { HashSet::from([0usize]) } else { HashSet::new() };
            let keep_pin = self.drawer.call_graph.pinned;
            let preserve_branch =
                self.drawer.call_graph.selected().map(|r| r.branch_path.clone()).filter(|p| !p.is_empty());
            self.start_graph_with_intent(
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
                    expanded: next_expanded.clone(),
                    opts,
                },
                next_expanded,
                PendingGraphIntent::Standard { keep_pin, preserve_branch },
                None,
                false,
            );
        }
    }

    pub(super) fn graph_cycle_uml_detail(&mut self) {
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
            if pane.canvas.is_some() {
                pane.rebuild_canvas();
            }
        }
    }

    pub(super) fn open_selected_graph_row(&mut self, tab: Tab, focus_code: bool) -> bool {
        self.open_selected_graph_row_with_overlay(tab, focus_code, None)
    }

    pub(super) fn open_selected_graph_row_with_overlay(
        &mut self,
        tab: Tab,
        focus_code: bool,
        from_overlay: Option<GraphCanvasState>,
    ) -> bool {
        let (row, def_key) = {
            let pane = self.drawer.graph(tab);
            let Some(row) = pane.selected().cloned() else { return false };
            let def = row.focus_node.and_then(|nid| pane.graph.as_ref()?.nodes.get(nid)).and_then(|n| n.def_key());
            (row, def)
        };
        if matches!(row.kind, RowKind::More | RowKind::Ambiguous) {
            if let Some(nid) = row.expand_node {
                self.expand_graph_node(tab, nid);
            }
            return false;
        }
        let Some(target) = row.target else { return false };
        self.execute_graph_jump(tab, target, def_key, focus_code, None, from_overlay)
    }

    fn execute_graph_jump(
        &mut self,
        tab: Tab,
        target: model::NodeTarget,
        def_key: Option<DefKey>,
        focus_code: bool,
        expected_focus: Option<usize>,
        from_overlay: Option<GraphCanvasState>,
    ) -> bool {
        let stale = tab == Tab::CallGraph && self.drawer.call_graph.stale;
        if stale {
            let req = self.next_req();
            let (owner_token, expected_sel) = {
                let pane = self.drawer.graph_mut(tab);
                pane.jump_req = req;
                (pane.owner_token, pane.sel)
            };
            let root = self.root.clone();
            let rules = self.macro_rules.clone();
            let tx = self.tx.clone();
            self.pool.spawn(move || {
                let result = revalidate_def_target(&root, &target, def_key.as_ref(), &rules);
                let _ = tx.send(AppEvent::GraphJumpValidated {
                    req,
                    tab,
                    owner_token,
                    expected_sel,
                    expected_focus,
                    focus_code,
                    from_overlay,
                    result,
                });
            });
            return false;
        }
        let Some(canon) = entry::confined_workspace_file(&self.root, &target.rel_path) else {
            self.toast(Level::Warn, format!("cannot open {}: file is missing or outside workspace", target.rel_path));
            return false;
        };
        self.apply_verified_graph_jump(tab, &canon, target.line as usize, target.col as usize, focus_code, from_overlay)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn handle_graph_jump_validated(
        &mut self,
        req: u64,
        tab: Tab,
        owner_token: u64,
        expected_sel: usize,
        expected_focus: Option<usize>,
        focus_code: bool,
        from_overlay: Option<GraphCanvasState>,
        result: Result<(PathBuf, usize, usize), String>,
    ) {
        let matches_state = {
            let pane = self.drawer.graph(tab);
            pane.jump_req == req
                && pane.owner_token == owner_token
                && match expected_focus {
                    Some(fid) => pane.canvas_focus == Some(fid),
                    None => pane.sel == expected_sel,
                }
        };
        if !matches_state {
            return;
        }
        match result {
            Ok((canon, line, col)) => {
                self.apply_verified_graph_jump(tab, &canon, line, col, focus_code, from_overlay);
            }
            Err(reason) => {
                self.toast(Level::Warn, format!("{reason} — press R or :graph-refresh"));
            }
        }
        self.dirty = true;
    }

    fn apply_verified_graph_jump(
        &mut self,
        tab: Tab,
        canon: &Path,
        line: usize,
        col: usize,
        focus_code: bool,
        from_overlay: Option<GraphCanvasState>,
    ) -> bool {
        if !self.jump_to(canon, line, col) {
            return false;
        }
        if tab == Tab::CallGraph {
            self.drawer.call_graph.last_jump = self.current_location().map(|l| (l.path, l.line));
        }
        if let Some(st) = from_overlay {
            self.overlay = None;
            self.restore_drawer_after_canvas(st.prior_drawer);
            self.focus = Focus::Code;
        } else if focus_code {
            self.focus = Focus::Code;
        }
        true
    }

    /// Steps through navigable rows of a pinned Call Graph (`]q` / `[q` from code), wrapping
    /// and keeping focus in code.
    pub(super) fn step_graph_row(&mut self, delta: isize) {
        let pane = &mut self.drawer.call_graph;
        let navigable: Vec<usize> = pane
            .rows
            .iter()
            .enumerate()
            .filter(|(_, r)| r.target.is_some() && matches!(r.kind, RowKind::Root | RowKind::Node | RowKind::Cycle))
            .map(|(i, _)| i)
            .collect();
        if navigable.is_empty() {
            return self.toast(Level::Info, "no navigable nodes in the call graph".into());
        }
        let next_idx = if let Some(pos) = navigable.iter().position(|&i| i == pane.sel) {
            let len = navigable.len() as isize;
            navigable[((pos as isize + delta).rem_euclid(len)) as usize]
        } else if delta >= 0 {
            navigable.iter().copied().find(|&i| i > pane.sel).unwrap_or(navigable[0])
        } else {
            navigable.iter().rev().copied().find(|&i| i < pane.sel).unwrap_or(*navigable.last().unwrap())
        };
        pane.sel = next_idx;
        if let Some(fid) = pane.rows[next_idx].focus_node {
            pane.set_canvas_focus(fid);
            pane.canvas_auto_center = true;
        }
        self.layout.drawer = true;
        self.open_selected_graph_row(Tab::CallGraph, false);
        self.dirty = true;
    }

    /// Updates `drawer.call_graph.here` from cached syntax and follows code navigation when
    /// pinned, code-focused, and the enclosing function changed (never queries SQLite).
    pub fn sync_call_graph_here(&mut self) {
        let here_def = self.code_here_def();
        let cur_loc = self.current_location().map(|l| (l.path, l.line));
        let focus_is_code = self.focus == Focus::Code;
        let pane = &mut self.drawer.call_graph;
        let Some(g) = &pane.graph else {
            pane.here = None;
            return;
        };
        let here_nid = here_def.as_ref().and_then(|def| {
            g.nodes.iter().position(|n| {
                !n.external
                    && n.candidates.is_empty()
                    && n.target.as_ref().is_some_and(|t| t.rel_path == def.rel_path && t.line == def.line)
                    && n.name == def.name
            })
        });
        let prev_here = pane.here;
        pane.here = here_nid;
        if pane.pinned && focus_is_code && here_nid.is_some() && here_nid != prev_here {
            if pane.last_jump.is_some() && pane.last_jump == cur_loc {
                // Consume the graph-originated jump suppression once so subsequent code moves track.
                pane.last_jump = None;
                return;
            }
            if pane.selected().and_then(|r| r.focus_node) != here_nid
                && let Some(row_idx) = pane.rows.iter().position(|r| r.focus_node == here_nid)
            {
                pane.sel = row_idx;
                if let Some(nid) = here_nid {
                    pane.set_canvas_focus(nid);
                    pane.canvas_auto_center = true;
                }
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
        let (next_req, next_expanded, keep_pin, preserve_branch) = {
            let pane = self.drawer.graph(tab);
            let mut next_exp = pane.expanded.clone();
            next_exp.insert(nid);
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
            let branch = pane.selected().map(|r| r.branch_path.clone()).filter(|p| !p.is_empty());
            (req, next_exp, tab == Tab::CallGraph && pane.pinned, branch)
        };
        if let Some(req) = next_req {
            self.start_graph_with_intent(
                tab,
                req,
                next_expanded,
                PendingGraphIntent::Standard { keep_pin, preserve_branch },
                None,
                false,
            );
        }
    }

    fn recenter_graph_node(&mut self, tab: Tab, nid: usize) {
        if tab == Tab::CallGraph && self.guard_pinned_call_graph() {
            return;
        }
        let node = match self.drawer.graph(tab).graph.as_ref().and_then(|g| g.nodes.get(nid)) {
            Some(n) if !n.external && n.candidates.is_empty() => n.clone(),
            _ => return self.toast(Level::Info, "select a resolved symbol to re-center".into()),
        };
        let Some(target) = node.target.clone() else { return };
        let req = match tab {
            Tab::CallGraph => {
                let (dir, depth, hide_noise) = match &self.drawer.call_graph.request {
                    Some(GraphRequest::CallGraph { dir, depth, opts, .. }) => (*dir, *depth, opts.hide_noise),
                    _ => (CallDir::Both, DEFAULT_DEPTH, false),
                };
                GraphRequest::CallGraph {
                    name: node.name.clone(),
                    rel_path: target.rel_path,
                    line: target.line,
                    col: target.col,
                    lang: node.lang,
                    symbol_id: node.symbol_id,
                    dir,
                    depth,
                    expanded: HashSet::new(),
                    opts: CallOpts { hide_noise, ..CallOpts::default() },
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
        self.start_graph_with_intent(
            tab,
            req,
            HashSet::new(),
            PendingGraphIntent::Standard { keep_pin: false, preserve_branch: None },
            None,
            false,
        );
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
                    self.graph_jump_canvas_with_overlay(tab, true, Some(state));
                } else {
                    self.open_selected_graph_row_with_overlay(tab, true, Some(state));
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
            }
            (KeyCode::Char('k') | KeyCode::Up, false) => {
                let p = self.drawer.graph_mut(tab);
                p.sel = p.sel.saturating_sub(1);
            }
            (KeyCode::Char('g'), false) if !in_canvas => self.drawer.graph_mut(tab).sel = 0,
            (KeyCode::Char('G'), false) if !in_canvas => {
                let n = self.drawer.graph(tab).rows.len();
                self.drawer.graph_mut(tab).sel = n.saturating_sub(1);
            }
            (KeyCode::Char('d'), false) if tab == Tab::CallGraph => self.graph_cycle_dir(),
            (KeyCode::Char('n'), false) if tab == Tab::CallGraph => self.toggle_graph_noise(),
            (KeyCode::Char('R'), false) => self.refresh_graph(tab),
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
            (KeyCode::Char('s'), false) if tab == Tab::CallGraph && in_canvas => {
                self.graph_jump_canvas(tab, false);
            }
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
            (KeyCode::Enter, false) => {
                self.open_selected_graph_row(tab, true);
            }
            (KeyCode::Char('s'), false) if tab == Tab::CallGraph => {
                self.open_selected_graph_row(tab, false);
            }
            (KeyCode::Char('p'), false) if tab == Tab::CallGraph => self.toggle_graph_pin(),
            (KeyCode::Char('n'), false) if tab == Tab::CallGraph => self.toggle_graph_noise(),
            (KeyCode::Char('R'), false) => self.refresh_graph(tab),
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
                self.close_drawer(true);
            }
            _ => return false,
        }
        self.dirty = true;
        true
    }

    fn adjust_graph_depth(&mut self, tab: Tab, delta: isize) {
        let Some(mut req) = self.drawer.graph(tab).request.clone() else { return };
        let keep_root_expanded = match &req {
            GraphRequest::CallGraph { opts, .. } => opts.root_expanded,
            _ => false,
        };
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
        let next_expanded = if keep_root_expanded {
            expanded_ref.insert(0);
            HashSet::from([0usize])
        } else {
            HashSet::new()
        };
        let keep_pin = tab == Tab::CallGraph && self.drawer.call_graph.pinned;
        let preserve_branch =
            self.drawer.graph(tab).selected().map(|r| r.branch_path.clone()).filter(|p| !p.is_empty());
        self.start_graph_with_intent(
            tab,
            req,
            next_expanded,
            PendingGraphIntent::Standard { keep_pin, preserve_branch },
            None,
            false,
        );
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

    pub(super) fn confirm_export_key(&mut self, key: KeyEvent) {
        let Some(Overlay::ConfirmExport(pending)) = &self.overlay else { return };
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                let p = pending.clone();
                self.overlay = p.prior_canvas.map(Overlay::GraphCanvas);
                match export::write_export_file(&p.dest, &p.content, p.force) {
                    Ok(()) => {
                        self.toast(Level::Info, format!("wrote {} diagram to {}", p.format_label, p.dest.display()))
                    }
                    Err(e) => self.toast(Level::Error, format!("export-graph: {e}")),
                }
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc | KeyCode::Char('q') => {
                let prior = pending.prior_canvas;
                self.overlay = prior.map(Overlay::GraphCanvas);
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

fn revalidate_def_target(
    root: &Path,
    target: &model::NodeTarget,
    def_key: Option<&DefKey>,
    macro_rules: &[crate::model::MacroRule],
) -> Result<(PathBuf, usize, usize), String> {
    let Some(canon) = entry::confined_workspace_file(root, &target.rel_path) else {
        return Err(format!("{} no longer exists in workspace", target.rel_path));
    };
    let (bytes, _) = read_regular_text(&canon, MAX_PARSE_BYTES as u64)
        .map_err(|e| format!("cannot read {}: {e}", target.rel_path))?
        .ok_or_else(|| format!("{} is binary or too large to verify", target.rel_path))?;
    let Some(def) = def_key else {
        let line_count = bytes.split(|&b| b == b'\n').count();
        if (target.line as usize) < line_count {
            return Ok((canon, target.line as usize, target.col as usize));
        }
        return Err(format!("{}:{} no longer exists", target.rel_path, target.line + 1));
    };
    let extracted = if def.lang == LanguageId::Assembly {
        asm::scan(&String::from_utf8_lossy(&bytes))
    } else if def.lang.has_tree_sitter() {
        let Some(tree) = languages::parse(def.lang, &bytes) else {
            return Err(format!("could not parse {} to verify '{}'", def.rel_path, def.name));
        };
        extract::extract(def.lang, &tree, &bytes, &extract::ExtractOptions { macro_rules })
    } else {
        return Err(format!("cannot verify '{}' in unsupported file {}", def.name, def.rel_path));
    };
    let matched = extracted.symbols.iter().any(|s| {
        !s.is_declaration
            && s.name == def.name
            && s.qualified_name == def.qualified_name
            && s.kind == def.kind
            && s.line == def.line
            && s.col == def.col
    });
    if matched {
        Ok((canon, def.line as usize, def.col as usize))
    } else {
        Err(format!("'{}' at {}:{} moved or disappeared", def.name, def.rel_path, def.line + 1))
    }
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
    if let (GraphRequest::CallGraph { lang, dir, depth, expanded, rel_path, line, col, opts, .. }, Some(client)) =
        (request, lsp_client)
        && !opts.requires_local()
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
