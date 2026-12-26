use super::*;
use agent_core::SubmitRun;
use serde_json::json;

fn record() -> RunRecord {
    RunRecord {
        id: "r".into(),
        command_id: "cmd".into(),
        request: SubmitRun {
            command_id: "cmd".into(),
            external_session_id: "s".into(),
            external_turn_id: "turn-1".into(),
            goal: "hello".into(),
            ..Default::default()
        },
        status: "running".into(),
        result: None,
        provider_snapshot: Some(json!({"credential":"not-for-export"})),
        model_profile: Default::default(),
        created_at: 1,
        updated_at: 1,
    }
}

#[tokio::test]
async fn stale_writer_cannot_publish_even_after_same_worker_reclaims() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runtime.db");
    let a = SqliteRunStore::open(&path).unwrap();
    let b = SqliteRunStore::open(path).unwrap();
    a.create_run(&record()).unwrap();
    let old = a.claim_run("r", "worker", 1).unwrap();
    let new = b.claim_run("r", "worker", now_millis() + 30000).unwrap();
    assert!(!a.renew_claim("r", &old, now_millis() + 60000).unwrap());
    fenced("r".into(), old, async {
        assert!(matches!(
            a.append_model("r", "assistant", &json!({"content":"stale"})),
            Err(StoreError::LeaseLost(_))
        ));
    })
    .await;
    fenced("r".into(), new, async {
        b.append_model("r", "assistant", &json!({"content":"current"}))
            .unwrap();
    })
    .await;
    assert_eq!(a.model_history("r").unwrap().len(), 1);
}

#[test]
fn approval_survives_reopen_and_has_one_winner() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runtime.db");
    let binding =
        json!({"arguments":{"path":"a"},"scopeOptions":["once"],"tool":"write","callId":"x"});
    {
        let store = SqliteRunStore::open(&path).unwrap();
        store.create_run(&record()).unwrap();
        store
            .append_model(
                "r",
                "assistant",
                &json!({"tool_calls":[{"id":"x","name":"write","arguments":{"path":"a"}}]}),
            )
            .unwrap();
        assert!(store
            .gate("r", 0, "approval", binding.clone(), None)
            .unwrap()
            .is_none());
        assert!(store.running().unwrap().is_empty());
    }
    let store = SqliteRunStore::open(path).unwrap();
    let pending = store.waits("approval", None).unwrap();
    let id = pending[0]["id"].as_str().unwrap();
    assert!(store
        .signal(id, "approval", json!({"approved":true,"scope":"session"}))
        .is_err());
    let decision = json!({"approved":true,"scope":"once"});
    store.signal(id, "approval", decision.clone()).unwrap();
    store.signal(id, "approval", decision.clone()).unwrap();
    assert!(store
        .signal(id, "approval", json!({"approved":false,"scope":"once"}))
        .is_err());
    assert_eq!(
        store
            .journal("r", 0)
            .unwrap()
            .iter()
            .filter(|e| e.kind == "permission.decided")
            .count(),
        1
    );
    store.mark_running("r").unwrap();
    assert_eq!(
        store.gate("r", 0, "approval", binding, None).unwrap(),
        Some(decision)
    );
    assert!(store
        .gate("r", 0, "approval", json!({"arguments":{"path":"b"}}), None)
        .is_err());
}

#[test]
fn inbox_and_journal_rollback_as_one() {
    let store = SqliteRunStore::in_memory().unwrap();
    store.create_run(&record()).unwrap();
    for id in ["a", "b"] {
        store
            .create_pending(&ProductPendingMessage {
                id: id.into(),
                content: id.into(),
                session_id: "s".into(),
                status: "steering".into(),
                ..Default::default()
            })
            .unwrap();
    }
    store.conn().execute_batch("CREATE TRIGGER fail_second BEFORE INSERT ON event_journal WHEN NEW.run_seq=2 BEGIN SELECT RAISE(ABORT,'disk failure'); END;").unwrap();
    assert!(store.consume_steers("r").is_err());
    assert_eq!(store.list_pending("s").unwrap().len(), 2);
    assert!(store.journal("r", 0).unwrap().is_empty());
    store
        .conn()
        .execute_batch("DROP TRIGGER fail_second")
        .unwrap();
    assert_eq!(store.consume_steers("r").unwrap().len(), 2);
    assert!(store.consume_steers("r").unwrap().is_empty());
    assert_eq!(store.model_history("r").unwrap().len(), 2);
}

