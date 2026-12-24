# 02 · Agent 运行时（模型网关、rig 循环、归档与记忆）

本册覆盖 `src/agent/` 运行时全部 18 个文件：回合入口 llm、模型网关、rig 循环与钩子、通道闸门与重复失败保护、归档、记忆压缩、追问注入、MCP 装载、规则笔记、技能发现与任务线程。
本组覆盖 rumi agent 运行时的四个核心文件。`llm.rs` 是回合统一入口：Hub 派下来的每一轮（chat/foreground/task/workspace/continue 等 kind）都从这里选择传输——配置了 `llm.json` 网关就走 `run_gateway_turn`（单次 HTTP 或 rig 循环），否则拉起 headless `llm --stdio` 子进程走 JSON-RPC；两条路都统一产出 `Ev` 事件流回给 Hub。`model_gateway.rs` 负责网关配置（`ChatConfig`，含上下文窗口/压缩/日志限额）、OpenAI 兼容 HTTP 直连传输和失败诊断（HttpRecord、公网 IP 探测、私网代理提示）。`rig_loop.rs` 是 rig 多轮工具循环：装配 preamble、工具面（两级 MCP 加载）、历史与压缩，驱动 `AgentBuilder` 流式执行，处理上下文溢出重试、未知工具纠正与建卡转交（handoff）收口。`session_route.rs` 是会话线的首轮路由与中途出口：会话第一轮先做一次短分类（reply/inline/handoff），判成 handoff 就当轮建卡或续办到在办卡并回执。`rig_hook.rs` 实现 `AgentHook` 拦截点（completion 前/派发/结果/推理 delta），把 rig 内部事件翻译成 `Ev` 与轮次日志，并在 handoff 批次完成时停止循环。

### `src/agent/llm.rs`（4463 行）
- 读取深度：全文读取（1–4241 行）
- 职责：agent 回合入口与事件翻译层。选择模型网关或 headless JSON-RPC 子进程，把两路的原始事件统一折叠成 `Ev`（状态、增量、里程碑、工具回执、执行态、TurnStats）流回 Hub；管理 headless 引擎池、权限桥、工具桥与会话生命周期；另承载房间 @ 提及的结构化路由（`resolve_room_mention`）与会话模型单发（`SessionCompletion`）。
- 关键类型/函数/常量：
  - `Ev`（L32）：回合事件枚举——`Status/Delta/Replace/Milestone/SessionProgress/Activity/TurnStats/ToolEvent/ReviewReceipt/Execution/Trace`；`Trace` 只进运行日志不进房间。
  - `Opts`（L272）：回合参数——bin、command_only/command_args（外部执行器 argv）、cwd、prompt/images、kind、allow_tools、mcp_config、rec（归档）、source_device/role/job_id、history_key/peer、gateway_diag、task_id、duty、rules_scope、session_options（执行器清单声明的会话参数，原样并入并覆盖钉死模型）。
  - `TurnBudget::default()`（L93–100）：`request: 20s`（L96，session.create/send 的 RPC 预算）、`model: 86_400s`（L97）、`tool: 86_400s`（L98）——模型/工具等待实质不限时；`compact` kind 不触发 deadline（L2645 `std::future::pending`）。
  - `TurnClock`（L103）：按事件切分模型等待/工具等待相位，统计 model_calls/tool_calls/input_tokens/cache_read_tokens，产出 `timing` 报告与 `ExecutionState`。
  - `feed(acc, event, out)`（L367）：headless 事件 → `Ev` 的核心折叠器；处理 `assistant.turn_start/message_delta/message`、`tool.execution_start/complete`、`permission.requested/denied`、`session.error/idle` 等；带 toolRequests 的正文不作为终稿流式扇出。
  - `run`（L1763）/`resume`（L1771）/`run_side`（L1785）/`run_voice`（L1794）→ `drive_turn`（L1841）：`Entry::{Default,Side,Voice,Resume}` 决定引擎池 key；有网关配置走 `run_gateway_turn`（L2007）。旧 `RECEIPT_REVIEW`（receipt-review）入口已随验收链路移除。
  - `run_gateway_turn`（L2007）：按 `is_session_lane(kind)` 选 `model_routing.session/background` 覆盖 `config.model`；`enable_rig_loop` 时调 `rig_loop::run`，否则 `chat_completion_with_http` 单发；失败时 `probe_public_ip` + `store_gateway_diag`（`GatewayDiag` 回 Hub），`record_gateway_outcome` 写 result/error/timing 并执行 turn log 限额。
  - `SessionCompletion`（L775）/`SessionTransport`（L781）：会话模型单发，Rig（`OneShotGateway`）或 Direct（`DirectEndpoint`+key）二选一，整体 `tokio::time::timeout(self.timeout)`。
  - `resolve_room_mention`（L645）+ `request_room_mention_decision`（L689）：房间 @ 提及的 JSON 决定（write/reply/read/task），解析失败带 retry system 重试一次，两次失败即报错不执行。
  - `Engine`/`Rpc`（L2258/L2267）：headless 子进程与 Content-Length 帧 JSON-RPC。`Engine::spawn`（L2363）设 `TASK_ENV=1`、`process_group(0)`、`kill_on_drop`，启动 `ping` 预算 20s（L2450）；监视循环 200ms 检活（L2439）。`Rpc::call/write/pump/dispatch`；`answer`（L3098）响应 `permission.request`（按 `perm::Policy` 决定）、`hooks.invoke`（返回 `{}`）、`systemMessage.transform`；`tool.call` v2 协议显式拒绝（-32601）。
  - `Rpc::on_event`（L3125）：`permission.requested` → `session.permissions.handlePendingPermissionRequest`（20s 预算，L3160）；`external_tool.requested` → `tools::handle_event` 执行本地工具 → `session.tools.handlePendingToolCall`（20s，L3214）；任务建卡成功注入 `rumi.task_created` 事件。
  - `Engine::turn_session`（L2546）：preflight 权限校验 → `session.create`/`session.resume`（校验返回 sessionId 匹配，不匹配不另建）→ `session.send` → 事件循环（cancel/deadline/1s pulse/0.5s 追问轮询）；追问轮询按 `opts.source_job_id` 取 `followup::drain`，逐条 `session.send`（`mode:"immediate"`）插进本轮，见 `user.message` 回显匹配才发 `followup_injected` 确认，未确认的由 hub 轮末续跑；中止时 `session.abort`（2s，L2726）；chat/steer/compact 结束后 `session.delete`（2s，L2757）；超大终稿 `rec.spill_text` 落盘只回头尾+路径。
  - `pinned_worker_params`（L2914）：kind 为 `plain|workspace` 且 allow_tools 时读 `<cwd>/agent-models.json`（L2928，`HashMap<String,String>`），按 voice→`default`→`rumi` 顺序取模型 id 钉进 `params["model"]`；id 只允许 `[A-Za-z0-9-_./]`；`worker_params`（L2898）最后并入 `session_options` 覆盖。
  - `with_local_tools`（L2958）：会话参数 `requestPermission:true`、`streaming:true`、`hooks:true`、`infiniteSessions.enabled:false`；非 native 工具时 `availableTools` 只广告 `custom:<name>` 放行名单。
  - 常量：`STARTUP_FAILED = "llm 未就绪，任务未发送："`（L29）；`EXECUTION_TOOLS_REQUIRED = "RUMI_EXECUTION_TOOLS_REQUIRED：目标执行席位未开启工具能力"`（L1693–1694）；`ACT_W = 32`（L1561，公开动作显示宽度）；帧缓冲上限 `8 * 1024 * 1024`（L3326）；stderr tail 800/600 字节（L3369）。
  - 展示卫生：`secretish`（L1618，sk-/ghp_/token= 等）、`safe_report_path`（≤96 字符、禁绝对路径/`..`/隐藏目录）、`safe_tool_name`（≤96 ASCII）、display label ≤24 字符、keyword ≤32 显示宽。
  - 引擎池：`pool()`/`key_lock()`（L2167/L2172），key = bin+full/chat+mcp 指纹（`bin_key`），voice 加仓库身份（`repo_policy::voice_engine_anchor`：同仓主 checkout 与全部 worktree 共用一个热进程，进程锚定主 checkout，会话目录由 `session.create` 的 `workingDirectory` 逐会话下发；非仓库目录回落原 cwd），command_args 再加 argv 哈希；`resolve_spawn_bin`（L3407）PATH→缓存→登录 shell→常见安装目录逐级找 llm 可执行文件；`RUMI_LLM_BIN` 可覆盖。
- 上下游：use `model_gateway`（ChatConfig/chat_completion_with_http/HttpRecord/probe_public_ip 等）、`rig_loop::OneShotGateway`、`rig_rmcp::MentionTools`、`rig_hook::{tool_action_name,tool_event_target}`、`tools::{task_read,handle_event,advertised_for}`、`archive::Rec`、`security::perm`、`prompts::{system,duty,task}`、`rumi_core::protocol`。调用方为 Hub 的 jobs/dispatch（run/resume/run_side/run_voice）与会话路由（SessionCompletion/resolve_room_mention）；`warm`（L1655）预热引擎。

