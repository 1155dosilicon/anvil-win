//! Stateful LSP client managing a single language server child process.

use std::collections::HashMap;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::edit::{apply_workspace_edit, project_roots, EditPolicy, FileChange};
use crate::error::{LspError, Result};
use crate::protocol::{read_message, write_message};
use crate::types::{
    severity_name, symbol_kind_name, CallHierarchyEntry, CallHierarchyItem, DiagnosticItem, ExpandedMacro, HoverInfo,
    LanguageKind, LocationItem, SymbolItem,
};
use crate::uri::{normalize_uri, path_to_uri, uri_to_path};

/// How long a rust-analyzer that never sends `experimental/serverStatus` is
/// considered "starting up" before falling back to `$/progress` tracking.
const STATUS_GRACE: Duration = Duration::from_secs(20);

/// Specification for launching a language server process.
#[derive(Debug, Clone)]
pub struct ServerCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, std::ffi::OsString)>,
}

struct OpenDoc {
    uri: String,
    path: PathBuf,
    version: i64,
    content: String,
    header_gen: u64,
}

struct WatchedManifest {
    path: PathBuf,
    bytes: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Copy, Default)]
struct WorkspaceSyncOutcome {
    any_changed: bool,
    triggered_flycheck: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SyncState {
    Unchanged,
    Opened,
    Changed,
    /// Document was closed and re-opened at `version` (e.g. `clangd` preamble refresh after header edit).
    Reopened(i64),
}

/// Result of [`LspClient::diagnostics`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticsResult {
    pub items: Vec<DiagnosticItem>,
    /// `false` when the wait ended before the server finished analysing (cold start,
    /// slow `cargo check`): the list may be missing entries, so call again.
    pub complete: bool,
}

#[derive(Default)]
struct DiagStore {
    by_uri: HashMap<String, (u64, Option<i64>, Vec<DiagnosticItem>)>,
    /// Raw LSP diagnostics per URI (sent back as `codeAction` context).
    raw_by_uri: HashMap<String, Vec<Value>>,
    seq: u64,
    /// `experimental/serverStatus` (rust-analyzer) was received at least once.
    status_seen: bool,
    /// Last `quiescent` flag from `experimental/serverStatus`.
    quiescent: bool,
    status_message: Option<String>,
    /// Non-flycheck `$/progress` tokens in flight -> title (indexing, loading, ...).
    active_progress: HashMap<String, String>,
    /// Changes applied by server-initiated `workspace/applyEdit` requests.
    applied_changes: Vec<FileChange>,
    /// Last error from a refused/failed server-initiated `workspace/applyEdit`.
    last_apply_edit_error: Option<String>,
    /// Number of `rust-analyzer/flycheck/*` progress runs currently in flight
    /// (`flycheck_tokens.len()`: a repeated `begin` for the same token counts once).
    flycheck_active: usize,
    flycheck_tokens: std::collections::HashSet<String>,
    /// Last flycheck trigger (`didSave`) or `$/progress` event: once nothing has happened for
    /// [`FLYCHECK_IDLE`] and the server is quiescent, waiting longer cannot produce new results.
    flycheck_last_event: Option<Instant>,
    /// Incremented each time a `rust-analyzer/flycheck/*` progress run finishes.
    flycheck_completed: u64,
    /// Highest flycheck generation triggered by a `didSave` across any thread,
    /// so concurrent `diagnostics` calls wait for an in-flight save even before `$/progress begin`.
    flycheck_expected: u64,
    /// Arrival of the last `publishDiagnostics` for any file: rust-analyzer publishes the results of
    /// one check in several rounds, the last ones after the check's `$/progress` `end`.
    last_publish: Option<Instant>,
    /// Non-flycheck `$/progress` runs that began so far (clangd: background index).
    progress_begins: u64,
    /// Set by `reader_loop` on EOF / broken pipe so waiters wake and fail fast.
    disconnected: bool,
}

const MAX_STDERR_TAIL_BYTES: usize = 4096;

/// See `DiagStore::flycheck_last_event`.
const FLYCHECK_IDLE: Duration = Duration::from_secs(2);

/// Silence after a finished flycheck that means every result has been published.
const PUBLISH_QUIET: Duration = Duration::from_millis(300);

struct SharedState {
    pending: Mutex<HashMap<i64, Sender<Result<Value>>>>,
    diagnostics: Mutex<DiagStore>,
    diag_cv: Condvar,
    /// Where server-initiated `workspace/applyEdit` requests may write.
    server_edits: EditPolicy,
    /// Rolling tail of the language server's stderr for crash/startup diagnostics.
    stderr_tail: Mutex<Vec<u8>>,
}

impl SharedState {
    fn disconnected_error(&self) -> LspError {
        let raw = self.stderr_tail.lock().unwrap_or_else(|e| e.into_inner());
        let detail = if raw.is_empty() {
            None
        } else {
            let text = String::from_utf8_lossy(&raw);
            let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
            if lines.is_empty() {
                None
            } else {
                let tail = lines[lines.len().saturating_sub(4)..].join(" | ");
                let clipped: String = tail.chars().take(400).collect();
                Some(clipped)
            }
        };
        LspError::Disconnected { detail }
    }
}

/// Live connection to one language server (`rust-analyzer` or `clangd`).
pub struct LspClient {
    kind: LanguageKind,
    workspace_root: PathBuf,
    /// Messages for the server, written by a dedicated thread (see [`writer_loop`]).
    outbox: mpsc::Sender<Value>,
    child: Mutex<Child>,
    /// Windows Job Object containing the server and any children it starts (`cargo`/`rustc`).
    job: Option<anvil_env::process::ChildJob>,
    next_id: AtomicI64,
    shared: Arc<SharedState>,
    open_docs: Mutex<HashMap<String, OpenDoc>>,
    /// Tracked workspace manifest files (`Cargo.toml`) keyed by normalized path.
    watched_manifests: Mutex<HashMap<String, WatchedManifest>>,
    /// Tracked C/C++ header metadata (`(modified, len)`) keyed by normalized path for `clangd` preamble invalidation.
    watched_headers: Mutex<HashMap<String, (Option<std::time::SystemTime>, u64)>>,
    /// Monotonic generation incremented whenever a C/C++ header or sibling doc changes on disk.
    cpp_header_gen: AtomicU64,
    /// Serializes `Cargo.toml` change notifications + `rust-analyzer/reloadWorkspace` across concurrent calls.
    manifest_sync_lock: Mutex<()>,
    uses_flycheck: bool,
    /// True when the server is real `clangd` (needs a `didChange` nudge to revalidate preambles after header edits).
    is_clangd: bool,
    /// rust-analyzer: readiness comes from `experimental/serverStatus`.
    expects_status: Arc<AtomicBool>,
    started: Instant,
    last_used: Mutex<Instant>,
    /// When the first document was opened (clangd starts indexing after it).
    first_open: Mutex<Option<Instant>>,
    shut_down: AtomicBool,
    _reader: Option<JoinHandle<()>>,
    _stderr: Option<JoinHandle<()>>,
}

/// Use a stable directory outside `workspace_root` as the child's CWD so Windows
/// does not hold an open directory handle on `workspace_root` while the language
/// server is alive (both `clangd` and `rust-analyzer` use `rootUri`/`workspaceFolders`).
fn spawn_cwd(workspace_root: &Path) -> PathBuf {
    let tmp = std::env::temp_dir();
    if tmp.is_dir() {
        tmp
    } else {
        workspace_root.to_path_buf()
    }
}