#[test]
fn same_provider_id_reversed_settlement_keeps_ordinal() {
    let store = SqliteRunStore::in_memory().unwrap();
    store.create_run(&record()).unwrap();
    store
        .append_model(
            "r",
            "assistant",
            &json!({"tool_calls":[{"id":"x","name":"read"},{"id":"x","name":"read"}]}),
        )
        .unwrap();
    for slot in [1, 0] {
        store
            .append_journal(
                "r",
                "tool.settled",
                json!({"slot":slot,"call_id":"x","output":slot}),
                false,
                false,
            )
            .unwrap();
    }
    let ops = store.open_operations("r").unwrap();
    assert_eq!(ops[0]["receipt"]["output"], 0);
    assert_eq!(ops[1]["receipt"]["output"], 1);
}

#[test]
fn object_integrity_access_and_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runtime.db");
    let store = SqliteRunStore::open(&path).unwrap();
    store
        .accept_run(
            &record(),
            vec![NewJournalEntry::model(
                "user",
                json!({"content":"test"}),
                true,
            )],
        )
        .unwrap();
    let id = store.put_object("r", b"hello").unwrap();
    assert_eq!(id, store.put_object("r", b"hello").unwrap());
    drop(store);
    let store = SqliteRunStore::open(path).unwrap();
    assert_eq!(store.read_object("r", &id).unwrap(), b"hello");
    assert!(store.read_object("other", &id).is_err());
    let snapshot = String::from_utf8(store.export_session("s").unwrap()).unwrap();
    assert!(!snapshot.contains("not-for-export"));
    assert_eq!(snapshot.lines().count(), 3);
    std::fs::write(dir.path().join("objects").join(&id[..2]).join(&id), b"bad").unwrap();
    assert!(store.read_object("r", &id).is_err());
    assert!(store.export_session("s").is_err());
}

#[test]
fn admission_and_lease_are_atomic_across_processes() {
    const KEY: &str = "DANMO_TEST_LEASE_DB";
    if let Some(path) = std::env::var_os(KEY) {
        let store = SqliteRunStore::open(path).unwrap();
        assert!(store.recoverable(now_millis()).unwrap().is_empty());
        assert!(matches!(
            store.claim_run("r", "rival", now_millis() + 60000),
            Err(StoreError::LeaseLost(_))
        ));
        assert_eq!(store.unprojected().unwrap().len(), 1);
        assert!(store.list_pending("s").unwrap().is_empty());
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runtime.db");
    let store = SqliteRunStore::open(&path).unwrap();
    store
        .create_pending(&ProductPendingMessage {
            id: "p".into(),
            session_id: "s".into(),
            status: "queued".into(),
            content: "hello".into(),
            ..Default::default()
        })
        .unwrap();
    store
        .admit(
            &record(),
            vec![],
            Some(("first", now_millis() + 60000)),
            true,
            Some("p"),
        )
        .unwrap();
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "durable_tests::admission_and_lease_are_atomic_across_processes",
        ])
        .env(KEY, path)
        .output()
        .unwrap();
    assert!(result.status.success(), "{:?}", result);
    assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
}