### `src/agent/model_gateway.rs`（1210 行）
- 读取深度：全文读取（1–1142 行）
- 职责：网关配置与 OpenAI 兼容 HTTP 传输。定义 `ChatConfig`（llm.json + rumi.config.json runtime 节覆盖）、上下文/压缩/日志限额默认值、带审计记录的请求（HttpRecord：DNS、源 IP、request-id、失败正文预览）、失败原因提取与公网 IP 探测缓存。
- 关键类型/函数/常量：
  - `ChatConfig`（L93）：url/model/model_routing/key_file/enable_thinking/enable_rig_loop/context_window_tokens/reserve_tokens/keep_recent_tokens/compact_at_tokens/keep_head_tokens/history_trim_at_tokens/tool_result_head_chars/rule_notes_*（preamble_max_chars、mode、section_lead、scope）/timeout_ms/turn_log_*_max_bytes/failure_public_ip_probe_url/shell_timeout_secs(+max)/card_goal_max_chars；`deny_unknown_fields`。`Default`（L343）：url = `https://llm-gw.maxiot-inc.com/v1/chat/completions`（L346）、model = `sh-Qwen3.8-Flash-Next-FP8`（L347）、key_file = `~/.rumi/llm.key`、enable_thinking/enable_rig_loop 均 false。
  - `ModelRouting`（L149）：仅 `session`/`background` 两 lane（`classifier_shadow` 已退役只作兼容占位）；`validate` 拒空白/控制字符。
  - 限额常量：`DEFAULT_GATEWAY_TIMEOUT_MS = 120_000`（L177）；`DEFAULT_CONTEXT_WINDOW_TOKENS = 128_000`（L178）；`DEFAULT_RESERVE_TOKENS = 16_384`（L179）；`DEFAULT_KEEP_RECENT_TOKENS = 20_000`（L180）；`DEFAULT_KEEP_HEAD_TOKENS = 4_000`（L183，压缩保留开头原文）；`DEFAULT_COMPACT_AT_TOKENS = 1_000_000`（L199，软压缩线实质关闭，注释记录旧值 48_000 被 410 次实测推翻）；`DEFAULT_HISTORY_TRIM_AT_TOKENS = 48_000`（L201，回合内工具输出压缩线）；`DEFAULT_TOOL_RESULT_HEAD_CHARS = 512`（L203，压短后保留的开头字符数）；`DEFAULT_TURN_LOG_ACTIVE_MAX_BYTES = 50MiB`（L190）；`DEFAULT_TURN_LOG_ARCHIVE_MAX_BYTES = 200MiB`（L191）；`DEFAULT_FAILURE_PUBLIC_IP_PROBE_URL = "https://api64.ipify.org"`（L192，test 下为空）；`GATEWAY_NO_PROXY = true`（L193，全局禁代理）；`DEFAULT_RULE_NOTES_PREAMBLE_MAX_CHARS = 5_600`（L269）；`DEFAULT_RULE_NOTES_PREAMBLE_MODE = "full"`（L271）；`DEFAULT_RULE_NOTES_SECTION_LEAD_MAX_CHARS = 0`（L276，只出章节标题）。
  - `gateway_timeout`（L389）：timeout_ms 必须在 `100..=120_000`（L394），turn log 限额必须 >0。
  - `config_from(data)`（L371）：读 `data/llm.json`（`crate::config::RUNTIME.1`），不存在返回 None（走 headless）；`runtime_with_legacy` 用 rumi.config.json 的 runtime 节覆盖旧字段。
  - 传输：`chat_completion`（L404）/`chat_completion_with_http`（L415）→ `request_completion` → `prepare_direct_endpoint`（L529，仅 HTTPS 或本机 HTTP、禁内嵌账密、model 非空）→ `send_completion`（L580）：`stream:false, temperature:0, chat_template_kwargs.enable_thinking`，bearer key，每 chunk 独立 timeout；`CompletionBody` 请求上限 `MAX_COMPLETION_REQUEST_BYTES = 128KiB`（L442），`CompletionResponse` 响应累计上限 `MAX_COMPLETION_RESPONSE_BYTES = 16KiB`（L443，超限 `ResponseTooLarge`）。
  - `DirectEndpoint`（L501）：预解析 url/timeout/http 记录，供 `SessionCompletion` 复用连接配置每次读当前 key。
  - 诊断：`ModelError`（L18，GatewayTimedOut 带 phase=connect/first_byte/body 与耗时）、`HttpRecord`（L48）、`HTTP_FAILURE_BODY_PREVIEW_BYTES = 2KiB`（L32）、`response_request_id`（request-id/x-request-id/x-amzn-requestid/x-amz-request-id）、`resolve_dns_ips`/`resolve_source_ip_for_remote`（UDP connect 探源 IP）、`redact_host`（IP 尾段/域名中段打码）。
  - 失败原因与探测：`extract_failure_reason`（L823，JSON message/error/msg/reason/detail 递归）、`clip_reason`；`UNKNOWN_PUBLIC_IP = "未知"`（L811）、`DEFAULT_FAILURE_PUBLIC_IP_PROBE_TIMEOUT = 2s`（L812）、`DEFAULT_FAILURE_PUBLIC_IP_PROBE_CACHE = 600s`（L813）、`GATEWAY_REASON_HUB_CHARS = 200`（L814）、`GATEWAY_REASON_USER_CHARS = 80`（L815）；`probe_public_ip`（L873）带缓存。
  - `gateway_hint`（L236）+ `bypass_cidr`（L212）：私网网关（10/8、172.16/12、192.168/16、100.64/10、loopback）5xx 时给出加代理 Bypass 的可执行修法。
- 上下游：被 `llm.rs`（config_from/chat_completion_with_http/诊断）、`rig_loop.rs`（ChatConfig/gateway_hint）、`rig_memory`（MemorySettings::from_config）、`prompts::system`（rule_notes_opts）、`ledger::task`（card_goal_max_chars 同源）使用；依赖 `crate::config::{runtime_with_legacy,llm_key}`、reqwest（共享 no-proxy Client，`gateway_client` L195）。

## 本组要点 · 02a（供主文档）

**模型配置数据路径**
- 网关配置：`<data_dir>/llm.json`（`model_gateway::config_from`），rumi.config.json 的 `runtime` 节覆盖同名字段；不存在 llm.json ⇒ 走 headless 子进程路线。密钥：`config.key_file`（默认 `~/.rumi/llm.key`），经 `crate::config::llm_key` 每次请求现读。
- 默认供应商：`https://llm-gw.maxiot-inc.com/v1/chat/completions` + `sh-Qwen3.8-Flash-Next-FP8`（ChatConfig::Default）；OpenAI 兼容协议，`model_routing.{session,background}` 按 lane 换模型；rig 路线把 url 剥去 `/chat/completions` 作 base_url。
- 执行器钉模型：`<opts.cwd>/agent-models.json`（`{voice: model_id}`，取 voice→default→rumi），仅 plain/workspace 且 allow_tools；`Opts.session_options`（执行器清单）最后覆盖含 model。
- 历史：任务线程走 `task_thread::load_turns`，会话走 `<data_dir>/hist.json`（history_key=room 或 DM 对）；压缩检查点在 `rig_memory::checkpoint_dir`。

**一轮对话调用链（函数名级）**
- 网关+rig（主路径）：Hub jobs → `llm::run/resume/run_voice` → `drive_turn` → `gateway_config_for`（config_from）→ `run_gateway_turn`（选 model_routing lane）→ `rig_loop::run` → `ToolFace::prepare` + `system_prompt` + `plan_context`/`compact_with_gateway` → `AgentBuilder…add_hook(InboxHook, ObservabilityHook).build()` → `agent.prompt().max_turns().run_channel()` → rig OpenAI provider HTTP（流式 SSE）→ hook 拦截点 `on_completion_call/on_dispatch/on_outcome/on_reasoning_delta` 发 `Ev` → mpsc `tx` 回 Hub（房间/任务事件）；工具调用经 `tools::advertised_rig_for_session`/`rig_rmcp` 的 DynamicTool 就地执行；终稿 `final_text` → `Ev::Replace` → `record_gateway_outcome` 写归档与限额。
- 网关单发（enable_rig_loop=false）：`run_gateway_turn` → `chat_completion_with_http` → `send_completion`（stream:false）→ `normalize_reply` → `Ev::Replace`。
- headless 路线（无 llm.json）：`drive_turn` → `engine_for_key`（引擎池）→ `Engine::spawn`（llm --stdio, ping 20s）→ `Engine::turn_session` → RPC `session.create`/`session.send` → `Rpc::pump/dispatch/on_event`（权限桥 `session.permissions.handlePendingPermissionRequest`、工具桥 `tools::handle_event`→`session.tools.handlePendingToolCall`，各 20s）→ `feed` 折叠 → `Ev` 回 Hub；收口 `session.abort/delete`（各 2s）。

**关键限额实测（常量原值）**
- 网关：timeout 120_000ms（合法域 100–120_000）；请求体 ≤128KiB、响应 ≤16KiB、失败正文预览 2KiB；失败原因 Hub 200 字符/用户 80 字符；公网 IP 探测 2s 超时、600s 缓存；全程 no_proxy。
- 上下文：窗口 128_000 tok，回复预留 16_384，压缩保尾 20_000、保头 4_000；软压缩线 1_000_000（≈关闭，仅按窗口余量压）；单发 max_tokens 4096、temperature 0。
- rig 循环：会话线（`chat`｜`foreground`）第一轮先过首轮路由（`session_route::classify` 三选一：reply／inline／handoff；handoff 不进对话循环，当轮建卡或续办到在办卡并回执；分类超时/失败按 inline 走原路）。中途出口两处：会话轮里模型建卡／续办成功即当轮停（`HANDOFF_STOP`）；会话轮里点了会话线未授权的工具（`tool_exists_in_system` 为真但本线 `policy.allow` 为假）也当轮建卡交接。原 20 轮／300s 硬预算与超限收口（先转后台，回用户那句由一次短推理生成）保留作路由漏网的兜底；卡收尾唤醒来源会话的回执轮（`opts.card_wake`）不走首轮路由。任务线 max_turns=usize::MAX（无硬轮次/总时长刹车；有 `repeat_guard` 结构化重复失败保护：同调用/同错误类别 3 次或连续 3 轮无新结果经现有 `Ev::Replace` 收口）；MCP ≥8 个工具才延迟装载；同一条未知工具反馈只重试一次。回合内历史超过 min(`history_trim_at_tokens` 默认 48_000, `compact_at_tokens`) 时 `ContextBudgetHook` 把早先工具输出压成「开头 `tool_result_head_chars` 默认 512 字＋原长度」（只改工具结果、不删消息、不调模型），尾部 `keep_recent_tokens` 原样保留（单条超预算的最后一条也压缩，防几 MB 工具输出撑爆窗口），落 `rig.context` 事件；配置每轮重读，改完下一条消息生效。
- headless：session.create/send RPC 20s；模型/工具等待各 86_400s；abort/delete/权限与工具桥回传 2s/20s；帧 ≤8MiB。
- 日志与展示：turn log 活跃 50MiB/归档 200MiB；规则注入 preamble ≤5_600 字符（full 模式、章节首句 0）；hook 失败原因 240/工具失败 300/目标 80 字符；思考 delta 400ms 节流、摘录 60 字；session progress ≤160 字符。

