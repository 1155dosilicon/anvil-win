//! MCP JSON-RPC 2.0 over stdio (newline-delimited JSON messages).
//!
//! Tool calls run on worker threads while the main loop keeps reading stdin, so
//! `notifications/cancelled` can stop a long build and `notifications/progress`
//! can be streamed back (when the client sends a `progressToken`). Read-only
//! calls (such as parallel `lsp_*` queries) execute concurrently up to
//! `MAX_CONCURRENT_READS`, while mutating/build/run tools act as strict FIFO
//! barriers. Every other request (`ping`, `tools/list`, `prompts/*`, `resources/*`)
//! is answered as soon as it arrives, even while tool calls wait in the queue.
//!
//! Closing stdin is the client's shutdown signal: running mutating calls are
//! cancelled and queued ones are dropped without starting; read-only calls still
//! finish and are answered, then the loop returns.

use std::any::Any;
use std::collections::VecDeque;
use std::io::{self, BufRead, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use anvil_lsp::uri_to_path;
use serde_json::{json, Value};

use crate::toolchain::CallContext;
use crate::tools::{ToolCallOutcome, ToolRegistry};

pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];
pub const DEFAULT_PROTOCOL_VERSION: &str = SUPPORTED_PROTOCOL_VERSIONS[0];

const SKILL_URI_PREFIX: &str = "anvil://skills/";
/// Maximum bytes accepted in a single JSON-RPC stdio line (64 MiB).
const MAX_LINE_BYTES: usize = 64 << 20;
/// Maximum concurrent read-only `tools/call` executions allowed in flight.
const MAX_CONCURRENT_READS: usize = 8;
/// Prefix used for server-initiated `roots/list` JSON-RPC request IDs.
const ROOTS_REQ_ID_PREFIX: &str = "anvil-roots-";
/// How long queued tool calls wait for the client's answer to an outstanding `roots/list`
/// request, so the first call resolves relative paths against the client's roots.
const ROOTS_WAIT_BUDGET: Duration = Duration::from_secs(2);
/// How often an idle MCP session checks whether cached LSP servers exceeded their idle
/// timeout or had their workspace directory removed (only active while an LSP is running).
const LSP_EVICT_INTERVAL: Duration = Duration::from_secs(30);

/// Sent in `initialize`: how an agent should drive this server.
pub const INSTRUCTIONS: &str = "Anvil: offline Windows x86_64 toolchain (Clang/LLVM, Rust gnullvm/UCRT, CMake/Ninja/CTest, Make, NASM, LLDB, clangd, rust-analyzer). \
All line/col numbers are 1-based; returned paths are absolute; relative input paths resolve against active MCP roots or the workspace. \
Loop: build with rust_cargo (check/build/test/clippy/clippy_fix/doc/fmt_check/fmt/clean/cached_crates + `env`) or cc_build (direct Clang/NASM, CMake+Ninja, or Makefile; supports `sanitizers`, `env`, returns output/executables, auto-refreshes clangd), lint C/C++ with cc_lint and format with cc_format (`mode` check or fix), test with rust_cargo(test)/cc_test, run with run_program (`env`), debug crashes with debug_run (supports `stdin`, `env`, `breakpoints` with `ignore N`/`if expr`, `unresolved_breakpoints`). \
Read `summary` first (refused calls have only `error`), then `diagnostics` (errors prioritized; `label`, `notes`, exact `fixes`) or `tests.failures`. \
Verbose fields (`command`, raw stdout/stderr, redundant debug transcripts, applied rename edits) are omitted by default (`output_omitted`/`truncated`/`errors_omitted`/`warnings_omitted`/`transcript_omitted` flag cuts; counts are real totals); pass `verbose: true` to include them. \
For plain text search use grep/rg; use lsp_* (`lsp_diagnostics` accepts `file` or `files`) for types, expand_macro, semantic definition/implementation/type_definition/references/call_hierarchy and rename — pass `symbol` on `line` instead of counting `col` (if `indexing` or `complete: false`, call again). \
lsp_* `col` counts UTF-16 code units, unlike compiler columns, so prefer `symbol`. Read-only LSP calls run in parallel. Guides: guide_list / guide_read (fallback when Anvil skills are not already installed).";

fn write_msg<W: Write>(writer: &mut W, msg: &Value) -> io::Result<()> {
    let mut encoded = serde_json::to_string(msg).expect("JSON-RPC message serializes");
    encoded.push('\n');
    writer.write_all(encoded.as_bytes())?;
    writer.flush()
}

enum Incoming {
    Line(String),
    /// A line that cannot be a JSON-RPC message: answered with this error code and message (id null).
    Reject(i64, String),
}

fn read_bounded_line<R: BufRead>(reader: &mut R, buf: &mut Vec<u8>, max_bytes: usize) -> io::Result<Option<bool>> {
    buf.clear();
    let mut exceeded = false;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(if buf.is_empty() && !exceeded {
                None
            } else {
                Some(exceeded)
            });
        }
        let (chunk, done) = match available.iter().position(|&b| b == b'\n') {
            Some(i) => (&available[..=i], true),
            None => (available, false),
        };
        let take = chunk.len();
        if !exceeded {
            if buf.len().saturating_add(take) > max_bytes {
                exceeded = true;
                buf.clear();
            } else {
                buf.extend_from_slice(chunk);
            }
        }
        reader.consume(take);
        if done {
            return Ok(Some(exceeded));
        }
    }
}

