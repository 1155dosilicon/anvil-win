//! `cc_build` entry point: picks direct files, Makefile or CMake + Ninja, and runs the CMake flow
//! (configure when needed, then build). CMake argument helpers are in `cmake.rs`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anvil_core::InstallLayout;
use anvil_env::dispatch::ToolEnv;

use crate::diag::{absolutize_diagnostics, parse_clang_diagnostics, CompilerDiagnostic};

use super::artifacts::{built_executables, crt_mix_warnings, standalone_warning};
use super::cc_files::compile_cc_files;
use super::cmake::{can_skip_cmake_configure, cmake_flag_init_args, cmake_static_args, read_cmake_cache_value};
use super::link::{attach_link_notes, retry_or_diagnose_output_lock};
use super::make::{has_makefile, run_make_build};
use super::report::{finish_report, RunParts, ToolchainRunReport};
use super::{
    apply_extra_env, full_command, path_fallback_warning, require_tool, resolve_tool, CallContext, ToolchainSource,
};

/// Flags seeded into fresh builds (single-file and new CMake build directories):
/// the warnings every reviewer expects, and machine-readable fix-its.
pub const DEFAULT_CC_FLAGS: &[&str] = &["-Wall", "-Wextra", "-fdiagnostics-parseable-fixits"];

pub struct CcBuildRequest {
    pub workspace: PathBuf,
    /// Source files for a direct Clang/NASM build (empty = CMake project in `workspace`).
    pub files: Vec<PathBuf>,
    pub output: Option<PathBuf>,
    pub build_dir: String,
    /// True when the caller explicitly passed `build_dir` (so `sanitizers` won't reroute it).
    pub build_dir_explicit: bool,
    pub build_type: String,
    pub target: Option<String>,
    /// Sanitizers to enable (`address`, `undefined`; aliases `asan`, `ubsan`).
    /// Auto-routes default `build` dir to `build-san` and disables `-static`.
    pub sanitizers: Vec<String>,
    /// Link the C/C++ runtime statically (`-static`) for standalone Windows `.exe` binaries.
    /// `None` = automatic: on for single-file C++ and for fresh CMake build directories,
    /// off with sanitizers or shared libraries (see `cmake_static_args`).
    pub static_link: Option<bool>,
    /// Force running `cmake -S ... -B ...` even when `build.ninja` + `CMakeCache.txt` already match.
    pub reconfigure: bool,
    pub extra_args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub timeout: Duration,
}

pub(super) fn is_nasm_source(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("asm" | "nasm")
    )
}

pub(super) fn normalize_sanitizers(raw: &[String]) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for item in raw {
        for part in item.split(',') {
            let trimmed = part.trim().to_ascii_lowercase();
            let norm = match trimmed.as_str() {
                "" => continue,
                "address" | "asan" => "address",
                "undefined" | "ubsan" => "undefined",
                "leak" | "lsan" | "thread" | "tsan" | "memory" | "msan" => {
                    return Err(format!(
                        "sanitizer `{trimmed}` is not supported by llvm-mingw on Windows x86_64 (use `address` and/or `undefined`)"
                    ));
                }
                other => {
                    return Err(format!(
                        "unsupported sanitizer `{other}` (use `address` and/or `undefined`)"
                    ));
                }
            };
            let s = norm.to_string();
            if !out.contains(&s) {
                out.push(s);
            }
        }
    }
    Ok(out)
}

/// CMake lists `-D` variables the project never read. Keep the caller's (a mistyped option), not the
/// `CMAKE_*` ones Anvil always passes (`CMAKE_C_COMPILER` in a C++-only project).
fn drop_own_unused_variables(diagnostics: &mut Vec<CompilerDiagnostic>, extra_args: &[String]) {
    const UNUSED: &str = "Manually-specified variables were not used by the project:";
    diagnostics.retain_mut(|d| {
        let Some(names) = d.message.strip_prefix(UNUSED) else {
            return true;
        };
        let theirs: Vec<&str> = names
            .split_whitespace()
            .filter(|n| !n.starts_with("CMAKE_") || extra_args.iter().any(|a| a.contains(n)))
            .collect();
        if theirs.is_empty() {
            return false;
        }
        d.message = format!("{UNUSED} {}", theirs.join(" "));
        true
    });
}

/// Points to `rust_cargo` when a C/C++ tool is called on a Cargo project.
pub(super) fn cargo_project_hint(workspace: &Path) -> Option<&'static str> {
    workspace
        .join("Cargo.toml")
        .is_file()
        .then_some(" (this is a Cargo project: use rust_cargo)")
}

