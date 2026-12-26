use crate::AgentAttachment;
use model_types::GenerationOptions;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AgentCheckpoint {
    pub session_id: String,
    pub turn_id: String,
    pub summary: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub todos: Vec<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub file_changes: Vec<Value>,
    #[serde(skip_serializing_if = "is_zero_i64")]
    pub file_change_log_seq: i64,
    pub turn_count: usize,
    pub token_estimate: u64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub retain_from_turn_id: String,
    /// Inclusive source model ordinal. Zero retains the entire anchor turn.
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub retain_from_ordinal: u64,
}

fn is_zero_i64(value: &i64) -> bool {
    *value == 0
}

fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TurnPathEntry {
    pub turn_id: String,
    pub agent_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ModelSelection {
    /// Host-owned configured provider instance, not a models.dev vendor ID.
    pub provider_config_id: String,
    pub model_id: String,
    /// Opaque host settings/tenant scope.
    pub scope: String,
}

impl ModelSelection {
    pub fn new(provider_config_id: impl Into<String>, model_id: impl Into<String>) -> Self {
        Self {
            provider_config_id: provider_config_id.into(),
            model_id: model_id.into(),
            scope: String::new(),
        }
    }

    pub fn model_ref(&self) -> String {
        format!("{}/{}", self.provider_config_id, self.model_id)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SubmitRun {
    pub command_id: String,
    pub external_session_id: String,
    pub external_turn_id: String,
    #[serde(default)]
    pub parent_run_id: String,
    pub agent_id: String,
    pub agent_mode: String,
    pub model: ModelSelection,
    pub generation: GenerationOptions,
    pub project_id: String,
    pub skill_grants: Vec<String>,
    pub plan_mode: bool,
    pub goal: String,
    pub attachments: Vec<AgentAttachment>,
    pub system_prompt: String,
    #[serde(default)]
    pub runtime_environment: String,
    pub checkpoint: String,
    #[serde(default)]
    pub checkpoint_todos: Vec<Value>,
    #[serde(default)]
    pub checkpoint_file_changes: Vec<Value>,
    pub context: String,
    pub max_steps: usize,
    pub tool_grants: Vec<String>,
    pub turn_path: Vec<TurnPathEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunAccepted {
    pub run_id: String,
    pub command_id: String,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunResult {
    pub run_id: String,
    pub status: String,
    pub summary: String,
    pub confidence: f64,
    pub steps_used: usize,
    pub max_prompt_tokens: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunRecord {
    pub id: String,
    pub command_id: String,
    pub request: SubmitRun,
    #[serde(default, skip_serializing)]
    pub provider_snapshot: Option<Value>,
    #[serde(default)]
    pub model_profile: model_types::ModelProfile,
    pub status: String,
    pub result: Option<RunResult>,
    pub created_at: u64,
    pub updated_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentToolResultRecall {
    pub turn_id: String,
    pub call_id: String,
    pub tool_name: String,
    pub output: String,
    pub ingest_truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelHistoryEntry {
    #[serde(default)]
    pub entry_id: u64,
    pub run_id: String,
    pub ordinal: u64,
    #[serde(rename = "type")]
    pub kind: String,
    pub data: Value,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn checkpoint_json_omitempty_shape() {
        let checkpoint = AgentCheckpoint {
            session_id: "session-1".into(),
            turn_id: "turn-1".into(),
            summary: "handoff".into(),
            turn_count: 4,
            token_estimate: 20,
            ..Default::default()
        };
        let value = serde_json::to_value(&checkpoint).unwrap();
        assert_eq!(
            value,
            json!({
                "sessionId": "session-1",
                "turnId": "turn-1",
                "summary": "handoff",
                "turnCount": 4,
                "tokenEstimate": 20,
            })
        );
        let round_trip: AgentCheckpoint = serde_json::from_value(value).unwrap();
        assert_eq!(round_trip, checkpoint);
    }
}
