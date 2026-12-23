//! Injection-safe graph serializers (Mermaid, PlantUML, Graphviz DOT, Unicode) and
//! opt-in `:export-graph[!] <fmt> [path]` file writing with symlink / `.git/` guards.

use std::collections::{HashMap, HashSet};
#[cfg(not(unix))]
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Component, Path, PathBuf};

use crate::config;
use crate::graph::model::{EntryRoute, Graph, GraphEdgeKind, GraphKind, UmlDetail};

/// Which route(s) to serialize when exporting a [`GraphKind::EntryPath`] graph.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryExportScope {
    ActiveRoute(usize),
    AllRoutes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportFormat {
    Mermaid,
    PlantUml,
    Dot,
    Unicode,
}

impl ExportFormat {
    pub fn parse(s: &str) -> Option<ExportFormat> {
        match s.trim().to_ascii_lowercase().as_str() {
            "mermaid" | "mmd" | "m" => Some(ExportFormat::Mermaid),
            "plantuml" | "puml" | "p" => Some(ExportFormat::PlantUml),
            "dot" | "graphviz" | "gv" | "d" => Some(ExportFormat::Dot),
            "unicode" | "text" | "txt" | "u" => Some(ExportFormat::Unicode),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ExportFormat::Mermaid => "Mermaid",
            ExportFormat::PlantUml => "PlantUML",
            ExportFormat::Dot => "Graphviz DOT",
            ExportFormat::Unicode => "Unicode",
        }
    }
}

/// Renders `graph` in the requested format using opaque synthetic IDs (`n0`, `n1`, ...)
/// and strict per-format escaping so hostile symbol names cannot inject directives.
pub fn render(graph: &Graph, fmt: ExportFormat) -> String {
    if graph.kind == GraphKind::EntryPath {
        return render_entry_path(graph, &HashMap::new(), EntryExportScope::ActiveRoute(0), false, fmt);
    }
    match fmt {
        ExportFormat::Mermaid => render_mermaid(graph),
        ExportFormat::PlantUml => render_plantuml(graph),
        ExportFormat::Dot => render_dot(graph),
        ExportFormat::Unicode => render_unicode(graph),
    }
}

/// Renders an Entry Path graph in `fmt`, either for only the active route or for all routes
/// as separate numbered sequences with route-local node IDs (`r1_n0`, `r1_n1`, ...).
/// Never merges shared functions across routes and preserves selected sites, ambiguity
/// markers, and incomplete/stale warnings.
pub fn render_entry_path(
    graph: &Graph,
    chosen_sites: &HashMap<(usize, usize), usize>,
    scope: EntryExportScope,
    stale: bool,
    fmt: ExportFormat,
) -> String {
    let Some(ep) = &graph.entry_paths else {
        return render_unicode(graph);
    };
    let mut warnings: Vec<String> = vec!["Possible static paths — heuristic (not observed execution)".into()];
    if ep.is_fallback_roots && !ep.routes.is_empty() {
        warnings.push("No known entry reached target — showing nearest observed roots".into());
    }
    if ep.partial_search {
        warnings.push("WARNING: Partial — search limit reached".into());
    }
    if stale {
        warnings.push("WARNING: Stale graph — workspace changed since this path was built".into());
    }
    if ep.routes.is_empty() {
        for n in graph.notes.iter().skip(1) {
            if !warnings.iter().any(|w| w.contains(n.as_str())) {
                warnings.push(n.clone());
            }
        }
    }

    let indices: Vec<usize> = if ep.routes.is_empty() {
        Vec::new()
    } else {
        match scope {
            EntryExportScope::ActiveRoute(idx) => vec![idx.min(ep.routes.len() - 1)],
            EntryExportScope::AllRoutes => (0..ep.routes.len()).collect(),
        }
    };
    let total = ep.routes.len();

    let node_label = |graph: &Graph, route: &EntryRoute, step: usize, nid: usize| -> String {
        let Some(node) = graph.nodes.get(nid) else { return "?".into() };
        let base = if node.external { format!("[top-level] {}", node.name) } else { node.qualified_name.clone() };
        if step == 0 {
            format!("{base} [{}]", route.head_tag)
        } else if let Some(t) = &node.target {
            format!("{base} ({}:{})", t.rel_path, u64::from(t.line) + 1)
        } else {
            base
        }
    };
    let hop_edge_label = |r_idx: usize, h_idx: usize, route: &EntryRoute| -> String {
        let hop = &route.hops[h_idx];
        let chosen = chosen_sites.get(&(r_idx, h_idx)).copied();
        let active_idx = chosen.filter(|&i| i < hop.sites.len()).unwrap_or(0);
        let Some(site) = hop.sites.get(active_idx) else { return "calls".into() };
        let mut lbl = format!("{} at {}:{}", site.edge_kind.label(), site.rel_path, u64::from(site.line) + 1);
        if hop.sites.len() > 1 || hop.sites_truncated {
            let plus = if hop.sites_truncated { "+" } else { "" };
            lbl.push_str(&format!(" (site {}/{}{plus})", active_idx + 1, hop.sites.len()));
        }
        if site.ambiguous {
            lbl.push_str(" [AMBIGUOUS]");
        }
        lbl
    };

    match fmt {
        ExportFormat::Mermaid => {
            let mut out = String::new();
            out.push_str("%% Generated by srcscope — Entry Path (dashed edges are heuristic)\n");
            for w in &warnings {
                out.push_str(&format!("%% {}\n", clean_line(w)));
            }
            out.push_str("flowchart TD\n");
            if indices.is_empty() {
                if let Some(t) = graph.nodes.get(ep.target_node) {
                    let lbl = escape_mermaid(&t.qualified_name);
                    out.push_str(&format!("    r0_n0[\"{lbl}\"]\n"));
                }
                return out;
            }
            for &r_idx in &indices {
                let route = &ep.routes[r_idx];
                let r_num = r_idx + 1;
                let head_name =
                    route.node_ids.first().and_then(|&id| graph.nodes.get(id)).map(|n| n.name.as_str()).unwrap_or("?");
                let amb = if route.has_ambiguous_hop { " [AMBIGUOUS]" } else { "" };
                let sub_lbl =
                    escape_mermaid(&format!("Route {r_num}/{total}: via {head_name} [{}]{amb}", route.head_tag));
                out.push_str(&format!("    subgraph r{r_num}[\"{sub_lbl}\"]\n"));
                for (step, &nid) in route.node_ids.iter().enumerate() {
                    let lbl = escape_mermaid(&node_label(graph, route, step, nid));
                    out.push_str(&format!("        r{r_num}_n{step}[\"{lbl}\"]\n"));
                }
                for h_idx in 0..route.hops.len() {
                    let elbl = escape_mermaid(&hop_edge_label(r_idx, h_idx, route));
                    out.push_str(&format!("        r{r_num}_n{h_idx} -.->|\"{elbl}\"| r{r_num}_n{}\n", h_idx + 1));
                }
                out.push_str("    end\n");
            }
            out
        }
        ExportFormat::PlantUml => {
            let mut out = String::new();
            out.push_str("@startuml\n");
            out.push_str("' Generated by srcscope — Entry Path (dashed edges are heuristic)\n");
            for w in &warnings {
                out.push_str(&format!("' {}\n", clean_line(w)));
            }
            if indices.is_empty() {
                if let Some(t) = graph.nodes.get(ep.target_node) {
                    let lbl = escape_plantuml(&t.qualified_name);
                    out.push_str(&format!("rectangle \"{lbl}\" as r0_n0\n"));
                }
                out.push_str("@enduml\n");
                return out;
            }
            for &r_idx in &indices {
                let route = &ep.routes[r_idx];
                let r_num = r_idx + 1;
                let head_name =
                    route.node_ids.first().and_then(|&id| graph.nodes.get(id)).map(|n| n.name.as_str()).unwrap_or("?");
                let amb = if route.has_ambiguous_hop { " AMBIGUOUS" } else { "" };
                let pkg = escape_plantuml(&format!("Route {r_num}/{total}: via {head_name} ({}){amb}", route.head_tag));
                out.push_str(&format!("package \"{pkg}\" as route_{r_num} {{\n"));
                for (step, &nid) in route.node_ids.iter().enumerate() {
                    let lbl = escape_plantuml(&node_label(graph, route, step, nid));
                    out.push_str(&format!("  rectangle \"{lbl}\" as r{r_num}_n{step}\n"));
                }
                for h_idx in 0..route.hops.len() {
                    let elbl = escape_plantuml(&hop_edge_label(r_idx, h_idx, route));
                    out.push_str(&format!("  r{r_num}_n{h_idx} ..> r{r_num}_n{} : {elbl}\n", h_idx + 1));
                }
                out.push_str("}\n");
            }
            out.push_str("@enduml\n");
            out
        }
        ExportFormat::Dot => {
            let mut out = String::new();
            out.push_str("// Generated by srcscope — Entry Path (dashed edges are heuristic)\n");
            for w in &warnings {
                out.push_str(&format!("// {}\n", clean_line(w)));
            }
            out.push_str("digraph srcscope {\n");
            out.push_str("  node [shape=box];\n");
            if indices.is_empty() {
                if let Some(t) = graph.nodes.get(ep.target_node) {
                    let lbl = escape_dot(&t.qualified_name);
                    out.push_str(&format!("  r0_n0 [label=\"{lbl}\"];\n"));
                }
                out.push_str("}\n");
                return out;
            }
            for &r_idx in &indices {
                let route = &ep.routes[r_idx];
                let r_num = r_idx + 1;
                let head_name =
                    route.node_ids.first().and_then(|&id| graph.nodes.get(id)).map(|n| n.name.as_str()).unwrap_or("?");
                let amb = if route.has_ambiguous_hop { " [AMBIGUOUS]" } else { "" };
                let clbl = escape_dot(&format!("Route {r_num}/{total}: via {head_name} [{}]{amb}", route.head_tag));
                out.push_str(&format!("  subgraph cluster_r{r_num} {{\n"));
                out.push_str(&format!("    label=\"{clbl}\";\n"));
                for (step, &nid) in route.node_ids.iter().enumerate() {
                    let lbl = escape_dot(&node_label(graph, route, step, nid));
                    out.push_str(&format!("    r{r_num}_n{step} [label=\"{lbl}\"];\n"));
                }
                for h_idx in 0..route.hops.len() {
                    let elbl = escape_dot(&hop_edge_label(r_idx, h_idx, route));
                    out.push_str(&format!(
                        "    r{r_num}_n{h_idx} -> r{r_num}_n{} [style=dashed, label=\"{elbl}\"];\n",
                        h_idx + 1
                    ));
                }
                out.push_str("  }\n");
            }
            out.push_str("}\n");
            out
        }
        ExportFormat::Unicode => {
            let mut out = String::new();
            out.push_str(&clean_line(&graph.title));
            out.push('\n');
            for w in &warnings {
                out.push_str("  [");
                out.push_str(&clean_line(w));
                out.push_str("]\n");
            }
            if indices.is_empty() {
                if let Some(t) = graph.nodes.get(ep.target_node) {
                    out.push_str(&format!("● {}\n", clean_line(&t.qualified_name)));
                }
                return out;
            }
            for &r_idx in &indices {
                let route = &ep.routes[r_idx];
                let r_num = r_idx + 1;
                let head_name =
                    route.node_ids.first().and_then(|&id| graph.nodes.get(id)).map(|n| n.name.as_str()).unwrap_or("?");
                let amb = if route.has_ambiguous_hop { " · ⚠ ambiguous" } else { "" };
                out.push_str(&format!(
                    "\n── Route {r_num}/{total}: via {} [{}]{amb} ──\n",
                    clean_line(head_name),
                    clean_line(&route.head_tag)
                ));
                if let Some(&hid) = route.node_ids.first() {
                    out.push_str(&format!("● {}\n", clean_line(&node_label(graph, route, 0, hid))));
                }
                for (h_idx, hop) in route.hops.iter().enumerate() {
                    let chosen = chosen_sites.get(&(r_idx, h_idx)).copied();
                    let active = hop.active_site(chosen);
                    let arrow = if active.is_some_and(|s| s.ambiguous) { "┄→" } else { "→" };
                    let cname = graph.nodes.get(hop.callee_node).map(|n| n.qualified_name.as_str()).unwrap_or("?");
                    let elbl = hop_edge_label(r_idx, h_idx, route);
                    out.push_str(&format!(
                        "{}└─{arrow} {}  ({})\n",
                        " ".repeat(h_idx.min(12)),
                        clean_line(cname),
                        clean_line(&elbl)
                    ));
                }
            }
            out.push_str(
                "\nLegend: dashed arrows (┄→) denote ambiguous static resolution; all routes are heuristic.\n",
            );
            out
        }
    }
}

