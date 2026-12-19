//! End-to-end Milestone 3 tests: Workspace Trust gate, mock stdio LSP lifecycle,
//! server-to-client request handling, `$/progress` 0ms local fallback, exact
//! `$/cancelRequest` on superseded requests, `didClose` on LRU eviction, `clangd`
//! header-only -> `.S` Assembly merge, `gt`/`gI`/`gr`/`K`/`gc`, and `srcscope eval`.

mod common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::Value;

use common::{index_done, write};
use srcscope::config::{Config, LspServerOverride};
use srcscope::eval::{self, EvalOptions};
use srcscope::lsp::client::ServerState;
use srcscope::lsp::registry::LspServerId;
use srcscope::nav::buffer::BufferCache;
use srcscope::tui::app::{App, AppEvent, AppOptions, HitTarget, Overlay, Tab};
use srcscope::tui::render;
use srcscope::workspace::resolve_target;

const W: u16 = 140;
const H: u16 = 36;

/// Self-contained Python 3 mock LSP server speaking JSON-RPC 2.0 over stdio.
/// Logs every received JSON-RPC message (including responses to server-to-client requests,
/// `$/cancelRequest`, `didOpen`, `didClose`, `shutdown`, `exit`) as JSONL to `--trace`.
const MOCK_LSP_PY: &str = r#"#!/usr/bin/env python3
import json
import os
import sys
import threading
import time
import urllib.parse

args = sys.argv[1:]
trace_path = None
gate_path = None
stall_line = -1
delay_ms = 0
stall_refs = False
cancel_refs = False
stall_outgoing = False
crash_outgoing = False
error_outgoing = False
root_dir = os.getcwd()

i = 0
while i < len(args):
    if args[i] == "--trace" and i + 1 < len(args):
        trace_path = args[i + 1]
        i += 2
    elif args[i] == "--gate" and i + 1 < len(args):
        gate_path = args[i + 1]
        i += 2
    elif args[i] == "--stall-line" and i + 1 < len(args):
        stall_line = int(args[i + 1])
        i += 2
    elif args[i] == "--delay-ms" and i + 1 < len(args):
        delay_ms = int(args[i + 1])
        i += 2
    elif args[i] == "--stall-refs":
        stall_refs = True
        i += 1
    elif args[i] == "--cancel-refs":
        cancel_refs = True
        i += 1
    elif args[i] == "--stall-outgoing":
        stall_outgoing = True
        i += 1
    elif args[i] == "--crash-outgoing":
        crash_outgoing = True
        i += 1
    elif args[i] == "--error-outgoing":
        error_outgoing = True
        i += 1
    else:
        i += 1

write_lock = threading.Lock()
trace_lock = threading.Lock()

def log_trace(obj):
    if not trace_path:
        return
    with trace_lock:
        with open(trace_path, "a", encoding="utf-8") as f:
            f.write(json.dumps(obj) + "\n")
            f.flush()

def send(obj):
    body = json.dumps(obj).encode("utf-8")
    header = f"Content-Length: {len(body)}\r\n\r\n".encode("ascii")
    with write_lock:
        sys.stdout.buffer.write(header + body)
        sys.stdout.buffer.flush()

def send_maybe_delayed(obj):
    if delay_ms > 0:
        def _later():
            time.sleep(delay_ms / 1000.0)
            send(obj)
        threading.Thread(target=_later, daemon=True).start()
    else:
        send(obj)

def path_uri(rel):
    p = os.path.realpath(os.path.join(root_dir, rel))
    return "file://" + urllib.parse.quote(p, safe="/")

def read_msg():
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        s = line.decode("ascii", errors="replace").strip()
        if not s:
            break
        if ":" in s:
            k, v = s.split(":", 1)
            headers[k.strip().lower()] = v.strip()
    n = int(headers.get("content-length", "0"))
    if n <= 0:
        return None
    body = sys.stdin.buffer.read(n)
    if len(body) < n:
        return None
    return json.loads(body.decode("utf-8"))

def release_progress_when_ready():
    while gate_path and not os.path.exists(gate_path):
        time.sleep(0.02)
    send({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": "idx-1", "value": {"kind": "end"}}})

while True:
    msg = read_msg()
    if msg is None:
        break
    log_trace(msg)
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}

    if method == "initialize":
        if params.get("rootUri", "").startswith("file://"):
            root_dir = urllib.parse.unquote(params["rootUri"][len("file://"):])
        # Exercise server-to-client requests (must receive valid replies, and applyEdit must fail).
        send({"jsonrpc": "2.0", "id": 9001, "method": "window/workDoneProgress/create", "params": {"token": "idx-1"}})
        send({"jsonrpc": "2.0", "id": 9002, "method": "workspace/configuration", "params": {"items": [{"section": "clangd"}]}})
        send({"jsonrpc": "2.0", "id": 9003, "method": "workspace/applyEdit", "params": {"edit": {}}})
        if gate_path:
            send({
                "jsonrpc": "2.0",
                "method": "$/progress",
                "params": {"token": "idx-1", "value": {"kind": "begin", "title": "indexing", "percentage": 25}},
            })
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "capabilities": {
                    "positionEncoding": "utf-8",
                    "definitionProvider": True,
                    "declarationProvider": True,
                    "typeDefinitionProvider": True,
                    "implementationProvider": True,
                    "referencesProvider": True,
                    "hoverProvider": True,
                    "callHierarchyProvider": True,
                }
            },
        })
        if gate_path:
            threading.Thread(target=release_progress_when_ready, daemon=True).start()
    elif method == "textDocument/definition":
        line = params.get("position", {}).get("line", 0)
        if line == stall_line:
            # Deliberately stall so the client sends $/cancelRequest.
            continue
        uri = params.get("textDocument", {}).get("uri", "")
        if uri.endswith("/err_fallback.c"):
            send({"jsonrpc": "2.0", "id": req_id, "error": {"code": -32603, "message": "boom"}})
            continue
        line_text = ""
        if uri.startswith("file://"):
            p = urllib.parse.unquote(uri[len("file://"):])
            try:
                with open(p, "r", encoding="utf-8") as f:
                    lines = f.read().splitlines()
                    if 0 <= line < len(lines):
                        line_text = lines[line]
            except OSError:
                pass
        if "start_kernel" in line_text:
            # Header-only clangd answer for `start_kernel()` -> srcscope merges arch/entry.S!
            send_maybe_delayed({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "uri": path_uri("include/boot.h"),
                    "range": {"start": {"line": 0, "character": 5}, "end": {"line": 0, "character": 17}},
                },
            })
        else:
            send_maybe_delayed({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "uri": path_uri("src/helper.c"),
                    "range": {"start": {"line": 0, "character": 4}, "end": {"line": 0, "character": 10}},
                },
            })
    elif method == "textDocument/declaration":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "uri": path_uri("include/boot.h"),
                "range": {"start": {"line": 0, "character": 5}, "end": {"line": 0, "character": 17}},
            },
        })
    elif method == "textDocument/typeDefinition":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "uri": path_uri("include/boot.h"),
                "range": {"start": {"line": 1, "character": 7}, "end": {"line": 1, "character": 14}},
            },
        })
    elif method == "textDocument/implementation":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": [
                {
                    "uri": path_uri("src/helper.c"),
                    "range": {"start": {"line": 0, "character": 4}, "end": {"line": 0, "character": 10}},
                }
            ],
        })
    elif method == "textDocument/references":
        if stall_refs:
            continue
        if cancel_refs:
            send({"jsonrpc": "2.0", "id": req_id, "error": {"code": -32800, "message": "RequestCancelled"}})
            continue
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": [
                {"uri": path_uri("src/helper.c"), "range": {"start": {"line": 0, "character": 4}, "end": {"line": 0, "character": 10}}},
                {"uri": path_uri("src/main.c"), "range": {"start": {"line": 4, "character": 11}, "end": {"line": 4, "character": 17}}},
            ],
        })
    elif method == "textDocument/hover":
        uri = params.get("textDocument", {}).get("uri", "")
        if uri.endswith("/err_fallback.c"):
            send({"jsonrpc": "2.0", "id": req_id, "error": {"code": -32603, "message": "hover boom"}})
            continue
        send_maybe_delayed({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "contents": {
                    "kind": "markdown",
                    "value": "```c\nint helper(int x)\n```\nExact hover from mock clangd.",
                }
            },
        })
    elif method == "textDocument/prepareCallHierarchy":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": [{
                "name": "helper",
                "kind": 12,
                "uri": path_uri("src/helper.c"),
                "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 25}},
                "selectionRange": {"start": {"line": 0, "character": 4}, "end": {"line": 0, "character": 10}},
            }],
        })
    elif method == "callHierarchy/incomingCalls":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": [{
                "from": {
                    "name": "main",
                    "kind": 12,
                    "uri": path_uri("src/main.c"),
                    "range": {"start": {"line": 2, "character": 0}, "end": {"line": 5, "character": 1}},
                    "selectionRange": {"start": {"line": 2, "character": 4}, "end": {"line": 2, "character": 8}},
                },
                "fromRanges": [],
            }],
        })
    elif method == "callHierarchy/outgoingCalls":
        if crash_outgoing:
            sys.exit(1)
        if error_outgoing:
            send({"jsonrpc": "2.0", "id": req_id, "error": {"code": -32801, "message": "ContentModified"}})
            continue
        if stall_outgoing:
            continue
        send({"jsonrpc": "2.0", "id": req_id, "result": []})
    elif method == "shutdown":
        send({"jsonrpc": "2.0", "id": req_id, "result": None})
    elif method == "exit":
        break
