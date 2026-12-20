use crate::{
    response::{Finish, ToolCallDelta, ToolCallFinished, ToolCallStarted},
    usage::Usage,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum ChatEvent {
    Started {
        id: Option<String>,
        model: Option<String>,
    },
    TextDelta(String),
    ReasoningDelta(String),
    ReasoningSignature(String),
    RedactedReasoning(String),
    ToolCallStarted(ToolCallStarted),
    ToolCallArgumentsDelta(ToolCallDelta),
    ToolCallFinished(ToolCallFinished),
    Usage(Usage),
    Finished(Finish),
}
