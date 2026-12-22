//! End-to-end Milestone 2 tests: Python/TS/JS/Bash indexing, `[R]`/`[W]`/`[C]` badges
//! and drawer filtering, Call Graphs, UML diagrams, injection-safe export (with workspace
//! write confirmation and `.git/`/symlink refusal), and read-only Git blame / commit viewer.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::Terminal;
use ratatui::backend::TestBackend;

use common::{index_done, write};
use srcscope::config::Config;
use srcscope::graph::model::{CallDir, GraphKind, UmlDetail};
use srcscope::tui::app::{App, AppEvent, AppOptions, Focus, HitTarget, Overlay, RefFilter, Tab};
use srcscope::tui::render;
use srcscope::workspace::resolve_target;

const W: u16 = 140;
const H: u16 = 36;

struct Harness {
    _ws: tempfile::TempDir,
    _data: tempfile::TempDir,
    root: PathBuf,
    app: App,
    rx: Receiver<AppEvent>,
}

impl Harness {
    fn open(ws: tempfile::TempDir, root: PathBuf, rel: &str) -> Harness {
        let data = tempfile::tempdir().unwrap();
        let target = resolve_target(Some(root.join(rel).to_str().unwrap()), &root).unwrap();
        let (tx, rx) = mpsc::channel();
        let app = App::new(
            AppOptions {
                target,
                cfg: Config::default(),
                config_path: None,
                config_error: None,
                editor: Some("true".into()),
                theme: Some("tokyonight".into()),
                ai_model: None,
                reindex: false,
                width: W,
                data_dir: Some(data.path().to_path_buf()),
                no_lsp: false,
                trust_lsp: false,
            },
            tx,
        );
        let mut h = Harness { _ws: ws, _data: data, root, app, rx };
        assert!(h.pump(index_done, 30), "index did not finish");
        h
    }

