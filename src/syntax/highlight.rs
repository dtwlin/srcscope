//! Viewport-windowed syntax highlighting.
//!
//! Captures from upstream highlight queries are mapped to [`HighlightKind`]. When several
//! captures cover the same byte, the narrowest node wins; equal spans are resolved by a
//! fixed semantic priority, because upstream grammars disagree on pattern order.

use std::ops::ControlFlow;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use tree_sitter::{Node, Query, QueryCursor, QueryCursorOptions, StreamingIterator, Tree};

use crate::model::{HighlightKind, LanguageId};
use crate::nav::buffer::SourceBuffer;
use crate::syntax::asm::{self, Dialect, LineState};
use crate::syntax::languages;

/// Lines longer than this are left unhighlighted (minified or generated code).
pub const MAX_HIGHLIGHT_LINE: usize = 4096;

/// A highlighted byte range within one line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HlSpan {
    pub start: u32,
    pub end: u32,
    pub kind: HighlightKind,
}

pub struct CompiledQuery {
    pub query: Query,
    kinds: Vec<Option<HighlightKind>>,
}

static QUERIES: [OnceLock<Option<CompiledQuery>>; 12] = [const { OnceLock::new() }; 12];

/// Compiled highlight query for `lang` (compiled once, on first use).
pub fn query_for(lang: LanguageId) -> Option<&'static CompiledQuery> {
    QUERIES[lang as usize]
        .get_or_init(|| {
            let language = languages::ts_language(lang)?;
            let src = languages::highlight_query(lang)?;
            let query = Query::new(&language, &src).ok()?;
            let kinds = query.capture_names().iter().map(|n| capture_kind(n)).collect();
            Some(CompiledQuery { query, kinds })
        })
        .as_ref()
}

/// Maps an upstream capture name (e.g. `function.method.call`) to a highlight kind.
pub fn capture_kind(name: &str) -> Option<HighlightKind> {
    use HighlightKind::*;
    let mut n = name;
    loop {
        let kind = match n {
            "comment.documentation" | "comment.doc" => Some(DocComment),
            "comment" => Some(Comment),
            "string.escape" | "escape" | "string.special.escape" => Some(Escape),
            "string" | "string.special" | "string.regex" | "string.regexp" | "character" | "char" => Some(String),
            "number" | "float" | "number.float" | "constant.numeric" => Some(Number),
            "boolean" | "constant" | "constant.builtin" | "constant.character" => Some(Constant),
            "keyword.return"
            | "keyword.conditional"
            | "keyword.repeat"
            | "keyword.exception"
            | "keyword.control"
            | "conditional"
            | "repeat"
            | "exception" => Some(KeywordControl),
            "keyword" | "include" | "storageclass" | "type.qualifier" | "keyword.directive" => Some(Keyword),
            "function.macro" | "function.special" | "macro" | "preproc" => Some(Macro),
            "function.method" | "method" | "method.call" => Some(Method),
            "function" | "function.call" | "function.builtin" => Some(Function),
            "constructor" => Some(Type),
            "type.builtin" => Some(TypeBuiltin),
            "type" | "type.definition" => Some(Type),
            "attribute" | "annotation" | "decorator" => Some(Attribute),
            "property" | "field" | "variable.member" => Some(Field),
            "variable.parameter" | "parameter" => Some(Parameter),
            "variable.builtin" => Some(VariableBuiltin),
            "variable" => Some(Variable),
            "operator" => Some(Operator),
            "punctuation" | "delimiter" => Some(Punctuation),
            "module" | "namespace" => Some(Namespace),
            "label" => Some(Label),
            "tag" => Some(Tag),
            "embedded" | "none" | "spell" | "nospell" | "conceal" => return None,
            _ => None,
        };
        if kind.is_some() {
            return kind;
        }
        n = &n[..n.rfind('.')?];
    }
}

/// Tie-break priority for captures covering exactly the same span (higher wins).
pub fn priority(kind: HighlightKind) -> u8 {
    use HighlightKind::*;
    match kind {
        Escape => 100,
        DocComment => 95,
        Comment => 90,
        String => 85,
        Macro => 80,
        KeywordControl => 75,
        Keyword => 74,
        Method => 70,
        Function => 69,
        Constant => 65,
        Number => 64,
        Label => 62,
        TypeBuiltin => 61,
        Type => 60,
        Tag => 58,
        Attribute => 57,
        Namespace => 56,
        Field => 50,
        Parameter => 45,
        VariableBuiltin => 42,
        Variable => 40,
        Operator => 30,
        Punctuation => 20,
        Instruction | Register | Directive => 10,
    }
}

