---
name: anvil-toolkit
title: Anvil Toolkit
description: Use the portable `anvil` toolchain for Windows x86_64 (Clang/LLVM, Rust, CMake, CTest, Ninja, clangd, rust-analyzer, lldb) offline - rules, MCP workflow, installation, verification and agent setup.
---

Anvil provides an offline native Windows x86_64 toolchain (no admin rights, no
Visual Studio Build Tools) with shims in `ANVIL_HOME\bin` and an MCP server
(`anvil mcp`).

## Rules (read before coding)

- **Never** call `rustup`, `winget`, `choco` or Visual Studio to get a compiler.
  Anvil already ships `clang`, `clang++`, `cargo`, `rustc`, `cmake`, `ctest`,
  `ninja`, `nasm`, `mingw32-make`, `lldb`, `clang-format`, `clang-tidy`,
  `clangd`, `rust-analyzer`, `llvm-ar`, `llvm-windres`, `windres`, `llvm-rc`,
  `llvm-readobj`, `llvm-pdbutil`, `llvm-symbolizer`, `llvm-objcopy`,
  `llvm-cxxfilt`, `llvm-cov`, `llvm-profdata`, `llvm-lib`, `llvm-dlltool`,
  `gendef`.
- **Prefer MCP tools over shell commands** for building, testing, linting,
  running and debugging (`rust_cargo`, `cc_build`, `cc_test`, `cc_lint`, `cc_format`,
  `run_program`, `debug_run`, `lsp_*`): they return compact `summary`,
  structured 1-based `diagnostics` (with `fixes`), crash/missing-DLL decoding
  and built executable paths (`output`/`executables`), omitting raw stdout/stderr
  unless needed (`verbose: true` restores raw output, `command` and full
  transcripts). All build/test/run/debug tools accept `env`; `cc_build`/`cc_test`
  support first-class `sanitizers` (`address`, `undefined`), `Makefile`
  (`mingw32-make`) and direct NASM (`win64`) assembly; `rust_cargo` supports
  `clippy_fix`, `clean` and `cached_crates` (search the offline cache by `package`);
  `debug_run` accepts
  `stdin`, conditional/ignore-count breakpoints (`file:line ignore N if expr`)
  and reports `state`, `program_output` and `unresolved_breakpoints`. Counts are
  always real totals; `errors_omitted`/`warnings_omitted` say how many are not listed.
  A fix without `file` applies to its diagnostic's file. Check `tools/list` for exact parameters:
  an undeclared name (e.g. `path` for `workspace`) is rejected with the valid
  names, values are checked against schema types/enums/minimums (out-of-range
  `timeout_secs`/`wait_ms` are clamped with a warning), and a missing
  `workspace` directory is reported before anything runs.
- **LSP vs text search**: use fast local grep/`rg` for plain text lookups; use
  `lsp_*` for types, `expand_macro`, semantic definitions/implementations/type
  definitions/references/call hierarchy (with source snippets), code actions and
  `lsp_rename` (avoids cold-starting `rust-analyzer`/`clangd` unnecessarily).
  Pass `symbol` (skips strings/comments; optional `occurrence`) on `line`
  instead of counting `col`; read-only `lsp_*` calls execute in parallel. If an
  LSP call returns `indexing` or `complete: false`, call it again.
  `cc_build`/`cc_test` auto-refresh `clangd` when `compile_commands.json`
  updates.
- **Shared UCRT runtime & standalone binaries**:
  - Rust host/default target is `x86_64-pc-windows-gnullvm` (UCRT + `+crt-static`,
    matching Anvil's Clang/C++ CRT so `cc`/`cxx` crates share one heap/stdio).
  - `clang++` links `libc++`/`libunwind` statically everywhere (`clang++.cfg`),
    and `cc_build` also adds `-static` except for sanitizers or shared libs.
- **Offline Cargo & CMake 4**:
  - Cargo auto-switches to Anvil's offline crates cache when crates.io is
    unreachable (`ANVIL_OFFLINE=1` forces offline, `ANVIL_OFFLINE=0` disables).
  - Anvil sets `CMAKE_POLICY_VERSION_MINIMUM=3.5` so legacy CMake projects
    configure under CMake 4.
- **`rustup` precedence**: in the shell, `cargo +toolchain` and projects with
  `rust-toolchain(.toml)` delegate to `rustup` when installed
  (`ANVIL_IGNORE_RUST_TOOLCHAIN=1` keeps Anvil). MCP `rust_cargo` always uses
  Anvil's toolchain and warns when a toolchain file is present.
- **Task guides**: read `rust-systems`, `c-modern`, `cpp-modern`, or
  `cmake-ninja-debug` for language/Windows gotchas.

## CLI setup, health & maintenance

Always pass `--json` (single JSON document on stdout, warnings on stderr) and
`--yes` (non-interactive):

```powershell
anvil doctor --smoke-test --json          # ok:true; "failed" in smoke_tests is an error, "skipped" is not installed
.\anvil.exe install --yes --json          # idempotent install/repair/update from USB; verifies SHA-256
.\anvil.exe install --refresh --yes --json # update binary, shims, skills, registry and state.json in place (no USB)
anvil env | Invoke-Expression             # load ANVIL_HOME\bin in current PowerShell (or open a new terminal)
anvil agents detect --json                # detected/configured agents (claude, codex, antigravity, cursor, vscode, gemini-cli, windsurf, opencode, kiro-cli)
anvil agents setup --yes --json           # configure MCP + skills (backs up modified files to ANVIL_HOME\backups\)
anvil agents print-config --format json   # MCP snippet for other clients (`json`, `toml`, `vscode`, `opencode`)
anvil agents remove --yes --json          # remove only Anvil entries/skills
anvil skills sync --json                  # refresh managed skills across detected agents
anvil uninstall --yes --json              # remove only Anvil files (keeps non-Anvil files and moves config backups to anvil-backups\; add --keep-agents to keep agent configs)
```

- If `anvil` is not on `PATH`, run `.\anvil.exe` from the drive root or
  `%LOCALAPPDATA%\anvil\bin\anvil.exe`.
- Install flags: `--only llvm,rust`, `--dest <dir>`, `--skip-env`,
  `--skip-agents`, `--all-agents`, `--force`.
