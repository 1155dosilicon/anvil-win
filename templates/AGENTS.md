# AGENTS.md - Anvil offline toolchain (Windows x86_64)

This drive contains Anvil: Clang/LLVM (llvm-mingw), Rust, CMake, CTest, Ninja,
clangd, rust-analyzer and lldb for Windows x86_64. No internet and no
administrator rights are needed. Follow these steps exactly, in order.

## Step 1 - install (from the root of this drive, PowerShell)

    .\anvil.exe install --yes --json

Read the JSON on stdout. Continue only if `"ok": true`.
If `"ok": false`, report the `error` field to the user and stop.

## Step 2 - verify

Run `<install_dir>\bin\anvil.exe doctor --smoke-test --json`, where
`install_dir` comes from the step 1 JSON (default `%LOCALAPPDATA%\anvil`):

    & "$env:LOCALAPPDATA\anvil\bin\anvil.exe" doctor --smoke-test --json

Success = `"ok": true` and no `smoke_tests[].status` is `"failed"`
(`"skipped"` only means that toolchain was not installed, e.g. with `--only`).
Otherwise report `errors[]` to the user.

## Step 3 - use

- Open a NEW terminal so PATH includes `ANVIL_HOME\bin`, or load into the
  current PowerShell session: `anvil env | Invoke-Expression`.
- Tools: `clang`, `clang++`, `cargo`, `rustc`, `cmake`, `ctest`, `ninja`,
  `nasm`, `mingw32-make`, `clangd`, `rust-analyzer`, `lldb`, `clang-format`,
  `clang-tidy`, `llvm-ar`, `llvm-windres`, `windres`, `llvm-cov`, `llvm-lib`,
  `gendef`, etc.
- Do NOT install compilers with rustup, winget, choco or Visual Studio.
- No internet? `cargo` uses Anvil's offline crates cache automatically; prefer
  crates that are already cached (serde, tokio, clap, anyhow, windows-sys,
  regex, rusqlite, egui/eframe, ...) - an uncached crate fails to resolve.
- Guides: `anvil skills list` / `anvil skills read <name>` (or MCP `guide_list`/`guide_read`).
- Agents (Claude, Codex, Antigravity, Cursor, VS Code/Copilot,
  Gemini CLI, Windsurf, OpenCode, Kiro CLI/IDE) are configured by step 1 automatically (MCP
  server `anvil mcp` + skills). Through MCP, build with `rust_cargo`
  (`check`/`build`/`test`/`clippy`/`clippy_fix`/`doc`/`fmt_check`/`fmt`/`clean`/`cached_crates`) or
  `cc_build` (Clang/NASM, CMake+Ninja, or Makefile; returns `output`/`executables`),
  lint C/C++ with `cc_lint` and format with `cc_format` (`mode`: `check`/`fix`), test with `rust_cargo(test)` / `cc_test`,
  run with `run_program`, and debug crashes with `debug_run` (breakpoints support
  `ignore N` / `if expr`); read `summary` first, then `diagnostics` (errors
  first, with `fixes`) or `tests.failures`. Use `grep`/`rg` for plain text
  search and `lsp_*` for types, `expand_macro`, references and rename. Check
  with `anvil agents detect --json`.

## Rules

- Pass `--json` where a command supports it (`install`, `uninstall`, `doctor`,
  `agents detect|setup|remove`, `skills ...`; `env` uses `--shell json`) and `--yes`
  on commands that change files (`install`, `uninstall`, `agents setup|remove`);
  never wait for interactive prompts.
- Never edit files under `ANVIL_HOME` by hand.
- Updating: re-run step 1 from a drive with a newer `anvil.exe`, or run
  `.\anvil.exe install --refresh --yes --json` to update an existing PC in place.
