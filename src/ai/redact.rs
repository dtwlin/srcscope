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
use std::sync::atomic::{AtomicBool, Ordering};

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use regex::Regex;

/// Maximum size of a workspace `.srcscopeaiignore` file (256 KiB).
const MAX_AIIGNORE_BYTES: u64 = 256 * 1024;

/// Config/data extensions subject to `*secret*` and `*credential*` filename blocking.
const SENSITIVE_DATA_EXTS: [&str; 10] =
    ["json", "yaml", "yml", "toml", "ini", "cfg", "conf", "txt", "env", "properties"];

/// Exact filenames always blocked regardless of directory.
const BLOCKED_EXACT: [&str; 9] = [
    ".netrc",
    ".npmrc",
    ".pypirc",
    ".git-credentials",
    "credentials",
    "kubeconfig",
    "id_rsa",
    "id_ed25519",
    "id_ecdsa",
];

/// Extensions always blocked (private keys, keystores, certificates with bundled keys).
const BLOCKED_EXTS: [&str; 6] = ["pem", "key", "p12", "pfx", "jks", "kdbx"];

/// Workspace-scoped denylist combining built-in sensitive-file rules and `.srcscopeaiignore`.
///
/// If a `.srcscopeaiignore` exists in the workspace root but cannot be read safely (e.g., it is
/// a symlink, FIFO, exceeds 256 KiB, is unreadable, or contains invalid patterns), the denylist
/// **fails closed**: [`Denylist::is_blocked`] returns `true` for every path and
/// [`Denylist::load_error`] explains why.
pub struct Denylist {
    root: std::path::PathBuf,
    root_canon: std::path::PathBuf,
    ignore: Option<Gitignore>,
    load_error: Option<String>,
}

impl Denylist {
    pub fn for_workspace(root: &Path) -> Denylist {
        let root_buf = root.to_path_buf();
        let root_canon = root.canonicalize().unwrap_or_else(|_| root_buf.clone());
        let ignore_path = root_canon.join(".srcscopeaiignore");
        let (ignore, load_error) = match std::fs::symlink_metadata(&ignore_path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (None, None),
            Err(e) => (None, Some(format!("cannot inspect .srcscopeaiignore: {e}"))),
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
                (None, Some(".srcscopeaiignore must be a regular file (symlinks and special files are refused)".into()))
            }
            Ok(_) => match crate::nav::buffer::read_regular_text(&ignore_path, MAX_AIIGNORE_BYTES) {
                Err(e) => (None, Some(format!("cannot read .srcscopeaiignore: {e}"))),
                Ok(None) => {
                    (None, Some(".srcscopeaiignore exceeds the 256 KiB safety limit or contains binary data".into()))
                }
                Ok(Some((bytes, _))) => match String::from_utf8(bytes) {
                    Err(_) => (None, Some(".srcscopeaiignore is not valid UTF-8".into())),
                    Ok(content) => {
                        // Use `.` as matcher root so verified workspace-relative paths match
                        // directly without prefix stripping or out-of-root panics.
                        let mut b = GitignoreBuilder::new(".");
                        let mut line_err: Option<String> = None;
                        for (idx, raw_line) in content.lines().enumerate() {
                            let line = if idx == 0 { raw_line.trim_start_matches('\u{feff}') } else { raw_line };
                            if let Err(e) = b.add_line(None, line) {
                                line_err = Some(format!("invalid pattern on line {}: {e}", idx + 1));
                                break;
                            }
                        }
                        if let Some(err) = line_err {
                            (None, Some(err))
                        } else {
                            match b.build() {
                                Ok(ig) => (Some(ig), None),
                                Err(e) => (None, Some(format!("cannot compile .srcscopeaiignore: {e}"))),
                            }
                        }
                    }
                },
            },
        };
        Denylist { root: root_buf, root_canon, ignore, load_error }
    }

    /// Returns a human-readable reason when `.srcscopeaiignore` failed to load (fail-closed mode).
    pub fn load_error(&self) -> Option<&str> {
        self.load_error.as_deref()
    }

    /// Returns `true` if `path` (checked after canonicalization when possible) must never be
    /// sent to the AI API as a target or linked definition.
    pub fn is_blocked(&self, path: &Path) -> bool {
        if self.load_error.is_some() {
            return true;
        }
        let canon = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        if is_builtin_blocked(&canon) || is_builtin_blocked(path) {
            return true;
        }
        if let Some(ig) = &self.ignore {
            // Check only verified workspace-relative paths with gitignore(5) top-down directory
            // semantics (never pass out-of-root absolute paths to `matched_path_or_any_parents`,
            // which panics on rooted paths and lets leaf negations bypass excluded parent dirs).
            if let Ok(rel) = canon.strip_prefix(&self.root_canon)
                && is_ignored_top_down(ig, rel)
            {
                return true;
            }
            if let Ok(rel) = path.strip_prefix(&self.root_canon)
                && is_ignored_top_down(ig, rel)
            {
                return true;
            }
            if let Ok(rel) = path.strip_prefix(&self.root)
                && is_ignored_top_down(ig, rel)
            {
                return true;
            }
            if path.is_relative() && is_ignored_top_down(ig, path) {
                return true;
            }
        }
        false
    }
}

