use super::*;
use serde_json::json;

tokio::task_local! { static FENCE: (String, String, u32); }

pub async fn fenced<F: std::future::Future>(
    run_id: String,
    lease: RunLease,
    future: F,
) -> F::Output {
    FENCE
        .scope((run_id, lease.owner_id, lease.attempt), future)
        .await
}

pub(super) fn check_fence(conn: &Connection, id: &str) -> Result<(), StoreError> {
    FENCE
        .try_with(|(run, owner, attempt)| {
            if id != run {
                return Ok(());
            }
            let live: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM runs WHERE id=?1 AND owner_id=?2
             AND attempt=?3 AND lease_until>?4 AND result_json IS NULL)",
                params![id, owner, attempt, now_millis()],
                |row| row.get(0),
            )?;
            if !live {
                return Err(StoreError::LeaseLost(id.into()));
            }
            Ok(())
        })
        .unwrap_or(Ok(()))
}

pub(super) fn advance(
    tx: &Connection,
    run: &RunRecord,
    entry: &NewJournalEntry,
    seq: u64,
) -> Result<(), StoreError> {
    let p = &entry.payload;
    if entry.kind == "model.request" {
        tx.execute(
            "UPDATE execution SET checkpoint=?2,revision=?3 WHERE run_id=?1",
            params![run.id, p.to_string(), seq],
        )?;
        return Ok(());
    }
    let phase = match entry.kind.as_str() {
        "user" | "step.ended" => "prepare",
        "step.started" => "request",
        "assistant" if p["tool_calls"].as_array().is_some_and(|v| !v.is_empty()) => "tools",
        "assistant" => "answer",
        "permission.ask" => "approval",
        "tool.intent" | "tool.settled" | "tool_result" => "tools",
        "turn.ended" | "turn.failed" => "terminal",
        "turn.paused" => "paused",
        _ => return Ok(()),
    };
    let step = usize::from(phase == "request");
    let generation = if entry.kind == "assistant" { seq } else { 0 };
    tx.execute(
        "INSERT INTO execution(run_id,phase,revision,step,generation) VALUES(?1,?2,?3,?4,?5)
         ON CONFLICT(run_id) DO UPDATE SET
             phase=excluded.phase, revision=excluded.revision,
             step=step+excluded.step, generation=max(generation,excluded.generation),
             checkpoint=CASE WHEN excluded.phase IN ('request','tools','terminal') THEN '{}' ELSE checkpoint END",
        params![run.id,phase,seq,step,generation],
    )?;
    if generation != 0 {
        for (i, c) in p["tool_calls"].as_array().into_iter().flatten().enumerate() {
            tx.execute(
                "INSERT INTO tool_operations VALUES(?1,?2,?3,?4,?5,?6,'prepared',NULL)",
                params![
                    run.id,
                    seq,
                    i,
                    c["id"].as_str().unwrap_or_default(),
                    c["name"]
                        .as_str()
                        .or_else(|| c["function"]["name"].as_str())
                        .unwrap_or_default(),
                    c["arguments"].to_string()
                ],
            )?;
        }
    }
    if matches!(
        entry.kind.as_str(),
        "tool.intent" | "tool.settled" | "tool_result"
    ) {
        let state = match entry.kind.as_str() {
            "tool.intent" => "executing",
            "tool.settled" => "settled",
            _ => "committed",
        };
        let receipt = (state == "settled").then(|| p.to_string());
        // A synthetic cancellation result closes the model transcript only.
        // Without a receipt the external effect remains unknown.
        let changed = tx.execute(
            "UPDATE tool_operations SET state=CASE WHEN state='executing' AND ?3='committed' THEN state ELSE ?3 END,receipt=COALESCE(?4,receipt)
             WHERE run_id=?1 AND generation=(SELECT generation FROM execution WHERE run_id=?1)
               AND slot=COALESCE(?5,(
                   SELECT min(slot) FROM tool_operations WHERE run_id=?1
                     AND generation=(SELECT generation FROM execution WHERE run_id=?1)
                     AND call_id=?2 AND state!='committed' AND (?3='committed' OR state!='settled')
               ))
               AND call_id=?2 AND state!='committed'
               AND (?3='committed' OR (?3='executing' AND state='prepared')
                    OR (?3='settled' AND state IN ('prepared','executing')))",
            params![
                run.id,
                p["call_id"].as_str().unwrap_or_default(),
                state,
                receipt,
                p["slot"].as_u64()
            ],
        )?;
        if p["slot"].is_u64() && changed != 1 {
            return Err(StoreError::InvalidJournalEntry(
                "invalid tool operation".into(),
            ));
        }
    }
    Ok(())
}

