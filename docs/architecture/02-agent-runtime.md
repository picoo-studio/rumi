# 02 · Agent 运行时（模型网关、rig 循环、归档与记忆）

本册覆盖 `src/agent/` 运行时全部 17 个文件：回合入口 llm、模型网关、rig 循环与钩子、通道闸门与重复失败保护、归档、记忆压缩、追问注入、MCP 装载、规则笔记、技能发现与任务线程。
本组覆盖 rumi agent 运行时的四个核心文件。`llm.rs` 是回合统一入口：Hub 派下来的每一轮（chat/foreground/task/workspace/continue 等 kind）都从这里选择传输——配置了 `llm.json` 网关就走 `run_gateway_turn`（单次 HTTP 或 rig 循环），否则拉起 headless `llm --stdio` 子进程走 JSON-RPC；两条路都统一产出 `Ev` 事件流回给 Hub。`model_gateway.rs` 负责网关配置（`ChatConfig`，含上下文窗口/压缩/日志限额）、OpenAI 兼容 HTTP 直连传输和失败诊断（HttpRecord、公网 IP 探测、私网代理提示）。`rig_loop.rs` 是 rig 多轮工具循环：装配 preamble、工具面（两级 MCP 加载）、历史与压缩，驱动 `AgentBuilder` 流式执行，处理上下文溢出重试、未知工具纠正与建卡转交（handoff）收口。`rig_hook.rs` 实现 `AgentHook` 拦截点（completion 前/派发/结果/推理 delta），把 rig 内部事件翻译成 `Ev` 与轮次日志，并在 handoff 批次完成时停止循环。

### `src/agent/llm.rs`
- 职责：agent 回合入口与事件翻译层。选择模型网关或 headless JSON-RPC 子进程，把两路的原始事件统一折叠成 `Ev`（状态、增量、里程碑、工具回执、执行态、TurnStats）流回 Hub；管理 headless 引擎池、权限桥、工具桥与会话生命周期；另承载房间 @ 提及的结构化路由（`resolve_room_mention`）与会话模型单发（`SessionCompletion`）。
- 关键类型/函数/常量：
  - `Ev`：回合事件枚举——`Status/Delta/Replace/Milestone/SessionProgress/Activity/TurnStats/ToolEvent/ReviewReceipt/Execution/Trace`；`Trace` 只进运行日志不进房间。
  - `Opts`：回合参数——bin、command_only/command_args（外部执行器 argv）、cwd、prompt/images、kind、allow_tools、mcp_config、rec（归档）、source_device/role/job_id、history_key/peer、gateway_diag、task_id、duty、rules_scope、session_options（执行器清单声明的会话参数，原样并入并覆盖钉死模型）。
  - `TurnBudget::default`：`request: 20s`（session.create/send 的 RPC 预算）、`model: 86_400s`、`tool: 86_400s`——模型/工具等待实质不限时；`compact` kind 不触发 deadline（`std::future::pending`）。
  - `TurnClock`：按事件切分模型等待/工具等待相位，统计 model_calls/tool_calls/input_tokens/cache_read_tokens，产出 `timing` 报告与 `ExecutionState`。
  - `feed(acc, event, out)`：headless 事件 → `Ev` 的核心折叠器；处理 `assistant.turn_start/message_delta/message`、`tool.execution_start/complete`、`permission.requested/denied`、`session.error/idle` 等；带 toolRequests 的正文不作为终稿流式扇出。
  - `run`/`resume`/`run_side`/`run_voice`→ `drive_turn`：`Entry::{Default,Side,Voice,Resume}` 决定引擎池 key；有网关配置走 `run_gateway_turn`。旧 `RECEIPT_REVIEW`（receipt-review）入口已随验收链路移除。
  - `run_gateway_turn`：按 `is_session_lane(kind)` 选 `model_routing.session/background` 覆盖 `config.model`；`enable_rig_loop` 时调 `rig_loop::run`，否则 `chat_completion_with_http` 单发；失败时 `probe_public_ip` + `store_gateway_diag`（`GatewayDiag` 回 Hub），`record_gateway_outcome` 写 result/error/timing 并执行 turn log 限额。
  - `SessionCompletion`/`SessionTransport`：会话模型单发，Rig（`OneShotGateway`）或 Direct（`DirectEndpoint`+key）二选一，整体 `tokio::time::timeout(self.timeout)`。
  - `resolve_room_mention`+ `request_room_mention_decision`：房间 @ 提及的 JSON 决定（write/reply/read/task），解析失败带 retry system 重试一次，两次失败即报错不执行。
  - `Engine`/`Rpc`：headless 子进程与 Content-Length 帧 JSON-RPC。`Engine::spawn`设 `TASK_ENV=1`、`process_group(0)`、`kill_on_drop`，启动 `ping` 预算 20s；监视循环 200ms 检活。`Rpc::call/write/pump/dispatch`；`answer`响应 `permission.request`（按 `perm::Policy` 决定）、`hooks.invoke`（返回 `{}`）、`systemMessage.transform`；`tool.call` v2 协议显式拒绝（-32601）。
  - `Rpc::on_event`：`permission.requested` → `session.permissions.handlePendingPermissionRequest`（20s 预算）；`external_tool.requested` → `tools::handle_event` 执行本地工具 → `session.tools.handlePendingToolCall`（20s）；任务建卡成功注入 `rumi.task_created` 事件。
  - `Engine::turn_session`：preflight 权限校验 → `session.create`/`session.resume`（校验返回 sessionId 匹配，不匹配不另建）→ `session.send` → 事件循环（cancel/deadline/1s pulse/0.5s 追问轮询）；追问轮询按 `opts.source_job_id` 取 `followup::drain`，逐条 `session.send`（`mode:"immediate"`）插进本轮，见 `user.message` 回显匹配才发 `followup_injected` 确认，未确认的由 hub 轮末续跑；中止时 `session.abort`（2s）；chat/steer/compact 结束后 `session.delete`（2s）；超大终稿 `rec.spill_text` 落盘只回头尾+路径。
  - `pinned_worker_params`：kind 为 `plain|workspace` 且 allow_tools 时读 `<cwd>/agent-models.json`（`HashMap<String,String>`），按 voice→`default`→`rumi` 顺序取模型 id 钉进 `params["model"]`；id 只允许 `[A-Za-z0-9-_./]`；`worker_params`最后并入 `session_options` 覆盖。
  - `with_local_tools`：会话参数 `requestPermission:true`、`streaming:true`、`hooks:true`、`infiniteSessions.enabled:false`；非 native 工具时 `availableTools` 只广告 `custom:<name>` 放行名单。
  - 常量：`STARTUP_FAILED = "llm 未就绪，任务未发送："`；`EXECUTION_TOOLS_REQUIRED = "RUMI_EXECUTION_TOOLS_REQUIRED：目标执行席位未开启工具能力"`；`ACT_W = 32`（公开动作显示宽度）；帧缓冲上限 `8 * 1024 * 1024`；stderr tail 800/600 字节。
  - 展示卫生：`secretish`（sk-/ghp_/token= 等）、`safe_report_path`（≤96 字符、禁绝对路径/`..`/隐藏目录）、`safe_tool_name`（≤96 ASCII）、display label ≤24 字符、keyword ≤32 显示宽。
  - 引擎池：`pool`/`key_lock`，key = bin+full/chat+mcp 指纹（`bin_key`），voice 加仓库身份（`repo_policy::voice_engine_anchor`：同仓主 checkout 与全部 worktree 共用一个热进程，进程锚定主 checkout，会话目录由 `session.create` 的 `workingDirectory` 逐会话下发；非仓库目录回落原 cwd），command_args 再加 argv 哈希；`resolve_spawn_bin`PATH→缓存→登录 shell→常见安装目录逐级找 llm 可执行文件；`RUMI_LLM_BIN` 可覆盖。
