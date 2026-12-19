//! Focus graph builder (call graphs and UML type diagrams) and compact Unicode tree layout.
//!
//! Runs off the UI thread against pooled SQLite WAL readers ([`IndexReader`]). Every local
//! edge carries heuristic provenance; ambiguous callees with multiple definitions are never
//! silently collapsed to a single target.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::index::store::{IndexReader, StoredSymbol, StoredTypeRelation};
use crate::model::{EdgeKind, LanguageId, RelationKind, SymbolKind, Visibility};

pub const MIN_DEPTH: usize = 1;
pub const MAX_DEPTH: usize = 5;
pub const DEFAULT_DEPTH: usize = 2;
pub const DEFAULT_FANOUT: usize = 12;
pub const MAX_EXPANDED_FANOUT: usize = 64;
pub const MAX_NODES: usize = 256;
pub const MAX_MEMBERS_PER_TYPE: usize = 48;
/// Hard cap on flattened tree rows emitted by [`Graph::to_tree_rows`] to prevent
/// exponential blowup on dense DAGs and mutually connected type graphs.
pub const MAX_TREE_ROWS: usize = 4_096;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CallDir {
    Callers,
    Callees,
    #[default]
    Both,
}

impl CallDir {
    pub fn next(self) -> CallDir {
        match self {
            CallDir::Both => CallDir::Callees,
            CallDir::Callees => CallDir::Callers,
            CallDir::Callers => CallDir::Both,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            CallDir::Callers => "Callers",
            CallDir::Callees => "Callees",
            CallDir::Both => "Both",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UmlDetail {
    Names,
    #[default]
    Methods,
    All,
}

impl UmlDetail {
    pub fn next(self) -> UmlDetail {
        match self {
            UmlDetail::Names => UmlDetail::Methods,
            UmlDetail::Methods => UmlDetail::All,
            UmlDetail::All => UmlDetail::Names,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            UmlDetail::Names => "Names",
            UmlDetail::Methods => "Methods",
            UmlDetail::All => "All",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GraphKind {
    CallGraph { dir: CallDir },
    Uml { detail: UmlDetail, file_scope: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GraphEdgeKind {
    Calls,
    Branches,
    Extends,
    Implements,
    Composes,
    Aggregates,
}

impl GraphEdgeKind {
    pub fn from_relation(r: RelationKind) -> GraphEdgeKind {
        match r {
            RelationKind::Extends => GraphEdgeKind::Extends,
            RelationKind::Implements => GraphEdgeKind::Implements,
            RelationKind::Composes => GraphEdgeKind::Composes,
            RelationKind::Aggregates => GraphEdgeKind::Aggregates,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            GraphEdgeKind::Calls => "calls",
            GraphEdgeKind::Branches => "branches",
            GraphEdgeKind::Extends => "extends",
            GraphEdgeKind::Implements => "implements",
            GraphEdgeKind::Composes => "composes",
            GraphEdgeKind::Aggregates => "aggregates",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeTarget {
    pub rel_path: String,
    pub line: u32,
    pub col: u32,
    pub symbol_id: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemberInfo {
    pub name: String,
    pub signature: String,
    pub kind: SymbolKind,
    pub visibility: Visibility,
    pub rel_path: String,
    pub line: u32,
    pub col: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CandidateTarget {
    pub symbol_id: Option<i64>,
    pub name: String,
    pub qualified_name: String,
    pub kind: SymbolKind,
    pub rel_path: String,
    pub line: u32,
    pub col: u32,
    pub lang: LanguageId,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphNode {
    pub id: usize,
    pub symbol_id: Option<i64>,
    pub name: String,
    pub qualified_name: String,
    pub kind: SymbolKind,
    pub visibility: Visibility,
    pub lang: LanguageId,
    pub target: Option<NodeTarget>,
    pub fields: Vec<MemberInfo>,
    pub methods: Vec<MemberInfo>,
    /// Populated when a heuristic name lookup matched multiple definitions.
    pub candidates: Vec<CandidateTarget>,
    pub external: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphEdge {
    pub from: usize,
    pub to: usize,
    pub kind: GraphEdgeKind,
    pub label: Option<String>,
    pub heuristic: bool,
    pub call_site: Option<(String, u32, u32)>,
}

#[derive(Clone, Debug)]
pub struct Graph {
    pub title: String,
    pub kind: GraphKind,
    pub depth: usize,
    pub roots: Vec<usize>,
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<GraphEdge>,
    /// Extra hidden neighbors on a node due to fanout cap (`node_id -> omitted count`).
    pub capped: HashMap<usize, usize>,
    pub notes: Vec<String>,
    /// Set when the graph was built from a trusted language server (e.g. `"rust-analyzer"`).
    pub exact_server: Option<&'static str>,
}

#[derive(Clone, Debug)]
pub enum GraphRequest {
    CallGraph {
        name: String,
        rel_path: String,
        line: u32,
        col: u32,
        lang: LanguageId,
        symbol_id: Option<i64>,
        dir: CallDir,
        depth: usize,
        expanded: HashSet<usize>,
    },
    UmlSymbol {
        name: String,
        rel_path: String,
        line: u32,
        col: u32,
        lang: LanguageId,
        symbol_id: Option<i64>,
        detail: UmlDetail,
        depth: usize,
        expanded: HashSet<usize>,
    },
    UmlFile {
        rel_path: String,
        lang: LanguageId,
        detail: UmlDetail,
        depth: usize,
        expanded: HashSet<usize>,
    },
}

/// Visual styling class for one flattened row in the Compact Unicode Tree view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowKind {
    Section,
    Root,
    Node,
    Ambiguous,
    Cycle,
    Member,
    More,
}

/// One line rendered in the Drawer's `[Call Graph]` or `[UML Class Diagram]` tree view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphRow {
    pub text: String,
    pub detail: String,
    pub kind: RowKind,
    pub target: Option<NodeTarget>,
    /// Node to re-center on (`f`).
    pub focus_node: Option<usize>,
    /// Node whose capped fanout or ambiguous candidates can be expanded (`o`).
    pub expand_node: Option<usize>,
}

/// Dispatches a [`GraphRequest`] against `reader`.
pub fn build(reader: &IndexReader, req: &GraphRequest, cancel: &AtomicBool) -> Result<Graph, String> {
    match req {
        GraphRequest::CallGraph { name, rel_path, line, lang, symbol_id, dir, depth, expanded, .. } => {
            build_call_graph(reader, name, rel_path, *line, *lang, *symbol_id, *dir, *depth, expanded, cancel)
        }
        GraphRequest::UmlSymbol { name, rel_path, line, lang, symbol_id, detail, depth, expanded, .. } => {
            build_uml_symbol(reader, name, rel_path, *line, *lang, *symbol_id, *detail, *depth, expanded, cancel)
        }
        GraphRequest::UmlFile { rel_path, lang, detail, depth, expanded } => {
            build_uml_file(reader, rel_path, *lang, *detail, *depth, expanded, cancel)
        }
    }
}

struct Builder {
    nodes: Vec<GraphNode>,
    edges: Vec<GraphEdge>,
    by_sym_id: HashMap<i64, usize>,
    by_key: HashMap<(String, bool), usize>,
    edge_seen: HashSet<(usize, usize, GraphEdgeKind, Option<String>)>,
    capped: HashMap<usize, usize>,
    notes: Vec<String>,
    truncated_nodes: bool,
}

impl Builder {
    fn new() -> Self {
        Builder {
            nodes: Vec::new(),
            edges: Vec::new(),
            by_sym_id: HashMap::new(),
            by_key: HashMap::new(),
            edge_seen: HashSet::new(),
            capped: HashMap::new(),
            notes: Vec::new(),
            truncated_nodes: false,
        }
    }

    fn note_once(&mut self, msg: impl Into<String>) {
        let s = msg.into();
        if !self.notes.contains(&s) {
            self.notes.push(s);
        }
    }

    fn add_symbol(&mut self, s: &StoredSymbol) -> Option<usize> {
        if let Some(&id) = self.by_sym_id.get(&s.id) {
            return Some(id);
        }
        if self.nodes.len() >= MAX_NODES {
            self.truncated_nodes = true;
            return None;
        }
        let id = self.nodes.len();
        self.nodes.push(GraphNode {
            id,
            symbol_id: Some(s.id),
            name: s.name.clone(),
            qualified_name: s.qualified_name.clone(),
            kind: s.kind,
            visibility: s.visibility,
            lang: s.lang,
            target: Some(NodeTarget { rel_path: s.rel_path.clone(), line: s.line, col: s.col, symbol_id: Some(s.id) }),
            fields: Vec::new(),
            methods: Vec::new(),
            candidates: Vec::new(),
            external: false,
        });
        self.by_sym_id.insert(s.id, id);
        Some(id)
    }

    fn add_ambiguous(
        &mut self,
        name: &str,
        kind: SymbolKind,
        lang: LanguageId,
        cands: Vec<CandidateTarget>,
    ) -> Option<usize> {
        let key = (format!("ambig:{name}:{}", cands.len()), true);
        if let Some(&id) = self.by_key.get(&key) {
            return Some(id);
        }
        if self.nodes.len() >= MAX_NODES {
            self.truncated_nodes = true;
            return None;
        }
        let id = self.nodes.len();
        let target = cands.first().map(|c| NodeTarget {
            rel_path: c.rel_path.clone(),
            line: c.line,
            col: c.col,
            symbol_id: c.symbol_id,
        });
        self.nodes.push(GraphNode {
            id,
            symbol_id: None,
            name: name.to_string(),
            qualified_name: format!("{name} [{} candidates]", cands.len()),
            kind,
            visibility: Visibility::Unknown,
            lang,
            target,
            fields: Vec::new(),
            methods: Vec::new(),
            candidates: cands,
            external: false,
        });
        self.by_key.insert(key, id);
        Some(id)
    }

    fn add_external(
        &mut self,
        name: &str,
        kind: SymbolKind,
        lang: LanguageId,
        site: Option<(String, u32, u32)>,
    ) -> Option<usize> {
        let key = (format!("ext:{name}"), false);
        if let Some(&id) = self.by_key.get(&key) {
            return Some(id);
        }
        if self.nodes.len() >= MAX_NODES {
            self.truncated_nodes = true;
            return None;
        }
        let id = self.nodes.len();
        self.nodes.push(GraphNode {
            id,
            symbol_id: None,
            name: name.to_string(),
            qualified_name: name.to_string(),
            kind,
            visibility: Visibility::Unknown,
            lang,
            target: site.map(|(rel_path, line, col)| NodeTarget { rel_path, line, col, symbol_id: None }),
            fields: Vec::new(),
            methods: Vec::new(),
            candidates: Vec::new(),
            external: true,
        });
        self.by_key.insert(key, id);
        Some(id)
    }

    fn add_edge(
        &mut self,
        from: usize,
        to: usize,
        kind: GraphEdgeKind,
        label: Option<String>,
        call_site: Option<(String, u32, u32)>,
    ) {
        if !self.edge_seen.insert((from, to, kind, label.clone())) {
            return;
        }
        self.edges.push(GraphEdge { from, to, kind, label, heuristic: true, call_site });
    }
}

fn native_aliases(name: &str, lang: LanguageId) -> Vec<String> {
    let mut out = vec![name.to_string()];
    if lang.is_native_family() {
        match name.strip_prefix('_') {
            Some(bare) if !bare.is_empty() => out.push(bare.to_string()),
            _ => out.push(format!("_{name}")),
        }
    }
    out
}

fn lookup_symbols(
    reader: &IndexReader,
    name: &str,
    lang: LanguageId,
    limit: usize,
) -> Result<Vec<StoredSymbol>, String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for alias in native_aliases(name, lang) {
        let rows = reader.symbols_by_name(&alias, Some(lang), limit).map_err(|e| format!("index read failed: {e}"))?;
        for s in rows {
            if seen.insert(s.id) {
                out.push(s);
            }
        }
    }
    Ok(out)
}

fn pick_best_symbol(
    syms: &[StoredSymbol],
    rel_path: &str,
    line: u32,
    want_callable: bool,
    want_type: bool,
) -> Option<StoredSymbol> {
    syms.iter()
        .filter(|s| (!want_callable || s.kind.is_callable()) && (!want_type || s.kind.is_type()))
        .min_by_key(|s| {
            let same_file = s.rel_path != rel_path;
            let dist = if !same_file { s.line.abs_diff(line) } else { u32::MAX };
            (same_file, s.is_declaration, dist, s.rel_path.clone(), s.line)
        })
        .cloned()
}

#[allow(clippy::too_many_arguments)]
fn build_call_graph(
    reader: &IndexReader,
    name: &str,
    rel_path: &str,
    line: u32,
    lang: LanguageId,
    symbol_id: Option<i64>,
    dir: CallDir,
    depth: usize,
    expanded: &HashSet<usize>,
    cancel: &AtomicBool,
) -> Result<Graph, String> {
    let depth = depth.clamp(MIN_DEPTH, MAX_DEPTH);
    let root_sym = if let Some(id) = symbol_id {
        reader.symbol_by_id(id).map_err(|e| format!("index read failed: {e}"))?
    } else {
        let by_name = if !name.is_empty() { lookup_symbols(reader, name, lang, 32)? } else { Vec::new() };
        pick_best_symbol(&by_name, rel_path, line, true, false)
            .or_else(|| reader.enclosing_symbol(rel_path, line).ok().flatten().filter(|s| s.kind.is_callable()))
    };
    let Some(root_sym) = root_sym else {
        return Err(if name.is_empty() {
            "no indexed function or method under the cursor".into()
        } else {
            format!("no indexed callable symbol found for '{name}'")
        });
    };

    let mut b = Builder::new();
    let root_id = b.add_symbol(&root_sym).ok_or_else(|| "graph node limit reached".to_string())?;
    b.note_once("Heuristic (name match)");
    if matches!(root_sym.lang, LanguageId::Python | LanguageId::TypeScript | LanguageId::Tsx | LanguageId::JavaScript) {
        b.note_once("method calls are heuristic without a type checker");
    }

    // 1. Callees BFS.
    if matches!(dir, CallDir::Callees | CallDir::Both) {
        let mut queue: VecDeque<(usize, usize)> = VecDeque::from([(root_id, 0)]);
        let mut visited: HashSet<usize> = HashSet::from([root_id]);
        while let Some((nid, d)) = queue.pop_front() {
            if cancel.load(Ordering::Relaxed) {
                return Err("cancelled".into());
            }
            if d >= depth {
                continue;
            }
            let Some(sym_id) = b.nodes[nid].symbol_id else { continue };
            let node_lang = b.nodes[nid].lang;
            let node_rel = b.nodes[nid].target.as_ref().map(|t| t.rel_path.clone()).unwrap_or_default();
            let cap = if expanded.contains(&nid) { MAX_EXPANDED_FANOUT } else { DEFAULT_FANOUT };
            let raw_calls = reader.outgoing_calls(sym_id, cap * 4).map_err(|e| format!("index read failed: {e}"))?;
            let mut dedup = Vec::new();
            let mut seen_callee: HashSet<(String, Option<String>)> = HashSet::new();
            for c in raw_calls {
                if seen_callee.insert((c.callee.clone(), c.qualifier.clone())) {
                    dedup.push(c);
                }
            }
            if dedup.len() > cap {
                *b.capped.entry(nid).or_default() += dedup.len() - cap;
            }
            for call in dedup.into_iter().take(cap) {
                if cancel.load(Ordering::Relaxed) {
                    return Err("cancelled".into());
                }
                let edge_kind = match call.kind {
                    EdgeKind::Branch => GraphEdgeKind::Branches,
                    _ => GraphEdgeKind::Calls,
                };
                let site = Some((call.rel_path.clone(), call.line, call.col));
                let mut cands = lookup_symbols(reader, &call.callee, node_lang, 16)?;
                cands.retain(|s| s.kind.is_callable());
                // Prefer real definitions when both definitions and header prototypes exist.
                if cands.iter().any(|s| !s.is_declaration) {
                    cands.retain(|s| !s.is_declaration);
                }
                // Narrow by qualifier only for statically typed languages where qualifier names a type.
                let dynamic_lang = matches!(
                    node_lang,
                    LanguageId::Python | LanguageId::TypeScript | LanguageId::Tsx | LanguageId::JavaScript
                );
                if !dynamic_lang && let Some(q) = &call.qualifier {
                    let narrowed: Vec<StoredSymbol> =
                        cands.iter().filter(|s| s.owner_type.as_deref() == Some(q.as_str())).cloned().collect();
                    if !narrowed.is_empty() {
                        cands = narrowed;
                    }
                }
                // Same-file private C/asm definitions resolve locally.
                let same_file_priv: Vec<StoredSymbol> = cands
                    .iter()
                    .filter(|s| s.rel_path == node_rel && s.visibility == Visibility::Private)
                    .cloned()
                    .collect();
                if same_file_priv.len() == 1 {
                    cands = same_file_priv;
                }
                match cands.len() {
                    0 => {
                        if let Some(tid) = b.add_external(&call.callee, SymbolKind::Function, node_lang, site.clone()) {
                            b.add_edge(nid, tid, edge_kind, call.qualifier.clone(), site);
                        }
                    }
                    1 => {
                        if let Some(tid) = b.add_symbol(&cands[0]) {
                            b.add_edge(nid, tid, edge_kind, call.qualifier.clone(), site);
                            if visited.insert(tid) {
                                queue.push_back((tid, d + 1));
                            }
                        }
                    }
                    _ => {
                        let targets: Vec<CandidateTarget> = cands
                            .into_iter()
                            .map(|s| CandidateTarget {
                                symbol_id: Some(s.id),
                                name: s.name,
                                qualified_name: s.qualified_name,
                                kind: s.kind,
                                rel_path: s.rel_path,
                                line: s.line,
                                col: s.col,
                                lang: s.lang,
                            })
                            .collect();
                        if let Some(tid) = b.add_ambiguous(&call.callee, SymbolKind::Function, node_lang, targets) {
                            b.add_edge(nid, tid, edge_kind, call.qualifier.clone(), site);
                        }
                    }
                }
            }
        }
    }

    // 2. Callers BFS.
    if matches!(dir, CallDir::Callers | CallDir::Both) {
        let mut queue: VecDeque<(usize, usize)> = VecDeque::from([(root_id, 0)]);
        let mut visited: HashSet<usize> = HashSet::from([root_id]);
        while let Some((nid, d)) = queue.pop_front() {
            if cancel.load(Ordering::Relaxed) {
                return Err("cancelled".into());
            }
            if d >= depth {
                continue;
            }
            let callee_name = b.nodes[nid].name.clone();
            let node_lang = b.nodes[nid].lang;
            let cap = if expanded.contains(&nid) { MAX_EXPANDED_FANOUT } else { DEFAULT_FANOUT };
            let mut raw = Vec::new();
            for alias in native_aliases(&callee_name, node_lang) {
                let rows =
                    reader.incoming_calls(&alias, node_lang, cap * 4).map_err(|e| format!("index read failed: {e}"))?;
                raw.extend(rows);
            }
            // Deduplicate callers by enclosing symbol id (or top-level file+line).
            let mut seen_caller: HashSet<(Option<i64>, String, u32)> = HashSet::new();
            let mut unique = Vec::new();
            for inc in raw {
                let key = match &inc.caller {
                    Some(c) => (Some(c.id), String::new(), 0),
                    None => (None, inc.rel_path.clone(), inc.line),
                };
                if seen_caller.insert(key) {
                    unique.push(inc);
                }
            }
            if unique.len() > cap {
                *b.capped.entry(nid).or_default() += unique.len() - cap;
            }
            for inc in unique.into_iter().take(cap) {
                if cancel.load(Ordering::Relaxed) {
                    return Err("cancelled".into());
                }
                let edge_kind = match inc.kind {
                    EdgeKind::Branch => GraphEdgeKind::Branches,
                    _ => GraphEdgeKind::Calls,
                };
                let site = Some((inc.rel_path.clone(), inc.line, inc.col));
                let caller_id = match &inc.caller {
                    Some(sym) => b.add_symbol(sym),
                    None => b.add_external(
                        &format!("{}:{}", inc.rel_path, inc.line + 1),
                        SymbolKind::Module,
                        inc.lang,
                        site.clone(),
                    ),
                };
                if let Some(cid) = caller_id {
                    b.add_edge(cid, nid, edge_kind, inc.qualifier.clone(), site);
                    if inc.caller.is_some() && visited.insert(cid) {
                        queue.push_back((cid, d + 1));
                    }
                }
            }
        }
    }

    if b.truncated_nodes {
        b.note_once(format!("capped at {MAX_NODES} nodes"));
    }
    Ok(Graph {
        title: format!("Call Graph: {}", root_sym.qualified_name),
        kind: GraphKind::CallGraph { dir },
        depth,
        roots: vec![root_id],
        nodes: b.nodes,
        edges: b.edges,
        capped: b.capped,
        notes: b.notes,
        exact_server: None,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_uml_symbol(
    reader: &IndexReader,
    name: &str,
    rel_path: &str,
    line: u32,
    lang: LanguageId,
    symbol_id: Option<i64>,
    detail: UmlDetail,
    depth: usize,
    expanded: &HashSet<usize>,
    cancel: &AtomicBool,
) -> Result<Graph, String> {
    let depth = depth.clamp(MIN_DEPTH, MAX_DEPTH);
    let root_sym = if let Some(id) = symbol_id {
        reader.symbol_by_id(id).map_err(|e| format!("index read failed: {e}"))?
    } else {
        let by_name = if !name.is_empty() { lookup_symbols(reader, name, lang, 32)? } else { Vec::new() };
        pick_best_symbol(&by_name, rel_path, line, false, true).or_else(|| {
            reader.enclosing_symbol(rel_path, line).ok().flatten().and_then(|s| {
                if s.kind.is_type() {
                    Some(s)
                } else if let Some(owner) = &s.owner_type {
                    let owners = lookup_symbols(reader, owner, s.lang, 16).ok()?;
                    pick_best_symbol(&owners, rel_path, line, false, true)
                } else {
                    None
                }
            })
        })
    };
    let Some(root_sym) = root_sym else {
        return Err(if name.is_empty() {
            "no indexed type under the cursor — Space g shows all types in this file".into()
        } else {
            format!("no indexed type found for '{name}'")
        });
    };
    let title = format!("UML: {}", root_sym.qualified_name);
    build_uml_from_roots(reader, vec![root_sym], title, detail, false, depth, expanded, cancel)
}

fn build_uml_file(
    reader: &IndexReader,
    rel_path: &str,
    lang: LanguageId,
    detail: UmlDetail,
    depth: usize,
    expanded: &HashSet<usize>,
    cancel: &AtomicBool,
) -> Result<Graph, String> {
    let depth = depth.clamp(MIN_DEPTH, MAX_DEPTH);
    let syms = reader.symbols_in_file(rel_path).map_err(|e| format!("index read failed: {e}"))?;
    let types: Vec<StoredSymbol> = syms.into_iter().filter(|s| s.kind.is_type() && !s.is_declaration).collect();
    if types.is_empty() {
        return Err(format!("no indexed types in {rel_path}"));
    }
    let _ = lang;
    let title = format!("UML: {rel_path}");
    build_uml_from_roots(reader, types, title, detail, true, depth, expanded, cancel)
}

#[allow(clippy::too_many_arguments)]
fn build_uml_from_roots(
    reader: &IndexReader,
    roots_syms: Vec<StoredSymbol>,
    title: String,
    detail: UmlDetail,
    file_scope: bool,
    depth: usize,
    expanded: &HashSet<usize>,
    cancel: &AtomicBool,
) -> Result<Graph, String> {
    let mut b = Builder::new();
    b.note_once("Heuristic (name match)");
    let mut roots = Vec::new();
    let mut queue: VecDeque<(usize, usize)> = VecDeque::new();
    let mut visited: HashSet<usize> = HashSet::new();
    for s in &roots_syms {
        if let Some(id) = b.add_symbol(s) {
            roots.push(id);
            if visited.insert(id) {
                queue.push_back((id, 0));
            }
        }
    }

    let mut members_loaded: HashSet<usize> = HashSet::new();
    while let Some((nid, d)) = queue.pop_front() {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        let node_lang = b.nodes[nid].lang;
        if node_lang == LanguageId::Go {
            b.note_once("Go implements: requires :trust gopls");
        }
        if members_loaded.insert(nid) {
            populate_members(reader, &mut b.nodes[nid])?;
        }
        if d >= depth {
            continue;
        }
        let name = b.nodes[nid].name.clone();
        let sym_id = b.nodes[nid].symbol_id;
        let cap = if expanded.contains(&nid) { MAX_EXPANDED_FANOUT } else { DEFAULT_FANOUT };

        // Outgoing relations: extends, implements, composes, aggregates.
        let outgoing = reader
            .type_relations_from(&name, sym_id, node_lang, cap + 16)
            .map_err(|e| format!("index read failed: {e}"))?;
        let outgoing = dedup_relations(outgoing);
        if outgoing.len() > cap {
            *b.capped.entry(nid).or_default() += outgoing.len() - cap;
        }
        for rel in outgoing.into_iter().take(cap) {
            if cancel.load(Ordering::Relaxed) {
                return Err("cancelled".into());
            }
            let tid = resolve_type_node(reader, &mut b, &rel.target_type, node_lang, &rel)?;
            if let Some(tid) = tid {
                let edge_kind = GraphEdgeKind::from_relation(rel.kind);
                b.add_edge(nid, tid, edge_kind, rel.field_name.clone(), Some((rel.rel_path.clone(), rel.line, 0)));
                if !b.nodes[tid].external && b.nodes[tid].candidates.is_empty() && visited.insert(tid) {
                    queue.push_back((tid, d + 1));
                }
            }
        }

        // Incoming inheritance/implementation relations (subclasses & implementors).
        let incoming =
            reader.type_relations_to(&name, node_lang, cap + 16).map_err(|e| format!("index read failed: {e}"))?;
        let incoming: Vec<StoredTypeRelation> = dedup_relations(incoming)
            .into_iter()
            .filter(|r| matches!(r.kind, RelationKind::Extends | RelationKind::Implements))
            .collect();
        if incoming.len() > cap {
            *b.capped.entry(nid).or_default() += incoming.len() - cap;
        }
        for rel in incoming.into_iter().take(cap) {
            if cancel.load(Ordering::Relaxed) {
                return Err("cancelled".into());
            }
            let sid = if let Some(source_id) = rel.source_sym_id {
                match reader.symbol_by_id(source_id).map_err(|e| format!("index read failed: {e}"))? {
                    Some(s) => b.add_symbol(&s),
                    None => resolve_type_node(reader, &mut b, &rel.source_type, node_lang, &rel)?,
                }
            } else {
                resolve_type_node(reader, &mut b, &rel.source_type, node_lang, &rel)?
            };
            if let Some(sid) = sid {
                let edge_kind = GraphEdgeKind::from_relation(rel.kind);
                b.add_edge(sid, nid, edge_kind, None, Some((rel.rel_path.clone(), rel.line, 0)));
                if !b.nodes[sid].external && b.nodes[sid].candidates.is_empty() && visited.insert(sid) {
                    queue.push_back((sid, d + 1));
                }
            }
        }
    }

    // Load members for leaf nodes discovered at the final depth too.
    for nid in 0..b.nodes.len() {
        if !b.nodes[nid].external && b.nodes[nid].candidates.is_empty() && members_loaded.insert(nid) {
            let _ = populate_members(reader, &mut b.nodes[nid]);
        }
    }

    if b.truncated_nodes {
        b.note_once(format!("capped at {MAX_NODES} nodes"));
    }
    Ok(Graph {
        title,
        kind: GraphKind::Uml { detail, file_scope },
        depth,
        roots,
        nodes: b.nodes,
        edges: b.edges,
        capped: b.capped,
        notes: b.notes,
        exact_server: None,
    })
}

fn populate_members(reader: &IndexReader, node: &mut GraphNode) -> Result<(), String> {
    let rows = reader
        .type_members(&node.name, node.symbol_id, node.lang, MAX_MEMBERS_PER_TYPE)
        .map_err(|e| format!("index read failed: {e}"))?;
    let mut seen_field = HashSet::new();
    let mut seen_method = HashSet::new();
    for s in rows {
        if Some(s.id) == node.symbol_id {
            continue;
        }
        let m = MemberInfo {
            name: s.name.clone(),
            signature: s.signature,
            kind: s.kind,
            visibility: s.visibility,
            rel_path: s.rel_path,
            line: s.line,
            col: s.col,
        };
        match s.kind {
            SymbolKind::Field | SymbolKind::EnumMember | SymbolKind::Constant if seen_field.insert(m.name.clone()) => {
                node.fields.push(m);
            }
            SymbolKind::Method | SymbolKind::Function if seen_method.insert((m.name.clone(), s.is_declaration)) => {
                node.methods.push(m);
            }
            _ => {}
        }
    }
    Ok(())
}

fn dedup_relations(rels: Vec<StoredTypeRelation>) -> Vec<StoredTypeRelation> {
    let mut seen: HashSet<(String, String, RelationKind, Option<String>)> = HashSet::new();
    let mut out = Vec::new();
    for r in rels {
        if seen.insert((r.source_type.clone(), r.target_type.clone(), r.kind, r.field_name.clone())) {
            out.push(r);
        }
    }
    out
}

fn resolve_type_node(
    reader: &IndexReader,
    b: &mut Builder,
    type_name: &str,
    lang: LanguageId,
    rel: &StoredTypeRelation,
) -> Result<Option<usize>, String> {
    let mut cands = lookup_symbols(reader, type_name, lang, 16)?;
    cands.retain(|s| s.kind.is_type());
    if cands.iter().any(|s| !s.is_declaration) {
        cands.retain(|s| !s.is_declaration);
    }
    match cands.len() {
        0 => Ok(b.add_external(type_name, SymbolKind::Struct, lang, Some((rel.rel_path.clone(), rel.line, 0)))),
        1 => Ok(b.add_symbol(&cands[0])),
        _ => {
            // Prefer a same-file definition when unambiguous there.
            let same_file: Vec<StoredSymbol> = cands.iter().filter(|s| s.rel_path == rel.rel_path).cloned().collect();
            if same_file.len() == 1 {
                return Ok(b.add_symbol(&same_file[0]));
            }
            let targets: Vec<CandidateTarget> = cands
                .into_iter()
                .map(|s| CandidateTarget {
                    symbol_id: Some(s.id),
                    name: s.name,
                    qualified_name: s.qualified_name,
                    kind: s.kind,
                    rel_path: s.rel_path,
                    line: s.line,
                    col: s.col,
                    lang: s.lang,
                })
                .collect();
            Ok(b.add_ambiguous(type_name, SymbolKind::Struct, lang, targets))
        }
    }
}

// ----- Compact Unicode Tree Renderer ---------------------------------------------------

impl Graph {
    /// Flattens the graph into a Compact Unicode Tree suitable for narrow (`>= 60` cols)
    /// panes with zero edge overlap, cycle markers, DAG dedup (`(see above)`), a hard
    /// [`MAX_TREE_ROWS`] cap, and expandable ambiguous/capped rows.
    pub fn to_tree_rows(&self, expanded: &HashSet<usize>) -> Vec<GraphRow> {
        let mut out_adj: Vec<Vec<&GraphEdge>> = vec![Vec::new(); self.nodes.len()];
        let mut in_adj: Vec<Vec<&GraphEdge>> = vec![Vec::new(); self.nodes.len()];
        for e in &self.edges {
            if e.from < out_adj.len() {
                out_adj[e.from].push(e);
            }
            if e.to < in_adj.len() {
                in_adj[e.to].push(e);
            }
        }
        let mut out = Vec::new();
        let mut capped_rows = false;
        match self.kind {
            GraphKind::CallGraph { dir } => {
                for &root in &self.roots {
                    if root >= self.nodes.len() || out.len() >= MAX_TREE_ROWS {
                        capped_rows = out.len() >= MAX_TREE_ROWS;
                        break;
                    }
                    let node = &self.nodes[root];
                    out.push(GraphRow {
                        text: format!("● {} {}", node.kind.label(), node.qualified_name),
                        detail: node_loc(node),
                        kind: RowKind::Root,
                        target: node.target.clone(),
                        focus_node: Some(root),
                        expand_node: None,
                    });
                    if matches!(dir, CallDir::Callees | CallDir::Both) && !capped_rows {
                        if dir == CallDir::Both {
                            out.push(section_row("Callees (outgoing)"));
                        }
                        let mut path = HashSet::from([root]);
                        let mut seen = HashSet::from([root]);
                        self.walk_calls(
                            root,
                            true,
                            0,
                            "",
                            expanded,
                            &out_adj,
                            &mut path,
                            &mut seen,
                            &mut out,
                            &mut capped_rows,
                        );
                    }
                    if matches!(dir, CallDir::Callers | CallDir::Both) && !capped_rows {
                        if dir == CallDir::Both {
                            out.push(section_row("Callers (incoming)"));
                        }
                        let mut path = HashSet::from([root]);
                        let mut seen = HashSet::from([root]);
                        self.walk_calls(
                            root,
                            false,
                            0,
                            "",
                            expanded,
                            &in_adj,
                            &mut path,
                            &mut seen,
                            &mut out,
                            &mut capped_rows,
                        );
                    }
                }
            }
            GraphKind::Uml { detail, .. } => {
                let mut seen = HashSet::new();
                for &root in &self.roots {
                    if root >= self.nodes.len() || out.len() >= MAX_TREE_ROWS {
                        capped_rows = out.len() >= MAX_TREE_ROWS;
                        break;
                    }
                    let mut path = HashSet::from([root]);
                    seen.insert(root);
                    self.walk_uml(
                        root,
                        detail,
                        0,
                        "",
                        expanded,
                        &out_adj,
                        &in_adj,
                        &mut path,
                        &mut seen,
                        &mut out,
                        &mut capped_rows,
                    );
                }
            }
        }
        if capped_rows {
            out.push(GraphRow {
                text: format!("… tree capped at {MAX_TREE_ROWS} rows (press - to reduce depth)"),
                detail: String::new(),
                kind: RowKind::Section,
                target: None,
                focus_node: None,
                expand_node: None,
            });
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_calls(
        &self,
        nid: usize,
        outgoing: bool,
        depth: usize,
        prefix: &str,
        expanded: &HashSet<usize>,
        adj: &[Vec<&GraphEdge>],
        path: &mut HashSet<usize>,
        seen: &mut HashSet<usize>,
        out: &mut Vec<GraphRow>,
        capped_rows: &mut bool,
    ) {
        if depth >= self.depth || *capped_rows {
            return;
        }
        let edges = adj.get(nid).map(Vec::as_slice).unwrap_or(&[]);
        let capped = self.capped.get(&nid).copied().unwrap_or(0);
        let total = edges.len() + usize::from(capped > 0);
        if total == 0 && depth == 0 {
            if out.len() >= MAX_TREE_ROWS {
                *capped_rows = true;
                return;
            }
            out.push(GraphRow {
                text: format!("{prefix}  (none)"),
                detail: String::new(),
                kind: RowKind::Section,
                target: None,
                focus_node: None,
                expand_node: None,
            });
            return;
        }
        for (i, edge) in edges.iter().enumerate() {
            if out.len() >= MAX_TREE_ROWS {
                *capped_rows = true;
                return;
            }
            let last = i + 1 == total;
            let branch = if last { "└── " } else { "├── " };
            let next_prefix = format!("{prefix}{}", if last { "    " } else { "│   " });
            let child_id = if outgoing { edge.to } else { edge.from };
            let Some(child) = self.nodes.get(child_id) else { continue };
            let arrow = match (outgoing, !child.candidates.is_empty()) {
                (true, true) => "┄→",
                (true, false) => "→",
                (false, true) => "┄←",
                (false, false) => "←",
            };
            if path.contains(&child_id) {
                out.push(GraphRow {
                    text: format!("{prefix}{branch}{arrow} ↻ -> {}", child.qualified_name),
                    detail: "cycle".into(),
                    kind: RowKind::Cycle,
                    target: child.target.clone(),
                    focus_node: Some(child_id),
                    expand_node: None,
                });
                continue;
            }
            if !child.candidates.is_empty() {
                let open = expanded.contains(&child_id);
                let hint = if open { "o:collapse" } else { "o:expand candidates" };
                out.push(GraphRow {
                    text: format!("{prefix}{branch}{arrow} {}", child.qualified_name),
                    detail: format!("Heuristic · {hint}"),
                    kind: RowKind::Ambiguous,
                    target: child.target.clone(),
                    focus_node: None,
                    expand_node: Some(child_id),
                });
                if open {
                    for (ci, cand) in child.candidates.iter().enumerate() {
                        if out.len() >= MAX_TREE_ROWS {
                            *capped_rows = true;
                            return;
                        }
                        let clast = ci + 1 == child.candidates.len();
                        let cbranch = if clast { "└── " } else { "├── " };
                        out.push(GraphRow {
                            text: format!("{next_prefix}{cbranch}? {} {}", cand.kind.label(), cand.qualified_name),
                            detail: format!("{}:{}", cand.rel_path, cand.line + 1),
                            kind: RowKind::Node,
                            target: Some(NodeTarget {
                                rel_path: cand.rel_path.clone(),
                                line: cand.line,
                                col: cand.col,
                                symbol_id: cand.symbol_id,
                            }),
                            focus_node: None,
                            expand_node: None,
                        });
                    }
                }
                continue;
            }
            let already_expanded = !child.external && !seen.insert(child_id);
            let qual = edge.label.as_deref().map(|q| format!(" via {q}")).unwrap_or_default();
            let mut detail = if child.external {
                edge.call_site
                    .as_ref()
                    .map(|(p, l, _)| format!("{p}:{} (external)", l + 1))
                    .unwrap_or_else(|| "external".into())
            } else {
                node_loc(child)
            };
            if already_expanded && depth + 1 < self.depth && !adj.get(child_id).is_none_or(Vec::is_empty) {
                if !detail.is_empty() {
                    detail.push_str(" · ");
                }
                detail.push_str("see above");
            }
            out.push(GraphRow {
                text: format!("{prefix}{branch}{arrow} {}{qual}", child.qualified_name),
                detail,
                kind: RowKind::Node,
                target: child.target.clone(),
                focus_node: (!child.external).then_some(child_id),
                expand_node: None,
            });
            if !child.external && !already_expanded {
                path.insert(child_id);
                self.walk_calls(
                    child_id,
                    outgoing,
                    depth + 1,
                    &next_prefix,
                    expanded,
                    adj,
                    path,
                    seen,
                    out,
                    capped_rows,
                );
                path.remove(&child_id);
            }
        }
        if capped > 0 && !*capped_rows {
            if out.len() >= MAX_TREE_ROWS {
                *capped_rows = true;
                return;
            }
            out.push(GraphRow {
                text: format!("{prefix}└── … {capped} more (press o to expand)"),
                detail: String::new(),
                kind: RowKind::More,
                target: None,
                focus_node: None,
                expand_node: Some(nid),
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_uml(
        &self,
        nid: usize,
        detail: UmlDetail,
        depth: usize,
        prefix: &str,
        expanded: &HashSet<usize>,
        out_adj: &[Vec<&GraphEdge>],
        in_adj: &[Vec<&GraphEdge>],
        path: &mut HashSet<usize>,
        seen: &mut HashSet<usize>,
        out: &mut Vec<GraphRow>,
        capped_rows: &mut bool,
    ) {
        if *capped_rows {
            return;
        }
        let Some(node) = self.nodes.get(nid) else { return };
        if depth == 0 {
            if out.len() >= MAX_TREE_ROWS {
                *capped_rows = true;
                return;
            }
            out.push(GraphRow {
                text: format!("◆ {} {}", node.kind.label(), node.qualified_name),
                detail: node_loc(node),
                kind: RowKind::Root,
                target: node.target.clone(),
                focus_node: Some(nid),
                expand_node: None,
            });
        }
        let show_fields = detail == UmlDetail::All;
        let show_methods = matches!(detail, UmlDetail::Methods | UmlDetail::All);
        let rel_edges: Vec<(bool, &GraphEdge)> = if depth < self.depth {
            let mut v = Vec::new();
            for &e in out_adj.get(nid).map(Vec::as_slice).unwrap_or(&[]) {
                v.push((true, e));
            }
            for &e in in_adj.get(nid).map(Vec::as_slice).unwrap_or(&[]) {
                if matches!(e.kind, GraphEdgeKind::Extends | GraphEdgeKind::Implements) {
                    v.push((false, e));
                }
            }
            v
        } else {
            Vec::new()
        };
        let capped = if depth < self.depth { self.capped.get(&nid).copied().unwrap_or(0) } else { 0 };
        let field_count = if show_fields { node.fields.len() } else { 0 };
        let method_count = if show_methods { node.methods.len() } else { 0 };
        let total = field_count + method_count + rel_edges.len() + usize::from(capped > 0);
        let mut idx = 0usize;

        if show_fields {
            for f in &node.fields {
                if out.len() >= MAX_TREE_ROWS {
                    *capped_rows = true;
                    return;
                }
                idx += 1;
                let branch = if idx == total { "└── " } else { "├── " };
                let vis = f.visibility.uml_symbol();
                out.push(GraphRow {
                    text: format!("{prefix}{branch}{vis} {}", f.signature),
                    detail: format!("{}:{}", f.rel_path, f.line + 1),
                    kind: RowKind::Member,
                    target: Some(NodeTarget {
                        rel_path: f.rel_path.clone(),
                        line: f.line,
                        col: f.col,
                        symbol_id: None,
                    }),
                    focus_node: None,
                    expand_node: None,
                });
            }
        }
        if show_methods {
            for m in &node.methods {
                if out.len() >= MAX_TREE_ROWS {
                    *capped_rows = true;
                    return;
                }
                idx += 1;
                let branch = if idx == total { "└── " } else { "├── " };
                let vis = m.visibility.uml_symbol();
                out.push(GraphRow {
                    text: format!("{prefix}{branch}{vis} {}", m.signature),
                    detail: format!("{}:{}", m.rel_path, m.line + 1),
                    kind: RowKind::Member,
                    target: Some(NodeTarget {
                        rel_path: m.rel_path.clone(),
                        line: m.line,
                        col: m.col,
                        symbol_id: None,
                    }),
                    focus_node: None,
                    expand_node: None,
                });
            }
        }
        for (outgoing, edge) in rel_edges {
            if out.len() >= MAX_TREE_ROWS {
                *capped_rows = true;
                return;
            }
            idx += 1;
            let last = idx == total;
            let branch = if last { "└── " } else { "├── " };
            let next_prefix = format!("{prefix}{}", if last { "    " } else { "│   " });
            let other_id = if outgoing { edge.to } else { edge.from };
            let Some(other) = self.nodes.get(other_id) else { continue };
            let rel_tag = match (outgoing, edge.kind) {
                (true, GraphEdgeKind::Extends) => "◁── extends",
                (true, GraphEdgeKind::Implements) => "◁┄┄ implements",
                (true, GraphEdgeKind::Composes) => "◆── composes",
                (true, GraphEdgeKind::Aggregates) => "◇┄┄ aggregates",
                (false, GraphEdgeKind::Extends) => "──▷ extended by",
                (false, GraphEdgeKind::Implements) => "┄┄▷ implemented by",
                _ => "──",
            };
            let field_label = edge.label.as_deref().map(|f| format!(" ({f})")).unwrap_or_default();
            if path.contains(&other_id) {
                out.push(GraphRow {
                    text: format!("{prefix}{branch}{rel_tag} ↻ -> {}{field_label}", other.qualified_name),
                    detail: "cycle".into(),
                    kind: RowKind::Cycle,
                    target: other.target.clone(),
                    focus_node: Some(other_id),
                    expand_node: None,
                });
                continue;
            }
            if !other.candidates.is_empty() {
                let open = expanded.contains(&other_id);
                let hint = if open { "o:collapse" } else { "o:expand candidates" };
                out.push(GraphRow {
                    text: format!("{prefix}{branch}{rel_tag} {}{field_label}", other.qualified_name),
                    detail: format!("Heuristic · {hint}"),
                    kind: RowKind::Ambiguous,
                    target: other.target.clone(),
                    focus_node: None,
                    expand_node: Some(other_id),
                });
                if open {
                    for (ci, cand) in other.candidates.iter().enumerate() {
                        if out.len() >= MAX_TREE_ROWS {
                            *capped_rows = true;
                            return;
                        }
                        let clast = ci + 1 == other.candidates.len();
                        let cbranch = if clast { "└── " } else { "├── " };
                        out.push(GraphRow {
                            text: format!("{next_prefix}{cbranch}? {} {}", cand.kind.label(), cand.qualified_name),
                            detail: format!("{}:{}", cand.rel_path, cand.line + 1),
                            kind: RowKind::Node,
                            target: Some(NodeTarget {
                                rel_path: cand.rel_path.clone(),
                                line: cand.line,
                                col: cand.col,
                                symbol_id: cand.symbol_id,
                            }),
                            focus_node: None,
                            expand_node: None,
                        });
                    }
                }
                continue;
            }
            let already_expanded = !other.external && !seen.insert(other_id);
            let mut loc_detail = node_loc(other);
            if already_expanded {
                if !loc_detail.is_empty() {
                    loc_detail.push_str(" · ");
                }
                loc_detail.push_str("see above");
            }
            out.push(GraphRow {
                text: format!("{prefix}{branch}{rel_tag} {} {}{field_label}", other.kind.label(), other.qualified_name),
                detail: loc_detail,
                kind: RowKind::Node,
                target: other.target.clone(),
                focus_node: (!other.external).then_some(other_id),
                expand_node: None,
            });
            if !other.external && !already_expanded {
                path.insert(other_id);
                self.walk_uml(
                    other_id,
                    detail,
                    depth + 1,
                    &next_prefix,
                    expanded,
                    out_adj,
                    in_adj,
                    path,
                    seen,
                    out,
                    capped_rows,
                );
                path.remove(&other_id);
            }
        }
        if capped > 0 && !*capped_rows {
            if out.len() >= MAX_TREE_ROWS {
                *capped_rows = true;
                return;
            }
            out.push(GraphRow {
                text: format!("{prefix}└── … {capped} more (press o to expand)"),
                detail: String::new(),
                kind: RowKind::More,
                target: None,
                focus_node: None,
                expand_node: Some(nid),
            });
        }
    }
}

fn section_row(title: &str) -> GraphRow {
    GraphRow {
        text: format!("── {title} ──"),
        detail: String::new(),
        kind: RowKind::Section,
        target: None,
        focus_node: None,
        expand_node: None,
    }
}

fn node_loc(node: &GraphNode) -> String {
    match &node.target {
        Some(t) if node.external => format!("{}:{} (external)", t.rel_path, u64::from(t.line) + 1),
        Some(t) => format!("{}:{}", t.rel_path, u64::from(t.line) + 1),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::store::{IndexedFile, Store};
    use crate::nav::buffer::DiskStamp;
    use crate::syntax::{extract, languages};

    fn index_files(files: &[(&str, &str)]) -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in(dir.path(), 2).unwrap();
        let mut w = store.writer().unwrap();
        let mut batch = Vec::new();
        for (rel, src) in files {
            let lang = languages::detect(std::path::Path::new(rel), src.as_bytes());
            let tree = languages::parse(lang, src.as_bytes()).unwrap();
            let fx = extract::extract(lang, &tree, src.as_bytes(), &extract::ExtractOptions::default());
            batch.push(IndexedFile {
                rel_path: (*rel).into(),
                lang,
                stamp: DiskStamp { mtime_ns: 1, size: src.len() as u64 },
                line_count: src.lines().count().max(1) as u32,
                extract: fx,
            });
        }
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
        (dir, store)
    }

    #[test]
    fn call_graph_handles_cycles_ambiguity_and_both_directions() {
        let (_dir, store) = index_files(&[
            ("a.rs", "fn entry() { mid(); }\nfn mid() { leaf(); dup(); }\nfn leaf() { mid(); }\n"),
            ("b.rs", "fn dup() {}\n"),
            ("c.rs", "fn dup() {}\n"),
        ]);
        let reader = store.reader();
        let cancel = AtomicBool::new(false);
        let req = GraphRequest::CallGraph {
            name: "mid".into(),
            rel_path: "a.rs".into(),
            line: 1,
            col: 3,
            lang: LanguageId::Rust,
            symbol_id: None,
            dir: CallDir::Both,
            depth: 3,
            expanded: HashSet::new(),
        };
        let g = build(&reader, &req, &cancel).unwrap();
        let rows = g.to_tree_rows(&HashSet::new());
        let joined: String = rows.iter().map(|r| r.text.as_str()).collect::<Vec<_>>().join("\n");
        assert!(joined.contains("mid"), "{joined}");
        assert!(joined.contains("entry"), "{joined}");
        assert!(joined.contains("leaf"), "{joined}");
        assert!(joined.contains("↻ -> mid"), "expected cycle marker:\n{joined}");
        assert!(joined.contains("dup [2 candidates]"), "ambiguous callee must not collapse:\n{joined}");

        // Expanding the ambiguous node reveals both candidate files.
        let ambig_id = rows.iter().find(|r| r.kind == RowKind::Ambiguous).and_then(|r| r.expand_node).unwrap();
        let expanded = HashSet::from([ambig_id]);
        let rows2 = g.to_tree_rows(&expanded);
        let details: Vec<&str> = rows2.iter().map(|r| r.detail.as_str()).collect();
        assert!(details.iter().any(|d| d.starts_with("b.rs:")), "{details:?}");
        assert!(details.iter().any(|d| d.starts_with("c.rs:")), "{details:?}");
    }

    #[test]
    fn uml_collects_cross_file_members_relations_and_go_trust_note() {
        let (_dir, store) = index_files(&[
            (
                "types.rs",
                "pub trait Runner { fn run(&self); }\npub struct App { core: Box<Core> }\npub struct Core {}\n",
            ),
            ("impls.rs", "impl Runner for App { fn run(&self) {} }\nimpl App { pub fn start(&self) {} }\n"),
            ("svc.go", "package p\ntype Base struct{}\ntype Svc struct { Base }\nfunc (s *Svc) Serve() {}\n"),
        ]);
        let reader = store.reader();
        let cancel = AtomicBool::new(false);

        let rs_req = GraphRequest::UmlSymbol {
            name: "App".into(),
            rel_path: "types.rs".into(),
            line: 1,
            col: 11,
            lang: LanguageId::Rust,
            symbol_id: None,
            detail: UmlDetail::All,
            depth: 2,
            expanded: HashSet::new(),
        };
        let g = build(&reader, &rs_req, &cancel).unwrap();
        let app_node = &g.nodes[g.roots[0]];
        assert!(app_node.fields.iter().any(|f| f.name == "core"), "{:?}", app_node.fields);
        assert!(
            app_node.methods.iter().any(|m| m.name == "start"),
            "cross-file impl method missing: {:?}",
            app_node.methods
        );
        assert!(g.edges.iter().any(|e| e.kind == GraphEdgeKind::Implements && g.nodes[e.to].name == "Runner"));
        assert!(g.edges.iter().any(|e| e.kind == GraphEdgeKind::Composes && g.nodes[e.to].name == "Core"));

        let go_req = GraphRequest::UmlFile {
            rel_path: "svc.go".into(),
            lang: LanguageId::Go,
            detail: UmlDetail::Methods,
            depth: 2,
            expanded: HashSet::new(),
        };
        let gg = build(&reader, &go_req, &cancel).unwrap();
        assert!(gg.notes.iter().any(|n| n.contains("Go implements: requires :trust gopls")), "{:?}", gg.notes);
        let svc = gg.nodes.iter().find(|n| n.name == "Svc").unwrap();
        assert!(svc.methods.iter().any(|m| m.name == "Serve"), "{:?}", svc.methods);
    }

    #[test]
    fn dense_graphs_at_max_depth_do_not_blow_up_to_tree_rows() {
        let n = 16usize;
        let nodes: Vec<GraphNode> = (0..n)
            .map(|i| GraphNode {
                id: i,
                symbol_id: Some(i as i64 + 1),
                name: format!("Node{i}"),
                qualified_name: format!("Node{i}"),
                kind: SymbolKind::Struct,
                visibility: Visibility::Public,
                lang: LanguageId::Rust,
                target: Some(NodeTarget {
                    rel_path: "a.rs".into(),
                    line: i as u32,
                    col: 0,
                    symbol_id: Some(i as i64 + 1),
                }),
                fields: vec![MemberInfo {
                    name: "f".into(),
                    signature: "f: i32".into(),
                    kind: SymbolKind::Field,
                    visibility: Visibility::Private,
                    rel_path: "a.rs".into(),
                    line: i as u32,
                    col: 0,
                }],
                methods: Vec::new(),
                candidates: Vec::new(),
                external: false,
            })
            .collect();
        let mut edges = Vec::new();
        for i in 0..n {
            for j in 0..n {
                if i != j {
                    edges.push(GraphEdge {
                        from: i,
                        to: j,
                        kind: GraphEdgeKind::Composes,
                        label: None,
                        heuristic: true,
                        call_site: None,
                    });
                }
            }
        }
        let uml = Graph {
            title: "Dense UML".into(),
            kind: GraphKind::Uml { detail: UmlDetail::All, file_scope: true },
            depth: MAX_DEPTH,
            roots: (0..n).collect(),
            nodes: nodes.clone(),
            edges: edges.clone(),
            capped: HashMap::new(),
            notes: Vec::new(),
            exact_server: None,
        };
        let t0 = std::time::Instant::now();
        let rows = uml.to_tree_rows(&HashSet::new());
        assert!(rows.len() <= MAX_TREE_ROWS + 1, "rows={}", rows.len());
        assert!(t0.elapsed() < std::time::Duration::from_millis(200), "took {:?}", t0.elapsed());

        let call_edges: Vec<GraphEdge> = edges
            .into_iter()
            .map(|mut e| {
                e.kind = GraphEdgeKind::Calls;
                e
            })
            .collect();
        let cg = Graph {
            title: "Dense Calls".into(),
            kind: GraphKind::CallGraph { dir: CallDir::Both },
            depth: MAX_DEPTH,
            roots: vec![0],
            nodes,
            edges: call_edges,
            capped: HashMap::new(),
            notes: Vec::new(),
            exact_server: None,
        };
        let t0 = std::time::Instant::now();
        let rows = cg.to_tree_rows(&HashSet::new());
        assert!(rows.len() <= MAX_TREE_ROWS + 1, "rows={}", rows.len());
        assert!(t0.elapsed() < std::time::Duration::from_millis(200), "took {:?}", t0.elapsed());
    }

    #[test]
    fn call_graph_resolves_c_asm_aliases_qualifiers_private_same_file_fanout_and_cancel() {
        let mut many_body = String::from("fn hub() {\n");
        let mut many_defs = String::new();
        for i in 0..16 {
            many_body.push_str(&format!("    c_{i}();\n"));
            many_defs.push_str(&format!("fn c_{i}() {{}}\n"));
        }
        many_body.push_str("}\n");

        let (_dir, store) = index_files(&[
            ("a.rs", "struct S;\nimpl S { fn run(&self) { helper(); } }\nfn helper() {}\nfn caller(s: S) { s.run(); }\n"),
            ("other.rs", "struct Other;\nimpl Other { fn run(&self) {} }\nfn helper() {}\n"),
            ("fanout.rs", &format!("{many_body}{many_defs}")),
            ("entry.c", "extern void asm_entry(void);\nvoid boot(void) { asm_entry(); }\n"),
        ]);
        // Also index an assembly file defining `_asm_entry` (Mach-O leading underscore alias).
        {
            let mut w = store.writer().unwrap();
            let asm_src = ".globl _asm_entry\n_asm_entry:\n    ret\n";
            let fx = crate::index::walker::extract_text(
                LanguageId::Assembly,
                asm_src,
                &[],
                &mut crate::index::walker::Parsers::default(),
            )
            .1;
            w.write_batch(&[IndexedFile {
                rel_path: "entry.S".into(),
                lang: LanguageId::Assembly,
                stamp: DiskStamp { mtime_ns: 1, size: asm_src.len() as u64 },
                line_count: 3,
                extract: fx,
            }])
            .unwrap();
            w.finish().unwrap();
        }

        let reader = store.reader();
        let never = AtomicBool::new(false);

        // 1. C -> Assembly `_asm_entry` native alias resolution.
        let c_req = GraphRequest::CallGraph {
            name: "boot".into(),
            rel_path: "entry.c".into(),
            line: 1,
            col: 5,
            lang: LanguageId::C,
            symbol_id: None,
            dir: CallDir::Callees,
            depth: 2,
            expanded: HashSet::new(),
        };
        let cg = build(&reader, &c_req, &never).unwrap();
        assert!(
            cg.nodes.iter().any(|n| n.name == "_asm_entry" && !n.external),
            "C call to asm_entry must resolve _asm_entry via native_aliases: {:?}",
            cg.nodes.iter().map(|n| (&n.name, n.external)).collect::<Vec<_>>()
        );

        // 2. Private same-file `helper()` disambiguates to `a.rs` instead of marking ambiguous with `other.rs`.
        let priv_req = GraphRequest::CallGraph {
            name: "run".into(),
            rel_path: "a.rs".into(),
            line: 1,
            col: 12,
            lang: LanguageId::Rust,
            symbol_id: None,
            dir: CallDir::Callees,
            depth: 2,
            expanded: HashSet::new(),
        };
        let pg = build(&reader, &priv_req, &never).unwrap();
        assert!(
            pg.nodes.iter().any(|n| n.name == "helper" && n.target.as_ref().is_some_and(|t| t.rel_path == "a.rs")),
            "same-file helper should win disambiguation: {:?}",
            pg.nodes
        );

        // 3. >12 fanout caps with RowKind::More, and passing `expanded: {0}` expands all 16 callees.
        let fan_req = GraphRequest::CallGraph {
            name: "hub".into(),
            rel_path: "fanout.rs".into(),
            line: 0,
            col: 3,
            lang: LanguageId::Rust,
            symbol_id: None,
            dir: CallDir::Callees,
            depth: 2,
            expanded: HashSet::new(),
        };
        let fg = build(&reader, &fan_req, &never).unwrap();
        assert!(fg.capped.get(&0).copied().unwrap_or(0) >= 4);
        assert!(fg.to_tree_rows(&HashSet::new()).iter().any(|r| r.kind == RowKind::More));
        let fan_req_exp = GraphRequest::CallGraph {
            name: "hub".into(),
            rel_path: "fanout.rs".into(),
            line: 0,
            col: 3,
            lang: LanguageId::Rust,
            symbol_id: None,
            dir: CallDir::Callees,
            depth: 2,
            expanded: HashSet::from([0]),
        };
        let fg_exp = build(&reader, &fan_req_exp, &never).unwrap();
        assert!(fg_exp.capped.get(&0).copied().unwrap_or(0) == 0);
        assert_eq!(fg_exp.edges.len(), 16);

        // 4. Pre-cancelled BFS returns Err("cancelled").
        let cancelled = AtomicBool::new(true);
        assert!(build(&reader, &fan_req_exp, &cancelled).is_err());

        // 5. UML incoming edges: focusing on base trait `Runner` shows incoming `Implements` edge from `App`.
        let (_d2, s2) = index_files(&[
            ("t.rs", "pub trait Base { fn go(&self); }\npub struct Impl;\nimpl Base for Impl { fn go(&self) {} }\n"),
        ]);
        let r2 = s2.reader();
        let uml_base = build(
            &r2,
            &GraphRequest::UmlSymbol {
                name: "Base".into(),
                rel_path: "t.rs".into(),
                line: 0,
                col: 10,
                lang: LanguageId::Rust,
                symbol_id: None,
                detail: UmlDetail::All,
                depth: 2,
                expanded: HashSet::new(),
            },
            &never,
        )
        .unwrap();
        assert!(
            uml_base.edges.iter().any(|e| e.kind == GraphEdgeKind::Implements && uml_base.nodes[e.from].name == "Impl"),
            "incoming Implements edge missing: {:?}",
            uml_base.edges
        );
        let rows = uml_base.to_tree_rows(&HashSet::new());
        assert!(rows.iter().any(|r| r.text.contains("Impl")), "incoming implementor missing from tree rows: {rows:?}");
    }
}