impl SqliteRunStore {
    pub fn execution(&self, id: &str) -> Result<Value, StoreError> {
        Ok(self.conn().query_row("SELECT phase,revision,step,generation,checkpoint FROM execution WHERE run_id=?1",[id],|r|Ok(json!({"phase":r.get::<_,String>(0)?,"revision":r.get::<_,u64>(1)?,"step":r.get::<_,u64>(2)?,"generation":r.get::<_,u64>(3)?,"checkpoint":parse_json_column::<Value>(4,&r.get::<_,String>(4)?)?}))).optional()?.unwrap_or(Value::Null))
    }
    pub fn open_operations(&self, id: &str) -> Result<Vec<Value>, StoreError> {
        let conn = self.conn();
        let mut stmt=conn.prepare("SELECT slot,call_id,name,arguments,state,receipt FROM tool_operations WHERE run_id=?1 AND state!='committed' ORDER BY generation,slot")?;
        let rows=stmt.query_map([id],|r|Ok(json!({"slot":r.get::<_,u64>(0)?,"call_id":r.get::<_,String>(1)?,"name":r.get::<_,String>(2)?,"arguments":parse_json_column::<Value>(3,&r.get::<_,String>(3)?)?,"state":r.get::<_,String>(4)?,"receipt":r.get::<_,Option<String>>(5)?.map(|s|parse_json_column::<Value>(5,&s)).transpose()?})))?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }
}

impl SqliteRunStore {
    pub fn control(&self, id: &str, from: &[&str], next: &str) -> Result<bool, StoreError> {
        if !matches!(
            next,
            "running" | "paused" | "waiting" | "pausing" | "cancelling"
        ) {
            return Err(StoreError::InvalidJournalEntry("invalid control".into()));
        }
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let run = run_by_column(&tx, "id", id)?.ok_or_else(|| StoreError::NotFound(id.into()))?;
        if run.result.is_some() || !from.contains(&run.status.as_str()) {
            return Ok(false);
        }
        // Decide whether a paused run still needs a signal in the same
        // transaction as the status change. Otherwise a racing signal is lost.
        let next = if run.status == "paused"
            && next == "running"
            && tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM waits WHERE run_id=?1 AND decision IS NULL)",
                [id],
                |r| r.get::<_, bool>(0),
            )? {
            "waiting"
        } else {
            next
        };
        if next == "paused" {
            check_fence(&tx, id)?;
        }
        tx.execute("UPDATE runs SET status=?2,updated_at=?3, lease_until=CASE WHEN ?2='paused' THEN NULL ELSE lease_until END WHERE id=?1",params![id,next,now_millis()])?;
        insert_journal_tx(
            &tx,
            &run,
            NewJournalEntry::timeline(
                &format!("turn.{next}"),
                json!({"turnId":run.request.external_turn_id,"status":next}),
            ),
        )?;
        tx.commit()?;
        Ok(true)
    }

    pub fn renew_claim(&self, id: &str, lease: &RunLease, until: u64) -> Result<bool, StoreError> {
        Ok(self.conn().execute("UPDATE runs SET lease_until=?4 WHERE id=?1 AND owner_id=?2 AND attempt=?3 AND result_json IS NULL AND lease_until>?5",params![id,lease.owner_id,lease.attempt,until,now_millis()])?==1)
    }
}

impl SqliteRunStore {
    pub fn requires_verification(&self, session: &str) -> Result<bool, StoreError> {
        Ok(self.conn().query_row("SELECT EXISTS(SELECT 1 FROM event_journal
             WHERE type='tool.uncertain' AND run_id=(
                 SELECT id FROM runs WHERE json_extract(request_json,'$.external_session_id')=?1
                 AND json_extract(request_json,'$.agent_mode')!='subagent' ORDER BY created_at DESC,id DESC LIMIT 1
             ))",[session],|row|row.get(0))?)
    }

    pub fn unprojected(&self) -> Result<Vec<RunRecord>, StoreError> {
        let conn = self.conn();
        let mut stmt=conn.prepare("SELECT id,command_id,request_json,status,result_json,created_at,updated_at,provider_snapshot_json,model_profile_json FROM runs JOIN projection_queue ON run_id=id ORDER BY created_at,id")?;
        let rows = stmt.query_map([], run_from_row)?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }
    pub fn projected_ids(&self) -> Result<Vec<String>, StoreError> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT run_id FROM projected_runs")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }
    pub fn ack_projection(&self, run: &str) -> Result<(), StoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute("INSERT OR IGNORE INTO projected_runs SELECT run_id FROM projection_queue WHERE run_id=?1",[run])?;
        tx.execute("DELETE FROM projection_queue WHERE run_id=?1", [run])?;
        tx.commit()?;
        Ok(())
    }
}

// Re-enter the gate only for an intact batch. A partially committed batch
// must instead consume its receipts in slot order.
impl SqliteRunStore {
    pub fn has_prepared_batch(&self, id: &str) -> Result<bool, StoreError> {
        Ok(self.conn().query_row(
            "SELECT EXISTS(
            SELECT 1 FROM execution e JOIN tool_operations o
            ON e.run_id=o.run_id AND e.generation=o.generation
            WHERE e.run_id=?1 AND (e.step>0 OR e.phase='wake')
            GROUP BY e.run_id HAVING min(o.state='prepared')=1
        )",
            [id],
            |row| row.get(0),
        )?)
    }
}
