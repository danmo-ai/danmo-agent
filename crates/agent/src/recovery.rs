use std::collections::BTreeSet;

use agent_core::RunRecord;
use agent_store::{SqliteRunStore, StoreError};
use serde_json::{json, Value};

pub(crate) const RESTART_REASON: &str = "expired (process restarted)";

/// Leaves an interrupted run's journal consistent, whether it is resumed or
/// failed next: no approval or question is left waiting and every tool call
/// has a result. Safe to run more than once.
pub(crate) fn repair_interrupted_run(
    store: &SqliteRunStore,
    run_id: &str,
) -> Result<(), StoreError> {
    for approval_id in store.open_approvals(run_id)? {
        store.append_ui_event(
            run_id,
            "permission.decided",
            &json!({"approvalId":approval_id,"approved":false,"scope":"once","reason":"expired"}),
        )?;
    }
    let questions: BTreeSet<String> = store.open_questions(run_id)?.into_iter().collect();
    for call_id in close_open_tool_calls(store, run_id)? {
        if questions.contains(&call_id) {
            store.append_ui_event(
                run_id,
                "ask_user.expired",
                &json!({"callId":call_id,"reason":RESTART_REASON}),
            )?;
        }
    }
    Ok(())
}

/// Appends a tool_result for every call that has none: the settled outcome
/// when the tool finished before the crash, otherwise an expiry. Returns the
/// ids of the expired calls.
fn close_open_tool_calls(store: &SqliteRunStore, run_id: &str) -> Result<Vec<String>, StoreError> {
    let entries: Vec<Value> = store
        .model_history(run_id)?
        .into_iter()
        .map(|entry| json!({"type":entry.kind,"data":entry.data}))
        .collect();
    let open = agent_runtime::turnlog::list_incomplete_tool_calls(&entries);
    if open.is_empty() {
        return Ok(Vec::new());
    }
    let mut receipts = store.open_operations(run_id)?;
    let mut expired = Vec::new();
    for call in open {
        let operation = receipts
            .iter()
            .position(|op| {
                op["call_id"] == call.call_id && (call.name.is_empty() || op["name"] == call.name)
            })
            .map(|i| receipts.remove(i));
        let outcome = operation
            .as_ref()
            .and_then(|op| op.get("receipt"))
            .filter(|v| !v.is_null());
        let (output, mut presentation) = match outcome {
            Some(outcome) => {
                let output = outcome["output"].as_str().unwrap_or_default().to_string();
                match outcome["error"].as_str().filter(|error| !error.is_empty()) {
                    Some(error) => (output, json!({"status":"error","error":error})),
                    None => (output, json!({"status":"completed"})),
                }
            }
            None => {
                expired.push(call.call_id.clone());
                (
                    RESTART_REASON.to_string(),
                    json!({"status":"error","error":RESTART_REASON}),
                )
            }
        };
        if call
            .input
            .as_object()
            .is_some_and(|input| !input.is_empty())
        {
            presentation["input"] = call.input;
        }
        let name = if call.name.is_empty() {
            "tool"
        } else {
            &call.name
        };
        let mut result =
            json!({"call_id":call.call_id,"name":name,"output":output,"presentation":presentation});
        for key in ["mediaRef", "outputRef"] {
            if let Some(value) = outcome.and_then(|r| r.get(key)) {
                result[key] = value.clone();
            }
        }
        store.append_visible_model(run_id, "tool_result", &result)?;
    }
    Ok(expired)
}

/// Records `delegate.completed` on the parent for every delegation whose
/// child run has ended (or vanished) without its completion being recorded.
pub(crate) fn settle_finished_delegations(
    store: &SqliteRunStore,
    parent_run_id: &str,
) -> Result<(), StoreError> {
    let events = store.journal(parent_run_id, 0)?;
    let completed: BTreeSet<&str> = events
        .iter()
        .filter(|event| event.kind == "delegate.completed")
        .filter_map(|event| event.payload["childTurnId"].as_str())
        .collect();
    for started in events
        .iter()
        .filter(|event| event.kind == "delegate.started")
    {
        let call_id = started.payload["callId"].as_str().unwrap_or_default();
        if call_id.is_empty()
            || started.payload["childTurnId"]
                .as_str()
                .is_some_and(|id| completed.contains(id))
        {
            continue;
        }
        let child_turn_id = started.payload["childTurnId"].as_str().unwrap_or_default();
        let child = match store.run_id_for_turn(child_turn_id)? {
            Some(child_id) => Some(store.get(&child_id)?),
            None => None,
        };
        let (status, summary) = match child.as_ref().map(|child| child.result.as_ref()) {
            Some(Some(result)) => (result.status.clone(), result.summary.clone()),
            Some(None) => continue,
            None => ("failed".to_string(), RESTART_REASON.to_string()),
        };
        store.append_ui_event(
            parent_run_id,
            "delegate.completed",
            &json!({
                "agentId":started.payload["agentId"],
                "status":status,
                "summary":summary,
                "childTurnId":child_turn_id,
                "callId":call_id,
            }),
        )?;
    }
    Ok(())
}

