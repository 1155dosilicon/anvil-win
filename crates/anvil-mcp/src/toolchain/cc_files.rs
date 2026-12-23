//! `cc_build` with `files`: compiles C/C++ sources with Clang and `.asm` sources with NASM directly.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use anvil_core::InstallLayout;
use anvil_env::dispatch::ToolEnv;
use anvil_env::process::Captured;

use crate::diag::{absolutize_diagnostics, parse_clang_diagnostics, CompilerDiagnostic};

use super::artifacts::{crt_mix_warnings, standalone_warning};
use super::cc_build::{is_cpp_source, is_nasm_source, normalize_sanitizers, CcBuildRequest, DEFAULT_CC_FLAGS};
use super::cmake::STATIC_SKIPPED_SANITIZERS;
use super::link::{attach_link_notes, retry_or_diagnose_output_lock};
use super::report::{clean_text, finish_report, RunParts, ToolchainRunReport};
use super::{apply_extra_env, full_command, path_fallback_warning, require_tool, CallContext, ToolchainSource};

fn resolve_output_path(workspace: &Path, p: &Path) -> Result<PathBuf, String> {
    let raw = p.to_string_lossy();
    if raw.ends_with(['/', '\\']) {
        return Err(format!("output path must name a file, not a directory (`{raw}`)"));
    }
    if matches!(p.components().next(), Some(std::path::Component::Prefix(_))) && !p.is_absolute() {
        return Err(format!(
            "drive-relative output path `{raw}` is not supported; pass a relative path or full absolute path"
        ));
    }
    Ok(if p.is_absolute() {
        p.to_path_buf()
    } else {
        workspace.join(p)
    })
}

fn ensure_output_parent(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create output directory {}: {e}", parent.display()))?;
    }
    Ok(())
}

fn nasm_defines_entry(path: &Path, symbol: &str) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let label = format!("{symbol}:");
    text.lines().any(|l| {
        let code = l.split(';').next().unwrap_or("").trim();
        if code == label || code.starts_with(&format!("{label} ")) || code.starts_with(&format!("{label}\t")) {
            return true;
        }
        let mut parts = code.split_whitespace();
        if parts.next().is_some_and(|kw| kw.eq_ignore_ascii_case("global")) {
            let rest = &code[6..];
            return rest
                .split(|c: char| c.is_whitespace() || c == ',')
                .any(|tok| tok == symbol);
        }
        false
    })
}

