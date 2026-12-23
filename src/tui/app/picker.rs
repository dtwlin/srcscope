use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::graph::GraphCanvasState;
use super::{App, AppEvent, Focus, HitTarget, Level, Overlay};
use crate::index::arena;
use crate::nav::buffer::SourceBuffer;
use crate::tui::view::Cursor;

#[derive(Clone, Debug)]
pub struct PickItem {
    pub label: String,
    pub detail: String,
    pub path: Option<PathBuf>,
    pub pos: Option<(usize, usize)>,
    pub theme: Option<String>,
    pub link_dest: Option<String>,
    /// Index into `App::entries.displayed` when this row belongs to `PickerKind::EntryPoints`.
    pub entry_idx: Option<usize>,
    /// Index into `EntryHop::sites` when this row belongs to `PickerKind::CallSites`.
    pub site_idx: Option<usize>,
    pub matches: Vec<usize>,
}

/// Ownership and restore context for `PickerKind::CallSites`.
#[derive(Clone, Debug)]
pub struct CallSitePickerCtx {
    pub owner_token: u64,
    pub graph_req: u64,
    pub graph_gen: u64,
    pub route_idx: usize,
    pub hop_idx: usize,
    pub prior_canvas: Option<GraphCanvasState>,
    pub prior_focus: Focus,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickerKind {
    Files,
    Symbols,
    Outline,
    Definitions,
    Themes,
    MarkdownLinks,
    EntryPoints,
    CallSites,
}

pub struct Picker {
    pub kind: PickerKind,
    pub title: String,
    pub input: String,
    pub all: Vec<PickItem>,
    pub items: Vec<PickItem>,
    pub sel: usize,
    pub view_top: Option<usize>,
    pub req: u64,
    pub busy: bool,
    pub preview_scroll: isize,
    pub original_theme: Option<String>,
    pub call_site_ctx: Option<CallSitePickerCtx>,
}

/// The file shown in the picker's preview pane.
pub enum PreviewFile {
    Loading,
    Ready(Arc<SourceBuffer>),
    TooLarge,
    Failed(String),
}

pub struct PickerPreview {
    pub path: PathBuf,
    pub file: PreviewFile,
}

/// Largest file the picker preview loads; bigger files open with Enter.
const PREVIEW_LOAD_LIMIT: u64 = 1 << 20;

/// The picker preview's window over a file of `line_count` lines in a pane of `rows`:
/// the first line shown (a third of the pane above `target`, moved by `scroll`, kept
/// inside the file) and the range of `scroll` values that stay inside the file.
pub fn preview_window(target: Option<usize>, rows: usize, line_count: usize, scroll: isize) -> (usize, (isize, isize)) {
    let base = target.unwrap_or(0).saturating_sub(rows / 3) as isize;
    let last = line_count.saturating_sub(1) as isize;
    ((base + scroll).clamp(0, last) as usize, (-base, last - base))
}

/// Applies a preview scroll step, kept inside `range` when it is known.
pub(super) fn scroll_preview(scroll: isize, delta: isize, range: Option<(isize, isize)>) -> isize {
    match range {
        Some((lo, hi)) => (scroll + delta).clamp(lo, hi),
        None => scroll + delta,
    }
}

impl App {
    /// The `preview_scroll` values that keep the picker preview inside the selected file,
    /// from what is loaded now and the pane height of the last frame. `(0, 0)` while
    /// nothing scrollable is shown; `None` before the preview pane was drawn.
    pub(super) fn picker_preview_range(&self) -> Option<(isize, isize)> {
        let Some(Overlay::Picker(p)) = &self.overlay else { return None };
        let pane = self.hits.iter().rev().find(|r| r.target == HitTarget::PickerPreview)?;
        let rows = usize::from(pane.rect.height.saturating_sub(2));
        let Some(item) = p.items.get(p.sel) else { return Some((0, 0)) };
        let Some(path) = &item.path else { return Some((0, 0)) };
        let loaded = self.buffers.peek(path).or_else(|| match &self.picker_preview {
            Some(PickerPreview { path: p, file: PreviewFile::Ready(b) }) if p == path => Some(b.clone()),
            _ => None,
        });
        Some(match loaded {
            Some(b) if !b.binary => preview_window(item.pos.map(|(l, _)| l), rows, b.line_count(), 0).1,
            _ => (0, 0),
        })
    }