/// Read stdin on a plain (not scoped) thread: if the main loop ends early, nothing joins this
/// thread, which may stay blocked in `read` until the process exits.
fn spawn_reader<R: BufRead + Send + 'static>(
    mut reader: R,
    tx: mpsc::Sender<Incoming>,
) -> thread::JoinHandle<io::Result<()>> {
    thread::spawn(move || {
        // Raw bytes: a line that is not valid UTF-8 gets a JSON-RPC parse error instead of
        // ending the whole session (`read_line` would fail) or running with U+FFFD in its strings.
        let mut line = Vec::new();
        while let Some(oversized) = read_bounded_line(&mut reader, &mut line, MAX_LINE_BYTES)? {
            let item = if oversized {
                Incoming::Reject(
                    -32600,
                    format!("Invalid Request: message exceeds {MAX_LINE_BYTES} byte limit"),
                )
            } else {
                match std::str::from_utf8(&line) {
                    // U+FEFF is not whitespace for `trim`: strip the BOM some writers put first.
                    Ok(text) => match text.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}') {
                        "" => continue,
                        text => Incoming::Line(text.to_string()),
                    },
                    Err(e) => Incoming::Reject(-32700, format!("Parse error: invalid UTF-8 ({e})")),
                }
            };
            if tx.send(item).is_err() {
                break;
            }
        }
        Ok(())
    })
}

struct InFlightCall {
    id: Value,
    cancel: Arc<AtomicBool>,
    is_read_only: bool,
}

struct FinishedCall {
    cancel: Arc<AtomicBool>,
    id: Value,
    /// `Err` carries the panic message of a tool that panicked.
    outcome: Result<ToolCallOutcome, String>,
}

struct ProgressEvent {
    token: Value,
    progress: u64,
    message: String,
    cancel: Arc<AtomicBool>,
}

fn cancel_all(in_flight: &[InFlightCall]) {
    for c in in_flight {
        c.cancel.store(true, Ordering::Relaxed);
    }
}

fn panic_message(panic: &(dyn Any + Send)) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|s| (*s).to_string())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".to_string())
}

struct RootsState {
    client_supports_roots: bool,
    next_req_seq: u64,
    last_applied_seq: u64,
    pending: Option<(Value, Instant)>,
}

impl RootsState {
    fn new() -> Self {
        Self {
            client_supports_roots: false,
            next_req_seq: 1,
            last_applied_seq: 0,
            pending: None,
        }
    }

    fn waiting_for_roots(&self, stdin_open: bool) -> bool {
        stdin_open
            && self
                .pending
                .as_ref()
                .is_some_and(|(_, at)| at.elapsed() < ROOTS_WAIT_BUDGET)
    }
}

/// If `msg` is a JSON-RPC response to one of our server-initiated `roots/list` requests,
/// apply the returned roots to `registry` and return `true`.
fn try_handle_roots_response(msg: &Value, registry: &ToolRegistry, roots: &mut RootsState) -> bool {
    if msg.get("method").is_some() {
        return false;
    }
    let Some(id) = msg.get("id") else {
        return false;
    };
    let Some(seq) = id
        .as_str()
        .and_then(|s| s.strip_prefix(ROOTS_REQ_ID_PREFIX))
        .and_then(|n| n.parse::<u64>().ok())
    else {
        return false;
    };
    if roots.pending.as_ref().is_some_and(|(pid, _)| pid == id) {
        roots.pending = None;
    }
    if seq < roots.last_applied_seq {
        return true;
    }
    if let Some(arr) = msg.pointer("/result/roots").and_then(Value::as_array) {
        roots.last_applied_seq = seq;
        let mut paths: Vec<PathBuf> = Vec::new();
        let mut seen: Vec<String> = Vec::new();
        for item in arr {
            if let Some(uri) = item.get("uri").and_then(Value::as_str) {
                if let Some(path) = uri_to_path(uri).filter(|p| p.is_dir()) {
                    let key = path
                        .to_string_lossy()
                        .replace('/', "\\")
                        .trim_end_matches('\\')
                        .to_ascii_lowercase();
                    if !seen.contains(&key) {
                        seen.push(key);
                        paths.push(path);
                    }
                }
            }
        }
        registry.set_roots(paths);
    }
    true
}

/// A client message after the JSON-RPC 2.0 envelope check.
enum Envelope<'m> {
    Request {
        id: Value,
        method: &'m str,
        params: &'m Value,
    },
    Notification {
        method: &'m str,
        params: &'m Value,
    },
    /// A response (no `method`), e.g. to our `roots/list` request. Never answered.
    Response,
    /// An invalid message that gets this error reply.
    Invalid(Value),
    /// An invalid message without an `id`: there is nothing to reply to.
    Ignored,
}

static NULL: Value = Value::Null;

fn is_valid_id(id: &Value) -> bool {
    id.is_string() || id.is_i64() || id.is_u64()
}

/// `-32600` for a message that has an `id` (echoed when it is a valid one), nothing otherwise.
fn invalid_request<'m>(id: Option<&Value>, message: &str) -> Envelope<'m> {
    match id {
        Some(id) => {
            let id = if is_valid_id(id) { id.clone() } else { Value::Null };
            Envelope::Invalid(json_error(id, -32600, format!("Invalid Request: {message}")))
        }
        None => Envelope::Ignored,
    }
}

