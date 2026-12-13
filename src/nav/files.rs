//! `gf` (open the include/import under the cursor) and `ga` (header <-> source toggle).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::model::LanguageId;

/// Maximum candidates returned by `resolve` / `counterparts`. Keeps both disk stats and
/// the disambiguation picker bounded even for ubiquitous names like `README.md`.
const MAX_CANDIDATES: usize = 200;

/// A file reference parsed from a source line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reference {
    /// C/C++/assembly include path.
    Include(String),
    /// Rust `mod name;`.
    RustMod(String),
    /// Rust `use` path segments (`crate`, `super`, `self`, or a crate name first).
    RustUse(Vec<String>),
    GoImport(String),
    JavaImport(String),
    PythonModule(String),
    JsModule(String),
    /// A token that looks like a relative path.
    Plain(String),
}

/// Parses the reference on `line`; `cursor_token` is the identifier/word under the cursor
/// for the plain-path fallback.
pub fn parse_reference(line: &str, lang: LanguageId, cursor_token: Option<&str>) -> Option<Reference> {
    let t = line.trim();
    if let Some(p) = quoted_after(t, &["#include", "# include", ".include", "%include", "#import"]) {
        return Some(Reference::Include(p));
    }
    match lang {
        LanguageId::Rust => {
            let body = strip_visibility(t);
            if let Some(name) = body.strip_prefix("mod ").and_then(|r| r.strip_suffix(';')) {
                return Some(Reference::RustMod(name.trim().to_string()));
            }
            if let Some(rest) = body.strip_prefix("use ") {
                let path = rest.split(['{', ';']).next().unwrap_or("").split(" as ").next().unwrap_or("");
                let segs: Vec<String> =
                    path.split("::").map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
                if !segs.is_empty() {
                    return Some(Reference::RustUse(segs));
                }
            }
        }
        LanguageId::Go => {
            if let Some(p) = first_quoted(t, '"') {
                let t2 = t.trim_start_matches("import").trim();
                if t2.starts_with('"') || t2.split_whitespace().nth(1).is_some_and(|w| w.starts_with('"')) {
                    return Some(Reference::GoImport(p));
                }
            }
        }
        LanguageId::Java => {
            if let Some(rest) = t.strip_prefix("import ") {
                let rest = rest.trim_start_matches("static ").trim_end_matches(';').trim();
                return Some(Reference::JavaImport(rest.to_string()));
            }
        }
        LanguageId::Python => {
            if let Some(rest) = t.strip_prefix("from ") {
                let module = rest.split_whitespace().next().unwrap_or("");
                return Some(Reference::PythonModule(module.to_string()));
            }
            if let Some(rest) = t.strip_prefix("import ") {
                let module = rest.split([',', ' ']).next().unwrap_or("");
                return Some(Reference::PythonModule(module.to_string()));
            }
        }
        LanguageId::JavaScript | LanguageId::TypeScript | LanguageId::Tsx
            if t.contains("from ") || t.contains("require(") || t.contains("import(") || t.starts_with("import ") =>
        {
            let q = t.rfind(['\'', '"']).and_then(|end| {
                let quote = t.as_bytes()[end] as char;
                let start = t[..end].rfind(quote)?;
                Some(t[start + 1..end].to_string())
            });
            if let Some(spec) = q.filter(|s| !s.is_empty()) {
                return Some(Reference::JsModule(spec));
            }
        }
        _ => {}
    }
    let tok = cursor_token?;
    (tok.contains('/') || tok.contains('.')).then(|| Reference::Plain(tok.to_string()))
}

fn strip_visibility(t: &str) -> &str {
    let Some(rest) = t.strip_prefix("pub") else { return t };
    let rest = rest.trim_start();
    if rest.starts_with('(') {
        return rest.find(')').map(|i| rest[i + 1..].trim_start()).unwrap_or(rest);
    }
    rest
}

fn quoted_after(t: &str, prefixes: &[&str]) -> Option<String> {
    let rest = prefixes.iter().find_map(|p| t.strip_prefix(p))?.trim_start();
    let (open, close) = match rest.chars().next()? {
        '"' => ('"', '"'),
        '<' => ('<', '>'),
        _ => return None,
    };
    let inner = rest.strip_prefix(open)?;
    let end = inner.find(close)?;
    Some(inner[..end].to_string())
}

fn first_quoted(t: &str, q: char) -> Option<String> {
    let start = t.find(q)? + 1;
    let end = t[start..].find(q)? + start;
    Some(t[start..end].to_string())
}

