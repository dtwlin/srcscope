//! `gf` (open the include/import under the cursor) and `ga` (header <-> source toggle).

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use crate::model::LanguageId;

/// Maximum candidates returned by `resolve` / `counterparts`. Keeps both disk stats and
/// the disambiguation picker bounded even for ubiquitous names like `README.md`.
const MAX_CANDIDATES: usize = 200;
/// Maximum unique import references resolved per file in [`resolve_imports_batch`].
const MAX_BATCH_IMPORTS: usize = 512;

/// A file reference parsed from a source line.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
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
        LanguageId::Bash => {
            let rest = t.strip_prefix("source ").or_else(|| t.strip_prefix(". "));
            if let Some(rest) = rest {
                let path = rest
                    .split_whitespace()
                    .find(|w| !w.starts_with('-'))
                    .map(|w| w.trim_matches(|c| c == '"' || c == '\'' || c == ';'))
                    .unwrap_or("");
                if !path.is_empty() && !path.contains('$') {
                    return Some(Reference::Include(path.to_string()));
                }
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
        let norm = normalize_lexical(&p);
        if !seen.contains(&norm) && norm.is_file() {
            seen.insert(norm.clone());
            out.push(norm);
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
            let Some(first) = segs.first().map(String::as_str) else { return Vec::new() };
            let (base, rest): (PathBuf, &[String]) = match first {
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

/// Resolves a batch of extracted imports for `current` into workspace-relative paths in at
/// most **one** `O(F)` pass over `files` (instead of `O(I × F)`), deduplicating identical
/// imports and resolving direct filesystem paths in `O(1)` without scanning `files`.
pub fn resolve_imports_batch(refs: &[Reference], current: &Path, root: &Path, files: &[Arc<str>]) -> HashSet<Arc<str>> {
    let mut unique: Vec<&Reference> = Vec::new();
    let mut seen_refs: HashSet<&Reference> = HashSet::new();
    for r in refs {
        if seen_refs.insert(r) {
            unique.push(r);
            if unique.len() >= MAX_BATCH_IMPORTS {
                break;
            }
        }
    }
    if unique.is_empty() {
        return HashSet::new();
    }

    let dir = current.parent().unwrap_or(root);
    let mut out: HashSet<Arc<str>> = HashSet::new();
    let mut cached_crate_src: Option<PathBuf> = None;
    let mut insert_direct = |hit: &Path| {
        let norm = normalize_lexical(hit);
        if let Ok(rel) = norm.strip_prefix(root) {
            let s = rel.to_string_lossy();
            if !s.is_empty() {
                out.insert(Arc::from(s.as_ref()));
            }
        }
    };

    // Buckets for Phase 2 single-pass O(F) resolution, indexed by basename for O(1) lookup.
    struct FileTarget {
        idx: usize,
        suffix: String,
        slash: String,
    }
    struct DirTarget {
        idx: usize,
        trimmed: String,
        slash: String,
    }
    let mut file_targets: HashMap<String, Vec<FileTarget>> = HashMap::new();
    let mut dir_targets: HashMap<String, Vec<DirTarget>> = HashMap::new();
    let mut go_targets: HashMap<String, Vec<(usize, String)>> = HashMap::new();
    let mut next_idx = 0usize;

    let mut add_file_suffix = |idx: usize, raw: &str| {
        let suffix = raw.trim_start_matches("./");
        if suffix.is_empty() || suffix.ends_with('/') {
            return;
        }
        let base = suffix.rsplit('/').next().unwrap_or(suffix).to_string();
        let slash = format!("/{suffix}");
        file_targets.entry(base).or_default().push(FileTarget { idx, suffix: suffix.to_string(), slash });
    };

    for r in unique {
        match r {
            Reference::Include(p) | Reference::Plain(p) => {
                let direct =
                    [dir.join(p), root.join(p), root.join("include").join(p)].into_iter().find(|cand| cand.is_file());
                if let Some(hit) = direct {
                    insert_direct(&hit);
                } else {
                    let idx = next_idx;
                    next_idx += 1;
                    add_file_suffix(idx, p);
                }
            }
            Reference::RustMod(name) => {
                let base = rust_module_dir(current);
                if let Some(hit) = [base.join(format!("{name}.rs")), base.join(name).join("mod.rs")]
                    .into_iter()
                    .find(|cand| cand.is_file())
                {
                    insert_direct(&hit);
                }
            }
            Reference::RustUse(segs) => {
                let Some(first) = segs.first().map(String::as_str) else { continue };
                let (base, rest): (PathBuf, &[String]) = match first {
                    "crate" => (cached_crate_src.get_or_insert_with(|| crate_src(current, root)).clone(), &segs[1..]),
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
                    _ => (cached_crate_src.get_or_insert_with(|| crate_src(current, root)).clone(), &segs[..]),
                };
                'rust_use: for k in (1..=rest.len()).rev() {
                    let p: PathBuf = rest[..k].iter().collect();
                    for cand in [base.join(&p).with_extension("rs"), base.join(&p).join("mod.rs")] {
                        if cand.is_file() {
                            insert_direct(&cand);
                            break 'rust_use;
                        }
                    }
                }
            }
            Reference::GoImport(path) => {
                let seg = path.rsplit('/').next().unwrap_or(path);
                if !seg.is_empty() {
                    let idx = next_idx;
                    next_idx += 1;
                    go_targets.entry(seg.to_string()).or_default().push((idx, path.clone()));
                }
            }
            Reference::JavaImport(path) => {
                let p = path.trim_end_matches(".*").replace('.', "/");
                let idx = next_idx;
                next_idx += 1;
                if path.ends_with(".*") {
                    let trimmed = p.trim_start_matches("./").trim_end_matches('/');
                    if !trimmed.is_empty() {
                        let base = trimmed.rsplit('/').next().unwrap_or(trimmed).to_string();
                        let slash = format!("/{trimmed}");
                        dir_targets.entry(base).or_default().push(DirTarget {
                            idx,
                            trimmed: trimmed.to_string(),
                            slash,
                        });
                    }
                } else {
                    add_file_suffix(idx, &format!("{p}.java"));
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
                    if let Some(hit) = [base.join(format!("{name}.py")), base.join(&name).join("__init__.py")]
                        .into_iter()
                        .find(|cand| cand.is_file())
                    {
                        insert_direct(&hit);
                    }
                } else if !name.is_empty() {
                    let idx_py = next_idx;
                    let idx_init = next_idx + 1;
                    next_idx += 2;
                    add_file_suffix(idx_py, &format!("{name}.py"));
                    add_file_suffix(idx_init, &format!("{name}/__init__.py"));
                }
            }
            Reference::JsModule(spec) => {
                if spec.starts_with('.') {
                    let base = dir.join(spec);
                    const EXTS: [&str; 7] = ["ts", "tsx", "d.ts", "js", "jsx", "mjs", "cjs"];
                    let hit = std::iter::once(base.clone())
                        .chain(EXTS.iter().map(|ext| PathBuf::from(format!("{}.{ext}", base.display()))))
                        .chain(EXTS.iter().map(|ext| base.join(format!("index.{ext}"))))
                        .find(|cand| cand.is_file());
                    if let Some(h) = hit {
                        insert_direct(&h);
                    }
                }
            }
        }
    }

    if next_idx == 0 || files.is_empty() {
        return out;
    }

    // Single O(F) pass over workspace files tracking only the single best match per target.
    let cur = current.strip_prefix(root).unwrap_or(current).to_string_lossy();
    let cur_parts: Vec<&str> = cur.split('/').collect();
    let shared = |p: &str| cur_parts.iter().zip(p.split('/')).take_while(|&(a, b)| *a == b).count();

    type SimWinner<'a> = ((usize, Reverse<usize>, Reverse<&'a str>), &'a Arc<str>);
    type GoWinner<'a> = ((bool, Reverse<usize>, Reverse<&'a str>), &'a Arc<str>);
    let mut best_sim: Vec<Option<SimWinner<'_>>> = vec![None; next_idx];
    let mut best_go: Vec<Option<GoWinner<'_>>> = vec![None; next_idx];

    for f in files {
        let f_str = f.as_ref();
        let (parent, basename) = f_str.rsplit_once('/').unwrap_or(("", f_str));
        if let Some(targets) = file_targets.get(basename) {
            let mut sh: Option<usize> = None;
            for t in targets {
                if f_str == t.suffix || f_str.ends_with(&t.slash) {
                    let s = *sh.get_or_insert_with(|| shared(f_str));
                    let key = (s, Reverse(f_str.len()), Reverse(f_str));
                    if best_sim[t.idx].as_ref().is_none_or(|(cur_k, _)| key > *cur_k) {
                        best_sim[t.idx] = Some((key, f));
                    }
                }
            }
        }
        if !parent.is_empty() && (!dir_targets.is_empty() || !go_targets.is_empty()) {
            let parent_base = parent.rsplit('/').next().unwrap_or(parent);
            if let Some(targets) = dir_targets.get(parent_base) {
                let mut sh: Option<usize> = None;
                for t in targets {
                    if parent == t.trimmed || parent.ends_with(&t.slash) {
                        let s = *sh.get_or_insert_with(|| shared(f_str));
                        let key = (s, Reverse(f_str.len()), Reverse(f_str));
                        if best_sim[t.idx].as_ref().is_none_or(|(cur_k, _)| key > *cur_k) {
                            best_sim[t.idx] = Some((key, f));
                        }
                    }
                }
            }
            if basename.ends_with(".go")
                && let Some(targets) = go_targets.get(parent_base)
            {
                for (idx, path) in targets {
                    if path == parent || path.strip_suffix(parent).is_some_and(|pre| pre.ends_with('/')) {
                        let key = (!f_str.ends_with("_test.go"), Reverse(f_str.len()), Reverse(f_str));
                        if best_go[*idx].as_ref().is_none_or(|(cur_k, _)| key > *cur_k) {
                            best_go[*idx] = Some((key, f));
                        }
                    }
                }
            }
        }
    }

    for winner in best_sim.into_iter().flatten().map(|(_, f)| f).chain(best_go.into_iter().flatten().map(|(_, f)| f)) {
        if root.join(winner.as_ref()).is_file() {
            out.insert(winner.clone());
        }
    }
    out
}

/// Pure lexical path normalizer collapsing `.` and `..` without touching the filesystem.
fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !out.has_root() {
                    out.push(c);
                }
            }
            other => out.push(other.as_os_str()),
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

    #[test]
    fn resolve_imports_batch_handles_many_imports_and_large_workspaces_in_linear_time() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for f in ["pkg/mod_a.py", "include/common.h", "src/main.c", "go/service/svc.go"] {
            let p = root.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, "").unwrap();
        }
        let mut list: Vec<Arc<str>> =
            (0..20_000).map(|i| Arc::from(format!("dir{:02}/file_{i}.py", i % 100))).collect();
        list.push(Arc::from("pkg/mod_a.py"));
        list.push(Arc::from("include/common.h"));
        list.push(Arc::from("go/service/svc.go"));

        // 16,384 Python imports (like `from pkg.mod_a import a0..a16383`) + distinct misses + C/Go.
        let mut refs: Vec<Reference> = (0..16_000).map(|_| Reference::PythonModule("pkg.mod_a".into())).collect();
        for i in 0..380 {
            refs.push(Reference::Include(format!("missing_{i}.h")));
        }
        refs.push(Reference::Include("common.h".into()));
        refs.push(Reference::GoImport("example.com/repo/go/service".into()));

        let t = std::time::Instant::now();
        let got = resolve_imports_batch(&refs, &root.join("src/main.c"), &root, &list);
        assert!(t.elapsed() < std::time::Duration::from_secs(1), "batch resolve took {:?}", t.elapsed());
        assert!(got.contains("pkg/mod_a.py"), "{got:?}");
        assert!(got.contains("include/common.h"), "{got:?}");
        assert!(got.contains("go/service/svc.go"), "{got:?}");
    }

    #[test]
    fn resolve_imports_batch_normalizes_dot_and_parent_segments_and_rejects_escape() {
        let outer = tempfile::tempdir().unwrap();
        let outer_root = outer.path().canonicalize().unwrap();
        let root = outer_root.join("repo");
        std::fs::write(outer_root.join("outside.ts"), "export const x = 1;\n").unwrap();
        for f in ["src/app.ts", "src/util.ts", "shared/api.ts", "src/local.h", "include/common.h"] {
            let p = root.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, "").unwrap();
        }
        let refs = vec![
            Reference::JsModule("./util".into()),
            Reference::JsModule("../shared/api".into()),
            Reference::JsModule("../../outside".into()),
            Reference::Include("./local.h".into()),
            Reference::Include("../include/common.h".into()),
        ];
        let got = resolve_imports_batch(&refs, &root.join("src/app.ts"), &root, &[]);
        assert!(got.contains("src/util.ts"), "normalized ./ JS import expected: {got:?}");
        assert!(got.contains("shared/api.ts"), "normalized ../ JS import expected: {got:?}");
        assert!(got.contains("src/local.h"), "normalized ./ include expected: {got:?}");
        assert!(got.contains("include/common.h"), "normalized ../ include expected: {got:?}");
        assert!(
            got.iter().all(|p| !p.contains("/./") && !p.contains("/../") && !p.contains("outside")),
            "no unnormalized or escaped paths allowed: {got:?}"
        );
    }

    #[test]
    fn parses_polyglot_references_for_bash_js_python_java_rust_and_go() {
        assert_eq!(
            parse_reference("source ./scripts/lib.sh", LanguageId::Bash, None),
            Some(Reference::Include("./scripts/lib.sh".into()))
        );
        assert_eq!(
            parse_reference(". -f \"helper/util.sh\";", LanguageId::Bash, None),
            Some(Reference::Include("helper/util.sh".into()))
        );
        assert_eq!(parse_reference("source \"$HOME/env.sh\"", LanguageId::Bash, None), None);
        assert_eq!(
            parse_reference("const m = require('./mod/a');", LanguageId::JavaScript, None),
            Some(Reference::JsModule("./mod/a".into()))
        );
        assert_eq!(
            parse_reference("const lazy = import(\"./views/Home\");", LanguageId::Tsx, None),
            Some(Reference::JsModule("./views/Home".into()))
        );
        assert_eq!(
            parse_reference("import './polyfill';", LanguageId::TypeScript, None),
            Some(Reference::JsModule("./polyfill".into()))
        );
        assert_eq!(
            parse_reference("import pkg.sub, other", LanguageId::Python, None),
            Some(Reference::PythonModule("pkg.sub".into()))
        );
        assert_eq!(
            parse_reference("import static com.example.Util.*;", LanguageId::Java, None),
            Some(Reference::JavaImport("com.example.Util.*".into()))
        );
        assert_eq!(
            parse_reference("pub use super::super::core as c;", LanguageId::Rust, None),
            Some(Reference::RustUse(vec!["super".into(), "super".into(), "core".into()]))
        );
        assert_eq!(parse_reference("plain_ident", LanguageId::C, Some("ident")), None);
    }

    #[test]
    fn resolves_polyglot_imports_in_single_and_batch_modes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let all = [
            "Cargo.toml",
            "src/lib.rs",
            "src/a/mod.rs",
            "src/a/b/c.rs",
            "src/a/sibling.rs",
            "src/a/b/sub.rs",
            "pkg/srv/main.go",
            "pkg/srv/main_test.go",
            "java/com/ex/App.java",
            "java/com/ex/util/Helper.java",
            "java/com/ex/util/Extra.java",
            "py/pkg/__init__.py",
            "py/pkg/sub/mod.py",
            "py/pkg/sub/peer.py",
            "py/pkg/top.py",
            "web/src/index.ts",
            "web/src/comp/index.tsx",
            "web/src/util.d.ts",
            "inc/foo.h",
            "src/foo.c",
        ];
        for f in all {
            let p = root.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, "").unwrap();
        }
        let list = files(&all);

        // Rust `self::`, `super::`, `super::super::`, and non-keyword crate-relative use.
        let c_rs = root.join("src/a/b/c.rs");
        assert_eq!(
            resolve(&Reference::RustUse(vec!["super".into(), "sub".into()]), &c_rs, &root, &list),
            vec![root.join("src/a/b/sub.rs")]
        );
        assert_eq!(
            resolve(&Reference::RustUse(vec!["super".into(), "super".into(), "sibling".into()]), &c_rs, &root, &list),
            vec![root.join("src/a/sibling.rs")]
        );
        let a_mod = root.join("src/a/mod.rs");
        assert_eq!(
            resolve(&Reference::RustUse(vec!["self".into(), "sibling".into(), "Item".into()]), &a_mod, &root, &list),
            vec![root.join("src/a/sibling.rs")]
        );
        assert_eq!(
            resolve(&Reference::RustUse(vec!["a".into(), "sibling".into()]), &c_rs, &root, &list).first(),
            Some(&root.join("src/a/sibling.rs"))
        );

        // Go prefers non-test file over `_test.go`.
        let go_got = resolve(&Reference::GoImport("example.com/x/pkg/srv".into()), &c_rs, &root, &list);
        assert_eq!(go_got, vec![root.join("pkg/srv/main.go"), root.join("pkg/srv/main_test.go")]);

        // Java single class and wildcard directory import.
        let java_app = root.join("java/com/ex/App.java");
        assert_eq!(
            resolve(&Reference::JavaImport("com.ex.util.Helper".into()), &java_app, &root, &list),
            vec![root.join("java/com/ex/util/Helper.java")]
        );
        let wildcard = resolve(&Reference::JavaImport("com.ex.util.*".into()), &java_app, &root, &list);
        assert_eq!(wildcard.len(), 2);
        assert!(wildcard.contains(&root.join("java/com/ex/util/Helper.java")));
        assert!(wildcard.contains(&root.join("java/com/ex/util/Extra.java")));

        // Python relative (`.peer`, `..top`) and absolute (`pkg` -> `__init__.py`).
        let py_mod = root.join("py/pkg/sub/mod.py");
        assert_eq!(
            resolve(&Reference::PythonModule(".peer".into()), &py_mod, &root, &list),
            vec![root.join("py/pkg/sub/peer.py")]
        );
        assert_eq!(
            resolve(&Reference::PythonModule("..top".into()), &py_mod, &root, &list),
            vec![root.join("py/pkg/top.py")]
        );
        assert_eq!(
            resolve(&Reference::PythonModule("pkg".into()), &py_mod, &root, &list),
            vec![root.join("py/pkg/__init__.py")]
        );

        // JS/TS relative extension and directory index resolution; bare specifier ignored.
        let web_idx = root.join("web/src/index.ts");
        assert_eq!(
            resolve(&Reference::JsModule("./comp".into()), &web_idx, &root, &list),
            vec![root.join("web/src/comp/index.tsx")]
        );
        assert_eq!(
            resolve(&Reference::JsModule("./util".into()), &web_idx, &root, &list),
            vec![root.join("web/src/util.d.ts")]
        );
        assert!(resolve(&Reference::JsModule("react".into()), &web_idx, &root, &list).is_empty());

        // Batch resolution covers Rust self/super, Java wildcard + class, Python relative, and MAX_BATCH_IMPORTS cap.
        let batch_rust = resolve_imports_batch(
            &[
                Reference::RustMod("sibling".into()),
                Reference::RustUse(vec!["self".into(), "sibling".into()]),
                Reference::RustUse(vec!["crate".into(), "a".into(), "b".into(), "sub".into()]),
                Reference::RustUse(vec!["a".into(), "sibling".into()]),
            ],
            &a_mod,
            &root,
            &list,
        );
        assert!(batch_rust.contains("src/a/sibling.rs"));
        assert!(batch_rust.contains("src/a/b/sub.rs"));

        let batch_super = resolve_imports_batch(
            &[Reference::RustUse(vec!["super".into(), "super".into(), "sibling".into()])],
            &c_rs,
            &root,
            &list,
        );
        assert!(batch_super.contains("src/a/sibling.rs"));

        let batch_java = resolve_imports_batch(
            &[
                Reference::JavaImport("com.ex.util.*".into()),
                Reference::JavaImport("com.ex.util.Helper".into()),
            ],
            &java_app,
            &root,
            &list,
        );
        assert!(batch_java.contains("java/com/ex/util/Helper.java") || batch_java.contains("java/com/ex/util/Extra.java"));

        let batch_py = resolve_imports_batch(
            &[Reference::PythonModule(".peer".into()), Reference::PythonModule("..top".into())],
            &py_mod,
            &root,
            &list,
        );
        assert!(batch_py.contains("py/pkg/sub/peer.py"));
        assert!(batch_py.contains("py/pkg/top.py"));

        // Over MAX_BATCH_IMPORTS unique references: only the first MAX_BATCH_IMPORTS are processed.
        let mut capped: Vec<Reference> =
            (0..MAX_BATCH_IMPORTS).map(|i| Reference::Include(format!("no_such_{i}.h"))).collect();
        capped.push(Reference::Include("foo.h".into()));
        let got_capped = resolve_imports_batch(&capped, &root.join("src/foo.c"), &root, &list);
        assert!(got_capped.is_empty(), "reference beyond MAX_BATCH_IMPORTS cap must not be processed: {got_capped:?}");

        // Counterparts maps `/inc/` <-> `/src/` and returns empty for non-C/C++ files.
        assert_eq!(counterparts(&root.join("src/foo.c"), &root, &list), vec![root.join("inc/foo.h")]);
        assert!(counterparts(&c_rs, &root, &list).is_empty());
        assert_eq!(normalize_lexical(Path::new("../a/./b/../c")), PathBuf::from("../a/c"));
    }
}