impl LspClient {
    /// Start `server_cmd` for `workspace_root` and complete the LSP `initialize` handshake.
    pub fn start(
        kind: LanguageKind,
        workspace_root: PathBuf,
        server_cmd: &ServerCommand,
        init_timeout: Duration,
    ) -> Result<Self> {
        let mut cmd = Command::new(&server_cmd.program);
        cmd.args(&server_cmd.args)
            .current_dir(spawn_cwd(&workspace_root))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in &server_cmd.env {
            cmd.env(k, v);
        }

        let mut child = cmd.spawn().map_err(|source| LspError::Spawn {
            server: server_cmd.program.display().to_string(),
            source,
        })?;
        let job = anvil_env::process::ChildJob::for_child(&child);

        let stdin = child.stdin.take().ok_or(LspError::Disconnected { detail: None })?;
        let stdout = child.stdout.take().ok_or(LspError::Disconnected { detail: None })?;
        let stderr = child.stderr.take();

        let shared = Arc::new(SharedState {
            pending: Mutex::new(HashMap::new()),
            diagnostics: Mutex::new(DiagStore::default()),
            diag_cv: Condvar::new(),
            server_edits: EditPolicy::server_initiated(project_roots(&workspace_root)),
            stderr_tail: Mutex::new(Vec::new()),
        });

        let (outbox, outbox_rx) = mpsc::channel::<Value>();
        let writer_shared = Arc::clone(&shared);
        thread::spawn(move || writer_loop(stdin, outbox_rx, writer_shared));
        let reader_shared = Arc::clone(&shared);
        let reader_outbox = outbox.clone();
        let reader = thread::spawn(move || {
            reader_loop(stdout, reader_shared, reader_outbox);
        });
        let expects_status = Arc::new(AtomicBool::new(false));

        let stderr_shared = Arc::clone(&shared);
        let stderr_handle = stderr.map(|mut err| {
            thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while let Ok(n) = err.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    let mut tail = stderr_shared.stderr_tail.lock().unwrap_or_else(|e| e.into_inner());
                    tail.extend_from_slice(&buf[..n]);
                    if tail.len() > MAX_STDERR_TAIL_BYTES {
                        let excess = tail.len() - MAX_STDERR_TAIL_BYTES;
                        tail.drain(..excess);
                    }
                }
            })
        });

        let mut watched_manifests: HashMap<String, WatchedManifest> = HashMap::new();
        let mut watched_headers: HashMap<String, (Option<std::time::SystemTime>, u64)> = HashMap::new();
        if kind == LanguageKind::Rust {
            seed_cargo_manifests(&workspace_root, &mut watched_manifests);
        } else if kind == LanguageKind::Cpp {
            watched_headers = scan_cpp_headers(&workspace_root);
        }

        let mut client = Self {
            kind,
            workspace_root: workspace_root.clone(),
            outbox,
            child: Mutex::new(child),
            job,
            next_id: AtomicI64::new(1),
            shared,
            open_docs: Mutex::new(HashMap::new()),
            watched_manifests: Mutex::new(watched_manifests),
            watched_headers: Mutex::new(watched_headers),
            cpp_header_gen: AtomicU64::new(0),
            manifest_sync_lock: Mutex::new(()),
            uses_flycheck: false,
            is_clangd: false,
            expects_status,
            started: Instant::now(),
            last_used: Mutex::new(Instant::now()),
            first_open: Mutex::new(None),
            shut_down: AtomicBool::new(false),
            _reader: Some(reader),
            _stderr: stderr_handle,
        };

        let root_uri = path_to_uri(&workspace_root)?;
        let init_params = json!({
            "processId": std::process::id(),
            "rootUri": root_uri,
            "workspaceFolders": [{
                "uri": root_uri,
                "name": workspace_root
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "workspace".into()),
            }],
            "capabilities": {
                "window": {
                    "workDoneProgress": true
                },
                "textDocument": {
                    "hover": { "contentFormat": ["markdown", "plaintext"] },
                    "definition": { "linkSupport": true },
                    "typeDefinition": { "linkSupport": true },
                    "implementation": { "linkSupport": true },
                    "callHierarchy": {},
                    "references": {},
                    "documentSymbol": { "hierarchicalDocumentSymbolSupport": true },
                    // `codeActionsInline`: clangd attaches its quick fixes to each diagnostic.
                    "publishDiagnostics": { "relatedInformation": true, "codeActionsInline": true },
                    "synchronization": { "didSave": true },
                    "rename": { "prepareSupport": false },
                    "codeAction": {
                        "isPreferredSupport": true,
                        "codeActionLiteralSupport": {
                            "codeActionKind": {
                                "valueSet": ["", "quickfix", "refactor", "refactor.extract", "refactor.inline",
                                             "refactor.rewrite", "source", "source.organizeImports"]
                            }
                        }
                    }
                },
                "workspace": {
                    "symbol": {},
                    "workspaceFolders": true,
                    "applyEdit": true,
                    "workspaceEdit": {
                        "documentChanges": true,
                        "resourceOperations": ["create", "rename", "delete"]
                    },
                    "executeCommand": {}
                },
                // rust-analyzer: report readiness via `experimental/serverStatus`.
                "experimental": { "serverStatusNotification": true }
            },
            "clientInfo": {
                "name": "anvil",
                "version": anvil_core::ANVIL_VERSION
            }
        });

        let init_result = client.request("initialize", init_params, init_timeout)?;
        let server_name = init_result
            .pointer("/serverInfo/name")
            .and_then(Value::as_str)
            .unwrap_or("");
        client.uses_flycheck = kind == LanguageKind::Rust && server_name.eq_ignore_ascii_case("rust-analyzer");
        client.is_clangd = kind == LanguageKind::Cpp && server_name.to_ascii_lowercase().contains("clangd");
        client.expects_status.store(client.uses_flycheck, Ordering::Relaxed);

        client.notify("initialized", json!({}))?;
        Ok(client)
    }

    /// Why the server cannot give complete answers yet (`None` = ready).
    ///
    /// rust-analyzer reports readiness explicitly (`experimental/serverStatus`
    /// `quiescent`); for other servers any in-flight `$/progress` (clangd background
    /// indexing) counts as busy.
    pub fn busy(&self) -> Option<String> {
        let store = self.shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
        self.busy_locked(&store)
    }

    fn busy_locked(&self, store: &DiagStore) -> Option<String> {
        if store.disconnected {
            return None;
        }
        let server = self.kind.server_tool();
        if self.expects_status.load(Ordering::Relaxed) {
            if store.status_seen {
                if !store.quiescent {
                    let detail = store
                        .status_message
                        .as_deref()
                        .filter(|m| !m.trim().is_empty())
                        .map(|m| format!(": {}", m.trim()))
                        .unwrap_or_default();
                    return Some(format!("{server} is still loading/indexing the workspace{detail}"));
                }
                return None;
            }
            // Servers that never send a status fall back to progress tracking after a grace period.
            if self.started.elapsed() < STATUS_GRACE {
                return Some(format!("{server} is starting up"));
            }
        }
        if store.active_progress.is_empty() {
            return None;
        }
        let mut titles: Vec<&str> = store.active_progress.values().map(String::as_str).collect();
        titles.sort_unstable();
        titles.dedup();
        Some(format!("{server} is still working ({})", titles.join(", ")))
    }

    /// clangd loads `compile_commands.json` and starts its background index only after
    /// the first `didOpen`, and announces it a moment later: `true` while that start may
    /// still be pending (no `$/progress` yet, nothing opened or opened less than `grace`
    /// ago). Until then cross-file answers (rename, references) cover open files only,
    /// although [`Self::busy`] reports nothing.
    pub fn index_start_pending(&self, grace: Duration) -> bool {
        if self.kind != LanguageKind::Cpp {
            return false;
        }
        let began = self
            .shared
            .diagnostics
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .progress_begins
            > 0;
        if began {
            return false;
        }
        self.first_open
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_none_or(|t| t.elapsed() < grace)
    }

    /// Directories edits for this server may touch (see [`crate::edit::project_roots`]).
    pub fn edit_roots(&self) -> Vec<PathBuf> {
        project_roots(&self.workspace_root)
    }

    /// Wait up to `budget` for [`Self::busy`] to clear; returns `true` when ready.
    pub fn wait_ready(&self, budget: Duration) -> bool {
        self.wait_ready_with_cancel(budget, None).unwrap_or(false)
    }

    /// Cancellable variant of [`Self::wait_ready`].
    pub fn wait_ready_with_cancel(&self, budget: Duration, cancel: Option<&AtomicBool>) -> Result<bool> {
        let deadline = Instant::now() + budget;
        let mut store = self.shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if is_cancelled(cancel) {
                return Err(LspError::Cancelled);
            }
            if store.disconnected {
                return Ok(false);
            }
            if self.busy_locked(&store).is_none() {
                return Ok(true);
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(false);
            }
            // Re-check periodically for cancellation and status grace period expiry.
            let wait = (deadline - now).min(Duration::from_millis(100));
            let (guard, _) = self
                .shared
                .diag_cv
                .wait_timeout(store, wait)
                .unwrap_or_else(|e| e.into_inner());
            store = guard;
        }
    }

    pub fn kind(&self) -> LanguageKind {
        self.kind
    }

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    pub fn last_used(&self) -> Instant {
        *self.last_used.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The server process runs and its output is still being read. A reader that hit a
    /// framing error or EOF means no reply can arrive any more: the pool must restart the
    /// server instead of letting every request wait out its timeout.
    pub fn is_alive(&self) -> bool {
        if self
            .shared
            .diagnostics
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .disconnected
        {
            return false;
        }
        let mut child = self.child.lock().unwrap_or_else(|e| e.into_inner());
        matches!(child.try_wait(), Ok(None))
    }

    pub(crate) fn touch(&self) {
        if let Ok(mut ts) = self.last_used.lock() {
            *ts = Instant::now();
        }
    }

    /// Number of documents currently open on the server.
    pub fn open_document_count(&self) -> usize {
        self.open_docs.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Ensure `file` is open and up to date with its on-disk content (and resync any
    /// previously opened documents or tracked manifests edited outside LSP). Returns `(uri, changed)`.
    pub fn sync_document(&self, file: &Path) -> Result<(String, bool)> {
        self.sync_document_with_cancel(file, None)
    }

    pub fn sync_document_with_cancel(&self, file: &Path, cancel: Option<&AtomicBool>) -> Result<(String, bool)> {
        let (uri, state, ws) = self.sync_document_state_with_cancel(file, cancel)?;
        Ok((uri, state != SyncState::Unchanged || ws.any_changed))
    }

    /// Re-sync all previously opened documents (closing any deleted on disk) and tracked
    /// workspace manifests (`Cargo.toml`) without opening a new file.
    pub fn sync_open_documents_with_cancel(&self, cancel: Option<&AtomicBool>) -> Result<bool> {
        self.touch();
        let manifests = self.sync_workspace_manifests(None, cancel)?;
        let others = self.sync_other_open_docs(None)?;
        Ok(manifests.any_changed || others.any_changed)
    }

    fn note_flycheck_triggered(&self) {
        if self.uses_flycheck {
            let mut store = self.shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
            // If a flycheck is already in flight, rust-analyzer cancels it (`end`, +1) before
            // running the new one (`end`, +1), so wait past all active runs plus the new one.
            let next = store.flycheck_completed + (store.flycheck_active as u64) + 1;
            if store.flycheck_expected < next {
                store.flycheck_expected = next;
            }
            store.flycheck_last_event = Some(Instant::now());
        }
    }

    fn sync_workspace_manifests(
        &self,
        focus_file: Option<&Path>,
        cancel: Option<&AtomicBool>,
    ) -> Result<WorkspaceSyncOutcome> {
        if self.kind != LanguageKind::Rust {
            return Ok(WorkspaceSyncOutcome::default());
        }
        // Hold `manifest_sync_lock` across `reloadWorkspace` so concurrent read-only LSP calls
        // wait for a triggered reload instead of racing against a half-reloaded workspace.
        let _sync_guard = self.manifest_sync_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut events: Vec<Value> = Vec::new();
        let mut cargo_toml_changed = false;
        let ws_key = norm_path_key(&self.workspace_root);
        {
            let mut manifests = self.watched_manifests.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(f) = focus_file {
                for anc in f.ancestors().skip(1) {
                    let candidate = anc.join("Cargo.toml");
                    let cand_key = norm_path_key(&candidate);
                    if candidate.is_file() && !manifests.contains_key(&cand_key) {
                        manifests.insert(
                            cand_key,
                            WatchedManifest {
                                path: candidate.clone(),
                                bytes: std::fs::read(&candidate).ok(),
                            },
                        );
                    }
                    if norm_path_key(anc) == ws_key {
                        break;
                    }
                }
            }
            for entry in manifests.values_mut() {
                let current = std::fs::read(&entry.path).ok();
                if current != entry.bytes {
                    let change_type = match (entry.bytes.is_some(), current.is_some()) {
                        (false, true) => 1,
                        (true, true) => 2,
                        (true, false) => 3,
                        (false, false) => continue,
                    };
                    entry.bytes = current;
                    if entry
                        .path
                        .file_name()
                        .is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case("Cargo.toml"))
                    {
                        cargo_toml_changed = true;
                    }
                    if let Ok(uri) = path_to_uri(&entry.path) {
                        events.push(json!({ "uri": uri, "type": change_type }));
                    }
                }
            }
        }
        if events.is_empty() {
            return Ok(WorkspaceSyncOutcome::default());
        }
        self.notify("workspace/didChangeWatchedFiles", json!({ "changes": events }))?;
        if cargo_toml_changed && self.uses_flycheck {
            match self.request_with_cancel(
                "rust-analyzer/reloadWorkspace",
                Value::Null,
                Duration::from_secs(10),
                cancel,
            ) {
                Ok(_) => {}
                Err(LspError::Cancelled) => return Err(LspError::Cancelled),
                Err(_) => {}
            }
        }
        Ok(WorkspaceSyncOutcome {
            any_changed: true,
            triggered_flycheck: false,
        })
    }

    fn sync_other_open_docs(&self, skip_key: Option<&str>) -> Result<WorkspaceSyncOutcome> {
        let mut closed_keys: Vec<String> = Vec::new();
        let mut watched_events: Vec<Value> = Vec::new();
        let mut outcome = WorkspaceSyncOutcome::default();
        {
            let mut docs = self.open_docs.lock().unwrap_or_else(|e| e.into_inner());
            for (key, doc) in docs.iter_mut() {
                if skip_key == Some(key.as_str()) {
                    continue;
                }
                if !doc.path.is_file() {
                    self.notify("textDocument/didClose", json!({ "textDocument": { "uri": doc.uri } }))?;
                    watched_events.push(json!({ "uri": doc.uri, "type": 3 }));
                    closed_keys.push(key.clone());
                    outcome.any_changed = true;
                    continue;
                }
                let Ok(bytes) = std::fs::read(&doc.path) else {
                    continue;
                };
                let raw_text =
                    String::from_utf8(bytes).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
                let content = without_bom(raw_text);
                if doc.content != content {
                    doc.version += 1;
                    doc.content = content.clone();
                    let version = doc.version;
                    self.notify(
                        "textDocument/didChange",
                        json!({
                            "textDocument": { "uri": doc.uri, "version": version },
                            "contentChanges": [{ "text": content }],
                        }),
                    )?;
                    if self.uses_flycheck {
                        self.notify("textDocument/didSave", json!({ "textDocument": { "uri": doc.uri } }))?;
                        outcome.triggered_flycheck = true;
                    } else {
                        watched_events.push(json!({ "uri": doc.uri, "type": 2 }));
                    }
                    outcome.any_changed = true;
                }
            }
            for key in &closed_keys {
                docs.remove(key);
            }
        }
        if outcome.triggered_flycheck {
            self.note_flycheck_triggered();
        }
        if !closed_keys.is_empty() {
            let mut store = self.shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
            for key in &closed_keys {
                store.by_uri.remove(key);
                store.raw_by_uri.remove(key);
            }
        }
        if !watched_events.is_empty() {
            self.notify("workspace/didChangeWatchedFiles", json!({ "changes": watched_events }))?;
        }
        if self.is_clangd && outcome.any_changed {
            self.cpp_header_gen.fetch_add(1, Ordering::Relaxed);
        }
        Ok(outcome)
    }

    fn sync_cpp_headers(&self) -> bool {
        if !self.is_clangd {
            return false;
        }
        let current = scan_cpp_headers(&self.workspace_root);
        let mut prev = self.watched_headers.lock().unwrap_or_else(|e| e.into_inner());
        if *prev != current {
            *prev = current;
            self.cpp_header_gen.fetch_add(1, Ordering::Relaxed);
            true
        } else {
            false
        }
    }

    fn sync_document_state_with_cancel(
        &self,
        file: &Path,
        cancel: Option<&AtomicBool>,
    ) -> Result<(String, SyncState, WorkspaceSyncOutcome)> {
        self.touch();
        let manifests = self.sync_workspace_manifests(Some(file), cancel)?;
        let headers_changed = self.sync_cpp_headers();
        let uri = path_to_uri(file)?;
        let doc_key = normalize_uri(&uri);
        let others = self.sync_other_open_docs(Some(&doc_key))?;
        let current_header_gen = self.cpp_header_gen.load(Ordering::Relaxed);
        let ws = WorkspaceSyncOutcome {
            any_changed: manifests.any_changed || others.any_changed || headers_changed,
            triggered_flycheck: manifests.triggered_flycheck || others.triggered_flycheck,
        };
        // Tolerate legacy non-UTF-8 bytes (e.g. Latin-1 comments in C/C++ files).
        let bytes = std::fs::read(file)?;
        let raw_text = String::from_utf8(bytes).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
        let content = without_bom(raw_text);
        // Hold `open_docs` across `notify` so concurrent calls never send `didChange` before `didOpen`.
        // `reader_loop` never touches `open_docs`, and `send_raw` only queues onto `outbox`.
        let mut docs = self.open_docs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(doc) = docs.get_mut(&doc_key) {
            let doc_uri = doc.uri.clone();
            if doc.content == content {
                if self.is_clangd && doc.header_gen < current_header_gen {
                    doc.version += 1;
                    doc.header_gen = current_header_gen;
                    let version = doc.version;
                    let language_id = self.kind.lsp_language_id(&doc.path);
                    self.notify("textDocument/didClose", json!({ "textDocument": { "uri": doc_uri } }))?;
                    self.notify(
                        "textDocument/didOpen",
                        json!({
                            "textDocument": {
                                "uri": doc_uri,
                                "languageId": language_id,
                                "version": version,
                                "text": content,
                            }
                        }),
                    )?;
                    return Ok((doc_uri, SyncState::Reopened(version), ws));
                }
                return Ok((doc_uri, SyncState::Unchanged, ws));
            }
            doc.version += 1;
            doc.content = content.clone();
            doc.header_gen = current_header_gen;
            let version = doc.version;
            self.notify(
                "textDocument/didChange",
                json!({
                    "textDocument": { "uri": doc_uri, "version": version },
                    "contentChanges": [{ "text": content }],
                }),
            )?;
            if self.uses_flycheck {
                self.notify("textDocument/didSave", json!({ "textDocument": { "uri": doc_uri } }))?;
                drop(docs);
                self.note_flycheck_triggered();
            }
            return Ok((doc_uri, SyncState::Changed, ws));
        }

        let language_id = self.kind.lsp_language_id(file);
        {
            let mut first = self.first_open.lock().unwrap_or_else(|e| e.into_inner());
            first.get_or_insert_with(Instant::now);
        }
        docs.insert(
            doc_key,
            OpenDoc {
                uri: uri.clone(),
                path: file.to_path_buf(),
                version: 1,
                content: content.clone(),
                header_gen: current_header_gen,
            },
        );
        self.notify(
            "textDocument/didOpen",
            json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": language_id,
                    "version": 1,
                    "text": content,
                }
            }),
        )?;
        Ok((uri, SyncState::Opened, ws))
    }

    /// Fetch diagnostics for `file`, waiting for `publishDiagnostics` (and `rust-analyzer` flycheck when active).
    pub fn diagnostics(&self, file: &Path, wait: Duration) -> Result<DiagnosticsResult> {
        self.diagnostics_with_cancel(file, wait, None)
    }

    /// Cancellable variant of [`Self::diagnostics`].
    pub fn diagnostics_with_cancel(
        &self,
        file: &Path,
        wait: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<DiagnosticsResult> {
        if is_cancelled(cancel) {
            return Err(LspError::Cancelled);
        }
        let items_of = |store: &DiagStore, key: &str| -> Vec<DiagnosticItem> {
            store
                .by_uri
                .get(key)
                .map(|(_, _, items)| items.clone())
                .unwrap_or_default()
        };
        let key = normalize_uri(&path_to_uri(file)?);
        let (prev_seq, prev_flycheck) = {
            let store = self.shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
            (
                store.by_uri.get(&key).map(|(s, _, _)| *s).unwrap_or(0),
                store.flycheck_completed,
            )
        };
        let (uri, state, ws) = self.sync_document_state_with_cancel(file, cancel)?;
        // rust-analyzer runs no `cargo check` for a file outside every Cargo package, so
        // waiting for one would always use the whole budget.
        let flycheck = self.uses_flycheck && in_cargo_package(file);

        // When rust-analyzer has already finished its initial workspace flycheck and we open
        // a newly-touched file (or another open doc/manifest changed without firing didSave),
        // emit `didSave` so checkOnSave triggers a fresh cargo check.
        if flycheck
            && ((state == SyncState::Opened && prev_flycheck > 0)
                || (state == SyncState::Unchanged && ws.any_changed && !ws.triggered_flycheck))
        {
            self.notify("textDocument/didSave", json!({ "textDocument": { "uri": uri } }))?;
            self.note_flycheck_triggered();
        }

        let reopened_version = match state {
            SyncState::Reopened(v) => Some(v),
            _ => None,
        };
        // Version the server currently has for this document. An earlier request (hover,
        // references, ...) may already have sent `didChange` or `didClose` + `didOpen`, so a
        // stored publish can predate it even when this sync reports `Unchanged`.
        let current_version = {
            let docs = self.open_docs.lock().unwrap_or_else(|e| e.into_inner());
            docs.get(&key).map(|d| d.version)
        };

        let expected_flycheck = {
            let store = self.shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
            store.flycheck_expected
        };
        let needs_fresh = state != SyncState::Unchanged || ws.any_changed || expected_flycheck > prev_flycheck;
        let target_flycheck = expected_flycheck.max(if needs_fresh {
            prev_flycheck + 1
        } else {
            prev_flycheck.max(1)
        });

        // Wait up to `wait` for fresh diagnostics (and flycheck completion on rust-analyzer).
        let deadline = Instant::now() + wait;
        let mut store = self.shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if is_cancelled(cancel) {
                return Err(LspError::Cancelled);
            }
            if store.disconnected {
                drop(store);
                return Err(self.shared.disconnected_error());
            }
            let server_ready = self.busy_locked(&store).is_none();
            if flycheck {
                // rust-analyzer coalesces and cancels runs, so the predicted count of `end`
                // events can overshoot: when no flycheck runs, the server is quiescent and
                // nothing happened for a while, the diagnostics are as fresh as they will get.
                let idle = server_ready
                    && store.flycheck_active == 0
                    && store.flycheck_last_event.is_some_and(|t| t.elapsed() >= FLYCHECK_IDLE)
                    && store.flycheck_completed > 0;
                if idle && store.flycheck_completed < target_flycheck {
                    return Ok(DiagnosticsResult {
                        items: items_of(&store, &key),
                        complete: true,
                    });
                }
                if server_ready && store.flycheck_completed >= target_flycheck && store.flycheck_active == 0 {
                    // A publish for this run does not mean it was the last one: wait for a quiet
                    // period since the latest publish or progress event of any file.
                    let last = store.last_publish.max(store.flycheck_last_event);
                    let quiet_at = last.map_or_else(Instant::now, |t| t + PUBLISH_QUIET);
                    let now = Instant::now();
                    if now >= quiet_at {
                        return Ok(DiagnosticsResult {
                            items: items_of(&store, &key),
                            complete: true,
                        });
                    }
                    if now < deadline {
                        let wait_for = quiet_at.min(deadline).saturating_duration_since(now);
                        let (guard, _) = self
                            .shared
                            .diag_cv
                            .wait_timeout(store, wait_for)
                            .unwrap_or_else(|e| e.into_inner());
                        store = guard;
                        continue;
                    }
                }
            } else if let Some((seq, pub_ver, items)) = store.by_uri.get(&key) {
                let fresh = match reopened_version {
                    // When we did `didClose` + `didOpen(version=v)`, ignore the intermediate
                    // unversioned/empty `publishDiagnostics` emitted by `didClose` itself.
                    Some(v) => *seq > prev_seq && (*pub_ver == Some(v) || (!self.is_clangd && pub_ver.is_none())),
                    None => {
                        // A versioned publish for an older version is stale. clangd always
                        // versions its publishes; its unversioned one is the empty list it sends
                        // on `didClose`, so it is never fresh.
                        let version_ok = match (*pub_ver, current_version) {
                            (Some(p), Some(cur)) => p >= cur,
                            (None, Some(_)) => !self.is_clangd,
                            (_, None) => true,
                        };
                        version_ok && (!needs_fresh || *seq > prev_seq)
                    }
                };
                if fresh && server_ready {
                    return Ok(DiagnosticsResult {
                        items: items.clone(),
                        complete: true,
                    });
                }
            }
            let now = Instant::now();
            if now >= deadline {
                // Timed out before the server finished: whatever we have may be partial.
                return Ok(DiagnosticsResult {
                    items: items_of(&store, &key),
                    complete: false,
                });
            }
            let step = (deadline - now).min(Duration::from_millis(100));
            let (guard, _) = self
                .shared
                .diag_cv
                .wait_timeout(store, step)
                .unwrap_or_else(|e| e.into_inner());
            store = guard;
        }
    }

    /// Hover information at 1-based `(line, col)`.
    pub fn hover(&self, file: &Path, line: u32, col: u32, timeout: Duration) -> Result<Option<HoverInfo>> {
        self.hover_with_cancel(file, line, col, timeout, None)
    }

    pub fn hover_with_cancel(
        &self,
        file: &Path,
        line: u32,
        col: u32,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Option<HoverInfo>> {
        let (uri, _) = self.sync_document_with_cancel(file, cancel)?;
        let val = self.request_with_cancel(
            "textDocument/hover",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line.saturating_sub(1), "character": col.saturating_sub(1) }
            }),
            timeout,
            cancel,
        )?;
        if val.is_null() {
            return Ok(None);
        }
        let contents = extract_hover_contents(val.get("contents"));
        if contents.is_empty() {
            return Ok(None);
        }
        let range = val.get("range");
        let start_line = range
            .and_then(|r| r.pointer("/start/line"))
            .and_then(Value::as_u64)
            .map(lsp_u32_to_1based);
        let start_col = range
            .and_then(|r| r.pointer("/start/character"))
            .and_then(Value::as_u64)
            .map(lsp_u32_to_1based);
        Ok(Some(HoverInfo {
            contents,
            line: start_line,
            col: start_col,
        }))
    }

    /// Expand the Rust macro at 1-based `(line, col)` via `rust-analyzer/expandMacro`.
    pub fn expand_macro(&self, file: &Path, line: u32, col: u32, timeout: Duration) -> Result<Option<ExpandedMacro>> {
        self.expand_macro_with_cancel(file, line, col, timeout, None)
    }

    pub fn expand_macro_with_cancel(
        &self,
        file: &Path,
        line: u32,
        col: u32,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Option<ExpandedMacro>> {
        if self.kind != LanguageKind::Rust {
            return Err(LspError::Invalid(
                "macro expansion (`rust-analyzer/expandMacro`) is only supported for Rust files".into(),
            ));
        }
        let (uri, _) = self.sync_document_with_cancel(file, cancel)?;
        let val = self.request_with_cancel(
            "rust-analyzer/expandMacro",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line.saturating_sub(1), "character": col.saturating_sub(1) }
            }),
            timeout,
            cancel,
        )?;
        if val.is_null() {
            return Ok(None);
        }
        let name = val.get("name").and_then(Value::as_str).unwrap_or("").to_string();
        let expansion = val.get("expansion").and_then(Value::as_str).unwrap_or("").to_string();
        if name.is_empty() && expansion.is_empty() {
            return Ok(None);
        }
        Ok(Some(ExpandedMacro { name, expansion }))
    }

    /// Go-to-definition at 1-based `(line, col)`.
    pub fn definition(&self, file: &Path, line: u32, col: u32, timeout: Duration) -> Result<Vec<LocationItem>> {
        self.definition_with_cancel(file, line, col, timeout, None)
    }

    pub fn definition_with_cancel(
        &self,
        file: &Path,
        line: u32,
        col: u32,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<LocationItem>> {
        let (uri, _) = self.sync_document_with_cancel(file, cancel)?;
        let val = self.request_with_cancel(
            "textDocument/definition",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line.saturating_sub(1), "character": col.saturating_sub(1) }
            }),
            timeout,
            cancel,
        )?;
        Ok(parse_locations(&val))
    }

    /// Go-to-implementation at 1-based `(line, col)`.
    pub fn implementation(&self, file: &Path, line: u32, col: u32, timeout: Duration) -> Result<Vec<LocationItem>> {
        self.implementation_with_cancel(file, line, col, timeout, None)
    }

    pub fn implementation_with_cancel(
        &self,
        file: &Path,
        line: u32,
        col: u32,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<LocationItem>> {
        let (uri, _) = self.sync_document_with_cancel(file, cancel)?;
        let val = self.request_with_cancel(
            "textDocument/implementation",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line.saturating_sub(1), "character": col.saturating_sub(1) }
            }),
            timeout,
            cancel,
        )?;
        Ok(parse_locations(&val))
    }

    /// Go-to-type-definition at 1-based `(line, col)`.
    pub fn type_definition(&self, file: &Path, line: u32, col: u32, timeout: Duration) -> Result<Vec<LocationItem>> {
        self.type_definition_with_cancel(file, line, col, timeout, None)
    }

    pub fn type_definition_with_cancel(
        &self,
        file: &Path,
        line: u32,
        col: u32,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<LocationItem>> {
        let (uri, _) = self.sync_document_with_cancel(file, cancel)?;
        let val = self.request_with_cancel(
            "textDocument/typeDefinition",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line.saturating_sub(1), "character": col.saturating_sub(1) }
            }),
            timeout,
            cancel,
        )?;
        Ok(parse_locations(&val))
    }

    /// Prepare call hierarchy items at 1-based `(line, col)`.
    pub fn prepare_call_hierarchy_with_cancel(
        &self,
        file: &Path,
        line: u32,
        col: u32,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<Value>> {
        let (uri, _) = self.sync_document_with_cancel(file, cancel)?;
        let val = self.request_with_cancel(
            "textDocument/prepareCallHierarchy",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line.saturating_sub(1), "character": col.saturating_sub(1) }
            }),
            timeout,
            cancel,
        )?;
        Ok(val.as_array().cloned().unwrap_or_default())
    }

    /// Incoming calls for a prepared LSP `CallHierarchyItem`.
    pub fn incoming_calls_with_cancel(
        &self,
        raw_item: &Value,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<CallHierarchyEntry>> {
        let val = self.request_with_cancel(
            "callHierarchy/incomingCalls",
            json!({ "item": raw_item }),
            timeout,
            cancel,
        )?;
        Ok(parse_call_hierarchy_entries(&val, "from", None))
    }

    /// Outgoing calls for a prepared LSP `CallHierarchyItem`.
    pub fn outgoing_calls_with_cancel(
        &self,
        raw_item: &Value,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<CallHierarchyEntry>> {
        let caller_file = raw_item.get("uri").and_then(Value::as_str).and_then(uri_to_path);
        let val = self.request_with_cancel(
            "callHierarchy/outgoingCalls",
            json!({ "item": raw_item }),
            timeout,
            cancel,
        )?;
        Ok(parse_call_hierarchy_entries(&val, "to", caller_file.as_deref()))
    }

    /// Find references at 1-based `(line, col)`.
    pub fn references(
        &self,
        file: &Path,
        line: u32,
        col: u32,
        include_declaration: bool,
        timeout: Duration,
    ) -> Result<Vec<LocationItem>> {
        self.references_with_cancel(file, line, col, include_declaration, timeout, None)
    }

    pub fn references_with_cancel(
        &self,
        file: &Path,
        line: u32,
        col: u32,
        include_declaration: bool,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<LocationItem>> {
        let (uri, _) = self.sync_document_with_cancel(file, cancel)?;
        let val = self.request_with_cancel(
            "textDocument/references",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line.saturating_sub(1), "character": col.saturating_sub(1) },
                "context": { "includeDeclaration": include_declaration }
            }),
            timeout,
            cancel,
        )?;
        Ok(parse_locations(&val))
    }

    /// List symbols in a single document.
    pub fn document_symbols(&self, file: &Path, timeout: Duration) -> Result<Vec<SymbolItem>> {
        self.document_symbols_with_cancel(file, timeout, None)
    }

    pub fn document_symbols_with_cancel(
        &self,
        file: &Path,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<SymbolItem>> {
        let (uri, _) = self.sync_document_with_cancel(file, cancel)?;
        let val = self.request_with_cancel(
            "textDocument/documentSymbol",
            json!({ "textDocument": { "uri": uri } }),
            timeout,
            cancel,
        )?;
        let mut out = Vec::new();
        if let Some(arr) = val.as_array() {
            for item in arr {
                collect_doc_symbol(item, file, None, &mut out);
            }
        }
        Ok(out)
    }

    /// Search symbols across the workspace.
    pub fn workspace_symbols(&self, query: &str, timeout: Duration) -> Result<Vec<SymbolItem>> {
        self.workspace_symbols_with_cancel(query, timeout, None)
    }

    pub fn workspace_symbols_with_cancel(
        &self,
        query: &str,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<SymbolItem>> {
        let _ = self.sync_open_documents_with_cancel(cancel)?;
        let val = self.request_with_cancel("workspace/symbol", json!({ "query": query }), timeout, cancel)?;
        let mut out = Vec::new();
        if let Some(arr) = val.as_array() {
            for item in arr {
                if let Some(sym) = parse_symbol_information(item) {
                    out.push(sym);
                }
            }
        }
        Ok(out)
    }

    /// `textDocument/rename` at 1-based `(line, col)`; returns the raw `WorkspaceEdit` (or `null`).
    pub fn rename(&self, file: &Path, line: u32, col: u32, new_name: &str, timeout: Duration) -> Result<Value> {
        self.rename_with_cancel(file, line, col, new_name, timeout, None)
    }

    pub fn rename_with_cancel(
        &self,
        file: &Path,
        line: u32,
        col: u32,
        new_name: &str,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Value> {
        let (uri, _) = self.sync_document_with_cancel(file, cancel)?;
        self.request_with_cancel(
            "textDocument/rename",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line.saturating_sub(1), "character": col.saturating_sub(1) },
                "newName": new_name
            }),
            timeout,
            cancel,
        )
    }

    /// `textDocument/codeAction` for a 1-based range (inclusive start, exclusive end),
    /// with the server's own diagnostics on those lines as context.
    pub fn code_actions(
        &self,
        file: &Path,
        (line, col): (u32, u32),
        (end_line, end_col): (u32, u32),
        timeout: Duration,
    ) -> Result<Vec<Value>> {
        self.code_actions_with_cancel(file, (line, col), (end_line, end_col), timeout, None)
    }

    pub fn code_actions_with_cancel(
        &self,
        file: &Path,
        (line, col): (u32, u32),
        (end_line, end_col): (u32, u32),
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<Value>> {
        let (uri, _) = self.sync_document_with_cancel(file, cancel)?;
        let (l0, l1) = (line.saturating_sub(1), end_line.saturating_sub(1));
        let context_diags: Vec<Value> = {
            let store = self.shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
            store
                .raw_by_uri
                .get(&normalize_uri(&uri))
                .map(|all| {
                    all.iter()
                        .filter(|d| {
                            let s = d.pointer("/range/start/line").and_then(Value::as_u64).unwrap_or(0) as u32;
                            let e = d.pointer("/range/end/line").and_then(Value::as_u64).unwrap_or(0) as u32;
                            s <= l1 && e >= l0
                        })
                        .cloned()
                        .collect()
                })
                .unwrap_or_default()
        };
        let val = self.request_with_cancel(
            "textDocument/codeAction",
            json!({
                "textDocument": { "uri": uri },
                "range": {
                    "start": { "line": l0, "character": col.saturating_sub(1) },
                    "end": { "line": l1, "character": end_col.saturating_sub(1) }
                },
                "context": { "diagnostics": context_diags }
            }),
            timeout,
            cancel,
        )?;
        Ok(val.as_array().cloned().unwrap_or_default())
    }

    /// `codeAction/resolve` (fills in a lazily computed `edit`).
    pub fn resolve_code_action(&self, action: &Value, timeout: Duration) -> Result<Value> {
        self.resolve_code_action_with_cancel(action, timeout, None)
    }

    pub fn resolve_code_action_with_cancel(
        &self,
        action: &Value,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Value> {
        self.request_with_cancel("codeAction/resolve", action.clone(), timeout, cancel)
    }

    /// `workspace/executeCommand`; edits the server sends back via `workspace/applyEdit`
    /// are applied by the reader thread (see [`Self::take_applied_result`]).
    pub fn execute_command(&self, command: &Value, timeout: Duration) -> Result<Value> {
        self.execute_command_with_cancel(command, timeout, None)
    }

    pub fn execute_command_with_cancel(
        &self,
        command: &Value,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Value> {
        let mut params = json!({ "command": command.get("command").cloned().unwrap_or(Value::Null) });
        if let Some(args) = command.get("arguments") {
            params["arguments"] = args.clone();
        }
        self.request_with_cancel("workspace/executeCommand", params, timeout, cancel)
    }

    /// Reset tracked server-initiated `workspace/applyEdit` state before running a command.
    pub fn clear_applied_tracking(&self) {
        let mut store = self.shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
        store.applied_changes.clear();
        store.last_apply_edit_error = None;
    }

    /// Changes and last refusal/error from server-initiated `workspace/applyEdit` since the last call.
    pub fn take_applied_result(&self) -> (Vec<FileChange>, Option<String>) {
        let mut store = self.shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
        (
            std::mem::take(&mut store.applied_changes),
            store.last_apply_edit_error.take(),
        )
    }

    /// Files written by server-initiated `workspace/applyEdit` since the last call.
    pub fn take_applied_files(&self) -> Vec<PathBuf> {
        let (changes, _) = self.take_applied_result();
        changes
            .into_iter()
            .flat_map(|c| std::iter::once(c.file).chain(c.new_file))
            .collect()
    }

    /// Send the on-disk content of edited `files` to the server (`didOpen`/`didChange`),
    /// so later queries see the edit.
    pub fn resync(&self, files: &[&Path]) {
        for f in files {
            if f.is_file() && LanguageKind::from_path(f) == Some(self.kind) {
                let _ = self.sync_document(f);
            }
        }
    }

    fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        self.request_with_cancel(method, params, timeout, None)
    }

    fn request_with_cancel(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Value> {
        let deadline = Instant::now() + timeout;
        let can_retry_modified = method != "workspace/executeCommand" && method != "initialize" && method != "shutdown";
        let max_attempts = if can_retry_modified { 5 } else { 1 };
        for attempt in 0..max_attempts {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(LspError::Timeout {
                    method: method.to_string(),
                    timeout_ms: timeout.as_millis() as u64,
                });
            }
            match self.request_once_with_cancel(method, &params, remaining, timeout, cancel) {
                Err(LspError::Rpc { code: -32801, .. }) if attempt + 1 < max_attempts => {
                    // LSP `ContentModified`: server snapshot advanced due to a recent edit/reload; retry cleanly.
                    if is_cancelled(cancel) {
                        return Err(LspError::Cancelled);
                    }
                    thread::sleep(Duration::from_millis(50).min(deadline.saturating_duration_since(Instant::now())));
                    continue;
                }
                other => return other,
            }
        }
        unreachable!()
    }

    fn request_once_with_cancel(
        &self,
        method: &str,
        params: &Value,
        remaining: Duration,
        total_timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Value> {
        if is_cancelled(cancel) {
            return Err(LspError::Cancelled);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx): (Sender<Result<Value>>, Receiver<Result<Value>>) = mpsc::channel();
        {
            let mut pending = self.shared.pending.lock().unwrap_or_else(|e| e.into_inner());
            pending.insert(id, tx);
        }
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        if let Err(err) = self.send_raw(&msg) {
            let mut pending = self.shared.pending.lock().unwrap_or_else(|e| e.into_inner());
            pending.remove(&id);
            return Err(err);
        }

        let deadline = Instant::now() + remaining;
        loop {
            if is_cancelled(cancel) {
                {
                    let mut pending = self.shared.pending.lock().unwrap_or_else(|e| e.into_inner());
                    pending.remove(&id);
                }
                let _ = self.notify("$/cancelRequest", json!({ "id": id }));
                return Err(LspError::Cancelled);
            }
            let now = Instant::now();
            if now >= deadline {
                {
                    let mut pending = self.shared.pending.lock().unwrap_or_else(|e| e.into_inner());
                    pending.remove(&id);
                }
                // Stop the server from computing an answer nobody will read.
                let _ = self.notify("$/cancelRequest", json!({ "id": id }));
                return Err(LspError::Timeout {
                    method: method.to_string(),
                    timeout_ms: total_timeout.as_millis() as u64,
                });
            }
            let slice = (deadline - now).min(Duration::from_millis(50));
            match rx.recv_timeout(slice) {
                Ok(Ok(val)) => return Ok(val),
                Ok(Err(LspError::Rpc { code, message, .. })) => {
                    return Err(LspError::Rpc {
                        method: method.to_string(),
                        code,
                        message,
                    })
                }
                Ok(Err(e)) => return Err(e),
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(self.shared.disconnected_error()),
            }
        }
    }

    fn notify(&self, method: &str, params: Value) -> Result<()> {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        self.send_raw(&msg)
    }

    /// Queue `msg` for the writer thread. Never blocks on the pipe, so a thread holding a
    /// lock (`open_docs`) cannot stall the server, and the queue keeps the send order.
    fn send_raw(&self, msg: &Value) -> Result<()> {
        if self
            .shared
            .diagnostics
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .disconnected
        {
            return Err(self.shared.disconnected_error());
        }
        self.outbox
            .send(msg.clone())
            .map_err(|_| self.shared.disconnected_error())
    }

    /// Gracefully shut down the language server (idempotent).
    pub fn shutdown(&self) {
        if self.shut_down.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = self.request("shutdown", Value::Null, Duration::from_millis(800));
        let _ = self.notify("exit", Value::Null);
        let mut child = self.child.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = Instant::now() + Duration::from_millis(800);
        let mut exited_cleanly = false;
        while Instant::now() < deadline {
            if matches!(child.try_wait(), Ok(Some(_))) {
                exited_cleanly = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        // Always terminate the job object (even after a clean parent exit) so lingering
        // grandchildren like `cargo check` / `rustc` release workspace and lock handles.
        let job_terminated = self.job.as_ref().is_some_and(anvil_env::process::ChildJob::terminate);
        if !exited_cleanly {
            if job_terminated {
                let _ = child.kill();
            } else {
                let _ = anvil_env::process::kill_tree(&mut child);
            }
            let _ = child.wait();
        }
    }
}

impl Drop for LspClient {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn mark_disconnected(shared: &SharedState) {
    {
        let mut store = shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
        store.disconnected = true;
    }
    let waiters: Vec<_> = {
        let mut pending = shared.pending.lock().unwrap_or_else(|e| e.into_inner());
        pending.drain().map(|(_, tx)| tx).collect()
    };
    for tx in waiters {
        let _ = tx.send(Err(shared.disconnected_error()));
    }
    shared.diag_cv.notify_all();
}

/// Write queued messages to the server's stdin until the pipe breaks or every sender is
/// gone. Only this thread writes, so the reader (which must keep draining the server's
/// stdout) never waits for the pipe: a server blocked writing to us while we block writing
/// to it would otherwise deadlock both sides for good.
fn writer_loop(mut stdin: ChildStdin, rx: mpsc::Receiver<Value>, shared: Arc<SharedState>) {
    while let Ok(msg) = rx.recv() {
        if write_message(&mut stdin, &msg).is_err() {
            mark_disconnected(&shared);
            break;
        }
    }
}

/// Server requests whose `null` result is correct; any other unhandled request gets
/// "method not found" rather than a `null` that may violate its result type.
fn null_result_request(method: &str) -> bool {
    matches!(
        method,
        "window/workDoneProgress/create" | "client/registerCapability" | "client/unregisterCapability"
    ) || method.ends_with("/refresh")
}

fn reader_loop<R: Read>(stdout: R, shared: Arc<SharedState>, outbox: mpsc::Sender<Value>) {
    let mut reader = BufReader::new(stdout);
    loop {
        let msg = match read_message(&mut reader) {
            Ok(Some(msg)) => msg,
            // The body was consumed, so framing is intact: drop the bad message only.
            Err(LspError::Json(_) | LspError::Oversized(_)) => continue,
            Ok(None) | Err(_) => break,
        };
        let has_id = msg.get("id").is_some();
        let method = msg.get("method").and_then(Value::as_str);

        match (has_id, method) {
            // Response to a client request.
            (true, None) => {
                if let Some(id) = msg.get("id").and_then(Value::as_i64) {
                    let tx = {
                        let mut pending = shared.pending.lock().unwrap_or_else(|e| e.into_inner());
                        pending.remove(&id)
                    };
                    if let Some(tx) = tx {
                        let res = if let Some(err) = msg.get("error") {
                            let code = err.get("code").and_then(Value::as_i64).unwrap_or(-32603);
                            let message = err
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("LSP error")
                                .to_string();
                            Err(LspError::Rpc {
                                method: String::new(),
                                code,
                                message,
                            })
                        } else {
                            Ok(msg.get("result").cloned().unwrap_or(Value::Null))
                        };
                        let _ = tx.send(res);
                    }
                }
            }
            // Server-to-client request: reply immediately so servers never deadlock.
            (true, Some(req_method)) => {
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                let result = match req_method {
                    "workspace/configuration" => {
                        let count = msg
                            .pointer("/params/items")
                            .and_then(Value::as_array)
                            .map_or(1, Vec::len);
                        Value::Array(vec![json!({}); count])
                    }
                    // Edits from `workspace/executeCommand` (clangd tweaks, rust-analyzer commands).
                    "workspace/applyEdit" => match msg
                        .pointer("/params/edit")
                        .map(|edit| apply_workspace_edit(edit, &shared.server_edits))
                    {
                        Some(Ok(changes)) => {
                            let mut store = shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
                            store.applied_changes.extend(changes);
                            json!({ "applied": true })
                        }
                        Some(Err(e)) => {
                            let msg = e.to_string();
                            let mut store = shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
                            store.last_apply_edit_error = Some(msg.clone());
                            json!({ "applied": false, "failureReason": msg })
                        }
                        None => {
                            let mut store = shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
                            store.last_apply_edit_error = Some("missing edit".into());
                            json!({ "applied": false, "failureReason": "missing edit" })
                        }
                    },
                    m if null_result_request(m) => Value::Null,
                    _ => {
                        let reply = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": -32601, "message": format!("method not found: {req_method}") },
                        });
                        let _ = outbox.send(reply);
                        continue;
                    }
                };
                let reply = json!({ "jsonrpc": "2.0", "id": id, "result": result });
                let _ = outbox.send(reply);
            }
            // Server notification.
            (false, Some("textDocument/publishDiagnostics")) => {
                if let Some(params) = msg.get("params") {
                    if let Some(uri) = params.get("uri").and_then(Value::as_str) {
                        let pub_ver = params.get("version").and_then(Value::as_i64);
                        let raw: Vec<Value> = params
                            .get("diagnostics")
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default();
                        let items: Vec<DiagnosticItem> = raw.iter().filter_map(parse_diagnostic).collect();
                        let key = normalize_uri(uri);
                        let mut store = shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
                        store.seq += 1;
                        let seq = store.seq;
                        store.last_publish = Some(Instant::now());
                        store.by_uri.insert(key.clone(), (seq, pub_ver, items));
                        store.raw_by_uri.insert(key, raw);
                        shared.diag_cv.notify_all();
                    }
                }
            }
            (false, Some("experimental/serverStatus")) => {
                if let Some(params) = msg.get("params") {
                    let mut store = shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
                    store.status_seen = true;
                    store.quiescent = params.get("quiescent").and_then(Value::as_bool).unwrap_or(true);
                    store.status_message = params.get("message").and_then(Value::as_str).map(str::to_string);
                    shared.diag_cv.notify_all();
                }
            }
            (false, Some("$/progress")) => {
                if let Some(params) = msg.get("params") {
                    let token = match params.get("token") {
                        Some(Value::String(s)) => s.clone(),
                        Some(other) => other.to_string(),
                        None => String::new(),
                    };
                    let is_flycheck = token.starts_with("rust-analyzer/flycheck");
                    if !is_flycheck {
                        let kind = params.pointer("/value/kind").and_then(Value::as_str);
                        let mut store = shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
                        match kind {
                            Some("begin") => {
                                let title = params
                                    .pointer("/value/title")
                                    .and_then(Value::as_str)
                                    .unwrap_or("working")
                                    .to_string();
                                store.active_progress.insert(token.clone(), title);
                                store.progress_begins += 1;
                                shared.diag_cv.notify_all();
                            }
                            Some("end") => {
                                store.active_progress.remove(&token);
                                shared.diag_cv.notify_all();
                            }
                            _ => {}
                        }
                    }
                    if is_flycheck {
                        if let Some(kind) = params.pointer("/value/kind").and_then(Value::as_str) {
                            let mut store = shared.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
                            match kind {
                                "begin" => {
                                    store.flycheck_tokens.insert(token.clone());
                                    store.flycheck_active = store.flycheck_tokens.len();
                                    store.flycheck_last_event = Some(Instant::now());
                                }
                                "end" => {
                                    store.flycheck_tokens.remove(&token);
                                    store.flycheck_active = store.flycheck_tokens.len();
                                    store.flycheck_completed += 1;
                                    store.flycheck_last_event = Some(Instant::now());
                                    shared.diag_cv.notify_all();
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    // Wake up any waiters on disconnect.
    mark_disconnected(&shared);
}

/// Whether `file` lies in a Cargo package (a `Cargo.toml` in its directory or above).
fn in_cargo_package(file: &Path) -> bool {
    file.ancestors().skip(1).any(|dir| dir.join("Cargo.toml").is_file())
}

fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|c| c.load(Ordering::Relaxed))
}

fn norm_path_key(p: &Path) -> String {
    let s = p.display().to_string().replace('/', "\\");
    let s = if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else {
        s.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(s)
    };
    s.trim_end_matches('\\').to_lowercase()
}

fn is_cpp_header(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("h" | "hh" | "hpp" | "hxx" | "inl" | "inc" | "tpp" | "ipp")
    )
}

/// Snapshot metadata (`(modified, len)`) of C/C++ header files in `root` so `clangd`
/// knows when an edited header (even an unopened one) invalidated open TU preambles.
fn scan_cpp_headers(root: &Path) -> HashMap<String, (Option<std::time::SystemTime>, u64)> {
    const MAX_DEPTH: usize = 6;
    const MAX_HEADERS: usize = 2000;
    // Runs on every synced request: bound the walk when the root is a large folder
    // (e.g. the fallback workspace is the user's home directory).
    const MAX_DIRS: usize = 4000;
    let mut out = HashMap::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    let mut dirs_visited = 0usize;
    while let Some((dir, depth)) = stack.pop() {
        if out.len() >= MAX_HEADERS || depth > MAX_DEPTH || dirs_visited >= MAX_DIRS {
            continue;
        }
        dirs_visited += 1;
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if out.len() >= MAX_HEADERS {
                break;
            }
            let Ok(ft) = entry.file_type() else { continue };
            let path = entry.path();
            if ft.is_dir() {
                let name = entry.file_name();
                let name_lossy = name.to_string_lossy();
                if depth < MAX_DEPTH
                    && !name_lossy.starts_with('.')
                    && !name_lossy.eq_ignore_ascii_case("AppData")
                    && name != "target"
                    && name != "node_modules"
                    && name != "CMakeFiles"
                    && !name_lossy.starts_with("build")
                    && !name_lossy.starts_with("cmake-build")
                {
                    stack.push((path, depth + 1));
                }
            } else if ft.is_file() && is_cpp_header(&path) {
                if let Ok(meta) = entry.metadata() {
                    out.insert(norm_path_key(&path), (meta.modified().ok(), meta.len()));
                }
            }
        }
    }
    out
}

/// Seed `watched_manifests` with the root and member `Cargo.toml` files so edits made before
/// first opening a file inside a workspace member still trigger `reloadWorkspace`.
fn seed_cargo_manifests(root: &Path, manifests: &mut HashMap<String, WatchedManifest>) {
    const MAX_DEPTH: usize = 4;
    const MAX_MANIFESTS: usize = 128;
    let root_cargo = root.join("Cargo.toml");
    manifests.insert(
        norm_path_key(&root_cargo),
        WatchedManifest {
            bytes: std::fs::read(&root_cargo).ok(),
            path: root_cargo,
        },
    );
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if manifests.len() >= MAX_MANIFESTS || depth >= MAX_DEPTH {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            if !ft.is_dir() {
                continue;
            }
            let name = entry.file_name();
            if name == "target" || name == ".git" || name == "node_modules" {
                continue;
            }
            let sub = entry.path();
            let cargo = sub.join("Cargo.toml");
            if cargo.is_file() {
                let key = norm_path_key(&cargo);
                manifests.entry(key).or_insert_with(|| WatchedManifest {
                    bytes: std::fs::read(&cargo).ok(),
                    path: cargo,
                });
            }
            stack.push((sub, depth + 1));
        }
    }
}

/// Convert a 0-based LSP coordinate to 1-based `u32`, saturating instead of overflowing
/// on sentinel values such as `u32::MAX` ("end of line").
fn lsp_u32_to_1based(n: u64) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX).saturating_add(1)
}

/// Document text as editors sync it: without a leading UTF-8 BOM (common in files
/// saved by Notepad or PowerShell 5.1). rust-analyzer reports a BOM it receives as
/// `Syntax Error: expected an item` at 1:1; positions are relative to the text after
/// it, which is how [`crate::edit::apply_text_edits`] applies edits.
fn without_bom(text: String) -> String {
    match text.strip_prefix('\u{feff}') {
        Some(rest) => rest.to_string(),
        None => text,
    }
}

fn parse_diagnostic(val: &Value) -> Option<DiagnosticItem> {
    let message = val.get("message")?.as_str()?.to_string();
    let range = val.get("range")?;
    let line = lsp_u32_to_1based(range.pointer("/start/line").and_then(Value::as_u64).unwrap_or(0));
    let col = lsp_u32_to_1based(range.pointer("/start/character").and_then(Value::as_u64).unwrap_or(0));
    let end_line = range
        .pointer("/end/line")
        .and_then(Value::as_u64)
        .map_or(line, lsp_u32_to_1based);
    let end_col = range
        .pointer("/end/character")
        .and_then(Value::as_u64)
        .map_or(col, lsp_u32_to_1based);
    let severity = severity_name(val.get("severity").and_then(Value::as_u64));
    let code = val.get("code").and_then(|c| match c {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    });
    let source = val.get("source").and_then(Value::as_str).map(str::to_string);
    let related = val
        .get("relatedInformation")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|r| {
                    let msg = r.get("message")?.as_str()?;
                    let loc = parse_one_location(r.get("location")?)?;
                    Some(format!("{}:{}:{}: {msg}", loc.file.display(), loc.line, loc.col))
                })
                .take(8)
                .collect()
        })
        .unwrap_or_default();
    let fixes = val
        .get("codeActions")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|a| a.get("title").and_then(Value::as_str).map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    Some(DiagnosticItem {
        line,
        col,
        end_line,
        end_col,
        severity,
        code,
        source,
        message,
        related,
        fixes,
    })
}

fn extract_hover_contents(val: Option<&Value>) -> String {
    let Some(val) = val else {
        return String::new();
    };
    match val {
        Value::String(s) => s.trim().to_string(),
        Value::Object(obj) => obj
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string(),
        Value::Array(arr) => arr
            .iter()
            .map(|item| extract_hover_contents(Some(item)))
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
        _ => String::new(),
    }
}

fn parse_locations(val: &Value) -> Vec<LocationItem> {
    match val {
        Value::Null => Vec::new(),
        Value::Object(_) => parse_one_location(val).into_iter().collect(),
        Value::Array(arr) => arr.iter().filter_map(parse_one_location).collect(),
        _ => Vec::new(),
    }
}

fn parse_one_location(val: &Value) -> Option<LocationItem> {
    // Support both Location (`uri`, `range`) and LocationLink (`targetUri`, `targetSelectionRange`/`targetRange`).
    let (uri, range) = if let Some(u) = val.get("uri").and_then(Value::as_str) {
        (u, val.get("range")?)
    } else {
        let u = val.get("targetUri").and_then(Value::as_str)?;
        (u, val.get("targetSelectionRange").or_else(|| val.get("targetRange"))?)
    };
    let file = uri_to_path(uri)?;
    let line = lsp_u32_to_1based(range.pointer("/start/line").and_then(Value::as_u64)?);
    let col = lsp_u32_to_1based(range.pointer("/start/character").and_then(Value::as_u64)?);
    // A missing end collapses onto the start (never before it).
    let end_line = range
        .pointer("/end/line")
        .and_then(Value::as_u64)
        .map_or(line, lsp_u32_to_1based);
    let end_col = range
        .pointer("/end/character")
        .and_then(Value::as_u64)
        .map_or(col, lsp_u32_to_1based);
    Some(LocationItem {
        file,
        line,
        col,
        end_line,
        end_col,
        snippet: None,
    })
}

/// Parse an LSP `CallHierarchyItem` JSON object into a 1-based [`CallHierarchyItem`].
pub(crate) fn parse_call_hierarchy_item(val: &Value) -> Option<CallHierarchyItem> {
    let name = val.get("name")?.as_str()?.to_string();
    let kind = symbol_kind_name(val.get("kind").and_then(Value::as_u64).unwrap_or(0)).to_string();
    let detail = val
        .get("detail")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let file = uri_to_path(val.get("uri")?.as_str()?)?;
    let range = val.get("selectionRange").or_else(|| val.get("range"))?;
    let line = lsp_u32_to_1based(range.pointer("/start/line").and_then(Value::as_u64).unwrap_or(0));
    let col = lsp_u32_to_1based(range.pointer("/start/character").and_then(Value::as_u64).unwrap_or(0));
    Some(CallHierarchyItem {
        name,
        kind,
        detail,
        file,
        line,
        col,
        snippet: None,
    })
}

fn parse_range_location(file: &Path, range: &Value) -> Option<LocationItem> {
    let line = lsp_u32_to_1based(range.pointer("/start/line").and_then(Value::as_u64)?);
    let col = lsp_u32_to_1based(range.pointer("/start/character").and_then(Value::as_u64)?);
    let end_line = range
        .pointer("/end/line")
        .and_then(Value::as_u64)
        .map_or(line, lsp_u32_to_1based);
    let end_col = range
        .pointer("/end/character")
        .and_then(Value::as_u64)
        .map_or(col, lsp_u32_to_1based);
    Some(LocationItem {
        file: file.to_path_buf(),
        line,
        col,
        end_line,
        end_col,
        snippet: None,
    })
}

fn parse_call_hierarchy_entries(
    val: &Value,
    item_key: &str,
    range_file_override: Option<&Path>,
) -> Vec<CallHierarchyEntry> {
    let Some(arr) = val.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.len());
    for entry in arr {
        let Some(item) = entry.get(item_key).and_then(parse_call_hierarchy_item) else {
            continue;
        };
        let site_file = range_file_override.unwrap_or(&item.file);
        let call_sites = entry
            .get("fromRanges")
            .and_then(Value::as_array)
            .map(|ranges| {
                ranges
                    .iter()
                    .filter_map(|r| parse_range_location(site_file, r))
                    .collect()
            })
            .unwrap_or_default();
        out.push(CallHierarchyEntry { item, call_sites });
    }
    out
}

