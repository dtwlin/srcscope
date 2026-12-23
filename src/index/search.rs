//! Parallel workspace search (ripgrep's search engine) for references and grep.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use grep_matcher::Matcher;
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder, sinks::Lossy};
use ignore::WalkState;

use crate::index::walker::walk_builder;
use crate::model::LanguageId;
use crate::syntax::languages;
use crate::util::truncate_on_char_boundary;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SearchKind {
    /// Whole-word literal match of an identifier (for `gr`).
    Word(String),
    /// User regular expression (for workspace grep); smart case.
    Regex(String),
}

#[derive(Clone, Debug)]
pub struct SearchRequest {
    pub root: PathBuf,
    pub kind: SearchKind,
    pub excludes: Vec<String>,
    pub threads: usize,
    pub max_total: usize,
    pub max_per_file: usize,
}

/// Syntactic role of a code reference hit (for `gr` badges and `[W]`/`[R]` filtering).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefKind {
    Read,
    Write,
    Call,
}

impl RefKind {
    pub fn badge(self) -> &'static str {
        match self {
            RefKind::Read => "[R]",
            RefKind::Write => "[W]",
            RefKind::Call => "[C]",
        }
    }
}

/// One matching line. `line` is 0-based; `col` is the byte offset of the first match.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    pub rel_path: Arc<str>,
    pub line: u32,
    pub col: u32,
    pub text: String,
    /// `Some(true)` when the match is inside a comment or string literal.
    pub in_comment_or_string: Option<bool>,
    /// Read/Write/Call classification for code hits (`None` when unfiltered or in comment/string).
    pub ref_kind: Option<RefKind>,
}

#[derive(Clone, Debug, Default)]
pub struct SearchResult {
    pub hits: Vec<Hit>,
    pub truncated: bool,
    pub files_with_hits: usize,
    /// Set when the references came from a trusted language server.
    pub exact_server: Option<&'static str>,
}

pub fn build_matcher(kind: &SearchKind) -> Result<RegexMatcher, String> {
    const REGEX_LIMIT: usize = 4 << 20;
    match kind {
        SearchKind::Word(w) => RegexMatcherBuilder::new()
            .word(true)
            .case_insensitive(false)
            .size_limit(REGEX_LIMIT)
            .dfa_size_limit(REGEX_LIMIT)
            .build(&regex::escape(w))
            .map_err(|e| e.to_string()),
        SearchKind::Regex(r) => RegexMatcherBuilder::new()
            .case_smart(true)
            .size_limit(REGEX_LIMIT)
            .dfa_size_limit(REGEX_LIMIT)
            .build(r)
            .map_err(|e| e.to_string()),
    }
}

/// Runs a search to completion (or cancellation). Hits are sorted by path and line.
pub fn search(req: &SearchRequest, cancel: &AtomicBool) -> Result<SearchResult, String> {
    let matcher = build_matcher(&req.kind)?;
    let total = AtomicUsize::new(0);
    let truncated = AtomicBool::new(false);
    let results: Mutex<Vec<Hit>> = Mutex::new(Vec::new());
    let root = req.root.clone();
    walk_builder(&req.root, &req.excludes, req.threads).build_parallel().run(|| {
        let matcher = matcher.clone();
        let root = root.clone();
        let (total, truncated, results) = (&total, &truncated, &results);
        let mut searcher = SearcherBuilder::new()
            .line_number(true)
            .bom_sniffing(false)
            .heap_limit(Some(64 << 20))
            .binary_detection(BinaryDetection::quit(b'\x00'))
            .build();
        Box::new(move |entry| {
            if cancel.load(Ordering::Relaxed) || truncated.load(Ordering::Relaxed) {
                return WalkState::Quit;
            }
            let Ok(entry) = entry else { return WalkState::Continue };
            if !entry.file_type().is_some_and(|t| t.is_file()) {
                return WalkState::Continue;
            }
            let hits = search_file(&mut searcher, &matcher, &root, entry.path(), req.max_per_file, cancel);
            if hits.is_empty() {
                return WalkState::Continue;
            }
            let n = hits.len();
            let before = total.fetch_add(n, Ordering::Relaxed);
            let keep = req.max_total.saturating_sub(before).min(n);
            if keep < n {
                truncated.store(true, Ordering::Relaxed);
            }
            if keep > 0 {
                results.lock().unwrap_or_else(|e| e.into_inner()).extend(hits.into_iter().take(keep));
            }
            if truncated.load(Ordering::Relaxed) { WalkState::Quit } else { WalkState::Continue }
        })
    });
    if cancel.load(Ordering::Relaxed) {
        return Err("cancelled".into());
    }
    let mut hits = results.into_inner().unwrap_or_else(|e| e.into_inner());
    hits.sort_by(|a, b| a.rel_path.cmp(&b.rel_path).then(a.line.cmp(&b.line)));
    let mut files = 0;
    let mut last: Option<&Arc<str>> = None;
    for h in &hits {
        if last != Some(&h.rel_path) {
            files += 1;
            last = Some(&h.rel_path);
        }
    }
    Ok(SearchResult { hits, truncated: truncated.load(Ordering::Relaxed), files_with_hits: files, exact_server: None })
}

