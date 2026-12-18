# danmo-agent

最终定位是**内嵌到应用中的 Agent Loop crate**：宿主通过 `submit / subscribe_journal / timeline / wait_result / cancel / resume` 提交任务并接收交付，不逐步驱动 Step。Rust 同进程产品工具使用本地 `Arc<dyn ToolHandler>`；agentd/gRPC 仅用于 Go 过渡和可选远程部署。

独立 Rust Agent 运行时。当前首先提供 `agentd` 模型服务，复用已并入本仓库的 `crates/llm-client`，不重复实现 Protocol/Dialect。`llm-client` 保持独立 crate（包名仍为 `llm-client`），外部项目可直接依赖 `crates/llm-client` 调用 LLM Client，无需依赖 Agent 其他 crate。

## 当前边界

事件与界面边界见 [docs/embed-sdk-boundary.md](docs/embed-sdk-boundary.md)：Journal 单源，ModelHistory 与 Timeline 分投影，旧事件接口不兼容。

```text
agent-core / agent-runtime / agent / agent-tool-registry / agent-mcp
        ↑ 只依赖 llm-types 的中立 Chat 契约
   agent-provider ── agent-catalog ── llm-client ── llm-types
        │            └ agent-settings ──┘
        ↑
   danmo-work / agentd
```

- `llm-types`：Protocol/Dialect 无关的中立 LLM 对话契约（Message/Tool/ChatRequest/ChatResponse/Usage/EffectiveChatParameters），不包含协议、方言、models.dev、catalog 或 settings。
- `llm-client`：Protocol/Dialect 驱动的 LLM Client，保持独立公开 API并 re-export `llm-types`；支持外部 crate 直接以 path 依赖调用，不访问、更新或缓存 models.dev。
- `agent-catalog`：Provider 元数据目录适配层；按 Provider 获取 models.dev v2 shard、磁盘缓存、条件请求、原子替换、并发去重和 Last-Known-Good；后台 `UpdateMetadata` 每日最多尝试一次，单 Provider 可强制刷新并查询同步状态。
- `agent-settings`：文件/内存 `ModelSettingsStore`、SecretRef、Configure/Enable/Disable、先解析后保存启用模型；Catalog 与用户设置不互相覆盖。
- `agent-provider`：Provider 组合适配层；`CatalogRunProviderFactory` 把 `agent-catalog + agent-settings + SecretResolver + llm-client` 组装成 Agent 的 `RunProviderFactory`，并生成冻结快照。`danmo-agent` 核心不依赖 catalog/settings/llm-client。
- `agent-proto`：`LlmService` 与 `CatalogService` 的 protobuf/tonic 类型。
- `agentd`：`PrepareChat`、`Chat`、`ChatStream`、`CancelCall`、Provider models 查询/刷新、模型解析和每日后台目录更新。
- Go 流式：`core/port/llm.go` 新增可选 `LLMStreamProvider`，不修改原 `LLMProvider` 或非流式调用方。
- `agent-tool-registry`：统一 ToolRegistry、外部工具描述符、HTTP 原型和 UDS/gRPC 通用 ToolExecutor；跨语言宿主优先使用 `ToolBridge/Open` 双向流：Host 作为 gRPC 客户端注册工具并回传 ToolResult/取消，工具注册绑定单条 stream、断线自动注销；旧 unary ToolExecutor 保留兼容。
- `agent-mcp`：MCP JSON-RPC 客户端与工具适配层；真实 stdio / streamable-http（含 JSON 与 SSE 响应）transport、`initialize` / `tools/list` / `tools/call`、Go 兼容的 `mcp_<server>_<tool>` exposed name、工具元数据与统一 ToolCatalog 注册/注销。
- `agent-core`：`RunTrace` 与逐字段 `diff`，比较模型 exchanges、事件顺序/payload、Turn Log 和 Turn/Session/Approval 状态。
- Go：`core/adapter/llm/agentd.go` 提供可选 `LLMProvider` 后端，设置 `WORK_AGENTD_ADDR` 后启用；`core/runtime/trace_recorder.go` 冻结原链路的请求、响应、错误和 StreamEvent 作为差分 oracle。

**Go Agent Loop、Turn Log、恢复和重试仍由原实现负责，尚未切流，也不宣称已 100%复刻。**切换门槛见 `docs/go-loop-turnlog-recovery-parity.md`。

`agent-runtime` 已实现 Rust TurnRunner、RecoveryManager 和 resume_turn，并在 8 个 Go fixture 上达到零差异：并行工具、取消、审批、压缩、doom-loop、max-steps、RecoverRunning、ResumeTurn。system prompt 常量从 Go 源码生成，内置工具 schema 由 Go 真实 Schema() 导出。soft-steer、delegation、更多故障/恢复边界仍未归零，不能据此接管生产。

## 启动

```bash
cargo build --bin agentd
AGENT_DATA_DIR=/path/to/data \
AGENT_LISTEN=127.0.0.1:50051 \
./target/debug/agentd
```

可选：

- `MODELS_DEV_BASE_URL`：测试或私有镜像，默认 `https://models.dev/experimental/v2.0`；
- `AGENT_BUNDLED_CATALOG`：bundled provider shards 目录；
- `RUST_LOG`：日志级别。

danmo-work：

```bash
WORK_AGENTD_ADDR=127.0.0.1:50051 ./work
```

未设置 `WORK_AGENTD_ADDR` 时，danmo-work 继续使用原始直连 Provider。Mock Provider 始终走 Go 本地实现。

## 验证

```bash
cargo test
cargo clippy --workspace --all-targets -- -D warnings
```

danmo-work：

```bash
go test ./core/adapter/llm/... ./core/port/... ./core/bootstrap/...
WORK_AGENTD_ADDR=127.0.0.1:50051 go test ./core/adapter/llm -run TestAgentdLive -v -count=1
```

`TestAgentdLive` 只在显式提供 agentd 地址时执行。`tests/mock_provider.py` 提供本地 models.dev shard 和 DeepSeek mock endpoint，不产生真实模型费用。