/// Hard time limit for highlighting one viewport run on the UI thread.
const HIGHLIGHT_BUDGET: Duration = Duration::from_millis(80);
/// Ancestor levels kept above the tightest node covering the viewport so multi-level
/// highlight patterns (e.g. call -> field -> field_identifier) still match.
const HIGHLIGHT_ANCESTOR_CONTEXT: usize = 6;

/// Deepest node covering `[lo, hi)`, backed up by `context` ancestors so parent-scoped
/// query patterns match while skipping thousands of outer chain levels (e.g. a 10k-step
/// builder chain where every outer call overlaps the viewport).
fn highlight_root<'t>(tree: &'t Tree, lo: usize, hi: usize, context: usize) -> Node<'t> {
    let mut chain = Vec::new();
    let mut cursor = tree.walk();
    loop {
        let node = cursor.node();
        if node.start_byte() > lo || node.end_byte() < hi {
            break;
        }
        chain.push(node);
        if cursor.goto_first_child_for_byte(lo).is_none() {
            break;
        }
    }
    let idx = chain.len().saturating_sub(1 + context);
    chain.get(idx).copied().unwrap_or_else(|| tree.root_node())
}

/// Highlights lines `[first, last)` using a Tree-sitter tree. Returns one span list per line.
pub fn highlight_tree(
    lang: LanguageId,
    tree: &Tree,
    buf: &SourceBuffer,
    first: usize,
    last: usize,
) -> Vec<Vec<HlSpan>> {
    highlight_tree_until(lang, tree, buf, first, last, Instant::now() + HIGHLIGHT_BUDGET)
}

pub(crate) fn highlight_tree_until(
    lang: LanguageId,
    tree: &Tree,
    buf: &SourceBuffer,
    first: usize,
    last: usize,
    deadline: Instant,
) -> Vec<Vec<HlSpan>> {
    let last = last.min(buf.line_count());
    let mut out = vec![Vec::new(); last.saturating_sub(first)];
    let Some(cq) = query_for(lang) else { return out };
    let text = buf.text.as_bytes();
    let line_len = |i: usize| buf.line_end(i) - buf.line_start(i);
    let mut i = first;
    while i < last {
        if Instant::now() >= deadline {
            break;
        }
        if line_len(i) > MAX_HIGHLIGHT_LINE {
            i += 1;
            continue;
        }
        let run_start = i;
        while i < last && line_len(i) <= MAX_HIGHLIGHT_LINE {
            i += 1;
        }
        let (lo, hi) = (buf.line_start(run_start), buf.line_end(i - 1));
        if hi <= lo {
            continue;
        }
        let mut best: Vec<(u32, u8, Option<HighlightKind>)> = vec![(u32::MAX, 0, None); hi - lo];
        let mut cursor = QueryCursor::new();
        cursor.set_match_limit(512);
        cursor.set_byte_range(lo..hi);
        let root = highlight_root(tree, lo, hi, HIGHLIGHT_ANCESTOR_CONTEXT);
        let mut checks = 0u32;
        let mut progress = |_: &tree_sitter::QueryCursorState| {
            checks += 1;
            if checks.is_multiple_of(8) && Instant::now() >= deadline {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        };
        let mut matches = cursor.matches_with_options(
            &cq.query,
            root,
            text,
            QueryCursorOptions::new().progress_callback(&mut progress),
        );
        let mut match_count = 0u32;
        let mut painted = 0usize;
        'matches: while let Some(m) = matches.next() {
            match_count += 1;
            if match_count.is_multiple_of(64) && Instant::now() >= deadline {
                break;
            }
            for cap in m.captures() {
                let Some(mut kind) = cq.kinds.get(cap.index as usize).copied().flatten() else { continue };
                let (s, e) = (cap.node.start_byte(), cap.node.end_byte());
                if kind == HighlightKind::Keyword && is_control_keyword(&text[s..e]) {
                    kind = HighlightKind::KeywordControl;
                }
                let (a, b) = (s.max(lo), e.min(hi));
                if a >= b {
                    continue;
                }
                let len = u32::try_from(e - s).unwrap_or(u32::MAX);
                let pr = priority(kind);
                for slot in &mut best[a - lo..b - lo] {
                    if slot.2.is_none() || len < slot.0 || (len == slot.0 && pr > slot.1) {
                        *slot = (len, pr, Some(kind));
                    }
                }
                painted += b - a;
                if painted >= 131_072 {
                    painted = 0;
                    if Instant::now() >= deadline {
                        break 'matches;
                    }
                }
            }
        }
        for line in run_start..i {
            let (ls, le) = (buf.line_start(line), buf.line_end(line));
            out[line - first] = runs(&best[ls - lo..le - lo], buf.line(line));
        }
    }
    out
}

