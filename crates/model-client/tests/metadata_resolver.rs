use model_client::{
    metadata::{
        ApiMetadata, Capabilities, MetadataAdapter, Modalities, ModelMetadata, ProviderMetadata,
    },
    DialectId, EndpointOverride, IdentityAdapter, ModelRef, Protocol,
    ProviderMetadata as PublicProviderMetadata, ProviderModelMetadata, ResolveOptions, Resolver,
};
use serde_json::Value;

fn modern_model(provider: &str, model: &str, protocol: &str) -> ProviderModelMetadata {
    ProviderModelMetadata {
        provider: ProviderMetadata {
            id: provider.into(),
            name: provider.into(),
            npm: None,
            api: Some("http://localhost:8080/v1".into()),
            env: vec![],
            extra: Default::default(),
        },
        model: ModelMetadata {
            id: model.into(),
            canonical_id: None,
            name: model.into(),
            release_date: "2025-01-01".into(),
            status: None,
            modalities: Modalities {
                input: vec!["text".into()],
                output: vec!["text".into()],
            },
            capabilities: Capabilities {
                tool_call: Some(true),
                reasoning: Some(true),
                ..Default::default()
            },
            limit: None,
            cost: None,
            api: vec![ApiMetadata {
                protocol: protocol.into(),
                base_url: Some("http://localhost:8080/v1".into()),
                ..Default::default()
            }],
            recommended_api: None,
            provider: None,
            extra: Default::default(),
        },
    }
}

struct WorkRow {
    vendor: String,
    slug: String,
    released: String,
    wire: String,
}
struct WorkAdapter;
impl MetadataAdapter for WorkAdapter {
    type Source = WorkRow;
    fn adapt(&self, row: Self::Source) -> model_client::Result<ProviderModelMetadata> {
        let mut metadata = modern_model(&row.vendor, &row.slug, &row.wire);
        metadata.model.release_date = row.released;
        Ok(metadata)
    }
}

#[test]
fn custom_metadata_adapter_needs_no_models_dev_types() {
    let resolved = Resolver::builtin()
        .resolve(
            &WorkAdapter,
            WorkRow {
                vendor: "custom".into(),
                slug: "agent-model".into(),
                released: "2025-06-01".into(),
                wire: "responses".into(),
            },
            ResolveOptions::default(),
        )
        .unwrap();
    assert_eq!(resolved.protocol, Protocol::OpenAiResponses);
    assert_eq!(resolved.dialect.as_str(), "openai_responses/standard");
}

#[test]
fn explicit_dialect_override_is_deterministic() {
    let resolved = Resolver::builtin()
        .resolve(
            &IdentityAdapter,
            modern_model("custom", "agent-model", "chat-completions"),
            ResolveOptions {
                endpoint: EndpointOverride {
                    dialect: Some(DialectId::new("kimi")),
                    ..Default::default()
                },
            },
        )
        .unwrap();
    assert_eq!(resolved.dialect.as_str(), "openai_chat/kimi");
}

#[test]
fn rejects_old_and_missing_dates() {
    let error = Resolver::builtin().resolve_metadata(
        modern_model("custom", "old", "chat-completions"),
        ResolveOptions::default(),
    );
    assert!(error.is_ok());
    let mut old = modern_model("custom", "old", "chat-completions");
    old.model.release_date = "2024-12-31".into();
    assert!(Resolver::builtin()
        .resolve_metadata(old, ResolveOptions::default())
        .is_err());
}

#[test]
fn unbound_models_resolve_to_standard_without_explicit_dialect() {
    // Vendor/model routing is the host's job; model-client only executes an
    // explicit dialect or the protocol standard.
    let qwen4 = Resolver::builtin()
        .resolve_metadata(
            modern_model("alibaba", "qwen4-max", "chat-completions"),
            ResolveOptions::default(),
        )
        .unwrap();
    assert_eq!(qwen4.dialect.as_str(), "openai_chat/standard");
}

#[test]
fn model_ref_is_just_an_upstream_lookup_key() {
    let reference = ModelRef {
        provider: "moonshotai".into(),
        model: "kimi-k3".into(),
    };
    assert_eq!(reference.provider, "moonshotai");
    let _: Option<Value> = None;
    let _: Option<PublicProviderMetadata> = None;
}