---

本文件按当前源码全文重读 `src/agent/rig_loop.rs` 与 `src/agent/rig_hook.rs`，替换旧文档中这两个文件的条目。rig_loop 是 Rig agent 的执行驱动：一次性补全、主循环（上下文规划/压缩、工具面两级加载、前台预算、cancel/handoff/溢出重试）；rig_hook 是挂在循环上的可观测性钩子：轮次日志、房间事件、handoff 批次收口。

### `src/agent/session_route.rs`（404 行）
- 读取深度：全文读取（1–404 行）。
- 职责：会话线首轮路由与中途出口的判定与交接。会话（`Lane::Session`，chat／foreground）第一轮先做一次短分类，三选一：`reply` 问句／咨询／确认；`inline` 只读查证、清点、核对，当轮就地办完；`handoff` 要改代码、一轮做不完或会话线权限不够。分类过程不外露：reply/inline 照旧进对话循环，只在开场末尾补一句去向；handoff 不进循环，直接按当前会话轮建卡（已有在办卡就续办到那张）并回一句回执。分类超时、失败或解析不出都按 inline 走原路。
- 关键类型/函数/常量：`Route`（Reply/Inline/Handoff）；`Decision { route, continue_task }`；`OpenCard { id, status, title }`；`Handoff`（Created/Continued，`reply()` 给回给用户的那句）；常量 `ROUTE_SECS = 15`（短分类时限，超时即走原路）、`PROMPT_MAX_CHARS = 800`、`RECENT_TURNS = 6`、`RECENT_TURN_MAX_CHARS = 240`、`OPEN_CARDS = 20`、`OPEN_CARD_TITLE_MAX_CHARS = 60`、`HANDOFF_CREATED_REPLY`／`HANDOFF_CONTINUED_REPLY`（不含任务／卡／预算这类内部说法）；`ROUTE_SYSTEM`（三选一与续办给 `continue` 卡号的决策提示）。
  - `open_cards(data)`：读 `ledger::task::list_open` 前 `OPEN_CARDS` 张在办卡快照（无数据目录时给空表）。
  - `route_messages(prompt, recent, open)`：分类请求体＝`ROUTE_SYSTEM` + 在办卡清单 + 最近 `RECENT_TURNS` 条对话（单条裁字）+ 「用户这句话」。
  - `parse_route(reply)`：取首个 JSON 对象，认 `route` 三选一（大小写不敏感）与可选 `continue`/`continue_task`/`task_id`；非法值返回 None。
  - `classify(config, prompt, recent, open)`：一次非流式短模型调用（`model_gateway::chat_completion`），超时／失败／解析不出返回 None。
  - `handoff(prompt, asker, origin, decision, open)`：分类点名的在办卡仍在办（或无在办卡表可用）→ `tools::task::session_handoff_continue` 续办那张（失败回落新建）；否则 `tools::task::session_handoff_create` 按当前会话轮建卡。
  - `route_note(route)`：判成 reply/inline 时补在开场末尾的「【首轮去向】」一句（含中途出口提醒），handoff 给空串。
- 测试：三选一与 `continue` 卡号解析、非法回话拒绝、分类请求体内容与截断、`route_note` 分档、回执不含内部说法、续办到在办卡不新建第二张（`hub_dispatch` 只收到 `Continue`）、在办卡不再在办时回落新建、无续办目标时新建。
- 上下游：依赖 `rig_memory::HistoryTurn`、`model_gateway::ChatConfig`/`chat_completion`、`ledger::task::{list_open, TaskOrigin}`、`tools::task::{session_handoff_create, session_handoff_continue}`。被 `rig_loop::run`（首轮分类与两处中途出口）与 `prompts::system`（`SESSION_EXIT` 注释互引）使用。

### `src/agent/rig_loop.rs`（2545 行）
- 读取深度：全文读取（1–2545 行）。
- 职责：Rig 执行循环的唯一入口。对外提供极短一次性补全（`complete_once`）与主执行 `run()`：组装模型客户端、权限与 MCP 工具面、历史/checkpoint 上下文，流式驱动 agent 并处理压缩重试、未知工具纠正、交互线预算、cancel 与会话级 handoff/yield 收口。任务线不设硬轮次上限，另由 `repeat_guard` 做基于结构化数据（工具名＋规范化参数键／错误类别／重复次数）的重复失败保护，达阈值经既有 `Ev::Replace` 收口。
- 关键类型/函数/常量（按功能块）：
  - 预算常量：`RIG_MAX_TURNS = usize::MAX`（rig API 要 usize，任务线不设轮次上限）；`SESSION_MAX_TURNS = 20`；`SESSION_MAX_SECS = 300`；`SESSION_BUDGET_SHORT_REPLY_SECS = 20`（收口短推理自己的时限）；`SESSION_BUDGET_BANNED`（短推理回话命中内部说法即算不可用）；`SESSION_BUDGET_FALLBACK`（短推理不可用时的自然兜底文案）——交互线 job 互斥，只给交互线加硬预算，任务线不受影响；`session_turn_budget`（由 `Lane::for_turn` 判交互线，`chat` 与 `foreground` 同样生效，任务线无硬预算）；`DEFER_MCP_TOOLS_MIN = 8`（L474，任务／cron lane 的 MCP 工具数达 8 才转两级加载：常驻 rumi 核心工具，MCP 只列名字，小规模安装不付首调往返；会话 lane 不折叠）。
  - 请求辅助：`chat_additional_params`（L42，`chat_template_kwargs.enable_thinking`）；`failure_message`（L51，5xx 追加私网/代理诊断，上下文压缩失败/超窗时追加具体原因）；`context_failure_hint`（L67，压缩失败 → 超窗 → 模型溢出错误三档原因提示，均未命中不猜）；`is_gateway_5xx`（L97，按短语 Service Unavailable/Bad Gateway/Gateway Timeout 或 `status `/`HTTP ` 后跟 500/502/503/504 的字面状态码判定，不猜语义）。
  - 一次性补全：`complete_once`（L83）；`OneShotGateway`（L94：`load` L100 读密钥与 base_url；`complete` L107 默认 max_tokens=4096（L113）；`complete_limited` L116，temperature 0.0（L131），HTTP≥400 报状态码否则报 Rig 错误码，error/aborted 视为未完成）；`one_shot_text`（L148，拼接 Text 块、拒 ToolCall、`final_text` 清洗，空文本报错）。旧 `complete_short`（短推理补全）已移除。
  - 主循环 `run()`（L165–420）：发 Status/Execution(Running) → `llm_key` + `base_url_from_chat_url` 建 OpenAI 客户端 → `Lane::for_turn` 定权限线、加载会话 MCP（`allow_tools=false` 不装，L189）并吐 MCP 警告 → 历史来源三分支：任务线 `task_thread::load_turns`、房间 `hist.json` 的 `load_turns`、否则空 → `RigInbox::for_job` + `TurnInboxGuard` 接执行途中追问 → `ToolFace` 组装工具面。外层 loop 每轮：`prepare()` 编码工具预算 → `system_prompt` + SESSION_PROGRESS（仅 hub chat）+ deferred 工具名单块 → 交互线建 `HandoffBatch` → AgentBuilder 挂 `InboxHook`、`ObservabilityHook`、`ContextBudgetHook`，任务线另挂 `RepeatFailureHook` → `plan_context`（惰性加载 checkpoint）→ 需要则 `compact_with_gateway` 压缩（STOPPED 直接返回；失败记下 `compact_error` 供失败回执给出原因）→ 追加 inbox 追问与重试反馈 → `log_memory` → 交互线（`chat`｜`foreground`）限 `SESSION_MAX_TURNS=20`＋`SESSION_MAX_SECS=300`，超限（含 `MaxTurns`）走 `Ev::Replace`：`session_budget_reply` 先经 `session_budget_takeover` 用 `tools::task::session_handoff_create` 按本轮来源会话自动建卡转后台（无来源会话、未授权或建卡失败则 `handed_off=false`，文案回落 `session_budget_message`），再由 `session_budget_short_reply` 发一次非流式短推理（用户问题＋本轮进展＋后续去向）生成回给用户的那句；超时、失败或带内部说法回落固定文案；任务线 `RIG_MAX_TURNS=usize::MAX` 不限；`run_channel()` 流式驱动（事件 feed 丢弃防背压），select cancel → `STOPPED`。成功：`final_text` 非空则 `Ev::Replace` 返回；失败：`local_session_stop` 识别 Handoff（回执也走 `session_budget_short_reply`，不可用回落 `user_problem_ack`）或 Yield（「已转任务」回执），`repeat_failure_receipt` 识别任务线重复失败停止原因并按结构化记录输出「已有结论／缺什么・阻塞项／换哪条通道」作为正常收口；首次上下文溢出置 overflowed 重试；`UnknownToolCall` 走 `ToolFace::correct_unknown` 激活或反馈，同一反馈重复投递即报错退出。
  - 会话收口：`SessionStop`（Handoff/Yield）；`local_session_stop`（只认 `PromptError::Cancelled` 且 reason 恰为 `HANDOFF_STOP` 或 `YIELD_STOP_PREFIX`+合法卡号，嵌入文本不算）；任务线重复失败收口由 `repeat_guard::receipt` 识别 `REPEAT_FAILURE_STOP`，只读结构化记录，不做文本匹配。
  - 首轮路由与中途出口（会话线）：`session_origin`（`Lane::Session` + `handoff_allowed` + `!opts.card_wake` 时的 `session_task_origin`）→ 开场前 `session_route::classify`：判 handoff 经 `session_route_handoff` 当轮建卡／续办并 `Ev::Replace` 回执直接返回（不进对话循环）；判 reply/inline 把 `session_route::route_note` 补在开场末尾。中途出口：会话轮里 `PromptError::UnknownToolCall` 指向的工具 `tool_exists_in_system` 为真但本线权限不给（`perm::load(..).allow` 为假）→ 同一出口当轮建卡交接；模型自己调 `rumi_task` 建卡／续办成功由 `HandoffBatch` 收口（既有）。`session_route_handoff` 统一出口：建卡失败只记日志返回 None，回落原路。
  - 工具面：`compose_tools_blob`（L445，按真实下发 schema 序列化含 MCP——旧实现少算约 100KB≈27K token 导致压缩阈值永远达不到）；`ToolFace`（L477，core/mcp/active/prepared）；`PreparedToolFace`（L484，active_mcp/deferred_block/deferred_count/budget）；`ToolBudget`（L491，tokens/chars）；`ToolCorrection`（L496，Activated/Feedback）；`ToolFace::new`（L502，Session 线或 MCP<8 全量激活）；`prepare`（L517，缓存编码结果，deferred 名单排序进提示块）；`correct_unknown`（MCP 未激活则按服务器前缀 `mcp_<server>_` 把同组按需工具一次全部激活再重跑，不逐个吃 unknown 往返；调用名是旧名／裸名且工具已装载时回 `renamed_tool_feedback` 给规范名，不误报不可用；本地工具按 missing/denied/unavailable 三种反馈，权限只对已知本地工具查）；`mcp_server_prefix`（MCP 工具名→服务器归组前缀）；`canonical_mcp_name`（L588，调用名→已装载 MCP 工具名：先精确，再按 `_<名>` 后缀唯一命中认旧裸名，本机工具同名时不认）。
  - URL：`base_url_from_chat_url`（L606，必须指向 `/chat/completions`，拒内嵌用户名密码，去 query/fragment）；`trim_trailing_slash`（L622）。
  - 测试（L633–1400）：one_shot 文本借用与拼接、工具预算编码投影、两级加载与纠正策略、本地 SSE 假网关干跑（请求数/重试数/工具完成数预算表）、流式推理实时状态、handoff 批次（多卡合批、失败/复用/等待交付/读结果不吞、超大输出不分页、create 期间追问不丢）、session_stop 拒嵌入标记、开场 duty/规则块顺序与 scope 收窄。
