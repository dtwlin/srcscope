//! Terminal setup/teardown and the controllable input thread.
//!
//! The input thread polls with a short timeout and can be paused with an acknowledged
//! handshake, guaranteeing that no thread reads the TTY while an external editor runs.

use std::fmt;
use std::io::{Stdout, Write, stdout};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;
use std::time::Duration;

use crossterm::event::{
    self, DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste, EnableFocusChange,
    Event,
};
use crossterm::execute;
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

pub type Term = Terminal<CrosstermBackend<Stdout>>;

/// Enables mouse reporting for button presses, releases, drags, and the wheel, in SGR
/// encoding. Unlike crossterm's `EnableMouseCapture`, plain pointer motion (mode 1003)
/// is not requested during normal browsing, so moving the mouse does not flood the input
/// thread with events.
pub struct EnableMouse;

impl crossterm::Command for EnableMouse {
    fn write_ansi(&self, f: &mut impl fmt::Write) -> fmt::Result {
        f.write_str("\x1b[?1000h\x1b[?1002h\x1b[?1006h")
    }

    #[cfg(windows)]
    fn execute_winapi(&self) -> std::io::Result<()> {
        crossterm::Command::execute_winapi(&crossterm::event::EnableMouseCapture)
    }

    #[cfg(windows)]
    fn is_ansi_code_supported(&self) -> bool {
        false
    }
}

/// Enables any-event pointer-motion reporting (DEC mode 1003) in addition to clicks,
/// drags, and SGR encoding so hovering highlights items inside an open context menu.
pub struct EnableMouseHover;

impl crossterm::Command for EnableMouseHover {
    fn write_ansi(&self, f: &mut impl fmt::Write) -> fmt::Result {
        f.write_str("\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1006h")
    }

    #[cfg(windows)]
    fn execute_winapi(&self) -> std::io::Result<()> {
        crossterm::Command::execute_winapi(&crossterm::event::EnableMouseCapture)
    }

    #[cfg(windows)]
    fn is_ansi_code_supported(&self) -> bool {
        false
    }
}

/// Disables any-event pointer-motion reporting (mode 1003) and immediately re-enables
/// button/drag/SGR reporting (1000/1002/1006), because xterm-compatible terminals treat
/// modes 1000, 1002, and 1003 as mutually exclusive and clearing 1003 alone turns mouse
/// tracking off completely.
pub struct DisableMouseHover;

impl crossterm::Command for DisableMouseHover {
    fn write_ansi(&self, f: &mut impl fmt::Write) -> fmt::Result {
        f.write_str("\x1b[?1003l\x1b[?1000h\x1b[?1002h\x1b[?1006h")
    }

    #[cfg(windows)]
    fn execute_winapi(&self) -> std::io::Result<()> {
        crossterm::Command::execute_winapi(&crossterm::event::EnableMouseCapture)
    }

    #[cfg(windows)]
    fn is_ansi_code_supported(&self) -> bool {
        false
    }
}

/// Enters raw mode and the alternate screen, with mouse reporting when `mouse` is set.
/// While the mouse is captured, the terminal's own selection usually needs Shift.
pub fn enter_tui(mouse: bool) -> std::io::Result<()> {
    record_tty_fds();
    enable_raw_mode()?;
    let res = (|| -> std::io::Result<()> {
        execute!(stdout(), EnterAlternateScreen, EnableBracketedPaste, EnableFocusChange)?;
        if mouse {
            execute!(stdout(), EnableMouse)?;
        }
        Ok(())
    })();
    if res.is_err() {
        leave_tui();
    }
    res
}

/// Restores the terminal. Safe to call more than once (used by the panic hook).
pub fn leave_tui() {
    let _ = execute!(
        stdout(),
        DisableMouseCapture,
        DisableFocusChange,
        DisableBracketedPaste,
        LeaveAlternateScreen,
        crossterm::cursor::Show
    );
    let _ = disable_raw_mode();
}

