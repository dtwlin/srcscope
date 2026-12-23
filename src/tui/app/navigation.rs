use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use super::{App, Level, Overlay, PREVIEW_DEBOUNCE, PickItem, Picker, PickerKind};
use crate::intel::{self, Candidate, Provenance, Site};
use crate::model::LanguageId;
use crate::nav::buffer::{DiskChange, SourceBuffer};
use crate::nav::files;
use crate::nav::jump_stack::Location;
use crate::syntax::asm;
use crate::text;
use crate::tui::view::{self, Cursor};

pub struct Hover {
    pub title: String,
    pub doc: Vec<String>,
    pub sig: Vec<String>,
    pub lang: LanguageId,
    pub scroll: usize,
    pub focused: bool,
}

pub struct Alternates {
    pub name: String,
    pub cands: Vec<Candidate>,
    pub idx: usize,
}

#[derive(Clone)]
pub struct PreviewTarget {
    pub cand: Candidate,
    pub provenance: Provenance,
    pub total: usize,
}

#[derive(Default)]
pub struct PreviewState {
    pub due: Option<Instant>,
    pub target: Option<PreviewTarget>,
    pub key: Option<(PathBuf, u64, usize, usize)>,
    pub error: Option<String>,
}

impl App {
    // ----- opening files and jumping -------------------------------------------------

    pub(super) fn record_jump(&mut self) {
        if let Some(loc) = self.current_location() {
            self.jumps.push(loc);
        }
    }

    pub fn open_path(&mut self, path: &Path, at: Option<Cursor>, record: bool) -> bool {
        self.cancel_cursor_lsp_requests();
        self.cancel_lsp_preview();
        self.preview.key = None;
        self.preview.error = None;
        self.outline_top = None;
        let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let Some(buf) = self.load_buffer(&path) else { return false };
        if record {
            self.record_jump();
        }
        let same = self.code.buf.as_ref().is_some_and(|b| b.path == buf.path);
        let cur = view::clamp(&buf, at.unwrap_or_default());
        self.code.buf = Some(buf.clone());
        self.code.cur = cur;
        self.code.want_x = None;
        self.code.visual = None;
        self.drag = None;
        if !same {
            self.code.left = 0;
            self.code.top = cur.line.saturating_sub(self.code.rows / 3);
            self.preview.target = None;
            self.preview_loading = None;
            self.code.md_cache.clear();
            let is_md = !buf.binary && !buf.too_large && crate::tui::markdown::is_markdown_path(&buf.path);
            let fits_md = buf.text.len() <= crate::tui::markdown::MAX_MARKDOWN_INPUT_BYTES;
            self.code.md_preview = is_md && self.cfg.ui.markdown_preview && fits_md;
            self.code.md_scroll = 0;
            self.code.md_pending_line = if self.code.md_preview { at.map(|_| cur.line) } else { None };
            if is_md && self.cfg.ui.markdown_preview && !fits_md {
                self.toast(Level::Info, "Markdown file exceeds 1 MiB — showing raw view".into());
            }
        } else if self.code.md_preview
            && (buf.binary || buf.too_large || buf.text.len() > crate::tui::markdown::MAX_MARKDOWN_INPUT_BYTES)
        {
            self.code.md_cache.clear();
            self.code.md_preview = false;
            self.code.md_pending_line = None;
            if !buf.binary && !buf.too_large {
                self.toast(Level::Info, "Markdown file exceeds 1 MiB — showing raw view".into());
            }
        } else if self.is_markdown_preview() {
            if at.is_some() {
                self.code.md_pending_line = Some(cur.line);
            } else {
                self.code.md_scroll = 0;
                self.code.md_pending_line = None;
            }
        }
        self.ensure_syntax(&buf);
        self.lsp.probe_availability(buf.lang);
        self.lsp.did_open(&buf);
        self.reveal_in_tree(&path);
        self.preview_touch();
        self.dirty = true;
        true
    }

