//! `rust_cargo`: Cargo actions with JSON diagnostics, offline fallback and libtest parsing.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anvil_core::InstallLayout;
use anvil_env::dispatch::ToolEnv;
use anvil_env::net::{cargo_offline_reason, is_network_failure};

use crate::diag::{
    absolutize, absolutize_diagnostics, parse_cargo_json_diagnostics, parse_libtest, parse_rustfmt_check,
};

use super::artifacts::{cargo_built_executables, crt_mix_warnings};
use super::link::{attach_link_notes, retry_or_diagnose_output_lock};
use super::report::{finish_report, RunParts, ToolchainRunReport};
use super::{
    apply_extra_env, call_env_var, full_command, path_fallback_warning, require_tool, CallContext, ToolchainSource,
};

pub struct CargoRequest {
    pub action: String,
    pub workspace: PathBuf,
    pub release: bool,
    pub package: Option<String>,
    pub test_filter: Option<String>,
    pub extra_args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub timeout: Duration,
}

/// Fail fast, like `cc_build` does for a missing `CMakeLists.txt`, instead of returning the raw OS
/// error from spawning cargo in a missing directory (`os error 267` on Windows). Cargo itself
/// searches parent directories for `Cargo.toml`, so a crate subdirectory is accepted.
fn check_cargo_workspace(workspace: &Path, extra_args: &[String]) -> Result<(), String> {
    if !workspace.is_dir() {
        return Err(format!("workspace directory does not exist: {}", workspace.display()));
    }
    let manifest_path = extra_args
        .iter()
        .any(|a| a == "--manifest-path" || a.starts_with("--manifest-path="));
    if !manifest_path && !workspace.ancestors().any(|dir| dir.join("Cargo.toml").is_file()) {
        return Err(format!(
            "no Cargo.toml in {} or its parent directories (set `workspace` to the crate or Cargo workspace root)",
            workspace.display()
        ));
    }
    Ok(())
}

/// `cargo:warning=...` from build scripts (`warning: pkg@0.1.0: libfoo not found`): Cargo prints them
/// on stderr only, and they are how a build script reports a degraded build.
fn build_script_warnings(stderr: &str) -> Vec<String> {
    const MAX: usize = 10;
    let mut found: Vec<String> = stderr
        .lines()
        .filter_map(|l| {
            let rest = l.trim_end().strip_prefix("warning: ")?;
            let (package, message) = rest.split_once(": ")?;
            let (name, version) = package.split_once('@')?;
            let is_package = !name.contains(char::is_whitespace) && version.starts_with(|c: char| c.is_ascii_digit());
            is_package.then(|| format!("build script of {package}: {message}"))
        })
        .collect();
    if found.len() > MAX {
        let more = found.len() - MAX;
        found.truncate(MAX);
        found.push(format!("(+{more} more build script warnings)"));
    }
    found
}

/// Cargo stops at the first test program that fails: say so when others were built but not run.
fn skipped_test_targets(stdout: &str, stderr: &str) -> Option<String> {
    let built = stdout
        .lines()
        .filter(|l| l.starts_with('{'))
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v["reason"] == "compiler-artifact" && v["profile"]["test"] == true && v["executable"].is_string())
        .count();
    let ran = stderr
        .lines()
        .filter(|l| l.trim_start().starts_with("Running "))
        .count();
    (ran > 0 && built > ran).then(|| {
        format!(
            "cargo stopped at the first failing test program: {} more (and any doctests) did not run; pass extra_args [\"--no-fail-fast\"] to run all",
            built - ran
        )
    })
}