    /// Starts loading the file under the picker selection for the preview pane, off the
    /// UI thread. Rendering only reads what is already loaded.
    pub(super) fn sync_picker_preview(&mut self) {
        let wanted = match &self.overlay {
            Some(Overlay::Picker(p)) => p.items.get(p.sel).and_then(|i| i.path.clone()),
            _ => None,
        };
        let Some(path) = wanted else {
            self.picker_preview = None;
            return;
        };
        if self.buffers.peek(&path).is_some() || self.picker_preview.as_ref().is_some_and(|p| p.path == path) {
            return;
        }
        self.picker_preview = Some(PickerPreview { path: path.clone(), file: PreviewFile::Loading });
        let tx = self.tx.clone();
        self.pool.spawn(move || {
            let file = match std::fs::metadata(&path) {
                Ok(m) if m.len() > PREVIEW_LOAD_LIMIT => PreviewFile::TooLarge,
                _ => match SourceBuffer::load(&path) {
                    Ok(b) => PreviewFile::Ready(Arc::new(b)),
                    Err(e) => PreviewFile::Failed(e.to_string()),
                },
            };
            let _ = tx.send(AppEvent::PreviewLoaded { path, file });
        });
    }

    // ----- pickers -----------------------------------------------------------------------

    pub(super) fn open_picker(&mut self, kind: PickerKind) {
        let (title, all) = match kind {
            PickerKind::Files => {
                self.sort_files();
                (format!("Files ({})", self.files.len()), self.recent_files())
            }
            PickerKind::Symbols => (format!("Symbols ({})", self.arena.live_symbols()), Vec::new()),
            PickerKind::Outline => {
                let items = self
                    .outline()
                    .iter()
                    .map(|(d, s)| PickItem {
                        label: format!("{}{} {}", "  ".repeat(*d), s.kind.label(), s.name),
                        detail: format!(":{}", u64::from(s.line) + 1),
                        path: self.code.buf.as_ref().map(|b| b.path.clone()),
                        pos: Some((s.line as usize, s.col as usize)),
                        theme: None,
                        link_dest: None,
                        entry_idx: None,
                        site_idx: None,
                        matches: Vec::new(),
                    })
                    .collect();
                ("Outline".to_string(), items)
            }
            PickerKind::Themes => {
                let items = self
                    .available_themes()
                    .into_iter()
                    .map(|t| {
                        let detail = if t == self.theme.name { "active".into() } else { String::new() };
                        PickItem {
                            label: t.clone(),
                            detail,
                            path: None,
                            pos: None,
                            theme: Some(t),
                            link_dest: None,
                            entry_idx: None,
                            site_idx: None,
                            matches: Vec::new(),
                        }
                    })
                    .collect();
                ("Theme".to_string(), items)
            }
            PickerKind::MarkdownLinks => {
                if let Some(buf) = self.code.buf.clone()
                    && self.code.md_cache.rev() != buf.rev
                {
                    let theme = self.theme.clone();
                    let w = self.code.cols.max(8);
                    self.code.md_cache.update(&buf, w, self.theme_gen, &theme);
                }
                let links = self.code.md_cache.links();
                if links.is_empty() {
                    self.toast(Level::Info, "no links in this document".into());
                    return;
                }
                let items: Vec<PickItem> = links
                    .iter()
                    .map(|e| {
                        let label = crate::tui::render::clip(&e.label, 128);
                        let dest_clean = crate::tui::render::clip(&crate::text::sanitize_inline(&e.dest), 160);
                        PickItem {
                            label,
                            detail: format!("{dest_clean}  L{}", e.source_line + 1),
                            path: None,
                            pos: None,
                            theme: None,
                            link_dest: Some(e.dest.clone()),
                            entry_idx: None,
                            site_idx: None,
                            matches: Vec::new(),
                        }
                    })
                    .collect();
                (format!("Links ({})", items.len()), items)
            }
            PickerKind::Definitions | PickerKind::EntryPoints | PickerKind::CallSites => return,
        };
        let original_theme = (kind == PickerKind::Themes).then(|| self.theme.name.clone());
        self.overlay = Some(Overlay::Picker(Picker {
            kind,
            title,
            input: String::new(),
            items: all.clone(),
            all,
            sel: 0,
            view_top: None,
            req: 0,
            busy: false,
            preview_scroll: 0,
            original_theme,
            call_site_ctx: None,
        }));
        if kind == PickerKind::Symbols && self.arena.live_symbols() == 0 {
            let msg = if self.indexing() {
                "index is still building; symbols appear as files are indexed"
            } else {
                "no symbols indexed"
            };
            self.toast(Level::Info, msg.into());
        }
    }

