# danmo-agent

简体中文 | [English](README.en.md)

可内嵌到产品中的 Rust Agent 运行时：**Run / Agent Loop / 工具注册与调度 / 持久化 Event Journal / 审批 / 压缩 / 崩溃恢复**。宿主只提交任务并订阅结果，不逐步驱动 Step。`llm-client` 同时作为独立 LLM 客户端提供 **Protocol + Dialect** 协议层。

## 产品能力

- **持久化 Run 生命周期**：`submit` 先持久化接受（含幂等 `command_id`）再异步执行；`wait_result` 读取唯一权威 `RunResult`，进程重启后仍可读取；`cancel` 立即生效且迟到的完成无法复活 Run。
- **只追加 Event Journal**：`agent.db` 是模型上下文与 UI 时间线的唯一事实源。`MODEL` 分支白名单进入模型历史，`TIMELINE` 投影成 UI 安全 DTO；usage、审批、委派、step 等只进 Timeline。
- **可恢复执行**：Checkpoint、压缩交接（compaction）、工具调用配对修复、`recover_running` 启动恢复、`resume` 续跑；空日志 Run 明确失败，不会假装已完成。
- **多步工具循环**：统一 `ToolHandler` / `ToolRegistry` / `ToolCatalog`；支持顺序与并行工具调用、Doom-loop 检测、最大步数、LLM 失败重试、输出截断、取消令牌、ToolResult presentation 与 `meta`。
- **能力驱动的 Plan / 审批**：工具通过 `ToolKind` / `ToolAccess` / `ToolTrust` 自描述；Plan 模式自动过滤非只读工具并在执行前二次校验；Execute / External / Unknown / Untrusted 默认需要审批，宿主可自定义 `ApprovalFactory`（once / session scope）。
- **模型由宿主注入**：`SubmitRun` 只携带宿主连接实例 ID、模型 ID、不透明 scope 与显式生成覆盖；`RunProviderFactory` 返回 `ProviderPreparation { provider, profile, generation, snapshot }`。每次 Run 冻结 profile 与无密钥 snapshot，恢复时由同一 Factory 重建，模型目录更新不会改变旧 Run 的行为。
- **内置工作区工具**：`agent-builtin-tools` 提供 `read_file` / `write` / `edit` / `edit_batch` / `apply_patch` / `file_op` / `grep` / `glob`（读前写校验、模糊匹配级联、编码与行尾保留、gitignore / ripgrep 语义）。
- **MCP 与远程工具**：`agent-mcp` 支持 stdio 与 streamable-http / SSE，动态发现并注册为 `mcp_<server>_<tool>`，失败回滚注册；`agent-tool-registry` 的 `ToolBridge` / `ExternalToolHandler` 通过 HTTP 或 gRPC 调用进程外工具，只传通用信封与 `ToolContext`。
- **技能按需加载**：`SkillProvider` 提供 `SkillSnapshot`；系统提示词只注入 `<available_skills>` 的名称 / 路径 / 描述，模型需要时用 `read_skill` 读取正文与资源，技能绑定的工具进入同一注册表。
- **审批、追问与软引导**：支持 `ApprovalFactory`、`SteerFactory`（运行中插入消息）、`WorkspaceResolver`（项目工作区边界）、图片附件与视觉模型门禁。
- **Timeline 分页与订阅**：`timeline(TimelineQuery)` 提供 after / before 游标分页；`subscribe_timeline` 持续推送 `TimelineItem`（thinking / text / tool_calls 块聚合，`tool.completed` / `tool.error` 等事件）。
- **LLM Protocol + Dialect**：独立 `llm-client` 支持 OpenAI Chat Completions、OpenAI Responses、Anthropic Messages、Gemini GenerateContent；完整描述 DeepSeek、Qwen、Kimi（含 Kimi Code / K3）、GLM、MiniMax 等线上差异（reasoning、历史回放、流式、Usage、软错误），并输出每次调用的有效参数预览。详见 [crates/llm-client/README.md](crates/llm-client/README.md)。

## 架构与边界