/// Check the envelope: MCP requires `"jsonrpc": "2.0"` and a string or integer request `id`
/// (never null). Messages without `method` are responses when they carry `result`/`error`.
fn classify(msg: &Value) -> Envelope<'_> {
    let Some(obj) = msg.as_object() else {
        return Envelope::Invalid(json_error(Value::Null, -32600, "Invalid Request: expected JSON object"));
    };
    let id = obj.get("id");
    let method = match obj.get("method") {
        Some(Value::String(m)) => m.as_str(),
        Some(_) => {
            let echo = id.filter(|v| is_valid_id(v)).cloned().unwrap_or(Value::Null);
            return Envelope::Invalid(json_error(echo, -32600, "Invalid Request: `method` must be a string"));
        }
        None if obj.contains_key("result") || obj.contains_key("error") => return Envelope::Response,
        None => {
            let echo = id.filter(|v| is_valid_id(v)).cloned().unwrap_or(Value::Null);
            return Envelope::Invalid(json_error(echo, -32600, "Invalid Request: missing method"));
        }
    };
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return invalid_request(id, "`jsonrpc` must be \"2.0\"");
    }
    let params = obj.get("params").unwrap_or(&NULL);
    match id {
        None => Envelope::Notification { method, params },
        Some(id) if is_valid_id(id) => Envelope::Request {
            id: id.clone(),
            method,
            params,
        },
        Some(_) => Envelope::Invalid(json_error(
            Value::Null,
            -32600,
            "Invalid Request: `id` must be a string or integer",
        )),
    }
}

/// State of one stdio session, owned by the main loop (the only writer of stdout).
struct Session<'r, 'w, W: Write> {
    registry: &'r ToolRegistry,
    writer: &'w mut W,
    /// Tool calls waiting to start, in arrival order.
    queue: VecDeque<ToolCall>,
    in_flight: Vec<InFlightCall>,
    roots: RootsState,
    stdin_open: bool,
    /// Next monotonic deadline to sweep idle/deleted-workspace LSP servers.
    next_lsp_evict: Option<Instant>,
}

