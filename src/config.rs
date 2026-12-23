//! User configuration (`$XDG_CONFIG_HOME/srcscope/config.toml`) and XDG paths.

use std::collections::HashMap;
use std::fmt;
use std::io::{self, Read};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Deserializer};
use zeroize::{Zeroize, Zeroizing};

use crate::model::{MacroRule, default_macro_rules};
use crate::util::{cpu_count, write_private_atomic};

pub const DEFAULT_GEMINI_BASE_URL: &str = "https://generativelanguage.googleapis.com";
pub const DEFAULT_CONTEXT_BUDGET_CHARS: usize = 28_000;
pub const MIN_CONTEXT_BUDGET_CHARS: usize = 4_000;
pub const MAX_CONTEXT_BUDGET_CHARS: usize = 120_000;
pub const DEFAULT_AI_TEMPERATURE: f32 = 0.2;
const API_KEY_CMD_TIMEOUT: Duration = Duration::from_secs(5);
const API_KEY_CMD_MAX_BYTES: usize = 4096;

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub editor: EditorConfig,
    pub ui: UiConfig,
    pub index: IndexConfig,
    pub performance: PerformanceConfig,
    pub lsp: LspConfig,
    pub ai: AiConfig,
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
    /// Render Markdown files (`.md`, `.markdown`, `.mdown`, `.mkd`) as formatted preview by
    /// default in the main code pane. Toggle at runtime: `Space M` or `:markdown`.
    pub markdown_preview: bool,
    /// Show the 1-row top application menu bar (`:menubar`).
    pub menu_bar: bool,
    /// Show minimal auto-hiding vertical scrollbars on overflowing panels and modals (`:scrollbars`).
    pub scrollbars: bool,
    /// Per-token/slot color overrides (e.g. `keyword = "#ff79c6 bold"`, `bg = "#101018"`).
    pub theme_overrides: HashMap<String, String>,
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
            markdown_preview: true,
            menu_bar: true,
            scrollbars: true,
            theme_overrides: HashMap::new(),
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
    /// Extra entry-point symbol names to surface in the Entry Points picker.
    pub entry_symbols: Vec<String>,
}

impl Default for IndexConfig {
    fn default() -> Self {
        IndexConfig {
            max_file_size_bytes: 2 * 1024 * 1024,
            exclude: Vec::new(),
            definition_macros: None,
            entry_symbols: Vec::new(),
        }
    }
}

impl IndexConfig {
    pub fn macro_rules(&self) -> Vec<MacroRule> {
        self.definition_macros.clone().unwrap_or_else(default_macro_rules)
    }

    /// Trimmed, deduplicated `[index] entry_symbols`, dropping empty or over-128-byte entries
    /// and capping at 64.
    pub fn normalized_entry_symbols(&self) -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for raw in &self.entry_symbols {
            let s = raw.trim();
            if s.is_empty() || s.len() > 128 {
                continue;
            }
            if seen.insert(s.to_string()) {
                out.push(s.to_string());
                if out.len() >= 64 {
                    break;
                }
            }
        }
        out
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

/// Where the active Gemini API key comes from, in precedence order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApiKeySource {
    Env,
    Command,
    Config,
    Missing,
}

impl ApiKeySource {
    pub fn label(self) -> &'static str {
        match self {
            ApiKeySource::Env => "env GEMINI_API_KEY",
            ApiKeySource::Command => "api_key_cmd",
            ApiKeySource::Config => "config.toml",
            ApiKeySource::Missing => "not set",
        }
    }
}

/// Gemini API settings (read only from user-global `config.toml` or `--config`).
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AiConfig {
    /// Gemini API key saved in user config (`0o600`). Prefer `GEMINI_API_KEY` or `api_key_cmd`.
    #[serde(default, deserialize_with = "deserialize_opt_secret")]
    pub api_key: Option<SecretString>,
    /// Direct `argv` command (tokenized via `shlex::split`, never a shell) that prints the
    /// API key to stdout. Runs off the UI thread with a 5s timeout.
    pub api_key_cmd: Option<String>,
    /// Selected Gemini model ID (no hardcoded default; pick via `Space m` / `:model`).
    pub model: Option<String>,
    /// Base URL for the Gemini REST API (default `https://generativelanguage.googleapis.com`).
    pub base_url: Option<String>,
    /// Allow plain `http://` for non-loopback `base_url` (e.g. trusted internal proxy).
    pub allow_insecure_http: bool,
    /// Character budget for Turn-1 code context (default 28_000, clamped 4_000..=120_000).
    pub context_budget_chars: usize,
    /// Sampling temperature (default 0.2, clamped 0.0..=2.0).
    pub temperature: f32,
    /// Optional cap on `generationConfig.maxOutputTokens`.
    pub max_output_tokens: Option<u32>,
}