fn render_mermaid(graph: &Graph) -> String {
    let mut out = String::new();
    out.push_str("%% Generated by srcscope — dashed edges are heuristic (name-based)\n");
    match graph.kind {
        GraphKind::CallGraph { .. } | GraphKind::EntryPath => {
            out.push_str("flowchart TD\n");
            for n in &graph.nodes {
                let label = escape_mermaid(&n.qualified_name);
                out.push_str(&format!("    n{}[\"{label}\"]\n", n.id));
            }
            for e in &graph.edges {
                let arrow = if e.heuristic { "-.->" } else { "-->" };
                let lbl = edge_label_text(e.kind, e.label.as_deref());
                let lbl = escape_mermaid(&lbl);
                out.push_str(&format!("    n{} {arrow}|\"{lbl}\"| n{}\n", e.from, e.to));
            }
        }
        GraphKind::Uml { detail, .. } => {
            out.push_str("classDiagram\n");
            for n in &graph.nodes {
                let label = escape_mermaid(&n.qualified_name);
                out.push_str(&format!("    class n{}[\"{label}\"]", n.id));
                let has_body = (detail == UmlDetail::All && !n.fields.is_empty())
                    || (matches!(detail, UmlDetail::Methods | UmlDetail::All) && !n.methods.is_empty());
                if has_body {
                    out.push_str(" {\n");
                    if detail == UmlDetail::All {
                        for f in &n.fields {
                            let vis = mermaid_vis(f.visibility);
                            out.push_str(&format!("        {vis}{}\n", escape_mermaid_member(&f.signature)));
                        }
                    }
                    if matches!(detail, UmlDetail::Methods | UmlDetail::All) {
                        for m in &n.methods {
                            let vis = mermaid_vis(m.visibility);
                            out.push_str(&format!("        {vis}{}\n", escape_mermaid_member(&m.signature)));
                        }
                    }
                    out.push_str("    }\n");
                } else {
                    out.push('\n');
                }
            }
            for e in &graph.edges {
                let arrow = match (e.kind, e.heuristic) {
                    (GraphEdgeKind::Extends, false) => "--|>",
                    (GraphEdgeKind::Extends, true) => "..|>",
                    (GraphEdgeKind::Implements, _) => "..|>",
                    (GraphEdgeKind::Composes, false) => "*--",
                    (GraphEdgeKind::Composes, true) => "*..",
                    (GraphEdgeKind::Aggregates, false) => "o--",
                    (GraphEdgeKind::Aggregates, true) => "o..",
                    (_, false) => "-->",
                    (_, true) => "..>",
                };
                let lbl = escape_mermaid(&edge_label_text(e.kind, e.label.as_deref()));
                out.push_str(&format!("    n{} {arrow} n{} : {lbl}\n", e.from, e.to));
            }
        }
    }
    out
}

