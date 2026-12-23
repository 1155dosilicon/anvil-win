//! Post-build checks on produced executables: which `.exe` files were built, whether they run
//! outside Anvil (DLL dependencies) and whether they mix C runtimes.

use std::path::{Path, PathBuf};

use anvil_core::InstallLayout;

use crate::pe::{detect_crt_mix, dll_search_dirs, missing_dlls};

use super::program::anvil_dll_dir;

/// Warning for built executables that would not start on a clean `PATH` (sanitizer
/// runtimes, `libc++.dll`, shared libraries outside the build directory...).
pub(super) fn standalone_warning(layout: &InstallLayout, exes: &[PathBuf]) -> Option<String> {
    let mut missing: Vec<String> = Vec::new();
    let mut needy: Vec<String> = Vec::new();
    for exe in exes {
        let dir = exe.parent().unwrap_or(Path::new("."));
        let m = missing_dlls(exe, &dll_search_dirs(exe, dir, None));
        if m.is_empty() {
            continue;
        }
        needy.push(
            exe.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
        );
        for name in m {
            if !missing.iter().any(|x| x.eq_ignore_ascii_case(&name)) {
                missing.push(name);
            }
        }
    }
    if missing.is_empty() {
        return None;
    }
    let how = if missing.iter().all(|m| anvil_dll_dir(layout, m).is_some()) {
        "Anvil's toolchain has them: run it with run_program anvil_env: true (debug_run already does); to run it on another PC copy the DLLs next to the .exe or link statically"
    } else {
        "put the DLLs next to the .exe or on PATH, or link statically"
    };
    Some(format!(
        "not standalone: {} {} {} at run time ({how})",
        needy.join(", "),
        if needy.len() == 1 { "needs" } else { "need" },
        missing.join(", ")
    ))
}

/// Executables in a CMake build tree (CMake's own probe binaries excluded).
pub(super) fn built_executables(build_dir: &Path) -> Vec<PathBuf> {
    const MAX_EXES: usize = 32;
    let mut found = Vec::new();
    let mut stack = vec![(build_dir.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_dir() {
                let name = entry.file_name();
                if depth < 4 && name != "CMakeFiles" && name != ".git" && name != "target" && name != "node_modules" {
                    stack.push((path, depth + 1));
                }
            } else if path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case(std::env::consts::EXE_EXTENSION))
                && found.len() < MAX_EXES
            {
                found.push(path);
            }
        }
    }
    // Ninja never deletes the output of a target that was removed or renamed.
    let current = ninja_executables(build_dir);
    if !current.is_empty() {
        found.retain(|exe| current.contains(&path_key(exe)));
    }
    found.sort();
    found
}

fn path_key(path: &Path) -> String {
    path.display().to_string().replace('/', "\\").to_ascii_lowercase()
}

/// Executables that `build.ninja` links (empty when it links none itself, e.g. a superbuild).
fn ninja_executables(build_dir: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(build_dir.join("build.ninja")) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|l| {
            let (outputs, rule) = l.strip_prefix("build ")?.split_once(": ")?;
            // `build app.exe | app.lib: CXX_EXECUTABLE_LINKER__app_Debug ...`
            let exe = outputs.split(" | ").next()?.trim();
            rule.contains("_EXECUTABLE_LINKER__")
                .then(|| path_key(&build_dir.join(exe.replace("$ ", " ").replace("$:", ":"))))
        })
        .collect()
}

/// Format a warning when a binary (or a non-system DLL it loads) mixes `msvcrt.dll` and UCRT.
pub(super) fn format_crt_mix_warning(exe: &Path, mix: &crate::pe::CrtMix) -> String {
    let name = exe
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| exe.display().to_string());
    format!(
        "CRT mismatch: {name} loads both msvcrt.dll ({}) and UCRT ({}); mixing C runtimes causes heap corruption and broken stdio/stat",
        mix.msvcrt_users.join(", "),
        mix.ucrt_users.join(", ")
    )
}

/// Check built executables for mixed `msvcrt.dll` + UCRT dependencies.
pub(super) fn crt_mix_warnings(exes: &[PathBuf]) -> Vec<String> {
    let mut warnings = Vec::new();
    for exe in exes {
        let dir = exe.parent().unwrap_or(Path::new("."));
        if let Some(mix) = detect_crt_mix(exe, &dll_search_dirs(exe, dir, None)) {
            warnings.push(format_crt_mix_warning(exe, &mix));
        }
    }
    warnings
}

/// Extract built executable paths from Cargo `--message-format=json` lines.
pub(super) fn cargo_built_executables(stdout: &str) -> Vec<PathBuf> {
    let mut exes = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        if val.get("reason").and_then(serde_json::Value::as_str) != Some("compiler-artifact") {
            continue;
        }
        if let Some(exe) = val.get("executable").and_then(serde_json::Value::as_str) {
            let p = PathBuf::from(exe);
            if p.is_file() && !exes.contains(&p) {
                exes.push(p);
            }
        }
    }
    exes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standalone_check_lists_built_exes_and_passes_system_only_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = InstallLayout::new(tmp.path().join("anvil"));
        let build = tmp.path().join("build");
        std::fs::create_dir_all(build.join("CMakeFiles").join("probe")).unwrap();
        std::fs::create_dir_all(build.join("tests")).unwrap();
        let sys = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap()
            .join("System32")
            .join("cmd.exe");
        std::fs::copy(&sys, build.join("app.exe")).unwrap();
        std::fs::copy(&sys, build.join("tests").join("t.exe")).unwrap();
        std::fs::copy(&sys, build.join("CMakeFiles").join("probe").join("id.exe")).unwrap();
        let exes = built_executables(&build);
        assert_eq!(exes, vec![build.join("app.exe"), build.join("tests").join("t.exe")]);
        assert_eq!(
            standalone_warning(&layout, &exes),
            None,
            "cmd.exe only needs system DLLs"
        );
    }

    #[test]
    fn cargo_built_executables_extracts_existing_artifact_exes() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = tmp.path().join("demo.exe");
        std::fs::write(&exe, b"MZ").unwrap();
        let json_line = serde_json::json!({
            "reason": "compiler-artifact",
            "executable": exe.display().to_string(),
        })
        .to_string();
        let raw = format!("{json_line}\n{{\"reason\":\"build-finished\",\"success\":true}}\n");
        assert_eq!(cargo_built_executables(&raw), vec![exe]);
    }
}
