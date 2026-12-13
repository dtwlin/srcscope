//! Application state, event handling, and actions.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use regex::Regex;

use crate::config::Config;
use crate::editor::{self, EditorCommand};
use crate::index::arena::{self, Arena};
use crate::index::search::{self, Hit, SearchKind, SearchRequest, SearchResult};
use crate::index::store::Store;
use crate::index::walker::{IndexEvent, IndexService, IndexSettings, Parsers, Phase, extract_text};
use crate::intel::{self, Candidate, Provenance, Site};
use crate::model::{ExtractedImport, FileExtract, LanguageId, MacroRule};
use crate::nav::buffer::{BufferCache, DiskChange, SourceBuffer};
use crate::nav::files::{self, Reference};
use crate::nav::jump_stack::{Bookmarks, JumpStack, Location};
use crate::session::Session;
use crate::syntax::{asm, highlight};
use crate::text;
use crate::tui::keys::{Action, Align, KeyState, Motion, Resolved};
use crate::tui::theme::{ColorMode, THEME_NAMES, Theme};
use crate::tui::view::{self, Cursor};
use crate::workspace::{Target, rel_path};

const TOAST_TIME: Duration = Duration::from_secs(3);
const PREVIEW_DEBOUNCE: Duration = Duration::from_millis(150);
pub const WHICH_KEY_DELAY: Duration = Duration::from_millis(150);
/// Estimated memory budget for cached Tree-sitter parse trees (~48× source size).
const MAX_SYNTAX_BYTES: usize = 96 * 1024 * 1024;
/// Maximum number of cached parse results.
const MAX_SYNTAX_ENTRIES: usize = 64;

mod mouse;
pub use self::mouse::{HitTarget, Region};

pub enum AppEvent {
    Input(Event),
    Index(u64, IndexEvent),
    Parsed { path: PathBuf, info: Arc<SyntaxInfo> },
    Picked { req: u64, items: Vec<PickItem> },
    Searched { req: u64, tab: Tab, result: Result<SearchResult, String> },
    Compacted { index_gen: u64, arena: Box<Arena> },
    FilesSorted { index_gen: u64, count: usize, files: Vec<Arc<str>> },
}

enum ArenaDelta {
    Batch(Vec<crate::index::arena::FileUpdate>),
    Removed(Vec<u32>),
}

/// Parse results for one buffer revision.
pub struct SyntaxInfo {
    pub rev: u64,
    pub tree: Option<tree_sitter::Tree>,
    pub extract: FileExtract,
    pub asm: Option<(asm::Dialect, Vec<asm::LineState>)>,
    /// Workspace-relative files this file includes/imports.
    pub imported: HashSet<Arc<str>>,
    /// Estimated heap footprint (Tree-sitter trees are ~40–50× source length).
    pub approx_bytes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    Code,
    Sidebar,
    Drawer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SideTab {
    Files,
    Outline,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    References,
    Grep,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Info,
    Warn,
    Error,
}

pub struct Toast {
    pub text: String,
    pub level: Level,
    pub until: Instant,
}

#[derive(Default)]
pub struct CodeState {
    pub buf: Option<Arc<SourceBuffer>>,
    pub cur: Cursor,
    pub want_x: Option<usize>,
    pub top: usize,
    pub left: usize,
    pub visual: Option<(Cursor, bool)>,
    /// Content size from the last render.
    pub rows: usize,
    pub cols: usize,
}

pub struct LayoutState {
    pub sidebar: bool,
    pub side_tab: SideTab,
    pub sidebar_width: u16,
    pub drawer: bool,
    pub drawer_height: u16,
    pub preview: bool,
    pub zoom: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeRow {
    pub path: PathBuf,
    pub name: String,
    pub depth: usize,
    pub dir: bool,
    /// For a synthetic "… N more" row.
    pub more: usize,
}

#[derive(Default)]
pub struct FileTree {
    pub rows: Vec<TreeRow>,
    pub sel: usize,
    pub expanded: HashSet<PathBuf>,
}

#[derive(Default)]
pub struct ResultList {
    pub query: String,
    pub hits: Vec<Hit>,
    pub view: Vec<usize>,
    pub hidden: usize,
    pub sel: usize,
    pub filter: String,
    pub busy: bool,
    pub truncated: bool,
    pub error: Option<String>,
    pub req: u64,
}

impl ResultList {
    fn rebuild_view(&mut self, hide_comments: bool) {
        let (neg, needle) = match self.filter.strip_prefix('!') {
            Some(n) => (true, n),
            None => (false, self.filter.as_str()),
        };
        self.hidden = 0;
        self.view.clear();
        for (i, h) in self.hits.iter().enumerate() {
            if hide_comments && h.in_comment_or_string == Some(true) {
                self.hidden += 1;
                continue;
            }
            if !needle.is_empty() {
                let hit = h.rel_path.contains(needle) || h.text.contains(needle);
                if hit == neg {
                    continue;
                }
            }
            self.view.push(i);
        }
        self.sel = self.sel.min(self.view.len().saturating_sub(1));
    }

    pub fn selected(&self) -> Option<&Hit> {
        self.view.get(self.sel).and_then(|&i| self.hits.get(i))
    }
}

#[derive(Default)]
pub struct Drawer {
    pub tab: Option<Tab>,
    pub refs: ResultList,
    pub grep: ResultList,
}

impl Drawer {
    pub fn active(&self) -> Tab {
        self.tab.unwrap_or(Tab::References)
    }
    pub fn list(&self, tab: Tab) -> &ResultList {
        match tab {
            Tab::References => &self.refs,
            Tab::Grep => &self.grep,
        }
    }
    fn list_mut(&mut self, tab: Tab) -> &mut ResultList {
        match tab {
            Tab::References => &mut self.refs,
            Tab::Grep => &mut self.grep,
        }
    }
}

#[derive(Clone, Debug)]
pub struct PickItem {
    pub label: String,
    pub detail: String,
    pub path: Option<PathBuf>,
    pub pos: Option<(usize, usize)>,
    pub theme: Option<&'static str>,
    pub matches: Vec<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickerKind {
    Files,
    Symbols,
    Outline,
    Definitions,
    Themes,
}

pub struct Picker {
    pub kind: PickerKind,
    pub title: String,
    pub input: String,
    pub all: Vec<PickItem>,
    pub items: Vec<PickItem>,
    pub sel: usize,
    pub req: u64,
    pub busy: bool,
    pub preview_scroll: isize,
    pub original_theme: Option<&'static str>,
}

pub struct Hover {
    pub title: String,
    pub doc: Vec<String>,
    pub sig: Vec<String>,
    pub lang: LanguageId,
    pub scroll: usize,
    pub focused: bool,
}

pub enum Overlay {
    Picker(Picker),
    Hover(Hover),
    Help { scroll: usize },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptKind {
    Command,
    Search(bool),
    Grep,
    Filter,
}

pub struct Prompt {
    pub kind: PromptKind,
    pub text: String,
}

pub struct SearchState {
    pub pattern: String,
    pub re: Regex,
    pub forward: bool,
    pub rev: u64,
    pub matches: Vec<(usize, usize, usize)>,
    pub show: bool,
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
    pub key: Option<(PathBuf, usize, usize)>,
}

pub struct EditorRequest {
    pub cmd: EditorCommand,
    pub path: PathBuf,
}

/// Highlight spans for the visible window of the code view.
pub struct HlCache {
    pub rev: u64,
    pub has_syntax: bool,
    pub top: usize,
    pub rows: usize,
    pub lines: Vec<Vec<highlight::HlSpan>>,
}

pub struct App {
    pub root: PathBuf,
    pub cfg: Config,
    pub theme: Theme,
    pub color_mode: ColorMode,
    pub theme_gen: u64,
    tx: Sender<AppEvent>,
    pool: rayon::ThreadPool,
    index: Option<IndexService>,
    index_gen: u64,
    compact_pending: Option<Vec<ArenaDelta>>,
    pub index_read_only: bool,
    pub arena: Arena,
    pub files: Arc<Vec<Arc<str>>>,
    files_sorted: bool,
    pub buffers: BufferCache,
    pub syntax: HashMap<PathBuf, Arc<SyntaxInfo>>,
    syntax_lru: HashMap<PathBuf, u64>,
    syntax_clock: u64,
    syntax_bytes: usize,
    parsing: HashSet<(PathBuf, u64)>,
    pub code: CodeState,
    pub layout: LayoutState,
    pub focus: Focus,
    pub tree: FileTree,
    pub outline_sel: usize,
    pub drawer: Drawer,
    pub preview: PreviewState,
    pub overlay: Option<Overlay>,
    pub prompt: Option<Prompt>,
    pub keys: KeyState,
    pub jumps: JumpStack,
    pub marks: Bookmarks,
    pub alternates: Option<Alternates>,
    pub search: Option<SearchState>,
    pub toast: Option<Toast>,
    req: u64,
    fuzzy_cancel: Option<Arc<AtomicBool>>,
    search_cancel: Option<Arc<AtomicBool>>,
    macro_rules: Arc<Vec<MacroRule>>,
    editor_line: String,
    /// `None` without a state directory (no `$HOME`): sessions are not kept.
    session_path: Option<PathBuf>,
    data_dir: Option<PathBuf>,
    pub editor_request: Option<EditorRequest>,
    pub clipboard_request: Option<String>,
    pub index_summary: Option<String>,
    pub hl_cache: Option<HlCache>,
    /// Mouse support is on (`[ui] mouse`, `:mouse`).
    pub mouse: bool,
    /// Pending change of the terminal's mouse mode, applied by the run loop.
    pub mouse_request: Option<bool>,
    /// Clickable regions of the last frame, in drawing order (overlays last).
    pub hits: Vec<Region>,
    drag: Option<mouse::DragState>,
    drag_hint_shown: bool,
    pub dirty: bool,
    pub quit: bool,
}

pub struct AppOptions {
    pub target: Target,
    pub cfg: Config,
    pub config_error: Option<String>,
    pub editor: Option<String>,
    pub theme: Option<String>,
    pub reindex: bool,
    pub width: u16,
    /// Overrides the cache and state directories (tests).
    pub data_dir: Option<PathBuf>,
}

impl App {
    pub fn new(opts: AppOptions, tx: Sender<AppEvent>) -> App {
        let cfg = opts.cfg;
        let color_mode = ColorMode::detect(&cfg.ui.color_mode);
        let theme_name = opts.theme.clone().unwrap_or_else(|| cfg.ui.theme.clone());
        let (theme, theme_note) = Theme::named(&theme_name, color_mode);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(cfg.performance.interactive_threads())
            .thread_name(|i| format!("srcscope-ui-{i}"))
            // A panicking task (a parser bug on some file) is reported by the panic hook;
            // rayon's default handler would abort the process with the terminal in raw mode.
            .panic_handler(|_| {})
            .build()
            .expect("build interactive pool");
        let root = opts.target.root.clone();
        let session_path = match &opts.data_dir {
            Some(d) => Some(d.join("session.json")),
            None => Session::path_for(&root),
        };
        let editor_line = editor::editor_line(opts.editor.as_deref(), cfg.editor.command.as_deref());
        let macro_rules = Arc::new(cfg.index.macro_rules());
        let mut app = App {
            root,
            theme,
            color_mode,
            theme_gen: 0,
            tx,
            pool,
            index: None,
            index_gen: 0,
            compact_pending: None,
            index_read_only: false,
            arena: Arena::default(),
            files: Arc::new(Vec::new()),
            files_sorted: true,
            buffers: BufferCache::new(64 * 1024 * 1024),
            syntax: HashMap::new(),
            syntax_lru: HashMap::new(),
            syntax_clock: 0,
            syntax_bytes: 0,
            parsing: HashSet::new(),
            code: CodeState::default(),
            layout: LayoutState {
                sidebar: opts.width >= 115,
                side_tab: SideTab::Files,
                sidebar_width: 30,
                drawer: false,
                drawer_height: 12,
                preview: false,
                zoom: false,
            },
            focus: Focus::Code,
            tree: FileTree::default(),
            outline_sel: 0,
            drawer: Drawer::default(),
            preview: PreviewState::default(),
            overlay: None,
            prompt: None,
            keys: KeyState::default(),
            jumps: JumpStack::default(),
            marks: Bookmarks::new(),
            alternates: None,
            search: None,
            toast: None,
            req: 0,
            fuzzy_cancel: None,
            search_cancel: None,
            macro_rules,
            editor_line,
            session_path,
            data_dir: opts.data_dir.clone(),
            editor_request: None,
            clipboard_request: None,
            index_summary: None,
            hl_cache: None,
            mouse: cfg.ui.mouse,
            mouse_request: None,
            hits: Vec::new(),
            drag: None,
            drag_hint_shown: false,
            dirty: true,
            quit: false,
            cfg,
        };
        if let Some(note) = opts.config_error.or(theme_note) {
            app.toast(Level::Warn, note);
        }
        app.rebuild_tree();
        app.start_index(opts.reindex);
        app.open_initial(&opts.target);
        app
    }

