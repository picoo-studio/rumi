# 02 · Agent 运行时（模型网关、rig 循环、归档与记忆）

本册覆盖 `src/agent/` 运行时的 Rig 回合入口、模型网关、rig 循环与钩子、归档、记忆压缩、追问注入、MCP 装载、规则笔记与任务线程。
本组覆盖 rumi agent 运行时的四个核心文件。`llm.rs` 是回合统一入口：Hub 派下来的每一轮（chat/foreground/task/workspace/continue 等 kind）都从这里选择传输——配置了 `llm.json` 网关就走 `run_gateway_turn`（Rig 工具循环，或关闭工具时的 Rig 单发），没有网关配置时直接返回明确错误（不再回落子进程），统一产出 `Ev` 事件流回给 Hub。`model_gateway.rs` 只负责网关配置（`ChatConfig`，含上下文窗口/压缩/日志限额）和私网代理提示；所有模型传输、协议编解码和错误分类已收口到独立 crate `crates/rumi-runtime`（Rig）。`rig_loop.rs` 是 rig 多轮工具循环：装配 preamble、工具面（两级 MCP 加载）、历史与压缩，驱动 `AgentBuilder` 流式执行，处理上下文溢出重试、未知工具纠正与建卡转交（handoff）收口。`rig_hook.rs` 实现 `AgentHook` 拦截点（completion 前/派发/结果/推理 delta），把 rig 内部事件翻译成 `Ev` 与轮次日志，并在 handoff 批次完成时停止循环。

### `src/agent/llm.rs`
- 职责：Rig 模型网关是唯一本地执行后端。`llm.rs` 只保留回合入口、网关回合调用、房间 @ 路由、会话模型单发和少量公共文本/进程辅助；旧的 headless 子进程、JSON-RPC 帧传输、引擎池、权限桥与 `external_tool.requested` 工具桥已整体删除。
- 关键入口：
  - `run` / `run_side` / `run_voice` → `gateway_entry`：读取 `llm.json`，构造一次 `run_gateway_turn`；`run_side` 关闭工具。没有网关配置时直接返回明确错误，不再回落子进程。`resume` 保留入口但明确拒绝旧 headless 会话。
  - `run_gateway_turn`：仍按会话/后台 lane 选模型路由；所有 agent 回合固定走 `rig_loop::run`（Rig AgentRunner；旧 `enable_rig_loop: false` 仅解析兼容，不再有直连分支）；`record_gateway_outcome` 写 result/error/timing。
  - `SessionCompletion`：单发模型调用，固定走 `rig_loop::OneShotGateway`（Rig-native）；`extract_typed<T>` 走 Rig 原生 typed prompt，目标类型派生 `schemars::JsonSchema`。
  - `resolve_room_mention`：房间 @ 的结构化决定，经 `SessionCompletion::extract_typed::<RoomMentionDecision>` 交给 `rumi-runtime`。
  - `extract_cron_conclusion`：定时运行终稿的自然话经 `SessionCompletion::extract_typed::<CronConclusion>` 抽取为结构化结论，由 Hub 收口（`progress::settle_conclusion`），模型不再追加末尾 JSON。
  - `Ev` / `Opts` 保留为上游共享事件与回合参数；`Ev` 中仅旧子进程使用的变体不再生产但仍兼容现有模式匹配。保留 `STARTUP_FAILED`、`EXECUTION_TOOLS_REQUIRED`、`prompt_for`、`one_line`、`secretish`、`safe_tool_name` 等仍被其他模块引用的辅助。
- 上下游：use `model_gateway`、`rig_loop::OneShotGateway`、`rig_rmcp::MentionTools`、`archive::Rec`、`prompts::system`；供 Hub 任务与客户端执行统一调用。`tools` 不再有 headless schema/bridge，只保留 Rig `DynamicTool` 注册与权限过滤。

### `src/agent/model_gateway.rs`
- 职责：只保留网关配置与产品诊断。定义 `ChatConfig`（llm.json + rumi.config.json runtime 节覆盖）和上下文/压缩限额默认值。模型传输、provider 构造、请求/响应编解码、超时与错误分类全部由 `crates/rumi-runtime/src/model.rs` 交给 Rig 的 provider 客户端；主 crate 不再直接构造 `OpenAIConfig`。
- 关键类型/函数/常量：
  - `ChatConfig`：url/model/model_routing/key_file/enable_thinking/_legacy_enable_rig_loop/context_window_tokens/reserve_tokens/keep_recent_tokens/compact_at_tokens/keep_head_tokens/history_trim_at_tokens/tool_result_head_chars/rule_notes_*/timeout_ms/shell_timeout_secs(+max)；`deny_unknown_fields`。旧日志限额字段（turn_log_*_max_bytes、card_goal_max_chars）已随日志自动回收移除。
  - `ModelRouting`：仅 `session`/`background` 两 lane；`validate` 拒空白/控制字符。
  - 限额常量：`DEFAULT_GATEWAY_TIMEOUT_MS = 120_000`、上下文窗口/压缩预算默认值仍在 `ChatConfig::default` 同源维护。
  - `gateway_timeout`：timeout_ms 必须在 `100..=120_000`，非法配置返回错误文案。
  - `config_from(data)`：读 `data/llm.json`，不存在返回 None（调用方据此返回未配置网关的明确错误）；`runtime_with_legacy` 用 rumi.config.json runtime 节覆盖旧字段。
- 上下游：被 `llm.rs`（config_from/gateway_timeout）、`rig_loop.rs`（ChatConfig/OneShotGateway）、`rig_memory`（MemorySettings::from_config 与摘要调用）、`prompts::system`（rule_notes_opts）使用。本模块不再发任何 HTTP 请求。

