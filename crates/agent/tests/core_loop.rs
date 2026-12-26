use std::{
    collections::VecDeque,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use agent_core::{ModelSelection, RunResolveContext, SubmitRun, ToolContext, ToolKind, ToolTrust};
use agent_runtime::{
    ApprovalHandler, ChatProvider, RunConfig, RunError, ToolHandler, ToolResult, ToolResultObserver,
};
use agent_store::{HistoryQuery, SqliteRunStore};
use agent_tool_registry::{ToolCatalog, ToolDescriptor};
use async_trait::async_trait;
use danmo_agent::{
    AgentError, ApprovalFactory, EmbeddedAgent, ProviderPreparation, RunProviderFactory,
    SessionCompactionConfig,
};
use model_types::{ChatRequest, ChatResponse, ModelProfile, Role, Tool, ToolCall};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

const DEADLINE: Duration = Duration::from_secs(8);

/// Record typed requests and reject unscripted calls, including accidental summaries.
struct Script {
    replies: Mutex<VecDeque<Result<ChatResponse, RunError>>>,
    requests: Mutex<Vec<ChatRequest>>,
    profile: ModelProfile,
}

impl Script {
    fn new(replies: impl IntoIterator<Item = Result<ChatResponse, RunError>>) -> Arc<Self> {
        Self::with_profile(ModelProfile::default(), replies)
    }

    fn with_profile(
        profile: ModelProfile,
        replies: impl IntoIterator<Item = Result<ChatResponse, RunError>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies.into_iter().collect()),
            requests: Mutex::new(vec![]),
            profile,
        })
    }

    fn assert_consumed(&self, count: usize) {
        assert_eq!(self.requests.lock().unwrap().len(), count);
        assert!(self.replies.lock().unwrap().is_empty());
    }
}

#[async_trait]
impl ChatProvider for Script {
    async fn chat(
        &self,
        request: ChatRequest,
        _: CancellationToken,
    ) -> Result<ChatResponse, RunError> {
        self.requests.lock().unwrap().push(request);
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err(RunError::LlmFatal("unexpected mock LLM request".into())))
    }
}

struct Factory(Arc<Script>);

#[async_trait]
impl RunProviderFactory for Factory {
    async fn provider_for(
        &self,
        _: &SubmitRun,
        _: Option<&Value>,
    ) -> Result<ProviderPreparation, AgentError> {
        Ok(ProviderPreparation {
            provider: self.0.clone(),
            profile: self.0.profile.clone(),
            generation: Default::default(),
            snapshot: None,
        })
    }
}

struct DurableApproval;

impl ApprovalFactory for DurableApproval {
    fn for_run(&self, _: &RunResolveContext, _: &str) -> Arc<dyn ApprovalHandler> {
        Arc::new(Self)
    }
}

#[async_trait]
impl ApprovalHandler for DurableApproval {
    async fn create_approval(&self, _: &str, _: &str) -> Result<String, RunError> {
        panic!("embedded agent should persist the approval in SQLite")
    }

    async fn wait_approval(&self, _: &str, _: CancellationToken) -> Result<bool, RunError> {
        panic!("embedded agent should park instead of waiting in memory")
    }
}

struct FileTool {
    name: &'static str,
    file: PathBuf,
    output: String,
    crash_after_effect: bool,
}

#[async_trait]
impl ToolHandler for FileTool {
    fn name(&self) -> &str {
        self.name
    }

    fn schema(&self) -> Tool {
        Tool {
            name: self.name.into(),
            description: None,
            parameters: json!({"type":"object"}),
        }
    }

    async fn execute(
        &self,
        arguments: Value,
        _: &ToolContext,
        _: CancellationToken,
    ) -> Result<ToolResult, RunError> {
        assert_ne!(
            self.name, "ask_user",
            "the answer should come from the persisted gate"
        );
        let value = arguments["value"]
            .as_str()
            .or_else(|| arguments["content"].as_str())
            .unwrap();
        let mut effect = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.file)
            .unwrap();
        writeln!(effect, "{value}").unwrap();
        effect.sync_all().unwrap();
        if self.crash_after_effect {
            std::process::exit(81);
        }
        Ok(ToolResult {
            content: self.output.clone(),
            ..Default::default()
        })
    }
}