    // ----- startup, index, session -------------------------------------------------

    /// Starts (or restarts) the background indexer. Returns `true` when a normal writable
    /// index started without emitting a warning or error toast.
    fn start_index(&mut self, wipe: bool) -> bool {
        if let Some(mut old) = self.index.take() {
            // Join completely so the old thread releases `index.lock` before we reopen the store.
            old.shutdown_and_join();
        }
        self.index_gen += 1;
        self.compact_pending = None;
        // Indexing a whole home directory or `/` is never intended (and can mean millions
        // of files); files can still be opened and browsed.
        let home = crate::config::home_dir().and_then(|h| h.canonicalize().ok());
        if self.root.parent().is_none() || home.as_deref() == Some(self.root.as_path()) {
            self.toast(
                Level::Warn,
                format!("not indexing {}: start srcscope inside a project directory", self.root.display()),
            );
            return false;
        }
        let conns = self.cfg.performance.sqlite_reader_conns();
        let opened = match &self.data_dir {
            Some(d) => Store::open_in_or_wipe(&d.join("index"), conns, wipe),
            None => Store::open_or_wipe(&self.root, conns, wipe),
        };
        let store = match opened {
            Ok(s) => s,
            Err(e) => {
                self.toast(Level::Error, format!("index disabled: {e:#}"));
                return false;
            }
        };
        if wipe && !store.read_only {
            let old = std::mem::take(&mut self.arena);
            if old.total_symbols() > 50_000 {
                drop_arena_async(old);
            }
            self.index_summary = None;
        }
        self.index_read_only = store.read_only;
        let normal = !store.read_only && !store.ephemeral;
        if store.read_only {
            self.toast(Level::Warn, "another srcscope owns this index; opened read-only".into());
        }
        if store.ephemeral {
            self.toast(Level::Warn, "cache directory unavailable: using a temporary index for this run".into());
        }
        let settings = IndexSettings {
            root: self.root.clone(),
            max_file_size: self.cfg.index.max_file_size_bytes,
            excludes: self.cfg.index.exclude.clone(),
            macro_rules: (*self.macro_rules).clone(),
            threads: self.cfg.performance.index_threads(),
        };
        let tx = self.tx.clone();
        let index_gen = self.index_gen;
        let notify: crate::index::walker::Notify = Arc::new(move |e| {
            let _ = tx.send(AppEvent::Index(index_gen, e));
        });
        self.files = Arc::new(Vec::new());
        self.files_sorted = true;
        self.index = Some(IndexService::start(settings, store, notify));
        normal
    }

    fn open_initial(&mut self, target: &Target) {
        let session = match &self.session_path {
            Some(p) => Session::load(p, &self.root),
            None => Session::default(),
        };
        self.marks = session.bookmarks.clone();
        self.jumps = session.jump_stack();
        if let Some(file) = &target.file {
            let line = target.line.map(|l| l - 1).unwrap_or(0);
            let col = target.col.map(|c| c - 1).unwrap_or(0);
            self.open_path(file, Some(Cursor::new(line, col)), false);
            if let Some(buf) = &self.code.buf {
                let text = buf.line(self.code.cur.line);
                // Command-line columns count characters; convert to a byte offset and clamp.
                let byte = text.char_indices().nth(col).map(|(i, _)| i).unwrap_or(text.len());
                self.code.cur = view::clamp(buf, Cursor::new(self.code.cur.line, byte));
            }
        } else if let Some(last) = session.last {
            self.open_path(&last.path.clone(), Some(Cursor::new(last.line, last.col)), false);
            self.code.top = last.top;
        }
    }

    pub fn save_session(&self) {
        let last = self.current_location();
        let s = Session {
            version: 1,
            last,
            bookmarks: self.marks.clone(),
            jumps: self.jumps.entries().to_vec(),
            jump_idx: self.jumps.index(),
        };
        if let Some(p) = &self.session_path {
            let _ = s.save(p, &self.root);
        }
    }

    pub fn shutdown(&mut self) {
        self.save_session();
        if let Some(c) = &self.search_cancel {
            c.store(true, Ordering::Relaxed);
        }
        if let Some(mut svc) = self.index.take() {
            svc.shutdown();
        }
    }

    pub fn index_progress(&self) -> Option<(Phase, usize, usize, usize)> {
        let svc = self.index.as_ref()?;
        let p = &svc.progress;
        Some((
            p.phase(),
            p.seen.load(Ordering::Relaxed),
            p.indexed.load(Ordering::Relaxed),
            p.unchanged.load(Ordering::Relaxed),
        ))
    }

    fn indexing(&self) -> bool {
        self.index_progress().is_some_and(|(p, ..)| matches!(p, Phase::Starting | Phase::Loading | Phase::Walking))
    }

    // ----- helpers -------------------------------------------------------------------

    pub fn toast(&mut self, level: Level, text: String) {
        self.toast = Some(Toast { text: text::sanitize_inline(&text), level, until: Instant::now() + TOAST_TIME });
        self.dirty = true;
    }

    fn next_req(&mut self) -> u64 {
        self.req += 1;
        self.req
    }

    pub fn rel(&self, path: &Path) -> String {
        rel_path(&self.root, path)
    }

    pub fn tab_width(&self) -> usize {
        self.cfg.ui.tab_width.clamp(1, 64)
    }

    pub fn current_location(&self) -> Option<Location> {
        let buf = self.code.buf.as_ref()?;
        Some(Location { path: buf.path.clone(), line: self.code.cur.line, col: self.code.cur.col, top: self.code.top })
    }

    pub fn syntax_for(&self, buf: &SourceBuffer) -> Option<&Arc<SyntaxInfo>> {
        self.syntax.get(&buf.path).filter(|s| s.rev == buf.rev)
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

    fn remove_syntax(&mut self, path: &Path) {
        if let Some(old) = self.syntax.remove(path) {
            self.syntax_bytes = self.syntax_bytes.saturating_sub(old.approx_bytes);
        }
        self.syntax_lru.remove(path);
    }

    fn insert_syntax(&mut self, path: PathBuf, info: Arc<SyntaxInfo>) {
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
        match self.buffers.get(path, &pins) {
            Ok(b) => {
                // The cached copy was stale (the file changed on disk): refresh its index
                // entry too, so `gd` into it lands on current lines.
                if cached_rev.is_some_and(|r| r != b.rev)
                    && let Some(svc) = &self.index
                {
                    svc.reindex(vec![b.path.clone()]);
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
                extract_text(buf.lang, &buf.text, &rules, &mut Parsers::default())
            } else {
                (None, FileExtract::default())
            };
            let asm_info = (buf.lang == LanguageId::Assembly && buf.parseable()).then(|| {
                let d = asm::detect_dialect(&buf.text);
                (d, highlight::asm_line_states(&buf, d))
            });
            let mut imported = HashSet::new();
            for imp in &extract.imports {
                if let Some(r) = import_reference(imp, buf.lang)
                    && let Some(p) = files::resolve(&r, &buf.path, &root, &files).into_iter().next()
                {
                    imported.insert(Arc::from(rel_path(&root, &p).as_str()));
                }
            }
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
            let info = Arc::new(SyntaxInfo { rev: buf.rev, tree, extract, asm: asm_info, imported, approx_bytes });
            let _ = tx.send(AppEvent::Parsed { path: buf.path.clone(), info });
        });
    }

    // ----- opening files and jumping -------------------------------------------------

    fn record_jump(&mut self) {
        if let Some(loc) = self.current_location() {
            self.jumps.push(loc);
        }
    }

    pub fn open_path(&mut self, path: &Path, at: Option<Cursor>, record: bool) {
        let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let Some(buf) = self.load_buffer(&path) else { return };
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
        }
        self.ensure_syntax(&buf);
        self.reveal_in_tree(&path);
        self.preview_touch();
        self.dirty = true;
    }

    fn goto_location(&mut self, loc: &Location) {
        self.open_path(&loc.path.clone(), Some(Cursor::new(loc.line, loc.col)), false);
    }

    fn jump_to(&mut self, path: &Path, line: usize, col: usize) {
        self.open_path(path, Some(Cursor::new(line, col)), true);
        self.center_if_offscreen();
    }