- 上下游：依赖 `rig_agent`/`rig_core`（外部 crate）、`super::inbox`/`rig_inbox`（追问）、`rig_memory`（plan_context/compact/checkpoint/溢出判定）、`rig_hook`（ObservabilityHook/HandoffBatch/HANDOFF_STOP）、`repeat_guard`（任务线重复失败保护）、`rig_rmcp`（MCP 装载）、`model_gateway::ChatConfig`、`tools::advertised_rig_for_session`/`tools::task::session_handoff_create`、`task_thread`、`prompts::system/runtime`、`security::perm`、`presentation::final_text`、`ledger::task`（session_handoff_reply/safe）、`followup::YIELD_STOP_PREFIX`、`rumi_core::protocol::{ExecutionState, STOPPED}`。被 `src/agent/llm.rs` 使用（L2042 调 run；L782/803 用 OneShotGateway）。旧 `rig_hook` 调 `complete_short` 生成思考短语已随短推理补全移除。

### `src/agent/rig_hook.rs`（1180 行）
- 读取深度：全文读取（1–1065 行，分三段：1–529、530–1000、1000–1065）。
- 职责：Rig 循环的可观测性钩子（`AgentHook` 实现）：把 completion/tool 的派发与结果转成房间事件（Ev）和轮次日志（Rec），维护 handoff 批次决定是否在下一次模型调用前停住会话，为交互会话生成流式思考短语。
- 关键类型/函数/常量（按功能块）：
  - 常量：`HANDOFF_STOP = "rumi-session-handoff"`（L31，会话收口的 Cancelled reason）；`LOG_REASON_MAX_CHARS = 240`（L34，轮次日志失败原因字符上限，已脱敏）；`TOOL_TARGET_MAX_CHARS = 80`（L36，事件目标摘要上限，低于 ledger 的 96 字符校验）；`TOOL_FAILURE_LOG_MAX_CHARS = 300`（L307，失败报错进日志的字符上限）。旧 `SHORT_ACTION_SYSTEM/TIMEOUT/MAX_TOKENS`（思考短语短推理）已移除。内联阈值：思考占位节流 400ms（L435）、推理摘录裁 60 字（L590）、session_progress 正文 ≤160 字符（L738）、thinking note 工具名最多列 3 个（L807）。
  - 状态类型：`Pending`/`PendingKind`（L43/L48，按 effect id 记起始时刻与 turn/字节数）；`HandoffBatch`（L60，ids/requested/needs_reply；`require_reply` L67——同批出现非 handoff-create 的工具结果就必须再给模型一轮回复，不吞失败/复用/等待）；`ObservabilityHook`（L72，tx/rec/handoff/session_progress/pending/inflight_tools/reasoning_emit；`new` L84、`log_event` L101、`log_section` L108、`emit` L115）。旧 `ReasoningProgress`（短语 generation 序号）已随短推理链路移除。
  - AgentHook 实现（L134）：
    - `on_completion_call`（L121）：handoff 已请求且无需回复 → 排序去重 ids 后 `Stop(HANDOFF_STOP)`，否则重置批次；记 `rig.completion prepare`（prompt/history 编码字节数）。
    - `on_dispatch`（L155）：Completion 记 pending + `rig.completion start` + 「正在思考中」+ Running；ToolCall 记 pending/inflight + `rig.tool start` + 「正在{工具显示名}」+ `ToolWait`。
    - `on_outcome`（L217）：工具结果——判失败（outcome err 或 result.is_error）、`tool_output_text` 惰性渲染、task 工具 create 动作提取 `created_id`；handoff 候选（created_id + `handoff_request`）入批次，非候选 `require_reply`；日志记字节数/耗时/成败，图片只记 media_type+字节数（base64 不进日志），失败附脱敏报错、arg_keys（不含参数值）、`failure_sig` 与 action；发 `Ev::ToolEvent`（create 目标改写为 `create <id>`）；按剩余 inflight 工具恢复状态。Completion 结果——hub chat 且 turn>1 时提取 `session_progress` 发 `Ev::SessionProgress`；usage/thinking_note 记 `rig_completion` section（只落 section 不再重复写 event，避免同 payload 每轮写两遍）；失败原因脱敏裁 240 字符。
    - `on_reasoning_delta`（L424）：仅交互会话（`session_progress` 为真；后台任务不往房间灌推理碎屑）吐流式思考；取累计推理最后一行裁 60 字，400ms 节流吐「正在思考中」占位。
  - 思考摘录：`reasoning_excerpt`（L588，取末行裁 60 字）。旧异步短推理短语链（`spawn_reasoning_phrase`/`drain_reasoning_phrases`/`short_action_phrase`/`sanitize_action_phrase`/`with_zhengzai_status`）已移除，思考阶段回到静态「正在思考中」占位。
  - 计量：`ByteCount`/`encoded_len`（L594/L607，serde_json 编码字节数而非文本字节）；`tool_output_text`（L617，纯文本借用 Cow::Borrowed，结构化 render）；`image_log`/`image_bytes`（L628/L647，base64 每 4 字符 3 字节扣补位）。旧 `ReviewOutput`/`review_receipt`（read/search 验收回执）已随验收链路移除。
  - 展示文案（pub(crate)，供 llm.rs 复用）：`tool_event_result`（L658，「完成/失败（Nms）」，最小 1ms）；`completion_status_text`（L667）；`tool_action_name`（L668，rumi_* 与 read/write/edit/search/shell 的中文动作名，search tree 特判「列出文件」在 on_outcome）；`tool_display_name`（L693，动作+安全工具名）；`tool_completion_status`（L722）；`session_progress`（L722，仅带工具调用的轮次取公开 prose，≤160 字符、无控制字符、脱敏视图无改写才放行）；`completion_thinking_note`（L751，推理/思路摘要 + 「第 N 轮推理 → 工具动作」头，写进行中任务步骤明细）；`format_thinking_body`（L824）。
  - 参数摘要：`tool_arg_keys`（L832，区分非对象/坏 JSON）；`tool_arg_action`（L841，action 裁 40 字符）；`tool_event_target`（L849，按工具取 path/pattern/command/action+id 等字段，脱敏、去控制字符、裁 80 字符）；`join_action_target`（L910）；`one_line_tool_name`/`normalized_tool_name`（L915/L919，取首行、按 `/`/`.` 取尾段小写）；`clip_chars`（L928，超限截断加 `…`）。
  - 测试（L938–1060）：context_budget 只压旧工具输出、压缩线跟随 `compact_at_tokens` 且不超上限、小历史不动、session_progress 只收短公开文本、推理摘录末行裁剪、编码字节计量、工具回执借用纯文本/保结构化渲染。
- 上下游：依赖 `rig_agent::agent`（AgentHook 各事件/动作）、`rig_core`（CompletionResponse/AssistantContent/ToolOutput）、`crate::agent::archive::Rec`（log/chat、log/jobs 归档写入）、`llm::Ev`、`model_gateway`、`tools::task`（is_task_tool/created_id/handoff_request）、`presentation::split_reasoning`、`security::log_redaction`（脱敏）、`health::failure_sig`、`rumi_core::protocol`。被 `src/agent/rig_loop.rs`（挂 hook、HANDOFF_STOP、HandoffBatch）、`src/agent/rig_inbox.rs`（HandoffBatch）、`src/agent/llm.rs`（L915–916 复用 tool_action_name/tool_event_target）使用。旧 `llm::{ReviewReceipt, ReviewTool}` 与 `rig_loop::complete_short` 依赖已随验收/短推理链路移除。

