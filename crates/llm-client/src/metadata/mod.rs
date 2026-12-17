//! Source-neutral model metadata and pluggable metadata adapters.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{
    error::{Error, Result},
    request::Effort,
};

mod models_dev;
mod parameters;

pub use models_dev::{ModelsDevV2Adapter, ModelsDevV2Input};
pub use parameters::{
    ModelParameterSources, NormalizedModelParameters, NormalizedReasoningParameters,
    ParameterSource, DEFAULT_CONTEXT_WINDOW, DEFAULT_MAX_OUTPUT_TOKENS, DEFAULT_REASONING_EFFORT,
    DEFAULT_REASONING_EFFORTS,
};

pub type JsonMap = Map<String, Value>;

/// Converts any upstream metadata format into the resolver's neutral metadata.
/// Implement this trait for a local catalog, database row, or another model
/// metadata specification. No network operation belongs in an adapter.
pub trait MetadataAdapter {
    type Source;
    fn adapt(&self, source: Self::Source) -> Result<ProviderModelMetadata>;
}

#[derive(Debug, Clone, Default)]
pub struct IdentityAdapter;
impl MetadataAdapter for IdentityAdapter {
    type Source = ProviderModelMetadata;
    fn adapt(&self, source: Self::Source) -> Result<ProviderModelMetadata> {
        Ok(source)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderModelMetadata {
    pub provider: ProviderMetadata,
    pub model: ModelMetadata,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderMetadata {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub npm: Option<String>,
    #[serde(default)]
    pub api: Option<String>,
    #[serde(default)]
    pub env: Vec<String>,
    #[serde(default)]
    pub extra: JsonMap,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelMetadata {
    pub id: String,
    #[serde(default)]
    pub canonical_id: Option<String>,
    #[serde(default)]
    pub name: String,
    pub release_date: String,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub modalities: Modalities,
    #[serde(default)]
    pub capabilities: Capabilities,
    #[serde(default)]
    pub limit: Option<ModelLimit>,
    #[serde(default)]
    pub cost: Option<Value>,
    /// Ordered API declarations. Order is significant when no recommended API exists.
    #[serde(default)]
    pub api: Vec<ApiMetadata>,
    #[serde(default)]
    pub recommended_api: Option<String>,
    #[serde(default)]
    pub provider: Option<ModelProviderOverride>,
    #[serde(default)]
    pub extra: JsonMap,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Modalities {
    #[serde(default)]
    pub input: Vec<String>,
    #[serde(default)]
    pub output: Vec<String>,
}
impl Modalities {
    pub fn accepts_image(&self) -> bool {
        self.input
            .iter()
            .any(|value| value == "image" || value.starts_with("image/"))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Capabilities {
    #[serde(default)]
    pub tool_call: Option<bool>,
    #[serde(default)]
    pub reasoning: Option<bool>,
    #[serde(default)]
    pub structured_output: Option<bool>,
    #[serde(default)]
    pub temperature: Option<bool>,
    #[serde(default)]
    pub stream_usage: Option<bool>,
    #[serde(default)]
    pub reasoning_options: Vec<ReasoningOption>,
    #[serde(default)]
    pub reasoning_default: Option<ReasoningDefault>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum ReasoningDefault {
    Toggle(bool),
    Effort(Option<Effort>),
    Budget(u64),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ReasoningOption {
    Toggle,
    Effort { values: Vec<Option<Effort>> },
    BudgetTokens { min: Option<i64>, max: Option<u64> },
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelLimit {
    #[serde(default)]
    pub context: Option<u64>,
    #[serde(default)]
    pub input: Option<u64>,
    #[serde(default)]
    pub output: Option<u64>,
    #[serde(default)]
    pub extra: JsonMap,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelProviderOverride {
    #[serde(default)]
    pub npm: Option<String>,
    #[serde(default)]
    pub api: Option<String>,
    #[serde(default)]
    pub shape: Option<String>,
    #[serde(default)]
    pub body: JsonMap,
    #[serde(default)]
    pub headers: JsonMap,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ApiMetadata {
    pub protocol: String,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub compatibility: CompatibilityMetadata,
    #[serde(default)]
    pub extra: JsonMap,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CompatibilityMetadata {
    #[serde(default)]
    pub reasoning_field: Option<String>,
    #[serde(default)]
    pub max_tokens_field: Option<String>,
}

pub(crate) fn required_string(value: &Value, field: &str) -> Result<String> {
    value
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(|| Error::InvalidMetadata(format!("missing string field {field}")))
}
pub(crate) fn optional_string(value: &Value, field: &str) -> Option<String> {
    value.get(field).and_then(Value::as_str).map(str::to_string)
}
pub(crate) fn object(value: &Value, field: &str) -> JsonMap {
    value
        .get(field)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}
pub(crate) fn bool_field(value: &Value, field: &str) -> Option<bool> {
    value.get(field).and_then(Value::as_bool)
}
pub(crate) fn u64_field(value: &Value, field: &str) -> Option<u64> {
    value.get(field).and_then(Value::as_u64)
}

pub(crate) fn parse_effort(value: &str) -> Option<Effort> {
    match value {
        "minimal" => Some(Effort::Minimal),
        "low" => Some(Effort::Low),
        "medium" => Some(Effort::Medium),
        "high" => Some(Effort::High),
        "xhigh" => Some(Effort::XHigh),
        "max" => Some(Effort::Max),
        "ultra" => Some(Effort::Ultra),
        _ => None,
    }
}
