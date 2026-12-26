use super::*;
use serde_json::json;

/// Supplied by the executing delegate handler, never by a raw submit request.
pub struct Delegation<'a> {
    pub slot: usize,
    pub call_id: &'a str,
    pub worker_name: &'a str,
}

pub(super) fn bind(
    tx: &rusqlite::Transaction<'_>,
    child: &RunRecord,
    link: Delegation<'_>,
) -> Result<(), StoreError> {
    let r = &child.request;
    let id = &r.parent_run_id;
    check_fence(tx, id)?;
    let parent = run_by_column(tx, "id", id)?.ok_or_else(|| StoreError::NotFound(id.clone()))?;
    if !matches!(parent.status.as_str(), "running" | "pausing")
        || r.agent_mode != "subagent"
        || r.external_session_id != parent.request.external_session_id
    {
        return Err(StoreError::CommandConflict(id.clone()));
    }
    let matched = tx.execute(
        "INSERT INTO delegations(parent_id,generation,slot,child_id,worker_name)
        SELECT run_id,generation,slot,?4,?5 FROM tool_operations
        WHERE run_id=?1 AND generation=(SELECT generation FROM execution WHERE run_id=?1)
        AND slot=?2 AND call_id=?3 AND state='executing'",
        params![id, link.slot, link.call_id, child.id, link.worker_name],
    )?;
    if matched != 1 {
        return Err(StoreError::InvalidJournalEntry(
            "missing executing delegation".into(),
        ));
    }
    insert_journal_tx(
        tx,
        &parent,
        NewJournalEntry::timeline(
            "delegate.started",
            json!({
                "agentId":r.agent_id,"goal":r.goal,"childTurnId":r.external_turn_id,
                "callId":link.call_id,"slot":link.slot
            }),
        ),
    )?;
    Ok(())
}

impl SqliteRunStore {
    pub fn is_linked_child(&self, id: &str) -> Result<bool, StoreError> {
        Ok(self.conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM delegations WHERE child_id=?1)",
            [id],
            |r| r.get(0),
        )?)
    }

    /// Reconcile only the current generation. Never use a provider call id
    /// as a global identifier, even among siblings in one tool batch.
    pub fn recover_child_receipts(&self, parent: &str) -> Result<(), StoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        check_fence(&tx, parent)?;
        let rows = {
            let mut stmt=tx.prepare("SELECT d.slot,o.call_id,o.name,d.worker_name,r.id FROM delegations d
                JOIN runs r ON r.id=d.child_id JOIN tool_operations o
                  ON o.run_id=d.parent_id AND o.generation=d.generation AND o.slot=d.slot
                JOIN execution e ON e.run_id=d.parent_id AND e.generation=d.generation
                WHERE d.parent_id=?1 AND o.state='executing' AND r.result_json IS NOT NULL
                AND NOT EXISTS(SELECT 1 FROM event_journal j WHERE j.run_id=r.id AND j.type='tool.uncertain')
                ORDER BY d.slot")?;
            let rows = stmt.query_map([parent], |r| {
                Ok((
                    r.get::<_, usize>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                ))
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        if rows.is_empty() {
            return Ok(());
        }
        let run =
            run_by_column(&tx, "id", parent)?.ok_or_else(|| StoreError::NotFound(parent.into()))?;
        for (slot, call, name, worker, id) in rows {
            let child =
                run_by_column(&tx, "id", &id)?.ok_or_else(|| StoreError::NotFound(id.clone()))?;
            let Some(result) = child.result else { continue };
            let (output, error) = if result.status == "completed" {
                let report = json!({"status":"done","summary":result.summary,"confidence":result.confidence,
                    "stepsUsed":result.steps_used,"traceId":run.request.external_turn_id,
                    "workerId":child.request.agent_id,"workerName":worker,"maxPromptTokens":result.max_prompt_tokens});
                (
                    format!("<session_result>{report}</session_result>"),
                    String::new(),
                )
            } else {
                (result.summary.clone(), result.status)
            };
            insert_journal_tx(
                &tx,
                &run,
                NewJournalEntry {
                    kind: "tool.settled".into(),
                    model: false,
                    timeline: false,
                    payload: json!({"slot":slot,"call_id":call,"name":name,"output":output,"error":error,"childRunId":id}),
                },
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}
