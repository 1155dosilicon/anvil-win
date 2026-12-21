//! `cc_build` for projects with a Makefile (`mingw32-make`).

use std::path::{Path, PathBuf};
use std::process::Command;

use anvil_core::InstallLayout;
use anvil_env::dispatch::ToolEnv;

use crate::diag::{absolutize_diagnostics, parse_clang_diagnostics};

use super::artifacts::{built_executables, crt_mix_warnings, standalone_warning};
use super::cc_build::CcBuildRequest;
use super::link::{attach_link_notes, retry_or_diagnose_output_lock};
use super::report::{finish_report, RunParts, ToolchainRunReport};
use super::{
    apply_extra_env, call_env_var, full_command, path_fallback_warning, resolve_tool, CallContext, ToolchainSource,
};

pub(super) fn has_makefile(workspace: &Path) -> bool {
    ["GNUmakefile", "makefile", "Makefile"]
        .iter()
        .any(|name| workspace.join(name).is_file())
}

/// Unix tools bundled with llvm-mingw (`touch`, `rm`, `sh`...).
fn busybox_bin(layout: &InstallLayout) -> PathBuf {
    layout.toolchain_dir("llvm").join("busybox").join("bin")
}

/// First program that `make` or `cmd` could not start and that `busybox` ships.
///
/// `make` prints `process_begin: CreateProcess(NULL, touch all, ...) failed.`; recipes it hands
/// to `cmd` print `'touch' is not recognized...` (localized, but the name stays in quotes).
fn missing_unix_tool(output: &str, busybox: &Path) -> Option<String> {
    output.lines().find_map(|line| {
        let line = line.trim();
        let command = match line.split_once("CreateProcess(NULL, ") {
            Some((_, rest)) => rest.split([' ', ',']).next()?,
            None => line.strip_prefix('\'')?.split_once('\'')?.0,
        };
        let name = command.rsplit(['/', '\\']).next()?;
        let name = name.strip_suffix(".exe").unwrap_or(name);
        let plain = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
        (plain && busybox.join(format!("{name}.exe")).is_file()).then(|| name.to_string())
    })
}

