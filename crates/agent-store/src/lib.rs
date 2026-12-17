use std::{
    collections::BTreeMap,
    path::Path,
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

use agent_core::{AgentEvent, AgentTurnLogEntry, RunRecord, RunResult};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("run not found: {0}")]
    NotFound(String),
    #[error("command id was already used for a different run: {0}")]
    CommandConflict(String),
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

pub struct SqliteRunStore {
    conn: Mutex<Connection>,
}
impl SqliteRunStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| rusqlite::Error::InvalidPath(error.to_string().into()))?;
        }
        Self::new(Connection::open(path)?)
    }
    pub fn in_memory() -> Result<Self, StoreError> {
        Self::new(Connection::open_in_memory()?)
    }
    fn new(conn: Connection) -> Result<Self, StoreError> {
        conn.execute_batch(
            r#"
            PRAGMA journal_mode = WAL;
            PRAGMA foreign_keys = ON;
            CREATE TABLE IF NOT EXISTS schema_migrations (
                version INTEGER PRIMARY KEY,
                applied_at INTEGER NOT NULL
            );
            INSERT OR IGNORE INTO schema_migrations(version, applied_at) VALUES (1, 0);
            CREATE TABLE IF NOT EXISTS runs (
                id TEXT PRIMARY KEY,
                command_id TEXT NOT NULL UNIQUE,
                request_json TEXT NOT NULL,
                status TEXT NOT NULL,
                result_json TEXT,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                provider_snapshot_json TEXT
            );
            CREATE TABLE IF NOT EXISTS agent_events (
                run_id TEXT NOT NULL,
                seq INTEGER NOT NULL,
                type TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                PRIMARY KEY(run_id, seq),
                FOREIGN KEY(run_id) REFERENCES runs(id)
            );
            CREATE TABLE IF NOT EXISTS compaction_checkpoints (
                session_id TEXT PRIMARY KEY,
                run_id TEXT NOT NULL DEFAULT '',
                data_json TEXT NOT NULL,
                updated_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS outbox (
                run_id TEXT NOT NULL,
                event_seq INTEGER NOT NULL,
                published_at INTEGER,
                PRIMARY KEY(run_id, event_seq),
                FOREIGN KEY(run_id, event_seq) REFERENCES agent_events(run_id, seq)
            );
            CREATE TABLE IF NOT EXISTS turn_log (
                run_id TEXT NOT NULL,
                ordinal INTEGER NOT NULL,
                type TEXT NOT NULL,
                data_json TEXT NOT NULL,
                PRIMARY KEY(run_id, ordinal),
                FOREIGN KEY(run_id) REFERENCES runs(id)
            );
            "#,
        )?;
        let has_provider_snapshot = {
            let mut statement = conn.prepare("PRAGMA table_info(runs)")?;
            let columns = statement.query_map([], |row| row.get::<_, String>(1))?;
            let mut found = false;
            for column in columns {
                if column? == "provider_snapshot_json" {
                    found = true;
                }
            }
            found
        };
        if !has_provider_snapshot {
            conn.execute(
                "ALTER TABLE runs ADD COLUMN provider_snapshot_json TEXT",
                [],
            )?;
        }
        conn.execute(
            "INSERT OR IGNORE INTO schema_migrations(version, applied_at) VALUES (2, ?1)",
            [now_millis()],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO schema_migrations(version, applied_at) VALUES (3, ?1)",
            [now_millis()],
        )?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn create_run(&self, run: &RunRecord) -> Result<RunRecord, StoreError> {
        let request_json = serde_json::to_string(&run.request)?;
        let mut conn = self.conn.lock().expect("run store lock");
        let tx = conn.transaction()?;
        let existing = run_by_column(&tx, "command_id", &run.command_id)?;
        if let Some(existing) = existing {
            if serde_json::to_string(&existing.request)? != request_json {
                return Err(StoreError::CommandConflict(run.command_id.clone()));
            }
            return Ok(existing);
        }
        tx.execute(
            "INSERT INTO runs(id, command_id, request_json, status, result_json, created_at, updated_at, provider_snapshot_json) VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?6, ?7)",
            params![run.id, run.command_id, request_json, run.status, run.created_at, run.updated_at, run.provider_snapshot.as_ref().map(serde_json::to_string).transpose()?],
        )?;
        tx.commit()?;
        Ok(run.clone())
    }
    pub fn get(&self, run_id: &str) -> Result<RunRecord, StoreError> {
        let conn = self.conn.lock().expect("run store lock");
        run_by_column(&conn, "id", run_id)?.ok_or_else(|| StoreError::NotFound(run_id.into()))
    }
    pub fn get_by_command(&self, command_id: &str) -> Result<Option<RunRecord>, StoreError> {
        let conn = self.conn.lock().expect("run store lock");
        run_by_column(&conn, "command_id", command_id)
    }
    pub fn mark_running(&self, run_id: &str) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("run store lock");
        conn.execute(
            "UPDATE runs SET status = 'running', updated_at = ?2 WHERE id = ?1 AND result_json IS NULL",
            params![run_id, now_millis()],
        )?;
        Ok(())
    }
    pub fn finish(&self, result: &RunResult) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("run store lock");
        let changed = conn.execute(
            "UPDATE runs SET status = ?2, result_json = ?3, updated_at = ?4 WHERE id = ?1 AND result_json IS NULL",
            params![result.run_id, result.status, serde_json::to_string(result)?, now_millis()],
        )?;
        if changed == 0 {
            let exists = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM runs WHERE id = ?1)",
                [&result.run_id],
                |row| row.get::<_, bool>(0),
            )?;
            if !exists {
                return Err(StoreError::NotFound(result.run_id.clone()));
            }
        }
        Ok(())
    }
    pub fn running(&self) -> Result<Vec<RunRecord>, StoreError> {
        self.list_runs().map(|runs| {
            runs.into_iter()
                .filter(|run| matches!(run.status.as_str(), "accepted" | "running"))
                .collect()
        })
    }
    pub fn list_runs(&self) -> Result<Vec<RunRecord>, StoreError> {
        let conn = self.conn.lock().expect("run store lock");
        let mut statement = conn.prepare(
            "SELECT id, command_id, request_json, status, result_json, created_at, updated_at, provider_snapshot_json FROM runs ORDER BY id",
        )?;
        let rows = statement.query_map([], run_from_row)?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }
    pub fn session_runs(&self, session_id: &str) -> Result<Vec<RunRecord>, StoreError> {
        let mut runs: Vec<RunRecord> = self
            .list_runs()?
            .into_iter()
            .filter(|run| {
                run.request.external_session_id == session_id
                    && run.request.agent_mode != "subagent"
            })
            .collect();
        runs.sort_by(|left, right| {
            left.request
                .external_turn_id
                .cmp(&right.request.external_turn_id)
                .then(left.created_at.cmp(&right.created_at))
                .then(left.id.cmp(&right.id))
        });
        Ok(runs)
    }
    pub fn runs_in_session(&self, session_id: &str) -> Result<Vec<RunRecord>, StoreError> {
        let mut runs: Vec<RunRecord> = self
            .list_runs()?
            .into_iter()
            .filter(|run| run.request.external_session_id == session_id)
            .collect();
        runs.sort_by(|left, right| {
            left.request
                .external_turn_id
                .cmp(&right.request.external_turn_id)
                .then(left.created_at.cmp(&right.created_at))
                .then(left.id.cmp(&right.id))
        });
        Ok(runs)
    }
    pub fn reopen_run(&self, run_id: &str) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("run store lock");
        let changed = conn.execute(
            "UPDATE runs SET status = 'running', result_json = NULL, updated_at = ?2 WHERE id = ?1 AND status IN ('cancelled', 'failed')",
            params![run_id, now_millis()],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(run_id.into()));
        }
        Ok(())
    }
    pub fn set_status(&self, run_id: &str, status: &str) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("run store lock");
        conn.execute(
            "UPDATE runs SET status = ?2, updated_at = ?3 WHERE id = ?1 AND result_json IS NULL",
            params![run_id, status, now_millis()],
        )?;
        Ok(())
    }

    pub fn append_event(
        &self,
        run_id: &str,
        kind: &str,
        payload: &Value,
    ) -> Result<AgentEvent, StoreError> {
        let mut conn = self.conn.lock().expect("run store lock");
        let tx = conn.transaction()?;
        let seq: u64 = tx.query_row(
            "SELECT COALESCE(MAX(seq), 0) + 1 FROM agent_events WHERE run_id = ?1",
            [run_id],
            |row| row.get(0),
        )?;
        let event = AgentEvent {
            run_id: run_id.into(),
            seq,
            kind: kind.into(),
            payload: payload.clone(),
            created_at: now_millis(),
        };
        tx.execute(
            "INSERT INTO agent_events(run_id, seq, type, payload_json, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![event.run_id, event.seq, event.kind, serde_json::to_string(&event.payload)?, event.created_at],
        )?;
        tx.execute(
            "INSERT INTO outbox(run_id, event_seq) VALUES (?1, ?2)",
            params![run_id, seq],
        )?;
        tx.commit()?;
        Ok(event)
    }
    pub fn events(&self, run_id: &str, after: u64) -> Result<Vec<AgentEvent>, StoreError> {
        let conn = self.conn.lock().expect("run store lock");
        let mut statement = conn.prepare(
            "SELECT run_id, seq, type, payload_json, created_at FROM agent_events WHERE run_id = ?1 AND seq > ?2 ORDER BY seq",
        )?;
        let rows = statement.query_map(params![run_id, after], |row| {
            let payload: String = row.get(3)?;
            Ok(AgentEvent {
                run_id: row.get(0)?,
                seq: row.get(1)?,
                kind: row.get(2)?,
                payload: serde_json::from_str(&payload).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        3,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })?,
                created_at: row.get(4)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }
    pub fn append_turn_log(
        &self,
        run_id: &str,
        kind: &str,
        data: &Value,
    ) -> Result<AgentTurnLogEntry, StoreError> {
        let mut conn = self.conn.lock().expect("run store lock");
        let tx = conn.transaction()?;
        let ordinal: u64 = tx.query_row(
            "SELECT COALESCE(MAX(ordinal), 0) + 1 FROM turn_log WHERE run_id = ?1",
            [run_id],
            |row| row.get(0),
        )?;
        let entry = AgentTurnLogEntry {
            run_id: run_id.into(),
            ordinal,
            kind: kind.into(),
            data: data.clone(),
        };
        tx.execute(
            "INSERT INTO turn_log(run_id, ordinal, type, data_json) VALUES (?1, ?2, ?3, ?4)",
            params![
                entry.run_id,
                entry.ordinal,
                entry.kind,
                serde_json::to_string(&entry.data)?
            ],
        )?;
        tx.commit()?;
        Ok(entry)
    }
    pub fn turn_log(&self, run_id: &str) -> Result<Vec<AgentTurnLogEntry>, StoreError> {
        let conn = self.conn.lock().expect("run store lock");
        let mut statement = conn.prepare(
            "SELECT run_id, ordinal, type, data_json FROM turn_log WHERE run_id = ?1 ORDER BY ordinal",
        )?;
        let rows = statement.query_map([run_id], |row| {
            let data: String = row.get(3)?;
            Ok(AgentTurnLogEntry {
                run_id: row.get(0)?,
                ordinal: row.get(1)?,
                kind: row.get(2)?,
                data: serde_json::from_str(&data).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        3,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }
    pub fn save_checkpoint(
        &self,
        run_id: &str,
        checkpoint: &agent_core::AgentCheckpoint,
    ) -> Result<(), StoreError> {
        self.conn.lock().expect("run store lock").execute(
            "INSERT INTO compaction_checkpoints(session_id, run_id, data_json, updated_at) VALUES (?1, ?2, ?3, ?4) ON CONFLICT(session_id) DO UPDATE SET run_id = excluded.run_id, data_json = excluded.data_json, updated_at = excluded.updated_at",
            params![checkpoint.session_id, run_id, serde_json::to_string(checkpoint)?, now_millis()],
        )?;
        Ok(())
    }
    pub fn checkpoint(
        &self,
        session_id: &str,
    ) -> Result<Option<agent_core::AgentCheckpoint>, StoreError> {
        let conn = self.conn.lock().expect("run store lock");
        Ok(conn
            .query_row(
                "SELECT data_json FROM compaction_checkpoints WHERE session_id = ?1",
                [session_id],
                |row| {
                    let data: String = row.get(0)?;
                    serde_json::from_str(&data).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            0,
                            rusqlite::types::Type::Text,
                            Box::new(error),
                        )
                    })
                },
            )
            .optional()?)
    }
    pub fn delete_checkpoint(&self, session_id: &str) -> Result<(), StoreError> {
        self.conn.lock().expect("run store lock").execute(
            "DELETE FROM compaction_checkpoints WHERE session_id = ?1",
            [session_id],
        )?;
        Ok(())
    }
    pub fn acknowledge_outbox(&self, run_id: &str, event_seq: u64) -> Result<bool, StoreError> {
        let conn = self.conn.lock().expect("run store lock");
        let changed = conn.execute(
            "UPDATE outbox SET published_at = ?3 WHERE run_id = ?1 AND event_seq = ?2 AND published_at IS NULL",
            params![run_id, event_seq, now_millis()],
        )?;
        if changed > 0 {
            return Ok(true);
        }
        let exists = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM outbox WHERE run_id = ?1 AND event_seq = ?2)",
            params![run_id, event_seq],
            |row| row.get(0),
        )?;
        if exists {
            Ok(false)
        } else {
            Err(StoreError::NotFound(format!("outbox {run_id}/{event_seq}")))
        }
    }
    pub fn outbox_events(&self, limit: usize) -> Result<Vec<AgentEvent>, StoreError> {
        let conn = self.conn.lock().expect("run store lock");
        let mut statement = conn.prepare(
            "SELECT e.run_id, e.seq, e.type, e.payload_json, e.created_at FROM outbox o JOIN agent_events e ON e.run_id = o.run_id AND e.seq = o.event_seq WHERE o.published_at IS NULL ORDER BY e.run_id, e.seq LIMIT ?1",
        )?;
        let rows = statement.query_map([limit], |row| {
            let payload: String = row.get(3)?;
            Ok(AgentEvent {
                run_id: row.get(0)?,
                seq: row.get(1)?,
                kind: row.get(2)?,
                payload: serde_json::from_str(&payload).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        3,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })?,
                created_at: row.get(4)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }
    pub fn pending_outbox(&self) -> Result<Vec<(String, u64)>, StoreError> {
        let conn = self.conn.lock().expect("run store lock");
        let mut statement = conn.prepare(
            "SELECT run_id, event_seq FROM outbox WHERE published_at IS NULL ORDER BY run_id, event_seq",
        )?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }
    fn resolve_recovery_turn_id(&self, turn_id: &str) -> Option<String> {
        if let Ok(run) = self.get(turn_id) {
            return Some(run.id);
        }
        self.list_runs()
            .ok()?
            .into_iter()
            .find(|run| run.request.external_turn_id == turn_id)
            .map(|run| run.id)
    }
}
impl agent_runtime::recovery::RecoveryStore for SqliteRunStore {
    fn turns_by_status(&self, status: &str) -> Vec<agent_runtime::recovery::TurnRecord> {
        self.list_runs()
            .unwrap_or_else(|error| {
                eprintln!("list runs for recovery: {error}");
                vec![]
            })
            .into_iter()
            .map(|run| {
                let recovery_status = if run.status == "accepted" {
                    "running".into()
                } else {
                    run.status.clone()
                };
                agent_runtime::recovery::TurnRecord {
                    id: run.id,
                    session_id: run.request.external_session_id,
                    agent_id: run.request.agent_id,
                    goal: run.request.goal,
                    status: recovery_status,
                    nested: run.request.agent_mode == "subagent",
                }
            })
            .filter(|turn| status.is_empty() || turn.status == status)
            .collect()
    }
    fn update_turn_status(&self, id: &str, status: &str) {
        if let Err(error) = self.set_status(id, status) {
            eprintln!("update recovered run status: {error}");
        }
    }
    fn pending_approvals(&self) -> Vec<agent_runtime::recovery::ApprovalRecord> {
        vec![]
    }
    fn update_approval_status(&self, _id: &str, _status: &str) {}
    fn turn_log_goal(&self, turn_id: &str) -> Option<String> {
        let entries = self.turn_log(turn_id).ok()?;
        for entry in entries {
            if entry.kind != "user" {
                continue;
            }
            let content = entry.data["content"].as_str().unwrap_or_default();
            if !content.is_empty() {
                return Some(content.to_string());
            }
        }
        None
    }
    fn entries(&self, turn_id: &str) -> Vec<Value> {
        self.turn_log(turn_id)
            .unwrap_or_else(|error| {
                eprintln!("load run turn log for recovery: {error}");
                vec![]
            })
            .into_iter()
            .map(|entry| serde_json::json!({"type":entry.kind,"data":entry.data}))
            .collect()
    }
    fn append(&self, turn_id: &str, kind: &str, data: Value) {
        if let Err(error) = self.append_turn_log(turn_id, kind, &data) {
            eprintln!("append recovery turn log: {error}");
        }
    }
    fn create_turn(&self, turn: agent_runtime::recovery::TurnRecord) {
        self.update_turn_status(&turn.id, &turn.status);
    }
    fn end_turn(&self, id: &str, status: &str) {
        self.update_turn_status(id, status);
    }
    fn sessions(&self) -> Vec<agent_runtime::recovery::SessionRecord> {
        let runs = self.list_runs().unwrap_or_default();
        let mut sessions: BTreeMap<String, agent_runtime::recovery::SessionRecord> =
            BTreeMap::new();
        for run in runs {
            let status = if matches!(run.status.as_str(), "accepted" | "running") {
                "active"
            } else if matches!(run.status.as_str(), "failed" | "cancelled" | "timeout") {
                "failed"
            } else {
                "completed"
            };
            let session = sessions
                .entry(run.request.external_session_id.clone())
                .or_insert_with(|| agent_runtime::recovery::SessionRecord {
                    id: run.request.external_session_id,
                    content: run.request.goal.clone(),
                    status: status.into(),
                });
            if status == "active" || (status == "failed" && session.status != "active") {
                session.status = status.into();
            }
        }
        sessions.into_values().collect()
    }
    fn session(&self, id: &str) -> Option<agent_runtime::recovery::SessionRecord> {
        self.sessions().into_iter().find(|session| session.id == id)
    }
    fn update_session_status(&self, _id: &str, _status: &str) {
        // ProductSession belongs to danmo-work; agent only synthesizes the
        // recovery view and never persists product session state.
    }
    fn resolve_turn_id(&self, turn_id: &str) -> String {
        self.resolve_recovery_turn_id(turn_id)
            .unwrap_or_else(|| turn_id.to_string())
    }
}
fn run_by_column(
    conn: &Connection,
    column: &str,
    value: &str,
) -> Result<Option<RunRecord>, StoreError> {
    let sql = format!(
        "SELECT id, command_id, request_json, status, result_json, created_at, updated_at, provider_snapshot_json FROM runs WHERE {column} = ?1"
    );
    Ok(conn.query_row(&sql, [value], run_from_row).optional()?)
}
fn run_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RunRecord> {
    let request: String = row.get(2)?;
    let result: Option<String> = row.get(4)?;
    Ok(RunRecord {
        id: row.get(0)?,
        command_id: row.get(1)?,
        request: parse_json_column(2, &request)?,
        status: row.get(3)?,
        result: result
            .map(|value| parse_json_column(4, &value))
            .transpose()?,
        created_at: row.get(5)?,
        updated_at: row.get(6)?,
        provider_snapshot: row
            .get::<_, Option<String>>(7)?
            .map(|value| parse_json_column(7, &value))
            .transpose()?,
    })
}
fn parse_json_column<T: serde::de::DeserializeOwned>(
    index: usize,
    value: &str,
) -> rusqlite::Result<T> {
    serde_json::from_str(value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

pub fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::SubmitRun;
    use serde_json::json;

    fn run(command_id: &str) -> RunRecord {
        RunRecord {
            id: "run-1".into(),
            command_id: command_id.into(),
            request: SubmitRun {
                command_id: command_id.into(),
                goal: "goal".into(),
                ..Default::default()
            },
            provider_snapshot: None,
            status: "accepted".into(),
            result: None,
            created_at: 1,
            updated_at: 1,
        }
    }

    #[test]
    fn startup_adds_provider_snapshot_to_v1_database() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("agent.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                r#"
                CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, applied_at INTEGER NOT NULL);
                INSERT INTO schema_migrations VALUES (1, 0);
                CREATE TABLE runs (
                    id TEXT PRIMARY KEY,
                    command_id TEXT NOT NULL UNIQUE,
                    request_json TEXT NOT NULL,
                    status TEXT NOT NULL,
                    result_json TEXT,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL
                );
                "#,
            )
            .unwrap();
        }
        let store = SqliteRunStore::open(&path).unwrap();
        let mut migrated = run("command-1");
        migrated.provider_snapshot = Some(json!({"catalog":"frozen"}));
        store.create_run(&migrated).unwrap();
        assert_eq!(
            store.get("run-1").unwrap().provider_snapshot,
            Some(json!({"catalog":"frozen"}))
        );
    }
    #[test]
    fn file_backed_result_and_events_survive_reopen() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("agent.db");
        {
            let store = SqliteRunStore::open(&path).unwrap();
            store.create_run(&run("command-1")).unwrap();
            store
                .append_event("run-1", "report", &json!({"status":"done"}))
                .unwrap();
            store
                .finish(&RunResult {
                    run_id: "run-1".into(),
                    status: "completed".into(),
                    summary: "done".into(),
                    confidence: 0.8,
                    steps_used: 1,
                    max_prompt_tokens: 10,
                })
                .unwrap();
        }
        let store = SqliteRunStore::open(&path).unwrap();
        assert_eq!(store.get("run-1").unwrap().result.unwrap().summary, "done");
        assert_eq!(store.events("run-1", 0).unwrap().len(), 1);
        assert_eq!(store.events("run-1", 1).unwrap().len(), 0);
    }
    #[test]
    fn checkpoint_and_outbox_acknowledgement_survive_reopen() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("agent.db");
        let checkpoint = agent_core::AgentCheckpoint {
            session_id: "session-1".into(),
            turn_id: "turn-1".into(),
            summary: "summary".into(),
            todos: vec![json!({"content":"next","status":"pending"})],
            file_changes: vec![json!({"path":"a.rs","op":"update"})],
            file_change_log_seq: 7,
            turn_count: 3,
            token_estimate: 1200,
            retain_from_turn_id: "turn-1".into(),
            retain_skip_messages: 2,
        };
        {
            let store = SqliteRunStore::open(&path).unwrap();
            store.create_run(&run("command-1")).unwrap();
            store.save_checkpoint("run-1", &checkpoint).unwrap();
            store.append_event("run-1", "one", &json!({"n":1})).unwrap();
            store.append_event("run-1", "two", &json!({"n":2})).unwrap();
            let batch = store.outbox_events(10).unwrap();
            assert_eq!(batch.len(), 2);
            assert!(store.acknowledge_outbox("run-1", 1).unwrap());
            assert!(!store.acknowledge_outbox("run-1", 1).unwrap());
            assert_eq!(store.pending_outbox().unwrap(), vec![("run-1".into(), 2)]);
        }
        let store = SqliteRunStore::open(&path).unwrap();
        assert_eq!(store.checkpoint("session-1").unwrap(), Some(checkpoint));
        assert!(!store
            .checkpoint("missing")
            .is_ok_and(|value| value.is_some()));
        let pending = store.outbox_events(10).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].kind, "two");
        assert!(store.acknowledge_outbox("run-1", 2).unwrap());
        assert!(store.pending_outbox().unwrap().is_empty());
        assert!(store.acknowledge_outbox("run-1", 99).is_err());
        store.delete_checkpoint("session-1").unwrap();
        assert!(store.checkpoint("session-1").unwrap().is_none());
    }
    #[test]
    fn recovery_resolves_product_child_turn_id_to_run_id() {
        use agent_runtime::recovery::RecoveryStore;
        let store = SqliteRunStore::in_memory().unwrap();
        let mut child = run("child-command");
        child.id = "run-child-1".into();
        child.request.external_session_id = "session-1".into();
        child.request.external_turn_id = "turn-child-1".into();
        child.request.agent_mode = "subagent".into();
        store.create_run(&child).unwrap();
        assert_eq!(store.resolve_turn_id("turn-child-1"), "run-child-1");
        assert_eq!(store.resolve_turn_id("run-child-1"), "run-child-1");
        assert_eq!(store.resolve_turn_id("missing"), "missing");
    }
    #[test]
    fn persists_idempotent_run_events_results_and_outbox() {
        let store = SqliteRunStore::in_memory().unwrap();
        assert_eq!(
            store.create_run(&run("command-1")).unwrap(),
            run("command-1")
        );
        assert!(matches!(
            store.create_run(&RunRecord {
                request: SubmitRun {
                    goal: "different".into(),
                    ..run("command-1").request
                },
                ..run("command-1")
            }),
            Err(StoreError::CommandConflict(_))
        ));
        store.mark_running("run-1").unwrap();
        let event = store
            .append_event("run-1", "step.started", &json!({"step":1}))
            .unwrap();
        assert_eq!(event.seq, 1);
        assert_eq!(store.pending_outbox().unwrap(), vec![("run-1".into(), 1)]);
        store
            .append_turn_log("run-1", "user", &json!({"content":"goal"}))
            .unwrap();
        let result = RunResult {
            run_id: "run-1".into(),
            status: "completed".into(),
            summary: "done".into(),
            confidence: 0.8,
            steps_used: 1,
            max_prompt_tokens: 0,
        };
        store.finish(&result).unwrap();
        assert_eq!(store.get("run-1").unwrap().result, Some(result));
        assert!(store.running().unwrap().is_empty());
        assert_eq!(store.turn_log("run-1").unwrap().len(), 1);
    }
}
