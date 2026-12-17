//! Per-repository, destination-bound remote AI transmission consent
//! (`$XDG_STATE_HOME/srcscope/ai_consent.json`).
//!
//! Mirrors [`crate::trust::TrustStore`]: fail-closed on missing/corrupt files, canonicalized
//! workspace roots bound to normalized API endpoint origins (`scheme://host[:port]`), atomic
//! `0o600` writes, plus in-memory session-only approval scoped to the approved origin.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::{DEFAULT_GEMINI_BASE_URL, state_dir};
use crate::util::write_private_atomic;

const VERSION: u32 = 2;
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

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct ConsentEntry {
    root: PathBuf,
    origin: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct ConsentFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    entries: Vec<ConsentEntry>,
}

/// Normalizes a `base_url` to its canonical `scheme://host[:port]` origin for consent binding.
pub fn consent_origin(base_url: &str) -> String {
    let trimmed = base_url.trim();
    if let Ok(u) = url::Url::parse(trimmed)
        && let Some(host) = u.host_str()
    {
        let scheme = u.scheme().to_ascii_lowercase();
        let host = host.to_ascii_lowercase();
        return match u.port() {
            Some(p) => format!("{scheme}://{host}:{p}"),
            None => format!("{scheme}://{host}"),
        };
    }
    trimmed.trim_end_matches('/').to_ascii_lowercase()
}

/// Manages persistent and session-only AI consent for the active workspace, bound to the target
/// API endpoint origin so changing `base_url` (e.g., from an internal proxy to a public endpoint)
/// requires fresh explicit confirmation.
#[derive(Clone, Debug, Default)]
pub struct ConsentStore {
    entries: Vec<ConsentEntry>,
    session_origins: HashSet<String>,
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
        let mut entries: Vec<ConsentEntry> = file
            .entries
            .into_iter()
            .filter(|e| e.root.is_absolute() && !e.origin.trim().is_empty())
            .map(|e| ConsentEntry { root: e.root, origin: consent_origin(&e.origin) })
            .collect();
        entries.sort();
        entries.dedup();
        ConsentStore { entries, session_origins: HashSet::new() }
    }

    /// Consent status for `root` against the default Gemini endpoint.
    pub fn status(&self, root: &Path) -> ConsentStatus {
        self.status_for(root, DEFAULT_GEMINI_BASE_URL)
    }

    /// Consent status for `root` bound to `base_url`'s normalized origin.
    pub fn status_for(&self, root: &Path, base_url: &str) -> ConsentStatus {
        let canon = canonical(root);
        let origin = consent_origin(base_url);
        if self.entries.iter().any(|e| e.root == canon && e.origin == origin) {
            ConsentStatus::Persisted
        } else if self.session_origins.contains(&origin) {
            ConsentStatus::Session
        } else {
            ConsentStatus::None
        }
    }

    /// Grants in-memory session consent for the default Gemini endpoint.
    pub fn allow_session(&mut self) {
        self.allow_session_for(DEFAULT_GEMINI_BASE_URL);
    }

    /// Grants in-memory session consent bound strictly to `base_url`'s origin.
    pub fn allow_session_for(&mut self, base_url: &str) {
        self.session_origins.insert(consent_origin(base_url));
    }

    /// Persists consent for `root` against the default Gemini endpoint.
    pub fn allow_always(&mut self, root: &Path, path: Option<&Path>) -> io::Result<()> {
        self.allow_always_for(root, DEFAULT_GEMINI_BASE_URL, path)
    }

    /// Persists consent for `(canonical(root), origin(base_url))` atomically at mode `0o600`.
    pub fn allow_always_for(&mut self, root: &Path, base_url: &str, path: Option<&Path>) -> io::Result<()> {
        let canon = canonical(root);
        let origin = consent_origin(base_url);
        let entry = ConsentEntry { root: canon, origin: origin.clone() };
        let mut next = self.entries.clone();
        if !next.contains(&entry) {
            next.push(entry);
            next.sort();
        }
        if let Some(p) = path {
            let file = ConsentFile { version: VERSION, entries: next.clone() };
            let json = serde_json::to_vec_pretty(&file).map_err(io::Error::other)?;
            write_private_atomic(p, &json)?;
        }
        self.entries = next;
        self.session_origins.insert(origin);
        Ok(())
    }

    /// Revokes all persisted and session-only AI consents for `root`.
    ///
    /// Always revokes in-memory consent immediately (fail-closed) even if updating the on-disk
    /// state file fails, while still returning any persistence I/O error to the caller.
    pub fn revoke(&mut self, root: &Path, path: Option<&Path>) -> io::Result<bool> {
        let canon = canonical(root);
        let mut next = self.entries.clone();
        let before = next.len();
        next.retain(|e| e.root != canon);
        let removed_file = next.len() != before;
        let had_session = !self.session_origins.is_empty();
        // Fail closed in memory first so a read-only/full disk can never block revocation.
        self.entries = next.clone();
        self.session_origins.clear();
        if removed_file && let Some(p) = path {
            let file = ConsentFile { version: VERSION, entries: next };
            let json = serde_json::to_vec_pretty(&file).map_err(io::Error::other)?;
            write_private_atomic(p, &json)?;
        }
        Ok(removed_file || had_session)
    }
}

fn canonical(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}