/// Resolves a reference to candidate files (best first). `files` are workspace-relative paths.
pub fn resolve(r: &Reference, current: &Path, root: &Path, files: &[Arc<str>]) -> Vec<PathBuf> {
    let dir = current.parent().unwrap_or(root);
    let mut out: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut add = |p: PathBuf| -> bool {
        if out.len() >= MAX_CANDIDATES {
            return false;
        }
        if !seen.contains(&p) && p.is_file() {
            seen.insert(p.clone());
            out.push(p);
        }
        out.len() < MAX_CANDIDATES
    };
    match r {
        Reference::Include(p) | Reference::Plain(p) => {
            add(dir.join(p));
            add(root.join(p));
            add(root.join("include").join(p));
            for rel in by_similarity(suffix_matches(files, p), current, root) {
                if !add(root.join(rel.as_ref())) {
                    break;
                }
            }
        }
        Reference::RustMod(name) => {
            let base = rust_module_dir(current);
            add(base.join(format!("{name}.rs")));
            add(base.join(name).join("mod.rs"));
        }
        Reference::RustUse(segs) => {
            let (base, rest): (PathBuf, &[String]) = match segs[0].as_str() {
                "crate" => (crate_src(current, root), &segs[1..]),
                "self" => (rust_module_dir(current), &segs[1..]),
                "super" => {
                    let mut b = rust_module_dir(current);
                    let mut rest = &segs[..];
                    while rest.first().map(String::as_str) == Some("super") {
                        b = b.parent().map(Path::to_path_buf).unwrap_or(b);
                        rest = &rest[1..];
                    }
                    (b, rest)
                }
                _ => (crate_src(current, root), &segs[..]),
            };
            for k in (1..=rest.len()).rev() {
                let p: PathBuf = rest[..k].iter().collect();
                add(base.join(&p).with_extension("rs"));
                add(base.join(&p).join("mod.rs"));
            }
        }
        Reference::GoImport(path) => {
            let mut matches: Vec<&Arc<str>> = files
                .iter()
                .filter(|f| f.ends_with(".go"))
                .filter(|f| {
                    let Some((d, _)) = f.rsplit_once('/') else { return false };
                    !d.is_empty() && (path == d || path.strip_suffix(d).is_some_and(|pre| pre.ends_with('/')))
                })
                .collect();
            matches.sort_unstable_by_key(|f| (f.ends_with("_test.go"), f.len()));
            for rel in matches {
                if !add(root.join(rel.as_ref())) {
                    break;
                }
            }
        }
        Reference::JavaImport(path) => {
            let p = path.trim_end_matches(".*").replace('.', "/");
            let target = if path.ends_with(".*") { format!("{p}/") } else { format!("{p}.java") };
            for rel in by_similarity(suffix_matches(files, &target), current, root) {
                if !add(root.join(rel.as_ref())) {
                    break;
                }
            }
        }
        Reference::PythonModule(m) => {
            let dots = m.chars().take_while(|&c| c == '.').count();
            let name = m[dots..].replace('.', "/");
            if dots > 0 {
                let mut base = dir.to_path_buf();
                for _ in 1..dots {
                    base = base.parent().map(Path::to_path_buf).unwrap_or(base);
                }
                add(base.join(format!("{name}.py")));
                add(base.join(&name).join("__init__.py"));
            } else {
                for target in [format!("{name}.py"), format!("{name}/__init__.py")] {
                    for rel in by_similarity(suffix_matches(files, &target), current, root) {
                        if !add(root.join(rel.as_ref())) {
                            break;
                        }
                    }
                }
            }
        }
        Reference::JsModule(spec) => {
            if spec.starts_with('.') {
                let base = dir.join(spec);
                const EXTS: [&str; 7] = ["ts", "tsx", "d.ts", "js", "jsx", "mjs", "cjs"];
                add(base.clone());
                for ext in EXTS {
                    add(PathBuf::from(format!("{}.{ext}", base.display())));
                }
                for ext in EXTS {
                    add(base.join(format!("index.{ext}")));
                }
            }
        }
    }
    out
}

/// Workspace files whose path ends with `/suffix` (or equals it). A suffix ending in `/`
/// matches every file in that directory.
fn suffix_matches<'a>(files: &'a [Arc<str>], suffix: &str) -> Vec<&'a Arc<str>> {
    let suffix = suffix.trim_start_matches("./");
    if suffix.is_empty() {
        return Vec::new();
    }
    let dir_mode = suffix.ends_with('/');
    let trimmed = suffix.trim_end_matches('/');
    let slash = format!("/{trimmed}");
    files
        .iter()
        .filter(|f| {
            if dir_mode {
                let Some((parent, _)) = f.rsplit_once('/') else { return false };
                parent == trimmed || parent.ends_with(&slash)
            } else {
                f.as_ref() == suffix || f.ends_with(&slash)
            }
        })
        .collect()
}

