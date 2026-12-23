//! Pool of lazy-started LSP clients keyed by `(LanguageKind, workspace_root)`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anvil_core::InstallLayout;
use anvil_env::dispatch::ToolEnv;
use anvil_env::net::cargo_offline_env;
use anvil_env::tools::{find_real_tool, managed_tool};

use serde::Serialize;
use serde_json::Value;

use crate::client::{parse_call_hierarchy_item, DiagnosticsResult, LspClient, ServerCommand};
use crate::edit::{
    apply_changes, describe_changes, edit_items, plan_workspace_edit, touched_files, EditItem, EditPolicy, FileChange,
};
use crate::error::{LspError, Result};
use crate::types::{
    attach_location_snippets, discover_workspace_root, find_compile_commands_dir, read_line_snippet, CallDirection,
    CallHierarchyEntry, CallHierarchyResult, ExpandedMacro, HoverInfo, LanguageKind, LocationItem, SymbolItem,
};

const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(600);
const DEFAULT_INIT_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_REQ_TIMEOUT: Duration = Duration::from_secs(20);
// Returns as soon as clangd publishes; a cold parse of <iostream> alone takes 1-3 s.
const DEFAULT_DIAG_WAIT: Duration = Duration::from_millis(8_000);
const DEFAULT_RUST_DIAG_WAIT: Duration = Duration::from_millis(15_000);
/// Longest wait for a cold server to finish loading before a position query.
const DEFAULT_READY_WAIT: Duration = Duration::from_secs(15);
const MAX_LISTED_EDITS: usize = 100;
const MAX_CALL_HIERARCHY_ENTRIES: usize = 50;
/// How long to wait for clangd's background index to start after opening a first file.
const INDEX_START_GRACE: Duration = Duration::from_secs(3);

struct PoolEntry {
    client: Arc<LspClient>,
    /// For `clangd`, the `compile_commands.json` directory passed at spawn time.
    compile_commands_dir: Option<PathBuf>,
    /// Fingerprint `(mtime, len)` of `compile_commands.json` when `clangd` started.
    compile_commands_stamp: Option<(Option<std::time::SystemTime>, u64)>,
}

/// Active borrow of a pooled [`LspClient`]. Keeping an `Arc` clone ensures
/// [`LspPool::evict_stale`] never shuts down a client with an in-flight call,
/// and refreshes `last_used` on drop so long requests don't look immediately idle.
struct ClientLease(Arc<LspClient>);

