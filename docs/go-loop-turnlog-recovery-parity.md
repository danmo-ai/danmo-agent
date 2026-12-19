# Go Agent Loop / Turn Log / Recovery 100% 差分门槛

> 当前状态：**Go 实现仍是唯一生产真相。Rust Agent Loop 尚未接管。**
>
> 本文是切换前的强制验收清单，不是对现有 Rust 状态机已完成度的声明。

## 1. “100%复刻”的可验证定义

同一组输入必须同时冻结：

- 配置、系统提示、完整历史、模型 ID、effort、工具 schemas；
- 每次模型响应的 content/reasoning/tool calls/usage/error；
- 每次工具结果、错误、耗时、审批结果和取消时机；
- checkpoint、Turn Log 和已有 StreamEvent。

Go 与 Rust 执行后必须逐项一致：

1. 发给模型的消息、工具和参数完全一致；
2. `step.started/ended`、thinking、message、usage、tool lifecycle、report、turn/session 事件的类型、顺序和 payload 一致；
3. Turn Log 的消息类型、顺序、tool_call 配对和终态一致；
4. 数据表中的 Turn/Session/Approval 状态一致；
5. 取消、崩溃和 Resume 后生成的下一批模型输入、事件和日志一致；
6. JSONL `start/entry/end` 的结构和终态一致。

时间戳、UUID、进程 ID 可以使用映射比较；除此之外不能用“语义差不多”替代逐字段差分。**任何非预期 diff 都阻止切流。**

## 2. Agent Loop 必须保留的逻辑

来源：`danmo-work/core/runtime/turn_runner.go`。

- 每个 step 的取消检查、`step.started` 和 `step.ended` 配对；
- max-steps 最后一步追加固定 prompt 且 `tool_choice=none`；
- LLM 失败预算、错误事件、synthetic retry user message、2s/4s/6s backoff；
- 取消不是 transient failure，不写 synthetic retry；
- Usage 驱动 max prompt tokens 和下一轮压缩基线；
- 无工具调用时才发布最终 message；有工具调用时仅发布非空 content；
- reasoning 始终进入 thinking 事件；
- `tool.args_repaired` 只进入 StreamEvent，不写入 Turn Log；
- assistant(tool_calls) 必须先于任何 tool result；
- 工具门禁串行，`ask_user` 串行执行，其余工具串行 start 后并行 Execute；
- 工具完成、错误、消息和 Turn Log 必须按原 call 顺序提交，不能按 goroutine 完成顺序提交；
- unknown tool、soft denial、permission rejection、approval persist/wait failure 的终态；
- panic 降级为工具错误，不让进程崩溃；
- 取消时关闭所有尚未完成的 tool calls，并使用 `context.Background()` 发布必要终态；
- doom-loop 的连续签名、A-B-A-B 检测和后续调用取消；
- soft steer 只能在并行工具结束后或模型准备停止时注入；
- 压缩采用 actual prompt + 后续估算增量，执行 dedup/prune/snip 且保护近期步骤和 ask_user；
- 最终 report、turn ended、session completed/failed 的 status 必须同源。

## 3. Turn Log 必须保留的逻辑

来源：`core/store/turnlog/turn_log.go` 与 `core/runtime/session_runner.go`。

- Turn 创建、重开 append、EndTurn 和 JSONL start/end；
- assistant/tool 配对裁剪，孤儿 tool result 不得进入恢复历史；
- 文件变更 best-effort 记录不能反向失败 Turn；
- 嵌套 tool-run 不混入父 Session 历史；
- Resume 的 goal 优先级：Turn Log goal → Turn row goal → Session content；
- goal 去重只检查当前 Turn JSONL，不能扫描整个 Session 后误删新 Turn 的相同文本；
- compaction checkpoint 决定 retained history，Resume 不另做一次截断；
- Resume 重建 system prompt 时包含 checkpoint summary、active todos 和 file changes；
- Resume 使用 background context，不受 HTTP/恢复扫描 context 取消影响；
- 同一 Session 同时只能有一个活动 Turn，reservation 必须成对释放。