### `src/agent/session_route.rs`
- 入口与时机：会话线首轮（非 `card_wake`、非任务/后台 lane）在组装模型、MCP、system prompt 和工具 schema 之前运行；先只读 `open_cards` 与最近若干会话（最多 `RECENT_TURNS` / `OPEN_CARDS`）摘要。
- 结构化决策：`classify` 用 `OneShotGateway::complete_limited`（15 秒、1024 tokens、temperature 0）输出唯一 JSON，白名单解析成 `Decision { route, intent, auth, scope, capability, continue_task, driver, confidence, needs_clarification, reason }`，再由 `validate_route` 按硬约束校验；`route=reply|inline|handoff|clarify`，`intent` 含 `check_status` 等八类。超时、失败、解析不出、低置信度（`<60`）或约束冲突使解析失败。
- 硬约束与出口：`repository_change + authorized_change` 强制 `handoff` 且 `capability=external_coding_agent`，新卡 `driver` 缺省 `dsh`、用户点名 `copilot` 用 `copilot`；续办 `continue` 必须是真实在办卡号，并忽略分类器给的 driver（沿用原卡 `agent_driver`）；`discussion_only` 不得判 handoff/inline；判 clarify 清空 driver。`handoff` 当轮经 `session_handoff_create` 建卡或 `session_handoff_continue` 续办、不进对话循环，回执由 `rig_loop::session_handoff_receipt` 短推理生成；`clarify` 或 `classify` 返回 `None` 时先回一句澄清，不进普通工具循环；reply/inline 进对话循环并在开场末尾由 `route_note` 补去向。
- 状态快答：`intent=check_status` 且 `can_use_status_snapshot` 成立（只读授权、只读范围、无需澄清、`confidence≥75`）时，`status_snapshot_reply` 直接读 `task::list_open` 中在办卡的 `conclusion`/`updated_ms`/`deferred.next_check_at_ms` 生成回复并标明快照时间，不构造完整模型循环、不续办整卡、不冒充实时探测；无在办结论时落回原路由。
- 关键类型/函数：`Route`、`Intent`、`Authorization`、`WorkScope`、`NeededCapability`、`Decision`、`OpenCard`、`Handoff::{Created,Continued}`、`can_use_status_snapshot`、`open_cards`、`route_messages`、`parse_route`、`validate_route`、`classify`、`handoff`、`route_note`、`status_snapshot_reply`。`Handoff::reply()` 的固定句只作回落；`rig_loop::session_handoff_receipt` 用一次短推理（8 秒）按用户这句话与新建/续办去向生成自然回执，失败或带内部说法时回退到含用户请求摘要或在办卡主题的说明句。
- 上下游：被 `rig_loop::run` 首轮与中途权限拒绝出口使用；`tools::task::{session_handoff_create,session_handoff_continue}` 负责实际建卡/续办；依赖 `rig_memory::HistoryTurn`、`rig_loop::OneShotGateway`；决策由 `TurnMetrics::record_route` / `record_route_fallback` 写进每轮 `--- timing` 的 `route`。

