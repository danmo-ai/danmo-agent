use reqwest::Url;
use serde::{Deserialize, Serialize};

use crate::{
    dialect::{DialectId, DialectRegistry, DialectSpec, MaxTokensField},
    endpoint::{AuthStyle, EndpointOverride, EndpointSpec},
    error::{Error, Result},
    metadata::{
        ApiMetadata, IdentityAdapter, MetadataAdapter, ModelMetadata, NormalizedModelParameters,
        ProviderModelMetadata,
    },
    protocol::Protocol,
};

pub const RELEASE_CUTOFF: &str = "2025-01-01";

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ModelRef {
    pub provider: String,
    pub model: String,
}

#[derive(Debug, Clone, Default)]
pub struct ResolveOptions {
    pub endpoint: EndpointOverride,
}

#[derive(Debug, Clone, Default)]
pub struct ResolutionTrace {
    pub protocol_source: String,
    pub dialect_source: String,
    pub api_fallback: bool,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ResolvedModel {
    pub provider_id: String,
    pub model_id: String,
    pub upstream_model_id: String,
    pub endpoint: EndpointSpec,
    pub protocol: Protocol,
    pub dialect: DialectId,
    pub dialect_spec: DialectSpec,
    pub metadata: ProviderModelMetadata,
    pub parameters: NormalizedModelParameters,
    pub trace: ResolutionTrace,
}

#[derive(Debug, Clone)]
pub struct Resolver {
    dialects: DialectRegistry,
}
impl Default for Resolver {
    fn default() -> Self {
        Self::builtin()
    }
}
impl Resolver {
    pub fn builtin() -> Self {
        Self {
            dialects: DialectRegistry::builtin(),
        }
    }
    pub fn new(dialects: DialectRegistry) -> Self {
        Self { dialects }
    }
    pub fn dialects(&self) -> &DialectRegistry {
        &self.dialects
    }

    pub fn resolve_metadata(
        &self,
        metadata: ProviderModelMetadata,
        options: ResolveOptions,
    ) -> Result<ResolvedModel> {
        self.resolve(&IdentityAdapter, metadata, options)
    }