fn render_plantuml(graph: &Graph) -> String {
    let mut out = String::new();
    out.push_str("@startuml\n");
    out.push_str("' Generated by srcscope — dashed edges are heuristic (name-based)\n");
    match graph.kind {
        GraphKind::CallGraph { .. } | GraphKind::EntryPath => {
            for n in &graph.nodes {
                let label = escape_plantuml(&n.qualified_name);
                out.push_str(&format!("rectangle \"{label}\" as n{}\n", n.id));
            }
            for e in &graph.edges {
                let arrow = if e.heuristic { "..>" } else { "-->" };
                let lbl = escape_plantuml(&edge_label_text(e.kind, e.label.as_deref()));
                out.push_str(&format!("n{} {arrow} n{} : {lbl}\n", e.from, e.to));
            }
        }
        GraphKind::Uml { detail, .. } => {
            for n in &graph.nodes {
                let kw = match n.kind {
                    crate::model::SymbolKind::Interface | crate::model::SymbolKind::Trait => "interface",
                    crate::model::SymbolKind::Enum => "enum",
                    _ => "class",
                };
                let label = escape_plantuml(&n.qualified_name);
                out.push_str(&format!("{kw} \"{label}\" as n{}", n.id));
                let has_body = (detail == UmlDetail::All && !n.fields.is_empty())
                    || (matches!(detail, UmlDetail::Methods | UmlDetail::All) && !n.methods.is_empty());
                if has_body {
                    out.push_str(" {\n");
                    if detail == UmlDetail::All {
                        for f in &n.fields {
                            let vis = f.visibility.uml_symbol();
                            out.push_str(&format!("  {vis}{}\n", escape_plantuml(&f.signature)));
                        }
                    }
                    if matches!(detail, UmlDetail::Methods | UmlDetail::All) {
                        for m in &n.methods {
                            let vis = m.visibility.uml_symbol();
                            out.push_str(&format!("  {vis}{}\n", escape_plantuml(&m.signature)));
                        }
                    }
                    out.push_str("}\n");
                } else {
                    out.push('\n');
                }
            }
            for e in &graph.edges {
                let arrow = match (e.kind, e.heuristic) {
                    (GraphEdgeKind::Extends, false) => "--|>",
                    (GraphEdgeKind::Extends, true) => "..|>",
                    (GraphEdgeKind::Implements, _) => "..|>",
                    (GraphEdgeKind::Composes, false) => "*--",
                    (GraphEdgeKind::Composes, true) => "*..",
                    (GraphEdgeKind::Aggregates, false) => "o--",
                    (GraphEdgeKind::Aggregates, true) => "o..",
                    (_, false) => "-->",
                    (_, true) => "..>",
                };
                let lbl = escape_plantuml(&edge_label_text(e.kind, e.label.as_deref()));
                out.push_str(&format!("n{} {arrow} n{} : {lbl}\n", e.from, e.to));
            }
        }
    }
    out.push_str("@enduml\n");
    out
}

fn render_dot(graph: &Graph) -> String {
    let mut out = String::new();
    out.push_str("// Generated by srcscope — dashed edges are heuristic (name-based)\n");
    out.push_str("digraph srcscope {\n");
    out.push_str("  node [shape=box];\n");
    for n in &graph.nodes {
        let label = escape_dot(&n.qualified_name);
        out.push_str(&format!("  n{} [label=\"{label}\"];\n", n.id));
    }
    for e in &graph.edges {
        let lbl = escape_dot(&edge_label_text(e.kind, e.label.as_deref()));
        let style = if e.heuristic { "dashed" } else { "solid" };
        out.push_str(&format!("  n{} -> n{} [style={style}, label=\"{lbl}\"];\n", e.from, e.to));
    }
    out.push_str("}\n");
    out
}

fn render_unicode(graph: &Graph) -> String {
    let mut out = String::new();
    out.push_str(&clean_line(&graph.title));
    out.push('\n');
    for note in &graph.notes {
        out.push_str("  [");
        out.push_str(&clean_line(note));
        out.push_str("]\n");
    }
    let rows = graph.to_tree_rows(&HashSet::new());
    for row in rows {
        out.push_str(&clean_line(&row.text));
        if !row.detail.is_empty() {
            out.push_str("  (");
            out.push_str(&clean_line(&row.detail));
            out.push(')');
        }
        out.push('\n');
    }
    out.push_str("Legend: dashed arrows (┄→ / ┄← / ◁┄┄ / ◇┄┄) denote heuristic name-based matches.\n");
    out
}

fn edge_label_text(kind: GraphEdgeKind, extra: Option<&str>) -> String {
    match extra.filter(|s| !s.is_empty()) {
        Some(e) => format!("{} ({e})", kind.label()),
        None => kind.label().to_string(),
    }
}

fn mermaid_vis(v: crate::model::Visibility) -> char {
    match v {
        crate::model::Visibility::Public => '+',
        crate::model::Visibility::Private => '-',
        crate::model::Visibility::Protected => '#',
        crate::model::Visibility::Internal | crate::model::Visibility::Unknown => '~',
    }
}

/// Strips line breaks, C0/C1 controls, and Unicode BiDi/invisible formatting characters.
fn clean_line(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '\n' | '\r' | '\t') {
            out.push(' ');
        } else if c.is_control()
            || matches!(
                c,
                '\u{061C}'
                    | '\u{200B}'..='\u{200F}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2060}'..='\u{2064}'
                    | '\u{2066}'..='\u{2069}'
                    | '\u{FEFF}'
            )
        {
            continue;
        } else {
            out.push(c);
        }
    }
    out
}

/// Escapes untrusted text for quoted Mermaid labels, neutralizing `%%{init:...}%%`,
/// `click`, `javascript:`, HTML entities, backticks, and brackets.
fn escape_mermaid(s: &str) -> String {
    let clean = neutralize_uri_schemes(&clean_line(s));
    let mut out = String::with_capacity(clean.len());
    for c in clean.chars() {
        match c {
            '"' => out.push_str("#quot;"),
            '&' => out.push_str("#amp;"),
            '<' => out.push_str("#lt;"),
            '>' => out.push_str("#gt;"),
            '#' => out.push_str("#35;"),
            '`' => out.push('\''),
            '~' | ';' | '[' | ']' | '{' | '}' | '|' => out.push(' '),
            '%' => out.push_str("#37;"),
            _ => out.push(c),
        }
    }
    let trimmed = out.trim();
    if trimmed.to_ascii_lowercase().starts_with("click ") { format!("_{trimmed}") } else { trimmed.to_string() }
}

fn escape_mermaid_member(s: &str) -> String {
    let clean = neutralize_uri_schemes(&clean_line(s));
    let mut out = String::with_capacity(clean.len());
    for c in clean.chars() {
        match c {
            '<' | '>' | '~' | '{' | '}' | '"' | '\'' | '`' | ';' | '%' | '#' => out.push(' '),
            _ => out.push(c),
        }
    }
    let trimmed = out.trim();
    if trimmed.to_ascii_lowercase().starts_with("click ") { format!("_{trimmed}") } else { trimmed.to_string() }
}

