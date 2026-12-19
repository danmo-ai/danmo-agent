use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use llm_types::{Message, Role, Tool};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{EventSink, RunConfig, RunError, RunReport, TurnContext, TurnRunner};
use tokio_util::sync::CancellationToken;

const RECOVERY_TOOL_CLOSED_REASON: &str = "expired (process restarted)";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnRecord {
    pub id: String,
    pub session_id: String,
    pub agent_id: String,
    pub goal: String,
    pub status: String,
    #[serde(default)]
    pub nested: bool,
    /// Creation time in milliseconds; 0 when the store does not track it.
    #[serde(default)]
    pub created_at: u64,
}
#[derive(Debug, Clone)]
pub struct SessionRecord {
    pub id: String,
    pub content: String,
    pub status: String,
}
#[derive(Debug, Clone)]
pub struct ApprovalRecord {
    pub id: String,
    pub session_id: String,
    pub turn_id: String,
    pub status: String,
}

pub trait RecoveryStore: Send + Sync {
    fn turns_by_status(&self, status: &str) -> Vec<TurnRecord>;
    fn update_turn_status(&self, id: &str, status: &str);
    fn pending_approvals(&self) -> Vec<ApprovalRecord>;
    fn update_approval_status(&self, id: &str, status: &str);
    /// Goal recorded in the Turn Log metadata when the host persists it
    /// separately from the Turn row. Empty/None falls back to the Turn row.
    fn turn_log_goal(&self, _turn_id: &str) -> Option<String> {
        None
    }
    fn entries(&self, turn_id: &str) -> Vec<Value>;
    /// Tool outcomes recorded by `TurnLog::settle` in completion order, each
    /// `{"call_id","name","output","error"}`. Stores without them return none.
    fn settled_tool_results(&self, _turn_id: &str) -> Vec<Value> {
        Vec::new()
    }
    fn append(&self, turn_id: &str, typ: &str, data: Value);
    fn create_turn(&self, turn: TurnRecord);
    fn end_turn(&self, id: &str, status: &str);
    fn sessions(&self) -> Vec<SessionRecord>;
    fn session(&self, id: &str) -> Option<SessionRecord>;
    fn update_session_status(&self, id: &str, status: &str);
    /// Maps an external/product turn id (e.g. delegate.started.childTurnId)
    /// to the store-scoped turn id used by events and recovery. The default
    /// identity implementation matches the Go store where both ids are equal.
    fn resolve_turn_id(&self, turn_id: &str) -> String {
        turn_id.to_string()
    }
}

#[derive(Default)]
pub struct MemoryRecoveryStore {
    turns: Mutex<BTreeMap<String, TurnRecord>>,
    sessions: Mutex<BTreeMap<String, SessionRecord>>,
    approvals: Mutex<BTreeMap<String, ApprovalRecord>>,
    entries: Mutex<BTreeMap<String, Vec<Value>>>,
    settled: Mutex<BTreeMap<String, Vec<Value>>>,
}
impl MemoryRecoveryStore {
    pub fn add_settled(&self, turn_id: &str, outcome: Value) {
        self.settled
            .lock()
            .unwrap()
            .entry(turn_id.into())
            .or_default()
            .push(outcome);
    }
    pub fn add_session(&self, session: SessionRecord) {
        self.sessions
            .lock()
            .unwrap()
            .insert(session.id.clone(), session);
    }
    pub fn add_turn(&self, turn: TurnRecord) {
        self.turns.lock().unwrap().insert(turn.id.clone(), turn);
    }
    pub fn add_approval(&self, approval: ApprovalRecord) {
        self.approvals
            .lock()
            .unwrap()
            .insert(approval.id.clone(), approval);
    }
    pub fn approvals(&self) -> Vec<ApprovalRecord> {
        self.approvals.lock().unwrap().values().cloned().collect()
    }
    pub fn set_entries(&self, turn_id: &str, entries: Vec<Value>) {
        self.entries.lock().unwrap().insert(turn_id.into(), entries);
    }
}
impl RecoveryStore for MemoryRecoveryStore {
    fn turns_by_status(&self, status: &str) -> Vec<TurnRecord> {
        self.turns
            .lock()
            .unwrap()
            .values()
            .filter(|turn| status.is_empty() || turn.status == status)
            .cloned()
            .collect()
    }
    fn update_turn_status(&self, id: &str, status: &str) {
        if let Some(turn) = self.turns.lock().unwrap().get_mut(id) {
            turn.status = status.into();
        }
    }
    fn pending_approvals(&self) -> Vec<ApprovalRecord> {
        self.approvals
            .lock()
            .unwrap()
            .values()
            .filter(|approval| approval.status == "pending")
            .cloned()
            .collect()
    }
    fn update_approval_status(&self, id: &str, status: &str) {
        if let Some(approval) = self.approvals.lock().unwrap().get_mut(id) {
            approval.status = status.into();
        }
    }
    fn entries(&self, turn_id: &str) -> Vec<Value> {
        self.entries
            .lock()
            .unwrap()
            .get(turn_id)
            .cloned()
            .unwrap_or_default()
    }
    fn settled_tool_results(&self, turn_id: &str) -> Vec<Value> {
        self.settled
            .lock()
            .unwrap()
            .get(turn_id)
            .cloned()
            .unwrap_or_default()
    }
    fn append(&self, turn_id: &str, typ: &str, data: Value) {
        self.entries
            .lock()
            .unwrap()
            .entry(turn_id.into())
            .or_default()
            .push(json!({"type":typ,"data":data}));
    }
    fn create_turn(&self, turn: TurnRecord) {
        self.turns.lock().unwrap().insert(turn.id.clone(), turn);
    }
    fn end_turn(&self, id: &str, status: &str) {
        self.update_turn_status(id, status);
    }
    fn sessions(&self) -> Vec<SessionRecord> {
        self.sessions.lock().unwrap().values().cloned().collect()
    }
    fn session(&self, id: &str) -> Option<SessionRecord> {
        self.sessions.lock().unwrap().get(id).cloned()
    }
    fn update_session_status(&self, id: &str, status: &str) {
        if let Some(session) = self.sessions.lock().unwrap().get_mut(id) {
            session.status = status.into();
        }
    }
}