fn compile_nasm_files(
    layout: &InstallLayout,
    req: &CcBuildRequest,
    abs_files: &[PathBuf],
    nasm_files: &[PathBuf],
    cc_files: &[PathBuf],
    sanitizers: &[String],
    ctx: &CallContext,
) -> Result<ToolchainRunReport, String> {
    let nasm = require_tool(layout, "nasm")?;
    let mut warnings: Vec<String> = path_fallback_warning(layout, "nasm", &nasm).into_iter().collect();
    let extra_out = extra_args_output(&req.extra_args);
    if req.output.is_some() && extra_out.is_some() {
        return Err("cannot specify both `output` and `-o` in `extra_args`".into());
    }
    let compile_only = req.extra_args.iter().any(|a| matches!(a.as_str(), "-c" | "-S" | "-E"));
    if compile_only && !cc_files.is_empty() {
        return Err(
            "compile-only flags (-c/-S/-E) cannot be combined with mixed NASM and C/C++ files; compile them in separate cc_build calls".into(),
        );
    }
    if compile_only && nasm_files.len() > 1 && (req.output.is_some() || extra_out.is_some()) {
        return Err(
            "cannot specify `output` or `-o` with `-c` and multiple assembly files; compile them individually or omit `output`".into(),
        );
    }
    let _obj_tmp = if compile_only {
        None
    } else {
        Some(tempfile::tempdir().map_err(|e| format!("failed to create temp dir for objects: {e}"))?)
    };

    let started = Instant::now();
    let mut obj_paths = Vec::with_capacity(nasm_files.len());
    let mut combined_stdout = String::new();
    let mut combined_stderr = String::new();
    let mut diagnostics = Vec::new();
    let mut last_cmd = Vec::new();
    let mut last_cap: Option<Captured> = None;

    for (idx, asm) in nasm_files.iter().enumerate() {
        let obj = if let Some(tmp) = &_obj_tmp {
            let stem = asm.file_stem().and_then(|s| s.to_str()).unwrap_or("asm");
            tmp.path().join(format!("{stem}_{idx}.obj"))
        } else if nasm_files.len() == 1 && cc_files.is_empty() {
            if let Some(p) = req.output.as_deref().or(extra_out.as_deref()) {
                resolve_output_path(&req.workspace, p)?
            } else {
                asm.with_extension("obj")
            }
        } else {
            asm.with_extension("obj")
        };

        ensure_output_parent(&obj)?;

        let mut nasm_args = vec!["-f".into(), "win64".into()];
        if wants_default_debug_info(&req.extra_args) {
            nasm_args.push("-g".into());
        }
        // Forward preprocessor/include flags (`-I`, `-D`) to NASM so `%include` and macros work.
        let mut extra_it = req.extra_args.iter();
        while let Some(arg) = extra_it.next() {
            if matches!(arg.as_str(), "-I" | "-i" | "-D" | "-d") {
                nasm_args.push(arg.clone());
                if let Some(val) = extra_it.next() {
                    nasm_args.push(val.clone());
                }
            } else if arg.starts_with("-I") || arg.starts_with("-D") {
                nasm_args.push(arg.clone());
            }
        }
        nasm_args.extend([asm.display().to_string(), "-o".into(), obj.display().to_string()]);
        last_cmd = full_command(&nasm.path, &nasm_args);
        let mut cmd = Command::new(&nasm.path);
        cmd.args(&nasm_args).current_dir(&req.workspace);
        if nasm.source == ToolchainSource::Anvil {
            ToolEnv::for_layout(layout).apply(&mut cmd);
        }
        apply_extra_env(&mut cmd, &req.env);
        let cap = ctx
            .run(&mut cmd, req.timeout, "nasm", None)
            .map_err(|e| format!("failed to run nasm: {e}"))?;
        let out = clean_text(&cap.stdout);
        let err = clean_text(&cap.stderr);
        combined_stdout.push_str(&out);
        combined_stderr.push_str(&err);
        diagnostics.extend(parse_clang_diagnostics(&err));
        if !cap.success() {
            absolutize_diagnostics(&mut diagnostics, &[&req.workspace]);
            let mut parts =
                RunParts::new("nasm assemble", "nasm", nasm.source, &req.workspace).captured(&cap, req.timeout);
            parts.duration = started.elapsed();
            parts.stdout = combined_stdout;
            parts.stderr = combined_stderr;
            parts.warnings = warnings;
            parts.command = last_cmd;
            parts.diagnostics = diagnostics;
            return Ok(finish_report(ctx, parts));
        }
        last_cap = Some(cap);
        obj_paths.push(obj);
    }

    if compile_only && cc_files.is_empty() {
        let mut cap = last_cap.expect("nasm_files is non-empty");
        cap.elapsed = started.elapsed();
        absolutize_diagnostics(&mut diagnostics, &[&req.workspace]);
        let mut parts = RunParts::new("nasm assemble", "nasm", nasm.source, &req.workspace).captured(&cap, req.timeout);
        parts.stdout = combined_stdout;
        parts.stderr = combined_stderr;
        parts.warnings = warnings;
        parts.command = last_cmd;
        parts.diagnostics = diagnostics;
        parts.set_executables(obj_paths);
        return Ok(finish_report(ctx, parts));
    }

    let first = &abs_files[0];
    let source_dir = first
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(&req.workspace);
    let out_path = if let Some(p) = req.output.as_deref().or(extra_out.as_deref()) {
        resolve_output_path(&req.workspace, p)?
    } else {
        let stem = first
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "a".into());
        source_dir.join(format!("{stem}{}", std::env::consts::EXE_SUFFIX))
    };

    let is_cpp = cc_files.iter().any(|f| is_cpp_source(f));
    let tool_name = if is_cpp { "clang++" } else { "clang" };
    let compiler = require_tool(layout, tool_name)?;
    if let Some(w) = path_fallback_warning(layout, tool_name, &compiler) {
        warnings.push(w);
    }

    let standalone_entry = if cc_files.is_empty() && !nasm_files.iter().any(|f| nasm_defines_entry(f, "main")) {
        if nasm_files.iter().any(|f| nasm_defines_entry(f, "_start")) {
            Some("_start")
        } else if nasm_files.iter().any(|f| nasm_defines_entry(f, "mainCRTStartup")) {
            Some("mainCRTStartup")
        } else {
            None
        }
    } else {
        None
    };

    let mut args = Vec::new();
    if !cc_files.is_empty() {
        for default_flag in DEFAULT_CC_FLAGS {
            if !req.extra_args.iter().any(|a| a == default_flag) {
                args.push((*default_flag).to_string());
            }
        }
    }
    if wants_default_debug_info(&req.extra_args) {
        args.push("-g".into());
    }
    if !sanitizers.is_empty() {
        args.push(format!("-fsanitize={}", sanitizers.join(",")));
        args.push("-fno-omit-frame-pointer".into());
    }
    if let Some(entry) = standalone_entry {
        if !req.extra_args.iter().any(|a| a == "-nostdlib") {
            args.push("-nostdlib".into());
        }
        if !req
            .extra_args
            .iter()
            .any(|a| a.starts_with("-Wl,-e,") || a.starts_with("-Wl,--entry"))
        {
            args.push(format!("-Wl,-e,{entry}"));
        }
    } else {
        match resolve_single_file_static_link(is_cpp, req.static_link, !sanitizers.is_empty(), &req.extra_args) {
            StaticLinkDecision::Add => args.push("-static".into()),
            StaticLinkDecision::SkipWithWarning(w) => warnings.push(w),
            StaticLinkDecision::Skip => {}
        }
        // Anvil's `clang++.cfg` links libc++/libunwind statically; `static_link: false`
        // asks for the DLLs, so skip it (keeping llvm-mingw's own configuration).
        let anvil_cxx_cfg = anvil_env::toolchain_config::clangxx_cfg_path(layout);
        if is_cpp
            && req.static_link == Some(false)
            && compiler.source == ToolchainSource::Anvil
            && anvil_cxx_cfg.is_file()
            && !req.extra_args.iter().any(|a| a.contains("-config"))
        {
            args.extend(
                anvil_env::toolchain_config::DYNAMIC_CXX_RUNTIME_ARGS
                    .iter()
                    .map(|a| a.to_string()),
            );
        }
    }
    for f in cc_files {
        args.push(f.display().to_string());
    }
    for obj in &obj_paths {
        args.push(obj.display().to_string());
    }
    if cc_files.is_empty() {
        // Do not forward NASM-only preprocessor flags when there are no C/C++ sources.
        let mut extra_it = req.extra_args.iter();
        while let Some(arg) = extra_it.next() {
            if matches!(arg.as_str(), "-I" | "-i" | "-D" | "-d") {
                let _ = extra_it.next();
            } else if arg.starts_with("-I") || arg.starts_with("-D") {
                continue;
            } else {
                args.push(arg.clone());
            }
        }
    } else {
        args.extend(req.extra_args.iter().cloned());
    }
    if standalone_entry.is_some() && !req.extra_args.iter().any(|a| a.eq_ignore_ascii_case("-lkernel32")) {
        args.push("-lkernel32".into());
    }
    if req.output.is_some() || extra_out.is_none() {
        args.push("-o".into());
        args.push(out_path.display().to_string());
    }

    ensure_output_parent(&out_path)?;

    let make_link_cmd = || {
        let mut cmd = Command::new(&compiler.path);
        cmd.args(&args).current_dir(&req.workspace);
        if compiler.source == ToolchainSource::Anvil {
            ToolEnv::for_layout(layout).apply(&mut cmd);
        }
        apply_extra_env(&mut cmd, &req.env);
        cmd
    };

    let stage = format!("nasm+{tool_name}");
    let mut out = ctx
        .run(&mut make_link_cmd(), req.timeout, &stage, None)
        .map_err(|e| format!("failed to run {tool_name}: {e}"))?;
    let lock_notes = if !out.success() {
        retry_or_diagnose_output_lock(
            &mut out,
            &[&req.workspace, source_dir],
            Some(&out_path),
            out_path.parent().unwrap_or(&req.workspace),
            &mut warnings,
            ctx,
            || {
                ctx.run(&mut make_link_cmd(), req.timeout, &format!("{stage} (retry)"), None)
                    .map_err(|e| format!("failed to run {tool_name}: {e}"))
            },
        )?
    } else {
        Vec::new()
    };
    out.elapsed = started.elapsed();
    let link_out = clean_text(&out.stdout);
    let link_err = clean_text(&out.stderr);
    combined_stdout.push_str(&link_out);
    combined_stderr.push_str(&link_err);
    let combined_link = format!("{link_out}\n{link_err}");
    diagnostics.extend(parse_clang_diagnostics(&combined_link));
    absolutize_diagnostics(&mut diagnostics, &[&req.workspace]);

    let ok = out.success();
    let output = (ok && out_path.is_file()).then_some(out_path);
    let is_exe = output.as_ref().is_some_and(|p| {
        p.extension()
            .is_some_and(|e| e.eq_ignore_ascii_case(std::env::consts::EXE_EXTENSION))
    });
    if is_exe {
        warnings.extend(standalone_warning(layout, output.as_slice()));
        warnings.extend(crt_mix_warnings(output.as_slice()));
    } else if !ok {
        attach_link_notes(
            layout,
            &mut diagnostics,
            &mut warnings,
            &lock_notes,
            &req.extra_args,
            &combined_link,
            &[&req.workspace, source_dir],
        );
    }

    let toolchain = if nasm.source == ToolchainSource::Path || compiler.source == ToolchainSource::Path {
        ToolchainSource::Path
    } else {
        ToolchainSource::Anvil
    };
    let mut parts = RunParts::new("nasm build", stage, toolchain, &req.workspace).captured(&out, req.timeout);
    parts.stdout = combined_stdout;
    parts.stderr = combined_stderr;
    parts.warnings = warnings;
    parts.command = full_command(&compiler.path, &args);
    parts.diagnostics = diagnostics;
    parts.output = output;
    Ok(finish_report(ctx, parts))
}

