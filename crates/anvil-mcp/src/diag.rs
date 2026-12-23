//! Parsers that turn raw compiler, linker, test-runner and debugger output into
//! structured, agent-friendly data (1-based lines and columns everywhere).

use std::path::Path;

use serde::Serialize;
use serde_json::Value;

/// Upper bound of diagnostics parsed per run. High on purpose: `finish_report` counts them before it
/// shortens the list, so `error_count`/`warning_count` are the real totals.
pub const MAX_DIAGNOSTICS: usize = 5_000;
const MAX_NOTES: usize = 8;
const MAX_FAILURE_MESSAGE: usize = 1_500;
/// Longest line kept when a failure message is over [`MAX_FAILURE_MESSAGE`].
const MAX_FAILURE_LINE: usize = 300;
/// Longer backtraces are reduced to their first and last [`BACKTRACE_EDGE`] frames.
const MAX_BACKTRACE: usize = 40;
const BACKTRACE_EDGE: usize = 12;
/// `frame variable` lines kept by [`LldbOutcome::shorten_variables`].
const MAX_VARIABLE_LINES: usize = 60;
/// Printed by the LLDB script that selects the first frame with source on disk.
pub const LLDB_FRAME_MARKER: &str = "anvil-frame ";
/// Printed by the same script before the indexes of the frames that belong to the runtime.
pub const LLDB_RUNTIME_MARKER: &str = "anvil-runtime ";
/// `anvil-file 3|C:\p\src\main.rs`: full path of a frame's source (LLDB prints only the name).
pub const LLDB_FILE_MARKER: &str = "anvil-file ";
/// `anvil-bp 1|12|C:\p\src\main.rs`: one place a breakpoint resolved to.
pub const LLDB_BREAKPOINT_MARKER: &str = "anvil-bp ";

/// Push a diagnostic while deduplicating and ensuring errors are never dropped
/// just because `MAX_DIAGNOSTICS` was already filled by warnings.
fn push_diagnostic(out: &mut Vec<CompilerDiagnostic>, diag: CompilerDiagnostic) -> Option<usize> {
    if let Some(idx) = out.iter().position(|o| o.same_place(&diag)) {
        return Some(idx);
    }
    if out.len() < MAX_DIAGNOSTICS {
        out.push(diag);
        return Some(out.len() - 1);
    }
    if diag.level == "error" {
        if let Some(evict) = out.iter().rposition(|o| o.level != "error") {
            out.remove(evict);
            out.push(diag);
            return Some(out.len() - 1);
        }
    }
    None
}

/// A machine-applicable edit suggested by the compiler (`rustc` suggestion or Clang fix-it).
///
/// Lines and columns are 1-based; `end_col` is exclusive (an insertion has
/// `line == end_line && col == end_col`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Fix {
    /// Empty (and left out) when it is the diagnostic's own file, as it nearly always is.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub file: String,
    pub line: u32,
    pub col: u32,
    pub end_line: u32,
    pub end_col: u32,
    pub replacement: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub applicability: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CompilerDiagnostic {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub col: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_col: Option<u32>,
    /// `error` or `warning` (notes are folded into `notes`).
    pub level: String,
    /// Error code (`E0308`), lint (`unused_variables`), warning flag
    /// (`-Wunused-variable`), clang-tidy check, `linker`, `driver` or `cmake`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    pub message: String,
    /// Label of the primary span (rustc), e.g. "expected `String`, found `i32`".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// `file:line:col` in the user's code whose template instantiation led to this error
    /// inside a toolchain header.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instantiated_from: Option<String>,
    /// `help:` / `note:` lines attached to this diagnostic.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// Suggested edits that fix this diagnostic.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fixes: Vec<Fix>,
}

impl CompilerDiagnostic {
    fn new(level: &str, message: impl Into<String>) -> Self {
        Self {
            file: None,
            line: None,
            col: None,
            end_line: None,
            end_col: None,
            level: level.to_string(),
            code: None,
            message: message.into(),
            label: None,
            instantiated_from: None,
            notes: Vec::new(),
            fixes: Vec::new(),
        }
    }

    fn same_place(&self, other: &Self) -> bool {
        self.file == other.file
            && self.line == other.line
            && self.col == other.col
            && self.level == other.level
            && self.message == other.message
    }

    pub(crate) fn push_note(&mut self, note: String) {
        if self.notes.len() < MAX_NOTES && !self.notes.contains(&note) {
            self.notes.push(note);
        }
    }

    /// `file:line:col: message` (used in summaries).
    pub fn short(&self) -> String {
        self.short_rel(None)
    }

    /// [`Self::short`] with `file` relative to `base` when it lies inside it.
    pub fn short_rel(&self, base: Option<&Path>) -> String {
        let mut s = String::new();
        if let Some(f) = &self.file {
            let rel = base
                .and_then(|b| Path::new(f).strip_prefix(b).ok())
                .filter(|r| !r.as_os_str().is_empty())
                .map(|r| r.display().to_string());
            s.push_str(rel.as_deref().unwrap_or(f));
            if let Some(l) = self.line {
                s.push_str(&format!(":{l}"));
                if let Some(c) = self.col {
                    s.push_str(&format!(":{c}"));
                }
            }
            s.push_str(": ");
        }
        s.push_str(&self.message);
        if let Some(label) = &self.label {
            s.push_str(&format!(" ({label})"));
        }
        s
    }
}

/// Windows-native spelling of a path (`C:/a/b` → `C:\a\b`).
pub fn native_path(p: &str) -> String {
    p.replace('/', "\\")
}

/// Make a diagnostic path absolute: try each base directory and its ancestors
/// (Cargo reports paths relative to the *workspace* root, Ninja relative to the
/// build directory). Falls back to the first base when nothing exists on disk.
pub fn absolutize(name: &str, bases: &[&Path]) -> String {
    let p = Path::new(name);
    if p.is_absolute() || name.starts_with('<') {
        return native_path(name);
    }
    for base in bases {
        for anc in base.ancestors() {
            let candidate = anc.join(p);
            if candidate.exists() {
                return native_path(&candidate.display().to_string());
            }
        }
    }
    match bases.first() {
        Some(b) => native_path(&b.join(p).display().to_string()),
        None => native_path(name),
    }
}

/// Apply [`absolutize`] to every path in `diags`.
pub fn absolutize_diagnostics(diags: &mut [CompilerDiagnostic], bases: &[&Path]) {
    for d in diags {
        if let Some(f) = &d.file {
            d.file = Some(absolutize(f, bases));
        }
        for fix in &mut d.fixes {
            fix.file = absolutize(&fix.file, bases);
        }
    }
}

// ---------------------------------------------------------------------------
// Cargo / rustc JSON
// ---------------------------------------------------------------------------

fn span_u32(span: &Value, key: &str) -> Option<u32> {
    span.get(key).and_then(Value::as_u64).map(|n| n as u32)
}

fn span_file(span: &Value) -> Option<&str> {
    span.get("file_name").and_then(Value::as_str)
}

fn span_loc(span: &Value) -> String {
    format!(
        "{}:{}:{}",
        span_file(span).unwrap_or("?"),
        span_u32(span, "line_start").unwrap_or(0),
        span_u32(span, "column_start").unwrap_or(0)
    )
}

fn span_label(span: &Value) -> Option<&str> {
    span.get("label")
        .and_then(Value::as_str)
        .filter(|l| !l.trim().is_empty())
}