---

本组覆盖 `src/agent/` 中围绕 rig 执行循环的十一件支撑设施：`archive.rs` 负责全部执行留档（`log/chat` 聊天行、`log/jobs` 派发快照、`log/t` 轮次全文、`log/out` 大输出落盘、`log/index` 轮次索引），全部追加写、不重写整文件；`rig_memory.rs` 负责房间/私信历史回放与「方案 B」滚动压缩（首尾原文、中间摘要，检查点落 `memory/checkpoints`）；`rig_rmcp.rs` 负责 MCP 服务器装载（`mcp.json`、stdio/HTTP 双传输、工具白名单与命名消毒、stderr 落 `log/mcp/`）；`rule_notes.rs` 负责开场提示从磁盘现读 `R-` 规则笔记并按执行器 scope 注入；`skills.rs` 负责本机技能（`SKILL.md`）的发现、开场清单与按需读取；`task_thread.rs` 把任务卡快照＋任务日志重建成任务专属上下文线；`followup.rs`/`inbox.rs`/`rig_inbox.rs` 三件套实现执行途中追问注入与「让位」收口；`shell_timeout.rs` 只管单条 shell 命令超时；`mod.rs` 仅做模块接线。

### `src/agent/mod.rs`（20 行）
- 读取深度：全文读取（1–20 行）
- 职责：agent 模块声明与接线，无任何逻辑。首行注释定性：「Local worker, model and tool implementations; wiring only.」
- 关键类型/函数/常量：16 个子模块声明（L3–L18）。除 `mod rig_inbox;`（L9）与 `mod session_route;`（L17）为私有外全部 `pub(crate)`：archive、followup、inbox、llm、model_gateway、rig_hook、rig_loop、rig_memory、rig_rmcp、rule_notes、session_route、shell_timeout、skills、task_thread、tools。
- 上下游：被 `src/lib.rs`（crate 根）挂载；本组其余 9 个文件都由它声明。

### `src/agent/archive.rs`（1634 行）
- 读取深度：全文读取（1–1221 行，分 1–400、401–800、801–1221 三段读到 EOF）
- 职责：执行留档的唯一写入端。追加写、不走 JSON 整文件重写；对话进 `log/chat`，执行全文进 `log/t/<毫秒时间戳>-<id>`，派发快照进 `log/jobs`（执行历史而非活跃索引），大输出整段落盘 `log/out`，轮次索引 `log/index` 只追加一次。头注释明确：不改 `hist.json`；不归档流式 `*_delta`；prompt 事件只留哈希＋字节数＋头尾；回放读 index 尾巴再开单个文件，不扫目录。
- 关键类型/函数/常量：
  - `CHAT_LOG_PATH = "log/chat"`（L20）；`SPILL_BYTES: usize = 256 * 1024`（L35，单条输出超 256KiB 整段落盘）；`SPILL_KEEP: usize = 2048`（L36，摘要头尾各留 2048 字节）。
  - `Rec`（L22）：一轮的写入句柄，持 `Mutex<BufWriter<File>>`、`turn_path`、`out_dir`（`log/out`）、`spills` 计数、可选 relay 通道。`section()`（L98）写 `\n--- <name>\n` 分节；`event()`（L123）过滤 `*_delta`，对 `hook.start`/`user.message`/`system.message`/`model.message`/`messages_snapshot`/`*.messages_snapshot` 只存 `{type, rumi_prompt:{sha256, bytes, head, tail}}`（头尾各 `SPILL_KEEP`），其余超 `SPILL_BYTES` 的行写成 `{type, rumi_spilled}`；首次写事件补 `\n--- events\n` 节头；每 32 条 flush 一次（`n % 32 == 31`，L167）。`spill_text()`（L115）≤256KiB 原样返回（零拷贝），超线写 `log/out/<id>-<n>.txt` 并返回「头 2048＋省略提示（含路径）＋尾 2048」摘要（`spill()` L53）；写盘失败原样返回不丢信息。
  - `open_turn`（L175）/`open_turn_with_relay`（L179）：`safe_id`（仅 ASCII 字母数字与 `-`，L893）校验；持 `index_mu`＋`log/index.lock` 文件锁串行；同 id 复用首次时间戳与文件（`turn_ts_cache` 增量扫 index，L780–L865）；兼容旧路径 `log/t/<id>`；新文件名 `turn_name`＝`format!("{ts:020}-{id}")`（L273–275）；新文件写头行 `<stamp> <id> <asker> <one_line(text)>`；index 行格式 `<ts> <id> <asker> <one_line>`（`append_index` L756）。`one_line`（L897）去控制字符、80 字符截断加 `…`。
  - `keep()`（L245）：房间/私信里值得留的行（`Hist::Sys`、`TaskMerged`、`Msg`、`Prog` 且 phase 为 Done/Error）追加进 `log/chat`，行格式 `ts\tscope\tfrom\t转义text\n`（`append_chat` L694；`escape_into` L534 转义 `\\`→`\\\\`、tab→`\t`、换行→`\n`、回车→`\r`）。`read_room_chat_tail(dir, limit)`（L709）只取 `scope=="room"` 的尾部 limit 行，复用行缓冲，id 合成 `chat-<ts>-<slot>`。
  - `append_job_submission`（L277）：`log/jobs` 一行一快照，TSV 列序 `ts\tid\tfrom\trunner\tphase\ttask\tresult[\tparent][\tkind\tscope][\tsubmission_id]`（7–11 列，后段按需追加）；`jobs_mu` 按 `(文件长度, mtime)` 版本缓存 `JobSnapshots`，仅 `phase=="inflight"` 需要查重（同 id 同行内容不重复写）；外部改写后缓存失效重建。`read_job_lines`（L381）缺文件/坏行跳过；按 id 集合读取走流式 `read_selected_job_lines`（L407）。`parse_job_line`（L466）兼容旧 11 列（第 9 列为数字迭代号时 kind 列右移）；`job_fields`（L504）处理奇数反斜杠转义的 tab；`decode_log_field`（L542）只解 `\\ \t \n \r`，未知转义原样保留；`job_log_utf8`（L640）用 `std::str::from_utf8`。`JobLine`（L433）含 submission_id/ts/id/from/runner/phase/task/result/parent/kind/scope。
  - 轮转：`TurnLogCap { active_max_bytes, archive_max_bytes }`（L39）；`enforce_turn_log_cap`（L587）：`log/t` 总字节超 active 线→按文件名序把最老文件（跳过 `keep_active` 本轮）gzip 进 `log/t-archive/<原名>.gz`（重名加 `.1/.2…`，`archive_turn_file` L615）；`log/t-archive` 超 archive 线→删最老。目录不存在直接 Ok 不建目录。`turn_log_dir`（L575）从 `…/log/t/<file>` 反推 data 目录，限额端与写入端同目录。**阈值默认值不在本文件**：`DEFAULT_TURN_LOG_ACTIVE_MAX_BYTES = 50 * 1024 * 1024`（model_gateway.rs L190，50MiB）、`DEFAULT_TURN_LOG_ARCHIVE_MAX_BYTES = 200 * 1024 * 1024`（L191，200MiB），经 serde default（L313–319）进 `ChatConfig`，llm.rs L2042–2045 组装 `TurnLogCap` 后在网关收口时执行。
- 上下游：use `rumi_core::protocol::{now_ms, Hist, Phase, Scope}`、flate2（gzip）。调用方：`src/hub/history.rs`（keep/聊天尾读）、`src/hub/jobs.rs` 与 `src/hub/dispatch.rs`、`src/hub/mod.rs`（jobs 快照读写）、`src/ledger/run.rs`、`src/client/execution.rs`（open_turn）、`src/agent/llm.rs`（Rec、限额结算）；`rig_memory::log_memory` 往 `Rec.event` 写 `rig.memory` 事件。测试（L913–1221）覆盖转义往返、旧列兼容、inflight 去重、spill、delta 过滤、限额保活。

### `src/agent/channels.rs`（513 行）
- 读取深度：部分读取（模块头、契约/健康结构、公开闸门函数与测试段；其余未逐行）。
- 职责：外部通道能力约定与「不可用」闸门。声明单一来源是编译期内嵌的 `data/channels/capabilities.json`；健康状态由 `scripts/channel-probe.py` 探测后写 `~/.rumi/channel-health.json`（带 TTL）。调用侧在第一次就判定：通道被标注为 `down` 时返回「不可用 + 替代通道」，不调用该通道也不重试；AIDE 专属概念已移除，只保留通用通道闸门与链接规则。
- 关键类型/函数/常量：`CONTRACT_TEXT`（L21，`include_str!("../../data/channels/capabilities.json")`）；`Channel`/`ChannelMatch`/`Fallback`/`Health`/`Entry`（L37–L87）；`Health::parse`（L96）/`mark_down`（L117）解析健康文件并按 TTL 过期；`channel_for_tool`/`channel_for_mcp_server`/`channel_for_executor` 按契约做名到通道的匹配；`mcp_server_feedback`（L264）/`tool_feedback`（L278）/`executor_gate`（L286，不可用时直接报错，不建卡也不改派）/`preamble_block`（L302，注入开场提示的不可用替代说明）；`state_path`（L148）定位健康文件。
- 上下游：读 `~/.rumi/channel-health.json` 与编译期契约 JSON。调用方：`agent/rig_loop.rs`（L363 开场提示、L699 工具回执前闸门）、`agent/rig_rmcp.rs`（L449 MCP server 闸门）、`agent/tools/task.rs`（L575/L609 派单闸门）。

