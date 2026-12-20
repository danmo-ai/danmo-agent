use crate::{
    dialect::{
        DialectSpec, EffortMapping, MaxTokensField, ReasoningDialect, SoftErrorRule, ThinkingStyle,
    },
    protocol::Protocol,
};
use serde_json::json;

pub(crate) fn builtins() -> Vec<DialectSpec> {
    use ReasoningDialect::*;
    let mut specs = vec![
        DialectSpec::new(
            Protocol::OpenAiChat,
            "standard",
            EffortOnly {
                mapping: EffortMapping::Identity,
                off_effort: None,
                force: false,
            },
        ),
        DialectSpec::new(
            Protocol::OpenAiChat,
            "deepseek",
            Thinking {
                style: ThinkingStyle::EnabledDisabled,
                keep_all: false,
                clear_thinking: false,
                effort: EffortMapping::DeepSeek,
                force_enabled: false,
                budget_field: None,
            },
        )
        .reasoning_field("reasoning_content")
        .replay_reasoning()
        .think_tags()
        .max_tokens(MaxTokensField::MaxTokens),
        DialectSpec::new(
            Protocol::OpenAiChat,
            "qwen",
            EnableThinking {
                budget_field: Some("thinking_budget"),
                thinking_strategy: false,
            },
        )
        .reasoning_field("reasoning_content")
        .replay_reasoning(),
        DialectSpec::new(
            Protocol::OpenAiChat,
            "kimi",
            Thinking {
                style: ThinkingStyle::EnabledDisabled,
                keep_all: true,
                clear_thinking: false,
                effort: EffortMapping::Identity,
                force_enabled: false,
                budget_field: None,
            },
        )
        .reasoning_field("reasoning_content")
        .replay_reasoning(),
        DialectSpec::new(
            Protocol::OpenAiChat,
            "kimi_code",
            Thinking {
                style: ThinkingStyle::EnabledDisabled,
                keep_all: true,
                clear_thinking: false,
                effort: EffortMapping::Identity,
                force_enabled: true,
                budget_field: None,
            },
        )
        .reasoning_field("reasoning_content")
        .replay_reasoning(),
        DialectSpec::new(
            Protocol::OpenAiChat,
            "kimi_k3",
            EffortOnly {
                mapping: EffortMapping::Identity,
                off_effort: Some(crate::request::Effort::Low),
                force: true,
            },
        )
        .reasoning_field("reasoning_content")
        .replay_reasoning(),
        DialectSpec::new(
            Protocol::OpenAiChat,
            "glm",
            Thinking {
                style: ThinkingStyle::EnabledDisabled,
                keep_all: false,
                clear_thinking: true,
                effort: EffortMapping::Glm,
                force_enabled: false,
                budget_field: None,
            },
        )
        .reasoning_field("reasoning_content")
        .replay_reasoning()
        .max_tokens(MaxTokensField::MaxTokens),
        DialectSpec::new(
            Protocol::OpenAiChat,
            "minimax",
            Thinking {
                style: ThinkingStyle::AdaptiveDisabled,
                keep_all: false,
                clear_thinking: false,
                effort: EffortMapping::Identity,
                force_enabled: false,
                budget_field: None,
            },
        )
        .reasoning_field("reasoning_content")
        .replay_reasoning()
        .think_tags()
        .fixed_body("reasoning_split", json!(true)),
        DialectSpec::new(
            Protocol::OpenAiChat,
            "grok",
            EffortOnly {
                mapping: EffortMapping::Identity,
                off_effort: Some(crate::request::Effort::Low),
                force: false,
            },
        ),
        DialectSpec::new(
            Protocol::OpenAiChat,
            "qianfan",
            Thinking {
                style: ThinkingStyle::EnabledDisabled,
                keep_all: false,
                clear_thinking: false,
                effort: EffortMapping::Identity,
                force_enabled: false,
                budget_field: Some("thinking_budget"),
            },
        )
        .reasoning_field("reasoning_content")
        .replay_reasoning(),
        DialectSpec::new(
            Protocol::OpenAiChat,
            "qianfan_ernie",
            EnableThinking {
                budget_field: None,
                thinking_strategy: true,
            },
        )
        .reasoning_field("reasoning_content")
        .replay_reasoning(),
        DialectSpec::new(Protocol::OpenAiChat, "hunyuan", Disabled),
    ];
    for spec in &mut specs {
        if spec.id.as_str().ends_with("/minimax") {
            spec.response.soft_error = SoftErrorRule::MiniMaxBaseResp;
        }
        if spec.id.as_str().ends_with("/deepseek") {
            spec.usage.preferred_adapter = Some("deepseek_chat");
        }
        if spec.id.as_str().contains("kimi") {
            spec.usage.preferred_adapter = Some("kimi_chat");
        }
    }
    specs
}