pub(super) fn effective_build_dir(req: &CcBuildRequest, sanitizers: &[String]) -> PathBuf {
    let dir_name = if !req.build_dir_explicit && !sanitizers.is_empty() && req.build_dir == "build" {
        "build-san"
    } else {
        req.build_dir.as_str()
    };
    let p = Path::new(dir_name);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        req.workspace.join(p)
    }
}

/// `CMAKE_BUILD_TYPE` the build directory of `req` was configured with.
pub fn configured_build_type(req: &CcBuildRequest) -> Option<String> {
    let sanitizers = normalize_sanitizers(&req.sanitizers).ok()?;
    read_cmake_cache_value(&effective_build_dir(req, &sanitizers), "CMAKE_BUILD_TYPE").filter(|t| !t.is_empty())
}

/// Build a C/C++/NASM project via CMake + Ninja (generating `compile_commands.json`),
/// `mingw32-make` (when a `Makefile` is present), or compile source files directly.
pub fn run_cc_build(
    layout: &InstallLayout,
    req: &CcBuildRequest,
    ctx: &CallContext,
) -> Result<ToolchainRunReport, String> {
    if !req.files.is_empty() {
        return compile_cc_files(layout, req, ctx);
    }

    let cmake_lists = req.workspace.join("CMakeLists.txt");
    if !cmake_lists.is_file() {
        if has_makefile(&req.workspace) {
            return run_make_build(layout, req, ctx);
        }
        return Err(format!(
            "no CMakeLists.txt or Makefile in {}{}",
            req.workspace.display(),
            cargo_project_hint(&req.workspace).unwrap_or(" (pass `files` to compile C/C++/NASM source files directly)")
        ));
    }

    let sanitizers = normalize_sanitizers(&req.sanitizers)?;
    let cmake = require_tool(layout, "cmake")?;
    let mut warnings = Vec::new();
    let mut toolchain = cmake.source;
    if let Some(w) = path_fallback_warning(layout, "cmake", &cmake) {
        warnings.push(w);
    }

    let build_path = effective_build_dir(req, &sanitizers);
    let env = ToolEnv::for_layout(layout);

    // Step 1: Configure with Ninja + compile_commands.json (skipped when already configured
    // with matching settings; Ninja itself re-runs CMake if CMakeLists.txt changed).
    let cached_linker_flags = read_cmake_cache_value(&build_path, "CMAKE_EXE_LINKER_FLAGS");
    let cached_shared_linker_flags = read_cmake_cache_value(&build_path, "CMAKE_SHARED_LINKER_FLAGS");
    let cached_c_flags = read_cmake_cache_value(&build_path, "CMAKE_C_FLAGS");
    let cached_cxx_flags = read_cmake_cache_value(&build_path, "CMAKE_CXX_FLAGS");
    let had_cached_sanitizer = [
        &cached_c_flags,
        &cached_cxx_flags,
        &cached_linker_flags,
        &cached_shared_linker_flags,
    ]
    .iter()
    .any(|v| v.as_deref().is_some_and(|s| s.contains("-fsanitize=")));
    let mut did_configure = false;
    let mut configure_diagnostics = Vec::new();
    let cfg_elapsed = if can_skip_cmake_configure(&build_path, req, &sanitizers, cached_linker_flags.as_deref()) {
        Duration::ZERO
    } else {
        did_configure = true;
        let mut cfg_args = vec![
            "-S".into(),
            req.workspace.display().to_string(),
            "-B".into(),
            build_path.display().to_string(),
            "-G".into(),
            "Ninja".into(),
            "-DCMAKE_EXPORT_COMPILE_COMMANDS=ON".into(),
            format!("-DCMAKE_BUILD_TYPE={}", req.build_type),
        ];
        if let Some(clang) = resolve_tool(layout, "clang") {
            if let Some(w) = path_fallback_warning(layout, "clang", &clang) {
                toolchain = ToolchainSource::Path;
                warnings.push(w);
            }
            cfg_args.push(format!("-DCMAKE_C_COMPILER={}", clang.path.display()));
        }
        if let Some(clangxx) = resolve_tool(layout, "clang++") {
            if let Some(w) = path_fallback_warning(layout, "clang++", &clangxx) {
                toolchain = ToolchainSource::Path;
                warnings.push(w);
            }
            cfg_args.push(format!("-DCMAKE_CXX_COMPILER={}", clangxx.path.display()));
        }
        cfg_args.extend(cmake_static_args(
            req.static_link,
            !sanitizers.is_empty(),
            &req.extra_args,
            cached_linker_flags.as_deref(),
            &mut warnings,
        ));
        cfg_args.extend(cmake_flag_init_args(
            &req.extra_args,
            &sanitizers,
            had_cached_sanitizer,
            &mut warnings,
        ));
        cfg_args.extend(req.extra_args.iter().cloned());

        let mut cfg_cmd = Command::new(&cmake.path);
        cfg_cmd.args(&cfg_args).current_dir(&req.workspace);
        if cmake.source == ToolchainSource::Anvil {
            env.apply(&mut cfg_cmd);
        }
        apply_extra_env(&mut cfg_cmd, &req.env);
        let cfg_out = ctx
            .run(&mut cfg_cmd, req.timeout, "cmake configure", None)
            .map_err(|e| format!("failed to run cmake configure: {e}"))?;
        let mut diagnostics = parse_clang_diagnostics(&format!("{}\n{}", cfg_out.stdout, cfg_out.stderr));
        absolutize_diagnostics(&mut diagnostics, &[&req.workspace]);
        drop_own_unused_variables(&mut diagnostics, &req.extra_args);
        if !cfg_out.success() {
            let mut parts =
                RunParts::new("cmake configure", "cmake", toolchain, &req.workspace).captured(&cfg_out, req.timeout);
            parts.warnings = warnings;
            parts.command = full_command(&cmake.path, &cfg_args);
            parts.diagnostics = diagnostics;
            return Ok(finish_report(ctx, parts));
        }
        configure_diagnostics = diagnostics;
        cfg_out.elapsed
    };

    // Step 2: Build.
    let mut build_args = vec!["--build".into(), build_path.display().to_string()];
    if let Some(target) = &req.target {
        if !target.trim().is_empty() {
            build_args.extend(["--target".into(), target.clone()]);
        }
    }
    let make_build_cmd = || {
        let mut cmd = Command::new(&cmake.path);
        cmd.args(&build_args).current_dir(&req.workspace);
        if cmake.source == ToolchainSource::Anvil {
            env.apply(&mut cmd);
        }
        apply_extra_env(&mut cmd, &req.env);
        cmd
    };
    let mut build_out = ctx
        .run(&mut make_build_cmd(), req.timeout, "cmake build", None)
        .map_err(|e| format!("failed to run cmake build: {e}"))?;
    let lock_notes = if !build_out.success() {
        retry_or_diagnose_output_lock(
            &mut build_out,
            &[&build_path, &req.workspace],
            None,
            &build_path,
            &mut warnings,
            ctx,
            || {
                ctx.run(&mut make_build_cmd(), req.timeout, "cmake build (retry)", None)
                    .map_err(|e| format!("failed to run cmake build: {e}"))
            },
        )?
    } else {
        Vec::new()
    };

    let cc_json = build_path.join("compile_commands.json");
    let compile_commands = cc_json.is_file().then_some(cc_json);

    let combined_build = format!("{}\n{}", build_out.stdout, build_out.stderr);
    let mut diagnostics = parse_clang_diagnostics(&combined_build);
    absolutize_diagnostics(&mut diagnostics, &[&build_path, &req.workspace]);
    diagnostics.splice(0..0, configure_diagnostics);

    let built_exes = if build_out.success() {
        let exes = built_executables(&build_path);
        warnings.extend(standalone_warning(layout, &exes));
        warnings.extend(crt_mix_warnings(&exes));
        exes
    } else {
        attach_link_notes(
            layout,
            &mut diagnostics,
            &mut warnings,
            &lock_notes,
            &req.extra_args,
            &combined_build,
            &[&build_path, &req.workspace],
        );
        Vec::new()
    };
    let mut parts = RunParts::new("cmake build", "cmake", toolchain, &req.workspace).captured(&build_out, req.timeout);
    parts.duration += cfg_elapsed;
    parts.warnings = warnings;
    parts.command = full_command(&cmake.path, &build_args);
    parts.diagnostics = diagnostics;
    parts.refresh_clangd = did_configure && compile_commands.is_some();
    parts.compile_commands = compile_commands;
    parts.set_executables(built_exes);
    Ok(finish_report(ctx, parts))
}

pub(super) fn is_cpp_source(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("cc" | "cpp" | "cxx" | "c++" | "mm")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizers_normalize_and_reject_linux_only_ones() {
        assert_eq!(
            normalize_sanitizers(&["asan".into(), "ubsan".into()]).unwrap(),
            vec!["address", "undefined"]
        );
        assert_eq!(
            normalize_sanitizers(&["address,undefined".into(), "address".into()]).unwrap(),
            vec!["address", "undefined"]
        );
        let err = normalize_sanitizers(&["thread".into()]).unwrap_err();
        assert!(err.contains("not supported by llvm-mingw"), "{err}");
        let err2 = normalize_sanitizers(&["bogus".into()]).unwrap_err();
        assert!(err2.contains("unsupported sanitizer"), "{err2}");
    }
}