/// Converts LSP `textDocument/references` locations into [`SearchResult`] off the UI thread,
/// hydrating line snippets via [`crate::nav::buffer::read_regular_text`] and classifying
/// `[R]`/`[W]`/`[C]` roles via [`classify_hits`].
pub fn hits_from_lsp_locations(
    root: &Path,
    locs: &[crate::lsp::proto::LspLocation],
    enc: crate::lsp::proto::PositionEncoding,
    server_name: &'static str,
    max_file_bytes: u64,
    cancel: &AtomicBool,
) -> SearchResult {
    use std::collections::HashMap;
    let mut by_file: HashMap<&Path, Vec<&crate::lsp::proto::LspLocation>> = HashMap::new();
    let truncated = locs.len() > 2000;
    for loc in locs.iter().take(2000) {
        by_file.entry(loc.path.as_path()).or_default().push(loc);
    }
    let mut hits = Vec::with_capacity(locs.len().min(2000));
    for (path, file_locs) in by_file {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let rel: Arc<str> = Arc::from(crate::workspace::rel_path(root, path).as_str());
        let text_owned = crate::nav::buffer::read_regular_text(path, max_file_bytes)
            .ok()
            .flatten()
            .map(|(b, _)| String::from_utf8_lossy(&b).into_owned());
        let lines: Vec<&str> = text_owned
            .as_deref()
            .map(|s| s.lines().map(|l| l.strip_suffix('\r').unwrap_or(l)).collect())
            .unwrap_or_default();
        for loc in file_locs {
            let line_str = lines.get(loc.line as usize).copied().unwrap_or("");
            let byte_col = crate::lsp::proto::lsp_col_to_byte(line_str, loc.lsp_col, enc);
            let snippet = truncate_on_char_boundary(line_str, 512).to_string();
            hits.push(Hit {
                rel_path: rel.clone(),
                line: loc.line,
                col: byte_col as u32,
                text: snippet,
                in_comment_or_string: Some(false),
                ref_kind: None,
            });
        }
    }
    hits.sort_by(|a, b| a.rel_path.cmp(&b.rel_path).then(a.line.cmp(&b.line)).then(a.col.cmp(&b.col)));
    classify_hits(root, &mut hits, 150, max_file_bytes, std::time::Duration::from_millis(400), cancel);
    // LSP references are semantically verified code references, never hide them as comment false positives.
    for h in &mut hits {
        h.in_comment_or_string = Some(false);
    }
    let mut files = 0;
    let mut last: Option<&Arc<str>> = None;
    for h in &hits {
        if last != Some(&h.rel_path) {
            files += 1;
            last = Some(&h.rel_path);
        }
    }
    SearchResult { hits, truncated, files_with_hits: files, exact_server: Some(server_name) }
}

fn search_file(
    searcher: &mut Searcher,
    matcher: &RegexMatcher,
    root: &Path,
    path: &Path,
    max: usize,
    cancel: &AtomicBool,
) -> Vec<Hit> {
    let Ok((file, _)) = crate::nav::buffer::open_regular(path) else {
        return Vec::new();
    };
    let rel: Arc<str> = Arc::from(crate::workspace::rel_path(root, path).as_str());
    let mut hits = Vec::new();
    let _ = searcher.search_file(
        matcher,
        &file,
        Lossy(|lnum, line| {
            if cancel.load(Ordering::Relaxed) {
                return Ok(false);
            }
            let line = line.trim_end_matches(['\n', '\r']);
            let col = matcher.find(line.as_bytes()).ok().flatten().map(|m| m.start()).unwrap_or(0);
            hits.push(Hit {
                rel_path: rel.clone(),
                line: lnum.saturating_sub(1) as u32,
                col: col as u32,
                text: truncate_on_char_boundary(line, 400).to_string(),
                in_comment_or_string: None,
                ref_kind: None,
            });
            Ok(hits.len() < max)
        }),
    );
    hits
}

