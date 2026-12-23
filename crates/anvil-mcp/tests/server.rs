//! Integration tests for `anvil-mcp` stdio JSON-RPC server.

use std::collections::VecDeque;
use std::io::{self, BufReader, Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anvil_core::paths::default_install_dir;
use anvil_core::{EnvMode, InstallLayout};
use anvil_mcp::tools::TOOL_COUNT;
use anvil_mcp::{serve_stdio, ToolRegistry};
use serde_json::{json, Value};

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

/// The server's stdout in a test, shared with [`ScriptedStdin`] so the client can wait for replies.
#[derive(Clone, Default)]
struct SharedOut(Arc<Mutex<Vec<u8>>>);

impl Write for SharedOut {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl SharedOut {
    fn messages(&self) -> Vec<Value> {
        let bytes = self.0.lock().unwrap().clone();
        String::from_utf8(bytes)
            .unwrap()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str::<Value>(l).expect("valid JSON line"))
            .collect()
    }
}

type Until = Box<dyn Fn(&[Value]) -> bool + Send>;

/// One step of a scripted MCP client.
enum Step {
    Send(Value),
    /// Wait until the server's output satisfies the predicate.
    Until(Until),
    Sleep(Duration),
}

fn until(done: impl Fn(&[Value]) -> bool + Send + 'static) -> Step {
    Step::Until(Box::new(done))
}

/// True when `msgs` holds the response (not a request or notification) for `id`.
fn answered(msgs: &[Value], id: &Value) -> bool {
    msgs.iter().any(|m| m.get("method").is_none() && &m["id"] == id)
}

/// The client's side of stdin. It reaches EOF only after its last step: EOF means the client
/// left, and the server then cancels and drops mutating tool calls.
struct ScriptedStdin {
    steps: VecDeque<Step>,
    pending: Cursor<Vec<u8>>,
    out: SharedOut,
}

impl Read for ScriptedStdin {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let n = self.pending.read(buf)?;
            if n > 0 {
                return Ok(n);
            }
            match self.steps.pop_front() {
                None => return Ok(0),
                Some(Step::Send(msg)) => self.pending = Cursor::new(format!("{msg}\n").into_bytes()),
                Some(Step::Sleep(d)) => thread::sleep(d),
                Some(Step::Until(done)) => {
                    let deadline = Instant::now() + Duration::from_secs(600);
                    while !done(&self.out.messages()) {
                        if Instant::now() > deadline {
                            return Err(io::Error::other(format!(
                                "scripted client timed out; server output: {:?}",
                                self.out.messages()
                            )));
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                }
            }
        }
    }
}

fn run_script(registry: &ToolRegistry, steps: Vec<Step>) -> Vec<Value> {
    let out = SharedOut::default();
    let stdin = ScriptedStdin {
        steps: steps.into(),
        pending: Cursor::new(Vec::new()),
        out: out.clone(),
    };
    serve_stdio(BufReader::new(stdin), &mut out.clone(), registry).unwrap();
    out.messages()
}

/// Send `requests`, then keep stdin open until every request that was not cancelled is answered.
fn run_session(registry: &ToolRegistry, requests: &[Value]) -> Vec<Value> {
    let cancelled: Vec<Value> = requests
        .iter()
        .filter(|r| r["method"] == "notifications/cancelled")
        .map(|r| r["params"]["requestId"].clone())
        .collect();
    let expected: Vec<Value> = requests
        .iter()
        .filter(|r| r.get("method").is_some() && r.get("id").is_some() && !cancelled.contains(&r["id"]))
        .map(|r| r["id"].clone())
        .collect();
    let mut steps: Vec<Step> = requests.iter().cloned().map(Step::Send).collect();
    steps.push(until(move |msgs| expected.iter().all(|id| answered(msgs, id))));
    run_script(registry, steps)
}

#[test]
fn invalid_utf8_line_gets_a_parse_error_and_the_session_continues() {
    let tmp = tempfile::tempdir().unwrap();
    let registry = ToolRegistry::new(
        InstallLayout::new(tmp.path().join("anvil")),
        tmp.path().to_path_buf(),
        EnvMode::Sandbox(tmp.path().join("sandbox")),
    );
    let mut input = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n".to_vec();
    input.extend_from_slice(b"\xff\xfe garbage\n");
    input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n");
    let mut output = Vec::new();
    serve_stdio(Cursor::new(input), &mut output, &registry).unwrap();
    let responses: Vec<Value> = String::from_utf8(output)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(responses.len(), 3, "{responses:?}");
    assert_eq!(responses[0]["id"], 1);
    assert_eq!(responses[1]["error"]["code"], -32700);
    assert_eq!(responses[2]["id"], 2, "the session survived the bad line");
}

fn parse_tool_payload(resp: &Value) -> (Value, bool) {
    let is_error = resp["result"]["isError"].as_bool().unwrap_or(false);
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    (serde_json::from_str(text).unwrap(), is_error)
}

#[test]
fn handshake_tools_list_skills_doctor_and_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let registry = ToolRegistry::new(
        InstallLayout::new(tmp.path().join("anvil")),
        tmp.path().to_path_buf(),
        EnvMode::Sandbox(tmp.path().join("sandbox")),
    );

    let responses = run_session(
        &registry,
        &[
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","id":2,"method":"ping"}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/list"}),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"guide_list","arguments":{}}}),
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"guide_read","arguments":{"name":"rust-systems"}}}),
            json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"anvil_doctor","arguments":{}}}),
            json!({"jsonrpc":"2.0","id":7,"method":"unknown/method"}),
            json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"no_such_tool","arguments":{}}}),
        ],
    );

    // Notification produced no response: 8 responses for 9 messages.
    assert_eq!(responses.len(), 8);
    let by_id = |id: u64| {
        responses
            .iter()
            .find(|r| r["id"] == id)
            .unwrap_or_else(|| panic!("missing response for id {id}: {responses:?}"))
    };
    assert_eq!(responses[0]["id"], 1);
    assert_eq!(responses[0]["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(responses[0]["result"]["serverInfo"]["name"], "anvil");
    assert_eq!(responses[1]["id"], 2);

    let tools = by_id(3)["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), TOOL_COUNT);
    for name in [
        "lsp_diagnostics",
        "lsp_implementation",
        "lsp_type_definition",
        "lsp_call_hierarchy",
        "cc_test",
        "run_program",
        "debug_run",
        "lsp_rename",
        "lsp_code_actions",
    ] {
        assert!(tools.iter().any(|t| t["name"] == name), "missing tool {name}");
    }
    // Every tool carries MCP annotations so clients can tell read-only tools apart.
    assert!(
        tools.iter().all(|t| t["annotations"]["readOnlyHint"].is_boolean()),
        "{tools:?}"
    );
    assert_eq!(
        tools.iter().find(|t| t["name"] == "lsp_hover").unwrap()["annotations"]["readOnlyHint"],
        true
    );
    assert!(tools.iter().any(|t| t["name"] == "rust_cargo"));
    assert!(tools.iter().any(|t| t["name"] == "cc_build"));

    let (guide_list, err) = parse_tool_payload(by_id(4));
    assert!(!err);
    let skill_count = anvil_agents::skills::embedded().len();
    assert_eq!(guide_list["count"], skill_count);
    assert_eq!(guide_list["guides"].as_array().unwrap().len(), skill_count);

    let (skill_doc, err) = parse_tool_payload(by_id(5));
    assert!(!err);
    assert_eq!(skill_doc["name"], "rust-systems");
    assert!(skill_doc["content"].as_str().unwrap().len() > 200);

    let (doctor, err) = parse_tool_payload(by_id(6));
    assert!(!err);
    // Compact by default: state status, tool problems only.
    assert_eq!(doctor["state"], "missing", "{doctor}");
    assert!(doctor["tools"]["problems"].is_array(), "{doctor}");
    assert!(doctor.get("hint").is_some());

    assert_eq!(by_id(7)["error"]["code"], -32601);

    // MCP 2025-06-18: an unknown tool is a protocol error, not a tool result.
    assert_eq!(by_id(8)["error"]["code"], -32602, "{:?}", by_id(8));
    assert!(by_id(8)["error"]["message"].as_str().unwrap().contains("no_such_tool"));
}

#[test]
fn rust_cargo_tool_returns_structured_diagnostics_on_real_crate() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("mini_crate");
    std::fs::create_dir_all(proj.join("src")).unwrap();
    std::fs::write(
        proj.join("Cargo.toml"),
        "[package]\nname = \"mini_crate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        proj.join("src").join("lib.rs"),
        "pub fn add(a: i32, b: i32) -> i32 { let x = 5; a + b }\n#[test] fn works() { assert_eq!(add(2, 3), 5); }\n",
    )
    .unwrap();

    let registry = ToolRegistry::new(
        InstallLayout::new(tmp.path().join("anvil")),
        proj.clone(),
        EnvMode::Sandbox(tmp.path().join("sandbox")),
    );

    // 1. Passing `cargo test` via MCP: returns structured warning diagnostics, test harness
    //    output in stdout, and reports `toolchain: "path"` + warning because layout is empty.
    let res = run_session(
        &registry,
        &[json!({
            "jsonrpc":"2.0",
            "id":1,
            "method":"tools/call",
            "params":{"name":"rust_cargo","arguments":{"action":"test"}}
        })],
    );
    let (payload, is_error) = parse_tool_payload(&res[0]);
    assert!(!is_error, "{payload}");
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["toolchain"], "path", "{payload}");
    let warnings = payload["warnings"].as_array().unwrap();
    assert!(
        warnings
            .iter()
            .any(|w| w.as_str().unwrap_or("").contains("falling back to PATH")),
        "expected PATH fallback warning: {payload}"
    );
    let diags = payload["diagnostics"].as_array().unwrap();
    assert!(
        diags.iter().any(|d| {
            d["level"] == "warning"
                && d["code"] == "unused_variables"
                && d["file"].as_str().is_some_and(|f| f.ends_with("lib.rs"))
                && d["line"] == 1
        }),
        "expected structured unused_variables warning from `cargo test`: {payload}"
    );
    // Test results are structured; raw harness output is dropped on success.
    assert_eq!(payload["tests"]["passed"], 1, "{payload}");
    assert_eq!(payload["tests"]["failed"], 0, "{payload}");
    assert!(payload.get("stdout").is_none(), "{payload}");
    assert!(
        payload["summary"].as_str().unwrap().contains("all 1 tests passed"),
        "{payload}"
    );

    // 2. Introduce compile error -> `rust_cargo` returns structured diagnostics for both `check` and `test`!
    std::fs::write(
        proj.join("src").join("lib.rs"),
        "pub fn broken() -> i32 { undefined_symbol }\n",
    )
    .unwrap();
    for (id, action) in [(2, "check"), (3, "test")] {
        let res = run_session(
            &registry,
            &[json!({
                "jsonrpc":"2.0",
                "id":id,
                "method":"tools/call",
                "params":{"name":"rust_cargo","arguments":{"action":action}}
            })],
        );
        let (payload, is_error) = parse_tool_payload(&res[0]);
        assert!(is_error, "action={action}: {payload}");
        assert_eq!(payload["ok"], false, "action={action}: {payload}");
        assert_eq!(payload["toolchain"], "path", "action={action}: {payload}");
        let diags = payload["diagnostics"].as_array().unwrap();
        assert!(
            !diags.is_empty(),
            "expected parsed compiler diagnostics for {action}: {payload}"
        );
        assert_eq!(diags[0]["code"], "E0425");
        assert_eq!(diags[0]["line"], 1);
        // Absolute, Windows-native paths.
        let f = diags[0]["file"].as_str().unwrap();
        assert!(Path::new(f).is_absolute() && !f.contains('/'), "{f}");
        assert!(
            payload["summary"].as_str().unwrap().contains("failed with 1 error"),
            "{payload}"
        );
    }

    // 3. Rich rustc diagnostics: primary label, help note and machine-applicable fix.
    std::fs::write(
        proj.join("src").join("lib.rs"),
        "pub fn s() -> String { let x: i32 = 1; let y: String = x; y }\n#[test] fn fails() { assert_eq!(1 + 1, 3); }\n",
    )
    .unwrap();
    let res = run_session(
        &registry,
        &[
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"rust_cargo","arguments":{"action":"check"}}}),
        ],
    );
    let (payload, _) = parse_tool_payload(&res[0]);
    let d = &payload["diagnostics"][0];
    assert_eq!(d["code"], "E0308", "{payload}");
    assert!(
        d["label"].as_str().unwrap().contains("expected `String`, found `i32`"),
        "{payload}"
    );
    assert!(d["notes"].as_array().is_some_and(|n| !n.is_empty()), "{payload}");
    assert!(
        d["fixes"][0]["replacement"].as_str().unwrap().contains("to_string"),
        "{payload}"
    );

    // 4. Failing test -> structured failure with message and location.
    std::fs::write(
        proj.join("src").join("lib.rs"),
        "pub fn two() -> i32 { 2 }\n#[test] fn fails() { assert_eq!(two(), 3); }\n",
    )
    .unwrap();
    let res = run_session(
        &registry,
        &[
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"rust_cargo","arguments":{"action":"test"}}}),
        ],
    );
    let (payload, is_error) = parse_tool_payload(&res[0]);
    assert!(is_error);
    let f = &payload["tests"]["failures"][0];
    assert_eq!(payload["tests"]["failed"], 1, "{payload}");
    assert_eq!(f["name"], "fails", "{payload}");
    assert_eq!(f["line"], 2, "{payload}");
    assert!(f["file"].as_str().unwrap().ends_with("lib.rs"), "{payload}");
    assert!(f["message"].as_str().unwrap().contains("right: 3"), "{payload}");
    assert!(
        payload["summary"]
            .as_str()
            .unwrap()
            .starts_with("cargo test: 1 of 1 tests failed"),
        "{payload}"
    );

    // 5. `fmt_check` reports structured diagnostics per unformatted hunk (no ANSI escapes or `\\?\`) and forwards `-p`.
    std::fs::write(proj.join("src").join("lib.rs"), "pub fn two()->i32{2}\n").unwrap();
    let res = run_session(
        &registry,
        &[
            json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"rust_cargo","arguments":{"action":"fmt_check","package":"mini_crate"}}}),
        ],
    );
    let (payload, is_error) = parse_tool_payload(&res[0]);
    assert!(is_error, "{payload}");
    let d = &payload["diagnostics"][0];
    assert_eq!(d["code"], "rustfmt", "{payload}");
    assert_eq!(d["line"], 1, "{payload}");
    let file = d["file"].as_str().unwrap();
    assert!(file.ends_with("lib.rs") && !file.starts_with(r"\\?\"), "{payload}");
    let diff = d["notes"][0].as_str().unwrap();
    assert!(diff.contains("diff:\n") && !diff.contains('\u{1b}'), "{payload}");

    // 6. `doc` returns structured rustdoc diagnostics (e.g. broken intra-doc link) with `--no-deps`.
    std::fs::write(
        proj.join("src").join("lib.rs"),
        "/// See [`MissingItem`].\npub fn two() -> i32 { 2 }\n",
    )
    .unwrap();
    let res = run_session(
        &registry,
        &[
            json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"rust_cargo","arguments":{"action":"doc"}}}),
        ],
    );
    let (payload, is_error) = parse_tool_payload(&res[0]);
    assert!(!is_error, "{payload}");
    assert!(
        payload["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "rustdoc::broken_intra_doc_links"),
        "expected structured rustdoc warning: {payload}"
    );

    // 7. `build` on a binary crate returns the built `.exe` in `output` and drops verbose `command`.
    std::fs::write(proj.join("src").join("main.rs"), "fn main() {}\n").unwrap();
    let res = run_session(
        &registry,
        &[
            json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"rust_cargo","arguments":{"action":"build"}}}),
        ],
    );
    let (payload, is_error) = parse_tool_payload(&res[0]);
    assert!(!is_error, "{payload}");
    assert!(
        payload["output"]
            .as_str()
            .is_some_and(|p| p.ends_with("mini_crate.exe")),
        "expected built binary in `output`: {payload}"
    );
    assert!(
        payload.get("command").is_none(),
        "non-verbose build drops command: {payload}"
    );
}

