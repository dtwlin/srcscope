use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use super::{App, AppEvent, Level};
use crate::index::walker::{Parsers, extract_text};
use crate::model::{ExtractedImport, FileExtract, LanguageId};
use crate::nav::buffer::SourceBuffer;
use crate::nav::files::{self, Reference};
use crate::syntax::{asm, highlight};

/// Estimated memory budget for cached Tree-sitter parse trees (~48× source size).
const MAX_SYNTAX_BYTES: usize = 96 * 1024 * 1024;
/// Maximum number of cached parse results.
const MAX_SYNTAX_ENTRIES: usize = 64;

/// Parse results for one buffer revision.
pub struct SyntaxInfo {
    /// Unique per parse result, so state derived from it (highlight and sticky-header
    /// caches) notices a re-parse of the same revision, such as a full tree replacing one
    /// that the parse deadline cut short.
    pub id: u64,
    pub rev: u64,
    pub tree: Option<tree_sitter::Tree>,
    pub extract: FileExtract,
    pub asm: Option<(asm::Dialect, Vec<asm::LineState>)>,
    /// Workspace-relative files this file includes/imports.
    pub imported: HashSet<Arc<str>>,
    /// Estimated heap footprint (Tree-sitter trees are ~40–50× source length).
    pub approx_bytes: usize,
}

impl SyntaxInfo {
    /// A fresh [`SyntaxInfo::id`]; never 0, which stands for "no parse result".
    pub fn next_id() -> u64 {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        NEXT.fetch_add(1, Ordering::Relaxed)
    }
}

impl App {
    pub fn syntax_for(&self, buf: &SourceBuffer) -> Option<&Arc<SyntaxInfo>> {
        self.syntax.get(&buf.path).filter(|s| s.rev == buf.rev)
    }

    /// Identifies the parse result drawn for `buf` (0 while there is none), for caches.
    pub fn syntax_id(&self, buf: &SourceBuffer) -> u64 {
        self.syntax_for(buf).map_or(0, |s| s.id)
    }

    pub fn syntax_bytes(&self) -> usize {
        self.syntax_bytes
    }

    fn pinned(&self) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = self.code.buf.iter().map(|b| b.path.clone()).collect();
        if let Some(t) = &self.preview.target {
            out.push(t.cand.path.clone());
        }
        out
    }

    pub(super) fn remove_syntax(&mut self, path: &Path) {
        if let Some(old) = self.syntax.remove(path) {
            self.syntax_bytes = self.syntax_bytes.saturating_sub(old.approx_bytes);
        }
        self.syntax_lru.remove(path);
    }

    pub(super) fn insert_syntax(&mut self, path: PathBuf, info: Arc<SyntaxInfo>) {
        self.syntax_clock += 1;
        if let Some(old) = self.syntax.remove(&path) {
            self.syntax_bytes = self.syntax_bytes.saturating_sub(old.approx_bytes);
        }
        self.syntax_bytes = self.syntax_bytes.saturating_add(info.approx_bytes);
        self.syntax_lru.insert(path.clone(), self.syntax_clock);
        self.syntax.insert(path, info);
        self.evict_syntax();
    }

    fn evict_syntax(&mut self) {
        let keep: HashSet<PathBuf> = self.pinned().into_iter().collect();
        while (self.syntax_bytes > MAX_SYNTAX_BYTES || self.syntax.len() > MAX_SYNTAX_ENTRIES) && self.syntax.len() > 1
        {
            let victim = self
                .syntax
                .keys()
                .filter(|p| !keep.contains(*p))
                .min_by_key(|p| self.syntax_lru.get(*p).copied().unwrap_or(0))
                .cloned();
            match victim {
                Some(p) => self.remove_syntax(&p),
                None => break,
            }
        }
    }

    pub fn load_buffer(&mut self, path: &Path) -> Option<Arc<SourceBuffer>> {
        let pinned = self.pinned();
        let pins: Vec<&Path> = pinned.iter().map(PathBuf::as_path).collect();
        let cached_rev = self.buffers.peek(path).map(|b| b.rev);
        let got = self.buffers.get(path, &pins);
        for evicted in self.buffers.take_evicted() {
            self.lsp.did_close(&evicted);
        }
        match got {
            Ok(b) => {
                // The cached copy was stale (the file changed on disk): refresh both the
                // local index and any running LSP server so offsets never stay out of sync.
                if cached_rev.is_some_and(|r| r != b.rev) {
                    if let Some(svc) = &self.index {
                        svc.reindex(vec![b.path.clone()]);
                    }
                    self.lsp.reopen(&b);
                }
                Some(b)
            }
            Err(e) => {
                self.toast(Level::Error, format!("cannot open {}: {e}", self.rel(path)));
                None
            }
        }
    }

    /// Starts a background parse for `buf` unless one is cached or running.
    pub fn ensure_syntax(&mut self, buf: &Arc<SourceBuffer>) {
        if self.syntax_for(buf).is_some() {
            self.syntax_clock += 1;
            self.syntax_lru.insert(buf.path.clone(), self.syntax_clock);
            return;
        }
        if !self.parsing.insert((buf.path.clone(), buf.rev)) {
            return;
        }
        let (buf, tx, rules, files, root) =
            (buf.clone(), self.tx.clone(), self.macro_rules.clone(), self.files.clone(), self.root.clone());
        self.pool.spawn(move || {
            let (tree, extract) = if buf.parseable() {
                if crate::tui::markdown::is_markdown_path(&buf.path) {
                    let ex =
                        FileExtract { symbols: crate::tui::markdown::extract_headings(&buf), ..Default::default() };
                    (None, ex)
                } else {
                    extract_text(buf.lang, &buf.text, &rules, &mut Parsers::default())
                }
            } else {
                (None, FileExtract::default())
            };
            let asm_info = (buf.lang == LanguageId::Assembly && buf.parseable()).then(|| {
                let d = asm::detect_dialect(&buf.text);
                (d, highlight::asm_line_states(&buf, d))
            });
            let import_refs: Vec<Reference> =
                extract.imports.iter().filter_map(|imp| import_reference(imp, buf.lang)).collect();
            let imported = files::resolve_imports_batch(&import_refs, &buf.path, &root, &files);
            let extract_bytes: usize = extract
                .symbols
                .iter()
                .map(|s| {
                    s.name.len()
                        + s.qualified_name.len()
                        + s.owner_type.as_ref().map_or(0, String::len)
                        + s.signature.len()
                        + 96
                })
                .sum();
            let approx_bytes = if tree.is_some() {
                buf.text.len().saturating_mul(48).saturating_add(extract_bytes).max(4096)
            } else {
                extract_bytes.max(1024)
            };
            let info = Arc::new(SyntaxInfo {
                id: SyntaxInfo::next_id(),
                rev: buf.rev,
                tree,
                extract,
                asm: asm_info,
                imported,
                approx_bytes,
            });
            let _ = tx.send(AppEvent::Parsed { path: buf.path.clone(), info });
        });
    }
}

