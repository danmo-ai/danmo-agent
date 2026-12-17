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
    pub role: String,
    pub content: String,
    pub attachments: Vec<AgentAttachment>,
    pub name: String,
    pub tool_call_id: String,
    pub tool_calls: Vec<AgentToolCall>,
    pub reasoning: String,
    pub reasoning_signature: String,
    pub redacted_reasoning: String,
}