impl<'r, W: Write> Session<'r, '_, W> {
    /// Write one message. A broken stdout ends the session, so stop the running calls first.
    fn send(&mut self, msg: &Value) -> io::Result<()> {
        let result = write_msg(self.writer, msg);
        if result.is_err() {
            cancel_all(&self.in_flight);
        }
        result
    }

    fn request_roots(&mut self) -> io::Result<()> {
        let id = Value::String(format!("{ROOTS_REQ_ID_PREFIX}{}", self.roots.next_req_seq));
        self.roots.next_req_seq += 1;
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "roots/list",
            "params": {}
        }))?;
        self.roots.pending = Some((id, Instant::now()));
        Ok(())
    }

    fn evict_interval(&self) -> Duration {
        LSP_EVICT_INTERVAL.min(self.registry.lsp_idle_timeout().max(Duration::from_millis(50)))
    }

    /// Sweep idle or deleted-workspace LSP servers on a monotonic schedule so periodic
    /// non-LSP traffic (`ping`, `cc_build`, `rust_cargo`) cannot starve eviction.
    fn maybe_evict_lsp(&mut self) {
        if !self.registry.has_active_lsp() {
            self.next_lsp_evict = None;
            return;
        }
        let now = Instant::now();
        let interval = self.evict_interval();
        match self.next_lsp_evict {
            None => self.next_lsp_evict = Some(now + interval),
            Some(due) if now >= due => {
                self.registry.evict_stale_lsp();
                self.next_lsp_evict = self.registry.has_active_lsp().then(|| Instant::now() + interval);
            }
            Some(_) => {}
        }
    }

    fn run<'scope>(
        &mut self,
        scope: &'scope thread::Scope<'scope, 'r>,
        lines: &mpsc::Receiver<Incoming>,
    ) -> io::Result<()> {
        let (done_tx, done_rx) = mpsc::channel::<FinishedCall>();
        let (progress_tx, progress_rx) = mpsc::channel::<ProgressEvent>();
        loop {
            self.flush_progress(&progress_rx)?;
            while let Ok(fin) = done_rx.try_recv() {
                self.finish(fin, &progress_rx)?;
            }
            while self.stdin_open {
                match lines.try_recv() {
                    Ok(item) => self.accept(item)?,
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => self.close_stdin(),
                }
            }
            self.dispatch(scope, &done_tx, &progress_tx);
            self.maybe_evict_lsp();

            if !self.stdin_open && self.queue.is_empty() && self.in_flight.is_empty() {
                return Ok(());
            }
            let waiting_for_roots = self.roots.waiting_for_roots(self.stdin_open) && !self.queue.is_empty();
            if self.stdin_open && self.in_flight.is_empty() && !waiting_for_roots {
                if let Some(due) = self.next_lsp_evict {
                    let poll = due.saturating_duration_since(Instant::now());
                    match lines.recv_timeout(poll) {
                        Ok(item) => self.accept(item)?,
                        Err(mpsc::RecvTimeoutError::Timeout) => self.maybe_evict_lsp(),
                        Err(mpsc::RecvTimeoutError::Disconnected) => self.close_stdin(),
                    }
                } else {
                    match lines.recv() {
                        Ok(item) => self.accept(item)?,
                        Err(_) => self.close_stdin(),
                    }
                }
            } else if self.stdin_open {
                match lines.recv_timeout(Duration::from_millis(15)) {
                    Ok(item) => self.accept(item)?,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => self.close_stdin(),
                }
            } else if let Ok(fin) = done_rx.recv_timeout(Duration::from_millis(20)) {
                self.finish(fin, &progress_rx)?;
            }
        }
    }

    /// Handle one incoming line. A panic while handling it must not take the session down.
    fn accept(&mut self, item: Incoming) -> io::Result<()> {
        match item {
            Incoming::Reject(code, message) => self.send(&json_error(Value::Null, code, message)),
            Incoming::Line(raw) => match catch_unwind(AssertUnwindSafe(|| self.handle_message(&raw))) {
                Ok(result) => result,
                Err(panic) => self.recover(&raw, &panic_message(&*panic)),
            },
        }
    }

    /// After a panic: answer the request with `-32603`, and stop waiting for roots that will
    /// never be applied if the panic came from a `roots/list` response.
    fn recover(&mut self, raw: &str, message: &str) -> io::Result<()> {
        eprintln!("anvil mcp: internal error while handling a message: {message}");
        let msg: Value = serde_json::from_str(raw).unwrap_or(Value::Null);
        match classify(&msg) {
            Envelope::Request { id, .. } => self.send(&json_error(id, -32603, format!("Internal error: {message}"))),
            Envelope::Response => {
                self.roots.pending = None;
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn handle_message(&mut self, raw: &str) -> io::Result<()> {
        let msg: Value = match serde_json::from_str(raw) {
            Ok(v) => v,
            Err(e) => return self.send(&json_error(Value::Null, -32700, format!("Parse error: {e}"))),
        };
        match classify(&msg) {
            Envelope::Invalid(reply) => self.send(&reply),
            Envelope::Ignored => Ok(()),
            Envelope::Response => {
                try_handle_roots_response(&msg, self.registry, &mut self.roots);
                Ok(())
            }
            Envelope::Notification { method, params } => match method {
                "notifications/cancelled" => {
                    self.cancel(params.get("requestId"));
                    Ok(())
                }
                "notifications/initialized" if self.roots.client_supports_roots && self.roots.pending.is_none() => {
                    self.request_roots()
                }
                "notifications/roots/list_changed" if self.roots.client_supports_roots => self.request_roots(),
                _ => Ok(()),
            },
            Envelope::Request {
                id,
                method: "tools/call",
                params,
            } => match parse_tool_call(id, params, self.registry) {
                Ok(call) => {
                    self.queue.push_back(call);
                    Ok(())
                }
                Err(reply) => self.send(&reply),
            },
            Envelope::Request { id, method, params } => {
                if method == "initialize" && params.pointer("/capabilities/roots").is_some_and(Value::is_object) {
                    self.roots.client_supports_roots = true;
                }
                let reply = handle_request(id, method, params, self.registry);
                self.send(&reply)
            }
        }
    }

    /// `notifications/cancelled`: stop a running call, or drop a queued one before it starts.
    /// Neither gets a response (MCP spec).
    fn cancel(&mut self, request_id: Option<&Value>) {
        let Some(id) = request_id else {
            return;
        };
        if let Some(call) = self.in_flight.iter().find(|c| &c.id == id) {
            call.cancel.store(true, Ordering::Relaxed);
        } else if let Some(pos) = self.queue.iter().position(|c| &c.id == id) {
            self.queue.remove(pos);
        }
    }

    /// stdin EOF: the client is shutting down. Cancel running mutating calls and drop queued
    /// ones, so no build, run or file rewrite starts or continues after the client left.
    fn close_stdin(&mut self) {
        if !self.stdin_open {
            return;
        }
        self.stdin_open = false;
        let queued = self.queue.len();
        self.queue.retain(|c| c.read_only);
        let dropped = queued - self.queue.len();
        let mut cancelled = 0;
        for call in self.in_flight.iter().filter(|c| !c.is_read_only) {
            call.cancel.store(true, Ordering::Relaxed);
            cancelled += 1;
        }
        if dropped + cancelled > 0 {
            eprintln!(
                "anvil mcp: stdin closed; cancelled {cancelled} running and dropped {dropped} queued tool call(s)"
            );
        }
    }

    /// Start queued tool calls in FIFO order, running consecutive read-only calls in parallel.
    fn dispatch<'scope>(
        &mut self,
        scope: &'scope thread::Scope<'scope, 'r>,
        done_tx: &mpsc::Sender<FinishedCall>,
        progress_tx: &mpsc::Sender<ProgressEvent>,
    ) {
        while let Some(call) = self.queue.front() {
            if self.roots.waiting_for_roots(self.stdin_open) {
                break;
            }
            let can_start = if call.read_only {
                self.in_flight.len() < MAX_CONCURRENT_READS && self.in_flight.iter().all(|c| c.is_read_only)
            } else {
                self.in_flight.is_empty()
            };
            if !can_start {
                break;
            }
            let call = self.queue.pop_front().expect("front exists");
            spawn_tool_call(scope, self.registry, call, done_tx, progress_tx, &mut self.in_flight);
        }
    }

    fn flush_progress(&mut self, progress_rx: &mpsc::Receiver<ProgressEvent>) -> io::Result<()> {
        while let Ok(ev) = progress_rx.try_recv() {
            if ev.cancel.load(Ordering::Relaxed) {
                continue;
            }
            self.send(&json!({
                "jsonrpc": "2.0",
                "method": "notifications/progress",
                "params": {
                    "progressToken": ev.token,
                    "progress": ev.progress,
                    "message": ev.message
                }
            }))?;
        }
        Ok(())
    }

    fn finish(&mut self, fin: FinishedCall, progress_rx: &mpsc::Receiver<ProgressEvent>) -> io::Result<()> {
        // The worker sends all of its progress before `fin`, so flushing here guarantees no
        // `notifications/progress` for this call is written after its response (MCP spec).
        self.flush_progress(progress_rx)?;
        if let Some(pos) = self.in_flight.iter().position(|c| Arc::ptr_eq(&c.cancel, &fin.cancel)) {
            self.in_flight.remove(pos);
        }
        // A cancelled request gets no response (MCP spec).
        if fin.cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
        let reply = match fin.outcome {
            Ok(outcome) => tool_result(fin.id, &outcome),
            Err(panic) => json_error(fin.id, -32603, format!("Internal error: tool panicked: {panic}")),
        };
        self.send(&reply)
    }
}

/// Run the MCP stdio loop reading line-delimited JSON-RPC from `reader` and writing responses to `writer`.
///
/// Read-only `tools/call` requests (e.g. `lsp_hover`, `lsp_references`, `lsp_definition`) execute
/// concurrently up to `MAX_CONCURRENT_READS`; mutating/build/run tools act as strict FIFO barriers.
/// Returns once `reader` reaches EOF and the remaining calls have finished (see the module docs).
pub fn serve_stdio<R, W>(reader: R, writer: &mut W, registry: &ToolRegistry) -> io::Result<()>
where
    R: BufRead + Send + 'static,
    W: Write,
{
    let (line_tx, line_rx) = mpsc::channel::<Incoming>();
    let reader_thread = spawn_reader(reader, line_tx);
    let mut session = Session {
        registry,
        writer,
        queue: VecDeque::new(),
        in_flight: Vec::new(),
        roots: RootsState::new(),
        stdin_open: true,
        next_lsp_evict: None,
    };
    let result = thread::scope(|scope| {
        let result = catch_unwind(AssertUnwindSafe(|| session.run(scope, &line_rx))).unwrap_or_else(|panic| {
            Err(io::Error::other(format!(
                "MCP main loop panicked: {}",
                panic_message(&*panic)
            )))
        });
        // The scope joins the workers before returning: make the running ones stop now.
        if result.is_err() {
            cancel_all(&session.in_flight);
        }
        result
    });
    match result {
        // stdin reached EOF, so the reader has finished: report its read error, if any.
        Ok(()) => reader_thread.join().unwrap_or(Ok(())),
        // The reader may still be blocked reading stdin; leave it detached.
        Err(e) => Err(e),
    }
}

/// Run one tool call on a worker; a panic becomes `Err(message)` (answered with `-32603`).
fn run_tool_job(
    registry: &ToolRegistry,
    name: &str,
    args: &Value,
    ctx: &CallContext,
) -> Result<ToolCallOutcome, String> {
    catch_unwind(AssertUnwindSafe(|| {
        #[cfg(test)]
        if args.get("__test_panic").is_some() {
            panic!("test panic in a tool call");
        }
        registry.call_tool_with(name, args, ctx)
    }))
    .map_err(|panic| panic_message(&*panic))
}

fn spawn_tool_call<'scope, 'env>(
    scope: &'scope thread::Scope<'scope, 'env>,
    registry: &'env ToolRegistry,
    call: ToolCall,
    done_tx: &mpsc::Sender<FinishedCall>,
    progress_tx: &mpsc::Sender<ProgressEvent>,
    in_flight: &mut Vec<InFlightCall>,
) {
    let mut ctx = CallContext::default();
    let cancel = Arc::clone(&ctx.cancel);
    if let Some(token) = call.progress_token {
        let tx = progress_tx.clone();
        let counter = AtomicU64::new(0);
        let prog_cancel = Arc::clone(&cancel);
        ctx.progress = Some(Arc::new(move |msg: &str| {
            if prog_cancel.load(Ordering::Relaxed) {
                return;
            }
            let n = counter.fetch_add(1, Ordering::Relaxed) + 1;
            let _ = tx.send(ProgressEvent {
                token: token.clone(),
                progress: n,
                message: msg.to_string(),
                cancel: Arc::clone(&prog_cancel),
            });
        }));
    }
    in_flight.push(InFlightCall {
        id: call.id.clone(),
        cancel: Arc::clone(&cancel),
        is_read_only: call.read_only,
    });
    let done = done_tx.clone();
    let ToolCall { id, name, args, .. } = call;
    scope.spawn(move || {
        let outcome = run_tool_job(registry, &name, &args, &ctx);
        let _ = done.send(FinishedCall { cancel, id, outcome });
    });
}

struct ToolCall {
    id: Value,
    name: String,
    args: Value,
    progress_token: Option<Value>,
    /// [`ToolRegistry::is_concurrent_read_only`], decided once on arrival.
    read_only: bool,
}

/// Validate `tools/call` params: an unknown tool or `arguments` that are neither an object nor
/// null are protocol errors (`-32602`); bad argument values are reported later as tool errors.
fn parse_tool_call(id: Value, params: &Value, registry: &ToolRegistry) -> Result<ToolCall, Value> {
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return Err(json_error(id, -32602, "Invalid params: missing tool `name`"));
    };
    if !registry.has_tool(name) {
        return Err(json_error(
            id,
            -32602,
            format!("Unknown tool: {name} (call tools/list to see valid tools)"),
        ));
    }
    let args = match params.get("arguments") {
        None | Some(Value::Null) => json!({}),
        Some(args @ Value::Object(_)) => args.clone(),
        Some(_) => return Err(json_error(id, -32602, "Invalid params: `arguments` must be an object")),
    };
    Ok(ToolCall {
        read_only: registry.is_concurrent_read_only(name, &args),
        id,
        name: name.to_string(),
        args,
        progress_token: params.pointer("/_meta/progressToken").filter(|v| !v.is_null()).cloned(),
    })
}

