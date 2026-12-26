mod delegations;
mod fork;
pub use delegations::Delegation;
mod compaction_jobs;
pub use compaction_jobs::CompactionJob;
mod durable;
mod inbox;
mod objects;
mod recall;
pub use recall::{HistoryHit, HistoryQuery};
mod session_lifecycle;
mod waits;
pub use durable::*;
pub use inbox::{pending_from_row, ProductPendingMessage};
pub use session_lifecycle::SessionLifecycle;
use std::{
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
    #[error("{0}")]
    SessionUnavailable(String),
    #[error("execution lease unavailable: {0}")]
    LeaseLost(String),
    #[error("object storage: {0}")]
    Io(#[from] std::io::Error),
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
    root: Option<std::path::PathBuf>,
}
impl SqliteRunStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| rusqlite::Error::InvalidPath(error.to_string().into()))?;
        }
        // Independent databases in one directory must never collect each
        // other's files. runtime.db owns the default data directory.
        let root = path.parent().map(|parent| {
            if path.file_name() == Some(std::ffi::OsStr::new("runtime.db")) {
                parent.to_owned()
            } else {
                let mut assets = path.as_os_str().to_owned();
                assets.push(".assets");
                assets.into()
            }
        });
        Self::new(Connection::open(path)?, root)
    }
    pub fn in_memory() -> Result<Self, StoreError> {
        Self::new(Connection::open_in_memory()?, None)
    }
    fn new(mut conn: Connection, root: Option<std::path::PathBuf>) -> Result<Self, StoreError> {
        conn.execute_batch(
            r#"
            PRAGMA journal_mode = WAL;
            PRAGMA foreign_keys = ON;
            PRAGMA synchronous = FULL;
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
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute_batch(include_str!("runtime.sql"))?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS model_payloads(id INTEGER PRIMARY KEY, body TEXT NOT NULL)",
        )?;
        let initialized:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info('event_journal') WHERE name='payload_id')",[],|r|r.get(0))?;
        if !initialized {
            tx.execute_batch("ALTER TABLE event_journal ADD COLUMN payload_id INTEGER REFERENCES model_payloads(id);
                INSERT INTO model_payloads SELECT id,payload_json FROM event_journal WHERE model_ordinal IS NOT NULL;
                UPDATE event_journal SET payload_id=id,payload_json='{}' WHERE model_ordinal IS NOT NULL;")?;
        }
        tx.execute_batch(include_str!("messages.sql"))?;
        tx.commit()?;
        Ok(Self {
            root,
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
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let existing = run_by_column(&tx, "command_id", &run.command_id)?;
        if let Some(existing) = existing {
            if serde_json::to_string(&existing.request)? != request_json {
                return Err(StoreError::CommandConflict(run.command_id.clone()));
            }
            return Ok(existing);
        }
        session_lifecycle::check_session_admission(
            &tx,
            &run.request.external_session_id,
            run.request.agent_mode == "subagent",
        )?;
        tx.execute(
            "INSERT INTO runs(id, command_id, request_json, status, result_json, created_at, updated_at, provider_snapshot_json, model_profile_json) VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?6, ?7, ?8)",
            params![run.id, run.command_id, request_json, run.status, run.created_at, run.updated_at, run.provider_snapshot.as_ref().map(serde_json::to_string).transpose()?, serde_json::to_string(&run.model_profile)?],
        )?;
        tx.commit()?;
        Ok(run.clone())
    }

    pub fn claim_run(
        &self,
        run_id: &str,
        owner_id: &str,
        lease_until: u64,
    ) -> Result<RunLease, StoreError> {
        let run = self.get(run_id)?;
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let expired: bool = tx.query_row(
            "SELECT lease_until IS NOT NULL FROM runs WHERE id=?1",
            [run_id],
            |r| r.get(0),
        )?;
        let changed = tx.execute(
            "UPDATE runs SET owner_id = ?2, lease_until = ?3, attempt = attempt + 1 WHERE id = ?1 AND result_json IS NULL AND status IN ('running','accepted','cancelling','pausing') AND (lease_until IS NULL OR lease_until <= ?4)",
            params![run_id, owner_id, lease_until, now_millis()],
        )?;
        if changed == 0 {
            return Err(StoreError::LeaseLost(run_id.into()));
        }
        let attempt: u32 =
            tx.query_row("SELECT attempt FROM runs WHERE id = ?1", [run_id], |row| {
                row.get(0)
            })?;
        insert_journal_tx(
            &tx,
            &run,
            NewJournalEntry {
                kind: "run.attempt".into(),
                payload: serde_json::json!({"attempt":attempt,"ownerId":owner_id,"expired":expired}),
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

    /// A voluntary release (approval, pause) increments the fencing epoch
    /// on wake, but consumes none of the process crash budget.
    pub fn interrupted_attempts(&self, id: &str) -> Result<u32, StoreError> {
        Ok(self.conn().query_row("SELECT count(*) FROM event_journal WHERE run_id=?1 AND type='run.attempt' AND json_extract(payload_json,'$.expired')=1",[id],|r|r.get(0))?)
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
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        check_fence(&tx, run_id)?;
        let changed = tx.execute(
            "UPDATE runs SET status = 'running', updated_at = ?2 WHERE id = ?1 AND status = 'accepted' AND result_json IS NULL",
            params![run_id, now_millis()],
        )?;
        tx.commit()?;
        Ok(changed > 0)
    }

    /// Terminates a run that no task is executing: status, result and the
    /// terminal timeline event commit together so waiters always see an end.
    /// Writes the terminal result and its timeline event in one transaction,
    /// unless the run already has a result.
    pub fn finish_with_event(
        &self,
        result: &RunResult,
        event: NewJournalEntry,
    ) -> Result<bool, StoreError> {
        let run = self.get(&result.run_id)?;
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        check_fence(&tx, &result.run_id)?;
        let mut result = result.clone();
        let mut event = event;
        if tx.query_row(
            "SELECT status FROM runs WHERE id=?1",
            [&result.run_id],
            |r| r.get::<_, String>(0),
        )? == "cancelling"
        {
            result.status = "cancelled".into();
            result.summary = "cancelled".into();
            event = NewJournalEntry::timeline(
                "turn.failed",
                serde_json::json!({"turnId":run.request.external_turn_id,"status":"cancelled","summary":"cancelled"}),
            );
        }
        let changed = tx.execute(
            "UPDATE runs SET status = ?2, result_json = ?3, updated_at = ?4, lease_until = NULL WHERE id = ?1 AND result_json IS NULL",
            params![result.run_id, result.status, serde_json::to_string(&result)?, now_millis()],
        )?;
        if changed == 0 {
            tx.rollback()?;
            return Ok(false);
        }
        if tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM tool_operations WHERE run_id=?1 AND state='executing')
            AND NOT EXISTS(SELECT 1 FROM event_journal WHERE run_id=?1 AND type='tool.uncertain')",
            [&run.id],
            |r| r.get::<_, bool>(0),
        )? {
            insert_journal_tx(
                &tx,
                &run,
                NewJournalEntry::timeline(
                    "tool.uncertain",
                    serde_json::json!({"turnId":run.request.external_turn_id,"reason":"missing execution receipt"}),
                ),
            )?;
        }
        let pending = {
            let mut stmt = tx.prepare(
                "SELECT id,kind,payload FROM waits WHERE run_id=?1 AND decision IS NULL",
            )?;
            let rows = stmt.query_map([&run.id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    parse_json_column::<Value>(2, &r.get::<_, String>(2)?)?,
                ))
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        for (id, kind, payload) in pending {
            let event = if kind == "approval" {
                NewJournalEntry::timeline(
                    "permission.decided",
                    serde_json::json!({"approvalId":id,"approved":false,"scope":"once","reason":"expired"}),
                )
            } else {
                NewJournalEntry::timeline(
                    "ask_user.expired",
                    serde_json::json!({"askId":id,"callId":payload["callId"]}),
                )
            };
            insert_journal_tx(&tx, &run, event)?;
        }
        tx.execute("UPDATE waits SET decision=json_object('reason','expired'),decided_at=?2 WHERE run_id=?1 AND decision IS NULL",params![run.id,now_millis()])?;
        insert_journal_tx(&tx, &run, event)?;
        if run.request.agent_mode != "subagent" {
            tx.execute(
                "INSERT INTO compaction_jobs(session_id,run_id)
                SELECT ?1,?2 WHERE EXISTS(SELECT 1 FROM projection_queue WHERE run_id=?2)
                    OR EXISTS(SELECT 1 FROM projected_runs WHERE run_id=?2)
                ON CONFLICT(session_id) DO UPDATE SET run_id=excluded.run_id,
                    token=NULL,available_at=0,failures=0",
                params![run.request.external_session_id, run.id],
            )?;
        }
        if result.status == "completed" && run.request.agent_mode != "subagent" {
            insert_journal_tx(
                &tx,
                &run,
                NewJournalEntry::timeline(
                    "session.completed",
                    serde_json::json!({"status":"done","summary":result.summary}),
                ),
            )?;
        }
        tx.commit()?;
        Ok(true)
    }
    pub fn finish(&self, result: &RunResult) -> Result<(), StoreError> {
        let run = self.get(&result.run_id)?;
        let kind = if result.status == "completed" {
            "turn.ended"
        } else {
            "turn.failed"
        };
        self.finish_with_event(result,NewJournalEntry::timeline(kind,serde_json::json!({
            "turnId":run.request.external_turn_id,"status":result.status,"summary":result.summary
        })))?;
        Ok(())
    }
    pub fn recoverable(&self, now: u64) -> Result<Vec<RunRecord>, StoreError> {
        let conn = self.conn();
        let mut stmt=conn.prepare("SELECT id,command_id,request_json,status,result_json,created_at,updated_at,provider_snapshot_json,model_profile_json FROM runs
            WHERE status IN ('accepted','running','cancelling','pausing') AND result_json IS NULL
            AND (lease_until IS NULL OR lease_until<=?1)
            AND (status IN ('cancelling','pausing') OR NOT EXISTS(
              SELECT 1 FROM delegations d JOIN runs child ON child.id=d.child_id
              WHERE d.parent_id=runs.id AND child.result_json IS NULL))")?;
        let rows = stmt.query_map([now], run_from_row)?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn running(&self) -> Result<Vec<RunRecord>, StoreError> {
        let conn = self.conn();
        let mut stmt=conn.prepare("SELECT id,command_id,request_json,status,result_json,created_at,updated_at,provider_snapshot_json,model_profile_json FROM runs WHERE status IN ('accepted','running','cancelling','pausing') AND result_json IS NULL")?;
        let rows = stmt.query_map([], run_from_row)?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }
    pub fn list_runs(&self) -> Result<Vec<RunRecord>, StoreError> {
        let conn = self.conn();
        let mut statement = conn.prepare(
            "SELECT id, command_id, request_json, status, result_json, created_at, updated_at, provider_snapshot_json, model_profile_json FROM runs ORDER BY id",
        )?;
        let rows = statement.query_map([], run_from_row)?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }
    pub fn has_suspended_root(&self, session: &str) -> Result<bool, StoreError> {
        Ok(self.conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM runs WHERE result_json IS NULL
            AND json_extract(request_json,'$.external_session_id')=?1
            AND status IN ('waiting','paused','pausing')
            AND json_extract(request_json,'$.agent_mode')!='subagent')",
            [session],
            |row| row.get(0),
        )?)
    }

    // CROSS JOIN keeps the indexed turn lookup outside the journal lookup.
    // Resolve opaque turn IDs through the session index. A missing cursor must
    // never silently expand the prompt to include already summarized messages.
    fn turn_position(
        conn: &Connection,
        session: &str,
        turn: &str,
    ) -> Result<Option<i64>, StoreError> {
        if turn.is_empty() {
            return Ok(Some(0));
        }
        Ok(conn
            .query_row(
                "SELECT e.id FROM runs r CROSS JOIN event_journal e ON e.run_id=r.id
            WHERE json_extract(r.request_json,'$.external_session_id')=?1
            AND json_extract(r.request_json,'$.external_turn_id')=?2
            AND json_extract(r.request_json,'$.agent_mode')!='subagent'
            AND e.run_seq=1 AND e.session_id=?1 ORDER BY e.id LIMIT 1",
                params![session, turn],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Keep the full turn count for compaction policy, but only decode records
    /// still needed by the summary. Stop at the first mutable root.
    pub fn compaction_window(
        &self,
        session: &str,
        checkpoint: Option<&agent_core::AgentCheckpoint>,
    ) -> Result<(usize, Vec<RunRecord>), StoreError> {
        self.summary_window(session, checkpoint, None)
    }
    pub fn summary_window(
        &self,
        session: &str,
        checkpoint: Option<&agent_core::AgentCheckpoint>,
        active: Option<&str>,
    ) -> Result<(usize, Vec<RunRecord>), StoreError> {
        if checkpoint.is_some_and(|cp| cp.session_id != session) {
            return Err(StoreError::InvalidJournalEntry(
                "checkpoint session mismatch".into(),
            ));
        }
        let from_turn = checkpoint.map_or("", |cp| cp.retain_from_turn_id.as_str());
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let start = Self::turn_position(&tx, session, from_turn)?
            .ok_or_else(|| StoreError::InvalidJournalEntry("missing checkpoint cursor".into()))?;
        let unfinished:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM runs r CROSS JOIN event_journal e ON e.run_id=r.id
            WHERE r.result_json IS NULL AND json_extract(r.request_json,'$.external_session_id')=?1
            AND json_extract(r.request_json,'$.agent_mode')!='subagent' AND e.run_seq=1 AND e.id<?2)",
            params![session,start],|row|row.get(0))?;
        if unfinished {
            return Err(StoreError::InvalidJournalEntry(
                "checkpoint skips unfinished root".into(),
            ));
        }
        let mut stmt=tx.prepare("SELECT r.id,r.command_id,r.request_json,r.status,r.result_json,r.created_at,r.updated_at,r.provider_snapshot_json,r.model_profile_json
            FROM event_journal e JOIN runs r ON r.id=e.run_id
            WHERE e.session_id=?1 AND e.run_seq=1 AND e.id>=?2
            AND json_extract(r.request_json,'$.agent_mode')!='subagent' ORDER BY e.id")?;
        let mut runs = Vec::new();
        for row in stmt.query_map(params![session, start], run_from_row)? {
            let run = row?;
            if run.result.is_none() {
                if active == Some(run.id.as_str()) && run.status == "running" {
                    runs.push(run);
                }
                break;
            }
            runs.push(run);
        }
        if start != 0 && runs.is_empty() {
            return Err(StoreError::InvalidJournalEntry(
                "checkpoint outside completed history".into(),
            ));
        }
        // turn_count includes the source turn of the last summary, which
        // overlaps the retained window. Only count subsequent completed roots.
        let prior = if start == 0 {
            0
        } else if let Some(n) = checkpoint.and_then(|cp| {
            let anchor = runs
                .iter()
                .position(|r| r.request.external_turn_id == cp.turn_id)?;
            cp.turn_count.checked_sub(anchor + 1)
        }) {
            n
        } else {
            // Manually saved checkpoints may lack a source turn or count.
            tx.query_row(
                "SELECT count(*) FROM event_journal e JOIN runs r ON r.id=e.run_id
                WHERE e.session_id=?1 AND e.run_seq=1 AND e.id<?2
                AND json_extract(r.request_json,'$.agent_mode')!='subagent'",
                params![session, start],
                |row| row.get(0),
            )?
        };
        let count = prior
            .checked_add(runs.len())
            .ok_or_else(|| StoreError::InvalidJournalEntry("invalid checkpoint count".into()))?;
        Ok((count, runs))
    }

    pub fn replay_run_ids(
        &self,
        session: &str,
        from_turn: &str,
        through_run: &str,
    ) -> Result<Vec<String>, StoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let start = Self::turn_position(&tx, session, from_turn)?
            .ok_or_else(|| StoreError::InvalidJournalEntry("missing checkpoint cursor".into()))?;
        let mut stmt = tx.prepare(
            "SELECT e.run_id FROM event_journal e JOIN runs r ON r.id=e.run_id
            WHERE e.session_id=?1 AND e.run_seq=1 AND e.id BETWEEN ?2 AND
              (SELECT id FROM event_journal WHERE run_id=?3 AND run_seq=1)
            AND json_extract(r.request_json,'$.agent_mode')!='subagent' ORDER BY e.id",
        )?;
        let ids = stmt
            .query_map(params![session, start, through_run], |row| row.get(0))?
            .collect::<Result<Vec<String>, _>>()?;
        if ids.last().map(String::as_str) != Some(through_run) {
            return Err(StoreError::InvalidJournalEntry(
                "checkpoint outside history prefix or missing anchor".into(),
            ));
        }
        Ok(ids)
    }

    pub fn session_runs(&self, session_id: &str) -> Result<Vec<RunRecord>, StoreError> {
        Ok(self
            .runs_in_session(session_id)?
            .into_iter()
            .filter(|r| r.request.agent_mode != "subagent")
            .collect())
    }
    pub fn runs_in_session(&self, session_id: &str) -> Result<Vec<RunRecord>, StoreError> {
        let conn = self.conn();
        let mut stmt=conn.prepare("SELECT id,command_id,request_json,status,result_json,created_at,updated_at,provider_snapshot_json,model_profile_json FROM runs WHERE json_extract(request_json,'$.external_session_id')=?1 ORDER BY COALESCE((SELECT e.id FROM event_journal e WHERE e.run_id=runs.id AND e.run_seq=1),9223372036854775807),created_at,id")?;
        let rows = stmt.query_map([session_id], run_from_row)?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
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

    /// Approval ids asked in this run's journal that never got a decision.
    pub fn open_approvals(&self, run_id: &str) -> Result<Vec<String>, StoreError> {
        let events = self.journal(run_id, 0)?;
        Ok(unanswered(
            &events,
            ("permission.ask", "approvalId"),
            |event| {
                (event.kind == "permission.decided")
                    .then(|| event.payload["approvalId"].as_str())
                    .flatten()
            },
        ))
    }

    /// ask_user call ids that are still waiting for an answer.
    pub fn open_questions(&self, run_id: &str) -> Result<Vec<String>, StoreError> {
        let events = self.journal(run_id, 0)?;
        Ok(unanswered(
            &events,
            ("ask_user.pending", "callId"),
            |event| match event.kind.as_str() {
                "tool_result" => event.payload["call_id"].as_str(),
                "ask_user.expired" => event.payload["callId"].as_str(),
                _ => None,
            },
        ))
    }

    /// What an unfinished run is blocked on: the oldest undecided approval,
    /// else the oldest unanswered ask_user.
    pub fn waiting_for(&self, run_id: &str) -> Result<Option<RunWaiting>, StoreError> {
        if let Some(approval_id) = self.open_approvals(run_id)?.into_iter().next() {
            return Ok(Some(RunWaiting::Approval { approval_id }));
        }
        Ok(self
            .open_questions(run_id)?
            .into_iter()
            .next()
            .map(|call_id| RunWaiting::Input { call_id }))
    }

    pub fn accept_run(
        &self,
        run: &RunRecord,
        initial: Vec<NewJournalEntry>,
    ) -> Result<RunRecord, StoreError> {
        Ok(self.admit(run, initial, None, false, None)?.0)
    }

    /// Admission consumes the queued command and reserves the first lease
    /// before any scheduler can observe the run.
    pub fn admit(
        &self,
        run: &RunRecord,
        initial: Vec<NewJournalEntry>,
        owner: Option<(&str, u64)>,
        project: bool,
        inbox_id: Option<&str>,
    ) -> Result<(RunRecord, Option<RunLease>), StoreError> {
        self.admit_linked(run, initial, owner, project, inbox_id, None)
    }
    pub fn admit_linked(
        &self,
        run: &RunRecord,
        initial: Vec<NewJournalEntry>,
        owner: Option<(&str, u64)>,
        project: bool,
        inbox_id: Option<&str>,
        parent: Option<Delegation<'_>>,
    ) -> Result<(RunRecord, Option<RunLease>), StoreError> {
        let request_json = serde_json::to_string(&run.request)?;
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let existing = run_by_column(&tx, "command_id", &run.command_id)?;
        if let Some(existing) = existing {
            if serde_json::to_string(&existing.request)? != request_json {
                return Err(StoreError::CommandConflict(run.command_id.clone()));
            }
            return Ok((existing, None));
        }
        session_lifecycle::check_session_admission(
            &tx,
            &run.request.external_session_id,
            run.request.agent_mode == "subagent",
        )?;
        tx.execute(
            "INSERT INTO runs(id,command_id,request_json,status,result_json,created_at,updated_at,provider_snapshot_json,model_profile_json) VALUES (?1,?2,?3,?4,NULL,?5,?6,?7,?8)",
            params![run.id,run.command_id,request_json,run.status,run.created_at,run.updated_at,run.provider_snapshot.as_ref().map(serde_json::to_string).transpose()?, serde_json::to_string(&run.model_profile)?],
        )?;
        if run.request.agent_mode!="subagent" && !run.request.external_session_id.is_empty() && tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM runs WHERE id<>?1 AND json_extract(request_json,'$.external_session_id')=?2 AND json_extract(request_json,'$.agent_mode')!='subagent' AND result_json IS NULL)",
            params![run.id,run.request.external_session_id],|r|r.get::<_,bool>(0))?{
            return Err(StoreError::CommandConflict(format!("active session {}",run.request.external_session_id)))
        }
        if let Some(id) = inbox_id {
            let changed=tx.execute("DELETE FROM inbox WHERE id=?1 AND session_id=?2 AND status='queued' AND content=?3 AND attachments_json=?4",params![id,run.request.external_session_id,run.request.goal,serde_json::to_string(&run.request.attachments)?])?;
            if changed != 1 {
                return Err(StoreError::CommandConflict(run.command_id.clone()));
            }
        }
        if let Some(parent) = parent {
            delegations::bind(&tx, run, parent)?;
        }
        if project {
            tx.execute("INSERT INTO projection_queue VALUES(?1)", [&run.id])?;
        }
        for entry in initial {
            insert_journal_tx(&tx, run, entry)?;
        }
        let lease = if let Some((owner_id, until)) = owner {
            tx.execute(
                "UPDATE runs SET owner_id=?2, lease_until=?3, attempt=1 WHERE id=?1",
                params![run.id, owner_id, until],
            )?;
            insert_journal_tx(
                &tx,
                run,
                NewJournalEntry {
                    kind: "run.attempt".into(),
                    payload: serde_json::json!({"attempt":1,"ownerId":owner_id}),
                    model: false,
                    timeline: false,
                },
            )?;
            Some(RunLease {
                owner_id: owner_id.to_owned(),
                lease_until: Some(until),
                attempt: 1,
            })
        } else {
            None
        };
        tx.commit()?;
        Ok((run.clone(), lease))
    }
    pub fn get(&self, run_id: &str) -> Result<RunRecord, StoreError> {
        let conn = self.conn();
        run_by_column(&conn, "id", run_id)?.ok_or_else(|| StoreError::NotFound(run_id.into()))
    }
    pub fn get_by_command(&self, command_id: &str) -> Result<Option<RunRecord>, StoreError> {
        let conn = self.conn();
        run_by_column(&conn, "command_id", command_id)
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
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        check_fence(&tx, run_id)?;
        if entries
            .iter()
            .any(|e| matches!(e.kind.as_str(), "step.started" | "tool.intent"))
            && tx.query_row("SELECT status FROM runs WHERE id=?1", [run_id], |r| {
                r.get::<_, String>(0)
            })? == "cancelling"
        {
            return Err(StoreError::LeaseLost(run_id.into()));
        }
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
            entry_id: entry.id,
            run_id: entry.run_id,
            ordinal: entry.model_ordinal.unwrap_or_default(),
            kind: entry.kind,
            data: entry.payload,
        })
    }

    pub fn journal(&self, run_id: &str, after: u64) -> Result<Vec<JournalEntry>, StoreError> {
        let conn = self.conn();
        let mut statement = conn.prepare(
            "SELECT id,session_id,run_id,run_seq,model_ordinal,type,schema_version,flags,payload_json,created_at FROM journal_contents WHERE run_id = ?1 AND run_seq > ?2 AND flags & ?3 != 0 ORDER BY run_seq",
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
            "SELECT id,session_id,run_id,run_seq,model_ordinal,type,schema_version,flags,payload_json,created_at FROM journal_contents WHERE id=?1",
            [id],
            journal_entry_from_row,
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn model_history(&self, run_id: &str) -> Result<Vec<ModelHistoryEntry>, StoreError> {
        self.model_history_from(run_id, 0)
    }

    pub fn model_history_from(
        &self,
        run_id: &str,
        ordinal: u64,
    ) -> Result<Vec<ModelHistoryEntry>, StoreError> {
        let conn = self.conn();
        let mut statement = conn.prepare(
            "SELECT run_id,model_ordinal,type,payload_json,id FROM journal_contents WHERE run_id = ?1 AND model_ordinal>=?3 AND flags & ?2 != 0 AND type IN ('user','assistant','tool_call','tool_result') ORDER BY model_ordinal",
        )?;
        let rows = statement.query_map(params![run_id, JOURNAL_MODEL, ordinal], |row| {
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
                entry_id: row.get(4)?,
                run_id: row.get(0)?,
                ordinal: row.get(1)?,
                kind: row.get(2)?,
                data,
            })
        })?;
        let entries = rows.collect::<Result<Vec<_>, _>>()?;
        if ordinal != 0
            && !entries
                .first()
                .is_some_and(|e| e.ordinal == ordinal && e.kind != "tool_result")
        {
            return Err(StoreError::InvalidJournalEntry(
                "checkpoint must start at an existing message block".into(),
            ));
        }
        Ok(entries)
    }

    pub fn timeline_entries(&self, query: &TimelineQuery) -> Result<Vec<JournalEntry>, StoreError> {
        let limit = query.limit.clamp(1, 500);
        let conn = self.conn();
        let run_filter = query.run_id.as_deref().unwrap_or_default();
        let (sql, ascending) = if query.before.is_some() {
            ("SELECT id,session_id,run_id,run_seq,model_ordinal,type,schema_version,flags,payload_json,created_at FROM journal_contents WHERE session_id=?1 AND flags & ?2 != 0 AND (?3='' OR run_id=?3) AND id<?4 ORDER BY id DESC LIMIT ?5", false)
        } else if query.after.is_some() {
            ("SELECT id,session_id,run_id,run_seq,model_ordinal,type,schema_version,flags,payload_json,created_at FROM journal_contents WHERE session_id=?1 AND flags & ?2 != 0 AND (?3='' OR run_id=?3) AND id>?4 ORDER BY id ASC LIMIT ?5", true)
        } else {
            ("SELECT id,session_id,run_id,run_seq,model_ordinal,type,schema_version,flags,payload_json,created_at FROM journal_contents WHERE session_id=?1 AND flags & ?2 != 0 AND (?3='' OR run_id=?3) ORDER BY id DESC LIMIT ?4", false)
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
        // Keep the +1 probe entry: callers such as EmbeddedAgent::timeline
        // detect further pages from the extra row and truncate themselves.
        // Truncating here hid the probe, so has_newer was always false and
        // paginated readers (turn exports) stopped at the first 500 events.
        Ok(entries)
    }

    pub fn journal_by_kind(&self, kind: &str) -> Result<Vec<JournalEntry>, StoreError> {
        let conn = self.conn();
        let mut statement = conn.prepare(
            "SELECT id,session_id,run_id,run_seq,model_ordinal,type,schema_version,flags,payload_json,created_at FROM journal_contents WHERE type=?1 AND flags & ?2 != 0 ORDER BY id",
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
        if checkpoint.session_id != run.request.external_session_id {
            return Ok(false);
        }
        let data_json = serde_json::to_string(checkpoint)?;
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if run.result.is_none() {
            check_fence(&tx, run_id)?;
            let running: bool = tx.query_row(
                "SELECT status='running' AND result_json IS NULL FROM runs WHERE id=?1",
                [run_id],
                |row| row.get(0),
            )?;
            if !running {
                return Ok(false);
            }
        }
        // External turn IDs are opaque. Compare the same first-event cursor as forks.
        let position = |turn: &str| Self::turn_position(&tx, &checkpoint.session_id, turn);
        let Some(next) = position(&checkpoint.retain_from_turn_id)? else {
            return Ok(false);
        };
        if checkpoint.retain_from_ordinal!=0 && !tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM event_journal anchor JOIN event_journal entry ON entry.run_id=anchor.run_id
             WHERE anchor.id=?1 AND entry.model_ordinal=?2 AND entry.flags & ?3 != 0
             AND entry.type IN ('user','assistant','tool_call'))",
            params![next,checkpoint.retain_from_ordinal,JOURNAL_MODEL],|r|r.get::<_,bool>(0))?{
            return Ok(false);
        }
        if let Some(old) = expected {
            let Some(prior) = position(&old.retain_from_turn_id)? else {
                return Ok(false);
            };
            if (next, checkpoint.retain_from_ordinal) < (prior, old.retain_from_ordinal) {
                return Ok(false);
            }
        }
        if !compaction_jobs::commit_job(&tx, &checkpoint.session_id, run_id)? {
            return Ok(false);
        }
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
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        session_lifecycle::mark_deletion(&tx, session_id)?;
        purge_session(&tx, session_id)?;
        tx.commit()?;
        drop(conn);
        self.collect_unreferenced()?;
        self.complete_session_deletion(session_id)
    }

    pub fn purge_deleting_session(&self, session_id: &str) -> Result<(), StoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let pending: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM session_lifecycle WHERE session_id=?1 AND deleting=1)",
            [session_id],
            |row| row.get(0),
        )?;
        if pending {
            purge_session(&tx, session_id)?;
        }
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
            "SELECT e.id,e.session_id,e.run_id,e.run_seq,e.model_ordinal,e.type,e.schema_version,e.flags,e.payload_json,e.created_at FROM journal_outbox o JOIN journal_contents e ON e.id=o.journal_id WHERE o.published_at IS NULL ORDER BY e.run_id,e.run_seq LIMIT ?1",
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
    /// Run id for either a run id or an external (product) turn id.
    pub fn run_id_for_turn(&self, turn_id: &str) -> Result<Option<String>, StoreError> {
        if let Ok(run) = self.get(turn_id) {
            return Ok(Some(run.id));
        }
        Ok(self
            .list_runs()?
            .into_iter()
            .find(|run| run.request.external_turn_id == turn_id)
            .map(|run| run.id))
    }
}
fn purge_session(tx: &Connection, session_id: &str) -> Result<(), StoreError> {
    let ids = {
        let mut stmt = tx.prepare(
            "SELECT id FROM runs WHERE json_extract(request_json,'$.external_session_id')=?1",
        )?;
        let rows = stmt.query_map([session_id], |r| r.get::<_, String>(0))?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    tx.execute(
        "DELETE FROM session_forks WHERE target_session=?1",
        [session_id],
    )?;
    tx.execute("DELETE FROM inbox WHERE session_id=?1", [session_id])?;
    for id in ids {
        tx.execute("DELETE FROM journal_outbox WHERE run_id=?1", [&id])?;
        tx.execute("DELETE FROM event_journal WHERE run_id=?1", [&id])?;
        tx.execute("DELETE FROM runs WHERE id=?1", [&id])?;
    }
    tx.execute(
        "DELETE FROM compaction_checkpoints WHERE session_id=?1",
        [session_id],
    )?;
    Ok(())
}

fn unanswered<'a>(
    events: &'a [JournalEntry],
    (ask_kind, ask_key): (&str, &str),
    answer: impl Fn(&'a JournalEntry) -> Option<&'a str>,
) -> Vec<String> {
    let answered: std::collections::BTreeSet<&str> = events.iter().filter_map(answer).collect();
    events
        .iter()
        .filter(|event| event.kind == ask_kind)
        .filter_map(|event| event.payload[ask_key].as_str())
        .filter(|id| !id.is_empty() && !answered.contains(id))
        .map(str::to_owned)
        .collect()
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
    durable::advance(tx, run, &entry, run_seq)?;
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

    #[test]
    fn timeline_pages_keep_the_probe_entry_beyond_500() {
        let store = SqliteRunStore::in_memory().unwrap();
        let mut record = run("cmd-page");
        record.request.external_session_id = "session-page".into();
        store.create_run(&record).unwrap();
        for index in 0..505 {
            store
                .append_journal(
                    "run-1",
                    "step.started",
                    json!({"index": index}),
                    false,
                    true,
                )
                .unwrap();
        }
        let query = |after: u64| TimelineQuery {
            session_id: "session-page".into(),
            after: Some(after),
            before: None,
            limit: 500,
            run_id: None,
        };
        let first = store.timeline_entries(&query(0)).unwrap();
        assert_eq!(first.len(), 501, "500 rows plus the has-newer probe");
        let rest = store.timeline_entries(&query(first[499].id)).unwrap();
        assert_eq!(rest.len(), 5, "second page carries the remaining rows");
    }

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
    fn journal_tells_which_approvals_and_questions_are_still_open() {
        let store = SqliteRunStore::in_memory().unwrap();
        store.create_run(&run("cmd-wait")).unwrap();
        assert_eq!(store.waiting_for("run-1").unwrap(), None);
        for (kind, payload) in [
            ("permission.ask", json!({"approvalId":"a1"})),
            ("permission.ask", json!({"approvalId":"a2"})),
            ("permission.decided", json!({"approvalId":"a1"})),
            ("ask_user.pending", json!({"callId":"ask-1"})),
            ("ask_user.pending", json!({"callId":"ask-2"})),
            ("ask_user.expired", json!({"callId":"ask-2"})),
        ] {
            store.append_ui_event("run-1", kind, &payload).unwrap();
        }
        assert_eq!(store.open_approvals("run-1").unwrap(), vec!["a2"]);
        assert_eq!(store.open_questions("run-1").unwrap(), vec!["ask-1"]);
        assert_eq!(
            store.waiting_for("run-1").unwrap(),
            Some(RunWaiting::Approval {
                approval_id: "a2".into()
            })
        );
        store
            .append_ui_event("run-1", "permission.decided", &json!({"approvalId":"a2"}))
            .unwrap();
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
        let events = store.journal("run-1", 0).unwrap();
        assert_eq!(
            events.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(),
            ["report", "turn.ended", "session.completed"]
        );
        assert!(store.journal("run-1", 3).unwrap().is_empty());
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
            retain_from_ordinal: 2,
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
        // A pending run must not publish. Only a running owner or a
        // completed turn may advance the checkpoint.
        assert!(!store
            .finalize_checkpoint("run-1", &newer, Some(&original), json!({}))
            .unwrap());
        assert!(store.mark_running("run-1").unwrap());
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
    fn product_turn_ids_resolve_to_run_ids() {
        let store = SqliteRunStore::in_memory().unwrap();
        let mut child = run("child-command");
        child.id = "run-child-1".into();
        child.request.external_turn_id = "turn-child-1".into();
        store.create_run(&child).unwrap();
        let resolve = |id| store.run_id_for_turn(id).unwrap();
        assert_eq!(resolve("turn-child-1").as_deref(), Some("run-child-1"));
        assert_eq!(resolve("run-child-1").as_deref(), Some("run-child-1"));
        assert_eq!(resolve("missing"), None);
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

#[cfg(test)]
mod durable_tests;
