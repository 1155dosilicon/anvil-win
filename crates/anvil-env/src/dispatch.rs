//! Multicall dispatch: when `anvil.exe` is invoked under a tool name
//! (`clang`, `cargo`, `cmake`, ...) it locates the real binary inside
//! `ANVIL_HOME\toolchains\*\bin` and runs it in a self-contained environment.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;

use anvil_core::{InstallLayout, ANVIL_HOME_ENV};

use crate::error::{EnvError, Result};
use crate::tools::{
    find_real_tool, managed_tool, real_tool_candidates, same_file, tool_from_argv0, toolchain_bin_dirs, ManagedTool,
};

/// Entry point used by `main` **before** argument parsing.
///
/// Returns `None` when the process was invoked as `anvil.exe` (normal CLI), or
/// `Some(result)` with the exit code of the real tool otherwise.
pub fn dispatch_multicall() -> Option<Result<i32>> {
    let mut args = std::env::args_os();
    let argv0 = args.next()?;
    let tool = invoked_tool(&argv0)?;
    Some(run_tool(tool, args.collect()))
}

/// Determine which managed tool the process was started as.
///
/// On Windows shims are hard links/copies, so the executable's own file name
/// is authoritative (`argv[0]` is whatever the parent process chose to pass).
fn invoked_tool(argv0: &OsStr) -> Option<&'static ManagedTool> {
    if let Some(name) = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(OsStr::to_os_string))
    {
        return tool_from_argv0(&name);
    }
    tool_from_argv0(argv0)
}

/// `ANVIL_HOME` for a running shim: the `ANVIL_HOME` variable if set (made absolute, since
/// it is passed on to tools that change directory), otherwise `current_exe()/../..`
/// (`ANVIL_HOME/bin/<tool>` → `ANVIL_HOME`).
pub fn resolve_home_from_exe(env_home: Option<OsString>, current_exe: &Path) -> Result<PathBuf> {
    if let Some(home) = env_home.filter(|h| !h.is_empty()) {
        let home = PathBuf::from(home);
        if home.is_absolute() {
            return Ok(home);
        }
        return Ok(std::path::absolute(&home).unwrap_or(home));
    }
    current_exe
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .ok_or_else(|| EnvError::Environment(format!("ANVIL_HOME from executable path '{}'", current_exe.display())))
}

fn run_tool(tool: &'static ManagedTool, mut args: Vec<OsString>) -> Result<i32> {
    let exe = std::env::current_exe().map_err(|e| EnvError::Environment(format!("current executable: {e}")))?;
    let home = resolve_home_from_exe(std::env::var_os(ANVIL_HOME_ENV), &exe)?;
    let layout = InstallLayout::new(home);
    match crate::rustup::route(&layout, tool.name, &args) {
        crate::rustup::Route::Anvil => {}
        crate::rustup::Route::AnvilNote(note) => eprintln!("anvil: {note}"),
        crate::rustup::Route::AnvilStripped(note) => {
            eprintln!("anvil: {note}");
            args.remove(0);
        }
        crate::rustup::Route::Rustup { cmd, note } => {
            if let Some(note) = note {
                eprintln!("anvil: {note}");
            }
            return exec(*cmd);
        }
        crate::rustup::Route::Refuse(msg) => {
            eprintln!("anvil: {msg}");
            return Ok(1);
        }
    }
    let cmd = prepare_command(&layout, tool, &args, Some(&exe))?;
    exec(cmd)
}

/// Build the command for `tool` (real binary + args + isolated environment).
pub fn prepare_command(
    layout: &InstallLayout,
    tool: &ManagedTool,
    args: &[OsString],
    current_exe: Option<&Path>,
) -> Result<Command> {
    let real = find_real_tool(layout, tool).ok_or_else(|| EnvError::ToolNotFound {
        tool: tool.name.to_string(),
        home: layout.root().to_path_buf(),
        searched: real_tool_candidates(layout, tool),
    })?;
    if current_exe.is_some_and(|exe| same_file(exe, &real)) {
        return Err(EnvError::ShimRecursion { path: real });
    }
    let mut cmd = Command::new(&real);
    if tool.name == "dlltool" {
        cmd.args(dlltool_args(layout, args));
    } else {
        cmd.args(args);
    }
    if tool.name == "rustc" {
        cmd.args(rustc_dlltool_args(layout, args));
        cmd.args(rustc_crt_static_args(layout, args));
        cmd.args(rustc_gnu_self_contained_args(layout, args));
    }
    // Doctests are linked by rustdoc, which needs the same `windows-gnu` handling as rustc:
    // `CARGO_TARGET_*_RUSTFLAGS` do not reach them (rustdoc accepts `-C` and forwards it).
    let gnu_linker_tool = matches!(tool.name, "rustc" | "rustdoc");
    if tool.name == "rustdoc" {
        cmd.args(rustc_dlltool_args(layout, args));
        cmd.args(rustc_gnu_self_contained_args(layout, args));
    }
    if tool.name == "cargo" {
        if let Some(reason) = crate::net::cargo_offline_reason(layout, args, |v| std::env::var_os(v)) {
            eprintln!(
                "anvil: {}, running cargo offline (Anvil offline crates cache)",
                reason.describe()
            );
            cmd.env("CARGO_NET_OFFLINE", "true");
        }
    }
    let mut env = ToolEnv::for_layout(layout);
    // `llvm-mingw` ships a Clang wrapper named `x86_64-w64-mingw32-gcc.exe`
    // that uses compiler-rt instead of libgcc. If `rustc` sees it on PATH while compiling
    // for `x86_64-pc-windows-gnu`, it disables its own self-contained MinGW linker and
    // fails looking for `-lgcc_eh`. Removing `llvm/bin` from `rustc`'s PATH for that
    // target only lets `rustc` use its bundled self-contained linker; `gnullvm` (the
    // default target since 0.4) links with llvm-mingw's `clang` and keeps it.
    if gnu_linker_tool && has_windows_gnu_self_contained(layout) && compiles_for_gnu(layout, args) {
        env.strip_dir_from_path(&layout.toolchain_dir("llvm").join("bin"));
        // rustc only puts its *host*'s self-contained tools on the linker's PATH: with a
        // gnullvm host, `x86_64-w64-mingw32-gcc` (and the `ld` it runs) must be found here.
        env.prepend_dir_to_path(&gnu_self_contained_bin(layout));
    }
    env.apply(&mut cmd);
    Ok(cmd)
}

fn exec(mut cmd: Command) -> Result<i32> {
    use windows_sys::Win32::Foundation::BOOL;
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;

    // The child shares our console and receives Ctrl+C/Ctrl+Break itself; we
    // only have to survive long enough to forward its exit code. A handler
    // routine (unlike the NULL handler) is not inherited by the child.
    unsafe extern "system" fn ignore_ctrl(_event: u32) -> BOOL {
        1
    }
    // SAFETY: registering a valid `extern "system"` handler with no captured state.
    unsafe {
        SetConsoleCtrlHandler(Some(ignore_ctrl), 1);
    }

    // Joined before the spawn, so the child inherits the job (no window in which it runs
    // outside it).
    let job = ShimJob::enter();
    let program = PathBuf::from(cmd.get_program());
    let status = cmd.status().map_err(|source| EnvError::Spawn { program, source });
    if let Some(job) = job {
        job.release();
    }
    Ok(status?.code().unwrap_or(1))
}

