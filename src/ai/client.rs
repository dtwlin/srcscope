//! Synchronous Google Gemini REST API client (`ureq` + `rustls` `ring` + platform verifier).
//!
//! Runs on dedicated OS worker threads (zero Tokio):
//! - Authenticates strictly via the `x-goog-api-key` header (never `?key=` in URLs).
//! - Disables redirects (`max_redirects(0)`) so credentials cannot leak cross-host.
//! - Honors `HTTP_PROXY` / `HTTPS_PROXY` / `NO_PROXY` for non-loopback hosts, and bypasses
//!   proxies for loopback hosts (`127.0.0.1`, `[::1]`, `localhost`).
//! - Parses SSE streams with a bounded `BufRead::read_until` loop, skipping Gemini thinking
//!   chunks (`part.thought == Some(true)`) behind [`StreamEvent::Thinking`].

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use secrecy::{ExposeSecret, SecretString};
use serde_json::Value;
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
use ureq::{Agent, Proxy};
use url::form_urlencoded;

use crate::ai::{AiProviderClient, FinishReason, ModelInfo, StreamEvent, StreamRequest};
use crate::config::{is_loopback_host, normalize_model_id, validate_base_url};
use crate::text;

const MAX_MODEL_PAGES: usize = 5;
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
const MAX_MODELS_BODY_BYTES: usize = 4 * 1024 * 1024;
const MAX_SSE_LINE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Debug, Default)]
pub struct GeminiClient;

impl GeminiClient {
    fn build_agent(base_url: &str, streaming: bool) -> Agent {
        let is_loopback =
            url::Url::parse(base_url).ok().and_then(|u| u.host_str().map(is_loopback_host)).unwrap_or(false);
        // `ring` is chosen intentionally over `aws-lc-rs` to keep builds free of CMake/Go/NASM
        // and strictly permissive for `cargo-deny`.
        #[allow(deprecated)]
        let provider = rustls::crypto::CryptoProvider::get_default()
            .cloned()
            .unwrap_or_else(|| Arc::new(rustls::crypto::ring::default_provider()));
        let tls = TlsConfig::builder()
            .provider(TlsProvider::Rustls)
            .root_certs(RootCerts::PlatformVerifier)
            .unversioned_rustls_crypto_provider(provider)
            .build();
        let proxy = if is_loopback { None } else { Proxy::try_from_env() };
        let mut cfg = Agent::config_builder()
            .tls_config(tls)
            .proxy(proxy)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_send_request(Some(Duration::from_secs(15)))
            .timeout_send_body(Some(Duration::from_secs(30)));
        if streaming {
            cfg = cfg
                .timeout_recv_response(Some(Duration::from_secs(90)))
                .timeout_recv_body(Some(Duration::from_secs(300)));
        } else {
            cfg = cfg.timeout_global(Some(Duration::from_secs(20)));
        }
        cfg.build().into()
    }
}

