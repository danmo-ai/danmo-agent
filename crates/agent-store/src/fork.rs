//! A branch is a materialized, immutable prefix. It owns references to the
//! shared objects, so deleting either session cannot invalidate the other.
use super::*;
use serde_json::json;

impl SqliteRunStore {
    pub fn fork_session(
        &self,
        source: &str,
        anchor: &str,
        command: &str,
        cursor: Option<u64>,
        mut new_id: impl FnMut(&str) -> String,
    ) -> Result<String, StoreError> {
        if command.trim().is_empty() || command.len() > 256 {
            return Err(StoreError::InvalidJournalEntry(
                "invalid fork command".into(),
            ));
        }
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let prior=tx.query_row("SELECT source_session,source_run,target_session FROM session_forks WHERE command_id=?1",
            [command],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?))).optional()?;
        if let Some((session, run, target)) = prior {
            let prior_cursor = tx
                .query_row(
                    "SELECT cursor FROM fork_points WHERE command_id=?1",
                    [command],
                    |r| r.get::<_, u64>(0),
                )
                .optional()?;
            if source != session || run != anchor || prior_cursor != cursor {
                return Err(StoreError::CommandConflict(command.into()));
            }
            return Ok(target);
        }
        session_lifecycle::check_session_admission(&tx, source, true)?;
        // Journal order is independent of timestamp resolution and client-supplied turn IDs.
        let roots = {
            let mut stmt = tx.prepare(
                "SELECT r.id FROM runs r
                JOIN event_journal e ON e.run_id=r.id AND e.run_seq=1
                WHERE e.session_id=?1 AND json_extract(r.request_json,'$.agent_mode')!='subagent'
                AND e.id<=(SELECT id FROM event_journal WHERE run_id=?2 AND run_seq=1)
                ORDER BY e.id",
            )?;
            let rows = stmt.query_map(params![source, anchor], |r| r.get::<_, String>(0))?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        if roots.last().map(String::as_str) != Some(anchor) {
            return Err(StoreError::NotFound(anchor.into()));
        }
        let target = new_id("session");
        tx.execute(
            "INSERT INTO session_forks VALUES(?1,?2,?3,?4)",
            params![command, source, anchor, target],
        )?;
        if let Some(point) = cursor {
            validate_cut(&tx, anchor, point)?;
            tx.execute(
                "INSERT INTO fork_points VALUES(?1,?2)",
                params![command, point],
            )?;
        }
        for source_id in roots {
            let cut = cursor.filter(|_| source_id == anchor);
            let old = run_by_column(&tx, "id", &source_id)?
                .ok_or_else(|| StoreError::NotFound(source_id.clone()))?;
            // Do not copy the end-of-turn report or usage from beyond a cut.
            let mut result = if cut.is_some() {
                RunResult {
                    run_id: String::new(),
                    status: "completed".into(),
                    summary: String::new(),
                    steps_used: 0,
                    max_prompt_tokens: 0,
                    confidence: 0.0,
                }
            } else {
                old.result
                    .ok_or_else(|| StoreError::CommandConflict(source_id.clone()))?
            };
            let id = new_id("run");
            let turn = new_id("turn");
            let now = now_millis();
            let req = agent_core::SubmitRun {
                command_id: id.clone(),
                external_turn_id: turn.clone(),
                external_session_id: target.clone(),
                agent_id: old.request.agent_id,
                project_id: old.request.project_id,
                goal: old.request.goal,
                model: old.request.model,
                plan_mode: old.request.plan_mode,
                attachments: old.request.attachments,
                ..Default::default()
            };
            result.run_id = id.clone();
            let run = RunRecord {
                id: id.clone(),
                command_id: id.clone(),
                request: req,
                status: result.status.clone(),
                result: Some(result.clone()),
                model_profile: old.model_profile,
                provider_snapshot: None,
                created_at: now,
                updated_at: now,
            };
            tx.execute("INSERT INTO runs(id,command_id,request_json,status,result_json,created_at,updated_at,model_profile_json)
                VALUES(?1,?1,?2,?3,?4,?5,?5,?6)",
                params![id,serde_json::to_string(&run.request)?,run.status,serde_json::to_string(&result)?,now,serde_json::to_string(&run.model_profile)?])?;
            insert_journal_tx(
                &tx,
                &run,
                NewJournalEntry::timeline(
                    "turn.started",
                    json!({
                        "turnId":turn,"agentId":run.request.agent_id,"goal":run.request.goal,"sourceRunId":source_id
                    }),
                ),
            )?;
            // Only model facts cross the boundary. Never reissue intents, grants,
            // waits, queued inputs, environment snapshots or later checkpoints.
            tx.execute("INSERT INTO event_journal(session_id,run_id,run_seq,model_ordinal,type,schema_version,flags,payload_json,created_at,payload_id)
                SELECT ?1,?2,1+row_number() OVER (ORDER BY run_seq),model_ordinal,type,schema_version,flags,'{}',created_at,payload_id
                FROM event_journal WHERE run_id=?3 AND flags & ?4 != 0 AND (?5 IS NULL OR id<=?5) ORDER BY run_seq",
                params![target,id,source_id,JOURNAL_MODEL,cut])?;
            tx.execute(
                "INSERT INTO journal_outbox(journal_id,run_id,event_seq)
                SELECT id,run_id,run_seq FROM event_journal
                WHERE run_id=?1 AND model_ordinal IS NOT NULL AND flags & ?2 != 0",
                params![id, JOURNAL_TIMELINE],
            )?;
            tx.execute(
                "INSERT INTO object_refs SELECT ?1,digest FROM object_refs WHERE run_id=?2
                AND (?3 IS NULL OR digest IN (
                    SELECT json_extract(payload_json,'$.outputRef') FROM journal_contents WHERE run_id=?1 AND type='tool_result'
                    UNION SELECT json_extract(payload_json,'$.mediaRef') FROM journal_contents WHERE run_id=?1 AND type='tool_result'
                ))",
                params![id, source_id,cut],
            )?;
            let kind = if run.status == "completed" {
                "turn.ended"
            } else {
                "turn.failed"
            };
            insert_journal_tx(
                &tx,
                &run,
                NewJournalEntry::timeline(
                    kind,
                    json!({"turnId":turn,"status":run.status,"summary":result.summary}),
                ),
            )?;
            tx.execute("INSERT INTO projection_queue VALUES(?1)", [id])?;
        }
        tx.commit()?;
        Ok(target)
    }
}

