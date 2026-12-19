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

pub use llm_types::dialect::DialectId;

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
pub struct DialectBinding {
    pub provider_id: String,
    pub model_id: Option<String>,
    pub protocol: Protocol,
    pub dialect: DialectId,
}

#[derive(Debug, Clone)]
pub struct DialectRegistry {
    specs: HashMap<DialectId, DialectSpec>,
    bindings: Vec<DialectBinding>,
}

impl DialectRegistry {
    pub fn empty() -> Self {
        Self {
            specs: HashMap::new(),
            bindings: vec![],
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
        registry.bind_defaults();
        registry
    }
    pub fn register(&mut self, spec: DialectSpec) {
        self.specs.insert(spec.id.clone(), spec);
    }
    pub fn bind(&mut self, provider: &str, model: Option<&str>, protocol: Protocol, dialect: &str) {
        let dialect = if dialect.contains('/') {
            DialectId::from(dialect)
        } else {
            DialectId::new(format!("{}/{}", protocol.as_str(), dialect))
        };
        self.bindings.push(DialectBinding {
            provider_id: provider.into(),
            model_id: model.map(str::to_string),
            protocol,
            dialect,
        });
    }
    pub fn get(&self, id: &DialectId) -> Result<&DialectSpec> {
        self.specs
            .get(id)
            .ok_or_else(|| Error::UnknownDialect(id.to_string()))
    }
    pub fn resolve(
        &self,
        provider: &str,
        model: &str,
        protocol: Protocol,
        explicit: Option<&DialectId>,
    ) -> Result<DialectSpec> {
        if let Some(id) = explicit {
            let qualified = if id.as_str().contains('/') {
                id.clone()
            } else {
                DialectId::new(format!("{}/{}", protocol.as_str(), id.as_str()))
            };
            let spec = self.get(&qualified)?;
            if spec.protocol != protocol {
                return Err(Error::MetadataConflict(format!(
                    "dialect {} belongs to {}, not {}",
                    qualified,
                    spec.protocol.as_str(),
                    protocol.as_str()
                )));
            }
            return Ok(spec.clone());
        }
        let binding = self
            .bindings
            .iter()
            .rev()
            .find(|binding| {
                binding.provider_id == provider
                    && binding.protocol == protocol
                    && binding.model_id.as_deref() == Some(model)
            })
            .or_else(|| {
                self.bindings.iter().rev().find(|binding| {
                    binding.provider_id == provider
                        && binding.protocol == protocol
                        && binding.model_id.is_none()
                })
            });
        let id = if let Some(binding) = binding {
            binding.dialect.clone()
        } else {
            DialectId::new(format!("{}/standard", protocol.as_str()))
        };
        self.get(&id).cloned()
    }
    pub fn specs(&self) -> impl Iterator<Item = &DialectSpec> {
        self.specs.values()
    }

    fn bind_defaults(&mut self) {
        for protocol in [
            Protocol::OpenAiChat,
            Protocol::OpenAiResponses,
            Protocol::AnthropicMessages,
            Protocol::GeminiGenerateContent,
        ] {
            self.bind("*", None, protocol, "standard");
        }
        self.bind("deepseek", None, Protocol::OpenAiChat, "deepseek");
        self.bind("moonshotai", None, Protocol::OpenAiChat, "kimi");
        for model in [
            "kimi-k2.7-code",
            "kimi-k2.7-code-highspeed",
            "kimi-code",
            "kimi-for-coding",
        ] {
            self.bind("moonshotai", Some(model), Protocol::OpenAiChat, "kimi_code");
        }
        for model in [
            "kimi-k3",
            "kimi-k3-code",
            "kimi-k3.1-pro",
            "kimi-k3.1-pro-highspeed",
            "kimi-k3.5",
        ] {
            self.bind("moonshotai", Some(model), Protocol::OpenAiChat, "kimi_k3");
        }
        for provider in ["zai", "zhipu", "zhipuai"] {
            self.bind(provider, None, Protocol::OpenAiChat, "glm");
        }
        self.bind("minimax", None, Protocol::OpenAiChat, "minimax");
        self.bind("minimax", None, Protocol::AnthropicMessages, "minimax");
        self.bind("xai", None, Protocol::OpenAiChat, "grok");
        self.bind("qianfan", None, Protocol::OpenAiChat, "qianfan");
        self.bind("hunyuan", None, Protocol::OpenAiChat, "hunyuan");
        for model in [
            "qwen-plus",
            "qwen-flash",
            "qwen-turbo",
            "qwen-max",
            "qwen3-max",
            "qwen3-coder-plus",
            "qwen3-coder-flash",
            "qwen3.5-plus",
        ] {
            self.bind("alibaba", Some(model), Protocol::OpenAiChat, "qwen");
            self.bind("alibaba", Some(model), Protocol::OpenAiResponses, "qwen");
        }
        self.bind(
            "alibaba",
            Some("ernie-4.5-turbo"),
            Protocol::OpenAiChat,
            "qianfan_ernie",
        );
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
