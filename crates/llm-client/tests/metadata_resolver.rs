use llm_client::{
    metadata::{
        ApiMetadata, Capabilities, MetadataAdapter, Modalities, ModelMetadata, ModelsDevV2Input,
        ProviderMetadata,
    },
    DialectRegistry, IdentityAdapter, ModelRef, Protocol,
    ProviderMetadata as PublicProviderMetadata, ProviderModelMetadata, ResolveOptions, Resolver,
};
use serde_json::{json, Value};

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

#[test]
fn models_dev_v2_is_only_one_metadata_adapter() {
    let provider = json!({"id":"moonshotai","name":"Moonshot AI","env":["MOONSHOT_API_KEY"]});
    let model = json!({
        "id":"kimi-k3", "name":"Kimi K3", "release_date":"2026-01-01",
        "modalities":{"input":["text"],"output":["text"]},
        "capabilities":{"tools":{"supported":true},"reasoning":{"supported":true,"effort":["low","high"]}},
        "api":{"chat-completions":{"base_url":"https://api.moonshot.ai/v1","compatibility":{"reasoning_field":"reasoning_content","max_tokens_field":"max_tokens"}}},
        "recommended_api":"chat-completions"
    });
    let resolved = Resolver::builtin()
        .resolve(
            &llm_client::ModelsDevV2Adapter,
            ModelsDevV2Input::new(provider, model),
            ResolveOptions::default(),
        )
        .unwrap();
    assert_eq!(resolved.protocol, Protocol::OpenAiChat);
    assert_eq!(resolved.dialect.as_str(), "openai_chat/kimi_k3");
    assert_eq!(
        resolved.dialect_spec.response.reasoning_field.as_deref(),
        Some("reasoning_content")
    );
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
    fn adapt(&self, row: Self::Source) -> llm_client::Result<ProviderModelMetadata> {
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
fn custom_registry_and_explicit_overrides_are_deterministic() {
    let mut registry = DialectRegistry::builtin();
    registry.bind("custom", Some("agent-model"), Protocol::OpenAiChat, "kimi");
    let resolved = Resolver::new(registry)
        .resolve(
            &IdentityAdapter,
            modern_model("custom", "agent-model", "chat-completions"),
            ResolveOptions::default(),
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
fn model_ref_is_just_an_upstream_lookup_key() {
    let reference = ModelRef {
        provider: "moonshotai".into(),
        model: "kimi-k3".into(),
    };
    assert_eq!(reference.provider, "moonshotai");
    let _: Option<Value> = None;
    let _: Option<PublicProviderMetadata> = None;
}
