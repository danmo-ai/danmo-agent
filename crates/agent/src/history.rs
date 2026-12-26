use std::collections::{BTreeMap, VecDeque};

use agent_core::{AgentMessage, ModelHistoryEntry};
use model_types::{ContentPart, Message, ReasoningReplay, Role, ToolCall};

pub fn history_to_messages(history: &[AgentMessage]) -> Vec<Message> {
    history.iter().map(message_from_history).collect()
}

pub fn model_history_to_messages(entries: &[ModelHistoryEntry]) -> Vec<AgentMessage> {
    indexed_model_history(entries)
        .map(|(_, message)| message)
        .collect()
}

/// Preserve source ordinals across orphan removal and tool-result reordering.
pub fn indexed_model_history(
    entries: &[ModelHistoryEntry],
) -> impl Iterator<Item = (u64, AgentMessage)> {
    let values: Vec<serde_json::Value> = entries
        .iter()
        .map(|entry| serde_json::json!({"type": entry.kind, "data": entry.data,"ordinal":entry.ordinal,"entry_id":entry.entry_id}))
        .collect();
    let trimmed = agent_runtime::turnlog::trimmed_turn_entries(&values);
    trimmed.into_iter().filter_map(|entry| {
        let typ = entry["type"].as_str().unwrap_or_default();
        let data = &entry["data"];
        let content = data["content"].as_str().unwrap_or_default().to_string();
        let mut message = match typ {
            "user" => AgentMessage {
                role: "user".into(),
                content,
                attachments: data
                    .get("attachments")
                    .cloned()
                    .map(serde_json::from_value)
                    .transpose()
                    .ok()
                    .flatten()
                    .unwrap_or_default(),
                ..Default::default()
            },
            "assistant" => assistant_entry(data),
            "tool_call" => {
                let arguments = data
                    .get("input")
                    .filter(|value| value.is_object())
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                AgentMessage {
                    role: "assistant".into(),
                    tool_calls: vec![agent_core::AgentToolCall {
                        id: data["call_id"].as_str().unwrap_or_default().into(),
                        name: data["name"].as_str().unwrap_or_default().into(),
                        arguments,
                    }],
                    ..Default::default()
                }
            }
            "tool_result" => AgentMessage {
                role: "tool".into(),
                media: serde_json::from_value(data["media"].clone()).unwrap_or_default(),
                content: data["output"].as_str().unwrap_or_default().into(),
                name: data["name"].as_str().unwrap_or_default().into(),
                tool_call_id: data["call_id"].as_str().unwrap_or_default().into(),
                ..Default::default()
            },
            _ => return None,
        };
        message.entry_id = entry["entry_id"].as_u64().unwrap_or_default();
        Some((
            entry["ordinal"].as_u64().expect("source model ordinal"),
            message,
        ))
    })
}

/// Loop-control prompts the runner injects for one turn (final-step reminder,
/// LLM retry notice). Replaying them in a later turn would tell the model to
/// stop calling tools or retry a call that is long gone.
pub fn is_synthetic_turn_prompt(message: &AgentMessage) -> bool {
    message.role == "user"
        && (message.content == agent_runtime::MAX_STEPS_PROMPT
            || message
                .content
                .starts_with(agent_runtime::LLM_RETRY_PROMPT_PREFIX))
}

/// Drops orphaned results/calls and re-emits each surviving result after its
/// owning assistant. Repeated IDs are scoped by assistant position.
pub fn keep_complete_turn_pairs(messages: Vec<AgentMessage>) -> Vec<AgentMessage> {
    let mut sites: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (index, message) in messages.iter().enumerate() {
        if message.role != "assistant" {
            continue;
        }
        for call in &message.tool_calls {
            if !call.id.is_empty() {
                sites.entry(call.id.clone()).or_default().push(index);
            }
        }
    }
    let mut owned: BTreeMap<usize, BTreeMap<String, VecDeque<AgentMessage>>> = BTreeMap::new();
    for (index, message) in messages.iter().enumerate() {
        if message.role != "tool" || message.tool_call_id.is_empty() {
            continue;
        }
        let Some(candidates) = sites.get(&message.tool_call_id) else {
            continue;
        };
        let owner = candidates
            .partition_point(|position| *position < index)
            .checked_sub(1)
            .map(|position| candidates[position]);
        if let Some(owner) = owner {
            owned
                .entry(owner)
                .or_default()
                .entry(message.tool_call_id.clone())
                .or_default()
                .push_back(message.clone());
        }
    }
    let mut out = Vec::with_capacity(messages.len());
    for (index, message) in messages.into_iter().enumerate() {
        if message.role == "assistant" && !message.tool_calls.is_empty() {
            let mut kept = Vec::new();
            let mut results = Vec::new();
            for call in &message.tool_calls {
                let result = owned
                    .get_mut(&index)
                    .and_then(|by_id| by_id.get_mut(&call.id))
                    .and_then(VecDeque::pop_front);
                if let Some(result) = result {
                    kept.push(call.clone());
                    results.push(result);
                }
            }
            if kept.is_empty() {
                if !message.content.is_empty() || !message.reasoning.is_empty() {
                    let mut copy = message;
                    copy.tool_calls.clear();
                    out.push(copy);
                }
                continue;
            }
            let mut copy = message;
            copy.tool_calls = kept;
            out.push(copy);
            out.extend(results);
        } else if message.role != "tool" {
            out.push(message);
        }
    }
    out
}

