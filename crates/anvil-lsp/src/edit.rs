//! Applying LSP `WorkspaceEdit`s to files on disk.
//!
//! LSP positions count UTF-16 code units from 0; everything returned to agents is
//! 1-based (see [`EditItem`]).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Serialize;
use serde_json::Value;

use crate::error::{LspError, Result};
use crate::uri::uri_to_path;

/// One text edit in LSP coordinates (0-based line, UTF-16 character).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawEdit {
    pub start_line: u32,
    pub start_char: u32,
    pub end_line: u32,
    pub end_char: u32,
    pub new_text: String,
}

/// An edit as shown to agents (1-based, `end_col` exclusive).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EditItem {
    pub file: PathBuf,
    pub line: u32,
    pub col: u32,
    pub end_line: u32,
    pub end_col: u32,
    pub new_text: String,
    /// The line before the edit (previews only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
}

/// Per-file result of applying (or planning) a workspace edit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileChange {
    pub file: PathBuf,
    /// `edit`, `create`, `rename` or `delete`.
    pub kind: String,
    pub edits: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_file: Option<PathBuf>,
}

/// A planned workspace change, in application order.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    Edit {
        file: PathBuf,
        edits: Vec<RawEdit>,
    },
    Create {
        file: PathBuf,
        overwrite: bool,
    },
    Rename {
        from: PathBuf,
        to: PathBuf,
        overwrite: bool,
    },
    Delete {
        file: PathBuf,
        /// Delete a non-empty directory too (LSP `DeleteFileOptions.recursive`).
        recursive: bool,
    },
}

fn pos(v: &Value, key: &str) -> Option<(u32, u32)> {
    let p = v.get(key)?;
    Some((p.get("line")?.as_u64()? as u32, p.get("character")?.as_u64()? as u32))
}

fn parse_text_edit(v: &Value) -> Option<RawEdit> {
    let range = v.get("range")?;
    let (start_line, start_char) = pos(range, "start")?;
    let (end_line, end_char) = pos(range, "end")?;
    Some(RawEdit {
        start_line,
        start_char,
        end_line,
        end_char,
        new_text: v.get("newText")?.as_str()?.to_string(),
    })
}

fn uri_path(v: Option<&Value>) -> Result<PathBuf> {
    let uri = v
        .and_then(Value::as_str)
        .ok_or_else(|| LspError::InvalidPath("workspace edit without uri".into()))?;
    uri_to_path(uri).ok_or_else(|| LspError::InvalidPath(format!("unsupported uri in workspace edit: {uri}")))
}

fn edits_of(arr: Option<&Value>) -> Vec<RawEdit> {
    arr.and_then(Value::as_array)
        .map(|a| a.iter().filter_map(parse_text_edit).collect())
        .unwrap_or_default()
}

/// Flatten a `WorkspaceEdit` (`documentChanges` or `changes`) into ordered changes.
pub fn plan_workspace_edit(edit: &Value) -> Result<Vec<Change>> {
    let mut out = Vec::new();
    if let Some(doc_changes) = edit.get("documentChanges").and_then(Value::as_array) {
        for dc in doc_changes {
            let overwrite = dc
                .pointer("/options/overwrite")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            match dc.get("kind").and_then(Value::as_str) {
                Some("create") => out.push(Change::Create {
                    file: uri_path(dc.get("uri"))?,
                    overwrite,
                }),
                Some("rename") => out.push(Change::Rename {
                    from: uri_path(dc.get("oldUri"))?,
                    to: uri_path(dc.get("newUri"))?,
                    overwrite,
                }),
                Some("delete") => out.push(Change::Delete {
                    file: uri_path(dc.get("uri"))?,
                    recursive: dc
                        .pointer("/options/recursive")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                }),
                _ => out.push(Change::Edit {
                    file: uri_path(dc.pointer("/textDocument/uri"))?,
                    edits: edits_of(dc.get("edits")),
                }),
            }
        }
        return Ok(out);
    }
    if let Some(changes) = edit.get("changes").and_then(Value::as_object) {
        // Deterministic order for agents and tests.
        let sorted: BTreeMap<&String, &Value> = changes.iter().collect();
        for (uri, edits) in sorted {
            out.push(Change::Edit {
                file: uri_path(Some(&Value::String(uri.clone())))?,
                edits: edits_of(Some(edits)),
            });
        }
    }
    Ok(out)
}

