//! Process-level terminal behavior, driven through a pseudo-terminal: srcscope must restore
//! the terminal when it is terminated by a signal, and a Ctrl-C typed while the external
//! editor owns the terminal must not kill the viewer.
#![cfg(target_os = "linux")]

use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct Session {
    master: std::fs::File,
    slave: OwnedFd,
    child: Child,
    out: Arc<Mutex<Vec<u8>>>,
    data: PathBuf,
    _dirs: (tempfile::TempDir, tempfile::TempDir),
}

fn set_cloexec(fd: i32) {
    // SAFETY: plain fcntl on a descriptor we own.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
    }
}

fn openpty(cols: u16, rows: u16) -> (std::fs::File, OwnedFd) {
    let (mut m, mut s) = (-1, -1);
    let ws = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
    // SAFETY: valid out-pointers; default termios (cooked mode, ISIG on).
    let r = unsafe { libc::openpty(&mut m, &mut s, std::ptr::null_mut(), std::ptr::null(), &ws) };
    assert_eq!(r, 0, "openpty: {}", std::io::Error::last_os_error());
    set_cloexec(m);
    set_cloexec(s);
    // SAFETY: fresh descriptors, owned from here on.
    unsafe { (std::fs::File::from_raw_fd(m), OwnedFd::from_raw_fd(s)) }
}

/// Passes `LLVM_PROFILE_FILE` through the cleared environment: `cargo llvm-cov` uses it to
/// tell instrumented binaries where to write their coverage profiles.
fn coverage_env() -> Option<(&'static str, std::ffi::OsString)> {
    std::env::var_os("LLVM_PROFILE_FILE").map(|v| ("LLVM_PROFILE_FILE", v))
}

/// Starts srcscope on `src/main.c` of a small workspace, inside a new session whose
/// controlling terminal is a fresh pty (like a terminal emulator would).
fn spawn(extra_args: &[String]) -> Session {
    let ws = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let root = ws.path().canonicalize().unwrap();
    std::fs::create_dir(root.join(".git")).unwrap();
    std::fs::create_dir(root.join("src")).unwrap();
    std::fs::write(root.join("src/main.c"), "int helper(int x) { return x; }\nint main(void) { return helper(1); }\n")
        .unwrap();
    let home = data.path().canonicalize().unwrap();
    let (master, slave) = openpty(120, 40);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_srcscope"));
    cmd.args(extra_args)
        .arg(root.join("src/main.c"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("TERM", "xterm-256color")
        .env("MARKERS", &home)
        .envs(coverage_env())
        .stdin(Stdio::from(slave.try_clone().unwrap()))
        .stdout(Stdio::from(slave.try_clone().unwrap()))
        .stderr(Stdio::from(slave.try_clone().unwrap()));
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd.spawn().expect("spawn srcscope");
    let out = Arc::new(Mutex::new(Vec::new()));
    let mut reader = master.try_clone().unwrap();
    let o = out.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 {
                break;
            }
            o.lock().unwrap().extend_from_slice(&buf[..n]);
        }
    });
    Session { master, slave, child, out, data: home, _dirs: (ws, data) }
}

