use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SkillDescriptor {
    /// Skill id shown to the model (`<available_skills><id>`), matching Go's
    /// skill folder id when available.
    pub id: String,
    /// Opaque logical path used for `read_skill` lookups. Only SkillProvider interprets it.
    pub path: String,
    pub name: String,
    pub description: String,
    pub tool_ids: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SkillToolBinding {
    pub tool_id: String,
    pub risk_level: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SkillSnapshot {
    pub skills: Vec<SkillDescriptor>,
    pub tool_bindings: Vec<SkillToolBinding>,
    pub spec_version: u64,
    pub spec_hash: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RunResolveContext {
    pub external_session_id: String,
    pub external_turn_id: String,
    pub agent_id: String,
    pub agent_mode: String,
    pub project_id: String,
    pub settings_scope: String,
    pub provider_id: String,
    pub model_id: String,
    pub context: String,
    pub plan_mode: bool,
    pub turn_path: Vec<crate::TurnPathEntry>,
    pub skill_grants: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SkillReadRequest {
    pub scope: RunResolveContext,
    pub path: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillResource {
    pub content: String,
}