    /// Toggles or explicitly sets Markdown preview mode for the active buffer.
    pub(super) fn toggle_markdown_preview(&mut self, explicit: Option<bool>) {
        let Some(buf) = self.code.buf.clone() else {
            return self.toast(Level::Info, "no file open".into());
        };
        if buf.binary || buf.too_large || !crate::tui::markdown::is_markdown_path(&buf.path) {
            return self.toast(Level::Info, "active file is not Markdown".into());
        }
        let next = explicit.unwrap_or(!self.code.md_preview);
        if next && buf.text.len() > crate::tui::markdown::MAX_MARKDOWN_INPUT_BYTES {
            self.code.md_preview = false;
            return self.toast(Level::Warn, "Markdown file exceeds 1 MiB — raw view only".into());
        }
        if next == self.code.md_preview {
            let label = if next { "preview" } else { "raw" };
            return self.toast(Level::Info, format!("Markdown {label} already active"));
        }
        self.code.visual = None;
        self.drag = None;
        if next {
            // Raw -> Preview: preserve reading position at the current source line.
            self.code.md_preview = true;
            self.code.md_pending_line = Some(self.code.cur.line);
        } else {
            // Preview -> Raw: keep the current jumped/synced source line if it is visible in the
            // preview viewport; otherwise map the top visible rendered row back to its source line.
            let cache_fresh = self.code.md_cache.rev() == buf.rev && self.code.md_pending_line.is_none();
            let (src_line, raw_top) = if cache_fresh {
                let vis_start = self.code.md_scroll;
                let vis_end = vis_start.saturating_add(self.code.rows.max(1));
                let cur_visible = self
                    .code
                    .md_cache
                    .rendered_row_for_source(self.code.cur.line)
                    .is_some_and(|r| r >= vis_start && r < vis_end);
                let src = if cur_visible {
                    self.code.cur.line.min(buf.line_count() - 1)
                } else {
                    self.code.md_cache.source_line_for_row(self.code.md_scroll).min(buf.line_count() - 1)
                };
                let top = self.code.md_cache.source_line_for_row(self.code.md_scroll).min(src);
                (src, top)
            } else {
                let src = self.code.cur.line.min(buf.line_count() - 1);
                (src, src)
            };
            self.code.md_preview = false;
            self.code.md_pending_line = None;
            self.code.cur = Cursor::new(src_line, view::first_non_blank(&buf, src_line));
            self.code.top = raw_top;
            self.code.left = 0;
        }
        if let Some(s) = &mut self.search {
            s.rev = 0;
            s.rendered_width = None;
            s.active_idx = None;
        }
        let label = if self.code.md_preview { "preview" } else { "raw" };
        self.toast(Level::Info, format!("Markdown {label} (Space M to toggle)"));
    }

    /// Handles `:markdown [on|off|preview|raw|toggle]` / `:md`.
    pub(super) fn set_markdown_mode(&mut self, arg: &str) {
        let mode = match arg.to_ascii_lowercase().as_str() {
            "" | "toggle" => None,
            "on" | "preview" | "1" | "true" => Some(true),
            "off" | "raw" | "0" | "false" => Some(false),
            other => {
                return self.toast(Level::Warn, format!("usage: :markdown [preview|raw|toggle] (got '{other}')"));
            }
        };
        self.toggle_markdown_preview(mode);
    }