/// Turns mouse reporting on or off while the viewer runs (`:mouse`).
/// Normal `:mouse on` emits [`EnableMouse`] (1000/1002/1006 without 1003); when pointer-hover
/// tracking (mode 1003) was active, `sync_mouse_modes` clears it via [`set_mouse_hover`].
pub fn set_mouse(on: bool) -> std::io::Result<()> {
    if on { execute!(stdout(), EnableMouse) } else { execute!(stdout(), DisableMouseCapture) }
}

/// Toggles pointer-hover tracking (mode 1003) dynamically for open context menus without
/// losing button/drag tracking when hover tracking turns back off.
pub fn set_mouse_hover(mouse_on: bool, hover_on: bool) -> std::io::Result<()> {
    if !mouse_on {
        execute!(stdout(), DisableMouseCapture)
    } else if hover_on {
        execute!(stdout(), EnableMouseHover)
    } else {
        execute!(stdout(), DisableMouseHover)
    }
}

pub fn new_terminal() -> std::io::Result<Term> {
    Terminal::new(CrosstermBackend::new(stdout()))
}

/// Clears the screen without querying the cursor position.
pub fn clear_screen() -> std::io::Result<()> {
    execute!(stdout(), crossterm::terminal::Clear(crossterm::terminal::ClearType::All))
}

/// Termination signal received (`SIGTERM`, `SIGHUP`, or `SIGQUIT`), if any.
static TERMINATE_SIGNAL: AtomicI32 = AtomicI32::new(0);
/// Async-signal-safe boolean mirror of `TERMINATE_SIGNAL` for `&AtomicBool` cancellation APIs.
static TERMINATED_BOOL: AtomicBool = AtomicBool::new(false);

/// True once a termination signal has requested a graceful exit.
pub fn terminated() -> bool {
    TERMINATE_SIGNAL.load(Ordering::Relaxed) != 0
}

/// Shared `&'static AtomicBool` flipped to `true` when a termination signal arrives.
pub fn terminate_flag() -> &'static AtomicBool {
    &TERMINATED_BOOL
}

/// Conventional shell exit code (`128 + signal`) when terminated by a signal.
pub fn termination_exit_code() -> Option<u8> {
    exit_code_for_signal(TERMINATE_SIGNAL.load(Ordering::Relaxed))
}

fn exit_code_for_signal(sig: i32) -> Option<u8> {
    (sig > 0).then(|| 128u8.saturating_add(u8::try_from(sig).unwrap_or(u8::MAX)))
}

#[cfg(unix)]
extern "C" fn on_terminate(sig: libc::c_int) {
    let _ = TERMINATE_SIGNAL.compare_exchange(0, sig, Ordering::Relaxed, Ordering::Relaxed);
    TERMINATED_BOOL.store(true, Ordering::Relaxed);
}

/// Bitmask of standard descriptors (`1 << 0` for stdin, `1 << 1` for stdout) that were a
/// TTY when `enter_tui` ran. Recorded up front because on Linux `isatty()` returns 0 (via
/// `EIO` from `TCGETS`) once a PTY master has closed.
#[cfg(unix)]
static TTY_FDS: AtomicU8 = AtomicU8::new(0);

#[cfg(unix)]
fn record_tty_fds() {
    let mut mask = 0u8;
    // SAFETY: `isatty` is a non-blocking fd query.
    unsafe {
        if libc::isatty(libc::STDIN_FILENO) == 1 {
            mask |= 1;
        }
        if libc::isatty(libc::STDOUT_FILENO) == 1 {
            mask |= 2;
        }
    }
    TTY_FDS.store(mask, Ordering::Relaxed);
}

#[cfg(not(unix))]
fn record_tty_fds() {}

