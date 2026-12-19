//! Language-server registry, binary discovery, and per-server configuration.
//!
//! Only executables found as explicit absolute paths or on absolute `$PATH` entries are
//! accepted: relative paths (such as `./clangd`) and empty/`"."` `$PATH` entries are skipped
//! so untrusted repositories cannot hijack server discovery.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::config::{LspConfig, LspServerOverride, cache_dir};
use crate::model::LanguageId;
use crate::util::fnv1a64_hex;

/// Shared language server identity. Languages in the same family share one process per
/// workspace (`C`/`Cpp` -> `Clangd`, `TypeScript`/`Tsx`/`JavaScript` -> `TypeScript`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LspServerId {
    Clangd,
    RustAnalyzer,
    Gopls,
    Jdtls,
    Pyright,
    TypeScript,
    Bash,
}

impl LspServerId {
    pub const ALL: [LspServerId; 7] = [
        LspServerId::Clangd,
        LspServerId::RustAnalyzer,
        LspServerId::Gopls,
        LspServerId::Jdtls,
        LspServerId::Pyright,
        LspServerId::TypeScript,
        LspServerId::Bash,
    ];

    pub fn for_language(lang: LanguageId) -> Option<LspServerId> {
        match lang {
            LanguageId::C | LanguageId::Cpp => Some(LspServerId::Clangd),
            LanguageId::Rust => Some(LspServerId::RustAnalyzer),
            LanguageId::Go => Some(LspServerId::Gopls),
            LanguageId::Java => Some(LspServerId::Jdtls),
            LanguageId::Python => Some(LspServerId::Pyright),
            LanguageId::TypeScript | LanguageId::Tsx | LanguageId::JavaScript => Some(LspServerId::TypeScript),
            LanguageId::Bash => Some(LspServerId::Bash),
            LanguageId::Assembly | LanguageId::PlainText => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            LspServerId::Clangd => "clangd",
            LspServerId::RustAnalyzer => "rust-analyzer",
            LspServerId::Gopls => "gopls",
            LspServerId::Jdtls => "jdtls",
            LspServerId::Pyright => "pyright",
            LspServerId::TypeScript => "typescript",
            LspServerId::Bash => "bash",
        }
    }

    /// Parses a server identifier or common binary alias (used by `:trust <server>` and
    /// `[lsp.servers.<name>]`).
    pub fn from_name(raw: &str) -> Option<LspServerId> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "clangd" | "c" | "cpp" | "c++" => Some(LspServerId::Clangd),
            "rust-analyzer" | "rust_analyzer" | "rust" | "ra" => Some(LspServerId::RustAnalyzer),
            "gopls" | "go" => Some(LspServerId::Gopls),
            "jdtls" | "java" => Some(LspServerId::Jdtls),
            "pyright" | "basedpyright" | "pyright-langserver" | "basedpyright-langserver" | "python" => {
                Some(LspServerId::Pyright)
            }
            "typescript" | "typescript-language-server" | "ts" | "tsx" | "js" | "javascript" => {
                Some(LspServerId::TypeScript)
            }
            "bash" | "bash-language-server" | "sh" => Some(LspServerId::Bash),
            _ => None,
        }
    }

    /// Human-readable default executable hint for install messages.
    pub fn default_binary_hint(self) -> &'static str {
        match self {
            LspServerId::Clangd => "clangd",
            LspServerId::RustAnalyzer => "rust-analyzer",
            LspServerId::Gopls => "gopls",
            LspServerId::Jdtls => "jdtls",
            LspServerId::Pyright => "basedpyright-langserver / pyright-langserver",
            LspServerId::TypeScript => "typescript-language-server",
            LspServerId::Bash => "bash-language-server",
        }
    }
}

/// LSP `TextDocumentItem.languageId` string.
pub fn lsp_language_id(lang: LanguageId) -> &'static str {
    match lang {
        LanguageId::Rust => "rust",
        LanguageId::C => "c",
        LanguageId::Cpp => "cpp",
        LanguageId::Assembly => "asm",
        LanguageId::Java => "java",
        LanguageId::Go => "go",
        LanguageId::Python => "python",
        LanguageId::TypeScript => "typescript",
        LanguageId::Tsx => "typescriptreact",
        LanguageId::JavaScript => "javascript",
        LanguageId::Bash => "shellscript",
        LanguageId::PlainText => "plaintext",
    }
}

