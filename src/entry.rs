//! Static, read-only entry-point discovery for `srcscope`.
//!
//! Discovers program entry points (`main`, `_start`, `Reset_Handler`, linker directives,
//! build-defined executables, manual pins, configured symbols, and heuristic call roots)
//! strictly by reading text files inside the workspace and querying the local index.
//! Nothing from an untrusted repository is ever executed.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use regex::Regex;
use serde::de::{Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use std::sync::LazyLock;

use crate::index::arena::Snapshot;
use crate::index::store::{IndexReader, StoredSymbol, is_interrupted_sqlite_error};
use crate::model::{LanguageId, SymbolKind};
use crate::nav::buffer::read_regular_text;
use crate::session::PinnedEntry;
use crate::syntax::languages;

/// Maximum number of manifest files read during one discovery pass.
pub const MAX_MANIFESTS: usize = 256;
/// Maximum byte size of a single manifest or linker script read by discovery.
pub const MAX_MANIFEST_BYTES: u64 = 256 * 1024;
/// Maximum byte size of a `compile_commands.json` database read by discovery.
pub const MAX_COMPILE_DB_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum number of `compile_commands.json` records deserialized per discovery pass.
pub const MAX_COMPILE_DB_RECORDS: usize = 200_000;
/// Maximum entries kept in a [`Discovery`] result.
pub const MAX_ENTRIES: usize = 200;
/// Maximum per-name unscoped lookup limit (truncation is surfaced in `Discovery::notes`).
pub const UNSCOPED_NAME_LIMIT: usize = 256;

const MAKE_MAX_DEPTH: usize = 8;
const MAKE_MAX_EXPAND_BYTES: usize = 64 * 1024;
const MAKE_MAX_FILE_WORK_BYTES: usize = 512 * 1024;
const MAKE_MAX_FILE_STEPS: usize = 4_096;
const MAKE_MAX_TARGETS: usize = 512;
const MAKE_MAX_SOURCES_PER_TARGET: usize = 512;
const MAKE_MAX_TOTAL_SOURCES: usize = 8_192;

const CMAKE_MAX_CALL_BYTES: usize = 16 * 1024;
const CMAKE_MAX_FILE_WORK_BYTES: usize = 512 * 1024;
const CMAKE_MAX_EXPAND_BYTES: usize = 4 * 1024;
const CMAKE_MAX_TARGETS: usize = 512;
const CMAKE_MAX_SOURCES_PER_TARGET: usize = 512;
const CMAKE_MAX_TOTAL_SOURCES: usize = 8_192;
const CMAKE_MAX_VAR_VALUES: usize = 512;
const CMAKE_MAX_EXPAND_ITEMS: usize = 16_384;

const BAZEL_MAX_BLOCK_BYTES: usize = 16 * 1024;
const BAZEL_MAX_FILE_WORK_BYTES: usize = 512 * 1024;
const BAZEL_MAX_TARGETS: usize = 512;
const BAZEL_MAX_SOURCES_PER_TARGET: usize = 512;
const BAZEL_MAX_TOTAL_SOURCES: usize = 8_192;

const MAX_COMPILE_DB_CANON_CALLS: usize = 1_024;
const MAX_COMPILE_DB_DIR_CACHE: usize = 4_096;

/// Fixed paths probed in order for `compile_commands.json` (first valid file wins).
pub const COMPILE_COMMANDS_CANDIDATES: [&str; 5] = [
    "compile_commands.json",
    "build/compile_commands.json",
    "out/compile_commands.json",
    "cmake-build-debug/compile_commands.json",
    "cmake-build-release/compile_commands.json",
];

/// Returns true for symbol kinds eligible as entry points (functions, methods, assembly labels).
pub fn is_entry_symbol_kind(kind: SymbolKind) -> bool {
    matches!(kind, SymbolKind::Function | SymbolKind::Method | SymbolKind::Label)
}

/// Stable definition identity independent of transient SQLite row IDs.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DefKey {
    pub rel_path: String,
    pub lang: LanguageId,
    pub qualified_name: String,
    pub name: String,
    pub kind: SymbolKind,
    /// 0-based definition line.
    pub line: u32,
    /// 0-based byte column of the symbol name.
    pub col: u32,
}

impl DefKey {
    pub fn from_stored(sym: &StoredSymbol) -> Self {
        DefKey {
            rel_path: sym.rel_path.clone(),
            lang: sym.lang,
            qualified_name: sym.qualified_name.clone(),
            name: sym.name.clone(),
            kind: sym.kind,
            line: sym.line,
            col: sym.col,
        }
    }
}

/// Where an entry-point signal came from.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum EntrySource {
    Pinned,
    Config,
    Linker { file: String },
    LinkFlag { file: String },
    Target { tool: &'static str, name: String },
    Language,
    CallRoot,
}

impl EntrySource {
    /// Priority tier (0 is highest).
    pub fn tier(&self) -> u8 {
        match self {
            EntrySource::Pinned => 0,
            EntrySource::Linker { .. } | EntrySource::LinkFlag { .. } | EntrySource::Config => 1,
            EntrySource::Target { .. } => 2,
            EntrySource::Language => 3,
            EntrySource::CallRoot => 4,
        }
    }

    pub fn tag(&self) -> String {
        match self {
            EntrySource::Pinned => "pinned".into(),
            EntrySource::Config => "config".into(),
            EntrySource::Linker { file } => format!("ld: {}", file_basename(file)),
            EntrySource::LinkFlag { file } => format!("flag: {}", file_basename(file)),
            EntrySource::Target { tool, name } => format!("{tool}: {name}"),
            EntrySource::Language => "lang".into(),
            EntrySource::CallRoot => "call root".into(),
        }
    }
}

/// Stable identity of an [`EntryPoint`] row across picker refreshes.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum EntryId {
    Resolved(DefKey),
    FileOnly { rel_path: String, name: String },
    Unresolved { rel_path: String, line: u32, name: String, from_pin: bool },
}

/// Concrete resolution state of an [`EntryPoint`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EntryKind {
    /// Resolved callable definition in the index (Function, Method, or Label).
    Resolved { def: DefKey, symbol_id: Option<i64> },
    /// File-level entry with no function definition (for example, an npm script).
    FileOnly { rel_path: String, lang: LanguageId, name: String },
    /// Unresolved linker `ENTRY(...)` directive or stale/ambiguous manual pin.
    Unresolved { rel_path: String, line: u32, col: u32, name: String, from_pin: bool, ambiguous: bool },
}

/// One discovered entry point candidate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntryPoint {
    pub kind: EntryKind,
    /// Number of outgoing call/branch sites recorded inside this definition (`0` in partial mode).
    pub call_sites: usize,
    pub sources: Vec<EntrySource>,
    /// True when the file is listed in `compile_commands.json` (ranking hint only).
    pub in_build: bool,
    pub is_test: bool,
}

impl EntryPoint {
    pub fn name(&self) -> &str {
        match &self.kind {
            EntryKind::Resolved { def, .. } => &def.name,
            EntryKind::FileOnly { name, .. } => name,
            EntryKind::Unresolved { name, .. } => name,
        }
    }

    pub fn rel_path(&self) -> &str {
        match &self.kind {
            EntryKind::Resolved { def, .. } => &def.rel_path,
            EntryKind::FileOnly { rel_path, .. } => rel_path,
            EntryKind::Unresolved { rel_path, .. } => rel_path,
        }
    }

    pub fn line(&self) -> u32 {
        match &self.kind {
            EntryKind::Resolved { def, .. } => def.line,
            EntryKind::FileOnly { .. } => 0,
            EntryKind::Unresolved { line, .. } => *line,
        }
    }

    pub fn col(&self) -> u32 {
        match &self.kind {
            EntryKind::Resolved { def, .. } => def.col,
            EntryKind::FileOnly { .. } => 0,
            EntryKind::Unresolved { col, .. } => *col,
        }
    }

    pub fn def_key(&self) -> Option<&DefKey> {
        match &self.kind {
            EntryKind::Resolved { def, .. } => Some(def),
            _ => None,
        }
    }

    pub fn stable_id(&self) -> EntryId {
        match &self.kind {
            EntryKind::Resolved { def, .. } => EntryId::Resolved(def.clone()),
            EntryKind::FileOnly { rel_path, name, .. } => {
                EntryId::FileOnly { rel_path: rel_path.clone(), name: name.clone() }
            }
            EntryKind::Unresolved { rel_path, line, name, from_pin, .. } => {
                EntryId::Unresolved { rel_path: rel_path.clone(), line: *line, name: name.clone(), from_pin: *from_pin }
            }
        }
    }

    pub fn is_pinned(&self) -> bool {
        self.sources.iter().any(|s| matches!(s, EntrySource::Pinned))
    }

    /// True when this entry can be selected automatically by `:entry-flow` or `g p`.
    /// Manual pins always override the test heuristic; unpinned tests stay excluded.
    pub fn is_eligible_for_auto(&self) -> bool {
        self.def_key().is_some() && (!self.is_test || self.is_pinned())
    }

    /// Best (lowest numeric) priority tier across all merged sources.
    pub fn tier(&self) -> u8 {
        self.sources.iter().map(EntrySource::tier).min().unwrap_or(4)
    }

    /// Human-readable tags summarizing all merged sources plus status markers.
    pub fn tags_label(&self) -> String {
        let mut tags: Vec<String> = Vec::new();
        let mut sorted: Vec<&EntrySource> = self.sources.iter().collect();
        sorted.sort_by_key(|s| (s.tier(), s.tag()));
        for src in sorted {
            let tag = src.tag();
            if !tags.contains(&tag) {
                tags.push(tag);
            }
        }
        if let EntryKind::Unresolved { ambiguous, .. } = &self.kind {
            let status = if *ambiguous { "ambiguous" } else { "unresolved" };
            tags.push(status.into());
        } else if matches!(self.kind, EntryKind::FileOnly { .. }) {
            tags.push("file".into());
        }
        if self.is_test {
            tags.push("test".into());
        }
        if self.in_build {
            tags.push("in build".into());
        }
        tags.join(", ")
    }
}

/// Inputs for one static discovery job.
pub struct DiscoverInput {
    pub root: PathBuf,
    pub files: Arc<Vec<Arc<str>>>,
    pub reader: IndexReader,
    /// When `Some`, runs fast single-pass partial discovery against the in-memory arena
    /// snapshot without issuing unindexed SQLite scans or call-root aggregation.
    pub arena_snapshot: Option<Snapshot>,
    pub pins: Vec<PinnedEntry>,
    pub config_symbols: Vec<String>,
}

/// Output of [`discover`].
#[derive(Clone, Debug)]
pub struct Discovery {
    pub entries: Vec<EntryPoint>,
    pub notes: Vec<String>,
    pub partial: bool,
    pub truncated: bool,
}

/// Result of resolving a [`PinnedEntry`] or [`DefKey`] strictly within its own file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileDefMatch {
    Found(DefKey, Option<i64>),
    Ambiguous,
    Missing,
}

/// Validates that `rel_path` is a relative, non-escaping regular file inside `root`.
/// Returns its canonical path when valid.
pub fn confined_workspace_file(root: &Path, rel_path: &str) -> Option<PathBuf> {
    let canon_root = root.canonicalize().ok()?;
    confined_file_with_root(&canon_root, rel_path)
}

fn confined_file_with_root(canon_root: &Path, rel_path: &str) -> Option<PathBuf> {
    if rel_path.is_empty() {
        return None;
    }
    let p = Path::new(rel_path);
    if p.is_absolute() {
        return None;
    }
    for comp in p.components() {
        if !matches!(comp, Component::Normal(_)) {
            return None;
        }
    }
    let canon = canon_root.join(p).canonicalize().ok()?;
    if canon.starts_with(canon_root) && canon.is_file() { Some(canon) } else { None }
}

fn read_confined_text(canon_root: &Path, rel_path: &str, max_bytes: u64) -> Option<String> {
    let canon = confined_file_with_root(canon_root, rel_path)?;
    let (bytes, _) = read_regular_text(&canon, max_bytes).ok()??;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

// ---------------------------------------------------------------------------
// Well-known entry names
// ---------------------------------------------------------------------------

const C_CPP_NAMES: &[&str] =
    &["wmain", "WinMain", "wWinMain", "DllMain", "efi_main", "app_main", "kmain", "start_kernel", "init_module"];
const NATIVE_RUST_NAMES: &[&str] = &["_start", "_reset", "_entry", "Reset_Handler", "reset_handler"];
const ASM_ONLY_NAMES: &[&str] = &["start", "entry", "reset"];

const C_CPP_LANGS: &[LanguageId] = &[LanguageId::C, LanguageId::Cpp];
const NATIVE_RUST_LANGS: &[LanguageId] = &[LanguageId::C, LanguageId::Cpp, LanguageId::Assembly, LanguageId::Rust];
const ASM_ONLY_LANGS: &[LanguageId] = &[LanguageId::Assembly];

fn well_known_allowed(name: &str, lang: LanguageId) -> bool {
    if name == "main" {
        return lang.is_indexed();
    }
    if C_CPP_NAMES.contains(&name) {
        return matches!(lang, LanguageId::C | LanguageId::Cpp);
    }
    if NATIVE_RUST_NAMES.contains(&name) {
        return matches!(lang, LanguageId::C | LanguageId::Cpp | LanguageId::Assembly | LanguageId::Rust);
    }
    if ASM_ONLY_NAMES.contains(&name) {
        return lang == LanguageId::Assembly;
    }
    false
}

fn well_known_names() -> impl Iterator<Item = &'static str> {
    std::iter::once("main")
        .chain(C_CPP_NAMES.iter().copied())
        .chain(NATIVE_RUST_NAMES.iter().copied())
        .chain(ASM_ONLY_NAMES.iter().copied())
}

// ---------------------------------------------------------------------------
// Test classification
// ---------------------------------------------------------------------------

/// Heuristic test/example/benchmark/fuzz classification.
pub fn is_test_entry(rel_path: &str, name: &str, qualified_name: &str) -> bool {
    let normalized = rel_path.replace('\\', "/");
    for seg in normalized.split('/') {
        let low = seg.to_ascii_lowercase();
        if matches!(
            low.as_str(),
            "test" | "tests" | "testing" | "testdata" | "example" | "examples" | "bench" | "benches" | "fuzz"
        ) {
            return true;
        }
    }
    let base = file_basename(&normalized);
    let base_low = base.to_ascii_lowercase();
    if base_low.starts_with("test_") && base_low.ends_with(".py") {
        return true;
    }
    if base.ends_with("Test.java") || base.ends_with("Tests.java") {
        return true;
    }
    if let Some((stem, _ext)) = base_low.rsplit_once('.')
        && (stem.ends_with("_test") || stem.ends_with(".test") || stem.ends_with(".spec"))
    {
        return true;
    }
    if name.starts_with("test_") || name.starts_with("Test") || name.starts_with("Benchmark") {
        return true;
    }
    // Rust inline `mod tests { fn ... }` qualifies symbols as `tests::...` or `...::tests::...`.
    if qualified_name.rsplit("::").skip(1).any(|seg| seg == "tests" || seg == "test") {
        return true;
    }
    false
}

// ---------------------------------------------------------------------------
// Pure text parsers (no filesystem access)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkerEntry {
    pub symbol: String,
    /// 0-based line number of the `ENTRY(...)` directive.
    pub line: u32,
    /// 0-based byte column of the `ENTRY(...)` directive.
    pub col: u32,
}

static LINKER_ENTRY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bENTRY\s*\(\s*([A-Za-z_.$][A-Za-z0-9_.$]*)\s*\)").unwrap());

