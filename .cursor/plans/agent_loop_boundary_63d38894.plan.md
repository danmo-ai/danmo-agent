---
name: Agent Loop Boundary
overview: 复核后循环 crate 未改。最终边界仍是本仓库独立跑完 Agent Loop，Turn Log 为内部权威日志。多轮历史已从内部日志装载；待收口的是单轮宿主 history 回退、工具名特判、分事务写入和适配器依赖方向。
todos:
  - id: write-boundary-doc
    content: 把复核后的契约写入 docs/embed-sdk-boundary.md（闭环、Turn Log 单写者、注册/适配器），并在 README 「当前边界」加索引；不改运行时代码
    status: pending
isProject: false
---

# Agent Loop 最终方案

确认后只把本方案写入 [docs/embed-sdk-boundary.md](docs/embed-sdk-boundary.md)，并在 [README.md](README.md) 的「当前边界」加索引。不改运行时代码。代码搬迁另开任务。

## 复核

对照当前工作区（`9fd2f93`，唯一未提交 diff 是 [docs/database-split.md](docs/database-split.md)）。Rust crate 与上次审阅的结构相同，方案目标不改。文档更新的是 danmo-work 产品迁移进度，不是循环边界：REST 差分记为 515 项，自动化差分 23 项，`/config` 与 Search APIKey 标为已迁移，并写入 Linux Landlock / Windows win-token。这些实现不在本仓库的 crate 里，仍然不要拉进循环。

需要修正的一处事实：[crates/agent/src/lib.rs](crates/agent/src/lib.rs) 的 `retained_resume_history` 在同一 `external_session_id` 已有多次 Run，或宿主没带 history 时，已经从本仓库 `turn_log` 按 checkpoint 游标装载。`SubmitRun.history` 只在「该会话还只有这一次 Run 且 history 非空」时覆盖内部日志。收口是去掉这个单轮回退，不是从零再做一次历史装载。

以下缺口仍在，行号以当前文件为准：

- [crates/agent-runtime/src/runner.rs](crates/agent-runtime/src/runner.rs) 仍按名字特判 `ask_user`（约 830、1475 行）和 `read_skill`（约 1703 行）。
- [crates/agent-runtime/src/prompt.rs](crates/agent-runtime/src/prompt.rs) 仍是从 Go `prompt_builder.go` 生成的产品提示词。
- [crates/agent-core/src/run.rs](crates/agent-core/src/run.rs) 的 `SubmitRun` 仍带 `project_id`、`plan_mode`、`history`、`checkpoint_todos`、`checkpoint_file_changes`。`RunTrace` 仍在 `agent-core`。
- `EmbeddedAgent::new` 仍只接受 `SqliteRunStore`。`publish_event` 与 `generate_title` 仍在门面。委派恢复仍匹配 `delegate.started` 和 `agent_mode == "subagent"`。
- [crates/agent-store/src/lib.rs](crates/agent-store/src/lib.rs) 的 `append_event` 与 outbox 同事务；`append_turn_log` 另开事务。模型和界面仍可能只修好一边。
- [crates/agent-tool-registry/src/lib.rs](crates/agent-tool-registry/src/lib.rs) 仍要求 `executor_url`，并依赖 reqwest / tonic。`CODE_GRAPH_SERVER_ID` 仍在 [crates/agent-mcp/src/lib.rs](crates/agent-mcp/src/lib.rs)。
- [crates/agent-provider/Cargo.toml](crates/agent-provider/Cargo.toml) 仍依赖门面 crate `danmo-agent`。
- [docs/database-split.md](docs/database-split.md) 第 6 节仍把产品 Turn Log 写成 work 的权威，并写「迁移期 Go Turn Log 仍是生产真相」。[README.md](README.md) 仍写 Go Loop 未切流、8 个 fixture 归零；parity 文档写 16 个。三份文档互相打架。

## 边界

本仓库是可嵌入的 Agent Loop。一次 Run 从 `submit` 到终态全部在本仓库完成，Turn Log 也在本仓库内聚：只有循环能追加、裁剪、关闭和用来恢复。danmo-work 以及其他业务程序是宿主。宿主注册工具和适配器，订阅事件，读取 Turn Log 做自己的界面投影。宿主不驱动 Step，不补状态机，不写 Turn Log。

对外粒度与 OpenCode SDK 的一次会话运行相同。进程模型不同：默认同进程 crate；gRPC / agentd 只是同一 API 的远程适配器，不是循环本身。

