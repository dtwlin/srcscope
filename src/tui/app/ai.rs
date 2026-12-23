//! TUI state, actions, onboarding, and streaming lifecycle for AI explanations (`ge`,
//! `Space a`, `Space A`, `Space q`, `Space m`, `Space i` / `Alt-a`).

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use secrecy::{ExposeSecret, SecretString};
use zeroize::Zeroize;

use super::mouse::{HitTarget, Region};
use super::{App, AppEvent, Focus, Level, Overlay};
use crate::ai::cache::{AiCache, CacheKey};
use crate::ai::client::{GeminiClient, MAX_STREAM_REPLY_BYTES};
use crate::ai::consent::ConsentStore;
use crate::ai::context::{BuiltContext, ContextError, ContextInput, ContextManifest, ContextTarget, build_context};
use crate::ai::prompts::{FOLLOWUP_HISTORY_BUDGET_CHARS, build_gemini_payload, generate_nonce, trim_followup_turns};
use crate::ai::redact::redact_text;
use crate::ai::{AiMode, AiProviderClient, CancelToken, ChatTurn, ModelInfo, StreamEvent, StreamRequest, TurnRole};
use crate::config::{ApiKeySource, DEFAULT_GEMINI_BASE_URL, normalize_model_id, patch_toml_file};
use crate::text;
use crate::tui::markdown::MarkdownCache;
use crate::tui::view;

const MAX_QUESTION_BYTES: usize = 2048;
const MAX_FILTER_BYTES: usize = 256;
/// Hard ceiling on live OS worker threads spawned by AI requests (key/HTTP/models).
const MAX_INFLIGHT_AI_THREADS: usize = 6;

/// RAII concurrency slot capping in-flight OS worker threads for AI operations.
struct ThreadSlot(Arc<AtomicUsize>);

impl ThreadSlot {
    fn try_acquire(counter: &Arc<AtomicUsize>, limit: usize) -> Option<ThreadSlot> {
        let mut cur = counter.load(Ordering::Relaxed);
        loop {
            if cur >= limit {
                return None;
            }
            match counter.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => return Some(ThreadSlot(counter.clone())),
                Err(actual) => cur = actual,
            }
        }
    }
}

impl Drop for ThreadSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}
/// Terminal width threshold below which opening `AiPanel` auto-collapses the sidebar.
pub const AI_COLLAPSE_SIDEBAR_WIDTH: u16 = 130;
/// Minimum total width to place `AiPanel` to the right of `Code` (`50 + 36`); below this,
/// `AiPanel` docks in the bottom slot (~45% height).
pub const AI_SIDE_MIN_TOTAL_WIDTH: u16 = 86;

/// Single-line UTF-8-safe text editor supporting cursor movement and bracketed paste.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TextInput {
    pub text: String,
    /// Byte offset in `text`; always kept on a UTF-8 char boundary.
    pub cursor: usize,
}

impl TextInput {
    pub fn from_string(text: String) -> TextInput {
        let cursor = text.len();
        TextInput { text, cursor }
    }

    pub fn set(&mut self, text: String) {
        self.cursor = text.len();
        self.text = text;
    }

    pub fn clear(&mut self) {
        self.text.zeroize();
        self.cursor = 0;
    }

    pub fn zeroize_and_clear(&mut self) {
        self.text.zeroize();
        self.cursor = 0;
    }

    fn clamp(&mut self) {
        self.cursor = text::clamp_to_boundary(&self.text, self.cursor);
    }

    pub fn insert_char(&mut self, c: char, max_bytes: usize) {
        if c.is_control() {
            return;
        }
        self.clamp();
        if self.text.len() + c.len_utf8() > max_bytes {
            return;
        }
        self.text.insert(self.cursor, c);
        self.cursor += c.len_utf8();
    }

    pub fn insert_str(&mut self, s: &str, max_bytes: usize) {
        self.clamp();
        let clean: String = s.chars().filter(|c| !c.is_control()).collect();
        let avail = max_bytes.saturating_sub(self.text.len());
        if avail == 0 || clean.is_empty() {
            return;
        }
        let slice = crate::util::truncate_on_char_boundary(&clean, avail);
        self.text.insert_str(self.cursor, slice);
        self.cursor += slice.len();
    }

    pub fn backspace(&mut self) -> bool {
        self.clamp();
        if self.cursor == 0 {
            return false;
        }
        let prev = self.text[..self.cursor].chars().next_back().map(char::len_utf8).unwrap_or(0);
        let start = self.cursor - prev;
        self.text.drain(start..self.cursor);
        self.cursor = start;
        true
    }

    pub fn delete(&mut self) -> bool {
        self.clamp();
        if self.cursor >= self.text.len() {
            return false;
        }
        let next = self.text[self.cursor..].chars().next().map(char::len_utf8).unwrap_or(0);
        self.text.drain(self.cursor..self.cursor + next);
        true
    }

    pub fn left(&mut self) {
        self.clamp();
        if let Some(c) = self.text[..self.cursor].chars().next_back() {
            self.cursor -= c.len_utf8();
        }
    }

    pub fn right(&mut self) {
        self.clamp();
        if let Some(c) = self.text[self.cursor..].chars().next() {
            self.cursor += c.len_utf8();
        }
    }

    pub fn home(&mut self) {
        self.cursor = 0;
    }

    pub fn end(&mut self) {
        self.cursor = self.text.len();
    }

    /// Returns `(visible_text, cursor_col)` fitted inside `width` terminal cells (always
    /// leaving at least 1 cell for the cursor when at the end of `text`).
    pub fn visible(&self, width: usize, masked: bool) -> (String, usize) {
        let width = width.max(1);
        let display: String =
            if masked { "•".repeat(self.text.chars().count()) } else { text::sanitize_inline(&self.text) };
        let cur_chars = self.text[..text::clamp_to_boundary(&self.text, self.cursor)].chars().count();
        let cur_byte = display.char_indices().nth(cur_chars).map(|(i, _)| i).unwrap_or(display.len());
        let cur_col = text::display_col(&display, cur_byte, 4);
        let left = if cur_col >= width { cur_col + 1 - width } else { 0 };
        let (s, e, start_col) = text::visible_bytes(&display, left, width, 4);
        let slice = display[s..e].to_string();
        let rel_cursor = cur_col.saturating_sub(start_col).min(width.saturating_sub(1));
        (slice, rel_cursor)
    }

    /// Handles common single-line editing keys. Returns `true` if the key mutated text/cursor.
    pub fn handle_edit_key(&mut self, key: KeyEvent, max_bytes: usize) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Left => {
                self.left();
                true
            }
            KeyCode::Right => {
                self.right();
                true
            }
            KeyCode::Home => {
                self.home();
                true
            }
            KeyCode::End => {
                self.end();
                true
            }
            KeyCode::Char('a') if ctrl => {
                self.home();
                true
            }
            KeyCode::Char('e') if ctrl => {
                self.end();
                true
            }
            KeyCode::Char('u') if ctrl => {
                self.clear();
                true
            }
            KeyCode::Backspace => {
                self.backspace();
                true
            }
            KeyCode::Delete => {
                self.delete();
                true
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                self.insert_char(c, max_bytes);
                true
            }
            _ => false,
        }
    }
}

