# danmo-work / danmo-agent 数据库拆分方案

> 原则：单一数据源、单一写入口、只通过 API 交互。
>
> danmo-work 不读取 agent.db、不读取 agent 配置文件、不理解 agent 内部 schema。
> danmo-agent 不读取 work.db/history.db/store.db，不直接操作产品资源。
>
> 最终默认部署是 danmo-work Rust REST 内嵌 danmo-agent crate，通过 submit/subscribe_journal/timeline/wait_result/cancel/resume 函数 API 交互；gRPC 仅用于 Go 过渡和可选远程部署。内嵌不改变以下数据库和 API 边界。

## 1. 数据库所有权

| 存储 | 所有者 | 内容 | 对外方式 |
|---|---|---|---|
| `work.db` | danmo-work | 用户/组织/项目/产品会话/产品设置/权限/渠道/Secret 元数据 | REST/Host API |
| `history.db` | danmo-work | 旧 Go 历史的一次性迁移来源；新运行时不读写 | 一次性迁移工具 |
| `store.db` | danmo-work | Table Store 业务数据 | 产品工具/API |
| `agent.db` | danmo-agent | Run/Step、event_journal、模型设置、启用模型、Override、Checkpoint、Approval 运行态、命令幂等 | gRPC/API |
| Catalog cache | danmo-agent | models.dev shard、sync state、Last-Known-Good | Catalog API |
| Secret values | danmo-work / OS Keychain | 真实 APIKey、Git/渠道凭据 | Secret API / 短期 credential |

`agent.db` 是逻辑名称，物理可以是 SQLite 文件或服务端数据库，但 schema 和迁移只归 danmo-agent。danmo-work 只看到 API DTO。

## 2. 聚合边界

### danmo-work 拥有

- ProductSession：产品会话、标题、项目归属、用户可见状态。
- ProductTurn：产品回合、goal、用户输入、产品状态、`agent_run_id` 映射。
- ProductSettings：UI、渠道、市场、插件、项目路径、产品权限策略。
- SecretStore：真实密钥和 secret_ref 解析。
- Timeline 内存展示适配：面向 UI/审计，不持久化事件正文副本。
- TableStore、文件、Git、Terminal、Office 等业务资源。

### danmo-agent 拥有

- Run/Step：模型—工具循环状态机。
- ModelSettings：Provider 连接引用、启用模型、默认模型、生成默认参数、Protocol/Dialect Override。
- CustomModel/ModelOverride：私有模型和稀疏元数据修正。
- Checkpoint：恢复游标、压缩 checkpoint、运行快照。
- Event Journal：模型与 UI 共用的唯一追加式事实日志；ModelHistory 和 Timeline 均为投影。
- ApprovalRequest：运行态审批请求、等待/超时/取消状态。
- CommandIdempotency：StartRun/Cancel/Approve/Resume 等命令去重。
- CatalogSyncState：目录同步内部状态。

## 3. 工具注册与执行

- danmo-agent 拥有统一 ToolRegistry、schema 校验、调度、审批、并行/顺序、取消和恢复。
- 工具来源分为 builtin、external、mcp，但进入同一注册表和调度路径。
- danmo-work 实现 Table Store、文件、Git、Terminal、Office 等产品工具，并通过 ToolService 注册描述符。
- 最终 Rust 同进程部署时，danmo-work 以 `Arc<dyn ToolHandler>` 注册产品工具，agent 直接函数回调；Go 过渡、独立工具进程和远程部署通过通用 ToolExecutor.Execute over UDS/gRPC 回调。两种方式都不直接访问对方的内部 DB/schema。
- MCP server 配置和 secret_ref 由 danmo-work API 提供；agent-mcp 负责发现、动态注册、tools/call 和生命周期更新。
- proto 只定义通用工具信封，不为具体工具增加 RPC/message；新增工具不污染 agent 代码。
- 工具描述符版本化，注册幂等；真实凭据不进入工具 schema。

## 3.1 技能 Provider：无 Agent 技能存储

- danmo-work 继续拥有 SKILL.md、references、SkillManager、市场、插件/项目目录和 Agent 绑定。
- danmo-agent 通过 SkillProvider 按 RunResolveContext 拉取 SkillSnapshot，不建立技能表、不扫描 work 目录、不保存技能正文。
- 系统提示词只注入按 path 排序的 `<available_skills><path>` 与 description；read_skill 以同一 path 直接读取正文或 references/scripts/assets。平铺 SkillDescriptor 只有 path/name/description/tool_ids；Agent 不解释 path，project scope 不作为模型工具参数。目录合并相对 ID 仅存在于 WorkSkillProvider 内部。
- 技能 ToolIDs 与 ToolBinding 进入同一 ToolRegistry 和调度路径；Resume 重新通过 Provider 解析，与 Go 当前恢复语义一致。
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

- agent settings 只保存 `secret_ref`。
- 真实值在 work Secret Store / OS Keychain。
- 调用模型时：
  - work 解析短期 credential 传给 agent；或
  - agent 通过 work Secret API 按 secret_ref 获取短期 credential。
- agent 不把真实密钥写入普通 settings JSON、Catalog 或日志。

## 10. 迁移顺序：一次性 startup migration

代码不保留长期兼容层、双写或旧别名。存量数据在启动时做一次迁移：

1. **盘点表所有权**：标记 work-only、agent-only、projection、legacy。
2. **建立 agent.db / 新 work schema 和 API**：不共享表，不跨库外键。
3. **差分验证**：Go Loop 生产期间，Rust Run 录制回放，比较 AgentEvent、Turn Log、DB 状态和恢复；差分归零是切换门槛。
4. **启动迁移**：检测 `schema_version` / `migration_version`，备份旧数据，一次性导入模型设置、启用模型、Override、产品映射和必要历史投影。
5. **标记 migrated**：写入迁移版本和校验摘要；后续启动不再重复迁移。
6. **切换写入口**：新 Run/设置只写新权威；旧 Go 写入路径关闭。
7. **旧数据归档**：旧 DB/YAML 只作为备份/审计来源，不参与运行时兼容。
8. **删除旧代码**：Go Loop、旧 Provider、旧模型配置和兼容别名退出。

迁移失败必须可回滚到备份，不允许半迁移状态继续双写。

## 11. 回滚与备份

- work.db/history.db/store.db 与 agent.db 独立备份、独立 migration version。
- API contract version 独立升级。
- 切流前保留 Go 回退路径；启动迁移前备份旧数据，迁移后旧数据只作归档/审计，不保留运行时兼容层。
- 投影失败可重放 AgentEvent，不反向修改 agent 运行真相。
- 禁止通过直接 SQL 修 agent 内部状态来“修复”产品问题。

## 12. 多用户/服务端

- agent.db 可按 deployment/tenant 隔离，或在行级保存 scope。
- work REST 负责认证和 scope 映射。
- agent API 必须校验 scope token，不能只信任 work 传入的 user_id。
- 多实例 agent 需要命令幂等、事件 seq 单写者和 Catalog 同步锁/集中分发。

## 13. 当前实现状态

已实现：