"#;

fn write_mock_lsp(dir: &Path) -> PathBuf {
    let script = dir.join("mock_lsp.py");
    std::fs::write(&script, MOCK_LSP_PY).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    script
}

fn read_trace(path: &Path) -> Vec<Value> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).collect()
}

struct Harness {
    _ws: tempfile::TempDir,
    _data: tempfile::TempDir,
    _tools: tempfile::TempDir,
    root: PathBuf,
    trace: PathBuf,
    gate: PathBuf,
    app: App,
    rx: Receiver<AppEvent>,
}

impl Harness {
    fn new(use_gate: bool, stall_line: Option<usize>, trust_lsp: bool) -> Harness {
        Self::new_with_args(use_gate, stall_line, "", trust_lsp)
    }

    fn new_with_args(use_gate: bool, stall_line: Option<usize>, extra_args: &str, trust_lsp: bool) -> Harness {
        let ws = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let tools = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        std::fs::create_dir(root.join(".git")).unwrap();
        write(&root, "include/boot.h", "void start_kernel(void);\nstruct Context { int id; };\nint helper(int x);\n");
        write(&root, "arch/entry.S", ".globl _start_kernel\n_start_kernel:\n    ret\n");
        write(&root, "src/helper.c", "int helper(int x) { return x + 1; }\n");
        write(
            &root,
            "src/main.c",
            "#include \"boot.h\"\n\nint main(void) {\n    start_kernel();\n    return helper(1);\n}\n",
        );

        let script = write_mock_lsp(tools.path());
        let trace = tools.path().join("trace.jsonl");
        let gate = tools.path().join("release.gate");
        let mut cmd = format!("{} --trace {}", script.display(), trace.display());
        if use_gate {
            cmd.push_str(&format!(" --gate {}", gate.display()));
        }
        if let Some(sl) = stall_line {
            cmd.push_str(&format!(" --stall-line {sl}"));
        }
        if !extra_args.is_empty() {
            cmd.push(' ');
            cmd.push_str(extra_args);
        }

        let mut cfg = Config::default();
        cfg.lsp.servers = HashMap::from([(
            "clangd".into(),
            LspServerOverride { command: Some(cmd), disabled: false, initialization_options: None },
        )]);

        let target = resolve_target(Some(root.join("src/main.c").to_str().unwrap()), &root).unwrap();
        let (tx, rx) = mpsc::channel();
        let app = App::new(
            AppOptions {
                target,
                cfg,
                config_path: None,
                config_error: None,
                editor: Some("true".into()),
                theme: Some("ansi".into()),
                ai_model: None,
                reindex: false,
                width: W,
                data_dir: Some(data.path().to_path_buf()),
                no_lsp: false,
                trust_lsp,
            },
            tx,
        );
        let mut h = Harness { _ws: ws, _data: data, _tools: tools, root, trace, gate, app, rx };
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

#[test]
fn untrusted_blocks_lsp_spawn_progress_falls_back_in_0ms_and_ready_enables_exact_features() {
    let mut h = Harness::new(true, None, false);

    // 1. Default untrusted: ZERO LSP process spawned, status shows `:trust clangd`.
    assert!(!h.app.lsp.is_trusted());
    assert!(!h.trace.exists(), "untrusted workspace must never spawn an LSP process");
    let screen = h.render();
    assert!(screen.contains(":trust clangd"), "expected untrusted hint in status bar:\n{screen}");

    // 2. `:trust` starts clangd, which holds $/progress Indexing until `gate` is touched.
    h.command("trust");
    assert!(h.app.lsp.is_trusted());
    assert!(
        h.pump(
            |a| matches!(
                a.lsp.running_client(LspServerId::Clangd).map(|c| c.state()),
                Some(ServerState::Indexing { .. })
            ),
            10
        ),
        "clangd did not reach Indexing state"
    );

    // While Indexing, `gd` on `helper(1)` (line 5) MUST fall back immediately to local index (0ms)!
    h.keys("5Gw"); // `return helper(1);` -> `helper`
    h.keys("gd");
    assert_eq!(h.current_file(), "src/helper.c", "gd during $/progress must fall back locally immediately");
    assert!(h.app.toast.as_ref().unwrap().text.contains("Heuristic"), "{:?}", h.app.toast.as_ref().map(|t| &t.text));

    // Jump back to `src/main.c` and release $/progress -> server becomes Ready.
    h.key(KeyCode::Backspace);
    assert_eq!(h.current_file(), "src/main.c");
    std::fs::write(&h.gate, "go").unwrap();
    assert!(
        h.pump(
            |a| a.lsp.ready_client(srcscope::model::LanguageId::C).is_some()
                && a.lsp.status_badge(Some(srcscope::model::LanguageId::C)).text.contains("LSP: clangd"),
            10
        ),
        "clangd did not become Ready after $/progress end"
    );
    let ready_screen = h.render();
    assert!(ready_screen.contains("LSP: clangd"), "expected exact LSP status badge:\n{ready_screen}");

    // 3. `clangd` header-only `gd` on `start_kernel()` (line 4) merges local `arch/entry.S`!
    h.keys("4G"); // `    start_kernel();`
    h.keys("gd");
    assert!(h.pump(|a| a.code.buf.as_ref().is_some_and(|b| b.path.ends_with("arch/entry.S")), 10));
    assert_eq!(h.current_file(), "arch/entry.S");
    assert!(
        h.app.toast.as_ref().unwrap().text.contains("Assembly"),
        "expected clangd + Assembly merge toast: {:?}",
        h.app.toast.as_ref().map(|t| &t.text)
    );
    // Alternates (`gL`) includes the header from clangd too.
    assert!(h.app.alternates.as_ref().is_some_and(|al| al.cands.len() == 2));

    // Return to `src/main.c` line 5 (`helper`).
    h.key(KeyCode::Backspace);
    h.keys("5Gw");

    // 4. `gt` (type definition) via trusted LSP jumps to `include/boot.h:2`.
    h.keys("gt");
    assert!(h.pump(|a| a.code.buf.as_ref().is_some_and(|b| b.path.ends_with("include/boot.h")), 10));
    assert_eq!(h.app.code.cur.line, 1);

    // 5. Return and test `gI` (implementations), `K` (exact hover), `gr` (exact refs), `gc` (exact call hierarchy).
    h.key(KeyCode::Backspace);
    h.keys("5Gw");
    h.keys("gI");
    assert!(h.pump(|a| a.code.buf.as_ref().is_some_and(|b| b.path.ends_with("src/helper.c")), 10));
    assert!(h.app.toast.as_ref().unwrap().text.contains("Exact (LSP: clangd)"));

    h.key(KeyCode::Backspace);
    h.keys("5Gw");
    h.keys("K");
    assert!(h.pump(|a| matches!(a.overlay, Some(Overlay::Hover(_))), 10));
    if let Some(Overlay::Hover(hv)) = &h.app.overlay {
        assert!(hv.title.contains("Exact (LSP: clangd)"), "{}", hv.title);
        assert!(hv.doc.iter().any(|l| l.contains("Exact hover from mock clangd")));
    }
    h.key(KeyCode::Esc);

    h.keys("gr");
    assert!(h.pump(|a| !a.drawer.refs.busy && !a.drawer.refs.hits.is_empty(), 10));
    assert_eq!(h.app.drawer.refs.exact_server, Some("clangd"));
    let refs_screen = h.render();
    assert!(refs_screen.contains("Exact (LSP: clangd)"), "{refs_screen}");

    h.key(KeyCode::Esc);
    h.keys("gc");
    assert!(h.pump(|a| !a.drawer.call_graph.busy && a.drawer.call_graph.graph.is_some(), 10));
    assert_eq!(h.app.drawer.active(), Tab::CallGraph);
    assert_eq!(h.app.drawer.call_graph.graph.as_ref().unwrap().exact_server, Some("clangd"));

    // 6. Sticky Context Preview (`Space p`) upgrades to `Exact (LSP: clangd)` without changing JumpStack.
    h.key(KeyCode::Esc); // return to Code focus
    h.keys("5Gw");
    let jump_depth_before = h.app.jumps.depth();
    h.keys(" p");
    assert!(
        h.pump(
            |a| a.preview.target.as_ref().is_some_and(|t| t.provenance == srcscope::intel::Provenance::Exact("clangd")),
            10
        ),
        "Space p preview did not upgrade to Exact LSP provenance"
    );
    assert_eq!(h.app.jumps.depth(), jump_depth_before, "Space p must not mutate JumpStack");
    h.keys(" p"); // close preview

    // 7. `:lsp` overlay opens and mouse click outside dismisses it.
    h.command("lsp");
    assert!(matches!(h.app.overlay, Some(Overlay::LspStatus { .. })));
    let lsp_screen = h.render();
    assert!(lsp_screen.contains("Language Servers (LSP)"), "{lsp_screen}");
    assert!(lsp_screen.contains("ready"), "{lsp_screen}");
    assert!(h.app.hits.iter().any(|r| matches!(r.target, HitTarget::LspStatus { .. })));
    h.app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 0,
        row: 0,
        modifiers: KeyModifiers::NONE,
    });
    assert!(h.app.overlay.is_none());