### `src/agent/followup.rs`（49 行）
- 读取深度：全文读取（1–49 行）
- 职责：追问收件箱——任务执行中 hub 按 job 投递追问，执行端取走插入同一轮：rig 循环在下一次模型调用前注入，headless 引擎（llm.rs `turn_session`）用 `session.send` 的 immediate 模式在工具→模型边界插话、见 `user.message` 回显才确认；只按 job id 归属，不跨任务、不进聊天。
- 关键类型/函数/常量：`INJECTED_ACTION = "followup_injected"`（L9，执行端回报「已插入」的动作名）；`TEXT_MAX_CHARS: usize = 6_000`（L44，只限注入模型上下文的追问长度，收件箱与续跑保留原文）。`Followup{id,text}`（L12）；静态 `INBOX: Inbox<Followup>`（L17）。`push`（L20）：空 job/空文本忽略；按 id 去重。`drain`（L34）/`clear`（L39，本轮结束丢弃残留，hub 另行续跑）。`message_text`（L47）委托 `prompts::runtime`。
- 上下游：use `super::inbox::Inbox`。调用方：`rig_inbox.rs`（drain/push/message_text）、`llm.rs`（headless drain/push/message_text）、`agent/rig_loop.rs`（push）、`hub/dispatch.rs`（push）、`client/runner.rs`、`inbox.rs` 的 Guard（clear）。

### `src/agent/inbox.rs`（70 行）
- 读取深度：全文读取（1–73 行）
- 职责：按 job 分桶的进程内收件箱原语与轮次守卫，为 followup 提供去重投递与自动清理。
- 关键类型/函数/常量：`Inbox<T>(LazyLock<Mutex<HashMap<String, Vec<T>>>>)`（L6）：`push`（L13）按调用方给的 `is_duplicate` 谓词去重后追加；`drain`（L26）整桶取走；`clear`（L30）整桶丢弃。`TurnInboxGuard<'a>(Option<&'a str>)`（L35）：Drop 时对非空 job id 调 `followup::clear`，保证一轮结束不残留追问与让位信号。无常量。
- 上下游：`pub(super)` 仅供 agent 模块内使用；被 `followup.rs`（静态 INBOX）与 `rig_inbox.rs`/`rig_loop.rs`（Guard）使用。测试（L45–72）验证按 id 去重、让位写入、Guard 只清自己的 job。

### `src/agent/rig_inbox.rs`（193 行）
- 读取深度：全文读取（1–219 行）
- 职责：把 followup 收件箱接到 rig 的模型调用边界：每次 completion 前取走追问、以 user 消息插进本轮历史；收到让位信号则让本轮 Stop 收口。注入是「每请求补丁」，历史本体不被改写。
- 关键类型/函数/常量：`RigInbox{job_id, injected: Mutex<Vec<(usize, Arc<Message>)>>}`（L11）：`remember`（L31）记锚点位置；`patched_history`（L38）每次请求按锚点排序重插（`anchor+shift`，且向前回退跳过带 tool_calls 的 assistant 消息，避免拆散工具调用/回执对）；`take_messages`（L24）取走已注入消息供落账。`InboxHook`（L58）实现 `AgentHook::on_completion_call`（L127）：`at_model_boundary`（L73）先 `followup::take_yield`→发 `Ev::Milestone`（让位提示）并 `Stop(YIELD_STOP_PREFIX+card)`；否则 `followup::drain`→`handoff.require_reply()`（有交接批次时强制回复）→注入并发 `Ev::ToolEvent{action: "followup_injected", target: id}` 与 `Ev::Milestone`（`clip_head(text, 60)`）→返回 `Patch(RequestPatch::new().history(...))`。`has_tool_calls`（L136）判定 assistant 消息含工具调用。无字面常量（60 为内联截断值，L112）。
- 上下游：use `rig_agent::agent::{AgentHook, CompletionCallAction, ...}`、`rig_core::completion::Message`、`super::{followup, llm::Ev, rig_hook::HandoffBatch}`。由 `rig_loop.rs` 构造并挂进 rig agent。测试（L138–219）验证重插不动工具历史、让位先于注入且排队追问不丢。

### `src/agent/rig_memory.rs`（1356 行）
- 读取深度：全文读取（1–1202 行，分 1–420、421–840、841–1202 三段读到 EOF）
- 职责：rig 循环的房间历史同步与滚动压缩。只改「发给模型的上下文」，可见历史文件（`hist.json`）从不重写。压缩采用方案 B：首部原文＋中间段摘要＋近期原文尾部；检查点按 history_key 单独落盘。
- 关键类型/函数/常量：
  - `CHECKPOINT_VERSION: u32 = 2`（L30）；`IMAGE_TOKENS: u64 = 1_200`（L398，一张图按 4800 字符、4 字符 1 token 折算）。
  - `MemorySettings`（L33）：context_window/reserve/keep_recent/keep_head/compact_at/history_trim_at/tool_result_head_chars 预算（后三项也从 `ChatConfig` 读，0 落默认）；`from_config`（L44）0 值落默认——默认值在 model_gateway.rs：`DEFAULT_CONTEXT_WINDOW_TOKENS = 128_000`（L178）、`DEFAULT_RESERVE_TOKENS = 16_384`（L179）、`DEFAULT_KEEP_RECENT_TOKENS = 20_000`（L180）、`DEFAULT_KEEP_HEAD_TOKENS = 4_000`（L183）、`DEFAULT_COMPACT_AT_TOKENS = 1_000_000`（L189，远高于任何窗口＝软触发线默认关闭）。`should_compact`（L88）：软线到了就压，否则按窗口余量判。
  - 记忆结构：`HistoryTurn{id, ts, from, text}`（L98）为回放最小单元；`Checkpoint{version, history_key, head_id(v2 新增，serde default 兼容 v1), covered_id, covered_ts, summary, updated_at_ms}`（L106）；`PreparedContext`（L119）带 history/pending/tokens_before/after/checkpoint_hit/compacted 等统计；`PendingCompact`（L137）持首部原文、可压区 Conversation 与 covered 边界。
  - 键与落盘：`history_key`（L185）房间＝`"room"`，私信＝`dm-<a>-<b>`（双方名排序后 `sanitize_key`：仅字母数字 `_` `-`，48 字符截断，空则 `"x"`，L196）；`checkpoint_dir`（L219）＝`{data}/memory/checkpoints`，文件 `<sanitize_key(key)>.json`（L223）；`load_checkpoint`/`save_checkpoint`（L378/L388）空摘要不覆盖。
  - 回放：`load_turns`（L228）只读 `hist.json` 选定 scope（room 或按人对匹配的 dm）；`bg-`/`task-` 键直接返回空（后台与任务线不读聊天）；`turns_from_hist`（L283）收 `Msg`（滤 session-update tag）与 Done/Error 的 `Prog`；任务结果在聊天线只留一行摘要（`task_result_line` L269，全文在任务线）。`is_assistant`（L369）按 `same_agent` 结构比身份，兼容 `*/<device>/<agent>` 回灌行。
  - 压缩：`plan_context`（L476）先试原文、再试「首部＋旧摘要＋其后原文」的检查点回放（`checkpoint_prefix` L611），仍超线才准备摘要；`head_len`（L642）首部至少留第一轮，按 keep_head 预算逐轮累加；`compact_with_gateway`（L701）经 `chat_completion` 用 `SUMMARIZATION_SYSTEM_PROMPT` 生成摘要（可取消，取消回 `STOPPED`），`apply_compact`（L752）合并分段摘要（`merge_split_turn`）、应用 `apply_summary`、写 v2 检查点；v1 检查点弃旧摘要从原文重压即完成迁移。
  - token 估算：`text_tokens`/`text_tokens_and_chars`（L406/L410）宽字符（CJK/全角/한글，`is_wide` L428 的 Unicode 区段）1 字 1 token，其余 4 字符 1 token——修正 rig_memory 默认 UTF-16/4 对中文约 4 倍的低估；`message_tokens`（L440）覆盖 system/user/assistant、工具调用参数与图片。
  - `is_context_overflow`（L822）：按 413/payload too large/context length/context window/maximum context/too many tokens/input length/context_length 关键词判溢出重试；`log_memory`（L836）往 `Rec` 写 `rig.memory` 事件（含 tools_advertised/deferred/schema_chars 三项工具面统计）。
- 上下游：use `rig_memory` crate（apply_summary/prepare_compaction/serialize_conversation 等）、`rig_core`、`super::archive::Rec`、`super::model_gateway::{chat_completion, ChatConfig, DEFAULT_*}`。调用方：`rig_loop.rs`（plan/compact）、`client/execution.rs`、`hub/clear.rs`（清检查点）、`hub/jobs.rs`、`task_thread.rs`（HistoryTurn）。测试（L864–1202）覆盖 v1 迁移、方案 B 首尾原文、scope 解码、检查点读写。

