//! Linker failure help: retries when the output file is locked by a running process and attaches
//! notes about bad link inputs (wrong architecture, missing import libraries).

use std::path::{Path, PathBuf};
use std::time::Duration;

use anvil_core::InstallLayout;
use anvil_env::process::Captured;

use crate::diag::{is_output_locked_message, CompilerDiagnostic};
use crate::filelock;
use crate::pe::inspect_link_input;

use super::CallContext;

/// When a build or `cargo clean` fails on a locked output (`Permission denied` / `Access is denied`),
/// ask Windows Restart Manager who holds the file:
/// - If a user process holds it, return clear holder notes immediately (no retry).
/// - If no user process holds it (typical transient Windows Defender lock), sleep briefly and
///   retry once; if it still fails, add a Defender exclusion hint.
pub(super) fn retry_or_diagnose_output_lock<F>(
    out: &mut Captured,
    bases: &[&Path],
    known_output: Option<&Path>,
    defender_dir: &Path,
    warnings: &mut Vec<String>,
    ctx: &CallContext,
    mut retry: F,
) -> Result<Vec<String>, String>
where
    F: FnMut() -> Result<Captured, String>,
{
    if ctx.cancelled() || out.timed_out() {
        return Ok(Vec::new());
    }
    let combined = format!("{}\n{}", out.stdout, out.stderr);
    if !is_output_locked_message(&combined.to_ascii_lowercase()) {
        return Ok(Vec::new());
    }
    let mut locked = filelock::extract_locked_paths(&combined, bases);
    if let Some(p) = known_output.filter(|p| p.is_file()) {
        if !locked.iter().any(|x| x == p) {
            locked.push(p.to_path_buf());
        }
    }
    let mut holder_notes = Vec::new();
    for p in &locked {
        let holders = filelock::locking_processes(p);
        if !holders.is_empty() {
            holder_notes.push(filelock::describe_holders(p, &holders));
        }
    }
    if !holder_notes.is_empty() {
        return Ok(holder_notes);
    }

    // No user-mode process reported: likely a transient Windows Defender / indexer handle.
    std::thread::sleep(Duration::from_millis(250));
    if ctx.cancelled() {
        return Ok(Vec::new());
    }
    let second = retry()?;
    let elapsed = out.elapsed + second.elapsed;
    *out = second;
    out.elapsed = elapsed;
    if out.success() {
        warnings.push("retried after transient output file lock (possibly Windows Defender)".into());
    } else {
        warnings.push(anvil_env::wincheck::defender_exclusion_hint(defender_dir));
    }
    Ok(Vec::new())
}

/// Inspect `.lib`/`.a`/`.obj`/`.o` inputs mentioned in `extra_args` or linker output after a failed
/// link, and attach any COFF/archive compatibility notes + Restart Manager lock notes.
pub(super) fn attach_link_notes(
    layout: &InstallLayout,
    diagnostics: &mut [CompilerDiagnostic],
    warnings: &mut Vec<String>,
    lock_notes: &[String],
    extra_args: &[String],
    raw_output: &str,
    bases: &[&Path],
) {
    let mut notes: Vec<String> = lock_notes.to_vec();

    let has_linker_err = diagnostics.iter().any(|d| {
        d.code.as_deref() == Some("linker")
            || (d.level == "error" && d.message.starts_with("linking with ") && d.message.contains(" failed"))
    });
    if has_linker_err {
        let tc_prefix = layout
            .toolchains_dir()
            .display()
            .to_string()
            .replace('/', "\\")
            .to_ascii_lowercase();
        for path in extract_link_input_paths(extra_args, raw_output, bases) {
            let key = path.display().to_string().replace('/', "\\").to_ascii_lowercase();
            if !tc_prefix.is_empty() && key.starts_with(&tc_prefix) {
                continue;
            }
            if let Some(info) = inspect_link_input(&path) {
                for note in info.compatibility_notes(&path) {
                    if !notes.contains(&note) {
                        notes.push(note);
                    }
                }
            }
        }
    }

    if notes.is_empty() {
        return;
    }
    if let Some(diag) = diagnostics.iter_mut().find(|d| {
        d.code.as_deref() == Some("linker")
            || (d.level == "error" && d.message.starts_with("linking with ") && d.message.contains(" failed"))
    }) {
        for n in &notes {
            diag.push_note(format!("hint: {n}"));
        }
    }
    for n in notes {
        if !warnings.contains(&n) {
            warnings.push(n);
        }
    }
}

/// Extract existing `.lib`, `.a`, `.obj`, `.o` file paths from build arguments and linker output.
fn extract_link_input_paths(extra_args: &[String], raw_output: &str, bases: &[&Path]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut consider = |raw: &str| {
        let trimmed =
            raw.trim_matches(|c: char| matches!(c, '\'' | '"' | '`' | ',' | ';' | ':' | '(' | ')' | '[' | ']'));
        // Handle `vendor.lib(member.obj)` or `foo.o:(main)`.
        let candidate = trimmed.split('(').next().unwrap_or(trimmed).trim_end_matches(':');
        let lower = candidate.to_ascii_lowercase();
        if !(lower.ends_with(".lib") || lower.ends_with(".a") || lower.ends_with(".obj") || lower.ends_with(".o")) {
            return;
        }
        let p = Path::new(candidate);
        let resolved = if p.is_absolute() {
            p.is_file().then(|| p.to_path_buf())
        } else {
            bases.iter().map(|b| b.join(p)).find(|c| c.is_file())
        };
        if let Some(path) = resolved {
            if !found.contains(&path) && found.len() < 16 {
                found.push(path);
            }
        }
    };

    for arg in extra_args {
        if let Some(wl) = arg.strip_prefix("-Wl,") {
            for part in wl.split(',') {
                consider(part);
            }
        } else {
            consider(arg);
        }
    }
    for token in raw_output.split_whitespace() {
        consider(token);
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_link_input_paths_from_args_and_linker_output() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("vendor.lib");
        let obj = tmp.path().join("helper.obj");
        std::fs::write(&lib, b"x").unwrap();
        std::fs::write(&obj, b"x").unwrap();

        let output = format!(
            "ld.lld: error: undefined symbol: __security_cookie\n>>> referenced by {}(a.obj)\n",
            lib.display()
        );
        let found = extract_link_input_paths(&["helper.obj".into()], &output, &[tmp.path()]);
        assert_eq!(found, vec![obj, lib]);
    }
}
