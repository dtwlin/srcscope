//! Application state, event handling, and actions.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use crossterm::event::{Event, KeyEventKind};

use self::index::{BACKGROUND_THREADS, IndexRestart};
use crate::ai::context::{BuiltContext, ContextError};
use crate::ai::{ModelInfo, StreamEvent};
use crate::config::{ApiKeySource, Config};
use crate::editor::{self, EditorCommand};
use crate::index::arena::Arena;
use crate::index::search::SearchResult;
use crate::index::store::Store;
use crate::index::walker::{IndexEvent, IndexService};
use crate::lsp::client::{LspError, ServerState};
use crate::lsp::proto::{LspHover, LspLocation, PositionEncoding};
use crate::lsp::registry::LspServerId;
use crate::lsp::{LspManager, NavQueryKind};
use crate::model::MacroRule;
use crate::nav::buffer::{BufferCache, SourceBuffer};
use crate::nav::jump_stack::{Bookmarks, JumpStack, Location};
use crate::session::Session;
use crate::syntax::highlight;
use crate::text;
use crate::tui::keys::KeyState;
use crate::tui::theme::{ColorMode, Theme, list_themes};
use crate::tui::view::Cursor;
use crate::workspace::{Target, rel_path};

const TOAST_TIME: Duration = Duration::from_secs(3);
const PREVIEW_DEBOUNCE: Duration = Duration::from_millis(150);
pub const WHICH_KEY_DELAY: Duration = Duration::from_millis(150);

mod actions;
pub mod ai;
mod blame;
mod commands;
pub mod context_menu;
mod drawer;
mod entries;
mod graph;
mod index;
mod lsp;
pub mod menu_bar;
mod mouse;
mod navigation;
mod picker;
mod search;
pub mod settings;
mod syntax_cache;
mod tree;
pub use self::ai::{AiState, ConfirmAiState, ModelPickerState};
pub use self::blame::{BlameState, CommitView};
pub use self::context_menu::{ContextMenuState, MenuCommand, MenuEntry};
pub use self::drawer::{Drawer, RefFilter, ResultList, Tab};
pub use self::entries::EntriesState;
pub use self::graph::{DRAWER_CANVAS_MIN_HEIGHT, GraphCanvasState, GraphPaneState, GraphViewMode, PendingExport};
pub use self::menu_bar::MenuBarItem;
pub use self::mouse::{Edge, HitTarget, Region};
pub use self::navigation::{Alternates, Hover, PreviewState, PreviewTarget};
pub use self::picker::{CallSitePickerCtx, PickItem, Picker, PickerKind, PickerPreview, PreviewFile, preview_window};
pub use self::search::SearchState;
pub use self::settings::SettingsState;
pub use self::syntax_cache::SyntaxInfo;
pub use self::tree::{FileTree, TreeRow};
pub use super::scrollbar::{ScrollbarHit, ScrollbarId};

