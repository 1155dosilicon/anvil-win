//! Identify Windows processes holding a lock on a build output (`.exe`/`.dll`)
//! via the Restart Manager API (`rstrtmgr.dll`), so linker `Permission denied`
//! errors tell the agent exactly which process to close (or distinguish transient
//! Windows Defender locks).

use std::path::{Path, PathBuf};

/// A running process reported by Windows Restart Manager as holding a handle to a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockingProcess {
    pub pid: u32,
    pub name: String,
}

/// Query Windows Restart Manager for processes locking `path`.
/// Returns an empty list if the file is not locked by a user-mode process or if the query fails.
pub fn locking_processes(path: &Path) -> Vec<LockingProcess> {
    use windows_sys::Win32::Foundation::{ERROR_MORE_DATA, ERROR_SUCCESS};
    use windows_sys::Win32::System::RestartManager::{
        RmEndSession, RmGetList, RmRegisterResources, RmStartSession, CCH_RM_SESSION_KEY, RM_PROCESS_INFO,
    };

    if !path.is_file() {
        return Vec::new();
    }

    struct Session(u32);
    impl Drop for Session {
        fn drop(&mut self) {
            // SAFETY: valid handle created by `RmStartSession`.
            unsafe {
                RmEndSession(self.0);
            }
        }
    }

    let mut handle: u32 = 0;
    let mut key = [0u16; (CCH_RM_SESSION_KEY as usize) + 1];
    // SAFETY: `handle` and `key` are valid mutable buffers of the required length.
    let rc = unsafe { RmStartSession(&mut handle, 0, key.as_mut_ptr()) };
    if rc != ERROR_SUCCESS {
        return Vec::new();
    }
    let session = Session(handle);

    let raw = path.display().to_string();
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    let wide_path: Vec<u16> = stripped.encode_utf16().chain([0]).collect();
    let files = [wide_path.as_ptr()];
    // SAFETY: `files` holds 1 valid NUL-terminated UTF-16 path pointer for the duration of the call.
    let rc = unsafe { RmRegisterResources(session.0, 1, files.as_ptr(), 0, std::ptr::null(), 0, std::ptr::null()) };
    if rc != ERROR_SUCCESS {
        return Vec::new();
    }

    let mut needed: u32 = 0;
    let mut count: u32 = 0;
    let mut reboot_reasons: u32 = 0;
    let mut infos: Vec<RM_PROCESS_INFO> = Vec::new();

    for _ in 0..3 {
        let ptr = if count == 0 {
            std::ptr::null_mut()
        } else {
            infos.as_mut_ptr()
        };
        // SAFETY: `infos` has length >= `count`, and all out pointers are valid.
        let rc = unsafe { RmGetList(session.0, &mut needed, &mut count, ptr, &mut reboot_reasons) };
        if rc == ERROR_SUCCESS {
            infos.truncate(count as usize);
            break;
        }
        if rc == ERROR_MORE_DATA && needed > 0 {
            let alloc = (needed as usize).min(256);
            // SAFETY: `RM_PROCESS_INFO` is a plain C POD struct where all-zero is valid.
            infos = vec![unsafe { std::mem::zeroed() }; alloc];
            count = alloc as u32;
            continue;
        }
        return Vec::new();
    }

    let mut out = Vec::new();
    for info in infos {
        let pid = info.Process.dwProcessId;
        if pid == 0 || out.iter().any(|p: &LockingProcess| p.pid == pid) {
            continue;
        }
        let end = info
            .strAppName
            .iter()
            .position(|&u| u == 0)
            .unwrap_or(info.strAppName.len());
        let name = String::from_utf16_lossy(&info.strAppName[..end]).trim().to_string();
        let name = if name.is_empty() { format!("PID {pid}") } else { name };
        out.push(LockingProcess { pid, name });
    }
    out
}

/// Format a human/agent-readable description of the processes holding `path`.
pub fn describe_holders(path: &Path, holders: &[LockingProcess]) -> String {
    let who: Vec<String> = holders
        .iter()
        .take(5)
        .map(|p| format!("{} (PID {})", p.name, p.pid))
        .collect();
    let more = if holders.len() > 5 {
        format!(" (+{} more)", holders.len() - 5)
    } else {
        String::new()
    };
    format!(
        "output file {} is locked by {}{more}; terminate it before rebuilding",
        path.display(),
        who.join(", ")
    )
}