fn is_c_source(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "c")
}

/// `-std=c++23` / `-std=gnu++20` (`cpp`) or `-std=c17` / `-std=gnu11` (not `cpp`).
fn is_std_flag(arg: &str, cpp: bool) -> bool {
    arg.strip_prefix("-std=").is_some_and(|std| std.contains("++") == cpp)
}

enum CObjects {
    Built(Vec<CompilerDiagnostic>),
    Failed(Box<ToolchainRunReport>),
}

/// Compile the `.c` files of a C + C++ build with `clang`, replacing them in `inputs` with objects.
fn compile_c_objects(
    layout: &InstallLayout,
    req: &CcBuildRequest,
    inputs: &mut [PathBuf],
    sanitizers: &[String],
    objects_dir: &Path,
    ctx: &CallContext,
) -> Result<CObjects, String> {
    let clang = require_tool(layout, "clang")?;
    let mut all = Vec::new();
    for (i, input) in inputs.iter_mut().enumerate().filter(|(_, f)| is_c_source(f)) {
        let object = objects_dir.join(format!("{i}.o"));
        let mut args: Vec<String> = DEFAULT_CC_FLAGS.iter().map(|f| f.to_string()).collect();
        // Link-only flags are of no use here and would only warn.
        args.push("-Wno-unused-command-line-argument".into());
        if wants_default_debug_info(&req.extra_args) {
            args.push("-g".into());
        }
        if !sanitizers.is_empty() {
            args.push(format!("-fsanitize={}", sanitizers.join(",")));
            args.push("-fno-omit-frame-pointer".into());
        }
        let mut extra = req.extra_args.iter();
        while let Some(arg) = extra.next() {
            if arg == "-o" {
                extra.next();
            } else if !is_std_flag(arg, true) && !(arg.starts_with("-o") && arg.len() > 2) {
                args.push(arg.clone());
            }
        }
        args.extend(["-c".into(), input.display().to_string()]);
        args.extend(["-o".into(), object.display().to_string()]);
        let mut cmd = Command::new(&clang.path);
        cmd.args(&args).current_dir(&req.workspace);
        if clang.source == ToolchainSource::Anvil {
            ToolEnv::for_layout(layout).apply(&mut cmd);
        }
        apply_extra_env(&mut cmd, &req.env);
        let out = ctx
            .run(&mut cmd, req.timeout, "clang", None)
            .map_err(|e| format!("failed to run clang: {e}"))?;
        let mut diagnostics = parse_clang_diagnostics(&format!("{}\n{}", out.stdout, out.stderr));
        absolutize_diagnostics(&mut diagnostics, &[&req.workspace]);
        all.append(&mut diagnostics);
        if !out.success() {
            let mut parts = RunParts::new("clang", "clang", clang.source, &req.workspace).captured(&out, req.timeout);
            parts.command = full_command(&clang.path, &args);
            parts.diagnostics = all;
            return Ok(CObjects::Failed(Box::new(finish_report(ctx, parts))));
        }
        *input = object;
    }
    Ok(CObjects::Built(all))
}