```text
宿主产品（danmo-work）
  ├─ models.dev v2 catalog / provider 设置 / SecretStore
  ├─ RunProviderFactory / ApprovalFactory / SteerFactory / SkillProvider
  └─ llm-client：ResolvedModel / Protocol / Dialect / PreparedChat / HTTP·SSE
          │ 实现 ChatProvider
          ▼
danmo-agent：EmbeddedAgent / Run / Agent Loop / Tool Registry / Journal / Recovery
          │ 仅依赖中立 llm-types
          ▼
llm-types：Message / Tool / ChatRequest / GenerationOptions / ModelProfile
```

| Crate | 职责 |
|-------|------|
| `agent`（包名 `danmo-agent`） | `EmbeddedAgent`：submit / journal / timeline / wait_result / cancel / resume / recover_running / compact_history，事件与结果交付，命令幂等 |
| `agent-core` | `SubmitRun`、`RunRecord`、`RunResult`、`AgentCheckpoint`、Journal 类型、`ToolContext` / `Workspace` / `ToolClassification` / Skill 契约 |
| `agent-runtime` | 模型—工具循环 `TurnRunner`、`RunConfig`、`ChatProvider` / `ToolHandler` / `ApprovalHandler` / `SteerSource`、恢复与 Turn Log |
| `agent-store` | SQLite `agent.db`：Run、Event Journal、ModelHistory 投影、Checkpoint、Journal Outbox、命令幂等 |
| `agent-tool-registry` | `ToolCatalog`（描述符 + handler）、`ExternalToolHandler`、`ToolBridge` 远程调用 |
| `agent-builtin-tools` | 工作区文件 / 搜索 / patch 内置工具（8 个） |
| `agent-mcp` | MCP stdio / streamable-http 客户端、工具适配与注册/注销 |
| `agent-proto` | 通用工具执行与 ToolBridge protobuf（不含 Catalog / ModelSettings / 独立 LLM 服务） |
| `llm-client` | 独立 Protocol + Dialect 模型客户端，模型元数据完全由调用方提供 |
| `llm-types` | 中立对话消息、工具、生成参数与模型能力契约 |

**边界原则**：Agent 不读取产品数据库，也不扫描产品配置；宿主不直接读 `agent.db`、不补写运行状态。工具通过 `ToolHandler` 或远程信封交互，模型通过 `RunProviderFactory` 注入。

## 使用例子

### 1. 最小闭环：submit → 事件 → 结果

```toml
# Cargo.toml
[dependencies]
danmo-agent = { path = "../danmo-agent/crates/agent" }
agent-core = { path = "../danmo-agent/crates/agent-core" }
agent-runtime = { path = "../danmo-agent/crates/agent-runtime" }
agent-store = { path = "../danmo-agent/crates/agent-store" }
agent-tool-registry = { path = "../danmo-agent/crates/agent-tool-registry" }
llm-types = { path = "../danmo-agent/crates/llm-types" }
async-trait = "0.1"
futures-util = "0.3"
serde_json = "1"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
tokio-util = "0.7"
```

```rust
use std::sync::Arc;

use agent_core::{ModelSelection, SubmitRun};
use danmo_agent::{AgentError, EmbeddedAgent, ProviderPreparation, RunProviderFactory};
use agent_runtime::ChatProvider;
use agent_store::SqliteRunStore;
use agent_tool_registry::ToolCatalog;
use futures_util::StreamExt;

struct MyProviderFactory {
    provider: Arc<dyn ChatProvider>,
}

#[async_trait::async_trait]
impl RunProviderFactory for MyProviderFactory {
    async fn provider_for(
        &self,
        _run: &SubmitRun,
        _snapshot: Option<&serde_json::Value>,
    ) -> Result<ProviderPreparation, AgentError> {
        Ok(ProviderPreparation {
            provider: self.provider.clone(),
            profile: llm_types::ModelProfile::default(),
            generation: llm_types::GenerationOptions::default(),
            snapshot: None, // 生产环境写入无密钥的 provider 配置快照
        })
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let store = Arc::new(SqliteRunStore::open("agent.db")?);
    let agent = EmbeddedAgent::new(
        store,
        Arc::new(MyProviderFactory { provider }),
        Arc::new(ToolCatalog::default()),
    );

    let accepted = agent
        .submit(SubmitRun {
            command_id: "cmd-001".into(),
            external_session_id: "session-1".into(),
            external_turn_id: "turn-1".into(),
            agent_id: "team".into(),
            model: ModelSelection::new("my-provider-instance", "my-model"),
            goal: "梳理 README 的待办并给我一个计划".into(),
            max_steps: 20,
            ..Default::default()
        })
        .await?;

    // 订阅 Journal（至少一次；after = 已确认的最大 seq）
    let mut events = agent.subscribe_journal(&accepted.run_id, 0)?;
    while let Some(event) = events.next().await {
        let event = event?;
        println!("[{}] {}", event.id, event.kind);
        agent.acknowledge_event(&accepted.run_id, event.id)?;
    }

    let result = agent.wait_result(&accepted.run_id).await?;
    println!("{}: {}", result.status, result.summary);
    Ok(())
}
```