impl Default for AiConfig {
    fn default() -> Self {
        AiConfig {
            api_key: None,
            api_key_cmd: None,
            model: None,
            base_url: None,
            allow_insecure_http: false,
            context_budget_chars: DEFAULT_CONTEXT_BUDGET_CHARS,
            temperature: DEFAULT_AI_TEMPERATURE,
            max_output_tokens: None,
        }
    }
}

impl Clone for AiConfig {
    fn clone(&self) -> Self {
        AiConfig {
            api_key: self.api_key.as_ref().map(|s| SecretString::from(s.expose_secret().to_owned())),
            api_key_cmd: self.api_key_cmd.clone(),
            model: self.model.clone(),
            base_url: self.base_url.clone(),
            allow_insecure_http: self.allow_insecure_http,
            context_budget_chars: self.context_budget_chars,
            temperature: self.temperature,
            max_output_tokens: self.max_output_tokens,
        }
    }
}

impl fmt::Debug for AiConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AiConfig")
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("api_key_cmd", &self.api_key_cmd)
            .field("model", &self.model)
            .field("base_url", &self.base_url)
            .field("allow_insecure_http", &self.allow_insecure_http)
            .field("context_budget_chars", &self.context_budget_chars)
            .field("temperature", &self.temperature)
            .field("max_output_tokens", &self.max_output_tokens)
            .finish()
    }
}

fn deserialize_opt_secret<'de, D>(de: D) -> Result<Option<SecretString>, D::Error>
where
    D: Deserializer<'de>,
{
    let opt = Option::<String>::deserialize(de)?;
    Ok(opt.and_then(|mut s| {
        let trimmed = s.trim().to_owned();
        s.zeroize();
        if trimmed.is_empty() { None } else { Some(SecretString::from(trimmed)) }
    }))
}

impl AiConfig {
    pub fn clamped_context_budget(&self) -> usize {
        self.context_budget_chars.clamp(MIN_CONTEXT_BUDGET_CHARS, MAX_CONTEXT_BUDGET_CHARS)
    }

    pub fn clamped_temperature(&self) -> f32 {
        if self.temperature.is_finite() { self.temperature.clamp(0.0, 2.0) } else { DEFAULT_AI_TEMPERATURE }
    }

    pub fn effective_base_url(&self) -> Result<String, String> {
        let raw = self.base_url.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or(DEFAULT_GEMINI_BASE_URL);
        validate_base_url(raw, self.allow_insecure_http)
    }

    pub fn has_saved_key(&self) -> bool {
        self.api_key.as_ref().is_some_and(|s| !s.expose_secret().trim().is_empty())
    }

    pub fn has_key_cmd(&self) -> bool {
        self.api_key_cmd.as_deref().is_some_and(|s| !s.trim().is_empty())
    }

    pub fn key_source(&self) -> ApiKeySource {
        let env = std::env::var("GEMINI_API_KEY").ok();
        let src = self.key_source_with_env(env.as_deref());
        if let Some(mut s) = env {
            s.zeroize();
        }
        src
    }

    pub fn key_source_with_env(&self, env_key: Option<&str>) -> ApiKeySource {
        if env_key.is_some_and(|s| !s.trim().is_empty()) {
            ApiKeySource::Env
        } else if self.has_key_cmd() {
            ApiKeySource::Command
        } else if self.has_saved_key() {
            ApiKeySource::Config
        } else {
            ApiKeySource::Missing
        }
    }

    /// Masked tail of the saved key (`••••a1b2`), never exposing the full secret.
    pub fn saved_key_hint(&self) -> Option<String> {
        let s = self.api_key.as_ref()?.expose_secret().trim();
        if s.is_empty() {
            return None;
        }
        let chars: Vec<char> = s.chars().collect();
        if chars.len() <= 4 {
            Some("••••".into())
        } else {
            let tail: String = chars[chars.len() - 4..].iter().collect();
            Some(format!("••••{tail}"))
        }
    }

