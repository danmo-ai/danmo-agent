use std::{
    collections::HashMap,
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::SystemTime,
};

use agent_core::{ToolAccess, ToolContext, ToolKind};
use agent_runtime::{RunError, ToolHandler, ToolResult};
use agent_tool_registry::ToolDescriptor;
use async_trait::async_trait;
use llm_types::Tool;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::fuzzy::{apply_string_replace, fuzzy_file_suggestions};
use crate::textfile::{
    conversion_note, decode_text_file, encode_text_file, encoding_note, write_encoding_meta,
    write_file_preserving, TextFileMeta,
};

const DEFAULT_READ_LIMIT: usize = 2000;
const MAX_READ_LINES: usize = 5000;
const MAX_LINE_BYTES: usize = 2000;
const MAX_OUTPUT_BYTES: usize = 50_000;
const MAX_LIST_ENTRIES: usize = 500;

#[derive(Default)]
pub(crate) struct FileToolState {
    reads: Mutex<HashMap<(String, PathBuf), u64>>,
}
impl FileToolState {
    pub(crate) fn note_read(&self, turn_id: &str, path: &Path, data: &[u8]) {
        self.reads
            .lock()
            .expect("file tool state lock")
            .insert((turn_id.into(), path.to_path_buf()), fingerprint(data));
    }
    pub(crate) fn require_fresh_read(
        &self,
        turn_id: &str,
        path: &Path,
        data: &[u8],
    ) -> Result<(), RunError> {
        let reads = self.reads.lock().expect("file tool state lock");
        let Some(read) = reads.get(&(turn_id.into(), path.to_path_buf())) else {
            return Err(RunError::Tool(
                "existing file must be read with read_file before write".into(),
            ));
        };
        if *read != fingerprint(data) {
            return Err(RunError::Tool(
                "file changed since last read; call read_file again before write".into(),
            ));
        }
        Ok(())
    }
    pub(crate) fn forget(&self, turn_id: &str, path: &Path) {
        self.reads
            .lock()
            .expect("file tool state lock")
            .remove(&(turn_id.into(), path.to_path_buf()));
    }
}

fn fingerprint(data: &[u8]) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    data.hash(&mut hasher);
    hasher.finish()
}

#[derive(Clone, Copy)]
enum FileOperation {
    Read,
    Write,
    Edit,
    EditBatch,
}
struct FileToolHandler {
    operation: FileOperation,
    state: Arc<FileToolState>,
}
#[async_trait]
impl ToolHandler for FileToolHandler {
    fn name(&self) -> &str {
        match self.operation {
            FileOperation::Read => "read_file",
            FileOperation::Write => "write",
            FileOperation::Edit => "edit",
            FileOperation::EditBatch => "edit_batch",
        }
    }

    fn describe(&self, arguments: &Value) -> String {
        let path = string_arg(arguments, "path");
        match self.operation {
            FileOperation::Read => {
                let offset = arguments.get("offset").and_then(Value::as_i64).unwrap_or(0);
                let limit = arguments.get("limit").and_then(Value::as_i64).unwrap_or(0);
                match (offset, limit) {
                    (0, 0) => path,
                    (_, 0) => format!("{path} (offset={offset})"),
                    _ => format!("{path} (offset={offset}, limit={limit})"),
                }
            }
            FileOperation::Write if string_arg(arguments, "write_type") == "directory" => {
                format!("create directory {path}")
            }
            FileOperation::Write => {
                format!("{path} ({} chars)", string_arg(arguments, "content").len())
            }
            FileOperation::Edit => format!(
                "{path} ({} -> {})",
                short_edit(&string_arg(arguments, "oldString")),
                short_edit(&string_arg(arguments, "newString"))
            ),
            FileOperation::EditBatch => {
                let edits = arguments.get("edits").and_then(Value::as_array);
                let count = edits.map_or(0, Vec::len);
                let files = edits
                    .map(|edits| {
                        edits
                            .iter()
                            .filter_map(|edit| edit.get("path").and_then(Value::as_str))
                            .collect::<std::collections::BTreeSet<_>>()
                            .len()
                    })
                    .unwrap_or(0);
                format!("edit_batch ({count} edits, {files} files)")
            }
        }
    }