/// Non-blocking check for whether the controlling terminal / PTY has hung up (e.g.
/// terminal window closed or SSH dropped). Prevents hanging inside crossterm's `mio`
/// reader loop when EOF/EIO arrives on a closed PTY.
pub fn tty_hung_up() -> bool {
    #[cfg(unix)]
    {
        let mask = TTY_FDS.load(Ordering::Relaxed);
        let mut fds = [0; 2];
        let mut n = 0usize;
        if (mask & 1) != 0 {
            fds[n] = libc::STDIN_FILENO;
            n += 1;
        }
        if (mask & 2) != 0 {
            fds[n] = libc::STDOUT_FILENO;
            n += 1;
        }
        n > 0 && fds_hung_up(&fds[..n])
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// True when any of `fds` (all terminals when recorded) is no longer usable.
///
/// This is a fallback for a terminal that went away without delivering `SIGHUP` (for
/// example when `SIGHUP` is ignored); normally the `SIGHUP` handler ends the session.
/// Linux makes terminal ioctls fail after a hang-up, so `isatty()` turns false, and
/// `poll(2)` reports `POLLHUP`. macOS does not support `poll(2)` on terminal devices (it
/// reports `POLLNVAL` for a healthy terminal), so `poll` is consulted only on Linux, and on
/// macOS a hang-up may only be detected through `SIGHUP`.
#[cfg(unix)]
fn fds_hung_up(fds: &[libc::c_int]) -> bool {
    // SAFETY: `isatty` is a non-blocking query on a descriptor number.
    if fds.iter().any(|&fd| unsafe { libc::isatty(fd) } != 1) {
        return true;
    }
    #[cfg(target_os = "linux")]
    {
        let mut pfds = [libc::pollfd { fd: -1, events: 0, revents: 0 }; 2];
        let n = fds.len().min(pfds.len());
        for (p, &fd) in pfds.iter_mut().zip(fds) {
            p.fd = fd;
        }
        // SAFETY: valid `pollfd` slice of length `n` with `timeout = 0` (non-blocking).
        let r = unsafe { libc::poll(pfds.as_mut_ptr(), n as libc::nfds_t, 0) };
        if r > 0 && pfds[..n].iter().any(|p| (p.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0) {
            return true;
        }
    }
    false
}

/// Installs async-signal-safe handlers for termination signals (`SIGINT`, `SIGTERM`,
/// `SIGHUP`, `SIGQUIT`) so the run loop exits cleanly and restores the terminal. Restores
/// the previous handlers when dropped.
pub struct SignalGuard {
    #[cfg(unix)]
    saved: [(libc::c_int, libc::sigaction); 4],
}

impl SignalGuard {
    pub fn install() -> SignalGuard {
        TERMINATE_SIGNAL.store(0, Ordering::Relaxed);
        TERMINATED_BOOL.store(false, Ordering::Relaxed);
        #[cfg(unix)]
        {
            const SIGS: [libc::c_int; 4] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT];
            // SAFETY: `sigaction` is a plain C struct; `on_terminate` only does an atomic store.
            let saved = unsafe {
                let mut sa: libc::sigaction = std::mem::zeroed();
                sa.sa_sigaction = on_terminate as *const () as usize;
                sa.sa_flags = libc::SA_RESTART;
                libc::sigemptyset(&mut sa.sa_mask);
                let mut prev = [(0, std::mem::zeroed::<libc::sigaction>()); 4];
                for (i, &sig) in SIGS.iter().enumerate() {
                    let mut old: libc::sigaction = std::mem::zeroed();
                    libc::sigaction(sig, std::ptr::null(), &mut old);
                    if old.sa_sigaction != libc::SIG_IGN {
                        libc::sigaction(sig, &sa, &mut old);
                    }
                    prev[i] = (sig, old);
                }
                prev
            };
            SignalGuard { saved }
        }
        #[cfg(not(unix))]
        {
            SignalGuard {}
        }
    }
}

impl Drop for SignalGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            // SAFETY: restoring previously saved `sigaction` dispositions.
            unsafe {
                for (sig, old) in &self.saved {
                    libc::sigaction(*sig, old, std::ptr::null_mut());
                }
            }
        }
    }
}

