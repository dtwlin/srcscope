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
    local_tool_with(
        cfg!(target_os = "macos"),
        std::env::var_os("WAYLAND_DISPLAY").is_some(),
        std::env::var_os("DISPLAY").is_some(),
        std::env::var_os("PATH").as_deref(),
    )
}

fn local_tool_with(
    is_macos: bool,
    wayland: bool,
    x11: bool,
    path_env: Option<&std::ffi::OsStr>,
) -> Option<(&'static str, &'static [&'static str])> {
    let has = |bin: &str| path_env.is_some_and(|p| std::env::split_paths(p).any(|d| d.join(bin).is_file()));
    if is_macos && has("pbcopy") {
        return Some(("pbcopy", &[]));
    }
    if wayland && has("wl-copy") {
        return Some(("wl-copy", &[]));
    }
    if x11 && has("xclip") {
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

fn run_tool(bin: &str, args: &[&str], text: &str, abort: &dyn Fn() -> bool) -> bool {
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
            Ok(None) if Instant::now() < deadline && !abort() => {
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
/// is tried first, then OSC 52. `out` receives escape sequences (the terminal). `abort`
/// is polled while waiting for a clipboard tool (e.g. a termination signal arrived).
pub fn copy(text: &str, out: &mut impl Write, abort: &dyn Fn() -> bool) -> std::io::Result<Method> {
    copy_with(
        text,
        out,
        abort,
        remote_session(),
        local_tool(),
        std::env::var_os("TMUX").is_some(),
        std::env::var("TERM").is_ok_and(|t| t.starts_with("screen")),
    )
}

fn copy_with(
    text: &str,
    out: &mut impl Write,
    abort: &dyn Fn() -> bool,
    remote: bool,
    tool: Option<(&'static str, &[&str])>,
    tmux: bool,
    screen: bool,
) -> std::io::Result<Method> {
    if !remote
        && let Some((bin, args)) = tool
        && run_tool(bin, args, text, abort)
    {
        return Ok(Method::Tool(bin));
    }
    let (seq, truncated) = osc52_sequence(text, tmux, screen);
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

    #[test]
    fn local_tool_detection_and_copy_dispatch() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["pbcopy", "wl-copy", "xclip"] {
            std::fs::write(dir.path().join(name), "").unwrap();
        }
        let path_val = dir.path().as_os_str();
        assert_eq!(local_tool_with(true, true, true, Some(path_val)), Some(("pbcopy", &[][..])));
        assert_eq!(local_tool_with(false, true, true, Some(path_val)), Some(("wl-copy", &[][..])));
        assert_eq!(
            local_tool_with(false, false, true, Some(path_val)),
            Some(("xclip", &["-selection", "clipboard"][..]))
        );
        assert_eq!(local_tool_with(false, false, false, Some(path_val)), None);
        assert_eq!(local_tool_with(true, true, true, None), None);

        // Remote sessions always skip local tools and emit OSC 52.
        let mut out = Vec::new();
        let m = copy_with("hello", &mut out, &|| false, true, Some(("/bin/cat", &[])), false, false).unwrap();
        assert_eq!(m, Method::Osc52 { truncated: false });
        assert_eq!(out, b"\x1b]52;c;aGVsbG8=\x07");

        // Failing/missing local tool falls back cleanly to OSC 52 (including truncation).
        let mut out = Vec::new();
        let big = "x".repeat(OSC52_LIMIT + 10);
        let m = copy_with(&big, &mut out, &|| false, false, Some(("/nonexistent/srcscope-clip", &[])), false, false)
            .unwrap();
        assert_eq!(m, Method::Osc52 { truncated: true });
        assert!(out.starts_with(b"\x1b]52;c;"));

        // Direct `copy()` entry point succeeds cleanly without panicking.
        let mut out = Vec::new();
        let _ = copy("direct", &mut out, &|| false).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn run_tool_success_failure_and_missing_binary() {
        let dir = tempfile::tempdir().unwrap();
        let dump = dir.path().join("captured.txt");

        assert!(run_tool(
            "/bin/sh",
            &["-c", "cat > \"$1\"", "_", dump.to_str().unwrap()],
            "copied text\n",
            &|| false
        ));
        assert_eq!(std::fs::read_to_string(&dump).unwrap(), "copied text\n");

        assert!(!run_tool("/bin/sh", &["-c", "cat >/dev/null; exit 1"], "ignored", &|| false));

        assert!(!run_tool("/nonexistent/srcscope-missing-clip", &[], "ignored", &|| false));

        // Local working tool via `copy_with` returns `Method::Tool` and writes nothing to `out`.
        let mut out = Vec::new();
        let m = copy_with("via-tool", &mut out, &|| false, false, Some(("/bin/cat", &[])), false, false).unwrap();
        assert_eq!(m, Method::Tool("/bin/cat"));
        assert!(out.is_empty());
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
        let ok = run_tool(fake.to_str().unwrap(), &[], &payload, &|| false);
        let took = t.elapsed();
        assert!(!ok);
        assert!(took < Duration::from_secs(2), "run_tool blocked for {took:?}, bypassing the 1s timeout");
    }

    /// Once `abort` turns true (a termination signal arrived), a tool that never exits is
    /// killed right away, with the process it started, instead of at the timeout.
    #[cfg(unix)]
    #[test]
    fn run_tool_kills_a_stalled_tool_when_aborted() {
        use std::cell::{Cell, RefCell};
        use std::io::Read;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

        // On a starved machine the tool may not report in before run_tool's own 1 s timeout;
        // such an attempt says nothing about aborting, so it is repeated.
        for attempt in 1..=3 {
            let dir = tempfile::tempdir().unwrap();
            // The tool starts a helper in its process group that reports the tool's pid
            // through a FIFO and holds it open: end of file shows the helper has exited, even
            // before anyone reaps it.
            let fifo = dir.path().join("report");
            let c_path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
            // SAFETY: a valid NUL-terminated path.
            assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0, "{}", std::io::Error::last_os_error());
            // Opened for reading first, so the helper's open for writing does not block.
            let report = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(&fifo).unwrap();
            let tool = dir.path().join("stalled-clip");
            std::fs::write(&tool, "#!/bin/sh\n{ echo $$; exec /bin/sleep 30; } > \"$1\" &\nexec /bin/sleep 30\n")
                .unwrap();
            std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();

            let (polls, pid_line, aborted_at) = (Cell::new(0), RefCell::new(Vec::new()), Cell::new(None));
            // False on the first poll, true from then on once the tool has reported in.
            let abort = || {
                polls.set(polls.get() + 1);
                let mut buf = [0u8; 32];
                if let Ok(n) = (&report).read(&mut buf) {
                    pid_line.borrow_mut().extend_from_slice(&buf[..n]);
                }
                let abort = polls.get() > 1 && pid_line.borrow().ends_with(b"\n");
                if abort && aborted_at.get().is_none() {
                    aborted_at.set(Some(Instant::now()));
                }
                abort
            };
            let start = Instant::now();
            let ok = run_tool(tool.to_str().unwrap(), &[fifo.to_str().unwrap()], "text", &abort);
            let returned = Instant::now();
            assert!(!ok, "an aborted copy is not a success");
            // Aborting well before the timeout, then returning promptly, shows the abort (not
            // the timeout) ended the wait.
            let Some(aborted_at) = aborted_at.get().filter(|t| *t - start < Duration::from_millis(800)) else {
                assert!(
                    attempt < 3,
                    "the tool never reported in early ({} polls in {:?})",
                    polls.get(),
                    returned - start
                );
                continue;
            };
            let lag = returned - aborted_at;
            assert!(lag < Duration::from_millis(200), "run_tool returned {lag:?} after abort turned true");

            let pid: libc::pid_t = std::str::from_utf8(&pid_line.borrow()).unwrap().trim().parse().unwrap();
            // SAFETY: signal 0 only checks whether the process exists.
            let r = unsafe { libc::kill(pid, 0) };
            let err = std::io::Error::last_os_error();
            assert_eq!(r, -1, "the tool (pid {pid}) is still running or was not reaped");
            assert_eq!(err.raw_os_error(), Some(libc::ESRCH), "{err}");
            // The whole process group was killed: the helper no longer holds the FIFO open.
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                match (&report).read(&mut [0u8; 32]) {
                    Ok(0) => break,
                    _ if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
                    other => panic!("the helper in the tool's process group survived: {other:?}"),
                }
            }
            return;
        }
    }
}