    pub fn resolve<A: MetadataAdapter>(
        &self,
        adapter: &A,
        source: A::Source,
        options: ResolveOptions,
    ) -> Result<ResolvedModel> {
        let metadata = adapter.adapt(source)?;
        validate_release(&metadata.model)?;
        let override_protocol = options.endpoint.protocol;
        let (protocol, selected_api, protocol_source, api_fallback) =
            select_protocol(&metadata, override_protocol)?;
        let dialect_source = if options.endpoint.dialect.is_some() {
            "explicit"
        } else {
            "registry"
        };
        let mut dialect = self.dialects.resolve(
            &metadata.provider.id,
            &metadata.model.id,
            protocol,
            options.endpoint.dialect.as_ref(),
        )?;
        apply_compatibility(&mut dialect, selected_api)?;
        let endpoint = resolve_endpoint(&metadata, selected_api, protocol, &options.endpoint)?;
        let parameters = NormalizedModelParameters::from_metadata(&metadata.model);
        let upstream_model_id = options
            .endpoint
            .upstream_model_id
            .unwrap_or_else(|| metadata.model.id.clone());
        Ok(ResolvedModel {
            provider_id: metadata.provider.id.clone(),
            model_id: metadata.model.id.clone(),
            upstream_model_id,
            endpoint,
            protocol,
            dialect: dialect.id.clone(),
            dialect_spec: dialect,
            metadata,
            parameters,
            trace: ResolutionTrace {
                protocol_source: protocol_source.into(),
                dialect_source: dialect_source.into(),
                api_fallback,
                warnings: vec![],
            },
        })
    }
}

fn select_protocol(
    metadata: &ProviderModelMetadata,
    explicit: Option<Protocol>,
) -> Result<(Protocol, Option<&ApiMetadata>, &'static str, bool)> {
    if let Some(protocol) = explicit {
        let api = metadata
            .model
            .api
            .iter()
            .find(|api| Protocol::from_metadata_api(&api.protocol) == Some(protocol));
        return Ok((protocol, api, "explicit", false));
    }
    let recommended = metadata.model.recommended_api.as_deref();
    if let Some(recommended) = recommended {
        if let Some(protocol) = Protocol::from_metadata_api(recommended) {
            let api = metadata
                .model
                .api
                .iter()
                .find(|api| api.protocol == recommended)
                .ok_or_else(|| {
                    Error::InvalidMetadata(format!(
                        "recommended_api {recommended} has no API entry"
                    ))
                })?;
            return Ok((protocol, Some(api), "recommended_api", false));
        }
    }
    for api in &metadata.model.api {
        if let Some(protocol) = Protocol::from_metadata_api(&api.protocol) {
            return Ok((protocol, Some(api), "api_order", recommended.is_some()));
        }
    }
    if !metadata.model.api.is_empty() {
        let supported: Vec<_> = metadata
            .model
            .api
            .iter()
            .filter_map(|api| Protocol::from_metadata_api(&api.protocol))
            .collect();
        if supported.is_empty() {
            return Err(Error::UnsupportedProtocol(
                metadata.model.api[0].protocol.clone(),
            ));
        }
    }
    let npm = metadata
        .model
        .provider
        .as_ref()
        .and_then(|provider| provider.npm.as_deref())
        .or(metadata.provider.npm.as_deref())
        .unwrap_or("");
    let shape = metadata
        .model
        .provider
        .as_ref()
        .and_then(|provider| provider.shape.as_deref());
    let protocol = match (npm, shape) {
        ("@ai-sdk/openai", Some("completions")) => Protocol::OpenAiChat,
        ("@ai-sdk/openai", _) => Protocol::OpenAiResponses,
        ("@ai-sdk/openai-compatible" | "@openrouter/ai-sdk-provider", Some("responses")) => {
            Protocol::OpenAiResponses
        }
        ("@ai-sdk/openai-compatible" | "@openrouter/ai-sdk-provider", _) => Protocol::OpenAiChat,
        ("@ai-sdk/anthropic", _) => Protocol::AnthropicMessages,
        ("@ai-sdk/google", _) => Protocol::GeminiGenerateContent,
        _ => {
            return Err(Error::UnsupportedProtocol(if npm.is_empty() {
                "metadata has no supported API declaration".into()
            } else {
                npm.into()
            }))
        }
    };
    Ok((protocol, None, "legacy_npm", false))
}

fn apply_compatibility(dialect: &mut DialectSpec, api: Option<&ApiMetadata>) -> Result<()> {
    let Some(api) = api else {
        return Ok(());
    };
    if let Some(field) = &api.compatibility.reasoning_field {
        if let Some(existing) = &dialect.response.reasoning_field {
            if existing != field {
                return Err(Error::MetadataConflict(format!(
                    "dialect uses reasoning field {existing}, metadata declares {field}"
                )));
            }
        } else {
            dialect.response.reasoning_field = Some(field.clone());
        }
    }
    if let Some(field) = &api.compatibility.max_tokens_field {
        let parsed = match field.as_str() {
            "max_tokens" => MaxTokensField::MaxTokens,
            "max_completion_tokens" => MaxTokensField::MaxCompletionTokens,
            _ => {
                return Err(Error::InvalidMetadata(format!(
                    "unknown max_tokens_field {field}"
                )))
            }
        };
        if let Some(existing) = dialect.request.max_tokens_field {
            if existing != parsed {
                return Err(Error::MetadataConflict(
                    "max token field differs between dialect and metadata".into(),
                ));
            }
        } else {
            dialect.request.max_tokens_field = Some(parsed);
        }
    }
    Ok(())
}

fn resolve_endpoint(
    metadata: &ProviderModelMetadata,
    api: Option<&ApiMetadata>,
    protocol: Protocol,
    options: &EndpointOverride,
) -> Result<EndpointSpec> {
    let model_api = metadata
        .model
        .provider
        .as_ref()
        .and_then(|provider| provider.api.as_deref());
    let api_url = api
        .and_then(|api| api.base_url.as_ref())
        .map(|value| parse_url(value))
        .transpose()?;
    let model_url = model_api.map(parse_url).transpose()?;
    let provider_url = metadata
        .provider
        .api
        .as_deref()
        .map(parse_url)
        .transpose()?;
    let base = options
        .base_url
        .clone()
        .or(api_url)
        .or(model_url)
        .or(provider_url)
        .or_else(|| default_base_url(&metadata.provider.id, protocol));
    let base_url = base.ok_or_else(|| {
        Error::Endpoint(format!(
            "provider {} requires an explicit base_url",
            metadata.provider.id
        ))
    })?;
    let path = options
        .path
        .clone()
        .or_else(|| api.and_then(|api| api.path.clone()));
    let auth_style = options.auth_style.unwrap_or(match protocol {
        Protocol::AnthropicMessages => AuthStyle::XApiKey,
        Protocol::GeminiGenerateContent => AuthStyle::XGoogApiKey,
        _ => AuthStyle::Bearer,
    });
    Ok(EndpointSpec {
        base_url,
        path,
        auth_style,
    })
}
fn parse_url(value: &str) -> Result<Url> {
    Url::parse(value).map_err(|error| Error::Endpoint(format!("invalid base_url {value}: {error}")))
}
fn default_base_url(provider: &str, protocol: Protocol) -> Option<Url> {
    let value = match (provider, protocol) {
        ("openai", Protocol::OpenAiChat | Protocol::OpenAiResponses) => "https://api.openai.com/v1",
        ("anthropic", Protocol::AnthropicMessages) => "https://api.anthropic.com/v1",
        ("google", Protocol::GeminiGenerateContent) => {
            "https://generativelanguage.googleapis.com/v1beta"
        }
        _ => return None,
    };
    Url::parse(value).ok()
}

fn validate_release(model: &ModelMetadata) -> Result<()> {
    let date = parse_date(&model.release_date).ok_or_else(|| {
        Error::InvalidMetadata(format!(
            "model {} has invalid release_date {}",
            model.id, model.release_date
        ))
    })?;
    let cutoff = (2025, 1, 1);
    if date < cutoff {
        return Err(Error::ModelOutsideSupportedWindow {
            model: model.id.clone(),
            release_date: model.release_date.clone(),
            cutoff: RELEASE_CUTOFF,
        });
    }
    Ok(())
}
fn parse_date(value: &str) -> Option<(u32, u32, u32)> {
    let mut parts = value.split('-');
    let year = parts.next()?.parse().ok()?;
    let month = parts.next()?.parse().ok()?;
    let day = parts.next().unwrap_or("1").parse().ok()?;
    if parts.next().is_some()
        || year < 1
        || !(1..=12).contains(&month)
        || day < 1
        || day > days_in_month(year, month)
    {
        return None;
    }
    Some((year, month, day))
}
fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year % 400 == 0 || (year % 4 == 0 && year % 100 != 0) => 29,
        2 => 28,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::{Capabilities, Modalities, ProviderMetadata};
    fn metadata(date: &str) -> ProviderModelMetadata {
        ProviderModelMetadata {
            provider: ProviderMetadata {
                id: "custom".into(),
                name: "Custom".into(),
                npm: Some("@ai-sdk/openai-compatible".into()),
                api: Some("http://localhost:1234/v1".into()),
                env: vec![],
                extra: Default::default(),
            },
            model: ModelMetadata {
                id: "modern".into(),
                canonical_id: None,
                name: "Modern".into(),
                release_date: date.into(),
                status: None,
                modalities: Modalities::default(),
                capabilities: Capabilities::default(),
                limit: None,
                cost: None,
                api: vec![ApiMetadata {
                    protocol: "chat-completions".into(),
                    base_url: Some("http://localhost:1234/v1".into()),
                    ..Default::default()
                }],
                recommended_api: None,
                provider: None,
                extra: Default::default(),
            },
        }
    }
    #[test]
    fn enforces_release_cutoff() {
        assert!(Resolver::builtin()
            .resolve_metadata(metadata("2024-12-31"), ResolveOptions::default())
            .is_err());
        assert!(Resolver::builtin()
            .resolve_metadata(metadata("2025-01"), ResolveOptions::default())
            .is_ok());
    }
}