    /// Follows a Markdown link clicked in preview mode or selected from the `gf` Links picker.
    ///
    /// Strictly local & read-only:
    /// - `#heading` jumps to the matching GitHub-style heading anchor in the current file.
    /// - External URI schemes (`http://`, `https://`, `mailto:`, `file://`, `javascript:`, etc.)
    ///   and protocol-relative URLs (`//...`) never spawn browsers; they toast the sanitized URL.
    /// - Relative file paths (with optional `#heading`) are canonicalized and confined strictly
    ///   inside `self.root` (blocking `..` traversal, absolute paths, and external symlinks).
    pub(super) fn follow_markdown_link(&mut self, raw_dest: &str) {
        let dest = raw_dest.trim();
        if dest.is_empty() {
            return;
        }
        let Some(buf) = self.code.buf.clone() else { return };

        // 1. Same-document anchor (`#slug`).
        if let Some(slug) = dest.strip_prefix('#') {
            if let Some(line) = self.find_markdown_heading_line(&buf, slug) {
                self.record_jump();
                self.open_path(&buf.path, Some(Cursor::new(line, 0)), false);
            } else {
                self.toast(
                    Level::Warn,
                    format!("heading not found: {}", text::sanitize_inline(&crate::tui::render::clip(dest, 80))),
                );
            }
            return;
        }

        // 2. External URI schemes or protocol-relative URLs — never spawn a browser.
        if has_uri_scheme(dest) {
            self.toast(
                Level::Info,
                format!("external link: {}", text::sanitize_inline(&crate::tui::render::clip(dest, 100))),
            );
            return;
        }

        // 3. Relative local file (with optional `?query` and `#heading`).
        let (before_frag, frag) = match dest.split_once('#') {
            Some((p, f)) => (p, Some(f)),
            None => (dest, None),
        };
        let raw_path = before_frag.split_once('?').map_or(before_frag, |(p, _)| p);
        if raw_path.is_empty() {
            if let Some(slug) = frag {
                if let Some(line) = self.find_markdown_heading_line(&buf, slug) {
                    self.record_jump();
                    self.open_path(&buf.path, Some(Cursor::new(line, 0)), false);
                } else {
                    self.toast(
                        Level::Warn,
                        format!("heading not found: #{}", text::sanitize_inline(&crate::tui::render::clip(slug, 80))),
                    );
                }
            }
            return;
        }
        let Some(decoded) = percent_decode_local(raw_path) else {
            self.toast(Level::Warn, "invalid link path".into());
            return;
        };
        if decoded.starts_with('/') || decoded.starts_with('\\') || Path::new(&decoded).is_absolute() {
            self.toast(Level::Warn, "blocked link outside workspace".into());
            return;
        }

        let canon_root = self.root.canonicalize().unwrap_or_else(|_| self.root.clone());
        let base = buf.path.parent().unwrap_or(&canon_root);
        let joined = base.join(&decoded);
        if !lexical_normalize(&joined).starts_with(&canon_root) {
            self.toast(Level::Warn, "blocked link outside workspace".into());
            return;
        }
        let canon = match std::fs::canonicalize(&joined) {
            Ok(p) => p,
            Err(_) => {
                self.toast(
                    Level::Warn,
                    format!(
                        "link target not found: {}",
                        text::sanitize_inline(&crate::tui::render::clip(raw_path, 80))
                    ),
                );
                return;
            }
        };
        if !canon.starts_with(&canon_root) {
            self.toast(Level::Warn, "blocked link outside workspace".into());
            return;
        }
        if canon.is_dir() {
            self.toast(Level::Info, format!("link points to a directory: {}", self.rel(&canon)));
            return;
        }
        if self.open_path(&canon, None, true)
            && let Some(slug) = frag.filter(|s| !s.is_empty())
            && let Some(new_buf) = self.code.buf.clone()
            && new_buf.path == canon
            && !new_buf.binary
            && !new_buf.too_large
            && crate::tui::markdown::is_markdown_path(&new_buf.path)
        {
            if let Some(line) = self.find_markdown_heading_line(&new_buf, slug) {
                let clamped = view::clamp(&new_buf, Cursor::new(line, 0));
                self.code.cur = clamped;
                if self.is_markdown_preview() {
                    self.code.md_pending_line = Some(clamped.line);
                } else {
                    self.code.top = clamped.line.saturating_sub(self.code.rows / 3);
                }
            } else {
                self.toast(
                    Level::Warn,
                    format!("heading not found: #{}", text::sanitize_inline(&crate::tui::render::clip(slug, 80))),
                );
            }
        }
    }

    fn find_markdown_heading_line(&self, buf: &SourceBuffer, raw_slug: &str) -> Option<usize> {
        let decoded = percent_decode_local(raw_slug).unwrap_or_else(|| raw_slug.to_string());
        let want = decoded.trim().to_ascii_lowercase();
        if want.is_empty() {
            return None;
        }
        let syms_owned;
        let syms = if let Some(syn) = self.syntax_for(buf) {
            syn.extract.symbols.as_slice()
        } else {
            syms_owned = crate::tui::markdown::extract_headings(buf);
            syms_owned.as_slice()
        };
        let mut counts: HashMap<String, usize> = HashMap::new();
        for sym in syms {
            let base = crate::tui::markdown::heading_slug(&sym.name);
            let occ = {
                let entry = counts.entry(base.clone()).or_insert(0);
                let cur = *entry;
                *entry += 1;
                cur
            };
            let anchor = if occ == 0 { base } else { format!("{base}-{occ}") };
            if anchor == want {
                return Some(sym.line as usize);
            }
        }
        None
    }