/// Evaluates `ig` against workspace-relative file path `rel` using standard `gitignore(5)`
/// top-down semantics: once any ancestor directory is ignored, descendant files remain ignored
/// regardless of leaf negation patterns (e.g. `!*.rs` cannot re-include `private/auth.rs` when
/// `private/` is excluded).
fn is_ignored_top_down(ig: &Gitignore, rel: &Path) -> bool {
    let mut comps = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(s) => comps.push(s),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    if comps.is_empty() {
        return false;
    }
    let mut acc = std::path::PathBuf::new();
    for &dir in &comps[..comps.len() - 1] {
        acc.push(dir);
        if ig.matched(&acc, true).is_ignore() {
            return true;
        }
    }
    acc.push(comps[comps.len() - 1]);
    ig.matched(&acc, false).is_ignore()
}

fn is_builtin_blocked(path: &Path) -> bool {
    let Some(name_os) = path.file_name() else {
        return false;
    };
    // Use lossy UTF-8 conversion so Unix filenames containing non-UTF-8 bytes never fail open.
    let name = name_os.to_string_lossy().to_ascii_lowercase();
    if name == ".env" || name.starts_with(".env.") || name.ends_with(".env") {
        // Hard-block `.env*` unconditionally; never carve out exceptions that might leak.
        return true;
    }
    if BLOCKED_EXACT.contains(&name.as_str())
        || name.starts_with("id_rsa.") && !name.ends_with(".pub")
        || name.starts_with("id_ed25519.") && !name.ends_with(".pub")
        || name.starts_with("id_ecdsa.") && !name.ends_with(".pub")
    {
        return true;
    }
    // Block extensionless cloud/cluster config files under `.aws/` or `.kube/`.
    if name == "config"
        && path.components().any(|comp| {
            matches!(comp, Component::Normal(c) if {
                let s = c.to_string_lossy().to_ascii_lowercase();
                s == ".aws" || s == ".kube"
            })
        })
    {
        return true;
    }
    let ext = path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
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
                && sensitive_word(&c.to_string_lossy())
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
    pem_unterminated: Regex,
    pem_begin: Regex,
    pem_end: Regex,
    pem_header_line: Regex,
    pem_body_line: Regex,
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
        pem_unterminated: Regex::new(
            r#"(?m)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[^\n]*(?:(?:\n[ \t]*(?:L\d+:[ \t]*)?(?:(?://[/!]*|#+|/\*\*?|\*+|;+|--+)[ \t]*)?["'`]?(?:Proc-Type|DEK-Info):[^\n]*)+(?:\n[ \t]*(?:L\d+:[ \t]*)?(?:(?://[/!]*|#+|/\*\*?|\*+|;+|--+)[ \t]*)?\r?(?:\n[ \t]*(?:L\d+:[ \t]*)?(?:(?://[/!]*|#+|/\*\*?|\*+|;+|--+)[ \t]*)?["'`]?(?:[A-Za-z0-9+/=\\]{16,}[^\n]*|…\[truncated\][^\n]*))+)?)?(?:\n[ \t]*(?:L\d+:[ \t]*)?(?:(?://[/!]*|#+|/\*\*?|\*+|;+|--+)[ \t]*)?["'`]?(?:[A-Za-z0-9+/=\\]{16,}[^\n]*|…\[truncated\][^\n]*))*"#,
        )
        .expect("pem unterminated regex"),
        pem_begin: Regex::new(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----").expect("pem begin regex"),
        pem_end: Regex::new(r"-----END [A-Z0-9 ]*PRIVATE KEY-----").expect("pem end regex"),
        pem_header_line: Regex::new(
            r#"^[ \t]*(?:(?://[/!]*|#+|/\*\*?|\*+|;+|--+)[ \t]*)?["'`]?(?:Proc-Type|DEK-Info):"#,
        )
        .expect("pem header regex"),
        pem_body_line: Regex::new(
            r#"^[ \t]*(?:(?://[/!]*|#+|/\*\*?|\*+|;+|--+)[ \t]*)?["'`]?[A-Za-z0-9+/=\\]{16,}"#,
        )
        .expect("pem body regex"),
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
        // Matches `sensitive_name = "value"`, `sensitive_name := "value"` (Go), `sensitive_name: "value"`,
        // `sensitive_name == "value"`, `sensitive_name: Type = "value"`, or `"api_key": "value"`.
        sensitive_assign: Regex::new(
            r#"(?i)([A-Za-z0-9_.-]*(?:secret|token|passwd|password|pwd|api[_-]?key|access[_-]?key|private[_-]?key|auth[_-]?key|client[_-]?secret|bearer|credential|cred|auth|key)[A-Za-z0-9_.-]*["']?(?:\s*(?::=|!==|!=|===|==|=|:)\s*|\s*:\s*[A-Za-z0-9_<>:&'*?\[\] |.-]{1,40}\s*=\s*))(["'`])([^"'`\r\n]{16,256})(["'`])"#,
        )
        .expect("sensitive assign regex"),
    })
}

