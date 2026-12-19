use regex::Regex;

use super::{App, Level};
use crate::tui::markdown;
use crate::tui::view::{self, Cursor};

pub struct SearchState {
    pub pattern: String,
    pub re: Regex,
    pub forward: bool,
    pub rev: u64,
    /// `Some(width)` when `matches` are indexed over rendered Markdown rows at `width`;
    /// `None` when indexed over raw `SourceBuffer` lines.
    pub rendered_width: Option<usize>,
    /// Active match index in `matches` for rendered Markdown preview (where there is no
    /// character cursor on the rendered row).
    pub active_idx: Option<usize>,
    pub matches: Vec<(usize, usize, usize)>,
    pub show: bool,
}

impl App {
    // ----- in-file search --------------------------------------------------------------

    pub(super) fn set_search(&mut self, pattern: &str, forward: bool, literal_word: bool) {
        let src = if literal_word { format!(r"\b{}\b", regex::escape(pattern)) } else { pattern.to_string() };
        let smart =
            if !literal_word && !pattern.chars().any(|c| c.is_uppercase()) { format!("(?i){src}") } else { src };
        match Regex::new(&smart) {
            Ok(re) => {
                self.search = Some(SearchState {
                    pattern: pattern.to_string(),
                    re,
                    forward,
                    rev: 0,
                    rendered_width: None,
                    active_idx: None,
                    matches: Vec::new(),
                    show: true,
                });
                self.search_refresh();
                self.search_step(true, 1);
            }
            Err(e) => {
                self.toast(Level::Error, format!("invalid pattern: {}", e.to_string().lines().last().unwrap_or("")))
            }
        }
    }

    pub(crate) fn search_refresh(&mut self) {
        let Some(buf) = self.code.buf.clone() else { return };
        if self.is_markdown_preview() {
            let target_w = if self.code.md_cache.rev() == buf.rev && self.code.md_cache.width() >= 8 {
                self.code.md_cache.width()
            } else {
                self.code.cols.max(8)
            };
            let theme = self.theme.clone();
            let theme_gen = self.theme_gen;
            self.code.md_cache.update(&buf, target_w, theme_gen, &theme);
            let width = self.code.md_cache.width();
            let Some(s) = self.search.as_mut() else { return };
            if s.rev == buf.rev && s.rendered_width == Some(width) {
                return;
            }
            s.rev = buf.rev;
            s.rendered_width = Some(width);
            s.active_idx = None;
            s.matches.clear();
            for (row_idx, line) in self.code.md_cache.lines().iter().enumerate() {
                if s.matches.len() >= 100_000 {
                    break;
                }
                let plain = markdown::line_plain_text(line);
                for m in s.re.find_iter(&plain) {
                    if m.start() == m.end() {
                        continue;
                    }
                    s.matches.push((row_idx, m.start(), m.end()));
                    if s.matches.len() >= 100_000 {
                        break;
                    }
                }
            }
            return;
        }
        let Some(s) = self.search.as_mut() else { return };
        if s.rev == buf.rev && s.rendered_width.is_none() {
            return;
        }
        s.rev = buf.rev;
        s.rendered_width = None;
        s.active_idx = None;
        s.matches.clear();
        for m in s.re.find_iter(&buf.text).take(100_000) {
            if m.start() == m.end() {
                continue;
            }
            let line = buf.line_of_byte(m.start());
            let ls = buf.line_start(line);
            let le = buf.line_end(line);
            // A match can start on the line break (`\s+`, `\n`); keep the position on a
            // character so the cursor stays valid. Matches stay sorted by (line, col).
            let col = view::clamp(&buf, Cursor::new(line, m.start() - ls)).col;
            s.matches.push((line, col, (m.end().min(le) - ls).max(col)));
        }
    }

