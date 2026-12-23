//! Sugiyama layered DAG layout and 2D Unicode box-and-arrow canvas rasterizer for call
//! graphs and UML class/type diagrams.
//!
//! Pure computation with no `ratatui` dependency so it can be cached per graph snapshot and
//! tested directly. Every symbol/member string passes through [`crate::text::special`] and
//! display-width truncation (`unicode-width`) before entering the cell grid.

use std::collections::{HashMap, HashSet, VecDeque};

use crate::graph::model::{CallDir, Graph, GraphEdgeKind, GraphKind, GraphNode, MemberInfo, UmlDetail};
use crate::model::SymbolKind;
use crate::text;

/// Maximum number of node cards laid out in a 2D canvas.
pub const CANVAS_MAX_NODES: usize = 24;
/// Default per-node neighbor fanout cap in the 2D canvas unless the node is expanded (`o`).
pub const CANVAS_DEFAULT_FANOUT: usize = 6;
/// Minimum card width in terminal cells (including borders).
pub const CARD_MIN_WIDTH: usize = 18;
/// Maximum card width in terminal cells (including borders).
pub const CARD_MAX_WIDTH: usize = 34;
/// Maximum fields and methods shown per UML card when not focused.
pub const UNFOCUSED_MEMBER_CAP: usize = 4;
/// Maximum fields and methods shown per UML card when focused.
pub const FOCUSED_MEMBER_CAP: usize = 16;
/// Maximum total canvas width in terminal cells (defensive allocation guard).
pub const MAX_CANVAS_WIDTH: usize = 4_096;
/// Maximum total canvas height in terminal cells (defensive allocation guard).
pub const MAX_CANVAS_HEIGHT: usize = 1_024;

const LEFT_MARGIN: usize = 2;
const TOP_MARGIN: usize = 1;
const H_GAP: usize = 4;
const GUTTER_STEP: usize = 2;
const MAX_INLINE_CYCLES: usize = 4;

const BIT_UP: u8 = 1;
const BIT_DOWN: u8 = 2;
const BIT_LEFT: u8 = 4;
const BIT_RIGHT: u8 = 8;

/// Sentinel stored in the trailing cell of a 2-column-wide Unicode glyph.
pub const WIDE_CONT: char = '\0';

/// Semantic style class mapped onto the active TUI theme during rendering.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CellStyle {
    #[default]
    Empty,
    Edge,
    EdgeHeuristic,
    EdgeArrow,
    BoxBorder,
    BoxBorderRoot,
    BoxBorderFocus,
    BoxTitle,
    BoxTitleRoot,
    BoxTitleFocus,
    BoxBody,
    BoxDim,
    BoxCycle,
    BoxWarn,
}

/// One cell of the rasterized 2D canvas grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CanvasCell {
    pub ch: char,
    pub style: CellStyle,
}

impl Default for CanvasCell {
    fn default() -> Self {
        CanvasCell { ch: ' ', style: CellStyle::Empty }
    }
}

/// Screen-space bounding rectangle of one rendered node card inside the canvas coordinate
/// system `(0..width, 0..height)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeBox {
    pub node_id: usize,
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
    pub rank: usize,
}

impl NodeBox {
    pub fn contains(&self, x: usize, y: usize) -> bool {
        x >= self.x && x < self.x + self.width && y >= self.y && y < self.y + self.height
    }
}

/// Complete layered 2D canvas layout ready for viewport cropping and mouse hit-testing.
#[derive(Clone, Debug)]
pub struct CanvasLayout {
    pub width: usize,
    pub height: usize,
    /// Positioned node boxes in deterministic `(rank, x, node_id)` order.
    pub boxes: Vec<NodeBox>,
    /// Number of graph nodes omitted because of [`CANVAS_MAX_NODES`].
    pub omitted_nodes: usize,
    /// Number of cycle back-edges folded into inline `↻ -> Target` annotations.
    pub back_edge_count: usize,
    cells: Vec<CanvasCell>,
}