/// Active multi-turn AI thread with Turn 1 pinned in `context`.
#[derive(Clone, Debug)]
pub struct AiThread {
    pub context: BuiltContext,
    /// Completed follow-up turns after pinned Turn 1: `[Model, User, Model, ...]`.
    pub turns: Vec<ChatTurn>,
}

/// Pending AI intent stored while the user completes missing key/model setup so we can
/// auto-resume immediately once configured.
#[derive(Clone, Debug)]
pub enum PendingAiIntent {
    Explain,
    ExplainFile,
    FollowUp(String),
}

/// Prepared request held locally while waiting for `ConfirmAiSend` approval or `api_key_cmd`.
#[derive(Clone, Debug)]
pub struct PreparedRequest {
    pub context: BuiltContext,
    /// Existing history (empty for Turn 1 explain/cold question).
    pub history: Vec<ChatTurn>,
    /// Follow-up question appended to an existing thread (None for Turn 1).
    pub pending_user: Option<String>,
    pub model: String,
    pub base_url: String,
    pub allow_insecure_http: bool,
    pub temperature: f32,
    pub max_output_tokens: Option<u32>,
    pub cache_key: CacheKey,
    pub bypass_cache: bool,
    /// True when this request continues an existing thread; false starts a fresh thread.
    pub is_followup: bool,
    /// True when regenerating the last assistant reply on an existing thread.
    pub is_regenerate: bool,
}

/// State for `Overlay::ConfirmAiSend` embedding the real Context Manifest.
#[derive(Clone, Debug)]
pub struct ConfirmAiState {
    pub manifest: ContextManifest,
    pub host: String,
    pub model: String,
    pub mode: AiMode,
}

/// State for `Overlay::ModelPicker` (`Space m`, `AiPanel m`, `:model`, or from Settings).
#[derive(Clone, Debug, Default)]
pub struct ModelPickerState {
    pub filter: TextInput,
    pub sel: usize,
    pub scroll: usize,
    pub manual_scroll: bool,
    /// True when opened from inside `SettingsModal` (returns the chosen ID to the draft).
    pub from_settings: bool,
    /// Snapshot of the `SettingsState` while picking a model from inside Settings.
    pub saved_settings: Option<Box<super::settings::SettingsState>>,
}

#[derive(Clone, Debug)]
pub enum ModelPickerRow {
    Model(ModelInfo),
    Custom(String),
}

impl ModelPickerState {
    pub fn filtered_rows(&self, models: &[ModelInfo]) -> Vec<ModelPickerRow> {
        let q = self.filter.text.trim();
        let q_lower = q.to_ascii_lowercase();
        let mut rows: Vec<ModelPickerRow> = models
            .iter()
            .filter(|m| {
                q_lower.is_empty()
                    || m.id.to_ascii_lowercase().contains(&q_lower)
                    || m.display_name.to_ascii_lowercase().contains(&q_lower)
            })
            .cloned()
            .map(ModelPickerRow::Model)
            .collect();
        if !q.is_empty() {
            let norm = q.strip_prefix("models/").unwrap_or(q);
            let exact = models.iter().any(|m| m.id.eq_ignore_ascii_case(norm));
            if !exact {
                rows.push(ModelPickerRow::Custom(q.to_string()));
            }
        }
        rows
    }
}

/// All AI engine and pane state owned by [`App`].
pub struct AiState {
    pub consent: ConsentStore,
    pub consent_path: Option<PathBuf>,
    pub cache: AiCache,
    pub active_model: Option<String>,
    pub cli_model_override: Option<String>,
    pub models_cache: Option<Vec<ModelInfo>>,
    pub models_busy: bool,
    pub models_req: u64,
    pub models_cancel: Option<Arc<CancelToken>>,
    pub models_error: Option<String>,
    pub thread: Option<AiThread>,
    pub pending_user_turn: Option<String>,
    pub streaming_text: String,
    pub streaming_thinking: bool,
    pub streaming_warning: Option<String>,
    pub streaming_error: Option<String>,
    pub streaming_model: Option<String>,
    pub busy: bool,
    pub busy_label: &'static str,
    pub req_id: u64,
    pub cancel: Option<Arc<CancelToken>>,
    pub inflight_threads: Arc<AtomicUsize>,
    pub scroll: usize,
    pub stick_bottom: bool,
    /// Bottom-docked inline `Space q` input box inside `AiPanel`.
    pub input: TextInput,
    pub input_focused: bool,
    pub pending_resume: Option<PendingAiIntent>,
    pub pending_stream: Option<PreparedRequest>,
    pub markdown: MarkdownCache,
    pub provider: Arc<dyn AiProviderClient>,
    /// True once `AiPanel` has been opened via an action; used to skip redundant setup toasts.
    pub last_from_cache: bool,
}

impl AiState {
    pub fn new(
        data_dir: Option<&std::path::Path>,
        cfg: &crate::config::AiConfig,
        cli_model: Option<String>,
    ) -> (AiState, Option<String>) {
        let consent_path = ConsentStore::path_for(data_dir);
        let consent = consent_path.as_deref().map(ConsentStore::load).unwrap_or_default();
        let (active_model, note) = match cfg.resolve_model(cli_model.as_deref()) {
            Ok(m) => (m, None),
            Err(e) => (None, Some(format!("AI model ignored: {e}"))),
        };
        let state = AiState {
            consent,
            consent_path,
            cache: AiCache::default(),
            active_model,
            cli_model_override: cli_model,
            models_cache: None,
            models_busy: false,
            models_req: 0,
            models_cancel: None,
            models_error: None,
            thread: None,
            pending_user_turn: None,
            streaming_text: String::new(),
            streaming_thinking: false,
            streaming_warning: None,
            streaming_error: None,
            streaming_model: None,
            busy: false,
            busy_label: "",
            req_id: 0,
            cancel: None,
            inflight_threads: Arc::new(AtomicUsize::new(0)),
            scroll: 0,
            stick_bottom: true,
            input: TextInput::default(),
            input_focused: false,
            pending_resume: None,
            pending_stream: None,
            markdown: MarkdownCache::default(),
            provider: Arc::new(GeminiClient),
            last_from_cache: false,
        };
        (state, note)
    }

    pub fn active_model_label(&self) -> &str {
        self.active_model.as_deref().unwrap_or("no model")
    }

    pub fn is_busy(&self) -> bool {
        self.busy || self.models_busy
    }