/// Orders workspace-relative paths by shared leading directories with `current`, then length.
fn by_similarity<'a>(v: Vec<&'a Arc<str>>, current: &Path, root: &Path) -> Vec<&'a Arc<str>> {
    let cur = current.strip_prefix(root).unwrap_or(current).to_string_lossy();
    let cur_parts: Vec<&str> = cur.split('/').collect();
    let shared = |p: &str| cur_parts.iter().zip(p.split('/')).take_while(|&(a, b)| *a == b).count();
    let mut keyed: Vec<(usize, &'a Arc<str>)> = v.into_iter().map(|p| (shared(p), p)).collect();
    keyed.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.len().cmp(&b.1.len())).then(a.1.cmp(b.1)));
    keyed.into_iter().map(|(_, p)| p).collect()
}

/// Directory holding child modules of the current Rust file.
fn rust_module_dir(current: &Path) -> PathBuf {
    let dir = current.parent().unwrap_or(Path::new("/")).to_path_buf();
    match current.file_name().and_then(|n| n.to_str()) {
        Some("mod.rs" | "lib.rs" | "main.rs") => dir,
        _ => dir.join(current.file_stem().unwrap_or_default()),
    }
}

/// `src/` of the crate containing `current` (nearest `Cargo.toml`).
fn crate_src(current: &Path, root: &Path) -> PathBuf {
    for dir in current.ancestors().skip(1) {
        if dir.join("Cargo.toml").is_file() {
            return dir.join("src");
        }
        if dir == root {
            break;
        }
    }
    root.join("src")
}

const HEADER_EXTS: [&str; 6] = ["h", "hpp", "hh", "hxx", "h++", "inl"];
const SOURCE_EXTS: [&str; 9] = ["c", "cc", "cpp", "cxx", "c++", "S", "s", "asm", "mm"];

