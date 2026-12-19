use serde::{Deserialize, Serialize};

use crate::ParameterSource;

/// Source-neutral model facts needed by an embedded agent loop.
///
/// These values are budgeting and capability inputs, not wire-protocol policy.
/// Zero limits mean that the caller did not supply a usable value and the
/// runtime's conservative fallback should be used.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ModelProfile {
    pub context_window: u64,
    pub max_input_tokens: u64,
    pub max_output_tokens: u64,
    pub supports_vision: bool,
    pub supports_tools: Option<bool>,
    pub sources: ModelLimitSources,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ModelLimitSources {
    pub context_window: Option<ParameterSource>,
    pub max_input_tokens: Option<ParameterSource>,
    pub max_output_tokens: Option<ParameterSource>,
}
