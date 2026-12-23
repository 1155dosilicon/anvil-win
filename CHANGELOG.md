# Changelog

## 0.7.11
- **MCP (`anvil-mcp`):** the `cc_test` summary gives the reason of the first failure, taken from the test's output (`fail: t.cpp:6: expected 4, got 5`), instead of CTest's bare `Failed`.

## 0.7.10
Renames that say what they leave behind, and shorter backtraces inside generic code.
- **MCP (`anvil-mcp`):**
  - `lsp_rename` lists in `warnings` the lines of the edited files where the old name remains in comments or strings. rust-analyzer and clangd do not change them, so doc examples calling a renamed function stopped compiling without notice.
  - `debug_run` leaves type arguments out of long function names in `backtrace` and `summary` (`serde_json::ser::to_writer::<…>`). `verbose: true` returns them in full.

## 0.7.9
Fixes from having two other AI agents use every tool and report what misled them.
- **Wrong or missing results (`anvil-mcp`):**
  - `rust_cargo` test: a failing doctest points to its line in your source, not to a line of the file rustdoc generates. A test that crashes the test program counts in `tests.failed` and is listed in `tests.failures`.
  - `debug_run`: `backtrace` has full source paths. `warnings` say when a breakpoint moved to another line or matches files of the same name in several crates, and breakpoints that were never reached are reported even if another one is unresolved. A Rust panic has `stop_reason: "Rust panic"` instead of the number of Anvil's own breakpoint.
  - `rust_cargo` says which `Cargo.toml` was used when `workspace` has none, and points to `run_program` for `action: "run"`. `cc_build` and `cc_test` point to `rust_cargo` in a Cargo project.
  - `cc_build`: `std::println` and other C++23 names suggest `-std=c++23` instead of `printf`. Undefined symbols have `file` and `line` when the object has debug info, and the summary says how many errors only repeat a listed one inside library headers.
  - `cc_format` says how many files changed or need formatting.
  - LSP tools say when an empty answer is due to `symbol` being in a comment or string. `lsp_call_hierarchy` returns an empty list for a direction without calls, and an `lsp_rename` preview shows the line of each edit.
- **Smaller responses:**
  - A refused call returns only `error`; `summary` repeated it.
  - `toolchain` appears only for tools taken from the PATH, and `duration_ms` only for `run_program`, runs over 10 seconds and `verbose: true`.
  - Long compiler warning lists show up to 5 examples of each code.
  - `lsp_diagnostics` drops the remaining hints that repeat an error inside a macro and most notes about libc++ internals, and lists clean files in one short entry. `lsp_symbols` with `file` does not repeat the path in every symbol.
  - `debug_run` lists each variable in one entry.
  - The note about the default clang-tidy checks needs `verbose: true`.

## 0.7.8
Shorter backtraces and warning lists.
- **MCP (`anvil-mcp`):**
  - `debug_run` leaves the frames of Rust's `std`, libc++ and the CRT startup out of `backtrace`, so a Rust panic shows your functions instead of about 28 frames. `frames_omitted` counts them, `index` keeps LLDB's numbers, a crash inside the runtime still shows where it happened, and `verbose: true` returns every frame.
  - `lsp_diagnostics` answers a long list with all errors (up to 40) and up to 5 examples of each other code, plus `warnings_by_code`, instead of 40 near-identical warnings. The new `verbose: true` lists up to 200.

## 0.7.7
Reports that no longer hide problems, and much smaller responses for template errors and long warning lists.
- **Wrong or missing results (`anvil-mcp`, `anvil-lsp`):**
  - `lsp_diagnostics` could answer `complete: true` with no errors while rust-analyzer was still publishing `cargo check` results (files with many warnings). It now waits until the results stop arriving.
  - `cc_test` with `sanitizers: ["undefined"]` fails tests with undefined behaviour. UBSan only prints by default, so they counted as passed. `UBSAN_OPTIONS` in `env` still wins.
  - CMake warnings and unused `-D` variables, and `cargo:warning` lines from build scripts, are reported when the build succeeds.
  - Error and warning counts are real totals; they stopped at 60. `errors_omitted`, `warnings_omitted` and `warnings_by_code` describe what is not listed, and the sample covers every warning code.
  - `rust_cargo` test keeps name, message and location with `--nocapture`, `--test-threads=1` and `#[should_panic]`; names the test that crashed the process; says "no tests ran" when the filter matches nothing; and warns when Cargo stopped before the other test programs.
  - `cc_build` compiles `.c` files as C when mixed with C++, keeps the configured `build_type` when it is omitted, and no longer lists executables of removed targets.
  - `cc_lint` rejects a `build_dir` without `compile_commands.json`. lld 23's locked-output message is recognised.
- **`debug_run`:**
  - New `state` (`breakpoint`, `crashed`, `panicked`, `exited`, ...). Stepping is no longer reported as a crash, and invalid conditions, breakpoints that never stopped the program and commands that did not run are flagged.
  - Rust binaries stop at a panic, and `Vec`, `String` and `HashMap` show their contents. `variables` come from the first frame with user code (asserts, aborts, panics), and one large local no longer hides the others.
  - `program_output` holds what the program printed; `transcript` holds only the output of `commands`. Without `stdin` the program reads an empty input instead of hanging. Missing DLLs are named.
- **Smaller responses:** C++ template errors are reported once, at the line in your code, without the libc++ internals (a failed `std::sort` went from 23,400 to 1,500 characters). `lsp_diagnostics` drops duplicate hints and lists at most 40 items (600 warnings: 392,600 to 14,600). Long `run_program` output keeps both ends.
- **CI:** release binaries have a build provenance attestation (`gh attestation verify`).

## 0.7.6
Compiler quick fixes on the first `lsp_code_actions` call, and readable program output in `debug_run`.
- **MCP & LSP (`anvil-mcp`, `anvil-lsp`):**
  - `lsp_code_actions` waits (bounded) for current diagnostics, like `lsp_diagnostics`. On a cold rust-analyzer it answered before `cargo check` finished and left out the compiler's fixes (``remove this `mut` ``). If the check outlasts the wait, the response has `complete: false` and says to call again.
  - `debug_run` transcripts keep non-ASCII program output. LLDB's pseudoconsole decodes it with the OEM code page, so `é` came back as `├®`; its cursor escapes and padding are removed too.

## 0.7.5
`cargo clean` that works after `lsp_*` calls, and less noise in ASan, clippy and crate-cache responses.
- **MCP (`anvil-mcp`):**
  - `rust_cargo` gains `clean`, which first stops the workspace's rust-analyzer. Its proc-macro server keeps derive DLLs (`serde_derive-*.dll`) in `target` loaded, so `cargo clean` or deleting the project failed with `Access is denied (os error 5)` until the server had been idle for 10 minutes. If another process (an editor's rust-analyzer) holds the file, the warning names it.
  - `run_program` leaves out ASan's shadow-byte dump and legend (about half of a short report; `output_omitted` flags it, `verbose: true` restores it). They are removed before long output is cut, so the error and its stacks are no longer what gets lost. `cc_test` and `rust_cargo` test failures drop them too: the dump alone used up nearly the whole message budget.
  - `rust_cargo(cached_crates)` without `package` on a cache of over 100 crates returns the total and how to search, instead of an alphabetical slice that stopped at `c`.
  - Clippy diagnostics no longer carry the "for further information visit" link; the lint name is in `code`.

