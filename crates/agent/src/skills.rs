use std::sync::Arc;

use agent_core::{
    RunResolveContext, SkillReadRequest, SkillResource, SkillSnapshot, SkillToolBinding,
};
use agent_runtime::{RunError, ToolApprovalRequirement, ToolHandler, ToolResult};
use async_trait::async_trait;
use model_types::Tool;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::AgentError;

#[async_trait]
pub trait SkillProvider: Send + Sync {
    async fn resolve(&self, context: &RunResolveContext) -> Result<SkillSnapshot, AgentError>;
    async fn read(&self, request: SkillReadRequest) -> Result<SkillResource, AgentError>;
}

pub struct ReadSkillHandler {
    provider: Arc<dyn SkillProvider>,
    context: RunResolveContext,
}
impl ReadSkillHandler {
    pub fn new(provider: Arc<dyn SkillProvider>, context: RunResolveContext) -> Self {
        Self { provider, context }
    }
}
#[async_trait]
impl ToolHandler for ReadSkillHandler {
    fn name(&self) -> &str {
        "read_skill"
    }
    fn describe(&self, arguments: &Value) -> String {
        let id = string_arg(arguments, "id");
        if !id.is_empty() {
            return id;
        }
        string_arg(arguments, "path")
    }
    fn schema(&self) -> Tool {
        Tool {
            name: "read_skill".into(),
            description: Some(
                r#"Read a skill's body or resource file by skill id from <available_skills>.
- Body: id="<id>" (or path="<id>")
- Resource: path="<id>/references/file.md" or /scripts/... or /assets/...
- Optional project_id: search that project's skill dirs first, then plugins, then Home."#
                    .into(),
            ),
            parameters: json!({"type":"object","properties":{
                "id":{"type":"string","description":"Skill id from <available_skills><id> (relative path under a skill root)."},
                "path":{"type":"string","description":"Alias of id; may append /references/..., /scripts/..., or /assets/..."},
                "project_id":{"type":"string","description":"Optional project id. Project skills override plugin and Home skills with the same id."}
            }}),
        }
    }
    fn classification(&self) -> agent_core::ToolClassification {
        agent_core::ToolClassification {
            kind: agent_core::ToolKind::Read,
            access: vec![agent_core::ToolAccess::FilesystemRead],
            trust: agent_core::ToolTrust::TrustedLocal,
        }
    }
    async fn execute(
        &self,
        arguments: Value,
        _context: &agent_core::ToolContext,
        _cancellation: CancellationToken,
    ) -> Result<ToolResult, RunError> {
        let mut path = string_arg(&arguments, "id");
        if path.is_empty() {
            path = string_arg(&arguments, "path");
        }
        if path.is_empty() {
            return Err(RunError::Tool("id or path is required".into()));
        }
        if path.contains("..") {
            return Err(RunError::Tool("invalid path".into()));
        }
        let mut scope = self.context.clone();
        let project_id = string_arg(&arguments, "project_id");
        if !project_id.is_empty() {
            scope.project_id = project_id;
        }
        let resource = self
            .provider
            .read(SkillReadRequest { scope, path })
            .await
            .map_err(|error| match error {
                AgentError::Provider(message) => RunError::Tool(message),
                other => RunError::Tool(other.to_string()),
            })?;
        Ok(ToolResult {
            content: resource.content,
            parts: vec![],
            meta: Value::Null,
        })
    }
}

pub struct SkillToolHandler {
    binding: SkillToolBinding,
    inner: Arc<dyn ToolHandler>,
}
impl SkillToolHandler {
    pub fn new(binding: SkillToolBinding, inner: Arc<dyn ToolHandler>) -> Self {
        Self { binding, inner }
    }
}
#[async_trait]
impl ToolHandler for SkillToolHandler {
    fn name(&self) -> &str {
        &self.binding.tool_id
    }
    fn describe(&self, arguments: &Value) -> String {
        self.inner.describe(arguments)
    }
    fn schema(&self) -> Tool {
        Tool {
            name: self.binding.tool_id.clone(),
            description: Some(self.binding.tool_id.clone()),
            parameters: json!({"type":"object","properties":{}}),
        }
    }
    fn risk_high(&self) -> bool {
        matches!(self.binding.risk_level.as_str(), "high" | "external") || self.inner.risk_high()
    }
    fn approval_requirement(
        &self,
        arguments: &Value,
        context: &agent_core::ToolContext,
    ) -> Option<ToolApprovalRequirement> {
        self.inner.approval_requirement(arguments, context)
    }
    fn classification(&self) -> agent_core::ToolClassification {
        self.inner.classification()
    }
    async fn execute(
        &self,
        arguments: Value,
        context: &agent_core::ToolContext,
        cancellation: CancellationToken,
    ) -> Result<ToolResult, RunError> {
        self.inner.execute(arguments, context, cancellation).await
    }
}

fn string_arg(arguments: &Value, key: &str) -> String {
    arguments
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned()
}
