//! `debug_run`: LLDB batch sessions (breakpoints with conditions and ignore counts, crash backtraces).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anvil_core::InstallLayout;
use anvil_env::dispatch::ToolEnv;
use anvil_env::process::repair_console_mojibake;
use serde::Serialize;

use crate::diag::{
    describe_stop_reason, parse_lldb, strip_ansi, LldbOutcome, LLDB_BREAKPOINT_MARKER, LLDB_FILE_MARKER,
    LLDB_FRAME_MARKER, LLDB_RUNTIME_MARKER,
};

use super::program::{missing_dll_message, resolve_program};
use super::report::{clean_text, is_false, truncate_middle, truncate_tail, SLOW_RUN, VERBOSE_OUTPUT_CHARS};
use super::{path_fallback_warning, require_tool, CallContext, ToolchainSource};

/// LLDB transcript kept by default.
const DEBUG_TRANSCRIPT_CHARS: usize = 4_000;
/// Program output kept next to a crash or panic.
const DEBUG_OUTPUT_CHARS: usize = 1_500;
/// Frames the script looks at; deeper backtraces are shortened anyway.
const SCRIPT_FRAMES: usize = 100;

/// LLDB `script` that lists the frames of the runtime (`anvil-runtime 0,1,2`: Rust's `std`, libc++, the
/// CRT startup) and finds the first one whose source file exists here and is not one of those
/// (`anvil-frame 3`). With `select`, that frame becomes the current one.
fn frame_script(toolchains: &Path, select: bool) -> String {
    let toolchains = toolchains.display().to_string().replace('\\', "/").to_lowercase();
    let toolchains = toolchains.replace('\'', "\\'");
    let find = format!(
        "import os, itertools; \
         fs=[(x.idx, (x.line_entry.file.fullpath or '').replace(chr(92), '/').lower(), x.line_entry.file.fullpath) for x in itertools.islice(lldb.thread, {SCRIPT_FRAMES})]; \
         rt=[i for i, p, o in fs if p.startswith(('/rustc/', '/home/runner/work/llvm-mingw/', '{toolchains}/')) or '/rustlib/src/rust/' in p]; \
         print('{LLDB_RUNTIME_MARKER}' + ','.join(map(str, rt))); \
         _=[print('{LLDB_FILE_MARKER}%d|%s' % (i, o)) for i, p, o in fs if o and i not in rt]"
    );
    if !select {
        return find;
    }
    format!(
        "{find}; u=next((i for i, p, o in fs if i not in rt and os.path.isfile(p)), 0); \
         print('{LLDB_FRAME_MARKER}%d' % u); u and lldb.thread.SetSelectedFrame(u)"
    )
}

/// LLDB `script` that lists where each breakpoint resolved (`anvil-bp 1|12|C:\p\src\main.rs`).
fn breakpoint_script() -> String {
    format!(
        "_=[print('{LLDB_BREAKPOINT_MARKER}%d|%d|%s' % (b.GetID(), e.line, e.file.fullpath)) \
         for b in lldb.target.breakpoint_iter() for l in b for e in [l.GetAddress().line_entry] if e.file.fullpath]"
    )
}

/// LLDB takes the next line with code when the requested one has none, and a bare file name matches
/// every file of that name, dependencies included: say so instead of stopping somewhere else.
fn breakpoint_notes(specs: &[String], locations: &[(u32, u32, String)]) -> Vec<String> {
    let mut notes = Vec::new();
    for (id, spec) in (1..).zip(specs) {
        let Some((file, line, _)) = split_file_line_and_rest(spec.trim()) else {
            continue;
        };
        let found: BTreeSet<(&str, u32)> = locations
            .iter()
            .filter(|(n, ..)| *n == id)
            .map(|(_, l, f)| (f.as_str(), *l))
            .collect();
        let files: BTreeSet<&str> = found.iter().map(|(f, _)| *f).collect();
        if files.len() > 1 {
            let shown: Vec<&str> = files.iter().take(3).copied().collect();
            notes.push(format!(
                "`{file}:{line}` matches {} files, pass more of the path: {}{}",
                files.len(),
                shown.join(", "),
                if files.len() > 3 { ", ..." } else { "" }
            ));
        } else if let Some((path, moved)) = found.first().filter(|_| found.iter().all(|(_, l)| *l != line)) {
            notes.push(format!(
                "breakpoint `{file}:{line}` moved to {path}:{moved}, the next line with code"
            ));
        }
    }
    notes
}

pub struct DebugRequest {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub stdin: Option<String>,
    pub env: BTreeMap<String, String>,
    /// `file:line` or a function name.
    pub breakpoints: Vec<String>,
    /// Extra LLDB commands run where the program stopped (`p x`, `frame select 1`, ...).
    pub commands: Vec<String>,
    pub timeout: Duration,
}

