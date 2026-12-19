//! Unified, single-scrollable Options/Settings modal (`:ai-config`, `:settings`, `:options`,
//! or `S` in `AiPanel`).
//!
//! - `config.toml` fields edit inside a draft buffer and are applied + atomically patched
//!   (`0o600`, respecting `--config PATH`) only when the user invokes `Save & Apply` (`Ctrl-s`
//!   or clicking the button). Env-sourced `GEMINI_API_KEY` is never written to disk unless the
//!   user explicitly enters a new key into the masked API key field.
//! - Workspace Trust (`trusted_workspaces.json`) and Repo AI Consent (`ai_consent.json`) live
//!   in separate state files and are exposed as visually separated immediate action buttons so
//!   `Esc` never leaves ambiguous half-saved state.

use std::fmt;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use secrecy::SecretString;
use zeroize::{Zeroize, Zeroizing};

use super::ai::TextInput;
use super::mouse::{HitTarget, Region};
use super::{App, Level, Overlay};
use crate::config::{
    ApiKeySource, Config, DEFAULT_GEMINI_BASE_URL, MAX_CONTEXT_BUDGET_CHARS, MIN_CONTEXT_BUDGET_CHARS,
    normalize_model_id, patch_toml_file, validate_base_url, zeroize_toml_value,
};
use crate::editor;
use crate::tui::theme::{ColorMode, THEME_NAMES};

const COLOR_MODES: [&str; 4] = ["auto", "truecolor", "256", "ansi16"];
const MAX_FIELD_BYTES: usize = 512;

/// Every selectable row in the single scrollable settings modal (section headers are drawn
/// automatically between groups).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingField {
    // AI / Gemini
    ApiKey,
    ClearSavedKey,
    Model,
    BaseUrl,
    AllowInsecureHttp,
    ApiKeyCmd,
    ContextBudget,
    Temperature,
    MaxOutputTokens,
    // Appearance
    Theme,
    ColorMode,
    Mouse,
    StickyHeaders,
    RelativeLineNumbers,
    TabWidth,
    MarkdownPreview,
    MenuBar,
    Scrollbars,
    // Editor
    EditorCommand,
    EditorDetached,
    // LSP
    LspEnabled,
    // Workspace State (immediate — separate from config.toml)
    WorkspaceTrust,
    RepoAiConsent,
}

impl SettingField {
    pub const ALL: [SettingField; 23] = [
        SettingField::ApiKey,
        SettingField::ClearSavedKey,
        SettingField::Model,
        SettingField::BaseUrl,
        SettingField::AllowInsecureHttp,
        SettingField::ApiKeyCmd,
        SettingField::ContextBudget,
        SettingField::Temperature,
        SettingField::MaxOutputTokens,
        SettingField::Theme,
        SettingField::ColorMode,
        SettingField::Mouse,
        SettingField::StickyHeaders,
        SettingField::RelativeLineNumbers,
        SettingField::TabWidth,
        SettingField::MarkdownPreview,
        SettingField::MenuBar,
        SettingField::Scrollbars,
        SettingField::EditorCommand,
        SettingField::EditorDetached,
        SettingField::LspEnabled,
        SettingField::WorkspaceTrust,
        SettingField::RepoAiConsent,
    ];

    pub fn section_before(self) -> Option<&'static str> {
        match self {
            SettingField::ApiKey => Some("AI / Gemini (config.toml)"),
            SettingField::Theme => Some("Appearance (config.toml)"),
            SettingField::EditorCommand => Some("Editor (config.toml)"),
            SettingField::LspEnabled => Some("Language Servers (config.toml)"),
            SettingField::WorkspaceTrust => Some("Workspace State (immediate — separate state files)"),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            SettingField::ApiKey => "Gemini API key",
            SettingField::ClearSavedKey => "Saved key action",
            SettingField::Model => "Model (Enter: pick)",
            SettingField::BaseUrl => "Base URL",
            SettingField::AllowInsecureHttp => "Allow insecure HTTP",
            SettingField::ApiKeyCmd => "API key command",
            SettingField::ContextBudget => "Context budget (chars)",
            SettingField::Temperature => "Temperature (0.0-2.0)",
            SettingField::MaxOutputTokens => "Max output tokens",
            SettingField::Theme => "Theme",
            SettingField::ColorMode => "Color mode",
            SettingField::Mouse => "Mouse support",
            SettingField::StickyHeaders => "Sticky scope headers",
            SettingField::RelativeLineNumbers => "Relative line numbers",
            SettingField::TabWidth => "Tab width (1-16)",
            SettingField::MarkdownPreview => "Markdown preview",
            SettingField::MenuBar => "Menu bar",
            SettingField::Scrollbars => "Scrollbars",
            SettingField::EditorCommand => "Editor command",
            SettingField::EditorDetached => "Detached GUI editor",
            SettingField::LspEnabled => "LSP enabled",
            SettingField::WorkspaceTrust => "Workspace LSP trust",
            SettingField::RepoAiConsent => "Repo AI consent",
        }
    }

    pub fn is_text(self) -> bool {
        matches!(
            self,
            SettingField::ApiKey
                | SettingField::BaseUrl
                | SettingField::ApiKeyCmd
                | SettingField::ContextBudget
                | SettingField::Temperature
                | SettingField::MaxOutputTokens
                | SettingField::TabWidth
                | SettingField::EditorCommand
        )
    }

    pub fn is_masked(self) -> bool {
        self == SettingField::ApiKey
    }
}

