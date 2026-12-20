//! Chat and media generation client.
//!
//! Chat speaks the protocol/dialect wire contracts behind the `chat` feature;
//! image, video, and speech speak vendor-native protocols behind their media
//! features. Model metadata is supplied by the caller. The crate never
//! contacts models.dev or updates a model catalog; MetadataAdapter isolates
//! the client from any particular metadata source. The host owns catalog
//! fetch, cache, and credentials.

pub use model_types as types;

#[cfg(feature = "chat")]
pub mod client;
#[cfg(feature = "chat")]
pub mod dialect;
#[cfg(feature = "chat")]
pub mod endpoint;
#[cfg(feature = "chat")]
pub mod error;
#[cfg(feature = "chat")]
pub mod event;
#[cfg(feature = "chat")]
pub mod metadata;
#[cfg(feature = "chat")]
pub mod prepare;
#[cfg(feature = "chat")]
pub mod protocol;
#[cfg(feature = "chat")]
pub mod request;
#[cfg(feature = "chat")]
pub mod resolver;
#[cfg(feature = "chat")]
pub mod response;
#[cfg(feature = "chat")]
pub mod retry;
#[cfg(feature = "chat")]
pub mod sse;
#[cfg(feature = "chat")]
pub mod usage;

#[cfg(feature = "chat")]
pub use client::{ChatStream, LlmClient, LlmClientBuilder, Timeouts};
#[cfg(feature = "chat")]
pub use dialect::{DialectId, DialectRegistry, DialectSpec};
#[cfg(feature = "chat")]
pub use endpoint::{AuthStyle, Credential, EndpointOverride, EndpointSpec};
#[cfg(feature = "chat")]
pub use error::{Error, Result};
#[cfg(feature = "chat")]
pub use event::ChatEvent;
#[cfg(feature = "chat")]
pub use metadata::{
    IdentityAdapter, MetadataAdapter, ModelParameterSources, NormalizedModelParameters,
    NormalizedReasoningParameters, ParameterSource, ProviderMetadata, ProviderModelMetadata,
    DEFAULT_CONTEXT_WINDOW, DEFAULT_MAX_OUTPUT_TOKENS, DEFAULT_REASONING_EFFORT,
    DEFAULT_REASONING_EFFORTS,
};
#[cfg(feature = "chat")]
pub use prepare::{EffectiveChatParameters, EffectiveParameter, EffectiveReasoning, PreparedChat};
#[cfg(feature = "chat")]
pub use protocol::Protocol;
#[cfg(feature = "chat")]
pub use request::*;
#[cfg(feature = "chat")]
pub use resolver::{ModelRef, ResolveOptions, ResolvedModel, Resolver};
#[cfg(feature = "chat")]
pub use response::*;
#[cfg(feature = "chat")]
pub use retry::RetryPolicy;
#[cfg(feature = "chat")]
pub use usage::Usage;

#[cfg(any(feature = "image", feature = "video", feature = "speech"))]
pub mod media;

#[cfg(any(feature = "image", feature = "video", feature = "speech"))]
pub use media::{
    builtin_registry, AlibabaImage, AlibabaSpeech, AlibabaVideoSynthesis, DanmoMake,
    EndpointFlavor, MediaClient, MediaClientBuilder, MediaEndpoint, MediaError, MediaHttpRequest,
    MediaProtocol, MediaRegistry, MediaRequest, MiniMaxHailuoVideo, MiniMaxImage, MiniMaxSpeech,
    OpenAIImage, OpenAISpeech, VolcengineImage, VolcengineSpeech, VolcengineVideo,
};
