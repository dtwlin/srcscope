//! Local code intelligence: ranked definition lookup, hover text, and fallbacks.
//!
//! Everything here is name-based ("heuristic"). Every result carries that provenance so
//! the UI never presents a guess as exact.

use std::borrow::Cow;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::index::arena::{Arena, SymRef};
use crate::model::{LanguageId, SymbolKind, Visibility};
use crate::nav::buffer::SourceBuffer;

/// Lead over the runner-up required to jump without asking.
pub const JUMP_LEAD: i32 = 30;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Call,
    Type,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provenance {
    /// Verified by a trusted language server.
    Exact(&'static str),
    /// Name match in the workspace index, ranked.
    Heuristic,
    /// First occurrence of the name in the current file (locals and unindexed files).
    InFile,
    /// Assembly numeric local label (`1f` / `1b`).
    LocalLabel,
}

impl Provenance {
    pub fn label(self) -> Cow<'static, str> {
        match self {
            Provenance::Exact(server) => Cow::Owned(format!("Exact (LSP: {server})")),
            Provenance::Heuristic => Cow::Borrowed("Heuristic (name match)"),
            Provenance::InFile => Cow::Borrowed("Heuristic (first use in file)"),
            Provenance::LocalLabel => Cow::Borrowed("Local label"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub path: PathBuf,
    pub rel_path: Arc<str>,
    pub line: usize,
    pub col: usize,
    pub name: String,
    pub owner: Option<String>,
    pub kind: SymbolKind,
    pub visibility: Visibility,
    pub is_declaration: bool,
    pub lang: LanguageId,
    pub score: i32,
}

impl Candidate {
    pub fn display_name(&self) -> String {
        match &self.owner {
            Some(o) => format!("{o}::{}", self.name),
            None => self.name.clone(),
        }
    }
}

/// Where the lookup starts.
pub struct Site<'a> {
    pub name: &'a str,
    pub qualifier: Option<String>,
    pub role: Role,
    pub from_rel: &'a str,
    pub from_lang: LanguageId,
    /// Workspace-relative paths of files the current file includes/imports.
    pub imported: &'a HashSet<Arc<str>>,
    /// `gD`: prefer declarations over definitions.
    pub want_declaration: bool,
}

/// Languages whose symbols can refer to each other.
pub fn compatible(a: LanguageId, b: LanguageId) -> bool {
    use LanguageId::*;
    a == b
        || (a.is_native_family() && b.is_native_family())
        || (matches!(a, TypeScript | Tsx | JavaScript) && matches!(b, TypeScript | Tsx | JavaScript))
}

/// Ranked definition candidates, best first.
pub fn find_definitions(arena: &Arena, root: &Path, site: &Site) -> Vec<Candidate> {
    let mut names = vec![(site.name.to_string(), 0)];
    if site.from_lang.is_native_family() {
        match site.name.strip_prefix('_') {
            Some(bare) if !bare.is_empty() => names.push((bare.to_string(), -10)),
            _ => names.push((format!("_{}", site.name), -10)),
        }
    }
    let from_dir = Path::new(site.from_rel).parent().unwrap_or(Path::new(""));
    // Stems of imported files: `net/sock.c` implements the imported `net/sock.h`.
    let imported_stems: HashSet<&str> =
        site.imported.iter().filter_map(|p| Path::new(p.as_ref()).file_stem().and_then(|s| s.to_str())).collect();
    let mut out = Vec::new();
    let mut seen: HashSet<SymRef> = HashSet::new();
    for (name, alias_penalty) in &names {
        for (r, chunk, e) in arena.lookup(name) {
            if !seen.insert(r) {
                continue;
            }
            let Some(file) = arena.file(e.file_id) else { continue };
            if !compatible(site.from_lang, file.lang) {
                continue;
            }
            let rel = file.rel_path.clone();
            let owner = chunk.owner(e).map(str::to_string);
            let same_file = rel.as_ref() == site.from_rel;
            let mut score = *alias_penalty;
            let wanted_kind = e.is_declaration == site.want_declaration;
            // Locality bonuses apply only to the wanted kind: for `gd`, a prototype or
            // `extern` in the current file must not outrank the definition elsewhere.
            if same_file && wanted_kind {
                score += 100;
            }
            // The import bonus applies only to the wanted kind: including a header must not
            // make its prototype outrank the definition for `gd`.
            if site.imported.contains(&rel) && wanted_kind {
                score += 60;
            }
            if !e.is_declaration
                && file.lang.is_native_family()
                && !site.imported.contains(&rel)
                && Path::new(rel.as_ref())
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(|s| imported_stems.contains(s))
            {
                score += 40;
            }
            if let (Some(q), Some(o)) = (&site.qualifier, &owner)
                && q == o
            {
                score += 50;
            }
            let fits = match site.role {
                Role::Call => e.kind.is_callable(),
                Role::Type => e.kind.is_type(),
                Role::Other => false,
            };
            if fits {
                score += 40;
            }
            if wanted_kind && Path::new(rel.as_ref()).parent() == Some(from_dir) {
                score += 30;
            }
            if wanted_kind {
                score += 40;
            }
            // `static` C functions and local assembly labels are invisible to other files.
            if !same_file && file.lang.is_native_family() && e.visibility == Visibility::Private {
                score -= 80;
            }
            out.push(Candidate {
                path: root.join(rel.as_ref()),
                rel_path: rel,
                line: e.line as usize,
                col: e.col as usize,
                name: chunk.name(e).to_string(),
                owner,
                kind: e.kind,
                visibility: e.visibility,
                is_declaration: e.is_declaration,
                lang: file.lang,
                score,
            });
        }
    }
    out.sort_by(|a, b| b.score.cmp(&a.score).then(a.rel_path.cmp(&b.rel_path)).then(a.line.cmp(&b.line)));
    out
}

/// Whether to jump straight to the first candidate.
pub fn should_jump(cands: &[Candidate]) -> bool {
    match cands {
        [] => false,
        [_] => true,
        [a, b, ..] => a.score - b.score >= JUMP_LEAD,
    }
}

/// True when `path` is a C/C++ header file (`.h`, `.hpp`, `.hh`, `.hxx`, `.inl`, `.inc`).
pub fn is_c_header(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(ext.to_ascii_lowercase().as_str(), "h" | "hpp" | "hh" | "hxx" | "inl" | "inc")
}

/// Looks up non-declaration assembly definitions matching `name` (or its `_name` / bare alias).
pub fn find_asm_definitions(arena: &Arena, root: &Path, name: &str) -> Vec<Candidate> {
    let mut names = vec![(name.to_string(), 0)];
    match name.strip_prefix('_') {
        Some(bare) if !bare.is_empty() => names.push((bare.to_string(), -10)),
        _ => names.push((format!("_{name}"), -10)),
    }
    let mut out = Vec::new();
    let mut seen: HashSet<SymRef> = HashSet::new();
    for (q, penalty) in names {
        for (r, chunk, e) in arena.lookup(&q) {
            if !seen.insert(r) || e.is_declaration {
                continue;
            }
            let Some(file) = arena.file(e.file_id) else { continue };
            if file.lang != LanguageId::Assembly {
                continue;
            }
            let rel = file.rel_path.clone();
            out.push(Candidate {
                path: root.join(rel.as_ref()),
                rel_path: rel,
                line: e.line as usize,
                col: e.col as usize,
                name: chunk.name(e).to_string(),
                owner: chunk.owner(e).map(str::to_string),
                kind: e.kind,
                visibility: e.visibility,
                is_declaration: false,
                lang: file.lang,
                score: 200 + penalty,
            });
        }
    }
    out.sort_by(|a, b| b.score.cmp(&a.score).then(a.rel_path.cmp(&b.rel_path)).then(a.line.cmp(&b.line)));
    out
}

/// `clangd` does not index `.S`/`.s`/`.asm` files: when it returns only C/C++ header
/// prototypes for `gd`, merge any matching local assembly definitions (including `_sym`
/// aliases) ahead of the header declarations. Returns `(candidates, merged_asm)`.
pub fn merge_clangd_header_with_asm(
    arena: &Arena,
    root: &Path,
    name: &str,
    lsp_cands: Vec<Candidate>,
) -> (Vec<Candidate>, bool) {
    if lsp_cands.is_empty() || !lsp_cands.iter().all(|c| is_c_header(&c.path)) {
        return (lsp_cands, false);
    }
    let asm_defs = find_asm_definitions(arena, root, name);
    if asm_defs.is_empty() {
        return (lsp_cands, false);
    }
    let mut merged = asm_defs;
    for mut hdr in lsp_cands {
        hdr.is_declaration = true;
        hdr.score = 100;
        if !merged.iter().any(|m| m.path == hdr.path && m.line == hdr.line) {
            merged.push(hdr);
        }
    }
    (merged, true)
}

/// Syntactic qualifier and role of the identifier at `start..end` on `line`.
pub fn analyze_site(line: &str, start: usize, end: usize, lang: LanguageId) -> (Option<String>, Role) {
    let after = line[end..].trim_start();
    let before = line[..start].trim_end();
    let qualifier = before.strip_suffix("::").map(|b| {
        let q: String = b.chars().rev().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
        q.chars().rev().collect::<String>()
    });
    let qualifier = qualifier.filter(|q| !q.is_empty());
    let role = if lang == LanguageId::Assembly {
        if before.is_empty() { Role::Other } else { Role::Call }
    } else if after.starts_with('(') || (lang == LanguageId::Rust && after.starts_with('!')) {
        Role::Call
    } else {
        let prev_word = before.rsplit(|c: char| !(c.is_alphanumeric() || c == '_')).next().unwrap_or("");
        const TYPE_WORDS: [&str; 9] =
            ["struct", "enum", "union", "class", "new", "impl", "dyn", "extends", "implements"];
        if TYPE_WORDS.contains(&prev_word)
            || before.ends_with("->")
            || (lang == LanguageId::Rust && before.ends_with(':'))
        {
            Role::Type
        } else {
            Role::Other
        }
    };
    (qualifier, role)
}

/// Doc comment lines above `line` and signature lines starting at it.
pub fn doc_and_signature(buf: &SourceBuffer, line: usize) -> (Vec<String>, Vec<String>) {
    let is_comment = |t: &str| {
        t.starts_with("//")
            || t.starts_with("/*")
            || t.starts_with('*')
            || t.starts_with("*/")
            || (buf.lang == LanguageId::Assembly && (t.starts_with(';') || t.starts_with('@') || t.starts_with('#')))
            || (matches!(buf.lang, LanguageId::Python | LanguageId::Bash) && t.starts_with('#'))
    };
    let is_attribute = |t: &str| t.starts_with("#[") || (t.starts_with('@') && buf.lang != LanguageId::Assembly);
    const MAX_HOVER_LINE_BYTES: usize = 512;
    let mut doc = Vec::new();
    let mut i = line;
    while i > 0 && doc.len() < 30 {
        i -= 1;
        let t = buf.line(i).trim();
        if is_comment(t) {
            doc.push(crate::util::truncate_on_char_boundary(buf.line(i).trim_end(), MAX_HOVER_LINE_BYTES).to_string());
        } else if is_attribute(t) {
            continue;
        } else {
            break;
        }
    }
    doc.reverse();
    let mut sig = Vec::new();
    for j in line..(line + 6).min(buf.line_count()) {
        let l = buf.line(j).trim_end();
        sig.push(crate::util::truncate_on_char_boundary(l, MAX_HOVER_LINE_BYTES).to_string());
        if l.contains('{') || l.ends_with(';') || l.ends_with(':') || l.contains(')') && j > line {
            break;
        }
    }
    (doc, sig)
}

/// Fallback for locals and unindexed files: first whole-word occurrence of `name` in the
/// buffer, searching the enclosing range first. Returns `(line, col)` unless the only
/// occurrence found is the cursor itself.
pub fn find_in_buffer(
    buf: &SourceBuffer,
    name: &str,
    cursor: (usize, usize),
    scope: Option<(usize, usize)>,
) -> Option<(usize, usize)> {
    if name.is_empty() {
        return None;
    }
    let is_id = |c: char| crate::text::is_ident_char(buf.lang, c);
    let find_line = |l: usize| -> Option<usize> {
        let text = buf.line(l);
        let mut from = 0;
        while let Some(off) = text[from..].find(name) {
            let s = from + off;
            let e = s + name.len();
            let ok_before = text[..s].chars().next_back().is_none_or(|c| !is_id(c));
            let ok_after = text[e..].chars().next().is_none_or(|c| !is_id(c));
            if ok_before && ok_after {
                return Some(s);
            }
            from = e;
        }
        None
    };
    let ranges = match scope {
        Some((a, b)) => vec![(a, b.min(buf.line_count().saturating_sub(1))), (0, buf.line_count().saturating_sub(1))],
        None => vec![(0, buf.line_count().saturating_sub(1))],
    };
    for (a, b) in ranges {
        for l in a..=b {
            if let Some(c) = find_line(l) {
                if (l, c) == cursor || (l == cursor.0 && c <= cursor.1 && cursor.1 < c + name.len()) {
                    break;
                }
                return Some((l, c));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::arena::{ArenaSym, FileUpdate};
    use crate::nav::buffer::DiskStamp;

    fn sym(name: &str, kind: SymbolKind, vis: Visibility, decl: bool, owner: Option<&str>) -> ArenaSym {
        ArenaSym {
            name: name.into(),
            owner: owner.map(Into::into),
            kind,
            visibility: vis,
            is_declaration: decl,
            line: 1,
            col: 0,
        }
    }

    fn arena() -> Arena {
        let mut a = Arena::default();
        let f = |id, path: &str, lang, syms| FileUpdate { file_id: id, rel_path: Arc::from(path), lang, symbols: syms };
        a.apply(vec![
            f(
                1,
                "net/sock.c",
                LanguageId::C,
                vec![sym("sock_init", SymbolKind::Function, Visibility::Public, false, None)],
            ),
            f(
                2,
                "include/net/sock.h",
                LanguageId::C,
                vec![sym("sock_init", SymbolKind::Function, Visibility::Public, true, None)],
            ),
            f(
                3,
                "drivers/x.c",
                LanguageId::C,
                vec![sym("sock_init", SymbolKind::Function, Visibility::Private, false, None)],
            ),
            f(
                4,
                "arch/entry.S",
                LanguageId::Assembly,
                vec![sym("_start_kernel", SymbolKind::Function, Visibility::Public, false, None)],
            ),
            f(
                5,
                "svc/main.go",
                LanguageId::Go,
                vec![sym("sock_init", SymbolKind::Function, Visibility::Public, false, None)],
            ),
            f(
                6,
                "src/a.rs",
                LanguageId::Rust,
                vec![sym("new", SymbolKind::Method, Visibility::Public, false, Some("Foo"))],
            ),
            f(
                7,
                "src/b.rs",
                LanguageId::Rust,
                vec![sym("new", SymbolKind::Method, Visibility::Public, false, Some("Bar"))],
            ),
        ]);
        a
    }

    fn site<'a>(name: &'a str, from: &'a str, lang: LanguageId, imported: &'a HashSet<Arc<str>>) -> Site<'a> {
        Site {
            name,
            qualifier: None,
            role: Role::Call,
            from_rel: from,
            from_lang: lang,
            imported,
            want_declaration: false,
        }
    }

    #[test]
    fn ranks_definition_over_declaration_and_excludes_other_languages() {
        let a = arena();
        let imported: HashSet<Arc<str>> = [Arc::from("include/net/sock.h")].into_iter().collect();
        let c = find_definitions(&a, Path::new("/r"), &site("sock_init", "net/core.c", LanguageId::C, &imported));
        assert_eq!(c.len(), 3, "Go candidate must be excluded");
        assert_eq!(c[0].rel_path.as_ref(), "net/sock.c");
        assert!(c.iter().any(|x| x.rel_path.as_ref() == "include/net/sock.h"));
        assert_eq!(c.last().unwrap().rel_path.as_ref(), "drivers/x.c", "static function in another file ranks last");
        assert!(should_jump(&c));
        // gD flips the preference to the declaration in the included header.
        let mut s = site("sock_init", "net/core.c", LanguageId::C, &imported);
        s.want_declaration = true;
        let c = find_definitions(&a, Path::new("/r"), &s);
        assert_eq!(c[0].rel_path.as_ref(), "include/net/sock.h");
    }

    #[test]
    fn merges_clangd_header_only_results_with_assembly_definitions() {
        let a = arena();
        let hdr = Candidate {
            path: PathBuf::from("/r/include/start.h"),
            rel_path: Arc::from("include/start.h"),
            line: 4,
            col: 5,
            name: "start_kernel".into(),
            owner: None,
            kind: SymbolKind::Function,
            visibility: Visibility::Public,
            is_declaration: true,
            lang: LanguageId::C,
            score: 100,
        };
        let (merged, did_merge) = merge_clangd_header_with_asm(&a, Path::new("/r"), "start_kernel", vec![hdr]);
        assert!(did_merge);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].rel_path.as_ref(), "arch/entry.S");
        assert_eq!(merged[1].rel_path.as_ref(), "include/start.h");

        // Non-header C definition is NOT merged.
        let c_def = Candidate {
            path: PathBuf::from("/r/net/sock.c"),
            rel_path: Arc::from("net/sock.c"),
            line: 1,
            col: 0,
            name: "start_kernel".into(),
            owner: None,
            kind: SymbolKind::Function,
            visibility: Visibility::Public,
            is_declaration: false,
            lang: LanguageId::C,
            score: 100,
        };
        let (untouched, did_merge) = merge_clangd_header_with_asm(&a, Path::new("/r"), "start_kernel", vec![c_def]);
        assert!(!did_merge);
        assert_eq!(untouched.len(), 1);
    }

    #[test]
    fn resolves_c_to_assembly_with_underscore_alias_and_qualifiers() {
        let a = arena();
        let none = HashSet::new();
        let c = find_definitions(&a, Path::new("/r"), &site("start_kernel", "init/main.c", LanguageId::C, &none));
        assert_eq!(c[0].rel_path.as_ref(), "arch/entry.S");
        assert!(should_jump(&c));

        let mut s = site("new", "src/c.rs", LanguageId::Rust, &none);
        s.qualifier = Some("Bar".into());
        let c = find_definitions(&a, Path::new("/r"), &s);
        assert_eq!(c[0].rel_path.as_ref(), "src/b.rs");
        assert!(should_jump(&c));
        s.qualifier = None;
        assert!(!should_jump(&find_definitions(&a, Path::new("/r"), &s)), "tie must open the picker");
    }

    #[test]
    fn same_file_prototype_does_not_beat_the_definition() {
        // main.c declares `extern void asm_entry(void);` and calls it; the label lives in
        // assembly. gd must jump to the label; gD to the local prototype.
        let mut a = Arena::default();
        let f = |id, path: &str, lang, syms| FileUpdate { file_id: id, rel_path: Arc::from(path), lang, symbols: syms };
        a.apply(vec![
            f(
                1,
                "src/main.c",
                LanguageId::C,
                vec![sym("asm_entry", SymbolKind::Function, Visibility::Public, true, None)],
            ),
            f(
                2,
                "arch/entry.S",
                LanguageId::Assembly,
                vec![sym("asm_entry", SymbolKind::Function, Visibility::Public, false, None)],
            ),
        ]);
        let none = HashSet::new();
        let c = find_definitions(&a, Path::new("/r"), &site("asm_entry", "src/main.c", LanguageId::C, &none));
        assert_eq!(c[0].rel_path.as_ref(), "arch/entry.S");
        assert!(should_jump(&c), "{c:?}");
        let mut s = site("asm_entry", "src/main.c", LanguageId::C, &none);
        s.want_declaration = true;
        assert_eq!(find_definitions(&a, Path::new("/r"), &s)[0].rel_path.as_ref(), "src/main.c");
    }

    #[test]
    fn analyzes_call_sites() {
        assert_eq!(analyze_site("  foo(1);", 2, 5, LanguageId::C), (None, Role::Call));
        assert_eq!(analyze_site("Foo::new()", 5, 8, LanguageId::Rust), (Some("Foo".into()), Role::Call));
        assert_eq!(analyze_site("struct sock *s;", 7, 11, LanguageId::C).1, Role::Type);
        assert_eq!(analyze_site("let x: Thing = y;", 7, 12, LanguageId::Rust).1, Role::Type);
        assert_eq!(analyze_site("    bl helper", 7, 13, LanguageId::Assembly).1, Role::Call);
        assert_eq!(analyze_site("helper:", 0, 6, LanguageId::Assembly).1, Role::Other);
    }

    #[test]
    fn hover_and_in_file_fallback() {
        let text = "/// Adds numbers.\n#[inline]\nfn add(a: i32,\n       b: i32) -> i32 {\n    let total = a + b;\n    total\n}\n";
        let b = SourceBuffer::from_bytes(
            Path::new("x.rs"),
            LanguageId::Rust,
            text.as_bytes(),
            DiskStamp { mtime_ns: 0, size: 0 },
        );
        let (doc, sig) = doc_and_signature(&b, 2);
        assert_eq!(doc, vec!["/// Adds numbers."]);
        assert_eq!(sig.len(), 2);
        assert_eq!(find_in_buffer(&b, "total", (5, 4), Some((2, 6))), Some((4, 8)));
        assert_eq!(find_in_buffer(&b, "total", (4, 8), Some((2, 6))), None);
    }
}
