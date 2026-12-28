use agent_core::{AgentCheckpoint, AgentMessage};
use model_types::{ChatRequest, Message};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::{AgentError, EmbeddedAgent};

const COMPACTION_PROMPT: &str = r#"You are writing a compaction handoff for an AI agent that will continue this session.
The agent will not see the conversation below — only your note (plus later uncompacted turns).

Write a concise handoff so the next agent can resume correctly: honor constraints, avoid redoing finished work, and take the right next step.
Prefer concrete anchors (paths, errors, IDs, decisions) over narrative filler.
When relevant, cover: the user goal and success criteria; decisions and constraints still in force; what is done / in progress / blocked; open questions and the next concrete move.
Omit chatter, redundant tool output, and anything the agent can re-read from the repo.
Use any structure that helps (prose or light markdown). Do not force JSON.

<conversation>
%s
</conversation>"#;
const INCREMENTAL_PROMPT: &str = r#"You are updating a compaction handoff for an AI agent that will continue this session.
The agent will not see the conversation below — only your updated note (plus later uncompacted turns).

Merge the previous handoff with the new transcript. Keep what still matters, refresh progress and status, drop stale or obsolete details.
Write a concise handoff so the next agent can resume correctly: honor constraints, avoid redoing finished work, and take the right next step.
Prefer concrete anchors (paths, errors, IDs, decisions) over narrative filler.
Omit chatter, redundant tool output, and anything the agent can re-read from the repo.
Use any structure that helps (prose or light markdown). Do not force JSON.

<previous-summary>
%s
</previous-summary>

<conversation>
%s
</conversation>"#;

#[derive(Debug, Clone)]
pub struct CompactHistoryRequest {
    pub run_id: String,
    pub messages: Vec<AgentMessage>,
    pub todo_source: Vec<AgentMessage>,
    pub turn_count: usize,
    pub token_estimate: u64,
    pub retain_from_turn_id: String,
    pub retain_from_ordinal: u64,
    pub tool_truncate: usize,
    pub summary_model: Option<String>,
}

impl EmbeddedAgent {
    pub async fn compact_history(
        &self,
        request: CompactHistoryRequest,
    ) -> Result<AgentCheckpoint, AgentError> {
        let record = self.get(&request.run_id)?;
        let base = self
            .inner
            .store
            .checkpoint(&record.request.external_session_id)?;
        self.compact_history_with(request, base.as_ref(), |_| Ok(()))
            .await
    }