/// Strips `/* ... */` block comments while preserving exact newlines and byte column offsets.
fn strip_c_block_comments_preserving_offsets(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let mut in_comment = false;
    while i < bytes.len() {
        if in_comment {
            if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                out.push(b' ');
                out.push(b' ');
                i += 2;
                in_comment = false;
            } else if bytes[i] == b'\n' {
                out.push(b'\n');
                i += 1;
            } else {
                out.push(b' ');
                i += 1;
            }
        } else if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            out.push(b' ');
            out.push(b' ');
            i += 2;
            in_comment = true;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parses the first literal `ENTRY(symbol)` directive in a linker script.
pub fn parse_linker_script(src: &str) -> Option<LinkerEntry> {
    let cleaned = strip_c_block_comments_preserving_offsets(src);
    for (idx, line) in cleaned.lines().enumerate() {
        if let Some(caps) = LINKER_ENTRY_RE.captures(line)
            && let (Some(whole), Some(sym)) = (caps.get(0), caps.get(1))
        {
            return Some(LinkerEntry {
                symbol: sym.as_str().to_string(),
                line: u32::try_from(idx).unwrap_or(0),
                col: u32::try_from(whole.start()).unwrap_or(0),
            });
        }
    }
    None
}

fn join_backslash_continuations(src: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for raw in src.lines() {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if let Some(prefix) = line.strip_suffix('\\') {
            cur.push_str(prefix);
            cur.push(' ');
        } else {
            cur.push_str(line);
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn strip_hash_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut quote: Option<u8> = None;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && q == b'"' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
        } else {
            match b {
                b'\'' | b'"' => quote = Some(b),
                b'#' => return &line[..i],
                _ => {}
            }
        }
        i += 1;
    }
    line
}

fn is_valid_entry_ident(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > 128 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_alphabetic() || first == b'_' || first == b'.' || first == b'$') {
        return false;
    }
    bytes.iter().all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'$'))
}

/// Extracts entry symbols from linker flags (`-Wl,-e,SYM`, `--entry=SYM`, etc.) in Make/CMake.
pub fn parse_link_flags(src: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for logical in join_backslash_continuations(src) {
        let line = strip_hash_comment(&logical);
        let has_link_context = line.contains("LDFLAGS")
            || line.contains("LINKFLAGS")
            || line.contains("-Wl,")
            || line.contains("-nostartfiles")
            || line.split_whitespace().any(|t| t == "-T" || t.starts_with("-T"));

        // Split on whitespace and CMake parens/quotes so flags inside `target_link_options(...)` match.
        let tokens: Vec<&str> = line
            .split(|c: char| c.is_ascii_whitespace() || matches!(c, '(' | ')' | '"' | '\'' | ';'))
            .filter(|t| !t.is_empty())
            .collect();

        let mut i = 0;
        while i < tokens.len() {
            let tok = tokens[i];
            if let Some(rest) = tok.strip_prefix("-Wl,") {
                let parts: Vec<&str> = rest.split(',').collect();
                let mut j = 0;
                while j < parts.len() {
                    if let Some(sym) = parts[j].strip_prefix("--entry=") {
                        push_valid_ident(sym, &mut seen, &mut out);
                    } else if (parts[j] == "-e" || parts[j] == "--entry") && j + 1 < parts.len() {
                        push_valid_ident(parts[j + 1], &mut seen, &mut out);
                        j += 1;
                    } else if let Some(sym) = parts[j].strip_prefix("-e")
                        && !sym.is_empty()
                    {
                        push_valid_ident(sym, &mut seen, &mut out);
                    }
                    j += 1;
                }
            } else if let Some(sym) = tok.strip_prefix("--entry=") {
                push_valid_ident(sym, &mut seen, &mut out);
            } else if (tok == "--entry" || (tok == "-e" && has_link_context)) && i + 1 < tokens.len() {
                push_valid_ident(tokens[i + 1], &mut seen, &mut out);
                i += 1;
            }
            i += 1;
        }
    }
    out
}