/// Returns inclusive 0-based line ranges `(start, end)` covered by any PEM private key block in
/// `text` (including unterminated blocks), so partial-file selections or budget-truncated snippets
/// never leak middle base64 lines of a PEM key. Fast-paths to empty when no PEM marker is present
/// and streams lines in O(1) extra memory (no `Vec<&str>` allocation over multi-million-line files).
pub fn pem_block_line_ranges(text: &str) -> Vec<(usize, usize)> {
    let never = AtomicBool::new(false);
    pem_block_line_ranges_cancellable(text, &never)
}

/// Like [`pem_block_line_ranges`], aborting promptly when `cancel` is raised.
pub fn pem_block_line_ranges_cancellable(text: &str, cancel: &AtomicBool) -> Vec<(usize, usize)> {
    if !text.contains("PRIVATE KEY-----") {
        return Vec::new();
    }
    const MAX_PEM_SEARCH_LINES: usize = 200;
    let r = rules();
    let mut ranges = Vec::new();
    // (start, last_body, contiguous, saw_rfc1421_header)
    let mut active: Option<(usize, usize, bool, bool)> = None;

    for (idx, line) in text.split('\n').enumerate() {
        if idx & 4095 == 0 && cancel.load(Ordering::Relaxed) {
            break;
        }
        if let Some((start, last_body, contiguous, saw_hdr)) = active {
            // A fresh `BEGIN PRIVATE KEY` marker always terminates any prior unclosed header
            // (e.g. a doc comment mentioning `BEGIN PRIVATE KEY` earlier in the file) so a real
            // PEM key below it is never swallowed.
            if r.pem_begin.is_match(line) {
                ranges.push((start, last_body));
                if r.pem_end.is_match(line) {
                    ranges.push((idx, idx));
                    active = None;
                } else {
                    active = Some((idx, idx, true, false));
                }
                continue;
            }
            if r.pem_end.is_match(line) {
                ranges.push((start, idx));
                active = None;
                continue;
            }
            if contiguous && r.pem_header_line.is_match(line) {
                active = Some((start, idx, true, true));
                continue;
            }
            // RFC 1421 encrypted PEM keys have a blank line (optionally comment-prefixed) between
            // `DEK-Info:` and the base64 body.
            if contiguous && saw_hdr && is_pem_blank_separator(line) {
                active = Some((start, idx, true, false));
                continue;
            }
            if contiguous && r.pem_body_line.is_match(line) {
                active = Some((start, idx, true, false));
                continue;
            }
            if idx.saturating_sub(start) >= MAX_PEM_SEARCH_LINES {
                ranges.push((start, last_body));
                active = None;
            } else {
                active = Some((start, last_body, false, false));
                continue;
            }
        }
        if r.pem_begin.is_match(line) {
            if r.pem_end.is_match(line) {
                ranges.push((idx, idx));
            } else {
                active = Some((idx, idx, true, false));
            }
        }
    }
    if let Some((start, last_body, _, _)) = active {
        ranges.push((start, last_body));
    }
    ranges
}

fn is_pem_blank_separator(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() {
        return true;
    }
    (t.starts_with("//") && t[2..].bytes().all(|b| b == b'/' || b == b'!'))
        || t.bytes().all(|b| b == b'#')
        || t.bytes().all(|b| b == b'*')
        || t.bytes().all(|b| b == b';')
        || (t.len() >= 2 && t.bytes().all(|b| b == b'-'))
}

/// Scans `input` and replaces detected secrets with `[REDACTED:<kind>]` placeholders.
/// Returns the sanitized text and the total number of replacements made.
pub fn redact_text(input: &str) -> RedactResult {
    let r = rules();
    let mut text = input.to_string();
    let mut count = 0usize;

    let unconditional: [(&Regex, &str); 8] = [
        (&r.pem, "[REDACTED:PRIVATE_KEY]"),
        (&r.pem_unterminated, "[REDACTED:PRIVATE_KEY]"),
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
            if val.contains("[REDACTED:") || is_benign_placeholder(val) || !is_high_entropy(val) {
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