## 4. CancelTurn 必须保留的逻辑

来源：`Engine.CancelTurn`、`afterTurn`。

- 先取消本进程 context，再 eager 更新 DB，不能等待 goroutine；
- 同 Session 其他 running Turns 也取消并释放 reservation；
- Turn cancelled 后 UI 立即可见，Session 按原规则进入 completed；
- 迟到的 goroutine 不得把 cancelled 改写成 completed/failed；
- 工具结果和必要错误事件必须补齐，不能留下永久 running tool；
- finishSessionTurn 仍需 demote 未消费 steering 并驱动 pending queue。

## 5. RecoverRunning 必须保留的逻辑

来源：`Engine.RecoverRunning`。

执行顺序不可交换：

1. 列出 running turns 并按 ID 处理冲突，不能让同 Session 多个父 Turn 并发恢复；
2. pending approvals 标为 expired，并发布 decided 让 UI 隐藏旧按钮；
3. nested tool-run 关闭后失败，不自动 resume；
4. 先 `closeIncompleteToolPairs`，再读取 `LoadForRecovery`；
5. 没有任何持久化 entry 的 Turn 失败，不仅凭 goal 恢复；
6. 有 entry 的 Turn 走完整 `ResumeTurn`；
7. 未被 resume 的 active Session 根据 running/failed/empty 规则修正状态。

恢复测试必须证明：关闭后的 tool error 同时存在于模型历史和 UI，不能出现只补一边的情况。

## 6. 强制差分场景

每个场景同时比较模型输入、StreamEvent、Turn Log、DB 状态和恢复结果：

- 纯文本一步完成；
- reasoning + 文本完成；
- 多工具并行，强制完成顺序与调用顺序相反；
- ask_user 与副作用工具同批；
- unknown、denial、approval reject、persist failure、tool panic；
- 参数修复和截断 JSON；
- LLM 连续失败、取消发生在 backoff；
- 工具执行中取消、审批等待中取消、并行工具部分完成时取消；
- doom 连续与交替循环；
- max-steps 最终回答；
- soft steer 正常、迟到和转向后继续；
- 压缩高低水位、近期保护、ask_user/read_skill 特例；
- 崩溃发生在 assistant(tool_calls) 后、部分 tool result 后、最终 report 前；
- nested delegate 崩溃、pending approval 过期、同 Session 多 running 冲突；
- Resume 后重复 goal、checkpoint 保留游标和再次崩溃。

可复用 Go 当前测试作为 oracle：

- `core/runtime/turn_runner_test.go`
- `core/runtime/session_runner_test.go`
- `core/runtime/soft_steer_test.go`
- `core/runtime/salvage_turn_test.go`
- `core/runtime/compaction_test.go`

## 7. 当前迁移状态与切流纪律

模型调用由 Work 在内嵌组合根中注入：

```text
danmo-work WorkRunProviderFactory
  → llm-client
  → Provider
```

这条链路不修改 Go Loop、Turn Log、恢复、Native 或事件持久化。外层 Agent/Go TurnRunner 继续负责 retry，LLM client retry 保持 disabled。

**在上述场景全部差分归零前，不得删除 Go Loop，不得把 Rust Loop 设为默认，不得宣称 100%复刻完成。**

## 8. 已落地的差分工具

- Go：`core/runtime/trace_recorder.go` 提供 `TraceLLMProvider`、`TraceEventStream` 和 `CaptureRunTrace`，冻结原始请求、响应、错误、事件 seq/type/payload，不改变原执行路径。
- Rust：`agent-core` 提供 `RunTrace`、`TraceDifference` 和 `diff`，逐字段比较 exchanges、events、turn_log、turn/session/approval 状态。
- UUID、时间戳等允许映射的字段必须先规范化为同一确定性表示，再调用 diff；不允许通过忽略 payload 或事件顺序来消除差异。