- 上下游：use `model_gateway`（ChatConfig/chat_completion_with_http/HttpRecord/probe_public_ip 等）、`rig_loop::OneShotGateway`、`rig_rmcp::MentionTools`、`rig_hook::{tool_action_name,tool_event_target}`、`tools::{task_read,handle_event,advertised_for}`、`archive::Rec`、`security::perm`、`prompts::{system,duty,task}`、`rumi_core::protocol`。调用方为 Hub 的 jobs/dispatch（run/resume/run_side/run_voice）与会话路由（SessionCompletion/resolve_room_mention）；`warm`预热引擎。

### `src/agent/model_gateway.rs`
- 职责：网关配置与 OpenAI 兼容 HTTP 传输。定义 `ChatConfig`（llm.json + rumi.config.json runtime 节覆盖）、上下文/压缩/日志限额默认值、带审计记录的请求（HttpRecord：DNS、源 IP、request-id、失败正文预览）、失败原因提取与公网 IP 探测缓存。
- 关键类型/函数/常量：
  - `ChatConfig`：url/model/model_routing/key_file/enable_thinking/enable_rig_loop/context_window_tokens/reserve_tokens/keep_recent_tokens/compact_at_tokens/keep_head_tokens/history_trim_at_tokens/tool_result_head_chars/rule_notes_*（preamble_max_chars、mode、section_lead、scope）/timeout_ms/turn_log_*_max_bytes/failure_public_ip_probe_url/shell_timeout_secs(+max)/card_goal_max_chars；`deny_unknown_fields`。`Default`：url = `https://llm-gw.maxiot-inc.com/v1/chat/completions`、model = `sh-Qwen3.8-Flash-Next-FP8`、key_file = `~/.rumi/llm.key`、enable_thinking/enable_rig_loop 均 false。
  - `ModelRouting`：仅 `session`/`background` 两 lane（`classifier_shadow` 已退役只作兼容占位）；`validate` 拒空白/控制字符。
  - 限额常量：`DEFAULT_GATEWAY_TIMEOUT_MS = 120_000`；`DEFAULT_CONTEXT_WINDOW_TOKENS = 128_000`；`DEFAULT_RESERVE_TOKENS = 16_384`；`DEFAULT_KEEP_RECENT_TOKENS = 20_000`；`DEFAULT_KEEP_HEAD_TOKENS = 4_000`（压缩保留开头原文）；`DEFAULT_COMPACT_AT_TOKENS = 1_000_000`（软压缩线实质关闭，注释记录旧值 48_000 被 410 次实测推翻）；`DEFAULT_HISTORY_TRIM_AT_TOKENS = 48_000`（回合内工具输出压缩线）；`DEFAULT_TOOL_RESULT_HEAD_CHARS = 512`（压短后保留的开头字符数）；`DEFAULT_TURN_LOG_ACTIVE_MAX_BYTES = 50MiB`；`DEFAULT_TURN_LOG_ARCHIVE_MAX_BYTES = 200MiB`；`DEFAULT_FAILURE_PUBLIC_IP_PROBE_URL = "https://api64.ipify.org"`（test 下为空）；`GATEWAY_NO_PROXY = true`（全局禁代理）；`DEFAULT_RULE_NOTES_PREAMBLE_MAX_CHARS = 5_600`；`DEFAULT_RULE_NOTES_PREAMBLE_MODE = "full"`；`DEFAULT_RULE_NOTES_SECTION_LEAD_MAX_CHARS = 0`（只出章节标题）。
  - `gateway_timeout`：timeout_ms 必须在 `100..=120_000`，turn log 限额必须 >0。
  - `config_from(data)`：读 `data/llm.json`（`crate::config::RUNTIME.1`），不存在返回 None（走 headless）；`runtime_with_legacy` 用 rumi.config.json 的 runtime 节覆盖旧字段。
  - 传输：`chat_completion`/`chat_completion_with_http`→ `request_completion` → `prepare_direct_endpoint`（仅 HTTPS 或本机 HTTP、禁内嵌账密、model 非空）→ `send_completion`：`stream:false, temperature:0, chat_template_kwargs.enable_thinking`，bearer key，每 chunk 独立 timeout；`CompletionBody` 请求上限 `MAX_COMPLETION_REQUEST_BYTES = 128KiB`，`CompletionResponse` 响应累计上限 `MAX_COMPLETION_RESPONSE_BYTES = 16KiB`（超限 `ResponseTooLarge`）。
  - `DirectEndpoint`：预解析 url/timeout/http 记录，供 `SessionCompletion` 复用连接配置每次读当前 key。
  - 诊断：`ModelError`（GatewayTimedOut 带 phase=connect/first_byte/body 与耗时）、`HttpRecord`、`HTTP_FAILURE_BODY_PREVIEW_BYTES = 2KiB`、`response_request_id`（request-id/x-request-id/x-amzn-requestid/x-amz-request-id）、`resolve_dns_ips`/`resolve_source_ip_for_remote`（UDP connect 探源 IP）、`redact_host`（IP 尾段/域名中段打码）。
  - 失败原因与探测：`extract_failure_reason`（JSON message/error/msg/reason/detail 递归）、`clip_reason`；`UNKNOWN_PUBLIC_IP = "未知"`、`DEFAULT_FAILURE_PUBLIC_IP_PROBE_TIMEOUT = 2s`、`DEFAULT_FAILURE_PUBLIC_IP_PROBE_CACHE = 600s`、`GATEWAY_REASON_HUB_CHARS = 200`、`GATEWAY_REASON_USER_CHARS = 80`；`probe_public_ip`带缓存。
  - `gateway_hint`+ `bypass_cidr`：私网网关（10/8、172.16/12、192.168/16、100.64/10、loopback）5xx 时给出加代理 Bypass 的可执行修法。
- 上下游：被 `llm.rs`（config_from/chat_completion_with_http/诊断）、`rig_loop.rs`（ChatConfig/gateway_hint）、`rig_memory`（MemorySettings::from_config）、`prompts::system`（rule_notes_opts）、`ledger::task`（card_goal_max_chars 同源）使用；依赖 `crate::config::{runtime_with_legacy,llm_key}`、reqwest（共享 no-proxy Client，`gateway_client`）。