/// A Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` holding the shim itself, and so
/// the real tool and everything it starts.
///
/// Callers often stop a build or a language server by terminating only their direct child
/// (`Child::kill`, Node's `child.kill()`, an IDE's stop button), which is the shim. The
/// kernel then closes the shim's job handle and kills the real tool with it, instead of
/// leaving an orphaned `cargo` holding the `target` lock. After a normal exit the limit is
/// lifted ([`ShimJob::release`]) so servers a tool starts on purpose (an `sccache` server,
/// for example) keep running.
///
/// The job allows breakaway, so `CREATE_BREAKAWAY_FROM_JOB` keeps working as it did
/// without it. Nested jobs need Windows 8; when the shim cannot join (a parent job that
/// forbids it), the tool runs without one.
struct ShimJob(windows_sys::Win32::Foundation::HANDLE);

impl ShimJob {
    fn set_limits(job: windows_sys::Win32::Foundation::HANDLE, flags: u32) -> bool {
        use windows_sys::Win32::System::JobObjects::{
            JobObjectExtendedLimitInformation, SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        };
        // SAFETY: an all-zero JOBOBJECT_EXTENDED_LIMIT_INFORMATION is valid (plain integers);
        // the pointer and size describe that local for the duration of the call.
        unsafe {
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = flags;
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&info).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            ) != 0
        }
    }

    fn enter() -> Option<Self> {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_BREAKAWAY_OK,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        // SAFETY: plain Win32 calls with valid arguments. The handle is owned by `ShimJob`;
        // on failure it is closed while no process is in the job yet.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return None;
            }
            let flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
            if !Self::set_limits(job, flags) || AssignProcessToJobObject(job, GetCurrentProcess()) == 0 {
                CloseHandle(job);
                return None;
            }
            Some(Self(job))
        }
    }

    /// Lift the kill-on-close limit and close the job: whatever the tool left running
    /// survives the shim's exit.
    fn release(self) {
        use windows_sys::Win32::System::JobObjects::JOB_OBJECT_LIMIT_BREAKAWAY_OK;
        if Self::set_limits(self.0, JOB_OBJECT_LIMIT_BREAKAWAY_OK) {
            // SAFETY: `self.0` is a job handle owned by `self`, closed exactly once.
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.0);
            }
        }
        // Otherwise the handle stays open until exit: closing it now would kill the shim
        // before it forwards the exit code.
    }
}

/// Environment injected into every tool launched through a shim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolEnv {
    pub vars: Vec<(String, OsString)>,
}

impl ToolEnv {
    /// Environment for the real tools of `layout`:
    ///
    /// * `PATH` = `toolchains\*\bin` + inherited `PATH`, `ANVIL_HOME`, `CARGO_HOME`;
    /// * `CC` / `CXX` when Clang is installed, `CMAKE_GENERATOR=Ninja`;
    /// * `RUSTC` = `bin\rustc.exe` shim when installed alongside self-contained MinGW
    ///   (so host `build.rs` / proc-macro builds under `--target x86_64-pc-windows-gnullvm`
    ///   strip `llvm\bin` automatically), falling back to `toolchains\rust\bin\rustc.exe`;
    /// * `RUSTDOC` = `bin\rustdoc.exe` shim under the same condition (doctests for
    ///   `--target x86_64-pc-windows-gnu` get the same linker handling as `rustc`);
    /// * `RUST_SRC_PATH` = `toolchains\rust\lib\rustlib\src\rust\library` (lets
    ///   `rust-analyzer` resolve `std`/`core` offline without `rustup`);
    /// * `CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS=-C link-self-contained=yes`
    ///   and `CARGO_TARGET_X86_64_PC_WINDOWS_GNULLVM_LINKER=toolchains\llvm\bin\clang.exe`;
    /// * [`GNULLVM_RUSTFLAGS_VAR`] = [`GNULLVM_RUSTFLAGS`] when the `gnullvm` rust-std
    ///   is installed and the user has not set it (standalone `.exe`, no `libunwind.dll`);
    /// * [`GNULLVM_CXXSTDLIB_VAR`] = [`GNULLVM_CXXSTDLIB`] (C++ compiled by the `cc`
    ///   crate links libc++ statically, no `libc++.dll`) unless `CXXSTDLIB` is set;
    /// * [`TOOL_ENV_MARKER`] = `1`, so nested shims know they run inside a build.
    pub fn for_layout(layout: &InstallLayout) -> Self {
        Self::with_base_path(layout, std::env::var_os("PATH"))
    }

    pub fn with_base_path(layout: &InstallLayout, base_path: Option<OsString>) -> Self {
        let mut vars = Vec::new();
        vars.push(("PATH".to_string(), prepend_path(&toolchain_bin_dirs(layout), base_path)));
        vars.push((ANVIL_HOME_ENV.to_string(), layout.root().as_os_str().to_os_string()));
        vars.push(("CARGO_HOME".to_string(), layout.cargo_home().into_os_string()));
        for (var, name) in [("CC", "clang"), ("CXX", "clang++")] {
            if let Some(path) = managed_tool(name).and_then(|t| find_real_tool(layout, t)) {
                vars.push((var.to_string(), path.into_os_string()));
            }
        }
        vars.push(("CMAKE_GENERATOR".to_string(), OsString::from("Ninja")));
        // CMake 4 rejects `cmake_minimum_required(VERSION <3.5)`, common in older
        // third-party projects; this keeps them configuring (a user value wins).
        if std::env::var_os(CMAKE_POLICY_MIN_VAR).is_none() {
            vars.push((CMAKE_POLICY_MIN_VAR.to_string(), OsString::from(CMAKE_POLICY_MIN)));
        }

        let rust = layout.toolchain_dir("rust");
        let rustc = rust.join("bin").join(exe_name("rustc"));
        let self_contained_gnu = has_windows_gnu_self_contained(layout);
        if rustc.is_file() {
            let rustc_shim = layout.shim_path("rustc");
            let selected = if self_contained_gnu && rustc_shim.is_file() {
                rustc_shim
            } else {
                rustc
            };
            vars.push(("RUSTC".to_string(), selected.into_os_string()));
        }
        // Same for rustdoc, which links doctests (see `prepare_command`).
        let rustdoc_shim = layout.shim_path("rustdoc");
        if self_contained_gnu && rust.join("bin").join(exe_name("rustdoc")).is_file() && rustdoc_shim.is_file() {
            vars.push(("RUSTDOC".to_string(), rustdoc_shim.into_os_string()));
        }
        let rust_src = rust
            .join("lib")
            .join("rustlib")
            .join("src")
            .join("rust")
            .join("library");
        if rust_src.is_dir() {
            vars.push(("RUST_SRC_PATH".to_string(), rust_src.into_os_string()));
        }

        // A value set by the user wins (`anvil` never overrides it).
        if has_gnullvm_std(layout) && std::env::var_os(GNULLVM_RUSTFLAGS_VAR).is_none() {
            vars.push((GNULLVM_RUSTFLAGS_VAR.to_string(), OsString::from(GNULLVM_RUSTFLAGS)));
        }
        let user_cxxstdlib = [
            "CXXSTDLIB",
            GNULLVM_CXXSTDLIB_VAR,
            "CXXSTDLIB_x86_64-pc-windows-gnullvm",
        ]
        .iter()
        .any(|v| std::env::var_os(v).is_some());
        if has_gnullvm_std(layout) && !user_cxxstdlib {
            vars.push((GNULLVM_CXXSTDLIB_VAR.to_string(), OsString::from(GNULLVM_CXXSTDLIB)));
        }
        vars.push((TOOL_ENV_MARKER.to_string(), OsString::from("1")));

        let clang = layout.toolchain_dir("llvm").join("bin").join(exe_name("clang"));
        if self_contained_gnu {
            vars.push((
                GNU_RUSTFLAGS_VAR.to_string(),
                merge_gnu_rustflags(std::env::var_os(GNU_RUSTFLAGS_VAR).as_deref()),
            ));
            if clang.is_file() {
                vars.push((
                    "CARGO_TARGET_X86_64_PC_WINDOWS_GNULLVM_LINKER".to_string(),
                    clang.into_os_string(),
                ));
            }
        } else if clang.is_file() {
            for var in WINDOWS_LINKER_VARS {
                vars.push((var.to_string(), clang.clone().into_os_string()));
            }
        }
        Self { vars }
    }

