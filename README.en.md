# danmo-agent

[简体中文](README.md) | English

An embeddable Rust **agent runtime**: **Run / Agent Loop / tool registry and scheduling / durable Event Journal / approvals / compaction / crash recovery**. Hosts submit work and subscribe to results — they never drive individual steps. The workspace also ships `llm-client`, a standalone **Protocol + Dialect** LLM client.

## Product capabilities

- **Durable run lifecycle** — `submit` persists acceptance first (with idempotent `command_id`) and executes asynchronously; `wait_result` reads the single authoritative `RunResult`, even after a process restart; `cancel` takes effect eagerly and late completions cannot resurrect a cancelled run.
- **Append-only Event Journal** — `agent.db` is the single source of truth for both model context and UI timeline. `MODEL` entries (whitelisted) feed model history; `TIMELINE` entries project into safe UI DTOs; steps, approvals, delegate events, and usage stay timeline-only.
- **Recoverable execution** — checkpoints, compaction handoff, incomplete tool-call pair repair, `recover_running` at startup, and `resume`. Empty-log runs fail explicitly instead of pretending to finish.
- **Multi-step tool loop** — unified `ToolHandler` / `ToolRegistry` / `ToolCatalog`; sequential and parallel tool calls, doom-loop detection, max steps, retry on LLM failures, output truncation, cancellation tokens, tool-result `presentation` and `meta`.
- **Capability-driven plan & approvals** — tools describe themselves with `ToolKind` / `ToolAccess` / `ToolTrust`. Plan mode filters non-read-only tools and re-checks at call time. Execute / External / Unknown / Untrusted require approval by default; hosts plug in `ApprovalFactory` with once / session scopes.
- **Host-injected models** — `SubmitRun` carries only the host provider-instance ID, model ID, opaque scope, and explicit generation overrides. `RunProviderFactory` returns `ProviderPreparation { provider, profile, generation, snapshot }`. Each run freezes its profile and secret-free snapshot; resume rebuilds through the same factory, so catalog updates never change an old run.
- **Built-in workspace tools** — `agent-builtin-tools` ships `read_file` / `write` / `edit` / `edit_batch` / `apply_patch` / `file_op` / `grep` / `glob` (read-before-write checks, fuzzy match cascade, encoding & line-ending preservation, gitignore / ripgrep semantics).
- **MCP and remote tools** — `agent-mcp` speaks stdio and streamable-http / SSE, discovers tools dynamically, exposes them as `mcp_<server>_<tool>`, and rolls back on registration conflicts. `ToolCatalog` + `ExternalToolHandler` / `ToolBridge` call out-of-process tools over HTTP or gRPC with a generic envelope and typed `ToolContext`.
- **On-demand skills** — `SkillProvider` yields a `SkillSnapshot`; the system prompt injects only `<available_skills>` names / paths / descriptions, and the model calls `read_skill` to load bodies and resources. Skill-bound tools join the same registry.
- **Approvals, steering, workspaces** — `ApprovalFactory`, `SteerFactory` (inject messages while running), `WorkspaceResolver` (project path boundary), image attachments, and vision-model gating.
- **Timeline paging and streaming** — `timeline(TimelineQuery)` pages with after / before cursors; `subscribe_timeline` streams `TimelineItem`s (assistant blocks aggregated into thinking / text / tool_calls; `tool.completed` / `tool.error`, etc.).
- **Protocol + Dialect LLM client** — standalone `llm-client` implements OpenAI Chat Completions, OpenAI Responses, Anthropic Messages, and Gemini GenerateContent, with full vendor dialects for DeepSeek, Qwen, Kimi (incl. Kimi Code / K3), GLM, MiniMax, and more (reasoning, history replay, streaming, usage, soft errors), plus effective-parameter preview. See [crates/llm-client/README.md](crates/llm-client/README.md).

## Architecture & boundaries

