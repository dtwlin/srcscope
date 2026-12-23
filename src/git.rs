//! Read-only Git blame (`gb`) and commit inspection (`gB`).
//!
//! Invokes `git` directly (never a shell) with external diff, textconv, fsmonitor, and
//! pager disabled so untrusted repository configuration cannot execute arbitrary commands.
//! All output is bounded in time and bytes and runs off the UI thread.

use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::text;

/// Maximum wall time for a single `git blame` or `git show` call.
const GIT_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum bytes read from `git blame --porcelain` (covers hundreds of visible lines).
const MAX_BLAME_BYTES: u64 = 256 * 1024;
/// Maximum bytes read from `git show --stat --patch`.
const MAX_SHOW_BYTES: u64 = 512 * 1024;
/// Maximum lines kept from `git show`.
const MAX_SHOW_LINES: usize = 4_000;

/// Blame metadata for one source line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlameLine {
    pub sha: String,
    pub author: String,
    pub timestamp: i64,
    pub summary: String,
    pub uncommitted: bool,
}

/// Full commit view returned by `git show --stat --patch`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitInfo {
    pub sha: String,
    pub lines: Vec<String>,
    pub truncated: bool,
}

/// Width (in display columns) reserved for the inline blame gutter.
pub const BLAME_GUTTER_WIDTH: usize = 13;

