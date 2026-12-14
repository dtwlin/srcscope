//! Workspace trust for optional language servers.
//!
//! Language servers execute code or build metadata from a repository (proc macros, build
//! scripts, compiler flags, plugin loaders), so `srcscope` never spawns any server until a
//! workspace is explicitly trusted:
//! - interactively via `:trust` (persisted in `$XDG_STATE_HOME/srcscope/trusted_workspaces.json`),
//! - for one run via `--trust-lsp`, or
//! - by matching a directory prefix in user-global `[lsp].trusted_prefixes`.
//!
//! Trust decisions are fail-closed: unreadable or corrupt state files default to untrusted,
//! and no repository-local file is ever consulted.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::{home_dir, state_dir};
use crate::util::write_private_atomic;

const VERSION: u32 = 1;
const FILE_NAME: &str = "trusted_workspaces.json";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrustStatus {
    /// Disabled by `--no-lsp` or `[lsp] enabled = false`.
    Disabled,
    /// Untrusted (default): zero language servers will start.
    Untrusted,
    /// Trusted for this run only (`--trust-lsp`).
    SessionTrusted,
    /// Automatically trusted because the workspace lives under a configured `[lsp].trusted_prefixes` path.
    PrefixTrusted(PathBuf),
    /// Persisted in `trusted_workspaces.json` via `:trust`.
    Persisted,
}

impl TrustStatus {
    pub fn is_trusted(&self) -> bool {
        matches!(self, TrustStatus::SessionTrusted | TrustStatus::PrefixTrusted(_) | TrustStatus::Persisted)
    }

    pub fn label(&self) -> &'static str {
        match self {
            TrustStatus::Disabled => "disabled",
            TrustStatus::Untrusted => "untrusted",
            TrustStatus::SessionTrusted => "trusted (session)",
            TrustStatus::PrefixTrusted(_) => "trusted (prefix)",
            TrustStatus::Persisted => "trusted",
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct TrustFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    roots: Vec<PathBuf>,
}

/// Persisted list of explicitly trusted canonical workspace roots.
#[derive(Clone, Debug, Default)]
pub struct TrustStore {
    roots: Vec<PathBuf>,
}

impl TrustStore {
    /// Location of `trusted_workspaces.json`, or `None` when no state dir is available.
    pub fn path_for(data_dir: Option<&Path>) -> Option<PathBuf> {
        let base = match data_dir {
            Some(d) => d.to_path_buf(),
            None => state_dir()?,
        };
        Some(base.join(FILE_NAME))
    }

    /// Loads the persisted trust store. Missing, unreadable, or corrupt files fail closed
    /// to an empty (untrusted) store.
    pub fn load(path: &Path) -> TrustStore {
        let Ok(text) = std::fs::read_to_string(path) else {
            return TrustStore::default();
        };
        let Ok(file) = serde_json::from_str::<TrustFile>(&text) else {
            log::warn!("ignoring corrupt trust file {}", path.display());
            return TrustStore::default();
        };
        if file.version != VERSION {
            return TrustStore::default();
        }
        let mut roots: Vec<PathBuf> = file.roots.into_iter().filter(|p| p.is_absolute()).collect();
        roots.sort();
        roots.dedup();
        TrustStore { roots }
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        let file = TrustFile { version: VERSION, roots: self.roots.clone() };
        let json = serde_json::to_vec_pretty(&file).map_err(io::Error::other)?;
        write_private_atomic(path, &json)
    }

    pub fn is_trusted(&self, root: &Path) -> bool {
        let canon = canonical(root);
        self.roots.iter().any(|r| r == &canon)
    }

    /// Adds `root` (canonicalized) and persists if `path` is `Some` before mutating in-memory state.
    pub fn trust(&mut self, root: &Path, path: Option<&Path>) -> io::Result<()> {
        let canon = canonical(root);
        let mut next = self.roots.clone();
        if !next.iter().any(|r| r == &canon) {
            next.push(canon);
            next.sort();
        }
        if let Some(p) = path {
            let file = TrustFile { version: VERSION, roots: next.clone() };
            let json = serde_json::to_vec_pretty(&file).map_err(io::Error::other)?;
            write_private_atomic(p, &json)?;
        }
        self.roots = next;
        Ok(())
    }

    /// Removes `root` (canonicalized) and persists if `path` is `Some`. Returns true if removed.
    pub fn untrust(&mut self, root: &Path, path: Option<&Path>) -> io::Result<bool> {
        let canon = canonical(root);
        let mut next = self.roots.clone();
        let before = next.len();
        next.retain(|r| r != &canon);
        let removed = next.len() != before;
        if removed && let Some(p) = path {
            let file = TrustFile { version: VERSION, roots: next.clone() };
            let json = serde_json::to_vec_pretty(&file).map_err(io::Error::other)?;
            write_private_atomic(p, &json)?;
        }
        self.roots = next;
        Ok(removed)
    }

    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }
}