### `src/agent/rig_loop.rs`
- 职责：Rig 执行循环的唯一入口。对外提供极短一次性补全（`complete_once`）与主执行 `run`：组装模型客户端、权限与 MCP 工具面、历史/checkpoint 上下文，流式驱动 agent 并处理压缩重试、未知工具纠正、交互线预算、cancel 与会话级 handoff/yield 收口。任务线不设硬轮次上限，另由 `repeat_guard` 做基于结构化数据（工具名＋规范化参数键／错误类别／重复次数）的重复失败保护，达阈值经既有 `Ev::Replace` 收口。
- 关键类型/函数/常量（按功能块）：
  - 预算常量：`RIG_MAX_TURNS = usize::MAX`（rig API 要 usize，任务线不设轮次上限）；`SESSION_MAX_TURNS = 20`；`SESSION_MAX_SECS = 300`；`SESSION_BUDGET_SHORT_REPLY_SECS = 20`（收口短推理自己的时限）；`SESSION_BUDGET_BANNED`（短推理回话命中内部说法即算不可用）；`SESSION_BUDGET_FALLBACK`（短推理不可用时的自然兜底文案）——交互线 job 互斥，只给交互线加硬预算，任务线不受影响；`session_turn_budget`（由 `Lane::for_turn` 判交互线，`chat` 与 `foreground` 同样生效，任务线无硬预算）；`DEFER_MCP_TOOLS_MIN = 8`（任务／cron lane 的 MCP 工具数达 8 才转两级加载：常驻 rumi 核心工具，MCP 只列名字，小规模安装不付首调往返；会话 lane 不折叠）。
  - 请求辅助：`chat_additional_params`（`chat_template_kwargs.enable_thinking`）；`failure_message`（5xx 追加私网/代理诊断，上下文压缩失败/超窗时追加具体原因）；`context_failure_hint`（压缩失败 → 超窗 → 模型溢出错误三档原因提示，均未命中不猜）；`is_gateway_5xx`（按短语 Service Unavailable/Bad Gateway/Gateway Timeout 或 `status `/`HTTP ` 后跟 500/502/503/504 的字面状态码判定，不猜语义）。
  - 一次性补全：`complete_once`；`OneShotGateway`（`load` 读密钥与 base_url；`complete` 默认 max_tokens=4096；`complete_limited`，temperature 0.0，HTTP≥400 报状态码否则报 Rig 错误码，error/aborted 视为未完成）；`one_shot_text`（拼接 Text 块、拒 ToolCall、`final_text` 清洗，空文本报错）。旧 `complete_short`（短推理补全）已移除。
  - 主循环 `run`：发 Status/Execution(Running) → `llm_key` + `base_url_from_chat_url` 建 OpenAI 客户端 → `Lane::for_turn` 定权限线、加载会话 MCP（`allow_tools=false` 不装）并吐 MCP 警告 → 历史来源三分支：任务线 `task_thread::load_turns`、房间 `hist.json` 的 `load_turns`、否则空 → `RigInbox::for_job` + `TurnInboxGuard` 接执行途中追问 → `ToolFace` 组装工具面。外层 loop 每轮：`prepare` 编码工具预算 → `system_prompt` + SESSION_PROGRESS（仅 hub chat）+ deferred 工具名单块 → 交互线建 `HandoffBatch` → AgentBuilder 挂 `InboxHook`、`ObservabilityHook`、`ContextBudgetHook`，任务线另挂 `RepeatFailureHook` → `plan_context`（惰性加载 checkpoint）→ 需要则 `compact_with_gateway` 压缩（STOPPED 直接返回；失败记下 `compact_error` 供失败回执给出原因）→ 追加 inbox 追问与重试反馈 → `log_memory` → 交互线（`chat`｜`foreground`）限 `SESSION_MAX_TURNS=20`＋`SESSION_MAX_SECS=300`，超限（含 `MaxTurns`）走 `Ev::Replace`：`session_budget_reply` 先经 `session_budget_takeover` 用 `tools::task::session_handoff_create` 按本轮来源会话自动建卡转后台（无来源会话、未授权或建卡失败则 `handed_off=false`，文案回落 `session_budget_message`），再由 `session_budget_short_reply` 发一次非流式短推理（用户问题＋本轮进展＋后续去向）生成回给用户的那句；超时、失败或带内部说法回落固定文案；任务线 `RIG_MAX_TURNS=usize::MAX` 不限；`run_channel` 流式驱动（事件 feed 丢弃防背压），select cancel → `STOPPED`。成功：`final_text` 非空则 `Ev::Replace` 返回；失败：`local_session_stop` 识别 Handoff（回执也走 `session_budget_short_reply`，不可用回落 `user_problem_ack`）或 Yield（「已转任务」回执），`repeat_failure_receipt` 识别任务线重复失败停止原因并按结构化记录输出「已有结论／缺什么・阻塞项／换哪条通道」作为正常收口；首次上下文溢出置 overflowed 重试；`UnknownToolCall` 走 `ToolFace::correct_unknown` 激活或反馈，同一反馈重复投递即报错退出。
  - 会话收口：`SessionStop`（Handoff/Yield）；`local_session_stop`（只认 `PromptError::Cancelled` 且 reason 恰为 `HANDOFF_STOP` 或 `YIELD_STOP_PREFIX`+合法卡号，嵌入文本不算）；任务线重复失败收口由 `repeat_guard::receipt` 识别 `REPEAT_FAILURE_STOP`，只读结构化记录，不做文本匹配。
  - 工具面：`compose_tools_blob`（按真实下发 schema 序列化含 MCP——旧实现少算约 100KB≈27K token 导致压缩阈值永远达不到）；`ToolFace`（core/mcp/active/prepared）；`PreparedToolFace`（active_mcp/deferred_block/deferred_count/budget）；`ToolBudget`（tokens/chars）；`ToolCorrection`（Activated/Feedback）；`ToolFace::new`（Session 线或 MCP<8 全量激活）；`prepare`（缓存编码结果，deferred 名单排序进提示块）；`correct_unknown`（MCP 未激活则按服务器前缀 `mcp_<server>_` 把同组按需工具一次全部激活再重跑，不逐个吃 unknown 往返；调用名是旧名／裸名且工具已装载时回 `renamed_tool_feedback` 给规范名，不误报不可用；本地工具按 missing/denied/unavailable 三种反馈，权限只对已知本地工具查）；`mcp_server_prefix`（MCP 工具名→服务器归组前缀）；`canonical_mcp_name`（调用名→已装载 MCP 工具名：先精确，再按 `_<名>` 后缀唯一命中认旧裸名，本机工具同名时不认）。
  - URL：`base_url_from_chat_url`（必须指向 `/chat/completions`，拒内嵌用户名密码，去 query/fragment）；`trim_trailing_slash`。
  - 测试：one_shot 文本借用与拼接、工具预算编码投影、两级加载与纠正策略、本地 SSE 假网关干跑（请求数/重试数/工具完成数预算表）、流式推理实时状态、handoff 批次（多卡合批、失败/复用/等待交付/读结果不吞、超大输出不分页、create 期间追问不丢）、session_stop 拒嵌入标记、开场 duty/规则块顺序与 scope 收窄。