    fn schema(&self) -> Tool {
        match self.operation {
            FileOperation::Read => Tool {
                name: "read_file".into(),
                description: Some("Reads a file or directory from the local filesystem. Paths are relative to the project root. Returns line-numbered text with offset/limit windows.".into()),
                parameters: json!({"type":"object","properties":{
                    "path":{"type":"string","description":"Relative path from project root"},
                    "offset":{"type":"integer","description":"1-based line number to start reading from (default: 1)"},
                    "limit":{"type":"integer","description":"Maximum number of lines to read (default: 2000)"}
                },"required":["path"]}),
            },
            FileOperation::Write => Tool {
                name: "write".into(),
                description: Some("Creates a file or directory, or replaces a whole file. Parent directories are created automatically. Existing files must be read with read_file first.".into()),
                parameters: json!({"type":"object","properties":{
                    "path":{"type":"string","description":"Relative file path from project root"},
                    "content":{"type":"string","description":"The UTF-8 content to write"},
                    "write_type":{"type":"string","enum":["file","directory"],"default":"file"}
                },"required":["path"]}),
            },
            FileOperation::Edit => Tool {
                name: "edit".into(),
                description: Some("Replaces one exact string in an existing UTF-8 file. Read this path first. The match must be unique unless replaceAll is true.".into()),
                parameters: json!({"type":"object","properties":{
                    "path":{"type":"string"},"oldString":{"type":"string"},
                    "newString":{"type":"string"},"replaceAll":{"type":"boolean","default":false}
                },"required":["path","oldString","newString"]}),
            },
            FileOperation::EditBatch => Tool {
                name: "edit_batch".into(),
                description: Some("Applies up to 100 ordered exact string replacements atomically. Later items see earlier results and the same path may repeat.".into()),
                parameters: json!({"type":"object","properties":{
                    "edits":{"type":"array","items":{"type":"object","properties":{
                        "path":{"type":"string"},"oldString":{"type":"string"},
                        "newString":{"type":"string"},"replaceAll":{"type":"boolean","default":false}
                    },"required":["path","oldString","newString"]}}
                },"required":["edits"]}),
            },
        }
    }

    async fn execute(
        &self,
        arguments: Value,
        context: &ToolContext,
        _cancellation: CancellationToken,
    ) -> Result<ToolResult, RunError> {
        let workspace = context.require_workspace().map_err(RunError::Tool)?;
        let turn_id = context.turn_id.as_str();
        if matches!(self.operation, FileOperation::EditBatch) {
            return edit_batch_tool(workspace.as_ref(), turn_id, &arguments, &self.state);
        }
        let path = string_arg(&arguments, "path");
        if path.is_empty() {
            return Err(RunError::Tool("path is required".into()));
        }
        let resolved = if matches!(self.operation, FileOperation::Read) {
            workspace.resolve_read_path(&path)
        } else {
            workspace.resolve_path(
                &path,
                matches!(self.operation, FileOperation::Write | FileOperation::Edit),
            )
        }
        .map_err(RunError::Tool)?;
        match self.operation {
            FileOperation::Read => read_tool(&resolved, &path, &arguments, &self.state, turn_id),
            FileOperation::Write => write_tool(&resolved, &path, &arguments, &self.state, turn_id),
            FileOperation::Edit => edit_tool(&resolved, &path, &arguments, &self.state, turn_id),
            FileOperation::EditBatch => unreachable!(),
        }
    }
}

