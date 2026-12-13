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
/// is not requested, so moving the mouse does not flood the input thread with events.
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
pub fn set_mouse(on: bool) -> std::io::Result<()> {
    if on { execute!(stdout(), EnableMouse) } else { execute!(stdout(), DisableMouseCapture) }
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

/// True once a termination signal has requested a graceful exit.
pub fn terminated() -> bool {
    TERMINATE_SIGNAL.load(Ordering::Relaxed) != 0
}

/// Conventional shell exit code (`128 + signal`) when terminated by a signal.
pub fn termination_exit_code() -> Option<u8> {
    let sig = TERMINATE_SIGNAL.load(Ordering::Relaxed);
    (sig > 0).then(|| 128u8.saturating_add(sig as u8))
}

#[cfg(unix)]
extern "C" fn on_terminate(sig: libc::c_int) {
    let _ = TERMINATE_SIGNAL.compare_exchange(0, sig, Ordering::Relaxed, Ordering::Relaxed);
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
        if mask == 0 {
            return false;
        }
        let mut pfds = [libc::pollfd { fd: -1, events: 0, revents: 0 }; 2];
        let mut n = 0usize;
        if (mask & 1) != 0 {
            pfds[n].fd = libc::STDIN_FILENO;
            n += 1;
        }
        if (mask & 2) != 0 {
            pfds[n].fd = libc::STDOUT_FILENO;
            n += 1;
        }
        // SAFETY: valid `pollfd` slice of length `n` with `timeout = 0` (non-blocking).
        let r = unsafe { libc::poll(pfds.as_mut_ptr(), n as libc::nfds_t, 0) };
        if r <= 0 {
            return false;
        }
        pfds[..n].iter().any(|p| (p.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0)
    }
    #[cfg(not(unix))]
    {
        false
    }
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
