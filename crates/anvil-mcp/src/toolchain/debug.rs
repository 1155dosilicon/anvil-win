//! `debug_run`: LLDB batch sessions (breakpoints with conditions and ignore counts, crash backtraces).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anvil_core::InstallLayout;
use anvil_env::dispatch::ToolEnv;
use anvil_env::process::repair_console_mojibake;
use serde::Serialize;

use crate::diag::{describe_stop_reason, parse_lldb, strip_ansi, LldbOutcome};

use super::program::resolve_program;
use super::report::{clean_text, is_false, truncate_tail, VERBOSE_OUTPUT_CHARS};
use super::{path_fallback_warning, require_tool, CallContext, ToolchainSource};

/// LLDB transcript kept by default.
const DEBUG_TRANSCRIPT_CHARS: usize = 4_000;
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
    pub ok: bool,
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
    pub duration_ms: u64,
    /// LLDB transcript (program output included), omitted when structured backtrace/variables
    /// already cover the stop and no custom `commands` were requested (`verbose: true` includes it).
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
        (
            format!("breakpoint set --file \"{}\" --line {line}", escape_lldb_arg(file)),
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
        if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
            continue;
        }
        let rest_trimmed = rest.trim();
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
                return Some((file, line, rest_trimmed));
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
        let cond = cond.trim();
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

/// LLDB batch arguments: optional stdin/env, breakpoints, `run`, then backtrace + locals wherever the
/// program stopped (breakpoint via `-o`, crash via `-k`).
fn lldb_args(req: &DebugRequest, program: &Path, stdin_file: Option<&Path>) -> Vec<String> {
    let mut args = vec!["-b".to_string(), "--no-lldbinit".to_string()];
    let mut one = |flag: &str, cmd: String| {
        args.push(flag.to_string());
        args.push(cmd);
    };
    if let Some(path) = stdin_file {
        one(
            "-o",
            format!(
                "settings set target.input-path {}",
                sanitize_lldb_raw(&path.display().to_string())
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
    one("-o", "run".into());
    let inspect: Vec<String> = ["thread backtrace".to_string(), "frame variable".to_string()]
        .into_iter()
        .chain(req.commands.iter().cloned())
        .collect();
    if !req.breakpoints.is_empty() {
        for c in &inspect {
            one("-o", c.clone());
        }
    }
    for c in &inspect {
        one("-k", c.clone());
    }
    one("-k", "quit".into());
    args.push("--".into());
    args.push(program.display().to_string());
    args.extend(req.args.iter().cloned());
    args
}

fn debug_summary(o: &LldbOutcome, timed_out: bool, cancelled: bool, timeout: Duration) -> String {
    if cancelled {
        return "debug session cancelled".into();
    }
    if timed_out {
        return format!(
            "debug session timed out after {}s (program still running? pass a larger timeout_secs)",
            timeout.as_secs()
        );
    }
    if !o.launched {
        return "lldb could not launch the program; see transcript".into();
    }
    let bp_warn = if o.unresolved_breakpoints.is_empty() {
        String::new()
    } else {
        let joined = o
            .unresolved_breakpoints
            .iter()
            .map(|s| s.trim_end_matches('.'))
            .collect::<Vec<_>>()
            .join(", ");
        format!(" (warning: unresolved breakpoint(s): {joined})")
    };
    let top = o.backtrace.iter().find(|f| f.file.is_some()).or(o.backtrace.first());
    let at = top
        .map(|f| match (&f.file, f.line) {
            (Some(file), Some(line)) => format!(" in {} ({file}:{line})", f.function),
            _ => format!(" in {}", f.function),
        })
        .unwrap_or_default();
    match (&o.stop_reason, o.exit_status) {
        (Some(r), _) if r.starts_with("breakpoint") => format!("stopped at {r}{at}{bp_warn}"),
        (Some(r), _) => {
            let what = describe_stop_reason(r).map(|d| format!("{d}: ")).unwrap_or_default();
            format!("crashed: {what}{r}{at}{bp_warn}")
        }
        (None, Some(code)) => format!("program exited with status {code} (no crash){bp_warn}"),
        (None, None) => format!("program finished; see transcript{bp_warn}"),
    }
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
    let warnings: Vec<String> = path_fallback_warning(layout, "lldb", &lldb).into_iter().collect();
    // Use a TempDir + closed file so Windows never hits a sharing violation when LLDB opens stdin.
    let _stdin_dir = match &req.stdin {
        Some(text) => {
            let dir = tempfile::tempdir().map_err(|e| format!("failed to create stdin temp dir for lldb: {e}"))?;
            let path = dir.path().join("stdin.txt");
            std::fs::write(&path, text.as_bytes()).map_err(|e| format!("failed to write stdin temp file: {e}"))?;
            Some((dir, path))
        }
        None => None,
    };
    let stdin_path = _stdin_dir.as_ref().map(|(_, p)| p.as_path());
    let args = lldb_args(req, &program, stdin_path);
    let mut cmd = Command::new(&lldb.path);
    cmd.args(&args).current_dir(&req.cwd);
    if lldb.source == ToolchainSource::Anvil {
        ToolEnv::for_layout(layout).apply(&mut cmd);
    }
    let out = ctx
        .run(&mut cmd, req.timeout, "lldb", None)
        .map_err(|e| format!("failed to run lldb: {e}"))?;
    let raw_transcript = clean_transcript(&format!("{}\n{}", out.stdout, out.stderr));
    let mut outcome = parse_lldb(&raw_transcript);
    if !ctx.verbose {
        outcome.shorten_backtrace();
    }
    let summary = debug_summary(&outcome, out.timed_out(), out.cancelled, req.timeout);
    let omit_transcript = !ctx.verbose
        && outcome.launched
        && !outcome.backtrace.is_empty()
        && req.commands.is_empty()
        && !out.timed_out()
        && !out.cancelled;
    let (transcript, truncated, transcript_omitted) = if omit_transcript {
        (String::new(), false, !raw_transcript.trim().is_empty())
    } else {
        let limit = if ctx.verbose {
            VERBOSE_OUTPUT_CHARS
        } else {
            DEBUG_TRANSCRIPT_CHARS
        };
        let (t, trunc) = truncate_tail(raw_transcript.trim(), limit);
        (t, trunc, false)
    };
    Ok(DebugReport {
        ok: outcome.launched && !out.timed_out() && !out.cancelled,
        summary,
        program,
        outcome,
        warnings,
        timed_out: out.timed_out(),
        cancelled: out.cancelled,
        duration_ms: out.elapsed.as_millis() as u64,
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
        let args = lldb_args(&req, Path::new("C:\\w\\app.exe"), Some(Path::new("C:\\tmp\\in.txt")));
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
        let args = lldb_args(&no_bp, Path::new("app.exe"), None);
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
