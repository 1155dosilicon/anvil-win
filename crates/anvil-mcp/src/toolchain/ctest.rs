//! `cc_test`: runs CTest in a CMake build directory and parses the results.

use std::process::Command;

use anvil_core::InstallLayout;
use anvil_env::dispatch::ToolEnv;

use crate::diag::parse_ctest;

use super::cc_build::{cargo_project_hint, effective_build_dir, normalize_sanitizers, run_cc_build, CcBuildRequest};
use super::make::has_makefile;
use super::report::{finish_report, RunParts, ToolchainRunReport};
use super::{apply_extra_env, full_command, path_fallback_warning, require_tool, CallContext, ToolchainSource};

pub struct CcTestRequest {
    pub build: CcBuildRequest,
    /// Build (configure + compile) before testing, so stale binaries are never tested.
    pub build_first: bool,
    /// `ctest -R <regex>`.
    pub filter: Option<String>,
}

/// Build the CMake project, then run `ctest --output-on-failure` and return structured results.
pub fn run_cc_test(
    layout: &InstallLayout,
    req: &CcTestRequest,
    ctx: &CallContext,
) -> Result<ToolchainRunReport, String> {
    let sanitizers = normalize_sanitizers(&req.build.sanitizers)?;
    let mut build_report = None;
    if req.build_first {
        let ws = &req.build.workspace;
        if !ws.join("CMakeLists.txt").is_file() && !has_makefile(ws) {
            return Err(format!(
                "no CMakeLists.txt in {}: cc_test runs the CTest tests of a CMake project{}",
                ws.display(),
                cargo_project_hint(ws).unwrap_or(" (build a single file with cc_build and run it with run_program)")
            ));
        }
        let mut report = run_cc_build(layout, &req.build, ctx)?;
        if !report.ok {
            report.summary = format!("build failed, tests not run: {}", report.summary);
            return Ok(report);
        }
        build_report = Some(report);
    }
    if ctx.cancelled() {
        return Err("cancelled".into());
    }
    let ctest = require_tool(layout, "ctest")?;
    let build_path = effective_build_dir(&req.build, &sanitizers);
    if !build_path.join("CTestTestfile.cmake").is_file() {
        return Err(format!(
            "no CTestTestfile.cmake in {} (add `enable_testing()` and `add_test(...)` to CMakeLists.txt)",
            build_path.display()
        ));
    }
    let mut args = vec![
        "--test-dir".to_string(),
        build_path.display().to_string(),
        "--output-on-failure".into(),
        "--no-tests=error".into(),
        "-C".into(),
        req.build.build_type.clone(),
    ];
    if let Some(f) = req.filter.as_deref().filter(|f| !f.trim().is_empty()) {
        args.extend(["-R".into(), f.to_string()]);
    }
    let mut cmd = Command::new(&ctest.path);
    cmd.args(&args).current_dir(&req.build.workspace);
    if ctest.source == ToolchainSource::Anvil {
        ToolEnv::for_layout(layout).apply(&mut cmd);
    }
    // UBSan reports and carries on with exit code 0, and CTest hides the output of tests that pass:
    // without this, undefined behaviour is an "all tests passed".
    cmd.env("UBSAN_OPTIONS", "halt_on_error=1");
    apply_extra_env(&mut cmd, &req.build.env);
    let out = ctx
        .run(&mut cmd, req.build.timeout, "ctest", None)
        .map_err(|e| format!("failed to run ctest: {e}"))?;

    let mut parts =
        RunParts::new("ctest", "ctest", ctest.source, &req.build.workspace).captured(&out, req.build.timeout);
    parts.tests = parse_ctest(&out.stdout);
    parts.command = full_command(&ctest.path, &args);
    parts.warnings = path_fallback_warning(layout, "ctest", &ctest).into_iter().collect();
    if let Some(b) = build_report {
        // Build warnings stay visible next to the test results.
        parts.diagnostics = b.diagnostics;
        parts.warnings.extend(b.warnings);
        parts.duration += b.elapsed;
        parts.compile_commands = b.compile_commands;
        parts.refresh_clangd = b.refresh_clangd;
    }
    Ok(finish_report(ctx, parts))
}