`submit` 使用相同 `command_id` 重复提交同一请求会返回同一个 Run，冲突请求报错；`wait_result` 可重复读取。运行中取消、重启后续跑：

```rust
let stopped = agent.cancel(&run_id)?;               // false 表示已结束
let accepted = agent.resume(&run_id).await?;        // 从持久化 Checkpoint / 日志续跑
let recovered = agent.recover_running().await?;     // 启动时恢复所有 running Run
```

### 2. 注册本地工具

```rust
use std::sync::Arc;

use agent_core::{ToolAccess, ToolClassification, ToolContext, ToolKind, ToolTrust};
use agent_runtime::{RunError, ToolHandler, ToolResult};
use agent_tool_registry::ToolDescriptor;
use async_trait::async_trait;
use llm_types::Tool;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

struct EchoTool;

#[async_trait]
impl ToolHandler for EchoTool {
    fn name(&self) -> &str { "echo" }
    fn describe(&self, arguments: &Value) -> String {
        format!("echo({})", arguments["text"].as_str().unwrap_or_default())
    }
    fn schema(&self) -> Tool {
        Tool {
            name: "echo".into(),
            description: Some("Echo text back".into()),
            parameters: json!({
                "type": "object",
                "properties": { "text": { "type": "string" } },
                "required": ["text"]
            }),
        }
    }
    fn classification(&self) -> ToolClassification {
        ToolClassification {
            kind: ToolKind::Utility,
            access: vec![],
            trust: ToolTrust::TrustedLocal,
        }
    }
    async fn execute(
        &self,
        arguments: Value,
        _context: &ToolContext,
        _cancellation: CancellationToken,
    ) -> Result<ToolResult, RunError> {
        Ok(ToolResult {
            content: arguments["text"].as_str().unwrap_or_default().to_owned(),
            parts: vec![],
            meta: json!({}),
        })
    }
}

agent.register_tool(
    ToolDescriptor {
        id: "echo".into(),
        name: "echo".into(),
        description: "Echo text back".into(),
        parameters: json!({ "type": "object" }),
        risk_level: "low".into(),
        kind: ToolKind::Utility,
        access: vec![ToolAccess::FilesystemRead],
        trust: ToolTrust::TrustedLocal,
        executor_url: "local://echo".into(),
        scope: String::new(),
        version: 1,
        enabled: true,
        source: "host".into(),
    },
    Arc::new(EchoTool),
)?;

// 只有 tool_grants 里的工具会对本次 Run 暴露
let request = SubmitRun { tool_grants: vec!["echo".into()], ..request };
```

### 3. 挂载内置工作区工具

```rust
use agent_builtin_tools::builtin_tool_definitions;

for (descriptor, handler) in builtin_tool_definitions() {
    agent.register_tool(descriptor, handler)?;
}
// tool_grants 按需放行："read_file", "write", "edit", "edit_batch",
// "apply_patch", "file_op", "grep", "glob"
```

配合 `WorkspaceResolver` 把宿主项目目录解析成 `Workspace`，内置工具就会自动受项目路径边界约束；`ToolContext` 中携带 session / turn / callId / model / planMode / 审批结果，但不会污染模型参数。

### 4. 审批门禁