/// Byte offset of LSP position `(line, utf16_char)` in `text` (clamped to the line end).
fn byte_offset(text: &str, line_starts: &[usize], line: u32, character: u32) -> usize {
    let Some(&start) = line_starts.get(line as usize) else {
        return text.len();
    };
    // Past-the-end characters clamp to the line length, which excludes the `\r` of CRLF.
    let mut line_end = text[start..].find('\n').map_or(text.len(), |i| start + i);
    if line_end > start && text.as_bytes()[line_end - 1] == b'\r' {
        line_end -= 1;
    }
    let mut units = 0u32;
    for (i, ch) in text[start..line_end].char_indices() {
        if units >= character {
            return start + i;
        }
        units += ch.len_utf16() as u32;
    }
    line_end
}

fn line_starts(text: &str) -> Vec<usize> {
    std::iter::once(0)
        .chain(text.match_indices('\n').map(|(i, _)| i + 1))
        .collect()
}

/// Apply LSP text edits to `text` (edits must not overlap).
///
/// Documents are synced without their UTF-8 BOM (as editors do), so positions are
/// relative to the text after it; a BOM present on disk is kept.
pub fn apply_text_edits(text: &str, edits: &[RawEdit]) -> Result<String> {
    if let Some(rest) = text.strip_prefix('\u{feff}') {
        return Ok(format!("\u{feff}{}", apply_text_edits(rest, edits)?));
    }
    let starts = line_starts(text);
    let mut spans: Vec<(usize, usize, &str)> = edits
        .iter()
        .map(|e| {
            let a = byte_offset(text, &starts, e.start_line, e.start_char);
            let b = byte_offset(text, &starts, e.end_line, e.end_char);
            (a.min(b), a.max(b), e.new_text.as_str())
        })
        .collect();
    // Order zero-length insertions before non-empty replacements at the same start
    // position, while keeping the server's order among equal-span insertions.
    spans.sort_by_key(|s| (s.0, s.1));
    for w in spans.windows(2) {
        if w[0].1 > w[1].0 {
            return Err(LspError::Edit("overlapping text edits in workspace edit".into()));
        }
    }
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    for (a, b, new_text) in spans {
        out.push_str(&text[cursor..a]);
        out.push_str(new_text);
        cursor = b;
    }
    out.push_str(&text[cursor..]);
    Ok(out)
}

/// 1-based, agent-facing view of a planned change's edits.
pub fn edit_items(changes: &[Change]) -> Vec<EditItem> {
    let mut items = Vec::new();
    for c in changes {
        if let Change::Edit { file, edits } = c {
            for e in edits {
                items.push(EditItem {
                    file: file.clone(),
                    line: e.start_line.saturating_add(1),
                    col: e.start_char.saturating_add(1),
                    end_line: e.end_line.saturating_add(1),
                    end_col: e.end_char.saturating_add(1),
                    new_text: e.new_text.clone(),
                    snippet: None,
                });
            }
        }
    }
    items
}

/// Per-file summary of planned changes (also the result of [`apply_changes`]).
pub fn describe_changes(changes: &[Change]) -> Vec<FileChange> {
    changes
        .iter()
        .map(|c| match c {
            Change::Edit { file, edits } => FileChange {
                file: file.clone(),
                kind: "edit".into(),
                edits: edits.len(),
                new_file: None,
            },
            Change::Create { file, .. } => FileChange {
                file: file.clone(),
                kind: "create".into(),
                edits: 0,
                new_file: None,
            },
            Change::Rename { from, to, .. } => FileChange {
                file: from.clone(),
                kind: "rename".into(),
                edits: 0,
                new_file: Some(to.clone()),
            },
            Change::Delete { file, .. } => FileChange {
                file: file.clone(),
                kind: "delete".into(),
                edits: 0,
                new_file: None,
            },
        })
        .collect()
}

fn is_link(path: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// A real (not linked) directory with at least one entry.
fn is_non_empty_dir(path: &Path) -> bool {
    !is_link(path) && std::fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_some())
}

/// Where a workspace edit may write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditPolicy {
    /// Every file the edit creates, changes, renames or deletes must be inside one of
    /// these directories (see [`project_roots`]). Empty: nothing is allowed.
    pub roots: Vec<PathBuf>,
    /// Allow deleting non-empty directories when the edit asks for it (`recursive`).
    /// Off for edits the server pushes on its own (`workspace/applyEdit`).
    pub allow_recursive_delete: bool,
}