    pub fn get(&self, key: &str) -> Option<&OsStr> {
        self.vars.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_os_str())
    }

    pub fn apply(&self, cmd: &mut Command) {
        for (k, v) in &self.vars {
            cmd.env(k, v);
        }
    }

    /// Put `dir` first on the `PATH` entry in this environment.
    pub fn prepend_dir_to_path(&mut self, dir: &Path) {
        if let Some((_, val)) = self.vars.iter_mut().find(|(k, _)| k == "PATH") {
            let joined = prepend_path(&[dir.to_path_buf()], Some(val.clone()));
            *val = joined;
        }
    }

    /// Remove `dir` from the `PATH` entry in this environment (if present).
    pub fn strip_dir_from_path(&mut self, dir: &Path) {
        if let Some((_, val)) = self.vars.iter_mut().find(|(k, _)| k == "PATH") {
            let target = dir.to_string_lossy();
            let kept: Vec<PathBuf> = std::env::split_paths(val.as_os_str())
                .filter(|p| !crate::winpath::entries_equal(&p.to_string_lossy(), &target))
                .collect();
            if let Ok(joined) = std::env::join_paths(kept) {
                *val = joined;
            }
        }
    }
}

/// Whether `args` explicitly targets a `gnullvm` triple (`--target <triple>` or `--target=<triple>`).
pub fn is_gnullvm_target(args: &[OsString]) -> bool {
    explicit_target(args).is_some_and(|t| t.contains("gnullvm"))
}

/// The triple of the last `--target <triple>` / `--target=<triple>` in `args`.
pub fn explicit_target(args: &[OsString]) -> Option<String> {
    let mut found = None;
    let mut iter = args.iter();
    while let Some(a) = iter.next() {
        let s = a.to_string_lossy();
        if s == "--target" {
            found = iter.next().map(|t| t.to_string_lossy().into_owned());
        } else if let Some(t) = s.strip_prefix("--target=") {
            found = Some(t.to_string());
        }
    }
    found
}

/// Host triple of the isolated Rust toolchain: the one whose `lib/rustlib/<triple>/bin`
/// holds `rust-lld` (shipped by the `rustc` component only; `rust-std`/`rust-mingw` of
/// other targets never install it). Older installs without it but with the
/// self-contained MinGW of `windows-gnu` were `x86_64-pc-windows-gnu` hosts.
pub fn rust_host_triple(layout: &InstallLayout) -> Option<&'static str> {
    let rustlib = layout.toolchain_dir("rust").join("lib").join("rustlib");
    [GNULLVM_TRIPLE, GNU_TRIPLE]
        .into_iter()
        .find(|t| rustlib.join(t).join("bin").join(exe_name("rust-lld")).is_file())
        .or_else(|| has_windows_gnu_self_contained(layout).then_some(GNU_TRIPLE))
}

/// Target `rustc` builds for with `args`: the explicit `--target`, else the host.
fn effective_target(layout: &InstallLayout, args: &[OsString]) -> Option<String> {
    explicit_target(args).or_else(|| rust_host_triple(layout).map(str::to_string))
}

/// Whether `rustc args` compiles for a `*-windows-gnu` target (self-contained MinGW, msvcrt).
pub fn compiles_for_gnu(layout: &InstallLayout, args: &[OsString]) -> bool {
    effective_target(layout, args).is_some_and(|t| t.ends_with("-windows-gnu"))
}

/// Whether `rustc args` compiles for a `*-windows-gnullvm` target (llvm-mingw, UCRT).
pub fn compiles_for_gnullvm(layout: &InstallLayout, args: &[OsString]) -> bool {
    effective_target(layout, args).is_some_and(|t| t.ends_with("-windows-gnullvm"))
}

/// `rustc --version` style probes, whose output must stay byte-identical.
fn is_version_probe(args: &[OsString]) -> bool {
    args.is_empty()
        || args
            .iter()
            .all(|a| matches!(a.to_str(), Some("-V" | "-vV" | "--version" | "-v")))
}

/// `-C target-feature=+crt-static` for `rustc` builds for `gnullvm` that do not choose
/// `crt-static` themselves.
///
/// Cargo builds already get it from [`GNULLVM_RUSTFLAGS_VAR`]; a direct `rustc main.rs`
/// would otherwise link `libunwind.dll` dynamically and fail to start (0xC0000135)
/// outside Anvil's environment.
pub fn rustc_crt_static_args(layout: &InstallLayout, args: &[OsString]) -> Vec<OsString> {
    let is_crt_static_opt = |s: &str| {
        s.strip_prefix("target-feature=")
            .is_some_and(|v| v.contains("crt-static"))
    };
    let user_choice = args
        .windows(2)
        .any(|w| w[0] == "-C" && is_crt_static_opt(&w[1].to_string_lossy()))
        || args
            .iter()
            .any(|a| a.to_string_lossy().strip_prefix("-C").is_some_and(is_crt_static_opt));
    if user_choice || is_version_probe(args) || !compiles_for_gnullvm(layout, args) || !has_gnullvm_std(layout) {
        return Vec::new();
    }
    vec![OsString::from("-C"), OsString::from("target-feature=+crt-static")]
}