#[test]
fn paused_signal_and_resume_preserve_batch_and_crash_budget() {
    let store = SqliteRunStore::in_memory().unwrap();
    store
        .admit(
            &record(),
            vec![],
            Some(("worker", now_millis() + 60000)),
            false,
            None,
        )
        .unwrap();
    store
        .append_ui_event("r", "step.started", &json!({}))
        .unwrap();
    store
        .append_model(
            "r",
            "assistant",
            &json!({"tool_calls":[{"id":"x","name":"ask_user","arguments":{}}]}),
        )
        .unwrap();
    let payload = json!({"callId":"x"});
    store.gate("r", 0, "input", payload.clone(), None).unwrap();
    store.control("r", &["waiting"], "paused").unwrap();
    store.control("r", &["paused"], "running").unwrap();
    assert_eq!(store.get("r").unwrap().status, "waiting");
    store.control("r", &["waiting"], "paused").unwrap();
    let waits = store.waits("input", None).unwrap();
    store
        .signal(
            waits[0]["id"].as_str().unwrap(),
            "input",
            json!({"answer":"yes"}),
        )
        .unwrap();
    assert!(store.recoverable(now_millis()).unwrap().is_empty());
    store.control("r", &["paused"], "running").unwrap();
    store.claim_run("r", "next", now_millis() + 60000).unwrap();
    assert_eq!(store.interrupted_attempts("r").unwrap(), 0);
    assert!(store.has_prepared_batch("r").unwrap());
    assert_eq!(
        store.gate("r", 0, "input", payload, None).unwrap().unwrap()["answer"],
        "yes"
    );
}

#[test]
fn session_lifecycle_blocks_admission_and_preserves_unfinished_run_history() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.db");
    let store = SqliteRunStore::open(&path).unwrap();
    let other = SqliteRunStore::open(&path).unwrap();
    store.create_run(&record()).unwrap();
    store
        .append_visible_model("r", "user", &json!({"content":"goal"}))
        .unwrap();
    assert!(matches!(
        other.begin_session_deletion("s"),
        Err(StoreError::SessionUnavailable(_))
    ));
    assert!(matches!(
        other.delete_session("s"),
        Err(StoreError::SessionUnavailable(_))
    ));
    assert_eq!(store.model_history("r").unwrap().len(), 1);
    other.set_session_archived("s", Some("date")).unwrap();
    let mut late = record();
    late.id = "late".into();
    late.command_id = "late-command".into();
    assert!(matches!(
        store.admit(&late, vec![], None, false, None),
        Err(StoreError::SessionUnavailable(_))
    ));
    assert!(matches!(
        store.create_pending(&ProductPendingMessage {
            id: "queue".into(),
            session_id: "s".into(),
            ..Default::default()
        }),
        Err(StoreError::SessionUnavailable(_))
    ));
    store.finish(&terminal_result("completed")).unwrap();
    assert_eq!(
        other.session_lifecycle("s").unwrap().archived_at.as_deref(),
        Some("date")
    );
    other.set_session_archived("s", None).unwrap();
    other.begin_session_deletion("s").unwrap();
    assert!(matches!(
        store.admit(&late, vec![], None, false, None),
        Err(StoreError::SessionUnavailable(_))
    ));
    other.purge_deleting_session("s").unwrap();
    other.complete_session_deletion("s").unwrap();
    assert!(matches!(
        store.admit(&late, vec![], None, false, None),
        Err(StoreError::SessionUnavailable(_))
    ));
    assert!(matches!(
        store.set_session_archived("s", None),
        Err(StoreError::SessionUnavailable(_))
    ));
}

#[test]
fn object_is_collected_only_after_the_last_session_is_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteRunStore::open(dir.path().join("runtime.db")).unwrap();
    store.create_run(&record()).unwrap();
    let mut other = record();
    other.id = "r2".into();
    other.command_id = "cmd2".into();
    other.request.external_session_id = "s2".into();
    store.create_run(&other).unwrap();
    let id = store.put_object("r", b"shared").unwrap();
    store.put_object("r2", b"shared").unwrap();
    store.finish(&terminal_result("completed")).unwrap();
    store
        .finish(&agent_core::RunResult {
            run_id: "r2".into(),
            ..terminal_result("completed")
        })
        .unwrap();
    store.delete_session("s").unwrap();
    assert_eq!(store.read_object("r2", &id).unwrap(), b"shared");
    store.delete_session("s2").unwrap();
    assert!(!dir.path().join("objects").join(&id[..2]).join(&id).exists());
}

