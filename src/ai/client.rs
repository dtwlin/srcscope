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

use crate::ai::{AiProviderClient, CancelToken, FinishReason, ModelInfo, StreamEvent, StreamRequest};
use crate::config::{is_loopback_host, normalize_model_id, validate_base_url};
use crate::text;

const MAX_MODEL_PAGES: usize = 5;
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
const MAX_MODELS_BODY_BYTES: usize = 4 * 1024 * 1024;
const MAX_SSE_LINE_BYTES: usize = 4 * 1024 * 1024;
const MAX_SSE_EVENT_BYTES: usize = 4 * 1024 * 1024;
/// Hard cap on total SSE wire bytes read per AI reply (guards against hostile comment/thought floods).
const MAX_SSE_TOTAL_BYTES: usize = 16 * 1024 * 1024;
/// Hard cap on total SSE events processed per AI reply.
const MAX_SSE_TOTAL_EVENTS: usize = 100_000;
/// Hard cap on cumulative streamed text bytes per AI reply (guards against runaway/malicious servers).
pub const MAX_STREAM_REPLY_BYTES: usize = 512 * 1024;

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
            .timeout_resolve(Some(Duration::from_secs(10)))
            .timeout_connect(Some(Duration::from_secs(10)))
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
        cancel: &Arc<CancelToken>,
    ) -> Result<Vec<ModelInfo>, String> {
        if cancel.is_cancelled() {
            return Ok(Vec::new());
        }
        let base = validate_base_url(base_url, allow_insecure_http)?;
        let agent = Self::build_agent(&base, false);
        let shutdown_agent = agent.clone();
        let _cancel_guard = cancel.on_cancel(move || shutdown_agent.shutdown());
        let mut out: Vec<ModelInfo> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut page_token: Option<String> = None;

        for _ in 0..MAX_MODEL_PAGES {
            if cancel.is_cancelled() {
                return Ok(Vec::new());
            }
            let mut url = format!("{base}/v1beta/models?pageSize=100");
            if let Some(tok) = &page_token {
                let encoded: String = form_urlencoded::byte_serialize(tok.as_bytes()).collect();
                url.push_str("&pageToken=");
                url.push_str(&encoded);
            }
            let resp = match agent
                .get(&url)
                .header("x-goog-api-key", api_key.expose_secret())
                .header("accept", "application/json")
                .call()
            {
                Ok(r) => r,
                Err(_) if cancel.is_cancelled() => return Ok(Vec::new()),
                Err(e) => return Err(format!("failed to list Gemini models: {}", sanitize_transport_err(&e))),
            };
            if cancel.is_cancelled() {
                return Ok(Vec::new());
            }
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
        cancel: &Arc<CancelToken>,
        on_event: &mut dyn FnMut(StreamEvent) -> bool,
    ) -> Result<(), String> {
        if cancel.is_cancelled() {
            return Ok(());
        }
        let base = validate_base_url(req.base_url, req.allow_insecure_http)?;
        let model = normalize_model_id(req.model)?;
        let url = format!("{base}/v1beta/models/{model}:streamGenerateContent?alt=sse");
        let agent = Self::build_agent(&base, true);
        let shutdown_agent = agent.clone();
        let _cancel_guard = cancel.on_cancel(move || shutdown_agent.shutdown());
        let resp = match agent
            .post(&url)
            .header("x-goog-api-key", req.api_key.expose_secret())
            .header("content-type", "application/json")
            .header("accept", "text/event-stream")
            .send(req.payload_json.as_bytes())
        {
            Ok(r) => r,
            Err(_) if cancel.is_cancelled() => return Ok(()),
            Err(e) => return Err(format!("Gemini request failed: {}", sanitize_transport_err(&e))),
        };
        if cancel.is_cancelled() {
            return Ok(());
        }
        let status = resp.status().as_u16();
        if !(200..=299).contains(&status) {
            let body = read_bounded_string(resp.into_body().into_reader(), MAX_ERROR_BODY_BYTES);
            if cancel.is_cancelled() {
                return Ok(());
            }
            return Err(format_http_error(status, Some(&model), &body));
        }
        let reader = BufReader::new(resp.into_body().into_reader());
        match read_sse_stream(reader, cancel.flag(), on_event) {
            Ok(()) => Ok(()),
            Err(_) if cancel.is_cancelled() => Ok(()),
            Err(e) => Err(e),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SseStep {
    Continue,
    Done,
    StopCallback,
}

/// Parses a Gemini Server-Sent Events (`alt=sse`) stream from `reader`.
///
/// - Handles arbitrary byte-chunked UTF-8 safely via `read_until(b'\n')` (capped at 4 MiB/line,
///   4 MiB/event, 16 MiB total wire bytes, 100k events, and 512 KiB emitted text).
/// - Skips `part.thought == Some(true)` reasoning chunks, emitting [`StreamEvent::Thinking`] once
///   per thinking streak.
/// - Handles `data: [DONE]`, `promptFeedback.blockReason`, and embedded JSON `error` objects.
pub fn read_sse_stream<R: BufRead>(
    mut reader: R,
    cancel: &AtomicBool,
    on_event: &mut dyn FnMut(StreamEvent) -> bool,
) -> Result<(), String> {
    let mut line_buf: Vec<u8> = Vec::with_capacity(4096);
    let mut data_buf = String::new();
    let mut last_finish = FinishReason::Stop;
    let mut in_thinking = false;
    let mut emitted_bytes = 0usize;
    let mut total_wire_bytes = 0usize;
    let mut total_events = 0usize;

    loop {
        if cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
        line_buf.clear();
        let n = read_bounded_line(&mut reader, &mut line_buf, MAX_SSE_LINE_BYTES)
            .map_err(|e| format!("SSE stream read error: {e}"))?;
        if cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
        total_wire_bytes = total_wire_bytes.saturating_add(n);
        if total_wire_bytes > MAX_SSE_TOTAL_BYTES {
            return Err("SSE stream exceeded 16 MiB wire safety limit".into());
        }
        if n == 0 {
            if !data_buf.is_empty() {
                let step =
                    dispatch_sse_event(&data_buf, &mut in_thinking, &mut last_finish, &mut emitted_bytes, on_event)?;
                if step == SseStep::StopCallback {
                    return Ok(());
                }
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
                total_events += 1;
                if total_events > MAX_SSE_TOTAL_EVENTS {
                    return Err("SSE stream exceeded maximum event count".into());
                }
                let step =
                    dispatch_sse_event(&data_buf, &mut in_thinking, &mut last_finish, &mut emitted_bytes, on_event)?;
                data_buf.clear();
                match step {
                    SseStep::Continue => {}
                    SseStep::Done => {
                        if !cancel.load(Ordering::Relaxed) {
                            let _ = on_event(StreamEvent::Done(last_finish));
                        }
                        return Ok(());
                    }
                    SseStep::StopCallback => return Ok(()),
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
            let extra = payload.len().saturating_add(usize::from(!data_buf.is_empty()));
            if data_buf.len().saturating_add(extra) > MAX_SSE_EVENT_BYTES {
                return Err("SSE event exceeded 4 MiB limit".into());
            }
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
        let avail = match reader.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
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
    emitted_bytes: &mut usize,
    on_event: &mut dyn FnMut(StreamEvent) -> bool,
) -> Result<SseStep, String> {
    let trimmed = data.trim();
    if trimmed.is_empty() {
        return Ok(SseStep::Continue);
    }
    if trimmed == "[DONE]" {
        return Ok(SseStep::Done);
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
                            return Ok(SseStep::StopCallback);
                        }
                    }
                    continue;
                }
                if let Some(t) = part.get("text").and_then(Value::as_str)
                    && !t.is_empty()
                {
                    *in_thinking = false;
                    let rem = MAX_STREAM_REPLY_BYTES.saturating_sub(*emitted_bytes);
                    if rem == 0 {
                        *last_finish = FinishReason::MaxTokens;
                        return Ok(SseStep::Done);
                    }
                    if t.len() > rem {
                        let clipped = crate::util::truncate_on_char_boundary(t, rem);
                        *emitted_bytes = MAX_STREAM_REPLY_BYTES;
                        if !clipped.is_empty() && !on_event(StreamEvent::Delta(clipped.to_string())) {
                            return Ok(SseStep::StopCallback);
                        }
                        *last_finish = FinishReason::MaxTokens;
                        return Ok(SseStep::Done);
                    }
                    *emitted_bytes += t.len();
                    if !on_event(StreamEvent::Delta(t.to_string())) {
                        return Ok(SseStep::StopCallback);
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
    Ok(SseStep::Continue)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn sanitize_transport_err_scrubs_query_key_and_clips_long_messages() {
        let e = ureq::Error::Other(Box::new(std::io::Error::other(
            "connect failed to https://generativelanguage.googleapis.com/v1beta/models?key=AIzaSuperSecret12345",
        )));
        let safe = sanitize_transport_err(&e);
        assert!(!safe.contains("AIzaSuperSecret12345"), "{safe}");
        assert!(safe.contains("?[redacted]"), "{safe}");

        let long_msg = "x".repeat(400);
        let e_long = ureq::Error::Other(Box::new(std::io::Error::other(long_msg)));
        let clipped = sanitize_transport_err(&e_long);
        assert!(clipped.ends_with('…') && clipped.len() <= 204, "{clipped}");

        assert!(format_http_error(403, Some("m"), "").contains("HTTP 403"));
        assert!(format_http_error(404, None, "").contains("/v1beta/models"));
        assert!(format_http_error(404, Some("gemini-x"), "").contains("gemini-x"));
        assert!(format_http_error(429, Some("m"), "").contains("HTTP 429"));
        assert!(format_http_error(302, Some("m"), "").contains("redirects are disabled"));
        assert!(format_http_error(500, Some("m"), r#"{"error":{"message":"boom"}}"#).contains("boom"));
        assert!(format_http_error(503, Some("m"), "plain error").contains("HTTP 503"));
    }

    #[test]
    fn sse_dos_caps_and_error_and_callback_stop_paths() {
        let never = AtomicBool::new(false);

        // 1. > 4 MiB newline-free SSE line fails cleanly.
        let huge_line = vec![b'a'; MAX_SSE_LINE_BYTES + 16];
        let err = read_sse_stream(Cursor::new(huge_line), &never, &mut |_| true).unwrap_err();
        assert!(err.contains("4 MiB"), "{err}");

        // 2. > MAX_SSE_TOTAL_EVENTS (100k) fails cleanly before exceeding wire cap.
        let mut many = Vec::with_capacity((MAX_SSE_TOTAL_EVENTS + 2) * 11);
        for _ in 0..=MAX_SSE_TOTAL_EVENTS {
            many.extend_from_slice(b"data: {}\n\n");
        }
        let err = read_sse_stream(Cursor::new(many), &never, &mut |_| true).unwrap_err();
        assert!(err.contains("maximum event count"), "{err}");

        // 3. Partial UTF-8 clip at MAX_STREAM_REPLY_BYTES (512 KiB) stops cleanly with MaxTokens.
        let near_cap = "a".repeat(MAX_STREAM_REPLY_BYTES - 2);
        let ev1 = format!("data: {{\"candidates\":[{{\"content\":{{\"parts\":[{{\"text\":\"{near_cap}\"}}]}}}}]}}\n\n");
        let ev2 = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"ééé\"}]}}]}\n\n";
        let mut events = Vec::new();
        read_sse_stream(Cursor::new(format!("{ev1}{ev2}")), &never, &mut |ev| {
            events.push(ev);
            true
        })
        .unwrap();
        let total_text: usize = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::Delta(s) => Some(s.len()),
                _ => None,
            })
            .sum();
        assert_eq!(total_text, MAX_STREAM_REPLY_BYTES);
        assert!(matches!(events.last(), Some(StreamEvent::Done(FinishReason::MaxTokens))), "{events:?}");

        // 4. Embedded JSON error and malformed JSON return Err.
        let err = read_sse_stream(
            Cursor::new("data: {\"error\":{\"message\":\"quota gone\"}}\n\n"),
            &never,
            &mut |_| true,
        )
        .unwrap_err();
        assert!(err.contains("quota gone"), "{err}");
        let err = read_sse_stream(Cursor::new("data: {not-json}\n\n"), &never, &mut |_| true).unwrap_err();
        assert!(err.contains("invalid Gemini SSE JSON"), "{err}");

        // 5. Mid-stream cancellation and StopCallback return Ok(()) immediately without Done.
        let cancel = AtomicBool::new(false);
        let two = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"thought\":true},{\"text\":\"hi\"}]}}]}\n\ndata: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"second\"}]}}]}\n\n";
        let mut seen = Vec::new();
        read_sse_stream(Cursor::new(two), &cancel, &mut |ev| {
            seen.push(ev);
            cancel.store(true, Ordering::Relaxed);
            true
        })
        .unwrap();
        assert_eq!(seen.len(), 2);
        assert!(matches!(seen[0], StreamEvent::Thinking));
        assert!(matches!(&seen[1], StreamEvent::Delta(s) if s == "hi"));

        let mut stop_seen = Vec::new();
        read_sse_stream(Cursor::new(two), &never, &mut |ev| {
            stop_seen.push(ev);
            false
        })
        .unwrap();
        assert_eq!(stop_seen.len(), 1);

        // Trailing data at EOF without blank line also respects StopCallback.
        let eof_data = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"tail\"}]}}]}";
        let mut eof_seen = Vec::new();
        read_sse_stream(Cursor::new(eof_data), &never, &mut |ev| {
            eof_seen.push(ev);
            false
        })
        .unwrap();
        assert_eq!(eof_seen.len(), 1);
    }
}
