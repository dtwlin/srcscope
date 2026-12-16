//! Language detection and Tree-sitter grammar/query registry.

use std::cell::Cell;
use std::collections::HashSet;
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::model::LanguageId;

/// Detects the language of a file from its name and the first bytes of its content.
pub fn detect(path: &Path, head: &[u8]) -> LanguageId {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    if let Some(lang) = from_extension(ext) {
        return match lang {
            LanguageId::C if ext == "h" => refine_header(path, head),
            _ => lang,
        };
    }
    if ext == "inc" {
        return if looks_like_assembly(head) { LanguageId::Assembly } else { LanguageId::C };
    }
    match name {
        ".bashrc" | ".bash_profile" | ".bash_aliases" | ".profile" | ".zshrc" | "PKGBUILD" => {
            return LanguageId::Bash;
        }
        _ => {}
    }
    from_shebang(head).unwrap_or(LanguageId::PlainText)
}

/// Language implied by a file extension (`h` maps to C before refinement).
pub fn from_extension(ext: &str) -> Option<LanguageId> {
    Some(match ext {
        "rs" => LanguageId::Rust,
        "c" | "h" => LanguageId::C,
        "cc" | "cpp" | "cxx" | "c++" | "hpp" | "hh" | "hxx" | "h++" | "ipp" | "tpp" | "inl" => LanguageId::Cpp,
        "s" | "S" | "asm" => LanguageId::Assembly,
        "java" => LanguageId::Java,
        "go" => LanguageId::Go,
        "py" | "pyi" | "pyw" => LanguageId::Python,
        "ts" | "mts" | "cts" => LanguageId::TypeScript,
        "tsx" => LanguageId::Tsx,
        "js" | "mjs" | "cjs" | "jsx" => LanguageId::JavaScript,
        "sh" | "bash" | "zsh" | "ksh" => LanguageId::Bash,
        _ => return None,
    })
}

/// Maps a Markdown fenced code block info string (e.g. `rust`, `c++`, `py`, `aarch64`) to a
/// supported [`LanguageId`], falling back to [`LanguageId::PlainText`].
pub fn from_fence_tag(info: &str) -> LanguageId {
    let tag = info.split(|c: char| c.is_whitespace() || c == ',' || c == '{').next().unwrap_or("").trim();
    if tag.is_empty() {
        return LanguageId::PlainText;
    }
    let lower = tag.to_ascii_lowercase();
    if let Some(lang) = from_extension(&lower) {
        return lang;
    }
    match lower.as_str() {
        "rust" => LanguageId::Rust,
        "cpp" | "c++" | "cxx" => LanguageId::Cpp,
        "golang" => LanguageId::Go,
        "python" | "python3" | "py3" => LanguageId::Python,
        "typescript" => LanguageId::TypeScript,
        "javascript" | "node" | "jsx" => LanguageId::JavaScript,
        "shell" | "console" | "sh" => LanguageId::Bash,
        "assembly" | "nasm" | "gas" | "x86" | "x86asm" | "x86_64" | "arm" | "armasm" | "aarch64" | "riscv" => {
            LanguageId::Assembly
        }
        _ => LanguageId::PlainText,
    }
}

fn from_shebang(head: &[u8]) -> Option<LanguageId> {
    let first = head.split(|&b| b == b'\n').next()?;
    let line = std::str::from_utf8(first).ok()?.trim();
    let rest = line.strip_prefix("#!")?;
    let mut words = rest.split_whitespace();
    let mut prog = words.next()?.rsplit('/').next()?;
    if prog == "env" {
        prog = words.find(|w| !w.starts_with('-'))?;
    }
    let prog = prog.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
    Some(match prog {
        "python" => LanguageId::Python,
        "bash" | "sh" | "zsh" | "dash" | "ksh" => LanguageId::Bash,
        "node" | "nodejs" | "deno" | "bun" => LanguageId::JavaScript,
        "ts-node" | "tsx" => LanguageId::TypeScript,
        _ => return None,
    })
}

