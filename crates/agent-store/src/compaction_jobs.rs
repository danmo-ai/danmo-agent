use super::*;

#[derive(Clone, Debug)]
pub struct CompactionJob {
    pub session_id: String,
    pub run_id: String,
    token: String,
}

tokio::task_local! { static JOB: CompactionJob; }

impl CompactionJob {
    pub async fn scope<F: std::future::Future>(&self, f: F) -> F::Output {
        JOB.scope(self.clone(), f).await
    }
}

// The lease and source run must still match inside the checkpoint transaction.
// A newer turn may have replaced this job while the provider was responding.
pub(super) fn commit_job(tx: &Connection, session: &str, run: &str) -> Result<bool, StoreError> {
    JOB.try_with(|job| {
        if job.run_id != run || job.session_id != session {
            return Ok(false);
        }
        Ok(tx.execute(
            "DELETE FROM compaction_jobs
            WHERE session_id=?1 AND run_id=?2 AND token=?3 AND available_at>?4",
            params![session, run, job.token, now_millis()],
        )? == 1)
    })
    .unwrap_or(Ok(true))
}

impl SqliteRunStore {
    pub fn due_compactions(&self) -> Result<Vec<String>, StoreError> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT session_id FROM compaction_jobs
            WHERE failures<3 AND available_at<=?1
              AND NOT EXISTS(SELECT 1 FROM session_lifecycle l WHERE l.session_id=compaction_jobs.session_id
                             AND (l.archived_at IS NOT NULL OR l.deleting OR l.deleted))
            ORDER BY available_at,session_id LIMIT 16",
        )?;
        let rows = stmt.query_map([now_millis()], |row| row.get(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn claim_compaction(&self, session: &str) -> Result<Option<CompactionJob>, StoreError> {
        Ok(self
            .conn()
            .query_row(
                "UPDATE compaction_jobs
            SET token=hex(randomblob(16)),available_at=?2+180000
            WHERE session_id=?1 AND failures<3 AND available_at<=?2
              AND NOT EXISTS(SELECT 1 FROM session_lifecycle l WHERE l.session_id=?1
                             AND (l.archived_at IS NOT NULL OR l.deleting OR l.deleted))
            RETURNING run_id,token",
                params![session, now_millis()],
                |row| {
                    Ok(CompactionJob {
                        session_id: session.into(),
                        run_id: row.get(0)?,
                        token: row.get(1)?,
                    })
                },
            )
            .optional()?)
    }

    /// No summary needed, or the attempt failed. A successful checkpoint
    /// has already consumed its matching token in finalize_checkpoint.
    pub fn finish_compaction(&self, job: &CompactionJob, retry: bool) -> Result<(), StoreError> {
        if retry {
            self.conn().execute(
                "UPDATE compaction_jobs SET token=NULL,
                available_at=?3+min(300000,5000 << min(failures,6)), failures=failures+1
                WHERE session_id=?1 AND token=?2",
                params![job.session_id, job.token, now_millis()],
            )?;
        } else {
            self.conn().execute(
                "DELETE FROM compaction_jobs WHERE session_id=?1 AND token=?2",
                params![job.session_id, job.token],
            )?;
        }
        Ok(())
    }
}
