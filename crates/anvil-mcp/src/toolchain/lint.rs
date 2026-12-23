//! `cc_lint` and `cc_format`: clang-tidy and clang-format runs.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anvil_core::InstallLayout;
use anvil_env::dispatch::ToolEnv;

use crate::diag::{absolutize_diagnostics, collapse_clang_format_diagnostics, parse_clang_diagnostics};

use super::report::{finish_report, RunParts, ToolchainRunReport};
use super::{full_command, path_fallback_warning, require_tool, CallContext, ToolchainSource};

pub struct CcLintFormatRequest {
    pub workspace: PathBuf,
    pub tool: String,
    pub mode: String,
    pub files: Vec<String>,
    pub build_dir: Option<String>,
    pub timeout: Duration,
}

/// Run `clang-format` or `clang-tidy` on one or more C/C++ files.
pub fn run_cc_lint_format(
    layout: &InstallLayout,
    req: &CcLintFormatRequest,
    ctx: &CallContext,
) -> Result<ToolchainRunReport, String> {
    if req.files.is_empty() {
        return Err("at least one file path must be passed in `files`".into());
    }
    let tool_name = match req.tool.as_str() {
        "clang-format" | "format" => "clang-format",
        "clang-tidy" | "tidy" => "clang-tidy",
        other => {
            return Err(format!(
                "unsupported tool '{other}' (expected: clang-format, clang-tidy)"
            ))
        }
    };
    let bin = require_tool(layout, tool_name)?;
    let mut warnings: Vec<String> = path_fallback_warning(layout, tool_name, &bin).into_iter().collect();
    let abs_files: Vec<PathBuf> = req
        .files
        .iter()
        .map(|f| {
            let p = Path::new(f);
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                req.workspace.join(p)
            }
        })
        .collect();

    let mut args: Vec<String> = Vec::new();
    match (tool_name, req.mode.as_str()) {
        ("clang-format", "fix") => args.push("-i".into()),
        ("clang-format", "check") => args.extend(["--dry-run".into(), "--Werror".into()]),
        ("clang-tidy", mode @ ("fix" | "check")) => {
            match &req.build_dir {
                Some(bd) => {
                    if !req.workspace.join(bd).join("compile_commands.json").is_file() {
                        return Err(format!(
                            "no compile_commands.json in build_dir {bd} (run cc_build first, or omit `build_dir` to find it automatically)"
                        ));
                    }
                    args.extend(["-p".into(), bd.clone()])
                }
                None => {
                    if let Some(bd) = abs_files.first().and_then(|f| find_build_dir(f)) {
                        args.extend(["-p".into(), bd.display().to_string()]);
                    }
                }
            }
            if !has_clang_tidy_config(&abs_files) {
                // Without a `.clang-tidy`, clang-tidy enables only `clang-diagnostic-*`
                // and stops with "no checks enabled".
                args.push(format!("--checks={DEFAULT_TIDY_CHECKS}"));
                if ctx.verbose {
                    warnings.push(
                        "no .clang-tidy found: used Anvil's default checks (add .clang-tidy to customize)".into(),
                    );
                }
            }
            args.push("--quiet".into());
            if mode == "fix" {
                args.push("--fix".into());
            }
        }
        (_, mode) => return Err(format!("unsupported mode '{mode}' (expected: check, fix)")),
    }
    args.extend(req.files.iter().cloned());

    let read_all = || -> Vec<Option<Vec<u8>>> { abs_files.iter().map(|f| std::fs::read(f).ok()).collect() };
    let before = (tool_name == "clang-format" && req.mode == "fix").then(read_all);
    let mut cmd = Command::new(&bin.path);
    cmd.args(&args).current_dir(&req.workspace);
    if bin.source == ToolchainSource::Anvil {
        ToolEnv::for_layout(layout).apply(&mut cmd);
    }

    let out = ctx
        .run(&mut cmd, req.timeout, tool_name, None)
        .map_err(|e| format!("failed to run {tool_name}: {e}"))?;
    let mut diagnostics = parse_clang_diagnostics(&format!("{}\n{}", out.stdout, out.stderr));
    absolutize_diagnostics(&mut diagnostics, &[&req.workspace]);
    if tool_name == "clang-format" && req.mode == "check" && !ctx.verbose {
        diagnostics = collapse_clang_format_diagnostics(diagnostics);
    }
    let label = format!("{tool_name} {}", req.mode);
    let mut parts = RunParts::new(label, tool_name, bin.source, &req.workspace).captured(&out, req.timeout);
    if parts.stdout.contains("USAGE: clang-tidy") {
        // clang-tidy prints its whole --help after a usage error; the error is on stderr.
        parts.stdout.clear();
    }
    parts.warnings = warnings;
    parts.command = full_command(&bin.path, &args);
    let unformatted: Option<BTreeSet<Option<String>>> = diagnostics
        .iter()
        .filter(|d| d.level == "error")
        .map(|d| (d.code.as_deref() == Some(FORMAT_VIOLATION)).then(|| d.file.clone()))
        .collect();
    parts.diagnostics = diagnostics;
    let total = abs_files.len();
    let mut report = finish_report(ctx, parts);
    if let Some(before) = before.filter(|_| report.ok) {
        let changed = before.iter().zip(read_all()).filter(|(old, new)| *old != new).count();
        report.summary = format!("{tool_name} fix: {changed} of {total} file(s) changed");
    } else if let Some(files) = unformatted.filter(|f| !report.ok && !f.is_empty()) {
        report.summary = format!("{tool_name} check: {} of {total} file(s) need formatting", files.len());
    }
    Ok(report)
}