/// Classifies a `.h` file as C or C++ from its content or C++ siblings.
fn refine_header(path: &Path, head: &[u8]) -> LanguageId {
    let text = String::from_utf8_lossy(&head[..head.len().min(8192)]);
    const CPP_HINTS: [&str; 8] =
        ["class ", "namespace ", "template<", "template <", "std::", "constexpr", "public:", "private:"];
    if CPP_HINTS.iter().any(|h| text.contains(h)) {
        return LanguageId::Cpp;
    }
    for ext in ["cpp", "cc", "cxx"] {
        if path.with_extension(ext).is_file() {
            return LanguageId::Cpp;
        }
    }
    LanguageId::C
}

/// True when the content looks like assembly (used for ambiguous `.inc` files).
pub fn looks_like_assembly(head: &[u8]) -> bool {
    let text = String::from_utf8_lossy(&head[..head.len().min(8192)]);
    const ASM_DIRECTIVES: [&str; 14] = [
        ".macro", ".endm", ".equ", ".set", ".globl", ".global", ".section", ".text", ".data", ".byte", ".word",
        ".long", ".quad", ".include",
    ];
    text.lines().any(|line| {
        let t = line.trim_start();
        ASM_DIRECTIVES.iter().any(|d| t.starts_with(d) && t[d.len()..].chars().next().is_none_or(|c| c.is_whitespace()))
            || t.starts_with("%macro")
            || t.starts_with("%define")
            || t.starts_with("%include")
    })
}

/// Tree-sitter grammar for a language.
pub fn ts_language(lang: LanguageId) -> Option<tree_sitter::Language> {
    Some(match lang {
        LanguageId::Rust => tree_sitter_rust::LANGUAGE.into(),
        LanguageId::C => tree_sitter_c::LANGUAGE.into(),
        LanguageId::Cpp => tree_sitter_cpp::LANGUAGE.into(),
        LanguageId::Java => tree_sitter_java::LANGUAGE.into(),
        LanguageId::Go => tree_sitter_go::LANGUAGE.into(),
        LanguageId::Python => tree_sitter_python::LANGUAGE.into(),
        LanguageId::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        LanguageId::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
        LanguageId::JavaScript => tree_sitter_javascript::LANGUAGE.into(),
        LanguageId::Bash => tree_sitter_bash::LANGUAGE.into(),
        LanguageId::PlainText | LanguageId::Assembly => return None,
    })
}

/// Highlight query for a language. C++, TypeScript, and TSX upstream queries are
/// deltas over C and JavaScript respectively, so they are concatenated.
pub fn highlight_query(lang: LanguageId) -> Option<String> {
    let js = tree_sitter_javascript::HIGHLIGHT_QUERY;
    let jsx = tree_sitter_javascript::JSX_HIGHLIGHT_QUERY;
    let ts = tree_sitter_typescript::HIGHLIGHTS_QUERY;
    Some(match lang {
        LanguageId::Rust => tree_sitter_rust::HIGHLIGHTS_QUERY.to_string(),
        LanguageId::C => tree_sitter_c::HIGHLIGHT_QUERY.to_string(),
        LanguageId::Cpp => {
            format!("{}\n{}", tree_sitter_c::HIGHLIGHT_QUERY, tree_sitter_cpp::HIGHLIGHT_QUERY)
        }
        LanguageId::Java => tree_sitter_java::HIGHLIGHTS_QUERY.to_string(),
        LanguageId::Go => tree_sitter_go::HIGHLIGHTS_QUERY.to_string(),
        LanguageId::Python => tree_sitter_python::HIGHLIGHTS_QUERY.to_string(),
        LanguageId::JavaScript => format!("{js}\n{jsx}"),
        LanguageId::TypeScript => format!("{js}\n{ts}"),
        LanguageId::Tsx => format!("{js}\n{jsx}\n{ts}"),
        LanguageId::Bash => tree_sitter_bash::HIGHLIGHT_QUERY.to_string(),
        LanguageId::PlainText | LanguageId::Assembly => return None,
    })
}

