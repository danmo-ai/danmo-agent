# llm-client

一个以 **Protocol + Dialect** 为核心的 Rust LLM Client。模型元数据由上游提供；本库不会访问、更新或缓存 models.dev，也不会在调用模型时隐式获取模型目录。

本 crate 位于 danmo-agent 仓库的 `crates/llm-client`，仍保持独立包名与公开 API。外部项目可以直接依赖它，无需依赖 danmo-agent 的其他 crate：

```toml
[dependencies]
llm-client = { path = "/path/to/danmo-agent/crates/llm-client" }
```

## 核心边界

```text
models.dev / 数据库 / 本地配置 / 其他模型目录
                    │ 上游获取并选择
                    ▼
             MetadataAdapter
                    │ 只转换事实，不包含方言分支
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

- `ProtocolCodec` 实现 OpenAI Chat、OpenAI Responses、Anthropic Messages 和 Gemini GenerateContent 标准协议。
- `DialectSpec` 完整描述 DeepSeek、Qwen、Kimi、Kimi Code、Kimi K3、GLM、MiniMax 等线上差异，包括 reasoning 请求、历史回放、流式响应、Usage 和软错误。
- `MetadataAdapter` 是其他模型元数据格式的扩展点。models.dev v2 只是一个内置的无网络 JSON adapter。
- Resolver 只接受 `release_date >= 2025-01-01` 的模型。缺少年份、旧模型、未知显式方言和元数据冲突都会明确报错。
- 未命中 provider/model 方言绑定时，使用所选 Protocol 的 `standard` 方言；显式指定未知 Dialect 仍然报错。
- `ResolvedModel.parameters` 提供归一化默认参数：缺失时采用 256K context、32K output 和统一 reasoning efforts；元数据已声明的值始终优先。

## models.dev 兼容输入

上游负责下载和选择 provider/model，JSON 可以直接来自缓存：

```rust
use llm_client::{
    metadata::ModelsDevV2Input, ModelsDevV2Adapter, ResolveOptions, Resolver,
};

let input = ModelsDevV2Input::from_provider_json(provider_json_bytes, "kimi-k3")?;
let resolved = Resolver::builtin().resolve(
    &ModelsDevV2Adapter,
    input,
    ResolveOptions::default(),
)?;
```

这个操作不执行 HTTP。`from_provider_json` 只从已给出的文档中选择模型并反序列化。

## 其他元数据格式

实现 `MetadataAdapter`，转换为中立的 `ProviderModelMetadata` 即可。适配器不决定方言实现，也不需要继承 models.dev 类型：

```rust
struct MyCatalogAdapter;

impl MetadataAdapter for MyCatalogAdapter {
    type Source = MyModelRow;

    fn adapt(&self, row: Self::Source) -> Result<ProviderModelMetadata> {
        // 将本地字段转换为 ProviderMetadata / ModelMetadata。
        todo!()
    }
}
```

## 调用

```rust
let client = LlmClient::builder(resolved)
    .credential(Credential::bearer(api_key))
    .retry_policy(RetryPolicy::disabled()) // 默认值，避免与上层重试叠加
    .build()?;

let response = client.chat(ChatRequest {
    messages: vec![Message::user("hello")],
    ..Default::default()
}).await?;
```

`chat_stream` 返回有背压的 `Stream<Item = Result<ChatEvent>>`。支持文本、reasoning、工具参数增量、Usage 和完成事件。`chat_cancellable` / `chat_stream_cancellable` 使用 `CancellationToken`；丢弃流会停止读取。

`ChatRequest.extensions` 可传协议原生根字段，`chat_native` / `chat_native_stream` 可发送完整的协议原生 JSON body。方言要求的字段会在 extensions 之后强制应用。

## 归一化默认参数

Resolver 输出的 `NormalizedModelParameters` 供设置界面、应用侧上下文预算评估和请求构造使用：

- `context_window`：元数据缺失时为 `256_000`。
- `max_input_tokens`：缺省等于 context window。
- `max_output_tokens`：元数据缺失时为 `32_768`。
- `supports_vision`：由输入 modalities 归一化。
- reasoning：统一为 `supported/default_enabled/allow_disable/available_efforts/default_effort/budget`。未声明 efforts 的 reasoning 模型使用 `minimal/low/medium/high/xhigh/max`，默认选择 `medium`；已声明的默认值、等级和预算优先。

这些值是**元数据缺省值**，不会被当成实际上游硬限制，也不会自动覆盖调用方显式请求。`sources` 会区分 `Metadata` 和 `Post2025Default`。DialectSpec 仍独立负责 Kimi Code 不可关闭、Kimi K3 effort 映射等线上行为。

## 每次调用的有效参数

模型级参数通过 `client.model_parameters()` 获取。单次调用则统一经过：

```text
ChatRequest → PreparedChat → ProtocolCodec
```

下游可在发送前预览：

```rust
let prepared = client.prepare_chat(request.clone())?;
assert_eq!(prepared.reasoning.source, ParameterSource::DialectMapped);
```

正常调用会自动返回同一份有效参数，无需额外调用 `prepare_chat()`：

- 非流式：`response.effective`。
- 流式：`stream.effective()`。

例如 DeepSeek 请求 `medium` 时，返回值会明确给出 `effective.effort=high` 和 `DialectMapped`；Kimi K3 的 `off → low` 也会显示实际仍处于 reasoning 状态。未向 Provider 显式发送参数时，使用 `ProviderDefault`，不会伪造一个确定的实际值。Anthropic thinking budget 推高 `max_tokens`、Gemini effort 收敛也包含在同一结果中。

原生 `chat_native*` 完全由调用方提供线上字段，因此不生成归一化 effective 参数。

## Client 与连接池

一个 `LlmClient` 对应一个 `ResolvedModel + Credential + TransportConfig`。克隆同一个 client 会共享 `reqwest::Client` 和连接池，但请求状态相互独立。不同模型使用各自的 `ResolvedModel`，不通过全局可变 client 切换。

不同模型的 client 也可以显式共享连接池：

```rust
let shared_http = first_client.http_client().clone();
let second_client = LlmClient::builder(second_resolved)
    .http_client(shared_http)
    .credential(second_credential)
    .build()?;
```

库不创建全局单例，也不会让并发请求共享本次调用的可变状态。

## 非目标

- models.dev 更新、缓存或 Catalog UI
- 跨 Provider 路由、降级和熔断
- 计费、用户鉴权和工具执行
- 2025 年之前的模型兼容

这些能力保留在 danmo-router、danmo-work 或其他上游。
