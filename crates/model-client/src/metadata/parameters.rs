use serde::{Deserialize, Serialize};

use super::{ModelMetadata, ReasoningDefault, ReasoningOption};
use crate::request::Effort;

/// Fallback context window for post-2025 models whose metadata has no limit.
pub const DEFAULT_CONTEXT_WINDOW: u64 = 256_000;
/// Fallback output budget for post-2025 models whose metadata has no limit.
pub const DEFAULT_MAX_OUTPUT_TOKENS: u64 = 32_768;
pub const DEFAULT_REASONING_EFFORT: Effort = Effort::Medium;
pub const DEFAULT_REASONING_EFFORTS: [Effort; 6] = [
    Effort::Minimal,
    Effort::Low,
    Effort::Medium,
    Effort::High,
    Effort::XHigh,
    Effort::Max,
];

pub use model_types::parameters::ParameterSource;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelParameterSources {
    pub context_window: ParameterSource,
    pub max_input_tokens: ParameterSource,
    pub max_output_tokens: ParameterSource,
    pub reasoning: ParameterSource,
}

/// Source-neutral defaults used by settings UIs and application-side context budgeting.
/// These values do not encode wire behavior; DialectSpec still owns all of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalizedModelParameters {
    pub context_window: u64,
    pub max_input_tokens: u64,
    pub max_output_tokens: u64,
    pub supports_vision: bool,
    pub reasoning: NormalizedReasoningParameters,
    pub sources: ModelParameterSources,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalizedReasoningParameters {
    pub supported: bool,
    pub default_enabled: bool,
    pub allow_disable: bool,
    pub available_efforts: Vec<Effort>,
    pub default_effort: Option<Effort>,
    pub default_budget_tokens: Option<u64>,
    pub budget_min: Option<i64>,
    pub budget_max: Option<u64>,
}

impl NormalizedModelParameters {
    pub fn from_metadata(model: &ModelMetadata) -> Self {
        let limit = model.limit.as_ref();
        let declared_context = limit
            .and_then(|limit| limit.context)
            .filter(|value| *value > 0);
        let declared_input = limit
            .and_then(|limit| limit.input)
            .filter(|value| *value > 0);
        let declared_output = limit
            .and_then(|limit| limit.output)
            .filter(|value| *value > 0);
        let context_window = declared_context.unwrap_or(DEFAULT_CONTEXT_WINDOW);
        let max_input_tokens = declared_input.unwrap_or(context_window);
        let max_output_tokens = declared_output.unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS);
        let source = |declared: Option<u64>, default_source| {
            if declared.is_some() {
                ParameterSource::Metadata
            } else {
                default_source
            }
        };
        let reasoning_source = if model.capabilities.reasoning_options.is_empty()
            && model.capabilities.reasoning_default.is_none()
        {
            ParameterSource::Post2025Default
        } else {
            ParameterSource::Metadata
        };
        Self {
            context_window,
            max_input_tokens,
            max_output_tokens,
            supports_vision: model.modalities.accepts_image(),
            reasoning: NormalizedReasoningParameters::from_metadata(model),
            sources: ModelParameterSources {
                context_window: source(declared_context, ParameterSource::Post2025Default),
                max_input_tokens: source(
                    declared_input,
                    declared_context.map_or(ParameterSource::Post2025Default, |_| {
                        ParameterSource::Metadata
                    }),
                ),
                max_output_tokens: source(declared_output, ParameterSource::Post2025Default),
                reasoning: reasoning_source,
            },
        }
    }
}

impl NormalizedReasoningParameters {
    fn from_metadata(model: &ModelMetadata) -> Self {
        let capabilities = &model.capabilities;
        let supported = capabilities
            .reasoning
            .unwrap_or(!capabilities.reasoning_options.is_empty());
        let mut available_efforts = vec![];
        let mut declared_disable = false;
        let mut has_disable_declaration = false;
        let mut budget_min = None;
        let mut budget_max = None;
        for option in &capabilities.reasoning_options {
            match option {
                ReasoningOption::Toggle => {
                    has_disable_declaration = true;
                    declared_disable = true;
                }
                ReasoningOption::Effort { values } => {
                    for value in values {
                        if let Some(effort) = value {
                            if !available_efforts.contains(effort) {
                                available_efforts.push(*effort);
                            }
                        } else {
                            has_disable_declaration = true;
                            declared_disable = true;
                        }
                    }
                }
                ReasoningOption::BudgetTokens { min, max } => {
                    budget_min = *min;
                    budget_max = *max;
                }
            }
        }
        if supported && available_efforts.is_empty() {
            available_efforts.extend(DEFAULT_REASONING_EFFORTS);
        }
        if !supported {
            available_efforts.clear();
        }

        let explicit_default = capabilities.reasoning_default.as_ref();
        let default_enabled = supported
            && match explicit_default {
                Some(ReasoningDefault::Toggle(enabled)) => *enabled,
                Some(ReasoningDefault::Effort(value)) => value.is_some(),
                Some(ReasoningDefault::Budget(_)) => true,
                None => true,
            };
        let default_effort = if default_enabled {
            match explicit_default {
                Some(ReasoningDefault::Effort(Some(effort))) => Some(*effort),
                _ => select_default_effort(&available_efforts),
            }
        } else {
            None
        };
        let default_budget_tokens = match explicit_default {
            Some(ReasoningDefault::Budget(value)) => Some(*value),
            _ => None,
        };
        Self {
            supported,
            default_enabled,
            allow_disable: if has_disable_declaration {
                declared_disable
            } else {
                true
            },
            available_efforts,
            default_effort,
            default_budget_tokens,
            budget_min,
            budget_max,
        }
    }
}

fn select_default_effort(available: &[Effort]) -> Option<Effort> {
    available
        .iter()
        .copied()
        .find(|effort| *effort >= DEFAULT_REASONING_EFFORT)
        .or_else(|| available.last().copied())
}