#[test]
fn rust_cargo_reports_anvil_toolchain_without_path_warning() {
    let tmp = tempfile::tempdir().unwrap();
    let layout = InstallLayout::new(tmp.path().join("anvil"));
    let rust_bin = layout.toolchain_dir("rust").join("bin");
    std::fs::create_dir_all(&rust_bin).unwrap();

    // Compile a tiny stub binary into `toolchains/rust/bin/cargo(.exe)` so the tool resolves from Anvil.
    let stub_src = tmp.path().join("stub_cargo.rs");
    std::fs::write(
        &stub_src,
        "fn main() { println!(\"running 1 test\\ntest stub ... ok\\ntest result: ok. 1 passed; 0 failed\"); }\n",
    )
    .unwrap();
    let stub_exe = rust_bin.join(format!("cargo{}", std::env::consts::EXE_SUFFIX));
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let mut cmd = std::process::Command::new(rustc);
    cmd.args(["--edition", "2021", "-C", "debuginfo=0"]);
    if cfg!(all(windows, target_env = "gnu", not(target_abi = "llvm"))) {
        cmd.args(["-C", "link-self-contained=yes"]);
    }
    let status = cmd
        .arg("-o")
        .arg(&stub_exe)
        .arg(&stub_src)
        .status()
        .expect("failed to compile stub cargo");
    assert!(status.success());

    // rust_cargo refuses a workspace without Cargo.toml before spawning cargo.
    std::fs::write(
        tmp.path().join("Cargo.toml"),
        "[package]\nname = \"stub\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();

    let registry = ToolRegistry::new(
        layout,
        tmp.path().to_path_buf(),
        EnvMode::Sandbox(tmp.path().join("sandbox")),
    );
    let res = run_session(
        &registry,
        &[
            json!({
                "jsonrpc":"2.0",
                "id":1,
                "method":"tools/call",
                "params":{"name":"rust_cargo","arguments":{"action":"test"}}
            }),
            json!({
                "jsonrpc":"2.0",
                "id":2,
                "method":"tools/call",
                "params":{"name":"rust_cargo","arguments":{"action":"test","verbose":true}}
            }),
        ],
    );
    let (payload, is_error) = parse_tool_payload(&res[0]);
    assert!(!is_error, "{payload}");
    assert_eq!(payload["ok"], true);
    // Only a tool taken from the PATH is worth a field.
    assert!(payload.get("toolchain").is_none(), "{payload}");
    assert!(payload.get("warnings").is_none(), "no Anvil warnings: {payload}");
    assert!(
        payload.get("command").is_none(),
        "compact report omits command: {payload}"
    );
    let (verbose_payload, is_error) = parse_tool_payload(&res[1]);
    assert!(!is_error, "{verbose_payload}");
    assert_eq!(verbose_payload["command"][0], stub_exe.display().to_string());
}

#[test]
fn cc_build_single_file_outputs_next_to_source_and_deduplicates_default_flags() {
    let tmp = tempfile::tempdir().unwrap();
    let layout = InstallLayout::new(tmp.path().join("anvil"));
    let llvm_bin = layout.toolchain_dir("llvm").join("bin");
    std::fs::create_dir_all(&llvm_bin).unwrap();

    // Stub clang binary so this test verifies exact argv + output path deterministically.
    let stub_src = tmp.path().join("stub_clang.rs");
    std::fs::write(&stub_src, "fn main() {}\n").unwrap();
    let stub_clang = llvm_bin.join(format!("clang{}", std::env::consts::EXE_SUFFIX));
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let mut cmd = std::process::Command::new(rustc);
    cmd.args(["--edition", "2021", "-C", "debuginfo=0"]);
    if cfg!(all(windows, target_env = "gnu", not(target_abi = "llvm"))) {
        cmd.args(["-C", "link-self-contained=yes"]);
    }
    let status = cmd
        .arg("-o")
        .arg(&stub_clang)
        .arg(&stub_src)
        .status()
        .expect("failed to compile stub clang");
    assert!(status.success());

    // Server default workspace is separate from the C source file directory (Bug B).
    let server_cwd = tmp.path().join("server_cwd");
    let src_dir = tmp.path().join("other").join("ctest");
    std::fs::create_dir_all(&server_cwd).unwrap();
    std::fs::create_dir_all(&src_dir).unwrap();
    let src_file = src_dir.join("main.c");
    std::fs::write(&src_file, "int main(void) { return 0; }\n").unwrap();
    let expected_exe = src_dir.join(format!("main{}", std::env::consts::EXE_SUFFIX));

    let registry = ToolRegistry::new(layout, server_cwd.clone(), EnvMode::Sandbox(tmp.path().join("sandbox")));

    // 1. Passing extra_args=["-Wall", "-Wextra", "-O2"] without `output` or `workspace`:
    //    - Bug B: output goes next to main.c, NOT in server_cwd.
    //    - Bug C: -Wall and -Wextra each appear exactly once.
    let responses = run_session(
        &registry,
        &[
            json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
            json!({
                "jsonrpc":"2.0",
                "id":2,
                "method":"tools/call",
                "params":{
                    "name":"cc_build",
                    "arguments":{
                        "file": src_file.display().to_string(),
                        "extra_args": ["-Wall", "-Wextra", "-O2"],
                        "verbose": true
                    }
                }
            }),
            json!({
                "jsonrpc":"2.0",
                "id":3,
                "method":"tools/call",
                "params":{
                    "name":"cc_build",
                    "arguments":{
                        "file": src_file.display().to_string(),
                        "verbose": true
                    }
                }
            }),
            json!({
                "jsonrpc":"2.0",
                "id":4,
                "method":"tools/call",
                "params":{
                    "name":"cc_build",
                    "arguments":{
                        "file": src_file.display().to_string(),
                        "extra_args": ["-Wall", "-std=c17"],
                        "verbose": true
                    }
                }
            }),
            json!({
                "jsonrpc":"2.0",
                "id":5,
                "method":"tools/call",
                "params":{
                    "name":"cc_build",
                    "arguments":{
                        "file": src_file.display().to_string(),
                        "extra_args": ["-o", "custom.exe"],
                        "verbose": true
                    }
                }
            }),
        ],
    );

    // Tool schema documents default output placement alongside the source file.
    let tools = responses[0]["result"]["tools"].as_array().unwrap();
    let cc_tool = tools.iter().find(|t| t["name"] == "cc_build").unwrap();
    assert!(
        cc_tool["description"]
            .as_str()
            .unwrap()
            .contains("alongside the source file"),
        "{cc_tool}"
    );
    assert!(
        cc_tool["inputSchema"]["properties"]["output"]["description"]
            .as_str()
            .unwrap()
            .contains("alongside the source file"),
        "{cc_tool}"
    );

    // Call 1: extra_args = ["-Wall", "-Wextra", "-O2"]
    let (p1, err1) = parse_tool_payload(&responses[1]);
    assert!(!err1, "{p1}");
    let cmd1: Vec<&str> = p1["command"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    let o_pos = cmd1.iter().position(|&a| a == "-o").expect("-o flag present");
    assert_eq!(cmd1[o_pos + 1], expected_exe.display().to_string(), "{cmd1:?}");
    assert_ne!(
        cmd1[o_pos + 1],
        server_cwd
            .join(format!("main{}", std::env::consts::EXE_SUFFIX))
            .display()
            .to_string(),
        "must not write executable into server cwd: {cmd1:?}"
    );
    assert_eq!(cmd1.iter().filter(|&&a| a == "-Wall").count(), 1, "{cmd1:?}");
    assert_eq!(cmd1.iter().filter(|&&a| a == "-Wextra").count(), 1, "{cmd1:?}");
    assert_eq!(cmd1.iter().filter(|&&a| a == "-O2").count(), 1, "{cmd1:?}");

    // Call 2: no extra_args -> defaults -Wall and -Wextra still included once each.
    let (p2, err2) = parse_tool_payload(&responses[2]);
    assert!(!err2, "{p2}");
    let cmd2: Vec<&str> = p2["command"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(cmd2.iter().filter(|&&a| a == "-Wall").count(), 1, "{cmd2:?}");
    assert_eq!(cmd2.iter().filter(|&&a| a == "-Wextra").count(), 1, "{cmd2:?}");

    // Call 3: extra_args = ["-Wall", "-std=c17"] -> -Wextra added once, -Wall once, -std=c17 once.
    let (p3, err3) = parse_tool_payload(&responses[3]);
    assert!(!err3, "{p3}");
    let cmd3: Vec<&str> = p3["command"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(cmd3.iter().filter(|&&a| a == "-Wall").count(), 1, "{cmd3:?}");
    assert_eq!(cmd3.iter().filter(|&&a| a == "-Wextra").count(), 1, "{cmd3:?}");
    assert_eq!(cmd3.iter().filter(|&&a| a == "-std=c17").count(), 1, "{cmd3:?}");
    assert!(!cmd3.contains(&"-static"), "C file should not force -static by default");

    // Call 4: extra_args = ["-o", "custom.exe"] -> no duplicate `-o` injected.
    let (p4, err4) = parse_tool_payload(&responses[4]);
    assert!(!err4, "{p4}");
    let cmd4: Vec<&str> = p4["command"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(cmd4.iter().filter(|&&a| a == "-o").count(), 1, "{cmd4:?}");
    let o_pos4 = cmd4.iter().position(|&a| a == "-o").unwrap();
    assert_eq!(cmd4[o_pos4 + 1], "custom.exe", "{cmd4:?}");
}

#[test]
fn cc_build_single_cpp_file_defaults_to_static_unless_sanitized_or_disabled() {
    let tmp = tempfile::tempdir().unwrap();
    let layout = InstallLayout::new(tmp.path().join("anvil"));
    let llvm_bin = layout.toolchain_dir("llvm").join("bin");
    std::fs::create_dir_all(&llvm_bin).unwrap();

    let stub_src = tmp.path().join("stub_clangxx.rs");
    std::fs::write(&stub_src, "fn main() {}\n").unwrap();
    let stub_clangxx = llvm_bin.join(format!("clang++{}", std::env::consts::EXE_SUFFIX));
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let mut cmd = std::process::Command::new(rustc);
    cmd.args(["--edition", "2021", "-C", "debuginfo=0"]);
    if cfg!(all(windows, target_env = "gnu", not(target_abi = "llvm"))) {
        cmd.args(["-C", "link-self-contained=yes"]);
    }
    let status = cmd
        .arg("-o")
        .arg(&stub_clangxx)
        .arg(&stub_src)
        .status()
        .expect("failed to compile stub clang++");
    assert!(status.success());

    let cpp_file = tmp.path().join("hello.cpp");
    std::fs::write(&cpp_file, "int main() { return 0; }\n").unwrap();

    let registry = ToolRegistry::new(
        layout,
        tmp.path().to_path_buf(),
        EnvMode::Sandbox(tmp.path().join("sandbox")),
    );
    let responses = run_session(
        &registry,
        &[
            json!({
                "jsonrpc":"2.0",
                "id":1,
                "method":"tools/call",
                "params":{"name":"cc_build","arguments":{"file": cpp_file.display().to_string(), "verbose": true}}
            }),
            json!({
                "jsonrpc":"2.0",
                "id":2,
                "method":"tools/call",
                "params":{"name":"cc_build","arguments":{"file": cpp_file.display().to_string(), "static_link": false, "verbose": true}}
            }),
            json!({
                "jsonrpc":"2.0",
                "id":3,
                "method":"tools/call",
                "params":{"name":"cc_build","arguments":{"file": cpp_file.display().to_string(), "extra_args": ["-fsanitize=address,undefined"], "verbose": true}}
            }),
        ],
    );

    let (p1, err1) = parse_tool_payload(&responses[0]);
    assert!(!err1, "{p1}");
    let cmd1: Vec<&str> = p1["command"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(
        cmd1.contains(&"-static"),
        "C++ single-file should default to -static: {cmd1:?}"
    );

    let (p2, err2) = parse_tool_payload(&responses[1]);
    assert!(!err2, "{p2}");
    let cmd2: Vec<&str> = p2["command"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(
        !cmd2.contains(&"-static"),
        "static_link=false should disable -static: {cmd2:?}"
    );

    let (p3, err3) = parse_tool_payload(&responses[2]);
    assert!(!err3, "{p3}");
    let cmd3: Vec<&str> = p3["command"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(
        !cmd3.contains(&"-static"),
        "sanitizers must not inject -static: {cmd3:?}"
    );
}

#[test]
fn skills_are_exposed_as_resources_and_prompts() {
    let tmp = tempfile::tempdir().unwrap();
    let registry = ToolRegistry::new(
        InstallLayout::new(tmp.path().join("anvil")),
        tmp.path().to_path_buf(),
        EnvMode::Sandbox(tmp.path().join("sandbox")),
    );
    let r = run_session(
        &registry,
        &[
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}),
            json!({"jsonrpc":"2.0","id":2,"method":"resources/list"}),
            json!({"jsonrpc":"2.0","id":3,"method":"resources/read","params":{"uri":"anvil://skills/rust-systems"}}),
            json!({"jsonrpc":"2.0","id":4,"method":"prompts/list"}),
            json!({"jsonrpc":"2.0","id":5,"method":"prompts/get","params":{"name":"c-modern"}}),
            json!({"jsonrpc":"2.0","id":6,"method":"resources/read","params":{"uri":"anvil://skills/nope"}}),
        ],
    );
    let caps = &r[0]["result"]["capabilities"];
    assert!(caps["resources"].is_object() && caps["prompts"].is_object(), "{caps}");
    assert!(r[0]["result"]["instructions"].as_str().unwrap().contains("debug_run"));
    let skill_count = anvil_agents::skills::embedded().len();
    assert_eq!(r[1]["result"]["resources"].as_array().unwrap().len(), skill_count);
    assert_eq!(r[2]["result"]["contents"][0]["mimeType"], "text/markdown");
    assert!(r[2]["result"]["contents"][0]["text"].as_str().unwrap().len() > 200);
    assert_eq!(r[3]["result"]["prompts"].as_array().unwrap().len(), skill_count);
    assert_eq!(r[4]["result"]["messages"][0]["role"], "user");
    assert_eq!(r[5]["error"]["code"], -32002);
}

fn system32(exe: &str) -> String {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    format!(r"{root}\System32\{exe}")
}

#[test]
fn tool_calls_can_be_cancelled_and_report_progress() {
    let tmp = tempfile::tempdir().unwrap();
    let registry = ToolRegistry::new(
        InstallLayout::new(tmp.path().join("anvil")),
        tmp.path().to_path_buf(),
        EnvMode::Sandbox(tmp.path().join("sandbox")),
    );
    let started = Instant::now();
    let r = run_script(
        &registry,
        vec![
            Step::Send(
                json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"run_program","_meta":{"progressToken":"long"},"arguments":{"program": system32("PING.EXE"), "args":["-n","60","127.0.0.1"]}}}),
            ),
            // Cancel only once the child is running and has reported progress, so the in-flight
            // path (cancel flag, process-tree kill) is what stops it.
            until(|msgs| msgs.iter().any(|m| m["params"]["progressToken"] == "long")),
            Step::Send(
                json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1,"reason":"user"}}),
            ),
            Step::Send(json!({"jsonrpc":"2.0","id":2,"method":"ping"})),
            Step::Send(
                json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"run_program","_meta":{"progressToken":"tok"},"arguments":{"program": system32("PING.EXE"), "args":["-n","4","127.0.0.1"]}}}),
            ),
            until(|msgs| answered(msgs, &json!(2)) && answered(msgs, &json!(3))),
        ],
    );
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "cancel did not stop the running 60 s child"
    );
    assert!(
        r.iter().all(|m| m["id"] != 1),
        "cancelled request must get no response: {r:?}"
    );
    assert!(r.iter().any(|m| m["id"] == 2), "{r:?}");
    let progress: Vec<&Value> = r.iter().filter(|m| m["method"] == "notifications/progress").collect();
    assert!(progress.iter().any(|m| m["params"]["progressToken"] == "tok"), "{r:?}");
    assert!(progress
        .iter()
        .all(|m| m["params"]["progressToken"] == "tok" || m["params"]["progressToken"] == "long"));
    let last = r.last().unwrap();
    assert_eq!(last["id"], 3, "result comes after its progress notifications: {r:?}");
    let (payload, is_error) = parse_tool_payload(last);
    assert!(!is_error, "{payload}");
    assert_eq!(payload["exit_code"], 0);
    assert!(payload["stdout"].as_str().unwrap().contains("127.0.0.1"), "{payload}");
}

