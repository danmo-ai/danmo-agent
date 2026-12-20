use std::{path::Path, sync::Arc};

use agent_core::{ToolAccess, ToolContext, ToolKind};
use agent_runtime::{RunError, ToolHandler, ToolResult};
use agent_tool_registry::ToolDescriptor;
use async_trait::async_trait;
use model_types::Tool;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use walkdir::WalkDir;

use crate::files::FileToolState;

struct FileOpToolHandler {
    state: Arc<FileToolState>,
}
#[async_trait]
impl ToolHandler for FileOpToolHandler {
    fn name(&self) -> &str {
        "file_op"
    }
    fn describe(&self, arguments: &Value) -> String {
        let action = string_arg(arguments, "action");
        let path = string_arg(arguments, "path");
        match action.as_str() {
            "move" | "copy" => format!(
                "{action} {path} -> {}",
                string_arg(arguments, "destination")
            ),
            "delete" => format!("delete {path}"),
            _ => format!("file_op {path}"),
        }
    }
    fn schema(&self) -> Tool {
        Tool {
            name: "file_op".into(),
            description: Some("Moves, copies, or deletes a file or directory inside the project. Destinations never overwrite. Recursive directory deletion requires recursive=true.".into()),
            parameters: json!({"type":"object","properties":{
                "action":{"type":"string","enum":["move","copy","delete"]},
                "path":{"type":"string"},"destination":{"type":"string"},
                "recursive":{"type":"boolean","default":false}
            },"required":["action","path"]}),
        }
    }
    async fn execute(
        &self,
        arguments: Value,
        context: &ToolContext,
        _cancellation: CancellationToken,
    ) -> Result<ToolResult, RunError> {
        let action = string_arg(&arguments, "action");
        if action.is_empty() {
            return Err(RunError::Tool(
                "action is required (move | copy | delete)".into(),
            ));
        }
        let path = string_arg(&arguments, "path");
        if path.is_empty() {
            return Err(RunError::Tool("path is required".into()));
        }
        let workspace = context.require_workspace().map_err(RunError::Tool)?;
        let turn_id = context.turn_id.as_str();
        let root = workspace.context().root.clone();
        let source = workspace
            .resolve_path(&path, true)
            .map_err(RunError::Tool)?;
        if source == root {
            return Err(RunError::Tool(
                "refusing to operate on the project root".into(),
            ));
        }
        let metadata = std::fs::symlink_metadata(&source).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                RunError::Tool(format!(
                    "cannot {action} {path:?}: no such file or directory"
                ))
            } else {
                io_error(error)
            }
        })?;
        match action.as_str() {
            "move" | "copy" => {
                let destination_path = string_arg(&arguments, "destination");
                if destination_path.is_empty() {
                    return Err(RunError::Tool(
                        "destination is required for move/copy".into(),
                    ));
                }
                let destination = workspace
                    .resolve_path(&destination_path, true)
                    .map_err(RunError::Tool)?;
                if destination == root {
                    return Err(RunError::Tool(
                        "refusing to operate on the project root".into(),
                    ));
                }
                if std::fs::symlink_metadata(&destination).is_ok() {
                    return Err(RunError::Tool(format!(
                        "destination {destination_path:?} already exists — delete or move it first"
                    )));
                }
                if let Some(parent) = destination.parent() {
                    std::fs::create_dir_all(parent).map_err(io_error)?;
                }
                if action == "move" {
                    std::fs::rename(&source, &destination).map_err(io_error)?;
                    self.state.forget(turn_id, &source);
                    if destination.is_file() {
                        let data = std::fs::read(&destination).map_err(io_error)?;
                        self.state.note_read(turn_id, &destination, &data);
                    }
                    Ok(result(
                        format!("Moved {path:?} -> {destination_path:?}"),
                        json!({"path":path,"destination":destination_path,"op":"move"}),
                    ))
                } else if metadata.is_dir() {
                    match copy_directory(&source, &destination) {
                        Ok(count) => Ok(result(
                            format!(
                                "Copied directory {path:?} -> {destination_path:?} ({count} files)"
                            ),
                            json!({"path":path,"destination":destination_path,"op":"copy","files_copied":count}),
                        )),
                        Err(error) => {
                            let _ = std::fs::remove_dir_all(&destination);
                            Err(error)
                        }
                    }
                } else {
                    if metadata.file_type().is_symlink() {
                        return Err(RunError::Tool(format!(
                            "cannot copy symlink {path:?} — copy its target instead"
                        )));
                    }
                    std::fs::copy(&source, &destination).map_err(io_error)?;
                    let data = std::fs::read(&destination).map_err(io_error)?;
                    self.state.note_read(turn_id, &destination, &data);
                    Ok(result(
                        format!(
                            "Copied {path:?} -> {destination_path:?} ({} bytes)",
                            data.len()
                        ),
                        json!({"path":path,"destination":destination_path,"op":"copy","bytes_copied":data.len()}),
                    ))
                }
            }
            "delete" => {
                if metadata.file_type().is_symlink() {
                    return Err(RunError::Tool(format!(
                        "refusing to delete symlink {path:?} — delete its target instead"
                    )));
                }
                if metadata.is_dir() {
                    if !arguments
                        .get("recursive")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                    {
                        return Err(RunError::Tool(format!("cannot delete directory {path:?}: set recursive=true to delete it with its contents")));
                    }
                    std::fs::remove_dir_all(&source).map_err(io_error)?;
                    self.state.forget(turn_id, &source);
                    Ok(result(
                        format!("Deleted directory {path:?} (recursive)"),
                        json!({"path":path,"op":"delete","recursive":true}),
                    ))
                } else {
                    std::fs::remove_file(&source).map_err(io_error)?;
                    self.state.forget(turn_id, &source);
                    Ok(result(
                        format!("Deleted file {path:?}"),
                        json!({"path":path,"op":"delete"}),
                    ))
                }
            }
            _ => Err(RunError::Tool(format!(
                "unknown action {action:?} (move | copy | delete)"
            ))),
        }
    }
}