```rust
use std::sync::Arc;
use agent_runtime::{ApprovalHandler, ApprovalOutcome, RunError};
use danmo_agent::ApprovalFactory;
use agent_core::RunResolveContext;
use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

struct MyApproval;

#[async_trait]
impl ApprovalHandler for MyApproval {
    async fn create_approval(&self, tool: &str, description: &str) -> Result<String, RunError> {
        // 持久化审批请求并推给 UI；返回 approval_id
        Ok(format!("approval-{tool}-{description}"))
    }
    async fn wait_approval(
        &self,
        approval_id: &str,
        cancellation: CancellationToken,
    ) -> Result<bool, RunError> {
        // 等待用户决定；取消令牌触发时返回 RunError::Cancelled
        Ok(true)
    }
    async fn wait_approval_outcome(
        &self,
        approval_id: &str,
        cancellation: CancellationToken,
    ) -> Result<ApprovalOutcome, RunError> {
        Ok(ApprovalOutcome { approved: true, scope: "session".into() })
    }
}

struct MyApprovalFactory;
impl ApprovalFactory for MyApprovalFactory {
    fn for_run(&self, _context: &RunResolveContext, _run_id: &str) -> Arc<dyn ApprovalHandler> {
        Arc::new(MyApproval)
    }
}

let agent = agent.with_approval_factory(Arc::new(MyApprovalFactory));
```

宿主处理完一次审批后调用 `agent.record_permission_decision(run_id, approval_id, approved, scope)` 记录事实。Plan 模式（`SubmitRun::plan_mode`）下，`ToolClassification::plan_allowed()` 为 false 的工具会被过滤；即使绕过过滤，运行时也会再次拒绝写入 / 执行类调用。

### 5. Timeline 分页与实时订阅

```rust
use agent_core::TimelineQuery;
use futures_util::StreamExt;

// 最新一页（after / before 互斥）
let page = agent.timeline(TimelineQuery {
    session_id: "session-1".into(),
    limit: 50,
    ..Default::default()
})?;
for item in &page.items {
    println!("{} {} {:?}", item.cursor, item.kind, item.blocks);
}

// 实时订阅（支持 Last-Event-ID 语义的 after 游标）
let mut live = agent.subscribe_timeline("session-1", 0, None)?;
while let Some(item) = live.next().await {
    let item = item?;
    println!("live: {} {}", item.cursor, item.kind);
}
```

`TimelineItem` 把 assistant 聚合为 `thinking` / `text` / `tool_calls` 块，`tool_result` 投影为 `tool.completed` / `tool.error` 载荷；`parent_run_id` 标识嵌套委派 Run。

### 6. MCP 工具接入

```rust
use std::sync::Arc;
use agent_core::ToolContext;
use agent_mcp::{
    connect_mcp_session, sync_server, McpClient, McpSession, McpTool, McpTransportConfig,
};
use agent_runtime::{RunError, ToolResult};
use async_trait::async_trait;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

struct SessionClient(Arc<dyn McpSession>);

#[async_trait]
impl McpClient for SessionClient {
    async fn list_tools(&self) -> Result<Vec<McpTool>, RunError> {
        self.0.list_tools(CancellationToken::new()).await
    }
    async fn call_tool(
        &self,
        name: &str,
        arguments: Value,
        _context: &ToolContext,
        cancellation: CancellationToken,
    ) -> Result<ToolResult, RunError> {
        let output = self.0.call_tool(name, arguments, cancellation).await?;
        Ok(ToolResult { content: output, parts: vec![], meta: json!({}) })
    }
}

let session = connect_mcp_session(
    &McpTransportConfig {
        transport: "stdio".into(),
        command: "npx".into(),
        args: "-y @modelcontextprotocol/server-filesystem /tmp/work".into(),
        ..Default::default()
    },
    None,
    CancellationToken::new(),
).await?;
let client: Arc<dyn McpClient> = Arc::new(SessionClient(session));
let tools = client.list_tools().await?;

let tool_ids = sync_server(
    agent.tool_catalog().as_ref(),
    "filesystem",
    "Filesystem",
    client,
    tools,
)?;
// 工具以 mcp_filesystem_<tool> 暴露，默认 ToolKind::External / Untrusted，走审批门禁
```

### 7. 技能按需注入