fn tool_result(id: Value, outcome: &ToolCallOutcome) -> Value {
    // Compact JSON: pretty-printing costs agents ~30% more tokens for nothing.
    let text = serde_json::to_string(&outcome.payload).expect("tool payload serializes");
    json_ok(
        id,
        json!({
            "content": [{ "type": "text", "text": text }],
            "isError": outcome.is_error
        }),
    )
}

fn skill_resource_uri(name: &str) -> String {
    format!("{SKILL_URI_PREFIX}{name}")
}

/// Process one JSON-RPC line and return `Some(response)` for requests (and invalid messages),
/// or `None` for notifications and responses.
/// (`tools/call` is executed synchronously here, without cancellation or progress.)
pub fn handle_line(raw: &str, registry: &ToolRegistry) -> Option<Value> {
    let msg: Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(e) => {
            return Some(json_error(Value::Null, -32700, format!("Parse error: {e}")));
        }
    };
    match classify(&msg) {
        Envelope::Request { id, method, params } => Some(handle_request(id, method, params, registry)),
        Envelope::Invalid(reply) => Some(reply),
        // Notifications never get a response (JSON-RPC 2.0), nor do responses.
        Envelope::Notification { .. } | Envelope::Response | Envelope::Ignored => None,
    }
}

/// Answer one request whose envelope is valid.
fn handle_request(id: Value, method: &str, params: &Value, registry: &ToolRegistry) -> Value {
    match method {
        "initialize" => {
            let requested = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(DEFAULT_PROTOCOL_VERSION);
            let version = if SUPPORTED_PROTOCOL_VERSIONS.contains(&requested) {
                requested
            } else {
                DEFAULT_PROTOCOL_VERSION
            };
            json_ok(
                id,
                json!({
                    "protocolVersion": version,
                    "capabilities": {
                        "tools": {},
                        "resources": {},
                        "prompts": {}
                    },
                    "serverInfo": {
                        "name": "anvil",
                        "version": anvil_core::ANVIL_VERSION
                    },
                    "instructions": INSTRUCTIONS
                }),
            )
        }
        "ping" => json_ok(id, json!({})),
        "tools/list" => json_ok(id, json!({ "tools": registry.list_tools() })),
        "tools/call" => match parse_tool_call(id, params, registry) {
            Ok(call) => tool_result(call.id, &registry.call_tool(&call.name, &call.args)),
            Err(reply) => reply,
        },
        "resources/list" => {
            let resources: Vec<Value> = registry
                .skill_catalog()
                .into_iter()
                .map(|(name, title, description)| {
                    json!({
                        "uri": skill_resource_uri(&name),
                        "name": name,
                        "title": title,
                        "description": description,
                        "mimeType": "text/markdown"
                    })
                })
                .collect();
            json_ok(id, json!({ "resources": resources }))
        }
        "resources/templates/list" => json_ok(id, json!({ "resourceTemplates": [] })),
        "resources/read" => {
            let uri = params.get("uri").and_then(Value::as_str).unwrap_or("");
            let skill = uri
                .strip_prefix(SKILL_URI_PREFIX)
                .and_then(|name| registry.read_skill(name));
            match skill {
                Some((_, _, text)) => json_ok(
                    id,
                    json!({ "contents": [{ "uri": uri, "mimeType": "text/markdown", "text": text }] }),
                ),
                None => json_error(id, -32002, format!("Resource not found: {uri}")),
            }
        }
        "prompts/list" => {
            let prompts: Vec<Value> = registry
                .skill_catalog()
                .into_iter()
                .map(|(name, title, description)| {
                    json!({ "name": name, "title": title, "description": description, "arguments": [] })
                })
                .collect();
            json_ok(id, json!({ "prompts": prompts }))
        }
        "prompts/get" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            match registry.read_skill(name) {
                Some((_, description, text)) => json_ok(
                    id,
                    json!({
                        "description": description,
                        "messages": [{ "role": "user", "content": { "type": "text", "text": text } }]
                    }),
                ),
                None => json_error(id, -32602, format!("Unknown prompt: {name}")),
            }
        }
        #[cfg(test)]
        "anvil/test-panic" => panic!("test panic while handling a request"),
        other => json_error(id, -32601, format!("Method not found: {other}")),
    }
}