/// Header <-> source counterparts of `current` (best first).
pub fn counterparts(current: &Path, root: &Path, files: &[Arc<str>]) -> Vec<PathBuf> {
    let (Some(stem), Some(ext)) =
        (current.file_stem().and_then(|s| s.to_str()), current.extension().and_then(|e| e.to_str()))
    else {
        return Vec::new();
    };
    let targets: &[&str] = if HEADER_EXTS.contains(&ext) {
        &SOURCE_EXTS
    } else if SOURCE_EXTS.contains(&ext) {
        &HEADER_EXTS
    } else {
        return Vec::new();
    };
    let dir = current.parent().unwrap_or(root);
    let mut out: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut add = |p: PathBuf| -> bool {
        if out.len() >= MAX_CANDIDATES {
            return false;
        }
        if p != current && !seen.contains(&p) && p.is_file() {
            seen.insert(p.clone());
            out.push(p);
        }
        out.len() < MAX_CANDIDATES
    };
    let dir_str = dir.to_string_lossy().into_owned();
    let mut dirs = vec![dir.to_path_buf()];
    for (a, b) in [("/include/", "/src/"), ("/src/", "/include/"), ("/inc/", "/src/"), ("/src/", "/inc/")] {
        let probe = format!("{dir_str}/");
        if probe.contains(a) {
            dirs.push(PathBuf::from(probe.replacen(a, b, 1).trim_end_matches('/')));
        }
    }
    for d in &dirs {
        for t in targets {
            add(d.join(format!("{stem}.{t}")));
        }
    }
    let mut named: Vec<&Arc<str>> = files
        .iter()
        .filter(|f| {
            let p = Path::new(f.as_ref());
            p.file_stem().and_then(|s| s.to_str()) == Some(stem)
                && p.extension().and_then(|e| e.to_str()).is_some_and(|e| targets.contains(&e))
        })
        .collect();
    named = by_similarity(named, current, root);
    for rel in named {
        if !add(root.join(rel.as_ref())) {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(list: &[&str]) -> Vec<Arc<str>> {
        list.iter().map(|s| Arc::from(*s)).collect()
    }

    #[test]
    fn parses_references() {
        let c = LanguageId::C;
        assert_eq!(
            parse_reference("#include <linux/sched.h>", c, None),
            Some(Reference::Include("linux/sched.h".into()))
        );
        assert_eq!(parse_reference("  # include \"foo.h\"", c, None), Some(Reference::Include("foo.h".into())));
        assert_eq!(
            parse_reference(".include \"macros.inc\"", LanguageId::Assembly, None),
            Some(Reference::Include("macros.inc".into()))
        );
        assert_eq!(
            parse_reference("pub(crate) mod store;", LanguageId::Rust, None),
            Some(Reference::RustMod("store".into()))
        );
        assert_eq!(
            parse_reference("use crate::index::{store, arena};", LanguageId::Rust, None),
            Some(Reference::RustUse(vec!["crate".into(), "index".into()]))
        );
        assert_eq!(
            parse_reference("import \"github.com/a/b/pkg\"", LanguageId::Go, None),
            Some(Reference::GoImport("github.com/a/b/pkg".into()))
        );
        assert_eq!(
            parse_reference("\tlog \"github.com/a/log\"", LanguageId::Go, None),
            Some(Reference::GoImport("github.com/a/log".into()))
        );
        assert_eq!(
            parse_reference("import java.util.List;", LanguageId::Java, None),
            Some(Reference::JavaImport("java.util.List".into()))
        );
        assert_eq!(
            parse_reference("from .utils import x", LanguageId::Python, None),
            Some(Reference::PythonModule(".utils".into()))
        );
        assert_eq!(
            parse_reference("import { a } from './lib/a';", LanguageId::TypeScript, None),
            Some(Reference::JsModule("./lib/a".into()))
        );
        assert_eq!(parse_reference("x = 1", c, Some("docs/a.md")), Some(Reference::Plain("docs/a.md".into())));
    }

    #[test]
    fn resolves_includes_and_counterparts() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for f in ["src/net/sock.c", "include/net/sock.h", "src/util/sock.h", "arch/x/entry.S", "arch/x/entry.h"] {
            let p = root.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, "").unwrap();
        }
        let list =
            files(&["src/net/sock.c", "include/net/sock.h", "src/util/sock.h", "arch/x/entry.S", "arch/x/entry.h"]);
        let cur = root.join("src/net/sock.c");
        let got = resolve(&Reference::Include("net/sock.h".into()), &cur, &root, &list);
        assert_eq!(got.first(), Some(&root.join("include/net/sock.h")));

        let cp = counterparts(&cur, &root, &list);
        assert_eq!(cp.first(), Some(&root.join("include/net/sock.h")));
        let cp = counterparts(&root.join("arch/x/entry.h"), &root, &list);
        assert_eq!(cp, vec![root.join("arch/x/entry.S")]);
    }

    #[test]
    fn resolves_rust_modules() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for f in
            ["Cargo.toml", "src/lib.rs", "src/index/mod.rs", "src/index/store.rs", "src/nav.rs", "src/nav/buffer.rs"]
        {
            let p = root.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, "").unwrap();
        }
        let lib = root.join("src/lib.rs");
        assert_eq!(resolve(&Reference::RustMod("index".into()), &lib, &root, &[]), vec![root.join("src/index/mod.rs")]);
        let nav = root.join("src/nav.rs");
        assert_eq!(
            resolve(&Reference::RustMod("buffer".into()), &nav, &root, &[]),
            vec![root.join("src/nav/buffer.rs")]
        );
        let segs = vec!["crate".to_string(), "index".to_string(), "store".to_string(), "Store".to_string()];
        let got = resolve(&Reference::RustUse(segs), &nav, &root, &[]);
        assert_eq!(got.first(), Some(&root.join("src/index/store.rs")));
    }

    #[test]
    fn many_same_named_files_resolve_quickly() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let mut list = Vec::with_capacity(6000);
        for i in 0..6000 {
            let rel = format!("pkg{:02}/mod{i}/util.h", i % 50);
            let p = root.join(&rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, "").unwrap();
            list.push(Arc::from(rel.as_str()));
        }
        let cur = root.join("pkg00/mod0/util.c");
        let t = std::time::Instant::now();
        let got = resolve(&Reference::Include("util.h".into()), &cur, &root, &list);
        let gf = t.elapsed();
        assert_eq!(got.first(), Some(&root.join("pkg00/mod0/util.h")));
        assert!(got.len() <= MAX_CANDIDATES);
        let t = std::time::Instant::now();
        let cp = counterparts(&cur, &root, &list);
        let ga = t.elapsed();
        assert_eq!(cp.first(), Some(&root.join("pkg00/mod0/util.h")));
        assert!(
            gf < std::time::Duration::from_millis(500) && ga < std::time::Duration::from_millis(500),
            "gf took {gf:?}, ga took {ga:?} with 6000 same-named files"
        );
    }
}