#[async_trait]
pub trait ResumeHandler: Send + Sync {
    async fn resume(&self, session_id: &str, turn_id: &str) -> Result<(), RunError>;
}

pub struct RecoveryManager {
    pub store: Arc<dyn RecoveryStore>,
    pub stream: Arc<dyn EventSink>,
    pub resume: Option<Arc<dyn ResumeHandler>>,
}
impl RecoveryManager {
    pub async fn recover_running(&self) -> Result<(), RunError> {
        let mut running = self.store.turns_by_status("running");
        // Nested children go first so child tool closure/turn.failed lands
        // before the parent delegate settlement. Within each group the newest
        // turn wins the single resume slot per session; Go's product IDs are
        // chronological, but agent run IDs are random UUIDs, so order by
        // creation time and only fall back to the id.
        running.sort_by(|a, b| {
            b.nested
                .cmp(&a.nested)
                .then_with(|| b.created_at.cmp(&a.created_at))
                .then_with(|| b.id.cmp(&a.id))
        });
        let mut running_by_session: BTreeMap<String, Vec<TurnRecord>> = BTreeMap::new();
        for turn in &running {
            running_by_session
                .entry(turn.session_id.clone())
                .or_default()
                .push(turn.clone());
        }
        for approval in self.store.pending_approvals() {
            self.store.update_approval_status(&approval.id, "expired");
            let turn_id =
                resolve_approval_turn_id(&approval, &running_by_session, self.stream.as_ref());
            if !approval.session_id.is_empty() && !turn_id.is_empty() {
                self.stream.publish(
                    &approval.session_id,
                    &turn_id,
                    "permission.decided",
                    json!({"approvalId":approval.id,"approved":false,"scope":"once"}),
                );
            }
        }
        let mut resumed_sessions = BTreeSet::new();
        let mut recovered_parent_sessions = BTreeSet::new();
        for turn in running {
            if turn.nested {
                let already_terminal = self
                    .store
                    .turns_by_status("")
                    .into_iter()
                    .find(|candidate| candidate.id == turn.id)
                    .is_some_and(|candidate| {
                        !candidate.status.is_empty() && candidate.status != "running"
                    });
                close_incomplete_tool_pairs(
                    self.store.as_ref(),
                    self.stream.as_ref(),
                    &turn.session_id,
                    &turn.id,
                );
                self.store.update_turn_status(&turn.id, "failed");
                self.store.create_turn(TurnRecord {
                    nested: true,
                    ..turn.clone()
                });
                self.store.end_turn(&turn.id, "failed");
                if !already_terminal {
                    self.stream.publish(
                        &turn.session_id,
                        &turn.id,
                        "turn.failed",
                        json!({"turnId":turn.id,"status":"failed","summary":RECOVERY_TOOL_CLOSED_REASON}),
                    );
                }
                continue;
            }
            close_incomplete_tool_pairs(
                self.store.as_ref(),
                self.stream.as_ref(),
                &turn.session_id,
                &turn.id,
            );
            if self.store.entries(&turn.id).is_empty() {
                self.store.update_turn_status(&turn.id, "failed");
                self.store.create_turn(turn.clone());
                self.store.end_turn(&turn.id, "failed");
                continue;
            }
            if !recovered_parent_sessions.insert(turn.session_id.clone()) {
                self.store.update_turn_status(&turn.id, "failed");
                self.store.create_turn(turn.clone());
                self.store.end_turn(&turn.id, "failed");
                continue;
            }
            if let Some(resume) = &self.resume {
                if resume.resume(&turn.session_id, &turn.id).await.is_ok() {
                    resumed_sessions.insert(turn.session_id.clone());
                } else {
                    self.store.update_turn_status(&turn.id, "failed");
                    self.store.end_turn(&turn.id, "failed");
                }
            }
        }
        for session in self.store.sessions() {
            if session.status != "active" || resumed_sessions.contains(&session.id) {
                continue;
            }
            let turns = self
                .store
                .turns_by_status("")
                .into_iter()
                .filter(|turn| turn.session_id == session.id)
                .collect::<Vec<_>>();
            let has_running = turns.iter().any(|turn| turn.status == "running");
            if has_running {
                continue;
            }
            let has_failed = turns
                .iter()
                .any(|turn| matches!(turn.status.as_str(), "failed" | "cancelled" | "timeout"));
            let status = if has_failed || turns.is_empty() {
                "failed"
            } else {
                "completed"
            };
            self.store.update_session_status(&session.id, status);
        }
        Ok(())
    }
}