fn push_valid_ident(raw: &str, seen: &mut HashSet<String>, out: &mut Vec<String>) {
    let s = raw.trim_matches(|c| matches!(c, '"' | '\'' | ',' | ';'));
    if !s.contains('$') && is_valid_entry_ident(s) && seen.insert(s.to_string()) {
        out.push(s.to_string());
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TargetSpec {
    pub name: String,
    pub sources: Vec<String>,
}

struct MakeBudget {
    work_bytes: usize,
    steps: usize,
}

impl MakeBudget {
    fn new() -> Self {
        MakeBudget { work_bytes: 0, steps: 0 }
    }

    fn charge(&mut self, bytes: usize) -> bool {
        self.steps = self.steps.saturating_add(1);
        self.work_bytes = self.work_bytes.saturating_add(bytes);
        self.steps <= MAKE_MAX_FILE_STEPS && self.work_bytes <= MAKE_MAX_FILE_WORK_BYTES
    }

    fn exhausted(&self) -> bool {
        self.steps > MAKE_MAX_FILE_STEPS || self.work_bytes > MAKE_MAX_FILE_WORK_BYTES
    }

    fn remaining_bytes(&self) -> usize {
        if self.exhausted() { 0 } else { MAKE_MAX_FILE_WORK_BYTES.saturating_sub(self.work_bytes) }
    }
}

fn expand_make_value(input: &str, vars: &HashMap<String, String>, depth: usize, budget: &mut MakeBudget) -> String {
    if depth >= MAKE_MAX_DEPTH || !budget.charge(input.len()) {
        return crate::util::truncate_on_char_boundary(input, MAKE_MAX_EXPAND_BYTES).to_string();
    }
    if !input.contains('$') {
        return crate::util::truncate_on_char_boundary(input, MAKE_MAX_EXPAND_BYTES).to_string();
    }
    let bytes = input.as_bytes();
    let matches = precompute_matching_delims(bytes);
    let mut out = String::with_capacity(input.len().min(MAKE_MAX_EXPAND_BYTES));
    let mut i = 0;
    while i < bytes.len() {
        if out.len() >= MAKE_MAX_EXPAND_BYTES {
            break;
        }
        if bytes[i] == b'$' && i + 1 < bytes.len() {
            let next = bytes[i + 1];
            if next == b'$' {
                out.push('$');
                i += 2;
                continue;
            }
            if (next == b'(' || next == b'{')
                && let Some(end) = matching_delim(&matches, i + 1)
            {
                let inner = &input[i + 2..end];
                // Never evaluate GNU make functions (any whitespace in `$(func arg)`).
                if inner.chars().any(char::is_whitespace) || budget.exhausted() {
                    let avail = MAKE_MAX_EXPAND_BYTES.saturating_sub(out.len());
                    out.push_str(crate::util::truncate_on_char_boundary(&input[i..=end], avail));
                    i = end + 1;
                    continue;
                }
                // Optional suffix substitution `$(VAR:from=to)`.
                let (var_name, subst) = match inner.split_once(':') {
                    Some((v, sub)) => match sub.split_once('=') {
                        Some((from, to)) => (v.trim(), Some((from, to))),
                        None => (inner.trim(), None),
                    },
                    None => (inner.trim(), None),
                };
                if let Some(raw_val) = vars.get(var_name) {
                    let expanded = expand_make_value(raw_val, vars, depth + 1, budget);
                    let avail = MAKE_MAX_EXPAND_BYTES.saturating_sub(out.len());
                    match subst {
                        Some((from, to)) => {
                            let replaced = apply_make_suffix_subst(&expanded, from, to, avail, budget);
                            out.push_str(&replaced);
                        }
                        None => {
                            out.push_str(crate::util::truncate_on_char_boundary(&expanded, avail));
                        }
                    }
                } else {
                    // Leave unknown variable unexpanded so downstream rule skips `$`.
                    let avail = MAKE_MAX_EXPAND_BYTES.saturating_sub(out.len());
                    out.push_str(crate::util::truncate_on_char_boundary(&input[i..=end], avail));
                }
                i = end + 1;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap_or('\0');
        if out.len().saturating_add(ch.len_utf8()) > MAKE_MAX_EXPAND_BYTES {
            break;
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn precompute_matching_delims(bytes: &[u8]) -> Vec<u32> {
    let mut matches = vec![0u32; bytes.len()];
    let mut paren_stack: Vec<usize> = Vec::new();
    let mut brace_stack: Vec<usize> = Vec::new();
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'(' => paren_stack.push(i),
            b')' => {
                if let Some(open) = paren_stack.pop()
                    && let Ok(end) = u32::try_from(i)
                {
                    matches[open] = end;
                }
            }
            b'{' => brace_stack.push(i),
            b'}' => {
                if let Some(open) = brace_stack.pop()
                    && let Ok(end) = u32::try_from(i)
                {
                    matches[open] = end;
                }
            }
            _ => {}
        }
    }
    matches
}

fn matching_delim(matches: &[u32], open_idx: usize) -> Option<usize> {
    matches.get(open_idx).map(|&end| end as usize).filter(|&end| end > open_idx)
}

fn apply_make_suffix_subst(val: &str, from: &str, to: &str, max_bytes: usize, budget: &mut MakeBudget) -> String {
    let cap = max_bytes.min(budget.remaining_bytes());
    if cap == 0 {
        return String::new();
    }
    let mut out = String::with_capacity(val.len().min(cap));
    for (idx, w) in val.split_whitespace().enumerate() {
        if out.len() >= cap {
            break;
        }
        if idx > 0 {
            if out.len() + 1 > cap {
                break;
            }
            out.push(' ');
        }
        let avail = cap - out.len();
        if let Some(stem) = w.strip_suffix(from) {
            let stem_part = crate::util::truncate_on_char_boundary(stem, avail);
            out.push_str(stem_part);
            if stem_part.len() < stem.len() {
                break;
            }
            let rem = cap - out.len();
            let to_part = crate::util::truncate_on_char_boundary(to, rem);
            out.push_str(to_part);
            if to_part.len() < to.len() {
                break;
            }
        } else {
            let part = crate::util::truncate_on_char_boundary(w, avail);
            out.push_str(part);
            if part.len() < w.len() {
                break;
            }
        }
    }
    let _ = budget.charge(out.len());
    out
}

const MAKE_SOURCE_EXTS: &[&str] = &[".c", ".cc", ".cpp", ".cxx", ".S", ".s", ".asm"];

fn is_make_source_file(tok: &str) -> bool {
    MAKE_SOURCE_EXTS.iter().any(|ext| tok.ends_with(ext))
}

fn is_phony_make_target(name: &str) -> bool {
    name.starts_with('.')
        || name.contains('%')
        || name.contains('/')
        || name.ends_with(".o")
        || name.ends_with(".a")
        || name.ends_with(".so")
        || name.ends_with(".d")
        || matches!(
            name,
            "all" | "clean" | "distclean" | "install" | "uninstall" | "check" | "test" | "tests" | "help" | "default"
        )
}

fn parse_make_assignment(line: &str) -> Option<(&str, &str, &str)> {
    // Recipe lines start with a tab.
    if line.starts_with('\t') {
        return None;
    }
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b':' {
            if bytes.get(i + 1) == Some(&b'=') {
                return Some((line[..i].trim(), ":=", line[i + 2..].trim()));
            }
            if bytes.get(i + 1) == Some(&b':') && bytes.get(i + 2) == Some(&b'=') {
                return Some((line[..i].trim(), "::=", line[i + 3..].trim()));
            }
            // A rule (`target: prereq`), not an assignment.
            return None;
        }
        if bytes[i] == b'+' && bytes.get(i + 1) == Some(&b'=') {
            return Some((line[..i].trim(), "+=", line[i + 2..].trim()));
        }
        if bytes[i] == b'?' && bytes.get(i + 1) == Some(&b'=') {
            return Some((line[..i].trim(), "?=", line[i + 2..].trim()));
        }
        if bytes[i] == b'=' {
            return Some((line[..i].trim(), "=", line[i + 1..].trim()));
        }
        i += 1;
    }
    None
}

fn map_make_prereq_to_sources(tok: &str, dir: &str, files_set: &HashSet<&str>) -> Vec<String> {
    if tok.contains('$') || tok.is_empty() {
        return Vec::new();
    }
    let clean = tok.strip_prefix("./").unwrap_or(tok);
    if is_make_source_file(clean) {
        let rel = join_rel(dir, clean);
        if files_set.contains(rel.as_str()) {
            return vec![rel];
        }
        return Vec::new();
    }
    if let Some(stem) = clean.strip_suffix(".o") {
        let mut found = Vec::new();
        for ext in MAKE_SOURCE_EXTS {
            let candidate = join_rel(dir, &format!("{stem}{ext}"));
            if files_set.contains(candidate.as_str()) {
                found.push(candidate);
            }
        }
        return found;
    }
    Vec::new()
}

/// Pure Makefile executable target parser (`*_PROGRAMS` + explicit `prog: a.o b.o` rules).
pub fn parse_makefile_programs(src: &str, dir: &str, files_set: &HashSet<&str>) -> Vec<TargetSpec> {
    let logical = join_backslash_continuations(src);
    let mut vars: HashMap<String, String> = HashMap::new();
    let mut raw_rules: Vec<(String, String)> = Vec::new();
    let mut budget = MakeBudget::new();

    for line_full in &logical {
        let line = strip_hash_comment(line_full);
        if line.trim().is_empty() || line.starts_with('\t') {
            continue;
        }
        if let Some((lhs, op, rhs)) = parse_make_assignment(line) {
            if lhs.is_empty() || lhs.contains(char::is_whitespace) || lhs.contains('$') {
                continue;
            }
            match op {
                ":=" | "::=" => {
                    let expanded = if rhs.contains('$') {
                        expand_make_value(rhs, &vars, 0, &mut budget)
                    } else {
                        crate::util::truncate_on_char_boundary(rhs, MAKE_MAX_EXPAND_BYTES).to_string()
                    };
                    vars.insert(lhs.to_string(), expanded);
                }
                "=" => {
                    vars.insert(
                        lhs.to_string(),
                        crate::util::truncate_on_char_boundary(rhs, MAKE_MAX_EXPAND_BYTES).to_string(),
                    );
                }
                "?=" => {
                    vars.entry(lhs.to_string())
                        .or_insert_with(|| crate::util::truncate_on_char_boundary(rhs, MAKE_MAX_EXPAND_BYTES).into());
                }
                "+=" => {
                    let entry = vars.entry(lhs.to_string()).or_default();
                    if entry.len() < MAKE_MAX_EXPAND_BYTES && !rhs.is_empty() {
                        if !entry.is_empty() {
                            entry.push(' ');
                        }
                        let avail = MAKE_MAX_EXPAND_BYTES.saturating_sub(entry.len());
                        entry.push_str(crate::util::truncate_on_char_boundary(rhs, avail));
                    }
                }
                _ => {}
            }
        } else if let Some((lhs, rhs)) = line.split_once(':') {
            // Skip double-colon or static pattern rules with another `:`.
            let rhs = rhs.strip_prefix(':').unwrap_or(rhs);
            let target = lhs.trim();
            if !target.is_empty() && !target.contains('=') {
                raw_rules.push((target.to_string(), rhs.trim().to_string()));
            }
        }
    }

    let mut targets: HashMap<String, (Vec<String>, HashSet<String>)> = HashMap::new();
    let mut total_sources = 0usize;

    // 1. Automake-style `*_PROGRAMS` with `<canon>_SOURCES`.
    let mut program_keys: Vec<String> = vars.keys().filter(|k| k.ends_with("_PROGRAMS")).cloned().collect();
    program_keys.sort();
    for key in program_keys {
        if total_sources >= MAKE_MAX_TOTAL_SOURCES {
            break;
        }
        let Some(val) = vars.get(&key) else { continue };
        let expanded = expand_make_value(val, &vars, 0, &mut budget);
        if expanded.contains('$') {
            continue;
        }
        for prog in expanded.split_whitespace() {
            if total_sources >= MAKE_MAX_TOTAL_SOURCES {
                break;
            }
            if targets.len() >= MAKE_MAX_TARGETS && !targets.contains_key(prog) {
                continue;
            }
            let canon: String = prog.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
            let src_key = format!("{canon}_SOURCES");
            let Some(src_raw) = vars.get(&src_key) else { continue };
            let src_exp = expand_make_value(src_raw, &vars, 0, &mut budget);
            if src_exp.contains('$') {
                continue;
            }
            let (srcs, seen) = targets.entry(prog.to_string()).or_default();
            for tok in src_exp.split_whitespace() {
                if srcs.len() >= MAKE_MAX_SOURCES_PER_TARGET || total_sources >= MAKE_MAX_TOTAL_SOURCES {
                    break;
                }
                for rel in map_make_prereq_to_sources(tok, dir, files_set) {
                    if srcs.len() >= MAKE_MAX_SOURCES_PER_TARGET || total_sources >= MAKE_MAX_TOTAL_SOURCES {
                        break;
                    }
                    if seen.insert(rel.clone()) {
                        srcs.push(rel);
                        total_sources += 1;
                    }
                }
            }
        }
    }

    // 2. Explicit rules `prog: a.o b.o`.
    for (raw_target, raw_prereqs) in raw_rules {
        if total_sources >= MAKE_MAX_TOTAL_SOURCES {
            break;
        }
        let target_exp =
            if raw_target.contains('$') { expand_make_value(&raw_target, &vars, 0, &mut budget) } else { raw_target };
        let prereqs_exp = if raw_prereqs.contains('$') {
            expand_make_value(&raw_prereqs, &vars, 0, &mut budget)
        } else {
            raw_prereqs
        };
        if target_exp.contains('$') || prereqs_exp.contains('$') {
            continue;
        }
        let prereqs_no_order_only = prereqs_exp.split('|').next().unwrap_or("");
        let mut resolved = Vec::new();
        let mut resolved_seen = HashSet::new();
        for tok in prereqs_no_order_only.split_whitespace() {
            if resolved.len() >= MAKE_MAX_SOURCES_PER_TARGET {
                break;
            }
            for rel in map_make_prereq_to_sources(tok, dir, files_set) {
                if resolved.len() >= MAKE_MAX_SOURCES_PER_TARGET {
                    break;
                }
                if resolved_seen.insert(rel.clone()) {
                    resolved.push(rel);
                }
            }
        }
        if resolved.is_empty() {
            continue;
        }
        for t in target_exp.split_whitespace() {
            if total_sources >= MAKE_MAX_TOTAL_SOURCES {
                break;
            }
            let clean_t = t.strip_prefix("./").unwrap_or(t);
            if is_phony_make_target(clean_t) {
                continue;
            }
            if targets.len() >= MAKE_MAX_TARGETS && !targets.contains_key(clean_t) {
                continue;
            }
            let (srcs, seen) = targets.entry(clean_t.to_string()).or_default();
            for rel in &resolved {
                if srcs.len() >= MAKE_MAX_SOURCES_PER_TARGET || total_sources >= MAKE_MAX_TOTAL_SOURCES {
                    break;
                }
                if seen.insert(rel.clone()) {
                    srcs.push(rel.clone());
                    total_sources += 1;
                }
            }
        }
    }

    let mut out: Vec<TargetSpec> = targets
        .into_iter()
        .filter(|(_, (srcs, _))| !srcs.is_empty())
        .map(|(name, (sources, _))| TargetSpec { name, sources })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

enum CmakeExpanded<'a> {
    Slice(&'a [String]),
    Single(String),
    Borrowed(&'a str),
    Empty,
}

/// Parses CMake `set(V ...)` and `add_executable(NAME src...)` declarations.
pub fn parse_cmake_executables(src: &str, dir: &str) -> Vec<TargetSpec> {
    let mut stripped = String::with_capacity(src.len().saturating_add(1));
    for line in src.lines() {
        stripped.push_str(strip_hash_comment(line));
        stripped.push('\n');
    }
    let mut vars: HashMap<String, Vec<String>> = HashMap::new();
    let mut out = Vec::new();
    let mut scan_budget = CMAKE_MAX_FILE_WORK_BYTES;
    let mut expand_items = 0usize;
    let mut total_sources = 0usize;

    // Scan `set(...)` and `add_executable(...)` invocations across lines.
    let bytes = stripped.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if out.len() >= CMAKE_MAX_TARGETS
            || total_sources >= CMAKE_MAX_TOTAL_SOURCES
            || expand_items >= CMAKE_MAX_EXPAND_ITEMS
            || scan_budget == 0
        {
            break;
        }
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let cmd = &stripped[start..i];
            let is_set = cmd.eq_ignore_ascii_case("set");
            let is_add_exec = !is_set && cmd.eq_ignore_ascii_case("add_executable");
            if !is_set && !is_add_exec {
                continue;
            }
            let mut j = i;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'(' {
                let max_scan = CMAKE_MAX_CALL_BYTES.min(scan_budget);
                let (found, scanned) = find_cmake_closing_paren(bytes, j, max_scan);
                scan_budget = scan_budget.saturating_sub(scanned);
                let Some(end) = found else {
                    i = j + 1;
                    continue;
                };
                let body = &stripped[j + 1..end];
                let toks = tokenize_cmake_args(body);
                if is_set {
                    if let Some((var, rest)) = toks.split_first()
                        && !var.contains('$')
                    {
                        // Stop before CACHE / PARENT_SCOPE keywords.
                        let vals: Vec<String> = rest
                            .iter()
                            .take_while(|t| !matches!(t.as_str(), "CACHE" | "PARENT_SCOPE" | "FORCE"))
                            .take(CMAKE_MAX_VAR_VALUES)
                            .cloned()
                            .collect();
                        vars.insert(var.clone(), vals);
                    }
                } else if !toks.is_empty() {
                    let name = &toks[0];
                    let rest = &toks[1..];
                    if !name.contains('$')
                        && !rest.iter().any(|t| matches!(t.as_str(), "ALIAS" | "IMPORTED" | "INTERFACE"))
                    {
                        let mut sources = Vec::new();
                        let mut seen_sources = HashSet::new();
                        'tok_loop: for tok in rest {
                            if matches!(tok.as_str(), "WIN32" | "MACOSX_BUNDLE" | "EXCLUDE_FROM_ALL") {
                                continue;
                            }
                            let expanded = expand_cmake_one_level(tok, &vars);
                            let mut push_src = |s: &str| -> bool {
                                expand_items += 1;
                                if expand_items > CMAKE_MAX_EXPAND_ITEMS {
                                    return false;
                                }
                                if s.contains('$') || s.is_empty() || s.len() > CMAKE_MAX_EXPAND_BYTES {
                                    return true;
                                }
                                let rel = join_rel(dir, s.strip_prefix("./").unwrap_or(s));
                                if rel.is_empty() {
                                    return true;
                                }
                                if seen_sources.insert(rel.clone()) {
                                    sources.push(rel);
                                    total_sources += 1;
                                }
                                sources.len() < CMAKE_MAX_SOURCES_PER_TARGET && total_sources < CMAKE_MAX_TOTAL_SOURCES
                            };
                            match expanded {
                                CmakeExpanded::Slice(slice) => {
                                    for item in slice {
                                        if !push_src(item) {
                                            break 'tok_loop;
                                        }
                                    }
                                }
                                CmakeExpanded::Single(s) => {
                                    if !push_src(&s) {
                                        break 'tok_loop;
                                    }
                                }
                                CmakeExpanded::Borrowed(s) => {
                                    if !push_src(s) {
                                        break 'tok_loop;
                                    }
                                }
                                CmakeExpanded::Empty => {}
                            }
                        }
                        if !sources.is_empty() {
                            out.push(TargetSpec { name: name.clone(), sources });
                        }
                    }
                }
                i = end + 1;
                continue;
            }
        } else {
            i += 1;
        }
    }
    out
}

fn find_cmake_closing_paren(bytes: &[u8], open_idx: usize, max_bytes: usize) -> (Option<usize>, usize) {
    let limit = open_idx.saturating_add(max_bytes).min(bytes.len());
    let mut depth = 0usize;
    let mut in_quote = false;
    let mut i = open_idx;
    while i < limit {
        let b = bytes[i];
        if in_quote {
            if b == b'\\' && i + 1 < limit {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_quote = false;
            }
        } else {
            match b {
                b'"' => in_quote = true,
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        return (Some(i), i - open_idx + 1);
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    (None, i - open_idx)
}

fn tokenize_cmake_args(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = body.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b';') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        if bytes[i] == b'"' {
            i += 1;
            let mut s = String::new();
            while i < bytes.len() && bytes[i] != b'"' {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 1;
                }
                let ch = body[i..].chars().next().unwrap_or('\0');
                s.push(ch);
                i += ch.len_utf8();
            }
            if i < bytes.len() && bytes[i] == b'"' {
                i += 1;
            }
            out.push(s);
        } else {
            let start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b';' {
                i += 1;
            }
            out.push(body[start..i].to_string());
        }
    }
    out
}

fn expand_cmake_one_level<'a>(tok: &'a str, vars: &'a HashMap<String, Vec<String>>) -> CmakeExpanded<'a> {
    if let Some(inner) = tok.strip_prefix("${").and_then(|s| s.strip_suffix('}'))
        && !inner.is_empty()
        && !inner.contains('$')
        && !inner.contains('{')
        && !inner.contains('}')
    {
        return match vars.get(inner) {
            Some(vals) => CmakeExpanded::Slice(vals.as_slice()),
            None => CmakeExpanded::Empty,
        };
    }
    if !tok.contains("${") {
        return CmakeExpanded::Borrowed(tok);
    }
    // Single left-to-right pass over inline `${VAR}` references (strictly one-level,
    // never re-scanning substituted output, and capped at `CMAKE_MAX_EXPAND_BYTES`).
    let bytes = tok.as_bytes();
    let mut out = String::with_capacity(tok.len().min(CMAKE_MAX_EXPAND_BYTES));
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' && bytes.get(i + 1) == Some(&b'{') {
            let name_start = i + 2;
            let mut j = name_start;
            while j < bytes.len() && bytes[j] != b'}' && bytes[j] != b'$' && bytes[j] != b'{' {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'}' && j > name_start {
                let var_name = &tok[name_start..j];
                if let Some(vals) = vars.get(var_name)
                    && vals.len() == 1
                {
                    let val = &vals[0];
                    if out.len().saturating_add(val.len()) > CMAKE_MAX_EXPAND_BYTES {
                        return CmakeExpanded::Empty;
                    }
                    out.push_str(val);
                    i = j + 1;
                    continue;
                }
                let lit = &tok[i..=j];
                if out.len().saturating_add(lit.len()) > CMAKE_MAX_EXPAND_BYTES {
                    return CmakeExpanded::Empty;
                }
                out.push_str(lit);
                i = j + 1;
                continue;
            }
        }
        let ch = tok[i..].chars().next().unwrap_or('\0');
        if out.len().saturating_add(ch.len_utf8()) > CMAKE_MAX_EXPAND_BYTES {
            return CmakeExpanded::Empty;
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    CmakeExpanded::Single(out)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CargoTarget {
    pub name: String,
    pub rel_path: String,
    pub is_example: bool,
}

fn files_with_prefix<'a>(sorted_files: &'a [&'a str], prefix: &str) -> &'a [&'a str] {
    let start = sorted_files.partition_point(|&f| f < prefix);
    let rest = &sorted_files[start..];
    let len = rest.partition_point(|&f| f.starts_with(prefix));
    &rest[..len]
}

/// Parses `Cargo.toml` explicit `[[bin]]` / `[[example]]` targets and default bin/example paths.
pub fn parse_cargo_toml(src: &str, dir: &str, files_set: &HashSet<&str>) -> Vec<CargoTarget> {
    let mut sorted_files: Vec<&str> = files_set.iter().copied().collect();
    sorted_files.sort_unstable();
    parse_cargo_toml_with_sorted(src, dir, files_set, &sorted_files)
}

fn parse_cargo_toml_with_sorted(
    src: &str,
    dir: &str,
    files_set: &HashSet<&str>,
    sorted_files: &[&str],
) -> Vec<CargoTarget> {
    let Ok(table) = src.parse::<toml::Table>() else { return Vec::new() };
    let pkg = table.get("package").and_then(toml::Value::as_table);
    let pkg_name = pkg.and_then(|p| p.get("name")).and_then(toml::Value::as_str).map(str::to_string);
    let autobins = pkg.and_then(|p| p.get("autobins")).and_then(toml::Value::as_bool).unwrap_or(true);
    let autoexamples = pkg.and_then(|p| p.get("autoexamples")).and_then(toml::Value::as_bool).unwrap_or(true);

    let mut out = Vec::new();
    let mut seen_paths = HashSet::new();

    if let Some(bins) = table.get("bin").and_then(toml::Value::as_array) {
        for bin in bins {
            let Some(bt) = bin.as_table() else { continue };
            let Some(name) = bt.get("name").and_then(toml::Value::as_str) else { continue };
            let rel = if let Some(path) = bt.get("path").and_then(toml::Value::as_str) {
                join_rel(dir, path.strip_prefix("./").unwrap_or(path))
            } else {
                let cand1 = join_rel(dir, &format!("src/bin/{name}.rs"));
                let cand2 = join_rel(dir, &format!("src/bin/{name}/main.rs"));
                if files_set.contains(cand1.as_str()) {
                    cand1
                } else if files_set.contains(cand2.as_str()) {
                    cand2
                } else {
                    join_rel(dir, "src/main.rs")
                }
            };
            if !rel.is_empty() && seen_paths.insert(rel.clone()) {
                out.push(CargoTarget { name: name.to_string(), rel_path: rel, is_example: false });
            }
        }
    }

    if let Some(examples) = table.get("example").and_then(toml::Value::as_array) {
        for ex in examples {
            let Some(et) = ex.as_table() else { continue };
            let Some(name) = et.get("name").and_then(toml::Value::as_str) else { continue };
            let rel = if let Some(path) = et.get("path").and_then(toml::Value::as_str) {
                join_rel(dir, path.strip_prefix("./").unwrap_or(path))
            } else {
                let cand1 = join_rel(dir, &format!("examples/{name}.rs"));
                let cand2 = join_rel(dir, &format!("examples/{name}/main.rs"));
                if files_set.contains(cand1.as_str()) {
                    cand1
                } else if files_set.contains(cand2.as_str()) {
                    cand2
                } else {
                    cand1
                }
            };
            if !rel.is_empty() && seen_paths.insert(rel.clone()) {
                out.push(CargoTarget { name: name.to_string(), rel_path: rel, is_example: true });
            }
        }
    }

    if autobins {
        let default_main = join_rel(dir, "src/main.rs");
        if files_set.contains(default_main.as_str()) && seen_paths.insert(default_main.clone()) {
            let name = pkg_name.clone().unwrap_or_else(|| "main".into());
            out.push(CargoTarget { name, rel_path: default_main, is_example: false });
        }
        let bin_prefix = format!("{}/", join_rel(dir, "src/bin"));
        for &f in files_with_prefix(sorted_files, &bin_prefix) {
            let rest = &f[bin_prefix.len()..];
            let target_name = if let Some(stem) = rest.strip_suffix(".rs")
                && !stem.contains('/')
            {
                Some(stem)
            } else if let Some(sub) = rest.strip_suffix("/main.rs")
                && !sub.contains('/')
            {
                Some(sub)
            } else {
                None
            };
            if let Some(name) = target_name
                && seen_paths.insert(f.to_string())
            {
                out.push(CargoTarget { name: name.to_string(), rel_path: f.to_string(), is_example: false });
            }
        }
    }

    if autoexamples {
        let ex_prefix = format!("{}/", join_rel(dir, "examples"));
        for &f in files_with_prefix(sorted_files, &ex_prefix) {
            let rest = &f[ex_prefix.len()..];
            let target_name = if let Some(stem) = rest.strip_suffix(".rs")
                && !stem.contains('/')
            {
                Some(stem)
            } else if let Some(sub) = rest.strip_suffix("/main.rs")
                && !sub.contains('/')
            {
                Some(sub)
            } else {
                None
            };
            if let Some(name) = target_name
                && seen_paths.insert(f.to_string())
            {
                out.push(CargoTarget { name: name.to_string(), rel_path: f.to_string(), is_example: true });
            }
        }
    }

    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BazelTarget {
    pub name: String,
    pub sources: Vec<String>,
    pub main_class: Option<String>,
}

const BAZEL_RULES: &[&str] = &["cc_binary", "rust_binary", "go_binary", "py_binary", "java_binary", "sh_binary"];

static BAZEL_NAME_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"\bname\s*=\s*["']([^"']+)["']"#).unwrap());
static BAZEL_MAIN_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"\bmain\s*=\s*["']([^"']+)["']"#).unwrap());
static BAZEL_MAIN_CLASS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"\bmain_class\s*=\s*["']([^"']+)["']"#).unwrap());
static BAZEL_SRCS_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)\bsrcs\s*=\s*\[([^\]]*)\]").unwrap());
static QUOTED_STR_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"["']([^"']+)["']"#).unwrap());

/// Parses literal Bazel `*_binary(...)` blocks (ignoring `glob(...)`, max 16 KiB per block).
pub fn parse_bazel_build(src: &str, dir: &str) -> Vec<BazelTarget> {
    let mut out = Vec::new();
    let mut scan_budget = BAZEL_MAX_FILE_WORK_BYTES;
    let mut total_sources = 0usize;
    let bytes = src.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if out.len() >= BAZEL_MAX_TARGETS || total_sources >= BAZEL_MAX_TOTAL_SOURCES || scan_budget == 0 {
            break;
        }
        if bytes[i] == b'#' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let ident = &src[start..i];
            if BAZEL_RULES.contains(&ident) {
                let mut j = i;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'(' {
                    let max_scan = BAZEL_MAX_BLOCK_BYTES.min(scan_budget);
                    let (found, scanned) = find_starlark_closing_paren(bytes, j, max_scan);
                    scan_budget = scan_budget.saturating_sub(scanned);
                    let Some(end) = found else {
                        i = j + 1;
                        continue;
                    };
                    let block = strip_starlark_comments(&src[j + 1..end]);
                    if let Some(name) = BAZEL_NAME_RE.captures(&block).and_then(|c| c.get(1)).map(|m| m.as_str()) {
                        let mut sources = Vec::new();
                        let mut seen_sources = HashSet::new();
                        if let Some(main_f) = BAZEL_MAIN_RE.captures(&block).and_then(|c| c.get(1)).map(|m| m.as_str())
                            && !main_f.starts_with("//")
                            && !main_f.starts_with('@')
                        {
                            let rel = join_rel(dir, main_f.trim_start_matches(':'));
                            if !rel.is_empty() && seen_sources.insert(rel.clone()) {
                                sources.push(rel);
                                total_sources += 1;
                            }
                        }
                        if let Some(srcs_inner) =
                            BAZEL_SRCS_RE.captures(&block).and_then(|c| c.get(1)).map(|m| m.as_str())
                            && !srcs_inner.contains("glob(")
                        {
                            for cap in QUOTED_STR_RE.captures_iter(srcs_inner) {
                                if sources.len() >= BAZEL_MAX_SOURCES_PER_TARGET
                                    || total_sources >= BAZEL_MAX_TOTAL_SOURCES
                                {
                                    break;
                                }
                                let s = cap[1].trim();
                                if s.starts_with("//") || s.starts_with('@') || s.contains('*') {
                                    continue;
                                }
                                let rel = join_rel(dir, s.trim_start_matches(':'));
                                if !rel.is_empty() && seen_sources.insert(rel.clone()) {
                                    sources.push(rel);
                                    total_sources += 1;
                                }
                            }
                        }
                        let main_class =
                            BAZEL_MAIN_CLASS_RE.captures(&block).and_then(|c| c.get(1)).map(|m| m.as_str().into());
                        if !sources.is_empty() || main_class.is_some() {
                            out.push(BazelTarget { name: name.to_string(), sources, main_class });
                        }
                    }
                    i = end + 1;
                    continue;
                }
            }
        } else {
            i += 1;
        }
    }
    out
}

