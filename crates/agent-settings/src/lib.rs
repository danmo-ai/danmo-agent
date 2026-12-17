use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use agent_catalog::{Catalog, CatalogError};
use async_trait::async_trait;
use llm_client::{AuthStyle, EndpointOverride, Protocol, ResolveOptions, ResolvedModel};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSettings {
    pub version: u32,
    pub providers: BTreeMap<String, ProviderSettings>,
    pub enabled_models: BTreeSet<String>,
}
impl ModelSettings {
    pub fn key(provider_id: &str, model_id: &str) -> String {
        format!("{provider_id}/{model_id}")
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderSettings {
    pub base_url: Option<String>,
    pub secret_ref: Option<String>,
    pub protocol: Option<String>,
    pub dialect: Option<String>,
    pub upstream_model_id: Option<String>,
    pub auth_style: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ConnectionPatch {
    pub base_url: Option<String>,
    pub secret_ref: Option<String>,
    pub protocol: Option<String>,
    pub dialect: Option<String>,
    pub upstream_model_id: Option<String>,
    pub auth_style: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("invalid settings scope: {0}")]
    InvalidScope(String),
    #[error("settings IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("settings JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Catalog(#[from] CatalogError),
    #[error(transparent)]
    Llm(#[from] llm_client::Error),
    #[error("invalid endpoint URL: {0}")]
    Url(#[from] url::ParseError),
    #[error("invalid model binding: {0}")]
    InvalidBinding(String),
}

#[async_trait]
pub trait ModelSettingsStore: Send + Sync {
    async fn load(&self, scope: &str) -> Result<ModelSettings, SettingsError>;
    async fn save(&self, scope: &str, settings: &ModelSettings) -> Result<(), SettingsError>;
}

pub struct FileModelSettingsStore {
    root: PathBuf,
}
impl FileModelSettingsStore {
    pub fn new(root: impl Into<PathBuf>) -> Result<Self, SettingsError> {
        let root = root.into();
        std::fs::create_dir_all(&root)?;
        Ok(Self { root })
    }
    fn path(&self, scope: &str) -> Result<PathBuf, SettingsError> {
        validate_scope(scope)?;
        Ok(self.root.join(format!("{scope}.json")))
    }
}
#[async_trait]
impl ModelSettingsStore for FileModelSettingsStore {
    async fn load(&self, scope: &str) -> Result<ModelSettings, SettingsError> {
        let path = self.path(scope)?;
        if !path.exists() {
            return Ok(ModelSettings {
                version: 1,
                ..Default::default()
            });
        }
        Ok(serde_json::from_slice(&std::fs::read(path)?)?)
    }
    async fn save(&self, scope: &str, settings: &ModelSettings) -> Result<(), SettingsError> {
        let path = self.path(scope)?;
        atomic_write(&path, &serde_json::to_vec_pretty(settings)?)
    }
}

#[derive(Default)]
pub struct MemoryModelSettingsStore {
    values: std::sync::RwLock<BTreeMap<String, ModelSettings>>,
}
#[async_trait]
impl ModelSettingsStore for MemoryModelSettingsStore {
    async fn load(&self, scope: &str) -> Result<ModelSettings, SettingsError> {
        Ok(self
            .values
            .read()
            .expect("memory settings lock")
            .get(scope)
            .cloned()
            .unwrap_or(ModelSettings {
                version: 1,
                ..Default::default()
            }))
    }
    async fn save(&self, scope: &str, settings: &ModelSettings) -> Result<(), SettingsError> {
        self.values
            .write()
            .expect("memory settings lock")
            .insert(scope.into(), settings.clone());
        Ok(())
    }
}
pub struct ModelSettingsManager {
    store: Arc<dyn ModelSettingsStore>,
    catalog: Arc<Catalog>,
}
impl ModelSettingsManager {
    pub fn new(store: Arc<dyn ModelSettingsStore>, catalog: Arc<Catalog>) -> Self {
        Self { store, catalog }
    }
    pub async fn get(&self, scope: &str) -> Result<ModelSettings, SettingsError> {
        validate_scope(scope)?;
        self.store.load(scope).await
    }
    pub async fn configure_provider(
        &self,
        scope: &str,
        provider_id: &str,
        patch: ConnectionPatch,
    ) -> Result<ModelSettings, SettingsError> {
        validate_scope(scope)?;
        validate_provider(provider_id)?;
        let mut settings = self.store.load(scope).await?;
        let current = settings.providers.entry(provider_id.into()).or_default();
        resolve_options(current.clone(), patch.clone())?;
        apply_patch(current, patch);
        self.store.save(scope, &settings).await?;
        Ok(settings)
    }
    pub async fn enable_model(
        &self,
        scope: &str,
        provider_id: &str,
        model_id: &str,
        patch: ConnectionPatch,
    ) -> Result<(ResolvedModel, ModelSettings), SettingsError> {
        validate_scope(scope)?;
        validate_provider(provider_id)?;
        if model_id.is_empty() {
            return Err(SettingsError::InvalidScope("empty model id".into()));
        }
        let settings = self.store.load(scope).await?;
        let mut connection = settings
            .providers
            .get(provider_id)
            .cloned()
            .unwrap_or_default();
        apply_patch(&mut connection, patch.clone());
        let options = resolve_options(connection.clone(), patch)?;
        let resolved = self.catalog.resolve(provider_id, model_id, options).await?;
        let mut settings = settings;
        settings.providers.insert(provider_id.into(), connection);
        settings
            .enabled_models
            .insert(ModelSettings::key(provider_id, model_id));
        self.store.save(scope, &settings).await?;
        Ok((resolved, settings))
    }
    pub async fn disable_model(
        &self,
        scope: &str,
        provider_id: &str,
        model_id: &str,
    ) -> Result<ModelSettings, SettingsError> {
        validate_scope(scope)?;
        validate_provider(provider_id)?;
        if model_id.is_empty() {
            return Err(SettingsError::InvalidScope("empty model id".into()));
        }
        let mut settings = self.store.load(scope).await?;
        settings
            .enabled_models
            .remove(&ModelSettings::key(provider_id, model_id));
        self.store.save(scope, &settings).await?;
        Ok(settings)
    }
}

fn apply_patch(current: &mut ProviderSettings, patch: ConnectionPatch) {
    if patch.base_url.is_some() {
        current.base_url = patch.base_url;
    }
    if patch.secret_ref.is_some() {
        current.secret_ref = patch.secret_ref;
    }
    if patch.protocol.is_some() {
        current.protocol = patch.protocol;
    }
    if patch.dialect.is_some() {
        current.dialect = patch.dialect;
    }
    if patch.upstream_model_id.is_some() {
        current.upstream_model_id = patch.upstream_model_id;
    }
    if patch.auth_style.is_some() {
        current.auth_style = patch.auth_style;
    }
}
pub fn provider_resolve_options(
    current: ProviderSettings,
) -> Result<ResolveOptions, SettingsError> {
    resolve_options(current, ConnectionPatch::default())
}
fn resolve_options(
    current: ProviderSettings,
    patch: ConnectionPatch,
) -> Result<ResolveOptions, SettingsError> {
    let mut merged = current;
    apply_patch(&mut merged, patch);
    let protocol = parse_protocol(merged.protocol.as_deref())?;
    let dialect = parse_dialect(merged.dialect.as_deref(), protocol);
    Ok(ResolveOptions {
        endpoint: EndpointOverride {
            base_url: merged
                .base_url
                .filter(|value| !value.is_empty())
                .map(|value| url::Url::parse(&value))
                .transpose()?,
            protocol,
            dialect,
            upstream_model_id: merged.upstream_model_id,
            auth_style: parse_auth_style(merged.auth_style.as_deref())?,
            path: None,
        },
    })
}
fn parse_protocol(value: Option<&str>) -> Result<Option<Protocol>, SettingsError> {
    match value {
        None | Some("") => Ok(None),
        Some("openai" | "openai_chat" | "chat-completions") => Ok(Some(Protocol::OpenAiChat)),
        Some("openai_responses" | "responses") => Ok(Some(Protocol::OpenAiResponses)),
        Some("anthropic" | "anthropic_messages" | "messages") => {
            Ok(Some(Protocol::AnthropicMessages))
        }
        Some("gemini" | "generate-content") => Ok(Some(Protocol::GeminiGenerateContent)),
        Some(other) => Err(SettingsError::InvalidBinding(format!(
            "unsupported protocol {other}"
        ))),
    }
}
fn parse_dialect(value: Option<&str>, protocol: Option<Protocol>) -> Option<llm_client::DialectId> {
    let value = value.filter(|value| !value.is_empty())?;
    if value.contains('/') {
        return Some(llm_client::DialectId::from(value));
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
    Some(llm_client::DialectId::new(id))
}
fn parse_auth_style(value: Option<&str>) -> Result<Option<AuthStyle>, SettingsError> {
    match value {
        None | Some("") => Ok(None),
        Some("bearer") => Ok(Some(AuthStyle::Bearer)),
        Some("x_api_key") => Ok(Some(AuthStyle::XApiKey)),
        Some("x_goog_api_key") => Ok(Some(AuthStyle::XGoogApiKey)),
        Some(other) => Err(SettingsError::InvalidBinding(format!(
            "unknown auth style {other}"
        ))),
    }
}
fn validate_scope(scope: &str) -> Result<(), SettingsError> {
    if scope.is_empty()
        || !scope
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(SettingsError::InvalidScope(scope.into()));
    }
    Ok(())
}
fn validate_provider(provider_id: &str) -> Result<(), SettingsError> {
    if provider_id.is_empty()
        || !provider_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(SettingsError::InvalidScope(provider_id.into()));
    }
    Ok(())
}
fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), SettingsError> {
    let temp = path.with_file_name(format!(".settings.{}.tmp", uuid::Uuid::new_v4()));
    std::fs::write(&temp, bytes)?;
    std::fs::rename(temp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };

    #[tokio::test]
    async fn file_store_is_the_only_settings_writer() {
        let temp = tempfile::tempdir().unwrap();
        let store = FileModelSettingsStore::new(temp.path()).unwrap();
        let mut settings = ModelSettings {
            version: 1,
            ..Default::default()
        };
        settings.providers.insert(
            "deepseek".into(),
            ProviderSettings {
                secret_ref: Some("secret/deepseek".into()),
                ..Default::default()
            },
        );
        store.save("default", &settings).await.unwrap();
        let loaded = store.load("default").await.unwrap();
        assert_eq!(
            loaded.providers["deepseek"].secret_ref.as_deref(),
            Some("secret/deepseek")
        );
        assert!(!std::fs::read_to_string(temp.path().join("default.json"))
            .unwrap()
            .contains("actual-api-key"));
    }

    #[tokio::test]
    async fn enable_resolves_before_saving_and_catalog_is_not_mutated() {
        let server = MockServer::start().await;
        let provider = json!({"id":"deepseek","name":"DeepSeek","models":{"deepseek-chat":{
            "id":"deepseek-chat","name":"DeepSeek Chat","release_date":"2025-01-01",
            "modalities":{"input":["text"],"output":["text"]},
            "capabilities":{"reasoning":{"supported":true}},
            "api":{"chat-completions":{"base_url":format!("{}/v1",server.uri())}},"recommended_api":"chat-completions"
        }}});
        Mock::given(method("GET"))
            .and(path("/providers/deepseek.json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(&provider))
            .mount(&server)
            .await;
        let temp = tempfile::tempdir().unwrap();
        let catalog = Arc::new(
            Catalog::with_base_url(temp.path().join("catalog"), None, &server.uri()).unwrap(),
        );
        let store = Arc::new(FileModelSettingsStore::new(temp.path().join("settings")).unwrap());
        let manager = ModelSettingsManager::new(store.clone(), catalog);
        manager
            .configure_provider(
                "default",
                "deepseek",
                ConnectionPatch {
                    secret_ref: Some("secret/deepseek".into()),
                    dialect: Some("deepseek".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let before = serde_json::to_string(&provider).unwrap();
        let (resolved, settings) = manager
            .enable_model(
                "default",
                "deepseek",
                "deepseek-chat",
                ConnectionPatch::default(),
            )
            .await
            .unwrap();
        assert_eq!(resolved.dialect.as_str(), "openai_chat/deepseek");
        assert_eq!(
            settings.providers["deepseek"].secret_ref.as_deref(),
            Some("secret/deepseek")
        );
        assert!(settings.enabled_models.contains("deepseek/deepseek-chat"));
        assert_eq!(serde_json::to_string(&provider).unwrap(), before);
        assert!(store
            .load("default")
            .await
            .unwrap()
            .enabled_models
            .contains("deepseek/deepseek-chat"));
    }

    #[tokio::test]
    async fn manager_rejects_invalid_scope_for_every_store_backend() {
        let temp = tempfile::tempdir().unwrap();
        let catalog = Arc::new(
            Catalog::with_base_url(temp.path().join("catalog"), None, "http://localhost:1")
                .unwrap(),
        );
        let manager =
            ModelSettingsManager::new(Arc::new(MemoryModelSettingsStore::default()), catalog);
        assert!(matches!(
            manager.get("../invalid").await,
            Err(SettingsError::InvalidScope(_))
        ));
        assert!(matches!(
            manager
                .configure_provider("../invalid", "deepseek", ConnectionPatch::default())
                .await,
            Err(SettingsError::InvalidScope(_))
        ));
        assert!(matches!(
            manager
                .disable_model("../invalid", "deepseek", "deepseek-chat")
                .await,
            Err(SettingsError::InvalidScope(_))
        ));
    }
    #[tokio::test]
    async fn invalid_provider_binding_is_rejected_before_save() {
        let temp = tempfile::tempdir().unwrap();
        let store = FileModelSettingsStore::new(temp.path()).unwrap();
        let catalog = Arc::new(
            Catalog::with_base_url(temp.path().join("catalog"), None, "http://localhost:1")
                .unwrap(),
        );
        let manager = ModelSettingsManager::new(Arc::new(store), catalog);
        let error = manager
            .configure_provider(
                "default",
                "deepseek",
                ConnectionPatch {
                    protocol: Some("not-a-protocol".into()),
                    ..Default::default()
                },
            )
            .await;
        assert!(error.is_err());
    }

    #[tokio::test]
    async fn failed_enable_does_not_save_an_empty_model() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/providers/deepseek.json"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let temp = tempfile::tempdir().unwrap();
        let catalog = Arc::new(
            Catalog::with_base_url(temp.path().join("catalog"), None, &server.uri()).unwrap(),
        );
        let store = Arc::new(FileModelSettingsStore::new(temp.path().join("settings")).unwrap());
        let manager = ModelSettingsManager::new(store.clone(), catalog);
        assert!(manager
            .enable_model("default", "deepseek", "missing", ConnectionPatch::default())
            .await
            .is_err());
        assert!(store
            .load("default")
            .await
            .unwrap()
            .enabled_models
            .is_empty());
    }
}