fn span_fix(span: &Value) -> Option<Fix> {
    let replacement = span.get("suggested_replacement").and_then(Value::as_str)?;
    Some(Fix {
        file: span_file(span)?.to_string(),
        line: span_u32(span, "line_start")?,
        col: span_u32(span, "column_start")?,
        end_line: span_u32(span, "line_end")?,
        end_col: span_u32(span, "column_end")?,
        replacement: replacement.to_string(),
        applicability: span
            .get("suggestion_applicability")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

/// One rustc `compiler-message` → diagnostic with label, help/note lines and fixes.
pub fn parse_rustc_message(msg: &Value) -> Option<CompilerDiagnostic> {
    let level = msg.get("level").and_then(Value::as_str).unwrap_or("info");
    if level == "failure-note" {
        return None;
    }
    let level = if level.starts_with("error") { "error" } else { level };
    let mut d = CompilerDiagnostic::new(level, msg.get("message").and_then(Value::as_str).unwrap_or(""));
    d.code = msg.pointer("/code/code").and_then(Value::as_str).map(str::to_string);

    let spans: &[Value] = msg.get("spans").and_then(Value::as_array).map_or(&[], Vec::as_slice);
    let primary = spans
        .iter()
        .find(|s| s.get("is_primary").and_then(Value::as_bool) == Some(true))
        .or_else(|| spans.first());
    if let Some(p) = primary {
        d.file = span_file(p).map(str::to_string);
        d.line = span_u32(p, "line_start");
        d.col = span_u32(p, "column_start");
        d.end_line = span_u32(p, "line_end");
        d.end_col = span_u32(p, "column_end");
        d.label = span_label(p).map(str::to_string);
    }
    for s in spans {
        if let Some(fix) = span_fix(s) {
            d.fixes.push(fix);
        }
        let is_primary = s.get("is_primary").and_then(Value::as_bool) == Some(true);
        if !is_primary {
            if let Some(label) = span_label(s) {
                d.push_note(format!("note: {label} ({})", span_loc(s)));
            }
        }
    }

    let children: &[Value] = msg.get("children").and_then(Value::as_array).map_or(&[], Vec::as_slice);
    for child in children {
        let clevel = child.get("level").and_then(Value::as_str).unwrap_or("note");
        let cmsg = child.get("message").and_then(Value::as_str).unwrap_or("").trim();
        let cspans: &[Value] = child.get("spans").and_then(Value::as_array).map_or(&[], Vec::as_slice);
        // Clippy's documentation link only repeats the lint name, already in `code`.
        if cmsg.starts_with("for further information visit https://rust-lang.github.io/rust-clippy/") {
            continue;
        }
        let fixes: Vec<Fix> = cspans.iter().filter_map(span_fix).collect();
        let mut note = format!("{clevel}: {cmsg}");
        if let [only] = fixes.as_slice() {
            if !only.replacement.contains('\n') && only.replacement.len() <= 120 {
                note.push_str(&format!(": `{}`", only.replacement));
            }
        } else if fixes.is_empty() {
            if let Some(s) = cspans.first() {
                let same_spot = span_file(s) == d.file.as_deref() && span_u32(s, "line_start") == d.line;
                if !same_spot {
                    note.push_str(&format!(" ({})", span_loc(s)));
                }
            }
        }
        if !cmsg.is_empty() {
            d.push_note(note);
        }
        d.fixes.extend(fixes);
    }
    d.fixes.dedup();
    if d.level == "error" && d.message.starts_with("linking with ") && d.message.contains(" failed") {
        let mut combined = d.message.clone();
        for n in &d.notes {
            combined.push('\n');
            combined.push_str(n);
        }
        for hint in linker_error_hints(&combined) {
            d.push_note(hint);
        }
    }
    Some(d)
}

/// Parse Cargo `--message-format=json*` lines into structured diagnostics, returning
/// them with every non-Cargo line (test harness output, program output) preserved.
pub fn parse_cargo_json_diagnostics(raw: &str) -> (Vec<CompilerDiagnostic>, String) {
    let mut diags: Vec<CompilerDiagnostic> = Vec::new();
    let mut non_json_lines = Vec::new();

    for line in raw.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            if !trimmed.is_empty() {
                non_json_lines.push(line.trim_end_matches('\r'));
            }
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            non_json_lines.push(line.trim_end_matches('\r'));
            continue;
        };
        match val.get("reason").and_then(Value::as_str) {
            Some("compiler-message") => {}
            Some("compiler-artifact" | "build-script-executed" | "build-finished") => continue,
            _ => {
                // Not a Cargo JSON message (e.g. JSON printed by a test): preserve in stdout.
                non_json_lines.push(line.trim_end_matches('\r'));
                continue;
            }
        }
        let Some(diag) = val.get("message").and_then(parse_rustc_message) else {
            continue;
        };
        // Summary lines ("aborting due to 2 previous errors", "N warnings emitted") add nothing.
        if diag.file.is_none()
            && (diag.message.starts_with("aborting due to")
                || diag.message.ends_with("warning emitted")
                || diag.message.ends_with("warnings emitted"))
        {
            continue;
        }
        push_diagnostic(&mut diags, diag);
    }

    (diags, non_json_lines.join("\n"))
}

// ---------------------------------------------------------------------------
// Clang / clang-tidy / lld / CMake text output
// ---------------------------------------------------------------------------

/// Split a trailing ` [-Wflag]` / ` [check-name]` off a Clang message.
fn split_flag(msg: &str) -> (&str, Option<String>) {
    let msg = msg.trim();
    if let Some(open) = msg.rfind(" [") {
        if msg.ends_with(']') {
            let inner = &msg[open + 2..msg.len() - 1];
            if !inner.is_empty() && !inner.contains(' ') {
                // `-Werror,-Wunused-variable` → `-Wunused-variable`
                let code = inner.rsplit(',').next().unwrap_or(inner);
                return (msg[..open].trim_end(), Some(code.to_string()));
            }
        }
    }
    (msg, None)
}

/// `<file>:<line>[:<col>]: <level>: <message>`
fn parse_clang_line(line: &str) -> Option<CompilerDiagnostic> {
    for level in ["fatal error", "fatal", "error", "warning", "note"] {
        let marker = format!(": {level}: ");
        let Some((lhs, rhs)) = line.split_once(&marker) else {
            continue;
        };
        // lhs is `<file>:<line>:<col>` or `<file>:<line>`; the file may itself
        // contain ':' (Windows `C:\...`), so peel numbers off the right only.
        let Some((rest, last)) = lhs.rsplit_once(':') else {
            continue;
        };
        let Ok(last) = last.trim().parse::<u32>() else {
            continue;
        };
        let with_line = rest
            .rsplit_once(':')
            .and_then(|(file, l)| Some((file, l.trim().parse::<u32>().ok()?)));
        let (file, line_no, col_no) = match with_line {
            Some((file, l)) if !file.is_empty() => (file, l, Some(last)),
            _ => (rest, last, None),
        };
        if file.trim().is_empty() {
            continue;
        }
        let (message, code) = split_flag(rhs);
        let norm_level = if matches!(level, "fatal error" | "fatal") {
            "error"
        } else {
            level
        };
        let mut d = CompilerDiagnostic::new(norm_level, message);
        d.file = Some(file.trim().to_string());
        d.line = Some(line_no);
        d.col = col_no;
        d.code = code;
        return Some(d);
    }
    None
}

/// `ld.lld: error: undefined symbol: foo`, `clang++: error: no such file or directory: 'x.cpp'`, `nasm: fatal: ...`.
fn parse_tool_line(line: &str) -> Option<CompilerDiagnostic> {
    for level in ["fatal", "error", "warning"] {
        let marker = format!(": {level}: ");
        let Some((tool, msg)) = line.trim().split_once(&marker) else {
            continue;
        };
        let simple = !tool.is_empty()
            && tool
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+'))
            && tool.chars().any(|c| c.is_ascii_alphabetic());
        if !simple {
            continue;
        }
        let lower = tool.to_ascii_lowercase();
        let code = if lower.contains("ld") && !lower.starts_with("clang") || lower == "lld-link" {
            "linker"
        } else {
            "driver"
        };
        let norm_level = if level == "fatal" { "error" } else { level };
        let mut d = CompilerDiagnostic::new(norm_level, msg.trim());
        d.code = Some(code.to_string());
        return Some(d);
    }
    None
}

/// Undo LLVM's `write_escaped` (`\\`, `\"`, `\n`, `\t`).
fn unescape_c(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some(other) => out.push(other),
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// `fix-it:"C:\\src\\a.cpp":{7:5-7:17}:"replacement"` (from `-fdiagnostics-parseable-fixits`).
fn parse_fixit_line(line: &str) -> Option<Fix> {
    let rest = line.trim().strip_prefix("fix-it:\"")?;
    let (file, rest) = rest.split_once("\":{")?;
    let (range, rest) = rest.split_once("}:\"")?;
    let (start, end) = range.split_once('-')?;
    let (l1, c1) = start.split_once(':')?;
    let (l2, c2) = end.split_once(':')?;
    let replacement = unescape_c(rest.strip_suffix('"')?);
    Some(Fix {
        file: unescape_c(file),
        line: l1.parse().ok()?,
        col: c1.parse().ok()?,
        end_line: l2.parse().ok()?,
        end_col: c2.parse().ok()?,
        replacement,
        applicability: None,
    })
}

/// `CMake Error at CMakeLists.txt:4 (add_executable):` → (level, file, line).
fn parse_cmake_header(line: &str) -> Option<(&'static str, Option<String>, Option<u32>)> {
    let (level, rest) = match line.strip_prefix("CMake Error") {
        Some(r) => ("error", r),
        None => ("warning", line.strip_prefix("CMake Warning")?),
    };
    // `CMake Warning (dev) at ...`
    let rest = rest.trim_start_matches(" (dev)").trim_start_matches(" (deprecated)");
    if let Some(loc) = rest.strip_prefix(" at ") {
        let loc = loc.split(" (").next().unwrap_or(loc).trim_end_matches(':');
        if let Some((file, l)) = loc.rsplit_once(':') {
            return Some((level, Some(file.to_string()), l.trim().parse().ok()));
        }
        return Some((level, Some(loc.to_string()), None));
    }
    Some((level, None, None))
}

/// `referenced by C:/x/main.o:(main)` → backslashes in the path part only
/// (symbol names such as `operator/` keep their slashes).
fn native_linker_note(note: &str) -> String {
    match note.split_once(":(") {
        Some((path, sym)) => format!("{}:({sym}", native_path(path)),
        None => native_path(note),
    }
}

/// Clang's message for a C++23 library name when compiling for an older standard.
fn needs_cpp23(message: &str) -> bool {
    const NAMES: &[&str] = &[
        "print",
        "println",
        "expected",
        "unexpected",
        "mdspan",
        "to_underlying",
        "byteswap",
    ];
    message
        .strip_prefix("no member named '")
        .or_else(|| message.strip_prefix("no template named '"))
        .and_then(|m| m.split_once("' in namespace 'std'"))
        .is_some_and(|(name, _)| NAMES.contains(&name))
}

/// Parse Clang, clang-tidy, lld, the Clang driver and CMake messages. Notes and
/// fix-its are attached to the diagnostic they belong to; duplicates (the same
/// header warning in several translation units) are dropped.
pub fn parse_clang_diagnostics(raw: &str) -> Vec<CompilerDiagnostic> {
    let mut out: Vec<CompilerDiagnostic> = Vec::new();
    let mut last: Option<usize> = None;
    let lines: Vec<&str> = raw.lines().map(|l| l.trim_end_matches('\r')).collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        if let Some(fix) = parse_fixit_line(line) {
            if let Some(idx) = last {
                if !out[idx].fixes.contains(&fix) {
                    out[idx].fixes.push(fix);
                }
            }
            continue;
        }
        if let Some((level, file, line_no)) = parse_cmake_header(line) {
            // The message is the following indented block (until a non-indented line).
            let inline = line.split_once("):").map(|(_, m)| m.trim()).unwrap_or("");
            let inline = if inline.is_empty() {
                line.split_once(": ")
                    .map(|(_, m)| m.trim())
                    .filter(|_| file.is_none())
                    .unwrap_or("")
            } else {
                inline
            };
            let mut text: Vec<String> = Vec::new();
            if !inline.is_empty() {
                text.push(inline.to_string());
            }
            while i < lines.len() && (lines[i].starts_with(' ') || lines[i].trim().is_empty()) {
                if i + 1 < lines.len() && lines[i].trim().is_empty() && !lines[i + 1].starts_with(' ') {
                    break;
                }
                let t = lines[i].trim();
                if !t.is_empty() {
                    text.push(t.to_string());
                }
                i += 1;
            }
            let mut d = CompilerDiagnostic::new(level, text.join(" "));
            d.file = file;
            d.line = line_no;
            d.code = Some("cmake".into());
            last = push_diagnostic(&mut out, d);
            continue;
        }
        if let Some(d) = parse_clang_line(line) {
            if d.level == "note" {
                if let Some(idx) = last {
                    let parent = &out[idx];
                    let same_file = match (&d.file, &parent.file) {
                        (Some(a), Some(b)) => native_path(a).eq_ignore_ascii_case(&native_path(b)),
                        _ => false,
                    };
                    // Static-analyzer checks often emit a 1-step path note repeating the exact
                    // warning text at the exact same location; skip that pure duplicate.
                    let duplicates_parent =
                        d.message == parent.message && d.line == parent.line && d.col == parent.col && same_file;
                    if !duplicates_parent {
                        let loc = match (&d.file, d.line) {
                            (Some(_), Some(l)) if same_file => {
                                format!(" ({l}{})", d.col.map(|c| format!(":{c}")).unwrap_or_default())
                            }
                            (Some(f), Some(l)) => format!(
                                " ({}:{l}{})",
                                native_path(f),
                                d.col.map(|c| format!(":{c}")).unwrap_or_default()
                            ),
                            _ => String::new(),
                        };
                        let note = format!("note: {}{loc}", d.message);
                        // Before the cap on notes, which can cut off the user's own frame.
                        if d.message.ends_with("requested here") && out[idx].instantiated_from.is_none() {
                            if let (Some(f), Some(l)) = (&d.file, d.line) {
                                if !is_toolchain_header(f) && out[idx].file.as_deref().is_some_and(is_toolchain_header)
                                {
                                    let col = d.col.map(|c| format!(":{c}")).unwrap_or_default();
                                    out[idx].instantiated_from = Some(format!("{}:{l}{col}", native_path(f)));
                                }
                            }
                        }
                        if is_analyzer(&out[idx]) {
                            // The whole path first; `trim_analyzer_notes` picks what stays.
                            if !out[idx].notes.contains(&note) {
                                out[idx].notes.push(note);
                            }
                        } else {
                            out[idx].push_note(note);
                        }
                    }
                }
                continue;
            }
            last = push_diagnostic(&mut out, d);
            continue;
        }
        if let Some(d) = parse_tool_line(line) {
            last = push_diagnostic(&mut out, d);
            continue;
        }
        // `>>> referenced by main.o:(main)` continues an lld error.
        if let Some(rest) = line.trim_start().strip_prefix(">>> ") {
            if let Some(idx) = last {
                if out[idx].code.as_deref() == Some("linker") {
                    out[idx].push_note(native_linker_note(rest.trim()));
                }
            }
        }
    }
    // "linker command failed with exit code 1" only repeats the real linker errors.
    if out.iter().any(|d| d.code.as_deref() == Some("linker")) {
        out.retain(|d| !(d.code.as_deref() == Some("driver") && d.message.starts_with("linker command failed")));
    }
    inherit_instantiation_origin(&mut out);
    for d in &mut out {
        if is_analyzer(d) {
            trim_analyzer_notes(&mut d.notes);
        }
        if needs_cpp23(&d.message) {
            // Clang offers `printf` for `println`.
            d.fixes.clear();
            d.push_note("note: needs C++23: pass `-std=c++23` in `extra_args` (CMake: CMAKE_CXX_STANDARD 23) and include its header".into());
        }
        if d.code.as_deref() == Some("linker") {
            // `referenced by C:\\p\\main.c:2`, known when the object has debug info.
            let used_at = d.notes.iter().find_map(|n| {
                let (file, line) = n.strip_prefix("referenced by ")?.rsplit_once(':')?;
                Some((file.to_string(), line.parse().ok()?))
            });
            if let (None, Some((file, line))) = (&d.file, used_at) {
                d.file = Some(file);
                d.line = Some(line);
            }
            let mut combined = d.message.clone();
            for n in &d.notes {
                combined.push('\n');
                combined.push_str(n);
            }
            for hint in linker_error_hints(&combined) {
                d.push_note(hint);
            }
        }
        if d.level == "error" {
            let header = d
                .message
                .strip_prefix('\'')
                .and_then(|m| m.strip_suffix("' file not found"));
            if let Some(hint) = header.and_then(missing_header_hint) {
                d.push_note(hint);
            }
        }
    }
    out
}

/// True for headers that ship with a toolchain (libc++, mingw-w64, Clang's own): never the place to fix.
pub fn is_toolchain_header(path: &str) -> bool {
    let p = native_path(path).to_ascii_lowercase();
    [
        "\\include\\c++\\",
        "\\toolchains\\llvm\\",
        "\\x86_64-w64-mingw32\\include\\",
        "\\lib\\clang\\",
    ]
    .iter()
    .any(|dir| p.contains(dir))
}

/// Clang prints the instantiation stack only when it changes, so an error inside a header without
/// one belongs to the same user line as the error before it.
fn inherit_instantiation_origin(diags: &mut [CompilerDiagnostic]) {
    let mut origin: Option<String> = None;
    for d in diags.iter_mut().filter(|d| d.level == "error") {
        if !d.file.as_deref().is_some_and(is_toolchain_header) {
            origin = None;
        } else if d.instantiated_from.is_some() {
            origin.clone_from(&d.instantiated_from);
        } else {
            d.instantiated_from.clone_from(&origin);
        }
    }
}

/// Shorten template error storms: one missing `operator<` in `std::sort` gives ~20 errors inside
/// libc++. Keeps the first error per user line and drops notes that only list toolchain internals.
/// Returns how many errors were left out.
pub fn compact_template_errors(diags: &mut Vec<CompilerDiagnostic>) -> usize {
    const MAX_CANDIDATES: usize = 2;
    let mut seen: Vec<String> = Vec::new();
    let mut omitted = 0;
    diags.retain(|d| {
        let Some(origin) = d.instantiated_from.as_ref().filter(|_| d.level == "error") else {
            return true;
        };
        if seen.contains(origin) {
            omitted += 1;
            return false;
        }
        seen.push(origin.clone());
        true
    });
    for d in diags.iter_mut() {
        let in_header = d.file.as_deref().is_some_and(is_toolchain_header);
        let mut candidates = 0;
        let mut dropped = 0;
        d.notes.retain(|n| {
            // `(line:col)` without a path is the diagnostic's own file.
            let internal = is_toolchain_header(n) || (in_header && !n.contains(":\\"));
            let keep = if !internal {
                true
            } else if n.contains("requested here") {
                false
            } else if n.starts_with("note: candidate ") {
                candidates += 1;
                candidates <= MAX_CANDIDATES
            } else {
                true
            };
            dropped += usize::from(!keep);
            keep
        });
        if dropped > 0 {
            d.notes
                .push(format!("({dropped} notes about toolchain internals omitted)"));
        }
        // Like clangd: report it at the user's line and keep the header as a note.
        if let Some((file, line, col)) = d.instantiated_from.take().as_deref().and_then(split_location) {
            if let (Some(header), Some(l)) = (&d.file, d.line) {
                d.notes.insert(0, format!("note: error is inside {header}:{l}"));
            }
            d.file = Some(file);
            d.line = Some(line);
            d.col = col;
            d.message = format!("in template: {}", d.message);
        }
    }
    omitted
}

fn is_analyzer(d: &CompilerDiagnostic) -> bool {
    d.code.as_deref().is_some_and(|c| c.starts_with("clang-analyzer"))
}

/// Reduce a static-analyzer path to `MAX_NOTES`. The path runs from the function entry to the
/// bug, so the notes that explain it (`Memory is released`) come last, after the branches taken.
fn trim_analyzer_notes(notes: &mut Vec<String>) {
    const BRANCH_NOTES: &[&str] = &[
        "note: Taking ",
        "note: '?' condition is ",
        "note: Loop condition is ",
        "note: Entering loop body",
        "note: Looping back",
        "note: Left side of ",
        "note: Right side of ",
    ];
    const KEPT_FIRST: usize = 2;
    if notes.len() > MAX_NOTES {
        notes.retain(|n| !BRANCH_NOTES.iter().any(|p| n.starts_with(p)));
    }
    if notes.len() > MAX_NOTES {
        notes.drain(KEPT_FIRST..notes.len() - (MAX_NOTES - KEPT_FIRST));
    }
}

/// Explain a `'<header>' file not found` for Windows headers that exist in the Windows SDK/WDK
/// or Visual Studio but not (or not at that path) in llvm-mingw's mingw-w64 headers, so the
/// agent fixes the code instead of blaming the toolchain or hunting for an install.
pub fn missing_header_hint(header: &str) -> Option<String> {
    let h = header.trim().replace('\\', "/").to_ascii_lowercase();
    // WDK headers that mingw-w64 ships under `include/ddk/`.
    const DDK: &[&str] = &[
        "ntddk.h",
        "wdm.h",
        "ntifs.h",
        "ntstrsafe.h",
        "ntintsafe.h",
        "ntimage.h",
        "wdmsec.h",
        "wmilib.h",
        "ndis.h",
        "storport.h",
        "srb.h",
        "scsi.h",
        "hidclass.h",
        "mountdev.h",
        "mountmgr.h",
        "portcls.h",
        "usbdlib.h",
        "csq.h",
        "classpnp.h",
        "miniport.h",
        "video.h",
    ];
    // D3D kernel-thunk (D3DKMT*) headers: only in the Windows SDK/WDK.
    const D3DKMT: &[&str] = &["d3dkmthk.h", "d3dkmdt.h", "d3dukmdt.h"];
    if DDK.contains(&h.as_str()) {
        return Some(format!(
            "hint: mingw-w64 ships this WDK header as <ddk/{h}> (or add `-isystem <ANVIL_HOME>/toolchains/llvm/include/ddk`); kernel-mode builds: see guide_read c-modern"
        ));
    }
    if D3DKMT.contains(&h.as_str()) {
        return Some(
            "hint: Windows SDK/WDK-only header, absent from mingw-w64 (not an Anvil install problem); gdi32 (`-lgdi32`) still exports the D3DKMT* functions, so under `#ifndef _MSC_VER` declare only the structs you use with the exact x64 SDK layout (some are `#pragma pack(1)`; `_Static_assert` their sizes, e.g. D3DKMT_QUERYSTATISTICS = 0x328, D3DKMT_NODEMETADATA = 78) and link gdi32 before dxgi".into(),
        );
    }
    if h.starts_with("atl") || h.starts_with("afx") || h == "comdef.h" || h == "comip.h" || h == "comutil.h" {
        return Some(
            "hint: MSVC-only header (ATL/MFC/compiler COM support), absent from mingw-w64: use plain COM (`COBJMACROS`/`IUnknown`) or `<wrl/client.h>` (Microsoft::WRL::ComPtr)".into(),
        );
    }
    if h == "wdf.h" || h.starts_with("wdf/") {
        return Some(
            "hint: KMDF/UMDF (<wdf.h>) is not in mingw-w64; Anvil builds WDM drivers only (<ddk/wdm.h>)".into(),
        );
    }
    if h.starts_with("winrt/") || h == "dxcore.h" || h == "dxcore_interface.h" {
        return Some(
            "hint: Windows SDK-only header (C++/WinRT or DXCore), absent from mingw-w64: vendor the header into the project or use the Win32/DXGI equivalent".into(),
        );
    }
    None
}

/// Collapse repetitive `-Wclang-format-violations` diagnostics into one summary entry per file
/// so compact `cc_format(mode="check")` output stays small even on unformatted files.
/// Non-violation diagnostics (e.g. invalid `.clang-format` config or missing files) pass through untouched.
pub fn collapse_clang_format_diagnostics(diags: Vec<CompilerDiagnostic>) -> Vec<CompilerDiagnostic> {
    const MAX_LISTED_LINES: usize = 8;
    struct Group {
        file: String,
        first_line: Option<u32>,
        first_col: Option<u32>,
        lines: Vec<u32>,
        count: usize,
    }
    let mut out: Vec<CompilerDiagnostic> = Vec::new();
    let mut groups: Vec<Group> = Vec::new();
    for d in diags {
        if d.code.as_deref() != Some("-Wclang-format-violations") {
            out.push(d);
            continue;
        }
        let Some(file) = d.file.clone() else {
            out.push(d);
            continue;
        };
        let key = native_path(&file);
        if let Some(g) = groups.iter_mut().find(|g| g.file.eq_ignore_ascii_case(&key)) {
            g.count += 1;
            if let Some(l) = d.line {
                if !g.lines.contains(&l) {
                    g.lines.push(l);
                }
            }
        } else {
            let mut lines = Vec::new();
            if let Some(l) = d.line {
                lines.push(l);
            }
            groups.push(Group {
                file: key,
                first_line: d.line,
                first_col: d.col,
                lines,
                count: 1,
            });
        }
    }
    for g in groups {
        let mut d = CompilerDiagnostic::new("error", String::new());
        d.file = Some(g.file);
        d.line = g.first_line;
        d.code = Some("-Wclang-format-violations".into());
        if g.count == 1 {
            d.col = g.first_col;
            d.message = "code should be clang-formatted (run cc_format mode=fix)".into();
        } else {
            let mut line_list: Vec<String> = g.lines.iter().take(MAX_LISTED_LINES).map(u32::to_string).collect();
            if g.lines.len() > MAX_LISTED_LINES {
                line_list.push(format!("+{} more", g.lines.len() - MAX_LISTED_LINES));
            }
            let lines_part = if line_list.is_empty() {
                String::new()
            } else {
                format!(" (lines {})", line_list.join(", "))
            };
            d.message = format!("{} formatting violations{lines_part}; run cc_format mode=fix", g.count);
        }
        out.push(d);
    }
    out
}

/// Detect Windows-specific linker failure causes (MSVC static CRT, MSVC C++ name mangling,
/// UCRT/msvcrt mismatch, kernel stack probe, locked `.exe`/`.dll`) and return actionable hints.
pub fn linker_error_hints(text: &str) -> Vec<String> {
    let mut hints = Vec::new();
    let lower = text.to_ascii_lowercase();

    // 1. MSVC C++ name mangling (`?foo@@YAHH@Z` or `__imp_?foo@@...`) in an undefined symbol.
    let has_msvc_mangling = text.split_whitespace().any(|tok| {
        let clean = tok.trim_matches(|c: char| matches!(c, '\'' | '"' | ',' | ';' | '(' | ')' | '`'));
        let sym = clean.strip_prefix("__imp_").unwrap_or(clean);
        sym.starts_with('?') && sym.contains("@@")
    });
    if has_msvc_mangling {
        hints.push(
            "hint: MSVC C++ name mangling detected (?...@@...): MSVC and Clang/llvm-mingw use incompatible C++ ABIs (MSVC vs Itanium); expose an `extern \"C\"` boundary in a DLL or recompile the C++ library with Anvil's clang++".into(),
        );
    }

    // 2. MSVC static library CRT / `/GS` security cookie / MSVC EH symbols.
    let msvc_static_markers = [
        "__security_cookie",
        "__gshandlercheck",
        "__cxxframehandler3",
        "__cxxframehandler4",
        "_cxxthrowexception",
        "libcmt",
        "oldnames",
        "msvcprt",
    ];
    if msvc_static_markers.iter().any(|m| lower.contains(m)) {
        hints.push(
            "hint: MSVC static CRT/runtime symbol detected: MSVC static .lib files (/MD, /MT, /GS) are not link-compatible with llvm-mingw; use a DLL (+ `gendef`/`llvm-lib` to generate an import lib) or rebuild the static library with `/GS- /Zl` and without `/GL`".into(),
        );
    }

    // 3. `link-self-contained=yes` on gnullvm (`_gnu_exception_handler`).
    if lower.contains("_gnu_exception_handler") {
        hints.push(
            "hint: CRT startup mismatch (`_gnu_exception_handler`): do not pass `-C link-self-contained=yes` on `x86_64-pc-windows-gnullvm` (use it only on legacy `x86_64-pc-windows-gnu`)".into(),
        );
    }

    // 4. UCRT vs msvcrt.dll mismatch (`windows-gnu` + Clang UCRT objects).
    let crt_mismatch_markers = [
        "__acrt_iob_func",
        "__iob_func",
        "__imp__stat64i32",
        "__imp__fstat64i32",
        "__imp__dupenv_s",
    ];
    if crt_mismatch_markers.iter().any(|m| lower.contains(m)) {
        hints.push(
            "hint: C runtime mismatch between msvcrt.dll and UCRT: Anvil's Clang and default Rust (`x86_64-pc-windows-gnullvm`) target UCRT, while legacy `x86_64-pc-windows-gnu` links msvcrt.dll; build both halves for UCRT".into(),
        );
    }

    // 5. Kernel-mode / freestanding stack probe (`___chkstk_ms`).
    if lower.contains("___chkstk_ms") || lower.contains("__chkstk_ms") {
        hints.push(
            "hint: undefined stack probe (`___chkstk_ms`): for kernel-mode or `-nostdlib` builds, pass `-mno-stack-arg-probe` and keep stack frames small".into(),
        );
    }

    // 6. Locked output binary (`Permission denied` / `Access is denied`).
    if is_output_locked_message(&lower) {
        hints.push(
            "hint: output file is locked: stop any running instance of the program, or if Windows Defender is holding a transient lock, exclude the build directory with `Add-MpPreference`".into(),
        );
    }

    hints
}

/// True when linker output indicates the output `.exe`/`.dll` could not be opened for writing.
pub fn is_output_locked_message(lower: &str) -> bool {
    let open_err = lower.contains("cannot open output file")
        || lower.contains("failed to open")
        || lower.contains("cannot open ")
        || lower.contains("failed to remove file")
        // lld 22+
        || lower.contains("failed to write output")
        || lower.contains("lnk1104");
    let access_err = lower.contains("permission denied")
        || lower.contains("access is denied")
        || lower.contains("process cannot access the file")
        || lower.contains("os error 5")
        || lower.contains("os error 32");
    open_err && access_err
}

// ---------------------------------------------------------------------------
// Tests: libtest (cargo test) and CTest
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TestFailure {
    pub name: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub col: Option<u32>,
    /// What the test printed before failing (`println!` output).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct TestSummary {
    pub passed: u32,
    pub failed: u32,
    pub ignored: u32,
    /// Tests skipped by the name filter.
    #[serde(skip_serializing_if = "is_zero_u32")]
    pub filtered_out: u32,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failures: Vec<TestFailure>,
    /// A failure has no message here, so the raw output must not be left out.
    #[serde(skip)]
    pub unexplained: bool,
}

fn is_zero_u32(n: &u32) -> bool {
    *n == 0
}

fn clip(text: &str, max: usize) -> String {
    clip_end(text.trim(), max)
}

/// Shorten test output to about [`MAX_FAILURE_MESSAGE`], keeping the start and, mostly, the end:
/// a test that logs a lot prints its failure last.
fn clip_failure(text: &str) -> String {
    // ASan's shadow dump is about as long as the whole budget and is printed last.
    let stripped = strip_asan_shadow(text);
    let t = stripped.as_deref().unwrap_or(text).trim();
    if t.len() <= MAX_FAILURE_MESSAGE {
        return t.to_string();
    }
    let lines: Vec<String> = without_passed_gtests(t)
        .into_iter()
        .map(|l| clip_end(l, MAX_FAILURE_LINE))
        .collect();
    let size = |l: &String| l.len() + 1;
    if lines.iter().map(size).sum::<usize>() <= MAX_FAILURE_MESSAGE {
        return lines.join("\n");
    }
    // How many lines of `it` fit in `budget`.
    fn fitting<'a>(it: impl Iterator<Item = &'a String>, mut budget: usize) -> usize {
        it.take_while(|l| match budget.checked_sub(l.len() + 1) {
            Some(left) => {
                budget = left;
                true
            }
            None => false,
        })
        .count()
    }
    let head = fitting(lines.iter(), MAX_FAILURE_MESSAGE / 4);
    let used: usize = lines[..head].iter().map(size).sum();
    let tail = fitting(lines[head..].iter().rev(), MAX_FAILURE_MESSAGE - used);
    let omitted = lines.len() - head - tail;
    let mut kept = lines[..head].to_vec();
    kept.push(format!("… ({omitted} lines omitted) …"));
    kept.extend_from_slice(&lines[lines.len() - tail..]);
    kept.join("\n")
}