pub(super) fn compile_cc_files(
    layout: &InstallLayout,
    req: &CcBuildRequest,
    ctx: &CallContext,
) -> Result<ToolchainRunReport, String> {
    let sanitizers = normalize_sanitizers(&req.sanitizers)?;
    let abs_files: Vec<PathBuf> = req
        .files
        .iter()
        .map(|f| {
            if f.is_absolute() {
                f.clone()
            } else {
                req.workspace.join(f)
            }
        })
        .collect();
    for f in &abs_files {
        if !f.is_file() {
            return Err(format!("source file does not exist: {}", f.display()));
        }
    }
    let (nasm_files, cc_files): (Vec<PathBuf>, Vec<PathBuf>) =
        abs_files.iter().cloned().partition(|f| is_nasm_source(f));
    if !nasm_files.is_empty() {
        return compile_nasm_files(layout, req, &abs_files, &nasm_files, &cc_files, &sanitizers, ctx);
    }

    let first = &abs_files[0];
    let is_cpp = abs_files.iter().any(|f| is_cpp_source(f));
    let tool_name = if is_cpp { "clang++" } else { "clang" };
    let compiler = require_tool(layout, tool_name)?;
    let mut warnings: Vec<String> = path_fallback_warning(layout, tool_name, &compiler)
        .into_iter()
        .collect();

    let compile_only = req.extra_args.iter().any(|a| matches!(a.as_str(), "-c" | "-S" | "-E"));
    let extra_out = extra_args_output(&req.extra_args);
    if req.output.is_some() && extra_out.is_some() {
        return Err("cannot specify both `output` and `-o` in `extra_args`".into());
    }
    let source_dir = first
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(&req.workspace);
    let out_path = match (req.output.as_deref(), extra_out.as_deref()) {
        (Some(p), _) | (None, Some(p)) => Some(resolve_output_path(&req.workspace, p)?),
        (None, None) if compile_only => None,
        (None, None) => {
            let stem = first
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "a".into());
            Some(source_dir.join(format!("{stem}{}", std::env::consts::EXE_SUFFIX)))
        }
    };

    let mut args = Vec::new();
    for default_flag in DEFAULT_CC_FLAGS {
        if !req.extra_args.iter().any(|a| a == default_flag) {
            args.push((*default_flag).to_string());
        }
    }
    // Debug info by default (also with `-O2`, like CMake's RelWithDebInfo), so ASan
    // reports and `debug_run` show source lines; only an explicit `-g*` / `-s` wins.
    if wants_default_debug_info(&req.extra_args) {
        args.push("-g".into());
    }
    if !sanitizers.is_empty() {
        args.push(format!("-fsanitize={}", sanitizers.join(",")));
        args.push("-fno-omit-frame-pointer".into());
    }
    match resolve_single_file_static_link(is_cpp, req.static_link, !sanitizers.is_empty(), &req.extra_args) {
        StaticLinkDecision::Add => args.push("-static".into()),
        StaticLinkDecision::SkipWithWarning(w) => warnings.push(w),
        StaticLinkDecision::Skip => {}
    }
    // Anvil's `clang++.cfg` links libc++/libunwind statically; `static_link: false`
    // asks for the DLLs, so skip it (keeping llvm-mingw's own configuration).
    let anvil_cxx_cfg = anvil_env::toolchain_config::clangxx_cfg_path(layout);
    if is_cpp
        && req.static_link == Some(false)
        && compiler.source == ToolchainSource::Anvil
        && anvil_cxx_cfg.is_file()
        && !req.extra_args.iter().any(|a| a.contains("-config"))
    {
        args.extend(
            anvil_env::toolchain_config::DYNAMIC_CXX_RUNTIME_ARGS
                .iter()
                .map(|a| a.to_string()),
        );
    }
    // `clang++` would compile `.c` files as C++ and reject valid C: build those with `clang` first.
    let mixed = is_cpp && !compile_only && abs_files.iter().any(|f| is_c_source(f));
    let mut inputs = abs_files.clone();
    let objects_dir;
    let mut c_diagnostics = Vec::new();
    if mixed {
        objects_dir = tempfile::tempdir().map_err(|e| format!("failed to create a directory for C objects: {e}"))?;
        match compile_c_objects(layout, req, &mut inputs, &sanitizers, objects_dir.path(), ctx)? {
            CObjects::Built(diagnostics) => c_diagnostics = diagnostics,
            CObjects::Failed(report) => return Ok(*report),
        }
    }
    args.extend(inputs.iter().map(|f| f.display().to_string()));
    if req.output.is_some() || extra_out.is_none() {
        if let Some(out) = &out_path {
            args.push("-o".into());
            args.push(out.display().to_string());
        }
    }
    // With both languages, `-std=c17` was meant for the C files.
    args.extend(
        req.extra_args
            .iter()
            .filter(|a| !(mixed && is_std_flag(a, false)))
            .cloned(),
    );

    if let Some(out) = &out_path {
        ensure_output_parent(out)?;
    }

    let make_cc_cmd = || {
        let mut cmd = Command::new(&compiler.path);
        cmd.args(&args).current_dir(&req.workspace);
        if compiler.source == ToolchainSource::Anvil {
            ToolEnv::for_layout(layout).apply(&mut cmd);
        }
        apply_extra_env(&mut cmd, &req.env);
        cmd
    };

    let mut out = ctx
        .run(&mut make_cc_cmd(), req.timeout, tool_name, None)
        .map_err(|e| format!("failed to run {tool_name}: {e}"))?;
    let lock_notes = if !out.success() {
        retry_or_diagnose_output_lock(
            &mut out,
            &[&req.workspace, source_dir],
            out_path.as_deref(),
            out_path.as_deref().and_then(Path::parent).unwrap_or(&req.workspace),
            &mut warnings,
            ctx,
            || {
                ctx.run(&mut make_cc_cmd(), req.timeout, &format!("{tool_name} (retry)"), None)
                    .map_err(|e| format!("failed to run {tool_name}: {e}"))
            },
        )?
    } else {
        Vec::new()
    };
    let combined_out = format!("{}\n{}", out.stdout, out.stderr);
    let mut diagnostics = parse_clang_diagnostics(&combined_out);
    absolutize_diagnostics(&mut diagnostics, &[&req.workspace]);
    diagnostics.splice(0..0, c_diagnostics);

    let ok = out.success();
    let output = out_path.filter(|p| ok && p.is_file());
    let is_exe = output.as_ref().is_some_and(|p| {
        p.extension()
            .is_some_and(|e| e.eq_ignore_ascii_case(std::env::consts::EXE_EXTENSION))
    });
    if is_exe {
        warnings.extend(standalone_warning(layout, output.as_slice()));
        warnings.extend(crt_mix_warnings(output.as_slice()));
    } else if !ok {
        attach_link_notes(
            layout,
            &mut diagnostics,
            &mut warnings,
            &lock_notes,
            &req.extra_args,
            &combined_out,
            &[&req.workspace, source_dir],
        );
    }
    let mut parts = RunParts::new(tool_name, tool_name, compiler.source, &req.workspace).captured(&out, req.timeout);
    parts.warnings = warnings;
    parts.command = full_command(&compiler.path, &args);
    parts.diagnostics = diagnostics;
    parts.output = output;
    Ok(finish_report(ctx, parts))
}