#[test]
fn stdin_eof_drops_queued_mutating_calls_and_still_answers_read_only_ones() {
    let tmp = tempfile::tempdir().unwrap();
    let marker = tmp.path().join("written_after_eof.txt");
    let registry = ToolRegistry::new(
        InstallLayout::new(tmp.path().join("anvil")),
        tmp.path().to_path_buf(),
        EnvMode::Sandbox(tmp.path().join("sandbox")),
    );
    let input: String = [
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"run_program","arguments":{"program": system32("PING.EXE"), "args":["-n","10","127.0.0.1"]}}}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"run_program","arguments":{"program": system32("cmd.exe"), "args":["/C", format!("echo boom > \"{}\"", marker.display())]}}}),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"guide_list","arguments":{}}}),
        json!({"jsonrpc":"2.0","id":4,"method":"ping"}),
    ]
    .iter()
    .map(|m| format!("{m}\n"))
    .collect();
    let started = Instant::now();
    let mut output = Vec::new();
    // A `Cursor` reaches EOF right after the last line: the client has gone away.
    serve_stdio(Cursor::new(input.into_bytes()), &mut output, &registry).unwrap();
    let r: Vec<Value> = String::from_utf8(output)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(
        started.elapsed() < Duration::from_secs(7),
        "the 10 s run was not cancelled on EOF"
    );
    assert!(r.iter().all(|m| m["id"] != 1 && m["id"] != 2), "{r:?}");
    let guides = r.iter().find(|m| m["id"] == 3).unwrap_or_else(|| panic!("{r:?}"));
    assert_eq!(guides["result"]["isError"], false, "{r:?}");
    assert!(r.iter().any(|m| m["id"] == 4), "{r:?}");
    thread::sleep(Duration::from_millis(300));
    assert!(!marker.exists(), "a queued mutating call started after stdin EOF");
}