    /// Assembles the full Markdown transcript displayed inside `AiPanel` for the active thread.
    pub fn transcript_markdown(&self) -> String {
        let mut out = String::new();
        if let Some(thread) = &self.thread {
            if let Some(q) = &thread.context.initial_question {
                out.push_str(&format!("> **You:** {}\n\n", q.trim()));
            }
            for t in &thread.turns {
                match t.role {
                    TurnRole::User => {
                        out.push_str("\n---\n\n");
                        out.push_str(&format!("> **You:** {}\n\n", t.text.trim()));
                    }
                    TurnRole::Model => {
                        out.push_str(t.text.trim_end());
                        out.push_str("\n\n");
                    }
                }
            }
        }
        if let Some(q) = &self.pending_user_turn {
            if !out.is_empty() {
                out.push_str("\n---\n\n");
            }
            out.push_str(&format!("> **You:** {}\n\n", q.trim()));
        }
        if !self.streaming_text.is_empty() {
            out.push_str(&self.streaming_text);
        }
        out
    }

    /// Plain-text copy of the latest assistant reply (or full transcript if none).
    pub fn latest_reply_for_yank(&self) -> Option<String> {
        if !self.streaming_text.trim().is_empty() {
            return Some(self.streaming_text.clone());
        }
        if let Some(thread) = &self.thread
            && let Some(last) = thread.turns.iter().rev().find(|t| t.role == TurnRole::Model)
        {
            return Some(last.text.clone());
        }
        None
    }

    pub fn clear_thread(&mut self) {
        self.thread = None;
        self.pending_user_turn = None;
        self.streaming_text.clear();
        self.streaming_thinking = false;
        self.streaming_warning = None;
        self.streaming_error = None;
        self.streaming_model = None;
        self.pending_stream = None;
        self.scroll = 0;
        self.stick_bottom = true;
        self.last_from_cache = false;
        self.markdown.clear();
    }
}

impl App {
    // ----- panel visibility & focus ----------------------------------------------------

    pub(super) fn open_ai_panel(&mut self, focus: bool) {
        if !self.layout.ai {
            self.layout.ai = true;
            if self.last_width >= AI_SIDE_MIN_TOTAL_WIDTH
                && self.last_width < AI_COLLAPSE_SIDEBAR_WIDTH
                && self.layout.sidebar
            {
                self.layout.sidebar_before_ai = Some(true);
                self.layout.sidebar = false;
                if self.focus == Focus::Sidebar {
                    self.focus = Focus::Code;
                }
            } else {
                self.layout.sidebar_before_ai = None;
            }
        }
        if focus {
            self.cancel_cursor_lsp_requests();
            self.focus = Focus::Ai;
        }
        self.dirty = true;
    }

    pub(super) fn close_ai_panel(&mut self) {
        if !self.layout.ai {
            return;
        }
        self.layout.ai = false;
        self.ai.input_focused = false;
        if self.layout.zoom && self.focus == Focus::Ai {
            self.layout.zoom = false;
        }
        if self.focus == Focus::Ai {
            self.focus = Focus::Code;
        }
        if self.layout.sidebar_before_ai.take() == Some(true) {
            self.layout.sidebar = true;
        }
        self.dirty = true;
    }

    pub(super) fn toggle_ai_panel(&mut self) {
        if self.layout.ai && self.focus == Focus::Ai {
            self.close_ai_panel();
        } else {
            self.open_ai_panel(true);
        }
    }

    pub fn ai_cancel(&mut self) {
        if let Some(c) = self.ai.cancel.take() {
            c.cancel();
        }
        self.ai.req_id = self.ai.req_id.wrapping_add(1);
        self.ai.busy = false;
        self.ai.busy_label = "";
        self.ai.streaming_thinking = false;
        self.ai.pending_stream = None;
        // Never leave a dangling uncommitted user turn after cancellation.
        self.ai.pending_user_turn = None;
        self.ai.streaming_text.clear();
        self.dirty = true;
    }

    pub fn ai_cancel_models(&mut self) {
        if let Some(c) = self.ai.models_cancel.take() {
            c.cancel();
        }
        self.ai.models_busy = false;
        self.ai.models_req = self.ai.models_req.wrapping_add(1);
    }

    pub(super) fn ai_copy_latest_reply(&mut self) {
        if let Some(reply) = self.ai.latest_reply_for_yank() {
            let lines = reply.lines().count().max(1);
            self.clipboard_request = Some(reply);
            self.toast(Level::Info, format!("copied AI reply ({lines} line(s))"));
        } else {
            self.toast(Level::Info, "no AI reply to copy".into());
        }
    }

    pub(super) fn ai_clear_thread(&mut self) {
        self.ai_cancel();
        self.ai.clear_thread();
        self.ai.input.clear();
        self.ai.pending_resume = None;
        self.toast(Level::Info, "AI conversation cleared".into());
    }

    // ----- entrypoints (ge, Space a, Space A, Space q, Space m) ------------------------

    pub(super) fn ai_explain(&mut self) {
        self.start_ai_intent(PendingAiIntent::Explain);
    }

    pub(super) fn ai_explain_file(&mut self) {
        self.start_ai_intent(PendingAiIntent::ExplainFile);
    }

    pub(super) fn ai_open_question_input(&mut self) {
        self.open_ai_panel(true);
        self.ai.input_focused = true;
        self.dirty = true;
    }

    pub(super) fn ai_submit_question(&mut self) {
        let q = self.ai.input.text.trim().to_string();
        self.ai.input.clear();
        self.ai.input_focused = false;
        if q.is_empty() {
            return;
        }
        self.start_ai_intent(PendingAiIntent::FollowUp(q));
    }

    pub(super) fn resume_pending_ai(&mut self) {
        let Some(intent) = self.ai.pending_resume.take() else { return };
        // Only auto-resume if both key and model are now configured.
        if self.cfg.ai.key_source() == ApiKeySource::Missing || self.ai.active_model.is_none() {
            return;
        }
        self.start_ai_intent(intent);
    }

