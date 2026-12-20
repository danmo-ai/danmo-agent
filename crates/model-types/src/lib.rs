//! Protocol-neutral model contracts for chat and media generation.
//!
//! Chat contracts cover the agent runtime and providers; media types cover
//! image, video, and speech jobs. This crate never contacts models.dev or
//! vendor APIs.

pub mod dialect;
pub mod effective;
pub mod model;
pub mod parameters;
pub mod protocol;
pub mod request;
pub mod response;
pub mod usage;

pub use dialect::DialectId;
pub use effective::{EffectiveChatParameters, EffectiveParameter, EffectiveReasoning};
pub use model::{ModelLimitSources, ModelProfile};
pub use parameters::ParameterSource;
pub use protocol::Protocol;
pub use request::*;
pub use response::*;
pub use usage::Usage;

pub mod media;

pub use media::*;