/// Control-flow keywords get their own style in every language, even when the upstream
/// query captures them as plain `@keyword`.
fn is_control_keyword(word: &[u8]) -> bool {
    const WORDS: [&[u8]; 20] = [
        b"if",
        b"else",
        b"elif",
        b"for",
        b"while",
        b"do",
        b"loop",
        b"switch",
        b"case",
        b"match",
        b"return",
        b"break",
        b"continue",
        b"goto",
        b"default",
        b"try",
        b"catch",
        b"throw",
        b"select",
        b"yield",
    ];
    word.len() <= 8 && WORDS.contains(&word)
}

fn runs(slots: &[(u32, u8, Option<HighlightKind>)], line: &str) -> Vec<HlSpan> {
    let mut spans: Vec<HlSpan> = Vec::new();
    let mut b = 0;
    while b < slots.len() {
        let kind = slots[b].2;
        let start = b;
        while b < slots.len() && slots[b].2 == kind {
            b += 1;
        }
        if let Some(kind) = kind {
            // Snap offsets to valid UTF-8 char boundaries so parse-only workarounds (such as Bash
            // non-ASCII byte substitution) can never emit mid-character offsets.
            let s = crate::text::clamp_to_boundary(line, start);
            let e = crate::text::clamp_to_boundary(line, b);
            if e > s {
                if let Some(prev) = spans.last_mut()
                    && prev.end as usize > s
                {
                    prev.end = s as u32;
                }
                spans.push(HlSpan { start: s as u32, end: e as u32, kind });
            }
        }
    }
    spans.retain(|sp| sp.end > sp.start);
    spans
}

/// Precomputes the assembly lexer state at the start of every line.
pub fn asm_line_states(buf: &SourceBuffer, dialect: Dialect) -> Vec<LineState> {
    let mut states = Vec::with_capacity(buf.line_count());
    let mut st = LineState::default();
    for i in 0..buf.line_count() {
        states.push(st);
        st = asm::highlight_line(buf.line(i), dialect, st).1;
    }
    states
}

/// Highlights assembly lines `[first, last)`.
pub fn highlight_asm(
    buf: &SourceBuffer,
    dialect: Dialect,
    states: &[LineState],
    first: usize,
    last: usize,
) -> Vec<Vec<HlSpan>> {
    let last = last.min(buf.line_count());
    (first..last)
        .map(|i| {
            let line = buf.line(i);
            if line.len() > MAX_HIGHLIGHT_LINE {
                return Vec::new();
            }
            let st = states.get(i).copied().unwrap_or_default();
            asm::highlight_line(line, dialect, st)
                .0
                .into_iter()
                .filter(|&(s, e, _)| s < e && e <= line.len() && line.is_char_boundary(s) && line.is_char_boundary(e))
                .map(|(s, e, kind)| HlSpan { start: s as u32, end: e as u32, kind })
                .collect()
        })
        .collect()
}

/// Highlights a standalone in-memory code snippet (e.g. a Markdown fenced block in the AI pane).
/// Bounded to 32 KiB, 256 lines, and a 40ms parse deadline so streaming never stalls the UI thread.
pub fn highlight_snippet(lang: LanguageId, src: &str) -> Vec<Vec<HlSpan>> {
    highlight_snippet_until(lang, src, Instant::now() + Duration::from_millis(40))
}

/// Like [`highlight_snippet`], sharing a cumulative `deadline` across both tree-sitter parsing and
/// query highlighting so rendering many code blocks on the UI thread stays strictly time-bounded.
pub fn highlight_snippet_until(lang: LanguageId, src: &str, deadline: Instant) -> Vec<Vec<HlSpan>> {
    const MAX_SNIPPET_BYTES: usize = 32 * 1024;
    const MAX_SNIPPET_LINES: usize = 256;
    const SNIPPET_BUDGET: Duration = Duration::from_millis(40);
    if lang == LanguageId::PlainText || src.is_empty() || src.len() > MAX_SNIPPET_BYTES || Instant::now() >= deadline {
        return Vec::new();
    }
    let buf = SourceBuffer::from_bytes(
        std::path::Path::new("snippet"),
        lang,
        src.as_bytes(),
        crate::nav::buffer::DiskStamp { mtime_ns: 0, size: src.len() as u64 },
    );
    if buf.line_count() > MAX_SNIPPET_LINES {
        return Vec::new();
    }
    if lang == LanguageId::Assembly {
        let dialect = asm::detect_dialect(&buf.text);
        let states = asm_line_states(&buf, dialect);
        return highlight_asm(&buf, dialect, &states, 0, buf.line_count());
    }
    let parse_deadline = (Instant::now() + SNIPPET_BUDGET).min(deadline);
    let Some(tree) = languages::parse_deadline(lang, buf.text.as_bytes(), parse_deadline, None) else {
        return Vec::new();
    };
    if Instant::now() >= deadline {
        return Vec::new();
    }
    highlight_tree_until(lang, &tree, &buf, 0, buf.line_count(), deadline)
}