### `src/agent/rig_loop.rs`
- 职责：Rig 执行循环的唯一入口。对模型层提供 Rig-native 短补全／类型化输出适配（`OneShotGateway`）与主执行 `run`：组装模型客户端、权限与 MCP 工具面、历史/checkpoint 上下文，流式驱动 agent 并处理压缩重试、未知工具纠正、交互线预算、任务线轮次上限、cancel 与会话级 handoff/yield 收口。
- 关键类型/函数/常量（按功能块）：
  - 通用异步复查：`TaskRecord.deferred`（`ledger::task::DeferredFollowUp`）记录 work_id/check_tool/check_args/done_when/result_hint/next_check_at_ms/interval_ms/deadline_ms/max_checks/attempts/on_blocked；`rumi_task action=defer` 登记/清除，Hub `activate_deferred` 到期续跑同一张卡。提示词 `task_tool_guide` 与 `SESSION_EXIT` 引导对外异步工作登记复查；任务仍只有 todo/doing/done 三态。
  - 预算常量：`RIG_MAX_TURNS = 128`（任务线硬上限，到线不判失败也不冒充完成，走收尾路径交阶段结果）；`TASK_TURN_LIMIT_SHORT_REPLY_SECS = 20`（到线收尾短推理时限）；`TASK_TURN_LIMIT_SHORT_SYSTEM`（要阶段结果三件事的收口提示）；`RIG_INVALID_TOOL_RETRY_BUDGET = 256`（Rig 原生 invalid-call 重试的安全上限，同一反馈由 hook 去重）；`RIG_MAX_CONSECUTIVE_MALFORMED_TURNS = 4`（连续第 5 次非 JSON 对象参数由 Rig 终止，正常工具步骤清零）；`SESSION_MAX_TURNS = 20`；`SESSION_MAX_SECS = 300`；`SESSION_BUDGET_SHORT_REPLY_SECS = 20`（收口短推理自己的时限）；`SESSION_BUDGET_BANNED`（短推理回话命中内部说法即算不可用）；`SESSION_BUDGET_FALLBACK`（短推理不可用时的自然兜底文案）——交互线 job 互斥，会话线硬预算不变；`session_turn_budget`（由 `Lane::for_turn` 判交互线，`chat` 与 `foreground` 同样生效）；任务线 `task_turn_cap`+`task_turns_used`（累计轮次跨外层重跑共用总上限）；`DEFER_MCP_TOOLS_MIN = 8`（任务／cron lane 的 MCP 工具数达 8 才转两级加载：常驻 rumi 核心工具，MCP 只列名字，小规模安装不付首调往返；会话 lane 不折叠）。
  - 请求辅助：`chat_additional_params`（`chat_template_kwargs.enable_thinking`）；`failure_message`（上下文压缩失败/超窗时追加具体原因）；`context_failure_hint`（压缩失败 → 超窗 → 模型溢出错误三档原因提示，均未命中不猜）。
  - 一次性补全：`OneShotGateway` 是 Rumi 配置到 `rumi_runtime::model::ModelEndpoint` 的薄适配器：`load` 只读密钥/base_url/model；`complete_limited` 可限长（显式 max_tokens）、`complete_summary` 不限输出长度、`extract_typed<T>` 调 `rumi_runtime::model::complete_typed`（typed prompt，max_tokens=4096），统一 temperature 0.0 + `chat_template_kwargs.enable_thinking`。真实调用由 `rumi_runtime::model::complete_text` 完成：Rig 拼请求/发 HTTP/解析回复，返回 `ModelCallError`（HTTP status、Rig kind code、retryable）；适配器把 HTTP≥400 报状态码、其余映射成 Rumi 用户可读错误并做 `final_text` 清洗。
  - 主循环 `run`：发 Status/Execution(Running) → `llm_key` + `base_url_from_chat_url` 组装 `ModelEndpoint`，交 `rumi_runtime::model::agent_model` 构造可克隆的 Rig agent model → `Lane::for_turn` 定权限线、加载会话 MCP（`allow_tools=false` 不装）并吐 MCP 警告 → 历史来源三分支：任务线 `task_thread::load_turns`、房间 `hist.json` 的 `load_turns`、否则空；历史、system_prompt、核心工具面、检查点在同一轮并行阻塞任务中准备，Rig MCP 发现另以 JoinSet 并行（热目录直接复用缓存）→ 会话线首轮路由（在模型、MCP、system prompt 与工具 schema 准备前，先只读最近对话和卡摘要；`session_route::classify`：reply/inline/handoff/clarify；handoff 当轮建卡或续办到在办卡并回执，不进对话循环；`opts.card_wake` 跳过）→ `RigInbox::for_job` + `TurnInboxGuard` 接执行途中追问 → `ToolFace` 组装工具面，首次 schema 编码在阻塞线程完成。外层 loop 每轮：`prepare` 取已缓存工具预算 → SESSION_PROGRESS（仅 hub chat）+ deferred 工具名单块 → 交互线建 `HandoffBatch` → AgentBuilder 挂 `InboxHook`、`ObservabilityHook`、`ContextBudgetHook`、`UnknownToolHook`，任务线另挂 `TurnBudgetHook`（每轮把当前第几轮／还剩几轮写进 preamble，最后一轮要求交阶段结果，并把实际用到的轮次累计到共享计数）；runner 设置 `tool_concurrency=4 + ordered_by_footprint(true)`（Rig 只读 footprint 并行、冲突调用顺序执行）及 `max_invalid_tool_call_retries` 预算；`observability.spawn_heartbeat()` 的守卫挂在本次 run 作用域 → `plan_context`（使用预读 checkpoint）→ 需要则 `compact_with_gateway` 压缩（STOPPED 直接返回；失败记下 `compact_error` 供失败回执给出原因）→ 追加 inbox 追问与重试反馈 → 交互线（`chat`｜`foreground`）限 `SESSION_MAX_TURNS=20`＋`SESSION_MAX_SECS=300`，超限（含 `MaxTurns`）只结束本轮并走 `Ev::Replace`：`session_budget_reply` 调 `session_budget_short_reply` 发一次非流式短推理（用户问题＋本轮进展＋后续）生成回给用户的那句；超时、失败或带内部说法回落 `session_budget_message` 的如实说明。首轮判 reply 的问答与只读无写入进展的轮次超限只结束本轮；判 inline 或路由漏网但本轮已有成功写入/修改类工具进展时，超限可自动按当前来源会话建卡转后台（`session_budget_takeover`），回执说明已接手续做；任务线总上限 `RIG_MAX_TURNS=128`（`task_turns_used` 跨外层重跑累计），到线（`MaxTurns` 或外层重跑时已用完）不判失败：`task_turn_limit_reply` 走 `Ev::Replace` 交阶段结果，短推理 `task_turn_limit_short_reply` 不可用则回落 `task_turn_limit_message`（带本轮进展与卡上已了结／未了结事项，写明已到轮次上限与还差什么、下一步）；`run_channel` 流式驱动（事件 feed 丢弃防背压），select cancel → `STOPPED`。成功：`final_text` 非空则 `Ev::Replace` 返回；失败：`local_session_stop` 识别 Handoff（回执也走 `session_budget_short_reply`，不可用回落 `handoff_short_fallback`：带上用户这件事的摘要与本轮进展，没有原话时直说没查到、卡在哪）或 Yield（「已转任务」回执）；首次上下文溢出置 overflowed 重试；可原地恢复的未知工具调用由 Rig 的 `on_invalid_tool_call` 在本次 run 内处理：已激活 MCP 裸名直接 `Repair` 到规范名，其余缺失／拒绝／不可用返回 `Retry` 并以合成 tool result 投递反馈，同一反馈重复即 `Fail`；会话轮里 `tool_exists_in_system` 为真但本线权限不给的工具由 hook 直接 `Fail` 交回外层，按 `session_origin` 当轮建卡交接；只有需要重建工具面的 MCP 按需激活仍回到外层 `ToolFace::activate_unknown`，其余 `UnknownToolCall` 直接返回原错误，不再由外层循环投递通用反馈。
  - 会话收口：`SessionStop`（Handoff/Yield）；`local_session_stop`（只认 `PromptError::Cancelled` 且 reason 恰为 `HANDOFF_STOP` 或 `YIELD_STOP_PREFIX`+合法卡号，嵌入文本不算）。
  - 工具面：`compose_tools_blob`（按真实下发 schema 序列化含 MCP——旧实现少算约 100KB≈27K token 导致压缩阈值永远达不到）；`ToolFace`（core/mcp/active/prepared）；`PreparedToolFace`（active_mcp/deferred_block/budget）；`ToolBudget`（tokens）；`ToolFace::new`（Session 线或 MCP<8 全量激活）；`prepare`（缓存编码结果，deferred 名单排序进提示块）；`snapshot`（给 in-run hook 的只读工具名／激活集）；`activate_unknown`（委托 `unknown_tool::classify_unknown_tool`，只处理 `Activate`：按服务器前缀一次激活同组并返回 `tool_activated_feedback`，其余恢复类型返回 None）；`mcp_server_prefix`（MCP 工具名→服务器归组前缀）。
  - 未知工具钩子 `src/agent/unknown_tool.rs`：`classify_unknown_tool` 产出 `UnknownToolRecovery::{Activate,Repair,Feedback}`；`UnknownToolHook` 实现 Rig `AgentHook::on_invalid_tool_call`——激活类返回 None 交回外层，`Repair` 直接改规范名，`Feedback` 首次返回 `InvalidToolCallAction::retry`（Rig 以合成 tool result 追加纠错）；`delivered` 用 `Arc<Mutex<HashSet>>` 与 `rig_loop` 共享，同一反馈第二次返回 `fail()`。
  - URL：`base_url_from_chat_url`（必须指向 `/chat/completions`，拒内嵌用户名密码，去 query/fragment）；`trim_trailing_slash`。
  - 测试：one_shot 文本借用与拼接、工具预算编码投影、两级加载与纠正策略、本地 SSE 假网关干跑（请求数/重试数/工具完成数预算表）、流式推理实时状态、handoff 批次（多卡合批、失败/复用/等待交付/读结果不吞、超大输出不分页、create 期间追问不丢）、session_stop 拒嵌入标记、任务线小上限到线收尾/轮次提示/默认 128 与会话预算不变、开场 duty/规则块顺序与 scope 收窄。
