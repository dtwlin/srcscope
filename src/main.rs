use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Args, Parser, Subcommand};

use srcscope::tui::{self, app::AppOptions};
use srcscope::{config, eval, logging, workspace};

/// Read-only, keyboard-driven terminal explorer for large codebases.
#[derive(Parser, Debug)]
#[command(name = "srcscope", version, about, args_conflicts_with_subcommands = true)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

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

    /// Disable all language servers even for trusted workspaces.
    #[arg(long, conflicts_with = "trust_lsp")]
    no_lsp: bool,

    /// Trust this workspace for language servers for this session.
    #[arg(long, conflicts_with = "no_lsp")]
    trust_lsp: bool,

    /// Gemini model ID for this session (overrides $SRCSCOPE_AI_MODEL and config.toml).
    #[arg(long, value_name = "MODEL")]
    ai_model: Option<String>,

    /// Write a diagnostic log to PATH (level from $SRCSCOPE_LOG, default info).
    #[arg(long, value_name = "PATH")]
    log_file: Option<PathBuf>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Measure local index accuracy (`gd` / `gr`) against trusted language servers.
    Eval(EvalArgs),
}

#[derive(Args, Debug)]
struct EvalArgs {
    /// Workspace directory to evaluate (default: current directory).
    root: Option<PathBuf>,

    /// Evaluate only one language (rust, c, cpp, java, go, python, ts, tsx, js, bash).
    #[arg(long, value_name = "LANG")]
    lang: Option<String>,

    /// Maximum identifier sites sampled per language.
    #[arg(long, default_value_t = 200)]
    samples: usize,

    /// Maximum resolved sites compared for `gr` references per language.
    #[arg(long, default_value_t = 20)]
    refs_samples: usize,

    /// Deterministic sampling seed.
    #[arg(long, default_value_t = 1)]
    seed: u64,

    /// Trust this workspace for language servers for this eval run.
    #[arg(long)]
    trust_lsp: bool,

    /// Emit the full report as JSON instead of a text table.
    #[arg(long)]
    json: bool,

    /// Maximum time (ms) to wait for each language server to finish indexing.
    #[arg(long, default_value_t = 30_000, value_name = "MS")]
    lsp_timeout: u64,

    /// Configuration file (default: $XDG_CONFIG_HOME/srcscope/config.toml).
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,
}