    fn center_if_offscreen(&mut self) {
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
                    self.search_refresh();
                    self.toast(Level::Info, format!("reloaded {}", self.rel(&buf.path)));
                }
            }
        }
    }

    // ----- events ----------------------------------------------------------------------

    pub fn handle_event(&mut self, ev: AppEvent) {
        match ev {
            AppEvent::Input(Event::Key(k)) if k.kind != KeyEventKind::Release => self.handle_key(k),
            AppEvent::Input(Event::Resize(..)) => self.dirty = true,
            AppEvent::Input(Event::FocusGained) => self.reload_active(false),
            AppEvent::Input(Event::Paste(s)) => self.handle_paste(&s),
            AppEvent::Input(Event::Mouse(m)) => self.handle_mouse(m),
            AppEvent::Input(_) => {}
            AppEvent::Index(index_gen, e) => {
                if index_gen == self.index_gen {
                    self.handle_index(e);
                }
            }
            AppEvent::Parsed { path, info } => {
                self.parsing.remove(&(path.clone(), info.rev));
                if self.buffers.peek(&path).is_none_or(|b| b.rev == info.rev) {
                    self.insert_syntax(path, info);
                }
                self.dirty = true;
            }
            AppEvent::Picked { req, items } => {
                if let Some(Overlay::Picker(p)) = &mut self.overlay
                    && p.req == req
                {
                    p.items = items;
                    p.sel = 0;
                    p.busy = false;
                    p.preview_scroll = 0;
                    self.dirty = true;
                }
            }
            AppEvent::Searched { req, tab, result } => self.handle_search_result(req, tab, result),
            AppEvent::Compacted { index_gen, mut arena } => {
                if index_gen == self.index_gen
                    && let Some(deltas) = self.compact_pending.take()
                {
                    for d in deltas {
                        match d {
                            ArenaDelta::Batch(u) => arena.apply(u),
                            ArenaDelta::Removed(ids) => arena.remove(&ids),
                        }
                    }
                    let old = std::mem::replace(&mut self.arena, *arena);
                    drop_arena_async(old);
                    self.dirty = true;
                } else if arena.total_symbols() > 50_000 {
                    drop_arena_async(*arena);
                }
            }
            AppEvent::FilesSorted { index_gen, count, files } => {
                if index_gen == self.index_gen && !self.files_sorted && self.files.len() == count {
                    self.files = Arc::new(files);
                    self.files_sorted = true;
                }
            }
        }
    }

    fn handle_index(&mut self, e: IndexEvent) {
        match e {
            IndexEvent::Loaded(arena) => {
                let old = std::mem::replace(&mut self.arena, *arena);
                if old.total_symbols() > 50_000 {
                    drop_arena_async(old);
                }
                self.compact_pending = None;
            }
            IndexEvent::Batch(u) => {
                if let Some(pending) = &mut self.compact_pending {
                    pending.push(ArenaDelta::Batch(u.clone()));
                }
                self.arena.apply(u);
            }
            IndexEvent::Removed(ids) => {
                if let Some(pending) = &mut self.compact_pending {
                    pending.push(ArenaDelta::Removed(ids.clone()));
                }
                self.arena.remove(&ids);
            }
            IndexEvent::Files(list) => {
                Arc::make_mut(&mut self.files).extend(list);
                self.files_sorted = false;
            }
            IndexEvent::Done { indexed, unchanged, removed, elapsed } => {
                if !self.files_sorted && self.files.len() > 20_000 {
                    let files = self.files.clone();
                    let count = files.len();
                    let index_gen = self.index_gen;
                    let tx = self.tx.clone();
                    let _ = std::thread::Builder::new().name("srcscope-sort".into()).spawn(move || {
                        crate::util::lower_thread_priority();
                        let mut v = (*files).clone();
                        v.sort_unstable();
                        v.dedup();
                        let _ = tx.send(AppEvent::FilesSorted { index_gen, count, files: v });
                    });
                } else {
                    self.sort_files();
                }
                if self.arena.needs_compaction() && self.compact_pending.is_none() {
                    let snap = self.arena.snapshot();
                    let index_gen = self.index_gen;
                    let tx = self.tx.clone();
                    let spawned = std::thread::Builder::new().name("srcscope-compact".into()).spawn(move || {
                        crate::util::lower_thread_priority();
                        let arena = Arena::from_snapshot(&snap);
                        let _ = tx.send(AppEvent::Compacted { index_gen, arena: Box::new(arena) });
                    });
                    if spawned.is_ok() {
                        self.compact_pending = Some(Vec::new());
                    }
                } else {
                    // Hand memory freed by the indexer's short-lived data back to the OS
                    // (off the UI thread; trimming a large heap takes a few milliseconds).
                    let _ = std::thread::Builder::new()
                        .name("srcscope-trim".into())
                        .spawn(crate::util::release_free_memory);
                }
                self.index_summary = Some(format!(
                    "indexed {} files ({indexed} parsed, {unchanged} unchanged, {removed} removed) in {:.1}s",
                    self.arena.live_files(),
                    elapsed.as_secs_f32()
                ));
                // Re-resolve imports of the open file now that the file list is complete.
                if let Some(buf) = self.code.buf.clone() {
                    self.remove_syntax(&buf.path);
                    self.ensure_syntax(&buf);
                }
            }
            IndexEvent::Error(msg) => self.toast(Level::Error, msg),
        }
        self.dirty = true;
    }

    fn sort_files(&mut self) {
        if !self.files_sorted {
            let f = Arc::make_mut(&mut self.files);
            f.sort_unstable();
            f.dedup();
            self.files_sorted = true;
        }
    }

    /// Timers: toasts, which-key, preview debounce. Returns true when a redraw is needed.
    pub fn tick(&mut self) {
        let now = Instant::now();
        let background_panic = crate::tui::terminal::BACKGROUND_PANIC.lock().ok().and_then(|mut s| s.take());
        if let Some(msg) = background_panic {
            self.toast(Level::Error, format!("internal error (please report): {msg}"));
        }
        if self.toast.as_ref().is_some_and(|t| t.until <= now) {
            self.toast = None;
            self.dirty = true;
        }
        if self.keys.since.is_some_and(|s| now.duration_since(s) >= WHICH_KEY_DELAY) && !self.keys.pending.is_empty() {
            self.dirty = true;
        }
        if self.preview.due.is_some_and(|d| d <= now) {
            self.preview.due = None;
            self.update_preview();
        }
        if self.indexing() {
            self.dirty = true;
        }
    }

    /// How long the event loop may sleep. Capped at 100ms so termination signals restore
    /// the terminal promptly even when idle.
    pub fn poll_timeout(&self) -> Duration {
        let mut t = Duration::from_millis(100);
        let now = Instant::now();
        for deadline in
            [self.preview.due, self.toast.as_ref().map(|t| t.until), self.keys.since.map(|s| s + WHICH_KEY_DELAY)]
                .into_iter()
                .flatten()
        {
            t = t.min(deadline.saturating_duration_since(now));
        }
        t.max(Duration::from_millis(5))
    }

    fn handle_paste(&mut self, s: &str) {
        const MAX_PASTE_BYTES: usize = 512;
        let first = s.lines().next().unwrap_or("");
        if let Some(p) = &mut self.prompt {
            let avail = MAX_PASTE_BYTES.saturating_sub(p.text.len());
            if avail > 0 {
                p.text.push_str(crate::util::truncate_on_char_boundary(first, avail));
            }
            if p.kind == PromptKind::Filter {
                let text = p.text.clone();
                self.apply_filter(text);
            }
        } else if let Some(Overlay::Picker(p)) = &mut self.overlay {
            let avail = MAX_PASTE_BYTES.saturating_sub(p.input.len());
            if avail > 0 {
                p.input.push_str(crate::util::truncate_on_char_boundary(first, avail));
                self.picker_query_changed();
            }
        }
        self.dirty = true;
    }

    // ----- key dispatch ----------------------------------------------------------------

    pub fn handle_key(&mut self, key: KeyEvent) {
        self.dirty = true;
        if self.prompt.is_some() {
            return self.prompt_key(key);
        }
        match &self.overlay {
            Some(Overlay::Picker(_)) => return self.picker_key(key),
            Some(Overlay::Help { .. }) => return self.help_key(key),
            Some(Overlay::Hover(h)) if h.focused => return self.hover_key(key),
            Some(Overlay::Hover(_)) => {
                let is_k = key.code == KeyCode::Char('K') && self.keys.is_idle();
                if !is_k {
                    self.overlay = None;
                }
                if key.code == KeyCode::Esc {
                    return;
                }
            }
            None => {}
        }
        if self.keys.is_idle() {
            if self.code.visual.is_some() && self.focus == Focus::Code && key.code == KeyCode::Char('y') {
                return self.do_action(Action::Yank, None);
            }
            let handled = match self.focus {
                Focus::Drawer if self.layout.drawer => self.drawer_key(key),
                Focus::Sidebar if self.layout.sidebar => self.sidebar_key(key),
                _ => false,
            };
            if handled {
                return;
            }
        }
        match self.keys.feed(&key) {
            Resolved::Pending => {}
            Resolved::Unknown(seq) => self.toast(Level::Info, format!("no binding for {seq} — press F1 for help")),
            Resolved::Action(a, count) => {
                if self.focus != Focus::Code && is_code_action(&a) {
                    self.focus = Focus::Code;
                }
                self.do_action(a, count);
            }
        }
    }

