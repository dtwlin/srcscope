//! Safe streaming AI explanations (Google Gemini API).
//!
//! All network I/O is synchronous on dedicated OS worker threads (zero Tokio), sending
//! incremental updates back over the application's `mpsc::Sender<AppEvent>`.
//!
//! Pipeline order for every request:
//! 1. Verify API key and model are configured (otherwise prompt setup and auto-resume).
//! 2. Refuse denylisted target files immediately before context assembly or consent.
//! 3. Build mode-aware, tiered-budget context off the UI thread (`context.rs`) and redact
//!    secrets (`redact.rs`) to produce a visible [`ContextManifest`].
//! 4. Require per-repo consent showing the real manifest before the first remote call (`consent.rs`).
//! 5. Check the pre-nonce LRU cache (`cache.rs`).
//! 6. Stamp a fresh 128-bit hex CSPRNG dual-tag nonce (`prompts.rs`) and stream via `client.rs`.

pub mod cache;
pub mod client;
pub mod consent;
pub mod context;
pub mod prompts;
pub mod redact;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use secrecy::SecretString;

type CancelHook = (u64, Box<dyn FnOnce() + Send>);

/// Cooperative + socket-interrupting cancellation token for AI workers.
///
/// Polling [`Self::is_cancelled`] or [`Self::flag`] works everywhere, while [`Self::on_cancel`]
/// lets blocking I/O (such as `ureq::Agent::shutdown`) wake up immediately on cancellation
/// without waiting out multi-minute socket timeouts or spawning extra watchdog threads.
#[derive(Default)]
pub struct CancelToken {
    flag: AtomicBool,
    next_id: AtomicU64,
    hooks: Mutex<Vec<CancelHook>>,
}

/// RAII handle that unregisters a cancel hook when an operation finishes normally.
pub struct CancelGuard {
    token: Arc<CancelToken>,
    id: u64,
}

impl Drop for CancelGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.token.hooks.lock() {
            guard.retain(|(id, _)| *id != self.id);
        }
    }
}

impl CancelToken {
    pub fn new() -> Arc<CancelToken> {
        Arc::new(CancelToken::default())
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }

    pub fn flag(&self) -> &AtomicBool {
        &self.flag
    }

    /// Marks the token cancelled and invokes all registered interruption hooks immediately.
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::Release);
        let callbacks: Vec<CancelHook> = match self.hooks.lock() {
            Ok(mut guard) => std::mem::take(&mut *guard),
            Err(poisoned) => std::mem::take(&mut *poisoned.into_inner()),
        };
        for (_, cb) in callbacks {
            cb();
        }
    }

    /// Registers `f` to run immediately if cancelled (or right now if already cancelled).
    /// Dropping the returned [`CancelGuard`] unregisters `f` so captured resources (such as an
    /// `Agent` handle) are released promptly when the operation finishes normally.
    pub fn on_cancel(self: &Arc<Self>, f: impl FnOnce() + Send + 'static) -> CancelGuard {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut run_now = None;
        match self.hooks.lock() {
            Ok(mut guard) => {
                if self.flag.load(Ordering::Acquire) {
                    run_now = Some(f);
                } else {
                    guard.push((id, Box::new(f)));
                }
            }
            Err(_) => {
                if self.flag.load(Ordering::Acquire) {
                    run_now = Some(f);
                }
            }
        }
        if let Some(cb) = run_now {
            cb();
        }
        CancelGuard { token: self.clone(), id }
    }
}

/// Current prompt template version; bump whenever `systemInstruction` or mode templates
/// change so [`cache::AiCache`] keys stay distinct.
pub const PROMPT_VERSION: u32 = 1;

/// Which AI explanation entrypoint initiated Turn 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AiMode {
    /// `ge` / `Space a` on a callable (fn/method/macro/label), declaration, or assembly entry.
    ExplainSymbol,
    /// `ge` / `Space a` on a type (`struct`/`class`/`enum`/`trait`/`interface`/`union`).
    ExplainType,
    /// `ge` / `Space a` with an active visual selection (`v`/`V`).
    ExplainSelection,
    /// `Space A` for a whole-file architectural overview.
    ExplainFile,
    /// Cold-start `Space q` (no active thread yet): auto-captures current target plus user question.
    AskQuestion,
}

impl AiMode {
    pub fn label(self) -> &'static str {
        match self {
            AiMode::ExplainSymbol => "explain symbol",
            AiMode::ExplainType => "explain type",
            AiMode::ExplainSelection => "explain selection",
            AiMode::ExplainFile => "explain file",
            AiMode::AskQuestion => "ask AI",
        }
    }

    pub fn tag(self) -> u8 {
        match self {
            AiMode::ExplainSymbol => 1,
            AiMode::ExplainType => 2,
            AiMode::ExplainSelection => 3,
            AiMode::ExplainFile => 4,
            AiMode::AskQuestion => 5,
        }
    }
}