/// `-C link-self-contained=yes` for `rustc` builds for `windows-gnu` that do not choose
/// `link-self-contained` themselves.
///
/// Cargo builds already get it from [`GNU_RUSTFLAGS_VAR`], except when `RUSTFLAGS` is set
/// (Cargo then ignores per-target `RUSTFLAGS`). Direct `rustc --target x86_64-pc-windows-gnu`
/// calls also need it because [`prepare_command`] puts [`gnu_self_contained_bin`] on `PATH`,
/// which makes `rustc` detect `x86_64-w64-mingw32-gcc` and disable self-contained linking,
/// failing to locate `crt2.o` and `-lmsvcrt`.
pub fn rustc_gnu_self_contained_args(layout: &InstallLayout, args: &[OsString]) -> Vec<OsString> {
    let user_choice = args
        .windows(2)
        .any(|w| w[0] == "-C" && w[1].to_string_lossy().starts_with("link-self-contained"))
        || args
            .iter()
            .any(|a| a.to_string_lossy().starts_with("-Clink-self-contained"));
    if user_choice
        || is_version_probe(args)
        || !compiles_for_gnu(layout, args)
        || !has_windows_gnu_self_contained(layout)
    {
        return Vec::new();
    }
    vec![OsString::from("-C"), OsString::from("link-self-contained=yes")]
}

/// Preserve user-supplied `CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS` while
/// ensuring `-C link-self-contained=yes` is present unless the caller explicitly
/// set `link-self-contained`.
pub fn merge_gnu_rustflags(existing: Option<&OsStr>) -> OsString {
    match existing.filter(|v| !v.is_empty()) {
        None => OsString::from(GNU_RUSTFLAGS),
        Some(val) if val.to_string_lossy().contains("link-self-contained") => val.to_os_string(),
        Some(val) => {
            let mut out = OsString::from(GNU_RUSTFLAGS);
            out.push(" ");
            out.push(val);
            out
        }
    }
}

/// Arguments for the binutils `dlltool` (see [`crate::tools::binutils_dlltool`]):
/// it has no assembler of its own, so `-S` points it at llvm-mingw's, and the
/// assembler flags `rustc` passes (`-f --64`) become `-f -c` - that driver is
/// already x86_64, rejects `--64`, and would link without `-c`.
pub fn dlltool_args(layout: &InstallLayout, args: &[OsString]) -> Vec<OsString> {
    let asm = crate::tools::llvm_mingw_as(layout);
    let has_as = args.iter().any(|a| {
        let s = a.to_string_lossy();
        s == "-S" || s == "--as" || s.starts_with("--as=") || (s.starts_with("-S") && s.len() > 2)
    });
    // Respect a caller-chosen assembler (and leave flags untouched when llvm-mingw's
    // assembler is unavailable).
    if has_as || !asm.is_file() {
        return args.to_vec();
    }
    let rewrite_as_flags = |raw: &str| -> OsString {
        let kept = raw.split_whitespace().filter(|f| !matches!(*f, "--64" | "--32" | "-c"));
        OsString::from(std::iter::once("-c").chain(kept).collect::<Vec<_>>().join(" "))
    };
    let mut out = Vec::with_capacity(args.len() + 4);
    out.push(OsString::from("-S"));
    out.push(asm.into_os_string());
    let mut saw_flags = false;
    let mut iter = args.iter();
    while let Some(a) = iter.next() {
        if a == "-f" || a == "--as-flags" {
            saw_flags = true;
            let raw = iter
                .next()
                .map(|f| f.to_string_lossy().into_owned())
                .unwrap_or_default();
            out.push(OsString::from("-f"));
            out.push(rewrite_as_flags(&raw));
        } else if let Some(raw) = a.to_string_lossy().strip_prefix("--as-flags=") {
            saw_flags = true;
            out.push(OsString::from("-f"));
            out.push(rewrite_as_flags(raw));
        } else {
            out.push(a.clone());
        }
    }
    if !saw_flags {
        out.push(OsString::from("-f"));
        out.push(OsString::from("-c"));
    }
    out
}

/// `-C dlltool=<ANVIL_HOME\bin\dlltool.exe>` for `rustc` builds for `windows-gnu`
/// (unless the caller chose one).
///
/// `windows-gnu` crates using `raw-dylib` (e.g. `windows-sys` >= 0.60, pulled in by
/// most of the ecosystem) need `dlltool.exe` to create import libraries. `rustc` only
/// looks for it on `PATH`, where `llvm/bin` is deliberately absent (see
/// [`prepare_command`]); the `dlltool` shim runs the binutils `dlltool` with
/// llvm-mingw's assembler ([`dlltool_args`]).
pub fn rustc_dlltool_args(layout: &InstallLayout, args: &[OsString]) -> Vec<OsString> {
    let has_dlltool = args
        .windows(2)
        .any(|w| w[0] == "-C" && w[1].to_string_lossy().starts_with("dlltool="))
        || args.iter().any(|a| a.to_string_lossy().starts_with("-Cdlltool="));
    let dlltool = layout.shim_path("dlltool");
    // `rustc -` / `--print` / `-vV` queries accept codegen options too, but skip the bare
    // version probes so their output stays byte-identical.
    let probe = is_version_probe(args);
    let usable = dlltool.is_file() && crate::tools::binutils_dlltool(layout).is_file();
    if has_dlltool || probe || !compiles_for_gnu(layout, args) || !has_windows_gnu_self_contained(layout) || !usable {
        return Vec::new();
    }
    let mut flag = OsString::from("dlltool=");
    flag.push(dlltool.as_os_str());
    vec![OsString::from("-C"), flag]
}

/// `lib/rustlib/x86_64-pc-windows-gnu/bin/self-contained` (`rust-mingw`): the MinGW `gcc`
/// driver, `ld` and binutils `dlltool` that link the `windows-gnu` target.
pub fn gnu_self_contained_bin(layout: &InstallLayout) -> PathBuf {
    layout
        .toolchain_dir("rust")
        .join("lib")
        .join("rustlib")
        .join(GNU_TRIPLE)
        .join("bin")
        .join("self-contained")
}

/// Whether the isolated Rust toolchain ships `x86_64-pc-windows-gnu` self-contained MinGW libs.
pub fn has_windows_gnu_self_contained(layout: &InstallLayout) -> bool {
    layout
        .toolchain_dir("rust")
        .join("lib")
        .join("rustlib")
        .join("x86_64-pc-windows-gnu")
        .join("lib")
        .join("self-contained")
        .is_dir()
}

/// See [`ToolEnv::with_base_path`].
pub const CMAKE_POLICY_MIN_VAR: &str = "CMAKE_POLICY_VERSION_MINIMUM";
pub const CMAKE_POLICY_MIN: &str = "3.5";

/// Cargo flags for the default `x86_64-pc-windows-gnu` target: keep self-contained linking enabled.
pub const GNU_RUSTFLAGS_VAR: &str = "CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS";
pub const GNU_RUSTFLAGS: &str = "-C link-self-contained=yes";

/// Host and default Rust target since Anvil 0.4: linked by llvm-mingw's `clang` against
/// the same UCRT as the C/C++ toolchain.
pub const GNULLVM_TRIPLE: &str = "x86_64-pc-windows-gnullvm";