impl CanvasLayout {
    /// Builds a 2D Sugiyama layered layout for `graph`.
    pub fn build(graph: &Graph, expanded: &HashSet<usize>, focused_node: Option<usize>) -> CanvasLayout {
        if graph.nodes.is_empty() {
            return CanvasLayout {
                width: 0,
                height: 0,
                boxes: Vec::new(),
                omitted_nodes: 0,
                back_edge_count: 0,
                cells: Vec::new(),
            };
        }
        let (selected, hidden_by_node) = select_nodes(graph, expanded, focused_node);
        let omitted_nodes = graph.nodes.len().saturating_sub(selected.len());
        let root_set: HashSet<usize> = graph.roots.iter().copied().collect();

        // Deduplicate directed edges within the selected subgraph.
        let mut dir_edges: HashMap<(usize, usize), SimpleEdge> = HashMap::new();
        for e in &graph.edges {
            if !selected.contains(&e.from) || !selected.contains(&e.to) {
                continue;
            }
            dir_edges
                .entry((e.from, e.to))
                .and_modify(|cur| {
                    if edge_priority(e.kind) > edge_priority(cur.kind) {
                        cur.kind = e.kind;
                    }
                    cur.heuristic &= e.heuristic;
                })
                .or_insert(SimpleEdge { from: e.from, to: e.to, kind: e.kind, heuristic: e.heuristic });
        }
        let mut all_edges: Vec<SimpleEdge> = dir_edges.into_values().collect();
        all_edges.sort_by_key(|e| (e.from, e.to));

        // 1. Break cycles via deterministic DFS.
        let (fwd_edges, back_edges) = break_cycles(&selected, &graph.roots, &all_edges);
        let back_edge_count: usize = back_edges.values().map(Vec::len).sum();

        // 2. Assign longest-path ranks on the acyclic forward edges.
        let ranks = assign_ranks(&selected, &fwd_edges);
        let num_ranks = ranks.values().copied().max().unwrap_or(0) + 1;

        // 3. Build initial layers and reduce crossings with 4 barycenter sweeps.
        let mut layers: Vec<Vec<usize>> = vec![Vec::new(); num_ranks];
        let mut sorted_nodes: Vec<usize> = selected.iter().copied().collect();
        sorted_nodes.sort_unstable();
        for nid in sorted_nodes {
            layers[ranks[&nid]].push(nid);
        }
        minimize_crossings(&mut layers, &fwd_edges, &ranks);

        // 4. Build card contents & measure each card.
        let mut cards: HashMap<usize, CardContent> = HashMap::with_capacity(selected.len());
        for &nid in &selected {
            let node = &graph.nodes[nid];
            let is_root = root_set.contains(&nid);
            let is_focused = focused_node == Some(nid);
            let cycles = back_edges.get(&nid).map(Vec::as_slice).unwrap_or(&[]);
            let capped = graph.capped.get(&nid).copied().unwrap_or(0) + hidden_by_node.get(&nid).copied().unwrap_or(0);
            cards.insert(nid, build_card(graph, node, is_root, is_focused, cycles, capped));
        }

        // 5. Assign horizontal coordinates, centering each layer.
        let layer_widths: Vec<usize> = layers
            .iter()
            .map(|layer| {
                let sum: usize = layer.iter().map(|nid| cards[nid].width).sum();
                sum + H_GAP * layer.len().saturating_sub(1)
            })
            .collect();
        let max_layer_w = layer_widths.iter().copied().max().unwrap_or(0);
        let mut x_pos: HashMap<usize, usize> = HashMap::with_capacity(selected.len());
        for (layer, &lw) in layers.iter().zip(&layer_widths) {
            let mut x = LEFT_MARGIN + (max_layer_w.saturating_sub(lw)) / 2;
            for &nid in layer {
                x_pos.insert(nid, x);
                x += cards[&nid].width + H_GAP;
            }
        }

        // 6. Spread destination ports across each node's top border so arrowheads stay distinct.
        let mut incoming_by_dst: HashMap<usize, Vec<usize>> = HashMap::new();
        for e in &fwd_edges {
            incoming_by_dst.entry(e.to).or_default().push(e.from);
        }
        let mut dst_port: HashMap<(usize, usize), usize> = HashMap::new();
        for (dst, mut srcs) in incoming_by_dst {
            srcs.sort_by_key(|&s| (x_pos[&s] + cards[&s].width / 2, s));
            let dx = x_pos[&dst];
            let dw = cards[&dst].width;
            let ports = spread_ports(dx + 2, (dx + dw).saturating_sub(3), srcs.len());
            for (src, px) in srcs.into_iter().zip(ports) {
                dst_port.insert((src, dst), px);
            }
        }
        let src_center = |u: usize| x_pos[&u] + cards[&u].width / 2;

        // 7. Split forward edges into adjacent-rank fanout buses and multi-rank gutter edges,
        //    then pack distinct horizontal routing lanes per inter-rank band.
        let mut short_by_band_src: HashMap<(usize, usize), Vec<SimpleEdge>> = HashMap::new();
        let mut long_edges: Vec<(usize, SimpleEdge)> = Vec::new();
        for &e in &fwd_edges {
            let ru = ranks[&e.from];
            let rv = ranks[&e.to];
            if rv == ru + 1 {
                short_by_band_src.entry((ru, e.from)).or_default().push(e);
            } else if rv > ru + 1 {
                let idx = long_edges.len();
                long_edges.push((idx, e));
            }
        }
        let gutter_base = LEFT_MARGIN + max_layer_w + 3;
        let num_bands = num_ranks.saturating_sub(1);
        let mut band_requests: Vec<Vec<LaneReq>> = vec![Vec::new(); num_bands];
        let mut short_keys: Vec<(usize, usize)> = short_by_band_src.keys().copied().collect();
        short_keys.sort_unstable();
        for (band, src) in &short_keys {
            let sx = src_center(*src);
            let edges = &short_by_band_src[&(*band, *src)];
            let (mut lo, mut hi) = (sx, sx);
            for e in edges {
                let px = dst_port[&(e.from, e.to)];
                lo = lo.min(px);
                hi = hi.max(px);
            }
            band_requests[*band].push(LaneReq { lo, hi, key: LaneKey::Short(*src) });
        }
        for &(lidx, e) in &long_edges {
            let gx = gutter_base + lidx * GUTTER_STEP;
            let ru = ranks[&e.from];
            let rv = ranks[&e.to];
            let sx = src_center(e.from);
            let px = dst_port[&(e.from, e.to)];
            band_requests[ru].push(LaneReq { lo: sx.min(gx), hi: sx.max(gx), key: LaneKey::LongOut(lidx) });
            band_requests[rv - 1].push(LaneReq { lo: px.min(gx), hi: px.max(gx), key: LaneKey::LongIn(lidx) });
        }

        let mut lane_of: HashMap<(usize, LaneKey), usize> = HashMap::new();
        let mut band_lane_counts: Vec<usize> = vec![0; num_bands];
        for (band, reqs) in band_requests.iter().enumerate() {
            let (assign, count) = pack_lanes(reqs);
            band_lane_counts[band] = count;
            for (k, lane) in assign {
                lane_of.insert((band, k), lane);
            }
        }

        // 8. Assign vertical coordinates for each layer.
        let mut y_cursor = TOP_MARGIN;
        let mut layer_y = vec![0usize; num_ranks];
        let mut layer_h = vec![0usize; num_ranks];
        for r in 0..num_ranks {
            let h = layers[r].iter().map(|nid| cards[nid].height).max().unwrap_or(0);
            layer_y[r] = y_cursor;
            layer_h[r] = h;
            y_cursor += h;
            if r < num_bands {
                // Row 0: drop from bottom of card; 1..=lanes: horizontal bars; +1: arrowhead row.
                let band_h = band_lane_counts[r] + 2;
                y_cursor += band_h.max(3);
            }
        }

        let mut boxes = Vec::with_capacity(selected.len());
        let mut box_map: HashMap<usize, NodeBox> = HashMap::with_capacity(selected.len());
        for (r, layer) in layers.iter().enumerate() {
            for &nid in layer {
                let c = &cards[&nid];
                let b =
                    NodeBox { node_id: nid, x: x_pos[&nid], y: layer_y[r], width: c.width, height: c.height, rank: r };
                box_map.insert(nid, b.clone());
                boxes.push(b);
            }
        }

        let right_edge = if long_edges.is_empty() {
            LEFT_MARGIN + max_layer_w + LEFT_MARGIN
        } else {
            gutter_base + long_edges.len() * GUTTER_STEP + 2
        };
        let width = right_edge.clamp(1, MAX_CANVAS_WIDTH);
        let height = (y_cursor + TOP_MARGIN).clamp(1, MAX_CANVAS_HEIGHT);

        // Mark cells occupied by node cards so edges never overwrite card interiors.
        let mut occupied = vec![false; width * height];
        for b in &boxes {
            for yy in b.y..(b.y + b.height).min(height) {
                for xx in b.x..(b.x + b.width).min(width) {
                    occupied[yy * width + xx] = true;
                }
            }
        }

        // 9. Rasterize orthogonal edges via 4-bit connection masks.
        let mut grid = EdgeGrid::new(width, height, &occupied);
        for (band, src) in &short_keys {
            let sb = &box_map[src];
            let sx = src_center(*src);
            let ly = layer_y[*band] + layer_h[*band] + 1 + lane_of[&(*band, LaneKey::Short(*src))];
            let edges = &short_by_band_src[&(*band, *src)];
            let all_heur = edges.iter().all(|e| e.heuristic);
            let stem_top = sb.y + sb.height;
            grid.add(sx, stem_top, BIT_UP, all_heur);
            grid.vline(sx, stem_top, ly, all_heur);
            for e in edges {
                let db = &box_map[&e.to];
                let px = dst_port[&(e.from, e.to)];
                grid.hline(ly, sx, px, e.heuristic);
                let arrow_y = db.y.saturating_sub(1);
                grid.vline(px, ly, arrow_y, e.heuristic);
                grid.set_arrow(px, arrow_y, arrow_char(e.kind));
            }
        }
        for &(lidx, e) in &long_edges {
            let ru = ranks[&e.from];
            let rv = ranks[&e.to];
            let sb = &box_map[&e.from];
            let db = &box_map[&e.to];
            let sx = src_center(e.from);
            let px = dst_port[&(e.from, e.to)];
            let gx = gutter_base + lidx * GUTTER_STEP;
            let ly_out = layer_y[ru] + layer_h[ru] + 1 + lane_of[&(ru, LaneKey::LongOut(lidx))];
            let ly_in = layer_y[rv - 1] + layer_h[rv - 1] + 1 + lane_of[&(rv - 1, LaneKey::LongIn(lidx))];
            let arrow_y = db.y.saturating_sub(1);
            grid.add(sx, sb.y + sb.height, BIT_UP, e.heuristic);
            grid.vline(sx, sb.y + sb.height, ly_out, e.heuristic);
            grid.hline(ly_out, sx, gx, e.heuristic);
            grid.vline(gx, ly_out, ly_in, e.heuristic);
            grid.hline(ly_in, px, gx, e.heuristic);
            grid.vline(px, ly_in, arrow_y, e.heuristic);
            grid.set_arrow(px, arrow_y, arrow_char(e.kind));
        }

        let mut cells = grid.into_cells();

        // 10. Stamp node cards onto the grid.
        for b in &boxes {
            let c = &cards[&b.node_id];
            stamp_card(&mut cells, width, height, b, c);
        }

        CanvasLayout { width, height, boxes, omitted_nodes, back_edge_count, cells }
    }

