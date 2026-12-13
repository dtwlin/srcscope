//! Text helpers shared by the model and the UI: display widths, sanitization of
//! untrusted text for the terminal, and identifier/word classification.
//!
//! Every character that reaches the terminal goes through [`cells`] and [`special`],
//! so cursor math and rendering always agree.

use unicode_width::UnicodeWidthChar;

use crate::model::LanguageId;

/// Replacement text for characters that must not reach the terminal verbatim:
/// C0/C1 controls (including ESC), DEL, Unicode bidirectional overrides, and
/// zero-width characters. Returns `None` for ordinary characters and tabs.
pub fn special(c: char) -> Option<String> {
    let cp = c as u32;
    match c {
        '\t' => None,
        '\u{0}'..='\u{1f}' => Some(format!("^{}", char::from_u32(cp + 64).unwrap_or('?'))),
        '\u{7f}' => Some("^?".to_string()),
        '\u{80}'..='\u{9f}' => Some(format!("<{cp:02X}>")),
        _ if is_suspicious(c) => Some(format!("<U+{cp:04X}>")),
        _ => match c.width() {
            Some(_) => None,
            None => Some(format!("<U+{cp:04X}>")),
        },
    }
}

/// Bidirectional controls and invisible characters that can disguise code.
pub fn is_suspicious(c: char) -> bool {
    matches!(
        c,
        '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}'
            | '\u{061c}'
            | '\u{feff}'
    )
}

/// Terminal cells used to display `c` when it starts at display column `col`.
pub fn cells(c: char, col: usize, tab_width: usize) -> usize {
    if (' '..='~').contains(&c) {
        return 1;
    }
    if c == '\t' {
        let tw = tab_width.max(1);
        return tw - (col % tw);
    }
    match special(c) {
        Some(s) => s.len(),
        None => c.width().unwrap_or(0),
    }
}

/// Display column of byte offset `byte_col` within `line`.
pub fn display_col(line: &str, byte_col: usize, tab_width: usize) -> usize {
    let mut col = 0;
    for (i, c) in line.char_indices() {
        if i >= byte_col {
            break;
        }
        col += cells(c, col, tab_width);
    }
    col
}

/// Byte offset of the character covering display column `target` (clamped to the line end).
pub fn byte_at_display_col(line: &str, target: usize, tab_width: usize) -> usize {
    let mut col = 0;
    for (i, c) in line.char_indices() {
        let w = cells(c, col, tab_width);
        if col + w > target {
            return i;
        }
        col += w;
    }
    line.len()
}

/// Total display width of a line.
pub fn line_width(line: &str, tab_width: usize) -> usize {
    display_col(line, line.len(), tab_width)
}

/// Byte range `[first, last)` of the characters of `line` that are at least partly
/// visible in display columns `[left, left + width)`, plus the display column at `first`.
pub fn visible_bytes(line: &str, left: usize, width: usize, tab_width: usize) -> (usize, usize, usize) {
    let mut col = 0usize;
    let mut first = line.len();
    for (b, c) in line.char_indices() {
        let w = cells(c, col, tab_width);
        if col + w > left {
            first = b;
            break;
        }
        col += w;
    }
    let right = left.saturating_add(width);
    let (start_col, mut x, mut last) = (col, col, first);
    for (b, c) in line[first..].char_indices() {
        if x >= right {
            break;
        }
        x += cells(c, x, tab_width);
        last = first + b + c.len_utf8();
    }
    (first, last, start_col)
}

/// Clamps `byte_col` down to the nearest char boundary within `line`.
pub fn clamp_to_boundary(line: &str, byte_col: usize) -> usize {
    let mut b = byte_col.min(line.len());
    while b > 0 && !line.is_char_boundary(b) {
        b -= 1;
    }
    b
}

/// 1-based character column for editors and the status bar.
pub fn char_col_1based(line: &str, byte_col: usize) -> usize {
    line[..clamp_to_boundary(line, byte_col)].chars().count() + 1
}