    pub async fn compact_history_with<F>(
        &self,
        request: CompactHistoryRequest,
        base: Option<&AgentCheckpoint>,
        finalize: F,
    ) -> Result<AgentCheckpoint, AgentError>
    where
        F: FnOnce(&mut AgentCheckpoint) -> Result<(), AgentError> + Send,
    {
        if request.messages.is_empty() || request.retain_from_turn_id.is_empty() {
            return Err(AgentError::InvalidRun(
                "compaction requires old messages and a retain cursor".into(),
            ));
        }
        let record = self.get(&request.run_id)?;
        let previous = self
            .inner
            .store
            .checkpoint(&record.request.external_session_id)?;
        if previous.as_ref() != base {
            return Err(AgentError::CheckpointConflict(
                record.request.external_session_id.clone(),
            ));
        }
        let conversation = serialize_conversation(&request.messages, request.tool_truncate);
        let prompt = match previous
            .as_ref()
            .map(|value| value.summary.as_str())
            .filter(|value| !value.is_empty())
        {
            Some(summary) => {
                INCREMENTAL_PROMPT
                    .replacen("%s", summary, 1)
                    .replacen("%s", &conversation, 1)
            }
            None => COMPACTION_PROMPT.replacen("%s", &conversation, 1),
        };
        let mut provider_request = record.request.clone();
        if let Some(model) = request
            .summary_model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty())
        {
            if let Some((provider, model)) = model.split_once('/') {
                provider_request.model.provider_config_id = provider.into();
                provider_request.model.model_id = model.into();
            } else {
                provider_request.model.model_id = model.into();
            }
        }
        let preparation = self
            .inner
            .providers
            .provider_for(&provider_request, record.provider_snapshot.as_ref())
            .await?;
        let cancellation = CancellationToken::new();
        let response = tokio::select! {
            response = preparation.provider.chat(
                ChatRequest {
                    messages: vec![Message::user(prompt)],
                    max_tokens:Some(self.summary_limit(&record)),
                    ..Default::default()
                },
                cancellation.clone(),
            ) => response.map_err(|error| AgentError::Provider(error.to_string()))?,
            _ = tokio::time::sleep(std::time::Duration::from_secs(180)) => {
                cancellation.cancel();
                return Err(AgentError::Provider("compaction timed out".into()));
            }
        };
        if response.content.trim().is_empty() {
            return Err(AgentError::Provider(
                "compaction returned an empty summary".into(),
            ));
        }
        let todo_source = if request.todo_source.is_empty() {
            &request.messages
        } else {
            &request.todo_source
        };
        let todos = extract_latest_todos(todo_source).unwrap_or_else(|| {
            previous
                .as_ref()
                .map(|value| value.todos.clone())
                .unwrap_or_default()
        });
        let mut checkpoint = AgentCheckpoint {
            session_id: record.request.external_session_id.clone(),
            turn_id: record.request.external_turn_id,
            summary: response.content,
            todos,
            file_changes: previous
                .as_ref()
                .map(|value| value.file_changes.clone())
                .unwrap_or_default(),
            file_change_log_seq: previous
                .as_ref()
                .map(|value| value.file_change_log_seq)
                .unwrap_or(0),
            turn_count: request.turn_count,
            token_estimate: request.token_estimate,
            retain_from_turn_id: request.retain_from_turn_id,
            retain_from_ordinal: request.retain_from_ordinal,
        };
        finalize(&mut checkpoint)?;
        let event_payload = json!({
            "status":"succeeded",
            "trigger":"automatic",
            "operation":"deep_summary",
            "filePath":format!("checkpoint_{}.json", checkpoint.turn_id),
            "turnsCompacted":request.messages.len(),
            "tokensBefore":request.token_estimate,
            "tokensAfter":checkpoint.summary.len().div_ceil(4)+request.todo_source.iter().skip(request.messages.len()).map(crate::policy::estimate_message_tokens).sum::<usize>(),
            "summary":checkpoint.summary,
            "retainFromTurnId":checkpoint.retain_from_turn_id,
            "retainFromOrdinal":checkpoint.retain_from_ordinal,
        });
        let committed = self.inner.store.finalize_checkpoint(
            &record.id,
            &checkpoint,
            previous.as_ref(),
            event_payload,
        )?;
        if !committed {
            return Err(AgentError::CheckpointConflict(
                record.request.external_session_id.clone(),
            ));
        }
        crate::notify(&self.inner.notifications);
        Ok(checkpoint)
    }
}

fn truncate_utf8_boundary(value: &str, max: usize) -> usize {
    if max >= value.len() {
        return value.len();
    }
    let mut cut = max;
    while cut > 0 && !value.is_char_boundary(cut) {
        cut -= 1;
    }
    cut
}