    /// Resolves the active Gemini API key (`GEMINI_API_KEY` > `api_key_cmd` > `config.toml`).
    /// Call off the UI thread because `api_key_cmd` may spawn a subprocess (5s timeout).
    pub fn resolve_api_key(&self) -> Result<Option<(SecretString, ApiKeySource)>, String> {
        self.resolve_api_key_cancellable(None)
    }

    /// Like [`Self::resolve_api_key`], aborting `api_key_cmd` promptly when `cancel` is raised.
    pub fn resolve_api_key_cancellable(
        &self,
        cancel: Option<&AtomicBool>,
    ) -> Result<Option<(SecretString, ApiKeySource)>, String> {
        let env = std::env::var("GEMINI_API_KEY").ok();
        let res = self.resolve_api_key_with_env_cancellable(env.as_deref(), cancel);
        if let Some(mut s) = env {
            s.zeroize();
        }
        res
    }

    pub fn resolve_api_key_with_env(
        &self,
        env_key: Option<&str>,
    ) -> Result<Option<(SecretString, ApiKeySource)>, String> {
        self.resolve_api_key_with_env_cancellable(env_key, None)
    }

    pub fn resolve_api_key_with_env_cancellable(
        &self,
        env_key: Option<&str>,
        cancel: Option<&AtomicBool>,
    ) -> Result<Option<(SecretString, ApiKeySource)>, String> {
        if let Some(v) = env_key.map(str::trim).filter(|s| !s.is_empty()) {
            return Ok(Some((SecretString::from(v.to_owned()), ApiKeySource::Env)));
        }
        if let Some(cmd) = self.api_key_cmd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let key = run_api_key_cmd_cancellable(cmd, cancel)?;
            return Ok(Some((key, ApiKeySource::Command)));
        }
        if let Some(saved) = &self.api_key {
            let v = saved.expose_secret().trim();
            if !v.is_empty() {
                return Ok(Some((SecretString::from(v.to_owned()), ApiKeySource::Config)));
            }
        }
        Ok(None)
    }

    /// Resolves the active model ID (`--ai-model` > `SRCSCOPE_AI_MODEL` > `config.toml`).
    pub fn resolve_model(&self, cli_model: Option<&str>) -> Result<Option<String>, String> {
        let env = std::env::var("SRCSCOPE_AI_MODEL").ok();
        self.resolve_model_with_env(cli_model, env.as_deref())
    }

    pub fn resolve_model_with_env(
        &self,
        cli_model: Option<&str>,
        env_model: Option<&str>,
    ) -> Result<Option<String>, String> {
        let chosen = cli_model
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| env_model.map(str::trim).filter(|s| !s.is_empty()))
            .or_else(|| self.model.as_deref().map(str::trim).filter(|s| !s.is_empty()));
        match chosen {
            Some(raw) => normalize_model_id(raw).map(Some),
            None => Ok(None),
        }
    }
}

/// Validates and normalizes a Gemini model ID, stripping an optional `models/` prefix.
/// Enforces `^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$` and rejects `..` to prevent URL path
/// traversal or query injection.
pub fn normalize_model_id(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let stripped = trimmed.strip_prefix("models/").unwrap_or(trimmed);
    if stripped.is_empty() {
        return Err("model ID cannot be empty".into());
    }
    if stripped.len() > 128 {
        return Err("model ID is too long (max 128 chars)".into());
    }
    let bytes = stripped.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() {
        return Err(format!("invalid model ID '{stripped}': must start with a letter or digit"));
    }
    if !bytes.iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')) || stripped.contains("..") {
        return Err(format!("invalid model ID '{stripped}': allowed characters are A-Z, a-z, 0-9, '.', '_', '-'"));
    }
    Ok(stripped.to_string())
}

/// Validates a Gemini API base URL, rejecting non-HTTP(S) schemes, embedded credentials,
/// query strings (e.g. `?key=`), fragments, and non-loopback plain HTTP unless permitted.
pub fn validate_base_url(raw: &str, allow_insecure_http: bool) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("base_url cannot be empty".into());
    }
    let parsed = url::Url::parse(trimmed).map_err(|e| format!("invalid base_url: {e}"))?;
    match parsed.scheme() {
        "https" => {}
        "http" => {
            let host = parsed.host_str().ok_or_else(|| "base_url is missing a host".to_string())?;
            if !allow_insecure_http && !is_loopback_host(host) {
                return Err("non-loopback base_url must use https:// (or set allow_insecure_http = true)".into());
            }
        }
        other => return Err(format!("unsupported base_url scheme '{other}' (expected https:// or http://)")),
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("base_url must not contain embedded credentials".into());
    }
    if parsed.query().is_some() {
        return Err("base_url must not contain a query string (use x-goog-api-key header, never ?key=)".into());
    }
    if parsed.fragment().is_some() {
        return Err("base_url must not contain a URL fragment".into());
    }
    if parsed.host_str().is_none() {
        return Err("base_url is missing a host".into());
    }
    Ok(trimmed.trim_end_matches('/').to_string())
}

