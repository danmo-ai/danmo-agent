#![allow(clippy::result_large_err)] // tonic::Status is intentionally large and required by the generated service traits.

use std::{pin::Pin, sync::Arc, time::Duration};

use agent_catalog::Catalog;
use agent_proto::{
    catalog_service_server::{CatalogService, CatalogServiceServer},
    llm_service_server::{LlmService, LlmServiceServer},
    model_settings_service_server::{ModelSettingsService, ModelSettingsServiceServer},
    tool_bridge_server::{ToolBridge, ToolBridgeServer},
    tool_service_server::{ToolService, ToolServiceServer},
    CancelCallRequest, CancelCallResponse, ChatEvent, ChatRequest, ChatResponse,
    PrepareChatResponse, ProviderModelsRequest, ProviderModelsResponse, ResolveModelRequest,
    ResolveModelResponse,
};
use agent_settings::{
    ConnectionPatch, MemoryModelSettingsStore, ModelSettingsManager, ModelSettingsStore,
};
use agent_tool_registry::{ToolCatalog, ToolDescriptor};
use futures_util::StreamExt;
use llm_client::{
    metadata::NormalizedModelParameters, AuthStyle, Credential, DialectId, EndpointOverride,
    Error as LlmError, Protocol, ResolveOptions, ResolvedModel, RetryPolicy, Timeouts,
};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;
use tonic::{Request, Response, Status};

#[derive(Clone)]
pub struct AppState {
    pub catalog: Arc<Catalog>,
    pub http: reqwest::Client,
    pub calls: Arc<dashmap::DashMap<String, CancellationToken>>,
    pub settings: Arc<ModelSettingsManager>,
    pub tools: Arc<ToolCatalog>,
}
impl AppState {
    pub fn new(catalog: Catalog) -> Self {
        Self::with_settings_store(catalog, Arc::new(MemoryModelSettingsStore::default()))
    }
    pub fn with_settings_store(catalog: Catalog, store: Arc<dyn ModelSettingsStore>) -> Self {
        let catalog = Arc::new(catalog);
        let settings = Arc::new(ModelSettingsManager::new(store, catalog.clone()));
        Self {
            catalog,
            settings,
            tools: Arc::new(ToolCatalog::default()),
            http: reqwest::Client::new(),
            calls: Arc::new(dashmap::DashMap::new()),
        }
    }
    pub fn llm_service(self) -> LlmServiceServer<Self> {
        LlmServiceServer::new(self)
    }
    pub fn tool_service(self) -> ToolServiceServer<Self> {
        ToolServiceServer::new(self)
    }
    pub fn tool_bridge_service(self) -> ToolBridgeServer<Self> {
        ToolBridgeServer::new(self)
    }
    pub fn settings_service(self) -> ModelSettingsServiceServer<Self> {
        ModelSettingsServiceServer::new(self)
    }
    pub fn catalog_service(self) -> CatalogServiceServer<Self> {
        CatalogServiceServer::new(self)
    }
}

#[tonic::async_trait]
impl LlmService for AppState {
    async fn prepare_chat(
        &self,
        request: Request<ChatRequest>,
    ) -> Result<Response<PrepareChatResponse>, Status> {
        let request = request.into_inner();
        let prepared = self.prepare(&request).await?;
        Ok(Response::new(PrepareChatResponse {
            effective_json: json_string(&prepared.effective())?,
        }))
    }

    async fn chat(&self, request: Request<ChatRequest>) -> Result<Response<ChatResponse>, Status> {
        let request = request.into_inner();
        let (client, prepared) = match self.prepare_client(&request).await {
            Ok(value) => value,
            Err(error) => return Ok(Response::new(error_chat_response(error))),
        };
        let effective = prepared.effective();
        let call_id = call_id(&request);
        let token = CancellationToken::new();
        self.calls.insert(call_id.clone(), token.clone());
        let result = client
            .chat_cancellable(prepared.request.clone(), &token)
            .await;
        self.calls.remove(&call_id);
        match result {
            Ok(response) => {
                let effective_json = match response.effective.as_ref() {
                    Some(value) => json_string(value)?,
                    None => json_string(&effective)?,
                };
                Ok(Response::new(ChatResponse {
                    ok: true,
                    response_json: json_string(&response)?,
                    effective_json,
                    ..Default::default()
                }))
            }
            Err(error) => {
                let mut response = error_chat_response(error_parts(error));
                response.effective_json = json_string(&effective)?;
                Ok(Response::new(response))
            }
        }
    }