    fn do_action(&mut self, action: Action, count: Option<usize>) {
        let n = count.unwrap_or(1);
        match action {
            Action::Move(m) => self.motion(m, count),
            Action::Align(a) => {
                let rows = self.code.rows.max(1);
                let line = self.code.cur.line;
                self.code.top = match a {
                    Align::Center => line.saturating_sub(rows / 2),
                    Align::Top => line,
                    Align::Bottom => line.saturating_sub(rows.saturating_sub(1)),
                };
            }
            Action::Definition => self.goto_definition(false),
            Action::Declaration => self.goto_definition(true),
            Action::Alternates => self.show_alternates(),
            Action::OpenReference => self.open_reference(),
            Action::ToggleHeader => self.toggle_header(),
            Action::References => self.find_references(),
            Action::Hover => self.hover(),
            Action::JumpBack => {
                if let Some(cur) = self.current_location() {
                    match self.jumps.back(cur) {
                        Some(loc) => self.goto_location(&loc),
                        None => self.toast(Level::Info, "at the oldest jump".into()),
                    }
                }
            }
            Action::JumpForward => match self.jumps.forward() {
                Some(loc) => self.goto_location(&loc),
                None => self.toast(Level::Info, "at the newest jump".into()),
            },
            Action::SetMark(c) => {
                if let Some(loc) = self.current_location() {
                    self.marks.insert(c, loc);
                    self.toast(Level::Info, format!("bookmark '{c}' set"));
                }
            }
            Action::GotoMark(c) => match self.marks.get(&c).cloned() {
                Some(loc) => {
                    self.record_jump();
                    self.goto_location(&loc);
                    self.center_if_offscreen();
                }
                None => self.toast(Level::Warn, format!("bookmark '{c}' is not set")),
            },
            Action::NextHit => self.step_hit(1),
            Action::PrevHit => self.step_hit(-1),
            Action::SearchPrompt(fwd) => {
                self.prompt = Some(Prompt { kind: PromptKind::Search(fwd), text: String::new() })
            }
            Action::SearchNext => self.search_step(true, n),
            Action::SearchPrev => self.search_step(false, n),
            Action::SearchWord(fwd) => self.search_word(fwd),
            Action::FindFile => self.open_picker(PickerKind::Files),
            Action::FindSymbol => self.open_picker(PickerKind::Symbols),
            Action::FindOutline => self.open_picker(PickerKind::Outline),
            Action::ThemePicker => self.open_picker(PickerKind::Themes),
            Action::GrepPrompt => self.prompt = Some(Prompt { kind: PromptKind::Grep, text: String::new() }),
            Action::Visual(linewise) => {
                self.code.visual = match self.code.visual {
                    Some((_, lw)) if lw == linewise => None,
                    Some((a, _)) => Some((a, linewise)),
                    None => Some((self.code.cur, linewise)),
                }
            }
            Action::YankLine => self.yank_lines(n),
            Action::Yank => self.yank_selection(),
            Action::FocusPane(p) => self.focus_pane(p),
            Action::FocusDir(d) => self.focus_dir(d),
            Action::FocusCycle => self.focus_cycle(),
            Action::Zoom => self.layout.zoom = !self.layout.zoom,
            Action::Resize(c) => match c {
                '<' => self.layout.sidebar_width = self.layout.sidebar_width.saturating_sub(4).max(16),
                '>' => self.layout.sidebar_width = (self.layout.sidebar_width + 4).min(80),
                '+' => self.layout.drawer_height = (self.layout.drawer_height + 2).min(60),
                _ => self.layout.drawer_height = self.layout.drawer_height.saturating_sub(2).max(5),
            },
            Action::ToggleFiles => self.toggle_sidebar(SideTab::Files),
            Action::ToggleOutline => self.toggle_sidebar(SideTab::Outline),
            Action::TogglePreview => {
                self.layout.preview = !self.layout.preview;
                if self.layout.preview {
                    self.preview.key = None;
                    self.update_preview();
                }
            }
            Action::Edit => self.request_editor(),
            Action::Command => self.prompt = Some(Prompt { kind: PromptKind::Command, text: String::new() }),
            Action::Help => self.overlay = Some(Overlay::Help { scroll: 0 }),
            Action::Quit => self.quit = true,
            Action::CloseOrHint => {
                if self.layout.drawer {
                    self.layout.drawer = false;
                    self.focus = Focus::Code;
                } else if self.layout.preview {
                    self.layout.preview = false;
                } else {
                    self.toast(Level::Info, "read-only viewer: press :q or ZQ to quit".into());
                }
            }
            Action::Escape => {
                if self.code.visual.is_some() {
                    self.code.visual = None;
                } else if self.search.as_ref().is_some_and(|s| s.show) {
                    if let Some(s) = &mut self.search {
                        s.show = false;
                    }
                } else {
                    self.focus = Focus::Code;
                }
            }
            Action::Cancel => {
                self.cancel_jobs();
                self.code.visual = None;
                self.focus = Focus::Code;
            }
            Action::Later(what, m) => {
                self.toast(Level::Info, format!("{what} arrives in milestone {m}; not in this build"))
            }
        }
        self.preview_touch();
    }

    fn cancel_jobs(&mut self) {
        for c in [self.fuzzy_cancel.take(), self.search_cancel.take()].into_iter().flatten() {
            c.store(true, Ordering::Relaxed);
        }
        self.drawer.refs.busy = false;
        self.drawer.grep.busy = false;
    }

    // ----- motions ---------------------------------------------------------------------

    fn motion(&mut self, m: Motion, count: Option<usize>) {
        let Some(buf) = self.code.buf.clone() else { return };
        let n = count.unwrap_or(1);
        let tab = self.tab_width();
        let c = self.code.cur;
        let rows = self.code.rows.max(1);
        let mut keep_x = None;
        let want_x = |code: &CodeState| code.want_x.unwrap_or_else(|| buf.display_col(c.line, c.col, tab));
        let new = match m {
            Motion::Left => view::left(&buf, c, n),
            Motion::Right => view::right(&buf, c, n),
            Motion::Up => {
                let wx = want_x(&self.code);
                keep_x = Some(wx);
                view::vertical(&buf, c, -(n as isize), wx, tab)
            }
            Motion::Down => {
                let wx = want_x(&self.code);
                keep_x = Some(wx);
                view::vertical(&buf, c, n as isize, wx, tab)
            }
            Motion::WordFwd(big) => repeat_until_fixed(c, n, |c| view::word_fwd(&buf, c, big)),
            Motion::WordBack(big) => repeat_until_fixed(c, n, |c| view::word_back(&buf, c, big)),
            Motion::WordEnd(big) => repeat_until_fixed(c, n, |c| view::word_end(&buf, c, big)),
            Motion::LineStart => Cursor::new(c.line, 0),
            Motion::FirstNonBlank => Cursor::new(c.line, view::first_non_blank(&buf, c.line)),
            Motion::LineEnd => {
                let line = (c.line + n - 1).min(buf.line_count() - 1);
                Cursor::new(line, view::line_end(&buf, line))
            }
            Motion::Top | Motion::Bottom => {
                let line = match (m, count) {
                    (_, Some(l)) => l.saturating_sub(1),
                    (Motion::Top, None) => 0,
                    _ => buf.line_count() - 1,
                };
                self.record_jump();
                Cursor::new(line, view::first_non_blank(&buf, line.min(buf.line_count() - 1)))
            }
            Motion::MatchBracket => match view::match_bracket(&buf, c) {
                Some(p) => p,
                None => c,
            },
            Motion::PrevSymbol | Motion::NextSymbol => {
                // The n-th definition start after (before) the cursor line, clamped to the
                // last (first) one, found by binary search so large counts stay cheap.
                let starts = self.symbol_lines(&buf);
                let line = if m == Motion::NextSymbol {
                    let i = starts.partition_point(|&l| l <= c.line);
                    if i >= starts.len() {
                        c.line
                    } else {
                        starts[i.saturating_add(n.saturating_sub(1)).min(starts.len() - 1)]
                    }
                } else {
                    let i = starts.partition_point(|&l| l < c.line);
                    if i == 0 { c.line } else { starts[i.saturating_sub(n)] }
                };
                Cursor::new(line, view::first_non_blank(&buf, line))
            }
            Motion::PrevParagraph => Cursor::new(repeat_until_fixed(c.line, n, |l| view::paragraph(&buf, l, false)), 0),
            Motion::NextParagraph => Cursor::new(repeat_until_fixed(c.line, n, |l| view::paragraph(&buf, l, true)), 0),
            Motion::HalfDown | Motion::HalfUp | Motion::PageDown | Motion::PageUp => {
                let wx = want_x(&self.code);
                keep_x = Some(wx);
                let amount = match m {
                    Motion::HalfDown | Motion::HalfUp => (rows / 2).max(1),
                    _ => rows.saturating_sub(2).max(1),
                } * n;
                let delta =
                    if matches!(m, Motion::HalfDown | Motion::PageDown) { amount as isize } else { -(amount as isize) };
                let max_top = buf.line_count().saturating_sub(1);
                self.code.top = (self.code.top as isize + delta).clamp(0, max_top as isize) as usize;
                view::vertical(&buf, c, delta, wx, tab)
            }
        };
        self.code.cur = view::clamp(&buf, new);
        self.code.want_x = keep_x;
    }

    fn symbol_lines(&self, buf: &SourceBuffer) -> Vec<usize> {
        let mut v: Vec<usize> = self
            .syntax_for(buf)
            .map(|s| {
                s.extract
                    .symbols
                    .iter()
                    .filter(|s| s.kind != crate::model::SymbolKind::Field)
                    .map(|s| s.start_line as usize)
                    .collect()
            })
            .unwrap_or_default();
        v.sort_unstable();
        v.dedup();
        v
    }

    /// Keeps the cursor inside the viewport (called before drawing).
    pub fn scroll_to_cursor(&mut self, rows: usize, cols: usize) {
        self.code.rows = rows;
        self.code.cols = cols;
        let Some(buf) = &self.code.buf else { return };
        let line = self.code.cur.line;
        let rows = rows.max(1);
        let max_top = buf.line_count().saturating_sub(1);
        self.code.top = self.code.top.min(max_top);
        if line < self.code.top {
            self.code.top = line;
        } else if line >= self.code.top + rows {
            self.code.top = line + 1 - rows;
        }
        let x = buf.display_col(line, self.code.cur.col, self.tab_width());
        let cols = cols.max(1);
        if x < self.code.left {
            self.code.left = x.saturating_sub(4);
        } else if x >= self.code.left + cols {
            self.code.left = x + 8 - cols.min(x + 8);
        }
    }

    // ----- code intelligence -----------------------------------------------------------

    fn ident_under_cursor(&self) -> Option<(Arc<SourceBuffer>, usize, usize)> {
        let buf = self.code.buf.clone()?;
        let (s, e) = text::ident_at(buf.line(self.code.cur.line), self.code.cur.col, buf.lang)?;
        Some((buf, s, e))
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

    fn goto_definition(&mut self, want_decl: bool) {
        let Some(buf) = self.code.buf.clone() else { return };
        let line = buf.line(self.code.cur.line).to_string();
        if buf.lang == LanguageId::Assembly
            && let Some((s, e)) = text::ident_at(&line, self.code.cur.col, LanguageId::Assembly)
                .or_else(|| local_label_at(&line, self.code.cur.col))
        {
            let lines: Vec<&str> = (0..buf.line_count()).map(|i| buf.line(i)).collect();
            if let Some((l, c)) = asm::resolve_local_label(&lines, self.code.cur.line, &line[s..e]) {
                self.jump_to(&buf.path.clone(), l, c);
                self.toast(Level::Info, Provenance::LocalLabel.label().into());
                return;
            }
        }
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

    fn show_alternates(&mut self) {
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
            req: 0,
            busy: false,
            preview_scroll: 0,
            original_theme: None,
        }));
    }