- ToolDescriptor/远程 proto 携带 ToolKind、AccessFlags、ToolTrust；Work 声明工具行为，Agent 统一 Plan/审批门禁，Unknown/Untrusted 默认 deny/approval，不再维护 Plan 工具 ID 白名单；
- `danmo-agent` 内嵌 `EmbeddedAgent`：submit/subscribe（终态检查前重复 drain 事件，修复消费期间 run 结束丢失尾事件的竞态）/wait_result/cancel/resume/recover_running、command 幂等和本地 ToolHandler；启动恢复复用 Go 差分 RecoveryManager/ResumeSpec，空日志 Run 失败、未完成工具对先关闭再恢复；
- `agent-store` SQLite agent.db：Run、Event Journal、RunResult、ModelHistory 投影、Checkpoint 和 Journal Outbox，事实与 Outbox 同事务；Checkpoint retain 历史恢复、Outbox 未确认批量读取/幂等 ack 和产品投影确认；
- EmbeddedAgent 一次性 LLM compaction：Go prompt、冻结 Provider 快照、3 分钟超时、token/turn 触发、最近 Turn 保留、增量 summary、context.compacted 和失败回退，不创建额外 Run；
- `server-rust` Run/Resume API 通过函数调用 EmbeddedAgent，不读取 agent.db；
- `CatalogRunProviderFactory` 直接复用 Agent Catalog/Settings，SecretResolver 仅在运行开始时提供短期凭据，SubmitRun/agent.db 不保存真实密钥；
- `server-rust` 默认 Composition：Catalog、FileSettings、WorkSkillProvider、WorkSecretResolver、agent.db 和启动 recover_running；work secret_ref 使用 llm_config:<id> 只读解析 work.db；
- SkillProvider/SkillSnapshot、Go 格式技能元数据（<id>/<description>，`SkillDescriptor.id`）、read_skill、技能 ToolBinding、capability.activated 和 read_skill/ask_user 压缩特例；无 Agent 技能存储；
- danmo-work `WorkSkillProvider`：Home/plugin/project 扫描与覆盖、ambient/subagent 解析、SKILL.md frontmatter、references/scripts/assets、绝对路径、placeholder、插件 remap 及 EmbeddedAgent 组合闭环；
- agent-settings File/Memory Store 和 Settings gRPC；
- Catalog 内部缓存与同步状态；
- Go 显式 MigrateModel；
- Rust REST 模型/Settings 本地直连与可选 gRPC 代理、ChatStream/SSE 和 Cancel；默认 main 无 agentd 启动，本地 Catalog/FileSettings 与 RunProviderFactory 共用实例；
- AgentEvent/Turn Log 差分工具和 16 个零差异场景；
- Rust ProductSession/ProductTurn 与 Agent Run 映射，独立 product.db 的 Inbox/StreamEvent 幂等投影，以及 `/api/v1/sessions`、turns、events/poll、live SSE 闭环；多轮历史进入 SubmitRun，Resume 只在当前 Turn 内做 goal 去重；图片附件经过类型/base64/大小校验后进入消息 Parts，并随 Turn Log 和 Resume 保留；Plan Mode 按 ToolKind/access/trust 能力模型过滤并在 call-time context 注入 plan prompt，执行前 PolicyGate 二次拒绝，ProductTurn/Resume 继承且不写入持久日志；审批按类型默认规则、trust 和 high-risk 升级，Unknown/Untrusted 保守拒绝或审批；create_plan/update_plan 通过 ProductStreamEvent 发布 plan/todos；自动标题使用独立一次性 Chat，不创建 Run，skipAutoTitle 可禁用；
- Rust Table Store/store.db、tables REST 和 table_upsert/get/query/delete/list 本地 ToolHandler，通用 ContextualToolHandler 注入 Run 上下文；
- ProductApprovalFactory、审批持久化、decide API、permission.ask/decided 投影和启动 pending approval 过期；
- 真实 ask_user ToolHandler、ask_user.pending 幂等投影、/asks/:id/resolve 回答唤醒、答案 tool.completed、取消 waiter 清理和恢复过期关闭；__session_id/__call_id 工具上下文注入；
- ProductSteerFactory、持久化 pending queue、编辑/排序/清空、原子 dequeue/claim、回合结束自动 drain、启动恢复和 Resume soft-steer；Product SSE backfill + live seq 去重；
- Rust ProjectManager/Project CRUD、项目 Session 列表、Session PATCH/事务级联 DELETE；生产 Turn 按项目工作目录生成 call-time turn-context，Project 删除不级联 Session，与 Go 一致；
- Project 文件树/读写/上传/raw REST 与 read_file/write 本地 ToolHandler，统一项目路径边界、写路径 symlink 防逃逸、Turn 内覆盖前读取校验；edit/edit_batch 精确替换、顺序原子 batch 和 diff 已接入，apply_patch Begin Patch/统一 diff、多文件原子应用与 Move 已接入；file_op、grep、glob 已接入本地 ToolHandler，含 gitignore/默认剪枝与 symlink 规则；grep 优先使用 ripgrep（WORK_RIPGREP_BIN/home/bundled/PATH 解析、--json 解析、max 截断、include/ignore/context 语义、失败回退纯 Rust walker，meta 含 engine/total_matches/truncated）；文本编码已迁移（UTF-8/BOM/UTF-16LE/BE/GB18030 检测与往返、CRLF/CR 归一化与写回保留、read/edit/write/edit_batch/apply_patch 转 UTF-8 并保留行尾、省略编码/转换提示与 meta、写文件保留权限位）；edit/edit_batch 已接入 exact→indent fuzzy→whitespace fuzzy 匹配级联、closest match 相似度提示与 line-number-prefix 提示；read_file 缺失文件提供 Levenshtein 近似建议；read_file/grep/glob 通过 Workspace::resolve_read_path 支持只读 `$WORK_HOME/plugins` 与 `$WORK_HOME` 变量展开，写工具仍限制在项目内；文件工具主行为已对齐 Go，仍待全量差分验收；
- Project Git 本地 REST：init/status/diff/stage/commit/log/branches/remotes，参数化 git 命令、未跟踪合成 patch 和凭据掩码；`git-credentials` GET/POST(project)/DELETE(host)、secret store 加密保存 `git.cred.*`、`.git-credentials` 派生、`git-stream?op=pull|push|fetch` SSE 流式操作、凭据注入/脱敏/超时/并发忙保护已迁移；
- 文件型 AgentManager/只读 agents REST、agent-aware SubmitRun 和 available_agents；delegate_agent 独立嵌套 Run/ProductTurn、turn_path 防循环/限深、结构化报告、父子取消传播、子阻塞交互、嵌套投影隔离及启动 delegate.completed 失败回填；完整 Agent 管理和并行嵌套差分待完成；
- Work Computer 后端与工具：`computer/` 目录拆分为 `backend.rs`（`ComputerBackend` async trait + `ComputerConfig`/`WindowInfo`/`RawImage`/`BackendStatus`/`ComputerSession`）、`mod.rs`（Manager 公共语义：scope/zoom 坐标映射、unchanged 去重、`image` 库最大边 nearest 缩图 + JPEG q82、20MiB 限制、强制 desktop_control 审批、computer 全动作工具）、`macos.rs`（Go parity MacHelperBackend：`dq-darwin-input` probe/displays/windows/cursor/move/click/drag/button/scroll/type/key、`screencapture -R`、osascript AXRaise/key fallback、Screen Recording/Accessibility 探测）、`x11.rs`（Go parity 共享 X11 命令语义：`X11Runner` 抽象、HostX11Runner 本机 `xdotool`/`wmctrl`/`xdpyinfo`/`import`/`scrot`/`ffmpeg`、SandboxX11Runner 通过 SandboxRuntime `ExecDesktop` 容器内执行（`DISPLAY=:1`、import 截图 base64 回传）、Wayland-only 明确 degraded、list/focus/bounds/input/scroll/type/key/cursor 全命令映射与 parse 测试）；`windows.rs`（Go parity PowerShell/Win32 后端：Add-Type user32 P/Invoke、EnumWindows/GetWindowRect/focus、System.Drawing 截图、SendInput Unicode 分块输入、鼠标/滚轮/拖拽、Chord/hold key、cursor；probe 检查 powershell/pwsh）；`/computer/status` 按平台真实探测；vision gate 已接入（screenshot/zoom 按 ModelConfigRegistry.supports_vision 拒绝非视觉模型）；仍缺 Wayland 原生支持；
- Work Browser 后端与工具：`browser.rs` 实现 Chrome/Edge/Chromium 发现与 headless 启动（`DevToolsActivePort` 发现端口）、`runtime.browser.cdp_url` attach、desktop profile CDP attach 状态、per-session sticky tab（`/json/new` 目标 + 页面级 CDP WebSocket）、CDP `Page.navigate`/`Runtime.evaluate`/`Input.dispatchKeyEvent`/`Page.captureScreenshot`；`browser_navigate`/`browser_snapshot`/`browser_act`(click/type/press/scroll/select/hover)/`browser_screenshot`/`browser_close` 工具、snapshotJS refs 标注与格式化、SSRF/loopback/egress 校验与 network 审批策略、session tab close 与 launch 进程清理；`/browser/status` 改为真实探测；`web_fetch` 接入 `render=always/auto` 浏览器渲染分支；browser live：`GET /sessions/{id}/browser/live` WebSocket（axum ws，每会话 ≤4 观察者、会话校验 404/无 browser 503/超限 429、页面不存在返回 closed/error 状态与 LastFrame、独立 CDP WebSocket bridge 发送 `Page.startScreencast` JPEG 帧并 ack、状态 JSON connecting/live/closed/error、close_page 记录 closed LastFrame）；vision gate 已接入 screenshot/zoom/browser_screenshot/read_image；15 分钟 idle 回收已接入（acquire/watch 时 lazy sweep 关闭超时 tab）；
- Work Web/Utility 工具：`web_fetch`（HTTP/HTTPS 自动升级、SSRF 私网/回环/云 metadata 拦截、重定向逐跳校验、域名 egress CheckHost、allowlist 代理注入、重试/429/503 Retry-After、JSON/HTML 提取与最大字符截断；HTML 使用内置文本提取与 title，未移植 go-readability；浏览器 render 返回不可用）、`http_request`（方法白名单/body 校验/headers 类型校验/非文本响应只返回长度/状态与 Location）、`web_search`（duckduckgo HTML、bing HTML 及 Tavily/Brave/Bocha/Metaso/SearXNG/Baidu/Volcengine/Sofya API 与 API→HTML fallback）、`sleep`（可取消，上限 300s）、`read_image`（PNG/JPEG/GIF/WebP magic、尺寸解析、20MiB 限制、base64 Image part/meta）；接入 main 工具注册与 tool_grants；网络审批联动已接入：ToolHandler::approval_requirement 按 sandbox deny/allowlist 生成 `network`/`network_domain` 策略，runner 发布带 reason/domain/scopeOptions 的 permission.ask，ApprovalHandler::wait_approval_outcome 返回 decision scope（product_approvals 决定 scope 持久化），ToolContext 携带 network_approved/approved_domain/approval_scope，web 工具执行时按 once/session 写入 SandboxRuntime turn/session 域名授权或 session 全网络授权并放宽本次 egress；模型 vision gate 已接入：read_image/browser_screenshot/computer screenshot 通过 ModelConfigRegistry.supports_vision(model_ref) 检查，未声明 vision 的模型返回明确错误（空 model 上下文测试兼容）；
- high-risk exec_shell 本地 ToolHandler：项目工作目录、产品审批、超时、退出码、stdout/stderr 捕获、输出上限、进程组取消；OS 沙箱已接入 `/sandbox/status` 配置：macOS seatbelt（sandbox-exec profile：write 限于 workspace+temp、read-only 禁写 workspace、network deny/allowlist 代理开放）、Linux bwrap（ro-bind 系统目录、workspace 只读/读写、`--unshare-net`）、host-weak 降级；env 过滤密钥前缀并注入 `WORK_HOME`/UTF-8 locale；`network=allowlist` 启动真实 loopback HTTP/CONNECT allowlist 代理（域名归一化、精确与 `*.suffix` 通配、拒绝 IP 字面量与 localhost/.local/metadata，deny 403/dial 502），exec_shell 注入代理环境变量并在代理激活时开放 OS 网络，配置热更新复用/替换代理，空域名 fail-closed；SandboxRuntime 提供 session/turn 临时域名授权（grant/revoke/clear 同步更新代理与 CheckHost 语义），审批后的全网络放行与域名授权已接入 exec_shell，stdout/stderr 改为单管道合并捕获以保留顺序，退出码错误文本对齐 Go；auto_approve 仅跳过 AutoApprovable 原因，dangerous_command/unsandboxed/desktop_control 仍强制审批；容器后端：`podman`/`docker` 真实执行已接入（per-project 容器 `danmo-wp3-<project>`、env tar gzip 解压加载与本地镜像 tag 补齐、workspace rw bind + WORK_HOME ro bind + git 凭据 bind、cpus/memory/pids-limit、network none/allow/list host 策略、allowlist 代理 env、image ready/daemon down 状态与 OS 沙箱自动降级、项目删除 teardown、desktop profile shm/端口/就绪探测）；`apple-container` 仍诚实不可用；
- product.db 持久 Memory、memory_read/memory_update、memories REST/allAgents，以及 todowrite 执行进度工具；Memory/进度按 ToolKind 接入 Plan，Go Memory 已纳入一次性迁移；
- ToolResult.meta 与 product_file_changes：文件工具结构化 path/op/diff/bytes、事务内幂等投影、Go file_changes 迁移和 Checkpoint 路径聚合；
- Usage/Activity 从 ProductStreamEvent llm.usage 与 Turn/Approval 实时聚合 Turn/Session/Project/Model/Agent 和日/周/月 Series，无双写统计表；历史事件自动重算，旧 rollup 不复制；
- agent-mcp：stdio / streamable-http（含 JSON 与 SSE 响应）JSON-RPC 客户端、initialize / tools/list / tools/call、Go 兼容 `mcp_<server>_<tool>` exposed name、description/risk/schema 与统一 ToolCatalog 注册/事务回滚/注销。
- Work MCP：`mcp.json` + installed plugin `mcp.json` 加载、REST CRUD / refresh-tools / tools toggle / OAuth begin+complete / catalog / install；会话缓存、stale session 重试、`${WORKDIR}` 发现时剥离/调用时替换、codegraph projectPath 注入；primary ambient 与 subagent bound MCP 工具 grant 挂载，delegation 子 Agent 继承绑定；MCP stdio sandbox/network policy：按 server.network 覆盖或 sandbox config（deny 默认）剥离代理环境变量、清空继承环境后仅保留非代理 env 与 server env，Linux 有 bwrap 时 `--unshare-net` 包裹；allowlist 策略且代理激活时注入 HTTP(S)/ALL/NO_PROXY 代理环境变量；Market 安装/卸载联动已接入。
- Work SecretStore：兼容 Go `work.db` `secrets` 表与 AES-256-GCM 格式（`WORK_SECRET_KEY` 或 host+home 派生），支持 Put/Get/Delete/DeletePrefix，已用于 MCP headerSecret 与 OAuth token/state。
- Work LLM Config / Model Config：REST `llm/configs` CRUD/fetch-models/refresh-models/toggle、`llm/models`、`llm/presets`、`model-configs` GET/PUT/refresh、`protocol-dialects`、`search/config` GET/PUT；启动时 `LlmConfigManager::sync_all_to_settings` 会把现有 work.db `llm_configs` 同步到默认 scope 的 `data/settings/default.json`（只存 `secret_ref`），直连 Rust 后端即可直接用已配置模型；Rust Native UI 的 `make dev-native`/`start_native.sh` 已切换为启动 `server-rust`（`make backend-rust`），打包 sidecar 改为构建 Rust backend；内置 default_models.yaml 与 refresh/diverged 语义、config.yaml root 保留写入；LLM Config 变更同步默认 scope 的 agent-settings（provider/base_url/secret_ref/dialect/enabled_models），EmbeddedAgent 可直接使用 Rust 设置页保存的 provider；`/config` 全量运行时配置已按 Go schema 校验/替换/响应形状对齐，Search APIKey 与配置持久化已迁移；
- Work 运行时配置与状态 API：`/config` GET/PUT（camelCase API ↔ snake_case config.yaml 递归转换、defaults 合并、runtime/llm/search/market/channels/remote section 保留式写入）、`/sandbox/status`、`/environment/status`（含 tar 安装探测 tarArch/tarBytes/downloadUrl/assetName/tarVariants/desktopTarVariants）、`POST /environment/tar/download`（按版本 GitHub Release env tar 下载、.partial 原子重命名、<1KiB 拒绝、host arch CLI 别名、错误 502）、`/browser/status`、`/computer/status`、`/remote/status`、`PUT /remote`、pair/revoke；Native Settings 运行时面板和 Agents 模块可读取/保存配置；OS sandbox（seatbelt/bwrap/host-weak）、podman/docker 容器后端、allowlist HTTP/CONNECT 代理与 MCP network deny/allowlist 已迁移；`/environment/status` 合并 container/docker/podman 字段（imageLoaded/tarPath/workspaceMount/resources/activeProjects/desktop endpoints/degraded）；apple-container 运行时已迁移（`container` CLI 校验、system status/start、host.container.internal DNS、镜像 inspect/list JSON/load/tag、inspect/list 状态解析、create/start/stop/delete/exec 参数差异、端口探测、proxy 环回重写、sandbox status 真实探测）；browser/computer 平台后端（macOS helper、Linux X11 host/sandbox desktop、Windows PowerShell）已迁移。
- Work Remote Connector：`remote.rs` 实现 WebSocket tunnel/v1 客户端（~/.danmo-work/remote.json 设备身份、Register/RegisterOK、15s 心跳/90s 读超时、1..30s 指数退避重连、binary frame + 9 字节头、TypeHTTPOpen/TypeHTTPBody/TypeHTTPRespOpen/TypeStreamClose/TypeError），入站 HTTP 流代理到本地 `localBase`（请求体缓冲/fin、headers 过滤 Host/Connection/Transfer-Encoding、32KiB 分块响应与 FIN/close、错误码 400/502）；`PUT /remote` 热重启、状态 connected/deviceId/lastError/connectedAt、`POST /remote/pair/code` 调用 hub `/v1/pair/code`、`POST /remote/pair/revoke` 调用 `/v1/pair/revoke`；`WORK_HUB_URL`/`WORK_REMOTE_ENABLED`/`WORK_REMOTE_TLS_INSECURE` env 覆盖；配对 HTTP 支持 tlsInsecure，WebSocket TLS 当前使用 webpki 根证书验证（tlsInsecure 未放宽 WS）。
- Dev preview 代理与 inspect 注入：`GET /api/v1/proxy/{*target}`（http/https、host 冒号编码、query 转发、请求头 UA/Cookie/Auth/Accept-Language/Accept 转发、30s 超时/5 跳重定向、响应头过滤、X-Frame-Options 去除与 CSP script-src/frame-ancestors 放宽、HTML 注入 base + inspect 脚本）以及 `projects/{id}/raw/*filepath` HTML 同样注入 base/inspect；`GET /sessions/{id}/browser/live` 已迁移为真实 WebSocket 实时帧流（见 Browser bullet）。
- Work Git 面板增强：`git-credentials` GET/POST(project)/DELETE(host)、secret store 加密保存 `git.cred.*`、`.git-credentials` 派生文件、ls-remote 认证校验；`projects/{id}/git-stream?op=pull|push|fetch` SSE 行输出/凭据注入/脱敏/超时/并发忙保护；HTTP(S) remote 凭据注入与本地 remote 无凭据模式。
- Work AI Review：pre-turn snapshot（`office-edit` path 提取 + 显式 `snapshotPaths`）、SnapshotStore（session/turn/hash/key、1MiB content 限制、hash-only 降级）、`/sessions/{id}/snapshots`、`ai-review/status`、`ai-review/diff`、`turns/{turnID}/ai-review/revert`、`apply-hunks`（按 hunk index 接受/拒绝、全量接受/reject）、hash-only/缺失/二进制定位错误语义；ProductManager 在 Turn 开始前自动快照，未迁移真正 diff 像素/PDF 二进制审查。
- 显式一次性 Go migration：核心产品/Run/TurnLog/StreamEvent/Checkpoint 与基础 FileSettings 映射、版本/SHA-256 标记、完整备份和失败回滚；默认关闭，运行中旧 Turn 安全失败；LLM Config、generic channel_bindings、weixin_accounts/weixin_bindings、automations 与 source `data/mcp.json` 已导入（v2 迁移，并支持 v1 已迁移 product.db 的增量升级与回滚，MCP 配置带备份/回滚）；Automations 与 Knowledge 产品库/知识目录路径对齐，迁移后的 pending approval 启动时会过期并同步投影 permission.decided；Table Store 改为 Go 兼容 `store_rows` schema 并遵循 `WORK_STORE_DB_PATH` 直接共享 Go store.db（旧 Rust `table_rows` 自动迁移）。新增端到端迁移差分 `scripts/migration_differential.py`（51 项检查）：真实 Go REST/Turn 数据→停止 Go→Rust 启动迁移→逐表比对 product.db/agent.db/Settings/Knowledge/MCP/store.db 与 REST 可读性/幂等重启；旧 Usage rollup 由历史事件重算替代。

