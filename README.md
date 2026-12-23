# ⚒️ Anvil

[![CI](https://github.com/1155dosilicon/anvil-ai/actions/workflows/ci.yml/badge.svg)](https://github.com/1155dosilicon/anvil-ai/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-green.svg)](LICENSE)
[![Platform](https://img.shields.io/badge/platform-Windows%20x64-0078D6.svg)](#-escopo)
[![Rust](https://img.shields.io/badge/Rust-%3E%3D1.85-orange.svg)](Cargo.toml)
[![Toolchain](https://img.shields.io/badge/toolchain-Rust%201.100%20%7C%20LLVM%2023%20%7C%20CMake%204.5-blue.svg)](#-escopo)

**Canivete suíço portátil e 100% offline em USB para agentes de IA no Windows x86_64.**

Sempre que você reinstala o Windows, perde horas baixando e configurando Visual Studio Build Tools, compiladores C/C++, Rust, LLVM/Clang, CMake, Ninja, servidores LSP (`clangd`, `rust-analyzer`), servidores MCP e Skills de programação. O **Anvil** resolve isso em **um único binário nativo** (`anvil.exe`, ~5 MB, zero dependências) pensado para que **qualquer agente de IA — inclusive modelos abertos menores — plugue o pendrive, instale, valide e já saia programando**.

---

## 🎯 Escopo

### O que o Anvil faz
- **Pendrive mínimo + instalação rápida no SSD interno (sem admin):** em vez de carregar 50.000 arquivos soltos num pendrive lento (5 MB/s), os toolchains ficam compactados em pacotes `.tar.zst` lidos em **uma única passada sequencial com verificação SHA-256 on-the-fly** direto para o SSD do PC (`%LOCALAPPDATA%\anvil` por padrão, ou `ANVIL_HOME` / `--dest`).
- **Zero Visual Studio Build Tools:**
  - **C / C++:** `llvm-mingw` 20261117 (UCRT x86_64 com Clang/LLVM 23.1, `libc++`, `ld.lld`, `lldb`, `clangd`, `clang-tidy`, `clang-format`, `llvm-ar`, `llvm-ranlib`, `llvm-windres`/`windres`, `llvm-objdump`, `llvm-nm`, `llvm-strip`, `llvm-readobj`, `llvm-pdbutil`, `llvm-rc`, `llvm-symbolizer`, `llvm-objcopy`, `llvm-cxxfilt`, `llvm-cov`, `llvm-profdata`, `llvm-lib`, `llvm-dlltool`, `gendef`, `mingw32-make`). O `clang++` do Anvil liga `libc++`/`libunwind` estaticamente por padrão (o `anvil install` grava `toolchains\llvm\bin\clang++.cfg`), então `.exe` e `.dll` C++ feitos pelo terminal, pelo CMake, pelo crate `cc` ou pelo MCP rodam em qualquer PC Windows sem `libc++.dll`/`libunwind.dll`; o MCP `cc_build` ainda acrescenta `-static` (exceto com sanitizers ou `BUILD_SHARED_LIBS=ON`). Os headers usam `_WIN32_WINNT=0x0A00` (Windows 10) como padrão, e todo link grava o checksum PE (`clang.cfg`/`clang++.cfg` com `-Wl,-Xlink=-release`, necessário para drivers).
  - **Rust:** toolchain host (e alvo padrão) `x86_64-pc-windows-gnullvm`, que liga pelo `clang`/`ld.lld` do `llvm-mingw` contra a **UCRT** — o mesmo C runtime do C/C++ do Anvil. C e C++ compilados por build scripts (`cc`, `cxx`, `cmake`: rusqlite, zstd, ring...) dividem o CRT e o heap com o Rust, e os `.exe` saem standalone (`+crt-static` e `libc++` estática automáticos). O alvo legado `x86_64-pc-windows-gnu` (MinGW self-contained, `msvcrt.dll`) continua instalado para `--target x86_64-pc-windows-gnu`.
  - **Rust 1.100.1** (host `x86_64-pc-windows-gnullvm`, com `rust-src`, clippy, rustfmt e rust-analyzer; `rust-std` + MinGW do `x86_64-pc-windows-gnu`). Com o rustup instalado, `cargo +toolchain` e projetos com `rust-toolchain.toml` vão para o rustup.
  - **Build tools:** CMake 4.5, CTest, Ninja 1.13 e NASM 3.02. Projetos antigos com `cmake_minimum_required(VERSION <3.5)` continuam configurando (o Anvil define `CMAKE_POLICY_VERSION_MINIMUM=3.5`, a menos que você já tenha definido).
  - **Crates offline:** o pendrive leva um cache do Cargo com ~60 crates populares (serde, tokio, clap, anyhow, windows-sys/windows, rayon, regex, reqwest/ureq com rustls, axum, rusqlite, eframe/egui, image, ratatui, proptest, criterion...) e **as versões exatas do `Cargo.lock` dos seus projetos** registrados com `--crates-project`. Sem internet, o shim `cargo` e o MCP `rust_cargo` entram em modo offline sozinhos; com internet tudo funciona normalmente.
- **Shims multicall isolados:** um único `anvil.exe` (com manifesto Windows `longPathAware`, `UTF-8` e `asInvoker`) em `ANVIL_HOME\bin\` vinculado via NTFS hard links (`clang`, `clang++`, `clangd`, `clang-tidy`, `clang-format`, `ld.lld`, `lldb`, `llvm-ar`, `llvm-ranlib`, `llvm-windres`, `windres`, `llvm-objdump`, `llvm-nm`, `llvm-strip`, `llvm-readobj`, `llvm-pdbutil`, `llvm-rc`, `llvm-symbolizer`, `llvm-objcopy`, `llvm-cxxfilt`, `llvm-cov`, `llvm-profdata`, `llvm-lib`, `llvm-dlltool`, `gendef`, `mingw32-make`, `rustc`, `cargo`, `rustfmt`, `clippy-driver`, `cargo-clippy`, `rust-analyzer`, `rustdoc`, `dlltool`, `cmake`, `ctest`, `ninja`, `nasm`) que injeta automaticamente `PATH`, `CC`, `CXX`, `RUSTC`, `RUST_SRC_PATH`, `CARGO_HOME`, `CMAKE_GENERATOR=Ninja` e as variáveis de linkagem do Cargo — inclusive para **apps GUI** via `HKCU\Environment` (que também acrescenta `ANVIL_HOME\cargo-home\bin` ao `Path`). Cada shim executa o processo filho dentro de um Windows Job Object, encerrando a árvore inteira quando o shim é interrompido (sem deixar `cargo` órfão travando o `target`).
- **Auto-configuração segura de agentes (CLI + GUI):** registra o MCP `anvil mcp` com caminho absoluto e sincroniza as skills no formato nativo de cada agente, preservando chaves, outros MCPs e comentários, com backup automático antes de editar.
- **Servidor MCP unificado com Ponte LSP embutida (`anvil mcp`):** expõe 20 tools em JSON-RPC 2.0 sobre `stdio` (execução paralela de chamadas read-only com barreira FIFO para escritas/builds, build e testes com diagnósticos estruturados e correções prontas, suporte a `sanitizers`, `env` e NASM `win64`, execução e depuração com LLDB, hover, go-to-definition, implementações, definição de tipo, call hierarchy, referências com snippets, símbolos, rename e code actions aceitando `symbol` na linha sem precisar contar coluna, skills) — assim até modelos pequenos que não dominam LSP bruto usam `clangd` e `rust-analyzer` facilmente.
- **Smoke-test à prova de DLL faltando:** `anvil doctor --smoke-test` compila C, C++ (sem `-static`: o padrão do toolchain precisa sair standalone), Rust, Rust + C (um objeto C com `stat`/`strtod` ligado ao Rust: os dois precisam concordar no C runtime), Rust com `raw-dylib` e os alvos `gnu`/`gnullvm`, e executa cada `.exe` com um `PATH` mínimo do Windows (`%SystemRoot%\System32;%SystemRoot%`), detectando imediatamente regressões de DLL e de CRT.
- **Modo offline + atualizador sob demanda (`anvil bundle sync`):** monta ou atualiza o pendrive quando houver internet e valida toda a integridade com `anvil bundle verify`.

### O que NÃO entra neste repositório
- **Nenhum binário de terceiros é hospedado neste Git.** O repositório contém apenas o código-fonte Rust do Anvil, as skills em Markdown, os templates do USB e a receita JSON com links para os releases oficiais upstream.
- Não substitui gerenciadores de pacotes para bibliotecas gráficas/SO arbitrárias; o foco é a stack nativa **C, C++, LLVM/Clang, Rust, CMake, CTest, Ninja, LLDB, LSPs, MCP e Skills**.
- Plataforma suportada: **Windows 10/11 x86_64**.

---

## 🏗️ Arquitetura

```mermaid
flowchart LR
    subgraph USB["Pendrive USB (100% Offline)"]
        BIN["anvil.exe (~5 MB)"]
        DOC["AGENTS.md + START_HERE.md + install.ps1"]
        SK["skills/*.md"]
        MAN["manifest.json (SHA-256)"]
        BUND["bundles/windows-x86_64/*.tar.zst"]
    end

    subgraph PC["SSD Interno (Sem Admin)"]
        SHIM["ANVIL_HOME/bin/ (shims multicall)"]
        TC["toolchains/ (llvm, rust, build-tools, crates)"]
        CH["cargo-home/ (cache de crates offline)"]
        MCP["anvil.exe mcp (JSON-RPC stdio)"]
        LSP["Ponte LSP (rust-analyzer + clangd)"]
        SHIM --> TC
        TC -->|"install mescla o bundle crates"| CH
        MCP --> TC
        MCP --> LSP
    end

    subgraph AGENTS["Agentes Auto-Configurados"]
        KR["Kiro CLI / IDE"]
        CC["Claude Code / Desktop"]
        CX["Codex (CLI/GUI)"]
        AG["Antigravity (CLI/GUI)"]
        ED["Cursor / VS Code / Gemini CLI / Windsurf / OpenCode"]
        OTH["Qualquer Modelo / Cliente MCP"]
    end

    BIN -->|"anvil.exe install --yes --json"| TC
    SK -->|"emissor de skills (SKILL.md)"| AGENTS
    MCP <-->|"MCP stdio (caminho absoluto)"| AGENTS
    SHIM -.->|"HKCU\\Environment\\Path"| AGENTS
```

### Estrutura do Workspace Rust

```text
crates/
├── anvil-core/     # Manifest, State, Platform (Windows x86_64), Paths (nomes reservados), EnvMode sandbox, UTF-8 BOM/UTF-16, extrator streaming .tar.zst + SHA-256
├── anvil-env/      # Dispatch multicall, shims NTFS (incl. dlltool binutils), Job Objects, HKCU\Environment, anvil env, modo offline do Cargo, doctor + smoke-tests
├── anvil-agents/   # Adaptadores Claude, Codex, Antigravity, Cursor, VS Code, Gemini CLI, Windsurf, OpenCode e Kiro CLI + emissor de skills + templates USB
├── anvil-lsp/      # Cliente LSP (Content-Length JSON-RPC, writer thread dedicada) com pool lazy e eviction para rust-analyzer (offline auto) e clangd (1-based), lexer de símbolos, ressincronização de open_docs/Cargo.toml, prontidão, rename/code actions transacionais (WorkspaceEdit em UTF-16 com rollback)
├── anvil-mcp/      # Servidor MCP stdio: build/teste/execução/LLDB com diagnósticos estruturados (diag.rs), ponte LSP, cancelamento e progresso
├── anvil-bundle/   # Construtor de pendrive (init-usb, pack, sync com receitas JSON, bundle de crates offline, verify SHA-256)
└── anvil-cli/      # Binário único `anvil.exe` integrando dispatch multicall e todos os subcomandos
skills/             # 5 skills canônicas em Markdown (embutidas no binário via include_str!)
templates/          # AGENTS.md, START_HERE.md, install.ps1 para a raiz do USB
```

---

## 🤖 Agentes Suportados

| Agente | Config MCP (caminho absoluto) | Skills | Notas |
| :--- | :--- | :--- | :--- |
| **Claude Code / Desktop** | `%USERPROFILE%\.claude.json` (ou `$CLAUDE_CONFIG_DIR\.claude.json`) + `%APPDATA%\Claude\claude_desktop_config.json` (ou MSIX Store `%LOCALAPPDATA%\Packages\Claude_*\LocalCache\Roaming\Claude\`) | Pasta em `%USERPROFILE%\.claude\skills\<nome>\SKILL.md` (ou `$CLAUDE_CONFIG_DIR\skills\`) | Detecta também a versão Microsoft Store (MSIX) do Claude Desktop; Desktop só é tocado se já existir (ou com `--all`). |
| **Codex** (CLI + GUI) | `%USERPROFILE%\.codex\config.toml` (ou `$CODEX_HOME\config.toml`; `[mcp_servers.anvil]`) | Pasta em `%USERPROFILE%\.codex\skills\<nome>\SKILL.md` (+ `%USERPROFILE%\.agents\skills\` se existir) | Edição via `toml_edit` preservando comentários e formatação. |
| **Antigravity** (CLI + GUI) | `%USERPROFILE%\.gemini\config\mcp_config.json` (+ `%USERPROFILE%\.gemini\antigravity\mcp_config.json` se existir) | Pasta em `%USERPROFILE%\.gemini\config\skills\<nome>\SKILL.md` (+ `%USERPROFILE%\.gemini\antigravity\skills\` se existir) | Compatível com descoberta global nativa e caminho legado. |
| **Cursor** | `%USERPROFILE%\.cursor\mcp.json` | Pasta em `%USERPROFILE%\.cursor\skills\<nome>\SKILL.md` | Detectado por `%USERPROFILE%\.cursor`. |
| **VS Code / GitHub Copilot** | `%APPDATA%\Code\User\mcp.json` (`servers`, `type: "stdio"`) + `%USERPROFILE%\.copilot\mcp-config.json` (`type: "local"`, `tools: ["*"]`, quando Copilot CLI estiver presente) | Pasta em `%USERPROFILE%\.copilot\skills\<nome>\SKILL.md` (+ `%USERPROFILE%\.agents\skills\` se existir) | Suporta o esquema nativo `servers` do VS Code e `$COPILOT_HOME`; preserva a lista `tools` do usuário e ignora `%USERPROFILE%\.copilot\skills\` órfã quando o VS Code foi desinstalado. |
| **Gemini CLI** | `%USERPROFILE%\.gemini\settings.json` | Pasta em `%USERPROFILE%\.gemini\skills\<nome>\SKILL.md` | Detectado por `settings.json`/`skills` (não confunde com Antigravity). |
| **Windsurf** | `%USERPROFILE%\.codeium\windsurf\mcp_config.json` | Pasta em `%USERPROFILE%\.codeium\windsurf\skills\<nome>\SKILL.md` | Detectado por `%USERPROFILE%\.codeium\windsurf`. |
| **OpenCode** | `%USERPROFILE%\.config\opencode\opencode.json` (`mcp.servers`, `type: "local"`, `environment`) | Pasta em `%USERPROFILE%\.config\opencode\skills\<nome>\SKILL.md` (ou `$OPENCODE_CONFIG_DIR\skills\`) | Suporta `$XDG_CONFIG_HOME` e `$OPENCODE_CONFIG_DIR`; preserva `$schema`/demais chaves. |
| **Kiro CLI** | `%USERPROFILE%\.kiro\settings\mcp.json` (ou `$KIRO_HOME\settings\mcp.json`) | Pasta em `%USERPROFILE%\.kiro\skills\<nome>\SKILL.md` (ou `$KIRO_HOME\skills\`) | Detectado por `%USERPROFILE%\.kiro` / `$KIRO_HOME` (pasta compartilhada pelo Kiro CLI e pela Kiro IDE: os dois leem este `mcp.json` e estas skills); preserva os demais MCPs e chaves. |
| **Qualquer outro cliente / modelo aberto** | `anvil agents print-config --format json\|toml\|vscode\|opencode` | `anvil skills list/read` ou tools MCP `guide_list`/`guide_read` | Basta ler `AGENTS.md` na raiz do USB. |

> **Segurança:** toda modificação em config existente gera backup automático em `ANVIL_HOME\backups\` (e no `anvil uninstall`, esses backups são preservados em `anvil-backups\<timestamp>\` ao lado da pasta de instalação). Reescritas preservam finais de linha (CRLF/LF) e UTF-8 BOM, recusam arquivos fora de UTF-8 (ANSI/UTF-16) sem deixar backup órfão e **nunca** sobrescrevem nem removem um servidor MCP chamado `anvil` que aponte para outro programa. Skills gravadas pelo Anvil carregam um marcador gerenciado; skills escritas por você nunca são sobrescritas nem apagadas no `uninstall`.

---

## 🧰 Servidor MCP Unificado (`anvil mcp`)

Todos os números de linha e coluna são **1-based** (como em compiladores e editores) e todos os caminhos retornados são **absolutos** no formato do Windows, para evitar erros em LLMs.

| Tool | Descrição |
| :--- | :--- |
| `anvil_doctor` | Verifica toolchains, versões e agentes (resumo só com problemas; `verbose: true` para tudo) e, opcionalmente, compila/executa smoke-tests em C, C++ standalone, Rust, Rust + C (UCRT), Rust `raw-dylib` e alvos `gnu`/`gnullvm` sob `PATH` limpo. |
| `rust_cargo` | `check`, `build`, `test`, `clippy`, `clippy_fix`, `doc` (`--no-deps`), `fmt_check`, `fmt`, `clean` (encerra antes o `rust-analyzer` do projeto, que mantém as DLLs de proc-macro de `target` travadas) ou `cached_crates` (busca crates/versões no cache offline por `package`; sem filtro, um cache grande devolve só o total; suporta `-p <package>` e `env`). Erros são priorizados antes de warnings (nunca descartados por excesso de warnings; em `!verbose` warnings secundários são limitados com `warnings_omitted`). Diagnósticos trazem `label`, `notes` e `fixes`; `fmt_check` devolve um diagnóstico por trecho fora do padrão com diff; `build` retorna `output`/`executables`; `test` devolve falhas estruturadas em `tests`. |
| `cc_build` | CMake + Ninja (gera `compile_commands.json` e atualiza o `clangd` automaticamente; pula `cmake configure` quando `build.ninja`/`CMakeCache.txt` já batem; `reconfigure: true` força), `Makefile` (`mingw32-make`) ou `files: [...]` compilados direto com Clang/NASM (`-f win64 -g`, standalone ou misturado com C/C++; `output` cria diretórios pai inexistentes automaticamente). Aceita `sanitizers` (`address`, `undefined` — roteia CMake para `build-san/` e desativa `-static`) e `env`. Builds novos recebem `-Wall -Wextra`, fix-its e `-g` mesmo com `-O`; C++ sai standalone por padrão (libc++ estática + `-static`), exceto com sanitizers ou `BUILD_SHARED_LIBS=ON` (`static_link: true\|false` força ou desliga), devolve `output`/`executables` e avisa em `warnings` quando o `.exe` não é standalone. Erros de compilação, **de link** (`code: "linker"`), do NASM e do CMake viram diagnósticos. |
| `cc_test` | Compila o projeto CMake (reaproveitando o cache quando inalterado; aceita `sanitizers`, `env` e `reconfigure: true`) e roda o CTest (`--output-on-failure`), com falhas estruturadas em `tests`. |
| `cc_lint` | Roda `clang-tidy` com `mode` obrigatório (`check` ou `fix`; aceita `timeout_secs`). Sem `.clang-tidy` no projeto, usa checks padrão do Anvil (`clang-analyzer-*`, `bugprone-*`, `performance-*`, `portability-*`) e acha `build/compile_commands.json` (ou `build-san/`) sozinho. |
| `cc_format` | Roda `clang-format` com `mode` obrigatório: `check` só reporta, `fix` reescreve os arquivos (aceita `timeout_secs`). |
| `run_program` | Executa um binário com argumentos, `stdin`, `env`, timeout e `verbose`; crashes do Windows são decodificados em `crash` (access violation, stack overflow...); DLL faltando vem com o nome em `missing_dlls` e a dica `anvil_env: true` quando ela está nos toolchains do Anvil; achados do ASan/UBSan entram no `summary` (inclusive com exit 0). No timeout, mata o processo e tudo o que ele abriu (Job Object, inclusive netos órfãos). |
| `debug_run` | Executa sob o LLDB em modo batch com `stdin`, `env` e `breakpoints` (`src/main.cpp:12`, função, com modificadores opcionais `ignore N` e/ou `if expr`): para em breakpoints ou no crash e devolve `state` (`breakpoint`, `crashed`, `panicked`, `exited`, `timed_out`...), `stop_reason`, `backtrace` (função, caminho completo do arquivo, linha; sem os frames internos do `std`, da libc++ e do CRT, contados em `frames_omitted`), `variables` do primeiro frame com código do usuário (`variables_frame`), `program_output` e `unresolved_breakpoints`; `warnings` avisa quando um breakpoint mudou de linha ou casou com vários arquivos de mesmo nome. Num binário Rust sem breakpoints, para no panic. Com `commands`, o `transcript` traz só a saída deles; `verbose: true` traz tudo. |
| `lsp_diagnostics` | Diagnósticos em tempo real via `rust-analyzer` ou `clangd` para um `file` ou em lote via `files: [...]` (normaliza o case real em disco e retorna cedo quando o `rust-analyzer` fica ocioso por 2 s); `complete: false` avisa quando o servidor ainda estava analisando, e uma lista longa traz os erros e até 5 exemplos de cada aviso, com `omitted` e `warnings_by_code` (`verbose: true` lista até 200). |
| `lsp_hover` | Tipo, assinatura e documentação em `(file, line, col ou symbol)`; com `expand_macro: true`, expande a macro/derive Rust na posição via `rust-analyzer/expandMacro`. |
| `lsp_definition` | Ir para definição em `(file, line, col ou symbol)`, com snippets da linha de código. |
| `lsp_implementation` | Encontrar implementações concretas de traits/métodos virtuais em `(file, line, col ou symbol)`, com snippets. |
| `lsp_type_definition` | Ir para a definição do tipo de uma variável/expressão em `(file, line, col ou symbol)`, com snippets. |
| `lsp_references` | Listar referências do símbolo em `(file, line, col ou symbol)`, com snippets. |
| `lsp_call_hierarchy` | Chamadores (`incoming`), chamados (`outgoing`) ou ambos (`both`) em `(file, line, col ou symbol)` com snippets (omite chamadas externas/stdlib salvo `include_external: true`). |
| `lsp_symbols` | Listar símbolos do arquivo (`file`) ou buscar no workspace (`query`): resultados do projeto primeiro; os de fora (headers do sistema, dependências) só com `include_external: true` quando o projeto tem resultados. |
| `lsp_rename` | Rename semântico em `(file, line, col ou symbol)` em todos os arquivos (`apply: false` só mostra as edições). Após `apply: true`, omite os `edits` individuais (mantém `summary`/`changes`; `verbose: true` inclui). `warnings` lista as linhas dos arquivos editados em que o nome antigo ficou em comentários ou strings (exemplos de doc, por exemplo). Espera o índice do `clangd`; se ele ainda estiver indexando, devolve `complete: false` sem gravar nada. Edições são transacionais (validadas antes de gravar, com rollback em caso de erro) e fora do projeto/Git são recusadas. |
| `lsp_code_actions` | Lista quick fixes e refatorações em `(file, line, col ou symbol)` / intervalo (assists do rust-analyzer, fix-its/tweaks do clangd) e aplica uma de forma transacional com `apply: <índice>` ou `title`. |
| `guide_list` | Lista os 5 guias embutidos (nome, título, descrição). |
| `guide_read` | Lê o conteúdo completo de um guia embutido (`anvil-toolkit`, `rust-systems`, `c-modern`, `cpp-modern`, `cmake-ninja-debug`) ou de um guia local customizado em `ANVIL_HOME\skills\<nome>.md`. |

Para os agentes:

- **`summary` primeiro.** Toda resposta de build/teste traz uma linha como `cargo check failed with 1 error. First error: src\main.rs:4:21: mismatched types (expected `String`, found `i32`)`.
- **Saída enxuta.** Campos vazios/zero, `command`/`cwd`, `duration_ms` de execuções com menos de 10 s (menos no `run_program`), `toolchain` quando é a do Anvil, stdout/stderr bruto, `transcript` redundante do LLDB e `edits` já aplicados no `lsp_rename` ficam de fora por padrão (`output_omitted`, `truncated`, `errors_omitted`, `warnings_omitted` (com `warnings_by_code`) e `transcript_omitted` sinalizam cortes, e os totais são sempre os reais; `verbose: true` traz tudo de volta). O JSON é compacto (~113 bytes num build limpo; `anvil_doctor` ~850 bytes).
- **Argumentos conferidos antes de rodar.** Um parâmetro fora do schema (por exemplo `path` no lugar de `workspace`) é recusado com sugestão (`did you mean`) e a lista dos nomes válidos, e os valores são checados contra `type`, `enum`, `minimum` e itens de array (por exemplo `"apply": "false"` é rejeitado em vez de cair no default; `null` conta como ausente; `timeout_secs` e `wait_ms` fora da faixa são ajustados e avisados em `warnings`). Um `workspace` inexistente é recusado com o caminho no erro (em vez do `os error 267` do Windows), e o `rust_cargo` exige um `Cargo.toml` no `workspace` ou em uma pasta acima (salvo `--manifest-path` em `extra_args`). `breakpoints`, `commands`, `files` e `sanitizers` aceitam uma string única como lista de um item; `args` e `extra_args` exigem lista. Tool desconhecida ou `arguments` fora de objeto retorna erro de protocolo JSON-RPC `-32602`; envelope inválido retorna `-32600`, linha fora de UTF-8 retorna `-32700` e um pânico interno vira `-32603` sem encerrar a sessão.
- **LSP quando importa, sem falso "0 erros".** As instruções orientam a usar `grep`/`rg` para busca textual simples e reservar `lsp_*` para tipos, `expand_macro`, navegação semântica e rename; `symbol` usa lexer C/C++/Rust para pular strings e comentários na linha. As tools LSP esperam o servidor carregar (até 15 s no primeiro uso), marcam `indexing`/`complete: false` se ainda não der para confiar no resultado, rodam os servidores sem travar o diretório do workspace no Windows e encerram clientes ociosos/obsoletos automaticamente.
- **Protocolo MCP completo.** `annotations` (`readOnlyHint`/`destructiveHint`) em cada tool, execução paralela de até 8 chamadas read-only simultâneas (com barreira FIFO para escritas/builds e `anvil_doctor(smoke_test: true)`), `roots/list` e `notifications/roots/list_changed` (espera até 2 s na primeira chamada pelos roots do cliente), respostas imediatas a `ping`/`tools/list`/`prompts/*`/`resources/*` mesmo com tools na fila, cancelamento (`notifications/cancelled` mata a árvore de processos e cancela requisições LSP; fechar stdin cancela/descarta chamadas mutantes enquanto conclui as read-only), progresso (`notifications/progress` com a linha atual do Ninja/Cargo quando o cliente envia `progressToken`) e as skills também como **prompts** e **resources** (`anvil://skills/<nome>`).

---

## 🚀 Uso Rápido

### 1. Montar ou atualizar o pendrive (PC com internet)

```powershell
# Compilar o binário release
cargo build --release --bin anvil

# Inicializar a raiz do pendrive (copia AGENTS.md, START_HERE.md, install.ps1, skills e anvil.exe)
.\target\release\anvil.exe bundle init-usb --usb E:\anvil --win-exe .\target\release\anvil.exe

# Conferir o plano de download dos toolchains oficiais (dry-run)
.\target\release\anvil.exe bundle sync --usb E:\anvil --dry-run

# Baixar e empacotar tudo em .tar.zst no pendrive (resumível com cache local)
.\target\release\anvil.exe bundle sync --usb E:\anvil

# Validar SHA-256, tamanhos e arquivos do pendrive inteiro
.\target\release\anvil.exe bundle verify --usb E:\anvil --json
```

> **Dicas:**
> - **Pendrive montado com o Anvil 0.1 (Windows + Linux)?** Rode `anvil.exe bundle init-usb --usb E:\anvil` com o binário novo: ele remove `install.sh`, o binário Linux `anvil`, `bundles\linux-x86_64\` e as entradas Linux do `manifest.json` (o `install`/`verify` já ignoram essas entradas com um aviso).
> - Todo download da receita padrão é conferido contra o SHA-256 publicado pelo upstream (`.sha256` do static.rust-lang.org, `SHA-256.txt` do CMake, digest dos assets do GitHub para llvm-mingw e Ninja); um arquivo adulterado aborta o `sync`.
> - Para personalizar versões/URLs sem recompilar, exporte a receita padrão com `anvil bundle print-recipe > recipe.json`, edite e passe `--recipe recipe.json` (arquivos de receita, `manifest.json`, `state.json` e `crates-projects.json` aceitam UTF-8 com BOM e UTF-16 LE/BE com BOM, como o `>` do PowerShell 5.1). Ao trocar uma versão, atualize também o `sha256` do artefato (sem ele o `sync` avisa que a integridade depende só do HTTPS). Receitas com `filename`/`archive_name` que não sejam um nome de arquivo simples, nomes reservados de dispositivo do Windows (`CON`, `NUL`, etc.), `target_subdir` diferente de `toolchains/<nome>` (ou compartilhado entre bundles da mesma plataforma), URL que não seja http(s) ou nomes de crates/features inválidos são recusadas.
> - **Crates offline dos seus projetos:** `anvil bundle sync --usb E:\anvil --only crates --crates-project D:\meu-projeto` (repetível) inclui as versões exatas do `Cargo.lock` desse projeto; a lista fica salva em `crates-projects.json` no pendrive e é refeita em todo `sync`.
> - Para empacotar manualmente qualquer pasta de toolchain local: `anvil bundle pack --usb E:\anvil --id llvm --version 23.1 --source C:\caminho\llvm`.

### 2. Instalar em um PC Windows recém-formatado (100% offline)

```powershell
.\anvil.exe install --yes --json
& "$env:LOCALAPPDATA\anvil\bin\anvil.exe" doctor --smoke-test --json
```

Ou dê clique direito em `install.ps1` → **Executar com PowerShell**.
Qualquer agente de IA que abrir a pasta do pendrive e ler [AGENTS.md](templates/AGENTS.md) executa exatamente esse fluxo sozinho.

### 3. Atualizar uma versão existente

```powershell
# Pendrive: baixe anvil-windows-x86_64.exe do release mais novo e atualize a raiz
# (também limpa restos de Linux de pendrives montados com o Anvil 0.1)
.\anvil-windows-x86_64.exe bundle init-usb --usb E:\anvil --win-exe .\anvil-windows-x86_64.exe
E:\anvil\anvil.exe bundle verify --usb E:\anvil

# PC (a partir do pendrive; toolchains de mesma versão são mantidos):
E:\anvil\anvil.exe install --from E:\anvil --yes

# PC (in-place sem pendrive, apenas atualizando binário, shims, skills, registro e state.json):
.\anvil-windows-x86_64.exe install --refresh --yes
```

Depois reinicie os agentes de IA abertos para carregarem o novo servidor `anvil mcp`. As mudanças de cada versão estão no [CHANGELOG](CHANGELOG.md).

---

## 💻 Referência da CLI

```text
anvil install         Instala bundles .tar.zst em streaming (ou --refresh in-place), cria shims, configura PATH e agentes (--dest/--from aceitam letra de drive como E:)
anvil doctor          Verifica instalação, versões, ambiente Windows (incl. shadowing do rustup), agentes e (--smoke-test) compila/roda C, C++, Rust, Rust + C, Rust raw-dylib e os alvos gnu/gnullvm
anvil env             Imprime comandos PowerShell (ou JSON) em ASCII puro para a sessão atual (coloca ANVIL_HOME\bin na frente do PATH)
anvil agents          detect | setup | remove | print-config
anvil skills          list | read <nome> | sync
anvil mcp             Sobe o servidor MCP unificado sobre stdio (toolchains + ponte LSP + skills)
anvil bundle          init-usb | pack | sync [--crates-project DIR] | verify | print-recipe (init-usb também remove restos de Linux da 0.1)
anvil uninstall       Remove instalação, shims, PATH e entradas do Anvil nos agentes (arquivos que não são do Anvil e backups de configs são mantidos)
```

Todos os comandos de automação aceitam `--json` (stdout sempre contém **exatamente um documento JSON** em ASCII puro; progresso e avisos vão para `stderr`).

Para agentes de IA e scripts, use sempre `--yes --json`. Os comandos que pedem confirmação (`install`, `agents setup`, `agents remove`, `uninstall`) sem `--yes` falham na hora com `confirmation required: re-run with --yes` quando recebem `--json` ou quando o stdin não é um terminal; só param esperando resposta num terminal interativo.

---

## 🧪 Desenvolvimento e CI

```powershell
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
$env:RUSTDOCFLAGS='-D warnings'; cargo doc --workspace --no-deps; Remove-Item Env:RUSTDOCFLAGS
cargo build --release --bin anvil
```

Os testes nunca alteram o Registry do Windows nem o `%USERPROFILE%` real — toda a suíte roda isolada via `ANVIL_ENV_SANDBOX`.
Os testes `real_*` usam a instalação em `ANVIL_HOME` (ou `%LOCALAPPDATA%\anvil`, a mesma regra do `anvil install`) e são pulados quando ela não existe (com `ANVIL_REQUIRE_REAL=1` eles falham em vez de pular); não deixe `RUSTDOCFLAGS`/`RUSTFLAGS` exportados no shell durante `cargo test`, e para um diretório de build alternativo use `--target-dir` (um `CARGO_TARGET_DIR` exportado é herdado pelo rust-analyzer dos testes, que fica esperando o lock do `cargo test`).
O workflow [.github/workflows/ci.yml](.github/workflows/ci.yml) valida formatação, clippy, testes, links do rustdoc (`-D warnings`), compila e anexa `anvil-windows-x86_64.exe` como artefato a cada push na `main` e em cada PR. Uma tag `v*` igual à versão do `Cargo.toml` publica o [release](https://github.com/1155dosilicon/anvil-ai/releases) com o binário e o `SHA256SUMS`.

---

## 📄 Licença e Componentes de Terceiros

O código-fonte do **Anvil** é distribuído sob a licença **[MIT](LICENSE)**.

Os toolchains baixados localmente pelo comando `anvil bundle sync` pertencem aos seus respectivos projetos upstream e usam licenças open-source permissivas:

| Componente Upstream | Licença |
| :--- | :--- |
| LLVM / Clang / clangd / lld / lldb | Apache-2.0 WITH LLVM-exception |
| llvm-mingw | ISC / Permissive |
| Rust / Cargo / Clippy / rustfmt / rust-analyzer | MIT OR Apache-2.0 |
| CMake / CTest | BSD-3-Clause |
| Ninja | Apache-2.0 |
| NASM | BSD-2-Clause |
| MinGW-w64 / binutils (`rust-mingw`: `dlltool`, `ld`) | ZPL / GPL-3.0 (ferramentas, não ligadas ao seu código) |
| Crates do bundle `crates` (crates.io) | Licença própria de cada crate (em geral MIT OR Apache-2.0) |
