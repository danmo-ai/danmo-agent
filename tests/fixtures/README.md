# Loop regression fixtures

确定性的 `TurnRunner` 回归夹具，由 `crates/agent-runtime/src/trace.rs` 加载，逐字段比较模型输入、事件类型/顺序/payload、Turn Log 和终态。最初从已冻结的 Go 实现录制，现在由 Rust 行为维护。

## Fixtures

- `turn-parallel-tools.json`：两个工具逆序完成，但 completed、Turn Log 和消息仍按调用顺序提交。
- `turn-cancel-tool.json`：工具执行中取消，工具结果和错误事件按原逻辑收尾。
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

## 规范化与更新

只规范化明确可变的数据：`createdAt`、`<turn-context>` 中的 `Current time` 和 `Working directory`；null 与空数组视为等价。其余字段不得过滤或重排。

有意修改 Loop 行为时，在同一个 PR 中更新受影响的夹具，并在 PR 描述里说明行为变化。