fn json_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn json_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into()
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use anvil_core::{EnvMode, InstallLayout};
    use std::io::Cursor;

    fn test_registry(tmp: &tempfile::TempDir) -> ToolRegistry {
        ToolRegistry::new(
            InstallLayout::new(tmp.path().join("anvil")),
            tmp.path().to_path_buf(),
            EnvMode::Sandbox(tmp.path().join("sandbox")),
        )
    }

    fn serve(reg: &ToolRegistry, input: Vec<u8>) -> Vec<Value> {
        let mut out = Vec::new();
        serve_stdio(Cursor::new(input), &mut out, reg).unwrap();
        String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[test]
    fn initialize_negotiates_latest_supported_version() {
        let tmp = tempfile::tempdir().unwrap();
        let reg = test_registry(&tmp);

        // Supported older version is echoed back.
        let r1 = handle_line(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}"#,
            &reg,
        )
        .unwrap();
        assert_eq!(r1["result"]["protocolVersion"], "2024-11-05");

        // Newer unknown version negotiates to latest supported ("2025-06-18"), not oldest.
        let r2 = handle_line(
            r#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#,
            &reg,
        )
        .unwrap();
        assert_eq!(r2["result"]["protocolVersion"], "2025-06-18");
    }

    #[test]
    fn panics_get_internal_errors_and_the_session_continues() {
        let tmp = tempfile::tempdir().unwrap();
        let reg = test_registry(&tmp);
        let input = [
            json!({"jsonrpc":"2.0","id":1,"method":"anvil/test-panic"}),
            json!({"jsonrpc":"2.0","id":2,"method":"ping"}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"guide_list","arguments":{"__test_panic":true}}}),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"guide_list","arguments":{}}}),
        ]
        .iter()
        .map(|m| format!("{m}\n"))
        .collect::<String>();
        let msgs = serve(&reg, input.into_bytes());
        let by_id = |id: i64| {
            msgs.iter()
                .find(|m| m["id"] == id)
                .unwrap_or_else(|| panic!("{id}: {msgs:?}"))
        };
        assert_eq!(by_id(1)["error"]["code"], -32603, "{msgs:?}");
        assert!(by_id(2)["result"].is_object(), "the main loop survived: {msgs:?}");
        assert_eq!(by_id(3)["error"]["code"], -32603, "{msgs:?}");
        assert!(by_id(3)["error"]["message"].as_str().unwrap().contains("test panic"));
        assert_eq!(by_id(4)["result"]["isError"], false, "{msgs:?}");
    }

    #[test]
    fn envelope_and_tools_call_params_are_validated() {
        let tmp = tempfile::tempdir().unwrap();
        let reg = test_registry(&tmp);
        let reply = |line: &str| handle_line(line, &reg);
        let error = |line: &str| {
            let r = reply(line).unwrap_or_else(|| panic!("no reply to {line}"));
            (r["id"].clone(), r["error"]["code"].as_i64().unwrap_or(0))
        };

        assert_eq!(
            error(r#"{"jsonrpc":"2.0","id":{"x":1},"method":"ping"}"#),
            (Value::Null, -32600)
        );
        assert_eq!(
            error(r#"{"jsonrpc":"2.0","id":[1],"method":"ping"}"#),
            (Value::Null, -32600)
        );
        assert_eq!(
            error(r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#),
            (Value::Null, -32600)
        );
        assert_eq!(error(r#"{"id":12,"method":"ping"}"#), (json!(12), -32600));
        assert_eq!(
            error(r#"{"jsonrpc":"1.0","id":"a","method":"ping"}"#),
            (json!("a"), -32600)
        );
        assert_eq!(error(r#"{"jsonrpc":"2.0","id":5,"method":7}"#), (json!(5), -32600));
        assert_eq!(
            error(r#"{"jsonrpc":"2.0","id":1.5,"method":"ping"}"#),
            (Value::Null, -32600)
        );
        assert_eq!(error("{}"), (Value::Null, -32600));
        assert_eq!(error(r#"{"jsonrpc":"2.0"}"#), (Value::Null, -32600));
        assert_eq!(error(r#"{"jsonrpc":"2.0","method":123}"#), (Value::Null, -32600));
        assert_eq!(error("[1,2]"), (Value::Null, -32600));
        assert_eq!(error("{nope"), (Value::Null, -32700));
        // Invalid notifications have no id to answer.
        assert!(reply(r#"{"method":"notifications/initialized"}"#).is_none());
        assert!(reply(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).is_none());
        // Valid string and number ids are echoed.
        assert_eq!(
            reply(r#"{"jsonrpc":"2.0","id":"s-1","method":"ping"}"#).unwrap()["id"],
            "s-1"
        );
        assert_eq!(reply(r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#).unwrap()["id"], 7);

        // Unknown tools and non-object `arguments` are protocol errors, not tool results.
        let call = |name: &str, args: Value| {
            error(
                &json!({"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":name,"arguments":args}})
                    .to_string(),
            )
        };
        assert_eq!(call("no_such_tool", json!({})), (json!(9), -32602));
        assert_eq!(call("guide_list", json!([1, 2, 3])), (json!(9), -32602));
        assert_eq!(call("rust_cargo", json!("check")), (json!(9), -32602));
        assert_eq!(
            error(r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{}}"#),
            (json!(9), -32602)
        );
        let ok =
            reply(r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"guide_list","arguments":null}}"#)
                .unwrap();
        assert_eq!(ok["result"]["isError"], false, "{ok}");
    }

    #[test]
    fn bom_is_stripped_and_invalid_utf8_is_a_parse_error() {
        let tmp = tempfile::tempdir().unwrap();
        let reg = test_registry(&tmp);
        let mut input = b"\xEF\xBB\xBF".to_vec();
        input.extend_from_slice(br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#);
        input.push(b'\n');
        input.extend_from_slice(br#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"guide_read","arguments":{"name":"rust-systems"#);
        input.extend_from_slice(b"\xFF\"}}}\n");
        input.extend_from_slice(b"\xEF\xBB\xBF{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"ping\"}\r\n");
        let msgs = serve(&reg, input);
        assert_eq!(msgs.len(), 3, "{msgs:?}");
        assert_eq!(msgs[0]["id"], 1);
        assert!(msgs[0]["result"]["serverInfo"].is_object(), "{msgs:?}");
        // The call with an invalid byte in a string never ran.
        assert_eq!(msgs[1]["id"], Value::Null);
        assert_eq!(msgs[1]["error"]["code"], -32700);
        assert!(msgs[1]["error"]["message"].as_str().unwrap().contains("UTF-8"));
        assert_eq!(msgs[2]["id"], 3);
    }

    #[test]
    fn serve_stdio_requests_roots_and_updates_default_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let initial_ws = tmp.path().join("initial");
        let root_a = tmp.path().join("root_a");
        let root_b = tmp.path().join("root_b");
        std::fs::create_dir_all(&initial_ws).unwrap();
        std::fs::create_dir_all(&root_a).unwrap();
        std::fs::create_dir_all(&root_b).unwrap();
        let reg = ToolRegistry::new(
            InstallLayout::new(tmp.path().join("anvil")),
            initial_ws.clone(),
            EnvMode::Sandbox(tmp.path().join("sandbox")),
        );

        let root_a_uri = anvil_lsp::path_to_uri(&root_a).unwrap();
        let root_b_uri = anvil_lsp::path_to_uri(&root_b).unwrap();
        let input = format!(
            "{}\n{}\n{}\n{}\n{}\n",
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": { "roots": { "listChanged": true } }
                }
            }),
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
            json!({
                "jsonrpc": "2.0",
                "id": "anvil-roots-1",
                "result": { "roots": [{ "uri": root_a_uri, "name": "root_a" }] }
            }),
            json!({ "jsonrpc": "2.0", "method": "notifications/roots/list_changed" }),
            json!({
                "jsonrpc": "2.0",
                "id": "anvil-roots-2",
                "result": { "roots": [{ "uri": root_b_uri, "name": "root_b" }] }
            }),
        );
        let msgs = serve(&reg, input.into_bytes());
        let roots_reqs: Vec<&Value> = msgs
            .iter()
            .filter(|m| m.get("method").and_then(Value::as_str) == Some("roots/list"))
            .collect();
        assert_eq!(roots_reqs.len(), 2, "expected 2 roots/list requests: {msgs:?}");
        assert_eq!(reg.default_workspace(), root_b);
    }

    #[test]
    fn json_rpc_response_without_method_gets_no_error_reply() {
        let tmp = tempfile::tempdir().unwrap();
        let reg = test_registry(&tmp);
        assert!(handle_line(r#"{"jsonrpc":"2.0","id":"anvil-roots-9","result":{"roots":[]}}"#, &reg).is_none());
        assert!(handle_line(
            r#"{"jsonrpc":"2.0","id":"anvil-roots-9","error":{"code":-32601,"message":"no"}}"#,
            &reg
        )
        .is_none());
    }

    #[test]
    fn stale_roots_response_does_not_overwrite_newer_roots_and_null_arguments_work() {
        let tmp = tempfile::tempdir().unwrap();
        let initial_ws = tmp.path().join("initial");
        let root_a = tmp.path().join("root_a");
        let root_b = tmp.path().join("root_b");
        std::fs::create_dir_all(&initial_ws).unwrap();
        std::fs::create_dir_all(&root_a).unwrap();
        std::fs::create_dir_all(&root_b).unwrap();
        let reg = ToolRegistry::new(
            InstallLayout::new(tmp.path().join("anvil")),
            initial_ws,
            EnvMode::Sandbox(tmp.path().join("sandbox")),
        );
        let mut state = RootsState::new();
        let a_uri = anvil_lsp::path_to_uri(&root_a).unwrap();
        let b_uri = anvil_lsp::path_to_uri(&root_b).unwrap();
        assert!(try_handle_roots_response(
            &json!({"jsonrpc":"2.0","id":"anvil-roots-2","result":{"roots":[{"uri": b_uri}]}}),
            &reg,
            &mut state
        ));
        assert_eq!(reg.default_workspace(), root_b);
        // Out-of-order older response (seq 1 < 2) must be ignored.
        assert!(try_handle_roots_response(
            &json!({"jsonrpc":"2.0","id":"anvil-roots-1","result":{"roots":[{"uri": a_uri}]}}),
            &reg,
            &mut state
        ));
        assert_eq!(reg.default_workspace(), root_b);

        // Null `arguments` normalizes to `{}`.
        let call = parse_tool_call(json!(7), &json!({"name":"guide_list","arguments":null}), &reg)
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(call.args.is_object());
        assert!(call.read_only);
    }
}