#[derive(Clone, Debug)]
pub struct LspServerSpec {
    pub id: LspServerId,
    pub program: PathBuf,
    pub args: Vec<String>,
    pub init_options: Option<Value>,
}

#[derive(Clone, Debug)]
pub enum ServerResolution {
    Ready(LspServerSpec),
    Disabled,
    NotInstalled(String),
    InvalidConfig(String),
}

/// Resolves the executable, arguments, and initialization options for `id`.
pub fn resolve_server(id: LspServerId, cfg: &LspConfig, root: &Path, data_dir: Option<&Path>) -> ServerResolution {
    let ov = find_override(id, cfg);
    if ov.is_some_and(|o| o.disabled) {
        return ServerResolution::Disabled;
    }
    let mut init_options = default_init_options(id);
    if let Some(extra) = ov.and_then(|o| o.initialization_options.as_ref()) {
        match serde_json::to_value(extra) {
            Ok(v) => init_options = Some(merge_json(init_options, v)),
            Err(e) => return ServerResolution::InvalidConfig(format!("invalid initialization_options: {e}")),
        }
    }

    if let Some(cmd) = ov.and_then(|o| o.command.as_deref()) {
        let Some(tokens) = shlex::split(cmd) else {
            return ServerResolution::InvalidConfig(format!("unclosed quote in lsp command for {}", id.name()));
        };
        let Some((prog, args)) = tokens.split_first() else {
            return ServerResolution::InvalidConfig(format!("empty lsp command for {}", id.name()));
        };
        return match find_executable(prog) {
            Ok(Some(program)) => {
                ServerResolution::Ready(LspServerSpec { id, program, args: args.to_vec(), init_options })
            }
            Ok(None) => ServerResolution::NotInstalled(prog.clone()),
            Err(reason) => ServerResolution::InvalidConfig(reason),
        };
    }

    let candidates = default_candidates(id, root, data_dir);
    for (bin, args) in &candidates {
        if let Ok(Some(program)) = find_executable(bin) {
            return ServerResolution::Ready(LspServerSpec { id, program, args: args.clone(), init_options });
        }
    }
    ServerResolution::NotInstalled(id.default_binary_hint().to_string())
}

/// Fast check (without spawning) for whether a server executable is installed and enabled.
pub fn is_server_available(id: LspServerId, cfg: &LspConfig, root: &Path, data_dir: Option<&Path>) -> bool {
    matches!(resolve_server(id, cfg, root, data_dir), ServerResolution::Ready(_))
}

fn find_override(id: LspServerId, cfg: &LspConfig) -> Option<&LspServerOverride> {
    if let Some(ov) = cfg.servers.get(id.name()) {
        return Some(ov);
    }
    cfg.servers.iter().find(|(k, _)| LspServerId::from_name(k) == Some(id)).map(|(_, v)| v)
}

fn default_init_options(id: LspServerId) -> Option<Value> {
    match id {
        // Safer defaults for read-only viewing: do not run Cargo build scripts or proc macros
        // unless the user opts in via `[lsp.servers.rust-analyzer] initialization_options`.
        LspServerId::RustAnalyzer => Some(json!({
            "cargo": { "buildScripts": { "enable": false } },
            "procMacro": { "enable": false },
        })),
        _ => None,
    }
}

fn default_candidates(id: LspServerId, root: &Path, data_dir: Option<&Path>) -> Vec<(&'static str, Vec<String>)> {
    match id {
        LspServerId::Clangd => vec![("clangd", vec!["--log=error".into()])],
        LspServerId::RustAnalyzer => vec![("rust-analyzer", Vec::new())],
        LspServerId::Gopls => vec![("gopls", Vec::new())],
        LspServerId::Jdtls => {
            let mut args = Vec::new();
            let base = data_dir.map(Path::to_path_buf).or_else(cache_dir);
            if let Some(dir) = base {
                let hash = fnv1a64_hex(root.as_os_str().as_encoded_bytes());
                let ws_data = dir.join("jdtls-data").join(hash);
                args.push("-data".into());
                args.push(ws_data.to_string_lossy().into_owned());
            }
            vec![("jdtls", args)]
        }
        LspServerId::Pyright => {
            vec![("basedpyright-langserver", vec!["--stdio".into()]), ("pyright-langserver", vec!["--stdio".into()])]
        }
        LspServerId::TypeScript => vec![("typescript-language-server", vec!["--stdio".into()])],
        LspServerId::Bash => vec![("bash-language-server", vec!["start".into()])],
    }
}

