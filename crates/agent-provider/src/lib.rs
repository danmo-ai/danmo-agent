use std::sync::Arc;

use agent_catalog::Catalog;
use agent_core::SubmitRun;
use agent_runtime::{ChatProvider, RunError};
use agent_settings::{provider_resolve_options, ModelSettingsManager, ProviderSettings};
use async_trait::async_trait;
use danmo_agent::{AgentError, ProviderPreparation, RunProviderFactory};
use llm_client::{
    dialect::MaxTokensField, metadata::ProviderModelMetadata, AuthStyle, Credential, LlmClient,
    Resolver, RetryPolicy,
};
use llm_types::{ChatRequest, ChatResponse};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FrozenProvider {
    metadata: ProviderModelMetadata,
    connection: ProviderSettings,
}

#[async_trait]
pub trait SecretResolver: Send + Sync {
    async fn resolve(&self, scope: &str, secret_ref: &str) -> Result<String, AgentError>;
}

pub struct CatalogRunProviderFactory {
    catalog: Arc<Catalog>,
    settings: Arc<ModelSettingsManager>,
    secrets: Arc<dyn SecretResolver>,
    http: reqwest::Client,
}
impl CatalogRunProviderFactory {
    pub fn new(
        catalog: Arc<Catalog>,
        settings: Arc<ModelSettingsManager>,
        secrets: Arc<dyn SecretResolver>,
    ) -> Self {
        Self {
            catalog,
            settings,
            secrets,
            http: reqwest::Client::new(),
        }
    }
    pub fn with_http_client(mut self, http: reqwest::Client) -> Self {
        self.http = http;
        self
    }

    pub async fn fetch_models(
        &self,
        scope: &str,
        provider_id: &str,
    ) -> Result<Vec<String>, AgentError> {
        let scope = if scope.is_empty() { "default" } else { scope };
        let settings = self
            .settings
            .get(scope)
            .await
            .map_err(|error| AgentError::Provider(error.to_string()))?;
        let connection = settings
            .providers
            .get(provider_id)
            .cloned()
            .unwrap_or_default();
        let protocol = connection
            .protocol
            .clone()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| {
                match provider_id.to_ascii_lowercase().as_str() {
                    "anthropic" => "anthropic",
                    "google" | "gemini" => "gemini",
                    _ => "openai",
                }
                .to_string()
            });
        let base_url = match connection
            .base_url
            .clone()
            .filter(|value| !value.is_empty())
        {
            Some(value) => Some(value),
            None => self
                .catalog
                .provider_models(provider_id, false)
                .await
                .ok()
                .and_then(|document| find_provider_base_url(&document.value)),
        };
        let secret = match connection
            .secret_ref
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            Some(secret_ref) => Some(self.secrets.resolve(scope, secret_ref).await?),
            None => None,
        };
        fetch_remote_models_with_client(
            &self.http,
            &protocol,
            base_url.as_deref(),
            secret.as_deref(),
        )
        .await
    }
}

fn find_provider_base_url(value: &Value) -> Option<String> {
    if let Some(api) = value
        .get("api")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        return Some(api.to_string());
    }
    let models = value.get("models")?.as_object()?;
    for model in models.values() {
        let Some(api) = model.get("api").and_then(Value::as_object) else {
            continue;
        };
        for key in ["chat-completions", "responses", "messages"] {
            if let Some(url) = api
                .get(key)
                .and_then(|entry| entry.get("base_url"))
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
            {
                return Some(url.to_string());
            }
        }
        for entry in api.values() {
            if let Some(url) = entry
                .get("base_url")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
            {
                return Some(url.to_string());
            }
        }
    }
    None
}

pub async fn fetch_remote_models(
    protocol: &str,
    base_url: Option<&str>,
    api_key: Option<&str>,
) -> Result<Vec<String>, AgentError> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|error| AgentError::Provider(error.to_string()))?;
    fetch_remote_models_with_client(&client, protocol, base_url, api_key).await
}

pub async fn fetch_remote_models_with_client(
    client: &reqwest::Client,
    protocol: &str,
    base_url: Option<&str>,
    api_key: Option<&str>,
) -> Result<Vec<String>, AgentError> {
    let normalized = protocol.trim().to_ascii_lowercase().replace('-', "_");
    match normalized.as_str() {
        "mock" => Ok(vec!["mock-gpt-4".into(), "mock-claude".into()]),
        "anthropic" | "anthropic_messages" | "messages" => Err(AgentError::Provider(
            "Anthropic API does not expose a model list endpoint; configure models manually".into(),
        )),
        "openai"
        | "openai_chat"
        | "openai_chat_completions"
        | "chat_completions"
        | "chat-completions"
        | "completions"
        | "local"
        | "openai_responses"
        | "responses" => {
            let base = base_url
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or("https://api.openai.com/v1");
            let url = format!("{}/models", base.trim_end_matches('/'));
            let mut request = client
                .get(url)
                .header(reqwest::header::CONTENT_TYPE, "application/json");
            if let Some(api_key) = api_key.filter(|value| !value.is_empty()) {
                request =
                    request.header(reqwest::header::AUTHORIZATION, format!("Bearer {api_key}"));
            }
            let response = request.send().await.map_err(|error| {
                AgentError::Provider(format!("fetch models from remote: {error}"))
            })?;
            let status = response.status();
            let body = response.bytes().await.map_err(|error| {
                AgentError::Provider(format!("fetch models from remote: {error}"))
            })?;
            if !status.is_success() {
                return Err(AgentError::Provider(format!(
                    "fetch models from remote: http {}: {}",
                    status.as_u16(),
                    String::from_utf8_lossy(&body)
                )));
            }
            let value: Value = serde_json::from_slice(&body).map_err(|error| {
                AgentError::Provider(format!(
                    "fetch models from remote: parse models response: {error}"
                ))
            })?;
            Ok(value
                .get("data")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item.get("id").and_then(Value::as_str))
                        .filter(|id| !id.is_empty())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default())
        }
        _ => Err(AgentError::Provider(format!(
            "unsupported LLM protocol {protocol:?}"
        ))),
    }
}