- 上下游：依赖 `rig_agent`/`rig_core`（外部 crate）、`super::inbox`/`rig_inbox`（追问）、`rig_memory`（plan_context/compact/checkpoint/溢出判定）、`rig_hook`（ObservabilityHook/HandoffBatch/HANDOFF_STOP）、`repeat_guard`（任务线重复失败保护）、`rig_rmcp`（MCP 装载）、`model_gateway::ChatConfig`、`tools::advertised_rig_for_session`/`tools::task::session_handoff_create`、`task_thread`、`prompts::system/runtime`、`security::perm`、`presentation::final_text`、`ledger::task`（session_handoff_reply/safe）、`followup::YIELD_STOP_PREFIX`、`rumi_core::protocol::{ExecutionState, STOPPED}`。被 `src/agent/llm.rs` 使用（调 run；/803 用 OneShotGateway）。旧 `rig_hook` 调 `complete_short` 生成思考短语已随短推理补全移除。

### `src/agent/rig_hook.rs`
- 职责：Rig 循环的可观测性钩子（`AgentHook` 实现）：把 completion/tool 的派发与结果转成房间事件（Ev）和轮次日志（Rec），维护 handoff 批次决定是否在下一次模型调用前停住会话，为交互会话生成流式思考短语。
- 关键类型/函数/常量（按功能块）：
  - 常量：`HANDOFF_STOP = "rumi-session-handoff"`（会话收口的 Cancelled reason）；`LOG_REASON_MAX_CHARS = 240`（轮次日志失败原因字符上限，已脱敏）；`TOOL_TARGET_MAX_CHARS = 80`（事件目标摘要上限，低于 ledger 的 96 字符校验）；`TOOL_FAILURE_LOG_MAX_CHARS = 300`（失败报错进日志的字符上限）。旧 `SHORT_ACTION_SYSTEM/TIMEOUT/MAX_TOKENS`（思考短语短推理）已移除。内联阈值：思考占位节流 400ms、推理摘录裁 60 字、session_progress 正文 ≤160 字符、thinking note 工具名最多列 3 个。
  - 状态类型：`Pending`/`PendingKind`（按 effect id 记起始时刻与 turn/字节数）；`HandoffBatch`（ids/requested/needs_reply；`require_reply` ——同批出现非 handoff-create 的工具结果就必须再给模型一轮回复，不吞失败/复用/等待）；`ObservabilityHook`（tx/rec/handoff/session_progress/pending/inflight_tools/reasoning_emit；`new`、`log_event`、`log_section`、`emit`）。旧 `ReasoningProgress`（短语 generation 序号）已随短推理链路移除。
  - AgentHook 实现：
    - `on_completion_call`：handoff 已请求且无需回复 → 排序去重 ids 后 `Stop(HANDOFF_STOP)`，否则重置批次；记 `rig.completion prepare`（prompt/history 编码字节数）。
    - `on_dispatch`：Completion 记 pending + `rig.completion start` + 「正在思考中」+ Running；ToolCall 记 pending/inflight + `rig.tool start` + 「正在{工具显示名}」+ `ToolWait`。
    - `on_outcome`：工具结果——判失败（outcome err 或 result.is_error）、`tool_output_text` 惰性渲染、task 工具 create 动作提取 `created_id`；handoff 候选（created_id + `handoff_request`）入批次，非候选 `require_reply`；日志记字节数/耗时/成败，图片只记 media_type+字节数（base64 不进日志），失败附脱敏报错、arg_keys（不含参数值）、`failure_sig` 与 action；发 `Ev::ToolEvent`（create 目标改写为 `create <id>`）；按剩余 inflight 工具恢复状态。Completion 结果——hub chat 且 turn>1 时提取 `session_progress` 发 `Ev::SessionProgress`；usage/thinking_note 记 `rig_completion` section（只落 section 不再重复写 event，避免同 payload 每轮写两遍）；失败原因脱敏裁 240 字符。
    - `on_reasoning_delta`：仅交互会话（`session_progress` 为真；后台任务不往房间灌推理碎屑）吐流式思考；取累计推理最后一行裁 60 字，400ms 节流吐「正在思考中」占位。
  - 思考摘录：`reasoning_excerpt`（取末行裁 60 字）。旧异步短推理短语链（`spawn_reasoning_phrase`/`drain_reasoning_phrases`/`short_action_phrase`/`sanitize_action_phrase`/`with_zhengzai_status`）已移除，思考阶段回到静态「正在思考中」占位。
  - 计量：`ByteCount`/`encoded_len`（serde_json 编码字节数而非文本字节）；`tool_output_text`（纯文本借用 Cow::Borrowed，结构化 render）；`image_log`/`image_bytes`（base64 每 4 字符 3 字节扣补位）。旧 `ReviewOutput`/`review_receipt`（read/search 验收回执）已随验收链路移除。
  - 展示文案（pub(crate)，供 llm.rs 复用）：`tool_event_result`（「完成/失败（Nms）」，最小 1ms）；`completion_status_text`；`tool_action_name`（rumi_* 与 read/write/edit/search/shell 的中文动作名，search tree 特判「列出文件」在 on_outcome）；`tool_display_name`（动作+安全工具名）；`tool_completion_status`；`session_progress`（仅带工具调用的轮次取公开 prose，≤160 字符、无控制字符、脱敏视图无改写才放行）；`completion_thinking_note`（推理/思路摘要 + 「第 N 轮推理 → 工具动作」头，写进行中任务步骤明细）；`format_thinking_body`。
  - 参数摘要：`tool_arg_keys`（区分非对象/坏 JSON）；`tool_arg_action`（action 裁 40 字符）；`tool_event_target`（按工具取 path/pattern/command/action+id 等字段，脱敏、去控制字符、裁 80 字符）；`join_action_target`；`one_line_tool_name`/`normalized_tool_name`（取首行、按 `/`/`.` 取尾段小写）；`clip_chars`（超限截断加 `…`）。
  - 测试：context_budget 只压旧工具输出、压缩线跟随 `compact_at_tokens` 且不超上限、小历史不动、session_progress 只收短公开文本、推理摘录末行裁剪、编码字节计量、工具回执借用纯文本/保结构化渲染。
- 上下游：依赖 `rig_agent::agent`（AgentHook 各事件/动作）、`rig_core`（CompletionResponse/AssistantContent/ToolOutput）、`crate::agent::archive::Rec`（log/chat、log/jobs 归档写入）、`llm::Ev`、`model_gateway`、`tools::task`（is_task_tool/created_id/handoff_request）、`presentation::split_reasoning`、`security::log_redaction`（脱敏）、`health::failure_sig`、`rumi_core::protocol`。被 `src/agent/rig_loop.rs`（挂 hook、HANDOFF_STOP、HandoffBatch）、`src/agent/rig_inbox.rs`（HandoffBatch）、`src/agent/llm.rs`（复用 tool_action_name/tool_event_target）使用。旧 `llm::{ReviewReceipt, ReviewTool}` 与 `rig_loop::complete_short` 依赖已随验收/短推理链路移除。

