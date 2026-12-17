# Go / Rust differential fixtures

These fixtures are recorded from the real Go implementation. They are migration oracles, not hand-written idealized event streams and not proof that a Rust Loop already exists.

## Current recordings

- `go-basic-trace.json`：基础请求、reasoning、Usage、事件和 Turn/Session 状态。
- `turn-parallel-tools.json`：两个工具逆序完成，但 completed、Turn Log 和消息仍按调用顺序提交。
- `turn-cancel-tool.json`：工具执行中取消，工具结果和错误事件按原逻辑收尾。
- `recover-nested-empty-approval.json`：nested/empty Turn 失败、pending approval 过期、synthetic tool result 和 Session 终态。
- `resume-checkpoint-tool-pair.json`：从 checkpoint 和未完成工具对恢复，goal 不重复、配对完整、恢复后完成。
- `turn-approval.json`：interactive 审批通过后继续执行并产生 permission.ask。
- `turn-compaction.json`：压力压缩丢弃最老工具对，最近工具结果完整保留。
- `turn-doom-loop.json`：连续重复工具签名触发 doom_loop 终止。
- `turn-max-steps.json`：最后一步注入固定 max-steps prompt 且 tool_choice=none。
- `turn-soft-steer.json`：模型准备结束时消费 soft-steer，并在同一 Turn 继续下一次模型调用。
- `turn-llm-failure-retry.json`：LLM  transient error 写入 synthetic retry message，随后成功恢复。
- `turn-unknown-tool.json`：未知工具不执行，按原顺序生成 tool.error 和带提示的 tool result。
- `turn-approval-rejected.json`：高风险工具审批拒绝后不执行，记录固定拒绝结果。
- `turn-ask-user-serial.json`：ask_user 先于同批副作用工具执行，结果仍按模型 call 顺序提交。
- `turn-tool-panic.json`：工具 panic 降级为普通 tool.error/tool result，Turn 可继续。
- `turn-alternating-doom.json`：A-B-A-B 连续交替达到窗口后触发 doom_loop。
- `turn-doom-batch-cancel.json`：并行批次中触发 doom 后，后续 call 以 cancelled 收尾且不执行。

Go tests load and byte-compare these files on every run. Rust `agent-core` parses them and validates their semantic invariants. Only regenerate when an intentional Go behavior change has been reviewed:

```bash
UPDATE_TRACE_FIXTURES=1 go test ./core/runtime -run 'TraceFixture' -v -count=1
```

Run the same tests without the environment variable afterward to prove the checked-in fixture is stable.

## Deterministic normalization

Only explicitly variable data is normalized:

- `createdAt` becomes Go zero time;
- `Current time: ...` in `<turn-context>` becomes `Current time: <normalized>`;
- `Working directory: ...` in `<turn-context>` becomes `Working directory: <normalized>`;
- nil slices become empty arrays where required, and Rust accepts null/empty as equivalent representations.

Model input, event type/order/payload, Turn Log entries and terminal statuses are not filtered or reordered. UUIDs and other variable IDs require an explicit mapping in future fixtures; ignoring them is not allowed.

These recordings still do not satisfy the full 100% cutover gate. Delegation, approval persist/wait failure, late/last-step soft-steer, cancellation during approval/backoff and all crash boundaries still need recordings and zero differential.