- Work 内置资源与插件启动同步：`server-rust/resources/{home,plugins}` 嵌入（`build.rs` 生成资源表），`builtin_resources.rs` 按 Go SHA-256 内容哈希 gate 同步 builtin agents/skills（旧 builtin 清理与 `.backups` 备份）和 builtin plugins（`$WORK_HOME/plugins/<name>`、retired 清理、`installed.json` Builtin 记录）；Rust main 对齐 Go 启动顺序：无项目时创建“默认项目”，PluginManager 初始化 skills/experts/knowledge/mcp 组件，Knowledge `scan_plugin_bases` 导入 plugin KB（`doc-<kb>-<file>` 种子 ID、标题提取、过期种子清理、内容缺失时回退 plugin 根读取）；Agent create/update 响应保留 Go 的 `source` 省略及 `knowledgeIds`/`skillIds`/`tools` null/[] 语义，Skills 列表恢复 Go 的正文资源引用归一化、`sourcePath` 与 metadata，MCP `headers`/`discoveredTools` 保留 null 语义，`/config` 支持 `WORK_*` env 覆盖并补齐 runtime table/渠道默认字段，session 省略空字段且初始 turn 校验失败不再阻断创建响应，`/llm/models` 空列表返回 null，`/version` 默认 `dev`；
- Go/Rust 产品 Turn E2E 差分 harness：`server-rust/scripts/turn_differential.py` 启动隔离 mock LLM（OpenAI Chat Completions + `/models`）、Go 冻结二进制与 Rust server（bundled catalog fixture），覆盖单轮文本、同会话追问、write 工具调用与文件变更、并行多工具、ask_user 解析、exec_shell 审批通过与拒绝、运行中取消、取消后 resume、审批等待期间 pending 入队并在下一轮 drain、审批等待期间 pending soft-steer、planMode create_plan、delegate_agent 嵌套子 Agent（含子 Turn ask_user）、memory 读写/append 与 todowrite、table_* 工具、文件工具（read/edit/apply_patch/grep/glob/file_op）、read_skill、Knowledge 工具、自动标题、图片附件、read_image（vision/non-vision）、MCP stdio server 发现与工具调用（成功+isError）、会话自动压缩/增量压缩与 context.compacted 投影、read_skill 的 available_skills 提示词注入块/schema 对比、工具错误语义与 SSE 事件流，并校验 Turn Log zip（manifest/events.jsonl/turn jsonl，含 delegation 子 turn）; 逐项比对 session/turns/events/SSE/usage/project usage/file_changes/usage summary；当前 485 项检查全部通过。过程中对齐了全局 `stream_events.seq`（跨 session 单调递增）、`session.completed` 事件、`llm.usage` payload 全量 model 与零值 cache 字段省略、`ProductTurn.nested`/`ProductFileChange` 空字段省略、usage rollup 字段归属与排序、`permission.ask` unsandboxed/scopeOptions/`appr-` ID、以及 Descriptor/Skill ToolHandler wrapper 的 `approval_requirement` 透传、取消时 `tool.error` 先于 `turn.failed` 的事件顺序、以及 delegation `delegate.started` 先于 child `turn.started`（同步等待父事件投影）且子 Agent 不发 `session.completed`，恢复路径 `turn.started.payload.turnId` 投影为外部产品 turn id；SSE 事件名 `message` 与 since_seq 补发；`user.message.attachments` 投影与无 vision 模型的图片剥离；`tool.completed`/`tool.error` 空 output/error 字段省略；memory/table 工具描述与输出格式（Go map key 排序、updated_at UTC 秒格式、table 默认 replace、row not found）及统一 diff hunk header（始终输出 `,count`，`core/textdiff` 对齐）；usage models/agents 全局行省略 projectId、按全局 seq 归属；AI Review list file-changes 在 turn 过滤无匹配时返回 null；delegation 子 Agent 审批往返、父 Turn 取消时子审批过期（permission.decided + 无 summary 的 delegate.completed）、等待 ask_user/审批时父 Turn 取消与审批过期事件对齐，取消并发尾部事件按 Go 自身非确定性顺序做多重集比较；MCP streamable-http 覆盖 JSON/SSE 结果、Mcp-Session-Id 传递、请求路径与 initialize/tools 参数；read_skill 支持 id/path/project_id 与 Go 错误文本及路径校验语义；read_image 按 model-config vision 开关 gate（vision 模型返回图像 part、non-vision 返回 Go 错误）；MCP 工具审批 reason 对齐为 external；会话压缩触发时机对齐为 turn 结束后（含最后 turn 也产生 context.compacted/推进 checkpoint），不再只在下一 turn 开始时压缩；系统提示词 <available_skills> 注入 <id>/<description>（id 为 skill root 下的相对目录 ID），read_skill 以该 ID 为主参数并支持 path/project_id，Rust prompt 渲染跳过空 ID 与 Go 对齐；
- Go/Rust REST 差分 smoke harness：`server-rust/scripts/rest_differential.py` 使用隔离临时 `WORK_HOME`/DB/plugins 启动 Go（冻结源码构建）与 Rust server，禁用 sandbox/browser/remote，覆盖项目/文件/表格/Agent/Automation/Knowledge、Session CRUD、Skills CRUD+文件/导出+import/reset、Knowledge base/doc CRUD、MCP server CRUD、config/status/version/usage/memories/MCP list 等只读面；当前 **515 项**检查全部通过（含文件上传、Git 本地流程/git-credentials put+delete 校验/git-stream push+fetch 合并输出/Git branch checkout、本地 Git Market catalog 与 skill/connector/plugin install/skip/uninstall/error 流程、AI Review snapshot/status/diff/file-changes/revert/apply-hunks 选中 hunk+越界错误与缺失语义、search/model-configs/channel configure/LLM config CRUD、pending/approval/ask 校验、文件读写/list 缺失错误、memory/table scope 校验、browser live 缺失、环境/微信/LLM discovery 错误，以及 Go ShouldBindJSON 兼容的 malformed JSON 校验（空 body/截断/语法/类型错误、根形状校验、缺失字段零值默认、匿名结构体/Go 类型名、handler 校验顺序、宽松 optional body、pending reorder 空列表、缺失 Content-Type，以及未知路由/错误 method 的 Go 404 fallback、宽松 query 数值解析、Git 缺失项目/git-log 错误与缺失 session 删除/turn cancel/resume 行为与 dev proxy 重定向循环/请求头转发、events poll/stream query 字段拆分、available-skills projectId、JSON charset、项目文件路径/raw 空路径、proxy/raw HTML 注入/安全头放宽、CORS/OPTIONS、Go JSON 字段类型错误全量映射、/config schema 校验/替换语义、重复 query 首值语义、嵌套 JSON/数组/map 错误、AI Review 校验顺序、Gin 尾斜杠重定向与 HEAD 404、Go JSON null→零值、Git exit status、Automation 时间精度、Table 校验与 LLM 更新时间/校验顺序、JSON 数字/重复键/UTF-8/有符号 steps、上传文件名校验、Weixin 缺失错误与 Model Config 回填、/config 分部响应形状、文件 MIME fallback、多编码文本解码、hooks 空路径与 Knowledge 时间精度、附件校验与归一化、Skill import IO 错误文本对齐））。该 harness 不是全量 API/SSE/RunTrace/审批/database 状态差分；
- Work Turn Log 导出：`GET /sessions/{id}/turns/{turnID}/log` 输出 zip（manifest TurnLogNode 树 + events.jsonl + start/entry/end JSONL），缺失日志回退 stream events 标记 missing；项目 Terminal WebSocket 已迁移（`terminal_ws.rs`：portable-pty、默认 shell/zsh `NO_PROMPT_SP`、cols/rows 校验、文本 input/resize 与二进制输入、8KiB PTY 读取输出、退出 close 帧、缺失项目 JSON 404；新增 `scripts/terminal_differential.py` 7 项全部通过）；
- Work Channels REST/配置：`channels/feishu|wecom|qq` status 与 configure（camelCase config 持久化、defaultAgent 主/子 Agent 校验、启用必填校验、defaultAgentId/defaultModelId/projectId/appId/secret/botId/wsUrl/groupDenyTools/requireMention/nativeC2cStream/richProgress 语义、status running=false/secret 掩码）；Weixin 真实运行时已迁移（iLink HTTP 客户端：QR 获取含 qrcodegen PNG data URL 回退、二维码状态轮询/验证码/重定向/过期/已绑定分支、`ilink_bot_id` 账号名归一化、账号 upsert 与 project 绑定、sync_buf 持久化；`getupdates` 长轮询与失败退避、text/voice ASR 消息解析、placeholder+最终 `sendmessage` context_token 复用、notifystart/notifystop；`login/start|wait|logout|accounts/:id|bindings/status` 全部 REST 与 `running` 真实状态；weixin_accounts/weixin_bindings 表 CRUD 且 generic channel_binding 对 weixin 映射到同表；`WORK_WEIXIN_API_BASE` 覆盖便于测试）；WeCom 真实运行时已迁移（`channels_runtime.rs`：AI Bot WebSocket 订阅/ack、30s ping、90s 读超时、1→30s 重连退避、`aibot_msg_callback` 文本/语音解析与 @ 去除、共享 sender 串行发送 `aibot_respond_msg` stream（placeholder + finish）、ChannelRuntime 启停与 status `running` 真实反映、configure/启动自动同步）；Channel 入站核心已迁移 generic text path（`product_channel_bindings` 持久化/Go migration 导入、peer→session 绑定、project `/project` 列表/切换、默认项目/Agent/模型校验、会话标题、运行中 pending 排队、agent.message/turn.ended 事件聚合回复、turn.failed/超时错误）；QQ 真实运行时已迁移（Gateway WebSocket：token 获取/缓存、`/gateway` 发现、Hello/Identify/Resume/Heartbeat/READY、op7 重连与 op9 会话失效、90s 读超时与 1→30s 退避；`C2C_MESSAGE_CREATE`/`GROUP_AT_MESSAGE_CREATE` 归一化与群 @ 去除；群策略 `requireMention`/分组覆盖/`denyTools` policy note；OpenAPI markdown 发送、C2C `stream_messages` placeholder/最终状态更新与群 fallback；`/channels/qq` configure 同步运行时、status `running` 真实；token/api base 支持 `WORK_QQ_TOKEN_URL`/`WORK_QQ_API_BASE` 覆盖便于测试）；Feishu/Lark 真实运行时已迁移（bootstrap `/callback/ws/endpoint` AppID/AppSecret；二进制 protobuf Frame 编解码含 Header/分片 sum/seq 合并；control ping/pong 与 120s 心跳；data event ack `{"code":200,"headers":{},"data":null}`；`im.message.receive_v1` 文本归一化、peer/chat/message meta；tenant token 缓存、OpenAPI 发送 text 消息 placeholder、PATCH 更新最终回复失败回退发送；`/channels/feishu` configure 同步运行时、status `running` 真实；`WORK_FEISHU_API_ORIGIN` 覆盖便于测试）；渠道交互文本菜单已迁移（collect_reply 识别 `permission.ask`/`ask_user.pending`，各渠道 notifier 发送权限 1/2/3 菜单与 ask_user 选项/表单/默认值提示；autoApprove 对非 dangerous_command/unsandboxed/desktop_control/desktop_sandbox 自动放行；群 denyTools 自动拒绝并提示；下一条消息解析 once/session/deny 或选项序号/原文并调用 decide_approval_with_scope/resolve_ask_user 回复确认）；渠道入站媒体已迁移（通用 InboundMedia/保存到 data/channels/{type}/{account}/{date}/、format_media_user_text 路径注入、图片≤10MiB base64 vision attachments、会话/消息/排队附件透传；Feishu `im.message.receive_v1` image/file/audio/media 解析 + `/im/v1/messages/{id}/resources/{key}` 下载；QQ C2C/群 attachments 类型识别 + URL 下载 32MiB 上限；Weixin image/file/voice/video CDN 下载 + AES-128-ECB/PKCS7 解密（hex/base64/base64-hex key）并跳过失败项）；Feishu 交互卡片与卡片回调已迁移（schema 2.0 BuildInteractiveCard/BuildProgressCard/AskFormCard 等价构造、标题模板色、≤3 列按钮、`dw|kind|id|opt` callback token 编解码；richProgress 默认 true 时 placeholder/权限按钮/ask 选项与表单/最终卡片经 interactive POST/PATCH，失败回退文本；`card.action.trigger` 处理授权一键 once/session/deny、ask 选项与 form_value 字段格式化、/project 选择并回发确认文本，ack data 返回 base64 JSON toast；richProgress=false 时进度/最终回复回退文本 placeholder/PATCH，权限/ask 仍发送独立交互卡片）；QQ 键盘与交互已迁移（BuildKeyboard 3 列/5 行按钮、id/label 截断、deny style=0、callback data token；INTERACTION_CREATE 解析 resolved/resoloved 兼容 button_data/button_id 与 c2c/群上下文，PUT `/interactions/{id}` ack，复用 `dw|kind|id|opt` 授权/ask/项目切换解析并回发 markdown；QQ 权限/ask 通知带 keyboard 按钮）。渠道运行中进度已迁移（`collect_reply` 汇总 tool.running/pending/completed/error 与 agent.message，保留最近 6 行工具状态；Feishu richProgress PATCH 进度卡片、WeCom stream 更新、QQ C2C stream_messages 进度更新，等待授权/ask 期间不覆盖菜单，Weixin 按 Go 无语义更新）。剩余：渠道 outbound 二进制媒体/文件上传（Go 仅 QQ file_path 文本提示）与少量 Go 特定卡片刻度细节；新增 Go/Rust WeCom 渠道运行时 E2E 差分（`scripts/wecom_differential.py`，mock LLM + mock WS）：覆盖 configure/status、文本入站回复、exec_shell 审批菜单/回复审批、/project 列表与切换、ask_user 菜单/序号解析、LLM 失败路径，当前 15 项检查全部通过（新增语音 ASR 入站与群聊 chatid 绑定）；包含运行中消息入队 pending 并在原 turn 结束后自动 drain 续跑；过程中对齐了 800ms 进度节流与最终回复工具行拼接、/project 单 token 参数语义、渠道启用后 running 状态同步、LLM HTTP 错误文本格式；新增 Go/Rust Weixin 渠道运行时 E2E 差分（`scripts/weixin_differential.py`）：预置账号 + mock iLink HTTP，覆盖纯文本、write 工具追问、/project 列表/切换、LLM 失败路径、sendmessage 帧与 bindings，并通过本地 HTTPS 代理测试 QR login/start+wait、账号项目更新、logout 与登录状态流转；当前 21 项检查全部通过（新增加密图片/文件 CDN 下载 + AES 解密保存、vision 附件与 voice ASR 文本入站；修复仅附件非图片文件入站在 process_inbound 被误判为空消息的问题）；对齐微信 placeholder 仅在启动 Turn 时发送、binding context_token meta 初始值、失败回复标题前缀
- Work 插件 hooks：`plugins.rs` 读取 builtin 插件 hooks.json（拒绝非 userPromptSubmit/subagentStart 事件、非 command handler、空命令），按 event+matcher（空或 a|b）过滤，主 Turn 与 delegate 子 Turn 执行 command hook（stdin JSON event/agent_id/session_id/project_id/workdir/goal，stdout JSON additionalContext，${PLUGIN_DIR}/${WORKDIR} 替换，默认 10s 超时、4000 rune+… 截断、<plugin-context source="plugin/event"> 包装，失败/非法 JSON 静默跳过）；market 插件与非法 hooks.json 不执行；子 Agent 委派 context 改为重新构建自身 turn-context + 子 knowledge + subagentStart hooks（不继承父 hooks/knowledge）；新增 Go/Rust hooks 差分 `scripts/hooks_differential.py` 23 项。
- Work 专家委派上下文：codegraph/github 内置专家 delegate 前缀对齐 Go（`[codegraph-index: ready|indexing|failed|idle]`，archive zip/tar.gz 提取与异步 `init` 状态机；`[github-access: mcp|gh|git|none]`，GitHub MCP auth 探测与 gh/git degrade 提示），market codegraph connector 安装解析本地 binary、注入 `CODEGRAPH_MCP_TOOLS` 与 `network=deny`；新增 Go/Rust 专家提示差分 `scripts/expert_hints_differential.py` 26 项。
- Work Market：`market/sources`（config.yaml sources 优先级排序）、`market/catalog`（多源聚合缓存/cacheTtlHours/refresh、warnings、Installed 探测、product builtin connector 过滤）、`market/install` / `market/uninstall`；适配器支持 git（local/file/github/gitee/generic raw+zip archive、token、包目录提取）、clawhub（分页目录、下载 zip/github handoff、owner__slug id、metadata compatibility）、techleads（npm registry/jsdelivr/unpkg registry+files 拉取）；安装 skill（ID 覆盖、body ref 归一化、market/clawhub/techleads metadata、附件文件）、connector（connector.json 导入、deps 脚本执行、MCP create/update/refresh、cleanup 脚本）、plugin（复制到 plugins、plugin.json 校验、installed.json、deps 脚本、skills/mcp 注册）；卸载校验市场来源并清理。
- 核心 Turn Log / 恢复 / 压缩 / 裁减对齐：Turn Log trim/filter/legacy tool_call/配对修复、closeIncompleteToolPairs(流事件+delegate 结算)、Resume 跨 Turn retained history + checkpoint todos/fileChanges system prompt、in-turn keepCompleteToolPairs/dedup/prune/两阶段 snipHead、Go 压缩 prompt 串行化/Todo 继承/findKeepStart 块级+mid-turn skip 游标/fileChanges 增量合并、取消 eager DB+sibling 取消+迟到结果保护、`recall_tool_result` 工具与默认 grants、技能 metadata id/description；

