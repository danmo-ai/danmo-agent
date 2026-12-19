use llm_client::{
    dialect::{DialectRegistry, EffortMapping, ReasoningDialect, ThinkingStyle},
    Effort, Protocol,
};

#[test]
fn kimi_variants_keep_their_wire_semantics_in_dialects() {
    let registry = DialectRegistry::builtin();
    let kimi = registry
        .resolve("moonshotai", "kimi-k2.5", Protocol::OpenAiChat, None)
        .unwrap();
    match kimi.request.reasoning {
        ReasoningDialect::Thinking {
            keep_all,
            force_enabled,
            style: ThinkingStyle::EnabledDisabled,
            ..
        } => {
            assert!(keep_all);
            assert!(!force_enabled);
        }
        _ => panic!("kimi must use thinking dialect"),
    }
    let code = registry
        .resolve("moonshotai", "kimi-k2.7-code", Protocol::OpenAiChat, None)
        .unwrap();
    match code.request.reasoning {
        ReasoningDialect::Thinking {
            keep_all,
            force_enabled,
            ..
        } => {
            assert!(keep_all);
            assert!(force_enabled);
        }
        _ => panic!("kimi code must force thinking"),
    }
    let highspeed = registry
        .resolve(
            "moonshotai",
            "kimi-k2.7-code-highspeed",
            Protocol::OpenAiChat,
            None,
        )
        .unwrap();
    assert_eq!(highspeed.id.as_str(), "openai_chat/kimi_code");
    let k3 = registry
        .resolve("moonshotai", "kimi-k3", Protocol::OpenAiChat, None)
        .unwrap();
    match k3.request.reasoning {
        ReasoningDialect::EffortOnly {
            off_effort: Some(Effort::Low),
            force: true,
            ..
        } => {}
        _ => panic!("kimi k3 must be effort-only"),
    }
    let k31 = registry
        .resolve("moonshotai", "kimi-k3.1-pro", Protocol::OpenAiChat, None)
        .unwrap();
    assert_eq!(k31.id.as_str(), "openai_chat/kimi_k3");
    assert!(kimi.replay.reasoning && code.replay.reasoning && k3.replay.reasoning);
}

#[test]
fn exact_binding_wins_over_provider_and_standard_defaults() {
    let registry = DialectRegistry::builtin();
    let exact = registry
        .resolve("alibaba", "qwen-plus", Protocol::OpenAiChat, None)
        .unwrap();
    assert_eq!(exact.id.as_str(), "openai_chat/qwen");
    let generic = registry
        .resolve("alibaba", "some-other-model", Protocol::OpenAiChat, None)
        .unwrap();
    assert_eq!(generic.id.as_str(), "openai_chat/standard");
}

#[test]
fn explicit_bare_dialect_is_scoped_to_the_selected_protocol() {
    let registry = DialectRegistry::builtin();
    let resolved = registry
        .resolve(
            "deepseek",
            "deepseek-chat",
            Protocol::OpenAiChat,
            Some(&llm_client::DialectId::new("deepseek")),
        )
        .unwrap();
    assert_eq!(resolved.id.as_str(), "openai_chat/deepseek");
}

#[test]
fn effort_mapping_is_part_of_dialect() {
    assert_eq!(
        llm_client::dialect::map_effort(Effort::Medium, EffortMapping::DeepSeek),
        Effort::High
    );
    assert_eq!(
        llm_client::dialect::map_effort(Effort::Low, EffortMapping::Glm),
        Effort::High
    );
}
