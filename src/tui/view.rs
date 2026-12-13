//! Cursor motions over a read-only buffer (pure functions, unit-tested).

use crate::nav::buffer::SourceBuffer;
use crate::text::{CharClass, char_class, clamp_to_boundary};

/// Cursor position: 0-based line, byte column at a char boundary.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Cursor {
    pub line: usize,
    pub col: usize,
}

impl Cursor {
    pub fn new(line: usize, col: usize) -> Cursor {
        Cursor { line, col }
    }
}

/// Clamps a cursor to a valid Normal-mode position (on a character, not past the last).
pub fn clamp(buf: &SourceBuffer, c: Cursor) -> Cursor {
    let line = c.line.min(buf.line_count().saturating_sub(1));
    let text = buf.line(line);
    let col = clamp_to_boundary(text, c.col.min(last_char_start(text)));
    Cursor { line, col }
}

pub fn last_char_start(text: &str) -> usize {
    text.char_indices().next_back().map(|(i, _)| i).unwrap_or(0)
}

pub fn left(buf: &SourceBuffer, c: Cursor, n: usize) -> Cursor {
    let text = buf.line(c.line);
    let mut col = c.col;
    for _ in 0..n {
        match text[..col].chars().next_back() {
            Some(ch) => col -= ch.len_utf8(),
            None => break,
        }
    }
    Cursor { line: c.line, col }
}

pub fn right(buf: &SourceBuffer, c: Cursor, n: usize) -> Cursor {
    let text = buf.line(c.line);
    let last = last_char_start(text);
    let mut col = c.col;
    for _ in 0..n {
        if col >= last {
            break;
        }
        col += text[col..].chars().next().map(char::len_utf8).unwrap_or(0);
    }
    Cursor { line: c.line, col }
}

/// Moves `delta` lines keeping the display column `want_x` where possible.
pub fn vertical(buf: &SourceBuffer, c: Cursor, delta: isize, want_x: usize, tab: usize) -> Cursor {
    let max = buf.line_count().saturating_sub(1) as isize;
    let line = (c.line as isize + delta).clamp(0, max) as usize;
    let text = buf.line(line);
    let col = buf.byte_at_display_col(line, want_x, tab).min(last_char_start(text));
    Cursor { line, col: clamp_to_boundary(text, col) }
}

pub fn first_non_blank(buf: &SourceBuffer, line: usize) -> usize {
    let text = buf.line(line);
    text.char_indices().find(|(_, c)| !c.is_whitespace()).map(|(i, _)| i).unwrap_or(0)
}

pub fn line_end(buf: &SourceBuffer, line: usize) -> usize {
    last_char_start(buf.line(line))
}

/// Character iterator over the whole buffer from a cursor, crossing line boundaries
/// (each line end yields a `'\n'`).
fn chars_from(buf: &SourceBuffer, c: Cursor) -> impl Iterator<Item = (Cursor, char)> + '_ {
    (c.line..buf.line_count()).flat_map(move |l| {
        let text = buf.line(l);
        let start = if l == c.line { c.col.min(text.len()) } else { 0 };
        text[start..]
            .char_indices()
            .map(move |(i, ch)| (Cursor::new(l, start + i), ch))
            .chain(std::iter::once((Cursor::new(l, text.len()), '\n')))
    })
}

fn chars_before(buf: &SourceBuffer, c: Cursor) -> impl Iterator<Item = (Cursor, char)> + '_ {
    (0..=c.line.min(buf.line_count().saturating_sub(1))).rev().flat_map(move |l| {
        let text = buf.line(l);
        let end = if l == c.line { c.col.min(text.len()) } else { text.len() };
        let newline = (l != c.line).then_some((Cursor::new(l, text.len()), '\n'));
        newline.into_iter().chain(text[..end].char_indices().rev().map(move |(i, ch)| (Cursor::new(l, i), ch)))
    })
}

fn class(ch: char, big: bool) -> CharClass {
    if ch == '\n' { CharClass::Space } else { char_class(ch, big) }
}

pub fn word_fwd(buf: &SourceBuffer, c: Cursor, big: bool) -> Cursor {
    let mut it = chars_from(buf, c).peekable();
    let Some((_, first)) = it.next() else { return c };
    let start_class = class(first, big);
    let mut crossed_newline = first == '\n';
    for (pos, ch) in it {
        let k = class(ch, big);
        if ch == '\n' {
            crossed_newline = true;
            if buf.line(pos.line).is_empty() && pos != c {
                return Cursor::new(pos.line, 0);
            }
            continue;
        }
        if k != CharClass::Space && (k != start_class || crossed_newline) {
            return pos;
        }
        if k == CharClass::Space {
            crossed_newline = true;
        }
    }
    clamp(buf, Cursor::new(usize::MAX, usize::MAX))
}

pub fn word_back(buf: &SourceBuffer, c: Cursor, big: bool) -> Cursor {
    let mut target: Option<(Cursor, CharClass)> = None;
    for (pos, ch) in chars_before(buf, c) {
        let k = class(ch, big);
        match target {
            None if k == CharClass::Space => continue,
            None => target = Some((pos, k)),
            Some((_, tk)) if k == tk => target = Some((pos, k)),
            Some(_) => break,
        }
    }
    target.map(|(p, _)| p).unwrap_or(Cursor::new(0, 0))
}

