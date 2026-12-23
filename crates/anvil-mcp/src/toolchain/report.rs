//! [`ToolchainRunReport`]: the JSON every runner returns, built from [`RunParts`] by [`finish_report`]
//! (one-line `summary`, errors before warnings, raw output only when it adds information).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anvil_env::process::Captured;
use serde::Serialize;

use crate::diag::{
    compact_template_errors, describe_crash, first_error_line, sanitizer_summary, strip_asan_shadow,
    CompilerDiagnostic, TestFailure, TestSummary,
};

use super::{CallContext, ToolchainSource};

/// Output kept with `verbose: true`.
pub(super) const VERBOSE_OUTPUT_CHARS: usize = 12_000;
/// Output kept when a run failed and nothing structured explains why.
const FAIL_OUTPUT_CHARS: usize = 6_000;
/// Output kept when a run failed but diagnostics/test failures already explain it
/// (everything is in `diagnostics`/`tests`; `verbose: true` brings the raw text back).
const CONTEXT_OUTPUT_CHARS: usize = 0;
/// Output kept for `run_program` (the output *is* the result).
const PROGRAM_OUTPUT_CHARS: usize = 6_000;
/// Maximum warnings kept alongside errors when `!verbose` (errors always come first).
const MAX_WARNINGS_ON_ERROR: usize = 5;
/// Maximum warnings kept when nothing failed and `!verbose`.
const MAX_WARNINGS_ON_SUCCESS: usize = 20;
/// Examples of each warning code when the list is longer than that.
const EXAMPLES_PER_CODE: usize = 5;
/// Runs slower than this report `duration_ms`.
pub(super) const SLOW_RUN: Duration = Duration::from_secs(10);
/// Maximum errors kept when `!verbose`: later ones are usually consequences of the first.
const MAX_ERRORS: usize = 30;
/// JSON size of the errors (and, separately, of the warnings) when `!verbose`. Some MCP clients cut the
/// middle out of an error result over ~10,000 characters, which can be the part that matters.
const MAX_DIAGNOSTIC_BYTES: usize = 7_000;
/// Maximum errors and warnings (each) kept with `verbose: true`.
const MAX_VERBOSE_DIAGNOSTICS: usize = 200;