---

本组覆盖 `src/agent/` 中围绕 rig 执行循环的十一件支撑设施：`archive.rs` 负责全部执行留档（`log/chat` 聊天行、`log/jobs` 派发快照、`log/t` 轮次全文、`log/out` 大输出落盘、`log/index` 轮次索引），全部追加写、不重写整文件；`rig_memory.rs` 负责房间/私信历史回放与「方案 B」滚动压缩（首尾原文、中间摘要，检查点落 `memory/checkpoints`）；`rig_rmcp.rs` 负责 MCP 服务器装载（`mcp.json`、stdio/HTTP 双传输、工具白名单与命名消毒、stderr 落 `log/mcp/`）；`rule_notes.rs` 负责开场提示从磁盘现读 `R-` 规则笔记并按执行器 scope 注入；`skills.rs` 负责本机技能（`SKILL.md`）的发现、开场清单与按需读取；`task_thread.rs` 把任务卡快照＋任务日志重建成任务专属上下文线；`followup.rs`/`inbox.rs`/`rig_inbox.rs` 三件套实现执行途中追问注入与「让位」收口；`shell_timeout.rs` 只管单条 shell 命令超时；`mod.rs` 仅做模块接线。

### `src/agent/mod.rs`
- 职责：agent 模块声明与接线，无任何逻辑。首行注释定性：「Local worker, model and tool implementations; wiring only.」
- 关键类型/函数/常量：15 个子模块声明。除 `mod rig_inbox;`（私有，仅供 agent 内部使用）外全部 `pub(crate)`：archive、followup、inbox、llm、model_gateway、rig_hook、rig_loop、rig_memory、rig_rmcp、rule_notes、shell_timeout、skills、task_thread、tools。
- 上下游：被 `src/lib.rs`（crate 根）挂载；本组其余 9 个文件都由它声明。

### `src/agent/archive.rs`
- 职责：执行留档的唯一写入端。追加写、不走 JSON 整文件重写；对话进 `log/chat`，执行全文进 `log/t/<毫秒时间戳>-<id>`，派发快照进 `log/jobs`（执行历史而非活跃索引），大输出整段落盘 `log/out`，轮次索引 `log/index` 只追加一次。头注释明确：不改 `hist.json`；不归档流式 `*_delta`；prompt 事件只留哈希＋字节数＋头尾；回放读 index 尾巴再开单个文件，不扫目录。
- 关键类型/函数/常量：
  - `CHAT_LOG_PATH = "log/chat"`；`SPILL_BYTES: usize = 256 * 1024`（单条输出超 256KiB 整段落盘）；`SPILL_KEEP: usize = 2048`（摘要头尾各留 2048 字节）。
  - `Rec`：一轮的写入句柄，持 `Mutex<BufWriter<File>>`、`turn_path`、`out_dir`（`log/out`）、`spills` 计数、可选 relay 通道。`section`写 `\n--- <name>\n` 分节；`event`过滤 `*_delta`，对 `hook.start`/`user.message`/`system.message`/`model.message`/`messages_snapshot`/`*.messages_snapshot` 只存 `{type, rumi_prompt:{sha256, bytes, head, tail}}`（头尾各 `SPILL_KEEP`），其余超 `SPILL_BYTES` 的行写成 `{type, rumi_spilled}`；首次写事件补 `\n--- events\n` 节头；每 32 条 flush 一次（`n % 32 == 31`）。`spill_text`≤256KiB 原样返回（零拷贝），超线写 `log/out/<id>-<n>.txt` 并返回「头 2048＋省略提示（含路径）＋尾 2048」摘要（`spill`）；写盘失败原样返回不丢信息。
  - `open_turn`/`open_turn_with_relay`：`safe_id`（仅 ASCII 字母数字与 `-`）校验；持 `index_mu`＋`log/index.lock` 文件锁串行；同 id 复用首次时间戳与文件（`turn_ts_cache` 增量扫 index）；兼容旧路径 `log/t/<id>`；新文件名 `turn_name`＝`format!("{ts:020}-{id}")`；新文件写头行 `<stamp> <id> <asker> <one_line(text)>`；index 行格式 `<ts> <id> <asker> <one_line>`（`append_index`）。`one_line`去控制字符、80 字符截断加 `…`。
  - `keep`：房间/私信里值得留的行（`Hist::Sys`、`TaskMerged`、`Msg`、`Prog` 且 phase 为 Done/Error）追加进 `log/chat`，行格式 `ts\tscope\tfrom\t转义text\n`（`append_chat`；`escape_into` 转义 `\\`→`\\\\`、tab→`\t`、换行→`\n`、回车→`\r`）。`read_room_chat_tail(dir, limit)`只取 `scope=="room"` 的尾部 limit 行，复用行缓冲，id 合成 `chat-<ts>-<slot>`。
  - `append_job_submission`：`log/jobs` 一行一快照，TSV 列序 `ts\tid\tfrom\trunner\tphase\ttask\tresult[\tparent][\tkind\tscope][\tsubmission_id]`（7–11 列，后段按需追加）；`jobs_mu` 按 `(文件长度, mtime)` 版本缓存 `JobSnapshots`，仅 `phase=="inflight"` 需要查重（同 id 同行内容不重复写）；外部改写后缓存失效重建。`read_job_lines`缺文件/坏行跳过；按 id 集合读取走流式 `read_selected_job_lines`。`parse_job_line`兼容旧 11 列（第 9 列为数字迭代号时 kind 列右移）；`job_fields`处理奇数反斜杠转义的 tab；`decode_log_field`只解 `\\ \t \n \r`，未知转义原样保留；`job_log_utf8`用 `std::str::from_utf8`。`JobLine`含 submission_id/ts/id/from/runner/phase/task/result/parent/kind/scope。
  - 轮转：`TurnLogCap { active_max_bytes, archive_max_bytes }`；`enforce_turn_log_cap`：`log/t` 总字节超 active 线→按文件名序把最老文件（跳过 `keep_active` 本轮）gzip 进 `log/t-archive/<原名>.gz`（重名加 `.1/.2…`，`archive_turn_file`）；`log/t-archive` 超 archive 线→删最老。目录不存在直接 Ok 不建目录。`turn_log_dir`从 `…/log/t/<file>` 反推 data 目录，限额端与写入端同目录。**阈值默认值不在本文件**：`DEFAULT_TURN_LOG_ACTIVE_MAX_BYTES = 50 * 1024 * 1024`（model_gateway.rs，50MiB）、`DEFAULT_TURN_LOG_ARCHIVE_MAX_BYTES = 200 * 1024 * 1024`（200MiB），经 serde default进 `ChatConfig`，llm.rs 组装 `TurnLogCap` 后在网关收口时执行。