fn neutralize_uri_schemes(s: &str) -> String {
    let mut out = s.to_string();
    loop {
        let mut changed = false;
        for bad in ["javascript:", "vbscript:", "data:"] {
            while let Some(pos) = out.to_ascii_lowercase().find(bad) {
                out.replace_range(pos..pos + bad.len(), "");
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    out
}

/// Escapes untrusted text for PlantUML, neutralizing `!include`, `%getenv`, `@enduml`,
/// Creole `[[url label]]` hyperlinks, dangerous URI schemes, quotes, and block delimiters.
fn escape_plantuml(s: &str) -> String {
    let clean = neutralize_uri_schemes(&clean_line(s));
    let mut out = String::with_capacity(clean.len());
    for c in clean.chars() {
        match c {
            '!' | '%' | '@' | '"' | '{' | '}' | '[' | ']' | '\\' | '|' | '<' | '>' | '\'' => out.push(' '),
            _ => out.push(c),
        }
    }
    out.trim().to_string()
}

/// Escapes untrusted text for Graphviz DOT double-quoted strings.
///
/// Per the DOT language specification, `<qstring>` only unescapes `\"` — `\\` is left intact,
/// so a trailing backslash before the closing quote would break out of the string. Replacing `\`
/// with space and `"` with `'` prevents both quote breakout and DOT `escString` expansion.
fn escape_dot(s: &str) -> String {
    let clean = clean_line(s);
    let mut out = String::with_capacity(clean.len());
    for c in clean.chars() {
        match c {
            '\\' => out.push(' '),
            '"' => out.push('\''),
            '<' => out.push_str("\\<"),
            '>' => out.push_str("\\>"),
            '{' => out.push_str("\\{"),
            '}' => out.push_str("\\}"),
            '|' => out.push_str("\\|"),
            _ => out.push(c),
        }
    }
    out
}

// ----- Safe opt-in file export (:export-graph[!]) --------------------------------------

/// Parses `:export-graph[!] <fmt> [path]` arguments via `shlex::split`.
pub fn parse_export_args(arg: &str) -> Result<(ExportFormat, Option<String>), String> {
    parse_export_args_for(":export-graph[!]", arg)
}

/// Parses `<cmd> <fmt> [path]` arguments via `shlex::split`.
pub fn parse_export_args_for(cmd: &str, arg: &str) -> Result<(ExportFormat, Option<String>), String> {
    let tokens = shlex::split(arg).ok_or_else(|| format!("unclosed quote in {cmd} arguments"))?;
    let Some(fmt_tok) = tokens.first() else {
        return Err(format!("usage: {cmd} <mermaid|plantuml|dot|unicode> [path]"));
    };
    let fmt = ExportFormat::parse(fmt_tok)
        .ok_or_else(|| format!("unknown format '{fmt_tok}' (use mermaid, plantuml, dot, or unicode)"))?;
    if tokens.len() > 2 {
        return Err(format!("too many arguments: {cmd} <fmt> [path]"));
    }
    Ok((fmt, tokens.get(1).cloned()))
}

/// Resolves an export destination (`~/` expanded, relative to `cwd`) and unconditionally
/// rejects `.git/` targets and symlinked parent directories.
pub fn resolve_export_path(raw: &str, cwd: &Path) -> Result<PathBuf, String> {
    resolve_export_path_in_workspace(raw, cwd, None)
}

/// Like [`resolve_export_path`], also anchoring absolute paths inside `workspace_root` so
/// repo-controlled symlinked parent directories cannot silently escape the workspace or bypass
/// `ConfirmExport`, while preserving OS-level symlinks above the workspace root (e.g. macOS `/var`).
pub fn resolve_export_path_in_workspace(
    raw: &str,
    cwd: &Path,
    workspace_root: Option<&Path>,
) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("export path is empty".into());
    }
    if trimmed == "~" {
        return Err("cannot export directly to home directory".into());
    }
    if trimmed.ends_with('/') || trimmed.ends_with(std::path::MAIN_SEPARATOR) {
        return Err("export path must name a file, not a directory".into());
    }

    let (base, suffix): (Option<PathBuf>, PathBuf) = if let Some(rest) = trimmed.strip_prefix("~/") {
        let home = config::home_dir().ok_or_else(|| "cannot expand ~/ ($HOME is not set)".to_string())?;
        let base = home.canonicalize().map_err(|e| format!("cannot resolve home directory: {e}"))?;
        (Some(base), PathBuf::from(rest))
    } else {
        let p = PathBuf::from(trimmed);
        if p.is_absolute() {
            // If the user supplied an absolute path lexically under `workspace_root`, `cwd`, or
            // `$HOME`, anchor at that canonical base so symlinks inside the workspace are refused.
            let mut candidates: Vec<PathBuf> = Vec::new();
            if let Some(ws) = workspace_root {
                candidates.push(ws.to_path_buf());
                if let Ok(c) = ws.canonicalize() {
                    candidates.push(c);
                }
            }
            candidates.push(cwd.to_path_buf());
            if let Ok(c) = cwd.canonicalize() {
                candidates.push(c);
            }
            if let Some(h) = config::home_dir() {
                candidates.push(h.clone());
                if let Ok(c) = h.canonicalize() {
                    candidates.push(c);
                }
            }
            let best = candidates
                .into_iter()
                .filter_map(|anc| {
                    let rel = p.strip_prefix(&anc).ok()?.to_path_buf();
                    let anc_canon = anc.canonicalize().ok()?;
                    Some((anc.as_os_str().len(), anc_canon, rel))
                })
                .max_by_key(|(len, _, _)| *len);
            match best {
                Some((_, anc_canon, rel)) => (Some(anc_canon), rel),
                None => (None, p),
            }
        } else {
            let base = cwd.canonicalize().map_err(|e| format!("cannot resolve working directory: {e}"))?;
            (Some(base), p)
        }
    };

    if contains_git_component(&suffix) {
        return Err("refusing to write inside .git/".into());
    }
    let file_name = suffix
        .components()
        .next_back()
        .and_then(|c| match c {
            Component::Normal(s) => Some(s.to_os_string()),
            _ => None,
        })
        .ok_or_else(|| "export path must name a file".to_string())?;
    if is_git_component(&file_name) {
        return Err("refusing to write inside .git/".into());
    }
    let rel_parent = suffix.parent().unwrap_or_else(|| Path::new(""));
    let canon_parent = match base {
        Some(anchor) => walk_parent_no_symlinks(&anchor, rel_parent)?,
        None => walk_absolute_parent_no_symlinks(rel_parent)?,
    };
    if contains_git_component(&canon_parent) {
        return Err("refusing to write inside .git/".into());
    }
    Ok(canon_parent.join(file_name))
}

/// Walks `rel_parent` starting from an already-canonicalized `anchor` directory, refusing `.git`
/// components and any symlinked directory at every step.
fn walk_parent_no_symlinks(anchor: &Path, rel_parent: &Path) -> Result<PathBuf, String> {
    let mut cur = anchor.to_path_buf();
    for comp in rel_parent.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                cur.pop();
            }
            Component::Normal(seg) => {
                if is_git_component(seg) {
                    return Err("refusing to write inside .git/".into());
                }
                cur.push(seg);
                let meta = std::fs::symlink_metadata(&cur)
                    .map_err(|_| format!("parent directory does not exist: {}", cur.display()))?;
                if meta.file_type().is_symlink() {
                    return Err(format!("refusing to write through symlinked directory: {}", cur.display()));
                }
                if !meta.is_dir() {
                    return Err(format!("parent path is not a directory: {}", cur.display()));
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err("invalid export path".into());
            }
        }
    }
    if contains_git_component(&cur) {
        return Err("refusing to write inside .git/".into());
    }
    cur.canonicalize().map_err(|e| format!("cannot resolve parent directory: {e}"))
}

/// Walks an arbitrary absolute parent directory path, rejecting `.git` and any symlinked
/// directory except macOS top-level OS firmlinks (`/var`, `/tmp`, `/etc` -> `/private/...`).
fn walk_absolute_parent_no_symlinks(parent: &Path) -> Result<PathBuf, String> {
    let mut cur = PathBuf::new();
    let mut depth = 0usize;
    for comp in parent.components() {
        match comp {
            Component::Prefix(p) => cur.push(p.as_os_str()),
            Component::RootDir => cur.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                cur.pop();
                depth = depth.saturating_sub(1);
            }
            Component::Normal(seg) => {
                if is_git_component(seg) {
                    return Err("refusing to write inside .git/".into());
                }
                depth += 1;
                cur.push(seg);
                let meta = std::fs::symlink_metadata(&cur)
                    .map_err(|_| format!("parent directory does not exist: {}", cur.display()))?;
                if meta.file_type().is_symlink() {
                    // Permit only top-level macOS OS symlinks (`/var`, `/tmp`, `/etc` -> `/private/...`).
                    let is_os_root_link =
                        depth == 1 && cur.canonicalize().ok().is_some_and(|c| c == Path::new("/private").join(seg));
                    if is_os_root_link {
                        cur = Path::new("/private").join(seg);
                    } else {
                        return Err(format!("refusing to write through symlinked directory: {}", cur.display()));
                    }
                } else if !meta.is_dir() {
                    return Err(format!("parent path is not a directory: {}", cur.display()));
                }
            }
        }
    }
    if contains_git_component(&cur) {
        return Err("refusing to write inside .git/".into());
    }
    cur.canonicalize().map_err(|e| format!("cannot resolve parent directory: {e}"))
}