    /// Returns the cell at `(x, y)` (empty if out of bounds).
    pub fn cell(&self, x: usize, y: usize) -> CanvasCell {
        if x < self.width && y < self.height { self.cells[y * self.width + x] } else { CanvasCell::default() }
    }

    /// Returns the slice for row `y` (empty if out of bounds).
    pub fn row_slice(&self, y: usize) -> &[CanvasCell] {
        if y < self.height {
            let start = y * self.width;
            &self.cells[start..start + self.width]
        } else {
            &[]
        }
    }

    /// Returns the `node_id` of the box containing canvas coordinate `(x, y)`, if any.
    pub fn node_at(&self, x: usize, y: usize) -> Option<usize> {
        self.boxes.iter().find(|b| b.contains(x, y)).map(|b| b.node_id)
    }

    /// Looks up the positioned box for `node_id`.
    pub fn box_for(&self, node_id: usize) -> Option<&NodeBox> {
        self.boxes.iter().find(|b| b.node_id == node_id)
    }
}

#[derive(Clone, Copy, Debug)]
struct SimpleEdge {
    from: usize,
    to: usize,
    kind: GraphEdgeKind,
    heuristic: bool,
}

fn edge_priority(kind: GraphEdgeKind) -> u8 {
    match kind {
        GraphEdgeKind::Extends => 6,
        GraphEdgeKind::Implements => 5,
        GraphEdgeKind::Composes => 4,
        GraphEdgeKind::Aggregates => 3,
        GraphEdgeKind::Calls => 2,
        GraphEdgeKind::Branches => 1,
    }
}

fn arrow_char(kind: GraphEdgeKind) -> char {
    match kind {
        GraphEdgeKind::Extends | GraphEdgeKind::Implements => '△',
        GraphEdgeKind::Composes => '◆',
        GraphEdgeKind::Aggregates => '◇',
        GraphEdgeKind::Calls | GraphEdgeKind::Branches => '▼',
    }
}