#[derive(Debug, Clone, Serialize)]
pub struct DebugReport {
    /// The debug session worked; `state` tells how the program did.
    pub ok: bool,
    pub state: DebugState,
    pub summary: String,
    pub program: PathBuf,
    #[serde(flatten)]
    pub outcome: LldbOutcome,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(skip_serializing_if = "is_false")]
    pub timed_out: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub cancelled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// What the program printed before it crashed, panicked or exited.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub program_output: String,
    /// Output of the caller's `commands`; the whole LLDB transcript with `verbose: true` or when
    /// the program did not run to a stop or an exit.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub transcript: String,
    #[serde(skip_serializing_if = "is_false")]
    pub truncated: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub transcript_omitted: bool,
}

/// Escape a value for an LLDB double-quoted command argument and strip line breaks/NULs.
fn escape_lldb_arg(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\r' | '\n' | '\0' => {}
            '\\' | '"' => {
                out.push('\\');
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

/// Parse a breakpoint specification into an LLDB `breakpoint set` command.
///
/// Supported forms:
/// * `file:line` (paths preserved so `a/mod.rs:10` disambiguates from `b/mod.rs:10`)
/// * `function_name`
/// * Optional trailing modifiers: `ignore <N>` and/or `if <condition>`
///   (e.g. `src/main.cpp:42 ignore 10 if i == 50`, `process if ptr == 0`).
fn breakpoint_command(spec: &str) -> String {
    let spec = spec.trim();

    // First try matching `<file>:<line>[ <modifiers>]` by finding `:<digits>` followed by
    // end-of-string or whitespace. This keeps spaces/keywords inside file paths intact.
    let (base_cmd, modifiers) = if let Some((file, line, rest)) = split_file_line_and_rest(spec) {
        // `file:line:col`, as compilers print it.
        let (column, rest) = split_column(rest);
        (
            format!(
                "breakpoint set --file \"{}\" --line {line}{column}",
                escape_lldb_arg(file)
            ),
            rest,
        )
    } else {
        let (loc, rest) = split_name_and_modifiers(spec);
        (format!("breakpoint set --name \"{}\"", escape_lldb_arg(loc)), rest)
    };

    let (ignore_count, condition) = parse_breakpoint_modifiers(modifiers);
    let mut cmd = base_cmd;
    if let Some(n) = ignore_count {
        cmd.push_str(&format!(" --ignore-count {n}"));
    }
    if let Some(cond) = condition {
        cmd.push_str(&format!(" --condition \"{}\"", escape_lldb_arg(cond)));
    }
    cmd
}

/// `:7 if x` → (` --column 7`, `if x`).
fn split_column(rest: &str) -> (String, &str) {
    let Some(after) = rest.strip_prefix(':') else {
        return (String::new(), rest);
    };
    let digits = after.bytes().take_while(|b| b.is_ascii_digit()).count();
    (format!(" --column {}", &after[..digits]), after[digits..].trim())
}

/// Split `<file>:<line>[ <rest>]` where `<line>` is a positive integer followed by end or whitespace.
fn split_file_line_and_rest(spec: &str) -> Option<(&str, u32, &str)> {
    // Search colons left-to-right so `:<digits>` inside a trailing `if` ternary expression
    // (e.g. `main.cpp:42 if ok ? 1 :2`) never hijacks the real `:line`.
    for (colon, _) in spec.match_indices(':') {
        let raw_file = &spec[..colon];
        let file = raw_file.trim();
        if file.is_empty() || raw_file.ends_with(char::is_whitespace) || raw_file.ends_with(':') {
            continue;
        }
        // Ignore a Windows drive letter like `C:\...`.
        if colon == 1 && file.as_bytes()[0].is_ascii_alphabetic() {
            continue;
        }
        // Reject colons that appear inside an `if` condition expression (e.g. ternary `? ... :`,
        // string literal `"a/b:2"`, or bare function name `fn if a?1:2`), while still allowing
        // paths whose directory name contains `if` (e.g. `C:\foo if bar\main.cpp:17`).
        if let Some((_, after_if)) = file.split_once(" if ") {
            if after_if.contains(['?', '"', '<', '>', '*', '|', '=']) || !after_if.contains(['/', '\\']) {
                continue;
            }
        }
        let after = &spec[colon + 1..];
        let digits_len = after.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits_len == 0 {
            continue;
        }
        let rest = &after[digits_len..];
        let col_len = rest
            .strip_prefix(':')
            .map(|r| r.bytes().take_while(|b| b.is_ascii_digit()).count())
            .filter(|n| *n > 0)
            .map_or(0, |n| n + 1);
        let modifiers = &rest[col_len..];
        if !modifiers.is_empty() && !modifiers.starts_with(char::is_whitespace) {
            continue;
        }
        let rest_trimmed = modifiers.trim();
        let valid_rest = rest_trimmed.is_empty()
            || rest_trimmed.starts_with("if ")
            || rest_trimmed.strip_prefix("ignore ").is_some_and(|s| {
                s.split_whitespace()
                    .next()
                    .is_some_and(|tok| tok.parse::<u32>().is_ok())
            });
        if !valid_rest {
            continue;
        }
        if let Ok(line) = after[..digits_len].parse::<u32>() {
            if line >= 1 {
                return Some((file, line, rest.trim()));
            }
        }
    }
    None
}

fn split_name_and_modifiers(spec: &str) -> (&str, &str) {
    let if_pos = spec.find(" if ");
    let ign_pos = spec.find(" ignore ").filter(|&pos| {
        let after = spec[pos + " ignore ".len()..].trim_start();
        after
            .split_whitespace()
            .next()
            .is_some_and(|tok| tok.parse::<u32>().is_ok())
    });
    let split_at = match (if_pos, ign_pos) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    match split_at {
        Some(pos) if !spec[..pos].trim().is_empty() => (spec[..pos].trim(), spec[pos..].trim()),
        _ => (spec, ""),
    }
}

fn parse_breakpoint_modifiers(raw: &str) -> (Option<u32>, Option<&str>) {
    let mut s = raw.trim();
    if s.is_empty() {
        return (None, None);
    }
    let mut ignore_count: Option<u32> = None;
    let mut condition: Option<&str> = None;
    if let Some(after) = s.strip_prefix("ignore ") {
        let after = after.trim_start();
        let digits_len = after.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits_len > 0 {
            if let Ok(n) = after[..digits_len].parse::<u32>() {
                let tail = after[digits_len..].trim_start();
                if tail.is_empty() || tail.starts_with("if ") {
                    ignore_count = Some(n);
                    s = tail;
                }
            }
        }
    }
    if let Some(cond) = s.strip_prefix("if ") {
        let mut cond = cond.trim();
        // Also `if <condition> ignore <N>`: `ignore 2` can never end a C++ or Rust expression.
        if let Some((before, n)) = cond.rsplit_once(" ignore ") {
            if let (None, Ok(n)) = (ignore_count, n.trim().parse()) {
                ignore_count = Some(n);
                cond = before.trim();
            }
        }
        if !cond.is_empty() {
            condition = Some(cond);
        }
    }
    (ignore_count, condition)
}

/// Strip line breaks and NULs for raw LLDB settings arguments (`target.input-path`).
fn sanitize_lldb_raw(s: &str) -> String {
    s.chars().filter(|c| !matches!(c, '\r' | '\n' | '\0')).collect()
}

/// What `run_debug` found out about the program before starting LLDB.
#[derive(Default)]
struct DebugSetup {
    /// File the program reads as stdin.
    stdin_file: Option<PathBuf>,
    /// Where the program's stderr goes: through LLDB's console it can show up anywhere after the stop.
    stderr_file: Option<PathBuf>,
    /// Rust's own LLDB formatters (`Vec`, `String`, `HashMap`...).
    rust_formatters: Option<PathBuf>,
    /// Stop where a Rust panic starts, while its caller is still on the stack.
    break_on_panic: bool,
    /// LLDB can run Python: tell runtime frames apart and, after a crash, inspect the first user
    /// frame. Holds Anvil's `toolchains` directory.
    frame_script: Option<PathBuf>,
}

/// LLDB batch arguments: optional stdin/env, breakpoints, `run`, then backtrace + locals wherever the
/// program stopped (breakpoint via `-o`, crash via `-k`).
fn lldb_args(req: &DebugRequest, program: &Path, setup: &DebugSetup) -> Vec<String> {
    let mut args = vec!["-b".to_string(), "--no-lldbinit".to_string()];
    let mut one = |flag: &str, cmd: String| {
        args.push(flag.to_string());
        args.push(cmd);
    };
    for (setting, file) in [("input", &setup.stdin_file), ("error", &setup.stderr_file)] {
        if let Some(path) = file {
            one(
                "-o",
                format!(
                    "settings set target.{setting}-path {}",
                    sanitize_lldb_raw(&path.display().to_string())
                ),
            );
        }
    }
    if let Some(script) = &setup.rust_formatters {
        one(
            "-o",
            format!(
                "command script import \"{}\"",
                escape_lldb_arg(&script.display().to_string())
            ),
        );
    }
    for (k, v) in &req.env {
        one(
            "-o",
            format!(
                "settings append target.env-vars \"{}\"",
                escape_lldb_arg(&format!("{k}={v}"))
            ),
        );
    }
    for bp in &req.breakpoints {
        one("-o", breakpoint_command(bp));
    }
    if setup.break_on_panic {
        one("-o", "breakpoint set --name rust_panic".into());
    }
    if setup.frame_script.is_some() && !req.breakpoints.is_empty() {
        one("-o", format!("script {}", breakpoint_script()));
    }
    one("-o", "run".into());
    let inspect = |user_frame: bool| {
        let mut cmds = vec!["thread backtrace".to_string()];
        if let Some(toolchains) = &setup.frame_script {
            cmds.push(format!("script {}", frame_script(toolchains, user_frame)));
        }
        cmds.push("frame variable".into());
        cmds.extend(req.commands.iter().cloned());
        cmds
    };
    if !req.breakpoints.is_empty() || setup.break_on_panic {
        for c in inspect(setup.break_on_panic) {
            one("-o", c);
        }
    }
    for c in inspect(true) {
        one("-k", c);
    }
    one("-k", "quit".into());
    args.push("--".into());
    args.push(program.display().to_string());
    args.extend(req.args.iter().cloned());
    args
}

/// Where execution stood when the structured fields were taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DebugState {
    Breakpoint,
    Crashed,
    Panicked,
    /// Any other stop (a step, a watchpoint...).
    Stopped,
    Exited,
    TimedOut,
    Cancelled,
    NotLaunched,
}

fn debug_state(o: &LldbOutcome, panic_breakpoint: bool, timed_out: bool, cancelled: bool) -> DebugState {
    if cancelled {
        return DebugState::Cancelled;
    }
    if timed_out {
        return DebugState::TimedOut;
    }
    if !o.launched {
        return DebugState::NotLaunched;
    }
    match o.stop_reason.as_deref() {
        Some(r) if r.starts_with("breakpoint") && panic_breakpoint => DebugState::Panicked,
        Some(r) if r.starts_with("breakpoint") => DebugState::Breakpoint,
        Some(r) if r.starts_with("Exception ") || r.starts_with("signal ") => DebugState::Crashed,
        Some(_) => DebugState::Stopped,
        None => DebugState::Exited,
    }
}

/// ` in main (main.rs:8)`: the frame `variables` belong to, else the first one with a source line.
fn stop_location(o: &LldbOutcome) -> String {
    let user_frame = o
        .variables_frame
        .and_then(|n| o.backtrace.iter().find(|f| f.index == n));
    user_frame
        .or_else(|| o.backtrace.iter().find(|f| f.file.is_some()))
        .or(o.backtrace.first())
        .map(|f| match (&f.file, f.line) {
            (Some(file), Some(line)) => {
                let name = file.rsplit(['\\', '/']).next().unwrap_or(file);
                format!(" in {} ({name}:{line})", f.function)
            }
            _ => format!(" in {}", f.function),
        })
        .unwrap_or_default()
}

fn debug_summary(o: &LldbOutcome, state: DebugState, has_breakpoints: bool, output: &str, timeout: Duration) -> String {
    let mut notes = Vec::new();
    if !o.unresolved_breakpoints.is_empty() {
        let joined: Vec<&str> = o
            .unresolved_breakpoints
            .iter()
            .map(|s| s.trim_end_matches('.'))
            .collect();
        notes.push(format!("unresolved breakpoint(s): {}", joined.join(", ")));
    }
    if let Some(detail) = o.bad_conditions.first() {
        notes.push(format!(
            "invalid condition, stopped as if there were none: breakpoint {}",
            detail.trim_end_matches('.')
        ));
    }
    let at = stop_location(o);
    let reason = o.stop_reason.as_deref().unwrap_or_default();
    let text = match state {
        DebugState::Cancelled => return "debug session cancelled".into(),
        DebugState::TimedOut => {
            return format!(
                "debug session timed out after {}s (program still running or stuck? set a breakpoint, or pass a larger timeout_secs)",
                timeout.as_secs()
            )
        }
        DebugState::NotLaunched => return "lldb could not launch the program; see transcript".into(),
        DebugState::Breakpoint => format!("stopped at {reason}{at}"),
        DebugState::Stopped => format!("stopped ({reason}){at}"),
        DebugState::Panicked => format!("Rust panic{at}{}", panic_message(output)),
        DebugState::Crashed => {
            let what = describe_stop_reason(reason)
                .map(|d| format!("{d}: "))
                .unwrap_or_default();
            // The heap checker reports corruption with a breakpoint exception inside ntdll.
            let in_ntdll = o
                .backtrace
                .first()
                .and_then(|f| f.module.as_deref())
                .is_some_and(|m| m.eq_ignore_ascii_case("ntdll.dll"));
            let heap = if in_ntdll && reason.starts_with("Exception 0x80000003") {
                "; probably heap corruption found by Windows, build with sanitizers [\"address\"] to find its origin"
            } else {
                ""
            };
            format!("crashed: {what}{reason}{at}{heap}")
        }
        DebugState::Exited => {
            if has_breakpoints {
                let which = if o.unresolved_breakpoints.is_empty() {
                    "no breakpoint"
                } else {
                    "the other breakpoint(s) never"
                };
                notes.push(format!(
                    "{which} stopped it: line not reached, or `if`/`ignore` never met"
                ));
            }
            match o.exit_status {
                Some(code) => format!("program exited with status {code} (no crash)"),
                None => "program finished; see transcript".into(),
            }
        }
    };
    if notes.is_empty() {
        text
    } else {
        format!("{text} (warning: {})", notes.join("; "))
    }
}

/// `: index out of bounds: ...` from the panic the program printed.
fn panic_message(output: &str) -> String {
    let mut lines = output.lines().skip_while(|l| !l.contains(" panicked at "));
    lines
        .nth(1)
        .map(|l| format!(": {}", l.trim()))
        .filter(|l| l.len() > 2)
        .unwrap_or_default()
}

/// What the program printed between `run` and the first stop.
fn program_output(stdout: &str) -> String {
    let is_process_line = |l: &str, what: &str| {
        l.strip_prefix("Process ")
            .and_then(|r| r.split_once(' '))
            .is_some_and(|(pid, rest)| pid.bytes().all(|b| b.is_ascii_digit()) && rest.starts_with(what))
    };
    stdout
        .lines()
        .skip_while(|l| *l != "(lldb) run")
        .skip(1)
        .take_while(|l| !l.starts_with("(lldb) ") && !is_process_line(l, "stopped"))
        .filter(|l| !is_process_line(l, "launched") && !is_process_line(l, "exited"))
        .collect::<Vec<_>>()
        .join("\n")
        .trim_matches('\n')
        .to_string()
}

/// Split the transcript where the caller's `commands` begin: after Anvil's own `frame variable`.
/// The structured fields describe the stop before them, whatever `continue` or `step` do later.
fn split_at_commands(stdout: &str) -> (&str, &str) {
    let mut offset = 0;
    let mut inspected = false;
    let mut ran = false;
    for line in stdout.split_inclusive('\n') {
        let t = line.trim_end();
        if inspected && t.starts_with("(lldb) ") {
            return stdout.split_at(offset);
        }
        ran |= t == "(lldb) run";
        inspected |= ran && t == "(lldb) frame variable";
        offset += line.len();
    }
    (stdout, "")
}

/// Commands LLDB never ran: in batch mode it stops at the first one that fails.
fn commands_not_run<'a>(commands: &'a [String], transcript: &str) -> &'a [String] {
    let mut echoed = transcript
        .lines()
        .filter_map(|l| l.strip_prefix("(lldb) "))
        .map(str::trim);
    let ran = commands.iter().take_while(|c| echoed.any(|e| e == c.trim())).count();
    &commands[ran..]
}