/// Default wall-clock budget for parsing a single file (`<= 2 MiB`). Normal source files
/// finish in a few milliseconds; pathological quadratic inputs abort cleanly to plain text.
pub const DEFAULT_PARSE_BUDGET: Duration = Duration::from_millis(1000);

/// Guard against `tree-sitter-python` 0.25's external scanner heap buffer overflow:
/// `serialize()` writes `2 + delimiter_count + 2 * (indents.size - 1)` bytes into a
/// 1024-byte buffer without checking `size + 1 < 1024`, overflowing by 1 byte and
/// triggering `SIGABRT` when `delimiter_count` is odd and `indents.size` fills the buffer.
/// Since `indents` is strictly increasing, capping distinct non-zero line indentation
/// widths at 380 guarantees `2 + 255 + 2 * 380 = 1017 < 1024` unconditionally.
fn python_indents_safe(src: &[u8]) -> bool {
    const MAX_DISTINCT_INDENTS: usize = 380;
    let mut seen: HashSet<u16> = HashSet::new();
    let mut i = 0;
    while i < src.len() {
        if src[i] != b'\n' {
            i += 1;
            continue;
        }
        i += 1;
        let mut indent: u16 = 0;
        while i < src.len() {
            match src[i] {
                b' ' => {
                    indent = indent.wrapping_add(1);
                    i += 1;
                }
                b'\t' => {
                    indent = indent.wrapping_add(8);
                    i += 1;
                }
                b'\r' | b'\x0c' | b'\n' => {
                    indent = 0;
                    i += 1;
                }
                b'#' => {
                    // Match `tree-sitter-python`'s `scanner.c:243`: stop on embedded NUL (`0`)
                    // as well as `\n`, because Tree-sitter's lexer maps NUL to `lookahead == 0`.
                    while i < src.len() && src[i] != b'\n' && src[i] != 0 {
                        i += 1;
                    }
                    if i < src.len() {
                        i += 1;
                    }
                    indent = 0;
                }
                b'\\' => {
                    let mut j = i + 1;
                    if j < src.len() && src[j] == b'\r' {
                        j += 1;
                    }
                    if j < src.len() && src[j] == b'\n' {
                        i = j + 1;
                    } else {
                        break;
                    }
                }
                _ => break,
            }
        }
        if i < src.len() && indent > 0 {
            seen.insert(indent);
            if seen.len() > MAX_DISTINCT_INDENTS {
                return false;
            }
        }
    }
    true
}