pub(super) fn is_false(b: &bool) -> bool {
    !*b
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolchainRunReport {
    pub ok: bool,
    /// One-line outcome, e.g. "cargo check failed with 1 error".
    pub summary: String,
    pub tool: String,
    /// `path` when a tool came from the PATH instead of Anvil.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub toolchain: Option<ToolchainSource>,
    #[serde(skip_serializing_if = "is_zero")]
    pub error_count: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub warning_count: usize,
    /// Errors left out of `diagnostics`: follow-ups inside toolchain headers of one that is listed,
    /// or past the cap (`verbose: true` includes them).
    #[serde(skip_serializing_if = "is_zero")]
    pub errors_omitted: usize,
    /// Warnings left out of `diagnostics` (`verbose: true` includes them).
    #[serde(skip_serializing_if = "is_zero")]
    pub warnings_omitted: usize,
    /// All warnings by code, when some were left out.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub warnings_by_code: BTreeMap<String, usize>,
    /// Notes from Anvil itself (PATH fallbacks, ignored options).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// Executed command (included with `verbose: true` or unexplained failures).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    /// Working directory (included with `verbose: true` or unexplained failures).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "is_false")]
    pub timed_out: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub cancelled: bool,
    /// For `run_program`, slow runs and `verbose: true`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(skip)]
    pub elapsed: Duration,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<CompilerDiagnostic>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tests: Option<TestSummary>,
    /// Windows crash description when a program died from an exception.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crash: Option<String>,
    /// DLLs the program imports that the Windows loader could not find.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing_dlls: Vec<String>,
    /// Single executable produced by a build (single-file C/C++, or 1-binary Cargo/CMake build).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<PathBuf>,
    /// Multiple executables produced by a Cargo/CMake build.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub executables: Vec<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compile_commands: Option<PathBuf>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub stdout: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub stderr: String,
    /// `stdout`/`stderr` were cut to their last part; pass `verbose: true` for more.
    #[serde(skip_serializing_if = "is_false")]
    pub truncated: bool,
    /// A failed run's raw output was left out because `diagnostics`/`tests` already
    /// explain the failure; pass `verbose: true` to get it. (On success raw output is
    /// always left out and nothing is flagged.) Also set when only ASan's shadow-byte
    /// dump was removed from a program's output.
    #[serde(skip_serializing_if = "is_false")]
    pub output_omitted: bool,
    /// Internal signal for the MCP dispatcher: `compile_commands.json` was generated or
    /// updated, so any cached `clangd` for this workspace should be invalidated.
    #[serde(skip)]
    pub refresh_clangd: bool,
}

/// Inputs to [`finish_report`].
pub(super) struct RunParts {
    pub(super) label: String,
    pub(super) tool: String,
    pub(super) toolchain: ToolchainSource,
    pub(super) warnings: Vec<String>,
    pub(super) command: Vec<String>,
    pub(super) cwd: PathBuf,
    pub(super) status: Option<std::process::ExitStatus>,
    pub(super) timed_out: bool,
    pub(super) cancelled: bool,
    pub(super) duration: Duration,
    pub(super) timeout: Duration,
    pub(super) stdout: String,
    pub(super) stderr: String,
    pub(super) diagnostics: Vec<CompilerDiagnostic>,
    pub(super) tests: Option<TestSummary>,
    pub(super) output: Option<PathBuf>,
    pub(super) executables: Vec<PathBuf>,
    pub(super) compile_commands: Option<PathBuf>,
    /// `run_program`: output is the result and crashes are decoded.
    pub(super) program: bool,
    pub(super) refresh_clangd: bool,
}

impl RunParts {
    pub(super) fn new(
        label: impl Into<String>,
        tool: impl Into<String>,
        toolchain: ToolchainSource,
        cwd: &Path,
    ) -> Self {
        Self {
            label: label.into(),
            tool: tool.into(),
            toolchain,
            warnings: Vec::new(),
            command: Vec::new(),
            cwd: cwd.to_path_buf(),
            status: None,
            timed_out: false,
            cancelled: false,
            duration: Duration::ZERO,
            timeout: Duration::ZERO,
            stdout: String::new(),
            stderr: String::new(),
            diagnostics: Vec::new(),
            tests: None,
            output: None,
            executables: Vec::new(),
            compile_commands: None,
            program: false,
            refresh_clangd: false,
        }
    }

    pub(super) fn set_executables(&mut self, mut exes: Vec<PathBuf>) {
        match exes.len() {
            0 => {}
            1 => self.output = exes.pop(),
            _ => self.executables = exes,
        }
    }

    pub(super) fn captured(mut self, out: &Captured, timeout: Duration) -> Self {
        self.status = out.status;
        self.timed_out = out.timed_out();
        self.cancelled = out.cancelled;
        self.duration += out.elapsed;
        self.timeout = timeout;
        self.stdout = out.stdout.clone();
        self.stderr = out.stderr.clone();
        self
    }
}

/// `\r\n` → `\n`, stray `\r` removed.
pub(super) fn clean_text(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "")
}

/// Keep the start and, mostly, the end of a program's output in about `max_chars`, cut at line breaks
/// and saying how much is missing: the first error is often at the top, the result at the bottom.
pub(super) fn truncate_middle(text: &str, max_chars: usize) -> (String, bool) {
    if text.len() <= max_chars {
        return (text.to_string(), false);
    }
    let boundary = |mut at: usize| {
        while !text.is_char_boundary(at) {
            at -= 1;
        }
        at
    };
    let head_end = boundary(max_chars / 4);
    let tail_start = boundary(text.len() - (max_chars - max_chars / 4));
    // Whole lines, unless a single line is longer than the budget.
    let head = text[..head_end].rfind('\n').map_or(&text[..head_end], |n| &text[..n]);
    let tail = &text[tail_start..];
    let tail = tail.find('\n').map_or(tail, |n| &tail[n + 1..]);
    let cut = &text[head.len()..text.len() - tail.len()];
    let lines = cut.matches('\n').count().saturating_sub(1);
    let what = if lines > 0 {
        format!("{lines} lines, {} bytes", cut.len())
    } else {
        format!("{} bytes", cut.len())
    };
    (format!("{head}\n...[{what} omitted]...\n{tail}"), true)
}