/// Draft state for the unified single-scrollable Settings modal.
/// Automatically zeroizes `api_key_draft` on drop and redacts it in `Debug` output.
#[derive(Clone)]
pub struct SettingsState {
    pub sel: usize,
    pub scroll: usize,
    pub manual_scroll: bool,
    pub editing: bool,
    pub error: Option<String>,
    // AI / Gemini drafts
    pub api_key_draft: TextInput,
    pub clear_saved_key: bool,
    pub had_saved_key: bool,
    pub saved_key_hint: Option<String>,
    pub key_source: ApiKeySource,
    pub model: TextInput,
    pub base_url: TextInput,
    pub allow_insecure_http: bool,
    pub api_key_cmd: TextInput,
    pub context_budget: TextInput,
    pub temperature: TextInput,
    pub max_output_tokens: TextInput,
    // Appearance drafts
    pub themes: Vec<String>,
    pub theme_idx: usize,
    pub theme_dirty: bool,
    pub color_mode_idx: usize,
    pub color_mode_dirty: bool,
    pub mouse: bool,
    pub sticky_headers: bool,
    pub relative_line_numbers: bool,
    pub tab_width: TextInput,
    pub markdown_preview: bool,
    pub menu_bar: bool,
    pub scrollbars: bool,
    // Editor drafts
    pub editor_command: TextInput,
    pub editor_detached: bool,
    // LSP draft
    pub lsp_enabled: bool,
    // Original snapshot values for targeted diff-patching.
    orig_model: Option<String>,
    orig_base_url: Option<String>,
    orig_allow_insecure_http: bool,
    orig_api_key_cmd: Option<String>,
    orig_context_budget: usize,
    orig_temperature: String,
    orig_max_output_tokens: Option<u32>,
    orig_theme: String,
    orig_color_mode: String,
    orig_mouse: bool,
    orig_sticky_headers: bool,
    orig_relative_line_numbers: bool,
    orig_tab_width: usize,
    orig_markdown_preview: bool,
    orig_menu_bar: bool,
    orig_scrollbars: bool,
    orig_editor_command: Option<String>,
    orig_editor_detached: bool,
    orig_lsp_enabled: bool,
}

impl fmt::Debug for SettingsState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SettingsState")
            .field("sel", &self.sel)
            .field("scroll", &self.scroll)
            .field("editing", &self.editing)
            .field("error", &self.error)
            .field("api_key_draft", &"[REDACTED]")
            .field("clear_saved_key", &self.clear_saved_key)
            .field("had_saved_key", &self.had_saved_key)
            .field("key_source", &self.key_source)
            .field("model", &self.model)
            .field("base_url", &self.base_url)
            .field("allow_insecure_http", &self.allow_insecure_http)
            .field("api_key_cmd", &self.api_key_cmd)
            .finish_non_exhaustive()
    }
}

impl Drop for SettingsState {
    fn drop(&mut self) {
        self.api_key_draft.text.zeroize();
    }
}