fn resolve_approval_turn_id(
    approval: &ApprovalRecord,
    running_by_session: &BTreeMap<String, Vec<TurnRecord>>,
    stream: &dyn EventSink,
) -> String {
    if !approval.turn_id.is_empty() {
        return approval.turn_id.clone();
    }
    if approval.session_id.is_empty() {
        return String::new();
    }
    for event in stream.events_since(&approval.session_id) {
        if event["type"] != "permission.ask" {
            continue;
        }
        if event["payload"]["approvalId"].as_str() == Some(approval.id.as_str()) {
            if let Some(turn_id) = event["turnId"].as_str() {
                if !turn_id.is_empty() {
                    return turn_id.to_string();
                }
            }
        }
    }
    if let Some(turns) = running_by_session.get(&approval.session_id) {
        if turns.len() == 1 {
            return turns[0].id.clone();
        }
    }
    String::new()
}

#[derive(Default, Clone)]
struct RecoveryTurnStreamState {
    terminal: BTreeSet<String>,
    names: BTreeMap<String, String>,
    inputs: BTreeMap<String, Value>,
    open_from_stream: BTreeSet<String>,
    delegates: BTreeMap<String, (String, String)>,
    delegate_completed: BTreeSet<String>,
    delegate_child_done: BTreeSet<String>,
    turn_terminal: bool,
}

