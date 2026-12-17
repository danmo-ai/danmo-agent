use crate::{
    dialect::{map_effort, DialectId, ReasoningDialect},
    error::{Error, Result},
    metadata::ParameterSource,
    protocol::Protocol,
    request::{ChatRequest, ContentPart, ReasoningConfig},
    resolver::ResolvedModel,
};
pub use llm_types::{EffectiveChatParameters, EffectiveParameter, EffectiveReasoning};

/// The single parameter representation consumed by both callers and codecs.
#[derive(Debug, Clone)]
pub struct PreparedChat {
    pub model_id: String,
    pub protocol: Protocol,
    pub dialect: DialectId,
    pub max_output_tokens: EffectiveParameter<u64>,
    pub reasoning: EffectiveReasoning,
    pub resolved: ResolvedModel,
    pub request: ChatRequest,
}

impl PreparedChat {
    pub fn new(resolved: ResolvedModel, mut request: ChatRequest) -> Result<Self> {
        // Go parity: models without image-input capability silently strip image
        // parts instead of rejecting the chat request.
        if !resolved.metadata.model.modalities.accepts_image() {
            for message in &mut request.messages {
                message
                    .content
                    .retain(|part| !matches!(part, ContentPart::Image { .. }));
            }
        }
        validate_request(&resolved, &request)?;
        let model_id = resolved.model_id.clone();
        let protocol = resolved.protocol;
        let dialect = resolved.dialect.clone();
        let reasoning = prepare_reasoning(&resolved, request.reasoning.clone());
        let max_output_tokens = prepare_max_output(&resolved, &request, &reasoning);
        Ok(Self {
            model_id,
            protocol,
            dialect,
            max_output_tokens,
            reasoning,
            resolved,
            request,
        })
    }
    pub fn effective(&self) -> EffectiveChatParameters {
        EffectiveChatParameters {
            model_id: self.model_id.clone(),
            protocol: self.protocol,
            dialect: self.dialect.clone(),
            max_output_tokens: self.max_output_tokens.clone(),
            reasoning: self.reasoning.clone(),
        }
    }
}

fn prepare_max_output(
    resolved: &ResolvedModel,
    request: &ChatRequest,
    reasoning: &EffectiveReasoning,
) -> EffectiveParameter<u64> {
    let mut effective = if let Some(value) = request.max_tokens {
        EffectiveParameter::Value {
            value,
            source: ParameterSource::Request,
        }
    } else if let Some(value) = extension_max_output(resolved, request) {
        EffectiveParameter::Value {
            value,
            source: ParameterSource::Request,
        }
    } else if resolved.protocol == Protocol::AnthropicMessages {
        if resolved.parameters.sources.max_output_tokens == ParameterSource::Metadata {
            EffectiveParameter::Value {
                value: resolved.parameters.max_output_tokens,
                source: resolved.parameters.sources.max_output_tokens,
            }
        } else {
            EffectiveParameter::Value {
                value: 4096,
                source: ParameterSource::ProviderDefault,
            }
        }
    } else {
        EffectiveParameter::ProviderDefault
    };
    if resolved.protocol == Protocol::AnthropicMessages {
        if let (Some(budget), EffectiveParameter::Value { value, source }) = (
            reasoning
                .effective
                .as_ref()
                .and_then(|config| config.budget_tokens),
            &mut effective,
        ) {
            if *value <= budget {
                *value = budget.saturating_add(4096);
                *source = ParameterSource::DialectMapped;
            }
        }
    }
    effective
}
fn extension_max_output(resolved: &ResolvedModel, request: &ChatRequest) -> Option<u64> {
    let body = &request.extensions;
    match resolved.protocol {
        Protocol::OpenAiChat | Protocol::AnthropicMessages => body
            .get("max_tokens")
            .or_else(|| body.get("max_completion_tokens"))
            .and_then(|value| value.as_u64()),
        Protocol::OpenAiResponses => body
            .get("max_output_tokens")
            .and_then(|value| value.as_u64()),
        Protocol::GeminiGenerateContent => body
            .get("generationConfig")
            .and_then(|value| value.get("maxOutputTokens"))
            .and_then(|value| value.as_u64()),
    }
}

fn prepare_reasoning(
    resolved: &ResolvedModel,
    requested: Option<ReasoningConfig>,
) -> EffectiveReasoning {
    let dialect = &resolved.dialect_spec.request.reasoning;
    let Some(config) = requested.clone() else {
        let forced = match dialect {
            ReasoningDialect::Thinking { force_enabled, .. } => *force_enabled,
            ReasoningDialect::EffortOnly { force, .. } => *force,
            _ => false,
        };
        if forced {
            let effective =
                effective_reasoning(dialect, ReasoningConfig::default(), resolved.protocol);
            return EffectiveReasoning {
                requested: None,
                effective: Some(effective),
                source: ParameterSource::DialectMapped,
            };
        }
        return EffectiveReasoning {
            requested: None,
            effective: None,
            source: ParameterSource::ProviderDefault,
        };
    };
    let effective = effective_reasoning(dialect, config.clone(), resolved.protocol);
    let source = if effective == config {
        ParameterSource::Request
    } else {
        ParameterSource::DialectMapped
    };
    EffectiveReasoning {
        requested: Some(config),
        effective: Some(effective),
        source,
    }
}

