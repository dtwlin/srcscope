//! User configuration (`$XDG_CONFIG_HOME/srcscope/config.toml`) and XDG paths.

use std::path::{Path, PathBuf};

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

/// Loads the config file. A missing file yields defaults; a malformed file yields
/// defaults plus an error message for the status bar. Without `$HOME` or
/// `$XDG_CONFIG_HOME` no config file is read (there is no safe default location).
pub fn load(path_override: Option<&Path>) -> (Config, Option<String>) {
    let path = match path_override {
        Some(p) => p.to_path_buf(),
        None => match config_dir() {
            Some(d) => d.join("config.toml"),
            None => return (Config::default(), None),
        },
    };
    match std::fs::read_to_string(&path) {
        Ok(text) => match toml::from_str::<Config>(&text) {
            Ok(cfg) => (cfg, None),
            Err(e) => {
                let first = e.to_string().lines().next().unwrap_or("parse error").to_string();
                (Config::default(), Some(format!("config.toml ignored: {first}")))
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && path_override.is_none() => (Config::default(), None),
        Err(e) => (Config::default(), Some(format!("cannot read {}: {e}", path.display()))),
    }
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
    }

    #[test]
    fn rejects_unknown_keys_with_message() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[ui]\nthme = \"x\"\n").unwrap();
        let (cfg, err) = load(Some(&path));
        assert_eq!(cfg.ui.theme, "ansi");
        assert!(err.unwrap().contains("config.toml ignored"));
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
