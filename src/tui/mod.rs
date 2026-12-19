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
        if let Some(req) = app.editor_request.take() {
            run_editor(&mut term, &input, &mut app, &req)?;
        }
        if let Some(on) = app.mouse_request.take()
            && let Err(e) = terminal::set_mouse(on)
        {
            app.toast(app::Level::Error, format!("could not change mouse mode: {e}"));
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

/// Hands the terminal to an external editor and takes it back afterwards.
fn run_editor(term: &mut Term, input: &InputThread, app: &mut App, req: &EditorRequest) -> Result<()> {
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
        return Ok(());
    }
    if !input.pause() {
        app.toast(app::Level::Error, "could not pause input; editor not started".into());
        return Ok(());
    }
    terminal::leave_tui();
    let mut cmd = req.cmd.to_command();
    let status = terminal::run_foreground_command(&mut cmd);
    if terminal::terminated() || terminal::tty_hung_up() {
        return Ok(());
    }
    terminal::enter_tui(app.mouse)?;
    terminal::drain_pending_events();
    terminal::clear_screen()?;
    *term = terminal::new_terminal()?;
    input.resume();
    app.after_editor(req, status);
    Ok(())
}
