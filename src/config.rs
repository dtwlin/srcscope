//! User configuration (`$XDG_CONFIG_HOME/srcscope/config.toml`) and XDG paths.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

use crate::model::{MacroRule, default_macro_rules};
use crate::util::cpu_count;

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub editor: EditorConfig,
    pub ui: UiConfig,
    pub index: IndexConfig,
    pub performance: PerformanceConfig,
    pub lsp: LspConfig,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EditorConfig {
    /// Editor command line; falls back to `$VISUAL`, `$EDITOR`, then `vi`.
    pub command: Option<String>,
    /// Treat an unrecognized editor as a detached GUI program.
    pub detached: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UiConfig {
    pub theme: String,
    /// `auto`, `truecolor`, `256`, or `ansi16`.
    pub color_mode: String,
    pub relative_line_numbers: bool,
    pub tab_width: usize,
    pub sticky_headers: bool,
    /// Mouse support (wheel, click, drag-select). While on, the terminal's own
    /// click-drag selection needs a modifier (usually Shift). Toggle at runtime: `:mouse`.
    pub mouse: bool,
}

impl Default for UiConfig {
    fn default() -> Self {
        UiConfig {
            theme: "ansi".into(),
            color_mode: "auto".into(),
            relative_line_numbers: false,
            tab_width: 4,
            sticky_headers: true,
            mouse: true,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct IndexConfig {
    pub max_file_size_bytes: u64,
    /// Extra gitignore-style globs to exclude from indexing and search.
    pub exclude: Vec<String>,
    /// Definition macros; replaces the defaults when set.
    pub definition_macros: Option<Vec<MacroRule>>,
}

impl Default for IndexConfig {
    fn default() -> Self {
        IndexConfig { max_file_size_bytes: 2 * 1024 * 1024, exclude: Vec::new(), definition_macros: None }
    }
}

impl IndexConfig {
    pub fn macro_rules(&self) -> Vec<MacroRule> {
        self.definition_macros.clone().unwrap_or_else(default_macro_rules)
    }
}

/// Thread budget. Zero means "derive from the CPU count".
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PerformanceConfig {
    pub index_threads: usize,
    pub interactive_threads: usize,
    pub grep_threads: usize,
    pub sqlite_reader_conns: usize,
}

impl PerformanceConfig {
    pub fn index_threads(&self) -> usize {
        pick(self.index_threads, (cpu_count() / 2).clamp(1, 6))
    }
    pub fn interactive_threads(&self) -> usize {
        pick(self.interactive_threads, (cpu_count() / 2).clamp(1, 4))
    }
    pub fn grep_threads(&self) -> usize {
        pick(self.grep_threads, self.interactive_threads())
    }
    pub fn sqlite_reader_conns(&self) -> usize {
        pick(self.sqlite_reader_conns, (cpu_count() / 2).clamp(2, 6))
    }
}

fn pick(configured: usize, auto: usize) -> usize {
    if configured == 0 { auto } else { configured.min(64) }
}

/// Optional language server settings (read only from user-global `config.toml`).
#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LspConfig {
    /// Master switch; when `false`, no language servers start even for trusted workspaces.
    pub enabled: bool,
    /// Directory prefixes automatically trusted for language servers (supports leading `~/`).
    pub trusted_prefixes: Vec<String>,
    /// Per-request timeout in milliseconds for interactive LSP queries (default 5000).
    pub request_timeout_ms: u64,
    /// Per-server overrides keyed by server id (`clangd`, `rust-analyzer`, `gopls`,
    /// `jdtls`, `pyright`, `typescript`, `bash`).
    pub servers: HashMap<String, LspServerOverride>,
}

impl Default for LspConfig {
    fn default() -> Self {
        LspConfig { enabled: true, trusted_prefixes: Vec::new(), request_timeout_ms: 5_000, servers: HashMap::new() }
    }
}

impl LspConfig {
    pub fn request_timeout(&self) -> Duration {
        Duration::from_millis(self.request_timeout_ms.clamp(500, 60_000))
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LspServerOverride {
    /// Replacement command line (tokenized via `shlex::split`, never passed to a shell).
    pub command: Option<String>,
    /// Prevent this specific server from starting even when the workspace is trusted.
    pub disabled: bool,
    /// Extra `initializationOptions` merged onto the server's defaults.
    pub initialization_options: Option<toml::Value>,
}

/// Loads the config file. A missing file yields defaults. Problems never discard the whole
/// file: a TOML syntax error falls back to defaults, while an unknown section or key, or an
/// invalid value, is skipped and every other setting is kept. Returns the configuration and
/// one warning per skipped item. Without `$HOME` or `$XDG_CONFIG_HOME` no config file is
/// read (there is no safe default location).
pub fn load(path_override: Option<&Path>) -> (Config, Vec<String>) {
    load_from(path_override, config_dir().as_deref())
}

/// [`load`] with the configuration directory passed in, so tests need not change the
/// process environment.
fn load_from(path_override: Option<&Path>, dir: Option<&Path>) -> (Config, Vec<String>) {
    let path = match path_override {
        Some(p) => p.to_path_buf(),
        None => match dir {
            Some(d) => d.join("config.toml"),
            None => return (Config::default(), Vec::new()),
        },
    };
    match std::fs::read_to_string(&path) {
        Ok(text) => parse_tolerant(&text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && path_override.is_none() => {
            (Config::default(), Vec::new())
        }
        Err(e) => (Config::default(), vec![format!("cannot read {}: {e}", path.display())]),
    }
}

/// Parses configuration text, keeping every valid setting (see [`load`]).
pub fn parse_tolerant(text: &str) -> (Config, Vec<String>) {
    let first_line = |e: &dyn std::fmt::Display| e.to_string().lines().next().unwrap_or("invalid").trim().to_string();
    let table = match text.parse::<toml::Table>() {
        Ok(t) => t,
        Err(e) => return (Config::default(), vec![format!("config.toml ignored: {}", first_line(&e))]),
    };
    let mut warnings = Vec::new();
    let mut clean = toml::Table::new();
    for (section, value) in table {
        let toml::Value::Table(entries) = value else {
            warnings.push(format!("config.toml: `{section}` is not a [section]; ignored"));
            continue;
        };
        if let Err(e) = probe(&section, toml::Table::new()) {
            warnings.push(format!("config.toml: [{section}]: {}; ignored", first_line(&e)));
            continue;
        }
        let mut kept = toml::Table::new();
        for (key, value) in entries {
            if section == "lsp"
                && key == "servers"
                && let toml::Value::Table(servers) = value
            {
                let mut kept_servers = toml::Table::new();
                for (srv_name, srv_val) in servers {
                    let toml::Value::Table(srv_fields) = srv_val else {
                        warnings.push(format!("config.toml: [lsp.servers.{srv_name}] is not a table; ignored"));
                        continue;
                    };
                    let mut kept_fields = toml::Table::new();
                    for (fk, fv) in srv_fields {
                        let mut single_field = toml::Table::new();
                        single_field.insert(fk.clone(), fv.clone());
                        match LspServerOverride::deserialize(single_field) {
                            Ok(_) => {
                                kept_fields.insert(fk, fv);
                            }
                            Err(e) => warnings.push(format!(
                                "config.toml: [lsp.servers.{srv_name}] {fk}: {}; ignored",
                                first_line(&e)
                            )),
                        }
                    }
                    kept_servers.insert(srv_name, toml::Value::Table(kept_fields));
                }
                kept.insert(key, toml::Value::Table(kept_servers));
                continue;
            }
            let mut single = toml::Table::new();
            single.insert(key.clone(), value.clone());
            match probe(&section, single) {
                Ok(()) => {
                    kept.insert(key, value);
                }
                Err(e) => warnings.push(format!("config.toml: [{section}] {key}: {}; ignored", first_line(&e))),
            }
        }
        clean.insert(section, toml::Value::Table(kept));
    }
    match Config::deserialize(clean) {
        Ok(cfg) => (cfg, warnings),
        Err(e) => {
            warnings.push(format!("config.toml ignored: {}", first_line(&e)));
            (Config::default(), warnings)
        }
    }
}

/// Deserializes a configuration holding only `[section]` with `entries`. Every field has a
/// default, so this fails only for an unknown section or key, or an invalid value.
fn probe(section: &str, entries: toml::Table) -> Result<(), toml::de::Error> {
    let mut t = toml::Table::new();
    t.insert(section.to_string(), toml::Value::Table(entries));
    Config::deserialize(t).map(|_| ())
}

/// `$VAR` if it is an absolute path, else the platform default under `$HOME`, then
/// `srcscope`. There is deliberately no fallback to the shared temp directory: another
/// local user could plant files there (for example a config whose editor command runs
/// as you). `env` looks up environment variables (injectable for tests).
fn app_dir(env: &dyn Fn(&str) -> Option<std::ffi::OsString>, var: &str, linux: &str, macos: &str) -> Option<PathBuf> {
    let absolute = |k: &str| env(k).map(PathBuf::from).filter(|p| p.is_absolute());
    let base = match absolute(var) {
        Some(p) => p,
        None => absolute("HOME")?.join(if cfg!(target_os = "macos") { macos } else { linux }),
    };
    Some(base.join("srcscope"))
}

fn process_env(k: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(k)
}

/// The user's home directory (`$HOME`), if set to an absolute path.
pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from).filter(|p| p.is_absolute())
}

pub fn config_dir() -> Option<PathBuf> {
    app_dir(&process_env, "XDG_CONFIG_HOME", ".config", "Library/Application Support")
}

pub fn cache_dir() -> Option<PathBuf> {
    app_dir(&process_env, "XDG_CACHE_HOME", ".cache", "Library/Caches")
}

pub fn state_dir() -> Option<PathBuf> {
    app_dir(&process_env, "XDG_STATE_HOME", ".local/state", "Library/Application Support")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_full_config() {
        let text = r#"
            [editor]
            command = "nvim -u NONE"
            [ui]
            theme = "tokyonight"
            tab_width = 8
            mouse = false
            [index]
            exclude = ["vendor/"]
            definition_macros = [{ pattern = "MY_FN*", arg = 0, kind = "Function" }]
            [performance]
            index_threads = 3
            [lsp]
            enabled = true
            trusted_prefixes = ["~/work"]
            request_timeout_ms = 8000
            [lsp.servers.clangd]
            command = "/usr/bin/clangd --background-index"
            disabled = false
        "#;
        let cfg: Config = toml::from_str(text).unwrap();
        assert_eq!(cfg.editor.command.as_deref(), Some("nvim -u NONE"));
        assert_eq!(cfg.ui.theme, "tokyonight");
        assert_eq!(cfg.ui.tab_width, 8);
        assert!(cfg.ui.sticky_headers);
        assert!(!cfg.ui.mouse);
        assert!(Config::default().ui.mouse, "mouse support is on by default");
        assert_eq!(cfg.index.exclude, vec!["vendor/"]);
        let rules = cfg.index.macro_rules();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].template, "{}");
        assert_eq!(cfg.performance.index_threads(), 3);
        assert!(cfg.lsp.enabled);
        assert_eq!(cfg.lsp.trusted_prefixes, vec!["~/work"]);
        assert_eq!(cfg.lsp.request_timeout(), Duration::from_millis(8000));
        assert_eq!(
            cfg.lsp.servers.get("clangd").and_then(|s| s.command.as_deref()),
            Some("/usr/bin/clangd --background-index")
        );
    }

    #[test]
    fn skips_only_the_invalid_parts_of_a_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[ui]\nthme = \"x\"\ntheme = \"tokyonight\"\ntab_width = \"four\"\nmouse = false\n\
             [future]\nflag = true\n[index]\nexclude = [\"vendor/\"]\nstray = 1\n",
        )
        .unwrap();
        let (cfg, warnings) = load(Some(&path));
        assert_eq!(cfg.ui.theme, "tokyonight", "valid keys next to an unknown one are kept");
        assert!(!cfg.ui.mouse);
        assert_eq!(cfg.ui.tab_width, 4, "an invalid value falls back to its default");
        assert_eq!(cfg.index.exclude, vec!["vendor/"]);
        assert_eq!(warnings.len(), 4, "{warnings:?}");
        for needle in ["[ui] thme", "[ui] tab_width", "[future]", "[index] stray"] {
            assert!(warnings.iter().any(|w| w.contains(needle)), "missing warning for {needle}: {warnings:?}");
        }

        let (cfg, warnings) = parse_tolerant("[ui\ntheme = 1");
        assert_eq!(cfg.ui.theme, "ansi");
        assert!(warnings[0].contains("config.toml ignored"), "{warnings:?}");
        let (_, warnings) = parse_tolerant("ui = 3\n");
        assert!(warnings[0].contains("not a [section]"), "{warnings:?}");
        let (cfg, warnings) = parse_tolerant("");
        assert!(warnings.is_empty());
        assert!(cfg.ui.mouse);

        // Nested [lsp.servers.*]: one bad key in one server must NOT drop other servers or valid keys.
        let (cfg, warnings) = parse_tolerant(
            "[lsp.servers.rust-analyzer]\ndisabled = true\n\
             [lsp.servers.clangd]\ncommand = \"/usr/bin/clangd\"\ntypo_key = 1\n",
        );
        assert!(cfg.lsp.servers["rust-analyzer"].disabled, "disabled=true must survive typo in sibling server");
        assert_eq!(cfg.lsp.servers["clangd"].command.as_deref(), Some("/usr/bin/clangd"));
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("typo_key"), "{warnings:?}");
    }

    #[test]
    fn config_file_is_optional_at_the_default_location() {
        assert_eq!(load_from(None, None).1, Vec::<String>::new(), "no config directory");
        let dir = tempfile::tempdir().unwrap();
        let (cfg, warnings) = load_from(None, Some(dir.path()));
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(cfg.ui.theme, "ansi");
        std::fs::write(dir.path().join("config.toml"), "[ui]\ntheme = \"tokyonight\"\n").unwrap();
        let (cfg, warnings) = load_from(None, Some(dir.path()));
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(cfg.ui.theme, "tokyonight", "config.toml in the config directory is read");
    }

    #[test]
    fn unusable_config_files_fall_back_to_defaults_with_a_warning() {
        let expect_warning = |(cfg, warnings): (Config, Vec<String>), needle: &str| {
            assert_eq!(cfg.ui.theme, "ansi", "defaults apply ({needle})");
            assert!(warnings.len() == 1 && warnings[0].contains(needle), "want {needle:?}: {warnings:?}");
        };
        // A directory where the file should be cannot be read.
        let unreadable = tempfile::tempdir().unwrap();
        let file = unreadable.path().join("config.toml");
        std::fs::create_dir(&file).unwrap();
        expect_warning(load_from(None, Some(unreadable.path())), &format!("cannot read {}", file.display()));
        expect_warning(load_from(Some(&file), None), &format!("cannot read {}", file.display()));
        // A TOML syntax error discards the whole file, even the settings before it.
        let broken = tempfile::tempdir().unwrap();
        std::fs::write(broken.path().join("config.toml"), "[ui]\ntheme = \"tokyonight\"\n[index\n").unwrap();
        expect_warning(load_from(None, Some(broken.path())), "config.toml ignored");
        // An explicit --config path must exist; the default file is no fallback.
        let valid = tempfile::tempdir().unwrap();
        std::fs::write(valid.path().join("config.toml"), "[ui]\ntheme = \"tokyonight\"\n").unwrap();
        let missing = valid.path().join("missing.toml");
        expect_warning(load_from(Some(&missing), Some(valid.path())), &format!("cannot read {}", missing.display()));
    }

    #[test]
    fn thread_budget_is_bounded() {
        let p = PerformanceConfig::default();
        assert!((1..=6).contains(&p.index_threads()));
        assert!((1..=4).contains(&p.interactive_threads()));
        assert!(p.sqlite_reader_conns() >= 2);
    }

    #[test]
    fn app_dirs_never_fall_back_to_the_shared_temp_dir() {
        let env = |vars: &'static [(&'static str, &'static str)]| {
            move |k: &str| vars.iter().find(|(n, _)| *n == k).map(|(_, v)| std::ffi::OsString::from(v))
        };
        let none = env(&[]);
        assert_eq!(app_dir(&none, "XDG_CONFIG_HOME", ".config", "Library/Application Support"), None);
        let relative = env(&[("XDG_CACHE_HOME", "cache"), ("HOME", "relative/home")]);
        assert_eq!(app_dir(&relative, "XDG_CACHE_HOME", ".cache", "Library/Caches"), None);
        let home = env(&[("HOME", "/h")]);
        let want = if cfg!(target_os = "macos") { "/h/Library/Caches/srcscope" } else { "/h/.cache/srcscope" };
        assert_eq!(app_dir(&home, "XDG_CACHE_HOME", ".cache", "Library/Caches"), Some(PathBuf::from(want)));
        let xdg = env(&[("HOME", "/h"), ("XDG_STATE_HOME", "/s")]);
        assert_eq!(app_dir(&xdg, "XDG_STATE_HOME", ".local/state", "x"), Some(PathBuf::from("/s/srcscope")));
    }
}
