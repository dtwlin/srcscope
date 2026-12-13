//! Per-workspace session state: last file, cursor, bookmarks, and jump history.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::state_dir;
use crate::nav::jump_stack::{Bookmarks, JumpStack, Location};
use crate::util::{fnv1a64_hex, write_private_atomic};

const VERSION: u32 = 1;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Session {
    #[serde(default)]
    pub version: u32,
    pub last: Option<Location>,
    #[serde(default)]
    pub bookmarks: Bookmarks,
    #[serde(default)]
    pub jumps: Vec<Location>,
    #[serde(default)]
    pub jump_idx: usize,
}

impl Session {
    /// Session file for `root`, or `None` without a state directory (no `$HOME`).
    pub fn path_for(root: &Path) -> Option<PathBuf> {
        Some(Self::path_in(&state_dir()?, root))
    }

    fn path_in(state: &Path, root: &Path) -> PathBuf {
        state.join("sessions").join(format!("{}.json", fnv1a64_hex(root.as_os_str().as_encoded_bytes())))
    }

    /// Loads the session for `root`, dropping entries whose files no longer exist.
    pub fn load(path: &Path, root: &Path) -> Session {
        let Ok(text) = std::fs::read_to_string(path) else { return Session::default() };
        let Ok(mut s) = serde_json::from_str::<Session>(&text) else { return Session::default() };
        if s.version != VERSION {
            return Session::default();
        }
        let fix = |l: &mut Location| {
            if l.path.is_relative() {
                l.path = root.join(&l.path);
            }
            l.path.is_file()
        };
        s.last = s.last.take().and_then(|mut l| fix(&mut l).then_some(l));
        s.bookmarks.retain(|k, l| k.is_ascii_lowercase() && fix(l));
        let before = s.jumps.len();
        s.jumps.retain_mut(|l| fix(l));
        if s.jumps.len() != before {
            s.jump_idx = s.jumps.len();
        }
        s
    }

    pub fn save(&self, path: &Path, root: &Path) -> std::io::Result<()> {
        let rel = |l: &Location| {
            let mut l = l.clone();
            if let Ok(r) = l.path.strip_prefix(root) {
                l.path = r.to_path_buf();
            }
            l
        };
        let out = Session {
            version: VERSION,
            last: self.last.as_ref().map(rel),
            bookmarks: self.bookmarks.iter().map(|(k, v)| (*k, rel(v))).collect(),
            jumps: self.jumps.iter().map(rel).collect(),
            jump_idx: self.jump_idx,
        };
        let json = serde_json::to_vec_pretty(&out).map_err(std::io::Error::other)?;
        write_private_atomic(path, &json)
    }

    pub fn jump_stack(&self) -> JumpStack {
        JumpStack::restore(self.jumps.clone(), self.jump_idx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_with_relative_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join("a.c"), "x\n").unwrap();
        let loc = |line| Location { path: root.join("a.c"), line, col: 2, top: 0 };
        let mut s = Session { version: VERSION, last: Some(loc(7)), ..Default::default() };
        s.bookmarks.insert('a', loc(3));
        s.bookmarks.insert('b', Location { path: root.join("gone.c"), line: 1, col: 0, top: 0 });
        s.jumps = vec![loc(1), loc(20)];
        s.jump_idx = 2;
        let path = Session::path_in(&root.join("state"), &root);
        s.save(&path, &root).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains(root.to_str().unwrap()), "paths should be stored relative");
        let back = Session::load(&path, &root);
        assert_eq!(back.last.as_ref().unwrap().line, 7);
        assert_eq!(back.bookmarks.len(), 1);
        assert_eq!(back.jump_stack().depth(), (2, 0));
    }

    #[test]
    fn ignores_corrupt_files() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.json");
        std::fs::write(&p, "{not json").unwrap();
        assert!(Session::load(&p, dir.path()).last.is_none());
    }
}
