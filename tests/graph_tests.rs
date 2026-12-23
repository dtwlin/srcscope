//! Milestone 5 verification for Call Graphs, UML diagrams, 2D Sugiyama layered canvas
//! (full-screen `Space G`, tall-drawer `v` toggle, mouse click/drag pan/wheel, keyboard
//! `Tab`/`Shift-Tab` focus cycling, `[x/W, y/H]` pan indicator), and export security.

mod common;

use std::collections::{HashMap, HashSet};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEventKind};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use srcscope::config::Config;
use srcscope::graph::export::{ExportFormat, is_inside_workspace, render as render_export, write_export_file};
use srcscope::graph::layout::{CANVAS_MAX_NODES, CARD_MAX_WIDTH, CanvasLayout};
use srcscope::graph::model::{Graph, GraphEdge, GraphEdgeKind, GraphKind, GraphNode, NodeTarget, UmlDetail};
use srcscope::model::{LanguageId, SymbolKind, Visibility};
use srcscope::tui::app::{App, AppEvent, AppOptions, Focus, GraphViewMode, HitTarget, Overlay, Tab};
use srcscope::tui::render;
use srcscope::workspace::resolve_target;

fn make_app(
    files: &[(&str, &str)],
    open: &str,
) -> (tempfile::TempDir, tempfile::TempDir, std::path::PathBuf, App, mpsc::Receiver<AppEvent>) {
    let ws = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let root = ws.path().canonicalize().unwrap();
    std::fs::create_dir(root.join(".git")).unwrap();
    for (rel, body) in files {
        common::write(&root, rel, body);
    }
    let target = resolve_target(Some(root.join(open).to_str().unwrap()), &root).unwrap();
    let (tx, rx) = mpsc::channel();
    let app = App::new(
        AppOptions {
            target,
            cfg: Config::default(),
            config_path: None,
            config_error: None,
            editor: Some("true".into()),
            theme: Some("ansi".into()),
            ai_model: None,
            reindex: false,
            width: 160,
            data_dir: Some(data.path().to_path_buf()),
            no_lsp: true,
            trust_lsp: false,
        },
        tx,
    );
    (ws, data, root, app, rx)
}

fn pump(app: &mut App, rx: &mpsc::Receiver<AppEvent>, until: impl Fn(&App) -> bool, secs: u64) -> bool {
    let dl = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < dl {
        if until(app) {
            return true;
        }
        if let Ok(ev) = rx.recv_timeout(Duration::from_millis(10)) {
            app.handle_event(ev);
        }
        app.tick();
    }
    until(app)
}