    pub(super) fn goto_location(&mut self, loc: &Location) {
        self.open_path(&loc.path.clone(), Some(Cursor::new(loc.line, loc.col)), false);
    }

    pub(super) fn jump_to(&mut self, path: &Path, line: usize, col: usize) -> bool {
        let opened = self.open_path(path, Some(Cursor::new(line, col)), true);
        if opened {
            self.center_if_offscreen();
        }
        opened
    }

    pub(super) fn center_if_offscreen(&mut self) {
        let rows = self.code.rows.max(1);
        let line = self.code.cur.line;
        if line < self.code.top || line >= self.code.top + rows {
            self.code.top = line.saturating_sub(rows / 2);
        }
    }

    pub fn reload_active(&mut self, announce: bool) {
        let Some(buf) = self.code.buf.clone() else { return };
        match buf.disk_change() {
            DiskChange::Unchanged => {
                if announce {
                    self.toast(Level::Info, format!("{} is unchanged", self.rel(&buf.path)));
                }
            }
            DiskChange::Deleted => self.toast(Level::Warn, format!("{} was deleted on disk", self.rel(&buf.path))),
            DiskChange::Changed => {
                let prev_rev = buf.rev;
                self.buffers.remove(&buf.path);
                let cur = self.code.cur;
                let top = self.code.top;
                self.open_path(&buf.path, Some(cur), false);
                if self.code.buf.as_ref().is_some_and(|b| b.rev != prev_rev) {
                    self.code.top = top;
                    if let Some(svc) = &self.index {
                        svc.reindex(vec![buf.path.clone()]);
                    }
                    if let Some(reloaded) = self.code.buf.clone() {
                        self.lsp.reopen(&reloaded);
                    }
                    self.mark_call_graph_stale();
                    self.search_refresh();
                    self.toast(Level::Info, format!("reloaded {}", self.rel(&buf.path)));
                }
            }
        }
    }

    // ----- code intelligence -----------------------------------------------------------

    pub(super) fn ident_under_cursor(&self) -> Option<(Arc<SourceBuffer>, usize, usize)> {
        let buf = self.code.buf.clone()?;
        let (s, e) = text::ident_at(buf.line(self.code.cur.line), self.code.cur.col, buf.lang)?;
        Some((buf, s, e))
    }

    /// Innermost entry-eligible definition (Function, Method, or Label; never a declaration
    /// or macro) enclosing 0-based `line` in `buf`, from already-parsed syntax.
    pub(super) fn enclosing_entry_symbol(
        &self,
        buf: &SourceBuffer,
        line: usize,
    ) -> Option<crate::model::ExtractedSymbol> {
        let syn = self.syntax_for(buf)?;
        syn.extract
            .symbols
            .iter()
            .filter(|s| {
                !s.is_declaration
                    && crate::entry::is_entry_symbol_kind(s.kind)
                    && s.start_line as usize <= line
                    && line <= s.end_line as usize
            })
            .min_by_key(|s| (s.end_line - s.start_line, s.line, s.col))
            .cloned()
    }

    /// Innermost entry-eligible definition around the cursor from cached syntax (never queries
    /// SQLite or touches disk; returns `None` in Markdown preview).
    pub(super) fn code_here_def(&self) -> Option<crate::entry::DefKey> {
        if self.is_markdown_preview() {
            return None;
        }
        let buf = self.code.buf.as_ref()?;
        let sym = self.enclosing_entry_symbol(buf, self.code.cur.line)?;
        Some(crate::entry::DefKey {
            rel_path: self.rel(&buf.path),
            lang: buf.lang,
            qualified_name: sym.qualified_name,
            name: sym.name,
            kind: sym.kind,
            line: sym.line,
            col: sym.col,
        })
    }

