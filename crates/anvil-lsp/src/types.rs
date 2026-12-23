//! Agent-friendly (1-based line/column) LSP result types and language helpers.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::Serialize;

const MAX_SNIPPET_CHARS: usize = 120;

/// Supported LSP server families.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LanguageKind {
    Rust,
    Cpp,
}

impl LanguageKind {
    /// Detect language family from a source file extension.
    pub fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "rs" => Some(Self::Rust),
            "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "hxx" | "hh" | "m" | "mm" => Some(Self::Cpp),
            _ => None,
        }
    }

    /// Parse explicit language hint (`"rust"`, `"c"`, `"cpp"`, `"c++"`).
    pub fn parse_hint(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "rs" | "rust" | "rust-analyzer" => Some(Self::Rust),
            "c" | "cc" | "cpp" | "c++" | "cxx" | "clangd" => Some(Self::Cpp),
            _ => None,
        }
    }

    /// LSP `languageId` for a specific file.
    pub fn lsp_language_id(self, path: &Path) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::Cpp => match path
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase)
                .as_deref()
            {
                Some("c") => "c",
                Some("m") => "objective-c",
                Some("mm") => "objective-cpp",
                _ => "cpp",
            },
        }
    }

    /// Managed Anvil tool name for the server binary.
    pub fn server_tool(self) -> &'static str {
        match self {
            Self::Rust => "rust-analyzer",
            Self::Cpp => "clangd",
        }
    }
}

/// Returns `true` if `toml_text` defines a `[workspace]` table header (ignoring comments).
fn has_cargo_workspace_section(toml_text: &str) -> bool {
    toml_text.lines().any(|line| {
        let t = line.trim();
        if t.starts_with('#') {
            return false;
        }
        let code = t.split('#').next().unwrap_or("").trim();
        code == "[workspace]" || code.starts_with("[workspace.")
    })
}

/// Climb an unbroken chain of `CMakeLists.txt` parents (for `add_subdirectory()` projects).
fn topmost_cmake_root(ancestor: &Path) -> PathBuf {
    let mut best = ancestor;
    for higher in ancestor.ancestors().skip(1) {
        if !higher.join("CMakeLists.txt").is_file() {
            break;
        }
        best = higher;
    }
    best.to_path_buf()
}

/// Directory holding `compile_commands.json` for a C/C++ project rooted at `root`
/// (the root itself or one of the usual CMake build folders).
pub(crate) fn find_compile_commands_dir(root: &Path) -> Option<PathBuf> {
    for rel in [
        "",
        "build",
        "build-san",
        "out/build",
        "build-debug",
        "build-release",
        "cmake-build-debug",
        "cmake-build-release",
    ] {
        let dir = if rel.is_empty() {
            root.to_path_buf()
        } else {
            root.join(rel)
        };
        if dir.join("compile_commands.json").is_file() {
            return Some(dir);
        }
    }
    None
}

/// Highest consecutive ancestor that still has a `Makefile` (recursive make projects).
fn topmost_make_root(ancestor: &Path) -> PathBuf {
    let mut best = ancestor;
    for higher in ancestor.ancestors().skip(1) {
        if !higher.join("Makefile").is_file() {
            break;
        }
        best = higher;
    }
    best.to_path_buf()
}

/// Find the best workspace root for a source file (nearest Cargo.toml / CMakeLists.txt / compile_commands.json / .git).
pub fn discover_workspace_root(file: &Path, fallback: Option<&Path>) -> PathBuf {
    let start = if file.is_dir() {
        file
    } else {
        file.parent().unwrap_or(file)
    };
    match LanguageKind::from_path(file) {
        Some(LanguageKind::Rust) => {
            for ancestor in start.ancestors() {
                let cargo = ancestor.join("Cargo.toml");
                if cargo.is_file() {
                    // If this Cargo.toml itself defines `[workspace]`, it is already a standalone workspace root.
                    let is_own_workspace = std::fs::read_to_string(&cargo)
                        .map(|t| has_cargo_workspace_section(&t))
                        .unwrap_or(false);
                    if is_own_workspace {
                        return ancestor.to_path_buf();
                    }
                    // Otherwise prefer the nearest enclosing ancestor with a `[workspace]` table.
                    for higher in ancestor.ancestors().skip(1) {
                        let higher_cargo = higher.join("Cargo.toml");
                        if higher_cargo.is_file() {
                            if let Ok(text) = std::fs::read_to_string(&higher_cargo) {
                                if has_cargo_workspace_section(&text) {
                                    return higher.to_path_buf();
                                }
                            }
                        }
                    }
                    return ancestor.to_path_buf();
                }
            }
            for ancestor in start.ancestors() {
                if ancestor.join(".git").exists() {
                    return ancestor.to_path_buf();
                }
            }
        }
        Some(LanguageKind::Cpp) => {
            // Ancestor-first search for project markers so a subproject's own CMakeLists.txt
            // is never shadowed by an unrelated parent compile_commands.json.
            for ancestor in start.ancestors() {
                if ancestor.join("CMakeLists.txt").is_file() {
                    return topmost_cmake_root(ancestor);
                }
                if ancestor.join(".clangd").is_file() || find_compile_commands_dir(ancestor).is_some() {
                    return ancestor.to_path_buf();
                }
                if ancestor.join("Makefile").is_file() {
                    return topmost_make_root(ancestor);
                }
            }
            for ancestor in start.ancestors() {
                if ancestor.join(".git").exists() {
                    return ancestor.to_path_buf();
                }
            }
        }
        None => {
            for ancestor in start.ancestors() {
                if ancestor.join("Cargo.toml").is_file() {
                    return ancestor.to_path_buf();
                }
                if ancestor.join("CMakeLists.txt").is_file() {
                    return topmost_cmake_root(ancestor);
                }
                if ancestor.join("compile_commands.json").is_file() {
                    return ancestor.to_path_buf();
                }
            }
            for ancestor in start.ancestors() {
                if ancestor.join(".git").exists() {
                    return ancestor.to_path_buf();
                }
            }
        }
    }

    fallback.map(Path::to_path_buf).unwrap_or_else(|| start.to_path_buf())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiagnosticItem {
    /// 1-based start line.
    pub line: u32,
    /// 1-based start column.
    pub col: u32,
    /// 1-based end line.
    pub end_line: u32,
    /// 1-based end column.
    pub end_col: u32,
    /// `"error"`, `"warning"`, `"info"`, or `"hint"`.
    pub severity: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub message: String,
    /// Related locations (`relatedInformation`): "file:line:col: message".
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub related: Vec<String>,
    /// Titles of quick fixes the server offers for this diagnostic
    /// (apply them with `lsp_code_actions`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fixes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HoverInfo {
    pub contents: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub col: Option<u32>,
}

/// Result of `rust-analyzer/expandMacro` at a Rust macro call/derive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExpandedMacro {
    pub name: String,
    pub expansion: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LocationItem {
    pub file: PathBuf,
    /// 1-based start line.
    pub line: u32,
    /// 1-based start column.
    pub col: u32,
    /// 1-based end line.
    pub end_line: u32,
    /// 1-based end column.
    pub end_col: u32,
    /// Trimmed source line at `line`, capped for compact agent responses.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
}

/// Direction for `lsp_call_hierarchy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallDirection {
    Incoming,
    Outgoing,
    Both,
}