    // 7. `:untrust` revokes trust and initiates non-blocking server teardown; `shutdown()`
    // joins the async teardown cleanly so no child process is orphaned on exit.
    h.command("untrust");
    assert!(!h.app.lsp.is_trusted());
    assert!(h.app.lsp.ready_client(srcscope::model::LanguageId::C).is_none());
    h.app.shutdown();

    // Verify server-to-client replies & shutdown handshake in trace.
    let msgs = read_trace(&h.trace);
    assert!(msgs.iter().any(|m| m.get("id") == Some(&serde_json::json!(9001)) && m["result"].is_null()));
    assert!(
        msgs.iter().any(|m| m.get("id") == Some(&serde_json::json!(9002)) && m["result"] == serde_json::json!([null]))
    );
    assert!(
        msgs.iter()
            .any(|m| m.get("id") == Some(&serde_json::json!(9003)) && m["error"]["code"] == serde_json::json!(-32601)),
        "read-only viewer must reject workspace/applyEdit"
    );
    assert!(msgs.iter().any(|m| m.get("method") == Some(&serde_json::json!("shutdown"))));
    assert!(msgs.iter().any(|m| m.get("method") == Some(&serde_json::json!("exit"))));
}

#[test]
fn superseded_request_sends_exact_cancel_and_lru_eviction_sends_did_close() {
    // Stall line 4 (0-based line 4 = 1-based line 5: `return helper(1);`).
    let mut h = Harness::new(false, Some(4), true);
    assert!(
        h.pump(|a| a.lsp.ready_client(srcscope::model::LanguageId::C).is_some(), 10),
        "trusted clangd did not become Ready"
    );

    // Trigger stalled `gd` on line 5 (`helper`), then immediately supersede with `gd` on line 4 (`start_kernel`).
    h.keys("5Gw");
    h.keys("gd");
    // Give the mock server a moment to receive the first request before cancelling.
    std::thread::sleep(Duration::from_millis(40));
    h.keys("4G");
    h.keys("gd");
    assert!(h.pump(|a| a.code.buf.as_ref().is_some_and(|b| b.path.ends_with("arch/entry.S")), 10));

    // Exercise LRU buffer eviction -> `textDocument/didClose`.
    write(&h.root, "src/big1.c", &format!("int b1(void) {{ return 1; }}\n// {}\n", "x".repeat(4096)));
    write(&h.root, "src/big2.c", &format!("int b2(void) {{ return 2; }}\n// {}\n", "y".repeat(4096)));
    write(&h.root, "src/big3.c", &format!("int b3(void) {{ return 3; }}\n// {}\n", "z".repeat(4096)));
    h.app.buffers = BufferCache::new(1024);
    let p1 = h.root.join("src/big1.c").canonicalize().unwrap();
    let p2 = h.root.join("src/big2.c").canonicalize().unwrap();
    let p3 = h.root.join("src/big3.c").canonicalize().unwrap();
    h.app.open_path(&p1, None, false);
    h.app.open_path(&p2, None, false);
    h.app.open_path(&p3, None, false);
    // Modify `p3` on disk and `:reload` -> sends `didClose` + `didOpen` with fresh text.
    write(&h.root, "src/big3.c", "int b3(void) { return 300; }\n");
    h.command("reload");
    // Give stdin/stdout pipes a beat before shutdown.
    std::thread::sleep(Duration::from_millis(80));
    h.app.shutdown();

    let msgs = read_trace(&h.trace);
    let stalled_id = msgs
        .iter()
        .find(|m| {
            m.get("method") == Some(&serde_json::json!("textDocument/definition"))
                && m["params"]["position"]["line"] == serde_json::json!(4)
        })
        .expect("expected stalled definition request in trace")["id"]
        .clone();
    assert!(
        msgs.iter()
            .any(|m| m.get("method") == Some(&serde_json::json!("$/cancelRequest")) && m["params"]["id"] == stalled_id),
        "expected $/cancelRequest for exact superseded id {stalled_id}: {msgs:?}"
    );
    assert!(
        msgs.iter().any(|m| {
            m.get("method") == Some(&serde_json::json!("textDocument/didClose"))
                && m["params"]["textDocument"]["uri"].as_str().is_some_and(|u| u.ends_with("/src/big1.c"))
        }),
        "expected textDocument/didClose after LRU buffer eviction: {msgs:?}"
    );
    assert!(
        msgs.iter().any(|m| {
            m.get("method") == Some(&serde_json::json!("textDocument/didClose"))
                && m["params"]["textDocument"]["uri"].as_str().is_some_and(|u| u.ends_with("/src/big3.c"))
        }),
        "expected textDocument/didClose during :reload: {msgs:?}"
    );
    assert!(
        msgs.iter().any(|m| {
            m.get("method") == Some(&serde_json::json!("textDocument/didOpen"))
                && m["params"]["textDocument"]["text"].as_str().is_some_and(|t| t.contains("return 300"))
        }),
        "expected fresh textDocument/didOpen after :reload: {msgs:?}"
    );
}

