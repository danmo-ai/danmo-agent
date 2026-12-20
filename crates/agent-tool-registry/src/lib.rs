mod bridge;
pub use bridge::*;

use std::{
    collections::BTreeMap,
    sync::{Arc, RwLock},
};

use agent_runtime::{RunError, ToolHandler, ToolResult};
use async_trait::async_trait;
use model_types::Tool;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDescriptor {
    pub id: String,
    pub name: String,
    pub description: String,
    pub parameters: Value,
    pub risk_level: String,
    #[serde(default)]
    pub kind: agent_core::ToolKind,
    #[serde(default)]
    pub access: Vec<agent_core::ToolAccess>,
    #[serde(default)]
    pub trust: agent_core::ToolTrust,
    pub executor_url: String,
    #[serde(default)]
    pub scope: String,
    #[serde(default = "default_version")]
    pub version: u64,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default = "default_source")]
    pub source: String,
}
impl ToolDescriptor {
    pub fn classification(&self) -> agent_core::ToolClassification {
        agent_core::ToolClassification {
            kind: self.kind,
            access: self.access.clone(),
            trust: self.trust,
        }
    }
}

fn default_source() -> String {
    "external".into()
}
fn default_version() -> u64 {
    1
}
fn default_enabled() -> bool {
    true
}

#[derive(Debug, thiserror::Error)]
pub enum ToolCatalogError {
    #[error("invalid tool descriptor: {0}")]
    Invalid(String),
    #[error("tool not found: {0}")]
    NotFound(String),
    #[error("tool already registered: {0}")]
    Conflict(String),
}

#[derive(Default)]
pub struct ToolCatalog {
    tools: RwLock<BTreeMap<String, ToolDescriptor>>,
    handlers: RwLock<BTreeMap<String, Arc<dyn ToolHandler>>>,
}
impl ToolCatalog {
    pub fn register(&self, descriptor: ToolDescriptor) -> Result<ToolDescriptor, ToolCatalogError> {
        if descriptor.id.is_empty() || descriptor.name.is_empty() {
            return Err(ToolCatalogError::Invalid("id and name are required".into()));
        }
        if descriptor.executor_url.is_empty() {
            return Err(ToolCatalogError::Invalid("executor_url is required".into()));
        }
        if !descriptor.parameters.is_object() {
            return Err(ToolCatalogError::Invalid(
                "parameters must be a JSON object".into(),
            ));
        }
        let mut tools = self.tools.write().expect("tool catalog lock");
        if tools.contains_key(&descriptor.id) {
            return Err(ToolCatalogError::Conflict(descriptor.id));
        }
        tools.insert(descriptor.id.clone(), descriptor.clone());
        Ok(descriptor)
    }
    pub fn unregister(&self, id: &str) -> Result<bool, ToolCatalogError> {
        let removed = self
            .tools
            .write()
            .expect("tool catalog lock")
            .remove(id)
            .is_some();
        self.handlers.write().expect("tool handler lock").remove(id);
        Ok(removed)
    }
    pub fn list(&self) -> Vec<ToolDescriptor> {
        self.tools
            .read()
            .expect("tool catalog lock")
            .values()
            .cloned()
            .collect()
    }
    pub fn get(&self, id: &str) -> Result<ToolDescriptor, ToolCatalogError> {
        self.tools
            .read()
            .expect("tool catalog lock")
            .get(id)
            .cloned()
            .ok_or_else(|| ToolCatalogError::NotFound(id.into()))
    }
    pub fn register_handler(
        &self,
        descriptor: ToolDescriptor,
        handler: Arc<dyn ToolHandler>,
    ) -> Result<ToolDescriptor, ToolCatalogError> {
        let registered = self.register(descriptor)?;
        self.handlers
            .write()
            .expect("tool handler lock")
            .insert(registered.id.clone(), handler);
        Ok(registered)
    }
    pub fn handler(&self, id: &str) -> Result<Arc<dyn ToolHandler>, ToolCatalogError> {
        let descriptor = self.get(id)?;
        if !descriptor.enabled {
            return Err(ToolCatalogError::NotFound(id.into()));
        }
        if let Some(handler) = self.handlers.read().expect("tool handler lock").get(id) {
            return Ok(handler.clone());
        }
        Ok(Arc::new(ExternalToolHandler {
            descriptor,
            http: reqwest::Client::new(),
        }))
    }
}

