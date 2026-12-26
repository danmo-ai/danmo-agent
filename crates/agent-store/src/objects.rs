//! Immutable objects are published before their references. Digests never
//! come from path components supplied by a client. Reads require a run grant.
use super::*;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{fs, io::Write};

pub(super) fn digest(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

impl SqliteRunStore {
    pub fn record_request(
        &self,
        run: &str,
        bytes: &[u8],
        tokens: u64,
        messages: &[impl serde::Serialize],
    ) -> Result<(), StoreError> {
        // The fingerprint describes the exact projected request without
        // duplicating the system prompt, credentials or attached media.
        let hashes = messages
            .iter()
            .map(|m| serde_json::to_vec(m).map(|b| digest(&b)))
            .collect::<Result<Vec<_>, _>>()?;
        self.append_journal(
            run,
            "model.request",
            json!({"sha256":digest(bytes),"estimatedTokens":tokens,"messages":messages.len(),"messageDigests":hashes}),
            false,
            false,
        )?;
        Ok(())
    }
    pub fn put_object(&self, run: &str, data: &[u8]) -> Result<String, StoreError> {
        let id = digest(data);
        if let Some(root) = &self.root {
            let dir = root.join("objects").join(&id[..2]);
            fs::create_dir_all(&dir)?;
            let dest = dir.join(&id);
            if !dest.exists() {
                let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
                tmp.write_all(data)?;
                tmp.as_file().sync_all()?;
                if let Err(e) = tmp.persist_noclobber(&dest) {
                    if e.error.kind() != std::io::ErrorKind::AlreadyExists {
                        return Err(e.error.into());
                    }
                }
                #[cfg(unix)]
                fs::File::open(&dir)?.sync_all()?;
            }
            if digest(&fs::read(dest)?) != id {
                return Err(StoreError::InvalidJournalEntry(
                    "object checksum mismatch".into(),
                ));
            }
        }
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        check_fence(&tx, run)?;
        // An orphan sweep may have removed an identical, previously orphaned
        // object between publication and obtaining the database writer lock.
        if let Some(root) = &self.root {
            fs::metadata(root.join("objects").join(&id[..2]).join(&id))?;
        }
        tx.execute(
            "INSERT OR IGNORE INTO objects VALUES(?1,?2,?3)",
            params![id, data.len(), self.root.is_none().then_some(data)],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO object_refs VALUES(?1,?2)",
            params![run, id],
        )?;
        tx.commit()?;
        Ok(id)
    }
    pub fn read_object(&self, run: &str, id: &str) -> Result<Vec<u8>, StoreError> {
        if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(StoreError::InvalidJournalEntry("invalid object id".into()));
        }
        let inline=self.conn().query_row("SELECT inline_data FROM objects JOIN object_refs USING(digest) WHERE run_id=?1 AND digest=?2",params![run,id],|r|r.get::<_,Option<Vec<u8>>>(0))?;
        let data = match inline {
            Some(bytes) => bytes,
            None => fs::read(
                self.root
                    .as_ref()
                    .ok_or_else(|| StoreError::NotFound(id.into()))?
                    .join("objects")
                    .join(&id[..2])
                    .join(id),
            )?,
        };
        if digest(&data) != id {
            return Err(StoreError::InvalidJournalEntry("corrupt object".into()));
        }
        Ok(data)
    }

    // A portable snapshot never includes provider credentials, runtime
    // environment or executable run definitions. Exported events are facts.
    pub fn export_session(&self, session: &str) -> Result<Vec<u8>, StoreError> {
        use base64::{engine::general_purpose::STANDARD, Engine};
        let mut out = Vec::new();
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let mut line = |value: Value| -> Result<(), StoreError> {
            serde_json::to_writer(&mut out, &value)?;
            out.push(b'\n');
            Ok(())
        };
        let mut stmt=tx.prepare("SELECT id FROM runs WHERE json_extract(request_json,'$.external_session_id')=?1 AND coalesce(json_extract(request_json,'$.agent_mode'),'')!='subagent' ORDER BY id")?;
        let roots = stmt
            .query_map([session], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        line(json!({"type":"manifest","version":1,"sessionId":session,"roots":roots}))?;
        {
            let mut stmt=tx.prepare("SELECT id,session_id,run_id,run_seq,model_ordinal,type,schema_version,flags,payload_json,created_at FROM journal_contents WHERE session_id=?1 ORDER BY id")?;
            for event in stmt.query_map([session], journal_entry_from_row)? {
                line(json!({"type":"event","entry":event?}))?;
            }
            let mut objects=tx.prepare("SELECT DISTINCT digest,inline_data FROM objects JOIN object_refs USING(digest) JOIN runs ON runs.id=object_refs.run_id WHERE json_extract(request_json,'$.external_session_id')=?1 ORDER BY digest")?;
            let mut rows = objects.query([session])?;
            while let Some(row) = rows.next()? {
                let id: String = row.get(0)?;
                let bytes = match row.get::<_, Option<Vec<u8>>>(1)? {
                    Some(data) => data,
                    None if id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()) => {
                        fs::read(
                            self.root
                                .as_ref()
                                .ok_or_else(|| StoreError::NotFound(id.clone()))?
                                .join("objects")
                                .join(&id[..2])
                                .join(&id),
                        )?
                    }
                    None => return Err(StoreError::InvalidJournalEntry("invalid digest".into())),
                };
                if digest(&bytes) != id {
                    return Err(StoreError::InvalidJournalEntry("corrupt object".into()));
                }
                line(json!({"type":"object","digest":id,"data":STANDARD.encode(bytes)}))?;
            }
            if let Some(cp) = tx
                .query_row(
                    "SELECT data_json FROM compaction_checkpoints WHERE session_id=?1",
                    [session],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
            {
                line(json!({"type":"checkpoint","data":serde_json::from_str::<Value>(&cp)?}))?;
            }
        }
        tx.commit()?;
        Ok(out)
    }
}

fn unlink(path: std::path::PathBuf) -> Result<(), StoreError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

impl SqliteRunStore {
    // Logical deletion commits first. Failures leave only unreferenced rows
    // for the next sweep. Never recursively delete a session directory.
    pub fn collect_unreferenced(&self) -> Result<(), StoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let valid = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
        if let Some(root) = &self.root {
            let mut stmt=tx.prepare("SELECT digest FROM objects WHERE NOT EXISTS(SELECT 1 FROM object_refs WHERE object_refs.digest=objects.digest)")?;
            for id in stmt.query_map([], |r| r.get::<_, String>(0))? {
                let id = id?;
                if valid(&id) {
                    unlink(root.join("objects").join(&id[..2]).join(&id))?;
                }
            }
        }
        tx.execute("DELETE FROM objects WHERE NOT EXISTS(SELECT 1 FROM object_refs WHERE object_refs.digest=objects.digest)",[])?;
        tx.commit()?;
        Ok(())
    }
}