/// Runs a foreground child command while ignoring `SIGINT` and `SIGQUIT` in the parent
/// (mirroring POSIX `system(3)`), restoring default signal dispositions in the child
/// before `exec`. Without this, pressing Ctrl-C inside an editor's shell command (e.g.
/// Vim `:!make`) kills `srcscope` and orphans the editor.
pub fn run_foreground_command(cmd: &mut std::process::Command) -> std::io::Result<std::process::ExitStatus> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        struct IgnoreGuard([(libc::c_int, libc::sigaction); 2]);
        impl Drop for IgnoreGuard {
            fn drop(&mut self) {
                // SAFETY: restoring previously saved `sigaction` dispositions.
                unsafe {
                    for (sig, old) in &self.0 {
                        libc::sigaction(*sig, old, std::ptr::null_mut());
                    }
                }
            }
        }
        const SIGS: [libc::c_int; 2] = [libc::SIGINT, libc::SIGQUIT];
        // SAFETY: ignoring SIGINT/SIGQUIT in parent and restoring SIG_DFL in child pre_exec.
        let _guard = unsafe {
            let mut ign: libc::sigaction = std::mem::zeroed();
            ign.sa_sigaction = libc::SIG_IGN;
            libc::sigemptyset(&mut ign.sa_mask);
            let mut prev = [(0, std::mem::zeroed::<libc::sigaction>()); 2];
            for (i, &sig) in SIGS.iter().enumerate() {
                let mut old: libc::sigaction = std::mem::zeroed();
                libc::sigaction(sig, &ign, &mut old);
                prev[i] = (sig, old);
            }
            cmd.pre_exec(|| {
                let mut dfl: libc::sigaction = std::mem::zeroed();
                dfl.sa_sigaction = libc::SIG_DFL;
                libc::sigemptyset(&mut dfl.sa_mask);
                for sig in [libc::SIGINT, libc::SIGQUIT] {
                    libc::sigaction(sig, &dfl, std::ptr::null_mut());
                }
                Ok(())
            });
            IgnoreGuard(prev)
        };
        cmd.status()
    }
    #[cfg(not(unix))]
    {
        cmd.status()
    }
}

/// The first panic on a background thread (indexing, parsing, search), for the UI to
/// report. Such a panic must not restore the terminal while the UI keeps running.
pub static BACKGROUND_PANIC: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Installs the panic hook. On the main thread it restores the terminal, then prints
/// the message; on other threads it only records the message for the status bar. The
/// message is sanitized because a panic message can quote file text.
pub fn install_panic_hook() {
    std::panic::set_hook(Box::new(move |info| {
        let payload = info.payload();
        let msg = payload
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "panic".into());
        let loc = info.location().map(|l| format!(" at {}:{}", l.file(), l.line())).unwrap_or_default();
        let mut text = crate::text::sanitize_inline(&format!("{msg}{loc}"));
        if text.len() > 2000 {
            text.truncate(crate::text::clamp_to_boundary(&text, 2000));
            text.push('…');
        }
        let thread = std::thread::current();
        log::error!("panic on thread '{}': {text}", thread.name().unwrap_or("unnamed"));
        if thread.name() == Some("main") {
            leave_tui();
            let mut err = std::io::stderr();
            let _ = writeln!(err, "srcscope panicked: {text}");
            if std::env::var_os("RUST_BACKTRACE").is_some_and(|v| v != "0") {
                let _ = writeln!(err, "{}", std::backtrace::Backtrace::force_capture());
            }
        } else {
            let name = thread.name().unwrap_or("worker").to_string();
            let mut slot = BACKGROUND_PANIC.lock().unwrap_or_else(|e| e.into_inner());
            slot.get_or_insert_with(|| format!("{name}: {text}"));
        }
    }));
}