### `src/agent/rig_rmcp.rs`（1310 行）
- 读取深度：全文读取（1–1102 行，分 1–420、421–800、801–1102 三段读到 EOF）
- 职责：MCP 服务器装载与工具准入。会话 lane 读 `{data}/mcp.json`，任务 lane 用派发自带的配置串；派发串缺失或为空时读执行设备自己的 `{data}/mcp.json`。按权限策略与白名单过滤工具，stdio/Streamable HTTP 双传输连接，目录级缓存连接与工具清单；另提供 @提及执行器的只读工具调用（MentionTools）。
- 关键类型/函数/常量：
  - `DEFAULT_CONNECT_TIMEOUT = Duration::from_millis(5000)`（L28）；`DEFAULT_LIST_TOOLS_TIMEOUT = 5000ms`（L29）；mcp.json 读取上限 `LIMIT: usize = 1024 * 1024`（L59，超 1MiB 报错）；MentionTools 调用超时 `Duration::from_secs(40)`（L254）。
  - 配置：`session_config`（L43）经 `crate::client::device::mcp_config_path(data)`＝`data.join("mcp.json")`（device.rs L549–551）读取，按原始字节缓存 `McpConfigSnapshot`（L107，惰性解码一次）；缺文件清缓存返回 None，**不回落客户端配置**（测试 L855 明示）。`local_server_names`（L81）列出设备本地启用 server 名供入会上报；`McpConfigSnapshot` 只做解析缓存。`McpConfig`（L38）键 `mcpServers`（alias `servers`）；`ServerConfig`（L140）：command/args/env（stdio）、url/headers（HTTP）、`connectTimeoutMs`/`listToolsTimeoutMs`（0 报错）、`tools`（alias `allowedTools`/`allow`，白名单支持 `*` 通配）、`enabled`/`disabled`。
  - 装载：`load(data, config, policy, lane)`（L381）：Session lane 要求 `policy.explicitly_allows_mcp_server`（显式授权）并读 `data/mcp.json`；Task lane 优先用派发串，缺失或为空时读 `data/mcp.json`，权限用 `may_allow_mcp_server`＋逐工具 `policy.allow("mcp")` 或 `mcp/<server>/<tool>`。`catalog`（L447）按 `(server, ServerConfig)` 缓存 `Arc<OnceCell<Result<Catalog>>>`，并发冷加载共用一次发现；连接已关闭则重建槽位，失败逐出缓存下轮重试。`fetch_catalog`（L499）握手＋list_tools。`Loaded::admit`（L518）：白名单 `glob_match`（L588，`*` 任意位置）过滤，未命中的白名单条目逐条告警；两条 lane 都用 `sanitize_name`（L731）改名＝`mcp_<server>_<tool>`（小写、非字母数字折叠为 `_`、总长 ≤64），冲突 `unique_name`（L765）加 `_1.._999` 后缀（base 截 56）——会话里写的工具名在任务／cron lane 同样成立，不再同一能力两个名字。
  - 传输：`connect_stdio`（L712）直接用 `tokio::process::Command::new(command)` 启动（由系统 PATH 解析），stderr 重定向到 `{data}/log/mcp/mcp-<server>.log` 追加写（`mcp_stderr_stdio` L731，用 `data_dir_or_default()`；打不开降级 null 并记服务错误日志，不污染 TUI）；`connect_streamable_http`（L768）校验并注入自定义 Header；`handshake`（L790）客户端标识 `"rumi-rig"`＋`CARGO_PKG_VERSION`，超时按 connect 时限。
  - 提及工具：`MentionTools`（L203）序列化只出 description/input_schema/name/output_schema；`call`（L251）校验工具在已授权清单、40s 超时、回执经 `security::log_redaction` 脱敏——结构化 JSON 仅在脱敏未改动时复用原值（`structured_read_body` L296）。`load_mention_tools`（L319）、`session_server_names`（L88）。
- 上下游：use `rig_rmcp`（McpConnection/McpTool/rmcp transports）、`rig_core::tool::DynamicTool`、`crate::security::perm::{Lane, Policy}`、`crate::security::log_redaction`。调用方：`agent/llm.rs`、`rig_loop.rs`（装载工具）、`hub/dispatch/mention.rs`（提及调用）、`hub/mod.rs`、`hub/presence.rs`（会话服务器清单）。测试（L764–1102）用进程内 duplex MCP 服务验证缓存共用、失败重试、白名单/权限过滤与命名。

### `src/agent/rule_notes.rs`（967 行）
- 读取深度：全文读取（1–688 行，分 1–360、361–688 两段读到 EOF）
- 职责：开场提示从磁盘现读有效 `R-` 规则笔记，默认按执行器范围注入完整正文（Full 模式不受旧字数上限约束）；另保留 Summary/Outline 两种旧模式按预算逐条试放。
- 关键类型/函数/常量：`HEADER`/`HINT` 取自 `prompts::system::RULE_NOTES_HEADER/HINT`（L8–9）；`SUMMARY_MAX_CHARS: usize = 80`（L10）。`Mode{Full, Summary, Outline}`（L12）；`RenderOpts{mode, lead_max_chars, scope}`（L18）。`preamble_block_with(notes, max_chars, opts)`（L27）：max_chars=0 直接空串；`collect_rules`（L55）只收 `note_name::is_rule` 的篇（note_name.rs L14：前缀 `R` 大小写不敏感＋`-`＋非空主题），滤 `is_retired_status`（L250：archived/archive/obsolete/void/voided/retired/deprecated/cancelled/canceled/作废/已作废/已归档/归档）。scope 判定（`scope_allows` L101/`note_scope` L108）：frontmatter `scope:`（逗号多值、小写去空白）覆盖文件名 `R-<执行器>-<概念>` 推导；显式 `global` 对所有执行器生效；无 scope 且文件名不含纯字母 tag 则不自动注入。排序 `sorted`（L441）：`priority:` 大→小（`priority_of` L273 缺省/坏值按 0），同值按名。`split_frontmatter`（L280）：兼容 BOM/CRLF，键小写、值去引号。Outline 只收「序号＋概念」式 `##` 章节（`is_index_section` L169：阿拉伯数字或一二三…十开头），首句 `lead_of`（L201）到句号、`clip_clause`（L230）按停顿标点回退不切半句。Summary/Outline 走 `fit_blocks`（L483）：一篇整进或整不进，被丢弃的篇名在结尾逐个点名（L466–478）。
  - **R-/P-/A-/Archive- 命名规则与 5KB/32KB 限制不在本文件**：本文件只管 `R-` 注入。四类前缀校验在 `presentation/links.rs` L305（`["R-", "P-", "A-", "Archive-"]`）；字节限制在 `agent/tools/note.rs`：`MAX_CONTENT_BYTES = 32 * 1024`（L46，硬拒）、`WARN_CONTENT_BYTES = 5 * 1024`（L48，软告警）、`WARN_RULE_BYTES = 5 * 1024`（L54）、`WARN_PROJECT_BYTES = 5 * 1024`（L56），另有 `MAX_NAME_BYTES = 120`（L44）、`MAX_READ_BYTES = 128 * 1024`（L49）、`MAX_LIST_ENTRIES = 200`（L50）、`MAX_NOTES = 500`（L52）、`WARN_DIR_BYTES = 4MiB`（L58）。工具描述口径见 `prompts/tools.rs` L2（5KB 拆篇、32KB 硬拒、P-/A-/Archive- 三行体）。
- 上下游：use `crate::note_name`、`crate::prompts::system`。调用方：`prompts/system.rs` L119（compose_prompt 注入）、`model_gateway.rs` L286（`ChatConfig::rule_notes_opts`）、`agent/tools/note.rs` L1007/1032（复用 split_frontmatter/priority_of 排序）、`presentation/glossary.rs`（frontmatter 解析）。测试（L511–688）覆盖多值 scope、global、文件名/字段覆盖、Full 全文注入与旧模式预算。

### `src/agent/shell_timeout.rs`（49 行）
- 读取深度：全文读取（1–49 行）
- 职责：shell 工具的单命令超时设置。头注释明确：这是工具参数不是执行刹车——没有它挂住的命令连取消都送不进去；执行端总耗时刹车已移除，连续重复失败保护改由 `repeat_guard` 按结构化信号处理，这里不再有兜底。
- 关键类型/函数/常量：`DEFAULT_SHELL_TIMEOUT_SECS: u64 = 60`（L9）；`DEFAULT_SHELL_TIMEOUT_MAX_SECS: u64 = 600`（L10）。`ShellTimeoutSettings{default_secs, max_secs}`（L14），Default 取上述常量；`from_config(ChatConfig)`（L28）读 `shell_timeout_secs`/`shell_timeout_max_secs` 后 `clamp()`（L37）：任一为 0 落默认；max < default 则两者一起回默认。
- 上下游：use `crate::agent::model_gateway::ChatConfig`。调用方：`agent/tools/mod.rs`（shell 工具执行时限）、`client/tui`（展示/设置）。

### `src/agent/skills.rs`（331 行）
- 读取深度：全文读取（1–408 行）
- 职责：本机技能的发现与按需读取。技能是外部投放的数据（一个目录一篇 `SKILL.md`，可带 references 分册），内核只发现目录、把名字与适用场景注入开场提示，正文与分册由 `rumi_skill` 命中后现读；不写盘、不经 Hub、不固化任何产品语义。开场清单可按执行器 scope 收窄，读取范围不受影响。
- 关键类型/函数/常量：
  - 根目录 `roots()`（L91）：`{data}/skills`（本机自有）在前、`~/.agents/skills`（跨 agent 共享）在后；`discover_in`（L100）按根顺序收，同名先到先留（本机覆盖共享），末尾按名排序保证同输入同输出。
  - `Skill{name,description,dir,scope}`（L21）；`Skill::admits`（L32）：scope 空＝对所有执行器可见（外部投放的技能不因新字段消失），`global` 同义，其余须命中本轮执行器；集合解析复用 `rule_notes::scope_set`（L131），与规则笔记同口径。`SKILL_FILE = "SKILL.md"`（L14）；`BLOCK_MAX_BYTES = 16 * 1024`（L16，清单块上限）；`MAX_READ_BYTES = 256 * 1024`（L18，单次读取上限，超限拒读不截断）；`MAX_LISTED_FILES = 200`（L19）。
  - `preamble_block(scope)`（L43）→ `preamble_block_in(roots, scope)`（L47）：无技能返回空串；只列 `admits` 命中的条目，逐条 `- 名：描述`，超 16KiB 停止；未列出条数（scope 过滤掉的与超上限的合计）追加「另有 N 个技能未列出，rumi_skill 不带 skill 参数可列全」，全被过滤时仍留清单头与该提示。标题与口径取 `prompts::system::{SKILLS_HEADER,SKILLS_HINT}`。
  - `discover()`（L76）/`find(name)`（L80，技能名或目录名都可命中）：均不按 scope 过滤，工具侧可列全、可读任意已发现技能；`read_file(dir, rel)`（L143）：rel 空读 SKILL.md，拒绝对路径，`canonicalize` 后核对仍在技能目录内（拒 `..` 与符号链接逃逸），超 `MAX_READ_BYTES` 报错提示改读更小分册。
  - `files(dir)`（L171）：递归列相对路径（不含 SKILL.md），不跟随符号链接目录，最多列 200 篇并返回总篇数；`body(text)`（L208）去掉 frontmatter。
  - `frontmatter(content)`（L214）：只取顶层标量，支持 `>`／`|`（含 `-`/`+` 变体）折叠块续行，嵌套字段（metadata 等）不进清单；`block_scalar`（L244）按指示符选空格或换行拼接，`unquote`（L260）去成对引号。与 `rule_notes::split_frontmatter` 分开：后者逐行 trim，不认折叠块。
  - 测试（L272 起）：折叠/字面块与嵌套字段解析、本机根覆盖同名共享技能、缺 frontmatter 回落目录名、清单渲染与 16KiB 上限提示、scope 收窄与「可列全」提示且读取侧不受影响、分册读取的越界/缺失拒绝。