impl SettingsState {
    pub fn from_app(cfg: &Config, mouse: bool, mut themes: Vec<String>) -> SettingsState {
        if themes.is_empty() {
            themes = THEME_NAMES.iter().map(|&s| s.to_string()).collect();
        }
        let model_str = cfg.ai.model.as_deref().unwrap_or("").to_string();
        let temp_str = format!("{:.2}", cfg.ai.clamped_temperature());
        let theme_idx = themes.iter().position(|n| n == &cfg.ui.theme).unwrap_or(0);
        let color_mode_idx = COLOR_MODES.iter().position(|&n| n == cfg.ui.color_mode).unwrap_or(0);
        SettingsState {
            sel: 0,
            scroll: 0,
            manual_scroll: false,
            editing: false,
            error: None,
            api_key_draft: TextInput::default(),
            clear_saved_key: false,
            had_saved_key: cfg.ai.has_saved_key(),
            saved_key_hint: cfg.ai.saved_key_hint(),
            key_source: cfg.ai.key_source(),
            model: TextInput::from_string(model_str),
            base_url: TextInput::from_string(cfg.ai.base_url.clone().unwrap_or_default()),
            allow_insecure_http: cfg.ai.allow_insecure_http,
            api_key_cmd: TextInput::from_string(cfg.ai.api_key_cmd.clone().unwrap_or_default()),
            context_budget: TextInput::from_string(cfg.ai.clamped_context_budget().to_string()),
            temperature: TextInput::from_string(temp_str.clone()),
            max_output_tokens: TextInput::from_string(
                cfg.ai.max_output_tokens.map(|n| n.to_string()).unwrap_or_default(),
            ),
            themes,
            theme_idx,
            theme_dirty: false,
            color_mode_idx,
            color_mode_dirty: false,
            mouse,
            sticky_headers: cfg.ui.sticky_headers,
            relative_line_numbers: cfg.ui.relative_line_numbers,
            tab_width: TextInput::from_string(cfg.ui.tab_width.clamp(1, 16).to_string()),
            markdown_preview: cfg.ui.markdown_preview,
            menu_bar: cfg.ui.menu_bar,
            scrollbars: cfg.ui.scrollbars,
            editor_command: TextInput::from_string(cfg.editor.command.clone().unwrap_or_default()),
            editor_detached: cfg.editor.detached,
            lsp_enabled: cfg.lsp.enabled,
            orig_model: cfg.ai.model.clone(),
            orig_base_url: cfg.ai.base_url.clone(),
            orig_allow_insecure_http: cfg.ai.allow_insecure_http,
            orig_api_key_cmd: cfg.ai.api_key_cmd.clone(),
            orig_context_budget: cfg.ai.clamped_context_budget(),
            orig_temperature: temp_str,
            orig_max_output_tokens: cfg.ai.max_output_tokens,
            orig_theme: cfg.ui.theme.clone(),
            orig_color_mode: cfg.ui.color_mode.clone(),
            orig_mouse: mouse,
            orig_sticky_headers: cfg.ui.sticky_headers,
            orig_relative_line_numbers: cfg.ui.relative_line_numbers,
            orig_tab_width: cfg.ui.tab_width.clamp(1, 16),
            orig_markdown_preview: cfg.ui.markdown_preview,
            orig_menu_bar: cfg.ui.menu_bar,
            orig_scrollbars: cfg.ui.scrollbars,
            orig_editor_command: cfg.editor.command.clone(),
            orig_editor_detached: cfg.editor.detached,
            orig_lsp_enabled: cfg.lsp.enabled,
        }
    }

    pub fn current_field(&self) -> SettingField {
        SettingField::ALL[self.sel.min(SettingField::ALL.len() - 1)]
    }

    pub fn active_input_mut(&mut self) -> Option<&mut TextInput> {
        match self.current_field() {
            SettingField::ApiKey => Some(&mut self.api_key_draft),
            SettingField::BaseUrl => Some(&mut self.base_url),
            SettingField::ApiKeyCmd => Some(&mut self.api_key_cmd),
            SettingField::ContextBudget => Some(&mut self.context_budget),
            SettingField::Temperature => Some(&mut self.temperature),
            SettingField::MaxOutputTokens => Some(&mut self.max_output_tokens),
            SettingField::TabWidth => Some(&mut self.tab_width),
            SettingField::EditorCommand => Some(&mut self.editor_command),
            _ => None,
        }
    }

    pub fn active_input(&self) -> Option<&TextInput> {
        match self.current_field() {
            SettingField::ApiKey => Some(&self.api_key_draft),
            SettingField::BaseUrl => Some(&self.base_url),
            SettingField::ApiKeyCmd => Some(&self.api_key_cmd),
            SettingField::ContextBudget => Some(&self.context_budget),
            SettingField::Temperature => Some(&self.temperature),
            SettingField::MaxOutputTokens => Some(&self.max_output_tokens),
            SettingField::TabWidth => Some(&self.tab_width),
            SettingField::EditorCommand => Some(&self.editor_command),
            _ => None,
        }
    }