#[test]
fn eval_harness_enforces_trust_and_measures_local_vs_lsp_agreement() {
    let ws = tempfile::tempdir().unwrap();
    let tools = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let root = ws.path().canonicalize().unwrap();
    std::fs::create_dir(root.join(".git")).unwrap();
    write(&root, "include/boot.h", "int helper(int x);\n");
    write(&root, "src/helper.c", "int helper(int x) { return x + 1; }\n");
    write(&root, "src/main.c", "#include \"boot.h\"\n\nint main(void) {\n    return helper(1);\n}\n");

    let script = write_mock_lsp(tools.path());
    let mut cfg = Config::default();
    cfg.lsp.servers = HashMap::from([(
        "clangd".into(),
        LspServerOverride {
            command: Some(script.display().to_string()),
            disabled: false,
            initialization_options: None,
        },
    )]);

    // Untrusted eval must refuse without spawning LSP.
    let err = eval::run_eval(&EvalOptions {
        root: root.clone(),
        lang: Some(srcscope::model::LanguageId::C),
        samples: 20,
        refs_samples: 5,
        seed: 1,
        trust_lsp: false,
        lsp_timeout: Duration::from_secs(5),
        cfg: cfg.clone(),
        data_dir: Some(data.path().to_path_buf()),
    })
    .unwrap_err();
    assert!(err.to_string().contains("untrusted"), "{err:#}");

    // Trusted eval runs and reports 100% rank-1 agreement for `helper(1)` + `gr` comparison.
    let report = eval::run_eval(&EvalOptions {
        root: root.clone(),
        lang: Some(srcscope::model::LanguageId::C),
        samples: 20,
        refs_samples: 5,
        seed: 1,
        trust_lsp: true,
        lsp_timeout: Duration::from_secs(10),
        cfg,
        data_dir: Some(data.path().to_path_buf()),
    })
    .unwrap();
    assert_eq!(report.languages.len(), 1);
    let c = &report.languages[0];
    assert!(c.server_ready, "error={:?}", c.server_error);
    assert!(c.lsp_resolved >= 1, "{c:?}");
    assert_eq!(c.rank1_matches, c.lsp_resolved, "{c:?}");
    assert_eq!(c.top5_matches, c.lsp_resolved, "{c:?}");
    assert!(c.refs_checked >= 1, "{c:?}");
    assert!(c.refs_matched >= 1, "{c:?}");
    let formatted = eval::format_report(&report);
    assert!(formatted.contains("100.0%"), "{formatted}");
}

#[test]
fn stale_async_lsp_nav_and_hover_are_dropped_and_hover_render_never_panics() {
    let mut h = Harness::new_with_args(false, None, "--delay-ms 120", true);
    assert!(h.pump(|a| a.lsp.ready_client(srcscope::model::LanguageId::C).is_some(), 10));

    // 1. Trigger delayed `gd` on `helper`, then move cursor away -> stale nav must NOT jump.
    h.keys("5Gw");
    h.keys("gd");
    h.keys("1G"); // moves cursor and cancels pending cursor LSP request
    std::thread::sleep(Duration::from_millis(180));
    while let Ok(ev) = h.rx.try_recv() {
        h.app.handle_event(ev);
    }
    assert_eq!(h.current_file(), "src/main.c", "stale gd must not teleport after cursor moved");
    assert_eq!(h.app.code.cur.line, 0);

    // 2. Trigger delayed `K`, then open Help (`F1`) -> stale hover must NOT replace Help overlay.
    h.keys("5Gw");
    h.keys("K");
    h.key(KeyCode::F(1));
    assert!(matches!(h.app.overlay, Some(Overlay::Help { .. })));
    std::thread::sleep(Duration::from_millis(180));
    while let Ok(ev) = h.rx.try_recv() {
        h.app.handle_event(ev);
    }
    assert!(matches!(h.app.overlay, Some(Overlay::Help { .. })), "stale hover clobbered Help overlay");
    h.key(KeyCode::Esc);

    // 3. Rendering `Overlay::Hover` with zoomed sidebar (zero-width code pane) or tiny terminal never panics.
    h.app.overlay = Some(Overlay::Hover(srcscope::tui::app::Hover {
        title: "int helper(int x)".into(),
        doc: vec!["line 1".into(), "line 2".into()],
        sig: vec!["int helper(int x)".into()],
        lang: srcscope::model::LanguageId::C,
        scroll: 0,
        focused: false,
    }));
    h.app.focus = srcscope::tui::app::Focus::Sidebar;
    h.app.layout.zoom = true;
    let _ = h.render();
    let mut tiny = Terminal::new(TestBackend::new(20, 8)).unwrap();
    tiny.draw(|f| render::draw(f, &mut h.app)).unwrap();
    h.app.layout.zoom = false;
    h.app.focus = srcscope::tui::app::Focus::Code;
    h.app.code.cur.line = 100_000;
    h.app.code.top = 0;
    let _ = h.render();
}