pub fn is_loopback_host(host: &str) -> bool {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if bare.eq_ignore_ascii_case("localhost") {
        return true;
    }
    bare.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Executes `api_key_cmd` directly (no shell), capped at 4 KiB stdout and 5s wall-clock time,
/// killing the entire process group on timeout or cancellation. Stderr is discarded and stdout
/// is never logged.
pub fn run_api_key_cmd(cmd_line: &str) -> Result<SecretString, String> {
    run_api_key_cmd_cancellable(cmd_line, None)
}

/// Like [`run_api_key_cmd`], aborting promptly when `cancel` is set to `true`.
pub fn run_api_key_cmd_cancellable(cmd_line: &str, cancel: Option<&AtomicBool>) -> Result<SecretString, String> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err("api_key_cmd cancelled".into());
    }
    let tokens = shlex::split(cmd_line).ok_or_else(|| "api_key_cmd has unmatched quotes".to_string())?;
    let (prog, args) = tokens.split_first().ok_or_else(|| "api_key_cmd is empty".to_string())?;
    let mut cmd = Command::new(prog);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().map_err(|e| format!("api_key_cmd '{prog}' failed to start: {e}"))?;
    let mut stdout = child.stdout.take().ok_or_else(|| {
        kill_api_key_tree(&mut child);
        "api_key_cmd stdout unavailable".to_string()
    })?;
    let (out_tx, out_rx) = std::sync::mpsc::sync_channel::<io::Result<Zeroizing<Vec<u8>>>>(1);
    std::thread::spawn(move || {
        let mut buf = Zeroizing::new(Vec::new());
        let res = (&mut stdout).take(API_KEY_CMD_MAX_BYTES as u64 + 1).read_to_end(&mut buf).map(|_| buf);
        let _ = out_tx.send(res);
    });

    // Keep `child` unreaped until stdout hits EOF (or timeout/cancel fires) so its Unix process
    // group stays reserved and `kill_api_key_tree` terminates any grandchild holding stdout open.
    let deadline = Instant::now() + API_KEY_CMD_TIMEOUT;
    let mut out_res: Option<io::Result<Zeroizing<Vec<u8>>>> = None;
    let status = loop {
        if out_res.is_none()
            && let Ok(v) = out_rx.try_recv()
        {
            if let Ok(ref bytes) = v
                && bytes.len() > API_KEY_CMD_MAX_BYTES
            {
                kill_api_key_tree(&mut child);
                return Err("api_key_cmd output exceeded 4 KiB limit".into());
            }
            out_res = Some(v);
        }
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            kill_api_key_tree(&mut child);
            return Err("api_key_cmd cancelled".into());
        }
        if Instant::now() >= deadline {
            kill_api_key_tree(&mut child);
            return Err("api_key_cmd timed out after 5s".into());
        }
        if out_res.is_some() {
            match child.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) => {}
                Err(e) => {
                    kill_api_key_tree(&mut child);
                    return Err(format!("api_key_cmd wait error: {e}"));
                }
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    };

    let raw = out_res
        .ok_or_else(|| "api_key_cmd stdout unavailable".to_string())?
        .map_err(|e| format!("api_key_cmd read error: {e}"))?;
    if raw.len() > API_KEY_CMD_MAX_BYTES {
        return Err("api_key_cmd output exceeded 4 KiB limit".into());
    }
    if !status.success() {
        return Err(format!("api_key_cmd exited with status {}", status.code().unwrap_or(-1)));
    }
    let text = match std::str::from_utf8(&raw) {
        Ok(s) => s,
        Err(_) => return Err("api_key_cmd output was not valid UTF-8".to_string()),
    };
    let trimmed = text.lines().next().unwrap_or("").trim().to_owned();
    if trimmed.is_empty() {
        return Err("api_key_cmd produced an empty key".into());
    }
    Ok(SecretString::from(trimmed))
}