fn draw(app: &mut App, w: u16, h: u16) -> String {
    let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
    term.draw(|f| render::draw(f, app)).unwrap();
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

fn send_key(app: &mut App, code: KeyCode, modifiers: KeyModifiers) {
    app.handle_key(crossterm::event::KeyEvent::new(code, modifiers));
}

fn send_mouse(app: &mut App, kind: MouseEventKind, column: u16, row: u16, modifiers: KeyModifiers) {
    app.handle_event(AppEvent::Input(crossterm::event::Event::Mouse(crossterm::event::MouseEvent {
        kind,
        column,
        row,
        modifiers,
    })));
}

#[test]
fn space_g_fullscreen_canvas_tab_cycle_pan_and_jump() {
    let (_ws, _data, root, mut app, rx) = make_app(
        &[(
            "src/lib.rs",
            "\
pub fn entry() {
    left_branch();
    right_branch();
}

pub fn left_branch() {
    sink();
}

pub fn right_branch() {
    sink();
}

pub fn sink() {}
",
        )],
        "src/lib.rs:1:8",
    );
    assert!(pump(&mut app, &rx, common::index_done, 20));
    assert!(!app.layout.drawer);
    assert_eq!(app.focus, Focus::Code);

    // `Space G` builds the Call Graph and opens the full-screen 2D Canvas overlay.
    send_key(&mut app, KeyCode::Char(' '), KeyModifiers::NONE);
    send_key(&mut app, KeyCode::Char('G'), KeyModifiers::NONE);
    assert!(matches!(app.overlay, Some(Overlay::GraphCanvas(_))));
    assert!(pump(&mut app, &rx, |a| a.drawer.call_graph.graph.is_some() && !a.drawer.call_graph.busy, 15));

    // Render in a wide viewport: title, boxes, pan indicator `[0/..., 0/...]`, all 4 nodes.
    let screen = draw(&mut app, 140, 40);
    assert!(screen.contains("Call Graph — 2D Canvas"), "{screen}");
    assert!(screen.contains("entry"), "{screen}");
    assert!(screen.contains("sink"), "{screen}");
    assert!(screen.contains("["), "expected pan indicator: {screen}");

    // `Tab` cycles focused node box; `Shift-Tab` cycles back.
    let first_focus = app.drawer.call_graph.canvas_focus;
    send_key(&mut app, KeyCode::Tab, KeyModifiers::NONE);
    let second_focus = app.drawer.call_graph.canvas_focus;
    assert_ne!(first_focus, second_focus, "Tab must advance focused node");
    send_key(&mut app, KeyCode::BackTab, KeyModifiers::SHIFT);
    assert_eq!(app.drawer.call_graph.canvas_focus, first_focus);

    // Toggle Tree (`v`) inside `Space G` and back to Canvas (`v`).
    send_key(&mut app, KeyCode::Char('v'), KeyModifiers::NONE);
    assert_eq!(app.drawer.call_graph.view_mode, GraphViewMode::Tree);
    let tree_screen = draw(&mut app, 140, 40);
    assert!(tree_screen.contains("Call Graph — Tree"), "{tree_screen}");
    send_key(&mut app, KeyCode::Char('v'), KeyModifiers::NONE);
    assert_eq!(app.drawer.call_graph.view_mode, GraphViewMode::Canvas);

    // Render in a tight viewport (48x14) so panning has nonzero range; test keyboard & mouse drag pan.
    let _ = draw(&mut app, 48, 14);
    send_key(&mut app, KeyCode::Char('0'), KeyModifiers::NONE);
    let _ = draw(&mut app, 48, 14);
    assert_eq!(app.drawer.call_graph.canvas_pan, (0, 0));
    send_key(&mut app, KeyCode::Char('l'), KeyModifiers::NONE);
    send_key(&mut app, KeyCode::Char('j'), KeyModifiers::NONE);
    let panned = app.drawer.call_graph.canvas_pan;
    assert!(panned.0 > 0 || panned.1 > 0, "expected h/j/k/l to pan in small viewport");

    // Mouse left-drag pans the canvas smoothly.
    let canvas_rect = app
        .hits
        .iter()
        .rev()
        .find(|r| matches!(r.target, HitTarget::GraphCanvas { full_screen: true, .. }))
        .unwrap()
        .rect;
    let before_drag = app.drawer.call_graph.canvas_pan;
    let sx = canvas_rect.x + canvas_rect.width - 2;
    let sy = canvas_rect.y + canvas_rect.height - 2;
    send_mouse(&mut app, MouseEventKind::Down(MouseButton::Left), sx, sy, KeyModifiers::NONE);
    send_mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), sx - 4, sy - 2, KeyModifiers::NONE);
    send_mouse(&mut app, MouseEventKind::Up(MouseButton::Left), sx - 4, sy - 2, KeyModifiers::NONE);
    assert!(
        app.drawer.call_graph.canvas_pan.0 >= before_drag.0 && app.drawer.call_graph.canvas_pan.1 >= before_drag.1,
        "drag left/up should pan right/down"
    );

    // Click directly on a different node box in a wide viewport to focus it, then `Enter` jumps.
    send_key(&mut app, KeyCode::Char('0'), KeyModifiers::NONE);
    let _ = draw(&mut app, 140, 40);
    let r = app
        .hits
        .iter()
        .rev()
        .find(|r| matches!(r.target, HitTarget::GraphCanvas { full_screen: true, .. }))
        .copied()
        .unwrap();
    let HitTarget::GraphCanvas { pan_x, pan_y, .. } = r.target else { unreachable!() };
    let sink_box = {
        let g = app.drawer.call_graph.graph.as_ref().unwrap();
        let sink_id = g.nodes.iter().find(|n| n.name == "sink").unwrap().id;
        app.drawer.call_graph.canvas.as_ref().unwrap().box_for(sink_id).unwrap().clone()
    };
    let click_x = r.rect.x + (sink_box.x - pan_x + 1) as u16;
    let click_y = r.rect.y + (sink_box.y - pan_y + 1) as u16;
    send_mouse(&mut app, MouseEventKind::Down(MouseButton::Left), click_x, click_y, KeyModifiers::NONE);
    send_mouse(&mut app, MouseEventKind::Up(MouseButton::Left), click_x, click_y, KeyModifiers::NONE);
    assert_eq!(app.drawer.call_graph.canvas_focus, Some(sink_box.node_id));

    send_key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(app.overlay.is_none());
    assert_eq!(app.focus, Focus::Code);
    assert!(!app.layout.drawer, "prior_drawer=false must be restored");
    assert_eq!(app.code.cur.line, 13, "cursor should jump to `pub fn sink()`");
    assert_eq!(app.code.buf.as_ref().unwrap().path, root.join("src/lib.rs"));

    // Right-click inside `Space G` opens the context menu and `Esc` returns to the canvas.
    send_key(&mut app, KeyCode::Char(' '), KeyModifiers::NONE);
    send_key(&mut app, KeyCode::Char('G'), KeyModifiers::NONE);
    let _ = draw(&mut app, 140, 40);
    send_mouse(&mut app, MouseEventKind::Down(MouseButton::Right), 20, 10, KeyModifiers::NONE);
    send_mouse(&mut app, MouseEventKind::Up(MouseButton::Right), 20, 10, KeyModifiers::NONE);
    assert!(matches!(app.overlay, Some(Overlay::ContextMenu(_))));
    let menu_screen = draw(&mut app, 140, 40);
    assert!(menu_screen.contains("Copy as"), "{menu_screen}");
    send_key(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert!(matches!(app.overlay, Some(Overlay::GraphCanvas(_))));
    send_key(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert!(app.overlay.is_none());
    assert_eq!(app.focus, Focus::Code);

    app.shutdown();
}

#[test]
fn drawer_v_toggle_requires_height_18_and_space_g_opens_uml_for_type() {
    let (_ws, _data, _root, mut app, rx) = make_app(
        &[(
            "src/types.rs",
            "\
pub trait Runner {
    fn run(&self);
}

pub struct Engine {
    pub speed: u32,
    pub rpm: u32,
}

impl Runner for Engine {
    fn run(&self) {}
}
",
        )],
        "src/types.rs:5:12",
    );
    assert!(pump(&mut app, &rx, common::index_done, 20));
    assert!(pump(&mut app, &rx, |a| a.code.buf.as_ref().is_some_and(|b| a.syntax_for(b).is_some()), 10));

    // Fresh `Space G` on a type (`Engine`) BEFORE any `gu` must auto-select UML via `cursor_is_type`.
    assert!(app.drawer.uml.graph.is_none() && app.drawer.call_graph.graph.is_none());
    send_key(&mut app, KeyCode::Char(' '), KeyModifiers::NONE);
    send_key(&mut app, KeyCode::Char('G'), KeyModifiers::NONE);
    assert!(matches!(app.overlay, Some(Overlay::GraphCanvas(s)) if s.tab == Tab::Uml));
    assert!(pump(&mut app, &rx, |a| a.drawer.uml.graph.is_some() && !a.drawer.uml.busy, 15));
    let fs = draw(&mut app, 140, 40);
    assert!(fs.contains("UML — 2D Canvas") && fs.contains("Engine"), "{fs}");
    // Close fresh Space G and reset view mode to Tree to verify drawer `v` height>=18 check.
    send_key(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    app.drawer.uml.view_mode = GraphViewMode::Tree;

    // Open UML drawer via `gu`.
    send_key(&mut app, KeyCode::Char('g'), KeyModifiers::NONE);
    send_key(&mut app, KeyCode::Char('u'), KeyModifiers::NONE);
    assert!(pump(&mut app, &rx, |a| a.drawer.uml.graph.is_some() && !a.drawer.uml.busy, 15));

    // Default drawer height is 12 (< 18): pressing `v` explains the height requirement.
    let _ = draw(&mut app, 140, 40);
    send_key(&mut app, KeyCode::Char('v'), KeyModifiers::NONE);
    assert_eq!(app.drawer.uml.view_mode, GraphViewMode::Tree);
    assert!(app.toast.as_ref().unwrap().text.contains("18"));

    // Grow drawer height to 20 and render on a tall terminal (140x50) -> `v` switches to Canvas.
    app.layout.drawer_height = 20;
    let _ = draw(&mut app, 140, 50);
    send_key(&mut app, KeyCode::Char('v'), KeyModifiers::NONE);
    assert_eq!(app.drawer.uml.view_mode, GraphViewMode::Canvas);
    let screen = draw(&mut app, 140, 50);
    assert!(screen.contains("Engine"), "{screen}");
    assert!(screen.contains("["), "inline canvas must show pan indicator: {screen}");
    assert!(
        app.hits.iter().any(|r| matches!(r.target, HitTarget::GraphCanvas { tab: Tab::Uml, full_screen: false, .. }))
    );

    // `Space G` expands the active UML tab directly into full-screen canvas.
    send_key(&mut app, KeyCode::Char(' '), KeyModifiers::NONE);
    send_key(&mut app, KeyCode::Char('G'), KeyModifiers::NONE);
    assert!(matches!(app.overlay, Some(Overlay::GraphCanvas(s)) if s.tab == Tab::Uml));
    let fs = draw(&mut app, 140, 40);
    assert!(fs.contains("UML — 2D Canvas"), "{fs}");
    app.shutdown();
}

#[test]
fn canvas_layout_and_adversarial_export_security() {
    let hostile = "Evil\n!include /etc/passwd\n%%{init:{'theme':'dark'}}%%\noperator<<\nMap<K, V>\u{1b}[31m";
    let mut nodes = vec![GraphNode {
        id: 0,
        symbol_id: Some(1),
        name: hostile.into(),
        qualified_name: hostile.into(),
        kind: SymbolKind::Class,
        visibility: Visibility::Public,
        lang: LanguageId::Cpp,
        target: Some(NodeTarget { rel_path: "a.hpp".into(), line: 0, col: 0, symbol_id: Some(1) }),
        fields: Vec::new(),
        methods: Vec::new(),
        candidates: Vec::new(),
        external: false,
    }];
    let mut edges = Vec::new();
    for i in 1..30 {
        nodes.push(GraphNode {
            id: i,
            symbol_id: Some(i as i64 + 1),
            name: format!("Node_{i}"),
            qualified_name: format!("ns::Node_{i}"),
            kind: SymbolKind::Class,
            visibility: Visibility::Public,
            lang: LanguageId::Cpp,
            target: None,
            fields: Vec::new(),
            methods: Vec::new(),
            candidates: Vec::new(),
            external: i > 20,
        });
        edges.push(GraphEdge {
            from: 0,
            to: i,
            kind: if i % 2 == 0 { GraphEdgeKind::Extends } else { GraphEdgeKind::Composes },
            label: None,
            heuristic: true,
            call_site: None,
        });
    }
    // Add cycle & cross-edge.
    edges.push(GraphEdge {
        from: 2,
        to: 0,
        kind: GraphEdgeKind::Implements,
        label: None,
        heuristic: false,
        call_site: None,
    });
    let g = Graph {
        title: "UML".into(),
        kind: GraphKind::Uml { detail: UmlDetail::All, file_scope: false },
        depth: 2,
        roots: vec![0],
        nodes,
        edges,
        capped: HashMap::new(),
        notes: Vec::new(),
        exact_server: None,
        deepened: Default::default(),
        collapsed: Default::default(),
        entry_paths: None,
    };

    let lay = CanvasLayout::build(&g, &HashSet::new(), Some(0));
    assert!(lay.boxes.len() <= CANVAS_MAX_NODES);
    assert!(lay.omitted_nodes >= 6);
    for b in &lay.boxes {
        assert!(b.width <= CARD_MAX_WIDTH);
    }

    let mmd = render_export(&g, ExportFormat::Mermaid);
    assert!(!mmd.contains("%%{init"), "Mermaid directive must be neutralized: {mmd}");
    assert!(!mmd.contains('\u{1b}'));
    let puml = render_export(&g, ExportFormat::PlantUml);
    assert!(!puml.lines().any(|l| l.trim_start().starts_with("!include")), "PlantUML !include must be neutralized");
    let dot = render_export(&g, ExportFormat::Dot);
    assert!(dot.contains("n0"));

    // File export guards: `.git/`, `O_EXCL`, symlink refusal, workspace-path detection.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::create_dir(root.join(".git")).unwrap();
    assert!(write_export_file(&root.join(".git/evil.mmd"), "x", true).is_err());
    let out = root.join("diagram.mmd");
    assert!(is_inside_workspace(&out, &root));
    write_export_file(&out, "first", false).unwrap();
    assert!(write_export_file(&out, "second", false).is_err(), "O_EXCL must reject overwrite without !");
    #[cfg(unix)]
    {
        let link = root.join("link.mmd");
        std::os::unix::fs::symlink(&out, &link).unwrap();
        assert!(write_export_file(&link, "x", true).is_err(), "O_NOFOLLOW must reject symlinks");
    }
}

#[test]
fn graph_canvas_overlay_preserves_drawer_export_confirm_and_auto_center() {
    let (_ws, _data, root, mut app, rx) = make_app(
        &[(
            "src/lib.rs",
            "\
fn alpha() {
    beta();
}
fn beta() {
    gamma();
}
fn gamma() {}
",
        )],
        "src/lib.rs:1:4",
    );
    assert!(pump(&mut app, &rx, common::index_done, 20));
    assert!(pump(&mut app, &rx, |a| a.code.buf.as_ref().is_some_and(|b| a.syntax_for(b).is_some()), 10));

    // 1. Fresh `Space G` when no graph is loaded must NOT force the bottom drawer open or steal `self.focus`.
    assert!(!app.layout.drawer);
    assert_eq!(app.focus, Focus::Code);
    send_key(&mut app, KeyCode::Char(' '), KeyModifiers::NONE);
    send_key(&mut app, KeyCode::Char('G'), KeyModifiers::NONE);
    assert!(matches!(app.overlay, Some(Overlay::GraphCanvas(s)) if s.tab == Tab::CallGraph));
    assert!(!app.layout.drawer, "Space G must not force drawer open behind the overlay");
    assert_eq!(app.focus, Focus::Code, "Space G must not clobber underlying pane focus");
    assert!(pump(&mut app, &rx, |a| a.drawer.call_graph.graph.is_some() && !a.drawer.call_graph.busy, 15));

    // 2. While `Overlay::GraphCanvas` is active AND a tall drawer is also open, drawing a frame must
    //    NOT let the hidden drawer overwrite `canvas_view` or consume `canvas_auto_center` before the
    //    full-screen overlay renders.
    app.layout.drawer = true;
    app.layout.drawer_height = 20;
    app.drawer.call_graph.canvas_auto_center = true;
    let _ = draw(&mut app, 140, 44);
    assert!(
        app.drawer.call_graph.canvas_view.1 >= 30,
        "full-screen canvas must own canvas_view height, got {:?}",
        app.drawer.call_graph.canvas_view
    );
    assert!(!app.drawer.call_graph.canvas_auto_center);

    // 3. Exporting to a workspace path via `:export-graph` from `Space G` shows `ConfirmExport` and
    //    restores `Overlay::GraphCanvas` on both cancel (Esc / outside click) and confirm (`y`).
    let inside = root.join("exported.mmd");
    send_key(&mut app, KeyCode::Char('x'), KeyModifiers::NONE);
    assert!(app.prompt.is_some());
    for c in inside.to_string_lossy().chars() {
        send_key(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
    }
    send_key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(matches!(app.overlay, Some(Overlay::ConfirmExport(_))));
    // Cancel via Esc -> must return to `Overlay::GraphCanvas`, NOT drop the canvas overlay.
    send_key(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert!(matches!(app.overlay, Some(Overlay::GraphCanvas(s)) if s.tab == Tab::CallGraph));
    assert!(!inside.exists());

    // Trigger ConfirmExport again and cancel via outside mouse click -> must also restore `Overlay::GraphCanvas`.
    send_key(&mut app, KeyCode::Char('x'), KeyModifiers::NONE);
    for c in inside.to_string_lossy().chars() {
        send_key(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
    }
    send_key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(matches!(app.overlay, Some(Overlay::ConfirmExport(_))));
    let _ = draw(&mut app, 140, 44);
    send_mouse(&mut app, MouseEventKind::Down(MouseButton::Left), 0, 0, KeyModifiers::NONE);
    assert!(matches!(app.overlay, Some(Overlay::GraphCanvas(s)) if s.tab == Tab::CallGraph));

    // Trigger ConfirmExport and confirm via `y` -> writes file and restores `Overlay::GraphCanvas`.
    send_key(&mut app, KeyCode::Char('x'), KeyModifiers::NONE);
    for c in inside.to_string_lossy().chars() {
        send_key(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
    }
    send_key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(matches!(app.overlay, Some(Overlay::ConfirmExport(_))));
    send_key(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
    assert!(inside.exists(), "confirmed export must write file");
    assert!(matches!(app.overlay, Some(Overlay::GraphCanvas(s)) if s.tab == Tab::CallGraph));
    app.shutdown();
}

#[test]
fn graph_method_body_uml_export_overwrite_yank_cancel_and_wide_glyph_clip() {
    let (_ws, _data, root, mut app, rx) = make_app(
        &[(
            "src/types.rs",
            "\
pub struct 日本語引擎 {
    pub speed: u32,
}

impl 日本語引擎 {
    pub fn boost(&self) -> u32 {
        self.speed + 1
    }
}
",
        )],
        "src/types.rs:7:9", // inside `boost` method body (NOT on struct line)
    );
    assert!(pump(&mut app, &rx, common::index_done, 20));
    assert!(pump(&mut app, &rx, |a| a.code.buf.as_ref().is_some_and(|b| a.syntax_for(b).is_some()), 10));

    // 1. `gu` inside method body resolves enclosing owner type (`日本語引擎`).
    send_key(&mut app, KeyCode::Char('g'), KeyModifiers::NONE);
    send_key(&mut app, KeyCode::Char('u'), KeyModifiers::NONE);
    assert!(pump(&mut app, &rx, |a| a.drawer.uml.graph.is_some() && !a.drawer.uml.busy, 15));
    let g = app.drawer.uml.graph.as_ref().unwrap();
    assert!(g.nodes.iter().any(|n| n.name == "日本語引擎"), "{:?}", g.nodes);

    // 2. `Space G` + `y` format-key cancel via `Esc` clears `awaiting_yank_format` without closing canvas.
    send_key(&mut app, KeyCode::Char(' '), KeyModifiers::NONE);
    send_key(&mut app, KeyCode::Char('G'), KeyModifiers::NONE);
    assert!(matches!(app.overlay, Some(Overlay::GraphCanvas(_))));
    send_key(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
    assert!(app.drawer.uml.awaiting_yank_format);
    send_key(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert!(!app.drawer.uml.awaiting_yank_format);
    assert!(matches!(app.overlay, Some(Overlay::GraphCanvas(_))), "Esc cancels yank mode, not canvas");

    // 3. Narrow render & horizontal pan across wide CJK card exercises right-edge wide-glyph clipping
    //    and `WIDE_CONT` replacement without panicking.
    let _ = draw(&mut app, 24, 16);
    for pan_x in 0..16 {
        app.drawer.uml.canvas_auto_center = false;
        app.drawer.uml.canvas_pan.0 = pan_x;
        let _ = draw(&mut app, 18, 16);
    }

    // 4. `:export-graph!` overwrites existing file after ConfirmExport, and `:export-graph` rejects bad paths/formats.
    let dest = root.join("overwrite.mmd");
    std::fs::write(&dest, "old content").unwrap();
    let run_cmd = |app: &mut App, cmd: &str| {
        send_key(app, KeyCode::Char(':'), KeyModifiers::NONE);
        for c in cmd.chars() {
            send_key(app, KeyCode::Char(c), KeyModifiers::NONE);
        }
        send_key(app, KeyCode::Enter, KeyModifiers::NONE);
    };
    send_key(&mut app, KeyCode::Esc, KeyModifiers::NONE); // close canvas
    run_cmd(&mut app, &format!("export-graph mermaid {}", dest.display()));
    assert!(matches!(app.overlay, Some(Overlay::ConfirmExport(_))));
    send_key(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
    assert_eq!(std::fs::read_to_string(&dest).unwrap(), "old content", "non-bang export must not overwrite");
    assert!(app.toast.as_ref().is_some_and(|t| t.text.contains("exists")));

    run_cmd(&mut app, &format!("export-graph! mermaid {}", dest.display()));
    assert!(matches!(app.overlay, Some(Overlay::ConfirmExport(_))));
    send_key(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
    assert!(std::fs::read_to_string(&dest).unwrap().contains("classDiagram"), "bang export must overwrite");

    // Invalid format error toast.
    run_cmd(&mut app, "export-graph badfmt out.txt");
    assert!(app.toast.as_ref().is_some_and(|t| t.text.contains("unknown format")));
    app.shutdown();
}
