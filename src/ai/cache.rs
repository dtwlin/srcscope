//! 64-entry LRU cache for completed AI responses, keyed BEFORE stamping the ephemeral
//! CSPRNG nonce so identical requests actually hit the cache.

use std::collections::VecDeque;

use crate::ai::{AiMode, ChatTurn, PROMPT_VERSION};
use crate::util::fnv1a64;

const DEFAULT_CAPACITY: usize = 64;
const MAX_CACHED_REPLY_BYTES: usize = 256 * 1024;

/// Deterministic key derived from `(model, mode, prompt_version, canonical_context, turns)`
/// using two domain-separated FNV-1a 64-bit hashes plus length (never includes the CSPRNG nonce).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheKey {
    model: String,
    mode: AiMode,
    prompt_version: u32,
    hash_a: u64,
    hash_b: u64,
    total_bytes: usize,
}

impl CacheKey {
    pub fn build(
        model: &str,
        mode: AiMode,
        canonical_context: &str,
        question: Option<&str>,
        turns: &[ChatTurn],
    ) -> CacheKey {
        let mut buf = Vec::with_capacity(canonical_context.len() + 256);
        let push_field = |out: &mut Vec<u8>, tag: u8, s: &str| {
            out.push(tag);
            out.extend_from_slice(&(s.len() as u64).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        };
        push_field(&mut buf, 1, model);
        buf.push(mode.tag());
        buf.extend_from_slice(&PROMPT_VERSION.to_le_bytes());
        push_field(&mut buf, 2, canonical_context);
        if let Some(q) = question {
            push_field(&mut buf, 3, q);
        } else {
            buf.push(0);
        }
        buf.extend_from_slice(&(turns.len() as u64).to_le_bytes());
        for t in turns {
            push_field(&mut buf, 4, t.role.as_gemini_str());
            push_field(&mut buf, 5, &t.text);
        }
        let hash_a = fnv1a64(&buf);
        // Domain-separated second hash (prepend 0xA5 prefix without copying twice).
        buf.push(0xA5);
        buf.extend_from_slice(&(!hash_a).to_le_bytes());
        let hash_b = fnv1a64(&buf);
        CacheKey {
            model: model.to_string(),
            mode,
            prompt_version: PROMPT_VERSION,
            hash_a,
            hash_b,
            total_bytes: buf.len(),
        }
    }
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