fn select_nodes(
    graph: &Graph,
    expanded: &HashSet<usize>,
    focused_node: Option<usize>,
) -> (HashSet<usize>, HashMap<usize, usize>) {
    let mut selected = HashSet::new();
    let mut hidden: HashMap<usize, usize> = HashMap::new();
    let mut queue = VecDeque::new();
    let n = graph.nodes.len();

    let mut seeds: Vec<usize> = graph.roots.iter().copied().filter(|&id| id < n).collect();
    if seeds.is_empty() && n > 0 {
        seeds.push(0);
    }
    if let Some(f) = focused_node.filter(|&id| id < n && !seeds.contains(&id)) {
        seeds.push(f);
    }
    for s in seeds {
        if selected.len() >= CANVAS_MAX_NODES {
            break;
        }
        if selected.insert(s) {
            queue.push_back(s);
        }
    }

    let mut out_adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut in_adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    for e in &graph.edges {
        if e.from < n && e.to < n {
            out_adj[e.from].push(e.to);
            in_adj[e.to].push(e.from);
        }
    }
    for v in &mut out_adj {
        v.sort_unstable();
        v.dedup();
    }
    for v in &mut in_adj {
        v.sort_unstable();
        v.dedup();
    }

    let prefer_in_first = matches!(graph.kind, GraphKind::CallGraph { dir: CallDir::Callers });
    while let Some(u) = queue.pop_front() {
        let cap = if expanded.contains(&u) { CANVAS_MAX_NODES } else { CANVAS_DEFAULT_FANOUT };
        let mut neighbors = Vec::new();
        if prefer_in_first {
            neighbors.extend_from_slice(&in_adj[u]);
            neighbors.extend_from_slice(&out_adj[u]);
        } else {
            neighbors.extend_from_slice(&out_adj[u]);
            neighbors.extend_from_slice(&in_adj[u]);
        }
        let mut added = 0usize;
        let mut seen_nb = HashSet::new();
        for v in neighbors {
            if !seen_nb.insert(v) || v == u || selected.contains(&v) {
                continue;
            }
            if added < cap && selected.len() < CANVAS_MAX_NODES {
                selected.insert(v);
                queue.push_back(v);
                added += 1;
            } else {
                *hidden.entry(u).or_default() += 1;
            }
        }
    }

    // Fill remaining budget with any disconnected components (e.g. file-scope UML).
    if selected.len() < CANVAS_MAX_NODES {
        for nid in 0..n {
            if selected.len() >= CANVAS_MAX_NODES {
                break;
            }
            selected.insert(nid);
        }
    }
    (selected, hidden)
}

type BackEdgeMap = HashMap<usize, Vec<(usize, GraphEdgeKind)>>;

fn break_cycles(selected: &HashSet<usize>, roots: &[usize], edges: &[SimpleEdge]) -> (Vec<SimpleEdge>, BackEdgeMap) {
    let mut adj: HashMap<usize, Vec<SimpleEdge>> = HashMap::new();
    for &e in edges {
        adj.entry(e.from).or_default().push(e);
    }
    // 0 = unvisited, 1 = active stack, 2 = finished.
    let mut state: HashMap<usize, u8> = HashMap::new();
    let mut fwd = Vec::new();
    let mut back: HashMap<usize, Vec<(usize, GraphEdgeKind)>> = HashMap::new();

    let mut order: Vec<usize> = roots.iter().copied().filter(|id| selected.contains(id)).collect();
    let mut rest: Vec<usize> = selected.iter().copied().filter(|id| !order.contains(id)).collect();
    rest.sort_unstable();
    order.extend(rest);

    fn dfs(
        u: usize,
        adj: &HashMap<usize, Vec<SimpleEdge>>,
        state: &mut HashMap<usize, u8>,
        fwd: &mut Vec<SimpleEdge>,
        back: &mut HashMap<usize, Vec<(usize, GraphEdgeKind)>>,
    ) {
        state.insert(u, 1);
        if let Some(list) = adj.get(&u) {
            for &e in list {
                let st = state.get(&e.to).copied().unwrap_or(0);
                if st == 1 {
                    back.entry(u).or_default().push((e.to, e.kind));
                } else {
                    fwd.push(e);
                    if st == 0 {
                        dfs(e.to, adj, state, fwd, back);
                    }
                }
            }
        }
        state.insert(u, 2);
    }

    for start in order {
        if state.get(&start).copied().unwrap_or(0) == 0 {
            dfs(start, &adj, &mut state, &mut fwd, &mut back);
        }
    }
    (fwd, back)
}

fn assign_ranks(selected: &HashSet<usize>, fwd: &[SimpleEdge]) -> HashMap<usize, usize> {
    let mut in_deg: HashMap<usize, usize> = selected.iter().map(|&id| (id, 0)).collect();
    let mut out_adj: HashMap<usize, Vec<usize>> = HashMap::new();
    for &e in fwd {
        *in_deg.entry(e.to).or_default() += 1;
        out_adj.entry(e.from).or_default().push(e.to);
    }
    let mut q: VecDeque<usize> = in_deg.iter().filter(|&(_, &d)| d == 0).map(|(&id, _)| id).collect();
    let mut rank: HashMap<usize, usize> = selected.iter().map(|&id| (id, 0)).collect();
    while let Some(u) = q.pop_front() {
        let ru = rank[&u];
        if let Some(outs) = out_adj.get(&u) {
            for &v in outs {
                let rv = rank.entry(v).or_default();
                if *rv < ru + 1 {
                    *rv = ru + 1;
                }
                if let Some(d) = in_deg.get_mut(&v) {
                    *d = d.saturating_sub(1);
                    if *d == 0 {
                        q.push_back(v);
                    }
                }
            }
        }
    }
    // Pull source-only nodes down adjacent to their highest-placed target to shorten edges.
    let mut has_in: HashSet<usize> = HashSet::new();
    for &e in fwd {
        has_in.insert(e.to);
    }
    for &u in selected {
        if !has_in.contains(&u)
            && let Some(outs) = out_adj.get(&u)
            && let Some(min_child) = outs.iter().map(|v| rank[v]).min()
            && min_child > 1
        {
            rank.insert(u, min_child - 1);
        }
    }
    let min_r = rank.values().copied().min().unwrap_or(0);
    if min_r > 0 {
        for v in rank.values_mut() {
            *v -= min_r;
        }
    }
    rank
}

fn minimize_crossings(layers: &mut [Vec<usize>], fwd: &[SimpleEdge], ranks: &HashMap<usize, usize>) {
    if layers.len() < 2 {
        return;
    }
    let mut preds: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut succs: HashMap<usize, Vec<usize>> = HashMap::new();
    for &e in fwd {
        preds.entry(e.to).or_default().push(e.from);
        succs.entry(e.from).or_default().push(e.to);
    }
    for _ in 0..2 {
        for r in 1..layers.len() {
            reorder_layer(layers, r, r - 1, &preds, ranks);
        }
        for r in (0..layers.len() - 1).rev() {
            reorder_layer(layers, r, r + 1, &succs, ranks);
        }
    }
}