/// Evaluates effective trust status for `root` from CLI flags, user-global config, and the
/// persisted store.
pub fn evaluate(
    root: &Path,
    lsp_enabled: bool,
    cli_no_lsp: bool,
    cli_trust_lsp: bool,
    trusted_prefixes: &[String],
    store: &TrustStore,
) -> TrustStatus {
    if !lsp_enabled || cli_no_lsp {
        return TrustStatus::Disabled;
    }
    if cli_trust_lsp {
        return TrustStatus::SessionTrusted;
    }
    if let Some(prefix) = matching_prefix(root, trusted_prefixes) {
        return TrustStatus::PrefixTrusted(prefix);
    }
    if store.is_trusted(root) {
        return TrustStatus::Persisted;
    }
    TrustStatus::Untrusted
}

/// Returns the first configured prefix that canonically contains `root` (using component-wise
/// `Path::starts_with`, never substring matching). Rejects `/` so a misconfiguration cannot
/// blindly trust the entire filesystem.
pub fn matching_prefix(root: &Path, prefixes: &[String]) -> Option<PathBuf> {
    matching_prefix_with_home(root, prefixes, home_dir().as_deref())
}

fn matching_prefix_with_home(root: &Path, prefixes: &[String], home: Option<&Path>) -> Option<PathBuf> {
    let canon_root = canonical(root);
    for raw in prefixes {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let expanded = if let Some(rest) = trimmed.strip_prefix("~/") {
            let Some(h) = home else { continue };
            h.join(rest)
        } else if trimmed == "~" {
            let Some(h) = home else { continue };
            h.to_path_buf()
        } else {
            PathBuf::from(trimmed)
        };
        if !expanded.is_absolute() {
            continue;
        }
        let Ok(canon_prefix) = expanded.canonicalize() else {
            continue;
        };
        if canon_prefix.parent().is_none() {
            log::warn!("ignoring overly broad [lsp].trusted_prefixes entry '{}'", raw);
            continue;
        }
        if canon_root.starts_with(&canon_prefix) {
            return Some(canon_prefix);
        }
    }
    None
}

fn canonical(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_untrusted_and_persists_trust_and_untrust() {
        let dir = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let ws_root = ws.path().canonicalize().unwrap();
        let file = TrustStore::path_for(Some(dir.path())).unwrap();

        let mut store = TrustStore::load(&file);
        assert!(!store.is_trusted(&ws_root));
        assert_eq!(evaluate(&ws_root, true, false, false, &[], &store), TrustStatus::Untrusted);

        store.trust(&ws_root, Some(&file)).unwrap();
        assert!(store.is_trusted(&ws_root));
        let reloaded = TrustStore::load(&file);
        assert!(reloaded.is_trusted(&ws_root));
        assert_eq!(evaluate(&ws_root, true, false, false, &[], &reloaded), TrustStatus::Persisted);

        // --no-lsp or lsp.enabled=false overrides persisted trust.
        assert_eq!(evaluate(&ws_root, true, true, false, &[], &reloaded), TrustStatus::Disabled);
        assert_eq!(evaluate(&ws_root, false, false, true, &[], &reloaded), TrustStatus::Disabled);

        let mut store = reloaded;
        assert!(store.untrust(&ws_root, Some(&file)).unwrap());
        assert!(!TrustStore::load(&file).is_trusted(&ws_root));
    }

    #[test]
    fn prefix_matching_is_component_wise_and_rejects_root() {
        let base = tempfile::tempdir().unwrap();
        let src = base.path().join("src");
        let proj = src.join("app");
        let sibling = base.path().join("src-untrusted");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();

        let prefixes = vec!["/".to_string(), "relative/path".to_string(), "~/src".to_string()];
        assert!(matching_prefix_with_home(&proj, &prefixes, Some(base.path())).is_some());
        assert!(
            matching_prefix_with_home(&sibling, &prefixes, Some(base.path())).is_none(),
            "component boundary must reject sibling prefix 'src-untrusted'"
        );
    }

    #[test]
    fn corrupt_or_wrong_version_file_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(FILE_NAME);
        std::fs::write(&p, "{corrupt json").unwrap();
        assert!(TrustStore::load(&p).roots().is_empty());

        std::fs::write(&p, r#"{"version": 99, "roots": ["/tmp/repo"]}"#).unwrap();
        assert!(TrustStore::load(&p).roots().is_empty());
    }
}