#[tokio::test]
async fn crashed_compaction_is_reclaimed_and_stale_checkpoint_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("runtime.db");
    let store = SqliteRunStore::open(&file).unwrap();
    store.admit(&record(), vec![], None, true, None).unwrap();
    store
        .finish(&RunResult {
            run_id: "r".into(),
            status: "completed".into(),
            summary: "ok".into(),
            confidence: 1.0,
            steps_used: 1,
            max_prompt_tokens: 10,
        })
        .unwrap();
    let old = store.claim_compaction("s").unwrap().unwrap();
    drop(store);
    let store = SqliteRunStore::open(file).unwrap();
    assert!(store.claim_compaction("s").unwrap().is_none());
    store
        .conn()
        .execute("UPDATE compaction_jobs SET available_at=0", [])
        .unwrap();
    assert_eq!(store.due_compactions().unwrap(), ["s"]);
    let new = store.claim_compaction("s").unwrap().unwrap();
    let cp = agent_core::AgentCheckpoint {
        session_id: "s".into(),
        summary: "summary".into(),
        ..Default::default()
    };
    let publish = || async {
        store
            .finalize_checkpoint("r", &cp, None, json!({}))
            .unwrap()
    };
    assert!(!old.scope(publish()).await);
    assert!(store.checkpoint("s").unwrap().is_none());
    assert!(new.scope(publish()).await);
    assert_eq!(store.checkpoint("s").unwrap(), Some(cp));
    assert_eq!(
        store
            .conn()
            .query_row("SELECT count(*) FROM compaction_jobs", [], |r| r
                .get::<_, u32>(0))
            .unwrap(),
        0
    );
}

#[test]
fn message_fork_isolates_objects_and_rejects_partial_batches() {
    let store = SqliteRunStore::in_memory().unwrap();
    store.create_run(&record()).unwrap();
    let append = |kind, data| {
        store
            .append_journal("r", kind, data, true, true)
            .unwrap()
            .id
    };
    let user = append("user", json!({"content":"hello"}));
    let calls = append(
        "assistant",
        json!({"tool_calls":[{"id":"x","name":"read"},{"id":"x","name":"read"}]}),
    );
    let before = store.put_object("r", b"before").unwrap();
    let first = append(
        "tool_result",
        json!({"slot":0,"name":"read","call_id":"x","outputRef":before}),
    );
    let last = append(
        "tool_result",
        json!({"slot":1,"name":"read","call_id":"x","output":"done"}),
    );
    let fork = |key: &str, point| {
        store.fork_session("s", "r", key, Some(point), |prefix| {
            format!("{prefix}-{key}")
        })
    };
    for cursor in [calls, first, 0, last + 100] {
        assert!(fork("invalid", cursor).is_err());
    }
    assert!(store.unprojected().unwrap().is_empty());
    let early = fork("early", user).unwrap();
    assert_eq!(store.model_history("run-early").unwrap().len(), 1);
    assert!(store.read_object("run-early", &before).is_err());
    assert_eq!(fork("early", user).unwrap(), early);
    assert!(fork("early", last).is_err());
    let later = store.put_object("r", b"later").unwrap();
    append("assistant", json!({"content":"future answer"}));
    store
        .finish(&RunResult {
            run_id: "r".into(),
            status: "completed".into(),
            summary: "future summary".into(),
            steps_used: 3,
            max_prompt_tokens: 300,
            confidence: 1.0,
        })
        .unwrap();
    let branch = fork("full", last).unwrap();
    let export = String::from_utf8(store.export_session(&branch).unwrap()).unwrap();
    assert!(!export.contains("future") && !export.contains(&later));
    assert!(export.contains(&before));
    assert!(store
        .get("run-full")
        .unwrap()
        .result
        .unwrap()
        .summary
        .is_empty());
    store.delete_session("s").unwrap();
    assert_eq!(store.read_object("run-full", &before).unwrap(), b"before");
    assert!(store.read_object("run-full", &later).is_err());
}