fn reorder_layer(
    layers: &mut [Vec<usize>],
    target_r: usize,
    ref_r: usize,
    adj: &HashMap<usize, Vec<usize>>,
    ranks: &HashMap<usize, usize>,
) {
    let ref_pos: HashMap<usize, usize> = layers[ref_r].iter().enumerate().map(|(i, &id)| (id, i)).collect();
    let cur_pos: HashMap<usize, usize> = layers[target_r].iter().enumerate().map(|(i, &id)| (id, i)).collect();
    layers[target_r].sort_by(|&a, &b| {
        let ba = barycenter(a, ref_r, adj, ranks, &ref_pos, cur_pos[&a]);
        let bb = barycenter(b, ref_r, adj, ranks, &ref_pos, cur_pos[&b]);
        ba.partial_cmp(&bb).unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.cmp(&b))
    });
}

fn barycenter(
    nid: usize,
    ref_r: usize,
    adj: &HashMap<usize, Vec<usize>>,
    ranks: &HashMap<usize, usize>,
    ref_pos: &HashMap<usize, usize>,
    fallback: usize,
) -> f64 {
    let Some(list) = adj.get(&nid) else { return fallback as f64 };
    let mut sum = 0usize;
    let mut cnt = 0usize;
    for &nb in list {
        if ranks.get(&nb).copied() == Some(ref_r)
            && let Some(&p) = ref_pos.get(&nb)
        {
            sum += p;
            cnt += 1;
        }
    }
    if cnt == 0 { fallback as f64 } else { sum as f64 / cnt as f64 }
}

