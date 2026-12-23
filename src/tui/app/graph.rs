use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::{
    App, AppEvent, CallSitePickerCtx, Focus, Level, Overlay, PickItem, Picker, PickerKind, Prompt, PromptKind, Tab,
};
use crate::entry::{self, DefKey};
use crate::graph::export::{self, EntryExportScope, ExportFormat};
use crate::graph::layout::CanvasLayout;
use crate::graph::model::{
    self, CallDir, CallOpts, DEFAULT_DEPTH, EntryKey, Graph, GraphEdgeKind, GraphKind, GraphRequest, GraphRow,
    MAX_BRANCH_OVERRIDES, MAX_DEPTH, MIN_DEPTH, RowKind, UmlDetail,
};
use crate::model::{EdgeKind, LanguageId};
use crate::nav::buffer::{MAX_PARSE_BYTES, read_regular_text};
use crate::syntax::{asm, extract, languages};
use crate::text;
use crate::tui::render::clip;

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
    /// When `preserve_live_pin` is true (in-place adjustments), commits keep the live `pane.pinned`
    /// state rather than clobbering concurrent `p` toggles; when false (`gc`, `f`), commits
    /// enforce unpinned.
    Standard { preserve_live_pin: bool, preserve_branch: Option<Vec<(String, String)>> },
    /// Explicit Startup Flow (`Ctrl-g` / `:entry-flow`): pins the Call Graph tab on commit.
    StartupFlow,
    /// Explicit Entry Path (`gp` / `:entry-path`).
    EntryPath,
    /// Explicit `:graph-refresh` (`R`): rebuilds saved request while preserving live `pane.pinned`.
    Refresh {
        preserve_branch: Option<Vec<(String, String)>>,
        preserve_route_keys: Option<Vec<DefKey>>,
        preserve_node_key: Option<DefKey>,
    },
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
    /// Custom status text while busy (e.g. `"Waiting for index…"` or `"Finding routes…"`).
    pub busy_label: Option<&'static str>,
    pub req: u64,
    pub error: Option<String>,
    pub request: Option<GraphRequest>,
    pub expanded: HashSet<usize>,
    /// Active route index (`0..routes.len()`) when `graph.kind == GraphKind::EntryPath`.
    pub active_route: usize,
    /// Per-`(route_idx, hop_idx)` call-site selection chosen by the user (cleared when results change).
    pub chosen_sites: HashMap<(usize, usize), usize>,
    /// Mapping from projected single-route canvas node IDs (`0..len`) back to `graph.nodes` IDs.
    pub projected_nodes: Vec<usize>,
    /// True when the Call Graph tab is pinned in the bottom drawer (session-only).
    pub pinned: bool,
    /// True when external edits or index updates occurred since this graph was built.
    pub stale: bool,
    /// Content revision at which `graph` was built.
    pub built_rev: u64,
    /// Monotonic generation incremented ONLY when `graph` commits in `handle_graph_loaded`.
    pub graph_gen: u64,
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

    pub fn is_entry_path(&self) -> bool {
        self.graph.as_ref().is_some_and(|g| g.kind == GraphKind::EntryPath)
    }

    pub fn entry_route_count(&self) -> usize {
        self.graph.as_ref().and_then(|g| g.entry_paths.as_ref()).map_or(0, |ep| ep.routes.len())
    }

    /// Maps the currently focused 2D canvas node ID to its original `graph.nodes` ID.
    pub fn original_node_id(&self, canvas_nid: usize) -> Option<usize> {
        if self.is_entry_path() { self.projected_nodes.get(canvas_nid).copied() } else { Some(canvas_nid) }
    }

    /// Maps an original `graph.nodes` ID to its projected canvas node ID on the active route.
    pub fn canvas_node_for_original(&self, orig_nid: usize) -> Option<usize> {
        if self.is_entry_path() { self.projected_nodes.iter().position(|&id| id == orig_nid) } else { Some(orig_nid) }
    }

    /// Returns the `(route_idx, hop_idx)` currently highlighted in Tree or Canvas for Entry Path.
    pub fn active_entry_hop(&self, in_canvas: bool) -> Option<(usize, usize)> {
        let ep = self.graph.as_ref()?.entry_paths.as_ref()?;
        if ep.routes.is_empty() {
            return None;
        }
        if in_canvas {
            let r = self.active_route.min(ep.routes.len() - 1);
            let step = self.canvas_focus?;
            if step == 0 {
                return None;
            }
            let h = step - 1;
            ep.routes.get(r)?.hops.get(h)?;
            Some((r, h))
        } else {
            let row = self.selected()?;
            Some((row.route_idx?, row.hop_idx?))
        }
    }

    /// Returns true if the active Entry Path hop has more than one recorded call site.
    pub fn active_entry_hop_has_multiple_sites(&self, in_canvas: bool) -> bool {
        let Some((r, h)) = self.active_entry_hop(in_canvas) else { return false };
        self.graph
            .as_ref()
            .and_then(|g| g.entry_paths.as_ref())
            .and_then(|ep| ep.routes.get(r))
            .and_then(|rt| rt.hops.get(h))
            .is_some_and(|hop| hop.sites.len() > 1)
    }

    /// Synchronizes `active_route` and `canvas_focus` from the selected tree row in Entry Path
    /// (rebuilding the single-route canvas if currently allocated). Never jumps code.
    pub fn sync_active_route_from_tree_sel(&mut self) {
        if !self.is_entry_path() {
            return;
        }
        let Some(row) = self.rows.get(self.sel) else { return };
        let Some(r_idx) = row.route_idx else { return };
        let step_idx = match row.hop_idx {
            Some(h) => h + 1,
            None => 0,
        };
        let route_changed = r_idx != self.active_route;
        let focus_changed = self.canvas_focus != Some(step_idx);
        self.active_route = r_idx;
        self.canvas_focus = Some(step_idx);
        if route_changed {
            if self.canvas.is_some() {
                self.rebuild_canvas();
                self.canvas_auto_center = true;
            } else {
                self.projected_nodes.clear();
            }
        } else if focus_changed {
            self.canvas = None;
            self.canvas_auto_center = true;
        }
    }

    /// Synchronizes the tree row `sel` to match `(active_route, canvas_focus)` in Entry Path.
    pub fn sync_tree_sel_from_canvas(&mut self) {
        if !self.is_entry_path() {
            return;
        }
        let want_hop = self.canvas_focus.and_then(|s| s.checked_sub(1));
        if let Some(pos) = self.rows.iter().position(|r| {
            r.route_idx == Some(self.active_route)
                && match want_hop {
                    Some(h) => r.hop_idx == Some(h),
                    None => r.kind == RowKind::Root,
                }
        }) {
            self.sel = pos;
            self.tree_top = None;
        }
    }

    pub fn rebuild_rows(&mut self) {
        self.rows = match &self.graph {
            Some(g) => g.to_tree_rows_with_sites(&self.expanded, &self.chosen_sites),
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
            self.projected_nodes.clear();
            return;
        };
        if g.kind == GraphKind::EntryPath {
            let route_cnt = g.entry_paths.as_ref().map_or(0, |ep| ep.routes.len());
            if route_cnt > 0 {
                self.active_route = self.active_route.min(route_cnt - 1);
            } else {
                self.active_route = 0;
            }
            let Some((proj, orig_ids)) = g.project_entry_route(self.active_route, &self.chosen_sites) else {
                self.canvas = None;
                self.canvas_focus = None;
                self.projected_nodes.clear();
                return;
            };
            self.projected_nodes = orig_ids;
            let focus = self.canvas_focus.filter(|&id| id < proj.nodes.len()).or(Some(0));
            self.canvas_focus = focus;
            let lay = CanvasLayout::build(&proj, &HashSet::new(), focus);
            if let Some(fid) = focus
                && lay.box_for(fid).is_none()
            {
                self.canvas_focus = lay.boxes.first().map(|b| b.node_id);
            }
            self.canvas = Some(lay);
            self.clamp_pan();
            return;
        }
        self.projected_nodes.clear();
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
            self.sync_tree_sel_from_canvas();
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
        pane.busy_label = None;
        pane.jump_req = pane.jump_req.wrapping_add(1);
        self.entries.pending_flow = None;
        self.entries.pending_path = None;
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
            PendingGraphIntent::Standard { preserve_live_pin: false, preserve_branch: None },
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

    /// Starts the single bounded reverse Entry Path worker job on `App::pool`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn start_entry_path_job(
        &mut self,
        strict_target: Option<DefKey>,
        rel_path: String,
        line: u32,
        lang: LanguageId,
        entries: Vec<EntryKey>,
        is_refresh: bool,
        preserve_route_keys: Option<Vec<DefKey>>,
        preserve_node_key: Option<DefKey>,
        existing_owner: Option<u64>,
        open_and_focus: bool,
    ) {
        let req = GraphRequest::EntryPath { strict_target, rel_path, line, lang, entries };
        let intent = if is_refresh {
            PendingGraphIntent::Refresh { preserve_branch: None, preserve_route_keys, preserve_node_key }
        } else {
            PendingGraphIntent::EntryPath
        };
        self.drawer.call_graph.busy_label = Some("Finding routes…");
        self.start_graph_with_intent(Tab::CallGraph, req, HashSet::new(), intent, existing_owner, open_and_focus);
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
            let should_cancel = self.drawer.call_graph.pending.as_ref().is_some_and(|p| {
                matches!(
                    p.intent,
                    PendingGraphIntent::Standard { preserve_live_pin: false, .. } | PendingGraphIntent::EntryPath
                )
            }) || self.entries.pending_path.as_ref().is_some_and(|pp| !pp.is_refresh);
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
    /// strict root, and branch overrides). Disabled on Entry Path.
    pub(super) fn toggle_graph_noise(&mut self) {
        if self.drawer.call_graph.is_entry_path() {
            return self.toast(Level::Info, "utility noise filter does not apply to Entry Path".into());
        }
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
            PendingGraphIntent::Standard { preserve_live_pin: true, preserve_branch },
            None,
            false,
        );
    }

    /// Resolves the target graph tab for `:graph-refresh` strictly to `Tab::CallGraph` or
    /// `Tab::Uml` (never aliasing a non-graph drawer tab such as References/Grep/Commit).
    pub(super) fn refresh_active_graph(&mut self) {
        let overlay_tab = match self.overlay {
            Some(Overlay::GraphCanvas(st)) => Some(st.tab),
            _ => None,
        };
        let target = overlay_tab
            .filter(|&t| matches!(t, Tab::CallGraph | Tab::Uml) && self.drawer.graph(t).request.is_some())
            .or_else(|| match self.drawer.active() {
                Tab::CallGraph if self.drawer.call_graph.request.is_some() => Some(Tab::CallGraph),
                Tab::Uml if self.drawer.uml.request.is_some() => Some(Tab::Uml),
                _ => self
                    .drawer
                    .last_graph_tab
                    .filter(|&t| matches!(t, Tab::CallGraph | Tab::Uml) && self.drawer.graph(t).request.is_some())
                    .or_else(|| self.drawer.call_graph.request.is_some().then_some(Tab::CallGraph))
                    .or_else(|| self.drawer.uml.request.is_some().then_some(Tab::Uml)),
            });
        match target {
            Some(tab) => self.refresh_graph(tab),
            None => self.toast(Level::Info, "no graph to refresh".into()),
        }
    }

    /// Rebuilds the currently displayed graph using its saved request and options (`:graph-refresh` / `R`).
    /// Allowed while pinned; never substitutes the current cursor position.
    pub(super) fn refresh_graph(&mut self, tab: Tab) {
        if !matches!(tab, Tab::CallGraph | Tab::Uml) {
            return self.refresh_active_graph();
        }
        let Some(req) = self.drawer.graph(tab).request.clone() else {
            return self.toast(Level::Info, "no graph to refresh".into());
        };
        if let GraphRequest::EntryPath { strict_target, rel_path, line, lang, .. } = req {
            let (preserve_route_keys, preserve_node_key) = self.capture_entry_path_selection();
            // Prefer the resolved target's `DefKey` from the existing graph if `strict_target` was None.
            let resolved_target = strict_target.or_else(|| {
                self.drawer
                    .call_graph
                    .graph
                    .as_ref()
                    .and_then(|g| g.entry_paths.as_ref().and_then(|ep| g.nodes.get(ep.target_node)))
                    .and_then(|n| n.def_key())
            });
            self.queue_entry_path_refresh(
                resolved_target,
                rel_path,
                line,
                lang,
                preserve_route_keys,
                preserve_node_key,
            );
            return;
        }
        let expanded = self.drawer.graph(tab).expanded.clone();
        let preserve_branch =
            self.drawer.graph(tab).selected().map(|r| r.branch_path.clone()).filter(|p| !p.is_empty());
        self.start_graph_with_intent(
            tab,
            req,
            expanded,
            PendingGraphIntent::Refresh { preserve_branch, preserve_route_keys: None, preserve_node_key: None },
            None,
            false,
        );
    }

    /// Captures the active Entry Path route's definition sequence and selected node identity
    /// for stable restoration across refresh or route switching.
    fn capture_entry_path_selection(&self) -> (Option<Vec<DefKey>>, Option<DefKey>) {
        let pane = &self.drawer.call_graph;
        let Some(g) = &pane.graph else { return (None, None) };
        let Some(ep) = &g.entry_paths else { return (None, None) };
        let route_keys = ep.routes.get(pane.active_route).map(|r| {
            r.node_ids.iter().filter_map(|&nid| g.nodes.get(nid).and_then(|n| n.def_key())).collect::<Vec<_>>()
        });
        let in_canvas = self.graph_is_canvas_active(
            Tab::CallGraph,
            matches!(self.overlay, Some(Overlay::GraphCanvas(s)) if s.tab == Tab::CallGraph),
        );
        let node_key = if in_canvas {
            pane.canvas_focus
                .and_then(|cid| pane.original_node_id(cid))
                .and_then(|nid| g.nodes.get(nid))
                .and_then(|n| n.def_key())
        } else {
            pane.selected().and_then(|r| r.focus_node).and_then(|nid| g.nodes.get(nid)).and_then(|n| n.def_key())
        };
        (route_keys, node_key)
    }

    /// Switches the active Entry Path route by `delta` (`-1` for `,`, `+1` for `.` or clickable arrows).
    /// Preserves the same definition if present on the new route, otherwise highlights the new head.
    /// Never jumps the code pane.
    pub(super) fn select_entry_route(&mut self, delta: isize) {
        let pane = &mut self.drawer.call_graph;
        let Some(g) = &pane.graph else { return };
        let Some(ep) = &g.entry_paths else { return };
        let total = ep.routes.len();
        if total <= 1 {
            return;
        }
        let in_overlay = matches!(self.overlay, Some(Overlay::GraphCanvas(s)) if s.tab == Tab::CallGraph);
        let in_canvas = pane.view_mode == GraphViewMode::Canvas
            && (in_overlay || pane.drawer_can_show_canvas(self.layout.drawer_height, self.layout.zoom));
        let prev_def = if in_canvas {
            pane.canvas_focus
                .and_then(|cid| pane.original_node_id(cid))
                .and_then(|nid| g.nodes.get(nid))
                .and_then(|n| n.def_key())
        } else {
            pane.selected().and_then(|r| r.focus_node).and_then(|nid| g.nodes.get(nid)).and_then(|n| n.def_key())
        };
        let next = ((pane.active_route as isize + delta).rem_euclid(total as isize)) as usize;
        pane.active_route = next;
        let new_route = &ep.routes[next];
        let matched_step = prev_def.as_ref().and_then(|want| {
            new_route.node_ids.iter().position(|&nid| g.nodes.get(nid).and_then(|n| n.def_key()).as_ref() == Some(want))
        });
        let step_idx = matched_step.unwrap_or(0);
        pane.canvas_focus = Some(step_idx);
        pane.sync_tree_sel_from_canvas();
        if in_overlay || pane.view_mode == GraphViewMode::Canvas {
            pane.rebuild_canvas();
            pane.canvas_auto_center = true;
        } else {
            pane.canvas = None;
        }
        self.dirty = true;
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
        self.start_graph_with_intent(
            tab,
            request,
            expanded,
            PendingGraphIntent::Standard { preserve_live_pin: false, preserve_branch: None },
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
            self.entries.pending_path = None;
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
        pane.busy_label = match &request {
            GraphRequest::EntryPath { .. } => Some("Finding routes…"),
            _ => None,
        };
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
            | GraphRequest::UmlFile { lang, .. }
            | GraphRequest::EntryPath { lang, .. } => *lang,
        };
        let lsp_client =
            if matches!(request, GraphRequest::EntryPath { .. }) { None } else { self.lsp.ready_client(req_lang) };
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
        pane.busy_label = None;
        pane.cancel = None;

        // Re-check pin policy before committing: never let a non-StartupFlow, non-Refresh
        // unpinned replacement overwrite a graph that was pinned while this job ran.
        if tab == Tab::CallGraph
            && pane.pinned
            && matches!(
                job.intent,
                PendingGraphIntent::Standard { preserve_live_pin: false, .. } | PendingGraphIntent::EntryPath
            )
        {
            return;
        }

        match result {
            Ok(graph) => {
                let is_entry_path = graph.kind == GraphKind::EntryPath;
                let (new_pin, preserve_branch, preserve_route, preserve_node, reset_sel_to_root) = match &job.intent {
                    PendingGraphIntent::StartupFlow => (true, None, None, None, true),
                    PendingGraphIntent::EntryPath => (false, None, None, None, true),
                    PendingGraphIntent::Standard { preserve_live_pin, preserve_branch } => (
                        *preserve_live_pin && tab == Tab::CallGraph && pane.pinned,
                        preserve_branch.clone(),
                        None,
                        None,
                        false,
                    ),
                    PendingGraphIntent::Refresh { preserve_branch, preserve_route_keys, preserve_node_key } => (
                        tab == Tab::CallGraph && pane.pinned,
                        preserve_branch.clone(),
                        preserve_route_keys.clone(),
                        preserve_node_key.clone(),
                        false,
                    ),
                };
                // Save strict resolved target onto `EntryPath` request so subsequent `:graph-refresh`
                // always rebuilds the exact same target even when initial launch lacked cached syntax.
                let mut saved_req = job.request;
                if let GraphRequest::EntryPath { strict_target, .. } = &mut saved_req
                    && strict_target.is_none()
                    && let Some(def) = graph
                        .entry_paths
                        .as_ref()
                        .and_then(|ep| graph.nodes.get(ep.target_node))
                        .and_then(|n| n.def_key())
                {
                    *strict_target = Some(def);
                }
                pane.request = Some(saved_req);
                pane.expanded = job.expanded;
                pane.pinned = new_pin;
                pane.built_rev = content_rev;
                pane.graph_gen = pane.graph_gen.wrapping_add(1);
                pane.jump_req = pane.jump_req.wrapping_add(1);
                pane.stale = content_rev != self.index_content_rev;
                pane.here = None;
                pane.last_jump = None;
                // Always clear per-hop site selections whenever the underlying graph changes.
                pane.chosen_sites.clear();
                pane.projected_nodes.clear();

                let mut route_disappeared = false;
                if is_entry_path {
                    let routes = graph.entry_paths.as_ref().map(|ep| ep.routes.as_slice()).unwrap_or(&[]);
                    let next_route = if let Some(want_route) = &preserve_route
                        && !want_route.is_empty()
                    {
                        let exact = routes.iter().position(|r| {
                            let keys: Vec<DefKey> = r
                                .node_ids
                                .iter()
                                .filter_map(|&nid| graph.nodes.get(nid).and_then(|n| n.def_key()))
                                .collect();
                            keys == *want_route
                        });
                        let by_head = exact.or_else(|| {
                            let head = want_route.first()?;
                            routes.iter().position(|r| {
                                r.node_ids
                                    .first()
                                    .and_then(|&nid| graph.nodes.get(nid))
                                    .and_then(|n| n.def_key())
                                    .as_ref()
                                    == Some(head)
                            })
                        });
                        if exact.is_none() {
                            route_disappeared = true;
                        }
                        by_head.unwrap_or(0)
                    } else {
                        0
                    };
                    pane.active_route = if routes.is_empty() { 0 } else { next_route.min(routes.len() - 1) };
                    let step_idx = if let Some(want_node) = &preserve_node
                        && let Some(r) = routes.get(pane.active_route)
                    {
                        r.node_ids
                            .iter()
                            .position(|&nid| graph.nodes.get(nid).and_then(|n| n.def_key()).as_ref() == Some(want_node))
                            .unwrap_or(0)
                    } else {
                        0
                    };
                    pane.canvas_focus = Some(step_idx);
                    pane.canvas_auto_center = true;
                    pane.graph = Some(graph);
                    pane.error = None;
                    pane.rebuild_rows();
                    pane.sync_tree_sel_from_canvas();
                    if pane.rows.get(pane.sel).is_some_and(|r| r.kind == RowKind::Section)
                        && let Some(root_pos) = pane.rows.iter().position(|r| r.kind == RowKind::Root)
                    {
                        pane.sel = root_pos;
                    }
                } else {
                    pane.active_route = 0;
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
                }

                if in_overlay || pane.view_mode == GraphViewMode::Canvas {
                    pane.rebuild_canvas();
                } else {
                    pane.canvas = None;
                }
                if matches!(job.intent, PendingGraphIntent::Refresh { .. }) {
                    let msg = if route_disappeared {
                        "graph refreshed — previous route changed"
                    } else {
                        "graph refreshed"
                    };
                    self.toast(Level::Info, msg.into());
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
            if self.is_markdown_preview() {
                return self.toast(Level::Info, "switch to raw view (Space M) for this action".into());
            }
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
        let pane = self.drawer.graph_mut(state.tab);
        pane.jump_req = pane.jump_req.wrapping_add(1);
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
        let is_entry = tab == Tab::CallGraph && self.drawer.call_graph.is_entry_path();
        if is_entry {
            let (target, validation, expected_focus, expected_site) = {
                let pane = &self.drawer.call_graph;
                let Some(fid) = pane.canvas_focus else { return false };
                let Some(g) = &pane.graph else { return false };
                let Some(ep) = &g.entry_paths else { return false };
                if ep.routes.is_empty() {
                    let Some(node) = g.nodes.get(ep.target_node) else { return false };
                    let Some(t) = node.target.clone() else { return false };
                    (t, JumpValidationKind::Definition(node.def_key()), Some(fid), None)
                } else {
                    let r_idx = pane.active_route.min(ep.routes.len() - 1);
                    let route = &ep.routes[r_idx];
                    if fid == 0 {
                        let Some(&head_nid) = route.node_ids.first() else { return false };
                        let Some(head) = g.nodes.get(head_nid) else { return false };
                        let Some(t) = head.target.clone() else { return false };
                        let val = entry_head_validation(g, route, head);
                        (t, val, Some(fid), None)
                    } else {
                        let h_idx = fid - 1;
                        let Some(hop) = route.hops.get(h_idx) else { return false };
                        let site_idx = pane.chosen_sites.get(&(r_idx, h_idx)).copied().unwrap_or(0);
                        let Some(site) = hop.active_site(Some(site_idx)) else { return false };
                        let target = model::NodeTarget {
                            rel_path: site.rel_path.clone(),
                            line: site.line,
                            col: site.col,
                            symbol_id: None,
                        };
                        let val = entry_hop_validation(g, hop, site);
                        (target, val, Some(fid), Some((r_idx, h_idx, site_idx)))
                    }
                }
            };
            return self.execute_graph_jump(
                tab,
                target,
                validation,
                focus_code,
                expected_focus,
                expected_site,
                from_overlay,
            );
        }
        let (target, validation, expected_focus) = {
            let pane = self.drawer.graph(tab);
            let Some(fid) = pane.canvas_focus else { return false };
            let Some(g) = &pane.graph else { return false };
            let Some(node) = g.nodes.get(fid) else { return false };
            if !node.candidates.is_empty() {
                self.toast(Level::Info, "ambiguous node — switch to tree (v) and press o to choose".into());
                return false;
            }
            let Some(t) = node.target.clone() else { return false };
            (t, node_def_validation(g, node), Some(fid))
        };
        self.execute_graph_jump(tab, target, validation, focus_code, expected_focus, None, from_overlay)
    }

    pub(super) fn graph_recenter_active(&mut self, tab: Tab, full_screen: bool) {
        if tab == Tab::CallGraph && self.guard_pinned_call_graph() {
            return;
        }
        let use_canvas = self.graph_is_canvas_active(tab, full_screen);
        if tab == Tab::CallGraph && self.drawer.call_graph.is_entry_path() {
            // In Entry Path, unpinned `f` may start an ordinary call graph ONLY on a verified,
            // non-ambiguous definition; never silently guess on an ambiguous hop or top-level call.
            let check = {
                let pane = &self.drawer.call_graph;
                let Some(g) = &pane.graph else { return };
                let Some(ep) = &g.entry_paths else { return };
                if use_canvas {
                    let Some(fid) = pane.canvas_focus else { return };
                    let orig_nid = pane.original_node_id(fid);
                    let ambig = ep
                        .routes
                        .get(pane.active_route)
                        .and_then(|r| fid.checked_sub(1).and_then(|h| r.hops.get(h)))
                        .is_some_and(|hop| {
                            let chosen = pane.chosen_sites.get(&(pane.active_route, fid - 1)).copied();
                            hop.active_site(chosen).is_some_and(|s| s.ambiguous)
                        });
                    (orig_nid, ambig)
                } else {
                    let Some(row) = pane.selected() else { return };
                    (row.focus_node, row.ambiguous_hop)
                }
            };
            if check.1 {
                return self.toast(
                    Level::Warn,
                    "ambiguous hop — open the call site or choose an unambiguous site before re-centering".into(),
                );
            }
            let Some(nid) = check.0 else {
                return self.toast(Level::Info, "select a resolved function to re-center".into());
            };
            self.recenter_graph_node(tab, nid);
            return;
        }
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
        if tab == Tab::CallGraph && self.drawer.call_graph.is_entry_path() {
            let prior_canvas = match self.overlay {
                Some(Overlay::GraphCanvas(st)) => Some(st),
                _ => None,
            };
            if let Some((r_idx, h_idx)) = self.drawer.call_graph.active_entry_hop(use_canvas) {
                self.open_call_site_chooser(r_idx, h_idx, prior_canvas);
            } else {
                self.toast(Level::Info, "select a call hop with multiple sites to choose a call site".into());
            }
            return;
        }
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

    /// Opens the Call-Site Chooser (`PickerKind::CallSites`) for `(route_idx, hop_idx)` when
    /// the hop has multiple call sites (works from drawer tree, drawer canvas, and `Space G`).
    pub(super) fn open_call_site_chooser(
        &mut self,
        route_idx: usize,
        hop_idx: usize,
        prior_canvas: Option<GraphCanvasState>,
    ) {
        let (title, items, active_site, owner_token, graph_req, graph_gen) = {
            let pane = &self.drawer.call_graph;
            let Some(g) = &pane.graph else { return };
            let Some(ep) = &g.entry_paths else { return };
            let Some(route) = ep.routes.get(route_idx) else { return };
            let Some(hop) = route.hops.get(hop_idx) else { return };
            if hop.sites.len() <= 1 {
                self.toast(Level::Info, "this hop has a single call site".into());
                return;
            }
            let caller_name = g.nodes.get(hop.caller_node).map(|n| n.name.as_str()).unwrap_or("?");
            let callee_name = g.nodes.get(hop.callee_node).map(|n| n.name.as_str()).unwrap_or("?");
            let plus = if hop.sites_truncated { "+" } else { "" };
            let title = format!(
                "Call sites: {} → {} ({}{plus})",
                clip(&text::sanitize_inline(caller_name), 36),
                clip(&text::sanitize_inline(callee_name), 36),
                hop.sites.len()
            );
            let chosen = pane.chosen_sites.get(&(route_idx, hop_idx)).copied().unwrap_or(0);
            let items: Vec<PickItem> = hop
                .sites
                .iter()
                .enumerate()
                .map(|(si, site)| {
                    let loc = format!(
                        "{}:{}:{}",
                        text::sanitize_inline(&site.rel_path),
                        u64::from(site.line) + 1,
                        u64::from(site.col) + 1
                    );
                    let mut parts = vec![site.edge_kind.label().to_string()];
                    if let Some(q) = &site.qualifier {
                        parts.push(format!("via {}", text::sanitize_inline(q)));
                    }
                    if site.ambiguous {
                        parts.push("⚠ ambiguous".into());
                    }
                    if si == chosen {
                        parts.push("active".into());
                    }
                    PickItem {
                        label: loc,
                        detail: parts.join(" · "),
                        path: entry::confined_workspace_file(&self.root, &site.rel_path),
                        pos: Some((site.line as usize, site.col as usize)),
                        theme: None,
                        link_dest: None,
                        entry_idx: None,
                        site_idx: Some(si),
                        matches: Vec::new(),
                    }
                })
                .collect();
            (title, items, chosen.min(hop.sites.len().saturating_sub(1)), pane.owner_token, pane.req, pane.graph_gen)
        };
        let ctx = CallSitePickerCtx {
            owner_token,
            graph_req,
            graph_gen,
            route_idx,
            hop_idx,
            prior_canvas,
            prior_focus: self.focus,
        };
        self.overlay = Some(Overlay::Picker(Picker {
            kind: PickerKind::CallSites,
            title,
            input: String::new(),
            all: items.clone(),
            items,
            sel: active_site,
            view_top: None,
            req: 0,
            busy: false,
            preview_scroll: 0,
            original_theme: None,
            call_site_ctx: Some(ctx),
        }));
        self.sync_picker_preview();
        self.dirty = true;
    }

    /// Commits a call-site choice from `PickerKind::CallSites`, rejecting stale selections
    /// if the Entry Path results changed while the chooser was open.
    pub(super) fn accept_call_site_picker_item(&mut self, ctx: &CallSitePickerCtx, item: &PickItem) {
        let Some(site_idx) = item.site_idx else { return };
        let valid_target = {
            let pane = &self.drawer.call_graph;
            if pane.owner_token != ctx.owner_token || pane.req != ctx.graph_req || pane.graph_gen != ctx.graph_gen {
                None
            } else {
                pane.graph.as_ref().and_then(|g| {
                    let ep = g.entry_paths.as_ref()?;
                    let route = ep.routes.get(ctx.route_idx)?;
                    let hop = route.hops.get(ctx.hop_idx)?;
                    let site = hop.sites.get(site_idx)?;
                    let target = model::NodeTarget {
                        rel_path: site.rel_path.clone(),
                        line: site.line,
                        col: site.col,
                        symbol_id: None,
                    };
                    Some((target, entry_hop_validation(g, hop, site)))
                })
            }
        };
        let Some((target, validation)) = valid_target else {
            self.overlay = ctx.prior_canvas.map(Overlay::GraphCanvas);
            self.focus = ctx.prior_focus;
            self.toast(Level::Warn, "entry path changed — reopen the call-site chooser on the updated path".into());
            return;
        };
        {
            let pane = &mut self.drawer.call_graph;
            pane.chosen_sites.insert((ctx.route_idx, ctx.hop_idx), site_idx);
            pane.active_route = ctx.route_idx;
            pane.canvas_focus = Some(ctx.hop_idx + 1);
            pane.rebuild_rows();
            pane.sync_tree_sel_from_canvas();
            if ctx.prior_canvas.is_some() || pane.view_mode == GraphViewMode::Canvas {
                pane.rebuild_canvas();
                pane.canvas_auto_center = true;
            }
        }
        let expected_focus = ctx.prior_canvas.map(|_| ctx.hop_idx + 1);
        let jumped = self.execute_graph_jump(
            Tab::CallGraph,
            target,
            validation,
            true,
            expected_focus,
            Some((ctx.route_idx, ctx.hop_idx, site_idx)),
            ctx.prior_canvas,
        );
        if !jumped && let Some(c) = ctx.prior_canvas {
            // Restore the prior canvas overlay both while stale revalidation runs
            // asynchronously and if a synchronous jump failed (e.g. file deleted on disk).
            self.overlay = Some(Overlay::GraphCanvas(c));
        }
        self.dirty = true;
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
                preserve_live_pin: true,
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
        if self.drawer.call_graph.is_entry_path() {
            return self.toast(Level::Info, "direction toggle does not apply to Entry Path".into());
        }
        if let Some(GraphRequest::CallGraph { dir, .. }) = self.drawer.call_graph.request {
            self.graph_set_dir(dir.next());
        }
    }

    pub(super) fn graph_set_dir(&mut self, next_dir: CallDir) {
        if self.drawer.call_graph.is_entry_path() {
            return self.toast(Level::Info, "direction toggle does not apply to Entry Path".into());
        }
        if let Some(GraphRequest::CallGraph { name, rel_path, line, col, lang, symbol_id, dir, depth, opts, .. }) =
            self.drawer.call_graph.request.clone()
        {
            if dir == next_dir {
                return;
            }
            let next_expanded = if opts.root_expanded { HashSet::from([0usize]) } else { HashSet::new() };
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
                    dir: next_dir,
                    depth,
                    expanded: next_expanded.clone(),
                    opts,
                },
                next_expanded,
                PendingGraphIntent::Standard { preserve_live_pin: true, preserve_branch },
                None,
                false,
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

    pub(super) fn open_selected_graph_row(&mut self, tab: Tab, focus_code: bool) -> bool {
        self.open_selected_graph_row_with_overlay(tab, focus_code, None)
    }

    pub(super) fn open_selected_graph_row_with_overlay(
        &mut self,
        tab: Tab,
        focus_code: bool,
        from_overlay: Option<GraphCanvasState>,
    ) -> bool {
        let (row, validation, expected_site) = {
            let pane = self.drawer.graph(tab);
            let Some(row) = pane.selected().cloned() else { return false };
            if tab == Tab::CallGraph && pane.is_entry_path() {
                if let (Some(g), Some(r_idx)) = (&pane.graph, row.route_idx)
                    && let Some(ep) = &g.entry_paths
                    && let Some(route) = ep.routes.get(r_idx)
                {
                    if let Some(h_idx) = row.hop_idx
                        && let Some(hop) = route.hops.get(h_idx)
                    {
                        let site_idx = pane.chosen_sites.get(&(r_idx, h_idx)).copied().unwrap_or(0);
                        if let Some(site) = hop.active_site(Some(site_idx)) {
                            (row, entry_hop_validation(g, hop, site), Some((r_idx, h_idx, site_idx)))
                        } else {
                            return false;
                        }
                    } else if let Some(&head_nid) = route.node_ids.first()
                        && let Some(head) = g.nodes.get(head_nid)
                    {
                        (row, entry_head_validation(g, route, head), None)
                    } else {
                        return false;
                    }
                } else {
                    let def =
                        row.focus_node.and_then(|nid| pane.graph.as_ref()?.nodes.get(nid)).and_then(|n| n.def_key());
                    (row, JumpValidationKind::Definition(def), None)
                }
            } else {
                let val = row
                    .focus_node
                    .and_then(|nid| {
                        let g = pane.graph.as_ref()?;
                        Some(node_def_validation(g, g.nodes.get(nid)?))
                    })
                    .unwrap_or(JumpValidationKind::Definition(None));
                (row, val, None)
            }
        };
        if matches!(row.kind, RowKind::More | RowKind::Ambiguous) {
            if let Some(nid) = row.expand_node {
                self.expand_graph_node(tab, nid);
            }
            return false;
        }
        let Some(target) = row.target else { return false };
        self.execute_graph_jump(tab, target, validation, focus_code, None, expected_site, from_overlay)
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_graph_jump(
        &mut self,
        tab: Tab,
        target: model::NodeTarget,
        validation: JumpValidationKind,
        focus_code: bool,
        expected_focus: Option<usize>,
        expected_site: Option<(usize, usize, usize)>,
        from_overlay: Option<GraphCanvasState>,
    ) -> bool {
        let stale = tab == Tab::CallGraph && self.drawer.call_graph.stale;
        if stale {
            let req = self.next_req();
            let expected_content_rev = self.index_content_rev;
            let (owner_token, expected_sel, expected_route) = {
                let pane = self.drawer.graph_mut(tab);
                pane.jump_req = req;
                (pane.owner_token, pane.sel, pane.active_route)
            };
            let root = self.root.clone();
            let rules = self.macro_rules.clone();
            let tx = self.tx.clone();
            self.pool.spawn(move || {
                let result = revalidate_jump_target(&root, &target, &validation, &rules);
                let _ = tx.send(AppEvent::GraphJumpValidated {
                    req,
                    tab,
                    owner_token,
                    expected_sel,
                    expected_focus,
                    expected_route,
                    expected_site,
                    expected_content_rev,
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
        expected_route: usize,
        expected_site: Option<(usize, usize, usize)>,
        expected_content_rev: u64,
        focus_code: bool,
        from_overlay: Option<GraphCanvasState>,
        result: Result<(PathBuf, usize, usize), String>,
    ) {
        if expected_content_rev != self.index_content_rev {
            return;
        }
        let context_ok = match from_overlay {
            Some(_) => matches!(self.overlay, Some(Overlay::GraphCanvas(cur)) if cur.tab == tab),
            None => self.overlay.is_none() && self.layout.drawer && self.drawer.active() == tab,
        };
        if !context_ok {
            return;
        }
        let matches_state = {
            let pane = self.drawer.graph(tab);
            let site_ok = match expected_site {
                Some((r, h, s)) => pane.chosen_sites.get(&(r, h)).copied().unwrap_or(0) == s,
                None => true,
            };
            pane.jump_req == req
                && pane.owner_token == owner_token
                && pane.active_route == expected_route
                && site_ok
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
    /// and keeping focus in code. For Entry Path, wraps strictly within the active route.
    pub(super) fn step_graph_row(&mut self, delta: isize) {
        let pane = &mut self.drawer.call_graph;
        let is_entry = pane.is_entry_path();
        let active_route = pane.active_route;
        let navigable: Vec<usize> = pane
            .rows
            .iter()
            .enumerate()
            .filter(|(_, r)| {
                r.target.is_some()
                    && matches!(r.kind, RowKind::Root | RowKind::Node | RowKind::Cycle)
                    && (!is_entry || pane.entry_route_count() == 0 || r.route_idx == Some(active_route))
            })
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
        pane.tree_top = None;
        if is_entry {
            let step_idx = match pane.rows[next_idx].hop_idx {
                Some(h) => h + 1,
                None => 0,
            };
            pane.set_canvas_focus(step_idx);
            pane.canvas_auto_center = true;
        } else if let Some(fid) = pane.rows[next_idx].focus_node {
            pane.set_canvas_focus(fid);
            pane.canvas_auto_center = true;
        }
        self.layout.drawer = true;
        self.open_selected_graph_row(Tab::CallGraph, false);
        self.dirty = true;
    }

    /// Updates `drawer.call_graph.here` from cached syntax and follows code navigation when
    /// pinned, code-focused, and the enclosing function changed (never queries SQLite).
    /// In Entry Path, never switches `active_route` on cursor moves.
    pub fn sync_call_graph_here(&mut self) {
        let here_def = self.code_here_def();
        let cur_loc = self.current_location().map(|l| (l.path, l.line));
        let focus_is_code = self.focus == Focus::Code;
        let pane = &mut self.drawer.call_graph;
        let Some(g) = &pane.graph else {
            pane.here = None;
            return;
        };
        let is_entry = g.kind == GraphKind::EntryPath;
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
            let active_route = pane.active_route;
            let route_matches = |r: &GraphRow| !is_entry || r.route_idx == Some(active_route);
            if pane.selected().and_then(|r| r.focus_node) != here_nid
                && let Some(row_idx) = pane.rows.iter().position(|r| route_matches(r) && r.focus_node == here_nid)
            {
                pane.sel = row_idx;
                pane.tree_top = None;
                if is_entry {
                    let step_idx = match pane.rows[row_idx].hop_idx {
                        Some(h) => h + 1,
                        None => 0,
                    };
                    pane.set_canvas_focus(step_idx);
                    pane.canvas_auto_center = true;
                } else if let Some(nid) = here_nid {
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
        let (next_req, next_expanded, preserve_branch) = {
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
                    GraphRequest::EntryPath { .. } => {}
                }
            }
            let branch = pane.selected().map(|r| r.branch_path.clone()).filter(|p| !p.is_empty());
            (req, next_exp, branch)
        };
        if let Some(req) = next_req {
            self.start_graph_with_intent(
                tab,
                req,
                next_expanded,
                PendingGraphIntent::Standard { preserve_live_pin: true, preserve_branch },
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
            PendingGraphIntent::Standard { preserve_live_pin: false, preserve_branch: None },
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
                p.tree_top = None;
                p.sync_active_route_from_tree_sel();
            }
            (KeyCode::Char('k') | KeyCode::Up, false) => {
                let p = self.drawer.graph_mut(tab);
                p.sel = p.sel.saturating_sub(1);
                p.tree_top = None;
                p.sync_active_route_from_tree_sel();
            }
            (KeyCode::Char('g'), false) if !in_canvas => {
                let p = self.drawer.graph_mut(tab);
                p.sel = 0;
                p.tree_top = None;
                p.sync_active_route_from_tree_sel();
            }
            (KeyCode::Char('G'), false) if !in_canvas => {
                let n = self.drawer.graph(tab).rows.len();
                let p = self.drawer.graph_mut(tab);
                p.sel = n.saturating_sub(1);
                p.tree_top = None;
                p.sync_active_route_from_tree_sel();
            }
            (KeyCode::Char(','), false) if tab == Tab::CallGraph && self.drawer.call_graph.is_entry_path() => {
                self.select_entry_route(-1);
            }
            (KeyCode::Char('.'), false) if tab == Tab::CallGraph && self.drawer.call_graph.is_entry_path() => {
                self.select_entry_route(1);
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
                p.tree_top = None;
                p.sync_active_route_from_tree_sel();
            }
            (KeyCode::Char('k') | KeyCode::Up, false) => {
                let p = self.drawer.graph_mut(tab);
                p.sel = p.sel.saturating_sub(1);
                p.tree_top = None;
                p.sync_active_route_from_tree_sel();
            }
            (KeyCode::Char('d'), true) => {
                if !in_canvas {
                    let p = self.drawer.graph_mut(tab);
                    p.sel = (p.sel + page.max(1) / 2).min(n.saturating_sub(1));
                    p.tree_top = None;
                    p.sync_active_route_from_tree_sel();
                }
            }
            (KeyCode::Char('u'), true) => {
                if !in_canvas {
                    let p = self.drawer.graph_mut(tab);
                    p.sel = p.sel.saturating_sub(page.max(1) / 2);
                    p.tree_top = None;
                    p.sync_active_route_from_tree_sel();
                }
            }
            (KeyCode::Char('g'), false) => {
                if !in_canvas {
                    let p = self.drawer.graph_mut(tab);
                    p.sel = 0;
                    p.tree_top = None;
                    p.sync_active_route_from_tree_sel();
                }
            }
            (KeyCode::Char('G'), false) => {
                if !in_canvas {
                    let p = self.drawer.graph_mut(tab);
                    p.sel = n.saturating_sub(1);
                    p.tree_top = None;
                    p.sync_active_route_from_tree_sel();
                }
            }
            (KeyCode::Char(','), false) if tab == Tab::CallGraph && self.drawer.call_graph.is_entry_path() => {
                self.select_entry_route(-1);
            }
            (KeyCode::Char('.'), false) if tab == Tab::CallGraph && self.drawer.call_graph.is_entry_path() => {
                self.select_entry_route(1);
            }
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

    pub(super) fn adjust_graph_depth(&mut self, tab: Tab, delta: isize) {
        if tab == Tab::CallGraph && self.drawer.call_graph.is_entry_path() {
            return self.toast(Level::Info, "depth adjustment does not apply to Entry Path".into());
        }
        let Some(mut req) = self.drawer.graph(tab).request.clone() else { return };
        let keep_root_expanded = match &req {
            GraphRequest::CallGraph { opts, .. } => opts.root_expanded,
            _ => false,
        };
        let (depth_ref, expanded_ref) = match &mut req {
            GraphRequest::CallGraph { depth, expanded, .. }
            | GraphRequest::UmlSymbol { depth, expanded, .. }
            | GraphRequest::UmlFile { depth, expanded, .. } => (depth, expanded),
            GraphRequest::EntryPath { .. } => return,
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
        let preserve_branch =
            self.drawer.graph(tab).selected().map(|r| r.branch_path.clone()).filter(|p| !p.is_empty());
        self.start_graph_with_intent(
            tab,
            req,
            next_expanded,
            PendingGraphIntent::Standard { preserve_live_pin: true, preserve_branch },
            None,
            false,
        );
    }

    fn render_graph_for_export(&self, tab: Tab, fmt: ExportFormat, all_routes: bool) -> Option<String> {
        let pane = self.drawer.graph(tab);
        let g = pane.graph.as_ref()?;
        if g.kind == GraphKind::EntryPath {
            let scope =
                if all_routes { EntryExportScope::AllRoutes } else { EntryExportScope::ActiveRoute(pane.active_route) };
            Some(export::render_entry_path(g, &pane.chosen_sites, scope, pane.stale, fmt))
        } else {
            Some(export::render(g, fmt))
        }
    }

    pub(super) fn yank_graph(&mut self, tab: Tab, fmt: ExportFormat) {
        let Some(text) = self.render_graph_for_export(tab, fmt, false) else {
            return self.toast(Level::Info, "no graph to copy".into());
        };
        self.clipboard_request = Some(text);
        let scope = if self.drawer.graph(tab).is_entry_path() { "active route " } else { "" };
        self.toast(Level::Info, format!("copied {scope}{} diagram to clipboard", fmt.label()));
    }

    pub(super) fn yank_all_routes(&mut self, fmt: ExportFormat) {
        if !self.drawer.call_graph.is_entry_path() {
            return self.toast(Level::Info, "no entry path open — press gp or :entry-path first".into());
        }
        let Some(text) = self.render_graph_for_export(Tab::CallGraph, fmt, true) else {
            return self.toast(Level::Info, "no entry path to copy".into());
        };
        self.clipboard_request = Some(text);
        self.toast(Level::Info, format!("copied all routes ({}) to clipboard", fmt.label()));
    }

    pub(super) fn export_graph_command(&mut self, arg: &str, force: bool) {
        self.export_graph_scoped(arg, force, false);
    }

    pub(super) fn export_routes_command(&mut self, arg: &str, force: bool) {
        self.export_graph_scoped(arg, force, true);
    }

    fn export_graph_scoped(&mut self, arg: &str, force: bool, all_routes: bool) {
        let prior_canvas = match self.overlay {
            Some(Overlay::GraphCanvas(st)) => Some(st),
            _ => None,
        };
        let active_tab = if all_routes {
            self.drawer.call_graph.is_entry_path().then_some(Tab::CallGraph)
        } else {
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
            })
        };
        let Some(tab) = active_tab else {
            let msg = if all_routes {
                "no entry path open — press gp or :entry-path first"
            } else {
                "no graph open — press gc, gu, or Space g first"
            };
            return self.toast(Level::Warn, msg.into());
        };
        let cmd_name = if all_routes { ":export-routes[!]" } else { ":export-graph[!]" };
        let (fmt, path_arg) = match export::parse_export_args_for(cmd_name, arg) {
            Ok(v) => v,
            Err(e) => return self.toast(Level::Warn, e),
        };
        let Some(content) = self.render_graph_for_export(tab, fmt, all_routes) else { return };
        let Some(raw_path) = path_arg else {
            self.clipboard_request = Some(content);
            let what = if all_routes { "all routes" } else { "diagram" };
            return self.toast(Level::Info, format!("copied {} {what} to clipboard", fmt.label()));
        };
        let cwd = std::env::current_dir().unwrap_or_else(|_| self.root.clone());
        let dest = match export::resolve_export_path_in_workspace(&raw_path, &cwd, Some(&self.root)) {
            Ok(p) => p,
            Err(e) => return self.toast(Level::Error, format!("{cmd_name}: {e}")),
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
            Err(e) => self.toast(Level::Error, format!("{cmd_name}: {e}")),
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

#[derive(Clone, Debug)]
enum JumpValidationKind {
    Definition(Option<DefKey>),
    LspDefinition(DefKey),
    CallSite {
        caller: Option<DefKey>,
        callee_name: String,
        edge_kind: GraphEdgeKind,
        qualifier: Option<String>,
        lang: LanguageId,
    },
}

fn node_def_validation(g: &Graph, node: &model::GraphNode) -> JumpValidationKind {
    match (g.exact_server.is_some(), node.def_key()) {
        (true, Some(def)) => JumpValidationKind::LspDefinition(def),
        (_, def) => JumpValidationKind::Definition(def),
    }
}

fn entry_head_validation(g: &Graph, route: &model::EntryRoute, head: &model::GraphNode) -> JumpValidationKind {
    if head.external
        && let Some(first_hop) = route.hops.first()
        && let Some(site) = first_hop.sites.first()
    {
        return JumpValidationKind::CallSite {
            caller: None,
            callee_name: site.callee_name.clone(),
            edge_kind: site.edge_kind,
            qualifier: site.qualifier.clone(),
            lang: head.lang,
        };
    }
    let _ = g;
    JumpValidationKind::Definition(head.def_key())
}

fn entry_hop_validation(g: &Graph, hop: &model::EntryHop, site: &model::CallSiteInfo) -> JumpValidationKind {
    let caller_node = g.nodes.get(hop.caller_node);
    let caller = caller_node.and_then(|n| n.def_key());
    let lang = caller_node.map(|n| n.lang).unwrap_or_else(|| languages::detect(Path::new(&site.rel_path), &[]));
    JumpValidationKind::CallSite {
        caller,
        callee_name: site.callee_name.clone(),
        edge_kind: site.edge_kind,
        qualifier: site.qualifier.clone(),
        lang,
    }
}

fn edge_kind_matches(raw: EdgeKind, graph_kind: GraphEdgeKind) -> bool {
    match graph_kind {
        GraphEdgeKind::Branches => raw == EdgeKind::Branch,
        GraphEdgeKind::Calls => raw == EdgeKind::Call,
        _ => false,
    }
}

fn extract_for_revalidation(
    lang: LanguageId,
    bytes: &[u8],
    rel_path: &str,
    label: &str,
    macro_rules: &[crate::model::MacroRule],
) -> Result<crate::model::FileExtract, String> {
    if lang == LanguageId::Assembly {
        Ok(asm::scan(&String::from_utf8_lossy(bytes)))
    } else if lang.has_tree_sitter() {
        let Some(tree) = languages::parse(lang, bytes) else {
            return Err(format!("could not parse {rel_path} to verify '{label}'"));
        };
        Ok(extract::extract(lang, &tree, bytes, &extract::ExtractOptions { macro_rules }))
    } else {
        Err(format!("cannot verify '{label}' in unsupported file {rel_path}"))
    }
}

fn revalidate_jump_target(
    root: &Path,
    target: &model::NodeTarget,
    validation: &JumpValidationKind,
    macro_rules: &[crate::model::MacroRule],
) -> Result<(PathBuf, usize, usize), String> {
    let Some(canon) = entry::confined_workspace_file(root, &target.rel_path) else {
        return Err(format!("{} no longer exists in workspace", target.rel_path));
    };
    let (bytes, _) = read_regular_text(&canon, MAX_PARSE_BYTES as u64)
        .map_err(|e| format!("cannot read {}: {e}", target.rel_path))?
        .ok_or_else(|| format!("{} is binary or too large to verify", target.rel_path))?;
    match validation {
        JumpValidationKind::Definition(None) => {
            let line_count = bytes.split(|&b| b == b'\n').count();
            if (target.line as usize) < line_count {
                Ok((canon, target.line as usize, target.col as usize))
            } else {
                Err(format!("{}:{} no longer exists", target.rel_path, target.line + 1))
            }
        }
        JumpValidationKind::Definition(Some(def)) => {
            let extracted = extract_for_revalidation(def.lang, &bytes, &def.rel_path, &def.name, macro_rules)?;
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
        JumpValidationKind::LspDefinition(def) => {
            let lang = match languages::detect(Path::new(&def.rel_path), &bytes) {
                LanguageId::PlainText => def.lang,
                detected => detected,
            };
            if lang == LanguageId::Assembly || lang.has_tree_sitter() {
                let extracted = extract_for_revalidation(lang, &bytes, &def.rel_path, &def.name, macro_rules)?;
                // LSP servers format `qualified_name`, `kind`, and `col` differently from
                // tree-sitter (and may include qualifiers or signatures in `name`), so match
                // any extracted symbol on `def.line` whose name corresponds to `def.name`.
                let base_name = def.name.split('(').next().unwrap_or(&def.name);
                let short_name = base_name.rsplit([':', '.']).next().unwrap_or(base_name);
                let matched = extracted.symbols.iter().any(|s| {
                    (s.line == def.line || s.start_line == def.line)
                        && (s.name == def.name
                            || s.qualified_name == def.name
                            || s.name == short_name
                            || s.qualified_name == base_name)
                });
                if matched {
                    Ok((canon, target.line as usize, target.col as usize))
                } else {
                    Err(format!("'{}' at {}:{} moved or disappeared", def.name, def.rel_path, def.line + 1))
                }
            } else {
                let line_count = bytes.split(|&b| b == b'\n').count();
                if (target.line as usize) < line_count {
                    Ok((canon, target.line as usize, target.col as usize))
                } else {
                    Err(format!("{}:{} no longer exists", target.rel_path, target.line + 1))
                }
            }
        }
        JumpValidationKind::CallSite { caller, callee_name, edge_kind, qualifier, lang } => {
            let extracted = extract_for_revalidation(*lang, &bytes, &target.rel_path, callee_name, macro_rules)?;
            let matched = extracted.calls.iter().any(|c| {
                c.line == target.line
                    && c.col == target.col
                    && c.callee == *callee_name
                    && c.qualifier == *qualifier
                    && edge_kind_matches(c.kind, *edge_kind)
                    && match (caller, c.enclosing) {
                        (Some(def), Some(idx)) => extracted.symbols.get(idx as usize).is_some_and(|s| {
                            !s.is_declaration
                                && s.name == def.name
                                && s.qualified_name == def.qualified_name
                                && s.kind == def.kind
                                && s.line == def.line
                                && s.col == def.col
                        }),
                        (None, None) => true,
                        _ => false,
                    }
            });
            if matched {
                Ok((canon, target.line as usize, target.col as usize))
            } else {
                Err(format!(
                    "call site '{}' at {}:{} moved or disappeared",
                    callee_name,
                    target.rel_path,
                    target.line + 1
                ))
            }
        }
    }
}

fn build_graph_hybrid(
    reader: &crate::index::store::IndexReader,
    request: &GraphRequest,
    root: &std::path::Path,
    lsp_client: Option<&crate::lsp::client::LspClient>,
    cursor_ctx: Option<(PathBuf, usize, usize, String)>,
    timeout: std::time::Duration,
    cancel: &Arc<AtomicBool>,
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