#[async_trait]
impl RunProviderFactory for CatalogRunProviderFactory {
    async fn provider_for(
        &self,
        run: &SubmitRun,
        snapshot: Option<&Value>,
    ) -> Result<ProviderPreparation, AgentError> {
        let scope = if run.settings_scope.is_empty() {
            "default"
        } else {
            &run.settings_scope
        };
        let (mut resolved, connection) = if let Some(snapshot) = snapshot {
            let frozen: FrozenProvider = serde_json::from_value(snapshot.clone())
                .map_err(|error| AgentError::Provider(error.to_string()))?;
            let options = provider_resolve_options(frozen.connection.clone())
                .map_err(|error| AgentError::Provider(error.to_string()))?;
            let resolved = Resolver::builtin()
                .resolve_metadata(frozen.metadata, options)
                .map_err(|error| AgentError::Provider(error.to_string()))?;
            (resolved, frozen.connection)
        } else {
            let settings = self
                .settings
                .get(scope)
                .await
                .map_err(|error| AgentError::Provider(error.to_string()))?;
            let connection = settings
                .providers
                .get(&run.provider_id)
                .cloned()
                .unwrap_or_default();
            let options = provider_resolve_options(connection.clone())
                .map_err(|error| AgentError::Provider(error.to_string()))?;
            let resolved = self
                .catalog
                .resolve(&run.provider_id, &run.model_id, options)
                .await
                .map_err(|error| AgentError::Provider(error.to_string()))?;
            (resolved, connection)
        };
        if resolved.protocol == llm_client::Protocol::OpenAiChat {
            // Go Work always sends Chat Completions limits as max_tokens.
            resolved.dialect_spec.request.max_tokens_field = Some(MaxTokensField::MaxTokens);
        }
        let credential = match connection
            .secret_ref
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            Some(secret_ref) => {
                let secret = self.secrets.resolve(scope, secret_ref).await?;
                if secret.is_empty() {
                    return Err(AgentError::Provider(format!(
                        "secret resolver returned an empty credential for {secret_ref}"
                    )));
                }
                Some(credential(&secret, resolved.endpoint.auth_style))
            }
            None => None,
        };
        let snapshot = serde_json::to_value(FrozenProvider {
            metadata: resolved.metadata.clone(),
            connection: connection.clone(),
        })
        .map_err(|error| AgentError::Provider(error.to_string()))?;
        let mut builder = LlmClient::builder(resolved)
            .http_client(self.http.clone())
            .retry_policy(RetryPolicy::disabled());
        if let Some(credential) = credential {
            builder = builder.credential(credential);
        }
        let client = builder
            .build()
            .map_err(|error| AgentError::Provider(error.to_string()))?;
        Ok(ProviderPreparation {
            provider: Arc::new(LlmRunChatProvider { client }),
            snapshot: Some(snapshot),
        })
    }
}

struct LlmRunChatProvider {
    client: LlmClient,
}
#[async_trait]
impl ChatProvider for LlmRunChatProvider {
    async fn chat(
        &self,
        request: ChatRequest,
        cancellation: CancellationToken,
    ) -> Result<ChatResponse, RunError> {
        if cancellation.is_cancelled() {
            return Err(RunError::Cancelled);
        }
        self.client
            .chat_cancellable(request, &cancellation)
            .await
            .map_err(|error| {
                if cancellation.is_cancelled() {
                    RunError::Cancelled
                } else {
                    RunError::Llm(error.to_string())
                }
            })
    }
}