pub struct ExternalToolHandler {
    descriptor: ToolDescriptor,
    http: reqwest::Client,
}
#[async_trait]
impl ToolHandler for ExternalToolHandler {
    fn name(&self) -> &str {
        &self.descriptor.name
    }
    fn describe(&self, _arguments: &Value) -> String {
        self.descriptor.description.clone()
    }
    fn schema(&self) -> Tool {
        Tool {
            name: self.descriptor.name.clone(),
            description: Some(self.descriptor.description.clone()),
            parameters: self.descriptor.parameters.clone(),
        }
    }
    fn risk_high(&self) -> bool {
        self.descriptor.risk_level == "high" || self.descriptor.risk_level == "external"
    }
    fn classification(&self) -> agent_core::ToolClassification {
        self.descriptor.classification()
    }
    async fn execute(
        &self,
        arguments: Value,
        context: &agent_core::ToolContext,
        cancellation: CancellationToken,
    ) -> Result<ToolResult, RunError> {
        let request = self.http.post(&self.descriptor.executor_url)
            .json(&json!({"tool":self.descriptor.name,"arguments":arguments,"version":self.descriptor.version,"context":context.bridge_context()}));
        let response = tokio::select! {
            _ = cancellation.cancelled() => return Err(RunError::Cancelled),
            result = request.send() => result.map_err(|error| RunError::Tool(error.to_string()))?,
        };
        if !response.status().is_success() {
            return Err(RunError::Tool(format!(
                "tool executor HTTP {}",
                response.status()
            )));
        }
        let body: Value = response
            .json()
            .await
            .map_err(|error| RunError::Tool(error.to_string()))?;
        if let Some(error) = body.get("error").and_then(Value::as_str) {
            if !error.is_empty() {
                return Err(RunError::Tool(error.into()));
            }
        }
        Ok(ToolResult {
            content: body
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .into(),
            parts: vec![],
            meta: body.get("meta").cloned().unwrap_or(Value::Null),
        })
    }
}

pub struct GrpcToolHandler {
    descriptor: ToolDescriptor,
    client: agent_proto::tool_executor_client::ToolExecutorClient<tonic::transport::Channel>,
}
impl GrpcToolHandler {
    pub async fn connect(descriptor: ToolDescriptor) -> Result<Self, ToolCatalogError> {
        let channel = if let Some(path) = descriptor.executor_url.strip_prefix("unix://") {
            #[cfg(unix)]
            {
                let path = path.to_string();
                tonic::transport::Endpoint::from_static("http://localhost")
                    .connect_with_connector(tower::service_fn(move |_| {
                        let path = path.clone();
                        async move {
                            tokio::net::UnixStream::connect(path)
                                .await
                                .map(hyper_util::rt::TokioIo::new)
                        }
                    }))
                    .await
                    .map_err(|error| ToolCatalogError::Invalid(error.to_string()))?
            }
            #[cfg(not(unix))]
            {
                let _ = path;
                return Err(ToolCatalogError::Invalid(
                    "unix:// tool executor URLs are not supported on this platform".into(),
                ));
            }
        } else {
            tonic::transport::Channel::from_shared(descriptor.executor_url.clone())
                .map_err(|error| ToolCatalogError::Invalid(error.to_string()))?
                .connect()
                .await
                .map_err(|error| ToolCatalogError::Invalid(error.to_string()))?
        };
        Ok(Self {
            descriptor,
            client: agent_proto::tool_executor_client::ToolExecutorClient::new(channel),
        })
    }
}
#[async_trait]
impl ToolHandler for GrpcToolHandler {
    fn name(&self) -> &str {
        &self.descriptor.name
    }
    fn describe(&self, _arguments: &Value) -> String {
        self.descriptor.description.clone()
    }
    fn schema(&self) -> Tool {
        Tool {
            name: self.descriptor.name.clone(),
            description: Some(self.descriptor.description.clone()),
            parameters: self.descriptor.parameters.clone(),
        }
    }
    fn risk_high(&self) -> bool {
        self.descriptor.risk_level == "high" || self.descriptor.risk_level == "external"
    }
    fn classification(&self) -> agent_core::ToolClassification {
        self.descriptor.classification()
    }
    async fn execute(
        &self,
        arguments: Value,
        context: &agent_core::ToolContext,
        cancellation: CancellationToken,
    ) -> Result<ToolResult, RunError> {
        let call_id = if context.call_id.is_empty() {
            uuid::Uuid::new_v4().to_string()
        } else {
            context.call_id.clone()
        };
        let request = agent_proto::ToolExecutionRequest {
            call_id: call_id.clone(),
            tool_id: self.descriptor.id.clone(),
            arguments_json: arguments.to_string(),
            context_json: context.bridge_context().to_string(),
            idempotency_key: call_id,
        };
        let mut client = self.client.clone();
        let response = tokio::select! {
            _ = cancellation.cancelled() => return Err(RunError::Cancelled),
            result = client.execute(request) => result.map_err(|error| RunError::Tool(error.to_string()))?,
        };
        let result = response.into_inner();
        if !result.error.is_empty() {
            return Err(RunError::Tool(result.error));
        }
        let parts = if result.parts_json.is_empty() {
            vec![]
        } else {
            serde_json::from_str(&result.parts_json)
                .map_err(|error| RunError::Tool(error.to_string()))?
        };
        let meta = if result.meta_json.is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&result.meta_json)
                .map_err(|error| RunError::Tool(error.to_string()))?
        };
        Ok(ToolResult {
            content: result.content,
            parts,
            meta,
        })
    }
}