fn read_tool(
    resolved: &Path,
    display_path: &str,
    arguments: &Value,
    state: &FileToolState,
    turn_id: &str,
) -> Result<ToolResult, RunError> {
    let metadata = match std::fs::metadata(resolved) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let dir = resolved.parent().unwrap_or_else(|| Path::new("."));
            let name = resolved
                .file_name()
                .map(|value| value.to_string_lossy().into_owned())
                .unwrap_or_default();
            let suggestions = fuzzy_file_suggestions(dir, &name);
            if !suggestions.is_empty() {
                return Err(RunError::Tool(format!(
                    "file not found: {display_path:?}. Did you mean: {}?",
                    suggestions.join(", ")
                )));
            }
            return Err(RunError::Tool(format!(
                "stat {}: no such file or directory",
                resolved.display()
            )));
        }
        Err(error) => return Err(io_tool_error(error)),
    };
    if metadata.is_dir() {
        return list_tool_directory(resolved);
    }
    let data = std::fs::read(resolved).map_err(io_tool_error)?;
    if is_binary(&data) {
        return Ok(ToolResult {
            content: format!(
                "[Binary file not displayed: {display_path} ({} bytes)]",
                data.len()
            ),
            parts: vec![],
            meta: Value::Null,
        });
    }
    let (text, meta) = match decode_text_file(&data) {
        Ok(value) => value,
        Err(error) => {
            return Ok(ToolResult {
                content: format!(
                    "[Binary file not displayed: {display_path} ({} bytes, {error})]",
                    data.len()
                ),
                parts: vec![],
                meta: Value::Null,
            });
        }
    };
    let enc_note = encoding_note(&meta);
    state.note_read(turn_id, resolved, &data);
    let mut lines: Vec<&str> = text.split('\n').collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    let mut offset = arguments.get("offset").and_then(Value::as_i64).unwrap_or(0);
    if offset > 0 {
        offset -= 1;
    }
    let start = offset.max(0) as usize;
    if start >= lines.len() {
        return Err(RunError::Tool(format!(
            "offset {offset} exceeds file length of {} lines",
            lines.len()
        )));
    }
    let limit = arguments
        .get("limit")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .clamp(0, MAX_READ_LINES as i64) as usize;
    let limit = if limit == 0 {
        DEFAULT_READ_LIMIT
    } else {
        limit
    };
    let end = (start + limit).min(lines.len());
    let mut output = String::new();
    if !enc_note.is_empty() {
        output.push_str(&format!(
            "[Note: file decoded from {}; line endings normalized to \\n]\n",
            meta.encoding.as_str()
        ));
    }
    for (index, line) in lines[start..end].iter().enumerate() {
        let line = if line.len() > MAX_LINE_BYTES {
            format!(
                "{}... (line truncated to {MAX_LINE_BYTES} chars)",
                truncate_bytes(line, MAX_LINE_BYTES)
            )
        } else {
            (*line).into()
        };
        output.push_str(&format!("{}: {line}\n", start + index + 1));
    }
    if end < lines.len() {
        output.push_str(&format!(
            "\n[Truncated. {}/{} lines shown. Use offset={} limit={} to continue reading...]\n",
            end - start,
            lines.len(),
            end + 1,
            limit
        ));
    }
    if output.len() > MAX_OUTPUT_BYTES {
        output = format!(
            "{}\n\n[Output truncated to {MAX_OUTPUT_BYTES} chars]",
            truncate_bytes(&output, MAX_OUTPUT_BYTES)
        );
    }
    Ok(ToolResult {
        content: output,
        parts: vec![],
        meta: json!({
            "path": display_path,
            "total_lines": lines.len(),
            "shown_lines": end - start,
            "start_line": start + 1,
            "end_line": end,
        }),
    })
}

fn list_tool_directory(resolved: &Path) -> Result<ToolResult, RunError> {
    let mut entries = std::fs::read_dir(resolved)
        .map_err(io_tool_error)?
        .map(|entry| {
            let entry = entry.map_err(io_tool_error)?;
            let metadata = entry.metadata().map_err(io_tool_error)?;
            Ok((entry.file_name().to_string_lossy().into_owned(), metadata))
        })
        .collect::<Result<Vec<_>, RunError>>()?;
    entries.sort_by(|left, right| {
        right
            .1
            .is_dir()
            .cmp(&left.1.is_dir())
            .then_with(|| left.0.to_lowercase().cmp(&right.0.to_lowercase()))
    });
    let total = entries.len();
    let mut output = format!("Contents of {} ({total} items):\n", resolved.display());
    for (name, metadata) in entries.iter().take(MAX_LIST_ENTRIES) {
        if metadata.is_dir() {
            output.push_str(&format!("  [dir ] {name}/\n"));
        } else {
            let modified = metadata
                .modified()
                .map(format_modification_time)
                .unwrap_or_default();
            output.push_str(&format!(
                "  [file] {:40} {:10} bytes  {}\n",
                name,
                metadata.len(),
                modified
            ));
        }
    }
    if total > MAX_LIST_ENTRIES {
        output.push_str(&format!(
            "\n[Truncated: {MAX_LIST_ENTRIES} entries shown of {total} total]"
        ));
    }
    Ok(ToolResult {
        content: output,
        parts: vec![],
        meta: Value::Null,
    })
}

