use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Protocol {
    OpenAiChat,
    OpenAiResponses,
    AnthropicMessages,
    GeminiGenerateContent,
}

impl Protocol {
    pub const ALL: [Self; 4] = [
        Self::OpenAiChat,
        Self::OpenAiResponses,
        Self::AnthropicMessages,
        Self::GeminiGenerateContent,
    ];
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiChat => "openai_chat",
            Self::OpenAiResponses => "openai_responses",
            Self::AnthropicMessages => "anthropic_messages",
            Self::GeminiGenerateContent => "gemini",
        }
    }
    pub fn from_metadata_api(value: &str) -> Option<Self> {
        match value {
            "chat-completions" | "completions" | "openai_chat" => Some(Self::OpenAiChat),
            "responses" | "openai_responses" => Some(Self::OpenAiResponses),
            "messages" | "anthropic_messages" => Some(Self::AnthropicMessages),
            "generate-content" | "gemini" => Some(Self::GeminiGenerateContent),
            _ => None,
        }
    }
}
