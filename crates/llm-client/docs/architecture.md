# Architecture

## Dependency direction

```text
upstream metadata source
        │
        ▼
MetadataAdapter (pure data conversion)
        │
        ▼
ProviderModelMetadata (source-neutral facts)
        │
        ▼
Resolver ──────────────── DialectRegistry (wire behavior)
        │                         │
        └──────── ResolvedModel ──┘
                    │
                    ▼
        ProtocolCodec + DialectSpec
                    │
                    ▼
                 LlmClient
```

The dependency direction never reverses. Metadata adapters do not import protocol codecs or implement provider behavior. Protocol codecs do not know catalog formats. The client has no catalog fetcher or updater.

## MetadataAdapter

`MetadataAdapter` has an associated `Source` and returns `ProviderModelMetadata`. Source-specific DTOs and adapters (including models.dev v2) live in the calling application. `IdentityAdapter` accepts neutral metadata directly. Other formats implement the same trait and can map their fields to ordered API declarations, capabilities, limits and dates.

The adapter does not choose a dialect implementation. It may preserve an explicit protocol declaration from the source, after which the common Resolver and DialectRegistry perform deterministic resolution. A missing binding intentionally selects the protocol's `standard` dialect; an explicitly requested unknown dialect remains an error.

## Normalized defaults

ResolvedModel exposes source-neutral fallback parameters for post-2025 models: 256K context, 32K output and a common reasoning effort ladder when the source omits them. Declared limits, reasoning defaults, effort values and budget bounds take precedence. These values are metadata for UI and application-side context budgeting, not provider-specific hard limits or a shadow dialect policy. History summarization, truncation and compaction remain responsibilities of the calling application.

## Dialect boundary

A DialectSpec owns request reasoning encoding, fixed fields, max-token field, response reasoning field, stream usage behavior, replay behavior, preferred usage adapter and soft-error rule. Named dialects such as `openai_chat/kimi`, `openai_chat/kimi_code` and `openai_chat/kimi_k3` remain distinct even if they share JSON helper functions.

Model capabilities are facts used for request validation. They are not a shadow dialect system. For example, metadata can declare reasoning support; only `kimi_code` defines that disabling its reasoning is invalid, and only `kimi_k3` defines its effort-only request body and off-to-low mapping.

## Effective request parameters

Model-level normalized parameters are available when a client is created. Every typed chat call also creates a PreparedChat, which is the only input to ProtocolCodec. The same effective values are returned in ChatResponse or exposed by ChatStream::effective, while prepare_chat offers a no-network preview.

Dialect effort mapping, provider defaults and protocol-required adjustments are computed once. DeepSeek medium-to-high, Kimi K3 off-to-low, Gemini effort normalization and Anthropic budget-driven max-token changes therefore cannot diverge between application display and the encoded request. ProviderDefault explicitly means that no concrete value was sent. Native requests bypass this normalization and return no effective parameter summary.

## Client and transport sharing

An LlmClient binds one ResolvedModel, credential and transport configuration. Clones share the reqwest client and its connection pool but never per-call mutable state. Separate resolved models use separate lightweight clients; callers can inject the same reqwest::Client into their builders to share pools across providers without a global singleton.

## Network boundary

The only HTTP destination implemented by this crate is the resolved LLM endpoint. There is no models.dev URL, HTTP source, catalog cache directory, refresh timer or fallback download. This keeps resolution deterministic and makes every metadata adapter testable offline.

## Streaming boundary

`chat_stream` performs retries only before successful response headers. Once a stream is returned, transport and decode errors are emitted in sequence and never silently replayed. SSE parsing is incremental, bounded, UTF-8 checked and independent from protocol event decoding. Cancellation interrupts body reads, and dropping the stream drops the response body.