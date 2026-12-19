# danmo-work / danmo-agent 数据库拆分方案

> 原则：单一数据源、单一写入口、只通过 API 交互。
>
> danmo-work 不读取 agent.db、不读取 agent 配置文件、不理解 agent 内部 schema。
> danmo-agent 不读取 work.db/history.db/store.db，不直接操作产品资源。
>
> 最终默认部署是 danmo-work Rust REST 内嵌 danmo-agent crate，通过 submit/subscribe_journal/timeline/wait_result/cancel/resume 函数 API 交互；gRPC 仅用于可选远程部署。内嵌不改变以下数据库和 API 边界。

## 1. 数据库所有权

| 存储 | 所有者 | 内容 | 对外方式 |
|---|---|---|---|
| `work.db` | danmo-work | 用户/组织/项目/产品会话/产品设置/权限/渠道/Secret 元数据 | REST/Host API |
| `history.db` | danmo-work | 旧版历史的一次性迁移来源；新运行时不读写 | 一次性迁移工具 |
| `store.db` | danmo-work | Table Store 业务数据 | 产品工具/API |
| `agent.db` | danmo-agent | Run/Step、event_journal、单次 Run 的冻结 provider snapshot/profile、Checkpoint、Approval 运行态、命令幂等 | 内嵌函数 API |
| Model settings | danmo-work | models.dev 连接实例、启用模型、Protocol/Dialect/上游模型与生成 override | Work REST API |
| Catalog cache | danmo-work | models.dev v2 index/shard、sync state、Last-Known-Good | Work REST API |
| Secret values | danmo-work / OS Keychain | 真实 APIKey、Git/渠道凭据 | Secret API / 短期 credential |

`agent.db` 是逻辑名称，物理可以是 SQLite 文件或服务端数据库，但 schema 和迁移只归 danmo-agent。danmo-work 只看到 API DTO。

## 2. 聚合边界

### danmo-work 拥有

- ProductSession：产品会话、标题、项目归属、用户可见状态。
- ProductTurn：产品回合、goal、用户输入、产品状态、`agent_run_id` 映射。
- ProductSettings：UI、渠道、市场、插件、项目路径、产品权限策略。
- ModelSettings：models.dev 连接实例、启用模型、稀疏 override 与生成默认值。
- ModelCatalog：models.dev v2 同步、缓存、可用性和设置页投影。
- SecretStore：真实密钥和 secret_ref 解析。
- Timeline 内存展示适配：面向 UI/审计，不持久化事件正文副本。
- TableStore、文件、Git、Terminal、Office 等业务资源。

### danmo-agent 拥有

- Run/Step：模型—工具循环状态机。
- Checkpoint：恢复游标、压缩 checkpoint、运行快照。
- Event Journal：模型与 UI 共用的唯一追加式事实日志；ModelHistory 和 Timeline 均为投影。
- ApprovalRequest：运行态审批请求、等待/超时/取消状态。
- CommandIdempotency：StartRun/Cancel/Approve/Resume 等命令去重。

## 3. 工具注册与执行

- danmo-agent 拥有统一 ToolRegistry、schema 校验、调度、审批、并行/顺序、取消和恢复。
- 工具来源分为 builtin、external、mcp，但进入同一注册表和调度路径。
- danmo-work 实现 Table Store、文件、Git、Terminal、Office 等产品工具，并通过 ToolService 注册描述符。
- 最终 Rust 同进程部署时，danmo-work 以 `Arc<dyn ToolHandler>` 注册产品工具，agent 直接函数回调；独立工具进程和远程部署通过通用 ToolExecutor.Execute over UDS/gRPC 回调。两种方式都不直接访问对方的内部 DB/schema。
- MCP server 配置和 secret_ref 由 danmo-work API 提供；agent-mcp 负责发现、动态注册、tools/call 和生命周期更新。
- proto 只定义通用工具信封，不为具体工具增加 RPC/message；新增工具不污染 agent 代码。
- 工具描述符版本化，注册幂等；真实凭据不进入工具 schema。

## 3.1 技能 Provider：无 Agent 技能存储

- danmo-work 继续拥有 SKILL.md、references、SkillManager、市场、插件/项目目录和 Agent 绑定。
- danmo-agent 通过 SkillProvider 按 RunResolveContext 拉取 SkillSnapshot，不建立技能表、不扫描 work 目录、不保存技能正文。
- 系统提示词只注入按 path 排序的 `<available_skills><path>` 与 description；read_skill 以同一 path 直接读取正文或 references/scripts/assets。平铺 SkillDescriptor 只有 path/name/description/tool_ids；Agent 不解释 path，project scope 不作为模型工具参数。目录合并相对 ID 仅存在于 WorkSkillProvider 内部。
- 技能 ToolIDs 与 ToolBinding 进入同一 ToolRegistry 和调度路径；Resume 重新通过 Provider 解析。
- read_skill 压缩结果使用可重读占位符，ask_user 结果保持 pinned。

## 4. ID 映射

不建立跨数据库外键。

