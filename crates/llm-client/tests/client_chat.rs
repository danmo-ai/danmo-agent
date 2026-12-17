use futures_util::StreamExt;
use llm_client::{
    metadata::ModelsDevV2Input, ChatEvent, ChatRequest, Credential, Effort, Message,
    ModelsDevV2Adapter, ReasoningConfig, ResolveOptions, Resolver,
};
use serde_json::{json, Value};
use wiremock::{
    matchers::{body_partial_json, header, method, path},
    Mock, MockServer, ResponseTemplate,
};

fn resolved(url: &str, provider: &str, model: &str) -> llm_client::ResolvedModel {
    let provider_json = json!({"id":provider,"name":provider});
    let model_json = json!({
        "id":model,"name":model,"release_date":"2025-06-01",
        "modalities":{"input":["text"],"output":["text"]},
        "capabilities":{"tools":{"supported":true},"reasoning":{"supported":true,"toggle":true,"effort":["low","high"]}},
        "api":{"chat-completions":{"base_url":format!("{url}/v1"),"compatibility":{"reasoning_field":"reasoning_content","max_tokens_field":"max_tokens"}}},
        "recommended_api":"chat-completions"
    });
    Resolver::builtin()
        .resolve(
            &ModelsDevV2Adapter,
            ModelsDevV2Input::new(provider_json, model_json),
            ResolveOptions::default(),
        )
        .unwrap()
}

#[tokio::test]
async fn chat_applies_dialect_auth_and_decodes_response() {
    let server = MockServer::start().await;
    Mock::given(method("POST")).and(path("/v1/chat/completions")).and(header("authorization", "Bearer secret"))
        .and(body_partial_json(json!({"model":"deepseek-chat","thinking":{"type":"enabled"},"reasoning_effort":"high","max_tokens":128})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id":"chat-1","model":"deepseek-chat","choices":[{"index":0,"message":{"role":"assistant","content":"hello","reasoning_content":"think"},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":10,"completion_tokens":3,"total_tokens":13,"prompt_cache_hit_tokens":4,"prompt_cache_miss_tokens":6}
        }))).mount(&server).await;
    let client =
        llm_client::LlmClient::builder(resolved(&server.uri(), "deepseek", "deepseek-chat"))
            .credential(Credential::bearer("secret"))
            .build()
            .unwrap();
    let response = client
        .chat(ChatRequest {
            messages: vec![Message::user("hi")],
            max_tokens: Some(128),
            reasoning: Some(ReasoningConfig {
                enabled: Some(true),
                effort: Some(Effort::High),
                budget_tokens: None,
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(response.content, "hello");
    assert_eq!(response.reasoning, "think");
    assert_eq!(response.usage.unwrap().cache_read_tokens, 4);
}

#[tokio::test]
async fn chat_stream_decodes_text_reasoning_tools_and_usage() {
    let server = MockServer::start().await;
    let body = concat!(
        "data: {\"id\":\"s1\",\"choices\":[{\"delta\":{\"reasoning_content\":\"think\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call1\",\"type\":\"function\",\"function\":{\"name\":\"lookup\",\"arguments\":\"{\\\"q\\\":\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"x\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":2,\"completion_tokens\":1,\"total_tokens\":3}}\n\n",
        "data: [DONE]\n\n"
    );
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_partial_json(json!({"stream":true})))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
        .mount(&server)
        .await;
    let client =
        llm_client::LlmClient::builder(resolved(&server.uri(), "deepseek", "deepseek-chat"))
            .build()
            .unwrap();
    let mut stream = client
        .chat_stream(ChatRequest {
            messages: vec![Message::user("hi")],
            ..Default::default()
        })
        .await
        .unwrap();
    let mut events = vec![];
    while let Some(event) = stream.next().await {
        events.push(event.unwrap());
    }
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ChatEvent::TextDelta(text) if text == "hello")),
        "{events:?}"
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ChatEvent::ReasoningDelta(text) if text == "think")),
        "{events:?}"
    );
    assert!(events.iter().any(|event| matches!(event, ChatEvent::ToolCallFinished(call) if call.raw_arguments == "{\"q\":\"x\"}")), "{events:?}");
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ChatEvent::Usage(_))),
        "{events:?}"
    );
    assert!(
        matches!(events.last(), Some(ChatEvent::Finished(_))),
        "{events:?}"
    );
}

#[tokio::test]
async fn preserves_structured_http_errors() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "7")
                .insert_header("x-request-id", "req-1")
                .set_body_json(json!({"error":{"message":"slow down"}})),
        )
        .mount(&server)
        .await;
    let client =
        llm_client::LlmClient::builder(resolved(&server.uri(), "deepseek", "deepseek-chat"))
            .build()
            .unwrap();
    let error = client
        .chat(ChatRequest {
            messages: vec![Message::user("hi")],
            ..Default::default()
        })
        .await
        .unwrap_err();
    match error {
        llm_client::Error::Http {
            status,
            retry_after,
            request_id,
            ..
        } => {
            assert_eq!(status, 429);
            assert_eq!(retry_after.unwrap().as_secs(), 7);
            assert_eq!(request_id.as_deref(), Some("req-1"));
        }
        other => panic!("unexpected error: {other}"),
    }
    let _: Option<Value> = None;
}
