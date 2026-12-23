//! Focus graph builder (call graphs and UML type diagrams) and compact Unicode tree layout.
//!
//! Runs off the UI thread against pooled SQLite WAL readers ([`IndexReader`]). Every local
//! edge carries heuristic provenance; ambiguous callees with multiple definitions are never
//! silently collapsed to a single target.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::entry::{self, DefKey, FileDefMatch};
use crate::index::store::{IndexReader, ReadSnapshot, StoredSymbol, StoredTypeRelation, is_interrupted_sqlite_error};
use crate::model::{EdgeKind, LanguageId, RelationKind, SymbolKind, Visibility};

pub const MIN_DEPTH: usize = 1;
pub const MAX_DEPTH: usize = 5;
pub const DEFAULT_DEPTH: usize = 2;
pub const DEFAULT_FANOUT: usize = 12;
pub const MAX_EXPANDED_FANOUT: usize = 64;
pub const MAX_NODES: usize = 256;
pub const MAX_MEMBERS_PER_TYPE: usize = 48;
/// Maximum number of per-branch expand/collapse overrides tracked in one request.
pub const MAX_BRANCH_OVERRIDES: usize = 64;
/// Maximum raw outgoing call sites scanned per node when utility-noise filtering is on.
pub const MAX_NOISE_SCAN_SITES: usize = 512;
/// Hard cap on flattened tree rows emitted by [`Graph::to_tree_rows`] to prevent
/// exponential blowup on dense DAGs and mutually connected type graphs.
pub const MAX_TREE_ROWS: usize = 4_096;

/// Entry Path traversal and enumeration budgets.
pub const ENTRY_PATH_MAX_HOPS: usize = 12;
pub const ENTRY_PATH_MAX_ROUTES: usize = 5;
pub const ENTRY_PATH_MAX_VISITED_DEFS: usize = 1_000;
pub const ENTRY_PATH_MAX_CALLERS_PER_DEF: usize = 24;
pub const ENTRY_PATH_SITE_PAGE_SIZE: usize = 128;
pub const ENTRY_PATH_MAX_RAW_SITES_PER_DEF: usize = 512;
pub const ENTRY_PATH_MAX_PATH_STATES: usize = 20_000;
pub const ENTRY_PATH_MAX_CANDIDATE_ROUTES: usize = 512;
pub const ENTRY_PATH_MAX_RETAINED_SITES: usize = 32_768;
pub const ENTRY_PATH_CANDIDATE_LIMIT: usize = 16;

/// Configurable budgets for Entry Path traversal (defaults match the `ENTRY_PATH_*` constants).
#[derive(Clone, Copy, Debug)]
pub(crate) struct EntryPathBudgets {
    pub max_hops: usize,
    pub max_routes: usize,
    pub max_visited_defs: usize,
    pub max_callers_per_def: usize,
    pub site_page_size: usize,
    pub max_raw_sites_per_def: usize,
    pub max_path_states: usize,
    pub max_candidate_routes: usize,
    pub max_retained_sites: usize,
    pub candidate_lookup_limit: usize,
}

impl Default for EntryPathBudgets {
    fn default() -> Self {
        EntryPathBudgets {
            max_hops: ENTRY_PATH_MAX_HOPS,
            max_routes: ENTRY_PATH_MAX_ROUTES,
            max_visited_defs: ENTRY_PATH_MAX_VISITED_DEFS,
            max_callers_per_def: ENTRY_PATH_MAX_CALLERS_PER_DEF,
            site_page_size: ENTRY_PATH_SITE_PAGE_SIZE,
            max_raw_sites_per_def: ENTRY_PATH_MAX_RAW_SITES_PER_DEF,
            max_path_states: ENTRY_PATH_MAX_PATH_STATES,
            max_candidate_routes: ENTRY_PATH_MAX_CANDIDATE_ROUTES,
            max_retained_sites: ENTRY_PATH_MAX_RETAINED_SITES,
            candidate_lookup_limit: ENTRY_PATH_CANDIDATE_LIMIT,
        }
    }
}

/// Compact resolved entry-point descriptor passed into [`GraphRequest::EntryPath`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntryKey {
    pub def: DefKey,
    /// Priority tier: `0` = Pin (incl. pinned tests), `1` = Linker/LinkFlag/Config,
    /// `2` = Build target, `3` = Language name. Never the picker's absolute row index.
    pub tier: u8,
    /// Original picker order for deterministic tie-breaking within equal confidence/tier/hops.
    pub picker_rank: usize,
    /// Concise source tags label (e.g. `"pinned"`, `"cargo: app"`, `"ld: link.ld"`).
    pub tag: String,
}

/// One concrete call/branch location along an Entry Path hop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallSiteInfo {
    pub rel_path: String,
    pub line: u32,
    pub col: u32,
    pub edge_kind: GraphEdgeKind,
    pub qualifier: Option<String>,
    /// Actual callee spelling at this call site (used for stale-jump revalidation).
    pub callee_name: String,
    /// True when candidate narrowing left multiple definitions or hit a lookup limit.
    pub ambiguous: bool,
}

/// One directed hop (`caller_node -> callee_node`) inside an [`EntryRoute`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntryHop {
    pub caller_node: usize,
    pub callee_node: usize,
    /// Distinct call sites from `caller_node` to `callee_node` in source order (non-empty).
    pub sites: Vec<CallSiteInfo>,
    /// True when raw-site or retained-site limits prevented collecting every call site.
    pub sites_truncated: bool,
    /// True iff every retained site on this hop is ambiguous (used for route ranking).
    pub ambiguous: bool,
}

impl EntryHop {
    /// Returns the active site for `chosen` (defaulting to index 0, first in source order).
    pub fn active_site(&self, chosen: Option<usize>) -> Option<&CallSiteInfo> {
        chosen.and_then(|i| self.sites.get(i)).or_else(|| self.sites.first())
    }
}

/// One complete static route from an entry (or fallback root) to the target definition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntryRoute {
    /// Node IDs in call order from head (`node_ids[0]`) to target (`*node_ids.last()`).
    pub node_ids: Vec<usize>,
    /// One hop per adjacent pair `(node_ids[i], node_ids[i + 1])`.
    pub hops: Vec<EntryHop>,
    /// Label describing the head source (e.g. `"pinned"`, `"cargo: app"`, `"no callers"`).
    pub head_tag: String,
    /// True iff any hop in `hops` has `hop.ambiguous == true`.
    pub has_ambiguous_hop: bool,
    /// Entry tier (`Some(0..=3)` for known entries, `None` for fallback roots).
    pub entry_tier: Option<u8>,
    pub picker_rank: usize,
}

/// Complete Entry Path payload attached to [`Graph`] when `kind == GraphKind::EntryPath`.
#[derive(Clone, Debug)]
pub struct EntryPathData {
    pub target_node: usize,
    pub routes: Vec<EntryRoute>,
    pub partial_search: bool,
    pub is_fallback_roots: bool,
}

const NOISE_EXACT: &[&str] = &[
    "trace", "debug", "info", "warn", "error", "log", "printf", "fprintf", "snprintf", "println", "eprintln", "print",
    "panic", "unwrap", "expect", "clone", "len", "is_empty", "free", "malloc", "memcpy", "memset", "strlen",
];

const NOISE_PREFIXES: &[&str] = &["log_", "LOG_", "assert", "ASSERT"];

/// Returns true for common logging/assertion/allocation utility calls hidden by the `n` toggle.
pub fn is_noise_callee(name: &str) -> bool {
    let bare = name.strip_suffix('!').unwrap_or(name);
    NOISE_EXACT.contains(&bare) || NOISE_PREFIXES.iter().any(|p| bare.starts_with(p))
}

/// Extra options for [`GraphRequest::CallGraph`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CallOpts {
    /// Filter common utility/logging callees in outgoing call traversal.
    pub hide_noise: bool,
    /// Preserve the root node's expanded fanout cap (64) across depth/filter/direction rebuilds.
    pub root_expanded: bool,
    /// Strict file-scoped definition identity for the root (never falls back to another file).
    pub strict_root: Option<DefKey>,
    /// Explicit per-branch overrides keyed by `(rel_path, qualified_name)`:
    /// `true` forces expansion beyond global depth; `false` forces collapse inside global depth.
    pub branch_overrides: BTreeMap<(String, String), bool>,
}

impl CallOpts {
    /// True when local-only call-graph features (noise filtering or branch overrides) are active.
    pub fn requires_local(&self) -> bool {
        self.hide_noise || !self.branch_overrides.is_empty()
    }
}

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
    EntryPath,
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

impl GraphNode {
    /// Stable definition identity when this node represents a resolved non-external symbol.
    pub fn def_key(&self) -> Option<DefKey> {
        if self.external || !self.candidates.is_empty() {
            return None;
        }
        let target = self.target.as_ref()?;
        Some(DefKey {
            rel_path: target.rel_path.clone(),
            lang: self.lang,
            qualified_name: self.qualified_name.clone(),
            name: self.name.clone(),
            kind: self.kind,
            line: target.line,
            col: target.col,
        })
    }

