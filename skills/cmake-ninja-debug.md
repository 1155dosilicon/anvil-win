---
name: cmake-ninja-debug
title: CMake + Ninja Builds and LLDB Debugging on Windows
description: CMakeLists.txt setup for Windows x86_64 with Anvil (Ninja, standalone .exe, compile_commands.json, CTest) and batch LLDB debugging via MCP or CLI.
---

## MCP workflow (prefer over shell)

1. **Build**: `cc_build(workspace: ".")` configures with Ninja +
   `CMAKE_EXPORT_COMPILE_COMMANDS=ON` + `-Wall -Wextra` + fix-its +
   `-DCMAKE_EXE_LINKER_FLAGS_INIT=-static` (skipped for sanitizers/shared libs),
   builds, auto-refreshes `clangd` when `compile_commands.json` updates, and
   returns `compile_commands` + built `output`/`executables` (projects with a
   `Makefile` and no `CMakeLists.txt` build via `mingw32-make` automatically).
   Pass `sanitizers: ["address", "undefined"]` to isolate a sanitizer build in
   `build-san/` automatically. Already-configured build dirs skip `cmake configure`
   automatically unless flags changed or `reconfigure: true` is passed.
2. **Test**: `cc_test(workspace: ".")` builds then runs `ctest --output-on-failure`
   (supports `sanitizers`, `env`).
3. **Debug**: `debug_run(program: "...", stdin: "...", env: {"K": "V"}, breakpoints: ["file.cpp:42 ignore 5 if i == 50"], commands: ["frame select 1", "p expr"])`
   returns structured `state`, `stop_reason`, `backtrace`, `variables` of the first
   user frame, `program_output`, and `unresolved_breakpoints`; `transcript` has the
   output of `commands`.

## Minimal CMakeLists.txt template

Anvil's shims pre-set `CMAKE_GENERATOR=Ninja`, `CC=clang.exe`, `CXX=clang++.exe`,
and `clang++.cfg` already links `libc++`/`libunwind` statically. CMake 4.x
rejects `VERSION <3.5` (Anvil sets `CMAKE_POLICY_VERSION_MINIMUM=3.5` for legacy
deps, but new projects should use `3.20+`):

```cmake
cmake_minimum_required(VERSION 3.20)
project(myapp VERSION 0.1.0 LANGUAGES CXX)   # or C / C CXX
set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)
set(CMAKE_EXPORT_COMPILE_COMMANDS ON)

# Before any target: add_compile_options/add_link_options only reach targets created afterwards.
option(ENABLE_SANITIZERS "Build with ASan + UBSan" OFF)
if(ENABLE_SANITIZERS)
  add_compile_options(-fsanitize=address,undefined -fno-omit-frame-pointer)
  add_link_options(-fsanitize=address,undefined)
endif()

add_library(core src/core.cpp)
target_include_directories(core PUBLIC include)
target_compile_options(core PRIVATE -Wall -Wextra -Wpedantic)

add_executable(myapp src/main.cpp)
target_link_libraries(myapp PRIVATE core)

include(CTest)
if(BUILD_TESTING)
  add_executable(core_tests tests/core_tests.cpp)
  target_link_libraries(core_tests PRIVATE core)
  add_test(NAME core_tests COMMAND core_tests)
endif()
```

- Use `target_*` commands (never global `include_directories`), list sources
  explicitly (no `file(GLOB)`).
- Delete `build\` if you switch compilers or need a clean cache.

## `clangd` setup

`cc_build` writes `build\compile_commands.json`, which `clangd` and Anvil's
`lsp_*` tools find on their own. Only another build dir (e.g. `build-san`) needs
a `.clangd`:

```yaml
CompileFlags:
  CompilationDatabase: build-san
```

## CLI fallbacks

```powershell
cmake -S . -B build -G Ninja -DCMAKE_BUILD_TYPE=Debug -DCMAKE_EXPORT_COMPILE_COMMANDS=ON
cmake --build build
ctest --test-dir build --output-on-failure
lldb -b -o run -k bt -k "fr v" -k quit -- build\myapp.exe arg1
```

## Common Windows failures

- **Exit `-1073741515` (`0xC0000135`)**: missing DLL (`libclang_rt.asan_dynamic-x86_64.dll`,
  `libomp.dll`, or `libc++.dll`). `run_program` names it in `missing_dlls`; use
  `anvil_env: true` during testing or copy the DLL next to the `.exe` to ship.
- **`CMAKE_CXX_COMPILER not set`**: run via Anvil's MCP/shims (open a new
  terminal or `anvil env | Invoke-Expression`), delete `build\` and reconfigure.
- **No source lines in crash/backtrace**: build with `Debug` or `RelWithDebInfo`.