#[test]
fn refs_busy_clears_on_stop_cancel_and_grep_race_and_disk_revisit_reopens_lsp() {
    // Part A: stalled `gr` cleared by `:lsp stop`, and `Space /` cancels in-flight `gr`.
    {
        let mut h = Harness::new_with_args(false, None, "--stall-refs", true);
        assert!(h.pump(|a| a.lsp.ready_client(srcscope::model::LanguageId::C).is_some(), 10));

        h.keys("5Gw");
        h.keys("gr");
        assert!(h.app.drawer.refs.busy, "gr should mark refs busy while awaiting LSP");
        h.command("lsp stop");
        assert!(!h.app.drawer.refs.busy, ":lsp stop must clear pending refs spinner");
        h.app.shutdown();
    }

    // Part B: server-side `-32800` RequestCancelled clears `drawer.refs.busy`.
    {
        let mut h = Harness::new_with_args(false, None, "--cancel-refs", true);
        assert!(h.pump(|a| a.lsp.ready_client(srcscope::model::LanguageId::C).is_some(), 10));

        h.keys("5Gw");
        h.keys("gr");
        assert!(h.pump(|a| !a.drawer.refs.busy, 5), "LSP -32800 cancel must clear refs busy spinner");
        h.app.shutdown();
    }

    // Part C: `Space /` cancels in-flight `gr` so Grep stays active.
    {
        let mut h = Harness::new_with_args(false, None, "--stall-refs", true);
        assert!(h.pump(|a| a.lsp.ready_client(srcscope::model::LanguageId::C).is_some(), 10));

        h.keys("5Gw");
        h.keys("gr");
        assert!(h.app.drawer.refs.busy);
        h.key(KeyCode::Esc); // focus Code
        h.keys(" /");
        h.keys("helper");
        h.key(KeyCode::Enter);
        assert!(h.pump(|a| !a.drawer.grep.busy && !a.drawer.grep.hits.is_empty(), 5));
        assert_eq!(h.app.drawer.active(), Tab::Grep);
        assert!(!h.app.drawer.refs.busy, "starting grep must cancel in-flight LSP refs");

        // Part D: revisiting an externally edited cached file triggers didClose + fresh didOpen.
        let helper_path = h.root.join("src/helper.c").canonicalize().unwrap();
        let main_path = h.root.join("src/main.c").canonicalize().unwrap();
        h.app.open_path(&helper_path, None, false);
        h.app.open_path(&main_path, None, false);
        write(&h.root, "src/helper.c", "int helper(int x) { return x + 999; }\n");
        h.app.open_path(&helper_path, None, false);
        std::thread::sleep(Duration::from_millis(80));
        h.app.shutdown();

        let msgs = read_trace(&h.trace);
        assert!(
            msgs.iter().any(|m| {
                m.get("method") == Some(&serde_json::json!("textDocument/didClose"))
                    && m["params"]["textDocument"]["uri"].as_str().is_some_and(|u| u.ends_with("/src/helper.c"))
            }),
            "expected didClose when revisiting modified cached file: {msgs:?}"
        );
        assert!(
            msgs.iter().any(|m| {
                m.get("method") == Some(&serde_json::json!("textDocument/didOpen"))
                    && m["params"]["textDocument"]["text"].as_str().is_some_and(|t| t.contains("999"))
            }),
            "expected fresh didOpen when revisiting modified cached file: {msgs:?}"
        );
    }
}

#[test]
fn lsp_call_graph_cancel_and_recenter_column_and_blame_cancel_work_cleanly() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    // 1. `build_lsp_call_graph` respects cooperative cancellation and sends $/cancelRequest.
    {
        let mut h = Harness::new_with_args(false, None, "--stall-outgoing", true);
        assert!(h.pump(|a| a.lsp.ready_client(srcscope::model::LanguageId::C).is_some(), 10));
        let client = h.app.lsp.ready_client(srcscope::model::LanguageId::C).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            cancel_bg.store(true, Ordering::Relaxed);
        });
        let main_path = h.root.join("src/main.c").canonicalize().unwrap();
        let t0 = Instant::now();
        let res = srcscope::lsp::build_lsp_call_graph(
            &client,
            &h.root,
            &main_path,
            4,
            11,
            "    return helper(1);",
            srcscope::model::LanguageId::C,
            srcscope::graph::model::CallDir::Both,
            2,
            &std::collections::HashSet::new(),
            Duration::from_secs(10),
            &cancel,
        );
        assert!(res.is_err(), "cancelled call graph should return Err");
        assert!(t0.elapsed() < Duration::from_secs(2), "cancel took {:?}", t0.elapsed());
        h.app.shutdown();
        let msgs = read_trace(&h.trace);
        assert!(
            msgs.iter().any(|m| m.get("method") == Some(&serde_json::json!("$/cancelRequest"))),
            "expected $/cancelRequest on cancelled call graph: {msgs:?}"
        );
    }

    // 2. Re-centering Call Graph (`f`) preserves the target's real column (not col 0).
    {
        let mut h = Harness::new(false, None, true);
        assert!(h.pump(|a| a.lsp.ready_client(srcscope::model::LanguageId::C).is_some(), 10));
        h.keys("5Gw");
        h.keys("gc");
        assert!(h.pump(|a| !a.drawer.call_graph.busy && a.drawer.call_graph.graph.is_some(), 10));
        // Select the caller row (`main`, target col = 4) and press `f` to re-center.
        let main_row = h
            .app
            .drawer
            .call_graph
            .rows
            .iter()
            .position(|r| r.text.contains("main") && r.focus_node.is_some())
            .expect("expected caller row for main");
        h.app.drawer.call_graph.sel = main_row;
        h.key(KeyCode::Char('f'));
        assert!(h.pump(|a| !a.drawer.call_graph.busy, 10));
        h.app.shutdown();

        let msgs = read_trace(&h.trace);
        let prep_calls: Vec<&Value> = msgs
            .iter()
            .filter(|m| m.get("method") == Some(&serde_json::json!("textDocument/prepareCallHierarchy")))
            .collect();
        assert!(prep_calls.len() >= 2, "expected recenter prepareCallHierarchy: {prep_calls:?}");
        assert_eq!(
            prep_calls.last().unwrap()["params"]["position"]["character"],
            serde_json::json!(4),
            "re-center must pass target's real column instead of 0: {prep_calls:?}"
        );
    }

    // 3. `Ctrl-c` disables blame without immediate respawn, and partial BlameLoaded sets error instead of looping.
    {
        let mut h = Harness::new(false, None, false);
        h.app.blame.enabled = true;
        h.app.blame.busy = true;
        h.app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(!h.app.blame.enabled, "Ctrl-c must disable blame so tick() does not respawn it");
        assert!(!h.app.blame.busy);

        // Partial BlameLoaded missing fetched lines must set blame.error rather than looping.
        let cur_buf = h.app.code.buf.clone().unwrap();
        h.app.blame.enabled = true;
        h.app.blame.path = Some(cur_buf.path.clone());
        h.app.blame.rev = cur_buf.rev;
        h.app.blame.pending = Some((0, 5));
        h.app.blame.req = 777;
        h.app.blame.busy = true;
        h.app.code.rows = 6;
        h.app.handle_event(AppEvent::BlameLoaded {
            req: 777,
            path: cur_buf.path.clone(),
            rev: cur_buf.rev,
            result: Ok(vec![(
                0,
                srcscope::git::BlameLine {
                    sha: "0123456789abcdef0123456789abcdef01234567".into(),
                    author: "dev".into(),
                    timestamp: 1_700_000_000,
                    summary: "init".into(),
                    uncommitted: false,
                },
            )]),
        });
        assert!(h.app.blame.error.is_some(), "incomplete blame must record error to prevent retry livelock");
    }
}

