//! Per-workspace session state: last file, cursor, bookmarks, and jump history.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::state_dir;
use crate::nav::jump_stack::{Bookmarks, JumpStack, Location};
use crate::util::{fnv1a64_hex, write_private_atomic};

const VERSION: u32 = 1;
pub const MAX_PINNED_ENTRIES: usize = 64;
const MAX_PIN_NAME_BYTES: usize = 256;

/// A manually pinned entry point saved per workspace.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PinnedEntry {
    pub rel_path: String,
    #[serde(default)]
    pub line: usize,
    #[serde(default)]
    pub col: usize,
    pub name: String,
    #[serde(default)]
    pub qualified_name: String,
}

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
    #[serde(default)]
    pub pinned_entries: Vec<PinnedEntry>,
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
        let canon_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let mut seen_pins = std::collections::HashSet::new();
        let mut valid_pins = Vec::new();
        for mut pin in s.pinned_entries {
            if valid_pins.len() >= MAX_PINNED_ENTRIES {
                break;
            }
            pin.name = pin.name.trim().to_string();
            pin.qualified_name = pin.qualified_name.trim().to_string();
            if pin.name.is_empty() || pin.name.len() > MAX_PIN_NAME_BYTES {
                continue;
            }
            if pin.qualified_name.len() > MAX_PIN_NAME_BYTES {
                pin.qualified_name.clear();
            }
            if !is_confined_relative_file(&pin.rel_path, root, &canon_root) {
                continue;
            }
            let norm_path = pin.rel_path.replace('\\', "/");
            pin.rel_path = norm_path;
            let key = (pin.rel_path.clone(), pin.line, pin.name.clone(), pin.qualified_name.clone());
            if seen_pins.insert(key) {
                valid_pins.push(pin);
            }
        }
        s.pinned_entries = valid_pins;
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
            pinned_entries: self.pinned_entries.iter().take(MAX_PINNED_ENTRIES).cloned().collect(),
        };
        let json = serde_json::to_vec_pretty(&out).map_err(std::io::Error::other)?;
        write_private_atomic(path, &json)
    }

    pub fn jump_stack(&self) -> JumpStack {
        JumpStack::restore(self.jumps.clone(), self.jump_idx)
    }
}

fn is_confined_relative_file(rel: &str, root: &Path, canon_root: &Path) -> bool {
    if rel.is_empty() {
        return false;
    }
    let p = Path::new(rel);
    if p.is_absolute() {
        return false;
    }
    for comp in p.components() {
        if !matches!(comp, std::path::Component::Normal(_)) {
            return false;
        }
    }
    let joined = root.join(p);
    let Ok(canon) = joined.canonicalize() else {
        return false;
    };
    canon.starts_with(canon_root) && canon.is_file()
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

    #[test]
    fn pinned_entries_round_trip_validate_and_load_old_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.c"), "int main(void) { return 0; }\n").unwrap();
        let outside = dir.path().join("outside.c");
        std::fs::write(&outside, "int evil(void) { return 0; }\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, root.join("src/escape.c")).unwrap();

        let root = root.canonicalize().unwrap();
        let path = Session::path_in(&dir.path().join("state"), &root);

        // Old version-1 session without `pinned_entries` still loads cleanly.
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"{"version":1,"last":null,"bookmarks":{},"jumps":[],"jump_idx":0}"#).unwrap();
        let old = Session::load(&path, &root);
        assert!(old.pinned_entries.is_empty());

        let mut s = Session { version: VERSION, ..Default::default() };
        s.pinned_entries.push(PinnedEntry {
            rel_path: "src/main.c".into(),
            line: 0,
            col: 4,
            name: "main".into(),
            qualified_name: "main".into(),
        });
        // Invalid pins: absolute, parent traversal, missing file, empty name, symlink escape.
        s.pinned_entries.push(PinnedEntry {
            rel_path: "/etc/passwd".into(),
            line: 0,
            col: 0,
            name: "bad_abs".into(),
            qualified_name: String::new(),
        });
        s.pinned_entries.push(PinnedEntry {
            rel_path: "../outside.c".into(),
            line: 0,
            col: 0,
            name: "bad_dotdot".into(),
            qualified_name: String::new(),
        });
        s.pinned_entries.push(PinnedEntry {
            rel_path: "src/missing.c".into(),
            line: 0,
            col: 0,
            name: "gone".into(),
            qualified_name: String::new(),
        });
        s.pinned_entries.push(PinnedEntry {
            rel_path: "src/main.c".into(),
            line: 0,
            col: 0,
            name: "   ".into(),
            qualified_name: String::new(),
        });
        #[cfg(unix)]
        s.pinned_entries.push(PinnedEntry {
            rel_path: "src/escape.c".into(),
            line: 0,
            col: 0,
            name: "evil".into(),
            qualified_name: String::new(),
        });
        s.save(&path, &root).unwrap();

        let loaded = Session::load(&path, &root);
        assert_eq!(loaded.pinned_entries.len(), 1);
        assert_eq!(loaded.pinned_entries[0].rel_path, "src/main.c");
        assert_eq!(loaded.pinned_entries[0].name, "main");
    }
}