/// Marks hits inside comments or string literals using Tree-sitter, parsing each file once.
/// Stops after `max_files` files, `budget`, or `cancel`; remaining hits stay unchecked (`None`).
pub fn classify_hits(
    root: &Path,
    hits: &mut [Hit],
    max_files: usize,
    max_bytes: u64,
    budget: std::time::Duration,
    cancel: &AtomicBool,
) {
    let deadline = std::time::Instant::now() + budget;
    let mut files_done = 0;
    let mut i = 0;
    while i < hits.len() {
        let mut j = i;
        while j < hits.len() && hits[j].rel_path == hits[i].rel_path {
            j += 1;
        }
        if files_done >= max_files || std::time::Instant::now() >= deadline || cancel.load(Ordering::Relaxed) {
            break;
        }
        let path = root.join(hits[i].rel_path.as_ref());
        files_done += 1;
        if let Some(verdicts) = classify_file(&path, &hits[i..j], max_bytes, deadline, cancel) {
            for (h, (in_cs, kind)) in hits[i..j].iter_mut().zip(verdicts) {
                h.in_comment_or_string = Some(in_cs);
                h.ref_kind = kind;
            }
        }
        i = j;
    }
}

fn classify_file(
    path: &Path,
    hits: &[Hit],
    max_bytes: u64,
    deadline: std::time::Instant,
    cancel: &AtomicBool,
) -> Option<Vec<(bool, Option<RefKind>)>> {
    let (bytes, _) = crate::nav::buffer::read_regular_text(path, max_bytes).ok().flatten()?;
    let lang = languages::detect(path, &bytes[..bytes.len().min(8192)]);
    let text = String::from_utf8_lossy(&bytes);
    let line_starts: Vec<usize> = std::iter::once(0).chain(text.match_indices('\n').map(|(i, _)| i + 1)).collect();
    let offset = |h: &Hit| line_starts.get(h.line as usize).map(|s| s + h.col as usize);
    if lang == LanguageId::Assembly {
        return Some(classify_asm_file(&text, &line_starts, hits));
    }
    let tree = languages::parse_deadline(lang, text.as_bytes(), deadline, Some(cancel))?;
    let mut cursor = tree.walk();
    Some(
        hits.iter()
            .map(|h| {
                let Some(b) = offset(h) else { return (false, Some(RefKind::Read)) };
                cursor.reset(tree.root_node());
                loop {
                    let n = cursor.node();
                    if b < n.start_byte() || b >= n.end_byte() {
                        return (false, Some(RefKind::Read));
                    }
                    let k = n.kind();
                    if k.contains("comment") || k.contains("string") || k == "char_literal" || k == "rune_literal" {
                        return (true, None);
                    }
                    if cursor.goto_first_child_for_byte(b).is_none() {
                        return (false, Some(classify_code_ref(n, lang, text.as_bytes())));
                    }
                }
            })
            .collect(),
    )
}