    fn enclosing_scope(&self, buf: &SourceBuffer, line: usize) -> Option<(usize, usize)> {
        let syn = self.syntax_for(buf)?;
        syn.extract
            .symbols
            .iter()
            .filter(|s| s.kind.is_callable() && s.start_line as usize <= line && line <= s.end_line as usize)
            .min_by_key(|s| s.end_line - s.start_line)
            .map(|s| (s.start_line as usize, s.end_line as usize))
    }

    /// Ranked candidates for the identifier under the cursor (excluding the cursor itself).
    fn definition_candidates(&self, want_decl: bool) -> Option<(String, Vec<Candidate>, bool)> {
        let (buf, s, e) = self.ident_under_cursor()?;
        let line = buf.line(self.code.cur.line);
        let name = line[s..e].to_string();
        let (qualifier, role) = intel::analyze_site(line, s, e, buf.lang);
        let rel = self.rel(&buf.path);
        let empty = HashSet::new();
        let imported = self.syntax_for(&buf).map(|i| &i.imported).unwrap_or(&empty);
        let site = Site {
            name: &name,
            qualifier,
            role,
            from_rel: &rel,
            from_lang: buf.lang,
            imported,
            want_declaration: want_decl,
        };
        let mut cands = intel::find_definitions(&self.arena, &self.root, &site);
        let before = cands.len();
        let cur_line = self.code.cur.line;
        cands.retain(|c| !(c.path == buf.path && c.line == cur_line && c.col == s));
        let at_definition = before != cands.len();
        Some((name, cands, at_definition))
    }

    pub(super) fn goto_definition(&mut self, want_decl: bool) {
        let Some(buf) = self.code.buf.clone() else { return };
        let line = buf.line(self.code.cur.line).to_string();
        if buf.lang == LanguageId::Assembly
            && let Some((s, e)) = text::ident_at(&line, self.code.cur.col, LanguageId::Assembly)
                .or_else(|| local_label_at(&line, self.code.cur.col))
        {
            let lines: Vec<&str> = (0..buf.line_count()).map(|i| buf.line(i)).collect();
            if let Some((l, c)) = asm::resolve_local_label(&lines, self.code.cur.line, &line[s..e]) {
                self.jump_to(&buf.path.clone(), l, c);
                self.toast(Level::Info, Provenance::LocalLabel.label().into_owned());
                return;
            }
        }
        let kind = if want_decl { crate::lsp::NavQueryKind::Declaration } else { crate::lsp::NavQueryKind::Definition };
        if self.dispatch_lsp_nav(kind) {
            return;
        }
        self.goto_definition_local(want_decl);
    }

    pub(super) fn goto_definition_local(&mut self, want_decl: bool) {
        let Some(buf) = self.code.buf.clone() else { return };
        let Some((name, cands, at_def)) = self.definition_candidates(want_decl) else {
            return self.toast(Level::Info, "no identifier under the cursor".into());
        };
        if cands.is_empty() {
            if at_def {
                return self.toast(Level::Info, format!("already at the definition of '{name}' — gr finds references"));
            }
            let (_, s, _) = self.ident_under_cursor().unwrap_or((buf.clone(), 0, 0));
            let scope = self.enclosing_scope(&buf, self.code.cur.line);
            if let Some((l, c)) = intel::find_in_buffer(&buf, &name, (self.code.cur.line, s), scope) {
                self.jump_to(&buf.path.clone(), l, c);
                self.toast(Level::Info, format!("{} — not in the index", Provenance::InFile.label()));
            } else {
                let partial = if self.indexing() { " (indexing in progress; results may be partial)" } else { "" };
                self.toast(Level::Warn, format!("no definition found for '{name}'{partial} — Space / to grep"));
            }
            return;
        }
        if intel::should_jump(&cands) {
            let c = cands[0].clone();
            let total = cands.len();
            self.alternates = Some(Alternates { name: name.clone(), cands, idx: 0 });
            self.jump_to(&c.path, c.line, c.col);
            let extra = if total > 1 { format!(" 1/{total} — gL for alternates") } else { String::new() };
            self.toast(Level::Info, format!("{}{extra}", Provenance::Heuristic.label()));
        } else {
            self.alternates = Some(Alternates { name: name.clone(), cands: cands.clone(), idx: 0 });
            self.open_definition_picker(&name, cands);
        }
    }