    fn hover(&mut self) {
        if let Some(Overlay::Hover(h)) = &mut self.overlay {
            h.focused = true;
            return;
        }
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

    fn find_references(&mut self) {
        let Some((buf, s, e)) = self.ident_under_cursor() else {
            return self.toast(Level::Info, "no identifier under the cursor".into());
        };
        let name = buf.line(self.code.cur.line)[s..e].to_string();
        self.start_search(Tab::References, SearchKind::Word(name));
    }

    fn start_search(&mut self, tab: Tab, kind: SearchKind) {
        if let Some(c) = self.search_cancel.take() {
            c.store(true, Ordering::Relaxed);
        }
        self.drawer.refs.busy = false;
        self.drawer.grep.busy = false;
        let req = self.next_req();
        let query = match &kind {
            SearchKind::Word(w) | SearchKind::Regex(w) => w.clone(),
        };
        let list = self.drawer.list_mut(tab);
        *list = ResultList { query, busy: true, req, ..Default::default() };
        self.drawer.tab = Some(tab);
        self.layout.drawer = true;
        self.focus = Focus::Drawer;
        let cancel = Arc::new(AtomicBool::new(false));
        self.search_cancel = Some(cancel.clone());
        let request = SearchRequest {
            root: self.root.clone(),
            kind,
            excludes: self.cfg.index.exclude.clone(),
            threads: self.cfg.performance.grep_threads(),
            max_total: 2000,
            max_per_file: 50,
        };
        let tx = self.tx.clone();
        let max_bytes = self.cfg.index.max_file_size_bytes;
        let _ = std::thread::Builder::new().name("srcscope-search".into()).spawn(move || {
            let mut result = search::search(&request, &cancel);
            if tab == Tab::References
                && let Ok(r) = &mut result
            {
                search::classify_hits(&request.root, &mut r.hits, 150, max_bytes, Duration::from_millis(400), &cancel);
            }
            if !cancel.load(Ordering::Relaxed) {
                let _ = tx.send(AppEvent::Searched { req, tab, result });
            }
        });
    }

    fn handle_search_result(&mut self, req: u64, tab: Tab, result: Result<SearchResult, String>) {
        let list = self.drawer.list_mut(tab);
        if list.req != req {
            return;
        }
        list.busy = false;
        match result {
            Ok(r) => {
                list.hits = r.hits;
                list.truncated = r.truncated;
                list.sel = 0;
                list.rebuild_view(tab == Tab::References);
            }
            Err(e) => list.error = Some(e),
        }
        self.dirty = true;
    }

    fn step_hit(&mut self, delta: isize) {
        let tab = self.drawer.active();
        let list = self.drawer.list_mut(tab);
        if list.view.is_empty() {
            return self.toast(Level::Info, "no results in the drawer".into());
        }
        let len = list.view.len() as isize;
        list.sel = ((list.sel as isize + delta).rem_euclid(len)) as usize;
        self.layout.drawer = true;
        self.open_selected_hit(false);
    }

    fn open_selected_hit(&mut self, focus_code: bool) {
        let tab = self.drawer.active();
        let Some(hit) = self.drawer.list(tab).selected().cloned() else { return };
        let path = self.root.join(hit.rel_path.as_ref());
        self.jump_to(&path, hit.line as usize, hit.col as usize);
        if focus_code {
            self.focus = Focus::Code;
        }
    }

    fn open_reference(&mut self) {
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

    fn toggle_header(&mut self) {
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
                    req: 0,
                    busy: false,
                    preview_scroll: 0,
                    original_theme: None,
                }));
            }
        }
    }

    // ----- context preview (Space p) ----------------------------------------------------

    fn preview_touch(&mut self) {
        if self.layout.preview {
            self.preview.due = Some(Instant::now() + PREVIEW_DEBOUNCE);
        }
    }

    fn update_preview(&mut self) {
        if !self.layout.preview {
            return;
        }
        let Some(buf) = self.code.buf.clone() else { return };
        let key = (buf.path.clone(), self.code.cur.line, self.code.cur.col);
        if self.preview.key.as_ref() == Some(&key) {
            return;
        }
        self.preview.key = Some(key);
        let Some((_, cands, _)) = self.definition_candidates(false) else {
            self.preview.target = None;
            self.dirty = true;
            return;
        };
        self.preview.target = cands.first().map(|c| PreviewTarget {
            cand: c.clone(),
            provenance: Provenance::Heuristic,
            total: cands.len(),
        });
        if let Some(t) = self.preview.target.clone()
            && let Some(b) = self.load_buffer(&t.cand.path)
        {
            self.ensure_syntax(&b);
        }
        self.dirty = true;
    }

    // ----- in-file search --------------------------------------------------------------

    fn set_search(&mut self, pattern: &str, forward: bool, literal_word: bool) {
        let src = if literal_word { format!(r"\b{}\b", regex::escape(pattern)) } else { pattern.to_string() };
        let smart =
            if !literal_word && !pattern.chars().any(|c| c.is_uppercase()) { format!("(?i){src}") } else { src };
        match Regex::new(&smart) {
            Ok(re) => {
                self.search = Some(SearchState {
                    pattern: pattern.to_string(),
                    re,
                    forward,
                    rev: 0,
                    matches: Vec::new(),
                    show: true,
                });
                self.search_refresh();
                self.search_step(true, 1);
            }
            Err(e) => {
                self.toast(Level::Error, format!("invalid pattern: {}", e.to_string().lines().last().unwrap_or("")))
            }
        }
    }

    fn search_refresh(&mut self) {
        let (Some(buf), Some(s)) = (self.code.buf.clone(), self.search.as_mut()) else { return };
        if s.rev == buf.rev {
            return;
        }
        s.rev = buf.rev;
        s.matches.clear();
        for m in s.re.find_iter(&buf.text).take(100_000) {
            if m.start() == m.end() {
                continue;
            }
            let line = buf.line_of_byte(m.start());
            let ls = buf.line_start(line);
            let le = buf.line_end(line);
            // A match can start on the line break (`\s+`, `\n`); keep the position on a
            // character so the cursor stays valid. Matches stay sorted by (line, col).
            let col = view::clamp(&buf, Cursor::new(line, m.start() - ls)).col;
            s.matches.push((line, col, (m.end().min(le) - ls).max(col)));
        }
    }

    fn search_step(&mut self, same_dir: bool, n: usize) {
        self.search_refresh();
        let Some(s) = &mut self.search else {
            return self.toast(Level::Info, "no previous search".into());
        };
        s.show = true;
        if s.matches.is_empty() {
            let p = s.pattern.clone();
            return self.toast(Level::Warn, format!("pattern not found: {p}"));
        }
        let forward = if same_dir { s.forward } else { !s.forward };
        let cur = (self.code.cur.line, self.code.cur.col);
        // The n-th match after (or before) the cursor, wrapping around, computed directly so
        // a large count (`99999n`) costs the same as a single step.
        let len = s.matches.len();
        let n = n.max(1);
        let (i, wrapped) = if forward {
            let first = s.matches.partition_point(|m| (m.0, m.1) <= cur);
            let k = first + n - 1;
            (k % len, k >= len)
        } else {
            let before = s.matches.partition_point(|m| (m.0, m.1) < cur) as isize;
            let k = before - n.min(isize::MAX as usize) as isize;
            (k.rem_euclid(len as isize) as usize, k < 0)
        };
        let (line, col, _) = s.matches[i];
        let total = len;
        self.record_jump();
        let buf = self.code.buf.clone();
        self.code.cur = match &buf {
            Some(b) => view::clamp(b, Cursor::new(line, col)),
            None => Cursor::new(line, col),
        };
        self.center_if_offscreen();
        let wrap = if wrapped { if forward { " — wrapped to top" } else { " — wrapped to bottom" } } else { "" };
        self.toast(Level::Info, format!("[{}/{total}]{wrap}", i + 1));
    }

    fn search_word(&mut self, forward: bool) {
        let Some((buf, s, e)) = self.ident_under_cursor() else { return };
        let word = buf.line(self.code.cur.line)[s..e].to_string();
        if !forward {
            // Position at the word's start so `#` pressed mid-word jumps to the previous
            // occurrence rather than landing on the start of the current word.
            self.code.cur.col = s;
        }
        self.set_search(&word, forward, true);
    }

    /// 1-based index of the match under the cursor and total, for the status bar.
    pub fn search_position(&self) -> Option<(usize, usize)> {
        let buf = self.code.buf.as_ref()?;
        let s = self.search.as_ref().filter(|s| s.show && s.rev == buf.rev)?;
        let cur = (self.code.cur.line, self.code.cur.col);
        let i = s.matches.binary_search_by_key(&cur, |m| (m.0, m.1)).ok()?;
        Some((i + 1, s.matches.len()))
    }

    // ----- yank --------------------------------------------------------------------------

    fn yank_lines(&mut self, n: usize) {
        let Some(buf) = self.code.buf.clone() else { return };
        let start = self.code.cur.line.min(buf.line_count().saturating_sub(1));
        let end = start.saturating_add(n).min(buf.line_count());
        let text: Vec<&str> = (start..end).map(|l| buf.line(l)).collect();
        self.copy_text(text.join("\n") + "\n", end.saturating_sub(start));
    }

    fn yank_selection(&mut self) {
        let (Some(buf), Some((anchor, linewise))) = (self.code.buf.clone(), self.code.visual) else { return };
        let anchor = view::clamp(&buf, anchor);
        let cur = view::clamp(&buf, self.code.cur);
        let (a, b) = if anchor <= cur { (anchor, cur) } else { (cur, anchor) };
        let text = if linewise {
            (a.line..=b.line).map(|l| buf.line(l)).collect::<Vec<_>>().join("\n") + "\n"
        } else {
            let start = buf.line_start(a.line) + a.col;
            let end_line = buf.line(b.line);
            let end_col = b.col + end_line[b.col..].chars().next().map(char::len_utf8).unwrap_or(0);
            let end = (buf.line_start(b.line) + end_col).min(buf.text.len()).max(start);
            buf.text[start..end].to_string()
        };
        self.code.visual = None;
        self.drag = None;
        self.code.cur = a;
        self.copy_text(text, b.line - a.line + 1);
    }

    fn copy_text(&mut self, text: String, lines: usize) {
        self.clipboard_request = Some(text);
        self.toast(Level::Info, format!("copied {lines} line(s)"));
    }

    // ----- panes -------------------------------------------------------------------------

    fn toggle_sidebar(&mut self, tab: SideTab) {
        if self.layout.sidebar && self.layout.side_tab == tab {
            self.layout.sidebar = false;
            if self.focus == Focus::Sidebar {
                self.focus = Focus::Code;
            }
        } else {
            self.layout.sidebar = true;
            self.layout.side_tab = tab;
            if tab == SideTab::Outline {
                self.sync_outline_selection();
            }
        }
    }

    fn focus_pane(&mut self, p: u8) {
        match p {
            1 => {
                self.layout.sidebar = true;
                self.focus = Focus::Sidebar;
            }
            2 => self.focus = Focus::Code,
            3 => {
                self.layout.drawer = true;
                self.focus = Focus::Drawer;
            }
            _ => self.toast(Level::Info, "AI panel arrives in milestone 4; not in this build".into()),
        }
    }

    fn focus_dir(&mut self, d: char) {
        self.focus = match (d, self.focus) {
            ('h', Focus::Code) if self.layout.sidebar => Focus::Sidebar,
            ('l', Focus::Sidebar) => Focus::Code,
            ('j', Focus::Code) if self.layout.drawer => Focus::Drawer,
            ('k', Focus::Drawer) => Focus::Code,
            ('h', Focus::Drawer) if self.layout.sidebar => Focus::Sidebar,
            ('l', Focus::Drawer) => Focus::Code,
            (_, f) => f,
        };
    }

    fn focus_cycle(&mut self) {
        let mut order = Vec::new();
        if self.layout.sidebar {
            order.push(Focus::Sidebar);
        }
        order.push(Focus::Code);
        if self.layout.drawer {
            order.push(Focus::Drawer);
        }
        let i = order.iter().position(|f| *f == self.focus).unwrap_or(0);
        self.focus = order[(i + 1) % order.len()];
    }

    // ----- file tree / outline -----------------------------------------------------------

    pub fn rebuild_tree(&mut self) {
        let mut rows = Vec::new();
        let mut ignore = TreeIgnore::new(&self.root, &self.cfg.index.exclude);
        list_dir(&self.root, 0, &self.tree.expanded, &mut ignore, &mut rows);
        self.tree.rows = rows;
        self.tree.sel = self.tree.sel.min(self.tree.rows.len().saturating_sub(1));
    }

    fn reveal_in_tree(&mut self, path: &Path) {
        if !self.layout.sidebar {
            return;
        }
        let Ok(rel) = path.strip_prefix(&self.root) else { return };
        let mut changed = false;
        let mut dir = self.root.clone();
        if let Some(parent) = rel.parent() {
            for comp in parent.components() {
                dir = dir.join(comp);
                changed |= self.tree.expanded.insert(dir.clone());
            }
        }
        if changed {
            self.rebuild_tree();
        }
        if let Some(i) = self.tree.rows.iter().position(|r| r.path == path) {
            self.tree.sel = i;
        }
    }

    pub fn outline(&self) -> Vec<(usize, &crate::model::ExtractedSymbol)> {
        let Some(buf) = &self.code.buf else { return Vec::new() };
        let Some(syn) = self.syntax_for(buf) else { return Vec::new() };
        let syms = &syn.extract.symbols;
        let depth = |mut i: usize| {
            let mut d = 0;
            while let Some(p) = syms[i].parent {
                d += 1;
                i = p as usize;
                if d > 16 || i >= syms.len() {
                    break;
                }
            }
            d
        };
        let mut v: Vec<(usize, &crate::model::ExtractedSymbol)> =
            syms.iter().enumerate().map(|(i, s)| (depth(i), s)).collect();
        v.sort_by_key(|(_, s)| (s.start_line, s.col));
        v
    }

    fn sync_outline_selection(&mut self) {
        let line = self.code.cur.line as u32;
        let o = self.outline();
        if let Some(i) = o.iter().rposition(|(_, s)| s.start_line <= line) {
            self.outline_sel = i;
        }
    }

    fn sidebar_key(&mut self, key: KeyEvent) -> bool {
        let code = key.code;
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return false;
        }
        match self.layout.side_tab {
            SideTab::Files => {
                let n = self.tree.rows.len();
                match code {
                    KeyCode::Char('j') | KeyCode::Down => self.tree.sel = (self.tree.sel + 1).min(n.saturating_sub(1)),
                    KeyCode::Char('k') | KeyCode::Up => self.tree.sel = self.tree.sel.saturating_sub(1),
                    KeyCode::Char('g') => self.tree.sel = 0,
                    KeyCode::Char('G') => self.tree.sel = n.saturating_sub(1),
                    KeyCode::Enter | KeyCode::Char('l') | KeyCode::Right => {
                        let Some(row) = self.tree.rows.get(self.tree.sel).cloned() else { return true };
                        if row.more > 0 {
                            return true;
                        }
                        if row.dir {
                            if !self.tree.expanded.insert(row.path.clone()) && code == KeyCode::Enter {
                                self.tree.expanded.remove(&row.path);
                            }
                            self.rebuild_tree();
                        } else {
                            self.open_path(&row.path, None, true);
                            self.focus = Focus::Code;
                        }
                    }
                    KeyCode::Char('h') | KeyCode::Left => {
                        let Some(row) = self.tree.rows.get(self.tree.sel).cloned() else { return true };
                        if row.dir && self.tree.expanded.remove(&row.path) {
                            self.rebuild_tree();
                        } else if let Some(parent) = row.path.parent()
                            && let Some(i) = self.tree.rows.iter().position(|r| r.path == parent)
                        {
                            self.tree.sel = i;
                        }
                    }
                    KeyCode::Tab => {
                        self.layout.side_tab = SideTab::Outline;
                        self.sync_outline_selection();
                    }
                    KeyCode::Esc => self.focus = Focus::Code,
                    KeyCode::Char('q') => {
                        self.layout.sidebar = false;
                        self.focus = Focus::Code;
                    }
                    _ => return false,
                }
            }
            SideTab::Outline => {
                let n = self.outline().len();
                match code {
                    KeyCode::Char('j') | KeyCode::Down => {
                        self.outline_sel = (self.outline_sel + 1).min(n.saturating_sub(1))
                    }
                    KeyCode::Char('k') | KeyCode::Up => self.outline_sel = self.outline_sel.saturating_sub(1),
                    KeyCode::Char('g') => self.outline_sel = 0,
                    KeyCode::Char('G') => self.outline_sel = n.saturating_sub(1),
                    KeyCode::Enter | KeyCode::Char('l') => {
                        let target =
                            self.outline().get(self.outline_sel).map(|(_, s)| (s.line as usize, s.col as usize));
                        if let (Some((l, c)), Some(buf)) = (target, self.code.buf.clone()) {
                            self.jump_to(&buf.path, l, c);
                            self.focus = Focus::Code;
                        }
                    }
                    KeyCode::Tab => self.layout.side_tab = SideTab::Files,
                    KeyCode::Esc => self.focus = Focus::Code,
                    KeyCode::Char('q') => {
                        self.layout.sidebar = false;
                        self.focus = Focus::Code;
                    }
                    _ => return false,
                }
            }
        }
        self.dirty = true;
        true
    }

    // ----- drawer ------------------------------------------------------------------------

    fn drawer_key(&mut self, key: KeyEvent) -> bool {
        let tab = self.drawer.active();
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let page = (self.layout.drawer_height as usize).saturating_sub(4).max(1);
        let list = self.drawer.list_mut(tab);
        let n = list.view.len();
        match (key.code, ctrl) {
            (KeyCode::Char('j') | KeyCode::Down, false) => list.sel = (list.sel + 1).min(n.saturating_sub(1)),
            (KeyCode::Char('k') | KeyCode::Up, false) => list.sel = list.sel.saturating_sub(1),
            (KeyCode::Char('d'), true) => list.sel = (list.sel + page / 2).min(n.saturating_sub(1)),
            (KeyCode::Char('u'), true) => list.sel = list.sel.saturating_sub(page / 2),
            (KeyCode::Char('g'), false) => list.sel = 0,
            (KeyCode::Char('G'), false) => list.sel = n.saturating_sub(1),
            (KeyCode::Enter, false) => self.open_selected_hit(true),
            (KeyCode::Char('/'), false) => {
                let text = list.filter.clone();
                self.prompt = Some(Prompt { kind: PromptKind::Filter, text });
            }
            (KeyCode::Char('['), false) | (KeyCode::Char(']'), false) => {
                self.drawer.tab = Some(if tab == Tab::References { Tab::Grep } else { Tab::References });
            }
            (KeyCode::Esc, false) => self.focus = Focus::Code,
            (KeyCode::Char('q'), false) => {
                self.layout.drawer = false;
                self.focus = Focus::Code;
            }
            _ => return false,
        }
        self.dirty = true;
        true
    }

    // ----- prompt ------------------------------------------------------------------------

    fn prompt_key(&mut self, key: KeyEvent) {
        let Some(p) = &mut self.prompt else { return };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => {
                let kind = p.kind;
                self.prompt = None;
                if kind == PromptKind::Filter {
                    self.apply_filter(String::new());
                }
            }
            KeyCode::Char('c') if ctrl => self.prompt = None,
            KeyCode::Char('u') if ctrl => {
                p.text.clear();
                if p.kind == PromptKind::Filter {
                    self.apply_filter(String::new());
                }
            }
            KeyCode::Backspace => {
                if p.text.pop().is_none() {
                    self.prompt = None;
                } else if p.kind == PromptKind::Filter {
                    let t = p.text.clone();
                    self.apply_filter(t);
                }
            }
            KeyCode::Enter => {
                let Some(p) = self.prompt.take() else { return };
                match p.kind {
                    PromptKind::Command => self.run_command(p.text.trim()),
                    PromptKind::Search(fwd) => {
                        if !p.text.is_empty() {
                            self.set_search(&p.text, fwd, false);
                        }
                    }
                    PromptKind::Grep => {
                        if !p.text.is_empty() {
                            if let Err(e) = search::build_matcher(&SearchKind::Regex(p.text.clone())) {
                                return self.toast(Level::Error, format!("invalid pattern: {e}"));
                            }
                            self.start_search(Tab::Grep, SearchKind::Regex(p.text));
                        }
                    }
                    PromptKind::Filter => self.apply_filter(p.text),
                }
            }
            KeyCode::Char(c) if !ctrl => {
                p.text.push(c);
                if p.kind == PromptKind::Filter {
                    let t = p.text.clone();
                    self.apply_filter(t);
                }
            }
            _ => {}
        }
    }

    fn apply_filter(&mut self, filter: String) {
        let tab = self.drawer.active();
        let list = self.drawer.list_mut(tab);
        list.filter = filter;
        list.rebuild_view(tab == Tab::References);
    }

    fn run_command(&mut self, cmd: &str) {
        let (name, arg) = cmd.split_once(' ').map(|(a, b)| (a, b.trim())).unwrap_or((cmd, ""));
        if let Ok(line) = name.parse::<usize>() {
            if let Some(buf) = self.code.buf.clone() {
                self.record_jump();
                let l = line.saturating_sub(1).min(buf.line_count() - 1);
                self.code.cur = Cursor::new(l, view::first_non_blank(&buf, l));
                self.center_if_offscreen();
            }
            return;
        }
        match name {
            "q" | "q!" | "qa" | "qa!" | "quit" | "x" | "wq" => self.quit = true,
            "e" | "edit" => self.request_editor(),
            "e!" | "reload" => self.reload_active(true),
            "reindex" | "reindex!" => {
                let wipe = name == "reindex!" || arg == "!" || arg == "full";
                if self.start_index(wipe) {
                    self.toast(Level::Info, "re-indexing".into());
                }
            }
            "theme" if arg.is_empty() => self.open_picker(PickerKind::Themes),
            "theme" => self.set_theme(arg),
            "mouse" => self.set_mouse_mode(arg),
            "sticky" => {
                self.cfg.ui.sticky_headers = !self.cfg.ui.sticky_headers;
                let state = if self.cfg.ui.sticky_headers { "on" } else { "off" };
                self.toast(Level::Info, format!("sticky scope headers {state}"));
            }
            "rnu" | "relativenumber" => self.cfg.ui.relative_line_numbers = true,
            "nornu" | "norelativenumber" => self.cfg.ui.relative_line_numbers = false,
            "noh" | "nohlsearch" => {
                if let Some(s) = &mut self.search {
                    s.show = false;
                }
            }
            "h" | "help" => self.overlay = Some(Overlay::Help { scroll: 0 }),
            "trust" | "lsp" => {
                self.toast(Level::Info, "language servers arrive in milestone 3; not in this build".into())
            }
            "ai-config" | "ai-clear" => {
                self.toast(Level::Info, "AI explanations arrive in milestone 4; not in this build".into())
            }
            "blame" | "graph" | "uml" | "export-graph" | "export-graph!" => {
                self.toast(Level::Info, format!(":{name} arrives in milestone 2; not in this build"))
            }
            "" => {}
            _ => self.toast(Level::Warn, format!("unknown command :{name}")),
        }
    }

    fn set_theme(&mut self, name: &str) {
        let (theme, note) = Theme::named(name, self.color_mode);
        self.theme = theme;
        self.theme_gen += 1;
        match note {
            Some(n) => self.toast(Level::Warn, n),
            None => self.toast(Level::Info, format!("theme {name} (set [ui] theme in config.toml to keep it)")),
        }
    }

    fn request_editor(&mut self) {
        let Some(buf) = self.code.buf.clone() else {
            return self.toast(Level::Info, "no file open".into());
        };
        let line = self.code.cur.line + 1;
        let col = buf.char_col_1based(self.code.cur.line, self.code.cur.col, self.tab_width());
        match editor::build(&self.editor_line, &buf.path, line, col, self.cfg.editor.detached) {
            Ok(cmd) => self.editor_request = Some(EditorRequest { cmd, path: buf.path.clone() }),
            Err(e) => self.toast(Level::Error, format!("editor: {e}")),
        }
    }

    /// Called by the run loop after the external editor exits.
    pub fn after_editor(&mut self, req: &EditorRequest, result: std::io::Result<std::process::ExitStatus>) {
        match result {
            Ok(_) => {
                if self.code.buf.as_ref().is_some_and(|b| b.path == req.path) {
                    self.reload_active(false);
                }
            }
            Err(e) => self.toast(Level::Error, format!("could not run '{}': {e}", req.cmd.program)),
        }
        self.dirty = true;
    }

    // ----- pickers -----------------------------------------------------------------------

    fn open_picker(&mut self, kind: PickerKind) {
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
                        detail: format!(":{}", s.line + 1),
                        path: self.code.buf.as_ref().map(|b| b.path.clone()),
                        pos: Some((s.line as usize, s.col as usize)),
                        theme: None,
                        matches: Vec::new(),
                    })
                    .collect();
                ("Outline".to_string(), items)
            }
            PickerKind::Themes => {
                let items = THEME_NAMES
                    .iter()
                    .map(|t| PickItem {
                        label: t.to_string(),
                        detail: String::new(),
                        path: None,
                        pos: None,
                        theme: Some(t),
                        matches: Vec::new(),
                    })
                    .collect();
                ("Theme (Enter keeps it for this session)".to_string(), items)
            }
            PickerKind::Definitions => return,
        };
        let original_theme = (kind == PickerKind::Themes).then_some(self.theme.name);
        self.overlay = Some(Overlay::Picker(Picker {
            kind,
            title,
            input: String::new(),
            items: all.clone(),
            all,
            sel: 0,
            req: 0,
            busy: false,
            preview_scroll: 0,
            original_theme,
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
                    matches: Vec::new(),
                });
            }
            if out.len() >= 20 {
                break;
            }
        }
        out
    }

    fn picker_query_changed(&mut self) {
        let recent = self.recent_files();
        let Some(Overlay::Picker(p)) = &mut self.overlay else { return };
        p.sel = 0;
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
                                    detail: format!("{} {}:{}", e.kind.label(), file.rel_path, e.line + 1),
                                    path: Some(root.join(file.rel_path.as_ref())),
                                    pos: Some((e.line as usize, e.col as usize)),
                                    theme: None,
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

    fn picker_preview_theme(&mut self) {
        let Some(Overlay::Picker(p)) = &self.overlay else { return };
        if let Some(name) = p.items.get(p.sel).and_then(|i| i.theme) {
            let (theme, _) = Theme::named(name, self.color_mode);
            self.theme = theme;
            self.theme_gen += 1;
        }
    }

    fn picker_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let Some(Overlay::Picker(p)) = &mut self.overlay else { return };
        let n = p.items.len();
        match key.code {
            KeyCode::Esc | KeyCode::Char('c') if key.code == KeyCode::Esc || ctrl => {
                if let Some(t) = p.original_theme {
                    let (theme, _) = Theme::named(t, self.color_mode);
                    self.theme = theme;
                    self.theme_gen += 1;
                }
                self.overlay = None;
                if let Some(c) = self.fuzzy_cancel.take() {
                    c.store(true, Ordering::Relaxed);
                }
                return;
            }
            KeyCode::Enter => return self.picker_accept(),
            KeyCode::Down | KeyCode::Tab => p.sel = (p.sel + 1).min(n.saturating_sub(1)),
            KeyCode::Up | KeyCode::BackTab => p.sel = p.sel.saturating_sub(1),
            KeyCode::Char('j' | 'n') if ctrl => p.sel = (p.sel + 1).min(n.saturating_sub(1)),
            KeyCode::Char('k' | 'p') if ctrl => p.sel = p.sel.saturating_sub(1),
            KeyCode::PageDown => p.sel = (p.sel + 10).min(n.saturating_sub(1)),
            KeyCode::PageUp => p.sel = p.sel.saturating_sub(10),
            KeyCode::Char('j') if alt => p.preview_scroll += 3,
            KeyCode::Char('k') if alt => p.preview_scroll -= 3,
            KeyCode::Char('u') if ctrl => {
                p.input.clear();
                self.picker_query_changed();
                return;
            }
            KeyCode::Char('w') if ctrl => {
                let trimmed = p.input.trim_end().len();
                let cut = p.input[..trimmed].rfind([' ', '/', ':']).map(|i| i + 1).unwrap_or(0);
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
            p.preview_scroll = 0;
        }
        self.picker_preview_theme();
    }

    fn picker_accept(&mut self) {
        let Some(Overlay::Picker(p)) = self.overlay.take() else { return };
        let Some(item) = p.items.get(p.sel).cloned() else {
            if let Some(orig) = p.original_theme {
                self.theme = Theme::named(orig, self.color_mode).0;
                self.theme_gen += 1;
            }
            return;
        };
        if let Some(t) = item.theme {
            self.set_theme(t);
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

    fn help_key(&mut self, key: KeyEvent) {
        let Some(Overlay::Help { scroll }) = &mut self.overlay else { return };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::F(1) => self.overlay = None,
            KeyCode::Char('j') | KeyCode::Down => *scroll += 1,
            KeyCode::Char('k') | KeyCode::Up => *scroll = scroll.saturating_sub(1),
            KeyCode::Char('d') if ctrl => *scroll += 10,
            KeyCode::Char('u') if ctrl => *scroll = scroll.saturating_sub(10),
            KeyCode::PageDown | KeyCode::Char(' ') => *scroll += 20,
            KeyCode::PageUp => *scroll = scroll.saturating_sub(20),
            KeyCode::Char('g') => *scroll = 0,
            _ => {}
        }
    }

    fn hover_key(&mut self, key: KeyEvent) {
        let Some(Overlay::Hover(h)) = &mut self.overlay else { return };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.overlay = None,
            KeyCode::Char('j') | KeyCode::Down => h.scroll += 1,
            KeyCode::Char('k') | KeyCode::Up => h.scroll = h.scroll.saturating_sub(1),
            KeyCode::Char('d') if ctrl => h.scroll += 8,
            KeyCode::Char('u') if ctrl => h.scroll = h.scroll.saturating_sub(8),
            _ => {}
        }
    }
}