```text
work.ProductSession.id
  ↕ API external_session_id
agent.Run.external_session_id

work.ProductTurn.id
  ↕ API external_turn_id / command_id
agent.Run.id
```

work 保存 `agent_run_id` 作为映射；agent 保存 opaque external refs，不理解产品表结构。

## 5. 内嵌任务式 API 与交付语义

- `submit(SubmitRun)` 持久化接受后返回 `run_id`，不表示执行完成；`command_id` 相同且请求一致时返回同一 Run，冲突请求必须报错。
- `subscribe_journal(run_id, after_seq)` 重放 Journal 供控制面派生处理；UI 使用 `timeline(session_id, cursor)` / `subscribe_timeline`，事件至少一次投递。
- `wait_result(run_id)` 读取唯一权威 RunResult；结果可重复读取，进程重启后仍可获取。
- work 只保存 ProductTurn ↔ run_id 映射，不理解 Step，也不通过 Prepare/Chat 驱动产品 Agent Loop。
- Agent 不通过 REST 回调 work 交付结果；同进程由函数事件/结果交付，远程由同一 AgentApi 的 gRPC 适配器交付。
- `submit_and_wait` 只是组合便捷接口，不能形成第二套执行路径。

## 6. Event Journal 的单权威

- `agent.db/event_journal` 是唯一追加式事实日志，一条事实只保存一行。
- `MODEL` 与 `TIMELINE` 是条目的投影角色；模型重建只接受 user/assistant/tool_call/tool_result 白名单。
- user、assistant、tool_result 同时承载模型与 UI 事实；agent.thinking/message 和 tool.completed/error 由 TimelineProjector 生成，不另存正文。
- Run 接受、初始 turn.started/user、Journal Outbox 在同一事务提交；所有事实提交后才能广播。
- Work 不再保存 product_stream_events 或 event_inbox 正文历史。Usage、文件变更和 ProductTurn 是可重放派生状态。
- 新代码不读取旧 agent_events/turn_log/stream_events，也不保留 v1 events API。存量数据由独立的一次性迁移工具转换。

## 7. 跨服务一致性：不用分布式事务

### Agent 侧 Outbox

```text
BEGIN agent.db
  append event_journal
  append journal_outbox(journal_id)
COMMIT
```

### Work 侧派生处理

```text
receive JournalEntry
BEGIN product.db
  更新 ProductTurn / 文件变更等派生状态
COMMIT
ack(run_id, run_seq)
```

UI 查询不经过该派生事务，直接调用 Agent Timeline API。

## 8. 审批拆分

- work：权限策略、用户身份、UI 决策、产品审计。
- agent：ApprovalRequest 运行态、等待、超时、取消、恢复。

流程：

```text
agent 创建 ApprovalRequest
  → work 投影审批 UI
  → 用户决策
  → work Approve API(command_id)
  → agent 更新运行态并继续
  → work 投影 decided/audit
```

不让 work 和 agent 各自维护一份可写审批状态。

## 9. Secret 拆分

- Work model settings 只保存 `secret_ref`。
- 真实值在 Work Secret Store / OS Keychain。
- 调用模型时：
  - work 解析短期 credential 传给 agent；或
  - agent 通过 work Secret API 按 secret_ref 获取短期 credential。
- agent 不把真实密钥写入普通 settings JSON、Catalog 或日志。

## 10. 迁移顺序：一次性 startup migration

代码不保留长期兼容层、双写或旧别名。存量数据在启动时做一次迁移：

1. **盘点表所有权**：标记 work-only、agent-only、projection、legacy。
2. **建立 agent.db / 新 work schema 和 API**：不共享表，不跨库外键。
3. **启动迁移**：检测 `schema_version` / `migration_version`，备份旧数据，一次性导入产品映射和必要历史投影。旧 LLM 配置、密钥和 provider/model 别名不导入；历史消息保留，旧模型引用允许失效。
4. **标记 migrated**：写入迁移版本和校验摘要；后续启动不再重复迁移。
5. **切换写入口**：新 Run/设置只写新权威；旧写入路径关闭。
6. **旧数据归档**：旧 DB/YAML 只作为备份/审计来源，不参与运行时兼容。
7. **删除旧代码**：旧 Provider、旧模型配置和兼容别名退出。

迁移失败必须可回滚到备份，不允许半迁移状态继续双写。

## 11. 回滚与备份

- work.db/history.db/store.db 与 agent.db 独立备份、独立 migration version。
- API contract version 独立升级。
- 启动迁移前备份旧数据，迁移后旧数据只作归档/审计，不保留运行时兼容层。
- 投影失败可重放 AgentEvent，不反向修改 agent 运行真相。
- 禁止通过直接 SQL 修 agent 内部状态来“修复”产品问题。

## 12. 多用户/服务端

- agent.db 可按 deployment/tenant 隔离，或在行级保存 scope。
- work REST 负责认证和 scope 映射。
- agent API 必须校验 scope token，不能只信任 work 传入的 user_id。
- 多实例 agent 需要命令幂等、事件 seq 单写者和 Catalog 同步锁/集中分发。