- 上下游：use `rumi_core::protocol::{now_ms, Hist, Phase, Scope}`、flate2（gzip）。调用方：`src/hub/history.rs`（keep/聊天尾读）、`src/hub/jobs.rs` 与 `src/hub/dispatch.rs`、`src/hub/mod.rs`（jobs 快照读写）、`src/ledger/run.rs`、`src/client/execution.rs`（open_turn）、`src/agent/llm.rs`（Rec、限额结算）；`rig_memory::log_memory` 往 `Rec.event` 写 `rig.memory` 事件。测试覆盖转义往返、旧列兼容、inflight 去重、spill、delta 过滤、限额保活。

### `src/agent/channels.rs`
- 职责：外部通道能力约定与「不可用」闸门。声明单一来源是编译期内嵌的 `data/channels/capabilities.json`；健康状态由 `scripts/channel-probe.py` 探测后写 `~/.rumi/channel-health.json`（带 TTL）。调用侧在第一次就判定：通道被标注为 `down` 时返回「不可用 + 替代通道」，不调用该通道也不重试；AIDE 专属概念已移除，只保留通用通道闸门与链接规则。
- 关键类型/函数/常量：`CONTRACT_TEXT`（`include_str!("../../data/channels/capabilities.json")`）；`Channel`/`ChannelMatch`/`Fallback`/`Health`/`Entry`；`Health::parse`/`mark_down`解析健康文件并按 TTL 过期；`channel_for_tool`/`channel_for_mcp_server`/`channel_for_executor` 按契约做名到通道的匹配；`mcp_server_feedback`/`tool_feedback`/`executor_gate`（不可用时直接报错，不建卡也不改派）/`preamble_block`（注入开场提示的不可用替代说明）；`state_path`定位健康文件。
- 上下游：读 `~/.rumi/channel-health.json` 与编译期契约 JSON。调用方：`agent/rig_loop.rs`（开场提示、工具回执前闸门）、`agent/rig_rmcp.rs`（MCP server 闸门）、`agent/tools/task.rs`（派单闸门）。

### `src/agent/followup.rs`
- 职责：追问收件箱——任务执行中 hub 按 job 投递追问，执行端取走插入同一轮：rig 循环在下一次模型调用前注入，headless 引擎（llm.rs `turn_session`）用 `session.send` 的 immediate 模式在工具→模型边界插话、见 `user.message` 回显才确认；只按 job id 归属，不跨任务、不进聊天。
- 关键类型/函数/常量：`INJECTED_ACTION = "followup_injected"`（执行端回报「已插入」的动作名）；`TEXT_MAX_CHARS: usize = 6_000`（只限注入模型上下文的追问长度，收件箱与续跑保留原文）。`Followup{id,text}`；静态 `INBOX: Inbox<Followup>`。`push`：空 job/空文本忽略；按 id 去重。`drain`/`clear`（本轮结束丢弃残留，hub 另行续跑）。`message_text`委托 `prompts::runtime`。
- 上下游：use `super::inbox::Inbox`。调用方：`rig_inbox.rs`（drain/push/message_text）、`llm.rs`（headless drain/push/message_text）、`agent/rig_loop.rs`（push）、`hub/dispatch.rs`（push）、`client/runner.rs`、`inbox.rs` 的 Guard（clear）。

### `src/agent/inbox.rs`
- 职责：按 job 分桶的进程内收件箱原语与轮次守卫，为 followup 提供去重投递与自动清理。
- 关键类型/函数/常量：`Inbox<T>(LazyLock<Mutex<HashMap<String, Vec<T>>>>)`：`push`按调用方给的 `is_duplicate` 谓词去重后追加；`drain`整桶取走；`clear`整桶丢弃。`TurnInboxGuard<'a>(Option<&'a str>)`：Drop 时对非空 job id 调 `followup::clear`，保证一轮结束不残留追问与让位信号。无常量。
- 上下游：`pub(super)` 仅供 agent 模块内使用；被 `followup.rs`（静态 INBOX）与 `rig_inbox.rs`/`rig_loop.rs`（Guard）使用。测试验证按 id 去重、让位写入、Guard 只清自己的 job。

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
  - 压缩：`plan_context`先试原文、再试「首部＋旧摘要＋其后原文」的检查点回放（`checkpoint_prefix`），仍超线才准备摘要；`head_len`首部至少留第一轮，按 keep_head 预算逐轮累加；`compact_with_gateway`经 `chat_completion` 用 `SUMMARIZATION_SYSTEM_PROMPT` 生成摘要（可取消，取消回 `STOPPED`），`apply_compact`合并分段摘要（`merge_split_turn`）、应用 `apply_summary`、写 v2 检查点；v1 检查点弃旧摘要从原文重压即完成迁移。
  - token 估算：`text_tokens`/`text_tokens_and_chars`宽字符（CJK/全角/한글，`is_wide` 的 Unicode 区段）1 字 1 token，其余 4 字符 1 token——修正 rig_memory 默认 UTF-16/4 对中文约 4 倍的低估；`message_tokens`覆盖 system/user/assistant、工具调用参数与图片。
  - `is_context_overflow`：按 413/payload too large/context length/context window/maximum context/too many tokens/input length/context_length 关键词判溢出重试；`log_memory`往 `Rec` 写 `rig.memory` 事件（含 tools_advertised/deferred/schema_chars 三项工具面统计）。
- 上下游：use `rig_memory` crate（apply_summary/prepare_compaction/serialize_conversation 等）、`rig_core`、`super::archive::Rec`、`super::model_gateway::{chat_completion, ChatConfig, DEFAULT_*}`。调用方：`rig_loop.rs`（plan/compact）、`client/execution.rs`、`hub/clear.rs`（清检查点）、`hub/jobs.rs`、`task_thread.rs`（HistoryTurn）。测试覆盖 v1 迁移、方案 B 首尾原文、scope 解码、检查点读写。

