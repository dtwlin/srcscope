//! Shared headless fixture for application tests.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::layout::Rect;

use srcscope::config::Config;
use srcscope::index::walker::Phase;
use srcscope::tui::app::{App, AppEvent, AppOptions, HitTarget};
use srcscope::tui::render;
use srcscope::workspace::resolve_target;

pub struct Fixture {
    _ws: tempfile::TempDir,
    _data: tempfile::TempDir,
    pub root: PathBuf,
    pub app: App,
    rx: Receiver<AppEvent>,
}

pub fn write(root: &Path, rel: &str, text: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

/// A small C + Rust workspace opened at `open`, with indexing finished.
pub fn fixture(open: &str) -> Fixture {
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path().canonicalize().unwrap();
    std::fs::create_dir(root.join(".git")).unwrap();
    write(
        &root,
        "src/main.c",
        "#include \"util.h\"\n\nint main(void) {\n    int total = 0;\n    total += helper(2);\n    // helper is mentioned in a comment\n    return total;\n}\n",
    );
    write(&root, "src/util.h", "int helper(int x);\n");
    write(&root, "src/util.c", "#include \"util.h\"\n\nint helper(int x) {\n    return x * 2;\n}\n");
    let mut long = String::from("fn long_function(v: &[u32]) -> u32 {\n    let mut acc = 0;\n    for x in v {\n");
    for i in 0..60 {
        long.push_str(&format!("        acc += x * {i};\n"));
    }
    long.push_str("    }\n    acc\n}\n");
    write(&root, "lib/long.rs", &long);
    let data = tempfile::tempdir().unwrap();
    let target = resolve_target(Some(root.join(open).to_str().unwrap()), &root).unwrap();
    let (tx, rx) = mpsc::channel();
    let opts = AppOptions {
        target,
        cfg: Config::default(),
        config_path: None,
        config_error: None,
        editor: Some("true".into()),
        theme: Some("tokyonight".into()),
        ai_model: None,
        reindex: false,
        width: 160,
        data_dir: Some(data.path().to_path_buf()),
        no_lsp: false,
        trust_lsp: false,
    };
    let app = App::new(opts, tx);
    let mut f = Fixture { _ws: ws, _data: data, root, app, rx };
    assert!(f.pump(index_done, 30), "index did not finish");
    f
}

/// True once indexing finished and the app has handled the service's final `Done` event.
/// The progress flag reads `Done` before the queued batches reach the app, so waiting on
/// the flag alone races with the event channel on slow or loaded machines.
pub fn index_done(app: &App) -> bool {
    matches!(app.index_progress(), Some((Phase::Done, ..))) && app.index_summary.is_some()
}

impl Fixture {
    pub fn pump(&mut self, until: impl Fn(&App) -> bool, secs: u64) -> bool {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < deadline {
            if until(&self.app) {
                return true;
            }
            if let Ok(ev) = self.rx.recv_timeout(Duration::from_millis(10)) {
                self.app.handle_event(ev);
            }
            self.app.tick();
        }
        until(&self.app)
    }

    pub fn settle(&mut self) {
        let deadline = Instant::now() + Duration::from_millis(300);
        while Instant::now() < deadline {
            if let Ok(ev) = self.rx.recv_timeout(Duration::from_millis(10)) {
                self.app.handle_event(ev);
            }
            self.app.tick();
        }
    }

    pub fn key(&mut self, code: KeyCode) {
        self.app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    pub fn ctrl(&mut self, c: char) {
        self.app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
    }

    pub fn keys(&mut self, s: &str) {
        for c in s.chars() {
            self.key(KeyCode::Char(c));
        }
    }

    pub fn render(&mut self, w: u16, h: u16) -> String {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| render::draw(f, &mut self.app)).unwrap();
        let buf = term.backend().buffer().clone();
        let mut out = String::new();
        for y in 0..h {
            for x in 0..w {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    pub fn current_file(&self) -> String {
        let p = &self.app.code.buf.as_ref().unwrap().path;
        p.strip_prefix(&self.root).unwrap().to_string_lossy().into_owned()
    }

    pub fn wait_parsed(&mut self) {
        self.pump(|a| a.code.buf.as_ref().is_some_and(|b| a.syntax_for(b).is_some()), 10);
    }

    // ----- mouse ---------------------------------------------------------------------

    pub fn mouse(&mut self, kind: MouseEventKind, x: u16, y: u16, modifiers: KeyModifiers) {
        self.app.handle_event(AppEvent::Input(Event::Mouse(MouseEvent { kind, column: x, row: y, modifiers })));
    }

    pub fn click(&mut self, x: u16, y: u16) {
        self.mouse(MouseEventKind::Down(MouseButton::Left), x, y, KeyModifiers::NONE);
        self.mouse(MouseEventKind::Up(MouseButton::Left), x, y, KeyModifiers::NONE);
    }

    pub fn right_click(&mut self, x: u16, y: u16) {
        self.mouse(MouseEventKind::Down(MouseButton::Right), x, y, KeyModifiers::NONE);
        self.mouse(MouseEventKind::Up(MouseButton::Right), x, y, KeyModifiers::NONE);
    }

    pub fn wheel(&mut self, down: bool, x: u16, y: u16) {
        let kind = if down { MouseEventKind::ScrollDown } else { MouseEventKind::ScrollUp };
        self.mouse(kind, x, y, KeyModifiers::NONE);
    }

    /// The rectangle of the topmost region matching `pred` in the last frame.
    pub fn region(&self, pred: impl Fn(&HitTarget) -> bool) -> (Rect, HitTarget) {
        let r = self.app.hits.iter().rev().find(|r| pred(&r.target)).unwrap_or_else(|| {
            panic!("no matching region in {:?}", self.app.hits.iter().map(|r| r.target).collect::<Vec<_>>())
        });
        (r.rect, r.target)
    }

    /// Screen cell showing buffer position `(line, byte col)` (ASCII lines, no scroll).
    pub fn code_cell(&self, line: usize, col: usize) -> (u16, u16) {
        let (rect, t) = self.region(|t| matches!(t, HitTarget::CodeText { .. }));
        let HitTarget::CodeText { gutter, .. } = t else { unreachable!() };
        let x = rect.x + gutter + (col - self.app.code.left) as u16;
        let y = rect.y + (line - self.app.code.top) as u16;
        (x, y)
    }
}