const FORMAT_VIOLATION: &str = "-Wclang-format-violations";

/// Checks run when the project has no `.clang-tidy`: compiler warnings, the static
/// analyzer and the bug-prone/performance/portability groups, minus checks that flag
/// idiomatic code (`#pragma once`, any `main` that builds a `std::vector`, `f(int, int)`).
const DEFAULT_TIDY_CHECKS: &str = "clang-diagnostic-*,clang-analyzer-*,bugprone-*,performance-*,portability-*,\
-bugprone-easily-swappable-parameters,-bugprone-exception-escape,-portability-avoid-pragma-once";

/// A `.clang-tidy` file in a parent directory of any of `files`.
fn has_clang_tidy_config(files: &[PathBuf]) -> bool {
    files
        .iter()
        .any(|f| f.ancestors().skip(1).any(|d| d.join(".clang-tidy").is_file()))
}

/// `<ancestor>/<build>` holding `compile_commands.json` for `file` (clang-tidy only looks
/// in the file's own parent directories; `None` also when it will find one there).
fn find_build_dir(file: &Path) -> Option<PathBuf> {
    for dir in file.ancestors().skip(1) {
        if dir.join("compile_commands.json").is_file() {
            return None;
        }
        for rel in [
            "build",
            "build-san",
            "out/build",
            "build-debug",
            "build-release",
            "cmake-build-debug",
            "cmake-build-release",
        ] {
            let build = dir.join(rel);
            if build.join("compile_commands.json").is_file() {
                return Some(build);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clang_tidy_finds_config_and_build_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("proj").join("src");
        std::fs::create_dir_all(&src).unwrap();
        let file = src.join("main.cpp");
        std::fs::write(&file, "int main() {}").unwrap();
        assert!(!has_clang_tidy_config(std::slice::from_ref(&file)));
        assert_eq!(find_build_dir(&file), None);

        let build = tmp.path().join("proj").join("build");
        std::fs::create_dir_all(&build).unwrap();
        std::fs::write(build.join("compile_commands.json"), "[]").unwrap();
        assert_eq!(find_build_dir(&file), Some(build.clone()));
        // Also detects `out/build` and `cmake-build-debug` when `build/` is absent.
        std::fs::remove_dir_all(&build).unwrap();
        let out_build = tmp.path().join("proj").join("out").join("build");
        std::fs::create_dir_all(&out_build).unwrap();
        std::fs::write(out_build.join("compile_commands.json"), "[]").unwrap();
        assert_eq!(find_build_dir(&file), Some(out_build));
        // A database next to the sources is found by clang-tidy itself.
        std::fs::write(src.join("compile_commands.json"), "[]").unwrap();
        assert_eq!(find_build_dir(&file), None);

        std::fs::write(tmp.path().join("proj").join(".clang-tidy"), "Checks: '-*,bugprone-*'").unwrap();
        assert!(has_clang_tidy_config(&[file]));
    }
}