struct CrashBeforeResult;

impl ToolResultObserver for CrashBeforeResult {
    fn observe(&self, _: &ToolContext, _: &str, _: &Value, _: &ToolResult) {
        std::process::exit(82);
    }
}

fn open(path: &Path, script: &Arc<Script>) -> (EmbeddedAgent, Arc<SqliteRunStore>) {
    let store = Arc::new(SqliteRunStore::open(path.join("agent.db")).unwrap());
    let agent = EmbeddedAgent::new(
        store.clone(),
        Arc::new(Factory(script.clone())),
        Arc::new(ToolCatalog::default()),
    )
    .with_approval_factory(Arc::new(DurableApproval));
    (agent, store)
}

fn register(
    agent: &EmbeddedAgent,
    dir: &Path,
    name: &'static str,
    kind: ToolKind,
    output: &str,
    crash_after_effect: bool,
) {
    agent
        .register_tool(
            ToolDescriptor {
                id: name.into(),
                name: name.into(),
                description: format!("Integration test tool {name}"),
                parameters: json!({"type":"object"}),
                risk_level: "low".into(),
                kind,
                access: vec![],
                trust: ToolTrust::TrustedLocal,
                executor_url: format!("local://{name}"),
                scope: "test".into(),
                version: 1,
                enabled: true,
                source: "external".into(),
            },
            Arc::new(FileTool {
                name,
                file: dir.join(name),
                output: output.into(),
                crash_after_effect,
            }),
        )
        .unwrap();
}

fn goal(turn: &str, text: &str, tools: &[&str]) -> SubmitRun {
    SubmitRun {
        command_id: format!("cmd-{turn}"),
        external_session_id: "session".into(),
        external_turn_id: turn.into(),
        agent_id: "tester".into(),
        goal: text.into(),
        model: ModelSelection {
            provider_config_id: "mock".into(),
            model_id: "script".into(),
            ..Default::default()
        },
        tool_grants: tools.iter().map(|name| name.to_string()).collect(),
        max_steps: 10,
        ..Default::default()
    }
}

fn calls<I>(tools: I) -> Result<ChatResponse, RunError>
where
    I: IntoIterator<Item = ToolCall>,
{
    Ok(ChatResponse {
        tool_calls: tools.into_iter().collect(),
        ..Default::default()
    })
}

fn answer(text: &str) -> Result<ChatResponse, RunError> {
    Ok(ChatResponse {
        content: text.into(),
        ..Default::default()
    })
}

async fn result(agent: &EmbeddedAgent, id: &str) -> agent_core::RunResult {
    tokio::time::timeout(DEADLINE, agent.wait_result(id))
        .await
        .unwrap_or_else(|_| panic!("run never finished: {:?}", agent.get(id)))
        .unwrap()
}