fn serialize_conversation(messages: &[AgentMessage], truncate_len: usize) -> String {
    let mut out = String::new();
    for (index, message) in messages.iter().enumerate() {
        match message.role.as_str() {
            "user" => {
                out.push_str("[User]: ");
                out.push_str(&message.content);
                out.push_str("\n\n");
            }
            "assistant" => {
                if !message.tool_calls.is_empty() {
                    for (slot, call) in message.tool_calls.iter().enumerate() {
                        let completed = messages.get(index + 1 + slot).is_some_and(|result| {
                            result.role == "tool" && result.tool_call_id == call.id
                        });
                        if let Some(preview) = agent_core::file_mutation_preview(
                            message.entry_id,
                            &call.id,
                            &call.name,
                            &call.arguments,
                        )
                        .filter(|_| completed)
                        {
                            out.push_str(&format!("[Assistant: {preview}]\n"));
                            continue;
                        }
                        let args = serde_json::to_string(&call.arguments).unwrap_or_default();
                        out.push_str(&format!(
                            "[Assistant → tool_call: {}({})]\n",
                            call.name, args
                        ));
                    }
                } else {
                    out.push_str("[Assistant]: ");
                    out.push_str(&message.content);
                    out.push_str("\n\n");
                }
            }
            "tool" => {
                let content = if truncate_len > 0 && message.content.len() > truncate_len {
                    let cut = truncate_utf8_boundary(&message.content, truncate_len);
                    let mut preview = format!("{}...(truncated)", &message.content[..cut]);
                    if !message.tool_call_id.is_empty() {
                        preview.push_str(&format!(
                            " [Recall via recall_tool_result {}]",
                            json!({"call_id":message.tool_call_id,"offset":0})
                        ));
                    }
                    preview
                } else {
                    message.content.clone()
                };
                out.push_str(&format!("[Tool result: {}]: {}\n\n", message.name, content));
            }
            _ => {}
        }
    }
    out
}

fn extract_latest_todos(messages: &[AgentMessage]) -> Option<Vec<Value>> {
    for message in messages.iter().rev() {
        if message.role != "assistant" {
            continue;
        }
        for call in message.tool_calls.iter().rev() {
            if call.name != "todowrite" {
                continue;
            }
            if call
                .arguments
                .get("todos")
                .and_then(Value::as_array)
                .is_some()
            {
                return Some(parse_todo_args(&call.arguments));
            }
        }
    }
    None
}

fn parse_todo_args(arguments: &Value) -> Vec<Value> {
    let Some(list) = arguments.get("todos").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in list {
        let Some(map) = item.as_object() else {
            continue;
        };
        let content = map
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if content.is_empty() {
            continue;
        }
        let status = map
            .get("status")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or("pending");
        let priority = map
            .get("priority")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or("medium");
        out.push(json!({
            "content": content,
            "status": status,
            "priority": priority,
        }));
    }
    out
}

pub fn format_active_todos(todos: &[Value]) -> String {
    if todos.is_empty() {
        return String::new();
    }
    let mut out = String::from("<active-todos>\n");
    for (index, item) in todos.iter().enumerate() {
        let content = item
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let status = item
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let priority = item
            .get("priority")
            .and_then(Value::as_str)
            .unwrap_or_default();
        out.push_str(&format!(
            "{}. [{}] {} ({})\n",
            index + 1,
            status,
            content,
            priority
        ));
    }
    out.push_str("</active-todos>");
    out
}