/// `-g` is added unless the caller chose the debug info level (`-g*`, `-gline-tables-only`,
/// `-g0`) or asked to strip symbols (`-s`, `-Wl,-s`, `-Wl,--strip-all`). Optimization
/// flags do not count: `-O2 -g` is a normal combination.
fn wants_default_debug_info(extra_args: &[String]) -> bool {
    !extra_args.iter().any(|a| {
        a.starts_with("-g") || a == "-s" || a == "-Wl,-s" || a.starts_with("-Wl,--strip") || a == "--strip-all"
    })
}

/// Extract the last `-o <path>` / `-o<path>` passed via `extra_args`.
fn extra_args_output(extra_args: &[String]) -> Option<PathBuf> {
    let mut out = None;
    let mut iter = extra_args.iter();
    while let Some(arg) = iter.next() {
        if arg == "-o" {
            if let Some(val) = iter.next().filter(|v| !v.is_empty()) {
                out = Some(PathBuf::from(val));
            }
        } else if let Some(val) = arg.strip_prefix("-o") {
            if !val.is_empty() {
                out = Some(PathBuf::from(val));
            }
        }
    }
    out
}

#[derive(Debug, PartialEq, Eq)]
enum StaticLinkDecision {
    Add,
    Skip,
    SkipWithWarning(String),
}

