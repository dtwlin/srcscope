//! Per-repository remote AI transmission consent (`$XDG_STATE_HOME/srcscope/ai_consent.json`).
//!
//! Mirrors [`crate::trust::TrustStore`]: fail-closed on missing/corrupt files, canonicalized
//! workspace roots, atomic `0o600` writes, plus in-memory session-only approval.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::state_dir;
use crate::util::write_private_atomic;

const VERSION: u32 = 1;
const FILE_NAME: &str = "ai_consent.json";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsentStatus {
    None,
    Session,
    Persisted,
}

impl ConsentStatus {
    pub fn is_allowed(self) -> bool {
        matches!(self, ConsentStatus::Session | ConsentStatus::Persisted)
    }

    pub fn label(self) -> &'static str {
        match self {
            ConsentStatus::None => "not granted",
            ConsentStatus::Session => "this session only",
            ConsentStatus::Persisted => "always for this repo",
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct ConsentFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    roots: Vec<PathBuf>,
}

/// Manages persistent and session-only AI consent for the active workspace.
#[derive(Clone, Debug, Default)]
pub struct ConsentStore {
    roots: Vec<PathBuf>,
    session_allowed: bool,
}

impl ConsentStore {
    pub fn path_for(data_dir: Option<&Path>) -> Option<PathBuf> {
        let base = match data_dir {
            Some(d) => d.to_path_buf(),
            None => state_dir()?,
        };
        Some(base.join(FILE_NAME))
    }

    pub fn load(path: &Path) -> ConsentStore {
        let Ok(text) = std::fs::read_to_string(path) else {
            return ConsentStore::default();
        };
        let Ok(file) = serde_json::from_str::<ConsentFile>(&text) else {
            log::warn!("ignoring corrupt AI consent file {}", path.display());
            return ConsentStore::default();
        };
        if file.version != VERSION {
            return ConsentStore::default();
        }
        let mut roots: Vec<PathBuf> = file.roots.into_iter().filter(|p| p.is_absolute()).collect();
        roots.sort();
        roots.dedup();
        ConsentStore { roots, session_allowed: false }
    }

    pub fn status(&self, root: &Path) -> ConsentStatus {
        let canon = canonical(root);
        if self.roots.iter().any(|r| r == &canon) {
            ConsentStatus::Persisted
        } else if self.session_allowed {
            ConsentStatus::Session
        } else {
            ConsentStatus::None
        }
    }

    pub fn allow_session(&mut self) {
        self.session_allowed = true;
    }

    pub fn allow_always(&mut self, root: &Path, path: Option<&Path>) -> io::Result<()> {
        let canon = canonical(root);
        let mut next = self.roots.clone();
        if !next.iter().any(|r| r == &canon) {
            next.push(canon);
            next.sort();
        }
        if let Some(p) = path {
            let file = ConsentFile { version: VERSION, roots: next.clone() };
            let json = serde_json::to_vec_pretty(&file).map_err(io::Error::other)?;
            write_private_atomic(p, &json)?;
        }
        self.roots = next;
        self.session_allowed = true;
        Ok(())
    }

    pub fn revoke(&mut self, root: &Path, path: Option<&Path>) -> io::Result<bool> {
        let canon = canonical(root);
        let mut next = self.roots.clone();
        let before = next.len();
        next.retain(|r| r != &canon);
        let removed_file = next.len() != before;
        let had_session = self.session_allowed;
        if removed_file && let Some(p) = path {
            let file = ConsentFile { version: VERSION, roots: next.clone() };
            let json = serde_json::to_vec_pretty(&file).map_err(io::Error::other)?;
            write_private_atomic(p, &json)?;
        }
        self.roots = next;
        self.session_allowed = false;
        Ok(removed_file || had_session)
    }
}

fn canonical(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}