- Work REST 扩展差分与对齐：`rest_differential.py` 新增本地 mock target 与本地 Git Market fixture，覆盖 dev proxy JSON/HTML/missing/invalid、`/environment/status`、automation webhook/run missing、remote pair disabled、ClawHub 本地 mock catalog/download/410/clawhub metadata、MCP catalog install/get/delete、MCP OAuth begin/complete/state mismatch/empty token、skills import 成功/失败/reset 与 file delete、weixin bindings/account/logout、LLM `fetch-models`/`refresh-models`/`toggle` 与 `/llm/models` 列表、Market catalog/install/uninstall skill/connector/plugin 与错误、文件读写/list/raw 缺失错误、Git branch checkout/凭据 put+delete、binary 文件读写/raw（冻结 Go 二进制暂未含当前 Go WIP binary-write）、remote configure/status、AI Review apply-hunks 选中 hunk/越界错误、memory/table scope 校验、browser live 缺失 404，总计 **515 项**全部通过；修复 Rust `environment/status` JSON omitempty 形状与 Go 保持一致并补齐 `$HOME/.danmo-work/env` tar fallback、Weixin logout 接受空请求体、Skills import 缺失目录与单文件读取缺失错误文本对齐 Go `open <path>...: no such file or directory`、项目文件缺失错误 500 文本（record not found / stat/open）、browser/terminal 在 WebSocket 升级前完成缺失项目 404 校验、Market skill 安装后 metadata/marketSource 与 uninstall 保留语义（Go 单技能解析会丢失这些字段）。
- Work QQ 渠道运行时差分与对齐：`scripts/qq_differential.py` 使用本地 HTTPS CONNECT 测试代理（`channel_https_proxy.py`，`SSL_CERT_FILE` + macOS dyld 信任测试 shim）重定向冻结 Go 二进制的硬编码 QQ API/Gateway 端点，驱动 mock Gateway/OpenAPI 覆盖 C2C/群消息、审批菜单+REST 决定、群图片附件下载与 denyTools 自动拒绝/policy_note 顺序、`/project` 键盘卡片、ask_user、stale 键盘回调（授权/ask/项目不存在 ack）、会话/事件/出站请求/绑定比对，当前 **19 项**全部通过；对齐 Rust QQ 懒启动 stream、快捷回复不启动 stream、进度/最终 `**执行中…**`/`**已完成**`/`**失败**` 标题、`/project` 键盘卡片、等待交互期间进度抑制、渠道内回复 vs REST 决定的差异，以及无效交互 token 仍回发 ack/项目不存在提示。
- Work Feishu 渠道运行时差分与对齐：`scripts/feishu_differential.py` 通过同一代理驱动 mock OpenAPI + 二进制 protobuf Frame WebSocket，覆盖文本卡片进度/完成 patch、审批卡片+`card.action.trigger` 回调、`/project` 项目选择卡片回调与新项目会话、ask 选项卡片回调、ask `form_fields` 表单卡片+`form_value` 提交回调与格式化答案 LLM 请求、入站图片资源下载与 vision 附件、ack 帧与绑定；当前 **24 项**全部通过；对齐 Rust 权限卡片继承上次进度 body、ask 卡片独立新建/PATCH 语义、ask 卡片正文、card callback 后恢复进度、bootstrap `ClientAssertion:""`、初始 ping 与 ack `headers:null`。另新增 `scripts/feishu_rich_differential.py` 覆盖 `richProgress=false` 文本 placeholder/PATCH 最终回复 + 权限/ask 独立交互卡片与回调，当前 **7 项**全部通过；修复 Rust `richProgress=false` 时权限/ask 误走文本通知而不是独立交互卡片的问题。
- Work 运行时数据库状态差分：`scripts/runtime_db_differential.py` 驱动 Go/Rust 相同多轮场景后比对 14 组规范化 SQLite 表（projects/sessions/turns/approvals/pending/memories/knowledge/automations/stream_events/file_changes/turn_log/compaction_checkpoints/store_rows），修复 Rust `AgentCheckpoint` JSON 未按 Go omitempty 省略空 todos/fileChanges/retain 字段的问题。
- Work 模型生成参数与工具选择对齐：`agent-runtime::RunConfig` 新增 `ModelGenerationParams`（max_output/temperature/top_p/frequency_penalty/presence_penalty/stop），server 从 `llm.models` 配置构建并在 TurnRunner 每次 ChatRequest 注入；agent-provider 对 OpenAI Chat 使用 Go 同构 `max_tokens` 字段，llm-client 对带 tools 的 OpenAI Chat/Responses 默认发送 `tool_choice:"auto"`；Feishu 表单差分校验 max_tokens=16384 与 tool_choice=auto 及格式化答案一致，Turn 差分 35 验证自定义 temperature/top_p/penalty/stop/max_output 全部按 Go 请求体发送。
- Work 自动化运行时差分与对齐：`scripts/automations_differential.py` 驱动 manual 创建/立即 run/更新/get、webhook 触发 run/禁用 webhook 404、schedule 创建/更新的 nextRunAt 本地时区 cron 计算、真实 scheduler 30s tick 到期触发 enabled every-minute 自动化并比对生成的 Session/Turn/Event/自动化状态与列表，当前 **23 项**全部通过；修复 Rust schedule cron 按 UTC 解释导致 nextRunAt 与 Go 本地时区偏差的问题。
- Work 崩溃恢复差分：`scripts/recovery_differential.py` 对审批等待、工具运行中、委派子 Agent 审批等待、LLM 响应等待、带持久化 pending 队列、Turn 后自动压缩 handoff LLM 调用等待、pending drain 已 claim 并进入第二 Turn 等待 LLM 七个会话/边界同时 SIGKILL 后重启，当前 **39 项** REST/事件/usage/DB 状态全部对齐；修复 `agent-store` RecoveryStore 将 `delegate.started.childTurnId`（产品 turn id）误当 agent run id 写事件导致启动恢复 FOREIGN KEY 失败、嵌套子恢复顺序与重复 `turn.failed` 守卫问题，并补充 Rust checkpoint/恢复映射单测。

