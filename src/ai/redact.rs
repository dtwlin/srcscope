//! Scoped sensitive-file denylist and pre-transmission secret redaction.
//!
//! - Known secret prefixes/structures (PEM private keys, cloud/API tokens, JWTs,
//!   credentialed URLs) are redacted unconditionally.
//! - High-entropy string detection is gated strictly on sensitive variable/key names so
//!   SHA-256 test vectors, UUIDs, and hex register masks in systems/firmware repos stay intact.
//! - `*secret*` and `*credential*` filename globs are scoped to config/data extensions on
//!   canonicalized paths so source files such as `secret_box.rs` are not falsely blocked.

use std::path::{Component, Path};
use std::sync::OnceLock;

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use regex::Regex;

/// Config/data extensions subject to `*secret*` and `*credential*` filename blocking.
const SENSITIVE_DATA_EXTS: [&str; 10] =
    ["json", "yaml", "yml", "toml", "ini", "cfg", "conf", "txt", "env", "properties"];

/// Exact filenames always blocked regardless of directory.
const BLOCKED_EXACT: [&str; 6] = [".netrc", ".npmrc", ".pypirc", "id_rsa", "id_ed25519", "id_ecdsa"];

/// Extensions always blocked (private keys, keystores, certificates with bundled keys).
const BLOCKED_EXTS: [&str; 6] = ["pem", "key", "p12", "pfx", "jks", "kdbx"];

/// Workspace-scoped denylist combining built-in sensitive-file rules and `.srcscopeaiignore`.
pub struct Denylist {
    root_canon: std::path::PathBuf,
    ignore: Option<Gitignore>,
}

impl Denylist {
    pub fn for_workspace(root: &Path) -> Denylist {
        let root_canon = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let ignore_path = root_canon.join(".srcscopeaiignore");
        let ignore = if ignore_path.is_file() {
            let mut b = GitignoreBuilder::new(&root_canon);
            let _ = b.add(&ignore_path);
            b.build().ok()
        } else {
            None
        };
        Denylist { root_canon, ignore }
    }

    /// Returns `true` if `path` (checked after canonicalization when possible) must never be
    /// sent to the AI API as a target or linked definition.
    pub fn is_blocked(&self, path: &Path) -> bool {
        let canon = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        if is_builtin_blocked(&canon) || is_builtin_blocked(path) {
            return true;
        }
        if let Some(ig) = &self.ignore {
            // Check canonical path when inside workspace; also check original path for symlink names.
            if let Ok(rel) = canon.strip_prefix(&self.root_canon)
                && ig.matched_path_or_any_parents(rel, false).is_ignore()
            {
                return true;
            }
            if let Ok(rel) = path.strip_prefix(&self.root_canon)
                && ig.matched_path_or_any_parents(rel, false).is_ignore()
            {
                return true;
            }
            if ig.matched_path_or_any_parents(&canon, false).is_ignore() {
                return true;
            }
        }
        false
    }
}

fn is_builtin_blocked(path: &Path) -> bool {
    let Some(name_os) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let name = name_os.to_ascii_lowercase();
    if name == ".env" || name.starts_with(".env.") || name.ends_with(".env") {
        // Allow explicit `.env.example` / `.env.sample` / `.env.template`? Wait — spec says
        // hard-block `.env*` unconditionally, so never carve out exceptions that might leak.
        return true;
    }
    if BLOCKED_EXACT.contains(&name.as_str())
        || name.starts_with("id_rsa.") && !name.ends_with(".pub")
        || name.starts_with("id_ed25519.") && !name.ends_with(".pub")
        || name.starts_with("id_ecdsa.") && !name.ends_with(".pub")
    {
        return true;
    }
    let ext = path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).unwrap_or_default();
    if BLOCKED_EXTS.contains(&ext.as_str()) {
        return true;
    }
    if SENSITIVE_DATA_EXTS.contains(&ext.as_str()) {
        // Check filename (and parent directory components for `secrets/foo.json`).
        let sensitive_word = |s: &str| {
            let l = s.to_ascii_lowercase();
            l.contains("secret") || l.contains("credential")
        };
        if sensitive_word(&name) {
            return true;
        }
        for comp in path.components() {
            if let Component::Normal(c) = comp
                && let Some(s) = c.to_str()
                && sensitive_word(s)
            {
                return true;
            }
        }
    }
    false
}

/// Output of secret redaction on a text buffer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RedactResult {
    pub text: String,
    pub count: usize,
}

struct Rules {
    pem: Regex,
    aws_key: Regex,
    github: Regex,
    google_key: Regex,
    openai_like: Regex,
    slack: Regex,
    jwt: Regex,
    cred_url: Regex,
    sensitive_assign: Regex,
}

