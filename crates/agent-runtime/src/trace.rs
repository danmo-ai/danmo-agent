use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use agent_core::{RunTrace, TraceExchange};
use async_trait::async_trait;
use llm_types::{
    usage::Usage, ChatRequest, ChatResponse, Message, Role, Tool, ToolCall, ToolChoice,
};
use serde_json::{json, Value};

use crate::{
    ApprovalHandler, ChatProvider, EventSink, RunConfig, RunError, SteerSource, ToolHandler,
    ToolResult, TurnContext, TurnLog, TurnRunner,
};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
pub struct TraceChatProvider {
    responses: Mutex<VecDeque<Result<ChatResponse, RunError>>>,
    exchanges: Mutex<Vec<TraceExchange>>,
    high_risk_tools: Mutex<Vec<String>>,
}
impl TraceChatProvider {
    pub fn exchanges(&self) -> Vec<TraceExchange> {
        self.exchanges.lock().unwrap().clone()
    }
    pub fn with_responses(responses: Vec<ChatResponse>) -> Self {
        Self::with_results(responses.into_iter().map(Ok).collect())
    }
    pub fn with_results(responses: Vec<Result<ChatResponse, RunError>>) -> Self {
        Self {
            responses: Mutex::new(responses.into()),
            exchanges: Mutex::new(vec![]),
            high_risk_tools: Mutex::new(vec![]),
        }
    }
    pub fn text(content: &str) -> ChatResponse {
        ChatResponse {
            content: content.into(),
            raw: Value::Null,
            ..Default::default()
        }
    }
    pub fn tool_call(id: &str, name: &str) -> ChatResponse {
        ChatResponse {
            tool_calls: vec![ToolCall::new(id, name, json!({}))],
            raw: Value::Null,
            ..Default::default()
        }
    }
    pub fn parallel_tool_calls(calls: &[(&str, &str)]) -> ChatResponse {
        ChatResponse {
            tool_calls: calls
                .iter()
                .map(|(id, name)| ToolCall::new(*id, *name, json!({})))
                .collect(),
            raw: Value::Null,
            ..Default::default()
        }
    }
}

#[async_trait]
impl ChatProvider for TraceChatProvider {
    async fn chat(
        &self,
        request: ChatRequest,
        _cancellation: CancellationToken,
    ) -> Result<ChatResponse, RunError> {
        let title_request = request.messages.first().is_some_and(|message| {
            message.role == Role::System
                && message
                    .text_content()
                    .contains("You are a session title generator")
        });
        let result = if title_request {
            Ok(Self::text("Generated Title"))
        } else {
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Ok(Self::text("done")))
        };
        let (mut response, error) = match &result {
            Ok(response) => (go_response(response), String::new()),
            Err(error) => (go_response(&ChatResponse::default()), error.to_string()),
        };
        if !error.is_empty() {
            response["Done"] = json!(false);
        }
        let exchange = TraceExchange {
            request: go_request(
                "mock/model",
                &request,
                &self.high_risk_tools.lock().unwrap(),
            ),
            response,
            error,
        };
        self.exchanges.lock().unwrap().push(exchange);
        result
    }
}

#[derive(Default)]
pub struct TraceEventSink {
    events: Mutex<Vec<Value>>,
    sequence: Mutex<i64>,
}
impl TraceEventSink {
    pub fn events(&self) -> Vec<Value> {
        self.events.lock().unwrap().clone()
    }
}
impl EventSink for TraceEventSink {
    fn publish(&self, session_id: &str, turn_id: &str, typ: &str, payload: Value) {
        let mut sequence = self.sequence.lock().unwrap();
        *sequence += 1;
        self.events.lock().unwrap().push(json!({
            "seq":*sequence,"type":typ,"sessionId":session_id,"turnId":turn_id,
            "payload":payload,"createdAt":"0001-01-01T00:00:00Z",
        }));
    }
    fn events_since(&self, session_id: &str) -> Vec<Value> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| event["sessionId"] == session_id)
            .cloned()
            .collect()
    }
}

#[derive(Default)]
pub struct TraceTurnLog {
    entries: Mutex<Vec<Value>>,
}
impl TurnLog for TraceTurnLog {
    fn append(&self, typ: &str, data: Value) -> Result<(), RunError> {
        self.entries
            .lock()
            .unwrap()
            .push(json!({"type":typ,"data":data}));
        Ok(())
    }
}

pub struct TraceToolHandler {
    pub name: String,
    pub delay_ms: u64,
    pub cancel: bool,
    pub content: String,
    pub high_risk: bool,
    pub error: Option<String>,
    pub panic: Option<String>,
    pub classification: agent_core::ToolClassification,
}
impl TraceToolHandler {
    pub fn new(name: &str) -> Self {
        Self {
            name: name.into(),
            delay_ms: 0,
            cancel: false,
            content: format!("{name}-ok"),
            high_risk: false,
            error: None,
            panic: None,
            classification: agent_core::ToolClassification {
                kind: if name == "ask_user" {
                    agent_core::ToolKind::Interaction
                } else {
                    agent_core::ToolKind::Utility
                },
                access: vec![],
                trust: agent_core::ToolTrust::TrustedLocal,
            },
        }
    }
}
#[async_trait]
impl ToolHandler for TraceToolHandler {
    fn name(&self) -> &str {
        &self.name
    }
    fn schema(&self) -> Tool {
        Tool {
            name: self.name.clone(),
            description: Some(self.name.clone()),
            parameters: json!({"type":"object"}),
        }
    }
    fn risk_high(&self) -> bool {
        self.high_risk
    }
    fn classification(&self) -> agent_core::ToolClassification {
        self.classification.clone()
    }
    async fn execute(
        &self,
        _arguments: Value,
        _context: &agent_core::ToolContext,
        cancellation: CancellationToken,
    ) -> Result<ToolResult, RunError> {
        if self.cancel {
            cancellation.cancel();
        }
        if self.delay_ms > 0 {
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_millis(self.delay_ms)) => {},
                _ = cancellation.cancelled() => return Err(RunError::Cancelled),
            }
        }
        if self.cancel {
            cancellation.cancelled().await;
            return Err(RunError::Cancelled);
        }
        if let Some(message) = &self.panic {
            panic!("{message}");
        }
        if let Some(message) = &self.error {
            return Err(RunError::Tool(message.clone()));
        }
        Ok(ToolResult {
            content: self.content.clone(),
            parts: vec![],
            meta: Value::Null,
        })
    }
}