fn merge_json(base: Option<Value>, overlay: Value) -> Value {
    match (base, overlay) {
        (Some(Value::Object(mut a)), Value::Object(b)) => {
            for (k, v) in b {
                let merged = match a.remove(&k) {
                    Some(prev) => merge_json(Some(prev), v),
                    None => v,
                };
                a.insert(k, merged);
            }
            Value::Object(a)
        }
        (_, other) => other,
    }
}

/// Resolves an executable safely: accepts an absolute path or a bare command name found in
/// an absolute directory on `$PATH`. Rejects relative paths containing path separators (e.g.
/// `./clangd`) and skips relative/empty `$PATH` entries.
pub fn find_executable(program: &str) -> Result<Option<PathBuf>, String> {
    let path_var = std::env::var_os("PATH");
    find_executable_in(program, path_var.as_deref())
}

fn find_executable_in(program: &str, path_var: Option<&std::ffi::OsStr>) -> Result<Option<PathBuf>, String> {
    if program.is_empty() {
        return Err("empty executable name".into());
    }
    let p = Path::new(program);
    if p.is_absolute() {
        return Ok(is_executable_file(p).then(|| p.to_path_buf()));
    }
    if program.contains('/') || program.contains('\\') {
        return Err(format!("refusing relative LSP executable path '{program}'"));
    }
    let Some(path_var) = path_var else {
        return Ok(None);
    };
    for dir in std::env::split_paths(path_var) {
        if !dir.is_absolute() {
            continue;
        }
        let cand = dir.join(program);
        if is_executable_file(&cand) {
            return Ok(Some(cand));
        }
    }
    Ok(None)
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_languages_to_shared_servers() {
        assert_eq!(LspServerId::for_language(LanguageId::C), Some(LspServerId::Clangd));
        assert_eq!(LspServerId::for_language(LanguageId::Cpp), Some(LspServerId::Clangd));
        assert_eq!(LspServerId::for_language(LanguageId::TypeScript), Some(LspServerId::TypeScript));
        assert_eq!(LspServerId::for_language(LanguageId::Tsx), Some(LspServerId::TypeScript));
        assert_eq!(LspServerId::for_language(LanguageId::JavaScript), Some(LspServerId::TypeScript));
        assert_eq!(LspServerId::for_language(LanguageId::Assembly), None);
        assert_eq!(LspServerId::for_language(LanguageId::PlainText), None);
        assert_eq!(LspServerId::from_name("basedpyright"), Some(LspServerId::Pyright));
        assert_eq!(LspServerId::from_name("rust-analyzer"), Some(LspServerId::RustAnalyzer));
    }

    #[test]
    fn refuses_relative_executable_paths_and_relative_path_entries() {
        assert!(find_executable_in("./clangd", None).is_err());
        assert!(find_executable_in("bin/clangd", None).is_err());

        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("fake-lsp");
        std::fs::write(&bin, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let found = find_executable_in("fake-lsp", Some(dir.path().as_os_str())).unwrap();
        assert_eq!(found.as_deref(), Some(bin.as_path()));
        // Relative PATH entry "." is ignored.
        assert_eq!(find_executable_in("fake-lsp", Some(std::ffi::OsStr::new("."))).unwrap(), None);
    }

    #[test]
    fn merges_rust_analyzer_default_and_user_init_options() {
        let mut cfg = LspConfig::default();
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("ra");
        std::fs::write(&bin, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        cfg.servers.insert(
            "rust-analyzer".into(),
            LspServerOverride {
                command: Some(format!("{} --extra", bin.display())),
                disabled: false,
                initialization_options: Some(
                    toml::toml! {
                        [procMacro]
                        enable = true
                    }
                    .into(),
                ),
            },
        );
        let ServerResolution::Ready(spec) =
            resolve_server(LspServerId::RustAnalyzer, &cfg, dir.path(), Some(dir.path()))
        else {
            panic!("expected Ready");
        };
        assert_eq!(spec.args, vec!["--extra"]);
        let opts = spec.init_options.unwrap();
        assert_eq!(opts["cargo"]["buildScripts"]["enable"], json!(false));
        assert_eq!(opts["procMacro"]["enable"], json!(true));
    }

    #[test]
    fn registry_guards_relative_override_disabled_path_shadowing_default_ra_jdtls_and_pyright() {
        let dir = tempfile::tempdir().unwrap();
        let root_a = dir.path().join("repo-a");
        let root_b = dir.path().join("repo-b");
        std::fs::create_dir_all(&root_a).unwrap();
        std::fs::create_dir_all(&root_b).unwrap();

        // 1. Relative override, empty command, unclosed quote, and disabled=true.
        let mut cfg = LspConfig::default();
        cfg.servers.insert(
            "clangd".into(),
            LspServerOverride { command: Some("./evil-lsp".into()), disabled: false, initialization_options: None },
        );
        assert!(matches!(resolve_server(LspServerId::Clangd, &cfg, &root_a, None), ServerResolution::InvalidConfig(_)));

        cfg.servers.get_mut("clangd").unwrap().command = Some("   ".into());
        assert!(matches!(resolve_server(LspServerId::Clangd, &cfg, &root_a, None), ServerResolution::InvalidConfig(_)));

        cfg.servers.get_mut("clangd").unwrap().command = Some("/usr/bin/clangd 'unclosed".into());
        assert!(matches!(resolve_server(LspServerId::Clangd, &cfg, &root_a, None), ServerResolution::InvalidConfig(_)));

        cfg.servers.get_mut("clangd").unwrap().disabled = true;
        assert!(matches!(resolve_server(LspServerId::Clangd, &cfg, &root_a, None), ServerResolution::Disabled));

        // 2. Non-executable file and directory in earlier PATH entry must be skipped for real executable later in PATH.
        let d_bad = dir.path().join("p_bad");
        let d_good = dir.path().join("p_good");
        std::fs::create_dir_all(d_bad.join("tool_dir")).unwrap();
        std::fs::write(d_bad.join("tool_noexec"), "#!/bin/sh\n").unwrap();
        std::fs::create_dir_all(&d_good).unwrap();
        let good_bin = d_good.join("tool_noexec");
        let good_dir_bin = d_good.join("tool_dir");
        std::fs::write(&good_bin, "#!/bin/sh\n").unwrap();
        std::fs::write(&good_dir_bin, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(d_bad.join("tool_noexec"), std::fs::Permissions::from_mode(0o644)).unwrap();
            std::fs::set_permissions(&good_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::set_permissions(&good_dir_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let joined = std::env::join_paths([&d_bad, &d_good]).unwrap();
        assert_eq!(find_executable_in("tool_noexec", Some(&joined)).unwrap().as_deref(), Some(good_bin.as_path()));
        assert_eq!(find_executable_in("tool_dir", Some(&joined)).unwrap().as_deref(), Some(good_dir_bin.as_path()));

        // 3. Default rust-analyzer keeps both buildScripts and procMacro disabled.
        let ra_opts = default_init_options(LspServerId::RustAnalyzer).unwrap();
        assert_eq!(ra_opts["cargo"]["buildScripts"]["enable"], json!(false));
        assert_eq!(ra_opts["procMacro"]["enable"], json!(false));

        // 4. `jdtls` isolates `-data` per workspace root hash; `Pyright` prefers `basedpyright-langserver` first.
        let jdt_a = default_candidates(LspServerId::Jdtls, &root_a, Some(dir.path()));
        let jdt_b = default_candidates(LspServerId::Jdtls, &root_b, Some(dir.path()));
        assert_eq!(jdt_a[0].1[0], "-data");
        assert_ne!(jdt_a[0].1[1], jdt_b[0].1[1], "distinct workspaces must get isolated jdtls -data dirs");

        let py_cands = default_candidates(LspServerId::Pyright, &root_a, None);
        assert_eq!(py_cands[0].0, "basedpyright-langserver");
        assert_eq!(py_cands[1].0, "pyright-langserver");
    }
}