- Work Remote Connector 真实 tunnel 差分与工具 schema 对齐：新增 `scripts/remote_differential.py` 用 mock hub WebSocket + 本地 HTTP 后端同时驱动 Go/Rust，覆盖注册/心跳/配对/流式 HTTP 转发/错误/重连/禁用 **33 项**全部通过，对齐 Rust 响应头 canonical 化与 Transfer-Encoding 过滤、非法 method 错误文本；server-rust 增加 Go 工具 schema 兼容包装（`canonical_tool_schemas.json` 冻结 31 个产品工具定义），Turn E2E 差分新增逐工具 schema 对比，总计 **532 项**通过。

- Work Browser 工具与 live WebSocket 差分与修复：新增 `scripts/browser_differential.py` 使用真实 Headless Chrome + 本地页面同时驱动 Go/Rust，覆盖 status、工具 schema、navigate/act(snapshot/screenshot/close，含 press Enter 与缺 key 错误、click/type/select WaitVisible 超时语义) 事件、browser live connecting/live/JPEG 帧/4 观察者 429/更新/关闭/LastFrame 重放/缺失页面，当前 **17 项**全部通过（新增真实鼠标/键盘/select 事件页验证）；修复 `register_browser_tools` 重建 BrowserManager 导致 live/WebRender 与工具页面隔离的缺陷，将 Rust live 事件改为 broadcast 队列并完全对齐 Go 的连接顺序、closed/error 错误文本、close reason 与最后帧重放。

