use std::sync::Arc;

use agent_runtime::{RunError, ToolApprovalRequirement, ToolHandler, ToolResult};
use async_trait::async_trait;
use model_types::Tool;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// Applies the registered ToolDescriptor classification to a catalog handler.
/// Execution context is supplied by the runtime directly, never through arguments.
pub struct DescriptorToolHandler {
    inner: Arc<dyn ToolHandler>,
    classification: agent_core::ToolClassification,
}
impl DescriptorToolHandler {
    pub fn new(
        inner: Arc<dyn ToolHandler>,
        classification: agent_core::ToolClassification,
    ) -> Self {
        Self {
            inner,
            classification,
        }
    }
}
#[async_trait]
impl ToolHandler for DescriptorToolHandler {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn describe(&self, arguments: &Value) -> String {
        self.inner.describe(arguments)
    }
    fn schema(&self) -> Tool {
        self.inner.schema()
    }
    fn risk_high(&self) -> bool {
        self.inner.risk_high()
    }
    fn approval_requirement(
        &self,
        arguments: &Value,
        context: &agent_core::ToolContext,
    ) -> Option<ToolApprovalRequirement> {
        self.inner.approval_requirement(arguments, context)
    }
    fn classification(&self) -> agent_core::ToolClassification {
        self.classification.clone()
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