    fn recent_files(&self) -> Vec<PickItem> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        let current = self.code.buf.as_ref().map(|b| b.path.clone());
        for loc in self.jumps.entries().iter().rev().chain(self.marks.values()) {
            if Some(&loc.path) != current.as_ref() && seen.insert(loc.path.clone()) {
                out.push(PickItem {
                    label: self.rel(&loc.path),
                    detail: "recent".into(),
                    path: Some(loc.path.clone()),
                    pos: None,
                    theme: None,
                    link_dest: None,
                    entry_idx: None,
                    site_idx: None,
                    matches: Vec::new(),
                });
            }
            if out.len() >= 20 {
                break;
            }
        }
        out
    }

    pub(super) fn picker_query_changed(&mut self) {
        let recent = self.recent_files();
        let Some(Overlay::Picker(p)) = &mut self.overlay else { return };
        p.sel = 0;
        p.view_top = None;
        p.preview_scroll = 0;
        let query = p.input.clone();
        match p.kind {
            PickerKind::Files | PickerKind::Symbols if !query.trim().is_empty() => {
                if let Some(c) = self.fuzzy_cancel.take() {
                    c.store(true, Ordering::Relaxed);
                }
                self.req += 1;
                let req = self.req;
                p.req = req;
                p.busy = true;
                let cancel = Arc::new(AtomicBool::new(false));
                self.fuzzy_cancel = Some(cancel.clone());
                let tx = self.tx.clone();
                let root = self.root.clone();
                if p.kind == PickerKind::Files {
                    let files = self.files.clone();
                    self.pool.spawn(move || {
                        let Some(hits) = arena::fuzzy_strings(&files, &query, 200, &cancel) else { return };
                        let items = hits
                            .into_iter()
                            .map(|(_, i)| {
                                let rel = files[i as usize].clone();
                                PickItem {
                                    matches: arena::match_positions(&rel, &query),
                                    label: rel.to_string(),
                                    detail: String::new(),
                                    path: Some(root.join(rel.as_ref())),
                                    pos: None,
                                    theme: None,
                                    link_dest: None,
                                    entry_idx: None,
                                    site_idx: None,
                                }
                            })
                            .collect();
                        let _ = tx.send(AppEvent::Picked { req, items });
                    });
                } else {
                    let snap = self.arena.snapshot();
                    self.pool.spawn(move || {
                        let Some(hits) = arena::fuzzy_symbols(&snap, &query, 200, &cancel) else { return };
                        let items = hits
                            .into_iter()
                            .filter_map(|h| {
                                let chunk = snap.chunks.get(h.item.chunk as usize)?;
                                let e = chunk.entries().get(h.item.entry as usize)?;
                                let file = snap.file(e.file_id)?;
                                let name = chunk.name(e);
                                let label = match chunk.owner(e) {
                                    Some(o) => format!("{o}::{name}"),
                                    None => name.to_string(),
                                };
                                Some(PickItem {
                                    matches: arena::match_positions(&label, &query),
                                    label,
                                    detail: format!("{} {}:{}", e.kind.label(), file.rel_path, u64::from(e.line) + 1),
                                    path: Some(root.join(file.rel_path.as_ref())),
                                    pos: Some((e.line as usize, e.col as usize)),
                                    theme: None,
                                    link_dest: None,
                                    entry_idx: None,
                                    site_idx: None,
                                })
                            })
                            .collect();
                        let _ = tx.send(AppEvent::Picked { req, items });
                    });
                }
            }
            PickerKind::Files | PickerKind::Symbols => {
                if let Some(c) = self.fuzzy_cancel.take() {
                    c.store(true, Ordering::Relaxed);
                }
                self.req += 1;
                p.req = self.req;
                p.items = if p.kind == PickerKind::Files { recent } else { Vec::new() };
                p.busy = false;
            }
            _ => {
                if query.is_empty() {
                    p.items = p.all.clone();
                } else {
                    let labels: Vec<String> =
                        p.all.iter().map(|i| format!("{} {}", i.label.trim_start(), i.detail)).collect();
                    let hits = arena::fuzzy_strings(&labels, &query, 500, &AtomicBool::new(false)).unwrap_or_default();
                    p.items = hits.into_iter().map(|(_, i)| p.all[i as usize].clone()).collect();
                }
            }
        }
        self.picker_preview_theme();
    }

    pub(super) fn picker_preview_theme(&mut self) {
        let name = match &self.overlay {
            Some(Overlay::Picker(p)) => p.items.get(p.sel).and_then(|i| i.theme.clone()),
            _ => None,
        };
        if let Some(name) = name {
            let (theme, _) = self.resolve_theme(&name);
            self.theme = theme;
            self.theme_gen += 1;
        }
    }