/// Header lines of the scopes enclosing `top` that are scrolled out of view
/// (outermost first, at most `max`, keeping the innermost).
pub fn sticky_headers(lang: LanguageId, tree: &Tree, buf: &SourceBuffer, top: usize, max: usize) -> Vec<usize> {
    if top == 0 || max == 0 || top >= buf.line_count() {
        return Vec::new();
    }
    let kinds = crate::syntax::extract::scope_kinds(lang);
    let byte = buf.line_start(top);
    // Collect the nodes containing `byte` by walking down from the root with a cursor.
    // (`Node::parent` costs O(depth) per call, so walking up was quadratic in the nesting
    // depth, e.g. a long else-if chain in generated code; this runs on every frame.)
    let mut chain = Vec::new();
    let mut cursor = tree.walk();
    loop {
        chain.push(cursor.node());
        match cursor.goto_first_child_for_byte(byte) {
            Some(_) if cursor.node().start_byte() <= byte => {}
            _ => break,
        }
    }
    let mut rows: Vec<usize> = Vec::new();
    for n in chain.iter().rev() {
        let (s, e) = (n.start_position().row, n.end_position().row);
        if s < top && e >= top && kinds.contains(&n.kind()) && rows.last() != Some(&s) {
            rows.push(s);
        }
    }
    rows.dedup();
    rows.truncate(max);
    rows.reverse();
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nav::buffer::DiskStamp;
    use std::path::Path;

    fn buf(lang: LanguageId, text: &str) -> SourceBuffer {
        SourceBuffer::from_bytes(Path::new("t"), lang, text.as_bytes(), DiskStamp { mtime_ns: 0, size: 0 })
    }

    fn kind_at(spans: &[HlSpan], byte: u32) -> Option<HighlightKind> {
        spans.iter().find(|s| s.start <= byte && byte < s.end).map(|s| s.kind)
    }

    #[test]
    fn maps_capture_names() {
        assert_eq!(capture_kind("function.method.call"), Some(HighlightKind::Method));
        assert_eq!(capture_kind("keyword.return"), Some(HighlightKind::KeywordControl));
        assert_eq!(capture_kind("keyword.function"), Some(HighlightKind::Keyword));
        assert_eq!(capture_kind("function.macro"), Some(HighlightKind::Macro));
        assert_eq!(capture_kind("punctuation.bracket"), Some(HighlightKind::Punctuation));
        assert_eq!(capture_kind("string.special.key"), Some(HighlightKind::String));
        assert_eq!(capture_kind("spell"), None);
    }

    #[test]
    fn highlights_c_and_go_consistently() {
        // C lists `(identifier) @variable` first; Go lists `@function` first. Both must
        // resolve the call target to Function regardless of pattern order.
        let c = buf(LanguageId::C, "int main(void) {\n  return helper(1); // hi\n}\n");
        let tree = languages::parse(LanguageId::C, c.text.as_bytes()).unwrap();
        let lines = highlight_tree(LanguageId::C, &tree, &c, 0, 3);
        assert_eq!(kind_at(&lines[1], 2), Some(HighlightKind::KeywordControl));
        assert_eq!(kind_at(&lines[1], 9), Some(HighlightKind::Function));
        assert_eq!(kind_at(&lines[1], 21), Some(HighlightKind::Comment));

        let go = buf(LanguageId::Go, "package main\nfunc main() {\n\tfmt.Println(len(x))\n}\n");
        let tree = languages::parse(LanguageId::Go, go.text.as_bytes()).unwrap();
        let lines = highlight_tree(LanguageId::Go, &tree, &go, 0, 4);
        assert_eq!(kind_at(&lines[1], 0), Some(HighlightKind::Keyword));
        assert_eq!(kind_at(&lines[2], 13), Some(HighlightKind::Function));
    }

    #[test]
    fn skips_overlong_lines_and_windows() {
        let long = format!("int x = {};\nint y;\n", "1+".repeat(5000) + "1");
        let b = buf(LanguageId::C, &long);
        let tree = languages::parse(LanguageId::C, b.text.as_bytes()).unwrap();
        let lines = highlight_tree(LanguageId::C, &tree, &b, 0, 2);
        assert!(lines[0].is_empty());
        assert!(!lines[1].is_empty());
        assert_eq!(highlight_tree(LanguageId::C, &tree, &b, 1, 99).len(), 1);
    }

    #[test]
    fn computes_sticky_headers() {
        let src = "fn outer() {\n    if x {\n        a();\n        b();\n    }\n}\n";
        let b = buf(LanguageId::Rust, src);
        let tree = languages::parse(LanguageId::Rust, b.text.as_bytes()).unwrap();
        assert_eq!(sticky_headers(LanguageId::Rust, &tree, &b, 3, 4), vec![0, 1]);
        assert_eq!(sticky_headers(LanguageId::Rust, &tree, &b, 3, 1), vec![1]);
        assert!(sticky_headers(LanguageId::Rust, &tree, &b, 0, 4).is_empty());
    }

    /// Deep nesting (a long else-if chain) must not make the per-frame header lookup
    /// quadratic in the depth.
    #[test]
    fn sticky_headers_stay_fast_in_deeply_nested_code() {
        let mut src = String::from("int f(int x) {\n    if (x == 0) { x = 1; }\n");
        for i in 1..3000 {
            src.push_str(&format!("    else if (x == {i}) {{ x = {i}; }}\n"));
        }
        src.push_str("    return x;\n}\n");
        let b = buf(LanguageId::C, &src);
        let tree = languages::parse(LanguageId::C, b.text.as_bytes()).unwrap();
        let top = b.line_count() - 4;
        let t = std::time::Instant::now();
        let rows = sticky_headers(LanguageId::C, &tree, &b, top, 3);
        let limit = std::time::Duration::from_millis(if cfg!(debug_assertions) { 1000 } else { 200 });
        assert!(t.elapsed() < limit, "took {:?}", t.elapsed());
        // The innermost `max` scopes are kept, outermost first.
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert!(rows.windows(2).all(|w| w[0] < w[1]) && rows[2] < top, "{rows:?}");
    }

    /// Deeply nested left-recursive chains (e.g. long generated builder chains) must not
    /// make per-frame Tree-sitter query highlighting quadratic.
    #[test]
    fn highlight_stays_fast_in_long_method_chains() {
        let mut src = String::from("fn f() {\n    builder\n");
        for _ in 0..4000 {
            src.push_str("        .with(1, \"x\")\n");
        }
        src.push_str("        .build();\n}\n");
        let b = buf(LanguageId::Rust, &src);
        let tree = languages::parse(LanguageId::Rust, b.text.as_bytes()).unwrap();
        for top in [0, 1000, 2000, 3950] {
            let t = std::time::Instant::now();
            let spans = highlight_tree(LanguageId::Rust, &tree, &b, top, top + 50);
            // Linear behavior takes milliseconds; the bound only has to catch a quadratic
            // regression (seconds), so it is loose for unoptimized builds on busy machines.
            let limit = std::time::Duration::from_millis(if cfg!(debug_assertions) { 1000 } else { 200 });
            assert!(t.elapsed() < limit, "top={top} took {:?}", t.elapsed());
            assert!(spans.iter().any(|s| !s.is_empty()), "top={top} produced no highlights");
        }
    }

    #[test]
    fn highlight_tree_respects_budget_on_deeply_nested_captures() {
        let mut src = String::from("# c\n");
        for _ in 0..20 {
            src.push_str(&"\"$(echo ".repeat(500));
            src.push('\n');
        }
        for _ in 0..80 {
            src.push_str(&"a".repeat(4000));
            src.push('\n');
        }
        for _ in 0..20 {
            src.push_str(&")\"".repeat(500));
            src.push('\n');
        }
        let b = buf(LanguageId::Bash, &src);
        let tree = languages::parse(LanguageId::Bash, b.text.as_bytes()).expect("bash tree");
        let t0 = std::time::Instant::now();
        let spans = highlight_tree(LanguageId::Bash, &tree, &b, 0, 100);
        let elapsed = t0.elapsed();
        assert_eq!(spans.len(), 100);
        assert!(elapsed < std::time::Duration::from_millis(300), "highlight_tree stalled for {elapsed:?}");
    }
}