#[test]
fn chained_branches_share_one_message_body_until_last_delete() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.db");
    let store = SqliteRunStore::open(&path).unwrap();
    store.create_run(&record()).unwrap();
    let body = json!({"content":"payload".repeat(16000)});
    let cursor = store
        .append_journal("r", "user", body.clone(), true, true)
        .unwrap()
        .id;
    store
        .fork_session("s", "r", "one", Some(cursor), |p| format!("{p}-1"))
        .unwrap();
    store
        .fork_session("session-1", "run-1", "two", None, |p| format!("{p}-2"))
        .unwrap();
    let count = |s: &SqliteRunStore| {
        s.conn()
            .query_row("SELECT count(*) FROM model_payloads", [], |r| {
                r.get::<_, usize>(0)
            })
            .unwrap()
    };
    assert_eq!(count(&store), 1);
    store.finish(&terminal_result("completed")).unwrap();
    store.delete_session("s").unwrap();
    store.delete_session("session-1").unwrap();
    drop(store);
    let store = SqliteRunStore::open(path).unwrap();
    assert_eq!(store.model_history("run-2").unwrap()[0].data, body);
    assert_eq!(count(&store), 1);
    store.delete_session("session-2").unwrap();
    assert_eq!(count(&store), 0);
}

fn terminal_result(status: &str) -> RunResult {
    RunResult {
        run_id: "r".into(),
        status: status.into(),
        summary: "done".into(),
        confidence: 1.0,
        steps_used: 1,
        max_prompt_tokens: 10,
    }
}

#[test]
fn full_database_rolls_back_receipt_and_retains_uncertainty() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.db");
    let store = SqliteRunStore::open(&path).unwrap();
    store.create_run(&record()).unwrap();
    store
        .append_model(
            "r",
            "assistant",
            &json!({"tool_calls":[{"id":"x","name":"write","arguments":{}}]}),
        )
        .unwrap();
    store
        .append_journal(
            "r",
            "tool.intent",
            json!({"slot":0,"call_id":"x"}),
            false,
            false,
        )
        .unwrap();
    {
        let db = store.conn();
        let pages: i64 = db.query_row("PRAGMA page_count", [], |r| r.get(0)).unwrap();
        db.pragma_update(None, "max_page_count", pages).unwrap();
    }
    let err = store
        .append_journal(
            "r",
            "tool.settled",
            json!({"slot":0,"call_id":"x","output":"x".repeat(1<<20)}),
            false,
            false,
        )
        .unwrap_err();
    assert!(
        matches!(err,StoreError::Sqlite(ref e) if e.sqlite_error_code()==Some(rusqlite::ErrorCode::DiskFull)),
        "{err}"
    );
    drop(store);
    let store = SqliteRunStore::open(path).unwrap();
    assert_eq!(store.open_operations("r").unwrap()[0]["state"], "executing");
    store
        .append_model(
            "r",
            "tool_result",
            &json!({"slot":0,"call_id":"x","error":"cancelled"}),
        )
        .unwrap();
    store.finish(&terminal_result("failed")).unwrap();
    assert!(store.requires_verification("s").unwrap());
}