/// Drop the last diagnostics past [`MAX_DIAGNOSTIC_BYTES`]; at least one stays.
fn fit_budget(diagnostics: &mut Vec<CompilerDiagnostic>) {
    let mut used = 0;
    let fitting = diagnostics
        .iter()
        .take_while(|d| {
            used += serde_json::to_string(d).map_or(0, |s| s.len());
            used <= MAX_DIAGNOSTIC_BYTES
        })
        .count();
    diagnostics.truncate(fitting.max(1));
}

/// Of a list longer than `max`, keep a few examples of every code while there is room, in their
/// original order, so 60 unused variables do not hide the one uninitialized read.
fn pick_warnings(warnings: Vec<CompilerDiagnostic>, max: usize) -> Vec<CompilerDiagnostic> {
    if warnings.len() <= max {
        return warnings;
    }
    let mut seen: BTreeMap<Option<String>, usize> = BTreeMap::new();
    let mut ranked: Vec<(usize, usize)> = warnings
        .iter()
        .enumerate()
        .map(|(i, d)| {
            let nth = seen.entry(d.code.clone()).or_default();
            *nth += 1;
            (*nth, i)
        })
        .collect();
    // Warnings without a code have nothing in common.
    ranked.retain(|&(nth, i)| nth <= EXAMPLES_PER_CODE || warnings[i].code.is_none());
    ranked.sort_unstable();
    let mut keep: Vec<usize> = ranked.into_iter().take(max).map(|(_, i)| i).collect();
    keep.sort_unstable();
    warnings
        .into_iter()
        .enumerate()
        .filter(|(i, _)| keep.binary_search(i).is_ok())
        .map(|(_, d)| d)
        .collect()
}

/// Keep the last `max_chars` of `text`; `true` when something was cut.
/// `max_chars == 0` means "leave the output out" (see [`ToolchainRunReport::output_omitted`]).
pub(super) fn truncate_tail(text: &str, max_chars: usize) -> (String, bool) {
    if max_chars == 0 {
        return (String::new(), false);
    }
    if text.len() <= max_chars {
        return (text.to_string(), false);
    }
    // Keep the tail (compiler errors and test summaries are usually at the end).
    let mut start = text.len() - max_chars;
    while !text.is_char_boundary(start) && start < text.len() {
        start += 1;
    }
    (format!("...[truncated]...\n{}", &text[start..]), true)
}

/// The test a stack overflow killed: `thread 'tests::deep' (1234) has overflowed its stack`.
fn overflowed_test(stderr: &str) -> Option<&str> {
    stderr
        .lines()
        .find(|l| l.starts_with("thread '") && l.contains("overflowed its stack"))
        .and_then(|l| l.split('\'').nth(1))
}