/// Legacy Rust target (host up to Anvil 0.3): self-contained MinGW linking `msvcrt.dll`.
/// Still installed for `--target x86_64-pc-windows-gnu`, but C compiled by Anvil's Clang
/// targets UCRT, so mixing the two needs care (see the `rust-systems` skill).
pub const GNU_TRIPLE: &str = "x86_64-pc-windows-gnu";

/// `cc` crate setting for [`GNULLVM_TRIPLE`]: libc++ linked statically (no `libc++.dll`),
/// matching Anvil's `clang++` default; `-bundle` defers it to the final link.
pub const GNULLVM_CXXSTDLIB_VAR: &str = "CXXSTDLIB_x86_64_pc_windows_gnullvm";
pub const GNULLVM_CXXSTDLIB: &str = "static:-bundle=c++";

/// Set in every environment Anvil prepares for its tools (see [`ToolEnv`]): a shim
/// that sees it was started by another Anvil tool (build scripts, `cargo` → `rustc`).
pub const TOOL_ENV_MARKER: &str = "ANVIL_TOOL_ENV";

/// Cargo flags for [`GNULLVM_TRIPLE`]: link `libunwind` and the C runtime
/// statically so binaries run without `libunwind.dll` on `PATH`.
pub const GNULLVM_RUSTFLAGS_VAR: &str = "CARGO_TARGET_X86_64_PC_WINDOWS_GNULLVM_RUSTFLAGS";
pub const GNULLVM_RUSTFLAGS: &str = "-C target-feature=+crt-static";

/// Whether the isolated Rust toolchain ships `rust-std` for [`GNULLVM_TRIPLE`].
pub fn has_gnullvm_std(layout: &InstallLayout) -> bool {
    layout
        .toolchain_dir("rust")
        .join("lib")
        .join("rustlib")
        .join(GNULLVM_TRIPLE)
        .join("lib")
        .is_dir()
}

/// Cargo linker overrides pointing at llvm-mingw's `clang.exe`.
pub const WINDOWS_LINKER_VARS: [&str; 2] = [
    "CARGO_TARGET_X86_64_PC_WINDOWS_GNULLVM_LINKER",
    "CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER",
];

fn exe_name(tool: &str) -> String {
    format!("{tool}{}", std::env::consts::EXE_SUFFIX)
}

