//! Managed read-only LSP child-process client with a dedicated non-blocking writer thread,
//! process-group teardown, exact `$/cancelRequest` tracking, `$/progress` state monitoring,
//! server-to-client request handling, and bounded shutdown.

use std::collections::{HashMap, VecDeque};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::lsp::proto::{
    PositionEncoding, ProgressKind, ServerCapabilities, build_initialize_params, parse_progress, path_to_uri,
    read_message, write_message,
};
use crate::lsp::registry::{LspServerId, LspServerSpec, lsp_language_id};
use crate::model::LanguageId;
use crate::nav::buffer::MAX_PARSE_BYTES;
use crate::text;
use crate::util::fnv1a64;

/// Maximum time to wait for `initialize` before marking the server failed.
const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(20);
/// Maximum time to wait for graceful `shutdown` response before sending `exit` + `kill`.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(500);
/// Maximum time to wait for helper threads to exit during `shutdown()` before detaching.
const THREAD_JOIN_BUDGET: Duration = Duration::from_millis(200);
/// Maximum number of `didOpen` files queued before `initialize` completes.
const MAX_PENDING_OPENS: usize = 64;
/// Maximum simultaneously open documents tracked per language server (LRU-evicted via `didClose`).
const MAX_OPEN_DOCS: usize = 256;
/// Maximum queued payload bytes for bulk data frames (`didOpen`, client requests).
const WRITER_MAX_DATA_BYTES: usize = 64 * 1024 * 1024;
/// Maximum queued frames before bulk data frames are rejected with `WouldBlock`.
const WRITER_MAX_DATA_FRAMES: usize = 8_192;
/// Hard safety cap on queued frames including protocol-critical control frames.
const WRITER_MAX_CONTROL_FRAMES: usize = 32_768;
/// Maximum bytes buffered per line when draining child stderr.
const MAX_STDERR_LINE_BYTES: usize = 512;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServerState {
    Starting,
    Indexing { detail: String },
    Ready,
    Failed(String),
    Stopped,
}

impl ServerState {
    pub fn is_ready(&self) -> bool {
        matches!(self, ServerState::Ready)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LspError {
    NotReady,
    Unsupported(&'static str),
    Cancelled,
    Timeout,
    ServerError { code: i64, message: String },
    Transport(String),
}

impl std::fmt::Display for LspError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LspError::NotReady => write!(f, "language server is not ready"),
            LspError::Unsupported(cap) => write!(f, "server does not support {cap}"),
            LspError::Cancelled => write!(f, "request cancelled"),
            LspError::Timeout => write!(f, "language server request timed out"),
            LspError::ServerError { code, message } => write!(f, "LSP error ({code}): {message}"),
            LspError::Transport(msg) => write!(f, "LSP transport error: {msg}"),
        }
    }
}

pub type StatusCallback = Arc<dyn Fn(LspServerId, u64, u64, ServerState) + Send + Sync>;
pub type ReplyCallback = Box<dyn FnOnce(Result<Value, LspError>) + Send>;

enum WriterCmd {
    Send(Value),
    Close,
}

#[derive(Clone, Copy)]
enum FrameClass {
    /// Protocol-critical small frames (`initialized`, server-to-client replies, `didClose`,
    /// `$/cancelRequest`, `shutdown`, `exit`) that must not be blocked by bulk `didOpen` traffic.
    Control,
    /// Bulk data frames (`didOpen`, client requests) accounted against `WRITER_MAX_DATA_BYTES`.
    Data(usize),
}

struct WriterQueueState {
    closed: bool,
    items: VecDeque<(WriterCmd, usize)>,
    data_bytes: usize,
}

/// Strictly-FIFO outgoing frame queue with separate headroom for control frames so wire order
/// is always preserved while bulk `didOpen` payloads never starve protocol-critical frames.
struct WriterQueue {
    state: Mutex<WriterQueueState>,
    cv: Condvar,
}

impl WriterQueue {
    fn new() -> WriterQueue {
        WriterQueue {
            state: Mutex::new(WriterQueueState { closed: false, items: VecDeque::new(), data_bytes: 0 }),
            cv: Condvar::new(),
        }
    }

    fn push(&self, cmd: WriterCmd, class: FrameClass) -> io::Result<()> {
        let mut q = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if q.closed {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "LSP stdin closed"));
        }
        let bytes = match class {
            FrameClass::Control => {
                if q.items.len() >= WRITER_MAX_CONTROL_FRAMES {
                    return Err(io::Error::new(io::ErrorKind::WouldBlock, "LSP control queue full"));
                }
                0
            }
            FrameClass::Data(n) => {
                if q.items.len() >= WRITER_MAX_DATA_FRAMES || q.data_bytes.saturating_add(n) > WRITER_MAX_DATA_BYTES {
                    return Err(io::Error::new(io::ErrorKind::WouldBlock, "LSP outgoing queue full"));
                }
                q.data_bytes = q.data_bytes.saturating_add(n);
                n
            }
        };
        q.items.push_back((cmd, bytes));
        self.cv.notify_one();
        Ok(())
    }

    fn pop(&self) -> Option<WriterCmd> {
        let mut q = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some((cmd, bytes)) = q.items.pop_front() {
                q.data_bytes = q.data_bytes.saturating_sub(bytes);
                return Some(cmd);
            }
            if q.closed {
                return None;
            }
            q = self.cv.wait(q).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn close_after_drain(&self) {
        let mut q = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !q.closed {
            q.closed = true;
            q.items.push_back((WriterCmd::Close, 0));
            self.cv.notify_all();
        }
    }

    fn abort(&self) {
        let mut q = self.state.lock().unwrap_or_else(|e| e.into_inner());
        q.closed = true;
        q.items.clear();
        q.data_bytes = 0;
        self.cv.notify_all();
    }
}

struct PendingRequest {
    app_req_id: Option<u64>,
    deadline: Instant,
    reply: ReplyCallback,
}

struct PendingOpen {
    path: PathBuf,
    lang: LanguageId,
    text: Arc<str>,
}

struct OpenDoc {
    fingerprint: u64,
    last_used: u64,
}

struct ProgressToken {
    title: String,
    label: String,
}

struct ClientState {
    server_state: ServerState,
    state_seq: u64,
    capabilities: ServerCapabilities,
    initialized: bool,
    shutting_down: bool,
    next_rpc_id: i64,
    doc_clock: u64,
    pending: HashMap<i64, PendingRequest>,
    app_to_rpc: HashMap<u64, i64>,
    progress_tokens: HashMap<String, ProgressToken>,
    open_docs: HashMap<PathBuf, OpenDoc>,
    pending_opens: Vec<PendingOpen>,
}

impl ClientState {
    fn new() -> ClientState {
        ClientState {
            server_state: ServerState::Starting,
            state_seq: 0,
            capabilities: ServerCapabilities::default(),
            initialized: false,
            shutting_down: false,
            next_rpc_id: 1,
            doc_clock: 0,
            pending: HashMap::new(),
            app_to_rpc: HashMap::new(),
            progress_tokens: HashMap::new(),
            open_docs: HashMap::new(),
            pending_opens: Vec::new(),
        }
    }

    fn effective_state(&self) -> ServerState {
        if self.shutting_down {
            return ServerState::Stopped;
        }
        if let ServerState::Failed(msg) = &self.server_state {
            return ServerState::Failed(msg.clone());
        }
        if !self.initialized {
            return ServerState::Starting;
        }
        if self.progress_tokens.is_empty() {
            ServerState::Ready
        } else {
            let detail = self
                .progress_tokens
                .values()
                .find(|v| !v.label.is_empty())
                .map(|v| v.label.clone())
                .unwrap_or_else(|| "indexing".into());
            ServerState::Indexing { detail }
        }
    }
}

