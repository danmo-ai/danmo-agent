//! A protocol/dialect based LLM client.
//!
//! Model metadata is supplied by the caller. The crate never contacts models.dev
//! or updates a model catalog; MetadataAdapter isolates the client from any
//! particular metadata source.

pub mod client;
pub mod dialect;
pub mod endpoint;
pub mod error;
pub mod event;
pub mod metadata;
pub mod prepare;
pub mod protocol;
pub mod request;
pub mod resolver;
pub mod response;
pub mod retry;
pub mod sse;
pub mod usage;

pub use client::{ChatStream, LlmClient, LlmClientBuilder, Timeouts};
pub use dialect::{DialectId, DialectRegistry, DialectSpec};
pub use endpoint::{AuthStyle, Credential, EndpointOverride, EndpointSpec};
pub use error::{Error, Result};
pub use event::ChatEvent;
pub use metadata::{
    IdentityAdapter, MetadataAdapter, ModelParameterSources, ModelsDevV2Adapter,
    NormalizedModelParameters, NormalizedReasoningParameters, ParameterSource, ProviderMetadata,
    ProviderModelMetadata, DEFAULT_CONTEXT_WINDOW, DEFAULT_MAX_OUTPUT_TOKENS,
    DEFAULT_REASONING_EFFORT, DEFAULT_REASONING_EFFORTS,
};
pub use prepare::{EffectiveChatParameters, EffectiveParameter, EffectiveReasoning, PreparedChat};
pub use protocol::Protocol;
pub use request::*;
pub use resolver::{ModelRef, ResolveOptions, ResolvedModel, Resolver};
pub use response::*;
pub use retry::RetryPolicy;
pub use usage::Usage;