#[test]
fn catalogue_requests_are_answered_while_tool_calls_wait() {
    let tmp = tempfile::tempdir().unwrap();
    let registry = ToolRegistry::new(
        InstallLayout::new(tmp.path().join("anvil")),
        tmp.path().to_path_buf(),
        EnvMode::Sandbox(tmp.path().join("sandbox")),
    );
    let ping = |n: &str| json!({"program": system32("PING.EXE"), "args":["-n", n, "127.0.0.1"]});
    let r = run_session(
        &registry,
        &[
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"run_program","arguments":ping("3")}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"run_program","arguments":ping("2")}}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/list"}),
            json!({"jsonrpc":"2.0","id":4,"method":"prompts/list"}),
            json!({"jsonrpc":"2.0","id":5,"method":"resources/list"}),
            json!({"jsonrpc":"2.0","id":6,"method":"ping"}),
            // A reserved device name must not open (and block on) the console.
            json!({"jsonrpc":"2.0","id":7,"method":"prompts/get","params":{"name":"con"}}),
            json!({"jsonrpc":"2.0","id":8,"method":"resources/read","params":{"uri":"anvil://skills/CON"}}),
        ],
    );
    let pos = |id: i64| {
        r.iter()
            .position(|m| m.get("method").is_none() && m["id"] == id)
            .unwrap_or_else(|| panic!("no response for {id}: {r:?}"))
    };
    for id in 3..=8 {
        assert!(pos(id) < pos(1), "id {id} waited behind a queued tool call: {r:?}");
    }
    assert_eq!(r[pos(7)]["error"]["code"], -32602, "{r:?}");
    assert_eq!(r[pos(8)]["error"]["code"], -32002, "{r:?}");
    assert!(pos(1) < pos(2), "mutating calls stay FIFO: {r:?}");
}

#[test]
fn first_tool_call_waits_for_a_late_roots_answer() {
    let tmp = tempfile::tempdir().unwrap();
    let initial = tmp.path().join("initial");
    let late_root = tmp.path().join("late_root");
    std::fs::create_dir_all(&initial).unwrap();
    std::fs::create_dir_all(&late_root).unwrap();
    let registry = ToolRegistry::new(
        InstallLayout::new(tmp.path().join("anvil")),
        initial,
        EnvMode::Sandbox(tmp.path().join("sandbox")),
    );
    let root_uri = anvil_lsp::path_to_uri(&late_root).unwrap();
    let r = run_script(
        &registry,
        vec![
            Step::Send(
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{"roots":{}}}}),
            ),
            Step::Send(json!({"jsonrpc":"2.0","method":"notifications/initialized"})),
            Step::Send(
                json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"rust_cargo","arguments":{"action":"check"}}}),
            ),
            until(|msgs| msgs.iter().any(|m| m["method"] == "roots/list")),
            // Later than the old 250 ms budget, well within the current one.
            Step::Sleep(Duration::from_millis(700)),
            Step::Send(json!({"jsonrpc":"2.0","id":"anvil-roots-1","result":{"roots":[{"uri": root_uri}]}})),
            until(|msgs| answered(msgs, &json!(2))),
        ],
    );
    let reply = r.iter().find(|m| m["id"] == 2).unwrap();
    let (payload, is_error) = parse_tool_payload(reply);
    assert!(is_error, "{payload}");
    assert!(
        payload["error"].as_str().unwrap().contains("late_root"),
        "the call ran before the roots answer: {payload}"
    );
}

#[test]
fn no_progress_notification_follows_its_call_response() {
    let tmp = tempfile::tempdir().unwrap();
    let registry = ToolRegistry::new(
        InstallLayout::new(tmp.path().join("anvil")),
        tmp.path().to_path_buf(),
        EnvMode::Sandbox(tmp.path().join("sandbox")),
    );
    let calls: Vec<Value> = (1..=3)
        .map(|id| {
            json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"run_program","_meta":{"progressToken":format!("tok{id}")},"arguments":{"program": system32("PING.EXE"), "args":["-n","2","127.0.0.1"]}}})
        })
        .collect();
    let r = run_session(&registry, &calls);
    for id in 1..=3 {
        let token = format!("tok{id}");
        let response = r
            .iter()
            .position(|m| m["id"] == id)
            .unwrap_or_else(|| panic!("no response for {id}: {r:?}"));
        assert!(
            r[response + 1..]
                .iter()
                .all(|m| m["params"]["progressToken"] != token.as_str()),
            "progress for {token} written after its response: {r:?}"
        );
    }
}

#[test]
fn queued_tool_call_cancelled_before_start_is_skipped() {
    let tmp = tempfile::tempdir().unwrap();
    let marker = tmp.path().join("should_not_exist.txt");
    let registry = ToolRegistry::new(
        InstallLayout::new(tmp.path().join("anvil")),
        tmp.path().to_path_buf(),
        EnvMode::Sandbox(tmp.path().join("sandbox")),
    );
    let r = run_session(
        &registry,
        &[
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"run_program","arguments":{"program": system32("PING.EXE"), "args":["-n","2","127.0.0.1"]}}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"run_program","arguments":{"program": system32("cmd.exe"), "args":["/C", format!("echo boom > \"{}\"", marker.display())]}}}),
            json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":2,"reason":"user"}}),
            json!({"jsonrpc":"2.0","id":3,"method":"ping"}),
        ],
    );
    assert!(r.iter().any(|m| m["id"] == 1), "{r:?}");
    assert!(
        r.iter().all(|m| m["id"] != 2),
        "queued & cancelled call must not respond: {r:?}"
    );
    assert!(r.iter().any(|m| m["id"] == 3), "{r:?}");
    assert!(!marker.exists(), "queued & cancelled call must never have executed");
}

#[test]
fn run_program_feeds_stdin_and_decodes_crashes() {
    let tmp = tempfile::tempdir().unwrap();
    let registry = ToolRegistry::new(
        InstallLayout::new(tmp.path().join("anvil")),
        tmp.path().to_path_buf(),
        EnvMode::Sandbox(tmp.path().join("sandbox")),
    );
    let r = run_session(
        &registry,
        &[
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"run_program","arguments":{"program": system32("cmd.exe"), "args":["/C","exit -1073741819"]}}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"run_program","arguments":{"program": system32("findstr.exe"), "args":["anvil"], "stdin":"one\r\nanvil two\r\n"}}}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"run_program","arguments":{"program": "missing_program"}}}),
        ],
    );
    let (crash, is_error) = parse_tool_payload(&r[0]);
    assert!(is_error);
    assert!(crash["crash"].as_str().unwrap().contains("access violation"), "{crash}");
    assert!(crash["summary"].as_str().unwrap().contains("debug_run"), "{crash}");
    let (found, is_error) = parse_tool_payload(&r[1]);
    assert!(!is_error, "{found}");
    assert_eq!(found["stdout"], "anvil two", "{found}");
    let (missing, is_error) = parse_tool_payload(&r[2]);
    assert!(
        is_error && missing["error"].as_str().unwrap().contains("program not found"),
        "{missing}"
    );
}