这些工具只服务迁移验收。当前 `agent-runtime` 已在 16 个场景达到零差异：

- parallel tools、工具执行中 cancel；
- approval 通过、approval 拒绝；
- compaction、连续 doom、交替 doom、doom 批次后续调用取消；
- max-steps、soft-steer、LLM transient failure/retry；
- unknown tool、ask_user 串行顺序、tool panic；
- RecoverRunning、ResumeTurn。

Resume 差分包含从 Go 源码生成的 system prompt 和由 Go Schema() 导出的内置工具列表。新增场景同时暴露并修复了工具 schema 注册顺序、soft-steer 角色处理、doom 后续 call 取消和 panic/error 输出截断差异。

这仍不代表全场景 100%复刻。delegation、审批持久化/等待失败、迟到和最后一步 soft-steer、审批/backoff 取消、更多崩溃边界、真实 SQLite/Host 适配和 REST API 差分尚未归零，Go Loop 不得切流。

## 9. Turn Log / 恢复 / 压缩 / 裁减核心逻辑对齐进展（本轮）

已按 Go 源码逐条对齐并由行为测试覆盖：

- Turn Log 重建：白名单裁剪、尾部未完成 assistant(tool_calls) 丢弃、partial tool pair 过滤、孤儿 tool_result 丢弃、legacy `tool_call` 兼容、assistant(tool_calls) → 结果按调用顺序重排（`turnlog.rs` / `history.rs`）；
- 恢复：`closeIncompleteToolPairs` 从原始日志 + StreamEvent（tool pending/running/completed/error、ask_user.pending、delegate.started/completed）生成待关闭集合，补 tool_result + tool.error（幂等），nested turn 失败并发布 turn.failed，delegate 子 Turn 关闭与 delegate.completed 结算；pending approval 按 stream/单 running turn 解析后发布 permission.decided；恢复前后状态机与 Go 顺序一致；
- Resume：当前 Turn 去重只看当前 Turn JSONL；当前 Turn 缺失 user 时补写仅 content（不重放 v1 附件）；从 SQLite 跨 Turn 加载 retained history 并应用 checkpoint retain turn/skip 游标，逐 Turn 做 tool pair 修复；system prompt 包含 checkpoint summary、active todos、file changes；失败/取消补齐 turn/session 状态与事件；
- 会话压缩：compact prompt 串行化精确复刻 `[User]:`、`[Assistant → tool_call: ...]`、`[Tool result: ...]`（UTF-8 边界 + `...(truncated)`）；`extractLatestTodos` 继承上一 checkpoint todos；`buildBlocks/findKeepStart` 以完整 assistant+tool result 块为原子单位、保留 user goal，并支持 mid-turn retainSkipMessages 游标；`maybeCompact` 以实际 maxPromptTokens / token 估算 + turn/sub interval 触发，保留 `model` 覆盖与 `toolTruncate`；file changes 按 Go `mergeFileChanges` 增量合并（last op wins、create→delete 删除、tools/turnIds 去重、turnIds 截断 5、最多 100 条、首触顺序）；
- Turn 内裁减/压缩：`keepCompleteToolPairs`、`dedupToolResults`（`ToolInputKey` Go 风格 %v 序列化，跳过 `__*`，保留 ask_user）、`pruneToolResults`（read_skill 占位、ask_user 固定、head+marker+tail 与 UTF-8 边界）、两阶段 `snipHead`（保护 system/goal/最近工具批次/ask_user pair，先删 pre-goal 历史再删 post-goal tool pairs）、token/byte 估算与 Go 一致；
- 输出截断：`limitToolOutput` 使用 Go 精确标记 `\n...[truncated, N total chars]`；tool error UI 200 字节截断和 panic/error 输出与 Go 一致；
- 取消：`EmbeddedAgent::cancel` eager 写 cancelled 状态并发布 turn.failed，同 session running runs（含嵌套）一起取消并释放，迟到完成不再覆盖 cancelled 结果；
- `recall_tool_result`：新增 Work 本地工具，按 turn_id/当前 turn + session 非嵌套 turn 从 agent Turn Log 读取完整 tool_result，输出头部/ingest-truncated 标记与 Go 一致；注册到默认 tool grants；
- 技能元数据：`SkillDescriptor.id` + Go `<available_skills><id>/<description>` 格式、按 id 排序，避免暴露 path/placeholder；
- 默认 Work 组合的 in-turn compaction 启用（enabled=true、toolTruncate=8192），session compaction 默认 toolTruncate=8192，与 Go config 默认一致；
- 运行时配置热更新：Work ConfigManager 读取默认值/自定义 config.yaml 构建 EmbeddedAgent RunConfig（autoApprove、doomLoop/maxSteps/maxLLMFailures、tools.maxOutputChars、compaction enabled/ratio/lowWater/toolTruncate/keepRecent）和 ProductManager SessionCompactionConfig（model、triggerRatio、cutTokens、turnInterval/subInterval、toolTruncate）；`/config` PUT 与 `model-configs` PUT/refresh 会同步更新 live agent 与 product manager，无需重启；
- 模型级预算：`RunConfig.model_limits` / `SessionCompactionConfig.model_limits` 来自 config.yaml `llm.models`，按完整 model id / provider 后 model 名大小写不敏感匹配 context_window/max_output，未知模型回退 128k/8k；
- 文件变更记录改为 Go 风格运行时回调：新增 `ToolResultObserver`，ProductManager 注册 `ProductToolResultObserver` 直接写 `product_file_changes`，`tool.completed` 事件不再附带 meta，与 Go 事件 payload 对齐（project_event 的 legacy meta 路径仅保留给迁移/旧事件重放）；
- Resume goal 优先级实现 `Turn Log goal → Turn row goal → Session content`：SQLite RecoveryStore 从当前 Turn 首个 user entry 判定 Turn Log goal，空则回退 turn.goal，再回退 session.content；
- Turn Log 导出：Work `GET /sessions/{id}/turns/{turnID}/log` 生成与 Go 兼容的 zip（`manifest.json` TurnLogNode 树、`events.jsonl`、每个 Turn 的 legacy JSONL `start/entry/end`），无 log 行时回退 stream events 并标记 `missing`；delegate 子 Turn 通过 `delegate.started` 关联。