pub fn word_end(buf: &SourceBuffer, c: Cursor, big: bool) -> Cursor {
    let mut it = chars_from(buf, c).skip(1).peekable();
    while let Some((pos, ch)) = it.next() {
        let k = class(ch, big);
        if k == CharClass::Space {
            continue;
        }
        match it.peek() {
            Some(&(_, next)) if class(next, big) == k => continue,
            _ => return pos,
        }
    }
    c
}

/// Matching bracket for the bracket at or after the cursor on its line.
pub fn match_bracket(buf: &SourceBuffer, c: Cursor) -> Option<Cursor> {
    let text = buf.line(c.line);
    let (off, open) = text[c.col.min(text.len())..].char_indices().find(|(_, ch)| "()[]{}".contains(*ch))?;
    let start = Cursor::new(c.line, c.col + off);
    let (pair, forward) = match open {
        '(' => (')', true),
        '[' => (']', true),
        '{' => ('}', true),
        ')' => ('(', false),
        ']' => ('[', false),
        '}' => ('{', false),
        _ => return None,
    };
    let mut depth = 0usize;
    if forward {
        for (pos, ch) in chars_from(buf, start).take(2_000_000) {
            if ch == open {
                depth += 1;
            } else if ch == pair {
                depth -= 1;
                if depth == 0 {
                    return Some(pos);
                }
            }
        }
    } else {
        let after = Cursor::new(start.line, start.col + open.len_utf8());
        for (pos, ch) in chars_before(buf, after).take(2_000_000) {
            if ch == open {
                depth += 1;
            } else if ch == pair {
                depth -= 1;
                if depth == 0 {
                    return Some(pos);
                }
            }
        }
    }
    None
}

/// Next (or previous) blank line, Vim's `}` / `{`.
pub fn paragraph(buf: &SourceBuffer, line: usize, forward: bool) -> usize {
    let blank = |l: usize| buf.line(l).trim().is_empty();
    let last = buf.line_count().saturating_sub(1);
    let mut l = line;
    if forward {
        while l < last && blank(l) {
            l += 1;
        }
        while l < last && !blank(l) {
            l += 1;
        }
    } else {
        while l > 0 && blank(l) {
            l -= 1;
        }
        while l > 0 && !blank(l) {
            l -= 1;
        }
    }
    l
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::LanguageId;
    use crate::nav::buffer::DiskStamp;
    use std::path::Path;

    fn buf(t: &str) -> SourceBuffer {
        SourceBuffer::from_bytes(
            Path::new("t"),
            LanguageId::PlainText,
            t.as_bytes(),
            DiskStamp { mtime_ns: 0, size: 0 },
        )
    }

    #[test]
    fn horizontal_and_vertical() {
        let b = buf("héllo\n\tx\n\nlonger line");
        let c = right(&b, Cursor::new(0, 0), 2);
        assert_eq!(c, Cursor::new(0, 3));
        assert_eq!(right(&b, c, 99), Cursor::new(0, 5));
        assert_eq!(left(&b, c, 1), Cursor::new(0, 1));
        let v = vertical(&b, Cursor::new(0, 0), 1, 5, 4);
        assert_eq!(v, Cursor::new(1, 1)); // display col 5 is past the tab -> 'x'
        assert_eq!(vertical(&b, Cursor::new(0, 0), 2, 3, 4), Cursor::new(2, 0));
        assert_eq!(vertical(&b, Cursor::new(0, 0), 99, 3, 4).line, 3);
        assert_eq!(clamp(&b, Cursor::new(99, 99)), Cursor::new(3, 10));
    }

    #[test]
    fn word_motions_cross_lines() {
        let b = buf("foo.bar baz\n\n  qux");
        let c = Cursor::new(0, 0);
        assert_eq!(word_fwd(&b, c, false), Cursor::new(0, 3));
        assert_eq!(word_fwd(&b, c, true), Cursor::new(0, 8));
        assert_eq!(word_fwd(&b, Cursor::new(0, 8), false), Cursor::new(1, 0));
        assert_eq!(word_fwd(&b, Cursor::new(1, 0), false), Cursor::new(2, 2));
        assert_eq!(word_back(&b, Cursor::new(2, 2), false), Cursor::new(0, 8));
        assert_eq!(word_back(&b, Cursor::new(0, 8), true), Cursor::new(0, 0));
        assert_eq!(word_end(&b, c, false), Cursor::new(0, 2));
        assert_eq!(word_end(&b, Cursor::new(0, 2), false), Cursor::new(0, 3));
        assert_eq!(word_end(&b, c, true), Cursor::new(0, 6));
    }

    #[test]
    fn brackets_and_paragraphs() {
        let b = buf("f(a, [b]) {\n  x;\n}\n\nnext");
        assert_eq!(match_bracket(&b, Cursor::new(0, 0)), Some(Cursor::new(0, 8)));
        assert_eq!(match_bracket(&b, Cursor::new(0, 8)), Some(Cursor::new(0, 1)));
        assert_eq!(match_bracket(&b, Cursor::new(0, 10)), Some(Cursor::new(2, 0)));
        assert_eq!(match_bracket(&b, Cursor::new(2, 0)), Some(Cursor::new(0, 10)));
        assert_eq!(paragraph(&b, 0, true), 3);
        assert_eq!(paragraph(&b, 4, false), 3);
        assert_eq!(first_non_blank(&b, 1), 2);
        assert_eq!(line_end(&b, 0), 10);
    }
}