/// Rust's standard library puts its source paths (`/rustc/<hash>/library/...`) in every binary.
fn is_rust_program(program: &Path) -> bool {
    std::fs::read(program).is_ok_and(|bytes| bytes.windows(7).any(|w| w == b"/rustc/"))
}

/// LLDB relays the program's output through a pseudoconsole, which adds cursor escapes and
/// padding and decodes UTF-8 with the OEM code page: undo all three.
fn clean_transcript(raw: &str) -> String {
    let text = clean_text(raw);
    let lines: Vec<String> = text
        .split('\n')
        .map(|line| {
            if line.contains('\u{1b}') {
                strip_ansi(line).trim_end().to_string()
            } else {
                line.to_string()
            }
        })
        .collect();
    repair_console_mojibake(&lines.join("\n"))
}

/// Run a program under `lldb -b`: stops at breakpoints or crashes and returns the stop
/// reason, a parsed backtrace and frame-0 locals.
pub fn run_debug(layout: &InstallLayout, req: &DebugRequest, ctx: &CallContext) -> Result<DebugReport, String> {
    let program = resolve_program(&req.program, &req.cwd)?;
    let lldb = require_tool(layout, "lldb")?;
    let mut warnings: Vec<String> = path_fallback_warning(layout, "lldb", &lldb).into_iter().collect();
    // Use a TempDir + closed file so Windows never hits a sharing violation when LLDB opens stdin.
    // Without `stdin` the program gets an empty one, as in `run_program`: LLDB's pseudoconsole never
    // reaches end of file, so a program that reads it would hang until the timeout.
    let stdin_dir = tempfile::tempdir().map_err(|e| format!("failed to create stdin temp dir for lldb: {e}"))?;
    let stdin_file = stdin_dir.path().join("stdin.txt");
    std::fs::write(&stdin_file, req.stdin.as_deref().unwrap_or_default())
        .map_err(|e| format!("failed to write stdin temp file: {e}"))?;
    let stderr_file = stdin_dir.path().join("stderr.txt");
    std::fs::write(&stderr_file, "").map_err(|e| format!("failed to create stderr temp file: {e}"))?;
    let own_lldb = lldb.source == ToolchainSource::Anvil;
    let rust = own_lldb && is_rust_program(&program);
    let setup = DebugSetup {
        stdin_file: Some(stdin_file),
        stderr_file: Some(stderr_file.clone()),
        rust_formatters: Some(layout.toolchains_dir().join("rust/lib/rustlib/etc/lldb_lookup.py"))
            .filter(|p| rust && p.is_file()),
        // With breakpoints the caller chose where to stop; a caught panic must not come first.
        break_on_panic: rust && req.breakpoints.is_empty(),
        frame_script: own_lldb.then(|| layout.toolchains_dir()),
    };
    let args = lldb_args(req, &program, &setup);
    let mut cmd = Command::new(&lldb.path);
    cmd.args(&args).current_dir(&req.cwd);
    if lldb.source == ToolchainSource::Anvil {
        ToolEnv::for_layout(layout).apply(&mut cmd);
    }
    let out = ctx
        .run(&mut cmd, req.timeout, "lldb", None)
        .map_err(|e| format!("failed to run lldb: {e}"))?;
    let stdout = clean_transcript(&out.stdout);
    let stderr = clean_transcript(&out.stderr);
    let program_stderr = std::fs::read(&stderr_file).unwrap_or_default();
    let program_stderr = clean_text(&String::from_utf8_lossy(&program_stderr));
    let mut raw_transcript = format!("{stdout}\n{stderr}");
    if !program_stderr.trim().is_empty() {
        raw_transcript.push_str(&format!("\n[program stderr]\n{program_stderr}"));
    }
    let (before, after) = if req.commands.is_empty() {
        (stdout.as_str(), "")
    } else {
        split_at_commands(&stdout)
    };
    // The prompt line ends the variables: LLDB's errors all come on stderr, after everything else.
    let mut outcome = parse_lldb(&format!("{before}\n(lldb) errors\n{stderr}"));
    // LLDB reports the launch late: a program killed by the timeout did run.
    outcome.launched |= out.timed_out() && stdout.lines().any(|l| l == "(lldb) run");
    let state = debug_state(&outcome, setup.break_on_panic, out.timed_out(), out.cancelled);
    if !ctx.verbose {
        // A panic starts in the runtime; any other stop there is worth showing.
        outcome.drop_runtime_frames(state != DebugState::Panicked);
        outcome.shorten_backtrace();
        outcome.shorten_variables();
        outcome.join_variables();
        outcome.shorten_functions();
    }
    let printed = format!("{}\n{}", program_output(&stdout), program_stderr.trim_end());
    let printed = printed.trim_matches('\n');
    let resolved = req
        .breakpoints
        .len()
        .saturating_sub(outcome.unresolved_breakpoints.len());
    let mut summary = debug_summary(&outcome, state, resolved > 0, printed, req.timeout);
    if state == DebugState::Panicked {
        // Anvil's own breakpoint, whose number means nothing to the caller.
        outcome.stop_reason = Some("Rust panic".into());
    }
    warnings.extend(breakpoint_notes(&req.breakpoints, &outcome.breakpoint_locations));
    if state == DebugState::NotLaunched && raw_transcript.to_ascii_lowercase().contains("0xc0000135") {
        if let Some(what) = missing_dll_message(layout, &program, &req.cwd, true) {
            summary = format!("program could not start: DLL not found: {what}");
        }
    }
    if !after.is_empty() {
        let end = parse_lldb(after);
        let end_state = debug_state(&end, false, false, false);
        match (end_state, end.exit_status) {
            (_, Some(code)) => summary.push_str(&format!("; after `commands`: exited with status {code}")),
            (DebugState::NotLaunched, _) => {}
            _ => summary.push_str(&format!(
                "; after `commands`: {}",
                debug_summary(&end, end_state, false, "", req.timeout)
            )),
        }
    }
    let stopped = !outcome.backtrace.is_empty();
    if stopped {
        let missed = commands_not_run(&req.commands, after);
        // The last one that ran is the one that failed (or resumed a program that then ended).
        if !missed.is_empty() {
            warnings.push(format!(
                "LLDB stopped at a failed command or at the end of the program; not run: {}",
                missed.join("; ")
            ));
        }
    }
    let settled = outcome.launched && !out.timed_out() && !out.cancelled;
    let shown = if ctx.verbose || !settled {
        raw_transcript.clone()
    } else if stopped && !req.commands.is_empty() {
        let errors: Vec<&str> = stderr
            .lines()
            .filter(|l| !l.contains("Command requires a process which is currently stopped"))
            .collect();
        format!("{after}\n{}", errors.join("\n"))
    } else {
        String::new()
    };
    let limit = if ctx.verbose {
        VERBOSE_OUTPUT_CHARS
    } else {
        DEBUG_TRANSCRIPT_CHARS
    };
    let (transcript, cut) = truncate_tail(shown.trim(), limit);
    let output_limit = match state {
        _ if ctx.verbose || !settled => 0, // already in the transcript
        DebugState::Exited => DEBUG_TRANSCRIPT_CHARS,
        _ => DEBUG_OUTPUT_CHARS,
    };
    let (program_output, output_cut) = if output_limit == 0 {
        (String::new(), false)
    } else {
        truncate_middle(printed, output_limit)
    };
    let truncated = cut || output_cut;
    let transcript_omitted = !ctx.verbose && settled;
    Ok(DebugReport {
        ok: settled,
        state,
        summary,
        program,
        outcome,
        warnings,
        timed_out: out.timed_out(),
        cancelled: out.cancelled,
        duration_ms: (ctx.verbose || out.elapsed >= SLOW_RUN).then_some(out.elapsed.as_millis() as u64),
        program_output,
        transcript,
        truncated,
        transcript_omitted,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pseudoconsole_escapes_are_removed_from_the_transcript() {
        let raw = "(lldb) run\r\n\u{1b}]0;app.exe\u{7}index is 6\u{1b}[?25l\r\nnote: x   \u{1b}[25;78H\u{1b}[?25h\r\nkept  \r\n";
        assert_eq!(clean_transcript(raw), "(lldb) run\nindex is 6\nnote: x\nkept  \n");
    }

    fn summary_of(transcript: &str, has_breakpoints: bool) -> (DebugState, String) {
        let o = parse_lldb(transcript);
        let state = debug_state(&o, false, false, false);
        let s = debug_summary(&o, state, has_breakpoints, "", Duration::from_secs(1));
        (state, s)
    }

    #[test]
    fn breakpoints_that_land_elsewhere_are_explained() {
        let specs = ["src/a.c:4 if x == 1", "lib.rs:8", "main", "a.c:9"].map(String::from);
        let at = |id, line, file: &str| (id, line, file.to_string());
        let notes = breakpoint_notes(
            &specs,
            &[
                at(1, 5, "C:\\p\\src\\a.c"),
                at(2, 8, "C:\\p\\lib.rs"),
                at(2, 419, "C:\\dep\\lib.rs"),
                at(3, 2, "C:\\p\\src\\a.c"),
                at(4, 9, "C:\\p\\src\\a.c"),
                at(4, 11, "C:\\p\\src\\a.c"),
            ],
        );
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert!(notes[0].contains("`src/a.c:4` moved to C:\\p\\src\\a.c:5"), "{notes:?}");
        assert!(
            notes[1].contains("matches 2 files") && notes[1].contains("dep"),
            "{notes:?}"
        );
    }

    #[test]
    fn only_exceptions_are_called_crashes() {
        let stop = |reason: &str| {
            format!(
                "Process 1 stopped\n* thread #1, stop reason = {reason}\n    frame #0: 0x01 a.exe`main at a.c:10:3\n"
            )
        };
        let (state, s) = summary_of(&stop("step over"), true);
        assert_eq!(
            (state, s.as_str()),
            (DebugState::Stopped, "stopped (step over) in main (a.c:10)")
        );
        let (state, s) = summary_of(
            &stop("Exception 0xc0000005 encountered at address 0x1: Access violation"),
            true,
        );
        assert_eq!(state, DebugState::Crashed);
        assert!(s.starts_with("crashed: Exception 0xc0000005"), "{s}");
    }

    #[test]
    fn breakpoints_that_never_stop_or_cannot_be_evaluated_are_reported() {
        let exited = "Process 1 launched: 'a.exe'\nProcess 1 exited with status = 0 (0x00000000)\n";
        assert!(summary_of(exited, true).1.contains("no breakpoint stopped it"));
        assert!(!summary_of(exited, false).1.contains("breakpoint"));
        let one_pending =
            format!("(lldb) breakpoint set --name \"nope\"\nBreakpoint 1: no locations (pending).\n{exited}");
        let s = summary_of(&one_pending, true).1;
        assert!(
            s.contains("unresolved breakpoint(s): nope; the other breakpoint(s) never"),
            "{s}"
        );

        let bad = concat!(
            "* thread #1, stop reason = breakpoint 1.1\n",
            "    frame #0: 0x01 a.exe`main at a.c:10:3\n",
            "(lldb) frame variable\n(int) i = 0\n",
            "error: stopped due to an error evaluating condition of breakpoint 1.1: \"nosuch == 1\"\n",
            "error: <user expression 0>:1:1: use of undeclared identifier 'nosuch'\n",
            "    1 | nosuch == 1\n      | ^~~~~~\n",
        );
        let bad = format!("Process 1 stopped\n{bad}");
        assert_eq!(parse_lldb(&bad).variables, ["(int) i = 0"]);
        let s = summary_of(&bad, true).1;
        assert!(s.contains("invalid condition") && s.contains("nosuch"), "{s}");
    }

    #[test]
    fn structured_fields_come_from_the_stop_before_the_commands() {
        let stdout = "(lldb) run\nhello\nProcess 7 launched: 'a.exe' (x86_64)\nProcess 7 stopped\n(lldb) thread backtrace\n(lldb) frame variable\n(int) i = 0\n(lldb) p i\n(int) 0\n";
        let (before, after) = split_at_commands(stdout);
        assert!(before.ends_with("(int) i = 0\n"));
        assert_eq!(after, "(lldb) p i\n(int) 0\n");
        assert_eq!(program_output(stdout), "hello");
        let commands = ["p i".to_string(), "p nosuch".to_string(), "bt".to_string()];
        assert_eq!(
            commands_not_run(&commands, "(lldb) p i\n(lldb) p nosuch\n"),
            ["bt".to_string()]
        );
    }

    #[test]
    fn lldb_arguments_cover_breakpoints_and_crashes() {
        let mut env = BTreeMap::new();
        env.insert("FOO".into(), "hello world".into());
        let req = DebugRequest {
            program: PathBuf::from("app.exe"),
            args: vec!["--x".into()],
            cwd: PathBuf::from("C:\\w"),
            stdin: Some("input\n".into()),
            env,
            breakpoints: vec!["C:\\w\\src\\main.cpp:7".into(), "compute".into()],
            commands: vec!["p total".into()],
            timeout: Duration::from_secs(5),
        };
        let setup = DebugSetup {
            stdin_file: Some(PathBuf::from("C:\\tmp\\in.txt")),
            ..DebugSetup::default()
        };
        let args = lldb_args(&req, Path::new("C:\\w\\app.exe"), &setup);
        let joined = args.join(" | ");
        assert!(
            joined.starts_with(
                "-b | --no-lldbinit | -o | settings set target.input-path C:\\tmp\\in.txt | -o | settings append target.env-vars \"FOO=hello world\" | -o | breakpoint set --file \"C:\\\\w\\\\src\\\\main.cpp\" --line 7 | -o | breakpoint set --name \"compute\" | -o | run"
            ),
            "{joined}"
        );
        assert_eq!(
            breakpoint_command("src/sub/main.cpp:42"),
            "breakpoint set --file \"src/sub/main.cpp\" --line 42"
        );
        assert!(
            joined.contains("-o | p total") && joined.contains("-k | p total"),
            "{joined}"
        );
        assert!(joined.ends_with("-k | quit | -- | C:\\w\\app.exe | --x"), "{joined}");

        let no_bp = DebugRequest {
            stdin: None,
            env: BTreeMap::new(),
            breakpoints: vec![],
            commands: vec![],
            ..req
        };
        let args = lldb_args(&no_bp, Path::new("app.exe"), &DebugSetup::default());
        assert_eq!(args.iter().filter(|a| *a == "-o").count(), 1, "only `run`: {args:?}");

        // Quotes, backslashes, and newlines in breakpoints stay safely escaped inside LLDB strings.
        assert_eq!(
            breakpoint_command("foo\"\nplatform shell calc"),
            "breakpoint set --name \"foo\\\"platform shell calc\""
        );
        assert_eq!(
            breakpoint_command(r#"weird"file.cpp:12"#),
            r#"breakpoint set --file "weird\"file.cpp" --line 12"#
        );
    }

    #[test]
    fn breakpoint_command_supports_conditions_ignore_counts_and_paths_with_spaces() {
        assert_eq!(
            breakpoint_command("src/main.cpp:42"),
            r#"breakpoint set --file "src/main.cpp" --line 42"#
        );
        assert_eq!(
            breakpoint_command("src/main.cpp:42 if i == 50"),
            r#"breakpoint set --file "src/main.cpp" --line 42 --condition "i == 50""#
        );
        assert_eq!(
            breakpoint_command("src/main.cpp:42 ignore 10"),
            r#"breakpoint set --file "src/main.cpp" --line 42 --ignore-count 10"#
        );
        assert_eq!(
            breakpoint_command("src/main.cpp:42 ignore 10 if ptr == 0"),
            r#"breakpoint set --file "src/main.cpp" --line 42 --ignore-count 10 --condition "ptr == 0""#
        );
        assert_eq!(
            breakpoint_command("src/main.cpp:42 if i > 3 ignore 2"),
            r#"breakpoint set --file "src/main.cpp" --line 42 --ignore-count 2 --condition "i > 3""#
        );
        assert_eq!(
            breakpoint_command(r"C:\a\main.cpp:42:7 if i > 3"),
            r#"breakpoint set --file "C:\\a\\main.cpp" --line 42 --column 7 --condition "i > 3""#
        );
        // Folder containing `if` / `ignore` words must not split before `:line`.
        assert_eq!(
            breakpoint_command(r"C:\what if\ignore 2\main.cpp:17 if n > 3"),
            r#"breakpoint set --file "C:\\what if\\ignore 2\\main.cpp" --line 17 --condition "n > 3""#
        );
        assert_eq!(
            breakpoint_command("process_item ignore 5 if count > 0"),
            r#"breakpoint set --name "process_item" --ignore-count 5 --condition "count > 0""#
        );
        assert_eq!(
            breakpoint_command("my_ns::run if x == \"hi\"\nquit"),
            r#"breakpoint set --name "my_ns::run" --condition "x == \"hi\"quit""#
        );
        // Ternary colons inside `if` conditions must not be misparsed as `file:line`.
        assert_eq!(
            breakpoint_command("src/main.cpp:42 if ok ? 1 :2"),
            r#"breakpoint set --file "src/main.cpp" --line 42 --condition "ok ? 1 :2""#
        );
        assert_eq!(
            breakpoint_command("process_item if x == (ok?1:2)"),
            r#"breakpoint set --name "process_item" --condition "x == (ok?1:2)""#
        );
        assert_eq!(
            breakpoint_command("process_item if s.flag?1:2"),
            r#"breakpoint set --name "process_item" --condition "s.flag?1:2""#
        );
        assert_eq!(
            breakpoint_command(r#"process_item if s.path == "a/b:2""#),
            r#"breakpoint set --name "process_item" --condition "s.path == \"a/b:2\"""#
        );
    }
}