仍需继续收口（不得宣称全场景 100%）：

- Work Computer：已抽象 `ComputerBackend` trait，Go parity 后端包括 macOS helper/screencapture/osascript 与 Linux X11 host `xdotool/wmctrl/xdpyinfo/import/scrot/ffmpeg`、Linux sandbox desktop 容器 ExecDesktop（DISPLAY=:1）、shared X11 命令映射；Manager 含坐标/zoom 映射、unchanged 去重、image nearest 缩图 JPEG q82、强制 desktop_control 审批；Windows PowerShell/Win32 后端已按 Go parity 迁移；read_image/browser_screenshot/computer screenshot vision gate 已接入；Wayland 原生未迁移；
- Work Browser：headless Chrome/Chrome CDP attach、sticky tab 会话、browser_* 五工具、snapshot refs/act/screenshot、network 审批与 `web_fetch` render 分支已接入；browser live WebSocket screencast（状态/JPEG 帧/LastFrame/≤4 观察者）已迁移，vision gate 与 15 分钟 idle lazy 回收已接入；
- Work Remote Connector：tunnel/v1 WebSocket 协议、设备身份、注册/心跳/重连、pair code/revoke、入站 HTTP 流代理到本地 API 已实现并有 mock WS 集成测试；WebSocket tlsInsecure 未放宽；
- Work Web/Utility 工具：`web_fetch`/`http_request`/`web_search`/`sleep`/`read_image` 已注册并进入 tool_grants；SSRF/egress/allowlist 代理/重试/搜索多 provider/图片多模态已接入；网络审批（network/network_domain、once/session scope、permission.ask reason/domain/scopeOptions、sandbox session network + session/turn domain grant）已接入；HTML readability 库未移植（使用内置提取）、浏览器 render 不可用、read_image vision gate 待接入；
- Work Channels：feishu/wecom/qq 配置/状态 REST 与 config.yaml 持久化、校验已迁移（运行状态 running=false）；weixin bridge 未配置返回 503；WeCom AI Bot WebSocket、QQ Bot Gateway WebSocket（identify/resume/heartbeat/重连、C2C/群文本入站、markdown 与 C2C stream 回复、群策略）Feishu/Lark 长连接（bootstrap WS、protobuf Frame 编解码/分片/事件 ack、tenant token、text placeholder/PATCH 回复）与 Weixin iLink（QR 登录/轮询、账号/绑定表、getupdates 长轮询、sendmessage、notify 生命周期）及通用文本入站/会话绑定/排队/项目切换/交互文本菜单（permission 1/2/3 与 ask_user 选项，autoApprove 安全 reason 与 denyTools 拒绝）/入站媒体下载（Feishu resource、QQ URL、Weixin CDN+AES 解密、图片 vision attachments）已迁移；出站二进制媒体/文件上传仍待迁移；Feishu 交互卡片/回调/richProgress、QQ 键盘回调与 C2C stream 进度、WeCom stream 进度、渠道工具/消息进度汇总已迁移。
- Work Market：sources/catalog/install/uninstall 与 git/clawhub/techleads 适配器、skill/connector/plugin 安装卸载、deps 脚本、cache/warnings/installed 语义已迁移；
- Work 开发预览：`/api/v1/proxy/{*target}` 与项目 raw HTML 已接入 Go 同款 base/inspect 注入、响应头/CSP 放宽与请求头/query 转发；`/sessions/{id}/browser/live` 已接入 browser screencast WebSocket 实时帧。
- Work 沙箱与 MCP 网络策略：`/sandbox/status` 与 exec_shell 已接入 seatbelt/bwrap/host-weak 选择与策略执行、env 过滤；`network=allowlist` 已实现 loopback HTTP/CONNECT allowlist 代理（配置热同步、exec_shell/MCP 代理环境注入、空域名 fail-closed）；MCP stdio 按 deny 策略剥离代理环境（Linux 可用 bwrap 时 unshare-net），allowlist 注入代理；SandboxRuntime 提供 session/turn 临时域名授权并已接入审批/web/browser 工具调用链；podman/docker/apple-container 容器后端（镜像 tar 加载/tag、per-project 容器、exec、env/凭据 bind、资源限制、降级与 teardown；apple-container 含 system start、host.container.internal DNS、proxy 重写与 CLI 参数差异）已迁移；
- 新增恢复/压缩/裁减边界尚未全部生成 Go fixture 做 RunTrace 零差异冻结，当前主要是行为测试 + 原有 16 个全量差分夹具；
- 审批持久化/等待失败、审批 backoff 取消、delegation 完整场景、真实 SQLite/Host 适配和 REST API 全量差分仍待归零，Go Loop 保持生产真相。
## 10. 有意偏离 Go 的 Loop 加固（agent loop 复核）

