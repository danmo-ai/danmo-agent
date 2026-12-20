use model_client::{
    metadata::{
        ApiMetadata, Capabilities, Modalities, ModelLimit, ModelMetadata, ProviderMetadata,
        DEFAULT_CONTEXT_WINDOW, DEFAULT_MAX_OUTPUT_TOKENS, DEFAULT_REASONING_EFFORTS,
    },
    Effort, ProviderModelMetadata, ResolveOptions, Resolver,
};

fn metadata() -> ProviderModelMetadata {
    ProviderModelMetadata {
        provider: ProviderMetadata {
            id: "custom".into(),
            name: "Custom".into(),
            npm: None,
            api: Some("http://localhost:8080/v1".into()),
            env: vec![],
            extra: Default::default(),
        },
        model: ModelMetadata {
            id: "modern".into(),
            canonical_id: None,
            name: "Modern".into(),
            release_date: "2025-01-01".into(),
            status: None,
            modalities: Modalities {
                input: vec!["text".into(), "image".into()],
                output: vec!["text".into()],
            },
            capabilities: Capabilities {
                reasoning: Some(true),
                ..Default::default()
            },
            limit: None,
            cost: None,
            api: vec![ApiMetadata {
                protocol: "chat-completions".into(),
                base_url: Some("http://localhost:8080/v1".into()),
                ..Default::default()
            }],
            recommended_api: None,
            provider: None,
            extra: Default::default(),
        },
    }
}

#[test]
fn fills_post_2025_defaults_without_inventing_dialect_behavior() {
    let resolved = Resolver::builtin()
        .resolve_metadata(metadata(), ResolveOptions::default())
        .unwrap();
    assert_eq!(resolved.dialect.as_str(), "openai_chat/standard");
    assert_eq!(resolved.parameters.context_window, DEFAULT_CONTEXT_WINDOW);
    assert_eq!(resolved.parameters.context_window, 256_000);
    assert_eq!(resolved.parameters.max_input_tokens, 256_000);
    assert_eq!(
        resolved.parameters.max_output_tokens,
        DEFAULT_MAX_OUTPUT_TOKENS
    );
    assert!(resolved.parameters.supports_vision);
    assert!(resolved.parameters.reasoning.supported);
    assert!(resolved.parameters.reasoning.default_enabled);
    assert!(resolved.parameters.reasoning.allow_disable);
    assert_eq!(
        resolved.parameters.reasoning.available_efforts,
        DEFAULT_REASONING_EFFORTS
    );
    assert_eq!(
        resolved.parameters.reasoning.default_effort,
        Some(Effort::Medium)
    );
    assert_eq!(
        resolved.parameters.sources.context_window,
        model_client::ParameterSource::Post2025Default
    );
    assert_eq!(
        resolved.parameters.sources.max_output_tokens,
        model_client::ParameterSource::Post2025Default
    );
}

#[test]
fn declared_limits_and_efforts_win_over_defaults() {
    let mut input = metadata();
    input.model.limit = Some(ModelLimit {
        context: Some(128_000),
        input: Some(100_000),
        output: Some(8_192),
        extra: Default::default(),
    });
    input.model.capabilities.reasoning_options =
        vec![model_client::metadata::ReasoningOption::Effort {
            values: vec![Some(Effort::Low), Some(Effort::High)],
        }];
    let resolved = Resolver::builtin()
        .resolve_metadata(input, ResolveOptions::default())
        .unwrap();
    assert_eq!(resolved.parameters.context_window, 128_000);
    assert_eq!(resolved.parameters.max_input_tokens, 100_000);
    assert_eq!(resolved.parameters.max_output_tokens, 8_192);
    assert_eq!(
        resolved.parameters.reasoning.available_efforts,
        vec![Effort::Low, Effort::High]
    );
    assert_eq!(
        resolved.parameters.reasoning.default_effort,
        Some(Effort::High)
    );
    assert_eq!(
        resolved.parameters.sources.context_window,
        model_client::ParameterSource::Metadata
    );
    assert_eq!(
        resolved.parameters.sources.max_output_tokens,
        model_client::ParameterSource::Metadata
    );
}

#[test]
fn metadata_reasoning_default_is_preserved() {
    let mut input = metadata();
    input.model.capabilities.reasoning_options = vec![
        model_client::metadata::ReasoningOption::Toggle,
        model_client::metadata::ReasoningOption::Effort {
            values: vec![Some(Effort::Low), Some(Effort::High)],
        },
    ];
    input.model.capabilities.reasoning_default = Some(
        model_client::metadata::ReasoningDefault::Effort(Some(Effort::Low)),
    );
    let resolved = Resolver::builtin()
        .resolve_metadata(input, ResolveOptions::default())
        .unwrap();
    assert_eq!(
        resolved.parameters.reasoning.default_effort,
        Some(Effort::Low)
    );
    assert!(resolved.parameters.reasoning.allow_disable);
}

#[test]
fn non_reasoning_models_do_not_get_fake_effort_levels() {
    let mut input = metadata();
    input.model.capabilities.reasoning = Some(false);
    let resolved = Resolver::builtin()
        .resolve_metadata(input, ResolveOptions::default())
        .unwrap();
    assert!(!resolved.parameters.reasoning.supported);
    assert!(!resolved.parameters.reasoning.default_enabled);
    assert_eq!(resolved.parameters.reasoning.default_effort, None);
    assert!(resolved.parameters.reasoning.available_efforts.is_empty());
}