impl AiProviderClient for GeminiClient {
    fn list_models(
        &self,
        base_url: &str,
        allow_insecure_http: bool,
        api_key: &SecretString,
    ) -> Result<Vec<ModelInfo>, String> {
        let base = validate_base_url(base_url, allow_insecure_http)?;
        let agent = Self::build_agent(&base, false);
        let mut out: Vec<ModelInfo> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut page_token: Option<String> = None;

        for _ in 0..MAX_MODEL_PAGES {
            let mut url = format!("{base}/v1beta/models?pageSize=100");
            if let Some(tok) = &page_token {
                let encoded: String = form_urlencoded::byte_serialize(tok.as_bytes()).collect();
                url.push_str("&pageToken=");
                url.push_str(&encoded);
            }
            let resp = agent
                .get(&url)
                .header("x-goog-api-key", api_key.expose_secret())
                .header("accept", "application/json")
                .call()
                .map_err(|e| format!("failed to list Gemini models: {}", sanitize_transport_err(&e)))?;
            let status = resp.status().as_u16();
            if !(200..=299).contains(&status) {
                let body = read_bounded_string(resp.into_body().into_reader(), MAX_ERROR_BODY_BYTES);
                return Err(format_http_error(status, None, &body));
            }
            let body = read_bounded_string(resp.into_body().into_reader(), MAX_MODELS_BODY_BYTES);
            let parsed: Value = serde_json::from_str(&body).map_err(|e| format!("invalid /v1beta/models JSON: {e}"))?;
            if let Some(models) = parsed.get("models").and_then(Value::as_array) {
                for m in models {
                    let supports_gen = m
                        .get("supportedGenerationMethods")
                        .and_then(Value::as_array)
                        .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("generateContent")));
                    if !supports_gen {
                        continue;
                    }
                    let Some(raw_name) = m.get("name").and_then(Value::as_str) else { continue };
                    let Ok(id) = normalize_model_id(raw_name) else { continue };
                    if !seen.insert(id.clone()) {
                        continue;
                    }
                    let display_name = m
                        .get("displayName")
                        .and_then(Value::as_str)
                        .map(text::sanitize_inline)
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| id.clone());
                    let input_token_limit = m.get("inputTokenLimit").and_then(Value::as_u64);
                    let output_token_limit = m.get("outputTokenLimit").and_then(Value::as_u64);
                    out.push(ModelInfo { id, display_name, input_token_limit, output_token_limit });
                }
            }
            page_token = parsed
                .get("nextPageToken")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            if page_token.is_none() {
                break;
            }
        }
        // Sort Gemini models first, newest version IDs near the top.
        out.sort_by(|a, b| {
            let ag = !a.id.starts_with("gemini-");
            let bg = !b.id.starts_with("gemini-");
            ag.cmp(&bg).then(b.id.cmp(&a.id))
        });
        Ok(out)
    }

    fn stream_generate(
        &self,
        req: &StreamRequest<'_>,
        cancel: &AtomicBool,
        on_event: &mut dyn FnMut(StreamEvent) -> bool,
    ) -> Result<(), String> {
        if cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
        let base = validate_base_url(req.base_url, req.allow_insecure_http)?;
        let model = normalize_model_id(req.model)?;
        let url = format!("{base}/v1beta/models/{model}:streamGenerateContent?alt=sse");
        let agent = Self::build_agent(&base, true);
        let resp = agent
            .post(&url)
            .header("x-goog-api-key", req.api_key.expose_secret())
            .header("content-type", "application/json")
            .header("accept", "text/event-stream")
            .send(req.payload_json.as_bytes())
            .map_err(|e| format!("Gemini request failed: {}", sanitize_transport_err(&e)))?;
        if cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
        let status = resp.status().as_u16();
        if !(200..=299).contains(&status) {
            let body = read_bounded_string(resp.into_body().into_reader(), MAX_ERROR_BODY_BYTES);
            return Err(format_http_error(status, Some(&model), &body));
        }
        let reader = BufReader::new(resp.into_body().into_reader());
        read_sse_stream(reader, cancel, on_event)
    }
}

/// Parses a Gemini Server-Sent Events (`alt=sse`) stream from `reader`.
///
/// - Handles arbitrary byte-chunked UTF-8 safely via `read_until(b'\n')` (capped at 4 MiB/line).
/// - Skips `part.thought == Some(true)` reasoning chunks, emitting [`StreamEvent::Thinking`] once
///   per thinking streak.
/// - Handles `promptFeedback.blockReason` and embedded JSON `error` objects.
pub fn read_sse_stream<R: BufRead>(
    mut reader: R,
    cancel: &AtomicBool,
    on_event: &mut dyn FnMut(StreamEvent) -> bool,
) -> Result<(), String> {
    let mut line_buf: Vec<u8> = Vec::with_capacity(4096);
    let mut data_buf = String::new();
    let mut last_finish = FinishReason::Stop;
    let mut in_thinking = false;

    loop {
        if cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
        line_buf.clear();
        let n = read_bounded_line(&mut reader, &mut line_buf, MAX_SSE_LINE_BYTES)
            .map_err(|e| format!("SSE stream read error: {e}"))?;
        if n == 0 {
            if !data_buf.is_empty() {
                dispatch_sse_event(&data_buf, &mut in_thinking, &mut last_finish, on_event)?;
            }
            if !cancel.load(Ordering::Relaxed) {
                let _ = on_event(StreamEvent::Done(last_finish));
            }
            return Ok(());
        }
        while line_buf.ends_with(b"\n") || line_buf.ends_with(b"\r") {
            line_buf.pop();
        }
        if line_buf.is_empty() {
            if !data_buf.is_empty() {
                let keep_going = dispatch_sse_event(&data_buf, &mut in_thinking, &mut last_finish, on_event)?;
                data_buf.clear();
                if !keep_going {
                    return Ok(());
                }
            }
            continue;
        }
        let line = String::from_utf8_lossy(&line_buf);
        if line.starts_with(':') {
            continue; // SSE comment / keep-alive.
        }
        if let Some(rest) = line.strip_prefix("data:") {
            let payload = rest.strip_prefix(' ').unwrap_or(rest);
            if !data_buf.is_empty() {
                data_buf.push('\n');
            }
            data_buf.push_str(payload);
        }
    }
}