/// `errors` is the total and how many of them only repeat a listed one inside toolchain headers.
fn summarize(
    p: &RunParts,
    ok: bool,
    (errors, follow_ups): (usize, usize),
    warnings: usize,
    crash: Option<&str>,
) -> String {
    let label = &p.label;
    if p.cancelled {
        return format!("{label} cancelled");
    }
    if p.timed_out {
        return format!(
            "{label} timed out after {}s (pass a larger timeout_secs)",
            p.timeout.as_secs()
        );
    }
    let warn_suffix = |n: usize| match n {
        0 => String::new(),
        1 => ", 1 warning".to_string(),
        n => format!(", {n} warnings"),
    };
    if let Some(t) = &p.tests {
        if t.failed > 0 {
            let f = t.failures.first();
            let first_line = f
                .map(|f| f.message.lines().next().unwrap_or("").to_string())
                .unwrap_or_default();
            return format!(
                "{label}: {} of {} tests failed{}{}. First failure: {}{}",
                t.failed,
                t.passed + t.failed,
                if t.ignored > 0 {
                    format!(" ({} ignored)", t.ignored)
                } else {
                    String::new()
                },
                warn_suffix(warnings),
                f.map(|f| f.name.as_str()).unwrap_or("?"),
                if first_line.is_empty() {
                    String::new()
                } else {
                    format!(": {first_line}")
                }
            );
        }
        if ok && t.passed == 0 {
            let skipped: Vec<String> = [(t.filtered_out, "filtered out"), (t.ignored, "ignored")]
                .iter()
                .filter(|(n, _)| *n > 0)
                .map(|(n, what)| format!("{n} {what}"))
                .collect();
            let why = if skipped.is_empty() {
                String::new()
            } else {
                format!(" ({})", skipped.join(", "))
            };
            return format!("{label}: no tests ran{why}{}", warn_suffix(warnings));
        }
        if ok {
            let ignored = if t.ignored > 0 {
                format!(" ({} ignored)", t.ignored)
            } else {
                String::new()
            };
            return format!(
                "{label}: all {} tests passed{ignored}{}",
                t.passed,
                warn_suffix(warnings)
            );
        }
    }
    if p.program {
        let code = p.status.and_then(|s| s.code());
        let sanitizer = sanitizer_summary(&p.stderr)
            .map(|s| format!(": {s}"))
            .unwrap_or_default();
        return match (crash, code) {
            (Some(c), _) => format!("program crashed: {c}{sanitizer} (use debug_run for a backtrace)"),
            // UBSan (default mode) and ASan with `halt_on_error=0` report and keep going.
            (None, Some(0)) if !sanitizer.is_empty() => format!("program exited with code 0 but reported{sanitizer}"),
            (None, Some(0)) => "program exited with code 0".to_string(),
            (None, Some(c)) => format!("program exited with code {c}{sanitizer}"),
            (None, None) => format!("program terminated{sanitizer}"),
        };
    }
    if ok {
        return format!("{label} succeeded{}", warn_suffix(warnings));
    }
    if errors > 0 {
        let plural = if errors == 1 { "error" } else { "errors" };
        let repeated = if follow_ups > 0 {
            format!(" ({follow_ups} only repeat a listed one inside library headers)")
        } else {
            String::new()
        };
        return format!(
            "{label} failed with {errors} {plural}{repeated}{}",
            warn_suffix(warnings)
        );
    }
    if let Some(c) = crash {
        let test = overflowed_test(&p.stderr)
            .map(|name| format!(" in `{name}`"))
            .unwrap_or_default();
        return format!("{label}: a test program crashed{test}: {c}");
    }
    let code = p
        .status
        .and_then(|s| s.code())
        .map(|c| format!("exit code {c}"))
        .unwrap_or_else(|| "no exit code".into());
    match first_error_line(&[&p.stderr, &p.stdout]) {
        Some(line) => format!("{label} failed ({code}): {line}"),
        None => format!("{label} failed ({code}) without structured diagnostics; see stderr/stdout"),
    }
}