    pub(super) fn search_step(&mut self, same_dir: bool, n: usize) {
        self.search_refresh();
        if self.is_markdown_preview() {
            let rows = self.code.rows.max(1);
            let cur_row = self
                .code
                .md_pending_line
                .and_then(|l| self.code.md_cache.rendered_row_for_source(l))
                .unwrap_or(self.code.md_scroll);
            let (i, wrapped, total, row) = {
                let Some(s) = &mut self.search else {
                    return self.toast(Level::Info, "no previous search".into());
                };
                s.show = true;
                if s.matches.is_empty() {
                    let p = s.pattern.clone();
                    return self.toast(Level::Warn, format!("pattern not found: {p}"));
                }
                let forward = if same_dir { s.forward } else { !s.forward };
                let len = s.matches.len();
                let n = n.max(1);
                let (idx, wrapped) = if let Some(prev) = s.active_idx.filter(|&p| p < len) {
                    if forward {
                        let k = prev + n;
                        (k % len, k >= len)
                    } else {
                        let k = prev as isize - n.min(isize::MAX as usize) as isize;
                        (k.rem_euclid(len as isize) as usize, k < 0)
                    }
                } else if forward {
                    let first = s.matches.partition_point(|m| m.0 < cur_row);
                    let k = first + n - 1;
                    (k % len, k >= len)
                } else {
                    let before = s.matches.partition_point(|m| m.0 <= cur_row) as isize;
                    let k = before - n.min(isize::MAX as usize) as isize;
                    (k.rem_euclid(len as isize) as usize, k < 0)
                };
                s.active_idx = Some(idx);
                (idx, wrapped, len, s.matches[idx].0)
            };
            self.record_jump();
            self.code.md_pending_line = None;
            let max_scroll = self.code.md_cache.total_lines().saturating_sub(rows);
            self.code.md_scroll = row.saturating_sub(rows / 3).min(max_scroll);
            let src_line = self.code.md_cache.source_line_for_row(row);
            if let Some(buf) = self.code.buf.clone() {
                self.code.cur = view::clamp(&buf, Cursor::new(src_line, 0));
            }
            let forward = self.search.as_ref().is_some_and(|s| if same_dir { s.forward } else { !s.forward });
            let wrap =
                if wrapped { if forward { " — wrapped to top" } else { " — wrapped to bottom" } } else { "" };
            self.toast(Level::Info, format!("[{}/{total}]{wrap}", i + 1));
            return;
        }
        let Some(s) = &mut self.search else {
            return self.toast(Level::Info, "no previous search".into());
        };
        s.show = true;
        if s.matches.is_empty() {
            let p = s.pattern.clone();
            return self.toast(Level::Warn, format!("pattern not found: {p}"));
        }
        let forward = if same_dir { s.forward } else { !s.forward };
        let cur = (self.code.cur.line, self.code.cur.col);
        // The n-th match after (or before) the cursor, wrapping around, computed directly so
        // a large count (`99999n`) costs the same as a single step.
        let len = s.matches.len();
        let n = n.max(1);
        let (i, wrapped) = if forward {
            let first = s.matches.partition_point(|m| (m.0, m.1) <= cur);
            let k = first + n - 1;
            (k % len, k >= len)
        } else {
            let before = s.matches.partition_point(|m| (m.0, m.1) < cur) as isize;
            let k = before - n.min(isize::MAX as usize) as isize;
            (k.rem_euclid(len as isize) as usize, k < 0)
        };
        let (line, col, _) = s.matches[i];
        let total = len;
        self.record_jump();
        let buf = self.code.buf.clone();
        self.code.cur = match &buf {
            Some(b) => view::clamp(b, Cursor::new(line, col)),
            None => Cursor::new(line, col),
        };
        self.center_if_offscreen();
        let wrap = if wrapped { if forward { " — wrapped to top" } else { " — wrapped to bottom" } } else { "" };
        self.toast(Level::Info, format!("[{}/{total}]{wrap}", i + 1));
    }

    pub(super) fn search_word(&mut self, forward: bool) {
        let Some((buf, s, e)) = self.ident_under_cursor() else { return };
        let word = buf.line(self.code.cur.line)[s..e].to_string();
        if !forward {
            // Position at the word's start so `#` pressed mid-word jumps to the previous
            // occurrence rather than landing on the start of the current word.
            self.code.cur.col = s;
        }
        self.set_search(&word, forward, true);
    }

    /// Searches literally for the active single-line visual selection (clearing visual mode),
    /// falling back to the identifier under the cursor for multi-line or empty selections.
    pub(super) fn search_selection(&mut self) {
        let selected = match (self.code.buf.as_ref(), self.code.visual) {
            (Some(buf), Some((anchor, linewise))) => {
                let anchor = view::clamp(buf, anchor);
                let cur = view::clamp(buf, self.code.cur);
                let (a, b) = if anchor <= cur { (anchor, cur) } else { (cur, anchor) };
                if a.line == b.line {
                    let line = buf.line(a.line);
                    let (start, slice) = if linewise {
                        (Cursor::new(a.line, view::first_non_blank(buf, a.line)), line.trim())
                    } else {
                        let s = crate::text::clamp_to_boundary(line, a.col);
                        let bc = crate::text::clamp_to_boundary(line, b.col);
                        let e = (bc + line[bc..].chars().next().map(char::len_utf8).unwrap_or(0)).min(line.len());
                        (a, if s < e { &line[s..e] } else { "" })
                    };
                    let trimmed = crate::util::truncate_on_char_boundary(slice, 256);
                    (!trimmed.is_empty()).then(|| (start, trimmed.to_string()))
                } else {
                    None
                }
            }
            _ => None,
        };
        self.code.visual = None;
        self.drag = None;
        if let Some((start, text)) = selected {
            self.code.cur = start;
            let escaped = regex::escape(&text);
            self.set_search(&escaped, true, false);
        } else {
            self.search_word(true);
        }
    }

    /// 1-based index of the match under the cursor (or active preview match) and total, for the status bar.
    pub fn search_position(&self) -> Option<(usize, usize)> {
        let buf = self.code.buf.as_ref()?;
        let s = self.search.as_ref().filter(|s| s.show && s.rev == buf.rev)?;
        if self.is_markdown_preview() {
            if s.rendered_width.is_none() || s.matches.is_empty() {
                return None;
            }
            let i = s.active_idx.filter(|&idx| idx < s.matches.len())?;
            return Some((i + 1, s.matches.len()));
        }
        if s.rendered_width.is_some() {
            return None;
        }
        let cur = (self.code.cur.line, self.code.cur.col);
        let i = s.matches.binary_search_by_key(&cur, |m| (m.0, m.1)).ok()?;
        Some((i + 1, s.matches.len()))
    }
}
