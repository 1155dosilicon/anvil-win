---
name: rust-systems
title: Rust on Windows with Anvil
description: Build, test, lint and debug Rust on Windows x86_64 with Anvil (offline gnullvm/UCRT, Cargo MCP, rust-analyzer, standalone .exe, C/MSVC interop and target gotchas).
---

## MCP workflow (prefer over shell)

1. `rust_cargo`: `check` -> `clippy` / `clippy_fix` -> `test` -> `fmt_check`/`fmt`
   -> `doc` -> `build` (pass `env: {"RUST_BACKTRACE": "1", ...}` when needed;
   use `cached_crates` with a `package` filter to search offline crates).
   Use `clean` instead of a shell `cargo clean`, and before deleting a project:
   after `lsp_*` calls rust-analyzer keeps the proc-macro DLLs in `target` locked
   (`os error 5`), and `clean` stops it first.
   Read `summary`, then `diagnostics` (`label`, `notes`, `fixes`) or `tests.failures`.
   Fix the first compiler error first; errors are prioritized ahead of warnings.
2. `build` returns built binary paths in `output` (or `executables`); pass them
   directly to `run_program` (`stdin`, `env`) or `debug_run` (`stdin`, `env`,
   `breakpoints`, `commands`; reports `unresolved_breakpoints`). Without breakpoints
   `debug_run` stops at a Rust panic, with the locals of your frame.
3. Use `lsp_hover(expand_macro: true)` to expand Rust macros/derives offline via
   `rust-analyzer` (`RUST_SRC_PATH` is preconfigured without `rustup`), plus
   `lsp_implementation`, `lsp_type_definition`, `lsp_call_hierarchy` — pass
   `symbol` on `line` (skips strings/comments) instead of counting `col`, and
   batch read-only `lsp_*` calls in parallel.
4. Shell fallback (for `cargo new`, `cargo add`, `cargo bench`):
   shims in `ANVIL_HOME\bin` set `CC=clang.exe`, `CXX=clang++.exe`, `CARGO_HOME`,
   `RUSTC` and linker flags automatically. `cargo install` places binaries in
   `ANVIL_HOME\cargo-home\bin` (on user `PATH`).

## Offline cache & `rustup`

- Anvil bundles an offline crates cache (common crates like `serde`, `tokio`,
  `clap`, `windows-sys`, `egui`/`eframe`, `reqwest`, `rusqlite`, plus locked
  deps of registered projects). When crates.io is unreachable, Cargo and
  `rust_cargo` (and `rust-analyzer`) switch to offline mode automatically
  (`ANVIL_OFFLINE=1` forces it, also in `rust_cargo`'s `env`). Query available cached crates/versions upfront
  with `rust_cargo(action: "cached_crates", package: "serde")`. A missing crate
  fails with "no matching package" -> pick a cached crate or version already in
  `Cargo.lock`.
- If `rustup` is installed, CLI `cargo +toolchain` and projects with
  `rust-toolchain(.toml)` delegate to `rustup` (`ANVIL_IGNORE_RUST_TOOLCHAIN=1`
  keeps Anvil). MCP `rust_cargo` always uses Anvil's toolchain and warns.

## Windows x86_64 targets & linking gotchas

- **Default/host target: `x86_64-pc-windows-gnullvm` (UCRT)**
  - Links via `llvm-mingw`'s `clang`/`ld.lld` against **UCRT**, matching
    Anvil's C/C++ toolchain. Build scripts (`cc`, `cxx`, `cmake` crates:
    `rusqlite`, `zstd`, `ring`...) share Rust's CRT and heap (`stat`, `strtod`,
    cross-DLL `free` all match).
  - Outputs stay in `target\debug` / `target\release` (no triple directory).
  - **Standalone `.exe`**: Anvil injects `-C target-feature=+crt-static` (via
    `CARGO_TARGET_X86_64_PC_WINDOWS_GNULLVM_RUSTFLAGS` and the `rustc` shim) so
    no `libunwind.dll` is needed. If you override `RUSTFLAGS`, keep `+crt-static`.
  - **C++ via `cc` crate**: Anvil sets
    `CXXSTDLIB_x86_64_pc_windows_gnullvm=static:-bundle=c++` (no `libc++.dll`).
    Override `CXXSTDLIB` only if you want dynamic libc++.
- **Legacy target: `--target x86_64-pc-windows-gnu` (`msvcrt.dll`)**
  - Self-contained (`-C link-self-contained=yes` injected automatically), but
    links `msvcrt.dll`, which **conflicts with Anvil's UCRT Clang**: mixing
    breaks `stat`/`mbrtowc`, silently breaks `strtod` hex floats/inf, crashes
    on cross-DLL `free`, and fails C++ links (`cannot find -lc++`). Use only
    for pure Rust.
- **`cfg` trap**: `cfg(target_env = "gnu")` is `true` for BOTH `gnu` and
  `gnullvm`. Match legacy `windows-gnu` only with
  `cfg(all(target_env = "gnu", not(target_abi = "llvm")))`. Never pass
  `-C link-self-contained=yes` on `gnullvm` (its `crt2.o` mismatches
  `llvm-mingw`'s `libmingw32.a`).
- **MSVC interop**: Rust `cdylib` loads in MSVC apps / Python `ctypes`, and
  MSVC DLLs link from Rust. MSVC **static** `.lib` (`/MD`/`/MT`) will not link
  (`OLDNAMES`, `/GS` cookies, `LIBCMT`) -> ask for a DLL instead.
- **`bindgen`** needs a `libclang.dll`, which Anvil does not ship ("Unable to find
  libclang"). Prefer crates with pregenerated bindings or commit the generated
  file. Otherwise set `LIBCLANG_PATH` to its folder; its major version should match
  `clang --version`: PyPI's `libclang` 18 handles plain C headers but fails on
  `<windows.h>` (errors in `mmintrin.h`/`avx512*.h`).
- **`openssl` with `vendored`** needs a full Perl: Git Bash's lacks modules
  (`Can't locate Locale/Maketext/Simple.pm`). Prefer `rustls` (`ring` and
  `aws-lc-rs` build with Anvil) or `native-tls` (Windows SChannel).
- **Windows paths/newlines**: use `Path::join` and `str::lines()` (`\r\n`);
  use `tempfile::tempdir()` in filesystem tests instead of user profile/Registry.
