//! Workspace root discovery and command-line target parsing.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

/// What the user asked to open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub root: PathBuf,
    pub file: Option<PathBuf>,
    /// 1-based line and column, as typed on the command line.
    pub line: Option<usize>,
    pub col: Option<usize>,
}

const VCS_MARKERS: [&str; 5] = [".srcscopeignore", ".git", ".hg", ".jj", ".svn"];
const BUILD_MARKERS: [&str; 7] =
    ["Cargo.toml", "go.mod", "compile_commands.json", "package.json", "pom.xml", "build.gradle", "Makefile"];

/// Resolves the CLI argument (`DIR`, `FILE`, or `FILE:LINE[:COL]`) relative to `cwd`.
pub fn resolve_target(arg: Option<&str>, cwd: &Path) -> Result<Target> {
    let Some(arg) = arg else {
        return Ok(Target { root: discover_root(cwd), file: None, line: None, col: None });
    };
    let (path, line, col) = split_position(arg, cwd);
    let abs = absolutize(&path, cwd);
    let meta = std::fs::metadata(&abs).with_context(|| format!("cannot open {arg}"))?;
    let abs = abs.canonicalize().unwrap_or(abs);
    if meta.is_dir() {
        if line.is_some() {
            bail!("{arg}: a line number needs a file, not a directory");
        }
        return Ok(Target { root: abs, file: None, line: None, col: None });
    }
    if !meta.is_file() {
        bail!("{arg}: not a regular file or directory");
    }
    let parent = abs.parent().unwrap_or(Path::new("/")).to_path_buf();
    Ok(Target { root: discover_root(&parent), file: Some(abs), line, col })
}

/// Splits a trailing `:LINE[:COL]` unless the whole argument names an existing path.
fn split_position(arg: &str, cwd: &Path) -> (PathBuf, Option<usize>, Option<usize>) {
    if absolutize(Path::new(arg), cwd).exists() {
        return (PathBuf::from(arg), None, None);
    }
    let parts: Vec<&str> = arg.rsplitn(3, ':').collect();
    let num = |s: &str| s.parse::<usize>().ok().filter(|&n| n > 0);
    match parts.as_slice() {
        [c, l, p] if num(c).is_some() && num(l).is_some() && !p.is_empty() => (PathBuf::from(p), num(l), num(c)),
        [l, rest @ ..] if num(l).is_some() && !rest.is_empty() => {
            let path = arg[..arg.len() - l.len() - 1].to_string();
            (PathBuf::from(path), num(l), None)
        }
        _ => (PathBuf::from(arg), None, None),
    }
}

fn absolutize(p: &Path, cwd: &Path) -> PathBuf {
    if p.is_absolute() { p.to_path_buf() } else { cwd.join(p) }
}

/// Finds the project root above `start`: nearest VCS marker, else nearest build marker,
/// else `start`. Never returns the home directory or `/` (indexing those is never intended).
pub fn discover_root(start: &Path) -> PathBuf {
    let home = crate::config::home_dir().and_then(|h| h.canonicalize().ok());
    discover_root_with_home(start, home.as_deref())
}

fn discover_root_with_home(start: &Path, home: Option<&Path>) -> PathBuf {
    let start = start.canonicalize().unwrap_or_else(|_| start.to_path_buf());
    let home = home.and_then(|h| h.canonicalize().ok());
    let forbidden = |p: &Path| p.parent().is_none() || home.as_deref() == Some(p);
    for markers in [&VCS_MARKERS[..], &BUILD_MARKERS[..]] {
        for dir in start.ancestors() {
            if forbidden(dir) {
                break;
            }
            if markers.iter().any(|m| dir.join(m).exists()) {
                return dir.to_path_buf();
            }
        }
    }
    start
}

/// Path relative to `root` for display and indexing, or the absolute path if outside.
pub fn rel_path(root: &Path, path: &Path) -> String {
    match path.strip_prefix(root) {
        Ok(rel) => rel.to_string_lossy().into_owned(),
        Err(_) => path.to_string_lossy().into_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_file_line_col() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.c"), "int main(){}\n").unwrap();
        std::fs::write(root.join("odd:name.c"), "x\n").unwrap();

        let t = resolve_target(Some("src/main.c:12:5"), &root).unwrap();
        assert_eq!(t.root, root);
        assert_eq!(t.file.as_deref(), Some(root.join("src/main.c").as_path()));
        assert_eq!((t.line, t.col), (Some(12), Some(5)));

        let t = resolve_target(Some("src/main.c:7"), &root).unwrap();
        assert_eq!((t.line, t.col), (Some(7), None));

        let t = resolve_target(Some("odd:name.c"), &root).unwrap();
        assert!(t.file.unwrap().ends_with("odd:name.c"));

        let t = resolve_target(Some("src"), &root).unwrap();
        assert_eq!(t.root, root.join("src"));
        assert!(resolve_target(Some("missing.c"), &root).is_err());
    }

    #[test]
    fn root_discovery_prefers_vcs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("crate/src")).unwrap();
        std::fs::write(root.join("crate/Cargo.toml"), "").unwrap();
        assert_eq!(discover_root(&root.join("crate/src")), root);
        assert_eq!(rel_path(&root, &root.join("crate/src/lib.rs")), "crate/src/lib.rs");
        assert_eq!(rel_path(&root, Path::new("/outside/file.rs")), "/outside/file.rs");
    }

    #[test]
    fn root_discovery_skips_home_and_fs_root_and_uses_build_markers_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        // Place both VCS and build markers directly in fake `$HOME`.
        std::fs::create_dir(home.join(".git")).unwrap();
        std::fs::write(home.join("Cargo.toml"), "").unwrap();

        let bare = home.join("scratch/sub");
        std::fs::create_dir_all(&bare).unwrap();
        assert_eq!(
            discover_root_with_home(&bare, Some(&home)),
            bare,
            "must never walk up to $HOME even when $HOME has .git"
        );

        // BUILD_MARKERS-only fallback when no VCS marker exists below $HOME.
        let pkg = home.join("pkg");
        let deep = pkg.join("src/deep");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(pkg.join("go.mod"), "module x\n").unwrap();
        assert_eq!(discover_root_with_home(&deep, Some(&home)), pkg);

        // Passing `/` itself stays at `/` without panicking or walking out of bounds.
        assert_eq!(discover_root_with_home(Path::new("/"), Some(&home)), PathBuf::from("/"));
    }

    #[test]
    fn resolve_target_handles_none_dir_with_line_zero_line_and_fifo() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/a.c"), "int x;\n").unwrap();

        let none_t = resolve_target(None, &root.join("sub")).unwrap();
        assert_eq!(none_t, Target { root: root.clone(), file: None, line: None, col: None });

        // Directory with `:LINE` must error.
        let err = resolve_target(Some("sub:10"), &root).unwrap_err();
        assert!(err.to_string().contains("not a directory"), "{err:#}");

        // `:0` is not a valid 1-based line, so it is treated as a literal filename (which doesn't exist).
        assert!(resolve_target(Some("sub/a.c:0"), &root).is_err());

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let fifo = root.join("pipe.c");
            let c_path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
            // SAFETY: valid NUL-terminated path.
            assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
            let err = resolve_target(Some("pipe.c"), &root).unwrap_err();
            assert!(err.to_string().contains("not a regular file or directory"), "{err:#}");
        }
    }
}
