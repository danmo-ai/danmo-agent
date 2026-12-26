use super::*;

#[derive(Debug, Default)]
pub struct SessionLifecycle {
    pub archived_at: Option<String>,
    pub deleting_or_deleted: bool,
}

fn lifecycle_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionLifecycle> {
    Ok(SessionLifecycle {
        archived_at: row.get(0)?,
        deleting_or_deleted: row.get(1)?,
    })
}

pub(super) fn lifecycle(conn: &Connection, session: &str) -> Result<SessionLifecycle, StoreError> {
    Ok(conn
        .query_row(
            "SELECT archived_at,deleting OR deleted FROM session_lifecycle WHERE session_id=?1",
            [session],
            lifecycle_from_row,
        )
        .optional()?
        .unwrap_or_default())
}

pub(super) fn check_session_admission(
    conn: &Connection,
    session: &str,
    is_child: bool,
) -> Result<(), StoreError> {
    let state = lifecycle(conn, session)?;
    if state.deleting_or_deleted {
        return Err(StoreError::SessionUnavailable(format!(
            "session {session} is being deleted or has been deleted"
        )));
    }
    if !is_child && state.archived_at.is_some() {
        return Err(StoreError::SessionUnavailable(format!(
            "session {session} is archived"
        )));
    }
    Ok(())
}

pub(super) fn mark_deletion(tx: &Connection, session: &str) -> Result<(), StoreError> {
    let active = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM runs WHERE json_extract(request_json,'$.external_session_id')=?1 AND result_json IS NULL)",
        [session], |r| r.get::<_, bool>(0),
    )?;
    if active {
        return Err(StoreError::SessionUnavailable(format!(
            "session {session} has unfinished runs"
        )));
    }
    tx.execute(
        "INSERT INTO session_lifecycle(session_id,deleting) VALUES (?1,1)
         ON CONFLICT(session_id) DO UPDATE SET deleting=1 WHERE deleted=0",
        [session],
    )?;
    Ok(())
}

impl SqliteRunStore {
    pub fn session_lifecycle(&self, session: &str) -> Result<SessionLifecycle, StoreError> {
        lifecycle(&self.conn(), session)
    }

    pub fn session_lifecycles(
        &self,
        sessions: &[&str],
    ) -> Result<std::collections::HashMap<String, SessionLifecycle>, StoreError> {
        let conn = self.conn();
        let mut stmt = conn
            .prepare("SELECT archived_at,deleting OR deleted,session_id FROM session_lifecycle WHERE session_id IN (SELECT value FROM json_each(?1))")?;
        let rows = stmt.query_map([serde_json::to_string(sessions)?], |row| {
            Ok((row.get(2)?, lifecycle_from_row(row)?))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn set_session_archived(&self, session: &str, at: Option<&str>) -> Result<(), StoreError> {
        let conn = self.conn();
        let changed = conn.execute(
            "INSERT INTO session_lifecycle(session_id,archived_at) VALUES (?1,?2)
             ON CONFLICT(session_id) DO UPDATE SET archived_at=CASE WHEN excluded.archived_at IS NULL
                 THEN NULL ELSE coalesce(archived_at,excluded.archived_at) END
             WHERE deleting=0 AND deleted=0",
            params![session, at],
        )?;
        if changed == 0 {
            return Err(StoreError::SessionUnavailable(format!(
                "session {session} has been deleted"
            )));
        }
        Ok(())
    }

    pub fn begin_session_deletion(&self, session: &str) -> Result<(), StoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        mark_deletion(&tx, session)?;
        tx.commit()?;
        Ok(())
    }

    pub fn pending_session_deletions(&self) -> Result<Vec<String>, StoreError> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT session_id FROM session_lifecycle WHERE deleting=1")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn complete_session_deletion(&self, session: &str) -> Result<(), StoreError> {
        self.conn().execute(
            "UPDATE session_lifecycle SET deleting=0,archived_at=NULL,deleted=1
             WHERE session_id=?1 AND deleting=1",
            [session],
        )?;
        Ok(())
    }
}
