//! Assembly support: dialect detection, symbol and call extraction, and
//! syntax highlighting for GNU as (x86, ARM, AArch64, RISC-V) and NASM.
//!
//! Everything here is a hand-written, line-oriented scanner. C-preprocessed
//! `.S` files mix `#include`, `#define`, and `/* ... */` comments into the
//! assembly, so those are understood in every dialect. All functions accept
//! arbitrary text without panicking; columns are UTF-8 byte offsets.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use crate::model::{
    EdgeKind, ExtractedCall, ExtractedImport, ExtractedSymbol, FileExtract, HighlightKind, SymbolKind, Visibility,
};

/// Assembly syntax family; it mostly decides which characters start comments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dialect {
    /// GNU as for x86 (AT&T or Intel syntax): `#` comments, `;` separates statements.
    Gas,
    /// 32-bit ARM: `@` and `//` comments, `#` immediates.
    Arm32,
    /// AArch64: `//` comments, `#` immediates.
    AArch64,
    /// RISC-V: `#` comments.
    RiscV,
    /// NASM/YASM Intel syntax: `;` comments.
    Nasm,
}

/// Highlighter state carried from one line to the next.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LineState {
    /// True while inside a `/* ... */` comment.
    pub in_block_comment: bool,
}

const MAX_SIGNATURE: usize = 240;
const MAX_FILE_SYMBOLS: usize = 65_536;
const MAX_FILE_CALLS: usize = 65_536;
const MAX_FILE_IMPORTS: usize = 16_384;
const MAX_NAME: usize = 512;

fn clip_name(s: &str) -> String {
    crate::util::truncate_on_char_boundary(s, MAX_NAME).to_string()
}
// Rarely consulted word lists are space-separated strings matched with `listed`.
const PREPROC: &str = "include include_next define undef if ifdef ifndef elif else endif \
    error warning pragma line";
/// Function-start macros; names containing `_LOCAL` define private symbols.
const STARTS: &str = "ENTRY GLOBAL WEAK SYM_FUNC_START SYM_FUNC_START_WEAK \
    SYM_FUNC_START_NOALIGN SYM_FUNC_START_WEAK_NOALIGN SYM_FUNC_START_LOCAL \
    SYM_FUNC_START_LOCAL_NOALIGN SYM_CODE_START SYM_CODE_START_NOALIGN SYM_CODE_START_LOCAL \
    SYM_CODE_START_LOCAL_NOALIGN SYM_TYPED_FUNC_START";
/// `ALIAS(alias, original)` macros.
const ALIASES: &str = "SYM_FUNC_ALIAS SYM_FUNC_ALIAS_WEAK SYM_FUNC_ALIAS_MEMFUNC \
    SYM_FUNC_ALIAS_LOCAL";
const ENDS: &str = "END ENDPROC SYM_FUNC_END SYM_CODE_END";
const CONDS: [&str; 17] =
    ["eq", "ne", "cs", "cc", "hs", "lo", "mi", "pl", "vs", "vc", "hi", "ls", "ge", "lt", "gt", "le", "al"];
const CALLS: [&str; 8] = ["call", "callq", "calll", "callw", "bl", "blx", "tail", "jal"];
/// Unconditional jumps, x86 `jcc`, ARM compare-and-branch, and RISC-V branches.
const JUMPS: [&str; 59] = [
    "jmp", "jmpq", "jmpl", "jmpw", "b", "j", "cbz", "cbnz", "tbz", "tbnz", "ja", "jae", "jb", "jbe", "jc", "jcxz",
    "jecxz", "jrcxz", "je", "jg", "jge", "jl", "jle", "jna", "jnae", "jnb", "jnbe", "jnc", "jne", "jng", "jnge", "jnl",
    "jnle", "jno", "jnp", "jns", "jnz", "jo", "jp", "jpe", "jpo", "js", "jz", "beq", "bne", "blt", "bge", "bltu",
    "bgeu", "beqz", "bnez", "blez", "bgez", "bltz", "bgtz", "bgt", "ble", "bgtu", "bleu",
];
const NASM_DATA: [&str; 19] = [
    "db", "dw", "dd", "dq", "dt", "do", "dy", "dz", "resb", "resw", "resd", "resq", "rest", "reso", "resy", "resz",
    "equ", "times", "incbin",
];
const NASM_DIRECTIVES: [&str; 19] = [
    "section", "segment", "global", "extern", "bits", "default", "org", "align", "alignb", "struc", "endstruc",
    "istruc", "iend", "at", "cpu", "common", "static", "proc", "endp",
];

type Span = (usize, usize, Seg);
type Pos = (usize, usize);

fn listed(list: &str, word: &str) -> bool {
    !word.is_empty() && list.split_ascii_whitespace().any(|w| w == word)
}

/// Returns true for characters allowed in assembly identifiers.
pub fn is_ident_char(c: char) -> bool {
    c.is_ascii() && is_ident_byte(c as u8)
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'$')
}

fn ident_end(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && is_ident_byte(b[i]) {
        i += 1;
    }
    i
}

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && b[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

/// ASCII-lowercases a short word into `buf`; longer words map to "".
fn lower<'b>(w: &str, buf: &'b mut [u8; 24]) -> &'b str {
    if w.len() > buf.len() {
        return "";
    }
    for (d, s) in buf.iter_mut().zip(w.bytes()) {
        *d = s.to_ascii_lowercase();
    }
    std::str::from_utf8(&buf[..w.len()]).unwrap_or("")
}

fn first_ident(s: &str) -> Option<(usize, &str)> {
    let i = skip_ws(s.as_bytes(), 0);
    let e = ident_end(s.as_bytes(), i);
    (e > i).then(|| (i, &s[i..e]))
}

fn valid_name(n: &str) -> bool {
    n.bytes().next().is_some_and(|c| !c.is_ascii_digit()) && n.bytes().all(is_ident_byte)
}

fn names(list: &str) -> impl Iterator<Item = &str> {
    list.split(',').filter_map(list_item_name).filter(|n| valid_name(n))
}

fn list_item_name(item: &str) -> Option<&str> {
    match unwrap_macro_name(item.trim()) {
        Some((_, inner)) => Some(inner),
        None => first_ident(item).map(|(_, n)| n),
    }
}

/// `(offset, inner)` for a macro-wrapped symbol name such as `ASM_PFX(f)` (EDK2),
/// `C_SYMBOL_NAME(f)` (glibc), or `FUNCTION(f)`; `offset` is the byte offset of `inner`.
fn unwrap_macro_name(token: &str) -> Option<(usize, &str)> {
    let open = token.find('(')?;
    let head = &token[..open];
    let head_ok = head.bytes().next().is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
        && head.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_');
    let args = token[open + 1..].strip_suffix(')')?;
    let inner = args.trim();
    let lead = args.len() - args.trim_start().len();
    (head_ok && valid_name(inner)).then_some((open + 1 + lead, inner))
}

/// `(hash, word end, word)` when the line is a C preprocessor directive.
fn preproc(line: &str) -> Option<(usize, usize, &str)> {
    let b = line.as_bytes();
    let h = skip_ws(b, 0);
    if b.get(h) != Some(&b'#') {
        return None;
    }
    let ws = skip_ws(b, h + 1);
    let we = ident_end(b, ws);
    listed(PREPROC, &line[ws..we]).then(|| (h, we, &line[ws..we]))
}

/// Splits a register-like token such as `x30` into `("x", 30)`.
fn reg_number(t: &str) -> Option<(&str, u32)> {
    let i = t.bytes().position(|c| c.is_ascii_digit())?;
    let n = &t[i..];
    let canonical = n.len() == 1 || (n.len() == 2 && !n.starts_with('0'));
    let digits = canonical && n.bytes().all(|c| c.is_ascii_digit());
    Some((&t[..i], n.parse().ok().filter(|_| digits)?))
}