/// Classifies a non-comment/non-string identifier leaf as `Write`, `Call`, or `Read` by
/// inspecting its enclosing AST expression.
fn classify_code_ref(leaf: tree_sitter::Node, lang: LanguageId, src: &[u8]) -> RefKind {
    // Climb through target-preserving wrappers (`s.field`, `ns::fn`, `arr[i]`, `*ptr`, `(x)`).
    let mut cur = leaf;
    for _ in 0..16 {
        let Some(p) = cur.parent() else { break };
        let pk = p.kind();
        let climbs = match pk {
            "field_expression" | "selector_expression" | "field_access" => p.child_by_field_name("field") == Some(cur),
            "member_expression" => p.child_by_field_name("property") == Some(cur),
            "attribute" => p.child_by_field_name("attribute") == Some(cur),
            "scoped_identifier" | "qualified_identifier" | "scoped_type_identifier" => {
                p.child_by_field_name("name") == Some(cur)
            }
            "generic_function" => p.child_by_field_name("function") == Some(cur),
            "subscript_expression" | "index_expression" | "subscript" | "array_access" => {
                // `arr[i] = 1`: `arr` climbs to the subscript expression; `i` does not.
                p.child_by_field_name("argument") == Some(cur)
                    || p.child_by_field_name("value") == Some(cur)
                    || p.child_by_field_name("operand") == Some(cur)
                    || p.child_by_field_name("object") == Some(cur)
                    || p.child_by_field_name("array") == Some(cur)
                    || (p.named_child(0) == Some(cur) && p.named_child_count() >= 2)
            }
            "parenthesized_expression" => true,
            "unary_expression" | "pointer_expression" => {
                // Dereference `*p = 1` climbs to the assignment check.
                src.get(p.start_byte()..p.end_byte()).is_some_and(|b| b.starts_with(b"*"))
            }
            _ => false,
        };
        if climbs {
            cur = p;
        } else {
            break;
        }
    }

    if let Some(p) = cur.parent() {
        let pk = p.kind();
        // 1. Direct write expressions: assignments, compound assignments, ++/--, &mut, &out.
        if is_assignment_lhs(p, cur) {
            return RefKind::Write;
        }
        // Multi-target LHS (`a, b = 1, 2` in Python/Go): `cur` sits inside `pattern_list` or `expression_list`.
        if matches!(pk, "pattern_list" | "tuple_pattern" | "expression_list" | "list_pattern")
            && let Some(gp) = p.parent()
            && is_assignment_lhs(gp, p)
        {
            return RefKind::Write;
        }
        if matches!(pk, "update_expression" | "inc_statement" | "dec_statement") {
            return RefKind::Write;
        }
        if pk == "unary_expression"
            && let Some(bytes) = src.get(p.start_byte()..p.end_byte())
            && (bytes.starts_with(b"++")
                || bytes.starts_with(b"--")
                || bytes.ends_with(b"++")
                || bytes.ends_with(b"--"))
        {
            return RefKind::Write;
        }
        // Rust `&mut x`.
        if pk == "reference_expression" {
            let mut c = p.walk();
            if p.children(&mut c).any(|ch| ch.kind() == "mutable_specifier" || ch.kind() == "mut") {
                return RefKind::Write;
            }
        }
        // C/C++/Go address-of passed as a function argument (`foo(&out)`).
        if matches!(pk, "pointer_expression" | "unary_expression")
            && matches!(lang, LanguageId::C | LanguageId::Cpp | LanguageId::Go)
            && src.get(p.start_byte()..p.end_byte()).is_some_and(|b| b.starts_with(b"&"))
            && p.parent().is_some_and(|gp| matches!(gp.kind(), "argument_list" | "arguments"))
        {
            return RefKind::Write;
        }
        // Bash `VAR=1`.
        if pk == "variable_assignment" && p.child_by_field_name("name") == Some(cur) {
            return RefKind::Write;
        }

        // 2. Call sites.
        if matches!(pk, "call_expression" | "call") && p.child_by_field_name("function") == Some(cur) {
            return RefKind::Call;
        }
        if pk == "method_invocation" && p.child_by_field_name("name") == Some(leaf) {
            return RefKind::Call;
        }
        if pk == "macro_invocation" && p.child_by_field_name("macro") == Some(cur) {
            return RefKind::Call;
        }
        if pk == "new_expression"
            && (p.child_by_field_name("constructor") == Some(cur) || p.child_by_field_name("type") == Some(cur))
        {
            return RefKind::Call;
        }
        if pk == "object_creation_expression" && p.child_by_field_name("type") == Some(cur) {
            return RefKind::Call;
        }
        if pk == "command_name" || (pk == "command" && p.child_by_field_name("name") == Some(cur)) {
            return RefKind::Call;
        }
    }
    if leaf.parent().is_some_and(|p| p.kind() == "command_name") {
        return RefKind::Call;
    }
    RefKind::Read
}

fn is_assignment_lhs(parent: tree_sitter::Node, child: tree_sitter::Node) -> bool {
    matches!(
        parent.kind(),
        "assignment_expression"
            | "augmented_assignment_expression"
            | "compound_assignment_expr"
            | "assignment"
            | "augmented_assignment"
            | "assignment_statement"
            | "short_var_declaration"
    ) && parent.child_by_field_name("left") == Some(child)
}

