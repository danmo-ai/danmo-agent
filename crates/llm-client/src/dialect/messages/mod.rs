use crate::{
    dialect::{AnthropicEffortLocation, DialectSpec, ReasoningDialect, SoftErrorRule},
    protocol::Protocol,
};
pub(crate) fn builtins() -> Vec<DialectSpec> {
    let mut minimax = DialectSpec::new(
        Protocol::AnthropicMessages,
        "minimax",
        ReasoningDialect::AnthropicAdaptive {
            effort_location: AnthropicEffortLocation::OutputConfig,
        },
    )
    .replay_reasoning();
    minimax.response.soft_error = SoftErrorRule::MiniMaxBaseResp;
    vec![
        DialectSpec::new(
            Protocol::AnthropicMessages,
            "standard",
            ReasoningDialect::AnthropicAdaptive {
                effort_location: AnthropicEffortLocation::TopLevel,
            },
        )
        .replay_reasoning(),
        minimax,
    ]
}
