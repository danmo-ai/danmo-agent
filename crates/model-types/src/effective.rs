use serde::{Deserialize, Serialize};

use crate::{
    dialect::DialectId, parameters::ParameterSource, protocol::Protocol, request::ReasoningConfig,
};

/// A concrete value or an explicit decision to leave the value to the provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum EffectiveParameter<T> {
    Value { value: T, source: ParameterSource },
    ProviderDefault,
}
impl<T> EffectiveParameter<T> {
    pub fn value(&self) -> Option<&T> {
        match self {
            Self::Value { value, .. } => Some(value),
            Self::ProviderDefault => None,
        }
    }
    pub fn source(&self) -> ParameterSource {
        match self {
            Self::Value { source, .. } => *source,
            Self::ProviderDefault => ParameterSource::ProviderDefault,
        }
    }
    pub fn is_provider_default(&self) -> bool {
        matches!(self, Self::ProviderDefault)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveReasoning {
    pub requested: Option<ReasoningConfig>,
    pub effective: Option<ReasoningConfig>,
    pub source: ParameterSource,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveChatParameters {
    pub model_id: String,
    pub protocol: Protocol,
    pub dialect: DialectId,
    pub max_output_tokens: EffectiveParameter<u64>,
    pub reasoning: EffectiveReasoning,
}