/// Full C/C++ loop against the real Anvil toolchain (skipped when not installed):
/// linker errors, fix-its, CMake warnings, CTest failures and an LLDB backtrace.
#[test]
fn real_cc_build_test_run_and_debug_loop() {
    let layout = real_layout();
    let clangxx = layout.toolchain_dir("llvm").join("bin").join("clang++.exe");
    let cmake = layout.toolchain_dir("build-tools").join("bin").join("cmake.exe");
    if !clangxx.is_file() || !cmake.is_file() {
        skip_real(
            "real_cc_build_test_run_and_debug_loop",
            "Anvil toolchains not installed",
        );
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("cc");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    let w = |rel: &str, text: &str| std::fs::write(ws.join(rel), text).unwrap();
    w("src/util.h", "#pragma once\nint add(int a, int b);\n");
    w(
        "src/util.cpp",
        "#include \"util.h\"\nint add(int a, int b) { return a + b; }\n",
    );
    w(
        "src/main.cpp",
        "#include \"util.h\"\nint main() {\n    int unused = 5;\n    return add(1, 2) == 3 ? 0 : 1;\n}\n",
    );
    w("src/bad_test.cpp", "#include \"util.h\"\n#include <cstdio>\nint main() { std::puts(\"expected 4\"); return add(2, 2) == 5 ? 0 : 1; }\n");
    w(
        "src/crash.cpp",
        "int deref(int* p) { return *p; }\nint main() { int* p = nullptr; return deref(p); }\n",
    );
    w("src/semi.cpp", "int main() {\n    int x = 1\n    return x;\n}\n");
    w(
        "CMakeLists.txt",
        "cmake_minimum_required(VERSION 3.20)\nproject(cc CXX)\nadd_executable(app src/main.cpp src/util.cpp)\nadd_executable(bad_test src/bad_test.cpp src/util.cpp)\nenable_testing()\nadd_test(NAME app_runs COMMAND app)\nadd_test(NAME bad COMMAND bad_test)\n",
    );
    let registry = ToolRegistry::new(layout, ws.clone(), EnvMode::Sandbox(tmp.path().join("sandbox")));
    let call = |id: u64, name: &str, args: Value| {
        let r = run_session(
            &registry,
            &[json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":args}})],
        );
        parse_tool_payload(&r[0])
    };
    let main_cpp = ws.join("src").join("main.cpp").display().to_string();

    // Single file missing util.cpp: the linker error is a structured diagnostic.
    let (p, err) = call(1, "cc_build", json!({ "file": main_cpp }));
    assert!(err, "{p}");
    let linker: Vec<&Value> = p["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["code"] == "linker")
        .collect();
    assert!(
        linker.iter().any(|d| d["message"]
            .as_str()
            .unwrap()
            .contains("undefined symbol: add(int, int)")),
        "{p}"
    );
    assert!(p["summary"].as_str().unwrap().contains("failed with 1 error"), "{p}");
    assert!(
        p["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "-Wunused-variable"),
        "{p}"
    );

    // Both files -> links; `output` points at the .exe.
    let util_cpp = ws.join("src").join("util.cpp").display().to_string();
    let (p, err) = call(2, "cc_build", json!({ "files": [main_cpp, util_cpp] }));
    assert!(!err, "{p}");
    assert!(p["output"].as_str().unwrap().ends_with("main.exe"), "{p}");

    // Fix-its become `fixes` with exact replacement text.
    let (p, _) = call(
        3,
        "cc_build",
        json!({ "file": ws.join("src").join("semi.cpp").display().to_string() }),
    );
    let fix = &p["diagnostics"][0]["fixes"][0];
    assert_eq!(fix["replacement"], ";", "{p}");
    assert_eq!((fix["line"].as_u64(), fix["col"].as_u64()), (Some(2), Some(14)), "{p}");

    // Fresh CMake build dir gets -Wall -Wextra and reports all built executables.
    let (p, err) = call(4, "cc_build", json!({}));
    assert!(!err, "{p}");
    assert!(
        p["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "-Wunused-variable"),
        "{p}"
    );
    assert!(p.get("stdout").is_none(), "success drops raw output: {p}");
    let exes = p["executables"].as_array().unwrap();
    assert!(
        exes.iter().any(|e| e.as_str().unwrap().ends_with("app.exe"))
            && exes.iter().any(|e| e.as_str().unwrap().ends_with("bad_test.exe")),
        "expected CMake executables in report: {p}"
    );

    // Repeat CMake build skips configure and still returns executables.
    let (p, err) = call(41, "cc_build", json!({}));
    assert!(!err, "{p}");
    assert_eq!(p["executables"].as_array().unwrap().len(), 2, "{p}");

    // CTest: one pass, one failure with its output.
    let (p, err) = call(5, "cc_test", json!({}));
    assert!(err, "{p}");
    assert_eq!(p["tests"]["passed"], 1, "{p}");
    assert_eq!(p["tests"]["failures"][0]["name"], "bad", "{p}");
    assert!(
        p["tests"]["failures"][0]["message"]
            .as_str()
            .unwrap()
            .contains("expected 4"),
        "{p}"
    );

    // Crash under LLDB -> stop reason + backtrace with source lines; redundant transcript omitted by default.
    let crash_cpp = ws.join("src").join("crash.cpp").display().to_string();
    let (p, err) = call(6, "cc_build", json!({ "file": crash_cpp }));
    assert!(!err, "{p}");
    let exe = p["output"].as_str().unwrap().to_string();
    let (p, err) = call(7, "run_program", json!({ "program": exe }));
    assert!(err && p["crash"].as_str().unwrap().contains("access violation"), "{p}");
    let (p, err) = call(8, "debug_run", json!({ "program": exe }));
    assert!(!err, "{p}");
    assert!(p["summary"].as_str().unwrap().starts_with("crashed"), "{p}");
    assert!(p.get("transcript").is_none() && p["transcript_omitted"] == true, "{p}");
    let top = &p["backtrace"][0];
    assert!(top["function"].as_str().unwrap().starts_with("deref"), "{p}");
    assert_eq!(
        (top["file"].as_str(), top["line"].as_u64()),
        (Some(ws.join("src\\crash.cpp").to_str().unwrap()), Some(1)),
        "{p}"
    );
    // Relative path breakpoint (`src/crash.cpp:2`) + custom command keeps transcript.
    let (p, err) = call(
        9,
        "debug_run",
        json!({ "program": exe, "breakpoints": ["src/crash.cpp:2"], "commands": ["p p"] }),
    );
    assert!(!err, "{p}");
    assert!(p["stop_reason"].as_str().unwrap().starts_with("breakpoint"), "{p}");
    assert!(
        p["transcript"].as_str().is_some_and(|t| !t.is_empty()),
        "custom commands must keep transcript: {p}"
    );
    assert!(
        p["variables"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str().unwrap().contains(" p = ")),
        "{p}"
    );

    // clang-tidy without `.clang-tidy` or `build_dir`: uses Anvil default checks and finds `build/compile_commands.json`.
    let (p, err) = call(
        10,
        "cc_lint",
        json!({ "mode": "check", "files": [main_cpp], "verbose": true }),
    );
    assert!(!err, "{p}");
    assert!(
        p["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap().contains("no .clang-tidy found")),
        "{p}"
    );
    assert!(
        p["command"].as_array().unwrap().iter().any(|a| a == "-p"),
        "should auto-detect build/compile_commands.json: {p}"
    );

    // cc_format: `check` reports badly formatted code (grouped per file in compact mode), `fix` rewrites it, then `check` passes.
    w("src/fmt_me.cpp", "int   main( ){return 0;}\n");
    let fmt_me = ws.join("src").join("fmt_me.cpp").display().to_string();
    let (p, err) = call(13, "cc_format", json!({ "mode": "check", "file": fmt_me }));
    assert!(err, "unformatted file must fail the check: {p}");
    assert_eq!(
        p["diagnostics"].as_array().unwrap().len(),
        1,
        "compact cc_format should collapse violations per file: {p}"
    );
    assert!(
        p["diagnostics"][0]["message"]
            .as_str()
            .unwrap()
            .contains("cc_format mode=fix"),
        "{p}"
    );
    let (p, err) = call(14, "cc_format", json!({ "mode": "fix", "file": fmt_me }));
    assert!(!err, "{p}");
    let (p, err) = call(15, "cc_format", json!({ "mode": "check", "file": fmt_me }));
    assert!(!err, "formatted file must pass the check: {p}");
    // Non-standalone C++ build (`static_link: false`) warns about libc++.dll, `run_program` names it in `missing_dlls`
    // and suggests `anvil_env: true`, and `anvil_env: true` runs it cleanly.
    w(
        "src/dyn_cpp.cpp",
        "#include <iostream>\nint main() { std::cout << \"dyn ok\\n\"; return 0; }\n",
    );
    let dyn_cpp = ws.join("src").join("dyn_cpp.cpp").display().to_string();
    let (p, err) = call(11, "cc_build", json!({ "file": dyn_cpp, "static_link": false }));
    assert!(!err, "{p}");
    let dyn_exe = p["output"].as_str().unwrap().to_string();
    assert!(
        p["warnings"].as_array().unwrap().iter().any(|w| {
            let s = w.as_str().unwrap();
            s.contains("not standalone") && s.contains("libc++.dll")
        }),
        "{p}"
    );
    let (p, err) = call(12, "run_program", json!({ "program": dyn_exe }));
    assert!(err, "{p}");
    assert!(
        p["missing_dlls"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d.as_str().unwrap().eq_ignore_ascii_case("libc++.dll")),
        "{p}"
    );
    assert!(p["summary"].as_str().unwrap().contains("anvil_env: true"), "{p}");
    let (p, err) = call(13, "run_program", json!({ "program": dyn_exe, "anvil_env": true }));
    assert!(!err, "{p}");
    assert_eq!(p["stdout"], "dyn ok", "{p}");

    // Cold clangd workspace symbol search primes from `build/compile_commands.json` and ranks project matches first.
    let (p, err) = call(
        14,
        "lsp_symbols",
        json!({ "query": "add", "workspace": ws.display().to_string(), "language": "cpp" }),
    );
    assert!(!err, "{p}");
    assert!(
        p["symbols"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["name"] == "add" && s["file"].as_str().is_some_and(|f| f.ends_with("util.cpp"))),
        "{p}"
    );

    // `lsp_rename` preview keeps `edits`; applied rename without `verbose` drops individual `edits`.
    let (p, err) = call(
        15,
        "lsp_rename",
        json!({ "file": util_cpp, "line": 2, "col": 5, "new_name": "sum_two", "apply": false }),
    );
    assert!(!err, "{p}");
    assert!(p["edits"].as_array().is_some_and(|e| !e.is_empty()), "{p}");
    let (p, err) = call(
        16,
        "lsp_rename",
        json!({ "file": util_cpp, "line": 2, "col": 5, "new_name": "sum_two" }),
    );
    assert!(!err, "{p}");
    if p["applied"] == true {
        assert!(
            p.get("edits").is_none(),
            "applied rename omits edits when !verbose: {p}"
        );
    }
}

/// End-to-end test of ported AI ergonomics & NASM support against the real Anvil toolchain:
/// NASM win64 builds (pure + C interop + -c), `env`/`stdin`/`unresolved_breakpoints` in run & debug,
/// first-class `sanitizers` -> `build-san/`, `clangd` auto-refresh, `symbol` lookup, snippets, and
/// `lsp_implementation` / `lsp_type_definition` / `lsp_call_hierarchy`.
#[test]
fn real_nasm_sanitizers_env_debug_and_lsp_upgrades() {
    let layout = real_layout();
    let clangxx = layout.toolchain_dir("llvm").join("bin").join("clang++.exe");
    let cmake = layout.toolchain_dir("build-tools").join("bin").join("cmake.exe");
    let nasm = layout.toolchain_dir("build-tools").join("bin").join("nasm.exe");
    if !clangxx.is_file() || !cmake.is_file() || !nasm.is_file() {
        skip_real(
            "real_nasm_sanitizers_env_debug_and_lsp_upgrades",
            "Anvil toolchains not installed",
        );
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("upgrades");
    std::fs::create_dir_all(ws.join("inc")).unwrap();
    std::fs::create_dir_all(ws.join("src")).unwrap();
    let w = |rel: &str, text: &str| std::fs::write(ws.join(rel), text).unwrap();

    // 1. NASM win64 + C interop and pure NASM `main`.
    w(
        "src/add.asm",
        "default rel\nglobal add_nums\nsection .text\nadd_nums:\n    lea eax, [ecx + edx]\n    ret\n",
    );
    w(
        "src/use_asm.c",
        "#include <stdio.h>\n#include <stdlib.h>\nextern int add_nums(int a, int b);\nint main(void) {\n    const char *tag = getenv(\"ANVIL_TAG\");\n    printf(\"%s=%d\\n\", tag ? tag : \"none\", add_nums(20, 22));\n    return 0;\n}\n",
    );
    w(
        "src/pure_main.asm",
        "default rel\nglobal main\nsection .text\nmain:\n    mov eax, 7\n    ret\n",
    );
    w(
        "src/dbg_io.c",
        "#include <stdio.h>\n#include <stdlib.h>\nint main(void) {\n    char buf[64] = {0};\n    if (fgets(buf, sizeof(buf), stdin)) printf(\"IN=%s\", buf);\n    const char *a = getenv(\"A_VAR\");\n    const char *b = getenv(\"B_VAR\");\n    printf(\"A=%s B=%s\\n\", a ? a : \"\", b ? b : \"\");\n    return 0;\n}\n",
    );
    // CMake project with custom include dir for clangd refresh + LSP implementation/type_def/call_hierarchy.
    w(
        "CMakeLists.txt",
        "cmake_minimum_required(VERSION 3.20)\nproject(demo LANGUAGES CXX)\nset(CMAKE_CXX_STANDARD 17)\nadd_executable(demo src/main.cpp)\ntarget_include_directories(demo PRIVATE inc)\n",
    );
    w(
        "inc/greeter.hpp",
        "struct Greeter { virtual int greet() const = 0; virtual ~Greeter() = default; };\nstruct FormalGreeter : Greeter { int greet() const override { return 42; } };\n",
    );
    w(
        "src/main.cpp",
        "#include \"greeter.hpp\"\nint call_it(const Greeter &g) { return g.greet(); }\nint main() { FormalGreeter fg; return call_it(fg) - 42; }\n",
    );

    let registry = ToolRegistry::new(layout, ws.clone(), EnvMode::Sandbox(tmp.path().join("sandbox")));
    let call = |id: u64, name: &str, args: Value| {
        let r = run_session(
            &registry,
            &[json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":args}})],
        );
        parse_tool_payload(&r[0])
    };

    // Mixed NASM + C build, then run_program with `env`.
    let (p, err) = call(1, "cc_build", json!({ "files": ["src/use_asm.c", "src/add.asm"] }));
    assert!(!err, "{p}");
    let asm_exe = p["output"].as_str().unwrap().to_string();
    let (p, err) = call(
        2,
        "run_program",
        json!({ "program": asm_exe, "env": { "ANVIL_TAG": "sum" } }),
    );
    assert!(!err, "{p}");
    assert_eq!(p["stdout"], "sum=42", "{p}");

    // Pure NASM `main` build + run.
    let (p, err) = call(3, "cc_build", json!({ "file": "src/pure_main.asm" }));
    assert!(!err, "{p}");
    let pure_exe = p["output"].as_str().unwrap().to_string();
    let (p, err) = call(4, "run_program", json!({ "program": pure_exe }));
    assert!(!err, "{p}");
    assert_eq!(p["exit_code"], 7, "{p}");

    // NASM compile-only (`-c`) produces `.obj`, and refuses mixing `-c` with C/C++ sources.
    let (p, err) = call(5, "cc_build", json!({ "file": "src/add.asm", "extra_args": ["-c"] }));
    assert!(!err, "{p}");
    assert!(p["output"].as_str().unwrap().ends_with("add.obj"), "{p}");
    let (p, err) = call(
        50,
        "cc_build",
        json!({ "files": ["src/use_asm.c", "src/add.asm"], "extra_args": ["-c"] }),
    );
    assert!(err && p["error"].as_str().unwrap().contains("separate cc_build"), "{p}");

    // Mixed NASM + C++ honors `static_link: false` (skips clang++.cfg static libc++).
    w(
        "src/use_asm_cpp.cpp",
        "#include <iostream>\nextern \"C\" int add_nums(int a, int b);\nint main() { std::cout << add_nums(1, 2) << \"\\n\"; return 0; }\n",
    );
    let (p, err) = call(
        51,
        "cc_build",
        json!({ "files": ["src/use_asm_cpp.cpp", "src/add.asm"], "static_link": false }),
    );
    assert!(!err, "{p}");
    assert!(
        p["warnings"]
            .as_array()
            .is_some_and(|ws| ws.iter().any(|w| w.as_str().unwrap_or("").contains("libc++.dll"))),
        "expected libc++.dll dynamic warning on mixed C++ + NASM with static_link=false: {p}"
    );

    // `debug_run` with `stdin`, multiple `env` vars, and an unresolved breakpoint.
    let (p, err) = call(6, "cc_build", json!({ "file": "src/dbg_io.c" }));
    assert!(!err, "{p}");
    let dbg_exe = p["output"].as_str().unwrap().to_string();
    let (p, err) = call(
        7,
        "debug_run",
        json!({
            "program": dbg_exe,
            "stdin": "hello_dbg\n",
            "env": { "A_VAR": "one two", "B_VAR": "three" },
            "breakpoints": ["nonexistent_symbol_xyz if x == 1", "src/missing.c:99 ignore 2 if i > 0"],
            "verbose": true
        }),
    );
    assert!(!err, "{p}");
    let tr = p["transcript"].as_str().unwrap();
    assert!(tr.contains("IN=hello_dbg"), "{p}");
    assert!(tr.contains("A=one two B=three"), "{p}");
    assert!(
        p["unresolved_breakpoints"].as_array().is_some_and(
            |a| a.iter().any(|v| v == "nonexistent_symbol_xyz") && a.iter().any(|v| v == "src/missing.c:99")
        ),
        "expected clean unresolved_breakpoints without leaked flags: {p}"
    );
    assert!(p["summary"].as_str().unwrap().contains("unresolved breakpoint"), "{p}");

    // First-class `sanitizers` routes CMake build to `build-san/` automatically,
    // and building `build-san` again without `sanitizers` clears cached `-fsanitize=` flags cleanly.
    let (p, err) = call(8, "cc_build", json!({ "sanitizers": ["address", "undefined"] }));
    assert!(!err, "{p}");
    assert!(ws.join("build-san").join("compile_commands.json").is_file(), "{p}");
    assert!(
        p["warnings"]
            .as_array()
            .is_some_and(|ws| ws.iter().any(|w| w.as_str().unwrap_or("").contains("asan"))),
        "expected ASan DLL warning: {p}"
    );
    let (p, err) = call(81, "cc_build", json!({ "build_dir": "build-san" }));
    assert!(!err, "{p}");
    assert!(
        p.get("warnings").is_none()
            || !p["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w.as_str().unwrap_or("").contains("asan")),
        "clearing sanitizers in build-san must drop ASan DLL dependency: {p}"
    );

    // Cold clangd before standard `build/` exists -> then `cc_build` refreshes clangd.
    let _ = call(9, "lsp_diagnostics", json!({ "file": "src/main.cpp" }));
    let (p, err) = call(10, "cc_build", json!({}));
    assert!(!err, "{p}");
    let (after, err) = call(11, "lsp_diagnostics", json!({ "file": "src/main.cpp" }));
    assert!(!err, "{after}");
    assert_eq!(after["error_count"], 0, "clangd must see inc/greeter.hpp: {after}");

    // `lsp_definition`, `lsp_type_definition`, `lsp_implementation`, `lsp_call_hierarchy` via `symbol` (no `col`) + snippets.
    let (def, err) = call(
        12,
        "lsp_definition",
        json!({ "file": "src/main.cpp", "line": 3, "symbol": "call_it" }),
    );
    assert!(!err, "{def}");
    assert!(
        def["locations"][0]["snippet"]
            .as_str()
            .unwrap_or("")
            .contains("int call_it"),
        "{def}"
    );

    let (tdef, err) = call(
        13,
        "lsp_type_definition",
        json!({ "file": "src/main.cpp", "line": 3, "symbol": "fg" }),
    );
    assert!(!err, "{tdef}");
    assert!(
        tdef["locations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["snippet"].as_str().unwrap_or("").contains("FormalGreeter")),
        "{tdef}"
    );

    let (imp, err) = call(
        14,
        "lsp_implementation",
        json!({ "file": "src/main.cpp", "line": 2, "symbol": "greet" }),
    );
    assert!(!err, "{imp}");
    assert!(
        imp["locations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["snippet"].as_str().unwrap_or("").contains("FormalGreeter")),
        "{imp}"
    );

    let (ch, err) = call(
        15,
        "lsp_call_hierarchy",
        json!({ "file": "src/main.cpp", "line": 2, "symbol": "call_it", "direction": "incoming" }),
    );
    assert!(!err, "{ch}");
    assert!(
        ch["incoming"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["item"]["name"] == "main"),
        "{ch}"
    );

    // Batch `lsp_diagnostics(files: [...])` returns aggregated and per-file counts.
    let (batch, err) = call(
        16,
        "lsp_diagnostics",
        json!({ "files": ["src/main.cpp", "inc/greeter.hpp", "SRC\\main.cpp"] }),
    );
    assert!(!err, "{batch}");
    assert_eq!(batch["files"].as_array().unwrap().len(), 2, "{batch}");
    assert_eq!(batch["error_count"], 0, "{batch}");

    // Partial batch error preserves valid files while reporting the failing entry.
    let (partial, err) = call(
        17,
        "lsp_diagnostics",
        json!({ "files": ["src/main.cpp", "missing.cpp"] }),
    );
    assert!(err, "{partial}");
    assert_eq!(partial["ok"], false, "{partial}");
    assert_eq!(partial["files"].as_array().unwrap().len(), 2, "{partial}");
    assert_eq!(partial["files"][0]["count"], 0, "{partial}");
    assert!(partial["files"][1]["error"].is_string(), "{partial}");

    registry.shutdown();
}

#[test]
fn rust_cargo_cached_crates_and_clippy_fix_via_mcp() {
    let tmp = tempfile::tempdir().unwrap();
    let anvil_home = tmp.path().join("anvil");
    let cache = anvil_home
        .join("cargo-home")
        .join("registry")
        .join("cache")
        .join("index.crates.io-test");
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::write(cache.join("serde-1.0.219.crate"), b"").unwrap();
    std::fs::write(cache.join("tokio-1.44.0.crate"), b"").unwrap();

    let proj = tmp.path().join("fixme");
    std::fs::create_dir_all(proj.join("src")).unwrap();
    std::fs::write(
        proj.join("Cargo.toml"),
        "[package]\nname = \"fixme\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        proj.join("src").join("lib.rs"),
        "pub fn double(x: i32) -> i32 {\n    return x * 2;\n}\n",
    )
    .unwrap();

    let registry = ToolRegistry::new(
        InstallLayout::new(&anvil_home),
        proj.clone(),
        EnvMode::Sandbox(tmp.path().join("sandbox")),
    );

    let res = run_session(
        &registry,
        &[
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": "rust_cargo", "arguments": { "action": "cached_crates", "package": "serde" } }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": { "name": "rust_cargo", "arguments": { "action": "clippy_fix" } }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": { "name": "rust_cargo", "arguments": { "action": "clippy", "extra_args": ["--all-targets"] } }
            }),
        ],
    );
    let (cached, err) = parse_tool_payload(&res[0]);
    assert!(!err, "{cached}");
    assert_eq!(cached["total"], 1, "{cached}");
    assert_eq!(cached["crates"][0]["name"], "serde", "{cached}");

    let (fixed, err) = parse_tool_payload(&res[1]);
    assert!(!err, "{fixed}");
    let after = std::fs::read_to_string(proj.join("src").join("lib.rs")).unwrap();
    assert!(
        !after.contains("return "),
        "clippy_fix should simplify needless_return: {after}"
    );

    let (clippy_dup, err) = parse_tool_payload(&res[2]);
    assert!(
        !err,
        "clippy with extra --all-targets must not duplicate flag: {clippy_dup}"
    );

    std::fs::write(
        proj.join("src").join("lib.rs"),
        "pub fn double(x: i32) -> i32 {\n    return x * 2;\n}\n",
    )
    .unwrap();
    let (clippy, _) = call_tool(&registry, "rust_cargo", json!({ "action": "clippy" }));
    let text = clippy.to_string();
    assert!(
        text.contains("clippy::needless_return") && !text.contains("for further information"),
        "the lint name is in `code`, its documentation link is noise: {clippy}"
    );
}

#[test]
fn cc_build_supports_makefile_via_mingw32_make() {
    let layout = real_layout();
    let make = layout
        .toolchain_dir("llvm")
        .join("bin")
        .join(format!("mingw32-make{}", std::env::consts::EXE_SUFFIX));
    if !make.is_file() {
        skip_real(
            "cc_build_supports_makefile_via_mingw32_make",
            "mingw32-make not installed",
        );
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("mk_proj");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("main.c"), "int main(void) { return 0; }\n").unwrap();
    std::fs::write(
        ws.join("Makefile"),
        "app.exe: main.c\n\t$(CC) -Wall -Wextra main.c -o app.exe\n",
    )
    .unwrap();

    let registry = ToolRegistry::new(layout, ws.clone(), EnvMode::Sandbox(tmp.path().join("sandbox")));
    let res = run_session(
        &registry,
        &[json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "cc_build", "arguments": { "target": "app.exe" } }
        })],
    );
    let (payload, err) = parse_tool_payload(&res[0]);
    assert!(!err, "{payload}");
    assert_eq!(payload["ok"], true, "{payload}");
    assert_eq!(payload["tool"], "mingw32-make", "{payload}");
    assert!(ws.join("app.exe").is_file(), "expected app.exe to be built");
    assert!(
        payload["output"].as_str().is_some_and(|p| p.ends_with("app.exe")),
        "expected Makefile build to report output exe: {payload}"
    );
}

#[test]
fn real_cc_build_direct_creates_missing_output_parent_dir() {
    let layout = real_layout();
    let clang = layout.toolchain_dir("llvm").join("bin").join("clang.exe");
    let nasm = layout.toolchain_dir("build-tools").join("bin").join("nasm.exe");
    if !clang.is_file() || !nasm.is_file() {
        skip_real(
            "real_cc_build_direct_creates_missing_output_parent_dir",
            "Anvil clang/nasm not installed",
        );
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("out_dir_proj");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(ws.join("src/main.c"), "int main(void) { return 0; }\n").unwrap();
    std::fs::write(
        ws.join("src/ret.asm"),
        "default rel\nglobal main\nsection .text\nmain:\n    xor eax, eax\n    ret\n",
    )
    .unwrap();

    let registry = ToolRegistry::new(layout, ws.clone(), EnvMode::Sandbox(tmp.path().join("sandbox")));
    let call = |id: u64, args: Value| {
        let r = run_session(
            &registry,
            &[json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": { "name": "cc_build", "arguments": args }
            })],
        );
        parse_tool_payload(&r[0])
    };

    // Direct C build into a nested directory that does not exist yet.
    let (p, err) = call(
        1,
        json!({ "file": "src/main.c", "output": "build-manual/nested/cdemo.exe" }),
    );
    assert!(!err, "{p}");
    assert!(ws.join("build-manual/nested/cdemo.exe").is_file(), "{p}");

    // Direct NASM link build into a nested non-existent directory.
    let (p, err) = call(2, json!({ "file": "src/ret.asm", "output": "out-asm/bin/demo.exe" }));
    assert!(!err, "{p}");
    assert!(ws.join("out-asm/bin/demo.exe").is_file(), "{p}");

    // NASM compile-only (`-c`) into a nested non-existent directory.
    let (p, err) = call(
        3,
        json!({ "file": "src/ret.asm", "extra_args": ["-c"], "output": "out-asm/obj/ret.obj" }),
    );
    assert!(!err, "{p}");
    assert!(ws.join("out-asm/obj/ret.obj").is_file(), "{p}");

    // Specifying both `output` and `-o` in `extra_args` is rejected cleanly without creating `dir_a/`.
    let (p, err) = call(
        4,
        json!({ "file": "src/main.c", "output": "dir_a/a.exe", "extra_args": ["-o", "dir_b/b.exe"] }),
    );
    assert!(err, "{p}");
    assert!(
        !ws.join("dir_a").exists(),
        "conflicting output/-o must not create dir_a"
    );
}

#[test]
fn real_clangd_diagnostics_complete_omits_indexing_and_symbol_skips_strings() {
    let layout = real_layout();
    let clangd = layout.toolchain_dir("llvm").join("bin").join("clangd.exe");
    if !clangd.is_file() {
        skip_real(
            "real_clangd_diagnostics_complete_omits_indexing_and_symbol_skips_strings",
            "clangd not installed",
        );
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("diag_sym_proj");
    std::fs::create_dir_all(&ws).unwrap();
    let main_c = ws.join("main.c");
    let extra_c = ws.join("extra.c");
    std::fs::write(
        &main_c,
        "#include <stdio.h>\nint mathx_add(int a, int b) { return a + b; }\nint main(void) {\n    printf(\"mathx_add(2, 3) = %d\\n\", mathx_add(2, 3));\n    return 0;\n}\n",
    )
    .unwrap();
    std::fs::write(&extra_c, "int other_fn(int x) { return x * 2; }\n").unwrap();
    let dir = ws.display().to_string().replace('\\', "/");
    std::fs::write(
        ws.join("compile_commands.json"),
        format!(
            "[{{\"directory\": \"{dir}\", \"file\": \"main.c\", \"arguments\": [\"clang\", \"-c\", \"main.c\"]}},\n \
              {{\"directory\": \"{dir}\", \"file\": \"extra.c\", \"arguments\": [\"clang\", \"-c\", \"extra.c\"]}}]\n"
        ),
    )
    .unwrap();

    let registry = ToolRegistry::new(layout, ws.clone(), EnvMode::Sandbox(tmp.path().join("sandbox")));
    let res = run_session(
        &registry,
        &[
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": "lsp_diagnostics", "arguments": { "file": "main.c" } }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": { "name": "lsp_hover", "arguments": { "file": "main.c", "line": 4, "symbol": "mathx_add" } }
            }),
        ],
    );

    // Read-only LSP calls execute concurrently, so match responses by JSON-RPC id.
    let diag_msg = res.iter().find(|r| r["id"] == 1).expect("missing id=1 response");
    let hover_msg = res.iter().find(|r| r["id"] == 2).expect("missing id=2 response");

    let (diag, err) = parse_tool_payload(diag_msg);
    assert!(!err, "{diag}");
    assert_eq!(diag["complete"], true, "{diag}");
    assert!(
        diag.get("indexing").is_none(),
        "complete: true diagnostics must not emit contradictory `indexing`: {diag}"
    );

    let (hover, err) = parse_tool_payload(hover_msg);
    assert!(!err, "{hover}");
    assert_eq!(
        hover["col"], 38,
        "symbol should resolve call site, not string literal: {hover}"
    );
    assert!(
        hover["hover"]["contents"]
            .as_str()
            .is_some_and(|c| c.contains("mathx_add")),
        "hover on resolved call site should describe mathx_add: {hover}"
    );
}

/// Session over the real toolchains, or `None` (reported by `skip_real`) without `tool`.
fn real_registry(test: &str, tool: &str, ws: &Path, sandbox: PathBuf) -> Option<ToolRegistry> {
    let layout = real_layout();
    if !layout.toolchain_dir("llvm").join(tool).is_file() {
        skip_real(test, &format!("{tool} not installed"));
        return None;
    }
    Some(ToolRegistry::new(layout, ws.to_path_buf(), EnvMode::Sandbox(sandbox)))
}

fn call_tool(registry: &ToolRegistry, name: &str, arguments: Value) -> (Value, bool) {
    let res = run_session(
        registry,
        &[json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": name, "arguments": arguments }
        })],
    );
    parse_tool_payload(&res[0])
}

#[test]
fn real_make_falls_back_to_busybox_only_for_missing_unix_tools() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("mk");
    std::fs::create_dir_all(&ws).unwrap();
    let Some(registry) = real_registry(
        "real_make_falls_back_to_busybox_only_for_missing_unix_tools",
        "busybox/bin/touch.exe",
        &ws,
        tmp.path().join("sandbox"),
    ) else {
        return;
    };
    // No Git/MSYS tools on PATH, whatever the machine running the tests has.
    let system32 = format!(r"{}\System32", std::env::var("SystemRoot").unwrap());
    let args = json!({ "env": { "Path": system32 } });

    std::fs::write(ws.join("Makefile"), "all:\n\ttouch done.txt\n").unwrap();
    let (payload, err) = call_tool(&registry, "cc_build", args.clone());
    assert!(!err, "{payload}");
    assert!(ws.join("done.txt").is_file());
    let warnings = payload["warnings"].to_string();
    assert!(
        warnings.contains("busybox") && warnings.contains("`touch`"),
        "{payload}"
    );

    // Recipes written for `cmd` keep running under `cmd`.
    std::fs::write(ws.join("Makefile"), "all:\n\tif exist done.txt del done.txt\n").unwrap();
    let (payload, err) = call_tool(&registry, "cc_build", args);
    assert!(!err, "{payload}");
    assert!(!ws.join("done.txt").exists(), "{payload}");
    assert!(!payload["warnings"].to_string().contains("busybox"), "{payload}");
}

#[test]
fn real_rust_cargo_honours_anvil_offline_from_env() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("off");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        "[package]\nname = \"off\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nanvil-no-such-crate = \"1\"\n",
    )
    .unwrap();
    std::fs::write(ws.join("src").join("lib.rs"), "").unwrap();
    let Some(registry) = real_registry(
        "real_rust_cargo_honours_anvil_offline_from_env",
        "../rust/bin/cargo.exe",
        &ws,
        tmp.path().join("sandbox"),
    ) else {
        return;
    };
    if std::env::var_os("CARGO_NET_OFFLINE").is_some() {
        return; // An explicit choice wins over ANVIL_OFFLINE.
    }
    let (payload, _) = call_tool(
        &registry,
        "rust_cargo",
        json!({ "action": "check", "env": { "ANVIL_OFFLINE": "1" }, "verbose": true }),
    );
    assert_eq!(payload["ok"], false, "{payload}");
    assert!(
        payload["warnings"].to_string().contains("ANVIL_OFFLINE is set"),
        "{payload}"
    );
    assert!(
        payload["stderr"].as_str().unwrap_or("").contains("offline"),
        "{payload}"
    );
}