    fn start_ai_intent(&mut self, intent: PendingAiIntent) {
        // 1. Check API key + model configured BEFORE opening `AiPanel`, so cancelling setup
        // (`Esc` in Settings or ModelPicker) does not leave an empty AI pane open.
        if self.cfg.ai.key_source() == ApiKeySource::Missing {
            self.ai.pending_resume = Some(intent);
            self.toast(Level::Info, "Configure a Gemini API key (or set GEMINI_API_KEY) to continue".into());
            self.open_settings();
            return;
        }
        let Some(model) = self.ai.active_model.clone() else {
            self.ai.pending_resume = Some(intent);
            self.toast(Level::Info, "Select a Gemini model to continue".into());
            self.open_model_picker(false);
            return;
        };
        self.open_ai_panel(true);
        let base_url = match self.cfg.ai.effective_base_url() {
            Ok(u) => u,
            Err(e) => {
                self.ai.streaming_error = Some(e.clone());
                self.toast(Level::Error, e);
                return;
            }
        };

        // Follow-up on an existing anchored thread skips rebuilding Turn 1's context.
        if let PendingAiIntent::FollowUp(ref q) = intent
            && let Some(thread) = self.ai.thread.clone()
        {
            self.ai_cancel();
            let rq = redact_text(q);
            if rq.count > 0 {
                self.toast(Level::Warn, format!("Redacted {} potential secret(s) from follow-up question", rq.count));
            }
            let safe_q = rq.text;
            let trimmed_hist = trim_followup_turns(&thread.turns, Some(&safe_q), FOLLOWUP_HISTORY_BUDGET_CHARS);
            let mut key_turns = trimmed_hist;
            key_turns.push(ChatTurn { role: TurnRole::User, text: safe_q.clone() });
            let temperature = self.cfg.ai.clamped_temperature();
            let max_output_tokens = self.cfg.ai.max_output_tokens;
            let cache_key = CacheKey::build(
                &base_url,
                &model,
                thread.context.mode,
                temperature,
                max_output_tokens,
                &thread.context.canonical_text,
                thread.context.initial_question.as_deref(),
                &key_turns,
            );
            let prep = PreparedRequest {
                context: thread.context,
                history: thread.turns,
                pending_user: Some(safe_q),
                model,
                base_url,
                allow_insecure_http: self.cfg.ai.allow_insecure_http,
                temperature,
                max_output_tokens,
                cache_key,
                bypass_cache: false,
                is_followup: true,
                is_regenerate: false,
            };
            self.proceed_after_context(prep);
            return;
        }

        // Fresh Turn 1: requires an open file.
        let Some(buf) = self.code.buf.clone() else {
            self.toast(Level::Info, "open a file first to ask AI".into());
            return;
        };
        let target = match &intent {
            PendingAiIntent::Explain => {
                if let Some((anchor, linewise)) = self.code.visual {
                    let a = view::clamp(&buf, anchor);
                    let c = view::clamp(&buf, self.code.cur);
                    let (s, e) = if a <= c { (a, c) } else { (c, a) };
                    ContextTarget::Selection {
                        start_line: s.line,
                        start_col: s.col,
                        end_line: e.line,
                        end_col: e.col,
                        linewise,
                    }
                } else {
                    ContextTarget::Symbol { line: self.code.cur.line, col: self.code.cur.col }
                }
            }
            PendingAiIntent::ExplainFile => ContextTarget::File,
            PendingAiIntent::FollowUp(q) => {
                let selection = self.code.visual.map(|(anchor, linewise)| {
                    let a = view::clamp(&buf, anchor);
                    let c = view::clamp(&buf, self.code.cur);
                    let (s, e) = if a <= c { (a, c) } else { (c, a) };
                    (s.line, s.col, e.line, e.col, linewise)
                });
                ContextTarget::Question { text: q.clone(), line: self.code.cur.line, col: self.code.cur.col, selection }
            }
        };

        self.ai_cancel();
        let req_id = self.next_req();
        let cancel = CancelToken::new();
        self.ai.req_id = req_id;
        self.ai.cancel = Some(cancel.clone());
        self.ai.busy = true;
        self.ai.busy_label = "Building context…";
        self.ai.streaming_error = None;
        self.ai.streaming_warning = None;
        self.ai.streaming_thinking = false;
        self.ai.last_from_cache = false;
        self.ai.stick_bottom = true;

        let syn = self.syntax_for(&buf);
        let imported = syn.map(|s| s.imported.clone()).unwrap_or_default();
        let local_symbols = syn.map(|s| s.extract.symbols.clone()).unwrap_or_default();
        let local_imports = syn.map(|s| s.extract.imports.clone()).unwrap_or_default();
        let reader = self.index.as_ref().map(|svc| svc.reader());
        let lsp = self.lsp.ready_client(buf.lang);
        let input = ContextInput {
            root: self.root.clone(),
            rel_path: self.rel(&buf.path),
            buf,
            imported,
            local_symbols,
            local_imports,
            reader,
            lsp,
            target,
            budget_chars: self.cfg.ai.clamped_context_budget(),
        };
        let tx = self.tx.clone();
        self.pool.spawn(move || {
            let result = build_context(&input, cancel.flag());
            let _ = tx.send(AppEvent::AiContextBuilt { req: req_id, result });
        });
    }

    pub(super) fn ai_regenerate(&mut self) {
        let Some(thread) = self.ai.thread.clone() else {
            return self.ai_explain();
        };
        if self.cfg.ai.key_source() == ApiKeySource::Missing {
            self.open_settings();
            return;
        }
        let Some(model) = self.ai.active_model.clone() else {
            self.open_model_picker(false);
            return;
        };
        let base_url = match self.cfg.ai.effective_base_url() {
            Ok(u) => u,
            Err(e) => return self.toast(Level::Error, e),
        };
        self.ai_cancel();
        let mut history = thread.turns;
        if history.last().is_some_and(|t| t.role == TurnRole::Model) {
            history.pop();
        }
        let pending_user =
            if history.last().is_some_and(|t| t.role == TurnRole::User) { history.pop().map(|t| t.text) } else { None };
        let is_followup = pending_user.is_some();
        let mut key_turns = trim_followup_turns(&history, pending_user.as_deref(), FOLLOWUP_HISTORY_BUDGET_CHARS);
        if let Some(q) = &pending_user {
            key_turns.push(ChatTurn { role: TurnRole::User, text: q.clone() });
        }
        let temperature = self.cfg.ai.clamped_temperature();
        let max_output_tokens = self.cfg.ai.max_output_tokens;
        let cache_key = CacheKey::build(
            &base_url,
            &model,
            thread.context.mode,
            temperature,
            max_output_tokens,
            &thread.context.canonical_text,
            thread.context.initial_question.as_deref(),
            &key_turns,
        );
        // Bypass cache when explicitly regenerating on the same model; if model changed,
        // `cache_key` already differs (and bypassing guarantees a fresh generation).
        let prep = PreparedRequest {
            context: thread.context,
            history,
            pending_user,
            model,
            base_url,
            allow_insecure_http: self.cfg.ai.allow_insecure_http,
            temperature,
            max_output_tokens,
            cache_key,
            bypass_cache: true,
            is_followup,
            is_regenerate: true,
        };
        self.proceed_after_context(prep);
    }

    pub(super) fn handle_ai_context_built(&mut self, req: u64, result: Result<BuiltContext, ContextError>) {
        if req != self.ai.req_id {
            return;
        }
        self.ai.busy = false;
        self.ai.busy_label = "";
        self.dirty = true;
        let built = match result {
            Ok(b) => b,
            Err(ContextError::Cancelled) => return,
            Err(ContextError::Denylisted(msg)) => {
                self.ai.streaming_error = Some(msg.clone());
                self.toast(Level::Warn, msg);
                return;
            }
        };
        let Some(model) = self.ai.active_model.clone() else {
            if self.overlay.is_none() {
                self.open_model_picker(false);
            } else {
                self.toast(Level::Info, "Select a Gemini model to continue".into());
            }
            return;
        };
        let base_url = match self.cfg.ai.effective_base_url() {
            Ok(u) => u,
            Err(e) => {
                self.ai.streaming_error = Some(e.clone());
                self.toast(Level::Error, e);
                return;
            }
        };
        let temperature = self.cfg.ai.clamped_temperature();
        let max_output_tokens = self.cfg.ai.max_output_tokens;
        let cache_key = CacheKey::build(
            &base_url,
            &model,
            built.mode,
            temperature,
            max_output_tokens,
            &built.canonical_text,
            built.initial_question.as_deref(),
            &[],
        );
        let prep = PreparedRequest {
            context: built,
            history: Vec::new(),
            pending_user: None,
            model,
            base_url,
            allow_insecure_http: self.cfg.ai.allow_insecure_http,
            temperature,
            max_output_tokens,
            cache_key,
            bypass_cache: false,
            is_followup: false,
            is_regenerate: false,
        };
        self.proceed_after_context(prep);
    }

