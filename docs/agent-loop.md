# Agent Loop / Turn Log / 恢复

Rust 实现是唯一维护的版本；Go 版本已冻结，不再作为差分 oracle 或设计约束。

## Loop（`agent-runtime::TurnRunner`）

- 每个 step：取消检查 → 必要时压缩 → 调用模型 → 发布 thinking/message/usage → 执行工具 → `step.ended`。
- 最后一步追加 max-steps 提示并设 `tool_choice=none`。
- LLM 错误分三类：
  - 可重试：写一条 synthetic retry 消息，backoff 后重试，受 `max_llm_failures` 限制。
  - `LlmFatal`：立即失败。
  - `ContextOverflow`：先强制压缩再重试；压缩后历史不再变小则失败。
- 工具执行：
  - assistant(tool_calls) 先写入 Turn Log，然后才执行工具。
  - 门禁和 `ask_user` 串行，其余工具并行执行；结果按调用顺序提交。
  - unknown tool、拒绝、审批失败、panic、超时都转成普通工具错误，Turn 继续。
- 每个工具一完成就写入 `tool.settled`（内部记录，flags=0），崩溃后可以补回真实输出。
- doom-loop：同一签名（`tool + describe + hash(arguments)`）连续出现或 A-B-A-B 交替达到阈值时终止，本批剩余调用以 cancelled 收尾。
- soft steer 只在并行工具结束后或模型准备停止时注入。
- Turn Log 写失败时以 `RunError::Persistence` 结束，不静默继续。
- 可选超时（默认关闭）：`llm_call_timeout`、`tool_timeout` / `ToolHandler::timeout()`、`approval_timeout`（超时按拒绝处理）。

## Journal（`agent-store::SqliteRunStore`）

`event_journal` 只追加，一条记录可以同时属于两种视图：

- MODEL：模型历史（`user` / `assistant` / `tool_result`），用于重建下一次请求。
- TIMELINE：UI 事件流。

终态用 `finish_with_event` 写入：run 结果和终态事件在同一事务里，且只有第一次写入生效，迟到的完成不会覆盖取消。

## 取消

`EmbeddedAgent::cancel` 先取消本进程任务，再立即写 cancelled 终态。同 session 的其他运行中 run（含子 agent）一并取消。还没开始执行的 run 也会立即终结，`wait_result` 不会悬挂。

## 进程内监督

每个 run 由一个 supervisor 任务监督：

- 按 `run_lease_ttl/3` 续约租约（`owner_id` / `lease_until`）。
- loop panic 或被 abort 时写入 `turn.failed`，释放 session 和执行槽位。

## 崩溃恢复（`EmbeddedAgent::recover_running`，`crates/agent/src/recovery.rs`）

1. 孤儿 run 的范围：状态为 running、不在本进程活动集合中，且没有其他进程持有的未过期租约。先处理子 agent，再按 `created_at` 从新到旧处理。
2. `repair_interrupted_run`（幂等）：
   - 未决审批补写 `permission.decided{approved:false, reason:"expired"}`。
   - 每个未关闭的工具调用补写一条 `tool_result`，同时进入模型历史和时间线：有 `tool.settled` 的用真实输出，没有的写 `expired (process restarted)`。
   - 被关闭的 `ask_user` 额外发布 `ask_user.expired`。
3. 子 agent 直接 failed，然后为父 run 结算 `delegate.completed`。
4. 父 run 先结算已完成或丢失的子 agent。以下情况直接 failed：
   - 没有模型历史；
   - 同一 session 已经恢复了更新的 run；
   - `attempt` 达到 `max_run_attempts`。

   其余 run 走 `resume`。

`resume` 和 `submit` 共用同一条执行路径（相同的 system prompt、剩余步数预算、终态事件），只是额外发布一次 `turn.started`。

## 测试

- `crates/agent-runtime/src/trace.rs`：`tests/fixtures/turn-*.json` 是确定性的 Loop 回归夹具，逐字段比较模型输入、事件和 Turn Log。
- `crates/agent/src/lib.rs` 的 `crash_*` / `recovery_*` 测试，以及 `crates/agent/src/recovery.rs` 的单元测试：覆盖各崩溃点、混合 settled/丢失的调用、审批/提问等待中崩溃、活租约和重试上限。