fn copy_directory(source: &Path, destination: &Path) -> Result<usize, RunError> {
    let mut count = 0;
    for entry in WalkDir::new(source).follow_links(false) {
        let entry = entry.map_err(|error| RunError::Tool(error.to_string()))?;
        let relative = entry
            .path()
            .strip_prefix(source)
            .map_err(|error| RunError::Tool(error.to_string()))?;
        let target = destination.join(relative);
        if entry.file_type().is_symlink() {
            return Err(RunError::Tool(format!(
                "cannot copy symlink {:?} inside directory",
                relative
            )));
        }
        if entry.file_type().is_dir() {
            std::fs::create_dir_all(&target).map_err(io_error)?;
        } else {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).map_err(io_error)?;
            }
            std::fs::copy(entry.path(), &target).map_err(io_error)?;
            count += 1;
        }
    }
    Ok(count)
}

fn result(content: String, meta: Value) -> ToolResult {
    ToolResult {
        content,
        parts: vec![],
        meta,
    }
}
fn string_arg(arguments: &Value, key: &str) -> String {
    arguments
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .into()
}
fn io_error(error: std::io::Error) -> RunError {
    RunError::Tool(error.to_string())
}

pub(crate) fn definitions(
    state: Arc<FileToolState>,
) -> Vec<(ToolDescriptor, Arc<dyn ToolHandler>)> {
    let handler: Arc<dyn ToolHandler> = Arc::new(FileOpToolHandler { state });
    vec![crate::tool_entry(
        handler,
        "Move, copy, or delete workspace files",
        "medium",
        ToolKind::Write,
        vec![ToolAccess::FilesystemRead, ToolAccess::FilesystemWrite],
    )]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestWorkspace;

    #[tokio::test]
    async fn move_copy_delete_and_symlink_rules_are_enforced() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.txt"), "alpha").unwrap();
        let context = TestWorkspace::tool_context(root.clone(), "project-1", "turn-op");
        let handler = FileOpToolHandler {
            state: Arc::new(FileToolState::default()),
        };
        handler
            .execute(
                json!({"action":"copy","path":"a.txt","destination":"dir/b.txt"}),
                &context,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("dir/b.txt")).unwrap(),
            "alpha"
        );
        assert!(handler
            .execute(
                json!({"action":"copy","path":"a.txt","destination":"dir/b.txt"}),
                &context,
                CancellationToken::new(),
            )
            .await
            .is_err());
        handler
            .execute(
                json!({"action":"move","path":"a.txt","destination":"moved.txt"}),
                &context,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(!root.join("a.txt").exists());
        assert_eq!(
            std::fs::read_to_string(root.join("moved.txt")).unwrap(),
            "alpha"
        );
        assert!(handler
            .execute(
                json!({"action":"delete","path":"dir"}),
                &context,
                CancellationToken::new()
            )
            .await
            .is_err());
        handler
            .execute(
                json!({"action":"delete","path":"dir","recursive":true}),
                &context,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(!root.join("dir").exists());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("moved.txt"), root.join("link")).unwrap();
            assert!(handler
                .execute(
                    json!({"action":"delete","path":"link"}),
                    &context,
                    CancellationToken::new(),
                )
                .await
                .is_err());
        }
    }
}