fn spread_ports(lo: usize, hi: usize, count: usize) -> Vec<usize> {
    if count == 0 {
        return Vec::new();
    }
    let hi = hi.max(lo);
    if count == 1 || lo == hi {
        return vec![(lo + hi) / 2; count];
    }
    let span = hi - lo;
    (0..count).map(|i| lo + (span * i + (count - 1) / 2) / (count - 1)).collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum LaneKey {
    Short(usize),
    LongOut(usize),
    LongIn(usize),
}

#[derive(Clone, Copy)]
struct LaneReq {
    lo: usize,
    hi: usize,
    key: LaneKey,
}

/// Greedy interval packing with at least 1 empty cell separating unrelated horizontal bars
/// so distinct sources' fanout buses never merge into a single horizontal line.
fn pack_lanes(reqs: &[LaneReq]) -> (Vec<(LaneKey, usize)>, usize) {
    let mut order: Vec<usize> = (0..reqs.len()).collect();
    order.sort_by_key(|&i| (reqs[i].lo, reqs[i].hi, i));
    let mut lane_ends: Vec<usize> = Vec::new();
    let mut out = Vec::with_capacity(reqs.len());
    for i in order {
        let r = &reqs[i];
        let mut chosen = None;
        for (li, end) in lane_ends.iter_mut().enumerate() {
            if r.lo > *end + 1 {
                *end = r.hi;
                chosen = Some(li);
                break;
            }
        }
        let li = match chosen {
            Some(l) => l,
            None => {
                lane_ends.push(r.hi);
                lane_ends.len() - 1
            }
        };
        out.push((r.key, li));
    }
    (out, lane_ends.len())
}

enum CardRow {
    Text(String, CellStyle),
    Divider,
}

struct CardContent {
    width: usize,
    height: usize,
    is_root: bool,
    is_focused: bool,
    rows: Vec<CardRow>,
}

fn build_card(
    graph: &Graph,
    node: &GraphNode,
    is_root: bool,
    is_focused: bool,
    cycles: &[(usize, GraphEdgeKind)],
    capped: usize,
) -> CardContent {
    let max_inner = CARD_MAX_WIDTH - 2;
    let mut rows: Vec<CardRow> = Vec::new();

    let title_style = if is_focused {
        CellStyle::BoxTitleFocus
    } else if is_root {
        CellStyle::BoxTitleRoot
    } else {
        CellStyle::BoxTitle
    };

    let is_uml = matches!(graph.kind, GraphKind::Uml { .. });
    if is_uml && let Some(stereo) = stereotype(node.kind) {
        rows.push(CardRow::Text(stereo.into(), CellStyle::BoxDim));
    }

    let raw_name = if !node.candidates.is_empty() {
        node.name.as_str()
    } else if display_width_sanitized(&node.qualified_name) <= max_inner {
        node.qualified_name.as_str()
    } else {
        node.name.as_str()
    };
    let title = if is_root { format!("★ {raw_name}") } else { raw_name.to_string() };
    rows.push(CardRow::Text(clip_sanitized(&title, max_inner), title_style));

    if !node.candidates.is_empty() {
        rows.push(CardRow::Text(
            clip_sanitized(&format!("[{} candidates — o]", node.candidates.len()), max_inner),
            CellStyle::BoxWarn,
        ));
    } else if graph.kind == GraphKind::EntryPath {
        if let Some(ep) = &graph.entry_paths
            && let Some(route) = ep.routes.first()
        {
            if node.id == 0 {
                if node.external {
                    rows.push(CardRow::Text("[top-level]".into(), CellStyle::BoxDim));
                } else if let Some(t) = &node.target {
                    let base = t.rel_path.rsplit('/').next().unwrap_or(&t.rel_path);
                    rows.push(CardRow::Text(
                        clip_sanitized(&format!("{base}:{}", t.line + 1), max_inner),
                        CellStyle::BoxDim,
                    ));
                }
                let tag_style = if ep.is_fallback_roots { CellStyle::BoxWarn } else { CellStyle::BoxDim };
                rows.push(CardRow::Text(clip_sanitized(&format!("[{}]", route.head_tag), max_inner), tag_style));
            } else if let Some(hop) = route.hops.get(node.id - 1) {
                if let Some(site) = hop.active_site(None) {
                    let base = site.rel_path.rsplit('/').next().unwrap_or(&site.rel_path);
                    rows.push(CardRow::Text(
                        clip_sanitized(&format!("at {base}:{}", site.line + 1), max_inner),
                        CellStyle::BoxDim,
                    ));
                    if site.ambiguous {
                        rows.push(CardRow::Text("⚠ ambiguous".into(), CellStyle::BoxWarn));
                    }
                }
                if hop.sites.len() > 1 {
                    let plus = if hop.sites_truncated { "+" } else { "" };
                    rows.push(CardRow::Text(
                        clip_sanitized(&format!("[{}{plus} sites — o]", hop.sites.len()), max_inner),
                        CellStyle::BoxWarn,
                    ));
                } else if hop.sites_truncated && !hop.sites.is_empty() {
                    rows.push(CardRow::Text(
                        clip_sanitized(&format!("[{}+ sites]", hop.sites.len()), max_inner),
                        CellStyle::BoxWarn,
                    ));
                }
            }
        } else if let Some(t) = &node.target {
            let base = t.rel_path.rsplit('/').next().unwrap_or(&t.rel_path);
            rows.push(CardRow::Text(clip_sanitized(&format!("{base}:{}", t.line + 1), max_inner), CellStyle::BoxDim));
        }
    } else if node.external {
        rows.push(CardRow::Text("[external]".into(), CellStyle::BoxDim));
    } else if !is_uml && let Some(t) = &node.target {
        let base = t.rel_path.rsplit('/').next().unwrap_or(&t.rel_path);
        rows.push(CardRow::Text(clip_sanitized(&format!("{base}:{}", t.line + 1), max_inner), CellStyle::BoxDim));
    }

    if let GraphKind::Uml { detail, .. } = graph.kind {
        let cap = if is_focused { FOCUSED_MEMBER_CAP } else { UNFOCUSED_MEMBER_CAP };
        if detail == UmlDetail::All && !node.fields.is_empty() {
            rows.push(CardRow::Divider);
            push_members(&mut rows, &node.fields, cap, max_inner);
        }
        if detail != UmlDetail::Names && !node.methods.is_empty() {
            rows.push(CardRow::Divider);
            push_members(&mut rows, &node.methods, cap, max_inner);
        }
    }

    if !cycles.is_empty() {
        rows.push(CardRow::Divider);
        for &(tid, _) in cycles.iter().take(MAX_INLINE_CYCLES) {
            let tname = graph.nodes.get(tid).map(|n| n.name.as_str()).unwrap_or("?");
            rows.push(CardRow::Text(clip_sanitized(&format!("↻ -> {tname}"), max_inner), CellStyle::BoxCycle));
        }
        if cycles.len() > MAX_INLINE_CYCLES {
            rows.push(CardRow::Text(format!("… +{} cycles", cycles.len() - MAX_INLINE_CYCLES), CellStyle::BoxCycle));
        }
    }

    if capped > 0 {
        rows.push(CardRow::Text(clip_sanitized(&format!("[+{capped} hidden — o]"), max_inner), CellStyle::BoxWarn));
    }

    let inner_w = rows
        .iter()
        .map(|r| match r {
            CardRow::Text(s, _) => text::line_width(s, 4),
            CardRow::Divider => 0,
        })
        .max()
        .unwrap_or(0)
        .clamp(CARD_MIN_WIDTH - 2, max_inner);

    CardContent { width: inner_w + 2, height: rows.len() + 2, is_root, is_focused, rows }
}

fn push_members(rows: &mut Vec<CardRow>, members: &[MemberInfo], cap: usize, max_inner: usize) {
    for m in members.iter().take(cap) {
        let vis = m.visibility.uml_symbol();
        let body = if !m.signature.trim().is_empty() && m.signature.len() <= 80 { &m.signature } else { &m.name };
        rows.push(CardRow::Text(clip_sanitized(&format!("{vis} {body}"), max_inner), CellStyle::BoxBody));
    }
    if members.len() > cap {
        rows.push(CardRow::Text(format!("… +{} more", members.len() - cap), CellStyle::BoxDim));
    }
}

fn stereotype(kind: SymbolKind) -> Option<&'static str> {
    match kind {
        SymbolKind::Interface => Some("«interface»"),
        SymbolKind::Trait => Some("«trait»"),
        SymbolKind::Enum => Some("«enum»"),
        SymbolKind::Struct => Some("«struct»"),
        SymbolKind::Class => Some("«class»"),
        SymbolKind::Union => Some("«union»"),
        _ => None,
    }
}

fn display_width_sanitized(s: &str) -> usize {
    text::line_width(&text::sanitize_inline(s), 4)
}

fn clip_sanitized(s: &str, max_w: usize) -> String {
    let clean = text::sanitize_inline(s);
    if text::line_width(&clean, 4) <= max_w {
        return clean;
    }
    let limit = max_w.saturating_sub(1);
    let mut out = String::new();
    let mut w = 0;
    for ch in clean.chars() {
        let cw = text::cells(ch, w, 4);
        if w + cw > limit {
            break;
        }
        out.push(if ch == '\t' { ' ' } else { ch });
        w += cw;
    }
    if max_w > 0 {
        out.push('…');
    }
    out
}

struct EdgeGrid<'a> {
    width: usize,
    height: usize,
    occupied: &'a [bool],
    mask: Vec<u8>,
    heur: Vec<bool>,
    exact: Vec<bool>,
    arrow: Vec<Option<char>>,
}

impl<'a> EdgeGrid<'a> {
    fn new(width: usize, height: usize, occupied: &'a [bool]) -> Self {
        let len = width * height;
        EdgeGrid {
            width,
            height,
            occupied,
            mask: vec![0; len],
            heur: vec![false; len],
            exact: vec![false; len],
            arrow: vec![None; len],
        }
    }

    fn add(&mut self, x: usize, y: usize, bits: u8, heuristic: bool) {
        if x >= self.width || y >= self.height {
            return;
        }
        let idx = y * self.width + x;
        if self.occupied[idx] {
            return;
        }
        self.mask[idx] |= bits;
        if heuristic {
            self.heur[idx] = true;
        } else {
            self.exact[idx] = true;
        }
    }