- 上下游：依赖 `rig_agent`/`rig_core`（外部 crate）、`rumi-runtime`（一次性模型调用）、`super::inbox`/`rig_inbox`（追问）、`rig_memory`（plan_context/compact/checkpoint/溢出判定）、`rig_hook`（ObservabilityHook/HandoffBatch/HANDOFF_STOP）、`rig_rmcp`（MCP 装载）、`model_gateway::ChatConfig`、`tools::advertised_rig_for_session`、`task_thread`、`prompts::system/runtime`、`security::perm`、`presentation::final_text`、`followup::YIELD_STOP_PREFIX`、`rumi_core::protocol::{ExecutionState, STOPPED}`。被 `src/agent/llm.rs` 使用（调 run 与 OneShotGateway）。旧 `rig_hook` 调 `complete_short` 生成思考短语已随短推理补全移除。

### `src/agent/rig_hook.rs`
- 每轮真实遥测：`TurnMetrics` 汇总本次网关回合内所有模型调用的 `model_calls / usage_reported_calls / input_tokens / output_tokens / cached_input_tokens / reasoning_tokens`，以及 `tool_calls / failed_tool_calls / history_turns / history_chars`。`ObservabilityHook::with_metrics` 从 Rig completion usage 与工具 outcome 累加；`rig_loop::run_observed` 接收共享实例，`llm.rs::record_gateway_outcome` 并入同一 `--- timing`。模型未上报 usage 时只在 `usage_reported_calls=0` 时不写 token 字段，不伪造 0；工具/历史/调用数始终有值。
- 路由遥测：`TurnMetrics::record_route` 把结构化决策的 route/intent/authorization/scope/capability/continue/driver/confidence/needs_clarification/reason 写入 `--- timing` 的 `route`；`record_route_fallback` 记 fallback 与原因。
- 职责：Rig 循环与 Rumi 房间事件之间的薄 UI 适配层（`AgentHook` 实现）：把手动派发/结果转成 `Ev` 活动事件、维护 handoff 批次、为交互会话做流式思考节流，并为长时间未返回的工具调用补事实型进度心跳；同时包含上下文预算钩子与任务线轮次提示钩子。详细的轮次遥测/用量/失败签名日志已删除，不再维护第二套可观测性存储（运行时由 Rig 提供，持久归档仍由 `archive.rs` 负责）。
- 关键类型/函数/常量：
  - `HANDOFF_STOP = "rumi-session-handoff"`；`TOOL_TARGET_MAX_CHARS = 80`；`TURN_PROGRESS_MAX_CHARS = 60`；`TOOL_PROGRESS_FIRST_SECS = 15`、`TOOL_PROGRESS_REPEAT_SECS = 60`；`HandoffBatch`（ids/requested/needs_reply/require_reply）；`TurnProgress`（记录本轮最近进展供短回执复用）；`TurnBudgetHook`（任务线每轮把 `task_turn_note(turn, limit)` 拼进本轮 preamble 做轮次提示，并 `fetch_max` 累计已用轮次）；`Pending { started, kind: Completion|Tool }` 仅保留耗时/轮次；`ToolHeartbeatGuard`（Drop 时 abort 后台心跳任务，不跨回合泄漏）。
  - `ObservabilityHook` 字段：tx/handoff/session_progress/progress/pending/inflight_tools/reasoning_emit/completed_tools/last_tool_progress（共享状态用 Arc，心跳任务与钩子看到同一组在飞工具）。
    - 长工具心跳：`spawn_heartbeat` 每 5 秒看一次在飞工具；`tool_progress_text_at` 对超过 15 秒未返回的工具生成事实进度（`仍在{工具显示名}，已等 N 秒`，另报同批在跑项数与本轮已完成项数），首条之后最多每 60 秒一条，避免刷屏；只读工具名/开始时间/计数，不读工具参数和输出，也不新增模型调用；发出的 `Ev::Milestone` 复用现有 Note/状态链路，进 TUI 活动行和任务进展记录，不占聊天正文。
    - `on_completion_call`：handoff 已请求且无需回复 → ids 排序去重后 `Stop(HANDOFF_STOP)`，否则重置批次。
    - `on_dispatch`：Completion 记 pending、发完成状态文案与 Running；ToolCall 记 pending/inflight（无在飞工具时重置心跳节流）、发「正在{工具显示名}」与 ToolWait。
    - `on_outcome`：工具结果判失败、惰性渲染输出，task 工具 create/promote 提取 `created_id` 并更新 handoff 批次；工具结束累计 completed_tools，发 `Ev::ToolEvent` 与状态，按剩余 inflight 工具恢复执行状态。Completion 成功且 hub chat turn>1 时提取 `session_progress` 发 `Ev::SessionProgress` 并记录本轮进展。
    - `on_reasoning_delta`：仅交互会话，末行裁 60 字，400ms 节流发「正在思考中」。
  - `ContextBudgetHook`：在 `on_completion_call` 按 `compact_at_tokens.min(history_trim_at_tokens)` 触发，保留最近尾部预算，把旧工具结果压成「开头字符 + 原长度」，不重写可见历史、不改工具调用/结果配对。
  - 展示文案（pub(crate)，llm.rs 复用）：`tool_event_result`、`completion_status_text`、`tool_action_name`、`tool_display_name`、`tool_completion_status`、`tool_event_target`；内部辅助 `progress_line`、`reasoning_excerpt`、`session_progress`、`trim_history`/`shrunken_message`/`estimate_tokens`、`tool_output_text`、`tool_arg_action`、`join_action_target`、`one_line_tool_name`、`normalized_tool_name`、`clip_chars`。
  - 测试：ContextBudget 只压旧工具输出/超大最新输出、头部字符数可配、压缩线跟随 `compact_at_tokens` 且不超上限、小历史不动；session_progress 仅短公开文本；reasoning_excerpt 末行裁剪；工具回执借用纯文本/保留结构化渲染；长工具心跳的阈值/节流/并发与完成计数/不泄露参数，以及后台心跳任务实际发出 `Ev::Milestone`。
