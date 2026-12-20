use std::time::Duration;

use serde_json::Value;

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("invalid model metadata: {0}")]
    InvalidMetadata(String),
    #[error("invalid chat request: {0}")]
    InvalidRequest(String),
    #[error("model {model} was released at {release_date}, before the supported cutoff {cutoff}")]
    ModelOutsideSupportedWindow {
        model: String,
        release_date: String,
        cutoff: &'static str,
    },
    #[error("unsupported protocol: {0}")]
    UnsupportedProtocol(String),
    #[error("unsupported dialect: {0}")]
    UnsupportedDialect(String),
    #[error("model {model} does not support {capability}")]
    UnsupportedCapability { model: String, capability: String },
    #[error("metadata conflict: {0}")]
    MetadataConflict(String),
    #[error("unknown dialect binding: {0}")]
    UnknownDialect(String),
    #[error("transport error: {0}")]
    Transport(#[from] reqwest::Error),
    #[error("{kind} timeout after {duration:?}")]
    Timeout {
        kind: &'static str,
        duration: Duration,
    },
    #[error("request was cancelled")]
    Cancelled,
    #[error("{}", format_http_error(*status, raw_body))]
    Http {
        status: u16,
        message: String,
        request_id: Option<String>,
        retry_after: Option<Duration>,
        body: Box<Value>,
        raw_body: String,
    },
    #[error("provider error {code:?}: {message}")]
    Provider {
        code: Option<String>,
        kind: Option<String>,
        message: String,
        body: Box<Value>,
    },
    #[error("provider returned an error in a successful HTTP response: {message}")]
    SoftError { message: String, body: Box<Value> },
    #[error("could not decode {protocol} response: {message}")]
    Decode { protocol: String, message: String },
    #[error("stream error: {0}")]
    Stream(String),
    #[error("invalid tool arguments: {message}")]
    ToolArguments { message: String, raw: String },
    #[error("invalid endpoint: {0}")]
    Endpoint(String),
}

fn truncate_http_body(body: &str) -> String {
    if body.len() <= 200 {
        body.to_string()
    } else {
        let mut end = 200;
        while !body.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...", &body[..end])
    }
}

fn format_http_error(status: u16, raw_body: &str) -> String {
    match status {
        401 => "authentication failed (401): check your API key".into(),
        403 => format!("access forbidden (403): {}", truncate_http_body(raw_body)),
        429 => "rate limit exceeded (429): please retry after a short wait".into(),
        413 => "request too large (413): context length exceeded".into(),
        400 => {
            if raw_body.contains("context_length") || raw_body.contains("maximum context") {
                "context length exceeded: reduce input or use a model with larger context".into()
            } else {
                format!("bad request (400): {}", truncate_http_body(raw_body))
            }
        }
        500 => format!(
            "provider internal error (500): {}",
            truncate_http_body(raw_body)
        ),
        other => format!("llm http {}: {}", other, truncate_http_body(raw_body)),
    }
}

impl Error {
    pub(crate) fn decode(protocol: impl Into<String>, error: impl std::fmt::Display) -> Self {
        Self::Decode {
            protocol: protocol.into(),
            message: error.to_string(),
        }
    }
}