fn kill_api_key_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        if let Ok(pgid) = libc::pid_t::try_from(child.id())
            && pgid > 0
        {
            // SAFETY: `child` was spawned with `process_group(0)` and has not been reaped yet.
            unsafe {
                libc::killpg(pgid, libc::SIGKILL);
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Zeroizes all string values inside a `toml::Value` tree (used for tables holding `[ai].api_key`).
pub fn zeroize_toml_value(val: &mut toml::Value) {
    match val {
        toml::Value::String(s) => s.zeroize(),
        toml::Value::Array(arr) => {
            for item in arr {
                zeroize_toml_value(item);
            }
        }
        toml::Value::Table(tbl) => zeroize_toml_table(tbl),
        _ => {}
    }
}

fn zeroize_toml_table(tbl: &mut toml::Table) {
    for (_, v) in tbl.iter_mut() {
        zeroize_toml_value(v);
    }
}

struct ZeroizeTable(toml::Table);

impl Drop for ZeroizeTable {
    fn drop(&mut self) {
        zeroize_toml_table(&mut self.0);
    }
}

/// Active config file path (`--config PATH` if set, else `$XDG_CONFIG_HOME/srcscope/config.toml`).
pub fn active_config_path(path_override: Option<&Path>) -> Option<PathBuf> {
    match path_override {
        Some(p) => Some(p.to_path_buf()),
        None => config_dir().map(|d| d.join("config.toml")),
    }
}

/// Directory containing custom `<name>.toml` themes (sibling of `--config PATH` when set,
/// else `$XDG_CONFIG_HOME/srcscope/themes`).
pub fn themes_dir(path_override: Option<&Path>) -> Option<PathBuf> {
    match path_override {
        Some(p) => p.parent().filter(|d| !d.as_os_str().is_empty()).map(|d| d.join("themes")),
        None => config_dir().map(|d| d.join("themes")),
    }
}

/// Patches only the requested `(section, key, value)` entries in `path` and writes atomically
/// with mode `0o600`. Existing unrelated sections and keys (such as `[ai].api_key` when saving
/// `[ai].model`) are preserved untouched. Fails rather than overwriting a syntactically invalid file.
pub fn patch_toml_file(path: &Path, edits: &[(&str, &str, Option<toml::Value>)]) -> io::Result<()> {
    let mut table = ZeroizeTable(match std::fs::read_to_string(path) {
        Ok(mut text) => {
            // Never embed the full `toml::de::Error` Display (which includes verbatim source
            // lines and could expose `[ai].api_key` in UI toasts or `--log-file`).
            let parsed = text.parse::<toml::Table>().map_err(|e| {
                io::Error::new(io::ErrorKind::InvalidData, format!("invalid TOML syntax: {}", e.message()))
            });
            text.zeroize();
            parsed?
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => toml::Table::new(),
        Err(e) => return Err(e),
    });
    for (section, key, val) in edits {
        match val {
            Some(v) => {
                let entry =
                    table.0.entry((*section).to_string()).or_insert_with(|| toml::Value::Table(toml::Table::new()));
                let toml::Value::Table(sec) = entry else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("config key '{section}' is not a table"),
                    ));
                };
                if let Some(mut old) = sec.insert((*key).to_string(), v.clone()) {
                    zeroize_toml_value(&mut old);
                }
            }
            None => {
                if let Some(toml::Value::Table(sec)) = table.0.get_mut(*section) {
                    if let Some(mut old) = sec.remove(*key) {
                        zeroize_toml_value(&mut old);
                    }
                    if sec.is_empty() {
                        table.0.remove(*section);
                    }
                }
            }
        }
    }
    let mut serialized =
        toml::to_string_pretty(&table.0).map_err(|_| io::Error::other("could not serialize config.toml"))?;
    let res = write_private_atomic(path, serialized.as_bytes());
    serialized.zeroize();
    res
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
        Ok(mut text) => {
            let res = parse_tolerant(&text);
            text.zeroize();
            res
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && path_override.is_none() => {
            (Config::default(), Vec::new())
        }
        Err(e) => (Config::default(), vec![format!("cannot read {}: {e}", path.display())]),
    }
}