/// Repeats a motion up to `n` times, stopping as soon as one step reaches a fixed point
/// (prevents huge counts like `999999999e` from rescanning trailing whitespace repeatedly).
fn repeat_until_fixed<T: Copy + PartialEq>(mut v: T, n: usize, mut step: impl FnMut(T) -> T) -> T {
    for _ in 0..n {
        let next = step(v);
        if next == v {
            return next;
        }
        v = next;
    }
    v
}

/// Actions that operate on the code view and therefore move focus there.
fn is_code_action(a: &Action) -> bool {
    matches!(
        a,
        Action::Move(_)
            | Action::Align(_)
            | Action::Definition
            | Action::Declaration
            | Action::OpenReference
            | Action::ToggleHeader
            | Action::References
            | Action::Hover
            | Action::SearchPrompt(_)
            | Action::SearchNext
            | Action::SearchPrev
            | Action::SearchWord(_)
            | Action::Visual(_)
            | Action::YankLine
    )
}

/// Numeric local label reference (`1f`, `2b`) at the cursor.
fn local_label_at(line: &str, col: usize) -> Option<(usize, usize)> {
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

const DIR_LIMIT: usize = 2000;
const MAX_IGNORE_FILE_BYTES: u64 = 4 << 20;

fn drop_arena_async(old: Arena) {
    let _ = std::thread::Builder::new().name("srcscope-trim".into()).spawn(move || {
        drop(old);
        crate::util::release_free_memory();
    });
}

fn safe_regular_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() <= MAX_IGNORE_FILE_BYTES)
}