impl CallDirection {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "incoming" | "in" | "callers" => Some(Self::Incoming),
            "outgoing" | "out" | "callees" => Some(Self::Outgoing),
            "both" | "all" => Some(Self::Both),
            _ => None,
        }
    }
}

/// A function/method node returned by LSP `callHierarchy`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CallHierarchyItem {
    pub name: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub file: PathBuf,
    /// 1-based start line.
    pub line: u32,
    /// 1-based start column.
    pub col: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
}

/// One incoming caller or outgoing callee with its 1-based call sites.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CallHierarchyEntry {
    pub item: CallHierarchyItem,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub call_sites: Vec<LocationItem>,
}

/// Result of an LSP call hierarchy query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CallHierarchyResult {
    pub target: CallHierarchyItem,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub incoming: Vec<CallHierarchyEntry>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub outgoing: Vec<CallHierarchyEntry>,
    #[serde(skip_serializing_if = "is_zero_usize")]
    pub external_omitted: usize,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

fn is_zero_usize(n: &usize) -> bool {
    *n == 0
}

fn read_text_lossy(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    let raw = String::from_utf8(bytes).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
    Some(raw.strip_prefix('\u{feff}').map(str::to_string).unwrap_or(raw))
}

fn clip_snippet(raw_line: &str) -> Option<String> {
    let trimmed = raw_line.trim_end_matches('\r').trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().count() <= MAX_SNIPPET_CHARS {
        Some(trimmed.to_string())
    } else {
        let head: String = trimmed.chars().take(MAX_SNIPPET_CHARS.saturating_sub(1)).collect();
        Some(format!("{head}…"))
    }
}

/// Populate `snippet` for each location using cached per-file reads.
pub fn attach_location_snippets(locations: &mut [LocationItem]) {
    let mut cache: HashMap<PathBuf, Option<Vec<String>>> = HashMap::new();
    for loc in locations {
        if loc.snippet.is_some() || loc.line == 0 {
            continue;
        }
        let lines = cache
            .entry(loc.file.clone())
            .or_insert_with(|| read_text_lossy(&loc.file).map(|t| t.lines().map(str::to_string).collect()));
        if let Some(lines) = lines {
            if let Some(raw) = lines.get((loc.line - 1) as usize) {
                loc.snippet = clip_snippet(raw);
            }
        }
    }
}