    fn proceed_after_context(&mut self, prep: PreparedRequest) {
        // 4. Informed consent BEFORE cache/network so first remote send in a repo (or to a new
        // destination host/origin) always shows the real Context Manifest.
        if !self.ai.consent.status_for(&self.root, &prep.base_url).is_allowed() {
            if self.overlay.is_some() {
                // Never overwrite an active modal (e.g., Settings or Theme Picker) from an
                // asynchronous worker completion; pause cleanly and let the user retry.
                self.ai.pending_stream = None;
                self.ai.pending_user_turn = None;
                self.toast(
                    Level::Info,
                    "AI consent needed — close the current dialog and retry to review context".into(),
                );
                self.dirty = true;
                return;
            }
            let host = url::Url::parse(&prep.base_url)
                .ok()
                .and_then(|u| u.host_str().map(str::to_string))
                .unwrap_or_else(|| prep.base_url.clone());
            self.overlay = Some(Overlay::ConfirmAiSend(ConfirmAiState {
                manifest: prep.context.manifest.clone(),
                host,
                model: prep.model.clone(),
                mode: prep.context.mode,
            }));
            self.ai.pending_stream = Some(prep);
            self.dirty = true;
            return;
        }
        self.dispatch_prepared(prep);
    }

    fn dispatch_prepared(&mut self, prep: PreparedRequest) {
        // Apply thread baseline.
        if !prep.is_followup {
            self.ai.thread = Some(AiThread { context: prep.context.clone(), turns: Vec::new() });
            self.ai.scroll = 0;
        } else if prep.is_regenerate {
            self.ai.thread = Some(AiThread { context: prep.context.clone(), turns: prep.history.clone() });
        }
        self.ai.pending_user_turn = prep.pending_user.clone();
        self.ai.streaming_text.clear();
        self.ai.streaming_thinking = false;
        self.ai.streaming_warning = None;
        self.ai.streaming_error = None;
        self.ai.streaming_model = Some(prep.model.clone());
        self.ai.stick_bottom = true;
        self.ai.last_from_cache = false;

        // 5. Check pre-nonce LRU cache.
        if !prep.bypass_cache
            && let Some(cached) = self.ai.cache.get(&prep.cache_key).map(str::to_string)
        {
            if let Some(thread) = &mut self.ai.thread {
                if let Some(q) = self.ai.pending_user_turn.take() {
                    thread.turns.push(ChatTurn { role: TurnRole::User, text: q });
                }
                thread.turns.push(ChatTurn { role: TurnRole::Model, text: cached });
            }
            self.ai.last_from_cache = true;
            self.ai.pending_stream = None;
            self.dirty = true;
            return;
        }

        // 6. Resolve API key off the UI thread (in case `api_key_cmd` runs a subprocess).
        let Some(slot) = ThreadSlot::try_acquire(&self.ai.inflight_threads, MAX_INFLIGHT_AI_THREADS) else {
            self.ai.pending_stream = None;
            self.ai.pending_user_turn = None;
            let msg = "Too many AI requests still shutting down — please wait a moment and retry.".to_string();
            self.ai.streaming_error = Some(msg.clone());
            self.toast(Level::Warn, msg);
            self.dirty = true;
            return;
        };
        let req_id = self.next_req();
        let cancel = CancelToken::new();
        let cancel_worker = cancel.clone();
        self.ai.req_id = req_id;
        self.ai.cancel = Some(cancel);
        self.ai.busy = true;
        self.ai.busy_label = "Resolving key…";
        self.ai.pending_stream = Some(prep);

        let cfg = self.cfg.ai.clone();
        let tx = self.tx.clone();
        if let Err(e) = std::thread::Builder::new().name("srcscope-ai-key".into()).spawn(move || {
            let _slot = slot;
            let res = cfg.resolve_api_key_cancellable(Some(cancel_worker.flag()));
            let _ = tx.send(AppEvent::AiKeyResolved { req: req_id, result: res });
        }) {
            self.ai.busy = false;
            self.ai.busy_label = "";
            self.ai.cancel = None;
            self.ai.pending_stream = None;
            self.ai.pending_user_turn = None;
            let msg = format!("Failed to start AI key worker: {e}");
            self.ai.streaming_error = Some(msg.clone());
            self.toast(Level::Error, msg);
        }
        self.dirty = true;
    }

