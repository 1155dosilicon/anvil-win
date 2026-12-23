//! Structured toolchain runners for Cargo (Rust), Clang/CMake/Ninja/CTest/Make/NASM (C/C++),
//! plain program runs and LLDB batch debugging.
//!
//! This file holds what every runner shares: [`CallContext`] (cancellation, progress, verbosity)
//! and tool resolution ([`resolve_tool`]). Each runner lives in its own submodule; the shared
//! report shape is in `report.rs`.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anvil_core::InstallLayout;
use anvil_env::process::{run_captured, Captured, RunOptions};
use anvil_env::tools::{find_real_tool, managed_tool};
use serde::Serialize;

mod artifacts;
mod cached_crates;
mod cargo;
mod cc_build;
mod cc_files;
mod cmake;
mod ctest;
mod debug;
mod link;
mod lint;
mod make;
mod program;
mod report;

pub use cached_crates::{list_cached_crates, CachedCrate, CachedCratesReport};
pub use cargo::{run_cargo, CargoRequest};
pub use cc_build::{configured_build_type, run_cc_build, CcBuildRequest, DEFAULT_CC_FLAGS};
pub use ctest::{run_cc_test, CcTestRequest};
pub use debug::{run_debug, DebugReport, DebugRequest};
pub use lint::{run_cc_lint_format, CcLintFormatRequest};
pub use program::{resolve_program, run_program, ProgramRequest};
pub use report::ToolchainRunReport;

/// Progress sink: receives short human-readable status lines while a tool runs.
pub type ProgressFn = dyn Fn(&str) + Send + Sync;

/// Per-call options shared by every runner: cancellation, progress and verbosity.
#[derive(Clone, Default)]
pub struct CallContext {
    /// Set to `true` to kill the running child process tree.
    pub cancel: Arc<AtomicBool>,
    pub progress: Option<Arc<ProgressFn>>,
    /// Keep full raw stdout/stderr (otherwise only what adds information).
    pub verbose: bool,
}

impl CallContext {
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    pub fn report_progress(&self, message: &str) {
        if let Some(p) = &self.progress {
            p(message);
        }
    }

    fn run(&self, cmd: &mut Command, timeout: Duration, stage: &str, stdin: Option<&[u8]>) -> io::Result<Captured> {
        self.report_progress(stage);
        let progress = self.progress.clone();
        let stage_owned = stage.to_string();
        let tick = move |elapsed: Duration, line: &str| {
            if let Some(p) = &progress {
                let secs = elapsed.as_secs();
                let msg = if line.is_empty() {
                    format!("{stage_owned} ({secs}s)")
                } else {
                    format!("{stage_owned} ({secs}s): {}", clip_line(line, 160))
                };
                p(&msg);
            }
        };
        let mut opts = RunOptions::new(timeout);
        opts.cancel = Some(&self.cancel);
        opts.stdin = stdin;
        if self.progress.is_some() {
            opts.on_tick = Some(&tick);
        }
        run_captured(cmd, &opts)
    }
}

fn clip_line(line: &str, max: usize) -> String {
    if line.chars().count() <= max {
        return line.to_string();
    }
    let s: String = line.chars().take(max).collect();
    format!("{s}…")
}

/// Where the executed toolchain binary was resolved from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolchainSource {
    Anvil,
    Path,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTool {
    pub path: PathBuf,
    pub source: ToolchainSource,
}

fn apply_extra_env(cmd: &mut Command, env: &BTreeMap<String, String>) {
    for (k, v) in env {
        cmd.env(k, v);
    }
}

/// Value `name` has for a child started with the call's `env` on top of this process's
/// environment (Windows variable names are case-insensitive).
fn call_env_var(env: &BTreeMap<String, String>, name: &str) -> Option<OsString> {
    env.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| OsString::from(v))
        .or_else(|| std::env::var_os(name))
}

/// Resolve an Anvil-managed tool binary, falling back to `PATH` so MCP works in hybrid environments too.
pub fn resolve_tool(layout: &InstallLayout, name: &str) -> Option<ResolvedTool> {
    if let Some(tool) = managed_tool(name) {
        if let Some(path) = find_real_tool(layout, tool) {
            return Some(ResolvedTool {
                path,
                source: ToolchainSource::Anvil,
            });
        }
    }
    let exe_name = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(&exe_name);
        if candidate.is_file() {
            return Some(ResolvedTool {
                path: candidate,
                source: ToolchainSource::Path,
            });
        }
    }
    None
}

fn path_fallback_warning(layout: &InstallLayout, tool_name: &str, resolved: &ResolvedTool) -> Option<String> {
    (resolved.source == ToolchainSource::Path).then(|| {
        format!(
            "{tool_name} not found in Anvil toolchains at {}; falling back to PATH ({})",
            layout.root().display(),
            resolved.path.display()
        )
    })
}

fn require_tool(layout: &InstallLayout, name: &str) -> Result<ResolvedTool, String> {
    resolve_tool(layout, name)
        .ok_or_else(|| format!("{name} not found in Anvil toolchains or PATH (run `anvil install`)"))
}

fn full_command(program: &Path, args: &[String]) -> Vec<String> {
    let mut full = vec![program.display().to_string()];
    full.extend(args.iter().cloned());
    full
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_tool_distinguishes_anvil_and_path_sources() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = InstallLayout::new(tmp.path());

        // Empty layout falls back to PATH (cargo is on PATH during `cargo test`).
        let from_path = resolve_tool(&layout, "cargo").expect("cargo available on PATH");
        assert_eq!(from_path.source, ToolchainSource::Path);
        assert!(path_fallback_warning(&layout, "cargo", &from_path).is_some());

        // Once present in Anvil's toolchains/rust/bin, source is Anvil with no warning.
        let anvil_cargo = layout
            .toolchain_dir("rust")
            .join("bin")
            .join(format!("cargo{}", std::env::consts::EXE_SUFFIX));
        std::fs::create_dir_all(anvil_cargo.parent().unwrap()).unwrap();
        std::fs::write(&anvil_cargo, b"stub").unwrap();
        let from_anvil = resolve_tool(&layout, "cargo").unwrap();
        assert_eq!(from_anvil.source, ToolchainSource::Anvil);
        assert_eq!(from_anvil.path, anvil_cargo);
        assert!(path_fallback_warning(&layout, "cargo", &from_anvil).is_none());
    }
}