impl ToolCatalog {
    pub async fn grpc_handler(&self, id: &str) -> Result<Arc<dyn ToolHandler>, ToolCatalogError> {
        let descriptor = self.get(id)?;
        if !descriptor.enabled {
            return Err(ToolCatalogError::NotFound(id.into()));
        }
        Ok(Arc::new(GrpcToolHandler::connect(descriptor).await?))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };

    #[tokio::test]
    async fn registers_and_executes_external_table_tool() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/tools/table_query"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"content":"rows"})))
            .mount(&server)
            .await;
        let catalog = ToolCatalog::default();
        catalog
            .register(ToolDescriptor {
                id: "table_query".into(),
                name: "table_query".into(),
                description: "Query table".into(),
                parameters: json!({"type":"object"}),
                risk_level: "low".into(),
                kind: agent_core::ToolKind::Read,
                access: vec![agent_core::ToolAccess::ExternalState],
                trust: agent_core::ToolTrust::VerifiedRemote,
                executor_url: format!("{}/tools/table_query", server.uri()),
                scope: "project".into(),
                version: 1,
                enabled: true,
                source: "external".into(),
            })
            .unwrap();
        let handler = catalog.handler("table_query").unwrap();
        let result = handler
            .execute(
                json!({"table":"notes"}),
                &agent_core::ToolContext::default(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(result.content, "rows");
        assert_eq!(catalog.list().len(), 1);
    }

    struct EchoExecutor;
    #[tonic::async_trait]
    impl agent_proto::tool_executor_server::ToolExecutor for EchoExecutor {
        async fn execute(
            &self,
            request: tonic::Request<agent_proto::ToolExecutionRequest>,
        ) -> Result<tonic::Response<agent_proto::ToolExecutionResult>, tonic::Status> {
            let request = request.into_inner();
            Ok(tonic::Response::new(agent_proto::ToolExecutionResult {
                content: format!("{}:{}", request.tool_id, request.arguments_json),
                parts_json: String::new(),
                error: String::new(),
                meta_json: String::new(),
            }))
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn grpc_tool_executor_over_uds() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("tools.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let incoming = tokio_stream::wrappers::UnixListenerStream::new(listener);
        tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(agent_proto::tool_executor_server::ToolExecutorServer::new(
                    EchoExecutor,
                ))
                .serve_with_incoming(incoming)
                .await
                .unwrap();
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let catalog = ToolCatalog::default();
        catalog
            .register(ToolDescriptor {
                id: "table_query".into(),
                name: "table_query".into(),
                description: "Query table".into(),
                parameters: json!({"type":"object"}),
                risk_level: "low".into(),
                kind: agent_core::ToolKind::Read,
                access: vec![agent_core::ToolAccess::ExternalState],
                trust: agent_core::ToolTrust::VerifiedRemote,
                executor_url: format!("unix://{}", socket.display()),
                scope: "project".into(),
                version: 1,
                enabled: true,
                source: "external".into(),
            })
            .unwrap();
        let handler = catalog.grpc_handler("table_query").await.unwrap();
        let result = handler
            .execute(
                json!({"table":"notes"}),
                &agent_core::ToolContext::default(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(result.content, "table_query:{\"table\":\"notes\"}");
    }

    #[test]
    fn duplicate_registration_is_rejected_and_unregister_removes_tool() {
        let catalog = ToolCatalog::default();
        let descriptor = ToolDescriptor {
            id: "builtin_like".into(),
            name: "builtin_like".into(),
            description: "Builtin-like tool".into(),
            parameters: json!({"type":"object"}),
            risk_level: "low".into(),
            kind: agent_core::ToolKind::Read,
            access: vec![],
            trust: agent_core::ToolTrust::TrustedLocal,
            executor_url: "local://builtin_like".into(),
            scope: String::new(),
            version: 1,
            enabled: true,
            source: "builtin".into(),
        };
        catalog.register(descriptor.clone()).unwrap();
        let error = catalog.register(descriptor).unwrap_err();
        assert!(matches!(error, ToolCatalogError::Conflict(id) if id == "builtin_like"));
        assert!(catalog.unregister("builtin_like").unwrap());
        assert!(catalog.get("builtin_like").is_err());
        assert!(catalog.handler("builtin_like").is_err());
    }
}