pub fn format_file_changes(changes: &[Value]) -> String {
    if changes.is_empty() {
        return String::new();
    }
    let mut out = String::from("<session-file-changes>\n");
    for item in changes {
        let path = item.get("path").and_then(Value::as_str).unwrap_or_default();
        let op = item.get("op").and_then(Value::as_str).unwrap_or_default();
        let tools: Vec<String> = item
            .get("tools")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let turns: Vec<String> = item
            .get("turnIds")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let tools_text = if tools.is_empty() {
            "-".into()
        } else {
            tools.join(", ")
        };
        let turns_text = if turns.is_empty() {
            "-".into()
        } else {
            turns.join(",")
        };
        out.push_str(&format!(
            "- {} {} ({}) turns={}\n",
            op, path, tools_text, turns_text
        ));
    }
    out.push_str("</session-file-changes>");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_serialization_keeps_file_receipt_and_recall_reference() {
        let arguments = json!({"path":"src/main.rs","patch":"large diff".repeat(1000)});
        let history = vec![
            AgentMessage {
                entry_id: 42,
                role: "assistant".into(),
                tool_calls: vec![agent_core::AgentToolCall {
                    id: "patch-1".into(),
                    name: "apply_patch".into(),
                    arguments: arguments.clone(),
                }],
                ..Default::default()
            },
            AgentMessage {
                role: "tool".into(),
                name: "apply_patch".into(),
                tool_call_id: "patch-1".into(),
                content: "Patched src/main.rs".into(),
                ..Default::default()
            },
        ];
        let prompt = serialize_conversation(&history, 4096);
        assert!(prompt.contains(r#""entry_id":42"#) && prompt.contains("Patched src/main.rs"));
        assert!(!prompt.contains("large diff"));
        assert!(serialize_conversation(&history[..1], 4096).contains("large diff"));
        assert_eq!(history[0].tool_calls[0].arguments, arguments);
    }

    #[test]
    fn serialize_shape_and_truncates_utf8() {
        let messages = vec![
            AgentMessage {
                role: "user".into(),
                content: "hello".into(),
                ..Default::default()
            },
            AgentMessage {
                role: "assistant".into(),
                tool_calls: vec![agent_core::AgentToolCall {
                    id: "c1".into(),
                    name: "read_file".into(),
                    arguments: json!({"path":"a"}),
                }],
                ..Default::default()
            },
            AgentMessage {
                role: "tool".into(),
                name: "read_file".into(),
                content: "你好世界".into(),
                ..Default::default()
            },
            AgentMessage {
                role: "assistant".into(),
                content: "done".into(),
                ..Default::default()
            },
        ];
        let out = serialize_conversation(&messages, 6);
        assert_eq!(
            out,
            "[User]: hello\n\n[Assistant → tool_call: read_file({\"path\":\"a\"})]\n[Tool result: read_file]: 你好...(truncated)\n\n[Assistant]: done\n\n"
        );
    }

    #[test]
    fn extract_latest_todos_and_format_blocks() {
        let messages = vec![
            AgentMessage {
                role: "assistant".into(),
                tool_calls: vec![agent_core::AgentToolCall {
                    id: "c1".into(),
                    name: "todowrite".into(),
                    arguments: json!({"todos":[{"content":"old","status":"completed"}]}),
                }],
                ..Default::default()
            },
            AgentMessage {
                role: "assistant".into(),
                tool_calls: vec![agent_core::AgentToolCall {
                    id: "c2".into(),
                    name: "todowrite".into(),
                    arguments: json!({"todos":[
                        {"content":"do A","status":"in_progress","priority":"high"},
                        {"content":"do B"}
                    ]}),
                }],
                ..Default::default()
            },
        ];
        let todos = extract_latest_todos(&messages).unwrap();
        assert_eq!(todos.len(), 2);
        assert_eq!(todos[0]["content"], "do A");
        assert_eq!(todos[1]["status"], "pending");
        assert_eq!(todos[1]["priority"], "medium");
        assert_eq!(
            format_active_todos(&todos),
            "<active-todos>\n1. [in_progress] do A (high)\n2. [pending] do B (medium)\n</active-todos>"
        );
        assert_eq!(
            format_file_changes(&[
                json!({"path":"a.rs","op":"update","tools":["edit"],"turnIds":["t1"]})
            ]),
            "<session-file-changes>\n- update a.rs (edit) turns=t1\n</session-file-changes>"
        );
    }

    #[test]
    fn latest_empty_todowrite_clears_instead_of_inheriting() {
        let messages = vec![AgentMessage {
            role: "assistant".into(),
            tool_calls: vec![
                agent_core::AgentToolCall {
                    id: "old".into(),
                    name: "todowrite".into(),
                    arguments: json!({"todos":[{"content":"stale"}]}),
                },
                agent_core::AgentToolCall {
                    id: "clear".into(),
                    name: "todowrite".into(),
                    arguments: json!({"todos":[]}),
                },
            ],
            ..Default::default()
        }];
        assert_eq!(extract_latest_todos(&messages), Some(Vec::new()));
        assert_eq!(extract_latest_todos(&[]), None);
    }
}