fn effective_reasoning(
    dialect: &ReasoningDialect,
    mut config: ReasoningConfig,
    protocol: Protocol,
) -> ReasoningConfig {
    match dialect {
        ReasoningDialect::Disabled => {
            config.enabled = Some(false);
            config.effort = None;
            config.budget_tokens = None;
        }
        ReasoningDialect::ProtocolDefault => {
            config.enabled = Some(
                config
                    .enabled
                    .unwrap_or(config.effort.is_some() || config.budget_tokens.is_some()),
            );
        }
        ReasoningDialect::EffortOnly {
            mapping,
            off_effort,
            force,
        } => {
            if config.enabled == Some(false) {
                if let Some(effort) = off_effort {
                    config.enabled = Some(true);
                    config.effort = Some(map_effort(*effort, *mapping));
                } else {
                    config.effort = None;
                }
                config.budget_tokens = None;
            } else {
                config.enabled = Some(config.enabled.unwrap_or(
                    *force || config.effort.is_some() || config.budget_tokens.is_some(),
                ));
                config.effort = config
                    .effort
                    .map(|effort| map_effort(effort, *mapping))
                    .or_else(|| {
                        if *force {
                            off_effort.map(|effort| map_effort(effort, *mapping))
                        } else {
                            None
                        }
                    });
            }
        }
        ReasoningDialect::Thinking {
            style: _,
            keep_all: _,
            clear_thinking: _,
            effort,
            force_enabled,
            budget_field: _,
        } => {
            config.enabled = Some(if *force_enabled {
                true
            } else {
                config
                    .enabled
                    .unwrap_or(config.effort.is_some() || config.budget_tokens.is_some())
            });
            if config.enabled == Some(true) {
                config.effort = config.effort.map(|value| map_effort(value, *effort));
            } else {
                config.effort = None;
                config.budget_tokens = None;
            }
        }
        ReasoningDialect::EnableThinking { .. } | ReasoningDialect::AnthropicAdaptive { .. } => {
            config.enabled = Some(
                config
                    .enabled
                    .unwrap_or(config.effort.is_some() || config.budget_tokens.is_some()),
            );
            if config.enabled == Some(false) {
                config.effort = None;
                config.budget_tokens = None;
            }
        }
    }
    if protocol == Protocol::GeminiGenerateContent {
        config.effort = config.effort.map(|effort| match effort {
            crate::request::Effort::Minimal | crate::request::Effort::Low => {
                crate::request::Effort::Low
            }
            crate::request::Effort::Medium => crate::request::Effort::Medium,
            _ => crate::request::Effort::High,
        });
    }
    config
}

fn validate_request(resolved: &ResolvedModel, request: &ChatRequest) -> Result<()> {
    if request.messages.is_empty() {
        return Err(Error::InvalidRequest("messages cannot be empty".into()));
    }
    let capabilities = &resolved.metadata.model.capabilities;
    if !request.tools.is_empty() && capabilities.tool_call == Some(false) {
        return Err(Error::UnsupportedCapability {
            model: resolved.model_id.clone(),
            capability: "tool calling".into(),
        });
    }
    let reasoning_requested = request.reasoning.as_ref().is_some_and(|reasoning| {
        reasoning.enabled == Some(true)
            || reasoning.effort.is_some()
            || reasoning.budget_tokens.is_some()
    });
    if reasoning_requested && capabilities.reasoning == Some(false) {
        return Err(Error::UnsupportedCapability {
            model: resolved.model_id.clone(),
            capability: "reasoning".into(),
        });
    }
    if matches!(
        resolved.dialect_spec.request.reasoning,
        ReasoningDialect::Thinking {
            force_enabled: true,
            ..
        }
    ) && request
        .reasoning
        .as_ref()
        .is_some_and(|reasoning| reasoning.enabled == Some(false))
    {
        return Err(Error::UnsupportedCapability {
            model: resolved.model_id.clone(),
            capability: format!("disabling reasoning with dialect {}", resolved.dialect),
        });
    }
    if let (Some(requested), Some(limit)) = (
        request.max_tokens,
        resolved
            .metadata
            .model
            .limit
            .as_ref()
            .and_then(|limit| limit.output),
    ) {
        if requested > limit {
            return Err(Error::InvalidRequest(format!(
                "max_tokens {requested} exceeds model output limit {limit}"
            )));
        }
    }
    Ok(())
}
