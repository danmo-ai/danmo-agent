use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const JOURNAL_MODEL: u32 = 1;
pub const JOURNAL_TIMELINE: u32 = 2;

#[derive(Debug, Clone, PartialEq)]
pub struct NewJournalEntry {
    pub kind: String,
    pub payload: Value,
    pub model: bool,
    pub timeline: bool,
}
impl NewJournalEntry {
    pub fn timeline(kind: &str, payload: Value) -> Self {
        Self {
            kind: kind.into(),
            payload,
            model: false,
            timeline: true,
        }
    }
    pub fn model(kind: &str, payload: Value, timeline: bool) -> Self {
        Self {
            kind: kind.into(),
            payload,
            model: true,
            timeline,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JournalEntry {
    pub id: u64,
    pub session_id: String,
    pub run_id: String,
    pub run_seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_ordinal: Option<u64>,
    #[serde(rename = "type")]
    pub kind: String,
    pub schema_version: u32,
    pub flags: u32,
    pub payload: Value,
    pub created_at: u64,
}
impl JournalEntry {
    pub fn in_model_history(&self) -> bool {
        self.flags & JOURNAL_MODEL != 0
            && matches!(
                self.kind.as_str(),
                "user" | "assistant" | "tool_call" | "tool_result"
            )
    }
    pub fn in_timeline(&self) -> bool {
        self.flags & JOURNAL_TIMELINE != 0
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TimelineQuery {
    pub session_id: String,
    pub after: Option<u64>,
    pub before: Option<u64>,
    pub limit: usize,
    pub run_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimelinePageInfo {
    pub has_older: bool,
    pub has_newer: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub older_cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub newer_cursor: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimelinePage {
    pub items: Vec<TimelineItem>,
    pub page: TimelinePageInfo,
    pub sync_cursor: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimelineItem {
    pub id: String,
    pub cursor: String,
    pub session_id: String,
    pub run_id: String,
    pub turn_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_run_id: Option<String>,
    #[serde(rename = "type")]
    pub kind: String,
    pub occurred_at: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<TimelineBlock>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimelineBlock {
    pub key: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calls: Option<Value>,
}

pub fn timeline_cursor(id: u64) -> String {
    id.to_string()
}