fn format_modification_time(value: SystemTime) -> String {
    let value = time::OffsetDateTime::from(value);
    let date = value.date();
    let time = value.time();
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        date.year(),
        date.month() as u8,
        date.day(),
        time.hour(),
        time.minute()
    )
}

fn write_tool(
    resolved: &Path,
    display_path: &str,
    arguments: &Value,
    state: &FileToolState,
    turn_id: &str,
) -> Result<ToolResult, RunError> {
    let content = string_arg(arguments, "content");
    if string_arg(arguments, "write_type") == "directory" {
        std::fs::create_dir_all(resolved).map_err(io_tool_error)?;
        return Ok(ToolResult {
            content: format!("Created directory {display_path:?}"),
            parts: vec![],
            meta: json!({"path":display_path,"op":"create","write_type":"directory"}),
        });
    }
    let existing = if resolved.is_file() {
        Some(std::fs::read(resolved).map_err(io_tool_error)?)
    } else {
        None
    };
    let mut existing_text = String::new();
    let mut existing_meta: Option<TextFileMeta> = None;
    if let Some(existing) = &existing {
        state.require_fresh_read(turn_id, resolved, existing)?;
        match decode_text_file(existing) {
            Ok((text, meta)) => {
                existing_text = text;
                existing_meta = Some(meta);
            }
            Err(_) => {
                existing_text = String::from_utf8_lossy(existing).into_owned();
            }
        }
    }
    let mut diff = String::new();
    if existing.is_some() {
        diff = unified_diff(display_path, &existing_text, &content);
        if diff.is_empty() {
            state.note_read(turn_id, resolved, existing.as_deref().unwrap_or_default());
            return Ok(ToolResult {
                content: format!(
                    "No changes written to {display_path:?} — the file already contains identical content ({} bytes)",
                    content.len()
                ),
                parts: vec![],
                meta: json!({"path":display_path,"op":"noop","diff":"","changed":false,"bytes_written":0,"overwrote":true}),
            });
        }
    }
    if let Some(parent) = resolved.parent() {
        std::fs::create_dir_all(parent).map_err(io_tool_error)?;
    }
    let mut payload = content.as_bytes().to_vec();
    let mut enc_note = String::new();
    if let Some(meta) = &existing_meta {
        let out_meta = write_encoding_meta(meta);
        payload = encode_text_file(&content, &out_meta);
        enc_note = conversion_note(meta, &out_meta);
    }
    write_file_preserving(resolved, &payload).map_err(io_tool_error)?;
    state.note_read(turn_id, resolved, &payload);
    let overwrote = existing.is_some();
    let mut message = format!("Wrote file {display_path:?} ({} bytes)", payload.len());
    if overwrote {
        message.push_str(&enc_note);
        message.push('\n');
        message.push_str(&diff);
    }
    Ok(ToolResult {
        content: message,
        parts: vec![],
        meta: json!({"path":display_path,"op":if overwrote { "update" } else { "create" },"diff":diff,"bytes_written":payload.len(),"overwrote":overwrote}),
    })
}

fn short_edit(value: &str) -> String {
    if value.chars().count() > 40 {
        format!("{}...", value.chars().take(40).collect::<String>())
    } else {
        value.into()
    }
}