#[test]
fn real_rust_cargo_clean_releases_proc_macro_dlls() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("pm");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::create_dir_all(ws.join("mac").join("src")).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"mac\"]\n\n[package]\nname = \"pm\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nmac = { path = \"mac\" }\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("mac").join("Cargo.toml"),
        "[package]\nname = \"mac\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\nproc-macro = true\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("mac").join("src").join("lib.rs"),
        "use proc_macro::TokenStream;\n\n#[proc_macro_derive(Answer)]\npub fn answer(_: TokenStream) -> TokenStream {\n    \"pub const ANSWER: i32 = 42;\".parse().unwrap()\n}\n",
    )
    .unwrap();
    let main = ws.join("src").join("lib.rs");
    std::fs::write(&main, "#[derive(mac::Answer)]\npub struct S;\n").unwrap();
    let Some(registry) = real_registry(
        "real_rust_cargo_clean_releases_proc_macro_dlls",
        "../rust/bin/rust-analyzer.exe",
        &ws,
        tmp.path().join("sandbox"),
    ) else {
        return;
    };
    let (payload, err) = call_tool(&registry, "rust_cargo", json!({ "action": "build" }));
    assert!(!err, "{payload}");

    // Expanding the derive makes rust-analyzer's proc-macro server load `mac-*.dll` from `target`.
    let mut expanded = Value::Null;
    for _ in 0..12 {
        expanded = call_tool(
            &registry,
            "lsp_hover",
            json!({ "file": main, "line": 1, "symbol": "Answer", "expand_macro": true }),
        )
        .0;
        if expanded["macro"]["expansion"]
            .as_str()
            .is_some_and(|e| e.contains("ANSWER"))
        {
            break;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    assert!(expanded.to_string().contains("ANSWER"), "{expanded}");
    assert!(
        std::fs::remove_dir_all(ws.join("target")).is_err(),
        "the proc-macro DLL should be locked at this point"
    );

    // From a member crate: the server is rooted at the Cargo workspace above it.
    let (payload, err) = call_tool(
        &registry,
        "rust_cargo",
        json!({ "action": "clean", "workspace": ws.join("mac") }),
    );
    assert!(!err, "{payload}");
    assert_eq!(payload["summary"], "cargo clean succeeded", "{payload}");
    assert!(!ws.join("target").exists(), "{payload}");
}

#[test]
fn real_debug_run_shortens_and_explains_stack_overflows() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("so");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(
        ws.join("so.c"),
        "int depth(int n) { volatile char b[4096]; b[0] = (char)n; return depth(n + 1) + b[0]; }\nint main(void) { return depth(0); }\n",
    )
    .unwrap();
    let Some(registry) = real_registry(
        "real_debug_run_shortens_and_explains_stack_overflows",
        "bin/lldb.exe",
        &ws,
        tmp.path().join("sandbox"),
    ) else {
        return;
    };
    let (payload, err) = call_tool(&registry, "cc_build", json!({ "file": "so.c" }));
    assert!(!err, "{payload}");
    let (payload, _) = call_tool(&registry, "debug_run", json!({ "program": "so.exe" }));
    let summary = payload["summary"].as_str().unwrap();
    assert!(summary.contains("stack overflow"), "{summary}");
    let frames = payload["backtrace"].as_array().unwrap();
    assert!(frames.len() <= 40, "{} frames", frames.len());
    assert!(payload["frames_omitted"].as_u64().unwrap() > 100, "{payload}");
    assert!(
        frames
            .iter()
            .any(|f| f["function"].as_str().unwrap().starts_with("main")),
        "main stays visible: {payload}"
    );
}

