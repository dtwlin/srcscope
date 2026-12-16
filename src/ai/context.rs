//! Mode-aware, tiered-budget code context builder running off the UI thread.
//!
//! Uses `IndexReader` (pooled SQLite WAL, `Clone + Send + Sync`) rather than the
//! main-thread-only `Arena`, plus an optional ready `Arc<LspClient>` capped at a 500ms total
//! budget so slow language servers never stall AI time-to-first-token.
//!
//! Git blame and commit metadata are intentionally excluded to avoid sending author emails
//! or commit history to an external API.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::json;

use crate::ai::AiMode;
use crate::ai::redact::{Denylist, redact_text};
use crate::config::{MAX_CONTEXT_BUDGET_CHARS, MIN_CONTEXT_BUDGET_CHARS};
use crate::index::store::{IndexReader, StoredSymbol};
use crate::intel::{self, JUMP_LEAD, Role};
use crate::lsp::client::LspClient;
use crate::lsp::proto::{byte_col_to_lsp, parse_hover, parse_locations, path_to_uri};
use crate::model::{ExtractedImport, ExtractedSymbol, LanguageId, SymbolKind, Visibility};
use crate::nav::buffer::{MAX_PARSE_BYTES, SourceBuffer};
use crate::syntax::asm;
use crate::text;
use crate::workspace::rel_path;

const MAX_LINE_CHARS: usize = 512;
const MAX_TARGET_LINES: usize = 160;
const TARGET_HEAD_LINES: usize = 30;
const TARGET_CURSOR_RADIUS: usize = 50;
const FALLBACK_WINDOW_RADIUS: usize = 60;
const MAX_CALLEE_LINES: usize = 45;
const MAX_TYPE_LINES: usize = 30;
const MAX_FIELD_TYPE_LINES: usize = 35;
const MAX_ENCLOSING_LINES: usize = 80;
const MAX_OPEN_FILES: usize = 16;
const LSP_TOTAL_BUDGET: Duration = Duration::from_millis(500);
const LSP_CALL_CAP: Duration = Duration::from_millis(220);

/// What the user targeted when triggering an AI command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContextTarget {
    Symbol { line: usize, col: usize },
    Selection { start_line: usize, start_col: usize, end_line: usize, end_col: usize, linewise: bool },
    File,
    Question { text: String, line: usize, col: usize, selection: Option<(usize, usize, usize, usize, bool)> },
}