fn edit_tool(
    resolved: &Path,
    display_path: &str,
    arguments: &Value,
    state: &FileToolState,
    turn_id: &str,
) -> Result<ToolResult, RunError> {
    let old = string_arg(arguments, "oldString");
    let new = string_arg(arguments, "newString");
    let replace_all = arguments
        .get("replaceAll")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let data = std::fs::read(resolved).map_err(io_tool_error)?;
    state.require_fresh_read(turn_id, resolved, &data)?;
    let (content, meta) = decode_text_file(&data)
        .map_err(|error| RunError::Tool(format!("cannot edit {display_path:?}: {error}")))?;
    let (replacement, count) =
        apply_string_replace(display_path, &content, &old, &new, replace_all)
            .map_err(RunError::Tool)?;
    if replacement == content {
        state.note_read(turn_id, resolved, &data);
        return Ok(ToolResult {
            content: format!("No changes made to {display_path:?} — the replacement text is identical to the current content"),
            parts: vec![],
            meta: json!({"path":display_path,"op":"noop","diff":"","changed":false,"replacements":0,"bytes_written":0,"encoding":meta.encoding.as_str(),"line_ending":meta.line_ending}),
        });
    }
    let out_meta = write_encoding_meta(&meta);
    let payload = encode_text_file(&replacement, &out_meta);
    write_file_preserving(resolved, &payload).map_err(io_tool_error)?;
    state.note_read(turn_id, resolved, &payload);
    let diff = unified_diff(display_path, &content, &replacement);
    let enc_note = conversion_note(&meta, &out_meta);
    Ok(ToolResult {
        content: format!(
            "Edited file {display_path:?}, replaced {count} occurrence(s):{enc_note}\n{diff}"
        ),
        parts: vec![],
        meta: json!({"path":display_path,"op":"update","diff":diff,"bytes_written":replacement.len(),"replacements":count,"encoding":out_meta.encoding.as_str(),"line_ending":out_meta.line_ending}),
    })
}

struct BatchFile {
    display_path: String,
    original_bytes: Vec<u8>,
    original_text: String,
    current_text: String,
    meta: TextFileMeta,
    dirty: bool,
}

fn edit_batch_tool(
    workspace: &dyn agent_core::Workspace,
    turn_id: &str,
    arguments: &Value,
    state: &FileToolState,
) -> Result<ToolResult, RunError> {
    let edits = arguments
        .get("edits")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            RunError::Tool("edits must be an array of {path, oldString, newString}".into())
        })?;
    if edits.is_empty() {
        return Err(RunError::Tool(
            "edits must contain at least one replacement".into(),
        ));
    }
    if edits.len() > 100 {
        return Err(RunError::Tool(format!(
            "edits has {} items; the limit is 100 — split into another edit_batch call",
            edits.len()
        )));
    }
    let mut files: HashMap<PathBuf, BatchFile> = HashMap::new();
    let mut order = vec![];
    let mut lines = vec![];
    for (index, edit) in edits.iter().enumerate() {
        let label = format!("edit {}/{}", index + 1, edits.len());
        let path = edit.get("path").and_then(Value::as_str).unwrap_or_default();
        if path.is_empty() {
            return Err(RunError::Tool(format!(
                "{label}: path is required. No files were written"
            )));
        }
        let resolved = workspace.resolve_path(path, true).map_err(|error| {
            RunError::Tool(format!("{label} ({path}): {error}. No files were written"))
        })?;
        if !files.contains_key(&resolved) {
            let data = std::fs::read(&resolved).map_err(|error| {
                RunError::Tool(format!("{label} ({path}): {error}. No files were written"))
            })?;
            state
                .require_fresh_read(turn_id, &resolved, &data)
                .map_err(|error| {
                    RunError::Tool(format!("{label} ({path}): {error}. No files were written"))
                })?;
            let (text, meta) = decode_text_file(&data).map_err(|error| {
                RunError::Tool(format!(
                    "{label}: cannot edit {path:?}: {error}. No files were written"
                ))
            })?;
            files.insert(
                resolved.clone(),
                BatchFile {
                    display_path: path.into(),
                    original_bytes: data,
                    original_text: text.clone(),
                    current_text: text,
                    meta,
                    dirty: false,
                },
            );
            order.push(resolved.clone());
        }
        let file = files.get_mut(&resolved).expect("batch file inserted");
        let old = edit
            .get("oldString")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let new = edit
            .get("newString")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let replace_all = edit
            .get("replaceAll")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let (replacement, count) = apply_string_replace(
            &file.display_path,
            &file.current_text,
            old,
            new,
            replace_all,
        )
        .map_err(|error| RunError::Tool(format!("{label}: {error}. No files were written")))?;
        if replacement == file.current_text {
            lines.push(format!("{}. {}: no change", index + 1, file.display_path));
        } else {
            file.current_text = replacement;
            file.dirty = true;
            lines.push(format!(
                "{}. {}: replaced {} occurrence(s)",
                index + 1,
                file.display_path,
                count
            ));
        }
    }
    let mut diffs = vec![];
    let mut file_changes = vec![];
    let mut changed = 0;
    for resolved in &order {
        let file = files.get(resolved).expect("ordered batch file");
        if !file.dirty {
            continue;
        }
        let out_meta = write_encoding_meta(&file.meta);
        let payload = encode_text_file(&file.current_text, &out_meta);
        if let Err(error) = write_file_preserving(resolved, &payload) {
            for rollback in &order {
                let original = &files
                    .get(rollback)
                    .expect("rollback batch file")
                    .original_bytes;
                let _ = write_file_preserving(rollback, original);
            }
            return Err(RunError::Tool(format!(
                "cannot write file {:?}: {error}; batch writes were rolled back",
                file.display_path
            )));
        }
        state.note_read(turn_id, resolved, &payload);
        let diff = unified_diff(&file.display_path, &file.original_text, &file.current_text);
        diffs.push(diff.clone());
        file_changes.push(json!({"path":file.display_path,"op":"update","diff":diff,"bytes_written":file.current_text.len(),"encoding":out_meta.encoding.as_str(),"line_ending":out_meta.line_ending}));
        if let Some(note) = (!conversion_note(&file.meta, &out_meta).is_empty())
            .then(|| conversion_note(&file.meta, &out_meta))
        {
            lines.push(format!("wrote {}{note}", file.display_path));
        }
        changed += 1;
    }
    if changed == 0 {
        return Ok(ToolResult {
            content: "No changes made — every replacement matched text already in the file".into(),
            parts: vec![],
            meta: json!({"changed":false,"file_changes":[]}),
        });
    }
    let mut output = lines.join("\n");
    if !diffs.is_empty() {
        output.push('\n');
        output.push_str(&diffs.join("\n"));
    }
    Ok(ToolResult {
        content: output,
        parts: vec![],
        meta: json!({"changed":true,"file_changes":file_changes}),
    })
}