    pub(super) fn show_alternates(&mut self) {
        match self.alternates.as_ref().map(|a| (a.name.clone(), a.cands.clone())) {
            Some((name, cands)) if !cands.is_empty() => self.open_definition_picker(&name, cands),
            _ => self.toast(Level::Info, "no alternates — use gd first".into()),
        }
    }

    fn open_definition_picker(&mut self, name: &str, cands: Vec<Candidate>) {
        let items: Vec<PickItem> = cands
            .iter()
            .map(|c| PickItem {
                label: format!("{} {}", c.kind.label(), c.display_name()),
                detail: format!(
                    "{}:{}{}",
                    c.rel_path,
                    c.line + 1,
                    if c.is_declaration { " (declaration)" } else { "" }
                ),
                path: Some(c.path.clone()),
                pos: Some((c.line, c.col)),
                theme: None,
                link_dest: None,
                entry_idx: None,
                site_idx: None,
                matches: Vec::new(),
            })
            .collect();
        self.overlay = Some(Overlay::Picker(Picker {
            kind: PickerKind::Definitions,
            title: format!("{} candidates for '{name}' — Heuristic (name match)", items.len()),
            input: String::new(),
            all: items.clone(),
            items,
            sel: 0,
            view_top: None,
            req: 0,
            busy: false,
            preview_scroll: 0,
            original_theme: None,
            call_site_ctx: None,
        }));
    }

    pub(super) fn hover(&mut self) {
        if let Some(Overlay::Hover(h)) = &mut self.overlay {
            h.focused = true;
            return;
        }
        if self.dispatch_lsp_hover() {
            return;
        }
        self.hover_local();
    }

    pub(super) fn hover_local(&mut self) {
        let Some((name, cands, at_def)) = self.definition_candidates(false) else {
            return self.toast(Level::Info, "no identifier under the cursor".into());
        };
        let target = if let Some(c) = cands.first() {
            Some((
                c.path.clone(),
                c.line,
                format!("{} {} — {}:{}", c.kind.label(), c.display_name(), c.rel_path, c.line + 1),
                cands.len(),
            ))
        } else if at_def {
            self.code.buf.as_ref().map(|b| (b.path.clone(), self.code.cur.line, format!("{name} — definition here"), 1))
        } else {
            None
        };
        let Some((path, line, title, total)) = target else {
            return self.toast(Level::Info, format!("no indexed definition for '{name}'"));
        };
        let Some(buf) = self.load_buffer(&path) else { return };
        let (doc, sig) = intel::doc_and_signature(&buf, line);
        let suffix = if total > 1 {
            format!(" · {} 1/{total}", Provenance::Heuristic.label())
        } else {
            format!(" · {}", Provenance::Heuristic.label())
        };
        self.overlay = Some(Overlay::Hover(Hover {
            title: format!("{title}{suffix}"),
            doc,
            sig,
            lang: buf.lang,
            scroll: 0,
            focused: false,
        }));
    }

    pub(super) fn open_reference(&mut self) {
        let Some(buf) = self.code.buf.clone() else { return };
        let line = buf.line(self.code.cur.line);
        let token = line[..]
            .split(|c: char| c.is_whitespace() || "\"'<>()[]{},;".contains(c))
            .scan(0usize, |pos, w| {
                let start = *pos;
                *pos += w.len() + 1;
                Some((start, w))
            })
            .find(|(start, w)| *start <= self.code.cur.col && self.code.cur.col <= start + w.len())
            .map(|(_, w)| w.to_string());
        let Some(r) = files::parse_reference(line, buf.lang, token.as_deref()) else {
            return self.toast(Level::Info, "no include or import on this line".into());
        };
        self.sort_files();
        let found = files::resolve(&r, &buf.path, &self.root, &self.files);
        self.open_file_choices(found, &format!("{r:?}"));
    }