pub(super) fn run_make_build(
    layout: &InstallLayout,
    req: &CcBuildRequest,
    ctx: &CallContext,
) -> Result<ToolchainRunReport, String> {
    let make = resolve_tool(layout, "mingw32-make")
        .or_else(|| resolve_tool(layout, "make"))
        .ok_or_else(|| "required tool `mingw32-make` not found in Anvil installation or PATH".to_string())?;
    let mut warnings: Vec<String> = path_fallback_warning(layout, "mingw32-make", &make)
        .into_iter()
        .collect();
    if !req.sanitizers.is_empty() {
        warnings.push(
            "`sanitizers` is not auto-injected for Makefile builds; pass sanitizer flags via `extra_args` (e.g. CFLAGS=...)"
                .into(),
        );
    }
    if req.static_link.is_some() {
        warnings
            .push("`static_link` is not auto-injected for Makefile builds; pass linker flags via `extra_args`".into());
    }
    let mut args = Vec::new();
    if let Some(target) = &req.target {
        if !target.trim().is_empty() {
            args.push(target.clone());
        }
    }
    args.extend(req.extra_args.iter().cloned());

    let env = ToolEnv::for_layout(layout);
    let busybox = busybox_bin(layout);
    let make_cmd = |with_busybox: bool| {
        let mut cmd = Command::new(&make.path);
        cmd.args(&args).current_dir(&req.workspace);
        if make.source == ToolchainSource::Anvil {
            env.apply(&mut cmd);
        }
        apply_extra_env(&mut cmd, &req.env);
        if with_busybox {
            // Last on PATH, so every tool that already resolved stays the same.
            let current = cmd
                .get_envs()
                .find(|(k, _)| k.eq_ignore_ascii_case("PATH"))
                .and_then(|(_, v)| v.map(|v| v.to_os_string()))
                .or_else(|| call_env_var(&req.env, "PATH"))
                .unwrap_or_default();
            let dirs = std::env::split_paths(&current).chain([busybox.clone()]);
            if let Ok(path) = std::env::join_paths(dirs) {
                cmd.env("PATH", path);
            }
        }
        cmd
    };
    let mut out = ctx
        .run(&mut make_cmd(false), req.timeout, "mingw32-make", None)
        .map_err(|e| format!("failed to run mingw32-make: {e}"))?;
    // busybox is not on PATH from the start: its `sh.exe` makes `make` run every recipe under
    // `sh`, which breaks Makefiles written for `cmd` (`del`, `if exist`).
    let mut first_run_warnings = Vec::new();
    let mut with_busybox = false;
    if !out.success() && !out.timed_out() && !ctx.cancelled() {
        let text = format!("{}\n{}", out.stdout, out.stderr);
        if let Some(tool) = missing_unix_tool(&text, &busybox) {
            warnings.push(format!(
                "the Makefile needs Unix tools (`{tool}` not found): re-ran make with llvm-mingw's busybox on PATH ({})",
                busybox.display()
            ));
            // Files compiled by the first run are not rebuilt: keep their warnings.
            first_run_warnings = parse_clang_diagnostics(&text);
            first_run_warnings.retain(|d| d.level == "warning");
            with_busybox = true;
            out = ctx
                .run(&mut make_cmd(true), req.timeout, "mingw32-make (busybox)", None)
                .map_err(|e| format!("failed to run mingw32-make: {e}"))?;
        }
    }
    let lock_notes = if !out.success() {
        retry_or_diagnose_output_lock(
            &mut out,
            &[&req.workspace],
            None,
            &req.workspace,
            &mut warnings,
            ctx,
            || {
                ctx.run(&mut make_cmd(with_busybox), req.timeout, "mingw32-make (retry)", None)
                    .map_err(|e| format!("failed to run mingw32-make: {e}"))
            },
        )?
    } else {
        Vec::new()
    };

    let combined = format!("{}\n{}", out.stdout, out.stderr);
    let mut diagnostics = first_run_warnings;
    diagnostics.extend(parse_clang_diagnostics(&combined));
    absolutize_diagnostics(&mut diagnostics, &[&req.workspace]);
    let built_exes = if out.success() {
        let exes = built_executables(&req.workspace);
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
            &combined,
            &[&req.workspace],
        );
        Vec::new()
    };
    let mut parts =
        RunParts::new("mingw32-make", "mingw32-make", make.source, &req.workspace).captured(&out, req.timeout);
    parts.warnings = warnings;
    parts.command = full_command(&make.path, &args);
    parts.diagnostics = diagnostics;
    parts.set_executables(built_exes);
    Ok(finish_report(ctx, parts))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_unix_tools_are_recognized_only_when_busybox_has_them() {
        let tmp = tempfile::tempdir().unwrap();
        for tool in ["touch", "rm", "sh"] {
            std::fs::write(tmp.path().join(format!("{tool}.exe")), b"stub").unwrap();
        }
        let find = |text: &str| missing_unix_tool(text, tmp.path());
        assert_eq!(
            find("gcc -c a.c\nprocess_begin: CreateProcess(NULL, touch all, ...) failed.\nmake (e=2): x\n").as_deref(),
            Some("touch")
        );
        assert_eq!(
            find("process_begin: CreateProcess(NULL, /bin/sh ./gen.sh, ...) failed.").as_deref(),
            Some("sh")
        );
        assert_eq!(
            find("'rm' n\u{e3}o \u{e9} reconhecido como um comando interno\n").as_deref(),
            Some("rm")
        );
        assert_eq!(
            find("process_begin: CreateProcess(NULL, python gen.py, ...) failed."),
            None
        );
        assert_eq!(find("a.c:1:10: fatal error: 'touch' file not found"), None);
        assert_eq!(find("'..' is not recognized"), None);
    }
}