struct ClientInner {
    id: LspServerId,
    generation: u64,
    /// Non-blocking FIFO outgoing frame queue drained by the dedicated writer thread.
    /// Lock ordering invariant: `state` may lock `writer_q`, never vice versa.
    writer_q: WriterQueue,
    state: Mutex<ClientState>,
    cv: Condvar,
    on_status: StatusCallback,
    child: Mutex<Option<Child>>,
    #[cfg(unix)]
    pgid: Option<libc::pid_t>,
}

/// Handle to one running language server.
pub struct LspClient {
    inner: Arc<ClientInner>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl LspClient {
    /// Spawns a language server subprocess in its own Unix process group and starts the
    /// asynchronous `initialize` handshake.
    pub fn spawn(
        spec: &LspServerSpec,
        generation: u64,
        root: &Path,
        on_status: StatusCallback,
    ) -> Result<LspClient, String> {
        let mut cmd = Command::new(&spec.program);
        cmd.args(&spec.args).current_dir(root).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let mut child = cmd.spawn().map_err(|e| format!("failed to spawn {}: {e}", spec.program.display()))?;
        #[cfg(unix)]
        let pgid = i32::try_from(child.id()).ok();
        let stdin = child.stdin.take().ok_or_else(|| "LSP stdin unavailable".to_string())?;
        let stdout = child.stdout.take().ok_or_else(|| "LSP stdout unavailable".to_string())?;
        let stderr = child.stderr.take();
        Ok(Self::start_with_io_pgid(
            spec.id,
            generation,
            Box::new(stdout),
            Box::new(stdin),
            stderr.map(|s| Box::new(s) as Box<dyn Read + Send>),
            Some(child),
            #[cfg(unix)]
            pgid,
            root,
            spec.init_options.as_ref(),
            on_status,
        ))
    }

    /// Starts an LSP client over arbitrary `Read`/`Write` streams (used by [`Self::spawn`]
    /// and pure-Rust in-process pipe unit tests).
    #[allow(clippy::too_many_arguments)]
    pub fn start_with_io(
        id: LspServerId,
        generation: u64,
        stdout: Box<dyn Read + Send>,
        stdin: Box<dyn Write + Send>,
        stderr: Option<Box<dyn Read + Send>>,
        child: Option<Child>,
        root: &Path,
        init_options: Option<&Value>,
        on_status: StatusCallback,
    ) -> LspClient {
        Self::start_with_io_pgid(
            id,
            generation,
            stdout,
            stdin,
            stderr,
            child,
            #[cfg(unix)]
            None,
            root,
            init_options,
            on_status,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn start_with_io_pgid(
        id: LspServerId,
        generation: u64,
        stdout: Box<dyn Read + Send>,
        stdin: Box<dyn Write + Send>,
        stderr: Option<Box<dyn Read + Send>>,
        child: Option<Child>,
        #[cfg(unix)] pgid: Option<libc::pid_t>,
        root: &Path,
        init_options: Option<&Value>,
        on_status: StatusCallback,
    ) -> LspClient {
        let inner = Arc::new(ClientInner {
            id,
            generation,
            writer_q: WriterQueue::new(),
            state: Mutex::new(ClientState::new()),
            cv: Condvar::new(),
            on_status,
            child: Mutex::new(child),
            #[cfg(unix)]
            pgid,
        });
        let mut threads = Vec::new();
        let sid = id.name();

        let writer_inner = inner.clone();
        if let Ok(h) = std::thread::Builder::new().name(format!("srcscope-lsp-wr-{sid}")).spawn(move || {
            writer_loop(writer_inner, stdin);
        }) {
            threads.push(h);
        }

        if let Some(err) = stderr
            && let Ok(h) = std::thread::Builder::new().name(format!("srcscope-lsp-err-{sid}")).spawn(move || {
                drain_stderr(sid, err);
            })
        {
            threads.push(h);
        }

        let reader_inner = inner.clone();
        if let Ok(h) = std::thread::Builder::new().name(format!("srcscope-lsp-rd-{sid}")).spawn(move || {
            reader_loop(reader_inner, stdout);
        }) {
            threads.push(h);
        }

        let timer_inner = inner.clone();
        if let Ok(h) = std::thread::Builder::new().name(format!("srcscope-lsp-tm-{sid}")).spawn(move || {
            timeout_loop(timer_inner);
        }) {
            threads.push(h);
        }

        let client = LspClient { inner, threads: Mutex::new(threads) };
        client.begin_initialize(root, init_options);
        client
    }

    pub fn id(&self) -> LspServerId {
        self.inner.id
    }

    pub fn generation(&self) -> u64 {
        self.inner.generation
    }

    pub fn state(&self) -> ServerState {
        self.inner.state.lock().unwrap_or_else(|e| e.into_inner()).server_state.clone()
    }

    pub fn capabilities(&self) -> ServerCapabilities {
        self.inner.state.lock().unwrap_or_else(|e| e.into_inner()).capabilities.clone()
    }

    pub fn position_encoding(&self) -> PositionEncoding {
        self.capabilities().position_encoding
    }

    pub fn open_doc_count(&self) -> usize {
        self.inner.state.lock().unwrap_or_else(|e| e.into_inner()).open_docs.len()
    }

    /// Blocks until the server reaches `Ready`, `Failed`, or `Stopped`, or `timeout` elapses
    /// (used by `srcscope eval` and tests; never called on the TUI thread).
    pub fn wait_until_ready(&self, timeout: Duration) -> ServerState {
        let never = AtomicBool::new(false);
        self.wait_until_ready_cancellable(timeout, &never)
    }

    /// Cancellable variant of [`Self::wait_until_ready`] that wakes promptly when `cancel` is set.
    pub fn wait_until_ready_cancellable(&self, timeout: Duration, cancel: &AtomicBool) -> ServerState {
        let deadline = Instant::now() + timeout;
        let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if cancel.load(Ordering::Relaxed) {
                return ServerState::Stopped;
            }
            match &st.server_state {
                ServerState::Ready | ServerState::Failed(_) | ServerState::Stopped => return st.server_state.clone(),
                ServerState::Starting | ServerState::Indexing { .. } => {
                    let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                        return st.server_state.clone();
                    };
                    let step = rem.min(Duration::from_millis(25));
                    let (guard, _) = self.inner.cv.wait_timeout(st, step).unwrap_or_else(|e| e.into_inner());
                    st = guard;
                }
            }
        }
    }

    fn begin_initialize(&self, root: &Path, init_options: Option<&Value>) {
        let params = build_initialize_params(root, init_options);
        let inner = self.inner.clone();
        self.send_raw_request(
            None,
            "initialize",
            params,
            INITIALIZE_TIMEOUT,
            true,
            Box::new(move |res| match res {
                Ok(val) => {
                    let caps = ServerCapabilities::from_initialize_result(&val);
                    let outcome: Result<(u64, ServerState), String> = {
                        let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                        if st.shutting_down || matches!(st.server_state, ServerState::Failed(_)) {
                            return;
                        }
                        st.capabilities = caps;
                        // Enqueue `initialized` AND all queued `didOpen` notifications
                        // atomically under `state` BEFORE flipping `initialized = true`
                        // and waking waiters: guarantees strict wire order (`initialized`
                        // precedes any subsequent request) and keeps `open_docs` exact.
                        if let Err(e) = enqueue_notification(&inner, "initialized", json!({}), FrameClass::Control) {
                            Err(format!("failed to send initialized: {e}"))
                        } else {
                            let opens = std::mem::take(&mut st.pending_opens);
                            for open in opens {
                                let fp = fnv1a64(open.text.as_bytes());
                                if !st.open_docs.contains_key(&open.path)
                                    && enqueue_did_open_raw(&inner, &open.path, open.lang, &open.text).is_ok()
                                {
                                    st.doc_clock += 1;
                                    let clock = st.doc_clock;
                                    st.open_docs.insert(open.path, OpenDoc { fingerprint: fp, last_used: clock });
                                }
                            }
                            st.initialized = true;
                            let new_state = st.effective_state();
                            st.server_state = new_state.clone();
                            st.state_seq += 1;
                            let seq = st.state_seq;
                            inner.cv.notify_all();
                            Ok((seq, new_state))
                        }
                    };
                    match outcome {
                        Ok((seq, new_state)) => (inner.on_status)(inner.id, inner.generation, seq, new_state),
                        Err(msg) => mark_failed(&inner, msg),
                    }
                }
                Err(e) => {
                    mark_failed(&inner, format!("initialize failed: {e}"));
                }
            }),
        );
    }

    /// Sends a JSON-RPC request asynchronously. `app_req_id` can later be passed to
    /// [`Self::cancel`] to emit `$/cancelRequest` with the exact wire `jsonrpc_id`.
    pub fn request(
        &self,
        app_req_id: Option<u64>,
        method: &str,
        params: Value,
        timeout: Duration,
        on_reply: ReplyCallback,
    ) {
        self.send_raw_request(app_req_id, method, params, timeout, false, on_reply);
    }

    /// Synchronous request wrapper for CLI (`srcscope eval`) and tests.
    pub fn request_blocking(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, LspError> {
        let never = AtomicBool::new(false);
        self.request_blocking_cancellable(method, params, timeout, &never)
    }

    /// Synchronous request wrapper that polls `cancel` every 25ms and immediately emits
    /// `$/cancelRequest` with the exact wire ID if cancelled.
    pub fn request_blocking_cancellable(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<Value, LspError> {
        if cancel.load(Ordering::Relaxed) {
            return Err(LspError::Cancelled);
        }
        let (tx, rx) = mpsc::sync_channel(1);
        let rpc_id = self.send_raw_request(
            None,
            method,
            params,
            timeout,
            false,
            Box::new(move |r| {
                let _ = tx.send(r);
            }),
        );
        let deadline = Instant::now() + timeout + Duration::from_secs(1);
        loop {
            if cancel.load(Ordering::Relaxed) {
                if let Some(id) = rpc_id {
                    self.cancel_rpc_id(id);
                }
                return Err(LspError::Cancelled);
            }
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                if let Some(id) = rpc_id {
                    self.cancel_rpc_id(id);
                }
                return Err(LspError::Timeout);
            };
            match rx.recv_timeout(rem.min(Duration::from_millis(25))) {
                Ok(res) => return res,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(LspError::Cancelled),
            }
        }
    }

    fn send_raw_request(
        &self,
        app_req_id: Option<u64>,
        method: &str,
        params: Value,
        timeout: Duration,
        allow_before_init: bool,
        on_reply: ReplyCallback,
    ) -> Option<i64> {
        let (rpc_id, superseded, enqueue_err) = {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.shutting_down {
                drop(st);
                on_reply(Err(LspError::Transport("server shutting down".into())));
                return None;
            }
            if !allow_before_init && (!st.initialized || matches!(st.server_state, ServerState::Failed(_))) {
                drop(st);
                on_reply(Err(LspError::NotReady));
                return None;
            }
            let rpc_id = st.next_rpc_id;
            st.next_rpc_id += 1;
            let mut superseded = None;
            if let Some(app_id) = app_req_id
                && let Some(prev_rpc) = st.app_to_rpc.insert(app_id, rpc_id)
                && let Some(prev) = st.pending.remove(&prev_rpc)
            {
                let _ = enqueue_notification(
                    &self.inner,
                    "$/cancelRequest",
                    json!({ "id": prev_rpc }),
                    FrameClass::Control,
                );
                superseded = Some(prev.reply);
            }
            let msg = json!({
                "jsonrpc": "2.0",
                "id": rpc_id,
                "method": method,
                "params": params,
            });
            let class = if allow_before_init { FrameClass::Control } else { FrameClass::Data(256) };
            match enqueue_json(&self.inner, msg, class) {
                Ok(()) => {
                    st.pending.insert(
                        rpc_id,
                        PendingRequest { app_req_id, deadline: Instant::now() + timeout, reply: on_reply },
                    );
                    self.inner.cv.notify_all();
                    (Some(rpc_id), superseded, None)
                }
                Err(e) => {
                    if let Some(app_id) = app_req_id
                        && st.app_to_rpc.get(&app_id) == Some(&rpc_id)
                    {
                        st.app_to_rpc.remove(&app_id);
                    }
                    (None, superseded, Some((on_reply, e)))
                }
            }
        };
        if let Some(prev_cb) = superseded {
            prev_cb(Err(LspError::Cancelled));
        }
        if let Some((cb, e)) = enqueue_err {
            cb(Err(LspError::Transport(e.to_string())));
        }
        rpc_id
    }

    /// Cancels an in-flight request by `app_req_id`, sending `$/cancelRequest` with the exact
    /// server-side JSON-RPC `id`.
    pub fn cancel(&self, app_req_id: u64) {
        let removed = {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(rpc_id) = st.app_to_rpc.remove(&app_req_id) else { return };
            let r = st.pending.remove(&rpc_id).map(|p| p.reply);
            if r.is_some() {
                let _ =
                    enqueue_notification(&self.inner, "$/cancelRequest", json!({ "id": rpc_id }), FrameClass::Control);
            }
            r
        };
        if let Some(cb) = removed {
            cb(Err(LspError::Cancelled));
        }
    }

    fn cancel_rpc_id(&self, rpc_id: i64) {
        let removed = {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let p = st.pending.remove(&rpc_id);
            if let Some(ref p) = p {
                if let Some(app_id) = p.app_req_id
                    && st.app_to_rpc.get(&app_id) == Some(&rpc_id)
                {
                    st.app_to_rpc.remove(&app_id);
                }
                let _ =
                    enqueue_notification(&self.inner, "$/cancelRequest", json!({ "id": rpc_id }), FrameClass::Control);
            }
            p.map(|p| p.reply)
        };
        if let Some(cb) = removed {
            cb(Err(LspError::Cancelled));
        }
    }

    /// Synchronizes an opened read-only document (idempotent when unchanged, automatically
    /// re-syncs with `didClose` + `didOpen` when content changed, LRU-bounded at
    /// `MAX_OPEN_DOCS`, never blocks on pipe I/O).
    pub fn did_open(&self, path: &Path, lang: LanguageId, text: &Arc<str>) {
        if text.len() > MAX_PARSE_BYTES {
            return;
        }
        let fp = fnv1a64(text.as_bytes());
        let fail_msg: Option<String> = {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.shutting_down || matches!(st.server_state, ServerState::Failed(_)) {
                return;
            }
            if !st.initialized {
                if let Some(existing) = st.pending_opens.iter_mut().find(|p| p.path == path) {
                    existing.lang = lang;
                    existing.text = text.clone();
                } else {
                    if st.pending_opens.len() >= MAX_PENDING_OPENS {
                        st.pending_opens.remove(0);
                    }
                    st.pending_opens.push(PendingOpen { path: path.to_path_buf(), lang, text: text.clone() });
                }
                return;
            }
            if let Some(existing_fp) = st.open_docs.get(path).map(|d| d.fingerprint) {
                if existing_fp == fp {
                    st.doc_clock += 1;
                    let clock = st.doc_clock;
                    if let Some(doc) = st.open_docs.get_mut(path) {
                        doc.last_used = clock;
                    }
                    return;
                }
                // File content changed since this path was last sent: re-sync with didClose + didOpen.
                if let Err(e) = enqueue_did_close_raw(&self.inner, path) {
                    Some(format!("failed to send didClose: {e}"))
                } else {
                    st.open_docs.remove(path);
                    if enqueue_did_open_raw(&self.inner, path, lang, text).is_ok() {
                        st.doc_clock += 1;
                        let clock = st.doc_clock;
                        st.open_docs.insert(path.to_path_buf(), OpenDoc { fingerprint: fp, last_used: clock });
                    }
                    None
                }
            } else {
                // Evict least-recently-used document(s) if at capacity so open_docs stays bounded.
                let mut err = None;
                while st.open_docs.len() >= MAX_OPEN_DOCS {
                    let Some(victim) = st.open_docs.iter().min_by_key(|(_, d)| d.last_used).map(|(p, _)| p.clone())
                    else {
                        break;
                    };
                    if let Err(e) = enqueue_did_close_raw(&self.inner, &victim) {
                        err = Some(format!("failed to send didClose: {e}"));
                        break;
                    }
                    st.open_docs.remove(&victim);
                }
                if err.is_none() && enqueue_did_open_raw(&self.inner, path, lang, text).is_ok() {
                    st.doc_clock += 1;
                    let clock = st.doc_clock;
                    st.open_docs.insert(path.to_path_buf(), OpenDoc { fingerprint: fp, last_used: clock });
                }
                err
            }
        };
        if let Some(msg) = fail_msg {
            mark_failed(&self.inner, msg);
        }
    }

    /// Notifies the server that a buffer was evicted from the LRU cache (never blocks on pipe I/O).
    pub fn did_close(&self, path: &Path) {
        let fail_msg: Option<String> = {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            st.pending_opens.retain(|p| p.path != path);
            if st.open_docs.remove(path).is_some() {
                match enqueue_did_close_raw(&self.inner, path) {
                    Ok(()) => None,
                    Err(e) if !st.shutting_down && !matches!(st.server_state, ServerState::Failed(_)) => {
                        Some(format!("failed to send didClose: {e}"))
                    }
                    Err(_) => None,
                }
            } else {
                None
            }
        };
        if let Some(msg) = fail_msg {
            mark_failed(&self.inner, msg);
        }
    }

    /// Re-syncs a file reloaded from disk (e.g. after `$EDITOR` or `:reload`): `didClose` + `didOpen`.
    pub fn reopen(&self, path: &Path, lang: LanguageId, text: &Arc<str>) {
        self.did_close(path);
        self.did_open(path, lang, text);
    }

    /// Cleanly terminates the language server: `shutdown` (up to 500ms if alive) -> `exit` ->
    /// process-group `SIGKILL` + `wait` -> bounded thread join (never hangs on grandchildren).
    pub fn shutdown(&self) {
        let (already, was_failed, pending) = {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.shutting_down {
                (true, false, Vec::new())
            } else {
                let failed = matches!(st.server_state, ServerState::Failed(_));
                st.shutting_down = true;
                st.server_state = ServerState::Stopped;
                st.state_seq += 1;
                st.app_to_rpc.clear();
                let drained: Vec<ReplyCallback> = st.pending.drain().map(|(_, p)| p.reply).collect();
                (false, failed, drained)
            }
        };
        if already {
            return;
        }
        for cb in pending {
            cb(Err(LspError::Cancelled));
        }

        // Only wait for a `shutdown` reply if the server was alive and the frame enqueued.
        if !was_failed {
            let (tx, rx) = mpsc::sync_channel::<()>(1);
            let enqueued = {
                let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
                let rpc_id = st.next_rpc_id;
                st.next_rpc_id += 1;
                let msg = json!({ "jsonrpc": "2.0", "id": rpc_id, "method": "shutdown", "params": null });
                if enqueue_json(&self.inner, msg, FrameClass::Control).is_ok() {
                    st.pending.insert(
                        rpc_id,
                        PendingRequest {
                            app_req_id: None,
                            deadline: Instant::now() + SHUTDOWN_TIMEOUT,
                            reply: Box::new(move |_| {
                                let _ = tx.send(());
                            }),
                        },
                    );
                    true
                } else {
                    false
                }
            };
            if enqueued {
                let _ = rx.recv_timeout(SHUTDOWN_TIMEOUT);
            }
            let _ = enqueue_notification(&self.inner, "exit", json!({}), FrameClass::Control);
        }

        // Close writer queue after draining `exit` so `writer_loop` flushes and drops child `stdin`.
        self.inner.writer_q.close_after_drain();
        self.inner.cv.notify_all();

        // Reap child (and its entire Unix process group if it refuses to exit).
        if let Ok(mut child_slot) = self.inner.child.lock()
            && let Some(mut child) = child_slot.take()
        {
            let deadline = Instant::now() + Duration::from_millis(120);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
                    _ => {
                        #[cfg(unix)]
                        if let Some(pgid) = self.inner.pgid
                            && pgid > 0
                        {
                            // SAFETY: `pgid` is the child's own dedicated process group (`process_group(0)`).
                            unsafe {
                                libc::killpg(pgid, libc::SIGKILL);
                            }
                        }
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                }
            }
        }

        // Reclaim pending shutdown callback if unanswered.
        let leftover: Vec<ReplyCallback> = {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            st.pending.drain().map(|(_, p)| p.reply).collect()
        };
        drop(leftover);

        // Bounded thread join so a rogue grandchild holding a pipe FD can never hang exit.
        if let Ok(mut handles) = self.threads.lock() {
            let mut remaining: Vec<JoinHandle<()>> = handles.drain(..).collect();
            let join_deadline = Instant::now() + THREAD_JOIN_BUDGET;
            while !remaining.is_empty() {
                let mut still = Vec::new();
                for h in remaining {
                    if h.is_finished() {
                        let _ = h.join();
                    } else {
                        still.push(h);
                    }
                }
                remaining = still;
                if remaining.is_empty() || Instant::now() >= join_deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

impl Drop for LspClient {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn enqueue_json(inner: &ClientInner, msg: Value, class: FrameClass) -> io::Result<()> {
    inner.writer_q.push(WriterCmd::Send(msg), class)
}

fn enqueue_notification(inner: &ClientInner, method: &str, params: Value, class: FrameClass) -> io::Result<()> {
    enqueue_json(inner, json!({ "jsonrpc": "2.0", "method": method, "params": params }), class)
}

fn enqueue_did_open_raw(inner: &ClientInner, path: &Path, lang: LanguageId, text: &str) -> io::Result<()> {
    enqueue_notification(
        inner,
        "textDocument/didOpen",
        json!({
            "textDocument": {
                "uri": path_to_uri(path),
                "languageId": lsp_language_id(lang),
                "version": 1,
                "text": text,
            }
        }),
        FrameClass::Data(text.len()),
    )
}

fn enqueue_did_close_raw(inner: &ClientInner, path: &Path) -> io::Result<()> {
    enqueue_notification(
        inner,
        "textDocument/didClose",
        json!({ "textDocument": { "uri": path_to_uri(path) } }),
        FrameClass::Control,
    )
}

fn writer_loop(inner: Arc<ClientInner>, mut stdin: Box<dyn Write + Send>) {
    while let Some(cmd) = inner.writer_q.pop() {
        match cmd {
            WriterCmd::Send(msg) => {
                if let Err(e) = write_message(&mut stdin, &msg) {
                    mark_failed(&inner, format!("write error: {e}"));
                    break;
                }
            }
            WriterCmd::Close => break,
        }
    }
}

fn mark_failed(inner: &ClientInner, msg: String) {
    let (pending, seq) = {
        let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.shutting_down {
            return;
        }
        if matches!(st.server_state, ServerState::Failed(_)) {
            return;
        }
        st.server_state = ServerState::Failed(msg.clone());
        st.state_seq += 1;
        let seq = st.state_seq;
        st.app_to_rpc.clear();
        let drained: Vec<ReplyCallback> = st.pending.drain().map(|(_, p)| p.reply).collect();
        inner.cv.notify_all();
        (drained, seq)
    };
    inner.writer_q.abort();
    for cb in pending {
        cb(Err(LspError::Transport(msg.clone())));
    }
    (inner.on_status)(inner.id, inner.generation, seq, ServerState::Failed(msg));
}

fn reader_loop(inner: Arc<ClientInner>, stdout: Box<dyn Read + Send>) {
    let mut reader = BufReader::new(stdout);
    loop {
        match read_message(&mut reader) {
            Ok(Some(msg)) => handle_incoming(&inner, msg),
            Ok(None) => {
                mark_failed(&inner, "language server exited".into());
                return;
            }
            Err(e) => {
                mark_failed(&inner, format!("read error: {e}"));
                return;
            }
        }
    }
}

fn handle_incoming(inner: &ClientInner, msg: Value) {
    let has_id = msg.get("id").is_some() && !msg["id"].is_null();
    let method = msg.get("method").and_then(Value::as_str);

    match (has_id, method) {
        // Server-to-client request: enqueue reply as a control frame so `reader_loop` never stalls
        // and bulk `didOpen` traffic never drops a JSON-RPC reply the server is awaiting.
        (true, Some(m)) => {
            let id = msg["id"].clone();
            let params = msg.get("params").unwrap_or(&Value::Null);
            let reply = build_server_request_reply(m, &id, params);
            if let Err(e) = enqueue_json(inner, reply, FrameClass::Control) {
                mark_failed(inner, format!("failed to send reply for {m}: {e}"));
            }
        }
        // Response to one of our requests.
        (true, None) => {
            let Some(rpc_id) = msg.get("id").and_then(Value::as_i64) else { return };
            let pending = {
                let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                let p = st.pending.remove(&rpc_id);
                if let Some(ref p) = p
                    && let Some(app_id) = p.app_req_id
                    && st.app_to_rpc.get(&app_id) == Some(&rpc_id)
                {
                    st.app_to_rpc.remove(&app_id);
                }
                p
            };
            if let Some(p) = pending {
                let outcome = if let Some(err) = msg.get("error").filter(|v| !v.is_null()) {
                    let code = err.get("code").and_then(Value::as_i64).unwrap_or(-32603);
                    let message = err.get("message").and_then(Value::as_str).unwrap_or("LSP error").to_string();
                    if code == -32800 { Err(LspError::Cancelled) } else { Err(LspError::ServerError { code, message }) }
                } else {
                    Ok(msg.get("result").cloned().unwrap_or(Value::Null))
                };
                (p.reply)(outcome);
            }
        }
        // Notification from server.
        (false, Some(m)) => {
            let params = msg.get("params").unwrap_or(&Value::Null);
            match m {
                "$/progress" => handle_progress(inner, params),
                "window/showMessage" | "window/logMessage" => {
                    if let Some(text_msg) = params.get("message").and_then(Value::as_str) {
                        log::debug!("[lsp:{}] {}", inner.id.name(), text::sanitize_inline(text_msg));
                    }
                }
                _ => {}
            }
        }
        _ => {}
    }
}

fn build_server_request_reply(method: &str, id: &Value, params: &Value) -> Value {
    match method {
        // Strictly enforce read-only viewer invariant even if a server asks to edit.
        "workspace/applyEdit" | "workspace/executeCommand" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": "srcscope is read-only" },
        }),
        "workspace/configuration" => {
            let count = params.get("items").and_then(Value::as_array).map_or(0, Vec::len).min(256);
            let items: Vec<Value> = vec![Value::Null; count];
            json!({ "jsonrpc": "2.0", "id": id, "result": items })
        }
        // Standard bookkeeping requests (`window/workDoneProgress/create`,
        // `client/registerCapability`, `client/unregisterCapability`, `window/showMessageRequest`).
        _ => json!({ "jsonrpc": "2.0", "id": id, "result": null }),
    }
}

fn handle_progress(inner: &ClientInner, params: &Value) {
    let Some(upd) = parse_progress(params) else { return };
    let changed = {
        let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.shutting_down || matches!(st.server_state, ServerState::Failed(_)) {
            return;
        }
        match upd.kind {
            ProgressKind::Begin { title, message, percentage } => {
                let label = format_progress(&title, message.as_deref(), percentage);
                st.progress_tokens.insert(upd.token, ProgressToken { title, label });
            }
            ProgressKind::Report { message, percentage } => {
                // Ignore orphan or late `report` notifications for unknown/ended tokens so
                // a stray report can never resurrect an ended token and trap LSP in Indexing.
                if let Some(tok) = st.progress_tokens.get_mut(&upd.token) {
                    tok.label = format_progress(&tok.title, message.as_deref(), percentage);
                } else {
                    return;
                }
            }
            ProgressKind::End { .. } => {
                st.progress_tokens.remove(&upd.token);
            }
        }
        let next = st.effective_state();
        if next != st.server_state {
            st.server_state = next.clone();
            st.state_seq += 1;
            let seq = st.state_seq;
            inner.cv.notify_all();
            Some((seq, next))
        } else {
            None
        }
    };
    if let Some((seq, state)) = changed {
        (inner.on_status)(inner.id, inner.generation, seq, state);
    }
}

fn format_progress(title: &str, message: Option<&str>, pct: Option<u32>) -> String {
    let mut s = text::sanitize_inline(title);
    if let Some(m) = message
        && !m.trim().is_empty()
    {
        s.push_str(" · ");
        s.push_str(&text::sanitize_inline(m));
    }
    if let Some(p) = pct {
        s.push_str(&format!(" {p}%"));
    }
    crate::util::truncate_on_char_boundary(&s, 48).to_string()
}

fn timeout_loop(inner: Arc<ClientInner>) {
    loop {
        let expired: Vec<ReplyCallback> = {
            let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if st.shutting_down || matches!(st.server_state, ServerState::Failed(_)) {
                    return;
                }
                let now = Instant::now();
                let next_deadline = st.pending.values().map(|p| p.deadline).min();
                match next_deadline {
                    None => {
                        st = inner.cv.wait(st).unwrap_or_else(|e| e.into_inner());
                    }
                    Some(d) if d <= now => {
                        let expired_ids: Vec<i64> =
                            st.pending.iter().filter(|(_, p)| p.deadline <= now).map(|(&id, _)| id).collect();
                        let mut out = Vec::with_capacity(expired_ids.len());
                        for rpc_id in expired_ids {
                            if let Some(p) = st.pending.remove(&rpc_id) {
                                if let Some(app_id) = p.app_req_id
                                    && st.app_to_rpc.get(&app_id) == Some(&rpc_id)
                                {
                                    st.app_to_rpc.remove(&app_id);
                                }
                                let _ = enqueue_notification(
                                    &inner,
                                    "$/cancelRequest",
                                    json!({ "id": rpc_id }),
                                    FrameClass::Control,
                                );
                                out.push(p.reply);
                            }
                        }
                        break out;
                    }
                    Some(d) => {
                        let wait = d.saturating_duration_since(now);
                        let (guard, _) = inner.cv.wait_timeout(st, wait).unwrap_or_else(|e| e.into_inner());
                        st = guard;
                    }
                }
            }
        };
        for cb in expired {
            cb(Err(LspError::Timeout));
        }
    }
}

/// Drains child `stderr` byte-by-byte without ever failing on invalid UTF-8 or growing
/// unboundedly on long lines (so the child never receives `SIGPIPE`/`EPIPE` on stderr).
fn drain_stderr(name: &str, err: Box<dyn Read + Send>) {
    let mut reader = BufReader::new(err);
    let mut line = Vec::with_capacity(MAX_STDERR_LINE_BYTES);
    loop {
        let avail = match reader.fill_buf() {
            Ok([]) => {
                flush_stderr_line(name, &mut line);
                break;
            }
            Ok(buf) => buf,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        let mut consumed = 0usize;
        for (i, &b) in avail.iter().enumerate() {
            if b == b'\n' {
                flush_stderr_line(name, &mut line);
                consumed = i + 1;
            } else if line.len() < MAX_STDERR_LINE_BYTES {
                line.push(b);
            }
        }
        let n = avail.len();
        let _ = consumed;
        reader.consume(n);
    }
}

fn flush_stderr_line(name: &str, line: &mut Vec<u8>) {
    if line.is_empty() {
        return;
    }
    let lossy = String::from_utf8_lossy(line);
    let clean = text::sanitize_inline(lossy.trim_end());
    if !clean.is_empty() {
        log::debug!("[lsp:{name}] {}", crate::util::truncate_on_char_boundary(&clean, 256));
    }
    line.clear();
}

#[cfg(test)]
mod tests {
    use std::os::unix::io::FromRawFd;

    use super::*;

    fn os_pipe() -> (std::fs::File, std::fs::File) {
        let mut fds = [0i32; 2];
        // SAFETY: valid 2-element array for POSIX pipe(2).
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: pipe(2) just returned two fresh owned descriptors.
        unsafe { (std::fs::File::from_raw_fd(fds[0]), std::fs::File::from_raw_fd(fds[1])) }
    }

    #[test]
    fn handles_handshake_server_requests_progress_cancel_and_shutdown() {
        let (c2s_r, c2s_w) = os_pipe();
        let (s2c_r, mut s2c_w) = os_pipe();

        let (seen_tx, seen_rx) = mpsc::channel::<Value>();
        let server = std::thread::spawn(move || {
            let mut r = BufReader::new(c2s_r);
            while let Ok(Some(msg)) = read_message(&mut r) {
                let _ = seen_tx.send(msg.clone());
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                match method {
                    "initialize" => {
                        let id = msg["id"].clone();
                        write_message(
                            &mut s2c_w,
                            &json!({"jsonrpc": "2.0", "id": 99, "method": "window/workDoneProgress/create", "params": {"token": "idx"}}),
                        )
                        .unwrap();
                        write_message(
                            &mut s2c_w,
                            &json!({"jsonrpc": "2.0", "id": 100, "method": "workspace/applyEdit", "params": {}}),
                        )
                        .unwrap();
                        write_message(
                            &mut s2c_w,
                            &json!({"jsonrpc": "2.0", "id": 101, "method": "workspace/configuration", "params": {"items": [{}, {}]}}),
                        )
                        .unwrap();
                        write_message(
                            &mut s2c_w,
                            &json!({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": "idx", "value": {"kind": "begin", "title": "indexing", "percentage": 10}}}),
                        )
                        .unwrap();
                        write_message(
                            &mut s2c_w,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "capabilities": {
                                        "positionEncoding": "utf-8",
                                        "definitionProvider": true,
                                        "referencesProvider": true,
                                        "hoverProvider": true
                                    }
                                }
                            }),
                        )
                        .unwrap();
                    }
                    "initialized" => {
                        write_message(
                            &mut s2c_w,
                            &json!({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": "idx", "value": {"kind": "report", "percentage": 50}}}),
                        )
                        .unwrap();
                        std::thread::sleep(Duration::from_millis(30));
                        write_message(
                            &mut s2c_w,
                            &json!({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": "idx", "value": {"kind": "end"}}}),
                        )
                        .unwrap();
                        // Late stray report after `end` must NOT resurrect `Indexing`.
                        write_message(
                            &mut s2c_w,
                            &json!({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": "idx", "value": {"kind": "report", "percentage": 99}}}),
                        )
                        .unwrap();
                    }
                    "textDocument/definition" => {
                        let line = msg["params"]["position"]["line"].as_u64().unwrap_or(0);
                        if line != 99 {
                            let id = msg["id"].clone();
                            write_message(
                                &mut s2c_w,
                                &json!({"jsonrpc": "2.0", "id": id, "result": {"uri": "file:///tmp/def.rs", "range": {"start": {"line": 4, "character": 0}, "end": {"line": 4, "character": 5}}}}),
                            )
                            .unwrap();
                        }
                    }
                    "shutdown" => {
                        let id = msg["id"].clone();
                        write_message(&mut s2c_w, &json!({"jsonrpc": "2.0", "id": id, "result": null})).unwrap();
                    }
                    "exit" => break,
                    _ => {}
                }
            }
        });

        let states = Arc::new(Mutex::new(Vec::new()));
        let states_cb = states.clone();
        let client = LspClient::start_with_io(
            LspServerId::RustAnalyzer,
            1,
            Box::new(s2c_r),
            Box::new(c2s_w),
            None,
            None,
            Path::new("/tmp"),
            None,
            Arc::new(move |_, _, _, st| {
                states_cb.lock().unwrap().push(st);
            }),
        );

        let final_state = client.wait_until_ready(Duration::from_secs(3));
        assert_eq!(final_state, ServerState::Ready);
        assert_eq!(client.position_encoding(), PositionEncoding::Utf8);
        assert!(client.capabilities().definition);
        {
            let recorded = states.lock().unwrap();
            assert!(
                recorded.iter().any(|s| matches!(s, ServerState::Indexing { detail } if detail == "indexing 50%")),
                "expected clean percentage without accumulation: {recorded:?}"
            );
            assert_eq!(recorded.last(), Some(&ServerState::Ready), "late report must not resurrect Indexing");
        }

        // Request on line 99 stalls; cancel it and verify exact $/cancelRequest wire ID.
        let (tx, rx) = mpsc::channel();
        client.request(
            Some(42),
            "textDocument/definition",
            json!({"textDocument": {"uri": "file:///tmp/a.rs"}, "position": {"line": 99, "character": 0}}),
            Duration::from_secs(5),
            Box::new(move |r| {
                let _ = tx.send(r);
            }),
        );
        client.cancel(42);
        assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap(), Err(LspError::Cancelled));

        // Cancellable blocking request aborts promptly on cancel flag.
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let flag_bg = cancel_flag.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(40));
            flag_bg.store(true, Ordering::Relaxed);
        });
        let t0 = Instant::now();
        let cancelled = client.request_blocking_cancellable(
            "textDocument/definition",
            json!({"textDocument": {"uri": "file:///tmp/a.rs"}, "position": {"line": 99, "character": 0}}),
            Duration::from_secs(5),
            &cancel_flag,
        );
        assert_eq!(cancelled, Err(LspError::Cancelled));
        assert!(t0.elapsed() < Duration::from_secs(1));

        // Normal request succeeds and arrives AFTER `initialized`.
        let res = client
            .request_blocking(
                "textDocument/definition",
                json!({"textDocument": {"uri": "file:///tmp/a.rs"}, "position": {"line": 1, "character": 0}}),
                Duration::from_secs(2),
            )
            .unwrap();
        assert_eq!(res["uri"], json!("file:///tmp/def.rs"));

        client.shutdown();
        server.join().unwrap();

        let msgs: Vec<Value> = seen_rx.try_iter().collect();
        let init_idx = msgs.iter().position(|m| m["method"] == json!("initialized")).unwrap();
        let def_idx = msgs.iter().position(|m| m["method"] == json!("textDocument/definition")).unwrap();
        assert!(init_idx < def_idx, "initialized must precede any subsequent request on the wire");
        assert!(msgs.iter().any(|m| m["id"] == json!(99) && m["result"].is_null()));
        assert!(msgs.iter().any(|m| m["id"] == json!(100) && m["error"]["code"] == json!(-32601)));
        assert!(msgs.iter().any(|m| m["id"] == json!(101) && m["result"] == json!([null, null])));
        let stalled_id = msgs
            .iter()
            .find(|m| m["method"] == json!("textDocument/definition") && m["params"]["position"]["line"] == json!(99))
            .unwrap()["id"]
            .clone();
        assert!(
            msgs.iter().any(|m| m["method"] == json!("$/cancelRequest") && m["params"]["id"] == stalled_id),
            "expected $/cancelRequest for id {stalled_id}: {msgs:?}"
        );
    }

    #[test]
    fn large_bidirectional_pipe_traffic_and_non_utf8_stderr_do_not_deadlock_or_break_pipe() {
        let (c2s_r, c2s_w) = os_pipe();
        let (s2c_r, mut s2c_w) = os_pipe();
        let (err_r, mut err_w) = os_pipe();

        let server = std::thread::spawn(move || {
            let mut r = BufReader::new(c2s_r);
            let init = read_message(&mut r).unwrap().unwrap();
            let id = init["id"].clone();
            // Reply to initialize, then immediately blast >160 KiB of logMessage notifications
            // BEFORE reading the queued 200 KiB didOpen from stdin!
            write_message(
                &mut s2c_w,
                &json!({"jsonrpc": "2.0", "id": id, "result": {"capabilities": {"definitionProvider": true}}}),
            )
            .unwrap();
            let big = "x".repeat(8192);
            for _ in 0..24 {
                write_message(
                    &mut s2c_w,
                    &json!({"jsonrpc": "2.0", "method": "window/logMessage", "params": {"type": 3, "message": big}}),
                )
                .unwrap();
            }
            // Write invalid UTF-8 bytes to stderr followed by more bytes (must NOT trigger EPIPE).
            err_w.write_all(b"bad \xff\xfe bytes\nstill alive\n").unwrap();
            err_w.flush().unwrap();

            let mut saw_big_open = false;
            while let Ok(Some(msg)) = read_message(&mut r) {
                match msg.get("method").and_then(Value::as_str).unwrap_or("") {
                    "textDocument/didOpen" => {
                        if msg["params"]["textDocument"]["text"].as_str().is_some_and(|t| t.len() >= 200_000) {
                            saw_big_open = true;
                        }
                    }
                    "shutdown" => {
                        write_message(&mut s2c_w, &json!({"jsonrpc": "2.0", "id": msg["id"], "result": null})).unwrap();
                    }
                    "exit" => break,
                    _ => {}
                }
            }
            assert!(saw_big_open, "expected queued 200 KiB didOpen to arrive without deadlocking");
        });

        let client = LspClient::start_with_io(
            LspServerId::Clangd,
            1,
            Box::new(s2c_r),
            Box::new(c2s_w),
            Some(Box::new(err_r)),
            None,
            Path::new("/tmp"),
            None,
            Arc::new(|_, _, _, _| {}),
        );
        // Queue a 200 KiB file (> OS 64 KiB pipe buffer) before initialize completes.
        let big_text: Arc<str> = Arc::from("a".repeat(200_000));
        client.did_open(Path::new("/tmp/huge.c"), LanguageId::C, &big_text);
        assert_eq!(client.wait_until_ready(Duration::from_secs(3)), ServerState::Ready);
        client.shutdown();
        server.join().unwrap();
    }

    #[test]
    fn shutdown_kills_grandchild_process_group_without_hanging() {
        let spec = LspServerSpec {
            id: LspServerId::Bash,
            program: PathBuf::from("/bin/sh"),
            args: vec!["-c".into(), "sleep 30 & exec sleep 30".into()],
            init_options: None,
        };
        let client = LspClient::spawn(&spec, 1, Path::new("/tmp"), Arc::new(|_, _, _, _| {})).unwrap();
        let t0 = Instant::now();
        client.shutdown();
        assert!(t0.elapsed() < Duration::from_secs(2), "shutdown hung for {:?}", t0.elapsed());
    }

    #[test]
    fn did_open_resyncs_changed_content_bounds_open_docs_and_burst_never_drops_frames() {
        let (c2s_r, c2s_w) = os_pipe();
        let (s2c_r, mut s2c_w) = os_pipe();
        let (seen_tx, seen_rx) = mpsc::channel::<Value>();
        let server = std::thread::spawn(move || {
            let mut r = BufReader::new(c2s_r);
            while let Ok(Some(msg)) = read_message(&mut r) {
                let _ = seen_tx.send(msg.clone());
                match msg.get("method").and_then(Value::as_str).unwrap_or("") {
                    "initialize" => {
                        write_message(
                            &mut s2c_w,
                            &json!({"jsonrpc": "2.0", "id": msg["id"], "result": {"capabilities": {}}}),
                        )
                        .unwrap();
                    }
                    "shutdown" => {
                        write_message(&mut s2c_w, &json!({"jsonrpc": "2.0", "id": msg["id"], "result": null})).unwrap();
                    }
                    "exit" => break,
                    _ => {}
                }
            }
        });

        let client = LspClient::start_with_io(
            LspServerId::Clangd,
            1,
            Box::new(s2c_r),
            Box::new(c2s_w),
            None,
            None,
            Path::new("/tmp"),
            None,
            Arc::new(|_, _, _, _| {}),
        );
        assert_eq!(client.wait_until_ready(Duration::from_secs(3)), ServerState::Ready);

        // 1. Same path with changed text must send didClose + fresh didOpen automatically.
        let p0 = PathBuf::from("/tmp/changing.c");
        let v1: Arc<str> = Arc::from("int x = 1;\n");
        let v2: Arc<str> = Arc::from("int x = 2;\n");
        client.did_open(&p0, LanguageId::C, &v1);
        client.did_open(&p0, LanguageId::C, &v1); // identical fingerprint -> idempotent
        client.did_open(&p0, LanguageId::C, &v2); // changed fingerprint -> didClose + didOpen(v2)

        // 2. Burst > 256 unique documents (exceeding both old WRITER_QUEUE_CAP=256 and MAX_OPEN_DOCS=256).
        for i in 0..300usize {
            let p = PathBuf::from(format!("/tmp/doc_{i}.c"));
            let txt: Arc<str> = Arc::from(format!("int f_{i}(void) {{ return {i}; }}\n"));
            client.did_open(&p, LanguageId::C, &txt);
        }
        assert!(client.open_doc_count() <= MAX_OPEN_DOCS, "open_docs exceeded LRU cap: {}", client.open_doc_count());

        client.shutdown();
        server.join().unwrap();

        let msgs: Vec<Value> = seen_rx.try_iter().collect();
        let opens_for_p0: Vec<&Value> = msgs
            .iter()
            .filter(|m| {
                m["method"] == json!("textDocument/didOpen")
                    && m["params"]["textDocument"]["uri"].as_str().is_some_and(|u| u.ends_with("/tmp/changing.c"))
            })
            .collect();
        assert_eq!(opens_for_p0.len(), 2, "expected v1 and v2 didOpen without duplicate v1: {opens_for_p0:?}");
        assert!(opens_for_p0[1]["params"]["textDocument"]["text"].as_str().unwrap().contains("int x = 2"));
        let total_opens = msgs.iter().filter(|m| m["method"] == json!("textDocument/didOpen")).count();
        assert_eq!(total_opens, 302, "no didOpen frame should be silently dropped in burst of 300+ docs");
        let total_closes = msgs.iter().filter(|m| m["method"] == json!("textDocument/didClose")).count();
        assert!(total_closes >= 45, "LRU eviction + resync must emit didClose, got {total_closes}");
    }

    #[test]
    fn timeout_loop_expires_requests_sends_cancel_and_handles_server_requests_progress_and_corrupt_framing() {
        // 1. WriterQueue backpressure: 64 MiB & 8192-frame data caps return WouldBlock while Control bypasses.
        let wq = WriterQueue::new();
        assert!(wq.push(WriterCmd::Send(json!({})), FrameClass::Data(WRITER_MAX_DATA_BYTES)).is_ok());
        let err = wq.push(WriterCmd::Send(json!({})), FrameClass::Data(1)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        assert!(wq.push(WriterCmd::Send(json!({})), FrameClass::Control).is_ok(), "Control must bypass byte cap");
        wq.abort();

        let wq2 = WriterQueue::new();
        for _ in 0..WRITER_MAX_DATA_FRAMES {
            wq2.push(WriterCmd::Send(json!({})), FrameClass::Data(1)).unwrap();
        }
        assert_eq!(
            wq2.push(WriterCmd::Send(json!({})), FrameClass::Data(1)).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(wq2.push(WriterCmd::Send(json!({})), FrameClass::Control).is_ok(), "Control must bypass frame cap");
        wq2.abort();

        // 2. Real timeout_loop expiry (50ms) + `$/cancelRequest`, read-only `workspace/executeCommand` (-32601),
        //    `workspace/configuration` >256 cap, multi-token `$/progress`, stderr invalid UTF-8 + >512B line,
        //    and `reader_loop` corrupt framing failure.
        let (c2s_r, c2s_w) = os_pipe();
        let (s2c_r, mut s2c_w) = os_pipe();
        let (err_r, mut err_w) = os_pipe();
        let (seen_tx, seen_rx) = mpsc::channel::<Value>();
        let (corrupt_tx, corrupt_rx) = mpsc::channel::<()>();

        let server = std::thread::spawn(move || {
            // Write invalid UTF-8 + oversized line to stderr to exercise `drain_stderr`.
            let _ = err_w.write_all(&[b'x'; 700]);
            let _ = err_w.write_all(b"\n\xff\xfe bad utf8 stderr\n");
            drop(err_w);

            let mut r = BufReader::new(c2s_r);
            while let Ok(Some(msg)) = read_message(&mut r) {
                let _ = seen_tx.send(msg.clone());
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                match method {
                    "initialize" => {
                        write_message(
                            &mut s2c_w,
                            &json!({"jsonrpc": "2.0", "id": msg["id"], "result": {"capabilities": {"definitionProvider": true}}}),
                        )
                        .unwrap();
                    }
                    "initialized" => {
                        // Overlapping progress tokens + orphan report.
                        write_message(&mut s2c_w, &json!({"jsonrpc":"2.0","method":"$/progress","params":{"token":"orphan","value":{"kind":"report","message":"ignored"}}})).unwrap();
                        write_message(&mut s2c_w, &json!({"jsonrpc":"2.0","method":"$/progress","params":{"token":"t1","value":{"kind":"begin","title":"Scan","percentage":10}}})).unwrap();
                        write_message(&mut s2c_w, &json!({"jsonrpc":"2.0","method":"$/progress","params":{"token":"t2","value":{"kind":"begin","title":"Index"}}})).unwrap();
                        write_message(&mut s2c_w, &json!({"jsonrpc":"2.0","method":"$/progress","params":{"token":"t1","value":{"kind":"end"}}})).unwrap();
                        write_message(&mut s2c_w, &json!({"jsonrpc":"2.0","method":"$/progress","params":{"token":"t2","value":{"kind":"end"}}})).unwrap();
                        // Server-to-client read-only executeCommand & oversized configuration request.
                        write_message(&mut s2c_w, &json!({"jsonrpc":"2.0","id":701,"method":"workspace/executeCommand","params":{"command":"rm"}})).unwrap();
                        let big_items: Vec<Value> = (0..300).map(|_| json!({"section": "x"})).collect();
                        write_message(&mut s2c_w, &json!({"jsonrpc":"2.0","id":702,"method":"workspace/configuration","params":{"items": big_items}})).unwrap();
                    }
                    // Intentionally ignore `textDocument/definition` so `timeout_loop` expires it!
                    "$/cancelRequest" => {
                        if corrupt_rx.try_recv().is_ok() {
                            // Inject corrupt framing to trigger `reader_loop` Err branch.
                            let _ = s2c_w.write_all(b"Content-Length: not-a-number\r\n\r\n");
                            let _ = s2c_w.flush();
                            break;
                        }
                    }
                    "exit" => break,
                    _ => {}
                }
            }
        });

        let client = LspClient::start_with_io(
            LspServerId::Clangd,
            1,
            Box::new(s2c_r),
            Box::new(c2s_w),
            Some(Box::new(err_r)),
            None,
            Path::new("/tmp"),
            None,
            Arc::new(|_, _, _, _| {}),
        );
        // Queue >MAX_PENDING_OPENS before initialize + oversized >MAX_PARSE_BYTES skip.
        let small: Arc<str> = Arc::from("int a;\n");
        for i in 0..(MAX_PENDING_OPENS + 5) {
            client.did_open(&PathBuf::from(format!("/tmp/pre_{i}.c")), LanguageId::C, &small);
        }
        let oversized: Arc<str> = Arc::from("x".repeat(MAX_PARSE_BYTES + 16));
        client.did_open(Path::new("/tmp/huge_skip.c"), LanguageId::C, &oversized);

        assert_eq!(client.wait_until_ready(Duration::from_secs(3)), ServerState::Ready);

        // Request with 50ms timeout -> expires in `timeout_loop` and emits `$/cancelRequest`!
        let err = client.request_blocking("textDocument/definition", json!({}), Duration::from_millis(50)).unwrap_err();
        assert_eq!(err, LspError::Timeout);

        // Trigger corrupt framing on next cancel so `reader_loop` hits Err -> `ServerState::Failed`.
        corrupt_tx.send(()).unwrap();
        let err2 =
            client.request_blocking("textDocument/definition", json!({}), Duration::from_millis(50)).unwrap_err();
        assert!(matches!(err2, LspError::Timeout | LspError::Transport(_)), "{err2:?}");

        let dl = Instant::now() + Duration::from_secs(3);
        while Instant::now() < dl && !matches!(client.state(), ServerState::Failed(_)) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            matches!(client.state(), ServerState::Failed(ref m) if m.contains("read error")),
            "{:?}",
            client.state()
        );

        client.shutdown();
        server.join().unwrap();

        let msgs: Vec<Value> = seen_rx.try_iter().collect();
        assert!(msgs.iter().any(|m| m["method"] == json!("$/cancelRequest")), "timeout_loop must send $/cancelRequest");
        let exec_reply = msgs.iter().find(|m| m.get("id") == Some(&json!(701))).expect("reply to executeCommand");
        assert_eq!(exec_reply["error"]["code"], json!(-32601));
        let cfg_reply = msgs.iter().find(|m| m.get("id") == Some(&json!(702))).expect("reply to configuration");
        assert_eq!(cfg_reply["result"].as_array().map(Vec::len), Some(256), "configuration must cap at 256 items");
    }
}