/// Parses `src` with an existing Tree-sitter `parser`, bounded by `deadline` and an
/// optional cancellation flag.
///
/// For Bash, `tree-sitter-bash` 0.25's external scanner passes `lexer->lookahead`
/// (a Unicode code point `int32_t`) directly to C `isdigit(3)` in `brace_start`, which
/// reads past glibc's ctype table and segfaults on high Unicode code points (e.g.
/// `echo {\u{10ffff}}`). Replacing every non-ASCII byte with ASCII `'a'` in a parse-only
/// copy preserves exact byte lengths, line breaks, and UTF-8 character boundaries while
/// keeping `lookahead` in `0..=0x7f`.
///
/// For Python, [`python_indents_safe`] rejects files whose indentation depth could
/// overflow `tree-sitter-python` 0.25's 1024-byte scanner serialization buffer.
pub fn parse_with_deadline(
    parser: &mut tree_sitter::Parser,
    lang: LanguageId,
    src: &[u8],
    deadline: Instant,
    cancel: Option<&AtomicBool>,
) -> Option<tree_sitter::Tree> {
    if lang == LanguageId::Python && !python_indents_safe(src) {
        return None;
    }
    if Instant::now() >= deadline || cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return None;
    }
    let safe: Vec<u8>;
    let slice = if lang == LanguageId::Bash && !src.is_ascii() {
        safe = src.iter().map(|&b| if b >= 0x80 { b'a' } else { b }).collect();
        safe.as_slice()
    } else {
        src
    };
    // Chunk the read callback so lexer/scanner backtracking over multi-megabyte tails
    // checks `deadline` and `cancel` every 16 KiB instead of waiting for Tree-sitter's
    // 100-op progress callback cadence.
    const READ_CHUNK: usize = 16 * 1024;
    let aborted = Cell::new(false);
    let mut progress = |_: &tree_sitter::ParseState| {
        if aborted.get() || Instant::now() >= deadline || cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            aborted.set(true);
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    };
    let mut last_range = (0usize, 0usize);
    let mut read = |byte_offset: usize, _pos: tree_sitter::Point| -> &[u8] {
        if byte_offset >= slice.len() {
            return &[];
        }
        // Tree-sitter 0.27's `ts_lexer__get_lookahead` retries `get_chunk` when a UTF-8
        // decode error occurs in the final 1..3 bytes of the previous chunk and immediately
        // passes `(chunk, chunk_size)` to `ts_decode_utf8`, which dereferences `chunk[0]`
        // without checking `chunk_size == 0`. Never return `&[]` on that retry: supply the
        // remaining 1..3 bytes of `last_range` (which shrinks to 0 within 3 bytes) and let
        // the following chunk request abort cleanly.
        let decode_retry = byte_offset >= last_range.0 && byte_offset < last_range.1 && last_range.1 - byte_offset < 4;
        if !aborted.get() && (Instant::now() >= deadline || cancel.is_some_and(|c| c.load(Ordering::Relaxed))) {
            aborted.set(true);
        }
        if aborted.get() {
            if decode_retry {
                let end = last_range.1.min(slice.len());
                last_range = (byte_offset, end);
                return &slice[byte_offset..end];
            }
            return &[];
        }
        let mut end = slice.len().min(byte_offset.saturating_add(READ_CHUNK));
        if end < slice.len() {
            // Back off at most 3 UTF-8 continuation bytes so valid multi-byte chars are not
            // split across chunks (while invalid 0x80 runs never collapse chunk size to 1B).
            let mut back = 0;
            while back < 3 && end > byte_offset + 1 && (slice[end] & 0xC0) == 0x80 {
                end -= 1;
                back += 1;
            }
        }
        last_range = (byte_offset, end);
        &slice[byte_offset..end]
    };
    let tree = parser.parse_with_options(
        &mut read,
        None,
        Some(tree_sitter::ParseOptions::new().progress_callback(&mut progress)),
    );
    let tree = if aborted.get() { None } else { tree };
    if tree.is_none() {
        // Tree-sitter pauses a parser when halted by a progress callback (or sees a
        // truncated read when aborted); reset so reused parsers start fresh next time.
        parser.reset();
    }
    tree
}

/// Parses `src` with an existing Tree-sitter `parser` using [`DEFAULT_PARSE_BUDGET`].
pub fn parse_with(parser: &mut tree_sitter::Parser, lang: LanguageId, src: &[u8]) -> Option<tree_sitter::Tree> {
    parse_with_deadline(parser, lang, src, Instant::now() + DEFAULT_PARSE_BUDGET, None)
}

/// Parses `src` with the language's grammar, bounded by `deadline` and optional `cancel`.
pub fn parse_deadline(
    lang: LanguageId,
    src: &[u8],
    deadline: Instant,
    cancel: Option<&AtomicBool>,
) -> Option<tree_sitter::Tree> {
    let language = ts_language(lang)?;
    let mut parser = tree_sitter::Parser::new();
    parser.set_language(&language).ok()?;
    parse_with_deadline(&mut parser, lang, src, deadline, cancel)
}

