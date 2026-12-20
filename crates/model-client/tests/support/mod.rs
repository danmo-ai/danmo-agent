use model_client::{
    metadata::{
        ApiMetadata, Capabilities, CompatibilityMetadata, Modalities, ModelMetadata,
        ProviderMetadata, ReasoningOption,
    },
    DialectId, EndpointOverride, ProviderModelMetadata, ResolveOptions, ResolvedModel, Resolver,
};

pub fn resolved(
    url: &str,
    provider: &str,
    model: &str,
    protocol: &str,
    dialect: Option<&str>,
) -> ResolvedModel {
    let metadata = ProviderModelMetadata {
        provider: ProviderMetadata {
            id: provider.into(),
            name: provider.into(),
            npm: None,
            api: None,
            env: vec![],
            extra: Default::default(),
        },
        model: ModelMetadata {
            id: model.into(),
            canonical_id: None,
            name: model.into(),
            release_date: "2025-06-01".into(),
            status: None,
            modalities: Modalities {
                input: vec!["text".into(), "image".into()],
                output: vec!["text".into()],
            },
            capabilities: Capabilities {
                tool_call: Some(true),
                reasoning: Some(true),
                reasoning_options: vec![
                    ReasoningOption::Toggle,
                    ReasoningOption::Effort {
                        values: vec![
                            Some(model_client::Effort::Low),
                            Some(model_client::Effort::High),
                        ],
                    },
                ],
                ..Default::default()
            },
            limit: None,
            cost: None,
            api: vec![ApiMetadata {
                protocol: protocol.into(),
                base_url: Some(format!("{url}/v1")),
                compatibility: CompatibilityMetadata {
                    reasoning_field: (provider == "deepseek").then(|| "reasoning_content".into()),
                    max_tokens_field: (provider == "deepseek").then(|| "max_tokens".into()),
                },
                ..Default::default()
            }],
            recommended_api: Some(protocol.into()),
            provider: None,
            extra: Default::default(),
        },
    };
    Resolver::builtin()
        .resolve_metadata(
            metadata,
            ResolveOptions {
                endpoint: EndpointOverride {
                    dialect: dialect.map(DialectId::from),
                    ..Default::default()
                },
            },
        )
        .unwrap()
}
