use super::*;

#[derive(Default)]
pub struct HistoryQuery<'a> {
    pub session: &'a str,
    pub current_turn: &'a str,
    pub turn: &'a str,
    pub query: &'a str,
    pub call_id: &'a str,
    pub before: Option<u64>,
    pub entry: Option<u64>,
    pub arguments_for: &'a str,
}

pub struct HistoryHit {
    pub id: u64,
    pub turn: String,
    pub kind: String,
    pub name: String,
    pub call_id: String,
    pub text: String,
    pub archived: bool,
}

impl SqliteRunStore {
    /// Model-visible text, or an exact completed file mutation's arguments.
    /// Child runs can read their own history only. Root runs never see children.
    pub fn recall_history(&self, q: HistoryQuery<'_>) -> Result<Vec<HistoryHit>, StoreError> {
        if q.session.is_empty()
            || q.current_turn.is_empty()
            || (!q.arguments_for.is_empty() && q.entry.is_none())
        {
            return Ok(vec![]);
        }
        let conn = self.conn();
        let mut stmt=conn.prepare(
            "WITH anchor AS (
                SELECT r.id,e.id AS first,json_extract(r.request_json,'$.agent_mode') AS mode
                FROM runs r JOIN event_journal e ON e.run_id=r.id AND e.run_seq=1
                WHERE json_extract(r.request_json,'$.external_session_id')=?1
                  AND json_extract(r.request_json,'$.external_turn_id')=?2
            ), history AS (
                SELECT j.id,j.run_id,j.type,json_extract(r.request_json,'$.external_turn_id') AS turn,
                    coalesce(json_extract(j.payload_json,'$.name'),'') AS name,
                    coalesce(json_extract(j.payload_json,'$.call_id'),'') AS call_id,
                    coalesce(CASE WHEN ?11!='' THEN j.payload_json
                        WHEN j.type='tool_result' THEN json_extract(j.payload_json,'$.output')
                        ELSE json_extract(j.payload_json,'$.content') END,'') AS body,
                    CASE WHEN j.type='tool_result' THEN json_extract(j.payload_json,'$.outputRef') END AS ref
                FROM anchor a JOIN journal_contents j ON j.session_id=?1
                JOIN runs r ON r.id=j.run_id
                JOIN event_journal first ON first.run_id=r.id AND first.run_seq=1
                WHERE j.id<?3 AND (?4 IS NULL OR j.id=?4)
                  AND j.flags & ?5 != 0 AND j.type IN ('user','assistant','tool_result')
                  AND (j.type!='user' OR j.flags & ?6 != 0)
                  AND (?11='' OR (j.type='assistant' AND EXISTS (
                    SELECT 1 FROM journal_contents result
                    WHERE result.run_id=j.run_id AND result.model_ordinal>j.model_ordinal
                      AND result.type='tool_result' AND result.flags & ?5 != 0
                      AND json_extract(result.payload_json,'$.call_id')=?11
                      AND NOT EXISTS (
                        SELECT 1 FROM event_journal next
                        WHERE next.run_id=j.run_id AND next.type='assistant'
                          AND next.model_ordinal>j.model_ordinal AND next.model_ordinal<result.model_ordinal
                      )
                  )))
                  AND (r.id=a.id OR (a.mode!='subagent' AND first.id<a.first
                    AND json_extract(r.request_json,'$.agent_mode')!='subagent'))
                  AND (?7='' OR r.id=?7 OR json_extract(r.request_json,'$.external_turn_id')=?7)
            )
            SELECT id,run_id,type,turn,name,call_id,body,ref FROM history
            WHERE (?8='' OR (type='tool_result' AND call_id=?8))
              AND (?4 IS NOT NULL OR ?8!='' OR type!='tool_result' OR name NOT IN ('recall_history','recall_tool_result'))
              AND (?9='' OR instr(lower(body),lower(?9))>0 OR instr(name,?9)>0 OR instr(call_id,?9)>0)
              AND (body!='' OR type='tool_result')
            ORDER BY id DESC LIMIT ?10")?;
        let exact = q.entry.is_some() || !q.call_id.is_empty();
        let rows = stmt
            .query_map(
                params![
                    q.session,
                    q.current_turn,
                    q.before.unwrap_or(i64::MAX as u64),
                    q.entry,
                    JOURNAL_MODEL,
                    JOURNAL_TIMELINE,
                    q.turn,
                    q.call_id,
                    q.query,
                    if exact { 1 } else { 5 },
                    q.arguments_for
                ],
                |r| {
                    Ok((
                        HistoryHit {
                            id: r.get(0)?,
                            kind: r.get(2)?,
                            turn: r.get(3)?,
                            name: r.get(4)?,
                            call_id: r.get(5)?,
                            text: r.get(6)?,
                            archived: false,
                        },
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(7)?,
                    ))
                },
            )?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        drop(conn);
        let mut hits = Vec::new();
        for (mut hit, run, reference) in rows {
            if !q.arguments_for.is_empty() {
                let payload: Value = serde_json::from_str(&hit.text)
                    .map_err(|e| StoreError::InvalidJournalEntry(e.to_string()))?;
                let mut calls = payload["tool_calls"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|call| call["id"].as_str() == Some(q.arguments_for));
                let Some(call) = calls.next() else { continue };
                let Some(name) = call["name"]
                    .as_str()
                    .filter(|name| agent_core::is_file_mutation(name))
                else {
                    continue;
                };
                if calls.next().is_some() || !call["arguments"].is_object() {
                    continue;
                }
                hit.kind = "tool_arguments".into();
                hit.name = name.into();
                hit.call_id = q.arguments_for.into();
                hit.text = call["arguments"].to_string();
            }
            hit.archived = reference.is_some();
            if exact {
                if let Some(id) = reference {
                    hit.text = String::from_utf8(self.read_object(&run, &id)?)
                        .map_err(|_| StoreError::InvalidJournalEntry("invalid tool text".into()))?;
                }
            }
            hits.push(hit);
        }
        Ok(hits)
    }
}
