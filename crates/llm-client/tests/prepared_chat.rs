use futures_util::StreamExt;
use llm_client::{
    metadata::ModelsDevV2Input, ChatRequest, EffectiveParameter, Effort, Message,
    ModelsDevV2Adapter, ParameterSource, Protocol, ReasoningConfig, ResolveOptions, ResolvedModel,
    Resolver,
};
use serde_json::json;
use wiremock::{
    matchers::{body_partial_json, method, path},
    Mock, MockServer, ResponseTemplate,
};

fn resolved(server: &MockServer, provider: &str, model: &str, protocol: &str) -> ResolvedModel {
    let provider = json!({"id":provider,"name":provider});
    let model = json!({
        "id":model,"name":model,"release_date":"2025-06-01",
        "modalities":{"input":["text"],"output":["text"]},
        "capabilities":{"tools":{"supported":true},"reasoning":{"supported":true,"toggle":true,"effort":["minimal","low","medium","high","xhigh","max"]}},
        "api":{protocol:{"base_url":format!("{}/v1",server.uri())}}
    });
    Resolver::builtin()
        .resolve(
            &ModelsDevV2Adapter,
            ModelsDevV2Input::new(provider, model),
            ResolveOptions::default(),
        )
        .unwrap()
}
fn reasoning(
    enabled: Option<bool>,
    effort: Option<Effort>,
    budget: Option<u64>,
) -> Option<ReasoningConfig> {
    Some(ReasoningConfig {
        enabled,
        effort,
        budget_tokens: budget,
    })
}

#[tokio::test]
async fn deepseek_effective_effort_is_shared_by_preview_response_and_wire_body() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_partial_json(json!({"reasoning_effort":"high"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"id":"c","choices":[{"message":{"content":"ok"},"finish_reason":"stop"}]}),
        ))
        .mount(&server)
        .await;
    let client = llm_client::LlmClient::builder(resolved(
        &server,
        "deepseek",
        "deepseek-chat",
        "chat-completions",
    ))
    .build()
    .unwrap();
    let request = ChatRequest {
        messages: vec![Message::user("hi")],
        reasoning: reasoning(Some(true), Some(Effort::Medium), None),
        ..Default::default()
    };
    let prepared = client.prepare_chat(request.clone()).unwrap();
    assert_eq!(
        prepared.reasoning.effective.unwrap().effort,
        Some(Effort::High)
    );
    assert_eq!(prepared.reasoning.source, ParameterSource::DialectMapped);
    let response = client.chat(request).await.unwrap();
    let effective = response.effective.unwrap();
    assert_eq!(
        effective.reasoning.effective.unwrap().effort,
        Some(Effort::High)
    );
    assert_eq!(effective.protocol, Protocol::OpenAiChat);
}

#[tokio::test]
async fn kimi_k3_off_is_reported_as_effective_low_reasoning() {
    let server = MockServer::start().await;
    let client = llm_client::LlmClient::builder(resolved(
        &server,
        "moonshotai",
        "kimi-k3",
        "chat-completions",
    ))
    .build()
    .unwrap();
    let prepared = client
        .prepare_chat(ChatRequest {
            messages: vec![Message::user("hi")],
            reasoning: reasoning(Some(false), None, None),
            ..Default::default()
        })
        .unwrap();
    let effective = prepared.reasoning.effective.unwrap();
    assert_eq!(effective.enabled, Some(true));
    assert_eq!(effective.effort, Some(Effort::Low));
    assert_eq!(prepared.reasoning.source, ParameterSource::DialectMapped);
}

#[tokio::test]
async fn provider_defaults_are_explicit_instead_of_fake_effective_values() {
    let server = MockServer::start().await;
    let client =
        llm_client::LlmClient::builder(resolved(&server, "custom", "modern", "chat-completions"))
            .build()
            .unwrap();
    let prepared = client
        .prepare_chat(ChatRequest {
            messages: vec![Message::user("hi")],
            ..Default::default()
        })
        .unwrap();
    assert!(prepared.max_output_tokens.is_provider_default());
    assert_eq!(prepared.reasoning.effective, None);
    assert_eq!(prepared.reasoning.source, ParameterSource::ProviderDefault);
}

#[tokio::test]
async fn anthropic_budget_updates_effective_max_output_and_anthropic_has_a_required_default() {
    let server = MockServer::start().await;
    let client =
        llm_client::LlmClient::builder(resolved(&server, "anthropic", "claude-modern", "messages"))
            .build()
            .unwrap();
    let prepared = client
        .prepare_chat(ChatRequest {
            messages: vec![Message::user("hi")],
            ..Default::default()
        })
        .unwrap();
    match prepared.max_output_tokens {
        EffectiveParameter::Value {
            value: 4_096,
            source: ParameterSource::ProviderDefault,
        } => {}
        ref other => panic!("unexpected default: {other:?}"),
    }
    let prepared = client
        .prepare_chat(ChatRequest {
            messages: vec![Message::user("hi")],
            reasoning: reasoning(Some(true), None, Some(40_000)),
            ..Default::default()
        })
        .unwrap();
    match prepared.max_output_tokens {
        EffectiveParameter::Value {
            value: 44_096,
            source: ParameterSource::DialectMapped,
        } => {}
        ref other => panic!("unexpected adjusted max output: {other:?}"),
    }
    let prepared = client
        .prepare_chat(ChatRequest {
            messages: vec![Message::user("hi")],
            max_tokens: Some(1_000),
            reasoning: reasoning(Some(true), None, Some(40_000)),
            ..Default::default()
        })
        .unwrap();
    match prepared.max_output_tokens {
        EffectiveParameter::Value {
            value: 44_096,
            source: ParameterSource::DialectMapped,
        } => {}
        ref other => panic!("explicit max output was not adjusted consistently: {other:?}"),
    }
}

#[tokio::test]
async fn gemini_effort_and_stream_effective_parameters_match_the_codec() {
    let server = MockServer::start().await;
    Mock::given(method("POST")).and(path("/v1/models/gemini-modern:streamGenerateContent"))
        .and(body_partial_json(json!({"generationConfig":{"thinkingConfig":{"thinkingLevel":"high","includeThoughts":true}}})))
        .respond_with(ResponseTemplate::new(200).set_body_string("data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}\n\n"))
        .mount(&server).await;
    let client = llm_client::LlmClient::builder(resolved(
        &server,
        "google",
        "gemini-modern",
        "generate-content",
    ))
    .build()
    .unwrap();
    let request = ChatRequest {
        messages: vec![Message::user("hi")],
        reasoning: reasoning(Some(true), Some(Effort::XHigh), None),
        ..Default::default()
    };
    let prepared = client.prepare_chat(request.clone()).unwrap();
    assert_eq!(
        prepared.reasoning.effective.unwrap().effort,
        Some(Effort::High)
    );
    let mut stream = client.chat_stream(request).await.unwrap();
    assert_eq!(
        stream
            .effective()
            .unwrap()
            .reasoning
            .effective
            .as_ref()
            .unwrap()
            .effort,
        Some(Effort::High)
    );
    while stream.next().await.transpose().unwrap().is_some() {}
}