fn find_starlark_closing_paren(bytes: &[u8], open_idx: usize, max_bytes: usize) -> (Option<usize>, usize) {
    let limit = open_idx.saturating_add(max_bytes).min(bytes.len());
    let mut depth = 0usize;
    let mut quote: Option<u8> = None;
    let mut i = open_idx;
    while i < limit {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && i + 1 < limit {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
        } else {
            match b {
                b'#' => {
                    while i < limit && bytes[i] != b'\n' {
                        i += 1;
                    }
                    continue;
                }
                b'"' | b'\'' => quote = Some(b),
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        return (Some(i), i - open_idx + 1);
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    (None, i - open_idx)
}

fn strip_starlark_comments(src: &str) -> String {
    src.lines().map(|l| format!("{}\n", strip_hash_comment(l))).collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NpmTarget {
    pub name: String,
    pub rel_path: String,
}

/// Parses npm `package.json` `main` and `bin` (string or object).
pub fn parse_package_json(src: &str, dir: &str, files_set: &HashSet<&str>) -> Vec<NpmTarget> {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(src) else { return Vec::new() };
    let Some(obj) = val.as_object() else { return Vec::new() };
    let pkg_name = obj.get("name").and_then(serde_json::Value::as_str).unwrap_or("npm");
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    let mut push_target = |name: &str, raw_path: &str| {
        if let Some(rel) = resolve_npm_path(dir, raw_path, files_set)
            && seen.insert((name.to_string(), rel.clone()))
        {
            out.push(NpmTarget { name: name.to_string(), rel_path: rel });
        }
    };

    if let Some(bin) = obj.get("bin") {
        match bin {
            serde_json::Value::String(s) => push_target(pkg_name, s),
            serde_json::Value::Object(map) => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                for k in keys {
                    if let Some(s) = map[k].as_str() {
                        push_target(k, s);
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(main) = obj.get("main").and_then(serde_json::Value::as_str) {
        push_target(pkg_name, main);
    }
    out
}

fn resolve_npm_path(dir: &str, raw: &str, files_set: &HashSet<&str>) -> Option<String> {
    let clean = raw.trim().strip_prefix("./").unwrap_or(raw.trim());
    if clean.is_empty() || clean.starts_with('/') || clean.contains("..") {
        return None;
    }
    let base = join_rel(dir, clean);
    if files_set.contains(base.as_str()) {
        return Some(base);
    }
    for suffix in [".js", ".mjs", ".cjs", ".ts", ".tsx", "/index.js", "/index.ts"] {
        let cand = format!("{base}{suffix}");
        if files_set.contains(cand.as_str()) {
            return Some(cand);
        }
    }
    None
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PyScript {
    pub name: String,
    pub candidate_paths: Vec<String>,
    pub func: String,
}

/// Parses `[project.scripts]` entries (`name = "pkg.mod:func"`) from `pyproject.toml`.
pub fn parse_pyproject_toml(src: &str, dir: &str) -> Vec<PyScript> {
    let Ok(table) = src.parse::<toml::Table>() else { return Vec::new() };
    let Some(scripts) = table
        .get("project")
        .and_then(toml::Value::as_table)
        .and_then(|p| p.get("scripts"))
        .and_then(toml::Value::as_table)
    else {
        return Vec::new();
    };
    let mut keys: Vec<&String> = scripts.keys().collect();
    keys.sort();
    let mut out = Vec::new();
    for k in keys {
        let Some(spec) = scripts[k].as_str() else { continue };
        let Some((module, func)) = spec.trim().split_once(':') else { continue };
        let module = module.trim();
        let func = func.trim().split('.').next_back().unwrap_or("").trim();
        if module.is_empty()
            || func.is_empty()
            || !module.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
        {
            continue;
        }
        let mod_path = module.replace('.', "/");
        let cands = vec![
            join_rel(dir, &format!("{mod_path}.py")),
            join_rel(dir, &format!("src/{mod_path}.py")),
            join_rel(dir, &format!("{mod_path}/__init__.py")),
            join_rel(dir, &format!("src/{mod_path}/__init__.py")),
        ];
        out.push(PyScript { name: k.clone(), candidate_paths: cands, func: func.to_string() });
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JavaMain {
    pub fqn: String,
    pub class_name: String,
    pub path_suffix: String,
}

static POM_MAIN_CLASS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<mainClass>\s*([A-Za-z_][A-Za-z0-9_.$]*)\s*</mainClass>").unwrap());
static GRADLE_MAIN_CLASS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"\b(?:mainClassName|mainClass(?:\.set)?)\s*(?:=|\()\s*["']([A-Za-z_][A-Za-z0-9_.$]*)["']"#).unwrap()
});

/// Parses literal Java main-class declarations from `pom.xml` or `build.gradle[.kts]`.
pub fn parse_java_main_classes(src: &str) -> Vec<JavaMain> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for re in [&*POM_MAIN_CLASS_RE, &*GRADLE_MAIN_CLASS_RE] {
        for cap in re.captures_iter(src) {
            let fqn = cap[1].trim();
            if fqn.contains('$') || !seen.insert(fqn.to_string()) {
                continue;
            }
            let class_name = fqn.rsplit('.').next().unwrap_or(fqn).to_string();
            let path_suffix = format!("{}.java", fqn.replace('.', "/"));
            out.push(JavaMain { fqn: fqn.to_string(), class_name, path_suffix });
        }
    }
    out
}

/// Parses `compile_commands.json` streaming up to `max_records` entries, decoding only
/// `directory` and `file` and ignoring `command`/`arguments`/`output`.
pub fn parse_compile_commands(src: &str, max_records: usize) -> Result<(Vec<(String, String)>, bool), String> {
    struct EntryVisitor;
    impl<'de> Visitor<'de> for EntryVisitor {
        type Value = Option<(String, String)>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a compile_commands.json object")
        }
        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            let mut dir: Option<String> = None;
            let mut file: Option<String> = None;
            while let Some(key) = map.next_key::<String>()? {
                match key.as_str() {
                    "directory" => dir = Some(map.next_value()?),
                    "file" => file = Some(map.next_value()?),
                    _ => {
                        let _: IgnoredAny = map.next_value()?;
                    }
                }
            }
            Ok(match (dir, file) {
                (Some(d), Some(f)) => Some((d, f)),
                _ => None,
            })
        }
    }
    struct Entry(Option<(String, String)>);
    impl<'de> serde::Deserialize<'de> for Entry {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            d.deserialize_map(EntryVisitor).map(Entry)
        }
    }
    struct ArrayVisitor {
        max_records: usize,
    }
    impl<'de> Visitor<'de> for ArrayVisitor {
        type Value = (Vec<(String, String)>, bool);
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a compile_commands.json array")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut out = Vec::new();
            let mut count = 0usize;
            let mut truncated = false;
            while count < self.max_records {
                let Some(Entry(item)) = seq.next_element()? else {
                    return Ok((out, false));
                };
                count += 1;
                if let Some(pair) = item {
                    out.push(pair);
                }
            }
            if seq.next_element::<IgnoredAny>()?.is_some() {
                truncated = true;
                while seq.next_element::<IgnoredAny>()?.is_some() {}
            }
            Ok((out, truncated))
        }
    }

    let mut de = serde_json::Deserializer::from_str(src);
    de.deserialize_seq(ArrayVisitor { max_records }).map_err(|e| format!("invalid compile_commands.json: {e}"))
}

// ---------------------------------------------------------------------------
// Manifest classification & path utilities
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ManifestKind {
    Linker,
    Make,
    CMake,
    Cargo,
    Bazel,
    Npm,
    Pyproject,
    Java,
}

fn classify_manifest(rel_path: &str) -> Option<ManifestKind> {
    let normalized = rel_path.replace('\\', "/");
    let base = file_basename(&normalized);
    if base.ends_with(".ld") || base.ends_with(".lds") || base.ends_with(".lds.S") || base.ends_with(".ld.S") {
        return Some(ManifestKind::Linker);
    }
    if matches!(base, "Makefile" | "makefile" | "GNUmakefile") || base.ends_with(".mk") {
        return Some(ManifestKind::Make);
    }
    if base == "CMakeLists.txt" {
        return Some(ManifestKind::CMake);
    }
    if base == "Cargo.toml" {
        return Some(ManifestKind::Cargo);
    }
    if base == "BUILD" || base == "BUILD.bazel" {
        return Some(ManifestKind::Bazel);
    }
    if base == "package.json" && !normalized.split('/').any(|c| c == "node_modules") {
        return Some(ManifestKind::Npm);
    }
    if base == "pyproject.toml" {
        return Some(ManifestKind::Pyproject);
    }
    if matches!(base, "pom.xml" | "build.gradle" | "build.gradle.kts") {
        return Some(ManifestKind::Java);
    }
    None
}

fn file_basename(rel_path: &str) -> &str {
    rel_path.rsplit('/').next().unwrap_or(rel_path)
}

fn parent_dir(rel_path: &str) -> &str {
    rel_path.rsplit_once('/').map(|(d, _)| d).unwrap_or("")
}

fn join_rel(dir: &str, child: &str) -> String {
    let raw = if dir.is_empty() { child.to_string() } else { format!("{dir}/{child}") };
    let mut parts: Vec<&str> = Vec::new();
    for seg in raw.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return String::new();
                }
            }
            s => parts.push(s),
        }
    }
    parts.join("/")
}

fn path_depth(rel_path: &str) -> usize {
    rel_path.bytes().filter(|&b| b == b'/').count()
}

fn lang_separator(lang: LanguageId) -> &'static str {
    match lang {
        LanguageId::Rust | LanguageId::Cpp => "::",
        _ => ".",
    }
}

// ---------------------------------------------------------------------------
// Definition lookup abstraction (full SQLite vs. single-pass Arena snapshot)
// ---------------------------------------------------------------------------

struct SymLookup<'a> {
    reader: &'a IndexReader,
    /// Present during partial discovery (initial indexing): avoids unindexed SQLite scans.
    arena_by_file: Option<HashMap<String, Vec<DefKey>>>,
    arena_by_name: Option<HashMap<String, Vec<DefKey>>>,
    /// Per-file cache in full mode so repeated lookups in the same file query SQLite once.
    file_cache: HashMap<String, Vec<(DefKey, i64)>>,
    call_count_cache: HashMap<i64, usize>,
    truncated_unscoped: bool,
}