fn message_from_history(message: &AgentMessage) -> Message {
    let role = match message.role.as_str() {
        "system" => Role::System,
        "developer" => Role::Developer,
        "assistant" => Role::Assistant,
        "tool" => Role::Tool,
        _ => Role::User,
    };
    let mut result = Message::new(role, text_parts(&message.content));
    result.entry_id = message.entry_id;
    if !message.attachments.is_empty() {
        result.content.extend(
            message
                .attachments
                .iter()
                .map(|attachment| ContentPart::Image {
                    image: model_types::ImageSource::Base64 {
                        media_type: attachment.mime_type.clone(),
                        data: attachment.data.clone(),
                    },
                }),
        );
    }
    result.content.extend(message.media.clone());
    result.name = nonempty(&message.name);
    result.tool_call_id = nonempty(&message.tool_call_id);
    result.tool_calls = message
        .tool_calls
        .iter()
        .map(|call| ToolCall::new(&call.id, &call.name, call.arguments.clone()))
        .collect();
    result.reasoning = Some(ReasoningReplay {
        text: nonempty(&message.reasoning),
        signature: nonempty(&message.reasoning_signature),
        redacted: nonempty(&message.redacted_reasoning),
    });
    result
}
fn text_parts(content: &str) -> Vec<ContentPart> {
    if content.is_empty() {
        vec![]
    } else {
        vec![ContentPart::text(content)]
    }
}
fn nonempty(value: &str) -> Option<String> {
    if value.is_empty() {
        None
    } else {
        Some(value.into())
    }
}

fn assistant_entry(data: &serde_json::Value) -> AgentMessage {
    let content = data["content"].as_str().unwrap_or_default().to_string();
    AgentMessage {
        role: "assistant".into(),
        content,
        reasoning: data["reasoning_content"]
            .as_str()
            .unwrap_or_default()
            .into(),
        reasoning_signature: data["reasoning_signature"]
            .as_str()
            .unwrap_or_default()
            .into(),
        redacted_reasoning: data["reasoning_redacted"]
            .as_str()
            .unwrap_or_default()
            .into(),
        tool_calls: data["tool_calls"]
            .as_array()
            .map(|calls| {
                calls
                    .iter()
                    .map(|call| {
                        let arguments = call
                            .get("arguments")
                            .filter(|value| value.is_object())
                            .or_else(|| call.get("input").filter(|value| value.is_object()))
                            .cloned()
                            .unwrap_or(serde_json::Value::Null);
                        agent_core::AgentToolCall {
                            id: call["id"].as_str().unwrap_or_default().into(),
                            name: call["name"].as_str().unwrap_or_default().into(),
                            arguments,
                        }
                    })
                    .collect()
            })
            .unwrap_or_default(),
        ..Default::default()
    }
}

pub(super) fn pending_assistant(data: &serde_json::Value) -> Message {
    message_from_history(&assistant_entry(data))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_call_ids_keep_results_with_their_own_assistant() {
        let assistant = |content: &str| AgentMessage {
            role: "assistant".into(),
            content: content.into(),
            tool_calls: vec![agent_core::AgentToolCall {
                id: "shared".into(),
                name: "read_file".into(),
                arguments: serde_json::json!({}),
            }],
            ..Default::default()
        };
        let result = |content: &str| AgentMessage {
            role: "tool".into(),
            content: content.into(),
            name: "read_file".into(),
            tool_call_id: "shared".into(),
            ..Default::default()
        };
        let paired = keep_complete_turn_pairs(vec![
            assistant("first"),
            result("first result"),
            assistant("second"),
            result("second result"),
        ]);
        assert_eq!(paired.len(), 4);
        assert_eq!(paired[0].content, "first");
        assert_eq!(paired[1].content, "first result");
        assert_eq!(paired[2].content, "second");
        assert_eq!(paired[3].content, "second result");
    }
}