    fn vline(&mut self, x: usize, y0: usize, y1: usize, heuristic: bool) {
        let (lo, hi) = if y0 <= y1 { (y0, y1) } else { (y1, y0) };
        if lo == hi {
            self.add(x, lo, BIT_UP | BIT_DOWN, heuristic);
            return;
        }
        for y in lo..=hi {
            let mut bits = 0;
            if y > lo {
                bits |= BIT_UP;
            }
            if y < hi {
                bits |= BIT_DOWN;
            }
            self.add(x, y, bits, heuristic);
        }
    }

    fn hline(&mut self, y: usize, x0: usize, x1: usize, heuristic: bool) {
        let (lo, hi) = if x0 <= x1 { (x0, x1) } else { (x1, x0) };
        if lo == hi {
            return;
        }
        for x in lo..=hi {
            let mut bits = 0;
            if x > lo {
                bits |= BIT_LEFT;
            }
            if x < hi {
                bits |= BIT_RIGHT;
            }
            self.add(x, y, bits, heuristic);
        }
    }

    fn set_arrow(&mut self, x: usize, y: usize, ch: char) {
        if x >= self.width || y >= self.height {
            return;
        }
        let idx = y * self.width + x;
        if !self.occupied[idx] {
            self.arrow[idx] = Some(ch);
        }
    }

    fn into_cells(self) -> Vec<CanvasCell> {
        const GLYPHS: [char; 16] = [' ', '╵', '╷', '│', '╴', '┘', '┐', '┤', '╶', '└', '┌', '├', '─', '┴', '┬', '┼'];
        let len = self.width * self.height;
        let mut out = vec![CanvasCell::default(); len];
        for (i, slot) in out.iter_mut().enumerate() {
            if let Some(a) = self.arrow[i] {
                *slot = CanvasCell { ch: a, style: CellStyle::EdgeArrow };
                continue;
            }
            let m = self.mask[i];
            if m == 0 {
                continue;
            }
            let dashed = self.heur[i] && !self.exact[i];
            let ch = if dashed && m == (BIT_UP | BIT_DOWN) {
                '┆'
            } else if dashed && m == (BIT_LEFT | BIT_RIGHT) {
                '┄'
            } else {
                GLYPHS[m as usize]
            };
            let style = if dashed { CellStyle::EdgeHeuristic } else { CellStyle::Edge };
            *slot = CanvasCell { ch, style };
        }
        out
    }
}