impl<'a> SymLookup<'a> {
    fn new(
        reader: &'a IndexReader,
        snapshot: Option<&Snapshot>,
        needed_files: &HashSet<String>,
        needed_names: &HashSet<String>,
        cancel: &AtomicBool,
    ) -> Result<Self, String> {
        if let Some(snap) = snapshot {
            let mut by_file: HashMap<String, Vec<DefKey>> = HashMap::new();
            let mut by_name: HashMap<String, Vec<DefKey>> = HashMap::new();
            for chunk in snap.chunks.iter() {
                if cancel.load(Ordering::Relaxed) {
                    return Err("cancelled".into());
                }
                for entry in chunk.entries() {
                    if !snap.is_live(entry) || entry.is_declaration || !is_entry_symbol_kind(entry.kind) {
                        continue;
                    }
                    let Some(file) = snap.file(entry.file_id) else { continue };
                    let name = chunk.name(entry);
                    let want_file = needed_files.contains(file.rel_path.as_ref());
                    let want_name = needed_names.contains(name);
                    if !want_file && !want_name {
                        continue;
                    }
                    let qname = match chunk.owner(entry) {
                        Some(owner) => format!("{owner}{}{name}", lang_separator(file.lang)),
                        None => name.to_string(),
                    };
                    let def = DefKey {
                        rel_path: file.rel_path.to_string(),
                        lang: file.lang,
                        qualified_name: qname,
                        name: name.to_string(),
                        kind: entry.kind,
                        line: entry.line,
                        col: entry.col,
                    };
                    if want_file {
                        by_file.entry(def.rel_path.clone()).or_default().push(def.clone());
                    }
                    if want_name {
                        by_name.entry(def.name.clone()).or_default().push(def);
                    }
                }
            }
            for v in by_file.values_mut() {
                v.sort();
                v.dedup();
            }
            for v in by_name.values_mut() {
                v.sort();
                v.dedup();
            }
            return Ok(SymLookup {
                reader,
                arena_by_file: Some(by_file),
                arena_by_name: Some(by_name),
                file_cache: HashMap::new(),
                call_count_cache: HashMap::new(),
                truncated_unscoped: false,
            });
        }
        Ok(SymLookup {
            reader,
            arena_by_file: None,
            arena_by_name: None,
            file_cache: HashMap::new(),
            call_count_cache: HashMap::new(),
            truncated_unscoped: false,
        })
    }

    fn is_partial(&self) -> bool {
        self.arena_by_file.is_some()
    }

    /// All entry-eligible definitions inside `rel_path`, with no global name limit.
    fn defs_in_file(&mut self, rel_path: &str) -> Result<Vec<(DefKey, Option<i64>)>, String> {
        if let Some(by_file) = &self.arena_by_file {
            return Ok(by_file.get(rel_path).cloned().unwrap_or_default().into_iter().map(|d| (d, None)).collect());
        }
        if let Some(cached) = self.file_cache.get(rel_path) {
            return Ok(cached.iter().map(|(d, id)| (d.clone(), Some(*id))).collect());
        }
        let syms = self.reader.symbols_in_file(rel_path).map_err(|e| format!("index read failed: {e}"))?;
        let defs: Vec<(DefKey, i64)> = syms
            .into_iter()
            .filter(|s| !s.is_declaration && is_entry_symbol_kind(s.kind))
            .map(|s| (DefKey::from_stored(&s), s.id))
            .collect();
        let out = defs.iter().map(|(d, id)| (d.clone(), Some(*id))).collect();
        self.file_cache.insert(rel_path.to_string(), defs);
        Ok(out)
    }

    /// Resolves a manual pin strictly within its own file.
    fn resolve_pin(&mut self, pin: &PinnedEntry) -> Result<FileDefMatch, String> {
        let defs = self.defs_in_file(&pin.rel_path)?;
        let res = match_pin_in_defs(pin, &defs);
        if self.is_partial() && res == FileDefMatch::Missing && !pin.qualified_name.is_empty() {
            // Partial arena snapshots only retain the immediate `owner_type` (dropping enclosing
            // namespaces/modules), so allow a suffix match (`ns::A::f` -> `A::f`, `mod::f` -> `f`)
            // without ever crossing unrelated qualifiers.
            let suffix_defs: Vec<(DefKey, Option<i64>)> = defs
                .into_iter()
                .filter(|(d, _)| {
                    d.name == pin.name
                        && !d.qualified_name.is_empty()
                        && pin
                            .qualified_name
                            .strip_suffix(&d.qualified_name)
                            .is_some_and(|prefix| prefix.ends_with("::") || prefix.ends_with('.'))
                })
                .collect();
            if !suffix_defs.is_empty() {
                let relaxed = PinnedEntry { qualified_name: String::new(), ..pin.clone() };
                return Ok(match_pin_in_defs(&relaxed, &suffix_defs));
            }
        }
        Ok(res)
    }

    /// Global unscoped lookup by name (applies `!is_declaration`, `is_entry_symbol_kind`,
    /// and exact `langs` filter before the SQL limit).
    fn defs_by_name(&mut self, name: &str, langs: Option<&[LanguageId]>) -> Result<Vec<(DefKey, Option<i64>)>, String> {
        if let Some(by_name) = &self.arena_by_name {
            let mut out = Vec::new();
            if let Some(defs) = by_name.get(name) {
                for d in defs {
                    if langs.is_none_or(|ls| ls.contains(&d.lang)) {
                        out.push((d.clone(), None));
                    }
                }
            }
            return Ok(out);
        }
        let (rows, trunc) = self
            .reader
            .entry_symbols_by_name(name, langs, UNSCOPED_NAME_LIMIT)
            .map_err(|e| format!("index read failed: {e}"))?;
        if trunc {
            self.truncated_unscoped = true;
        }
        Ok(rows.into_iter().map(|s| (DefKey::from_stored(&s), Some(s.id))).collect())
    }

    fn call_site_count(&mut self, sym_id: Option<i64>) -> Result<usize, String> {
        let Some(id) = sym_id else { return Ok(0) };
        if let Some(&n) = self.call_count_cache.get(&id) {
            return Ok(n);
        }
        let n = self.reader.outgoing_call_count(id).map_err(|e| format!("index read failed: {e}"))?;
        self.call_count_cache.insert(id, n);
        Ok(n)
    }
}

fn qualifiers_compatible(pin: &PinnedEntry, def: &DefKey) -> bool {
    pin.qualified_name.is_empty() || def.qualified_name.is_empty() || def.qualified_name == pin.qualified_name
}

fn pick_by_col(cands: &[&(DefKey, Option<i64>)], want_col: u32) -> FileDefMatch {
    let by_col: Vec<_> = cands.iter().copied().filter(|(d, _)| d.col == want_col).collect();
    if by_col.len() == 1 { FileDefMatch::Found(by_col[0].0.clone(), by_col[0].1) } else { FileDefMatch::Ambiguous }
}

/// Resolves `pin` against entry-eligible definitions already constrained to `pin.rel_path`.
pub fn match_pin_in_defs(pin: &PinnedEntry, defs: &[(DefKey, Option<i64>)]) -> FileDefMatch {
    let want_line = u32::try_from(pin.line).unwrap_or(u32::MAX);
    let want_col = u32::try_from(pin.col).unwrap_or(u32::MAX);
    // 1. Exact qualified name + line (breaking same-line overload ties by `pin.col`).
    if !pin.qualified_name.is_empty() {
        let exact: Vec<_> =
            defs.iter().filter(|(d, _)| d.qualified_name == pin.qualified_name && d.line == want_line).collect();
        if exact.len() == 1 {
            return FileDefMatch::Found(exact[0].0.clone(), exact[0].1);
        }
        if exact.len() > 1 {
            return pick_by_col(&exact, want_col);
        }
    }
    // 2. Exact name + line (respecting non-empty qualifiers and breaking ties by `pin.col`).
    let exact_name: Vec<_> = defs
        .iter()
        .filter(|(d, _)| d.name == pin.name && d.line == want_line && qualifiers_compatible(pin, d))
        .collect();
    if exact_name.len() == 1 {
        return FileDefMatch::Found(exact_name[0].0.clone(), exact_name[0].1);
    }
    if exact_name.len() > 1 {
        return pick_by_col(&exact_name, want_col);
    }
    // 3. Unique nearest line matching qualified name.
    if !pin.qualified_name.is_empty() {
        let q_cands: Vec<_> = defs.iter().filter(|(d, _)| d.qualified_name == pin.qualified_name).collect();
        if !q_cands.is_empty() {
            return pick_unique_nearest(&q_cands, want_line, want_col);
        }
    }
    // 4. Unique nearest line matching unqualified name (never crossing distinct non-empty qualifiers).
    let n_cands: Vec<_> = defs.iter().filter(|(d, _)| d.name == pin.name && qualifiers_compatible(pin, d)).collect();
    if !n_cands.is_empty() {
        return pick_unique_nearest(&n_cands, want_line, want_col);
    }
    FileDefMatch::Missing
}

fn pick_unique_nearest(cands: &[&(DefKey, Option<i64>)], want_line: u32, want_col: u32) -> FileDefMatch {
    let Some(min_dist) = cands.iter().map(|(d, _)| d.line.abs_diff(want_line)).min() else {
        return FileDefMatch::Missing;
    };
    let best: Vec<_> = cands.iter().copied().filter(|(d, _)| d.line.abs_diff(want_line) == min_dist).collect();
    if best.len() == 1 {
        return FileDefMatch::Found(best[0].0.clone(), best[0].1);
    }
    if best.len() > 1 && best.iter().all(|(d, _)| d.line == best[0].0.line) {
        return pick_by_col(&best, want_col);
    }
    FileDefMatch::Ambiguous
}

/// Pure file-scoped definition matcher shared by [`resolve_def_in_file`] and consistent
/// [`crate::index::store::ReadSnapshot`] lookups.
pub fn match_def_in_file_rows(def: &DefKey, syms: &[StoredSymbol]) -> FileDefMatch {
    let defs: Vec<(DefKey, Option<i64>)> = syms
        .iter()
        .filter(|s| !s.is_declaration && is_entry_symbol_kind(s.kind))
        .map(|s| (DefKey::from_stored(s), Some(s.id)))
        .collect();
    let pin = PinnedEntry {
        rel_path: def.rel_path.clone(),
        line: def.line as usize,
        col: def.col as usize,
        name: def.name.clone(),
        qualified_name: def.qualified_name.clone(),
    };
    match_pin_in_defs(&pin, &defs)
}

/// Resolves a [`DefKey`] strictly within `def.rel_path` against `reader` (used by graph
/// root validation and stale-jump revalidation).
pub fn resolve_def_in_file(reader: &IndexReader, def: &DefKey) -> Result<FileDefMatch, String> {
    let syms = reader.symbols_in_file(&def.rel_path).map_err(|e| format!("index read failed: {e}"))?;
    Ok(match_def_in_file_rows(def, &syms))
}

/// Filters a completed [`Discovery`] down to resolved, non-heuristic entry keys eligible for
/// reverse Entry Path matching (`g p` / `:entry-path`).
///
/// Includes resolved pins (including pinned tests), config, linker, link-flag, build-target,
/// and language entries; excludes file-only entries, unresolved symbols, unpinned tests, and
/// candidates supported solely by [`EntrySource::CallRoot`].
pub fn entry_keys_for_path(disc: &Discovery) -> Vec<crate::graph::model::EntryKey> {
    let mut out = Vec::new();
    for (picker_rank, ep) in disc.entries.iter().enumerate() {
        let Some(def) = ep.def_key() else { continue };
        if !ep.is_eligible_for_auto() {
            continue;
        }
        let Some(tier) = ep.sources.iter().filter(|s| !matches!(s, EntrySource::CallRoot)).map(EntrySource::tier).min()
        else {
            continue;
        };
        out.push(crate::graph::model::EntryKey { def: def.clone(), tier, picker_rank, tag: ep.tags_label() });
    }
    out
}

// ---------------------------------------------------------------------------
// Main discovery pipeline
// ---------------------------------------------------------------------------

enum ParsedManifest {
    Linker { file: String, entry: LinkerEntry },
    Make { file: String, flags: Vec<String>, programs: Vec<TargetSpec> },
    CMake { file: String, flags: Vec<String>, targets: Vec<TargetSpec> },
    Cargo { targets: Vec<CargoTarget> },
    Bazel { targets: Vec<BazelTarget> },
    Npm { targets: Vec<NpmTarget> },
    Pyproject { scripts: Vec<PyScript> },
    Java { mains: Vec<JavaMain> },
}

fn lexical_normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(_) | Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !out.has_root() {
                    out.push(comp.as_os_str());
                }
            }
            Component::Normal(s) => out.push(s),
        }
    }
    out
}

fn strip_workspace_prefix<'a>(norm: &'a Path, canon_root: &Path, lex_input_root: Option<&Path>) -> Option<&'a Path> {
    if let Ok(rel) = norm.strip_prefix(canon_root) {
        return Some(rel);
    }
    if let Some(root) = lex_input_root
        && let Ok(rel) = norm.strip_prefix(root)
    {
        return Some(rel);
    }
    None
}

