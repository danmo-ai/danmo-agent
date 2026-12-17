use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    Read,
    Plan,
    Interaction,
    Delegate,
    Utility,
    Write,
    Execute,
    External,
    #[default]
    Unknown,
}
impl ToolKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Plan => "plan",
            Self::Interaction => "interaction",
            Self::Delegate => "delegate",
            Self::Utility => "utility",
            Self::Write => "write",
            Self::Execute => "execute",
            Self::External => "external",
            Self::Unknown => "unknown",
        }
    }
    pub fn plan_allowed(self) -> bool {
        matches!(
            self,
            Self::Read | Self::Plan | Self::Interaction | Self::Delegate | Self::Utility
        )
    }
    pub fn requires_approval(self) -> bool {
        matches!(self, Self::Execute | Self::External | Self::Unknown)
    }
    pub fn parse(value: &str) -> Self {
        match value {
            "read" => Self::Read,
            "plan" => Self::Plan,
            "interaction" => Self::Interaction,
            "delegate" => Self::Delegate,
            "utility" => Self::Utility,
            "write" => Self::Write,
            "execute" => Self::Execute,
            "external" => Self::External,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolAccess {
    FilesystemRead,
    FilesystemWrite,
    NetworkRead,
    NetworkWrite,
    Process,
    Secret,
    ExternalState,
}
impl ToolAccess {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::FilesystemRead => "filesystem_read",
            Self::FilesystemWrite => "filesystem_write",
            Self::NetworkRead => "network_read",
            Self::NetworkWrite => "network_write",
            Self::Process => "process",
            Self::Secret => "secret",
            Self::ExternalState => "external_state",
        }
    }
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "filesystem_read" => Self::FilesystemRead,
            "filesystem_write" => Self::FilesystemWrite,
            "network_read" => Self::NetworkRead,
            "network_write" => Self::NetworkWrite,
            "process" => Self::Process,
            "secret" => Self::Secret,
            "external_state" => Self::ExternalState,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolTrust {
    TrustedLocal,
    VerifiedRemote,
    #[default]
    Untrusted,
}
impl ToolTrust {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TrustedLocal => "trusted_local",
            Self::VerifiedRemote => "verified_remote",
            Self::Untrusted => "untrusted",
        }
    }
    pub fn parse(value: &str) -> Self {
        match value {
            "trusted_local" => Self::TrustedLocal,
            "verified_remote" => Self::VerifiedRemote,
            _ => Self::Untrusted,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolClassification {
    pub kind: ToolKind,
    pub access: Vec<ToolAccess>,
    pub trust: ToolTrust,
}
impl ToolClassification {
    pub fn plan_allowed(&self) -> bool {
        self.kind.plan_allowed() && self.trust != ToolTrust::Untrusted
    }
    pub fn requires_approval(&self) -> bool {
        self.kind.requires_approval() || self.trust == ToolTrust::Untrusted
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classification_drives_plan_and_approval_without_tool_ids() {
        let read = ToolClassification {
            kind: ToolKind::Read,
            access: vec![ToolAccess::FilesystemRead],
            trust: ToolTrust::TrustedLocal,
        };
        assert!(read.plan_allowed());
        assert!(!read.requires_approval());
        let write = ToolClassification {
            kind: ToolKind::Write,
            trust: ToolTrust::TrustedLocal,
            ..Default::default()
        };
        assert!(!write.plan_allowed());
        assert!(!write.requires_approval());
        let execute = ToolClassification {
            kind: ToolKind::Execute,
            trust: ToolTrust::TrustedLocal,
            ..Default::default()
        };
        assert!(execute.requires_approval());
        let untrusted_read = ToolClassification {
            kind: ToolKind::Read,
            trust: ToolTrust::Untrusted,
            ..Default::default()
        };
        assert!(!untrusted_read.plan_allowed());
        assert!(untrusted_read.requires_approval());
        assert!(!ToolClassification::default().plan_allowed());
        assert!(ToolClassification::default().requires_approval());
    }
}