/// LLDB's pseudoconsole used to hand back `é` as `├®` (OEM code page), with cursor escapes.
#[test]
fn real_debug_run_keeps_utf8_program_output() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ação");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(
        ws.join("out.c"),
        "#include <stdio.h>\nint main(void) { fputs(\"saída é ação\\n\", stderr); return 5; }\n",
    )
    .unwrap();
    let Some(registry) = real_registry(
        "real_debug_run_keeps_utf8_program_output",
        "bin/lldb.exe",
        &ws,
        tmp.path().join("sandbox"),
    ) else {
        return;
    };
    let (payload, err) = call_tool(&registry, "cc_build", json!({ "file": "out.c" }));
    assert!(!err, "{payload}");
    let (payload, _) = call_tool(&registry, "debug_run", json!({ "program": "out.exe" }));
    assert_eq!(payload["exit_status"], 5, "{payload}");
    assert_eq!(payload["program_output"], "saída é ação", "{payload}");
    let (payload, _) = call_tool(&registry, "debug_run", json!({ "program": "out.exe", "verbose": true }));
    let transcript = payload["transcript"].as_str().unwrap();
    assert!(transcript.contains("saída é ação"), "{transcript}");
    assert!(
        transcript.contains("\\ação\\out.exe"),
        "paths stay intact: {transcript}"
    );
    assert!(!transcript.contains('\u{1b}'), "{transcript}");
}