/// Read a single trimmed 1-based line snippet from `file`.
pub fn read_line_snippet(file: &Path, line: u32) -> Option<String> {
    if line == 0 {
        return None;
    }
    let text = read_text_lossy(file)?;
    let raw = text.lines().nth((line - 1) as usize)?;
    clip_snippet(raw)
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceLexLang {
    Rust,
    C,
    Cpp,
}

impl SourceLexLang {
    fn from_path(path: &Path) -> Self {
        let ext = path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase);
        match ext.as_deref() {
            Some("rs") => Self::Rust,
            Some("c") => Self::C,
            _ => Self::Cpp,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LexState {
    Code,
    /// C/C++ `//` comment continued to the next line via a trailing `\`.
    LineComment,
    /// `/* ... */` block comment with nesting depth (Rust nests; C/C++ stays at 1).
    BlockComment(usize),
    /// Double-quoted string literal (`"..."`), multi-line in Rust or `\`-continued in C/C++.
    String,
    /// Rust raw string literal (`[b|c]r#*"..."#*`) with its `#` count.
    RustRawString(usize),
    /// C++ raw string literal (`[u8|u|U|L]R"delim(...)delim"`) with its delimiter bytes.
    CppRawString(Vec<u8>),
}

fn set_mask_false(mask: &mut Option<&mut [bool]>, range: std::ops::Range<usize>) {
    if let Some(m) = mask.as_deref_mut() {
        m[range].fill(false);
    }
}

/// True when `line` ends with an unescaped trailing `\` (odd number of trailing backslashes).
fn has_trailing_backslash(b: &[u8]) -> bool {
    b.iter().rev().take_while(|&&c| c == b'\\').count() % 2 == 1
}

/// Prefix length for a C++ raw string (`R"`, `uR"`, `UR"`, `LR"`, `u8R"`) starting at `i`,
/// returning the byte index of `R`.
fn cpp_raw_string_r_offset(b: &[u8], i: usize) -> Option<usize> {
    if i > 0 && is_ident_byte(b[i - 1]) {
        return None;
    }
    let r = if b[i] == b'R' {
        i
    } else if matches!(b[i], b'u' | b'U' | b'L') && i + 1 < b.len() && b[i + 1] == b'R' {
        i + 1
    } else if b[i] == b'u' && i + 2 < b.len() && b[i + 1] == b'8' && b[i + 2] == b'R' {
        i + 2
    } else {
        return None;
    };
    (r + 1 < b.len() && b[r + 1] == b'"').then_some(r)
}

fn find_cpp_raw_string_open(b: &[u8], start: usize) -> Option<usize> {
    let limit = (start + 17).min(b.len());
    for (offset, &ch) in b[start..limit].iter().enumerate() {
        if ch == b'(' {
            return Some(start + offset);
        }
        if ch.is_ascii_whitespace() || ch.is_ascii_control() || matches!(ch, b')' | b'\\' | b'"') {
            return None;
        }
    }
    None
}

/// Prefix length for a Rust raw string (`r`, `br`, `cr`) starting at `i`,
/// returning the byte index of `r`.
fn rust_raw_string_r_offset(b: &[u8], i: usize) -> Option<usize> {
    if i > 0 && is_ident_byte(b[i - 1]) {
        return None;
    }
    if b[i] == b'r' {
        Some(i)
    } else if matches!(b[i], b'b' | b'c') && i + 1 < b.len() && b[i + 1] == b'r' {
        Some(i + 1)
    } else {
        None
    }
}

/// Length of a string/char literal prefix (`b`/`c` in Rust; `u8`/`u`/`U`/`L` in C/C++)
/// immediately followed by `delim` (`"` or `'`) at byte index `i`.
fn literal_prefix_len(b: &[u8], i: usize, lang: SourceLexLang, delim: u8) -> Option<usize> {
    if i > 0 && is_ident_byte(b[i - 1]) {
        return None;
    }
    match lang {
        SourceLexLang::Rust => {
            let ok = if delim == b'"' {
                matches!(b[i], b'b' | b'c')
            } else {
                b[i] == b'b'
            };
            (ok && i + 1 < b.len() && b[i + 1] == delim).then_some(1)
        }
        SourceLexLang::C | SourceLexLang::Cpp => {
            if b[i] == b'u' && i + 2 < b.len() && b[i + 1] == b'8' && b[i + 2] == delim {
                Some(2)
            } else if matches!(b[i], b'u' | b'U' | b'L') && i + 1 < b.len() && b[i + 1] == delim {
                Some(1)
            } else {
                None
            }
        }
    }
}

/// If `line[quote..]` starts a Rust char/byte literal (never a lifetime like `'a` or
/// loop label `'outer:`), returns the exclusive end byte offset right after the closing `'`.
fn match_rust_char_literal(line: &str, quote: usize) -> Option<usize> {
    let b = line.as_bytes();
    let next = quote + 1;
    if next >= b.len() || b[next] == b'\'' {
        return None;
    }
    if b[next] == b'\\' {
        let esc = next + 1;
        if esc >= b.len() {
            return None;
        }
        // Unicode escape `\u{...}` (allows arbitrary underscores in Rust).
        if b[esc] == b'u' && b.get(esc + 1) == Some(&b'{') {
            let mut j = esc + 2;
            while j < b.len() && (b[j].is_ascii_hexdigit() || b[j] == b'_') {
                j += 1;
            }
            return (b.get(j) == Some(&b'}') && b.get(j + 1) == Some(&b'\'')).then_some(j + 2);
        }
        // Single-char or hex escape (`\'`, `\\`, `\n`, `\0`, `\x7f`).
        let mut j = esc + 1;
        let limit = (esc + 5).min(b.len());
        while j < limit {
            if b[j] == b'\'' {
                return Some(j + 1);
            }
            if b[j] == b'\\' || b[j].is_ascii_whitespace() {
                return None;
            }
            j += 1;
        }
        return None;
    }
    let ch = line[next..].chars().next()?;
    let close = next + ch.len_utf8();
    (b.get(close) == Some(&b'\'')).then_some(close + 1)
}

/// If `b[quote..]` starts a C/C++ char literal (single-char, multi-char like `'RIFF'`/`'//'`,
/// or escaped like `'\''`, `'\x41\x42'`, `'\N{LATIN SMALL LETTER A}'`), returns the exclusive
/// end byte offset right after the closing `'`.
fn match_cpp_char_literal(b: &[u8], quote: usize) -> Option<usize> {
    let mut j = quote + 1;
    if j >= b.len() || b[j] == b'\'' {
        return None;
    }
    while j < b.len() {
        if b[j] == b'\\' {
            if j + 1 >= b.len() {
                return None;
            }
            j += 2;
            continue;
        }
        if b[j] == b'\'' {
            return Some(j + 1);
        }
        j += 1;
    }
    None
}

/// Advance lexer `state` across a single source line (without trailing `\r`/`\n`),
/// optionally populating `mask` (`true` = code, `false` = comment/string/char/numeric literal).
fn scan_source_line(line: &str, lang: SourceLexLang, state: &mut LexState, mut mask: Option<&mut [bool]>) {
    let b = line.as_bytes();
    let n = b.len();
    let mut i = 0;

    while i < n {
        match state {
            LexState::LineComment => {
                set_mask_false(&mut mask, i..n);
                if lang == SourceLexLang::Rust || !has_trailing_backslash(b) {
                    *state = LexState::Code;
                }
                return;
            }
            LexState::BlockComment(depth) => {
                let start = i;
                while i < n {
                    if lang == SourceLexLang::Rust && i + 1 < n && b[i] == b'/' && b[i + 1] == b'*' {
                        *depth += 1;
                        i += 2;
                        continue;
                    }
                    if i + 1 < n && b[i] == b'*' && b[i + 1] == b'/' {
                        i += 2;
                        *depth -= 1;
                        if *depth == 0 {
                            set_mask_false(&mut mask, start..i);
                            *state = LexState::Code;
                            break;
                        }
                        continue;
                    }
                    i += 1;
                }
                if matches!(state, LexState::BlockComment(_)) {
                    set_mask_false(&mut mask, start..n);
                    return;
                }
            }
            LexState::String => {
                let start = i;
                let mut closed = false;
                while i < n {
                    if b[i] == b'\\' {
                        if i + 1 < n {
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    let done = b[i] == b'"';
                    i += 1;
                    if done {
                        closed = true;
                        break;
                    }
                }
                set_mask_false(&mut mask, start..i);
                if closed {
                    *state = LexState::Code;
                } else {
                    if lang != SourceLexLang::Rust && !has_trailing_backslash(b) {
                        *state = LexState::Code;
                    }
                    return;
                }
            }
            LexState::RustRawString(hashes) => {
                let hashes = *hashes;
                let start = i;
                let mut closed = false;
                while i < n {
                    if b[i] == b'"' && i + hashes < n && b[i + 1..i + 1 + hashes].iter().all(|&c| c == b'#') {
                        i += 1 + hashes;
                        closed = true;
                        break;
                    }
                    i += 1;
                }
                set_mask_false(&mut mask, start..i);
                if closed {
                    *state = LexState::Code;
                } else {
                    return;
                }
            }
            LexState::CppRawString(delim) => {
                let start = i;
                let mut closed = false;
                while i < n {
                    if b[i] == b')'
                        && i + 1 + delim.len() < n
                        && &b[i + 1..i + 1 + delim.len()] == delim.as_slice()
                        && b[i + 1 + delim.len()] == b'"'
                    {
                        i += 2 + delim.len();
                        closed = true;
                        break;
                    }
                    i += 1;
                }
                set_mask_false(&mut mask, start..i);
                if closed {
                    *state = LexState::Code;
                } else {
                    return;
                }
            }
            LexState::Code => {
                // Line comment `// ...`
                if i + 1 < n && b[i] == b'/' && b[i + 1] == b'/' {
                    set_mask_false(&mut mask, i..n);
                    if lang != SourceLexLang::Rust && has_trailing_backslash(b) {
                        *state = LexState::LineComment;
                    }
                    return;
                }
                // Block comment `/* ... */`
                if i + 1 < n && b[i] == b'/' && b[i + 1] == b'*' {
                    set_mask_false(&mut mask, i..i + 2);
                    i += 2;
                    *state = LexState::BlockComment(1);
                    continue;
                }
                // C++ raw string literal: `[u8|u|U|L]R"delim(...)delim"`
                if lang == SourceLexLang::Cpp {
                    if let Some(r_off) = cpp_raw_string_r_offset(b, i) {
                        if let Some(open_paren) = find_cpp_raw_string_open(b, r_off + 2) {
                            let delim = b[r_off + 2..open_paren].to_vec();
                            set_mask_false(&mut mask, i..open_paren + 1);
                            i = open_paren + 1;
                            *state = LexState::CppRawString(delim);
                            continue;
                        }
                    }
                }
                // Rust raw string literal: `[b|c]r#*"..."#*`
                if lang == SourceLexLang::Rust {
                    if let Some(r_off) = rust_raw_string_r_offset(b, i) {
                        let mut hashes = 0usize;
                        while r_off + 1 + hashes < n && b[r_off + 1 + hashes] == b'#' {
                            hashes += 1;
                        }
                        let quote = r_off + 1 + hashes;
                        if quote < n && b[quote] == b'"' {
                            set_mask_false(&mut mask, i..quote + 1);
                            i = quote + 1;
                            *state = LexState::RustRawString(hashes);
                            continue;
                        }
                    }
                }
                // Prefixed double-quoted string literal (`b"`, `c"`, `u8"`, `u"`, `U"`, `L"`).
                if let Some(plen) = literal_prefix_len(b, i, lang, b'"') {
                    set_mask_false(&mut mask, i..i + plen + 1);
                    i += plen + 1;
                    *state = LexState::String;
                    continue;
                }
                // Prefixed char literal (`b'`, `u8'`, `u'`, `U'`, `L'`).
                if let Some(plen) = literal_prefix_len(b, i, lang, b'\'') {
                    let end = if lang == SourceLexLang::Rust {
                        match_rust_char_literal(line, i + plen)
                    } else {
                        match_cpp_char_literal(b, i + plen)
                    };
                    if let Some(end) = end {
                        set_mask_false(&mut mask, i..end);
                        i = end;
                        continue;
                    }
                }
                // Plain double-quoted string literal `"..."`
                if b[i] == b'"' {
                    set_mask_false(&mut mask, i..i + 1);
                    i += 1;
                    *state = LexState::String;
                    continue;
                }
                // Numeric literal (including C++14 `'` digit separators like `0xDEAD'BEEF`).
                if b[i].is_ascii_digit() && (i == 0 || !is_ident_byte(b[i - 1])) {
                    let mut j = i + 1;
                    while j < n {
                        if b[j].is_ascii_alphanumeric() || b[j] == b'_' {
                            if matches!(b[j], b'e' | b'E' | b'p' | b'P') && j + 1 < n && matches!(b[j + 1], b'+' | b'-')
                            {
                                j += 2;
                                continue;
                            }
                            j += 1;
                        } else if lang != SourceLexLang::Rust
                            && b[j] == b'\''
                            && j + 1 < n
                            && b[j + 1].is_ascii_alphanumeric()
                        {
                            j += 2;
                        } else {
                            break;
                        }
                    }
                    set_mask_false(&mut mask, i..j);
                    i = j;
                    continue;
                }
                // Single-quoted char literal (without swallowing Rust lifetimes like `'a`).
                if b[i] == b'\'' {
                    let end = if lang == SourceLexLang::Rust {
                        match_rust_char_literal(line, i)
                    } else {
                        match_cpp_char_literal(b, i)
                    };
                    if let Some(end) = end {
                        set_mask_false(&mut mask, i..end);
                        i = end;
                        continue;
                    }
                }
                i += 1;
            }
        }
    }

    // Empty line inside a non-continued C/C++ line comment or string resets to code.
    if n == 0 && lang != SourceLexLang::Rust && matches!(state, LexState::LineComment | LexState::String) {
        *state = LexState::Code;
    }
}

/// Compute `code_byte_mask` for 1-based `target_line` by carrying multi-line comment/string
/// state from the start of the file.
fn code_byte_mask_at_line(lines: &[&str], target_line: usize, lang: SourceLexLang) -> Vec<bool> {
    let mut state = LexState::Code;
    for raw in &lines[..target_line] {
        scan_source_line(raw.trim_end_matches('\r'), lang, &mut state, None);
    }
    let line_text = lines[target_line].trim_end_matches('\r');
    let mut mask = vec![true; line_text.len()];
    scan_source_line(line_text, lang, &mut state, Some(&mut mask));
    mask
}

fn find_symbol_byte_offsets(line_text: &str, symbol: &str, mask: &[bool], lang: SourceLexLang) -> Vec<usize> {
    if symbol.is_empty() {
        return Vec::new();
    }
    let bytes = line_text.as_bytes();
    let check_left = symbol.chars().next().is_some_and(is_ident_char);
    let check_right = symbol.chars().next_back().is_some_and(is_ident_char);

    let mut code_whole = Vec::new();
    let mut whole = Vec::new();
    let mut code_any = Vec::new();
    let mut any = Vec::new();
    let mut start = 0;
    while let Some(rel) = line_text[start..].find(symbol) {
        let idx = start + rel;
        let end = idx + symbol.len();
        let in_code = mask[idx..end].iter().all(|&m| m);
        any.push(idx);
        if in_code {
            code_any.push(idx);
        }
        let left_ok = !check_left || line_text[..idx].chars().next_back().is_none_or(|c| !is_ident_char(c));
        let mut right_ok = !check_right || line_text[end..].chars().next().is_none_or(|c| !is_ident_char(c));
        // Don't match `r` inside a Rust raw identifier like `r#match` as a standalone `r`.
        if right_ok
            && lang == SourceLexLang::Rust
            && symbol == "r"
            && bytes.get(end) == Some(&b'#')
            && line_text[end + 1..].chars().next().is_some_and(is_ident_char)
        {
            right_ok = false;
        }
        if left_ok && right_ok {
            whole.push(idx);
            if in_code {
                code_whole.push(idx);
            }
        }
        // Advance by one char to avoid infinite loop and allow overlapping checks.
        let step = line_text[idx..].chars().next().map_or(1, char::len_utf8);
        start = idx + step;
    }
    if !code_whole.is_empty() {
        code_whole
    } else if !whole.is_empty() {
        whole
    } else if !code_any.is_empty() {
        code_any
    } else {
        any
    }
}

/// Whether a 1-based UTF-16 position is outside comments, strings and literals (`true` when the
/// file cannot be read).
pub fn is_code_position(file: &Path, line: u32, col: u32) -> bool {
    let Some(text) = read_text_lossy(file) else {
        return true;
    };
    let lines: Vec<&str> = text.lines().collect();
    let index = line.saturating_sub(1) as usize;
    let Some(line_text) = lines.get(index) else {
        return true;
    };
    let mask = code_byte_mask_at_line(&lines, index, SourceLexLang::from_path(file));
    let mut units = 1;
    for (byte, c) in line_text.char_indices() {
        if units >= col {
            return mask.get(byte).copied().unwrap_or(true);
        }
        units += c.len_utf16() as u32;
    }
    true
}

/// The identifier at (or ending at) a 1-based UTF-16 position.
pub fn identifier_at(file: &Path, line: u32, col: u32) -> Option<String> {
    let text = read_text_lossy(file)?;
    let line_text = text.lines().nth(line.checked_sub(1)? as usize)?;
    let mut units = 1;
    let at = line_text
        .char_indices()
        .find(|(_, c)| {
            let here = units >= col;
            units += c.len_utf16() as u32;
            here
        })
        .map_or(line_text.len(), |(byte, _)| byte);
    let start = line_text[..at]
        .char_indices()
        .rev()
        .take_while(|(_, c)| is_ident_char(*c))
        .last()
        .map_or(at, |(byte, _)| byte);
    let name: String = line_text[start..].chars().take_while(|c| is_ident_char(*c)).collect();
    (!name.is_empty()).then_some(name)
}

/// 1-based lines where `name` appears as a whole word in a comment or string: a semantic rename
/// leaves those alone, doc examples that call it included.
pub fn mentions_outside_code(file: &Path, name: &str) -> Vec<u32> {
    let Some(text) = read_text_lossy(file).filter(|_| !name.is_empty()) else {
        return Vec::new();
    };
    let lang = SourceLexLang::from_path(file);
    let mut state = LexState::Code;
    let mut found = Vec::new();
    for (number, line) in (1..).zip(text.lines()) {
        let mut mask = vec![true; line.len()];
        scan_source_line(line, lang, &mut state, Some(&mut mask));
        let mentioned = line.match_indices(name).any(|(at, _)| {
            let end = at + name.len();
            !mask[at]
                && !line[..at].chars().next_back().is_some_and(is_ident_char)
                && !line[end..].chars().next().is_some_and(is_ident_char)
        });
        if mentioned {
            found.push(number);
        }
    }
    found
}

/// Resolve a 1-based UTF-16 column for `symbol` on 1-based `line` of `file`.
///
/// Prefers whole-identifier matches in code (outside strings/comments), falling back
/// to whole-identifier matches anywhere (e.g. doc comments) and then substring matches.
/// When `occurrence` is given (1-based), selects that match; otherwise, if `hint_col`
/// is given, picks the match closest to `hint_col`; otherwise selects the first match.
pub fn resolve_symbol_column(
    file: &Path,
    line: u32,
    symbol: &str,
    occurrence: Option<u32>,
    hint_col: Option<u32>,
) -> std::result::Result<u32, String> {
    if line == 0 {
        return Err("invalid 1-based parameter `line`: must be >= 1".into());
    }
    if occurrence == Some(0) {
        return Err("invalid 1-based parameter `occurrence`: must be >= 1".into());
    }
    if symbol.is_empty() {
        return Err("parameter `symbol` cannot be empty".into());
    }
    let text = read_text_lossy(file).ok_or_else(|| format!("cannot read file: {}", file.display()))?;
    let lines: Vec<&str> = text.lines().collect();
    let target_idx = (line - 1) as usize;
    let Some(raw_line) = lines.get(target_idx) else {
        return Err(format!(
            "line {line} is out of range for {} ({} line(s))",
            file.display(),
            lines.len()
        ));
    };
    let lang = SourceLexLang::from_path(file);
    let line_text = raw_line.trim_end_matches('\r');
    let mask = code_byte_mask_at_line(&lines, target_idx, lang);
    let offsets = find_symbol_byte_offsets(line_text, symbol, &mask, lang);
    if offsets.is_empty() {
        let preview = clip_snippet(line_text).unwrap_or_else(|| "<empty line>".into());
        let mut nearby: Vec<u32> = Vec::new();
        for delta in 1..=5u32 {
            for cand in [line.checked_sub(delta), line.checked_add(delta)].into_iter().flatten() {
                if cand >= 1 && !nearby.contains(&cand) {
                    let cand_idx = (cand - 1) as usize;
                    if let Some(cand_line) = lines.get(cand_idx) {
                        let cand_text = cand_line.trim_end_matches('\r');
                        let cand_mask = code_byte_mask_at_line(&lines, cand_idx, lang);
                        if !find_symbol_byte_offsets(cand_text, symbol, &cand_mask, lang).is_empty() {
                            nearby.push(cand);
                        }
                    }
                }
            }
        }
        let hint = if nearby.is_empty() {
            String::new()
        } else {
            let list = nearby.iter().take(3).map(u32::to_string).collect::<Vec<_>>().join(", ");
            format!("; found on nearby line(s): {list}")
        };
        return Err(format!(
            "symbol `{symbol}` not found on {}:{line} (`{preview}`){hint}",
            file.display()
        ));
    }
    let cols: Vec<u32> = offsets
        .iter()
        .map(|&b| line_text[..b].encode_utf16().count() as u32 + 1)
        .collect();
    if let Some(occ) = occurrence {
        let idx = (occ - 1) as usize;
        cols.get(idx).copied().ok_or_else(|| {
            format!(
                "occurrence {occ} of `{symbol}` out of range on {}:{line} (found {} match(es))",
                file.display(),
                cols.len()
            )
        })
    } else if let Some(hint) = hint_col {
        // Pick closest column, breaking ties in favor of the earlier column.
        let mut best = cols[0];
        let mut best_dist = best.abs_diff(hint);
        for &c in &cols[1..] {
            let d = c.abs_diff(hint);
            if d < best_dist {
                best = c;
                best_dist = d;
            }
        }
        Ok(best)
    } else {
        Ok(cols[0])
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SymbolItem {
    pub name: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<PathBuf>,
    /// 1-based line.
    pub line: u32,
    /// 1-based column.
    pub col: u32,
}

/// Convert LSP `SymbolKind` integer into a readable name.
pub fn symbol_kind_name(kind: u64) -> &'static str {
    match kind {
        1 => "file",
        2 => "module",
        3 => "namespace",
        4 => "package",
        5 => "class",
        6 => "method",
        7 => "property",
        8 => "field",
        9 => "constructor",
        10 => "enum",
        11 => "interface",
        12 => "function",
        13 => "variable",
        14 => "constant",
        15 => "string",
        16 => "number",
        17 => "boolean",
        18 => "array",
        19 => "object",
        20 => "key",
        21 => "null",
        22 => "enum_member",
        23 => "struct",
        24 => "event",
        25 => "operator",
        26 => "type_parameter",
        _ => "symbol",
    }
}

pub fn severity_name(severity: Option<u64>) -> String {
    match severity {
        Some(1) => "error".into(),
        Some(2) => "warning".into(),
        Some(3) => "info".into(),
        Some(4) => "hint".into(),
        _ => "info".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_detection_covers_rust_and_cpp() {
        assert_eq!(LanguageKind::from_path(Path::new("main.rs")), Some(LanguageKind::Rust));
        assert_eq!(LanguageKind::from_path(Path::new("foo.c")), Some(LanguageKind::Cpp));
        assert_eq!(LanguageKind::from_path(Path::new("foo.HPP")), Some(LanguageKind::Cpp));
        assert_eq!(LanguageKind::from_path(Path::new("notes.md")), None);
        assert_eq!(LanguageKind::Cpp.lsp_language_id(Path::new("a.c")), "c");
        assert_eq!(LanguageKind::Cpp.lsp_language_id(Path::new("a.cpp")), "cpp");
    }

    #[test]
    fn workspace_root_prefers_cargo_workspace() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[workspace]\nmembers = [\"a\"]\n").unwrap();
        let member = dir.path().join("a").join("src");
        std::fs::create_dir_all(&member).unwrap();
        std::fs::write(dir.path().join("a").join("Cargo.toml"), "[package]\nname = \"a\"\n").unwrap();
        let file = member.join("lib.rs");
        std::fs::write(&file, "pub fn hi() {}\n").unwrap();
        assert_eq!(discover_workspace_root(&file, None), dir.path());
    }

    #[test]
    fn workspace_root_climbs_nested_cmake_projects() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("proj");
        let lib = root.join("libs").join("core");
        std::fs::create_dir_all(lib.join("src")).unwrap();
        std::fs::write(root.join("CMakeLists.txt"), "add_subdirectory(libs)\n").unwrap();
        std::fs::write(root.join("libs").join("CMakeLists.txt"), "add_subdirectory(core)\n").unwrap();
        std::fs::write(lib.join("CMakeLists.txt"), "add_library(core src/a.c)\n").unwrap();
        let file = lib.join("src").join("a.c");
        std::fs::write(&file, "int a;\n").unwrap();
        assert_eq!(discover_workspace_root(&file, None), root);

        // A gap in the chain stops the climb.
        std::fs::remove_file(root.join("libs").join("CMakeLists.txt")).unwrap();
        assert_eq!(discover_workspace_root(&file, None), lib);
    }

    #[test]
    fn workspace_root_ignores_commented_workspace_and_respects_local_cmake() {
        // Commented `# [workspace]` in parent Cargo.toml must not hijack child crate.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "# [workspace]\n[package]\nname = \"outer\"\n",
        )
        .unwrap();
        let inner = dir.path().join("inner");
        std::fs::create_dir_all(inner.join("src")).unwrap();
        std::fs::write(inner.join("Cargo.toml"), "[package]\nname = \"inner\"\n").unwrap();
        let rs = inner.join("src").join("lib.rs");
        std::fs::write(&rs, "pub fn x() {}\n").unwrap();
        assert_eq!(discover_workspace_root(&rs, None), inner);

        // Standalone nested workspace (`[workspace]` in inner) stops at inner.
        std::fs::write(dir.path().join("Cargo.toml"), "[workspace]\nmembers = []\n").unwrap();
        std::fs::write(inner.join("Cargo.toml"), "[workspace]\n[package]\nname = \"inner\"\n").unwrap();
        assert_eq!(discover_workspace_root(&rs, None), inner);

        // Unrelated parent compile_commands.json must not shadow subproject CMakeLists.txt.
        std::fs::write(dir.path().join("compile_commands.json"), "[]").unwrap();
        let sub_cpp = dir.path().join("sub_cpp");
        std::fs::create_dir_all(sub_cpp.join("src")).unwrap();
        std::fs::write(sub_cpp.join("CMakeLists.txt"), "project(sub)\n").unwrap();
        let cpp = sub_cpp.join("src").join("main.cpp");
        std::fs::write(&cpp, "int main() {}\n").unwrap();
        assert_eq!(discover_workspace_root(&cpp, None), sub_cpp);
    }

    #[test]
    fn cpp_root_found_by_makefile_or_build_folder_compile_db() {
        let dir = tempfile::tempdir().unwrap();
        let fallback = dir.path().to_path_buf();
        // Makefile project with its compile database in `build-san/` (no CMake, no .git).
        let make_proj = dir.path().join("make_proj");
        std::fs::create_dir_all(make_proj.join("src")).unwrap();
        std::fs::create_dir_all(make_proj.join("build-san")).unwrap();
        std::fs::write(make_proj.join("build-san").join("compile_commands.json"), "[]").unwrap();
        let c = make_proj.join("src").join("a.c");
        std::fs::write(&c, "int main(void) { return 0; }\n").unwrap();
        assert_eq!(discover_workspace_root(&c, Some(&fallback)), make_proj);

        // Recursive make: the topmost consecutive Makefile wins.
        let rec = dir.path().join("rec");
        std::fs::create_dir_all(rec.join("lib")).unwrap();
        std::fs::write(rec.join("Makefile"), "all:\n").unwrap();
        std::fs::write(rec.join("lib").join("Makefile"), "all:\n").unwrap();
        let lib_c = rec.join("lib").join("x.c");
        std::fs::write(&lib_c, "int x;\n").unwrap();
        assert_eq!(discover_workspace_root(&lib_c, Some(&fallback)), rec);
    }

    #[test]
    fn resolve_symbol_column_handles_boundaries_occurrences_hint_and_utf16() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sample.rs");
        std::fs::write(
            &file,
            "let foo_bar = foo(1) + foo(2);\r\n// 😀 emoji\r\nlet x = \"😀\"; let target = 42;\r\n",
        )
        .unwrap();

        // Prefers whole identifier `foo` over prefix of `foo_bar`.
        assert_eq!(resolve_symbol_column(&file, 1, "foo", None, None).unwrap(), 15);
        assert_eq!(resolve_symbol_column(&file, 1, "foo", Some(2), None).unwrap(), 24);
        // Hint column chooses closest occurrence.
        assert_eq!(resolve_symbol_column(&file, 1, "foo", None, Some(26)).unwrap(), 24);
        // Astral emoji occupies 2 UTF-16 code units before `target`.
        // `let x = "` (9) + `😀` (2 UTF-16) + `"; let ` (7) = 18 => 1-based col 19.
        assert_eq!(resolve_symbol_column(&file, 3, "target", None, None).unwrap(), 19);

        // Missing symbol and out-of-range line produce helpful errors (plus nearby-line hint).
        let err = resolve_symbol_column(&file, 1, "missing", None, None).unwrap_err();
        assert!(err.contains("not found") && err.contains("foo_bar"), "{err}");
        let near = resolve_symbol_column(&file, 1, "target", None, None).unwrap_err();
        assert!(near.contains("nearby line(s): 3"), "{near}");
        let oob = resolve_symbol_column(&file, 99, "foo", None, None).unwrap_err();
        assert!(oob.contains("out of range"), "{oob}");
    }

    #[test]
    fn resolve_symbol_column_prefers_code_over_strings_and_comments() {
        let dir = tempfile::tempdir().unwrap();
        let cpp = dir.path().join("code_pref.cpp");
        std::fs::write(
            &cpp,
            concat!(
                "printf(\"mathx_add(2, 3) = %d\\n\", mathx_add(2, 3));\r\n",
                "/* helper */ helper();\r\n",
                "const char* raw = R\"tag(bar)tag\"; bar();\r\n",
                "char c = 'x'; int x = 1;\r\n",
                "/*\r\n",
                " * note: foo \"unclosed */ foo();\r\n",
                "if (c == u8'\"') { foo(\"foo\"); }\r\n",
                "printf(cr\"\\\"foo\\\" bar\", foo);\r\n",
                "const char* s = u8\"hi\"; u8 x2 = 1;\r\n",
                "uint32_t tag = 'RIFF'; int RIFF = 42;\r\n",
                "/* foo */ uint32_t sl = '//'; foo();\r\n",
                "if (tag == 'a\"') { foo(\"foo\"); }\r\n",
                "uint32_t hx = 0xDEAD'BEEF; use(BEEF);\r\n",
                "char32_t ch = U'\\N{LATIN SMALL LETTER A}'; int A = 1;\r\n",
                "const char* m = \"hello \\\r\n",
                "foo\"; foo();\r\n",
                "const char* rm = R\"(\r\n",
                "foo)\"; foo();\r\n",
            ),
        )
        .unwrap();

        assert_eq!(resolve_symbol_column(&cpp, 1, "mathx_add", None, None).unwrap(), 34);
        assert_eq!(resolve_symbol_column(&cpp, 2, "helper", None, None).unwrap(), 14);
        assert_eq!(resolve_symbol_column(&cpp, 3, "bar", None, None).unwrap(), 35);
        assert_eq!(resolve_symbol_column(&cpp, 4, "x", None, None).unwrap(), 19);
        // Line 6: multi-line block comment with unclosed `"` before `*/`.
        assert_eq!(resolve_symbol_column(&cpp, 6, "foo", None, None).unwrap(), 27);
        // Line 7: C++17 `u8'"'` char literal must not invert quotes.
        assert_eq!(resolve_symbol_column(&cpp, 7, "foo", None, None).unwrap(), 19);
        // Line 8: C/C++ macro `cr"\"foo\""` must not trigger Rust raw string rules.
        assert_eq!(resolve_symbol_column(&cpp, 8, "foo", None, None).unwrap(), 25);
        // Line 9: `u8"` string prefix must not match symbol `u8`.
        assert_eq!(resolve_symbol_column(&cpp, 9, "u8", None, None).unwrap(), 25);
        // Line 10-12: C/C++ multi-char literals (`'RIFF'`, `'//'`, `'a"'`).
        assert_eq!(resolve_symbol_column(&cpp, 10, "RIFF", None, None).unwrap(), 28);
        assert_eq!(resolve_symbol_column(&cpp, 11, "foo", None, None).unwrap(), 31);
        assert_eq!(resolve_symbol_column(&cpp, 12, "foo", None, None).unwrap(), 20);
        // Line 13: C++14 hex digit separator `0xDEAD'BEEF`.
        assert_eq!(resolve_symbol_column(&cpp, 13, "BEEF", None, None).unwrap(), 32);
        // Line 14: C++23 named universal char escape > 16 bytes.
        assert_eq!(resolve_symbol_column(&cpp, 14, "A", None, None).unwrap(), 48);
        // Line 16: C/C++ backslash-continued string closing on line 16.
        assert_eq!(resolve_symbol_column(&cpp, 16, "foo", None, None).unwrap(), 7);
        // Line 18: C++ multi-line raw string closing on line 18.
        assert_eq!(resolve_symbol_column(&cpp, 18, "foo", None, None).unwrap(), 8);

        let c_file = dir.path().join("macro.c");
        std::fs::write(&c_file, "/* bar */ foo(R\"world\",bar(1));\n").unwrap();
        assert_eq!(resolve_symbol_column(&c_file, 1, "bar", None, None).unwrap(), 24);

        let rs = dir.path().join("code_pref.rs");
        std::fs::write(
            &rs,
            concat!(
                "let s = r#\"foo\"#; foo();\r\n",
                "fn f<'a>(val: &'a str) { let _ = val; }\r\n",
                "/// See [`Widget`] for details.\r\n",
                "/* outer /* inner */ foo */ foo();\r\n",
                "let s = \"line 1\r\n",
                "foo\"; foo();\r\n",
                "let r = r#\"\r\n",
                "foo\"#; foo();\r\n",
                "let bytes = b\"hello\"; use_bytes(b);\r\n",
                "let r#match = 1; use_r(r);\r\n",
                "let u = '\\u{0000_0000_0041}'; let A = 1;\r\n",
                "let café_x = 1; let café = 2;\r\n",
            ),
        )
        .unwrap();

        assert_eq!(resolve_symbol_column(&rs, 1, "foo", None, None).unwrap(), 19);
        assert_eq!(resolve_symbol_column(&rs, 2, "val", None, None).unwrap(), 10);
        assert_eq!(resolve_symbol_column(&rs, 2, "val", Some(2), None).unwrap(), 34);
        assert_eq!(resolve_symbol_column(&rs, 3, "Widget", None, None).unwrap(), 11);
        // Line 4: Rust nested block comments.
        assert_eq!(resolve_symbol_column(&rs, 4, "foo", None, None).unwrap(), 29);
        // Line 6 & 8: Rust multi-line regular and raw strings.
        assert_eq!(resolve_symbol_column(&rs, 6, "foo", None, None).unwrap(), 7);
        assert_eq!(resolve_symbol_column(&rs, 8, "foo", None, None).unwrap(), 8);
        // Line 9-11: byte string prefix `b"`, raw ident `r#match`, long `\u{...}` char literal.
        assert_eq!(resolve_symbol_column(&rs, 9, "b", None, None).unwrap(), 33);
        assert_eq!(resolve_symbol_column(&rs, 10, "r", None, None).unwrap(), 24);
        assert_eq!(resolve_symbol_column(&rs, 11, "A", None, None).unwrap(), 35);
        // Line 12: Unicode identifier boundary (`café` must not match `café_x`).
        assert_eq!(resolve_symbol_column(&rs, 12, "café", None, None).unwrap(), 21);
        // `occurrence: Some(0)` is rejected cleanly instead of mapping to 1.
        assert!(resolve_symbol_column(&rs, 1, "foo", Some(0), None).is_err());
    }

    #[test]
    fn mentions_a_rename_leaves_behind_are_found() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.rs");
        let text = "/// let é = m::add(1);\npub fn add() {}\n/* address\n add */ fn f() { add(); }\nconst S: &str = \"add\";\n";
        std::fs::write(&file, text).unwrap();
        assert_eq!(mentions_outside_code(&file, "add"), [1, 4, 5]);
        assert_eq!(identifier_at(&file, 2, 8).as_deref(), Some("add"));
        assert_eq!(identifier_at(&file, 2, 11).as_deref(), Some("add"));
        assert_eq!(identifier_at(&file, 1, 16).as_deref(), Some("add"));
        assert_eq!(identifier_at(&file, 2, 13), None);
    }

    #[test]
    fn code_positions_exclude_comments_and_strings() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.rs");
        std::fs::write(&file, "/// Adds é points.\nfn add() { log(\"add\"); }\n").unwrap();
        assert!(!is_code_position(&file, 1, 5));
        assert!(is_code_position(&file, 2, 4));
        assert!(!is_code_position(&file, 2, 17));
        assert!(is_code_position(&file, 99, 1));
    }

    #[test]
    fn attach_location_snippets_populates_and_clips_lines() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.rs");
        let long = format!("    let v = \"{}\";\r\n", "x".repeat(200));
        std::fs::write(&file, format!("fn main() {{\r\n{long}}}\r\n")).unwrap();

        let mut locs = vec![
            LocationItem {
                file: file.clone(),
                line: 1,
                col: 4,
                end_line: 1,
                end_col: 8,
                snippet: None,
            },
            LocationItem {
                file: file.clone(),
                line: 2,
                col: 5,
                end_line: 2,
                end_col: 6,
                snippet: None,
            },
        ];
        attach_location_snippets(&mut locs);
        assert_eq!(locs[0].snippet.as_deref(), Some("fn main() {"));
        let s = locs[1].snippet.as_deref().unwrap();
        assert!(s.ends_with('…') && s.chars().count() == MAX_SNIPPET_CHARS, "{s}");
    }
}