/// Lines of `text` without the GoogleTest cases that passed and its banners. A `[ RUN ]`
/// with no `[ OK ]` stays: it names the test that crashed.
fn without_passed_gtests(text: &str) -> Vec<&str> {
    const RUN: &str = "[ RUN      ] ";
    let mut kept: Vec<&str> = Vec::new();
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with("[----------]") || t.starts_with("[==========]") {
            continue;
        }
        if let Some(passed) = t.strip_prefix("[       OK ] ") {
            let start = kept
                .iter()
                .rposition(|l| l.trim().strip_prefix(RUN).is_some_and(|name| passed.starts_with(name)));
            if let Some(start) = start {
                kept.truncate(start);
                continue;
            }
        }
        kept.push(line);
    }
    kept
}

fn clip_end(t: &str, max: usize) -> String {
    if t.len() <= max {
        return t.to_string();
    }
    let mut end = max;
    while !t.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &t[..end])
}

/// Number before `word` in `"... 3 passed; 1 failed; ..."`.
fn count_before(text: &str, word: &str) -> Option<u32> {
    let idx = text.find(word)?;
    text[..idx].split_whitespace().last()?.parse().ok()
}

/// `src\main.rs:8:30` → (file, line, col).
fn split_location(loc: &str) -> Option<(String, u32, Option<u32>)> {
    let loc = loc.trim().trim_end_matches(':');
    let (rest, last) = loc.rsplit_once(':')?;
    let last: u32 = last.parse().ok()?;
    match rest.rsplit_once(':') {
        Some((file, l)) if l.parse::<u32>().is_ok() && !file.is_empty() => {
            Some((file.to_string(), l.parse().ok()?, Some(last)))
        }
        _ => Some((rest.to_string(), last, None)),
    }
}

/// Fill `failure` from the lines of a panic (`thread 'x' panicked at src\main.rs:8:30:` + message);
/// lines before the panic are what the test printed.
fn apply_panic(failure: &mut TestFailure, body: &[&str]) {
    let panic_idx = body.iter().position(|l| l.contains("panicked at "));
    let mut msg_lines: Vec<&str> = Vec::new();
    if let Some(pi) = panic_idx {
        let printed = clip_failure(&body[..pi].join("\n"));
        if !printed.is_empty() {
            failure.output = Some(printed);
        }
        let after = body[pi].split_once("panicked at ").map(|(_, r)| r).unwrap_or("");
        // 1.73+: `panicked at src\main.rs:8:30:` + message lines.
        // Older: `panicked at 'msg', src/main.rs:8:30`.
        if let Some(stripped) = after.strip_prefix('\'') {
            if let Some((msg, loc)) = stripped.rsplit_once("', ") {
                msg_lines.push(msg);
                if let Some((f, l, c)) = split_location(loc) {
                    failure.file = Some(f);
                    failure.line = Some(l);
                    failure.col = c;
                }
            }
        } else if let Some((f, l, c)) = split_location(after) {
            failure.file = Some(f);
            failure.line = Some(l);
            failure.col = c;
        }
        for l in &body[pi + 1..] {
            if l.starts_with("note: run with `RUST_BACKTRACE") || l.starts_with("stack backtrace:") {
                break;
            }
            // `#[should_panic(expected)]` explains itself after the panic.
            msg_lines.push(l);
        }
        let rest = body[pi + 1..]
            .iter()
            .skip_while(|l| !l.starts_with("note: panic did not contain expected string"));
        for l in rest {
            if !msg_lines.contains(l) {
                msg_lines.push(l);
            }
        }
    } else {
        msg_lines.extend(body.iter().copied());
    }
    failure.message = clip_failure(&msg_lines.join("\n"));
}