    pub(super) fn handle_ai_key_resolved(
        &mut self,
        req: u64,
        result: Result<Option<(SecretString, ApiKeySource)>, String>,
    ) {
        if req != self.ai.req_id {
            return;
        }
        let Some(prep) = self.ai.pending_stream.clone() else {
            self.ai.busy = false;
            return;
        };
        // Re-verify destination-bound repo consent right before hitting the network in case the
        // user revoked it or changed `base_url` while `api_key_cmd` was executing.
        if !self.ai.consent.status_for(&self.root, &prep.base_url).is_allowed() {
            self.ai.busy = false;
            self.ai.busy_label = "";
            self.ai.cancel = None;
            self.ai.pending_stream = None;
            self.ai.pending_user_turn = None;
            self.dirty = true;
            return;
        }
        let api_key = match result {
            Ok(Some((k, _))) => k,
            Ok(None) => {
                self.ai.busy = false;
                self.ai.pending_stream = None;
                self.ai.pending_user_turn = None;
                self.ai.streaming_error = Some("No Gemini API key configured — press S to add one.".into());
                self.dirty = true;
                return;
            }
            Err(e) => {
                self.ai.busy = false;
                self.ai.pending_stream = None;
                self.ai.pending_user_turn = None;
                self.ai.streaming_error = Some(e.clone());
                self.toast(Level::Error, e);
                self.dirty = true;
                return;
            }
        };

        let mut avoid: Vec<&str> = vec![prep.context.canonical_text.as_str()];
        if let Some(q) = prep.context.initial_question.as_deref() {
            avoid.push(q);
        }
        if let Some(q) = prep.pending_user.as_deref() {
            avoid.push(q);
        }
        let nonce = match generate_nonce(&avoid) {
            Ok(n) => n,
            Err(e) => {
                self.ai.busy = false;
                self.ai.pending_stream = None;
                self.ai.pending_user_turn = None;
                self.ai.streaming_error = Some(e);
                self.dirty = true;
                return;
            }
        };
        let payload = build_gemini_payload(
            prep.context.mode,
            &prep.context.canonical_text,
            prep.context.initial_question.as_deref(),
            &prep.history,
            prep.pending_user.as_deref(),
            prep.temperature,
            prep.max_output_tokens,
            &nonce,
        );
        let Some(slot) = ThreadSlot::try_acquire(&self.ai.inflight_threads, MAX_INFLIGHT_AI_THREADS) else {
            self.ai.busy = false;
            self.ai.busy_label = "";
            self.ai.cancel = None;
            self.ai.pending_stream = None;
            self.ai.pending_user_turn = None;
            let msg = "Too many AI streams still shutting down — please wait a moment and retry.".to_string();
            self.ai.streaming_error = Some(msg.clone());
            self.toast(Level::Warn, msg);
            self.dirty = true;
            return;
        };
        self.ai.busy_label = "Contacting Gemini…";
        let cancel = self.ai.cancel.clone().unwrap_or_default();
        let provider = self.ai.provider.clone();
        let tx = self.tx.clone();
        if let Err(e) = std::thread::Builder::new().name("srcscope-ai-http".into()).spawn(move || {
            let _slot = slot;
            let sreq = StreamRequest {
                base_url: &prep.base_url,
                allow_insecure_http: prep.allow_insecure_http,
                api_key: &api_key,
                model: &prep.model,
                payload_json: &payload,
            };
            let mut cb = |ev: StreamEvent| tx.send(AppEvent::AiStream { req, event: Ok(ev) }).is_ok();
            if let Err(e) = provider.stream_generate(&sreq, &cancel, &mut cb) {
                // Scrub the raw API key defensively even though `client.rs` never logs headers.
                let key_str = api_key.expose_secret();
                let safe =
                    if !key_str.is_empty() && e.contains(key_str) { e.replace(key_str, "[REDACTED]") } else { e };
                let _ = tx.send(AppEvent::AiStream { req, event: Err(safe) });
            }
        }) {
            self.ai.busy = false;
            self.ai.busy_label = "";
            self.ai.cancel = None;
            self.ai.pending_stream = None;
            self.ai.pending_user_turn = None;
            let msg = format!("Failed to start AI HTTP worker: {e}");
            self.ai.streaming_error = Some(msg.clone());
            self.toast(Level::Error, msg);
        }
        self.dirty = true;
    }

    pub(super) fn handle_ai_stream(&mut self, req: u64, event: Result<StreamEvent, String>) {
        if req != self.ai.req_id {
            return;
        }
        self.dirty = true;
        match event {
            Ok(StreamEvent::Thinking) => {
                self.ai.streaming_thinking = true;
                self.ai.busy_label = "Thinking…";
            }
            Ok(StreamEvent::Delta(chunk)) => {
                self.ai.streaming_thinking = false;
                self.ai.busy_label = "Streaming…";
                let rem = MAX_STREAM_REPLY_BYTES.saturating_sub(self.ai.streaming_text.len());
                if rem == 0 {
                    if let Some(c) = &self.ai.cancel {
                        c.cancel();
                    }
                    self.ai.streaming_warning = Some("Response truncated at 512 KiB safety limit.".into());
                } else if chunk.len() > rem {
                    let clipped = crate::util::truncate_on_char_boundary(&chunk, rem);
                    self.ai.streaming_text.push_str(clipped);
                    if let Some(c) = &self.ai.cancel {
                        c.cancel();
                    }
                    self.ai.streaming_warning = Some("Response truncated at 512 KiB safety limit.".into());
                } else {
                    self.ai.streaming_text.push_str(&chunk);
                }
            }
            Ok(StreamEvent::Done(reason)) => {
                self.ai.busy = false;
                self.ai.busy_label = "";
                self.ai.streaming_thinking = false;
                self.ai.cancel = None;
                let reply = std::mem::take(&mut self.ai.streaming_text);
                let prep = self.ai.pending_stream.take();
                let was_truncated = self.ai.streaming_warning.is_some();
                if let Some(w) = reason.warning() {
                    self.ai.streaming_warning = Some(w);
                }
                if !reply.trim().is_empty() {
                    if let Some(thread) = &mut self.ai.thread {
                        if let Some(q) = self.ai.pending_user_turn.take() {
                            thread.turns.push(ChatTurn { role: TurnRole::User, text: q });
                        }
                        thread.turns.push(ChatTurn { role: TurnRole::Model, text: reply.clone() });
                    }
                    if reason.is_cacheable()
                        && !was_truncated
                        && let Some(p) = prep
                    {
                        self.ai.cache.insert(p.cache_key, reply);
                    }
                } else {
                    self.ai.pending_user_turn = None;
                    if self.ai.streaming_warning.is_none() {
                        self.ai.streaming_error = Some("Gemini returned an empty response.".into());
                    }
                }
            }
            Err(e) => {
                self.ai.busy = false;
                self.ai.busy_label = "";
                self.ai.streaming_thinking = false;
                self.ai.cancel = None;
                self.ai.pending_stream = None;
                // Do NOT persist partial/failed turn into `thread.turns` (keeps strict alternation).
                self.ai.pending_user_turn = None;
                self.ai.streaming_text.clear();
                self.ai.streaming_error = Some(e.clone());
                self.toast(Level::Error, e);
            }
        }
    }

    // ----- AI panel key & mouse handling -----------------------------------------------