/// Parses configuration text, keeping every valid setting (see [`load`]).
pub fn parse_tolerant(text: &str) -> (Config, Vec<String>) {
    let err_msg = |e: &toml::de::Error| e.message().lines().next().unwrap_or("invalid").trim().to_string();
    let table = match text.parse::<toml::Table>() {
        Ok(t) => ZeroizeTable(t),
        Err(e) => return (Config::default(), vec![format!("config.toml ignored: {}", err_msg(&e))]),
    };
    let mut warnings = Vec::new();
    let mut clean = ZeroizeTable(toml::Table::new());
    for (section, value) in &table.0 {
        let toml::Value::Table(entries) = value else {
            warnings.push(format!("config.toml: `{section}` is not a [section]; ignored"));
            continue;
        };
        if let Err(e) = probe(section, toml::Table::new()) {
            warnings.push(format!("config.toml: [{section}]: {}; ignored", err_msg(&e)));
            continue;
        }
        let mut kept = ZeroizeTable(toml::Table::new());
        for (key, value) in entries {
            if section == "ui"
                && key == "theme_overrides"
                && let toml::Value::Table(overrides) = value
            {
                let mut kept_ov = toml::Table::new();
                for (ok, ov) in overrides {
                    if let toml::Value::String(s) = ov {
                        kept_ov.insert(ok.clone(), toml::Value::String(s.clone()));
                    } else {
                        warnings.push(format!("config.toml: [ui.theme_overrides] {ok}: expected string; ignored"));
                    }
                }
                kept.0.insert(key.clone(), toml::Value::Table(kept_ov));
                continue;
            }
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
                                kept_fields.insert(fk.clone(), fv.clone());
                            }
                            Err(e) => warnings
                                .push(format!("config.toml: [lsp.servers.{srv_name}] {fk}: {}; ignored", err_msg(&e))),
                        }
                    }
                    kept_servers.insert(srv_name.clone(), toml::Value::Table(kept_fields));
                }
                kept.0.insert(key.clone(), toml::Value::Table(kept_servers));
                continue;
            }
            if section == "ai" && key == "api_key" {
                match value {
                    toml::Value::String(_) => {
                        kept.0.insert(key.clone(), value.clone());
                    }
                    _ => warnings.push("config.toml: [ai] api_key: invalid type, expected a string; ignored".into()),
                }
                continue;
            }
            let mut single = toml::Table::new();
            single.insert(key.clone(), value.clone());
            match probe(section, single) {
                Ok(()) => {
                    kept.0.insert(key.clone(), value.clone());
                }
                Err(e) => warnings.push(format!("config.toml: [{section}] {key}: {}; ignored", err_msg(&e))),
            }
        }
        clean.0.insert(section.clone(), toml::Value::Table(std::mem::take(&mut kept.0)));
    }
    match Config::deserialize(std::mem::take(&mut clean.0)) {
        Ok(mut cfg) => {
            if let Some(m) = cfg.ai.model.clone() {
                match normalize_model_id(&m) {
                    Ok(norm) => cfg.ai.model = Some(norm),
                    Err(e) => {
                        warnings.push(format!("config.toml: [ai] model: {e}; ignored"));
                        cfg.ai.model = None;
                    }
                }
            }
            if let Some(u) = cfg.ai.base_url.clone() {
                if u.trim().is_empty() {
                    cfg.ai.base_url = None;
                } else if let Err(e) = validate_base_url(&u, cfg.ai.allow_insecure_http) {
                    // Fail closed: retain the invalid `base_url` so `effective_base_url()`
                    // blocks AI calls rather than silently falling back to the public endpoint.
                    warnings.push(format!("config.toml: [ai] base_url: {e} (AI requests blocked until fixed)"));
                }
            }
            (cfg, warnings)
        }
        Err(e) => {
            warnings.push(format!("config.toml ignored: {}", err_msg(&e)));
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

    #[test]
    fn entry_symbols_parse_normalize_and_warn_on_wrong_type() {
        let long = "x".repeat(129);
        let toml_text = format!(
            "[index]\nentry_symbols = [\"  Reset_Handler  \", \"\", \"{long}\", \"boot_main\", \"boot_main\"]\n"
        );
        let (cfg, warnings) = parse_tolerant(&toml_text);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(cfg.index.normalized_entry_symbols(), vec!["Reset_Handler", "boot_main"]);

        // Cap at 64 symbols.
        let many: Vec<String> = (0..80).map(|i| format!("\"fn_{i}\"")).collect();
        let (cfg_many, warnings_many) = parse_tolerant(&format!("[index]\nentry_symbols = [{}]\n", many.join(", ")));
        assert!(warnings_many.is_empty(), "{warnings_many:?}");
        assert_eq!(cfg_many.index.normalized_entry_symbols().len(), 64);

        // Wrong type warns without discarding sibling keys.
        let (cfg_bad, warnings_bad) = parse_tolerant("[ui]\ntheme = \"nord\"\n[index]\nentry_symbols = 123\n");
        assert_eq!(cfg_bad.ui.theme, "nord");
        assert!(cfg_bad.index.entry_symbols.is_empty());
        assert_eq!(warnings_bad.len(), 1);
        assert!(warnings_bad[0].contains("entry_symbols"), "{warnings_bad:?}");
    }

    #[test]
    fn ai_config_clamps_hints_and_key_precedence() {
        let mut ai = AiConfig::default();
        assert_eq!(ai.key_source_with_env(None), ApiKeySource::Missing);
        assert_eq!(ai.saved_key_hint(), None);
        assert!(ai.resolve_api_key_with_env(None).unwrap().is_none());

        ai.api_key = Some(SecretString::from("abcd".to_string()));
        assert_eq!(ai.saved_key_hint().as_deref(), Some("••••"));
        assert_eq!(ai.key_source_with_env(None), ApiKeySource::Config);
        let (k, src) = ai.resolve_api_key_with_env(None).unwrap().unwrap();
        assert_eq!((k.expose_secret(), src), ("abcd", ApiKeySource::Config));

        ai.api_key = Some(SecretString::from("AIzaSySecret9876".to_string()));
        assert_eq!(ai.saved_key_hint().as_deref(), Some("••••9876"));

        #[cfg(unix)]
        {
            ai.api_key_cmd = Some("/bin/echo cmd-key-123".into());
            assert_eq!(ai.key_source_with_env(None), ApiKeySource::Command);
            let (k, src) = ai.resolve_api_key_with_env(None).unwrap().unwrap();
            assert_eq!((k.expose_secret(), src), ("cmd-key-123", ApiKeySource::Command));
        }

        // Env always wins over api_key_cmd and config.toml.
        assert_eq!(ai.key_source_with_env(Some("env-key-999")), ApiKeySource::Env);
        let (k, src) = ai.resolve_api_key_with_env(Some("  env-key-999 \n")).unwrap().unwrap();
        assert_eq!((k.expose_secret(), src), ("env-key-999", ApiKeySource::Env));

        // Temperature NaN/Inf/bounds and context budget clamping.
        ai.temperature = f32::NAN;
        assert_eq!(ai.clamped_temperature(), DEFAULT_AI_TEMPERATURE);
        ai.temperature = f32::INFINITY;
        assert_eq!(ai.clamped_temperature(), DEFAULT_AI_TEMPERATURE);
        ai.temperature = -5.0;
        assert_eq!(ai.clamped_temperature(), 0.0);
        ai.temperature = 9.0;
        assert_eq!(ai.clamped_temperature(), 2.0);
        ai.context_budget_chars = 1;
        assert_eq!(ai.clamped_context_budget(), MIN_CONTEXT_BUDGET_CHARS);
        ai.context_budget_chars = usize::MAX;
        assert_eq!(ai.clamped_context_budget(), MAX_CONTEXT_BUDGET_CHARS);

        // PerformanceConfig 64-thread cap.
        let perf = PerformanceConfig {
            index_threads: 500,
            interactive_threads: 500,
            grep_threads: 500,
            sqlite_reader_conns: 500,
        };
        assert_eq!(perf.index_threads(), 64);
        assert_eq!(perf.interactive_threads(), 64);
        assert_eq!(perf.grep_threads(), 64);
        assert_eq!(perf.sqlite_reader_conns(), 64);

        // Debug redacts saved API key.
        let dbg = format!("{ai:?}");
        assert!(dbg.contains("[REDACTED]"));
        assert!(!dbg.contains("AIzaSySecret9876"));
    }

    #[cfg(unix)]
    #[test]
    fn api_key_cmd_enforces_no_shell_size_cap_exit_status_utf8_and_cancel() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();

        // 1. Shell metacharacters are passed verbatim (no shell expansion or command chaining).
        let key = run_api_key_cmd("/bin/echo 'key; echo pwned'").unwrap();
        assert_eq!(key.expose_secret(), "key; echo pwned");
        let literal = run_api_key_cmd("/bin/echo $(id)").unwrap();
        assert_eq!(literal.expose_secret(), "$(id)");

        // 2. Output exceeding 4 KiB is rejected and process group is terminated promptly.
        let big = dir.path().join("big-key.sh");
        std::fs::write(&big, "#!/bin/sh\nhead -c 8192 /dev/zero | tr '\\0' 'A'\n").unwrap();
        std::fs::set_permissions(&big, std::fs::Permissions::from_mode(0o755)).unwrap();
        let err = run_api_key_cmd(big.to_str().unwrap()).unwrap_err();
        assert!(err.contains("4 KiB"), "{err}");

        // 3. Non-zero exit status is rejected even when stdout contains text.
        let fail = dir.path().join("fail-key.sh");
        std::fs::write(&fail, "#!/bin/sh\necho leaked-key\nexit 7\n").unwrap();
        std::fs::set_permissions(&fail, std::fs::Permissions::from_mode(0o755)).unwrap();
        let err = run_api_key_cmd(fail.to_str().unwrap()).unwrap_err();
        assert!(err.contains("exited with status 7"), "{err}");
        assert!(!err.contains("leaked-key"), "{err}");

        // 4. Non-UTF-8 stdout is rejected.
        let bad_utf8 = dir.path().join("bad-utf8.sh");
        std::fs::write(&bad_utf8, "#!/bin/sh\nprintf '\\377\\376'\n").unwrap();
        std::fs::set_permissions(&bad_utf8, std::fs::Permissions::from_mode(0o755)).unwrap();
        let err = run_api_key_cmd(bad_utf8.to_str().unwrap()).unwrap_err();
        assert!(err.contains("UTF-8"), "{err}");

        // 5. Empty output, unmatched quotes, empty cmd, missing binary, and pre-cancellation.
        let empty = dir.path().join("empty.sh");
        std::fs::write(&empty, "#!/bin/sh\nprintf '   \\n'\n").unwrap();
        std::fs::set_permissions(&empty, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(run_api_key_cmd(empty.to_str().unwrap()).unwrap_err().contains("empty key"));
        assert!(run_api_key_cmd("/bin/echo 'unterminated").unwrap_err().contains("unmatched quotes"));
        assert!(run_api_key_cmd("   ").unwrap_err().contains("empty"));
        assert!(run_api_key_cmd("/nonexistent/srcscope-key-helper").unwrap_err().contains("failed to start"));
        let cancelled = AtomicBool::new(true);
        assert!(run_api_key_cmd_cancellable("/bin/echo ok", Some(&cancelled)).unwrap_err().contains("cancelled"));
    }

    #[test]
    fn patch_toml_file_and_parse_tolerant_edge_cases() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");

        // Non-table section causes error without clobbering the file.
        std::fs::write(&path, "ai = 42\n").unwrap();
        let err = patch_toml_file(&path, &[("ai", "model", Some(toml::Value::String("gemini-2.5-flash".into())))])
            .unwrap_err();
        assert!(err.to_string().contains("not a table"), "{err}");

        // Syntax error message must never echo verbatim secret lines.
        std::fs::write(&path, "[ai]\napi_key = \"AIzaSUPERSECRET12345\"\nbroken = [\n").unwrap();
        let err = patch_toml_file(&path, &[("ui", "theme", Some(toml::Value::String("ansi".into())))]).unwrap_err();
        assert!(!err.to_string().contains("AIzaSUPERSECRET12345"), "{err}");

        // Setting then removing the last key removes the empty section table cleanly.
        let fresh = dir.path().join("fresh.toml");
        patch_toml_file(&fresh, &[("ai", "model", Some(toml::Value::String("gemini-2.5-flash".into())))]).unwrap();
        patch_toml_file(&fresh, &[("ai", "model", None)]).unwrap();
        assert_eq!(std::fs::read_to_string(&fresh).unwrap().trim(), "");

        // Tolerant parser warnings for theme_overrides, lsp.servers non-table, api_key non-string,
        // invalid model ID, and fail-closed invalid base_url retention.
        let (cfg, warnings) = parse_tolerant(
            "[ui.theme_overrides]\nkeyword = \"#ff0000\"\nbad = 123\n\
             [lsp.servers]\nclangd = \"not-a-table\"\n\
             [ai]\napi_key = 999\nmodel = \"bad/model/..\"\nbase_url = \"http://evil.example.com\"\n",
        );
        assert_eq!(cfg.ui.theme_overrides.get("keyword").map(String::as_str), Some("#ff0000"));
        assert!(cfg.ai.api_key.is_none());
        assert!(cfg.ai.model.is_none());
        assert!(cfg.ai.effective_base_url().is_err(), "invalid base_url must remain fail-closed");
        assert_eq!(warnings.len(), 5, "{warnings:?}");
    }
}