/// Extract existing file paths mentioned in linker/compiler output-lock error lines.
pub fn extract_locked_paths(text: &str, bases: &[&Path]) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for line in text.lines() {
        let lower = line.to_ascii_lowercase();
        let candidate = extract_after(&lower, line, "failed to open ")
            .or_else(|| extract_after(&lower, line, "cannot open output file "))
            .or_else(|| extract_after(&lower, line, "cannot open file "))
            .or_else(|| extract_after(&lower, line, "could not write output to "))
            // lld 22+
            .or_else(|| extract_after(&lower, line, "failed to write output "))
            // `cargo clean`
            .or_else(|| extract_after(&lower, line, "failed to remove file "));
        let Some(raw) = candidate else {
            continue;
        };
        // Strip trailing `: permission denied` / `: Access is denied` (keep drive letter `C:\`).
        let cleaned = strip_error_suffix(raw).trim_matches(|c: char| matches!(c, '\'' | '"' | '`' | ' ' | '\r' | '\t'));
        if cleaned.is_empty() {
            continue;
        }
        if let Some(resolved) = resolve_existing(cleaned, bases) {
            if !paths.contains(&resolved) {
                paths.push(resolved);
            }
        }
    }
    paths
}

fn extract_after<'a>(lower: &str, orig: &'a str, needle: &str) -> Option<&'a str> {
    let idx = lower.find(needle)?;
    orig.get(idx + needle.len()..)
}

/// Strip `: <error reason>` from the end of a path without splitting `C:\...`.
fn strip_error_suffix(raw: &str) -> &str {
    // Search for `": "` after the first 2 bytes (past `C:`), aligned to a UTF-8 char boundary.
    let mut start = raw.len().min(2);
    while start < raw.len() && !raw.is_char_boundary(start) {
        start += 1;
    }
    if let Some(rel) = raw[start..].find(": ") {
        &raw[..start + rel]
    } else {
        raw
    }
}

fn resolve_existing(raw: &str, bases: &[&Path]) -> Option<PathBuf> {
    let p = Path::new(raw);
    if p.is_absolute() {
        return p.is_file().then(|| p.to_path_buf());
    }
    for base in bases {
        let cand = base.join(p);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_locked_paths_from_lld_gnu_msvc_and_rustc_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = tmp.path().join("app.exe");
        std::fs::write(&exe, b"MZ").unwrap();

        let sample = format!(
            "ld.lld: error: failed to open {}: permission denied\n\
             ld: cannot open output file app.exe: Permission denied\n\
             LINK : fatal error LNK1104: cannot open file '{}'\n",
            exe.display(),
            exe.display()
        );
        let found = extract_locked_paths(&sample, &[tmp.path()]);
        assert_eq!(found, vec![exe.clone()]);

        let clean = format!(
            "error: failed to remove file `{}`\n\nCaused by:\n  Acesso negado. (os error 5)\n",
            found[0].display()
        );
        assert!(crate::diag::is_output_locked_message(&clean.to_ascii_lowercase()));
        assert_eq!(extract_locked_paths(&clean, &[]), found);

        // Non-ASCII paths whose byte 2 falls mid-character must not panic.
        let utf8_exe = tmp.path().join("é.exe");
        std::fs::write(&utf8_exe, b"MZ").unwrap();
        let utf8_sample = "ld.lld: error: failed to open 'é.exe': permission denied\n\
                           ld.lld: error: failed to open 日本語.exe: Access is denied\n";
        let utf8_found = extract_locked_paths(utf8_sample, &[tmp.path()]);
        assert_eq!(utf8_found, vec![utf8_exe]);
    }

    #[test]
    fn restart_manager_identifies_a_process_locking_an_executable() {
        // Our own running test binary is mapped by Windows and reliably reported by Restart Manager.
        let me = std::env::current_exe().unwrap();
        let holders = locking_processes(&me);
        let my_pid = std::process::id();
        assert!(
            holders.iter().any(|p| p.pid == my_pid),
            "expected current PID {my_pid} in {holders:?}"
        );
        let desc = describe_holders(&me, &holders);
        assert!(desc.contains(&format!("PID {my_pid}")), "{desc}");
    }

    #[test]
    fn unlocked_temp_file_has_no_holders() {
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("free.exe");
        std::fs::write(&f, b"hi").unwrap();
        assert!(locking_processes(&f).is_empty());
    }
}