fn credential(secret: &str, style: AuthStyle) -> Credential {
    match style {
        AuthStyle::Bearer => Credential::bearer(secret),
        AuthStyle::XApiKey => Credential::x_api_key(secret),
        AuthStyle::XGoogApiKey => Credential::x_goog_api_key(secret),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::RunRecord;
    use agent_settings::{ConnectionPatch, MemoryModelSettingsStore};
    use agent_store::SqliteRunStore;
    use agent_tool_registry::ToolCatalog;
    use danmo_agent::EmbeddedAgent;
    use serde_json::json;
    use wiremock::{
        matchers::{header, method, path},
        Mock, MockServer, ResponseTemplate,
    };

    struct StaticSecrets;
    #[async_trait]
    impl SecretResolver for StaticSecrets {
        async fn resolve(&self, scope: &str, secret_ref: &str) -> Result<String, AgentError> {
            assert_eq!(scope, "tenant-a");
            assert_eq!(secret_ref, "secret/deepseek");
            Ok("resolved-secret".into())
        }
    }

    #[tokio::test]
    async fn catalog_factory_runs_with_settings_and_short_lived_secret() {
        let server = MockServer::start().await;
        let provider = json!({"id":"deepseek","name":"DeepSeek","env":[],"models":{"deepseek-chat":{
            "id":"deepseek-chat","name":"DeepSeek Chat","release_date":"2025-01-01",
            "modalities":{"input":["text"],"output":["text"]},
            "api":{"chat-completions":{"base_url":format!("{}/v1",server.uri())}},"recommended_api":"chat-completions"
        }}});
        Mock::given(method("GET"))
            .and(path("/providers/deepseek.json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(provider))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("authorization", "Bearer resolved-secret"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data":[{"id":"deepseek-reasoner"},{"id":"deepseek-chat"}]
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(header("authorization", "Bearer resolved-secret"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id":"c","choices":[{"message":{"content":"production-ok"},"finish_reason":"stop"}]
            })))
            .mount(&server)
            .await;
        let temp = tempfile::tempdir().unwrap();
        let catalog = Arc::new(
            Catalog::with_base_url(temp.path().join("catalog"), None, &server.uri()).unwrap(),
        );
        let settings = Arc::new(ModelSettingsManager::new(
            Arc::new(MemoryModelSettingsStore::default()),
            catalog.clone(),
        ));
        settings
            .configure_provider(
                "tenant-a",
                "deepseek",
                ConnectionPatch {
                    secret_ref: Some("secret/deepseek".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let factory =
            CatalogRunProviderFactory::new(catalog, settings.clone(), Arc::new(StaticSecrets));
        assert_eq!(
            factory.fetch_models("tenant-a", "deepseek").await.unwrap(),
            vec!["deepseek-reasoner", "deepseek-chat"]
        );
        let store = Arc::new(SqliteRunStore::in_memory().unwrap());
        let agent = EmbeddedAgent::new(
            store.clone(),
            Arc::new(factory),
            Arc::new(ToolCatalog::default()),
        );
        let result = agent
            .submit_and_wait(SubmitRun {
                command_id: "production-command".into(),
                external_session_id: "session-1".into(),
                external_turn_id: "turn-1".into(),
                agent_id: "agent-1".into(),
                provider_id: "deepseek".into(),
                model_id: "deepseek-chat".into(),
                settings_scope: "tenant-a".into(),
                goal: "hi".into(),
                max_steps: 5,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(result.status, "completed");
        assert_eq!(result.summary, "production-ok");
        let stored = store.get(&result.run_id).unwrap();
        assert!(!serde_json::to_string(&stored.request)
            .unwrap()
            .contains("resolved-secret"));

        settings
            .configure_provider(
                "tenant-a",
                "deepseek",
                ConnectionPatch {
                    secret_ref: Some("secret/changed".into()),
                    base_url: Some("http://127.0.0.1:1".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        store
            .create_run(&RunRecord {
                id: "run-frozen".into(),
                command_id: "frozen-command".into(),
                request: SubmitRun {
                    command_id: "frozen-command".into(),
                    ..stored.request.clone()
                },
                provider_snapshot: stored.provider_snapshot.clone(),
                status: "running".into(),
                result: None,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        store
            .append_turn_log("run-frozen", "user", &json!({"content":"hi"}))
            .unwrap();
        agent.resume("run-frozen").await.unwrap();
        let resumed = agent.wait_result("run-frozen").await.unwrap();
        assert_eq!(resumed.status, "completed");
        assert_eq!(resumed.summary, "production-ok");
    }

    #[tokio::test]
    async fn remote_model_discovery_uses_provider_list_endpoint_and_static_mock() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("authorization", "Bearer ui-secret"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [
                    {"id": "model-b"},
                    {"id": "model-a"},
                    {"id": ""}
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let models = fetch_remote_models(
            "openai",
            Some(&format!("{}/v1", server.uri())),
            Some("ui-secret"),
        )
        .await
        .unwrap();
        assert_eq!(models, vec!["model-b", "model-a"]);
        assert_eq!(
            fetch_remote_models("mock", None, None).await.unwrap(),
            vec!["mock-gpt-4", "mock-claude"]
        );
        assert!(fetch_remote_models("anthropic", None, None)
            .await
            .unwrap_err()
            .to_string()
            .contains("does not expose a model list endpoint"));
        assert!(fetch_remote_models("unknown", None, None)
            .await
            .unwrap_err()
            .to_string()
            .contains("unsupported LLM protocol"));
    }
}