/// Run id of the parent that delegated to this subagent run, if it exists.
pub(crate) fn parent_run_id(
    store: &SqliteRunStore,
    record: &RunRecord,
) -> Result<Option<String>, StoreError> {
    if !record.request.parent_run_id.is_empty() {
        return Ok(Some(record.request.parent_run_id.clone()));
    }
    match record.request.turn_path.iter().rev().nth(1) {
        Some(frame) => store.run_id_for_turn(&frame.turn_id),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store_with(entries: &[(&str, Value)]) -> SqliteRunStore {
        let store = SqliteRunStore::in_memory().unwrap();
        store
            .create_run(&RunRecord {
                id: "run-1".into(),
                command_id: "cmd-1".into(),
                request: agent_core::SubmitRun {
                    command_id: "cmd-1".into(),
                    goal: "go".into(),
                    ..Default::default()
                },
                provider_snapshot: None,
                model_profile: Default::default(),
                status: "running".into(),
                result: None,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        for (kind, data) in entries {
            store.append_visible_model("run-1", kind, data).unwrap();
        }
        store
    }

    fn results(store: &SqliteRunStore) -> Vec<(String, String)> {
        store
            .model_history("run-1")
            .unwrap()
            .into_iter()
            .filter(|entry| entry.kind == "tool_result")
            .map(|entry| {
                (
                    entry.data["name"].as_str().unwrap_or_default().into(),
                    entry.data["output"].as_str().unwrap_or_default().into(),
                )
            })
            .collect()
    }

    #[test]
    fn audit_live_owner_cannot_be_replaced() {
        let store = store_with(&[]);
        store.claim_run("run-1", "A", u64::MAX / 2).unwrap();
        assert!(store.claim_run("run-1", "B", u64::MAX / 2).is_err());
    }

    #[test]
    fn audit_reused_id_keeps_second_settlement() {
        let store = store_with(&[
            ("user", json!({"content":"go"})),
            (
                "assistant",
                json!({"tool_calls":[{"id":"x","name":"read_file","arguments":{"path":"a"}}]}),
            ),
            (
                "tool_result",
                json!({"call_id":"x","name":"read_file","output":"denied"}),
            ),
            (
                "assistant",
                json!({"tool_calls":[{"id":"x","name":"read_file","arguments":{"path":"b"}}]}),
            ),
        ]);
        store
            .settle_tool_result("run-1", "x", "read_file", "second", "")
            .unwrap();
        repair_interrupted_run(&store, "run-1").unwrap();
        assert_eq!(results(&store)[1].1, "second");
    }

    #[test]
    fn repair_closes_only_the_unanswered_reuse_of_a_call_id_and_is_idempotent() {
        let store = store_with(&[
            ("user", json!({"content":"go"})),
            (
                "assistant",
                json!({"tool_calls":[{"id":"shared","name":"read_file","arguments":{"path":"a"}}]}),
            ),
            (
                "tool_result",
                json!({"call_id":"shared","name":"read_file","output":"first"}),
            ),
            (
                "assistant",
                json!({"tool_calls":[{"id":"shared","name":"read_file","arguments":{"path":"b"}}]}),
            ),
        ]);
        repair_interrupted_run(&store, "run-1").unwrap();
        repair_interrupted_run(&store, "run-1").unwrap();
        assert_eq!(
            results(&store),
            vec![
                ("read_file".into(), "first".into()),
                ("read_file".into(), RESTART_REASON.into()),
            ]
        );
        let closed = store.journal("run-1", 0).unwrap().pop().unwrap();
        assert_eq!(closed.payload["presentation"]["status"], "error");
        assert_eq!(closed.payload["presentation"]["input"]["path"], "b");
    }

    #[test]
    fn repair_closes_every_invocation_when_one_batch_reuses_an_id() {
        let store = store_with(&[
            ("user", json!({"content":"go"})),
            (
                "assistant",
                json!({"tool_calls":[
                    {"id":"shared","name":"read_file","arguments":{}},
                    {"id":"shared","name":"write","arguments":{}}
                ]}),
            ),
        ]);
        store
            .settle_tool_result("run-1", "shared", "read_file", "read-ok", "")
            .unwrap();
        repair_interrupted_run(&store, "run-1").unwrap();
        assert_eq!(
            results(&store),
            vec![
                ("read_file".into(), "read-ok".into()),
                ("write".into(), RESTART_REASON.into()),
            ]
        );
    }

    #[test]
    fn repair_rejects_open_approvals_and_expires_only_unanswered_questions() {
        let store = store_with(&[
            ("user", json!({"content":"go"})),
            (
                "assistant",
                json!({"tool_calls":[
                    {"id":"ask-1","name":"ask_user","arguments":{}},
                    {"id":"ask-2","name":"ask_user","arguments":{}}
                ]}),
            ),
        ]);
        for (kind, payload) in [
            ("permission.ask", json!({"approvalId":"approval-1"})),
            ("ask_user.pending", json!({"callId":"ask-1"})),
            ("ask_user.pending", json!({"callId":"ask-2"})),
        ] {
            store.append_ui_event("run-1", kind, &payload).unwrap();
        }
        store
            .settle_tool_result("run-1", "ask-2", "ask_user", "answered", "")
            .unwrap();
        repair_interrupted_run(&store, "run-1").unwrap();
        repair_interrupted_run(&store, "run-1").unwrap();
        let journal = store.journal("run-1", 0).unwrap();
        let of = |kind: &str| {
            journal
                .iter()
                .filter(|event| event.kind == kind)
                .map(|event| event.payload.clone())
                .collect::<Vec<_>>()
        };
        let decided = of("permission.decided");
        assert_eq!(decided.len(), 1);
        assert_eq!(decided[0]["approved"], false);
        let expired = of("ask_user.expired");
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0]["callId"], "ask-1");
        assert_eq!(store.waiting_for("run-1").unwrap(), None);
    }
}