## 0.7.4
Offline mode per call, failure reports that keep the actual error, and Makefiles that need Unix tools.
- **MCP (`anvil-mcp`):**
  - `cc_build`/`cc_lint` attach a `hint:` note to `'<header>' file not found` for Windows headers that mingw-w64 lacks or keeps elsewhere: D3DKMT kernel-thunk headers (`d3dkmthk.h`, SDK/WDK-only; declare the structs locally, gdi32 exports the functions), WDK headers shipped under `<ddk/...>`, ATL/MFC/`comdef.h`, KMDF `<wdf.h>`, C++/WinRT and DXCore. The agent fixes the code instead of blaming the toolchain.
  - `rust_cargo` honours `ANVIL_OFFLINE` and proxy variables passed in `env`. They were read from the server's own environment only, so `env: {"ANVIL_OFFLINE": "1"}` still downloaded crates. Forced offline runs now say so instead of "crates.io is unreachable" (also in the `cargo` shim).
  - Long test failures (`cc_test`, `rust_cargo` test) keep the start and the end of the output instead of only the first 1,500 bytes, drop GoogleTest cases that passed and clip very long lines, so the failed assertion is no longer cut off. CTest statuses no longer carry the test duration.
  - `debug_run` keeps the first and last 12 frames of backtraces deeper than 40 (`frames_omitted` counts the rest; `verbose: true` returns all) and names crashes LLDB reports only by code, e.g. stack overflow.
  - `cc_lint` keeps the static-analyzer notes closest to the bug (`Memory is released`) instead of the first 8 branch notes.
  - Makefile builds that fail on a missing Unix tool (`touch`, `rm`...) re-run once with llvm-mingw's busybox on `PATH`. Makefiles written for `cmd` still run under `cmd`.
- **Skills:** `-fms-extensions` for `__try`/`#pragma comment(lib)`, nmake Makefiles, `bindgen` without `libclang.dll`, and vendored OpenSSL.

## 0.7.3
Fixes the release binary failing to start on a freshly installed Windows.
- **Build & CI:**
  - `anvil-windows-x86_64.exe` is now built with the stack Anvil ships (`llvm-mingw` + Rust `x86_64-pc-windows-gnullvm`) instead of MSVC. The 0.7.2 binary needed `VCRUNTIME140.dll` and did not start (`0xC0000135`) on PCs without the Visual C++ Redistributable.
  - CI fails when the release binary imports a DLL that a clean Windows does not ship.

## 0.7.2
Leaner compact MCP diagnostics, grouped `cc_format` reports, clearer `guide_read` guidance, and documentation/eval polish.
- **MCP (`anvil-mcp`):**
  - Removed redundant first-error/first-warning repetition from `summary` when structured `diagnostics` already carry the details, shrinking single-error responses by ~16–25%.
  - Collapsed repetitive `-Wclang-format-violations` entries into one summary entry per file in compact `cc_format(mode="check")` mode (`verbose: true` retains every individual violation).
  - Dropped self-duplicate `clang-analyzer` path notes that repeat the parent diagnostic's exact message and location, shortened same-file note locations to `(line:col)`, and tightened the default `no .clang-tidy found` warning (~42% smaller `cc_lint` responses).
  - Clarified in `guide_read` and server `INSTRUCTIONS` that built-in guides match the synced skills (skip if already loaded), and trimmed redundant parameter wording while keeping tool-selection hints intact.
- **Docs & Eval:**
  - Synced `README.md`, skills, and USB templates with 0.7.x and consolidated repository development rules in `AGENTS.md`.
  - Fixed argument matching and UTF-8 handling in the `eval/tool-selection` harness and removed obsolete artifacts.

## 0.7.1
Bug fixes and hardening across the MCP server, LSP bridge, agent adapters, Windows process/uninstall handling, and bundle/core file operations.
- **MCP (`anvil-mcp`):**
  - Direct `cc_build` now resolves output paths cleanly and creates missing parent directories before invoking the compiler.
  - Stale LSP client eviction is scheduled cleanly in the server loop instead of leaving idle servers lingering.
  - Tightened JSON-RPC ID and parameter schema validation, plus refined single-file busy/root checks.
- **LSP (`anvil-lsp`):**
  - Hardened symbol resolution with a language-aware lexer (C/C++ and Rust raw strings, char literals, comments) so `symbol` lookups prefer code tokens over strings and comments.
  - Language servers no longer hold the workspace directory as their working directory (avoiding Windows directory locks), and idle/stale clients are evicted via lease tracking.
  - Improved `compile_commands.json` change detection, quiescent diagnostics handling, and multi-step transactional `documentChanges` validation and rollback.
- **Agents, CLI & Shims (`anvil-agents`, `anvil-env`, `anvil-cli`):**
  - Updated the OpenCode adapter and `agents print-config --format opencode` to use the `mcp.servers` layout.
  - Uninstalled VS Code setups with leftover `~/.copilot/skills/` are no longer falsely detected, and previously recorded agents that have since vanished are pruned and stay silent in `doctor`.
  - Hardened Windows Job Object lifecycle for child processes and made Add/Remove Programs uninstall-entry cleanup match install paths case-insensitively and ignore trailing slashes.
- **Core & Bundles (`anvil-core`, `anvil-bundle`):**
  - Rejected Windows reserved device names (`CON`, `NUL`, etc.) and unsafe path components during archive/bundle operations, and validated `target_subdir` before writing in `bundle pack` with case-insensitive manifest upserts.
  - Added retry on transient Windows sharing/rename locks (`rename_with_retry`) and UTF-16 LE/BE BOM decoding when loading `manifest.json` and `state.json`.
- **Docs:** Documented the repository context budget and scoped agent workflow in `.kiro/steering/anvil-dev.md`.

## 0.7.0
Kiro CLI support, a hardening pass over bundles, shims, agent configs and the MCP/LSP servers, and an `uninstall` that keeps what is not its own.
- **Agents (`anvil-agents`, `anvil-cli`):**
  - New `kiro-cli` adapter. It is detected by `~/.kiro` (shared by the Kiro CLI and the Kiro IDE), registers the MCP server in `~/.kiro/settings/mcp.json` and installs skills in `~/.kiro/skills/<name>/SKILL.md`. Use `--only kiro-cli`.
  - **Breaking:** the `siliconflower` agent, the `SILICONFLOWER_DATA_DIR` variable and the flat `<name>.md` skill layout are removed. `--only siliconflower` is now an unknown agent.
  - A config that already has an MCP server named `anvil` running another program is never edited or removed: `agents detect` reports it and `agents setup` fails with the reason.
  - Rewrites keep the file's line endings and UTF-8 BOM. A config that is not UTF-8 (ANSI, UTF-16) is refused instead of being saved with replacement characters, and a failed write leaves no orphan backup.
  - `$CLAUDE_CONFIG_DIR`, `$OPENCODE_CONFIG_DIR` and `$KIRO_HOME` are honoured, and the Microsoft Store build of Claude Desktop is detected.
  - Copilot CLI entries get `type: "local"` and `tools: ["*"]`; a user's own `tools` list is kept.
  - `agents setup` and `agents remove` stop before touching any config when `state.json` cannot be read. `agents remove --dest` removes only that installation's entries and says why an entry was kept.
  - `--only ""` is an error instead of selecting every agent.
- **MCP (`anvil-mcp`):**
  - Messages are validated: a bad JSON-RPC envelope gets `-32600`, a line that is not UTF-8 gets a `-32700` parse error, and a leading BOM is ignored.
  - **Behaviour change:** an unknown tool, or `arguments` that are not an object, is a `-32602` protocol error instead of a tool result with `ok: false`.
  - Argument values are checked against the tool's schema (type, `enum`, `minimum`, array items): `"apply": "false"` is rejected instead of silently using the default. Out-of-range `timeout_secs` and `wait_ms` are still clamped and are now reported in `warnings`.
  - A panic in a tool or in the server loop becomes a `-32603` error and the session continues.
  - `ping`, `tools/list`, `prompts/*` and `resources/*` are answered while tool calls are queued. When the client closes stdin, running mutating calls are cancelled and queued ones are dropped; read-only calls are still answered.
  - `destructiveHint` is `true` for `rust_cargo`, `cc_lint`, `cc_format`, `lsp_rename` and `lsp_code_actions`. `anvil_doctor` with `smoke_test: true` waits behind other tool calls like a build.
  - The first tool call waits up to 2 s (was 250 ms) for the client's `roots/list` answer.