#[test]
fn cancellation_racing_completion_has_one_terminal_event() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.db");
    let a = SqliteRunStore::open(&path).unwrap();
    let b = SqliteRunStore::open(path).unwrap();
    a.create_run(&record()).unwrap();
    let gate = std::sync::Barrier::new(2);
    let accepted = std::thread::scope(|scope| {
        let writer = scope.spawn(|| {
            gate.wait();
            b.control("r", &["running"], "cancelling").unwrap()
        });
        gate.wait();
        a.finish(&terminal_result("completed")).unwrap();
        writer.join().unwrap()
    });
    a.finish(&terminal_result("failed")).unwrap();
    assert_eq!(
        a.get("r").unwrap().status,
        if accepted { "cancelled" } else { "completed" }
    );
    let count: i64 = a
        .conn()
        .query_row(
            "SELECT count(*) FROM event_journal WHERE type IN ('turn.ended','turn.failed')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
}

// Exit without running destructors on either side of SQLite's commit boundary.
#[test]
fn process_exit_at_transaction_boundaries() {
    const DB: &str = "DANMO_TEST_CRASH_MATRIX_DB";
    if let Some(path) = std::env::var_os(DB) {
        let store = SqliteRunStore::open(path).unwrap();
        if std::env::var("CRASH_SIDE").unwrap() == "before" {
            store
                .conn()
                .commit_hook(Some(|| -> bool { std::process::exit(81) }));
        }
        let call = json!({"slot":0,"call_id":"x","name":"write","output":"ok"});
        match std::env::var("CRASH_STEP").unwrap().as_str() {
            "steer" => assert_eq!(store.consume_steers("r").unwrap().len(), 2),
            "checkpoint" => assert!(store
                .finalize_checkpoint(
                    "r",
                    &agent_core::AgentCheckpoint {
                        session_id: "s".into(),
                        retain_from_turn_id: "turn-1".into(),
                        summary: "summary".into(),
                        ..Default::default()
                    },
                    None,
                    json!({})
                )
                .unwrap()),
            "fork" => {
                store
                    .fork_session("s", "r", "branch", None, |p| format!("{p}-copy"))
                    .unwrap();
            }
            "delete" => {
                store.delete_session("s").unwrap();
            }
            "assistant" => {
                store
                    .append_model(
                        "r",
                        "assistant",
                        &json!({"tool_calls":[{"id":"x","name":"write","arguments":{}}]}),
                    )
                    .unwrap();
            }
            "approval" => {
                store
                    .gate(
                        "r",
                        0,
                        "approval",
                        json!({"arguments":{},"scopeOptions":["once"],"tool":"write","callId":"x"}),
                        None,
                    )
                    .unwrap();
            }
            "decision" => {
                let pending = store.waits("approval", None).unwrap();
                store
                    .signal(
                        pending[0]["id"].as_str().unwrap(),
                        "approval",
                        json!({"approved":true,"scope":"once"}),
                    )
                    .unwrap();
            }
            "resume" => assert!(store.mark_running("r").unwrap()),
            kind @ ("tool.intent" | "tool.settled") => {
                store.append_journal("r", kind, call, false, false).unwrap();
            }
            "tool_result" => {
                store.append_model("r", "tool_result", &call).unwrap();
            }
            "finish" => store.finish(&terminal_result("completed")).unwrap(),
            _ => unreachable!(),
        }
        std::process::exit(82);
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.db");
    SqliteRunStore::open(&path)
        .unwrap()
        .create_run(&record())
        .unwrap();
    {
        let store = SqliteRunStore::open(&path).unwrap();
        for id in ["a", "b"] {
            store
                .create_pending(&ProductPendingMessage {
                    id: id.into(),
                    session_id: "s".into(),
                    status: "steering".into(),
                    content: id.into(),
                    ..Default::default()
                })
                .unwrap();
        }
    }
    let mut previous = ("running", "", 0, 0);
    for (step, status, state, messages, waits) in [
        ("steer", "running", "", 2, 0),
        ("assistant", "running", "prepared", 3, 0),
        ("approval", "waiting", "prepared", 3, 1),
        ("decision", "accepted", "prepared", 3, 0),
        ("resume", "running", "prepared", 3, 0),
        ("tool.intent", "running", "executing", 3, 0),
        ("tool.settled", "running", "settled", 3, 0),
        ("tool_result", "running", "", 4, 0),
        ("finish", "completed", "", 4, 0),
        ("checkpoint", "completed", "", 4, 0),
        ("fork", "completed", "", 4, 0),
        ("delete", "deleted", "", 0, 0),
    ] {
        let next = (status, state, messages, waits);
        for (side, code, expected) in [("before", 81, previous), ("after", 82, next)] {
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "durable_tests::process_exit_at_transaction_boundaries",
                    "--nocapture",
                ])
                .env(DB, &path)
                .env("CRASH_SIDE", side)
                .env("CRASH_STEP", step)
                .output()
                .unwrap();
            assert_eq!(
                child.status.code(),
                Some(code),
                "{step} {side} {}",
                String::from_utf8_lossy(&child.stderr)
            );
            let store = SqliteRunStore::open(&path).unwrap();
            let after = side == "after";
            let deleted = step == "delete" && after;
            let branched = step == "delete" || (step == "fork" && after);
            assert_eq!(
                store.session_runs("session-copy").unwrap().len(),
                usize::from(branched)
            );
            if branched {
                assert_eq!(store.model_history("run-copy").unwrap().len(), 4);
            }
            let compacted =
                (step == "checkpoint" && after || step == "fork" || step == "delete") && !deleted;
            assert_eq!(store.checkpoint("s").unwrap().is_some(), compacted);
            assert_eq!(
                store.journal_by_kind("context.compacted").unwrap().len(),
                usize::from(compacted)
            );
            assert_eq!(
                store.list_pending("s").unwrap().len(),
                if step == "steer" && !after { 2 } else { 0 }
            );
            if deleted {
                assert!(store.session_runs("s").unwrap().is_empty());
                continue;
            }
            let run = store.get("r").unwrap();
            let ops = store.open_operations("r").unwrap();
            let op = ops
                .first()
                .and_then(|o| o["state"].as_str())
                .unwrap_or_default();
            assert_eq!(
                (
                    run.status.as_str(),
                    op,
                    store.model_history("r").unwrap().len(),
                    store.waits("approval", None).unwrap().len()
                ),
                expected,
                "{step} {side}"
            );
            let terminal = expected.0 == "completed";
            assert_eq!(run.result.is_some(), terminal);
            assert_eq!(
                store.journal_by_kind("turn.ended").unwrap().len(),
                usize::from(terminal) + usize::from(branched)
            );
        }
        previous = next;
    }
}