    /// Stable `(rel_path, qualified_name)` branch key for expand/collapse overrides.
    pub fn branch_key(&self) -> Option<(String, String)> {
        if self.external || !self.candidates.is_empty() {
            return None;
        }
        let target = self.target.as_ref()?;
        Some((target.rel_path.clone(), self.qualified_name.clone()))
    }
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
    /// Node IDs explicitly expanded beyond `depth` via `CallOpts::branch_overrides`.
    pub deepened: HashSet<usize>,
    /// Node IDs explicitly collapsed inside `depth` via `CallOpts::branch_overrides`.
    pub collapsed: HashSet<usize>,
    /// Populated when `kind == GraphKind::EntryPath`.
    pub entry_paths: Option<EntryPathData>,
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
        opts: CallOpts,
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
    EntryPath {
        strict_target: Option<DefKey>,
        rel_path: String,
        line: u32,
        lang: LanguageId,
        entries: Vec<EntryKey>,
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
    /// Node whose capped fanout, ambiguous candidates, or branch override can be toggled (`o`).
    pub expand_node: Option<usize>,
    /// Tree nesting depth (0 for root, 1 for direct children, etc.).
    pub depth: usize,
    /// Stable ancestor chain of `(rel_path, qualified_name)` keys identifying this row across rebuilds.
    pub branch_path: Vec<(String, String)>,
    /// Entry Path route index (`Some(r)` when this row belongs to route `r`).
    pub route_idx: Option<usize>,
    /// Entry Path hop index within `route_idx` (`None` for the route header/head row).
    pub hop_idx: Option<usize>,
    /// Number of aggregated call sites on this Entry Path hop (`> 1` shows clickable chooser badge).
    pub site_count: usize,
    /// True when this hop's call-site list hit a scan/retained-site limit.
    pub sites_truncated: bool,
    /// True when the active site (or entire hop) is ambiguous.
    pub ambiguous_hop: bool,
}

/// Dispatches a [`GraphRequest`] against `reader`.
pub fn build(reader: &IndexReader, req: &GraphRequest, cancel: &Arc<AtomicBool>) -> Result<Graph, String> {
    match req {
        GraphRequest::CallGraph { name, rel_path, line, lang, symbol_id, dir, depth, expanded, opts, .. } => {
            build_call_graph(reader, name, rel_path, *line, *lang, *symbol_id, *dir, *depth, expanded, opts, cancel)
        }
        GraphRequest::UmlSymbol { name, rel_path, line, lang, symbol_id, detail, depth, expanded, .. } => {
            build_uml_symbol(reader, name, rel_path, *line, *lang, *symbol_id, *detail, *depth, expanded, cancel)
        }
        GraphRequest::UmlFile { rel_path, lang, detail, depth, expanded } => {
            build_uml_file(reader, rel_path, *lang, *detail, *depth, expanded, cancel)
        }
        GraphRequest::EntryPath { strict_target, rel_path, line, lang, entries } => build_entry_path_with_budgets(
            reader,
            strict_target.as_ref(),
            rel_path,
            *line,
            *lang,
            entries,
            EntryPathBudgets::default(),
            cancel,
        ),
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

/// Applies forward call-graph candidate narrowing (definitions preferred over prototypes,
/// statically typed owner-type qualifier narrowing, and same-file private resolution).
pub(crate) fn narrow_candidates(
    mut cands: Vec<StoredSymbol>,
    qualifier: Option<&str>,
    lang: LanguageId,
    caller_rel: &str,
) -> Vec<StoredSymbol> {
    cands.retain(|s| s.kind.is_callable());
    // Prefer real definitions when both definitions and header prototypes exist.
    if cands.iter().any(|s| !s.is_declaration) {
        cands.retain(|s| !s.is_declaration);
    }
    // Narrow by qualifier only for statically typed languages where qualifier names a type.
    let dynamic_lang =
        matches!(lang, LanguageId::Python | LanguageId::TypeScript | LanguageId::Tsx | LanguageId::JavaScript);
    let mut owner_matched = false;
    if !dynamic_lang && let Some(q) = qualifier {
        let narrowed: Vec<StoredSymbol> =
            cands.iter().filter(|s| s.owner_type.as_deref() == Some(q)).cloned().collect();
        if !narrowed.is_empty() {
            cands = narrowed;
            owner_matched = true;
        }
    }
    // Same-file private definitions resolve locally only when the qualifier matches:
    // unqualified free-function/label calls (`qualifier.is_none() && owner_type.is_none()`),
    // or statically typed calls already narrowed to `owner_type == Some(q)`.
    let same_file_defs: Vec<StoredSymbol> = if qualifier.is_none() {
        cands.iter().filter(|s| s.rel_path == caller_rel && s.owner_type.is_none()).cloned().collect()
    } else if owner_matched {
        cands.iter().filter(|s| s.rel_path == caller_rel).cloned().collect()
    } else {
        Vec::new()
    };
    if same_file_defs.len() == 1 && same_file_defs[0].visibility == Visibility::Private {
        cands = same_file_defs;
    }
    cands
}

fn lookup_same_file_symbols(
    reader: &IndexReader,
    rel_path: &str,
    name: &str,
    lang: LanguageId,
) -> Result<Vec<StoredSymbol>, String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for alias in native_aliases(name, lang) {
        let rows = reader.symbols_by_name_in_file(rel_path, &alias).map_err(|e| format!("index read failed: {e}"))?;
        for s in rows {
            if seen.insert(s.id) {
                out.push(s);
            }
        }
    }
    Ok(out)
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
    opts: &CallOpts,
    cancel: &AtomicBool,
) -> Result<Graph, String> {
    let depth = depth.clamp(MIN_DEPTH, MAX_DEPTH);
    let root_sym = if let Some(def) = &opts.strict_root {
        match entry::resolve_def_in_file(reader, def)? {
            FileDefMatch::Found(_, Some(id)) => {
                reader.symbol_by_id(id).map_err(|e| format!("index read failed: {e}"))?
            }
            FileDefMatch::Found(_, None) | FileDefMatch::Missing => {
                return Err(format!("root '{}' in {} is no longer indexed", def.name, def.rel_path));
            }
            FileDefMatch::Ambiguous => {
                return Err(format!("root '{}' in {} is ambiguous after edits", def.name, def.rel_path));
            }
        }
    } else if let Some(id) = symbol_id {
        reader.symbol_by_id(id).map_err(|e| format!("index read failed: {e}"))?
    } else {
        // Prefer same-file callable definitions before applying global name limits so
        // multi-binary repositories with >32 `main` functions still root in the open file.
        let same_file = if !name.is_empty() && !rel_path.is_empty() {
            lookup_same_file_symbols(reader, rel_path, name, lang)?
        } else {
            Vec::new()
        };
        pick_best_symbol(&same_file, rel_path, line, true, false)
            .or_else(|| {
                if !name.is_empty() {
                    lookup_symbols(reader, name, lang, 32)
                        .ok()
                        .and_then(|by_name| pick_best_symbol(&by_name, rel_path, line, true, false))
                } else {
                    None
                }
            })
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

    let mut deepened: HashSet<usize> = HashSet::new();
    let mut collapsed: HashSet<usize> = HashSet::new();
    let mut hidden_noise_total: usize = 0;
    let mut raw_scan_truncated = false;

    // 1. Callees BFS.
    if matches!(dir, CallDir::Callees | CallDir::Both) {
        let mut queue: VecDeque<(usize, usize)> = VecDeque::from([(root_id, 0)]);
        let mut visited: HashSet<usize> = HashSet::from([root_id]);
        while let Some((nid, d)) = queue.pop_front() {
            if cancel.load(Ordering::Relaxed) {
                return Err("cancelled".into());
            }
            let Some(sym_id) = b.nodes[nid].symbol_id else { continue };
            let node_lang = b.nodes[nid].lang;
            let node_rel = b.nodes[nid].target.as_ref().map(|t| t.rel_path.clone()).unwrap_or_default();
            let branch_key = (node_rel.clone(), b.nodes[nid].qualified_name.clone());
            let override_state = if nid == root_id { None } else { opts.branch_overrides.get(&branch_key).copied() };
            if override_state == Some(false) {
                collapsed.insert(nid);
                continue;
            }
            let force_expand = override_state == Some(true);
            if force_expand {
                deepened.insert(nid);
            }
            if d >= depth && !force_expand {
                continue;
            }

            let cap = if expanded.contains(&nid) || (nid == root_id && opts.root_expanded) {
                MAX_EXPANDED_FANOUT
            } else {
                DEFAULT_FANOUT
            };
            let fetch_limit = if opts.hide_noise { MAX_NOISE_SCAN_SITES } else { cap * 4 };
            let mut raw_calls =
                reader.outgoing_calls(sym_id, fetch_limit + 1).map_err(|e| format!("index read failed: {e}"))?;
            if raw_calls.len() > fetch_limit {
                raw_calls.truncate(fetch_limit);
                if opts.hide_noise {
                    raw_scan_truncated = true;
                }
            }
            let mut dedup = Vec::new();
            let mut seen_callee: HashSet<(String, Option<String>)> = HashSet::new();
            for c in raw_calls {
                if seen_callee.insert((c.callee.clone(), c.qualifier.clone())) {
                    dedup.push(c);
                }
            }
            if opts.hide_noise {
                let before = dedup.len();
                dedup.retain(|c| !is_noise_callee(&c.callee));
                hidden_noise_total = hidden_noise_total.saturating_add(before - dedup.len());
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
                let dynamic_lang = matches!(
                    node_lang,
                    LanguageId::Python | LanguageId::TypeScript | LanguageId::Tsx | LanguageId::JavaScript
                );
                // Check same-file private definitions BEFORE global lookup limits so >16
                // global definitions never hide a local `static` helper or same-file private
                // method matching a statically typed qualifier.
                let same_file_priv: Vec<StoredSymbol> = if !node_rel.is_empty() {
                    if call.qualifier.is_none() {
                        let sf_defs: Vec<StoredSymbol> =
                            lookup_same_file_symbols(reader, &node_rel, &call.callee, node_lang)?
                                .into_iter()
                                .filter(|s| s.kind.is_callable() && !s.is_declaration && s.owner_type.is_none())
                                .collect();
                        if sf_defs.len() == 1 && sf_defs[0].visibility == Visibility::Private {
                            sf_defs
                        } else {
                            Vec::new()
                        }
                    } else if !dynamic_lang && let Some(q) = call.qualifier.as_deref() {
                        let sf_defs: Vec<StoredSymbol> =
                            lookup_same_file_symbols(reader, &node_rel, &call.callee, node_lang)?
                                .into_iter()
                                .filter(|s| {
                                    s.kind.is_callable() && !s.is_declaration && s.owner_type.as_deref() == Some(q)
                                })
                                .collect();
                        if sf_defs.len() == 1 && sf_defs[0].visibility == Visibility::Private {
                            sf_defs
                        } else {
                            Vec::new()
                        }
                    } else {
                        Vec::new()
                    }
                } else {
                    Vec::new()
                };
                let cands = if same_file_priv.len() == 1 {
                    same_file_priv
                } else {
                    let global = lookup_symbols(reader, &call.callee, node_lang, 16)?;
                    narrow_candidates(global, call.qualifier.as_deref(), node_lang, &node_rel)
                };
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
            let cap = if expanded.contains(&nid) || (nid == root_id && opts.root_expanded) {
                MAX_EXPANDED_FANOUT
            } else {
                DEFAULT_FANOUT
            };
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

    if hidden_noise_total > 0 {
        let label = if hidden_noise_total == 1 {
            "1 utility call hidden (n)".into()
        } else {
            format!("{hidden_noise_total} utility calls hidden (n)")
        };
        b.note_once(label);
    }
    if raw_scan_truncated {
        b.note_once(format!("raw call-site scan capped at {MAX_NOISE_SCAN_SITES} — some callees may be omitted"));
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
        deepened,
        collapsed,
        entry_paths: None,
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
        deepened: HashSet::new(),
        collapsed: HashSet::new(),
        entry_paths: None,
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

// ----- Entry Path: Bounded Multi-Route Static Search -----------------------------------

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum RouteKeyElem {
    Def(DefKey),
    TopLevel { rel_path: String, line: u32, col: u32 },
}

enum RevNode {
    Def(StoredSymbol),
    TopLevel { rel_path: String, line: u32, col: u32, lang: LanguageId },
}

impl RevNode {
    fn key_elem(&self) -> RouteKeyElem {
        match self {
            RevNode::Def(s) => RouteKeyElem::Def(DefKey::from_stored(s)),
            RevNode::TopLevel { rel_path, line, col, .. } => {
                RouteKeyElem::TopLevel { rel_path: rel_path.clone(), line: *line, col: *col }
            }
        }
    }

    fn to_graph_node(&self, id: usize) -> GraphNode {
        match self {
            RevNode::Def(s) => GraphNode {
                id,
                symbol_id: Some(s.id),
                name: s.name.clone(),
                qualified_name: s.qualified_name.clone(),
                kind: s.kind,
                visibility: s.visibility,
                lang: s.lang,
                target: Some(NodeTarget {
                    rel_path: s.rel_path.clone(),
                    line: s.line,
                    col: s.col,
                    symbol_id: Some(s.id),
                }),
                fields: Vec::new(),
                methods: Vec::new(),
                candidates: Vec::new(),
                external: false,
            },
            RevNode::TopLevel { rel_path, line, col, lang } => {
                let label = format!("{rel_path}:{}", u64::from(*line) + 1);
                GraphNode {
                    id,
                    symbol_id: None,
                    name: label.clone(),
                    qualified_name: label,
                    kind: SymbolKind::Module,
                    visibility: Visibility::Unknown,
                    lang: *lang,
                    target: Some(NodeTarget { rel_path: rel_path.clone(), line: *line, col: *col, symbol_id: None }),
                    fields: Vec::new(),
                    methods: Vec::new(),
                    candidates: Vec::new(),
                    external: true,
                }
            }
        }
    }
}

struct RevEdge {
    caller: usize,
    callee: usize,
    sites: Vec<CallSiteInfo>,
    sites_truncated: bool,
    hop_ambiguous: bool,
}

#[derive(Clone, Debug)]
struct ResolvedEntryHead {
    tier: u8,
    picker_rank: usize,
    tag: String,
    is_entry: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SiteVerdict {
    Reject,
    Accept { ambiguous: bool },
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct ResolveCacheKey {
    caller_rel: String,
    call_lang: LanguageId,
    callee_spelling: String,
    qualifier: Option<String>,
    callee_sym_id: i64,
}

fn is_c_cpp_header(rel_path: &str) -> bool {
    let ext = std::path::Path::new(rel_path).extension().and_then(|e| e.to_str()).unwrap_or("");
    matches!(ext.to_ascii_lowercase().as_str(), "h" | "hh" | "hpp" | "hxx" | "h++" | "inl" | "ipp" | "tpp" | "inc")
}

/// True when `s` is a native file-local symbol (`static` in a C/C++ translation unit or a
/// non-global assembly label) that cannot be called from another file. C/C++ headers are
/// exempted because `static inline` helpers in headers are included across translation units.
fn is_cross_file_private_native(s: &StoredSymbol, caller_rel: &str) -> bool {
    s.lang.is_native_family()
        && s.visibility == Visibility::Private
        && s.owner_type.is_none()
        && s.rel_path != caller_rel
        && !(matches!(s.lang, LanguageId::C | LanguageId::Cpp) && is_c_cpp_header(&s.rel_path))
}

/// Resolves whether a recorded call site `(caller_rel, call_lang, callee_spelling, qualifier)`
/// can target `callee_sym`, applying the same forward-graph narrowing rules (definitions over
/// declarations, statically typed `owner_type` narrowing, same-file private symbols, native
/// file-local privacy, and truncation-aware ambiguity detection).
#[allow(clippy::too_many_arguments)]
fn resolve_incoming_site(
    snap: &ReadSnapshot<'_>,
    caller_rel: &str,
    call_lang: LanguageId,
    callee_spelling: &str,
    qualifier: Option<&str>,
    callee_sym: &StoredSymbol,
    candidate_limit: usize,
    cache: &mut HashMap<ResolveCacheKey, SiteVerdict>,
) -> Result<SiteVerdict, String> {
    if !call_lang.compatible_family().contains(&callee_sym.lang) {
        return Ok(SiteVerdict::Reject);
    }
    // Native `static` functions (outside headers) and non-global assembly labels are invisible
    // across files.
    if is_cross_file_private_native(callee_sym, caller_rel) {
        return Ok(SiteVerdict::Reject);
    }
    let key = ResolveCacheKey {
        caller_rel: caller_rel.to_string(),
        call_lang,
        callee_spelling: callee_spelling.to_string(),
        qualifier: qualifier.map(str::to_string),
        callee_sym_id: callee_sym.id,
    };
    if let Some(&verdict) = cache.get(&key) {
        return Ok(verdict);
    }
    let mut aliases = native_aliases(callee_spelling, call_lang);
    if call_lang.is_native_family() && callee_spelling != callee_sym.name && !aliases.contains(&callee_sym.name) {
        aliases.push(callee_sym.name.clone());
    }

    // 1. Same-file private free-function/label definitions resolve locally before global
    //    limits for unqualified calls (`qualifier.is_none()`).
    if qualifier.is_none() {
        let mut same_file_free: Vec<StoredSymbol> = Vec::new();
        let mut seen_sf = HashSet::new();
        for alias in &aliases {
            let rows = snap.symbols_by_name_in_file(caller_rel, alias).map_err(snap_err)?;
            for s in rows {
                if s.kind.is_callable() && !s.is_declaration && s.owner_type.is_none() && seen_sf.insert(s.id) {
                    same_file_free.push(s);
                }
            }
        }
        if same_file_free.len() == 1 && same_file_free[0].visibility == Visibility::Private {
            let verdict = if same_file_free[0].id == callee_sym.id {
                SiteVerdict::Accept { ambiguous: false }
            } else {
                SiteVerdict::Reject
            };
            cache.insert(key, verdict);
            return Ok(verdict);
        }
    }

    // 2. Statically typed qualifier narrowing directly against `owner_type` before global cap.
    let dynamic_lang =
        matches!(call_lang, LanguageId::Python | LanguageId::TypeScript | LanguageId::Tsx | LanguageId::JavaScript);
    if !dynamic_lang && let Some(q) = qualifier {
        // Same-file private method matching `owner_type == Some(q)` resolves locally.
        let mut same_file_owner: Vec<StoredSymbol> = Vec::new();
        let mut seen_sf = HashSet::new();
        for alias in &aliases {
            let rows = snap.symbols_by_name_in_file(caller_rel, alias).map_err(snap_err)?;
            for s in rows {
                if s.kind.is_callable()
                    && !s.is_declaration
                    && s.owner_type.as_deref() == Some(q)
                    && seen_sf.insert(s.id)
                {
                    same_file_owner.push(s);
                }
            }
        }
        if same_file_owner.len() == 1 && same_file_owner[0].visibility == Visibility::Private {
            let verdict = if same_file_owner[0].id == callee_sym.id {
                SiteVerdict::Accept { ambiguous: false }
            } else {
                SiteVerdict::Reject
            };
            cache.insert(key, verdict);
            return Ok(verdict);
        }

        let (owner_defs, owner_trunc) =
            collect_callable_aliases(snap, &aliases, Some(q), true, call_lang, caller_rel, candidate_limit)?;
        if !owner_defs.is_empty() || owner_trunc {
            let verdict = if callee_sym.is_declaration || callee_sym.owner_type.as_deref() != Some(q) {
                SiteVerdict::Reject
            } else if !owner_trunc && owner_defs.len() == 1 && owner_defs[0].id == callee_sym.id {
                SiteVerdict::Accept { ambiguous: false }
            } else if owner_defs.iter().any(|s| s.id == callee_sym.id) || owner_trunc {
                SiteVerdict::Accept { ambiguous: true }
            } else {
                SiteVerdict::Reject
            };
            cache.insert(key, verdict);
            return Ok(verdict);
        }
    }

    // 3. Global definitions (`!is_declaration`), falling back to declarations only if none exist.
    let (defs, defs_trunc) =
        collect_callable_aliases(snap, &aliases, None, true, call_lang, caller_rel, candidate_limit)?;
    let verdict = if !defs.is_empty() || defs_trunc {
        if callee_sym.is_declaration {
            SiteVerdict::Reject
        } else if !defs_trunc && defs.len() == 1 && defs[0].id == callee_sym.id {
            SiteVerdict::Accept { ambiguous: false }
        } else if defs.iter().any(|s| s.id == callee_sym.id) || defs_trunc {
            SiteVerdict::Accept { ambiguous: true }
        } else {
            SiteVerdict::Reject
        }
    } else {
        let (all_cands, all_trunc) =
            collect_callable_aliases(snap, &aliases, None, false, call_lang, caller_rel, candidate_limit)?;
        if !all_trunc && all_cands.len() == 1 && all_cands[0].id == callee_sym.id {
            SiteVerdict::Accept { ambiguous: false }
        } else if all_cands.iter().any(|s| s.id == callee_sym.id) || all_trunc {
            SiteVerdict::Accept { ambiguous: true }
        } else {
            SiteVerdict::Reject
        }
    };
    cache.insert(key, verdict);
    Ok(verdict)
}

fn collect_callable_aliases(
    snap: &ReadSnapshot<'_>,
    aliases: &[String],
    owner_type: Option<&str>,
    defs_only: bool,
    call_lang: LanguageId,
    caller_rel: &str,
    limit: usize,
) -> Result<(Vec<StoredSymbol>, bool), String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut truncated = false;
    for alias in aliases {
        let (rows, trunc) =
            snap.callable_symbols_by_name(alias, owner_type, defs_only, call_lang, limit).map_err(snap_err)?;
        if trunc {
            truncated = true;
        }
        for s in rows {
            if is_cross_file_private_native(&s, caller_rel) {
                continue;
            }
            if seen.insert(s.id) {
                out.push(s);
            }
        }
    }
    Ok((out, truncated))
}

fn snap_err(err: anyhow::Error) -> String {
    if is_interrupted_sqlite_error(&err) { "cancelled".into() } else { format!("index read failed: {err}") }
}

#[derive(Clone, Debug)]
struct CandidateRoute {
    head_id: usize,
    has_ambiguous_hop: bool,
    tier: u8,
    picker_rank: usize,
    nodes: Vec<usize>,
    hops: Vec<usize>,
    seq_keys: Vec<RouteKeyElem>,
}

/// Ranks candidates by `(has_ambiguous_hop, tier, hops.len(), picker_rank, seq_keys)` and
/// selects up to `max_routes` in two passes:
/// 1. Best eligible (non-duplicate, non-strict-suffix) route per distinct entry/head.
/// 2. Remaining ranked alternatives (including longer routes) up to `max_routes`.
fn select_ranked_routes(mut candidates: Vec<CandidateRoute>, max_routes: usize) -> Vec<CandidateRoute> {
    candidates.sort_by(|a, b| {
        a.has_ambiguous_hop
            .cmp(&b.has_ambiguous_hop)
            .then_with(|| a.tier.cmp(&b.tier))
            .then_with(|| a.hops.len().cmp(&b.hops.len()))
            .then_with(|| a.picker_rank.cmp(&b.picker_rank))
            .then_with(|| a.seq_keys.cmp(&b.seq_keys))
    });
    let is_suppressed = |cand: &CandidateRoute, kept: &[CandidateRoute]| -> bool {
        kept.iter().any(|k| {
            let ks = &k.seq_keys;
            let cs = &cand.seq_keys;
            cs == ks || (cs.len() < ks.len() && ks.ends_with(cs))
        })
    };
    let mut kept: Vec<CandidateRoute> = Vec::new();
    let mut used: HashSet<usize> = HashSet::new();
    let mut pass1_heads: HashSet<usize> = HashSet::new();

    // Pass 1: distinct head diversity — if a head's first candidate is suppressed as a strict
    // suffix, keep scanning for that head's next eligible candidate before moving on.
    for (idx, cand) in candidates.iter().enumerate() {
        if kept.len() >= max_routes {
            break;
        }
        if pass1_heads.contains(&cand.head_id) || is_suppressed(cand, &kept) {
            continue;
        }
        pass1_heads.insert(cand.head_id);
        used.insert(idx);
        kept.push(cand.clone());
    }

    // Pass 2: fill spare slots up to `max_routes` with ranked alternatives.
    for (idx, cand) in candidates.iter().enumerate() {
        if kept.len() >= max_routes {
            break;
        }
        if used.contains(&idx) || is_suppressed(cand, &kept) {
            continue;
        }
        used.insert(idx);
        kept.push(cand.clone());
    }
    kept
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PathSearchState {
    lb_ambig: bool,
    lb_hops: usize,
    cur_ambig: bool,
    g: usize,
    seq: usize,
    nodes: Vec<usize>,
    edges: Vec<usize>,
}

impl Ord for PathSearchState {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.lb_ambig
            .cmp(&other.lb_ambig)
            .then_with(|| self.lb_hops.cmp(&other.lb_hops))
            .then_with(|| other.g.cmp(&self.g))
            .then_with(|| self.seq.cmp(&other.seq))
    }
}

impl PartialOrd for PathSearchState {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

struct EntryFrontier {
    head_id: usize,
    info: ResolvedEntryHead,
    heap: BinaryHeap<Reverse<PathSearchState>>,
    completed: usize,
    wave1_pops: usize,
}

#[allow(clippy::too_many_arguments)]
fn enumerate_routes_bounded(
    heads: &[(usize, ResolvedEntryHead)],
    target_rev: usize,
    rev_nodes: &[RevNode],
    edge_pool: &[RevEdge],
    fwd_adj: &[Vec<usize>],
    min_dist: &[usize],
    min_unambig_dist: &[usize],
    budgets: EntryPathBudgets,
    cancel: &AtomicBool,
) -> Result<(Vec<CandidateRoute>, bool, bool), String> {
    let mut frontiers: Vec<EntryFrontier> = Vec::with_capacity(heads.len());
    let mut generated_states = 0usize;
    let mut seq = 0usize;
    let mut hit_budget = false;
    let mut observed_cycle = false;

    for &(head_id, ref info) in heads {
        let md = min_dist[head_id];
        if md > budgets.max_hops {
            continue;
        }
        if generated_states >= budgets.max_path_states {
            hit_budget = true;
            break;
        }
        let lb_ambig = min_unambig_dist[head_id] > budgets.max_hops;
        let lb_hops = if lb_ambig { md } else { min_unambig_dist[head_id] };
        let mut heap = BinaryHeap::new();
        heap.push(Reverse(PathSearchState {
            lb_ambig,
            lb_hops,
            cur_ambig: false,
            g: 0,
            seq,
            nodes: vec![head_id],
            edges: Vec::new(),
        }));
        seq += 1;
        generated_states += 1;
        frontiers.push(EntryFrontier { head_id, info: info.clone(), heap, completed: 0, wave1_pops: 0 });
    }

    let mut completed: Vec<CandidateRoute> = Vec::new();
    let mut steps = 0usize;

    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        // Wave 1 prioritizes heads with `completed == 0` (fairly slicing every 64 pops so no
        // single backtracking head can starve another entry); Wave 2 explores remaining
        // alternatives globally in admissible best-first order.
        let pick_idx = frontiers
            .iter()
            .enumerate()
            .filter_map(|(fi, f)| {
                let Reverse(top) = f.heap.peek()?;
                let wave = usize::from(f.completed > 0);
                let fairness_round = if f.completed == 0 { f.wave1_pops / 64 } else { 0 };
                Some(((wave, fairness_round, top.lb_ambig, f.info.tier, top.lb_hops, f.info.picker_rank, fi), fi))
            })
            .min_by_key(|(k, _)| *k)
            .map(|(_, fi)| fi);
        let Some(fi) = pick_idx else { break };

        if completed.len() >= budgets.max_candidate_routes {
            // Check whether any remaining frontier could still enter the top `max_routes`.
            if !can_early_stop(&frontiers, &completed, budgets.max_routes) {
                hit_budget = true;
            }
            break;
        }
        // Periodically check exact optimality early-stop once enough candidates exist so large
        // graphs with >5 routes finish promptly without falsely marking `partial_search`.
        steps += 1;
        if steps.is_multiple_of(16)
            && completed.len() >= budgets.max_routes
            && can_early_stop(&frontiers, &completed, budgets.max_routes)
        {
            break;
        }

        let Some(Reverse(st)) = frontiers[fi].heap.pop() else { continue };
        if frontiers[fi].completed == 0 {
            frontiers[fi].wave1_pops += 1;
        }
        let u = *st.nodes.last().unwrap();
        if u == target_rev {
            let seq_keys: Vec<RouteKeyElem> = st.nodes.iter().map(|&nid| rev_nodes[nid].key_elem()).collect();
            completed.push(CandidateRoute {
                head_id: frontiers[fi].head_id,
                has_ambiguous_hop: st.cur_ambig,
                tier: frontiers[fi].info.tier,
                picker_rank: frontiers[fi].info.picker_rank,
                nodes: st.nodes,
                hops: st.edges,
                seq_keys,
            });
            frontiers[fi].completed += 1;
            continue;
        }
        if st.g >= budgets.max_hops {
            continue;
        }
        for &eid in &fwd_adj[u] {
            let edge = &edge_pool[eid];
            let next = edge.callee;
            if st.nodes.contains(&next) {
                observed_cycle = true;
                continue;
            }
            let next_g = st.g + 1;
            let rem = min_dist[next];
            if rem == usize::MAX || next_g + rem > budgets.max_hops {
                continue;
            }
            if generated_states >= budgets.max_path_states {
                hit_budget = true;
                break;
            }
            let next_ambig = st.cur_ambig || edge.hop_ambiguous;
            let lb_ambig = next_ambig
                || min_unambig_dist[next] == usize::MAX
                || next_g + min_unambig_dist[next] > budgets.max_hops;
            let lb_hops = if lb_ambig { next_g + rem } else { next_g + min_unambig_dist[next] };
            let mut next_nodes = st.nodes.clone();
            next_nodes.push(next);
            let mut next_edges = st.edges.clone();
            next_edges.push(eid);
            frontiers[fi].heap.push(Reverse(PathSearchState {
                lb_ambig,
                lb_hops,
                cur_ambig: next_ambig,
                g: next_g,
                seq,
                nodes: next_nodes,
                edges: next_edges,
            }));
            seq += 1;
            generated_states += 1;
        }
        if hit_budget {
            break;
        }
    }

    let kept = select_ranked_routes(completed, budgets.max_routes);
    Ok((kept, hit_budget, observed_cycle))
}

/// True iff no remaining frontier state can improve or displace any of the `max_routes`
/// routes already selected by two-pass ranking.
fn can_early_stop(frontiers: &[EntryFrontier], completed: &[CandidateRoute], max_routes: usize) -> bool {
    let kept = select_ranked_routes(completed.to_vec(), max_routes);
    if kept.len() < max_routes {
        return false;
    }
    let worst = kept.last().unwrap();
    let worst_rank = (worst.has_ambiguous_hop, worst.tier, worst.hops.len(), worst.picker_rank);
    // Record each kept head's Pass-1 `(has_ambiguous_hop, hops.len())` (its first entry in `kept`).
    let mut kept_best: HashMap<usize, (bool, usize)> = HashMap::with_capacity(kept.len());
    for c in &kept {
        kept_best.entry(c.head_id).or_insert((c.has_ambiguous_hop, c.hops.len()));
    }
    if kept_best.len() >= max_routes {
        // Pass 1 already filled every slot with distinct entries: every kept head must have
        // exhausted all tied-cost `(ambig, hops)` states (which could have smaller `seq_keys`),
        // and every unrepresented head must be strictly worse than `worst_rank`.
        frontiers.iter().all(|f| {
            let Some(Reverse(top)) = f.heap.peek() else { return true };
            if let Some(&best) = kept_best.get(&f.head_id) {
                (top.lb_ambig, top.lb_hops) > best
            } else {
                (top.lb_ambig, f.info.tier, top.lb_hops, f.info.picker_rank) > worst_rank
            }
        })
    } else {
        // Pass 2 still has slots: every unrepresented head must be exhausted, and every
        // represented head's remaining frontier must be strictly worse than both its Pass-1
        // `(ambig, hops)` and Pass 2's `worst_rank`.
        frontiers.iter().all(|f| {
            let Some(Reverse(top)) = f.heap.peek() else { return true };
            let Some(&best) = kept_best.get(&f.head_id) else { return false };
            (top.lb_ambig, top.lb_hops) > best
                && (top.lb_ambig, f.info.tier, top.lb_hops, f.info.picker_rank) > worst_rank
        })
    }
}

/// Checks if the reverse graph reachable backwards from `target_rev` contains any cycle.
fn reverse_graph_has_cycle(target_rev: usize, edge_pool: &[RevEdge], rev_adj: &[Vec<usize>]) -> bool {
    let mut state = vec![0u8; rev_adj.len()];
    let mut stack: Vec<(usize, usize)> = vec![(target_rev, 0)];
    state[target_rev] = 1;
    while let Some((u, idx)) = stack.last_mut() {
        let u_val = *u;
        if *idx < rev_adj[u_val].len() {
            let eid = rev_adj[u_val][*idx];
            *idx += 1;
            let caller = edge_pool[eid].caller;
            match state[caller] {
                1 => return true,
                0 => {
                    state[caller] = 1;
                    stack.push((caller, 0));
                }
                _ => {}
            }
        } else {
            state[u_val] = 2;
            stack.pop();
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_entry_path_with_budgets(
    reader: &IndexReader,
    strict_target: Option<&DefKey>,
    rel_path: &str,
    line: u32,
    _lang: LanguageId,
    entries: &[EntryKey],
    budgets: EntryPathBudgets,
    cancel: &Arc<AtomicBool>,
) -> Result<Graph, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("cancelled".into());
    }
    let Some(snap) = reader.snapshot(cancel).map_err(snap_err)? else {
        return Err("index is not available for entry paths".into());
    };

    // 0a. Resolve target strictly within its file (never match an unrelated global symbol).
    let target_sym = if let Some(def) = strict_target {
        let rows = snap.symbols_by_name_in_file(&def.rel_path, &def.name).map_err(snap_err)?;
        match entry::match_def_in_file_rows(def, &rows) {
            FileDefMatch::Found(_, Some(id)) => snap.symbol_by_id(id).map_err(snap_err)?,
            FileDefMatch::Found(_, None) | FileDefMatch::Missing => {
                return Err(format!("target '{}' in {} is no longer indexed", def.name, def.rel_path));
            }
            FileDefMatch::Ambiguous => {
                return Err(format!("target '{}' in {} is ambiguous after edits", def.name, def.rel_path));
            }
        }
    } else {
        snap.enclosing_entry_symbol(rel_path, line).map_err(snap_err)?
    };
    let Some(target_sym) = target_sym else {
        return Err("no enclosing function under the cursor — move inside a function to trace entry paths".into());
    };

    // 0b. Re-resolve entry keys in THIS consistent snapshot.
    let mut entry_by_sym: HashMap<i64, ResolvedEntryHead> = HashMap::new();
    for ek in entries {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        let rows = snap.symbols_by_name_in_file(&ek.def.rel_path, &ek.def.name).map_err(snap_err)?;
        if let FileDefMatch::Found(_, Some(sym_id)) = entry::match_def_in_file_rows(&ek.def, &rows) {
            let cand =
                ResolvedEntryHead { tier: ek.tier, picker_rank: ek.picker_rank, tag: ek.tag.clone(), is_entry: true };
            entry_by_sym
                .entry(sym_id)
                .and_modify(|cur| {
                    if (cand.tier, cand.picker_rank) < (cur.tier, cur.picker_rank) {
                        *cur = cand.clone();
                    }
                })
                .or_insert(cand);
        }
    }

    // Phase 1: Bounded reverse BFS from target_sym.
    let mut rev_nodes: Vec<RevNode> = vec![RevNode::Def(target_sym.clone())];
    let mut sym_to_rev: HashMap<i64, usize> = HashMap::from([(target_sym.id, 0)]);
    let mut top_to_rev: HashMap<(String, u32, u32), usize> = HashMap::new();
    let mut min_dist: Vec<usize> = vec![0];
    let mut rev_adj: Vec<Vec<usize>> = vec![Vec::new()];
    let mut fwd_adj: Vec<Vec<usize>> = vec![Vec::new()];
    let mut edge_pool: Vec<RevEdge> = Vec::new();

    let mut def_count = 1usize;
    let mut retained_sites = 0usize;
    let mut partial_search = false;
    let mut observed_cycle = false;
    let mut query_error = false;

    let mut matched_entries: Vec<(usize, ResolvedEntryHead)> = Vec::new();
    let mut seen_matched: HashSet<usize> = HashSet::new();
    if let Some(info) = entry_by_sym.get(&target_sym.id) {
        matched_entries.push((0, info.clone()));
        seen_matched.insert(0);
    }
    let mut verified_roots: Vec<(usize, usize)> = Vec::new();
    let mut top_level_heads: Vec<(usize, usize)> = Vec::new();

    let mut queue: VecDeque<(usize, usize)> = VecDeque::from([(0, 0)]);
    let mut resolve_cache: HashMap<ResolveCacheKey, SiteVerdict> = HashMap::new();

    while let Some((callee_rev, dist)) = queue.pop_front() {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        let callee_sym = match &rev_nodes[callee_rev] {
            RevNode::Def(s) => s.clone(),
            RevNode::TopLevel { .. } => continue,
        };
        let aliases = native_aliases(&callee_sym.name, callee_sym.lang);

        // At hop limit, check whether any compatible caller exists without expanding hop 13.
        if dist >= budgets.max_hops {
            let mut found_beyond = false;
            let mut probe_err = false;
            for alias in &aliases {
                match snap.incoming_calls_page(alias, callee_sym.lang, budgets.site_page_size.min(64), 0) {
                    Ok((rows, has_more)) => {
                        for inc in rows {
                            match resolve_incoming_site(
                                &snap,
                                &inc.rel_path,
                                inc.lang,
                                alias,
                                inc.qualifier.as_deref(),
                                &callee_sym,
                                budgets.candidate_lookup_limit,
                                &mut resolve_cache,
                            ) {
                                Ok(SiteVerdict::Accept { .. }) => {
                                    found_beyond = true;
                                    break;
                                }
                                Ok(SiteVerdict::Reject) => {}
                                Err(e) if e == "cancelled" => return Err(e),
                                Err(_) => {
                                    probe_err = true;
                                    break;
                                }
                            }
                        }
                        if !found_beyond && has_more {
                            found_beyond = true;
                        }
                    }
                    Err(e) if is_interrupted_sqlite_error(&e) => return Err("cancelled".into()),
                    Err(_) => {
                        probe_err = true;
                        break;
                    }
                }
                if found_beyond || probe_err {
                    break;
                }
            }
            if probe_err {
                query_error = true;
                partial_search = true;
            } else if found_beyond {
                partial_search = true;
            } else {
                verified_roots.push((callee_rev, dist));
            }
            continue;
        }

        // Round-robin bounded paging across aliases up to `max_raw_sites_per_def`.
        #[derive(Hash, PartialEq, Eq)]
        enum CallerKey {
            Def(i64),
            Top(String, u32, u32),
        }
        struct PendingCaller {
            sym: Option<StoredSymbol>,
            top: Option<(String, u32, u32, LanguageId)>,
            sites: Vec<CallSiteInfo>,
            seen_site: HashSet<(String, u32, u32, GraphEdgeKind)>,
            truncated: bool,
        }

        let mut alias_offsets: Vec<usize> = vec![0; aliases.len()];
        let mut alias_done: Vec<bool> = vec![false; aliases.len()];
        let mut raw_read = 0usize;
        let mut raw_cap_hit = false;
        let mut caller_cap_hit = false;
        let mut visit_cap_hit = false;
        let mut site_cap_hit = false;
        let mut had_any_accepted_caller = false;
        let mut step_query_err = false;
        let mut callers: Vec<(CallerKey, PendingCaller)> = Vec::new();
        let mut caller_index: HashMap<CallerKey, usize> = HashMap::new();

        'paging: while alias_done.iter().any(|&d| !d) {
            for ai in 0..aliases.len() {
                if alias_done[ai] {
                    continue;
                }
                if cancel.load(Ordering::Relaxed) {
                    return Err("cancelled".into());
                }
                let remaining_raw = budgets.max_raw_sites_per_def.saturating_sub(raw_read);
                if remaining_raw == 0 {
                    raw_cap_hit = true;
                    partial_search = true;
                    break 'paging;
                }
                let page_lim = budgets.site_page_size.min(remaining_raw);
                let (rows, has_more) =
                    match snap.incoming_calls_page(&aliases[ai], callee_sym.lang, page_lim, alias_offsets[ai]) {
                        Ok(v) => v,
                        Err(e) if is_interrupted_sqlite_error(&e) => return Err("cancelled".into()),
                        Err(_) => {
                            step_query_err = true;
                            query_error = true;
                            partial_search = true;
                            break 'paging;
                        }
                    };
                alias_offsets[ai] += rows.len();
                if !has_more {
                    alias_done[ai] = true;
                }
                for inc in rows {
                    if cancel.load(Ordering::Relaxed) {
                        return Err("cancelled".into());
                    }
                    raw_read += 1;
                    let verdict = match resolve_incoming_site(
                        &snap,
                        &inc.rel_path,
                        inc.lang,
                        &aliases[ai],
                        inc.qualifier.as_deref(),
                        &callee_sym,
                        budgets.candidate_lookup_limit,
                        &mut resolve_cache,
                    ) {
                        Ok(v) => v,
                        Err(e) if e == "cancelled" => return Err(e),
                        Err(_) => {
                            step_query_err = true;
                            query_error = true;
                            partial_search = true;
                            break 'paging;
                        }
                    };
                    let SiteVerdict::Accept { ambiguous } = verdict else {
                        continue;
                    };
                    had_any_accepted_caller = true;
                    if let Some(ref caller_sym) = inc.caller
                        && caller_sym.id == callee_sym.id
                    {
                        observed_cycle = true;
                        continue;
                    }
                    let ckey = match &inc.caller {
                        Some(c) => CallerKey::Def(c.id),
                        None => CallerKey::Top(inc.rel_path.clone(), inc.line, inc.col),
                    };
                    let ekind = match inc.kind {
                        EdgeKind::Branch => GraphEdgeKind::Branches,
                        _ => GraphEdgeKind::Calls,
                    };
                    let site_key = (inc.rel_path.clone(), inc.line, inc.col, ekind);
                    let site = CallSiteInfo {
                        rel_path: inc.rel_path.clone(),
                        line: inc.line,
                        col: inc.col,
                        edge_kind: ekind,
                        qualifier: inc.qualifier.clone(),
                        callee_name: aliases[ai].clone(),
                        ambiguous,
                    };
                    if let Some(&ci) = caller_index.get(&ckey) {
                        let pc = &mut callers[ci].1;
                        if pc.seen_site.insert(site_key) {
                            if retained_sites < budgets.max_retained_sites {
                                pc.sites.push(site);
                                retained_sites += 1;
                            } else {
                                pc.truncated = true;
                                site_cap_hit = true;
                                partial_search = true;
                            }
                        }
                    } else if callers.len() >= budgets.max_callers_per_def {
                        caller_cap_hit = true;
                        partial_search = true;
                    } else {
                        let ci = callers.len();
                        let mut sites = Vec::new();
                        let mut seen_site = HashSet::new();
                        let mut trunc = false;
                        seen_site.insert(site_key);
                        if retained_sites < budgets.max_retained_sites {
                            sites.push(site);
                            retained_sites += 1;
                        } else {
                            trunc = true;
                            site_cap_hit = true;
                            partial_search = true;
                        }
                        caller_index.insert(
                            match &inc.caller {
                                Some(c) => CallerKey::Def(c.id),
                                None => CallerKey::Top(inc.rel_path.clone(), inc.line, inc.col),
                            },
                            ci,
                        );
                        callers.push((
                            ckey,
                            PendingCaller {
                                sym: inc.caller.clone(),
                                top: inc.caller.is_none().then_some((inc.rel_path, inc.line, inc.col, inc.lang)),
                                sites,
                                seen_site,
                                truncated: trunc,
                            },
                        ));
                    }
                }
                if raw_read >= budgets.max_raw_sites_per_def && alias_done.iter().any(|&d| !d) {
                    raw_cap_hit = true;
                    partial_search = true;
                    break 'paging;
                }
                if caller_cap_hit && !alias_done[ai] {
                    break 'paging;
                }
            }
        }

        // Materialize admitted caller nodes & edges.
        let paging_incomplete = raw_cap_hit || step_query_err || !alias_done.iter().all(|&d| d);
        for (_, mut pc) in callers {
            if pc.sites.is_empty() {
                continue;
            }
            pc.sites.sort_by(|a, b| {
                a.rel_path
                    .cmp(&b.rel_path)
                    .then_with(|| a.line.cmp(&b.line))
                    .then_with(|| a.col.cmp(&b.col))
                    .then_with(|| (a.edge_kind as u8).cmp(&(b.edge_kind as u8)))
            });
            let sites_truncated = pc.truncated || paging_incomplete;
            let hop_ambiguous = pc.sites.iter().all(|s| s.ambiguous);

            let caller_rev = if let Some(caller_sym) = pc.sym {
                if let Some(&existing) = sym_to_rev.get(&caller_sym.id) {
                    existing
                } else if def_count >= budgets.max_visited_defs {
                    visit_cap_hit = true;
                    partial_search = true;
                    continue;
                } else {
                    let cid = rev_nodes.len();
                    let sym_id = caller_sym.id;
                    rev_nodes.push(RevNode::Def(caller_sym));
                    sym_to_rev.insert(sym_id, cid);
                    min_dist.push(dist + 1);
                    rev_adj.push(Vec::new());
                    fwd_adj.push(Vec::new());
                    def_count += 1;
                    if let Some(info) = entry_by_sym.get(&sym_id)
                        && seen_matched.insert(cid)
                    {
                        matched_entries.push((cid, info.clone()));
                    }
                    queue.push_back((cid, dist + 1));
                    cid
                }
            } else if let Some((trel, tline, tcol, tlang)) = pc.top {
                let tkey = (trel.clone(), tline, tcol);
                if let Some(&existing) = top_to_rev.get(&tkey) {
                    existing
                } else if rev_nodes.len() >= budgets.max_visited_defs.saturating_mul(2).max(64) {
                    visit_cap_hit = true;
                    partial_search = true;
                    continue;
                } else {
                    let tid = rev_nodes.len();
                    rev_nodes.push(RevNode::TopLevel { rel_path: trel, line: tline, col: tcol, lang: tlang });
                    top_to_rev.insert(tkey, tid);
                    min_dist.push(dist + 1);
                    rev_adj.push(Vec::new());
                    fwd_adj.push(Vec::new());
                    top_level_heads.push((tid, dist + 1));
                    tid
                }
            } else {
                continue;
            };

            let eid = edge_pool.len();
            edge_pool.push(RevEdge {
                caller: caller_rev,
                callee: callee_rev,
                sites: pc.sites,
                sites_truncated,
                hop_ambiguous,
            });
            rev_adj[callee_rev].push(eid);
            fwd_adj[caller_rev].push(eid);
        }

        let exhausted = !raw_cap_hit
            && !caller_cap_hit
            && !visit_cap_hit
            && !site_cap_hit
            && !step_query_err
            && alias_done.iter().all(|&d| d);
        if exhausted && !had_any_accepted_caller {
            verified_roots.push((callee_rev, dist));
        }
    }

    // Deterministic forward adjacency order for Phase 2 tie stability.
    for adj in &mut fwd_adj {
        adj.sort_by(|&a, &b| {
            let ea = &edge_pool[a];
            let eb = &edge_pool[b];
            ea.hop_ambiguous
                .cmp(&eb.hop_ambiguous)
                .then_with(|| rev_nodes[ea.callee].key_elem().cmp(&rev_nodes[eb.callee].key_elem()))
        });
    }

    // Compute exact `min_unambig_dist` backwards from `target_rev = 0` over unambiguous edges.
    let mut min_unambig_dist: Vec<usize> = vec![usize::MAX; rev_nodes.len()];
    min_unambig_dist[0] = 0;
    let mut uq: VecDeque<usize> = VecDeque::from([0]);
    while let Some(v) = uq.pop_front() {
        let dv = min_unambig_dist[v];
        if dv >= budgets.max_hops {
            continue;
        }
        for &eid in &rev_adj[v] {
            let e = &edge_pool[eid];
            if !e.hop_ambiguous && min_unambig_dist[e.caller] > dv + 1 {
                min_unambig_dist[e.caller] = dv + 1;
                uq.push_back(e.caller);
            }
        }
    }

    if !observed_cycle && reverse_graph_has_cycle(0, &edge_pool, &rev_adj) {
        observed_cycle = true;
    }

    // Phase 2: Bounded simple-path enumeration from matched entries; fallback to observed roots.
    let mut is_fallback_roots = false;
    let mut head_meta: HashMap<usize, ResolvedEntryHead> = HashMap::new();
    for (hid, info) in &matched_entries {
        head_meta.insert(*hid, info.clone());
    }

    let (mut chosen, enum_partial, enum_cycle) = if !matched_entries.is_empty() {
        enumerate_routes_bounded(
            &matched_entries,
            0,
            &rev_nodes,
            &edge_pool,
            &fwd_adj,
            &min_dist,
            &min_unambig_dist,
            budgets,
            cancel,
        )?
    } else {
        (Vec::new(), false, false)
    };
    partial_search |= enum_partial;
    observed_cycle |= enum_cycle;

    if chosen.is_empty() && matched_entries.is_empty() {
        // Fallback: up to 5 nearest verified zero-caller roots and top-level calls.
        let mut fallback_heads: Vec<(usize, usize, RouteKeyElem, bool)> = Vec::new();
        let mut seen_fb = HashSet::new();
        for &(rid, dist) in &verified_roots {
            if seen_fb.insert(rid) {
                fallback_heads.push((rid, dist, rev_nodes[rid].key_elem(), false));
            }
        }
        for &(tid, dist) in &top_level_heads {
            if seen_fb.insert(tid) {
                fallback_heads.push((tid, dist, rev_nodes[tid].key_elem(), true));
            }
        }
        fallback_heads.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.2.cmp(&b.2)));
        let fb_seeded: Vec<(usize, ResolvedEntryHead)> = fallback_heads
            .into_iter()
            .enumerate()
            .map(|(rank, (id, _, _, is_top))| {
                let info = ResolvedEntryHead {
                    tier: 0,
                    picker_rank: rank,
                    tag: if is_top { "top-level".into() } else { "no callers".into() },
                    is_entry: false,
                };
                head_meta.insert(id, info.clone());
                (id, info)
            })
            .collect();
        if !fb_seeded.is_empty() {
            let (fb_routes, fb_partial, fb_cycle) = enumerate_routes_bounded(
                &fb_seeded,
                0,
                &rev_nodes,
                &edge_pool,
                &fwd_adj,
                &min_dist,
                &min_unambig_dist,
                budgets,
                cancel,
            )?;
            partial_search |= fb_partial;
            observed_cycle |= fb_cycle;
            if !fb_routes.is_empty() {
                is_fallback_roots = true;
                chosen = fb_routes;
            }
        }
    }

    // Materialize compact Graph nodes for all kept routes (plus target_node = 0).
    let mut nodes: Vec<GraphNode> = vec![rev_nodes[0].to_graph_node(0)];
    let mut rev_to_graph: HashMap<usize, usize> = HashMap::from([(0, 0)]);
    let mut intern_node = |rev_id: usize| -> usize {
        if let Some(&gid) = rev_to_graph.get(&rev_id) {
            return gid;
        }
        let gid = nodes.len();
        nodes.push(rev_nodes[rev_id].to_graph_node(gid));
        rev_to_graph.insert(rev_id, gid);
        gid
    };

    let mut routes: Vec<EntryRoute> = Vec::with_capacity(chosen.len());
    for cand in chosen {
        let node_ids: Vec<usize> = cand.nodes.iter().map(|&r| intern_node(r)).collect();
        let hops: Vec<EntryHop> = cand
            .hops
            .iter()
            .map(|&eid| {
                let e = &edge_pool[eid];
                EntryHop {
                    caller_node: intern_node(e.caller),
                    callee_node: intern_node(e.callee),
                    sites: e.sites.clone(),
                    sites_truncated: e.sites_truncated,
                    ambiguous: e.hop_ambiguous,
                }
            })
            .collect();
        let meta = head_meta.get(&cand.head_id);
        routes.push(EntryRoute {
            node_ids,
            hops,
            head_tag: meta.map(|m| m.tag.clone()).unwrap_or_else(|| "entry".into()),
            has_ambiguous_hop: cand.has_ambiguous_hop,
            entry_tier: meta.and_then(|m| m.is_entry.then_some(m.tier)),
            picker_rank: cand.picker_rank,
        });
    }

    let mut notes = vec!["Possible static paths (heuristic)".to_string()];
    if is_fallback_roots && !routes.is_empty() {
        if routes.len() == 1 && routes[0].hops.is_empty() && routes[0].node_ids == [0] {
            notes.push("No known entry reached target — function has no indexed callers".into());
        } else {
            notes.push("No known entry reached target — showing nearest observed roots".into());
        }
    } else if routes.is_empty() {
        if query_error {
            notes.push("Search incomplete — index query failed".into());
        } else if partial_search {
            if !matched_entries.is_empty() {
                notes.push("Partial — search limit reached".into());
            } else {
                notes.push("Partial — search limit reached (no entry or root reached)".into());
            }
        } else if observed_cycle {
            notes.push("No entry or caller-free root found (cycle detected)".into());
        } else {
            notes.push("No entry or caller-free root found".into());
        }
    }
    if partial_search && !notes.iter().any(|n| n.contains("Partial — search limit reached")) {
        notes.push("Partial — search limit reached".into());
    }

    Ok(Graph {
        title: format!("Entry Path: {}", target_sym.qualified_name),
        kind: GraphKind::EntryPath,
        depth: budgets.max_hops,
        roots: vec![0],
        nodes,
        edges: Vec::new(),
        capped: HashMap::new(),
        notes,
        exact_server: None,
        deepened: HashSet::new(),
        collapsed: HashSet::new(),
        entry_paths: Some(EntryPathData { target_node: 0, routes, partial_search, is_fallback_roots }),
    })
}

// ----- Compact Unicode Tree Renderer ---------------------------------------------------

impl Graph {
    /// Projects one [`EntryRoute`] (`route_idx`) into a linear self-contained [`Graph`]
    /// (`<= 13` nodes, always within `CANVAS_MAX_NODES`) for 2D Canvas rendering.
    /// Returns `(projected_graph, projected_to_original_node_ids)`.
    pub fn project_entry_route(
        &self,
        route_idx: usize,
        chosen_sites: &HashMap<(usize, usize), usize>,
    ) -> Option<(Graph, Vec<usize>)> {
        let ep = self.entry_paths.as_ref()?;
        if ep.routes.is_empty() {
            let target = self.nodes.get(ep.target_node)?.clone();
            let mut single = target;
            single.id = 0;
            let g = Graph {
                title: self.title.clone(),
                kind: GraphKind::EntryPath,
                depth: 0,
                roots: vec![0],
                nodes: vec![single],
                edges: Vec::new(),
                capped: HashMap::new(),
                notes: self.notes.clone(),
                exact_server: None,
                deepened: HashSet::new(),
                collapsed: HashSet::new(),
                entry_paths: Some(EntryPathData {
                    target_node: 0,
                    routes: Vec::new(),
                    partial_search: ep.partial_search,
                    is_fallback_roots: ep.is_fallback_roots,
                }),
            };
            return Some((g, vec![ep.target_node]));
        }
        let r_idx = route_idx.min(ep.routes.len() - 1);
        let route = &ep.routes[r_idx];
        let mut nodes: Vec<GraphNode> = Vec::with_capacity(route.node_ids.len());
        let mut orig_ids: Vec<usize> = Vec::with_capacity(route.node_ids.len());
        for (step, &orig_nid) in route.node_ids.iter().enumerate() {
            let mut n = self.nodes.get(orig_nid)?.clone();
            n.id = step;
            nodes.push(n);
            orig_ids.push(orig_nid);
        }
        let mut edges: Vec<GraphEdge> = Vec::with_capacity(route.hops.len());
        let mut proj_hops: Vec<EntryHop> = Vec::with_capacity(route.hops.len());
        for (h_idx, hop) in route.hops.iter().enumerate() {
            let chosen = chosen_sites.get(&(r_idx, h_idx)).copied();
            let active = hop.active_site(chosen);
            let call_site = active.map(|s| (s.rel_path.clone(), s.line, s.col));
            let kind = active.map(|s| s.edge_kind).unwrap_or(GraphEdgeKind::Calls);
            let label = active.and_then(|s| s.qualifier.clone());
            edges.push(GraphEdge { from: h_idx, to: h_idx + 1, kind, label, heuristic: true, call_site });
            // Store the selected site first in the projected hop so `build_card` reads index 0.
            let mut sites = hop.sites.clone();
            if let Some(ci) = chosen
                && ci < sites.len()
                && ci > 0
            {
                let picked = sites.remove(ci);
                sites.insert(0, picked);
            }
            proj_hops.push(EntryHop {
                caller_node: h_idx,
                callee_node: h_idx + 1,
                sites,
                sites_truncated: hop.sites_truncated,
                ambiguous: hop.ambiguous,
            });
        }
        let target_step = nodes.len().saturating_sub(1);
        let proj_route = EntryRoute {
            node_ids: (0..nodes.len()).collect(),
            hops: proj_hops,
            head_tag: route.head_tag.clone(),
            has_ambiguous_hop: route.has_ambiguous_hop,
            entry_tier: route.entry_tier,
            picker_rank: route.picker_rank,
        };
        let g = Graph {
            title: self.title.clone(),
            kind: GraphKind::EntryPath,
            depth: route.hops.len(),
            roots: vec![target_step],
            nodes,
            edges,
            capped: HashMap::new(),
            notes: self.notes.clone(),
            exact_server: None,
            deepened: HashSet::new(),
            collapsed: HashSet::new(),
            entry_paths: Some(EntryPathData {
                target_node: target_step,
                routes: vec![proj_route],
                partial_search: ep.partial_search,
                is_fallback_roots: ep.is_fallback_roots,
            }),
        };
        Some((g, orig_ids))
    }

    /// Flattens the graph into a Compact Unicode Tree suitable for narrow (`>= 60` cols)
    /// panes with zero edge overlap, cycle markers, DAG dedup (`(see above)`), a hard
    /// [`MAX_TREE_ROWS`] cap, and expandable ambiguous/capped rows.
    pub fn to_tree_rows(&self, expanded: &HashSet<usize>) -> Vec<GraphRow> {
        self.to_tree_rows_with_sites(expanded, &HashMap::new())
    }

    /// Like [`Graph::to_tree_rows`], also reflecting per-`(route_idx, hop_idx)` chosen call sites
    /// for [`GraphKind::EntryPath`].
    pub fn to_tree_rows_with_sites(
        &self,
        expanded: &HashSet<usize>,
        chosen_sites: &HashMap<(usize, usize), usize>,
    ) -> Vec<GraphRow> {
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
            GraphKind::EntryPath => {
                self.flatten_entry_paths(chosen_sites, &mut out);
            }
            GraphKind::CallGraph { dir } => {
                for &root in &self.roots {
                    if root >= self.nodes.len() || out.len() >= MAX_TREE_ROWS {
                        capped_rows = out.len() >= MAX_TREE_ROWS;
                        break;
                    }
                    let node = &self.nodes[root];
                    let root_branch: Vec<(String, String)> = node.branch_key().into_iter().collect();
                    out.push(GraphRow {
                        text: format!("● {} {}", node.kind.label(), node.qualified_name),
                        detail: node_loc(node),
                        kind: RowKind::Root,
                        target: node.target.clone(),
                        focus_node: Some(root),
                        expand_node: None,
                        depth: 0,
                        branch_path: root_branch.clone(),
                        route_idx: None,
                        hop_idx: None,
                        site_count: 0,
                        sites_truncated: false,
                        ambiguous_hop: false,
                    });
                    if matches!(dir, CallDir::Callees | CallDir::Both) && !capped_rows {
                        if dir == CallDir::Both {
                            out.push(section_row("Callees (outgoing)"));
                        }
                        let mut path = HashSet::from([root]);
                        let mut seen = HashSet::from([root]);
                        let mut branch = root_branch.clone();
                        self.walk_calls(
                            root,
                            true,
                            0,
                            "",
                            expanded,
                            &out_adj,
                            &mut path,
                            &mut seen,
                            &mut branch,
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
                        let mut branch = root_branch;
                        self.walk_calls(
                            root,
                            false,
                            0,
                            "",
                            expanded,
                            &in_adj,
                            &mut path,
                            &mut seen,
                            &mut branch,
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
                depth: 0,
                branch_path: Vec::new(),
                route_idx: None,
                hop_idx: None,
                site_count: 0,
                sites_truncated: false,
                ambiguous_hop: false,
            });
        }
        out
    }

    fn flatten_entry_paths(&self, chosen_sites: &HashMap<(usize, usize), usize>, out: &mut Vec<GraphRow>) {
        let Some(ep) = &self.entry_paths else { return };
        if ep.routes.is_empty() {
            if let Some(target) = self.nodes.get(ep.target_node) {
                out.push(GraphRow {
                    text: format!("● {} {}", target.kind.label(), target.qualified_name),
                    detail: node_loc(target),
                    kind: RowKind::Root,
                    target: target.target.clone(),
                    focus_node: (!target.external).then_some(ep.target_node),
                    expand_node: None,
                    depth: 0,
                    branch_path: target.branch_key().into_iter().collect(),
                    route_idx: None,
                    hop_idx: None,
                    site_count: 0,
                    sites_truncated: false,
                    ambiguous_hop: false,
                });
            }
            for note in self.notes.iter().skip(1) {
                out.push(GraphRow {
                    text: format!("  {note}"),
                    detail: String::new(),
                    kind: RowKind::Section,
                    target: None,
                    focus_node: None,
                    expand_node: None,
                    depth: 1,
                    branch_path: Vec::new(),
                    route_idx: None,
                    hop_idx: None,
                    site_count: 0,
                    sites_truncated: false,
                    ambiguous_hop: false,
                });
            }
            return;
        }
        let total = ep.routes.len();
        for (r_idx, route) in ep.routes.iter().enumerate() {
            let Some(&head_nid) = route.node_ids.first() else { continue };
            let Some(head) = self.nodes.get(head_nid) else { continue };
            let hop_n = route.hops.len();
            let plural = if hop_n == 1 { "" } else { "s" };
            let ambig_tag = if route.has_ambiguous_hop { " · ⚠ ambiguous" } else { "" };
            out.push(GraphRow {
                text: format!(
                    "── Route {}/{total}: via {} [{}] ({hop_n} hop{plural}){ambig_tag} ──",
                    r_idx + 1,
                    head.name,
                    route.head_tag
                ),
                detail: String::new(),
                kind: RowKind::Section,
                target: None,
                focus_node: None,
                expand_node: None,
                depth: 0,
                branch_path: Vec::new(),
                route_idx: Some(r_idx),
                hop_idx: None,
                site_count: 0,
                sites_truncated: false,
                ambiguous_hop: route.has_ambiguous_hop,
            });
            let head_label = if head.external {
                format!("● [top-level] {}", head.name)
            } else {
                format!("● {} {}", head.kind.label(), head.qualified_name)
            };
            let head_detail = {
                let loc = node_loc(head);
                if loc.is_empty() { format!("[{}]", route.head_tag) } else { format!("{loc}  [{}]", route.head_tag) }
            };
            let mut branch_chain: Vec<(String, String)> = vec![(format!("route:{r_idx}"), head.qualified_name.clone())];
            out.push(GraphRow {
                text: head_label,
                detail: head_detail,
                kind: RowKind::Root,
                target: head.target.clone(),
                focus_node: (!head.external).then_some(head_nid),
                expand_node: None,
                depth: 0,
                branch_path: branch_chain.clone(),
                route_idx: Some(r_idx),
                hop_idx: None,
                site_count: 0,
                sites_truncated: false,
                ambiguous_hop: false,
            });
            for (h_idx, hop) in route.hops.iter().enumerate() {
                let Some(callee) = self.nodes.get(hop.callee_node) else { continue };
                let chosen = chosen_sites.get(&(r_idx, h_idx)).copied();
                let active = hop.active_site(chosen);
                let site_ambig = active.map(|s| s.ambiguous).unwrap_or(hop.ambiguous);
                let arrow = if site_ambig { "┄→" } else { "→" };
                let indent = " ".repeat(h_idx.min(12));
                let target = active.map(|s| NodeTarget {
                    rel_path: s.rel_path.clone(),
                    line: s.line,
                    col: s.col,
                    symbol_id: None,
                });
                let mut detail = active
                    .map(|s| {
                        let kind_prefix = if s.edge_kind == GraphEdgeKind::Branches { "branch at " } else { "at " };
                        format!("{kind_prefix}{}:{}", s.rel_path, u64::from(s.line) + 1)
                    })
                    .unwrap_or_default();
                if site_ambig {
                    if !detail.is_empty() {
                        detail.push_str(" · ");
                    }
                    detail.push_str("⚠ ambiguous");
                }
                let ckey = callee.branch_key().unwrap_or_else(|| (String::new(), callee.qualified_name.clone()));
                branch_chain.push(ckey);
                out.push(GraphRow {
                    text: format!("{indent}└─{arrow} {}", callee.qualified_name),
                    detail,
                    kind: RowKind::Node,
                    target,
                    focus_node: (!callee.external).then_some(hop.callee_node),
                    expand_node: None,
                    depth: h_idx + 1,
                    branch_path: branch_chain.clone(),
                    route_idx: Some(r_idx),
                    hop_idx: Some(h_idx),
                    site_count: hop.sites.len(),
                    sites_truncated: hop.sites_truncated,
                    ambiguous_hop: site_ambig,
                });
            }
        }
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
        branch_stack: &mut Vec<(String, String)>,
        out: &mut Vec<GraphRow>,
        capped_rows: &mut bool,
    ) {
        if *capped_rows {
            return;
        }
        if outgoing && self.collapsed.contains(&nid) {
            return;
        }
        if depth >= self.depth && !(outgoing && self.deepened.contains(&nid)) {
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
                depth: depth + 1,
                branch_path: Vec::new(),
                route_idx: None,
                hop_idx: None,
                site_count: 0,
                sites_truncated: false,
                ambiguous_hop: false,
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
            let child_depth = depth + 1;
            let arrow = match (outgoing, !child.candidates.is_empty()) {
                (true, true) => "┄→",
                (true, false) => "→",
                (false, true) => "┄←",
                (false, false) => "←",
            };
            let child_key = child.branch_key().unwrap_or_else(|| (String::new(), child.qualified_name.clone()));
            let mut row_branch = branch_stack.clone();
            row_branch.push(child_key.clone());

            if path.contains(&child_id) {
                out.push(GraphRow {
                    text: format!("{prefix}{branch}{arrow} ↻ -> {}", child.qualified_name),
                    detail: "cycle".into(),
                    kind: RowKind::Cycle,
                    target: child.target.clone(),
                    focus_node: Some(child_id),
                    expand_node: None,
                    depth: child_depth,
                    branch_path: row_branch,
                    route_idx: None,
                    hop_idx: None,
                    site_count: 0,
                    sites_truncated: false,
                    ambiguous_hop: false,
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
                    depth: child_depth,
                    branch_path: row_branch.clone(),
                    route_idx: None,
                    hop_idx: None,
                    site_count: 0,
                    sites_truncated: false,
                    ambiguous_hop: false,
                });
                if open {
                    for (ci, cand) in child.candidates.iter().enumerate() {
                        if out.len() >= MAX_TREE_ROWS {
                            *capped_rows = true;
                            return;
                        }
                        let clast = ci + 1 == child.candidates.len();
                        let cbranch = if clast { "└── " } else { "├── " };
                        let mut cand_branch = row_branch.clone();
                        cand_branch.push((cand.rel_path.clone(), cand.qualified_name.clone()));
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
                            depth: child_depth + 1,
                            branch_path: cand_branch,
                            route_idx: None,
                            hop_idx: None,
                            site_count: 0,
                            sites_truncated: false,
                            ambiguous_hop: false,
                        });
                    }
                }
                continue;
            }
            let force_deep = outgoing && self.deepened.contains(&child_id);
            let is_collapsed = outgoing && self.collapsed.contains(&child_id);
            let will_expand = !child.external && !is_collapsed && (child_depth < self.depth || force_deep);
            let already_expanded = will_expand && !seen.insert(child_id);
            let qual = edge.label.as_deref().map(|q| format!(" via {q}")).unwrap_or_default();
            let mut detail = if child.external {
                edge.call_site
                    .as_ref()
                    .map(|(p, l, _)| format!("{p}:{} (external)", l + 1))
                    .unwrap_or_else(|| "external".into())
            } else {
                node_loc(child)
            };
            if is_collapsed {
                if !detail.is_empty() {
                    detail.push_str(" · ");
                }
                detail.push_str("collapsed (o)");
            } else if already_expanded
                && (!adj.get(child_id).is_none_or(Vec::is_empty)
                    || self.capped.get(&child_id).copied().unwrap_or(0) > 0)
            {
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
                expand_node: (outgoing && !child.external).then_some(child_id),
                depth: child_depth,
                branch_path: row_branch,
                route_idx: None,
                hop_idx: None,
                site_count: 0,
                sites_truncated: false,
                ambiguous_hop: false,
            });
            if will_expand && !already_expanded {
                path.insert(child_id);
                branch_stack.push(child_key);
                self.walk_calls(
                    child_id,
                    outgoing,
                    child_depth,
                    &next_prefix,
                    expanded,
                    adj,
                    path,
                    seen,
                    branch_stack,
                    out,
                    capped_rows,
                );
                branch_stack.pop();
                path.remove(&child_id);
            }
        }
        if capped > 0 && !*capped_rows {
            if out.len() >= MAX_TREE_ROWS {
                *capped_rows = true;
                return;
            }
            let at_node_limit = self.nodes.len() >= MAX_NODES;
            let text = if at_node_limit {
                format!("{prefix}└── … {capped} more (node limit {MAX_NODES} reached)")
            } else {
                format!("{prefix}└── … {capped} more (press o to expand)")
            };
            out.push(GraphRow {
                text,
                detail: String::new(),
                kind: RowKind::More,
                target: None,
                focus_node: None,
                expand_node: (!at_node_limit).then_some(nid),
                depth: depth + 1,
                branch_path: Vec::new(),
                route_idx: None,
                hop_idx: None,
                site_count: 0,
                sites_truncated: false,
                ambiguous_hop: false,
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
                depth: 0,
                branch_path: Vec::new(),
                route_idx: None,
                hop_idx: None,
                site_count: 0,
                sites_truncated: false,
                ambiguous_hop: false,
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
                    depth: depth + 1,
                    branch_path: Vec::new(),
                    route_idx: None,
                    hop_idx: None,
                    site_count: 0,
                    sites_truncated: false,
                    ambiguous_hop: false,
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
                    depth: depth + 1,
                    branch_path: Vec::new(),
                    route_idx: None,
                    hop_idx: None,
                    site_count: 0,
                    sites_truncated: false,
                    ambiguous_hop: false,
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
                    depth: depth + 1,
                    branch_path: Vec::new(),
                    route_idx: None,
                    hop_idx: None,
                    site_count: 0,
                    sites_truncated: false,
                    ambiguous_hop: false,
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
                    depth: depth + 1,
                    branch_path: Vec::new(),
                    route_idx: None,
                    hop_idx: None,
                    site_count: 0,
                    sites_truncated: false,
                    ambiguous_hop: false,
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
                            depth: depth + 2,
                            branch_path: Vec::new(),
                            route_idx: None,
                            hop_idx: None,
                            site_count: 0,
                            sites_truncated: false,
                            ambiguous_hop: false,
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
                depth: depth + 1,
                branch_path: Vec::new(),
                route_idx: None,
                hop_idx: None,
                site_count: 0,
                sites_truncated: false,
                ambiguous_hop: false,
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
                depth: depth + 1,
                branch_path: Vec::new(),
                route_idx: None,
                hop_idx: None,
                site_count: 0,
                sites_truncated: false,
                ambiguous_hop: false,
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
        depth: 0,
        branch_path: Vec::new(),
        route_idx: None,
        hop_idx: None,
        site_count: 0,
        sites_truncated: false,
        ambiguous_hop: false,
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
            let fx = if lang == LanguageId::Assembly {
                crate::syntax::asm::scan(src)
            } else {
                let tree = languages::parse(lang, src.as_bytes()).unwrap();
                extract::extract(lang, &tree, src.as_bytes(), &extract::ExtractOptions::default())
            };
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
        let cancel = Arc::new(AtomicBool::new(false));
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
            opts: CallOpts::default(),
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
        let cancel = Arc::new(AtomicBool::new(false));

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
            deepened: HashSet::new(),
            collapsed: HashSet::new(),
            entry_paths: None,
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
            deepened: HashSet::new(),
            collapsed: HashSet::new(),
            entry_paths: None,
        };
        let t0 = std::time::Instant::now();
        let rows = cg.to_tree_rows(&HashSet::new());
        assert!(rows.len() <= MAX_TREE_ROWS + 1, "rows={}", rows.len());
        assert!(t0.elapsed() < std::time::Duration::from_millis(200), "took {:?}", t0.elapsed());
    }

    #[test]
    fn noise_filter_branch_overrides_and_strict_root_behave_deterministically() {
        let (_dir, store) = index_files(&[
            (
                "src/main.c",
                "void printf(const char *s) {}\n\
                 void log_info(const char *s) {}\n\
                 void login(void) {}\n\
                 void leaf(void) {}\n\
                 void init_hw(void) { leaf(); }\n\
                 int main(void) {\n\
                     printf(\"hi\");\n\
                     log_info(\"boot\");\n\
                     login();\n\
                     init_hw();\n\
                     return 0;\n\
                 }\n",
            ),
            ("other/main.c", "void other_callee(void) {}\nint main(void) { other_callee(); return 0; }\n"),
        ]);
        let reader = store.reader();
        let cancel = Arc::new(AtomicBool::new(false));

        let strict_def = DefKey {
            rel_path: "src/main.c".into(),
            lang: LanguageId::C,
            qualified_name: "main".into(),
            name: "main".into(),
            kind: SymbolKind::Function,
            line: 5,
            col: 4,
        };
        let mut opts = CallOpts {
            hide_noise: true,
            root_expanded: true,
            strict_root: Some(strict_def.clone()),
            branch_overrides: BTreeMap::new(),
        };
        let req = GraphRequest::CallGraph {
            name: "main".into(),
            rel_path: "src/main.c".into(),
            line: 5,
            col: 4,
            lang: LanguageId::C,
            symbol_id: None,
            dir: CallDir::Callees,
            depth: 1,
            expanded: HashSet::from([0]),
            opts: opts.clone(),
        };
        let g = build(&reader, &req, &cancel).unwrap();
        let names: Vec<&str> = g.nodes.iter().map(|n| n.name.as_str()).collect();
        assert!(names.contains(&"login"), "login must NOT be filtered as noise: {names:?}");
        assert!(names.contains(&"init_hw"), "init_hw missing: {names:?}");
        assert!(!names.contains(&"printf"), "printf should be hidden: {names:?}");
        assert!(!names.contains(&"log_info"), "log_info should be hidden: {names:?}");
        assert!(!names.contains(&"leaf"), "depth 1 should not expand init_hw yet: {names:?}");
        assert!(g.notes.iter().any(|n| n.contains("2 utility calls hidden")), "{:?}", g.notes);

        // Deepen `init_hw` in place at depth 1 -> reveals `leaf`.
        opts.branch_overrides.insert(("src/main.c".into(), "init_hw".into()), true);
        let req2 = GraphRequest::CallGraph {
            name: "main".into(),
            rel_path: "src/main.c".into(),
            line: 5,
            col: 4,
            lang: LanguageId::C,
            symbol_id: None,
            dir: CallDir::Callees,
            depth: 1,
            expanded: HashSet::from([0]),
            opts: opts.clone(),
        };
        let g2 = build(&reader, &req2, &cancel).unwrap();
        let rows2 = g2.to_tree_rows(&HashSet::from([0]));
        assert!(rows2.iter().any(|r| r.text.contains("leaf")), "deepened node should show leaf: {rows2:?}");

        // Explicit collapse at depth 2 hides `leaf` even inside global depth.
        opts.branch_overrides.insert(("src/main.c".into(), "init_hw".into()), false);
        let req3 = GraphRequest::CallGraph {
            name: "main".into(),
            rel_path: "src/main.c".into(),
            line: 5,
            col: 4,
            lang: LanguageId::C,
            symbol_id: None,
            dir: CallDir::Callees,
            depth: 2,
            expanded: HashSet::from([0]),
            opts,
        };
        let g3 = build(&reader, &req3, &cancel).unwrap();
        let rows3 = g3.to_tree_rows(&HashSet::from([0]));
        assert!(!rows3.iter().any(|r| r.text.contains("leaf")), "collapsed branch must hide leaf: {rows3:?}");
        assert!(rows3.iter().any(|r| r.detail.contains("collapsed (o)")), "{rows3:?}");

        // Missing strict root must error instead of falling back to `other/main.c`.
        let missing_req = GraphRequest::CallGraph {
            name: "main".into(),
            rel_path: "gone/main.c".into(),
            line: 0,
            col: 0,
            lang: LanguageId::C,
            symbol_id: None,
            dir: CallDir::Callees,
            depth: 1,
            expanded: HashSet::new(),
            opts: CallOpts {
                strict_root: Some(DefKey { rel_path: "gone/main.c".into(), ..strict_def }),
                ..Default::default()
            },
        };
        assert!(build(&reader, &missing_req, &cancel).is_err(), "strict root must never fall back to another file");
    }

    fn def_key_for(reader: &IndexReader, rel: &str, name: &str) -> DefKey {
        let syms = reader.symbols_by_name_in_file(rel, name).unwrap();
        let sym = syms.into_iter().find(|s| !s.is_declaration).expect("def present");
        DefKey::from_stored(&sym)
    }

    fn route_names(g: &Graph, route_idx: usize) -> Vec<String> {
        let ep = g.entry_paths.as_ref().unwrap();
        ep.routes[route_idx].node_ids.iter().map(|&id| g.nodes[id].qualified_name.clone()).collect()
    }

    #[test]
    fn entry_path_ranking_two_pass_suffix_suppression_and_alternatives() {
        let (_dir, store) = index_files(&[
            (
                "src/app.c",
                "void target(void) {}\n\
                 void tail(void) { target(); }\n\
                 void b1(void) { tail(); }\n\
                 void b2(void) { tail(); }\n\
                 void b3(void) { tail(); }\n\
                 void b4(void) { tail(); }\n\
                 void b5(void) { tail(); }\n\
                 void main(void) { b1(); }\n\
                 void Reset_Handler(void) { main(); }\n\
                 void pin_harness(void) { b1(); b2(); b3(); b4(); b5(); }\n",
            ),
            (
                "src/short_long.c",
                "void leaf(void) {}\n\
                 void mid(void) { leaf(); }\n\
                 void entry_sl(void) { leaf(); mid(); }\n",
            ),
            (
                "src/pin_dist.c",
                "void dst(void) {}\n\
                 void h1(void) { dst(); }\n\
                 void h2(void) { h1(); }\n\
                 void h3(void) { h2(); }\n\
                 void h4(void) { h3(); }\n\
                 void h5(void) { h4(); }\n\
                 void h6(void) { h5(); }\n\
                 void h7(void) { h6(); }\n\
                 void pin_app(void) { h7(); }\n\
                 void pin_test(void) { h1(); }\n",
            ),
        ]);
        let reader = store.reader();
        let cancel = Arc::new(AtomicBool::new(false));

        // 1. Nested entries: higher-ranked Reset_Handler (tier 1) suppresses strict suffix `main -> b1 -> tail -> target`
        //    when `main` is tier 3. Plus 5 alternatives from pinned harness + 1 prod route:
        //    Pass 1 picks best of `pin_harness` (tier 0) and `Reset_Handler` (tier 1), then Pass 2 fills remaining 3 slots!
        let entries = vec![
            EntryKey {
                def: def_key_for(&reader, "src/app.c", "pin_harness"),
                tier: 0,
                picker_rank: 0,
                tag: "pinned".into(),
            },
            EntryKey {
                def: def_key_for(&reader, "src/app.c", "Reset_Handler"),
                tier: 1,
                picker_rank: 1,
                tag: "ld: link.ld".into(),
            },
            EntryKey { def: def_key_for(&reader, "src/app.c", "main"), tier: 3, picker_rank: 2, tag: "lang".into() },
        ];
        let req = GraphRequest::EntryPath {
            strict_target: Some(def_key_for(&reader, "src/app.c", "target")),
            rel_path: "src/app.c".into(),
            line: 0,
            lang: LanguageId::C,
            entries,
        };
        let g = build(&reader, &req, &cancel).unwrap();
        let ep = g.entry_paths.as_ref().unwrap();
        assert_eq!(ep.routes.len(), 5, "should cap at 5 routes");
        assert!(!ep.partial_search, "display cap of 5 alone is not a search failure");
        let heads: Vec<&str> = ep.routes.iter().map(|r| g.nodes[r.node_ids[0]].name.as_str()).collect();
        assert_eq!(heads[0], "pin_harness", "Pass 1 slot 1 = pin");
        assert_eq!(heads[1], "Reset_Handler", "Pass 1 slot 2 = prod entry");
        assert!(
            !heads.contains(&"main"),
            "main -> b1 -> tail -> target must be suppressed as strict suffix of Reset_Handler"
        );
        assert_eq!(heads[2..].iter().filter(|&&h| h == "pin_harness").count(), 3, "Pass 2 fills 3 pin alternatives");

        // 2. When `main` IS pinned (tier 0), shorter pinned `main` comes BEFORE `Reset_Handler` (tier 1), and BOTH stay!
        let pinned_main_entries = vec![
            EntryKey { def: def_key_for(&reader, "src/app.c", "main"), tier: 0, picker_rank: 0, tag: "pinned".into() },
            EntryKey {
                def: def_key_for(&reader, "src/app.c", "Reset_Handler"),
                tier: 1,
                picker_rank: 1,
                tag: "ld: link.ld".into(),
            },
        ];
        let req2 = GraphRequest::EntryPath {
            strict_target: Some(def_key_for(&reader, "src/app.c", "target")),
            rel_path: "src/app.c".into(),
            line: 0,
            lang: LanguageId::C,
            entries: pinned_main_entries,
        };
        let g2 = build(&reader, &req2, &cancel).unwrap();
        let ep2 = g2.entry_paths.as_ref().unwrap();
        assert_eq!(ep2.routes.len(), 2);
        assert_eq!(route_names(&g2, 0), vec!["main", "b1", "tail", "target"]);
        assert_eq!(route_names(&g2, 1), vec!["Reset_Handler", "main", "b1", "tail", "target"]);

        // 3. Short route + longer route from the same entry (`entry_sl -> leaf` AND `entry_sl -> mid -> leaf`).
        let sl_req = GraphRequest::EntryPath {
            strict_target: Some(def_key_for(&reader, "src/short_long.c", "leaf")),
            rel_path: "src/short_long.c".into(),
            line: 0,
            lang: LanguageId::C,
            entries: vec![EntryKey {
                def: def_key_for(&reader, "src/short_long.c", "entry_sl"),
                tier: 0,
                picker_rank: 0,
                tag: "pinned".into(),
            }],
        };
        let gsl = build(&reader, &sl_req, &cancel).unwrap();
        assert_eq!(gsl.entry_paths.as_ref().unwrap().routes.len(), 2);
        assert_eq!(route_names(&gsl, 0), vec!["entry_sl", "leaf"]);
        assert_eq!(route_names(&gsl, 1), vec!["entry_sl", "mid", "leaf"]);

        // 4. Two pinned entries at different distances: 2-hop pinned test precedes 8-hop pinned app.
        let dist_req = GraphRequest::EntryPath {
            strict_target: Some(def_key_for(&reader, "src/pin_dist.c", "dst")),
            rel_path: "src/pin_dist.c".into(),
            line: 0,
            lang: LanguageId::C,
            entries: vec![
                EntryKey {
                    def: def_key_for(&reader, "src/pin_dist.c", "pin_app"),
                    tier: 0,
                    picker_rank: 0,
                    tag: "pinned".into(),
                },
                EntryKey {
                    def: def_key_for(&reader, "src/pin_dist.c", "pin_test"),
                    tier: 0,
                    picker_rank: 1,
                    tag: "pinned, test".into(),
                },
            ],
        };
        let gdist = build(&reader, &dist_req, &cancel).unwrap();
        assert_eq!(gdist.entry_paths.as_ref().unwrap().routes.len(), 2);
        assert_eq!(gdist.nodes[gdist.entry_paths.as_ref().unwrap().routes[0].node_ids[0]].name, "pin_test");
        assert_eq!(gdist.nodes[gdist.entry_paths.as_ref().unwrap().routes[1].node_ids[0]].name, "pin_app");
    }

    #[test]
    fn entry_path_confidence_private_native_alias_toplevel_cycles_and_budgets() {
        let (_dir, store) = index_files(&[
            // Two same-name `work` methods on Foo vs Bar, plus qualified vs unqualified callers!
            (
                "src/methods.rs",
                "struct Foo;\nstruct Bar;\n\
                 impl Foo { fn work() {} }\n\
                 impl Bar { fn work() {} }\n\
                 fn prod_main() { Foo::work(); }\n\
                 fn pin_ambig() { work(); }\n",
            ),
            // Same-file static private vs cross-file static rejection.
            ("src/priv_a.c", "static void secret(void) {}\nvoid local_caller(void) { secret(); }\n"),
            ("src/priv_b.c", "void remote_caller(void) { secret(); }\n"),
            // Native alias: assembly calling `_c_leaf` resolves to C `c_leaf`, while Python `c_leaf()` is rejected.
            ("src/native.c", "void c_leaf(void) {}\n"),
            ("src/boot.S", ".global _start\n_start:\n    bl _c_leaf\n"),
            ("scripts/py.py", "def py_entry():\n    c_leaf()\n"),
            // Top-level Python call (no enclosing function).
            ("scripts/top.py", "def py_target():\n    pass\npy_target()\n"),
            // Pure cycle: must NOT become a zero-caller fallback root!
            ("src/cycle.c", "void cyc_a(void) { cyc_b(); }\nvoid cyc_b(void) { cyc_a(); }\n"),
            // Multi-site hop (3 calls on distinct lines) + repeated raw calls before another caller.
            (
                "src/sites.c",
                "void multi_dst(void) {}\n\
                 void caller_a(void) {\n\
                     multi_dst();\n\
                     multi_dst();\n\
                     multi_dst();\n\
                 }\n\
                 void caller_b(void) { multi_dst(); }\n",
            ),
        ]);
        let reader = store.reader();
        let cancel = Arc::new(AtomicBool::new(false));

        // 1. Unambiguous production `prod_main` (tier 2) MUST beat ambiguous pinned `pin_ambig` (tier 0)!
        let foo_work = reader
            .symbols_by_name_in_file("src/methods.rs", "work")
            .unwrap()
            .into_iter()
            .find(|s| s.owner_type.as_deref() == Some("Foo"))
            .unwrap();
        let g_conf = build(
            &reader,
            &GraphRequest::EntryPath {
                strict_target: Some(DefKey::from_stored(&foo_work)),
                rel_path: "src/methods.rs".into(),
                line: foo_work.line,
                lang: LanguageId::Rust,
                entries: vec![
                    EntryKey {
                        def: def_key_for(&reader, "src/methods.rs", "pin_ambig"),
                        tier: 0,
                        picker_rank: 0,
                        tag: "pinned".into(),
                    },
                    EntryKey {
                        def: def_key_for(&reader, "src/methods.rs", "prod_main"),
                        tier: 2,
                        picker_rank: 1,
                        tag: "cargo: app".into(),
                    },
                ],
            },
            &cancel,
        )
        .unwrap();
        let ep_conf = g_conf.entry_paths.as_ref().unwrap();
        assert_eq!(ep_conf.routes.len(), 2);
        assert_eq!(g_conf.nodes[ep_conf.routes[0].node_ids[0]].name, "prod_main");
        assert!(!ep_conf.routes[0].has_ambiguous_hop);
        assert_eq!(g_conf.nodes[ep_conf.routes[1].node_ids[0]].name, "pin_ambig");
        assert!(ep_conf.routes[1].has_ambiguous_hop, "ambiguous pinned route must be flagged");

        // 2. Private C `static void secret`: only `local_caller` accepted, `remote_caller` rejected!
        let g_priv = build(
            &reader,
            &GraphRequest::EntryPath {
                strict_target: Some(def_key_for(&reader, "src/priv_a.c", "secret")),
                rel_path: "src/priv_a.c".into(),
                line: 0,
                lang: LanguageId::C,
                entries: vec![],
            },
            &cancel,
        )
        .unwrap();
        let ep_priv = g_priv.entry_paths.as_ref().unwrap();
        assert!(ep_priv.is_fallback_roots);
        assert_eq!(ep_priv.routes.len(), 1);
        assert_eq!(g_priv.nodes[ep_priv.routes[0].node_ids[0]].name, "local_caller");

        // 3. Native alias `_start -> bl _c_leaf -> c_leaf`, rejecting Python `py_entry`.
        let g_nat = build(
            &reader,
            &GraphRequest::EntryPath {
                strict_target: Some(def_key_for(&reader, "src/native.c", "c_leaf")),
                rel_path: "src/native.c".into(),
                line: 0,
                lang: LanguageId::C,
                entries: vec![
                    EntryKey {
                        def: def_key_for(&reader, "src/boot.S", "_start"),
                        tier: 1,
                        picker_rank: 0,
                        tag: "ld: link.ld".into(),
                    },
                    EntryKey {
                        def: def_key_for(&reader, "scripts/py.py", "py_entry"),
                        tier: 0,
                        picker_rank: 1,
                        tag: "pinned".into(),
                    },
                ],
            },
            &cancel,
        )
        .unwrap();
        let ep_nat = g_nat.entry_paths.as_ref().unwrap();
        assert_eq!(ep_nat.routes.len(), 1);
        assert_eq!(g_nat.nodes[ep_nat.routes[0].node_ids[0]].name, "_start");

        // 4. Top-level Python call becomes a synthetic file:line head.
        let g_top = build(
            &reader,
            &GraphRequest::EntryPath {
                strict_target: Some(def_key_for(&reader, "scripts/top.py", "py_target")),
                rel_path: "scripts/top.py".into(),
                line: 0,
                lang: LanguageId::Python,
                entries: vec![],
            },
            &cancel,
        )
        .unwrap();
        let ep_top = g_top.entry_paths.as_ref().unwrap();
        assert!(ep_top.is_fallback_roots);
        assert_eq!(ep_top.routes.len(), 1);
        assert_eq!(ep_top.routes[0].head_tag, "top-level");
        assert!(g_top.nodes[ep_top.routes[0].node_ids[0]].external);

        // 5. Pure cycle: zero fallback roots, cycle diagnostic present.
        let g_cyc = build(
            &reader,
            &GraphRequest::EntryPath {
                strict_target: Some(def_key_for(&reader, "src/cycle.c", "cyc_b")),
                rel_path: "src/cycle.c".into(),
                line: 0,
                lang: LanguageId::C,
                entries: vec![],
            },
            &cancel,
        )
        .unwrap();
        assert!(g_cyc.entry_paths.as_ref().unwrap().routes.is_empty());
        assert!(g_cyc.notes.iter().any(|n| n.contains("cycle")), "{:?}", g_cyc.notes);

        // 6. Multi-site aggregation: 3 calls from `caller_a` count as ONE hop with 3 sites in source order.
        let g_sites = build(
            &reader,
            &GraphRequest::EntryPath {
                strict_target: Some(def_key_for(&reader, "src/sites.c", "multi_dst")),
                rel_path: "src/sites.c".into(),
                line: 0,
                lang: LanguageId::C,
                entries: vec![
                    EntryKey {
                        def: def_key_for(&reader, "src/sites.c", "caller_a"),
                        tier: 0,
                        picker_rank: 0,
                        tag: "pinned".into(),
                    },
                    EntryKey {
                        def: def_key_for(&reader, "src/sites.c", "caller_b"),
                        tier: 1,
                        picker_rank: 1,
                        tag: "target".into(),
                    },
                ],
            },
            &cancel,
        )
        .unwrap();
        let ep_sites = g_sites.entry_paths.as_ref().unwrap();
        assert_eq!(ep_sites.routes.len(), 2);
        assert_eq!(ep_sites.routes[0].hops[0].sites.len(), 3);
        let lines: Vec<u32> = ep_sites.routes[0].hops[0].sites.iter().map(|s| s.line).collect();
        assert_eq!(lines, vec![2, 3, 4], "sites must be preserved in source order");

        // 7. Tight budgets mark `partial_search = true` honestly and NEVER misreport truncated
        //    callers as zero-caller fallback roots.
        let tight = EntryPathBudgets { max_raw_sites_per_def: 2, site_page_size: 2, ..Default::default() };
        let g_lim = build_entry_path_with_budgets(
            &reader,
            Some(&def_key_for(&reader, "src/sites.c", "multi_dst")),
            "src/sites.c",
            0,
            LanguageId::C,
            &[],
            tight,
            &cancel,
        )
        .unwrap();
        assert!(g_lim.entry_paths.as_ref().unwrap().partial_search);
        assert!(g_lim.notes.iter().any(|n| n.contains("Partial — search limit reached")), "{:?}", g_lim.notes);

        // 8. Dense branching graph hitting path-state cap terminates cleanly and marks partial.
        let mut dense = String::from("void sink(void) {}\n");
        for layer in 0..8 {
            for k in 0..3 {
                let next_calls = if layer == 0 {
                    "sink();".to_string()
                } else {
                    format!("l{}_0(); l{}_1(); l{}_2();", layer - 1, layer - 1, layer - 1)
                };
                dense.push_str(&format!("void l{layer}_{k}(void) {{ {next_calls} }}\n"));
            }
        }
        dense.push_str("void dense_entry(void) { l7_0(); l7_1(); l7_2(); }\n");
        let (_dir2, store2) = index_files(&[("src/dense.c", &dense)]);
        let reader2 = store2.reader();
        let state_cap = EntryPathBudgets { max_path_states: 40, ..Default::default() };
        let g_dense = build_entry_path_with_budgets(
            &reader2,
            Some(&def_key_for(&reader2, "src/dense.c", "sink")),
            "src/dense.c",
            0,
            LanguageId::C,
            &[EntryKey {
                def: def_key_for(&reader2, "src/dense.c", "dense_entry"),
                tier: 0,
                picker_rank: 0,
                tag: "pinned".into(),
            }],
            state_cap,
            &cancel,
        )
        .unwrap();
        assert!(g_dense.entry_paths.as_ref().unwrap().partial_search);
        assert!(!g_dense.entry_paths.as_ref().unwrap().routes.is_empty());
        assert!(!g_dense.entry_paths.as_ref().unwrap().is_fallback_roots);
        assert!(g_dense.notes.iter().any(|n| n.contains("Partial — search limit reached")));
    }

    #[test]
    fn qualified_call_is_not_hijacked_by_same_file_private_symbol() {
        let (_dir, store) = index_files(&[
            (
                "src/main.rs",
                "struct Foo;\n\
                 impl Foo { fn work() {} }\n\
                 struct Bar;\n\
                 impl Bar { pub fn work() {} }\n\
                 fn helper() {}\n\
                 fn main() {\n\
                     Bar::work();\n\
                     other::helper();\n\
                 }\n",
            ),
            ("src/other.rs", "pub fn helper() {}\n"),
        ]);
        let reader = store.reader();
        let cancel = Arc::new(AtomicBool::new(false));

        let works = reader.symbols_by_name_in_file("src/main.rs", "work").unwrap();
        let foo_work = works.iter().find(|s| s.owner_type.as_deref() == Some("Foo")).unwrap().clone();
        let bar_work = works.iter().find(|s| s.owner_type.as_deref() == Some("Bar")).unwrap().clone();
        let main_def = def_key_for(&reader, "src/main.rs", "main");
        let main_entry = EntryKey { def: main_def.clone(), tier: 0, picker_rank: 0, tag: "pinned".into() };

        // Entry Path on `Bar::work` must accept `main -> Bar::work` unambiguously.
        let g_bar = build(
            &reader,
            &GraphRequest::EntryPath {
                strict_target: Some(DefKey::from_stored(&bar_work)),
                rel_path: "src/main.rs".into(),
                line: bar_work.line,
                lang: LanguageId::Rust,
                entries: vec![main_entry.clone()],
            },
            &cancel,
        )
        .unwrap();
        let ep_bar = g_bar.entry_paths.as_ref().unwrap();
        assert!(!ep_bar.is_fallback_roots);
        assert_eq!(ep_bar.routes.len(), 1);
        assert!(!ep_bar.routes[0].has_ambiguous_hop);
        assert_eq!(route_names(&g_bar, 0), vec!["main", "Bar::work"]);

        // Entry Path on `Foo::work` must NOT accept `Bar::work()` as a caller.
        let g_foo = build(
            &reader,
            &GraphRequest::EntryPath {
                strict_target: Some(DefKey::from_stored(&foo_work)),
                rel_path: "src/main.rs".into(),
                line: foo_work.line,
                lang: LanguageId::Rust,
                entries: vec![main_entry.clone()],
            },
            &cancel,
        )
        .unwrap();
        let ep_foo = g_foo.entry_paths.as_ref().unwrap();
        assert!(ep_foo.is_fallback_roots);
        assert_eq!(ep_foo.routes.len(), 1);
        assert!(ep_foo.routes[0].hops.is_empty(), "Bar::work() must not reach Foo::work");

        // Entry Path on `other::helper` must not be rejected by private `fn helper()` in main.rs.
        let other_helper = def_key_for(&reader, "src/other.rs", "helper");
        let g_helper = build(
            &reader,
            &GraphRequest::EntryPath {
                strict_target: Some(other_helper),
                rel_path: "src/other.rs".into(),
                line: 0,
                lang: LanguageId::Rust,
                entries: vec![main_entry],
            },
            &cancel,
        )
        .unwrap();
        let ep_helper = g_helper.entry_paths.as_ref().unwrap();
        assert!(!ep_helper.is_fallback_roots);
        assert_eq!(ep_helper.routes.len(), 1);
        assert!(ep_helper.routes[0].has_ambiguous_hop);
        assert_eq!(route_names(&g_helper, 0), vec!["main", "helper"]);

        // Forward Call Graph on `main` must resolve `Bar::work()` to `Bar::work` and keep
        // `other::helper()` ambiguous rather than hijacking it to `main.rs::helper`.
        let g_cg = build(
            &reader,
            &GraphRequest::CallGraph {
                name: "main".into(),
                rel_path: "src/main.rs".into(),
                line: main_def.line,
                col: main_def.col,
                lang: LanguageId::Rust,
                symbol_id: None,
                dir: CallDir::Callees,
                depth: 1,
                expanded: HashSet::new(),
                opts: CallOpts::default(),
            },
            &cancel,
        )
        .unwrap();
        assert!(g_cg.nodes.iter().any(|n| n.qualified_name == "Bar::work"));
        assert!(!g_cg.nodes.iter().any(|n| n.qualified_name == "Foo::work"));
        let helper_node = g_cg.nodes.iter().find(|n| n.name == "helper").expect("helper node");
        assert_eq!(helper_node.candidates.len(), 2, "other::helper() must stay ambiguous");

        // `narrow_candidates` directly enforces the same qualifier/owner_type rules.
        let bar_work_id = bar_work.id;
        let narrowed_bar = narrow_candidates(vec![foo_work, bar_work], Some("Bar"), LanguageId::Rust, "src/main.rs");
        assert_eq!(narrowed_bar.len(), 1);
        assert_eq!(narrowed_bar[0].id, bar_work_id);

        let main_helper_sym = reader.symbols_by_name_in_file("src/main.rs", "helper").unwrap().pop().unwrap();
        let other_helper_sym = reader.symbols_by_name_in_file("src/other.rs", "helper").unwrap().pop().unwrap();
        let narrowed_mod =
            narrow_candidates(vec![main_helper_sym, other_helper_sym], Some("other"), LanguageId::Rust, "src/main.rs");
        assert_eq!(narrowed_mod.len(), 2, "module-qualified call must not be hijacked by same-file private fn");
    }

    #[test]
    fn entry_path_branching_dag_finds_routes_and_budget_exhaustion_avoids_false_fallback() {
        // (a) Equal-cost 7-hop fanout-4 DAG (4^6 = 4096 shortest paths) with tight path-state cap.
        let mut dag = String::from("void sink(void) {}\n");
        for layer in 0..6 {
            for k in 0..4 {
                let next_calls = if layer == 0 {
                    "sink();".to_string()
                } else {
                    format!("l{}_0(); l{}_1(); l{}_2(); l{}_3();", layer - 1, layer - 1, layer - 1, layer - 1)
                };
                dag.push_str(&format!("void l{layer}_{k}(void) {{ {next_calls} }}\n"));
            }
        }
        dag.push_str("void dag_entry(void) { l5_0(); l5_1(); l5_2(); l5_3(); }\n");

        // (a2) Branching DAG where ONLY the final hop into `dup_sink` is ambiguous.
        let mut ambig_dag = String::from("void dup_sink(void) {}\n");
        for layer in 0..5 {
            for k in 0..3 {
                let next_calls = if layer == 0 {
                    "dup_sink();".to_string()
                } else {
                    format!("a{}_0(); a{}_1(); a{}_2();", layer - 1, layer - 1, layer - 1)
                };
                ambig_dag.push_str(&format!("void a{layer}_{k}(void) {{ {next_calls} }}\n"));
            }
        }
        ambig_dag.push_str("void ambig_entry(void) { a4_0(); a4_1(); a4_2(); }\n");

        // (b) 5-hop chain where Phase 1 matches a known entry but Phase 2 hits `max_path_states = 2`.
        let chain = "void chain_dst(void) {}\n\
                     void c0(void) { chain_dst(); }\n\
                     void c1(void) { c0(); }\n\
                     void c2(void) { c1(); }\n\
                     void c3(void) { c2(); }\n\
                     void chain_entry(void) { c3(); }\n";

        let (_dir, store) = index_files(&[
            ("src/dag.c", &dag),
            ("src/ambig_dag.c", &ambig_dag),
            ("src/ambig_dup.c", "void dup_sink(void) {}\n"),
            ("src/chain.c", chain),
        ]);
        let reader = store.reader();
        let cancel = Arc::new(AtomicBool::new(false));

        let g_dag = build_entry_path_with_budgets(
            &reader,
            Some(&def_key_for(&reader, "src/dag.c", "sink")),
            "src/dag.c",
            0,
            LanguageId::C,
            &[EntryKey {
                def: def_key_for(&reader, "src/dag.c", "dag_entry"),
                tier: 0,
                picker_rank: 0,
                tag: "pinned".into(),
            }],
            EntryPathBudgets { max_path_states: 200, ..Default::default() },
            &cancel,
        )
        .unwrap();
        let ep_dag = g_dag.entry_paths.as_ref().unwrap();
        assert_eq!(ep_dag.routes.len(), 5, "Reverse(g) tie-breaking must reach sink in O(hops) pops");
        assert!(!ep_dag.is_fallback_roots);
        assert!(ep_dag.partial_search);
        assert!(ep_dag.routes.iter().all(|r| r.hops.len() == 7));

        let g_ambig = build_entry_path_with_budgets(
            &reader,
            Some(&def_key_for(&reader, "src/ambig_dag.c", "dup_sink")),
            "src/ambig_dag.c",
            0,
            LanguageId::C,
            &[EntryKey {
                def: def_key_for(&reader, "src/ambig_dag.c", "ambig_entry"),
                tier: 0,
                picker_rank: 0,
                tag: "pinned".into(),
            }],
            EntryPathBudgets { max_path_states: 80, ..Default::default() },
            &cancel,
        )
        .unwrap();
        let ep_ambig = g_ambig.entry_paths.as_ref().unwrap();
        assert_eq!(ep_ambig.routes.len(), 5, "ambiguous final hop must not trap goal behind prefix states");
        assert!(!ep_ambig.is_fallback_roots);
        assert!(ep_ambig.routes.iter().all(|r| r.has_ambiguous_hop && r.hops.len() == 6));

        let g_chain = build_entry_path_with_budgets(
            &reader,
            Some(&def_key_for(&reader, "src/chain.c", "chain_dst")),
            "src/chain.c",
            0,
            LanguageId::C,
            &[EntryKey {
                def: def_key_for(&reader, "src/chain.c", "chain_entry"),
                tier: 0,
                picker_rank: 0,
                tag: "pinned".into(),
            }],
            EntryPathBudgets { max_path_states: 2, ..Default::default() },
            &cancel,
        )
        .unwrap();
        let ep_chain = g_chain.entry_paths.as_ref().unwrap();
        assert!(ep_chain.routes.is_empty());
        assert!(!ep_chain.is_fallback_roots, "connected entry hitting budget must NOT emit fallback roots");
        assert!(ep_chain.partial_search);
        assert!(g_chain.notes.iter().any(|n| n.contains("Partial — search limit reached")));
        assert!(!g_chain.notes.iter().any(|n| n.contains("No known entry reached target")));
    }

    #[test]
    fn walk_calls_preserves_shared_callee_subtrees_and_bounds_deepened_diamonds() {
        let mk_fn = |id: usize, name: &str| GraphNode {
            id,
            symbol_id: Some(id as i64 + 1),
            name: name.into(),
            qualified_name: name.into(),
            kind: SymbolKind::Function,
            visibility: Visibility::Public,
            lang: LanguageId::C,
            target: Some(NodeTarget {
                rel_path: "a.c".into(),
                line: id as u32,
                col: 0,
                symbol_id: Some(id as i64 + 1),
            }),
            fields: Vec::new(),
            methods: Vec::new(),
            candidates: Vec::new(),
            external: false,
        };
        let mk_edge = |from: usize, to: usize| GraphEdge {
            from,
            to,
            kind: GraphEdgeKind::Calls,
            label: None,
            heuristic: true,
            call_site: None,
        };

        // Trigger A: `depth = 2`, `main -> A -> X` visits `X` at leaf depth 2 before `main -> X -> Y`.
        // `X` must still expand under `main -> X` so `Y` is not lost.
        let g_shared = Graph {
            title: "Shared".into(),
            kind: GraphKind::CallGraph { dir: CallDir::Callees },
            depth: 2,
            roots: vec![0],
            nodes: vec![mk_fn(0, "main"), mk_fn(1, "A"), mk_fn(2, "X"), mk_fn(3, "Y")],
            edges: vec![mk_edge(0, 1), mk_edge(0, 2), mk_edge(1, 2), mk_edge(2, 3)],
            capped: HashMap::new(),
            notes: Vec::new(),
            exact_server: None,
            deepened: HashSet::new(),
            collapsed: HashSet::new(),
            entry_paths: None,
        };
        let rows = g_shared.to_tree_rows(&HashSet::new());
        assert!(rows.iter().any(|r| r.text.contains('Y')), "shared callee subtree Y was dropped: {rows:?}");
        assert!(
            rows.iter().filter(|r| r.text.contains('X')).all(|r| !r.detail.contains("see above")),
            "X only expands once under main -> X: {rows:?}"
        );

        // Trigger B: 14-layer deepened diamond DAG (2^14 paths) must expand each deepened node once.
        let layers = 14usize;
        let mut nodes = vec![mk_fn(0, "main")];
        for l in 0..layers {
            nodes.push(mk_fn(1 + l * 2, &format!("l{l}_a")));
            nodes.push(mk_fn(2 + l * 2, &format!("l{l}_b")));
        }
        let leaf_id = nodes.len();
        nodes.push(mk_fn(leaf_id, "leaf"));
        let mut edges = vec![mk_edge(0, 1), mk_edge(0, 2)];
        for l in 0..(layers - 1) {
            let (a0, b0) = (1 + l * 2, 2 + l * 2);
            let (a1, b1) = (1 + (l + 1) * 2, 2 + (l + 1) * 2);
            edges.extend([mk_edge(a0, a1), mk_edge(a0, b1), mk_edge(b0, a1), mk_edge(b0, b1)]);
        }
        edges.push(mk_edge(1 + (layers - 1) * 2, leaf_id));
        edges.push(mk_edge(2 + (layers - 1) * 2, leaf_id));

        let g_diamond = Graph {
            title: "Deepened Diamond".into(),
            kind: GraphKind::CallGraph { dir: CallDir::Callees },
            depth: 1,
            roots: vec![0],
            nodes,
            edges,
            capped: HashMap::new(),
            notes: Vec::new(),
            exact_server: None,
            deepened: (1..leaf_id).collect(),
            collapsed: HashSet::new(),
            entry_paths: None,
        };
        let t0 = std::time::Instant::now();
        let drows = g_diamond.to_tree_rows(&HashSet::new());
        assert!(drows.len() < 100, "deepened diamond blew up to {} rows", drows.len());
        assert!(drows.iter().any(|r| r.text.contains("leaf")));
        assert!(drows.iter().any(|r| r.detail.contains("see above")));
        assert!(t0.elapsed() < std::time::Duration::from_millis(200));
    }

    #[test]
    fn entry_path_early_stop_waits_for_lexicographically_better_tied_routes() {
        let mk_cand =
            |head_id: usize, ambig: bool, tier: u8, hops: usize, picker_rank: usize, label: &str| CandidateRoute {
                head_id,
                has_ambiguous_hop: ambig,
                tier,
                picker_rank,
                nodes: vec![head_id, 999],
                hops: vec![0; hops],
                seq_keys: vec![
                    RouteKeyElem::TopLevel { rel_path: label.into(), line: 0, col: 0 },
                    RouteKeyElem::TopLevel { rel_path: "target".into(), line: 0, col: 0 },
                ],
            };
        let mk_frontier = |head_id: usize, tier: u8, picker_rank: usize, top: Option<(bool, usize)>| {
            let mut heap = BinaryHeap::new();
            if let Some((lb_ambig, lb_hops)) = top {
                heap.push(Reverse(PathSearchState {
                    lb_ambig,
                    lb_hops,
                    cur_ambig: false,
                    g: 1,
                    seq: head_id,
                    nodes: vec![head_id],
                    edges: Vec::new(),
                }));
            }
            EntryFrontier {
                head_id,
                info: ResolvedEntryHead { tier, picker_rank, tag: "entry".into(), is_entry: true },
                heap,
                completed: 1,
                wave1_pops: 1,
            }
        };

        // Direct check — Trigger A (`kept_heads.len() >= max_routes`):
        // Head 0 has a completed (true, 3) route and still has a tied (true, 3) state in its heap.
        let completed_a = vec![
            mk_cand(0, true, 0, 3, 0, "h0_b"),
            mk_cand(1, false, 0, 2, 1, "h1"),
            mk_cand(2, false, 0, 2, 2, "h2"),
            mk_cand(3, false, 0, 2, 3, "h3"),
            mk_cand(4, false, 0, 2, 4, "h4"),
        ];
        let frontiers_a_tied = vec![
            mk_frontier(0, 0, 0, Some((true, 3))),
            mk_frontier(1, 0, 1, None),
            mk_frontier(2, 0, 2, None),
            mk_frontier(3, 0, 3, None),
            mk_frontier(4, 0, 4, None),
        ];
        assert!(!can_early_stop(&frontiers_a_tied, &completed_a, 5));
        let frontiers_a_worse = vec![
            mk_frontier(0, 0, 0, Some((true, 4))),
            mk_frontier(1, 0, 1, None),
            mk_frontier(2, 0, 2, None),
            mk_frontier(3, 0, 3, None),
            mk_frontier(4, 0, 4, None),
        ];
        assert!(can_early_stop(&frontiers_a_worse, &completed_a, 5));

        // Direct check — Trigger B (`kept_heads.len() < max_routes`):
        // Head 0 (tier 0) fills Pass 1 + Pass 2 with 2-hop routes so `worst_rank = (false, 0, 2, 0)`,
        // while Head 1 (tier 3) in Pass 1 has a tied (false, 5) state remaining in its heap.
        let completed_b = vec![
            mk_cand(0, false, 0, 2, 0, "h0_a"),
            mk_cand(0, false, 0, 2, 0, "h0_b"),
            mk_cand(0, false, 0, 2, 0, "h0_c"),
            mk_cand(0, false, 0, 2, 0, "h0_d"),
            mk_cand(1, false, 3, 5, 1, "h1_b"),
        ];
        let frontiers_b_tied = vec![mk_frontier(0, 0, 0, None), mk_frontier(1, 3, 1, Some((false, 5)))];
        assert!(!can_early_stop(&frontiers_b_tied, &completed_b, 5));
        let frontiers_b_worse = vec![mk_frontier(0, 0, 0, None), mk_frontier(1, 3, 1, Some((false, 6)))];
        assert!(can_early_stop(&frontiers_b_worse, &completed_b, 5));

        // End-to-end check: `h1 -(unambig)-> bbb -(ambig)-> y1 -> target` completes before
        // `h1 -(ambig)-> aaa -(unambig)-> x1 -> target`, right across the `steps % 16` boundary.
        let (_dir, store) = index_files(&[
            (
                "src/tie.c",
                "void target(void) {}\n\
                 void x1(void) { target(); }\n\
                 void y1(void) { target(); }\n\
                 void aaa(void) { x1(); }\n\
                 void bbb(void) { y1(); }\n\
                 void h1(void) { aaa(); bbb(); }\n\
                 void p2_4(void) { target(); }\n\
                 void p2_3(void) { p2_4(); }\n\
                 void p2_2(void) { p2_3(); }\n\
                 void p2_1(void) { p2_2(); }\n\
                 void p2_0(void) { p2_1(); }\n\
                 void h2(void) { p2_0(); }\n\
                 void p3_4(void) { target(); }\n\
                 void p3_3(void) { p3_4(); }\n\
                 void p3_2(void) { p3_3(); }\n\
                 void p3_1(void) { p3_2(); }\n\
                 void p3_0(void) { p3_1(); }\n\
                 void h3(void) { p3_0(); }\n\
                 void p4_4(void) { target(); }\n\
                 void p4_3(void) { p4_4(); }\n\
                 void p4_2(void) { p4_3(); }\n\
                 void p4_1(void) { p4_2(); }\n\
                 void p4_0(void) { p4_1(); }\n\
                 void h4(void) { p4_0(); }\n\
                 void p5_3(void) { target(); }\n\
                 void p5_2(void) { p5_3(); }\n\
                 void p5_1(void) { p5_2(); }\n\
                 void p5_0(void) { p5_1(); }\n\
                 void h5(void) { p5_0(); }\n",
            ),
            ("src/dup.c", "void aaa(void) {}\nvoid y1(void) {}\n"),
        ]);
        let reader = store.reader();
        let cancel = Arc::new(AtomicBool::new(false));
        let entries: Vec<EntryKey> = ["h1", "h2", "h3", "h4", "h5"]
            .iter()
            .enumerate()
            .map(|(rank, name)| EntryKey {
                def: def_key_for(&reader, "src/tie.c", name),
                tier: 0,
                picker_rank: rank,
                tag: "pinned".into(),
            })
            .collect();
        let g = build(
            &reader,
            &GraphRequest::EntryPath {
                strict_target: Some(def_key_for(&reader, "src/tie.c", "target")),
                rel_path: "src/tie.c".into(),
                line: 0,
                lang: LanguageId::C,
                entries,
            },
            &cancel,
        )
        .unwrap();
        let ep = g.entry_paths.as_ref().unwrap();
        let h1_idx = ep.routes.iter().position(|r| g.nodes[r.node_ids[0]].name == "h1").expect("h1 route");
        assert_eq!(route_names(&g, h1_idx), vec!["h1", "aaa", "x1", "target"]);
    }

    #[test]
    fn entry_path_paging_abort_on_caller_cap_marks_sites_truncated() {
        let (_dir, store) = index_files(&[(
            "src/paging.c",
            "void foo(void) {}\n\
             void c1(void) { foo(); }\n\
             void c2(void) { foo(); }\n\
             void c3(void) { foo(); }\n\
             void c4(void) { foo(); }\n",
        )]);
        let reader = store.reader();
        let cancel = Arc::new(AtomicBool::new(false));
        let g = build_entry_path_with_budgets(
            &reader,
            Some(&def_key_for(&reader, "src/paging.c", "foo")),
            "src/paging.c",
            0,
            LanguageId::C,
            &[EntryKey {
                def: def_key_for(&reader, "src/paging.c", "c1"),
                tier: 0,
                picker_rank: 0,
                tag: "pinned".into(),
            }],
            EntryPathBudgets { max_callers_per_def: 2, site_page_size: 3, ..Default::default() },
            &cancel,
        )
        .unwrap();
        let ep = g.entry_paths.as_ref().unwrap();
        assert!(ep.partial_search);
        assert_eq!(ep.routes.len(), 1);
        assert_eq!(ep.routes[0].hops[0].sites.len(), 1);
        assert!(
            ep.routes[0].hops[0].sites_truncated,
            "paging abort on caller_cap_hit must mark admitted hops as sites_truncated"
        );
    }

    #[test]
    fn startup_flow_hide_noise_scans_up_to_max_noise_scan_sites() {
        let mut src = String::from(
            "void log_info(const char *s) {}\n\
             void real_a(void) {}\n\
             void real_b(void) {}\n\
             void real_c(void) {}\n\
             void child(void) {\n",
        );
        for i in 0..110 {
            src.push_str(&format!("    log_info(\"msg {i}\");\n"));
        }
        src.push_str(
            "    real_a();\n\
                 real_b();\n\
                 real_c();\n\
             }\n\
             int main(void) {\n\
                 child();\n\
                 return 0;\n\
             }\n",
        );
        let (_dir, store) = index_files(&[("src/noise.c", &src)]);
        let reader = store.reader();
        let cancel = Arc::new(AtomicBool::new(false));
        let main_def = def_key_for(&reader, "src/noise.c", "main");
        let g = build(
            &reader,
            &GraphRequest::CallGraph {
                name: "main".into(),
                rel_path: "src/noise.c".into(),
                line: main_def.line,
                col: main_def.col,
                lang: LanguageId::C,
                symbol_id: None,
                dir: CallDir::Callees,
                depth: 2,
                expanded: HashSet::new(),
                opts: CallOpts { hide_noise: true, root_expanded: true, ..Default::default() },
            },
            &cancel,
        )
        .unwrap();
        let names: Vec<&str> = g.nodes.iter().map(|n| n.name.as_str()).collect();
        assert!(names.contains(&"real_a"), "missing real_a: {names:?}");
        assert!(names.contains(&"real_b"), "missing real_b: {names:?}");
        assert!(names.contains(&"real_c"), "missing real_c: {names:?}");
        assert!(
            !g.notes.iter().any(|n| n.contains("raw call-site scan capped")),
            "113 raw sites must not hit 512 cap: {:?}",
            g.notes
        );
    }

    #[test]
    fn call_graph_callers_honors_root_expanded() {
        let mut src = String::from("void target(void) {}\n");
        for i in 0..16 {
            src.push_str(&format!("void caller_{i:02}(void) {{ target(); }}\n"));
        }
        let (_dir, store) = index_files(&[("src/callers.c", &src)]);
        let reader = store.reader();
        let cancel = Arc::new(AtomicBool::new(false));

        let g_exp = build(
            &reader,
            &GraphRequest::CallGraph {
                name: "target".into(),
                rel_path: "src/callers.c".into(),
                line: 0,
                col: 5,
                lang: LanguageId::C,
                symbol_id: None,
                dir: CallDir::Callers,
                depth: 1,
                expanded: HashSet::new(),
                opts: CallOpts { root_expanded: true, ..Default::default() },
            },
            &cancel,
        )
        .unwrap();
        assert_eq!(g_exp.nodes.len(), 17, "root_expanded must admit all 16 callers without capping");
        assert!(g_exp.capped.is_empty());

        let g_default = build(
            &reader,
            &GraphRequest::CallGraph {
                name: "target".into(),
                rel_path: "src/callers.c".into(),
                line: 0,
                col: 5,
                lang: LanguageId::C,
                symbol_id: None,
                dir: CallDir::Callers,
                depth: 1,
                expanded: HashSet::new(),
                opts: CallOpts::default(),
            },
            &cancel,
        )
        .unwrap();
        assert_eq!(g_default.capped.get(&0), Some(&4));
    }

    #[test]
    fn entry_path_native_header_static_inline_double_underscore_alias_and_defs_trunc() {
        let (_dir, store) = index_files(&[
            ("include/regs.h", "static inline void write_reg(void) {}\n"),
            ("src/driver.c", "void main(void) { write_reg(); }\n"),
            ("src/tu.c", "static void tu_priv(void) {}\n"),
            ("src/other.c", "void other_main(void) { tu_priv(); }\n"),
            ("src/core.c", "void __init_core(void) {}\n"),
            ("src/boot.S", ".global _start\n_start:\n    bl _init_core\n"),
            ("src/a0.c", "static void shared_fn(void) {}\n"),
            ("src/a1.c", "static void shared_fn(void) {}\n"),
            ("src/a2.c", "static void shared_fn(void) {}\n"),
            ("src/a3.c", "static void shared_fn(void) {}\n"),
            ("src/z_global.c", "void shared_fn(void) {}\n"),
            ("include/z_proto.h", "void shared_fn(void);\n"),
            ("src/caller.c", "void caller_main(void) { shared_fn(); }\n"),
        ]);
        let reader = store.reader();
        let cancel = Arc::new(AtomicBool::new(false));

        // (a) Header `static inline` function is reachable cross-file, while `.c` `static` is not.
        let g_hdr = build(
            &reader,
            &GraphRequest::EntryPath {
                strict_target: Some(def_key_for(&reader, "include/regs.h", "write_reg")),
                rel_path: "include/regs.h".into(),
                line: 0,
                lang: LanguageId::C,
                entries: vec![EntryKey {
                    def: def_key_for(&reader, "src/driver.c", "main"),
                    tier: 0,
                    picker_rank: 0,
                    tag: "pinned".into(),
                }],
            },
            &cancel,
        )
        .unwrap();
        let ep_hdr = g_hdr.entry_paths.as_ref().unwrap();
        assert!(!ep_hdr.is_fallback_roots);
        assert_eq!(ep_hdr.routes.len(), 1);
        assert!(!ep_hdr.routes[0].has_ambiguous_hop);
        assert_eq!(route_names(&g_hdr, 0), vec!["main", "write_reg"]);

        let g_tu = build(
            &reader,
            &GraphRequest::EntryPath {
                strict_target: Some(def_key_for(&reader, "src/tu.c", "tu_priv")),
                rel_path: "src/tu.c".into(),
                line: 0,
                lang: LanguageId::C,
                entries: vec![EntryKey {
                    def: def_key_for(&reader, "src/other.c", "other_main"),
                    tier: 0,
                    picker_rank: 0,
                    tag: "pinned".into(),
                }],
            },
            &cancel,
        )
        .unwrap();
        assert!(g_tu.entry_paths.as_ref().unwrap().is_fallback_roots);
        assert!(g_tu.entry_paths.as_ref().unwrap().routes[0].hops.is_empty());

        // (b) Double-underscore C symbol `__init_core` reached by assembly `bl _init_core`.
        let g_du = build(
            &reader,
            &GraphRequest::EntryPath {
                strict_target: Some(def_key_for(&reader, "src/core.c", "__init_core")),
                rel_path: "src/core.c".into(),
                line: 0,
                lang: LanguageId::C,
                entries: vec![EntryKey {
                    def: def_key_for(&reader, "src/boot.S", "_start"),
                    tier: 1,
                    picker_rank: 0,
                    tag: "ld: link.ld".into(),
                }],
            },
            &cancel,
        )
        .unwrap();
        let ep_du = g_du.entry_paths.as_ref().unwrap();
        assert!(!ep_du.is_fallback_roots);
        assert_eq!(ep_du.routes.len(), 1);
        assert!(!ep_du.routes[0].has_ambiguous_hop);
        assert_eq!(route_names(&g_du, 0), vec!["_start", "__init_core"]);

        // (c) Truncated cross-file `static` defs leaving filtered `defs` empty must not fall
        // through to declarations: global def stays accepted (ambiguous) and declaration rejected.
        let g_trunc = build_entry_path_with_budgets(
            &reader,
            Some(&def_key_for(&reader, "src/z_global.c", "shared_fn")),
            "src/z_global.c",
            0,
            LanguageId::C,
            &[EntryKey {
                def: def_key_for(&reader, "src/caller.c", "caller_main"),
                tier: 0,
                picker_rank: 0,
                tag: "pinned".into(),
            }],
            EntryPathBudgets { candidate_lookup_limit: 3, ..Default::default() },
            &cancel,
        )
        .unwrap();
        let ep_trunc = g_trunc.entry_paths.as_ref().unwrap();
        assert!(!ep_trunc.is_fallback_roots);
        assert_eq!(ep_trunc.routes.len(), 1);
        assert!(ep_trunc.routes[0].has_ambiguous_hop);
        assert_eq!(route_names(&g_trunc, 0), vec!["caller_main", "shared_fn"]);

        let snap = reader.snapshot(&cancel).unwrap().unwrap();
        let proto = snap
            .symbols_by_name_in_file("include/z_proto.h", "shared_fn")
            .unwrap()
            .into_iter()
            .find(|s| s.is_declaration)
            .expect("header prototype present");
        let mut cache = HashMap::new();
        let verdict =
            resolve_incoming_site(&snap, "src/caller.c", LanguageId::C, "shared_fn", None, &proto, 3, &mut cache)
                .unwrap();
        assert_eq!(verdict, SiteVerdict::Reject, "truncated defs must not fall through to header declaration");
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
            (
                "a.rs",
                "struct S;\nimpl S { fn run(&self) { helper(); } }\nfn helper() {}\nfn caller(s: S) { s.run(); }\n",
            ),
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
        let never = Arc::new(AtomicBool::new(false));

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
            opts: CallOpts::default(),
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
            opts: CallOpts::default(),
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
            opts: CallOpts::default(),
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
            opts: CallOpts::default(),
        };
        let fg_exp = build(&reader, &fan_req_exp, &never).unwrap();
        assert!(fg_exp.capped.get(&0).copied().unwrap_or(0) == 0);
        assert_eq!(fg_exp.edges.len(), 16);

        // 4. Pre-cancelled BFS returns Err("cancelled").
        let cancelled = Arc::new(AtomicBool::new(true));
        assert!(build(&reader, &fan_req_exp, &cancelled).is_err());

        // 5. UML incoming edges: focusing on base trait `Runner` shows incoming `Implements` edge from `App`.
        let (_d2, s2) = index_files(&[(
            "t.rs",
            "pub trait Base { fn go(&self); }\npub struct Impl;\nimpl Base for Impl { fn go(&self) {} }\n",
        )]);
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