impl EditPolicy {
    /// Edits the agent asked for (rename, a picked code action).
    pub fn requested(roots: Vec<PathBuf>) -> Self {
        Self {
            roots,
            allow_recursive_delete: true,
        }
    }

    /// Edits a language server pushes by itself (`workspace/applyEdit`).
    pub fn server_initiated(roots: Vec<PathBuf>) -> Self {
        Self {
            roots,
            allow_recursive_delete: false,
        }
    }

    fn allows(&self, path: &Path) -> bool {
        let Some(p) = comparable(path) else {
            return false;
        };
        self.roots.iter().any(|r| {
            comparable(r)
                .filter(|r| !r.is_empty())
                .is_some_and(|r| p.starts_with(&format!("{r}\\")))
        })
    }

    fn check_path(&self, path: &Path) -> Result<()> {
        if self.allows(path) {
            return Ok(());
        }
        let roots: Vec<String> = self.roots.iter().map(|r| r.display().to_string()).collect();
        Err(LspError::Edit(format!(
            "refusing to modify {}: outside the workspace ({}); nothing was changed",
            path.display(),
            if roots.is_empty() {
                "no workspace root".to_string()
            } else {
                roots.join(", ")
            }
        )))
    }
}

/// The directories edits for a language server rooted at `root` may touch: `root` and
/// the enclosing Git work tree (headers next to a CMake subproject, other crates).
pub fn project_roots(root: &Path) -> Vec<PathBuf> {
    let mut roots = vec![root.to_path_buf()];
    if let Some(repo) = root.ancestors().find(|a| a.join(".git").exists()) {
        if repo != root {
            roots.push(repo.to_path_buf());
        }
    }
    roots
}

/// Case-insensitive, separator-normalized absolute form of `path` with links in its
/// existing part resolved (so `..`, junctions, dangling symlinks, and `/` cannot sneak
/// out of a root). Returns `None` (fail closed) if the path cannot be safely resolved.
fn comparable(path: &Path) -> Option<String> {
    let abs = std::path::absolute(path).ok()?;
    let mut existing = abs.as_path();
    let mut rest: Vec<&std::ffi::OsStr> = Vec::new();
    loop {
        match std::fs::symlink_metadata(existing) {
            Ok(_) => {
                // `canonicalize` resolves symlinks/junctions and fails on dangling links
                // (whose target cannot be proven to stay inside the workspace).
                let resolved = std::fs::canonicalize(existing).ok()?;
                return finish_comparable(resolved, &rest);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => match (existing.file_name(), existing.parent()) {
                (Some(name), Some(parent)) => {
                    rest.push(name);
                    existing = parent;
                }
                _ => return None,
            },
            Err(_) => return None,
        }
    }
}

fn finish_comparable(mut resolved: PathBuf, rest: &[&std::ffi::OsStr]) -> Option<String> {
    for name in rest.iter().rev() {
        if *name == ".." || name.to_string_lossy().contains(['/', '\\', ':', '\0']) {
            return None;
        }
        resolved.push(name);
    }
    let text = resolved.display().to_string().replace('/', "\\");
    let text = if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else {
        text.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(text)
    };
    Some(text.trim_end_matches('\\').to_lowercase())
}

#[derive(Clone)]
enum SimState {
    File(String),
    Other,
    Absent,
}

fn sim_exists(sim: &HashMap<String, SimState>, key: Option<&str>, path: &Path) -> bool {
    match key.and_then(|k| sim.get(k)) {
        Some(SimState::Absent) => false,
        Some(SimState::File(_) | SimState::Other) => true,
        None => std::fs::symlink_metadata(path).is_ok(),
    }
}

enum UndoStep {
    RestoreFile { path: PathBuf, original: Vec<u8> },
    RemoveCreated { path: PathBuf },
    RenameBack { current: PathBuf, original: PathBuf },
    RestoreTrashed { trash: PathBuf, original: PathBuf },
}

fn unique_trash_path(target: &Path) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let parent = target.parent().unwrap_or(Path::new("."));
    parent.join(format!(".anvil-edit-undo-{pid}-{n}"))
}

fn remove_trashed(path: &Path) {
    let link = is_link(path);
    if path.is_dir() && !link {
        let _ = std::fs::remove_dir_all(path);
    } else if link {
        let _ = std::fs::remove_file(path).or_else(|_| std::fs::remove_dir(path));
    } else {
        let _ = std::fs::remove_file(path);
    }
}