#[test]
fn checkpoint_order_uses_first_event_not_turn_name() {
    let store = SqliteRunStore::in_memory().unwrap();
    for id in ["turn-2", "turn-10"] {
        let mut r = record();
        r.id = id.into();
        r.command_id = id.into();
        r.request.command_id = id.into();
        r.request.external_turn_id = id.into();
        store.create_run(&r).unwrap();
        store
            .append_visible_model(id, "user", &json!({"content":id}))
            .unwrap();
    }
    assert_eq!(store.session_runs("s").unwrap()[0].id, "turn-2");
    let cp = |id: &str| agent_core::AgentCheckpoint {
        session_id: "s".into(),
        retain_from_turn_id: id.into(),
        ..Default::default()
    };
    let publish = |new, old| {
        store
            .finalize_checkpoint("turn-10", new, old, json!({}))
            .unwrap()
    };
    let first = cp("turn-2");
    let second = cp("turn-10");
    let invalid = agent_core::AgentCheckpoint {
        retain_from_ordinal: 99,
        ..first.clone()
    };
    assert!(!publish(&invalid, None));
    assert!(publish(&first, None));
    assert!(publish(&second, Some(&first)));
    assert!(!publish(&first, Some(&second)));
    assert!(!publish(&cp("missing"), Some(&second)));
}