- 上下游：依赖 `rig_agent::agent` hooks、`rig_core`（AssistantContent/Message/Text/ToolOutput/EffectKind）、`llm::Ev`、`tools::task`（is_task_tool/created_id/handoff_request）、`presentation::split_reasoning`、`security::log_redaction`、`rumi_core::protocol`。被 `rig_loop.rs`（挂 hook）、`rig_inbox.rs`（HandoffBatch）、`llm.rs`（动作/目标文案）使用。

### `src/agent/rig_inbox.rs`
- 职责：把 followup 收件箱接到 rig 的模型调用边界：每次 completion 前取走追问、以 user 消息插进本轮历史；收到让位信号则让本轮 Stop 收口。注入是「每请求补丁」，历史本体不被改写。
- 关键类型/函数/常量：`RigInbox{job_id, injected: Mutex<Vec<(usize, Arc<Message>)>>}`：`remember`记锚点位置；`patched_history`每次请求按锚点排序重插（`anchor+shift`，且向前回退跳过带 tool_calls 的 assistant 消息，避免拆散工具调用/回执对）；`take_messages`取走已注入消息供落账。`InboxHook`实现 `AgentHook::on_completion_call`：`at_model_boundary`先 `followup::take_yield`→发 `Ev::Milestone`（让位提示）并 `Stop(YIELD_STOP_PREFIX+card)`；否则 `followup::drain`→`handoff.require_reply`（有交接批次时强制回复）→注入并发 `Ev::ToolEvent{action: "followup_injected", target: id}` 与 `Ev::Milestone`（`clip_head(text, 60)`）→返回 `Patch(RequestPatch::new.history(...))`。`has_tool_calls`判定 assistant 消息含工具调用。无字面常量（60 为内联截断值）。
- 上下游：use `rig_agent::agent::{AgentHook, CompletionCallAction, ...}`、`rig_core::completion::Message`、`super::{followup, llm::Ev, rig_hook::HandoffBatch}`。由 `rig_loop.rs` 构造并挂进 rig agent。测试验证重插不动工具历史、让位先于注入且排队追问不丢。

### `src/agent/rig_memory.rs`
- 职责：rig 循环的房间历史同步与滚动压缩。只改「发给模型的上下文」，可见历史文件（`hist.json`）从不重写。压缩采用方案 B：首部原文＋中间段摘要＋近期原文尾部；检查点按 history_key 单独落盘。
- 关键类型/函数/常量：
  - `CHECKPOINT_VERSION: u32 = 2`；`IMAGE_TOKENS: u64 = 1_200`（一张图按 4800 字符、4 字符 1 token 折算）。
  - `MemorySettings`：context_window/reserve/keep_recent/keep_head/compact_at/history_trim_at/tool_result_head_chars 预算（后三项也从 `ChatConfig` 读，0 落默认）；`from_config`0 值落默认——默认值在 model_gateway.rs：`DEFAULT_CONTEXT_WINDOW_TOKENS = 128_000`、`DEFAULT_RESERVE_TOKENS = 16_384`、`DEFAULT_KEEP_RECENT_TOKENS = 20_000`、`DEFAULT_KEEP_HEAD_TOKENS = 4_000`、`DEFAULT_COMPACT_AT_TOKENS = 1_000_000`（远高于任何窗口＝软触发线默认关闭）。`should_compact`：软线到了就压，否则按窗口余量判。
  - 记忆结构：`HistoryTurn{id, ts, from, text}`为回放最小单元；`Checkpoint{version, history_key, head_id(v2 新增，serde default 兼容 v1), covered_id, covered_ts, summary, updated_at_ms}`；`PreparedContext`带 history/pending/tokens_before/after/checkpoint_hit/compacted 等统计；`PendingCompact`持首部原文、可压区 Conversation 与 covered 边界。
  - 键与落盘：`history_key`房间＝`"room"`，私信＝`dm-<a>-<b>`（双方名排序后 `sanitize_key`：仅字母数字 `_` `-`，48 字符截断，空则 `"x"`）；`checkpoint_dir`＝`{data}/memory/checkpoints`，文件 `<sanitize_key(key)>.json`；`load_checkpoint`/`save_checkpoint`空摘要不覆盖。
  - 回放：`load_turns`只读 `hist.json` 选定 scope（room 或按人对匹配的 dm）；`bg-`/`task-` 键直接返回空（后台与任务线不读聊天）；`turns_from_hist`收 `Msg`（滤 session-update tag）与 Done/Error 的 `Prog`；任务结果在聊天线只留一行摘要（`task_result_line`，全文在任务线）。`is_assistant`按 `same_agent` 结构比身份，兼容 `*/<device>/<agent>` 回灌行。
  - 压缩：`plan_context`先试原文、再试「首部＋旧摘要＋其后原文」的检查点回放（`checkpoint_prefix`），仍超线才准备摘要；`head_len`首部至少留第一轮，按 keep_head 预算逐轮累加；`compact_with_gateway`经 `OneShotGateway::complete_summary` 用 `SUMMARIZATION_SYSTEM_PROMPT` 生成摘要（可取消，取消回 `STOPPED`），`apply_compact`合并分段摘要（`merge_split_turn`）、应用 `apply_summary`、写 v2 检查点；v1 检查点弃旧摘要从原文重压即完成迁移。
  - token 估算：`text_tokens`/`text_tokens_and_chars`宽字符（CJK/全角/한글，`is_wide` 的 Unicode 区段）1 字 1 token，其余 4 字符 1 token——修正 rig_memory 默认 UTF-16/4 对中文约 4 倍的低估；`message_tokens`覆盖 system/user/assistant、工具调用参数与图片。
  - `is_context_overflow`：按 413/payload too large/context length/context window/maximum context/too many tokens/input length/context_length 关键词判溢出重试。