    pub(super) fn picker_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let preview_range = self.picker_preview_range();
        let Some(Overlay::Picker(p)) = &mut self.overlay else { return };
        let n = p.items.len();
        match key.code {
            KeyCode::Esc | KeyCode::Char('c') if key.code == KeyCode::Esc || ctrl => {
                let orig = p.original_theme.clone();
                let ctx = p.call_site_ctx.clone();
                self.overlay = ctx.as_ref().and_then(|c| c.prior_canvas).map(Overlay::GraphCanvas);
                if let Some(c) = ctx {
                    self.focus = c.prior_focus;
                }
                if let Some(t) = orig {
                    let (theme, _) = self.resolve_theme(&t);
                    self.theme = theme;
                    self.theme_gen += 1;
                }
                if let Some(c) = self.fuzzy_cancel.take() {
                    c.store(true, Ordering::Relaxed);
                }
                return;
            }
            KeyCode::Enter => return self.picker_accept(),
            KeyCode::Char('g') if ctrl && p.kind == PickerKind::EntryPoints => {
                return self.entry_flow_from_picker();
            }
            KeyCode::Char('x') if ctrl && p.kind == PickerKind::EntryPoints => {
                return self.unpin_selected_entry_in_picker();
            }
            KeyCode::Down | KeyCode::Tab => p.sel = (p.sel + 1).min(n.saturating_sub(1)),
            KeyCode::Up | KeyCode::BackTab => p.sel = p.sel.saturating_sub(1),
            KeyCode::Char('j' | 'n') if ctrl => p.sel = (p.sel + 1).min(n.saturating_sub(1)),
            KeyCode::Char('k' | 'p') if ctrl => p.sel = p.sel.saturating_sub(1),
            KeyCode::PageDown => p.sel = (p.sel + 10).min(n.saturating_sub(1)),
            KeyCode::PageUp => p.sel = p.sel.saturating_sub(10),
            KeyCode::Char('j') if alt => p.preview_scroll = scroll_preview(p.preview_scroll, 3, preview_range),
            KeyCode::Char('k') if alt => p.preview_scroll = scroll_preview(p.preview_scroll, -3, preview_range),
            KeyCode::Char('u') if ctrl => {
                p.input.clear();
                self.picker_query_changed();
                return;
            }
            KeyCode::Char('w') if ctrl => {
                // Delete the last word or path component, with any separators after it.
                let kept = p.input.trim_end_matches([' ', '/', ':']);
                let cut = kept.rfind([' ', '/', ':']).map(|i| i + 1).unwrap_or(0);
                p.input.truncate(cut);
                self.picker_query_changed();
                return;
            }
            KeyCode::Backspace => {
                p.input.pop();
                self.picker_query_changed();
                return;
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                p.input.push(c);
                self.picker_query_changed();
                return;
            }
            _ => return,
        }
        if !matches!(key.code, KeyCode::Char('j' | 'k') if alt) {
            p.view_top = None;
            p.preview_scroll = 0;
        }
        self.picker_preview_theme();
    }

    pub(super) fn picker_accept(&mut self) {
        let Some(Overlay::Picker(p)) = self.overlay.take() else { return };
        let Some(item) = p.items.get(p.sel).cloned() else {
            if let Some(ctx) = p.call_site_ctx {
                self.overlay = ctx.prior_canvas.map(Overlay::GraphCanvas);
                self.focus = ctx.prior_focus;
            }
            if let Some(orig) = p.original_theme {
                self.theme = self.resolve_theme(&orig).0;
                self.theme_gen += 1;
            }
            return;
        };
        if let Some(t) = item.theme {
            self.set_theme(&t);
            return;
        }
        if let Some(dest) = item.link_dest {
            self.follow_markdown_link(&dest);
            self.focus = Focus::Code;
            return;
        }
        if p.kind == PickerKind::EntryPoints {
            self.accept_entry_picker_item(&item);
            return;
        }
        if p.kind == PickerKind::CallSites {
            if let Some(ctx) = p.call_site_ctx {
                self.accept_call_site_picker_item(&ctx, &item);
            }
            return;
        }
        if let Some(path) = item.path {
            let at = item.pos.map(|(l, c)| Cursor::new(l, c));
            self.open_path(&path, at, true);
            self.center_if_offscreen();
            self.focus = Focus::Code;
            if p.kind == PickerKind::Definitions
                && let Some(a) = &mut self.alternates
            {
                a.idx = p.sel;
            }
        }
    }
}
