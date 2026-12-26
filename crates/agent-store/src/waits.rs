use super::*;
use serde_json::json;

impl SqliteRunStore {
    /// Gate registration precedes any external operation in a batch. A wake
    /// restarts preparation with the same generation and frozen arguments.
    pub fn gate(
        &self,
        run_id: &str,
        slot: usize,
        kind: &str,
        mut payload: Value,
        deadline: Option<u64>,
    ) -> Result<Option<Value>, StoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        check_fence(&tx, run_id)?;
        let run =
            run_by_column(&tx, "id", run_id)?.ok_or_else(|| StoreError::NotFound(run_id.into()))?;
        if !matches!(run.status.as_str(), "running" | "pausing") {
            return Err(StoreError::LeaseLost(run_id.into()));
        }
        let generation: u64 = tx.query_row(
            "SELECT generation FROM execution WHERE run_id=?1",
            [run_id],
            |r| r.get(0),
        )?;
        let binding = payload.to_string();
        let previous=tx.query_row(
            "SELECT binding,decision FROM waits WHERE run_id=?1 AND generation=?2 AND slot=?3 AND kind=?4",
            params![run_id,generation,slot,kind],
            |row|Ok((row.get::<_,String>(0)?,row.get::<_,Option<String>>(1)?))
        ).optional()?;
        if let Some((original, decision)) = previous {
            if original != binding {
                return Err(StoreError::InvalidJournalEntry(
                    "gate parameters changed".into(),
                ));
            }
            return decision
                .map(|s| serde_json::from_str(&s))
                .transpose()
                .map_err(Into::into);
        }
        let id = format!("{kind}-{run_id}-{generation}-{slot}");
        payload
            .as_object_mut()
            .ok_or_else(|| StoreError::InvalidJournalEntry("invalid gate".into()))?
            .remove("arguments");
        let event = if kind == "approval" {
            payload["approvalId"] = json!(id);
            "permission.ask"
        } else {
            payload["askId"] = json!(id);
            for (event, status) in [("tool.pending", "pending"), ("tool.running", "running")] {
                insert_journal_tx(
                    &tx,
                    &run,
                    NewJournalEntry::timeline(
                        event,
                        json!({"callId":payload["callId"],"description":payload["description"],"status":status,"name":"ask_user"}),
                    ),
                )?;
            }
            "ask_user.pending"
        };
        tx.execute("INSERT INTO waits(id,run_id,generation,slot,kind,binding,payload,created_at,deadline) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",params![id,run_id,generation,slot,kind,binding,payload.to_string(),now_millis(),deadline])?;
        insert_journal_tx(&tx, &run, NewJournalEntry::timeline(event, payload))?;
        tx.execute("UPDATE runs SET status=CASE WHEN status='pausing' THEN 'paused' ELSE 'waiting' END,lease_until=NULL WHERE id=?1",[run_id])?;
        tx.execute(
            "UPDATE execution SET phase='waiting',checkpoint=?2 WHERE run_id=?1",
            params![run_id, json!({"waitId":id}).to_string()],
        )?;
        if run.status == "pausing" {
            insert_journal_tx(
                &tx,
                &run,
                NewJournalEntry::timeline(
                    "turn.paused",
                    json!({"turnId":run.request.external_turn_id,"status":"paused"}),
                ),
            )?;
        }
        tx.commit()?;
        Ok(None)
    }
    pub fn waits(&self, kind: &str, id: Option<&str>) -> Result<Vec<Value>, StoreError> {
        let conn = self.conn();
        let mut stmt=conn.prepare("SELECT w.id,w.run_id,w.payload,w.created_at,w.decision,w.decided_at,json_extract(r.request_json,'$.external_session_id'),json_extract(r.request_json,'$.external_turn_id') FROM waits w JOIN runs r ON r.id=w.run_id WHERE w.kind=?1 AND ((?2 IS NULL AND w.decision IS NULL) OR w.id=?2) ORDER BY w.created_at")?;
        let rows=stmt.query_map(params![kind,id],|r|Ok(json!({"id":r.get::<_,String>(0)?,"runId":r.get::<_,String>(1)?,"payload":parse_json_column::<Value>(2,&r.get::<_,String>(2)?)?,"created":r.get::<_,u64>(3)?,"decision":r.get::<_,Option<String>>(4)?.map(|s|parse_json_column::<Value>(4,&s)).transpose()?,"decided":r.get::<_,Option<u64>>(5)?,"sessionId":r.get::<_,String>(6)?,"turnId":r.get::<_,String>(7)?})))?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }
    pub fn signal(
        &self,
        id: &str,
        kind: &str,
        mut decision: Value,
    ) -> Result<Option<String>, StoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some((run_id, payload, deadline, previous)) = tx
            .query_row(
                "SELECT run_id,payload,deadline,decision FROM waits WHERE id=?1 AND kind=?2",
                params![id, kind],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        parse_json_column::<Value>(1, &r.get::<_, String>(1)?)?,
                        r.get::<_, Option<u64>>(2)?,
                        r.get::<_, Option<String>>(3)?,
                    ))
                },
            )
            .optional()?
        else {
            return Ok(None);
        };
        if let Some(previous) = previous {
            if serde_json::from_str::<Value>(&previous)? == decision {
                return Ok(Some(run_id));
            }
            return Err(StoreError::CommandConflict(id.into()));
        }
        let run = run_by_column(&tx, "id", &run_id)?
            .ok_or_else(|| StoreError::NotFound(run_id.clone()))?;
        if !matches!(run.status.as_str(), "waiting" | "paused") {
            return Err(StoreError::CommandConflict(id.into()));
        }
        let now = now_millis();
        if deadline.is_some_and(|at| at <= now) {
            decision = json!({"approved":false,"scope":"once","reason":"timeout"});
        }
        if kind == "approval" {
            let scope = decision["scope"].as_str().unwrap_or_default();
            if !decision["approved"].is_boolean()
                || !payload["scopeOptions"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|v| v == scope))
            {
                return Err(StoreError::InvalidJournalEntry(
                    "invalid approval scope".into(),
                ));
            }
        } else if !decision["answer"].is_string() {
            return Err(StoreError::InvalidJournalEntry("answer required".into()));
        }
        tx.execute(
            "UPDATE waits SET decision=?2,decided_at=?3 WHERE id=?1 AND decision IS NULL",
            params![id, decision.to_string(), now],
        )?;
        let event = if kind == "approval" {
            decision["approvalId"] = json!(id);
            "permission.decided"
        } else {
            decision["askId"] = json!(id);
            decision["callId"] = payload["callId"].clone();
            "ask_user.answered"
        };
        insert_journal_tx(&tx, &run, NewJournalEntry::timeline(event, decision))?;
        tx.execute(
            "UPDATE runs SET status='accepted',lease_until=NULL WHERE id=?1 AND status='waiting'",
            [&run_id],
        )?;
        tx.execute(
            "UPDATE execution SET phase='wake' WHERE run_id=?1",
            [&run_id],
        )?;
        tx.commit()?;
        Ok(Some(run_id))
    }
    pub fn expire_due(&self) -> Result<(), StoreError> {
        let due = {
            let conn = self.conn();
            let mut stmt =
                conn.prepare("SELECT id,kind FROM waits WHERE decision IS NULL AND deadline<=?1")?;
            let rows = stmt.query_map([now_millis()], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        for (id, kind) in due {
            match self.signal(
                &id,
                &kind,
                json!({"approved":false,"scope":"once","reason":"timeout"}),
            ) {
                Ok(_) | Err(StoreError::CommandConflict(_)) => (),
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}
