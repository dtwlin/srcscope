//! Clipboard: OSC 52 (works over SSH, tmux, and screen) or a local clipboard tool.

use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use base64::Engine;

/// Largest payload sent via OSC 52; many terminals reject larger sequences.
pub const OSC52_LIMIT: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Osc52 { truncated: bool },
    Tool(&'static str),
}

/// Builds the OSC 52 sequence, wrapped for tmux/screen passthrough when needed.
pub fn osc52_sequence(text: &str, tmux: bool, screen: bool) -> (String, bool) {
    let (payload, truncated) = if text.len() > OSC52_LIMIT {
        (crate::util::truncate_on_char_boundary(text, OSC52_LIMIT), true)
    } else {
        (text, false)
    };
    let b64 = base64::engine::general_purpose::STANDARD.encode(payload.as_bytes());
    let osc = format!("\x1b]52;c;{b64}\x07");
    let seq = if tmux {
        format!("\x1bPtmux;{}\x1b\\", osc.replace('\x1b', "\x1b\x1b"))
    } else if screen {
        format!("\x1bP{osc}\x1b\\")
    } else {
        osc
    };
    (seq, truncated)
}

fn remote_session() -> bool {
    std::env::var_os("SSH_TTY").is_some() || std::env::var_os("SSH_CONNECTION").is_some()
}

fn local_tool() -> Option<(&'static str, &'static [&'static str])> {
    let has =
        |bin: &str| std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(bin).is_file()));
    if cfg!(target_os = "macos") && has("pbcopy") {
        return Some(("pbcopy", &[]));
    }
    if std::env::var_os("WAYLAND_DISPLAY").is_some() && has("wl-copy") {
        return Some(("wl-copy", &[]));
    }
    if std::env::var_os("DISPLAY").is_some() && has("xclip") {
        return Some(("xclip", &["-selection", "clipboard"]));
    }
    None
}

fn kill_and_reap(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        // Kill the whole process group (created via `process_group(0)`) so stalled
        // grandchildren holding stdin open are terminated too.
        let pid = child.id() as i32;
        if pid > 0 {
            // SAFETY: killing the child process group we spawned.
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn run_tool(bin: &str, args: &[&str], text: &str) -> bool {
    let mut cmd = Command::new(bin);
    cmd.args(args).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let Ok(mut child) = cmd.spawn() else {
        return false;
    };
    let deadline = Instant::now() + Duration::from_secs(1);
    let writer = child.stdin.take().map(|mut stdin| {
        let bytes = text.as_bytes().to_vec();
        std::thread::Builder::new().name("srcscope-clip".into()).spawn(move || stdin.write_all(&bytes).is_ok())
    });
    let mut succeeded = false;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                succeeded = status.success();
                break;
            }
            Ok(None) if Instant::now() < deadline && !crate::tui::terminal::terminated() => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => {
                kill_and_reap(&mut child);
                break;
            }
        }
    }
    match writer {
        Some(Ok(handle)) => {
            // Wait up to a bounded grace window so a forked grandchild inheriting stdin
            // without draining >64 KiB can never block the UI thread indefinitely.
            let grace = Instant::now() + Duration::from_millis(if succeeded { 500 } else { 50 });
            while !handle.is_finished() && Instant::now() < grace {
                std::thread::sleep(Duration::from_millis(5));
            }
            if handle.is_finished() { handle.join().unwrap_or(false) && succeeded } else { false }
        }
        Some(Err(_)) => false,
        None => succeeded,
    }
}

/// Copies `text`. On a remote session OSC 52 is used directly; locally a clipboard tool
/// is tried first, then OSC 52. `out` receives escape sequences (the terminal).
pub fn copy(text: &str, out: &mut impl Write) -> std::io::Result<Method> {
    if !remote_session()
        && let Some((bin, args)) = local_tool()
        && run_tool(bin, args, text)
    {
        return Ok(Method::Tool(bin));
    }
    let (seq, truncated) = osc52_sequence(
        text,
        std::env::var_os("TMUX").is_some(),
        std::env::var("TERM").is_ok_and(|t| t.starts_with("screen")),
    );
    out.write_all(seq.as_bytes())?;
    out.flush()?;
    Ok(Method::Osc52 { truncated })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_osc52_variants() {
        let (plain, t) = osc52_sequence("hi", false, false);
        assert_eq!(plain, "\x1b]52;c;aGk=\x07");
        assert!(!t);
        let (tmux, _) = osc52_sequence("hi", true, false);
        assert_eq!(tmux, "\x1bPtmux;\x1b\x1b]52;c;aGk=\x07\x1b\\");
        let (screen, _) = osc52_sequence("hi", false, true);
        assert!(screen.starts_with("\x1bP\x1b]52"));
        let big = "é".repeat(OSC52_LIMIT);
        let (_, truncated) = osc52_sequence(&big, false, false);
        assert!(truncated);
    }

    #[cfg(unix)]
    #[test]
    fn run_tool_respects_timeout_for_large_payload() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("stalled-clip");
        std::fs::write(&fake, "#!/bin/sh\n/bin/sleep 4\n").unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let payload = "a".repeat(256 * 1024); // > 64 KiB Linux pipe buffer
        let t = Instant::now();
        let ok = run_tool(fake.to_str().unwrap(), &[], &payload);
        let took = t.elapsed();
        assert!(!ok);
        assert!(took < Duration::from_secs(2), "run_tool blocked for {took:?}, bypassing the 1s timeout");
    }
}