- Work Rust BetterOffice 收敛：server-rust 内置资源与 Native 移除 ArtCraft 插件及 Web 版 document/office 插件（document 专家、kb-office-ir、document-writing/playable-slides/sheet-writing），启动时清理旧插件目录/installed.json 记录/退役技能/残留 kb-office-ir，team 提示词改为委派 `office` BetterOffice 专家；Native 离线演示改为 browser 插件与 office 专家，REST/Turn/Migration/Runtime DB 差分对 Go 侧退役条目做显式过滤，保持 515/532/51/14 项通过。

- Work Web 工具运行时差分与修复：新增 `scripts/web_tools_differential.py` 使用本地 HTTP 代理与 mock 站点同时驱动 Go/Rust，覆盖 web_search（DuckDuckGo/SearXNG）、web_fetch（readability/article/body/fallback/JSON/text/SPA/image/redirect/render always）、http_request（方法/头/体/非文本/404/redirect loop/校验错误）共 **32 项**全部通过；修复 agent-runtime `DoomState.track` 过早使用默认 describe 导致连续 10 次同类工具不同参数调用被误判 doom loop 的严重缺陷，并对齐 web 工具 JSON 排序/Go HTML 转义、HTML readability 提取与 fallback title、自定义搜索 baseUrl 的 source host:port 及重定向循环错误文本。

