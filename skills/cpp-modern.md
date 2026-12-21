---
name: cpp-modern
title: Modern C++ (C++20/23) with Clang on Windows
description: Build, lint, sanitize and debug C++20/23 on Windows x86_64 with Anvil Clang and libc++ - standalone static linking, libc++ 22+ gotchas, sanitizers and clangd/MCP workflow.
---

## MCP workflow (prefer over shell)

1. **Single file(s) & NASM**: `cc_build(files: ["main.cpp"], extra_args: ["-std=c++20"])`
   (or `-std=c++23`; `.asm`/`.nasm` files can be mixed directly with C++ sources).
   Injects `-Wall -Wextra -g`, fix-its and `-static` automatically (skipped for
   `sanitizers`/DLLs) and returns `output`. For multiple files use CMake
   (`cmake-ninja-debug` skill).
2. **Lint / format**: `cc_lint(mode: "check" | "fix", files: [...])` runs clang-tidy;
   `cc_format(mode: "check" | "fix", files: [...])` runs clang-format. `mode` is required.
   `clang-tidy` auto-finds `build/compile_commands.json` (and `build-san/`) and
   uses Anvil default checks when `.clang-tidy` is absent.
3. **Test / run / debug**: `cc_test` (supports `sanitizers`, `env`),
   `run_program` (`stdin`, `env`), `debug_run` (`stdin`, `env`,
   `unresolved_breakpoints`; LLDB pretty-prints `libc++` containers).
4. **CLI fallback**: `clang++ -std=c++20 -Wall -Wextra -Wpedantic -g main.cpp -o main.exe`.

## Standalone linking (`llvm-mingw` + `libc++`)

- Anvil's `toolchains\llvm\bin\clang++.cfg` passes `-static-libstdc++ -static-libgcc`,
  so every C++ `.exe` and `.dll` (CLI, CMake, `cc` crate or MCP) runs on
  Windows 10/11 without `libc++.dll` or `libunwind.dll`.
- Each module gets its own `libc++` copy (exceptions and `std::string` across
  DLL boundaries still work). If you specifically need a shared `libc++.dll`:
  for `file`/`files` builds pass `static_link: false` in `cc_build`; for CMake
  pass `extra_args: ["-DCMAKE_CXX_FLAGS=--no-default-config --config=x86_64-w64-windows-gnu.cfg"]`
  (same flags on the CLI). Test with `run_program(anvil_env: true)` and ship
  `libc++.dll`.

## `libc++` 22+ & Windows gotchas

- **Strict non-transitive headers (`libc++` 22+)**: old code failing with
  `"no member named X in namespace std"` usually lacks a direct `#include`
  (`<string>`, `<vector>`, `<algorithm>`, `<memory>`, ...). Temporary escape
  hatch for third-party code: `-D_LIBCPP_KEEP_TRANSITIVE_INCLUDES_LLVM23`.
- **No `<chrono>` time zone database on Windows**: `std::chrono::current_zone`,
  `zoned_time` and `locate_zone` do not exist in `libc++` on Windows. Use
  `std::chrono::system_clock` (UTC) + Win32 `GetDynamicTimeZoneInformation` or
  an external tz library.
- **Sanitizers**: pass `sanitizers: ["address", "undefined"]` to `cc_build` /
  `cc_test` (routes CMake builds to `build-san/` and drops `-static`
  automatically). Never combine `-static` with `-fsanitize=address`; ASan needs
  `libclang_rt.asan_dynamic-x86_64.dll`. Run with `run_program(anvil_env: true)`
  or `debug_run` (in shell, prepend `$env:ANVIL_HOME\toolchains\llvm\bin` to `PATH`).
- **MSVC interop**: MSVC DLLs link via import `.lib`; MSVC static `.lib`
  (`/MD`/`/MT`/`/GL`) cannot link with Clang/`ld.lld`. `__try` and
  `#pragma comment(lib)` need `-fms-extensions` (see `c-modern` skill).
- **clangd**: requires `compile_commands.json`. `cc_build` (CMake) writes
  `build/compile_commands.json`, which clangd finds on its own; another dir
  (e.g. `build-san`) needs `CompileFlags: { CompilationDatabase: build-san }`
  in `.clangd`; use `compile_flags.txt` without CMake. Missing header errors in clangd mean the
  include dir is missing from CMake, not the code.
- **Template errors**: fix the first error; inspect `in instantiation of` /
  `note: candidate` (pass `-ftemplate-backtrace-limit=0` if truncated).