pub enum AppEvent {
    Input(Event),
    Index(u64, IndexEvent),
    Parsed {
        path: PathBuf,
        info: Arc<SyntaxInfo>,
    },
    Picked {
        req: u64,
        items: Vec<PickItem>,
    },
    Searched {
        req: u64,
        tab: Tab,
        result: Result<SearchResult, String>,
    },
    Compacted {
        index_gen: u64,
        arena: Box<Arena>,
    },
    FilesSorted {
        index_gen: u64,
        count: usize,
        files: Vec<Arc<str>>,
    },
    /// A file for the picker's preview pane finished loading off the UI thread.
    PreviewLoaded {
        path: PathBuf,
        file: PreviewFile,
    },
    /// `:reindex` stopped the previous index service and reopened the store off the UI thread.
    IndexReopened {
        index_gen: u64,
        wipe: bool,
        store: Result<Store, String>,
    },
    /// Visible-line `git blame` finished off the UI thread.
    BlameLoaded {
        req: u64,
        path: PathBuf,
        rev: u64,
        result: Result<Vec<(usize, crate::git::BlameLine)>, String>,
    },
    /// `git show` for the cursor line finished off the UI thread.
    CommitLoaded {
        req: u64,
        result: Result<crate::git::CommitInfo, String>,
    },
    /// A call graph or UML diagram finished building off the UI thread.
    GraphLoaded {
        req: u64,
        tab: Tab,
        index_gen: u64,
        content_rev: u64,
        result: Result<crate::graph::model::Graph, String>,
    },
    /// Stale-graph jump target verification finished off the UI thread.
    GraphJumpValidated {
        req: u64,
        tab: Tab,
        owner_token: u64,
        expected_sel: usize,
        expected_focus: Option<usize>,
        expected_route: usize,
        expected_site: Option<(usize, usize, usize)>,
        expected_content_rev: u64,
        focus_code: bool,
        from_overlay: Option<GraphCanvasState>,
        result: Result<(PathBuf, usize, usize), String>,
    },
    /// Static entry-point discovery finished off the UI thread.
    EntriesLoaded {
        req: u64,
        index_gen: u64,
        content_rev: u64,
        result: Result<crate::entry::Discovery, String>,
    },
    /// A language server changed lifecycle or `$/progress` state.
    LspStatus {
        id: LspServerId,
        generation: u64,
        seq: u64,
        state: ServerState,
    },
    /// An async LSP navigation or references query finished.
    LspLocations {
        req: u64,
        kind: NavQueryKind,
        server: LspServerId,
        enc: PositionEncoding,
        result: Result<Vec<LspLocation>, LspError>,
    },
    /// LSP locations converted into `Candidate`s off the UI thread (UTF-16 & canonicalize).
    LspNavResolved {
        req: u64,
        kind: NavQueryKind,
        server: LspServerId,
        cands: Vec<crate::intel::Candidate>,
    },
    /// An async LSP hover query finished.
    LspHover {
        req: u64,
        server: LspServerId,
        result: Result<Option<LspHover>, LspError>,
    },
    /// An async LSP definition lookup for Sticky Context Preview (`Space p`) finished.
    LspPreview {
        req: u64,
        server: LspServerId,
        enc: PositionEncoding,
        result: Result<Vec<LspLocation>, LspError>,
    },
    /// First LSP preview location resolved (and loaded or failed) off the UI thread.
    LspPreviewResolved {
        req: u64,
        server: LspServerId,
        cand: Option<crate::intel::Candidate>,
        total: usize,
        buf: Option<Result<Arc<SourceBuffer>, String>>,
    },
    /// Local SQLite `type_relations_to` lookup for `gI` finished off the UI thread.
    LocalImplsLoaded {
        req: u64,
        name: String,
        cands: Vec<crate::intel::Candidate>,
        fallback_msg: String,
    },
    /// Definition-preview target buffer load finished off the UI thread (`Space p`).
    DefPreviewBufferLoaded {
        path: PathBuf,
        result: Result<Arc<SourceBuffer>, String>,
    },
    /// Off-UI AI context assembly and secret redaction finished.
    AiContextBuilt {
        req: u64,
        result: Result<BuiltContext, ContextError>,
    },
    /// Off-UI Gemini `/v1beta/models` fetch finished.
    AiModelsLoaded {
        req: u64,
        result: Result<Vec<ModelInfo>, String>,
    },
    /// Off-UI API key resolution (`GEMINI_API_KEY` / `api_key_cmd` / `config.toml`) finished.
    AiKeyResolved {
        req: u64,
        result: Result<Option<(secrecy::SecretString, ApiKeySource)>, String>,
    },
    /// Incremental Gemini SSE event or terminal stream error.
    AiStream {
        req: u64,
        event: Result<StreamEvent, String>,
    },
}