#[test]
fn round2_regressions_preview_race_prompt_guard_callgraph_crash_and_eval_cancel() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    // 1. Mid-BFS LSP crash in `gc` must NOT return an empty graph stamped "Exact (LSP: clangd)":
    //    it falls back cleanly to the local SQLite call graph instead.
    {
        let mut h = Harness::new_with_args(false, None, "--crash-outgoing", true);
        assert!(h.pump(|a| a.lsp.ready_client(srcscope::model::LanguageId::C).is_some(), 10));
        h.keys("5Gw");
        h.keys("gc");
        assert!(h.pump(|a| !a.drawer.call_graph.busy && a.drawer.call_graph.graph.is_some(), 10));
        let g = h.app.drawer.call_graph.graph.as_ref().unwrap();
        assert_eq!(g.exact_server, None, "crashed LSP call graph must fall back to local, not claim Exact");
        h.app.shutdown();
    }

    // 2. Async `DefPreviewBufferLoaded` with an older rev must NEVER clobber a newer active buffer,
    //    and load errors must clear `preview_loading` and render "preview unavailable".
    {
        let mut h = Harness::new(false, None, false);
        let helper_path = h.root.join("src/helper.c").canonicalize().unwrap();
        let older_buf = Arc::new(srcscope::nav::buffer::SourceBuffer::load(&helper_path).unwrap());
        let older_rev = older_buf.rev;
        // Open `helper.c` directly (allocates a strictly newer `rev > older_rev`), while preview is on.
        h.keys("5Gw");
        h.keys(" p");
        h.app.open_path(&helper_path, None, true);
        let active_rev = h.app.code.buf.as_ref().unwrap().rev;
        assert!(active_rev > older_rev);

        // Simulate late `DefPreviewBufferLoaded` carrying `older_buf` AND a higher-rev `newer_buf`:
        // neither may overwrite the active `code.buf` entry in `buffers`.
        h.app.handle_event(AppEvent::DefPreviewBufferLoaded { path: helper_path.clone(), result: Ok(older_buf) });
        let higher_buf = Arc::new(srcscope::nav::buffer::SourceBuffer::load(&helper_path).unwrap());
        assert!(higher_buf.rev > active_rev);
        h.app.handle_event(AppEvent::DefPreviewBufferLoaded { path: helper_path.clone(), result: Ok(higher_buf) });
        assert_eq!(
            h.app.buffers.peek(&helper_path).unwrap().rev,
            active_rev,
            "preview buffer load (even with higher rev) must never overwrite active cached buffer"
        );

        // Load error on an uncached preview target renders "preview unavailable" instead of hanging.
        let missing_path = h.root.join("src/missing.c");
        h.app.preview.target = Some(srcscope::tui::app::PreviewTarget {
            cand: srcscope::intel::Candidate {
                path: missing_path.clone(),
                rel_path: Arc::from("src/missing.c"),
                line: 0,
                col: 0,
                name: "missing".into(),
                owner: None,
                kind: srcscope::model::SymbolKind::Function,
                visibility: srcscope::model::Visibility::Public,
                is_declaration: false,
                lang: srcscope::model::LanguageId::C,
                score: 100,
            },
            provenance: srcscope::intel::Provenance::Heuristic,
            total: 1,
        });
        h.app.handle_event(AppEvent::DefPreviewBufferLoaded {
            path: missing_path,
            result: Err("permission denied".into()),
        });
        let screen = h.render();
        assert!(screen.contains("preview unavailable"), "expected error instead of loading spinner:\n{screen}");
    }

    // 3. Stale `K` hover while `:` prompt is open or focus left Code must be dropped,
    //    and a dismissed `gr` drawer must stay closed when delayed LSP error arrives.
    {
        let mut h = Harness::new_with_args(false, None, "--delay-ms 120", true);
        assert!(h.pump(|a| a.lsp.ready_client(srcscope::model::LanguageId::C).is_some(), 10));

        // 3a. Open `:` prompt while `K` is in flight -> late hover must NOT open over prompt.
        h.keys("5Gw");
        h.keys("K");
        h.key(KeyCode::Char(':'));
        assert!(h.app.prompt.is_some());
        std::thread::sleep(Duration::from_millis(180));
        while let Ok(ev) = h.rx.try_recv() {
            h.app.handle_event(ev);
        }
        assert!(h.app.overlay.is_none(), "stale hover must not open while command prompt is active");
        h.key(KeyCode::Esc);

        // 3b. Switch focus to Drawer (`Space 3`) while zoomed -> late `K` must NOT install invisible Hover.
        h.app.layout.zoom = true;
        h.keys("K");
        h.keys(" 3");
        std::thread::sleep(Duration::from_millis(180));
        while let Ok(ev) = h.rx.try_recv() {
            h.app.handle_event(ev);
        }
        assert!(h.app.overlay.is_none(), "stale hover must not open after focus left Code");
        h.app.layout.zoom = false;
        h.app.shutdown();
    }

    // 3c. Dismissed `gr` drawer must not reopen or steal focus when delayed LSP error arrives.
    {
        let mut h = Harness::new_with_args(false, None, "--stall-refs", true);
        assert!(h.pump(|a| a.lsp.ready_client(srcscope::model::LanguageId::C).is_some(), 10));
        h.keys("5Gw");
        h.keys("gr");
        assert!(h.app.layout.drawer);
        let req = h.app.drawer.refs.req;
        h.key(KeyCode::Char('q')); // dismiss drawer
        assert!(!h.app.layout.drawer);
        // Even if an LSP error arrives late for that req, drawer must stay dismissed.
        h.app.handle_event(AppEvent::LspLocations {
            req,
            kind: srcscope::lsp::NavQueryKind::References,
            server: LspServerId::Clangd,
            enc: srcscope::lsp::proto::PositionEncoding::Utf8,
            result: Err(srcscope::lsp::client::LspError::Timeout),
        });
        assert!(!h.app.layout.drawer, "dismissed References drawer must not reopen on delayed LSP error");
        assert!(!h.app.drawer.refs.busy);
        h.app.shutdown();
    }

    // 4. `eval::run_eval_cancellable` aborts promptly when cancelled during LSP Indexing.
    {
        let ws = tempfile::tempdir().unwrap();
        let tools = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        std::fs::create_dir(root.join(".git")).unwrap();
        write(&root, "src/helper.c", "int helper(int x) { return x + 1; }\n");
        write(&root, "src/main.c", "int helper(int x);\nint main(void) { return helper(1); }\n");

        let script = write_mock_lsp(tools.path());
        let gate = tools.path().join("never_created.gate");
        let cmd = format!("{} --gate {}", script.display(), gate.display());
        let mut cfg = Config::default();
        cfg.lsp.servers = HashMap::from([(
            "clangd".into(),
            LspServerOverride { command: Some(cmd), disabled: false, initialization_options: None },
        )]);

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(120));
            cancel_bg.store(true, Ordering::Relaxed);
        });
        let t0 = Instant::now();
        let err = eval::run_eval_cancellable(
            &EvalOptions {
                root,
                lang: Some(srcscope::model::LanguageId::C),
                samples: 10,
                refs_samples: 2,
                seed: 1,
                trust_lsp: true,
                lsp_timeout: Duration::from_secs(30),
                cfg,
                data_dir: Some(data.path().to_path_buf()),
            },
            &cancel,
        )
        .unwrap_err();
        assert!(err.to_string().contains("interrupted"), "{err:#}");
        assert!(t0.elapsed() < Duration::from_secs(3), "cancelled eval hung for {:?}", t0.elapsed());
    }

    // 5. Server `-32801 ContentModified` on `outgoingCalls` falls back to SQLite instead of
    //    returning an empty graph falsely labeled `"Exact (LSP: clangd)"`.
    {
        let mut h = Harness::new_with_args(false, None, "--error-outgoing", true);
        assert!(h.pump(|a| a.lsp.ready_client(srcscope::model::LanguageId::C).is_some(), 10));
        h.keys("5Gw");
        h.keys("gc");
        assert!(h.pump(|a| !a.drawer.call_graph.busy && a.drawer.call_graph.graph.is_some(), 10));
        let g = h.app.drawer.call_graph.graph.as_ref().unwrap();
        assert_eq!(g.exact_server, None, "ContentModified error must fall back to local, not claim Exact");
        h.app.shutdown();
    }
}