pub struct TraceApprovalHandler {
    pub approved: bool,
}
impl Default for TraceApprovalHandler {
    fn default() -> Self {
        Self { approved: true }
    }
}
#[async_trait]
impl ApprovalHandler for TraceApprovalHandler {
    async fn create_approval(&self, _tool: &str, _description: &str) -> Result<String, RunError> {
        Ok("approval-1".into())
    }
    async fn wait_approval(
        &self,
        _approval_id: &str,
        _cancellation: CancellationToken,
    ) -> Result<bool, RunError> {
        Ok(self.approved)
    }
}

pub struct TraceSteerSource {
    messages: Mutex<Vec<Message>>,
}
impl SteerSource for TraceSteerSource {
    fn claim(&self) -> Vec<Message> {
        std::mem::take(&mut *self.messages.lock().unwrap())
    }
}

pub async fn run_fixture(
    responses: Vec<ChatResponse>,
    handlers: Vec<TraceToolHandler>,
    config: RunConfig,
    approval: bool,
) -> Result<RunTrace, RunError> {
    run_fixture_scenario(
        responses.into_iter().map(Ok).collect(),
        handlers,
        config,
        approval.then_some(true),
        None,
    )
    .await
}

pub async fn run_fixture_scenario(
    responses: Vec<Result<ChatResponse, RunError>>,
    handlers: Vec<TraceToolHandler>,
    config: RunConfig,
    approval: Option<bool>,
    steers: Option<Vec<Message>>,
) -> Result<RunTrace, RunError> {
    let provider = Arc::new(TraceChatProvider::with_results(responses));
    provider.high_risk_tools.lock().unwrap().extend(
        handlers
            .iter()
            .filter(|handler| handler.high_risk)
            .map(|handler| handler.name.clone()),
    );
    let stream = Arc::new(TraceEventSink::default());
    let log = Arc::new(TraceTurnLog::default());
    let mut registry = crate::ToolRegistry::default();
    for handler in handlers {
        registry.register(Arc::new(handler));
    }
    let runner = TurnRunner {
        provider: provider.clone(),
        stream: stream.clone(),
        log: log.clone(),
        registry,
        approval: approval.map(|approved| {
            Arc::new(TraceApprovalHandler { approved }) as Arc<dyn ApprovalHandler>
        }),
        observer: None,
    };
    let mut context = TurnContext::minimal("mock/model");
    context.max_steps = config.max_steps;
    context.steers = steers.map(|messages| {
        Arc::new(TraceSteerSource {
            messages: Mutex::new(messages),
        }) as Arc<dyn SteerSource>
    });
    let result = runner
        .run(context, config.clone(), CancellationToken::new())
        .await;
    let (status, session_status) = match &result {
        Ok(report) if report.status == "done" => ("completed", "completed"),
        Ok(_) => ("failed", "failed"),
        Err(RunError::Cancelled) => ("cancelled", "completed"),
        Err(_) => ("failed", "failed"),
    };
    let exchanges = provider.exchanges.lock().unwrap().clone();
    let events = stream.events.lock().unwrap().clone();
    let turn_log = log.entries.lock().unwrap().clone();
    Ok(RunTrace {
        exchanges,
        events,
        turn_log,
        turn_status: [("turn-1".into(), status.into())].into(),
        session_status: [("session-1".into(), session_status.into())].into(),
        approvals: match approval {
            Some(true) => [("approval-1".into(), "approved".into())].into(),
            Some(false) => [("approval-1".into(), "rejected".into())].into(),
            None => Default::default(),
        },
    })
}