/// Undefined behaviour in a test that exits 0 used to be "all tests passed".
#[test]
fn real_cc_test_fails_on_undefined_behaviour_and_shows_configure_warnings() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().to_path_buf();
    std::fs::write(
        ws.join("CMakeLists.txt"),
        "cmake_minimum_required(VERSION 3.20)\nproject(u CXX)\nmessage(WARNING \"feature X disabled\")\nenable_testing()\nadd_executable(u u.cpp)\nadd_test(NAME u COMMAND u)\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("u.cpp"),
        "int main(int argc, char **) { volatile int k = 2147483647; k = k + argc; return 0; }\n",
    )
    .unwrap();
    let Some(registry) = real_registry(
        "real_cc_test_fails_on_undefined_behaviour_and_shows_configure_warnings",
        "bin/ctest.exe",
        &ws,
        ws.join("sandbox"),
    ) else {
        return;
    };
    let (payload, err) = call_tool(&registry, "cc_test", json!({ "sanitizers": ["undefined"] }));
    assert!(err, "{payload}");
    let message = payload["tests"]["failures"][0]["message"].as_str().unwrap();
    assert!(message.contains("signed integer overflow"), "{payload}");

    let args = json!({ "build_type": "Release", "extra_args": ["-DTYPO=ON"] });
    let (payload, err) = call_tool(&registry, "cc_build", args);
    assert!(!err, "{payload}");
    let text = payload["diagnostics"].to_string();
    assert!(
        text.contains("feature X disabled") && text.contains("TYPO"),
        "{payload}"
    );
    assert!(!text.contains("CMAKE_"), "only the caller's variables: {payload}");
    let (payload, err) = call_tool(&registry, "cc_build", json!({}));
    assert!(!err, "{payload}");
    let cache = std::fs::read_to_string(ws.join("build/CMakeCache.txt")).unwrap();
    assert!(cache.contains("CMAKE_BUILD_TYPE:STRING=Release"), "build type is kept");
}

#[test]
fn real_cc_build_compiles_c_files_as_c_next_to_cpp() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().to_path_buf();
    std::fs::write(
        ws.join("a.cpp"),
        "extern \"C\" int f(void);\nint main() { return f(); }\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("b.c"),
        "#include <stdlib.h>\nint f(void) { int *p = malloc(4); free(p); return 7; }\n",
    )
    .unwrap();
    let Some(registry) = real_registry(
        "real_cc_build_compiles_c_files_as_c_next_to_cpp",
        "bin/clang.exe",
        &ws,
        ws.join("sandbox"),
    ) else {
        return;
    };
    let args = json!({ "files": ["a.cpp", "b.c"], "output": "m.exe", "extra_args": ["-std=c++23"] });
    let (payload, err) = call_tool(&registry, "cc_build", args);
    assert!(!err, "{payload}");
    let (payload, _) = call_tool(&registry, "run_program", json!({ "program": "m.exe" }));
    assert_eq!(payload["exit_code"], 7, "{payload}");
}

#[test]
fn real_debug_run_finds_the_user_frame_of_an_assert() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().to_path_buf();
    std::fs::write(
        ws.join("ab.c"),
        "#include <assert.h>\nint main(void) {\n    int c = 5;\n    assert(c == 99);\n    return 0;\n}\n",
    )
    .unwrap();
    let Some(registry) = real_registry(
        "real_debug_run_finds_the_user_frame_of_an_assert",
        "bin/lldb.exe",
        &ws,
        ws.join("sandbox"),
    ) else {
        return;
    };
    let (payload, err) = call_tool(&registry, "cc_build", json!({ "file": "ab.c" }));
    assert!(!err, "{payload}");
    let (payload, _) = call_tool(&registry, "debug_run", json!({ "program": "ab.exe" }));
    assert_eq!(payload["state"], "crashed", "{payload}");
    assert!(
        payload["summary"].as_str().unwrap().contains("in main (ab.c:4)"),
        "{payload}"
    );
    assert_eq!(payload["variables"], json!(["(int) c = 5"]), "{payload}");
    assert!(
        payload["program_output"].as_str().unwrap().contains("c == 99"),
        "{payload}"
    );

    let args = json!({ "program": "ab.exe", "breakpoints": ["ab.c:4"], "commands": ["next"] });
    let (payload, _) = call_tool(&registry, "debug_run", args);
    assert_eq!(payload["state"], "breakpoint", "{payload}");
}

#[test]
fn real_debug_run_shows_only_the_program_in_a_rust_panic() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().to_path_buf();
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        "[package]\nname = \"boom\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("src").join("main.rs"),
        "fn pick(v: &[i32], i: usize) -> i32 {\n    v[i]\n}\n\nfn main() {\n    println!(\"{}\", pick(&[], 3));\n}\n",
    )
    .unwrap();
    let Some(registry) = real_registry(
        "real_debug_run_shows_only_the_program_in_a_rust_panic",
        "../rust/bin/cargo.exe",
        &ws,
        ws.join("sandbox"),
    ) else {
        return;
    };
    let (payload, err) = call_tool(&registry, "rust_cargo", json!({ "action": "build" }));
    assert!(!err, "{payload}");
    let args = json!({ "program": "target/debug/boom.exe" });
    let (payload, _) = call_tool(&registry, "debug_run", args);
    assert_eq!(payload["state"], "panicked", "{payload}");
    let functions: Vec<&str> = payload["backtrace"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["function"].as_str().unwrap())
        .collect();
    assert!(
        matches!(functions[..], [pick, main] if pick.starts_with("boom::pick") && main.starts_with("boom::main")),
        "{payload}"
    );
    assert!(payload["frames_omitted"].as_u64().unwrap() > 10, "{payload}");
    assert!(payload["variables"].to_string().contains("i = 3"), "{payload}");
    let args = json!({ "program": "target/debug/boom.exe", "verbose": true });
    let (payload, _) = call_tool(&registry, "debug_run", args);
    assert!(payload["backtrace"].as_array().unwrap().len() > 10, "{payload}");
}
