pub mod diff;
mod file_ops;
mod files;
mod fuzzy;
mod patch;
mod search;
#[cfg(test)]
mod test_support;
mod textfile;
mod workspace;

use std::sync::Arc;

use agent_core::{ToolAccess, ToolKind, ToolTrust};
use agent_runtime::ToolHandler;
use agent_tool_registry::ToolDescriptor;
use serde_json::Value;

pub const BUILTIN_TOOL_IDS: [&str; 9] = [
    "workspace_list",
    "read_file",
    "write",
    "edit",
    "edit_batch",
    "apply_patch",
    "file_op",
    "grep",
    "glob",
];

pub fn builtin_tool_ids() -> Vec<String> {
    BUILTIN_TOOL_IDS.into_iter().map(String::from).collect()
}

/// Builds a fresh set of reusable workspace tool handlers. File read-before-write
/// state is shared between the returned tools.
pub fn builtin_tool_definitions() -> Vec<(ToolDescriptor, Arc<dyn ToolHandler>)> {
    let state = Arc::new(files::FileToolState::default());
    let mut definitions = Vec::with_capacity(BUILTIN_TOOL_IDS.len());
    definitions.extend(workspace::definitions());
    definitions.extend(files::definitions(state.clone()));
    definitions.extend(patch::definitions(state.clone()));
    definitions.extend(file_ops::definitions(state.clone()));
    definitions.extend(search::definitions());
    definitions
}

pub(crate) fn tool_entry(
    handler: Arc<dyn ToolHandler>,
    description: &str,
    risk_level: &str,
    kind: ToolKind,
    access: Vec<ToolAccess>,
) -> (ToolDescriptor, Arc<dyn ToolHandler>) {
    let name = handler.name().to_owned();
    let parameters: Value = handler.schema().parameters;
    let descriptor = ToolDescriptor {
        id: name.clone(),
        name: name.clone(),
        description: description.into(),
        parameters,
        risk_level: risk_level.into(),
        kind,
        access,
        trust: ToolTrust::TrustedLocal,
        executor_url: format!("local://{name}"),
        scope: String::new(),
        version: 1,
        enabled: true,
        source: "builtin".into(),
    };
    (descriptor, handler)
}
