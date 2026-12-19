use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Mutex, MutexGuard},
    time::{SystemTime, UNIX_EPOCH},
};

use agent_core::{
    JournalEntry, ModelHistoryEntry, NewJournalEntry, RunRecord, RunResult, TimelineQuery,
    JOURNAL_MODEL, JOURNAL_TIMELINE,
};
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
    #[error("invalid journal entry: {0}")]
    InvalidJournalEntry(String),
}

const TOOL_SETTLED: &str = "tool.settled";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunWaiting {
    Approval { approval_id: String },
    Input { call_id: String },
}

/// Execution ownership of a run. A live lease means some process is still
/// driving the run, so startup recovery must leave it alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunLease {
    pub owner_id: String,
    pub lease_until: Option<u64>,
    pub attempt: u32,
}
impl RunLease {
    pub fn is_live(&self, now: u64) -> bool {
        !self.owner_id.is_empty() && self.lease_until.is_some_and(|until| until > now)
    }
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
            PRAGMA busy_timeout = 5000;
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
                provider_snapshot_json TEXT,
                model_profile_json TEXT
            );
            CREATE TABLE IF NOT EXISTS compaction_checkpoints (
                session_id TEXT PRIMARY KEY,
                run_id TEXT NOT NULL DEFAULT '',
                data_json TEXT NOT NULL,
                updated_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS event_journal (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL,
                run_id TEXT NOT NULL,
                run_seq INTEGER NOT NULL,
                model_ordinal INTEGER,
                type TEXT NOT NULL,
                schema_version INTEGER NOT NULL,
                flags INTEGER NOT NULL,
                payload_json TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                UNIQUE(run_id, run_seq),
                UNIQUE(run_id, model_ordinal),
                FOREIGN KEY(run_id) REFERENCES runs(id)
            );
            CREATE INDEX IF NOT EXISTS event_journal_session_id
                ON event_journal(session_id, id);
            CREATE INDEX IF NOT EXISTS event_journal_run_model
                ON event_journal(run_id, model_ordinal);
            CREATE INDEX IF NOT EXISTS event_journal_session_kind
                ON event_journal(session_id, type, id);
            CREATE TABLE IF NOT EXISTS journal_outbox (
                journal_id INTEGER PRIMARY KEY,
                run_id TEXT NOT NULL,
                event_seq INTEGER NOT NULL,
                published_at INTEGER,
                UNIQUE(run_id, event_seq),
                FOREIGN KEY(journal_id) REFERENCES event_journal(id)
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
        let has_model_profile = {
            let mut statement = conn.prepare("PRAGMA table_info(runs)")?;
            let columns = statement.query_map([], |row| row.get::<_, String>(1))?;
            let mut found = false;
            for column in columns {
                if column? == "model_profile_json" {
                    found = true;
                }
            }
            found
        };
        if !has_model_profile {
            conn.execute("ALTER TABLE runs ADD COLUMN model_profile_json TEXT", [])?;
        }
        conn.execute(
            "INSERT OR IGNORE INTO schema_migrations(version, applied_at) VALUES (2, ?1)",
            [now_millis()],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO schema_migrations(version, applied_at) VALUES (3, ?1)",
            [now_millis()],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO schema_migrations(version, applied_at) VALUES (4, ?1)",
            [now_millis()],
        )?;
        let columns: Vec<String> = {
            let mut statement = conn.prepare("PRAGMA table_info(runs)")?;
            let rows = statement.query_map([], |row| row.get::<_, String>(1))?;
            rows.collect::<Result<_, _>>()?
        };
        for (column, ddl) in [
            ("owner_id", "ALTER TABLE runs ADD COLUMN owner_id TEXT"),
            (
                "lease_until",
                "ALTER TABLE runs ADD COLUMN lease_until INTEGER",
            ),
            (
                "attempt",
                "ALTER TABLE runs ADD COLUMN attempt INTEGER NOT NULL DEFAULT 0",
            ),
        ] {
            if !columns.iter().any(|existing| existing == column) {
                conn.execute(ddl, [])?;
            }
        }
        conn.execute(
            "INSERT OR IGNORE INTO schema_migrations(version, applied_at) VALUES (5, ?1)",
            [now_millis()],
        )?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// A panic while holding the lock drops any open transaction (rolling it
    /// back), so the connection itself stays usable and poisoning is cleared.
    fn conn(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|poisoned| {
            self.conn.clear_poison();
            poisoned.into_inner()
        })
    }

    pub fn create_run(&self, run: &RunRecord) -> Result<RunRecord, StoreError> {
        let request_json = serde_json::to_string(&run.request)?;
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let existing = run_by_column(&tx, "command_id", &run.command_id)?;
        if let Some(existing) = existing {
            if serde_json::to_string(&existing.request)? != request_json {
                return Err(StoreError::CommandConflict(run.command_id.clone()));
            }
            return Ok(existing);
        }
        tx.execute(
            "INSERT INTO runs(id, command_id, request_json, status, result_json, created_at, updated_at, provider_snapshot_json, model_profile_json) VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?6, ?7, ?8)",
            params![run.id, run.command_id, request_json, run.status, run.created_at, run.updated_at, run.provider_snapshot.as_ref().map(serde_json::to_string).transpose()?, serde_json::to_string(&run.model_profile)?],
        )?;
        tx.commit()?;
        Ok(run.clone())
    }
    pub fn get(&self, run_id: &str) -> Result<RunRecord, StoreError> {
        let conn = self.conn();
        run_by_column(&conn, "id", run_id)?.ok_or_else(|| StoreError::NotFound(run_id.into()))
    }
    pub fn get_by_command(&self, command_id: &str) -> Result<Option<RunRecord>, StoreError> {
        let conn = self.conn();
        run_by_column(&conn, "command_id", command_id)
    }
    /// Starts one execution attempt: the caller owns the run until
    /// `lease_until` (epoch millis) unless it renews the lease.
    pub fn claim_run(
        &self,
        run_id: &str,
        owner_id: &str,
        lease_until: u64,
    ) -> Result<RunLease, StoreError> {
        let run = self.get(run_id)?;
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE runs SET owner_id = ?2, lease_until = ?3, attempt = attempt + 1 WHERE id = ?1",
            params![run_id, owner_id, lease_until],
        )?;
        let attempt: u32 =
            tx.query_row("SELECT attempt FROM runs WHERE id = ?1", [run_id], |row| {
                row.get(0)
            })?;
        insert_journal_tx(
            &tx,
            &run,
            NewJournalEntry {
                kind: "run.attempt".into(),
                payload: serde_json::json!({"attempt":attempt,"ownerId":owner_id}),
                model: false,
                timeline: false,
            },
        )?;
        tx.commit()?;
        Ok(RunLease {
            owner_id: owner_id.into(),
            lease_until: Some(lease_until),
            attempt,
        })
    }

    /// Extends the lease only while this owner still holds an unfinished run.
    pub fn renew_lease(
        &self,
        run_id: &str,
        owner_id: &str,
        lease_until: u64,
    ) -> Result<bool, StoreError> {
        let changed = self.conn().execute(
            "UPDATE runs SET lease_until = ?3 WHERE id = ?1 AND owner_id = ?2 AND result_json IS NULL",
            params![run_id, owner_id, lease_until],
        )?;
        Ok(changed > 0)
    }

    pub fn lease(&self, run_id: &str) -> Result<RunLease, StoreError> {
        self.conn()
            .query_row(
                "SELECT COALESCE(owner_id, ''), lease_until, attempt FROM runs WHERE id = ?1",
                [run_id],
                |row| {
                    Ok(RunLease {
                        owner_id: row.get(0)?,
                        lease_until: row.get(1)?,
                        attempt: row.get(2)?,
                    })
                },
            )
            .optional()?
            .ok_or_else(|| StoreError::NotFound(run_id.into()))
    }

    /// Only an accepted run starts running; a cancel that already landed wins.
    pub fn mark_running(&self, run_id: &str) -> Result<bool, StoreError> {
        let conn = self.conn();
        let changed = conn.execute(
            "UPDATE runs SET status = 'running', updated_at = ?2 WHERE id = ?1 AND status = 'accepted' AND result_json IS NULL",
            params![run_id, now_millis()],
        )?;
        Ok(changed > 0)
    }

    /// Terminates a run that no task is executing: status, result and the
    /// terminal timeline event commit together so waiters always see an end.
    pub fn cancel_idle_run(
        &self,
        run_id: &str,
        result: &RunResult,
        event: NewJournalEntry,
    ) -> Result<bool, StoreError> {
        let run = self.get(run_id)?;
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let changed = tx.execute(
            "UPDATE runs SET status = 'cancelled', result_json = ?2, updated_at = ?3, lease_until = NULL WHERE id = ?1 AND result_json IS NULL",
            params![run_id, serde_json::to_string(result)?, now_millis()],
        )?;
        if changed == 0 {
            tx.rollback()?;
            return Ok(false);
        }
        insert_journal_tx(&tx, &run, event)?;
        tx.commit()?;
        Ok(true)
    }
    pub fn finish(&self, result: &RunResult) -> Result<(), StoreError> {
        let conn = self.conn();
        let changed = conn.execute(
            "UPDATE runs SET status = ?2, result_json = ?3, updated_at = ?4, lease_until = NULL WHERE id = ?1 AND result_json IS NULL",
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
        let conn = self.conn();
        let mut statement = conn.prepare(
            "SELECT id, command_id, request_json, status, result_json, created_at, updated_at, provider_snapshot_json, model_profile_json FROM runs ORDER BY id",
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
        let conn = self.conn();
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
        let conn = self.conn();
        conn.execute(
            "UPDATE runs SET status = ?2, updated_at = ?3 WHERE id = ?1 AND result_json IS NULL",
            params![run_id, status, now_millis()],
        )?;
        Ok(())
    }

    pub fn append_ui_event(
        &self,
        run_id: &str,
        kind: &str,
        payload: &Value,
    ) -> Result<JournalEntry, StoreError> {
        self.append_journal(run_id, kind, payload.clone(), false, true)
    }

    /// Internal-only record (neither model history nor timeline) written when a
    /// tool finishes, before the batch commits its results in call order.
    pub fn settle_tool_result(
        &self,
        run_id: &str,
        call_id: &str,
        name: &str,
        output: &str,
        error: &str,
    ) -> Result<(), StoreError> {
        self.append_journal(
            run_id,
            TOOL_SETTLED,
            serde_json::json!({"call_id":call_id,"name":name,"output":output,"error":error}),
            false,
            false,
        )
        .map(|_| ())
    }

    /// Settled tool outcomes keyed by call id, latest invocation last.
    pub fn settled_tool_results(&self, run_id: &str) -> Result<Vec<Value>, StoreError> {
        let conn = self.conn();
        let mut statement = conn.prepare(
            "SELECT payload_json FROM event_journal WHERE run_id=?1 AND type=?2 ORDER BY run_seq",
        )?;
        let rows = statement.query_map(params![run_id, TOOL_SETTLED], |row| {
            let payload: String = row.get(0)?;
            parse_json_column(0, &payload)
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// What an unfinished run is blocked on, derived from its journal: the
    /// oldest approval without a decision, else the oldest unanswered ask_user.
    pub fn waiting_for(&self, run_id: &str) -> Result<Option<RunWaiting>, StoreError> {
        let events = self.journal(run_id, 0)?;
        let mut closed_approvals = std::collections::BTreeSet::new();
        let mut closed_calls = std::collections::BTreeSet::new();
        for event in &events {
            match event.kind.as_str() {
                "permission.decided" => {
                    if let Some(id) = event.payload["approvalId"].as_str() {
                        closed_approvals.insert(id.to_owned());
                    }
                }
                "tool_result" | "ask_user.expired" => {
                    for key in ["call_id", "callId"] {
                        if let Some(id) = event.payload[key].as_str() {
                            closed_calls.insert(id.to_owned());
                        }
                    }
                }
                _ => {}
            }
        }
        let open = |kind: &str, key: &str, closed: &std::collections::BTreeSet<String>| {
            events
                .iter()
                .filter(|event| event.kind == kind)
                .filter_map(|event| event.payload[key].as_str())
                .find(|id| !id.is_empty() && !closed.contains(*id))
                .map(str::to_owned)
        };
        if let Some(approval_id) = open("permission.ask", "approvalId", &closed_approvals) {
            return Ok(Some(RunWaiting::Approval { approval_id }));
        }
        Ok(open("ask_user.pending", "callId", &closed_calls)
            .map(|call_id| RunWaiting::Input { call_id }))
    }

    pub fn accept_run(
        &self,
        run: &RunRecord,
        initial: Vec<NewJournalEntry>,
    ) -> Result<RunRecord, StoreError> {
        let request_json = serde_json::to_string(&run.request)?;
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let existing = run_by_column(&tx, "command_id", &run.command_id)?;
        if let Some(existing) = existing {
            if serde_json::to_string(&existing.request)? != request_json {
                return Err(StoreError::CommandConflict(run.command_id.clone()));
            }
            return Ok(existing);
        }
        tx.execute(
            "INSERT INTO runs(id,command_id,request_json,status,result_json,created_at,updated_at,provider_snapshot_json,model_profile_json) VALUES (?1,?2,?3,?4,NULL,?5,?6,?7,?8)",
            params![run.id,run.command_id,request_json,run.status,run.created_at,run.updated_at,run.provider_snapshot.as_ref().map(serde_json::to_string).transpose()?, serde_json::to_string(&run.model_profile)?],
        )?;
        for entry in initial {
            insert_journal_tx(&tx, run, entry)?;
        }
        tx.commit()?;
        Ok(run.clone())
    }

    pub fn append_journal(
        &self,
        run_id: &str,
        kind: &str,
        payload: Value,
        model: bool,
        timeline: bool,
    ) -> Result<JournalEntry, StoreError> {
        self.append_journal_batch(
            run_id,
            vec![NewJournalEntry {
                kind: kind.into(),
                payload,
                model,
                timeline,
            }],
        )
        .map(|entries| entries.into_iter().next().expect("one journal entry"))
    }

    pub fn append_journal_batch(
        &self,
        run_id: &str,
        entries: Vec<NewJournalEntry>,
    ) -> Result<Vec<JournalEntry>, StoreError> {
        let run = self.get(run_id)?;
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let committed = entries
            .into_iter()
            .map(|entry| insert_journal_tx(&tx, &run, entry))
            .collect::<Result<Vec<_>, _>>()?;
        tx.commit()?;
        Ok(committed)
    }

    pub fn append_model(
        &self,
        run_id: &str,
        kind: &str,
        data: &Value,
    ) -> Result<ModelHistoryEntry, StoreError> {
        self.append_model_entry(run_id, kind, data, false)
    }

    pub fn append_visible_model(
        &self,
        run_id: &str,
        kind: &str,
        data: &Value,
    ) -> Result<ModelHistoryEntry, StoreError> {
        self.append_model_entry(run_id, kind, data, true)
    }

    fn append_model_entry(
        &self,
        run_id: &str,
        kind: &str,
        data: &Value,
        timeline: bool,
    ) -> Result<ModelHistoryEntry, StoreError> {
        if !matches!(kind, "user" | "assistant" | "tool_call" | "tool_result") {
            return Err(StoreError::InvalidJournalEntry(format!(
                "invalid model entry type: {kind}"
            )));
        }
        let entry = self.append_journal(run_id, kind, data.clone(), true, timeline)?;
        Ok(ModelHistoryEntry {
            run_id: entry.run_id,
            ordinal: entry.model_ordinal.unwrap_or_default(),
            kind: entry.kind,
            data: entry.payload,
        })
    }

    pub fn journal(&self, run_id: &str, after: u64) -> Result<Vec<JournalEntry>, StoreError> {
        let conn = self.conn();
        let mut statement = conn.prepare(
            "SELECT id,session_id,run_id,run_seq,model_ordinal,type,schema_version,flags,payload_json,created_at FROM event_journal WHERE run_id = ?1 AND run_seq > ?2 AND flags & ?3 != 0 ORDER BY run_seq",
        )?;
        let rows = statement.query_map(
            params![run_id, after, JOURNAL_TIMELINE],
            journal_entry_from_row,
        )?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn journal_entry(&self, id: u64) -> Result<Option<JournalEntry>, StoreError> {
        let conn = self.conn();
        conn.query_row(
            "SELECT id,session_id,run_id,run_seq,model_ordinal,type,schema_version,flags,payload_json,created_at FROM event_journal WHERE id=?1",
            [id],
            journal_entry_from_row,
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn model_history(&self, run_id: &str) -> Result<Vec<ModelHistoryEntry>, StoreError> {
        let conn = self.conn();
        let mut statement = conn.prepare(
            "SELECT run_id,model_ordinal,type,payload_json FROM event_journal WHERE run_id = ?1 AND flags & ?2 != 0 AND type IN ('user','assistant','tool_call','tool_result') ORDER BY model_ordinal",
        )?;
        let rows = statement.query_map(params![run_id, JOURNAL_MODEL], |row| {
            let data: String = row.get(3)?;
            let mut data: Value = serde_json::from_str(&data).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    3,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?;
            if let Some(object) = data.as_object_mut() {
                object.remove("presentation");
            }
            Ok(ModelHistoryEntry {
                run_id: row.get(0)?,
                ordinal: row.get(1)?,
                kind: row.get(2)?,
                data,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn timeline_entries(&self, query: &TimelineQuery) -> Result<Vec<JournalEntry>, StoreError> {
        let limit = query.limit.clamp(1, 500);
        let conn = self.conn();
        let run_filter = query.run_id.as_deref().unwrap_or_default();
        let (sql, ascending) = if query.before.is_some() {
            ("SELECT id,session_id,run_id,run_seq,model_ordinal,type,schema_version,flags,payload_json,created_at FROM event_journal WHERE session_id=?1 AND flags & ?2 != 0 AND (?3='' OR run_id=?3) AND id<?4 ORDER BY id DESC LIMIT ?5", false)
        } else if query.after.is_some() {
            ("SELECT id,session_id,run_id,run_seq,model_ordinal,type,schema_version,flags,payload_json,created_at FROM event_journal WHERE session_id=?1 AND flags & ?2 != 0 AND (?3='' OR run_id=?3) AND id>?4 ORDER BY id ASC LIMIT ?5", true)
        } else {
            ("SELECT id,session_id,run_id,run_seq,model_ordinal,type,schema_version,flags,payload_json,created_at FROM event_journal WHERE session_id=?1 AND flags & ?2 != 0 AND (?3='' OR run_id=?3) ORDER BY id DESC LIMIT ?4", false)
        };
        let fetch_limit = limit + 1;
        let mut entries = if query.before.is_some() || query.after.is_some() {
            let boundary = query.before.or(query.after).unwrap_or_default();
            let mut statement = conn.prepare(sql)?;
            let rows = statement.query_map(
                params![
                    query.session_id,
                    JOURNAL_TIMELINE,
                    run_filter,
                    boundary,
                    fetch_limit
                ],
                journal_entry_from_row,
            )?;
            rows.collect::<Result<Vec<_>, _>>()?
        } else {
            let mut statement = conn.prepare(sql)?;
            let rows = statement.query_map(
                params![query.session_id, JOURNAL_TIMELINE, run_filter, fetch_limit],
                journal_entry_from_row,
            )?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        if !ascending {
            entries.reverse();
        }
        if entries.len() > limit {
            if ascending {
                entries.truncate(limit);
            } else {
                entries = entries.split_off(entries.len() - limit);
            }
        }
        Ok(entries)
    }

    pub fn journal_by_kind(&self, kind: &str) -> Result<Vec<JournalEntry>, StoreError> {
        let conn = self.conn();
        let mut statement = conn.prepare(
            "SELECT id,session_id,run_id,run_seq,model_ordinal,type,schema_version,flags,payload_json,created_at FROM event_journal WHERE type=?1 AND flags & ?2 != 0 ORDER BY id",
        )?;
        let rows = statement.query_map(params![kind, JOURNAL_TIMELINE], journal_entry_from_row)?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn session_journal_high_water(&self, session_id: &str) -> Result<u64, StoreError> {
        let conn = self.conn();
        Ok(conn.query_row(
            "SELECT COALESCE(MAX(id),0) FROM event_journal WHERE session_id=?1 AND flags & ?2 != 0",
            params![session_id, JOURNAL_TIMELINE],
            |row| row.get(0),
        )?)
    }

    pub fn save_checkpoint(
        &self,
        run_id: &str,
        checkpoint: &agent_core::AgentCheckpoint,
    ) -> Result<(), StoreError> {
        self.conn().execute(
            "INSERT INTO compaction_checkpoints(session_id, run_id, data_json, updated_at) VALUES (?1, ?2, ?3, ?4) ON CONFLICT(session_id) DO UPDATE SET run_id = excluded.run_id, data_json = excluded.data_json, updated_at = excluded.updated_at",
            params![checkpoint.session_id, run_id, serde_json::to_string(checkpoint)?, now_millis()],
        )?;
        Ok(())
    }
    pub fn finalize_checkpoint(
        &self,
        run_id: &str,
        checkpoint: &agent_core::AgentCheckpoint,
        expected: Option<&agent_core::AgentCheckpoint>,
        event_payload: Value,
    ) -> Result<bool, StoreError> {
        let run = self.get(run_id)?;
        let data_json = serde_json::to_string(checkpoint)?;
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let changed = if let Some(expected) = expected {
            tx.execute(
                "UPDATE compaction_checkpoints SET run_id=?2,data_json=?3,updated_at=?4 WHERE session_id=?1 AND data_json=?5",
                params![
                    checkpoint.session_id,
                    run_id,
                    data_json,
                    now_millis(),
                    serde_json::to_string(expected)?
                ],
            )?
        } else {
            tx.execute(
                "INSERT INTO compaction_checkpoints(session_id,run_id,data_json,updated_at) VALUES (?1,?2,?3,?4) ON CONFLICT(session_id) DO NOTHING",
                params![checkpoint.session_id, run_id, data_json, now_millis()],
            )?
        };
        if changed == 0 {
            tx.rollback()?;
            return Ok(false);
        }
        insert_journal_tx(
            &tx,
            &run,
            NewJournalEntry::timeline("context.compacted", event_payload),
        )?;
        tx.commit()?;
        Ok(true)
    }

    pub fn checkpoint(
        &self,
        session_id: &str,
    ) -> Result<Option<agent_core::AgentCheckpoint>, StoreError> {
        let conn = self.conn();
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
    pub fn delete_session(&self, session_id: &str) -> Result<(), StoreError> {
        let runs = self.runs_in_session(session_id)?;
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        for run in runs {
            tx.execute("DELETE FROM journal_outbox WHERE run_id=?1", [&run.id])?;
            tx.execute("DELETE FROM event_journal WHERE run_id=?1", [&run.id])?;
            tx.execute("DELETE FROM runs WHERE id=?1", [&run.id])?;
        }
        tx.execute(
            "DELETE FROM compaction_checkpoints WHERE session_id=?1",
            [session_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn delete_checkpoint(&self, session_id: &str) -> Result<(), StoreError> {
        self.conn().execute(
            "DELETE FROM compaction_checkpoints WHERE session_id = ?1",
            [session_id],
        )?;
        Ok(())
    }
    pub fn acknowledge_outbox(&self, run_id: &str, event_seq: u64) -> Result<bool, StoreError> {
        let conn = self.conn();
        let changed = conn.execute(
            "UPDATE journal_outbox SET published_at = ?3 WHERE run_id = ?1 AND event_seq = ?2 AND published_at IS NULL",
            params![run_id, event_seq, now_millis()],
        )?;
        if changed > 0 {
            return Ok(true);
        }
        let exists = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM journal_outbox WHERE run_id = ?1 AND event_seq = ?2)",
            params![run_id, event_seq],
            |row| row.get(0),
        )?;
        if exists {
            Ok(false)
        } else {
            Err(StoreError::NotFound(format!("outbox {run_id}/{event_seq}")))
        }
    }
    pub fn outbox_entries(&self, limit: usize) -> Result<Vec<JournalEntry>, StoreError> {
        let conn = self.conn();
        let mut statement = conn.prepare(
            "SELECT e.id,e.session_id,e.run_id,e.run_seq,e.model_ordinal,e.type,e.schema_version,e.flags,e.payload_json,e.created_at FROM journal_outbox o JOIN event_journal e ON e.id=o.journal_id WHERE o.published_at IS NULL ORDER BY e.run_id,e.run_seq LIMIT ?1",
        )?;
        let rows = statement.query_map([limit], journal_entry_from_row)?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }
    pub fn pending_outbox(&self) -> Result<Vec<(String, u64)>, StoreError> {
        let conn = self.conn();
        let mut statement = conn.prepare(
            "SELECT run_id,event_seq FROM journal_outbox WHERE published_at IS NULL ORDER BY run_id,event_seq",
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
                tracing::error!(%error, "list runs for recovery");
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
                    created_at: run.created_at,
                }
            })
            .filter(|turn| status.is_empty() || turn.status == status)
            .collect()
    }
    fn update_turn_status(&self, id: &str, status: &str) {
        if let Err(error) = self.set_status(id, status) {
            tracing::error!(%error, "update recovered run status");
        }
    }
    /// Approvals are journal facts here: a `permission.ask` whose approvalId
    /// never got a `permission.decided` was still waiting when the run died.
    fn pending_approvals(&self) -> Vec<agent_runtime::recovery::ApprovalRecord> {
        let runs = self.running().unwrap_or_else(|error| {
            tracing::error!(%error, "load running runs for approval recovery");
            vec![]
        });
        let mut pending = Vec::new();
        for run in runs {
            let Ok(events) = self.journal(&run.id, 0) else {
                continue;
            };
            let decided: std::collections::BTreeSet<&str> = events
                .iter()
                .filter(|event| event.kind == "permission.decided")
                .filter_map(|event| event.payload["approvalId"].as_str())
                .collect();
            let session_id = if run.request.external_session_id.is_empty() {
                run.id.clone()
            } else {
                run.request.external_session_id.clone()
            };
            for event in &events {
                if event.kind != "permission.ask" {
                    continue;
                }
                let Some(id) = event.payload["approvalId"].as_str() else {
                    continue;
                };
                if id.is_empty() || decided.contains(id) {
                    continue;
                }
                pending.push(agent_runtime::recovery::ApprovalRecord {
                    id: id.to_owned(),
                    session_id: session_id.clone(),
                    turn_id: run.id.clone(),
                    status: "pending".into(),
                });
            }
        }
        pending
    }
    fn update_approval_status(&self, _id: &str, _status: &str) {}
    fn turn_log_goal(&self, turn_id: &str) -> Option<String> {
        let entries = self.model_history(turn_id).ok()?;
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
        self.model_history(turn_id)
            .unwrap_or_else(|error| {
                tracing::error!(%error, "load run turn log for recovery");
                vec![]
            })
            .into_iter()
            .map(|entry| serde_json::json!({"type":entry.kind,"data":entry.data}))
            .collect()
    }
    fn settled_tool_results(&self, turn_id: &str) -> Vec<Value> {
        SqliteRunStore::settled_tool_results(self, turn_id).unwrap_or_else(|error| {
            tracing::error!(%error, "load settled tool results for recovery");
            vec![]
        })
    }
    fn append(&self, turn_id: &str, kind: &str, mut data: Value) {
        if kind == "tool_result" {
            if !data["presentation"].is_object() {
                let error = data["output"].as_str().unwrap_or("process restarted");
                data["presentation"] = serde_json::json!({
                    "status":"error",
                    "error":error,
                });
            }
            let call_id = data["call_id"].as_str().unwrap_or_default().to_owned();
            if let Ok(entries) = self.journal(turn_id, 0) {
                if let Some(input) = entries.iter().rev().find_map(|entry| {
                    if entry.kind == "tool.running" && entry.payload["callId"] == call_id {
                        entry.payload.get("input").cloned()
                    } else {
                        None
                    }
                }) {
                    data["presentation"]["input"] = input;
                }
            }
            if data["presentation"].get("input").is_none() {
                if let Ok(entries) = self.model_history(turn_id) {
                    if let Some(arguments) = entries.iter().rev().find_map(|entry| {
                        entry.data["tool_calls"]
                            .as_array()?
                            .iter()
                            .find_map(|call| {
                                if call["id"] == call_id {
                                    call.get("arguments").cloned()
                                } else {
                                    None
                                }
                            })
                    }) {
                        data["presentation"]["input"] = arguments;
                    }
                }
            }
        }
        if let Err(error) = self.append_visible_model(turn_id, kind, &data) {
            tracing::error!(%error, "append recovery turn log");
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
fn insert_journal_tx(
    tx: &rusqlite::Transaction<'_>,
    run: &RunRecord,
    entry: NewJournalEntry,
) -> Result<JournalEntry, StoreError> {
    let run_seq: u64 = tx.query_row(
        "SELECT COALESCE(MAX(run_seq),0)+1 FROM event_journal WHERE run_id=?1",
        [&run.id],
        |row| row.get(0),
    )?;
    let model_ordinal = if entry.model {
        Some(tx.query_row(
            "SELECT COALESCE(MAX(model_ordinal),0)+1 FROM event_journal WHERE run_id=?1",
            [&run.id],
            |row| row.get::<_, u64>(0),
        )?)
    } else {
        None
    };
    let mut flags = 0;
    if entry.model {
        flags |= JOURNAL_MODEL;
    }
    if entry.timeline {
        flags |= JOURNAL_TIMELINE;
    }
    let created_at = now_micros();
    let id = tx.query_row(
        "INSERT INTO event_journal(session_id,run_id,run_seq,model_ordinal,type,schema_version,flags,payload_json,created_at) VALUES (?1,?2,?3,?4,?5,1,?6,?7,?8) RETURNING id",
        params![
            run.request.external_session_id,
            run.id,
            run_seq,
            model_ordinal,
            entry.kind,
            flags,
            serde_json::to_string(&entry.payload)?,
            created_at
        ],
        |row| row.get::<_, u64>(0),
    )?;
    if entry.timeline {
        tx.execute(
            "INSERT INTO journal_outbox(journal_id,run_id,event_seq) VALUES (?1,?2,?3)",
            params![id, run.id, run_seq],
        )?;
    }
    Ok(JournalEntry {
        id,
        session_id: run.request.external_session_id.clone(),
        run_id: run.id.clone(),
        run_seq,
        model_ordinal,
        kind: entry.kind,
        schema_version: 1,
        flags,
        payload: entry.payload,
        created_at,
    })
}

fn journal_entry_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<JournalEntry> {
    let payload: String = row.get(8)?;
    Ok(JournalEntry {
        id: row.get(0)?,
        session_id: row.get(1)?,
        run_id: row.get(2)?,
        run_seq: row.get(3)?,
        model_ordinal: row.get(4)?,
        kind: row.get(5)?,
        schema_version: row.get(6)?,
        flags: row.get(7)?,
        payload: parse_json_column(8, &payload)?,
        created_at: row.get(9)?,
    })
}

fn run_by_column(
    conn: &Connection,
    column: &str,
    value: &str,
) -> Result<Option<RunRecord>, StoreError> {
    let sql = format!(
        "SELECT id, command_id, request_json, status, result_json, created_at, updated_at, provider_snapshot_json, model_profile_json FROM runs WHERE {column} = ?1"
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
        model_profile: row
            .get::<_, Option<String>>(8)?
            .map(|value| parse_json_column(8, &value))
            .transpose()?
            .unwrap_or_default(),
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

fn now_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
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
            model_profile: Default::default(),
            status: "accepted".into(),
            result: None,
            created_at: 1,
            updated_at: 1,
        }
    }

    #[test]
    fn a_panic_while_holding_the_connection_does_not_brick_the_store() {
        let store = SqliteRunStore::in_memory().unwrap();
        store.create_run(&run("cmd-poison")).unwrap();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut conn = store.conn();
            let tx = conn.transaction().unwrap();
            tx.execute("DELETE FROM runs", []).unwrap();
            panic!("writer crashed mid-transaction");
        }));
        assert!(outcome.is_err());
        assert_eq!(store.list_runs().unwrap().len(), 1);
        store
            .create_run(&RunRecord {
                id: "run-2".into(),
                ..run("cmd-after")
            })
            .unwrap();
    }

    #[test]
    fn journal_tells_what_a_run_waits_on_and_which_approvals_are_orphaned() {
        use agent_runtime::recovery::RecoveryStore;
        let store = SqliteRunStore::in_memory().unwrap();
        store.create_run(&run("cmd-wait")).unwrap();
        store.set_status("run-1", "running").unwrap();
        assert_eq!(store.waiting_for("run-1").unwrap(), None);
        store
            .append_ui_event("run-1", "permission.ask", &json!({"approvalId":"a1"}))
            .unwrap();
        store
            .append_ui_event("run-1", "permission.ask", &json!({"approvalId":"a2"}))
            .unwrap();
        store
            .append_ui_event("run-1", "permission.decided", &json!({"approvalId":"a1"}))
            .unwrap();
        assert_eq!(
            store.waiting_for("run-1").unwrap(),
            Some(RunWaiting::Approval {
                approval_id: "a2".into()
            })
        );
        let orphaned = store.pending_approvals();
        assert_eq!(orphaned.len(), 1);
        assert_eq!(
            (orphaned[0].id.as_str(), orphaned[0].turn_id.as_str()),
            ("a2", "run-1")
        );
        store
            .append_ui_event("run-1", "permission.decided", &json!({"approvalId":"a2"}))
            .unwrap();
        store
            .append_ui_event("run-1", "ask_user.pending", &json!({"callId":"ask-1"}))
            .unwrap();
        assert!(store.pending_approvals().is_empty());
        assert_eq!(
            store.waiting_for("run-1").unwrap(),
            Some(RunWaiting::Input {
                call_id: "ask-1".into()
            })
        );
        store
            .append_visible_model(
                "run-1",
                "tool_result",
                &json!({"call_id":"ask-1","output":"yes"}),
            )
            .unwrap();
        assert_eq!(store.waiting_for("run-1").unwrap(), None);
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
                .append_ui_event("run-1", "report", &json!({"status":"done"}))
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
        assert_eq!(store.journal("run-1", 0).unwrap().len(), 1);
        assert_eq!(store.journal("run-1", 1).unwrap().len(), 0);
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
            store
                .append_ui_event("run-1", "one", &json!({"n":1}))
                .unwrap();
            store
                .append_ui_event("run-1", "two", &json!({"n":2}))
                .unwrap();
            let batch = store.outbox_entries(10).unwrap();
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
        let pending = store.outbox_entries(10).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].kind, "two");
        assert!(store.acknowledge_outbox("run-1", 2).unwrap());
        assert!(store.pending_outbox().unwrap().is_empty());
        assert!(store.acknowledge_outbox("run-1", 99).is_err());
        store.delete_checkpoint("session-1").unwrap();
        assert!(store.checkpoint("session-1").unwrap().is_none());
    }
    #[test]
    fn checkpoint_finalize_is_conditional_and_emits_event_once() {
        let store = SqliteRunStore::in_memory().unwrap();
        let mut record = run("checkpoint-race");
        record.request.external_session_id = "session-1".into();
        record.request.external_turn_id = "turn-1".into();
        store.create_run(&record).unwrap();
        let original = agent_core::AgentCheckpoint {
            session_id: "session-1".into(),
            turn_id: "turn-1".into(),
            summary: "original".into(),
            turn_count: 1,
            ..Default::default()
        };
        store.save_checkpoint("run-1", &original).unwrap();
        let newer = agent_core::AgentCheckpoint {
            summary: "newer".into(),
            turn_count: 2,
            ..original.clone()
        };
        assert!(store
            .finalize_checkpoint(
                "run-1",
                &newer,
                Some(&original),
                json!({"turnsCompacted":1})
            )
            .unwrap());
        let stale = agent_core::AgentCheckpoint {
            summary: "stale".into(),
            ..original.clone()
        };
        assert!(!store
            .finalize_checkpoint(
                "run-1",
                &stale,
                Some(&original),
                json!({"turnsCompacted":99})
            )
            .unwrap());
        assert_eq!(store.checkpoint("session-1").unwrap(), Some(newer));
        assert_eq!(
            store
                .journal("run-1", 0)
                .unwrap()
                .iter()
                .filter(|event| event.kind == "context.compacted")
                .count(),
            1
        );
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
            .append_ui_event("run-1", "step.started", &json!({"step":1}))
            .unwrap();
        assert_eq!(event.run_seq, 1);
        assert_eq!(store.pending_outbox().unwrap(), vec![("run-1".into(), 1)]);
        store
            .append_model("run-1", "user", &json!({"content":"goal"}))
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
        assert_eq!(store.model_history("run-1").unwrap().len(), 1);
    }
}
