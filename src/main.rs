use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;

use srcscope::config;
use srcscope::tui::{self, app::AppOptions};
use srcscope::workspace;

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
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let cwd = match std::env::current_dir() {
        Ok(d) => d,
        Err(e) => {
            let _ = writeln!(std::io::stderr(), "srcscope: cannot read the current directory: {e}");
            return ExitCode::FAILURE;
        }
    };
    let target = match workspace::resolve_target(cli.target.as_deref(), &cwd) {
        Ok(t) => t,
        Err(e) => {
            let _ = writeln!(std::io::stderr(), "srcscope: {e:#}");
            return ExitCode::FAILURE;
        }
    };
    let (cfg, config_error) = config::load(cli.config.as_deref());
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
    match tui::run(opts) {
        Ok(()) => match tui::terminal::termination_exit_code() {
            Some(code) => ExitCode::from(code),
            None => ExitCode::SUCCESS,
        },
        Err(e) => {
            let _ = writeln!(std::io::stderr(), "srcscope: {e:#}");
            ExitCode::FAILURE
        }
    }
}