fn go_request(model: &str, request: &ChatRequest, high_risk_tools: &[String]) -> Value {
    json!({
        "Model":model,
        "Messages":request.messages.iter().map(go_message).collect::<Vec<_>>(),
        "Tools":request.tools.iter().map(|tool| go_tool(tool, high_risk_tools.contains(&tool.name))).collect::<Vec<_>>(),
        "ToolChoice":go_tool_choice(request.tool_choice.as_ref()),
        "GenParams":Value::Null,
    })
}
fn go_message(message: &Message) -> Value {
    json!({
        "Role":go_role(&message.role),
        "Content":message.text_content(),
        "Parts":go_image_parts(message),
        "ToolCalls":if !message.tool_calls.is_empty() { Value::Array(message.tool_calls.iter().map(go_tool_call).collect()) } else if message.text_content().starts_with("<turn-context>") { Value::Null } else { Value::Array(vec![]) },
        "ToolCallID":message.tool_call_id.clone().unwrap_or_default(),
        "Name":message.name.clone().unwrap_or_default(),
        "ReasoningContent":message.reasoning.as_ref().and_then(|reasoning| reasoning.text.clone()).unwrap_or_default(),
        "ReasoningSignature":message.reasoning.as_ref().and_then(|reasoning| reasoning.signature.clone()).unwrap_or_default(),
        "ReasoningRedacted":message.reasoning.as_ref().and_then(|reasoning| reasoning.redacted.clone()).unwrap_or_default(),
    })
}
fn go_image_parts(message: &Message) -> Value {
    let parts: Vec<Value> = message
        .content
        .iter()
        .filter_map(|part| match part {
            llm_types::ContentPart::Image { image } => match image {
                llm_types::ImageSource::Base64 { media_type, data } => Some(json!({
                    "type":"image","mimeType":media_type,"data":data,
                })),
                llm_types::ImageSource::Url { url } => Some(json!({
                    "type":"image","url":url,
                })),
            },
            _ => None,
        })
        .collect();
    if parts.is_empty() {
        Value::Null
    } else {
        Value::Array(parts)
    }
}
fn go_role(role: &Role) -> &'static str {
    match role {
        Role::System => "system",
        Role::Developer => "developer",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
}
fn go_tool(tool: &Tool, high_risk: bool) -> Value {
    json!({"name":tool.name,"description":tool.description.clone().unwrap_or_default(),"parameters":tool.parameters,"riskLevel":if high_risk { "high" } else { "low" }})
}
fn go_tool_call(call: &ToolCall) -> Value {
    json!({"ID":call.id,"Name":call.name,"Arguments":call.arguments,"RepairedFrom":call.repaired_from.clone().unwrap_or_default()})
}
fn go_tool_choice(choice: Option<&ToolChoice>) -> &'static str {
    match choice {
        None | Some(ToolChoice::Auto) => "",
        Some(ToolChoice::None) => "none",
        Some(ToolChoice::Required) => "required",
        Some(ToolChoice::Named(_)) => "named",
    }
}
fn go_response(response: &ChatResponse) -> Value {
    json!({
        "Content":response.content,
        "ReasoningContent":response.reasoning,
        "ReasoningSignature":response.reasoning_signature.clone().unwrap_or_default(),
        "ReasoningRedacted":response.redacted_reasoning.clone().unwrap_or_default(),
        "ToolCalls":if response.tool_calls.is_empty() { Value::Null } else { response.tool_calls.iter().map(go_tool_call).collect() },
        "Usage":response.usage.as_ref().map(go_usage).unwrap_or(Value::Null),
        "Done":response.tool_calls.is_empty(),
        "EffectiveParameters":Value::Null,
    })
}
fn go_usage(usage: &Usage) -> Value {
    json!({
        "PromptTokens":usage.input_tokens,"CompletionTokens":usage.output_tokens,"TotalTokens":usage.total_tokens,
        "CacheReadTokens":usage.cache_read_tokens,"CacheCreationTokens":usage.cache_write_tokens,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ApprovalOutcome;
    use agent_core::diff;

    #[tokio::test]
    async fn parallel_tools_match_go_fixture() {
        let trace = run_fixture(
            vec![
                TraceChatProvider::parallel_tool_calls(&[
                    ("tool_a-id-0", "tool_a"),
                    ("tool_b-id-1", "tool_b"),
                ]),
                TraceChatProvider::text("done"),
            ],
            vec![
                TraceToolHandler {
                    name: "tool_a".into(),
                    delay_ms: 30,
                    ..TraceToolHandler::new("tool_a")
                },
                TraceToolHandler {
                    name: "tool_b".into(),
                    delay_ms: 1,
                    ..TraceToolHandler::new("tool_b")
                },
            ],
            RunConfig {
                max_steps: 5,
                auto_approve: true,
                ..Default::default()
            },
            false,
        )
        .await
        .unwrap();
        let expected: RunTrace = serde_json::from_str(include_str!(
            "../../../tests/fixtures/turn-parallel-tools.json"
        ))
        .unwrap();
        assert!(
            diff(&expected, &trace).is_zero(),
            "{:#?}",
            diff(&expected, &trace).differences
        );
    }

    #[tokio::test]
    async fn cancellation_matches_go_fixture() {
        let trace = run_fixture(
            vec![TraceChatProvider::tool_call("tool_wait-id", "tool_wait")],
            vec![TraceToolHandler {
                name: "tool_wait".into(),
                cancel: true,
                ..TraceToolHandler::new("tool_wait")
            }],
            RunConfig {
                max_steps: 5,
                auto_approve: true,
                ..Default::default()
            },
            false,
        )
        .await
        .unwrap();
        let expected: RunTrace = serde_json::from_str(include_str!(
            "../../../tests/fixtures/turn-cancel-tool.json"
        ))
        .unwrap();
        assert!(
            diff(&expected, &trace).is_zero(),
            "{:#?}",
            diff(&expected, &trace).differences
        );
    }

    #[tokio::test]
    async fn approval_matches_go_fixture() {
        let trace = run_fixture(
            vec![
                TraceChatProvider::tool_call("risky_tool-id", "risky_tool"),
                TraceChatProvider::text("approved"),
            ],
            vec![TraceToolHandler {
                name: "risky_tool".into(),
                high_risk: true,
                ..TraceToolHandler::new("risky_tool")
            }],
            RunConfig {
                max_steps: 5,
                interactive_permissions: true,
                ..Default::default()
            },
            true,
        )
        .await
        .unwrap();
        let expected: RunTrace =
            serde_json::from_str(include_str!("../../../tests/fixtures/turn-approval.json"))
                .unwrap();
        assert!(
            diff(&expected, &trace).is_zero(),
            "{:#?}",
            diff(&expected, &trace).differences
        );
    }

    #[tokio::test]
    async fn compaction_matches_go_fixture() {
        let trace = run_fixture(
            vec![
                TraceChatProvider::tool_call("long_tool_one-id", "long_tool_one"),
                TraceChatProvider::tool_call("long_tool_two-id", "long_tool_two"),
                TraceChatProvider::text("done"),
            ],
            vec![
                TraceToolHandler {
                    name: "long_tool_one".into(),
                    content: "x".repeat(2000),
                    ..TraceToolHandler::new("long_tool_one")
                },
                TraceToolHandler {
                    name: "long_tool_two".into(),
                    content: "y".repeat(2000),
                    ..TraceToolHandler::new("long_tool_two")
                },
            ],
            RunConfig {
                max_steps: 5,
                auto_approve: true,
                compaction_enabled: true,
                compaction_trigger_ratio: 0.5,
                compaction_low_water_ratio: 0.5,
                tool_truncate_chars: 100,
                keep_recent_tool_steps: 1,
                context_window: 1000,
                max_output_tokens: 100,
                ..Default::default()
            },
            false,
        )
        .await
        .unwrap();
        let expected: RunTrace =
            serde_json::from_str(include_str!("../../../tests/fixtures/turn-compaction.json"))
                .unwrap();
        assert!(
            diff(&expected, &trace).is_zero(),
            "{:#?}",
            diff(&expected, &trace).differences
        );
    }

    #[tokio::test]
    async fn doom_loop_matches_go_fixture() {
        let trace = run_fixture(
            vec![
                TraceChatProvider::tool_call("loop_tool-id", "loop_tool"),
                TraceChatProvider::tool_call("loop_tool-id", "loop_tool"),
            ],
            vec![TraceToolHandler::new("loop_tool")],
            RunConfig {
                max_steps: 5,
                doom_loop_threshold: 2,
                auto_approve: true,
                ..Default::default()
            },
            false,
        )
        .await
        .unwrap();
        let expected: RunTrace =
            serde_json::from_str(include_str!("../../../tests/fixtures/turn-doom-loop.json"))
                .unwrap();
        assert!(
            diff(&expected, &trace).is_zero(),
            "{:#?}",
            diff(&expected, &trace).differences
        );
    }

    #[tokio::test]
    async fn soft_steer_matches_go_fixture() {
        let trace = run_fixture_scenario(
            vec![
                Ok(TraceChatProvider::text("initial")),
                Ok(TraceChatProvider::text("steered")),
            ],
            vec![],
            RunConfig {
                max_steps: 5,
                auto_approve: true,
                ..Default::default()
            },
            None,
            Some(vec![Message::user("focus on the tests")]),
        )
        .await
        .unwrap();
        let expected: RunTrace =
            serde_json::from_str(include_str!("../../../tests/fixtures/turn-soft-steer.json"))
                .unwrap();
        assert!(
            diff(&expected, &trace).is_zero(),
            "{:#?}",
            diff(&expected, &trace).differences
        );
    }

    #[tokio::test]
    async fn llm_failure_retry_matches_go_fixture() {
        let trace = run_fixture_scenario(
            vec![
                Err(RunError::Llm("temporary llm failure".into())),
                Ok(TraceChatProvider::text("recovered")),
            ],
            vec![],
            RunConfig {
                max_steps: 5,
                max_llm_failures: 3,
                auto_approve: true,
                ..Default::default()
            },
            None,
            None,
        )
        .await
        .unwrap();
        let expected: RunTrace = serde_json::from_str(include_str!(
            "../../../tests/fixtures/turn-llm-failure-retry.json"
        ))
        .unwrap();
        assert!(
            diff(&expected, &trace).is_zero(),
            "{:#?}",
            diff(&expected, &trace).differences
        );
    }

    #[tokio::test]
    async fn unknown_tool_matches_go_fixture() {
        let trace = run_fixture(
            vec![
                TraceChatProvider::tool_call("missing_tool-id", "missing_tool"),
                TraceChatProvider::text("handled"),
            ],
            vec![],
            RunConfig {
                max_steps: 5,
                auto_approve: true,
                ..Default::default()
            },
            false,
        )
        .await
        .unwrap();
        let expected: RunTrace = serde_json::from_str(include_str!(
            "../../../tests/fixtures/turn-unknown-tool.json"
        ))
        .unwrap();
        assert!(
            diff(&expected, &trace).is_zero(),
            "{:#?}",
            diff(&expected, &trace).differences
        );
    }

    #[tokio::test]
    async fn low_risk_execute_kind_still_requires_interactive_approval() {
        let trace = run_fixture_scenario(
            vec![
                Ok(TraceChatProvider::tool_call("execute-id", "custom_execute")),
                Ok(TraceChatProvider::text("executed")),
            ],
            vec![TraceToolHandler {
                classification: agent_core::ToolClassification {
                    kind: agent_core::ToolKind::Execute,
                    access: vec![agent_core::ToolAccess::Process],
                    trust: agent_core::ToolTrust::TrustedLocal,
                },
                ..TraceToolHandler::new("custom_execute")
            }],
            RunConfig {
                max_steps: 5,
                interactive_permissions: true,
                ..Default::default()
            },
            Some(true),
            None,
        )
        .await
        .unwrap();
        assert!(trace.events.iter().any(|event| {
            event["type"] == "permission.ask" && event["payload"]["reason"] == "tool_kind:execute"
        }));
        assert!(trace.events.iter().any(|event| {
            event["type"] == "tool.completed" && event["payload"]["name"] == "custom_execute"
        }));
    }

    #[tokio::test]
    async fn plan_execution_gate_denies_write_call_even_with_unfiltered_registry() {
        let provider = Arc::new(TraceChatProvider::with_responses(vec![
            TraceChatProvider::tool_call("write-id", "custom_write"),
            TraceChatProvider::text("finished"),
        ]));
        let stream = Arc::new(TraceEventSink::default());
        let mut registry = crate::ToolRegistry::default();
        registry.register(Arc::new(TraceToolHandler {
            classification: agent_core::ToolClassification {
                kind: agent_core::ToolKind::Write,
                access: vec![agent_core::ToolAccess::FilesystemWrite],
                trust: agent_core::ToolTrust::TrustedLocal,
            },
            ..TraceToolHandler::new("custom_write")
        }));
        let runner = crate::TurnRunner {
            provider,
            stream: stream.clone(),
            log: Arc::new(TraceTurnLog::default()),
            registry,
            approval: None,
            observer: None,
        };
        let mut context = crate::TurnContext::minimal("mock/model");
        context.plan_mode = true;
        let report = runner
            .run(
                context,
                RunConfig {
                    max_steps: 5,
                    ..Default::default()
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(report.summary, "finished");
        assert!(stream.events().iter().any(|event| {
            event["type"] == "tool.error" && event["payload"]["error"] == "plan mode denied"
        }));
        assert!(!stream.events().iter().any(|event| {
            event["type"] == "tool.completed" && event["payload"]["name"] == "custom_write"
        }));
    }
    #[tokio::test]
    async fn approval_rejection_matches_go_fixture() {
        let trace = run_fixture_scenario(
            vec![
                Ok(TraceChatProvider::tool_call("risky_tool-id", "risky_tool")),
                Ok(TraceChatProvider::text("rejected")),
            ],
            vec![TraceToolHandler {
                name: "risky_tool".into(),
                high_risk: true,
                ..TraceToolHandler::new("risky_tool")
            }],
            RunConfig {
                max_steps: 5,
                interactive_permissions: true,
                ..Default::default()
            },
            Some(false),
            None,
        )
        .await
        .unwrap();
        let expected: RunTrace = serde_json::from_str(include_str!(
            "../../../tests/fixtures/turn-approval-rejected.json"
        ))
        .unwrap();
        assert!(
            diff(&expected, &trace).is_zero(),
            "{:#?}",
            diff(&expected, &trace).differences
        );
    }

    #[tokio::test]
    async fn ask_user_serial_ordering_matches_go_fixture() {
        let trace = run_fixture(
            vec![
                TraceChatProvider::parallel_tool_calls(&[
                    ("background_tool-id-0", "background_tool"),
                    ("ask_user-id-1", "ask_user"),
                ]),
                TraceChatProvider::text("answered"),
            ],
            vec![
                TraceToolHandler::new("background_tool"),
                TraceToolHandler {
                    name: "ask_user".into(),
                    content: "user answer".into(),
                    ..TraceToolHandler::new("ask_user")
                },
            ],
            RunConfig {
                max_steps: 5,
                auto_approve: true,
                ..Default::default()
            },
            false,
        )
        .await
        .unwrap();
        let expected: RunTrace = serde_json::from_str(include_str!(
            "../../../tests/fixtures/turn-ask-user-serial.json"
        ))
        .unwrap();
        assert!(
            diff(&expected, &trace).is_zero(),
            "{:#?}",
            diff(&expected, &trace).differences
        );
    }

    #[tokio::test]
    async fn tool_panic_matches_go_fixture() {
        let trace = run_fixture(
            vec![
                TraceChatProvider::tool_call("panic_tool-id", "panic_tool"),
                TraceChatProvider::text("recovered"),
            ],
            vec![TraceToolHandler {
                name: "panic_tool".into(),
                panic: Some("boom".into()),
                ..TraceToolHandler::new("panic_tool")
            }],
            RunConfig {
                max_steps: 5,
                auto_approve: true,
                ..Default::default()
            },
            false,
        )
        .await
        .unwrap();
        let expected: RunTrace =
            serde_json::from_str(include_str!("../../../tests/fixtures/turn-tool-panic.json"))
                .unwrap();
        assert!(
            diff(&expected, &trace).is_zero(),
            "{:#?}",
            diff(&expected, &trace).differences
        );
    }

    #[tokio::test]
    async fn alternating_doom_matches_go_fixture() {
        let responses = (0..8)
            .map(|index| {
                if index % 2 == 0 {
                    TraceChatProvider::tool_call("tool_a-id", "tool_a")
                } else {
                    TraceChatProvider::tool_call("tool_b-id", "tool_b")
                }
            })
            .collect();
        let trace = run_fixture(
            responses,
            vec![
                TraceToolHandler::new("tool_a"),
                TraceToolHandler::new("tool_b"),
            ],
            RunConfig {
                max_steps: 10,
                doom_loop_threshold: 2,
                auto_approve: true,
                ..Default::default()
            },
            false,
        )
        .await
        .unwrap();
        let expected: RunTrace = serde_json::from_str(include_str!(
            "../../../tests/fixtures/turn-alternating-doom.json"
        ))
        .unwrap();
        assert!(
            diff(&expected, &trace).is_zero(),
            "{:#?}",
            diff(&expected, &trace).differences
        );
    }

    #[tokio::test]
    async fn doom_batch_cancellation_matches_go_fixture() {
        let trace = run_fixture(
            vec![
                TraceChatProvider::tool_call("loop_tool-id", "loop_tool"),
                TraceChatProvider::parallel_tool_calls(&[
                    ("loop_tool-id-0", "loop_tool"),
                    ("later_tool-id-1", "later_tool"),
                ]),
            ],
            vec![
                TraceToolHandler::new("loop_tool"),
                TraceToolHandler::new("later_tool"),
            ],
            RunConfig {
                max_steps: 5,
                doom_loop_threshold: 2,
                auto_approve: true,
                ..Default::default()
            },
            false,
        )
        .await
        .unwrap();
        let expected: RunTrace = serde_json::from_str(include_str!(
            "../../../tests/fixtures/turn-doom-batch-cancel.json"
        ))
        .unwrap();
        assert!(
            diff(&expected, &trace).is_zero(),
            "{:#?}",
            diff(&expected, &trace).differences
        );
    }

    struct ControlledApprovalHandler {
        waiting: tokio::sync::Notify,
        release: tokio::sync::Notify,
        approved: bool,
        abandoned: std::sync::atomic::AtomicUsize,
    }
    #[async_trait]
    impl ApprovalHandler for ControlledApprovalHandler {
        async fn create_approval(
            &self,
            _tool: &str,
            _description: &str,
        ) -> Result<String, RunError> {
            Ok("approval-controlled".into())
        }
        async fn wait_approval(
            &self,
            _approval_id: &str,
            _cancellation: CancellationToken,
        ) -> Result<bool, RunError> {
            Ok(self.approved)
        }
        fn abandon_approval(&self, _approval_id: &str) {
            self.abandoned
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        async fn wait_approval_outcome(
            &self,
            _approval_id: &str,
            cancellation: CancellationToken,
        ) -> Result<ApprovalOutcome, RunError> {
            self.waiting.notify_one();
            tokio::select! {
                _ = self.release.notified() => Ok(ApprovalOutcome {
                    approved: self.approved,
                    scope: "once".into(),
                }),
                _ = cancellation.cancelled() => Err(RunError::Cancelled),
            }
        }
    }

    #[tokio::test]
    async fn approval_timeout_rejects_the_call_instead_of_waiting_forever() {
        let approval = Arc::new(ControlledApprovalHandler {
            waiting: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
            approved: true,
            abandoned: 0.into(),
        });
        let stream = Arc::new(TraceEventSink::default());
        let mut registry = crate::ToolRegistry::default();
        registry.register(Arc::new(TraceToolHandler {
            name: "risky_tool".into(),
            high_risk: true,
            ..TraceToolHandler::new("risky_tool")
        }));
        let runner = crate::TurnRunner {
            provider: Arc::new(TraceChatProvider::with_responses(vec![
                TraceChatProvider::tool_call("risky-id", "risky_tool"),
                TraceChatProvider::text("gave up"),
            ])),
            stream: stream.clone(),
            log: Arc::new(TraceTurnLog::default()),
            registry,
            approval: Some(approval.clone()),
            observer: None,
        };
        let report = runner
            .run(
                TurnContext::minimal("mock/model"),
                RunConfig {
                    max_steps: 5,
                    interactive_permissions: true,
                    approval_timeout: Some(std::time::Duration::from_millis(20)),
                    ..Default::default()
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(report.status, "done");
        assert_eq!(
            approval.abandoned.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        let events = stream.events();
        assert!(events.iter().any(|event| {
            event["type"] == "permission.decided"
                && event["payload"]["approved"] == false
                && event["payload"]["reason"] == "timeout"
        }));
        assert!(events.iter().any(|event| {
            event["type"] == "tool.error" && event["payload"]["name"] == "risky_tool"
        }));
        assert!(!events
            .iter()
            .any(|event| event["type"] == "tool.completed"
                && event["payload"]["name"] == "risky_tool"));
    }

    #[tokio::test]
    async fn approval_wait_pauses_whole_batch_then_executes_in_call_order() {
        let approval = Arc::new(ControlledApprovalHandler {
            waiting: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
            approved: true,
            abandoned: 0.into(),
        });
        let stream = Arc::new(TraceEventSink::default());
        let mut registry = crate::ToolRegistry::default();
        registry.register(Arc::new(TraceToolHandler {
            name: "risky_tool".into(),
            high_risk: true,
            delay_ms: 30,
            ..TraceToolHandler::new("risky_tool")
        }));
        registry.register(Arc::new(TraceToolHandler {
            name: "safe_tool".into(),
            delay_ms: 1,
            ..TraceToolHandler::new("safe_tool")
        }));
        let runner = crate::TurnRunner {
            provider: Arc::new(TraceChatProvider::with_responses(vec![
                TraceChatProvider::parallel_tool_calls(&[
                    ("safe-id", "safe_tool"),
                    ("risky-id", "risky_tool"),
                ]),
                TraceChatProvider::text("approved"),
            ])),
            stream: stream.clone(),
            log: Arc::new(TraceTurnLog::default()),
            registry,
            approval: Some(approval.clone()),
            observer: None,
        };
        let running = tokio::spawn(async move {
            runner
                .run(
                    TurnContext::minimal("mock/model"),
                    RunConfig {
                        max_steps: 5,
                        interactive_permissions: true,
                        ..Default::default()
                    },
                    CancellationToken::new(),
                )
                .await
        });
        approval.waiting.notified().await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let before = stream.events();
        assert!(before.iter().any(|event| event["type"] == "permission.ask"));
        assert!(!before.iter().any(|event| {
            matches!(
                event["type"].as_str(),
                Some("tool.pending" | "tool.running" | "tool.completed")
            )
        }));
        approval.release.notify_one();
        assert_eq!(running.await.unwrap().unwrap().status, "done");
        let completed = stream
            .events()
            .into_iter()
            .filter(|event| event["type"] == "tool.completed")
            .map(|event| event["payload"]["name"].as_str().unwrap().to_string())
            .collect::<Vec<_>>();
        assert_eq!(completed, vec!["safe_tool", "risky_tool"]);
    }

    #[tokio::test]
    async fn approval_rejection_only_soft_fails_that_call() {
        let trace = run_fixture_scenario(
            vec![
                Ok(TraceChatProvider::parallel_tool_calls(&[
                    ("risky-id", "risky_tool"),
                    ("safe-id", "safe_tool"),
                ])),
                Ok(TraceChatProvider::text("continued")),
            ],
            vec![
                TraceToolHandler {
                    name: "risky_tool".into(),
                    high_risk: true,
                    ..TraceToolHandler::new("risky_tool")
                },
                TraceToolHandler::new("safe_tool"),
            ],
            RunConfig {
                max_steps: 5,
                interactive_permissions: true,
                ..Default::default()
            },
            Some(false),
            None,
        )
        .await
        .unwrap();
        assert!(trace.events.iter().any(|event| {
            event["type"] == "tool.error"
                && event["payload"]["name"] == "risky_tool"
                && event["payload"]["error"] == "approval rejected"
        }));
        assert!(trace.events.iter().any(|event| {
            event["type"] == "tool.completed" && event["payload"]["name"] == "safe_tool"
        }));
    }

    #[tokio::test]
    async fn cancelling_approval_wait_closes_every_call_without_executing_tools() {
        let approval = Arc::new(ControlledApprovalHandler {
            waiting: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
            approved: true,
            abandoned: 0.into(),
        });
        let stream = Arc::new(TraceEventSink::default());
        let log = Arc::new(TraceTurnLog::default());
        let mut registry = crate::ToolRegistry::default();
        registry.register(Arc::new(TraceToolHandler {
            name: "risky_tool".into(),
            high_risk: true,
            ..TraceToolHandler::new("risky_tool")
        }));
        registry.register(Arc::new(TraceToolHandler::new("safe_tool")));
        let runner = crate::TurnRunner {
            provider: Arc::new(TraceChatProvider::with_responses(vec![
                TraceChatProvider::parallel_tool_calls(&[
                    ("risky-id", "risky_tool"),
                    ("safe-id", "safe_tool"),
                ]),
            ])),
            stream: stream.clone(),
            log: log.clone(),
            registry,
            approval: Some(approval.clone()),
            observer: None,
        };
        let cancellation = CancellationToken::new();
        let task_cancellation = cancellation.clone();
        let running = tokio::spawn(async move {
            runner
                .run(
                    TurnContext::minimal("mock/model"),
                    RunConfig {
                        max_steps: 5,
                        interactive_permissions: true,
                        ..Default::default()
                    },
                    task_cancellation,
                )
                .await
        });
        approval.waiting.notified().await;
        cancellation.cancel();
        assert!(matches!(running.await.unwrap(), Err(RunError::Cancelled)));
        assert_eq!(
            approval.abandoned.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert!(!stream.events().iter().any(|event| {
            matches!(
                event["type"].as_str(),
                Some("tool.pending" | "tool.running")
            )
        }));
        let results = log.entries.lock().unwrap();
        let cancelled = results
            .iter()
            .filter(|entry| entry["type"] == "tool_result")
            .map(|entry| entry["data"]["output"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(cancelled, vec!["cancelled", "cancelled"]);
    }

    struct SessionApprovalHandler {
        created: Mutex<usize>,
    }

    #[async_trait]
    impl ApprovalHandler for SessionApprovalHandler {
        async fn create_approval(
            &self,
            _tool: &str,
            _description: &str,
        ) -> Result<String, RunError> {
            let mut created = self.created.lock().unwrap();
            *created += 1;
            Ok(format!("approval-{}", *created))
        }

        async fn wait_approval(
            &self,
            _approval_id: &str,
            _cancellation: CancellationToken,
        ) -> Result<bool, RunError> {
            Ok(true)
        }

        async fn wait_approval_outcome(
            &self,
            _approval_id: &str,
            _cancellation: CancellationToken,
        ) -> Result<ApprovalOutcome, RunError> {
            Ok(ApprovalOutcome {
                approved: true,
                scope: "session".into(),
            })
        }
    }

    #[tokio::test]
    async fn session_approval_reuses_tool_grant_across_parallel_calls_and_turns() {
        let provider = Arc::new(TraceChatProvider::with_responses(vec![
            TraceChatProvider::parallel_tool_calls(&[
                ("external-1", "external_tool"),
                ("external-2", "external_tool"),
            ]),
            TraceChatProvider::text("first done"),
            TraceChatProvider::tool_call("external-3", "external_tool"),
            TraceChatProvider::text("second done"),
            TraceChatProvider::tool_call("external-4", "external_tool"),
            TraceChatProvider::text("other session done"),
        ]));
        let stream = Arc::new(TraceEventSink::default());
        let approval = Arc::new(SessionApprovalHandler {
            created: Mutex::new(0),
        });
        let mut registry = crate::ToolRegistry::default();
        registry.register(Arc::new(TraceToolHandler {
            classification: agent_core::ToolClassification {
                kind: agent_core::ToolKind::External,
                access: vec![agent_core::ToolAccess::NetworkRead],
                trust: agent_core::ToolTrust::TrustedLocal,
            },
            ..TraceToolHandler::new("external_tool")
        }));
        let runner = crate::TurnRunner {
            provider,
            stream: stream.clone(),
            log: Arc::new(TraceTurnLog::default()),
            registry,
            approval: Some(approval.clone()),
            observer: None,
        };
        let config = RunConfig {
            max_steps: 5,
            interactive_permissions: true,
            ..Default::default()
        };
        for session_id in ["session-1", "session-1", "session-2"] {
            let mut context = crate::TurnContext::minimal("mock/model");
            context.session_id = session_id.into();
            runner
                .run(context, config.clone(), CancellationToken::new())
                .await
                .unwrap();
        }

        // The first approval covers the second parallel call and the next turn.
        // A different session must make its own decision.
        assert_eq!(*approval.created.lock().unwrap(), 2);
        let events = stream.events();
        assert_eq!(
            events
                .iter()
                .filter(|event| event["type"] == "permission.ask")
                .count(),
            2
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event["type"] == "tool.completed")
                .count(),
            4
        );
    }

    #[tokio::test]
    async fn auto_permission_mode_allows_local_risk_but_still_asks_external() {
        let local = run_fixture(
            vec![
                TraceChatProvider::tool_call("risky-id", "risky_tool"),
                TraceChatProvider::text("auto done"),
            ],
            vec![TraceToolHandler {
                high_risk: true,
                ..TraceToolHandler::new("risky_tool")
            }],
            RunConfig {
                max_steps: 5,
                interactive_permissions: true,
                permission_mode: "auto".into(),
                ..Default::default()
            },
            false,
        )
        .await
        .unwrap();
        assert!(local.events.iter().any(|event| {
            event["type"] == "tool.completed" && event["payload"]["name"] == "risky_tool"
        }));
        assert!(!local
            .events
            .iter()
            .any(|event| event["type"] == "permission.ask"));

        let external = run_fixture(
            vec![
                TraceChatProvider::tool_call("external-id", "external_tool"),
                TraceChatProvider::text("external done"),
            ],
            vec![TraceToolHandler {
                classification: agent_core::ToolClassification {
                    kind: agent_core::ToolKind::External,
                    access: vec![agent_core::ToolAccess::NetworkRead],
                    trust: agent_core::ToolTrust::TrustedLocal,
                },
                ..TraceToolHandler::new("external_tool")
            }],
            RunConfig {
                max_steps: 5,
                interactive_permissions: true,
                permission_mode: "auto".into(),
                ..Default::default()
            },
            true,
        )
        .await
        .unwrap();
        assert!(external.events.iter().any(|event| {
            event["type"] == "permission.ask" && event["payload"]["reason"] == "external"
        }));

        let auto_approved = run_fixture(
            vec![
                TraceChatProvider::tool_call("auto-external-id", "external_tool"),
                TraceChatProvider::text("auto approved"),
            ],
            vec![TraceToolHandler {
                classification: agent_core::ToolClassification {
                    kind: agent_core::ToolKind::External,
                    access: vec![agent_core::ToolAccess::NetworkRead],
                    trust: agent_core::ToolTrust::TrustedLocal,
                },
                ..TraceToolHandler::new("external_tool")
            }],
            RunConfig {
                max_steps: 5,
                interactive_permissions: true,
                auto_approve: true,
                ..Default::default()
            },
            false,
        )
        .await
        .unwrap();
        assert!(auto_approved.events.iter().any(|event| {
            event["type"] == "tool.completed" && event["payload"]["name"] == "external_tool"
        }));
        assert!(!auto_approved
            .events
            .iter()
            .any(|event| event["type"] == "permission.ask"));
    }

    #[tokio::test]
    async fn discuss_permission_mode_denies_writes_without_asking() {
        let trace = run_fixture(
            vec![
                TraceChatProvider::tool_call("write-id", "custom_write"),
                TraceChatProvider::text("read only"),
            ],
            vec![TraceToolHandler {
                classification: agent_core::ToolClassification {
                    kind: agent_core::ToolKind::Write,
                    access: vec![agent_core::ToolAccess::FilesystemWrite],
                    trust: agent_core::ToolTrust::TrustedLocal,
                },
                ..TraceToolHandler::new("custom_write")
            }],
            RunConfig {
                max_steps: 5,
                interactive_permissions: true,
                permission_mode: "discuss".into(),
                ..Default::default()
            },
            false,
        )
        .await
        .unwrap();
        assert!(trace.events.iter().any(|event| {
            event["type"] == "tool.error" && event["payload"]["error"] == "permission denied"
        }));
        assert!(!trace
            .events
            .iter()
            .any(|event| event["type"] == "permission.ask"));
    }

    struct FailingEventSink {
        inner: TraceEventSink,
        fail_permission: bool,
        fail_ask: bool,
    }
    impl EventSink for FailingEventSink {
        fn publish(&self, session_id: &str, turn_id: &str, typ: &str, payload: Value) {
            self.inner.publish(session_id, turn_id, typ, payload);
        }
        fn publish_checked(
            &self,
            session_id: &str,
            turn_id: &str,
            typ: &str,
            payload: Value,
        ) -> Result<(), RunError> {
            if self.fail_permission && typ == "permission.ask" {
                return Err(RunError::Tool("permission event store failed".into()));
            }
            self.inner
                .publish_checked(session_id, turn_id, typ, payload)
        }
        fn interaction_pending(
            &self,
            _session_id: &str,
            _turn_id: &str,
            _payload: Value,
        ) -> Result<(), RunError> {
            if self.fail_ask {
                return Err(RunError::Tool("ask event store failed".into()));
            }
            Ok(())
        }
        fn events_since(&self, session_id: &str) -> Vec<Value> {
            self.inner.events_since(session_id)
        }
    }

    struct RecordingApproval {
        waits: std::sync::atomic::AtomicUsize,
        abandoned: std::sync::atomic::AtomicUsize,
    }
    #[async_trait::async_trait]
    impl ApprovalHandler for RecordingApproval {
        async fn create_approval(
            &self,
            _tool: &str,
            _description: &str,
        ) -> Result<String, RunError> {
            Ok("approval-1".into())
        }
        async fn wait_approval(
            &self,
            _approval_id: &str,
            _cancellation: CancellationToken,
        ) -> Result<bool, RunError> {
            self.waits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(true)
        }
        fn abandon_approval(&self, _approval_id: &str) {
            self.abandoned
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    struct FailingWaitApproval {
        abandoned: std::sync::atomic::AtomicUsize,
    }
    #[async_trait::async_trait]
    impl ApprovalHandler for FailingWaitApproval {
        async fn create_approval(
            &self,
            _tool: &str,
            _description: &str,
        ) -> Result<String, RunError> {
            Ok("approval-wait-error".into())
        }
        async fn wait_approval(
            &self,
            _approval_id: &str,
            _cancellation: CancellationToken,
        ) -> Result<bool, RunError> {
            Err(RunError::Tool("approval store read failed".into()))
        }
        fn abandon_approval(&self, _approval_id: &str) {
            self.abandoned
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn approval_wait_error_expires_request_and_keeps_other_calls_going() {
        let approval = Arc::new(FailingWaitApproval {
            abandoned: 0.into(),
        });
        let stream = Arc::new(TraceEventSink::default());
        let mut registry = crate::ToolRegistry::default();
        registry.register(Arc::new(TraceToolHandler {
            name: "risky_tool".into(),
            high_risk: true,
            ..TraceToolHandler::new("risky_tool")
        }));
        registry.register(Arc::new(TraceToolHandler::new("safe_tool")));
        let runner = crate::TurnRunner {
            provider: Arc::new(TraceChatProvider::with_responses(vec![
                TraceChatProvider::parallel_tool_calls(&[
                    ("risky-id", "risky_tool"),
                    ("safe-id", "safe_tool"),
                ]),
                TraceChatProvider::text("continued"),
            ])),
            stream: stream.clone(),
            log: Arc::new(TraceTurnLog::default()),
            registry,
            approval: Some(approval.clone()),
            observer: None,
        };
        let report = runner
            .run(
                TurnContext::minimal("mock/model"),
                RunConfig {
                    max_steps: 5,
                    interactive_permissions: true,
                    ..Default::default()
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(report.status, "done");
        assert_eq!(
            approval.abandoned.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert!(stream.events().iter().any(|event| {
            event["type"] == "tool.error" && event["payload"]["error"] == "approval wait failed"
        }));
        assert!(stream.events().iter().any(|event| {
            event["type"] == "tool.completed" && event["payload"]["name"] == "safe_tool"
        }));
    }

    #[tokio::test]
    async fn permission_event_failure_abandons_approval_without_waiting() {
        let stream = Arc::new(FailingEventSink {
            inner: TraceEventSink::default(),
            fail_permission: true,
            fail_ask: false,
        });
        let log = Arc::new(TraceTurnLog::default());
        let approval = Arc::new(RecordingApproval {
            waits: 0.into(),
            abandoned: 0.into(),
        });
        let mut registry = crate::ToolRegistry::default();
        registry.register(Arc::new(TraceToolHandler {
            high_risk: true,
            ..TraceToolHandler::new("risky_tool")
        }));
        let runner = crate::TurnRunner {
            provider: Arc::new(TraceChatProvider::with_responses(vec![
                TraceChatProvider::tool_call("risky-id", "risky_tool"),
                TraceChatProvider::text("handled"),
            ])),
            stream,
            log: log.clone(),
            registry,
            approval: Some(approval.clone()),
            observer: None,
        };
        let report = runner
            .run(
                TurnContext::minimal("mock/model"),
                RunConfig {
                    max_steps: 5,
                    interactive_permissions: true,
                    ..Default::default()
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(report.status, "done");
        assert_eq!(approval.waits.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(
            approval.abandoned.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert!(log.entries.lock().unwrap().iter().any(|entry| {
            entry["type"] == "tool_result"
                && entry["data"]["output"]
                    .as_str()
                    .is_some_and(|output| output.contains("permission ask could not be persisted"))
        }));
    }

    #[tokio::test]
    async fn ask_pending_event_failure_closes_tool_without_waiting() {
        let stream = Arc::new(FailingEventSink {
            inner: TraceEventSink::default(),
            fail_permission: false,
            fail_ask: true,
        });
        let log = Arc::new(TraceTurnLog::default());
        let mut registry = crate::ToolRegistry::default();
        registry.register(Arc::new(TraceToolHandler::new("ask_user")));
        let runner = crate::TurnRunner {
            provider: Arc::new(TraceChatProvider::with_responses(vec![
                TraceChatProvider::tool_call("ask-id", "ask_user"),
            ])),
            stream,
            log: log.clone(),
            registry,
            approval: None,
            observer: None,
        };
        let error = runner
            .run(
                TurnContext::minimal("mock/model"),
                RunConfig {
                    max_steps: 5,
                    auto_approve: true,
                    ..Default::default()
                },
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("ask event store failed"));
        assert!(log.entries.lock().unwrap().iter().any(|entry| {
            entry["type"] == "tool_result" && entry["data"]["output"] == "cancelled"
        }));
    }

    #[tokio::test]
    async fn max_steps_matches_go_fixture() {
        let trace = run_fixture(
            vec![TraceChatProvider::text("final response")],
            vec![],
            RunConfig {
                max_steps: 1,
                auto_approve: true,
                ..Default::default()
            },
            false,
        )
        .await
        .unwrap();
        let expected: RunTrace =
            serde_json::from_str(include_str!("../../../tests/fixtures/turn-max-steps.json"))
                .unwrap();
        assert!(
            diff(&expected, &trace).is_zero(),
            "{:#?}",
            diff(&expected, &trace).differences
        );
    }
}
