//! Protocol-neutral LLM chat contracts shared by the agent runtime and providers.
//!
//! This crate deliberately contains no wire protocol, dialect serialization,
//! provider metadata, catalog, or settings logic.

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