/// Makes arbitrary text safe for single-line display (paths, signatures, messages).
pub fn sanitize_inline(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\t' | '\n' | '\r' => out.push(' '),
            _ => match special(c) {
                Some(rep) => out.push_str(&rep),
                None => out.push(c),
            },
        }
    }
    out
}

/// Character class used by word motions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CharClass {
    Space,
    Word,
    Punct,
}

pub fn char_class(c: char, big: bool) -> CharClass {
    if c.is_whitespace() {
        CharClass::Space
    } else if big || c.is_alphanumeric() || c == '_' {
        CharClass::Word
    } else {
        CharClass::Punct
    }
}

/// Identifier characters for a language (assembly labels may contain `.` and `$`).
pub fn is_ident_char(lang: LanguageId, c: char) -> bool {
    c.is_alphanumeric() || c == '_' || (lang == LanguageId::Assembly && (c == '.' || c == '$'))
}

/// Maximum forward scan when searching for an identifier after the cursor.
const MAX_IDENT_LOOKAHEAD: usize = 4096;
/// Maximum identifier length returned by [`ident_at`].
const MAX_IDENT_BYTES: usize = 512;

/// Identifier under or immediately after `byte_col`, with its byte range.
pub fn ident_at(line: &str, byte_col: usize, lang: LanguageId) -> Option<(usize, usize)> {
    let col = clamp_to_boundary(line, byte_col);
    let is_id = |c: char| is_ident_char(lang, c);
    // Start from the cursor; if it is not on an identifier, look forward briefly on the line.
    let mut start = col;
    let on_ident = line[col..].chars().next().is_some_and(is_id);
    if !on_ident {
        let look_end = clamp_to_boundary(line, col.saturating_add(MAX_IDENT_LOOKAHEAD));
        let (off, _) = line[col..look_end].char_indices().find(|&(_, c)| is_id(c))?;
        start = col + off;
    }
    while let Some(c) = line[..start].chars().next_back() {
        if !is_id(c) {
            break;
        }
        start -= c.len_utf8();
        if col.saturating_sub(start) > MAX_IDENT_BYTES {
            return None;
        }
    }
    let mut end = start;
    for c in line[start..].chars() {
        if !is_id(c) {
            break;
        }
        end += c.len_utf8();
        if end - start > MAX_IDENT_BYTES {
            return None;
        }
    }
    let word = &line[start..end];
    if word.is_empty() || word.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some((start, end))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widths_handle_tabs_wide_and_controls() {
        assert_eq!(cells('\t', 0, 4), 4);
        assert_eq!(cells('\t', 3, 4), 1);
        assert_eq!(cells('漢', 0, 4), 2);
        assert_eq!(cells('\u{1b}', 0, 4), 2); // ^[
        assert_eq!(cells('\u{202e}', 0, 4), 8); // <U+202E>
        let line = "\tab漢c";
        assert_eq!(display_col(line, 1, 4), 4);
        assert_eq!(display_col(line, line.len(), 4), 9);
        assert_eq!(byte_at_display_col(line, 6, 4), 3); // inside 漢
        assert_eq!(byte_at_display_col(line, 100, 4), line.len());
    }

    #[test]
    fn sanitizes_escape_sequences() {
        let s = sanitize_inline("a\u{1b}[31mb\u{202e}c\td");
        assert!(!s.contains('\u{1b}'));
        assert!(!s.contains('\u{202e}'));
        assert_eq!(s, "a^[[31mb<U+202E>c d");
    }

    #[test]
    fn finds_identifiers() {
        let l = "  foo_bar(baz);";
        assert_eq!(ident_at(l, 4, LanguageId::C), Some((2, 9)));
        assert_eq!(ident_at(l, 0, LanguageId::C), Some((2, 9)));
        assert_eq!(ident_at(l, 9, LanguageId::C), Some((10, 13)));
        assert_eq!(ident_at("x = 42", 4, LanguageId::C), None);
        assert_eq!(ident_at("bl .Lloop", 4, LanguageId::Assembly), Some((3, 9)));
        assert_eq!(char_col_1based("héllo", 3), 3);
    }
}