// A tool batch is indivisible, including when the provider reuses call IDs.
fn validate_cut(tx: &Connection, run: &str, point: u64) -> Result<(), StoreError> {
    let invalid = || {
        StoreError::InvalidJournalEntry(
            "cursor must end a complete visible message block in this turn".into(),
        )
    };
    if point == 0 || point > i64::MAX as u64 {
        return Err(invalid());
    }
    let mut stmt = tx.prepare(
        "SELECT id,type,payload_json,flags FROM journal_contents
        WHERE run_id=?1 AND flags & ?2 != 0 AND id<=?3 ORDER BY run_seq",
    )?;
    let mut rows = stmt.query(params![run, JOURNAL_MODEL, point])?;
    let mut pending = std::collections::VecDeque::new();
    while let Some(row) = rows.next()? {
        let data: Value = serde_json::from_str(&row.get::<_, String>(2)?)?;
        match row.get::<_, String>(1)?.as_str() {
            "user" if pending.is_empty() => (),
            "assistant" if pending.is_empty() => {
                for call in data["tool_calls"].as_array().into_iter().flatten() {
                    pending.push_back(call["id"].as_str().ok_or_else(invalid)?.to_owned());
                }
            }
            "tool_result" => {
                let expected = pending.pop_front().ok_or_else(invalid)?;
                if data["call_id"] != expected {
                    return Err(invalid());
                }
            }
            _ => return Err(invalid()),
        }
        if row.get::<_, u64>(0)? == point
            && pending.is_empty()
            && row.get::<_, u32>(3)? & JOURNAL_TIMELINE != 0
        {
            return Ok(());
        }
    }
    Err(invalid())
}
