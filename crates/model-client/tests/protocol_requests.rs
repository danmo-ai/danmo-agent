mod support;

use model_client::{
    ChatRequest, ContentPart, ImageSource, Message, ReasoningConfig, ReasoningReplay,
    ResolvedModel, Role, Tool, ToolCall,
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
    support::resolved(&server.uri(), provider, model, protocol, dialect)
}

fn chat_request() -> ChatRequest {
    ChatRequest {
        messages: vec![Message::user("hi")],
        reasoning: Some(ReasoningConfig {
            enabled: Some(true),
            effort: Some(model_client::Effort::Low),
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
    let kimi = model_client::LlmClient::builder(resolved(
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
    let glm = model_client::LlmClient::builder(resolved(
        &glm_server,
        "zai",
        "glm-5",
        "chat-completions",
        Some("glm"),
    ))
    .build()
    .unwrap();
    glm.chat(chat_request()).await.unwrap();
}

#[tokio::test]
async fn kimi_code_rejects_disable_instead_of_silently_rewriting_it() {
    let server = MockServer::start().await;
    let client = model_client::LlmClient::builder(resolved(
        &server,
        "moonshotai",
        "kimi-k2.7-code",
        "chat-completions",
        Some("kimi_code"),
    ))
    .build()
    .unwrap();
    let mut request = chat_request();
    request.reasoning.as_mut().unwrap().enabled = Some(false);
    let error = client.chat(request).await.unwrap_err();
    assert!(matches!(
        error,
        model_client::Error::UnsupportedCapability { .. }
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
    let client = model_client::LlmClient::builder(resolved(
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
    let client = model_client::LlmClient::builder(resolved(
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
async fn openai_chat_keeps_tool_results_contiguous_with_image_outputs() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_response()))
        .mount(&server)
        .await;
    let client = model_client::LlmClient::builder(resolved(
        &server,
        "deepseek",
        "deepseek-modern",
        "chat-completions",
        Some("deepseek"),
    ))
    .build()
    .unwrap();
    let mut assistant = Message::assistant("looking at renders");
    assistant.tool_calls.push(ToolCall::new(
        "call_1",
        "read_image",
        json!({"path":"a.png"}),
    ));
    assistant.tool_calls.push(ToolCall::new(
        "call_2",
        "read_image",
        json!({"path":"b.png"}),
    ));
    let mut tool_a = Message::tool("call_1", "Read image a.png");
    tool_a.name = Some("read_image".into());
    tool_a.content.push(ContentPart::Image {
        image: ImageSource::Base64 {
            media_type: "image/png".into(),
            data: "AA==".into(),
        },
    });
    let mut tool_b = Message::tool("call_2", "Read image b.png");
    tool_b.name = Some("read_image".into());
    tool_b.content.push(ContentPart::Image {
        image: ImageSource::Base64 {
            media_type: "image/png".into(),
            data: "BB==".into(),
        },
    });
    client
        .chat(ChatRequest {
            messages: vec![Message::user("go"), assistant, tool_a, tool_b],
            ..Default::default()
        })
        .await
        .unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let body: serde_json::Value = requests[0].body_json().unwrap();
    let messages = body["messages"].as_array().unwrap();
    let roles: Vec<_> = messages
        .iter()
        .map(|message| message["role"].as_str().unwrap())
        .collect();
    assert_eq!(
        roles,
        vec!["user", "assistant", "tool", "tool", "user", "user"]
    );
    assert_eq!(messages[2]["tool_call_id"], "call_1");
    assert_eq!(messages[3]["tool_call_id"], "call_2");
    assert_eq!(
        messages[4]["content"][0]["text"],
        "[Image output of tool read_image]"
    );
    assert_eq!(
        messages[4]["content"][1]["image_url"]["url"],
        "data:image/png;base64,AA=="
    );
    assert_eq!(
        messages[5]["content"][1]["image_url"]["url"],
        "data:image/png;base64,BB=="
    );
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
    let client = model_client::LlmClient::builder(resolved(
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
    let client = model_client::LlmClient::builder(resolved(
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

#[tokio::test]
async fn tool_choice_is_sent_only_with_tools() {
    for (protocol, endpoint, response) in [
        ("chat-completions", "/v1/chat/completions", chat_response()),
        (
            "responses",
            "/v1/responses",
            json!({"id":"r","status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}]}),
        ),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(endpoint))
            .respond_with(ResponseTemplate::new(200).set_body_json(response))
            .mount(&server)
            .await;
        let client = model_client::LlmClient::builder(resolved(
            &server, "openai", "gpt-test", protocol, None,
        ))
        .build()
        .unwrap();
        let plain = ChatRequest {
            messages: vec![Message::user("hi")],
            ..Default::default()
        };
        client.chat(plain.clone()).await.unwrap();
        client
            .chat(ChatRequest {
                tools: vec![Tool {
                    name: "look".into(),
                    description: None,
                    parameters: json!({"type":"object"}),
                }],
                ..plain
            })
            .await
            .unwrap();
        let sent = server.received_requests().await.unwrap();
        let body = |index: usize| sent[index].body_json::<serde_json::Value>().unwrap();
        assert!(
            body(0).get("tool_choice").is_none(),
            "{protocol}: {}",
            body(0)
        );
        assert_eq!(body(1)["tool_choice"], "auto", "{protocol}");
    }
}