fn classify_asm_file(text: &str, line_starts: &[usize], hits: &[Hit]) -> Vec<(bool, Option<RefKind>)> {
    use crate::syntax::asm;
    let dialect = asm::detect_dialect(text);
    let line_of = |i: usize| {
        let s = line_starts[i];
        let e = line_starts.get(i + 1).map(|e| e - 1).unwrap_or(text.len());
        &text[s..e.max(s)]
    };
    let mut out = vec![(false, Some(RefKind::Read)); hits.len()];
    let mut order: Vec<usize> = (0..hits.len()).collect();
    order.sort_by_key(|&i| hits[i].line);
    let mut state = asm::LineState::default();
    let mut next_line = 0usize;
    type AsmSpans = Vec<(usize, usize, crate::model::HighlightKind)>;
    let mut last_line: Option<(usize, AsmSpans)> = None;
    for idx in order {
        let target = hits[idx].line as usize;
        if target >= line_starts.len() {
            continue;
        }
        let spans = match &last_line {
            Some((l, sp)) if *l == target => sp.as_slice(),
            _ => {
                while next_line < target {
                    state = asm::highlight_line(line_of(next_line), dialect, state).1;
                    next_line += 1;
                }
                let (sp, next_state) = asm::highlight_line(line_of(target), dialect, state);
                state = next_state;
                next_line = target + 1;
                last_line = Some((target, sp));
                &last_line.as_ref().unwrap().1
            }
        };
        let col = hits[idx].col as usize;
        let in_cs = spans.iter().any(|&(s, e, k)| {
            s <= col
                && col < e
                && matches!(k, crate::model::HighlightKind::Comment | crate::model::HighlightKind::String)
        });
        if in_cs {
            out[idx] = (true, None);
        } else {
            let line = line_of(target);
            let is_call = spans.iter().any(|&(s, e, k)| {
                k == crate::model::HighlightKind::Instruction
                    && e <= col
                    && line.get(s..e).map(|m| m.to_ascii_lowercase()).is_some_and(|m| {
                        matches!(m.as_str(), "call" | "callq" | "bl" | "blr" | "jal" | "jalr" | "jmp" | "b" | "j")
                    })
            });
            out[idx] = (false, Some(if is_call { RefKind::Call } else { RefKind::Read }));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace() -> (tempfile::TempDir, PathBuf) {
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/a.c"),
            "int foo(void);\n// foo in a comment\nint bar = foo();\nchar *s = \"foo\";\nint foobar;\n",
        )
        .unwrap();
        std::fs::write(root.join("src/b.rs"), "fn foo() {}\nfn x() { foo(); }\n").unwrap();
        std::fs::write(root.join("bin.dat"), b"foo\0foo").unwrap();
        (ws, root)
    }

    fn req(root: &Path, kind: SearchKind) -> SearchRequest {
        SearchRequest {
            root: root.to_path_buf(),
            kind,
            excludes: Vec::new(),
            threads: 2,
            max_total: 100,
            max_per_file: 50,
        }
    }

    #[test]
    fn word_search_finds_whole_words_only() {
        let (_ws, root) = workspace();
        let res = search(&req(&root, SearchKind::Word("foo".into())), &AtomicBool::new(false)).unwrap();
        let lines: Vec<(String, u32, u32)> = res.hits.iter().map(|h| (h.rel_path.to_string(), h.line, h.col)).collect();
        assert_eq!(
            lines,
            vec![
                ("src/a.c".into(), 0, 4),
                ("src/a.c".into(), 1, 3),
                ("src/a.c".into(), 2, 10),
                ("src/a.c".into(), 3, 11),
                ("src/b.rs".into(), 0, 3),
                ("src/b.rs".into(), 1, 9),
            ]
        );
        assert_eq!(res.files_with_hits, 2);
        assert!(!res.truncated);
    }

    #[test]
    fn caps_and_classification() {
        let (_ws, root) = workspace();
        let mut r = req(&root, SearchKind::Regex("foo".into()));
        r.max_total = 3;
        let res = search(&r, &AtomicBool::new(false)).unwrap();
        assert_eq!(res.hits.len(), 3);
        assert!(res.truncated);

        let mut res = search(&req(&root, SearchKind::Word("foo".into())), &AtomicBool::new(false)).unwrap();
        classify_hits(&root, &mut res.hits, 150, 1 << 20, std::time::Duration::from_secs(5), &AtomicBool::new(false));
        let flags: Vec<Option<bool>> = res.hits.iter().map(|h| h.in_comment_or_string).collect();
        assert_eq!(flags, vec![Some(false), Some(true), Some(false), Some(true), Some(false), Some(false)]);
        assert!(build_matcher(&SearchKind::Regex("(".into())).is_err());
    }

    #[test]
    fn bom_on_line_zero_keeps_byte_columns_aligned_with_buffer() {
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        let path = root.join("bom.c");
        std::fs::write(&path, "\u{feff}int target(void);\n").unwrap();
        let mut res = search(&req(&root, SearchKind::Word("target".into())), &AtomicBool::new(false)).unwrap();
        assert_eq!(res.hits.len(), 1);
        let buf = crate::nav::buffer::SourceBuffer::load(&path).unwrap();
        let col = res.hits[0].col as usize;
        assert_eq!(&buf.line(0)[col..col + "target".len()], "target");
        classify_hits(&root, &mut res.hits, 10, 1 << 20, std::time::Duration::from_secs(5), &AtomicBool::new(false));
        assert_eq!(res.hits[0].in_comment_or_string, Some(false));
    }

    #[test]
    fn search_does_not_abort_file_on_latin1_matching_line() {
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        let mut content = Vec::new();
        content.extend_from_slice(b"/* Copyright \xa9 2005 - target_fn */\n");
        content.extend_from_slice(b"int target_fn(void) { return 42; }\n");
        content.extend_from_slice(b"int caller(void) { return target_fn(); }\n");
        std::fs::write(root.join("legacy.c"), &content).unwrap();

        let cancel = AtomicBool::new(false);
        let mut res = search(&req(&root, SearchKind::Word("target_fn".into())), &cancel).unwrap();
        classify_hits(&root, &mut res.hits, 10, 1 << 20, std::time::Duration::from_secs(5), &cancel);
        let code_lines: Vec<u32> =
            res.hits.iter().filter(|h| h.in_comment_or_string == Some(false)).map(|h| h.line).collect();
        assert_eq!(code_lines, vec![1, 2], "valid UTF-8 matches after Latin-1 line were dropped: {:?}", res.hits);
    }

    #[cfg(unix)]
    #[test]
    fn classify_hits_refuses_fifo_without_blocking() {
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        let fifo = root.join("pipe.c");
        let c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let mut hits = vec![Hit {
            rel_path: Arc::from("pipe.c"),
            line: 0,
            col: 0,
            text: "foo".into(),
            in_comment_or_string: None,
            ref_kind: None,
        }];
        let t = std::time::Instant::now();
        classify_hits(&root, &mut hits, 10, 1 << 20, std::time::Duration::from_secs(5), &AtomicBool::new(false));
        assert!(t.elapsed() < std::time::Duration::from_secs(2));
        assert_eq!(hits[0].in_comment_or_string, None);
        assert_eq!(hits[0].ref_kind, None);
    }

    #[test]
    fn classifies_reads_writes_and_calls_across_languages() {
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        std::fs::write(
            root.join("a.rs"),
            "fn f(mut cnt: i32) {\n    cnt = 1;\n    cnt += 2;\n    mutate(&mut cnt);\n    let y = cnt;\n    cnt();\n}\n",
        )
        .unwrap();
        std::fs::write(root.join("b.c"), "void g(int cnt) {\n    cnt++;\n    out(&cnt);\n    int y = cnt;\n}\n")
            .unwrap();
        std::fs::write(root.join("c.py"), "def h(cnt):\n    cnt = 1\n    cnt += 2\n    return cnt\n").unwrap();
        std::fs::write(
            root.join("D.java"),
            "class D {\n    int cnt;\n    void m() {\n        this.cnt = 1;\n        this.cnt += 2;\n        this.cnt++;\n        int y = this.cnt;\n    }\n}\n",
        )
        .unwrap();
        let mut res = search(&req(&root, SearchKind::Word("cnt".into())), &AtomicBool::new(false)).unwrap();
        classify_hits(&root, &mut res.hits, 10, 1 << 20, std::time::Duration::from_secs(5), &AtomicBool::new(false));
        let by = |file: &str| -> Vec<(u32, Option<RefKind>)> {
            res.hits.iter().filter(|h| h.rel_path.as_ref() == file).map(|h| (h.line, h.ref_kind)).collect()
        };
        assert_eq!(
            by("a.rs"),
            vec![
                (0, Some(RefKind::Read)),
                (1, Some(RefKind::Write)),
                (2, Some(RefKind::Write)),
                (3, Some(RefKind::Write)),
                (4, Some(RefKind::Read)),
                (5, Some(RefKind::Call)),
            ]
        );
        assert_eq!(
            by("b.c"),
            vec![
                (0, Some(RefKind::Read)),
                (1, Some(RefKind::Write)),
                (2, Some(RefKind::Write)),
                (3, Some(RefKind::Read)),
            ]
        );
        assert_eq!(
            by("c.py"),
            vec![
                (0, Some(RefKind::Read)),
                (1, Some(RefKind::Write)),
                (2, Some(RefKind::Write)),
                (3, Some(RefKind::Read)),
            ]
        );
        assert_eq!(
            by("D.java"),
            vec![
                (1, Some(RefKind::Read)),
                (3, Some(RefKind::Write)),
                (4, Some(RefKind::Write)),
                (5, Some(RefKind::Write)),
                (6, Some(RefKind::Read)),
            ]
        );
    }

    #[test]
    fn classifies_asm_and_extended_go_bash_ts_cpp_rust_constructs() {
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        std::fs::write(
            root.join("boot.S"),
            ".globl target\n// target in comment\n.asciz \"target\"\ncall target\nbl target\nmov target, %eax\n",
        )
        .unwrap();
        std::fs::write(
            root.join("main.go"),
            "package p\nfunc f(val int) {\n\tval := 1\n\tval++\n\tmutate(&val)\n\t_ = val\n}\n",
        )
        .unwrap();
        std::fs::write(root.join("run.sh"), "#!/bin/bash\nval=1\nval arg\necho $val\n").unwrap();
        std::fs::write(
            root.join("app.ts"),
            "class val {}\nfunction f(arr: any, obj: any) {\n  arr[0] = 1;\n  obj.val = 2;\n  new val();\n  obj.val();\n}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("ptr.rs"),
            "fn f(p: *mut i32, arr: &mut [i32]) {\n    *p = 1;\n    arr[0] = 2;\n    val!(1);\n    m::val();\n}\n",
        )
        .unwrap();
        std::fs::write(root.join("multi.py"), "def f():\n    val, other = 1, 2\n    return val\n").unwrap();

        // Assembly classification: comments/strings marked in_comment_or_string, call/bl -> Call, mov -> Read.
        let mut asm_res = search(&req(&root, SearchKind::Word("target".into())), &AtomicBool::new(false)).unwrap();
        classify_hits(
            &root,
            &mut asm_res.hits,
            10,
            1 << 20,
            std::time::Duration::from_secs(5),
            &AtomicBool::new(false),
        );
        let asm_verdicts: Vec<(u32, Option<bool>, Option<RefKind>)> =
            asm_res.hits.iter().map(|h| (h.line, h.in_comment_or_string, h.ref_kind)).collect();
        assert_eq!(
            asm_verdicts,
            vec![
                (0, Some(false), Some(RefKind::Read)),
                (1, Some(true), None),
                (2, Some(true), None),
                (3, Some(false), Some(RefKind::Call)),
                (4, Some(false), Some(RefKind::Call)),
                (5, Some(false), Some(RefKind::Read)),
            ]
        );

        let mut res = search(&req(&root, SearchKind::Word("val".into())), &AtomicBool::new(false)).unwrap();
        classify_hits(&root, &mut res.hits, 20, 1 << 20, std::time::Duration::from_secs(5), &AtomicBool::new(false));
        let by = |file: &str| -> Vec<(u32, Option<RefKind>)> {
            res.hits.iter().filter(|h| h.rel_path.as_ref() == file).map(|h| (h.line, h.ref_kind)).collect()
        };
        assert_eq!(
            by("main.go"),
            vec![
                (1, Some(RefKind::Read)),
                (2, Some(RefKind::Write)),
                (3, Some(RefKind::Write)),
                (4, Some(RefKind::Write)),
                (5, Some(RefKind::Read)),
            ]
        );
        assert_eq!(by("run.sh"), vec![(1, Some(RefKind::Write)), (2, Some(RefKind::Call)), (3, Some(RefKind::Read))]);
        assert_eq!(
            by("app.ts"),
            vec![
                (0, Some(RefKind::Read)),
                (3, Some(RefKind::Write)),
                (4, Some(RefKind::Call)),
                (5, Some(RefKind::Call)),
            ]
        );
        assert_eq!(by("ptr.rs"), vec![(3, Some(RefKind::Call)), (4, Some(RefKind::Call))]);
        assert_eq!(by("multi.py"), vec![(1, Some(RefKind::Write)), (2, Some(RefKind::Read))]);

        // Dereference `*p = 1` and subscript `arr[0] = 2` climb to Write.
        let mut p_res = search(&req(&root, SearchKind::Word("p".into())), &AtomicBool::new(false)).unwrap();
        classify_hits(&root, &mut p_res.hits, 20, 1 << 20, std::time::Duration::from_secs(5), &AtomicBool::new(false));
        assert!(
            p_res
                .hits
                .iter()
                .any(|h| h.rel_path.as_ref() == "ptr.rs" && h.line == 1 && h.ref_kind == Some(RefKind::Write))
        );
        let mut arr_res = search(&req(&root, SearchKind::Word("arr".into())), &AtomicBool::new(false)).unwrap();
        classify_hits(
            &root,
            &mut arr_res.hits,
            20,
            1 << 20,
            std::time::Duration::from_secs(5),
            &AtomicBool::new(false),
        );
        assert!(
            arr_res
                .hits
                .iter()
                .any(|h| h.rel_path.as_ref() == "ptr.rs" && h.line == 2 && h.ref_kind == Some(RefKind::Write))
        );
        assert!(
            arr_res
                .hits
                .iter()
                .any(|h| h.rel_path.as_ref() == "app.ts" && h.line == 2 && h.ref_kind == Some(RefKind::Write))
        );

        // Search cancellation, max_per_file cap, and classify_hits max_files cap.
        assert_eq!(
            search(&req(&root, SearchKind::Word("val".into())), &AtomicBool::new(true)).unwrap_err(),
            "cancelled"
        );
        let mut cap_req = req(&root, SearchKind::Word("val".into()));
        cap_req.max_per_file = 1;
        let capped = search(&cap_req, &AtomicBool::new(false)).unwrap();
        assert!(capped.hits.iter().filter(|h| h.rel_path.as_ref() == "main.go").count() == 1);

        let mut two_files = search(&req(&root, SearchKind::Word("val".into())), &AtomicBool::new(false)).unwrap();
        classify_hits(
            &root,
            &mut two_files.hits,
            1,
            1 << 20,
            std::time::Duration::from_secs(5),
            &AtomicBool::new(false),
        );
        assert!(two_files.hits.iter().any(|h| h.in_comment_or_string.is_some()));
        assert!(
            two_files.hits.iter().any(|h| h.in_comment_or_string.is_none()),
            "max_files=1 leaves remaining files None"
        );
    }

    #[test]
    fn hits_from_lsp_locations_hydrates_classifies_and_flags_truncation() {
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        let f = root.join("src.rs");
        std::fs::write(&f, "fn foo() {}\nfn bar() { foo(); }\n").unwrap();
        let mut locs = Vec::new();
        for _ in 0..2001 {
            locs.push(crate::lsp::proto::LspLocation {
                path: f.clone(),
                line: 1,
                lsp_col: 11,
                end_line: 1,
                end_lsp_col: 14,
            });
        }
        let res = hits_from_lsp_locations(
            &root,
            &locs,
            crate::lsp::proto::PositionEncoding::Utf16,
            "rust-analyzer",
            1 << 20,
            &AtomicBool::new(false),
        );
        assert!(res.truncated);
        assert_eq!(res.hits.len(), 2000);
        assert_eq!(res.exact_server, Some("rust-analyzer"));
        assert_eq!(res.hits[0].in_comment_or_string, Some(false));
        assert_eq!(res.hits[0].ref_kind, Some(RefKind::Call));
    }
}