/// `dirs` joined with `;`, followed by `base` (verbatim).
pub fn prepend_path(dirs: &[PathBuf], base: Option<OsString>) -> OsString {
    let sep = ";";
    let mut out = OsString::new();
    for dir in dirs {
        if !out.is_empty() {
            out.push(sep);
        }
        out.push(dir.as_os_str());
    }
    if let Some(base) = base.filter(|b| !b.is_empty()) {
        if !out.is_empty() {
            out.push(sep);
        }
        out.push(base);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_resolution() {
        let exe = Path::new("/opt/anvil/bin/cmake");
        assert_eq!(resolve_home_from_exe(None, exe).unwrap(), PathBuf::from("/opt/anvil"));
        assert_eq!(
            resolve_home_from_exe(Some(OsString::new()), exe).unwrap(),
            PathBuf::from("/opt/anvil")
        );
        assert_eq!(
            resolve_home_from_exe(Some(r"D:\custom".into()), exe).unwrap(),
            PathBuf::from(r"D:\custom")
        );
        // A relative ANVIL_HOME is resolved once, against the shim's working directory.
        let relative = resolve_home_from_exe(Some("home".into()), exe).unwrap();
        assert!(relative.is_absolute(), "{}", relative.display());
        assert_eq!(relative, std::env::current_dir().unwrap().join("home"));
    }

    #[test]
    fn path_prepending() {
        let dirs = vec![PathBuf::from("a"), PathBuf::from("b")];
        assert_eq!(prepend_path(&dirs, Some("rest".into())), OsString::from("a;b;rest"));
        assert_eq!(prepend_path(&dirs, None), OsString::from("a;b"));
        assert_eq!(prepend_path(&[], Some("rest".into())), OsString::from("rest"));
    }

    #[test]
    fn tool_env_contents() {
        let dir = tempfile::tempdir().unwrap();
        let layout = InstallLayout::new(dir.path());
        let llvm_bin = layout.toolchain_dir("llvm").join("bin");
        std::fs::create_dir_all(&llvm_bin).unwrap();
        let clang = llvm_bin.join(format!("clang{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&clang, b"x").unwrap();

        let env = ToolEnv::with_base_path(&layout, Some("orig".into()));
        let path = env.get("PATH").unwrap().to_string_lossy().into_owned();
        assert!(path.starts_with(&*llvm_bin.to_string_lossy()), "{path}");
        assert!(path.ends_with("orig"));
        assert_eq!(env.get("ANVIL_HOME"), Some(dir.path().as_os_str()));
        assert_eq!(env.get("CARGO_HOME"), Some(layout.cargo_home().as_os_str()));
        assert_eq!(env.get("CC"), Some(clang.as_os_str()));
        assert_eq!(env.get("CXX"), None, "clang++ is not installed");
        assert_eq!(env.get("CMAKE_GENERATOR"), Some(OsStr::new("Ninja")));
        if std::env::var_os(CMAKE_POLICY_MIN_VAR).is_none() {
            assert_eq!(env.get(CMAKE_POLICY_MIN_VAR), Some(OsStr::new(CMAKE_POLICY_MIN)));
        }
        assert_eq!(env.get("RUSTC"), None, "rust toolchain is not installed");
        assert_eq!(env.get("RUST_SRC_PATH"), None);
        for var in WINDOWS_LINKER_VARS {
            assert_eq!(env.get(var), Some(clang.as_os_str()), "{var}");
        }
    }

    #[test]
    fn tool_env_prefers_rustc_shim_when_self_contained_gnu_is_installed() {
        let dir = tempfile::tempdir().unwrap();
        let layout = InstallLayout::new(dir.path());
        let rust = layout.toolchain_dir("rust");
        let rustc = rust.join("bin").join(exe_name("rustc"));
        std::fs::create_dir_all(rustc.parent().unwrap()).unwrap();
        std::fs::write(&rustc, b"x").unwrap();
        std::fs::create_dir_all(rust.join("lib/rustlib/x86_64-pc-windows-gnu/lib/self-contained")).unwrap();

        // Without shim, falls back to real rustc binary.
        let env = ToolEnv::with_base_path(&layout, None);
        assert_eq!(env.get("RUSTC"), Some(rustc.as_os_str()));

        // With bin/rustc.exe shim present, RUSTC routes through the shim so host build scripts
        // strip llvm/bin from PATH even under `--target x86_64-pc-windows-gnullvm`.
        let shim = layout.shim_path("rustc");
        std::fs::create_dir_all(shim.parent().unwrap()).unwrap();
        std::fs::write(&shim, b"shim").unwrap();
        let env = ToolEnv::with_base_path(&layout, None);
        assert_eq!(env.get("RUSTC"), Some(shim.as_os_str()));
        assert_eq!(env.get("RUSTDOC"), None, "no rustdoc installed");

        // rustdoc (doctests) is routed through its shim the same way.
        std::fs::write(rust.join("bin").join(exe_name("rustdoc")), b"x").unwrap();
        assert_eq!(
            ToolEnv::with_base_path(&layout, None).get("RUSTDOC"),
            None,
            "no shim yet"
        );
        let rustdoc_shim = layout.shim_path("rustdoc");
        std::fs::write(&rustdoc_shim, b"shim").unwrap();
        let env = ToolEnv::with_base_path(&layout, None);
        assert_eq!(env.get("RUSTDOC"), Some(rustdoc_shim.as_os_str()));
    }

    #[test]
    fn rustdoc_gets_the_gnu_linker_handling_for_doctests() {
        let (_d, layout) = rust_layout(GNULLVM_TRIPLE);
        let llvm_bin = layout.toolchain_dir("llvm").join("bin");
        std::fs::create_dir_all(&llvm_bin).unwrap();
        let rustdoc = layout.toolchain_dir("rust").join("bin").join(exe_name("rustdoc"));
        std::fs::create_dir_all(rustdoc.parent().unwrap()).unwrap();
        std::fs::write(&rustdoc, b"x").unwrap();
        let tool = managed_tool("rustdoc").unwrap();
        let run = |args: &[&str]| {
            let args: Vec<OsString> = args.iter().map(OsString::from).collect();
            let cmd = prepare_command(&layout, tool, &args, None).unwrap();
            let path = cmd
                .get_envs()
                .find(|(k, _)| *k == "PATH")
                .and_then(|(_, v)| v.map(|v| v.to_os_string()))
                .unwrap_or_default();
            let dirs: Vec<PathBuf> = std::env::split_paths(&path).collect();
            let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
            (dirs, args)
        };
        let (dirs, args) = run(&["--test", "src/lib.rs", "--target", GNU_TRIPLE]);
        assert!(!dirs.contains(&llvm_bin), "{dirs:?}");
        assert_eq!(dirs.first(), Some(&gnu_self_contained_bin(&layout)));
        assert!(
            args.windows(2).any(|w| w == ["-C", "link-self-contained=yes"]),
            "{args:?}"
        );
        assert!(
            !args.iter().any(|a| a.contains("crt-static")),
            "crt-static is rustc-only: {args:?}"
        );

        let (dirs, args) = run(&["--test", "src/lib.rs"]);
        assert!(dirs.contains(&llvm_bin), "gnullvm doctests keep clang: {dirs:?}");
        assert_eq!(args, ["--test", "src/lib.rs"]);
        assert_eq!(run(&["-vV"]).1, ["-vV"], "version probes stay untouched");
    }

    #[test]
    fn tool_env_rust_variables() {
        let dir = tempfile::tempdir().unwrap();
        let layout = InstallLayout::new(dir.path());
        let rust = layout.toolchain_dir("rust");
        let rustc = rust.join("bin").join(exe_name("rustc"));
        std::fs::create_dir_all(rustc.parent().unwrap()).unwrap();
        std::fs::write(&rustc, b"x").unwrap();

        // rustc present, rust-src component absent.
        let env = ToolEnv::with_base_path(&layout, None);
        assert_eq!(env.get("RUSTC"), Some(rustc.as_os_str()));
        assert_eq!(env.get("RUST_SRC_PATH"), None);
        for var in WINDOWS_LINKER_VARS {
            assert_eq!(env.get(var), None, "no clang → no linker override for {var}");
        }

        assert_eq!(env.get(GNULLVM_RUSTFLAGS_VAR), None, "no gnullvm rust-std");
        std::fs::create_dir_all(rust.join("lib/rustlib").join(GNULLVM_TRIPLE).join("lib")).unwrap();
        if std::env::var_os(GNULLVM_RUSTFLAGS_VAR).is_none() {
            let env = ToolEnv::with_base_path(&layout, None);
            assert_eq!(env.get(GNULLVM_RUSTFLAGS_VAR), Some(OsStr::new(GNULLVM_RUSTFLAGS)));
        }

        let src = rust.join("lib/rustlib/src/rust/library");
        std::fs::create_dir_all(&src).unwrap();
        let env = ToolEnv::with_base_path(&layout, None);
        assert_eq!(
            env.get("RUST_SRC_PATH").map(Path::new),
            Some(
                rust.join("lib")
                    .join("rustlib")
                    .join("src")
                    .join("rust")
                    .join("library")
                    .as_path()
            )
        );

        // A `rustc` living in another toolchain is not the isolated toolchain's rustc.
        std::fs::remove_file(&rustc).unwrap();
        let elsewhere = layout.toolchain_dir("llvm").join("bin").join(exe_name("rustc"));
        std::fs::create_dir_all(elsewhere.parent().unwrap()).unwrap();
        std::fs::write(&elsewhere, b"x").unwrap();
        assert_eq!(ToolEnv::with_base_path(&layout, None).get("RUSTC"), None);
    }

    #[test]
    fn rustc_gets_llvm_dlltool_for_raw_dylib() {
        let dir = tempfile::tempdir().unwrap();
        let layout = InstallLayout::new(dir.path());
        let os = |xs: &[&str]| xs.iter().map(OsString::from).collect::<Vec<_>>();
        let rust = layout.toolchain_dir("rust");
        std::fs::create_dir_all(rust.join("lib/rustlib/x86_64-pc-windows-gnu/lib/self-contained")).unwrap();
        assert!(
            rustc_dlltool_args(&layout, &os(&["--crate-name", "x"])).is_empty(),
            "no dlltool"
        );

        let binutils = crate::tools::binutils_dlltool(&layout);
        std::fs::create_dir_all(binutils.parent().unwrap()).unwrap();
        std::fs::write(&binutils, b"x").unwrap();
        assert!(
            rustc_dlltool_args(&layout, &os(&["--crate-name", "x"])).is_empty(),
            "no shim yet"
        );
        let dlltool = layout.shim_path("dlltool");
        std::fs::create_dir_all(dlltool.parent().unwrap()).unwrap();
        std::fs::write(&dlltool, b"x").unwrap();
        let args = rustc_dlltool_args(&layout, &os(&["--crate-name", "x"]));
        assert_eq!(args.len(), 2);
        assert_eq!(args[0], "-C");
        assert_eq!(PathBuf::from(&args[1].to_string_lossy()["dlltool=".len()..]), dlltool);

        for user in [
            &["-C", "dlltool=mine.exe"][..],
            &["-Cdlltool=mine.exe"],
            &["--target", GNULLVM_TRIPLE, "main.rs"],
            &["--target=x86_64-pc-windows-gnullvm", "main.rs"],
            &["-vV"],
            &[],
        ] {
            assert!(rustc_dlltool_args(&layout, &os(user)).is_empty(), "{user:?}");
        }
        // Source filenames containing "gnullvm" without `--target` still get binutils dlltool.
        assert_eq!(
            rustc_dlltool_args(&layout, &os(&["hello_gnullvm.rs"])).len(),
            2,
            "filename mentioning gnullvm is not a gnullvm target"
        );
    }

    /// A `rust` toolchain whose host is `triple` (rustc's `rust-lld`), with `rust-std` for
    /// both Windows targets and the self-contained MinGW of `windows-gnu`.
    fn rust_layout(host: &str) -> (tempfile::TempDir, InstallLayout) {
        let dir = tempfile::tempdir().unwrap();
        let layout = InstallLayout::new(dir.path());
        let rustlib = layout.toolchain_dir("rust").join("lib/rustlib");
        for t in [GNU_TRIPLE, GNULLVM_TRIPLE] {
            std::fs::create_dir_all(rustlib.join(t).join("lib")).unwrap();
        }
        std::fs::create_dir_all(rustlib.join(GNU_TRIPLE).join("lib/self-contained")).unwrap();
        let lld = rustlib.join(host).join("bin").join(exe_name("rust-lld"));
        std::fs::create_dir_all(lld.parent().unwrap()).unwrap();
        std::fs::write(lld, b"x").unwrap();
        (dir, layout)
    }

    #[test]
    fn host_triple_decides_the_default_target() {
        let os = |xs: &[&str]| xs.iter().map(OsString::from).collect::<Vec<_>>();
        let (_d, llvm) = rust_layout(GNULLVM_TRIPLE);
        assert_eq!(rust_host_triple(&llvm), Some(GNULLVM_TRIPLE));
        assert!(compiles_for_gnullvm(&llvm, &os(&["main.rs"])));
        assert!(!compiles_for_gnu(&llvm, &os(&["main.rs"])));
        assert!(compiles_for_gnu(&llvm, &os(&["--target", GNU_TRIPLE, "main.rs"])));
        assert!(compiles_for_gnu(&llvm, &os(&["--target=x86_64-pc-windows-gnu"])));
        assert!(!compiles_for_gnu(&llvm, &os(&["--target", "wasm32-unknown-unknown"])));
        assert_eq!(
            explicit_target(&os(&["--target", "a", "--target=b"])).as_deref(),
            Some("b"),
            "last --target wins"
        );

        let (_d, gnu) = rust_layout(GNU_TRIPLE);
        assert_eq!(rust_host_triple(&gnu), Some(GNU_TRIPLE));
        assert!(compiles_for_gnu(&gnu, &os(&["main.rs"])));
        assert!(compiles_for_gnullvm(&gnu, &os(&["--target", GNULLVM_TRIPLE])));

        // 0.3 installs without rust-lld detection still count as gnu hosts.
        let dir = tempfile::tempdir().unwrap();
        let old = InstallLayout::new(dir.path());
        std::fs::create_dir_all(
            old.toolchain_dir("rust")
                .join("lib/rustlib/x86_64-pc-windows-gnu/lib/self-contained"),
        )
        .unwrap();
        assert_eq!(rust_host_triple(&old), Some(GNU_TRIPLE));
    }

    #[test]
    fn gnullvm_builds_get_crt_static_unless_chosen() {
        let os = |xs: &[&str]| xs.iter().map(OsString::from).collect::<Vec<_>>();
        let (_d, llvm) = rust_layout(GNULLVM_TRIPLE);
        assert_eq!(
            rustc_crt_static_args(&llvm, &os(&["main.rs"])),
            os(&["-C", "target-feature=+crt-static"])
        );
        assert_eq!(
            rustc_crt_static_args(&llvm, &os(&[r"C:\dev\crt-static-demo\main.rs"])),
            os(&["-C", "target-feature=+crt-static"]),
            "source path containing crt-static is not a codegen flag"
        );
        for none in [
            &["-C", "target-feature=-crt-static", "main.rs"][..],
            &["-C", "target-feature=+avx,-crt-static", "main.rs"],
            &["-Ctarget-feature=+crt-static", "main.rs"],
            &["--target", GNU_TRIPLE, "main.rs"],
            &["-vV"],
            &[],
        ] {
            assert!(rustc_crt_static_args(&llvm, &os(none)).is_empty(), "{none:?}");
        }
        // gnu host: only an explicit gnullvm target gets it.
        let (_d, gnu) = rust_layout(GNU_TRIPLE);
        assert!(rustc_crt_static_args(&gnu, &os(&["main.rs"])).is_empty());
        assert_eq!(
            rustc_crt_static_args(&gnu, &os(&["--target", GNULLVM_TRIPLE, "main.rs"])).len(),
            2
        );
    }

    #[test]
    fn gnu_builds_get_link_self_contained_unless_chosen() {
        let os = |xs: &[&str]| xs.iter().map(OsString::from).collect::<Vec<_>>();
        let (_d, llvm) = rust_layout(GNULLVM_TRIPLE);
        assert_eq!(
            rustc_gnu_self_contained_args(&llvm, &os(&["--target", GNU_TRIPLE, "main.rs"])),
            os(&["-C", "link-self-contained=yes"])
        );
        assert_eq!(
            rustc_gnu_self_contained_args(&llvm, &os(&["--target", GNU_TRIPLE, "link-self-contained.rs"])),
            os(&["-C", "link-self-contained=yes"]),
            "source filename containing link-self-contained is not a codegen flag"
        );
        for none in [
            &["main.rs"][..],
            &["--target", GNU_TRIPLE, "-C", "link-self-contained=no", "main.rs"],
            &["--target", GNU_TRIPLE, "-Clink-self-contained=yes", "main.rs"],
            &["--target", GNULLVM_TRIPLE, "main.rs"],
            &["-vV"],
            &[],
        ] {
            assert!(rustc_gnu_self_contained_args(&llvm, &os(none)).is_empty(), "{none:?}");
        }
        // gnu host: default target gets it; explicit gnullvm does not.
        let (_d, gnu) = rust_layout(GNU_TRIPLE);
        assert_eq!(
            rustc_gnu_self_contained_args(&gnu, &os(&["main.rs"])),
            os(&["-C", "link-self-contained=yes"])
        );
        assert!(rustc_gnu_self_contained_args(&gnu, &os(&["--target", GNULLVM_TRIPLE, "main.rs"])).is_empty());
    }

    #[test]
    fn rustc_keeps_llvm_on_path_for_gnullvm_and_strips_it_for_gnu() {
        let (_d, layout) = rust_layout(GNULLVM_TRIPLE);
        let llvm_bin = layout.toolchain_dir("llvm").join("bin");
        std::fs::create_dir_all(&llvm_bin).unwrap();
        let rustc = layout.toolchain_dir("rust").join("bin").join(exe_name("rustc"));
        std::fs::create_dir_all(rustc.parent().unwrap()).unwrap();
        std::fs::write(&rustc, b"x").unwrap();
        let tool = managed_tool("rustc").unwrap();
        let path_of = |args: &[&str]| {
            let args: Vec<OsString> = args.iter().map(OsString::from).collect();
            let cmd = prepare_command(&layout, tool, &args, None).unwrap();
            let path = cmd
                .get_envs()
                .find(|(k, _)| *k == "PATH")
                .and_then(|(_, v)| v.map(|v| v.to_os_string()))
                .unwrap_or_default();
            std::env::split_paths(&path).any(|p| p == llvm_bin)
        };
        assert!(path_of(&["main.rs"]), "gnullvm host: clang must stay reachable");
        assert!(
            !path_of(&["--target", GNU_TRIPLE, "main.rs"]),
            "gnu: self-contained linker"
        );
        // ... whose directory comes first (rustc only adds its host's own).
        let args: Vec<OsString> = ["--target", GNU_TRIPLE, "main.rs"].iter().map(OsString::from).collect();
        let cmd = prepare_command(&layout, tool, &args, None).unwrap();
        let path = cmd
            .get_envs()
            .find(|(k, _)| *k == "PATH")
            .and_then(|(_, v)| v.map(|v| v.to_os_string()))
            .unwrap();
        assert_eq!(
            std::env::split_paths(&path).next(),
            Some(gnu_self_contained_bin(&layout))
        );
        let cmd_args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(
            cmd_args.windows(2).any(|w| w == ["-C", "link-self-contained=yes"]),
            "gnu build via rustc shim must inject -C link-self-contained=yes: {cmd_args:?}"
        );
    }

    #[test]
    fn tool_env_links_cc_crate_cxx_statically_for_gnullvm() {
        let (_d, layout) = rust_layout(GNULLVM_TRIPLE);
        let env = ToolEnv::with_base_path(&layout, None);
        assert_eq!(env.get(TOOL_ENV_MARKER), Some(OsStr::new("1")));
        if std::env::var_os("CXXSTDLIB").is_none() && std::env::var_os(GNULLVM_CXXSTDLIB_VAR).is_none() {
            assert_eq!(env.get(GNULLVM_CXXSTDLIB_VAR), Some(OsStr::new(GNULLVM_CXXSTDLIB)));
        }
    }

    #[test]
    fn gnullvm_target_detection_ignores_filenames_and_paths() {
        let os = |xs: &[&str]| xs.iter().map(OsString::from).collect::<Vec<_>>();
        assert!(is_gnullvm_target(&os(&[
            "--target",
            "x86_64-pc-windows-gnullvm",
            "a.rs"
        ])));
        assert!(is_gnullvm_target(&os(&["--target=x86_64-pc-windows-gnullvm", "a.rs"])));
        assert!(!is_gnullvm_target(&os(&["hello_gnullvm.rs"])));
        assert!(!is_gnullvm_target(&os(&[r"D:\gnullvm-bench\src\main.rs"])));
        assert!(!is_gnullvm_target(&os(&[
            "--target",
            "x86_64-pc-windows-gnu",
            "gnullvm.rs"
        ])));
    }

    #[test]
    fn gnu_rustflags_preserves_user_flags_without_duplicating() {
        assert_eq!(merge_gnu_rustflags(None), OsString::from(GNU_RUSTFLAGS));
        assert_eq!(merge_gnu_rustflags(Some(OsStr::new(""))), OsString::from(GNU_RUSTFLAGS));
        assert_eq!(
            merge_gnu_rustflags(Some(OsStr::new("-C link-self-contained=yes"))),
            OsString::from("-C link-self-contained=yes")
        );
        assert_eq!(
            merge_gnu_rustflags(Some(OsStr::new("-C link-self-contained=no"))),
            OsString::from("-C link-self-contained=no")
        );
        assert_eq!(
            merge_gnu_rustflags(Some(OsStr::new("-C target-cpu=native"))),
            OsString::from("-C link-self-contained=yes -C target-cpu=native")
        );
    }

    #[test]
    fn dlltool_gets_llvm_mingw_assembler_and_c_flag() {
        let dir = tempfile::tempdir().unwrap();
        let layout = InstallLayout::new(dir.path());
        let asm = crate::tools::llvm_mingw_as(&layout);
        std::fs::create_dir_all(asm.parent().unwrap()).unwrap();
        std::fs::write(&asm, b"x").unwrap();
        let os = |xs: &[&str]| xs.iter().map(OsString::from).collect::<Vec<_>>();
        let s = |v: Vec<OsString>| v.iter().map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>();

        // Exactly what rustc 1.100 passes for raw-dylib on windows-gnu.
        let rustc = os(&[
            "-d",
            "k.def",
            "-D",
            "kernel32.dll",
            "-l",
            "k.lib",
            "-m",
            "i386:x86-64",
            "-f",
            "--64",
            "--no-leading-underscore",
            "--temp-prefix",
            "kernel32.dll",
        ]);
        let got = s(dlltool_args(&layout, &rustc));
        assert_eq!(got[0], "-S");
        assert_eq!(PathBuf::from(&got[1]), asm);
        let f = got.iter().position(|a| a == "-f").unwrap();
        assert_eq!(got[f + 1], "-c", "{got:?}");
        assert!(!got.contains(&"--64".to_string()), "{got:?}");
        assert!(got.ends_with(&["--temp-prefix".to_string(), "kernel32.dll".to_string()]));

        // `--as-flags=...` form is rewritten the same way.
        let eq_form = s(dlltool_args(
            &layout,
            &os(&["--as-flags=--64 --fatal-warnings", "-d", "k.def"]),
        ));
        let f = eq_form.iter().position(|a| a == "-f").unwrap();
        assert_eq!(eq_form[f + 1], "-c --fatal-warnings", "{eq_form:?}");

        // A caller-chosen assembler is respected verbatim, including its `-f` flags.
        let custom = s(dlltool_args(
            &layout,
            &os(&["-S", "my-as.exe", "-f", "--64", "-d", "x.def"]),
        ));
        assert_eq!(custom, ["-S", "my-as.exe", "-f", "--64", "-d", "x.def"]);
    }

    #[test]
    fn tool_env_is_applied_to_commands() {
        let dir = tempfile::tempdir().unwrap();
        let layout = InstallLayout::new(dir.path());
        let rustc = layout.toolchain_dir("rust").join("bin").join(exe_name("rustc"));
        std::fs::create_dir_all(rustc.parent().unwrap()).unwrap();
        std::fs::write(&rustc, b"x").unwrap();
        let mut cmd = Command::new("x");
        ToolEnv::with_base_path(&layout, None).apply(&mut cmd);
        let envs: Vec<_> = cmd.get_envs().collect();
        assert!(envs.iter().any(|(k, v)| *k == "RUSTC" && *v == Some(rustc.as_os_str())));
    }

    #[test]
    fn missing_tool_reports_searched_paths() {
        let dir = tempfile::tempdir().unwrap();
        let layout = InstallLayout::new(dir.path());
        let err = prepare_command(&layout, managed_tool("ninja").unwrap(), &[], None).unwrap_err();
        let msg = err.to_string();
        assert!(matches!(err, EnvError::ToolNotFound { .. }));
        assert!(msg.contains("build-tools"), "{msg}");
    }
}
