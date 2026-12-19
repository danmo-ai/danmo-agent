use std::collections::{BTreeMap, VecDeque};

use llm_types::{ContentPart, Message, Role, ToolCall};
use serde_json::{json, Value};

/// Reconstructable turn-log entries after trimming trailing unfinished tool
/// calls and orphaned results. Pair ownership is scoped by assistant position.
pub fn trimmed_turn_entries(all: &[Value]) -> Vec<Value> {
    let mut kept = Vec::new();
    for entry in all {
        let typ = entry["type"].as_str().unwrap_or_default();
        if matches!(typ, "user" | "assistant" | "tool_call" | "tool_result") {
            kept.push(entry.clone());
        }
    }
    if kept.is_empty() {
        return kept;
    }
    while let Some(last) = kept.last() {
        match last["type"].as_str().unwrap_or_default() {
            "tool_result" | "user" => return filter_partial_tool_pairs(kept),
            "assistant" => {
                let data = last["data"].as_object();
                if !assistant_has_tool_calls(data) {
                    return filter_partial_tool_pairs(kept);
                }
                kept.pop();
            }
            _ => {
                kept.pop();
            }
        }
    }
    Vec::new()
}

pub fn filter_partial_tool_pairs(entries: Vec<Value>) -> Vec<Value> {
    let mut owned = owned_tool_results(&entries);
    let mut out = Vec::with_capacity(entries.len());
    for (index, entry) in entries.into_iter().enumerate() {
        match entry["type"].as_str().unwrap_or_default() {
            "assistant" => {
                let Some(data) = entry.get("data").and_then(Value::as_object) else {
                    out.push(entry);
                    continue;
                };
                let Some(array) = data.get("tool_calls").and_then(Value::as_array) else {
                    out.push(entry);
                    continue;
                };
                if array.is_empty() {
                    out.push(entry);
                    continue;
                }
                let mut filtered = Vec::new();
                let mut results = Vec::new();
                for item in array {
                    let id = string_field(Some(item), "id");
                    if id.is_empty() {
                        continue;
                    }
                    let Some(result) = take_owned_result(&mut owned, index, &id) else {
                        continue;
                    };
                    filtered.push(item.clone());
                    results.push(result);
                }
                let content = string_field(entry.get("data"), "content");
                let reasoning = string_field(entry.get("data"), "reasoning_content");
                let redacted = string_field(entry.get("data"), "reasoning_redacted");
                if filtered.is_empty()
                    && content.is_empty()
                    && reasoning.is_empty()
                    && redacted.is_empty()
                {
                    continue;
                }
                let mut copy_data = data.clone();
                if filtered.is_empty() {
                    copy_data.remove("tool_calls");
                } else {
                    copy_data.insert("tool_calls".into(), Value::Array(filtered));
                }
                let mut copy = entry.clone();
                if let Some(map) = copy.as_object_mut() {
                    map.insert("data".into(), Value::Object(copy_data));
                }
                out.push(copy);
                out.extend(results);
            }
            "tool_call" => {
                let id = string_field(entry.get("data"), "call_id");
                if id.is_empty() {
                    continue;
                }
                if let Some(result) = take_owned_result(&mut owned, index, &id) {
                    out.push(entry);
                    out.push(result);
                }
            }
            "tool_result" => {}
            _ => out.push(entry),
        }
    }
    out
}

fn call_site_ids(entry: &Value) -> Vec<String> {
    match entry["type"].as_str().unwrap_or_default() {
        "assistant" => tool_calls_from_data(entry.get("data"))
            .into_iter()
            .map(|call| call.id)
            .filter(|id| !id.is_empty())
            .collect(),
        "tool_call" => {
            let id = string_field(entry.get("data"), "call_id");
            if id.is_empty() {
                Vec::new()
            } else {
                vec![id]
            }
        }
        _ => Vec::new(),
    }
}

/// Own each result by the nearest preceding assistant containing the same call
/// ID. Position scopes duplicate IDs without requiring provider message UUIDs.
fn owned_tool_results(entries: &[Value]) -> BTreeMap<usize, BTreeMap<String, VecDeque<Value>>> {
    let mut sites: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (index, entry) in entries.iter().enumerate() {
        for id in call_site_ids(entry) {
            sites.entry(id).or_default().push(index);
        }
    }
    let mut owned: BTreeMap<usize, BTreeMap<String, VecDeque<Value>>> = BTreeMap::new();
    for (index, entry) in entries.iter().enumerate() {
        if entry["type"] != "tool_result" {
            continue;
        }
        let id = string_field(entry.get("data"), "call_id");
        if id.is_empty() {
            continue;
        }
        let Some(candidates) = sites.get(&id) else {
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
                .entry(id)
                .or_default()
                .push_back(entry.clone());
        }
    }
    owned
}