- Work Browser 动作事件保真：browser_act click/type 改为真实 CDP Input 鼠标按下/抬起与逐字符键盘事件，browser 差分新增事件监听页面验证 mousedown/mouseup/click/keydown/input/select change 序列，当前 **17 项**全部通过。
- Work Sandbox 状态与 exec_shell 运行时差分与修复：新增 `scripts/sandbox_differential.py` 用独立 workspace + 本地 HTTP 服务同时驱动 Go/Rust，覆盖 sandbox status 全策略、seatbelt workspace 外写/read-only 写拒绝、网络 deny/allow/allowlist 代理注入与 IP 拒绝、审批后网络放行、host-weak/disabled、autoApprove 危险命令仍审批、组合输出顺序与退出码文本，断言文件未落盘与关键输出，共 **84 项**全部通过（含 podman 容器后端 workspace/自定义 workspaceMount、network deny/allowlist 代理与拒绝路径、cpus/memory/pids/networkMode inspect、/environment/status imageLoaded 与 tar 重探测、项目删除 teardown 容器，容器后端激活时对齐且切回非容器后端后 Rust 仍清理残留容器）；修复 env tar 存在时 /environment/status 未按 Go NotifyTarInstalled 重置 imageLoaded、agent-runtime autoApprove 跳过 unsandboxed/dangerous_command、exec_shell 未消费审批网络/域名授权、OS 沙箱 strong 判定误受 allowlist degraded 影响、stdout/stderr 分离捕获破坏交错顺序及 exit status 错误文本差异。
- Work Computer 桌面控制运行时差分与修复：新增 `scripts/computer_differential.py` 用伪 macOS helper/screencapture/osascript 驱动 Go/Rust，覆盖 status 可用/权限降级、全部 computer 动作与 helper 调用序列、多显示器拼接截图、zoom/错误路径、非 vision 模型拒绝与 maxShotEdge 降采样坐标映射，共 **10 项**全部通过；修复 Rust status/动作重复探测、状态与工具 manager 分离、多显示器截图缺失拼接、osascript 脚本格式、可用性检查过早覆盖参数校验/未知 action/wait 以及参数校验顺序差异。
- Work 渠道媒体与配置边界扩展：Feishu 差分新增入站 file/audio/media 下载落盘与 agent 格式化文本、空 file_key/sticker 忽略（**24 项**）；Weixin 差分新增无 ASR 文本 voice 媒体与 video 媒体 AES 解密落盘（**25 项**）；QQ 差分新增 C2C 文件/音频/视频附件落盘（**19 项**）；REST 差分新增 environment/tar/download 不支持 arch 的 502 错误响应形状校验（**515 项**），修复 env_tar 错误响应缺少 downloadUrl/arch/profile 字段。

