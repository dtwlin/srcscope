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

/// One matching line. `line` is 0-based; `col` is the byte offset of the first match.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    pub rel_path: Arc<str>,
    pub line: u32,
    pub col: u32,
    pub text: String,
    /// `Some(true)` when the match is inside a comment or string literal.
    pub in_comment_or_string: Option<bool>,
}

#[derive(Clone, Debug, Default)]
pub struct SearchResult {
    pub hits: Vec<Hit>,
    pub truncated: bool,
    pub files_with_hits: usize,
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
    Ok(SearchResult { hits, truncated: truncated.load(Ordering::Relaxed), files_with_hits: files })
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
            for (h, v) in hits[i..j].iter_mut().zip(verdicts) {
                h.in_comment_or_string = Some(v);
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
) -> Option<Vec<bool>> {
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
                let Some(b) = offset(h) else { return false };
                cursor.reset(tree.root_node());
                loop {
                    let n = cursor.node();
                    if b < n.start_byte() || b >= n.end_byte() {
                        return false;
                    }
                    let k = n.kind();
                    if k.contains("comment") || k.contains("string") || k == "char_literal" || k == "rune_literal" {
                        return true;
                    }
                    if cursor.goto_first_child_for_byte(b).is_none() {
                        return false;
                    }
                }
            })
            .collect(),
    )
}

fn classify_asm_file(text: &str, line_starts: &[usize], hits: &[Hit]) -> Vec<bool> {
    use crate::syntax::asm;
    let dialect = asm::detect_dialect(text);
    let line_of = |i: usize| {
        let s = line_starts[i];
        let e = line_starts.get(i + 1).map(|e| e - 1).unwrap_or(text.len());
        &text[s..e.max(s)]
    };
    let mut out = vec![false; hits.len()];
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
        out[idx] = spans.iter().any(|&(s, e, k)| {
            s <= col
                && col < e
                && matches!(k, crate::model::HighlightKind::Comment | crate::model::HighlightKind::String)
        });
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
        }];
        let t = std::time::Instant::now();
        classify_hits(&root, &mut hits, 10, 1 << 20, std::time::Duration::from_secs(5), &AtomicBool::new(false));
        assert!(t.elapsed() < std::time::Duration::from_secs(2));
        assert_eq!(hits[0].in_comment_or_string, None);
    }
}
