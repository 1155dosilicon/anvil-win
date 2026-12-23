//! `run_program`: runs a built executable with Anvil's runtime DLLs on `PATH` and reports
//! crashes and missing DLLs.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anvil_core::InstallLayout;
use anvil_env::dispatch::ToolEnv;

use crate::diag::STATUS_DLL_NOT_FOUND;
use crate::pe::{detect_crt_mix, dll_search_dirs, locate_dll, missing_dlls};

use super::artifacts::format_crt_mix_warning;
use super::report::{finish_report, RunParts, ToolchainRunReport};
use super::{apply_extra_env, full_command, CallContext, ToolchainSource};

pub struct ProgramRequest {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub stdin: Option<String>,
    pub env: BTreeMap<String, String>,
    pub timeout: Duration,
    /// Run with the Anvil toolchain environment (toolchain DLLs on `PATH`).
    /// Off by default so missing-DLL problems show up exactly as on another PC.
    pub anvil_env: bool,
}

/// Resolve `program` against `cwd`, accepting a missing `.exe` suffix.
pub fn resolve_program(program: &Path, cwd: &Path) -> Result<PathBuf, String> {
    let base = if program.is_absolute() {
        program.to_path_buf()
    } else {
        cwd.join(program)
    };
    if base.is_file() {
        return Ok(base);
    }
    if base.extension().is_none() {
        let with_exe = base.with_extension("exe");
        if with_exe.is_file() {
            return Ok(with_exe);
        }
    }
    Err(format!(
        "program not found: {} (build it first with cc_build / rust_cargo)",
        base.display()
    ))
}

/// Run a built program with arguments/stdin and a timeout; decode Windows crash codes.
pub fn run_program(
    layout: &InstallLayout,
    req: &ProgramRequest,
    ctx: &CallContext,
) -> Result<ToolchainRunReport, String> {
    let program = resolve_program(&req.program, &req.cwd)?;
    let mut cmd = Command::new(&program);
    cmd.args(&req.args).current_dir(&req.cwd);
    if req.anvil_env {
        ToolEnv::for_layout(layout).apply(&mut cmd);
    } else if let Some(path) = child_path(layout, false) {
        cmd.env("PATH", path);
    }
    apply_extra_env(&mut cmd, &req.env);
    let name = program
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "program".into());
    let out = ctx
        .run(&mut cmd, req.timeout, &name, req.stdin.as_deref().map(str::as_bytes))
        .map_err(|e| format!("failed to start {}: {e}", program.display()))?;
    let source = if req.anvil_env {
        ToolchainSource::Anvil
    } else {
        ToolchainSource::Path
    };
    let mut parts = RunParts::new(name, "program", source, &req.cwd).captured(&out, req.timeout);
    parts.program = true;
    parts.command = full_command(&program, &req.args);
    let mut report = finish_report(ctx, parts);
    if report.exit_code == Some(STATUS_DLL_NOT_FOUND) {
        let path = child_path(layout, req.anvil_env);
        let dirs = dll_search_dirs(&program, &req.cwd, path.as_deref());
        let missing = missing_dlls(&program, &dirs);
        if !missing.is_empty() {
            let what = describe_missing(layout, &missing, req.anvil_env);
            report.crash = Some(format!("DLL not found: {what} (0xC0000135)"));
            report.summary = format!("program could not start: DLL not found: {what}");
            report.missing_dlls = missing;
        }
    } else if !report.ok {
        let path = child_path(layout, req.anvil_env);
        let dirs = dll_search_dirs(&program, &req.cwd, path.as_deref());
        if let Some(mix) = detect_crt_mix(&program, &dirs) {
            report.warnings.push(format_crt_mix_warning(&program, &mix));
        }
    }
    Ok(report)
}

/// The DLLs `program` needs and Windows cannot find, with how to fix it.
pub(super) fn missing_dll_message(
    layout: &InstallLayout,
    program: &Path,
    cwd: &Path,
    anvil_env: bool,
) -> Option<String> {
    let path = child_path(layout, anvil_env);
    let missing = missing_dlls(program, &dll_search_dirs(program, cwd, path.as_deref()));
    (!missing.is_empty()).then(|| describe_missing(layout, &missing, anvil_env))
}

/// `PATH` a child process gets: the Anvil environment's, or the server's own with
/// Anvil's `toolchains/` directories stripped (so `anvil_env: false` catches missing
/// toolchain DLLs even when the server inherited an `anvil env` shell).
fn child_path(layout: &InstallLayout, anvil_env: bool) -> Option<std::ffi::OsString> {
    if anvil_env {
        ToolEnv::for_layout(layout).get("PATH").map(|p| p.to_os_string())
    } else {
        let raw = std::env::var_os("PATH")?;
        let norm = |p: &Path| {
            let s = p.display().to_string().replace('/', "\\").to_ascii_lowercase();
            s.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(s)
        };
        let tc = norm(&layout.toolchains_dir());
        let tc_prefix = if tc.ends_with('\\') {
            tc.clone()
        } else {
            format!("{tc}\\")
        };
        let filtered = std::env::split_paths(&raw).filter(|d| {
            let k = norm(d);
            k != tc && !k.starts_with(&tc_prefix)
        });
        std::env::join_paths(filtered).ok().or(Some(raw))
    }
}

/// Directory that holds `name` on the Anvil environment's `PATH` (toolchain `bin` dirs first).
pub(super) fn anvil_dll_dir(layout: &InstallLayout, name: &str) -> Option<PathBuf> {
    let path = child_path(layout, true)?;
    let dirs: Vec<PathBuf> = std::env::split_paths(&path).collect();
    locate_dll(name, &dirs)
}

/// `libfoo.dll, libbar.dll (how to fix it)`.
fn describe_missing(layout: &InstallLayout, missing: &[String], anvil_env: bool) -> String {
    let list = missing.join(", ");
    let anvil_dirs: Vec<PathBuf> = missing.iter().filter_map(|m| anvil_dll_dir(layout, m)).collect();
    if !anvil_env && anvil_dirs.len() == missing.len() {
        format!(
            "{list} (in Anvil's toolchain at {}: pass anvil_env: true, or copy the DLL next to the .exe / link statically)",
            anvil_dirs[0].display()
        )
    } else {
        format!("{list} (put the DLL next to the .exe or on PATH, or link statically)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_program_accepts_missing_exe_suffix() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("app.exe"), b"x").unwrap();
        assert_eq!(
            resolve_program(Path::new("app"), tmp.path()).unwrap(),
            tmp.path().join("app.exe")
        );
        assert!(resolve_program(Path::new("nope"), tmp.path())
            .unwrap_err()
            .contains("program not found"));
    }
}
