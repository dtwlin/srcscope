//! 64-entry LRU cache for completed AI responses, keyed BEFORE stamping the ephemeral
//! CSPRNG nonce so identical requests actually hit the cache.

use std::collections::VecDeque;

use crate::ai::{AiMode, ChatTurn, PROMPT_VERSION};
use crate::util::fnv1a64;

const DEFAULT_CAPACITY: usize = 64;
const MAX_CACHED_REPLY_BYTES: usize = 256 * 1024;

/// Deterministic key derived from `(base_url, model, mode, temperature, max_output_tokens,
/// prompt_version, canonical_context, turns)` using two independent 64-bit hashes plus length
/// (never includes the CSPRNG nonce).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheKey {
    base_url: String,
    model: String,
    mode: AiMode,
    temperature_centis: i32,
    max_output_tokens: Option<u32>,
    prompt_version: u32,
    hash_a: u64,
    hash_b: u64,
    total_bytes: usize,
}

impl CacheKey {
    #[allow(clippy::too_many_arguments)]
    pub fn build(
        base_url: &str,
        model: &str,
        mode: AiMode,
        temperature: f32,
        max_output_tokens: Option<u32>,
        canonical_context: &str,
        question: Option<&str>,
        turns: &[ChatTurn],
    ) -> CacheKey {
        let temperature_centis = if temperature.is_finite() { (temperature * 100.0).round() as i32 } else { 20 };
        let mut buf = Vec::with_capacity(canonical_context.len() + 320);
        let push_field = |out: &mut Vec<u8>, tag: u8, s: &str| {
            out.push(tag);
            out.extend_from_slice(&(s.len() as u64).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        };
        push_field(&mut buf, 1, base_url);
        push_field(&mut buf, 2, model);
        buf.push(mode.tag());
        buf.extend_from_slice(&temperature_centis.to_le_bytes());
        match max_output_tokens {
            Some(tok) => {
                buf.push(1);
                buf.extend_from_slice(&tok.to_le_bytes());
            }
            None => buf.push(0),
        }
        buf.extend_from_slice(&PROMPT_VERSION.to_le_bytes());
        push_field(&mut buf, 3, canonical_context);
        if let Some(q) = question {
            push_field(&mut buf, 4, q);
        } else {
            buf.push(0);
        }
        buf.extend_from_slice(&(turns.len() as u64).to_le_bytes());
        for t in turns {
            push_field(&mut buf, 5, t.role.as_gemini_str());
            push_field(&mut buf, 6, &t.text);
        }
        let hash_a = fnv1a64(&buf);
        // Independent second 64-bit hash: distinct offset basis and reversed byte order so a
        // forward FNV-1a collision does not automatically collide in `hash_b`.
        let hash_b = fnv1a64_rev_seeded(&buf);
        CacheKey {
            base_url: base_url.to_string(),
            model: model.to_string(),
            mode,
            temperature_centis,
            max_output_tokens,
            prompt_version: PROMPT_VERSION,
            hash_a,
            hash_b,
            total_bytes: buf.len(),
        }
    }
}

fn fnv1a64_rev_seeded(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0x6c62_272e_07bb_0142;
    for &b in bytes.iter().rev() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Bounded in-memory LRU cache of completed (`FinishReason::Stop`) AI responses.
pub struct AiCache {
    cap: usize,
    /// Most-recently-used entry sits at the back.
    entries: VecDeque<(CacheKey, String)>,
}

impl Default for AiCache {
    fn default() -> Self {
        AiCache::new(DEFAULT_CAPACITY)
    }
}

impl AiCache {
    pub fn new(cap: usize) -> AiCache {
        AiCache { cap: cap.max(1), entries: VecDeque::with_capacity(cap.max(1)) }
    }

    pub fn get(&mut self, key: &CacheKey) -> Option<&str> {
        let pos = self.entries.iter().position(|(k, _)| k == key)?;
        if let Some(item) = self.entries.remove(pos) {
            self.entries.push_back(item);
        }
        self.entries.back().map(|(_, v)| v.as_str())
    }

    pub fn insert(&mut self, key: CacheKey, reply: String) {
        if reply.is_empty() || reply.len() > MAX_CACHED_REPLY_BYTES {
            return;
        }
        if let Some(pos) = self.entries.iter().position(|(k, _)| k == &key) {
            self.entries.remove(pos);
        } else if self.entries.len() >= self.cap {
            self.entries.pop_front();
        }
        self.entries.push_back((key, reply));
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}
