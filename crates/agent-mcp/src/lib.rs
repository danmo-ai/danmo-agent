mod transport;
pub use transport::{connect_mcp_session, McpSession, McpTransportConfig};

use std::sync::Arc;

use agent_core::ToolContext;
use agent_runtime::{RunError, ToolHandler, ToolResult};
use agent_tool_registry::{ToolCatalog, ToolCatalogError, ToolDescriptor};
use async_trait::async_trait;
use llm_types::Tool;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

pub const CODE_GRAPH_SERVER_ID: &str = "codegraph";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct McpTool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub risk_level: String,
}

#[async_trait]
pub trait McpClient: Send + Sync {
    async fn list_tools(&self) -> Result<Vec<McpTool>, RunError>;
    async fn call_tool(
        &self,
        name: &str,
        arguments: Value,
        context: &ToolContext,
        cancellation: CancellationToken,
    ) -> Result<ToolResult, RunError>;
}

pub fn sanitize_mcp_name(value: &str) -> String {
    let lower = value.trim().to_lowercase();
    let mut out = String::new();
    let mut last_underscore = false;
    for ch in lower.chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            out.push(ch);
            last_underscore = false;
        } else if !last_underscore {
            out.push('_');
            last_underscore = true;
        }
    }
    let trimmed = out.trim_matches('_');
    trimmed.chars().take(48).collect()
}

pub fn exposed_tool_name(server_name: &str, tool_name: &str) -> String {
    let slug = sanitize_mcp_name(server_name);
    let slug = if slug.is_empty() {
        "server".into()
    } else {
        slug
    };
    let tool = sanitize_mcp_name(tool_name);
    format!("mcp_{slug}_{tool}")
}

pub struct McpToolHandler {
    server_id: String,
    server_name: String,
    exposed_name: String,
    tool: McpTool,
    description: String,
    risk_level: String,
    client: Arc<dyn McpClient>,
}

impl McpToolHandler {
    pub fn new(
        server_id: &str,
        server_name: &str,
        tool: McpTool,
        client: Arc<dyn McpClient>,
    ) -> Self {
        let exposed_name = exposed_tool_name(server_name, &tool.name);
        let description = if tool.description.trim().is_empty() {
            format!("MCP tool {} from {}", tool.name, server_name)
        } else {
            format!("[MCP:{server_name}] {}", tool.description)
        };
        let risk_level = if tool.risk_level.trim().is_empty() {
            "external".into()
        } else {
            tool.risk_level.clone()
        };
        Self {
            server_id: server_id.into(),
            server_name: server_name.into(),
            exposed_name,
            tool,
            description,
            risk_level,
            client,
        }
    }
}