    pub(super) fn ai_panel_key(&mut self, key: KeyEvent) -> bool {
        if self.ai.input_focused {
            match key.code {
                KeyCode::Esc => {
                    self.ai.input_focused = false;
                    return true;
                }
                KeyCode::Enter => {
                    self.ai_submit_question();
                    return true;
                }
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.ai.input.clear();
                    self.ai.input_focused = false;
                    return true;
                }
                _ => {
                    let _ = self.ai.input.handle_edit_key(key, MAX_QUESTION_BYTES);
                    return true;
                }
            }
        }
        let max_scroll = self.last_frame(|t| match t {
            HitTarget::AiBody { max_scroll } => Some(max_scroll),
            _ => None,
        });
        let limit = max_scroll.unwrap_or(usize::MAX);
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let plain = !ctrl && !alt;
        match key.code {
            KeyCode::Char('j') if plain => {
                self.ai.scroll = self.ai.scroll.saturating_add(1).min(limit);
                if max_scroll.is_some_and(|m| self.ai.scroll >= m) {
                    self.ai.stick_bottom = true;
                }
                true
            }
            KeyCode::Down if !alt => {
                self.ai.scroll = self.ai.scroll.saturating_add(1).min(limit);
                if max_scroll.is_some_and(|m| self.ai.scroll >= m) {
                    self.ai.stick_bottom = true;
                }
                true
            }
            KeyCode::Char('k') if plain => {
                self.ai.scroll = self.ai.scroll.saturating_sub(1);
                self.ai.stick_bottom = false;
                true
            }
            KeyCode::Up if !alt => {
                self.ai.scroll = self.ai.scroll.saturating_sub(1);
                self.ai.stick_bottom = false;
                true
            }
            KeyCode::Char('d') if ctrl && !alt => {
                self.ai.scroll = self.ai.scroll.saturating_add(10).min(limit);
                if max_scroll.is_some_and(|m| self.ai.scroll >= m) {
                    self.ai.stick_bottom = true;
                }
                true
            }
            KeyCode::Char('u') if ctrl && !alt => {
                self.ai.scroll = self.ai.scroll.saturating_sub(10);
                self.ai.stick_bottom = false;
                true
            }
            KeyCode::PageDown if !alt => {
                self.ai.scroll = self.ai.scroll.saturating_add(20).min(limit);
                if max_scroll.is_some_and(|m| self.ai.scroll >= m) {
                    self.ai.stick_bottom = true;
                }
                true
            }
            KeyCode::PageUp if !alt => {
                self.ai.scroll = self.ai.scroll.saturating_sub(20);
                self.ai.stick_bottom = false;
                true
            }
            KeyCode::Char('G') if plain => {
                if let Some(m) = max_scroll {
                    self.ai.scroll = m;
                }
                self.ai.stick_bottom = true;
                true
            }
            KeyCode::Char('g') if plain => {
                self.ai.scroll = 0;
                self.ai.stick_bottom = false;
                true
            }
            KeyCode::Char('r') if plain => {
                self.ai_regenerate();
                true
            }
            KeyCode::Char('c') if plain => {
                self.ai_clear_thread();
                true
            }
            KeyCode::Char('y') if plain => {
                self.ai_copy_latest_reply();
                true
            }
            KeyCode::Char('m') if plain => {
                self.open_model_picker(false);
                true
            }
            KeyCode::Char('S') if plain => {
                self.open_settings();
                true
            }
            KeyCode::Char('i') | KeyCode::Char('a') if plain => {
                self.ai.input_focused = true;
                true
            }
            KeyCode::Char('q') if plain => {
                self.close_ai_panel();
                true
            }
            KeyCode::Esc if plain => {
                if self.ai.busy {
                    self.ai_cancel();
                    self.toast(Level::Info, "AI request cancelled".into());
                } else {
                    self.close_ai_panel();
                }
                true
            }
            _ => false,
        }
    }

    pub(super) fn ai_wheel(&mut self, max_scroll: usize, delta: isize) {
        let next = (self.ai.scroll as isize + delta).clamp(0, max_scroll as isize) as usize;
        self.ai.scroll = next;
        self.ai.stick_bottom = delta >= 0 && next >= max_scroll;
    }

    // ----- ConfirmAiSend overlay -------------------------------------------------------

    pub(super) fn confirm_ai_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => self.approve_ai_send(true),
            KeyCode::Char('o') | KeyCode::Char('O') => self.approve_ai_send(false),
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => self.cancel_ai_send(),
            _ => {}
        }
    }

    pub(super) fn confirm_ai_mouse(&mut self, ev: MouseEvent, hit: Option<Region>) {
        if !matches!(ev.kind, MouseEventKind::Down(MouseButton::Left)) {
            return;
        }
        match hit.map(|r| r.target) {
            Some(HitTarget::ConfirmAiAlways) => self.approve_ai_send(true),
            Some(HitTarget::ConfirmAiSession) => self.approve_ai_send(false),
            Some(HitTarget::ConfirmAiCancel) | None => self.cancel_ai_send(),
            _ => {}
        }
    }

    fn approve_ai_send(&mut self, always: bool) {
        self.overlay = None;
        let prep = self.ai.pending_stream.take();
        let base_url = prep
            .as_ref()
            .map(|p| p.base_url.clone())
            .or_else(|| self.cfg.ai.effective_base_url().ok())
            .unwrap_or_else(|| DEFAULT_GEMINI_BASE_URL.to_string());
        if always {
            if let Err(e) = self.ai.consent.allow_always_for(&self.root, &base_url, self.ai.consent_path.as_deref()) {
                self.toast(Level::Warn, format!("could not persist AI consent (allowing this session): {e}"));
                self.ai.consent.allow_session_for(&base_url);
            }
        } else {
            self.ai.consent.allow_session_for(&base_url);
        }
        if let Some(prep) = prep {
            self.dispatch_prepared(prep);
        }
    }

    fn cancel_ai_send(&mut self) {
        self.overlay = None;
        self.ai.pending_stream = None;
        self.toast(Level::Info, "AI request cancelled".into());
    }

    // ----- Model picker (Space m / AiPanel m / :model) ---------------------------------

    pub(super) fn set_ai_model(&mut self, raw: &str, persist: bool) {
        let model = match normalize_model_id(raw) {
            Ok(m) => m,
            Err(e) => return self.toast(Level::Error, e),
        };
        self.ai.active_model = Some(model.clone());
        self.cfg.ai.model = Some(model.clone());
        if persist {
            if let Some(path) = self.config_path.clone() {
                if let Err(e) = patch_toml_file(&path, &[("ai", "model", Some(toml::Value::String(model.clone())))]) {
                    self.toast(Level::Warn, format!("model set to {model} (could not save config: {e})"));
                } else {
                    self.toast(Level::Info, format!("Gemini model set to {model}"));
                }
            } else {
                self.toast(Level::Info, format!("Gemini model set to {model} (session only: no config path)"));
            }
        } else {
            self.toast(Level::Info, format!("Gemini model set to {model} (session only)"));
        }
        self.dirty = true;
    }

    pub(super) fn open_model_picker(&mut self, from_settings: bool) {
        let saved_settings = if from_settings {
            match self.overlay.take() {
                Some(Overlay::Settings(s)) => Some(s),
                other => {
                    self.overlay = other;
                    None
                }
            }
        } else {
            None
        };
        self.overlay = Some(Overlay::ModelPicker(ModelPickerState {
            filter: TextInput::default(),
            sel: 0,
            scroll: 0,
            manual_scroll: false,
            from_settings,
            saved_settings,
        }));
        if self.ai.models_cache.is_none() && !self.ai.models_busy && self.cfg.ai.key_source() != ApiKeySource::Missing {
            self.fetch_models();
        }
        self.dirty = true;
    }

    pub(super) fn fetch_models(&mut self) {
        let base_url = match self.cfg.ai.effective_base_url() {
            Ok(u) => u,
            Err(e) => {
                self.ai.models_error = Some(e);
                return;
            }
        };
        if self.ai.models_busy {
            return;
        }
        let Some(slot) = ThreadSlot::try_acquire(&self.ai.inflight_threads, MAX_INFLIGHT_AI_THREADS) else {
            self.ai.models_error = Some("Too many AI requests in flight — please wait and retry.".into());
            self.dirty = true;
            return;
        };
        let req_id = self.next_req();
        let cancel = CancelToken::new();
        let cancel_worker = cancel.clone();
        self.ai.models_req = req_id;
        self.ai.models_cancel = Some(cancel);
        self.ai.models_busy = true;
        self.ai.models_error = None;
        let cfg = self.cfg.ai.clone();
        let allow_http = cfg.allow_insecure_http;
        let provider = self.ai.provider.clone();
        let tx = self.tx.clone();
        if let Err(e) = std::thread::Builder::new().name("srcscope-ai-models".into()).spawn(move || {
            let _slot = slot;
            let res = match cfg.resolve_api_key_cancellable(Some(cancel_worker.flag())) {
                Ok(Some((key, _))) => provider.list_models(&base_url, allow_http, &key, &cancel_worker).map_err(|e| {
                    let k = key.expose_secret();
                    if !k.is_empty() && e.contains(k) { e.replace(k, "[REDACTED]") } else { e }
                }),
                Ok(None) => Err("No Gemini API key configured (you can still type a custom model ID).".into()),
                Err(e) => Err(e),
            };
            let _ = tx.send(AppEvent::AiModelsLoaded { req: req_id, result: res });
        }) {
            self.ai.models_busy = false;
            self.ai.models_cancel = None;
            self.ai.models_error = Some(format!("Failed to start model-fetch worker: {e}"));
        }
        self.dirty = true;
    }

    pub(super) fn handle_ai_models_loaded(&mut self, req: u64, result: Result<Vec<ModelInfo>, String>) {
        if req != self.ai.models_req {
            return;
        }
        self.ai.models_busy = false;
        self.ai.models_cancel = None;
        match result {
            Ok(models) => {
                self.ai.models_cache = Some(models);
                self.ai.models_error = None;
            }
            Err(e) => {
                self.ai.models_error = Some(e);
            }
        }
        self.dirty = true;
    }

    pub(super) fn model_picker_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let models = self.ai.models_cache.as_deref().unwrap_or(&[]);
        let len = match &self.overlay {
            Some(Overlay::ModelPicker(mp)) => mp.filtered_rows(models).len(),
            _ => return,
        };
        match key.code {
            KeyCode::Esc => {
                self.close_model_picker(None);
                return;
            }
            KeyCode::Char('r') if ctrl => {
                self.fetch_models();
                return;
            }
            KeyCode::Down | KeyCode::Tab => {
                if let Some(Overlay::ModelPicker(mp)) = &mut self.overlay
                    && len > 0
                {
                    mp.sel = (mp.sel + 1) % len;
                    mp.manual_scroll = false;
                }
                return;
            }
            KeyCode::Char('j') if ctrl => {
                if let Some(Overlay::ModelPicker(mp)) = &mut self.overlay
                    && len > 0
                {
                    mp.sel = (mp.sel + 1) % len;
                    mp.manual_scroll = false;
                }
                return;
            }
            KeyCode::Up | KeyCode::BackTab => {
                if let Some(Overlay::ModelPicker(mp)) = &mut self.overlay
                    && len > 0
                {
                    mp.sel = (mp.sel + len - 1) % len;
                    mp.manual_scroll = false;
                }
                return;
            }
            KeyCode::Char('k') if ctrl => {
                if let Some(Overlay::ModelPicker(mp)) = &mut self.overlay
                    && len > 0
                {
                    mp.sel = (mp.sel + len - 1) % len;
                    mp.manual_scroll = false;
                }
                return;
            }
            KeyCode::Enter => {
                let chosen = match &self.overlay {
                    Some(Overlay::ModelPicker(mp)) => {
                        let rows = mp.filtered_rows(models);
                        rows.get(mp.sel).map(|r| match r {
                            ModelPickerRow::Model(m) => m.id.clone(),
                            ModelPickerRow::Custom(s) => s.clone(),
                        })
                    }
                    _ => None,
                };
                if let Some(raw) = chosen {
                    match normalize_model_id(&raw) {
                        Ok(norm) => self.close_model_picker(Some(norm)),
                        Err(e) => self.toast(Level::Error, e),
                    }
                }
                return;
            }
            _ => {}
        }
        if let Some(Overlay::ModelPicker(mp)) = &mut self.overlay
            && mp.filter.handle_edit_key(key, MAX_FILTER_BYTES)
        {
            mp.sel = 0;
            mp.scroll = 0;
            mp.manual_scroll = false;
        }
    }

    pub(super) fn model_picker_mouse(&mut self, ev: MouseEvent, hit: Option<Region>) {
        let models = self.ai.models_cache.as_deref().unwrap_or(&[]);
        let len = match &self.overlay {
            Some(Overlay::ModelPicker(mp)) => mp.filtered_rows(models).len(),
            _ => return,
        };
        match ev.kind {
            MouseEventKind::ScrollDown => {
                if let Some(Overlay::ModelPicker(mp)) = &mut self.overlay
                    && len > 0
                {
                    mp.sel = (mp.sel + 1).min(len - 1);
                    mp.manual_scroll = false;
                }
            }
            MouseEventKind::ScrollUp => {
                if let Some(Overlay::ModelPicker(mp)) = &mut self.overlay {
                    mp.sel = mp.sel.saturating_sub(1);
                    mp.manual_scroll = false;
                }
            }
            MouseEventKind::Down(MouseButton::Left) => match hit {
                Some(r) if matches!(r.target, HitTarget::ModelPickerList { .. }) => {
                    let HitTarget::ModelPickerList { first } = r.target else { return };
                    let idx = first + ev.row.saturating_sub(r.rect.y) as usize;
                    let chosen = match &self.overlay {
                        Some(Overlay::ModelPicker(mp)) => mp.filtered_rows(models).get(idx).map(|row| match row {
                            ModelPickerRow::Model(m) => m.id.clone(),
                            ModelPickerRow::Custom(s) => s.clone(),
                        }),
                        _ => None,
                    };
                    if let Some(raw) = chosen {
                        match normalize_model_id(&raw) {
                            Ok(norm) => self.close_model_picker(Some(norm)),
                            Err(e) => self.toast(Level::Error, e),
                        }
                    }
                }
                Some(r) if r.target == HitTarget::ModelPickerRefresh => self.fetch_models(),
                Some(r) if r.target == HitTarget::ModelPickerFrame => {}
                _ => self.close_model_picker(None),
            },
            _ => {}
        }
    }

    fn close_model_picker(&mut self, chosen: Option<String>) {
        let Some(Overlay::ModelPicker(mp)) = self.overlay.take() else { return };
        if self.ai.models_busy {
            self.ai_cancel_models();
        }
        if mp.from_settings {
            if let Some(mut s) = mp.saved_settings {
                if let Some(m) = chosen {
                    s.model = TextInput::from_string(m);
                }
                self.overlay = Some(Overlay::Settings(s));
            }
            return;
        }
        if let Some(m) = chosen {
            self.set_ai_model(&m, true);
            self.resume_pending_ai();
        } else {
            self.ai.pending_resume = None;
        }
    }
}
