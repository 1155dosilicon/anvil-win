//! End-to-end integration test of `LspPool` / `LspClient` against a real
//! child process speaking Content-Length LSP JSON-RPC.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anvil_core::paths::default_install_dir;
use anvil_core::InstallLayout;
use anvil_lsp::{DiagnosticsResult, LanguageKind, LspPool, ServerCommand};

/// The installation the real-toolchain tests use, found the same way `anvil install` finds it:
/// `ANVIL_HOME`, otherwise `%LOCALAPPDATA%\anvil`.
fn real_layout() -> InstallLayout {
    InstallLayout::new(default_install_dir().expect("set ANVIL_HOME or LOCALAPPDATA"))
}

/// Skip a test whose Anvil toolchains are not installed. With `ANVIL_REQUIRE_REAL=1` the test
/// fails instead, so a run meant to cover the real toolchains cannot pass without running them.
fn skip_real(test: &str, reason: &str) {
    if std::env::var_os("ANVIL_REQUIRE_REAL").is_some_and(|v| v == "1") {
        panic!("{test}: {reason} (ANVIL_REQUIRE_REAL=1 forbids skipping)");
    }
    eprintln!("skipping {test}: {reason}");
}

/// Call `query` until `done` accepts its result (at most 4 times), like an agent
/// that is told to call again while the language server is still loading.
fn poll<T>(mut query: impl FnMut() -> T, done: impl Fn(&T) -> bool) -> T {
    let mut last = query();
    for _ in 0..3 {
        if done(&last) {
            break;
        }
        std::thread::sleep(Duration::from_secs(2));
        last = query();
    }
    last
}

const MOCK_LSP_SRC: &str = r#"
use std::io::{self, BufRead, BufReader, Write};

fn read_msg<R: BufRead>(r: &mut R) -> Option<String> {
    let mut len: Option<usize> = None;
    let mut line = String::new();
    loop {
        line.clear();
        let n = r.read_line(&mut line).ok()?;
        if n == 0 {
            return None;
        }
        let t = line.trim_end_matches(&['\r', '\n'][..]);
        if t.is_empty() {
            if len.is_some() { break; }
            continue;
        }
        if let Some((k, v)) = t.split_once(':') {
            if k.trim().eq_ignore_ascii_case("Content-Length") {
                len = v.trim().parse().ok();
            }
        }
    }
    let mut buf = vec![0u8; len?];
    r.read_exact(&mut buf).ok()?;
    String::from_utf8(buf).ok()
}

fn write_msg<W: Write>(w: &mut W, json: &str) {
    let _ = write!(w, "Content-Length: {}\r\n\r\n{}", json.len(), json);
    let _ = w.flush();
}

