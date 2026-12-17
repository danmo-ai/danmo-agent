use crate::{
    dialect::{DialectSpec, ReasoningDialect},
    protocol::Protocol,
};
pub(crate) fn builtins() -> Vec<DialectSpec> {
    vec![
        DialectSpec::new(
            Protocol::OpenAiResponses,
            "standard",
            ReasoningDialect::ProtocolDefault,
        ),
        DialectSpec::new(
            Protocol::OpenAiResponses,
            "qwen",
            ReasoningDialect::ProtocolDefault,
        )
        .reasoning_field("reasoning_content"),
    ]
}
