use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use agent_core::{ToolContext, Workspace, WorkspaceContext};
use path_clean::PathClean;

pub(crate) struct TestWorkspace {
    context: WorkspaceContext,
}

impl TestWorkspace {
    pub(crate) fn new(root: impl Into<PathBuf>) -> Self {
        let root = root.into().clean();
        std::fs::create_dir_all(&root).expect("test workspace root");
        Self {
            context: WorkspaceContext {
                root,
                ..Default::default()
            },
        }
    }
    #[cfg(test)]
    pub(crate) fn with_accessible_directories(
        mut self,
        directories: Vec<agent_core::WorkspaceDirectory>,
    ) -> Self {
        self.context.accessible_directories = directories;
        self
    }

    pub(crate) fn tool_context(
        root: impl Into<PathBuf>,
        project_id: &str,
        turn_id: &str,
    ) -> ToolContext {
        let workspace: Arc<dyn Workspace> = Arc::new(Self::new(root));
        ToolContext {
            project_id: project_id.into(),
            turn_id: turn_id.into(),
            workspace: Some(workspace),
            ..Default::default()
        }
    }
}

impl Workspace for TestWorkspace {
    fn context(&self) -> &WorkspaceContext {
        &self.context
    }
    fn resolve_path(&self, path: &str, mutable: bool) -> Result<PathBuf, String> {
        let root = &self.context.root;
        let path = Path::new(path);
        let target = if path.is_absolute() {
            path.clean()
        } else {
            root.join(path).clean()
        };
        if !target.starts_with(root) {
            return Err("path escapes project directory".into());
        }
        if mutable {
            ensure_no_symlink_escape(root, &target)?;
        }
        Ok(target)
    }
}

fn ensure_no_symlink_escape(root: &Path, target: &Path) -> Result<(), String> {
    let Ok(real_root) = root.canonicalize() else {
        return Ok(());
    };
    let mut probe = target;
    loop {
        if let Ok(real) = probe.canonicalize() {
            if !real.starts_with(&real_root) {
                return Err("path escapes project directory via symlink".into());
            }
            return Ok(());
        }
        let Some(parent) = probe.parent() else {
            return Ok(());
        };
        if parent == probe {
            return Ok(());
        }
        probe = parent;
    }
}