```mermaid
flowchart TB
  host[Host]
  subgraph loop [This repo]
    api[Session API]
    runner[TurnRunner]
    log[TurnLog and Checkpoint]
    events[AgentEvent]
    ports[Ports]
    api --> runner
    runner --> log
    runner --> events
    runner --> ports
    log --> runner
  end
  subgraph adapters [Host adapters]
    tools[Tool registration]
    chat[ChatProvider]
    permission[Permission]
    skills[Skills and instructions]
    store[RunStore]
  end
  host --> api
  host --> adapters
  adapters --> ports
  api --> host
```

## 循环内聚

没有宿主代码参与，Run 也能从接受跑到完成、失败或取消。可选适配器缺省时用内置默认，不因为缺少 danmo-work 类型停在半截。

- 调度：schema 校验、并行或串行、按调用顺序提交、panic 变为工具错误、未知工具终态。串行和压缩标记来自工具注册，不来自工具名，也不由宿主逐个放行。
- 权限：循环创建请求、等待、超时、取消并写回同一次执行。适配器只回答允许或拒绝。没有适配器时按信任级别的内置默认结束该次调用。
- 停止条件：失败预算、退避、取消不重试、doom-loop、max-steps 的最后一次无工具回答，都在 `agent-runtime`。
- 恢复：`cancel` 先落状态再停执行。`recover_running` 关闭未完成工具对、空日志失败、再 `resume`。下一步模型输入由本仓库从 Turn Log 和 Checkpoint 重建。
- 未归零的循环路径（委派调度、审批持久化失败、迟到 soft-steer、取消竞态、其余崩溃点）继续在 `agent-runtime` 补完。渠道、浏览器、沙箱（含文档里新写的 Landlock / win-token）、Office、产品 REST 不进入本仓库。

宿主代码只在循环调用适配器时执行：`ChatProvider::chat`、`ToolHandler::execute`、权限答复、`SkillProvider`、`RunStore`。回调返回后，下一步仍由 `TurnRunner` 决定。`TurnRunner` 是唯一执行路径，不能替换，也没有 Step API。

## Turn Log 内聚

Turn Log 是循环的模型历史，不是产品审计表。它和 Run、Checkpoint、RunResult 同属本仓库。`turn_log` 表、runner 的 `TurnLog::append`、门面上的只读 `turn_log(run_id)` 已经是这个方向。最终契约是单写者，并去掉剩余的第二权威。

写入只发生在循环内部，和对应的 `AgentEvent` 同一决定：

- 用户目标在 Run 开始时写入 `user`。
- 助手消息和 `tool_calls` 先于任何 `tool_result`。
- 工具结果按调用顺序写入，不按完成顺序写入。
- `args_repaired` 只进事件流，不进 Turn Log。
- 文件变更等产品副作用由 `ToolResultObserver` 通知宿主，失败不能回滚这一条 Turn Log。
- 嵌套 Run 的条目留在子 Run，不混进父 Run。
- 取消和恢复时，`close_incomplete_tool_pairs` 同时补 Turn Log 的 `tool_result` 和事件流的 `tool.error`。这两笔今天各开事务，要收成同一次提交。

读回也只认这份日志：

- 多轮会话已经按 `external_session_id` 读取各 Run 的 Turn Log，并用 checkpoint 的 `retain_from_turn_id` / `retain_skip_messages` 裁剪。保持这条路径。
- 去掉单轮且 `SubmitRun.history` 非空时改用宿主历史的分支。一次性导入若仍需要旧历史，走单独的导入适配器，写进 `turn_log` 之后权威只剩这张表。
- 交给模型前经 [crates/agent-runtime/src/turnlog.rs](crates/agent-runtime/src/turnlog.rs) 去掉尾部未完成工具调用和孤儿结果。
- Resume 不再做第二次截断。目标去重只看当前 Run 的日志。优先级是：日志里的用户目标，其次 Run 上的 goal。
- 压缩在循环内读取并回写摘要 checkpoint。宿主不在下一轮提交前替循环裁历史。
- JSONL `start` / `entry` / `end` 由本仓库导出。宿主要 zip 或界面时调用读取接口，不自己重拼配对。

宿主可以保留自己的 history 投影，键是 `(run_id, ordinal)`，只从 `turn_log(run_id)` 或事件订阅复制。投影失败就重放，不反向修改 Turn Log。宿主不追加、不裁剪、不修复配对，也不把投影当恢复源。

`AgentEvent` 仍是投递流，`seq` 由循环分配，供 UI 至少一次订阅。Turn Log 是模型历史。两份都由循环写，职责不同，宿主都只读。

## 外部集成

