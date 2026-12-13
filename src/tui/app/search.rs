use regex::Regex;

use super::{App, Level};
use crate::tui::view::{self, Cursor};

pub struct SearchState {
    pub pattern: String,
    pub re: Regex,
    pub forward: bool,
    pub rev: u64,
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

    pub(super) fn search_refresh(&mut self) {
        let (Some(buf), Some(s)) = (self.code.buf.clone(), self.search.as_mut()) else { return };
        if s.rev == buf.rev {
            return;
        }
        s.rev = buf.rev;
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

    /// 1-based index of the match under the cursor and total, for the status bar.
    pub fn search_position(&self) -> Option<(usize, usize)> {
        let buf = self.code.buf.as_ref()?;
        let s = self.search.as_ref().filter(|s| s.show && s.rev == buf.rev)?;
        let cur = (self.code.cur.line, self.code.cur.col);
        let i = s.matches.binary_search_by_key(&cur, |m| (m.0, m.1)).ok()?;
        Some((i + 1, s.matches.len()))
    }
}