fn unified_diff(path: &str, before: &str, after: &str) -> String {
    crate::diff::unified_diff(path, before, after)
}

pub(crate) fn definitions(
    state: Arc<FileToolState>,
) -> Vec<(ToolDescriptor, Arc<dyn ToolHandler>)> {
    let mut definitions = vec![];
    for operation in [
        FileOperation::Read,
        FileOperation::Write,
        FileOperation::Edit,
        FileOperation::EditBatch,
    ] {
        let handler: Arc<dyn ToolHandler> = Arc::new(FileToolHandler {
            operation,
            state: state.clone(),
        });
        let (risk, description, kind, access) = match operation {
            FileOperation::Read => (
                "low",
                "Read files and directories from the workspace",
                ToolKind::Read,
                vec![ToolAccess::FilesystemRead],
            ),
            _ => (
                "medium",
                "Write, edit, or batch-edit workspace files",
                ToolKind::Write,
                vec![ToolAccess::FilesystemRead, ToolAccess::FilesystemWrite],
            ),
        };
        definitions.push(crate::tool_entry(handler, description, risk, kind, access));
    }
    definitions
}

fn truncate_bytes(value: &str, limit: usize) -> &str {
    if value.len() <= limit {
        return value;
    }
    let mut end = limit;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

fn string_arg(arguments: &Value, key: &str) -> String {
    arguments
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .into()
}

fn is_binary(data: &[u8]) -> bool {
    if data.is_empty() {
        return false;
    }
    let checked = &data[..data.len().min(4096)];
    let mut non_printable = 0;
    for byte in checked {
        if *byte == 0 {
            return true;
        }
        if *byte < 9 || (*byte > 13 && *byte < 32) {
            non_printable += 1;
        }
    }
    non_printable as f64 / checked.len() as f64 > 0.3
}

fn io_tool_error(error: std::io::Error) -> RunError {
    RunError::Tool(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestWorkspace;

    fn setup(root: &Path) -> (ToolContext, Arc<FileToolState>) {
        let context = TestWorkspace::tool_context(root.to_path_buf(), "proj", "turn-1");
        (context, Arc::new(FileToolState::default()))
    }

    #[tokio::test]
    async fn file_tools_read_windows_and_enforce_read_before_overwrite() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::write(root.join("note.txt"), "one\ntwo\nthree\n").unwrap();
        let (context, state) = setup(root);
        let read = FileToolHandler {
            operation: FileOperation::Read,
            state: state.clone(),
        };
        let write = FileToolHandler {
            operation: FileOperation::Write,
            state: state.clone(),
        };
        let error = write
            .execute(
                json!({"path":"note.txt"}),
                &context,
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("must be read"));
        let window = read
            .execute(
                json!({"path":"note.txt","offset":2,"limit":1}),
                &context,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(window.content.starts_with("2: two\n"));
        assert!(window.content.contains("Use offset=3 limit=1"));
        let written = write
            .execute(
                json!({"path":"note.txt","content":"updated\n"}),
                &context,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(written.content.contains("Wrote file"));
        assert!(written.content.contains("updated"));
        let directory = write
            .execute(
                json!({"path":"new/dir","write_type":"directory"}),
                &context,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(directory.content, "Created directory \"new/dir\"");
    }

    #[tokio::test]
    async fn edit_and_batch_are_ordered_atomic_and_keep_read_freshness() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::write(root.join("note.txt"), "alpha beta gamma beta\n").unwrap();
        std::fs::write(root.join("a.txt"), "A\n").unwrap();
        std::fs::write(root.join("b.txt"), "B\n").unwrap();
        let context = TestWorkspace::tool_context(root.to_path_buf(), "proj", "turn-edit");
        let state = Arc::new(FileToolState::default());
        let read = FileToolHandler {
            operation: FileOperation::Read,
            state: state.clone(),
        };
        let edit = FileToolHandler {
            operation: FileOperation::Edit,
            state: state.clone(),
        };
        let batch = FileToolHandler {
            operation: FileOperation::EditBatch,
            state: state.clone(),
        };
        for path in ["note.txt", "a.txt", "b.txt"] {
            read.execute(json!({"path":path}), &context, CancellationToken::new())
                .await
                .unwrap();
        }
        let duplicate = edit
            .execute(
                json!({"path":"note.txt","oldString":"beta","newString":"delta"}),
                &context,
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(duplicate.to_string().contains("2 occurrences"));
        let replaced = edit
            .execute(
                json!({"path":"note.txt","oldString":"beta","newString":"delta","replaceAll":true}),
                &context,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(replaced.content.contains("replaced 2 occurrence"));
        assert!(replaced.content.contains("+alpha delta gamma delta"));
        edit.execute(
            json!({"path":"note.txt","oldString":"gamma","newString":"omega"}),
            &context,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("note.txt")).unwrap(),
            "alpha delta omega delta\n"
        );
        let edited = batch
            .execute(
                json!({"edits":[
                    {"path":"a.txt","oldString":"A","newString":"A1"},
                    {"path":"a.txt","oldString":"A1","newString":"A2"},
                    {"path":"b.txt","oldString":"B","newString":"B2"}
                ]}),
                &context,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(edited.content.contains("1. a.txt: replaced 1"));
        assert!(edited.content.contains("2. a.txt: replaced 1"));
        assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "A2\n");
        assert_eq!(std::fs::read_to_string(root.join("b.txt")).unwrap(), "B2\n");
        let failed = batch
            .execute(
                json!({"edits":[
                    {"path":"a.txt","oldString":"A2","newString":"A3"},
                    {"path":"b.txt","oldString":"missing","newString":"X"}
                ]}),
                &context,
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(failed.to_string().contains("No files were written"));
        assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "A2\n");
        assert_eq!(std::fs::read_to_string(root.join("b.txt")).unwrap(), "B2\n");
        std::fs::write(root.join("b.txt"), "external\n").unwrap();
        let stale = edit
            .execute(
                json!({"path":"b.txt","oldString":"B2","newString":"X"}),
                &context,
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(stale.to_string().contains("changed since last read"));
    }

    fn gbk_bytes(text: &str) -> Vec<u8> {
        let (encoded, _, had_errors) = encoding_rs::GB18030.encode(text);
        assert!(!had_errors);
        encoded.into_owned()
    }

    #[tokio::test]
    async fn read_edit_write_and_batch_preserve_encoding_notes_and_line_endings() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::write(root.join("readme.txt"), gbk_bytes("中文标题\r\n内容\r\n")).unwrap();
        std::fs::write(
            root.join("notes.txt"),
            gbk_bytes("第一行\r\n第二行\r\n第三行\r\n"),
        )
        .unwrap();
        std::fs::write(root.join("write.txt"), gbk_bytes("旧内容\n")).unwrap();
        std::fs::write(root.join("batch.txt"), gbk_bytes("甲\r\n乙\r\n")).unwrap();
        let context = TestWorkspace::tool_context(root.to_path_buf(), "proj", "turn-encoding");
        let state = Arc::new(FileToolState::default());
        let read = FileToolHandler {
            operation: FileOperation::Read,
            state: state.clone(),
        };
        let edit = FileToolHandler {
            operation: FileOperation::Edit,
            state: state.clone(),
        };
        let write = FileToolHandler {
            operation: FileOperation::Write,
            state: state.clone(),
        };
        let batch = FileToolHandler {
            operation: FileOperation::EditBatch,
            state: state.clone(),
        };

        let result = read
            .execute(
                json!({"path":"readme.txt"}),
                &context,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(result.content.contains("中文标题"));
        assert!(result
            .content
            .starts_with("[Note: file decoded from gb18030; line endings normalized to \\n]\n"));
        assert_eq!(result.meta["total_lines"], 2);
        assert_eq!(result.meta["shown_lines"], 2);

        for path in ["notes.txt", "write.txt", "batch.txt"] {
            read.execute(json!({"path":path}), &context, CancellationToken::new())
                .await
                .unwrap();
        }
        let edited = edit
            .execute(
                json!({"path":"notes.txt","oldString":"第二行","newString":"改过的行"}),
                &context,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(edited.content.contains("converted gb18030"));
        assert_eq!(edited.meta["encoding"], "utf-8");
        assert_eq!(edited.meta["line_ending"], "\r\n");
        assert_eq!(
            std::fs::read(root.join("notes.txt")).unwrap(),
            "第一行\r\n改过的行\r\n第三行\r\n".as_bytes()
        );
        // The own write refreshed the read fingerprint using encoded bytes.
        edit.execute(
            json!({"path":"notes.txt","oldString":"第三行","newString":"尾行"}),
            &context,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read(root.join("notes.txt")).unwrap(),
            "第一行\r\n改过的行\r\n尾行\r\n".as_bytes()
        );

        let written = write
            .execute(
                json!({"path":"write.txt","content":"新内容\n"}),
                &context,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(written.content.contains("converted gb18030"));
        assert_eq!(
            std::fs::read(root.join("write.txt")).unwrap(),
            "新内容\n".as_bytes()
        );

        let batched = batch
            .execute(
                json!({"edits":[{"path":"batch.txt","oldString":"甲","newString":"丙"}]}),
                &context,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(batched.content.contains("wrote batch.txt"));
        assert_eq!(
            std::fs::read(root.join("batch.txt")).unwrap(),
            "丙\r\n乙\r\n".as_bytes()
        );
    }

    #[tokio::test]
    async fn fuzzy_edit_and_missing_file_suggestions_match_go() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::write(root.join("note.txt"), "alpha\n    beta gamma\ndelta\n").unwrap();
        let context = TestWorkspace::tool_context(root.to_path_buf(), "proj", "turn-fuzzy");
        let state = Arc::new(FileToolState::default());
        let read = FileToolHandler {
            operation: FileOperation::Read,
            state: state.clone(),
        };
        let edit = FileToolHandler {
            operation: FileOperation::Edit,
            state: state.clone(),
        };

        let missing = read
            .execute(
                json!({"path":"note.tx"}),
                &context,
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(missing
            .to_string()
            .contains("file not found: \"note.tx\". Did you mean: note.txt?"));

        read.execute(
            json!({"path":"note.txt"}),
            &context,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let fuzzy = edit
            .execute(
                json!({"path":"note.txt","oldString":"beta   gamma","newString":"    BETA"}),
                &context,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(fuzzy.content.contains("replaced 1 occurrence"));
        assert_eq!(
            std::fs::read_to_string(root.join("note.txt")).unwrap(),
            "alpha\n    BETA\ndelta\n"
        );
        let hint = edit
            .execute(
                json!({"path":"note.txt","oldString":"2: beta gamma","newString":"x"}),
                &context,
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        let message = hint.to_string();
        assert!(message.contains("line-number prefixes"));
        let miss = edit
            .execute(
                json!({"path":"note.txt","oldString":"alpah","newString":"x"}),
                &context,
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(miss.to_string().contains("Closest match(es)"));
    }
}