pub(super) fn finish_report(ctx: &CallContext, mut p: RunParts) -> ToolchainRunReport {
    let ok = p.status.is_some_and(|s| s.success());
    let errors = p.diagnostics.iter().filter(|d| d.level == "error").count();
    let warnings = p.diagnostics.iter().filter(|d| d.level == "warning").count();
    // Errors first, then warnings (stable order within each group).
    let (mut errs, rest): (Vec<_>, Vec<_>) = p.diagnostics.into_iter().partition(|d| d.level == "error");
    let (warns, other): (Vec<_>, Vec<_>) = rest.into_iter().partition(|d| d.level == "warning");
    let (max_errors, max_warnings) = match (ctx.verbose, errors) {
        (true, _) => (MAX_VERBOSE_DIAGNOSTICS, MAX_VERBOSE_DIAGNOSTICS),
        (false, 0) => (MAX_ERRORS, MAX_WARNINGS_ON_SUCCESS),
        (false, _) => (MAX_ERRORS, MAX_WARNINGS_ON_ERROR),
    };
    let follow_ups = if ctx.verbose {
        0
    } else {
        compact_template_errors(&mut errs)
    };
    errs.truncate(max_errors);
    if !ctx.verbose {
        fit_budget(&mut errs);
    }
    let errors_omitted = errors - errs.len();
    let mut warnings_by_code = BTreeMap::new();
    for d in &warns {
        *warnings_by_code
            .entry(d.code.clone().unwrap_or_else(|| "other".into()))
            .or_default() += 1;
    }
    let mut warns = pick_warnings(warns, max_warnings);
    if !ctx.verbose {
        fit_budget(&mut warns);
    }
    let warnings_omitted = warnings - warns.len();
    if warnings_omitted == 0 {
        warnings_by_code.clear();
    }
    errs.extend(warns);
    errs.extend(other);
    for d in &mut errs {
        for fix in &mut d.fixes {
            if d.file.as_ref() == Some(&fix.file) {
                fix.file.clear();
            }
        }
    }
    p.diagnostics = errs;
    let exit_code = p.status.and_then(|s| s.code());
    // A test program that dies takes its exit code to `cargo test`; compilers have their own messages.
    let test_crash = !ok && errors == 0 && p.tests.as_ref().is_some_and(|t| t.failed == 0);
    let crash = if p.program || test_crash {
        exit_code.and_then(describe_crash)
    } else {
        None
    };
    let summary = summarize(&p, ok, (errors, follow_ups), warnings, crash.as_deref());
    if let (true, Some(what), Some(tests)) = (test_crash, &crash, &mut p.tests) {
        // libtest dies before it can count the test.
        let name = overflowed_test(&p.stderr);
        tests.failed = 1;
        tests.unexplained = name.is_none();
        tests.failures.push(TestFailure {
            name: name.unwrap_or("(unknown: the test program crashed)").to_string(),
            message: what.clone(),
            file: None,
            line: None,
            col: None,
            output: None,
        });
    }

    let explained = errors > 0 || p.tests.as_ref().is_some_and(|t| t.failed > 0 && !t.unexplained);
    let include_meta = ctx.verbose || (!ok && !explained && !p.program);
    let limit = if ctx.verbose {
        VERBOSE_OUTPUT_CHARS
    } else if p.program {
        PROGRAM_OUTPUT_CHARS
    } else if ok {
        0
    } else if explained {
        CONTEXT_OUTPUT_CHARS
    } else {
        FAIL_OUTPUT_CHARS
    };
    let mut raw_stdout = clean_text(&p.stdout);
    let mut raw_stderr = clean_text(&p.stderr);
    // Before truncating: the tail that is kept would be the dump, not the error and its stacks.
    let mut shadow_omitted = false;
    if p.program && !ctx.verbose {
        for text in [&mut raw_stdout, &mut raw_stderr] {
            if let Some(stripped) = strip_asan_shadow(text) {
                *text = stripped;
                shadow_omitted = true;
            }
        }
    }
    let has_raw = !raw_stdout.trim().is_empty() || !raw_stderr.trim().is_empty();
    let truncate = if p.program { truncate_middle } else { truncate_tail };
    let (stdout, t1) = truncate(raw_stdout.trim_end(), limit);
    let (stderr, t2) = truncate(raw_stderr.trim_end(), limit);

    ToolchainRunReport {
        ok,
        summary,
        tool: p.tool,
        toolchain: Some(p.toolchain).filter(|t| *t == ToolchainSource::Path && !p.program),
        error_count: errors,
        warning_count: warnings,
        errors_omitted,
        warnings_omitted,
        warnings_by_code,
        warnings: p.warnings,
        command: if include_meta { p.command } else { Vec::new() },
        cwd: if include_meta { Some(p.cwd) } else { None },
        exit_code,
        timed_out: p.timed_out,
        cancelled: p.cancelled,
        duration_ms: (ctx.verbose || p.program || p.duration >= SLOW_RUN).then_some(p.duration.as_millis() as u64),
        elapsed: p.duration,
        diagnostics: p.diagnostics,
        tests: p.tests,
        crash,
        missing_dlls: Vec::new(),
        output: p.output,
        executables: p.executables,
        compile_commands: p.compile_commands,
        stdout,
        stderr,
        truncated: t1 || t2,
        output_omitted: shadow_omitted || (!ok && limit == 0 && has_raw),
        refresh_clangd: p.refresh_clangd,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    use crate::diag::parse_cargo_json_diagnostics;

    fn diag(level: &str, msg: &str) -> CompilerDiagnostic {
        let (mut d, _) = parse_cargo_json_diagnostics(&format!(
            "{{\"reason\":\"compiler-message\",\"message\":{{\"level\":\"{level}\",\"message\":\"{msg}\",\"spans\":[{{\"file_name\":\"src/a.rs\",\"line_start\":3,\"column_start\":5,\"is_primary\":true}}],\"children\":[]}}}}"
        ));
        d.remove(0)
    }

    #[test]
    fn many_warnings_are_counted_and_sampled_by_code() {
        let status = Command::new("cmd").args(["/C", "exit 0"]).status().unwrap();
        let mut p = RunParts::new("clang", "clang", ToolchainSource::Anvil, Path::new("C:\\w"));
        p.status = Some(status);
        for i in 0..300 {
            let mut d = diag("warning", &format!("unused {i}"));
            d.code = Some(if i == 299 { "-Wuninitialized" } else { "-Wunused" }.into());
            p.diagnostics.push(d);
        }
        let r = finish_report(&CallContext::default(), p);
        assert_eq!(r.warning_count, 300);
        assert_eq!(r.warnings_omitted, 300 - r.diagnostics.len());
        assert_eq!(r.warnings_by_code["-Wunused"], 299);
        assert_eq!(r.diagnostics.len(), EXAMPLES_PER_CODE + 1);
        assert!(r.toolchain.is_none() && r.duration_ms.is_none());
        assert!(r
            .diagnostics
            .iter()
            .any(|d| d.code.as_deref() == Some("-Wuninitialized")));
        assert!(serde_json::to_string(&r).unwrap().len() < 10_000);
    }

    #[test]
    fn a_test_that_kills_the_program_counts_as_failed() {
        let run = |stderr: &str| {
            let mut p = RunParts::new("cargo test", "cargo", ToolchainSource::Anvil, Path::new("C:\\w"));
            p.status = Some(Command::new("cmd").args(["/C", "exit -1073741571"]).status().unwrap());
            p.stderr = stderr.into();
            p.tests = Some(TestSummary {
                passed: 1,
                ..TestSummary::default()
            });
            finish_report(&CallContext::default(), p)
        };
        let r = run("\nthread 'tests::deep' (1234) has overflowed its stack\n");
        let tests = r.tests.unwrap();
        assert!(r.summary.contains("crashed in `tests::deep`"), "{}", r.summary);
        assert_eq!((tests.failed, tests.failures[0].name.as_str()), (1, "tests::deep"));
        assert!(tests.failures[0].message.contains("stack overflow") && r.command.is_empty());
        // Without a name the raw output is the only clue: keep it.
        let r = run("process didn't exit successfully\n");
        assert_eq!(r.tests.unwrap().failed, 1);
        assert!(r.stderr.contains("exit successfully"));
    }

    #[test]
    fn long_program_output_keeps_both_ends() {
        let text: String = (0..5_000).map(|i| format!("line {i}\n")).collect();
        let (cut, truncated) = truncate_middle(text.trim_end(), 1_000);
        assert!(truncated && cut.len() < 1_100, "{}", cut.len());
        assert!(cut.starts_with("line 0\n") && cut.ends_with("line 4999"), "{cut}");
        assert!(cut.contains("lines, "), "{cut}");
        let (one_line, _) = truncate_middle(&"é".repeat(5_000), 1_001);
        assert!(one_line.starts_with('é') && one_line.contains("bytes omitted"));
    }

    #[test]
    fn report_summarizes_and_drops_redundant_output() {
        let ok_status = Command::new("cmd").args(["/C", "exit 0"]).status().unwrap();
        let fail_status = Command::new("cmd").args(["/C", "exit 1"]).status().unwrap();
        let ctx = CallContext::default();
        let base = |status| {
            let mut p = RunParts::new("cargo check", "cargo", ToolchainSource::Anvil, Path::new("C:\\w"));
            p.status = Some(status);
            p.stdout = "line1\r\nline2\r\n".into();
            p.stderr = "Compiling x\r\n".into();
            p
        };

        let mut p = base(ok_status);
        p.diagnostics = vec![diag("warning", "unused variable: `x`")];
        let r = finish_report(&ctx, p);
        assert!(r.ok);
        assert_eq!((r.error_count, r.warning_count), (0, 1));
        assert_eq!(r.summary, "cargo check succeeded, 1 warning");
        assert!(
            r.stdout.is_empty() && r.stderr.is_empty() && !r.truncated && !r.output_omitted,
            "success drops raw output"
        );

        let mut p = base(fail_status);
        p.diagnostics = vec![diag("error", "mismatched types")];
        let r = finish_report(&ctx, p);
        assert!(!r.ok);
        assert_eq!(r.summary, "cargo check failed with 1 error");
        assert!(
            r.stdout.is_empty() && r.output_omitted && !r.truncated,
            "diagnostics explain the failure"
        );

        let r = finish_report(&ctx, base(fail_status));
        assert!(r.summary.contains("without structured diagnostics"), "{}", r.summary);
        assert_eq!(
            r.stdout, "line1\nline2",
            "unexplained failure keeps output, CRs stripped"
        );

        let verbose = CallContext {
            verbose: true,
            ..CallContext::default()
        };
        let r = finish_report(&verbose, base(ok_status));
        assert_eq!(r.stderr, "Compiling x", "verbose keeps output");

        let mut p = base(fail_status);
        p.tests = Some(TestSummary {
            filtered_out: 0,
            unexplained: false,
            passed: 2,
            failed: 1,
            ignored: 0,
            failures: vec![TestFailure {
                name: "tests::t".into(),
                message: "assertion failed\nleft: 1".into(),
                file: None,
                line: None,
                col: None,
                output: None,
            }],
        });
        let r = finish_report(&ctx, p);
        assert_eq!(
            r.summary,
            "cargo check: 1 of 3 tests failed. First failure: tests::t: assertion failed"
        );
    }

    #[test]
    fn program_reports_decode_crashes() {
        let crash = Command::new("cmd").args(["/C", "exit -1073741819"]).status().unwrap();
        let mut p = RunParts::new("crash.exe", "program", ToolchainSource::Path, Path::new("C:\\w"));
        p.program = true;
        p.status = Some(crash);
        p.stdout = "before\r\n".into();
        let r = finish_report(&CallContext::default(), p);
        assert!(r.crash.as_deref().unwrap().contains("access violation"), "{r:?}");
        assert!(
            r.summary.starts_with("program crashed: access violation"),
            "{}",
            r.summary
        );
        assert_eq!(r.stdout, "before", "program output is always kept");
    }

    #[test]
    fn summaries_surface_error_lines_and_sanitizer_reports() {
        let fail = Command::new("cmd").args(["/C", "exit 1"]).status().unwrap();
        let mut p = RunParts::new(
            "clang-tidy check",
            "clang-tidy",
            ToolchainSource::Anvil,
            Path::new("C:\\w"),
        );
        p.status = Some(fail);
        p.stdout = "USAGE: clang-tidy [options]\n".into();
        p.stderr = "Error: no checks enabled.\n".into();
        let r = finish_report(&CallContext::default(), p);
        assert_eq!(
            r.summary,
            "clang-tidy check failed (exit code 1): Error: no checks enabled."
        );

        let mut p = RunParts::new("oob.exe", "program", ToolchainSource::Anvil, Path::new("C:\\w"));
        p.program = true;
        p.status = Some(fail);
        p.stderr = "==1==ERROR: AddressSanitizer: heap-buffer-overflow\nSUMMARY: AddressSanitizer: heap-buffer-overflow C:\\w\\oob.cpp:4:39 in main\n".into();
        let r = finish_report(&CallContext::default(), p);
        assert_eq!(
            r.summary,
            "program exited with code 1: AddressSanitizer: heap-buffer-overflow C:\\w\\oob.cpp:4:39 in main"
        );

        // The shadow dump goes before the output is cut, so the error at the top survives.
        let long_report = |verbose| {
            let mut p = RunParts::new("oob.exe", "program", ToolchainSource::Anvil, Path::new("C:\\w"));
            p.program = true;
            p.status = Some(fail);
            p.stderr = format!(
                "==1==ERROR: AddressSanitizer: heap-buffer-overflow\r\n{}Shadow bytes around the buggy address:\r\n{}==1==ABORTING\r\n",
                "x".repeat(PROGRAM_OUTPUT_CHARS - 200) + "\r\n",
                "  0x100480020080: fa fa fa fa fa fa fa fa fa fa fa fa fa fa fa fa\r\n".repeat(11),
            );
            let ctx = CallContext {
                verbose,
                ..CallContext::default()
            };
            finish_report(&ctx, p)
        };
        let r = long_report(false);
        assert!(r.stderr.starts_with("==1==ERROR"), "{}", r.stderr);
        assert!(
            r.stderr.ends_with("==1==ABORTING") && !r.stderr.contains("fa fa"),
            "{}",
            r.stderr
        );
        assert!(r.output_omitted && !r.truncated);
        let r = long_report(true);
        assert!(r.stderr.contains("fa fa") && !r.output_omitted);

        // UBSan keeps running: exit code 0, but the finding must reach the summary.
        let ok = Command::new("cmd").args(["/C", "exit 0"]).status().unwrap();
        let mut p = RunParts::new("ub.exe", "program", ToolchainSource::Anvil, Path::new("C:\\w"));
        p.program = true;
        p.status = Some(ok);
        p.stderr = "ub.c:6:5: runtime error: signed integer overflow\nSUMMARY: UndefinedBehaviorSanitizer: undefined-behavior ub.c:6:5 \n".into();
        let r = finish_report(&CallContext::default(), p);
        assert_eq!(
            r.summary,
            "program exited with code 0 but reported: UndefinedBehaviorSanitizer: ub.c:6:5: runtime error: signed integer overflow"
        );
    }

    #[test]
    fn report_prioritizes_errors_caps_warnings_and_drops_verbose_fields() {
        let ok = Command::new("cmd").args(["/C", "exit 0"]).status().unwrap();
        let fail = Command::new("cmd").args(["/C", "exit 1"]).status().unwrap();

        // Clean success omits empty/zero/verbose fields (`command`, `cwd`, `diagnostics`, `error_count`, `warning_count`).
        let mut p = RunParts::new("cargo check", "cargo", ToolchainSource::Anvil, Path::new("C:\\w"));
        p.status = Some(ok);
        p.command = vec!["cargo".into(), "check".into()];
        let clean = finish_report(&CallContext::default(), p);
        let v = serde_json::to_value(&clean).unwrap();
        assert!(v.get("command").is_none(), "{v}");
        assert!(v.get("cwd").is_none(), "{v}");
        assert!(v.get("diagnostics").is_none(), "{v}");
        assert!(v.get("error_count").is_none(), "{v}");
        assert!(v.get("warning_count").is_none(), "{v}");

        // Errors come before warnings, and > MAX_WARNINGS_ON_ERROR warnings are capped unless verbose.
        let make_fail = || {
            let mut p = RunParts::new("cargo check", "cargo", ToolchainSource::Anvil, Path::new("C:\\w"));
            p.status = Some(fail);
            p.command = vec!["cargo".into(), "check".into()];
            for i in 0..8 {
                p.diagnostics.push(diag("warning", &format!("warn {i}")));
            }
            p.diagnostics.push(diag("error", "real error"));
            p
        };
        let compact = finish_report(&CallContext::default(), make_fail());
        assert_eq!(compact.error_count, 1);
        assert_eq!(compact.warning_count, 8);
        assert_eq!(compact.warnings_omitted, 8 - MAX_WARNINGS_ON_ERROR);
        assert_eq!(compact.diagnostics.len(), 1 + MAX_WARNINGS_ON_ERROR);
        assert_eq!(compact.diagnostics[0].level, "error");
        assert_eq!(compact.diagnostics[0].message, "real error");
        assert!(compact.command.is_empty(), "explained error drops command");

        let verbose = finish_report(
            &CallContext {
                verbose: true,
                ..CallContext::default()
            },
            make_fail(),
        );
        assert_eq!(verbose.warnings_omitted, 0);
        assert_eq!(verbose.diagnostics.len(), 9);
        assert_eq!(verbose.diagnostics[0].level, "error");
        assert!(!verbose.command.is_empty());
        assert!(verbose.cwd.is_some());

        // Single vs multiple executables populate `output` vs `executables`.
        let mut p1 = RunParts::new("cargo build", "cargo", ToolchainSource::Anvil, Path::new("C:\\w"));
        p1.set_executables(vec![PathBuf::from("C:\\w\\app.exe")]);
        assert_eq!(p1.output, Some(PathBuf::from("C:\\w\\app.exe")));
        assert!(p1.executables.is_empty());

        let mut p2 = RunParts::new("cargo build", "cargo", ToolchainSource::Anvil, Path::new("C:\\w"));
        p2.set_executables(vec![PathBuf::from("C:\\w\\a.exe"), PathBuf::from("C:\\w\\b.exe")]);
        assert!(p2.output.is_none());
        assert_eq!(p2.executables.len(), 2);
    }
}
