use model_client::{
    metadata::{ApiMetadata, Capabilities, Modalities, ModelMetadata, ProviderMetadata},
    ProviderModelMetadata, ResolveOptions, Resolver,
};

fn main() -> model_client::Result<()> {
    // Any upstream catalog can construct this neutral structure. No models.dev
    // endpoint or JSON document is required by the resolver.
    let metadata = ProviderModelMetadata {
        provider: ProviderMetadata {
            id: "my-catalog".into(),
            name: "My Catalog".into(),
            npm: None,
            api: Some("http://127.0.0.1:8080/v1".into()),
            env: vec![],
            extra: Default::default(),
        },
        model: ModelMetadata {
            id: "agent-2026".into(),
            canonical_id: None,
            name: "Agent 2026".into(),
            release_date: "2026-01-15".into(),
            status: None,
            modalities: Modalities {
                input: vec!["text".into()],
                output: vec!["text".into()],
            },
            capabilities: Capabilities {
                tool_call: Some(true),
                reasoning: Some(false),
                ..Default::default()
            },
            limit: None,
            cost: None,
            api: vec![ApiMetadata {
                protocol: "chat-completions".into(),
                base_url: Some("http://127.0.0.1:8080/v1".into()),
                ..Default::default()
            }],
            recommended_api: None,
            provider: None,
            extra: Default::default(),
        },
    };
    let resolved = Resolver::builtin().resolve_metadata(metadata, ResolveOptions::default())?;
    println!(
        "{}: {} via {}",
        resolved.model_id,
        resolved.protocol.as_str(),
        resolved.dialect
    );
    Ok(())
}
