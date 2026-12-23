//! Key sequences, the binding table (single source for dispatch, which-key, and help),
//! and the Normal-mode resolver with counts and prefixes.

use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Motion {
    Left,
    Right,
    Up,
    Down,
    WordFwd(bool),
    WordBack(bool),
    WordEnd(bool),
    LineStart,
    FirstNonBlank,
    LineEnd,
    Top,
    Bottom,
    MatchBracket,
    PrevSymbol,
    NextSymbol,
    PrevParagraph,
    NextParagraph,
    HalfDown,
    HalfUp,
    PageDown,
    PageUp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Align {
    Center,
    Top,
    Bottom,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Move(Motion),
    Align(Align),
    Definition,
    Declaration,
    TypeDefinition,
    Implementation,
    Alternates,
    OpenReference,
    ToggleHeader,
    References,
    CallGraph,
    EntryPath,
    UmlSymbol,
    UmlFile,
    GraphCanvas,
    OpenSettings,
    ToggleBlame,
    ShowCommit,
    TrustWorkspace,
    LspStatus,
    Hover,
    JumpBack,
    JumpForward,
    SetMark(char),
    GotoMark(char),
    NextHit,
    PrevHit,
    SearchPrompt(bool),
    SearchNext,
    SearchPrev,
    SearchWord(bool),
    FindFile,
    FindSymbol,
    FindOutline,
    EntryPoints,
    GrepPrompt,
    Visual(bool),
    YankLine,
    Yank,
    FocusPane(u8),
    FocusDir(char),
    FocusCycle,
    Zoom,
    Resize(char),
    ToggleFiles,
    ToggleOutline,
    TogglePreview,
    ToggleMarkdownPreview,
    ThemePicker,
    AiExplain,
    AiExplainFile,
    AiAsk,
    AiModelPicker,
    AiTogglePanel,
    Edit,
    Command,
    OpenMenu,
    Help,
    Quit,
    CloseOrHint,
    Escape,
    Cancel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Category {
    Motion,
    Navigate,
    Search,
    Panes,
    Other,
}

impl Category {
    pub fn title(self) -> &'static str {
        match self {
            Category::Motion => "Motion",
            Category::Navigate => "Navigate",
            Category::Search => "Search & pickers",
            Category::Panes => "Panes & tools",
            Category::Other => "Other",
        }
    }
}

pub struct Binding {
    pub keys: &'static str,
    pub action: Action,
    pub desc: &'static str,
    pub category: Category,
}

const fn b(keys: &'static str, action: Action, desc: &'static str, category: Category) -> Binding {
    Binding { keys, action, desc, category }
}

use Action as A;
use Category as Cat;
use Motion as M;

/// Every Normal-mode binding. Tokens are space-separated (`g d`, `<Space> f`).
pub static BINDINGS: &[Binding] = &[
    b("h", A::Move(M::Left), "left", Cat::Motion),
    b("<Left>", A::Move(M::Left), "left", Cat::Motion),
    b("l", A::Move(M::Right), "right", Cat::Motion),
    b("<Right>", A::Move(M::Right), "right", Cat::Motion),
    b("j", A::Move(M::Down), "down", Cat::Motion),
    b("<Down>", A::Move(M::Down), "down", Cat::Motion),
    b("k", A::Move(M::Up), "up", Cat::Motion),
    b("<Up>", A::Move(M::Up), "up", Cat::Motion),
    b("w", A::Move(M::WordFwd(false)), "next word", Cat::Motion),
    b("W", A::Move(M::WordFwd(true)), "next WORD", Cat::Motion),
    b("b", A::Move(M::WordBack(false)), "previous word", Cat::Motion),
    b("B", A::Move(M::WordBack(true)), "previous WORD", Cat::Motion),
    b("e", A::Move(M::WordEnd(false)), "end of word", Cat::Motion),
    b("E", A::Move(M::WordEnd(true)), "end of WORD", Cat::Motion),
    b("0", A::Move(M::LineStart), "line start", Cat::Motion),
    b("<Home>", A::Move(M::LineStart), "line start", Cat::Motion),
    b("^", A::Move(M::FirstNonBlank), "first non-blank", Cat::Motion),
    b("$", A::Move(M::LineEnd), "line end", Cat::Motion),
    b("<End>", A::Move(M::LineEnd), "line end", Cat::Motion),
    b("g g", A::Move(M::Top), "first line (or line N)", Cat::Motion),
    b("G", A::Move(M::Bottom), "last line (or line N)", Cat::Motion),
    b("%", A::Move(M::MatchBracket), "matching bracket", Cat::Motion),
    b("[ [", A::Move(M::PrevSymbol), "previous definition", Cat::Motion),
    b("] ]", A::Move(M::NextSymbol), "next definition", Cat::Motion),
    b("{", A::Move(M::PrevParagraph), "previous blank line", Cat::Motion),
    b("}", A::Move(M::NextParagraph), "next blank line", Cat::Motion),
    b("<C-d>", A::Move(M::HalfDown), "half page down", Cat::Motion),
    b("<C-u>", A::Move(M::HalfUp), "half page up", Cat::Motion),
    b("<C-f>", A::Move(M::PageDown), "page down", Cat::Motion),
    b("<PageDown>", A::Move(M::PageDown), "page down", Cat::Motion),
    b("<C-b>", A::Move(M::PageUp), "page up", Cat::Motion),
    b("<PageUp>", A::Move(M::PageUp), "page up", Cat::Motion),
    b("z z", A::Align(Align::Center), "center cursor line", Cat::Motion),
    b("z t", A::Align(Align::Top), "cursor line to top", Cat::Motion),
    b("z b", A::Align(Align::Bottom), "cursor line to bottom", Cat::Motion),
    b("g d", A::Definition, "go to definition", Cat::Navigate),
    b("<CR>", A::Definition, "go to definition", Cat::Navigate),
    b("<C-]>", A::Definition, "go to definition", Cat::Navigate),
    b("g D", A::Declaration, "go to declaration", Cat::Navigate),
    b("g L", A::Alternates, "other definitions of last jump", Cat::Navigate),
    b("g f", A::OpenReference, "open include/import under cursor", Cat::Navigate),
    b("g a", A::ToggleHeader, "header <-> source", Cat::Navigate),
    b("g r", A::References, "find references", Cat::Navigate),
    b("K", A::Hover, "hover (press again to scroll)", Cat::Navigate),
    b("<C-o>", A::JumpBack, "jump back", Cat::Navigate),
    b("<C-t>", A::JumpBack, "jump back", Cat::Navigate),
    b("<BS>", A::JumpBack, "jump back", Cat::Navigate),
    b("<Tab>", A::JumpForward, "jump forward (Ctrl-i)", Cat::Navigate),
    b("] q", A::NextHit, "next result in drawer", Cat::Navigate),
    b("[ q", A::PrevHit, "previous result in drawer", Cat::Navigate),
    b("m", A::SetMark('?'), "set bookmark (m + letter)", Cat::Navigate),
    b("'", A::GotoMark('?'), "go to bookmark (' + letter)", Cat::Navigate),
    b("g t", A::TypeDefinition, "go to type definition", Cat::Navigate),
    b("g I", A::Implementation, "go to implementations", Cat::Navigate),
    b("g c", A::CallGraph, "call graph", Cat::Navigate),
    b("g p", A::EntryPath, "path from entry point", Cat::Navigate),
    b("g u", A::UmlSymbol, "UML class diagram", Cat::Navigate),
    b("g b", A::ToggleBlame, "git blame", Cat::Navigate),
    b("g B", A::ShowCommit, "commit for this line", Cat::Navigate),
    b("g e", A::AiExplain, "AI explain symbol/selection", Cat::Navigate),
    b("/", A::SearchPrompt(true), "search forward", Cat::Search),
    b("?", A::SearchPrompt(false), "search backward", Cat::Search),
    b("n", A::SearchNext, "next match", Cat::Search),
    b("N", A::SearchPrev, "previous match", Cat::Search),
    b("*", A::SearchWord(true), "search word forward", Cat::Search),
    b("#", A::SearchWord(false), "search word backward", Cat::Search),
    b("<C-p>", A::FindFile, "find file", Cat::Search),
    b("<Space> f", A::FindFile, "find file", Cat::Search),
    b("<Space> s", A::FindSymbol, "find symbol", Cat::Search),
    b("<C-s>", A::FindSymbol, "find symbol", Cat::Search),
    b("<Space> o", A::FindOutline, "symbols in this file", Cat::Search),
    b("<Space> r", A::EntryPoints, "entry points", Cat::Search),
    b("<Space> /", A::GrepPrompt, "grep workspace", Cat::Search),
    b("v", A::Visual(false), "visual select", Cat::Other),
    b("V", A::Visual(true), "visual line select", Cat::Other),
    b("y y", A::YankLine, "copy line", Cat::Other),
    b("<Space> 1", A::FocusPane(1), "focus files", Cat::Panes),
    b("<Space> 2", A::FocusPane(2), "focus code", Cat::Panes),
    b("<Space> 3", A::FocusPane(3), "focus drawer", Cat::Panes),
    b("<Space> 4", A::FocusPane(4), "focus AI panel", Cat::Panes),
    b("<C-w> h", A::FocusDir('h'), "focus left", Cat::Panes),
    b("<C-w> j", A::FocusDir('j'), "focus down", Cat::Panes),
    b("<C-w> k", A::FocusDir('k'), "focus up", Cat::Panes),
    b("<C-w> l", A::FocusDir('l'), "focus right", Cat::Panes),
    b("<C-w> w", A::FocusCycle, "cycle focus", Cat::Panes),
    b("<C-w> z", A::Zoom, "zoom pane", Cat::Panes),
    b("<C-w> <", A::Resize('<'), "narrower", Cat::Panes),
    b("<C-w> >", A::Resize('>'), "wider", Cat::Panes),
    b("<C-w> +", A::Resize('+'), "taller", Cat::Panes),
    b("<C-w> -", A::Resize('-'), "shorter", Cat::Panes),
    b("<Space> e", A::ToggleFiles, "toggle file tree", Cat::Panes),
    b("<Space> t", A::ToggleOutline, "toggle outline", Cat::Panes),
    b("<Space> p", A::TogglePreview, "toggle definition preview", Cat::Panes),
    b("<Space> M", A::ToggleMarkdownPreview, "toggle Markdown preview", Cat::Panes),
    b("<Space> T", A::ThemePicker, "choose theme", Cat::Panes),
    b("<Space> E", A::Edit, "open in $EDITOR", Cat::Panes),
    b("<Space> g", A::UmlFile, "file UML diagram", Cat::Panes),
    b("<Space> G", A::GraphCanvas, "graph canvas", Cat::Panes),
    b("<Space> a", A::AiExplain, "AI explain", Cat::Panes),
    b("<Space> A", A::AiExplainFile, "AI explain file", Cat::Panes),
    b("<Space> q", A::AiAsk, "ask AI", Cat::Panes),
    b("<Space> m", A::AiModelPicker, "choose AI model", Cat::Panes),
    b("<Space> i", A::AiTogglePanel, "AI panel", Cat::Panes),
    b("<A-a>", A::AiTogglePanel, "AI panel", Cat::Panes),
    b(":", A::Command, "command line", Cat::Other),
    b("<F10>", A::OpenMenu, "open menu bar", Cat::Panes),
    b("<F1>", A::Help, "help", Cat::Other),
    b("g ?", A::Help, "help", Cat::Other),
    b("Z Q", A::Quit, "quit", Cat::Other),
    b("Z Z", A::Quit, "quit", Cat::Other),
    b("q", A::CloseOrHint, "close drawer/preview", Cat::Other),
    b("<Esc>", A::Escape, "cancel / clear highlight", Cat::Other),
    b("<C-c>", A::Cancel, "cancel", Cat::Other),
];

/// Normalized token for a key press, e.g. `g`, `<Space>`, `<C-w>`.
pub fn token(key: &KeyEvent) -> String {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let named = |s: &str| format!("<{s}>");
    match key.code {
        KeyCode::Char(' ') if !ctrl && !alt => "<Space>".into(),
        KeyCode::Char(c) if ctrl => format!("<C-{}>", c.to_ascii_lowercase()),
        KeyCode::Char(c) if alt => format!("<A-{c}>"),
        KeyCode::Char(c) => c.to_string(),
        KeyCode::Enter => named("CR"),
        KeyCode::Esc => named("Esc"),
        KeyCode::Tab => named("Tab"),
        KeyCode::BackTab => named("S-Tab"),
        KeyCode::Backspace => named("BS"),
        KeyCode::Left => named("Left"),
        KeyCode::Right => named("Right"),
        KeyCode::Up => named("Up"),
        KeyCode::Down => named("Down"),
        KeyCode::Home => named("Home"),
        KeyCode::End => named("End"),
        KeyCode::PageUp => named("PageUp"),
        KeyCode::PageDown => named("PageDown"),
        KeyCode::F(n) => format!("<F{n}>"),
        _ => named("?"),
    }
}

#[derive(Debug, Default)]
pub struct KeyState {
    pub pending: Vec<String>,
    pub count: Option<usize>,
    pub since: Option<Instant>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Resolved {
    Action(Action, Option<usize>),
    Pending,
    Unknown(String),
}

impl KeyState {
    pub fn clear(&mut self) {
        self.pending.clear();
        self.count = None;
        self.since = None;
    }

    pub fn is_idle(&self) -> bool {
        self.pending.is_empty() && self.count.is_none()
    }

    /// Feeds one key press in Normal mode.
    pub fn feed(&mut self, key: &KeyEvent) -> Resolved {
        let tok = token(key);
        if tok == "<Esc>" && !self.is_idle() {
            self.clear();
            return Resolved::Pending;
        }
        if self.pending.is_empty() && tok.len() == 1 {
            let c = tok.as_bytes()[0];
            if c.is_ascii_digit() && (c != b'0' || self.count.is_some()) {
                let d = (c - b'0') as usize;
                self.count = Some(self.count.unwrap_or(0).saturating_mul(10).saturating_add(d).min(1_000_000));
                return Resolved::Pending;
            }
        }
        // Parametric bindings: m{a-z}, '{a-z}, `{a-z}.
        if let [p] = self.pending.as_slice()
            && (p == "m" || p == "'" || p == "`")
            && tok.len() == 1
        {
            let set = p == "m";
            let c = tok.chars().next().unwrap_or('?');
            let count = self.count;
            let unknown = format!("{p}{tok}");
            self.clear();
            let action = if set { Action::SetMark(c) } else { Action::GotoMark(c) };
            return if c.is_ascii_lowercase() { Resolved::Action(action, count) } else { Resolved::Unknown(unknown) };
        }
        self.pending.push(tok);
        let seq = self.pending.join(" ");
        if (seq == "m" || seq == "'" || seq == "`") && self.pending.len() == 1 {
            self.since = Some(Instant::now());
            return Resolved::Pending;
        }
        if let Some(bnd) = BINDINGS.iter().find(|b| b.keys == seq) {
            let count = self.count;
            self.clear();
            return Resolved::Action(bnd.action.clone(), count);
        }
        let prefix = format!("{seq} ");
        if BINDINGS.iter().any(|b| b.keys.starts_with(&prefix)) {
            self.since.get_or_insert_with(Instant::now);
            return Resolved::Pending;
        }
        self.clear();
        Resolved::Unknown(seq)
    }

    /// Continuations of the pending prefix for the which-key strip: (next key, description).
    pub fn continuations(&self) -> Vec<(String, &'static str)> {
        if self.pending.is_empty() {
            return Vec::new();
        }
        let seq = self.pending.join(" ");
        if seq == "m" {
            return vec![("a-z".into(), "set bookmark")];
        }
        if seq == "'" || seq == "`" {
            return vec![("a-z".into(), "go to bookmark")];
        }
        let prefix = format!("{seq} ");
        let mut out: Vec<(String, &'static str)> = Vec::new();
        for b in BINDINGS.iter().filter(|b| b.keys.starts_with(&prefix)) {
            let next = b.keys[prefix.len()..].split(' ').next().unwrap_or("").to_string();
            if !out.iter().any(|(k, _)| *k == next) {
                out.push((next, b.desc));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn feed(st: &mut KeyState, s: &str) -> Resolved {
        let mut last = Resolved::Pending;
        for c in s.chars() {
            last = st.feed(&key(KeyCode::Char(c)));
        }
        last
    }

    #[test]
    fn counts_and_zero() {
        let mut st = KeyState::default();
        assert_eq!(feed(&mut st, "0"), Resolved::Action(Action::Move(Motion::LineStart), None));
        assert_eq!(feed(&mut st, "10j"), Resolved::Action(Action::Move(Motion::Down), Some(10)));
        assert_eq!(feed(&mut st, "42G"), Resolved::Action(Action::Move(Motion::Bottom), Some(42)));
    }

    #[test]
    fn prefixes_and_unknowns() {
        let mut st = KeyState::default();
        assert_eq!(feed(&mut st, "g"), Resolved::Pending);
        assert!(st.continuations().iter().any(|(k, _)| k == "d"));
        assert_eq!(feed(&mut st, "d"), Resolved::Action(Action::Definition, None));
        assert_eq!(feed(&mut st, "gx"), Resolved::Unknown("g x".into()));
        assert_eq!(feed(&mut st, "ma"), Resolved::Action(Action::SetMark('a'), None));
        assert_eq!(feed(&mut st, "'b"), Resolved::Action(Action::GotoMark('b'), None));
        assert_eq!(feed(&mut st, "E"), Resolved::Action(Action::Move(Motion::WordEnd(true)), None));
        assert_eq!(feed(&mut st, "?"), Resolved::Action(Action::SearchPrompt(false), None));
        assert_eq!(st.feed(&key(KeyCode::Char(' '))), Resolved::Pending);
        assert_eq!(st.feed(&key(KeyCode::Char('E'))), Resolved::Action(Action::Edit, None));
        assert_eq!(st.feed(&key(KeyCode::Tab)), Resolved::Action(Action::JumpForward, None));
        let ctrl_w = KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL);
        assert_eq!(st.feed(&ctrl_w), Resolved::Pending);
        assert_eq!(st.feed(&key(KeyCode::Char('z'))), Resolved::Action(Action::Zoom, None));
    }

    #[test]
    fn escape_cancels_pending() {
        let mut st = KeyState::default();
        feed(&mut st, "3g");
        assert_eq!(st.feed(&key(KeyCode::Esc)), Resolved::Pending);
        assert!(st.is_idle());
        assert_eq!(st.feed(&key(KeyCode::Esc)), Resolved::Action(Action::Escape, None));
    }

    #[test]
    fn bindings_are_unambiguous() {
        for (i, a) in BINDINGS.iter().enumerate() {
            for b in &BINDINGS[i + 1..] {
                assert_ne!(a.keys, b.keys, "duplicate binding");
                assert!(!b.keys.starts_with(&format!("{} ", a.keys)), "{} shadows {}", a.keys, b.keys);
                assert!(!a.keys.starts_with(&format!("{} ", b.keys)), "{} shadows {}", b.keys, a.keys);
            }
        }
    }
}
