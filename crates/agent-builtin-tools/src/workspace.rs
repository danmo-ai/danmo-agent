use std::sync::Arc;

use agent_core::{ToolAccess, ToolContext, ToolKind, WorkspaceAccess};
use agent_runtime::{RunError, ToolHandler, ToolResult};
use agent_tool_registry::ToolDescriptor;
use async_trait::async_trait;
use model_types::Tool;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

struct WorkspaceListToolHandler;

#[async_trait]
impl ToolHandler for WorkspaceListToolHandler {
    fn name(&self) -> &str {
        "workspace_list"
    }

    fn describe(&self, _arguments: &Value) -> String {
        "list workspace directories".into()
    }

    fn schema(&self) -> Tool {
        Tool {
            name: self.name().into(),
            description: Some(
                "Lists configured workspace roots available to this session, including aliases, absolute paths and permissions. Does not enumerate files."
                    .into(),
            ),
            parameters: json!({"type":"object","properties":{},"additionalProperties":false}),
        }
    }

    async fn execute(
        &self,
        _arguments: Value,
        context: &ToolContext,
        _cancellation: CancellationToken,
    ) -> Result<ToolResult, RunError> {
        let workspace = context.require_workspace().map_err(RunError::Tool)?;
        let workspace = workspace.context();
        let mut roots = vec![root_json(
            "main",
            "main",
            &workspace.root,
            "Main directory and default working directory",
            WorkspaceAccess::ReadWrite,
            true,
        )];
        roots.extend(workspace.accessible_directories.iter().map(|directory| {
            root_json(
                &directory.id,
                &directory.alias,
                &directory.path,
                &directory.description,
                directory.access,
                false,
            )
        }));
        let content = roots
            .iter()
            .map(|root| {
                let mut line = format!(
                    "@{} — {} ({}{})",
                    root["alias"].as_str().unwrap_or_default(),
                    root["path"].as_str().unwrap_or_default(),
                    root["access"].as_str().unwrap_or_default(),
                    if root["default"].as_bool().unwrap_or(false) {
                        ", default"
                    } else {
                        ""
                    }
                );
                if !root["available"].as_bool().unwrap_or(false) {
                    line.push_str(", unavailable");
                }
                let description = root["description"].as_str().unwrap_or_default();
                if !description.is_empty() {
                    line.push_str(": ");
                    line.push_str(description);
                }
                line
            })
            .collect::<Vec<_>>()
            .join("\n");
        Ok(ToolResult {
            content,
            parts: vec![],
            meta: json!({"defaultRoot":"main","roots":roots}),
        })
    }
}

fn root_json(
    id: &str,
    alias: &str,
    path: &std::path::Path,
    description: &str,
    access: WorkspaceAccess,
    default: bool,
) -> Value {
    json!({
        "id": id,
        "alias": alias,
        "path": path.to_string_lossy(),
        "description": description,
        "access": access.as_str(),
        "default": default,
        "available": path.is_dir(),
    })
}

pub(crate) fn definitions() -> Vec<(ToolDescriptor, Arc<dyn ToolHandler>)> {
    vec![crate::tool_entry(
        Arc::new(WorkspaceListToolHandler),
        "List configured workspace roots and permissions",
        "low",
        ToolKind::Read,
        vec![ToolAccess::FilesystemRead],
    )]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestWorkspace;

    #[tokio::test]
    async fn lists_main_workspace_without_enumerating_files() {
        let temp = tempfile::tempdir().unwrap();
        let context = TestWorkspace::tool_context(temp.path(), "project-1", "turn-1");
        let result = WorkspaceListToolHandler
            .execute(json!({}), &context, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(result.meta["defaultRoot"], "main");
        assert_eq!(result.meta["roots"][0]["alias"], "main");
        assert_eq!(result.meta["roots"][0]["access"], "read_write");
        assert_eq!(result.meta["roots"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn lists_accessible_aliases_and_permissions() {
        let temp = tempfile::tempdir().unwrap();
        let docs = temp.path().join("docs");
        std::fs::create_dir_all(&docs).unwrap();
        let workspace: Arc<dyn agent_core::Workspace> = Arc::new(
            TestWorkspace::new(temp.path()).with_accessible_directories(vec![
                agent_core::WorkspaceDirectory {
                    id: "dir-docs".into(),
                    alias: "docs".into(),
                    path: docs,
                    access: WorkspaceAccess::ReadWrite,
                    ..Default::default()
                },
            ]),
        );
        let context = ToolContext {
            workspace: Some(workspace),
            ..Default::default()
        };
        let result = WorkspaceListToolHandler
            .execute(json!({}), &context, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(result.meta["roots"].as_array().unwrap().len(), 2);
        assert_eq!(result.meta["roots"][1]["alias"], "docs");
        assert_eq!(result.meta["roots"][1]["access"], "read_write");
        assert!(result.content.contains("@docs"));
    }
}