fn main() -> ExitCode {
    // `ring` is chosen intentionally over `aws-lc-rs` to avoid CMake/Go/NASM build deps.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let cli = Cli::parse();
    if let Some(Command::Eval(args)) = cli.command {
        return run_eval_cli(args);
    }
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
        config_path: config::active_config_path(cli.config.as_deref()),
        config_error,
        editor: cli.editor,
        theme: cli.theme,
        ai_model: cli.ai_model,
        reindex: cli.reindex,
        width,
        data_dir: None,
        no_lsp: cli.no_lsp,
        trust_lsp: cli.trust_lsp,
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

fn run_eval_cli(args: EvalArgs) -> ExitCode {
    let _signals = tui::terminal::SignalGuard::install();
    let cwd = match std::env::current_dir() {
        Ok(d) => d,
        Err(e) => {
            let _ = writeln!(std::io::stderr(), "srcscope eval: cannot read current directory: {e}");
            return ExitCode::FAILURE;
        }
    };
    let root = args.root.unwrap_or(cwd);
    let lang = match &args.lang {
        Some(raw) => match eval::parse_lang_filter(raw) {
            Some(l) => Some(l),
            None => {
                let _ = writeln!(std::io::stderr(), "srcscope eval: unknown language '{raw}'");
                return ExitCode::FAILURE;
            }
        },
        None => None,
    };
    let (cfg, warnings) = config::load(args.config.as_deref());
    for w in warnings {
        let _ = writeln!(std::io::stderr(), "srcscope eval: warning: {w}");
    }
    let opts = eval::EvalOptions {
        root,
        lang,
        samples: args.samples,
        refs_samples: args.refs_samples,
        seed: args.seed,
        trust_lsp: args.trust_lsp,
        lsp_timeout: Duration::from_millis(args.lsp_timeout.clamp(500, 600_000)),
        cfg,
        data_dir: None,
    };
    match eval::run_eval(&opts) {
        Ok(report) => {
            if let Some(code) = tui::terminal::termination_exit_code() {
                return ExitCode::from(code);
            }
            if args.json {
                match serde_json::to_string_pretty(&report) {
                    Ok(s) => println!("{s}"),
                    Err(e) => {
                        let _ = writeln!(std::io::stderr(), "srcscope eval: serialize error: {e}");
                        return ExitCode::FAILURE;
                    }
                }
            } else {
                print!("{}", eval::format_report(&report));
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            if let Some(code) = tui::terminal::termination_exit_code() {
                return ExitCode::from(code);
            }
            let _ = writeln!(std::io::stderr(), "srcscope eval: {e:#}");
            ExitCode::FAILURE
        }
    }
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
    use super::{Cli, Command, summarize};
    use clap::Parser;

    #[test]
    fn startup_notes_are_summarized_on_one_line() {
        let notes = |n: usize| (1..=n).map(|i| format!("note {i}")).collect::<Vec<_>>();
        assert_eq!(summarize(&[]), None);
        assert_eq!(summarize(&notes(1)).as_deref(), Some("note 1"));
        assert_eq!(summarize(&notes(2)).as_deref(), Some("note 1 (+1 more)"));
        assert_eq!(summarize(&notes(4)).as_deref(), Some("note 1 (+3 more)"));
    }

    #[test]
    fn parses_lsp_flags_and_eval_subcommand() {
        let cli = Cli::try_parse_from(["srcscope", "src/main.rs:10", "--trust-lsp"]).unwrap();
        assert!(cli.command.is_none());
        assert_eq!(cli.target.as_deref(), Some("src/main.rs:10"));
        assert!(cli.trust_lsp && !cli.no_lsp);

        let cli = Cli::try_parse_from(["srcscope", "--no-lsp", "/tmp/repo"]).unwrap();
        assert!(cli.no_lsp && !cli.trust_lsp);

        let cli = Cli::try_parse_from([
            "srcscope",
            "eval",
            "/tmp/repo",
            "--lang",
            "rust",
            "--samples",
            "50",
            "--trust-lsp",
            "--json",
        ])
        .unwrap();
        match cli.command {
            Some(Command::Eval(e)) => {
                assert_eq!(e.lang.as_deref(), Some("rust"));
                assert_eq!(e.samples, 50);
                assert!(e.trust_lsp && e.json);
            }
            _ => panic!("expected eval subcommand"),
        }

        // `--no-lsp` and `--trust-lsp` conflict.
        assert!(Cli::try_parse_from(["srcscope", "--no-lsp", "--trust-lsp"]).is_err());

        // Top-level args conflict with the `eval` subcommand.
        assert!(Cli::try_parse_from(["srcscope", "--no-lsp", "eval", "/tmp/repo"]).is_err());

        // `eval` parses optional numeric/config flags.
        let cli = Cli::try_parse_from([
            "srcscope",
            "eval",
            "--refs-samples",
            "5",
            "--seed",
            "42",
            "--lsp-timeout",
            "100",
            "--config",
            "/tmp/cfg.toml",
        ])
        .unwrap();
        match cli.command {
            Some(Command::Eval(e)) => {
                assert_eq!(e.refs_samples, 5);
                assert_eq!(e.seed, 42);
                assert_eq!(e.lsp_timeout, 100);
                assert_eq!(e.config.as_deref(), Some(std::path::Path::new("/tmp/cfg.toml")));
            }
            _ => panic!("expected eval subcommand"),
        }
    }
}