fn load_dir_ignore(dir: &Path, has_git_dir: bool) -> Option<ignore::gitignore::Gitignore> {
    let mut b = ignore::gitignore::GitignoreBuilder::new(dir);
    let mut added = false;
    if has_git_dir {
        let exclude = dir.join(".git/info/exclude");
        if safe_regular_file(&exclude) {
            let _ = b.add(exclude);
            added = true;
        }
    }
    for name in [".gitignore", ".ignore", ".srcscopeignore"] {
        let p = dir.join(name);
        if safe_regular_file(&p) {
            let _ = b.add(p);
            added = true;
        }
    }
    if !added {
        return None;
    }
    b.build().ok().filter(|gi| !gi.is_empty())
}

struct TreeIgnore {
    use_ignore_files: bool,
    overrides: Option<ignore::overrides::Override>,
    ancestors: Vec<ignore::gitignore::Gitignore>,
    global: ignore::gitignore::Gitignore,
    stack: Vec<ignore::gitignore::Gitignore>,
}

impl TreeIgnore {
    fn new(root: &Path, excludes: &[String]) -> TreeIgnore {
        let use_ignore_files = root.ancestors().all(crate::index::walker::ignore_files_safe);
        let overrides = if excludes.is_empty() {
            None
        } else {
            let mut ob = ignore::overrides::OverrideBuilder::new(root);
            for g in excludes {
                let _ = ob.add(&format!("!{g}"));
            }
            ob.build().ok()
        };
        let mut ancestors = Vec::new();
        if use_ignore_files {
            for anc in root.ancestors().skip(1) {
                let has_git = anc.join(".git").is_dir();
                if let Some(gi) = load_dir_ignore(anc, has_git) {
                    ancestors.push(gi);
                }
            }
        }
        let (global, _) = ignore::gitignore::Gitignore::global();
        TreeIgnore { use_ignore_files, overrides, ancestors, global, stack: Vec::new() }
    }