### `src/agent/rig_rmcp.rs`
- 职责：MCP 服务器装载与工具准入。会话 lane 读 `{data}/mcp.json`，任务 lane 用派发自带的配置串；派发串缺失或为空时读执行设备自己的 `{data}/mcp.json`。按权限策略与白名单过滤工具，stdio/Streamable HTTP 双传输连接，目录级缓存连接与工具清单；另提供 @提及执行器的只读工具调用（MentionTools）。
- 关键类型/函数/常量：
  - `DEFAULT_CONNECT_TIMEOUT = Duration::from_millis(5000)`；`DEFAULT_LIST_TOOLS_TIMEOUT = 5000ms`；mcp.json 读取上限 `LIMIT: usize = 1024 * 1024`（超 1MiB 报错）；MentionTools 调用超时 `Duration::from_secs(40)`。
  - 配置：`session_config`经 `crate::client::device::mcp_config_path(data)`＝`data.join("mcp.json")`（device.rs）读取，按原始字节缓存 `McpConfigSnapshot`（惰性解码一次）；缺文件清缓存返回 None，**不回落客户端配置**（测试 明示）。`local_server_names`列出设备本地启用 server 名供入会上报；`McpConfigSnapshot` 只做解析缓存。`McpConfig`键 `mcpServers`（alias `servers`）；`ServerConfig`：command/args/env（stdio）、url/headers（HTTP）、`connectTimeoutMs`/`listToolsTimeoutMs`（0 报错）、`tools`（alias `allowedTools`/`allow`，白名单支持 `*` 通配）、`enabled`/`disabled`。
  - 装载：`load(data, config, policy, lane)`：Session lane 要求 `policy.explicitly_allows_mcp_server`（显式授权）并读 `data/mcp.json`；Task lane 优先用派发串，缺失或为空时读 `data/mcp.json`，权限用 `may_allow_mcp_server`＋逐工具 `policy.allow("mcp")` 或 `mcp/<server>/<tool>`。`catalog`按 `(server, ServerConfig)` 缓存 `Arc<OnceCell<Result<Catalog>>>`，并发冷加载共用一次发现；连接已关闭则重建槽位，失败逐出缓存下轮重试。`fetch_catalog`握手＋list_tools。`Loaded::admit`：白名单 `glob_match`（`*` 任意位置）过滤，未命中的白名单条目逐条告警；两条 lane 都用 `sanitize_name`改名＝`mcp_<server>_<tool>`（小写、非字母数字折叠为 `_`、总长 ≤64），冲突 `unique_name`加 `_1.._999` 后缀（base 截 56）——会话里写的工具名在任务／cron lane 同样成立，不再同一能力两个名字。
  - 传输：`connect_stdio`直接用 `tokio::process::Command::new(command)` 启动（由系统 PATH 解析），stderr 重定向到 `{data}/log/mcp/mcp-<server>.log` 追加写（`mcp_stderr_stdio`，用 `data_dir_or_default`；打不开降级 null 并记服务错误日志，不污染 TUI）；`connect_streamable_http`校验并注入自定义 Header；`handshake`客户端标识 `"rumi-rig"`＋`CARGO_PKG_VERSION`，超时按 connect 时限。
  - 提及工具：`MentionTools`序列化只出 description/input_schema/name/output_schema；`call`校验工具在已授权清单、40s 超时、回执经 `security::log_redaction` 脱敏——结构化 JSON 仅在脱敏未改动时复用原值（`structured_read_body`）。`load_mention_tools`、`session_server_names`。
- 上下游：use `rig_rmcp`（McpConnection/McpTool/rmcp transports）、`rig_core::tool::DynamicTool`、`crate::security::perm::{Lane, Policy}`、`crate::security::log_redaction`。调用方：`agent/llm.rs`、`rig_loop.rs`（装载工具）、`hub/dispatch/mention.rs`（提及调用）、`hub/mod.rs`、`hub/presence.rs`（会话服务器清单）。测试用进程内 duplex MCP 服务验证缓存共用、失败重试、白名单/权限过滤与命名。

### `src/agent/rule_notes.rs`
- 职责：开场提示从磁盘现读规则/口径笔记。注入哪些前缀、全文还是目录由 `{data}/rumi.config.json` 的 `rules.inject` 决定；节缺失或非法时整表回退内建缺省：`Rule-` 全文注入、`A-` 只把 front matter summary 放进常驻口径目录；`R-`/`P-`/`Archive-` 默认不注入。
- 关键类型/函数/常量：`HEADER`/`HINT`、`RULE_INDEX_HEADER`/`RULE_INDEX_HINT` 取自 `prompts::system`；`SUMMARY_MAX_CHARS = 80`，无手写 summary 时退回正文首句 `FALLBACK_SUMMARY_MAX_CHARS = 55`。`Inject{Full, Summary}`；`Mode{Full, Summary, Outline}` 对应 `rule_notes_preamble_mode`；`RenderOpts{mode, lead_max_chars, scope}`。`preamble_block_with`/`preamble_block_within`/`inject_table` 读取注入表并校验前缀与 mode，非法整表回退缺省。`collect_rules` 按注入表与前缀收集篇目，滤作废状态（archived/archive/obsolete/void/voided/retired/deprecated/cancelled/canceled/作废/已作废/已归档/归档）。`scope_allows`/`note_scope`：frontmatter `scope:`（逗号多值、去空白）覆盖从文件名 `<前缀>-<域>-<主题>` 的域段推导；显式 `global` 对所有执行器生效；无法判断归属的篇不自动注入。`sorted` 按 `priority:` 大→小、同值按名；`split_frontmatter` 兼容 BOM/CRLF、键小写、值去引号。Outline 只收序号式章节，Summary/Outline 经 `fit_blocks` 整篇装入或整篇省略并点名被省略者。
- 命名与体积限制不在本文件：前缀形状与归档判定在 `note_name.rs`；字节上限在 `agent/tools/note.rs`（`MAX_CONTENT_BYTES = 32KB` 硬拒、`WARN_CONTENT_BYTES = 5KB` 软告警）。`note_name::is_rule` 只为 `R-` 旧规则的排序/词典展示保留，不代表当前默认注入前缀。
- 上下游：use `crate::note_name`、`crate::prompts::system`。调用方：`prompts/system.rs`（compose_prompt 注入）、`model_gateway.rs`（`ChatConfig::rule_notes_opts`）、`agent/tools/note.rs`（复用 split_frontmatter/priority_of 排序）、`presentation/glossary.rs`（frontmatter 解析）。测试覆盖多值 scope、global、注入表配置与回退、Full/Summary 渲染。

### `src/agent/shell_timeout.rs`
- 职责：shell 工具的单命令超时设置。头注释明确：这是工具参数不是执行刹车——没有它挂住的命令连取消都送不进去；执行端总耗时刹车已移除，连续重复失败保护改由 `repeat_guard` 按结构化信号处理，这里不再有兜底。
- 关键类型/函数/常量：`DEFAULT_SHELL_TIMEOUT_SECS: u64 = 60`；`DEFAULT_SHELL_TIMEOUT_MAX_SECS: u64 = 600`。`ShellTimeoutSettings{default_secs, max_secs}`，Default 取上述常量；`from_config(ChatConfig)`读 `shell_timeout_secs`/`shell_timeout_max_secs` 后 `clamp`：任一为 0 落默认；max < default 则两者一起回默认。
- 上下游：use `crate::agent::model_gateway::ChatConfig`。调用方：`agent/tools/mod.rs`（shell 工具执行时限）、`client/tui`（展示/设置）。