/// Apply planned changes to disk, in order. Paths outside `policy.roots`, text edits,
/// renames and directory deletions are simulated and validated before anything is written,
/// and every write/create/rename/delete is journaled so any mid-apply error rolls back cleanly.
pub fn apply_changes(changes: &[Change], policy: &EditPolicy) -> Result<Vec<FileChange>> {
    for c in changes {
        match c {
            Change::Edit { file, .. } | Change::Create { file, .. } | Change::Delete { file, .. } => {
                policy.check_path(file)?
            }
            Change::Rename { from, to, .. } => {
                policy.check_path(from)?;
                policy.check_path(to)?;
            }
        }
    }
    let mut sim: HashMap<String, SimState> = HashMap::new();
    for c in changes {
        match c {
            Change::Edit { file, edits } => {
                let key = comparable(file);
                let text = match key.as_deref().and_then(|k| sim.get(k)) {
                    Some(SimState::File(t)) => t.clone(),
                    Some(SimState::Absent) => {
                        return Err(LspError::Edit(format!(
                            "cannot read {} (removed by an earlier change); nothing was changed",
                            file.display()
                        )));
                    }
                    Some(SimState::Other) => {
                        return Err(LspError::Edit(format!(
                            "{} is not a UTF-8 text file; nothing was changed",
                            file.display()
                        )));
                    }
                    None => read_edit_target(file)?.ok_or_else(|| {
                        LspError::Edit(format!(
                            "cannot read {} (file does not exist); nothing was changed",
                            file.display()
                        ))
                    })?,
                };
                let updated = apply_text_edits(&text, edits)?;
                if let Some(k) = key {
                    sim.insert(k, SimState::File(updated));
                }
            }
            Change::Create { file, overwrite } => {
                let key = comparable(file);
                let present = sim_exists(&sim, key.as_deref(), file);
                if !present || *overwrite {
                    if let Some(k) = key {
                        sim.insert(k, SimState::File(String::new()));
                    }
                }
            }
            Change::Rename { from, to, overwrite } => {
                let from_key = comparable(from);
                let to_key = comparable(to);
                if !sim_exists(&sim, from_key.as_deref(), from) {
                    return Err(LspError::Edit(format!(
                        "rename source does not exist: {}",
                        from.display()
                    )));
                }
                let same_file = from_key.is_some() && from_key == to_key;
                if !same_file && sim_exists(&sim, to_key.as_deref(), to) && !overwrite {
                    return Err(LspError::Edit(format!("rename target exists: {}", to.display())));
                }
                if !same_file {
                    let moved_state = match from_key.as_deref().and_then(|k| sim.get(k)) {
                        Some(st) => st.clone(),
                        None => {
                            if from.is_file() {
                                match std::fs::read(from).ok().and_then(|b| String::from_utf8(b).ok()) {
                                    Some(text) => SimState::File(text),
                                    None => SimState::Other,
                                }
                            } else {
                                SimState::Other
                            }
                        }
                    };
                    if let Some(k) = from_key {
                        sim.insert(k, SimState::Absent);
                    }
                    if let Some(k) = to_key {
                        sim.insert(k, moved_state);
                    }
                }
            }
            Change::Delete { file, recursive: false } if is_non_empty_dir(file) => {
                return Err(LspError::Edit(format!(
                    "refusing to delete non-empty directory {} (the edit did not ask for a recursive delete)",
                    file.display()
                )));
            }
            Change::Delete { file, recursive: true } if !policy.allow_recursive_delete && is_non_empty_dir(file) => {
                return Err(LspError::Edit(format!(
                    "refusing a server-initiated recursive delete of {}",
                    file.display()
                )));
            }
            Change::Delete { file, .. } => {
                if let Some(k) = comparable(file) {
                    sim.insert(k, SimState::Absent);
                }
            }
        }
    }
    let mut undo: Vec<UndoStep> = Vec::new();
    let mut trashed: Vec<PathBuf> = Vec::new();
    let result = write_changes(changes, &mut undo, &mut trashed);
    if result.is_err() {
        for step in undo.into_iter().rev() {
            match step {
                UndoStep::RestoreFile { path, original } => {
                    let _ = write_file_atomic(&path, &original);
                }
                UndoStep::RemoveCreated { path } => {
                    let _ = std::fs::remove_file(&path);
                }
                UndoStep::RenameBack { current, original } => {
                    let _ = std::fs::rename(&current, &original);
                }
                UndoStep::RestoreTrashed { trash, original } => {
                    let _ = std::fs::rename(&trash, &original);
                }
            }
        }
    } else {
        for trash in trashed {
            remove_trashed(&trash);
        }
    }
    result?;
    Ok(describe_changes(changes))
}