pub(super) fn has_sanitizer_flag(extra_args: &[String]) -> bool {
    extra_args.iter().any(|a| a.contains("-fsanitize="))
}

fn resolve_single_file_static_link(
    is_cpp: bool,
    explicit: Option<bool>,
    has_sanitizers: bool,
    extra_args: &[String],
) -> StaticLinkDecision {
    if explicit == Some(false) {
        return StaticLinkDecision::Skip;
    }
    let want_static = explicit.unwrap_or(is_cpp);
    if !want_static {
        return StaticLinkDecision::Skip;
    }
    // Already requested explicitly or compiling without linking / building a DLL.
    let already_or_incompatible = extra_args.iter().any(|a| {
        matches!(
            a.as_str(),
            "-static" | "-shared" | "-c" | "-S" | "-E" | "-dynamic" | "-Wl,-Bdynamic"
        )
    });
    if already_or_incompatible {
        return StaticLinkDecision::Skip;
    }
    if has_sanitizers || has_sanitizer_flag(extra_args) {
        if explicit == Some(true) {
            return StaticLinkDecision::SkipWithWarning(STATIC_SKIPPED_SANITIZERS.into());
        }
        return StaticLinkDecision::Skip;
    }
    StaticLinkDecision::Add
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_file_static_link_defaults_safely() {
        let s = |xs: &[&str]| xs.iter().map(|v| v.to_string()).collect::<Vec<_>>();
        // C++ defaults to -static so standalone Windows .exe runs without libc++.dll/libunwind.dll.
        assert_eq!(
            resolve_single_file_static_link(true, None, false, &[]),
            StaticLinkDecision::Add
        );
        // C defaults to UCRT only (no -static needed unless explicitly requested).
        assert_eq!(
            resolve_single_file_static_link(false, None, false, &[]),
            StaticLinkDecision::Skip
        );
        assert_eq!(
            resolve_single_file_static_link(false, Some(true), false, &[]),
            StaticLinkDecision::Add
        );
        // Opting out explicitly works.
        assert_eq!(
            resolve_single_file_static_link(true, Some(false), false, &[]),
            StaticLinkDecision::Skip
        );
        // Sanitizers, -shared, -c, and existing -static disable automatic injection.
        assert_eq!(
            resolve_single_file_static_link(true, None, false, &s(&["-fsanitize=address,undefined"])),
            StaticLinkDecision::Skip
        );
        assert_eq!(
            resolve_single_file_static_link(true, None, true, &[]),
            StaticLinkDecision::Skip
        );
        assert!(matches!(
            resolve_single_file_static_link(true, Some(true), false, &s(&["-fsanitize=address"])),
            StaticLinkDecision::SkipWithWarning(_)
        ));
        assert!(matches!(
            resolve_single_file_static_link(true, Some(true), true, &[]),
            StaticLinkDecision::SkipWithWarning(_)
        ));
        assert_eq!(
            resolve_single_file_static_link(true, None, false, &s(&["-shared"])),
            StaticLinkDecision::Skip
        );
        assert_eq!(
            resolve_single_file_static_link(true, None, false, &s(&["-c"])),
            StaticLinkDecision::Skip
        );
        assert_eq!(
            resolve_single_file_static_link(true, None, false, &s(&["-static"])),
            StaticLinkDecision::Skip
        );
    }

    #[test]
    fn debug_info_is_kept_with_optimization_flags() {
        let s = |xs: &[&str]| xs.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(wants_default_debug_info(&s(&[])));
        assert!(wants_default_debug_info(&s(&["-O2"])));
        assert!(wants_default_debug_info(&s(&["-O3", "-fsanitize=address"])));
        assert!(!wants_default_debug_info(&s(&["-O2", "-g0"])));
        assert!(!wants_default_debug_info(&s(&["-gline-tables-only"])));
        assert!(!wants_default_debug_info(&s(&["-s"])));
        assert!(!wants_default_debug_info(&s(&["-Wl,--strip-all"])));
    }

    #[test]
    fn extra_args_output_parses_separate_and_joined_o_flags() {
        let s = |xs: &[&str]| xs.iter().map(|v| v.to_string()).collect::<Vec<_>>();
        assert_eq!(extra_args_output(&s(&["-O2", "-Wall"])), None);
        assert_eq!(extra_args_output(&s(&["-o", "a.exe"])), Some(PathBuf::from("a.exe")));
        assert_eq!(
            extra_args_output(&s(&["-ocustom.exe"])),
            Some(PathBuf::from("custom.exe"))
        );
        assert_eq!(
            extra_args_output(&s(&["-o", "first.exe", "-o", "second.exe"])),
            Some(PathBuf::from("second.exe"))
        );
    }

    #[test]
    fn nasm_defines_entry_handles_uppercase_tabs_and_comma_lists() {
        let tmp = tempfile::tempdir().unwrap();
        let f1 = tmp.path().join("upper.asm");
        std::fs::write(&f1, "GLOBAL\tfoo, _start ; entry\n_start:\n    ret\n").unwrap();
        assert!(nasm_defines_entry(&f1, "_start"));
        assert!(nasm_defines_entry(&f1, "foo"));
        assert!(!nasm_defines_entry(&f1, "main"));
    }
}