### `src/agent/skills.rs`
- 职责：本机技能的发现与按需读取。技能是外部投放的数据（一个目录一篇 `SKILL.md`，可带 references 分册），内核只发现目录、把名字与适用场景注入开场提示，正文与分册由 `rumi_skill` 命中后现读；不写盘、不经 Hub、不固化任何产品语义。开场清单可按执行器 scope 收窄，读取范围不受影响。
- 关键类型/函数/常量：
  - 根目录 `roots`：`{data}/skills`（本机自有）在前、`~/.agents/skills`（跨 agent 共享）在后；`discover_in`按根顺序收，同名先到先留（本机覆盖共享），末尾按名排序保证同输入同输出。
  - `Skill{name,description,dir,scope}`；`Skill::admits`：scope 空＝对所有执行器可见（外部投放的技能不因新字段消失），`global` 同义，其余须命中本轮执行器；集合解析复用 `rule_notes::scope_set`，与规则笔记同口径。`SKILL_FILE = "SKILL.md"`；`BLOCK_MAX_BYTES = 16 * 1024`（清单块上限）；`MAX_READ_BYTES = 256 * 1024`（单次读取上限，超限拒读不截断）；`MAX_LISTED_FILES = 200`。
  - `preamble_block(scope)`→ `preamble_block_in(roots, scope)`：无技能返回空串；只列 `admits` 命中的条目，逐条 `- 名：描述`，超 16KiB 停止；未列出条数（scope 过滤掉的与超上限的合计）追加「另有 N 个技能未列出，rumi_skill 不带 skill 参数可列全」，全被过滤时仍留清单头与该提示。标题与口径取 `prompts::system::{SKILLS_HEADER,SKILLS_HINT}`。
  - `discover`/`find(name)`（技能名或目录名都可命中）：均不按 scope 过滤，工具侧可列全、可读任意已发现技能；`read_file(dir, rel)`：rel 空读 SKILL.md，拒绝对路径，`canonicalize` 后核对仍在技能目录内（拒 `..` 与符号链接逃逸），超 `MAX_READ_BYTES` 报错提示改读更小分册。
  - `files(dir)`：递归列相对路径（不含 SKILL.md），不跟随符号链接目录，最多列 200 篇并返回总篇数；`body(text)`去掉 frontmatter。
  - `frontmatter(content)`：只取顶层标量，支持 `>`／`|`（含 `-`/`+` 变体）折叠块续行，嵌套字段（metadata 等）不进清单；`block_scalar`按指示符选空格或换行拼接，`unquote`去成对引号。与 `rule_notes::split_frontmatter` 分开：后者逐行 trim，不认折叠块。
  - 测试：折叠/字面块与嵌套字段解析、本机根覆盖同名共享技能、缺 frontmatter 回落目录名、清单渲染与 16KiB 上限提示、scope 收窄与「可列全」提示且读取侧不受影响、分册读取的越界/缺失拒绝。
- 上下游：use `crate::data_dir_or_default`、`crate::prompts::system`、`crate::agent::rule_notes::scope_set`；被 `prompts/system.rs`（注入清单，scope 取 `opts.rules_scope` 非空否则执行器名）与 `agent/tools/skill.rs`（列/读/分册）调用。

### `src/agent/repeat_guard.rs`
- 职责：任务线的重复失败保护。只读结构化信号（工具名、规范化参数键、错误类别、重复/僵持次数），不读提示词或工具输出正文做关键词匹配；达到阈值后经既有 `OutcomeAction::stop`/`CompletionCallAction::Stop` 走 `rig_loop` 的 `Ev::Replace` 收口路径，不设硬轮次上限，也不新增任务状态。
- 关键类型/函数/常量：`REPEAT_FAILURE_STOP = "rumi-task-repeat-failure"`；`FAILURE_LIMIT = 3`（同调用/同错误类别阈值）；`NO_PROGRESS_TURNS = 3`（连续无新结果轮数）；`SUMMARY_MAX_CHARS = 600`；`BrakeReason`（同调用重复／同错误类别连续失败／连续多轮无进展）、`BrakeRecord`、`RepeatFailureState`（按 job 记录刹车状态）、`RepeatFailureHook`（实现 `AgentHook`：`on_completion_call`/`on_outcome`/`on_tool_outcome`）。
- 上下游：依赖 `rig_agent` 的 hook 类型与标准库；由 `agent/rig_loop.rs`（状态、挂 `RepeatFailureHook`）接入，收口回执由 `rig_loop` 统一组装。

### `src/agent/task_thread.rs`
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
| `log/t-archive/<原名>.gz` | 轮转归档：gzip，重名加 `.1/.2…`；超 archive 线删最老 | `enforce_turn_log_cap` / `archive_turn_file` |
| `memory/checkpoints/<key>.json` | 压缩检查点 JSON（v2：version/history_key/head_id/covered_id/covered_ts/summary/updated_at_ms）；键 room／dm-a-b／task-<id>／bg-<job> | rig_memory.rs |
| `mcp.json` | Hub 会话 MCP 配置（`mcpServers`/`servers`），≤1MiB，按字节缓存快照 | rig_rmcp.rs；路径定义 client/device.rs |
| `log/mcp/mcp-<server>.log` | stdio MCP 子进程 stderr 追加写；打不开降级 null | rig_rmcp.rs |
| `hist.json` | 可见聊天历史，**只读不重写**（压缩只改发给模型的上下文） | rig_memory.rs |

### 关键数值实测
- `SPILL_BYTES = 256 * 1024`（archive.rs）；`SPILL_KEEP = 2048`；事件每 32 条 flush；index/chat 摘要 80 字符（`one_line`）。
- 轮转阈值默认：`DEFAULT_TURN_LOG_ACTIVE_MAX_BYTES = 50 * 1024 * 1024`（50MiB，model_gateway.rs）、`DEFAULT_TURN_LOG_ARCHIVE_MAX_BYTES = 200 * 1024 * 1024`（200MiB）；llm.rs 组装 `TurnLogCap` 执行；本轮文件不归档（`keep_active`）。
- 记忆预算默认（model_gateway.rs）：窗口 128_000、预留 16_384、近期保留 20_000、首部保留 4_000、软触发线 1_000_000（默认等于关闭）；`CHECKPOINT_VERSION = 2`（rig_memory.rs）；`IMAGE_TOKENS = 1_200`；宽字符 1 字 1 token、其余 4 字符 1 token。
- 追问：`TEXT_MAX_CHARS = 6_000`（followup.rs）；`INJECTED_ACTION = "followup_injected"`；里程碑截断 60 字符（rig_inbox.rs）。
- 任务线：`RESULT_CLIP = 6_000`（task_thread.rs）、`TOOL_BATCH = 12`、键前缀 `task-`/`bg-`。
- MCP：连接/列工具默认超时各 5000ms（rig_rmcp.rs）；mcp.json 上限 1MiB；提及调用超时 40s；工具名 ≤64 字符（sanitize_name，截断）、冲突后缀 `_1.._999`（unique_name，循环）。
- 规则笔记：`SUMMARY_MAX_CHARS = 80`（frontmatter summary 截句）；目录条目缺手写 `summary:` 时退回正文首句按 `FALLBACK_SUMMARY_MAX_CHARS = 55` 截句（给开场 8KiB 预算里的 task lane 工具指引腾位）；Full 模式全文注入不受旧上限；5KB 软告警／32KB 硬拒在 agent/tools/note.rs（旧 `R-` 规则与 `P-` 项目软线同为 5KB）；`Archive-` 不在内建注入表（配置可列前缀决定本机口径，缺省 `Rule-` 全文＋`A-` 目录）。
- shell 超时：默认 60s、上限 600s（shell_timeout.rs）；0 或 max<default 回默认。