    pub fn display_value(&self, field: SettingField, trust_label: &str, consent_label: &str) -> String {
        match field {
            SettingField::ApiKey => {
                if !self.api_key_draft.text.trim().is_empty() {
                    let count = self.api_key_draft.text.chars().count();
                    format!("{} (pending save)", "•".repeat(count.min(16)))
                } else if self.clear_saved_key {
                    "(will clear saved key on Save)".into()
                } else if self.key_source == ApiKeySource::Env {
                    if let Some(hint) = &self.saved_key_hint {
                        format!("env GEMINI_API_KEY (overrides {hint})")
                    } else {
                        "env GEMINI_API_KEY".into()
                    }
                } else if let Some(hint) = &self.saved_key_hint {
                    format!("saved {hint} (Enter to replace)")
                } else if self.key_source == ApiKeySource::Command {
                    "via api_key_cmd".into()
                } else {
                    "(not set — Enter to paste)".into()
                }
            }
            SettingField::ClearSavedKey => {
                if self.clear_saved_key {
                    "[Undo clear saved key]".into()
                } else if self.had_saved_key {
                    "[Clear saved key]".into()
                } else {
                    "(no saved key in config.toml)".into()
                }
            }
            SettingField::Model => {
                let m = self.model.text.trim();
                if m.is_empty() { "(not set — Enter to pick)".into() } else { format!("{m}  [Pick]") }
            }
            SettingField::BaseUrl => {
                let u = self.base_url.text.trim();
                if u.is_empty() { format!("{DEFAULT_GEMINI_BASE_URL} (default)") } else { u.to_string() }
            }
            SettingField::AllowInsecureHttp => toggle_str(self.allow_insecure_http),
            SettingField::ApiKeyCmd => {
                let c = self.api_key_cmd.text.trim();
                if c.is_empty() { "(none)".into() } else { c.to_string() }
            }
            SettingField::ContextBudget => self.context_budget.text.clone(),
            SettingField::Temperature => self.temperature.text.clone(),
            SettingField::MaxOutputTokens => {
                let t = self.max_output_tokens.text.trim();
                if t.is_empty() { "(model default)".into() } else { t.to_string() }
            }
            SettingField::Theme => {
                let name = if self.theme_dirty {
                    self.themes.get(self.theme_idx).map(String::as_str).unwrap_or("ansi")
                } else {
                    self.orig_theme.as_str()
                };
                format!("< {name} >")
            }
            SettingField::ColorMode => {
                let mode = if self.color_mode_dirty { COLOR_MODES[self.color_mode_idx] } else { &self.orig_color_mode };
                format!("< {mode} >")
            }
            SettingField::Mouse => toggle_str(self.mouse),
            SettingField::StickyHeaders => toggle_str(self.sticky_headers),
            SettingField::RelativeLineNumbers => toggle_str(self.relative_line_numbers),
            SettingField::TabWidth => self.tab_width.text.clone(),
            SettingField::MarkdownPreview => toggle_str(self.markdown_preview),
            SettingField::MenuBar => toggle_str(self.menu_bar),
            SettingField::Scrollbars => toggle_str(self.scrollbars),
            SettingField::EditorCommand => {
                let e = self.editor_command.text.trim();
                if e.is_empty() { "(default: $VISUAL / $EDITOR / vi)".into() } else { e.to_string() }
            }
            SettingField::EditorDetached => toggle_str(self.editor_detached),
            SettingField::LspEnabled => toggle_str(self.lsp_enabled),
            SettingField::WorkspaceTrust => format!("{trust_label}  [Toggle now]"),
            SettingField::RepoAiConsent => format!("{consent_label}  [Toggle now]"),
        }
    }

    pub fn paste(&mut self, s: &str) {
        let field = self.current_field();
        if !field.is_text() {
            return;
        }
        self.editing = true;
        self.error = None;
        let trimmed =
            if field.is_masked() || field == SettingField::BaseUrl { s.trim() } else { s.lines().next().unwrap_or("") };
        if let Some(inp) = self.active_input_mut() {
            inp.insert_str(trimmed, MAX_FIELD_BYTES);
        }
        if field == SettingField::ApiKey && !self.api_key_draft.text.trim().is_empty() {
            self.clear_saved_key = false;
        }
    }
}

fn toggle_str(v: bool) -> String {
    if v { "[x] on".into() } else { "[ ] off".into() }
}

impl App {
    pub(super) fn open_settings(&mut self) {
        let state = SettingsState::from_app(&self.cfg, self.mouse, self.available_themes());
        self.overlay = Some(Overlay::Settings(Box::new(state)));
        self.dirty = true;
    }

    pub(super) fn settings_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('s') {
            self.save_and_apply_settings();
            return;
        }
        let editing = matches!(&self.overlay, Some(Overlay::Settings(s)) if s.editing);
        if editing {
            match key.code {
                KeyCode::Esc | KeyCode::Enter => {
                    if let Some(Overlay::Settings(s)) = &mut self.overlay {
                        s.editing = false;
                        if s.current_field() == SettingField::ApiKey && !s.api_key_draft.text.trim().is_empty() {
                            s.clear_saved_key = false;
                        }
                    }
                    return;
                }
                KeyCode::Tab => {
                    if let Some(Overlay::Settings(s)) = &mut self.overlay {
                        s.editing = false;
                        s.sel = (s.sel + 1) % SettingField::ALL.len();
                        s.manual_scroll = false;
                    }
                    return;
                }
                KeyCode::BackTab => {
                    if let Some(Overlay::Settings(s)) = &mut self.overlay {
                        s.editing = false;
                        s.sel = (s.sel + SettingField::ALL.len() - 1) % SettingField::ALL.len();
                        s.manual_scroll = false;
                    }
                    return;
                }
                _ => {
                    if let Some(Overlay::Settings(s)) = &mut self.overlay {
                        let is_key = s.current_field() == SettingField::ApiKey;
                        if let Some(inp) = s.active_input_mut() {
                            inp.handle_edit_key(key, MAX_FIELD_BYTES);
                        }
                        if is_key && !s.api_key_draft.text.trim().is_empty() {
                            s.clear_saved_key = false;
                        }
                    }
                    return;
                }
            }
        }

