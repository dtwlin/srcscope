use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;

use srcscope::tui::{self, app::AppOptions};
use srcscope::{config, logging, workspace};

/// Read-only, keyboard-driven terminal explorer for large codebases.
#[derive(Parser, Debug)]
#[command(name = "srcscope", version, about)]
struct Cli {
    /// Directory, file, or FILE:LINE[:COL] to open (default: current directory).
    target: Option<String>,

    /// Editor command used by Space E (overrides config, $VISUAL, and $EDITOR).
    #[arg(long, value_name = "CMD")]
    editor: Option<String>,

    /// Color theme: ansi, tokyonight, catppuccin-latte.
    #[arg(long, value_name = "NAME")]
    theme: Option<String>,

    /// Configuration file (default: $XDG_CONFIG_HOME/srcscope/config.toml).
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,

    /// Discard the cached index for this workspace and rebuild it.
    #[arg(long)]
    reindex: bool,

    /// Write a diagnostic log to PATH (level from $SRCSCOPE_LOG, default info).
    #[arg(long, value_name = "PATH")]
    log_file: Option<PathBuf>,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let mut notes: Vec<String> = Vec::new();
    match logging::init(cli.log_file.as_deref()) {
        Ok(Some(path)) => log::info!(
            "srcscope {} ({}/{}) logging to {}",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH,
            path.display()
        ),
        Ok(None) => {}
        Err(e) => notes.push(e),
    }
    let cwd = match std::env::current_dir() {
        Ok(d) => d,
        Err(e) => {
            log::error!("cannot read the current directory: {e}");
            let _ = writeln!(std::io::stderr(), "srcscope: cannot read the current directory: {e}");
            return ExitCode::FAILURE;
        }
    };
    let target = match workspace::resolve_target(cli.target.as_deref(), &cwd) {
        Ok(t) => t,
        Err(e) => {
            log::error!("{e:#}");
            let _ = writeln!(std::io::stderr(), "srcscope: {e:#}");
            return ExitCode::FAILURE;
        }
    };
    log::info!("workspace root {}", target.root.display());
    let (cfg, warnings) = config::load(cli.config.as_deref());
    notes.extend(warnings);
    // The first note is shown (and logged) as a status-bar toast; log the others here.
    for note in notes.iter().skip(1) {
        log::warn!("{note}");
    }
    let config_error = summarize(&notes);
    let width = crossterm::terminal::size().map(|(w, _)| w).unwrap_or(120);
    let opts = AppOptions {
        target,
        cfg,
        config_error,
        editor: cli.editor,
        theme: cli.theme,
        reindex: cli.reindex,
        width,
        data_dir: None,
    };
    let result = tui::run(opts);
    let code = match &result {
        Ok(()) => match tui::terminal::termination_exit_code() {
            Some(code) => {
                log::info!("exiting on a termination signal (status {code})");
                ExitCode::from(code)
            }
            None => ExitCode::SUCCESS,
        },
        Err(e) => {
            log::error!("fatal: {e:#}");
            let _ = writeln!(std::io::stderr(), "srcscope: {e:#}");
            ExitCode::FAILURE
        }
    };
    log::logger().flush();
    code
}

/// One status-bar line for startup problems: the first, plus how many more there are.
fn summarize(notes: &[String]) -> Option<String> {
    let first = notes.first()?;
    Some(match notes.len() {
        1 => first.clone(),
        n => format!("{first} (+{} more)", n - 1),
    })
}

#[cfg(test)]
mod tests {
    use super::summarize;

    #[test]
    fn startup_notes_are_summarized_on_one_line() {
        let notes = |n: usize| (1..=n).map(|i| format!("note {i}")).collect::<Vec<_>>();
        assert_eq!(summarize(&[]), None);
        assert_eq!(summarize(&notes(1)).as_deref(), Some("note 1"));
        assert_eq!(summarize(&notes(2)).as_deref(), Some("note 1 (+1 more)"));
        assert_eq!(summarize(&notes(4)).as_deref(), Some("note 1 (+3 more)"));
    }
}