fn x86_reg(t: &str) -> bool {
    const GPR: [&str; 9] = ["ax", "bx", "cx", "dx", "si", "di", "bp", "sp", "ip"];
    let base = if t.len() == 3 { t.strip_prefix(['r', 'e']).unwrap_or(t) } else { t };
    let r = if t.starts_with('r') { t.strip_suffix(['d', 'w', 'b', 'l']).unwrap_or(t) } else { t };
    GPR.contains(&base)
        || matches!(t, "sil" | "dil" | "bpl" | "spl" | "cs" | "ds" | "es" | "fs" | "gs" | "ss" | "st")
        || matches!(t.as_bytes(), [b'a'..=b'd', b'l' | b'h'])
        || matches!(reg_number(r), Some(("r", 8..=15)))
        || matches!(
            reg_number(t),
            Some(("xmm" | "ymm" | "zmm", 0..=31) | ("cr", 0..=15) | ("dr" | "mm" | "k" | "st", 0..=7))
        )
}

fn is_register(tok: &str, d: Dialect) -> bool {
    let base = tok.split_once('.').map_or(tok, |(b, _)| b);
    if base.len() > 5 {
        return false;
    }
    let mut buf = [0u8; 24];
    let t = lower(base, &mut buf);
    let n = reg_number(t);
    match d {
        Dialect::Gas | Dialect::Nasm => x86_reg(t),
        Dialect::AArch64 => {
            matches!(t, "sp" | "wsp" | "xzr" | "wzr" | "lr" | "fp")
                || matches!(n, Some(("x" | "w", 0..=30) | ("p", 0..=15) | ("ip", 0..=1)))
                || matches!(n, Some(("v" | "q" | "d" | "s" | "h" | "b" | "z", 0..=31)))
        }
        Dialect::Arm32 => {
            matches!(t, "sp" | "lr" | "pc" | "fp" | "ip" | "sb" | "sl" | "apsr" | "cpsr" | "spsr")
                || matches!(n, Some(("r" | "q" | "c" | "p", 0..=15) | ("s" | "d", 0..=31)))
        }
        Dialect::RiscV => {
            matches!(t, "zero" | "ra" | "sp" | "gp" | "tp" | "fp")
                || matches!(n, Some(("x" | "f" | "v", 0..=31) | ("s" | "ft" | "fs", 0..=11)))
                || matches!(n, Some(("t", 0..=6) | ("a" | "fa", 0..=7)))
        }
    }
}

/// Guesses the dialect from register, mnemonic, and directive spellings in
/// the first 64 KiB of `text`. Defaults to [`Dialect::Gas`].
pub fn detect_dialect(text: &str) -> Dialect {
    let mut end = text.len().min(1 << 16);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    // Scores in the order Gas, AArch64, Arm32, RiscV, Nasm.
    let mut s = [0i32; 5];
    for line in text[..end].lines() {
        let t = line.trim_start();
        let b = t.as_bytes();
        match b.first() {
            Some(b';') => s[4] += 1,
            Some(b'@') => s[2] += 1,
            Some(b'/') if t.starts_with("//") => s[1] += 1,
            _ => {}
        }
        let mut i = 0;
        while i < b.len() {
            let e = ident_end(b, i).max(i + 1);
            if is_ident_byte(b[i]) && !b[i].is_ascii_digit() {
                let start = if i > 0 && b[i - 1] == b'%' { i - 1 } else { i };
                score_token(&t[start..e], start == 0, &mut s);
            }
            i = e;
        }
    }
    let best = (0..5).fold(0, |b, k| if s[k] > s[b] { k } else { b });
    let order = [Dialect::Gas, Dialect::AArch64, Dialect::Arm32, Dialect::RiscV];
    order.get(best).copied().unwrap_or(Dialect::Nasm)
}

fn score_token(tok: &str, first: bool, s: &mut [i32; 5]) {
    let mut buf = [0u8; 24];
    let w = lower(tok, &mut buf);
    let (k, n) = match w {
        ".intel_syntax" => (0, 1000),
        ".code16" | ".code32" | ".code64" => (0, 5),
        "adrp" | "xzr" | "wzr" => (1, 4),
        ".thumb" | ".arm" | ".syntax" | ".thumb_func" | ".fpu" => (2, 5),
        "bx" => (2, 3),
        ".option" => (3, 5),
        "%hi" | "%lo" | "%pcrel_hi" | "%pcrel_lo" => (3, 3),
        "addi" | "li" | "lui" | "auipc" | "jalr" | "ecall" | "csrr" | "csrw" | "ra" => (3, 2),
        "%macro" | "%define" | "%include" | "%endmacro" | "%assign" => (4, 3),
        "equ" | "db" | "dw" | "dd" | "dq" | "resb" | "resq" | "qword" | "dword" | "rel" => (4, 2),
        "section" | "segment" | "global" | "extern" | "bits" | "times" if first => (4, 4),
        _ if w.strip_prefix('%').is_some_and(x86_reg) => (0, 3),
        _ if w.starts_with("b.") => (1, 3),
        _ => match reg_number(w) {
            Some(("x" | "w", 0..=30)) => (1, 2),
            Some(("r", 0..=7)) => (2, 2),
            Some(("a", 0..=7) | ("t", 0..=6)) => (3, 2),
            _ if w.len() == 3 && w.starts_with(['r', 'e']) && x86_reg(w) => (4, 1),
            _ => return,
        },
    };
    s[k] += n;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Seg {
    Code,
    Str,
    Comment,
}

fn block_end(b: &[u8], from: usize) -> Option<usize> {
    let p = b.get(from..)?.windows(2).position(|w| w == b"*/")?;
    Some(from + p + 2)
}

fn string_end(b: &[u8], i: usize, quote: u8, d: Dialect) -> usize {
    let escapes = d != Dialect::Nasm || quote == b'`';
    let mut j = i + 1;
    while j < b.len() && b[j] != quote {
        j += if escapes && b[j] == b'\\' { 2 } else { 1 };
    }
    (j + 1).min(b.len())
}

/// End of a GNU as character literal: `'c`, `'\n`, optionally closed by `'`.
fn char_lit_end(line: &str, i: usize) -> usize {
    let b = line.as_bytes();
    let mut j = i + 1 + usize::from(b.get(i + 1) == Some(&b'\\'));
    j += line.get(j..).and_then(|r| r.chars().next()).map_or(0, char::len_utf8);
    (j + usize::from(b.get(j) == Some(&b'\''))).min(b.len())
}

/// Splits a line into contiguous code, string, and comment byte ranges.
fn segments(line: &str, d: Dialect, st: LineState, out: &mut Vec<Span>) -> LineState {
    let b = line.as_bytes();
    let mut i = 0;
    if st.in_block_comment {
        i = block_end(b, 0).unwrap_or(usize::MAX);
        out.extend((!b.is_empty()).then_some((0, i.min(b.len()), Seg::Comment)));
        if i == usize::MAX {
            return st;
        }
    }
    let pre = !st.in_block_comment && preproc(line).is_some();
    let first = skip_ws(b, 0);
    let (hash, arm, nasm) = (
        matches!(d, Dialect::Gas | Dialect::RiscV),
        matches!(d, Dialect::Arm32 | Dialect::AArch64),
        d == Dialect::Nasm,
    );
    let mut code = i;
    while i < b.len() {
        let (c, n) = (b[i], b.get(i + 1).copied());
        let line_comment = match c {
            b'/' => n == Some(b'/') && !nasm,
            b'#' => !pre && (hash || (arm && i == first)),
            b'@' => !pre && d == Dialect::Arm32,
            b';' => nasm,
            _ => false,
        };
        let (end, kind) = if line_comment {
            (b.len(), Seg::Comment)
        } else if c == b'/' && n == Some(b'*') {
            (block_end(b, i + 2).unwrap_or(usize::MAX), Seg::Comment)
        } else if c == b'"' || (nasm && matches!(c, b'\'' | b'`')) {
            (string_end(b, i, c, d), Seg::Str)
        } else if c == b'\'' {
            (char_lit_end(line, i), Seg::Str)
        } else {
            i += 1;
            continue;
        };
        if code < i {
            out.push((code, i, Seg::Code));
        }
        out.push((i, end.min(b.len()), kind));
        if end == usize::MAX {
            return LineState { in_block_comment: true };
        }
        (i, code) = (end, end);
    }
    if code < b.len() {
        out.push((code, b.len(), Seg::Code));
    }
    LineState::default()
}

/// Replaces comments with spaces, keeping byte offsets stable.
fn mask<'a>(line: &'a str, d: Dialect, st: &mut LineState, segs: &mut Vec<Span>) -> Cow<'a, str> {
    segs.clear();
    *st = segments(line, d, *st, segs);
    if !segs.iter().any(|s| s.2 == Seg::Comment) {
        return Cow::Borrowed(line);
    }
    let mut bytes = line.as_bytes().to_vec();
    for &(a, e, _) in segs.iter().filter(|s| s.2 == Seg::Comment) {
        bytes[a..e].fill(b' ');
    }
    // Whole characters were replaced by ASCII spaces, so this cannot fail.
    String::from_utf8(bytes).map_or(Cow::Borrowed(line), Cow::Owned)
}

