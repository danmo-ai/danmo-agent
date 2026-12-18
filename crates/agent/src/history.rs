use agent_core::{AgentMessage, ModelHistoryEntry};
use llm_types::{ContentPart, Message, ReasoningReplay, Role, ToolCall};

pub fn history_to_messages(history: &[AgentMessage]) -> Vec<Message> {
    history.iter().map(message_from_history).collect()
}

pub fn model_history_to_messages(entries: &[ModelHistoryEntry]) -> Vec<AgentMessage> {
    let values: Vec<serde_json::Value> = entries
        .iter()
        .map(|entry| serde_json::json!({"type": entry.kind, "data": entry.data}))
        .collect();
    let trimmed = agent_runtime::turnlog::trimmed_turn_entries(&values);
    let mut messages = Vec::with_capacity(trimmed.len());
    for entry in trimmed {
        let typ = entry["type"].as_str().unwrap_or_default();
        let data = &entry["data"];
        let content = data["content"].as_str().unwrap_or_default().to_string();
        match typ {
            "user" => messages.push(AgentMessage {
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
            }),
            "assistant" => messages.push(AgentMessage {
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
            }),
            "tool_call" => {
                let arguments = data
                    .get("input")
                    .filter(|value| value.is_object())
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                messages.push(AgentMessage {
                    role: "assistant".into(),
                    tool_calls: vec![agent_core::AgentToolCall {
                        id: data["call_id"].as_str().unwrap_or_default().into(),
                        name: data["name"].as_str().unwrap_or_default().into(),
                        arguments,
                    }],
                    ..Default::default()
                });
            }
            "tool_result" => messages.push(AgentMessage {
                role: "tool".into(),
                content: data["output"].as_str().unwrap_or_default().into(),
                name: data["name"].as_str().unwrap_or_default().into(),
                tool_call_id: data["call_id"].as_str().unwrap_or_default().into(),
                ..Default::default()
            }),
            _ => {}
        }
    }
    messages
}

/// Mirrors Go `keepCompleteChatToolPairs`: drop orphaned tool results/calls
/// and re-emit each surviving result immediately after its assistant.
pub fn keep_complete_turn_pairs(messages: Vec<AgentMessage>) -> Vec<AgentMessage> {
    let mut results: std::collections::BTreeMap<String, AgentMessage> =
        std::collections::BTreeMap::new();
    for message in &messages {
        if message.role == "tool" && !message.tool_call_id.is_empty() {
            results
                .entry(message.tool_call_id.clone())
                .or_insert_with(|| message.clone());
        }
    }
    let mut used = std::collections::BTreeSet::new();
    let mut out = Vec::with_capacity(messages.len());
    for message in messages {
        if message.role == "assistant" && !message.tool_calls.is_empty() {
            let kept: Vec<agent_core::AgentToolCall> = message
                .tool_calls
                .iter()
                .filter(|call| results.contains_key(&call.id) && !used.contains(&call.id))
                .cloned()
                .collect();
            if kept.is_empty() {
                if !message.content.is_empty() || !message.reasoning.is_empty() {
                    let mut copy = message;
                    copy.tool_calls.clear();
                    out.push(copy);
                }
                continue;
            }
            let mut copy = message;
            copy.tool_calls = kept.clone();
            out.push(copy);
            for call in kept {
                if let Some(result) = results.get(&call.id) {
                    out.push(result.clone());
                }
                used.insert(call.id);
            }
        } else if message.role == "tool" {
            continue;
        } else {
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
    if !message.attachments.is_empty() {
        result.content.extend(
            message
                .attachments
                .iter()
                .map(|attachment| ContentPart::Image {
                    image: llm_types::ImageSource::Base64 {
                        media_type: attachment.mime_type.clone(),
                        data: attachment.data.clone(),
                    },
                }),
        );
    }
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