```rust
use std::sync::Arc;
use danmo_agent::{AgentError, SkillProvider};
use agent_core::{RunResolveContext, SkillDescriptor, SkillReadRequest, SkillResource, SkillSnapshot};
use async_trait::async_trait;

struct DiskSkills;

#[async_trait]
impl SkillProvider for DiskSkills {
    async fn resolve(&self, _context: &RunResolveContext) -> Result<SkillSnapshot, AgentError> {
        Ok(SkillSnapshot {
            skills: vec![SkillDescriptor {
                id: "release-checklist".into(),
                name: "Release".into(),
                description: "Prepare a release".into(),
                path: "{project}/skills/release".into(),
                tool_ids: vec![],
            }],
            tool_bindings: vec![],
            spec_version: 1,
            spec_hash: "v1".into(),
        })
    }
    async fn read(&self, request: SkillReadRequest) -> Result<SkillResource, AgentError> {
        let content = std::fs::read_to_string(request.path)
            .map_err(|error| AgentError::Provider(error.to_string()))?;
        Ok(SkillResource { content })
    }
}

let agent = agent.with_skill_provider(Arc::new(DiskSkills));
```

系统提示词只出现技能名称 / 路径 / 描述；模型调用 `read_skill` 才读取正文，上下文不会被所有技能撑满。

### 8. 直接使用 llm-client

```rust
use llm_client::{ChatRequest, Credential, LlmClient, Message, RetryPolicy};

let client = LlmClient::builder(resolved_model)            // 由 Resolver 从 ProviderModelMetadata 解析
    .credential(Credential::bearer(api_key))
    .retry_policy(RetryPolicy::disabled())
    .build()?;

let response = client
    .chat(ChatRequest {
        messages: vec![Message::user("hello")],
        ..Default::default()
    })
    .await?;
println!("{}", response.content);
```

流式调用用 `chat_stream`（有背压的 `Stream<Item = Result<ChatEvent>>`），可取消调用用 `chat_cancellable` / `chat_stream_cancellable`；`prepare_chat` 可在发送前预览归一化参数与 Dialect 映射后的有效值。完整示例见 [crates/llm-client/examples/custom_metadata.rs](crates/llm-client/examples/custom_metadata.rs) 与 [crates/llm-client/README.md](crates/llm-client/README.md)。

### 9. 压缩长会话

```rust
use danmo_agent::CompactHistoryRequest;

let checkpoint = agent
    .compact_history(CompactHistoryRequest {
        run_id: "run-123".into(),
        messages: old_messages,
        todo_source: todo_messages,
        turn_count: 12,
        token_estimate: 96_000,
        retain_from_turn_id: "turn-10".into(),
        retain_skip_messages: 0,
        tool_truncate: 4000,
        summary_model: Some("provider/model".into()),
    })
    .await?;
println!("{}", checkpoint.summary);
```

压缩使用冻结的 Provider 继续生成交接摘要，保留最近 Turn，并把 todo / 文件变更写进 Checkpoint；不会创建额外 Run。

## 配置要点

`RunConfig` 控制单次运行的行为：`max_steps`、`max_llm_failures`、`doom_loop_threshold`、`max_tool_output_chars`、`permission_mode`（`discuss` / `plan` / `interactive` / `auto`）、`auto_approve`、`interactive_permissions`、`session_grants`、`compaction_enabled` / 触发与低水位比例、`context_window` / `max_output_tokens`。通过 `EmbeddedAgent::with_config` / `set_run_config` 注入；`RunConfig::default()` 为 `interactive` 模式且不自动压缩。

## 与 danmo-work 的关系

`danmo-work` 拥有 models.dev v2 provider/model 目录、同步缓存、连接设置、启用模型、生成默认值、SecretStore 和 Native 设置 API。它使用 `llm-client` 构造模型客户端，并将其实现为 Agent 的 `ChatProvider`。Agent 不读取 Work 数据库，也不扫描 Work 配置。数据库拆分与接口约定见 [docs/database-split.md](docs/database-split.md)、[docs/embed-sdk-boundary.md](docs/embed-sdk-boundary.md)。

Go Loop / Turn Log 仍是差分 oracle；任何 Loop 行为变更都必须满足 [docs/go-loop-turnlog-recovery-parity.md](docs/go-loop-turnlog-recovery-parity.md) 的零差异门槛。

## 验证

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo doc -p llm-client --no-deps
cargo run -p llm-client --example custom_metadata
```

## License

MIT