以下行为是对 Go Loop 的**有意改进**，原有 16 个 RunTrace 差分夹具仍为零差异；偏离只在默认关闭的开关打开时、Go 没有对应能力时，或在崩溃/异常路径上出现：

- **Turn Log 写失败即中止**：`TurnLog::append*` 返回 `Result`，写失败时 run 以 `RunError::Persistence` 结束，不再静默继续。assistant(tool_calls) 若没落盘，工具不会执行。Go 只记录日志后继续执行。
- **`tool.settled` 内部记录**：每个工具一完成就写一条不进模型、不进时间线的 journal 记录（flags=0）。恢复时，已 settled 的调用会补写真实输出（`tool.completed` / `tool.error`），只有真正丢失的调用才写 `expired (process restarted)`。Go 会把整批调用全部关为 expired。
- **取消空闲 run**：对 accepted 或排队中的 run，`cancel()` 在同一事务里写入 cancelled 终态结果和 `turn.failed`，`wait_result` 不会再悬挂。
- **run 任务 panic 监督**：spawn 出的 loop 如果 panic 或被 abort，supervisor 会补写 `turn.failed` 并 finish 为 failed，同时释放 session 和 executing 槽位。
- **租约与重试上限**：`runs` 表新增 `owner_id/lease_until/attempt`（migration v5）。本进程正在执行的 run 由 supervisor 每 `run_lease_ttl/3` 续约；`recover_running` 会跳过本进程活动的 run，以及其他进程持有未过期租约的 run。每次接管 `attempt+1`，达到 `max_run_attempts` 后直接 failed（`abandoned after N attempts`），不再无限恢复。
- **孤立审批与提问**：SQLite RecoveryStore 根据 journal 判断哪些 `permission.ask` 没有对应的 `permission.decided`，恢复时补写 `permission.decided{approved:false}`（payload 与 Go 相同）。为被关闭的 ask_user 调用额外补发 `ask_user.expired`（Go 没有这个事件）。新增 `EmbeddedAgent::waiting_for` 查询 run 当前卡在审批还是提问上。
- **超时**（`RunConfig` 新字段，默认全部为 `None`，即与 Go 一致）：
  - `llm_call_timeout`：provider 调用超时按可重试的 LLM 失败处理。
  - `tool_timeout` 与 `ToolHandler::timeout()`：超时作为工具错误返回，错误文本为 `tool timed out after …`；Interaction 类工具不受全局默认超时约束。
  - `approval_timeout`：等待超时按拒绝处理，并发布 `permission.decided{approved:false, reason:"timeout"}`。
