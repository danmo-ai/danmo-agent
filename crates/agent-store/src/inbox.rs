use super::*;
use agent_core::AgentAttachment;
use serde::{Deserialize, Serialize};
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ProductPendingMessage {
    pub id: String,
    pub session_id: String,
    pub content: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<AgentAttachment>,
    pub position: i64,
    pub status: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub agent_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub model_id: String,
    pub created_at: String,
    pub updated_at: String,
}

impl SqliteRunStore {
    pub fn create_pending(&self, message: &ProductPendingMessage) -> Result<(), StoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        session_lifecycle::check_session_admission(&tx, &message.session_id, false)?;
        tx.execute(
            "INSERT INTO inbox(id, session_id, content, attachments_json, position, status, agent_id, model_id, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                message.id,
                message.session_id,
                message.content,
                serde_json::to_string(&message.attachments)?,
                message.position,
                message.status,
                message.agent_id,
                message.model_id,
                message.created_at,
                message.updated_at
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn pending(&self, id: &str) -> Result<ProductPendingMessage, StoreError> {
        self.conn()
            .query_row(
                "SELECT id, session_id, content, attachments_json, position, status, agent_id, model_id, created_at, updated_at FROM inbox WHERE id = ?1",
                [id],
                pending_from_row,
            )
            .optional()?
            .ok_or_else(|| StoreError::NotFound(format!("pending message {id}")))
    }

    pub fn list_pending(&self, session_id: &str) -> Result<Vec<ProductPendingMessage>, StoreError> {
        let conn = self.conn();
        let mut statement = conn.prepare(
            "SELECT id, session_id, content, attachments_json, position, status, agent_id, model_id, created_at, updated_at FROM inbox WHERE session_id = ?1 AND status IN ('queued', 'steering') ORDER BY position, created_at",
        )?;
        let rows = statement.query_map([session_id], pending_from_row)?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn update_pending(&self, message: &ProductPendingMessage) -> Result<(), StoreError> {
        self.conn().execute(
            "UPDATE inbox SET content = ?2, attachments_json = ?3, position = ?4, status = ?5, agent_id = ?6, model_id = ?7, updated_at = ?8 WHERE id = ?1",
            params![
                message.id,
                message.content,
                serde_json::to_string(&message.attachments)?,
                message.position,
                message.status,
                message.agent_id,
                message.model_id,
                message.updated_at
            ],
        )?;
        Ok(())
    }

    pub fn delete_pending(&self, id: &str) -> Result<(), StoreError> {
        self.conn()
            .execute("DELETE FROM inbox WHERE id = ?1", [id])?;
        Ok(())
    }

    pub fn clear_pending(&self, session_id: &str) -> Result<(), StoreError> {
        self.conn().execute(
            "DELETE FROM inbox WHERE session_id = ?1 AND status IN ('queued', 'steering')",
            [session_id],
        )?;
        Ok(())
    }

    pub fn reorder_pending(&self, session_id: &str, ids: &[String]) -> Result<(), StoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        for (index, id) in ids.iter().enumerate() {
            tx.execute(
                "UPDATE inbox SET position = ?3, updated_at = ?4 WHERE id = ?1 AND session_id = ?2 AND status IN ('queued', 'steering')",
                params![id, session_id, index as i64 + 1, now_millis().to_string()],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn pending_front(
        &self,
        session_id: &str,
    ) -> Result<Option<ProductPendingMessage>, StoreError> {
        Ok(self.conn().query_row("SELECT id,session_id,content,attachments_json,position,status,agent_id,model_id,created_at,updated_at FROM inbox WHERE session_id=?1 AND status='queued' ORDER BY position,created_at LIMIT 1",[session_id],pending_from_row).optional()?)
    }
    pub fn consume_steers(&self, id: &str) -> Result<Vec<ProductPendingMessage>, StoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        check_fence(&tx, id)?;
        let run = run_by_column(&tx, "id", id)?.ok_or_else(|| StoreError::NotFound(id.into()))?;
        if run.request.agent_mode == "subagent" {
            return Ok(vec![]);
        }
        let session_id = &run.request.external_session_id;
        if session_lifecycle::lifecycle(&tx, session_id)?
            .archived_at
            .is_some()
        {
            return Ok(vec![]);
        }
        let messages = {
            let mut statement = tx.prepare(
                "SELECT id, session_id, content, attachments_json, position, status, agent_id, model_id, created_at, updated_at FROM inbox WHERE session_id = ?1 AND status = 'steering' ORDER BY position, created_at",
            )?;
            let rows = statement.query_map([session_id], pending_from_row)?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        for m in &messages {
            let attachments:Vec<_>=m.attachments.iter().map(|a|serde_json::json!({"type":a.kind,"mimeType":a.mime_type,"name":a.name,"dataUrl":format!("data:{};base64,{}",a.mime_type,a.data)})).collect();
            insert_journal_tx(
                &tx,
                &run,
                NewJournalEntry::model(
                    "user",
                    serde_json::json!({"submissionId":m.id,"content":m.content,"attachments":m.attachments,"presentation":{"content":m.content,"attachments":attachments}}),
                    true,
                ),
            )?;
        }
        if !messages.is_empty() {
            tx.execute(
                "DELETE FROM inbox WHERE session_id = ?1 AND status = 'steering'",
                [session_id],
            )?;
        }
        tx.commit()?;
        Ok(messages)
    }

    pub fn demote_steering(&self, session_id: &str) -> Result<(), StoreError> {
        self.conn().execute(
            "UPDATE inbox SET status = 'queued', updated_at = ?2 WHERE session_id = ?1 AND status = 'steering'",
            params![session_id, now_millis().to_string()],
        )?;
        Ok(())
    }
}

pub fn pending_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ProductPendingMessage> {
    let attachments: String = row.get(3)?;
    Ok(ProductPendingMessage {
        id: row.get(0)?,
        session_id: row.get(1)?,
        content: row.get(2)?,
        attachments: serde_json::from_str(&attachments).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                3,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?,
        position: row.get(4)?,
        status: row.get(5)?,
        agent_id: row.get(6)?,
        model_id: row.get(7)?,
        created_at: row.get(8)?,
        updated_at: row.get(9)?,
    })
}