async fn wait_gate(store: &SqliteRunStore, kind: &str) -> String {
    tokio::time::timeout(DEADLINE, async {
        loop {
            if let Some(wait) = store.waits(kind, None).unwrap().first() {
                return wait["id"].as_str().unwrap().to_owned();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("run never parked at {kind}"))
}

fn tools(request: &ChatRequest) -> Vec<(String, String)> {
    request
        .messages
        .iter()
        .filter(|m| m.role == Role::Tool)
        .map(|m| (m.tool_call_id.clone().unwrap(), m.text_content()))
        .collect()
}

fn assert_events(store: &SqliteRunStore, run: &str, kinds: &[&str]) {
    let events = store.journal(run, 0).unwrap();
    let observed: Vec<_> = events
        .iter()
        .filter(|event| {
            let kind = event.kind.as_str();
            kinds.contains(&kind) || matches!(kind, "turn.ended" | "turn.failed")
        })
        .map(|event| event.kind.as_str())
        .collect();
    assert_eq!(observed, kinds);
    assert!(events.windows(2).all(|w| w[0].run_seq < w[1].run_seq));
}

#[tokio::test]
async fn approval_pauses_entire_batch_and_reopened_agent_commits_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let script = Script::new([calls([
        ToolCall::new("read", "read_probe", json!({"value":"read once"})),
        ToolCall::new("change", "gated_edit", json!({"value":"edit once"})),
    ])]);
    let config = RunConfig {
        interactive_permissions: true,
        ..Default::default()
    };
    let (id, gate) = {
        let (agent, store) = open(dir.path(), &script);
        agent.set_run_config(config.clone());
        register(
            &agent,
            dir.path(),
            "read_probe",
            ToolKind::Read,
            "observed",
            false,
        );
        register(
            &agent,
            dir.path(),
            "gated_edit",
            ToolKind::Execute,
            "edited",
            false,
        );
        let id = agent
            .submit(goal(
                "approve",
                "apply the edit",
                &["read_probe", "gated_edit"],
            ))
            .await
            .unwrap()
            .run_id;
        let gate = wait_gate(&store, "approval").await;
        assert!(!dir.path().join("read_probe").exists());
        assert!(!dir.path().join("gated_edit").exists());
        assert!(store
            .open_operations(&id)
            .unwrap()
            .iter()
            .all(|op| op["state"] == "prepared"));
        assert!(agent.pause(&id).unwrap());
        assert_eq!(agent.get(&id).unwrap().status, "paused");
        (id, gate)
    };
    script.assert_consumed(1);

    let script = Script::new([answer("edit verified")]);
    let (agent, store) = open(dir.path(), &script);
    agent.set_run_config(config);
    register(
        &agent,
        dir.path(),
        "read_probe",
        ToolKind::Read,
        "observed",
        false,
    );
    register(
        &agent,
        dir.path(),
        "gated_edit",
        ToolKind::Execute,
        "edited",
        false,
    );
    assert_eq!(agent.recover_running().await.unwrap(), 0);
    let decision = json!({"approved":true,"scope":"once"});
    assert!(agent.signal(&gate, "approval", decision.clone()).unwrap());
    assert!(agent.signal(&gate, "approval", decision).unwrap());
    assert!(agent
        .signal(&gate, "approval", json!({"approved":false,"scope":"once"}))
        .is_err());
    assert_eq!(agent.get(&id).unwrap().status, "paused");
    assert!(!dir.path().join("read_probe").exists());
    assert!(!dir.path().join("gated_edit").exists());
    agent.resume(&id).await.unwrap();

    assert_eq!(result(&agent, &id).await.summary, "edit verified");
    script.assert_consumed(1);
    assert_eq!(
        tools(&script.requests.lock().unwrap()[0]),
        [
            ("read".into(), "observed".into()),
            ("change".into(), "edited".into()),
        ]
    );
    for (name, value) in [("read_probe", "read once\n"), ("gated_edit", "edit once\n")] {
        assert_eq!(
            std::fs::read_to_string(dir.path().join(name)).unwrap(),
            value
        );
    }
    assert!(store.lease(&id).unwrap().lease_until.is_none());
    assert_events(
        &store,
        &id,
        &[
            "permission.ask",
            "turn.paused",
            "permission.decided",
            "tool_result",
            "tool_result",
            "turn.ended",
        ],
    );
}

#[tokio::test]
async fn reopened_question_can_be_answered_or_cancelled_without_executing_handler() {
    for cancel in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let first = Script::new([calls([ToolCall::new(
            "q",
            "ask_user",
            json!({"question":"Which branch?"}),
        )])]);
        let (id, gate) = {
            let (agent, store) = open(dir.path(), &first);
            register(
                &agent,
                dir.path(),
                "ask_user",
                ToolKind::Interaction,
                "",
                false,
            );
            let id = agent
                .submit(goal("question", "choose", &["ask_user"]))
                .await
                .unwrap()
                .run_id;
            let gate = wait_gate(&store, "input").await;
            assert_eq!(agent.get(&id).unwrap().status, "waiting");
            (id, gate)
        };
        first.assert_consumed(1);

        let script = Script::new((!cancel).then(|| answer("branch selected")));
        let (agent, store) = open(dir.path(), &script);
        register(
            &agent,
            dir.path(),
            "ask_user",
            ToolKind::Interaction,
            "",
            false,
        );
        assert_eq!(agent.recover_running().await.unwrap(), 0);
        let input = json!({"answer":"release"});
        if cancel {
            assert!(agent.cancel(&id).unwrap());
            assert_eq!(result(&agent, &id).await.status, "cancelled");
            assert!(agent.signal(&gate, "input", input).is_err());
            assert_events(
                &store,
                &id,
                &["ask_user.pending", "ask_user.expired", "turn.failed"],
            );
            script.assert_consumed(0);
        } else {
            assert!(agent.signal(&gate, "input", input).unwrap());
            assert_eq!(result(&agent, &id).await.summary, "branch selected");
            script.assert_consumed(1);
            assert_eq!(
                tools(&script.requests.lock().unwrap()[0]),
                [("q".into(), "release".into())]
            );
            assert_events(
                &store,
                &id,
                &[
                    "ask_user.pending",
                    "ask_user.answered",
                    "tool_result",
                    "turn.ended",
                ],
            );
        }
        assert!(store.waits("input", None).unwrap().is_empty());
        assert!(!dir.path().join("ask_user").exists());
    }
}

#[tokio::test]
async fn real_loop_recovers_from_process_exit_at_tool_receipt_boundary() {
    const CRASH_DIR: &str = "DANMO_CORE_LOOP_CRASH_DIR";
    const EXIT_UNSETTLED: i32 = 81;
    const EXIT_SETTLED: i32 = 82;
    if let Some(path) = std::env::var_os(CRASH_DIR) {
        let path = PathBuf::from(path);
        let crash_after_effect = !path.join("settled").exists();
        let script = Script::new([calls([ToolCall::new(
            "op",
            "mutation",
            json!({"value":"once"}),
        )])]);
        let (agent, _) = open(&path, &script);
        agent.set_run_config(RunConfig {
            run_lease_ttl: Duration::from_millis(500),
            ..Default::default()
        });
        register(
            &agent,
            &path,
            "mutation",
            ToolKind::Utility,
            "saved",
            crash_after_effect,
        );
        if !crash_after_effect {
            agent.set_tool_result_observer(Arc::new(CrashBeforeResult));
        }
        let id = agent
            .submit(goal("crash", "make one change", &["mutation"]))
            .await
            .unwrap()
            .run_id;
        panic!(
            "tool should terminate the subprocess, got {:?}",
            result(&agent, &id).await
        );
    }

    for settled in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        if settled {
            std::fs::write(dir.path().join("settled"), b"").unwrap();
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "real_loop_recovers_from_process_exit_at_tool_receipt_boundary",
                "--nocapture",
            ])
            .env(CRASH_DIR, dir.path())
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(if settled {
                EXIT_SETTLED
            } else {
                EXIT_UNSETTLED
            }),
            "child stdout: {}\nchild stderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        let script = Script::new(settled.then(|| answer("resumed with receipt")));
        let (agent, store) = open(dir.path(), &script);
        register(
            &agent,
            dir.path(),
            "mutation",
            ToolKind::Utility,
            "saved",
            false,
        );
        let id = store.session_runs("session").unwrap().remove(0).id;
        assert!(store
            .model_history(&id)
            .unwrap()
            .iter()
            .all(|entry| entry.kind != "tool_result"));
        assert_eq!(
            store.open_operations(&id).unwrap()[0]["state"],
            if settled { "settled" } else { "executing" }
        );

        // The crashed process still owns its lease until it expires.
        tokio::time::timeout(DEADLINE, async {
            loop {
                if agent.recover_running().await.unwrap() != 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("crashed run was not reclaimed");
        let done = result(&agent, &id).await;
        assert_eq!(
            std::fs::read_to_string(dir.path().join("mutation")).unwrap(),
            "once\n"
        );
        assert_eq!(store.requires_verification("session").unwrap(), !settled);
        if settled {
            assert_eq!(done.summary, "resumed with receipt");
            script.assert_consumed(1);
            assert_eq!(
                tools(&script.requests.lock().unwrap()[0]),
                [("op".into(), "saved".into())]
            );
            assert_events(&store, &id, &["tool_result", "turn.ended"]);
        } else {
            assert_eq!(done.status, "failed");
            script.assert_consumed(0);
            assert_events(&store, &id, &["tool.uncertain", "turn.failed"]);
        }
        assert_eq!(agent.recover_running().await.unwrap(), 0);
    }
}

#[tokio::test]
async fn serial_compaction_commits_before_next_request_and_replays_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let payload = "x".repeat(6650);
    let script = Script::with_profile(
        ModelProfile {
            context_window: 4500,
            max_output_tokens: 500,
            ..Default::default()
        },
        [
            calls([ToolCall::new(
                "first",
                "probe",
                json!({"value":"FIRST","context":payload}),
            )]),
            calls([ToolCall::new(
                "second",
                "probe",
                json!({"value":"SECOND","context":payload}),
            )]),
            answer("checkpoint-handoff"),
            answer("first turn complete"),
        ],
    );
    let rule = SessionCompactionConfig::default();
    let checkpoint = {
        let (agent, store) = open(dir.path(), &script);
        register(
            &agent,
            dir.path(),
            "probe",
            ToolKind::Utility,
            "probe-output",
            false,
        );
        agent.set_run_config(RunConfig {
            compaction_enabled: true,
            compaction_trigger_ratio: rule.trigger_ratio,
            ..Default::default()
        });
        agent.configure_compaction(rule.clone(), |_| Ok(()));
        let id = agent
            .submit(goal("compact", "original goal", &["probe"]))
            .await
            .unwrap()
            .run_id;
        assert_eq!(result(&agent, &id).await.summary, "first turn complete");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("probe")).unwrap(),
            "FIRST\nSECOND\n"
        );
        let cp = store.checkpoint("session").unwrap().unwrap();
        assert_eq!(cp.summary, "checkpoint-handoff");
        assert_eq!(cp.retain_from_ordinal, 4);
        agent
            .compact_after_turn("session", &id, &rule)
            .await
            .unwrap();
        assert_events(
            &store,
            &id,
            &[
                "tool_result",
                "tool_result",
                "context.compacted",
                "turn.ended",
            ],
        );
        cp
    };
    script.assert_consumed(4);
    {
        let requests = script.requests.lock().unwrap();
        let summary_input = requests[2].messages[0].text_content();
        assert!(summary_input.contains("compaction handoff") && summary_input.contains("FIRST"));
        assert!(!summary_input.contains("SECOND"));
        assert_eq!(
            tools(&requests[3]),
            [("second".into(), "probe-output".into())]
        );
        assert!(requests[3]
            .messages
            .iter()
            .any(|m| m.text_content().contains("checkpoint-handoff")));
    }

    let script = Script::new([answer("second turn complete")]);
    let (reopened, store) = open(dir.path(), &script);
    assert_eq!(store.checkpoint("session").unwrap(), Some(checkpoint));
    assert_eq!(reopened.recover_running().await.unwrap(), 0);
    let id = reopened
        .submit(goal("after-reopen", "new goal", &[]))
        .await
        .unwrap()
        .run_id;
    assert_eq!(result(&reopened, &id).await.summary, "second turn complete");
    script.assert_consumed(1);
    let requests = script.requests.lock().unwrap();
    assert!(requests[0]
        .messages
        .iter()
        .any(|m| m.text_content().contains("checkpoint-handoff")));
    assert!(requests[0]
        .messages
        .iter()
        .any(|m| m.role == Role::User && m.text_content() == "new goal"));
    assert_eq!(
        tools(&requests[0]),
        [("second".into(), "probe-output".into())]
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("probe")).unwrap(),
        "FIRST\nSECOND\n"
    );
}