/// Text of a file an edit changes: `None` if it does not exist (yet), an error if it
/// cannot be read or is not UTF-8.
fn read_edit_target(file: &Path) -> Result<Option<String>> {
    match std::fs::read(file) {
        Ok(bytes) => String::from_utf8(bytes).map(Some).map_err(|_| {
            LspError::Edit(format!(
                "{} is not valid UTF-8 text; nothing was changed",
                file.display()
            ))
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(LspError::Edit(format!(
            "cannot read {} ({e}); nothing was changed",
            file.display()
        ))),
    }
}

/// Replace `file` with `contents` through a temp file in the same directory.
fn write_file_atomic(file: &Path, contents: &[u8]) -> std::io::Result<()> {
    let dir = file.parent().unwrap_or(Path::new("."));
    let mut tmp = tempfile::Builder::new().prefix(".anvil-edit-").tempfile_in(dir)?;
    std::io::Write::write_all(&mut tmp, contents)?;
    tmp.persist(file).map_err(|e| e.error)?;
    Ok(())
}

fn io_edit(action: &str, path: &Path, e: std::io::Error) -> LspError {
    LspError::Edit(format!("cannot {action} {}: {e}", path.display()))
}

fn write_changes(changes: &[Change], undo: &mut Vec<UndoStep>, trashed: &mut Vec<PathBuf>) -> Result<()> {
    for c in changes {
        match c {
            Change::Edit { file, edits } => {
                let original = std::fs::read(file).map_err(|e| io_edit("read", file, e))?;
                let text = String::from_utf8(original.clone())
                    .map_err(|_| LspError::Edit(format!("{} is not valid UTF-8 text", file.display())))?;
                let new = apply_text_edits(&text, edits)?;
                write_file_atomic(file, new.as_bytes()).map_err(|e| io_edit("write", file, e))?;
                undo.push(UndoStep::RestoreFile {
                    path: file.clone(),
                    original,
                });
            }
            Change::Create { file, overwrite } => {
                let existed = std::fs::symlink_metadata(file).is_ok();
                if !existed {
                    if let Some(parent) = file.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    std::fs::write(file, "")?;
                    undo.push(UndoStep::RemoveCreated { path: file.clone() });
                } else if *overwrite {
                    let original = std::fs::read(file).map_err(|e| io_edit("read", file, e))?;
                    write_file_atomic(file, b"").map_err(|e| io_edit("write", file, e))?;
                    undo.push(UndoStep::RestoreFile {
                        path: file.clone(),
                        original,
                    });
                }
            }
            Change::Rename { from, to, overwrite } => {
                let same_file = comparable(from).is_some() && comparable(from) == comparable(to);
                if !same_file && std::fs::symlink_metadata(to).is_ok() {
                    if !*overwrite {
                        return Err(LspError::Edit(format!("rename target exists: {}", to.display())));
                    }
                    let trash = unique_trash_path(to);
                    std::fs::rename(to, &trash)?;
                    trashed.push(trash.clone());
                    undo.push(UndoStep::RestoreTrashed {
                        trash,
                        original: to.clone(),
                    });
                }
                if let Some(parent) = to.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::rename(from, to)?;
                undo.push(UndoStep::RenameBack {
                    current: to.clone(),
                    original: from.clone(),
                });
            }
            Change::Delete { file, recursive } => {
                if std::fs::symlink_metadata(file).is_err() {
                    continue;
                }
                if !*recursive && is_non_empty_dir(file) {
                    return Err(LspError::Edit(format!(
                        "refusing to delete non-empty directory {}",
                        file.display()
                    )));
                }
                let trash = unique_trash_path(file);
                std::fs::rename(file, &trash)?;
                trashed.push(trash.clone());
                undo.push(UndoStep::RestoreTrashed {
                    trash,
                    original: file.clone(),
                });
            }
        }
    }
    Ok(())
}

/// Plan + apply a raw `WorkspaceEdit`.
pub fn apply_workspace_edit(edit: &Value, policy: &EditPolicy) -> Result<Vec<FileChange>> {
    apply_changes(&plan_workspace_edit(edit)?, policy)
}

/// Files whose content a set of changes touches (for re-syncing open documents).
pub fn touched_files(changes: &[FileChange]) -> Vec<&Path> {
    changes
        .iter()
        .flat_map(|c| std::iter::once(c.file.as_path()).chain(c.new_file.as_deref()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::uri::path_to_uri;
    use serde_json::json;

    fn e(sl: u32, sc: u32, el: u32, ec: u32, t: &str) -> RawEdit {
        RawEdit {
            start_line: sl,
            start_char: sc,
            end_line: el,
            end_char: ec,
            new_text: t.into(),
        }
    }

    #[test]
    fn applies_edits_in_utf16_coordinates() {
        // 'é' is 1 UTF-16 unit / 2 bytes; '😀' is 2 units / 4 bytes.
        let text = "let é = 1;\r\nlet 😀x = é;\n";
        let out = apply_text_edits(text, &[e(0, 4, 0, 5, "a"), e(1, 6, 1, 7, "y"), e(1, 10, 1, 11, "a")]).unwrap();
        assert_eq!(out, "let a = 1;\r\nlet 😀y = a;\n");
        // Insertion and past-the-end clamping.
        let out = apply_text_edits("ab\ncd", &[e(0, 0, 0, 0, "// x\n"), e(1, 1, 1, 99, "")]).unwrap();
        assert_eq!(out, "// x\nab\nc");
        // A UTF-8 BOM is not part of the coordinates and survives the edit.
        let out = apply_text_edits("\u{feff}let a = 1;\n", &[e(0, 4, 0, 5, "b")]).unwrap();
        assert_eq!(out, "\u{feff}let b = 1;\n");
        // Past-the-end clamping stops before the `\r` of a CRLF line.
        let out = apply_text_edits("ab\r\ncd", &[e(0, 1, 0, 99, "")]).unwrap();
        assert_eq!(out, "a\r\ncd");
        // Insertion at the start of a replacement works regardless of edit order.
        let out = apply_text_edits("abc", &[e(0, 0, 0, 3, "rep"), e(0, 0, 0, 0, "pre")]).unwrap();
        assert_eq!(out, "prerep");
        assert!(apply_text_edits("abc", &[e(0, 0, 0, 2, "x"), e(0, 1, 0, 3, "y")]).is_err());
    }

    #[test]
    fn plans_and_applies_changes_and_document_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a.rs");
        let b = tmp.path().join("b.rs");
        std::fs::write(&a, "fn old() {}\n").unwrap();
        std::fs::write(&b, "use crate::old;\nfn main() { old(); }\n").unwrap();
        let edit = json!({ "changes": {
            path_to_uri(&a).unwrap(): [{ "range": {"start":{"line":0,"character":3},"end":{"line":0,"character":6}}, "newText": "new" }],
            path_to_uri(&b).unwrap(): [
                { "range": {"start":{"line":0,"character":11},"end":{"line":0,"character":14}}, "newText": "new" },
                { "range": {"start":{"line":1,"character":12},"end":{"line":1,"character":15}}, "newText": "new" }
            ]
        }});
        let plan = plan_workspace_edit(&edit).unwrap();
        assert_eq!(edit_items(&plan).len(), 3);
        assert_eq!(edit_items(&plan)[0].col, 4, "1-based for agents");
        let policy = EditPolicy::requested(vec![tmp.path().to_path_buf()]);
        let changed = apply_changes(&plan, &policy).unwrap();
        assert_eq!(changed.iter().map(|c| c.edits).sum::<usize>(), 3);
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "fn new() {}\n");
        assert_eq!(
            std::fs::read_to_string(&b).unwrap(),
            "use crate::new;\nfn main() { new(); }\n"
        );

        let c = tmp.path().join("sub").join("c.rs");
        let doc_changes = json!({ "documentChanges": [
            { "kind": "rename", "oldUri": path_to_uri(&a).unwrap(), "newUri": path_to_uri(&c).unwrap() },
            { "textDocument": { "uri": path_to_uri(&c).unwrap(), "version": null },
              "edits": [{ "range": {"start":{"line":0,"character":0},"end":{"line":0,"character":0}}, "newText": "// moved\n" }] }
        ]});
        let changed = apply_workspace_edit(&doc_changes, &policy).unwrap();
        assert_eq!(changed[0].kind, "rename");
        assert!(!a.exists());
        assert_eq!(std::fs::read_to_string(&c).unwrap(), "// moved\nfn new() {}\n");
        assert_eq!(touched_files(&changed).len(), 3);
    }

    #[test]
    fn directory_deletes_honour_the_recursive_option() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("module");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("keep.rs"), "x").unwrap();
        let other = tmp.path().join("a.rs");
        std::fs::write(&other, "old").unwrap();
        let uri = path_to_uri(&dir).unwrap();
        let edit = |recursive: bool| {
            json!({ "documentChanges": [
                { "textDocument": { "uri": path_to_uri(&other).unwrap(), "version": null },
                  "edits": [{ "range": {"start":{"line":0,"character":0},"end":{"line":0,"character":3}}, "newText": "new" }] },
                { "kind": "delete", "uri": uri, "options": { "recursive": recursive } }
            ]})
        };
        let requested = EditPolicy::requested(vec![tmp.path().to_path_buf()]);
        // Non-recursive delete of a non-empty directory: rejected before any write.
        assert!(apply_workspace_edit(&edit(false), &requested).is_err());
        assert!(dir.join("keep.rs").is_file());
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "old");
        // A server pushing a recursive delete on its own is refused, nothing written.
        let pushed = EditPolicy::server_initiated(vec![tmp.path().to_path_buf()]);
        assert!(apply_workspace_edit(&edit(true), &pushed).is_err());
        assert!(dir.join("keep.rs").is_file());
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "old");
        apply_workspace_edit(&edit(true), &requested).unwrap();
        assert!(!dir.exists());
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "new");
    }

    #[test]
    fn edits_outside_the_workspace_are_refused_before_any_write() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let inside = ws.join("src").join("a.c");
        let victim = outside.join("lib.h");
        std::fs::write(&inside, "int old;\n").unwrap();
        std::fs::write(&victim, "int old;\n").unwrap();
        let policy = EditPolicy::requested(vec![ws.clone()]);
        let replace = |p: &Path| {
            json!({ "textDocument": { "uri": path_to_uri(p).unwrap(), "version": null },
                    "edits": [{ "range": {"start":{"line":0,"character":4},"end":{"line":0,"character":7}}, "newText": "new" }] })
        };
        let edit = json!({ "documentChanges": [replace(&inside), replace(&victim)] });
        let err = apply_workspace_edit(&edit, &policy).unwrap_err().to_string();
        assert!(err.contains("outside the workspace"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&inside).unwrap(),
            "int old;\n",
            "all or nothing"
        );
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "int old;\n");

        // `..` tricks, renames out, deletes out, and deleting/renaming the workspace root itself are refused.
        let sneaky = ws.join("src").join("..").join("..").join("outside").join("lib.h");
        for change in [
            json!({ "documentChanges": [replace(&sneaky)] }),
            json!({ "documentChanges": [{ "kind": "rename", "oldUri": path_to_uri(&inside).unwrap(), "newUri": path_to_uri(&outside.join("x.c")).unwrap() }] }),
            json!({ "documentChanges": [{ "kind": "delete", "uri": path_to_uri(&outside).unwrap(), "options": { "recursive": true } }] }),
            json!({ "documentChanges": [{ "kind": "delete", "uri": path_to_uri(&ws).unwrap(), "options": { "recursive": true } }] }),
            json!({ "documentChanges": [{ "kind": "rename", "oldUri": path_to_uri(&ws).unwrap(), "newUri": path_to_uri(&ws.join("moved")).unwrap() }] }),
        ] {
            assert!(apply_workspace_edit(&change, &policy).is_err(), "{change}");
        }
        assert!(victim.is_file());
        assert!(ws.is_dir());
        assert!(apply_workspace_edit(&edit, &EditPolicy::requested(Vec::new())).is_err());

        // A rename collision fails during pre-check before touching earlier files.
        let existing = ws.join("src").join("b.c");
        std::fs::write(&existing, "int keep;\n").unwrap();
        let colliding = json!({ "documentChanges": [
            replace(&inside),
            { "kind": "rename", "oldUri": path_to_uri(&inside).unwrap(), "newUri": path_to_uri(&existing).unwrap() }
        ]});
        assert!(apply_workspace_edit(&colliding, &policy).is_err());
        assert_eq!(
            std::fs::read_to_string(&inside).unwrap(),
            "int old;\n",
            "rename collision must not partially apply earlier edits"
        );

        // A dangling symlink inside the workspace pointing outside cannot be traversed.
        let dangling = ws.join("escape_link");
        if std::os::windows::fs::symlink_dir(outside.join("future_dir"), &dangling).is_ok() {
            let through_link = json!({ "documentChanges": [
                { "kind": "create", "uri": path_to_uri(&dangling.join("pwn.txt")).unwrap() }
            ]});
            assert!(
                apply_workspace_edit(&through_link, &policy).is_err(),
                "dangling symlink outside workspace must be refused"
            );
            assert!(!outside.join("future_dir").exists());
        }

        // `edit_items` saturates at `u32::MAX` (common LSP end-of-line sentinel) without panicking.
        let max_items = edit_items(&[Change::Edit {
            file: inside.clone(),
            edits: vec![e(0, 0, 0, u32::MAX, "x")],
        }]);
        assert_eq!(max_items[0].end_col, u32::MAX);

        // The same edit inside the workspace (root spelled differently) applies.
        let upper = PathBuf::from(ws.display().to_string().to_uppercase());
        let ok = json!({ "documentChanges": [replace(&inside)] });
        apply_workspace_edit(&ok, &EditPolicy::requested(vec![upper])).unwrap();
        assert_eq!(std::fs::read_to_string(&inside).unwrap(), "int new;\n");
    }

    #[test]
    fn project_roots_include_the_git_work_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("libs").join("core");
        std::fs::create_dir_all(&sub).unwrap();
        assert_eq!(project_roots(&sub), vec![sub.clone()]);
        std::fs::create_dir_all(tmp.path().join(".git")).unwrap();
        assert_eq!(project_roots(&sub), vec![sub.clone(), tmp.path().to_path_buf()]);
        assert_eq!(project_roots(tmp.path()), vec![tmp.path().to_path_buf()]);
    }

    #[test]
    fn multi_step_document_changes_validate_and_roll_back_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        let policy = EditPolicy::requested(vec![ws.clone()]);

        let existing = ws.join("src/existing.rs");
        std::fs::write(&existing, "fn keep() {}\n").unwrap();
        let new_file = ws.join("src/created.rs");

        // Create + valid edit + overlapping edit on newly created file must fail before creating anything.
        let bad_create_edit = vec![
            Change::Create {
                file: new_file.clone(),
                overwrite: false,
            },
            Change::Edit {
                file: new_file.clone(),
                edits: vec![e(0, 0, 0, 0, "hello")],
            },
            Change::Edit {
                file: new_file.clone(),
                edits: vec![e(0, 0, 0, 3, "a"), e(0, 1, 0, 4, "b")],
            },
        ];
        assert!(apply_changes(&bad_create_edit, &policy).is_err());
        assert!(!new_file.exists(), "failed Create+Edit must leave no orphan file");

        // Create(overwrite: true) + missing rename source must not truncate existing file.
        let bad_overwrite = vec![
            Change::Create {
                file: existing.clone(),
                overwrite: true,
            },
            Change::Rename {
                from: ws.join("src/missing.rs"),
                to: ws.join("src/dst.rs"),
                overwrite: false,
            },
        ];
        assert!(apply_changes(&bad_overwrite, &policy).is_err());
        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "fn keep() {}\n");

        // Delete + failing missing edit must not delete the first file.
        let bad_delete = vec![
            Change::Delete {
                file: existing.clone(),
                recursive: false,
            },
            Change::Edit {
                file: ws.join("src/does_not_exist.rs"),
                edits: vec![e(0, 0, 0, 0, "x")],
            },
        ];
        assert!(apply_changes(&bad_delete, &policy).is_err());
        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "fn keep() {}\n");

        // Case-only rename on Windows (`existing.rs` -> `Existing.rs`, `overwrite: false`) succeeds.
        let renamed_case = ws.join("src/Existing.rs");
        let case_only = vec![Change::Rename {
            from: existing.clone(),
            to: renamed_case.clone(),
            overwrite: false,
        }];
        apply_changes(&case_only, &policy).unwrap();
        assert_eq!(std::fs::read_to_string(&renamed_case).unwrap(), "fn keep() {}\n");
    }
}