fn rules() -> &'static Rules {
    static RULES: OnceLock<Rules> = OnceLock::new();
    RULES.get_or_init(|| Rules {
        pem: Regex::new(
            r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?-----END [A-Z0-9 ]*PRIVATE KEY-----",
        )
        .expect("pem regex"),
        aws_key: Regex::new(r"\b(?:AKIA|ASIA|AIDA|AROA)[0-9A-Z]{16}\b").expect("aws regex"),
        github: Regex::new(r"\b(?:gh[pousr]_[A-Za-z0-9_]{20,}|github_pat_[A-Za-z0-9_]{30,})\b")
            .expect("github regex"),
        google_key: Regex::new(r"\bAIza[0-9A-Za-z_-]{30,}\b").expect("google key regex"),
        openai_like: Regex::new(r"\bsk-(?:proj-|ant-)?[A-Za-z0-9_-]{20,}\b").expect("sk regex"),
        slack: Regex::new(r"\bxox[baprs]-[0-9A-Za-z-]{10,}\b").expect("slack regex"),
        jwt: Regex::new(r"\beyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b")
            .expect("jwt regex"),
        cred_url: Regex::new(r"\b([a-zA-Z][a-zA-Z0-9+.-]{1,15}://)([^/\s:@]{1,128}:[^/\s@]{1,256})@")
            .expect("cred url regex"),
        // Matches `sensitive_name = "value"`, `sensitive_name: "value"`,
        // `sensitive_name: Type = "value"`, or `"api_key": "value"`.
        sensitive_assign: Regex::new(
            r#"(?i)([A-Za-z0-9_.-]*(?:secret|token|passwd|password|pwd|api[_-]?key|access[_-]?key|private[_-]?key|auth[_-]?key|client[_-]?secret|bearer|credential|cred|auth|key)[A-Za-z0-9_.-]*["']?(?:\s*[:=]\s*|\s*:\s*[A-Za-z0-9_<>:&'*?\[\] |.-]{1,40}\s*=\s*))(["'`])([^"'`\r\n]{16,256})(["'`])"#,
        )
        .expect("sensitive assign regex"),
    })
}

/// Scans `input` and replaces detected secrets with `[REDACTED:<kind>]` placeholders.
/// Returns the sanitized text and the total number of replacements made.
pub fn redact_text(input: &str) -> RedactResult {
    let r = rules();
    let mut text = input.to_string();
    let mut count = 0usize;

    let unconditional: [(&Regex, &str); 7] = [
        (&r.pem, "[REDACTED:PRIVATE_KEY]"),
        (&r.aws_key, "[REDACTED:AWS_KEY]"),
        (&r.github, "[REDACTED:GITHUB_TOKEN]"),
        (&r.google_key, "[REDACTED:API_KEY]"),
        (&r.openai_like, "[REDACTED:API_KEY]"),
        (&r.slack, "[REDACTED:SLACK_TOKEN]"),
        (&r.jwt, "[REDACTED:JWT]"),
    ];
    for (re, replacement) in unconditional {
        let mut local = 0usize;
        let next = re.replace_all(&text, |_: &regex::Captures<'_>| {
            local += 1;
            replacement
        });
        if local > 0 {
            text = next.into_owned();
            count += local;
        }
    }

    // Credentialed URLs: preserve scheme and host while redacting `user:pass`.
    {
        let mut local = 0usize;
        let next = r.cred_url.replace_all(&text, |caps: &regex::Captures<'_>| {
            local += 1;
            format!("{}[REDACTED:URL_CREDENTIALS]@", &caps[1])
        });
        if local > 0 {
            text = next.into_owned();
            count += local;
        }
    }

    // Name-gated high-entropy assignments.
    {
        let mut local = 0usize;
        let next = r.sensitive_assign.replace_all(&text, |caps: &regex::Captures<'_>| {
            let val = &caps[3];
            if val.starts_with("[REDACTED:") || is_benign_placeholder(val) || !is_high_entropy(val) {
                return caps[0].to_string();
            }
            local += 1;
            format!("{}{}[REDACTED:SECRET]{}", &caps[1], &caps[2], &caps[4])
        });
        if local > 0 {
            text = next.into_owned();
            count += local;
        }
    }

    RedactResult { text, count }
}

fn is_benign_placeholder(val: &str) -> bool {
    let lower = val.to_ascii_lowercase();
    // Skip paths, env var references, UUIDs, obvious placeholders, and whitespace-separated prose.
    if val.contains(' ')
        || val.contains("${")
        || val.starts_with('$')
        || val.starts_with('/')
        || val.contains("://")
        || lower.contains("example")
        || lower.contains("placeholder")
        || lower.contains("changeme")
        || lower.contains("replace")
        || lower.contains("your_")
        || lower.contains("dummy")
        || lower.contains("not-a-secret")
    {
        return true;
    }
    // Standard 36-char UUID (8-4-4-4-12 hex): common in firmware/config identifiers, not a secret.
    is_uuid(val)
}

fn is_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && b[8] == b'-'
        && b[13] == b'-'
        && b[18] == b'-'
        && b[23] == b'-'
        && b.iter().enumerate().all(|(i, &c)| matches!(i, 8 | 13 | 18 | 23) || c.is_ascii_hexdigit())
}

/// Shannon entropy in bits/byte over `s`. Requires mixed character classes to reduce false
/// positives on long snake_case/kebab-case identifiers (e.g. `some_very_long_key_name`).
fn is_high_entropy(s: &str) -> bool {
    let len = s.len();
    if len < 16 {
        return false;
    }
    let mut classes = 0u8;
    let has_lower = s.bytes().any(|b| b.is_ascii_lowercase());
    let has_upper = s.bytes().any(|b| b.is_ascii_uppercase());
    let has_digit = s.bytes().any(|b| b.is_ascii_digit());
    let has_sym = s.bytes().any(|b| b.is_ascii_punctuation());
    classes += u8::from(has_lower) + u8::from(has_upper) + u8::from(has_digit) + u8::from(has_sym);
    // Pure lowercase hex >= 32 chars (e.g. HMAC/API hex secret) assigned to a sensitive key name.
    let pure_hex = len >= 32 && s.bytes().all(|b| b.is_ascii_hexdigit());
    if classes < 3 && !pure_hex {
        return false;
    }
    let mut counts = [0u32; 256];
    for &b in s.as_bytes() {
        counts[b as usize] += 1;
    }
    let n = len as f64;
    let mut entropy = 0.0f64;
    for &c in &counts {
        if c > 0 {
            let p = f64::from(c) / n;
            entropy -= p * p.log2();
        }
    }
    if pure_hex { entropy >= 3.0 } else { entropy >= 3.5 }
}