/// Run Cargo with isolated Anvil environment and structured diagnostic parsing.
pub fn run_cargo(layout: &InstallLayout, req: &CargoRequest, ctx: &CallContext) -> Result<ToolchainRunReport, String> {
    check_cargo_workspace(&req.workspace, &req.extra_args)?;
    let cargo = require_tool(layout, "cargo")?;
    let mut warnings: Vec<String> = path_fallback_warning(layout, "cargo", &cargo).into_iter().collect();

    let has_message_format = req
        .extra_args
        .iter()
        .any(|a| a == "--message-format" || a.starts_with("--message-format="));

    let has_target_selector = req.extra_args.iter().any(|a| {
        matches!(
            a.as_str(),
            "--all-targets"
                | "--lib"
                | "--bins"
                | "--bin"
                | "--tests"
                | "--test"
                | "--examples"
                | "--example"
                | "--benches"
                | "--bench"
        ) || a.starts_with("--bin=")
            || a.starts_with("--test=")
            || a.starts_with("--example=")
            || a.starts_with("--bench=")
    });

    let mut args: Vec<String> = Vec::new();
    let json_diags = match req.action.as_str() {
        "check" | "build" | "test" => {
            args.push(req.action.clone());
            true
        }
        "clippy" => {
            args.push("clippy".into());
            if !has_target_selector {
                args.push("--all-targets".into());
            }
            true
        }
        "clippy_fix" => {
            args.push("clippy".into());
            if !has_target_selector {
                args.push("--all-targets".into());
            }
            for flag in ["--fix", "--allow-dirty", "--allow-staged", "--allow-no-vcs"] {
                if !req.extra_args.iter().any(|a| a == flag) {
                    args.push(flag.into());
                }
            }
            true
        }
        "doc" => {
            args.push("doc".into());
            if !req.extra_args.iter().any(|a| a == "--no-deps") {
                args.push("--no-deps".into());
            }
            true
        }
        "fmt_check" => {
            args.extend(["fmt".into(), "--check".into()]);
            false
        }
        "fmt" => {
            args.push("fmt".into());
            false
        }
        "clean" => {
            args.push("clean".into());
            false
        }
        other => {
            return Err(format!(
                "unsupported cargo action '{other}' (expected: check, build, test, clippy, clippy_fix, doc, fmt_check, fmt, clean, cached_crates)"
            ));
        }
    };
    if json_diags && !has_message_format {
        args.push("--message-format=json".into());
    }

    if req.release
        && matches!(
            req.action.as_str(),
            "check" | "build" | "test" | "clippy" | "clippy_fix" | "doc" | "clean"
        )
        && !req.extra_args.iter().any(|a| a == "--release" || a == "-r")
    {
        args.push("--release".into());
    }
    if let Some(pkg) = &req.package {
        if !pkg.trim().is_empty() {
            args.extend(["-p".into(), pkg.clone()]);
        }
    }
    if let Some(filter) = &req.test_filter {
        if req.action == "test" && !filter.trim().is_empty() {
            args.push(filter.clone());
        }
    }
    args.extend(req.extra_args.iter().cloned());
    if req.action == "fmt_check" && !req.extra_args.iter().any(|a| a.starts_with("--color")) {
        // Plain diffs (no ANSI escapes) that `parse_rustfmt_check` turns into diagnostics.
        if !req.extra_args.iter().any(|a| a == "--") {
            args.push("--".into());
        }
        args.push("--color=never".into());
    }

    if cargo.source == ToolchainSource::Anvil {
        if let Some(file) = anvil_env::rustup::find_toolchain_file(&req.workspace) {
            warnings.push(format!(
                "{} pins a Rust toolchain, but rust_cargo always uses Anvil's (stable {}); run cargo in a shell to use rustup's",
                file.display(),
                anvil_env::dispatch::GNULLVM_TRIPLE
            ));
        }
    }

    if !req.extra_args.iter().any(|a| a.starts_with("--manifest-path")) && !req.workspace.join("Cargo.toml").is_file() {
        if let Some(dir) = req
            .workspace
            .ancestors()
            .skip(1)
            .find(|d| d.join("Cargo.toml").is_file())
        {
            warnings.push(format!(
                "no Cargo.toml in `workspace`: cargo used {}",
                dir.join("Cargo.toml").display()
            ));
        }
    }

    let make_cmd = |offline: bool| {
        let mut cmd = Command::new(&cargo.path);
        cmd.args(&args).current_dir(&req.workspace);
        if cargo.source == ToolchainSource::Anvil {
            ToolEnv::for_layout(layout).apply(&mut cmd);
        }
        if offline {
            cmd.env("CARGO_NET_OFFLINE", "true");
        }
        apply_extra_env(&mut cmd, &req.env);
        cmd
    };
    let os_args: Vec<std::ffi::OsString> = args.iter().map(std::ffi::OsString::from).collect();
    let offline_reason = (cargo.source == ToolchainSource::Anvil)
        .then(|| cargo_offline_reason(layout, &os_args, |name| call_env_var(&req.env, name)))
        .flatten();
    let offline = offline_reason.is_some();
    if let Some(reason) = offline_reason {
        warnings.push(format!(
            "{}: ran cargo offline with Anvil's offline crates cache",
            reason.describe()
        ));
    }

    let label = match req.action.as_str() {
        "fmt_check" => "cargo fmt --check".to_string(),
        "clippy_fix" => "cargo clippy --fix".to_string(),
        _ => format!("cargo {}", args[0]),
    };
    let mut out = ctx
        .run(&mut make_cmd(offline), req.timeout, &label, None)
        .map_err(|e| format!("failed to run cargo: {e}"))?;
    // DNS worked but the download failed (proxy, captive portal...): retry offline once.
    let explicit_offline = os_args.iter().any(|a| a == "--offline" || a == "--frozen")
        || call_env_var(&req.env, "CARGO_NET_OFFLINE").is_some();
    let mut used_offline = offline;
    if !out.success() && !offline && !explicit_offline && !ctx.cancelled() && is_network_failure(&out.stderr) {
        warnings.push(
            "network error while updating crates.io: retried cargo offline with Anvil's offline crates cache".into(),
        );
        used_offline = true;
        out = ctx
            .run(&mut make_cmd(true), req.timeout, &format!("{label} (offline)"), None)
            .map_err(|e| format!("failed to run cargo: {e}"))?;
    }
    let mut lock_notes = Vec::new();
    if !out.success() && matches!(req.action.as_str(), "build" | "test" | "clean") {
        lock_notes = retry_or_diagnose_output_lock(
            &mut out,
            &[&req.workspace],
            None,
            &req.workspace,
            &mut warnings,
            ctx,
            || {
                ctx.run(
                    &mut make_cmd(used_offline),
                    req.timeout,
                    &format!("{label} (retry)"),
                    None,
                )
                .map_err(|e| format!("failed to run cargo: {e}"))
            },
        )?;
    }

    let (mut diagnostics, clean_stdout) = if json_diags {
        parse_cargo_json_diagnostics(&out.stdout)
    } else if req.action == "fmt_check" {
        (parse_rustfmt_check(&out.stdout), out.stdout.clone())
    } else {
        (Vec::new(), out.stdout.clone())
    };
    absolutize_diagnostics(&mut diagnostics, &[&req.workspace]);
    let built_exes = if out.success() && req.action == "build" && json_diags {
        let exes = cargo_built_executables(&out.stdout);
        warnings.extend(crt_mix_warnings(&exes));
        exes
    } else {
        Vec::new()
    };
    if !out.success() {
        let raw_link_text = format!("{}\n{}", out.stdout, out.stderr);
        attach_link_notes(
            layout,
            &mut diagnostics,
            &mut warnings,
            &lock_notes,
            &req.extra_args,
            &raw_link_text,
            &[&req.workspace],
        );
    }
    let mut tests = if req.action == "test" {
        parse_libtest(&clean_stdout, &out.stderr)
    } else {
        None
    };
    if let Some(t) = &mut tests {
        for f in &mut t.failures {
            if let Some(file) = &f.file {
                f.file = Some(absolutize(file, &[&req.workspace]));
            }
        }
    }

    warnings.extend(build_script_warnings(&out.stderr));
    if req.action == "test" && !out.success() && !out.timed_out() && !out.cancelled {
        warnings.extend(skipped_test_targets(&out.stdout, &out.stderr));
    }

    let mut parts = RunParts::new(label, "cargo", cargo.source, &req.workspace).captured(&out, req.timeout);
    parts.stdout = clean_stdout;
    parts.warnings = warnings;
    parts.command = full_command(&cargo.path, &args);
    parts.diagnostics = diagnostics;
    parts.tests = tests;
    parts.set_executables(built_exes);
    Ok(finish_report(ctx, parts))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cargo_workspace_is_validated_before_spawning_cargo() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("nao_existe");
        let err = check_cargo_workspace(&missing, &[]).unwrap_err();
        assert!(err.contains("does not exist") && err.contains("nao_existe"), "{err}");

        let no_manifest = tmp.path().join("empty");
        std::fs::create_dir_all(&no_manifest).unwrap();
        let err = check_cargo_workspace(&no_manifest, &[]).unwrap_err();
        assert!(err.contains("no Cargo.toml"), "{err}");
        // `--manifest-path` points cargo elsewhere, so the working directory needs no manifest.
        for args in [
            vec!["--manifest-path".to_string(), "x/Cargo.toml".into()],
            vec!["--manifest-path=x/Cargo.toml".into()],
        ] {
            assert!(check_cargo_workspace(&no_manifest, &args).is_ok());
        }

        // Cargo searches upward, so a crate subdirectory is a valid workspace.
        let krate = tmp.path().join("krate");
        std::fs::create_dir_all(krate.join("src")).unwrap();
        std::fs::write(krate.join("Cargo.toml"), "[package]\nname = \"krate\"\n").unwrap();
        assert!(check_cargo_workspace(&krate, &[]).is_ok());
        assert!(check_cargo_workspace(&krate.join("src"), &[]).is_ok());
    }
}