- 上下游：use `crate::data_dir_or_default`、`crate::prompts::system`、`crate::agent::rule_notes::scope_set`；被 `prompts/system.rs`（L170 注入清单，scope 取 `opts.rules_scope` 非空否则执行器名）与 `agent/tools/skill.rs`（列/读/分册）调用。

### `src/agent/repeat_guard.rs`（620 行）
- 读取深度：部分读取（模块头、阈值常量、钩子骨架与测试入口；其余未逐行）。
- 职责：任务线的重复失败保护。只读结构化信号（工具名、规范化参数键、错误类别、重复/僵持次数），不读提示词或工具输出正文做关键词匹配；达到阈值后经既有 `OutcomeAction::stop`/`CompletionCallAction::Stop` 走 `rig_loop` 的 `Ev::Replace` 收口路径，不设硬轮次上限，也不新增任务状态。
- 关键类型/函数/常量：`REPEAT_FAILURE_STOP = "rumi-task-repeat-failure"`（L23）；`FAILURE_LIMIT = 3`（L25，同调用/同错误类别阈值）；`NO_PROGRESS_TURNS = 3`（L27，连续无新结果轮数）；`SUMMARY_MAX_CHARS = 600`（L29）；`BrakeReason`（同调用重复／同错误类别连续失败／连续多轮无进展）、`BrakeRecord`、`RepeatFailureState`（L52，按 job 记录刹车状态）、`RepeatFailureHook`（L81，实现 `AgentHook`：`on_completion_call`/`on_outcome`/`on_tool_outcome`）。
- 上下游：依赖 `rig_agent` 的 hook 类型与标准库；由 `agent/rig_loop.rs`（L286 状态、L394 挂 `RepeatFailureHook`）接入，收口回执由 `rig_loop` 统一组装。

### `src/agent/task_thread.rs`（547 行）
- 读取深度：全文读取（1–492 行）
- 职责：任务线——每个任务自己的一条上下文，只由任务卡、该任务的执行过程、结果和追问组成；不读房间聊天、不读其他任务。执行与追问都从这里取历史。另提供后台 lane 的 job 级会话键（上下文由派发文本自带，近乎空白起步）。
- 关键类型/函数/常量：`KEY_PREFIX = "task-"`（L14）；`RESULT_CLIP: usize = 6_000`（L16，单条执行结果进任务线的上限）；`TOOL_BATCH: usize = 12`（L18，连续工具记录合并一条最多保留 12 条，超出记「前 N 条省略」）；`BACKGROUND_PREFIX = "bg-"`（L25，空 job 用 `bg-anonymous`）。`key(task_id)`（L21）/`background_key(job_id)`（L29）/`task_of_key`（L37）；压缩检查点按这些键单独存，不与聊天共用。
  - `load_turns(data, task_id, asker, current_job)`（L44）：读 `ledger::task::load`（卡快照）＋`read_log_text`（任务日志），逐行 `ReplayEvent::parse`（L99：先按 `deny_unknown_fields` 严格解析借用字段，失败回退 Value 宽松解析兼容旧日志多余字段/类型），坏行记 `log_err` 跳过。
  - `build`（L128）：首条固定 `prompt::card(record)`；`terminal_event`（L121）＝`phase:done|blocked|error|paused`；只对「终态且未被 `continue_result` 覆盖、且非本轮 job、且属于本卡（record.jobs ∪ 卡 id 兼容旧卡）」的 job 批量取 `ledger::job_results`；回放 `tool_event`（攒批）、`progress`/`continue_result`（RUMI 发言）、`continue_input`/`confirmation:answer`（提问人 user 发言，本轮输入不重复）、`followup_input`（其后被 `followup_requeued` 的不回放）；终态回执截 6000，非 done 加 `prompt::incomplete` 包装；卡上 result 未出现在最后一条 RUMI 发言里则补 `prompt::conclusion`。`Thread`（L248）：turn id＝`<task_id>#<序号>`，ts 单调不减，`flush_tools` 把工具批合成一条 RUMI 消息。
- 上下游：use `rig_memory::HistoryTurn`、`prompts::task_history`、`rumi_core::protocol::RUMI`、`crate::ledger`。调用方：`client/execution.rs` L704/714（按任务/后台选 history_key）、`rig_loop.rs` L210–212（task_of_key→load_turns）。测试（L287–492）覆盖旧字段兼容、工具批边界、同文追问不丢、冷/缓存回放一致、只查本卡未覆盖终态 job。

## 本组要点 · 02b（供主文档）

### 落盘路径与格式清单（均在 `{data}` 下，追加写为主）
| 路径 | 格式 | 写入/读取 |
|---|---|---|
| `log/chat` | TSV：`ts\tscope\tfrom\t转义text`，一行一条；转义 `\\ \t \n \r` | `keep`/`append_chat`（archive.rs L245/L694）；`read_room_chat_tail` L709 只读 room 尾窗 |
| `log/jobs` | TSV 7–11 列：`ts id from runner phase task result [parent] [kind scope] [submission_id]`；执行历史非活跃索引；inflight 同 id 同行去重 | `append_job_submission` L277 / `read_job_lines` L381 / `parse_job_line` L466（兼容旧数字迭代列） |
| `log/t/<ts:020>-<id>` | 轮次全文：头行 `<stamp> <id> <asker> <80字符摘要>`＋`--- <节名>` 分节＋`--- events` 事件行；`*_delta` 不归档；prompt 事件只存 sha256/bytes/head/tail；同 id 复用首文件；兼容旧 `log/t/<id>` | `open_turn` L175 / `Rec` L22 |
| `log/index`（＋`index.lock`） | 空格分隔：`ts id asker 80字符摘要`，每轮只追加一次；增量扫描缓存 | `append_index` L756 / `scan_index_for_cache` L818 |
| `log/out/<id>-<n>.txt` | 超 256KiB 的单条输出全文；日志留头尾各 2048 字节＋路径提示 | `spill` L53 / `Rec::spill_text` L115 |
| `log/t-archive/<原名>.gz` | 轮转归档：gzip，重名加 `.1/.2…`；超 archive 线删最老 | `enforce_turn_log_cap` L587 / `archive_turn_file` L615 |
| `memory/checkpoints/<key>.json` | 压缩检查点 JSON（v2：version/history_key/head_id/covered_id/covered_ts/summary/updated_at_ms）；键 room／dm-a-b／task-<id>／bg-<job> | rig_memory.rs L219/L223/L385/L394 |
| `mcp.json` | Hub 会话 MCP 配置（`mcpServers`/`servers`），≤1MiB，按字节缓存快照 | rig_rmcp.rs L43；路径定义 client/device.rs L549 |
| `log/mcp/mcp-<server>.log` | stdio MCP 子进程 stderr 追加写；打不开降级 null | rig_rmcp.rs L659 |
| `hist.json` | 可见聊天历史，**只读不重写**（压缩只改发给模型的上下文） | rig_memory.rs L228 |

### 关键数值实测（含行号）
- `SPILL_BYTES = 256 * 1024`（archive.rs L35）；`SPILL_KEEP = 2048`（L36）；事件每 32 条 flush（L167）；index/chat 摘要 80 字符（`one_line` L897）。
- 轮转阈值默认：`DEFAULT_TURN_LOG_ACTIVE_MAX_BYTES = 50 * 1024 * 1024`（50MiB，model_gateway.rs L190）、`DEFAULT_TURN_LOG_ARCHIVE_MAX_BYTES = 200 * 1024 * 1024`（200MiB，L191）；llm.rs L2042–2045 组装 `TurnLogCap` 执行；本轮文件不归档（`keep_active`）。
- 记忆预算默认（model_gateway.rs）：窗口 128_000（L178）、预留 16_384（L179）、近期保留 20_000（L180）、首部保留 4_000（L183）、软触发线 1_000_000（L189，默认等于关闭）；`CHECKPOINT_VERSION = 2`（rig_memory.rs L30）；`IMAGE_TOKENS = 1_200`（L398）；宽字符 1 字 1 token、其余 4 字符 1 token（L406–426）。
- 追问：`TEXT_MAX_CHARS = 6_000`（followup.rs L44）；`INJECTED_ACTION = "followup_injected"`（L9）；里程碑截断 60 字符（rig_inbox.rs L112）。
- 任务线：`RESULT_CLIP = 6_000`（task_thread.rs L16）、`TOOL_BATCH = 12`（L18）、键前缀 `task-`/`bg-`（L14/L25）。
- MCP：连接/列工具默认超时各 5000ms（rig_rmcp.rs L28–29）；mcp.json 上限 1MiB（L59）；提及调用超时 40s（L268）；工具名 ≤64 字符（sanitize_name L731，截断 L740）、冲突后缀 `_1.._999`（unique_name L765，循环 L772）。
- 规则笔记：`SUMMARY_MAX_CHARS = 80`（frontmatter summary 截句）；目录条目缺手写 `summary:` 时退回正文首句按 `FALLBACK_SUMMARY_MAX_CHARS = 55` 截句（给开场 8KiB 预算里的 task lane 工具指引腾位）；Full 模式全文注入不受旧上限；5KB 软告警／32KB 硬拒在 agent/tools/note.rs L48/L46（R-、P- 软线同为 5KB，L54/L56）；`Archive-` 不在内建注入表（配置可列前缀决定本机口径，缺省 `Rule-` 全文＋`A-` 目录）。
- shell 超时：默认 60s、上限 600s（shell_timeout.rs L10–11）；0 或 max<default 回默认。
