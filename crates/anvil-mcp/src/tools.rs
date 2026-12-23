//! MCP tool catalogue and execution dispatcher.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};
use std::time::Duration;

use anvil_agents::skills as agent_skills;
use anvil_core::{EnvMode, InstallLayout};
use anvil_env::doctor::{run_doctor, DoctorOptions};
use anvil_lsp::{
    attach_location_snippets, identifier_at, is_code_position, mentions_outside_code, read_line_snippet,
    resolve_symbol_column, CallDirection, LanguageKind, LspPool,
};

use crate::diag::is_toolchain_header;
use serde_json::{json, Value};

use crate::toolchain::{
    configured_build_type, list_cached_crates, run_cargo, run_cc_build, run_cc_lint_format, run_cc_test, run_debug,
    run_program, CallContext, CargoRequest, CcBuildRequest, CcLintFormatRequest, CcTestRequest, DebugRequest,
    ProgramRequest,
};

const MAX_REFS: usize = 100;
/// Errors, and warnings or hints, that `lsp_diagnostics` returns per file.
const MAX_LSP_ERRORS: usize = 40;
const MAX_LSP_WARNINGS: usize = 20;
/// Warnings shown of one code when there are more than [`MAX_LSP_WARNINGS`].
/// Comment and string mentions listed after a rename.
const MAX_LEFT_MENTIONS: usize = 8;
const MAX_INTERNAL_NOTES: usize = 2;
const LSP_EXAMPLES_PER_CODE: usize = 5;
/// Diagnostics per file with `verbose: true`.
const MAX_VERBOSE_LSP_DIAGNOSTICS: usize = 200;
/// Workspace symbol search results kept (ranked best first).
const MAX_WORKSPACE_SYMBOLS: usize = 50;
/// Default byte cap on `rust-analyzer/expandMacro` output (full output with `verbose: true`).
const MAX_MACRO_EXPANSION_BYTES: usize = 16_000;

/// Number of tools [`ToolRegistry::list_tools`] returns. Tests in other crates compare against it,
/// so adding or removing a tool changes only this number (a unit test below checks it).
pub const TOOL_COUNT: usize = 20;

struct RankedSymbols {
    symbols: Vec<anvil_lsp::SymbolItem>,
    /// Matches outside the workspace that were left out.
    external_omitted: usize,
}

/// Lower-case, backslash-separated, no `\\?\` prefix: for prefix comparisons on Windows.
fn path_key(p: &Path) -> String {
    let s = p.display().to_string().replace('/', "\\");
    let s = if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else {
        s.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(s)
    };
    s.trim_end_matches('\\').to_lowercase()
}

/// Order workspace symbol matches: symbols defined inside `workspace` first, then by
/// how well the name matches (`exact` > prefix > substring > fuzzy). Matches outside
/// the workspace (libc++ headers, dependencies) are dropped when the workspace has
/// matches of its own, unless `include_external`.
fn rank_workspace_symbols(
    symbols: Vec<anvil_lsp::SymbolItem>,
    query: &str,
    workspace: &Path,
    include_external: bool,
) -> RankedSymbols {
    let mut ws = path_key(workspace);
    if !ws.ends_with('\\') {
        ws.push('\\');
    }
    let q = query.to_lowercase();
    let in_ws = |s: &anvil_lsp::SymbolItem| s.file.as_deref().is_some_and(|f| path_key(f).starts_with(&ws));
    let name_rank = |s: &anvil_lsp::SymbolItem| {
        let n = s.name.to_lowercase();
        if q.is_empty() || n == q {
            0
        } else if n.starts_with(&q) {
            1
        } else if n.contains(&q) {
            2
        } else {
            3
        }
    };
    let mut keyed: Vec<(bool, u8, anvil_lsp::SymbolItem)> =
        symbols.into_iter().map(|s| (!in_ws(&s), name_rank(&s), s)).collect();
    keyed.sort_by_key(|(external, rank, _)| (*external, *rank));
    let has_internal = keyed.iter().any(|(external, _, _)| !external);
    let mut external_omitted = 0;
    if has_internal && !include_external {
        let before = keyed.len();
        keyed.retain(|(external, _, _)| !external);
        external_omitted = before - keyed.len();
    }
    RankedSymbols {
        symbols: keyed.into_iter().map(|(_, _, s)| s).collect(),
        external_omitted,
    }
}

pub struct ToolCallOutcome {
    pub payload: Value,
    pub is_error: bool,
}

impl ToolCallOutcome {
    fn ok(payload: Value) -> Self {
        Self {
            payload,
            is_error: false,
        }
    }

    pub(crate) fn err(message: impl Into<String>) -> Self {
        let message = message.into();
        Self {
            payload: json!({ "ok": false, "error": message }),
            is_error: true,
        }
    }

    fn report<T: serde::Serialize>(ok: bool, report: &T) -> Self {
        Self {
            is_error: !ok,
            payload: serde_json::to_value(report).expect("report serializes"),
        }
    }
}

/// Holds Anvil layout, workspace default, active MCP client roots, and the live LSP pool shared across MCP calls.
pub struct ToolRegistry {
    layout: InstallLayout,
    initial_workspace: PathBuf,
    roots: RwLock<Vec<PathBuf>>,
    env_mode: EnvMode,
    lsp: LspPool,
    /// Declared parameters per tool, built once from `list_tools`.
    params: OnceLock<BTreeMap<String, ToolParams>>,
}

/// Parameters declared in a tool's `inputSchema`, in schema order.
struct ToolParams {
    names: Vec<String>,
    required: Vec<String>,
    /// Each declared property's schema (`type`, `enum`, `minimum`, `items`, ...).
    properties: serde_json::Map<String, Value>,
}

/// Array parameters whose items are whole values: a single string is accepted as a one-item
/// list (README documents it). `args` and `extra_args` stay strict because a string such as
/// `"--release -p app"` cannot be split safely.
const SINGLE_STRING_LISTS: &[&str] = &["files", "breakpoints", "commands", "sanitizers"];

/// Enum parameters whose handlers also accept aliases (`callers`, `c++`, `Rust`) and reject
/// unknown values themselves, so `check_params` does not enforce their `enum`.
const ENUM_WITH_ALIASES: &[&str] = &["direction", "language"];

/// Integer parameters the tools clamp, with the accepted range. A clamped value is reported
/// in the payload `warnings`.
const CLAMPED_INTEGERS: &[(&str, i64, i64)] = &[("timeout_secs", 1, 1800), ("wait_ms", 50, 120_000)];

/// MCP tool annotations (spec 2025-03-26+): hints for clients deciding what needs confirmation.
fn annotations(title: &str, read_only: bool, destructive: bool, idempotent: bool) -> Value {
    json!({
        "title": title,
        "readOnlyHint": read_only,
        "destructiveHint": destructive,
        "idempotentHint": idempotent,
        "openWorldHint": false
    })
}

const VERBOSE_PROP: &str = "More raw stdout/stderr.";
const MODE_PROP: &str = "check = only report; fix = rewrite the files.";
/// One topic per embedded guide; a unit test keeps it in sync with `agent_skills::managed_names()`.
const GUIDE_READ_DESC: &str = "Read a built-in Anvil guide (same content as synced skills; skip if already loaded): anvil-toolkit (setup/MCP), rust-systems (Rust), c-modern (C), cpp-modern (C++), cmake-ninja-debug (CMake/Ninja/LLDB).";

/// What `lsp_diagnostics` shows of one file.
struct LspListing {
    shown: Vec<anvil_lsp::DiagnosticItem>,
    omitted: usize,
    /// All warnings by code, when some were left out.
    warnings_by_code: BTreeMap<String, usize>,
}

impl LspListing {
    fn count(&self) -> usize {
        self.shown.len() + self.omitted
    }

    fn describe_omitted(&self, payload: &mut Value) {
        if self.omitted > 0 {
            payload["omitted"] = json!(self.omitted);
        }
        if !self.warnings_by_code.is_empty() {
            payload["warnings_by_code"] = json!(self.warnings_by_code);
        }
    }
}

/// Leave out what only an editor needs: rust-analyzer repeats every note of a diagnostic as a
/// separate `hint` pointing back to it, and the parent already lists them in `related`.
/// A long list keeps its errors and a few examples of every other code.
fn compact_lsp_diagnostics(mut items: Vec<anvil_lsp::DiagnosticItem>, verbose: bool) -> LspListing {
    // Both point at the diagnostic they repeat; the second one comes from errors inside a macro call.
    let points_back = |r: &String| r.ends_with(": original diagnostic") || r.ends_with(": Exact error occurred here");
    items.retain(|d| !(d.severity == "hint" && d.related.iter().any(points_back)));
    for d in &mut items {
        // Where in `std`'s own macros (`println!`) the error passed through.
        d.related.retain(|r| {
            let in_std = r.replace('\\', "/").contains("/rustlib/src/rust/library/");
            !(in_std
                && (r.ends_with(": Actual error occurred here")
                    || r.ends_with(": Error originated from macro call here")))
        });
        if !verbose {
            // clangd lists every overload it tried inside libc++.
            let mut internal = 0;
            d.related.retain(|r| {
                internal += usize::from(is_toolchain_header(r));
                !is_toolchain_header(r) || internal <= MAX_INTERNAL_NOTES
            });
            if internal > MAX_INTERNAL_NOTES {
                let omitted = internal - MAX_INTERNAL_NOTES;
                d.related
                    .push(format!("({omitted} notes about toolchain internals omitted)"));
            }
        }
    }
    let total = items.len();
    let mut warnings_by_code = BTreeMap::new();
    for d in items.iter().filter(|d| d.severity == "warning") {
        *warnings_by_code
            .entry(d.code.clone().unwrap_or_else(|| "other".into()))
            .or_insert(0) += 1;
    }
    let (mut errors, mut others): (Vec<_>, Vec<_>) = items.into_iter().partition(|d| d.severity == "error");
    if verbose {
        errors.truncate(MAX_VERBOSE_LSP_DIAGNOSTICS);
        others.truncate(MAX_VERBOSE_LSP_DIAGNOSTICS - errors.len());
    } else {
        errors.truncate(MAX_LSP_ERRORS);
        if others.len() > MAX_LSP_WARNINGS {
            others.sort_by_key(|d| d.severity != "warning");
            let mut seen: BTreeMap<(String, Option<String>), usize> = BTreeMap::new();
            others.retain(|d| {
                let nth = seen.entry((d.severity.clone(), d.code.clone())).or_insert(0);
                *nth += 1;
                *nth <= LSP_EXAMPLES_PER_CODE
            });
            others.truncate(MAX_LSP_WARNINGS);
        }
    }
    errors.append(&mut others);
    let omitted = total - errors.len();
    if omitted == 0 {
        warnings_by_code.clear();
    }
    LspListing {
        shown: errors,
        omitted,
        warnings_by_code,
    }
}

fn env_prop() -> Value {
    json!({
        "type": "object",
        "additionalProperties": { "type": "string" },
        "description": "Extra env vars (e.g. RUST_BACKTRACE, ASAN_OPTIONS)."
    })
}

fn position_props() -> Value {
    json!({
        "file": { "type": "string", "description": "Source file path." },
        "line": { "type": "integer", "minimum": 1, "description": "1-based line." },
        "col": { "type": "integer", "minimum": 1, "description": "1-based col (omit if `symbol` set)." },
        "symbol": { "type": "string", "description": "Identifier on `line` (skips strings/comments; replaces `col`)." },
        "occurrence": { "type": "integer", "minimum": 1, "description": "1-based match index for `symbol` (1)." }
    })
}

fn with_props(mut base: Value, extra: Value) -> Value {
    if let (Some(b), Some(e)) = (base.as_object_mut(), extra.as_object()) {
        for (k, v) in e {
            b.insert(k.clone(), v.clone());
        }
    }
    base
}

impl ToolRegistry {
    pub fn new(layout: InstallLayout, default_workspace: PathBuf, env_mode: EnvMode) -> Self {
        let lsp = LspPool::new(layout.clone(), Some(default_workspace.clone()));
        Self {
            layout,
            initial_workspace: default_workspace,
            roots: RwLock::new(Vec::new()),
            env_mode,
            lsp,
            params: OnceLock::new(),
        }
    }

    /// Update active client workspace roots (from MCP `roots/list`).
    /// The first root becomes the default workspace when non-empty.
    pub fn set_roots(&self, roots: Vec<PathBuf>) {
        let cleaned: Vec<PathBuf> = roots.into_iter().map(|p| clean_path(&p)).collect();
        self.lsp
            .set_roots(cleaned.clone(), Some(self.initial_workspace.clone()));
        if let Ok(mut guard) = self.roots.write() {
            *guard = cleaned;
        }
    }

    /// Current default workspace: first MCP client root if any, else the initial startup workspace.
    pub fn default_workspace(&self) -> PathBuf {
        self.roots
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .first()
            .cloned()
            .unwrap_or_else(|| self.initial_workspace.clone())
    }

    pub fn shutdown(&self) {
        self.lsp.shutdown_all();
    }

    pub fn has_active_lsp(&self) -> bool {
        self.lsp.has_active_clients()
    }

    pub fn lsp_idle_timeout(&self) -> Duration {
        self.lsp.idle_timeout()
    }

