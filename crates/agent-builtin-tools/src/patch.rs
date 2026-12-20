use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use agent_core::{ToolAccess, ToolContext, ToolKind, Workspace};
use agent_runtime::{RunError, ToolHandler, ToolResult};
use agent_tool_registry::ToolDescriptor;
use async_trait::async_trait;
use model_types::Tool;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::files::FileToolState;
use crate::textfile::{
    conversion_note, decode_text_file, encode_text_file, write_encoding_meta,
    write_file_preserving, TextFileMeta,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PatchKind {
    Create,
    Update,
    Delete,
}
#[derive(Debug)]
struct FilePatch {
    path: String,
    kind: PatchKind,
    move_to: Option<String>,
    hunks: Vec<Hunk>,
}
#[derive(Debug, Default)]
struct Hunk {
    old_start: Option<usize>,
    anchor: String,
    end_of_file: bool,
    lines: Vec<HunkLine>,
}
#[derive(Debug)]
struct HunkLine {
    op: char,
    text: String,
}

struct ApplyPatchToolHandler {
    state: Arc<FileToolState>,
}
#[async_trait]
impl ToolHandler for ApplyPatchToolHandler {
    fn name(&self) -> &str {
        "apply_patch"
    }
    fn describe(&self, arguments: &Value) -> String {
        let patch = arguments
            .get("patch")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mut count = patch.matches("*** Update File: ").count()
            + patch.matches("*** Add File: ").count()
            + patch.matches("*** Delete File: ").count();
        if count == 0 {
            count = patch.matches("+++ ").count();
        }
        if count == 0 {
            "apply_patch".into()
        } else {
            format!("apply_patch ({count} file op(s))")
        }
    }
    fn schema(&self) -> Tool {
        Tool {
            name: "apply_patch".into(),
            description: Some("Applies Codex Begin Patch or unified diff to multiple files. Supports Add/Update/Delete/Move and ordered search-based hunks. Existing files must be read first.".into()),
            parameters: json!({"type":"object","properties":{
                "patch":{"type":"string","description":"Begin-patch envelope or unified diff"},
                "fuzz":{"type":"integer","description":"Max lines around unified-diff expected locations (default 40, max 200)"},
                "create_if_missing":{"type":"boolean","description":"Allow unified creates and overwriting an existing Add File target"}
            },"required":["patch"]}),
        }
    }
    async fn execute(
        &self,
        arguments: Value,
        context: &ToolContext,
        _cancellation: CancellationToken,
    ) -> Result<ToolResult, RunError> {
        let patch = arguments
            .get("patch")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if patch.is_empty() {
            return Err(RunError::Tool("patch is required".into()));
        }
        let fuzz = arguments
            .get("fuzz")
            .and_then(Value::as_u64)
            .unwrap_or(40)
            .clamp(1, 200) as usize;
        let create_if_missing = arguments
            .get("create_if_missing")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let operations = if looks_like_begin_patch(patch) {
            parse_begin_patch(patch)
                .map_err(|error| RunError::Tool(format!("invalid begin-patch: {error}")))?
        } else {
            parse_unified_patch(patch)
                .map_err(|error| RunError::Tool(format!("invalid patch: {error}")))?
        };
        let workspace = context.require_workspace().map_err(RunError::Tool)?;
        apply_operations(
            workspace.as_ref(),
            &self.state,
            context.turn_id.as_str(),
            operations,
            fuzz,
            create_if_missing,
        )
    }
}

struct PlannedOperation {
    patch: FilePatch,
    source: PathBuf,
    destination: PathBuf,
    original_source: Option<Vec<u8>>,
    original_destination: Option<Vec<u8>>,
    original_text: String,
    meta: Option<TextFileMeta>,
    new_text: Option<String>,
    payload: Option<Vec<u8>>,
    noop: bool,
}

fn apply_operations(
    workspace: &dyn Workspace,
    state: &FileToolState,
    turn_id: &str,
    operations: Vec<FilePatch>,
    fuzz: usize,
    create_if_missing: bool,
) -> Result<ToolResult, RunError> {
    if operations.is_empty() {
        return Ok(ToolResult {
            content: "No files to patch".into(),
            parts: vec![],
            meta: Value::Null,
        });
    }
    let mut planned = vec![];
    for patch in operations {
        let source = workspace
            .resolve_path(&patch.path, true)
            .map_err(RunError::Tool)?;
        let destination = if let Some(move_to) = &patch.move_to {
            workspace
                .resolve_path(move_to, true)
                .map_err(RunError::Tool)?
        } else {
            source.clone()
        };
        let original_source = match std::fs::read(&source) {
            Ok(data) => Some(data),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(io_error(error)),
        };
        let original_destination = if destination == source {
            original_source.clone()
        } else {
            match std::fs::read(&destination) {
                Ok(data) => Some(data),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(io_error(error)),
            }
        };
        if destination != source {
            if let Some(data) = &original_destination {
                state.require_fresh_read(turn_id, &destination, data)?;
            }
        }
        let mut meta: Option<TextFileMeta> = None;
        let mut original_text = String::new();
        let (new_text, payload, noop) = match patch.kind {
            PatchKind::Create => {
                if original_source.is_some() && !create_if_missing {
                    return Err(RunError::Tool(format!(
                        "cannot create file {:?}: already exists. Use Update File or create_if_missing=true",
                        patch.path
                    )));
                }
                if let Some(data) = &original_source {
                    state.require_fresh_read(turn_id, &source, data)?;
                }
                let content = apply_hunks("", &patch.hunks, fuzz)?;
                let payload = content.as_bytes().to_vec();
                (
                    Some(content.clone()),
                    Some(payload),
                    content.is_empty() && original_source.as_deref() == Some(&[]),
                )
            }
            PatchKind::Update => {
                let data = original_source.as_ref().ok_or_else(|| {
                    RunError::Tool(format!("cannot read file {:?}: file not found", patch.path))
                })?;
                state.require_fresh_read(turn_id, &source, data)?;
                let (text, decoded_meta) = decode_text_file(data).map_err(|error| {
                    RunError::Tool(format!("cannot patch {:?}: {error}", patch.path))
                })?;
                original_text = text.clone();
                meta = Some(decoded_meta.clone());
                let updated = apply_hunks(&text, &patch.hunks, fuzz)?;
                let noop = patch.move_to.is_none() && updated == text;
                let out_meta = write_encoding_meta(&decoded_meta);
                let payload = encode_text_file(&updated, &out_meta);
                (Some(updated), Some(payload), noop)
            }
            PatchKind::Delete => {
                let data = original_source.as_ref().ok_or_else(|| {
                    RunError::Tool(format!("cannot read file {:?} for deletion", patch.path))
                })?;
                state.require_fresh_read(turn_id, &source, data)?;
                original_text = String::from_utf8_lossy(data).into_owned();
                (None, None, false)
            }
        };
        planned.push(PlannedOperation {
            patch,
            source,
            destination,
            original_source,
            original_destination,
            original_text,
            meta,
            new_text,
            payload,
            noop,
        });
    }
    let mut backups: Vec<(PathBuf, Option<Vec<u8>>)> = vec![];
    for operation in &planned {
        add_backup(&mut backups, &operation.source, &operation.original_source);
        add_backup(
            &mut backups,
            &operation.destination,
            &operation.original_destination,
        );
    }
    let mut results = vec![];
    let mut file_changes = vec![];
    for operation in &planned {
        if operation.noop {
            results.push(format!(
                "No changes to {:?} — patch results in identical content",
                operation.patch.path
            ));
            continue;
        }
        let result = apply_planned(operation);
        if let Err(error) = result {
            rollback(&backups);
            return Err(RunError::Tool(format!(
                "{error}; all patch writes were rolled back"
            )));
        }
        match operation.patch.kind {
            PatchKind::Delete => {
                state.forget(turn_id, &operation.source);
                results.push(format!("Deleted {:?}", operation.patch.path));
                let before = operation.original_text.clone();
                file_changes.push(json!({"path":operation.patch.path,"op":"delete","diff":patch_diff(&operation.patch.path,&before,""),"bytes_written":0}));
            }
            PatchKind::Create | PatchKind::Update => {
                let payload = operation.payload.as_deref().unwrap_or_default();
                state.note_read(turn_id, &operation.destination, payload);
                let after = operation.new_text.as_deref().unwrap_or_default();
                let before = if operation.patch.kind == PatchKind::Create {
                    String::new()
                } else {
                    operation.original_text.clone()
                };
                let final_path = if operation.destination != operation.source {
                    operation
                        .patch
                        .move_to
                        .as_deref()
                        .unwrap_or(&operation.patch.path)
                } else {
                    &operation.patch.path
                };
                file_changes.push(json!({
                    "path":final_path,
                    "op":if operation.patch.kind == PatchKind::Create { "create" } else { "update" },
                    "diff":patch_diff(final_path,&before,after),
                    "bytes_written":after.len(),
                }));
                let enc_note = if operation.patch.kind == PatchKind::Update {
                    operation
                        .meta
                        .as_ref()
                        .map(|meta| conversion_note(meta, &write_encoding_meta(meta)))
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                if operation.destination != operation.source {
                    state.forget(turn_id, &operation.source);
                    results.push(format!(
                        "Patched {:?} → moved to {:?} ({} hunks){enc_note}",
                        operation.patch.path,
                        operation.patch.move_to.as_deref().unwrap_or_default(),
                        operation.patch.hunks.len()
                    ));
                } else {
                    let label = if operation.patch.kind == PatchKind::Create {
                        "Created"
                    } else {
                        "Patched"
                    };
                    results.push(format!(
                        "{label} {:?} ({} hunks){enc_note}",
                        operation.patch.path,
                        operation.patch.hunks.len()
                    ));
                }
            }
        }
    }
    Ok(ToolResult {
        content: results.join("\n"),
        parts: vec![],
        meta: json!({"file_changes":file_changes}),
    })
}

fn patch_diff(path: &str, before: &str, after: &str) -> String {
    crate::diff::unified_diff(path, before, after)
}

fn apply_planned(operation: &PlannedOperation) -> Result<(), std::io::Error> {
    match operation.patch.kind {
        PatchKind::Delete => std::fs::remove_file(&operation.source),
        PatchKind::Create | PatchKind::Update => {
            if operation.noop {
                return Ok(());
            }
            if let Some(parent) = operation.destination.parent() {
                std::fs::create_dir_all(parent)?;
            }
            write_file_preserving(
                &operation.destination,
                operation.payload.as_deref().unwrap_or_default(),
            )?;
            if operation.destination != operation.source {
                std::fs::remove_file(&operation.source)?;
            }
            Ok(())
        }
    }
}

fn add_backup(backups: &mut Vec<(PathBuf, Option<Vec<u8>>)>, path: &Path, data: &Option<Vec<u8>>) {
    if !backups.iter().any(|(existing, _)| existing == path) {
        backups.push((path.to_path_buf(), data.clone()));
    }
}
fn rollback(backups: &[(PathBuf, Option<Vec<u8>>)]) {
    for (path, data) in backups.iter().rev() {
        match data {
            Some(data) => {
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = std::fs::write(path, data);
            }
            None => {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

fn apply_hunks(content: &str, hunks: &[Hunk], fuzz: usize) -> Result<String, RunError> {
    let normalized = content.replace("\r\n", "\n");
    let mut lines: Vec<String> = if normalized.is_empty() {
        vec![]
    } else {
        normalized
            .strip_suffix('\n')
            .unwrap_or(&normalized)
            .split('\n')
            .map(String::from)
            .collect()
    };
    let mut offset = 0isize;
    for (index, hunk) in hunks.iter().enumerate() {
        let old: Vec<String> = hunk
            .lines
            .iter()
            .filter(|line| matches!(line.op, ' ' | '-'))
            .map(|line| line.text.clone())
            .collect();
        let new: Vec<String> = hunk
            .lines
            .iter()
            .filter(|line| matches!(line.op, ' ' | '+'))
            .map(|line| line.text.clone())
            .collect();
        let position = locate_hunk(&lines, hunk, &old, fuzz, offset).map_err(|error| {
            RunError::Tool(format!(
                "hunk {}: {error}. Re-read the file and verify context lines",
                index + 1
            ))
        })?;
        lines.splice(position..position + old.len(), new.iter().cloned());
        offset += new.len() as isize - old.len() as isize;
    }
    Ok(if lines.is_empty() {
        String::new()
    } else {
        lines.join("\n") + "\n"
    })
}

fn locate_hunk(
    lines: &[String],
    hunk: &Hunk,
    old: &[String],
    fuzz: usize,
    offset: isize,
) -> Result<usize, String> {
    let anchor_start = if hunk.anchor.is_empty() {
        0
    } else {
        lines
            .iter()
            .position(|line| line.contains(&hunk.anchor))
            .ok_or_else(|| format!("anchor {:?} not found", hunk.anchor))?
    };
    if old.is_empty() {
        if hunk.end_of_file {
            return Ok(lines.len());
        }
        if let Some(start) = hunk.old_start {
            return Ok(
                (start.saturating_sub(1) as isize + offset).clamp(0, lines.len() as isize) as usize,
            );
        }
        return Ok(anchor_start);
    }
    let mut matches = vec![];
    for start in anchor_start..=lines.len().saturating_sub(old.len()) {
        if lines[start..start + old.len()] == old[..] {
            matches.push(start);
        }
    }
    if matches.is_empty() {
        return Err("old/context lines not found".into());
    }
    if let Some(expected) = hunk.old_start {
        let expected = (expected.saturating_sub(1) as isize + offset).max(0) as usize;
        if let Some(found) = matches
            .iter()
            .filter(|position| position.abs_diff(expected) <= fuzz)
            .min_by_key(|position| position.abs_diff(expected))
        {
            return Ok(*found);
        }
        return Err(format!(
            "matching lines are outside fuzz {fuzz} of expected line {}",
            expected + 1
        ));
    }
    if hunk.end_of_file {
        return matches
            .last()
            .copied()
            .ok_or_else(|| "end-of-file hunk not found".into());
    }
    if matches.len() > 1 {
        return Err(format!(
            "old/context lines are ambiguous ({} matches); add a unique @@ anchor or more context",
            matches.len()
        ));
    }
    Ok(matches[0])
}

fn looks_like_begin_patch(patch: &str) -> bool {
    patch.contains("*** Begin Patch")
        || patch.contains("*** Update File: ")
        || patch.contains("*** Add File: ")
        || patch.contains("*** Delete File: ")
}

fn parse_begin_patch(patch: &str) -> Result<Vec<FilePatch>, String> {
    let normalized = patch.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.lines().collect();
    let mut index = usize::from(lines.first().map(|line| line.trim()) == Some("*** Begin Patch"));
    let mut result = vec![];
    while index < lines.len() {
        let line = lines[index];
        if line.trim().is_empty() || line.trim() == "*** End Patch" {
            index += 1;
            continue;
        }
        if let Some(path) = line.strip_prefix("*** Add File: ") {
            let path = clean_relative(path)?;
            index += 1;
            let mut added = vec![];
            while index < lines.len()
                && !is_file_header(lines[index])
                && lines[index].trim() != "*** End Patch"
            {
                if let Some(content) = lines[index].strip_prefix('+') {
                    added.push(HunkLine {
                        op: '+',
                        text: content.into(),
                    });
                } else if !lines[index].trim().is_empty() {
                    return Err(format!(
                        "Add File {path:?} expects '+' lines at line {}",
                        index + 1
                    ));
                }
                index += 1;
            }
            result.push(FilePatch {
                path,
                kind: PatchKind::Create,
                move_to: None,
                hunks: vec![Hunk {
                    lines: added,
                    ..Default::default()
                }],
            });
        } else if let Some(path) = line.strip_prefix("*** Delete File: ") {
            result.push(FilePatch {
                path: clean_relative(path)?,
                kind: PatchKind::Delete,
                move_to: None,
                hunks: vec![],
            });
            index += 1;
        } else if let Some(path) = line.strip_prefix("*** Update File: ") {
            let path = clean_relative(path)?;
            index += 1;
            let move_to = if index < lines.len() {
                lines[index]
                    .strip_prefix("*** Move to: ")
                    .map(clean_relative)
                    .transpose()?
            } else {
                None
            };
            if move_to.is_some() {
                index += 1;
            }
            let mut hunks = vec![];
            while index < lines.len()
                && !is_file_header(lines[index])
                && lines[index].trim() != "*** End Patch"
            {
                if lines[index].trim().is_empty() {
                    index += 1;
                    continue;
                }
                if !lines[index].starts_with("@@") {
                    return Err(format!(
                        "Update File {path:?} expects @@ at line {}",
                        index + 1
                    ));
                }
                let anchor = lines[index].trim_start_matches('@').trim().into();
                index += 1;
                let mut hunk = Hunk {
                    anchor,
                    ..Default::default()
                };
                while index < lines.len()
                    && !lines[index].starts_with("@@")
                    && !is_file_header(lines[index])
                    && lines[index].trim() != "*** End Patch"
                {
                    if lines[index].trim() == "*** End of File" {
                        hunk.end_of_file = true;
                        index += 1;
                        break;
                    }
                    let line = lines[index];
                    let (op, text) = if line.is_empty() {
                        (' ', "")
                    } else {
                        match line.chars().next().unwrap() {
                            op @ (' ' | '-' | '+') => (op, &line[1..]),
                            _ => return Err(format!("invalid hunk line {}: {line:?}", index + 1)),
                        }
                    };
                    hunk.lines.push(HunkLine {
                        op,
                        text: text.into(),
                    });
                    index += 1;
                }
                if hunk.lines.is_empty() && hunk.anchor.is_empty() {
                    return Err(format!("Update File {path:?} contains an empty hunk"));
                }
                hunks.push(hunk);
            }
            if hunks.is_empty() {
                return Err(format!("Update File {path:?} has no hunks"));
            }
            result.push(FilePatch {
                path,
                kind: PatchKind::Update,
                move_to,
                hunks,
            });
        } else {
            return Err(format!("unexpected line {}: {line:?}", index + 1));
        }
    }
    if result.is_empty() {
        Err("begin-patch contained no file operations".into())
    } else {
        Ok(result)
    }
}

fn parse_unified_patch(patch: &str) -> Result<Vec<FilePatch>, String> {
    let normalized = patch.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.lines().collect();
    let mut result = vec![];
    let mut index = 0;
    while index < lines.len() {
        if !lines[index].starts_with("--- ") {
            index += 1;
            continue;
        }
        let old_path = header_path(&lines[index][4..]);
        index += 1;
        if index >= lines.len() || !lines[index].starts_with("+++ ") {
            return Err("missing +++ file header".into());
        }
        let new_path = header_path(&lines[index][4..]);
        index += 1;
        let kind = if old_path == "/dev/null" {
            PatchKind::Create
        } else if new_path == "/dev/null" {
            PatchKind::Delete
        } else {
            PatchKind::Update
        };
        let path = if kind == PatchKind::Create {
            new_path
        } else {
            old_path
        };
        let mut hunks = vec![];
        while index < lines.len() && !lines[index].starts_with("--- ") {
            if !lines[index].starts_with("@@ ") {
                index += 1;
                continue;
            }
            let old_start = parse_hunk_start(lines[index])?;
            index += 1;
            let mut hunk = Hunk {
                old_start: Some(old_start),
                ..Default::default()
            };
            while index < lines.len()
                && !lines[index].starts_with("@@ ")
                && !lines[index].starts_with("--- ")
            {
                let line = lines[index];
                if line.starts_with("\\ No newline") {
                    index += 1;
                    continue;
                }
                let op = line.chars().next().unwrap_or(' ');
                if !matches!(op, ' ' | '-' | '+') {
                    return Err(format!("invalid unified hunk line {}: {line:?}", index + 1));
                }
                hunk.lines.push(HunkLine {
                    op,
                    text: line.get(1..).unwrap_or("").into(),
                });
                index += 1;
            }
            hunks.push(hunk);
        }
        if kind != PatchKind::Delete && hunks.is_empty() {
            return Err(format!("file {path:?} has no hunks"));
        }
        result.push(FilePatch {
            path: clean_relative(&path)?,
            kind,
            move_to: None,
            hunks,
        });
    }
    Ok(result)
}

fn header_path(value: &str) -> String {
    let value = value.split_whitespace().next().unwrap_or_default();
    value
        .strip_prefix("a/")
        .or_else(|| value.strip_prefix("b/"))
        .unwrap_or(value)
        .into()
}
fn parse_hunk_start(header: &str) -> Result<usize, String> {
    let rest = header
        .strip_prefix("@@ -")
        .ok_or_else(|| format!("invalid hunk header: {header}"))?;
    let old = rest.split(' ').next().unwrap_or_default();
    old.split(',')
        .next()
        .unwrap_or_default()
        .parse()
        .map_err(|_| format!("invalid hunk header: {header}"))
}
fn clean_relative(path: &str) -> Result<String, String> {
    let path = path.trim();
    if path.is_empty() || Path::new(path).is_absolute() || path.contains("..") {
        Err(format!("invalid relative path: {path:?}"))
    } else {
        Ok(path.into())
    }
}
fn is_file_header(line: &str) -> bool {
    line.starts_with("*** Update File: ")
        || line.starts_with("*** Add File: ")
        || line.starts_with("*** Delete File: ")
}

fn io_error(error: std::io::Error) -> RunError {
    RunError::Tool(error.to_string())
}

pub(crate) fn definitions(
    state: Arc<FileToolState>,
) -> Vec<(ToolDescriptor, Arc<dyn ToolHandler>)> {
    let handler: Arc<dyn ToolHandler> = Arc::new(ApplyPatchToolHandler { state });
    vec![crate::tool_entry(
        handler,
        "Apply multi-file patches in the workspace",
        "medium",
        ToolKind::Write,
        vec![ToolAccess::FilesystemRead, ToolAccess::FilesystemWrite],
    )]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestWorkspace;

    fn setup() -> (
        tempfile::TempDir,
        ApplyPatchToolHandler,
        Arc<FileToolState>,
        ToolContext,
        PathBuf,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        std::fs::create_dir_all(&root).unwrap();
        let context = TestWorkspace::tool_context(root.clone(), "project-1", "turn-patch");
        let state = Arc::new(FileToolState::default());
        let handler = ApplyPatchToolHandler {
            state: state.clone(),
        };
        (temp, handler, state, context, root)
    }
    fn read(state: &FileToolState, turn: &str, path: &Path) {
        state.note_read(turn, path, &std::fs::read(path).unwrap());
    }

    #[tokio::test]
    async fn begin_patch_updates_adds_deletes_and_moves_atomically() {
        let (_temp, handler, state, context, root) = setup();
        std::fs::write(root.join("update.txt"), "one\ntwo\nthree\n").unwrap();
        std::fs::write(root.join("delete.txt"), "delete\n").unwrap();
        std::fs::write(root.join("move.txt"), "old\n").unwrap();
        for path in ["update.txt", "delete.txt", "move.txt"] {
            read(&state, "turn-patch", &root.join(path));
        }
        let result = handler
            .execute(
                json!({"patch":"*** Begin Patch\n*** Update File: update.txt\n@@\n-one\n+ONE\n two\n@@\n-three\n+THREE\n*** Add File: new.txt\n+hello\n+world\n*** Delete File: delete.txt\n*** Update File: move.txt\n*** Move to: nested/moved.txt\n@@\n-old\n+new\n*** End Patch"}),
                &context,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(result.content.contains("Patched \"update.txt\" (2 hunks)"));
        assert!(result.content.contains("Created \"new.txt\""));
        assert!(result.content.contains("Deleted \"delete.txt\""));
        assert_eq!(
            std::fs::read_to_string(root.join("update.txt")).unwrap(),
            "ONE\ntwo\nTHREE\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("new.txt")).unwrap(),
            "hello\nworld\n"
        );
        assert!(!root.join("delete.txt").exists());
        assert!(!root.join("move.txt").exists());
        assert_eq!(
            std::fs::read_to_string(root.join("nested/moved.txt")).unwrap(),
            "new\n"
        );
    }

    #[tokio::test]
    async fn patch_validation_failure_writes_nothing_and_unified_diff_is_supported() {
        let (_temp, handler, state, context, root) = setup();
        std::fs::write(root.join("note.txt"), "one\ntwo\n").unwrap();
        read(&state, "turn-patch", &root.join("note.txt"));
        let failed = handler
            .execute(
                json!({"patch":"*** Begin Patch\n*** Update File: note.txt\n@@\n-one\n+changed\n*** Add File: note.txt\n+duplicate\n*** End Patch"}),
                &context,
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(failed.to_string().contains("already exists"));
        assert_eq!(
            std::fs::read_to_string(root.join("note.txt")).unwrap(),
            "one\ntwo\n"
        );
        let patched = handler
            .execute(
                json!({"patch":"--- a/note.txt\n+++ b/note.txt\n@@ -1,2 +1,2 @@\n one\n-two\n+two updated"}),
                &context,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(patched.content.contains("Patched"));
        assert_eq!(
            std::fs::read_to_string(root.join("note.txt")).unwrap(),
            "one\ntwo updated\n"
        );
        handler
            .execute(
                json!({"patch":"--- /dev/null\n+++ b/unified-new.txt\n@@ -0,0 +1,1 @@\n+created","create_if_missing":true}),
                &context,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("unified-new.txt")).unwrap(),
            "created\n"
        );
    }

    #[tokio::test]
    async fn no_op_does_not_rewrite_and_stale_files_are_rejected() {
        let (_temp, handler, state, context, root) = setup();
        std::fs::write(root.join("note.txt"), "one\ntwo\n").unwrap();
        read(&state, "turn-patch", &root.join("note.txt"));
        let before = std::fs::metadata(root.join("note.txt"))
            .unwrap()
            .modified()
            .unwrap();
        let result = handler
            .execute(
                json!({"patch":"*** Begin Patch\n*** Update File: note.txt\n@@\n one\n-two\n+two\n*** End Patch"}),
                &context,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(result.content.contains("No changes"));
        let after = std::fs::metadata(root.join("note.txt"))
            .unwrap()
            .modified()
            .unwrap();
        assert_eq!(before, after);
        std::fs::write(root.join("note.txt"), "external\n").unwrap();
        assert!(handler
            .execute(
                json!({"patch":"*** Begin Patch\n*** Update File: note.txt\n@@\n-one\n+change\n*** End Patch"}),
                &context,
                CancellationToken::new(),
            )
            .await
            .is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn patch_converts_gbk_to_utf8_keeps_crlf_and_mode() {
        use std::os::unix::fs::PermissionsExt;
        let (_temp, handler, state, context, root) = setup();
        let (encoded, _, had_errors) =
            encoding_rs::GB18030.encode("第一行\r\n第二行\r\n第三行\r\n");
        assert!(!had_errors);
        let path = root.join("notes.sh");
        std::fs::write(&path, encoded.as_ref()).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        read(&state, "turn-patch", &path);
        let result = handler
            .execute(
                json!({"patch":"*** Begin Patch\n*** Update File: notes.sh\n@@\n 第一行\n-第二行\n+改过的行\n 第三行\n*** End Patch"}),
                &context,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(result.content.contains("converted gb18030"));
        assert_eq!(
            std::fs::read(&path).unwrap(),
            "第一行\r\n改过的行\r\n第三行\r\n".as_bytes()
        );
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
        let deleted = handler
            .execute(
                json!({"patch":"*** Begin Patch\n*** Delete File: notes.sh\n*** End Patch"}),
                &context,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(deleted.content.contains("Deleted"));
    }
}
