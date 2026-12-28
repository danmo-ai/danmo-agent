# Embedded Agent 与 Timeline 边界

## 唯一事实源

一次 Run 由本仓库从 submit 执行到终态。宿主不驱动 Step，不补写运行状态，也不把宿主 history 当作恢复来源。

`agent.db/event_journal` 是唯一追加式事实日志：

- `MODEL`：允许进入模型历史；仍由类型白名单二次约束。
- `TIMELINE`：允许进入 UI 时间流。
- user、assistant、tool_result 可以同时具有两种角色。
- step、permission、delegate、usage 等只进入 Timeline，不进入模型上下文。
- reasoning_content 与 Provider 回放字段保存在 assistant 同一行；signature/redacted 不进入普通 UI DTO。
- tool_result 同时保存模型 output 和 presentation；terminal 工具事件不再复制 output。

旧 agent_events、turn_log、product_stream_events 和 v1 events API 不参与新运行时。旧数据只由一次性迁移工具读取。

## 写入与投递

JournalWriter 是内部唯一写入口。Run 接受、初始 turn.started/user 与 Outbox 同事务提交；其他事实也在提交后通知订阅者。宿主只能调用明确的审批、委派等用例，不能任意 publish_event。

ModelHistoryReader 用于模型恢复，InternalJournalReader 用于恢复/用量/导出，TimelineProjector 用于安全 UI DTO。控制面 Run、Approval、Checkpoint 不通过 Timeline 重放替代。

## UI API

```text
GET /api/v2/sessions/{sessionId}/timeline?after={cursor}&limit=100
GET /api/v2/sessions/{sessionId}/timeline?before={cursor}&limit=100
GET /api/v2/sessions/{sessionId}/timeline/stream?after={cursor}
```

- after/before 互斥且排他，cursor 是不透明字符串。
- 默认返回最新页，items 始终正序。
- assistant 使用 blocks 聚合 thinking、text、tool_calls。
- SSE 使用 event: timeline 和 id: cursor，支持 Last-Event-ID。
- 客户端按 item.id 去重，不按 createdAt 排序。
- 嵌套 Run 默认包含在 Session 时间流，可用 runId 过滤。

### 上下文与模型系统事件

以下事件只进入 Timeline，不进入模型历史。宿主应渲染为可展开的系统事件节点，而不是聊天气泡：

| type | 一级信息 | 展开信息 |
| --- | --- | --- |
| `context.trimmed` | 轻量裁减、`messagesRemoved`、`tokensFreed` | `reason`、裁减前后消息数与 token 数 |
| `context.compacted` | 深度摘要、`turnsCompacted`、token 变化 | `summary`、保留游标、checkpoint 文件 |
| `model.switched` | `fromModel → toModel` | `trigger`、`reason`、`effectiveAt` |

公共字段 `status` 和 `trigger` 用于状态与来源展示。`context.trimmed` 仅在上下文实际变化时产生；`model.switched` 仅在同一 Session 的相邻根 Run 模型不同且从下一轮生效时产生。深度摘要保留原有 `context.compacted` 类型，并增加 `operation: deep_summary`、`summary`、`retainFromTurnId` 和 `retainFromOrdinal`，旧客户端可继续读取原有统计字段。