#[test]
fn go_uml_lsp_enrichment_keeps_struct_implements_interface_direction_and_filters_methods() {
    let ws = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let tools = tempfile::tempdir().unwrap();
    let root = ws.path().canonicalize().unwrap();
    std::fs::create_dir(root.join(".git")).unwrap();
    write(
        &root,
        "pkg/work.go",
        "package pkg\n\ntype Runner interface {\n\tRun()\n}\n\ntype Worker struct {\n\tID int\n}\n\nfunc (w *Worker) Run() {}\n",
    );

    // Minimal mock gopls returning interface `Runner` (line 2) + method `Run` (line 10).
    let script = tools.path().join("mock_gopls.py");
    std::fs::write(
        &script,
        r#"#!/usr/bin/env python3
import json, os, sys, urllib.parse
root = os.getcwd()
def send(o):
    b = json.dumps(o).encode("utf-8")
    sys.stdout.buffer.write(f"Content-Length: {len(b)}\r\n\r\n".encode("ascii") + b)
    sys.stdout.buffer.flush()
def read_msg():
    hdr = {}
    while True:
        l = sys.stdin.buffer.readline()
        if not l: return None
        s = l.decode("ascii", errors="replace").strip()
        if not s: break
        if ":" in s:
            k, v = s.split(":", 1)
            hdr[k.strip().lower()] = v.strip()
    n = int(hdr.get("content-length", "0"))
    if n <= 0: return None
    return json.loads(sys.stdin.buffer.read(n).decode("utf-8"))
while True:
    m = read_msg()
    if m is None: break
    meth, rid = m.get("method"), m.get("id")
    if meth == "initialize":
        ru = (m.get("params") or {}).get("rootUri", "")
        if ru.startswith("file://"): root = urllib.parse.unquote(ru[7:])
        send({"jsonrpc": "2.0", "id": rid, "result": {"capabilities": {"implementationProvider": True}}})
    elif meth == "textDocument/implementation":
        uri = "file://" + urllib.parse.quote(os.path.realpath(os.path.join(root, "pkg/work.go")), safe="/")
        send({"jsonrpc": "2.0", "id": rid, "result": [
            {"uri": uri, "range": {"start": {"line": 2, "character": 5}, "end": {"line": 2, "character": 11}}},
            {"uri": uri, "range": {"start": {"line": 10, "character": 17}, "end": {"line": 10, "character": 20}}},
        ]})
    elif meth == "shutdown":
        send({"jsonrpc": "2.0", "id": rid, "result": None})
    elif meth == "exit":
        break
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let mut cfg = Config::default();
    cfg.lsp.servers = HashMap::from([(
        "gopls".into(),
        LspServerOverride {
            command: Some(script.display().to_string()),
            disabled: false,
            initialization_options: None,
        },
    )]);
    let target = resolve_target(Some(root.join("pkg/work.go").to_str().unwrap()), &root).unwrap();
    let (tx, rx) = mpsc::channel();
    let mut app = App::new(
        AppOptions {
            target,
            cfg,
            config_path: None,
            config_error: None,
            editor: Some("true".into()),
            theme: Some("ansi".into()),
            ai_model: None,
            reindex: false,
            width: W,
            data_dir: Some(data.path().to_path_buf()),
            no_lsp: false,
            trust_lsp: true,
        },
        tx,
    );
    let pump = |app: &mut App, pred: &dyn Fn(&App) -> bool| -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if pred(app) {
                return true;
            }
            if let Ok(ev) = rx.recv_timeout(Duration::from_millis(10)) {
                app.handle_event(ev);
            }
            app.tick();
        }
        pred(app)
    };
    assert!(pump(&mut app, &index_done));
    assert!(pump(&mut app, &|a| a.lsp.ready_client(srcscope::model::LanguageId::Go).is_some()));

    // Place cursor on `Worker` (line 7: `type Worker struct {`) and open UML (`gu`).
    for c in "7Gwgu".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
    }
    assert!(pump(&mut app, &|a| !a.drawer.uml.busy && a.drawer.uml.graph.is_some()));
    let g = app.drawer.uml.graph.as_ref().unwrap();
    let worker_id = g.nodes.iter().position(|n| n.name == "Worker").expect("Worker node missing");
    let runner_id = g.nodes.iter().position(|n| n.name == "Runner").expect("Runner node missing");
    assert!(g.nodes.iter().all(|n| n.name != "Run"), "method Run must not be inserted as a UML class node");
    assert!(
        g.edges.iter().any(|e| {
            e.from == worker_id && e.to == runner_id && e.kind == srcscope::graph::model::GraphEdgeKind::Implements
        }),
        "expected Worker -> Runner Implements edge, got edges={:?} nodes={:?}",
        g.edges,
        g.nodes.iter().map(|n| (&n.name, n.kind)).collect::<Vec<_>>()
    );
    assert!(
        !g.edges.iter().any(|e| {
            e.from == runner_id && e.to == worker_id && e.kind == srcscope::graph::model::GraphEdgeKind::Implements
        }),
        "edge direction must NOT be inverted (Runner -> Worker)"
    );
    app.shutdown();
}