#[test]
#[ignore = "local disk benchmark, run with --ignored --nocapture"]
fn long_history_benchmark() {
    use std::time::Instant;
    for n in [100, 1000] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.db");
        let store = SqliteRunStore::open(&path).unwrap();
        store.create_run(&record()).unwrap();
        let body = json!({"content":"x".repeat(4096)});
        let start = Instant::now();
        let mut cursor = 0;
        for i in 0..n {
            cursor = store
                .append_journal(
                    "r",
                    if i % 2 == 0 { "user" } else { "assistant" },
                    body.clone(),
                    true,
                    true,
                )
                .unwrap()
                .id;
        }
        let write = start.elapsed();
        drop(store);
        let start = Instant::now();
        let store = SqliteRunStore::open(&path).unwrap();
        assert_eq!(store.model_history("r").unwrap().len(), n);
        let read = start.elapsed();
        let start = Instant::now();
        let tail = store.model_history_from("r", n as u64 - 9).unwrap();
        let suffix = start.elapsed();
        assert_eq!(tail.len(), 10);
        assert_eq!(tail.last().unwrap().ordinal, n as u64);
        let start = Instant::now();
        store
            .fork_session("s", "r", "bench", Some(cursor), |p| format!("{p}-copy"))
            .unwrap();
        let fork = start.elapsed();
        assert_eq!(store.model_history("run-copy").unwrap().len(), n);
        let bodies: usize = store
            .conn()
            .query_row("SELECT count(*) FROM model_payloads", [], |r| r.get(0))
            .unwrap();
        assert_eq!(bodies, n);
        eprintln!("n={n} write={write:?} reopen_read={read:?} last_ten={suffix:?} fork={fork:?} bodies={bodies}");
    }
}

#[test]
fn replay_and_compaction_bound_opaque_roots_and_skip_children() {
    let store = SqliteRunStore::in_memory().unwrap();
    for id in ["old", "child", "keep", "active"] {
        let mut r = record();
        r.id = id.into();
        r.command_id = id.into();
        r.request.command_id = id.into();
        r.request.external_turn_id = id.into();
        if id == "child" {
            r.request.agent_mode = "subagent".into();
        }
        store.create_run(&r).unwrap();
        store
            .append_visible_model(id, "user", &json!({"content":id}))
            .unwrap();
        if id != "active" {
            let mut result = terminal_result("completed");
            result.run_id = id.into();
            store.finish(&result).unwrap();
        }
    }
    assert_eq!(
        store.replay_run_ids("s", "", "keep").unwrap(),
        ["old", "keep"]
    );
    assert_eq!(
        store.replay_run_ids("s", "keep", "active").unwrap(),
        ["keep", "active"]
    );
    let cp = |turn: &str| agent_core::AgentCheckpoint {
        session_id: "s".into(),
        retain_from_turn_id: turn.into(),
        turn_id: "keep".into(),
        turn_count: 2,
        ..Default::default()
    };
    for cursor in ["active", "child", "unknown"] {
        assert!(store.replay_run_ids("s", cursor, "keep").is_err());
        assert!(store.compaction_window("s", Some(&cp(cursor))).is_err());
    }
    let (count, runs) = store.compaction_window("s", Some(&cp("keep"))).unwrap();
    assert_eq!(count, 2);
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].id, "keep");
    assert!(!store.has_suspended_root("s").unwrap());
    assert!(store.control("active", &["running"], "paused").unwrap());
    assert!(store.has_suspended_root("s").unwrap());
    let mut result = terminal_result("completed");
    result.run_id = "active".into();
    store.finish(&result).unwrap();
    for cursor in ["old", "keep"] {
        let (count, runs) = store.compaction_window("s", Some(&cp(cursor))).unwrap();
        assert_eq!(count, 3);
        assert_eq!(runs.last().unwrap().id, "active");
    }
}
