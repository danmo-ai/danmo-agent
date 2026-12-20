use std::collections::HashMap;

use serde_json::{Map, Value};

use crate::{
    error::{Error, Result},
    protocol::Protocol,
    request::Effort,
};

pub mod chat;
pub mod messages;
pub mod responses;

pub use model_types::dialect::DialectId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaxTokensField {
    MaxTokens,
    MaxCompletionTokens,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffortMapping {
    Identity,
    DeepSeek,
    Glm,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThinkingStyle {
    EnabledDisabled,
    AdaptiveDisabled,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnthropicEffortLocation {
    TopLevel,
    OutputConfig,
}

#[derive(Debug, Clone)]
pub enum ReasoningDialect {
    ProtocolDefault,
    Disabled,
    EffortOnly {
        mapping: EffortMapping,
        off_effort: Option<Effort>,
        force: bool,
    },
    Thinking {
        style: ThinkingStyle,
        keep_all: bool,
        clear_thinking: bool,
        effort: EffortMapping,
        force_enabled: bool,
        budget_field: Option<&'static str>,
    },
    EnableThinking {
        budget_field: Option<&'static str>,
        thinking_strategy: bool,
    },
    AnthropicAdaptive {
        effort_location: AnthropicEffortLocation,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoftErrorRule {
    None,
    MiniMaxBaseResp,
}

#[derive(Debug, Clone)]
pub struct RequestDialect {
    pub reasoning: ReasoningDialect,
    pub fixed_body: Map<String, Value>,
    pub max_tokens_field: Option<MaxTokensField>,
}
#[derive(Debug, Clone)]
pub struct ResponseDialect {
    pub reasoning_field: Option<String>,
    pub parse_think_tags: bool,
    pub soft_error: SoftErrorRule,
}
#[derive(Debug, Clone)]
pub struct StreamDialect {
    pub include_usage: bool,
}
#[derive(Debug, Clone)]
pub struct ReplayDialect {
    pub reasoning: bool,
}
#[derive(Debug, Clone)]
pub struct UsageDialect {
    pub preferred_adapter: Option<&'static str>,
}

#[derive(Debug, Clone)]
pub struct DialectSpec {
    pub id: DialectId,
    pub protocol: Protocol,
    pub request: RequestDialect,
    pub response: ResponseDialect,
    pub stream: StreamDialect,
    pub replay: ReplayDialect,
    pub usage: UsageDialect,
}

impl DialectSpec {
    pub fn new(protocol: Protocol, id: impl Into<String>, reasoning: ReasoningDialect) -> Self {
        let id = id.into();
        Self {
            id: DialectId::new(format!("{}/{}", protocol.as_str(), id)),
            protocol,
            request: RequestDialect {
                reasoning,
                fixed_body: Map::new(),
                max_tokens_field: None,
            },
            response: ResponseDialect {
                reasoning_field: None,
                parse_think_tags: false,
                soft_error: SoftErrorRule::None,
            },
            stream: StreamDialect {
                include_usage: true,
            },
            replay: ReplayDialect { reasoning: false },
            usage: UsageDialect {
                preferred_adapter: None,
            },
        }
    }
    pub fn reasoning_field(mut self, field: &str) -> Self {
        self.response.reasoning_field = Some(field.into());
        self
    }
    pub fn replay_reasoning(mut self) -> Self {
        self.replay.reasoning = true;
        self
    }
    pub fn fixed_body(mut self, key: &str, value: Value) -> Self {
        self.request.fixed_body.insert(key.into(), value);
        self
    }
    pub fn max_tokens(mut self, field: MaxTokensField) -> Self {
        self.request.max_tokens_field = Some(field);
        self
    }
    pub fn think_tags(mut self) -> Self {
        self.response.parse_think_tags = true;
        self
    }
}

#[derive(Debug, Clone)]
pub struct DialectRegistry {
    specs: HashMap<DialectId, DialectSpec>,
}

impl DialectRegistry {
    pub fn empty() -> Self {
        Self {
            specs: HashMap::new(),
        }
    }
    pub fn builtin() -> Self {
        let mut registry = Self::empty();
        for spec in chat::builtins()
            .into_iter()
            .chain(responses::builtins())
            .chain(messages::builtins())
            .chain(gemini_builtins())
        {
            registry.register(spec);
        }
        registry
    }
    pub fn register(&mut self, spec: DialectSpec) {
        self.specs.insert(spec.id.clone(), spec);
    }
    pub fn get(&self, id: &DialectId) -> Result<&DialectSpec> {
        self.specs
            .get(id)
            .ok_or_else(|| Error::UnknownDialect(id.to_string()))
    }
    /// Resolve the dialect to execute: an explicit dialect ID, or the
    /// protocol's standard dialect when none is given. Vendor/model routing
    /// belongs to the host (it owns the catalog vocabulary); this registry
    /// only holds the behavior inventory.
    pub fn resolve(&self, protocol: Protocol, explicit: Option<&DialectId>) -> Result<DialectSpec> {
        let id = match explicit {
            Some(id) if id.as_str().contains('/') => id.clone(),
            Some(id) => DialectId::new(format!("{}/{}", protocol.as_str(), id.as_str())),
            None => DialectId::new(format!("{}/standard", protocol.as_str())),
        };
        let spec = self.get(&id)?;
        if spec.protocol != protocol {
            return Err(Error::MetadataConflict(format!(
                "dialect {} belongs to {}, not {}",
                id,
                spec.protocol.as_str(),
                protocol.as_str()
            )));
        }
        Ok(spec.clone())
    }
    pub fn specs(&self) -> impl Iterator<Item = &DialectSpec> {
        self.specs.values()
    }
}

fn gemini_builtins() -> Vec<DialectSpec> {
    vec![DialectSpec::new(
        Protocol::GeminiGenerateContent,
        "standard",
        ReasoningDialect::ProtocolDefault,
    )]
}

pub fn map_effort(effort: Effort, mapping: EffortMapping) -> Effort {
    match mapping {
        EffortMapping::Identity => effort,
        EffortMapping::DeepSeek => match effort {
            Effort::Minimal | Effort::Low => Effort::Low,
            Effort::Medium | Effort::High | Effort::XHigh => Effort::High,
            Effort::Max | Effort::Ultra => Effort::Max,
        },
        EffortMapping::Glm => match effort {
            Effort::Max | Effort::XHigh | Effort::Ultra => Effort::Max,
            _ => Effort::High,
        },
    }
}