#[test]
fn lsp_lookahead_sends_identifier_column_and_blame_fetches_after_cursor_scroll() {
    // 1. Cursor on leading whitespace (`4G0` on `"    start_kernel();"`) must send the
    //    looked-ahead identifier's column (`character: 4`), never whitespace (`character: 0`).
    {
        let mut h = Harness::new(false, None, true);
        assert!(h.pump(|a| a.lsp.ready_client(srcscope::model::LanguageId::C).is_some(), 10));
        h.keys("4G0");
        assert_eq!(h.app.code.cur.col, 0);
        h.keys("K");
        assert!(h.pump(|a| matches!(a.overlay, Some(Overlay::Hover(_))), 5));
        h.key(KeyCode::Esc);
        h.keys("gr");
        assert!(h.pump(|a| !a.drawer.refs.busy, 5));
        h.key(KeyCode::Esc);
        h.keys("gc");
        assert!(h.pump(|a| !a.drawer.call_graph.busy && a.drawer.call_graph.graph.is_some(), 5));
        h.app.shutdown();

        let msgs = read_trace(&h.trace);
        for method in ["textDocument/hover", "textDocument/references", "textDocument/prepareCallHierarchy"] {
            let m = msgs
                .iter()
                .find(|m| m.get("method") == Some(&serde_json::json!(method)))
                .unwrap_or_else(|| panic!("missing {method} in trace: {msgs:?}"));
            assert_eq!(
                m["params"]["position"]["character"],
                serde_json::json!(4),
                "{method} must send identifier column 4 instead of leading whitespace col 0: {m}"
            );
        }
    }

    // 2. Inline `git blame` (`gb`) must fetch bottom viewport lines after cursor-driven jump (`G`).
    {
        let ws = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        let long_src: String = (0..120).map(|i| format!("int line_{i}(void) {{ return {i}; }}\n")).collect();
        write(&root, "src/long.c", &long_src);
        let run_git = |args: &[&str]| {
            let st = std::process::Command::new("git")
                .arg("-C")
                .arg(&root)
                .args(args)
                .env("GIT_AUTHOR_NAME", "Tester")
                .env("GIT_AUTHOR_EMAIL", "tester@example.com")
                .env("GIT_COMMITTER_NAME", "Tester")
                .env("GIT_COMMITTER_EMAIL", "tester@example.com")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed");
        };
        run_git(&["init", "-q"]);
        run_git(&["add", "src/long.c"]);
        run_git(&["commit", "-q", "-m", "init long file"]);

        let target = resolve_target(Some(root.join("src/long.c").to_str().unwrap()), &root).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut app = App::new(
            AppOptions {
                target,
                cfg: Config::default(),
                config_path: None,
                config_error: None,
                editor: Some("true".into()),
                theme: Some("ansi".into()),
                ai_model: None,
                reindex: false,
                width: W,
                data_dir: Some(data.path().to_path_buf()),
                no_lsp: true,
                trust_lsp: false,
            },
            tx,
        );
        let mut term = Terminal::new(TestBackend::new(W, H)).unwrap();
        let pump = |app: &mut App, pred: &dyn Fn(&App) -> bool| -> bool {
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                if pred(app) {
                    return true;
                }
                if let Ok(ev) = rx.recv_timeout(Duration::from_millis(10)) {
                    app.handle_event(ev);
                }
                app.tick();
            }
            pred(app)
        };
        assert!(pump(&mut app, &index_done));
        term.draw(|f| render::draw(f, &mut app)).unwrap();
        // Enable inline blame and wait for initial top lines to load.
        app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE));
        assert!(pump(&mut app, &|a| !a.blame.busy && a.blame.lines.contains_key(&0)));
        assert!(!app.blame.lines.contains_key(&119));

        // Jump to bottom (`G`): `code.top` updates inside `draw_code`, which must trigger blame fetch!
        app.handle_key(KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE));
        term.draw(|f| render::draw(f, &mut app)).unwrap();
        assert!(
            pump(&mut app, &|a| !a.blame.busy && a.blame.lines.contains_key(&119)),
            "inline blame did not fetch bottom viewport after G jump"
        );
        app.shutdown();
    }
}

#[test]
fn lsp_gd_declaration_commands_trust_subcommands_and_error_fallbacks() {
    let mut h = Harness::new(false, None, true);
    assert!(h.pump(|a| a.lsp.ready_client(srcscope::model::LanguageId::C).is_some(), 10));

    // 1. `gD` routes through `textDocument/declaration` and jumps to `include/boot.h` with Exact label.
    h.keys("4G0w"); // on `helper`
    h.keys("gD");
    assert!(
        h.pump(|a| a.code.buf.as_ref().is_some_and(|b| b.path.ends_with("include/boot.h")), 5),
        "gD should jump to include/boot.h via mock LSP declarationProvider"
    );
    assert!(h.app.toast.as_ref().is_some_and(|t| t.text.contains("Exact")));

    // 2. LSP nav error fallback to local heuristic (`gd` & `K` on server error -32603).
    write(&h.root, "src/err_fallback.c", "#include \"boot.h\"\nint err_call(void) { return helper(1); }\n");
    h.app.open_path(&h.root.join("src/err_fallback.c"), None, false);
    assert!(h.pump(|a| a.code.buf.as_ref().is_some_and(|b| a.syntax_for(b).is_some()), 5));
    h.app.code.cur.line = 1;
    h.app.code.cur.col = 29; // on `helper`
    h.keys("K");
    assert!(
        h.pump(|a| matches!(&a.overlay, Some(Overlay::Hover(hv)) if hv.title.contains("helper")), 5),
        "LSP K ServerError must fall back to local heuristic hover"
    );
    h.key(KeyCode::Esc);
    h.keys("gd");
    assert!(
        h.pump(|a| a.code.buf.as_ref().is_some_and(|b| b.path.ends_with("src/helper.c")), 5),
        "LSP gd ServerError must fall back to local heuristic definition"
    );

    // 3. `:lsp stop`, `:lsp start`, `:lsp restart`, `:trust clangd`, and `:trust off`.
    let run_cmd = |h: &mut Harness, cmd: &str| {
        h.key(KeyCode::Char(':'));
        h.keys(cmd);
        h.key(KeyCode::Enter);
    };
    run_cmd(&mut h, "lsp stop");
    assert!(h.app.lsp.running_client(LspServerId::Clangd).is_none());
    run_cmd(&mut h, "lsp start");
    assert!(h.pump(|a| a.lsp.ready_client(srcscope::model::LanguageId::C).is_some(), 10));
    let gen_before = h.app.lsp.running_client(LspServerId::Clangd).unwrap().generation();
    run_cmd(&mut h, "lsp restart");
    assert!(h.pump(
        |a| a.lsp.running_client(LspServerId::Clangd).is_some_and(|c| c.generation() > gen_before),
        10
    ));
    run_cmd(&mut h, "trust off");
    assert!(!h.app.lsp.is_trusted());
    run_cmd(&mut h, "trust clangd");
    assert!(h.app.lsp.is_trusted());
    h.app.shutdown();
}