    pub(super) fn toggle_header(&mut self) {
        let Some(buf) = self.code.buf.clone() else { return };
        self.sort_files();
        let found = files::counterparts(&buf.path, &self.root, &self.files);
        self.open_file_choices(found, "header/source counterpart");
    }

    fn open_file_choices(&mut self, found: Vec<PathBuf>, what: &str) {
        match found.len() {
            0 => self.toast(Level::Warn, format!("no file found for {what}")),
            1 => {
                self.open_path(&found[0], None, true);
            }
            _ => {
                let items = found
                    .iter()
                    .map(|p| PickItem {
                        label: self.rel(p),
                        detail: String::new(),
                        path: Some(p.clone()),
                        pos: None,
                        theme: None,
                        link_dest: None,
                        entry_idx: None,
                        site_idx: None,
                        matches: Vec::new(),
                    })
                    .collect::<Vec<_>>();
                self.overlay = Some(Overlay::Picker(Picker {
                    kind: PickerKind::Definitions,
                    title: format!("{} matches", items.len()),
                    input: String::new(),
                    all: items.clone(),
                    items,
                    sel: 0,
                    view_top: None,
                    req: 0,
                    busy: false,
                    preview_scroll: 0,
                    original_theme: None,
                    call_site_ctx: None,
                }));
            }
        }
    }

    // ----- context preview (Space p) ----------------------------------------------------

    pub(super) fn preview_touch(&mut self) {
        if self.layout.preview {
            self.preview.due = Some(Instant::now() + PREVIEW_DEBOUNCE);
        }
    }

    pub(super) fn update_preview(&mut self) {
        if !self.layout.preview {
            return;
        }
        let Some(buf) = self.code.buf.clone() else { return };
        let key = (buf.path.clone(), buf.rev, self.code.cur.line, self.code.cur.col);
        if self.preview.key.as_ref() == Some(&key) {
            return;
        }
        self.preview.key = Some(key.clone());
        self.preview.error = None;
        let Some((_, cands, _)) = self.definition_candidates(false) else {
            self.preview.target = None;
            self.cancel_lsp_preview();
            self.dirty = true;
            return;
        };
        self.preview.target = cands.first().map(|c| PreviewTarget {
            cand: c.clone(),
            provenance: Provenance::Heuristic,
            total: cands.len(),
        });
        if let Some(t) = self.preview.target.clone() {
            self.ensure_preview_buffer_async(t.cand.path);
        }
        self.dispatch_lsp_preview(key);
        self.dirty = true;
    }
}

/// Numeric local label reference (`1f`, `2b`) at the cursor.
pub(super) fn local_label_at(line: &str, col: usize) -> Option<(usize, usize)> {
    let bytes = line.as_bytes();
    // Start on a character boundary: the cursor may sit on a multi-byte character.
    let mut s = text::clamp_to_boundary(line, col.min(bytes.len().saturating_sub(1)));
    while s > 0 && bytes[s - 1].is_ascii_alphanumeric() {
        s -= 1;
    }
    let mut e = s;
    while e < bytes.len() && bytes[e].is_ascii_alphanumeric() {
        e += 1;
    }
    let tok = &line[s..e];
    (tok.len() >= 2
        && tok[..tok.len() - 1].bytes().all(|b| b.is_ascii_digit())
        && matches!(tok.as_bytes()[tok.len() - 1], b'f' | b'b'))
    .then_some((s, e))
}

/// True when `dest` carries an external/non-local URI scheme (`http://`, `https://`, `mailto:`,
/// `file://`, `javascript:`, `data:`, `C:`, etc.) or a protocol-relative URL (`//host/...`).
fn has_uri_scheme(dest: &str) -> bool {
    if dest.starts_with("//") {
        return true;
    }
    let prefix = dest.split(['/', '?', '#']).next().unwrap_or("");
    prefix.contains(':')
}

/// Decodes `%XX` UTF-8 sequences in a local Markdown link path or anchor, rejecting NUL and
/// control characters.
fn percent_decode_local(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    let decoded = String::from_utf8(out).ok()?;
    if decoded.chars().any(|c| c.is_control()) {
        return None;
    }
    Some(decoded)
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Lexically resolves `.` and `..` components without touching the filesystem.
fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}