```text
Host product (danmo-work)
  ├─ models.dev v2 catalog / provider settings / SecretStore
  ├─ RunProviderFactory / ApprovalFactory / SteerFactory / SkillProvider
  └─ llm-client: ResolvedModel / Protocol / Dialect / PreparedChat / HTTP·SSE
          │ implements ChatProvider
          ▼
danmo-agent: EmbeddedAgent / Run / Agent Loop / Tool Registry / Journal / Recovery
          │ depends only on neutral llm-types
          ▼
llm-types: Message / Tool / ChatRequest / GenerationOptions / ModelProfile
```

| Crate | Responsibility |
|-------|----------------|
| `agent` (package `danmo-agent`) | `EmbeddedAgent`: submit / journal / timeline / wait_result / cancel / resume / recover_running / compact_history, event & result delivery, command idempotency |
| `agent-core` | `SubmitRun`, `RunRecord`, `RunResult`, `AgentCheckpoint`, journal types, `ToolContext` / `Workspace` / `ToolClassification` / skill contracts |
| `agent-runtime` | `TurnRunner` model–tool loop, `RunConfig`, `ChatProvider` / `ToolHandler` / `ApprovalHandler` / `SteerSource`, recovery and turn log |
| `agent-store` | SQLite `agent.db`: runs, Event Journal, ModelHistory projection, checkpoints, journal outbox, command idempotency |
| `agent-tool-registry` | `ToolCatalog` (descriptor + handler), `ExternalToolHandler`, `ToolBridge` remote execution |
| `agent-builtin-tools` | 8 workspace file / search / patch tools |
| `agent-mcp` | MCP stdio / streamable-http client, tool adapter and registration |
| `agent-proto` | Generic tool execution and ToolBridge protobuf (no catalog, model settings, or standalone LLM service) |
| `llm-client` | Standalone Protocol + Dialect model client; metadata is fully supplied by the caller |
| `llm-types` | Neutral messages, tools, generation options, and model capability contracts |

**Boundary rules:** the agent never reads host databases or scans host configuration; hosts never read `agent.db` or write run state directly. Tools talk through `ToolHandler` or the remote envelope; models are injected through `RunProviderFactory`.

## Usage examples

### 1. Minimal closed loop: submit → events → result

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
            snapshot: None, // production writes a secret-free provider snapshot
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
            goal: "Review the README todos and propose a plan".into(),
            max_steps: 20,
            ..Default::default()
        })
        .await?;

    // Subscribe to the journal (at-least-once; pass the last acknowledged seq as after)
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

Re-submitting the same request with the same `command_id` returns the same run; a conflicting request errors. `wait_result` is repeatable. Cancel, resume, and startup recovery:

```rust
let stopped = agent.cancel(&run_id)?;               // false if already finished
let accepted = agent.resume(&run_id).await?;        // continue from persisted checkpoint / journal
let recovered = agent.recover_running().await?;     // recover all running runs at startup
```

### 2. Register a local tool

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

// Only tools listed in tool_grants are exposed to this run
let request = SubmitRun { tool_grants: vec!["echo".into()], ..request };
```

### 3. Mount built-in workspace tools

```rust
use agent_builtin_tools::builtin_tool_definitions;

for (descriptor, handler) in builtin_tool_definitions() {
    agent.register_tool(descriptor, handler)?;
}
// grant on demand: "read_file", "write", "edit", "edit_batch",
// "apply_patch", "file_op", "grep", "glob"
```

Combine with `WorkspaceResolver` to resolve host project directories into a `Workspace`; built-in tools then stay within the project boundary. `ToolContext` carries session / turn / callId / model / planMode / approval outcomes without polluting model-visible arguments.

### 4. Approval gates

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
        // Persist the approval request and surface it to the UI; return approval_id
        Ok(format!("approval-{tool}-{description}"))
    }
    async fn wait_approval(
        &self,
        approval_id: &str,
        cancellation: CancellationToken,
    ) -> Result<bool, RunError> {
        // Wait for the user decision; return RunError::Cancelled when cancelled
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

After resolving an approval, call `agent.record_permission_decision(run_id, approval_id, approved, scope)` to record the fact. In plan mode (`SubmitRun::plan_mode`), tools whose `ToolClassification::plan_allowed()` is false are filtered out, and the runtime re-checks at execution time.

### 5. Timeline paging and live subscription

```rust
use agent_core::TimelineQuery;
use futures_util::StreamExt;

