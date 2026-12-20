# model-client

[简体中文](README.md) | English

A **Protocol + Dialect** centric Rust LLM client. Model metadata is supplied by the upstream caller; this crate never contacts, updates, or caches models.dev, and never implicitly fetches a model catalog during a model call.

This crate lives at `crates/model-client` in the danmo-agent repository while keeping its own package name and public API. External projects can depend on it directly without depending on the rest of danmo-agent:

```toml
[dependencies]
model-client = { path = "/path/to/danmo-agent/crates/model-client" }
```

## Core boundary

```text
models.dev / database / local config / other model catalogs
                    │ fetched & selected upstream
                    ▼
             MetadataAdapter
                    │ facts only, no dialect branches
                    ▼
          ProviderModelMetadata
                    │
                    ▼
                 Resolver
          Protocol + DialectSpec
                    │
                    ▼
                LlmClient
```

- `ProtocolCodec` implements the standard OpenAI Chat, OpenAI Responses, Anthropic Messages, and Gemini GenerateContent protocols.
- `DialectSpec` describes production differences for DeepSeek, Qwen, Kimi, Kimi Code, Kimi K3, GLM, MiniMax, etc., including reasoning requests, history replay, streaming responses, usage, and soft errors.
- `MetadataAdapter` is the extension point for external metadata formats; the models.dev v2 DTO and JSON adapter are implemented by the caller (currently danmo-work).
- The Resolver only accepts models with `release_date >= 2025-01-01`. Missing year, old models, unknown explicit dialects, and metadata conflicts fail explicitly.
- When no provider/model dialect binding matches, the selected Protocol's `standard` dialect is used; an explicitly unknown Dialect still errors.
- `ResolvedModel.parameters` provides normalized defaults: 256K context, 32K output, and unified reasoning efforts when metadata omits them; declared metadata always wins.

## Neutral metadata input

The upstream owns downloading, caching, and selecting provider/model. You can construct `ProviderModelMetadata` directly and call `Resolver::resolve_metadata`, or implement `MetadataAdapter` over your own format; this crate contains no models.dev DTO or adapter.

## Other metadata formats

Implement `MetadataAdapter` and convert into neutral `ProviderModelMetadata`. Adapters do not decide dialect behavior and do not need to inherit models.dev types:

```rust
struct MyCatalogAdapter;

impl MetadataAdapter for MyCatalogAdapter {
    type Source = MyModelRow;

    fn adapt(&self, row: Self::Source) -> Result<ProviderModelMetadata> {
        // Map local fields into ProviderMetadata / ModelMetadata.
        todo!()
    }
}
```

## Calling

```rust
let client = LlmClient::builder(resolved)
    .credential(Credential::bearer(api_key))
    .retry_policy(RetryPolicy::disabled()) // default: avoid layering retries
    .build()?;

let response = client.chat(ChatRequest {
    messages: vec![Message::user("hello")],
    ..Default::default()
}).await?;
```

`chat_stream` returns a back-pressured `Stream<Item = Result<ChatEvent>>` supporting text, reasoning, tool-argument deltas, usage, and completion events. `chat_cancellable` / `chat_stream_cancellable` take a `CancellationToken`; dropping the stream stops reading.

`ChatRequest.extensions` carries protocol-native root fields; `chat_native` / `chat_native_stream` send a complete protocol-native JSON body. Dialect-required fields are applied forcefully after extensions.

## Normalized default parameters

`NormalizedModelParameters` from the Resolver is used by settings UIs, host-side context budgeting, and request construction:

- `context_window`: `256_000` when metadata omits it.
- `max_input_tokens`: defaults to the context window.
- `max_output_tokens`: `32_768` when metadata omits it.
- `supports_vision`: normalized from input modalities.
- reasoning: unified to `supported/default_enabled/allow_disable/available_efforts/default_effort/budget`. Reasoning models without declared efforts use `minimal/low/medium/high/xhigh/max` with `medium` as default; declared defaults, levels, and budgets take priority.

These are **metadata defaults**, not hard upstream limits, and they do not silently override explicit caller requests. `sources` distinguishes `Metadata` from `Post2025Default`. `DialectSpec` separately owns production behavior such as Kimi Code being non-disableable and Kimi K3 effort mapping.

## Effective parameters per call

Model-level parameters come from `client.model_parameters()`. Each call goes through:

```text
ChatRequest → PreparedChat → ProtocolCodec
```

Callers can preview before sending:

```rust
let prepared = client.prepare_chat(request.clone())?;
assert_eq!(prepared.reasoning.source, ParameterSource::DialectMapped);
```

Normal calls return the same effective parameters automatically:

- Non-streaming: `response.effective`.
- Streaming: `stream.effective()`.

For example, requesting `medium` on DeepSeek reports `effective.effort=high` with `DialectMapped`; Kimi K3 `off → low` shows reasoning is still active. When no parameter is explicitly sent upstream, the source is `ProviderDefault` instead of fabricating a definite value. Anthropic thinking budget raising `max_tokens` and Gemini effort clamping are reflected in the same result.

Native `chat_native*` calls take all wire fields from the caller and therefore do not produce normalized effective parameters.

## Client and connection pool

One `LlmClient` corresponds to one `ResolvedModel + Credential + TransportConfig`. Cloning the same client shares the `reqwest::Client` and connection pool while keeping request state independent. Different models get their own `ResolvedModel`; there is no global mutable client switching.

Clients for different models can explicitly share a pool:

```rust
let shared_http = first_client.http_client().clone();
let second_client = LlmClient::builder(second_resolved)
    .http_client(shared_http)
    .credential(second_credential)
    .build()?;
```

The crate creates no global singletons and never shares mutable per-call state across concurrent requests.

## Non-goals

- models.dev updates, caching, or catalog UI
- cross-provider routing, fallback, or circuit breaking
- billing, user auth, or tool execution
- compatibility with pre-2025 models

These stay in danmo-router, danmo-work, or other upstreams.