fn find(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

impl Session {
    fn len(&self) -> usize {
        self.out.lock().unwrap().len()
    }

    fn since(&self, mark: usize) -> Vec<u8> {
        self.out.lock().unwrap()[mark..].to_vec()
    }

    fn wait_for(&self, needle: &[u8], mark: usize, secs: u64) -> bool {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < deadline {
            if find(&self.since(mark), needle) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    fn send(&mut self, bytes: &[u8]) {
        self.master.write_all(bytes).unwrap();
        self.master.flush().unwrap();
    }

    fn termios(&self) -> libc::termios {
        // SAFETY: zeroed termios is a valid out-parameter.
        let mut t: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: valid descriptor and pointer.
        assert_eq!(unsafe { libc::tcgetattr(self.slave.as_raw_fd(), &mut t) }, 0);
        t
    }

    fn wait_exit(&mut self, secs: u64) -> Option<ExitStatus> {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < deadline {
            if let Some(s) = self.child.try_wait().unwrap() {
                return Some(s);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }

    fn wait_file(&self, p: &Path, secs: u64) -> bool {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < deadline {
            if p.exists() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

const ALT_ON: &[u8] = b"\x1b[?1049h";
const ALT_OFF: &[u8] = b"\x1b[?1049l";
const MOUSE_OFF: &[u8] = b"\x1b[?1000l";

#[test]
fn sigterm_restores_the_terminal() {
    let mut s = spawn(&[]);
    assert!(s.wait_for(ALT_ON, 0, 20), "srcscope did not start: {:?}", String::from_utf8_lossy(&s.since(0)));
    assert!(s.wait_for(b"NORMAL", 0, 20), "no frame drawn");
    let raw = s.termios();
    assert_eq!(raw.c_lflag & (libc::ICANON | libc::ECHO), 0, "raw mode is on while running");
    let mark = s.len();
    // SAFETY: plain kill(2).
    unsafe { libc::kill(s.child.id() as i32, libc::SIGTERM) };
    let status = s.wait_exit(10).expect("srcscope did not exit on SIGTERM");
    std::thread::sleep(Duration::from_millis(100));
    let t = s.termios();
    let tail = s.since(mark);
    assert_eq!(status.code(), Some(128 + libc::SIGTERM), "unexpected exit status: {status:?}");
    assert!(
        t.c_lflag & libc::ICANON != 0 && t.c_lflag & libc::ECHO != 0,
        "SIGTERM left the terminal in raw mode; exit status {status:?}"
    );
    assert!(find(&tail, ALT_OFF), "SIGTERM left the alternate screen active");
    assert!(find(&tail, MOUSE_OFF), "SIGTERM left mouse reporting on");
}

#[test]
fn ctrl_c_while_the_editor_runs_does_not_kill_the_viewer() {
    // A stand-in for an editor that hands the terminal to a shell command (vim `:!make`):
    // the terminal is in cooked mode and the editor ignores SIGINT while waiting.
    let data = tempfile::tempdir().unwrap();
    let script = data.path().join("editor.sh");
    std::fs::write(
        &script,
        "trap '' INT\n: > \"$MARKERS/started\"\ni=0\nwhile [ ! -e \"$MARKERS/release\" ] && [ $i -lt 200 ]; do sleep 0.05; i=$((i+1)); done\n: > \"$MARKERS/finished\"\n",
    )
    .unwrap();
    let mut s = spawn(&["--editor".into(), format!("sh {}", script.display())]);
    assert!(s.wait_for(ALT_ON, 0, 20), "srcscope did not start");
    assert!(s.wait_for(b"NORMAL", 0, 20), "no frame drawn");
    s.send(b":e\r");
    let started = s.data.join("started");
    assert!(s.wait_file(&started, 10), "editor did not start");
    let cooked = s.termios();
    assert_ne!(cooked.c_lflag & libc::ISIG, 0, "the editor's terminal is in cooked mode");
    s.send(b"\x03");
    std::thread::sleep(Duration::from_millis(400));
    let early = s.child.try_wait().unwrap();
    std::fs::write(s.data.join("release"), "").unwrap();
    assert!(early.is_none(), "Ctrl-C typed while the editor ran killed srcscope: {early:?}");
    let mark = s.len();
    assert!(s.wait_for(ALT_ON, mark, 10), "srcscope did not take the terminal back after the editor");
    s.send(b":q\r");
    let status = s.wait_exit(10).expect("srcscope did not quit");
    assert!(status.success(), "{status:?}");
}

#[test]
fn sigint_restores_the_terminal() {
    let mut s = spawn(&[]);
    assert!(s.wait_for(ALT_ON, 0, 20), "srcscope did not start: {:?}", String::from_utf8_lossy(&s.since(0)));
    assert!(s.wait_for(b"NORMAL", 0, 20), "no frame drawn");
    let raw = s.termios();
    assert_eq!(raw.c_lflag & (libc::ICANON | libc::ECHO), 0, "raw mode is on while running");
    let mark = s.len();
    // SAFETY: plain kill(2).
    unsafe { libc::kill(s.child.id() as i32, libc::SIGINT) };
    let status = s.wait_exit(10).expect("srcscope did not exit on SIGINT");
    std::thread::sleep(Duration::from_millis(100));
    let t = s.termios();
    let tail = s.since(mark);
    assert_eq!(status.code(), Some(128 + libc::SIGINT), "unexpected exit status: {status:?}");
    assert!(
        t.c_lflag & libc::ICANON != 0 && t.c_lflag & libc::ECHO != 0,
        "SIGINT left the terminal in raw mode; exit status {status:?}"
    );
    assert!(find(&tail, ALT_OFF), "SIGINT left the alternate screen active");
    assert!(find(&tail, MOUSE_OFF), "SIGINT left mouse reporting on");
}

#[test]
fn log_file_option_writes_a_private_log() {
    use std::os::unix::fs::PermissionsExt;
    let logs = tempfile::tempdir().unwrap();
    let log = logs.path().join("x.log");
    // `spawn` clears the environment, so `SRCSCOPE_LOG` is unset and `--log-file` alone
    // turns logging on.
    let mut s = spawn(&["--log-file".into(), log.to_str().unwrap().into()]);
    assert!(s.wait_for(ALT_ON, 0, 20), "srcscope did not start: {:?}", String::from_utf8_lossy(&s.since(0)));
    assert!(s.wait_for(b"NORMAL", 0, 20), "no frame drawn");
    s.send(b":q\r");
    let status = s.wait_exit(10).expect("srcscope did not quit");
    assert!(status.success(), "{status:?}");
    let meta = std::fs::metadata(&log).expect("no log file was written");
    assert_eq!(meta.permissions().mode() & 0o777, 0o600, "the log must be readable by its owner only");
    let text = std::fs::read_to_string(&log).unwrap();
    let startup = format!("logging to {}", log.display());
    assert!(text.contains(&startup) && text.contains("workspace root"), "{text}");
    assert!(!s.data.join("state/srcscope/srcscope.log").exists(), "the state directory got a log too");
}

/// Spawns srcscope on a fresh PTY whose sole master fd is owned directly by the caller, so
/// dropping `master` genuinely closes the PTY master and triggers SIGHUP / POLLHUP.
fn spawn_closeable(ignore_sighup: bool) -> (std::fs::File, Child, (tempfile::TempDir, tempfile::TempDir)) {
    let ws = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let root = ws.path().canonicalize().unwrap();
    std::fs::create_dir(root.join(".git")).unwrap();
    std::fs::create_dir(root.join("src")).unwrap();
    std::fs::write(root.join("src/main.c"), "int helper(int x) { return x; }\nint main(void) { return helper(1); }\n")
        .unwrap();
    let home = data.path().canonicalize().unwrap();
    let (master, slave) = openpty(120, 40);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_srcscope"));
    cmd.arg(root.join("src/main.c"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("TERM", "xterm-256color")
        .envs(coverage_env())
        .stdin(Stdio::from(slave.try_clone().unwrap()))
        .stdout(Stdio::from(slave.try_clone().unwrap()))
        .stderr(Stdio::from(slave.try_clone().unwrap()));
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            if ignore_sighup {
                libc::signal(libc::SIGHUP, libc::SIG_IGN);
            }
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd.spawn().expect("spawn srcscope");
    drop(slave);
    (master, child, (ws, data))
}

fn read_until(master: &mut std::fs::File, needle: &[u8], secs: u64) -> bool {
    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    let fd = master.as_raw_fd();
    while Instant::now() < deadline {
        let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        // SAFETY: valid pollfd on owned descriptor.
        let r = unsafe { libc::poll(&mut pfd, 1, 50) };
        if r > 0 && (pfd.revents & libc::POLLIN) != 0 {
            match master.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    out.extend_from_slice(&buf[..n]);
                    if find(&out, needle) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn wait_child_exit(child: &mut Child, secs: u64) -> Option<ExitStatus> {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        if let Some(s) = child.try_wait().unwrap() {
            return Some(s);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    None
}

#[test]
fn terminal_close_sighup_does_not_hang_on_input_join() {
    let (mut master, mut child, _dirs) = spawn_closeable(false);
    assert!(read_until(&mut master, b"NORMAL", 20), "srcscope did not draw initial frame");
    // Dropping the sole PTY master simulates closing the terminal emulator tab / SSH drop.
    drop(master);
    let status = wait_child_exit(&mut child, 5);
    if status.is_none() {
        let _ = child.kill();
        let _ = child.wait();
        panic!("srcscope hung after PTY master closed (SIGHUP / POLLHUP)");
    }
}

#[test]
fn pty_hangup_with_sighup_ignored_exits_cleanly() {
    let (mut master, mut child, _dirs) = spawn_closeable(true);
    assert!(read_until(&mut master, b"NORMAL", 20), "srcscope did not draw initial frame");
    // Let the tiny initial index settle so the app is completely idle (no dirty redraws)
    // before the PTY master closes.
    std::thread::sleep(Duration::from_millis(300));
    drop(master);
    let status = wait_child_exit(&mut child, 5);
    let Some(status) = status else {
        let _ = child.kill();
        let _ = child.wait();
        panic!("srcscope hung on PTY hangup when SIGHUP was ignored");
    };
    assert!(status.success(), "expected clean exit on PTY hangup with SIGHUP ignored, got {status:?}");
}

#[test]
fn sigquit_restores_terminal_and_exits_with_128_plus_sigquit() {
    let mut s = spawn(&[]);
    assert!(s.wait_for(ALT_ON, 0, 20), "srcscope did not start");
    assert!(s.wait_for(b"NORMAL", 0, 20), "no frame drawn");
    let mark = s.len();
    // SAFETY: plain kill(2).
    unsafe { libc::kill(s.child.id() as i32, libc::SIGQUIT) };
    let status = s.wait_exit(10).expect("srcscope did not exit on SIGQUIT");
    std::thread::sleep(Duration::from_millis(100));
    let t = s.termios();
    let tail = s.since(mark);
    assert_eq!(status.code(), Some(128 + libc::SIGQUIT), "unexpected exit status: {status:?}");
    assert!(t.c_lflag & libc::ICANON != 0 && t.c_lflag & libc::ECHO != 0, "SIGQUIT left raw mode on");
    assert!(find(&tail, ALT_OFF), "SIGQUIT left alt-screen active");
    assert!(find(&tail, MOUSE_OFF), "SIGQUIT left mouse reporting on");
}

#[test]
fn mouse_toggle_emits_ansi_without_1003_and_detached_editor_stays_in_tui() {
    use std::os::unix::fs::PermissionsExt;
    const MOUSE_ON: &[u8] = b"\x1b[?1000h\x1b[?1002h\x1b[?1006h";

    // A script named `code` triggers detached GUI editor mode in `editor::build`.
    let bin_dir = tempfile::tempdir().unwrap();
    let fake_code = bin_dir.path().join("code");
    std::fs::write(&fake_code, "#!/bin/sh\n: > \"$MARKERS/gui_opened\"\n").unwrap();
    std::fs::set_permissions(&fake_code, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut s = spawn(&["--editor".into(), fake_code.to_str().unwrap().into()]);
    assert!(s.wait_for(ALT_ON, 0, 20), "srcscope did not start");
    assert!(s.wait_for(b"NORMAL", 0, 20), "no frame drawn");

    // `:mouse off` emits DisableMouseCapture (`\x1b[?1000l`).
    let m1 = s.len();
    s.send(b":mouse off\r");
    assert!(s.wait_for(MOUSE_OFF, m1, 10), "expected MOUSE_OFF on `:mouse off`");

    // `:mouse on` emits EnableMouse (1000/1002/1006) and NEVER xterm mode 1003.
    let m2 = s.len();
    s.send(b":mouse on\r");
    assert!(s.wait_for(MOUSE_ON, m2, 10), "expected MOUSE_ON on `:mouse on`");
    assert!(!find(&s.since(m2), b"1003"), "all-motion mode 1003 must never be enabled");

    // Detached GUI editor launches without leaving alt-screen or cooked-mode switching.
    let m3 = s.len();
    s.send(b":e\r");
    assert!(s.wait_file(&s.data.join("gui_opened"), 10), "detached GUI editor did not run");
    assert!(s.wait_for(b"opened in", m3, 10), "expected detached-editor toast");
    assert!(!find(&s.since(m3), ALT_OFF), "detached editor must not leave alt-screen");
    let raw = s.termios();
    assert_eq!(raw.c_lflag & (libc::ICANON | libc::ECHO), 0, "detached editor must keep raw mode");

    s.send(b":q\r");
    let status = s.wait_exit(10).expect("srcscope did not quit");
    assert!(status.success(), "{status:?}");
}

#[test]
fn osc52_yank_over_64kib_truncates_and_warns_over_ssh() {
    let ws = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let root = ws.path().canonicalize().unwrap();
    std::fs::create_dir(root.join(".git")).unwrap();
    let big: String =
        (0..1500).map(|i| format!("int var_{i:04} = 0x12345678; /* padding_text_padding_text */\n")).collect();
    assert!(big.len() > 70 * 1024);
    std::fs::write(root.join("big.c"), &big).unwrap();

    let home = data.path().canonicalize().unwrap();
    let (master, slave) = openpty(140, 40);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_srcscope"));
    cmd.arg(root.join("big.c"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("TERM", "xterm-256color")
        // Remote SSH indicator forces OSC 52 instead of local xclip/wl-copy.
        .env("SSH_TTY", "/dev/pts/0")
        .envs(coverage_env())
        .stdin(Stdio::from(slave.try_clone().unwrap()))
        .stdout(Stdio::from(slave.try_clone().unwrap()))
        .stderr(Stdio::from(slave.try_clone().unwrap()));
    // SAFETY: async-signal-safe calls only between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd.spawn().expect("spawn srcscope");
    let out = Arc::new(Mutex::new(Vec::new()));
    let mut reader = master.try_clone().unwrap();
    let o = out.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 {
                break;
            }
            o.lock().unwrap().extend_from_slice(&buf[..n]);
        }
    });
    let mut s = Session { master, slave, child, out, data: home, _dirs: (ws, data) };
    assert!(s.wait_for(ALT_ON, 0, 20), "srcscope did not start");
    assert!(s.wait_for(b"NORMAL", 0, 20), "no frame drawn");

    let mark = s.len();
    s.send(b"ggVGy");
    assert!(s.wait_for(b"\x1b]52;c;", mark, 10), "expected OSC 52 escape sequence");
    assert!(s.wait_for(b"64 KiB", mark, 10), "expected 64 KiB truncation warning toast");

    s.send(b":q\r");
    let status = s.wait_exit(10).expect("srcscope did not quit");
    assert!(status.success(), "{status:?}");
}