fn stamp_card(cells: &mut [CanvasCell], width: usize, height: usize, b: &NodeBox, c: &CardContent) {
    let (tl, tr, bl, br, hz, vt, ml, mr, bstyle) = if c.is_focused {
        ('┏', '┓', '┗', '┛', '━', '┃', '┣', '┫', CellStyle::BoxBorderFocus)
    } else if c.is_root {
        ('╔', '╗', '╚', '╝', '═', '║', '╟', '╢', CellStyle::BoxBorderRoot)
    } else {
        ('╭', '╮', '╰', '╯', '─', '│', '├', '┤', CellStyle::BoxBorder)
    };
    let mut put = |x: usize, y: usize, ch: char, style: CellStyle| {
        if x < width && y < height {
            cells[y * width + x] = CanvasCell { ch, style };
        }
    };
    let x1 = b.x + b.width - 1;
    let y1 = b.y + b.height - 1;
    put(b.x, b.y, tl, bstyle);
    put(x1, b.y, tr, bstyle);
    put(b.x, y1, bl, bstyle);
    put(x1, y1, br, bstyle);
    for x in (b.x + 1)..x1 {
        put(x, b.y, hz, bstyle);
        put(x, y1, hz, bstyle);
    }
    for (ri, row) in c.rows.iter().enumerate() {
        let y = b.y + 1 + ri;
        match row {
            CardRow::Divider => {
                put(b.x, y, ml, bstyle);
                put(x1, y, mr, bstyle);
                for x in (b.x + 1)..x1 {
                    put(x, y, '─', bstyle);
                }
            }
            CardRow::Text(s, st) => {
                put(b.x, y, vt, bstyle);
                put(x1, y, vt, bstyle);
                for x in (b.x + 1)..x1 {
                    put(x, y, ' ', CellStyle::BoxBody);
                }
                let mut cx = b.x + 1;
                for ch in s.chars() {
                    let cw = text::cells(ch, cx - (b.x + 1), 4);
                    if cw == 0 {
                        continue;
                    }
                    if cx + cw > x1 {
                        break;
                    }
                    put(cx, y, ch, *st);
                    if cw == 2 {
                        put(cx + 1, y, WIDE_CONT, *st);
                    }
                    cx += cw;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::model::{GraphEdge, NodeTarget};
    use crate::model::{LanguageId, Visibility};

    fn mk_node(id: usize, name: &str, kind: SymbolKind) -> GraphNode {
        GraphNode {
            id,
            symbol_id: Some(id as i64 + 1),
            name: name.into(),
            qualified_name: name.into(),
            kind,
            visibility: Visibility::Public,
            lang: LanguageId::Rust,
            target: Some(NodeTarget {
                rel_path: "src/lib.rs".into(),
                line: id as u32,
                col: 0,
                symbol_id: Some(id as i64 + 1),
            }),
            fields: Vec::new(),
            methods: Vec::new(),
            candidates: Vec::new(),
            external: false,
        }
    }

    fn mk_graph(nodes: Vec<GraphNode>, edges: Vec<(usize, usize)>) -> Graph {
        Graph {
            title: "Call Graph".into(),
            kind: GraphKind::CallGraph { dir: CallDir::Both },
            depth: 2,
            roots: vec![0],
            nodes,
            edges: edges
                .into_iter()
                .map(|(from, to)| GraphEdge {
                    from,
                    to,
                    kind: GraphEdgeKind::Calls,
                    label: None,
                    heuristic: false,
                    call_site: None,
                })
                .collect(),
            capped: HashMap::new(),
            notes: Vec::new(),
            exact_server: None,
            deepened: HashSet::new(),
            collapsed: HashSet::new(),
            entry_paths: None,
        }
    }

    #[test]
    fn diamond_and_long_edge_layout_has_no_overlapping_boxes() {
        let g = mk_graph(
            vec![
                mk_node(0, "main", SymbolKind::Function),
                mk_node(1, "left", SymbolKind::Function),
                mk_node(2, "right", SymbolKind::Function),
                mk_node(3, "sink", SymbolKind::Function),
            ],
            vec![(0, 1), (0, 2), (1, 3), (2, 3), (0, 3)],
        );
        let lay = CanvasLayout::build(&g, &HashSet::new(), Some(0));
        assert_eq!(lay.boxes.len(), 4);
        assert_eq!(lay.omitted_nodes, 0);
        assert_eq!(lay.back_edge_count, 0);
        for (i, a) in lay.boxes.iter().enumerate() {
            assert!(a.width <= CARD_MAX_WIDTH);
            assert!(a.x + a.width <= lay.width);
            assert!(a.y + a.height <= lay.height);
            for b in &lay.boxes[i + 1..] {
                let overlap =
                    a.x < b.x + b.width && b.x < a.x + a.width && a.y < b.y + b.height && b.y < a.y + a.height;
                assert!(!overlap, "boxes {a:?} and {b:?} overlap");
            }
        }
        assert_eq!(lay.box_for(0).unwrap().rank, 0);
        assert_eq!(lay.box_for(3).unwrap().rank, 2);
        // Hit-test finds the root node.
        let rb = lay.box_for(0).unwrap();
        assert_eq!(lay.node_at(rb.x + 1, rb.y + 1), Some(0));
    }

    #[test]
    fn cycles_and_24_node_budget_are_handled() {
        let mut nodes = Vec::new();
        let mut edges = Vec::new();
        for i in 0..35 {
            nodes.push(mk_node(i, &format!("fn_{i}"), SymbolKind::Function));
            if i > 0 {
                edges.push((i - 1, i));
            }
        }
        edges.push((2, 0)); // cycle back to root
        let g = mk_graph(nodes, edges);
        let lay = CanvasLayout::build(&g, &HashSet::new(), Some(0));
        assert_eq!(lay.boxes.len(), CANVAS_MAX_NODES);
        assert_eq!(lay.omitted_nodes, 11);
        assert!(lay.back_edge_count >= 1);
    }

    #[test]
    fn card_sanitizes_ansi_and_truncates_wide_names() {
        let hostile = "fn_\u{1b}[31mred\u{202e}_日本語関数名がとても長い名前です";
        let g = mk_graph(vec![mk_node(0, hostile, SymbolKind::Function)], vec![]);
        let lay = CanvasLayout::build(&g, &HashSet::new(), None);
        let b = &lay.boxes[0];
        assert!(b.width <= CARD_MAX_WIDTH);
        for y in 0..lay.height {
            for c in lay.row_slice(y) {
                assert_ne!(c.ch, '\u{1b}');
                assert_ne!(c.ch, '\u{202e}');
            }
        }
    }

    #[test]
    fn uml_members_expand_only_when_focused() {
        let mut n = mk_node(0, "Widget", SymbolKind::Struct);
        for i in 0..8 {
            n.fields.push(MemberInfo {
                name: format!("f{i}"),
                signature: format!("f{i}: u32"),
                kind: SymbolKind::Field,
                visibility: Visibility::Public,
                rel_path: "src/lib.rs".into(),
                line: i,
                col: 0,
            });
        }
        let mut g = mk_graph(vec![n], vec![]);
        g.kind = GraphKind::Uml { detail: UmlDetail::All, file_scope: false };
        let unfocused = CanvasLayout::build(&g, &HashSet::new(), None);
        let focused = CanvasLayout::build(&g, &HashSet::new(), Some(0));
        assert!(focused.boxes[0].height > unfocused.boxes[0].height);
    }

    #[test]
    fn entry_path_canvas_shows_one_plus_sites_without_chooser_hint() {
        use crate::graph::model::{CallSiteInfo, EntryHop, EntryPathData, EntryRoute};

        let mk_site = |line: u32| CallSiteInfo {
            rel_path: "src/main.c".into(),
            line,
            col: 4,
            edge_kind: GraphEdgeKind::Calls,
            qualifier: None,
            callee_name: "target".into(),
            ambiguous: false,
        };
        let render_text = |lay: &CanvasLayout| -> String {
            (0..lay.height)
                .map(|y| lay.row_slice(y).iter().filter(|c| c.ch != WIDE_CONT).map(|c| c.ch).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n")
        };
        let build_ep = |sites: Vec<CallSiteInfo>, sites_truncated: bool| -> CanvasLayout {
            let mut g = mk_graph(
                vec![mk_node(0, "main", SymbolKind::Function), mk_node(1, "target", SymbolKind::Function)],
                vec![(0, 1)],
            );
            g.kind = GraphKind::EntryPath;
            g.roots = vec![1];
            g.entry_paths = Some(EntryPathData {
                target_node: 1,
                partial_search: sites_truncated,
                is_fallback_roots: false,
                routes: vec![EntryRoute {
                    node_ids: vec![0, 1],
                    hops: vec![EntryHop { caller_node: 0, callee_node: 1, sites, sites_truncated, ambiguous: false }],
                    head_tag: "pinned".into(),
                    has_ambiguous_hop: false,
                    entry_tier: Some(0),
                    picker_rank: 0,
                }],
            });
            CanvasLayout::build(&g, &HashSet::new(), None)
        };

        let one_trunc = render_text(&build_ep(vec![mk_site(2)], true));
        assert!(one_trunc.contains("[1+ sites]"), "expected [1+ sites] badge:\n{one_trunc}");
        assert!(!one_trunc.contains("[1+ sites — o]"), "1+ sites must omit chooser hint:\n{one_trunc}");

        let one_exact = render_text(&build_ep(vec![mk_site(2)], false));
        assert!(!one_exact.contains("sites]"), "single exact site must not show sites badge:\n{one_exact}");

        let two_trunc = render_text(&build_ep(vec![mk_site(2), mk_site(5)], true));
        assert!(two_trunc.contains("[2+ sites — o]"), "expected [2+ sites — o] badge:\n{two_trunc}");
    }
}