/// Parses `src` with the language's grammar.
pub fn parse(lang: LanguageId, src: &[u8]) -> Option<tree_sitter::Tree> {
    parse_deadline(lang, src, Instant::now() + DEFAULT_PARSE_BUDGET, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn detects_by_extension_and_shebang() {
        let p = |s: &str| PathBuf::from(s);
        assert_eq!(detect(&p("a/b.rs"), b""), LanguageId::Rust);
        assert_eq!(detect(&p("x.S"), b""), LanguageId::Assembly);
        assert_eq!(detect(&p("x.cc"), b""), LanguageId::Cpp);
        assert_eq!(detect(&p("x.tsx"), b""), LanguageId::Tsx);
        assert_eq!(detect(&p("tool"), b"#!/usr/bin/env python3\nprint(1)\n"), LanguageId::Python);
        assert_eq!(detect(&p("run"), b"#!/bin/bash -e\n"), LanguageId::Bash);
        assert_eq!(detect(&p("cli"), b"#!/usr/bin/env -S node --flag\n"), LanguageId::JavaScript);
        assert_eq!(detect(&p("README"), b"hello"), LanguageId::PlainText);
    }

    #[test]
    fn header_and_inc_heuristics() {
        let p = PathBuf::from("/nonexistent/x.h");
        assert_eq!(detect(&p, b"int f(void);\n"), LanguageId::C);
        assert_eq!(detect(&p, b"namespace a { class B; }\n"), LanguageId::Cpp);
        let inc = PathBuf::from("/nonexistent/x.inc");
        assert_eq!(detect(&inc, b"  .macro save_regs\n  .endm\n"), LanguageId::Assembly);
        assert_eq!(detect(&inc, b"X(FOO, 1)\nX(BAR, 2)\n"), LanguageId::C);
    }

    #[test]
    fn all_highlight_queries_compile() {
        for lang in LanguageId::ALL {
            let (Some(language), Some(src)) = (ts_language(lang), highlight_query(lang)) else {
                continue;
            };
            if let Err(e) = tree_sitter::Query::new(&language, &src) {
                panic!("{} highlight query failed: {e}", lang.name());
            }
        }
    }

    #[test]
    fn bash_parser_handles_high_unicode_without_crashing() {
        let src = "echo {\u{10ffff}}\necho \"$😀\" {😀,b}\n# café\n";
        let tree = parse(LanguageId::Bash, src.as_bytes()).expect("bash tree");
        assert_eq!(tree.root_node().end_byte(), src.len());
    }

    #[test]
    fn python_parser_handles_deep_indentation_with_string_without_aborting() {
        let mut src = String::new();
        for i in 0..515 {
            for _ in 0..i {
                src.push(' ');
            }
            src.push_str("if 1:\n");
        }
        for _ in 0..515 {
            src.push(' ');
        }
        src.push_str("x = \"hello\"\n");
        assert!(parse(LanguageId::Python, src.as_bytes()).is_none(), "should degrade cleanly instead of aborting");
        // Normal Python still parses cleanly.
        assert!(parse(LanguageId::Python, b"def f():\n    return \"ok\"\n").is_some());
    }

    #[test]
    fn parse_is_bounded_and_reused_parser_recovers_after_timeout() {
        let c_bomb = format!("{}x{}", "/* ".repeat(4000), " */".repeat(4000));
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&ts_language(LanguageId::C).unwrap()).unwrap();
        let t0 = Instant::now();
        let _ = parse_with_deadline(
            &mut parser,
            LanguageId::C,
            c_bomb.as_bytes(),
            Instant::now() + Duration::from_millis(250),
            None,
        );
        assert!(t0.elapsed() < Duration::from_secs(2), "C bomb stalled for {:?}", t0.elapsed());
        // Reusing the same parser after a timed-out parse must succeed cleanly on a normal file.
        let normal = b"int main(void) { return 0; }\n";
        let tree = parse_with(&mut parser, LanguageId::C, normal).expect("reused parser failed after timeout");
        assert_eq!(tree.root_node().end_byte(), normal.len());

        let bash_bomb = format!("a = {};\n", "f(1)+".repeat(750) + "1").repeat(16);
        let t1 = Instant::now();
        let _ =
            parse_deadline(LanguageId::Bash, bash_bomb.as_bytes(), Instant::now() + Duration::from_millis(250), None);
        assert!(t1.elapsed() < Duration::from_secs(2), "Bash bomb stalled for {:?}", t1.elapsed());

        // JS/TS scanner unclosed-comment bomb must honor short deadlines without 8x overrun.
        let mut js_bomb = "a\n/*".repeat(2000);
        js_bomb.push_str(&" ".repeat(450_000));
        let cancel = AtomicBool::new(false);
        let t2 = Instant::now();
        let tree = parse_deadline(
            LanguageId::JavaScript,
            js_bomb.as_bytes(),
            Instant::now() + Duration::from_millis(50),
            Some(&cancel),
        );
        assert!(tree.is_none());
        let limit = if cfg!(debug_assertions) { Duration::from_secs(8) } else { Duration::from_secs(1) };
        assert!(t2.elapsed() < limit, "JS parse_deadline overran 50ms budget by {:?}", t2.elapsed());
    }

    #[test]
    fn python_parser_rejects_nul_in_comment_indent_bypass() {
        let mut bytes = Vec::new();
        for _ in 0..1024 {
            bytes.extend_from_slice(b"x = 1234\n");
        }
        bytes.extend_from_slice(b"if 1:\n");
        for i in 1..=515 {
            bytes.extend_from_slice(b"#\0");
            bytes.extend(std::iter::repeat_n(b' ', i));
            bytes.extend_from_slice(b"if 1:\n");
        }
        bytes.extend_from_slice(b"#\0");
        bytes.extend(std::iter::repeat_n(b' ', 516));
        bytes.extend_from_slice(b"s = \"hello\"\n");
        assert!(parse(LanguageId::Python, &bytes).is_none(), "must reject unsafe indentation after #\\0");
    }

    #[test]
    fn parse_deadline_and_cancel_honored_on_unclosed_comment_and_bash_regex() {
        use std::sync::Arc;

        let mut cpp = "a/*".repeat(500);
        cpp.push_str(&"*a".repeat(1_050_000));
        cpp.truncate(2 * 1024 * 1024);

        let cancel = Arc::new(AtomicBool::new(false));
        let c2 = cancel.clone();
        let h = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            c2.store(true, Ordering::Relaxed);
        });
        let t0 = Instant::now();
        let tree =
            parse_deadline(LanguageId::Cpp, cpp.as_bytes(), Instant::now() + DEFAULT_PARSE_BUDGET, Some(&cancel));
        let dt_cpp = t0.elapsed();
        let _ = h.join();
        assert!(tree.is_none(), "cancelled C++ parse must not return a partial tree");
        assert!(dt_cpp < Duration::from_millis(500), "C++ parse_deadline ignored cancel for {dt_cpp:?}");

        let mut c_src = "a/*".repeat(500);
        c_src.push_str(&"*a".repeat(1_050_000));
        c_src.truncate(2 * 1024 * 1024);
        let t1 = Instant::now();
        let tree_c = parse_deadline(LanguageId::C, c_src.as_bytes(), Instant::now() + Duration::from_millis(50), None);
        let dt_c = t1.elapsed();
        assert!(tree_c.is_none(), "timed-out C parse must not return a partial tree");
        assert!(dt_c < Duration::from_millis(500), "C parse_deadline overran 50ms budget by {dt_c:?}");

        let mut bash = "[[ a =~ ".repeat(500);
        bash.push_str(&" ".repeat(2_097_152));
        bash.truncate(2 * 1024 * 1024);
        let t2 = Instant::now();
        let tree_sh =
            parse_deadline(LanguageId::Bash, bash.as_bytes(), Instant::now() + Duration::from_millis(50), None);
        let dt_sh = t2.elapsed();
        assert!(tree_sh.is_none(), "timed-out Bash parse must not return a partial tree");
        assert!(dt_sh < Duration::from_millis(500), "Bash parse_deadline overran 50ms budget by {dt_sh:?}");

        // Invalid UTF-8 bytes straddling the 16 KiB read chunk boundary with immediate deadline
        // expiry must never segfault in `ts_decode_utf8` or hang.
        let mut bad_utf8 = vec![b'a'; 16 * 1024 - 2];
        bad_utf8.extend_from_slice(&[0xFF; 64]);
        bad_utf8.extend_from_slice(&vec![b'b'; 16 * 1024]);
        for ms in [0u64, 1, 5, 50] {
            let _ = parse_deadline(LanguageId::C, &bad_utf8, Instant::now() + Duration::from_millis(ms), None);
        }
    }
}
