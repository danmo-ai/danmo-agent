use model_client::{
    dialect::{DialectRegistry, EffortMapping},
    DialectId, Effort, Protocol,
};

#[test]
fn explicit_bare_dialect_is_scoped_to_the_selected_protocol() {
    let registry = DialectRegistry::builtin();
    let resolved = registry
        .resolve(Protocol::OpenAiChat, Some(&DialectId::new("deepseek")))
        .unwrap();
    assert_eq!(resolved.id.as_str(), "openai_chat/deepseek");
}

#[test]
fn empty_dialect_falls_back_to_protocol_standard() {
    let registry = DialectRegistry::builtin();
    for protocol in [
        Protocol::OpenAiChat,
        Protocol::OpenAiResponses,
        Protocol::AnthropicMessages,
        Protocol::GeminiGenerateContent,
    ] {
        let resolved = registry.resolve(protocol, None).unwrap();
        assert_eq!(
            resolved.id.as_str(),
            format!("{}/standard", protocol.as_str())
        );
    }
}

#[test]
fn explicit_dialect_of_the_wrong_protocol_is_rejected() {
    let registry = DialectRegistry::builtin();
    let error = registry.resolve(
        Protocol::OpenAiResponses,
        Some(&DialectId::new("openai_chat/kimi_k3")),
    );
    assert!(error.is_err());
}

#[test]
fn unknown_explicit_dialect_is_rejected() {
    let registry = DialectRegistry::builtin();
    assert!(registry
        .resolve(Protocol::OpenAiChat, Some(&DialectId::new("nope")))
        .is_err());
}

#[test]
fn effort_mapping_is_part_of_dialect() {
    assert_eq!(
        model_client::dialect::map_effort(Effort::Medium, EffortMapping::DeepSeek),
        Effort::High
    );
    assert_eq!(
        model_client::dialect::map_effort(Effort::Low, EffortMapping::Glm),
        Effort::High
    );
}