依赖方向固定：循环依赖端口，适配器依赖端口，宿主依赖会话 API。`agent-runtime` 不依赖 danmo-work，也不依赖某个具体适配器 crate。

注册进同一个 `ToolCatalog`。同进程注册要描述符、schema、`ToolHandler` 和行为标记：默认可并行或必须串行；压缩为普通截断、钉住原文或可重读占位；再加上现有 `ToolKind` / `ToolAccess` / `ToolTrust`。不需要 `executor_url`。`ask_user`、`read_skill` 的旧行为由注册方打标记，runner 只读标记。

适配器每个外部系统一个，循环只认 trait：

- `ChatProvider`：`llm-client`、mock 或 agentd。密钥留在适配器里。
- `RunStore`：默认 SQLite，测试可用内存。Turn Log、事件、checkpoint、结果的 schema 和迁移只在这个端口后面。
- `PermissionHandler`：只答复。等待和超时在循环内。
- `SkillProvider`：返回快照和正文。循环负责当次注册和 resume 时重新解析。
- `InstructionProvider`：宿主提示片段。循环只保留自己的句子（步数耗尽、工具错误提示），再按顺序拼接。知识库、表格、memory、委派话术属于宿主片段。
- `SteerSource`：宿主提交文本，循环决定注入时机。
- `Workspace` 与文件、MCP、HTTP、gRPC ToolBridge：可选工具适配器。MCP 发现的工具走同一条 `register`。`CODE_GRAPH_SERVER_ID` 不属于 MCP 客户端。

`SubmitRun` 的循环字段是 `command_id`、外部会话引用、模型引用、goal、附件、指令片段、tool grants、max steps、checkpoint 引用。`project_id`、plan、todo、file changes、agent mode 放进指令片段或工具上下文扩展槽，由宿主适配器填写，循环不解释业务含义。

构建只有注册：

```text
Agent::builder()
  .store(sqlite_or_memory)
  .provider(chat_adapter)
  .register_tool(descriptor_with_flags, handler)
  .permissions(permission_adapter)
  .instructions(instruction_adapter)
  .skills(skill_adapter)
  .build()
```

会话 API 保持：`submit` 持久化接受后返回 `run_id`，相同 `command_id` 且请求一致则返回同一 Run，冲突报错；`subscribe(run_id, after_seq)`；`wait_result` 重启后仍可读；`turn_log(run_id)` 只读；`cancel` / `resume` / `recover_running` 走同一条路径。关闭任意 `publish_event`。`generate_title` 移出循环 API，宿主用自己的一次性 `ChatProvider` 调用。

danmo-work 是第一组适配器：模型工厂、产品工具、技能、指令包、审批 UI、对 Turn Log 的只读投影。可以放在本仓库的可选 crate，也可以放在 danmo-work。无论放哪，runner 都不引用它们。现有 Go 差分由这组适配器的测试守住。

## 落地顺序

每一步之后，无 danmo-work 的测试都能从 `submit` 跑到终态，并且 Turn Log 可独立恢复下一步模型输入。Work 适配器测试继续守住现有提示词、事件投影和日志形状。未归零的缺口在本仓库补，不挪到宿主。

1. 写 [docs/embed-sdk-boundary.md](docs/embed-sdk-boundary.md)，内容就是本方案。README 只加索引，并改掉「8 个 fixture / Go 仍是生产真相」与 parity 文档、database-split 不一致的句子。database-split 第 6 节改为：权威 Turn Log 在 agent.db，由循环单写；work 只保存只读投影。第 13 节的产品迁移清单不再当作本仓库边界。
2. 端口下沉。`RunProviderFactory` 与 `RunStore` 归循环端口。`agent-provider` 只依赖端口。`RunTrace` 移出 `agent-core`。
3. 注册标记替换工具名。产品提示词移到指令适配器。`generate_title` 和任意 `publish_event` 离开循环 API。
4. Turn Log 单写者收口。需要同时出现的日志条目和事件同事务提交。去掉 `retained_resume_history` 里单轮宿主 history 回退。跨 Run 历史继续按 `external_session_id` 从本仓库日志和 checkpoint 装载。导出 JSONL 留在本仓库。宿主投影改为只读。
5. 同进程工具注册去掉 tonic 和 `executor_url`。远程执行放进 ToolBridge 适配器。
6. 在 `agent-runtime` 内补完委派、审批失败、soft-steer 时机、取消竞态和崩溃恢复，用 fixture 归零。

不把渠道、浏览器、沙箱、Office 拉回本仓库。不把循环改成必须连接 agentd。不增加 Step API。不在未归零场景上宣布已经替换 Go 生产循环。