fn read_bounded_line<R: BufRead>(reader: &mut R, out: &mut Vec<u8>, max_bytes: usize) -> std::io::Result<usize> {
    let mut total = 0usize;
    loop {
        let avail = reader.fill_buf()?;
        if avail.is_empty() {
            return Ok(total);
        }
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if total + take > max_bytes {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "SSE line exceeded 4 MiB limit"));
            }
            out.extend_from_slice(&avail[..take]);
            reader.consume(take);
            return Ok(total + take);
        }
        let take = avail.len();
        if total + take > max_bytes {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "SSE line exceeded 4 MiB limit"));
        }
        out.extend_from_slice(avail);
        reader.consume(take);
        total += take;
    }
}

fn dispatch_sse_event(
    data: &str,
    in_thinking: &mut bool,
    last_finish: &mut FinishReason,
    on_event: &mut dyn FnMut(StreamEvent) -> bool,
) -> Result<bool, String> {
    let trimmed = data.trim();
    if trimmed.is_empty() || trimmed == "[DONE]" {
        return Ok(true);
    }
    let val: Value = serde_json::from_str(trimmed).map_err(|e| format!("invalid Gemini SSE JSON: {e}"))?;
    if let Some(msg) = val.pointer("/error/message").and_then(Value::as_str) {
        return Err(format!("Gemini API error: {}", clip_err(msg)));
    }
    if let Some(reason) = val.pointer("/promptFeedback/blockReason").and_then(Value::as_str)
        && !reason.is_empty()
    {
        return Err(format!("Prompt blocked by Gemini ({}).", text::sanitize_inline(reason)));
    }
    if let Some(cand) = val.pointer("/candidates/0") {
        if let Some(parts) = cand.pointer("/content/parts").and_then(Value::as_array) {
            for part in parts {
                if part.get("thought").and_then(Value::as_bool) == Some(true) {
                    if !*in_thinking {
                        *in_thinking = true;
                        if !on_event(StreamEvent::Thinking) {
                            return Ok(false);
                        }
                    }
                    continue;
                }
                if let Some(t) = part.get("text").and_then(Value::as_str)
                    && !t.is_empty()
                {
                    *in_thinking = false;
                    if !on_event(StreamEvent::Delta(t.to_string())) {
                        return Ok(false);
                    }
                }
            }
        }
        if let Some(fr) = cand.get("finishReason").and_then(Value::as_str)
            && !fr.is_empty()
        {
            *last_finish = FinishReason::from_api(fr);
        }
    }
    Ok(true)
}

fn read_bounded_string<R: Read>(reader: R, max_bytes: usize) -> String {
    let mut buf = Vec::new();
    let _ = reader.take(max_bytes as u64).read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

fn format_http_error(status: u16, model: Option<&str>, body: &str) -> String {
    match status {
        401 | 403 => format!("Gemini API key rejected (HTTP {status}) — check GEMINI_API_KEY or press S to update"),
        404 => match model {
            Some(m) => format!("Model '{m}' not found (HTTP 404) — press m to pick an available model"),
            None => "Gemini /v1beta/models endpoint not found (HTTP 404) — check base_url".into(),
        },
        429 => "Gemini rate limit or quota exceeded (HTTP 429) — wait or switch model (m)".into(),
        300..=399 => format!("Gemini endpoint returned redirect (HTTP {status}); redirects are disabled"),
        _ => {
            let api_msg = serde_json::from_str::<Value>(body)
                .ok()
                .and_then(|v| v.pointer("/error/message").and_then(Value::as_str).map(str::to_string));
            match api_msg {
                Some(m) => format!("Gemini API HTTP {status}: {}", clip_err(&m)),
                None => format!("Gemini API returned HTTP {status}"),
            }
        }
    }
}

fn sanitize_transport_err(e: &ureq::Error) -> String {
    // Strip any query string just in case a diagnostic mentions a URL.
    let s = e.to_string();
    let safe = match s.find("?key=") {
        Some(idx) => format!("{}?[redacted]", &s[..idx]),
        None => s,
    };
    clip_err(&safe)
}

fn clip_err(s: &str) -> String {
    let clean = text::sanitize_inline(s);
    if clean.len() > 200 { format!("{}…", crate::util::truncate_on_char_boundary(&clean, 200)) } else { clean }
}