// Latest page (after / before are mutually exclusive)
let page = agent.timeline(TimelineQuery {
    session_id: "session-1".into(),
    limit: 50,
    ..Default::default()
})?;
for item in &page.items {
    println!("{} {} {:?}", item.cursor, item.kind, item.blocks);
}

// Live subscription (after behaves like Last-Event-ID)
let mut live = agent.subscribe_timeline("session-1", 0, None)?;
while let Some(item) = live.next().await {
    let item = item?;
    println!("live: {} {}", item.cursor, item.kind);
}
```

`TimelineItem` aggregates assistant output into `thinking` / `text` / `tool_calls` blocks, projects `tool_result` into `tool.completed` / `tool.error` payloads, and exposes `parent_run_id` for nested delegated runs.

### 6. Connect MCP tools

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

let ids = sync_server(
    agent.tool_catalog().as_ref(),
    "filesystem",
    "Filesystem",
    client,
    tools,
)?;
// Exposed as mcp_filesystem_<tool>; default ToolKind::External / Untrusted, approval-gated
```

### 7. On-demand skills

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

Only skill names / paths / descriptions enter the system prompt; the model calls `read_skill` to load body and resources, so context is not flooded by every skill.

### 8. Use llm-client directly

```rust
use llm_client::{ChatRequest, Credential, LlmClient, Message, RetryPolicy};

let client = LlmClient::builder(resolved_model)            // resolved from ProviderModelMetadata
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

Use `chat_stream` for back-pressured streaming (`Stream<Item = Result<ChatEvent>>`), `chat_cancellable` / `chat_stream_cancellable` for cancellation, and `prepare_chat` to preview normalized parameters and dialect-mapped effective values before sending. Full examples: [crates/llm-client/examples/custom_metadata.rs](crates/llm-client/examples/custom_metadata.rs) and [crates/llm-client/README.md](crates/llm-client/README.md).

### 9. Compact a long session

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

Compaction uses the frozen provider to write a handoff summary, keeps recent turns, and persists todos / file changes into the checkpoint — without creating an extra run.

## RunConfig essentials

`RunConfig` tunes one runtime: `max_steps`, `max_llm_failures`, `doom_loop_threshold`, `max_tool_output_chars`, `permission_mode` (`discuss` / `plan` / `interactive` / `auto`), `auto_approve`, `interactive_permissions`, `session_grants`, `compaction_enabled` and trigger / low-water ratios, `context_window` / `max_output_tokens`. Inject via `EmbeddedAgent::with_config` / `set_run_config`. `RunConfig::default()` uses `interactive` mode with compaction disabled.

## Relationship to danmo-work

`danmo-work` owns the models.dev v2 provider/model catalog, sync cache, provider connections, enabled models, generation defaults, SecretStore, and native settings API. It builds model clients with `llm-client` and implements `ChatProvider`. The agent never reads Work databases or scans Work configuration. See [docs/database-split.md](docs/database-split.md) and [docs/embed-sdk-boundary.md](docs/embed-sdk-boundary.md).

The Go loop / Turn Log remains the differential oracle; any loop behavior change must meet the zero-diff bar in [docs/go-loop-turnlog-recovery-parity.md](docs/go-loop-turnlog-recovery-parity.md).

## Verification

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo doc -p llm-client --no-deps
cargo run -p llm-client --example custom_metadata
```

## License

MIT