    fn is_ignored(&self, path: &Path, is_dir: bool) -> bool {
        if let Some(ov) = &self.overrides {
            match ov.matched(path, is_dir) {
                ignore::Match::Ignore(_) => return true,
                ignore::Match::Whitelist(_) => return false,
                ignore::Match::None => {}
            }
        }
        for gi in self.stack.iter().rev() {
            match gi.matched(path, is_dir) {
                ignore::Match::Ignore(_) => return true,
                ignore::Match::Whitelist(_) => return false,
                ignore::Match::None => {}
            }
        }
        for gi in &self.ancestors {
            match gi.matched(path, is_dir) {
                ignore::Match::Ignore(_) => return true,
                ignore::Match::Whitelist(_) => return false,
                ignore::Match::None => {}
            }
        }
        matches!(self.global.matched(path, is_dir), ignore::Match::Ignore(_))
    }
}

/// Lists a directory (gitignore-aware), recursing into expanded directories.
fn list_dir(dir: &Path, depth: usize, expanded: &HashSet<PathBuf>, ignore: &mut TreeIgnore, out: &mut Vec<TreeRow>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut raw: Vec<(bool, String, PathBuf)> = Vec::new();
    let mut has_ignore_file = false;
    let mut has_git_dir = false;
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
        if name.starts_with('.') {
            if matches!(name.as_str(), ".gitignore" | ".ignore" | ".srcscopeignore") {
                has_ignore_file = true;
            } else if name == ".git" && is_dir {
                has_git_dir = true;
            }
            continue;
        }
        raw.push((is_dir, name, entry.path()));
    }
    let mut pushed = false;
    if ignore.use_ignore_files && (has_ignore_file || has_git_dir) {
        if has_ignore_file && !crate::index::walker::ignore_files_safe(dir) {
            return;
        }
        if let Some(gi) = load_dir_ignore(dir, has_git_dir) {
            ignore.stack.push(gi);
            pushed = true;
        }
    }
    let mut entries: Vec<(bool, String, String, PathBuf)> = raw
        .into_iter()
        .filter(|(is_dir, _, path)| !ignore.is_ignored(path, *is_dir))
        .map(|(is_dir, name, path)| {
            let key = name.to_lowercase();
            (is_dir, key, name, path)
        })
        .collect();
    entries.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)).then_with(|| a.2.cmp(&b.2)));
    let total = entries.len();
    for (is_dir, _, name, path) in entries.into_iter().take(DIR_LIMIT) {
        let open = is_dir && expanded.contains(&path);
        out.push(TreeRow { path: path.clone(), name, depth, dir: is_dir, more: 0 });
        if open {
            list_dir(&path, depth + 1, expanded, ignore, out);
        }
    }
    if total > DIR_LIMIT {
        out.push(TreeRow { path: dir.to_path_buf(), name: String::new(), depth, dir: false, more: total - DIR_LIMIT });
    }
    if pushed {
        ignore.stack.pop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_local_label_tokens() {
        assert_eq!(local_label_at("  b.ne 1f", 8), Some((7, 9)));
        assert_eq!(local_label_at("  cbnz x0, 12b", 12), Some((11, 14)));
        assert_eq!(local_label_at("  bl foo", 6), None);
        // A cursor past (or inside) a trailing multi-byte character must not panic.
        assert_eq!(local_label_at("start:\t# café", 14), None);
        assert_eq!(local_label_at("start:\t# café", 13), None);
        assert_eq!(local_label_at("", 3), None);
    }

    #[test]
    fn result_list_filters_and_hides_comments() {
        let hit = |p: &str, text: &str, c: Option<bool>| Hit {
            rel_path: Arc::from(p),
            line: 0,
            col: 0,
            text: text.into(),
            in_comment_or_string: c,
        };
        let mut l = ResultList {
            hits: vec![
                hit("src/a.c", "foo()", Some(false)),
                hit("tests/t.c", "foo()", None),
                hit("src/b.c", "// foo", Some(true)),
            ],
            ..Default::default()
        };
        l.rebuild_view(true);
        assert_eq!(l.view, vec![0, 1]);
        assert_eq!(l.hidden, 1);
        l.filter = "!tests/".into();
        l.rebuild_view(true);
        assert_eq!(l.view, vec![0]);
        l.filter = "b.c".into();
        l.rebuild_view(false);
        assert_eq!(l.view, vec![2]);
    }

    #[test]
    fn index_done_compacts_off_ui_thread_and_replays_concurrent_updates() {
        use crate::index::arena::{ArenaSym, FileUpdate};
        use crate::model::{SymbolKind, Visibility};
        use std::sync::mpsc;

        let ws = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        std::fs::create_dir(root.join(".git")).unwrap();
        std::fs::write(root.join("a.c"), "int a(void) { return 0; }\n").unwrap();
        let target = crate::workspace::resolve_target(Some(root.to_str().unwrap()), &root).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut app = App::new(
            AppOptions {
                target,
                cfg: Config::default(),
                config_error: None,
                editor: Some("true".into()),
                theme: Some("ansi".into()),
                reindex: false,
                width: 120,
                data_dir: Some(data.path().to_path_buf()),
            },
            tx,
        );
        // Drain initial index.
        let deadline = Instant::now() + Duration::from_secs(10);
        while !matches!(app.index_progress(), Some((Phase::Done, ..))) && Instant::now() < deadline {
            if let Ok(ev) = rx.recv_timeout(Duration::from_millis(10)) {
                app.handle_event(ev);
            }
        }
        let mk_sym = |name: String, line: u32| ArenaSym {
            name,
            owner: None,
            kind: SymbolKind::Function,
            visibility: Visibility::Public,
            is_declaration: false,
            line,
            col: 0,
        };
        let mk_update = |id: u32, path: &str, prefix: &str, count: usize| FileUpdate {
            file_id: id,
            rel_path: Arc::from(path),
            lang: LanguageId::C,
            symbols: (0..count).map(|i| mk_sym(format!("{prefix}_{i}"), i as u32)).collect(),
        };
        // Populate > 50,000 dead entries so `needs_compaction()` triggers on `Done`.
        for id in 10..60u32 {
            app.arena.apply(vec![mk_update(id, &format!("f{id}.c"), &format!("dead_{id}"), 1_200)]);
        }
        let remove_ids: Vec<u32> = (10..60u32).collect();
        app.arena.remove(&remove_ids);
        app.arena.apply(vec![mk_update(100, "live.c", "kept", 500)]);
        assert!(app.arena.needs_compaction());

        let cur_gen = app.index_gen;
        let t = Instant::now();
        app.handle_event(AppEvent::Index(
            cur_gen,
            IndexEvent::Done { indexed: 1, unchanged: 0, removed: 50, elapsed: Duration::from_millis(10) },
        ));
        assert!(t.elapsed() < Duration::from_millis(100), "Done stalled UI thread: {:?}", t.elapsed());
        assert!(app.compact_pending.is_some(), "expected background compaction to start");

        // Stale events from an older generation are ignored.
        app.handle_event(AppEvent::Index(
            cur_gen.saturating_sub(1),
            IndexEvent::Batch(vec![mk_update(200, "stale.c", "stale_sym", 1)]),
        ));
        assert!(app.arena.lookup("stale_sym_0").is_empty());

        // An update arriving while compaction is in flight must survive the swap.
        app.handle_event(AppEvent::Index(
            cur_gen,
            IndexEvent::Batch(vec![mk_update(101, "during.c", "concurrent", 2)]),
        ));

        let deadline = Instant::now() + Duration::from_secs(10);
        while app.compact_pending.is_some() && Instant::now() < deadline {
            if let Ok(ev) = rx.recv_timeout(Duration::from_millis(10)) {
                app.handle_event(ev);
            }
        }
        assert!(app.compact_pending.is_none(), "background compaction did not finish");
        assert!(!app.arena.needs_compaction());
        assert_eq!(app.arena.lookup("kept_0").len(), 1);
        assert_eq!(app.arena.lookup("concurrent_0").len(), 1);
        assert!(app.arena.lookup("dead_10_0").is_empty());
    }
}