/// True when `dest` resolves inside the active workspace `root`.
pub fn is_inside_workspace(dest: &Path, root: &Path) -> bool {
    let canon_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    dest.starts_with(&canon_root)
}

/// Writes an exported graph file safely:
/// - walks parent directories component-by-component on Unix with `O_DIRECTORY | O_NOFOLLOW`
///   and opens the leaf via `openat(..., O_NOFOLLOW | O_NONBLOCK)` (closes parent-symlink TOCTOU),
/// - refuses symlinks, directories, FIFOs, and `.git/` paths,
/// - refuses existing files unless `force` is true (`O_EXCL` / `create_new(true)`).
pub fn write_export_file(dest: &Path, content: &str, force: bool) -> Result<(), String> {
    if contains_git_component(dest) {
        return Err("refusing to write inside .git/".into());
    }
    let file_name = dest.file_name().ok_or_else(|| "export path must name a file".to_string())?;
    if is_git_component(file_name) {
        return Err("refusing to write inside .git/".into());
    }
    let raw_parent = dest.parent().filter(|p| !p.as_os_str().is_empty());
    let abs_parent = match raw_parent {
        Some(p) if p.is_absolute() => walk_absolute_parent_no_symlinks(p)?,
        Some(p) => {
            let cwd = std::env::current_dir()
                .and_then(|d| d.canonicalize())
                .map_err(|e| format!("cannot resolve working directory: {e}"))?;
            walk_parent_no_symlinks(&cwd, p)?
        }
        None => std::env::current_dir()
            .and_then(|d| d.canonicalize())
            .map_err(|e| format!("cannot resolve working directory: {e}"))?,
    };
    if contains_git_component(&abs_parent) {
        return Err("refusing to write inside .git/".into());
    }

    #[cfg(unix)]
    let mut file = open_export_file_unix(&abs_parent, file_name, dest, force)?;

    #[cfg(not(unix))]
    let mut file = {
        let full = abs_parent.join(file_name);
        if let Ok(meta) = std::fs::symlink_metadata(&full) {
            if meta.file_type().is_symlink() {
                return Err(format!("refusing to write through symlink: {}", dest.display()));
            }
            if meta.is_dir() {
                return Err(format!("refusing to overwrite directory: {}", dest.display()));
            }
            if !meta.is_file() {
                return Err(format!("refusing to write non-regular file: {}", dest.display()));
            }
            if !force {
                return Err(format!("file exists (use :export-graph! to overwrite): {}", dest.display()));
            }
        }
        let mut opts = OpenOptions::new();
        opts.write(true);
        if force {
            opts.create(true).truncate(true);
        } else {
            opts.create_new(true);
        }
        opts.open(&full).map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                format!("file exists (use :export-graph! to overwrite): {}", dest.display())
            } else {
                format!("cannot write {}: {e}", dest.display())
            }
        })?
    };

    let meta = file.metadata().map_err(|e| format!("cannot stat {}: {e}", dest.display()))?;
    if !meta.is_file() {
        return Err(format!("refusing to write non-regular file: {}", dest.display()));
    }
    file.write_all(content.as_bytes()).map_err(|e| format!("write failed: {e}"))?;
    file.sync_all().map_err(|e| format!("sync failed: {e}"))?;
    Ok(())
}