/// Converts an extracted import into a file reference for resolution.
fn import_reference(imp: &ExtractedImport, lang: LanguageId) -> Option<Reference> {
    let raw = imp.raw_path.clone();
    Some(match lang {
        LanguageId::C | LanguageId::Cpp | LanguageId::Assembly => Reference::Include(raw),
        LanguageId::Rust if !raw.contains("::") => Reference::RustMod(raw),
        LanguageId::Rust => Reference::RustUse(raw.split("::").map(str::to_string).collect()),
        LanguageId::Go => Reference::GoImport(raw),
        LanguageId::Java => Reference::JavaImport(raw),
        LanguageId::Python => Reference::PythonModule(raw),
        LanguageId::JavaScript | LanguageId::TypeScript | LanguageId::Tsx => Reference::JsModule(raw),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn imp(raw: &str) -> ExtractedImport {
        ExtractedImport { raw_path: raw.into(), imported_name: None, line: 0, system: false }
    }

    #[test]
    fn import_reference_maps_every_language_correctly() {
        for lang in [LanguageId::C, LanguageId::Cpp, LanguageId::Assembly] {
            assert_eq!(import_reference(&imp("boot.h"), lang), Some(Reference::Include("boot.h".into())));
        }
        assert_eq!(import_reference(&imp("util"), LanguageId::Rust), Some(Reference::RustMod("util".into())));
        assert_eq!(
            import_reference(&imp("crate::nav::files"), LanguageId::Rust),
            Some(Reference::RustUse(vec!["crate".into(), "nav".into(), "files".into()]))
        );
        assert_eq!(
            import_reference(&imp("example.com/pkg"), LanguageId::Go),
            Some(Reference::GoImport("example.com/pkg".into()))
        );
        assert_eq!(
            import_reference(&imp("com.acme.Foo"), LanguageId::Java),
            Some(Reference::JavaImport("com.acme.Foo".into()))
        );
        assert_eq!(
            import_reference(&imp(".helpers"), LanguageId::Python),
            Some(Reference::PythonModule(".helpers".into()))
        );
        for lang in [LanguageId::JavaScript, LanguageId::TypeScript, LanguageId::Tsx] {
            assert_eq!(import_reference(&imp("./util"), lang), Some(Reference::JsModule("./util".into())));
        }
        assert_eq!(import_reference(&imp("./env.sh"), LanguageId::Bash), None);
        assert_eq!(import_reference(&imp("foo"), LanguageId::PlainText), None);
    }
}