/// Calls `f(offset, text)` for each `;`-separated statement of a comment-free line.
fn for_statements<'s>(line: &'s str, d: Dialect, mut f: impl FnMut(usize, &'s str)) {
    let (mut start, mut i, mut in_str) = (0, 0, false);
    let b = line.as_bytes();
    let split = d != Dialect::Nasm && preproc(line).is_none();
    while split && i < b.len() {
        match b[i] {
            b'\\' if in_str => i += 1,
            b'"' => in_str = !in_str,
            b'\'' if !in_str => i += 1,
            b';' if !in_str => {
                f(start, &line[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    f(start, line.get(start..).unwrap_or(""));
}

/// Consumes leading `name:` labels, calling `f(offset, name)` for each, and
/// returns the offset where the rest of the statement starts.
fn take_labels<'s>(s: &'s str, mut f: impl FnMut(usize, &'s str)) -> usize {
    let b = s.as_bytes();
    let mut i = skip_ws(b, 0);
    loop {
        let mut j = i;
        while j < b.len() && (is_ident_byte(b[j]) || matches!(b[j], b'\\' | b'(' | b')' | b'@')) {
            j += 1;
        }
        if j == i || b.get(j) != Some(&b':') {
            return i;
        }
        f(i, &s[i..j]);
        i = skip_ws(b, j + 1 + usize::from(b.get(j + 1) == Some(&b':')));
    }
}

fn quoted(s: &str) -> Option<&str> {
    let s = s.trim_start();
    let close = match s.as_bytes().first()? {
        b'"' => b'"',
        b'\'' => b'\'',
        b'<' => b'>',
        _ => return None,
    };
    let end = s[1..].bytes().position(|c| c == close)?;
    Some(&s[1..1 + end]).filter(|p| !p.is_empty())
}

fn signature(line: &str) -> String {
    // Only a bounded prefix is examined, so the cost (and the String's capacity) does not
    // grow with the line: a single line can define thousands of labels, and each of them
    // gets its own signature.
    let head = &line[..crate::text::clamp_to_boundary(line, MAX_SIGNATURE * 4)];
    let mut s = String::with_capacity(head.len().min(MAX_SIGNATURE));
    for w in head.split_whitespace() {
        if !s.is_empty() {
            if s.len() + 1 >= MAX_SIGNATURE {
                break;
            }
            s.push(' ');
        }
        let cut = crate::text::clamp_to_boundary(w, MAX_SIGNATURE - s.len());
        s.push_str(&w[..cut]);
        if cut < w.len() {
            break;
        }
    }
    s
}

/// Classifies a lowercase mnemonic as a call or branch.
fn classify_branch(m: &str) -> Option<EdgeKind> {
    let m = m.strip_suffix(".w").or_else(|| m.strip_suffix(".n")).unwrap_or(m);
    match m.as_bytes().first() {
        Some(b'b' | b'c' | b'j' | b't') => {}
        Some(b'l') if m.starts_with("loop") && m.len() <= 7 => return Some(EdgeKind::Branch),
        _ => return None,
    }
    let cond = |p: &str| m.strip_prefix(p).is_some_and(|c| CONDS.contains(&c));
    if CALLS.contains(&m) {
        Some(EdgeKind::Call)
    } else if JUMPS.contains(&m) || cond("b") || cond("b.") || cond("bc.") {
        Some(EdgeKind::Branch)
    } else {
        cond("bl").then_some(EdgeKind::Call)
    }
}

/// Extracts the symbol a branch targets from its operands as `(offset, name)`.
/// Indirect, register, numeric local label, and absolute targets yield None.
fn branch_target(ops: &str, d: Dialect) -> Option<(usize, &str)> {
    let b = ops.as_bytes();
    let (mut depth, mut i) = (0i32, 0);
    for (k, &c) in b.iter().enumerate() {
        match c {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            b',' if depth <= 0 => i = k + 1,
            _ => {}
        }
    }
    loop {
        i = skip_ws(b, i);
        i += usize::from(b.get(i) == Some(&b'#'));
        if b.get(i) == Some(&b':') {
            i += 2 + b.get(i + 1..)?.iter().position(|&c| c == b':')?;
        }
        if b.get(i) == Some(&b'%') {
            let e = ident_end(b, i + 1);
            if b.get(e) != Some(&b'(') {
                return None;
            }
            i = skip_ws(b, e + 1);
        }
        i += usize::from(b.get(i) == Some(&b'$'));
        let e = ident_end(b, i);
        let name = ops.get(i..e).filter(|n| !n.is_empty())?;
        let mut buf = [0u8; 24];
        let size = ["short", "near", "far", "ptr", "qword", "dword", "word", "byte"];
        if size.contains(&lower(name, &mut buf)) {
            i = e;
            continue;
        }
        let numeric = name.as_bytes()[0].is_ascii_digit() || name.bytes().all(|c| c == b'.');
        // `b ASM_PFX(f)`: an upper-case wrapper macro names `f` (unlike `bl foo(PLT)`).
        if b.get(e) == Some(&b'(')
            && !name.bytes().any(|c| c.is_ascii_lowercase())
            && let Some(close) = ops[e..].find(')')
            && let Some((o, inner)) = unwrap_macro_name(&ops[i..e + close + 1])
        {
            return (!is_register(inner, d)).then_some((i + o, inner));
        }
        return (!numeric && !is_register(name, d)).then_some((i, name));
    }
}

fn is_boundary(s: &ExtractedSymbol) -> bool {
    s.kind == SymbolKind::Function || (s.kind == SymbolKind::Label && s.visibility == Visibility::Public)
}

struct Scanner<'a> {
    d: Dialect,
    globals: HashSet<&'a str>,
    funcs: HashSet<&'a str>,
    out: FileExtract,
    /// Per symbol: the end line is final (explicit end marker or a bodiless symbol).
    done: Vec<bool>,
    /// The last symbol, when a function-start macro defined it.
    macro_sym: Option<usize>,
    /// Named end markers (`.size`, `SYM_FUNC_END`, `endp`) in line order.
    ends: HashMap<&'a str, Vec<u32>>,
    enclosing: Option<u32>,
    last_func: Option<usize>,
    open_macros: Vec<usize>,
    open_define: Option<usize>,
}

impl<'a> Scanner<'a> {
    /// Collects `.globl`-style and function-type declarations for the whole file.
    fn declare(&mut self, lines: &[&'a str]) {
        let d = self.d;
        let mut declare = |s: &'a str| {
            let i = take_labels(s, |_, _| {});
            if !matches!(s.as_bytes().get(i), Some(b'.' | b'g' | b'G' | b'a' | b'A')) {
                return;
            }
            let e = ident_end(s.as_bytes(), i);
            let (word, rest) = (&s[i..e], &s[e..]);
            let mut buf = [0u8; 24];
            match lower(word, &mut buf) {
                ".globl" | ".global" | ".weak" => self.globals.extend(names(rest)),
                // EDK2: `ASM_GLOBAL ASM_PFX(name)`.
                "asm_global" => self.globals.extend(names(rest)),
                "global" if d == Dialect::Nasm => {
                    self.globals.extend(names(rest));
                    if !rest.contains(":data") && !rest.contains(":object") {
                        self.funcs.extend(names(rest));
                    }
                }
                ".type" if rest.contains("function") || rest.contains("STT_FUNC") => {
                    self.funcs.extend(names(rest).next());
                }
                ".func" => self.funcs.extend(names(rest).next()),
                // Declaration macros such as `GLOBL(name)`.
                lw if lw.contains("glob") && !word.bytes().any(|c| c.is_ascii_lowercase()) => {
                    if let Some(args) = rest.trim_start().strip_prefix('(') {
                        self.globals.extend(names(args.trim_end().trim_end_matches(')')));
                    }
                }
                _ => {}
            }
        };
        for &line in lines {
            for_statements(line, d, |_, s| declare(s));
        }
    }

    fn push_sig(&mut self, name: &str, kind: SymbolKind, vis: Visibility, p: Pos, sig: String) -> Option<usize> {
        if self.out.symbols.len() >= MAX_FILE_SYMBOLS {
            return None;
        }
        let (idx, ln) = (self.out.symbols.len(), p.0 as u32);
        let clipped = clip_name(name);
        self.out.symbols.push(ExtractedSymbol {
            qualified_name: clipped.clone(),
            name: clipped,
            kind,
            visibility: vis,
            is_declaration: false,
            owner_type: None,
            line: ln,
            col: p.1 as u32,
            start_line: ln,
            end_line: ln,
            signature: sig,
            parent: None,
        });
        self.done.push(false);
        self.macro_sym = None;
        if kind == SymbolKind::Function {
            self.last_func = Some(idx);
        }
        if is_boundary(&self.out.symbols[idx]) {
            self.enclosing = Some(idx as u32);
        }
        Some(idx)
    }

    fn push(&mut self, name: &str, kind: SymbolKind, vis: Visibility, p: Pos, line: &str) -> Option<usize> {
        if self.out.symbols.len() >= MAX_FILE_SYMBOLS {
            return None;
        }
        self.push_sig(name, kind, vis, p, signature(line))
    }

    fn vis(&self, name: &str) -> Visibility {
        match self.globals.contains(name) && !name.starts_with(".L") {
            true => Visibility::Public,
            false => Visibility::Private,
        }
    }

    fn label(&mut self, p: Pos, name: &str, sig: &str) {
        if self.out.symbols.len() >= MAX_FILE_SYMBOLS {
            return;
        }
        // `ASM_PFX(name):` and similar macro-wrapped labels define `name`.
        let (p, name) = match unwrap_macro_name(name) {
            Some((o, inner)) if !valid_name(name) => ((p.0, p.1 + o), inner),
            _ => (p, name),
        };
        let dup = self.macro_sym.is_some_and(|i| {
            let s = &self.out.symbols[i];
            s.name == name && p.0 as u32 <= s.line.saturating_add(4)
        });
        if valid_name(name) && !dup {
            let func = self.funcs.contains(name);
            let kind = if func { SymbolKind::Function } else { SymbolKind::Label };
            self.push_sig(name, kind, self.vis(name), p, sig.to_string());
        }
    }

    fn constant(&mut self, p: Pos, name: &str, line: &str) {
        if valid_name(name) {
            self.push(name, SymbolKind::Constant, self.vis(name), p, line);
        }
    }

    fn close(&mut self, idx: Option<usize>, ln: usize) {
        if let Some(i) = idx.filter(|&i| !self.done[i]) {
            self.out.symbols[i].end_line = ln as u32;
            self.done[i] = true;
        }
    }

    fn import(&mut self, ln: usize, rest: &str) {
        if self.out.imports.len() >= MAX_FILE_IMPORTS {
            return;
        }
        if let Some(p) = quoted(rest) {
            self.out.imports.push(ExtractedImport {
                raw_path: clip_name(p),
                imported_name: None,
                line: ln as u32,
                system: rest.trim_start().starts_with('<'),
            });
        }
    }

    fn statement(&mut self, ln: usize, line: &'a str, off: usize, s: &'a str) {
        let b = s.as_bytes();
        if off == 0
            && let Some((_, we, word)) = preproc(s)
        {
            return self.preprocessor(ln, line, word, &s[we..], we);
        }
        let mut labels: Vec<(usize, &'a str)> = Vec::new();
        let ws = take_labels(s, |o, n| labels.push((off + o, n)));
        let we = ident_end(b, ws + usize::from(b.get(ws) == Some(&b'%')));
        let (word, rest) = (&s[ws..we], &s[we..]);
        let rt = rest.trim_start();
        let at = off + we + (rest.len() - rt.len());
        let mut buf = [0u8; 24];
        let lw = lower(word, &mut buf);
        let equ = if lw == "equ" { labels.pop() } else { None };
        if !labels.is_empty() && self.out.symbols.len() < MAX_FILE_SYMBOLS {
            let sig = signature(line);
            for &(col, n) in &labels {
                if self.out.symbols.len() >= MAX_FILE_SYMBOLS {
                    break;
                }
                self.label((ln, col), n, &sig);
            }
        }
        let upper = |w: &str| !w.is_empty() && !w.bytes().any(|c| c.is_ascii_lowercase());
        if let Some((col, n)) = equ {
            self.constant((ln, col), n, line);
        } else if let Some(args) = rt.strip_prefix('(').filter(|_| upper(word)) {
            let arg = first_ident(args).map(|(o, n)| (at + 1 + o, n));
            self.macro_call(ln, line, word, arg);
        } else if rt.starts_with('=') && !rt.starts_with("==") {
            self.constant((ln, off + ws), word, line);
        } else if word.starts_with(['.', '%']) {
            self.directive(ln, line, lw, rt, at);
        } else if matches!(lw, "func" | "endfunc")
            && let Some((o, n)) = first_ident(rt).filter(|(_, n)| valid_name(n))
        {
            // Arm Trusted Firmware-A style `func name` ... `endfunc name` macros.
            if lw == "func" {
                self.macro_sym = self.push(n, SymbolKind::Function, self.vis(n), (ln, at + o), line);
            } else {
                self.ends.entry(n).or_default().push(ln as u32);
            }
        } else if !word.is_empty() {
            self.other(ln, line, (off + ws, word), rt, at);
        }
    }

    fn preprocessor(&mut self, ln: usize, line: &str, word: &str, rest: &str, at: usize) {
        if word.starts_with("include") {
            self.import(ln, rest);
        } else if word == "define"
            && let Some((o, n)) = first_ident(rest).filter(|(_, n)| valid_name(n))
        {
            let idx = self.push(n, SymbolKind::Macro, Visibility::Unknown, (ln, at + o), line);
            self.open_define = idx.filter(|_| line.trim_end().ends_with('\\'));
        }
    }

    fn macro_call(&mut self, ln: usize, line: &str, word: &str, arg: Option<(usize, &'a str)>) {
        let Some((col, name)) = arg.filter(|(_, n)| valid_name(n)) else {
            return;
        };
        let local = word.contains("_LOCAL");
        let vis = if local { Visibility::Private } else { Visibility::Public };
        if listed(STARTS, word) {
            self.macro_sym = self.push(name, SymbolKind::Function, vis, (ln, col), line);
        } else if listed(ALIASES, word) {
            // An alias has no body: it neither encloses later code nor spans lines.
            let saved = (self.enclosing, self.last_func);
            if let Some(idx) = self.push(name, SymbolKind::Function, vis, (ln, col), line) {
                self.done[idx] = true;
            }
            (self.enclosing, self.last_func) = saved;
        } else if listed(ENDS, word) {
            self.ends.entry(name).or_default().push(ln as u32);
        }
    }

    fn directive(&mut self, ln: usize, line: &str, lw: &str, rt: &'a str, at: usize) {
        let name = first_ident(rt).filter(|(_, n)| valid_name(n));
        match (lw, name) {
            (".set" | ".equ" | ".equiv" | ".eqv", Some((o, n))) => {
                self.constant((ln, at + o), n, line);
            }
            (".macro" | "%macro" | "%imacro" | "%define" | "%xdefine", Some((o, n))) => {
                if let Some(idx) = self.push(n, SymbolKind::Macro, Visibility::Unknown, (ln, at + o), line)
                    && lw.ends_with("macro")
                {
                    self.open_macros.push(idx);
                }
            }
            (".endm" | ".endmacro" | "%endmacro", _) => {
                let idx = self.open_macros.pop();
                self.close(idx, ln);
            }
            (".size", Some((_, n))) => self.ends.entry(n).or_default().push(ln as u32),
            (".endfunc", _) => self.close(self.last_func, ln),
            (".include" | "%include", _) => self.import(ln, rt),
            _ => {}
        }
    }

    /// Handles `name equ v`, `name proc`, `name endp`, and instructions.
    fn other(&mut self, ln: usize, line: &str, (col, word): (usize, &'a str), rt: &'a str, at: usize) {
        let (mut buf, mut buf2) = ([0u8; 24], [0u8; 24]);
        let edge = classify_branch(lower(word, &mut buf));
        // Only `equ`, `proc`, and `endp` matter as second words.
        let maybe = matches!(rt.as_bytes().first(), Some(b'e' | b'E' | b'p' | b'P'));
        let next = match first_ident(rt) {
            Some((_, w)) if maybe => lower(w, &mut buf2),
            _ => "",
        };
        match next {
            _ if edge.is_some() => {}
            "equ" => return self.constant((ln, col), word, line),
            "proc" if valid_name(word) => {
                let private = rt.to_ascii_lowercase().contains("private");
                let vis = if private { Visibility::Private } else { Visibility::Public };
                let _ = self.push(word, SymbolKind::Function, vis, (ln, col), line);
                return;
            }
            "endp" => return self.ends.entry(word).or_default().push(ln as u32),
            _ => {}
        }
        if word.eq_ignore_ascii_case("endp") {
            self.close(self.last_func, ln);
        } else if self.out.calls.len() < MAX_FILE_CALLS
            && let Some(kind) = edge
            && let Some((o, callee)) = branch_target(rt, self.d)
        {
            self.out.calls.push(ExtractedCall {
                callee: clip_name(callee),
                qualifier: None,
                line: ln as u32,
                col: (at + o) as u32,
                kind,
                enclosing: self.enclosing,
            });
        }
    }

    /// Resolves end lines of functions and public labels without an explicit end.
    fn finish(self, n_lines: usize) -> FileExtract {
        let Scanner { mut out, done, ends, .. } = self;
        let last = n_lines.saturating_sub(1) as u32;
        let bounds: Vec<u32> = out.symbols.iter().filter(|s| is_boundary(s)).map(|s| s.line).collect();
        for (sym, &done) in out.symbols.iter_mut().zip(&done) {
            if done || !is_boundary(sym) {
                continue;
            }
            let marks = ends.get(sym.name.as_str()).map_or(&[][..], |v| v.as_slice());
            let next = bounds.get(bounds.partition_point(|&l| l <= sym.line));
            let end = match marks.get(marks.partition_point(|&l| l < sym.start_line)) {
                Some(&l) => l,
                None => next.map_or(last, |&l| l - 1),
            };
            sym.end_line = end.max(sym.start_line);
        }
        out
    }
}

/// Extracts symbols, calls/branches, and includes from an assembly file.
pub fn scan(text: &str) -> FileExtract {
    let d = detect_dialect(text);
    let (mut segs, mut state) = (Vec::new(), LineState::default());
    let masked: Vec<Cow<str>> = text.lines().map(|l| mask(l, d, &mut state, &mut segs)).collect();
    let lines: Vec<&str> = masked.iter().map(|m| m.as_ref()).collect();
    let mut sc = Scanner {
        d,
        globals: HashSet::new(),
        funcs: HashSet::new(),
        out: FileExtract::default(),
        done: Vec::new(),
        macro_sym: None,
        ends: HashMap::new(),
        enclosing: None,
        last_func: None,
        open_macros: Vec::new(),
        open_define: None,
    };
    sc.declare(&lines);
    for (ln, &line) in lines.iter().enumerate() {
        if let Some(idx) = sc.open_define {
            sc.out.symbols[idx].end_line = ln as u32;
            sc.open_define = line.trim_end().ends_with('\\').then_some(idx);
            continue;
        }
        for_statements(line, d, |off, s| sc.statement(ln, line, off, s));
    }
    sc.finish(lines.len())
}

/// Finds the definition of a numeric local label reference such as `1f` (next
/// `1:` at or after `line`) or `1b` (previous `1:` at or before `line`).
/// Returns `(line, byte_col)`; None for other references or when not found.
pub fn resolve_local_label(lines: &[&str], line: usize, reference: &str) -> Option<(usize, usize)> {
    let r = reference.trim();
    let dir = r.as_bytes().last()?.to_ascii_lowercase();
    if !matches!(dir, b'f' | b'b') || line >= lines.len() {
        return None;
    }
    let num = &r[..r.len() - 1];
    if num.is_empty() || !num.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let find = |l: usize| {
        let mut hit = None;
        for_statements(lines[l], Dialect::Gas, |off, s| {
            take_labels(s, |o, n| {
                if n == num && (dir == b'b' || hit.is_none()) {
                    hit = Some((l, off + o));
                }
            });
        });
        hit
    };
    match dir {
        b'f' => (line..lines.len()).find_map(find),
        _ => (0..=line).rev().find_map(find),
    }
}

struct Highlighter<'a> {
    line: &'a str,
    d: Dialect,
    at_start: bool,
    out: Vec<(usize, usize, HighlightKind)>,
}

impl Highlighter<'_> {
    fn push(&mut self, a: usize, e: usize, kind: HighlightKind) {
        if e > a {
            self.out.push((a, e, kind));
        }
    }

    fn code(&mut self, a: usize, e: usize) {
        let (b, d) = (self.line.as_bytes(), self.d);
        let mut i = a;
        while i < e {
            let c = b[i];
            let arm = matches!(d, Dialect::Arm32 | Dialect::AArch64);
            if c == b';' && d != Dialect::Nasm {
                self.at_start = true;
                i += 1;
            } else if (c == b'#' && arm) || (c == b'$' && d == Dialect::Gas) {
                let j = i + 1 + usize::from(matches!(b.get(i + 1), Some(b'-' | b'+')));
                let k = if j < e && b[j].is_ascii_digit() { ident_end(b, j).min(e) } else { i };
                self.push(i, k, HighlightKind::Number);
                i = k.max(i + 1);
            } else if c == b'%' && matches!(d, Dialect::Gas | Dialect::Nasm) {
                let k = ident_end(b, i + 1).min(e);
                if d == Dialect::Gas && is_register(&self.line[i + 1..k], d) {
                    self.push(i, k, HighlightKind::Register);
                } else if d == Dialect::Nasm && self.at_start && k > i + 1 {
                    self.push(i, k, HighlightKind::Directive);
                    self.at_start = false;
                }
                i = k.max(i + 1);
            } else if c.is_ascii_digit() {
                i = self.number(i, ident_end(b, i).min(e));
            } else if c.is_ascii_alphabetic() || matches!(c, b'_' | b'.' | b'$') {
                i = self.word(i, ident_end(b, i).min(e));
            } else {
                i += 1;
            }
        }
    }

    fn number(&mut self, i: usize, k: usize) -> usize {
        let b = self.line.as_bytes();
        let digits = |t: &[u8]| t.iter().all(u8::is_ascii_digit);
        let tok = &b[i..k];
        if self.at_start && digits(tok) && b.get(k) == Some(&b':') {
            self.push(i, k, HighlightKind::Label);
            return k + 1;
        }
        let local = tok.len() >= 2 && matches!(tok.last(), Some(b'f' | b'b'));
        let local = local && digits(&tok[..tok.len() - 1]);
        self.push(i, k, if local { HighlightKind::Label } else { HighlightKind::Number });
        self.at_start = false;
        k
    }

    fn word(&mut self, i: usize, k: usize) -> usize {
        let (b, d) = (self.line.as_bytes(), self.d);
        let tok = &self.line[i..k];
        let next = b.get(k).copied();
        let macro_call = next == Some(b'(')
            && tok.bytes().any(|c| c.is_ascii_uppercase())
            && !tok.bytes().any(|c| c.is_ascii_lowercase());
        if !self.at_start {
            if is_register(tok, d) {
                self.push(i, k, HighlightKind::Register);
            } else if macro_call {
                self.push(i, k, HighlightKind::Macro);
            }
            return k;
        }
        let p = skip_ws(b, k);
        let (mut buf, mut buf2) = ([0u8; 24], [0u8; 24]);
        let lw = lower(tok, &mut buf);
        let nasm = d == Dialect::Nasm;
        let nasm_kw = nasm && (NASM_DIRECTIVES.contains(&lw) || NASM_DATA.contains(&lw));
        // NASM labels may omit the colon before data directives: `msg db 0`.
        let data_label = nasm
            && !nasm_kw
            && first_ident(&self.line[k..]).is_some_and(|(_, w)| NASM_DATA.contains(&lower(w, &mut buf2)));
        let kind = if next == Some(b':') || data_label {
            HighlightKind::Label
        } else if b.get(p) == Some(&b'=') && b.get(p + 1) != Some(&b'=') {
            HighlightKind::Constant
        } else if tok.starts_with('.') || nasm_kw {
            HighlightKind::Directive
        } else if macro_call {
            HighlightKind::Macro
        } else {
            HighlightKind::Instruction
        };
        self.push(i, k, kind);
        self.at_start = kind == HighlightKind::Label;
        k + usize::from(next == Some(b':'))
    }
}

/// Highlights one line. Returns sorted, non-overlapping `(start, end, kind)`
/// byte ranges and the state to pass to the next line.
pub fn highlight_line(
    line: &str,
    dialect: Dialect,
    state: LineState,
) -> (Vec<(usize, usize, HighlightKind)>, LineState) {
    let mut segs = Vec::new();
    let next = segments(line, dialect, state, &mut segs);
    let pre = preproc(line).filter(|_| !state.in_block_comment);
    let mut hl = Highlighter { line, d: dialect, at_start: true, out: Vec::new() };
    let b = line.as_bytes();
    for (a, e, seg) in segs {
        match seg {
            Seg::Comment => hl.push(a, e, HighlightKind::Comment),
            Seg::Str => hl.push(a, e, HighlightKind::String),
            Seg::Code => {
                let mut a = a;
                if let Some((h, we, word)) = pre.filter(|&(h, _, _)| a <= h && h < e) {
                    (a, hl.at_start) = (we.min(e), false);
                    hl.push(h, a, HighlightKind::Directive);
                    let p = skip_ws(b, a);
                    if word.starts_with("include") && p < e && b[p] == b'<' {
                        let close = b[p..e].iter().position(|&c| c == b'>');
                        a = close.map_or(e, |q| p + q + 1);
                        hl.push(p, a, HighlightKind::String);
                    }
                }
                hl.code(a, e);
            }
        }
    }
    (hl.out, next)
}

#[cfg(test)]
mod tests {
    use super::*;

    const X86: &str = "\t.text
\t.globl\tfoo
\t.type\tfoo, @function
foo:                            # entry
\tpushq\t%rbp
\tcall\tbar@PLT
\ttestl\t%eax, %eax
\tjne\t1f
\tcall\t*%rax
\tjmp\t.Ldone
1:\tmovl\t$1, %eax  # x
.Ldone:
\tpopq\t%rbp
\tret
\t.size\tfoo, .-foo

helper:
\tcall\tfoo
\tret
";

    const NASM: &str = "; hello world
bits 64
section .text
global start
%macro PROLOGUE 0
    push rbp
%endmacro
start:
    PROLOGUE
    call rax
    call helper
    jmp .loop
.loop:
    ret
helper:
    jmp short start
msg equ 42
%include \"defs.inc\"
";

    const A64: &str = "/* SPDX-License-Identifier: Apache-2.0 */
#include <linux/linkage.h>
#include \"asm/assembler.h\"

/*
 * Copy memory. # is not a comment here, @ neither
 */
SYM_FUNC_START(memcpy)
\tadrp\tx3, :got:sym
\tldr\tx3, [x3, #:got_lo12:sym]
\tcbnz\tx0, .Lloop
\tb.eq\t2f
\tbl\thelper
\tblr\tx0
.Lloop:
\tsubs\tx2, x2, #1\t// count
\tb.ne\t.Lloop
2:\tret
SYM_FUNC_END(memcpy)

SYM_FUNC_START_LOCAL(helper)
\tret
SYM_FUNC_END(helper)
";

    const ARM32: &str = "\t.syntax unified
\t.arm
\t.global\tadd_one
\t.type\tadd_one, %function
add_one:\t\t\t@ r0 = value
\tpush\t{r4, lr}
\tadd\tr0, r0, #1
\tcmp\tr0, #10
\tbeq\t.Lbig
\tbl\tclamp
\tpop\t{r4, pc}
\tbx\tlr
.Lbig:
\tmov\tr0, #0\t@ reset
\tbx\tlr
\t.size\tadd_one, .-add_one
";

    const RISCV: &str = "\t.globl\tstart
\t.type\tstart, @function
start:
\tli\ta0, 1\t# load
\tcall\tinit
\ttail\tfinish
\tjal\tra, f
\tjal\thelper2
\tjalr\tt0
\tbeqz\ta0, done
\tj\tstart
done:
\tlui\ta1, %hi(table)
\tret
\t.size\tstart, .-start
";

    const MACROS: &str = "#define STACK_SIZE 64
#define SAVE(r) \\
\tpush r
.macro pushall a, b
\\name\\():
.endm
\t.set\tFLAG, 1
LIMIT = 10
ENTRY(entry_point)
entry_point:
\tcall\tdo_work
END(entry_point)
SYM_FUNC_ALIAS(alias_point, entry_point)
\t.include \"macros.inc\"
";

    /// Symbols as `name Kind Visibility start-end@col`, comma-separated.
    fn syms(src: &str) -> String {
        let f = |s: &ExtractedSymbol| {
            let (k, v) = (s.kind, s.visibility);
            format!("{} {k:?} {v:?} {}-{}@{}", s.name, s.start_line, s.end_line, s.col)
        };
        scan(src).symbols.iter().map(f).collect::<Vec<_>>().join(", ")
    }

    /// Calls as `Kind callee line:col<enclosing` (-1 for none), comma-separated.
    fn edges(src: &str) -> String {
        let f = |c: &ExtractedCall| {
            let e = c.enclosing.map_or(-1, i64::from);
            format!("{:?} {} {}:{}<{e}", c.kind, c.callee, c.line, c.col)
        };
        scan(src).calls.iter().map(f).collect::<Vec<_>>().join(", ")
    }

    /// Highlights as `X(text)`, X being the kind's initial (`K` for Constant).
    fn hl(line: &str, d: Dialect) -> String {
        let (spans, _) = highlight_line(line, d, LineState::default());
        let f = |&(s, e, k): &(usize, usize, HighlightKind)| {
            let name = format!("{k:?}");
            let code = if k == HighlightKind::Constant { "K" } else { &name[..1] };
            format!("{code}({})", &line[s..e])
        };
        spans.iter().map(f).collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn detects_dialects() {
        use Dialect::*;
        let cases = [(X86, Gas), (NASM, Nasm), (A64, AArch64), (ARM32, Arm32), (RISCV, RiscV)];
        for (src, d) in cases {
            assert_eq!(detect_dialect(src), d);
        }
        assert_eq!(detect_dialect(""), Gas);
        assert!(is_ident_char('$') && is_ident_char('.') && !is_ident_char(':'));
    }

    #[test]
    fn x86_att_linux_style() {
        let want = "foo Function Public 3-14@0, .Ldone Label Private 11-11@0, \
            helper Label Private 16-16@0";
        assert_eq!(syms(X86), want);
        assert_eq!(edges(X86), "Call bar 5:6<0, Branch .Ldone 9:5<0, Call foo 17:6<0");
        let fx = scan(X86);
        let foo = &fx.symbols[0];
        assert_eq!((foo.signature.as_str(), foo.qualified_name.as_str()), ("foo:", "foo"));
        assert_eq!((foo.parent, foo.is_declaration, &foo.owner_type), (None, false, &None));
        assert!(fx.calls.iter().all(|c| c.qualifier.is_none()) && fx.imports.is_empty());
    }

    #[test]
    fn nasm_style() {
        let want = "PROLOGUE Macro Unknown 4-6@7, start Function Public 7-17@0, \
            .loop Label Private 12-12@0, helper Label Private 14-14@0, \
            msg Constant Private 16-16@0";
        assert_eq!(syms(NASM), want);
        let want = "Call helper 10:9<1, Branch .loop 11:8<1, Branch start 15:14<1";
        assert_eq!(edges(NASM), want);
        let import = &scan(NASM).imports[0];
        assert_eq!((import.raw_path.as_str(), import.system, import.line), ("defs.inc", false, 17));
    }

    #[test]
    fn aarch64_kernel_style() {
        let want = "memcpy Function Public 7-18@15, .Lloop Label Private 14-14@0, \
            helper Function Private 20-22@21";
        assert_eq!(syms(A64), want);
        let want = "Branch .Lloop 10:10<0, Call helper 12:4<0, Branch .Lloop 16:6<0";
        assert_eq!(edges(A64), want);
        let fx = scan(A64);
        assert_eq!(fx.symbols[0].signature, "SYM_FUNC_START(memcpy)");
        let imports: Vec<_> = fx.imports.iter().map(|i| (i.raw_path.as_str(), i.system)).collect();
        assert_eq!(imports, [("linux/linkage.h", true), ("asm/assembler.h", false)]);
        let lines: Vec<&str> = A64.lines().collect();
        assert_eq!(resolve_local_label(&lines, 11, "2f"), Some((17, 0)));
    }

    #[test]
    fn arm32_and_riscv() {
        let want = "add_one Function Public 4-15@0, .Lbig Label Private 12-12@0";
        assert_eq!(syms(ARM32), want);
        assert_eq!(edges(ARM32), "Branch .Lbig 8:5<0, Call clamp 9:4<0");
        assert_eq!(syms(RISCV), "start Function Public 2-14@0, done Label Private 11-11@0");
        let want = "Call init 4:6<0, Call finish 5:6<0, Call f 6:9<0, Call helper2 7:5<0, \
            Branch done 9:10<0, Branch start 10:3<0";
        assert_eq!(edges(RISCV), want);
    }

    #[test]
    fn macros_constants_aliases_and_duplicates() {
        let want = "STACK_SIZE Macro Unknown 0-0@8, SAVE Macro Unknown 1-2@8, \
            pushall Macro Unknown 3-5@7, FLAG Constant Private 6-6@6, \
            LIMIT Constant Private 7-7@0, entry_point Function Public 8-11@6, \
            alias_point Function Public 12-12@15";
        assert_eq!(syms(MACROS), want);
        assert_eq!(edges(MACROS), "Call do_work 10:6<5");
        assert_eq!(scan(MACROS).imports[0].raw_path, "macros.inc");
        let fallback = ".globl a\n.type a, @function\na:\n\tret\n\n.globl b\n.type b,%function\nb:\nret\n";
        assert_eq!(syms(fallback), "a Function Public 2-6@0, b Function Public 7-8@0");
    }

    #[test]
    fn macro_wrapped_labels_and_firmware_conventions() {
        // psm-style: declaration and label both wrapped in project macros.
        let psm = "#define GLOBL(fnname) .globl fnname\n#define FUNCTION(fnname) fnname\n\
            GLOBL(rust_psm_stack_pointer)\n.p2align 4\nFUNCTION(rust_psm_stack_pointer):\n\
            \tleaq 8(%rsp), %rax\n\tretq\n";
        let want = "GLOBL Macro Unknown 0-0@8, FUNCTION Macro Unknown 1-1@8, \
            rust_psm_stack_pointer Label Public 4-6@9";
        assert_eq!(syms(psm), want);
        // EDK2-style `ASM_GLOBAL ASM_PFX(name)` / `ASM_PFX(name):`.
        let edk2 = "  ASM_GLOBAL ASM_PFX(InternalMathRShiftU64)\nASM_PFX(InternalMathRShiftU64):\n\
            \tlsr x0, x0, x1\n\tb ASM_PFX(Helper)\n\tret\n";
        assert_eq!(syms(edk2), "InternalMathRShiftU64 Label Public 1-4@8");
        assert_eq!(edges(edk2), "Branch Helper 3:11<0");
        // Arm Trusted Firmware-A style `func` / `endfunc`.
        let tfa = "\t.globl\tplat_my_core_pos\nfunc plat_my_core_pos\n\tmrs\tx0, mpidr_el1\n\
            \tb\tplat_core_pos_by_mpidr\nendfunc plat_my_core_pos\n\nfunc local_helper\n\tret\nendfunc local_helper\n";
        let want = "plat_my_core_pos Function Public 1-4@5, local_helper Function Private 6-8@5";
        assert_eq!(syms(tfa), want);
        assert_eq!(edges(tfa), "Branch plat_core_pos_by_mpidr 3:3<0");
        // Wrapped names inside `.globl` lists are unwrapped too.
        let listed = ".globl ASM_PFX(a), b\nASM_PFX(a):\n\tret\nb:\n\tret\n";
        assert_eq!(syms(listed), "a Label Public 1-2@8, b Label Public 3-4@0");
    }

    #[test]
    fn branch_targets_strip_relocations_and_skip_indirect() {
        use Dialect::*;
        let found = [
            (Gas, "foo@PLT|foo@GOTPCREL(%rip)|foo+8"),
            (Arm32, "foo@plt|foo(PLT)"),
            (AArch64, ":lo12:foo|x0, :got:foo|#:lo12:foo"),
            (RiscV, "%hi(foo)|%lo(foo)|%pcrel_hi(foo)|ra, foo"),
            (Nasm, "short foo|near foo"),
        ];
        for (d, ops) in found.iter().flat_map(|(d, l)| l.split('|').map(move |o| (*d, o))) {
            assert_eq!(branch_target(ops, d).map(|(_, n)| n), Some("foo"), "{ops}");
        }
        assert_eq!(branch_target("x0, #:lo12:foo", AArch64), Some((11, "foo")));
        let none = [
            (Gas, "*%rax|*(%rax)|%rax|1f|.|0x1000|"),
            (Nasm, "rax|qword [rax]|[rel foo]|$"),
            (AArch64, "x0|2b|x1, 3f"),
            (Arm32, "lr|r3"),
            (RiscV, "t0|ra"),
        ];
        for (d, ops) in none.iter().flat_map(|(d, l)| l.split('|').map(move |o| (*d, o))) {
            assert_eq!(branch_target(ops, d), None, "{ops}");
        }
        let indirect = "\tblr x0\n\tbr x16\n\tcall *%rax\n\tjmp *(%rax)\n\tjalr t0\n\tjr ra\n";
        assert_eq!(edges(indirect), "");
        assert_eq!(edges("\tcall rax\n\tjmp qword [rbx]\nsection .text\n"), "");
        assert_eq!(edges("\tbx r3\n\tblx r2\n\tblxeq r1\n"), "");
    }

    #[test]
    fn resolves_numeric_local_labels() {
        let lines: Vec<&str> = X86.lines().collect();
        assert_eq!(resolve_local_label(&lines, 7, "1f"), Some((10, 0)));
        assert_eq!(resolve_local_label(&lines, 12, "1b"), Some((10, 0)));
        assert_eq!(resolve_local_label(&lines, 11, "1f"), None);
        for bad in [".Ldone", "3f", "é", "", "f", "1x"] {
            assert_eq!(resolve_local_label(&lines, 7, bad), None);
        }
        assert_eq!(resolve_local_label(&lines, 99, "1b"), None);
        let lines = ["foo: 1: nop; 1: nop", "  jmp 1b"];
        assert_eq!(resolve_local_label(&lines, 1, "1b"), Some((0, 13)));
        assert_eq!(resolve_local_label(&lines, 0, "1f"), Some((0, 5)));
    }

    #[test]
    fn highlights_tokens() {
        use Dialect::*;
        let cases = [
            ("\tmovl\t$1, %eax  # x", Gas, "I(movl) N($1) R(%eax) C(# x)"),
            ("foo:  call bar", Gas, "L(foo) I(call)"),
            ("1:\tjne\t1f", Gas, "L(1) I(jne) L(1f)"),
            ("#define FOO(x) (x + 0x10)", Gas, "D(#define) M(FOO) N(0x10)"),
            ("#include <linux/linkage.h>", AArch64, "D(#include) S(<linux/linkage.h>)"),
            ("\t.ascii \"a # b\"", Gas, "D(.ascii) S(\"a # b\")"),
            ("LIMIT = 10", Gas, "K(LIMIT) N(10)"),
            ("\tsubs\tx2, x2, #1\t// c", AArch64, "I(subs) R(x2) R(x2) N(#1) C(// c)"),
            ("\tld1\t{v0.16b}, [x1]", AArch64, "I(ld1) R(v0.16b) R(x1)"),
            ("SYM_FUNC_START(memcpy)", AArch64, "M(SYM_FUNC_START)"),
            ("add_one:\t@ r0 = value", Arm32, "L(add_one) C(@ r0 = value)"),
            ("\tadd\tr0, r0, #1", Arm32, "I(add) R(r0) R(r0) N(#1)"),
            ("\tlui\ta1, %hi(table)\t# x", RiscV, "I(lui) R(a1) C(# x)"),
            ("section .text", Nasm, "D(section)"),
            ("%macro PROLOGUE 0", Nasm, "D(%macro) N(0)"),
            ("    call rax ; go", Nasm, "I(call) R(rax) C(; go)"),
            ("msg db \"hi\", 0", Nasm, "L(msg) D(db) S(\"hi\") N(0)"),
            ("\tmovb\t$'#', %al", Gas, "I(movb) S('#') R(%al)"),
        ];
        for (line, d, want) in cases {
            assert_eq!(hl(line, d), want, "{line}");
        }
        let spans = highlight_line("\tjne\t1f", Gas, LineState::default()).0;
        assert_eq!(spans, [(1, 4, HighlightKind::Instruction), (5, 7, HighlightKind::Label)]);
    }

    #[test]
    fn block_comments_span_lines() {
        use HighlightKind::{Comment, Instruction, Register};
        let lines: Vec<&str> = A64.lines().collect();
        let (r, st) = highlight_line(lines[4], Dialect::AArch64, LineState::default());
        assert_eq!((r, st.in_block_comment), (vec![(0, 2, Comment)], true));
        let (r, st) = highlight_line(lines[5], Dialect::AArch64, st);
        assert_eq!((r, st.in_block_comment), (vec![(0, lines[5].len(), Comment)], true));
        let (r, st) = highlight_line(lines[6], Dialect::AArch64, st);
        assert_eq!((r, st.in_block_comment), (vec![(0, 3, Comment)], false));
        let open = LineState { in_block_comment: true };
        let (r, st) = highlight_line("x */ mov x0, x1", Dialect::AArch64, open);
        let want = [(0, 4, Comment), (5, 8, Instruction), (9, 11, Register), (13, 15, Register)];
        assert_eq!((r.as_slice(), st), (&want[..], LineState::default()));
        assert_eq!(edges("/* call nope\n bl nope */ bl yes\n"), "Call yes 1:15<-1");
    }

    /// Scans and highlights `text`, checking invariants that must hold for any input.
    fn check(text: &str, d: Dialect) {
        let fx = scan(text);
        let lines: Vec<&str> = text.lines().collect();
        for s in &fx.symbols {
            assert!(s.start_line <= s.end_line && (s.end_line as usize) < lines.len());
            assert!(lines[s.line as usize].is_char_boundary(s.col as usize));
            assert!(s.signature.len() <= MAX_SIGNATURE);
        }
        for c in &fx.calls {
            assert!(lines[c.line as usize].is_char_boundary(c.col as usize));
            assert!(c.enclosing.is_none_or(|e| (e as usize) < fx.symbols.len()));
        }
        let mut st = LineState::default();
        for line in &lines {
            let (spans, next) = highlight_line(line, d, st);
            for &(s, e, _) in &spans {
                assert!(s < e && line.is_char_boundary(s) && line.is_char_boundary(e), "{line:?}");
            }
            assert!(spans.windows(2).all(|w| w[0].1 <= w[1].0), "{line:?} {spans:?}");
            st = next;
        }
        for r in ["1f", "2b", "é", "", "f", "😀b", "1é", "0b"] {
            let _ = resolve_local_label(&lines, text.len() % 40, r);
        }
    }

    #[test]
    fn garbage_input_never_panics() {
        const PIECES: &str = "a x0 %rax # $ @ ; : /* */ // \" ' ` \\ ( ) , 1f 2b 1: é € 😀 call \
            bl jmp b.eq .globl .size .macro .endm .endfunc SYM_FUNC_START( END( \
            SYM_FUNC_ALIAS( #include #define %macro %endmacro equ = .L1 [ ] { } :lo12: %hi( @PLT \
            0x 9 \0 global proc endp < > short foo \r \t";
        let pieces: Vec<&str> = PIECES.split(' ').chain([" ", "\n", "\r\n"]).collect();
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as usize
        };
        use Dialect::*;
        for round in 0..500 {
            let len = next() % 300;
            let text: String = (0..len).map(|_| pieces[next() % pieces.len()]).collect();
            check(&text, [Gas, Arm32, AArch64, RiscV, Nasm][round % 5]);
        }
        let fx = scan(&format!("lbl: .ascii \"{}\"", "é".repeat(200)));
        assert!(fx.symbols[0].signature.len() <= MAX_SIGNATURE);
        assert_eq!(edges("foo:\r\n\tcall bar\r\n"), "Call bar 1:6<-1");
    }

    #[test]
    fn fifty_thousand_lines_is_fast() {
        let text = format!("{X86}{A64}").repeat(1200);
        // Best of two runs, to tolerate a busy machine.
        let run = || {
            let start = std::time::Instant::now();
            let fx = scan(&text);
            let (mut st, mut spans) = (LineState::default(), 0);
            for line in text.lines() {
                let (r, next) = highlight_line(line, Dialect::Gas, st);
                (spans, st) = (spans + r.len(), next);
            }
            assert!(fx.symbols.len() > 1000 && spans > 50_000);
            start.elapsed()
        };
        let elapsed = run().min(run());
        // Debug builds on busy machines and coverage instrumentation (`cargo llvm-cov`) are
        // several times slower; a quadratic slip is slower still.
        let limit_ms = if cfg!(coverage) {
            3_000
        } else if cfg!(debug_assertions) {
            1_500
        } else {
            500
        };
        assert!(elapsed.as_millis() < limit_ms, "took {elapsed:?}");
    }

    /// Many symbols on one long line: every symbol's signature is bounded, so memory and
    /// time stay linear (each used to keep a copy of the line).
    #[test]
    fn many_labels_on_one_long_line_stay_linear() {
        for text in [
            "a:".repeat(20_000),
            format!("{}{}", "x".repeat(50_000), ";a:".repeat(10_000)),
            format!("{}{}", " ".repeat(100_000), "a: ".repeat(20_000)),
        ] {
            let start = std::time::Instant::now();
            let fx = scan(&text);
            let elapsed = start.elapsed();
            let retained: usize = fx.symbols.iter().map(|s| s.signature.capacity()).sum();
            assert!(fx.symbols.len() >= 10_000, "{}", fx.symbols.len());
            assert!(retained <= fx.symbols.len() * MAX_SIGNATURE, "signatures retain {retained} bytes");
            assert!(fx.symbols.iter().all(|s| s.signature.len() <= MAX_SIGNATURE));
            assert!(elapsed.as_secs() < 5, "took {elapsed:?}");
        }
        assert_eq!(signature("  lbl:   .quad   1, 2"), "lbl: .quad 1, 2");
        assert_eq!(signature(&"\u{e9}".repeat(300)).len(), MAX_SIGNATURE);
    }

    #[test]
    fn asm_scan_bounds_symbol_count_and_memory() {
        let text = "a:".repeat(1_048_576); // 2 MiB
        let fx = scan(&text);
        let total_bytes: usize = fx.symbols.len() * std::mem::size_of::<ExtractedSymbol>()
            + fx.symbols.iter().map(|s| s.name.len() + s.qualified_name.len() + s.signature.len()).sum::<usize>();
        assert!(
            fx.symbols.len() <= MAX_FILE_SYMBOLS && total_bytes <= 32 * 1024 * 1024,
            "asm::scan emitted {} symbols consuming {} MiB from a 2 MiB file",
            fx.symbols.len(),
            total_bytes / (1024 * 1024)
        );
        let calls = "call a;".repeat(200_000);
        let fx_calls = scan(&calls);
        assert!(fx_calls.calls.len() <= MAX_FILE_CALLS, "uncapped asm calls: {}", fx_calls.calls.len());
    }
}
