//! Terminal user interface.

pub mod app;
pub mod keys;
pub mod markdown;
pub mod render;
mod render_ai;
mod render_graph;
pub mod scrollbar;
pub mod terminal;
pub mod theme;
pub mod view;

use std::sync::mpsc;

use anyhow::Result;

use crate::tui::app::{App, AppEvent, AppOptions, EditorRequest};
use crate::tui::terminal::{InputThread, Term};

/// Runs the interactive viewer until the user quits.
pub fn run(opts: AppOptions) -> Result<()> {
    terminal::install_panic_hook();
    let _signals = terminal::SignalGuard::install();
    terminal::enter_tui(opts.cfg.ui.mouse)?;
    let result = run_inner(opts);
    terminal::leave_tui();
    result
}

fn run_inner(opts: AppOptions) -> Result<()> {
    // `Terminal::clear` queries the cursor position, which can stall on terminals that
    // answer slowly; clearing directly and starting with fresh buffers avoids the query.
    terminal::clear_screen()?;
    let mut term = terminal::new_terminal()?;
    let (tx, rx) = mpsc::channel::<AppEvent>();
    let input_tx = tx.clone();
    let mut input = InputThread::spawn(move |ev| input_tx.send(AppEvent::Input(ev)).is_ok());
    let mut app = App::new(opts, tx);
    let mut mouse_hover_active = false;
    loop {
        if app.quit || terminal::terminated() || input.is_closed() || terminal::tty_hung_up() {
            break;
        }
        if app.dirty {
            app.dirty = false;
            if let Err(e) = term.draw(|f| render::draw(f, &mut app)) {
                if terminal::terminated() || terminal::tty_hung_up() {
                    break;
                }
                return Err(e.into());
            }
        }
        match rx.recv_timeout(app.poll_timeout()) {
            Ok(ev) => {
                app.handle_event(ev);
                // Drain a burst of queued events before redrawing.
                for _ in 0..512 {
                    match rx.try_recv() {
                        Ok(ev) => app.handle_event(ev),
                        Err(_) => break,
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        app.tick();
        let mut tui_reentered = false;
        if let Some(req) = app.editor_request.take() {
            tui_reentered = run_editor(&mut term, &input, &mut app, &req)?;
            if terminal::terminated() || terminal::tty_hung_up() {
                break;
            }
        }
        let mouse_req = app.mouse_request.take();
        let mouse_on = app.mouse;
        let want_hover = app.wants_mouse_hover();
        for (prefix, e) in
            sync_mouse_modes(&mut mouse_hover_active, tui_reentered, mouse_req, mouse_on, want_hover, |op| match op {
                MouseSyncOp::SetMouse(on) => terminal::set_mouse(on),
                MouseSyncOp::SetHover { mouse_on, hover_on } => terminal::set_mouse_hover(mouse_on, hover_on),
            })
        {
            app.toast(app::Level::Error, format!("{prefix}: {e}"));
        }
        if let Some(text) = app.clipboard_request.take() {
            let mut out = std::io::stdout();
            match crate::clipboard::copy(&text, &mut out, &terminal::terminated) {
                Ok(crate::clipboard::Method::Osc52 { truncated: true }) => {
                    app.toast(app::Level::Warn, "copied first 64 KiB via OSC 52 (terminal limit)".into())
                }
                Ok(_) => {}
                Err(e) => app.toast(app::Level::Error, format!("copy failed: {e}")),
            }
        }
        if app.quit || terminal::terminated() || input.is_closed() || terminal::tty_hung_up() {
            break;
        }
    }
    app.shutdown();
    input.stop();
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MouseSyncOp {
    SetMouse(bool),
    SetHover { mouse_on: bool, hover_on: bool },
}

/// Applies terminal mouse/hover mode transitions for one run-loop tick, updating
/// `mouse_hover_active` only when each operation succeeds or after the TUI was re-entered.
fn sync_mouse_modes<E>(
    mouse_hover_active: &mut bool,
    tui_reentered: bool,
    mouse_request: Option<bool>,
    mouse_on: bool,
    want_hover: bool,
    mut apply: impl FnMut(MouseSyncOp) -> std::result::Result<(), E>,
) -> Vec<(&'static str, E)> {
    let mut errors = Vec::new();
    if tui_reentered {
        *mouse_hover_active = false;
    }
    if let Some(on) = mouse_request {
        let op = if on && *mouse_hover_active {
            MouseSyncOp::SetHover { mouse_on: true, hover_on: false }
        } else {
            MouseSyncOp::SetMouse(on)
        };
        if let Err(e) = apply(op) {
            errors.push(("could not change mouse mode", e));
        } else {
            *mouse_hover_active = false;
        }
    }
    if want_hover != *mouse_hover_active {
        if let Err(e) = apply(MouseSyncOp::SetHover { mouse_on, hover_on: want_hover }) {
            errors.push(("could not update mouse hover mode", e));
        } else {
            *mouse_hover_active = want_hover;
        }
    }
    errors
}

/// Hands the terminal to an external editor and takes it back afterwards.
/// Returns `true` only when `leave_tui()`/`enter_tui()` ran (resetting terminal mouse modes).
fn run_editor(term: &mut Term, input: &InputThread, app: &mut App, req: &EditorRequest) -> Result<bool> {
    if req.cmd.detached {
        let spawned = req
            .cmd
            .to_command()
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        match spawned {
            Ok(mut child) => {
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
                app.toast(
                    app::Level::Info,
                    format!("opened in {} (reloads when this terminal regains focus)", req.cmd.program),
                );
            }
            Err(e) => app.toast(app::Level::Error, format!("could not run '{}': {e}", req.cmd.program)),
        }
        return Ok(false);
    }
    if !input.pause() {
        app.toast(app::Level::Error, "could not pause input; editor not started".into());
        return Ok(false);
    }
    terminal::leave_tui();
    let mut cmd = req.cmd.to_command();
    let status = terminal::run_foreground_command(&mut cmd);
    if terminal::terminated() || terminal::tty_hung_up() {
        return Ok(true);
    }
    terminal::enter_tui(app.mouse)?;
    terminal::drain_pending_events();
    terminal::clear_screen()?;
    *term = terminal::new_terminal()?;
    input.resume();
    app.after_editor(req, status);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detached_editor_or_failed_pause_still_disables_mouse_hover() {
        // Context menu opened -> hover enabled.
        let mut active = false;
        let mut ops = Vec::new();
        let errs = sync_mouse_modes(&mut active, false, None, true, true, |op| {
            ops.push(op);
            Ok::<(), &str>(())
        });
        assert!(errs.is_empty());
        assert!(active);
        assert_eq!(ops, vec![MouseSyncOp::SetHover { mouse_on: true, hover_on: true }]);

        // Detached editor or failed `input.pause()` dismissed menu (`want_hover == false`)
        // without re-entering the TUI (`tui_reentered == false`) -> must emit DisableMouseHover!
        ops.clear();
        let errs = sync_mouse_modes(&mut active, false, None, true, false, |op| {
            ops.push(op);
            Ok::<(), &str>(())
        });
        assert!(errs.is_empty());
        assert!(!active);
        assert_eq!(ops, vec![MouseSyncOp::SetHover { mouse_on: true, hover_on: false }]);
    }

    #[test]
    fn foreground_editor_reenter_resets_hover_without_redundant_disable() {
        let mut active = true;
        let mut ops = Vec::new();
        let errs = sync_mouse_modes(&mut active, true, None, true, false, |op| {
            ops.push(op);
            Ok::<(), &str>(())
        });
        assert!(errs.is_empty());
        assert!(!active);
        assert!(ops.is_empty(), "leave_tui/enter_tui already reset DEC 1003");
    }

    #[test]
    fn mouse_on_request_while_hover_active_clears_1003() {
        let mut active = true;
        let mut ops = Vec::new();
        let errs = sync_mouse_modes(&mut active, false, Some(true), true, false, |op| {
            ops.push(op);
            Ok::<(), &str>(())
        });
        assert!(errs.is_empty());
        assert!(!active);
        assert_eq!(ops, vec![MouseSyncOp::SetHover { mouse_on: true, hover_on: false }]);

        // `:mouse off` while hover active disables mouse capture cleanly without extra hover write.
        active = true;
        ops.clear();
        let errs = sync_mouse_modes(&mut active, false, Some(false), false, false, |op| {
            ops.push(op);
            Ok::<(), &str>(())
        });
        assert!(errs.is_empty());
        assert!(!active);
        assert_eq!(ops, vec![MouseSyncOp::SetMouse(false)]);
    }
}