enum Control {
    /// Pause request number `n`; acknowledged with the same number.
    Pause(u64),
    Resume,
    Stop,
}

pub struct InputThread {
    control: Sender<Control>,
    acks: Receiver<u64>,
    last_pause: std::cell::Cell<u64>,
    closed: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl InputThread {
    pub fn spawn<F>(mut deliver: F) -> InputThread
    where
        F: FnMut(Event) -> bool + Send + 'static,
    {
        let (control, control_rx) = mpsc::channel::<Control>();
        let (ack_tx, acks) = mpsc::channel::<u64>();
        let closed = Arc::new(AtomicBool::new(false));
        let closed_bg = closed.clone();
        let handle = std::thread::Builder::new()
            .name("srcscope-input".into())
            .spawn(move || {
                loop {
                    match control_rx.try_recv() {
                        Ok(Control::Pause(n)) => {
                            let _ = ack_tx.send(n);
                            match control_rx.recv() {
                                Ok(Control::Resume) => continue,
                                _ => return,
                            }
                        }
                        Ok(Control::Stop) | Err(mpsc::TryRecvError::Disconnected) => return,
                        Ok(Control::Resume) | Err(mpsc::TryRecvError::Empty) => {}
                    }
                    if tty_hung_up() {
                        closed_bg.store(true, Ordering::Relaxed);
                        return;
                    }
                    match event::poll(Duration::from_millis(25)) {
                        Ok(true) => match event::read() {
                            Ok(ev) => {
                                if !deliver(ev) {
                                    return;
                                }
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                            Err(_) => {
                                closed_bg.store(true, Ordering::Relaxed);
                                return;
                            }
                        },
                        Ok(false) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => {
                            closed_bg.store(true, Ordering::Relaxed);
                            return;
                        }
                    }
                }
            })
            .expect("spawn input thread");
        InputThread { control, acks, last_pause: std::cell::Cell::new(0), closed, handle: Some(handle) }
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    /// Stops reading input; returns once the thread is no longer polling the TTY. Each
    /// request is numbered, so a late acknowledgement of an earlier, timed-out request is
    /// never mistaken for this one; a timed-out request is withdrawn with a `Resume`.
    pub fn pause(&self) -> bool {
        let n = self.last_pause.get() + 1;
        self.last_pause.set(n);
        if self.control.send(Control::Pause(n)).is_err() {
            return false;
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            match self.acks.recv_timeout(left) {
                Ok(ack) if ack == n => return true,
                Ok(_) => continue, // acknowledges an earlier request
                Err(_) => {
                    let _ = self.control.send(Control::Resume);
                    return false;
                }
            }
        }
    }

    pub fn resume(&self) {
        let _ = self.control.send(Control::Resume);
    }

    pub fn stop(&mut self) {
        let _ = self.control.send(Control::Stop);
        if let Some(h) = self.handle.take() {
            // Bound the join: if the PTY closed while crossterm's mio reader was inside
            // `event::poll`, it can spin on EOF/EIO; detaching lets the process exit cleanly.
            let deadline = std::time::Instant::now() + Duration::from_millis(200);
            while !h.is_finished() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            if h.is_finished() {
                let _ = h.join();
            }
        }
    }
}

impl Drop for InputThread {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Discards events that arrived while the editor owned the terminal.
pub fn drain_pending_events() {
    while matches!(event::poll(Duration::ZERO), Ok(true)) {
        if event::read().is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mouse_mode_requests_buttons_drag_and_sgr_but_not_all_motion() {
        let mut s = String::new();
        crossterm::Command::write_ansi(&EnableMouse, &mut s).unwrap();
        assert_eq!(s, "\x1b[?1000h\x1b[?1002h\x1b[?1006h");
        assert!(!s.contains("1003"), "all-motion tracking floods the input thread");
    }

    #[test]
    fn mouse_hover_enables_1003_and_disable_restores_button_and_drag_tracking() {
        let mut on = String::new();
        crossterm::Command::write_ansi(&EnableMouseHover, &mut on).unwrap();
        assert_eq!(on, "\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1006h");

        let mut off = String::new();
        crossterm::Command::write_ansi(&DisableMouseHover, &mut off).unwrap();
        assert_eq!(off, "\x1b[?1003l\x1b[?1000h\x1b[?1002h\x1b[?1006h");
        assert!(
            off.find("1003l").unwrap() < off.find("1000h").unwrap(),
            "1003l must precede re-enabling 1000/1002/1006 for xterm/tmux compatibility"
        );

        let mut full_off = String::new();
        crossterm::Command::write_ansi(&DisableMouseCapture, &mut full_off).unwrap();
        assert!(full_off.contains("1003l"), "leave_tui/DisableMouseCapture must also clear 1003: {full_off}");
    }

    #[test]
    fn signal_exit_codes_follow_shell_convention() {
        assert_eq!(exit_code_for_signal(0), None);
        assert_eq!(exit_code_for_signal(-1), None);
        assert_eq!(exit_code_for_signal(15), Some(143));
        assert_eq!(exit_code_for_signal(2), Some(130));
        assert_eq!(exit_code_for_signal(1000), Some(255));
    }

    /// A healthy terminal must never look hung up: on platforms whose `poll(2)` rejects
    /// terminal devices, a false positive would make srcscope quit right after starting.
    #[cfg(unix)]
    #[test]
    fn hangup_check_accepts_a_live_terminal() {
        let (mut master, mut slave) = (-1, -1);
        // SAFETY: valid out-pointers; null name, termios, and window size are allowed.
        let r = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut::<libc::termios>(),
                std::ptr::null_mut::<libc::winsize>(),
            )
        };
        assert_eq!(r, 0, "openpty: {}", std::io::Error::last_os_error());
        assert!(!fds_hung_up(&[slave]), "a live terminal was reported as hung up");
        assert!(fds_hung_up(&[-1]), "an invalid descriptor is not a usable terminal");
        // SAFETY: closing descriptors returned by openpty.
        unsafe { libc::close(master) };
        // SAFETY: closing a descriptor returned by openpty.
        unsafe { libc::close(slave) };
    }

    /// Closing the PTY master (the terminal window closed, SSH dropped) hangs up the slave.
    /// Linux only: on macOS `fds_hung_up` cannot detect this (it does not use `poll` there).
    #[cfg(target_os = "linux")]
    #[test]
    fn hangup_check_detects_a_closed_master() {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::time::Instant;
        // Close-on-exec from the start (unlike `openpty`), so a process spawned by a
        // concurrent test cannot inherit the master and keep it open after it is closed here.
        let open = |path: &std::ffi::CStr| {
            // SAFETY: a valid NUL-terminated path.
            let fd = unsafe { libc::open(path.as_ptr(), libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
            assert!(fd >= 0, "open {path:?}: {}", std::io::Error::last_os_error());
            // SAFETY: a fresh descriptor, owned from here on.
            unsafe { OwnedFd::from_raw_fd(fd) }
        };
        let master = open(c"/dev/ptmx");
        let mut name = [0 as libc::c_char; 128];
        // SAFETY: a valid descriptor, and a buffer of the given length.
        let ready = unsafe {
            libc::grantpt(master.as_raw_fd()) == 0
                && libc::unlockpt(master.as_raw_fd()) == 0
                && libc::ptsname_r(master.as_raw_fd(), name.as_mut_ptr(), name.len()) == 0
        };
        assert!(ready, "pty setup: {}", std::io::Error::last_os_error());
        // SAFETY: `ptsname_r` succeeded, so `name` holds a NUL-terminated path.
        let slave = open(unsafe { std::ffi::CStr::from_ptr(name.as_ptr()) });
        assert!(!fds_hung_up(&[slave.as_raw_fd()]), "a live terminal was reported as hung up");
        drop(master);
        // A child forked by a concurrent test holds a copy of the master until it execs, so
        // the hang-up can trail the close by a moment.
        let deadline = Instant::now() + Duration::from_secs(2);
        while !fds_hung_up(&[slave.as_raw_fd()]) {
            assert!(Instant::now() < deadline, "closing the master did not hang up the slave");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn panic_hook_records_sanitized_truncated_background_panic_and_app_tick_drains_it() {
        // Restore the previous panic hook safely (never calling `set_hook` while unwinding).
        type PanicHook = Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Sync + Send + 'static>;
        struct HookGuard(Option<PanicHook>);
        impl HookGuard {
            fn restore(&mut self) {
                if let Some(prev) = self.0.take() {
                    std::panic::set_hook(prev);
                }
            }
        }
        impl Drop for HookGuard {
            fn drop(&mut self) {
                if !std::thread::panicking() {
                    self.restore();
                }
            }
        }
        let mut restore = HookGuard(Some(std::panic::take_hook()));
        BACKGROUND_PANIC.lock().unwrap_or_else(|e| e.into_inner()).take();
        install_panic_hook();

        // 1. Background thread panic with ANSI escapes and >2000 bytes is sanitized, truncated, and stored.
        let long_msg = format!("\x1b[31msecret\x1b[0m {}", "x".repeat(2500));
        let res =
            std::thread::Builder::new().name("bg-worker".into()).spawn(move || panic!("{long_msg}")).unwrap().join();

        // 2. A second background panic does not overwrite the first recorded message.
        let _ = std::thread::Builder::new().name("bg-second".into()).spawn(|| panic!("second panic")).unwrap().join();

        // Restore the default panic hook immediately before running assertions.
        restore.restore();
        assert!(res.is_err());

        let stored = BACKGROUND_PANIC.lock().unwrap_or_else(|e| e.into_inner()).clone().expect("panic recorded");
        assert!(stored.starts_with("bg-worker: "), "got: {stored}");
        assert!(!stored.contains('\x1b'), "ESC must be sanitized: {stored}");
        assert!(stored.contains("^["), "expected caret-sanitized ESC marker: {stored}");
        assert!(stored.ends_with('…'), "long panic must be truncated with ellipsis");
        assert!(stored.len() <= 2020, "unexpected length {}", stored.len());

        // 3. `App::tick()` drains `BACKGROUND_PANIC` into an Error toast.
        let ws = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        std::fs::create_dir(root.join(".git")).unwrap();
        std::fs::write(root.join("a.c"), "int a = 1;\n").unwrap();
        let target = crate::workspace::resolve_target(Some(root.join("a.c").to_str().unwrap()), &root).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut app = crate::tui::app::App::new(
            crate::tui::app::AppOptions {
                target,
                cfg: crate::config::Config::default(),
                config_path: None,
                config_error: None,
                editor: Some("true".into()),
                theme: Some("ansi".into()),
                ai_model: None,
                reindex: false,
                width: 80,
                data_dir: Some(data.path().to_path_buf()),
                no_lsp: true,
                trust_lsp: false,
            },
            tx,
        );
        app.tick();
        assert!(BACKGROUND_PANIC.lock().unwrap_or_else(|e| e.into_inner()).is_none(), "tick must drain panic slot");
        let toast = app.toast.as_ref().expect("tick must surface background panic as toast");
        assert_eq!(toast.level, crate::tui::app::Level::Error);
        assert!(toast.text.contains("internal error (please report): bg-worker:"), "toast: {}", toast.text);
        app.shutdown();

        // 4. SignalGuard install/drop and InputThread lifecycle do not hang.
        {
            let _sg = SignalGuard::install();
            assert!(!terminated());
            assert_eq!(termination_exit_code(), None);
        }
        let mut inp = InputThread::spawn(|_| true);
        let _ = inp.pause();
        inp.resume();
        inp.stop();
    }
}