#[cfg(unix)]
fn open_export_file_unix(
    canon_parent: &Path,
    file_name: &std::ffi::OsStr,
    display_dest: &Path,
    force: bool,
) -> Result<std::fs::File, String> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};

    let root_c = CString::new("/").expect("static root cstring");
    let root_fd = loop {
        // SAFETY: valid NUL-terminated static path.
        let fd = unsafe { libc::open(root_c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
        if fd >= 0 {
            break fd;
        }
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::Interrupted {
            return Err(format!("cannot open root directory: {err}"));
        }
    };
    // SAFETY: `root_fd` was just returned >= 0 by `open`.
    let mut dir_fd = unsafe { OwnedFd::from_raw_fd(root_fd) };
    let mut walked = PathBuf::from("/");

    for comp in canon_parent.components() {
        match comp {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(seg) => {
                if is_git_component(seg) {
                    return Err("refusing to write inside .git/".into());
                }
                walked.push(seg);
                let c_seg = CString::new(seg.as_bytes()).map_err(|_| "export path contains NUL byte".to_string())?;
                let next_fd = loop {
                    // SAFETY: valid open directory fd and NUL-terminated component name.
                    let fd = unsafe {
                        libc::openat(
                            dir_fd.as_raw_fd(),
                            c_seg.as_ptr(),
                            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                        )
                    };
                    if fd >= 0 {
                        break fd;
                    }
                    let err = std::io::Error::last_os_error();
                    if err.kind() != std::io::ErrorKind::Interrupted {
                        if matches!(err.raw_os_error(), Some(libc::ELOOP) | Some(libc::EMLINK)) {
                            return Err(format!("refusing to write through symlinked directory: {}", walked.display()));
                        }
                        return Err(format!("cannot open directory {}: {err}", walked.display()));
                    }
                };
                // SAFETY: `next_fd` was just returned >= 0 by `openat`.
                dir_fd = unsafe { OwnedFd::from_raw_fd(next_fd) };
            }
            Component::ParentDir | Component::Prefix(_) => {
                return Err("invalid export path".into());
            }
        }
    }

    if is_git_component(file_name) {
        return Err("refusing to write inside .git/".into());
    }
    let c_leaf = CString::new(file_name.as_bytes()).map_err(|_| "export path contains NUL byte".to_string())?;
    // Pre-check existing leaf relative to pinned `dir_fd` so directories, symlinks, and FIFOs
    // produce clear errors and never get truncated on `force = true`.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let stat_rc = loop {
        // SAFETY: valid directory fd, NUL-terminated filename, and writable `stat` buffer.
        let r = unsafe { libc::fstatat(dir_fd.as_raw_fd(), c_leaf.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
        if r == 0 {
            break 0;
        }
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::Interrupted {
            break -1;
        }
    };
    if stat_rc == 0 {
        let mode = st.st_mode & libc::S_IFMT;
        if mode == libc::S_IFLNK {
            return Err(format!("refusing to write through symlink: {}", display_dest.display()));
        }
        if mode == libc::S_IFDIR {
            return Err(format!("refusing to overwrite directory: {}", display_dest.display()));
        }
        if mode != libc::S_IFREG {
            return Err(format!("refusing to write non-regular file: {}", display_dest.display()));
        }
        if !force {
            return Err(format!("file exists (use :export-graph! to overwrite): {}", display_dest.display()));
        }
    }

    let mut flags = libc::O_WRONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC | libc::O_CREAT;
    if force {
        flags |= libc::O_TRUNC;
    } else {
        flags |= libc::O_EXCL;
    }
    let leaf_fd = loop {
        // SAFETY: valid directory fd, NUL-terminated filename, and `c_uint` mode for variadic `openat`.
        let fd = unsafe { libc::openat(dir_fd.as_raw_fd(), c_leaf.as_ptr(), flags, 0o666 as libc::c_uint) };
        if fd >= 0 {
            break fd;
        }
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::Interrupted {
            if err.kind() == std::io::ErrorKind::AlreadyExists {
                return Err(format!("file exists (use :export-graph! to overwrite): {}", display_dest.display()));
            }
            if matches!(err.raw_os_error(), Some(libc::ELOOP) | Some(libc::EMLINK)) {
                return Err(format!("refusing to write through symlink: {}", display_dest.display()));
            }
            if err.raw_os_error() == Some(libc::ENXIO) {
                return Err(format!("refusing to write non-regular file: {}", display_dest.display()));
            }
            return Err(format!("cannot write {}: {err}", display_dest.display()));
        }
    };
    // SAFETY: `leaf_fd` was just returned >= 0 by `openat`.
    Ok(unsafe { std::fs::File::from_raw_fd(leaf_fd) })
}

/// Case-insensitive, trailing-dot/space-insensitive `.git` check so case-insensitive filesystems
/// (macOS APFS, Windows NTFS, WSL2 DrvFs, ext4 casefold) cannot bypass `.git` refusal via `.GIT`,
/// `.git.`, `.git `, or NTFS alternate data streams (`.git:...`).
fn is_git_component(seg: &std::ffi::OsStr) -> bool {
    if let Some(s) = seg.to_str() {
        let base = s.split(':').next().unwrap_or(s);
        base.trim_end_matches(['.', ' ']).eq_ignore_ascii_case(".git")
    } else {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let raw = seg.as_bytes();
            let mut b = raw.split(|&c| c == b':').next().unwrap_or(raw);
            while matches!(b.last(), Some(b'.' | b' ')) {
                b = &b[..b.len() - 1];
            }
            b.eq_ignore_ascii_case(b".git")
        }
        #[cfg(not(unix))]
        {
            false
        }
    }
}

fn contains_git_component(path: &Path) -> bool {
    path.components().any(|c| matches!(c, Component::Normal(s) if is_git_component(s)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::model::{GraphEdge, GraphNode, MemberInfo};
    use crate::model::{LanguageId, SymbolKind, Visibility};

    fn adversarial_graph() -> Graph {
        Graph {
            title: "UML: Adversarial".into(),
            kind: GraphKind::Uml { detail: UmlDetail::All, file_scope: false },
            depth: 2,
            roots: vec![0],
            nodes: vec![
                GraphNode {
                    id: 0,
                    symbol_id: Some(1),
                    name: "Bad".into(),
                    qualified_name: "!include /etc/passwd\n%%{init:{'theme':'dark'}}%%\noperator<<".into(),
                    kind: SymbolKind::Class,
                    visibility: Visibility::Public,
                    lang: LanguageId::Cpp,
                    target: None,
                    fields: vec![MemberInfo {
                        name: "m".into(),
                        signature: "Map<K, V> %getenv(\"SECRET\") [[[javascript:alert(1) View]]]".into(),
                        kind: SymbolKind::Field,
                        visibility: Visibility::Private,
                        rel_path: "a.hpp".into(),
                        line: 1,
                        col: 0,
                    }],
                    methods: vec![MemberInfo {
                        name: "op".into(),
                        signature:
                            "@enduml\nclick n0 \"javavbscript:script:alert(1)\" [[[https://evil.example Phish]]]".into(),
                        kind: SymbolKind::Method,
                        visibility: Visibility::Public,
                        rel_path: "a.hpp".into(),
                        line: 2,
                        col: 0,
                    }],
                    candidates: Vec::new(),
                    external: false,
                },
                GraphNode {
                    id: 1,
                    symbol_id: Some(2),
                    name: "Target".into(),
                    qualified_name: "Map<K, V>".into(),
                    kind: SymbolKind::Struct,
                    visibility: Visibility::Public,
                    lang: LanguageId::Cpp,
                    target: None,
                    fields: Vec::new(),
                    methods: Vec::new(),
                    candidates: Vec::new(),
                    external: false,
                },
                GraphNode {
                    id: 2,
                    symbol_id: Some(3),
                    name: "Slash".into(),
                    qualified_name: "trail\\\\".into(),
                    kind: SymbolKind::Function,
                    visibility: Visibility::Public,
                    lang: LanguageId::Bash,
                    target: None,
                    fields: Vec::new(),
                    methods: Vec::new(),
                    candidates: Vec::new(),
                    external: false,
                },
                GraphNode {
                    id: 3,
                    symbol_id: Some(4),
                    name: "Inject".into(),
                    qualified_name: ",dpi=999999,image=\"/etc/passwd\"".into(),
                    kind: SymbolKind::Function,
                    visibility: Visibility::Public,
                    lang: LanguageId::Bash,
                    target: None,
                    fields: Vec::new(),
                    methods: Vec::new(),
                    candidates: Vec::new(),
                    external: false,
                },
            ],
            edges: vec![GraphEdge {
                from: 0,
                to: 1,
                kind: GraphEdgeKind::Aggregates,
                label: Some("items [[javascript:alert(2) link]]".into()),
                heuristic: true,
                call_site: None,
            }],
            capped: Default::default(),
            notes: vec!["Heuristic (name match)".into()],
            exact_server: None,
            deepened: Default::default(),
            collapsed: Default::default(),
            entry_paths: None,
        }
    }

    #[test]
    fn serializers_neutralize_injection_payloads() {
        let g = adversarial_graph();
        let mmd = render(&g, ExportFormat::Mermaid);
        assert!(!mmd.contains("%%{init"), "{mmd}");
        assert!(!mmd.to_ascii_lowercase().contains("javascript:"), "{mmd}");
        assert!(!mmd.to_ascii_lowercase().contains("vbscript:"), "{mmd}");
        assert!(mmd.contains("class n0["), "{mmd}");
        assert!(mmd.contains("n0 o.. n1"), "{mmd}");

        let puml = render(&g, ExportFormat::PlantUml);
        assert!(!puml.contains("!include"), "{puml}");
        assert!(!puml.contains("%getenv"), "{puml}");
        assert!(!puml.contains("[["), "PlantUML Creole hyperlink brackets leaked:\n{puml}");
        assert!(!puml.contains("]]"), "PlantUML Creole closing brackets leaked:\n{puml}");
        assert!(!puml.to_ascii_lowercase().contains("javascript:"), "{puml}");
        assert!(!puml.to_ascii_lowercase().contains("vbscript:"), "{puml}");
        assert_eq!(puml.matches("@enduml").count(), 1, "{puml}");
        assert!(puml.contains("as n0"), "{puml}");

        let dot = render(&g, ExportFormat::Dot);
        assert!(dot.contains("n0 -> n1 [style=dashed"), "{dot}");
        assert!(dot.contains("Map\\<K, V\\>"), "{dot}");
        assert!(!dot.contains("\\\""), "DOT label must not contain escaped quote or trailing backslash:\n{dot}");
        assert!(dot.contains("n2 [label=\"trail  \"];"), "trailing backslashes must be neutralized:\n{dot}");

        let uni = render(&g, ExportFormat::Unicode);
        assert!(uni.contains("Legend:"), "{uni}");
    }

    #[test]
    fn export_guards_refuse_git_existing_and_symlinks() {
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();

        // `.git/` is unconditionally rejected (including case/trailing-dot/space/ADS variants).
        assert!(resolve_export_path(".git/graph.mmd", &root).is_err());
        assert!(resolve_export_path(".GIT", &root).is_err());
        assert!(resolve_export_path(".GIT/hooks/pre-commit", &root).is_err());
        assert!(resolve_export_path(".git.", &root).is_err());
        assert!(resolve_export_path(".git ", &root).is_err());
        assert!(resolve_export_path(".git:$DATA", &root).is_err());
        assert!(write_export_file(&root.join(".GIT"), "x", true).is_err());
        assert!(write_export_file(&root.join(".git."), "x", true).is_err());

        // Existing file refused without `!`, allowed with `!`.
        let out = resolve_export_path("out.mmd", &root).unwrap();
        assert!(is_inside_workspace(&out, &root));
        write_export_file(&out, "first", false).unwrap();
        assert!(write_export_file(&out, "second", false).is_err());
        write_export_file(&out, "second", true).unwrap();
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "second");

        // Symlink and FIFO refused even with `!`.
        #[cfg(unix)]
        {
            let target = root.join("real.txt");
            std::fs::write(&target, "keep").unwrap();
            let link = root.join("link.mmd");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            assert!(write_export_file(&link, "overwrite", true).is_err());
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");

            let fifo = root.join("pipe.mmd");
            let c_fifo = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: valid NUL-terminated path for mkfifo(3).
            assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
            let t0 = std::time::Instant::now();
            let err = write_export_file(&fifo, "overwrite", true).unwrap_err();
            assert!(err.contains("non-regular"), "{err}");
            assert!(t0.elapsed() < std::time::Duration::from_secs(1));

            // Symlinked parent directory escaping workspace is refused by both resolver and writer
            // (prevents bypassing ConfirmExport and closes parent-swap TOCTOU into `.git/`).
            let outside = tempfile::tempdir().unwrap();
            let outside_canon = outside.path().canonicalize().unwrap();
            let dir_link = root.join("docs");
            std::os::unix::fs::symlink(&outside_canon, &dir_link).unwrap();
            let rel_err = resolve_export_path_in_workspace("docs/graph.mmd", &root, Some(&root)).unwrap_err();
            assert!(rel_err.contains("symlinked directory"), "{rel_err}");
            let abs_arg = root.join("docs/graph.mmd").to_string_lossy().into_owned();
            let abs_err = resolve_export_path_in_workspace(&abs_arg, &root, Some(&root)).unwrap_err();
            assert!(abs_err.contains("symlinked directory"), "{abs_err}");
            let write_err = write_export_file(&root.join("docs/graph.mmd"), "escape", true).unwrap_err();
            assert!(write_err.contains("symlinked directory"), "{write_err}");
            assert!(!outside_canon.join("graph.mmd").exists());

            // Simulate TOCTOU swap of a confirmed parent directory into `.git/` before `write_export_file`.
            let sub = root.join("sub");
            std::fs::create_dir(&sub).unwrap();
            let confirmed = resolve_export_path_in_workspace("sub/out.mmd", &root, Some(&root)).unwrap();
            std::fs::remove_dir(&sub).unwrap();
            std::os::unix::fs::symlink(root.join(".git"), &sub).unwrap();
            let toctou_err = write_export_file(&confirmed, "pwn", true).unwrap_err();
            assert!(toctou_err.contains("symlinked directory"), "{toctou_err}");
            assert!(!root.join(".git/out.mmd").exists());
        }
    }

    #[test]
    fn entry_path_exports_active_vs_all_routes_with_route_local_ids_and_warnings() {
        use crate::graph::model::{CallSiteInfo, EntryHop, EntryPathData, EntryRoute, NodeTarget};

        let mk_node = |id: usize, name: &str, file: &str, line: u32| GraphNode {
            id,
            symbol_id: Some(id as i64 + 1),
            name: name.into(),
            qualified_name: name.into(),
            kind: SymbolKind::Function,
            visibility: Visibility::Public,
            lang: LanguageId::C,
            target: Some(NodeTarget { rel_path: file.into(), line, col: 0, symbol_id: Some(id as i64 + 1) }),
            fields: Vec::new(),
            methods: Vec::new(),
            candidates: Vec::new(),
            external: false,
        };
        // Two routes sharing `shared_mid` and `target`, with multi-site hop and ambiguous hop.
        let g = Graph {
            title: "Entry Path: target".into(),
            kind: GraphKind::EntryPath,
            depth: 12,
            roots: vec![0],
            nodes: vec![
                mk_node(0, "target", "src/t.c", 10),
                mk_node(1, "shared_mid", "src/m.c", 5),
                mk_node(2, "main", "src/main.c", 1),
                mk_node(3, "pin_entry", "src/pin.c", 1),
            ],
            edges: Vec::new(),
            capped: HashMap::new(),
            notes: vec!["Possible static paths (heuristic)".into(), "Partial — search limit reached".into()],
            exact_server: None,
            deepened: HashSet::new(),
            collapsed: HashSet::new(),
            entry_paths: Some(EntryPathData {
                target_node: 0,
                partial_search: true,
                is_fallback_roots: false,
                routes: vec![
                    EntryRoute {
                        node_ids: vec![2, 1, 0],
                        hops: vec![
                            EntryHop {
                                caller_node: 2,
                                callee_node: 1,
                                sites: vec![
                                    CallSiteInfo {
                                        rel_path: "src/main.c".into(),
                                        line: 2,
                                        col: 4,
                                        edge_kind: GraphEdgeKind::Calls,
                                        qualifier: None,
                                        callee_name: "shared_mid".into(),
                                        ambiguous: false,
                                    },
                                    CallSiteInfo {
                                        rel_path: "src/main.c".into(),
                                        line: 8,
                                        col: 4,
                                        edge_kind: GraphEdgeKind::Calls,
                                        qualifier: None,
                                        callee_name: "shared_mid".into(),
                                        ambiguous: false,
                                    },
                                ],
                                sites_truncated: false,
                                ambiguous: false,
                            },
                            EntryHop {
                                caller_node: 1,
                                callee_node: 0,
                                sites: vec![CallSiteInfo {
                                    rel_path: "src/m.c".into(),
                                    line: 6,
                                    col: 4,
                                    edge_kind: GraphEdgeKind::Calls,
                                    qualifier: None,
                                    callee_name: "target".into(),
                                    ambiguous: false,
                                }],
                                sites_truncated: false,
                                ambiguous: false,
                            },
                        ],
                        head_tag: "cargo: app".into(),
                        has_ambiguous_hop: false,
                        entry_tier: Some(2),
                        picker_rank: 0,
                    },
                    EntryRoute {
                        node_ids: vec![3, 1, 0],
                        hops: vec![
                            EntryHop {
                                caller_node: 3,
                                callee_node: 1,
                                sites: vec![CallSiteInfo {
                                    rel_path: "src/pin.c".into(),
                                    line: 3,
                                    col: 4,
                                    edge_kind: GraphEdgeKind::Calls,
                                    qualifier: None,
                                    callee_name: "shared_mid".into(),
                                    ambiguous: true,
                                }],
                                sites_truncated: false,
                                ambiguous: true,
                            },
                            EntryHop {
                                caller_node: 1,
                                callee_node: 0,
                                sites: vec![CallSiteInfo {
                                    rel_path: "src/m.c".into(),
                                    line: 6,
                                    col: 4,
                                    edge_kind: GraphEdgeKind::Calls,
                                    qualifier: None,
                                    callee_name: "target".into(),
                                    ambiguous: false,
                                }],
                                sites_truncated: false,
                                ambiguous: false,
                            },
                        ],
                        head_tag: "pinned".into(),
                        has_ambiguous_hop: true,
                        entry_tier: Some(0),
                        picker_rank: 1,
                    },
                ],
            }),
        };

        let chosen = HashMap::from([((0usize, 0usize), 1usize)]);
        for fmt in [ExportFormat::Mermaid, ExportFormat::PlantUml, ExportFormat::Dot, ExportFormat::Unicode] {
            let active = render_entry_path(&g, &chosen, EntryExportScope::ActiveRoute(0), true, fmt);
            assert!(active.contains("Route 1/2"), "{fmt:?}:\n{active}");
            assert!(!active.contains("Route 2/2"), "active export must omit other routes ({fmt:?}):\n{active}");
            assert!(active.contains("src/main.c:9"), "must export chosen 2nd site ({fmt:?}):\n{active}");
            assert!(active.contains("Partial"), "must keep partial warning ({fmt:?}):\n{active}");
            assert!(active.contains("Stale"), "must keep stale warning ({fmt:?}):\n{active}");

            let all = render_entry_path(&g, &chosen, EntryExportScope::AllRoutes, false, fmt);
            assert!(all.contains("Route 1/2") && all.contains("Route 2/2"), "{fmt:?}:\n{all}");
            assert!(
                all.contains("AMBIGUOUS") || all.contains("ambiguous"),
                "must mark ambiguous hop ({fmt:?}):\n{all}"
            );
            if fmt != ExportFormat::Unicode {
                assert!(
                    all.contains("r1_n1") && all.contains("r2_n1"),
                    "shared_mid must use distinct route-local IDs ({fmt:?}):\n{all}"
                );
                assert!(
                    all.contains("r1_n2") && all.contains("r2_n2"),
                    "target must use distinct route-local IDs ({fmt:?}):\n{all}"
                );
            }
        }
    }

    #[test]
    fn entry_path_export_shows_plus_badge_when_single_site_truncated() {
        use crate::graph::model::{CallSiteInfo, EntryHop, EntryPathData, EntryRoute, NodeTarget};

        let mk_node = |id: usize, name: &str, file: &str, line: u32| GraphNode {
            id,
            symbol_id: Some(id as i64 + 1),
            name: name.into(),
            qualified_name: name.into(),
            kind: SymbolKind::Function,
            visibility: Visibility::Public,
            lang: LanguageId::C,
            target: Some(NodeTarget { rel_path: file.into(), line, col: 0, symbol_id: Some(id as i64 + 1) }),
            fields: Vec::new(),
            methods: Vec::new(),
            candidates: Vec::new(),
            external: false,
        };
        let mk_ep_graph = |sites_truncated: bool| Graph {
            title: "Entry Path: target".into(),
            kind: GraphKind::EntryPath,
            depth: 12,
            roots: vec![0],
            nodes: vec![mk_node(0, "target", "src/t.c", 1), mk_node(1, "main", "src/main.c", 1)],
            edges: Vec::new(),
            capped: HashMap::new(),
            notes: vec!["Possible static paths (heuristic)".into()],
            exact_server: None,
            deepened: HashSet::new(),
            collapsed: HashSet::new(),
            entry_paths: Some(EntryPathData {
                target_node: 0,
                partial_search: sites_truncated,
                is_fallback_roots: false,
                routes: vec![EntryRoute {
                    node_ids: vec![1, 0],
                    hops: vec![EntryHop {
                        caller_node: 1,
                        callee_node: 0,
                        sites: vec![CallSiteInfo {
                            rel_path: "src/main.c".into(),
                            line: 2,
                            col: 4,
                            edge_kind: GraphEdgeKind::Calls,
                            qualifier: None,
                            callee_name: "target".into(),
                            ambiguous: false,
                        }],
                        sites_truncated,
                        ambiguous: false,
                    }],
                    head_tag: "pinned".into(),
                    has_ambiguous_hop: false,
                    entry_tier: Some(0),
                    picker_rank: 0,
                }],
            }),
        };

        let g_trunc = mk_ep_graph(true);
        let g_exact = mk_ep_graph(false);
        for fmt in [ExportFormat::Mermaid, ExportFormat::PlantUml, ExportFormat::Dot, ExportFormat::Unicode] {
            let out_trunc = render_entry_path(&g_trunc, &HashMap::new(), EntryExportScope::ActiveRoute(0), false, fmt);
            assert!(out_trunc.contains("(site 1/1+)"), "expected (site 1/1+) in {fmt:?}:\n{out_trunc}");
            let out_exact = render_entry_path(&g_exact, &HashMap::new(), EntryExportScope::ActiveRoute(0), false, fmt);
            assert!(
                !out_exact.contains("(site 1/1"),
                "single exact site must omit site badge in {fmt:?}:\n{out_exact}"
            );
        }
    }

    #[test]
    fn export_guards_dir_overwrite_nul_non_utf8_git_traversal_outside_symlink_and_sanitization() {
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let existing_dir = root.join("existing_dir");
        std::fs::create_dir(&existing_dir).unwrap();
        let regular_parent = root.join("not_a_dir");
        std::fs::write(&regular_parent, "x").unwrap();

        // 1. Directory overwrite refusal (S_IFDIR) even with `force = true`.
        let err = write_export_file(&existing_dir, "data", true).unwrap_err();
        assert!(err.contains("directory"), "{err}");

        // 2. Bare `~`, trailing `/`, `.`, `..`, empty, non-dir parent, `sub/../.git/` traversal, NUL byte.
        assert!(resolve_export_path("", &root).is_err());
        assert!(resolve_export_path("~", &root).is_err());
        assert!(resolve_export_path("sub/", &root).is_err());
        assert!(resolve_export_path(".", &root).is_err());
        assert!(resolve_export_path("..", &root).is_err());
        assert!(resolve_export_path("not_a_dir/out.mmd", &root).is_err());
        assert!(resolve_export_path("sub/../.git/out.mmd", &root).is_err());
        assert!(write_export_file(&root.join("bad\0name.mmd"), "x", true).is_err());

        #[cfg(unix)]
        {
            use std::ffi::OsStr;
            use std::os::unix::ffi::OsStrExt;
            // Non-UTF-8 `.git` variant check (`is_git_component`).
            assert!(is_git_component(OsStr::from_bytes(b".GIT:\xff")));
            assert!(!is_git_component(OsStr::from_bytes(b"ok_\xff")));

            // Outside-workspace symlinked parent (`walk_absolute_parent_no_symlinks`).
            let ext = tempfile::tempdir().unwrap();
            let ext_canon = ext.path().canonicalize().unwrap();
            let real_dir = ext_canon.join("real");
            let sym_dir = ext_canon.join("linkdir");
            std::fs::create_dir(&real_dir).unwrap();
            std::os::unix::fs::symlink(&real_dir, &sym_dir).unwrap();
            let abs_sym = sym_dir.join("out.mmd");
            let err = resolve_export_path_in_workspace(abs_sym.to_str().unwrap(), &root, Some(&root)).unwrap_err();
            assert!(err.contains("symlinked directory"), "{err}");
            assert!(write_export_file(&abs_sym, "x", true).unwrap_err().contains("symlinked directory"));
        }

        // 3. `data:` URI, leading `click `, ANSI ESC, and BiDi override neutralization + PlantUML CallGraph & DOT solid.
        let mut g = adversarial_graph();
        g.kind = GraphKind::CallGraph { dir: crate::graph::model::CallDir::Callees };
        g.nodes[0].qualified_name = "click n0 \"data:text/html,x\"\u{1b}[31m\u{202E}evil".into();
        g.edges[0].kind = GraphEdgeKind::Calls;
        g.edges[0].heuristic = false;

        let mmd = render(&g, ExportFormat::Mermaid);
        assert!(!mmd.to_ascii_lowercase().contains("data:"), "{mmd}");
        assert!(!mmd.lines().any(|l| l.trim_start().starts_with("click ")), "{mmd}");

        let puml = render(&g, ExportFormat::PlantUml);
        assert!(!puml.to_ascii_lowercase().contains("data:"), "{puml}");
        assert!(puml.contains("n0 --> n1"), "PlantUML CallGraph solid edge expected:\n{puml}");

        let dot = render(&g, ExportFormat::Dot);
        assert!(dot.contains("n0 -> n1"), "{dot}");
        assert!(!dot.contains("style=dashed"), "non-heuristic DOT edge must be solid:\n{dot}");

        let uni = render(&g, ExportFormat::Unicode);
        assert!(!uni.contains('\x1b'), "ESC leaked in Unicode render:\n{uni}");
        assert!(!uni.contains('\u{202E}'), "BiDi override leaked in Unicode render:\n{uni}");

        // 4. `parse_export_args` variants and errors.
        assert_eq!(parse_export_args("mermaid").unwrap(), (ExportFormat::Mermaid, None));
        assert_eq!(parse_export_args("dot out.dot").unwrap(), (ExportFormat::Dot, Some("out.dot".into())));
        assert!(parse_export_args("").is_err());
        assert!(parse_export_args("unknown out.txt").is_err());
        assert!(parse_export_args("mermaid a b").is_err());
        assert!(parse_export_args("mermaid 'unclosed").is_err());
    }
}