/// Panics printed directly to stderr (`--nocapture`): thread name and its lines.
fn stderr_panics(stderr: &str) -> Vec<(String, Vec<&str>)> {
    let mut out: Vec<(String, Vec<&str>)> = Vec::new();
    let mut open = false;
    for line in stderr.lines().map(|l| l.trim_end_matches('\r')) {
        let thread = line
            .strip_prefix("thread '")
            .filter(|_| line.contains(" panicked at "))
            .and_then(|r| r.split_once('\''));
        if let Some((name, _)) = thread {
            out.push((name.to_string(), vec![line]));
            open = true;
        } else if line.starts_with("note: run with `RUST_BACKTRACE")
            || line.starts_with("stack backtrace:")
            || line.starts_with("error: test failed")
        {
            open = false;
        } else if let Some((_, lines)) = out.last_mut().filter(|_| open) {
            lines.push(line);
        }
    }
    out
}

/// Test name without the mode libtest adds to the status line only.
fn libtest_name(raw: &str) -> &str {
    let name = raw.trim();
    [" - should panic", " - compile fail", " - compile"]
        .iter()
        .find_map(|mode| name.strip_suffix(mode))
        .unwrap_or(name)
}

/// Parse libtest's human output (all test binaries of a `cargo test` run). `stderr` is where
/// panics go with `--nocapture`.
pub fn parse_libtest(stdout: &str, stderr: &str) -> Option<TestSummary> {
    let lines: Vec<&str> = stdout.lines().map(|l| l.trim_end_matches('\r')).collect();
    let mut summary = TestSummary::default();
    let (mut line_pass, mut line_fail, mut line_ignored) = (0u32, 0u32, 0u32);
    let mut saw_result = false;
    let mut saw_any = false;
    let mut failed_names: Vec<String> = Vec::new();
    let mut blocks: Vec<(String, Vec<&str>)> = Vec::new();
    // Failures of the current test binary (names can repeat across binaries).
    let mut section_start = 0;

    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        if let Some(rest) = line.strip_prefix("test result: ") {
            saw_result = true;
            summary.passed += count_before(rest, " passed").unwrap_or(0);
            summary.failed += count_before(rest, " failed").unwrap_or(0);
            summary.ignored += count_before(rest, " ignored").unwrap_or(0);
            summary.filtered_out += count_before(rest, " filtered out").unwrap_or(0);
            section_start = failed_names.len();
            continue;
        }
        if line == "failures:" {
            // The closing list of names: with `--nocapture` the test's own output splits its status
            // line, so this is the only complete source.
            while let Some(name) = lines.get(i).and_then(|l| l.strip_prefix("    ")) {
                i += 1;
                if !name.starts_with(' ') && !failed_names[section_start..].iter().any(|n| n == name) {
                    failed_names.push(name.to_string());
                }
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("test ") {
            if let Some((name, status)) = rest.rsplit_once(" ... ") {
                saw_any = true;
                let status = status.trim();
                if status.starts_with("ok") {
                    line_pass += 1;
                } else if status.starts_with("FAILED") {
                    line_fail += 1;
                    failed_names.push(libtest_name(name).to_string());
                } else if status.starts_with("ignored") {
                    line_ignored += 1;
                }
            }
            continue;
        }
        if let Some(name) = line.strip_prefix("---- ").and_then(|r| r.strip_suffix(" stdout ----")) {
            let mut body = Vec::new();
            while i < lines.len() {
                let l = lines[i];
                if l.starts_with("---- ") || l == "failures:" || l.starts_with("test result: ") {
                    break;
                }
                body.push(l);
                i += 1;
            }
            blocks.push((name.to_string(), body));
        }
    }
    if !saw_any && !saw_result {
        return None;
    }
    if !saw_result {
        summary.passed = line_pass;
        summary.failed = line_fail;
        summary.ignored = line_ignored;
    }
    let panics = stderr_panics(stderr);
    let blank = |name: &str| TestFailure {
        name: name.to_string(),
        message: String::new(),
        file: None,
        line: None,
        col: None,
        output: None,
    };
    for name in failed_names {
        let mut failure = blank(&name);
        if let Some((_, body)) = blocks.iter().find(|(n, _)| *n == name) {
            apply_panic(&mut failure, body);
        }
        if failure.message.is_empty() {
            if let Some((_, body)) = panics.iter().find(|(n, _)| *n == name) {
                apply_panic(&mut failure, body);
            }
        }
        // rustdoc compiles a doctest as a file of its own: the panic's line is not one of the source.
        if let Some((_, line)) = name.rsplit_once(" (line ").filter(|_| name.contains(" - ")) {
            if let Some(line) = line.split(')').next().and_then(|n| n.parse().ok()) {
                if failure.line.is_some() {
                    (failure.line, failure.col) = (Some(line), None);
                }
            }
        }
        summary.failures.push(failure);
    }
    // `--test-threads=1` runs tests on the main thread, in order: match panics to failures only when
    // there is exactly one for each (a passing `#[should_panic]` test prints one too).
    let on_main: Vec<_> = panics.iter().filter(|(n, _)| n == "main").collect();
    let silent = summary.failures.iter().filter(|f| f.message.is_empty()).count();
    if silent == on_main.len() {
        let missing = summary.failures.iter_mut().filter(|f| f.message.is_empty());
        for (failure, (_, body)) in missing.zip(on_main) {
            apply_panic(failure, body);
        }
    }
    for failure in summary.failures.iter_mut().filter(|f| f.message.is_empty()) {
        failure.message = "test failed (no output captured)".into();
        summary.unexplained = true;
    }
    summary.unexplained |= summary.failed as usize > summary.failures.len();
    Some(summary)
}

/// Parse `ctest --output-on-failure` output.
pub fn parse_ctest(stdout: &str) -> Option<TestSummary> {
    let lines: Vec<&str> = stdout.lines().map(|l| l.trim_end_matches('\r')).collect();
    let mut summary = TestSummary::default();
    let mut saw_any = false;
    let is_test_line = |l: &str| -> Option<(String, String)> {
        let t = l.trim_start();
        let (counter, rest) = t.split_once(" Test ")?;
        let (n, m) = counter.split_once('/')?;
        if n.trim().parse::<u32>().is_err() || m.trim().parse::<u32>().is_err() {
            return None;
        }
        let rest = rest.trim_start().strip_prefix('#')?;
        let (_, rest) = rest.split_once(": ")?;
        let name_end = rest.find(" .").or_else(|| rest.find("***")).unwrap_or(rest.len());
        let name = rest[..name_end].trim().to_string();
        let status = rest[name_end..].trim_start_matches([' ', '.']).trim();
        // Strip the trailing "0.01 sec".
        let status = status
            .strip_suffix(" sec")
            .map(|s| s.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.'))
            .unwrap_or(status)
            .trim()
            .to_string();
        Some((name, status))
    };
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        let Some((name, status)) = is_test_line(line) else {
            continue;
        };
        saw_any = true;
        let st = status.trim_start_matches('*');
        if st.starts_with("Passed") {
            summary.passed += 1;
            continue;
        }
        if st.contains("Disabled") || st.starts_with("Skipped") {
            summary.ignored += 1;
            continue;
        }
        summary.failed += 1;
        let mut output = Vec::new();
        while i < lines.len() {
            let l = lines[i];
            let t = l.trim_start();
            if is_test_line(l).is_some()
                || t.starts_with("Start ")
                    && t[6..]
                        .split(':')
                        .next()
                        .is_some_and(|n| n.trim().parse::<u32>().is_ok())
                || t.contains("% tests passed")
            {
                break;
            }
            output.push(l);
            i += 1;
        }
        let out_text = output.join("\n");
        let message = if out_text.trim().is_empty() {
            st.trim_end_matches(char::is_whitespace).to_string()
        } else {
            format!("{st}\n{}", out_text.trim())
        };
        summary.failures.push(TestFailure {
            name,
            message: clip_failure(&message),
            file: None,
            line: None,
            col: None,
            output: None,
        });
    }
    saw_any.then_some(summary)
}

// ---------------------------------------------------------------------------
// Windows crash codes and LLDB output
// ---------------------------------------------------------------------------

/// Human description of a Windows NTSTATUS exit code that means the process crashed.
pub fn describe_crash(code: i32) -> Option<String> {
    let status = code as u32;
    let what = match status {
        0xC000_0005 => "access violation (null or invalid pointer)",
        0xC000_00FD => "stack overflow (infinite recursion?)",
        0xC000_0094 => "integer division by zero",
        0xC000_0095 => "integer overflow",
        0xC000_001D => "illegal instruction",
        0xC000_0409 => "fail-fast: stack buffer overrun, abort() or Rust panic=abort",
        0xC000_0135 => "a required DLL was not found (link statically or put the DLL next to the .exe)",
        0xC000_0139 => "DLL entry point not found (DLL version mismatch)",
        0xC000_007B => "invalid image format (32/64-bit DLL mismatch)",
        0xC000_013A => "terminated by Ctrl+C",
        0xC000_0374 => "heap corruption",
        0x8000_0003 => "breakpoint / assertion trap (__debugbreak, __builtin_trap)",
        0xC000_0602 => "unknown C++ exception / fail-fast",
        0x2047_4343 => "uncaught C++ exception",
        _ => return None,
    };
    Some(format!("{what} (0x{status:08X})"))
}

/// `STATUS_DLL_NOT_FOUND` as a process exit code.
pub const STATUS_DLL_NOT_FOUND: i32 = 0xC000_0135u32 as i32;

/// The `SUMMARY: AddressSanitizer: heap-buffer-overflow <file>:4:39 in main` line that
/// ASan/UBSan/LSan print last, without the `SUMMARY: ` prefix.
pub fn sanitizer_summary(stderr: &str) -> Option<String> {
    let summaries: Vec<(&str, &str)> = stderr
        .lines()
        .filter_map(|l| {
            let rest = l.trim().strip_prefix("SUMMARY: ")?;
            let (tool, _) = rest.split_once(": ")?;
            tool.ends_with("Sanitizer").then_some((tool, rest))
        })
        .collect();
    // A memory error (ASan & co.) ends the program and matters most: its last SUMMARY.
    // ASan prints `dir\sub/file.cpp`: make the path consistently native.
    if let Some((_, rest)) = summaries.iter().rev().find(|(t, _)| *t != "UndefinedBehaviorSanitizer") {
        return Some(clip(&native_path(rest), 300));
    }
    // UBSan reports and keeps going (exit code 0): its `file:line:col: runtime error: ...`
    // lines say more than `SUMMARY: ... undefined-behavior file:line`.
    let mut hits = stderr.lines().filter(|l| l.contains(": runtime error: "));
    if let Some(first) = hits.next() {
        let more = hits.count();
        let extra = if more > 0 {
            format!(" (+{more} more)")
        } else {
            String::new()
        };
        return Some(clip(
            &format!("UndefinedBehaviorSanitizer: {}{extra}", native_path(first.trim())),
            300,
        ));
    }
    summaries.last().map(|(_, rest)| clip(&native_path(rest), 300))
}

/// `text` without ASan's `Shadow bytes around the buggy address` dump and its legend (~1.4 KB per
/// report that the error, stacks and `SUMMARY` already explain); `None` when there is none.
pub fn strip_asan_shadow(text: &str) -> Option<String> {
    const DUMP: &str = "Shadow bytes around the buggy address";
    const LEGEND: &str = "Shadow byte legend";
    if !text.contains(DUMP) {
        return None;
    }
    let is_hex_bytes = |s: &str| {
        s.split_whitespace()
            .all(|b| b.len() == 2 && b.bytes().all(|c| c.is_ascii_hexdigit()))
    };
    let mut in_dump = false;
    let kept: Vec<&str> = text
        .lines()
        .filter(|line| {
            let t = line.trim();
            if t.starts_with(DUMP) || t.starts_with(LEGEND) {
                in_dump = true;
                return false;
            }
            // `=>0x100480020000: fa fa 00 00[fa]fa` or `Heap left redzone:       fa`.
            let is_row = t.trim_start_matches("=>").starts_with("0x")
                || (line.starts_with(' ') && t.split_once(':').is_some_and(|(_, bytes)| is_hex_bytes(bytes)));
            in_dump = in_dump && is_row;
            !in_dump
        })
        .collect();
    Some(kept.join("\n"))
}

/// First line of `texts` that reports an error (`Error: no checks enabled.`,
/// `error: ...`, `fatal ...`), for summaries of failures nothing else explains.
pub fn first_error_line(texts: &[&str]) -> Option<String> {
    texts.iter().flat_map(|t| t.lines()).find_map(|l| {
        let t = l.trim();
        let lower = t.to_ascii_lowercase();
        let is_error = lower.starts_with("error")
            || lower.starts_with("fatal")
            || lower.contains(": error")
            || lower.contains(": fatal");
        (is_error && t.len() > 5).then(|| clip(t, 200))
    })
}

/// One line of a test failure for summaries. CTest's status alone (`Failed`) says nothing: take the
/// line of the test's output that names the problem, else the last one it printed.
pub fn failure_headline(message: &str) -> String {
    const PROBLEM: &[&str] = &["assert", "error:", ": failure", "expected"];
    let mut lines = message.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = lines.next().unwrap_or_default();
    if first != "Failed" {
        return first.to_string();
    }
    let output: Vec<&str> = lines.collect();
    let names_problem = |l: &&&str| {
        let lower = l.to_ascii_lowercase();
        PROBLEM.iter().any(|p| lower.contains(p))
    };
    let line = output.iter().find(names_problem).or(output.last()).copied();
    clip(line.unwrap_or(first), 200)
}

/// Remove ANSI escapes: CSI (`ESC[31m`) and OSC (`ESC]0;title BEL`).
pub fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for n in chars.by_ref() {
                if n.is_ascii_alphabetic() {
                    break;
                }
            }
            continue;
        }
        if c == '\u{1b}' && chars.peek() == Some(&']') {
            // Ends with BEL or `ESC \`.
            while let Some(n) = chars.next() {
                if n == '\u{7}' || (n == '\u{1b}' && chars.next_if_eq(&'\\').is_some()) {
                    break;
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// `\\?\C:\a` → `C:\a`, `\\?\UNC\srv\share` → `\\srv\share`.
pub fn strip_verbatim(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}");
    }
    path.strip_prefix(r"\\?\").unwrap_or(path).to_string()
}

/// `Diff in <file>:16:` (rustfmt 1.8+) or `Diff in <file> at line 16:` (older).
fn parse_rustfmt_header(line: &str) -> Option<(String, u32)> {
    let rest = line.trim_end().strip_prefix("Diff in ")?.strip_suffix(':')?;
    if let Some((file, l)) = rest.rsplit_once(" at line ") {
        return Some((strip_verbatim(file), l.trim().parse().ok()?));
    }
    let (file, l) = rest.rsplit_once(':')?;
    Some((strip_verbatim(file), l.trim().parse().ok()?))
}

/// Parse `cargo fmt --check` output: one diagnostic per unformatted hunk, with the
/// diff in `notes`.
pub fn parse_rustfmt_check(stdout: &str) -> Vec<CompilerDiagnostic> {
    let text = strip_ansi(stdout);
    let mut out: Vec<CompilerDiagnostic> = Vec::new();
    let mut diff: Vec<&str> = Vec::new();
    let flush = |out: &mut Vec<CompilerDiagnostic>, diff: &mut Vec<&str>| {
        if let Some(d) = out.last_mut() {
            if !diff.is_empty() {
                let mut text = diff.join("\n");
                if text.len() > MAX_FAILURE_MESSAGE {
                    let mut end = MAX_FAILURE_MESSAGE;
                    while !text.is_char_boundary(end) {
                        end -= 1;
                    }
                    text.truncate(end);
                    text.push('…');
                }
                d.notes.push(format!("diff:\n{}", text.trim_end()));
            }
        }
        diff.clear();
    };
    for line in text.lines().map(|l| l.trim_end_matches('\r')) {
        if let Some((file, line_no)) = parse_rustfmt_header(line) {
            flush(&mut out, &mut diff);
            if out.len() >= MAX_DIAGNOSTICS {
                break;
            }
            let mut d = CompilerDiagnostic::new("error", "code is not rustfmt-formatted (run rust_cargo action=fmt)");
            d.file = Some(native_path(&file));
            d.line = Some(line_no);
            d.code = Some("rustfmt".into());
            out.push(d);
        } else if !out.is_empty() {
            diff.push(line);
        }
    }
    flush(&mut out, &mut diff);
    out
}

/// Longer function names lose their type arguments.
const MAX_FUNCTION_NAME: usize = 80;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Frame {
    pub index: u32,
    pub function: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub module: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub col: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct LldbOutcome {
    pub launched: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_status: Option<i32>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub backtrace: Vec<Frame>,
    /// Frames left out: runtime internals and the middle of very deep backtraces (`index` shows the gap).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frames_omitted: Option<usize>,
    /// Frame `variables` belong to, when it is not frame 0: the first one with source on disk
    /// (a crash inside `abort`, `throw` or a panic stops in runtime code).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variables_frame: Option<u32>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub variables: Vec<String>,
    /// Lines left out of `variables`; every local keeps at least its first line.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variables_omitted: Option<usize>,
    /// Frames that belong to Rust's `std`, libc++ or the CRT startup.
    #[serde(skip)]
    pub runtime_frames: Vec<u32>,
    /// Index in `variables` where each local starts.
    #[serde(skip)]
    pub variable_starts: Vec<usize>,
    /// `(breakpoint number, line, file)` of every place the breakpoints resolved to before the run.
    #[serde(skip)]
    pub breakpoint_locations: Vec<(u32, u32, String)>,
    /// Breakpoint conditions LLDB could not evaluate: it stops there as if there were none.
    #[serde(skip)]
    pub bad_conditions: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unresolved_breakpoints: Vec<String>,
}

impl LldbOutcome {
    /// Keep both ends of a very deep backtrace: where it stopped and how it got there. Infinite
    /// recursion otherwise returns hundreds of identical frames.
    pub fn shorten_backtrace(&mut self) {
        if self.backtrace.len() > MAX_BACKTRACE {
            let omitted = self.backtrace.len() - 2 * BACKTRACE_EDGE;
            self.backtrace.drain(BACKTRACE_EDGE..BACKTRACE_EDGE + omitted);
            *self.frames_omitted.get_or_insert(0) += omitted;
        }
    }

    /// Leave the type arguments out of very long function names.
    pub fn shorten_functions(&mut self) {
        for f in &mut self.backtrace {
            if f.function.len() > MAX_FUNCTION_NAME {
                f.function = without_type_arguments(&f.function);
            }
        }
    }

    /// Leave out the runtime's own frames (a Rust panic has over 20 around the one that matters) and
    /// the thread entry point below them, unless nothing of the program would be left.
    pub fn drop_runtime_frames(&mut self, keep_top: bool) {
        let is_runtime = |f: &Frame| self.runtime_frames.contains(&f.index);
        let frames = &self.backtrace;
        let keep: Vec<bool> = frames
            .iter()
            .enumerate()
            .map(|(i, f)| {
                let thread_entry =
                    f.function.starts_with("BaseThreadInitThunk") || f.function.starts_with("RtlUserThreadStart");
                // The C `main` that rustc generates sits between `lang_start` and the CRT startup.
                let c_main = f.file.is_none()
                    && f.function.starts_with("main")
                    && i > 0
                    && is_runtime(&frames[i - 1])
                    && frames.get(i + 1).is_some_and(is_runtime);
                (keep_top && i == 0) || !(is_runtime(f) || thread_entry || c_main)
            })
            .collect();
        let has_program_frame = frames
            .iter()
            .zip(&keep)
            .any(|(f, k)| *k && f.file.is_some() && !is_runtime(f));
        if !has_program_frame {
            return;
        }
        let omitted = keep.iter().filter(|k| !**k).count();
        if omitted > 0 {
            let mut keep = keep.into_iter();
            self.backtrace.retain(|_| keep.next().unwrap_or(true));
            self.frames_omitted = Some(omitted);
        }
    }

    /// Shorten big locals one by one, so a huge array never hides the variables after it.
    pub fn shorten_variables(&mut self) {
        let total = self.variables.len();
        if total <= MAX_VARIABLE_LINES || self.variable_starts.is_empty() {
            return;
        }
        let per_local = (MAX_VARIABLE_LINES / self.variable_starts.len()).max(1);
        let mut kept = Vec::new();
        let mut omitted = 0;
        for (i, &start) in self.variable_starts.iter().enumerate() {
            let end = self.variable_starts.get(i + 1).copied().unwrap_or(total);
            let shown = (end - start).min(per_local);
            kept.extend_from_slice(&self.variables[start..start + shown]);
            if shown < end - start {
                omitted += end - start - shown;
                kept.push(format!("… ({} more lines)", end - start - shown));
            }
        }
        self.variables = kept;
        self.variables_omitted = Some(omitted);
    }

    /// One entry per local: LLDB prints a line for every field or element.
    pub fn join_variables(&mut self) {
        let mut joined: Vec<String> = Vec::new();
        for line in self.variables.drain(..) {
            match joined.last_mut() {
                Some(last) if !starts_local(&line) => {
                    let sep = if last.ends_with('{') || line == "}" { " " } else { ", " };
                    last.push_str(sep);
                    last.push_str(&line);
                }
                _ => joined.push(line),
            }
        }
        self.variables = joined;
    }
}

/// `a::Ser<&mut Vec<u8>>::map::<T>(x=1)` -> `a::Ser<…>::map::<…>(x=1)`. A qualified path such as
/// `<Point as Serialize>::go` keeps its outer brackets. Unbalanced names stay as they are.
fn without_type_arguments(name: &str) -> String {
    let mut out = String::new();
    let mut depth = 0usize;
    let mut previous = ' ';
    for (at, c) in name.char_indices() {
        // The arguments hold values, not types.
        if depth == 0 && c == '(' && !name[at..].starts_with("(anonymous") {
            out.push_str(&name[at..]);
            return out;
        }
        let opens = c == '<' && (depth > 0 || previous.is_alphanumeric() || matches!(previous, '_' | ':'));
        if opens && !out.ends_with("operator") {
            if depth == 0 {
                out.push_str("<…>");
            }
            depth += 1;
        } else if depth == 0 {
            out.push(c);
        } else if c == '>' && previous != '-' {
            depth -= 1;
        }
        previous = c;
    }
    if depth == 0 {
        out
    } else {
        name.to_string()
    }
}

/// What an LLDB stop reason that only gives the number (`Exception 0xc00000fd encountered at
/// address 0x...`) means. `None` when LLDB already explains it (`...: Access violation ...`).
pub fn describe_stop_reason(reason: &str) -> Option<String> {
    let (code, rest) = reason.strip_prefix("Exception 0x")?.split_once(' ')?;
    if rest.contains(": ") {
        return None;
    }
    describe_crash(u32::from_str_radix(code, 16).ok()? as i32)
}

/// `frame #0: 0x00007ff7 crash.exe`deref(p=0x0) at crash.cpp:2:28`
fn parse_frame(line: &str) -> Option<Frame> {
    let t = line.trim_start().trim_start_matches('*').trim_start();
    let rest = t.strip_prefix("frame #")?;
    let (idx, rest) = rest.split_once(':')?;
    let index: u32 = idx.trim().parse().ok()?;
    let rest = rest.trim();
    // Drop the address.
    let rest = match rest.split_once(' ') {
        Some((addr, r)) if addr.starts_with("0x") => r.trim(),
        _ => rest,
    };
    let (module, func_part) = match rest.split_once('`') {
        Some((m, f)) => (Some(m.trim().to_string()), f),
        None => (None, rest),
    };
    let (function, loc) = match func_part.rsplit_once(" at ") {
        Some((f, l)) => (f.trim(), Some(l.trim())),
        None => (func_part.trim(), None),
    };
    let mut frame = Frame {
        index,
        function: function.to_string(),
        module,
        file: None,
        line: None,
        col: None,
    };
    if let Some((f, l, c)) = loc.and_then(split_location) {
        frame.file = Some(f);
        frame.line = Some(l);
        frame.col = c;
    }
    Some(frame)
}

/// Read one LLDB command argument starting at `s`: either `"..."` (unescaping `\"` / `\\`)
/// or an unquoted whitespace-delimited token, returning `(value, remaining)`.
fn parse_lldb_arg(s: &str) -> Option<(String, &str)> {
    let s = s.trim_start();
    if let Some(after_open) = s.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = after_open.char_indices();
        while let Some((idx, c)) = chars.next() {
            match c {
                '\\' => match chars.next() {
                    Some((_, next)) => out.push(next),
                    None => out.push('\\'),
                },
                '"' => return Some((out, &after_open[idx + 1..])),
                _ => out.push(c),
            }
        }
        return Some((out, ""));
    }
    let end = s.find(char::is_whitespace).unwrap_or(s.len());
    if end == 0 {
        return None;
    }
    Some((s[..end].to_string(), &s[end..]))
}

fn extract_lldb_bp_spec(cmd: &str) -> String {
    let rest = cmd.strip_prefix("(lldb) breakpoint set ").unwrap_or(cmd).trim();
    if let Some(after) = rest.strip_prefix("--name ") {
        if let Some((name, _)) = parse_lldb_arg(after) {
            return name;
        }
    }
    if let Some(after_file) = rest.strip_prefix("--file ") {
        if let Some((file, after)) = parse_lldb_arg(after_file) {
            if let Some(after_line) = after.trim_start().strip_prefix("--line ") {
                if let Some((line, _)) = parse_lldb_arg(after_line) {
                    return format!("{file}:{line}");
                }
            }
        }
    }
    rest.to_string()
}

/// Extract stop reason, exit status, backtrace and frame variables from an `lldb -b` transcript.
pub fn parse_lldb(transcript: &str) -> LldbOutcome {
    let mut out = LldbOutcome::default();
    let lines: Vec<&str> = transcript.lines().map(|l| l.trim_end_matches('\r')).collect();
    let mut frames: Vec<Frame> = Vec::new();
    let mut in_vars = false;
    // Echo of Anvil's own frame-selection script: LLDB prints the selected frame again.
    let mut in_script = false;
    // Lines that explain a bad condition arrive in the middle of whatever is being printed.
    let mut in_condition_error = false;
    let mut in_string = false;
    let mut last_bp_spec: Option<String> = None;
    // Breakpoints LLDB reported as pending (`Breakpoint N: no locations`) and ones that later resolved.
    let mut pending_ids: Vec<(u32, String)> = Vec::new();
    let mut resolved_ids: Vec<u32> = Vec::new();
    for line in &lines {
        let t = line.trim();
        if let Some((_, detail)) = t.split_once("error evaluating condition of breakpoint ") {
            out.bad_conditions.push(detail.to_string());
            in_condition_error = true;
            continue;
        }
        if in_condition_error {
            // `error: <user expression>:1:1: use of undeclared identifier 'x'`, `1 | x == 1`, `| ^`
            if t.is_empty() || t == "(lldb)" || t.starts_with("error: ") || t.starts_with('|') || t.contains(" | ") {
                continue;
            }
            in_condition_error = false;
        }
        if in_script && !t.starts_with("(lldb) ") {
            if let Some(list) = t.strip_prefix(LLDB_RUNTIME_MARKER.trim_end()) {
                out.runtime_frames = list.split(',').filter_map(|n| n.trim().parse().ok()).collect();
            }
            if let Some((index, path)) = t.strip_prefix(LLDB_FILE_MARKER).and_then(|r| r.split_once('|')) {
                let frame = frames.iter_mut().find(|f| index.parse() == Ok(f.index));
                if let Some(frame) = frame.filter(|f| f.file.is_some()) {
                    frame.file = Some(native_path(path));
                }
            }
            if let Some(rest) = t.strip_prefix(LLDB_BREAKPOINT_MARKER) {
                let mut parts = rest.splitn(3, '|');
                let mut number = || parts.next().and_then(|n| n.parse().ok());
                if let (Some(id), Some(line)) = (number(), number()) {
                    let file = native_path(parts.next().unwrap_or_default());
                    out.breakpoint_locations.push((id, line, file));
                }
            }
            if let Some(n) = t.strip_prefix(LLDB_FRAME_MARKER).and_then(|n| n.parse().ok()) {
                out.variables_frame = Some(n).filter(|n| *n > 0);
            }
            continue;
        }
        if t.starts_with("(lldb) ") {
            in_script = t.starts_with("(lldb) script ");
            in_string = false;
            if t.starts_with("(lldb) breakpoint set ") {
                last_bp_spec = Some(extract_lldb_bp_spec(t));
            } else {
                last_bp_spec = None;
            }
            in_vars = t == "(lldb) frame variable" || t.starts_with("(lldb) frame variable ");
            if in_vars {
                out.variables.clear();
                out.variable_starts.clear();
            }
            continue;
        }
        if t.contains("no locations (pending)") || t.contains("Unable to resolve breakpoint to any actual locations") {
            let label = last_bp_spec.clone().unwrap_or_else(|| t.to_string());
            if let Some(id) = lldb_bp_number(t.strip_prefix("Breakpoint ").unwrap_or("")) {
                pending_ids.push((id, label.clone()));
            }
            if !out.unresolved_breakpoints.contains(&label) {
                out.unresolved_breakpoints.push(label);
            }
            continue;
        }
        // A pending breakpoint resolves later, e.g. when the DLL holding its code loads.
        if let Some(id) = t
            .split_once("location added to breakpoint ")
            .or_else(|| t.split_once("locations added to breakpoint "))
            .and_then(|(_, rest)| lldb_bp_number(rest))
        {
            resolved_ids.push(id);
        }
        if t.starts_with("Process ") && (t.contains(" launched") || t.contains(" stopped")) {
            out.launched = true;
        }
        if let Some(rest) = t.split_once(" exited with status = ").map(|(_, r)| r) {
            out.launched = true;
            out.exit_status = rest.split_whitespace().next().and_then(|n| n.parse().ok());
            in_vars = false;
            continue;
        }
        if let Some((_, reason)) = t.split_once("stop reason = ") {
            if let Some(id) = reason.trim().strip_prefix("breakpoint ").and_then(lldb_bp_number) {
                resolved_ids.push(id);
            }
            out.stop_reason = Some(reason.trim().to_string());
            continue;
        }
        if let Some(frame) = parse_frame(line) {
            // The stop print repeats frame #0; a later backtrace replaces it.
            if frame.index == 0 {
                frames.clear();
            }
            frames.push(frame);
            continue;
        }
        // Rust strings: `s = "abc" {` and then one line per byte, which the value already shows.
        if in_string {
            in_string = t != "}";
            continue;
        }
        if in_vars && !t.is_empty() {
            let string = t.strip_suffix(" {").filter(|v| v.ends_with('"') && v.contains(" = \""));
            in_string = string.is_some();
            let t = string.unwrap_or(t);
            if line.starts_with('(') {
                out.variable_starts.push(out.variables.len());
            }
            out.variables.push(t.to_string());
        }
    }
    out.backtrace = frames;
    let resolved_labels: Vec<&String> = pending_ids
        .iter()
        .filter(|(id, _)| resolved_ids.contains(id))
        .map(|(_, label)| label)
        .collect();
    out.unresolved_breakpoints.retain(|l| !resolved_labels.contains(&l));
    out
}

/// A line of `frame variable` that begins a local, e.g. `(int) x = 1`; its fields have no type.
fn starts_local(line: &str) -> bool {
    line.starts_with('(')
}

/// Leading breakpoint number of `"3: ..."`, `"3.1 ..."` or `"3"`.
fn lldb_bp_number(s: &str) -> Option<u32> {
    let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    s[..end].parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_errors_are_reported_once_at_the_user_line() {
        let hdr = "C:\\a\\toolchains\\llvm\\include\\c++\\v1\\__algorithm";
        let raw = format!(
            concat!(
                "{h}\\comp.h:42:18: error: invalid operands to binary expression ('const N' and 'const N')\n",
                "{h}\\sort.h:49:39: note: in instantiation of function template specialization 'x' requested here\n",
                "C:\\p\\main.cpp:6:49: note: in instantiation of function template specialization 'std::sort' requested here\n",
                "{h}\\sort.h:777:9: error: no matching function for call to '__sort3'\n",
                "{h}\\sort.h:101:1: note: candidate template ignored: a\n",
                "C:\\p\\main.cpp:9:1: error: use of undeclared identifier 'y'\n",
            ),
            h = hdr
        );
        let mut diags = parse_clang_diagnostics(&raw);
        assert_eq!(diags.len(), 3);
        assert_eq!(compact_template_errors(&mut diags), 1);
        assert_eq!(diags.len(), 2);
        let d = &diags[0];
        assert_eq!(
            (d.file.as_deref(), d.line, d.col),
            (Some("C:\\p\\main.cpp"), Some(6), Some(49))
        );
        assert!(d.message.starts_with("in template: invalid operands"), "{d:?}");
        assert!(d.notes[0].ends_with("comp.h:42"), "{d:?}");
        assert!(!d.notes.iter().any(|n| n.contains("sort.h")), "{d:?}");
        assert_eq!(diags[1].line, Some(9));
    }

    #[test]
    fn long_function_names_lose_type_arguments() {
        let short = |n: &str| without_type_arguments(n);
        assert_eq!(
            short("<&mut s::Ser<&mut Vec<u8>> as c::Ser>::map(self={a:1}, len=Some(1))"),
            "<&mut s::Ser<…> as c::Ser>::map(self={a:1}, len=Some(1))"
        );
        assert_eq!(
            short("s::to_writer::<&mut Vec<u8>, fn(A) -> B>(x=1)"),
            "s::to_writer::<…>(x=1)"
        );
        for same in [
            "a::operator<(x=1)",
            "std::operator<<char>(a=1)",
            "f(s=\"a<b>c\")",
            "a::operator->()",
        ] {
            assert_eq!(short(same), same);
        }
    }

    #[test]
    fn failure_headlines_say_what_went_wrong() {
        for (message, headline) in [
            ("Failed\nesperado 10, veio 9.0", "esperado 10, veio 9.0"),
            (
                "Failed\nstart\nt.cpp:6: expected 4, got 5\nbye",
                "t.cpp:6: expected 4, got 5",
            ),
            (
                "Failed\n[ RUN ] a.b\na.cpp:5: Failure\n1 FAILED TEST",
                "a.cpp:5: Failure",
            ),
            ("Failed", "Failed"),
            ("Exception: SegFault\nlog", "Exception: SegFault"),
            ("assertion failed: x\nmore", "assertion failed: x"),
            ("", ""),
        ] {
            assert_eq!(failure_headline(message), headline);
        }
    }

    #[test]
    fn doctest_failures_point_to_the_source_line() {
        let name = "core\\src\\lib.rs - add (line 11)";
        let stdout = format!(
            concat!(
                "test {n} ... FAILED\n\nfailures:\n\n---- {n} stdout ----\n",
                "thread 'main' (1) panicked at core\\src\\lib.rs:6:1:\nboom\n\nfailures:\n    {n}\n\n",
                "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n",
            ),
            n = name
        );
        let f = &parse_libtest(&stdout, "").unwrap().failures[0];
        assert_eq!((f.line, f.col, f.message.trim()), (Some(11), None, "boom"));
    }

    #[test]
    fn cpp23_names_and_undefined_symbols_say_where_to_look() {
        let raw = concat!(
            "C:\\p\\a.cpp:3:18: error: no member named 'println' in namespace 'std'; did you mean 'printf'?\n",
            "C:\\p\\a.cpp:4:18: error: no member named 'printlm' in namespace 'std'\n",
            "ld.lld: error: undefined symbol: gone\n>>> referenced by C:/p/link.c:2\n>>>               C:/t/link.o:(main)\n",
        );
        let d = parse_clang_diagnostics(raw);
        assert!(d[0].notes.iter().any(|n| n.contains("-std=c++23")), "{d:?}");
        assert!(d[1].notes.is_empty(), "{d:?}");
        assert_eq!((d[2].file.as_deref(), d[2].line), (Some("C:\\p\\link.c"), Some(2)));
    }

    #[test]
    fn lldb_script_output_completes_frames_and_breakpoints() {
        let mut o = parse_lldb(concat!(
            "(lldb) script _=[print()]\nanvil-bp 1|12|C:\\p\\src\\main.rs\n(lldb) run\nProcess 1 launched: 'a.exe'\n",
            "(lldb) thread backtrace\n* thread #1, stop reason = breakpoint 1.1\n",
            "  * frame #0: 0x01 a.exe`main at main.rs:12:3\n",
            "(lldb) script import os\nanvil-runtime \nanvil-file 0|C:/p/src/main.rs\n",
            "(lldb) frame variable\n(Vec) v = size=2 {\n  [0] = 1\n  [1] = 2\n}\n(int) i = 3\n",
        ));
        assert_eq!(o.breakpoint_locations, [(1, 12, "C:\\p\\src\\main.rs".to_string())]);
        assert_eq!(o.backtrace[0].file.as_deref(), Some("C:\\p\\src\\main.rs"));
        o.join_variables();
        assert_eq!(o.variables, ["(Vec) v = size=2 { [0] = 1, [1] = 2 }", "(int) i = 3"]);
    }

    #[test]
    fn libtest_failures_keep_their_reason_with_nocapture_and_should_panic() {
        let stdout = concat!(
            "running 1 test\ntest tests::bad ... debug line\nFAILED\n\nfailures:\n\nfailures:\n    tests::bad\n\n",
            "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 4 filtered out; finished in 0.00s\n",
        );
        let stderr = "\nthread 'main' (77) panicked at src\\lib.rs:45:44:\nassertion failed: x\nnote: run with `RUST_BACKTRACE=1`\nerror: test failed\n";
        let s = parse_libtest(stdout, stderr).unwrap();
        assert_eq!((s.failed, s.filtered_out, s.unexplained), (1, 4, false));
        assert_eq!(
            (s.failures[0].name.as_str(), s.failures[0].line),
            ("tests::bad", Some(45))
        );
        assert_eq!(s.failures[0].message, "assertion failed: x");
        assert!(parse_libtest(stdout, "").unwrap().unexplained);

        let panics = concat!(
            "test tests::wrong - should panic ... FAILED\n\nfailures:\n\n---- tests::wrong stdout ----\n",
            "thread 'tests::wrong' panicked at src\\lib.rs:50:24:\nabc\nnote: run with `RUST_BACKTRACE=1` environment variable\n",
            "note: panic did not contain expected string\n      panic message: \"abc\"\n\nfailures:\n    tests::wrong\n\n",
            "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n",
        );
        let s = parse_libtest(panics, "").unwrap();
        assert_eq!(s.failures.len(), 1);
        assert_eq!(s.failures[0].line, Some(50));
        assert!(
            s.failures[0].message.contains("did not contain expected string"),
            "{s:?}"
        );
    }

    #[test]
    fn a_huge_local_does_not_hide_the_ones_after_it() {
        let mut t = String::from("(lldb) frame variable\n(int[100]) big = {\n");
        for i in 0..100 {
            t.push_str(&format!("  [{i}] = 0\n"));
        }
        t.push_str("}\n(int) last = 7\n");
        let mut o = parse_lldb(&t);
        o.shorten_variables();
        assert!(o.variables.len() < 40, "{}", o.variables.len());
        assert_eq!(o.variables.last().unwrap(), "(int) last = 7");
        assert!(o.variables_omitted.unwrap() > 60);
    }

    #[test]
    fn parses_cargo_compiler_messages_with_label_help_and_fix() {
        let msg = serde_json::json!({
            "reason": "compiler-message",
            "message": {
                "level": "error", "code": {"code": "E0308"}, "message": "mismatched types",
                "spans": [
                    {"file_name": "src/main.rs", "line_start": 4, "line_end": 4, "column_start": 21,
                     "column_end": 22, "is_primary": true, "label": "expected `String`, found `i32`"},
                    {"file_name": "src/main.rs", "line_start": 4, "line_end": 4, "column_start": 12,
                     "column_end": 18, "is_primary": false, "label": "expected due to this"}
                ],
                "children": [{
                    "level": "help", "message": "try using a conversion method",
                    "spans": [{"file_name": "src/main.rs", "line_start": 4, "line_end": 4, "column_start": 22,
                               "column_end": 22, "is_primary": true, "suggested_replacement": ".to_string()",
                               "suggestion_applicability": "MaybeIncorrect"}],
                    "children": []
                }]
            }
        });
        let sample = format!(
            "{{\"reason\":\"compiler-artifact\"}}\n{msg}\n{{\"reason\":\"build-finished\",\"success\":false}}\n"
        );
        let (diags, rest) = parse_cargo_json_diagnostics(&sample);
        assert!(rest.is_empty());
        assert_eq!(diags.len(), 1);
        let d = &diags[0];
        assert_eq!(
            (d.file.as_deref(), d.line, d.col),
            (Some("src/main.rs"), Some(4), Some(21))
        );
        assert_eq!(d.code.as_deref(), Some("E0308"));
        assert_eq!(d.label.as_deref(), Some("expected `String`, found `i32`"));
        assert!(
            d.notes
                .iter()
                .any(|n| n == "help: try using a conversion method: `.to_string()`"),
            "{d:?}"
        );
        assert!(
            d.notes
                .iter()
                .any(|n| n.starts_with("note: expected due to this (src/main.rs:4:12)")),
            "{d:?}"
        );
        assert_eq!(d.fixes.len(), 1);
        assert_eq!(d.fixes[0].replacement, ".to_string()");
        assert_eq!((d.fixes[0].col, d.fixes[0].end_col), (22, 22));
        assert!(d.short().contains("mismatched types (expected `String`, found `i32`)"));
    }

    #[test]
    fn cargo_parser_drops_summaries_and_deduplicates() {
        let warn = "{\"reason\":\"compiler-message\",\"message\":{\"level\":\"warning\",\"code\":{\"code\":\"unused_variables\"},\"message\":\"unused variable: `x`\",\"spans\":[{\"file_name\":\"src/lib.rs\",\"line_start\":2,\"column_start\":9,\"is_primary\":true}],\"children\":[]}}\n";
        let summary = "{\"reason\":\"compiler-message\",\"message\":{\"level\":\"warning\",\"message\":\"1 warning emitted\",\"spans\":[],\"children\":[]}}\n";
        let sample = format!("{warn}{warn}{summary}running 1 test\n{{\"custom\":true}}\ntest works ... ok\n");
        let (diags, rest) = parse_cargo_json_diagnostics(&sample);
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert!(
            rest.contains("running 1 test") && rest.contains("{\"custom\":true}"),
            "{rest}"
        );
    }

    #[test]
    fn errors_are_never_evicted_by_many_warnings() {
        let mut raw = String::new();
        for i in 1..=MAX_DIAGNOSTICS + 5 {
            raw.push_str(&format!(
                "{{\"reason\":\"compiler-message\",\"message\":{{\"level\":\"warning\",\"message\":\"w{i}\",\"spans\":[{{\"file_name\":\"src/lib.rs\",\"line_start\":{i},\"column_start\":1,\"is_primary\":true}}],\"children\":[]}}}}\n"
            ));
        }
        raw.push_str(
            "{\"reason\":\"compiler-message\",\"message\":{\"level\":\"error\",\"code\":{\"code\":\"E0425\"},\"message\":\"boom\",\"spans\":[{\"file_name\":\"src/lib.rs\",\"line_start\":999,\"column_start\":1,\"is_primary\":true}],\"children\":[]}}\n",
        );
        let (diags, _) = parse_cargo_json_diagnostics(&raw);
        assert_eq!(diags.len(), MAX_DIAGNOSTICS);
        assert!(
            diags.iter().any(|d| d.level == "error" && d.message == "boom"),
            "error must evict a trailing warning instead of being dropped"
        );

        let mut clang = String::new();
        for i in 1..=MAX_DIAGNOSTICS + 5 {
            clang.push_str(&format!("src/a.c:{i}:1: warning: unused {i} [-Wunused]\n"));
        }
        clang.push_str("src/a.c:999:1: error: undeclared identifier 'x'\n");
        let cdiags = parse_clang_diagnostics(&clang);
        assert_eq!(cdiags.len(), MAX_DIAGNOSTICS);
        assert!(
            cdiags
                .iter()
                .any(|d| d.level == "error" && d.message.contains("undeclared")),
            "clang error must not be dropped after MAX_DIAGNOSTICS warnings"
        );
    }

    #[test]
    fn parses_clang_lines_codes_notes_and_fixits() {
        let sample = concat!(
            "C:/proj/main.cpp:6:9: warning: unused variable 'unused' [-Wunused-variable]\r\n",
            "    6 |     int unused = 5;\r\n",
            "C:\\proj\\main.c:12:5: error: use of undeclared identifier 'foo'; did you mean 'for'?\n",
            "fix-it:\"C:\\\\proj\\\\main.c\":{12:5-12:8}:\"for\"\n",
            "C:\\proj\\util.h:3:5: note: 'for' declared here\n",
            "/src/a.c:7: error: boom\n",
            "C:/proj/main.cpp:6:9: warning: unused variable 'unused' [-Wunused-variable]\n",
        );
        let diags = parse_clang_diagnostics(sample);
        assert_eq!(diags.len(), 3, "{diags:?}");
        assert_eq!(diags[0].code.as_deref(), Some("-Wunused-variable"));
        assert_eq!(diags[0].message, "unused variable 'unused'");
        assert_eq!(diags[1].file.as_deref(), Some(r"C:\proj\main.c"));
        assert_eq!(diags[1].fixes.len(), 1);
        assert_eq!(diags[1].fixes[0].replacement, "for");
        assert_eq!(diags[1].fixes[0].file, r"C:\proj\main.c");
        assert_eq!(
            diags[1].notes,
            vec![r"note: 'for' declared here (C:\proj\util.h:3:5)".to_string()]
        );
        assert_eq!((diags[2].line, diags[2].col), (Some(7), None));
    }

    #[test]
    fn parses_linker_and_driver_errors() {
        let sample = concat!(
            "main.cpp:6:9: warning: unused variable 'unused' [-Wunused-variable]\r\n",
            "ld.lld: error: undefined symbol: add(int, int)\r\n",
            ">>> referenced by C:/Users/x/Temp/main-ea6ae1.o:(main)\r\n",
            "\r\n",
            "ld.lld: error: undefined symbol: greet()\r\n",
            ">>> referenced by main.o:(main)\r\n",
            "clang-20: error: linker command failed with exit code 1 (use -v to see invocation)\r\n",
            "clang++: error: no such file or directory: 'missing.cpp'\n",
            "ninja: build stopped: subcommand failed.\n",
        );
        let diags = parse_clang_diagnostics(sample);
        assert_eq!(diags.len(), 4, "{diags:?}");
        assert_eq!(diags[1].code.as_deref(), Some("linker"));
        assert_eq!(diags[1].level, "error");
        assert_eq!(diags[1].message, "undefined symbol: add(int, int)");
        assert_eq!(
            diags[1].notes,
            vec![r"referenced by C:\Users\x\Temp\main-ea6ae1.o:(main)".to_string()]
        );
        assert_eq!(diags[3].code.as_deref(), Some("driver"));
        assert!(diags.iter().all(|d| !d.message.starts_with("linker command failed")));
    }

    #[test]
    fn attaches_windows_linker_hints_for_msvc_crt_mangling_and_locks() {
        let msvc_mangled = "ld.lld: error: undefined symbol: ?compute@@YAHHH@Z\n>>> referenced by main.o:(main)\n";
        let d = parse_clang_diagnostics(msvc_mangled);
        assert!(d[0].notes.iter().any(|n| n.contains("MSVC C++ name mangling")), "{d:?}");

        let msvc_gs = "ld.lld: error: undefined symbol: __security_cookie\n>>> referenced by vendor.lib(a.obj)\n";
        let d = parse_clang_diagnostics(msvc_gs);
        assert!(d[0].notes.iter().any(|n| n.contains("MSVC static CRT")), "{d:?}");

        let crt = "ld.lld: error: undefined symbol: __acrt_iob_func\n";
        let d = parse_clang_diagnostics(crt);
        assert!(d[0].notes.iter().any(|n| n.contains("msvcrt.dll and UCRT")), "{d:?}");

        let gnullvm_sc = "ld.lld: error: undefined symbol: _gnu_exception_handler\n";
        let d = parse_clang_diagnostics(gnullvm_sc);
        assert!(
            d[0].notes.iter().any(|n| n.contains("link-self-contained=yes")),
            "{d:?}"
        );

        let chkstk = "ld.lld: error: undefined symbol: ___chkstk_ms\n";
        let d = parse_clang_diagnostics(chkstk);
        assert!(d[0].notes.iter().any(|n| n.contains("-mno-stack-arg-probe")), "{d:?}");

        let locked = "ld.lld: error: failed to open app.exe: permission denied\n";
        let d = parse_clang_diagnostics(locked);
        assert!(d[0].notes.iter().any(|n| n.contains("output file is locked")), "{d:?}");
    }

    #[test]
    fn attaches_hints_for_windows_sdk_headers_missing_from_mingw() {
        let d3d = "src\\gpu.c:16:10: fatal error: 'd3dkmthk.h' file not found\n   16 | #include <d3dkmthk.h>\n";
        let d = parse_clang_diagnostics(d3d);
        assert_eq!(d[0].level, "error");
        assert!(
            d[0].notes
                .iter()
                .any(|n| n.contains("Windows SDK/WDK-only") && n.contains("gdi32")),
            "{d:?}"
        );

        let ddk = "drv.c:1:10: fatal error: 'ntddk.h' file not found\n";
        let d = parse_clang_diagnostics(ddk);
        assert!(d[0].notes.iter().any(|n| n.contains("<ddk/ntddk.h>")), "{d:?}");

        let atl = "a.cpp:2:10: fatal error: 'atlbase.h' file not found\n";
        let d = parse_clang_diagnostics(atl);
        assert!(d[0].notes.iter().any(|n| n.contains("MSVC-only")), "{d:?}");

        // Project headers get no hint.
        let own = "main.c:3:10: fatal error: 'config.h' file not found\n";
        let d = parse_clang_diagnostics(own);
        assert!(d[0].notes.iter().all(|n| !n.starts_with("hint:")), "{d:?}");
        assert!(missing_header_hint("D3DKMTHK.H").is_some());
        assert!(missing_header_hint("windows.h").is_none());
    }

    #[test]
    fn parses_cmake_errors() {
        let sample = concat!(
            "-- Configuring incomplete, errors occurred!\n",
            "CMake Error at CMakeLists.txt:4 (add_executable):\n",
            "  Cannot find source file:\n",
            "\n",
            "    src/nope.cpp\n",
            "\n",
            "\n",
            "CMake Error: The source directory \"C:/x\" does not exist.\n",
        );
        let diags = parse_clang_diagnostics(sample);
        assert_eq!(diags.len(), 2, "{diags:?}");
        assert_eq!(diags[0].file.as_deref(), Some("CMakeLists.txt"));
        assert_eq!(diags[0].line, Some(4));
        assert_eq!(diags[0].message, "Cannot find source file: src/nope.cpp");
        assert_eq!(diags[1].message, "The source directory \"C:/x\" does not exist.");
    }

    #[test]
    fn absolutizes_relative_paths_against_bases_and_ancestors() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        let member = ws.join("member");
        std::fs::create_dir_all(member.join("src")).unwrap();
        std::fs::create_dir_all(ws.join("other/src")).unwrap();
        std::fs::write(ws.join("other/src/lib.rs"), "").unwrap();
        // Cargo reports `other/src/lib.rs` relative to the workspace root, not the member.
        let got = absolutize("other/src/lib.rs", &[&member]);
        assert_eq!(got, ws.join("other").join("src").join("lib.rs").display().to_string());
        assert_eq!(absolutize("C:/a/b.rs", &[&member]), r"C:\a\b.rs");
        assert_eq!(
            absolutize("src/none.rs", &[&member]),
            member.join("src").join("none.rs").display().to_string()
        );
    }

    #[test]
    fn parses_libtest_failures_with_location() {
        let out = concat!(
            "running 3 tests\n",
            "test tests::ok_one ... ok\n",
            "test tests::t ... FAILED\n",
            "test tests::skip ... ignored\n",
            "\n",
            "failures:\n",
            "\n",
            "---- tests::t stdout ----\n",
            "computing 2 + 2\n",
            "thread 'tests::t' panicked at src\\main.rs:8:30:\n",
            "assertion `left == right` failed\n",
            "  left: 4\n",
            " right: 5\n",
            "note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n",
            "\n",
            "\n",
            "failures:\n",
            "    tests::t\n",
            "\n",
            "test result: FAILED. 1 passed; 1 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.00s\n",
        );
        let s = parse_libtest(out, "").unwrap();
        assert_eq!((s.passed, s.failed, s.ignored), (1, 1, 1));
        assert_eq!(s.failures.len(), 1);
        let f = &s.failures[0];
        assert_eq!(f.name, "tests::t");
        assert_eq!(
            (f.file.as_deref(), f.line, f.col),
            (Some(r"src\main.rs"), Some(8), Some(30))
        );
        assert!(
            f.message.starts_with("assertion `left == right` failed"),
            "{}",
            f.message
        );
        assert!(f.message.contains("right: 5") && !f.message.contains("RUST_BACKTRACE"));
        assert_eq!(f.output.as_deref(), Some("computing 2 + 2"));
        assert!(parse_libtest("Compiling foo\n", "").is_none());
    }

    #[test]
    fn parses_ctest_output() {
        let out = concat!(
            "Test project C:/p/build\n",
            "    Start 1: ok_test\n",
            "1/3 Test #1: ok_test ..........................   Passed    0.01 sec\n",
            "    Start 2: bad\n",
            "2/3 Test #2: bad ..............................***Failed    0.02 sec\n",
            "expected 3 got 4\n",
            "    Start 3: crash\n",
            "3/3 Test #3: crash ............................***Exception: SegFault  0.01 sec\n",
            "\n",
            "33% tests passed, 2 tests failed out of 3\n",
        );
        let s = parse_ctest(out).unwrap();
        assert_eq!((s.passed, s.failed), (1, 2));
        assert_eq!(s.failures[0].name, "bad");
        assert!(s.failures[0].message.starts_with("Failed"), "{}", s.failures[0].message);
        assert!(s.failures[0].message.contains("expected 3 got 4"));
        assert_eq!(s.failures[1].name, "crash");
        assert_eq!(s.failures[1].message, "Exception: SegFault");
        assert!(parse_ctest("No tests were found!!!\n").is_none());
    }

    #[test]
    fn long_ctest_output_keeps_the_failure_at_the_end() {
        let mut out = String::from("1/1 Test #1: noisy ....***Failed    0.02 sec\nfirst line\n");
        for i in 0..500 {
            out.push_str(&format!("log line {i}\n"));
        }
        out.push_str("t.cpp:6: expected 4, got 5\n\n0% tests passed, 1 tests failed out of 1\n");
        let msg = parse_ctest(&out).unwrap().failures.remove(0).message;
        assert!(msg.starts_with("Failed\nfirst line\nlog line 0\n"), "{msg}");
        assert!(msg.ends_with("log line 499\nt.cpp:6: expected 4, got 5"), "{msg}");
        assert!(msg.contains(" lines omitted) …"), "{msg}");
        assert!(msg.len() <= MAX_FAILURE_MESSAGE + 60, "{}", msg.len());
    }

    #[test]
    fn long_gtest_output_drops_passed_cases_and_clips_long_lines() {
        let mut out = String::from("1/1 Test #1: fmt ....***Failed    0.02 sec\n");
        let passed = |out: &mut String, from: usize| {
            for i in from..from + 100 {
                out.push_str(&format!("[ RUN      ] s.t{i}\nnoise\n[       OK ] s.t{i} (0 ms)\n"));
            }
        };
        passed(&mut out, 0);
        out.push_str(&format!(
            "[ RUN      ] s.bad\na.cc:9: Failure\n  Which is: \"{}\"\n",
            "é".repeat(2000)
        ));
        out.push_str("[  FAILED  ] s.bad (1 ms)\n");
        passed(&mut out, 100);
        out.push_str("[ RUN      ] s.crashes\n");
        let msg = parse_ctest(&out).unwrap().failures.remove(0).message;
        assert!(
            msg.starts_with("Failed\n[ RUN      ] s.bad\na.cc:9: Failure\n  Which is: \"éé"),
            "{msg}"
        );
        assert!(
            msg.ends_with("…\n[  FAILED  ] s.bad (1 ms)\n[ RUN      ] s.crashes"),
            "{msg}"
        );
        assert!(!msg.contains("OK ]") && !msg.contains("noise"), "{msg}");
    }

    #[test]
    fn analyzer_paths_keep_the_notes_next_to_the_bug() {
        let mut s = String::from(
            "C:\\a.cpp:22:68: warning: Use of memory after it is released [clang-analyzer-cplusplus.NewDelete]\n",
        );
        s.push_str("C:\\a.cpp:13:22: note: Assuming 'argc' is <= 1\n");
        for l in 1..10 {
            s.push_str(&format!("C:\\a.cpp:{l}:3: note: Taking false branch\n"));
        }
        s.push_str("C:\\a.cpp:22:33: note: Memory is allocated\nC:\\a.cpp:22:45: note: Memory is released\n");
        assert_eq!(
            parse_clang_diagnostics(&s)[0].notes,
            [
                "note: Assuming 'argc' is <= 1 (13:22)",
                "note: Memory is allocated (22:33)",
                "note: Memory is released (22:45)"
            ]
        );
        // Still too many: the first two and the ones closest to the bug stay.
        let mut notes: Vec<String> = (0..20).map(|i| format!("note: step {i}")).collect();
        trim_analyzer_notes(&mut notes);
        assert_eq!(notes.len(), MAX_NOTES);
        assert_eq!(
            (notes[1].as_str(), notes[2].as_str()),
            ("note: step 1", "note: step 14")
        );
        assert_eq!(notes[MAX_NOTES - 1], "note: step 19");
    }

    #[test]
    fn runtime_frames_are_left_out_of_a_panic_backtrace() {
        let t = concat!(
            "    frame #0: 0x01 a.exe`__rustc::rust_panic at panicking.rs:883:16\n",
            "    frame #1: 0x01 a.exe`<rv::Foo as core::fmt::Display>::fmt(self=0x1) at main.rs:4:5\n",
            "    frame #2: 0x01 a.exe`core::fmt::write at mod.rs:9:5\n",
            "    frame #3: 0x01 a.exe`rv::main at main.rs:10:25\n",
            "    frame #4: 0x01 a.exe`std::rt::lang_start::<()> at rt.rs:205:5\n",
            "    frame #5: 0x01 a.exe`main + 47\n",
            "    frame #6: 0x01 a.exe`__tmainCRTStartup at crtexe.c:271:11\n",
            "    frame #7: 0x01 kernel32.dll`BaseThreadInitThunk + 23\n",
            "(lldb) script x\nanvil-runtime 0,2,4,6\nanvil-frame 1\n",
        );
        let indexes = |o: &LldbOutcome| o.backtrace.iter().map(|f| f.index).collect::<Vec<_>>();
        let mut o = parse_lldb(t);
        assert_eq!(o.variables_frame, Some(1));
        o.drop_runtime_frames(false);
        assert_eq!((indexes(&o), o.frames_omitted), (vec![1, 3], Some(6)));

        let mut crash = parse_lldb(t);
        crash.drop_runtime_frames(true);
        assert_eq!(indexes(&crash), [0, 1, 3]);

        let mut only_runtime = parse_lldb(t);
        only_runtime.backtrace.truncate(1);
        only_runtime.drop_runtime_frames(true);
        assert_eq!((indexes(&only_runtime), only_runtime.frames_omitted), (vec![0], None));
    }

    #[test]
    fn deep_backtraces_keep_both_ends() {
        let mut t = String::from("Process 1 launched: 'x'\n(lldb) thread backtrace\n");
        for i in 0..250 {
            t.push_str(&format!(
                "    frame #{i}: 0x00007ff7eabe1403 a.exe`depth(n={i}) at a.cpp:5:73\n"
            ));
        }
        t.push_str("    frame #250: 0x00007ff7eabe1403 a.exe`main at a.cpp:19:3\n");
        let mut o = parse_lldb(&t);
        assert_eq!(o.backtrace.len(), 251, "parsing keeps every frame");
        o.shorten_backtrace();
        assert_eq!(o.backtrace.len(), 2 * BACKTRACE_EDGE);
        assert_eq!(o.frames_omitted, Some(251 - 2 * BACKTRACE_EDGE));
        assert_eq!(o.backtrace[BACKTRACE_EDGE - 1].index, 11);
        assert_eq!(o.backtrace[BACKTRACE_EDGE].index, 239);
        assert_eq!(o.backtrace.last().unwrap().function, "main");

        let mut short = parse_lldb("    frame #0: 0x00007ff7eabe1403 a.exe`main at a.cpp:19:3\n");
        short.shorten_backtrace();
        assert_eq!((short.backtrace.len(), short.frames_omitted), (1, None));
    }

    #[test]
    fn stop_reasons_with_only_a_code_are_explained() {
        let so = describe_stop_reason("Exception 0xc00000fd encountered at address 0x7ff776d026ca").unwrap();
        assert!(so.contains("stack overflow") && so.contains("0xC00000FD"), "{so}");
        assert_eq!(
            describe_stop_reason(
                "Exception 0xc0000005 encountered at address 0x1: Access violation reading location 0x0"
            ),
            None
        );
        assert_eq!(describe_stop_reason("breakpoint 1.1"), None);
    }

    #[test]
    fn parses_lldb_crash_transcript() {
        let t = concat!(
            "(lldb) target create \"./crash.exe\"\n",
            "(lldb) run\n",
            "Process 7360 launched: 'C:\\p\\crash.exe' (x86_64)\n",
            "Process 7360 stopped\n",
            "* thread #1, stop reason = Exception 0xc0000005 encountered at address 0x7ff7eabe13c9: Access violation reading location 0x00000000\n",
            "    frame #0: 0x00007ff7eabe13c9 crash.exe`deref(p=0x0000000000000000) at crash.cpp:2:28\n",
            "(lldb) thread backtrace\n",
            "* thread #1, stop reason = Exception 0xc0000005 encountered\n",
            "  * frame #0: 0x00007ff7eabe13c9 crash.exe`deref(p=0x0000000000000000) at crash.cpp:2:28\n",
            "    frame #1: 0x00007ff7eabe1403 crash.exe`main at crash.cpp:3:64\n",
            "    frame #4: 0x00007ffc2378dda7 kernel32.dll`BaseThreadInitThunk + 23\n",
            "(lldb) frame variable\n",
            "(int *) p = 0x0000000000000000\n",
            "(lldb) quit\n",
        );
        let o = parse_lldb(t);
        assert!(o.launched);
        assert!(o.stop_reason.as_deref().unwrap().starts_with("Exception 0xc0000005"));
        assert_eq!(o.backtrace.len(), 3);
        assert_eq!(o.backtrace[0].function, "deref(p=0x0000000000000000)");
        assert_eq!(o.backtrace[0].module.as_deref(), Some("crash.exe"));
        assert_eq!(
            (o.backtrace[1].file.as_deref(), o.backtrace[1].line),
            (Some("crash.cpp"), Some(3))
        );
        assert_eq!(o.backtrace[2].file, None);
        assert_eq!(o.variables, vec!["(int *) p = 0x0000000000000000".to_string()]);

        let exited = parse_lldb("Process 1 launched: 'x'\nProcess 1 exited with status = 3 (0x00000003)\n");
        assert_eq!(exited.exit_status, Some(3));
        assert!(exited.backtrace.is_empty());

        let unresolved = parse_lldb(concat!(
            "(lldb) breakpoint set --name \"missing_fn\" --condition \"x == 1\"\n",
            "Breakpoint 1: no locations (pending).\n",
            "WARNING:  Unable to resolve breakpoint to any actual locations.\n",
            "(lldb) breakpoint set --file \"C:\\\\my dir\\\\foo.cpp\" --line 42 --ignore-count 5 --condition \"a == \\\"hi\\\"\"\n",
            "Breakpoint 2: no locations (pending).\n",
            "Process 1 launched: 'x'\n",
            "Process 1 exited with status = 0 (0x00000000)\n",
        ));
        assert_eq!(
            unresolved.unresolved_breakpoints,
            vec!["missing_fn".to_string(), r"C:\my dir\foo.cpp:42".to_string()]
        );

        // Pending breakpoints in a DLL resolve once it loads and must not be reported.
        let late = parse_lldb(concat!(
            "(lldb) breakpoint set --file \"mylib.cpp\" --line 10\n",
            "Breakpoint 1: no locations (pending).\n",
            "WARNING:  Unable to resolve breakpoint to any actual locations.\n",
            "(lldb) breakpoint set --name \"later_fn\"\n",
            "Breakpoint 2: no locations (pending).\n",
            "(lldb) breakpoint set --name \"never_fn\"\n",
            "Breakpoint 3: no locations (pending).\n",
            "(lldb) run\n",
            "1 location added to breakpoint 2\n",
            "Process 7 launched: 'x'\n",
            "Process 7 stopped\n",
            "* thread #1, stop reason = breakpoint 1.1\n",
        ));
        assert_eq!(late.unresolved_breakpoints, vec!["never_fn".to_string()]);
        assert_eq!(late.stop_reason.as_deref(), Some("breakpoint 1.1"));
    }

    #[test]
    fn describes_windows_crash_codes() {
        assert!(describe_crash(-1073741819).unwrap().contains("access violation"));
        assert!(describe_crash(STATUS_DLL_NOT_FOUND).unwrap().contains("DLL"));
        assert_eq!(describe_crash(1), None);
    }

    #[test]
    fn strips_only_the_asan_shadow_dump() {
        let dump = "Shadow bytes around the buggy address:\n\
                    \x20 0x10048001ff80: 00 00 00 00 00 00 00 00\n\
                    =>0x100480020000: fa fa 00 00 fa fa 00 00[fa]fa\n\
                    \x20 0x100480020080: fa fa fa fa fa fa fa fa\n\
                    Shadow byte legend (one shadow byte represents 8 application bytes):\n\
                    \x20 Addressable:           00\n\
                    \x20 Partially addressable: 01 02 03 04 05 06 07 \n\
                    \x20 Right alloca redzone:    cb\n";
        let head =
            "==1==ERROR: AddressSanitizer: heap-buffer-overflow on address 0x1\n    #0 0x7ff6 in main a.c:2:54\n";
        let report = format!("{head}{dump}==1==ABORTING\n  after: 00\n");
        assert_eq!(
            strip_asan_shadow(&report).as_deref(),
            Some(format!("{head}==1==ABORTING\n  after: 00").as_str())
        );
        // `halt_on_error=0` prints several reports.
        let twice = strip_asan_shadow(&format!("{report}{report}")).unwrap();
        assert_eq!(twice.matches("ERROR: AddressSanitizer").count(), 2);
        assert!(!twice.contains("fa fa") && !twice.contains("legend"), "{twice}");
        assert_eq!(strip_asan_shadow("  0x10: 00 00\n"), None);

        // Test failures have a small budget: it goes to the error, not to the dump.
        let clipped = clip_failure(&format!("{head}{}\n{}==1==ABORTING", "x".repeat(200), dump.repeat(5)));
        assert!(
            clipped.contains("#0 0x7ff6 in main") && !clipped.contains("omitted"),
            "{clipped}"
        );
    }

    #[test]
    fn extracts_sanitizer_summaries_and_error_lines() {
        let asan = "==1==ERROR: AddressSanitizer: heap-buffer-overflow on address 0x1\n    #0 main\nSUMMARY: AddressSanitizer: heap-buffer-overflow C:\\w\\oob.cpp:4:39 in main\nShadow bytes\n==1==ABORTING";
        assert_eq!(
            sanitizer_summary(asan).as_deref(),
            Some("AddressSanitizer: heap-buffer-overflow C:\\w\\oob.cpp:4:39 in main")
        );
        assert_eq!(sanitizer_summary("SUMMARY: 3 tests passed"), None);
        let ubsan =
            "ub.c:6:5: runtime error: signed integer overflow: 2147483647 + 1 cannot be represented in type 'int'\n\
                     SUMMARY: UndefinedBehaviorSanitizer: undefined-behavior ub.c:6:5 \n\
                     ub.c:7:13: runtime error: shift exponent 32 is too large for 32-bit type 'int'\n\
                     SUMMARY: UndefinedBehaviorSanitizer: undefined-behavior ub.c:7:13 \n";
        assert_eq!(
            sanitizer_summary(ubsan).as_deref(),
            Some("UndefinedBehaviorSanitizer: ub.c:6:5: runtime error: signed integer overflow: 2147483647 + 1 cannot be represented in type 'int' (+1 more)")
        );
        let both = format!("{ubsan}SUMMARY: AddressSanitizer: heap-buffer-overflow a.c:1:2 in main\n");
        assert_eq!(
            sanitizer_summary(&both).as_deref(),
            Some("AddressSanitizer: heap-buffer-overflow a.c:1:2 in main")
        );

        let help = "USAGE: clang-tidy [options] <source0>\n  --checks=<string> - error checks";
        assert_eq!(
            first_error_line(&["Error: no checks enabled.\n", help]).as_deref(),
            Some("Error: no checks enabled.")
        );
        assert_eq!(first_error_line(&["Compiling x\nFinished"]), None);
    }

    #[test]
    fn parses_rustfmt_check_diffs() {
        let out = "Diff in \\\\?\\C:\\w\\src\\main.rs:16:\n mod tests {\n\u{1b}[31m-    fn a() { x(); }\n\u{1b}[0m\u{1b}[32m+    fn a() {\n\u{1b}[0m }\nDiff in C:\\w\\src\\lib.rs at line 3:\n-x\n+y\n";
        let d = parse_rustfmt_check(out);
        assert_eq!(d.len(), 2);
        assert_eq!(
            (d[0].file.as_deref(), d[0].line, d[0].level.as_str()),
            (Some("C:\\w\\src\\main.rs"), Some(16), "error")
        );
        assert_eq!(d[0].code.as_deref(), Some("rustfmt"));
        assert_eq!(
            d[0].notes,
            vec!["diff:\n mod tests {\n-    fn a() { x(); }\n+    fn a() {\n }".to_string()]
        );
        assert_eq!((d[1].file.as_deref(), d[1].line), (Some("C:\\w\\src\\lib.rs"), Some(3)));
        assert!(parse_rustfmt_check("").is_empty());
        assert_eq!(strip_verbatim(r"\\?\UNC\srv\s\a.rs"), r"\\srv\s\a.rs");
    }

    #[test]
    fn drops_self_duplicate_notes_and_shortens_same_file_notes() {
        let sample = concat!(
            "E:\\proj\\a.c:4:5: warning: Assigned value is uninitialized [clang-analyzer-core.uninitialized.Assign]\n",
            "E:\\proj\\a.c:4:5: note: Assigned value is uninitialized\n",
            "E:\\proj\\a.c:2:9: note: 'x' declared here\n",
            "E:\\proj\\b.h:7:1: note: macro expanded here\n",
        );
        let diags = parse_clang_diagnostics(sample);
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert_eq!(
            diags[0].notes,
            vec![
                "note: 'x' declared here (2:9)".to_string(),
                r"note: macro expanded here (E:\proj\b.h:7:1)".to_string(),
            ]
        );
    }

    #[test]
    fn collapses_clang_format_violations_per_file() {
        let sample = concat!(
            "E:\\proj\\a.c:2:17: error: code should be clang-formatted [-Wclang-format-violations]\n",
            "E:\\proj\\a.c:4:10: error: code should be clang-formatted [-Wclang-format-violations]\n",
            "E:\\proj\\a.c:4:13: error: code should be clang-formatted [-Wclang-format-violations]\n",
            "E:\\proj\\b.c:9:1: error: code should be clang-formatted [-Wclang-format-violations]\n",
            "clang-format: error: YAML:1:1: invalid config\n",
        );
        let collapsed = collapse_clang_format_diagnostics(parse_clang_diagnostics(sample));
        assert_eq!(collapsed.len(), 3, "{collapsed:?}");
        // Non-violation diagnostics pass through first.
        assert_eq!(collapsed[0].code.as_deref(), Some("driver"));
        assert_eq!(collapsed[1].file.as_deref(), Some(r"E:\proj\a.c"));
        assert_eq!(collapsed[1].line, Some(2));
        assert_eq!(
            collapsed[1].message,
            "3 formatting violations (lines 2, 4); run cc_format mode=fix"
        );
        assert_eq!(collapsed[2].file.as_deref(), Some(r"E:\proj\b.c"));
        assert_eq!((collapsed[2].line, collapsed[2].col), (Some(9), Some(1)));
        assert!(collapsed[2].message.contains("cc_format mode=fix"));
    }
}