/// Snapshot passed from the UI thread to the worker building AI context.
pub struct ContextInput {
    pub root: PathBuf,
    pub rel_path: String,
    pub buf: Arc<SourceBuffer>,
    pub imported: HashSet<Arc<str>>,
    /// Parsed symbols for `buf` from `SyntaxInfo` (used when SQLite index is still warming up).
    pub local_symbols: Vec<ExtractedSymbol>,
    /// Parsed imports for `buf` from `SyntaxInfo` (cold-index fallback).
    pub local_imports: Vec<ExtractedImport>,
    pub reader: Option<IndexReader>,
    pub lsp: Option<Arc<LspClient>>,
    pub target: ContextTarget,
    pub budget_chars: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManifestEntry {
    pub label: String,
    pub location: String,
    pub provenance: &'static str,
    pub truncated: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContextManifest {
    /// Human-readable anchor shown in the AI pane header (`src/intel.rs › find_definitions`).
    pub anchor: String,
    pub entries: Vec<ManifestEntry>,
    pub caller_count: usize,
    pub relation_count: usize,
    pub redacted_secrets: usize,
    pub omitted_for_budget: Vec<String>,
    pub denylisted_skipped: usize,
    pub notes: Vec<String>,
    pub total_chars: usize,
}

impl ContextManifest {
    /// Compact one-line summary for the AI pane header.
    pub fn summary_line(&self) -> String {
        let mut parts = Vec::new();
        if let Some(first) = self.entries.first() {
            parts.push(first.location.clone());
        }
        let extra = self.entries.len().saturating_sub(1);
        if extra > 0 {
            parts.push(format!("+{extra} ref{}", if extra == 1 { "" } else { "s" }));
        }
        if self.caller_count > 0 {
            parts.push(format!("{} caller{}", self.caller_count, if self.caller_count == 1 { "" } else { "s" }));
        }
        if self.relation_count > 0 {
            parts.push(format!("{} rel", self.relation_count));
        }
        let kb = (self.total_chars + 511) / 1024;
        parts.push(format!("~{kb}k chars"));
        parts.join(" · ")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuiltContext {
    pub mode: AiMode,
    /// Already redacted via [`redact_text`]; does NOT contain the ephemeral CSPRNG nonce.
    pub canonical_text: String,
    pub manifest: ContextManifest,
    pub initial_question: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContextError {
    Denylisted(String),
    Cancelled,
}

struct FileLoader {
    root: PathBuf,
    active_rel: String,
    active_buf: Arc<SourceBuffer>,
    cache: HashMap<String, Option<Arc<SourceBuffer>>>,
}

impl FileLoader {
    fn new(root: PathBuf, active_rel: String, active_buf: Arc<SourceBuffer>) -> FileLoader {
        FileLoader { root, active_rel, active_buf, cache: HashMap::new() }
    }

    fn load(&mut self, rel: &str, denylist: &Denylist, manifest: &mut ContextManifest) -> Option<Arc<SourceBuffer>> {
        if rel == self.active_rel {
            return Some(self.active_buf.clone());
        }
        let full = self.root.join(rel);
        if denylist.is_blocked(&full) {
            manifest.denylisted_skipped += 1;
            return None;
        }
        if let Some(cached) = self.cache.get(rel) {
            return cached.clone();
        }
        if self.cache.len() >= MAX_OPEN_FILES {
            return None;
        }
        let loaded = std::fs::metadata(&full)
            .ok()
            .filter(|m| m.is_file() && m.len() <= MAX_PARSE_BYTES as u64)
            .and_then(|_| SourceBuffer::load(&full).ok())
            .map(Arc::new);
        self.cache.insert(rel.to_string(), loaded.clone());
        loaded
    }
}

struct LspBudget<'a> {
    client: Option<&'a LspClient>,
    deadline: Instant,
    cancel: &'a AtomicBool,
}

impl<'a> LspBudget<'a> {
    fn remaining(&self) -> Option<Duration> {
        if self.cancel.load(Ordering::Relaxed) {
            return None;
        }
        let rem = self.deadline.checked_duration_since(Instant::now())?;
        if rem < Duration::from_millis(20) { None } else { Some(rem.min(LSP_CALL_CAP)) }
    }

    fn hover(&self, buf: &SourceBuffer, line: usize, byte_col: usize) -> Option<String> {
        let client = self.client?;
        let timeout = self.remaining()?;
        let line_text = buf.line(line.min(buf.line_count().saturating_sub(1)));
        let ch = byte_col_to_lsp(line_text, byte_col, client.position_encoding());
        let params = json!({
            "textDocument": { "uri": path_to_uri(&buf.path) },
            "position": { "line": line as u32, "character": ch }
        });
        let val = client.request_blocking_cancellable("textDocument/hover", params, timeout, self.cancel).ok()?;
        let hover = parse_hover(&val)?;
        let mut lines = hover.sig;
        for d in hover.doc.into_iter().take(6) {
            lines.push(d);
        }
        let joined = lines.join("\n");
        let trimmed = joined.trim();
        if trimmed.is_empty() { None } else { Some(crate::util::truncate_on_char_boundary(trimmed, 800).to_string()) }
    }

    fn definition(&self, buf: &SourceBuffer, line: usize, byte_col: usize) -> Option<(PathBuf, usize)> {
        let client = self.client?;
        let timeout = self.remaining()?;
        let line_text = buf.line(line.min(buf.line_count().saturating_sub(1)));
        let ch = byte_col_to_lsp(line_text, byte_col, client.position_encoding());
        let params = json!({
            "textDocument": { "uri": path_to_uri(&buf.path) },
            "position": { "line": line as u32, "character": ch }
        });
        let val = client.request_blocking_cancellable("textDocument/definition", params, timeout, self.cancel).ok()?;
        let locs = parse_locations(&val);
        let first = locs.into_iter().next()?;
        Some((first.path, first.line as usize))
    }

    fn server_label(&self) -> String {
        match self.client {
            Some(c) => format!("LSP:{}", c.id().name()),
            None => "Local heuristic".into(),
        }
    }
}

/// Builds and redacts the context bundle for `input`.
pub fn build_context(input: &ContextInput, cancel: &AtomicBool) -> Result<BuiltContext, ContextError> {
    let check_cancel = || if cancel.load(Ordering::Relaxed) { Err(ContextError::Cancelled) } else { Ok(()) };
    check_cancel()?;

    let denylist = Denylist::for_workspace(&input.root);
    if denylist.is_blocked(&input.buf.path) {
        return Err(ContextError::Denylisted(
            "Blocked by AI sensitive-file denylist (.env / private key / secret config / .srcscopeaiignore).".into(),
        ));
    }

    let budget = input.budget_chars.clamp(MIN_CONTEXT_BUDGET_CHARS, MAX_CONTEXT_BUDGET_CHARS);
    let mut loader = FileLoader::new(input.root.clone(), input.rel_path.clone(), input.buf.clone());
    let lsp = LspBudget { client: input.lsp.as_deref(), deadline: Instant::now() + LSP_TOTAL_BUDGET, cancel };
    let mut manifest = ContextManifest::default();
    let repo_name = input.root.file_name().and_then(|n| n.to_str()).unwrap_or("workspace");
    let asm_dialect = (input.buf.lang == LanguageId::Assembly).then(|| asm::detect_dialect(&input.buf.text));
    let lang_label = match asm_dialect {
        Some(d) => format!("{} (dialect={d:?})", input.buf.lang.name()),
        None => input.buf.lang.name().to_string(),
    };
    let ws_header = format!("[WORKSPACE] name={repo_name} | lang={lang_label} | intel={}\n", lsp.server_label());

    let (initial_question, effective_target) = match &input.target {
        ContextTarget::Question { text, line, col, selection } => match selection {
            Some((sl, sc, el, ec, lw)) => (
                Some(text.clone()),
                ContextTarget::Selection {
                    start_line: *sl,
                    start_col: *sc,
                    end_line: *el,
                    end_col: *ec,
                    linewise: *lw,
                },
            ),
            None => (Some(text.clone()), ContextTarget::Symbol { line: *line, col: *col }),
        },
        other => (None, other.clone()),
    };

    let (base_mode, mut raw) = match effective_target {
        ContextTarget::File => {
            (AiMode::ExplainFile, build_file_context(input, &ws_header, budget, &mut manifest, cancel)?)
        }
        ContextTarget::Selection { start_line, start_col, end_line, end_col, linewise } => (
            AiMode::ExplainSelection,
            build_selection_context(
                input,
                &ws_header,
                budget,
                &denylist,
                &mut loader,
                &lsp,
                &mut manifest,
                (start_line, start_col, end_line, end_col, linewise),
                cancel,
            )?,
        ),
        ContextTarget::Symbol { line, col } => build_symbol_or_type_context(
            input,
            &ws_header,
            budget,
            &denylist,
            &mut loader,
            &lsp,
            &mut manifest,
            line,
            col,
            cancel,
        )?,
        ContextTarget::Question { .. } => unreachable!(),
    };
    check_cancel()?;

    let redacted = redact_text(&raw);
    raw = redacted.text;
    manifest.redacted_secrets = redacted.count;

    // Append transparency footer (never leaking denylisted filenames).
    raw.push_str("\n[OMITTED_OR_REDACTED]\n");
    raw.push_str(&format!("- redacted_secrets: {}\n", manifest.redacted_secrets));
    if !manifest.omitted_for_budget.is_empty() {
        raw.push_str(&format!("- omitted_for_budget: {}\n", manifest.omitted_for_budget.join(", ")));
    }
    if manifest.denylisted_skipped > 0 {
        raw.push_str(&format!("- denylisted_skipped: {} (paths withheld)\n", manifest.denylisted_skipped));
    }
    for note in &manifest.notes {
        raw.push_str(&format!("- note: {note}\n"));
    }

    manifest.total_chars = raw.len();
    let mode = if initial_question.is_some() { AiMode::AskQuestion } else { base_mode };
    Ok(BuiltContext { mode, canonical_text: raw, manifest, initial_question })
}

#[derive(Clone, Debug)]
struct ResolvedSymbol {
    id: Option<i64>,
    name: String,
    qualified_name: String,
    owner_type: Option<String>,
    kind: SymbolKind,
    is_declaration: bool,
    start_line: usize,
    end_line: usize,
    signature: String,
}

impl From<StoredSymbol> for ResolvedSymbol {
    fn from(s: StoredSymbol) -> Self {
        ResolvedSymbol {
            id: Some(s.id),
            name: s.name,
            qualified_name: s.qualified_name,
            owner_type: s.owner_type,
            kind: s.kind,
            is_declaration: s.is_declaration,
            start_line: s.start_line as usize,
            end_line: s.end_line as usize,
            signature: s.signature,
        }
    }
}

fn find_enclosing(input: &ContextInput, line: usize) -> Option<ResolvedSymbol> {
    if let Some(reader) = &input.reader
        && let Ok(Some(sym)) = reader.enclosing_symbol(&input.rel_path, line as u32)
    {
        return Some(sym.into());
    }
    // Cold-index fallback: search `SyntaxInfo::extract.symbols` for innermost enclosing non-field.
    input
        .local_symbols
        .iter()
        .filter(|s| s.start_line as usize <= line && s.end_line as usize >= line)
        .min_by_key(|s| (s.end_line.saturating_sub(s.start_line), usize::from(s.kind == SymbolKind::Field)))
        .map(|s| ResolvedSymbol {
            id: None,
            name: s.name.clone(),
            qualified_name: s.qualified_name.clone(),
            owner_type: s.owner_type.clone(),
            kind: s.kind,
            is_declaration: s.is_declaration,
            start_line: s.start_line as usize,
            end_line: s.end_line as usize,
            signature: s.signature.clone(),
        })
}

fn build_file_context(
    input: &ContextInput,
    ws_header: &str,
    budget: usize,
    manifest: &mut ContextManifest,
    cancel: &AtomicBool,
) -> Result<String, ContextError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(ContextError::Cancelled);
    }
    let total_lines = input.buf.line_count();
    manifest.anchor = input.rel_path.clone();

    let mut out = String::from(ws_header);
    out.push_str(&format!("[FILE] {} ({total_lines} lines, lang={})\n", input.rel_path, input.buf.lang.name()));

    // Imports (<= 40).
    let import_lines = collect_import_lines(input, 40);
    if !import_lines.is_empty() {
        out.push_str("\n[IMPORTS]\n");
        for l in &import_lines {
            out.push_str(l);
            out.push('\n');
        }
    }

    // Complete file outline (up to 150 symbols).
    let outline_budget = (budget * 22) / 100;
    let symbols = collect_file_symbols(input);
    if !symbols.is_empty() {
        let mut outline = String::new();
        let mut shown = 0usize;
        for s in symbols.iter().take(150) {
            let line = format!(
                "- {} L{}-L{}: {}\n",
                s.kind.label(),
                s.start_line + 1,
                s.end_line + 1,
                crate::util::truncate_on_char_boundary(s.signature.trim(), 120)
            );
            if outline.len() + line.len() > outline_budget && shown > 0 {
                break;
            }
            outline.push_str(&line);
            shown += 1;
        }
        out.push_str(&format!("\n[FILE_OUTLINE ({shown}/{} symbols)]\n{outline}", symbols.len()));
        if shown < symbols.len() {
            manifest.omitted_for_budget.push(format!("{} outline symbols", symbols.len() - shown));
        }
        manifest.entries.push(ManifestEntry {
            label: "file outline".into(),
            location: format!("{} ({shown}/{} syms)", input.rel_path, symbols.len()),
            provenance: "",
            truncated: shown < symbols.len(),
        });
    }

    // File-level type relations (if indexed).
    if let Some(reader) = &input.reader {
        let mut rels = Vec::new();
        for s in symbols.iter().filter(|s| s.kind.is_type()).take(12) {
            if let Ok(rs) = reader.type_relations_from(&s.name, s.id, input.buf.lang, 8) {
                for r in rs {
                    rels.push(format!("- {} {} {} (L{})", r.source_type, r.kind.label(), r.target_type, r.line + 1));
                }
            }
        }
        rels.sort();
        rels.dedup();
        if !rels.is_empty() {
            out.push_str("\n[FILE_TYPE_RELATIONS]\n");
            for r in rels.iter().take(24) {
                out.push_str(r);
                out.push('\n');
            }
            manifest.relation_count = rels.len().min(24);
        }
    }

    // File body filling remaining budget with explicit omission marker.
    let body_budget = budget.saturating_sub(out.len()).max(1024);
    let (body, shown_lines, truncated) = format_head_body(&input.buf, body_budget);
    out.push_str(&format!("\n[FILE_BODY ({shown_lines} of {total_lines} lines)]\n{body}"));
    if truncated {
        out.push_str(&format!(
            "[... lines {}–{} omitted; refer to FILE_OUTLINE above ...]\n",
            shown_lines + 1,
            total_lines
        ));
    }
    manifest.entries.insert(
        0,
        ManifestEntry {
            label: "file".into(),
            location: format!("{}:1-{shown_lines}/{total_lines}", input.rel_path),
            provenance: "",
            truncated,
        },
    );
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn build_selection_context(
    input: &ContextInput,
    ws_header: &str,
    budget: usize,
    denylist: &Denylist,
    loader: &mut FileLoader,
    lsp: &LspBudget<'_>,
    manifest: &mut ContextManifest,
    sel: (usize, usize, usize, usize, bool),
    cancel: &AtomicBool,
) -> Result<String, ContextError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(ContextError::Cancelled);
    }
    let last_idx = input.buf.line_count().saturating_sub(1);
    let (sl, _, el, _, _) = sel;
    let s_line = sl.min(last_idx);
    let e_line = el.min(last_idx).max(s_line);

    let enclosing = find_enclosing(input, s_line);
    let scope_chain = enclosing.as_ref().map(|s| s.qualified_name.clone()).unwrap_or_default();
    manifest.anchor = if scope_chain.is_empty() {
        format!("{}:{}-{}", input.rel_path, s_line + 1, e_line + 1)
    } else {
        format!("{} › {} (L{}-L{})", input.rel_path, scope_chain, s_line + 1, e_line + 1)
    };

    let target_budget = (budget * 45) / 100;
    let mut enclosing_budget = (budget * 20) / 100;
    let mut linked_budget = (budget * 25) / 100;

    let mut out = String::from(ws_header);
    out.push_str(&format!("[BREADCRUMB] {}", manifest.anchor));
    out.push('\n');

    // Enclosing signature + up to 20 lines before selection.
    if let Some(enc) = &enclosing
        && enc.start_line < s_line
    {
        out.push_str("\n[ENCLOSING_SIGNATURE]\n");
        let sig_end = (enc.start_line + 4).min(s_line.saturating_sub(1));
        out.push_str(&format_lines_range(&input.buf, enc.start_line, sig_end, 1200).0);
    }
    let before_start = s_line.saturating_sub(20);
    if before_start < s_line {
        out.push_str(&format!("\n[CONTEXT_BEFORE (L{}-L{})]\n", before_start + 1, s_line));
        let (ctx, _) = format_lines_range(&input.buf, before_start, s_line - 1, 2000);
        out.push_str(&ctx);
    }

    let (sel_text, truncated) = format_lines_range(&input.buf, s_line, e_line, target_budget);
    out.push_str(&format!("\n[TARGET_SELECTION @ {}:{}-{}]\n{sel_text}", input.rel_path, s_line + 1, e_line + 1));
    manifest.entries.push(ManifestEntry {
        label: "selection".into(),
        location: format!("{}:{}-{}", input.rel_path, s_line + 1, e_line + 1),
        provenance: "",
        truncated,
    });

    if e_line < last_idx {
        let after_end = (e_line + 10).min(last_idx);
        out.push_str(&format!("\n[CONTEXT_AFTER (L{}-L{})]\n", e_line + 2, after_end + 1));
        let (ctx, _) = format_lines_range(&input.buf, e_line + 1, after_end, 1200);
        out.push_str(&ctx);
    }

    let mut seen: HashSet<(String, usize)> = HashSet::new();
    seen.insert((input.rel_path.clone(), s_line));

    // Enclosing type definition if inside a method.
    if let Some(enc) = &enclosing {
        enclosing_budget += target_budget.saturating_sub(sel_text.len()) / 2;
        if let Some(owner) = &enc.owner_type {
            let used =
                append_enclosing_type(input, owner, enclosing_budget, denylist, loader, &mut seen, manifest, &mut out);
            linked_budget += enclosing_budget.saturating_sub(used);
        }
    }

    // Linked callees invoked strictly inside the selection (up to 3) + 2 signature/body types.
    let mut linked_section = String::new();
    if let Some(enc) = &enclosing
        && let Some(sym_id) = enc.id
        && let Some(reader) = &input.reader
        && let Ok(calls) = reader.outgoing_calls(sym_id, 64)
    {
        let inside: Vec<_> =
            calls.into_iter().filter(|c| c.line as usize >= s_line && c.line as usize <= e_line).collect();
        append_prioritized_callees(
            input,
            &inside,
            s_line,
            3,
            linked_budget,
            denylist,
            loader,
            lsp,
            &mut seen,
            manifest,
            &mut linked_section,
        );
    }
    if let Some(enc) = &enclosing {
        append_signature_types_or_macros(
            input,
            &enc.signature,
            2,
            linked_budget.saturating_sub(linked_section.len()),
            denylist,
            loader,
            &mut seen,
            manifest,
            &mut linked_section,
        );
    }
    if !linked_section.is_empty() {
        out.push_str("\n[REFERENCED_DEFINITIONS]\n");
        out.push_str(&linked_section);
    }

    let imports = collect_import_lines(input, 20);
    if !imports.is_empty() {
        out.push_str("\n[IMPORTS]\n");
        for l in imports {
            out.push_str(&l);
            out.push('\n');
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn build_symbol_or_type_context(
    input: &ContextInput,
    ws_header: &str,
    budget: usize,
    denylist: &Denylist,
    loader: &mut FileLoader,
    lsp: &LspBudget<'_>,
    manifest: &mut ContextManifest,
    line: usize,
    col: usize,
    cancel: &AtomicBool,
) -> Result<(AiMode, String), ContextError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(ContextError::Cancelled);
    }
    let last_idx = input.buf.line_count().saturating_sub(1);
    let cur_line = line.min(last_idx);
    let target_budget = (budget * 45) / 100;
    let mut enclosing_budget = (budget * 20) / 100;
    let mut linked_budget = (budget * 25) / 100;

    let sym = find_enclosing(input, cur_line);
    let is_type = sym.as_ref().is_some_and(|s| s.kind.is_type());
    let mode = if is_type { AiMode::ExplainType } else { AiMode::ExplainSymbol };

    let mut out = String::from(ws_header);
    let mut seen: HashSet<(String, usize)> = HashSet::new();

    if let Some(sym) = sym {
        manifest.anchor = format!("{} › {}", input.rel_path, sym.qualified_name);
        out.push_str(&format!(
            "[TARGET] {} {} @ {}:{}-{} (cursor L{})\n",
            sym.kind.label(),
            sym.qualified_name,
            input.rel_path,
            sym.start_line + 1,
            sym.end_line + 1,
            cur_line + 1
        ));
        out.push_str(&format!("[BREADCRUMB] {}\n", manifest.anchor));
        seen.insert((input.rel_path.clone(), sym.start_line));

        if let Some(hover) = lsp.hover(&input.buf, cur_line, col) {
            out.push_str("\n[LSP_HOVER]\n");
            out.push_str(&hover);
            out.push('\n');
        }

        let (code, truncated) =
            format_symbol_snippet(&input.buf, sym.start_line, sym.end_line, cur_line, MAX_TARGET_LINES, target_budget);
        out.push_str(&format!("\n[TARGET_CODE]\n{code}"));
        manifest.entries.push(ManifestEntry {
            label: "target".into(),
            location: format!("{}:{}-{}", input.rel_path, sym.start_line + 1, sym.end_line + 1),
            provenance: "",
            truncated,
        });
        let slack = target_budget.saturating_sub(code.len());
        enclosing_budget += slack / 2;
        linked_budget += slack - slack / 2;

        if is_type {
            // Type mode: relations + cross-file method signatures + up to 3 referenced field/supertype defs.
            if let Some(reader) = &input.reader {
                let mut rel_lines = Vec::new();
                let mut target_types: Vec<String> = Vec::new();
                if let Ok(from) = reader.type_relations_from(&sym.name, sym.id, input.buf.lang, 16) {
                    for r in from {
                        rel_lines.push(format!(
                            "- {} {} ({}:L{})",
                            r.kind.label(),
                            r.target_type,
                            r.rel_path,
                            r.line + 1
                        ));
                        target_types.push(r.target_type);
                    }
                }
                if let Ok(to) = reader.type_relations_to(&sym.name, input.buf.lang, 16) {
                    for r in to {
                        rel_lines.push(format!(
                            "- {} {} {} ({}:L{})",
                            r.source_type,
                            r.kind.label(),
                            sym.name,
                            r.rel_path,
                            r.line + 1
                        ));
                    }
                }
                rel_lines.truncate(16);
                if !rel_lines.is_empty() {
                    out.push_str("\n[TYPE_RELATIONS (heuristic)]\n");
                    for l in &rel_lines {
                        out.push_str(l);
                        out.push('\n');
                    }
                    manifest.relation_count = rel_lines.len();
                }

                // Cross-file methods/fields summary.
                if let Ok(members) = reader.type_members(&sym.name, sym.id, input.buf.lang, 48) {
                    let methods: Vec<_> = members.into_iter().filter(|m| m.kind.is_callable()).take(20).collect();
                    if !methods.is_empty() {
                        out.push_str(&format!("\n[TYPE_METHODS ({} shown)]\n", methods.len()));
                        for m in methods {
                            out.push_str(&format!(
                                "- {}:L{}: {}\n",
                                m.rel_path,
                                m.start_line + 1,
                                crate::util::truncate_on_char_boundary(m.signature.trim(), 120)
                            ));
                        }
                    }
                }

                // Up to 3 referenced field/supertype definitions.
                target_types.sort();
                target_types.dedup();
                let mut linked = String::new();
                let mut attached = 0usize;
                for tname in target_types {
                    if attached >= 3 || linked.len() >= linked_budget {
                        break;
                    }
                    if let Some((snippet, prov, loc, trunc)) = resolve_and_snippet(
                        input,
                        &tname,
                        None,
                        Role::Type,
                        false,
                        MAX_FIELD_TYPE_LINES,
                        (linked_budget.saturating_sub(linked.len())).min(2200),
                        denylist,
                        loader,
                        &mut seen,
                        manifest,
                    ) {
                        linked.push_str(&format!("--- type: {tname} @ {loc} ({prov}) ---\n{snippet}"));
                        manifest.entries.push(ManifestEntry {
                            label: "type".into(),
                            location: loc,
                            provenance: prov,
                            truncated: trunc,
                        });
                        attached += 1;
                    }
                }
                if !linked.is_empty() {
                    out.push_str("\n[REFERENCED_DEFINITIONS]\n");
                    out.push_str(&linked);
                }
            }
        } else {
            // Callable / macro / assembly / variable mode.
            let mut enc_used = 0usize;
            if let Some(owner) = &sym.owner_type {
                enc_used += append_enclosing_type(
                    input,
                    owner,
                    enclosing_budget,
                    denylist,
                    loader,
                    &mut seen,
                    manifest,
                    &mut out,
                );
            }
            // If this is a declaration/prototype (e.g. C `.h`), attach its implementation (`.c`/`.cpp`/`.S`).
            if sym.is_declaration && enc_used < enclosing_budget {
                let rem = enclosing_budget.saturating_sub(enc_used);
                let role = if sym.kind.is_callable() { Role::Call } else { Role::Other };
                if let Some((snippet, prov, loc, trunc)) = resolve_and_snippet(
                    input,
                    &sym.name,
                    sym.owner_type.as_deref(),
                    role,
                    false,
                    MAX_ENCLOSING_LINES,
                    rem,
                    denylist,
                    loader,
                    &mut seen,
                    manifest,
                ) {
                    out.push_str(&format!("\n[IMPLEMENTATION: {} @ {loc} ({prov})]\n{snippet}", sym.name));
                    enc_used += snippet.len();
                    manifest.entries.push(ManifestEntry {
                        label: "impl".into(),
                        location: loc,
                        provenance: prov,
                        truncated: trunc,
                    });
                }
            }
            // If Assembly, attach matching C/C++ prototype/declaration and referenced local constants.
            if input.buf.lang == LanguageId::Assembly && enc_used < enclosing_budget {
                let rem = enclosing_budget.saturating_sub(enc_used);
                if let Some((snippet, prov, loc, trunc)) = resolve_and_snippet(
                    input,
                    &sym.name,
                    None,
                    Role::Call,
                    true,
                    12,
                    rem.min(1200),
                    denylist,
                    loader,
                    &mut seen,
                    manifest,
                ) {
                    out.push_str(&format!("\n[C_DECLARATION: {} @ {loc} ({prov})]\n{snippet}", sym.name));
                    enc_used += snippet.len();
                    manifest.entries.push(ManifestEntry {
                        label: "C decl".into(),
                        location: loc,
                        provenance: prov,
                        truncated: trunc,
                    });
                }
                let consts = collect_local_asm_constants(&input.buf, &code, 8);
                if !consts.is_empty() && enc_used < enclosing_budget {
                    out.push_str("\n[LOCAL_ASM_CONSTANTS]\n");
                    for c in consts {
                        out.push_str(&c);
                        out.push('\n');
                    }
                }
            }

            linked_budget += enclosing_budget.saturating_sub(enc_used);
            let mut linked = String::new();
            if let Some(sym_id) = sym.id
                && let Some(reader) = &input.reader
                && let Ok(calls) = reader.outgoing_calls(sym_id, 64)
            {
                append_prioritized_callees(
                    input,
                    &calls,
                    cur_line,
                    4,
                    linked_budget,
                    denylist,
                    loader,
                    lsp,
                    &mut seen,
                    manifest,
                    &mut linked,
                );
            }
            append_signature_types_or_macros(
                input,
                &sym.signature,
                2,
                linked_budget.saturating_sub(linked.len()),
                denylist,
                loader,
                &mut seen,
                manifest,
                &mut linked,
            );
            if !linked.is_empty() {
                out.push_str("\n[REFERENCED_DEFINITIONS]\n");
                out.push_str(&linked);
            }

            // Up to 8 callers (incoming_calls).
            if let Some(reader) = &input.reader {
                let mut callers = Vec::new();
                let mut seen_callers: HashSet<(String, u32)> = HashSet::new();
                if let Ok(inc) = reader.incoming_calls(&sym.name, input.buf.lang, 16) {
                    for c in inc {
                        if seen_callers.insert((c.rel_path.clone(), c.line)) {
                            let who = c.caller.as_ref().map(|s| s.qualified_name.as_str()).unwrap_or("<top-level>");
                            callers.push(format!("- caller: {}:{} in {who}", c.rel_path, c.line + 1));
                            if callers.len() >= 8 {
                                break;
                            }
                        }
                    }
                }
                if !callers.is_empty() {
                    out.push_str("\n[CALLERS (heuristic)]\n");
                    for c in &callers {
                        out.push_str(c);
                        out.push('\n');
                    }
                    manifest.caller_count = callers.len();
                }
            }
        }
    } else {
        // Cold-index / unindexed-file fallback: bounded cursor window (±60 lines).
        let w_start = cur_line.saturating_sub(FALLBACK_WINDOW_RADIUS);
        let w_end = cur_line.saturating_add(FALLBACK_WINDOW_RADIUS).min(last_idx);
        manifest.anchor = format!("{}:L{}", input.rel_path, cur_line + 1);
        manifest.notes.push(format!(
            "no enclosing indexed symbol (index warming or unindexed file) — sent cursor window L{}-L{}",
            w_start + 1,
            w_end + 1
        ));
        out.push_str(&format!(
            "[TARGET] cursor window @ {}:{}-{} (cursor L{})\n",
            input.rel_path,
            w_start + 1,
            w_end + 1,
            cur_line + 1
        ));
        let (code, truncated) = format_lines_range(&input.buf, w_start, w_end, target_budget);
        out.push_str(&format!("\n[TARGET_CODE]\n{code}"));
        manifest.entries.push(ManifestEntry {
            label: "window".into(),
            location: format!("{}:{}-{}", input.rel_path, w_start + 1, w_end + 1),
            provenance: "",
            truncated,
        });
    }

    let imports = collect_import_lines(input, 25);
    if !imports.is_empty() {
        out.push_str("\n[IMPORTS]\n");
        for l in imports {
            out.push_str(&l);
            out.push('\n');
        }
    }
    Ok((mode, out))
}

#[allow(clippy::too_many_arguments)]
fn append_enclosing_type(
    input: &ContextInput,
    owner: &str,
    budget: usize,
    denylist: &Denylist,
    loader: &mut FileLoader,
    seen: &mut HashSet<(String, usize)>,
    manifest: &mut ContextManifest,
    out: &mut String,
) -> usize {
    if budget < 128 {
        return 0;
    }
    if let Some((snippet, prov, loc, trunc)) = resolve_and_snippet(
        input,
        owner,
        None,
        Role::Type,
        false,
        MAX_ENCLOSING_LINES,
        budget,
        denylist,
        loader,
        seen,
        manifest,
    ) {
        let before = out.len();
        out.push_str(&format!("\n[ENCLOSING_TYPE: {owner} @ {loc} ({prov})]\n{snippet}"));
        manifest.entries.push(ManifestEntry {
            label: "enclosing type".into(),
            location: loc,
            provenance: prov,
            truncated: trunc,
        });
        out.len() - before
    } else {
        0
    }
}

const TRIVIAL_CALLEES: [&str; 28] = [
    "clone",
    "len",
    "is_empty",
    "push",
    "pop",
    "insert",
    "get",
    "get_mut",
    "iter",
    "into_iter",
    "map",
    "filter",
    "collect",
    "unwrap",
    "expect",
    "ok",
    "some",
    "none",
    "to_string",
    "to_owned",
    "as_str",
    "as_ref",
    "from",
    "into",
    "format",
    "println",
    "eprintln",
    "debug_assert",
];

#[allow(clippy::too_many_arguments)]
fn append_prioritized_callees(
    input: &ContextInput,
    calls: &[crate::index::store::OutgoingCall],
    cursor_line: usize,
    max_callees: usize,
    budget: usize,
    denylist: &Denylist,
    loader: &mut FileLoader,
    lsp: &LspBudget<'_>,
    seen: &mut HashSet<(String, usize)>,
    manifest: &mut ContextManifest,
    linked: &mut String,
) {
    // Deduplicate by (qualifier, callee), keeping the occurrence closest to `cursor_line`.
    let mut best: HashMap<(Option<&str>, &str), &crate::index::store::OutgoingCall> = HashMap::new();
    for c in calls {
        if TRIVIAL_CALLEES.contains(&c.callee.as_str()) {
            continue;
        }
        let key = (c.qualifier.as_deref(), c.callee.as_str());
        let dist = (c.line as usize).abs_diff(cursor_line);
        best.entry(key)
            .and_modify(|prev| {
                if dist < (prev.line as usize).abs_diff(cursor_line) {
                    *prev = c;
                }
            })
            .or_insert(c);
    }
    let mut ordered: Vec<_> = best.into_values().collect();
    ordered.sort_by_key(|c| ((c.line as usize).abs_diff(cursor_line), c.line, c.col));

    let mut attached = 0usize;
    for c in ordered {
        if attached >= max_callees {
            break;
        }
        let rem = budget.saturating_sub(linked.len());
        if rem < 180 {
            manifest.omitted_for_budget.push(format!("callee {}", c.callee));
            continue;
        }
        let cap = rem.min(2000);
        // Try exact LSP definition when ready and budget permits.
        let mut resolved = None;
        if let Some((path, def_line)) = lsp.definition(&input.buf, c.line as usize, c.col as usize) {
            let rel = rel_path(&input.root, &path);
            if !rel.starts_with("..")
                && !Path::new(&rel).is_absolute()
                && !seen.contains(&(rel.clone(), def_line))
                && !intel::is_c_header(&path)
                && let Some(tbuf) = loader.load(&rel, denylist, manifest)
            {
                let end = input
                    .reader
                    .as_ref()
                    .and_then(|r| r.enclosing_symbol(&rel, def_line as u32).ok().flatten())
                    .map(|s| s.end_line as usize)
                    .unwrap_or_else(|| (def_line + 25).min(tbuf.line_count().saturating_sub(1)));
                let (snip, trunc) = format_symbol_snippet(&tbuf, def_line, end, def_line, MAX_CALLEE_LINES, cap);
                seen.insert((rel.clone(), def_line));
                let loc = format!("{rel}:{}-{}", def_line + 1, end + 1);
                resolved = Some((snip, "exact", loc, trunc));
            }
        }
        if resolved.is_none() {
            resolved = resolve_and_snippet(
                input,
                &c.callee,
                c.qualifier.as_deref(),
                Role::Call,
                false,
                MAX_CALLEE_LINES,
                cap,
                denylist,
                loader,
                seen,
                manifest,
            );
        }
        if let Some((snippet, prov, loc, trunc)) = resolved {
            linked.push_str(&format!("--- callee: {} @ {loc} ({prov}) ---\n{snippet}", c.callee));
            manifest.entries.push(ManifestEntry {
                label: "callee".into(),
                location: loc,
                provenance: prov,
                truncated: trunc,
            });
            attached += 1;
        }
    }
}

const SKIP_TYPE_WORDS: [&str; 24] = [
    "Self", "String", "Vec", "Option", "Result", "Box", "Arc", "Rc", "HashMap", "HashSet", "Path", "PathBuf", "Fn",
    "FnMut", "FnOnce", "Copy", "Clone", "Debug", "Default", "Send", "Sync", "Sized", "Error", "Object",
];

#[allow(clippy::too_many_arguments)]
fn append_signature_types_or_macros(
    input: &ContextInput,
    signature: &str,
    max_items: usize,
    budget: usize,
    denylist: &Denylist,
    loader: &mut FileLoader,
    seen: &mut HashSet<(String, usize)>,
    manifest: &mut ContextManifest,
    linked: &mut String,
) {
    if budget < 180 || max_items == 0 {
        return;
    }
    // Extract PascalCase / `_t` / ALL_CAPS identifiers from the signature.
    let mut idents: Vec<&str> = Vec::new();
    let mut i = 0;
    let bytes = signature.as_bytes();
    while i < bytes.len() {
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let w = &signature[start..i];
            if w.len() >= 2
                && !SKIP_TYPE_WORDS.contains(&w)
                && (bytes[start].is_ascii_uppercase() || w.ends_with("_t"))
                && !idents.contains(&w)
            {
                idents.push(w);
            }
        } else {
            i += 1;
        }
    }
    let mut attached = 0usize;
    for name in idents {
        if attached >= max_items {
            break;
        }
        let rem = budget.saturating_sub(linked.len());
        if rem < 180 {
            break;
        }
        if let Some((snippet, prov, loc, trunc)) = resolve_and_snippet(
            input,
            name,
            None,
            Role::Type,
            false,
            MAX_TYPE_LINES,
            rem.min(1600),
            denylist,
            loader,
            seen,
            manifest,
        ) {
            linked.push_str(&format!("--- type/macro: {name} @ {loc} ({prov}) ---\n{snippet}"));
            manifest.entries.push(ManifestEntry {
                label: "type/macro".into(),
                location: loc,
                provenance: prov,
                truncated: trunc,
            });
            attached += 1;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_and_snippet(
    input: &ContextInput,
    name: &str,
    qualifier: Option<&str>,
    role: Role,
    want_declaration: bool,
    max_lines: usize,
    max_chars: usize,
    denylist: &Denylist,
    loader: &mut FileLoader,
    seen: &mut HashSet<(String, usize)>,
    manifest: &mut ContextManifest,
) -> Option<(String, &'static str, String, bool)> {
    let reader = input.reader.as_ref()?;
    let mut names = vec![(name.to_string(), 0i32)];
    if input.buf.lang.is_native_family() {
        match name.strip_prefix('_') {
            Some(bare) if !bare.is_empty() => names.push((bare.to_string(), -10)),
            _ => names.push((format!("_{name}"), -10)),
        }
    }
    let from_dir = Path::new(&input.rel_path).parent().unwrap_or(Path::new(""));
    let imported_stems: HashSet<&str> =
        input.imported.iter().filter_map(|p| Path::new(p.as_ref()).file_stem().and_then(|s| s.to_str())).collect();

    let mut scored: Vec<(i32, StoredSymbol)> = Vec::new();
    let mut seen_ids: HashSet<i64> = HashSet::new();
    for (q, alias_penalty) in names {
        let Ok(rows) = reader.symbols_by_name(&q, Some(input.buf.lang), 32) else { continue };
        for s in rows {
            if !seen_ids.insert(s.id) {
                continue;
            }
            if want_declaration && !s.is_declaration {
                continue;
            }
            if !want_declaration && s.is_declaration && role == Role::Call {
                continue;
            }
            let same_file = s.rel_path == input.rel_path;
            let wanted_kind = s.is_declaration == want_declaration;
            let mut score = alias_penalty;
            if same_file && wanted_kind {
                score += 100;
            }
            if input.imported.iter().any(|p| p.as_ref() == s.rel_path) && wanted_kind {
                score += 60;
            }
            if !s.is_declaration
                && s.lang.is_native_family()
                && Path::new(&s.rel_path)
                    .file_stem()
                    .and_then(|x| x.to_str())
                    .is_some_and(|x| imported_stems.contains(x))
            {
                score += 40;
            }
            if let (Some(qv), Some(ov)) = (qualifier, s.owner_type.as_deref())
                && qv == ov
            {
                score += 50;
            }
            let fits = match role {
                Role::Call => s.kind.is_callable(),
                Role::Type => s.kind.is_type() || s.kind == SymbolKind::Macro || s.kind == SymbolKind::Constant,
                Role::Other => true,
            };
            if fits {
                score += 40;
            }
            if wanted_kind && Path::new(&s.rel_path).parent() == Some(from_dir) {
                score += 30;
            }
            if wanted_kind {
                score += 40;
            }
            if !same_file && s.lang.is_native_family() && s.visibility == Visibility::Private {
                score -= 80;
            }
            scored.push((score, s));
        }
    }
    scored
        .sort_by(|a, b| b.0.cmp(&a.0).then(a.1.rel_path.cmp(&b.1.rel_path)).then(a.1.start_line.cmp(&b.1.start_line)));
    let best = match scored.as_slice() {
        [] => return None,
        [(_, a)] => a,
        [(sa, a), (sb, _), ..] if sa - sb >= JUMP_LEAD => a,
        _ => return None,
    };
    let start = best.start_line as usize;
    let end = (best.end_line as usize).max(start);
    let key = (best.rel_path.clone(), start);
    if !seen.insert(key) {
        return None;
    }
    let tbuf = loader.load(&best.rel_path, denylist, manifest)?;
    let (snip, trunc) = format_symbol_snippet(&tbuf, start, end, start, max_lines, max_chars);
    let loc = format!("{}:{}-{}", best.rel_path, start + 1, end + 1);
    Some((snip, "heuristic", loc, trunc))
}

fn collect_import_lines(input: &ContextInput, limit: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut seen: HashSet<u32> = HashSet::new();
    let raw_lines: Vec<u32> = if let Some(reader) = &input.reader
        && let Ok(imps) = reader.imports(&input.rel_path)
        && !imps.is_empty()
    {
        imps.into_iter().map(|i| i.line).collect()
    } else {
        input.local_imports.iter().map(|i| i.line).collect()
    };
    for l in raw_lines {
        if !seen.insert(l) || (l as usize) >= input.buf.line_count() {
            continue;
        }
        lines.push(format_single_line(&input.buf, l as usize));
        if lines.len() >= limit {
            break;
        }
    }
    lines
}

fn collect_file_symbols(input: &ContextInput) -> Vec<ResolvedSymbol> {
    if let Some(reader) = &input.reader
        && let Ok(syms) = reader.symbols_in_file(&input.rel_path)
        && !syms.is_empty()
    {
        return syms.into_iter().map(Into::into).collect();
    }
    input
        .local_symbols
        .iter()
        .map(|s| ResolvedSymbol {
            id: None,
            name: s.name.clone(),
            qualified_name: s.qualified_name.clone(),
            owner_type: s.owner_type.clone(),
            kind: s.kind,
            is_declaration: s.is_declaration,
            start_line: s.start_line as usize,
            end_line: s.end_line as usize,
            signature: s.signature.clone(),
        })
        .collect()
}

fn collect_local_asm_constants(buf: &SourceBuffer, target_code: &str, limit: usize) -> Vec<String> {
    let mut out = Vec::new();
    for i in 0..buf.line_count().min(4000) {
        let t = buf.line(i).trim();
        let name = if let Some(rest) = t.strip_prefix("#define").map(str::trim_start) {
            rest.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').next()
        } else if let Some(rest) = t.strip_prefix(".equ").or_else(|| t.strip_prefix(".set")).map(str::trim_start) {
            rest.split(',').next().map(str::trim)
        } else {
            None
        };
        if let Some(n) = name
            && n.len() >= 2
            && target_code.contains(n)
        {
            out.push(format_single_line(buf, i));
            if out.len() >= limit {
                break;
            }
        }
    }
    out
}

/// Walks upward up to 30 lines from `start_line` to include preceding doc comments AND
/// attributes/decorators (`#[...]`, `@...`, `[[...]]`, `__attribute__`, `template<...>`).
fn expand_leading_docs_and_attrs(buf: &SourceBuffer, start_line: usize) -> usize {
    let mut cur = start_line.min(buf.line_count().saturating_sub(1));
    let mut steps = 0usize;
    let mut in_block = false;
    while cur > 0 && steps < 30 {
        let prev = cur - 1;
        let t = buf.line(prev).trim();
        if t.is_empty() {
            break;
        }
        let is_comment = in_block
            || t.starts_with("//")
            || t.starts_with("/*")
            || t.starts_with('*')
            || t.starts_with("*/")
            || t.ends_with("*/")
            || (buf.lang == LanguageId::Assembly && (t.starts_with(';') || t.starts_with('@') || t.starts_with('#')))
            || (matches!(buf.lang, LanguageId::Python | LanguageId::Bash) && t.starts_with('#'));
        let is_attr = t.starts_with("#[")
            || t.starts_with("[[")
            || (t.starts_with('@') && buf.lang != LanguageId::Assembly)
            || t.starts_with("__attribute__")
            || t.starts_with("template<")
            || t.starts_with("template <")
            || t.starts_with("extern \"");
        if is_comment || is_attr {
            if t.ends_with("*/") && !t.contains("/*") {
                in_block = true;
            }
            if t.contains("/*") {
                in_block = false;
            }
            cur = prev;
            steps += 1;
        } else {
            break;
        }
    }
    cur
}

fn format_single_line(buf: &SourceBuffer, idx: usize) -> String {
    let raw = buf.line(idx).trim_end_matches('\r');
    let clipped = if raw.len() > MAX_LINE_CHARS {
        format!("{} …[truncated]", crate::util::truncate_on_char_boundary(raw, MAX_LINE_CHARS))
    } else {
        raw.to_string()
    };
    let clean = text::sanitize_inline(&clipped);
    format!("L{}: {clean}", idx + 1)
}

fn format_lines_range(buf: &SourceBuffer, start: usize, end: usize, max_chars: usize) -> (String, bool) {
    let last = buf.line_count().saturating_sub(1);
    let s = start.min(last);
    let e = end.min(last).max(s);
    let mut out = String::new();
    for i in s..=e {
        let line = format!("{}\n", format_single_line(buf, i));
        if out.len() + line.len() > max_chars && !out.is_empty() {
            out.push_str(&format!("[... lines {}–{} omitted for budget ...]\n", i + 1, e + 1));
            return (out, true);
        }
        out.push_str(&line);
    }
    (out, false)
}

fn format_head_body(buf: &SourceBuffer, max_chars: usize) -> (String, usize, bool) {
    let total = buf.line_count();
    let mut out = String::new();
    let mut shown = 0usize;
    for i in 0..total {
        let line = format!("{}\n", format_single_line(buf, i));
        if out.len() + line.len() > max_chars && shown > 0 {
            return (out, shown, true);
        }
        out.push_str(&line);
        shown += 1;
    }
    (out, shown, false)
}

fn format_symbol_snippet(
    buf: &SourceBuffer,
    sym_start: usize,
    sym_end: usize,
    cursor_line: usize,
    max_lines: usize,
    max_chars: usize,
) -> (String, bool) {
    let last = buf.line_count().saturating_sub(1);
    let s = expand_leading_docs_and_attrs(buf, sym_start.min(last));
    let e = sym_end.min(last).max(s);
    let len = e - s + 1;
    if len <= max_lines {
        return format_lines_range(buf, s, e, max_chars);
    }
    // Giant symbol: include signature/head + cursor window + explicit omission markers.
    let head_end = (s + TARGET_HEAD_LINES - 1).min(e);
    let win_start = cursor_line.saturating_sub(TARGET_CURSOR_RADIUS).max(head_end + 1).min(e);
    let win_end = cursor_line.saturating_add(TARGET_CURSOR_RADIUS).min(e).max(win_start);
    let mut out = String::new();
    let mut truncated = true;
    for i in s..=head_end {
        let line = format!("{}\n", format_single_line(buf, i));
        if out.len() + line.len() > max_chars && !out.is_empty() {
            out.push_str(&format!("[... lines {}–{} omitted for budget ...]\n", i + 1, e + 1));
            return (out, true);
        }
        out.push_str(&line);
    }
    if win_start > head_end + 1 {
        out.push_str(&format!("[... lines {}–{} omitted ...]\n", head_end + 2, win_start));
    }
    if win_start <= e && win_start > head_end {
        for i in win_start..=win_end {
            let line = format!("{}\n", format_single_line(buf, i));
            if out.len() + line.len() > max_chars && !out.is_empty() {
                out.push_str(&format!("[... lines {}–{} omitted for budget ...]\n", i + 1, e + 1));
                return (out, true);
            }
            out.push_str(&line);
        }
        if win_end < e {
            out.push_str(&format!("[... lines {}–{} omitted ...]\n", win_end + 2, e + 1));
        } else if win_start == head_end + 1 {
            truncated = false;
        }
    } else if head_end < e {
        out.push_str(&format!("[... lines {}–{} omitted ...]\n", head_end + 2, e + 1));
    }
    (out, truncated)
}