/// Speaker role in a Gemini `contents[]` multi-turn conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TurnRole {
    User,
    Model,
}

impl TurnRole {
    pub fn as_gemini_str(self) -> &'static str {
        match self {
            TurnRole::User => "user",
            TurnRole::Model => "model",
        }
    }
}

/// One completed follow-up turn stored in an active AI thread (after pinned Turn 1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatTurn {
    pub role: TurnRole,
    pub text: String,
}

/// Metadata for a `generateContent`-capable Gemini model returned by `/v1beta/models`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelInfo {
    /// Normalized ID without the leading `models/` prefix (e.g. `gemini-2.5-flash`).
    pub id: String,
    pub display_name: String,
    pub input_token_limit: Option<u64>,
    pub output_token_limit: Option<u64>,
}

impl ModelInfo {
    /// Compact token-limit suffix for the model picker, e.g. `1M in / 64k out`.
    pub fn limits_label(&self) -> String {
        match (self.input_token_limit, self.output_token_limit) {
            (Some(i), Some(o)) => format!("{} in / {} out", fmt_tokens(i), fmt_tokens(o)),
            (Some(i), None) => format!("{} in", fmt_tokens(i)),
            (None, Some(o)) => format!("{} out", fmt_tokens(o)),
            (None, None) => String::new(),
        }
    }
}

fn fmt_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        if n.is_multiple_of(1_000_000) {
            format!("{}M", n / 1_000_000)
        } else {
            format!("{:.1}M", n as f64 / 1_000_000.0)
        }
    } else if n >= 1_000 {
        format!("{}k", n / 1_000)
    } else {
        n.to_string()
    }
}

/// Terminal reason reported by Gemini on the final candidate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FinishReason {
    Stop,
    MaxTokens,
    Safety,
    Recitation,
    Other(String),
}

impl FinishReason {
    pub fn from_api(raw: &str) -> FinishReason {
        match raw {
            "STOP" | "" => FinishReason::Stop,
            "MAX_TOKENS" => FinishReason::MaxTokens,
            "SAFETY" | "PROHIBITED_CONTENT" | "BLOCKLIST" | "SPII" => FinishReason::Safety,
            "RECITATION" => FinishReason::Recitation,
            other => {
                let clean = crate::text::sanitize_inline(other);
                let clipped = crate::util::truncate_on_char_boundary(&clean, 64).to_string();
                FinishReason::Other(clipped)
            }
        }
    }

    pub fn is_cacheable(&self) -> bool {
        matches!(self, FinishReason::Stop)
    }

    pub fn warning(&self) -> Option<String> {
        match self {
            FinishReason::Stop => None,
            FinishReason::MaxTokens => Some("Response truncated (reached max output tokens).".into()),
            FinishReason::Safety => Some("Response stopped by Gemini safety filter.".into()),
            FinishReason::Recitation => Some("Response stopped by Gemini recitation filter.".into()),
            FinishReason::Other(r) => Some(format!("Response ended early ({r}).")),
        }
    }
}

/// Incremental streaming events emitted by an [`AiProviderClient`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamEvent {
    /// Model emitted a `thought: true` reasoning chunk (hidden behind a spinner).
    Thinking,
    /// Non-thought answer text delta.
    Delta(String),
    /// Stream finished cleanly (possibly with a warning finish reason such as `MAX_TOKENS`).
    Done(FinishReason),
}

/// Outbound request parameters passed across the internal provider boundary.
pub struct StreamRequest<'a> {
    pub base_url: &'a str,
    pub allow_insecure_http: bool,
    pub api_key: &'a SecretString,
    pub model: &'a str,
    pub payload_json: &'a str,
}

/// Internal boundary isolating Gemini wire transport so additional providers can be added
/// post-v0.1 without changing the UI, context builder, redactor, or cache.
pub trait AiProviderClient: Send + Sync {
    fn list_models(
        &self,
        base_url: &str,
        allow_insecure_http: bool,
        api_key: &SecretString,
        cancel: &Arc<CancelToken>,
    ) -> Result<Vec<ModelInfo>, String>;

    fn stream_generate(
        &self,
        req: &StreamRequest<'_>,
        cancel: &Arc<CancelToken>,
        on_event: &mut dyn FnMut(StreamEvent) -> bool,
    ) -> Result<(), String>;
}