    fn pump(&mut self, until: impl Fn(&App) -> bool, secs: u64) -> bool {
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

    fn key(&mut self, code: KeyCode) {
        self.app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn keys(&mut self, s: &str) {
        for c in s.chars() {
            self.key(KeyCode::Char(c));
        }
    }

    fn command(&mut self, cmd: &str) {
        self.key(KeyCode::Char(':'));
        self.keys(cmd);
        self.key(KeyCode::Enter);
    }

    fn render(&mut self) -> String {
        let mut term = Terminal::new(TestBackend::new(W, H)).unwrap();
        term.draw(|f| render::draw(f, &mut self.app)).unwrap();
        let buf = term.backend().buffer().clone();
        let mut out = String::new();
        for y in 0..H {
            for x in 0..W {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    fn current_file(&self) -> String {
        self.app.code.buf.as_ref().unwrap().path.strip_prefix(&self.root).unwrap().to_string_lossy().into_owned()
    }
}

fn init_git_repo(root: &Path) {
    let run = |args: &[&str]| {
        let st = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Alice")
            .env("GIT_AUTHOR_EMAIL", "alice@example.com")
            .env("GIT_COMMITTER_NAME", "Alice")
            .env("GIT_COMMITTER_EMAIL", "alice@example.com")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?} failed");
    };
    run(&["init", "-q"]);
    run(&["add", "."]);
    run(&["commit", "-q", "-m", "initial fixture commit"]);
}

#[test]
fn polyglot_indexing_and_reference_rwc_filter() {
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path().canonicalize().unwrap();
    std::fs::create_dir(root.join(".git")).unwrap();
    write(
        &root,
        "app.py",
        "from util import compute\n\nclass Base:\n    pass\n\nclass Runner(Base):\n    def run(self):\n        return compute(1)\n",
    );
    write(&root, "util.py", "def compute(x):\n    return x + 1\n");
    write(
        &root,
        "web.ts",
        "export interface Store { get(): void; }\nexport class MemStore implements Store {\n    count: number = 0;\n    get(): void {\n        this.count += 1;\n        const cur = this.count;\n    }\n}\n",
    );
    write(&root, "scripts/deploy.sh", "#!/usr/bin/env bash\nsource ./lib.sh\nrun_deploy() {\n    do_step\n}\n");
    write(&root, "scripts/lib.sh", "do_step() {\n    echo ok\n}\n");
    write(&root, "bin/tool", "#!/usr/bin/env python3\ndef cli_entry():\n    return 0\n");

    let mut h = Harness::open(ws, root, "app.py");
    // Extensionless shebang script and all new languages are indexed in the arena.
    assert!(!h.app.arena.lookup("cli_entry").is_empty(), "shebang python script not indexed");
    assert!(!h.app.arena.lookup("compute").is_empty());
    assert!(!h.app.arena.lookup("MemStore").is_empty());
    assert!(!h.app.arena.lookup("do_step").is_empty());

    // `gd` jumps from Python call `compute(1)` into `util.py`.
    h.keys("8Gw"); // `return compute(1)` -> `compute`
    h.keys("gd");
    assert_eq!(h.current_file(), "util.py");

    // `gf` resolves Bash `source ./lib.sh`.
    let deploy = h.root.join("scripts/deploy.sh");
    h.app.open_path(&deploy, None, false);
    h.keys("2G");
    h.keys("gf");
    assert_eq!(h.current_file(), "scripts/lib.sh");

    // `[R]`/`[W]`/`[C]` classification and `w` filter in References drawer on `web.ts` `count`.
    let web = h.root.join("web.ts");
    h.app.open_path(&web, None, false);
    h.keys("3G"); // `    count: number = 0;` -> lands on `count`
    h.keys("gr");
    assert!(h.pump(|a| !a.drawer.refs.busy, 15));
    let screen_all = h.render();
    assert!(screen_all.contains("[W]"), "expected [W] badge:\n{screen_all}");
    assert!(screen_all.contains("[R]"), "expected [R] badge:\n{screen_all}");
    let total_all = h.app.drawer.refs.view.len();
    assert!(total_all >= 3, "{total_all}");

    // `w` cycles All -> Writes [W] -> Reads [R] -> All.
    h.keys("w");
    assert_eq!(h.app.drawer.refs.ref_filter, RefFilter::Writes);
    let writes = h.app.drawer.refs.view.len();
    assert!(writes >= 1 && writes < total_all, "writes={writes} total={total_all}");
    h.keys("w");
    assert_eq!(h.app.drawer.refs.ref_filter, RefFilter::Reads);
    assert!(!h.app.drawer.refs.view.is_empty());
    h.keys("w");
    assert_eq!(h.app.drawer.refs.ref_filter, RefFilter::All);
    assert_eq!(h.app.drawer.refs.view.len(), total_all);
}

#[test]
fn call_graph_uml_export_and_workspace_write_confirmation() {
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path().canonicalize().unwrap();
    std::fs::create_dir(root.join(".git")).unwrap();
    write(
        &root,
        "src/types.rs",
        "pub trait Worker { fn work(&self); }\npub struct Engine { core: Box<Core> }\npub struct Core {}\n",
    );
    write(
        &root,
        "src/logic.rs",
        "impl Worker for Engine { fn work(&self) { step(); } }\nfn entry() { step(); }\nfn step() { leaf(); }\nfn leaf() {}\n",
    );

    let mut h = Harness::open(ws, root, "src/logic.rs");
    // Open Call Graph on `step` (`gc`).
    h.keys("3Gw");
    h.keys("gc");
    assert!(h.pump(|a| !a.drawer.call_graph.busy && a.drawer.call_graph.graph.is_some(), 15));
    assert_eq!(h.app.drawer.active(), Tab::CallGraph);
    assert_eq!(h.app.focus, Focus::Drawer);
    let screen = h.render();
    assert!(screen.contains("Call Graph"), "{screen}");
    assert!(screen.contains("entry"), "{screen}");
    assert!(screen.contains("leaf"), "{screen}");

    // `d` cycles direction Both -> Callees -> Callers.
    h.keys("d");
    assert!(h.pump(|a| !a.drawer.call_graph.busy, 15));
    assert!(matches!(
        h.app.drawer.call_graph.graph.as_ref().unwrap().kind,
        GraphKind::CallGraph { dir: CallDir::Callees }
    ));

    // `+` increases depth, `-` decreases depth.
    let before_depth = h.app.drawer.call_graph.graph.as_ref().unwrap().depth;
    h.keys("+");
    assert!(h.pump(|a| !a.drawer.call_graph.busy, 15));
    assert_eq!(h.app.drawer.call_graph.graph.as_ref().unwrap().depth, before_depth + 1);

    // `y` + `m` copies Mermaid diagram to clipboard.
    h.keys("ym");
    let copied = h.app.clipboard_request.take().expect("mermaid copied");
    assert!(copied.contains("flowchart TD"), "{copied}");

    // Open UML for `Engine` (`gu` from `src/types.rs`) and cycle detail (`m`).
    let types = h.root.join("src/types.rs");
    h.app.open_path(&types, None, false);
    h.app.focus = Focus::Code;
    h.keys("2Gww"); // `Engine`
    h.keys("gu");
    assert!(h.pump(|a| !a.drawer.uml.busy && a.drawer.uml.graph.is_some(), 15));
    assert_eq!(h.app.drawer.active(), Tab::Uml);
    let uml_screen = h.render();
    assert!(uml_screen.contains("Engine"), "{uml_screen}");
    assert!(uml_screen.contains("Worker"), "{uml_screen}");
    assert!(uml_screen.contains("Core"), "{uml_screen}");

    h.keys("m");
    assert!(matches!(h.app.drawer.uml.graph.as_ref().unwrap().kind, GraphKind::Uml { detail: UmlDetail::All, .. }));

    // `:export-graph mermaid <outside>` writes directly without confirmation.
    let ext_dir = tempfile::tempdir().unwrap();
    let ext_file = ext_dir.path().join("diagram.mmd");
    h.command(&format!("export-graph mermaid {}", ext_file.display()));
    assert!(h.app.overlay.is_none());
    let written = std::fs::read_to_string(&ext_file).unwrap();
    assert!(written.contains("classDiagram"), "{written}");

    // Re-export without `!` refuses to overwrite existing file.
    h.command(&format!("export-graph dot {}", ext_file.display()));
    assert!(h.app.toast.as_ref().unwrap().text.contains("file exists"));

    // `:export-graph` into `.git/` is unconditionally rejected.
    let git_target = h.root.join(".git/bad.mmd");
    h.command(&format!("export-graph mermaid {}", git_target.display()));
    assert!(h.app.toast.as_ref().unwrap().text.contains(".git/"));
    assert!(!git_target.exists());

    // `:export-graph` inside the active workspace asks for confirmation first.
    let ws_target = h.root.join("arch.mmd");
    h.command(&format!("export-graph mermaid {}", ws_target.display()));
    assert!(matches!(h.app.overlay, Some(Overlay::ConfirmExport(_))));
    let confirm_screen = h.render();
    assert!(confirm_screen.contains("Confirm workspace write"), "{confirm_screen}");
    h.keys("n");
    assert!(h.app.overlay.is_none());
    assert!(!ws_target.exists(), "cancelling must not write into workspace");

    h.command(&format!("export-graph mermaid {}", ws_target.display()));
    assert!(matches!(h.app.overlay, Some(Overlay::ConfirmExport(_))));
    h.keys("y");
    assert!(h.app.overlay.is_none());
    assert!(ws_target.is_file(), "confirming writes the exported diagram");

    // Mouse: clicking `[Call Graph]` drawer tab switches back from `[UML]`.
    h.render();
    let tab_rect = h
        .app
        .hits
        .iter()
        .find_map(|r| (r.target == HitTarget::DrawerTab(Tab::CallGraph)).then_some(r.rect))
        .expect("CallGraph tab hit target");
    h.app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: tab_rect.x,
        row: tab_rect.y,
        modifiers: KeyModifiers::NONE,
    });
    assert_eq!(h.app.drawer.active(), Tab::CallGraph);
}

#[test]
fn git_blame_gutter_and_commit_viewer_end_to_end() {
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path().canonicalize().unwrap();
    write(&root, "main.rs", "fn main() {\n    let alpha = 1;\n    let beta = alpha + 2;\n}\n");
    init_git_repo(&root);

    let mut h = Harness::open(ws, root, "main.rs");
    // Render before blame to record original code gutter width.
    h.render();
    let base_gutter = h
        .app
        .hits
        .iter()
        .find_map(|r| match r.target {
            HitTarget::CodeText { gutter, .. } => Some(gutter),
            _ => None,
        })
        .unwrap();

    // `gb` turns on the inline blame gutter and loads visible lines off the UI thread.
    h.keys("gb");
    assert!(h.app.blame.enabled);
    assert!(h.pump(|a| !a.blame.busy && !a.blame.lines.is_empty(), 15));
    let screen = h.render();
    assert!(screen.contains("Alice"), "expected blame author in gutter:\n{screen}");
    let blame_gutter = h
        .app
        .hits
        .iter()
        .find_map(|r| match r.target {
            HitTarget::CodeText { gutter, .. } => Some(gutter),
            _ => None,
        })
        .unwrap();
    assert!(blame_gutter > base_gutter, "CodeText gutter must include blame width for mouse accuracy");

    // `gB` opens the transient `[Commit]` drawer tab with diff output.
    h.keys("gB");
    assert!(h.pump(|a| !a.drawer.commit.busy && !a.drawer.commit.lines.is_empty(), 15));
    assert_eq!(h.app.drawer.active(), Tab::Commit);
    assert!(h.app.drawer.visible_tabs().contains(&Tab::Commit));
    let commit_screen = h.render();
    assert!(commit_screen.contains("Commit"), "{commit_screen}");
    assert!(commit_screen.contains("initial fixture commit"), "{commit_screen}");

    // Closing the Commit tab with `q` hides the transient tab again.
    h.keys("q");
    assert!(!h.app.drawer.commit.open);
    assert!(!h.app.drawer.visible_tabs().contains(&Tab::Commit));
}

#[test]
fn commit_diff_mouse_multiline_selection_copy_and_marker_toggle() {
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path().canonicalize().unwrap();
    write(&root, "main.rs", "fn main() {\n    let old_val = 1;\n    println!(\"{old_val}\");\n}\n");
    init_git_repo(&root);

    // Second commit modifies lines and adds enough lines to exercise multi-line drag + auto-scroll.
    let mut updated = String::from("fn main() {\n    let new_val = 2;\n    let second = new_val + 1;\n\n");
    for i in 0..20 {
        updated.push_str(&format!("    let step_{i} = second + {i};\n"));
    }
    updated.push_str("    println!(\"{new_val}\");\n}\n");
    write(&root, "main.rs", &updated);
    let run_git = |args: &[&str]| {
        let st = Command::new("git")
            .arg("-C")
            .arg(&root)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Alice")
            .env("GIT_AUTHOR_EMAIL", "alice@example.com")
            .env("GIT_COMMITTER_NAME", "Alice")
            .env("GIT_COMMITTER_EMAIL", "alice@example.com")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?} failed");
    };
    run_git(&["add", "."]);
    run_git(&["commit", "-q", "-m", "second commit with multiline diff"]);

    let mut h = Harness::open(ws, root, "main.rs");
    h.render();
    // Move to line 2 (`let new_val = 2;`) and open the commit diff view (`gB`).
    h.keys("2G");
    h.keys("gB");
    assert!(h.pump(|a| !a.drawer.commit.busy && !a.drawer.commit.lines.is_empty(), 15));
    assert_eq!(h.app.drawer.active(), Tab::Commit);
    assert!(!h.app.drawer.commit.include_diff_markers, "default must exclude +/- diff markers");

    // Scroll to the hunk so `+    let new_val = 2;` is at the top of the visible commit rows.
    let first_added = h
        .app
        .drawer
        .commit
        .lines
        .iter()
        .position(|l| l == "+    let new_val = 2;")
        .expect("expected added line in diff");
    h.app.drawer.commit.scroll = first_added;
    let screen = h.render();
    assert!(screen.contains("copy:code"), "header should indicate default code copy mode:\n{screen}");

    let commit_rect = h
        .app
        .hits
        .iter()
        .rev()
        .find(|r| matches!(r.target, HitTarget::CommitText { .. }))
        .expect("CommitText hit region missing")
        .rect;

    let mouse = |h: &mut Harness, kind: MouseEventKind, x: u16, y: u16| {
        h.app.handle_mouse(MouseEvent { kind, column: x, row: y, modifiers: KeyModifiers::NONE });
    };

    // 1. Multi-line mouse drag across `+    let new_val = 2;`, `+    let second = ...;`, `+`, `+    let step_0 = ...;`
    //    starting right after `+` (column 1) on row 0 down to the right end of row 3.
    mouse(&mut h, MouseEventKind::Down(MouseButton::Left), commit_rect.x + 1, commit_rect.y);
    mouse(&mut h, MouseEventKind::Drag(MouseButton::Left), commit_rect.x + 40, commit_rect.y + 3);
    mouse(&mut h, MouseEventKind::Up(MouseButton::Left), commit_rect.x + 40, commit_rect.y + 3);
    assert!(h.app.drawer.commit.selection.is_some());
    let vis_screen = h.render();
    assert!(vis_screen.contains(" VISUAL "), "status bar should show VISUAL during commit selection:\n{vis_screen}");

    // Pressing `y` copies clean code WITHOUT +/- markers and clears the selection.
    h.key(KeyCode::Char('y'));
    assert!(h.app.drawer.commit.selection.is_none());
    let copied = h.app.clipboard_request.take().expect("clipboard request missing");
    assert_eq!(copied, "    let new_val = 2;\n    let second = new_val + 1;\n\n    let step_0 = second + 0;");

    // 2. Re-select the same 4 lines, right-click to open the Commit context menu, and verify
    //    it exposes Copy selection, Clear selection, and `[ ] Include +/- markers`.
    mouse(&mut h, MouseEventKind::Down(MouseButton::Left), commit_rect.x + 1, commit_rect.y);
    mouse(&mut h, MouseEventKind::Drag(MouseButton::Left), commit_rect.x + 40, commit_rect.y + 3);
    mouse(&mut h, MouseEventKind::Up(MouseButton::Left), commit_rect.x + 40, commit_rect.y + 3);
    mouse(&mut h, MouseEventKind::Down(MouseButton::Right), commit_rect.x + 6, commit_rect.y + 1);
    let menu_screen = h.render();
    assert!(menu_screen.contains("Copy selection"), "missing Copy selection in menu:\n{menu_screen}");
    assert!(menu_screen.contains("Clear selection"), "missing Clear selection in menu:\n{menu_screen}");
    assert!(menu_screen.contains("[ ] Include +/- markers"), "missing toggle in menu:\n{menu_screen}");

    // Navigate down to `[ ] Include +/- markers` (skipping Copy, Clear, Separator -> 2 `j` steps) and activate it.
    h.keys("jj");
    h.key(KeyCode::Enter);
    assert!(h.app.drawer.commit.include_diff_markers, "menu toggle must enable +/- markers");
    assert!(h.app.drawer.commit.selection.is_some(), "toggling +/- markers must preserve active selection");
    let toggled_screen = h.render();
    assert!(toggled_screen.contains("copy:+/-"), "header should reflect +/- copy mode:\n{toggled_screen}");

    // Right-click again: menu must now show `[x] Include +/- markers`; activate first item (`Copy selection`).
    mouse(&mut h, MouseEventKind::Down(MouseButton::Right), commit_rect.x + 6, commit_rect.y + 1);
    let menu_screen_on = h.render();
    assert!(menu_screen_on.contains("[x] Include +/- markers"), "toggle must show [x] when enabled:\n{menu_screen_on}");
    h.key(KeyCode::Enter);
    let copied_raw = h.app.clipboard_request.take().expect("clipboard request missing");
    assert_eq!(copied_raw, "+    let new_val = 2;\n+    let second = new_val + 1;\n+\n+    let step_0 = second + 0;");

    // 3. Dragging past the bottom edge auto-scrolls the diff view and extends selection across lines.
    h.key(KeyCode::Char('m')); // toggle back to excluding +/- via keyboard shortcut
    assert!(!h.app.drawer.commit.include_diff_markers);
    h.render();
    let scroll_before = h.app.drawer.commit.scroll;
    mouse(&mut h, MouseEventKind::Down(MouseButton::Left), commit_rect.x + 1, commit_rect.y);
    for _ in 0..3 {
        mouse(
            &mut h,
            MouseEventKind::Drag(MouseButton::Left),
            commit_rect.x + 40,
            commit_rect.y + commit_rect.height + 1,
        );
    }
    mouse(&mut h, MouseEventKind::Up(MouseButton::Left), commit_rect.x + 40, commit_rect.y + commit_rect.height + 1);
    assert!(h.app.drawer.commit.scroll > scroll_before, "dragging past bottom edge must auto-scroll commit diff");
    let (sel_text, sel_lines) = h.app.drawer.commit.selected_text().expect("expected auto-scrolled selection");
    assert!(sel_lines > commit_rect.height as usize, "selection must span beyond one viewport height");
    assert!(!sel_text.starts_with('+'), "excluded markers must stay stripped across auto-scroll");

    // 4. First `Esc` clears selection while keeping focus in Drawer; second `Esc` returns focus to Code.
    h.key(KeyCode::Esc);
    assert!(h.app.drawer.commit.selection.is_none());
    assert_eq!(h.app.focus, Focus::Drawer);
    h.key(KeyCode::Esc);
    assert_eq!(h.app.focus, Focus::Code);

    // 5. Starting a commit drag and opening an overlay must abort the drag cleanly.
    h.render();
    mouse(&mut h, MouseEventKind::Down(MouseButton::Left), commit_rect.x + 1, commit_rect.y);
    h.key(KeyCode::F(1));
    assert!(matches!(h.app.overlay, Some(Overlay::Help { .. })));
    mouse(&mut h, MouseEventKind::Drag(MouseButton::Left), commit_rect.x + 20, commit_rect.y + 2);
    assert!(h.app.drawer.commit.selection.is_none(), "drag behind overlay must be aborted");
    h.key(KeyCode::Esc);

    // 6. Toggle preference (`include_diff_markers`) persists when opening another commit (`gB`).
    h.app.drawer.commit.include_diff_markers = true;
    h.keys("1G");
    h.keys("gB");
    assert!(h.pump(|a| !a.drawer.commit.busy && !a.drawer.commit.lines.is_empty(), 15));
    assert!(h.app.drawer.commit.include_diff_markers, "marker toggle preference must persist across gB reloads");
}