fn take_owned_result(
    owned: &mut BTreeMap<usize, BTreeMap<String, VecDeque<Value>>>,
    owner: usize,
    id: &str,
) -> Option<Value> {
    owned.get_mut(&owner)?.get_mut(id)?.pop_front()
}

pub fn assistant_has_tool_calls(data: Option<&serde_json::Map<String, Value>>) -> bool {
    let Some(data) = data else {
        return false;
    };
    match data.get("tool_calls") {
        Some(Value::Array(items)) => !items.is_empty(),
        _ => false,
    }
}

fn string_field(value: Option<&Value>, key: &str) -> String {
    value
        .and_then(|value| value.get(key))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

#[derive(Debug, Clone, PartialEq)]
pub struct IncompleteToolCall {
    pub call_id: String,
    pub name: String,
    pub input: Value,
}

/// Returns raw (untrimmed) log invocations whose own assistant lacks a result.
pub fn list_incomplete_tool_calls(all: &[Value]) -> Vec<IncompleteToolCall> {
    let mut owned = owned_tool_results(all);
    let mut out = Vec::new();
    for (index, entry) in all.iter().enumerate() {
        let data = entry.get("data");
        match entry["type"].as_str().unwrap_or_default() {
            "assistant" => {
                for call in tool_calls_from_data(data) {
                    if call.id.is_empty()
                        || take_owned_result(&mut owned, index, &call.id).is_some()
                    {
                        continue;
                    }
                    out.push(IncompleteToolCall {
                        call_id: call.id,
                        name: call.name,
                        input: call.arguments,
                    });
                }
            }
            "tool_call" => {
                let id = string_field(data, "call_id");
                if id.is_empty() || take_owned_result(&mut owned, index, &id).is_some() {
                    continue;
                }
                let input = data
                    .and_then(|value| value.get("input"))
                    .cloned()
                    .unwrap_or(Value::Null);
                out.push(IncompleteToolCall {
                    call_id: id,
                    name: string_field(data, "name"),
                    input,
                });
            }
            _ => {}
        }
    }
    out
}

pub fn tool_calls_from_data(data: Option<&Value>) -> Vec<ToolCall> {
    let Some(raw) = data.and_then(|value| value.get("tool_calls")) else {
        return Vec::new();
    };
    let Some(items) = raw.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        let Some(map) = item.as_object() else {
            continue;
        };
        let id = string_field(Some(item), "id");
        let name = string_field(Some(item), "name");
        let arguments = map
            .get("arguments")
            .filter(|value| value.is_object())
            .or_else(|| map.get("input").filter(|value| value.is_object()))
            .cloned()
            .unwrap_or(Value::Null);
        out.push(ToolCall::new(id, name, arguments));
    }
    out
}

/// Mirrors Go `entriesToChatMessages` (whitelist + trimmed entries).
pub fn entries_to_messages(entries: &[Value]) -> Vec<Message> {
    let trimmed = trimmed_turn_entries(entries);
    let mut out = Vec::new();
    for entry in trimmed {
        let typ = entry["type"].as_str().unwrap_or_default();
        let data = entry.get("data");
        match typ {
            "user" => {
                let content = string_field(data, "content");
                let mut parts = Vec::new();
                if !content.is_empty() {
                    parts.push(ContentPart::text(content));
                }
                parts.extend(parts_from_data(data));
                out.push(Message::new(Role::User, parts));
            }
            "assistant" => {
                let content = string_field(data, "content");
                let mut parts = Vec::new();
                if !content.is_empty() {
                    parts.push(ContentPart::text(content));
                }
                let mut message = Message::new(Role::Assistant, parts);
                message.tool_calls = tool_calls_from_data(data);
                message.reasoning = Some(llm_types::ReasoningReplay {
                    text: data
                        .and_then(|data| data.get("reasoning_content"))
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned),
                    signature: data
                        .and_then(|data| data.get("reasoning_signature"))
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned),
                    redacted: data
                        .and_then(|data| data.get("reasoning_redacted"))
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned),
                });
                out.push(message);
            }
            "tool_call" => {
                let call_id = string_field(data, "call_id");
                let name = string_field(data, "name");
                let arguments = data
                    .and_then(|value| value.get("input"))
                    .filter(|value| value.is_object())
                    .cloned()
                    .unwrap_or(Value::Null);
                let mut message = Message::new(Role::Assistant, vec![]);
                message.tool_calls = vec![ToolCall::new(call_id, name, arguments)];
                out.push(message);
            }
            "tool_result" => {
                let call_id = string_field(data, "call_id");
                let content = string_field(data, "output");
                let mut message = Message::tool(call_id, content);
                message.name = Some(string_field(data, "name"));
                out.push(message);
            }
            _ => {}
        }
    }
    out
}