- 上下游：use `rig_memory` crate（apply_summary/prepare_compaction/serialize_conversation 等）、`rig_core`、`super::archive::Rec`、`super::model_gateway::{ChatConfig, DEFAULT_*}`、`super::rig_loop::OneShotGateway`（摘要请求走 Rig-native 运行时）。调用方：`rig_loop.rs`（plan/compact）、`client/execution.rs`、`hub/clear.rs`（清检查点）、`hub/jobs.rs`、`task_thread.rs`（HistoryTurn）。测试覆盖 v1 迁移、方案 B 首尾原文、scope 解码、检查点读写。

### `src/agent/rig_rmcp.rs`
- 无模型任务探测：`probe_task_tool(data, tool, args)` 按 Task lane 权限用同一 `rig_rmcp::load` 目录与 DynamicTool 调用路径只执行一个已授权工具，返回稳定结构化文本；不可用/超时/错误显式报错。`task_probe_configured` 只认 data/mcp.json 里启用服务器前缀对应的 `mcp_<server>_` 工具，未配置的环境不改旧调度。供 `hub/scheduler.rs::activate_deferred` 的 `DeferredProbe` 使用。
- 职责：MCP 服务器装载与工具准入。会话 lane 读 `{data}/mcp.json`，任务 lane 用派发自带的配置串；派发串缺失或为空时读执行设备自己的 `{data}/mcp.json`。按权限策略与白名单过滤工具，stdio/Streamable HTTP 双传输连接，目录级缓存连接与工具清单；另提供 @提及执行器的只读工具调用（MentionTools）。
- 关键类型/函数/常量：
  - `DEFAULT_CONNECT_TIMEOUT = Duration::from_millis(5000)`；`DEFAULT_LIST_TOOLS_TIMEOUT = 5000ms`；mcp.json 读取上限 `LIMIT: usize = 1024 * 1024`（超 1MiB 报错）；提及读取调用超时 `MENTION_TOOL_CALL_TIMEOUT = Duration::from_secs(40)`（经 `McpTool::with_timeout` 交给 Rig）。
  - 配置：`session_config`经 `crate::client::device::mcp_config_path(data)`＝`data.join("mcp.json")`（device.rs）读取，按原始字节缓存 `McpConfigSnapshot`（惰性解码一次）；缺文件清缓存返回 None，**不回落客户端配置**（测试 明示）。`local_server_names`列出设备本地启用 server 名供入会上报；`McpConfigSnapshot` 只做解析缓存。`McpConfig`键 `mcpServers`（alias `servers`）；`ServerConfig`：command/args/env（stdio）、url/headers（HTTP）、`connectTimeoutMs`/`listToolsTimeoutMs`（0 报错）、`tools`（alias `allowedTools`/`allow`，白名单支持 `*` 通配）、`enabled`/`disabled`。
  - 装载：`load(data, config, policy, lane)`：Session lane 要求 `policy.explicitly_allows_mcp_server`（显式授权）并读 `data/mcp.json`；Task lane 优先用派发串，缺失或为空时读 `data/mcp.json`，权限用 `may_allow_mcp_server`＋逐工具 `policy.allow("mcp")` 或 `mcp/<server>/<tool>`。`catalog`按 `(server, ServerConfig)` 缓存 `Arc<OnceCell<Result<Catalog>>>`，并发冷加载共用一次发现；连接已关闭则重建槽位，失败逐出缓存下轮重试。`fetch_catalog`握手＋list_tools。`Loaded::admit`：白名单 `glob_match`（`*` 任意位置）过滤，未命中的白名单条目逐条告警；两条 lane 都用 `sanitize_name`改名＝`mcp_<server>_<tool>`（小写、非字母数字折叠为 `_`、总长 ≤64），冲突 `unique_name`加 `_1.._999` 后缀（base 截 56）——会话里写的工具名在任务／cron lane 同样成立，不再同一能力两个名字。
  - 传输：`connect_stdio`直接用 `tokio::process::Command::new(command)` 启动（由系统 PATH 解析），stderr 重定向到 `{data}/log/mcp/mcp-<server>.log` 追加写（`mcp_stderr_stdio`，用 `data_dir_or_default`；打不开降级 null 并记服务错误日志，不污染 TUI）；`connect_streamable_http`校验并注入自定义 Header；`handshake`客户端标识 `"rumi-rig"`＋`CARGO_PKG_VERSION`，超时按 connect 时限。
  - 提及工具：`MentionTools`序列化只出 description/input_schema/name/output_schema；`call`校验工具在已授权清单，然后用与 agent 循环相同的 `DynamicTool::try_from(McpTool)` 适配器：`with_timeout(40s)`、`DynamicTool::run_with(&mut ToolContext, args)` 负责对象参数校验、超时/取消与 MCP 错误归一化，原始 `CallToolResult` 经 `ToolContext::result::<McpCallToolResult>()` 取回供宿主展示；回执经 `security::log_redaction` 脱敏——结构化 JSON 仅在脱敏未改动时复用原值（`structured_read_body`）。`load_mention_tools`、`session_server_names`。