fn extract_str(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":\"");
    let start = json.find(&needle)? + needle.len();
    let rest = &json[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn extract_id(json: &str) -> Option<String> {
    let needle = "\"id\":";
    let start = json.find(needle)? + needle.len();
    let rest = json[start..].trim_start();
    let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
    if end == 0 { None } else { Some(rest[..end].to_string()) }
}

fn main() {
    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let mut last_uri = String::new();

    while let Some(msg) = read_msg(&mut reader) {
        let method = extract_str(&msg, "method").unwrap_or_default();
        let id = extract_id(&msg);
        match method.as_str() {
            "initialize" => {
                if let Some(id) = id {
                    write_msg(&mut out, &format!(
                        "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"capabilities\":{{\"hoverProvider\":true,\"definitionProvider\":true,\"referencesProvider\":true,\"documentSymbolProvider\":true,\"workspaceSymbolProvider\":true}}}}}}"
                    ));
                }
            }
            "textDocument/didOpen" | "textDocument/didChange" => {
                if let Some(uri) = extract_str(&msg, "uri") {
                    last_uri = uri.clone();
                    let has_bug = msg.contains("BUG_HERE");
                    let diags = if has_bug {
                        "[{\"range\":{\"start\":{\"line\":1,\"character\":4},\"end\":{\"line\":1,\"character\":12}},\"severity\":1,\"code\":\"E0425\",\"source\":\"mock-lsp\",\"message\":\"cannot find value BUG_HERE\"}]"
                    } else {
                        "[]"
                    };
                    write_msg(&mut out, &format!(
                        "{{\"jsonrpc\":\"2.0\",\"method\":\"textDocument/publishDiagnostics\",\"params\":{{\"uri\":\"{uri}\",\"diagnostics\":{diags}}}}}"
                    ));
                }
            }
            "textDocument/hover" => {
                if let Some(id) = id {
                    write_msg(&mut out, &format!(
                        "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"contents\":{{\"kind\":\"markdown\",\"value\":\"```rust\\nfn answer() -> i32\\n```\"}},\"range\":{{\"start\":{{\"line\":0,\"character\":3}},\"end\":{{\"line\":0,\"character\":9}}}}}}}}"
                    ));
                }
            }
            "rust-analyzer/expandMacro" => {
                if let Some(id) = id {
                    if msg.contains("\"line\":1") {
                        write_msg(&mut out, &format!(
                            "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"name\":\"answer!\",\"expansion\":\"42\"}}}}"
                        ));
                    } else {
                        write_msg(&mut out, &format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":null}}"));
                    }
                }
            }
            "textDocument/definition" => {
                if let Some(id) = id {
                    write_msg(&mut out, &format!(
                        "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":[{{\"uri\":\"{last_uri}\",\"range\":{{\"start\":{{\"line\":0,\"character\":0}},\"end\":{{\"line\":0,\"character\":10}}}}}}]}}"
                    ));
                }
            }
            "textDocument/references" => {
                if let Some(id) = id {
                    write_msg(&mut out, &format!(
                        "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":[{{\"uri\":\"{last_uri}\",\"range\":{{\"start\":{{\"line\":0,\"character\":3}},\"end\":{{\"line\":0,\"character\":9}}}}}},{{\"uri\":\"{last_uri}\",\"range\":{{\"start\":{{\"line\":2,\"character\":4}},\"end\":{{\"line\":2,\"character\":10}}}}}}]}}"
                    ));
                }
            }
            "textDocument/documentSymbol" => {
                if let Some(id) = id {
                    write_msg(&mut out, &format!(
                        "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":[{{\"name\":\"answer\",\"kind\":12,\"detail\":\"fn() -> i32\",\"range\":{{\"start\":{{\"line\":0,\"character\":0}},\"end\":{{\"line\":0,\"character\":20}}}},\"selectionRange\":{{\"start\":{{\"line\":0,\"character\":3}},\"end\":{{\"line\":0,\"character\":9}}}}}}]}}"
                    ));
                }
            }
            "workspace/symbol" => {
                if let Some(id) = id {
                    write_msg(&mut out, &format!(
                        "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":[{{\"name\":\"answer\",\"kind\":12,\"location\":{{\"uri\":\"{last_uri}\",\"range\":{{\"start\":{{\"line\":0,\"character\":0}},\"end\":{{\"line\":0,\"character\":10}}}}}}}}]}}"
                    ));
                }
            }
            "shutdown" => {
                if let Some(id) = id {
                    write_msg(&mut out, &format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":null}}"));
                }
            }
            "exit" => break,
            _ => {}
        }
    }
}
"#;

fn compile_mock_lsp(dir: &Path) -> PathBuf {
    compile_rust_bin(dir, "mock_lsp", MOCK_LSP_SRC)
}

#[test]
fn full_lsp_bridge_round_trip() {
    let tmp = tempfile::tempdir().unwrap();
    let mock_bin = compile_mock_lsp(tmp.path());

    let ws = tmp.path().join("project");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let file = ws.join("src").join("main.rs");
    std::fs::write(&file, "fn answer() -> i32 { 42 }\nlet x = BUG_HERE;\n").unwrap();

    let pool = LspPool::new(InstallLayout::new(tmp.path().join("anvil")), Some(ws.clone()))
        .with_server_override(
            LanguageKind::Rust,
            ServerCommand {
                program: mock_bin,
                args: Vec::new(),
                env: Vec::new(),
            },
        )
        .with_timeouts(
            Duration::from_secs(10),
            Duration::from_secs(10),
            Duration::from_secs(60),
        );

    // 1. Diagnostics detect BUG_HERE (1-based line 2, col 5).
    let diags = pool.diagnostics(&file, Some(Duration::from_secs(3))).unwrap();
    assert!(diags.complete);
    assert_eq!(diags.items.len(), 1);
    assert_eq!(diags.items[0].line, 2);
    assert_eq!(diags.items[0].col, 5);
    assert_eq!(diags.items[0].severity, "error");
    assert_eq!(diags.items[0].code.as_deref(), Some("E0425"));

    // 2. Fix file on disk -> didChange sync clears diagnostics.
    std::fs::write(&file, "fn answer() -> i32 { 42 }\nfn main() { let _ = answer(); }\n").unwrap();
    let diags_after = pool.diagnostics(&file, Some(Duration::from_secs(3))).unwrap();
    assert!(diags_after.items.is_empty(), "{diags_after:?}");

    // 3. Hover, expand_macro, definition, references, document symbols, workspace symbols.
    let hover = pool.hover(&file, 1, 4).unwrap().unwrap();
    assert!(hover.contents.contains("fn answer() -> i32"));
    assert_eq!(hover.line, Some(1));
    assert_eq!(hover.col, Some(4));

    let expanded = pool.expand_macro(&file, 2, 5).unwrap().unwrap();
    assert_eq!(expanded.name, "answer!");
    assert_eq!(expanded.expansion, "42");
    assert_eq!(pool.expand_macro(&file, 1, 4).unwrap(), None);

    // Macro expansion rejects C/C++ files cleanly.
    let cpp = ws.join("dummy.cpp");
    std::fs::write(&cpp, "int main() { return 0; }\n").unwrap();
    assert!(pool.expand_macro(&cpp, 1, 1).is_err());

    let defs = pool.definition(&file, 2, 21).unwrap();
    assert_eq!(defs.len(), 1);
    assert_eq!(defs[0].line, 1);

    let refs = pool.references(&file, 1, 4, true).unwrap();
    assert_eq!(refs.len(), 2);
    assert_eq!(refs[1].line, 3);

    let doc_syms = pool.document_symbols(&file).unwrap();
    assert_eq!(doc_syms.len(), 1);
    assert_eq!(doc_syms[0].name, "answer");
    assert_eq!(doc_syms[0].kind, "function");

    let ws_syms = pool
        .workspace_symbols("ans", Some(&ws), Some(LanguageKind::Rust))
        .unwrap();
    assert_eq!(ws_syms.len(), 1);
    assert_eq!(ws_syms[0].name, "answer");

    pool.shutdown_all();
}

#[test]
fn crashing_server_wakes_diagnostics_waiter_immediately() {
    const CRASHING_LSP_SRC: &str = r#"
use std::io::{self, BufRead, BufReader, Write};

fn read_msg<R: BufRead>(r: &mut R) -> Option<String> {
    let mut len: Option<usize> = None;
    let mut line = String::new();
    loop {
        line.clear();
        if r.read_line(&mut line).ok()? == 0 { return None; }
        let t = line.trim_end_matches(&['\r', '\n'][..]);
        if t.is_empty() { if len.is_some() { break; } continue; }
        if let Some((k, v)) = t.split_once(':') {
            if k.trim().eq_ignore_ascii_case("Content-Length") { len = v.trim().parse().ok(); }
        }
    }
    let mut buf = vec![0u8; len?];
    r.read_exact(&mut buf).ok()?;
    String::from_utf8(buf).ok()
}

fn write_msg<W: Write>(w: &mut W, json: &str) {
    let _ = write!(w, "Content-Length: {}\r\n\r\n{}", json.len(), json);
    let _ = w.flush();
}

fn main() {
    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let stdout = io::stdout();
    let mut out = stdout.lock();
    while let Some(msg) = read_msg(&mut reader) {
        if msg.contains("\"initialize\"") {
            write_msg(&mut out, "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"capabilities\":{}}}");
        } else if msg.contains("\"textDocument/didOpen\"") {
            // Crash immediately before publishing diagnostics.
            std::process::exit(1);
        }
    }
}
"#;
    let tmp = tempfile::tempdir().unwrap();
    let crash_bin = compile_rust_bin(tmp.path(), "mock_crash_lsp", CRASHING_LSP_SRC);
    let ws = tmp.path().join("proj");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(ws.join("Cargo.toml"), "[package]\nname = \"p\"\nversion = \"0.1.0\"\n").unwrap();
    let file = ws.join("src").join("main.rs");
    std::fs::write(&file, "fn main() {}\n").unwrap();

    let pool = LspPool::new(InstallLayout::new(tmp.path().join("anvil")), Some(ws.clone()))
        .with_server_override(
            LanguageKind::Rust,
            ServerCommand {
                program: crash_bin,
                args: Vec::new(),
                env: Vec::new(),
            },
        )
        .with_timeouts(
            Duration::from_secs(10),
            Duration::from_secs(10),
            Duration::from_secs(60),
        );

    let started = std::time::Instant::now();
    let err = pool.diagnostics(&file, Some(Duration::from_secs(10))).unwrap_err();
    assert!(matches!(err, anvil_lsp::LspError::Disconnected { .. }), "{err:?}");
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "diagnostics waiter stalled after server crash: {:?}",
        started.elapsed()
    );
}

#[test]
fn clangd_diagnostics_after_header_reopen_by_another_request_wait_for_new_version() {
    // Mock clangd: publishes versioned diagnostics 600 ms after each `didOpen`, and an
    // unversioned empty list right after `didClose` (like the real server).
    const MOCK_CLANGD_SRC: &str = r##"
use std::io::{self, BufRead, BufReader, Write};
use std::sync::{Arc, Mutex};

fn read_msg<R: BufRead>(r: &mut R) -> Option<String> {
    let mut len: Option<usize> = None;
    let mut line = String::new();
    loop {
        line.clear();
        if r.read_line(&mut line).ok()? == 0 { return None; }
        let t = line.trim_end();
        if t.is_empty() { if len.is_some() { break; } continue; }
        if let Some((k, v)) = t.split_once(':') {
            if k.trim().eq_ignore_ascii_case("Content-Length") { len = v.trim().parse().ok(); }
        }
    }
    let mut buf = vec![0u8; len?];
    r.read_exact(&mut buf).ok()?;
    String::from_utf8(buf).ok()
}

fn write_msg(out: &Arc<Mutex<io::Stdout>>, json: &str) {
    let mut o = out.lock().unwrap();
    let _ = write!(o, "Content-Length: {}\r\n\r\n{}", json.len(), json);
    let _ = o.flush();
}

fn field<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("\"{key}\":");
    let start = json.find(&needle)? + needle.len();
    let rest = json[start..].trim_start();
    if let Some(r) = rest.strip_prefix('"') {
        let end = r.find('"')?;
        Some(&r[..end])
    } else {
        let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
        Some(&rest[..end])
    }
}

fn main() {
    let out = Arc::new(Mutex::new(io::stdout()));
    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    while let Some(msg) = read_msg(&mut reader) {
        let method = field(&msg, "method").unwrap_or("").to_string();
        let id = if msg.contains("\"id\":") { field(&msg, "id").map(str::to_string) } else { None };
        match method.as_str() {
            "initialize" => write_msg(&out, &format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{},\"result\":{{\"serverInfo\":{{\"name\":\"clangd\"}},\"capabilities\":{{\"hoverProvider\":true}}}}}}",
                id.unwrap()
            )),
            "textDocument/didOpen" => {
                let uri = field(&msg, "uri").unwrap().to_string();
                let version = field(&msg, "version").unwrap().to_string();
                let out = Arc::clone(&out);
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(600));
                    write_msg(&out, &format!(
                        "{{\"jsonrpc\":\"2.0\",\"method\":\"textDocument/publishDiagnostics\",\"params\":{{\"uri\":\"{uri}\",\"version\":{version},\"diagnostics\":[{{\"range\":{{\"start\":{{\"line\":0,\"character\":0}},\"end\":{{\"line\":0,\"character\":1}}}},\"severity\":1,\"message\":\"err v{version}\"}}]}}}}"
                    ));
                });
            }
            "textDocument/didClose" => {
                let uri = field(&msg, "uri").unwrap().to_string();
                write_msg(&out, &format!(
                    "{{\"jsonrpc\":\"2.0\",\"method\":\"textDocument/publishDiagnostics\",\"params\":{{\"uri\":\"{uri}\",\"diagnostics\":[]}}}}"
                ));
            }
            "textDocument/hover" => write_msg(&out, &format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{},\"result\":{{\"contents\":\"ok\"}}}}",
                id.unwrap()
            )),
            "exit" => break,
            _ => {
                if let Some(id) = id {
                    write_msg(&out, &format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":null}}"));
                }
            }
        }
    }
}
"##;
    let tmp = tempfile::tempdir().unwrap();
    let mock = compile_rust_bin(tmp.path(), "mock_clangd_reopen", MOCK_CLANGD_SRC);
    let ws = tmp.path().join("proj");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("CMakeLists.txt"), "project(x)\n").unwrap();
    let header = ws.join("a.hpp");
    let main_cpp = ws.join("main.cpp");
    std::fs::write(&header, "int foo();\n").unwrap();
    std::fs::write(&main_cpp, "#include \"a.hpp\"\nint main() { return foo(); }\n").unwrap();

    let pool = LspPool::new(InstallLayout::new(tmp.path().join("anvil")), Some(ws.clone())).with_server_override(
        LanguageKind::Cpp,
        ServerCommand {
            program: mock,
            args: Vec::new(),
            env: Vec::new(),
        },
    );
    let first = pool.diagnostics(&main_cpp, Some(Duration::from_secs(10))).unwrap();
    assert!(first.complete, "{first:?}");
    assert_eq!(first.items.len(), 1, "{first:?}");
    assert_eq!(first.items[0].message, "err v1");

    // Header edit + an unrelated request reopens main.cpp (didClose + didOpen v2).
    std::fs::write(&header, "int foo(int x);\n").unwrap();
    pool.hover(&main_cpp, 2, 20).unwrap();
    let after = pool.diagnostics(&main_cpp, Some(Duration::from_secs(10))).unwrap();
    assert!(after.complete, "{after:?}");
    assert_eq!(after.items.len(), 1, "stale empty didClose publish returned: {after:?}");
    assert_eq!(after.items[0].message, "err v2");
    pool.shutdown_all();
}

const MOCK_RA_FLYCHECK_SRC: &str = r#"
use std::io::{self, BufRead, BufReader, Write};
use std::thread;
use std::time::Duration;

fn read_msg<R: BufRead>(r: &mut R) -> Option<String> {
    let mut len: Option<usize> = None;
    let mut line = String::new();
    loop {
        line.clear();
        let n = r.read_line(&mut line).ok()?;
        if n == 0 {
            return None;
        }
        let t = line.trim_end_matches(&['\r', '\n'][..]);
        if t.is_empty() {
            if len.is_some() { break; }
            continue;
        }
        if let Some((k, v)) = t.split_once(':') {
            if k.trim().eq_ignore_ascii_case("Content-Length") {
                len = v.trim().parse().ok();
            }
        }
    }
    let mut buf = vec![0u8; len?];
    r.read_exact(&mut buf).ok()?;
    String::from_utf8(buf).ok()
}

fn write_msg<W: Write>(w: &mut W, json: &str) {
    let _ = write!(w, "Content-Length: {}\r\n\r\n{}", json.len(), json);
    let _ = w.flush();
}

fn extract_str(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":\"");
    let start = json.find(&needle)? + needle.len();
    let rest = &json[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn extract_id(json: &str) -> Option<String> {
    let needle = "\"id\":";
    let start = json.find(needle)? + needle.len();
    let rest = json[start..].trim_start();
    let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
    if end == 0 { None } else { Some(rest[..end].to_string()) }
}

fn emit_flycheck<W: Write>(out: &mut W, uri: &str, has_unused: bool) {
    write_msg(
        out,
        "{\"jsonrpc\":\"2.0\",\"method\":\"$/progress\",\"params\":{\"token\":\"rust-analyzer/flycheck/0\",\"value\":{\"kind\":\"begin\",\"title\":\"cargo check\"}}}",
    );
    thread::sleep(Duration::from_millis(60));
    let diags = if has_unused {
        "[{\"range\":{\"start\":{\"line\":5,\"character\":8},\"end\":{\"line\":5,\"character\":9}},\"severity\":2,\"code\":\"unused_variables\",\"source\":\"rustc\",\"message\":\"unused variable: `x`\"}]"
    } else {
        "[]"
    };
    write_msg(
        out,
        &format!(
            "{{\"jsonrpc\":\"2.0\",\"method\":\"textDocument/publishDiagnostics\",\"params\":{{\"uri\":\"{uri}\",\"diagnostics\":{diags}}}}}"
        ),
    );
    write_msg(
        out,
        "{\"jsonrpc\":\"2.0\",\"method\":\"$/progress\",\"params\":{\"token\":\"rust-analyzer/flycheck/0\",\"value\":{\"kind\":\"end\"}}}",
    );
}

fn main() {
    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let mut last_uri = String::new();
    let mut has_unused = false;

    while let Some(msg) = read_msg(&mut reader) {
        let method = extract_str(&msg, "method").unwrap_or_default();
        let id = extract_id(&msg);
        match method.as_str() {
            "initialize" => {
                if let Some(id) = id {
                    write_msg(&mut out, &format!(
                        "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"serverInfo\":{{\"name\":\"rust-analyzer\",\"version\":\"mock\"}},\"capabilities\":{{\"diagnosticProvider\":{{\"interFileDependencies\":true,\"workspaceDiagnostics\":false}},\"referencesProvider\":true}}}}}}"
                    ));
                }
            }
            "initialized" => {
                write_msg(&mut out, "{\"jsonrpc\":\"2.0\",\"method\":\"experimental/serverStatus\",\"params\":{\"health\":\"ok\",\"quiescent\":true}}");
            }
            "textDocument/didOpen" => {
                if let Some(uri) = extract_str(&msg, "uri") {
                    last_uri = uri.clone();
                    has_unused = msg.contains("let x = 5;");
                    // Simulate rust-analyzer emitting an empty native publishDiagnostics BEFORE flycheck starts.
                    write_msg(
                        &mut out,
                        &format!("{{\"jsonrpc\":\"2.0\",\"method\":\"textDocument/publishDiagnostics\",\"params\":{{\"uri\":\"{uri}\",\"diagnostics\":[]}}}}"),
                    );
                    emit_flycheck(&mut out, &uri, has_unused);
                }
            }
            "textDocument/didChange" => {
                has_unused = msg.contains("let x = 5;");
            }
            "textDocument/didSave" => {
                if !last_uri.is_empty() {
                    emit_flycheck(&mut out, &last_uri, has_unused);
                }
            }
            "textDocument/diagnostic" => {
                // Simulate rust-analyzer pull diagnostics returning empty items (no flycheck diags).
                if let Some(id) = id {
                    write_msg(&mut out, &format!(
                        "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"kind\":\"full\",\"items\":[]}}}}"
                    ));
                }
            }
            "textDocument/references" => {
                if let Some(id) = id {
                    // Return a Windows lowercase drive URI like rust-analyzer does.
                    write_msg(&mut out, &format!(
                        "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":[{{\"uri\":\"file:///c:/Users/demo/src/main.rs\",\"range\":{{\"start\":{{\"line\":0,\"character\":3}},\"end\":{{\"line\":0,\"character\":6}}}}}}]}}"
                    ));
                }
            }
            "shutdown" => {
                if let Some(id) = id {
                    write_msg(&mut out, &format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":null}}"));
                }
            }
            "exit" => break,
            _ => {}
        }
    }
}
"#;

fn compile_rust_bin(dir: &Path, name: &str, src_code: &str) -> PathBuf {
    let src = dir.join(format!("{name}.rs"));
    let exe = dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    std::fs::write(&src, src_code).unwrap();
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let mut cmd = Command::new(rustc);
    cmd.args(["--edition", "2021"]);
    if cfg!(all(windows, target_env = "gnu", not(target_abi = "llvm"))) {
        cmd.args(["-C", "link-self-contained=yes"]);
    }
    let status = cmd
        .arg(&src)
        .arg("-o")
        .arg(&exe)
        .status()
        .expect("rustc must be available during cargo test");
    assert!(status.success(), "{name} failed to compile");
    exe
}

#[test]
fn rust_analyzer_waits_for_flycheck_and_normalizes_reference_drive_letter() {
    let tmp = tempfile::tempdir().unwrap();
    let mock_bin = compile_rust_bin(tmp.path(), "mock_ra_flycheck", MOCK_RA_FLYCHECK_SRC);

    let ws = tmp.path().join("rtest");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        "[package]\nname = \"rtest\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    let file = ws.join("src").join("main.rs");
    std::fs::write(
        &file,
        "fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n\nfn main() {\n    let x = 5;\n    println!(\"{}\", add(2, 3));\n}\n",
    )
    .unwrap();

    let pool = LspPool::new(InstallLayout::new(tmp.path().join("anvil")), Some(ws.clone()))
        .with_server_override(
            LanguageKind::Rust,
            ServerCommand {
                program: mock_bin,
                args: Vec::new(),
                env: Vec::new(),
            },
        )
        .with_timeouts(
            Duration::from_secs(10),
            Duration::from_secs(10),
            Duration::from_secs(60),
        );

    // Bug A: must not short-circuit on pull diagnostics or early empty publishDiagnostics;
    // must wait for flycheck progress end and return the rustc unused_variables warning.
    let diags = pool.diagnostics(&file, Some(Duration::from_secs(3))).unwrap();
    assert!(diags.complete, "{diags:?}");
    assert_eq!(diags.items.len(), 1, "{diags:?}");
    assert_eq!(diags.items[0].line, 6);
    assert_eq!(diags.items[0].col, 9);
    assert_eq!(diags.items[0].severity, "warning");
    assert_eq!(diags.items[0].code.as_deref(), Some("unused_variables"));
    assert_eq!(diags.items[0].source.as_deref(), Some("rustc"));

    // Bug D: lowercase Windows drive URI (`file:///c:/...`) in references normalizes to uppercase `C:`.
    let refs = pool.references(&file, 1, 4, true).unwrap();
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].file, PathBuf::from(r"C:\Users\demo\src\main.rs"));

    // Fixing file on disk triggers didChange + didSave -> flycheck re-runs and clears diagnostics.
    std::fs::write(
        &file,
        "fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n\nfn main() {\n    let _x = 5;\n    println!(\"{}\", add(2, 3));\n}\n",
    )
    .unwrap();
    let diags_after = pool.diagnostics(&file, Some(Duration::from_secs(3))).unwrap();
    assert!(diags_after.items.is_empty(), "{diags_after:?}");

    pool.shutdown_all();
}

#[test]
fn real_rust_analyzer_reports_unused_variable_diagnostic() {
    let layout = real_layout();
    let ra_exe = layout
        .toolchain_dir("rust")
        .join("bin")
        .join(format!("rust-analyzer{}", std::env::consts::EXE_SUFFIX));
    if !ra_exe.is_file() {
        skip_real(
            "real_rust_analyzer_reports_unused_variable_diagnostic",
            &format!("{} not found", ra_exe.display()),
        );
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("rtest_real");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        "[package]\nname = \"rtest_real\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    let file = ws.join("src").join("main.rs");
    // Saved with a UTF-8 BOM (Notepad / PowerShell 5.1): no syntax error at 1:1, same positions.
    std::fs::write(
        &file,
        "\u{feff}fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n\nfn main() {\n    let x = 5;\n    println!(\"{}\", add(2, 3));\n}\n",
    )
    .unwrap();

    let pool = LspPool::new(layout, Some(ws.clone()));

    // Bug A: real rust-analyzer flycheck reports `unused variable: x` at 6:9.
    let unused_x = |d: &anvil_lsp::DiagnosticItem| {
        d.severity == "warning"
            && d.code.as_deref() == Some("unused_variables")
            && d.line == 6
            && d.col == 9
            && d.message.contains("unused variable")
    };
    // A cold rust-analyzer (std sysroot not cached yet, busy machine) may still be
    // loading when the wait ends: call again, as agents are told to.
    let diags = poll(
        || pool.diagnostics(&file, Some(Duration::from_secs(15))).unwrap(),
        |d| d.items.iter().any(unused_x),
    );
    assert!(
        diags.items.iter().any(unused_x),
        "expected unused_variables warning at 6:9 from real rust-analyzer, got: {diags:?}"
    );
    assert!(
        !diags.items.iter().any(|d| d.severity == "error"),
        "the BOM must not reach rust-analyzer: {diags:?}"
    );

    // Bug D: real rust-analyzer references on Windows must have an uppercase drive letter.
    let refs = pool.references(&file, 1, 4, true).unwrap();
    assert!(!refs.is_empty(), "expected references to `add`");
    for loc in &refs {
        let s = loc.file.to_string_lossy();
        let bytes = s.as_bytes();
        assert!(
            bytes.len() >= 2 && bytes[0].is_ascii_uppercase() && bytes[1] == b':',
            "expected uppercase Windows drive letter in reference path, got: {s}"
        );
    }

    // Editing on disk + calling diagnostics again triggers didSave -> flycheck clears the warning.
    std::fs::write(
        &file,
        "fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n\nfn main() {\n    let _x = 5;\n    println!(\"{}\", add(2, 3));\n}\n",
    )
    .unwrap();
    let cleared = |d: &DiagnosticsResult| !d.items.iter().any(|d| d.code.as_deref() == Some("unused_variables"));
    let diags_after = poll(
        || pool.diagnostics(&file, Some(Duration::from_secs(15))).unwrap(),
        cleared,
    );
    assert!(
        cleared(&diags_after),
        "expected unused_variables warning to clear after fix, got: {diags_after:?}"
    );

    pool.shutdown_all();
}

/// Real rust-analyzer + clangd (skipped when the Anvil install is missing): a cold
/// rust-analyzer must not answer `null` (readiness wait), semantic rename writes every
/// file, and clangd quick fixes are listed and applied.
#[test]
fn real_servers_rename_code_actions_and_readiness() {
    let layout = real_layout();
    let exe = |tc: &str, name: &str| {
        layout
            .toolchain_dir(tc)
            .join("bin")
            .join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
    };
    if !exe("rust", "rust-analyzer").is_file() || !exe("llvm", "clangd").is_file() {
        skip_real(
            "real_servers_rename_code_actions_and_readiness",
            "Anvil toolchains not installed",
        );
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("rename_real");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        "[package]\nname = \"rename_real\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    let main = ws.join("src").join("main.rs");
    let util = ws.join("src").join("util.rs");
    std::fs::write(
        &main,
        "mod util;\nfn main() {\n    let total = util::add(1, 2);\n    println!(\"{total}\");\n}\n",
    )
    .unwrap();
    std::fs::write(&util, "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n").unwrap();

    let pool = LspPool::new(layout.clone(), Some(ws.clone()));
    // First query on a cold server: waits for `quiescent` instead of answering null
    // (on a busy machine the wait can end first: then `busy` says so and agents retry).
    let hover = poll(
        || pool.hover(&main, 3, 23).unwrap(),
        |h| h.as_ref().is_some_and(|h| h.contents.contains("fn add")),
    );
    assert!(
        hover.as_ref().is_some_and(|h| h.contents.contains("fn add")),
        "cold hover: {hover:?} (busy: {:?})",
        pool.busy(&main)
    );
    assert_eq!(poll(|| pool.busy(&main), Option::is_none), None);

    // Real rust-analyzer/expandMacro on `println!("{total}");` at line 4, col 5.
    let expanded = pool.expand_macro(&main, 4, 5).unwrap();
    assert!(
        expanded
            .as_ref()
            .is_some_and(|m| m.name == "println!" && m.expansion.contains("_print")),
        "real expandMacro on println!: {expanded:?}"
    );
    assert_eq!(pool.expand_macro(&main, 1, 5).unwrap(), None);

    let preview = pool.rename(&main, 3, 23, "sum", false).unwrap();
    assert!(!preview.applied && preview.total_edits >= 2, "{preview:?}");
    assert!(
        std::fs::read_to_string(&util).unwrap().contains("pub fn add("),
        "preview must not write"
    );
    let done = pool.rename(&main, 3, 23, "sum", true).unwrap();
    assert!(done.applied && done.changes.len() == 2, "{done:?}");
    assert!(std::fs::read_to_string(&util).unwrap().contains("pub fn sum("));
    assert!(std::fs::read_to_string(&main).unwrap().contains("util::sum(1, 2)"));

    let cpp_ws = tmp.path().join("cpp_fix");
    std::fs::create_dir_all(&cpp_ws).unwrap();
    let cpp = cpp_ws.join("main.cpp");
    std::fs::write(&cpp, "int main() {\n    int x = 1\n    return x;\n}\n").unwrap();
    let diags = pool.diagnostics(&cpp, Some(Duration::from_secs(10))).unwrap();
    let err = diags
        .items
        .iter()
        .find(|d| d.severity == "error" && !d.fixes.is_empty())
        .unwrap_or_else(|| panic!("expected clangd error with inline fix: {diags:?}"));
    let actions = pool
        .code_actions(&cpp, (err.line, err.col), (err.end_line, err.end_col))
        .unwrap();
    assert!(!actions.is_empty(), "{actions:?}");
    let applied = pool
        .apply_code_action(&cpp, (err.line, err.col), (err.end_line, err.end_col), Some(0), None)
        .unwrap();
    assert!(applied.applied, "{applied:?}");
    assert!(
        std::fs::read_to_string(&cpp).unwrap().contains("int x = 1;"),
        "{}",
        std::fs::read_to_string(&cpp).unwrap()
    );
    pool.shutdown_all();
}

/// The first `code_actions` call on a cold rust-analyzer used to come back before
/// `cargo check` finished, without the compiler's quick fixes.
#[test]
fn real_rust_code_actions_include_compiler_fixes_on_the_first_call() {
    let layout = real_layout();
    let ra = layout
        .toolchain_dir("rust")
        .join("bin")
        .join(format!("rust-analyzer{}", std::env::consts::EXE_SUFFIX));
    if !ra.is_file() {
        skip_real(
            "real_rust_code_actions_include_compiler_fixes_on_the_first_call",
            "Anvil toolchains not installed",
        );
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("cold_fix");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        "[package]\nname = \"cold_fix\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    let main = ws.join("src").join("main.rs");
    std::fs::write(&main, "fn main() {\n    let mut y = 1;\n    println!(\"{y}\");\n}\n").unwrap();

    let pool = LspPool::new(layout, Some(ws));
    // On a busy machine the check can outlast the wait: then `complete` is false.
    let (actions, complete) = poll(
        || pool.code_actions_with_cancel(&main, (2, 13), (2, 14), None).unwrap(),
        |(_, complete)| *complete,
    );
    assert!(
        complete && actions.iter().any(|a| a.title == "remove this `mut`"),
        "{actions:?}"
    );
    pool.shutdown_all();
}

/// clangd renames across files from its background index, which starts only after
/// the first file is opened. A rename on a cold server used to come back with 1 of
/// 3 files and `ok`; now it waits for the index, and never writes a partial rename.
#[test]
fn real_clangd_cold_rename_covers_every_file() {
    let layout = real_layout();
    let clangd = layout
        .toolchain_dir("llvm")
        .join("bin")
        .join(format!("clangd{}", std::env::consts::EXE_SUFFIX));
    if !clangd.is_file() {
        skip_real(
            "real_clangd_cold_rename_covers_every_file",
            "Anvil toolchains not installed",
        );
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("crename");
    std::fs::create_dir_all(&ws).unwrap();
    let main = ws.join("main.c");
    let util_c = ws.join("util.c");
    let util_h = ws.join("util.h");
    std::fs::write(&util_h, "#pragma once\nint local_fn(int x);\n").unwrap();
    // `<windows.h>` makes util.c slow to index, while main.c (renamed from) parses fast.
    std::fs::write(
        &util_c,
        "#include <windows.h>\n#include <stdio.h>\n#include \"util.h\"\n\nint local_fn(int x) { return x + (int)GetTickCount() * 0; }\n",
    )
    .unwrap();
    std::fs::write(
        &main,
        "#include \"util.h\"\n\nint main(void) {\n    return local_fn(41) - 42;\n}\n",
    )
    .unwrap();
    let dir = ws.display().to_string().replace('\\', "/");
    std::fs::write(
        ws.join("compile_commands.json"),
        format!(
            "[{{\"directory\": \"{dir}\", \"file\": \"main.c\", \"arguments\": [\"clang\", \"-c\", \"main.c\"]}},\n \
             {{\"directory\": \"{dir}\", \"file\": \"util.c\", \"arguments\": [\"clang\", \"-c\", \"util.c\"]}}]\n"
        ),
    )
    .unwrap();

    let pool = LspPool::new(layout.clone(), Some(ws.clone()));
    // Cold server, first request: a rename of a symbol used in all three files.
    let first = pool.rename(&main, 4, 12, "renamed_fn", true).unwrap();
    assert!(
        first.complete == (first.changes.len() == 3) || !first.applied,
        "a partial rename must not be reported complete or written: {first:?}"
    );
    let done = if first.applied {
        first
    } else {
        poll(|| pool.rename(&main, 4, 12, "renamed_fn", true).unwrap(), |o| o.applied)
    };
    assert!(done.applied && done.complete, "{done:?}");
    assert_eq!(done.changes.len(), 3, "{done:?}");
    for f in [&main, &util_c, &util_h] {
        let text = std::fs::read_to_string(f).unwrap();
        assert!(
            text.contains("renamed_fn") && !text.contains("local_fn"),
            "{}: {text}",
            f.display()
        );
    }
    pool.shutdown_all();
}

const SYNC_MOCK_LSP_SRC: &str = r#"
use std::io::{self, BufRead, BufReader, Write};
use std::fs::OpenOptions;

fn read_msg<R: BufRead>(r: &mut R) -> Option<String> {
    let mut len: Option<usize> = None;
    let mut line = String::new();
    loop {
        line.clear();
        let n = r.read_line(&mut line).ok()?;
        if n == 0 { return None; }
        let t = line.trim_end_matches(&['\r', '\n'][..]);
        if t.is_empty() {
            if len.is_some() { break; }
            continue;
        }
        if let Some((k, v)) = t.split_once(':') {
            if k.trim().eq_ignore_ascii_case("Content-Length") {
                len = v.trim().parse().ok();
            }
        }
    }
    let mut buf = vec![0u8; len?];
    r.read_exact(&mut buf).ok()?;
    String::from_utf8(buf).ok()
}

fn write_msg<W: Write>(w: &mut W, json: &str) {
    let _ = write!(w, "Content-Length: {}\r\n\r\n{}", json.len(), json);
    let _ = w.flush();
}

fn extract_str(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":\"");
    let start = json.find(&needle)? + needle.len();
    let rest = &json[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn extract_id(json: &str) -> Option<String> {
    let needle = "\"id\":";
    let start = json.find(needle)? + needle.len();
    let rest = json[start..].trim_start();
    let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
    if end == 0 { None } else { Some(rest[..end].to_string()) }
}

fn log_event(log_path: &str, line: &str) {
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(log_path) {
        let _ = writeln!(f, "{line}");
    }
}

fn main() {
    let log_path = std::env::args().nth(1).unwrap();
    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let mut seq = 0u64;

    while let Some(msg) = read_msg(&mut reader) {
        let method = extract_str(&msg, "method").unwrap_or_default();
        let id = extract_id(&msg);
        match method.as_str() {
            "initialize" => {
                if let Some(id) = id {
                    write_msg(&mut out, &format!(
                        "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"serverInfo\":{{\"name\":\"rust-analyzer\"}},\"capabilities\":{{\"hoverProvider\":true,\"workspaceSymbolProvider\":true}}}}}}"
                    ));
                    write_msg(&mut out, "{\"jsonrpc\":\"2.0\",\"method\":\"experimental/serverStatus\",\"params\":{\"quiescent\":true}}");
                    write_msg(&mut out, "{\"jsonrpc\":\"2.0\",\"method\":\"$/progress\",\"params\":{\"token\":\"rust-analyzer/flycheck/0\",\"value\":{\"kind\":\"begin\",\"title\":\"flycheck\"}}}");
                    write_msg(&mut out, "{\"jsonrpc\":\"2.0\",\"method\":\"$/progress\",\"params\":{\"token\":\"rust-analyzer/flycheck/0\",\"value\":{\"kind\":\"end\"}}}");
                }
            }
            "textDocument/didOpen" => {
                let uri = extract_str(&msg, "uri").unwrap_or_default();
                log_event(&log_path, &format!("didOpen {uri}"));
            }
            "textDocument/didChange" => {
                let uri = extract_str(&msg, "uri").unwrap_or_default();
                log_event(&log_path, &format!("didChange {uri}"));
            }
            "textDocument/didClose" => {
                let uri = extract_str(&msg, "uri").unwrap_or_default();
                log_event(&log_path, &format!("didClose {uri}"));
            }
            "textDocument/didSave" => {
                let uri = extract_str(&msg, "uri").unwrap_or_default();
                seq += 1;
                log_event(&log_path, &format!("didSave {uri}"));
                write_msg(&mut out, &format!("{{\"jsonrpc\":\"2.0\",\"method\":\"$/progress\",\"params\":{{\"token\":\"rust-analyzer/flycheck/{seq}\",\"value\":{{\"kind\":\"begin\",\"title\":\"flycheck\"}}}}}}"));
                write_msg(&mut out, &format!("{{\"jsonrpc\":\"2.0\",\"method\":\"textDocument/publishDiagnostics\",\"params\":{{\"uri\":\"{uri}\",\"diagnostics\":[]}}}}"));
                write_msg(&mut out, &format!("{{\"jsonrpc\":\"2.0\",\"method\":\"$/progress\",\"params\":{{\"token\":\"rust-analyzer/flycheck/{seq}\",\"value\":{{\"kind\":\"end\"}}}}}}"));
            }
            "workspace/didChangeWatchedFiles" => {
                log_event(&log_path, &format!("watched {msg}"));
            }
            "rust-analyzer/reloadWorkspace" => {
                log_event(&log_path, "reloadWorkspace");
                if let Some(id) = id {
                    write_msg(&mut out, &format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":null}}"));
                }
            }
            "textDocument/hover" => {
                if let Some(id) = id {
                    write_msg(&mut out, &format!(
                        "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"contents\":\"ok\"}}}}"
                    ));
                }
            }
            "shutdown" => {
                if let Some(id) = id {
                    write_msg(&mut out, &format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":null}}"));
                }
            }
            "exit" => break,
            _ => {}
        }
    }
}
"#;

#[test]
fn resyncs_other_open_docs_closes_deleted_files_and_reloads_cargo_toml() {
    let tmp = tempfile::tempdir().unwrap();
    let mock_bin = compile_rust_bin(tmp.path(), "sync_mock_lsp", SYNC_MOCK_LSP_SRC);
    let log_file = tmp.path().join("events.log");

    let ws = tmp.path().join("crate_sync");
    let member = ws.join("crates").join("sub");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::create_dir_all(member.join("src")).unwrap();
    let cargo_toml = ws.join("Cargo.toml");
    std::fs::write(
        &cargo_toml,
        "[workspace]\nmembers = [\"crates/sub\"]\n[package]\nname = \"crate_sync\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let member_toml = member.join("Cargo.toml");
    std::fs::write(&member_toml, "[package]\nname = \"sub\"\nversion = \"0.1.0\"\n").unwrap();
    let member_lib = member.join("src").join("lib.rs");
    std::fs::write(&member_lib, "pub fn sub_fn() -> i32 { 1 }\n").unwrap();
    let lib_rs = ws.join("src").join("lib.rs");
    let main_rs = ws.join("src").join("main.rs");
    let extra_rs = ws.join("src").join("extra.rs");
    std::fs::write(&lib_rs, "pub fn a() -> i32 { 1 }\n").unwrap();
    std::fs::write(&main_rs, "fn main() {}\n").unwrap();
    std::fs::write(&extra_rs, "pub fn e() {}\n").unwrap();

    let pool = LspPool::new(InstallLayout::new(tmp.path().join("anvil")), Some(ws.clone())).with_server_override(
        LanguageKind::Rust,
        ServerCommand {
            program: mock_bin,
            args: vec![log_file.display().to_string()],
            env: Vec::new(),
        },
    );

    // Open lib.rs and extra.rs via hover.
    assert!(pool.hover(&lib_rs, 1, 1).unwrap().is_some());
    assert!(pool.hover(&extra_rs, 1, 1).unwrap().is_some());

    // Externally edit lib.rs, delete extra.rs, and edit root + never-opened member Cargo.toml.
    std::fs::write(&lib_rs, "pub fn a() -> i32 { 2 }\n").unwrap();
    std::fs::remove_file(&extra_rs).unwrap();
    std::fs::write(
        &cargo_toml,
        "[workspace]\nmembers = [\"crates/sub\"]\n[package]\nname = \"crate_sync\"\nversion = \"0.2.0\"\n",
    )
    .unwrap();
    std::fs::write(&member_toml, "[package]\nname = \"sub\"\nversion = \"0.2.0\"\n").unwrap();

    // Querying a *different* file (main.rs) must resync lib.rs, close extra.rs, and reload both manifests.
    let diags = pool.diagnostics(&main_rs, Some(Duration::from_secs(5))).unwrap();
    assert!(diags.complete);
    // Also verify first query into member crate doesn't spuriously re-open/duplicate.
    assert!(pool.hover(&member_lib, 1, 1).unwrap().is_some());
    pool.shutdown_all();

    let events = std::fs::read_to_string(&log_file).unwrap();
    assert!(
        events.contains("didChange ") && events.contains("lib.rs"),
        "expected didChange for modified lib.rs:\n{events}"
    );
    assert!(
        events.contains("didClose ") && events.contains("extra.rs"),
        "expected didClose for deleted extra.rs:\n{events}"
    );
    assert!(
        events.contains("watched ") && events.contains("Cargo.toml") && events.contains("crates/sub/Cargo.toml"),
        "expected didChangeWatchedFiles for root and member Cargo.toml:\n{events}"
    );
    assert!(
        events.contains("reloadWorkspace"),
        "expected rust-analyzer/reloadWorkspace after Cargo.toml edit:\n{events}"
    );
}

#[test]
fn real_clangd_refreshes_diagnostics_after_open_and_unopened_header_edits() {
    let layout = real_layout();
    let clangd = layout
        .toolchain_dir("llvm")
        .join("bin")
        .join(format!("clangd{}", std::env::consts::EXE_SUFFIX));
    if !clangd.is_file() {
        skip_real(
            "real_clangd_refreshes_diagnostics_after_open_and_unopened_header_edits",
            "clangd missing",
        );
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("hdr_refresh");
    std::fs::create_dir_all(&ws).unwrap();
    let open_hdr = ws.join("open_hdr.hpp");
    let unopened_hdr = ws.join("unopened_hdr.hpp");
    let main_cpp = ws.join("main.cpp");
    let other_cpp = ws.join("other.cpp");
    std::fs::write(&open_hdr, "inline int foo(int x) { return x + 1; }\n").unwrap();
    std::fs::write(&unopened_hdr, "inline int bar(int x) { return x + 2; }\n").unwrap();
    std::fs::write(
        &main_cpp,
        "#include \"open_hdr.hpp\"\n#include \"unopened_hdr.hpp\"\nint main() { return foo(1) + bar(2); }\n",
    )
    .unwrap();
    std::fs::write(
        &other_cpp,
        "#include \"unopened_hdr.hpp\"\nint helper() { return bar(3); }\n",
    )
    .unwrap();
    let dir = ws.display().to_string().replace('\\', "/");
    std::fs::write(
        ws.join("compile_commands.json"),
        format!(
            "[{{\"directory\": \"{dir}\", \"file\": \"main.cpp\", \"arguments\": [\"clang++\", \"-c\", \"main.cpp\"]}},\n \
              {{\"directory\": \"{dir}\", \"file\": \"other.cpp\", \"arguments\": [\"clang++\", \"-c\", \"other.cpp\"]}}]\n"
        ),
    )
    .unwrap();

    let pool = LspPool::new(layout, Some(ws));
    // Open `open_hdr.hpp`, `main.cpp`, and `other.cpp` (keep `unopened_hdr.hpp` unopened).
    let d0 = pool.diagnostics(&open_hdr, Some(Duration::from_secs(8))).unwrap();
    assert!(d0.complete && d0.items.is_empty(), "{d0:?}");
    let d1 = pool.diagnostics(&main_cpp, Some(Duration::from_secs(8))).unwrap();
    assert!(d1.complete && d1.items.is_empty(), "{d1:?}");
    let d1_other = pool.diagnostics(&other_cpp, Some(Duration::from_secs(8))).unwrap();
    assert!(d1_other.complete && d1_other.items.is_empty(), "{d1_other:?}");
    // Repeated diagnostics on unchanged main.cpp must also complete promptly.
    let d1b = pool.diagnostics(&main_cpp, Some(Duration::from_secs(8))).unwrap();
    assert!(d1b.complete && d1b.items.is_empty(), "{d1b:?}");

    // 1. Edit the open header externally to break foo()'s arity -> main.cpp diagnostics must immediately report an error.
    std::fs::write(&open_hdr, "inline int foo(int x, int y) { return x + y; }\n").unwrap();
    let d2 = pool.diagnostics(&main_cpp, Some(Duration::from_secs(8))).unwrap();
    assert!(d2.complete, "{d2:?}");
    assert!(
        d2.items.iter().any(|d| d.severity == "error"),
        "expected clangd error after open header edit: {d2:?}"
    );
    // Restore open header -> error must clear.
    std::fs::write(&open_hdr, "inline int foo(int x) { return x + 1; }\n").unwrap();
    let d3 = pool.diagnostics(&main_cpp, Some(Duration::from_secs(8))).unwrap();
    assert!(
        d3.complete && d3.items.is_empty(),
        "expected clean after restore: {d3:?}"
    );

    // 2. Edit the UNOPENED header externally -> BOTH main.cpp and other.cpp must detect the broken call.
    std::fs::write(&unopened_hdr, "inline int bar(int x, int y) { return x + y; }\n").unwrap();
    let d4 = pool.diagnostics(&main_cpp, Some(Duration::from_secs(8))).unwrap();
    assert!(d4.complete, "{d4:?}");
    assert!(
        d4.items.iter().any(|d| d.severity == "error"),
        "expected clangd error on main.cpp after unopened header edit: {d4:?}"
    );
    let d5 = pool.diagnostics(&other_cpp, Some(Duration::from_secs(8))).unwrap();
    assert!(d5.complete, "{d5:?}");
    assert!(
        d5.items.iter().any(|d| d.severity == "error"),
        "expected clangd error on other.cpp after unopened header edit: {d5:?}"
    );

    pool.shutdown_all();
}

#[test]
fn mock_lsp_does_not_lock_workspace_dir_and_evicts_stale() {
    let tmp = tempfile::tempdir().unwrap();
    let mock_bin = compile_mock_lsp(tmp.path());

    // 1. Deleted workspace directory is NOT locked by the live LSP child and gets evicted.
    let ws_del = tmp.path().join("ephemeral_proj");
    std::fs::create_dir_all(ws_del.join("src")).unwrap();
    std::fs::write(
        ws_del.join("Cargo.toml"),
        "[package]\nname = \"eph\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let file_del = ws_del.join("src").join("lib.rs");
    std::fs::write(&file_del, "pub fn answer() -> i32 { 42 }\n").unwrap();

    let pool = LspPool::new(InstallLayout::new(tmp.path().join("anvil")), Some(ws_del.clone()))
        .with_server_override(
            LanguageKind::Rust,
            ServerCommand {
                program: mock_bin.clone(),
                args: Vec::new(),
                env: Vec::new(),
            },
        )
        .with_timeouts(
            Duration::from_secs(10),
            Duration::from_secs(10),
            Duration::from_secs(60),
        );

    let diags = pool.diagnostics(&file_del, Some(Duration::from_secs(3))).unwrap();
    assert!(diags.complete);
    assert!(pool.has_active_clients());

    // Deleting the workspace while the LSP process is still alive must succeed on Windows.
    std::fs::remove_dir_all(&ws_del).expect("LSP child must not hold a CWD lock on workspace_root");
    pool.evict_stale();
    assert!(
        !pool.has_active_clients(),
        "evict_stale should shut down servers whose workspace directory no longer exists"
    );

    // 2. Idle timeout evicts inactive servers cleanly.
    let ws_idle = tmp.path().join("idle_proj");
    std::fs::create_dir_all(ws_idle.join("src")).unwrap();
    std::fs::write(
        ws_idle.join("Cargo.toml"),
        "[package]\nname = \"idl\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let file_idle = ws_idle.join("src").join("lib.rs");
    std::fs::write(&file_idle, "pub fn answer() -> i32 { 42 }\n").unwrap();

    let idle_pool = LspPool::new(InstallLayout::new(tmp.path().join("anvil")), Some(ws_idle))
        .with_server_override(
            LanguageKind::Rust,
            ServerCommand {
                program: mock_bin,
                args: Vec::new(),
                env: Vec::new(),
            },
        )
        .with_timeouts(
            Duration::from_secs(10),
            Duration::from_secs(10),
            Duration::from_millis(80),
        );

    let _ = idle_pool.diagnostics(&file_idle, Some(Duration::from_secs(3))).unwrap();
    assert!(idle_pool.has_active_clients());
    std::thread::sleep(Duration::from_millis(120));
    idle_pool.evict_stale();
    assert!(!idle_pool.has_active_clients());
}

#[test]
fn real_clangd_does_not_lock_workspace_dir() {
    let layout = real_layout();
    let clangd = layout
        .toolchain_dir("llvm")
        .join("bin")
        .join(format!("clangd{}", std::env::consts::EXE_SUFFIX));
    if !clangd.is_file() {
        skip_real("real_clangd_does_not_lock_workspace_dir", "clangd missing");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("temp_c_proj");
    std::fs::create_dir_all(&ws).unwrap();
    let main_c = ws.join("main.c");
    std::fs::write(
        &main_c,
        "int add(int a, int b) { return a + b; }\nint main(void) { return add(1, 2); }\n",
    )
    .unwrap();

    let pool = LspPool::new(layout, Some(ws.clone()));
    let diags = pool.diagnostics(&main_c, Some(Duration::from_secs(8))).unwrap();
    assert!(diags.complete && diags.items.is_empty(), "{diags:?}");
    let hover = pool.hover(&main_c, 2, 25).unwrap();
    assert!(hover.is_some(), "expected clangd hover to work without workspace CWD");
    assert!(pool.has_active_clients());

    // Workspace deletion must succeed immediately while clangd is still running in the pool.
    std::fs::remove_dir_all(&ws).expect("clangd must not lock workspace directory on Windows");
    pool.evict_stale();
    assert!(!pool.has_active_clients());
}