- **LSP (`anvil-lsp`):**
  - A dedicated thread writes to the language server, so a server that blocks while writing can no longer deadlock the bridge.
  - A server whose output stream ended is restarted instead of letting every request wait out its timeout.
  - Workspace edits check every file before anything is written, write through a temp file and put back the files already rewritten when a later step fails.
  - rust-analyzer: `lsp_diagnostics` returns early once the server has been idle for 2 s, and does not wait for a check on a file outside every Cargo package.
  - Files are opened with their on-disk letter case (`SRC\MAIN.RS` becomes `src\main.rs`), which rust-analyzer needs.
- **Install and uninstall (`anvil-cli`, `anvil-core`):**
  - **Behaviour change:** `uninstall` deletes only what Anvil created (`bin`, `toolchains`, `cargo-home`, `skills`, `backups`, `cache`, `state.json`) and keeps everything else in the install directory. It used to delete the whole directory.
  - Agent config backups survive `uninstall`: they are moved to `anvil-backups\<timestamp>\` next to the install directory.
  - Files still in use are deleted by a helper that retries for about two minutes.
  - `--dest` and `--from` accept a bare drive (`E:`) as the root of that drive.
- **Bundles (`anvil-core`, `anvil-bundle`):**
  - **Breaking for custom recipes:** `target_subdir` must be exactly `toolchains/<name>`, and bundles of one platform cannot share an id or a target directory. Any other target could delete a layout directory or another bundle on install.
  - The archive size is compared with `manifest.json` before decompression, so an interrupted copy fails at once.
  - Symlink targets are created with native separators. `bundle pack` refuses links that `install` would reject (junctions, links that escape the bundle).
  - `manifest.json`, `state.json`, `crates-projects.json` and recipe files accept a UTF-8 BOM; recipe files also load as UTF-16. A broken `crates-projects.json` is an error instead of being replaced by an empty list.
  - The offline crates merge repairs a truncated `.crate` file and refreshes older index cache files.
- **Shims (`anvil-env`):**
  - A shim and the tool it starts belong to one job: stopping the shim (an IDE's stop button, `Child::kill`) now also ends the tool and everything it started, instead of leaving an orphaned `cargo` holding the `target` lock.
  - Doctests for `--target x86_64-pc-windows-gnu` get the same linker handling as `rustc`.
  - `anvil env` and every `--json` output are pure ASCII, so a path with accents is no longer mangled by the console code page. `anvil env` moves `bin` to the front of `PATH` even when it is already listed.
  - Program output that is not UTF-8 is decoded with the system ANSI code page.
  - Cargo is not forced offline when an HTTP proxy is configured.
  - `doctor` warns when rustup's `.cargo\bin` comes before Anvil's `bin` on `PATH`.
  - `install --refresh` no longer aborts when another program holds a shim open; it reports that shim.
- **Docs, skills and CI:** README, `templates/AGENTS.md`, `templates/START_HERE.md`, `templates/install.ps1` and the `c-modern`, `cpp-modern` and `cmake-ninja-debug` skills match the behaviour above. CI builds the docs with `-D warnings`.

## 0.6.1
Repository cleanup for people and agents changing the code; tools, CLI and MCP responses behave as in 0.6.0.
- **Code layout (`anvil-mcp`):** `toolchain.rs` (3,867 lines) is now the `toolchain/` module, with one file per runner (`cargo`, `cached_crates`, `cc_build`, `cmake`, `cc_files`, `make`, `ctest`, `program`, `debug`, `lint`), the shared report in `report.rs` and post-build checks in `artifacts.rs` and `link.rs`. The public API is unchanged.
- **Tests:**
  - Tool counts compare against the new `anvil_mcp::tools::TOOL_COUNT` and skill counts against `anvil_agents::skills::embedded().len()`, so adding a tool changes one number and adding a skill changes none.
  - Tests that need installed toolchains find them like `anvil install` does (`ANVIL_HOME`, otherwise `%LOCALAPPDATA%\anvil`); the hardcoded `D:\anvil-home` fallback is gone.
  - With `ANVIL_REQUIRE_REAL=1` those tests fail instead of skipping when the toolchains are missing.
- **CI:** `actions/checkout@v7`, `actions/upload-artifact@v7` and `actions/download-artifact@v8`, which run on Node.js 24.
- **Docs:** the agent guide (`.kiro/steering/anvil-dev.md`) and README describe the new layout and test options.

## 0.6.0
MCP tool names and descriptions tuned for tool selection by AI agents, measured with a new eval (`eval/tool-selection`, 51 prompts x 3 runs on 6 models): 92.0% -> 97.6% correct tool + arguments, for about 7% more `tools/list` tokens.
- **Breaking renames (`anvil-mcp`):** agents and configs must use the new names; the old ones are gone (no aliases).
  | 0.5.x | 0.6.0 |
  | :--- | :--- |
  | `skill_list` | `guide_list` (payload key `skills` -> `guides`) |
  | `skill_read` | `guide_read` |
  | `cc_lint_format(tool: "clang-tidy")` | `cc_lint` |
  | `cc_lint_format(tool: "clang-format")` | `cc_format` |
- **`cc_lint` / `cc_format`:** `mode` (`check` or `fix`) is now required. Models asked to "reformat" or "fix" often omitted it and silently got a check.
- **`guide_read`:** `name` is an enum of the embedded guide names and the description gives each guide's topic; models used to guess `c-modern` for C++.
- **Error payloads:** `{ "ok": false }` results now repeat `error` in `summary`, so agents that read only `summary` (as on build/test reports) still see the reason.
- **Descriptions:** `run_program`/`debug_run`, `lsp_hover`/`lsp_type_definition`, `lsp_diagnostics`/`lsp_code_actions` and `cc_lint` now say when to use the tool instead of its neighbour.
- **Tests:** the `tools/list` size guard rises from 18,000 to 18,500 bytes; new checks for unique tool names, removed names, the `guide_read` enum, required `mode`, and a live `cc_format` check -> fix -> check round trip.
- **Docs & skills:** README, `templates/AGENTS.md`, MCP `instructions` and the `anvil-toolkit`, `c-modern` and `cpp-modern` skills use the new names.
## 0.5.4

MCP tool calls now fail fast with actionable errors on guessed parameter names and missing workspaces, instead of silently ignoring them or returning raw OS errors.

- **Argument validation (`anvil-mcp`):**
  - Parameters not declared in a tool's `inputSchema` are rejected with a suggestion and the valid names (``unknown parameter `breakpoint` (did you mean `breakpoints`?) for tool `debug_run`; valid parameters: program (required), ...``). Before, a guessed name such as `path` was ignored and `rust_cargo` ran on the default workspace. `null` values still count as absent.
  - An explicit `workspace` that does not exist, or is a file, is reported with its path on every tool, instead of `os error 267` from spawning the process there.
  - `rust_cargo` requires a `Cargo.toml` in the workspace or a parent directory (a crate subdirectory still works; skipped when `extra_args` has `--manifest-path`), mirroring the `CMakeLists.txt`/`Makefile` check of `cc_build`.
  - `breakpoints`, `commands`, `files` and `sanitizers` accept a single string as a one-item list; `args` and `extra_args` still require an array.
  - Behaviour change: undeclared keys that used to be ignored now fail, including `verbose` on tools that do not declare it and the undocumented `target`/`output` on `cc_test`.
- **Docs & skills:** README covers argument validation and the `--yes --json` mode for agents (confirmations fail fast with `--json` or a non-terminal stdin); the `anvil-toolkit` skill notes the parameter checks.

## 0.5.3

Five new AI agent adapters (including Gemini CLI), MCP roots, parallel read-only tool calls, first-class sanitizers and NASM win64 builds, richer LSP navigation, and fixes for stale clangd diagnostics and progress ordering.

- **New agent adapters (`anvil-agents`, `anvil-cli`, `anvil-env`):**
  - Added Cursor (`~/.cursor`), VS Code / GitHub Copilot (`%APPDATA%\Code\User\mcp.json` with `servers` + `type: "stdio"`, `~/.copilot`), Gemini CLI (`~/.gemini/settings.json`, `~/.gemini/skills`), Windsurf (`~/.codeium/windsurf`) and OpenCode (`~/.config/opencode/opencode.json` with `mcp` + `type: "local"`) to `anvil agents detect|setup|remove`, `install` and `doctor`.
  - Gemini CLI is detected by `settings.json`/`skills` only, so a bare `~/.gemini` shared with Antigravity never triggers it; `$COPILOT_HOME` and `$XDG_CONFIG_HOME` are honoured.
  - `anvil agents print-config --format vscode|opencode` prints snippets in those layouts.
- **MCP protocol (`anvil-mcp`):**
  - Read-only `tools/call` requests run concurrently (up to 8) behind a FIFO barrier for mutating calls; negotiates the latest supported protocol (`2025-06-18`).
  - Supports `roots/list` and `notifications/roots/list_changed`; client roots drive workspace resolution and the LSP pool.
  - Stricter argument validation (`string_vec_checked`, `env_map_checked`) and `null` `arguments` handling.
  - Pending `notifications/progress` are flushed before a call's response, so no progress arrives after its result (MCP spec).
- **Build, test & debug tools (`anvil-mcp`):**
  - `cc_build`: direct NASM win64 assembly (standalone, mixed with C/C++, and `-c`), Makefile projects via `mingw32-make`, and `sanitizers` (`address`, `undefined`) routed to `build-san/` with a clean cache reset.
  - `env` maps on `rust_cargo`, `cc_build`, `cc_test`, `run_program` and `debug_run`; `rust_cargo` gains `clippy_fix` and `cached_crates`.
  - `debug_run`: `stdin`, breakpoint `ignore N` / `if expr` modifiers, LLDB argument quoting fix, and `unresolved_breakpoints` (pending breakpoints that later resolve, e.g. in a DLL, are no longer reported).
  - `cc_lint_format`: `timeout_secs`, workspace near the file, and a relative `build_dir` is now resolved against the project instead of the file's folder.
  - CMake sanitizer builds: per-config `CMAKE_<LANG>_FLAGS_*` in `extra_args` no longer drop the `-fsanitize=` compile flags; an explicit `CMAKE_<LANG>_FLAGS` without them adds a warning.
- **LSP bridge (`anvil-lsp`):**
  - New `lsp_implementation`, `lsp_type_definition` and `lsp_call_hierarchy` (external stdlib/deps filtered); symbol/occurrence lookup on a line, source snippets on locations, batch `lsp_diagnostics(files)`.
  - Resyncs other open documents, closes deleted files, reloads `Cargo.toml` manifests, rescans C/C++ headers, refreshes clangd when `compile_commands.json` changes, and sets `CARGO_NET_OFFLINE` for rust-analyzer.
  - clangd diagnostics only accept a publish for the document's current version: a hover/references/rename that reopened the file no longer makes `lsp_diagnostics` return the empty `didClose` list as complete.
  - `$/cancelRequest` is sent on cancellation and on timeout; `Disconnected` errors include the server's stderr tail.
  - C/C++ root discovery recognises `Makefile` projects and compile databases in `build-san/`, `out/build/`, `build-debug/` and similar; the per-request header scan is bounded and skips hidden folders and `AppData`.
- **Docs & skills:** README, `templates/AGENTS.md` and the built-in skills cover the new agents and tools; rustdoc intra-doc links fixed.

## 0.5.2

Leaner MCP payloads and skills for AI agents, faster incremental CMake builds, `cargo doc` diagnostics, and Windows metadata/registration polish.

- **Leaner MCP payloads (`anvil-mcp`, `anvil-lsp`):**
  - `ToolchainRunReport` omits empty/zero fields (`diagnostics`, `error_count`, `warning_count`) and drops `command`/`cwd` unless `verbose: true` or a failure has no structured diagnostics (~64% smaller clean build responses).
  - Diagnostic parsers (`parse_cargo_json_diagnostics`, `parse_clang_diagnostics`) never evict errors when `MAX_DIAGNOSTICS` is filled by warnings; when errors are present and `!verbose`, errors are sorted first and secondary warnings are capped (`warnings_omitted`).
  - `debug_run` omits redundant raw LLDB `transcript` when `backtrace` is parsed and no custom `commands` were requested (`transcript_omitted: true`; `verbose: true` restores it).
  - `lsp_rename` omits individual `edits` after `apply: true` unless `verbose: true` (previews with `apply: false` still include them); `lsp_code_actions` omits the apply hint when no actions are available.
- **Faster CMake builds & richer build outputs (`anvil-mcp`):**
  - `cc_build` skips `cmake configure` when `build.ninja` + `CMakeCache.txt` already match `workspace`, `build_type`, `static_link`, and empty `extra_args` (pass `reconfigure: true` to force).
  - `rust_cargo(build)` and CMake `cc_build` return built executable paths in `output` (single binary) or `executables` (multiple binaries).
  - Added `action: "doc"` (`--no-deps`, structured rustdoc diagnostics) to `rust_cargo` and fixed `-p <package>` forwarding for `fmt` / `fmt_check`.
  - Exposed `verbose` in `run_program` and `lsp_rename` schemas, `reconfigure` in `cc_build`/`cc_test`, and preserved relative/full paths in LLDB `breakpoint_command` to disambiguate duplicate basenames.
- **Trimmed skills & `INSTRUCTIONS` (`skills/`, `anvil-mcp`):**
  - Trimmed all 5 built-in skills by ~41% (31 KB -> 18.4 KB) to focus on Anvil/Windows gotchas and MCP-first workflows without generic language tutorials or schema duplication.
  - Updated MCP `INSTRUCTIONS` to guide agents to use `grep`/`rg` for plain text searches and reserve `lsp_*` for semantic operations.
- **Windows metadata & installer registration:** embedded 1155dosilicon executable metadata and Windows Programs and Features registry integration.

## 0.5.1

NASM 3.02 in `build-tools`, Rust macro expansion via `lsp_hover`, and security/stability hardening across bundle repacking, shim dispatch, LSP, and MCP.

- **NASM 3.02 (`build-tools` bundle & shim):** added official NASM 3.02 (`nasm-3.02-win64.zip`, pinned SHA-256) to the `build-tools` bundle via a new `StripTopDirIntoBin` repack layout, with `nasm` registered in `MANAGED_TOOLS` and documented in `README.md` and `skills/anvil-toolkit.md`.
- **Rust macro expansion in MCP (`lsp_hover`):** added `expand_macro: true` to `lsp_hover` (calling `rust-analyzer/expandMacro`), failing fast on non-Rust files without spawning `clangd`, truncating oversized expansions cleanly at UTF-8 boundaries (`MAX_MACRO_EXPANSION_BYTES`, full output with `verbose: true`), and exposing `verbose` in `lsp_hover`'s tool schema.
- **Archive/repack & bundle hardening (`anvil-bundle`, `anvil-core`):**
  - `repack::map_entry_path` and `append_tar`/`append_zip` now reject path traversal (`..`), absolute paths, drive prefixes, `:` (NTFS ADS), and escaping/unsafe symlinks instead of silently stripping or skipping them, and preserve zip symlinks safely.
  - `pack_bundle` and `sync_usb` validate bundle IDs, archive names, `target_subdir`, and recipe URLs before writing to disk; `stream_repack_to_tar_zst` replaces existing bundles atomically with retry instead of deleting the target first; `download_artifact` restricts `curl` redirect protocols (`--proto`/`--proto-redir`) and avoids `.part` filename collisions.
  - `anvil-core` archive extraction rejects empty symlink targets and hard links targeting symlinks, and verifies canonical containment in the copy fallback.
- **Shim dispatch & Windows env fixes (`anvil-env`):**
  - `rustc_crt_static_args` now matches `-C target-feature=...crt-static` options specifically rather than matching substrings anywhere in arguments (preventing paths containing `crt-static` from dropping `+crt-static`).
  - `rustup` routing and environment stripping use case- and separator-insensitive Windows path comparisons; `net` cache expires future-dated entries after clock rollbacks; `defender_exclusion_hint` quotes paths with `ps_quote` (covering typographic PowerShell single quotes).
- **LSP bridge hardening & concurrency (`anvil-lsp`):**
  - `EditPolicy` refuses deleting/renaming workspace roots themselves, fails closed on dangling symlinks (preventing writes outside the workspace through unresolvable links), and pre-checks rename collisions before mutating files.
  - `LspPool` normalizes Windows workspace keys (case/separators) so different path spellings share one language server instance, and handles concurrent cold starts without killing an active server.
  - `LspClient::diagnostics` and `wait_ready` wake immediately with `Disconnected` if the language server crashes instead of stalling until timeout; LSP 0-based coordinates saturate safely on `u32::MAX` sentinels; forced shutdown kills the server process tree idempotently; URI conversion fixes drive-relative paths, case-insensitive `localhost`, and `%00` rejection.
- **MCP server fixes (`anvil-mcp`):**
  - Fixed a UTF-8 char-boundary panic in `filelock::strip_error_suffix` on non-ASCII paths.
  - `u32_arg` rejects values above `u32::MAX` instead of wrapping to 0; `lsp_code_actions` prevents inverted single-line ranges; `truncate_expansion` avoids collapsing output to 0 bytes on a leading newline.
  - Escaped quotes/backslashes and stripped newlines in LLDB `breakpoint_command`; rejected path traversal in PE import DLL lookups; honored queued `notifications/cancelled` before launching queued tool calls and bounded incoming stdio lines to 64 MiB.

## 0.5.0

Windows diagnostics, PE/COFF surgical checks, embedded application manifest, 8 extra LLVM shims, in-place refresh, and leaner MCP/LSP ergonomics for AI agents.

- **Windows application manifest (`anvil.exe`):** `crates/anvil-cli/build.rs` embeds `anvil.manifest` (`longPathAware=true`, UTF-8 `activeCodePage`, `asInvoker`) as a pure-Rust COFF `.rsrc` resource with zero external tool dependencies (`rc.exe`/`mt.exe`/`windres` not required across MSVC, `gnullvm`, and `gnu` linkers).
- **8 extra shims from the bundled `llvm-mingw` toolchain (0 KB added to bundles):** `mingw32-make`, `gendef`, `llvm-lib`, `llvm-dlltool`, `llvm-cov`, `llvm-profdata`, `llvm-objcopy`, and `llvm-cxxfilt`, with proper `anvil doctor` version/help probes.
- **Windows host environment checks in `anvil doctor`:** new `windows` report block checking `LongPathsEnabled`, Developer Mode, free disk space on the `ANVIL_HOME` volume, `PATH` conflicts (tools shadowing `ANVIL_HOME\bin`, GNU coreutils `usr\bin\link.exe`, competing `gcc.exe`), plus an actionable Windows Defender exclusion hint when smoke tests hit `Access is denied` or run anomalously slow.
- **Surgical PE/COFF & linker diagnostics (`anvil-mcp`):**
  - Detects mixed `msvcrt.dll` + UCRT (`ucrtbase.dll` / `api-ms-win-crt-*`) dependencies in built executables and non-system DLLs (`cc_build`, `rust_cargo build`, and failed `run_program`).
  - Inspects `.lib`/`.a`/`.obj`/`.o` inputs after link failures to flag 32-bit x86 / foreign architectures, MSVC `/GL` LTCG archives, and MSVC static CRT `.drectve` directives (`LIBCMT`, `OLDNAMES`, `MSVCPRT`, etc.).
  - Attaches actionable Windows hints to `ld.lld` and `rustc` linker errors (MSVC C++ `?...@...` name mangling, `/GS` security cookies, `_gnu_exception_handler`, CRT mismatches, `___chkstk_ms`, and locked outputs).
- **Locked output detection & transient retry (`rstrtmgr.dll`):** on linker `Permission denied` / `Access is denied`, queries Windows Restart Manager to name the exact locking process and PID; when no user process holds the file (typical transient Windows Defender lock), waits 250 ms and retries once automatically.
- **In-place upgrades without a USB drive:** `anvil install --refresh` updates `bin\anvil.exe`, recreates all shims, reapplies toolchain defaults, and syncs skills/agents against an existing installation without needing `manifest.json`.
- **Leaner, bug-free MCP & LSP calls:**
  - Fixed all 7 `lsp_*` tools to resolve relative `file` paths against the workspace (matching `cc_build` / `run_program`).
  - `cc_lint_format` now accepts `file` (singular) as well as `files`; `lsp_symbols({})` returns a clear usage error when neither `file` nor `query` is provided.
  - Trimmed `initialize` instructions (-37%) and `tools/list` schemas (-33%) to save prompt tokens on every agent turn.

## 0.4.1

- **Direct `rustc` and `RUSTFLAGS` builds for `x86_64-pc-windows-gnu`:** the `rustc` shim now injects `-C link-self-contained=yes` when compiling for `*-windows-gnu` (unless the caller already sets `link-self-contained`). Previously, only `CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS` carried it, so direct `rustc --target x86_64-pc-windows-gnu` invocations and Cargo builds with `RUSTFLAGS` set failed with `ld: cannot find crt2.o` / `-lmsvcrt` because `gnu_self_contained_bin` on `PATH` caused `rustc` to disable self-contained linking. `anvil doctor --smoke-test` now reuses the same helper as the shim so the two cannot drift.
- **Self-hosted workspace tests on `gnullvm`:** integration test helpers (`anvil-cli`, `anvil-lsp`, `anvil-mcp`) gated `-C link-self-contained=yes` on `cfg!(target_env = "gnu")`, which also matches `x86_64-pc-windows-gnullvm` (`target_abi = "llvm"`) and mixed Rust's `self-contained/crt2.o` with `llvm-mingw`'s `libmingw32.a` (`undefined symbol: _gnu_exception_handler`). Narrowed the guard to `not(target_abi = "llvm")` so `cargo test --workspace` passes under Anvil's own `gnullvm` toolchain.
- **Docs and CLI/MCP help:** updated `anvil doctor --smoke-test` descriptions (CLI `--help`, MCP `anvil_doctor` schema, and `README.md`) to reflect all 7 smoke cases (`c`, `c++` standalone without `-static`, `rust`, `rust+c`, `rust-raw-dylib`, `rust-gnu`, `rust-gnullvm`), and documented the `rustc` shim's `link-self-contained=yes` behavior in the `rust-systems` skill.

## 0.4.0

Toolchain interoperability release, from an external compatibility matrix (Rust + C/C++ via `cc`, MSVC DLLs and static libraries, CMake deliverables, drivers, LSP, process control) that found 16 problems while `anvil doctor --smoke-test` still reported `healthy`.

**Breaking:** Rust's host and default target is now `x86_64-pc-windows-gnullvm` (the `rust` bundle must be re-synced and reinstalled), and Anvil's `clang++` links libc++/libunwind statically everywhere.

- **One C runtime for Rust and C/C++:** the `rust` bundle ships the official `x86_64-pc-windows-gnullvm` host toolchain (rustc, cargo, clippy, rustfmt, rust-analyzer), linked by llvm-mingw against UCRT like Anvil's `clang`. With the old `x86_64-pc-windows-gnu` default, Rust linked `msvcrt.dll` while C built by the `cc` crate targeted UCRT: `stat`, `fstat`, `mbrtowc`, `mbrtoc16`, `_dupenv_s`, `timespec_get` and `at_quick_exit` did not link, `strtod("0x1p-3")` and `strtod("inf")` silently returned 0, and freeing memory allocated by an MSVC `/MD` DLL crashed (heap corruption). `cargo build` output stays in `target\debug|release`. The `gnu` target remains installed for `--target x86_64-pc-windows-gnu` (with its self-contained MinGW and the binutils `dlltool`), and the `rustc` shim strips `llvm\bin` from `PATH` only for that target.
- **Standalone Rust binaries:** direct `rustc` builds for gnullvm get `-C target-feature=+crt-static` from the shim (Cargo already got it), so no `libunwind.dll` is needed.
- **Rust + C++ through `cc`/`cxx`:** `CXXSTDLIB_x86_64_pc_windows_gnullvm=static:-bundle=c++` links libc++ statically (it failed with `cannot find -lc++` on gnu and needed `libc++.dll` on gnullvm). A user-set `CXXSTDLIB` wins.
- **Standalone C++ everywhere:** `anvil install` writes `toolchains\llvm\bin\clang++.cfg` (`-static-libstdc++ -static-libgcc`), so `.exe`/`.dll` files from plain `cmake`, `clang++` in a terminal, the `cc` crate or the MCP tools no longer need `libc++.dll`/`libunwind.dll` (they failed with 0xC0000135 outside Anvil while CTest passed inside it). Config-file options cause no "unused argument" warnings on `-c -Werror`; ASan builds keep working (only the ASan runtime DLL is needed). Opt out per command with `--no-default-config --config=x86_64-w64-windows-gnu.cfg`; `cc_build` does that for single-file C++ with `static_link: false`.
- **PE checksum on every link:** Anvil's `clang.cfg`/`clang++.cfg` pass `-Wl,-Xlink=-release` (MSVC's `/RELEASE`); lld left `CheckSum = 0`, which Windows rejects for drivers and boot-time DLLs.
- **Windows 10 headers by default:** `anvil install` sets the default `_WIN32_WINNT` in llvm-mingw's `_mingw.h` to `0x0A00` (llvm-mingw: `0x601`, Windows 7), so `CreatePseudoConsole`, `GetSystemCpuSetInformation` and other Windows 10 APIs are declared. A `-D_WIN32_WINNT=...` or `#define` before `<windows.h>` still wins. `anvil doctor` warns when either file is missing or was reset.
- **rustup coexistence:** `ANVIL_HOME\bin` comes first on `PATH`, so `cargo +stable` failed with "no such command" and `rust-toolchain.toml` was silently ignored. The `cargo`/`rustc`/`rustdoc`/`rustfmt`/`rust-analyzer`/clippy shims now hand `+toolchain` and projects with a `rust-toolchain(.toml)` (or `RUSTUP_TOOLCHAIN`) to rustup's proxies when rustup is installed, with Anvil's variables removed from their environment (`ANVIL_IGNORE_RUST_TOOLCHAIN=1` keeps Anvil's toolchain; nested calls inside an Anvil build never switch; rust-analyzer follows only `+toolchain`, since rustup's default profile does not install it). Without rustup, `+stable` runs Anvil's toolchain and other `+toolchain` names fail with a clear message. `rust_cargo` warns when it ignores a toolchain file; `anvil doctor` reports a detected rustup.
- **`cargo install` binaries are found:** the installer appends `ANVIL_HOME\cargo-home\bin` to the user `Path` (after existing entries; removed on uninstall).
- **`lsp_rename` on C/C++ never writes a partial rename:** right after a project was opened, clangd answered from an unfinished background index and the rename covered 1 of 3 files with `ok: true` (and `apply: true` broke the code). Cross-file queries (rename, references) now open the file, wait for clangd's index to start and finish, and a rename that may still be incomplete returns `complete: false` with the planned edits without writing anything. New real-clangd test with a cross-file C rename.
- **LSP edits stay in the project:** workspace edits (rename, code actions, and `workspace/applyEdit` requests pushed by the server) are refused - before anything is written - when a file to edit, create, rename or delete lies outside the server's project, its Git work tree, the default workspace or the directory of the file being worked on (`..` and links resolved). Server-initiated edits may no longer delete non-empty directories recursively.
- **`run_program` (and every build) kills orphans on timeout:** processes run in a Job Object, which is terminated on timeout or cancellation; `taskkill /T` only reached descendants whose parent was still alive, so orphaned grandchildren piled up in agent loops. Processes a program leaves running after a normal exit are kept.
- **`cc_build` keeps `-g` with `-O` flags:** any `-O` in `extra_args` used to drop the default `-g`, so ASan and LLDB showed `main (exe+0x14ad)` without lines. Only an explicit `-g*` or `-s` / `--strip-all` turns it off.
- **UBSan findings reach `run_program`'s summary:** UBSan reports and keeps going (exit code 0), and the summary only said `program exited with code 0`. It now says `program exited with code 0 but reported: UndefinedBehaviorSanitizer: file:line:col: runtime error: ... (+N more)`; an ASan report still takes precedence.
- **More shims:** `llvm-readobj`, `llvm-pdbutil`, `llvm-rc` and `llvm-symbolizer`.
- **`anvil doctor --smoke-test` catches these regressions:** C++ is built without `-static` (the toolchain default must be standalone), a new Rust + C case links a C object using `stat`/`strtod` into Rust and checks the results, and the `gnu` target gets its own case; every program still runs with a clean system `PATH`.
- **Docs and skills:** rust-systems (gnullvm default, CRT rules for the gnu target, rustup, MSVC static libraries), c-modern (`_WIN32_WINNT`, `%Lf` with 80-bit `long double`, OpenMP's `libomp.dll`, Git Bash path mangling, long paths, a WDM driver recipe with `-Wl,-Xlink=-release` for the PE checksum, `-mno-stack-arg-probe`, no AVX, `ExAllocatePool2` missing), cpp-modern (static libc++ default, no tzdb in libc++), cmake-ninja-debug and anvil-toolkit.

## 0.3.6

- **LSP: files saved with a UTF-8 BOM** (Notepad, PowerShell 5.1 `Set-Content -Encoding utf8`) no longer get a bogus `Syntax Error: expected an item` at 1:1 from rust-analyzer: documents are synced without the BOM, as editors do, and workspace edits (`lsp_rename`, `lsp_code_actions`) are applied relative to the text after it while keeping the BOM on disk. Found while verifying 0.3.5 end to end through the installed MCP server.

## 0.3.5

Security audit and hardening release.

- **Verified upstream downloads (`anvil bundle sync`):** every artifact of the built-in recipe is now pinned to the SHA-256 its upstream publishes (static.rust-lang.org `.sha256` files, CMake's `SHA-256.txt`, GitHub release asset digests for llvm-mingw and Ninja). Before, all of them had `sha256: None`, so a tampered or corrupted download was packed onto the drive (and later installed) unnoticed. A recipe artifact without `sha256` now prints a warning, and a test fails if a version bump leaves a built-in artifact unpinned.
- **Custom recipes (`--recipe`) are validated:** an artifact `filename` or `archive_name` such as `..\..\AppData\...\Startup\x.exe` could write a download outside the cache directory or the drive. Recipes are now rejected unless `id`, `filename` and `archive_name` are plain file names, `target_subdir` stays inside `ANVIL_HOME`, URLs are http(s), `sha256` values are 64 hex characters and crate names, versions, features and targets cannot inject TOML into the crate-fetch manifests.
- **Bounded process output:** stdout/stderr of builds, tests and `run_program` were buffered without limit, so a program printing in a loop until its timeout could exhaust the MCP server's memory. Each stream now keeps its first and last 16 MiB (the middle is replaced by an `...[anvil: N bytes of output omitted]...` marker); progress ticks read only the tail instead of copying the whole buffer every 2 s.
- **LSP bridge hardening:** messages larger than 256 MiB are skipped (framing kept) instead of being allocated up front, which aborted the process on a bogus `Content-Length`; workspace-edit `delete` operations honour `options.recursive` (a non-recursive delete of a non-empty directory is refused before any file is touched, and links are removed without following them); past-the-end positions clamp before the `\r` of CRLF lines.
- **MCP stdio:** a line that is not valid UTF-8 gets a JSON-RPC parse error (`-32700`) instead of ending the whole session.
- **Shell quoting:** `anvil env` (PowerShell) also doubles the typographic single quotes `‘ ’ ‚ ‛`, which PowerShell treats as string delimiters (a path like `C:\Users\O’Brien` could break out of the literal). The delayed clean-up of `anvil uninstall` passes the directory to `cmd.exe` (from `System32`, not `%ComSpec%`) through an environment variable, with delayed expansion off, so a name containing `%VAR%` or `!x!` can no longer expand into a different directory to delete.
- **`bundle init-usb --win-exe`** updates `anvil_version` in an existing `manifest.json` to the version of the copied `anvil.exe` (it used to keep the old one).
- **Tests:** the `real_*` LSP tests call again while a cold rust-analyzer is still loading (as agents are told to), so `cargo test --workspace` no longer fails on a busy machine.

## 0.3.4

Reliability, dispatch, bundle-packing, and documentation fixes.

- **Bundle tool detection for `dlltool`:** `anvil bundle sync` and `anvil bundle pack` now detect `dlltool` exclusively from the `rust` bundle's self-contained MinGW binutils path (`lib/rustlib/x86_64-pc-windows-gnu/bin/self-contained/dlltool.exe`) instead of `llvm`'s `bin/dlltool.exe` (`llvm-dlltool`), preventing missing-shim warnings on `install --only llvm` and accurately recording `dlltool` on `rust` bundles.
- **Safer `rustc` and `dlltool` shim dispatch:**
  - `rustc` now checks `--target` specifically for `gnullvm` instead of matching any argument containing `"gnullvm"`, avoiding false positives when source paths or crate names include `"gnullvm"`, and skips injecting binutils `-C dlltool=` when targeting `gnullvm`.
  - `dlltool` shim now leaves arguments untouched when the caller specifies `-S`/`--as` (or when `llvm-mingw`'s assembler is absent) and supports `--as-flags=<flags>`.
  - `ToolEnv` now preserves user-supplied `CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS` while keeping `-C link-self-contained=yes` active unless explicitly overridden.
- **Dual-stack offline detection:** `probe_crates_io` now tries IPv4 addresses before IPv6 across multiple resolved addresses within the probe timeout instead of failing on a single unreachable IPv6 record.
- **Live-upgrade shim rollback and cleanup:** `install_binary` restores the previous binary and removes staging files if replacement fails, and shim upgrades now clean up stale `.old` / `.old-<pid>` files from previous live upgrades.
- **Hardened archive extraction & state persistence:** `check_symlink_target` rejects `:` (Windows ADS / drive-relative paths) in symlink target components; `InstallState::save` retries transient `PermissionDenied` renames and cleans up temporary files on failure.
- **LSP & MCP fixes:**
  - `anvil-lsp` orders zero-length insertions before non-empty replacements at the same start position regardless of server order.
  - `anvil-mcp` PE import parsing validates file-backed raw section bounds (`raw_ptr != 0` and `raw_size`), `cc_build` avoids duplicating `-o` when supplied via `extra_args` (and reports the right `output` path), and `cc_lint_format` (`clang-tidy`) auto-detects `out/build/` and `cmake-build-debug/` alongside `build/`.
- **CLI, hygiene & docs:** aligned the `rust-raw-dylib` column in `anvil doctor --smoke-test`, removed dead `winpath::dedup_path`, moved `tempfile` in `anvil-bundle` to `[dev-dependencies]`, synced `skills/anvil-toolkit.md`, `templates/AGENTS.md`, and `README.md`, and updated CI GitHub Release notes to clear English sourced from `CHANGELOG.md`.

## 0.3.3

Correções do teste ponta a ponta do MCP.

- **`cc_lint_format` com clang-tidy funciona sem `.clang-tidy`.** Antes parava com `Error: no checks enabled.` e devolvia o `--help` inteiro. Agora usa checks padrão (`clang-analyzer-*`, `bugprone-*`, `performance-*`, `portability-*`, sem os que reclamam de código idiomático) e avisa em `warnings`; com um `.clang-tidy` no projeto, ele vale. Sem `build_dir`, acha sozinho `build/compile_commands.json`; roda com `--quiet`.
- **Falhas sem diagnóstico estruturado trazem a linha de erro no `summary`** (por exemplo `clang-tidy check failed (exit code 1): Error: ...`).
- **`lsp_symbols` (busca no workspace):** resultados do projeto primeiro e nomes exatos antes; os de fora do workspace (headers da libc++, dependências) ficam de fora quando o projeto tem resultados (`external_omitted` + `note`; `include_external: true` lista tudo). Máximo de 50. Com o clangd recém-iniciado a busca vinha vazia, porque ele só carrega o `compile_commands.json` e indexa quando um arquivo é aberto: agora o Anvil abre o primeiro fonte do banco de compilação e espera a indexação.
- **`rust_cargo action=fmt_check`:** um diagnóstico por trecho mal formatado (arquivo, linha e diff em `notes`), sem códigos de cor ANSI (`--color=never`) e sem o prefixo `\\?\` nos caminhos.
- **`run_program` diz qual DLL faltou** (`missing_dlls`, lido da tabela de imports do PE, incluindo dependências de DLLs) e, quando a DLL está nos toolchains do Anvil, sugere `anvil_env: true`. Com sanitizers, o `summary` traz a linha `SUMMARY:` do ASan/UBSan.
- **`cc_build` avisa quando o `.exe` não é standalone** (ASan, `libc++.dll`, DLLs fora do diretório), tanto em arquivos soltos quanto em projetos CMake.

## 0.3.2

- MCP: `truncated: true` não aparece mais em builds com sucesso, onde a saída bruta fica de fora por padrão e a marcação confundia agentes. Agora `truncated` significa só "saída cortada", e o campo novo `output_omitted: true` indica uma falha cuja saída bruta ficou de fora porque `diagnostics`/`tests` já a explicam (`verbose: true` traz de volta).

## 0.3.1

Documentação completa da 0.3.0 e limpeza de código.

- README: arquitetura com o bundle `crates` e o `cargo-home`, estrutura do workspace atualizada, `bundle sync --crates-project` na referência da CLI, licenças do MinGW/binutils e dos crates, nota sobre `--target-dir` nos testes `real_*`.
- `START_HERE.md`, `AGENTS.md` e skill `cmake-ninja-debug`: crates offline, CMake 4 (`CMAKE_POLICY_VERSION_MINIMUM`), `-Wall -Wextra` semeado pelo `cc_build` e `cc_test`.
- Código morto removido: `HashingReader::bytes_read`, `Platform::is_windows` (resto do suporte Linux), `ToolRegistry::with_lsp_pool`, `LspPool::with_ready_wait`, parâmetro sem uso de `LspClient::diagnostics`, reexportações redundantes de `anvil_mcp::toolchain` e helpers duplicados.

## 0.3.0

MCP pensado para agentes: respostas que dizem o que corrigir, ciclo completo (build → teste → execução → depuração) e nada de "0 erros" falso.

- **Diagnósticos completos.** Rust: `label` do span principal, `notes` (help/note) e `fixes` com a substituição exata sugerida pelo rustc. C/C++: notas, fix-its do Clang (`-fdiagnostics-parseable-fixits`) como `fixes`, flag do warning em `code` (`-Wunused-variable`), erros do **linker** (`ld.lld: undefined symbol`), do driver e do **CMake** como diagnósticos. Caminhos sempre absolutos no formato do Windows.
- **`summary` em toda resposta de build/teste**, `error_count`/`warning_count`, e saída bruta omitida quando os diagnósticos já explicam (`verbose: true` mostra tudo). JSON compacto (antes era pretty-print). `anvil_doctor` resumido (~600 bytes em vez de ~15 KB; `verbose: true` para o relatório completo).
- **Testes estruturados.** `rust_cargo test` devolve `tests` (passed/failed/ignored e falhas com mensagem do panic, arquivo, linha e saída impressa). Nova tool **`cc_test`** (compila + CTest).
- **Novas tools `run_program`** (args, stdin, timeout, crash do Windows decodificado) **e `debug_run`** (LLDB batch: breakpoints, `stop_reason`, backtrace parseado, variáveis).
- **`cc_build`**: `files: [...]` compila e linka vários arquivos sem CMake; o diretório de trabalho padrão passa a ser o do arquivo; `-g` por padrão; builds CMake novos recebem `-Wall -Wextra` (via `CMAKE_<LANG>_FLAGS_INIT`, sem sobrescrever flags já em cache ou passadas pelo usuário); `output` aponta o `.exe` gerado.
- **LSP sem falso negativo.** O rust-analyzer agora informa prontidão (`experimental/serverStatus`); hover/definition/references esperam o servidor carregar (até 15 s) e as respostas marcam `indexing` enquanto isso. `lsp_diagnostics` devolve `complete: false` quando a espera acabou antes da análise; a espera padrão de C/C++ subiu para 8 s (retorna assim que o clangd publica). Diagnósticos trazem `related` e os títulos das correções do clangd em `fixes`.
- **Novas tools `lsp_rename`** (rename semântico em todos os arquivos, com prévia) **e `lsp_code_actions`** (lista e aplica quick fixes/assists, incluindo `codeAction/resolve`, `workspace/executeCommand` e `workspace/applyEdit`). Edições aplicadas em coordenadas UTF-16 corretas.
- **Protocolo MCP**: `annotations` em todas as tools, cancelamento (`notifications/cancelled` mata a árvore de processos), progresso (`notifications/progress`), skills expostas como `prompts` e `resources`, e `instructions` com o fluxo recomendado.
- **Toolchains atualizados:** Rust 1.85.1 → **1.100.1**, llvm-mingw 20250305 (LLVM 20.1) → **20261117 (LLVM 23.1.6)**, CMake 3.31.6 → **4.5.0**, Ninja 1.12.1 → **1.13.2**. Projetos que exigem Rust ≥ 1.87/1.89 (eframe 0.37, `rust-version = "1.89"`) passam a compilar. Atenção em C++: a libc++ 22+ não inclui mais headers transitivamente (inclua `<vector>`, `<string>`... explicitamente; paliativo: `-D_LIBCPP_KEEP_TRANSITIVE_INCLUDES_LLVM23`).
- **Crates offline (novo bundle `crates`):** cache do Cargo pré-populado com ~60 crates populares e as versões exatas do `Cargo.lock` dos projetos registrados (`anvil bundle sync --crates-project <dir>`, lista salva em `crates-projects.json` no pendrive). Gerado com o próprio Cargo do pendrive; o `install` mescla no `ANVIL_HOME\cargo-home` sem sobrescrever o que já existe.
- **Modo offline automático:** sem acesso a crates.io (sondagem DNS+TCP com cache de 60 s), o shim `cargo` e o MCP `rust_cargo` rodam com `CARGO_NET_OFFLINE=true`; o `rust_cargo` também repete offline quando o download falha por erro de rede. `ANVIL_OFFLINE=1/0` força ou desliga; `--offline`/`CARGO_NET_OFFLINE` explícitos sempre vencem.
- **CMake 4 e projetos antigos:** `CMAKE_POLICY_VERSION_MINIMUM=3.5` por padrão (se não definido), para `cmake_minimum_required(VERSION <3.5)` continuar configurando.
- **Correção: crates com `raw-dylib` não compilavam** (`windows-sys` >= 0.60, puxado por boa parte do ecossistema): `error: Error calling dlltool 'dlltool.exe': program not found`. O shim do `rustc` agora passa `-C dlltool=ANVIL_HOME\bin\dlltool.exe`, um shim novo que roda o `dlltool` do binutils do `rust-mingw` com o assembler do llvm-mingw (`-S`, `-f -c`). O `llvm-dlltool` **não** serve: suas import libraries fazem o GNU ld montar uma tabela de imports quebrada quando dois crates importam o mesmo DLL (ex.: `tokio` → `parking_lot_core` + `windows-sys`), e o programa crasha antes do `main` (violação de DEP na inicialização da std). `doctor --smoke-test` ganhou o caso `rust-raw-dylib`.

## 0.2.1

Documentação e textos de ajuda alinhados com a 0.2.0.

- `doctor --smoke-test` (CLI e MCP `anvil_doctor`) descreve os 4 casos: C, C++ (`-static`), Rust e Rust `gnullvm`; coluna da saída alinhada.
- `AGENTS.md`: smoke tests `"skipped"` (toolchain não instalado) não contam como falha; reinstalar é o caminho de atualização.
- `START_HERE.md`, skill `anvil-toolkit` e README: como atualizar pendrive e PC, `cc_build` standalone por padrão (inclusive CMake) e `+crt-static` no `gnullvm`.

## 0.2.0

**Só Windows x86_64.** Mudança incompatível com a 0.1.

- Removidos: plataforma `linux-x86_64`, `install.sh`, `bundle init-usb --linux-bin`, shells bash/zsh/fish no `anvil env`, integração com perfil Linux e receitas Linux.
- Shims removidos: `lld`, `pkg-config`, `pkgconf`, `gdb` (apagados no `install`/`uninstall`). Shims novos: `llvm-ar`, `llvm-ranlib`, `llvm-windres`, `windres`, `llvm-objdump`, `llvm-nm`, `llvm-strip`, `rustdoc`, `ctest`.
- Pendrives da 0.1 continuam funcionando: bundles de plataformas não suportadas no `manifest.json` são ignorados com aviso; `bundle init-usb` remove os restos de Linux e `bundle verify` avisa sobre eles.
- `cc_build`: C++ standalone por padrão (`-static` no arquivo único; `CMAKE_EXE_LINKER_FLAGS_INIT=-static` em builds CMake novos), desligado com sanitizers ou `BUILD_SHARED_LIBS=ON`.
- Rust `gnullvm`: `CARGO_TARGET_X86_64_PC_WINDOWS_GNULLVM_RUSTFLAGS=-C target-feature=+crt-static` por padrão (sem `libunwind.dll`).
- `RUSTC` aponta para o shim do `rustc`, para build scripts do host não verem o `llvm\bin`.
- `doctor --smoke-test` roda cada binário com `PATH` limpo e ganhou o caso Rust `gnullvm`.
- Extração: um loop de symlink (`a/b -> ..`) é recusado no fallback por cópia (antes recursava até estourar o tamanho do caminho).
- Erro de compilação claro fora do Windows.

## 0.1.0

Primeira versão: toolchain offline (llvm-mingw, Rust, CMake/Ninja) para Windows e Linux, shims multicall, servidor MCP com ponte LSP, configuração automática de agentes e construtor de pendrive.
