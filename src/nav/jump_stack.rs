//! Jump history (Ctrl-o / Ctrl-i) and named bookmarks.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// A position in a file. `line`/`col` are 0-based; `col` is a byte offset.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Location {
    pub path: PathBuf,
    pub line: usize,
    pub col: usize,
    #[serde(default)]
    pub top: usize,
}

impl Location {
    fn near(&self, other: &Location) -> bool {
        self.path == other.path && self.line.abs_diff(other.line) <= 3
    }
}

/// Browser-style history: `push` records the position before a jump.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct JumpStack {
    entries: Vec<Location>,
    /// Index of the entry being visited, or `entries.len()` at the live head.
    idx: usize,
}

const CAPACITY: usize = 256;

impl JumpStack {
    pub fn push(&mut self, loc: Location) {
        self.entries.truncate(self.idx);
        if self.entries.last().is_some_and(|l| l.near(&loc)) {
            *self.entries.last_mut().unwrap() = loc;
        } else {
            self.entries.push(loc);
        }
        if self.entries.len() > CAPACITY {
            self.entries.remove(0);
        }
        self.idx = self.entries.len();
    }

    pub fn back(&mut self, current: Location) -> Option<Location> {
        if self.idx >= self.entries.len() {
            if !self.entries.last().is_some_and(|l| l.near(&current)) {
                self.entries.push(current);
            }
            self.idx = self.entries.len() - 1;
        }
        if self.idx == 0 {
            return None;
        }
        self.idx -= 1;
        Some(self.entries[self.idx].clone())
    }

    pub fn forward(&mut self) -> Option<Location> {
        if self.idx + 1 >= self.entries.len() {
            return None;
        }
        self.idx += 1;
        Some(self.entries[self.idx].clone())
    }

    /// (positions behind, positions ahead) for the `[←N | →M]` indicator.
    pub fn depth(&self) -> (usize, usize) {
        if self.idx >= self.entries.len() {
            (self.entries.len(), 0)
        } else {
            (self.idx, self.entries.len() - self.idx - 1)
        }
    }

    pub fn entries(&self) -> &[Location] {
        &self.entries
    }

    /// Restores a saved stack, clamping the index.
    pub fn restore(entries: Vec<Location>, idx: usize) -> JumpStack {
        let idx = idx.min(entries.len());
        JumpStack { entries, idx }
    }

    pub fn index(&self) -> usize {
        self.idx
    }
}

/// Named cross-file bookmarks (`m<a-z>` / `'<a-z>`).
pub type Bookmarks = BTreeMap<char, Location>;

#[cfg(test)]
mod tests {
    use super::*;

    fn loc(line: usize) -> Location {
        Location { path: PathBuf::from("a.c"), line, col: 0, top: 0 }
    }

    #[test]
    fn back_and_forward_round_trip() {
        let mut j = JumpStack::default();
        j.push(loc(10));
        j.push(loc(50));
        assert_eq!(j.depth(), (2, 0));
        assert_eq!(j.back(loc(100)).unwrap().line, 50);
        assert_eq!(j.back(loc(50)).unwrap().line, 10);
        assert!(j.back(loc(10)).is_none());
        assert_eq!(j.forward().unwrap().line, 50);
        assert_eq!(j.forward().unwrap().line, 100);
        assert!(j.forward().is_none());
    }

    #[test]
    fn push_truncates_forward_history_and_dedupes() {
        let mut j = JumpStack::default();
        j.push(loc(10));
        j.push(loc(50));
        j.back(loc(90));
        j.push(loc(52)); // near 50 -> replaces, and forward history is dropped
        assert_eq!(j.entries().len(), 2);
        assert_eq!(j.depth(), (2, 0));
        assert!(j.forward().is_none());
    }

    #[test]
    fn capacity_is_bounded() {
        let mut j = JumpStack::default();
        for i in 0..400 {
            j.push(loc(i * 10));
        }
        assert_eq!(j.entries().len(), CAPACITY);
    }
}
