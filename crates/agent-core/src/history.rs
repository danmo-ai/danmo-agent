use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentAttachment {
    #[serde(rename = "type")]
    pub kind: String,
    pub name: String,
    #[serde(rename = "mimeType")]
    pub mime_type: String,
    pub data: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentMessage {
    #[serde(skip)]
    pub entry_id: u64,
    pub role: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub media: Vec<model_types::ContentPart>,
    pub content: String,
    pub attachments: Vec<AgentAttachment>,
    pub name: String,
    pub tool_call_id: String,
    pub tool_calls: Vec<AgentToolCall>,
    pub reasoning: String,
    pub reasoning_signature: String,
    pub redacted_reasoning: String,
}

/// Only file mutation tools have known large payloads with a readable source.
pub fn is_file_mutation(name: &str) -> bool {
    matches!(name, "write" | "edit" | "edit_batch" | "apply_patch")
}

/// Describe an already recorded call without copying its file body or patch.
pub fn file_mutation_preview(
    entry_id: u64,
    call_id: &str,
    name: &str,
    args: &Value,
) -> Option<String> {
    if entry_id == 0 || call_id.is_empty() || !is_file_mutation(name) {
        return None;
    }
    let field_len = |value: &Value, key: &str| value[key].as_str().map_or(0, str::len);
    let edit_bytes = |edit: &Value| field_len(edit, "oldString") + field_len(edit, "newString");
    let edits = args["edits"].as_array();
    let bytes = match name {
        "write" => field_len(args, "content"),
        "edit" => edit_bytes(args),
        "edit_batch" => edits?.iter().map(edit_bytes).sum(),
        "apply_patch" => field_len(args, "patch"),
        _ => return None,
    };
    if bytes <= 4096 {
        return None;
    }
    let patch = args["patch"].as_str().unwrap_or_default();
    let candidates = args["path"]
        .as_str()
        .into_iter()
        .chain(
            edits
                .into_iter()
                .flatten()
                .filter_map(|edit| edit["path"].as_str()),
        )
        .chain(patch.lines().filter_map(|line| {
            [
                "*** Add File: ",
                "*** Update File: ",
                "*** Delete File: ",
                "*** Move to: ",
                "+++ ",
                "--- ",
            ]
            .into_iter()
            .find_map(|prefix| line.strip_prefix(prefix))
        }));
    let mut paths = Vec::new();
    for path in candidates {
        let mut end = path.len().min(160);
        while !path.is_char_boundary(end) {
            end -= 1;
        }
        let path = &path[..end];
        if !paths.contains(&path) {
            paths.push(path);
        }
        if paths.len() == 4 {
            break;
        }
    }
    let reference = serde_json::json!({"entry_id":entry_id,"arguments_for":call_id,"offset":0});
    Some(format!(
        "Recorded {name}, paths {}, file payload {bytes} bytes. Original arguments: recall_history {reference}.",
        serde_json::json!(paths)
    ))
}