    type ChatStreamStream =
        Pin<Box<dyn futures_core::Stream<Item = Result<ChatEvent, Status>> + Send + 'static>>;
    async fn chat_stream(
        &self,
        request: Request<ChatRequest>,
    ) -> Result<Response<Self::ChatStreamStream>, Status> {
        let request = request.into_inner();
        let (client, prepared) = self
            .prepare_client(&request)
            .await
            .map_err(|error| Status::internal(error.message))?;
        let effective = prepared.effective();
        let effective_json = json_string(&effective)?;
        let call_id = call_id(&request);
        let token = CancellationToken::new();
        self.calls.insert(call_id.clone(), token.clone());
        let stream = client
            .chat_stream_cancellable(prepared.request.clone(), token.clone())
            .await
            .map_err(|error| Status::internal(error.to_string()))?;
        let (tx, rx) = mpsc::channel(32);
        let calls = self.calls.clone();
        tokio::spawn(async move {
            let _ = tx
                .send(Ok(ChatEvent {
                    effective_json,
                    ..Default::default()
                }))
                .await;
            tokio::pin!(stream);
            while let Some(item) = stream.next().await {
                let event = match item {
                    Ok(event) => {
                        let done = matches!(event, llm_client::ChatEvent::Finished(_));
                        ChatEvent {
                            event_json: serde_json::to_string(&event).unwrap_or_default(),
                            done,
                            ..Default::default()
                        }
                    }
                    Err(error) => {
                        let parts = error_parts(error);
                        ChatEvent {
                            error_kind: parts.kind,
                            error_message: parts.message,
                            http_status: parts.status,
                            error_body_json: parts.body,
                            done: true,
                            ..Default::default()
                        }
                    }
                };
                let done = event.done;
                if tx.send(Ok(event)).await.is_err() {
                    break;
                }
                if done {
                    break;
                }
            }
            calls.remove(&call_id);
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn cancel_call(
        &self,
        request: Request<CancelCallRequest>,
    ) -> Result<Response<CancelCallResponse>, Status> {
        let cancelled = self
            .calls
            .get(&request.into_inner().call_id)
            .map(|token| token.cancel())
            .is_some();
        Ok(Response::new(CancelCallResponse { cancelled }))
    }
}

#[tonic::async_trait]
impl CatalogService for AppState {
    async fn get_provider_models(
        &self,
        request: Request<ProviderModelsRequest>,
    ) -> Result<Response<ProviderModelsResponse>, Status> {
        let document = self
            .catalog
            .provider_models(&request.into_inner().provider_id, false)
            .await
            .map_err(status_catalog)?;
        Ok(Response::new(ProviderModelsResponse {
            provider_json: json_string(&document.value)?,
            stale: document.stale,
            retrieved_at: document.retrieved_at,
        }))
    }
    async fn refresh_provider_models(
        &self,
        request: Request<ProviderModelsRequest>,
    ) -> Result<Response<ProviderModelsResponse>, Status> {
        let document = self
            .catalog
            .provider_models(&request.into_inner().provider_id, true)
            .await
            .map_err(status_catalog)?;
        Ok(Response::new(ProviderModelsResponse {
            provider_json: json_string(&document.value)?,
            stale: document.stale,
            retrieved_at: document.retrieved_at,
        }))
    }
    async fn resolve_model(
        &self,
        request: Request<ResolveModelRequest>,
    ) -> Result<Response<ResolveModelResponse>, Status> {
        let request = request.into_inner();
        let options = resolve_options(
            &request.base_url,
            &request.protocol,
            &request.dialect,
            &request.upstream_model_id,
            &request.auth_style,
        )?;
        let resolved = self
            .catalog
            .resolve(&request.provider_id, &request.model_id, options)
            .await
            .map_err(status_catalog)?;
        Ok(Response::new(ResolveModelResponse {
            resolved_json: resolved_json(&resolved),
            parameters_json: parameters_json(&resolved.parameters)?,
        }))
    }
    async fn update_metadata(
        &self,
        request: Request<agent_proto::UpdateMetadataRequest>,
    ) -> Result<Response<agent_proto::UpdateMetadataResponse>, Status> {
        let report = self
            .catalog
            .update_metadata(request.into_inner().force)
            .await
            .map_err(status_catalog)?;
        Ok(Response::new(agent_proto::UpdateMetadataResponse {
            attempted: report.attempted,
            providers_updated: report.providers_updated,
            last_attempt_at: report.state.last_attempt_at.to_string(),
            last_success_at: report.state.last_success_at.to_string(),
            last_error: report.state.last_error,
        }))
    }
    async fn get_catalog_status(
        &self,
        _request: Request<agent_proto::Empty>,
    ) -> Result<Response<agent_proto::CatalogStatusResponse>, Status> {
        let status = self.catalog.status().map_err(status_catalog)?;
        Ok(Response::new(agent_proto::CatalogStatusResponse {
            last_attempt_at: status.state.last_attempt_at,
            last_success_at: status.state.last_success_at,
            last_error: status.state.last_error,
            provider_count: status.provider_count,
            update_running: status.update_running,
        }))
    }
}

#[tonic::async_trait]
impl ModelSettingsService for AppState {
    async fn get_model_settings(
        &self,
        request: Request<agent_proto::ModelSettingsRequest>,
    ) -> Result<Response<agent_proto::ModelSettingsResponse>, Status> {
        let settings = self
            .settings
            .get(&scope(&request.into_inner().scope))
            .await
            .map_err(status_settings)?;
        Ok(Response::new(agent_proto::ModelSettingsResponse {
            settings_json: json_string(&settings)?,
            ..Default::default()
        }))
    }
    async fn configure_provider(
        &self,
        request: Request<agent_proto::ConfigureProviderRequest>,
    ) -> Result<Response<agent_proto::ModelSettingsResponse>, Status> {
        let request = request.into_inner();
        let settings = self
            .settings
            .configure_provider(
                &scope(&request.scope),
                &request.provider_id,
                connection_patch(request.patch),
            )
            .await
            .map_err(status_settings)?;
        Ok(Response::new(agent_proto::ModelSettingsResponse {
            settings_json: json_string(&settings)?,
            ..Default::default()
        }))
    }
    async fn enable_model(
        &self,
        request: Request<agent_proto::EnableModelRequest>,
    ) -> Result<Response<agent_proto::ModelSettingsResponse>, Status> {
        let request = request.into_inner();
        let (resolved, settings) = self
            .settings
            .enable_model(
                &scope(&request.scope),
                &request.provider_id,
                &request.model_id,
                connection_patch(request.patch),
            )
            .await
            .map_err(status_settings)?;
        Ok(Response::new(agent_proto::ModelSettingsResponse {
            settings_json: json_string(&settings)?,
            resolved_json: resolved_json(&resolved),
            parameters_json: parameters_json(&resolved.parameters)?,
        }))
    }
    async fn disable_model(
        &self,
        request: Request<agent_proto::DisableModelRequest>,
    ) -> Result<Response<agent_proto::ModelSettingsResponse>, Status> {
        let request = request.into_inner();
        let settings = self
            .settings
            .disable_model(
                &scope(&request.scope),
                &request.provider_id,
                &request.model_id,
            )
            .await
            .map_err(status_settings)?;
        Ok(Response::new(agent_proto::ModelSettingsResponse {
            settings_json: json_string(&settings)?,
            ..Default::default()
        }))
    }
}

#[tonic::async_trait]
impl ToolBridge for AppState {
    type OpenStream = Pin<
        Box<
            dyn futures_core::Stream<Item = Result<agent_proto::ToolBridgeAgentMessage, Status>>
                + Send
                + 'static,
        >,
    >;

    async fn open(
        &self,
        request: Request<tonic::Streaming<agent_proto::ToolBridgeHostMessage>>,
    ) -> Result<Response<Self::OpenStream>, Status> {
        let receiver =
            agent_tool_registry::spawn_tool_bridge(self.tools.clone(), request.into_inner());
        let stream = ReceiverStream::new(receiver).map(Ok::<_, Status>);
        Ok(Response::new(Box::pin(stream)))
    }
}

#[tonic::async_trait]
impl ToolService for AppState {
    async fn register_tool(
        &self,
        request: Request<agent_proto::RegisterToolRequest>,
    ) -> Result<Response<agent_proto::ToolResponse>, Status> {
        let descriptor = request
            .into_inner()
            .descriptor
            .ok_or_else(|| Status::invalid_argument("descriptor is required"))?;
        let parameters: Value = serde_json::from_str(&descriptor.parameters_json)
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        let registered = self
            .tools
            .register(ToolDescriptor {
                id: descriptor.id,
                name: descriptor.name,
                description: descriptor.description,
                parameters,
                risk_level: descriptor.risk_level,
                kind: agent_core::ToolKind::parse(&descriptor.kind),
                access: descriptor
                    .access
                    .iter()
                    .filter_map(|value| agent_core::ToolAccess::parse(value))
                    .collect(),
                trust: agent_core::ToolTrust::parse(&descriptor.trust),
                executor_url: descriptor.executor_url,
                scope: descriptor.scope,
                version: descriptor.version,
                enabled: descriptor.enabled,
                source: if descriptor.source.is_empty() {
                    "external".into()
                } else {
                    descriptor.source
                },
            })
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        Ok(Response::new(agent_proto::ToolResponse {
            descriptor_json: json_string(&registered)?,
        }))
    }
    async fn list_tools(
        &self,
        request: Request<agent_proto::ListToolsRequest>,
    ) -> Result<Response<agent_proto::ToolListResponse>, Status> {
        let scope = request.into_inner().scope;
        let tools: Vec<_> = self
            .tools
            .list()
            .into_iter()
            .filter(|tool| scope.is_empty() || tool.scope == scope)
            .collect();
        Ok(Response::new(agent_proto::ToolListResponse {
            tools_json: json_string(&tools)?,
        }))
    }
    async fn unregister_tool(
        &self,
        request: Request<agent_proto::UnregisterToolRequest>,
    ) -> Result<Response<agent_proto::UnregisterToolResponse>, Status> {
        let removed = self
            .tools
            .unregister(&request.into_inner().id)
            .map_err(|error| Status::internal(error.to_string()))?;
        Ok(Response::new(agent_proto::UnregisterToolResponse {
            removed,
        }))
    }
}
fn scope(value: &str) -> String {
    if value.is_empty() {
        "default".into()
    } else {
        value.into()
    }
}
fn connection_patch(value: Option<agent_proto::ConnectionPatch>) -> ConnectionPatch {
    let value = value.unwrap_or_default();
    ConnectionPatch {
        base_url: value.base_url,
        secret_ref: value.secret_ref,
        protocol: value.protocol,
        dialect: value.dialect,
        upstream_model_id: value.upstream_model_id,
        auth_style: value.auth_style,
    }
}
fn status_settings(error: agent_settings::SettingsError) -> Status {
    Status::invalid_argument(error.to_string())
}
impl AppState {
    async fn prepare(&self, request: &ChatRequest) -> Result<llm_client::PreparedChat, Status> {
        let (client, prepared) = self
            .prepare_client(request)
            .await
            .map_err(|error| Status::internal(error.message))?;
        let _ = client;
        Ok(prepared)
    }
    async fn prepare_client(
        &self,
        request: &ChatRequest,
    ) -> Result<(llm_client::LlmClient, llm_client::PreparedChat), ErrorParts> {
        let options = resolve_options(
            &request.base_url,
            &request.protocol,
            &request.dialect,
            &request.upstream_model_id,
            &request.auth_style,
        )
        .map_err(|error| ErrorParts::new("invalid_request", error.to_string()))?;
        let resolved = self
            .catalog
            .resolve(&request.provider_id, &request.model_id, options)
            .await
            .map_err(|error| ErrorParts::new("catalog", error.to_string()))?;
        let chat_request: llm_client::ChatRequest = serde_json::from_str(&request.request_json)
            .map_err(|error| ErrorParts::new("invalid_request", error.to_string()))?;
        let prepared = llm_client::PreparedChat::new(resolved.clone(), chat_request)
            .map_err(ErrorParts::from_llm)?;
        let mut builder = llm_client::LlmClient::builder(resolved.clone())
            .http_client(self.http.clone())
            .retry_policy(RetryPolicy::disabled())
            .timeouts(timeouts(request.timeout_ms));
        if !request.credential.is_empty() {
            builder = builder.credential(credential(
                &request.credential,
                resolved.endpoint.auth_style,
            ));
        }
        let client = builder.build().map_err(ErrorParts::from_llm)?;
        Ok((client, prepared))
    }
}

fn resolve_options(
    base_url: &str,
    protocol: &str,
    dialect: &str,
    upstream_model_id: &str,
    auth_style: &str,
) -> Result<ResolveOptions, Status> {
    let protocol = parse_protocol(protocol)?;
    let dialect = parse_dialect(dialect, protocol)?;
    Ok(ResolveOptions {
        endpoint: EndpointOverride {
            base_url: if base_url.is_empty() {
                None
            } else {
                Some(
                    url::Url::parse(base_url)
                        .map_err(|error| Status::invalid_argument(error.to_string()))?,
                )
            },
            protocol,
            dialect,
            upstream_model_id: if upstream_model_id.is_empty() {
                None
            } else {
                Some(upstream_model_id.into())
            },
            auth_style: parse_auth_style(auth_style)?,
            ..Default::default()
        },
    })
}
fn parse_protocol(value: &str) -> Result<Option<Protocol>, Status> {
    match value {
        "" => Ok(None),
        "openai" | "openai_chat" | "chat-completions" | "completions" => {
            Ok(Some(Protocol::OpenAiChat))
        }
        "openai_responses" | "responses" => Ok(Some(Protocol::OpenAiResponses)),
        "anthropic" | "anthropic_messages" | "messages" => Ok(Some(Protocol::AnthropicMessages)),
        "gemini" | "generate-content" => Ok(Some(Protocol::GeminiGenerateContent)),
        other => Err(Status::invalid_argument(format!(
            "unsupported protocol {other}"
        ))),
    }
}
fn parse_dialect(value: &str, protocol: Option<Protocol>) -> Result<Option<DialectId>, Status> {
    if value.is_empty() {
        return Ok(None);
    }
    if value.contains('/') {
        return Ok(Some(DialectId::from(value)));
    }
    let protocol = protocol.unwrap_or(Protocol::OpenAiChat);
    let id = match (protocol, value) {
        (_, "standard") => format!("{}/standard", protocol.as_str()),
        (Protocol::OpenAiChat, "openai") => "openai_chat/standard".into(),
        (Protocol::OpenAiResponses, "openai") => "openai_responses/standard".into(),
        (Protocol::AnthropicMessages, "anthropic") => "anthropic_messages/standard".into(),
        (Protocol::GeminiGenerateContent, "gemini") => "gemini/standard".into(),
        (Protocol::OpenAiChat, _) => format!("openai_chat/{value}"),
        (Protocol::OpenAiResponses, _) => format!("openai_responses/{value}"),
        (Protocol::AnthropicMessages, _) => format!("anthropic_messages/{value}"),
        (Protocol::GeminiGenerateContent, _) => format!("gemini/{value}"),
    };
    Ok(Some(DialectId::new(id)))
}
fn parse_auth_style(value: &str) -> Result<Option<AuthStyle>, Status> {
    match value {
        "" => Ok(None),
        "bearer" => Ok(Some(AuthStyle::Bearer)),
        "x_api_key" => Ok(Some(AuthStyle::XApiKey)),
        "x_goog_api_key" => Ok(Some(AuthStyle::XGoogApiKey)),
        other => Err(Status::invalid_argument(format!(
            "unknown auth style {other}"
        ))),
    }
}
fn credential(secret: &str, style: AuthStyle) -> Credential {
    match style {
        AuthStyle::Bearer => Credential::bearer(secret),
        AuthStyle::XApiKey => Credential::x_api_key(secret),
        AuthStyle::XGoogApiKey => Credential::x_goog_api_key(secret),
    }
}
fn timeouts(timeout_ms: u64) -> Timeouts {
    let mut value = Timeouts::default();
    if timeout_ms > 0 {
        let duration = Duration::from_millis(timeout_ms);
        value.total = duration;
        value.ttfb = value.ttfb.min(duration);
        value.idle = value.idle.min(duration);
    }
    value
}
fn call_id(request: &ChatRequest) -> String {
    if request.call_id.is_empty() {
        uuid::Uuid::new_v4().to_string()
    } else {
        request.call_id.clone()
    }
}

#[derive(Debug, Default)]
struct ErrorParts {
    kind: String,
    message: String,
    status: u32,
    body: String,
    request_id: String,
    retry_after_ms: u64,
}
impl ErrorParts {
    fn new(kind: &str, message: String) -> Self {
        Self {
            kind: kind.into(),
            message,
            ..Default::default()
        }
    }
    fn from_llm(error: LlmError) -> Self {
        error_parts(error)
    }
}
fn error_parts(error: LlmError) -> ErrorParts {
    match error {
        LlmError::Http {
            status,
            message,
            request_id,
            retry_after,
            body,
            ..
        } => ErrorParts {
            kind: "http".into(),
            message,
            status: status.into(),
            body: body.to_string(),
            request_id: request_id.unwrap_or_default(),
            retry_after_ms: retry_after
                .map(|value| value.as_millis() as u64)
                .unwrap_or(0),
        },
        LlmError::Timeout { kind, duration } => ErrorParts::new(
            "timeout",
            format!("{kind} timeout after {}ms", duration.as_millis()),
        ),
        LlmError::Cancelled => ErrorParts::new("cancelled", "request was cancelled".into()),
        LlmError::Transport(error) => ErrorParts::new("transport", error.to_string()),
        other => ErrorParts::new("llm", other.to_string()),
    }
}
fn error_chat_response(error: ErrorParts) -> ChatResponse {
    ChatResponse {
        ok: false,
        error_kind: error.kind,
        error_message: error.message,
        http_status: error.status,
        error_body_json: error.body,
        request_id: error.request_id,
        retry_after_ms: error.retry_after_ms,
        ..Default::default()
    }
}
fn status_catalog(error: agent_catalog::CatalogError) -> Status {
    Status::unavailable(error.to_string())
}
fn json_string<T: serde::Serialize>(value: &T) -> Result<String, Status> {
    serde_json::to_string(value).map_err(|error| Status::internal(error.to_string()))
}
fn parameters_json(value: &NormalizedModelParameters) -> Result<String, Status> {
    json_string(value)
}
fn resolved_json(value: &ResolvedModel) -> String {
    json!({
        "provider_id": value.provider_id,
        "model_id": value.model_id,
        "upstream_model_id": value.upstream_model_id,
        "protocol": value.protocol,
        "dialect": value.dialect,
        "endpoint": {"base_url": value.endpoint.base_url, "path": value.endpoint.path, "auth_style": value.endpoint.auth_style},
        "trace": {
            "protocol_source": value.trace.protocol_source,
            "dialect_source": value.trace.dialect_source,
            "api_fallback": value.trace.api_fallback,
            "warnings": value.trace.warnings,
        },
    }).to_string()
}

pub async fn serve(
    state: AppState,
    address: std::net::SocketAddr,
) -> Result<(), Box<dyn std::error::Error>> {
    tonic::transport::Server::builder()
        .add_service(state.clone().llm_service())
        .add_service(state.clone().catalog_service())
        .add_service(state.clone().settings_service())
        .add_service(state.clone().tool_bridge_service())
        .add_service(state.tool_service())
        .serve(address)
        .await?;
    Ok(())
}

pub async fn serve_with_listener(
    state: AppState,
    listener: tokio::net::TcpListener,
) -> Result<(), Box<dyn std::error::Error>> {
    let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
    tonic::transport::Server::builder()
        .add_service(state.clone().llm_service())
        .add_service(state.clone().catalog_service())
        .add_service(state.clone().settings_service())
        .add_service(state.clone().tool_bridge_service())
        .add_service(state.tool_service())
        .serve_with_incoming(incoming)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use wiremock::{
        matchers::{body_partial_json, method, path},
        Mock, MockServer, ResponseTemplate,
    };

    #[tokio::test]
    async fn chat_uses_shared_preparation_and_returns_effective_parameters() {
        let server = MockServer::start().await;
        let provider = json!({"id":"deepseek","name":"DeepSeek","env":[],"models":{"deepseek-chat":{
            "id":"deepseek-chat","name":"DeepSeek Chat","release_date":"2025-01-01",
            "modalities":{"input":["text"],"output":["text"]},
            "capabilities":{"tools":{"supported":true},"reasoning":{"supported":true,"toggle":true,"effort":["low","high","max"]}},
            "api":{"chat-completions":{"base_url":format!("{}/v1",server.uri()),"compatibility":{"reasoning_field":"reasoning_content","max_tokens_field":"max_tokens"}}},"recommended_api":"chat-completions"
        }}});
        Mock::given(method("GET"))
            .and(path("/providers/deepseek.json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(provider))
            .mount(&server)
            .await;
        Mock::given(method("POST")).and(path("/v1/chat/completions")).and(body_partial_json(json!({"reasoning_effort":"high"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id":"c","choices":[{"message":{"content":"ok","reasoning_content":"done"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":1,"total_tokens":4}}))).mount(&server).await;
        let temp = tempfile::tempdir().unwrap();
        let state =
            AppState::new(Catalog::with_base_url(temp.path(), None, &server.uri()).unwrap());
        let request = ChatRequest {
            call_id: "call-1".into(), provider_id: "deepseek".into(), model_id: "deepseek-chat".into(),
            request_json: json!({"messages":[{"role":"user","content":[{"type":"text","text":"hi"}]}],"reasoning":{"enabled":true,"effort":"medium"}}).to_string(),
            credential: "secret".into(), ..Default::default()
        };
        let response = state
            .chat(Request::new(request))
            .await
            .unwrap()
            .into_inner();
        assert!(response.ok, "{}", response.error_message);
        let effective: Value = serde_json::from_str(&response.effective_json).unwrap();
        assert_eq!(effective["reasoning"]["effective"]["effort"], "high");
        let body: Value = serde_json::from_str(&response.response_json).unwrap();
        assert_eq!(body["content"], "ok");
        assert_eq!(body["usage"]["input_tokens"], 3);
    }

    #[tokio::test]
    async fn chat_stream_returns_effective_events_and_terminal_done() {
        let server = MockServer::start().await;
        let provider = json!({"id":"deepseek","name":"DeepSeek","env":[],"models":{"deepseek-chat":{
            "id":"deepseek-chat","name":"DeepSeek Chat","release_date":"2025-01-01",
            "modalities":{"input":["text"],"output":["text"]},
            "capabilities":{"tools":{"supported":true},"reasoning":{"supported":true}},
            "api":{"chat-completions":{"base_url":format!("{}/v1",server.uri())}},"recommended_api":"chat-completions"
        }}});
        Mock::given(method("GET"))
            .and(path("/providers/deepseek.json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(provider))
            .mount(&server)
            .await;
        let sse = concat!(
            "data: {\"id\":\"s\",\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n",
            "data: {\"choices\":[{\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":2,\"completion_tokens\":1,\"total_tokens\":3}}\n\n",
            "data: [DONE]\n\n"
        );
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse),
            )
            .mount(&server)
            .await;
        let temp = tempfile::tempdir().unwrap();
        let state =
            AppState::new(Catalog::with_base_url(temp.path(), None, &server.uri()).unwrap());
        let response = state
            .chat_stream(Request::new(ChatRequest {
                call_id: "stream-1".into(),
                provider_id: "deepseek".into(),
                model_id: "deepseek-chat".into(),
                request_json:
                    json!({"messages":[{"role":"user","content":[{"type":"text","text":"hi"}]}]})
                        .to_string(),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        tokio::pin!(response);
        let mut events = vec![];
        while let Some(event) = response.next().await {
            events.push(event.unwrap());
        }
        assert!(!events[0].effective_json.is_empty());
        assert!(events
            .iter()
            .any(|event| event.event_json.contains("text_delta")));
        assert!(events.iter().any(|event| event.done), "{events:?}");
        assert!(state.calls.is_empty());
    }

    #[tokio::test]
    async fn settings_rpc_enables_only_after_resolution_and_can_disable() {
        let server = MockServer::start().await;
        let provider = json!({"id":"deepseek","name":"DeepSeek","env":[],"models":{"deepseek-chat":{
            "id":"deepseek-chat","name":"DeepSeek Chat","release_date":"2025-01-01",
            "modalities":{"input":["text"],"output":["text"]},
            "capabilities":{"reasoning":{"supported":true}},
            "api":{"chat-completions":{"base_url":format!("{}/v1",server.uri())}},"recommended_api":"chat-completions"
        }}});
        Mock::given(method("GET"))
            .and(path("/providers/deepseek.json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(provider))
            .mount(&server)
            .await;
        let temp = tempfile::tempdir().unwrap();
        let state =
            AppState::new(Catalog::with_base_url(temp.path(), None, &server.uri()).unwrap());
        let configured = state
            .configure_provider(Request::new(agent_proto::ConfigureProviderRequest {
                scope: "default".into(),
                provider_id: "deepseek".into(),
                patch: Some(agent_proto::ConnectionPatch {
                    secret_ref: Some("secret/deepseek".into()),
                    dialect: Some("deepseek".into()),
                    ..Default::default()
                }),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(configured.settings_json.contains("secret/deepseek"));
        let enabled = state
            .enable_model(Request::new(agent_proto::EnableModelRequest {
                scope: "default".into(),
                provider_id: "deepseek".into(),
                model_id: "deepseek-chat".into(),
                patch: None,
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(enabled.settings_json.contains("deepseek/deepseek-chat"));
        assert!(enabled.resolved_json.contains("openai_chat/deepseek"));
        let disabled = state
            .disable_model(Request::new(agent_proto::DisableModelRequest {
                scope: "default".into(),
                provider_id: "deepseek".into(),
                model_id: "deepseek-chat".into(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(!disabled.settings_json.contains("deepseek/deepseek-chat"));
    }

    #[tokio::test]
    async fn tool_service_registers_lists_and_unregisters() {
        let temp = tempfile::tempdir().unwrap();
        let state =
            AppState::new(Catalog::with_base_url(temp.path(), None, "http://localhost:1").unwrap());
        let registered = state
            .register_tool(Request::new(agent_proto::RegisterToolRequest {
                descriptor: Some(agent_proto::ToolDescriptor {
                    id: "table_query".into(),
                    name: "table_query".into(),
                    description: "Query table".into(),
                    parameters_json: "{\"type\":\"object\"}".into(),
                    risk_level: "low".into(),
                    kind: "read".into(),
                    access: vec!["external_state".into()],
                    trust: "verified_remote".into(),
                    executor_url: "http://localhost:7801/tools/table_query".into(),
                    scope: "project".into(),
                    version: 1,
                    enabled: true,
                    source: "external".into(),
                }),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(registered.descriptor_json.contains("table_query"));
        assert!(registered.descriptor_json.contains("\"kind\":\"read\""));
        assert!(registered
            .descriptor_json
            .contains("\"trust\":\"verified_remote\""));
        let listed = state
            .list_tools(Request::new(agent_proto::ListToolsRequest {
                scope: "project".into(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(listed.tools_json.contains("table_query"));
        let removed = state
            .unregister_tool(Request::new(agent_proto::UnregisterToolRequest {
                id: "table_query".into(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(removed.removed);
    }

    #[tokio::test]
    async fn tool_bridge_bidi_stream_registers_executes_and_cleans_up() {
        let temp = tempfile::tempdir().unwrap();
        let state =
            AppState::new(Catalog::with_base_url(temp.path(), None, "http://localhost:1").unwrap());
        let tools = state.tools.clone();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let server_state = state.clone();
        tokio::spawn(async move {
            let _ = serve(server_state, address).await;
        });
        tokio::time::sleep(Duration::from_millis(80)).await;
        let mut client =
            agent_proto::tool_bridge_client::ToolBridgeClient::connect(format!("http://{address}"))
                .await
                .unwrap();
        let (host_tx, host_rx) = mpsc::channel(16);
        let inbound = ReceiverStream::new(host_rx);
        let response = client.open(inbound).await.unwrap();
        let mut outbound = response.into_inner();
        host_tx
            .send(agent_proto::ToolBridgeHostMessage {
                kind: Some(agent_proto::tool_bridge_host_message::Kind::Register(
                    agent_proto::ToolBridgeRegister {
                        descriptor: Some(agent_proto::ToolDescriptor {
                            id: "bridge_echo".into(),
                            name: "bridge_echo".into(),
                            description: "Bridge echo".into(),
                            parameters_json: "{\"type\":\"object\"}".into(),
                            risk_level: "low".into(),
                            executor_url: String::new(),
                            scope: "project".into(),
                            version: 1,
                            enabled: true,
                            source: "external".into(),
                            kind: "read".into(),
                            access: vec!["external_state".into()],
                            trust: "verified_remote".into(),
                        }),
                    },
                )),
            })
            .await
            .unwrap();
        let registered = outbound.next().await.unwrap().unwrap();
        match registered.kind.unwrap() {
            agent_proto::tool_bridge_agent_message::Kind::Registered(registered) => {
                assert_eq!(registered.tool_id, "bridge_echo");
            }
            other => panic!("unexpected message: {other:?}"),
        }
        let handler = tools.handler("bridge_echo").unwrap();
        let call = tokio::spawn(async move {
            handler
                .execute(
                    json!({"echo":"hi"}),
                    &agent_core::ToolContext::default(),
                    CancellationToken::new(),
                )
                .await
        });
        let tool_call = outbound.next().await.unwrap().unwrap();
        let call_id = match tool_call.kind.unwrap() {
            agent_proto::tool_bridge_agent_message::Kind::ToolCall(call) => {
                assert_eq!(call.tool_id, "bridge_echo");
                call.call_id
            }
            other => panic!("unexpected message: {other:?}"),
        };
        host_tx
            .send(agent_proto::ToolBridgeHostMessage {
                kind: Some(agent_proto::tool_bridge_host_message::Kind::Result(
                    agent_proto::ToolBridgeResult {
                        call_id,
                        result: Some(agent_proto::ToolExecutionResult {
                            content: "echoed".into(),
                            parts_json: String::new(),
                            error: String::new(),
                            meta_json: String::new(),
                        }),
                    },
                )),
            })
            .await
            .unwrap();
        assert_eq!(call.await.unwrap().unwrap().content, "echoed");
        drop(host_tx);
        for _ in 0..100 {
            if tools.get("bridge_echo").is_err() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(tools.get("bridge_echo").is_err());
    }
}