enum ArenaDelta {
    Batch(Vec<crate::index::arena::FileUpdate>),
    Removed(Vec<u32>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    Code,
    Sidebar,
    Drawer,
    Ai,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SideTab {
    Files,
    Outline,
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
    /// Active Markdown preview state (initialized from `[ui].markdown_preview` on file open).
    pub md_preview: bool,
    /// Top rendered row in Markdown preview mode.
    pub md_scroll: usize,
    /// Deferred 0-based source line jump resolved once `md_cache` is built for the active width.
    pub md_pending_line: Option<usize>,
    /// Cached full-document Markdown preview bound to `(buf.rev, width, theme_gen)`.
    pub md_cache: crate::tui::markdown::MarkdownDocCache,
}

pub struct LayoutState {
    pub sidebar: bool,
    pub side_tab: SideTab,
    pub sidebar_width: u16,
    pub drawer: bool,
    pub drawer_height: u16,
    pub preview: bool,
    pub ai: bool,
    pub ai_width: u16,
    /// Tracks whether opening `AiPanel` on a medium terminal (`86..129` cols) collapsed the
    /// sidebar, so closing `AiPanel` restores it without clobbering a manual `Space e`.
    pub sidebar_before_ai: Option<bool>,
    pub zoom: bool,
}

pub enum Overlay {
    Picker(Picker),
    Hover(Hover),
    Help { scroll: usize },
    ConfirmExport(PendingExport),
    LspStatus { lines: Vec<String>, scroll: usize },
    ModelPicker(ModelPickerState),
    ConfirmAiSend(ConfirmAiState),
    Settings(Box<SettingsState>),
    GraphCanvas(GraphCanvasState),
    ContextMenu(ContextMenuState),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptKind {
    Command,
    Search(bool),
    Grep,
    Filter,
    GotoLine,
}

pub struct Prompt {
    pub kind: PromptKind,
    pub text: String,
    /// Byte offset of the editing cursor within `text` (always a UTF-8 char boundary).
    pub cursor: usize,
}

impl Prompt {
    pub fn new(kind: PromptKind) -> Prompt {
        Prompt { kind, text: String::new(), cursor: 0 }
    }

    pub fn with_text(kind: PromptKind, text: String) -> Prompt {
        let cursor = text.len();
        Prompt { kind, text, cursor }
    }
}

pub struct EditorRequest {
    pub cmd: EditorCommand,
    pub path: PathBuf,
}

/// Highlight spans for the visible window of the code view.
pub struct HlCache {
    pub rev: u64,
    /// [`SyntaxInfo::id`] of the parse result the spans came from (0: none).
    pub syntax: u64,
    pub top: usize,
    pub rows: usize,
    pub lines: Vec<Vec<highlight::HlSpan>>,
}

/// Sticky scope headers and their highlight spans for one buffer revision and parse
/// result, so frames do not walk the syntax tree or re-run highlight queries for
/// unchanged headers.
#[derive(Default)]
pub struct StickyCache {
    rev: u64,
    /// [`SyntaxInfo::id`] (0: no parse result yet).
    syntax: u64,
    /// `(top, max) -> header lines`.
    headers: Vec<((usize, usize), Vec<usize>)>,
    /// `line -> highlight spans`.
    spans: Vec<(usize, Vec<highlight::HlSpan>)>,
}

impl StickyCache {
    const LIMIT: usize = 32;

    fn validate(&mut self, rev: u64, syntax: u64) {
        if self.rev != rev || self.syntax != syntax {
            *self = StickyCache { rev, syntax, ..StickyCache::default() };
        }
    }

    pub fn headers(&mut self, rev: u64, syntax: u64, key: (usize, usize)) -> Option<Vec<usize>> {
        self.validate(rev, syntax);
        self.headers.iter().find(|(k, _)| *k == key).map(|(_, v)| v.clone())
    }

    pub fn store_headers(&mut self, key: (usize, usize), lines: Vec<usize>) {
        if self.headers.len() >= Self::LIMIT {
            self.headers.remove(0);
        }
        self.headers.push((key, lines));
    }

    pub fn spans(&mut self, rev: u64, syntax: u64, line: usize) -> Option<Vec<highlight::HlSpan>> {
        self.validate(rev, syntax);
        self.spans.iter().find(|(l, _)| *l == line).map(|(_, s)| s.clone())
    }

    pub fn store_spans(&mut self, line: usize, spans: Vec<highlight::HlSpan>) {
        if self.spans.len() >= Self::LIMIT {
            self.spans.remove(0);
        }
        self.spans.push((line, spans));
    }
}

pub struct App {
    pub root: PathBuf,
    pub cfg: Config,
    pub theme: Theme,
    pub color_mode: ColorMode,
    pub theme_gen: u64,
    tx: Sender<AppEvent>,
    pool: rayon::ThreadPool,
    /// Low-priority housekeeping: sorting the file list, arena compaction, and returning
    /// freed memory to the OS.
    bg: rayon::ThreadPool,
    index: Option<IndexService>,
    index_gen: u64,
    /// Monotonic counter incremented when index contents or manual entry pins change.
    pub index_content_rev: u64,
    /// True once initial indexing (or read-only index load) has completed for `index_gen`.
    index_initial_done: bool,
    /// A `:reindex` is stopping the old service and reopening the store on a helper thread.
    restart: Option<IndexRestart>,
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
    pub outline_top: Option<usize>,
    pub drawer: Drawer,
    pub entries: EntriesState,
    pub blame: BlameState,
    pub preview: PreviewState,
    pub lsp: LspManager,
    pub ai: AiState,
    lsp_nav: Option<lsp::PendingLspNav>,
    lsp_refs_req: Option<u64>,
    lsp_hover: Option<lsp::PendingLspHover>,
    lsp_preview: Option<lsp::PendingLspPreview>,
    local_impl_req: Option<lsp::PendingLocalImpl>,
    preview_loading: Option<PathBuf>,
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
    cli_editor: Option<String>,
    /// Active config file path (`--config PATH` or `$XDG_CONFIG_HOME/srcscope/config.toml`).
    pub config_path: Option<PathBuf>,
    /// Most recently observed terminal width (updated on resize and draw).
    pub last_width: u16,
    /// Most recently observed terminal height (updated on resize and draw).
    pub last_height: u16,
    /// `None` without a state directory (no `$HOME`): sessions are not kept.
    session_path: Option<PathBuf>,
    data_dir: Option<PathBuf>,
    pub editor_request: Option<EditorRequest>,
    pub clipboard_request: Option<String>,
    pub index_summary: Option<String>,
    pub hl_cache: Option<HlCache>,
    pub sticky_cache: StickyCache,
    /// File for the picker's preview pane (loaded off the UI thread).
    pub picker_preview: Option<PickerPreview>,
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
    /// Active config file path (`--config PATH` or `$XDG_CONFIG_HOME/srcscope/config.toml`).
    pub config_path: Option<PathBuf>,
    pub config_error: Option<String>,
    pub editor: Option<String>,
    pub theme: Option<String>,
    /// CLI `--ai-model`: session-only model override (never written to `config.toml`).
    pub ai_model: Option<String>,
    pub reindex: bool,
    pub width: u16,
    /// Overrides the cache and state directories (tests).
    pub data_dir: Option<PathBuf>,
    /// CLI `--no-lsp`: disable all language servers even in trusted workspaces.
    pub no_lsp: bool,
    /// CLI `--trust-lsp`: trust this workspace for language servers for this session.
    pub trust_lsp: bool,
}

impl App {
    pub fn new(opts: AppOptions, tx: Sender<AppEvent>) -> App {
        let cfg = opts.cfg;
        let color_mode = ColorMode::detect(&cfg.ui.color_mode);
        let theme_name = opts.theme.clone().unwrap_or_else(|| cfg.ui.theme.clone());
        let t_dir = resolve_themes_dir(opts.config_path.as_deref(), opts.data_dir.is_some());
        let (theme, theme_note) = Theme::resolve(&theme_name, color_mode, t_dir.as_deref(), &cfg.ui.theme_overrides);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(cfg.performance.interactive_threads())
            .thread_name(|i| format!("srcscope-ui-{i}"))
            // A panicking task (a parser bug on some file) is reported by the panic hook;
            // rayon's default handler would abort the process with the terminal in raw mode.
            .panic_handler(|_| {})
            .build()
            .expect("build interactive pool");
        let bg = rayon::ThreadPoolBuilder::new()
            .num_threads(BACKGROUND_THREADS)
            .thread_name(|i| format!("srcscope-bg-{i}"))
            .start_handler(|_| crate::util::lower_thread_priority())
            .panic_handler(|_| {})
            .build()
            .expect("build background pool");
        let root = opts.target.root.clone();
        let session_path = match &opts.data_dir {
            Some(d) => Some(d.join("session.json")),
            None => Session::path_for(&root),
        };
        let editor_line = editor::editor_line(opts.editor.as_deref(), cfg.editor.command.as_deref());
        let (ai, ai_note) = AiState::new(opts.data_dir.as_deref(), &cfg.ai, opts.ai_model);
        let macro_rules = Arc::new(cfg.index.macro_rules());
        let lsp_tx = tx.clone();
        let lsp = LspManager::new(
            root.clone(),
            cfg.lsp.clone(),
            opts.data_dir.clone(),
            opts.no_lsp,
            opts.trust_lsp,
            Arc::new(move |id, generation, seq, state| {
                let _ = lsp_tx.send(AppEvent::LspStatus { id, generation, seq, state });
            }),
        );
        let mut app = App {
            root,
            theme,
            color_mode,
            theme_gen: 0,
            tx,
            pool,
            bg,
            index: None,
            index_gen: 0,
            index_content_rev: 0,
            index_initial_done: false,
            restart: None,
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
                ai: false,
                ai_width: 48,
                sidebar_before_ai: None,
                zoom: false,
            },
            focus: Focus::Code,
            tree: FileTree::default(),
            outline_sel: 0,
            outline_top: None,
            drawer: Drawer::default(),
            entries: EntriesState::default(),
            blame: BlameState::default(),
            preview: PreviewState::default(),
            lsp,
            ai,
            lsp_nav: None,
            lsp_refs_req: None,
            lsp_hover: None,
            lsp_preview: None,
            local_impl_req: None,
            preview_loading: None,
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
            cli_editor: opts.editor,
            config_path: opts.config_path,
            last_width: opts.width,
            last_height: 24,
            session_path,
            data_dir: opts.data_dir.clone(),
            editor_request: None,
            clipboard_request: None,
            index_summary: None,
            hl_cache: None,
            sticky_cache: StickyCache::default(),
            picker_preview: None,
            mouse: cfg.ui.mouse,
            mouse_request: None,
            hits: Vec::new(),
            drag: None,
            drag_hint_shown: false,
            dirty: true,
            quit: false,
            cfg,
        };
        if let Some(note) = opts.config_error.or(theme_note).or(ai_note) {
            app.toast(Level::Warn, note);
        }
        app.rebuild_tree();
        app.start_index(opts.reindex);
        app.open_initial(&opts.target);
        app
    }

    // ----- helpers -------------------------------------------------------------------

    pub fn toast(&mut self, level: Level, text: String) {
        let text = text::sanitize_inline(&text);
        match level {
            Level::Info => log::info!("{text}"),
            Level::Warn => log::warn!("{text}"),
            Level::Error => log::error!("{text}"),
        }
        self.toast = Some(Toast { text, level, until: Instant::now() + TOAST_TIME });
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

    /// True when the active code buffer is a displayable Markdown file.
    pub fn is_markdown_file(&self) -> bool {
        self.code
            .buf
            .as_ref()
            .is_some_and(|b| !b.binary && !b.too_large && crate::tui::markdown::is_markdown_path(&b.path))
    }

    /// True when the active code pane renders formatted Markdown preview instead of raw text.
    pub fn is_markdown_preview(&self) -> bool {
        self.code.md_preview
            && self.code.buf.as_ref().is_some_and(|b| {
                !b.binary
                    && !b.too_large
                    && crate::tui::markdown::is_markdown_path(&b.path)
                    && b.text.len() <= crate::tui::markdown::MAX_MARKDOWN_INPUT_BYTES
            })
    }

    /// Directory searched for custom `<name>.toml` themes (hermetic under `data_dir` tests
    /// unless `--config PATH` was explicitly provided).
    pub fn themes_dir(&self) -> Option<PathBuf> {
        resolve_themes_dir(self.config_path.as_deref(), self.data_dir.is_some())
    }

    /// Lists all 8 built-in themes plus valid custom themes in [`Self::themes_dir`].
    pub fn available_themes(&self) -> Vec<String> {
        list_themes(self.themes_dir().as_deref())
    }

    /// Resolves a theme using the active color mode, custom themes dir, and `[ui.theme_overrides]`.
    pub fn resolve_theme(&self, name: &str) -> (Theme, Option<String>) {
        Theme::resolve(name, self.color_mode, self.themes_dir().as_deref(), &self.cfg.ui.theme_overrides)
    }

    pub fn current_location(&self) -> Option<Location> {
        let buf = self.code.buf.as_ref()?;
        Some(Location { path: buf.path.clone(), line: self.code.cur.line, col: self.code.cur.col, top: self.code.top })
    }

    /// True when any background task (drawer search/graph/commit, blame, AI, LSP) or visual
    /// selection can be cancelled via `Ctrl-c` / `File → Cancel running tasks`.
    pub fn has_cancellable_work(&self) -> bool {
        self.drawer.any_busy()
            || self.entries.busy
            || self.fuzzy_cancel.is_some()
            || self.search_cancel.is_some()
            || self.blame.busy
            || self.ai.is_busy()
            || self.lsp_nav.is_some()
            || self.lsp_refs_req.is_some()
            || self.lsp_hover.is_some()
            || self.lsp_preview.is_some()
            || self.local_impl_req.is_some()
            || self.code.visual.is_some()
            || self.drawer.commit.selection.is_some()
    }

    // ----- events ----------------------------------------------------------------------

    pub fn handle_event(&mut self, ev: AppEvent) {
        match ev {
            AppEvent::Input(Event::Key(k)) if k.kind != KeyEventKind::Release => self.handle_key(k),
            AppEvent::Input(Event::Resize(w, h)) => {
                self.last_width = w;
                self.last_height = h;
                self.hits.clear();
                self.drag = None;
                self.dirty = true;
            }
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
                let matches_current = if let Some(b) = self.code.buf.as_ref().filter(|b| b.path == path) {
                    b.rev == info.rev
                } else {
                    self.buffers.peek(&path).is_some_and(|b| b.rev == info.rev)
                };
                if matches_current {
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
                    p.view_top = None;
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
                    self.drop_arena_async(old);
                    self.dirty = true;
                } else if arena.total_symbols() > 50_000 {
                    self.drop_arena_async(*arena);
                }
            }
            AppEvent::FilesSorted { index_gen, count, files } => {
                if index_gen == self.index_gen && !self.files_sorted && self.files.len() == count {
                    self.files = Arc::new(files);
                    self.files_sorted = true;
                }
            }
            AppEvent::PreviewLoaded { path, file } => {
                if let Some(p) = &mut self.picker_preview
                    && p.path == path
                {
                    p.file = file;
                    self.dirty = true;
                }
            }
            AppEvent::IndexReopened { index_gen, wipe, store } => {
                self.finish_restart(index_gen, wipe, store);
                self.dirty = true;
            }
            AppEvent::BlameLoaded { req, path, rev, result } => self.handle_blame_loaded(req, path, rev, result),
            AppEvent::CommitLoaded { req, result } => self.handle_commit_loaded(req, result),
            AppEvent::GraphLoaded { req, tab, index_gen, content_rev, result } => {
                self.handle_graph_loaded(req, tab, index_gen, content_rev, result)
            }
            AppEvent::GraphJumpValidated {
                req,
                tab,
                owner_token,
                expected_sel,
                expected_focus,
                expected_route,
                expected_site,
                expected_content_rev,
                focus_code,
                from_overlay,
                result,
            } => self.handle_graph_jump_validated(
                req,
                tab,
                owner_token,
                expected_sel,
                expected_focus,
                expected_route,
                expected_site,
                expected_content_rev,
                focus_code,
                from_overlay,
                result,
            ),
            AppEvent::EntriesLoaded { req, index_gen, content_rev, result } => {
                self.handle_entries_loaded(req, index_gen, content_rev, result)
            }
            AppEvent::LspStatus { id, generation, seq, state } => self.handle_lsp_status(id, generation, seq, state),
            AppEvent::LspLocations { req, kind, server, enc, result } => {
                self.handle_lsp_locations(req, kind, server, enc, result)
            }
            AppEvent::LspNavResolved { req, kind, server, cands } => {
                self.handle_lsp_nav_resolved(req, kind, server, cands)
            }
            AppEvent::LspHover { req, server, result } => self.handle_lsp_hover(req, server, result),
            AppEvent::LspPreview { req, server, enc, result } => self.handle_lsp_preview(req, server, enc, result),
            AppEvent::LspPreviewResolved { req, server, cand, total, buf } => {
                self.handle_lsp_preview_resolved(req, server, cand, total, buf)
            }
            AppEvent::LocalImplsLoaded { req, name, cands, fallback_msg } => {
                self.handle_local_impls_loaded(req, name, cands, fallback_msg)
            }
            AppEvent::DefPreviewBufferLoaded { path, result } => self.handle_def_preview_buffer(path, result),
            AppEvent::AiContextBuilt { req, result } => self.handle_ai_context_built(req, result),
            AppEvent::AiModelsLoaded { req, result } => self.handle_ai_models_loaded(req, result),
            AppEvent::AiKeyResolved { req, result } => self.handle_ai_key_resolved(req, result),
            AppEvent::AiStream { req, event } => self.handle_ai_stream(req, event),
        }
        if self.focus != Focus::Ai || !self.layout.ai {
            self.ai.input_focused = false;
        }
        self.sync_picker_preview();
        self.sync_blame_viewport();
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
            // Loading the preview can evict the picker's selected file from the buffer cache.
            self.sync_picker_preview();
        }
        if self.indexing()
            || self.index_restarting()
            || self.blame.busy
            || self.drawer.any_busy()
            || self.lsp.any_starting_or_indexing()
            || self.lsp_nav.is_some()
            || self.lsp_hover.is_some()
            || self.ai.is_busy()
        {
            // Keep the status-bar and drawer spinners moving.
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
        if let Some(Overlay::Settings(st)) = &mut self.overlay {
            st.paste(s);
            self.dirty = true;
            return;
        }
        if let Some(Overlay::ModelPicker(mp)) = &mut self.overlay {
            let first = s.lines().next().unwrap_or("").trim();
            mp.filter.insert_str(first, 256);
            mp.sel = 0;
            mp.scroll = 0;
            self.dirty = true;
            return;
        }
        if self.overlay.is_none()
            && self.prompt.is_none()
            && self.layout.ai
            && self.focus == Focus::Ai
            && self.ai.input_focused
        {
            let joined = s.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" ");
            self.ai.input.insert_str(&joined, 2048);
            self.dirty = true;
            return;
        }
        let first = s.lines().next().unwrap_or("");
        if let Some(p) = &mut self.prompt {
            let avail = MAX_PASTE_BYTES.saturating_sub(p.text.len());
            if avail > 0 {
                let slice = crate::util::truncate_on_char_boundary(first, avail);
                let cur = text::clamp_to_boundary(&p.text, p.cursor);
                p.text.insert_str(cur, slice);
                p.cursor = cur + slice.len();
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
}

fn resolve_themes_dir(config_path: Option<&Path>, isolated_data_dir: bool) -> Option<PathBuf> {
    if config_path.is_none() && isolated_data_dir {
        return None;
    }
    crate::config::themes_dir(config_path)
}

#[cfg(test)]
mod tests;