fn scan_turn_stream_state(
    stream: &dyn EventSink,
    session_id: &str,
    turn_id: &str,
) -> RecoveryTurnStreamState {
    let mut state = RecoveryTurnStreamState::default();
    if session_id.is_empty() || turn_id.is_empty() {
        return state;
    }
    for event in stream.events_since(session_id) {
        if event["turnId"].as_str().unwrap_or_default() != turn_id {
            continue;
        }
        let typ = event["type"].as_str().unwrap_or_default();
        let payload = &event["payload"];
        match typ {
            "tool.pending" | "tool.running" => {
                let Some(call_id) = payload["callId"].as_str().filter(|id| !id.is_empty()) else {
                    continue;
                };
                if !state.terminal.contains(call_id) {
                    state.open_from_stream.insert(call_id.to_string());
                }
                if let Some(name) = payload["name"].as_str().filter(|name| !name.is_empty()) {
                    state.names.insert(call_id.to_string(), name.to_string());
                }
                if payload.get("input").is_some_and(|input| !input.is_null()) {
                    state
                        .inputs
                        .insert(call_id.to_string(), payload["input"].clone());
                }
            }
            "tool_result" => {
                if let Some(call_id) = payload["call_id"].as_str().filter(|id| !id.is_empty()) {
                    state.terminal.insert(call_id.to_string());
                    state.open_from_stream.remove(call_id);
                }
            }
            "tool.completed" | "tool.error" => {
                let Some(call_id) = payload["callId"].as_str().filter(|id| !id.is_empty()) else {
                    continue;
                };
                state.terminal.insert(call_id.to_string());
                state.open_from_stream.remove(call_id);
                if let Some(name) = payload["name"].as_str().filter(|name| !name.is_empty()) {
                    state.names.insert(call_id.to_string(), name.to_string());
                }
            }
            "ask_user.pending" => {
                let call_id = payload["callId"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .or_else(|| payload["askId"].as_str().filter(|id| !id.is_empty()));
                let Some(call_id) = call_id else {
                    continue;
                };
                if state.terminal.contains(call_id) {
                    continue;
                }
                state.open_from_stream.insert(call_id.to_string());
                state.names.insert(call_id.to_string(), "ask_user".into());
            }
            "delegate.started" => {
                let Some(call_id) = payload["callId"].as_str().filter(|id| !id.is_empty()) else {
                    continue;
                };
                let agent_id = payload["agentId"].as_str().unwrap_or_default().to_string();
                let child_id = payload["childTurnId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                state
                    .delegates
                    .insert(call_id.to_string(), (agent_id, child_id));
                if state.names.get(call_id).is_none_or(|name| name.is_empty()) {
                    state
                        .names
                        .insert(call_id.to_string(), "delegate_agent".into());
                }
            }
            "delegate.completed" => {
                if let Some(call_id) = payload["callId"].as_str().filter(|id| !id.is_empty()) {
                    state.delegate_completed.insert(call_id.to_string());
                }
                if let Some(child_id) = payload["childTurnId"].as_str().filter(|id| !id.is_empty())
                {
                    state.delegate_child_done.insert(child_id.to_string());
                }
            }
            "turn.failed" | "turn.ended" | "report" => state.turn_terminal = true,
            _ => {}
        }
    }
    state
}

struct PendingClose {
    name: String,
    input: Value,
    jsonl_calls: Vec<crate::turnlog::IncompleteToolCall>,
}

pub fn close_incomplete_tool_pairs(
    store: &dyn RecoveryStore,
    stream: &dyn EventSink,
    session_id: &str,
    turn_id: &str,
) {
    if session_id.is_empty() || turn_id.is_empty() {
        return;
    }
    let entries = store.entries(turn_id);
    let from_jsonl = crate::turnlog::list_incomplete_tool_calls(&entries);
    let mut state = scan_turn_stream_state(stream, session_id, turn_id);
    let mut order: Vec<String> = Vec::new();
    let mut by_id: BTreeMap<String, PendingClose> = BTreeMap::new();
    let add = |order: &mut Vec<String>,
               by_id: &mut BTreeMap<String, PendingClose>,
               call_id: String,
               name: String,
               input: Value,
               jsonl_call: Option<crate::turnlog::IncompleteToolCall>| {
        if call_id.is_empty() {
            return;
        }
        if let Some(existing) = by_id.get_mut(&call_id) {
            if existing.name.is_empty() && !name.is_empty() {
                existing.name = name;
            }
            if (existing.input.is_null() || existing.input == json!({}))
                && !input.is_null()
                && input != json!({})
            {
                existing.input = input;
            }
            if let Some(call) = jsonl_call {
                existing.jsonl_calls.push(call);
            }
            return;
        }
        by_id.insert(
            call_id.clone(),
            PendingClose {
                name,
                input,
                jsonl_calls: jsonl_call.into_iter().collect(),
            },
        );
        order.push(call_id);
    };
    for call in from_jsonl {
        add(
            &mut order,
            &mut by_id,
            call.call_id.clone(),
            call.name.clone(),
            call.input.clone(),
            Some(call),
        );
    }
    for call_id in state.open_from_stream.clone() {
        add(
            &mut order,
            &mut by_id,
            call_id.clone(),
            state.names.get(&call_id).cloned().unwrap_or_default(),
            state.inputs.get(&call_id).cloned().unwrap_or(Value::Null),
            None,
        );
    }
    for (call_id, _) in state.delegates.clone() {
        if state.terminal.contains(&call_id) && state.delegate_completed.contains(&call_id) {
            continue;
        }
        add(
            &mut order,
            &mut by_id,
            call_id.clone(),
            "delegate_agent".into(),
            state.inputs.get(&call_id).cloned().unwrap_or(Value::Null),
            None,
        );
    }
    if order.is_empty() {
        return;
    }
    let mut settled = unconsumed_settled_results(store, turn_id, &entries);
    for call_id in order {
        let Some(info) = by_id.remove(&call_id) else {
            continue;
        };
        let name = if info.name.is_empty() {
            "tool".to_string()
        } else {
            info.name.clone()
        };
        let mut replayed = None;
        for call in info.jsonl_calls {
            let result_name = if call.name.is_empty() {
                name.clone()
            } else {
                call.name
            };
            let outcome = settled
                .get_mut(&call.call_id)
                .and_then(std::collections::VecDeque::pop_front);
            match outcome {
                Some(outcome) => {
                    let output = outcome["output"].as_str().unwrap_or_default().to_string();
                    let error = outcome["error"].as_str().unwrap_or_default().to_string();
                    let presentation = if error.is_empty() {
                        json!({"status":"completed"})
                    } else {
                        json!({"status":"error","error":error})
                    };
                    store.append(
                        turn_id,
                        "tool_result",
                        json!({"call_id":call.call_id,"name":result_name,"output":output,"presentation":presentation}),
                    );
                    replayed = Some((output, error));
                }
                None => store.append(
                    turn_id,
                    "tool_result",
                    json!({"call_id":call.call_id,"name":result_name,"output":RECOVERY_TOOL_CLOSED_REASON}),
                ),
            }
        }
        if let Some((output, error)) = replayed.filter(|_| !state.terminal.contains(&call_id)) {
            let payload = if error.is_empty() {
                json!({"callId":call_id,"name":name,"status":"completed","output":output})
            } else {
                json!({"callId":call_id,"name":name,"status":"error","error":error})
            };
            let kind = if error.is_empty() {
                "tool.completed"
            } else {
                "tool.error"
            };
            stream.publish(session_id, turn_id, kind, payload);
            state.terminal.insert(call_id.clone());
        }
        if !state.terminal.contains(&call_id) {
            let mut payload = json!({"callId":call_id,"name":name,"status":"error","error":RECOVERY_TOOL_CLOSED_REASON});
            let has_input = info
                .input
                .as_object()
                .is_some_and(|input| !input.is_empty());
            if has_input {
                payload["input"] = info.input.clone();
            }
            stream.publish(session_id, turn_id, "tool.error", payload);
            if name == "ask_user" {
                stream.publish(
                    session_id,
                    turn_id,
                    "ask_user.expired",
                    json!({"callId":call_id,"reason":RECOVERY_TOOL_CLOSED_REASON}),
                );
            }
            state.terminal.insert(call_id.clone());
        }
        let meta = state.delegates.get(&call_id).cloned();
        let is_delegate = meta.is_some() || name == "delegate_agent";
        if !is_delegate {
            continue;
        }
        let (mut agent_id, child_turn_id) = meta.unwrap_or_default();
        if agent_id.is_empty() {
            if let Some(value) = info
                .input
                .get("agent_id")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
            {
                agent_id = value.to_string();
            }
        }
        settle_recovered_delegate(
            store,
            stream,
            session_id,
            turn_id,
            &call_id,
            &agent_id,
            &child_turn_id,
            &mut state,
        );
    }
}

/// Settled outcomes not yet committed as a tool_result, per call id in order.
/// Earlier invocations that reuse a call id already consumed their entries.
fn unconsumed_settled_results(
    store: &dyn RecoveryStore,
    turn_id: &str,
    entries: &[Value],
) -> BTreeMap<String, std::collections::VecDeque<Value>> {
    let mut committed: BTreeMap<String, usize> = BTreeMap::new();
    for entry in entries {
        if entry["type"] == "tool_result" {
            if let Some(id) = entry["data"]["call_id"].as_str() {
                *committed.entry(id.to_string()).or_default() += 1;
            }
        }
    }
    let mut out: BTreeMap<String, std::collections::VecDeque<Value>> = BTreeMap::new();
    for outcome in store.settled_tool_results(turn_id) {
        let Some(id) = outcome["call_id"].as_str().filter(|id| !id.is_empty()) else {
            continue;
        };
        if let Some(skip) = committed.get_mut(id).filter(|skip| **skip > 0) {
            *skip -= 1;
            continue;
        }
        out.entry(id.to_string()).or_default().push_back(outcome);
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn settle_recovered_delegate(
    store: &dyn RecoveryStore,
    stream: &dyn EventSink,
    session_id: &str,
    parent_turn_id: &str,
    call_id: &str,
    agent_id: &str,
    child_turn_id: &str,
    state: &mut RecoveryTurnStreamState,
) {
    let mut status = "failed".to_string();
    let mut child_done = false;
    if !child_turn_id.is_empty() {
        let child_store_id = store.resolve_turn_id(child_turn_id);
        if let Some(child) = store
            .turns_by_status("")
            .into_iter()
            .find(|turn| turn.id == child_store_id)
        {
            match child.status.as_str() {
                "running" | "" => {
                    store.update_turn_status(&child_store_id, "failed");
                }
                other => {
                    child_done = true;
                    status = other.to_string();
                }
            }
        }
        let child_state = scan_turn_stream_state(stream, session_id, &child_store_id);
        if child_state.turn_terminal {
            child_done = true;
        }
        if !child_done {
            store.update_turn_status(&child_store_id, "failed");
            store.end_turn(&child_store_id, "failed");
            stream.publish(
                session_id,
                &child_store_id,
                "turn.failed",
                json!({"turnId":child_turn_id,"status":"failed","summary":RECOVERY_TOOL_CLOSED_REASON}),
            );
        }
    }
    if state.delegate_completed.contains(call_id) {
        return;
    }
    if !child_turn_id.is_empty() && state.delegate_child_done.contains(child_turn_id) {
        state.delegate_completed.insert(call_id.to_string());
        return;
    }
    let summary = if status != "failed" {
        ""
    } else {
        RECOVERY_TOOL_CLOSED_REASON
    };
    stream.publish(
        session_id,
        parent_turn_id,
        "delegate.completed",
        json!({
            "agentId":agent_id,
            "status":status,
            "summary":summary,
            "childTurnId":child_turn_id,
            "callId":call_id,
        }),
    );
    state.delegate_completed.insert(call_id.to_string());
    if !child_turn_id.is_empty() {
        state.delegate_child_done.insert(child_turn_id.to_string());
    }
}

#[derive(Clone)]
pub struct ResumeSpec {
    pub model: String,
    pub profile: llm_types::ModelProfile,
    pub generation: llm_types::GenerationOptions,
    pub max_steps: usize,
    pub tools: Vec<Tool>,
    pub turn_context: String,
    pub persona: String,
    pub checkpoint: String,
    pub active_todos: String,
    pub file_changes: String,
    pub history: Vec<Message>,
    pub history_includes_current: bool,
    pub attachments: Vec<agent_core::AgentAttachment>,
    pub active_skills: Vec<agent_core::SkillDescriptor>,
    pub skill_tools_active: bool,
    pub plan_mode: bool,
    pub steers: Option<Arc<dyn crate::SteerSource>>,
    pub tool_context: agent_core::ToolContext,
}
#[allow(clippy::too_many_arguments)] // Mirrors the Go ResumeTurn dependency set during differential migration.
pub async fn resume_turn(
    store: Arc<dyn RecoveryStore>,
    stream: Arc<dyn EventSink>,
    runner: &TurnRunner,
    session_id: &str,
    turn_id: &str,
    persona: &str,
    checkpoint: &str,
    config: RunConfig,
    cancellation: CancellationToken,
) -> Result<RunReport, RunError> {
    resume_turn_with_spec(
        store,
        stream,
        runner,
        session_id,
        turn_id,
        ResumeSpec {
            model: "mock/model".into(),
            profile: llm_types::ModelProfile::default(),
            generation: llm_types::GenerationOptions::default(),
            max_steps: config.max_steps,
            tools: builtin_tool_schemas(),
            turn_context:
                "Current time: <normalized>)\nWorking directory: <normalized>Model: mock/model"
                    .into(),
            persona: persona.into(),
            checkpoint: checkpoint.into(),
            active_todos: String::new(),
            file_changes: String::new(),
            history: vec![],
            history_includes_current: false,
            attachments: vec![],
            active_skills: vec![],
            skill_tools_active: false,
            plan_mode: false,
            steers: None,
            tool_context: agent_core::ToolContext::default(),
        },
        config,
        cancellation,
    )
    .await
}

#[allow(clippy::too_many_arguments)] // Same Go ResumeTurn boundary, with fixture values isolated in ResumeSpec.
pub async fn resume_turn_with_spec(
    store: Arc<dyn RecoveryStore>,
    stream: Arc<dyn EventSink>,
    runner: &TurnRunner,
    session_id: &str,
    turn_id: &str,
    spec: ResumeSpec,
    config: RunConfig,
    cancellation: CancellationToken,
) -> Result<RunReport, RunError> {
    let turn = store
        .turns_by_status("")
        .into_iter()
        .find(|turn| turn.id == turn_id)
        .ok_or_else(|| RunError::Tool("turn not found".into()))?;
    if turn.nested {
        return Err(RunError::Tool(
            "nested turns cannot be resumed independently".into(),
        ));
    }
    close_incomplete_tool_pairs(store.as_ref(), stream.as_ref(), session_id, turn_id);
    let session = store
        .session(session_id)
        .ok_or_else(|| RunError::Tool("session not found".into()))?;
    let goal = store
        .turn_log_goal(turn_id)
        .filter(|goal| !goal.is_empty())
        .or_else(|| (!turn.goal.is_empty()).then(|| turn.goal.clone()))
        .unwrap_or_else(|| session.content.clone());
    stream.publish(
        session_id,
        turn_id,
        "turn.started",
        json!({"turnId":turn_id,"agentId":turn.agent_id,"goal":goal}),
    );
    let mut user_payload = json!({"content": goal});
    if !spec.attachments.is_empty() {
        let mut items = vec![];
        for attachment in &spec.attachments {
            if attachment.data.is_empty() {
                continue;
            }
            let kind = if attachment.kind.is_empty() {
                "image"
            } else {
                attachment.kind.as_str()
            };
            let mime = if attachment.mime_type.is_empty() {
                "image/png"
            } else {
                attachment.mime_type.as_str()
            };
            let mut item = serde_json::Map::new();
            item.insert("type".into(), json!(kind));
            if !attachment.name.is_empty() {
                item.insert("name".into(), json!(attachment.name));
            }
            if !attachment.mime_type.is_empty() {
                item.insert("mimeType".into(), json!(attachment.mime_type));
            }
            item.insert(
                "dataUrl".into(),
                json!(format!("data:{mime};base64,{}", attachment.data)),
            );
            items.push(Value::Object(item));
        }
        if !items.is_empty() {
            user_payload["attachments"] = json!(items);
        }
    }
    stream.resume_user(session_id, turn_id, user_payload);
    store.create_turn(TurnRecord {
        status: "running".into(),
        ..turn.clone()
    });
    let system = crate::prompt::build_system_prompt_with_checkpoint(
        &spec.persona,
        &spec.active_skills,
        &spec.checkpoint,
        &spec.active_todos,
        &spec.file_changes,
    );
    let mut messages = vec![Message::new(
        Role::System,
        vec![llm_types::ContentPart::text(system)],
    )];
    let turn_messages = entries_to_messages(&store.entries(turn_id));
    let turn_has_goal = history_has_user_goal(&turn_messages, &goal);
    messages.extend(spec.history);
    if !spec.history_includes_current {
        messages.extend(turn_messages);
    }
    if !turn_has_goal {
        store.append(turn_id, "user", json!({"content":goal}));
        messages.push(Message::user(&goal));
    }
    let context = TurnContext {
        session_id: session_id.into(),
        turn_id: turn_id.into(),
        agent_id: turn.agent_id.clone(),
        model: spec.model,
        profile: spec.profile,
        generation: spec.generation,
        max_steps: spec.max_steps,
        messages,
        tools: spec.tools,
        turn_context: spec.turn_context,
        steers: spec.steers,
        active_skills: spec.active_skills,
        skill_tools_active: spec.skill_tools_active,
        plan_mode: spec.plan_mode,
        tool_context: spec.tool_context,
    };
    match runner.run(context, config, cancellation).await {
        Ok(report) => {
            let status = if report.status == "done" {
                "completed"
            } else {
                "failed"
            };
            store.end_turn(turn_id, status);
            store.update_session_status(
                session_id,
                if status == "completed" {
                    "completed"
                } else {
                    "failed"
                },
            );
            stream.publish(
                session_id,
                turn_id,
                "session.completed",
                json!({"summary":report.summary,"status":report.status}),
            );
            Ok(report)
        }
        Err(error) => {
            let already_cancelled = store
                .turns_by_status("")
                .into_iter()
                .find(|turn| turn.id == turn_id)
                .is_some_and(|turn| turn.status == "cancelled");
            if already_cancelled {
                if matches!(error, RunError::Cancelled) {
                    store.update_session_status(session_id, "completed");
                }
                return Err(error);
            }
            let (status, summary, session_status) = match &error {
                RunError::Cancelled => ("cancelled", "cancelled".to_string(), "completed"),
                _ => ("failed", error.to_string(), "failed"),
            };
            store.end_turn(turn_id, status);
            store.update_session_status(session_id, session_status);
            stream.publish(
                session_id,
                turn_id,
                "turn.failed",
                json!({"turnId":turn_id,"status":status,"summary":summary}),
            );
            Err(error)
        }
    }
}

fn history_has_user_goal(messages: &[Message], goal: &str) -> bool {
    messages
        .iter()
        .any(|message| message.role == Role::User && message.text_content() == goal)
}
fn entries_to_messages(entries: &[Value]) -> Vec<Message> {
    crate::turnlog::entries_to_messages(entries)
}

fn builtin_tool_schemas() -> Vec<Tool> {
    let schemas: Vec<Value> = serde_json::from_str(include_str!(
        "../../../tests/fixtures/builtin-tool-schemas.json"
    ))
    .expect("generated builtin schemas");
    schemas
        .into_iter()
        .map(|schema| Tool {
            name: schema["name"].as_str().unwrap_or_default().into(),
            description: Some(schema["description"].as_str().unwrap_or_default().into()),
            parameters: schema["parameters"].clone(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        trace::{TraceChatProvider, TraceEventSink},
        ToolRegistry,
    };
    use agent_core::{diff, RunTrace};

    struct RecordingResume(Mutex<Vec<String>>);
    #[async_trait]
    impl ResumeHandler for RecordingResume {
        async fn resume(&self, _session_id: &str, turn_id: &str) -> Result<(), RunError> {
            self.0.lock().unwrap().push(turn_id.to_string());
            Ok(())
        }
    }

    #[tokio::test]
    async fn the_newest_parent_turn_wins_the_resume_slot_regardless_of_id_order() {
        let store = Arc::new(MemoryRecoveryStore::default());
        for (id, created_at) in [("turn-a-newer", 200), ("turn-z-older", 100)] {
            store.add_turn(TurnRecord {
                id: id.into(),
                session_id: "session-1".into(),
                agent_id: "agent-1".into(),
                goal: "goal".into(),
                status: "running".into(),
                nested: false,
                created_at,
            });
            store.set_entries(id, vec![json!({"type":"user","data":{"content":"goal"}})]);
        }
        let resume = Arc::new(RecordingResume(Mutex::new(vec![])));
        RecoveryManager {
            store: store.clone(),
            stream: Arc::new(TraceEventSink::default()),
            resume: Some(resume.clone()),
        }
        .recover_running()
        .await
        .unwrap();
        assert_eq!(*resume.0.lock().unwrap(), vec!["turn-a-newer".to_string()]);
        let older = store
            .turns_by_status("")
            .into_iter()
            .find(|turn| turn.id == "turn-z-older")
            .unwrap();
        assert_eq!(older.status, "failed");
    }

    #[test]
    fn a_committed_tool_result_in_the_journal_is_terminal_even_without_tool_completed() {
        let stream = TraceEventSink::default();
        stream.publish(
            "session-1",
            "turn-1",
            "tool.running",
            json!({"callId":"call-1","name":"write"}),
        );
        stream.publish(
            "session-1",
            "turn-1",
            "tool_result",
            json!({"call_id":"call-1","output":"ok"}),
        );
        let state = scan_turn_stream_state(&stream, "session-1", "turn-1");
        assert!(state.terminal.contains("call-1"));
        assert!(state.open_from_stream.is_empty());
    }

    #[tokio::test]
    async fn recovery_matches_go_fixture() {
        let store = Arc::new(MemoryRecoveryStore::default());
        store.add_session(SessionRecord {
            id: "session-1".into(),
            content: "hi".into(),
            status: "active".into(),
        });
        store.add_turn(TurnRecord {
            id: "turn-nested".into(),
            session_id: "session-1".into(),
            agent_id: "agent-1".into(),
            goal: "nested".into(),
            status: "running".into(),
            nested: true,
            created_at: 0,
        });
        store.add_turn(TurnRecord {
            id: "turn-empty".into(),
            session_id: "session-1".into(),
            agent_id: "agent-1".into(),
            goal: "empty".into(),
            status: "running".into(),
            nested: false,
            created_at: 0,
        });
        store.set_entries("turn-nested", vec![json!({"type":"assistant","data":{"tool_calls":[{"id":"call-1","name":"write","arguments":{}}]}})]);
        store.add_approval(ApprovalRecord {
            id: "approval-1".into(),
            session_id: "session-1".into(),
            turn_id: "turn-nested".into(),
            status: "pending".into(),
        });
        let stream = Arc::new(TraceEventSink::default());
        let manager = RecoveryManager {
            store: store.clone(),
            stream: stream.clone(),
            resume: None,
        };
        manager.recover_running().await.unwrap();
        let mut turn_log = vec![];
        for id in ["turn-nested", "turn-empty"] {
            for entry in store.entries(id) {
                turn_log.push(json!({"turnId":id,"type":entry["type"],"data":entry["data"]}));
            }
        }
        let trace = RunTrace {
            exchanges: vec![],
            events: stream.events(),
            turn_log,
            turn_status: store
                .turns_by_status("")
                .into_iter()
                .map(|turn| (turn.id, turn.status))
                .collect(),
            session_status: store
                .sessions()
                .into_iter()
                .map(|session| (session.id, session.status))
                .collect(),
            approvals: store
                .approvals()
                .into_iter()
                .map(|approval| (approval.id, approval.status))
                .collect(),
        };
        let expected: RunTrace = serde_json::from_str(include_str!(
            "../../../tests/fixtures/recover-nested-empty-approval.json"
        ))
        .unwrap();
        assert!(
            diff(&expected, &trace).is_zero(),
            "{:#?}",
            diff(&expected, &trace).differences
        );
    }

    #[test]
    fn close_replays_settled_outcomes_and_expires_only_lost_calls() {
        let store = MemoryRecoveryStore::default();
        store.set_entries(
            "turn-1",
            vec![
                json!({"type":"user","data":{"content":"goal"}}),
                json!({"type":"assistant","data":{"tool_calls":[
                    {"id":"c1","name":"write","arguments":{}},
                    {"id":"c2","name":"exec","arguments":{}},
                    {"id":"c3","name":"exec","arguments":{}}
                ]}}),
            ],
        );
        store.add_settled(
            "turn-1",
            json!({"call_id":"c1","name":"write","output":"wrote file","error":""}),
        );
        store.add_settled(
            "turn-1",
            json!({"call_id":"c3","name":"exec","output":"boom","error":"exit 1"}),
        );
        let stream = TraceEventSink::default();
        close_incomplete_tool_pairs(&store, &stream, "session-1", "turn-1");
        let results: Vec<Value> = store
            .entries("turn-1")
            .into_iter()
            .filter(|entry| entry["type"] == "tool_result")
            .map(|entry| entry["data"].clone())
            .collect();
        assert_eq!(results.len(), 3);
        assert_eq!(results[0]["output"], "wrote file");
        assert_eq!(results[0]["presentation"]["status"], "completed");
        assert_eq!(results[1]["output"], RECOVERY_TOOL_CLOSED_REASON);
        assert_eq!(results[2]["output"], "boom");
        assert_eq!(results[2]["presentation"]["error"], "exit 1");
        let kinds: Vec<String> = stream
            .events()
            .iter()
            .map(|event| event["type"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(kinds, vec!["tool.completed", "tool.error", "tool.error"]);

        close_incomplete_tool_pairs(&store, &stream, "session-1", "turn-1");
        assert_eq!(store.entries("turn-1").len(), 5, "closing is idempotent");
    }

    struct FailingResume;
    #[async_trait::async_trait]
    impl ResumeHandler for FailingResume {
        async fn resume(&self, _session_id: &str, _turn_id: &str) -> Result<(), RunError> {
            Err(RunError::Tool("resume setup failed".into()))
        }
    }

    #[tokio::test]
    async fn failed_resume_start_reconciles_session_to_failed() {
        let store = Arc::new(MemoryRecoveryStore::default());
        store.add_session(SessionRecord {
            id: "session-1".into(),
            content: "goal".into(),
            status: "active".into(),
        });
        store.add_turn(TurnRecord {
            id: "turn-1".into(),
            session_id: "session-1".into(),
            agent_id: "agent-1".into(),
            goal: "goal".into(),
            status: "running".into(),
            nested: false,
            created_at: 0,
        });
        store.set_entries(
            "turn-1",
            vec![json!({"type":"user","data":{"content":"goal"}})],
        );
        RecoveryManager {
            store: store.clone(),
            stream: Arc::new(TraceEventSink::default()),
            resume: Some(Arc::new(FailingResume)),
        }
        .recover_running()
        .await
        .unwrap();
        assert_eq!(store.turns_by_status("")[0].status, "failed");
        assert_eq!(store.sessions()[0].status, "failed");
    }

    struct StoreTurnLog {
        store: Arc<dyn RecoveryStore>,
        turn_id: String,
    }
    impl crate::TurnLog for StoreTurnLog {
        fn append(&self, typ: &str, data: Value) -> Result<(), RunError> {
            self.store.append(&self.turn_id, typ, data);
            Ok(())
        }
    }

    #[tokio::test]
    async fn resume_matches_go_fixture() {
        let store = Arc::new(MemoryRecoveryStore::default());
        store.add_session(SessionRecord {
            id: "session-1".into(),
            content: "hi".into(),
            status: "active".into(),
        });
        store.add_turn(TurnRecord {
            id: "turn-1".into(),
            session_id: "session-1".into(),
            agent_id: "agent-1".into(),
            goal: "hi".into(),
            status: "running".into(),
            nested: false,
            created_at: 0,
        });
        store.set_entries("turn-1", vec![
            json!({"type":"user","data":{"content":"hi"}}),
            json!({"type":"assistant","data":{"tool_calls":[{"id":"call-1","name":"write","arguments":{}}]}}),
        ]);
        let provider = Arc::new(TraceChatProvider::with_responses(vec![
            TraceChatProvider::text("resumed"),
        ]));
        let stream = Arc::new(TraceEventSink::default());
        let runner = TurnRunner {
            provider: provider.clone(),
            stream: stream.clone(),
            log: Arc::new(StoreTurnLog {
                store: store.clone(),
                turn_id: "turn-1".into(),
            }),
            registry: ToolRegistry::default(),
            approval: None,
            observer: None,
        };
        resume_turn(
            store.clone(),
            stream.clone(),
            &runner,
            "session-1",
            "turn-1",
            "system",
            "previous summary",
            RunConfig {
                max_steps: 5,
                ..Default::default()
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let turn_log = store
            .entries("turn-1")
            .into_iter()
            .map(|entry| json!({"turnId":"turn-1","type":entry["type"],"data":entry["data"]}))
            .collect();
        let trace = RunTrace {
            exchanges: provider.exchanges(),
            events: stream.events(),
            turn_log,
            turn_status: store
                .turns_by_status("")
                .into_iter()
                .map(|turn| (turn.id, turn.status))
                .collect(),
            session_status: store
                .sessions()
                .into_iter()
                .map(|session| (session.id, session.status))
                .collect(),
            approvals: Default::default(),
        };
        let expected: RunTrace = serde_json::from_str(include_str!(
            "../../../tests/fixtures/resume-checkpoint-tool-pair.json"
        ))
        .unwrap();
        assert!(
            diff(&expected, &trace).is_zero(),
            "{:#?}",
            diff(&expected, &trace).differences
        );
    }

    #[tokio::test]
    async fn nested_resume_is_rejected_before_publishing_events() {
        let store = Arc::new(MemoryRecoveryStore::default());
        store.add_session(SessionRecord {
            id: "session-1".into(),
            content: "child".into(),
            status: "active".into(),
        });
        store.add_turn(TurnRecord {
            id: "child-turn".into(),
            session_id: "session-1".into(),
            agent_id: "child-agent".into(),
            goal: "child".into(),
            status: "failed".into(),
            nested: true,
            created_at: 0,
        });
        store.set_entries(
            "child-turn",
            vec![json!({"type":"user","data":{"content":"child"}})],
        );
        let stream = Arc::new(TraceEventSink::default());
        let runner = TurnRunner {
            provider: Arc::new(TraceChatProvider::default()),
            stream: stream.clone(),
            log: Arc::new(StoreTurnLog {
                store: store.clone(),
                turn_id: "child-turn".into(),
            }),
            registry: ToolRegistry::default(),
            approval: None,
            observer: None,
        };
        let error = resume_turn(
            store,
            stream.clone(),
            &runner,
            "session-1",
            "child-turn",
            "system",
            "",
            RunConfig::default(),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("nested turns cannot be resumed"));
        assert!(stream.events().is_empty());
    }
}