fn collect_doc_symbol(val: &Value, file: &Path, container: Option<&str>, out: &mut Vec<SymbolItem>) {
    // SymbolInformation has `location`; DocumentSymbol has `range`/`selectionRange` and optional `children`.
    if val.get("location").is_some() {
        if let Some(sym) = parse_symbol_information(val) {
            out.push(sym);
        }
        return;
    }
    let Some(name) = val.get("name").and_then(Value::as_str) else {
        return;
    };
    let kind = symbol_kind_name(val.get("kind").and_then(Value::as_u64).unwrap_or(0)).to_string();
    let detail = val
        .get("detail")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let range = val.get("selectionRange").or_else(|| val.get("range"));
    let line = lsp_u32_to_1based(
        range
            .and_then(|r| r.pointer("/start/line"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
    );
    let col = lsp_u32_to_1based(
        range
            .and_then(|r| r.pointer("/start/character"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
    );

    out.push(SymbolItem {
        name: name.to_string(),
        kind,
        detail,
        container: container.map(str::to_string),
        file: Some(file.to_path_buf()),
        line,
        col,
    });

    if let Some(children) = val.get("children").and_then(Value::as_array) {
        for child in children {
            collect_doc_symbol(child, file, Some(name), out);
        }
    }
}

fn parse_symbol_information(val: &Value) -> Option<SymbolItem> {
    let name = val.get("name")?.as_str()?.to_string();
    let kind = symbol_kind_name(val.get("kind").and_then(Value::as_u64).unwrap_or(0)).to_string();
    let container = val
        .get("containerName")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let loc = val.get("location").and_then(parse_one_location);
    // LSP 3.17 `WorkspaceSymbol` may omit `range` and provide only `location.uri`.
    let file = loc.as_ref().map(|l| l.file.clone()).or_else(|| {
        val.pointer("/location/uri")
            .and_then(Value::as_str)
            .and_then(uri_to_path)
    });
    Some(SymbolItem {
        name,
        kind,
        detail: None,
        container,
        file,
        line: loc.as_ref().map_or(1, |l| l.line),
        col: loc.as_ref().map_or(1, |l| l.col),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lsp_coordinates_saturate_on_u32_max_sentinel() {
        let diag = parse_diagnostic(&json!({
            "message": "eof",
            "range": {
                "start": { "line": 0, "character": 0 },
                "end": { "line": 1, "character": u32::MAX }
            }
        }))
        .unwrap();
        assert_eq!((diag.line, diag.col, diag.end_line, diag.end_col), (1, 1, 2, u32::MAX));

        let loc = parse_one_location(&json!({
            "uri": "file:///C:/work/a.rs",
            "range": {
                "start": { "line": 0, "character": 0 },
                "end": { "line": 0, "character": u64::MAX }
            }
        }))
        .unwrap();
        assert_eq!(loc.end_col, u32::MAX);
    }

    #[test]
    fn workspace_symbol_without_range_preserves_file() {
        let sym = parse_symbol_information(&json!({
            "name": "MyStruct",
            "kind": 23,
            "location": { "uri": "file:///C:/work/src/lib.rs" }
        }))
        .unwrap();
        assert_eq!(sym.name, "MyStruct");
        assert_eq!(sym.file, Some(PathBuf::from(r"C:\work\src\lib.rs")));
        assert_eq!((sym.line, sym.col), (1, 1));
    }

    #[test]
    fn parses_call_hierarchy_incoming_and_outgoing() {
        let incoming = json!([{
            "from": {
                "name": "caller_fn",
                "kind": 12,
                "uri": "file:///C:/work/src/a.rs",
                "range": { "start": { "line": 4, "character": 0 }, "end": { "line": 8, "character": 1 } },
                "selectionRange": { "start": { "line": 4, "character": 3 }, "end": { "line": 4, "character": 12 } }
            },
            "fromRanges": [
                { "start": { "line": 6, "character": 4 }, "end": { "line": 6, "character": 10 } }
            ]
        }]);
        let inc = parse_call_hierarchy_entries(&incoming, "from", None);
        assert_eq!(inc.len(), 1);
        assert_eq!(inc[0].item.name, "caller_fn");
        assert_eq!((inc[0].item.line, inc[0].item.col), (5, 4));
        assert_eq!(inc[0].call_sites.len(), 1);
        assert_eq!(inc[0].call_sites[0].file, PathBuf::from(r"C:\work\src\a.rs"));
        assert_eq!((inc[0].call_sites[0].line, inc[0].call_sites[0].col), (7, 5));

        let outgoing = json!([{
            "to": {
                "name": "callee_fn",
                "kind": 12,
                "uri": "file:///C:/work/src/b.rs",
                "selectionRange": { "start": { "line": 1, "character": 3 }, "end": { "line": 1, "character": 12 } }
            },
            "fromRanges": [
                { "start": { "line": 9, "character": 8 }, "end": { "line": 9, "character": 17 } }
            ]
        }]);
        let out = parse_call_hierarchy_entries(&outgoing, "to", Some(Path::new(r"C:\work\src\a.rs")));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].item.file, PathBuf::from(r"C:\work\src\b.rs"));
        assert_eq!(out[0].call_sites[0].file, PathBuf::from(r"C:\work\src\a.rs"));
        assert_eq!((out[0].call_sites[0].line, out[0].call_sites[0].col), (10, 9));
    }
}