fn parts_from_data(data: Option<&Value>) -> Vec<ContentPart> {
    let Some(items) = data
        .and_then(|value| value.get("parts"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        let Some(map) = item.as_object() else {
            continue;
        };
        // v1 turn log: skip base64 image blobs.
        if map
            .get("data")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.is_empty())
        {
            continue;
        }
        let typ = map.get("type").and_then(Value::as_str).unwrap_or_default();
        if typ == "text" {
            if let Some(text) = map.get("text").and_then(Value::as_str) {
                if !text.is_empty() {
                    out.push(ContentPart::text(text));
                }
            }
        }
    }
    out
}

pub fn entry_with_seq(entry: &Value, seq: u64) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("seq".into(), json!(seq));
    if let Some(typ) = entry.get("type") {
        map.insert("type".into(), typ.clone());
    }
    if let Some(data) = entry.get("data") {
        map.insert("data".into(), data.clone());
    }
    Value::Object(map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recovery::{close_incomplete_tool_pairs, MemoryRecoveryStore, RecoveryStore};
    use crate::runner::EventSink;
    use crate::trace::TraceEventSink;
    use std::sync::Arc;

    #[test]
    fn trim_filters_trailing_unfinished_and_partial_tool_pairs() {
        let entries = vec![
            json!({"type":"user","data":{"content":"go"}}),
            json!({"type":"assistant","data":{"content":"work","tool_calls":[
                {"id":"c1","name":"read_file","arguments":{"path":"a"}},
                {"id":"c2","name":"read_file","arguments":{"path":"b"}}
            ]}}),
            json!({"type":"tool_result","data":{"call_id":"c1","name":"read_file","output":"one"}}),
            json!({"type":"tool_result","data":{"call_id":"orphan","name":"read_file","output":"x"}}),
            json!({"type":"assistant","data":{"tool_calls":[{"id":"c3","name":"write","arguments":{}}]}}),
        ];
        let trimmed = trimmed_turn_entries(&entries);
        assert_eq!(trimmed.len(), 3);
        assert_eq!(
            trimmed[1]["data"]["tool_calls"].as_array().unwrap().len(),
            1
        );
        assert_eq!(trimmed[1]["data"]["tool_calls"][0]["id"], "c1");
        assert_eq!(trimmed[2]["data"]["call_id"], "c1");

        let messages = entries_to_messages(&entries);
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[1].tool_calls.len(), 1);
        assert_eq!(messages[2].tool_call_id.as_deref(), Some("c1"));
    }

    #[test]
    fn legacy_tool_call_and_incomplete_listing_match_go() {
        let entries = vec![
            json!({"type":"user","data":{"content":"go"}}),
            json!({"type":"tool_call","data":{"call_id":"legacy","name":"read_file","input":{"path":"a"}}}),
            json!({"type":"tool_result","data":{"call_id":"legacy","name":"read_file","output":"ok"}}),
            json!({"type":"assistant","data":{"content":"next","tool_calls":[
                {"id":"open-1","name":"write","arguments":{"path":"b"}}
            ]}}),
        ];
        let incomplete = list_incomplete_tool_calls(&entries);
        assert_eq!(incomplete.len(), 1);
        assert_eq!(incomplete[0].call_id, "open-1");
        assert_eq!(incomplete[0].name, "write");
        let messages = entries_to_messages(&entries);
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[1].role, Role::Assistant);
        assert_eq!(messages[1].tool_calls[0].id, "legacy");
        assert_eq!(messages[2].role, Role::Tool);
    }

    #[test]
    fn duplicate_call_ids_are_scoped_to_their_assistant_and_recover_idempotently() {
        let store = Arc::new(MemoryRecoveryStore::default());
        store.set_entries(
            "turn-1",
            vec![
                json!({"type":"user","data":{"content":"go"}}),
                json!({"type":"assistant","data":{"content":"first","tool_calls":[
                    {"id":"shared","name":"read_file","arguments":{"path":"first"}}
                ]}}),
                json!({"type":"tool_result","data":{"call_id":"shared","name":"read_file","output":"first result"}}),
                json!({"type":"assistant","data":{"content":"second","tool_calls":[
                    {"id":"shared","name":"read_file","arguments":{"path":"second"}}
                ]}}),
            ],
        );
        let incomplete = list_incomplete_tool_calls(&store.entries("turn-1"));
        assert_eq!(incomplete.len(), 1);
        assert_eq!(incomplete[0].input["path"], "second");
        let stream = Arc::new(TraceEventSink::default());
        close_incomplete_tool_pairs(store.as_ref(), stream.as_ref(), "session-1", "turn-1");
        close_incomplete_tool_pairs(store.as_ref(), stream.as_ref(), "session-1", "turn-1");
        let messages = entries_to_messages(&store.entries("turn-1"));
        assert_eq!(messages.len(), 5);
        assert_eq!(messages[1].text_content(), "first");
        assert_eq!(messages[2].text_content(), "first result");
        assert_eq!(messages[3].text_content(), "second");
        assert_eq!(messages[4].text_content(), "expired (process restarted)");
        assert_eq!(
            stream
                .events()
                .iter()
                .filter(|event| event["type"] == "tool.error")
                .count(),
            1
        );
    }

    #[test]
    fn duplicate_ids_inside_one_batch_close_every_invocation() {
        let store = Arc::new(MemoryRecoveryStore::default());
        store.set_entries(
            "turn-1",
            vec![
                json!({"type":"user","data":{"content":"go"}}),
                json!({"type":"assistant","data":{"tool_calls":[
                    {"id":"shared","name":"read_file","arguments":{"path":"a"}},
                    {"id":"shared","name":"write","arguments":{"path":"b"}}
                ]}}),
            ],
        );
        assert_eq!(
            list_incomplete_tool_calls(&store.entries("turn-1")).len(),
            2
        );
        let stream = Arc::new(TraceEventSink::default());
        close_incomplete_tool_pairs(store.as_ref(), stream.as_ref(), "session-1", "turn-1");
        let messages = entries_to_messages(&store.entries("turn-1"));
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[2].name.as_deref(), Some("read_file"));
        assert_eq!(messages[3].name.as_deref(), Some("write"));
        assert!(list_incomplete_tool_calls(&store.entries("turn-1")).is_empty());
    }

    #[test]
    fn late_results_reorder_to_their_owner_and_empty_ids_are_dropped() {
        let entries = vec![
            json!({"type":"user","data":{"content":"weather"}}),
            json!({"type":"assistant","data":{"tool_calls":[
                {"id":"http1","name":"http_request","arguments":{"url":"x"}}
            ]}}),
            json!({"type":"tool_result","data":{"call_id":"foreign","name":"delegate_agent","output":"leak"}}),
            json!({"type":"assistant","data":{"tool_calls":[
                {"id":"read1","name":"read_file","arguments":{"path":"y"}}
            ]}}),
            json!({"type":"tool_result","data":{"call_id":"read1","name":"read_file","output":"file"}}),
            json!({"type":"assistant","data":{"content":"office done"}}),
            json!({"type":"tool_result","data":{"call_id":"http1","name":"http_request","output":"weather-json"}}),
            json!({"type":"tool_result","data":{"call_id":"","name":"read_file","output":"empty"}}),
            json!({"type":"assistant","data":{"content":"forecast"}}),
        ];
        let messages = entries_to_messages(&entries);
        assert_eq!(messages.len(), 7);
        assert_eq!(messages[2].text_content(), "weather-json");
        assert_eq!(messages[3].tool_calls[0].id, "read1");
        assert_eq!(messages[4].text_content(), "file");
        assert_eq!(messages[5].text_content(), "office done");
        assert_eq!(messages[6].text_content(), "forecast");
    }

    #[test]
    fn close_incomplete_pairs_is_idempotent_and_keeps_ui_and_jsonl_in_sync() {
        let store = Arc::new(MemoryRecoveryStore::default());
        store.set_entries(
            "turn-1",
            vec![
                json!({"type":"user","data":{"content":"go"}}),
                json!({"type":"assistant","data":{"tool_calls":[
                    {"id":"call-1","name":"write","arguments":{"path":"a"}}
                ]}}),
            ],
        );
        let stream = Arc::new(TraceEventSink::default());
        stream.publish(
            "session-1",
            "turn-1",
            "tool.pending",
            json!({"callId":"call-1","name":"write","status":"pending","input":{"path":"a"}}),
        );
        close_incomplete_tool_pairs(store.as_ref(), stream.as_ref(), "session-1", "turn-1");
        close_incomplete_tool_pairs(store.as_ref(), stream.as_ref(), "session-1", "turn-1");
        let entries = store.entries("turn-1");
        assert_eq!(
            entries
                .iter()
                .filter(|entry| entry["type"] == "tool_result")
                .count(),
            1
        );
        assert_eq!(entries[2]["data"]["output"], "expired (process restarted)");
        let events = stream.events();
        assert_eq!(
            events
                .iter()
                .filter(|event| event["type"] == "tool.error")
                .count(),
            1
        );
        assert_eq!(events.last().unwrap()["payload"]["input"]["path"], "a");
    }
}