- 上下游：use `rig_rmcp`（McpConnection/McpTool/rmcp transports）、`rig_core::tool::DynamicTool`、`crate::security::perm::{Lane, Policy}`、`crate::security::log_redaction`。调用方：`agent/llm.rs`、`rig_loop.rs`（装载工具）、`hub/dispatch/mention.rs`（提及调用）、`hub/mod.rs`、`hub/presence.rs`（会话服务器清单）。测试用进程内 duplex MCP 服务验证缓存共用、失败重试、白名单/权限过滤与命名。

### `src/agent/rule_notes.rs`
- 职责：开场提示从磁盘现读规则/口径笔记。注入哪些前缀、全文还是目录由 `{data}/rumi.config.json` 的 `rules.inject` 决定；节缺失或非法时整表回退内建缺省：`Rule-` 全文注入、`A-` 只把 front matter summary 放进常驻口径目录；`R-`/`P-`/`Archive-` 默认不注入。
- 关键类型/函数/常量：`HEADER`/`HINT`、`RULE_INDEX_HEADER`/`RULE_INDEX_HINT` 取自 `prompts::system`；`SUMMARY_MAX_CHARS = 80`，无手写 summary 时退回正文首句 `FALLBACK_SUMMARY_MAX_CHARS = 55`。`Inject{Full, Summary}`；`Mode{Full, Summary, Outline}` 对应 `rule_notes_preamble_mode`；`RenderOpts{mode, lead_max_chars, scope}`。`preamble_block_with`/`preamble_block_within`/`inject_table` 读取注入表并校验前缀与 mode，非法整表回退缺省。`collect_rules` 按注入表与前缀收集篇目，滤作废状态（archived/archive/obsolete/void/voided/retired/deprecated/cancelled/canceled/作废/已作废/已归档/归档）。`scope_allows`/`note_scope`：frontmatter `scope:`（逗号多值、去空白）覆盖从文件名 `<前缀>-<域>-<主题>` 的域段推导；显式 `global` 对所有执行器生效；无法判断归属的篇不自动注入。`sorted` 按 `priority:` 大→小、同值按名；`split_frontmatter` 兼容 BOM/CRLF、键小写、值去引号。Outline 只收序号式章节，Summary/Outline 经 `fit_blocks` 整篇装入或整篇省略并点名被省略者。
- 命名与体积限制不在本文件：前缀形状与归档判定在 `note_name.rs`；字节上限在 `agent/tools/note.rs`（`MAX_CONTENT_BYTES = 32KB` 硬拒、`WARN_CONTENT_BYTES = 5KB` 软告警）。`note_name::is_rule` 只为 `R-` 旧规则的排序/词典展示保留，不代表当前默认注入前缀。
- 上下游：use `crate::note_name`、`crate::prompts::system`。调用方：`prompts/system.rs`（compose_prompt 注入）、`model_gateway.rs`（`ChatConfig::rule_notes_opts`）、`agent/tools/note.rs`（复用 split_frontmatter/priority_of 排序）、`presentation/glossary.rs`（frontmatter 解析）。测试覆盖多值 scope、global、注入表配置与回退、Full/Summary 渲染。

### `src/agent/shell_timeout.rs`
- 职责：shell 工具的单命令超时设置。头注释明确：这是工具参数不是执行刹车——没有它挂住的命令连取消都送不进去；执行端总耗时刹车已移除。
- 关键类型/函数/常量：`DEFAULT_SHELL_TIMEOUT_SECS: u64 = 60`；`DEFAULT_SHELL_TIMEOUT_MAX_SECS: u64 = 600`。`ShellTimeoutSettings{default_secs, max_secs}`，Default 取上述常量；`from_config(ChatConfig)`读 `shell_timeout_secs`/`shell_timeout_max_secs` 后 `clamp`：任一为 0 落默认；max < default 则两者一起回默认。
- 上下游：use `crate::agent::model_gateway::ChatConfig`。调用方：`agent/tools/mod.rs`（shell 工具执行时限）、`client/tui`（展示/设置）。

### `src/agent/task_thread.rs`
- 自动复查有界线程：`load_turns` 对 `record.deferred.is_some()` 的卡只保留最近 4 条来源会话、原始任务卡（上限 6000 字）与最近 8 轮（每条上限 1600 字、尾窗总量上限 12000 字），中间省略以一条 `deferred#omitted` 说明；完整历史仍在账本/日志，需要时按卡查询。`rig_loop` 对这类卡不加载旧 checkpoint（`ckpt_dir=None`），避免旧压缩摘要把裁掉的上下文带回每轮。
- 职责：任务线——每个任务自己的一条上下文，只由任务卡、该任务的执行过程、结果和追问组成；不读房间聊天、不读其他任务。执行与追问都从这里取历史。另提供后台 lane 的 job 级会话键（上下文由派发文本自带，近乎空白起步）。
- 关键类型/函数/常量：`KEY_PREFIX = "task-"`；`RESULT_CLIP: usize = 6_000`（单条执行结果进任务线的上限）；`TOOL_BATCH: usize = 12`（连续工具记录合并一条最多保留 12 条，超出记「前 N 条省略」）；`BACKGROUND_PREFIX = "bg-"`（空 job 用 `bg-anonymous`）。`key(task_id)`/`background_key(job_id)`/`task_of_key`；压缩检查点按这些键单独存，不与聊天共用。
  - `load_turns(data, task_id, asker, current_job)`：读 `ledger::task::load`（卡快照）＋`read_log_text`（任务日志），逐行 `ReplayEvent::parse`（先按 `deny_unknown_fields` 严格解析借用字段，失败回退 Value 宽松解析兼容旧日志多余字段/类型），坏行记 `log_err` 跳过。
  - `build`：首条固定 `prompt::card(record)`；`terminal_event`＝`phase:done|blocked|error|paused`；只对「终态且未被 `continue_result` 覆盖、且非本轮 job、且属于本卡（record.jobs ∪ 卡 id 兼容旧卡）」的 job 批量取 `ledger::job_results`；回放 `tool_event`（攒批）、`progress`/`continue_result`（RUMI 发言）、`continue_input`/`confirmation:answer`（提问人 user 发言，本轮输入不重复）、`followup_input`（其后被 `followup_requeued` 的不回放）；终态回执截 6000，非 done 加 `prompt::incomplete` 包装；卡上 result 未出现在最后一条 RUMI 发言里则补 `prompt::conclusion`。`Thread`：turn id＝`<task_id>#<序号>`，ts 单调不减，`flush_tools` 把工具批合成一条 RUMI 消息。