    pub fn evict_stale_lsp(&self) {
        self.lsp.evict_stale_background();
    }

    /// True when this tool call is pure read-only and safe to execute concurrently
    /// with other read-only calls on the MCP transport.
    pub fn is_concurrent_read_only(&self, name: &str, args: &Value) -> bool {
        match name {
            // Smoke tests compile and run programs: a FIFO barrier like the build tools.
            "anvil_doctor" => bool_arg(args, "smoke_test") != Some(true),
            "lsp_diagnostics"
            | "lsp_hover"
            | "lsp_definition"
            | "lsp_implementation"
            | "lsp_type_definition"
            | "lsp_references"
            | "lsp_symbols"
            | "lsp_call_hierarchy"
            | "guide_list"
            | "guide_read" => true,
            "rust_cargo" => str_arg(args, "action") == Some("cached_crates"),
            "lsp_rename" => bool_arg(args, "apply") == Some(false),
            "lsp_code_actions" => args.get("apply").is_none_or(Value::is_null) && str_arg(args, "title").is_none(),
            _ => false,
        }
    }

    /// MCP `tools/list` schema definitions — concise and explicit so even small models pick accurately.
    pub fn list_tools(&self) -> Vec<Value> {
        let guides = agent_skills::managed_names();
        vec![
            json!({
                "name": "anvil_doctor",
                "description": "Check toolchains, Windows settings (long paths, dev mode, disk, PATH) and agents; optional smoke tests.",
                "annotations": annotations("Anvil doctor", true, false, true),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "smoke_test": { "type": "boolean", "description": "Compile+run C/C++/Rust smoke tests on clean PATH." },
                        "verbose": { "type": "boolean", "description": "Full tool versions/paths and agent configs." }
                    }
                }
            }),
            json!({
                "name": "rust_cargo",
                "description": "Run Cargo (offline gnullvm/UCRT). Returns summary, diagnostics (errors first, notes/fixes), tests, output/executables, CRT-mix/lock/linker hints.",
                "annotations": annotations("Cargo", false, true, false),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": ["check", "build", "test", "clippy", "clippy_fix", "doc", "fmt_check", "fmt", "clean", "cached_crates"],
                            "description": "Action (`doc` uses --no-deps; `fmt`/`clippy_fix` write; `clean` first stops the rust-analyzer locking `target`; `cached_crates` lists offline cache, `package` filters)."
                        },
                        "workspace": { "type": "string", "description": "Dir with Cargo.toml." },
                        "release": { "type": "boolean", "description": "Pass --release." },
                        "package": { "type": "string", "description": "-p <package>." },
                        "test_filter": { "type": "string", "description": "Test filter." },
                        "extra_args": { "type": "array", "items": { "type": "string" }, "description": "Extra args." },
                        "env": env_prop(),
                        "timeout_secs": { "type": "integer", "description": "Timeout s (180)." },
                        "verbose": { "type": "boolean", "description": VERBOSE_PROP }
                    },
                    "required": ["action"]
                }
            }),
            json!({
                "name": "cc_build",
                "description": "Build C/C++/NASM: `files`/`file` for direct Clang/NASM (`win64`, output alongside the source file), or omit for CMake+Ninja (emits compile_commands.json, auto-refreshes clangd) or `Makefile` (`mingw32-make`). Standalone .exe + -g; warns on DLL/CRT-mix/locks/MSVC .lib.",
                "annotations": annotations("Build C/C++/NASM", false, false, true),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "workspace": { "type": "string", "description": "Project root." },
                        "files": { "type": "array", "items": { "type": "string" }, "description": "Sources for direct Clang/NASM build." },
                        "file": { "type": "string", "description": "Single source (alias)." },
                        "output": { "type": "string", "description": "Output path (default `<stem>.exe` alongside the source file)." },
                        "sanitizers": { "type": "array", "items": { "type": "string" }, "description": "Sanitizers (address, undefined); CMake uses build-san/ and disables -static." },
                        "build_dir": { "type": "string", "description": "CMake build dir ('build' or 'build-san')." },
                        "build_type": { "type": "string", "description": "CMAKE_BUILD_TYPE ('Debug')." },
                        "target": { "type": "string", "description": "CMake/Make target." },
                        "static_link": { "type": "boolean", "description": "-static (auto: C++/fresh CMake; off for sanitizers/DLLs; false = dynamic libc++)." },
                        "reconfigure": { "type": "boolean", "description": "Force CMake reconfigure (false)." },
                        "extra_args": { "type": "array", "items": { "type": "string" }, "description": "Extra flags." },
                        "env": env_prop(),
                        "timeout_secs": { "type": "integer", "description": "Timeout s (180)." },
                        "verbose": { "type": "boolean", "description": VERBOSE_PROP }
                    }
                }
            }),
            json!({
                "name": "cc_test",
                "description": "Build CMake project and run CTest (--output-on-failure). Returns tests and diagnostics.",
                "annotations": annotations("Test C/C++ (CTest)", false, false, false),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "workspace": { "type": "string", "description": "Project root." },
                        "sanitizers": { "type": "array", "items": { "type": "string" }, "description": "Sanitizers (address, undefined)." },
                        "build_dir": { "type": "string", "description": "CMake build dir ('build' or 'build-san')." },
                        "build_type": { "type": "string", "description": "CMAKE_BUILD_TYPE ('Debug')." },
                        "filter": { "type": "string", "description": "Regex (ctest -R)." },
                        "build": { "type": "boolean", "description": "Build first (true)." },
                        "static_link": { "type": "boolean", "description": "Same as cc_build." },
                        "reconfigure": { "type": "boolean", "description": "Force CMake reconfigure (false)." },
                        "extra_args": { "type": "array", "items": { "type": "string" }, "description": "Extra CMake flags." },
                        "env": env_prop(),
                        "timeout_secs": { "type": "integer", "description": "Timeout s/step (180)." },
                        "verbose": { "type": "boolean", "description": VERBOSE_PROP }
                    }
                }
            }),
            json!({
                "name": "cc_lint",
                "description": "Find likely bugs and bad practices in C/C++ with clang-tidy (mode=fix applies fixes). Default checks (analyzer, bugprone, performance, portability) without .clang-tidy; auto-finds compile_commands.json.",
                "annotations": annotations("Lint C/C++ (clang-tidy)", false, true, true),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "mode": { "type": "string", "enum": ["check", "fix"], "description": MODE_PROP },
                        "files": { "type": "array", "items": { "type": "string" }, "description": "Source files." },
                        "file": { "type": "string", "description": "Single source (alias)." },
                        "workspace": { "type": "string", "description": "Working dir." },
                        "build_dir": { "type": "string", "description": "Dir with compile_commands.json." },
                        "timeout_secs": { "type": "integer", "description": "Timeout s (120)." },
                        "verbose": { "type": "boolean", "description": VERBOSE_PROP }
                    },
                    "required": ["mode"]
                }
            }),
            json!({
                "name": "cc_format",
                "description": "Check or fix C/C++ formatting (indentation, spacing, line breaks) with clang-format; mode=fix reformats.",
                "annotations": annotations("Format C/C++ (clang-format)", false, true, true),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "mode": { "type": "string", "enum": ["check", "fix"], "description": MODE_PROP },
                        "files": { "type": "array", "items": { "type": "string" }, "description": "Source files." },
                        "file": { "type": "string", "description": "Single source (alias)." },
                        "workspace": { "type": "string", "description": "Working dir." },
                        "timeout_secs": { "type": "integer", "description": "Timeout s (120)." },
                        "verbose": { "type": "boolean", "description": VERBOSE_PROP }
                    },
                    "required": ["mode"]
                }
            }),
            json!({
                "name": "run_program",
                "description": "Run a built .exe normally: exit_code, stdout/stderr, ASan/UBSan summary, crash decode, missing_dlls, CRT-mix warnings. To find where it crashes or stop at breakpoints, use debug_run.",
                "annotations": annotations("Run program", false, true, false),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "program": { "type": "string", "description": "Exe path (.exe optional)." },
                        "args": { "type": "array", "items": { "type": "string" }, "description": "Arguments." },
                        "workspace": { "type": "string", "description": "Working dir." },
                        "stdin": { "type": "string", "description": "Stdin text." },
                        "env": env_prop(),
                        "timeout_secs": { "type": "integer", "description": "Timeout s (30)." },
                        "anvil_env": { "type": "boolean", "description": "Add Anvil DLLs to PATH (false)." },
                        "verbose": { "type": "boolean", "description": VERBOSE_PROP }
                    },
                    "required": ["program"]
                }
            }),
            json!({
                "name": "debug_run",
                "description": "Debug an .exe under LLDB (batch): find where it crashes or stop at breakpoints. Returns state, backtrace, user-frame variables, program_output, unresolved_breakpoints.",
                "annotations": annotations("Debug with LLDB", false, true, false),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "program": { "type": "string", "description": "Exe path (.exe optional)." },
                        "args": { "type": "array", "items": { "type": "string" }, "description": "Arguments." },
                        "workspace": { "type": "string", "description": "Working dir." },
                        "stdin": { "type": "string", "description": "Stdin text." },
                        "env": env_prop(),
                        "breakpoints": { "type": "array", "items": { "type": "string" }, "description": "`file:line` or func, optional `ignore N` and/or `if expr`." },
                        "commands": { "type": "array", "items": { "type": "string" }, "description": "Extra LLDB commands at stop." },
                        "timeout_secs": { "type": "integer", "description": "Timeout s (60)." },
                        "verbose": { "type": "boolean", "description": "Full transcript." }
                    },
                    "required": ["program"]
                }
            }),
            json!({
                "name": "lsp_diagnostics",
                "description": "Current compiler errors/warnings (1-based) for Rust/C/C++ `file` or batch `files` from the language server, without building. For an automatic fix use lsp_code_actions. Call again if `complete: false`.",
                "annotations": annotations("LSP diagnostics", true, false, true),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "file": { "type": "string", "description": "Source/header path." },
                        "files": { "type": "array", "items": { "type": "string" }, "description": "Multiple files (batch)." },
                        "wait_ms": { "type": "integer", "description": "Wait budget ms (15000 Rust, 8000 C/C++)." },
                        "verbose": { "type": "boolean", "description": "List up to 200." }
                    }
                }
            }),
            json!({
                "name": "lsp_hover",
                "description": "Type, signature and docs of the symbol at 1-based (line, col or symbol); use it to see what type something has. `expand_macro: true` on a Rust macro/derive expands it.",
                "annotations": annotations("LSP hover", true, false, true),
                "inputSchema": {
                    "type": "object",
                    "properties": with_props(position_props(), json!({
                        "expand_macro": { "type": "boolean", "description": "Expand the Rust macro instead of hover (false)." },
                        "verbose": { "type": "boolean", "description": "Full macro expansion when expand_macro is true." }
                    })),
                    "required": ["file", "line"]
                }
            }),
            json!({
                "name": "lsp_definition",
                "description": "Go to definition at 1-based (line, col or symbol) with source snippets.",
                "annotations": annotations("LSP go to definition", true, false, true),
                "inputSchema": { "type": "object", "properties": position_props(), "required": ["file", "line"] }
            }),
            json!({
                "name": "lsp_implementation",
                "description": "Find concrete trait/virtual implementations at 1-based (line, col or symbol) with snippets.",
                "annotations": annotations("LSP implementations", true, false, true),
                "inputSchema": { "type": "object", "properties": position_props(), "required": ["file", "line"] }
            }),
            json!({
                "name": "lsp_type_definition",
                "description": "Jump to the source where the type of a variable/expression is defined, at 1-based (line, col or symbol), with snippets. To just see the type, use lsp_hover.",
                "annotations": annotations("LSP type definition", true, false, true),
                "inputSchema": { "type": "object", "properties": position_props(), "required": ["file", "line"] }
            }),
            json!({
                "name": "lsp_references",
                "description": "Find all references at 1-based (line, col or symbol) with source snippets.",
                "annotations": annotations("LSP references", true, false, true),
                "inputSchema": {
                    "type": "object",
                    "properties": with_props(position_props(), json!({
                        "include_declaration": { "type": "boolean", "description": "Include declaration (true)." }
                    })),
                    "required": ["file", "line"]
                }
            }),
            json!({
                "name": "lsp_call_hierarchy",
                "description": "Incoming callers and/or outgoing callees at 1-based (line, col or symbol) with snippets (externals omitted unless `include_external: true`).",
                "annotations": annotations("LSP call hierarchy", true, false, true),
                "inputSchema": {
                    "type": "object",
                    "properties": with_props(position_props(), json!({
                        "direction": { "type": "string", "enum": ["incoming", "outgoing", "both"], "description": "Direction ('incoming')." },
                        "include_external": { "type": "boolean", "description": "Include stdlib/dep calls (false)." }
                    })),
                    "required": ["file", "line"]
                }
            }),
            json!({
                "name": "lsp_symbols",
                "description": "Document symbols (`file`) or workspace search (`query`; project ranked first, externals omitted unless `include_external: true`).",
                "annotations": annotations("LSP symbols", true, false, true),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "file": { "type": "string", "description": "File for document symbols." },
                        "query": { "type": "string", "description": "Workspace symbol query." },
                        "workspace": { "type": "string", "description": "Workspace dir." },
                        "language": { "type": "string", "enum": ["rust", "c", "cpp"], "description": "Language hint." },
                        "include_external": { "type": "boolean", "description": "Include external headers/deps (false)." }
                    }
                }
            }),
            json!({
                "name": "lsp_rename",
                "description": "Semantic rename at 1-based (line, col or symbol) across project (apply=false previews). Refuses edits outside project or while indexing.",
                "annotations": annotations("LSP rename", false, true, false),
                "inputSchema": {
                    "type": "object",
                    "properties": with_props(position_props(), json!({
                        "new_name": { "type": "string", "description": "New identifier." },
                        "apply": { "type": "boolean", "description": "Write edits (true); false previews." },
                        "verbose": { "type": "boolean", "description": "Include individual edits after apply (false)." }
                    })),
                    "required": ["file", "line", "new_name"]
                }
            }),
            json!({
                "name": "lsp_code_actions",
                "description": "Automatic quick fixes/refactorings for an error, warning or code at 1-based (line, col or symbol) / range; apply one with `apply` (index) or `title`.",
                "annotations": annotations("LSP code actions", false, true, false),
                "inputSchema": {
                    "type": "object",
                    "properties": with_props(position_props(), json!({
                        "end_line": { "type": "integer", "minimum": 1, "description": "1-based end line." },
                        "end_col": { "type": "integer", "minimum": 1, "description": "1-based end col (exclusive)." },
                        "apply": { "type": "integer", "minimum": 0, "description": "Action index." },
                        "title": { "type": "string", "description": "Action title (exact or substring)." }
                    })),
                    "required": ["file", "line"]
                }
            }),
            json!({
                "name": "guide_list",
                "description": format!("List the built-in Anvil coding guides ({}).", guides.join(", ")),
                "annotations": annotations("List guides", true, false, true),
                "inputSchema": { "type": "object", "properties": {} }
            }),
            json!({
                "name": "guide_read",
                "description": GUIDE_READ_DESC,
                "annotations": annotations("Read guide", true, false, true),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "name": { "type": "string", "enum": guides, "description": "Guide name." }
                    },
                    "required": ["name"]
                }
            }),
        ]
    }

    /// Execute a tool without cancellation or progress reporting.
    pub fn call_tool(&self, name: &str, args: &Value) -> ToolCallOutcome {
        self.call_tool_with(name, args, &CallContext::default())
    }

    /// Execute a tool; `ctx` carries cancellation and progress from the MCP request.
    pub fn call_tool_with(&self, name: &str, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        if let Err(e) = self
            .check_params(name, args)
            .and_then(|()| self.check_workspace_arg(args))
        {
            return ToolCallOutcome::err(e);
        }
        let mut ctx = ctx.clone();
        ctx.verbose = bool_arg(args, "verbose").unwrap_or(false);
        let mut outcome = self.dispatch_tool(name, args, &ctx);
        let clamped = clamp_warnings(args);
        if let (false, Some(payload)) = (clamped.is_empty(), outcome.payload.as_object_mut()) {
            match payload.get_mut("warnings").and_then(Value::as_array_mut) {
                Some(list) => list.extend(clamped.into_iter().map(Value::String)),
                None => {
                    payload.insert("warnings".into(), json!(clamped));
                }
            }
        }
        outcome
    }

    fn dispatch_tool(&self, name: &str, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        match name {
            "anvil_doctor" => self.call_doctor(args, ctx),
            "rust_cargo" => self.call_rust_cargo(args, ctx),
            "cc_build" => self.call_cc_build(args, ctx),
            "cc_test" => self.call_cc_test(args, ctx),
            "cc_lint" => self.call_cc_lint_format("clang-tidy", args, ctx),
            "cc_format" => self.call_cc_lint_format("clang-format", args, ctx),
            "run_program" => self.call_run_program(args, ctx),
            "debug_run" => self.call_debug_run(args, ctx),
            "lsp_diagnostics" => self.call_lsp_diagnostics(args, ctx),
            "lsp_hover" => self.explain_empty(args, self.call_lsp_hover(args, ctx)),
            "lsp_definition" => self.explain_empty(args, self.call_lsp_definition(args, ctx)),
            "lsp_implementation" => self.explain_empty(args, self.call_lsp_implementation(args, ctx)),
            "lsp_type_definition" => self.explain_empty(args, self.call_lsp_type_definition(args, ctx)),
            "lsp_references" => self.explain_empty(args, self.call_lsp_references(args, ctx)),
            "lsp_call_hierarchy" => self.call_lsp_call_hierarchy(args, ctx),
            "lsp_symbols" => self.call_lsp_symbols(args, ctx),
            "lsp_rename" => self.call_lsp_rename(args, ctx),
            "lsp_code_actions" => self.call_lsp_code_actions(args, ctx),
            "guide_list" => self.call_guide_list(),
            "guide_read" => self.call_guide_read(args),
            other => ToolCallOutcome::err(format!("unknown tool '{other}' (call tools/list to see valid tools)")),
        }
    }

    fn tool_params(&self) -> &BTreeMap<String, ToolParams> {
        self.params.get_or_init(|| {
            self.list_tools()
                .iter()
                .filter_map(|tool| {
                    let schema = &tool["inputSchema"];
                    let properties = schema["properties"].as_object()?.clone();
                    let names = properties.keys().cloned().collect();
                    let required = schema["required"]
                        .as_array()
                        .map(|r| r.iter().filter_map(Value::as_str).map(str::to_string).collect())
                        .unwrap_or_default();
                    let params = ToolParams {
                        names,
                        required,
                        properties,
                    };
                    Some((tool["name"].as_str()?.to_string(), params))
                })
                .collect()
        })
    }

    /// True when `name` is one of the tools in `tools/list`.
    pub fn has_tool(&self, name: &str) -> bool {
        self.tool_params().contains_key(name)
    }

    /// Reject argument names the tool's `inputSchema` does not declare, then values whose JSON
    /// type, `enum` or `minimum` does not match the schema. Without this, a guessed name (`path`
    /// instead of `workspace`) or a stringified value (`"apply": "false"`) was silently replaced
    /// by the default. `null` values count as absent; unknown tools are reported by the dispatcher.
    fn check_params(&self, tool: &str, args: &Value) -> Result<(), String> {
        let Some(params) = self.tool_params().get(tool) else {
            return Ok(());
        };
        let obj = match args {
            Value::Object(obj) => obj,
            Value::Null => return Ok(()),
            other => {
                return Err(format!(
                    "invalid arguments for tool `{tool}`: expected an object, got {}",
                    describe_value(other)
                ))
            }
        };
        self.check_param_names(tool, params, obj)?;
        let errors: Vec<String> = obj
            .iter()
            .filter(|(_, v)| !v.is_null())
            .filter_map(|(k, v)| check_param_value(tool, k, &params.properties[k], v).err())
            .collect();
        if errors.is_empty() {
            Ok(())
        } else {
            Err(format!("invalid parameters for tool `{tool}`: {}", errors.join("; ")))
        }
    }

    fn check_param_names(
        &self,
        tool: &str,
        params: &ToolParams,
        obj: &serde_json::Map<String, Value>,
    ) -> Result<(), String> {
        let unknown: Vec<String> = obj
            .iter()
            .filter(|(k, v)| !v.is_null() && !params.names.contains(k))
            .map(|(k, _)| match closest_param(k, &params.names) {
                Some(hint) => format!("`{k}` (did you mean `{hint}`?)"),
                None => format!("`{k}`"),
            })
            .collect();
        if unknown.is_empty() {
            return Ok(());
        }
        let valid: Vec<String> = params
            .required
            .iter()
            .map(|n| format!("{n} (required)"))
            .chain(params.names.iter().filter(|n| !params.required.contains(n)).cloned())
            .collect();
        Err(format!(
            "unknown parameter{} {} for tool `{tool}`; valid parameters: {}",
            if unknown.len() > 1 { "s" } else { "" },
            unknown.join(", "),
            if valid.is_empty() {
                "none".to_string()
            } else {
                valid.join(", ")
            }
        ))
    }

    /// An explicit `workspace` must be an existing directory; otherwise spawning the tool there
    /// fails with a raw OS error (`os error 267` on Windows) instead of naming the bad path.
    fn check_workspace_arg(&self, args: &Value) -> Result<(), String> {
        let Some(raw) = str_arg(args, "workspace") else {
            return Ok(());
        };
        let ws = self.absolute(raw);
        if ws.is_dir() {
            Ok(())
        } else if ws.exists() {
            Err(format!("`workspace` must be a directory, got a file: {}", ws.display()))
        } else {
            Err(format!("`workspace` directory does not exist: {}", ws.display()))
        }
    }

    /// Find the first active MCP root where `rel` (or `rel` + `.exe` when `allow_exe_suffix`) exists.
    fn root_containing(&self, rel: &Path, allow_exe_suffix: bool) -> PathBuf {
        let roots = self.roots.read().unwrap_or_else(|e| e.into_inner());
        let matches = |r: &PathBuf| {
            let cand = r.join(rel);
            if cand.exists() {
                return true;
            }
            if allow_exe_suffix && rel.extension().is_none() {
                let mut with_exe = cand.into_os_string();
                with_exe.push(std::env::consts::EXE_SUFFIX);
                return Path::new(&with_exe).exists();
            }
            false
        };
        roots
            .iter()
            .find(|r| matches(r))
            .or_else(|| roots.first())
            .cloned()
            .unwrap_or_else(|| self.initial_workspace.clone())
    }

    fn absolute(&self, p: &str) -> PathBuf {
        let p = PathBuf::from(p);
        let raw = if p.is_absolute() {
            p
        } else {
            self.root_containing(&p, false).join(&p)
        };
        clean_path(&raw)
    }

    fn resolve_workspace(&self, args: &Value) -> PathBuf {
        match str_arg(args, "workspace") {
            Some(w) => self.absolute(w),
            None => self.default_workspace(),
        }
    }

    /// Explicit `workspace`, else the directory of an absolute `anchor` path, else the default.
    fn workspace_near(&self, args: &Value, anchor: Option<&Path>) -> PathBuf {
        if str_arg(args, "workspace").is_some() {
            return self.resolve_workspace(args);
        }
        anchor
            .filter(|p| p.is_absolute())
            .and_then(Path::parent)
            .filter(|p| p.is_dir())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.default_workspace())
    }

    fn call_doctor(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let mut opts = DoctorOptions::new(self.layout.clone());
        opts.smoke_test = bool_arg(args, "smoke_test").unwrap_or(false);
        opts.env_mode = self.env_mode.clone();
        let report = serde_json::to_value(run_doctor(&opts)).expect("doctor report serializes");
        ToolCallOutcome::ok(if ctx.verbose { report } else { compact_doctor(&report) })
    }

    fn call_rust_cargo(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let Some(action) = str_arg(args, "action") else {
            return ToolCallOutcome::err("missing required parameter `action`");
        };
        if action == "cached_crates" {
            let report = list_cached_crates(&self.layout, str_arg(args, "package"), ctx.verbose);
            return ToolCallOutcome::report(report.ok, &report);
        }
        let extra_args = match string_vec_checked(args, "extra_args") {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let env = match env_map_checked(args, "env") {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let req = CargoRequest {
            action: action.to_string(),
            workspace: self.resolve_workspace(args),
            release: bool_arg(args, "release").unwrap_or(false),
            package: str_arg(args, "package").map(str::to_string),
            test_filter: str_arg(args, "test_filter").map(str::to_string),
            extra_args,
            env,
            timeout: timeout_arg(args, 180),
        };
        if req.action == "clean" {
            // rust-analyzer's proc-macro server keeps the derive DLLs in `target` loaded, and Windows
            // refuses to delete a loaded DLL. The next `lsp_*` call starts it again.
            self.lsp.invalidate(LanguageKind::Rust, &req.workspace);
        }
        match run_cargo(&self.layout, &req, ctx) {
            Ok(report) => ToolCallOutcome::report(report.ok, &report),
            Err(e) => ToolCallOutcome::err(e),
        }
    }

    /// Find the active MCP root (or `initial_workspace` before `roots/list`) that contains `abs_path`.
    fn root_for_existing_path(&self, abs_path: &Path) -> Option<PathBuf> {
        let key = path_key(abs_path);
        let matches = |r: &Path| {
            let rk = path_key(r);
            !rk.is_empty() && (key == rk || key.starts_with(&format!("{rk}\\")))
        };
        let roots = self.roots.read().unwrap_or_else(|e| e.into_inner());
        if !roots.is_empty() {
            return roots.iter().find(|r| matches(r)).cloned();
        }
        matches(&self.initial_workspace).then(|| self.initial_workspace.clone())
    }

    fn cc_build_request(&self, args: &Value, files: Vec<PathBuf>) -> Result<CcBuildRequest, String> {
        let explicit_dir = str_arg(args, "build_dir");
        let workspace = self.workspace_near(args, files.first().map(PathBuf::as_path));
        let output = match str_arg(args, "output") {
            Some(raw) => {
                if raw.ends_with(['/', '\\']) {
                    return Err(format!("`output` must name a file, not a directory path (`{raw}`)"));
                }
                let p = Path::new(raw);
                if matches!(p.components().next(), Some(std::path::Component::Prefix(_))) && !p.is_absolute() {
                    return Err(format!(
                        "drive-relative `output` path `{raw}` is not supported; pass a relative path or full absolute path"
                    ));
                }
                let resolved = if p.is_absolute() {
                    clean_path(p)
                } else if str_arg(args, "workspace").is_some() {
                    clean_path(&workspace.join(p))
                } else if let Some(root) = files.first().and_then(|f| self.root_for_existing_path(f)) {
                    clean_path(&root.join(p))
                } else {
                    clean_path(&workspace.join(p))
                };
                Some(resolved)
            }
            None => None,
        };
        let mut req = CcBuildRequest {
            workspace,
            files,
            output,
            build_dir: explicit_dir.unwrap_or("build").to_string(),
            build_dir_explicit: explicit_dir.is_some(),
            build_type: str_arg(args, "build_type").unwrap_or("Debug").to_string(),
            target: str_arg(args, "target").map(str::to_string),
            sanitizers: string_list_lenient(args, "sanitizers")?,
            static_link: bool_arg(args, "static_link"),
            reconfigure: bool_arg(args, "reconfigure").unwrap_or(false),
            extra_args: string_vec_checked(args, "extra_args")?,
            env: env_map_checked(args, "env")?,
            timeout: timeout_arg(args, 180),
        };
        // A directory configured as Release stays Release until told otherwise.
        if str_arg(args, "build_type").is_none() && req.files.is_empty() {
            if let Some(cached) = configured_build_type(&req) {
                req.build_type = cached;
            }
        }
        Ok(req)
    }

    fn call_cc_build(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let raw_files = match string_list_lenient(args, "files") {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let mut files: Vec<PathBuf> = raw_files.iter().map(|f| self.absolute_if(f, args)).collect();
        if let Some(f) = str_arg(args, "file") {
            let f = self.absolute_if(f, args);
            if !files.contains(&f) {
                files.insert(0, f);
            }
        }
        let req = match self.cc_build_request(args, files) {
            Ok(r) => r,
            Err(e) => return ToolCallOutcome::err(e),
        };
        match run_cc_build(&self.layout, &req, ctx) {
            Ok(report) => {
                if report.refresh_clangd {
                    self.lsp.invalidate(LanguageKind::Cpp, &req.workspace);
                }
                ToolCallOutcome::report(report.ok, &report)
            }
            Err(e) => ToolCallOutcome::err(e),
        }
    }

    /// Relative source paths are relative to `workspace` when given, else resolved across active MCP roots.
    fn absolute_if(&self, f: &str, args: &Value) -> PathBuf {
        let p = PathBuf::from(f);
        if p.is_absolute() {
            return clean_path(&p);
        }
        if str_arg(args, "workspace").is_some() {
            clean_path(&self.resolve_workspace(args).join(p))
        } else {
            self.absolute(f)
        }
    }

    fn call_cc_test(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let build = match self.cc_build_request(args, Vec::new()) {
            Ok(b) => b,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let ws = build.workspace.clone();
        let req = CcTestRequest {
            build,
            build_first: bool_arg(args, "build").unwrap_or(true),
            filter: str_arg(args, "filter").map(str::to_string),
        };
        match run_cc_test(&self.layout, &req, ctx) {
            Ok(report) => {
                if report.refresh_clangd {
                    self.lsp.invalidate(LanguageKind::Cpp, &ws);
                }
                ToolCallOutcome::report(report.ok, &report)
            }
            Err(e) => ToolCallOutcome::err(e),
        }
    }

    /// `cc_lint` (clang-tidy) and `cc_format` (clang-format) share one runner.
    fn call_cc_lint_format(&self, tool: &str, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let mode = match str_arg(args, "mode") {
            Some(m @ ("check" | "fix")) => m,
            Some(other) => {
                return ToolCallOutcome::err(format!("unsupported mode '{other}' (expected: check, fix)"));
            }
            None => return ToolCallOutcome::err("missing required parameter `mode` (check or fix)"),
        };
        let raw_files = match string_list_lenient(args, "files") {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let mut raw_list = raw_files;
        if let Some(f) = str_arg(args, "file") {
            let f = f.to_string();
            if !raw_list.contains(&f) {
                raw_list.insert(0, f);
            }
        }
        if raw_list.is_empty() {
            return ToolCallOutcome::err("missing required parameter `files` (or `file`)");
        }
        let first_raw = PathBuf::from(&raw_list[0]);
        let workspace = if str_arg(args, "workspace").is_some() || first_raw.is_absolute() {
            self.workspace_near(args, Some(&first_raw))
        } else {
            self.root_containing(&first_raw, false)
        };
        let files: Vec<String> = raw_list
            .iter()
            .map(|f| self.absolute_if(f, args).display().to_string())
            .collect();
        let req = CcLintFormatRequest {
            workspace,
            tool: tool.to_string(),
            mode: mode.to_string(),
            files,
            // Resolve here: the working directory may be the file's folder, not the project root.
            build_dir: str_arg(args, "build_dir").map(|bd| self.absolute_if(bd, args).display().to_string()),
            timeout: timeout_arg(args, 120),
        };
        match run_cc_lint_format(&self.layout, &req, ctx) {
            Ok(report) => ToolCallOutcome::report(report.ok, &report),
            Err(e) => ToolCallOutcome::err(e),
        }
    }

    fn program_and_cwd(&self, args: &Value) -> Result<(PathBuf, PathBuf), String> {
        let program = str_arg(args, "program").ok_or("missing required parameter `program`")?;
        let program = PathBuf::from(program);
        let cwd = if str_arg(args, "workspace").is_some() || program.is_absolute() {
            self.workspace_near(args, Some(&program))
        } else {
            self.root_containing(&program, true)
        };
        Ok((program, cwd))
    }

    fn call_run_program(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let (program, cwd) = match self.program_and_cwd(args) {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let prog_args = match string_vec_checked(args, "args") {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let env = match env_map_checked(args, "env") {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let req = ProgramRequest {
            program,
            args: prog_args,
            cwd,
            stdin: args.get("stdin").and_then(Value::as_str).map(str::to_string),
            env,
            timeout: timeout_arg(args, 30),
            anvil_env: bool_arg(args, "anvil_env").unwrap_or(false),
        };
        match run_program(&self.layout, &req, ctx) {
            // A non-zero exit is a result, not a tool failure; crashes and timeouts are errors.
            Ok(report) => ToolCallOutcome::report(!report.timed_out && report.crash.is_none(), &report),
            Err(e) => ToolCallOutcome::err(e),
        }
    }

    fn call_debug_run(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let (program, cwd) = match self.program_and_cwd(args) {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let prog_args = match string_vec_checked(args, "args") {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let breakpoints = match string_list_lenient(args, "breakpoints") {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let commands = match string_list_lenient(args, "commands") {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let env = match env_map_checked(args, "env") {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let req = DebugRequest {
            program,
            args: prog_args,
            cwd,
            stdin: args.get("stdin").and_then(Value::as_str).map(str::to_string),
            env,
            breakpoints,
            commands,
            timeout: timeout_arg(args, 60),
        };
        match run_debug(&self.layout, &req, ctx) {
            Ok(report) => ToolCallOutcome::report(report.ok, &report),
            Err(e) => ToolCallOutcome::err(e),
        }
    }

    /// Add `indexing` + `note` to an LSP payload while the server is still loading.
    fn annotate_busy(&self, mut payload: Value, busy: Option<String>, empty: bool) -> Value {
        if let Some(reason) = busy {
            payload["indexing"] = json!(reason);
            if empty {
                payload["note"] = json!("the language server has not finished loading; this empty result may be wrong, call again in a few seconds");
            }
        }
        payload
    }

    /// For single-file AST tools (`hover`, `definition`, `type_definition`, `symbols(file)`,
    /// `code_actions` list), `clangd` answers from the file's AST without needing its background
    /// index: once it returns a non-empty answer, omit the background-indexing banner.
    fn busy_for_single_file(&self, path: &Path, empty: bool) -> Option<String> {
        if !empty && LanguageKind::from_path(path) == Some(LanguageKind::Cpp) {
            return None;
        }
        self.lsp.busy(path)
    }

    fn resolve_position(&self, args: &Value) -> Result<(PathBuf, u32, u32), String> {
        let file = str_arg(args, "file").ok_or_else(|| "missing required parameter `file`".to_string())?;
        let line = u32_arg(args, "line").ok_or_else(|| "missing or invalid 1-based parameter `line`".to_string())?;
        let path = self.absolute(file);
        let col_opt = match args.get("col") {
            None | Some(Value::Null) => None,
            Some(_) => Some(
                u32_arg(args, "col")
                    .ok_or_else(|| "invalid 1-based parameter `col` (expected integer >= 1)".to_string())?,
            ),
        };
        let occ_opt = match args.get("occurrence") {
            None | Some(Value::Null) => None,
            Some(_) => Some(
                u32_arg(args, "occurrence")
                    .ok_or_else(|| "invalid 1-based parameter `occurrence` (expected integer >= 1)".to_string())?,
            ),
        };
        let sym_opt = match args.get("symbol") {
            None | Some(Value::Null) => None,
            Some(v) => match v.as_str().filter(|s| !s.trim().is_empty()) {
                Some(s) => Some(s),
                None => {
                    return Err("invalid parameter `symbol`: expected a non-empty string".into());
                }
            },
        };
        let col = if let Some(sym) = sym_opt {
            resolve_symbol_column(&path, line, sym, occ_opt, col_opt)?
        } else if let Some(c) = col_opt {
            c
        } else {
            return Err("missing position: pass 1-based `col` or `symbol` on `line`".into());
        };
        Ok((path, line, col))
    }

    /// `symbol` falls back to comments and strings (doc links such as [`Foo`] do resolve there):
    /// when nothing came back, say that this is why.
    fn explain_empty(&self, args: &Value, mut outcome: ToolCallOutcome) -> ToolCallOutcome {
        let p = &outcome.payload;
        let empty = p["count"] == 0 || p["total"] == 0 || p.get("hover").is_some_and(Value::is_null);
        if !empty || !p["note"].is_null() {
            return outcome;
        }
        if let (Some(symbol), Ok((path, line, col))) = (str_arg(args, "symbol"), self.resolve_position(args)) {
            if !is_code_position(&path, line, col) {
                outcome.payload["note"] = json!(format!(
                    "on line {line} `{symbol}` only appears in a comment or string; use a line where it is code"
                ));
            }
        }
        outcome
    }

    fn call_lsp_diagnostics(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let wait = clamped_arg(args, "wait_ms").map(Duration::from_millis);
        let raw_files = match string_list_lenient(args, "files") {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        if !raw_files.is_empty() {
            let mut paths: Vec<PathBuf> = Vec::new();
            let mut seen_keys: Vec<String> = Vec::new();
            let mut push_unique = |p: PathBuf| {
                let key = path_key(&p);
                if !seen_keys.contains(&key) {
                    seen_keys.push(key);
                    paths.push(p);
                }
            };
            if let Some(f) = str_arg(args, "file") {
                push_unique(self.absolute(f));
            }
            for f in raw_files {
                push_unique(self.absolute(&f));
            }
            let total_files = paths.len();
            let multi = total_files > 1;
            let mut per_file = Vec::with_capacity(total_files);
            let mut total_count = 0usize;
            let mut total_errors = 0usize;
            let mut total_warnings = 0usize;
            let mut failed_files = 0usize;
            let mut all_complete = true;
            let mut all_ok = true;
            let mut any_incomplete = false;
            let mut any_busy: Option<String> = None;
            let mut timed_out_langs: Vec<LanguageKind> = Vec::new();
            for path in paths {
                let lang = LanguageKind::from_path(&path);
                // Once a server already timed out on a cold start, don't multiply full wait budgets
                // across remaining files of that same language (but don't starve a different server).
                let server_timed_out = lang.is_some_and(|k| timed_out_langs.contains(&k));
                let eff_wait = if !server_timed_out {
                    wait
                } else {
                    Some(wait.map_or(Duration::from_millis(250), |w| w.min(Duration::from_millis(250))))
                };
                match self.lsp.diagnostics_with_cancel(&path, eff_wait, Some(&ctx.cancel)) {
                    Ok(res) => {
                        let errors = res.items.iter().filter(|d| d.severity == "error").count();
                        let warnings = res.items.iter().filter(|d| d.severity == "warning").count();
                        total_count += res.items.len();
                        total_errors += errors;
                        total_warnings += warnings;
                        all_complete &= res.complete;
                        if !res.complete {
                            any_incomplete = true;
                            if let Some(k) = lang {
                                if !timed_out_langs.contains(&k) {
                                    timed_out_langs.push(k);
                                }
                            }
                            if any_busy.is_none() {
                                any_busy = self.lsp.busy(&path);
                            }
                        }
                        let listing = compact_lsp_diagnostics(res.items, ctx.verbose);
                        if res.complete && listing.count() == 0 {
                            per_file.push(json!({ "file": path, "count": 0 }));
                            continue;
                        }
                        let mut entry = json!({
                            "file": path,
                            "complete": res.complete,
                            "count": listing.count(),
                            "error_count": errors,
                            "warning_count": warnings,
                            "diagnostics": listing.shown
                        });
                        listing.describe_omitted(&mut entry);
                        per_file.push(entry);
                    }
                    Err(anvil_lsp::LspError::Cancelled) => return ToolCallOutcome::err("request cancelled"),
                    Err(e) if !multi => return ToolCallOutcome::err(e.to_string()),
                    Err(e) => {
                        all_ok = false;
                        all_complete = false;
                        failed_files += 1;
                        per_file.push(json!({
                            "file": path,
                            "ok": false,
                            "error": e.to_string()
                        }));
                    }
                }
            }
            let summary = if !all_ok {
                format!("{failed_files} of {total_files} file(s) failed diagnostics")
            } else {
                format!("{total_errors} error(s), {total_warnings} warning(s) across {total_files} file(s)")
            };
            let mut payload = json!({
                "ok": all_ok,
                "summary": summary,
                "complete": all_complete,
                "count": total_count,
                "error_count": total_errors,
                "warning_count": total_warnings,
                "files": per_file
            });
            let busy = if !any_incomplete {
                None
            } else {
                payload["note"] = json!("the language server was still analysing when the wait ended; one or more files may be incomplete, call again (or pass a larger wait_ms)");
                any_busy
            };
            return ToolCallOutcome {
                payload: self.annotate_busy(payload, busy, false),
                is_error: !all_ok,
            };
        }
        let Some(file) = str_arg(args, "file") else {
            return ToolCallOutcome::err("missing required parameter `file` (or `files`)");
        };
        let path = self.absolute(file);
        match self.lsp.diagnostics_with_cancel(&path, wait, Some(&ctx.cancel)) {
            Ok(res) => {
                let errors = res.items.iter().filter(|d| d.severity == "error").count();
                let warnings = res.items.iter().filter(|d| d.severity == "warning").count();
                let listing = compact_lsp_diagnostics(res.items, ctx.verbose);
                let mut payload = json!({
                    "ok": true,
                    "file": path,
                    "complete": res.complete,
                    "count": listing.count(),
                    "error_count": errors,
                    "warning_count": warnings,
                    "diagnostics": listing.shown
                });
                listing.describe_omitted(&mut payload);
                let busy = if res.complete {
                    None
                } else {
                    payload["note"] = json!("the language server was still analysing when the wait ended; the list may be incomplete, call again (or pass a larger wait_ms)");
                    self.lsp.busy(&path)
                };
                ToolCallOutcome::ok(self.annotate_busy(payload, busy, false))
            }
            Err(e) => ToolCallOutcome::err(e.to_string()),
        }
    }

    fn call_lsp_hover(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let (path, line, col) = match self.resolve_position(args) {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        if bool_arg(args, "expand_macro").unwrap_or(false) {
            return match self.lsp.expand_macro_with_cancel(&path, line, col, Some(&ctx.cancel)) {
                Ok(expanded) => {
                    let empty = expanded.is_none();
                    let mut truncated = false;
                    let expanded_val = expanded.map(|mut m| {
                        if !ctx.verbose && truncate_expansion(&mut m.expansion, MAX_MACRO_EXPANSION_BYTES) {
                            truncated = true;
                        }
                        json!(m)
                    });
                    let mut payload = json!({
                        "ok": true,
                        "file": path,
                        "line": line,
                        "col": col,
                        "macro": expanded_val
                    });
                    if truncated {
                        payload["truncated"] = json!(true);
                    }
                    ToolCallOutcome::ok(self.annotate_busy(payload, self.lsp.busy(&path), empty))
                }
                Err(e) => ToolCallOutcome::err(e.to_string()),
            };
        }
        match self.lsp.hover_with_cancel(&path, line, col, Some(&ctx.cancel)) {
            Ok(mut hover) => {
                if let Some(h) = &mut hover {
                    // Where the hovered token starts: the position is already in the answer.
                    (h.line, h.col) = (None, None);
                }
                let empty = hover.is_none();
                let payload = json!({ "ok": true, "file": path, "line": line, "col": col, "hover": hover });
                ToolCallOutcome::ok(self.annotate_busy(payload, self.busy_for_single_file(&path, empty), empty))
            }
            Err(e) => ToolCallOutcome::err(e.to_string()),
        }
    }

    fn call_lsp_definition(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let (path, line, col) = match self.resolve_position(args) {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        match self.lsp.definition_with_cancel(&path, line, col, Some(&ctx.cancel)) {
            Ok(mut locations) => {
                attach_location_snippets(&mut locations);
                let empty = locations.is_empty();
                let payload =
                    json!({ "ok": true, "line": line, "col": col, "count": locations.len(), "locations": locations });
                ToolCallOutcome::ok(self.annotate_busy(payload, self.busy_for_single_file(&path, empty), empty))
            }
            Err(e) => ToolCallOutcome::err(e.to_string()),
        }
    }

    fn call_lsp_implementation(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let (path, line, col) = match self.resolve_position(args) {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        match self.lsp.implementation_with_cancel(&path, line, col, Some(&ctx.cancel)) {
            Ok(mut locations) => {
                let total = locations.len();
                let truncated = total > MAX_REFS;
                locations.truncate(MAX_REFS);
                attach_location_snippets(&mut locations);
                let payload = json!({
                    "ok": true,
                    "line": line,
                    "col": col,
                    "total": total,
                    "truncated": truncated,
                    "locations": locations
                });
                ToolCallOutcome::ok(self.annotate_busy(payload, self.lsp.busy(&path), total == 0))
            }
            Err(e) => ToolCallOutcome::err(e.to_string()),
        }
    }

    fn call_lsp_type_definition(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let (path, line, col) = match self.resolve_position(args) {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        match self
            .lsp
            .type_definition_with_cancel(&path, line, col, Some(&ctx.cancel))
        {
            Ok(mut locations) => {
                attach_location_snippets(&mut locations);
                let empty = locations.is_empty();
                let payload =
                    json!({ "ok": true, "line": line, "col": col, "count": locations.len(), "locations": locations });
                ToolCallOutcome::ok(self.annotate_busy(payload, self.busy_for_single_file(&path, empty), empty))
            }
            Err(e) => ToolCallOutcome::err(e.to_string()),
        }
    }

    fn call_lsp_references(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let (path, line, col) = match self.resolve_position(args) {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let include_decl = bool_arg(args, "include_declaration").unwrap_or(true);
        match self
            .lsp
            .references_with_cancel(&path, line, col, include_decl, Some(&ctx.cancel))
        {
            Ok(mut locations) => {
                let total = locations.len();
                let truncated = total > MAX_REFS;
                locations.truncate(MAX_REFS);
                attach_location_snippets(&mut locations);
                let payload = json!({
                    "ok": true,
                    "line": line,
                    "col": col,
                    "total": total,
                    "truncated": truncated,
                    "locations": locations
                });
                ToolCallOutcome::ok(self.annotate_busy(payload, self.lsp.busy(&path), total == 0))
            }
            Err(e) => ToolCallOutcome::err(e.to_string()),
        }
    }

    fn call_lsp_call_hierarchy(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let (path, line, col) = match self.resolve_position(args) {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let dir_str = str_arg(args, "direction").unwrap_or("incoming");
        let Some(direction) = CallDirection::parse(dir_str) else {
            return ToolCallOutcome::err(format!(
                "invalid parameter `direction`: `{dir_str}` (use `incoming`, `outgoing`, or `both`)"
            ));
        };
        let include_external = bool_arg(args, "include_external").unwrap_or(false);
        match self
            .lsp
            .call_hierarchy_with_cancel(&path, line, col, direction, include_external, Some(&ctx.cancel))
        {
            Ok(Some(res)) => {
                let empty = res.incoming.is_empty() && res.outgoing.is_empty() && res.external_omitted == 0;
                let external_omitted = res.external_omitted;
                let mut payload = serde_json::to_value(&res).expect("call hierarchy serializes");
                payload["ok"] = json!(true);
                payload["line"] = json!(line);
                payload["col"] = json!(col);
                // An empty list says "asked, and there are none".
                for (key, other) in [
                    ("incoming", CallDirection::Outgoing),
                    ("outgoing", CallDirection::Incoming),
                ] {
                    if direction != other && payload[key].is_null() {
                        payload[key] = json!([]);
                    }
                }
                if external_omitted > 0 {
                    payload["note"] = json!(format!(
                        "{external_omitted} external call(s) (stdlib/deps) omitted; pass include_external: true to list them"
                    ));
                }
                ToolCallOutcome::ok(self.annotate_busy(payload, self.lsp.busy(&path), empty))
            }
            Ok(None) => {
                let payload = json!({
                    "ok": true,
                    "file": path,
                    "line": line,
                    "col": col,
                    "target": Value::Null,
                    "incoming": [],
                    "outgoing": []
                });
                ToolCallOutcome::ok(self.annotate_busy(payload, self.lsp.busy(&path), true))
            }
            Err(e) => ToolCallOutcome::err(e.to_string()),
        }
    }

    fn call_lsp_symbols(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        if let Some(file) = str_arg(args, "file") {
            let path = self.absolute(file);
            return match self.lsp.document_symbols_with_cancel(&path, Some(&ctx.cancel)) {
                Ok(mut symbols) => {
                    for s in &mut symbols {
                        s.file = s.file.take().filter(|f| *f != path);
                    }
                    let empty = symbols.is_empty();
                    let payload = json!({
                        "ok": true,
                        "scope": "document",
                        "file": path,
                        "count": symbols.len(),
                        "symbols": symbols
                    });
                    ToolCallOutcome::ok(self.annotate_busy(payload, self.busy_for_single_file(&path, empty), empty))
                }
                Err(e) => ToolCallOutcome::err(e.to_string()),
            };
        }
        let Some(query) = args.get("query").and_then(Value::as_str) else {
            return ToolCallOutcome::err(
                "pass `file` to list document symbols, or `query` to search across the workspace",
            );
        };
        let ws = self.resolve_workspace(args);
        let hint = match str_arg(args, "language") {
            Some(raw) => match LanguageKind::parse_hint(raw) {
                Some(lang) => Some(lang),
                None => {
                    return ToolCallOutcome::err(format!(
                        "invalid parameter `language`: `{raw}` (use `rust`, `c`, or `cpp`)"
                    ));
                }
            },
            None => None,
        };
        let include_external = bool_arg(args, "include_external").unwrap_or(false);
        match self
            .lsp
            .workspace_symbols_with_cancel(query, Some(&ws), hint, Some(&ctx.cancel))
        {
            Ok(symbols) => {
                let ranked = rank_workspace_symbols(symbols, query, &ws, include_external);
                let total = ranked.symbols.len();
                let mut symbols = ranked.symbols;
                let truncated = total > MAX_WORKSPACE_SYMBOLS;
                symbols.truncate(MAX_WORKSPACE_SYMBOLS);
                let mut payload = json!({
                    "ok": true,
                    "scope": "workspace",
                    "query": query,
                    "total": total,
                    "truncated": truncated,
                    "symbols": symbols
                });
                if ranked.external_omitted > 0 {
                    payload["external_omitted"] = json!(ranked.external_omitted);
                    payload["note"] = json!(format!(
                        "{} match(es) outside the workspace (system/library headers, dependencies) left out; pass include_external: true to list them",
                        ranked.external_omitted
                    ));
                }
                ToolCallOutcome::ok(self.annotate_busy(payload, self.lsp.busy_workspace(Some(&ws), hint), total == 0))
            }
            Err(e) => ToolCallOutcome::err(e.to_string()),
        }
    }

    fn call_lsp_rename(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let (path, line, col) = match self.resolve_position(args) {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let Some(new_name) = str_arg(args, "new_name") else {
            return ToolCallOutcome::err("missing required parameter `new_name`");
        };
        let apply = bool_arg(args, "apply").unwrap_or(true);
        let old_name = identifier_at(&path, line, col).unwrap_or_default();
        match self
            .lsp
            .rename_with_cancel(&path, line, col, new_name, apply, Some(&ctx.cancel))
        {
            Ok(mut outcome) => {
                if outcome.applied && !ctx.verbose {
                    outcome.edits.clear();
                }
                if !outcome.applied {
                    for e in &mut outcome.edits {
                        e.snippet = read_line_snippet(&e.file, e.line);
                    }
                }
                let files = outcome.changes.len();
                let mut payload = serde_json::to_value(&outcome).expect("rename outcome serializes");
                payload["ok"] = json!(true);
                let left: Vec<String> = outcome
                    .changes
                    .iter()
                    .flat_map(|c| {
                        let file = c.new_file.as_ref().unwrap_or(&c.file);
                        let lines = mentions_outside_code(file, &old_name);
                        lines.into_iter().map(move |l| format!("{}:{l}", file.display()))
                    })
                    .collect();
                if !left.is_empty() {
                    let more = left.len().saturating_sub(MAX_LEFT_MENTIONS);
                    payload["warnings"] = json!([format!(
                        "`{old_name}` also appears in comments or strings, which a rename does not change (check doc examples that call it): {}{}",
                        left[..left.len() - more].join(", "),
                        if more > 0 { format!(" (+{more} more)") } else { String::new() }
                    )]);
                }
                payload["summary"] = json!(format!(
                    "{} {} edit(s) in {files} file(s){}",
                    if outcome.applied { "applied" } else { "planned" },
                    outcome.total_edits,
                    if outcome.complete {
                        ""
                    } else if apply {
                        " (incomplete: the language server is still indexing, not written)"
                    } else {
                        " (incomplete: the language server is still indexing)"
                    }
                ));
                ToolCallOutcome::ok(payload)
            }
            Err(e) => ToolCallOutcome::err(e.to_string()),
        }
    }

    fn call_lsp_code_actions(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let (path, line, col) = match self.resolve_position(args) {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let end_line = match args.get("end_line") {
            None | Some(Value::Null) => line,
            Some(_) => match u32_arg(args, "end_line") {
                Some(v) => v.max(line),
                None => {
                    return ToolCallOutcome::err(
                        "invalid 1-based parameter `end_line` (expected integer in 1..=u32::MAX)",
                    );
                }
            },
        };
        let default_end_col = if end_line == line {
            str_arg(args, "symbol")
                .map(|s| col.saturating_add(s.encode_utf16().count() as u32))
                .unwrap_or(col)
        } else {
            col
        };
        let raw_end_col = match args.get("end_col") {
            None | Some(Value::Null) => default_end_col,
            Some(_) => match u32_arg(args, "end_col") {
                Some(v) => v,
                None => {
                    return ToolCallOutcome::err(
                        "invalid 1-based parameter `end_col` (expected integer in 1..=u32::MAX)",
                    );
                }
            },
        };
        let end_col = if end_line == line {
            raw_end_col.max(col)
        } else {
            raw_end_col
        };
        let index = match args.get("apply") {
            None | Some(Value::Null) => None,
            Some(v) => match int_value(v).and_then(|i| usize::try_from(i).ok()) {
                Some(i) => Some(i),
                None => {
                    return ToolCallOutcome::err(
                        "invalid parameter `apply`: expected a 0-based action index integer (omit `apply` to list actions)",
                    );
                }
            },
        };
        let title = str_arg(args, "title");
        if index.is_none() && title.is_none() {
            return match self
                .lsp
                .code_actions_with_cancel(&path, (line, col), (end_line, end_col), Some(&ctx.cancel))
            {
                Ok((actions, complete)) => {
                    let empty = actions.is_empty();
                    let mut payload = json!({
                        "ok": true,
                        "count": actions.len(),
                        "actions": actions
                    });
                    if !complete {
                        payload["complete"] = json!(false);
                        payload["hint"] =
                            json!("the compiler check is still running: call again to include its quick fixes");
                    }
                    ToolCallOutcome::ok(self.annotate_busy(payload, self.busy_for_single_file(&path, empty), empty))
                }
                Err(e) => ToolCallOutcome::err(e.to_string()),
            };
        }
        match self.lsp.apply_code_action_with_cancel(
            &path,
            (line, col),
            (end_line, end_col),
            index,
            title,
            Some(&ctx.cancel),
        ) {
            Ok(outcome) => {
                let mut payload = serde_json::to_value(&outcome).expect("code action outcome serializes");
                payload["ok"] = json!(true);
                ToolCallOutcome::ok(payload)
            }
            Err(e) => ToolCallOutcome::err(e.to_string()),
        }
    }

    fn call_guide_list(&self) -> ToolCallOutcome {
        let items: Vec<Value> = agent_skills::embedded()
            .iter()
            .map(|s| {
                json!({
                    "name": s.name,
                    "title": s.title,
                    "description": s.description,
                })
            })
            .collect();
        ToolCallOutcome::ok(json!({
            "ok": true,
            "count": items.len(),
            "guides": items
        }))
    }

    fn call_guide_read(&self, args: &Value) -> ToolCallOutcome {
        let Some(name) = str_arg(args, "name") else {
            return ToolCallOutcome::err("missing required parameter `name`");
        };
        match self.read_skill(name) {
            Some((title, description, content)) => ToolCallOutcome::ok(json!({
                "ok": true,
                "name": name,
                "title": title,
                "description": description,
                "content": content,
            })),
            None => ToolCallOutcome::err(format!(
                "unknown guide '{name}' (available: {})",
                agent_skills::managed_names().join(", ")
            )),
        }
    }

    /// Embedded skill, else `ANVIL_HOME/skills/<name>.md`: `(title, description, body)`.
    pub fn read_skill(&self, name: &str) -> Option<(String, String, String)> {
        if let Some(skill) = agent_skills::embedded_skill(name) {
            return Some((
                skill.title.to_string(),
                skill.description.to_string(),
                skill.body.to_string(),
            ));
        }
        if agent_skills::is_valid_skill_name(name) && !is_reserved_device_name(name) {
            let local = self.layout.skills_dir().join(format!("{name}.md"));
            // Only a regular file: opening a device or a FIFO can block the server forever.
            let regular = std::fs::symlink_metadata(&local).is_ok_and(|m| m.is_file());
            if let Some(text) = regular.then(|| std::fs::read_to_string(&local).ok()).flatten() {
                return Some((name.to_string(), String::new(), text));
            }
        }
        None
    }

    /// `(name, title, description)` of the embedded skills (MCP resources/prompts).
    pub fn skill_catalog(&self) -> Vec<(String, String, String)> {
        agent_skills::embedded()
            .iter()
            .map(|s| (s.name.to_string(), s.title.to_string(), s.description.to_string()))
            .collect()
    }
}

/// Doctor report reduced to what an agent acts on: problems, versions of the
/// toolchains, smoke tests and agent status.
fn compact_doctor(r: &Value) -> Value {
    let tools = r["tools"].as_array().cloned().unwrap_or_default();
    let problems: Vec<Value> = tools
        .iter()
        .filter(|t| t["status"] != "ok")
        .map(|t| json!({ "name": t["name"], "status": t["status"], "detail": t["detail"] }))
        .collect();
    let toolchains: Vec<Value> = r["state"]["bundles"]
        .as_array()
        .map(|b| {
            b.iter()
                .map(|x| json!({ "id": x["id"], "version": x["version"], "status": x["status"] }))
                .collect()
        })
        .unwrap_or_default();
    let mut out = json!({
        "ok": r["ok"],
        "anvil_version": r["anvil_version"],
        "install_dir": r["install_dir"],
        "state": r["state"]["status"],
        "toolchains": toolchains,
        "tools": { "ok": tools.len() - problems.len(), "total": tools.len(), "problems": problems },
        "path": r["path"],
        "windows": r["windows"],
        "agents": { "detected": r["agents"]["detected"], "configured": r["agents"]["configured"] },
        "warnings": r["warnings"],
        "errors": r["errors"],
        "hint": "pass verbose: true for every tool version/path and each agent's config files"
    });
    if let Some(smoke) = r["smoke_tests"].as_array().filter(|s| !s.is_empty()) {
        out["smoke_tests"] = json!(smoke);
    }
    out
}

/// Windows reserved device names (`CON`, `PRN`, `AUX`, `NUL`, `COM0`-`COM9`, `LPT0`-`LPT9`), in
/// any case and with or without an extension: `con.md` opens the console, and reading it blocks.
fn is_reserved_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end().to_ascii_uppercase();
    match stem.as_bytes() {
        b"CON" | b"PRN" | b"AUX" | b"NUL" => true,
        [b'C', b'O', b'M', d] | [b'L', b'P', b'T', d] => d.is_ascii_digit(),
        _ => false,
    }
}

/// Lexically normalize `.` and `..` segments without touching the filesystem.
fn clean_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::Prefix(_) | Component::RootDir) => {}
                _ => out.push(comp.as_os_str()),
            },
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

fn str_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str).filter(|s| !s.trim().is_empty())
}

/// The arg helpers below read values `check_params` already validated against the schema.
fn bool_arg(args: &Value, key: &str) -> Option<bool> {
    args.get(key).and_then(Value::as_bool)
}

/// JSON Schema `integer`: a JSON integer, or a number with a zero fraction such as `1.0`.
fn int_value(v: &Value) -> Option<i64> {
    // `i64::MAX as f64` rounds up to 2^63 (9223372036854775808.0), so the upper bound
    // must be strictly less than 2^63 to avoid saturating out-of-range floats to `i64::MAX`.
    const I64_UPPER_EXCLUSIVE: f64 = 9_223_372_036_854_775_808.0;
    v.as_i64().or_else(|| {
        v.as_f64()
            .filter(|f| f.fract() == 0.0 && *f >= i64::MIN as f64 && *f < I64_UPPER_EXCLUSIVE)
            .map(|f| f as i64)
    })
}

fn int_arg(args: &Value, key: &str) -> Option<i64> {
    args.get(key).and_then(int_value)
}

fn u32_arg(args: &Value, key: &str) -> Option<u32> {
    int_arg(args, key)
        .filter(|&n| n >= 1)
        .and_then(|n| u32::try_from(n).ok())
}

/// An integer clamped to the range in [`CLAMPED_INTEGERS`] (the clamp is reported by
/// [`clamp_warnings`]).
fn clamped_arg(args: &Value, key: &str) -> Option<u64> {
    let (_, lo, hi) = CLAMPED_INTEGERS.iter().find(|(k, ..)| *k == key)?;
    int_arg(args, key).map(|n| n.clamp(*lo, *hi).unsigned_abs())
}

fn timeout_arg(args: &Value, default_secs: u64) -> Duration {
    Duration::from_secs(clamped_arg(args, "timeout_secs").unwrap_or(default_secs))
}

/// One warning per integer argument outside its [`CLAMPED_INTEGERS`] range.
fn clamp_warnings(args: &Value) -> Vec<String> {
    CLAMPED_INTEGERS
        .iter()
        .filter_map(|&(key, lo, hi)| {
            let n = int_arg(args, key)?;
            let used = n.clamp(lo, hi);
            (used != n).then(|| format!("`{key}` {n} is outside {lo}..={hi}; used {used}"))
        })
        .collect()
}

/// A value's JSON type for error messages, with a short excerpt of scalars.
fn describe_value(v: &Value) -> String {
    let excerpt = |s: String| {
        if s.chars().count() > 40 {
            format!("{}...", s.chars().take(40).collect::<String>())
        } else {
            s
        }
    };
    match v {
        Value::Null => "null".to_string(),
        Value::Bool(b) => format!("boolean {b}"),
        Value::Number(n) if n.is_i64() || n.is_u64() => format!("integer {n}"),
        Value::Number(n) => format!("number {n}"),
        Value::String(s) => format!("string {}", excerpt(Value::String(s.clone()).to_string())),
        Value::Array(_) => "an array".to_string(),
        Value::Object(_) => "an object".to_string(),
    }
}

/// Check one non-null argument against its property schema (`type`, `enum`, `minimum`,
/// array `items`, object `additionalProperties`).
fn check_param_value(tool: &str, key: &str, schema: &Value, v: &Value) -> Result<(), String> {
    let mismatch = |expected: &str| Err(format!("`{key}` must be {expected}, got {}", describe_value(v)));
    match schema["type"].as_str() {
        Some("string") => {
            let Some(s) = v.as_str() else {
                return mismatch("a string");
            };
            let allowed: Vec<&str> = schema["enum"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            // `guide_read.name` also accepts custom local skills in `ANVIL_HOME/skills/<name>.md`;
            // `call_guide_read` validates and lists available guides if not found.
            let allow_custom_guide = tool == "guide_read" && key == "name";
            if !allowed.is_empty() && !allow_custom_guide && !ENUM_WITH_ALIASES.contains(&key) && !allowed.contains(&s)
            {
                let run = tool == "rust_cargo" && s == "run";
                let hint = if run {
                    " (to run a program: `build`, then run_program with its `output`)"
                } else {
                    ""
                };
                return mismatch(&format!("one of {}{hint}", allowed.join(", ")));
            }
        }
        Some("boolean") if !v.is_boolean() => return mismatch("a boolean (true or false)"),
        Some("integer") => {
            let minimum = schema["minimum"].as_i64();
            let expected = match minimum {
                Some(min) => format!("an integer >= {min}"),
                None => "an integer".to_string(),
            };
            match int_value(v) {
                Some(n) if minimum.is_none_or(|min| n >= min) => {}
                _ => return mismatch(&expected),
            }
        }
        Some("array") => {
            let lenient = SINGLE_STRING_LISTS.contains(&key);
            match v {
                Value::String(_) if lenient => {}
                Value::Array(items) => {
                    if let Some(bad) = items.iter().find(|i| !i.is_string()) {
                        return Err(format!(
                            "every item of `{key}` must be a string, got {}",
                            describe_value(bad)
                        ));
                    }
                }
                _ if lenient => return mismatch("an array of strings (or one string)"),
                _ => return mismatch("an array of strings"),
            }
        }
        Some("object") => {
            let Some(map) = v.as_object() else {
                return mismatch("an object");
            };
            if schema.pointer("/additionalProperties/type").and_then(Value::as_str) == Some("string") {
                if let Some((k, bad)) = map.iter().find(|(_, x)| !x.is_string()) {
                    return Err(format!(
                        "every value of `{key}` must be a string, got {} for `{k}`",
                        describe_value(bad)
                    ));
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn env_map_checked(args: &Value, key: &str) -> Result<BTreeMap<String, String>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(BTreeMap::new()),
        Some(Value::Object(map)) => {
            let mut out = BTreeMap::new();
            for (k, v) in map {
                if k.trim().is_empty() || k.contains('=') || k.contains('\0') {
                    return Err(format!("invalid environment variable name in `{key}`: `{k}`"));
                }
                match v.as_str() {
                    Some(s) => {
                        out.insert(k.clone(), s.to_string());
                    }
                    None => {
                        return Err(format!(
                            "invalid parameter `{key}`: every value must be a string (key `{k}`)"
                        ))
                    }
                }
            }
            Ok(out)
        }
        Some(_) => Err(format!(
            "invalid parameter `{key}`: expected an object mapping strings to strings"
        )),
    }
}

fn string_vec_checked(args: &Value, key: &str) -> Result<Vec<String>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                match item.as_str() {
                    Some(s) => out.push(s.to_string()),
                    None => return Err(format!("invalid parameter `{key}`: every element must be a string")),
                }
            }
            Ok(out)
        }
        Some(_) => Err(format!("invalid parameter `{key}`: expected an array of strings")),
    }
}

/// Like [`string_vec_checked`], but a lone string is a one-element list. Only for lists whose
/// items are whole values (files, breakpoints, LLDB commands, sanitizers): argv lists (`args`,
/// `extra_args`) stay strict because a string such as `"--release -p app"` cannot be split safely.
fn string_list_lenient(args: &Value, key: &str) -> Result<Vec<String>, String> {
    match args.get(key) {
        Some(Value::String(s)) if s.trim().is_empty() => Ok(Vec::new()),
        Some(Value::String(s)) => Ok(vec![s.clone()]),
        _ => string_vec_checked(args, key),
    }
}

/// Declared parameter closest to an unknown `name`: a case-insensitive typo (no edits allowed up
/// to 4 chars, so `exe` never suggests `env`; 1 edit up to 7; else 2) or a prefix match such as
/// `timeout` -> `timeout_secs`.
fn closest_param<'a>(name: &str, declared: &'a [String]) -> Option<&'a str> {
    let name = name.to_ascii_lowercase();
    let max_dist = match name.chars().count() {
        0..=4 => 0,
        5..=7 => 1,
        _ => 2,
    };
    declared
        .iter()
        .filter_map(|d| {
            let dist = edit_distance(&name, d);
            let prefix = name.len() >= 3 && (d.starts_with(&name) || name.starts_with(d.as_str()));
            if dist <= max_dist {
                Some((dist, d.as_str()))
            } else if prefix {
                Some((max_dist + 1, d.as_str()))
            } else {
                None
            }
        })
        .min_by_key(|(rank, _)| *rank)
        .map(|(_, d)| d)
}

/// Levenshtein distance over chars.
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = vec![i + 1; b.len() + 1];
        for (j, cb) in b.iter().enumerate() {
            let subst = prev[j] + usize::from(ca != *cb);
            cur[j + 1] = subst.min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        prev = cur;
    }
    prev[b.len()]
}

/// Truncate an oversized macro expansion at a UTF-8 newline boundary; returns `true` if cut.
fn truncate_expansion(text: &mut String, max_bytes: usize) -> bool {
    if text.len() <= max_bytes {
        return false;
    }
    let mut cut = max_bytes;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    // Only snap back to a newline when it keeps at least half the byte budget
    // (a single leading `\n` before a long line must not truncate to 0 bytes).
    let cut = text[..cut]
        .rfind('\n')
        .filter(|&nl| nl >= cut / 2 && nl > 0)
        .unwrap_or(cut);
    let omitted = text.len() - cut;
    text.truncate(cut);
    text.push_str(&format!(
        "\n/* ... {omitted} bytes truncated; pass verbose: true for full expansion */"
    ));
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use anvil_lsp::SymbolItem;

    #[test]
    fn long_warning_lists_show_examples_of_every_code() {
        let item = |line: u32, severity: &str, code: &str| anvil_lsp::DiagnosticItem {
            line,
            col: 1,
            end_line: line,
            end_col: 2,
            severity: severity.into(),
            code: Some(code.into()),
            source: None,
            message: "m".into(),
            related: Vec::new(),
            fixes: Vec::new(),
        };
        let mut items: Vec<_> = (1..=600).map(|l| item(l, "warning", "unused_variables")).collect();
        items.push(item(601, "error", "E0382"));
        items.push(item(602, "warning", "dead_code"));
        let list = compact_lsp_diagnostics(items.clone(), false);
        let lines: Vec<u32> = list.shown.iter().map(|d| d.line).collect();
        assert_eq!(lines, [601, 1, 2, 3, 4, 5, 602]);
        assert_eq!((list.count(), list.omitted), (602, 595));
        assert_eq!(list.warnings_by_code["unused_variables"], 600);

        let mut in_macro = item(700, "error", "E0382");
        in_macro.related = vec![
            r"C:\r\lib\rustlib\src\rust\library\std\src\macros.rs:148:28: Actual error occurred here".into(),
            r"C:\p\main.rs:700:43: value moved here".into(),
        ];
        let mut repeated = item(700, "hint", "E0382");
        repeated.related = vec![r"C:\p\main.rs:700:57: Exact error occurred here".into()];
        let one = compact_lsp_diagnostics(vec![in_macro, repeated], false);
        assert_eq!((one.shown.len(), one.omitted), (1, 0));
        assert_eq!(one.shown[0].related, [r"C:\p\main.rs:700:43: value moved here"]);

        let all = compact_lsp_diagnostics(items.clone(), true);
        assert_eq!((all.shown.len(), all.shown[0].line), (MAX_VERBOSE_LSP_DIAGNOSTICS, 601));
        let few = compact_lsp_diagnostics(items.split_off(582), false);
        assert_eq!((few.shown.len(), few.omitted, few.warnings_by_code.len()), (20, 0, 0));
    }

    fn sym(name: &str, file: &str) -> SymbolItem {
        SymbolItem {
            name: name.into(),
            kind: "function".into(),
            detail: None,
            container: None,
            file: Some(PathBuf::from(file)),
            line: 1,
            col: 1,
        }
    }

    #[test]
    fn workspace_symbols_rank_project_matches_first() {
        let ws = Path::new("C:/Work/Proj");
        let symbols = vec![
            sym("multimap", r"D:\anvil\llvm\include\c++\v1\map"),
            sym("multiply_all", r"c:\work\proj\src\b.cpp"),
            sym("mul", r"C:\Work\Proj\src\a.cpp"),
            sym("mul", r"C:\Work\Project2\x.cpp"),
        ];
        let r = rank_workspace_symbols(symbols.clone(), "mul", ws, false);
        let names: Vec<&str> = r.symbols.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["mul", "multiply_all"], "sibling dir `Project2` is external");
        assert_eq!(r.external_omitted, 2);

        let all = rank_workspace_symbols(symbols.clone(), "mul", ws, true);
        assert_eq!(all.symbols.len(), 4);
        assert_eq!(all.symbols[2].name, "mul", "exact external match before fuzzy ones");
        assert_eq!(all.external_omitted, 0);

        // No project matches: library matches are kept (e.g. looking up `std::vector`).
        let libs = rank_workspace_symbols(symbols[..1].to_vec(), "mul", ws, false);
        assert_eq!((libs.symbols.len(), libs.external_omitted), (1, 0));
    }

    #[test]
    fn lsp_relative_paths_cc_lint_singular_file_and_compact_tool_schemas() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("proj");
        std::fs::create_dir_all(&ws).unwrap();
        let registry = ToolRegistry::new(
            InstallLayout::new(tmp.path().join("anvil")),
            ws.clone(),
            EnvMode::Sandbox(tmp.path().join("sandbox")),
        );

        // Relative LSP position resolves against default_workspace and normalizes `.` / `..`.
        let (resolved, line, col) = registry
            .resolve_position(&json!({ "file": "./src/../src/main.rs", "line": 3, "col": 5 }))
            .unwrap();
        assert_eq!(resolved, ws.join("src").join("main.rs"));
        assert_eq!((line, col), (3, 5));

        // Wrong `symbol` type returns explicit validation error.
        let bad_sym = registry.resolve_position(&json!({ "file": "src/main.rs", "line": 1, "symbol": 42 }));
        assert!(bad_sym.unwrap_err().contains("non-empty string"));

        // `resolve_position` resolves `symbol` without needing `col`.
        let rs_file = ws.join("sym.rs");
        std::fs::write(&rs_file, "fn alpha() { let x = beta() + beta(); }\r\n").unwrap();
        let (_, l, c1) = registry
            .resolve_position(&json!({ "file": "sym.rs", "line": 1, "symbol": "beta" }))
            .unwrap();
        assert_eq!((l, c1), (1, 22));
        let (_, _, c2) = registry
            .resolve_position(&json!({ "file": "sym.rs", "line": 1, "symbol": "beta", "occurrence": 2 }))
            .unwrap();
        assert_eq!(c2, 31);

        // Wrong parameter types return explicit validation errors instead of silent fallbacks.
        let bad_apply = registry.call_tool(
            "lsp_code_actions",
            &json!({ "file": "main.rs", "line": 1, "col": 1, "apply": true }),
        );
        assert!(bad_apply.is_error);
        let err = bad_apply.payload["error"].as_str().unwrap();
        assert!(err.contains("`apply`") && err.contains("integer"), "{err}");

        let bad_extra = registry.call_tool("rust_cargo", &json!({ "action": "check", "extra_args": "--all" }));
        assert!(bad_extra.is_error);
        assert!(bad_extra.payload["error"]
            .as_str()
            .unwrap()
            .contains("array of strings"));

        let bad_env = registry.call_tool("run_program", &json!({ "program": "app.exe", "env": { "A": 123 } }));
        assert!(bad_env.is_error);
        assert!(bad_env.payload["error"].as_str().unwrap().contains("string"));

        // lsp_symbols({}) without `file` or `query` returns a clear usage error.
        let sym = registry.call_tool("lsp_symbols", &json!({}));
        assert!(sym.is_error);
        assert!(sym.payload["error"].as_str().unwrap().contains("file"));
        assert!(sym.payload.get("summary").is_none(), "the message is not sent twice");

        // cc_lint/cc_format with neither `files` nor `file` return a clear usage error.
        for name in ["cc_lint", "cc_format"] {
            let lint = registry.call_tool(name, &json!({ "mode": "check" }));
            assert!(lint.is_error, "{name}");
            assert!(lint.payload["error"].as_str().unwrap().contains("files"), "{name}");
            // `mode` is required so a "reformat"/"fix" request cannot silently run a check.
            let no_mode = registry.call_tool(name, &json!({ "file": "a.c" }));
            assert!(no_mode.is_error, "{name}");
            assert!(no_mode.payload["error"].as_str().unwrap().contains("mode"), "{name}");
            let bad_mode = registry.call_tool(name, &json!({ "file": "a.c", "mode": "write" }));
            assert!(
                bad_mode.payload["error"].as_str().unwrap().contains("check, fix"),
                "{name}"
            );
        }

        // expand_macro on a C++ file fails fast without spawning clangd.
        let cpp = ws.join("main.cpp");
        std::fs::write(&cpp, "int main() { return 0; }\n").unwrap();
        let expand_cpp = registry.call_tool(
            "lsp_hover",
            &json!({ "file": "main.cpp", "line": 1, "col": 1, "expand_macro": true }),
        );
        assert!(expand_cpp.is_error);
        assert!(
            expand_cpp.payload["error"].as_str().unwrap().contains("Rust"),
            "{}",
            expand_cpp.payload
        );

        // Oversized macro expansions truncate cleanly on UTF-8 boundaries.
        let mut big = "let x = \"é\";\n".repeat(2000);
        assert!(truncate_expansion(&mut big, 100));
        assert!(big.contains("truncated; pass verbose: true"));
        let mut leading_nl = format!("\n{}", "x".repeat(500));
        assert!(truncate_expansion(&mut leading_nl, 100));
        assert!(
            leading_nl.starts_with(&format!("\n{}", "x".repeat(99))),
            "leading newline must not collapse output to 0 bytes: {leading_nl}"
        );
        let mut small = "fn ok() {}".to_string();
        assert!(!truncate_expansion(&mut small, 100));

        // Out-of-range u32 coordinates (e.g. u32::MAX + 1) are rejected rather than wrapping to 0.
        assert_eq!(u32_arg(&json!({ "line": (u32::MAX as u64) + 1 }), "line"), None);
        assert_eq!(u32_arg(&json!({ "line": 0 }), "line"), None);
        assert_eq!(u32_arg(&json!({ "line": 1 }), "line"), Some(1));

        // Schemas expose all new tools and parameters.
        let tools = registry.list_tools();
        let tool = |name: &str| tools.iter().find(|t| t["name"] == name).unwrap();
        assert_eq!(
            tools.len(),
            TOOL_COUNT,
            "update TOOL_COUNT after adding or removing a tool"
        );
        for old in ["cc_lint_format", "skill_list", "skill_read"] {
            assert!(!tools.iter().any(|t| t["name"] == old), "{old} was renamed in 0.6.0");
        }
        let mut names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), tools.len(), "tool names must be unique");
        // guide_read lists the real guide names so models do not guess them.
        let guide_enum = tool("guide_read")["inputSchema"]["properties"]["name"]["enum"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(
            guide_enum,
            agent_skills::managed_names()
                .iter()
                .map(|n| json!(n))
                .collect::<Vec<_>>()
        );
        for name in ["cc_lint", "cc_format"] {
            assert_eq!(tool(name)["inputSchema"]["required"], json!(["mode"]), "{name}");
        }
        for guide in agent_skills::managed_names() {
            assert!(
                GUIDE_READ_DESC.contains(&format!("{guide} (")),
                "GUIDE_READ_DESC must describe {guide}"
            );
        }
        for name in ["lsp_implementation", "lsp_type_definition", "lsp_call_hierarchy"] {
            assert!(tools.iter().any(|t| t["name"] == name), "missing tool {name}");
            assert!(
                tool(name)["inputSchema"]["properties"]["symbol"].is_object(),
                "{name} must declare symbol"
            );
        }
        for name in ["lsp_hover", "run_program", "lsp_rename"] {
            assert!(
                tool(name)["inputSchema"]["properties"]["verbose"].is_object(),
                "{name} must declare verbose in schema"
            );
        }
        for name in ["rust_cargo", "cc_build", "cc_test", "run_program", "debug_run"] {
            assert!(
                tool(name)["inputSchema"]["properties"]["env"].is_object(),
                "{name} must declare env"
            );
        }
        assert!(tool("debug_run")["inputSchema"]["properties"]["stdin"].is_object());
        assert!(tool("cc_build")["inputSchema"]["properties"]["sanitizers"].is_object());
        assert!(tool("cc_test")["inputSchema"]["properties"]["sanitizers"].is_object());
        assert!(tool("cc_lint")["inputSchema"]["properties"]["timeout_secs"].is_object());
        assert!(tool("cc_lint")["inputSchema"]["properties"]["build_dir"].is_object());
        assert!(tool("cc_format")["inputSchema"]["properties"]["timeout_secs"].is_object());
        assert!(
            tool("rust_cargo")["inputSchema"]["properties"]["action"]["enum"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v == "doc"),
            "rust_cargo must declare `doc` action"
        );
        for action in ["clippy_fix", "clean", "cached_crates"] {
            assert!(
                tool("rust_cargo")["inputSchema"]["properties"]["action"]["enum"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|v| v == action),
                "rust_cargo must declare `{action}` action"
            );
        }
        assert!(tool("lsp_diagnostics")["inputSchema"]["properties"]["files"].is_object());
        for name in ["cc_build", "cc_test"] {
            assert!(
                tool(name)["inputSchema"]["properties"]["reconfigure"].is_object(),
                "{name} must declare reconfigure"
            );
        }

        // lsp_diagnostics({}) without `file` or `files` returns a clear usage error.
        let diag_err = registry.call_tool("lsp_diagnostics", &json!({}));
        assert!(diag_err.is_error);
        assert!(diag_err.payload["error"].as_str().unwrap().contains("file"));

        // Concurrency classification separates read-only tools from mutating tools.
        assert!(registry.is_concurrent_read_only("lsp_hover", &json!({})));
        assert!(registry.is_concurrent_read_only("lsp_implementation", &json!({})));
        assert!(registry.is_concurrent_read_only("lsp_call_hierarchy", &json!({})));
        assert!(registry.is_concurrent_read_only("rust_cargo", &json!({ "action": "cached_crates" })));
        assert!(!registry.is_concurrent_read_only("rust_cargo", &json!({ "action": "check" })));
        assert!(!registry.is_concurrent_read_only("rust_cargo", &json!({ "action": "clean" })));
        assert!(registry.is_concurrent_read_only("lsp_rename", &json!({ "apply": false })));
        assert!(!registry.is_concurrent_read_only("lsp_rename", &json!({ "apply": true })));
        assert!(registry.is_concurrent_read_only("lsp_code_actions", &json!({})));
        assert!(!registry.is_concurrent_read_only("lsp_code_actions", &json!({ "apply": 0 })));
        assert!(!registry.is_concurrent_read_only("cc_build", &json!({})));

        // Keep `tools/list` lean so every agent turn spends fewer prompt tokens. Raised from 18_000
        // in 0.6.0 for the cc_lint/cc_format split and the "use X instead" hints, which raised
        // tool-selection accuracy from 92.0% to 97.6% in eval/tool-selection.
        let list_json = serde_json::to_string(&tools).unwrap();
        assert!(
            list_json.len() < 18_500,
            "tools/list grew too large: {} bytes",
            list_json.len()
        );
    }

    #[test]
    fn unknown_params_missing_workspace_and_single_string_lists() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("proj");
        std::fs::create_dir_all(&ws).unwrap();
        let registry = ToolRegistry::new(
            InstallLayout::new(tmp.path().join("anvil")),
            ws.clone(),
            EnvMode::Sandbox(tmp.path().join("sandbox")),
        );
        let error = |tool: &str, args: Value| {
            let out = registry.call_tool(tool, &args);
            assert!(out.is_error, "{tool} should fail: {}", out.payload);
            out.payload["error"].as_str().unwrap().to_string()
        };

        // A guessed name is rejected with the declared ones instead of running on the default workspace.
        let msg = error(
            "rust_cargo",
            json!({ "action": "check", "path": ws.display().to_string() }),
        );
        assert!(
            msg.starts_with("unknown parameter `path` for tool `rust_cargo`"),
            "{msg}"
        );
        assert!(msg.contains("action (required)") && msg.contains("workspace"), "{msg}");
        let msg = error("debug_run", json!({ "program": "app", "breakpoint": "main.c:3" }));
        assert!(msg.contains("`breakpoint` (did you mean `breakpoints`?)"), "{msg}");
        let msg = error("run_program", json!({ "program": "app", "exe": "a", "timeout": 5 }));
        assert!(
            msg.starts_with("unknown parameters `exe`, `timeout` (did you mean `timeout_secs`?)"),
            "{msg}"
        );
        assert!(error("guide_list", json!({ "x": 1 })).ends_with("valid parameters: none"));
        // `null` counts as absent (clients that send every optional field).
        assert!(!registry.call_tool("guide_list", &json!({ "x": null })).is_error);

        let declared: Vec<String> = ["col", "env", "files", "filter", "workspace", "timeout_secs"]
            .map(String::from)
            .into();
        assert_eq!(closest_param("Workspace", &declared), Some("workspace"));
        assert_eq!(closest_param("worksapce", &declared), Some("workspace"));
        assert_eq!(closest_param("timeout", &declared), Some("timeout_secs"));
        assert_eq!(closest_param("env_vars", &declared), Some("env"));
        assert_eq!(closest_param("filez", &declared), Some("files"));
        for unrelated in ["cwd", "exe", "path"] {
            assert_eq!(closest_param(unrelated, &declared), None, "{unrelated}");
        }

        // A missing or non-directory `workspace` is named instead of surfacing `os error 267`.
        let missing = tmp.path().join("nao_existe").join("projeto_xyz");
        for tool in ["rust_cargo", "cc_build", "run_program"] {
            let args = json!({ "action": "check", "program": "app", "workspace": missing.display().to_string() });
            let mut args = args.as_object().unwrap().clone();
            if tool != "rust_cargo" {
                args.remove("action");
            }
            if tool != "run_program" {
                args.remove("program");
            }
            let msg = error(tool, Value::Object(args));
            assert!(
                msg.contains("directory does not exist") && msg.contains("projeto_xyz"),
                "{tool}: {msg}"
            );
        }
        let file_ws = ws.join("Cargo.toml");
        std::fs::write(&file_ws, "").unwrap();
        let msg = error(
            "rust_cargo",
            json!({ "action": "check", "workspace": file_ws.display().to_string() }),
        );
        assert!(msg.contains("must be a directory"), "{msg}");
        std::fs::remove_file(&file_ws).unwrap();
        let msg = error(
            "rust_cargo",
            json!({ "action": "check", "workspace": ws.display().to_string() }),
        );
        assert!(msg.contains("no Cargo.toml"), "{msg}");

        // Whole-value lists accept one string; argv lists stay strict.
        let one = |v: Value| string_list_lenient(&json!({ "k": v }), "k");
        assert_eq!(one(json!("main.c:3 if x > 1")).unwrap(), ["main.c:3 if x > 1"]);
        assert_eq!(one(json!(["a", "b"])).unwrap(), ["a", "b"]);
        assert!(one(json!(" ")).unwrap().is_empty());
        assert!(one(json!(3)).is_err());
        assert!(string_vec_checked(&json!({ "args": "--release -p app" }), "args").is_err());
    }

    #[test]
    fn multi_root_resolution_covers_build_lint_and_program_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let root_a = tmp.path().join("root_a");
        let root_b = tmp.path().join("root_b");
        std::fs::create_dir_all(root_a.join("src")).unwrap();
        std::fs::create_dir_all(root_b.join("src")).unwrap();
        std::fs::write(root_b.join("src").join("only_b.c"), "int main(void){return 0;}\n").unwrap();
        std::fs::write(root_b.join("app.exe"), b"").unwrap();

        let registry = ToolRegistry::new(
            InstallLayout::new(tmp.path().join("anvil")),
            root_a.clone(),
            EnvMode::Sandbox(tmp.path().join("sandbox")),
        );
        registry.set_roots(vec![root_a.clone(), root_b.clone()]);

        // Without explicit `workspace`, relative paths in secondary root resolve to `root_b`.
        assert_eq!(
            registry.absolute_if("src/only_b.c", &json!({})),
            root_b.join("src").join("only_b.c")
        );
        let (_, cwd) = registry.program_and_cwd(&json!({ "program": "app" })).unwrap();
        assert_eq!(cwd, root_b);
        assert_eq!(registry.root_containing(Path::new("src/only_b.c"), false), root_b);

        // Explicit `workspace` overrides multi-root discovery.
        assert_eq!(
            registry.absolute_if("src/only_b.c", &json!({ "workspace": root_a.display().to_string() })),
            root_a.join("src").join("only_b.c")
        );

        // Relative `output` resolves against the root containing `files[0]` (`root_b`), not `root_a`.
        let req = registry
            .cc_build_request(
                &json!({ "output": "out/app.exe" }),
                vec![root_b.join("src").join("only_b.c")],
            )
            .unwrap();
        assert_eq!(req.output, Some(root_b.join("out").join("app.exe")));
    }

    #[test]
    fn custom_local_guide_validation_and_parameter_edge_cases() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = InstallLayout::new(tmp.path().join("anvil"));
        std::fs::create_dir_all(layout.skills_dir()).unwrap();
        std::fs::write(layout.skills_dir().join("custom-team.md"), "# Team Guide\n").unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let registry = ToolRegistry::new(layout, ws.clone(), EnvMode::Sandbox(tmp.path().join("sandbox")));

        // Custom local skill in ANVIL_HOME/skills/ is readable via `guide_read`.
        let res = registry.call_tool("guide_read", &json!({ "name": "custom-team" }));
        assert!(!res.is_error, "{:?}", res.payload);
        assert_eq!(res.payload["content"], "# Team Guide\n");

        // Unknown guide still errors clearly with available guides.
        let bad_guide = registry.call_tool("guide_read", &json!({ "name": "nonexistent-guide" }));
        assert!(bad_guide.is_error);
        assert!(bad_guide.payload["error"].as_str().unwrap().contains("unknown guide"));

        // `lsp_symbols` rejects unknown `language` hints instead of silently ignoring them.
        let bad_lang = registry.call_tool("lsp_symbols", &json!({ "query": "main", "language": "python" }));
        assert!(bad_lang.is_error);
        assert!(
            bad_lang.payload["error"]
                .as_str()
                .unwrap()
                .contains("invalid parameter `language`"),
            "{}",
            bad_lang.payload
        );

        // Multi-file `lsp_diagnostics` reports `ok: false`, `complete: false`, and `summary` on errors.
        let diag = registry.call_tool("lsp_diagnostics", &json!({ "files": ["missing1.rs", "missing2.rs"] }));
        assert!(diag.is_error);
        assert_eq!(diag.payload["ok"], false);
        assert_eq!(diag.payload["complete"], false);
        assert!(diag.payload["summary"].as_str().unwrap().contains("failed"));

        // `cc_build` rejects drive-relative outputs and trailing directory slashes.
        assert!(registry
            .cc_build_request(&json!({ "output": "C:nested/app.exe" }), vec![])
            .is_err());
        assert!(registry
            .cc_build_request(&json!({ "output": "out/dir/" }), vec![])
            .is_err());

        // `int_value` rejects 2^63 (must not saturate to `i64::MAX`), and `end_line` rejects > u32::MAX.
        assert_eq!(int_value(&json!(9_223_372_036_854_775_808.0_f64)), None);
        let src = ws.join("a.rs");
        std::fs::write(&src, "fn main() {}\n").unwrap();
        let bad_end = registry.call_tool(
            "lsp_code_actions",
            &json!({ "file": "a.rs", "line": 1, "col": 1, "end_line": 5_000_000_000_i64 }),
        );
        assert!(bad_end.is_error);
        assert!(bad_end.payload["error"].as_str().unwrap().contains("end_line"));
    }
}