#[async_trait]
impl ToolHandler for McpToolHandler {
    fn name(&self) -> &str {
        &self.exposed_name
    }
    fn describe(&self, arguments: &Value) -> String {
        let keys: Vec<String> = arguments
            .as_object()
            .map(|object| {
                object
                    .keys()
                    .filter(|key| !key.starts_with("__"))
                    .take(4)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        if keys.is_empty() {
            self.exposed_name.clone()
        } else {
            format!("{}({})", self.exposed_name, keys.join(", "))
        }
    }
    fn schema(&self) -> Tool {
        Tool {
            name: self.exposed_name.clone(),
            description: Some(self.description.clone()),
            parameters: if self.tool.input_schema.is_object() {
                self.tool.input_schema.clone()
            } else {
                json!({"type":"object","properties":{}})
            },
        }
    }
    fn risk_high(&self) -> bool {
        self.risk_level == "high" || self.risk_level == "external"
    }
    fn classification(&self) -> agent_core::ToolClassification {
        agent_core::ToolClassification {
            kind: agent_core::ToolKind::External,
            access: vec![
                agent_core::ToolAccess::NetworkRead,
                agent_core::ToolAccess::NetworkWrite,
                agent_core::ToolAccess::ExternalState,
            ],
            trust: agent_core::ToolTrust::Untrusted,
        }
    }
    async fn execute(
        &self,
        arguments: Value,
        context: &ToolContext,
        cancellation: CancellationToken,
    ) -> Result<ToolResult, RunError> {
        let mut args = sanitize_args(&arguments);
        if self.server_id == CODE_GRAPH_SERVER_ID {
            let has_path = args
                .get("projectPath")
                .and_then(Value::as_str)
                .is_some_and(|value| !value.trim().is_empty());
            if !has_path {
                if let Some(root) = context
                    .workspace
                    .as_ref()
                    .map(|workspace| workspace.context().root.to_string_lossy().into_owned())
                {
                    if !root.trim().is_empty() {
                        if let Some(object) = args.as_object_mut() {
                            object.insert("projectPath".into(), Value::String(root));
                        }
                    }
                }
            }
        }
        let mut result = self
            .client
            .call_tool(&self.tool.name, args, context, cancellation)
            .await?;
        if !result.meta.is_object() {
            result.meta = json!({});
        }
        if let Some(meta) = result.meta.as_object_mut() {
            meta.insert("mcp_server".into(), Value::String(self.server_id.clone()));
            meta.insert("mcp_tool".into(), Value::String(self.tool.name.clone()));
        }
        let _ = &self.server_name;
        Ok(result)
    }
}

fn sanitize_args(value: &Value) -> Value {
    let Some(object) = value.as_object() else {
        return value.clone();
    };
    Value::Object(
        object
            .iter()
            .filter(|(key, _)| !key.starts_with("__"))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    )
}

pub fn tool_definitions(
    server_id: &str,
    server_name: &str,
    client: Arc<dyn McpClient>,
    tools: Vec<McpTool>,
) -> Vec<(ToolDescriptor, Arc<dyn ToolHandler>)> {
    let mut definitions = Vec::with_capacity(tools.len());
    for tool in tools {
        let handler: Arc<dyn ToolHandler> = Arc::new(McpToolHandler::new(
            server_id,
            server_name,
            tool.clone(),
            client.clone(),
        ));
        let name = handler.name().to_owned();
        let parameters = if tool.input_schema.is_object() {
            tool.input_schema.clone()
        } else {
            json!({"type":"object","properties":{}})
        };
        let descriptor = ToolDescriptor {
            id: name.clone(),
            name: name.clone(),
            description: handler.schema().description.unwrap_or_default(),
            parameters,
            risk_level: "external".into(),
            kind: agent_core::ToolKind::External,
            access: vec![
                agent_core::ToolAccess::NetworkRead,
                agent_core::ToolAccess::NetworkWrite,
                agent_core::ToolAccess::ExternalState,
            ],
            trust: agent_core::ToolTrust::Untrusted,
            executor_url: format!("mcp://{server_id}/{}", tool.name),
            scope: String::new(),
            version: 1,
            enabled: true,
            source: "mcp".into(),
        };
        definitions.push((descriptor, handler));
    }
    definitions
}

pub fn sync_server(
    catalog: &ToolCatalog,
    server_id: &str,
    server_name: &str,
    client: Arc<dyn McpClient>,
    tools: Vec<McpTool>,
) -> Result<Vec<String>, ToolCatalogError> {
    let definitions = tool_definitions(server_id, server_name, client, tools);
    for (descriptor, _) in &definitions {
        if catalog.get(&descriptor.id).is_ok() {
            return Err(ToolCatalogError::Conflict(descriptor.id.clone()));
        }
    }
    let mut ids = Vec::with_capacity(definitions.len());
    for (descriptor, handler) in definitions {
        match catalog.register_handler(descriptor, handler) {
            Ok(registered) => ids.push(registered.id),
            Err(error) => {
                for id in &ids {
                    let _ = catalog.unregister(id);
                }
                return Err(error);
            }
        }
    }
    Ok(ids)
}

pub fn unregister_tools(
    catalog: &ToolCatalog,
    tool_ids: &[String],
) -> Result<usize, ToolCatalogError> {
    let mut removed = 0;
    for id in tool_ids {
        if catalog.unregister(id)? {
            removed += 1;
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct MockMcp;
    #[async_trait]
    impl McpClient for MockMcp {
        async fn list_tools(&self) -> Result<Vec<McpTool>, RunError> {
            Ok(vec![McpTool {
                name: "search".into(),
                description: "Search".into(),
                input_schema: json!({"type":"object"}),
                risk_level: "external".into(),
            }])
        }
        async fn call_tool(
            &self,
            name: &str,
            arguments: Value,
            _context: &ToolContext,
            _cancellation: CancellationToken,
        ) -> Result<ToolResult, RunError> {
            Ok(ToolResult {
                content: format!("{name}:{arguments}"),
                parts: vec![],
                meta: Value::Null,
            })
        }
    }

    #[test]
    fn exposed_names_match_go_sanitization() {
        assert_eq!(
            exposed_tool_name("My Server!", "do.thing"),
            "mcp_my_server_do_thing"
        );
        assert_eq!(sanitize_mcp_name("  __A__B__  "), "a_b");
        assert_eq!(exposed_tool_name("", "echo"), "mcp_server_echo");
    }

    #[tokio::test]
    async fn mcp_tools_register_into_unified_catalog_and_execute() {
        let catalog = ToolCatalog::default();
        let client = Arc::new(MockMcp);
        let tools = client.list_tools().await.unwrap();
        let ids = sync_server(&catalog, "docs", "Docs Server", client.clone(), tools).unwrap();
        assert_eq!(ids, vec!["mcp_docs_server_search"]);
        let handler = catalog.handler("mcp_docs_server_search").unwrap();
        let result = handler
            .execute(
                json!({"q":"rust"}),
                &ToolContext::default(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(result.content, r#"search:{"q":"rust"}"#);
        assert_eq!(result.meta["mcp_server"], "docs");
        assert_eq!(result.meta["mcp_tool"], "search");
        let duplicate = sync_server(
            &catalog,
            "docs",
            "Docs Server",
            client.clone(),
            vec![McpTool {
                name: "search".into(),
                ..Default::default()
            }],
        )
        .unwrap_err();
        assert!(matches!(duplicate, ToolCatalogError::Conflict(_)));
        assert_eq!(unregister_tools(&catalog, &ids).unwrap(), 1);
        assert!(catalog.handler("mcp_docs_server_search").is_err());
    }
}