- Work LLM 多协议运行时差分与修复：新增 `scripts/protocol_differential.py` 覆盖 OpenAI Chat Completions、OpenAI Responses、Anthropic Messages 的文本、工具、图片附件与 read_image 工具图片结果往返请求/响应/事件/usage/Turn Log，共 **161 项**全部通过；修复 Rust llm-client 省略非流式 `stream:false`、Go 风格排序紧凑工具参数、Responses 消息/工具输出内容形状、assistant tool message 与 reasoning 回放、Anthropic 默认 4096 max_tokens、system 分块与内容字符串形状；并修复 Chat Completions 工具图片结果后置 user 消息缺少 Go 同款 [Image output of tool <name>] 标签；server-rust 通过 SubmitRun.runtime_environment 构建真实 sandbox runtime-environment prompt（agent-runtime 默认 fixture 保持 disabled）。

尚未实现：

- 新增核心场景的 Go fixture RunTrace 全量冻结差分与剩余审批/delegation 边界验收（模型/工具/压缩/审批等待期间崩溃、取消竞态、并行 delegation 非顺序收尾等）；
- 跨平台 Sandbox 代码对齐：Rust 已实现 Linux Landlock（ABI 探测、README/ruleset/tmp/workdir 规则、no_new_privs、restrict_self、self reexec）、bwrap 选择与状态、Windows win-token（受限 token、CreateProcessAsUser、Job Object、helper reexec）、WSL2 与 Windows Coreutils/Git Bash/cmd shell 解析；Linux/Windows 后端探测/状态/选择/降级原因与 Go 一致，新增跨平台选择单测，`sandbox_linux_check`/`sandbox_windows_check` 条件编译检查及宿主 macOS 84 项 sandbox 差分通过；Linux/Windows 真机运行时差分与 OCI desktop 仍待对应平台验证；
- 全量产品 API、渠道运行时与 Go DTO 全量差分（当前已有 515 项隔离 REST smoke differential、532 项产品 Turn E2E differential、32 项 Web 工具运行时 differential、10 项 Computer 工具运行时 differential、84 项 Sandbox 运行时 differential、161 项 LLM 协议运行时 differential、15 项 WeCom、25 项 Weixin、19 项 QQ 与 24 项 Feishu 渠道运行时 E2E differential、7 项 Feishu `richProgress=false` differential、7 项项目终端 WebSocket differential、23 项自动化运行时 differential、51 项数据迁移端到端 differential、14 项运行时数据库逐表状态 differential、39 项 SIGKILL 启动恢复 differential、23 项插件 hooks differential、26 项专家委派提示 differential；已覆盖 SSE、核心工具副作用、模型生成参数/tool_choice、图片/附件媒体下载与 vision、自动标题、read_skill/read_image、MCP stdio 与 streamable-http、会话压缩 checkpoint、Turn 内压力压缩（dedup/prune/snip 与动态模型 context limit）、并行与多层 delegation、动态委派深度、Market 安装卸载、项目终端 PTY、Automation manual/webhook、WeCom/Weixin/QQ/Feishu 入站/表单/工具/项目切换/失败路径、迁移后与运行时数据库逐表比对、审批/工具/委派/LLM/pending/压缩崩溃重启恢复；更多渠道交互表单与崩溃边界待扩展）；
- Secret API/短期 credential 的完整管理（当前 work.db 只读解析）；
- 渠道/外部配置与更多崩溃边界的数据库状态全量差分。

在这些完成前，不删除 Go 数据库写入路径。