- **LLM 错误分类**：新增 `RunError::LlmFatal` / `RunError::ContextOverflow`，以及按消息文本分类的 `RunError::from_llm_message`。
  - fatal 错误立即失败，不重试。
  - 上下文超限时先强制压缩再重试，且不追加 retry 提示；压缩后体积不再变小则失败。
  - 普通 `Llm(String)` 的行为与 Go 一致。
- **恢复排序与终态来源**：
  - running turn 先按 nested，再按 `created_at` 由新到旧排序（之前是按随机 UUID 排序），保证每个 session 恢复的是最新的父 turn。
  - journal 中已提交的 `tool_result` 也算工具终态。
- **Loop 细节**：
  - 开启压缩时，第 1 步也会做压力检查，避免恢复时带着超长历史直接请求。
  - doom 检测的 key 改为 `tool + describe + hash(tool_input_key(arguments))`，同一文件写入不同内容不再被误判为死循环。
  - 跨 turn 加载历史时，过滤掉其他 turn 的 MAX_STEPS 提示和 LLM retry 提示（按内容识别，Turn Log 格式不变）。
  - resume 时扣除之前已开始的步数（至少保留 1 步）。
- **可观测性**：
  - 每个 turn 有一个 `tracing` span（session_id/turn_id/model），并记录结束状态、步数和 `duration_ms`。
  - 工具调用和 LLM 调用记录 `duration_ms`。
  - 耗时只进 tracing，不进入 parity 事件。
  - store 的 `eprintln!` 改为 `tracing::error!`。
- **SQLite**：
  - `busy_timeout=5000`。
  - Mutex 中毒后自动恢复，一次 panic 不会让整个 store 永久不可用。
  - `mark_running` 只能从 accepted 状态转入，避免覆盖已落地的取消。

崩溃点覆盖（`crates/agent/src/lib.rs` 的 `crash_*` 和 `recovery_*` 测试）：assistant(tool_calls) 后崩溃、批次中途崩溃（已提交 + 已 settled + 丢失三种调用混合）、审批等待和 ask_user 等待中崩溃、finish 前崩溃、持有活租约的 run、反复崩溃达到上限。

后续可选（未做）：SQLite 单写线程/批量提交；`notifications` 目前是全局 watch，订阅者会被所有 run 唤醒，可改为按 run 分发。
