use std::{path::PathBuf, sync::Arc};

use serde::{Deserialize, Serialize};

use crate::{RunResolveContext, TurnPathEntry};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceAccess {
    #[default]
    ReadOnly,
    ReadWrite,
}

impl WorkspaceAccess {
    pub fn is_writable(self) -> bool {
        matches!(self, Self::ReadWrite)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::ReadWrite => "read_write",
        }
    }
}

/// A user-configured directory available alongside the main workspace.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct WorkspaceDirectory {
    pub id: String,
    pub alias: String,
    pub path: PathBuf,
    pub description: String,
    pub access: WorkspaceAccess,
}

/// Resolved workspace facts for one turn/tool execution.
#[derive(Debug, Clone, Default)]
pub struct WorkspaceContext {
    /// The sole default working directory for relative paths and commands.
    pub root: PathBuf,
    pub accessible_directories: Vec<WorkspaceDirectory>,
}

/// Host-provided workspace boundary. Agent tools depend on this abstraction only.
pub trait Workspace: Send + Sync {
    fn context(&self) -> &WorkspaceContext;
    fn resolve_path(&self, path: &str, mutable: bool) -> Result<PathBuf, String>;
    /// Resolves a read-only path. Hosts may allow read-only trees outside the
    /// project root (for example bundled/plugin scripts).
    fn resolve_read_path(&self, path: &str) -> Result<PathBuf, String> {
        self.resolve_path(path, false)
    }
}

/// Host composition hook that maps a run context to a workspace implementation.
pub trait WorkspaceResolver: Send + Sync {
    fn resolve(&self, context: &RunResolveContext) -> Option<Arc<dyn Workspace>>;
}

/// Narrow execution context passed to tool handlers. Runtime-only fields such as
/// model messages, tool schemas and steer queues deliberately never appear here.
#[derive(Clone, Default)]
pub struct ToolContext {
    pub session_id: String,
    pub turn_id: String,
    pub call_id: String,
    pub call_slot: usize,
    pub agent_id: String,
    pub agent_mode: String,
    pub project_id: String,
    pub settings_scope: String,
    pub provider_id: String,
    pub model_id: String,
    pub context: String,
    pub plan_mode: bool,
    pub model_profile: model_types::ModelProfile,
    pub turn_path: Vec<TurnPathEntry>,
    pub workspace: Option<Arc<dyn Workspace>>,
    pub network_approved: bool,
    pub approved_domain: String,
    pub approval_scope: String,
}

impl ToolContext {
    pub fn from_resolve(context: &RunResolveContext) -> Self {
        Self {
            session_id: context.external_session_id.clone(),
            turn_id: context.external_turn_id.clone(),
            call_id: String::new(),
            call_slot: 0,
            agent_id: context.agent_id.clone(),
            agent_mode: context.agent_mode.clone(),
            project_id: context.project_id.clone(),
            settings_scope: context.settings_scope.clone(),
            provider_id: context.provider_id.clone(),
            model_id: context.model_id.clone(),
            context: context.context.clone(),
            plan_mode: context.plan_mode,
            model_profile: model_types::ModelProfile::default(),
            turn_path: context.turn_path.clone(),
            workspace: None,
            network_approved: false,
            approved_domain: String::new(),
            approval_scope: String::new(),
        }
    }

    pub fn require_workspace(&self) -> Result<&Arc<dyn Workspace>, String> {
        self.workspace
            .as_ref()
            .ok_or_else(|| "workspace is not configured for this run".to_string())
    }

    pub fn model_ref(&self) -> String {
        format!("{}/{}", self.provider_id, self.model_id)
    }

    pub fn supports_vision(&self) -> bool {
        self.model_id.trim().is_empty() || self.model_profile.supports_vision
    }

    /// JSON payload carried to out-of-process tool hosts (ToolBridge / legacy
    /// ToolExecutor / HTTP executors). Field names match the former injected
    /// `__*` argument convention but the values are now typed and explicit.
    pub fn bridge_context(&self) -> serde_json::Value {
        serde_json::json!({
            "__session_id": self.session_id,
            "__turn_id": self.turn_id,
            "__call_id": self.call_id,
            "__agent_id": self.agent_id,
            "__agent_mode": self.agent_mode,
            "__project_id": self.project_id,
            "__model_id": self.model_ref(),
            "__settings_scope": self.settings_scope,
            "__context": self.context,
            "__plan_mode": self.plan_mode,
            "__turn_path": serde_json::to_value(&self.turn_path).unwrap_or_else(|_| serde_json::json!([])),
        })
    }
}
