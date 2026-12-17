use llm_client::{
    metadata::ModelsDevV2Input, ChatRequest, ContentPart, DialectId, EndpointOverride, ImageSource,
    Message, ModelsDevV2Adapter, ReasoningConfig, ReasoningReplay, ResolveOptions, ResolvedModel,
    Resolver, Role, Tool, ToolCall,
};
use serde_json::json;
use wiremock::{
    matchers::{body_partial_json, method, path},
    Mock, MockServer, ResponseTemplate,
};

fn resolved(
    server: &MockServer,
    provider: &str,
    model: &str,
    protocol: &str,
    dialect: Option<&str>,
) -> ResolvedModel {
    let provider_json = json!({"id":provider,"name":provider});
    let model_json = json!({
        "id":model,"name":model,"release_date":"2025-06-01",
        "modalities":{"input":["text","image"],"output":["text"]},
        "capabilities":{"tools":{"supported":true},"reasoning":{"supported":true,"toggle":true,"effort":["minimal","low","medium","high","xhigh","max"]}},
        "api":{protocol:{"base_url":format!("{}/v1", server.uri())}}
    });
    let options = ResolveOptions {
        endpoint: EndpointOverride {
            dialect: dialect.map(DialectId::from),
            ..Default::default()
        },
    };
    Resolver::builtin()
        .resolve(
            &ModelsDevV2Adapter,
            ModelsDevV2Input::new(provider_json, model_json),
            options,
        )
        .unwrap()
}

fn chat_request() -> ChatRequest {
    ChatRequest {
        messages: vec![Message::user("hi")],
        reasoning: Some(ReasoningConfig {
            enabled: Some(true),
            effort: Some(llm_client::Effort::Low),
            budget_tokens: None,
        }),
        ..Default::default()
    }
}
fn chat_response() -> serde_json::Value {
    json!({"id":"c","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]})
}

#[tokio::test]
async fn kimi_and_glm_emit_their_actual_dialect_fields() {
    let kimi_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_partial_json(
            json!({"thinking":{"type":"enabled","keep":"all"}}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_response()))
        .mount(&kimi_server)
        .await;
    let kimi = llm_client::LlmClient::builder(resolved(
        &kimi_server,
        "moonshotai",
        "kimi-k3.5",
        "chat-completions",
        Some("openai_chat/kimi"),
    ))
    .build()
    .unwrap();
    kimi.chat(chat_request()).await.unwrap();

    let glm_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_partial_json(
            json!({"thinking":{"type":"enabled"},"clear_thinking":false,"reasoning_effort":"high"}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_response()))
        .mount(&glm_server)
        .await;
    let glm = llm_client::LlmClient::builder(resolved(
        &glm_server,
        "zai",
        "glm-5",
        "chat-completions",
        None,
    ))
    .build()
    .unwrap();
    glm.chat(chat_request()).await.unwrap();
}

#[tokio::test]
async fn kimi_code_rejects_disable_instead_of_silently_rewriting_it() {
    let server = MockServer::start().await;
    let client = llm_client::LlmClient::builder(resolved(
        &server,
        "moonshotai",
        "kimi-k2.7-code",
        "chat-completions",
        None,
    ))
    .build()
    .unwrap();
    let mut request = chat_request();
    request.reasoning.as_mut().unwrap().enabled = Some(false);
    let error = client.chat(request).await.unwrap_err();
    assert!(matches!(
        error,
        llm_client::Error::UnsupportedCapability { .. }
    ));
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
}

#[tokio::test]
async fn standard_chat_defaults_to_modern_max_completion_tokens() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_partial_json(json!({"max_completion_tokens":64})))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_response()))
        .mount(&server)
        .await;
    let client = llm_client::LlmClient::builder(resolved(
        &server,
        "custom",
        "modern",
        "chat-completions",
        None,
    ))
    .build()
    .unwrap();
    let mut request = chat_request();
    request.max_tokens = Some(64);
    client.chat(request).await.unwrap();
}

#[tokio::test]
async fn responses_sends_sampling_and_tool_image_output() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .and(body_partial_json(json!({
            "temperature":0.2,"top_p":0.8,
            "input":[{"type":"function_call_output","call_id":"call1","output":[
                {"type":"input_text","text":"image follows"},
                {"type":"input_image","image_url":{"url":"data:image/png;base64,AA=="}}
            ]}]
        })))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"id":"r","status":"completed","output":[]})),
        )
        .mount(&server)
        .await;
    let client = llm_client::LlmClient::builder(resolved(
        &server,
        "openai",
        "gpt-modern",
        "responses",
        None,
    ))
    .build()
    .unwrap();
    let mut tool = Message::tool("call1", "image follows");
    tool.content.push(ContentPart::Image {
        image: ImageSource::Base64 {
            media_type: "image/png".into(),
            data: "AA==".into(),
        },
    });
    client
        .chat(ChatRequest {
            messages: vec![tool],
            temperature: Some(0.2),
            top_p: Some(0.8),
            ..Default::default()
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn anthropic_replays_only_signed_thinking_and_marks_cache_breakpoints() {
    let server = MockServer::start().await;
    Mock::given(method("POST")).and(path("/v1/messages"))
        .and(body_partial_json(json!({
            "system":[{"type":"text","text":"system","cache_control":{"type":"ephemeral"}}],
            "tools":[{"name":"lookup","input_schema":{"type":"object"},"cache_control":{"type":"ephemeral"}}],
            "messages":[
                {"role":"assistant","content":"unsigned is not replayed"},
                {"role":"assistant","content":[
                    {"type":"thinking","thinking":"signed","signature":"sig"},
                    {"type":"tool_use","id":"call1","name":"lookup","input":{}}
                ]}
            ]
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id":"a","content":[],"stop_reason":"end_turn"}))).mount(&server).await;
    let client = llm_client::LlmClient::builder(resolved(
        &server,
        "anthropic",
        "claude-modern",
        "messages",
        None,
    ))
    .build()
    .unwrap();
    let mut unsigned = Message::assistant("unsigned is not replayed");
    unsigned.reasoning = Some(ReasoningReplay {
        text: Some("must not appear".into()),
        signature: None,
        redacted: None,
    });
    let mut signed = Message::new(Role::Assistant, vec![]);
    signed.reasoning = Some(ReasoningReplay {
        text: Some("signed".into()),
        signature: Some("sig".into()),
        redacted: None,
    });
    signed
        .tool_calls
        .push(ToolCall::new("call1", "lookup", json!({})));
    client
        .chat(ChatRequest {
            messages: vec![Message::system("system"), unsigned, signed],
            tools: vec![Tool {
                name: "lookup".into(),
                description: None,
                parameters: json!({"type":"object"}),
            }],
            ..Default::default()
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn gemini_uses_json_schema_tool_declarations() {
    let server = MockServer::start().await;
    Mock::given(method("POST")).and(path("/v1/models/gemini-modern:generateContent"))
        .and(body_partial_json(json!({"tools":[{"functionDeclarations":[{"name":"lookup","parametersJsonSchema":{"type":"object"}}]}]})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"candidates":[{"content":{"role":"model","parts":[{"text":"ok"}]},"finishReason":"STOP"}]}))).mount(&server).await;
    let client = llm_client::LlmClient::builder(resolved(
        &server,
        "google",
        "gemini-modern",
        "generate-content",
        None,
    ))
    .build()
    .unwrap();
    client
        .chat(ChatRequest {
            messages: vec![Message::user("hi")],
            tools: vec![Tool {
                name: "lookup".into(),
                description: None,
                parameters: json!({"type":"object"}),
            }],
            ..Default::default()
        })
        .await
        .unwrap();
}
