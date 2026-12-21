---
name: c-modern
title: Modern C (C11/C17/C23) with Clang on Windows
description: Build, lint, sanitize and debug C11/C17/C23 on Windows x86_64 with Anvil Clang (llvm-mingw UCRT) - MCP tools, sanitizers, clang-tidy, Win32/MSVC interop and WDM driver flags.
---

## MCP workflow (prefer over shell)

1. **Single file(s) & NASM**: `cc_build(files: ["main.c"], extra_args: ["-std=c17"])`
   (or `-std=c23`, or `.asm`/`.nasm` assembled with `nasm -f win64 -g` and linked
   with Clang — standalone or mixed with C/C++). Adds `-Wall -Wextra -g` and
   fix-its automatically, writes `<stem>.exe` alongside the source (creating
   missing parent dirs for custom `output`), and returns
   `output`. For multi-file projects use CMake (`cmake-ninja-debug` skill).
2. **Lint / format**: `cc_lint(mode: "check" | "fix", files: [...])` runs clang-tidy;
   `cc_format(mode: "check" | "fix", files: [...])` runs clang-format. `mode` is required.
   `clang-tidy` auto-detects `build/compile_commands.json` (and `build-san/`) and
   uses Anvil's default checks when `.clang-tidy` is absent.
3. **Run / debug**: `run_program` (supports `stdin`, `env`; reports crashes,
   ASan/UBSan summaries and `missing_dlls`) and `debug_run` (supports `stdin`,
   `env`, `breakpoints`; returns LLDB backtrace, `variables`, and
   `unresolved_breakpoints`).
4. **CLI fallback**: `clang -std=c17 -Wall -Wextra -Wpedantic -g main.c -o main.exe`.

## UCRT runtime & linking gotchas

- Plain C links Windows UCRT and runs standalone on Windows 10/11 without extra DLLs.
- `-pthread` needs `-static` (`static_link: true`) to avoid `libwinpthread-1.dll`.
- OpenMP (`-fopenmp`) always needs `libomp.dll` (no static libomp in `llvm-mingw`):
  test with `run_program(anvil_env: true)` and ship `libomp.dll` beside the `.exe`.
- **`long double` trap**: `long double` is 80-bit in Clang/MinGW, but UCRT's
  `printf("%Lf", ...)` prints `0.000000` with no warning. Cast to `double`
  (`%f`) or compile with `-D__USE_MINGW_ANSI_STDIO=1`.
- **`_WIN32_WINNT`** defaults to `0x0A00` (Windows 10); define it earlier (or
  `-D_WIN32_WINNT=0x0601`) to target older Windows APIs.
- **Win64 (LLP64)**: `long` is 32-bit -> use `int64_t` / `size_t`. Open binary
  files with `"rb"`/`"wb"`. Before `<windows.h>`, define `WIN32_LEAN_AND_MEAN`
  and `NOMINMAX`; link Win32 libs explicitly (`-luser32`, `-lws2_32`). Compile
  `.rc` files with `windres` / `llvm-windres`.

## Sanitizers

```powershell
# via MCP (auto-routes CMake builds to build-san/ and disables -static):
# cc_build(files: ["main.c"], sanitizers: ["address", "undefined"])
# cc_test(workspace: ".", sanitizers: ["address", "undefined"])
# or CLI (PowerShell: quote any argument that contains a comma):
clang -std=c17 -g -O1 -fno-omit-frame-pointer '-fsanitize=address,undefined' main.c -o main.exe
```

- **Never** combine `-static` with `-fsanitize=address`: ASan needs
  `libclang_rt.asan_dynamic-x86_64.dll` (`cc_build` disables `-static`
  automatically). Run sanitized binaries with `run_program(anvil_env: true)` or
  `debug_run` (in shell, prepend `$env:ANVIL_HOME\toolchains\llvm\bin` to `PATH`).
- If ASan cannot link for a target, use `-fsanitize=undefined -fsanitize-trap=undefined`.

## Windows tooling & MSVC interop

- **clangd**: needs `compile_commands.json`. `cc_build` (CMake) writes it to
  `build\`, which clangd finds on its own; another dir (e.g. `build-san`) needs
  `CompileFlags: { CompilationDatabase: build-san }` in `.clangd`. Without
  CMake, place one flag per line in `compile_flags.txt`.
- **Git Bash** rewrites `/Fo`-style flags into paths -> use `-` flags or
  `MSYS2_ARG_CONV_EXCL='*'`. Paths > 260 chars need `LongPathsEnabled=1` +
  `longPathAware` manifest; keep build dirs short.
- **MSVC interop**: MSVC DLLs link via their import `.lib` (or generate one
  from `vendor.dll`: `gendef vendor.dll` then
  `llvm-lib /def:vendor.def /machine:x64 /out:vendor.lib` or
  `llvm-dlltool -d vendor.def -l libvendor.a -m i386:x86-64`). MSVC **static**
  `.lib` (`/MD` needs `OLDNAMES`/`__security_cookie`, `/MT` needs `LIBCMT`,
  `/GL` is LTCG) will not link -> ask for a DLL or `/GS- /Zl` without LTCG.
- **MSVC-style source** needs `-fms-extensions`: without it `__try`/`__except` is
  an error and `#pragma comment(lib, "x.lib")` is ignored silently (undefined
  symbols; or pass `-lx`). `__try` only catches faults raised in a function it
  *calls*: a bad access written directly in the `__try` body still crashes, so
  move it to an `__attribute__((noinline))` function.
- **Makefiles**: `cc_build` runs GNU Make. If a recipe needs a missing Unix tool
  (`touch`, `rm`...), it re-runs with llvm-mingw's busybox on `PATH` and says so in
  `warnings`. nmake Makefiles (`!include`, "missing separator") do not work: build
  the sources with `files` or write a `CMakeLists.txt`.

## Kernel-mode WDM drivers (build/inspect only)

```powershell
clang -isystem "$env:ANVIL_HOME\toolchains\llvm\include\ddk" -O2 -ffreestanding `
      -fno-stack-protector -mno-stack-arg-probe -nostdlib -shared `
      '-Wl,--subsystem,native' '-Wl,--entry,DriverEntry' '-Wl,--image-base,0x140000000' `
      drv.c -lntoskrnl -lhal -o drv.sys
```

- WDM only (`<ntddk.h>`/`<wdm.h>`; no KMDF `<wdf.h>`). `clang.cfg` already adds
  `-Wl,-Xlink=-release` (PE checksum). Never use `-march=native`/AVX;
  `ExAllocatePool2` is absent (use `ExAllocatePoolWithTag` or
  `MmGetSystemRoutineAddress`). Test only in a VM with test signing.