- 上下游：use `rig_memory::HistoryTurn`、`prompts::task_history`、`rumi_core::protocol::RUMI`、`crate::ledger`。调用方：`client/execution.rs`（按任务/后台选 history_key）、`rig_loop.rs` （task_of_key→load_turns）。测试覆盖旧字段兼容、工具批边界、同文追问不丢、冷/缓存回放一致、只查本卡未覆盖终态 job。

### 落盘路径与格式清单（均在 `{data}` 下，追加写为主）
| 路径 | 格式 | 写入/读取 |
|---|---|---|
| `log/chat` | TSV：`ts\tscope\tfrom\t转义text`，一行一条；转义 `\\ \t \n \r` | `keep`/`append_chat`（archive.rs）；`read_room_chat_tail` 只读 room 尾窗 |
| `log/jobs` | TSV 7–11 列：`ts id from runner phase task result [parent] [kind scope] [submission_id]`；执行历史非活跃索引；inflight 同 id 同行去重 | `append_job_submission` / `read_job_lines` / `parse_job_line` （兼容旧数字迭代列） |
| `log/t/<ts:020>-<id>` | 轮次全文：头行 `<stamp> <id> <asker> <80字符摘要>`＋`--- <节名>` 分节＋`--- events` 事件行；`*_delta` 不归档；prompt 事件只存 sha256/bytes/head/tail；同 id 复用首文件；兼容旧 `log/t/<id>` | `open_turn` / `Rec` |
| `log/index`（＋`index.lock`） | 空格分隔：`ts id asker 80字符摘要`，每轮只追加一次；增量扫描缓存 | `append_index` / `scan_index_for_cache` |
| `log/out/<id>-<n>.txt` | 超 256KiB 的单条输出全文；日志留头尾各 2048 字节＋路径提示 | `spill` / `Rec::spill_text` |
| `log/t-archive/<原名>.gz` | 历史轮转归档目录（gzip）；现行内置轮转已移除，日志不自动回收，由 `scripts/log-retention.sh` 按需保养 | 无（脚本处理） |
| `memory/checkpoints/<key>.json` | 压缩检查点 JSON（v2：version/history_key/head_id/covered_id/covered_ts/summary/updated_at_ms）；键 room／dm-a-b／task-<id>／bg-<job> | rig_memory.rs |
| `mcp.json` | Hub 会话 MCP 配置（`mcpServers`/`servers`），≤1MiB，按字节缓存快照 | rig_rmcp.rs；路径定义 client/device.rs |
| `log/mcp/mcp-<server>.log` | stdio MCP 子进程 stderr 追加写；打不开降级 null | rig_rmcp.rs |
| `hist.json` | 可见聊天历史，**只读不重写**（压缩只改发给模型的上下文） | rig_memory.rs |

### 关键数值实测
- `SPILL_BYTES = 256 * 1024`（archive.rs）；`SPILL_KEEP = 2048`；事件每 32 条 flush；index/chat 摘要 80 字符（`one_line`）。日志不自动轮转回收，由 `scripts/log-retention.sh` 按需保养。
- 记忆预算默认（model_gateway.rs）：窗口 128_000、预留 16_384、近期保留 20_000、首部保留 4_000、软触发线 1_000_000（默认等于关闭）；`CHECKPOINT_VERSION = 2`（rig_memory.rs）；`IMAGE_TOKENS = 1_200`；宽字符 1 字 1 token、其余 4 字符 1 token。
- 追问：`TEXT_MAX_CHARS = 6_000`（followup.rs）；`INJECTED_ACTION = "followup_injected"`；里程碑截断 60 字符（rig_inbox.rs）。
- 长工具进度心跳：首条阈值 15s、重复间隔 60s、后台检查 5s（`rig_hook.rs`）；正文裁到 160 字符，只报工具显示名、等待秒数、同批在跑数与本轮已完成数。
- 任务线：`RESULT_CLIP = 6_000`（task_thread.rs）、`TOOL_BATCH = 12`、键前缀 `task-`/`bg-`。
- MCP：连接/列工具默认超时各 5000ms（rig_rmcp.rs）；mcp.json 上限 1MiB；提及调用超时 40s；工具名 ≤64 字符（sanitize_name，截断）、冲突后缀 `_1.._999`（unique_name，循环）。
- 规则笔记：`SUMMARY_MAX_CHARS = 80`（frontmatter summary 截句）；目录条目缺手写 `summary:` 时退回正文首句按 `FALLBACK_SUMMARY_MAX_CHARS = 55` 截句（给开场 8KiB 预算里的 task lane 工具指引腾位）；Full 模式全文注入不受旧上限；5KB 软告警／32KB 硬拒在 agent/tools/note.rs（旧 `R-` 规则与 `P-` 项目软线同为 5KB）；`Archive-` 不在内建注入表（配置可列前缀决定本机口径，缺省 `Rule-` 全文＋`A-` 目录）。
- shell 超时：默认 60s、上限 600s（shell_timeout.rs）；0 或 max<default 回默认。