fn resolve_compile_commands_paths(
    pairs: Vec<(String, String)>,
    canon_root: &Path,
    input_root: &Path,
    files_set: &HashSet<&str>,
    cancel: &AtomicBool,
) -> Result<(HashSet<String>, usize), String> {
    let lex_input_root = input_root.is_absolute().then(|| lexical_normalize_path(input_root));
    let lex_input_ref = lex_input_root.as_deref().filter(|p| *p != canon_root);
    let mut in_build: HashSet<String> = HashSet::new();
    let mut dir_cache: HashMap<PathBuf, Option<PathBuf>> = HashMap::new();
    let mut seen_fallback_files: HashSet<PathBuf> = HashSet::new();
    let mut canon_calls = 0usize;

    for (dir, file) in pairs {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        let file_p = Path::new(&file);
        let joined = if file_p.is_absolute() {
            file_p.to_path_buf()
        } else {
            let dir_p = Path::new(&dir);
            if dir_p.is_absolute() { dir_p.join(file_p) } else { canon_root.join(dir_p).join(file_p) }
        };
        let norm = lexical_normalize_path(&joined);

        // Skip external absolute paths that cannot resolve under the workspace root.
        let Some(rel_path) = strip_workspace_prefix(&norm, canon_root, lex_input_ref) else {
            continue;
        };
        let rel_str = rel_path.to_string_lossy().replace('\\', "/");
        if rel_str.is_empty() || in_build.contains(&rel_str) {
            continue;
        }
        // Fast path: matched directly against the walked workspace file set (zero syscalls).
        if files_set.contains(rel_str.as_str()) {
            in_build.insert(rel_str);
            continue;
        }

        // Bounded fallback for symlinked paths inside the workspace.
        let rebased = canon_root.join(rel_path);
        let Some(file_name) = rebased.file_name() else {
            continue;
        };
        let parent = rebased.parent().unwrap_or(canon_root);
        let canon_parent = if parent == canon_root {
            Some(canon_root.to_path_buf())
        } else if let Some(cached) = dir_cache.get(parent) {
            cached.clone()
        } else if canon_calls < MAX_COMPILE_DB_CANON_CALLS {
            canon_calls += 1;
            let resolved = parent.canonicalize().ok().filter(|p| p.starts_with(canon_root));
            if dir_cache.len() < MAX_COMPILE_DB_DIR_CACHE {
                dir_cache.insert(parent.to_path_buf(), resolved.clone());
            }
            resolved
        } else {
            None
        };
        let Some(canon_parent) = canon_parent else {
            continue;
        };
        let cand = canon_parent.join(file_name);
        if let Ok(cand_rel) = cand.strip_prefix(canon_root) {
            let cand_str = cand_rel.to_string_lossy().replace('\\', "/");
            if in_build.contains(&cand_str) {
                continue;
            }
            if files_set.contains(cand_str.as_str()) {
                in_build.insert(cand_str);
                continue;
            }
        }
        if canon_calls < MAX_COMPILE_DB_CANON_CALLS && seen_fallback_files.insert(cand.clone()) {
            canon_calls += 1;
            if let Ok(canon) = cand.canonicalize()
                && let Ok(rel) = canon.strip_prefix(canon_root)
                && canon.is_file()
            {
                in_build.insert(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    Ok((in_build, canon_calls))
}

/// Runs static, read-only entry-point discovery off the UI thread.
pub fn discover(input: &DiscoverInput, cancel: &Arc<AtomicBool>) -> Result<Discovery, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("cancelled".into());
    }
    let canon_root = input.root.canonicalize().unwrap_or_else(|_| input.root.clone());
    let files_set: HashSet<&str> = input.files.iter().map(|s| s.as_ref()).collect();
    let mut notes: Vec<String> = Vec::new();
    let mut skipped_manifests = 0usize;

    // 1. Probe compile_commands.json (first valid hit wins).
    let mut in_build: HashSet<String> = HashSet::new();
    for cand in COMPILE_COMMANDS_CANDIDATES {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        let Some(text) = read_confined_text(&canon_root, cand, MAX_COMPILE_DB_BYTES) else {
            continue;
        };
        match parse_compile_commands(&text, MAX_COMPILE_DB_RECORDS) {
            Ok((pairs, trunc)) => {
                if trunc {
                    notes.push(format!("{cand} exceeded {MAX_COMPILE_DB_RECORDS} records (truncated)"));
                }
                let (resolved, _) =
                    resolve_compile_commands_paths(pairs, &canon_root, &input.root, &files_set, cancel)?;
                in_build = resolved;
                break;
            }
            Err(_) => {
                notes.push(format!("skipped invalid {cand}"));
            }
        }
    }

    // 2. Select and parse manifests (sorted by depth, then path; capped at MAX_MANIFESTS).
    let mut manifest_paths: Vec<(&str, ManifestKind)> =
        input.files.iter().filter_map(|p| classify_manifest(p).map(|k| (p.as_ref(), k))).collect();
    manifest_paths.sort_by(|(a, _), (b, _)| path_depth(a).cmp(&path_depth(b)).then_with(|| a.cmp(b)));
    if manifest_paths.len() > MAX_MANIFESTS {
        notes.push(format!("scanned {MAX_MANIFESTS} of {} build/linker files (cap reached)", manifest_paths.len()));
        manifest_paths.truncate(MAX_MANIFESTS);
    }

    let mut sorted_files: Option<Vec<&str>> = None;
    let mut parsed_manifests: Vec<ParsedManifest> = Vec::new();
    for (rel, kind) in manifest_paths {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        let Some(text) = read_confined_text(&canon_root, rel, MAX_MANIFEST_BYTES) else {
            skipped_manifests += 1;
            continue;
        };
        let dir = parent_dir(rel);
        match kind {
            ManifestKind::Linker => {
                if let Some(entry) = parse_linker_script(&text) {
                    parsed_manifests.push(ParsedManifest::Linker { file: rel.to_string(), entry });
                }
            }
            ManifestKind::Make => {
                let flags = parse_link_flags(&text);
                let programs = parse_makefile_programs(&text, dir, &files_set);
                if !flags.is_empty() || !programs.is_empty() {
                    parsed_manifests.push(ParsedManifest::Make { file: rel.to_string(), flags, programs });
                }
            }
            ManifestKind::CMake => {
                let flags = parse_link_flags(&text);
                let targets = parse_cmake_executables(&text, dir);
                if !flags.is_empty() || !targets.is_empty() {
                    parsed_manifests.push(ParsedManifest::CMake { file: rel.to_string(), flags, targets });
                }
            }
            ManifestKind::Cargo => {
                let sorted = sorted_files.get_or_insert_with(|| {
                    let mut v: Vec<&str> = files_set.iter().copied().collect();
                    v.sort_unstable();
                    v
                });
                let targets = parse_cargo_toml_with_sorted(&text, dir, &files_set, sorted);
                if !targets.is_empty() {
                    parsed_manifests.push(ParsedManifest::Cargo { targets });
                }
            }
            ManifestKind::Bazel => {
                let targets = parse_bazel_build(&text, dir);
                if !targets.is_empty() {
                    parsed_manifests.push(ParsedManifest::Bazel { targets });
                }
            }
            ManifestKind::Npm => {
                let targets = parse_package_json(&text, dir, &files_set);
                if !targets.is_empty() {
                    parsed_manifests.push(ParsedManifest::Npm { targets });
                }
            }
            ManifestKind::Pyproject => {
                let scripts = parse_pyproject_toml(&text, dir);
                if !scripts.is_empty() {
                    parsed_manifests.push(ParsedManifest::Pyproject { scripts });
                }
            }
            ManifestKind::Java => {
                let mains = parse_java_main_classes(&text);
                if !mains.is_empty() {
                    parsed_manifests.push(ParsedManifest::Java { mains });
                }
            }
        }
    }
    if skipped_manifests > 0 {
        notes.push(format!("skipped {skipped_manifests} unreadable or oversized build/linker file(s)"));
    }

    // 3. Gather needed files & names for single-pass arena lookup when partial.
    let mut needed_files: HashSet<String> = HashSet::new();
    let mut needed_names: HashSet<String> = HashSet::new();
    for name in well_known_names() {
        needed_names.insert(name.to_string());
    }
    for pin in &input.pins {
        needed_files.insert(pin.rel_path.clone());
    }
    for sym in &input.config_symbols {
        needed_names.insert(sym.clone());
    }
    for m in &parsed_manifests {
        match m {
            ParsedManifest::Linker { entry, .. } => {
                needed_names.insert(entry.symbol.clone());
            }
            ParsedManifest::Make { flags, programs, .. } => {
                for f in flags {
                    needed_names.insert(f.clone());
                }
                for p in programs {
                    for s in &p.sources {
                        needed_files.insert(s.clone());
                    }
                }
            }
            ParsedManifest::CMake { flags, targets, .. } => {
                for f in flags {
                    needed_names.insert(f.clone());
                }
                for t in targets {
                    for s in &t.sources {
                        if files_set.contains(s.as_str()) {
                            needed_files.insert(s.clone());
                        }
                    }
                }
            }
            ParsedManifest::Cargo { targets } => {
                for t in targets {
                    if files_set.contains(t.rel_path.as_str()) {
                        needed_files.insert(t.rel_path.clone());
                    }
                }
            }
            ParsedManifest::Bazel { targets } => {
                for t in targets {
                    for s in &t.sources {
                        if files_set.contains(s.as_str()) {
                            needed_files.insert(s.clone());
                        }
                    }
                    if t.main_class.is_some() {
                        needed_names.insert("main".into());
                    }
                }
            }
            ParsedManifest::Npm { targets } => {
                for t in targets {
                    needed_files.insert(t.rel_path.clone());
                }
            }
            ParsedManifest::Pyproject { scripts } => {
                for s in scripts {
                    for p in &s.candidate_paths {
                        needed_files.insert(p.clone());
                    }
                }
            }
            ParsedManifest::Java { .. } => {
                needed_names.insert("main".into());
            }
        }
    }

    let mut lookup =
        SymLookup::new(&input.reader, input.arena_snapshot.as_ref(), &needed_files, &needed_names, cancel)?;
    let partial = lookup.is_partial();
    let mut merged: HashMap<EntryId, EntryPoint> = HashMap::new();

    // Helper closure to merge a resolved definition into `merged`.
    let add_resolved = |merged: &mut HashMap<EntryId, EntryPoint>,
                        def: DefKey,
                        sym_id: Option<i64>,
                        source: EntrySource,
                        force_test: bool,
                        in_build: &HashSet<String>| {
        let test = force_test || is_test_entry(&def.rel_path, &def.name, &def.qualified_name);
        let built = in_build.contains(&def.rel_path);
        let id = EntryId::Resolved(def.clone());
        let slot = merged.entry(id).or_insert_with(|| EntryPoint {
            kind: EntryKind::Resolved { def, symbol_id: sym_id },
            call_sites: 0,
            sources: Vec::new(),
            in_build: built,
            is_test: test,
        });
        if !slot.sources.contains(&source) {
            slot.sources.push(source);
        }
        slot.in_build |= built;
        if force_test {
            slot.is_test = true;
        }
    };

    // 4. Resolve manual pins strictly within their own file.
    for pin in &input.pins {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        match lookup.resolve_pin(pin)? {
            FileDefMatch::Found(def, sym_id) => {
                add_resolved(&mut merged, def, sym_id, EntrySource::Pinned, false, &in_build);
            }
            res @ (FileDefMatch::Ambiguous | FileDefMatch::Missing) => {
                let ambiguous = matches!(res, FileDefMatch::Ambiguous);
                let line = u32::try_from(pin.line).unwrap_or(0);
                let col = u32::try_from(pin.col).unwrap_or(0);
                let id = EntryId::Unresolved {
                    rel_path: pin.rel_path.clone(),
                    line,
                    name: pin.name.clone(),
                    from_pin: true,
                };
                let built = in_build.contains(&pin.rel_path);
                let test = is_test_entry(&pin.rel_path, &pin.name, &pin.qualified_name);
                let slot = merged.entry(id).or_insert_with(|| EntryPoint {
                    kind: EntryKind::Unresolved {
                        rel_path: pin.rel_path.clone(),
                        line,
                        col,
                        name: pin.name.clone(),
                        from_pin: true,
                        ambiguous,
                    },
                    call_sites: 0,
                    sources: Vec::new(),
                    in_build: built,
                    is_test: test,
                });
                if !slot.sources.contains(&EntrySource::Pinned) {
                    slot.sources.push(EntrySource::Pinned);
                }
            }
        }
    }

    // 5. Resolve configured `[index] entry_symbols`.
    for sym_name in &input.config_symbols {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        for (def, sym_id) in lookup.defs_by_name(sym_name, None)? {
            add_resolved(&mut merged, def, sym_id, EntrySource::Config, false, &in_build);
        }
    }

    // 6. Resolve parsed manifests.
    for manifest in &parsed_manifests {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        match manifest {
            ParsedManifest::Linker { file, entry } => {
                let defs = lookup.defs_by_name(&entry.symbol, None)?;
                if defs.is_empty() {
                    let id = EntryId::Unresolved {
                        rel_path: file.clone(),
                        line: entry.line,
                        name: entry.symbol.clone(),
                        from_pin: false,
                    };
                    let src = EntrySource::Linker { file: file.clone() };
                    let slot = merged.entry(id).or_insert_with(|| EntryPoint {
                        kind: EntryKind::Unresolved {
                            rel_path: file.clone(),
                            line: entry.line,
                            col: entry.col,
                            name: entry.symbol.clone(),
                            from_pin: false,
                            ambiguous: false,
                        },
                        call_sites: 0,
                        sources: Vec::new(),
                        in_build: false,
                        is_test: is_test_entry(file, &entry.symbol, &entry.symbol),
                    });
                    if !slot.sources.contains(&src) {
                        slot.sources.push(src);
                    }
                } else {
                    for (def, sym_id) in defs {
                        add_resolved(
                            &mut merged,
                            def,
                            sym_id,
                            EntrySource::Linker { file: file.clone() },
                            false,
                            &in_build,
                        );
                    }
                }
            }
            ParsedManifest::Make { file, flags, programs } => {
                for flag_sym in flags {
                    for (def, sym_id) in lookup.defs_by_name(flag_sym, None)? {
                        add_resolved(
                            &mut merged,
                            def,
                            sym_id,
                            EntrySource::LinkFlag { file: file.clone() },
                            false,
                            &in_build,
                        );
                    }
                }
                for prog in programs {
                    for rel in &prog.sources {
                        for (def, sym_id) in lookup.defs_in_file(rel)? {
                            if well_known_allowed(&def.name, def.lang) {
                                add_resolved(
                                    &mut merged,
                                    def,
                                    sym_id,
                                    EntrySource::Target { tool: "Makefile", name: prog.name.clone() },
                                    false,
                                    &in_build,
                                );
                            }
                        }
                    }
                }
            }
            ParsedManifest::CMake { file, flags, targets } => {
                for flag_sym in flags {
                    for (def, sym_id) in lookup.defs_by_name(flag_sym, None)? {
                        add_resolved(
                            &mut merged,
                            def,
                            sym_id,
                            EntrySource::LinkFlag { file: file.clone() },
                            false,
                            &in_build,
                        );
                    }
                }
                for target in targets {
                    for rel in &target.sources {
                        if !files_set.contains(rel.as_str()) {
                            continue;
                        }
                        for (def, sym_id) in lookup.defs_in_file(rel)? {
                            if well_known_allowed(&def.name, def.lang) {
                                add_resolved(
                                    &mut merged,
                                    def,
                                    sym_id,
                                    EntrySource::Target { tool: "CMake", name: target.name.clone() },
                                    false,
                                    &in_build,
                                );
                            }
                        }
                    }
                }
            }
            ParsedManifest::Cargo { targets } => {
                for t in targets {
                    if !files_set.contains(t.rel_path.as_str()) {
                        continue;
                    }
                    for (def, sym_id) in lookup.defs_in_file(&t.rel_path)? {
                        if def.name == "main" {
                            add_resolved(
                                &mut merged,
                                def,
                                sym_id,
                                EntrySource::Target { tool: "Cargo", name: t.name.clone() },
                                t.is_example,
                                &in_build,
                            );
                        }
                    }
                }
            }
            ParsedManifest::Bazel { targets } => {
                for t in targets {
                    let mut matched_any = false;
                    for rel in &t.sources {
                        if !files_set.contains(rel.as_str()) {
                            continue;
                        }
                        for (def, sym_id) in lookup.defs_in_file(rel)? {
                            if well_known_allowed(&def.name, def.lang) {
                                matched_any = true;
                                add_resolved(
                                    &mut merged,
                                    def,
                                    sym_id,
                                    EntrySource::Target { tool: "Bazel", name: t.name.clone() },
                                    false,
                                    &in_build,
                                );
                            }
                        }
                    }
                    if !matched_any && let Some(mc) = &t.main_class {
                        let class_name = mc.rsplit('.').next().unwrap_or(mc);
                        let suffix = format!("{}.java", mc.replace('.', "/"));
                        resolve_java_main_entry(
                            &mut lookup,
                            &mut merged,
                            class_name,
                            &suffix,
                            EntrySource::Target { tool: "Bazel", name: t.name.clone() },
                            &in_build,
                        )?;
                    }
                }
            }
            ParsedManifest::Npm { targets } => {
                for t in targets {
                    let defs = lookup.defs_in_file(&t.rel_path)?;
                    let mains: Vec<_> = defs.into_iter().filter(|(d, _)| d.name == "main").collect();
                    let src = EntrySource::Target { tool: "npm", name: t.name.clone() };
                    if !mains.is_empty() {
                        for (def, sym_id) in mains {
                            add_resolved(&mut merged, def, sym_id, src.clone(), false, &in_build);
                        }
                    } else {
                        let lang = languages::detect(Path::new(&t.rel_path), &[]);
                        let id = EntryId::FileOnly { rel_path: t.rel_path.clone(), name: t.name.clone() };
                        let built = in_build.contains(&t.rel_path);
                        let test = is_test_entry(&t.rel_path, &t.name, &t.name);
                        let slot = merged.entry(id).or_insert_with(|| EntryPoint {
                            kind: EntryKind::FileOnly { rel_path: t.rel_path.clone(), lang, name: t.name.clone() },
                            call_sites: 0,
                            sources: Vec::new(),
                            in_build: built,
                            is_test: test,
                        });
                        if !slot.sources.contains(&src) {
                            slot.sources.push(src);
                        }
                    }
                }
            }
            ParsedManifest::Pyproject { scripts } => {
                for script in scripts {
                    for cand in &script.candidate_paths {
                        if !files_set.contains(cand.as_str()) {
                            continue;
                        }
                        let defs = lookup.defs_in_file(cand)?;
                        let mut found = false;
                        for (def, sym_id) in defs {
                            if def.name == script.func {
                                found = true;
                                add_resolved(
                                    &mut merged,
                                    def,
                                    sym_id,
                                    EntrySource::Target { tool: "pyproject", name: script.name.clone() },
                                    false,
                                    &in_build,
                                );
                            }
                        }
                        if found {
                            break;
                        }
                    }
                }
            }
            ParsedManifest::Java { mains } => {
                for jm in mains {
                    resolve_java_main_entry(
                        &mut lookup,
                        &mut merged,
                        &jm.class_name,
                        &jm.path_suffix,
                        EntrySource::Target { tool: "Java", name: jm.class_name.clone() },
                        &in_build,
                    )?;
                }
            }
        }
    }

    // 7. Well-known language entry names.
    for name in well_known_names() {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        let lang_filter: Option<&[LanguageId]> = if ASM_ONLY_NAMES.contains(&name) {
            Some(ASM_ONLY_LANGS)
        } else if C_CPP_NAMES.contains(&name) {
            Some(C_CPP_LANGS)
        } else if NATIVE_RUST_NAMES.contains(&name) {
            Some(NATIVE_RUST_LANGS)
        } else {
            None
        };
        for (def, sym_id) in lookup.defs_by_name(name, lang_filter)? {
            if well_known_allowed(name, def.lang) {
                add_resolved(&mut merged, def, sym_id, EntrySource::Language, false, &in_build);
            }
        }
    }

    if lookup.truncated_unscoped {
        notes.push(format!("some unscoped entry name lookups hit the {UNSCOPED_NAME_LIMIT}-match limit"));
    }

    // 8. Heuristic call-root candidates (only when index is complete).
    if !partial {
        match input.reader.call_root_candidates(2, 4_000, 50, cancel) {
            Ok((roots, trunc)) => {
                if trunc {
                    notes.push("heuristic call-root scan hit its candidate cap".into());
                }
                for (sym, count) in roots {
                    if cancel.load(Ordering::Relaxed) {
                        return Err("cancelled".into());
                    }
                    // For C/C++/Assembly, drop roots that have an incoming call under their `_name` alias.
                    if sym.lang.is_native_family() && has_native_alias_caller(&input.reader, &sym)? {
                        continue;
                    }
                    let def = DefKey::from_stored(&sym);
                    let id = EntryId::Resolved(def.clone());
                    let test = is_test_entry(&def.rel_path, &def.name, &def.qualified_name);
                    let built = in_build.contains(&def.rel_path);
                    let slot = merged.entry(id).or_insert_with(|| EntryPoint {
                        kind: EntryKind::Resolved { def, symbol_id: Some(sym.id) },
                        call_sites: count,
                        sources: Vec::new(),
                        in_build: built,
                        is_test: test,
                    });
                    if slot.call_sites == 0 {
                        slot.call_sites = count;
                    }
                    if !slot.sources.contains(&EntrySource::CallRoot) {
                        slot.sources.push(EntrySource::CallRoot);
                    }
                }
            }
            Err(e) if is_interrupted_sqlite_error(&e) || cancel.load(Ordering::Relaxed) => {
                return Err("cancelled".into());
            }
            Err(e) => {
                notes.push(format!("heuristic call-root scan unavailable: {e}"));
            }
        }

        // Populate outgoing call-site counts for resolved entries not already counted above.
        for ep in merged.values_mut() {
            if cancel.load(Ordering::Relaxed) {
                return Err("cancelled".into());
            }
            if ep.call_sites == 0
                && let EntryKind::Resolved { symbol_id, .. } = ep.kind
            {
                ep.call_sites = lookup.call_site_count(symbol_id)?;
            }
        }
    } else {
        notes.push("partial results while indexing — call roots pending".into());
    }

    // 9. Rank and cap at MAX_ENTRIES.
    let mut entries: Vec<EntryPoint> = merged.into_values().collect();
    entries.sort_by(|a, b| rank_key(a).cmp(&rank_key(b)));
    let truncated = entries.len() > MAX_ENTRIES;
    if truncated {
        notes.push(format!("showing top {MAX_ENTRIES} of {} entry points", entries.len()));
        entries.truncate(MAX_ENTRIES);
    }

    Ok(Discovery { entries, notes, partial, truncated })
}

fn rank_key(ep: &EntryPoint) -> (bool, u8, bool, Reverse<usize>, &str, u32, u32, &str) {
    // Explicit pins override test filtering; unpinned tests always go last.
    let demote_test = ep.is_test && !ep.is_pinned();
    (demote_test, ep.tier(), !ep.in_build, Reverse(ep.call_sites), ep.rel_path(), ep.line(), ep.col(), ep.name())
}

fn has_native_alias_caller(reader: &IndexReader, sym: &StoredSymbol) -> Result<bool, String> {
    let alt = match sym.name.strip_prefix('_') {
        Some(bare) if !bare.is_empty() => bare.to_string(),
        _ => format!("_{}", sym.name),
    };
    let rows = reader.incoming_calls(&alt, sym.lang, 1).map_err(|e| format!("index read failed: {e}"))?;
    Ok(!rows.is_empty())
}

fn resolve_java_main_entry(
    lookup: &mut SymLookup<'_>,
    merged: &mut HashMap<EntryId, EntryPoint>,
    class_name: &str,
    path_suffix: &str,
    source: EntrySource,
    in_build: &HashSet<String>,
) -> Result<(), String> {
    let all_mains = lookup.defs_by_name("main", Some(&[LanguageId::Java]))?;
    let owner_matches: Vec<(DefKey, Option<i64>)> = all_mains
        .into_iter()
        .filter(|(d, _)| {
            d.kind == SymbolKind::Method
                && d.qualified_name
                    .rsplit_once('.')
                    .is_some_and(|(owner, _)| owner.rsplit('.').next() == Some(class_name))
        })
        .collect();
    if owner_matches.is_empty() {
        return Ok(());
    }
    let path_matches: Vec<(DefKey, Option<i64>)> =
        owner_matches.iter().filter(|(d, _)| d.rel_path.ends_with(path_suffix)).cloned().collect();
    let chosen = if !path_matches.is_empty() { path_matches } else { owner_matches };
    for (def, sym_id) in chosen {
        let test = is_test_entry(&def.rel_path, &def.name, &def.qualified_name);
        let built = in_build.contains(&def.rel_path);
        let id = EntryId::Resolved(def.clone());
        let slot = merged.entry(id).or_insert_with(|| EntryPoint {
            kind: EntryKind::Resolved { def, symbol_id: sym_id },
            call_sites: 0,
            sources: Vec::new(),
            in_build: built,
            is_test: test,
        });
        if !slot.sources.contains(&source) {
            slot.sources.push(source.clone());
        }
        slot.in_build |= built;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linker_script_ignores_comments_and_preserves_line_col() {
        let src = "/*\n * ENTRY(FakeEntry)\n */\nSECTIONS {}\n  ENTRY(Reset_Handler)\nENTRY(SecondEntry)\n";
        let got = parse_linker_script(src).expect("should find ENTRY");
        assert_eq!(got.symbol, "Reset_Handler");
        assert_eq!(got.line, 4);
        assert_eq!(got.col, 2);

        let only_comment = "/* ENTRY(Ignored) */\nSECTIONS {}\n";
        assert!(parse_linker_script(only_comment).is_none());
    }

    #[test]
    fn link_flags_extracts_linker_entries_and_ignores_sed_or_echo_e() {
        let src = "\
LDFLAGS += -Wl,-e,_start -Wl,--entry=boot_entry\n\
LINKFLAGS = -e custom_start \\\n\
    --entry alt_entry\n\
all:\n\
\tsed -e 's/a/b/' foo.c\n\
\techo -e hello\n\
\ttest -e file.c\n\
";
        let got = parse_link_flags(src);
        assert_eq!(got, vec!["_start", "boot_entry", "custom_start", "alt_entry"]);
    }

    #[test]
    fn makefile_programs_expands_safely_and_never_runs_shell_functions() {
        let src = "\
SRCS := main.c util.c\n\
OBJS = $(SRCS:.c=.o)\n\
DANGEROUS := $(shell rm -rf /tmp/should_never_run)\n\
LOOP_A = $(LOOP_B)\n\
LOOP_B = $(LOOP_A)\n\
bin_PROGRAMS = app\n\
app_SOURCES = main.c\n\
fw: $(OBJS)\n\
\t$(CC) -o $@ $^\n\
bad: $(DANGEROUS) $(LOOP_A)\n\
";
        let files: HashSet<&str> = ["src/main.c", "src/util.c"].into_iter().collect();
        let progs = parse_makefile_programs(src, "src", &files);
        assert_eq!(
            progs,
            vec![
                TargetSpec { name: "app".into(), sources: vec!["src/main.c".into()] },
                TargetSpec { name: "fw".into(), sources: vec!["src/main.c".into(), "src/util.c".into()] },
            ]
        );
    }

    #[test]
    fn makefile_expansion_depth_limit_terminates() {
        let mut vars = HashMap::new();
        vars.insert("A".into(), "$(B) $(B)".into());
        vars.insert("B".into(), "$(A) $(A)".into());
        let mut budget = MakeBudget::new();
        let out = expand_make_value("$(A)", &vars, 0, &mut budget);
        assert!(out.len() <= MAKE_MAX_EXPAND_BYTES);
    }

    #[test]
    fn cmake_executables_expands_one_level_and_skips_aliases() {
        let src = "\
set(APP_SRCS src/main.c src/init.c)\n\
add_executable(my_app WIN32 ${APP_SRCS} ${UNKNOWN_VAR})\n\
add_executable(my_alias ALIAS my_app)\n\
";
        let got = parse_cmake_executables(src, "");
        assert_eq!(
            got,
            vec![TargetSpec { name: "my_app".into(), sources: vec!["src/main.c".into(), "src/init.c".into()] }]
        );
    }

    #[test]
    fn cargo_toml_discovers_explicit_default_and_example_bins() {
        let toml = "\
[package]\n\
name = \"demo\"\n\
[[bin]]\n\
name = \"cli\"\n\
path = \"src/cli.rs\"\n\
";
        let files: HashSet<&str> =
            ["src/cli.rs", "src/main.rs", "src/bin/tool.rs", "src/bin/sub/main.rs", "examples/ex1.rs"]
                .into_iter()
                .collect();
        let got = parse_cargo_toml(toml, "", &files);
        assert!(got.contains(&CargoTarget { name: "cli".into(), rel_path: "src/cli.rs".into(), is_example: false }));
        assert!(got.contains(&CargoTarget { name: "demo".into(), rel_path: "src/main.rs".into(), is_example: false }));
        assert!(got.contains(&CargoTarget {
            name: "tool".into(),
            rel_path: "src/bin/tool.rs".into(),
            is_example: false
        }));
        assert!(got.contains(&CargoTarget {
            name: "sub".into(),
            rel_path: "src/bin/sub/main.rs".into(),
            is_example: false
        }));
        assert!(got.contains(&CargoTarget {
            name: "ex1".into(),
            rel_path: "examples/ex1.rs".into(),
            is_example: true
        }));
    }

    #[test]
    fn bazel_npm_pyproject_java_and_compile_commands_parsers() {
        let bzl = "\
cc_binary(\n\
    name = \"server\",\n\
    srcs = [\"server.cc\", \"helper.cc\"],\n\
)\n\
cc_binary(\n\
    name = \"globbed\",\n\
    srcs = glob([\"*.cc\"]),\n\
)\n\
java_binary(\n\
    name = \"japp\",\n\
    main_class = \"com.example.App\",\n\
)\n";
        let btargets = parse_bazel_build(bzl, "svc");
        assert_eq!(btargets.len(), 2);
        assert_eq!(btargets[0].name, "server");
        assert_eq!(btargets[0].sources, vec!["svc/server.cc", "svc/helper.cc"]);
        assert_eq!(btargets[1].main_class.as_deref(), Some("com.example.App"));

        let pkg = r#"{"name":"web","main":"./dist/index","bin":{"cli":"./bin/cli.js"}}"#;
        let npm_files: HashSet<&str> = ["dist/index.js", "bin/cli.js"].into_iter().collect();
        let npm = parse_package_json(pkg, "", &npm_files);
        assert_eq!(
            npm,
            vec![
                NpmTarget { name: "cli".into(), rel_path: "bin/cli.js".into() },
                NpmTarget { name: "web".into(), rel_path: "dist/index.js".into() },
            ]
        );

        let py = "[project.scripts]\nmycli = \"mypkg.cli:main\"\n";
        let pys = parse_pyproject_toml(py, "");
        assert_eq!(pys.len(), 1);
        assert_eq!(pys[0].func, "main");
        assert!(pys[0].candidate_paths.contains(&"src/mypkg/cli.py".to_string()));

        let pom = "<mainClass>org.demo.Boot</mainClass>";
        let gradle = "application { mainClass = 'org.demo.Runner' }";
        assert_eq!(parse_java_main_classes(pom)[0].class_name, "Boot");
        assert_eq!(parse_java_main_classes(gradle)[0].class_name, "Runner");

        let cdb = r#"[
            {"directory":"/tmp/repo","command":"cc -c a.c","file":"src/a.c"},
            {"directory":"/tmp/repo","command":"cc -c b.c","file":"src/b.c"},
            {"directory":"/tmp/repo","command":"cc -c c.c","file":"src/c.c"}
        ]"#;
        let (rows, trunc) = parse_compile_commands(cdb, 2).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(trunc);
    }

    #[test]
    fn test_classification_covers_paths_names_and_rust_mod_tests() {
        assert!(is_test_entry("tests/main.c", "main", "main"));
        assert!(is_test_entry("examples/demo.rs", "main", "main"));
        assert!(is_test_entry("src/foo_test.go", "main", "main"));
        assert!(is_test_entry("src/test_cli.py", "main", "main"));
        assert!(is_test_entry("src/AppTest.java", "main", "AppTest.main"));
        assert!(is_test_entry("src/lib.rs", "helper", "tests::helper"));
        assert!(is_test_entry("src/lib.rs", "test_boot", "test_boot"));
        assert!(!is_test_entry("src/main.c", "main", "main"));
        assert!(!is_test_entry("src/contest.c", "main", "main"));
    }

    #[test]
    fn rust_extractor_qualifies_functions_inside_mod_tests() {
        let src = "fn main() {}\n#[cfg(test)]\nmod tests {\n    fn harness() {}\n}\n";
        let tree = languages::parse(LanguageId::Rust, src.as_bytes()).unwrap();
        let ex = crate::syntax::extract::extract(
            LanguageId::Rust,
            &tree,
            src.as_bytes(),
            &crate::syntax::extract::ExtractOptions::default(),
        );
        let harness = ex.symbols.iter().find(|s| s.name == "harness").expect("harness symbol");
        assert_eq!(harness.qualified_name, "tests::harness");
        assert!(is_test_entry("src/main.rs", &harness.name, &harness.qualified_name));
    }

    #[test]
    fn pinned_test_outranks_unpinned_production_entry() {
        let make_ep =
            |rel: &str, name: &str, sources: Vec<EntrySource>, is_test: bool, in_build: bool, calls: usize| {
                EntryPoint {
                    kind: EntryKind::Resolved {
                        def: DefKey {
                            rel_path: rel.into(),
                            lang: LanguageId::C,
                            qualified_name: name.into(),
                            name: name.into(),
                            kind: SymbolKind::Function,
                            line: 1,
                            col: 0,
                        },
                        symbol_id: Some(1),
                    },
                    call_sites: calls,
                    sources,
                    in_build,
                    is_test,
                }
            };

        let mut list = [
            make_ep("tests/t.c", "test_a", vec![EntrySource::Language], true, false, 10),
            make_ep("src/main.c", "main", vec![EntrySource::Language], false, true, 5),
            make_ep("tests/harness.c", "run_harness", vec![EntrySource::Pinned], true, false, 1),
            make_ep("start.S", "Reset_Handler", vec![EntrySource::Linker { file: "board.ld".into() }], false, false, 2),
        ];
        list.sort_by(|a, b| rank_key(a).cmp(&rank_key(b)));
        let names: Vec<&str> = list.iter().map(EntryPoint::name).collect();
        assert_eq!(names, vec!["run_harness", "Reset_Handler", "main", "test_a"]);
        assert!(list[0].is_eligible_for_auto(), "pinned test must be eligible for auto");
        assert!(!list[3].is_eligible_for_auto(), "unpinned test must stay excluded from auto");
    }

    #[test]
    fn makefile_suffix_subst_bounds_memory_on_adversarial_expansion() {
        let words = "a ".repeat(32_768);
        let suffix = "x".repeat(180 * 1024);
        let src = format!("A := {words}\nB := $(A:={suffix})\nbin_PROGRAMS = app\napp_SOURCES = $(B)\n");
        let files: HashSet<&str> = ["main.c"].into_iter().collect();
        let progs = parse_makefile_programs(&src, "", &files);
        assert!(progs.is_empty());

        let mut vars = HashMap::new();
        vars.insert("A".into(), words);
        let mut budget = MakeBudget::new();
        let out = expand_make_value(&format!("$(A:={suffix})"), &vars, 0, &mut budget);
        assert!(out.len() <= MAKE_MAX_EXPAND_BYTES);
    }

    #[test]
    fn makefile_adversarial_plus_eq_unclosed_parens_and_many_targets_stay_bounded() {
        // 1. 32k `+=` appends must mutate in place and cap at MAKE_MAX_EXPAND_BYTES.
        let mut plus_eq = String::new();
        for _ in 0..32_768 {
            plus_eq.push_str("X += a\n");
        }
        let files: HashSet<&str> = ["main.c"].into_iter().collect();
        assert!(parse_makefile_programs(&plus_eq, "", &files).is_empty());

        // 2. Unclosed `$(` chains must stay linear.
        let unclosed = format!("X := {}\n", "$(".repeat(64_000));
        assert!(parse_makefile_programs(&unclosed, "", &files).is_empty());

        // 3. Large target x source cross-product must stay bounded.
        let mut src_names = Vec::with_capacity(600);
        for i in 0..600 {
            src_names.push(format!("f{i}.c"));
        }
        let files_many: HashSet<&str> = src_names.iter().map(String::as_str).collect();
        let mut rule = format!("S := {}\n", src_names.join(" "));
        for i in 0..2_000 {
            rule.push_str(&format!("t{i} "));
        }
        rule.push_str(": $(S)\n");
        let progs = parse_makefile_programs(&rule, "", &files_many);
        let total_srcs: usize = progs.iter().map(|p| p.sources.len()).sum();
        assert!(progs.len() <= MAKE_MAX_TARGETS);
        assert!(total_srcs <= MAKE_MAX_TOTAL_SOURCES);
    }

    #[test]
    fn cmake_adversarial_oom_chained_expansion_unclosed_parens_and_inline_vars() {
        // Valid inline single-value var expansion still works.
        let valid = "set(SRC_DIR src)\nset(FILES main.c)\nadd_executable(app ${SRC_DIR}/${FILES})\n";
        let got = parse_cmake_executables(valid, "");
        assert_eq!(got, vec![TargetSpec { name: "app".into(), sources: vec!["src/main.c".into()] }]);

        // 1. Oversized inline repetition (both within and above CMAKE_MAX_CALL_BYTES) cannot OOM.
        let big = "a".repeat(2_048);
        let reps_in_call = "${A}".repeat(2_000);
        let oom_in_call = format!("set(A \"{big}\")\nadd_executable(app \"{reps_in_call}\")\n");
        assert!(parse_cmake_executables(&oom_in_call, "").is_empty());
        let reps_huge = "${A}".repeat(10_000);
        let oom_huge = format!("set(A \"{big}\")\nadd_executable(app \"{reps_huge}\")\n");
        assert!(parse_cmake_executables(&oom_huge, "").is_empty());

        // 2. Chained `2^k` variable expansion is strictly one-level and discarded.
        let mut chained = String::from("set(V0 aaaa)\n");
        for i in 1..=30 {
            chained.push_str(&format!("set(V{i} \"${{V{}}}x${{V{}}}\")\n", i - 1, i - 1));
        }
        chained.push_str("add_executable(app \"${V30}/main.c\")\n");
        assert!(parse_cmake_executables(&chained, "").is_empty());

        // 3. Unclosed non-target and target parens stay bounded.
        let unclosed_other = "a(".repeat(64_000);
        assert!(parse_cmake_executables(&unclosed_other, "").is_empty());
        let unclosed_set = "set(".repeat(32_000);
        assert!(parse_cmake_executables(&unclosed_set, "").is_empty());

        // 4. Repeated multi-value var expansion deduplicates and respects caps.
        let mut list = String::from("set(S");
        for i in 0..400 {
            list.push_str(&format!(" s{i}.c"));
        }
        list.push_str(")\nadd_executable(app");
        for _ in 0..200 {
            list.push_str(" ${S}");
        }
        list.push_str(")\n");
        let parsed = parse_cmake_executables(&list, "");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].sources.len(), 400);
    }

    #[test]
    fn cargo_toml_explicit_example_resolves_subdir_main_and_binary_search() {
        let toml = "\
[package]\n\
name = \"demo\"\n\
autoexamples = false\n\
[[example]]\n\
name = \"sub_ex\"\n\
[[example]]\n\
name = \"flat_ex\"\n\
";
        let files: HashSet<&str> =
            ["examples/sub_ex/main.rs", "examples/flat_ex.rs", "src/main.rs"].into_iter().collect();
        let got = parse_cargo_toml(toml, "", &files);
        assert!(got.contains(&CargoTarget {
            name: "sub_ex".into(),
            rel_path: "examples/sub_ex/main.rs".into(),
            is_example: true,
        }));
        assert!(got.contains(&CargoTarget {
            name: "flat_ex".into(),
            rel_path: "examples/flat_ex.rs".into(),
            is_example: true,
        }));

        // Prefix binary search isolates a nested crate's bins/examples from sibling crates.
        let auto_toml = "[package]\nname = \"crate_a\"\n";
        let mono_files: HashSet<&str> = [
            "crates/a/src/bin/tool.rs",
            "crates/a/examples/demo/main.rs",
            "crates/b/src/bin/other.rs",
            "crates/b/examples/other_ex.rs",
        ]
        .into_iter()
        .collect();
        let mono_got = parse_cargo_toml(auto_toml, "crates/a", &mono_files);
        assert_eq!(
            mono_got,
            vec![
                CargoTarget { name: "tool".into(), rel_path: "crates/a/src/bin/tool.rs".into(), is_example: false },
                CargoTarget {
                    name: "demo".into(),
                    rel_path: "crates/a/examples/demo/main.rs".into(),
                    is_example: true,
                },
            ]
        );
    }

    #[test]
    fn match_pin_in_defs_disambiguates_same_line_col_and_rejects_cross_qualifier() {
        let mk_def = |qname: &str, name: &str, line: u32, col: u32| DefKey {
            rel_path: "src/app.cpp".into(),
            lang: LanguageId::Cpp,
            qualified_name: qname.into(),
            name: name.into(),
            kind: SymbolKind::Method,
            line,
            col,
        };

        // Same-line overloads disambiguated by `pin.col` (both exact line and shifted together).
        let overloads = vec![(mk_def("A::f", "f", 10, 5), Some(1)), (mk_def("A::f", "f", 10, 22), Some(2))];
        let pin_second = PinnedEntry {
            rel_path: "src/app.cpp".into(),
            line: 10,
            col: 22,
            name: "f".into(),
            qualified_name: "A::f".into(),
        };
        assert_eq!(match_pin_in_defs(&pin_second, &overloads), FileDefMatch::Found(overloads[1].0.clone(), Some(2)));

        let pin_shifted = PinnedEntry { line: 7, ..pin_second.clone() };
        assert_eq!(match_pin_in_defs(&pin_shifted, &overloads), FileDefMatch::Found(overloads[1].0.clone(), Some(2)));

        let pin_unknown_col = PinnedEntry { col: 0, ..pin_second.clone() };
        assert_eq!(match_pin_in_defs(&pin_unknown_col, &overloads), FileDefMatch::Ambiguous);

        // Deleted `A::init` must NOT silently rebind to `B::init` or free function `init`.
        let other_owner = vec![(mk_def("B::init", "init", 12, 4), Some(3)), (mk_def("init", "init", 20, 4), Some(4))];
        let pin_a = PinnedEntry {
            rel_path: "src/app.cpp".into(),
            line: 12,
            col: 4,
            name: "init".into(),
            qualified_name: "A::init".into(),
        };
        assert_eq!(match_pin_in_defs(&pin_a, &other_owner), FileDefMatch::Missing);

        // Strict `DefKey` helper (`match_def_in_file_rows`) also refuses cross-owner fallback.
        let b_stored = StoredSymbol {
            id: 3,
            file_id: 1,
            rel_path: "src/app.cpp".into(),
            lang: LanguageId::Cpp,
            name: "init".into(),
            qualified_name: "B::init".into(),
            owner_type: Some("B".into()),
            kind: SymbolKind::Method,
            visibility: crate::model::Visibility::Public,
            is_declaration: false,
            line: 12,
            col: 4,
            start_line: 12,
            end_line: 14,
            signature: "void B::init()".into(),
            parent_symbol_id: None,
        };
        assert_eq!(match_def_in_file_rows(&mk_def("A::init", "init", 12, 4), &[b_stored]), FileDefMatch::Missing);

        // Legacy pin without `qualified_name` still resolves by unqualified name.
        let legacy_pin = PinnedEntry { qualified_name: String::new(), ..pin_a };
        assert_eq!(
            match_pin_in_defs(&legacy_pin, &other_owner[..1]),
            FileDefMatch::Found(other_owner[0].0.clone(), Some(3))
        );
    }

    #[test]
    fn compile_commands_fast_path_skips_external_paths_and_caches_dir_canon() {
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.c"), "int main(void) { return 0; }\n").unwrap();
        std::fs::write(root.join("src/util.c"), "void util(void) {}\n").unwrap();

        let files_set: HashSet<&str> = ["src/main.c", "src/util.c"].into_iter().collect();
        let cancel = AtomicBool::new(false);

        // 1. 20,000 external paths + normalized workspace paths must do ZERO canonicalize syscalls.
        let mut pairs = Vec::with_capacity(20_002);
        for i in 0..20_000 {
            pairs.push((format!("/nonexistent-external-mount-{i}/dir"), format!("f{i}.c")));
        }
        pairs.push((root.join("build").to_string_lossy().into_owned(), "../src/main.c".into()));
        pairs.push((".".into(), "src/util.c".into()));

        let (in_build, canon_calls) = resolve_compile_commands_paths(pairs, &root, &root, &files_set, &cancel).unwrap();
        assert_eq!(canon_calls, 0, "fast path and external skipping must not issue canonicalize calls");
        assert!(in_build.contains("src/main.c"));
        assert!(in_build.contains("src/util.c"));

        // 2. Internal symlinked directory caches canonicalization across repeated files;
        //    escaping symlink is rejected.
        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().unwrap();
            std::fs::write(outside.path().join("secret.c"), "int main(void) { return 0; }\n").unwrap();
            std::os::unix::fs::symlink(root.join("src"), root.join("src_link")).unwrap();
            std::os::unix::fs::symlink(outside.path(), root.join("escape_link")).unwrap();

            let mut link_pairs = Vec::new();
            for _ in 0..20 {
                link_pairs.push((root.to_string_lossy().into_owned(), "src_link/main.c".into()));
                link_pairs.push((root.to_string_lossy().into_owned(), "src_link/util.c".into()));
                link_pairs.push((root.to_string_lossy().into_owned(), "escape_link/secret.c".into()));
            }
            let (in_build, canon_calls) =
                resolve_compile_commands_paths(link_pairs, &root, &root, &files_set, &cancel).unwrap();
            assert_eq!(canon_calls, 2, "each symlinked directory should canonicalize at most once");
            assert!(in_build.contains("src/main.c"));
            assert!(in_build.contains("src/util.c"));
            assert_eq!(in_build.len(), 2);
        }

        // 3. Thousands of nonexistent in-workspace directories hit the canonicalize cap.
        let missing_pairs: Vec<(String, String)> =
            (0..3_000).map(|i| (root.to_string_lossy().into_owned(), format!("missing_{i}/a.c"))).collect();
        let (in_build, canon_calls) =
            resolve_compile_commands_paths(missing_pairs, &root, &root, &files_set, &cancel).unwrap();
        assert!(in_build.is_empty());
        assert_eq!(canon_calls, MAX_COMPILE_DB_CANON_CALLS);
    }

    #[test]
    fn discover_asm_only_names_not_starved_by_c_symbols() {
        use crate::index::store::{IndexedFile, Store};
        use crate::model::{ExtractedSymbol, FileExtract, Visibility};
        use crate::nav::buffer::DiskStamp;

        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let store = Store::open_in(cache.path(), 2).unwrap();
        let mut w = store.writer().unwrap();

        let mk_sym = |name: &str, kind: SymbolKind| ExtractedSymbol {
            name: name.into(),
            qualified_name: name.into(),
            kind,
            visibility: Visibility::Public,
            is_declaration: false,
            owner_type: None,
            line: 0,
            col: 0,
            start_line: 0,
            end_line: 1,
            signature: name.into(),
            parent: None,
        };

        // Insert more than UNSCOPED_NAME_LIMIT C functions named `start` sorting ahead of `z_boot.S`.
        let mut batch = Vec::with_capacity(UNSCOPED_NAME_LIMIT + 17);
        let mut files: Vec<Arc<str>> = Vec::with_capacity(UNSCOPED_NAME_LIMIT + 17);
        for i in 0..(UNSCOPED_NAME_LIMIT + 16) {
            let rel = format!("a_{i:04}.c");
            files.push(Arc::from(rel.as_str()));
            batch.push(IndexedFile {
                rel_path: rel,
                lang: LanguageId::C,
                stamp: DiskStamp { mtime_ns: 1, size: 10 },
                line_count: 2,
                extract: FileExtract { symbols: vec![mk_sym("start", SymbolKind::Function)], ..Default::default() },
            });
        }
        files.push(Arc::from("z_boot.S"));
        batch.push(IndexedFile {
            rel_path: "z_boot.S".into(),
            lang: LanguageId::Assembly,
            stamp: DiskStamp { mtime_ns: 1, size: 10 },
            line_count: 2,
            extract: FileExtract { symbols: vec![mk_sym("start", SymbolKind::Label)], ..Default::default() },
        });
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();

        let cancel = Arc::new(AtomicBool::new(false));
        let disc = discover(
            &DiscoverInput {
                root,
                files: Arc::new(files),
                reader: store.reader(),
                arena_snapshot: None,
                pins: Vec::new(),
                config_symbols: Vec::new(),
            },
            &cancel,
        )
        .unwrap();

        assert!(
            disc.entries.iter().any(|e| e.rel_path() == "z_boot.S" && e.name() == "start"),
            "Assembly `start` label must not be starved by >256 C `start` functions: {:?}",
            disc.entries
        );
        assert!(
            !disc.notes.iter().any(|n| n.contains("match limit")),
            "C functions named `start` must not trigger false unscoped truncation note: {:?}",
            disc.notes
        );
    }
}