impl std::ops::Deref for ClientLease {
    type Target = LspClient;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for ClientLease {
    fn drop(&mut self) {
        self.0.touch();
    }
}

fn compile_commands_stamp(dir: Option<&Path>) -> Option<(Option<std::time::SystemTime>, u64)> {
    let meta = std::fs::metadata(dir?.join("compile_commands.json")).ok()?;
    Some((meta.modified().ok(), meta.len()))
}

/// Result of [`LspPool::rename`].
#[derive(Debug, Clone, Serialize)]
pub struct RenameOutcome {
    pub applied: bool,
    /// `false` when the language server was still indexing the workspace: uses in
    /// files it has not indexed yet may be missing, so nothing was written.
    pub complete: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub total_edits: usize,
    pub changes: Vec<FileChange>,
    /// Individual edits (first 100), 1-based. Omitted after apply unless verbose.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub edits: Vec<EditItem>,
}

/// One entry of [`LspPool::code_actions`].
#[derive(Debug, Clone, Serialize)]
pub struct CodeActionItem {
    pub index: usize,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub preferred: bool,
    /// Messages of the diagnostics this action fixes.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fixes: Vec<String>,
}

/// Result of [`LspPool::apply_code_action`].
#[derive(Debug, Clone, Serialize)]
pub struct CodeActionOutcome {
    pub title: String,
    pub applied: bool,
    pub changes: Vec<FileChange>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

fn action_title(a: &Value) -> &str {
    a.get("title").and_then(Value::as_str).unwrap_or("")
}

fn describe_action(index: usize, a: &Value) -> CodeActionItem {
    CodeActionItem {
        index,
        title: action_title(a).to_string(),
        kind: a
            .get("kind")
            .and_then(Value::as_str)
            .filter(|k| !k.is_empty())
            .map(str::to_string),
        preferred: a.get("isPreferred").and_then(Value::as_bool).unwrap_or(false),
        fixes: a
            .get("diagnostics")
            .and_then(Value::as_array)
            .map(|d| {
                d.iter()
                    .filter_map(|x| x.get("message").and_then(Value::as_str).map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
    }
}

/// Manages live `rust-analyzer` and `clangd` instances across workspaces.
pub struct LspPool {
    layout: InstallLayout,
    default_workspace: RwLock<Option<PathBuf>>,
    /// Additional client workspace roots (e.g. from MCP `roots/list`) allowed by edit policy.
    extra_roots: RwLock<Vec<PathBuf>>,
    overrides: HashMap<LanguageKind, ServerCommand>,
    clients: Mutex<HashMap<(LanguageKind, String), PoolEntry>>,
    idle_timeout: Duration,
    init_timeout: Duration,
    req_timeout: Duration,
    ready_wait: Duration,
}

impl LspPool {
    pub fn new(layout: InstallLayout, default_workspace: Option<PathBuf>) -> Self {
        Self {
            layout,
            default_workspace: RwLock::new(default_workspace),
            extra_roots: RwLock::new(Vec::new()),
            overrides: HashMap::new(),
            clients: Mutex::new(HashMap::new()),
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            init_timeout: DEFAULT_INIT_TIMEOUT,
            req_timeout: DEFAULT_REQ_TIMEOUT,
            ready_wait: DEFAULT_READY_WAIT,
        }
    }

    /// Update the active workspace roots (e.g. from MCP `roots/list`).
    /// The first root becomes the default workspace when non-empty.
    pub fn set_roots(&self, roots: Vec<PathBuf>, fallback_workspace: Option<PathBuf>) {
        let primary = roots.first().cloned().or(fallback_workspace);
        if let Ok(mut guard) = self.default_workspace.write() {
            *guard = primary;
        }
        if let Ok(mut guard) = self.extra_roots.write() {
            *guard = roots;
        }
    }

    fn current_default_workspace(&self) -> Option<PathBuf> {
        self.default_workspace.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Override the server command for a language (used in tests or custom setups).
    pub fn with_server_override(mut self, kind: LanguageKind, cmd: ServerCommand) -> Self {
        self.overrides.insert(kind, cmd);
        self
    }

    pub fn with_timeouts(mut self, init: Duration, req: Duration, idle: Duration) -> Self {
        self.init_timeout = init;
        self.req_timeout = req;
        self.idle_timeout = idle;
        self
    }

    /// Idle timeout before an unused language server is shut down.
    pub fn idle_timeout(&self) -> Duration {
        self.idle_timeout
    }

    /// Whether at least one language server is currently cached in the pool.
    pub fn has_active_clients(&self) -> bool {
        !self.clients.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
    }

    /// Remove servers that have been idle longer than `idle_timeout`, have exited,
    /// or whose workspace directory no longer exists — skipping live servers that
    /// currently have an in-flight call (`Arc::strong_count > 1`).
    fn take_stale(&self) -> Vec<Arc<LspClient>> {
        let now = Instant::now();
        let mut map = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        let keys: Vec<_> = map
            .iter()
            .filter(|(_, e)| {
                let alive = e.client.is_alive();
                if !alive {
                    return true;
                }
                // Never evict a live server while another thread holds an active lease on it.
                if Arc::strong_count(&e.client) > 1 {
                    return false;
                }
                !e.client.workspace_root().is_dir()
                    || now.saturating_duration_since(e.client.last_used()) >= self.idle_timeout
            })
            .map(|(k, _)| k.clone())
            .collect();
        keys.iter().filter_map(|k| map.remove(k).map(|e| e.client)).collect()
    }

    /// Evict servers that have been idle longer than `idle_timeout`, have exited,
    /// or whose workspace directory no longer exists.
    pub fn evict_stale(&self) {
        let stale = self.take_stale();
        // Shutting a server down can take a while: never do it while holding the map lock.
        for client in stale {
            if Arc::strong_count(&client) == 1 {
                client.shutdown();
            }
        }
    }

    /// Like [`Self::evict_stale`], but runs `shutdown()` on a background thread so
    /// callers on an event loop (like the MCP stdio session) are never blocked.
    pub fn evict_stale_background(&self) {
        let stale = self.take_stale();
        if stale.is_empty() {
            return;
        }
        std::thread::spawn(move || {
            for client in stale {
                if Arc::strong_count(&client) == 1 {
                    client.shutdown();
                }
            }
        });
    }

    /// Shut down and remove any cached server of `kind` overlapping `workspace`
    /// (e.g. restarting `clangd` after `cc_build` generates or reconfigures `compile_commands.json`).
    pub fn invalidate(&self, kind: LanguageKind, workspace: &Path) -> usize {
        let target = pool_root_key(workspace);
        let target_sep = format!("{}\\", target.trim_end_matches('\\'));
        let removed: Vec<Arc<LspClient>> = {
            let mut map = self.clients.lock().unwrap_or_else(|e| e.into_inner());
            let keys: Vec<_> = map
                .keys()
                .filter(|(k, root)| {
                    if *k != kind {
                        return false;
                    }
                    let root_sep = format!("{}\\", root.trim_end_matches('\\'));
                    *root == target || root.starts_with(&target_sep) || target.starts_with(&root_sep)
                })
                .cloned()
                .collect();
            keys.iter().filter_map(|k| map.remove(k).map(|e| e.client)).collect()
        };
        let count = removed.len();
        for client in removed {
            client.shutdown();
        }
        count
    }

    /// Shut down every active language server cleanly.
    pub fn shutdown_all(&self) {
        let clients: Vec<Arc<LspClient>> = {
            let mut map = self.clients.lock().unwrap_or_else(|e| e.into_inner());
            map.drain().map(|(_, e)| e.client).collect()
        };
        for client in clients {
            client.shutdown();
        }
    }

    pub fn diagnostics(&self, file: &Path, wait: Option<Duration>) -> Result<DiagnosticsResult> {
        self.diagnostics_with_cancel(file, wait, None)
    }

    pub fn diagnostics_with_cancel(
        &self,
        file: &Path,
        wait: Option<Duration>,
        cancel: Option<&AtomicBool>,
    ) -> Result<DiagnosticsResult> {
        check_cancel(cancel)?;
        let default_ws = self.current_default_workspace();
        let abs = resolve_file(file, default_ws.as_deref())?;
        let (kind, root) = self.classify_file(&abs)?;
        let client = self.client_for(kind, &root)?;
        let default_wait = match kind {
            LanguageKind::Rust => DEFAULT_RUST_DIAG_WAIT,
            LanguageKind::Cpp => DEFAULT_DIAG_WAIT,
        };
        client.diagnostics_with_cancel(&abs, wait.unwrap_or(default_wait), cancel)
    }

    /// Why the language server for `file` cannot answer completely yet (`None` = ready
    /// or not started). Never starts a server.
    pub fn busy(&self, file: &Path) -> Option<String> {
        let default_ws = self.current_default_workspace();
        let abs = resolve_file(file, default_ws.as_deref()).ok()?;
        let (kind, root) = self.classify_file(&abs).ok()?;
        self.existing_client(kind, &root)?.busy()
    }

    /// [`Self::busy`] for a workspace-wide query.
    pub fn busy_workspace(&self, workspace: Option<&Path>, language_hint: Option<LanguageKind>) -> Option<String> {
        let (kind, root) = self.workspace_target(workspace, language_hint).ok()?;
        self.existing_client(kind, &root)?.busy()
    }

    /// Wait (bounded) for the server to finish loading before position queries, so a
    /// cold rust-analyzer does not answer `null`.
    fn settle(&self, client: &LspClient, cross_file: bool, cancel: Option<&AtomicBool>) -> Result<()> {
        let budget = match (client.kind(), cross_file) {
            (LanguageKind::Rust, _) => self.ready_wait,
            // clangd answers single-file queries from the AST; cross-file ones need the index.
            (LanguageKind::Cpp, true) => self.ready_wait.min(Duration::from_secs(10)),
            (LanguageKind::Cpp, false) => Duration::ZERO,
        };
        if !budget.is_zero() {
            let _ = client.wait_ready_with_cancel(budget, cancel)?;
        }
        Ok(())
    }

    /// Before a cross-file query (rename, references): clangd answers from its
    /// background index, which starts only once a file is open - open `file`, wait for
    /// the index to start, then for it to finish (bounded).
    fn settle_cross_file(&self, client: &LspClient, file: &Path, cancel: Option<&AtomicBool>) -> Result<()> {
        if client.kind() == LanguageKind::Cpp {
            let _ = client.sync_document(file);
            let start = Instant::now();
            while client.index_start_pending(INDEX_START_GRACE)
                && client.busy().is_none()
                && start.elapsed() < INDEX_START_GRACE
            {
                check_cancel(cancel)?;
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = client.wait_ready_with_cancel(self.ready_wait, cancel)?;
            Ok(())
        } else {
            self.settle(client, true, cancel)
        }
    }

    /// Why a cross-file answer from `client` may be incomplete (`None` = complete).
    fn cross_file_gap(client: &LspClient) -> Option<String> {
        client.busy().or_else(|| {
            client
                .index_start_pending(INDEX_START_GRACE)
                .then(|| "clangd has not started indexing the project yet".to_string())
        })
    }

    /// Where edits requested through `client` on `file` may write: the server's project
    /// (and its Git work tree), the default workspace, and the directory of the file the
    /// agent is working on (a loose file outside any project has no other root).
    fn edit_policy(&self, client: &LspClient, file: &Path) -> EditPolicy {
        let mut roots = client.edit_roots();
        roots.extend(self.current_default_workspace());
        roots.extend(
            self.extra_roots
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .cloned(),
        );
        roots.extend(file.parent().map(Path::to_path_buf));
        let mut unique: Vec<PathBuf> = Vec::new();
        for r in roots {
            if !unique.contains(&r) {
                unique.push(r);
            }
        }
        EditPolicy::requested(unique)
    }

    fn file_client(&self, file: &Path) -> Result<(PathBuf, ClientLease)> {
        let default_ws = self.current_default_workspace();
        let abs = resolve_file(file, default_ws.as_deref())?;
        let (kind, root) = self.classify_file(&abs)?;
        let client = self.client_for(kind, &root)?;
        Ok((abs, client))
    }

    pub fn hover(&self, file: &Path, line: u32, col: u32) -> Result<Option<HoverInfo>> {
        self.hover_with_cancel(file, line, col, None)
    }

    pub fn hover_with_cancel(
        &self,
        file: &Path,
        line: u32,
        col: u32,
        cancel: Option<&AtomicBool>,
    ) -> Result<Option<HoverInfo>> {
        check_cancel(cancel)?;
        let (abs, client) = self.file_client(file)?;
        self.settle(&client, false, cancel)?;
        client.hover_with_cancel(&abs, line, col, self.req_timeout, cancel)
    }

    /// Expand the Rust macro at 1-based `(line, col)` via `rust-analyzer/expandMacro`.
    pub fn expand_macro(&self, file: &Path, line: u32, col: u32) -> Result<Option<ExpandedMacro>> {
        self.expand_macro_with_cancel(file, line, col, None)
    }

    pub fn expand_macro_with_cancel(
        &self,
        file: &Path,
        line: u32,
        col: u32,
        cancel: Option<&AtomicBool>,
    ) -> Result<Option<ExpandedMacro>> {
        check_cancel(cancel)?;
        let default_ws = self.current_default_workspace();
        let abs = resolve_file(file, default_ws.as_deref())?;
        let (kind, root) = self.classify_file(&abs)?;
        if kind != LanguageKind::Rust {
            return Err(LspError::Invalid(
                "macro expansion (`rust-analyzer/expandMacro`) is only supported for Rust files".into(),
            ));
        }
        let client = self.client_for(kind, &root)?;
        self.settle(&client, false, cancel)?;
        client.expand_macro_with_cancel(&abs, line, col, self.req_timeout, cancel)
    }

    pub fn definition(&self, file: &Path, line: u32, col: u32) -> Result<Vec<LocationItem>> {
        self.definition_with_cancel(file, line, col, None)
    }

    pub fn definition_with_cancel(
        &self,
        file: &Path,
        line: u32,
        col: u32,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<LocationItem>> {
        check_cancel(cancel)?;
        let (abs, client) = self.file_client(file)?;
        self.settle(&client, false, cancel)?;
        client.definition_with_cancel(&abs, line, col, self.req_timeout, cancel)
    }

    pub fn implementation(&self, file: &Path, line: u32, col: u32) -> Result<Vec<LocationItem>> {
        self.implementation_with_cancel(file, line, col, None)
    }

    pub fn implementation_with_cancel(
        &self,
        file: &Path,
        line: u32,
        col: u32,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<LocationItem>> {
        check_cancel(cancel)?;
        let (abs, client) = self.file_client(file)?;
        self.settle_cross_file(&client, &abs, cancel)?;
        client.implementation_with_cancel(&abs, line, col, self.req_timeout, cancel)
    }

    pub fn type_definition(&self, file: &Path, line: u32, col: u32) -> Result<Vec<LocationItem>> {
        self.type_definition_with_cancel(file, line, col, None)
    }

    pub fn type_definition_with_cancel(
        &self,
        file: &Path,
        line: u32,
        col: u32,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<LocationItem>> {
        check_cancel(cancel)?;
        let (abs, client) = self.file_client(file)?;
        self.settle(&client, false, cancel)?;
        client.type_definition_with_cancel(&abs, line, col, self.req_timeout, cancel)
    }

    pub fn call_hierarchy(
        &self,
        file: &Path,
        line: u32,
        col: u32,
        direction: CallDirection,
        include_external: bool,
    ) -> Result<Option<CallHierarchyResult>> {
        self.call_hierarchy_with_cancel(file, line, col, direction, include_external, None)
    }

    pub fn call_hierarchy_with_cancel(
        &self,
        file: &Path,
        line: u32,
        col: u32,
        direction: CallDirection,
        include_external: bool,
        cancel: Option<&AtomicBool>,
    ) -> Result<Option<CallHierarchyResult>> {
        check_cancel(cancel)?;
        let (abs, client) = self.file_client(file)?;
        self.settle_cross_file(&client, &abs, cancel)?;
        let prepared = client.prepare_call_hierarchy_with_cancel(&abs, line, col, self.req_timeout, cancel)?;
        let Some(raw_item) = prepared.first() else {
            return Ok(None);
        };
        let Some(mut target) = parse_call_hierarchy_item(raw_item) else {
            return Ok(None);
        };
        target.snippet = read_line_snippet(&target.file, target.line);

        // Use the server's discovered workspace root (not `default_workspace`, which on Windows
        // can be `%USERPROFILE%` and would accidentally include `%LOCALAPPDATA%\anvil` toolchains/crates).
        let mut ws_prefix = pool_root_key(client.workspace_root());
        if !ws_prefix.ends_with('\\') {
            ws_prefix.push('\\');
        }
        let in_project = |p: &Path| pool_root_key(p).starts_with(&ws_prefix);

        let mut external_omitted = 0usize;
        let mut filter_external = |entries: &mut Vec<CallHierarchyEntry>| {
            if include_external {
                return;
            }
            let before = entries.len();
            entries.retain(|e| in_project(&e.item.file));
            external_omitted += before - entries.len();
        };

        let mut truncated = false;
        let mut incoming = if matches!(direction, CallDirection::Incoming | CallDirection::Both) {
            client.incoming_calls_with_cancel(raw_item, self.req_timeout, cancel)?
        } else {
            Vec::new()
        };
        let mut outgoing = if matches!(direction, CallDirection::Outgoing | CallDirection::Both) {
            client.outgoing_calls_with_cancel(raw_item, self.req_timeout, cancel)?
        } else {
            Vec::new()
        };
        filter_external(&mut incoming);
        filter_external(&mut outgoing);
        if incoming.len() > MAX_CALL_HIERARCHY_ENTRIES {
            incoming.truncate(MAX_CALL_HIERARCHY_ENTRIES);
            truncated = true;
        }
        if outgoing.len() > MAX_CALL_HIERARCHY_ENTRIES {
            outgoing.truncate(MAX_CALL_HIERARCHY_ENTRIES);
            truncated = true;
        }
        let enrich = |entries: &mut [CallHierarchyEntry]| {
            for e in entries {
                e.item.snippet = read_line_snippet(&e.item.file, e.item.line);
                attach_location_snippets(&mut e.call_sites);
            }
        };
        enrich(&mut incoming);
        enrich(&mut outgoing);
        Ok(Some(CallHierarchyResult {
            target,
            incoming,
            outgoing,
            external_omitted,
            truncated,
        }))
    }

    pub fn references(&self, file: &Path, line: u32, col: u32, include_declaration: bool) -> Result<Vec<LocationItem>> {
        self.references_with_cancel(file, line, col, include_declaration, None)
    }

    pub fn references_with_cancel(
        &self,
        file: &Path,
        line: u32,
        col: u32,
        include_declaration: bool,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<LocationItem>> {
        check_cancel(cancel)?;
        let (abs, client) = self.file_client(file)?;
        self.settle_cross_file(&client, &abs, cancel)?;
        client.references_with_cancel(&abs, line, col, include_declaration, self.req_timeout, cancel)
    }

    pub fn document_symbols(&self, file: &Path) -> Result<Vec<SymbolItem>> {
        self.document_symbols_with_cancel(file, None)
    }

    pub fn document_symbols_with_cancel(&self, file: &Path, cancel: Option<&AtomicBool>) -> Result<Vec<SymbolItem>> {
        check_cancel(cancel)?;
        let (abs, client) = self.file_client(file)?;
        self.settle(&client, false, cancel)?;
        client.document_symbols_with_cancel(&abs, self.req_timeout, cancel)
    }

    pub fn workspace_symbols(
        &self,
        query: &str,
        workspace: Option<&Path>,
        language_hint: Option<LanguageKind>,
    ) -> Result<Vec<SymbolItem>> {
        self.workspace_symbols_with_cancel(query, workspace, language_hint, None)
    }

    pub fn workspace_symbols_with_cancel(
        &self,
        query: &str,
        workspace: Option<&Path>,
        language_hint: Option<LanguageKind>,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<SymbolItem>> {
        check_cancel(cancel)?;
        let (kind, root) = self.workspace_target(workspace, language_hint)?;
        let client = self.client_for(kind, &root)?;
        // clangd loads compile_commands.json, and starts its background index, only
        // when a file is opened: a cold server would answer every search with nothing.
        let primed = kind == LanguageKind::Cpp
            && client.open_document_count() == 0
            && first_compile_db_source(&root).is_some_and(|f| client.sync_document(&f).is_ok());
        self.settle(&client, true, cancel)?;
        let symbols = client.workspace_symbols_with_cancel(query, self.req_timeout, cancel)?;
        if !primed || !symbols.is_empty() {
            return Ok(symbols);
        }
        // Indexing begins a moment after the first didOpen: wait for it to start and finish.
        let start = Instant::now();
        while client.busy().is_none() && start.elapsed() < INDEX_START_GRACE {
            check_cancel(cancel)?;
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = client.wait_ready_with_cancel(self.ready_wait.min(Duration::from_secs(20)), cancel)?;
        client.workspace_symbols_with_cancel(query, self.req_timeout, cancel)
    }

    /// Rename the symbol at 1-based `(line, col)` across the workspace. With
    /// `apply == false` only the planned edits are returned.
    pub fn rename(&self, file: &Path, line: u32, col: u32, new_name: &str, apply: bool) -> Result<RenameOutcome> {
        self.rename_with_cancel(file, line, col, new_name, apply, None)
    }

    pub fn rename_with_cancel(
        &self,
        file: &Path,
        line: u32,
        col: u32,
        new_name: &str,
        apply: bool,
        cancel: Option<&AtomicBool>,
    ) -> Result<RenameOutcome> {
        check_cancel(cancel)?;
        let (abs, client) = self.file_client(file)?;
        self.settle_cross_file(&client, &abs, cancel)?;
        let edit = client.rename_with_cancel(&abs, line, col, new_name, self.req_timeout, cancel)?;
        if edit.is_null() {
            return Err(LspError::Invalid(format!(
                "nothing to rename at {}:{line}:{col} (put line/col on an identifier)",
                abs.display()
            )));
        }
        let plan = plan_workspace_edit(&edit)?;
        let mut edits = edit_items(&plan);
        let total_edits = edits.len();
        edits.truncate(MAX_LISTED_EDITS);
        // A partial rename compiles nowhere: never write one.
        let gap = Self::cross_file_gap(&client);
        let applied = apply && gap.is_none();
        let changes = if applied {
            let changes = apply_changes(&plan, &self.edit_policy(&client, &abs))?;
            client.resync(&touched_files(&changes));
            changes
        } else {
            describe_changes(&plan)
        };
        let note = gap.map(|why| {
            format!(
                "{why}: this edit list may miss uses in other files{}; call again in a few seconds",
                if apply { ", so nothing was written" } else { "" }
            )
        });
        Ok(RenameOutcome {
            applied,
            complete: note.is_none(),
            note,
            total_edits,
            changes,
            edits,
        })
    }

    /// List the code actions (quick fixes, refactorings) available for a 1-based range.
    pub fn code_actions(&self, file: &Path, start: (u32, u32), end: (u32, u32)) -> Result<Vec<CodeActionItem>> {
        Ok(self.code_actions_with_cancel(file, start, end, None)?.0)
    }

    /// Wait (bounded) for current diagnostics: compiler quick fixes come from them, so asking
    /// earlier returns only refactorings. `false` when they were not complete in time.
    fn settle_diagnostics(&self, client: &LspClient, file: &Path, cancel: Option<&AtomicBool>) -> Result<bool> {
        self.settle(client, false, cancel)?;
        let wait = match client.kind() {
            LanguageKind::Rust => DEFAULT_RUST_DIAG_WAIT,
            LanguageKind::Cpp => DEFAULT_DIAG_WAIT,
        };
        Ok(client.diagnostics_with_cancel(file, wait, cancel)?.complete)
    }

    /// Like [`Self::code_actions`]; the flag is `false` when the file's diagnostics were still
    /// being computed, so quick fixes may be missing.
    pub fn code_actions_with_cancel(
        &self,
        file: &Path,
        start: (u32, u32),
        end: (u32, u32),
        cancel: Option<&AtomicBool>,
    ) -> Result<(Vec<CodeActionItem>, bool)> {
        check_cancel(cancel)?;
        let (abs, client) = self.file_client(file)?;
        let complete = self.settle_diagnostics(&client, &abs, cancel)?;
        let actions = client.code_actions_with_cancel(&abs, start, end, self.req_timeout, cancel)?;
        let items = actions.iter().enumerate().map(|(i, a)| describe_action(i, a)).collect();
        Ok((items, complete))
    }

    /// Apply the code action picked by `index` (from [`Self::code_actions`]) or by `title`.
    pub fn apply_code_action(
        &self,
        file: &Path,
        start: (u32, u32),
        end: (u32, u32),
        index: Option<usize>,
        title: Option<&str>,
    ) -> Result<CodeActionOutcome> {
        self.apply_code_action_with_cancel(file, start, end, index, title, None)
    }

    pub fn apply_code_action_with_cancel(
        &self,
        file: &Path,
        start: (u32, u32),
        end: (u32, u32),
        index: Option<usize>,
        title: Option<&str>,
        cancel: Option<&AtomicBool>,
    ) -> Result<CodeActionOutcome> {
        check_cancel(cancel)?;
        let (abs, client) = self.file_client(file)?;
        self.settle_diagnostics(&client, &abs, cancel)?;
        let actions = client.code_actions_with_cancel(&abs, start, end, self.req_timeout, cancel)?;
        let picked = match (index, title) {
            (Some(i), _) => actions.get(i),
            (None, Some(t)) => {
                let t_low = t.to_lowercase();
                actions
                    .iter()
                    .find(|a| action_title(a) == t)
                    .or_else(|| actions.iter().find(|a| action_title(a).to_lowercase().contains(&t_low)))
            }
            (None, None) => actions
                .iter()
                .find(|a| a.get("isPreferred").and_then(Value::as_bool) == Some(true))
                .or(if actions.len() == 1 { actions.first() } else { None }),
        };
        let Some(action) = picked else {
            let titles: Vec<String> = actions.iter().map(action_title).map(str::to_string).collect();
            return Err(LspError::Invalid(if titles.is_empty() {
                "no code actions available at this range".to_string()
            } else {
                format!(
                    "pick an action with `apply` (index) or `title`; available: {}",
                    titles
                        .iter()
                        .enumerate()
                        .map(|(i, t)| format!("[{i}] {t}"))
                        .collect::<Vec<_>>()
                        .join("; ")
                )
            }));
        };

        let title = action_title(action).to_string();
        let mut changes = Vec::new();
        let mut command_name = None;
        client.clear_applied_tracking();
        // A bare `Command` (no CodeAction literal).
        if let Some(cmd) = action.get("command").and_then(Value::as_str) {
            command_name = Some(cmd.to_string());
            client.execute_command_with_cancel(action, self.req_timeout, cancel)?;
        } else {
            let mut action = action.clone();
            if action.get("edit").is_none() && action.get("data").is_some() {
                action = client.resolve_code_action_with_cancel(&action, self.req_timeout, cancel)?;
            }
            if let Some(edit) = action.get("edit") {
                changes = apply_changes(&plan_workspace_edit(edit)?, &self.edit_policy(&client, &abs))?;
            }
            if let Some(cmd) = action.get("command").filter(|c| c.is_object()) {
                command_name = cmd.get("command").and_then(Value::as_str).map(str::to_string);
                client.execute_command_with_cancel(cmd, self.req_timeout, cancel)?;
            }
        }
        // Edits (or refusals) the server pushed back through `workspace/applyEdit`.
        let (pushed, apply_err) = client.take_applied_result();
        for ch in pushed {
            if !changes
                .iter()
                .any(|c: &FileChange| c.file == ch.file && c.kind == ch.kind)
            {
                changes.push(ch);
            }
        }
        if let Some(err) = apply_err {
            if changes.is_empty() {
                return Err(LspError::Edit(err));
            }
        }
        client.resync(&touched_files(&changes));
        Ok(CodeActionOutcome {
            title,
            applied: !changes.is_empty() || command_name.is_some(),
            changes,
            command: command_name,
        })
    }

    fn classify_file(&self, abs_file: &Path) -> Result<(LanguageKind, PathBuf)> {
        let kind = LanguageKind::from_path(abs_file).ok_or_else(|| LspError::UnsupportedFile {
            path: abs_file.to_path_buf(),
        })?;
        let default_ws = self.current_default_workspace();
        let root = discover_workspace_root(abs_file, default_ws.as_deref());
        Ok((kind, root))
    }

    fn workspace_target(
        &self,
        workspace: Option<&Path>,
        language_hint: Option<LanguageKind>,
    ) -> Result<(LanguageKind, PathBuf)> {
        let root = workspace
            .map(Path::to_path_buf)
            .or_else(|| self.current_default_workspace())
            .or_else(|| std::env::current_dir().ok())
            .ok_or_else(|| LspError::InvalidPath("cannot determine workspace directory".into()))?;
        let root = std::path::absolute(&root).unwrap_or(root);
        let root = crate::uri::on_disk_path(&root);
        let kind = language_hint
            .or_else(|| detect_workspace_language(&root))
            .ok_or_else(|| LspError::UnsupportedFile { path: root.clone() })?;
        Ok((kind, root))
    }

    fn existing_client(&self, kind: LanguageKind, root: &Path) -> Option<Arc<LspClient>> {
        let map = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        map.get(&(kind, pool_root_key(root)))
            .filter(|e| e.client.is_alive())
            .map(|e| Arc::clone(&e.client))
    }

    fn client_for(&self, kind: LanguageKind, root: &Path) -> Result<ClientLease> {
        self.evict_stale();
        let key = (kind, pool_root_key(root));
        let current_cc_dir = (kind == LanguageKind::Cpp)
            .then(|| find_compile_commands_dir(root))
            .flatten();
        let current_cc_stamp = compile_commands_stamp(current_cc_dir.as_deref());
        let mut stale_to_shutdown: Option<Arc<LspClient>> = None;
        {
            let mut map = self.clients.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = map.get(&key) {
                let cc_changed = kind == LanguageKind::Cpp
                    && (entry.compile_commands_dir != current_cc_dir
                        || entry.compile_commands_stamp != current_cc_stamp);
                if entry.client.is_alive() && !cc_changed {
                    entry.client.touch();
                    return Ok(ClientLease(Arc::clone(&entry.client)));
                }
                if cc_changed {
                    stale_to_shutdown = map.remove(&key).map(|e| e.client);
                }
            }
        }
        if let Some(old) = stale_to_shutdown {
            // Only shut down immediately if no concurrent call is still using it;
            // otherwise `LspClient::drop` shuts it down once the last lease drops.
            if Arc::strong_count(&old) == 1 {
                old.shutdown();
            }
        }
        let cmd = self.resolve_server_command(kind, root, current_cc_dir.as_deref())?;
        let client = Arc::new(LspClient::start(kind, root.to_path_buf(), &cmd, self.init_timeout)?);
        let (active, to_shutdown) = {
            let mut map = self.clients.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = map.get(&key).filter(|e| e.client.is_alive()) {
                // Another caller started a live server for the same workspace concurrently:
                // keep it and shut down our duplicate outside the lock.
                existing.client.touch();
                (Arc::clone(&existing.client), Some(client))
            } else {
                client.touch();
                let dead = map
                    .insert(
                        key,
                        PoolEntry {
                            client: Arc::clone(&client),
                            compile_commands_dir: current_cc_dir,
                            compile_commands_stamp: current_cc_stamp,
                        },
                    )
                    .map(|e| e.client);
                (client, dead)
            }
        };
        if let Some(old) = to_shutdown {
            if Arc::strong_count(&old) == 1 {
                old.shutdown();
            }
        }
        Ok(ClientLease(active))
    }

    fn resolve_server_command(&self, kind: LanguageKind, _root: &Path, cc_dir: Option<&Path>) -> Result<ServerCommand> {
        if let Some(over) = self.overrides.get(&kind) {
            return Ok(over.clone());
        }
        let tool_name = kind.server_tool();
        let mut from_anvil = false;
        let program = if let Some(p) = managed_tool(tool_name).and_then(|t| find_real_tool(&self.layout, t)) {
            from_anvil = true;
            p
        } else {
            find_on_path(tool_name).ok_or_else(|| LspError::ServerNotFound {
                server: tool_name.to_string(),
            })?
        };

        let mut args = Vec::new();
        if kind == LanguageKind::Cpp {
            args.push("--background-index".to_string());
            if let Some(cc_dir) = cc_dir {
                args.push(format!("--compile-commands-dir={}", cc_dir.display()));
            }
        }

        let mut env = ToolEnv::for_layout(&self.layout).vars;
        if kind == LanguageKind::Rust && from_anvil {
            if let Some((k, v)) = cargo_offline_env(&self.layout, &[std::ffi::OsString::from("metadata")]) {
                env.push((k, v));
            }
        }
        Ok(ServerCommand { program, args, env })
    }
}

impl Drop for LspPool {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}

/// Case- and separator-normalized key for workspace roots on Windows so `C:/Proj` and
/// `c:\proj\` reuse the same language server instance instead of spawning duplicates.
fn pool_root_key(root: &Path) -> String {
    let resolved = std::fs::canonicalize(root)
        .or_else(|_| std::path::absolute(root))
        .unwrap_or_else(|_| root.to_path_buf());
    let text = resolved.display().to_string().replace('/', "\\");
    let text = if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else {
        text.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(text)
    };
    text.trim_end_matches('\\').to_lowercase()
}

fn check_cancel(cancel: Option<&AtomicBool>) -> Result<()> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(LspError::Cancelled);
    }
    Ok(())
}

fn resolve_file(file: &Path, default_workspace: Option<&Path>) -> Result<PathBuf> {
    let candidate = if file.is_absolute() {
        crate::uri::clean_lexical(file)
    } else if let Some(ws) = default_workspace {
        crate::uri::clean_lexical(&ws.join(file))
    } else {
        std::path::absolute(file)
            .map(|p| crate::uri::clean_lexical(&p))
            .map_err(|e| LspError::InvalidPath(format!("{}: {e}", file.display())))?
    };
    if !candidate.is_file() {
        return Err(LspError::InvalidPath(format!(
            "file does not exist: {}",
            candidate.display()
        )));
    }
    // rust-analyzer's VFS is case-sensitive: `SRC\MAIN.RS` would be a detached copy of
    // `src\main.rs` for the whole session, so the on-disk spelling is used.
    Ok(crate::uri::on_disk_path(&candidate))
}

fn detect_workspace_language(root: &Path) -> Option<LanguageKind> {
    if root.join("Cargo.toml").is_file() {
        return Some(LanguageKind::Rust);
    }
    if root.join("CMakeLists.txt").is_file()
        || root.join("compile_commands.json").is_file()
        || root.join(".clangd").is_file()
        || root.join("Makefile").is_file()
        || find_compile_commands_dir(root).is_some()
    {
        return Some(LanguageKind::Cpp);
    }
    None
}

/// First existing source file listed in the workspace's `compile_commands.json`
/// (`file` resolved against the entry's `directory`).
fn first_compile_db_source(root: &Path) -> Option<PathBuf> {
    let db = find_compile_commands_dir(root)?.join("compile_commands.json");
    let entries: Value = serde_json::from_str(&std::fs::read_to_string(db).ok()?).ok()?;
    entries.as_array()?.iter().find_map(|e| {
        let file = Path::new(e.get("file")?.as_str()?);
        let path = if file.is_absolute() {
            file.to_path_buf()
        } else {
            Path::new(e.get("directory")?.as_str()?).join(file)
        };
        path.is_file().then_some(path)
    })
}

fn find_on_path(tool: &str) -> Option<PathBuf> {
    let name = format!("{tool}{}", std::env::consts::EXE_SUFFIX);
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(&name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_compile_db_source_resolves_relative_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("build")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src").join("b.cpp"), "int b;").unwrap();
        let db = serde_json::json!([
            { "directory": root.join("build"), "file": "../src/missing.cpp", "command": "clang++" },
            { "directory": root, "file": "src/b.cpp", "command": "clang++" },
        ]);
        std::fs::write(root.join("build").join("compile_commands.json"), db.to_string()).unwrap();
        assert_eq!(first_compile_db_source(root), Some(root.join("src/b.cpp")));
        assert_eq!(first_compile_db_source(&root.join("src")), None);
    }

    #[test]
    fn pool_root_key_unifies_windows_spellings() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().join("MyProj");
        std::fs::create_dir_all(&proj).unwrap();
        let slash = PathBuf::from(proj.display().to_string().replace('\\', "/"));
        let lower = PathBuf::from(proj.display().to_string().to_lowercase());
        let trailing = PathBuf::from(format!("{}\\", proj.display()));
        assert_eq!(pool_root_key(&proj), pool_root_key(&slash));
        assert_eq!(pool_root_key(&proj), pool_root_key(&lower));
        assert_eq!(pool_root_key(&proj), pool_root_key(&trailing));
    }

    #[test]
    fn detects_makefile_and_build_san_cpp_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let mk = tmp.path().join("mkproj");
        std::fs::create_dir_all(&mk).unwrap();
        std::fs::write(mk.join("Makefile"), "all:\n\t@echo ok\n").unwrap();
        assert_eq!(detect_workspace_language(&mk), Some(LanguageKind::Cpp));

        let san = tmp.path().join("sanproj");
        std::fs::create_dir_all(san.join("build-san")).unwrap();
        std::fs::write(san.join("build-san").join("compile_commands.json"), "[]").unwrap();
        assert_eq!(find_compile_commands_dir(&san), Some(san.join("build-san")));
        assert_eq!(detect_workspace_language(&san), Some(LanguageKind::Cpp));
    }

    #[test]
    fn rust_analyzer_gets_cargo_net_offline_when_offline_cache_active() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = InstallLayout::new(tmp.path().join("anvil"));
        let ra = layout
            .toolchain_dir("rust")
            .join("bin")
            .join(format!("rust-analyzer{}", std::env::consts::EXE_SUFFIX));
        std::fs::create_dir_all(ra.parent().unwrap()).unwrap();
        std::fs::write(&ra, b"").unwrap();
        let cache_dir = layout.root().join("cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let status_file = cache_dir.join("net-status");
        std::fs::write(&status_file, format!("offline {now}")).unwrap();

        let pool = LspPool::new(layout.clone(), None);
        if std::env::var_os("CARGO_NET_OFFLINE").is_none() && std::env::var_os("ANVIL_OFFLINE").is_none() {
            let cmd = pool
                .resolve_server_command(LanguageKind::Rust, tmp.path(), None)
                .unwrap();
            assert!(
                cmd.env.iter().any(|(k, v)| k == "CARGO_NET_OFFLINE" && v == "true"),
                "expected CARGO_NET_OFFLINE=true for offline rust-analyzer: {:?}",
                cmd.env
            );
            std::fs::write(&status_file, format!("online {now}")).unwrap();
            let cmd = pool
                .resolve_server_command(LanguageKind::Rust, tmp.path(), None)
                .unwrap();
            assert!(
                !cmd.env.iter().any(|(k, _)| k == "CARGO_NET_OFFLINE"),
                "online rust-analyzer must not force CARGO_NET_OFFLINE: {:?}",
                cmd.env
            );
        }
    }

    #[test]
    fn set_roots_updates_default_workspace_and_falls_back_when_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let init = tmp.path().join("init");
        let r1 = tmp.path().join("r1");
        let r2 = tmp.path().join("r2");
        let pool = LspPool::new(InstallLayout::new(tmp.path().join("anvil")), Some(init.clone()));
        assert_eq!(pool.current_default_workspace(), Some(init.clone()));
        pool.set_roots(vec![r1.clone(), r2.clone()], Some(init.clone()));
        assert_eq!(pool.current_default_workspace(), Some(r1));
        pool.set_roots(Vec::new(), Some(init.clone()));
        assert_eq!(pool.current_default_workspace(), Some(init));
    }
}