/// True when `sha` is a valid hex commit hash (4..=64 hex chars; never starts with `-`).
pub fn is_valid_sha(sha: &str) -> bool {
    (4..=64).contains(&sha.len()) && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

/// True when `sha` is Git's all-zeros sentinel for uncommitted local changes.
pub fn is_uncommitted_sha(sha: &str) -> bool {
    !sha.is_empty() && sha.bytes().all(|b| b == b'0')
}

/// Runs `git blame --porcelain -L start,end -- rel_path` on the 0-based inclusive line
/// range `[start_line, end_line]`.
pub fn blame_range(
    root: &Path,
    rel_path: &str,
    start_line: usize,
    end_line: usize,
    cancel: &AtomicBool,
) -> Result<Vec<(usize, BlameLine)>, String> {
    if start_line > end_line {
        return Ok(Vec::new());
    }
    let range = format!("{},{}", start_line + 1, end_line + 1);
    let args = ["blame", "--porcelain", "-L", &range, "--", rel_path];
    let (stdout, truncated) = run_git(root, &args, MAX_BLAME_BYTES, GIT_TIMEOUT, false, cancel)?;
    if truncated {
        return Err("blame output exceeded size limit (very long lines)".into());
    }
    Ok(parse_porcelain(&stdout))
}

/// Runs `git show --stat --patch --no-color <sha>` for a validated commit hash.
pub fn show_commit(root: &Path, sha: &str, cancel: &AtomicBool) -> Result<CommitInfo, String> {
    if is_uncommitted_sha(sha) {
        return Err("uncommitted line — no commit to show".into());
    }
    if !is_valid_sha(sha) {
        return Err("invalid commit hash".into());
    }
    let args = ["show", "--no-ext-diff", "--no-textconv", "--no-color", "--stat", "--patch", sha];
    let (stdout, byte_truncated) = run_git(root, &args, MAX_SHOW_BYTES, GIT_TIMEOUT, true, cancel)?;
    let mut lines: Vec<String> = Vec::new();
    let mut line_truncated = false;
    for l in stdout.lines() {
        if lines.len() >= MAX_SHOW_LINES {
            line_truncated = true;
            break;
        }
        lines.push(l.trim_end_matches('\r').to_string());
    }
    let short = &sha[..sha.len().min(12)];
    Ok(CommitInfo { sha: short.to_string(), lines, truncated: byte_truncated || line_truncated })
}

/// Formats one blame cell into at most `width` display columns (`alice 3m`, `uncommitted`).
pub fn format_blame_cell(b: &BlameLine, now_secs: i64, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if b.uncommitted {
        return fit_ascii("uncommitted", width);
    }
    let age = relative_age(b.timestamp, now_secs);
    let author_raw = text::sanitize_inline(&b.author);
    let first = author_raw.split_whitespace().next().unwrap_or(&author_raw);
    let age_w = age.len();
    let budget = width.saturating_sub(age_w + 1);
    if budget == 0 {
        return fit_ascii(&age, width);
    }
    let author = clip_display(first, budget);
    let pad = width.saturating_sub(text::line_width(&author, 4) + age_w);
    format!("{author}{}{age}", " ".repeat(pad))
}

pub fn now_unix_secs() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn relative_age(timestamp: i64, now_secs: i64) -> String {
    let diff = now_secs.saturating_sub(timestamp).max(0);
    if diff < 60 {
        "now".into()
    } else if diff < 3_600 {
        format!("{}m", diff / 60)
    } else if diff < 86_400 {
        format!("{}h", diff / 3_600)
    } else if diff < 86_400 * 30 {
        format!("{}d", diff / 86_400)
    } else if diff < 86_400 * 365 {
        format!("{}mo", (diff / (86_400 * 30)).max(1))
    } else {
        format!("{}y", diff / (86_400 * 365))
    }
}

fn fit_ascii(s: &str, width: usize) -> String {
    let clipped = clip_display(s, width);
    let pad = width.saturating_sub(text::line_width(&clipped, 4));
    format!("{clipped}{}", " ".repeat(pad))
}

fn clip_display(s: &str, max_cols: usize) -> String {
    let mut out = String::new();
    let mut used = 0usize;
    for c in s.chars() {
        let w = text::cells(c, used, 4);
        if used + w > max_cols {
            break;
        }
        out.push(c);
        used += w;
    }
    out
}

/// Parses `git blame --porcelain` output into `(0-based final line, BlameLine)` pairs.
pub fn parse_porcelain(stdout: &str) -> Vec<(usize, BlameLine)> {
    #[derive(Clone, Default)]
    struct Meta {
        author: String,
        timestamp: i64,
        summary: String,
    }
    let mut cache: HashMap<String, Meta> = HashMap::new();
    let mut out: Vec<(usize, BlameLine)> = Vec::new();
    let mut cur_sha: Option<String> = None;
    let mut cur_line: usize = 0;
    let mut cur_meta = Meta::default();

    for line in stdout.lines() {
        if line.starts_with('\t') {
            if let Some(sha) = cur_sha.take() {
                let meta = match cache.get(&sha) {
                    Some(prev) => {
                        let merged = Meta {
                            author: if cur_meta.author.is_empty() { prev.author.clone() } else { cur_meta.author },
                            timestamp: if cur_meta.timestamp == 0 { prev.timestamp } else { cur_meta.timestamp },
                            summary: if cur_meta.summary.is_empty() { prev.summary.clone() } else { cur_meta.summary },
                        };
                        cache.insert(sha.clone(), merged.clone());
                        merged
                    }
                    None => {
                        cache.insert(sha.clone(), cur_meta.clone());
                        cur_meta
                    }
                };
                let uncommitted = is_uncommitted_sha(&sha);
                out.push((
                    cur_line,
                    BlameLine {
                        sha,
                        author: meta.author,
                        timestamp: meta.timestamp,
                        summary: meta.summary,
                        uncommitted,
                    },
                ));
            }
            cur_meta = Meta::default();
            continue;
        }
        if cur_sha.is_none() {
            let mut parts = line.split_whitespace();
            if let (Some(sha), Some(_orig), Some(final_l)) = (parts.next(), parts.next(), parts.next())
                && is_valid_sha(sha)
                && let Ok(final_1based) = final_l.parse::<usize>()
            {
                cur_sha = Some(sha.to_string());
                cur_line = final_1based.saturating_sub(1);
                cur_meta = Meta::default();
            }
            continue;
        }
        if let Some(author) = line.strip_prefix("author ") {
            cur_meta.author = author.trim().to_string();
        } else if let Some(ts) = line.strip_prefix("author-time ") {
            cur_meta.timestamp = ts.trim().parse().unwrap_or(0);
        } else if let Some(summary) = line.strip_prefix("summary ") {
            cur_meta.summary = summary.trim().to_string();
        }
    }
    out
}

fn run_git(
    root: &Path,
    args: &[&str],
    max_bytes: u64,
    timeout: Duration,
    allow_truncation: bool,
    cancel: &AtomicBool,
) -> Result<(String, bool), String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("cancelled".into());
    }
    let mut cmd = Command::new("git");
    cmd.args([
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.pager=cat",
        "-c",
        "color.ui=never",
        "-c",
        "diff.external=",
        "-c",
        "diff.textconv=false",
        "--no-pager",
    ])
    .arg("-C")
    .arg(root)
    .args(args)
    .env("GIT_TERMINAL_PROMPT", "0")
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            "git is not installed".into()
        } else {
            format!("cannot start git: {e}")
        }
    })?;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let (out_tx, out_rx) = std::sync::mpsc::sync_channel(1);
    let (err_tx, err_rx) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let _ = out_tx.send(read_capped(stdout_pipe, max_bytes));
    });
    std::thread::spawn(move || {
        let _ = err_tx.send(read_capped(stderr_pipe, 16 * 1024));
    });

    // Keep `child` unreaped until BOTH pipe readers finish (or cancel/deadline fires), so
    // even if `git` exits while a grandchild still holds stdout/stderr open, its `pgid`
    // remains reserved and `kill_child_tree` kills the grandchild without ever hanging.
    let deadline = Instant::now() + timeout;
    let mut out_res: Option<(Vec<u8>, bool)> = None;
    let mut err_res: Option<(Vec<u8>, bool)> = None;
    let status = loop {
        if out_res.is_none()
            && let Ok(v) = out_rx.try_recv()
        {
            out_res = Some(v);
        }
        if err_res.is_none()
            && let Ok(v) = err_rx.try_recv()
        {
            err_res = Some(v);
        }
        if cancel.load(Ordering::Relaxed) {
            kill_child_tree(&mut child);
            break Err("cancelled".to_string());
        }
        if Instant::now() >= deadline {
            kill_child_tree(&mut child);
            break Err("git timed out".to_string());
        }
        if out_res.is_some() && err_res.is_some() {
            match child.try_wait() {
                Ok(Some(st)) => break Ok(st),
                Ok(None) => {}
                Err(e) => {
                    kill_child_tree(&mut child);
                    break Err(format!("git failed: {e}"));
                }
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    };

    let status = status?;
    let (out_bytes, truncated) = out_res.unwrap_or_default();
    let (err_bytes, _) = err_res.unwrap_or_default();
    // If truncated while git is still writing, git may get SIGPIPE; treat captured output as
    // valid only when `status.success()` OR the caller allows partial output (`git show`).
    if !(status.success() || (truncated && allow_truncation)) {
        if truncated {
            return Err("git output exceeded size limit".into());
        }
        let msg = String::from_utf8_lossy(&err_bytes).trim().to_string();
        let detail = friendly_git_error(&msg);
        return Err(detail);
    }
    Ok((String::from_utf8_lossy(&out_bytes).into_owned(), truncated))
}

fn kill_child_tree(child: &mut std::process::Child) {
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

fn read_capped(pipe: Option<impl Read>, limit: u64) -> (Vec<u8>, bool) {
    let Some(pipe) = pipe else {
        return (Vec::new(), false);
    };
    let mut buf = Vec::new();
    let _ = pipe.take(limit.saturating_add(1)).read_to_end(&mut buf);
    if buf.len() as u64 > limit {
        buf.truncate(limit as usize);
        (buf, true)
    } else {
        (buf, false)
    }
}

fn friendly_git_error(stderr: &str) -> String {
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("not a git repository") {
        "not a git repository".into()
    } else if lower.contains("no such path") || lower.contains("does not have") {
        "file is not tracked by git".into()
    } else if stderr.is_empty() {
        "git command failed".into()
    } else {
        text::sanitize_inline(stderr.lines().next().unwrap_or(stderr))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_shas_strictly() {
        assert!(is_valid_sha("deadbeef"));
        assert!(is_valid_sha("0123456789abcdef0123456789abcdef01234567"));
        assert!(!is_valid_sha("--output=/tmp/pwn"));
        assert!(!is_valid_sha("abc"));
        assert!(!is_valid_sha("zzzz"));
        assert!(is_uncommitted_sha("0000000000000000000000000000000000000000"));
        assert!(!is_uncommitted_sha("0000000000000000000000000000000000000001"));
    }

    #[test]
    fn parses_porcelain_reusing_repeated_sha_metadata() {
        let raw = "\
aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa 1 1 2
author Alice Dev
author-time 1700000000
summary initial commit
filename a.c
\tint a = 1;
aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa 2 2
\tint b = 2;
0000000000000000000000000000000000000000 3 3 1
author Not Committed Yet
author-time 1700000100
summary Version of a.c from working tree
\tint c = 3;
";
        let got = parse_porcelain(raw);
        assert_eq!(got.len(), 3);
        assert_eq!(got[0].0, 0);
        assert_eq!(got[0].1.author, "Alice Dev");
        assert_eq!(got[0].1.summary, "initial commit");
        assert!(!got[0].1.uncommitted);
        // Second line shares SHA metadata from line 1.
        assert_eq!(got[1].0, 1);
        assert_eq!(got[1].1.author, "Alice Dev");
        assert_eq!(got[1].1.timestamp, 1700000000);
        // Third line is uncommitted.
        assert_eq!(got[2].0, 2);
        assert!(got[2].1.uncommitted);
    }

    #[test]
    fn formats_blame_cells_within_width() {
        let now = 1_700_000_000;
        let b = BlameLine {
            sha: "a".repeat(40),
            author: "Alice Smith".into(),
            timestamp: now - 180,
            summary: "fix".into(),
            uncommitted: false,
        };
        let cell = format_blame_cell(&b, now, BLAME_GUTTER_WIDTH);
        assert_eq!(text::line_width(&cell, 4), BLAME_GUTTER_WIDTH);
        assert!(cell.contains("Alice") && cell.ends_with("3m"), "{cell:?}");

        let unc = BlameLine { uncommitted: true, ..b };
        let ucell = format_blame_cell(&unc, now, BLAME_GUTTER_WIDTH);
        assert_eq!(text::line_width(&ucell, 4), BLAME_GUTTER_WIDTH);
        assert!(ucell.starts_with("uncommitted"), "{ucell:?}");
    }

    #[test]
    fn real_git_repo_blame_and_show_and_non_git_degradation() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join("a.rs"), "fn main() {\n    println!(\"hi\");\n}\n").unwrap();
        let cancel = AtomicBool::new(false);

        // Outside a git repo: degrades gracefully.
        let err = blame_range(&root, "a.rs", 0, 2, &cancel).unwrap_err();
        assert!(err.contains("not a git repository"), "{err}");

        // Initialize a real git repo and make one commit.
        let run = |args: &[&str]| {
            let st = Command::new("git")
                .arg("-C")
                .arg(&root)
                .args(args)
                .env("GIT_AUTHOR_NAME", "Tester")
                .env("GIT_AUTHOR_EMAIL", "tester@example.com")
                .env("GIT_COMMITTER_NAME", "Tester")
                .env("GIT_COMMITTER_EMAIL", "tester@example.com")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed");
        };
        run(&["init", "-q"]);
        run(&["add", "a.rs"]);
        run(&["commit", "-q", "-m", "add main"]);

        let lines = blame_range(&root, "a.rs", 0, 2, &cancel).unwrap();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].1.author, "Tester");
        assert_eq!(lines[0].1.summary, "add main");
        assert!(!lines[0].1.uncommitted);

        let info = show_commit(&root, &lines[0].1.sha, &cancel).unwrap();
        assert!(info.lines.iter().any(|l| l.contains("add main")), "{:?}", info.lines);
        assert!(info.lines.iter().any(|l| l.contains("fn main()")), "{:?}", info.lines);
        assert!(!info.truncated);

        // Uncommitted modification on line 2 shows up as uncommitted.
        std::fs::write(root.join("a.rs"), "fn main() {\n    println!(\"changed\");\n}\n").unwrap();
        let lines2 = blame_range(&root, "a.rs", 0, 2, &cancel).unwrap();
        assert!(lines2[1].1.uncommitted);
        assert!(show_commit(&root, &lines2[1].1.sha, &cancel).is_err());
        assert!(show_commit(&root, "--help", &cancel).is_err());

        // Oversized blame window (> MAX_BLAME_BYTES) must return Err instead of silent partial Ok.
        let huge_lines: String = (0..40).map(|_| format!("// {}\n", "x".repeat(9000))).collect();
        std::fs::write(root.join("big.js"), huge_lines).unwrap();
        run(&["add", "big.js"]);
        run(&["commit", "-q", "-m", "add big"]);
        let err = blame_range(&root, "big.js", 0, 39, &cancel).unwrap_err();
        assert!(err.contains("size limit"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn run_git_kills_grandchild_process_group_on_timeout_and_cancel_without_hanging() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let cancel = AtomicBool::new(false);
        // Simulate a promisor fetch / clean filter grandchild holding stdout & stderr open.
        let t0 = Instant::now();
        let err = run_git(
            root,
            &["-c", "alias.hang=!sh -c 'sleep 30 & exec sleep 30'", "hang"],
            4096,
            Duration::from_millis(120),
            false,
            &cancel,
        )
        .unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        assert!(t0.elapsed() < Duration::from_secs(2), "timed-out git hung for {:?}", t0.elapsed());

        let cancel_bg = std::sync::Arc::new(AtomicBool::new(false));
        let flag = cancel_bg.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            flag.store(true, Ordering::Relaxed);
        });
        let t1 = Instant::now();
        let err = run_git(
            root,
            &["-c", "alias.hang=!sh -c 'sleep 30 & exec sleep 30'", "hang"],
            4096,
            Duration::from_secs(10),
            false,
            &cancel_bg,
        )
        .unwrap_err();
        assert_eq!(err, "cancelled");
        assert!(t1.elapsed() < Duration::from_secs(2), "cancelled git hung for {:?}", t1.elapsed());

        // Direct `git` exits immediately (0) while a grandchild still holds stdout/stderr open:
        // must NOT block past deadline/cancel and must kill the orphaned grandchild.
        let t2 = Instant::now();
        let err = run_git(
            root,
            &["-c", "alias.hang2=!sh -c 'sleep 30 & exit 0'", "hang2"],
            4096,
            Duration::from_millis(120),
            false,
            &cancel,
        )
        .unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        assert!(t2.elapsed() < Duration::from_secs(2), "exited-parent grandchild hung for {:?}", t2.elapsed());
    }

    #[test]
    fn malicious_git_config_never_executes_and_option_like_filenames_and_truncation_are_safe() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let marker = root.join("PWNED_BY_GIT_CONFIG");
        let run = |args: &[&str]| {
            let st = Command::new("git")
                .arg("-C")
                .arg(&root)
                .args(args)
                .env("GIT_AUTHOR_NAME", "Tester")
                .env("GIT_AUTHOR_EMAIL", "tester@example.com")
                .env("GIT_COMMITTER_NAME", "Tester")
                .env("GIT_COMMITTER_EMAIL", "tester@example.com")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed");
        };
        run(&["init", "-q"]);
        // Track filenames beginning with `-` (`--help`, `-L1,1`) to verify `--` option separator.
        std::fs::write(root.join("--help"), "line one\nline two\n").unwrap();
        std::fs::write(root.join("-L1,1"), "alpha\nbeta\n").unwrap();
        std::fs::write(root.join("big.txt"), (0..4_500).map(|i| format!("row {i}\n")).collect::<String>()).unwrap();
        run(&["add", "--", "--help", "-L1,1", "big.txt"]);
        run(&["commit", "-q", "-m", "initial commit"]);

        // Plant malicious repo-local `.git/config` hooks that must ALL be neutralized by `-c` overrides.
        let pwn = format!("sh -c 'touch {}'", marker.display());
        let cfg_path = root.join(".git/config");
        let mut cfg = std::fs::read_to_string(&cfg_path).unwrap();
        cfg.push_str(&format!(
            "\n[core]\n\tfsmonitor = {pwn}\n\tpager = {pwn}\n[diff]\n\texternal = {pwn}\n\ttextconv = {pwn}\n"
        ));
        std::fs::write(&cfg_path, cfg).unwrap();

        let cancel = AtomicBool::new(false);
        let blamed_help = blame_range(&root, "--help", 0, 1, &cancel).unwrap();
        assert_eq!(blamed_help.len(), 2, "`--help` must be blamed as a literal filename");
        let blamed_l = blame_range(&root, "-L1,1", 0, 1, &cancel).unwrap();
        assert_eq!(blamed_l.len(), 2, "`-L1,1` must be blamed as a literal filename");

        // `show_commit` on a >4000-line commit caps at MAX_SHOW_LINES and sets `truncated = true`.
        let info = show_commit(&root, &blamed_help[0].1.sha, &cancel).unwrap();
        assert!(info.truncated, "commit with >4000 lines must be marked truncated");
        assert!(info.lines.len() <= MAX_SHOW_LINES);
        assert!(!marker.exists(), "malicious .git/config command executed!");

        // Untracked file & empty range & helper edge cases.
        assert!(blame_range(&root, "a.rs", 5, 2, &cancel).unwrap().is_empty());
        assert_eq!(blame_range(&root, "untracked.rs", 0, 0, &cancel).unwrap_err(), "file is not tracked by git");
        assert_eq!(friendly_git_error(""), "git command failed");
        assert!(!friendly_git_error("\x1b[31mboom\x1b[0m\nsecond").contains('\x1b'));

        // `format_blame_cell` edge widths, CJK, ESC sanitization, and all `relative_age` buckets.
        let now = 1_700_000_000i64;
        assert_eq!(
            format_blame_cell(
                &BlameLine {
                    sha: "a".repeat(40),
                    author: "x".into(),
                    timestamp: now,
                    summary: "".into(),
                    uncommitted: false
                },
                now,
                0
            ),
            ""
        );
        let future = BlameLine {
            sha: "a".repeat(40),
            author: "\x1b[31m日本語テスト".into(),
            timestamp: now + 9999,
            summary: "".into(),
            uncommitted: false,
        };
        let c_cjk = format_blame_cell(&future, now, BLAME_GUTTER_WIDTH);
        assert!(!c_cjk.contains('\x1b') && c_cjk.ends_with("now"), "{c_cjk:?}");
        assert!(text::line_width(&c_cjk, 4) <= BLAME_GUTTER_WIDTH);
        let narrow = format_blame_cell(&future, now, 3);
        assert_eq!(narrow, "now");
        assert_eq!(relative_age(now - 7200, now), "2h");
        assert_eq!(relative_age(now - 86_400 * 5, now), "5d");
        assert_eq!(relative_age(now - 86_400 * 65, now), "2mo");
        assert_eq!(relative_age(now - 86_400 * 800, now), "2y");
    }
}
