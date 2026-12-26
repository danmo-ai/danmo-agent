use super::*;

use agent_core::{
    timeline_cursor, JournalEntry, TimelineBlock, TimelineItem, TimelinePage, TimelinePageInfo,
    TimelineQuery,
};

impl EmbeddedAgent {
    pub fn timeline(&self, mut query: TimelineQuery) -> Result<TimelinePage, AgentError> {
        let limit = query.limit.clamp(1, 500);
        query.limit = limit + 1;
        let mut entries = self.inner.store.timeline_entries(&query)?;
        let has_extra = entries.len() > limit;
        if has_extra {
            if query.after.is_some() {
                entries.truncate(limit);
            } else {
                entries = entries.split_off(entries.len() - limit);
            }
        }
        let items = entries
            .into_iter()
            .map(|entry| self.project_timeline_entry(entry))
            .collect::<Result<Vec<_>, _>>()?;
        let (has_older, has_newer) = if query.after.is_some() {
            (query.after.unwrap_or_default() > 0, has_extra)
        } else {
            (has_extra, query.before.is_some())
        };
        let older_cursor = if has_older {
            items.first().map(|item| item.cursor.clone())
        } else {
            None
        };
        let newer_cursor = if has_newer || query.after.is_some() {
            items
                .last()
                .map(|item| item.cursor.clone())
                .or_else(|| query.after.map(timeline_cursor))
        } else {
            None
        };
        let sync = self
            .inner
            .store
            .session_journal_high_water(&query.session_id)?;
        Ok(TimelinePage {
            items,
            page: TimelinePageInfo {
                has_older,
                has_newer,
                older_cursor,
                newer_cursor,
            },
            sync_cursor: timeline_cursor(sync),
        })
    }

    pub fn subscribe_timeline(
        &self,
        session_id: &str,
        after: u64,
        run_id: Option<String>,
    ) -> Result<impl futures_core::Stream<Item = Result<TimelineItem, AgentError>>, AgentError>
    {
        let inner = self.inner.clone();
        let session_id = session_id.to_owned();
        let mut notifications = inner.notifications.subscribe();
        Ok(async_stream::stream! {
            let mut cursor = after;
            loop {
                let query = TimelineQuery {
                    session_id: session_id.clone(),
                    after: Some(cursor),
                    before: None,
                    limit: 500,
                    run_id: run_id.clone(),
                };
                match inner.store.timeline_entries(&query) {
                    Ok(entries) if !entries.is_empty() => {
                        for entry in entries {
                            cursor = entry.id;
                            match project_entry(&inner.store, entry) {
                                Ok(item) => yield Ok(item),
                                Err(error) => {
                                    yield Err(error);
                                    break;
                                }
                            }
                        }
                        continue;
                    }
                    Ok(_) => {}
                    Err(error) => {
                        yield Err(error.into());
                        break;
                    }
                }
                let _=tokio::time::timeout(std::time::Duration::from_secs(1),notifications.changed()).await;
            }
        })
    }

    fn project_timeline_entry(&self, entry: JournalEntry) -> Result<TimelineItem, AgentError> {
        project_entry(&self.inner.store, entry)
    }
}

fn project_entry(store: &SqliteRunStore, entry: JournalEntry) -> Result<TimelineItem, AgentError> {
    let run = store.get(&entry.run_id)?;
    let mut item = TimelineItem {
        id: format!("j_{}", entry.id),
        cursor: timeline_cursor(entry.id),
        session_id: entry.session_id,
        run_id: entry.run_id,
        turn_id: run.request.external_turn_id,
        parent_run_id: (!run.request.parent_run_id.is_empty()).then_some(run.request.parent_run_id),
        kind: entry.kind.clone(),
        occurred_at: entry.created_at,
        blocks: vec![],
        payload: None,
    };
    match entry.kind.as_str() {
        "assistant" => {
            let data = entry.payload;
            if let Some(text) = data["reasoning_content"].as_str().filter(|v| !v.is_empty()) {
                item.blocks.push(TimelineBlock {
                    key: "thinking".into(),
                    kind: "thinking".into(),
                    text: Some(text.into()),
                    calls: None,
                });
            }
            if let Some(text) = data["content"].as_str().filter(|v| !v.is_empty()) {
                item.blocks.push(TimelineBlock {
                    key: "text".into(),
                    kind: "text".into(),
                    text: Some(text.into()),
                    calls: None,
                });
            } else if data["tool_calls"]
                .as_array()
                .is_none_or(|calls| calls.is_empty())
            {
                item.blocks.push(TimelineBlock {
                    key: "text".into(),
                    kind: "text".into(),
                    text: Some(String::new()),
                    calls: None,
                });
            }
            if let Some(calls) = data["tool_calls"]
                .as_array()
                .filter(|calls| !calls.is_empty())
            {
                item.blocks.push(TimelineBlock {
                    key: "toolCalls".into(),
                    kind: "tool_calls".into(),
                    text: None,
                    calls: Some(Value::Array(calls.clone())),
                });
            }
        }
        "user" => {
            let presentation = entry.payload.get("presentation").cloned().unwrap_or_else(|| {
                serde_json::json!({"content":entry.payload["content"].as_str().unwrap_or_default()})
            });
            item.kind = "user".into();
            item.payload = Some(presentation);
        }
        "tool_result" => {
            let data = entry.payload;
            let presentation = data["presentation"].clone();
            let status = presentation["status"].as_str().unwrap_or("completed");
            let failed = status == "error"
                || !presentation["error"]
                    .as_str()
                    .unwrap_or_default()
                    .is_empty();
            item.kind = if failed {
                "tool.error".into()
            } else {
                "tool.completed".into()
            };
            let mut payload = serde_json::json!({
                "callId":data["call_id"],
                "name":data["name"],
                "status":if failed { "error" } else { "completed" },
            });
            if let Some(description) = presentation["description"]
                .as_str()
                .filter(|v| !v.is_empty())
            {
                payload["description"] = Value::String(description.into());
            }
            if failed {
                if let Some(error) = presentation["error"].as_str().filter(|v| !v.is_empty()) {
                    payload["error"] = Value::String(error.into());
                }
                if let Some(input) = presentation.get("input").filter(|value| !value.is_null()) {
                    payload["input"] = input.clone();
                }
            } else if let Some(output) = data["output"].as_str().filter(|v| !v.is_empty()) {
                payload["output"] = Value::String(output.into());
            }
            item.payload = Some(payload);
        }
        _ => item.payload = Some(entry.payload),
    }
    Ok(item)
}