        let len = SettingField::ALL.len();
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.overlay = None;
                self.ai.pending_resume = None;
            }
            KeyCode::Char('j') | KeyCode::Down | KeyCode::Tab => {
                if let Some(Overlay::Settings(s)) = &mut self.overlay {
                    s.sel = (s.sel + 1) % len;
                    s.manual_scroll = false;
                }
            }
            KeyCode::Char('k') | KeyCode::Up | KeyCode::BackTab => {
                if let Some(Overlay::Settings(s)) = &mut self.overlay {
                    s.sel = (s.sel + len - 1) % len;
                    s.manual_scroll = false;
                }
            }
            KeyCode::Char('g') => {
                if let Some(Overlay::Settings(s)) = &mut self.overlay {
                    s.sel = 0;
                    s.scroll = 0;
                    s.manual_scroll = false;
                }
            }
            KeyCode::Char('G') => {
                if let Some(Overlay::Settings(s)) = &mut self.overlay {
                    s.sel = len - 1;
                    s.manual_scroll = false;
                }
            }
            KeyCode::Char('h') | KeyCode::Left => self.step_setting_choice(-1),
            KeyCode::Char('l') | KeyCode::Right => self.step_setting_choice(1),
            KeyCode::Enter | KeyCode::Char(' ') => self.activate_selected_setting(),
            _ => {}
        }
    }

    pub(super) fn settings_mouse(&mut self, ev: MouseEvent, hit: Option<Region>) {
        let len = SettingField::ALL.len();
        match ev.kind {
            MouseEventKind::ScrollDown => {
                if let Some(Overlay::Settings(s)) = &mut self.overlay {
                    s.editing = false;
                    s.sel = (s.sel + 1).min(len - 1);
                    s.manual_scroll = false;
                }
            }
            MouseEventKind::ScrollUp => {
                if let Some(Overlay::Settings(s)) = &mut self.overlay {
                    s.editing = false;
                    s.sel = s.sel.saturating_sub(1);
                    s.manual_scroll = false;
                }
            }
            MouseEventKind::Down(MouseButton::Left) => match hit.map(|r| r.target) {
                Some(HitTarget::SettingsRow { row }) if row < len => {
                    if let Some(Overlay::Settings(s)) = &mut self.overlay
                        && s.sel != row
                    {
                        s.editing = false;
                        s.sel = row;
                    }
                    self.activate_selected_setting();
                }
                Some(HitTarget::SettingsSave) => self.save_and_apply_settings(),
                Some(HitTarget::SettingsCancel) | None => {
                    self.overlay = None;
                    self.ai.pending_resume = None;
                }
                Some(HitTarget::SettingsFrame) => {}
                _ => {}
            },
            _ => {}
        }
    }

    fn step_setting_choice(&mut self, delta: isize) {
        let Some(Overlay::Settings(s)) = &mut self.overlay else { return };
        match s.current_field() {
            SettingField::Theme => {
                let n = s.themes.len().max(1) as isize;
                s.theme_idx = ((s.theme_idx as isize + delta).rem_euclid(n)) as usize;
                s.theme_dirty = true;
            }
            SettingField::ColorMode => {
                let n = COLOR_MODES.len() as isize;
                s.color_mode_idx = ((s.color_mode_idx as isize + delta).rem_euclid(n)) as usize;
                s.color_mode_dirty = true;
            }
            SettingField::AllowInsecureHttp => s.allow_insecure_http = !s.allow_insecure_http,
            SettingField::Mouse => s.mouse = !s.mouse,
            SettingField::StickyHeaders => s.sticky_headers = !s.sticky_headers,
            SettingField::RelativeLineNumbers => s.relative_line_numbers = !s.relative_line_numbers,
            SettingField::MarkdownPreview => s.markdown_preview = !s.markdown_preview,
            SettingField::MenuBar => s.menu_bar = !s.menu_bar,
            SettingField::Scrollbars => s.scrollbars = !s.scrollbars,
            SettingField::EditorDetached => s.editor_detached = !s.editor_detached,
            SettingField::LspEnabled => s.lsp_enabled = !s.lsp_enabled,
            _ => {}
        }
    }

    fn activate_selected_setting(&mut self) {
        let field = match &self.overlay {
            Some(Overlay::Settings(s)) => s.current_field(),
            _ => return,
        };
        match field {
            SettingField::Model => {
                self.open_model_picker(true);
            }
            SettingField::ClearSavedKey => {
                if let Some(Overlay::Settings(s)) = &mut self.overlay
                    && s.had_saved_key
                {
                    s.clear_saved_key = !s.clear_saved_key;
                    if s.clear_saved_key {
                        s.api_key_draft.zeroize_and_clear();
                    }
                }
            }
            SettingField::WorkspaceTrust => {
                // Immediate action against `TrustStore` (separate from config.toml draft).
                let trusted = self.lsp.is_trusted();
                if trusted {
                    match self.lsp.untrust_workspace() {
                        Ok(msg) => self.toast(Level::Info, msg),
                        Err(e) => self.toast(Level::Warn, e),
                    }
                } else {
                    match self.lsp.trust_workspace() {
                        Ok(msg) => self.toast(Level::Info, msg),
                        Err(e) => self.toast(Level::Warn, e),
                    }
                }
            }
            SettingField::RepoAiConsent => {
                // Immediate action against `ConsentStore` (separate from config.toml draft),
                // bound to the active destination origin.
                match self.cfg.ai.effective_base_url() {
                    Ok(base_url) => {
                        if self.ai.consent.status_for(&self.root, &base_url).is_allowed() {
                            // Abort any in-flight AI context/key/HTTP work immediately on revocation.
                            self.ai_cancel();
                            match self.ai.consent.revoke(&self.root, self.ai.consent_path.as_deref()) {
                                Ok(_) => self.toast(Level::Info, "AI consent revoked for this repository".into()),
                                Err(e) => self.toast(Level::Warn, format!("could not revoke AI consent: {e}")),
                            }
                        } else {
                            match self.ai.consent.allow_always_for(
                                &self.root,
                                &base_url,
                                self.ai.consent_path.as_deref(),
                            ) {
                                Ok(()) => self.toast(Level::Info, "AI consent granted for this repository".into()),
                                Err(e) => self.toast(Level::Warn, format!("could not persist AI consent: {e}")),
                            }
                        }
                    }
                    Err(e) => {
                        self.ai_cancel();
                        let _ = self.ai.consent.revoke(&self.root, self.ai.consent_path.as_deref());
                        self.toast(Level::Warn, format!("fix invalid base_url before granting AI consent: {e}"));
                    }
                }
            }
            f if f.is_text() => {
                if let Some(Overlay::Settings(s)) = &mut self.overlay {
                    s.editing = true;
                    s.error = None;
                }
            }
            _ => self.step_setting_choice(1),
        }
    }

    fn save_and_apply_settings(&mut self) {
        let Some(Overlay::Settings(s)) = &mut self.overlay else { return };
        s.editing = false;
        s.error = None;

        // Validate all draft values before mutating config or disk.
        let model_raw = s.model.text.trim().to_string();
        let new_model = if model_raw.is_empty() {
            None
        } else {
            match normalize_model_id(&model_raw) {
                Ok(m) => Some(m),
                Err(e) => {
                    s.error = Some(e);
                    return;
                }
            }
        };
        let url_raw = s.base_url.text.trim().to_string();
        let new_base_url = if url_raw.is_empty() || url_raw.trim_end_matches('/') == DEFAULT_GEMINI_BASE_URL {
            None
        } else {
            match validate_base_url(&url_raw, s.allow_insecure_http) {
                Ok(u) => Some(u),
                Err(e) => {
                    s.error = Some(e);
                    return;
                }
            }
        };
        let cmd_raw = s.api_key_cmd.text.trim().to_string();
        let new_api_key_cmd = if cmd_raw.is_empty() {
            None
        } else if shlex::split(&cmd_raw).is_none_or(|t| t.is_empty()) {
            s.error = Some("API key command has unmatched quotes".into());
            return;
        } else {
            Some(cmd_raw)
        };
        let new_budget: usize = match s.context_budget.text.trim().parse::<usize>() {
            Ok(v) if (MIN_CONTEXT_BUDGET_CHARS..=MAX_CONTEXT_BUDGET_CHARS).contains(&v) => v,
            _ => {
                s.error = Some(format!(
                    "Context budget must be an integer between {MIN_CONTEXT_BUDGET_CHARS} and {MAX_CONTEXT_BUDGET_CHARS}"
                ));
                return;
            }
        };
        let new_temp: f32 = match s.temperature.text.trim().parse::<f32>() {
            Ok(v) if v.is_finite() && (0.0..=2.0).contains(&v) => v,
            _ => {
                s.error = Some("Temperature must be a number between 0.0 and 2.0".into());
                return;
            }
        };
        let tok_raw = s.max_output_tokens.text.trim().to_string();
        let new_max_tok = if tok_raw.is_empty() {
            None
        } else {
            match tok_raw.parse::<u32>() {
                Ok(v) if v > 0 => Some(v),
                _ => {
                    s.error = Some("Max output tokens must be a positive integer or blank".into());
                    return;
                }
            }
        };
        let new_tab_width: usize = match s.tab_width.text.trim().parse::<usize>() {
            Ok(v) if (1..=16).contains(&v) => v,
            _ => {
                s.error = Some("Tab width must be an integer between 1 and 16".into());
                return;
            }
        };
        let ed_raw = s.editor_command.text.trim().to_string();
        let new_editor_cmd = if ed_raw.is_empty() {
            None
        } else if shlex::split(&ed_raw).is_none_or(|t| t.is_empty()) {
            s.error = Some("Editor command has unmatched quotes".into());
            return;
        } else {
            Some(ed_raw)
        };

        let new_theme = if s.theme_dirty {
            s.themes.get(s.theme_idx).cloned().unwrap_or_else(|| "ansi".into())
        } else {
            s.orig_theme.clone()
        };
        let new_color_mode =
            if s.color_mode_dirty { COLOR_MODES[s.color_mode_idx].to_string() } else { s.orig_color_mode.clone() };
        let theme_changed = new_theme != s.orig_theme;
        let color_mode_changed = new_color_mode != s.orig_color_mode;
        let new_mouse = s.mouse;
        let new_sticky = s.sticky_headers;
        let new_rnu = s.relative_line_numbers;
        let new_md_preview = s.markdown_preview;
        let new_menu_bar = s.menu_bar;
        let new_scrollbars = s.scrollbars;
        let new_ed_detached = s.editor_detached;
        let new_lsp_enabled = s.lsp_enabled;
        let new_allow_http = s.allow_insecure_http;
        let mut typed_key = Zeroizing::new(s.api_key_draft.text.trim().to_string());
        let key_changed = !typed_key.is_empty() || s.clear_saved_key;
        let clear_key = s.clear_saved_key;
        let base_url_changed = new_base_url != s.orig_base_url || new_allow_http != s.orig_allow_insecure_http;
        let cmd_changed = new_api_key_cmd != s.orig_api_key_cmd;

        struct ZeroizeEdits<'a>(Vec<(&'a str, &'a str, Option<toml::Value>)>);
        impl Drop for ZeroizeEdits<'_> {
            fn drop(&mut self) {
                for (_, _, val) in &mut self.0 {
                    if let Some(v) = val {
                        zeroize_toml_value(v);
                    }
                }
            }
        }

        // Build targeted diff for `config.toml` (only touch keys the user actually modified).
        let mut edits = ZeroizeEdits(Vec::new());
        if !typed_key.is_empty() {
            edits.0.push(("ai", "api_key", Some(toml::Value::String((*typed_key).clone()))));
        } else if clear_key {
            edits.0.push(("ai", "api_key", None));
        }
        let model_changed = new_model != s.orig_model;
        if model_changed {
            edits.0.push(("ai", "model", new_model.clone().map(toml::Value::String)));
        }
        if new_base_url != s.orig_base_url {
            edits.0.push(("ai", "base_url", new_base_url.clone().map(toml::Value::String)));
        }
        if new_allow_http != s.orig_allow_insecure_http {
            edits.0.push(("ai", "allow_insecure_http", Some(toml::Value::Boolean(new_allow_http))));
        }
        if cmd_changed {
            edits.0.push(("ai", "api_key_cmd", new_api_key_cmd.clone().map(toml::Value::String)));
        }
        if new_budget != s.orig_context_budget {
            edits.0.push(("ai", "context_budget_chars", Some(toml::Value::Integer(new_budget as i64))));
        }
        let temp_str = format!("{new_temp:.2}");
        if temp_str != s.orig_temperature {
            edits.0.push((
                "ai",
                "temperature",
                Some(toml::Value::Float((f64::from(new_temp) * 100.0).round() / 100.0)),
            ));
        }
        if new_max_tok != s.orig_max_output_tokens {
            edits.0.push(("ai", "max_output_tokens", new_max_tok.map(|v| toml::Value::Integer(i64::from(v)))));
        }
        if theme_changed {
            edits.0.push(("ui", "theme", Some(toml::Value::String(new_theme.clone()))));
        }
        if color_mode_changed {
            edits.0.push(("ui", "color_mode", Some(toml::Value::String(new_color_mode.clone()))));
        }
        if new_mouse != s.orig_mouse {
            edits.0.push(("ui", "mouse", Some(toml::Value::Boolean(new_mouse))));
        }
        if new_sticky != s.orig_sticky_headers {
            edits.0.push(("ui", "sticky_headers", Some(toml::Value::Boolean(new_sticky))));
        }
        if new_rnu != s.orig_relative_line_numbers {
            edits.0.push(("ui", "relative_line_numbers", Some(toml::Value::Boolean(new_rnu))));
        }
        if new_tab_width != s.orig_tab_width {
            edits.0.push(("ui", "tab_width", Some(toml::Value::Integer(new_tab_width as i64))));
        }
        if new_md_preview != s.orig_markdown_preview {
            edits.0.push(("ui", "markdown_preview", Some(toml::Value::Boolean(new_md_preview))));
        }
        if new_menu_bar != s.orig_menu_bar {
            edits.0.push(("ui", "menu_bar", Some(toml::Value::Boolean(new_menu_bar))));
        }
        if new_scrollbars != s.orig_scrollbars {
            edits.0.push(("ui", "scrollbars", Some(toml::Value::Boolean(new_scrollbars))));
        }
        if new_editor_cmd != s.orig_editor_command {
            edits.0.push(("editor", "command", new_editor_cmd.clone().map(toml::Value::String)));
        }
        if new_ed_detached != s.orig_editor_detached {
            edits.0.push(("editor", "detached", Some(toml::Value::Boolean(new_ed_detached))));
        }
        if new_lsp_enabled != s.orig_lsp_enabled {
            edits.0.push(("lsp", "enabled", Some(toml::Value::Boolean(new_lsp_enabled))));
        }

        let had_edits = !edits.0.is_empty();
        let mut save_warn: Option<String> = None;
        if had_edits {
            if let Some(path) = self.config_path.clone() {
                if let Err(e) = patch_toml_file(&path, &edits.0) {
                    s.error = Some(format!("could not save {}: {e}", path.display()));
                    return;
                }
            } else {
                save_warn = Some("applied in memory (no config.toml path; set $HOME or --config)".into());
            }
        }
        drop(edits);
        // Drop draft overlay immediately (runs `Drop` -> zeroizes `api_key_draft`).
        self.overlay = None;

        // Apply live in memory.
        if !typed_key.is_empty() {
            self.cfg.ai.api_key = Some(SecretString::from(std::mem::take(&mut *typed_key)));
        } else if clear_key {
            self.cfg.ai.api_key = None;
        }
        drop(typed_key);
        self.cfg.ai.model = new_model.clone();
        if model_changed {
            self.ai.cli_model_override = None;
            self.ai.active_model = new_model;
        }
        self.cfg.ai.base_url = new_base_url;
        self.cfg.ai.allow_insecure_http = new_allow_http;
        self.cfg.ai.api_key_cmd = new_api_key_cmd;
        self.cfg.ai.context_budget_chars = new_budget;
        self.cfg.ai.temperature = new_temp;
        self.cfg.ai.max_output_tokens = new_max_tok;
        if key_changed || base_url_changed || cmd_changed {
            self.ai_cancel();
            self.ai_cancel_models();
            self.ai.models_cache = None;
            self.ai.models_error = None;
            self.ai.cache.clear();
        }

        if theme_changed || color_mode_changed {
            self.cfg.ui.theme = new_theme.clone();
            self.cfg.ui.color_mode = new_color_mode.clone();
            self.color_mode = ColorMode::detect(&new_color_mode);
            let (theme, _) = self.resolve_theme(&new_theme);
            self.theme = theme;
            self.theme_gen += 1;
        }
        if self.mouse != new_mouse {
            self.mouse = new_mouse;
            self.mouse_request = Some(new_mouse);
        }
        self.cfg.ui.mouse = new_mouse;
        self.cfg.ui.sticky_headers = new_sticky;
        self.cfg.ui.relative_line_numbers = new_rnu;
        self.cfg.ui.tab_width = new_tab_width;
        self.cfg.ui.markdown_preview = new_md_preview;
        self.cfg.ui.menu_bar = new_menu_bar;
        self.cfg.ui.scrollbars = new_scrollbars;

        self.cfg.editor.command = new_editor_cmd.clone();
        self.cfg.editor.detached = new_ed_detached;
        self.editor_line = editor::editor_line(self.cli_editor.as_deref(), new_editor_cmd.as_deref());

        if self.cfg.lsp.enabled != new_lsp_enabled {
            self.cfg.lsp.enabled = new_lsp_enabled;
            self.lsp.set_enabled(new_lsp_enabled);
        }

        if let Some(w) = save_warn {
            self.toast(Level::Warn, w);
        } else if had_edits {
            self.toast(Level::Info, "settings saved and applied".into());
        } else {
            self.toast(Level::Info, "no config changes to save".into());
        }
        self.dirty = true;
        self.resume_pending_ai();
    }
}