#[tokio::test]
async fn large_write_is_projected_before_summary_and_raw_data_is_recallable() {
    let dir = tempfile::tempdir().unwrap();
    let content = "large-file-payload\n".repeat(900);
    let long_path = format!("{}.rs", "文".repeat(70));
    let output = "raw-tool-output\n".repeat(72);
    let script = Script::with_profile(
        ModelProfile {
            context_window: 2100,
            max_output_tokens: 100,
            ..Default::default()
        },
        [
            calls([ToolCall::new(
                "write-1",
                "write",
                json!({"path":long_path,"content":content}),
            )]),
            answer("file written"),
        ],
    );
    let (agent, store) = open(dir.path(), &script);
    agent.set_run_config(RunConfig {
        max_tool_output_chars: 384,
        compaction_enabled: true,
        ..Default::default()
    });
    agent.configure_compaction(SessionCompactionConfig::default(), |_| Ok(()));
    register(&agent, dir.path(), "write", ToolKind::Write, &output, false);
    let id = agent
        .submit(goal("write", "create the file", &["write"]))
        .await
        .unwrap()
        .run_id;
    assert_eq!(result(&agent, &id).await.summary, "file written");
    script.assert_consumed(2);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("write")).unwrap(),
        format!("{content}\n")
    );
    assert!(store.checkpoint("session").unwrap().is_none());

    let history = store.model_history(&id).unwrap();
    let assistant = history
        .iter()
        .find(|entry| entry.data["tool_calls"].is_array())
        .unwrap();
    let req = &script.requests.lock().unwrap()[1];
    let preview = req
        .messages
        .iter()
        .find(|m| m.text_content().contains("Recorded write"))
        .unwrap();
    assert!(preview
        .text_content()
        .contains(&format!(r#""entry_id":{}"#, assistant.entry_id)));
    assert!(preview.text_content().contains("recall_tool_result"));
    assert!(preview.text_content().contains(&"文".repeat(53)));
    assert!(!preview.text_content().contains(&"文".repeat(54)));
    assert!(!preview.text_content().contains("large-file-payload"));
    assert!(tools(req).is_empty());

    let hits = store
        .recall_history(HistoryQuery {
            session: "session",
            current_turn: "write",
            entry: Some(assistant.entry_id),
            arguments_for: "write-1",
            ..Default::default()
        })
        .unwrap();
    let original: Value = serde_json::from_str(&hits[0].text).unwrap();
    assert_eq!(original["content"], content);
    assert_eq!(original["path"], long_path);
    let archived = agent
        .recall_tool_result("session", "write", "write-1")
        .unwrap()
        .unwrap();
    assert_eq!(archived.output, output);
    assert!(archived.ingest_truncated);
}

#[tokio::test]
async fn provider_context_overflow_retries_without_repeating_tool_side_effect() {
    let dir = tempfile::tempdir().unwrap();
    let output = "earlier observation ".repeat(400);
    let script = Script::new([
        calls([ToolCall::new("probe-1", "probe", json!({"value":"once"}))]),
        Err(RunError::ContextOverflow(
            "mock provider rejected the context".into(),
        )),
        answer("retry finished"),
    ]);
    let (agent, store) = open(dir.path(), &script);
    agent.set_run_config(RunConfig {
        compaction_enabled: true,
        keep_recent_tool_steps: 0,
        tool_truncate_chars: 512,
        ..Default::default()
    });
    register(
        &agent,
        dir.path(),
        "probe",
        ToolKind::Utility,
        &output,
        false,
    );

    let id = agent
        .submit(goal("overflow", "verify the observation", &["probe"]))
        .await
        .unwrap()
        .run_id;
    assert_eq!(result(&agent, &id).await.summary, "retry finished");
    script.assert_consumed(3);
    let requests = script.requests.lock().unwrap();
    assert_eq!(tools(&requests[1]), [("probe-1".into(), output.clone())]);
    let shortened = tools(&requests[2]);
    assert_eq!(shortened.len(), 1);
    assert_eq!(shortened[0].0, "probe-1");
    assert!(shortened[0].1.len() < output.len() / 2);
    assert!(shortened[0].1.contains("recall_tool_result"));
    assert!(requests[2]
        .messages
        .iter()
        .any(|m| m.role == Role::User && m.text_content() == "verify the observation"));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("probe")).unwrap(),
        "once\n"
    );
    assert_eq!(
        agent
            .recall_tool_result("session", "overflow", "probe-1")
            .unwrap()
            .unwrap()
            .output,
        output,
    );
    assert_events(&store, &id, &["tool_result", "turn.ended"]);
}
