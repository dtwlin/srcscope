//! External editor launch at `file:line:col`, without a shell.

use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditorCommand {
    pub program: String,
    pub args: Vec<String>,
    /// GUI editors return immediately; the TUI stays up and reloads on focus.
    pub detached: bool,
}

impl EditorCommand {
    pub fn display(&self) -> String {
        let mut parts = vec![self.program.clone()];
        parts.extend(self.args.iter().cloned());
        shlex::try_join(parts.iter().map(String::as_str)).unwrap_or_else(|_| parts.join(" "))
    }

    pub fn to_command(&self) -> Command {
        let mut c = Command::new(&self.program);
        c.args(&self.args);
        c
    }
}

/// Picks the editor command line: CLI flag, config, `$VISUAL`, `$EDITOR`, then `vi`.
pub fn editor_line(cli: Option<&str>, config: Option<&str>) -> String {
    cli.map(str::to_string)
        .or_else(|| config.map(str::to_string))
        .or_else(|| std::env::var("VISUAL").ok().filter(|v| !v.trim().is_empty()))
        .or_else(|| std::env::var("EDITOR").ok().filter(|v| !v.trim().is_empty()))
        .unwrap_or_else(|| "vi".to_string())
}

/// Builds the invocation. `line` and `col` are 1-based. Paths always follow `--` (or are
/// absolute) so a file named `-c!cmd` or `+!cmd` is never parsed as an editor option.
pub fn build(
    editor_line: &str,
    path: &Path,
    line: usize,
    col: usize,
    force_detached: bool,
) -> Result<EditorCommand, String> {
    let mut words = shlex::split(editor_line).filter(|w| !w.is_empty()).ok_or("cannot parse editor command")?;
    if words.is_empty() {
        return Err("empty editor command".into());
    }
    let program = words.remove(0);
    let mut args = words;
    let abs: PathBuf =
        path.canonicalize().unwrap_or_else(|_| std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()));
    let p = abs.to_string_lossy().into_owned();
    let base = Path::new(&program).file_name().and_then(|n| n.to_str()).unwrap_or(&program).to_string();
    let has_wait = args.iter().any(|a| a == "--wait" || a == "-w");
    let mut detached = force_detached;
    match base.as_str() {
        "vim" | "nvim" | "gvim" | "mvim" => {
            args.push(format!("+call cursor({line},{col})"));
            args.push("--".into());
            args.push(p);
        }
        "vi" | "view" | "nvi" | "elvis" | "kak" => {
            args.push(format!("+{line}"));
            args.push("--".into());
            args.push(p);
        }
        "emacs" | "emacsclient" => {
            args.push(format!("+{line}:{col}"));
            args.push("--".into());
            args.push(p);
        }
        "nano" | "micro" | "pico" => {
            args.push(format!("+{line},{col}"));
            args.push("--".into());
            args.push(p);
        }
        "hx" | "helix" => {
            args.push("--".into());
            args.push(format!("{p}:{line}:{col}"));
        }
        "code" | "code-insiders" | "codium" | "cursor" | "subl" | "zed" => {
            if matches!(base.as_str(), "subl" | "zed") {
                args.push(format!("{p}:{line}:{col}"));
            } else {
                args.push("--goto".into());
                args.push(format!("{p}:{line}:{col}"));
            }
            detached = !has_wait;
        }
        _ => {
            args.push("--".into());
            args.push(p);
        }
    }
    Ok(EditorCommand { program, args, detached })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_per_editor_arguments() {
        let p = Path::new("/tmp/does-not-exist/a b.c");
        let v = build("nvim -u NONE", p, 12, 5, false).unwrap();
        assert_eq!(v.program, "nvim");
        assert_eq!(v.args, vec!["-u", "NONE", "+call cursor(12,5)", "--", "/tmp/does-not-exist/a b.c"]);
        assert!(!v.detached);
        assert_eq!(build("/usr/bin/vi", p, 3, 1, false).unwrap().args, vec!["+3", "--", "/tmp/does-not-exist/a b.c"]);
        assert_eq!(build("hx", p, 3, 2, false).unwrap().args, vec!["--", "/tmp/does-not-exist/a b.c:3:2"]);
        let code = build("code", p, 3, 2, false).unwrap();
        assert!(code.detached);
        assert!(!build("code --wait", p, 3, 2, false).unwrap().detached);
        assert_eq!(build("'my editor' --flag", p, 1, 1, false).unwrap().program, "my editor");
        assert!(build("", p, 1, 1, false).is_err());
        assert!(build("\"unterminated", p, 1, 1, false).is_err());
    }

    #[test]
    fn hostile_file_names_stay_operands() {
        for name in ["-c!id", "+!sh", "--help"] {
            let p = Path::new(name);
            let cmd = build("vim", p, 1, 1, false).unwrap();
            let dashdash = cmd.args.iter().position(|a| a == "--").unwrap();
            assert!(cmd.args[dashdash + 1].ends_with(name));
            assert_eq!(cmd.args.len(), dashdash + 2);
            // Editors that take `path:line:col` without `--` get an absolute path, which
            // cannot start with `-` or `+`, even for a file that does not exist.
            for editor in ["subl", "zed", "code"] {
                let last = build(editor, p, 1, 1, false).unwrap().args.pop().unwrap();
                assert!(last.starts_with('/'), "{editor}: {last}");
            }
        }
    }
}
