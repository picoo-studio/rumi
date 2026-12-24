# 01 · rumi-core 协议 crate 与应用基础设施

本册覆盖共享线协议 crate `rumi-core` 全部 5 个文件，以及 `src/` 顶层基础设施（数据目录/配置/限额/小工具/MCP 检测/首次引导）与执行器登记（executor*），共 29 个条目。
本组覆盖共享线协议 crate `rumi-core`（`crates/rumi-core/src/`，共 4 个模块 + crate 根）与 `rumi` 应用 crate 的顶层基础设施文件（`src/lib.rs`、`src/main.rs` 及 8 个小工具模块）。`rumi-core` 是 hub 与客户端共用的「一份协议」：帧格式为 4 字节小端长度前缀 + 一个 JSON 对象（以 `t` 字段标记消息类型），`protocol` 定义 `ClientMsg`/`ServerMsg`/`Hist`/`Phase`/`Scope` 等全部线上类型与常量，`wire` 做帧编解码，`tcp` 设 socket 保活，`client` 提供连接已运行 hub 的异步 TCP 客户端（手机 chat-only、静默派发两种入会姿势）。`src` 顶层则是应用侧的地基：`lib.rs` 持有数据目录 OnceLock、日志/文本/哈希公共函数与运行时入口；`config.rs` 定义「新文件优先、旧文件回落」的配置与密钥读取；`limits.rs` 是执行位上限的唯一解析处；其余（links、note_name、result_page、process_util、health、backups、device_rpc、reach）是各子系统共用的小而专的工具。

### `crates/rumi-core/src/lib.rs`（16 行）
- 读取深度：全文读取（1–16 行）
- 职责：crate 根，声明 `client`/`protocol`/`tcp`/`wire` 四个 pub 模块；文档注释固定帧格式契约（4 字节 LE 长度 + 单个 JSON，`t` 标记）与手机端入会约定（`agent=false`、`editor=false`、`client_kind=phone`，LLM 与工作区编辑留在桌面 `rumi --edit` 进程）。
- 关键类型/函数/常量：无自有定义，仅 `pub mod client; pub mod protocol; pub mod tcp; pub mod wire;`（L13–16）。
- 上下游：被 `rumi` 应用（`src/` 各处以 `rumi_core::protocol::*`、`rumi_core::client::Client` 引用）及外部执行器适配器依赖；自身依赖四个子模块。

### `crates/rumi-core/src/protocol.rs`（2247 行）
- 读取深度：全文读取（1–2160 行，分 5 页读完，含全部测试）
- 职责：全部线上消息、任务/历史/定时任务数据结构、协议常量与地址/身份判据的唯一权威定义；另含 PNG 图片校验、任务快照 gzip+base64 压缩、时间戳/id 生成。
- 关键类型/函数/常量：
  - 常量（实测值）：
    - `MAX_FRAME: usize = 16 * 1024 * 1024`（L9，16 MiB 帧上限）
    - `MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024`（L10，10 MiB 图片总量）
    - `IMAGE_SIZE_ERROR: &str = "图片总大小不能超过 10 MiB"`（L11）
    - `RUMI: &str = "rumi"`（L12；`is_rumi` 同时认别名 `llm`）
    - `Backend::ONLINE = "online"` / `Backend::READY = "ready"`（L721–708，可接任务的两种状态）
    - `BACKGROUND_SLOTS: usize = 8`（L1336，后台执行位缺省兜底，配置优先）
    - `CRON_QUEUE_GRACE_MS: u64 = 30_000`（L1339，cron 卡本地队列等候上限 30s）
    - `QUEUE_SKIPPED: &str = "排队超时已跳过"`（L1342，hub 据此落 paused 而非 error）
    - `CRON_WORKTREE_PREP_FAILED: &str = "定时运行 worktree 准备失败"`（L1347，cron 执行端准备失败前缀；hub 据上一轮是否仍在跑判 Skipped/Failed）
    - `SESSION_CALL_BUDGET: u32 = 2`（L1464，会话 lane 每轮工具调用预算，超线只观测不中断）
    - 历史行 tag 常量（L1640–1644）：`TAG_EXECUTOR="executor"`、`TAG_EXECUTOR_SESSION="executor_session"`、`TAG_EXECUTOR_ACTION_CONFIRM="session_write_confirm:"`、`TAG_SESSION_UPDATE="session_update"`、`TAG_SESSION_PROGRESS="session_progress"`、`TAG_TASK_STATUS="task_status"`、`TAG_DISPATCH="dispatch"`、`TAG_ASSIGN="assign"`、`TAG_RELAY="relay"`、`TAG_RESULT="result"`、`TAG_FOLLOWUP="followup"`（旧 `TASK_VERIFY_RECEIPT="task_verify:"` 已随验收链路删除）
    - `DEFAULT_SOURCE: &str = "External"`（L1826，`rumi send` 缺省 --from）
    - `NOTICE_CHARS: usize = 80`（L1829，房间派发通知截断字符数）
    - `YIELD_ID_PREFIX: &str = "yield:"`（L1861，Followup id 前缀＝转写权给任务）
    - `STOPPED: &str = "已停止"`（L1864，/stop 的取消口径）
  - `ClientMsg`（L371 起，`#[serde(tag="t", rename_all="snake_case")]`）主要变体族：入会/在场（`Join`、`Rename`、`Executors`（设备上报执行器摘要与 MCP server 名）、`DeviceStatus`）；聊天（`Say`、`Dm`、`Ask`（带图）、`Talk`、`Retry`、`Assign`（静默派发））；任务卡（`Tasks`/`TasksPacked`/`TaskDetail`/`Task`/`TaskCreate`/`TaskMerge`/`TaskControl`/`TaskReassign`/`TaskUpdate`/`TaskLink`（挂外部链接，笔记关联走这里）/`JobCancel`/`DeletedTasks`/`PromoteTask`（旧协议，hub 拒绝））；执行器动作确认（`ExecutorActionConfirm`，wire tag 仍是 `session_write_confirm`；历史遗留、现行代码不读写：旧 `TaskAnswer`/`TaskAnswerWithdraw`/`TaskVerify` 已删除）；执行上报（`Prog`、`TurnStats`、`Plan`、`TaskEvent`、`RunnerDrain`）；设备（`Devices`、`DevicePong`）；工作区（`Grant`、`Rumi`、`Clear`、`Compact`/`CompactResult`）；笔记 `Note`；任务读 `TaskRead`/`TaskToolRead`；琢磨 `Mull`（wire tag `ruminate`）/`LoopIntents`/`ReviewLoopIntent`；定时 `Crons`/`CronControl`/`CronSave`/`CronRead`/`CronPatch`；分页 `RoomResult`。
  - `ServerMsg`（L850 起）主要变体族：登录/在场（`Ok`（含 room/dm 历史、devices、backends、active_jobs、packed_tasks）、`Err`、`Presence`、`Name`）；聊天与执行（`Msg`/`Sys`/`Prog`/`Job`（含 mcp_config、duty、rules_scope、chat/task/foreground/cron lane 标记）/`Cleared`/`Followup`/`Cancel`/`ChatRejected`）；任务快照与回执（`Tasks`/`TasksPacked`/`TaskDetail`/`DeletedTasks`/`TaskMerged`/`Plan`/`PlanRejected`；旧 `TaskAnswerReceipt`/`TaskAnswerWithdrawReceipt` 已随验收链路删除）；设备（`DevicePing`/`DeviceReply`/`DeviceUpdate`/`RunnerDrainAck`）；`NoteResult`、`TaskReadResult`/`TaskToolReadResult`、`MullResult`/`LoopIntents`/`LoopIntentReviewed`（历史遗留、现行代码不读写，仅线上兼容，Hub 一律回退役错误）、`Compact`/`Compacted`、`Crons`/`CronReadResult`/`CronPatchResult`、`RoomResult`。
  - `Phase`（L125 附近）：Thinking/Streaming/Replace/Note/Pulse（legacy）/Done/Error/Accepted/Blocked/Handoff/Continue，`#[serde(other)] Other` 保证未知阶段不断线；`Scope`：Room/Dm；`ClientKind`：Desktop/Phone/Unknown（`#[serde(other)]` 默认）。
  - 任务结构：`Task`（L1262，含 jobs、priority、resources、depends_on、queue_order、todos、steps、goal/scope_note/no_go、external_links、cron）；`Todo`/`TodoStatus`、`TaskStep`/`StepStatus`、`PlanMeta`、`TaskDispatchSpec`/`TaskInputBaseline`/`TaskOutputLocation`/`TaskReceiptRef`。旧验收字段（acceptance/acceptance_result/confirmation）与 `TaskQuestion`/`TaskConfirmation`/`TaskAnswer` 已随任务卡机制极简化移除。
  - **NoChange 与回执自验**：`TodoStatus`/`StepStatus` 新增 `NoChange`（serde `no_change`）一等状态，区分「没做」与「做了、判断不需改动」；`Todo`/`TaskStep` 新增 `no_change: Option<NoChangeNote>`（`#[serde(default, skip_serializing_if)]`），`NoChangeNote{reason,evidence}` 须两者 trim 后非空（`is_substantiated`）方为有效登记，否则收尾判断判 gap。任务回执新增结构化自验字段（见 06-ledger record.rs `DeliverySelfCheck`/`parse_self_check`，RUMI_SELFCHECK 标记）。**续轮（gap 修复）**：`DeliverySelfCheck` 增 `todos: Vec<Todo>` 写回字段（命令式执行器无计划上报工具时经回执写回账本，见 06-ledger rules.rs `apply_receipt_todos`）；`Todo` 的 `id`/`title` 改 `#[serde(default)]` 可缺省（回执按 n/title 匹配已有步骤，计划上报仍由 `validate_plan_items` 校验非空），使提示词约定的最小回执格式 `{n,status,summary,no_change}` 可解析。本册逐文件条目与读取深度见文末覆盖率核对表。
  - 池与执行：`TaskPool`（L1388，`deserialize_pool_slots` 兼容旧 hub 两槽补第三槽）、`TaskPoolDevice`/`TaskPoolSlot`、`ExecutionState`（Running/ToolWait）、`LiveTurn`、`TurnStats`（`over_line()`＝tool_calls>2；`suffix()` 生成 `⏱ Ns · N calls[ · 超线]`）、`TurnDetails`。
  - 压缩快照：`pack_tasks`（L1515，JSON→gzip(fast)→base64，超 MAX_FRAME 返回 None）、`unpack_tasks`（L1544，解压 take(MAX_FRAME+1) 防炸弹）。
  - 历史：`Hist`（L1568：TaskMerged/Sys/Msg/Prog，Prog 带可选 `turn: TurnStats`、tool_actions、card_status）；`legacy_tag`/`legacy_task_id`/`strip_relay_prefix`/`followup_receipt` 只按固定回执句兼容旧记录。
  - 地址/身份：`device_agent_target`（L724，`owner/device/agent`，空白与 `/%@` 按 %XX 转义）、`is_device_agent_target`/`device_agent_parts`、`same_agent`（仅显示归属）、`same_requester_identity`（控制权限，认 rumi 别名）、`matches_runner_target`（仅目标 owner 可用 `*` 通配，设备名忽略 `.local` 后缀与大小写）。
  - 名字/图片：`valid_name`（L1809，1–24 字符、无空白无 `/`、保留 rumi/llm）、`valid_runner`、`valid_source`（允许空格）；`Image`/`validate_images`/`valid_png_chunks`（逐 chunk 校验 CRC32，不解压像素）。
  - 其它：`DeploymentState`（needs_restart/summary，sha 前缀比对）、`Device`、`CronItem`/`CronRunItem`/`CronAction`（Pause/Resume/Run/Dry/Delete）、`MullTerm`/`MullKind`/`MullEvidence`/`MullLink`/`LoopIntent`（历史遗留、现行代码不读写，仅线上兼容）、`now_ms`/`nid`（L1780，`{ms:x}-{seq:x}`）/`hhmm`/`hhmmss`/`stamp`（L1866，经内嵌 `libc_tm` FFI 调 `localtime_r`）、`replayed_text`/`is_quote_line`/`unquoted`。
- 上下游：依赖 serde/serde_json、base64、flate2、crc32fast；被 `wire.rs`（MAX_FRAME）、`client.rs`（消息类型）、`src/limits.rs`（BACKGROUND_SLOTS、device_agent_target）、`src/result_page.rs`（ResultPage）、`src/backups.rs`（nid）、`src/lib.rs`（stamp）及 hub/client/ledger/agent 全线使用。

### `crates/rumi-core/src/wire.rs`（116 行）
- 读取深度：全文读取（1–116 行）
- 职责：帧编解码。写侧在序列化过程中即卡 MAX_FRAME（不先分配整个载荷）；读侧超长帧用 `io::sink` 有界排空后返回可跳过错误，保住流边界。
- 关键类型/函数/常量：`frame_of(msg) -> io::Result<Bytes>`（L54，`FrameBody: io::Write` 边写边检上限，前 4 字节回填 LE 长度）；`write_msg`（L72）/`write_frame`（L82）；`read_msg<T>`（L99，注释明示非 cancellation-safe，须 pin 复用；`len > MAX_FRAME` 时 `copy(take(len), sink)` 排空，排不空返回 UnexpectedEof）；`skippable_frame(&io::Error) -> bool`（L88，JSON 错或已排空的超长帧可跳，未排空不可跳）；私有 `OversizedFrame{len,discarded}` 错误类型。
- 上下游：依赖 `crate::protocol::MAX_FRAME`、bytes、serde_json、tokio io；被 `client.rs::pump` 与 hub 连接读写、`src/hub/outbox.rs` 等使用。

### `crates/rumi-core/src/tcp.rs`（21 行）
- 读取深度：全文读取（1–21 行）
- 职责：给已连接 TcpStream 设 TCP_NODELAY 与短 keepalive，避免远程会话静默 ~30s 被断（旧 presence 间隔的教训写在注释里）。
- 关键类型/函数/常量：`TCP_KEEPIDLE: Duration = Duration::from_secs(10)`（tcp.rs:L10，首个探测前空闲 10s）；`TCP_KEEPINTVL: Duration = Duration::from_secs(5)`（tcp.rs:L12，探测间隔 5s）；`tune_socket(&TcpStream)`（L15，失败静默忽略）。
- 上下游：依赖 socket2、tokio；被 `client.rs::Client::connect` 与 hub 接受连接处调用。

### `crates/rumi-core/src/client.rs`（287 行）
- 读取深度：全文读取（1–287 行）
- 职责：连接已运行 hub 的异步 TCP 客户端：一个后台 `pump` 任务同时收发，出向 mpsc 有界队列，入向 unbounded；自动应答 DevicePing，可跳过坏帧，Drop 时 abort。
- 关键类型/函数/常量：`OUT_CAP: usize = 32`（client.rs:L17，出向队列容量）；`Join{name,token,agent,editor,silent,device,client_kind,session}`，构造器 `Join::chat`（phone、不占 agent/工作区）与 `Join::silent`（名字固定 "send"，只可 assign）；`Client::connect/connect_chat/connect_silent/join/say/say_to/dm/assign/assign_task_with/rename/send/recv`；`pump`（L234 起：`tokio::select!{biased}` 出向优先，`read_msg` future 被 pin 住跨 select 保持帧边界；收到 `ServerMsg::DevicePing` 即回 `ClientMsg::DevicePong`；`skippable_frame` 错误继续读，硬错误上报后断）。`recv()` 返回 `None`＝读端已停。
- 上下游：依赖 `crate::protocol`（valid_name/ClientKind/消息）、`crate::wire`、`crate::tcp`；被 `src/device_rpc.rs`（connect_silent）、`src/client/`（设备/执行端连接）及外部适配器使用。

### `src/lib.rs`（520 行）
- 读取深度：全文读取（1–326 行，含内联测试）
- 职责：应用 crate 根：声明全部 25 个私有模块；持有数据目录全局 OnceLock 与服务错误日志；提供文本裁剪/标题/哈希/模型回执解析等跨模块小函数；`cli_main` 建 tokio 多线程运行时并进入 `cli::run`。
- 关键类型/函数/常量：`static DATA: OnceLock<PathBuf>`（L30）；`set_data`（L50）/`data_dir() -> Option<&'static Path>`（L52，必须已设置）/`data_dir_or_default() -> PathBuf`（L56，回落 `cli::data_dir(None)`）；`service_log_path(dir,name)`（L64，`{dir}/log/service/{name}`）、`open_service_log`、`log_err`（写 `log/service/error.log`，行首 `protocol::stamp()`）、`log_err_here`、`short_path`（HOME→`~`）；`build_commit`/`build_title`（env `RUMI_BUILD_COMMIT`、`CARGO_PKG_VERSION`，`#[inline(never)]` 隔离增量编译）；`first_line`/`heading_line`/`one_line_ws`；`sha256_hex`；`parse_model_report<T>`（先剥 ```json 围栏整段解析，失败再试 `escape_control_in_strings`：只转义字符串字面量内裸控制字符；整段不是 JSON 时取自然话末尾的完整 JSON 对象（`trailing_json_body`，忽略尾随 ``` 围栏）重试，JSON 后还有别的正文则不认）；`model_report_present`（整段以 `{`/` 开头，或末尾有完整 JSON 对象）；`parse_truncated_model_report<T>`（输出被截断且截断点在字符串外时，由 `close_truncated_json` 补齐右括号/右方括号后再解析，字符串内截断不猜内容；自然话后面接截断 JSON 时先定位末尾对象）；`clip_prefix_with_ellipsis`（max 不含省略号）/`clip_head`（max 含省略号）/`clip_ends`（头尾各半夹 `…`）；`cli_main`/`run`/`init_rustls_crypto_provider`（ring provider，Once）。
- 上下游：`data_dir*` 被 limits、device_rpc、agent、hub 等全仓复用；`sha256_hex` 被 `health.rs` 用；`log_err*` 被 config.rs 等用；`cli_main` 由 `main.rs` 调。

### `src/main.rs`（3 行）
- 读取深度：全文读取（1–3 行）
- 职责：二进制入口，仅调 `rumi::cli_main()`。
- 关键类型/函数/常量：`fn main()`。
- 上下游：依赖 `src/lib.rs::cli_main`。

### `src/config.rs`（451 行）
- 读取深度：全文读取（1–451 行，含测试）
- 职责：rumi 自有配置与密钥的读取与回落：`{data}/rumi.config.json` 四节 + `{data}/rumi.key` 三密钥。三条约定：逐节独立解析（一节坏不连坐）、按需重读（不缓存，改完下轮生效）、新文件优先旧文件保留（双写提示一次）。报错只给键名与行列号，密钥值绝不外泄。
- 关键类型/函数/常量：
  - `CONFIG_FILE: &str = "rumi.config.json"`（config.rs:L27）；`KEY_FILE: &str = "rumi.key"`（L29，建议 0600）
  - 密钥映射：`LLM_KEY=("llm","llm.key")`（L31）、`HUB_TOKEN=("hub_token","hub.token")`（L32）、`GITHUB_TOKEN=("github","llm.token")`（L33）、`KEY_SOURCES`（L34）
  - 节与旧文件回落：`PERMISSIONS=("permissions",None)`（L36）、`PREFER_HUB=("prefer_hub",Some("prefer-hub.json"))`（L37）、`NOTIFY=("notify",Some("notify.json"))`（L38）、`RUNTIME=("runtime",Some("llm.json"))`（L39）、`TOOL_ROOTS=("tool_roots",None)`（L40）、`RULES=("rules",None)`（L43，笔记注入口径，见 `agent::rule_notes`）、`PROMPTS=("prompts",None)`（L46，可调提示词文案，见 `prompts::texts`）；后两者不进 `SECTIONS`（L49，show/migrate 管的 4 节）
  - `RUNTIME_FIELDS: [&str; 10]`（L47–58）：turn_log_active_max_bytes、turn_log_archive_max_bytes、log_total_max_bytes、card_goal_max_chars、rule_notes_preamble_max_chars、rule_notes_preamble_mode、rule_notes_section_lead_max_chars、rule_notes_scope、shell_timeout_secs、shell_timeout_max_secs
  - 函数：`section(dir,(name,legacy))`（每次重读文件，整份坏也只该节回落）、`Runtime` struct（`deny_unknown_fields`，`apply` 盖到 `agent::model_gateway::ChatConfig`；`log_total_max_bytes` 例外，由 `hub::prune::log_total_cap` 直接读本节并回落 `llm.json` 同名字段，不进 ChatConfig）、`runtime`/`runtime_with_legacy`（坏节整节回落 llm.json；`runtime_overlap` 报双写字段）、`secret`（缺失/空串/非对象一律 None 回落）、`hub_token`/`llm_key`（key_file 支持 `~/` 展开）/`github_token`、`read_legacy_key`、`describe_sources`（`rumi config show` 用）、`warn_once`（进程内同提示只出一次，写 stderr + error.log）。
  - 优先级实测：新文件节 > 旧文件（prefer-hub.json / notify.json / llm.json）> 内建默认；密钥 `rumi.key` > 旧密钥文件（hub.token / llm.key / llm.token）。`mcp.json`、`linked-devices.json`、`hub.token` 明确不并入。
- 上下游：依赖 serde_json、`crate::log_err_here`、`crate::agent::model_gateway::ChatConfig`；被 `src/cli/config.rs`（show/migrate）、hub/agent/notify/客户端配置读取方使用。

### `src/limits.rs`（139 行）
- 读取深度：全文读取（1–139 行，含测试）
- 职责：执行位上限的唯一解析处，hub 调度、池视图、客户端本地队列共用。读 `{data}/runtime/config/execution-nodes.json`（NotFound 回落旧位置 `{data}/execution-nodes.json`）：`{"default":8,"nodes":{"owner/device":2},"cron":1,"session":8}`；生效顺序＝本机节点名 > default > `BACKGROUND_SLOTS`；0 或非法配置报错不派发。
- 关键类型/函数/常量（全部限额数值）：
  - `CONFIG_FILE: &str = "execution-nodes.json"`（limits.rs:L13）
  - `CRON_SLOTS: usize = 1`（limits.rs:L16，cron 专用槽缺省固定 1，保证任务线永远有空槽）
  - 兜底 `rumi_core::protocol::BACKGROUND_SLOTS = 8`（protocol.rs:L1336）
  - `NodeLimits{default,nodes,cron,session}`（`deny_unknown_fields`）：`load`（缺文件当没配；default/cron/session/nodes 任一为 0 → Err）、`background(node)`（nodes[node] > default > 8）、`cron()`（缺省 1）；`session` 仅兼容解析与 0 值校验，对话 lane 不设容量上限，不再暴露限额读取
  - `background_limit(data,node)`：hub 现读现用，配错报错不派发
  - `LocalLimits`：客户端开机/`/reload` 读一次盘的快照；`background(person)` 用 `protocol::device_agent_target(person, stable_device, "")` 查表；配置坏返回 0（本机不起后台任务），`error()` 供提示
- 上下游：依赖 `rumi_core::protocol::{BACKGROUND_SLOTS, device_agent_target}`、`crate::client::device::stable_device`；被 hub 调度/池视图与客户端本地队列调用。

### `src/links.rs`（59 行）
- 读取深度：全文读取（1–59 行）
- 职责：文本中 URL 的提取与脱敏：剥去中英标点包裹后解析 http(s) 链接；query 键含敏感词时整段 query 丢弃。
- 关键类型/函数/常量：`without_sensitive_query(link)`（敏感 needle 列表实测 `["token","secret","sig","signature","auth","key"]`，键小写 contains 匹配，links.rs:L13）；`urls(text) -> impl Iterator<Item=reqwest::Url>`；私有 `clean_url_candidate`（trim 引号/括号/中英句读）。
- 上下游：依赖 reqwest::Url；调用方：`src/ledger/task/record.rs`、`src/task_ops.rs`、`src/hub/link_mcp.rs`。

### `src/note_name.rs`（20 行）
- 读取深度：全文读取（1–20 行）
- 职责：笔记名前缀语义：`R-`＝长期规则、`Archive-`＝归档；前缀须为 ASCII 字母 + `-` + 非空主题。
- 关键类型/函数/常量：`PREFIX_SEP: char = '-'`（note_name.rs:L1）；`stem`（剥 `.md`）、`prefix_badge`、`is_rule`（前缀忽略大小写等于 "R"）、`is_archived`（等于 "Archive"）。
- 上下游：无外部依赖；调用方：`src/agent/tools/note.rs`、`src/client/tui/notes.rs`。

### `src/result_page.rs`（19 行）
- 读取深度：全文读取（1–19 行）
- 职责：长结果按字节偏移分页，页边界落在 UTF-8 字符边界上，返回 `next_offset` 供续读。
- 关键类型/函数/常量：`PAGE_BYTES: usize = 16 * 1024`（result_page.rs:L3，每页 16 KiB）；`text_page(text, offset) -> Result<ResultPage,String>`（`floor_char_boundary` 收边；offset 非法或非字符边界报错）；`invalid_offset()`（错误文案「续读位置无效，请使用上次返回的 next_offset」）。
- 上下游：依赖 `rumi_core::protocol::ResultPage`；调用方：`src/hub/room_result.rs`（`RoomResult` 请求的应答）。

### `src/process_util.rs`（45 行）
- 读取深度：全文读取（1–45 行）
- 职责：进程/命令相关小工具：输出截断、shell 安全引用、可执行文件判定。
- 关键类型/函数/常量：`clip_output(bytes, max_chars)`（lossy UTF-8 + trim，超长截断加 `...(truncated)`）；`shell_quote`（单引号包裹，内部 `'` → `'\''`）；`shell_word`（纯 `[A-Za-z0-9-_./=:,@%+]` 免引号，否则 quote）；`is_executable_file`（unix 查 mode & 0o111，非 unix 恒 true）。
- 上下游：无 crate 内依赖；调用方：`src/update.rs`、`src/agent/llm.rs`、`src/agent/tools/mod.rs`、`src/cli/device.rs`、`src/integrations/tailscale.rs`、`src/executor.rs`、`src/executor/process.rs`。

### `src/health.rs`（76 行）
- 读取深度：全文读取（1–76 行）
- 职责：工具失败签名：工具名 + action + 归一化报错的 SHA-256 前缀，让「同一工具同一 action 同类报错」聚成同一签名（供失败健康监测）。
- 关键类型/函数/常量：`SIG_HEX_LEN: usize = 12`（health.rs:L4，签名取 sha256 hex 前 12 位）；`SIG_TEXT_MAX_CHARS: usize = 160`（health.rs:L6，归一化报错最多 160 字符）；`failure_sig(tool,action,error) -> String`（pub）；私有 `normalize_error`（中英引号内内容→`#`，含数字或 `/` 的词→`#`，其余词小写，空白折叠）、`is_word`、`closing`。
- 上下游：依赖 `crate::sha256_hex`；调用方：`src/agent/rig_hook.rs`。

### `src/backups.rs`（91 行）
- 读取深度：全文读取（1–91 行）
- 职责：损坏数据/配置迁移前的安全备份批次：目录仅当前用户可访问（0700），文件 create_new + 0600 + sync_all，写失败删除不完整备份。
- 关键类型/函数/常量：`Kind::{ConfigMigration, CorruptHistory}`（分别落 `{data}/log/backups/config-migrate/`、`{data}/log/backups/history-corrupt/`）；`Batch::new(data,kind)`（批次目录名 `{nid()}-{pid}`；已存在目录若 mode & 0o077 ≠ 0 拒绝使用；`log` 目录被非目录占位也拒绝）；`Batch::path`；`Batch::save(name,bytes)`（create_new 防覆盖，写后 sync_all，失败清理）。
- 上下游：依赖 `rumi_core::protocol::nid`；调用方：`src/cli/config.rs`（配置迁移）、`src/hub/history.rs`（hist.json 损坏时先备份再移开）。

### `src/device_rpc.rs`（122 行）
- 读取深度：全文读取（1–119 行）
- 职责：设备操作 RPC：hub 进程内直接走注入的 dispatch 闭包；进程外经 `Client::connect_silent` 连 hub 发 `ClientMsg::Devices`，按 request id 对齐 `ServerMsg::DeviceReply`，整体 8s 超时；超时文案明确「派发结果未知时不可直接重发」。
- 关键类型/函数/常量：`WAIT: Duration = Duration::from_secs(8)`（device_rpc.rs:L15，整个设备 RPC 的超时）；`static HUB_DISPATCH: Mutex<Option<HubDispatch>>`（`Arc<dyn Fn(DeviceAction,String,String,String)->Result<Value,String>>`）；`install_hub_dispatch`/`clear_hub_dispatch`（hub 启停时装卸）；`list_devices`、`reach_connection_status(target)`（DeviceAction::Ping，回 `{"hub_authenticated":true,"device":…}`）、`device_status(data,target)`（List 后按 device/target 精确过滤，不唯一即错）、`is_hub_unconfigured_error`（认「未配置 Hub 地址」）；私有 `request`（登录须先收 `ServerMsg::Ok`，`nid()` 作 request id）。`DeviceAction::Assign` 不经此文件：建卡只走 `rumi_task create`。
- 上下游：依赖 `rumi_core::client::Client`、`rumi_core::protocol::{ClientMsg,DeviceAction,ServerMsg,nid,DEFAULT_SOURCE}`、`crate::client::device::{rpc_target,HubCandidate}`、`crate::client::saved_name`、`crate::data_dir_or_default`；调用方：`src/hub/mod.rs`（install / clear）、`src/cli/device.rs`（device_status）、`src/reach.rs`（list/probe 的传输层）。

### `src/reach.rs`（30 行）
- 读取深度：全文读取（1–30 行）
- 职责：reach 的唯一入口——名册、探活、远端命令。传输细节（Hub 设备 RPC、tailscale ssh）收在本文件之下，调用方只见 reach，不接触 device/tailscale 概念。派单不在此列：卡只由 `rumi_task create` 建（目标必填、dispatch 可选；旧 acceptance 参数只并入目标正文，不再作门禁），reach 只负责把目标找出来。
- 关键类型/函数/常量：`list()`（L11）＝可达目标名册（含可派单的 agents target）；`probe(target)`（L16）先走 Hub，只有「未配置 Hub 地址」直接报错，其余失败回落 ssh 探一次，回执带 `route: hub|ssh_fallback`（回落时附 `hub_error`）；`ssh(target,command,timeout)`（L28）带硬超时的远端命令。
- 上下游：依赖 `crate::device_rpc`（list/probe）与 `crate::integrations::tailscale`（reach_probe/ssh_exec）；被 `agent/tools/reach.rs`（模型工具面）与 `cli/channel/mod.rs`（人工通道）共用，路由策略只此一份。

### `src/dsbot.rs`（422 行）
- 读取深度：全文读取（1–422 行）
- 职责：DS-Bot 通道——从 Rumi 往 DS-Bot 发消息，并区分两类：通知写 Bot 长期记忆（`POST /v1/bots/{bot}/memory`，静默不唤醒）；任务走 chat 接口（`POST /v1/bots/{bot}/messages`，唤醒 Bot 跑一轮，回一个 run）。信封前缀 `[通知]`／`[任务]` 在本模块统一加；`GET /v1/bots` 列 Bot，`GET /v1/runs/{id}` 查任务结果。**不带 `mode: task`**：DS-Bot 已退役该模式，带上会被 410 拒。
- 关键类型/函数/常量：`SECTION = ("dsbot", None)`（`rumi.config.json` 的 `dsbot` 节：`base_url` 必填、`bot` 可选默认目标）；令牌 `rumi.key` 的 `dsbot` 键；环境变量 `DS_BOT_API_BASE`／`DS_BOT_API_TOKEN` 可覆盖。`Settings`、`settings(dir)`、`resolve(…)`（纯函数，缺项报错指名写哪里）、`resolve_bot`（参数优先、其次配置）、`TASK_PREFIX`／`NOTICE_PREFIX`／`NOTICE_TOPIC`、`enveloped`（已有前缀不重复加）、`task_body`（wait ≤ 60s，无 `mode`）、`notice_body`、`encode_segment`（路径段 %XX）、`error_summary`（取 api code/message，否则截 300 字）；`bots`／`notice`／`task`／`run` 四个 async 调用，30s 超时、不跟随重定向、Bearer 鉴权。
- 上下游：依赖 `crate::config::{section, secret}`、`reqwest`；被 `agent/tools/dsbot.rs` 使用；单测含 axum 起的本地 mock 网关（两端口径、Bearer 头、403 回执）。

## 本组要点 · 01a（供主文档）

- **帧协议实测**：4 字节小端长度 + 单 JSON（`t` 标记）；`MAX_FRAME = 16 * 1024 * 1024`（16 MiB，protocol.rs:9）；`MAX_IMAGE_BYTES = 10 * 1024 * 1024`（10 MiB，仅 PNG，protocol.rs:10）。超长帧读侧有界排空后可跳过（wire.rs），写侧序列化中途即断（`frame_of`）。任务快照走 `tasks_packed`：JSON→gzip(fast)→base64，解压 take(MAX_FRAME+1) 防炸弹（protocol.rs:1540/1551）。
- **心跳/保活实测**：hub 每 `SESSION_KEEPALIVE = 10s` 向所有连接广播 `DevicePing`（src/hub/mod.rs:41、:201，本组外核实），`rumi-core` 客户端 pump 自动回 `DevicePong`（client.rs）；TCP 层 `TCP_KEEPIDLE = 10s`、`TCP_KEEPINTVL = 5s` + NODELAY（tcp.rs:10/12）。设备探测 `PROBE_WAIT = 3s`（src/hub/devices.rs:8，本组外核实）；设备 RPC 整体超时 `WAIT = 8s`（device_rpc.rs:15）。本组未见租约（lease）常量。
- **队列/长度上限实测**：`BACKGROUND_SLOTS = 8`（protocol.rs:1336，配置兜底）；`CRON_SLOTS = 1`（limits.rs:16）；`CRON_QUEUE_GRACE_MS = 30_000`（protocol.rs:1339，超时落 `QUEUE_SKIPPED = "排队超时已跳过"` → paused）；`SESSION_CALL_BUDGET = 2`（protocol.rs:1464，只观测不中断）；`NOTICE_CHARS = 80`（protocol.rs:1829）；结果分页 `PAGE_BYTES = 16 * 1024`（result_page.rs:3）；客户端出向队列 `OUT_CAP = 32`（client.rs:17）；失败签名 `SIG_HEX_LEN = 12` / `SIG_TEXT_MAX_CHARS = 160`（health.rs:4/6）；名字 1–24 字符（`valid_name`，protocol.rs:1809）。
- **配置读取优先级**：`{data}/rumi.config.json` 节 > 旧文件（prefer_hub→prefer-hub.json、notify→notify.json、runtime→llm.json；permissions/tool_roots 无回落）> 内建默认；密钥 `{data}/rumi.key`（llm/hub_token/github）> 旧文件 llm.key/hub.token/llm.token（config.rs:27–47）。逐节独立解析、每次重读、双写提示一次。执行位配置 `runtime/config/execution-nodes.json` > 根目录旧位置 > `BACKGROUND_SLOTS`，0 值报错不派发（limits.rs）。
- **落盘路径**：房间/DM 历史 `{data}/hist.json`（写经 `hist.json.tmp`，损坏先备份到 `{data}/log/backups/history-corrupt/{nid}-{pid}/`，src/hub/history.rs:187–327，本组外核实）；配置迁移备份 `{data}/log/backups/config-migrate/`（backups.rs）；服务错误日志 `{data}/log/service/error.log`（lib.rs `log_err`）；cron 定义 `log/cron/<id>.json`（protocol.rs `CronSave` 注释）；更新标记 `{data}/runtime/*.update-ready`（src/update.rs:191–202，本组外核实；本组未发现 runtime/*.json 心跳文件，心跳走线上 DevicePing/Pong 而非落盘）。
- **数据目录解析**：`set_data`/`data_dir`（必须已设置，返回 Option）/`data_dir_or_default`（回落 `cli::data_dir(None)`）都在 `src/lib.rs`（L48–59）；最终解析 `cli::data_dir`（src/cli/mod.rs:947）：`--data` 参数 > 环境变量 `RUMI_DATA` > `$HOME/.rumi` > 相对路径 `data`。
- **身份判据三分**（protocol.rs）：`same_agent` 只管显示归属（owner/`*` 不参与比较）；`same_requester_identity` 管控制权限（认 rumi/llm 别名，不认 owner 通配）；`matches_runner_target` 管回执等待（仅 expected 侧 owner 可为 `*`）。地址 `owner/device/agent` 三段，`device_agent_target` 对空白与 `/%@` 做 %XX 转义。
- **兼容性口径**：`Phase`/`ClientKind` 用 `#[serde(other)]` 吞未知值不断线；旧 hub 两槽池自动补第三槽；旧历史无 tag 时仅按固定回执句回退归类（`legacy_tag`），不做自然语言意图推断。

---

本组覆盖 Rumi 内核中「执行器是谁、怎么跑」与围绕部署运维的六个支撑模块。执行器身份与配置由 `src/executor.rs` 及其三个子模块（`configuration.rs` 运行方式切换、`duty.rs` 职责文件、`process.rs` 受控进程通道）管理：每个执行器是数据目录 `executors/<id>/` 下的一份 `executor.json` 清单，后端分为本机回合（turn）、本机 headless 子进程、process 白名单命令、Python 适配器（外部注入契约）与 external 席位五类，Hub 决定实际运行位置。`src/update.rs` 实现源码自更新：fetch 与预编译并行、ff-only 快进、双 sha 校验后原子替换二进制并重启过期 runner/hub；`src/repo_policy.rs` 管任务 worktree 的建立、登记、交付物定位、落地（land）、done 收尾自动回收与运维清理（prune），并提供 `~/.rumi/runtime/cargo-target/<hash>` 共享编译目录及 7 天过期产物清理。`src/notify.rs` 是持久化 webhook 外发队列（确认/任务状态两类事件，指数退避、崩溃后不盲重放）；「琢磨」联想（mull）已整体退役，读写代码已删。`src/device_state.rs` 采集部署状态（源码 HEAD、release 二进制、进程注册表）并周期上报；`src/hub_tunnel.rs` 用 SSH 控制主连接建本机端口转发隧道；`src/task_ops.rs` 是任务卡读侧投影与「手动继续」请求编码的共享层。

### `src/device_state.rs`（546 行）
- 读取深度：全文读取（1–546 行）
- 职责：采集本机部署状态（仓库 HEAD/脏度/落后 origin/main 计数、release 二进制版本与 sha、runtime 进程注册表），生成 `DeploymentState` 并作为 `ClientMsg::DeviceStatus` 周期上报 Hub；同时提供进程注册（写 `runtime/<pid>.json`，Drop 时删除）。
- 关键类型/函数/常量：
  - `capture()`（L9）：以 `LC_ALL=C` 运行外部命令（git/cargo/ps），失败只报操作与退出码，不泄露 stderr 中可能的凭据。
  - `release_path()`（L39）：`cargo metadata --no-deps` 取 `target_directory`，拼 `release/rumi<EXE_SUFFIX>`；`release_version()`（L55）跑 `--version`；`release_commit()`（L60）从版本串提取 ≥7 位十六进制 sha，截最多 12 位。
  - `process_start(pid)`（L95）：`ps -p <pid> -o lstart=` 取进程启动时间，仅自身 PID 用 `OnceLock` 缓存（防 PID 复用误判）；`process_starts()`（L127）批量 `ps -axo pid=,lstart=`。
  - `Registration::new(data, role)`（L147）：写 `ProcessState{role,pid,version,sha,started_at,started_at_ms}` 到 `<data>/runtime/<pid>.json`（先 `.pending` 再 rename），`Drop` 删除；`is_registered_hub()`（L211）校验 role=="hub" 且启动时间一致；`registrations()`（L219）只认文件名为纯 pid 的 `.json`。
  - `worktree_status()`（L264）：`git status --porcelain=v2 --branch --no-ahead-behind` 解析分支/HEAD/脏度；`collect_with_release()`（L305）汇总为 `DeploymentState`，进程行以注册表 started_at 匹配 `scan_runtime_processes` 的扫描结果。
  - `report()`（L397）：tokio 任务每 **30 秒**（L403 `Duration::from_secs(30)`）采集并经 mpsc 发 `status_message()`（L379，附 `local_update_snapshot` 的 sha/update_state/update_error）；`Reporter` Drop 时 abort。
- 上下游：依赖 `rumi_core::protocol`（BinaryState/DeploymentState/ProcessState/RepositoryState/ClientMsg）、`crate::client::device`（resolved_update_repo/scan_runtime_processes/local_update_snapshot）；被 `update.rs`（source_head_sha/worktree_status/collect_with_release/release_version/release_commit）与客户端设备上报调用。

### `src/hub_tunnel.rs`（300 行）
- 读取深度：全文读取（1–300 行）
- 职责：用系统 `ssh` 的控制主连接（`-M -S <socket>`）建立到远端 Hub 的本机 TCP 端口转发隧道，状态落盘可查；仅 Unix 支持 connect。
- 关键类型/函数/常量：
  - `Tunnel{destination, local_port, remote_port}`（L11，`deny_unknown_fields`），序列化到 `<data>/runtime/hub-tunnel/state.json`；兼容旧目录 `<data>/hub-tunnel`（L22 `tunnel_dirs` 返回新旧两处）。
  - 锁文件 `<data>/runtime/hub-tunnel.lock`（L27）：connect 独占锁、status 共享 try_lock，撞独占锁时报 `"starting"` 而非 stale。
  - `control_dir()`（L38）：以 `control` socket 存在判定活动隧道；新旧目录都有控制路径时报错不自动选择。`control()`（L51）执行 `ssh -S <socket> -O check|exit -- <dest>`。
  - `status()`（L75）：返回 running（含 destination/host=127.0.0.1/port/remote_port，`hub_authenticated: null`）/ stale / stopped / starting。
  - `connect()`（L134，unix）：端口须 1–65535；`crate::integrations::tailscale::resolve_destination` 解析目标；目录 0o700、state.json 0o600；ssh 参数 `-f -N -M -S`、`BatchMode=yes`、**ConnectTimeout=10**（L202）、`ExitOnForwardFailure=yes`、**ServerAliveInterval=30**（L206）、**ServerAliveCountMax=3**（L208）、`-L 127.0.0.1:<local>:127.0.0.1:<remote>`。失败时只有控制 socket 不存在才清理目录（绝不动可能还活着的 socket）。`clear_stale_dir()`（L113）只清「仅含 state.json」的残留目录。
  - 非 Unix `connect` 直接报「SSH 隧道目前仅支持 Unix」（L235）。
- 上下游：依赖 `crate::integrations::tailscale`（目标解析）与外部 ssh 二进制；被 CLI/Hub 的 tunnel-connect/tunnel-status 操作调用。

### `src/notify.rs`（774 行）
- 读取深度：全文读取（1–774 行）
- 职责：任务**结案**事件的持久化 webhook 外发队列（`EventKind` 只剩 `TaskStatus`，`task_status()`（L120）仅在 `Done` 时发，todo/doing 过程态不打扰订阅方；旧「待确认」事件已随确认链路移除）：事件按 hook 去重入队落盘，后台线程带指数退避投递，崩溃恢复后不确定态不盲重放；同时向桌面通知通道转发 TaskNotice。
- 关键类型/函数/常量：
  - **`MAX_ATTEMPTS: u32 = 6`（L14）**、**`REQUEST_TIMEOUT = 10s`（L15）**；HTTP 客户端禁 redirect（L284）。
  - 配置 `Config{hooks: Vec<Hook>}`，`Hook{name,url,headers,events}`；`config()`（L56）优先读合并配置 `rumi.config.json` 的 notify 节，无则回落 `notify.json`；URL 须无内嵌凭据的 http(s)，headers 标 sensitive，一切报错脱敏。事件名只有 `confirmation` / `task_status`。
  - `Event{task_id, created_ms, hub, #[serde(flatten)] kind}`（L102）；`EventKind` 只剩 `TaskStatus{status,dispatch_id}`（L112/L113，旧 Confirmation 事件与 awaiting_verification/needs_orchestrator 字段已移除）。`Event::task_status`（L120）只在状态变化、未删除且未归档迁移、且新状态为 Done（结案）时产生；todo/doing 过程态不发通知。
  - **队列路径 `outbox()`（L174）：`<data>/runtime/notify/outbox/`，旧布局 `<data>/notify/outbox` 存在且新目录不存在时沿用**。文件名 = `sha256_hex(outbox_key)` + `.json`；confirmation 去重键 `[task_id,question_id,version,hook]`（保持旧格式），task_status 键含 status/dispatch_id/created_ms。目录 0o700、文件 0o600，写 `.tmp` + fsync + rename。
  - `deliver()`（L288）：每文件 `.lock` try_lock 防并发；状态机 pending→sending→delivered/failed；**sending 中断恢复为 `uncertain`，永不重发**；失败退避 `next_ms = updated_ms + 1000 * 2^(attempts-1)`（L344），6 次后 failed。
  - `saved()`（L405）：账本保存钩子，经全局 `SUBSCRIBERS`（按 data 目录 keyed）把事件送 mpsc；`start()`（L436）起 `rumi-notify` 专用线程；`run_worker()`（L474）1 秒 recv_timeout 轮询，配置恢复后（recovery）从账本全量补建 confirmation 事件；hub 标识取 `stable_device`。
  - `status()`（L556）按 updated_ms 倒序取 **20** 条（L659）；CLI `entry()`（L583）：`rumi notify status` / `rumi notify test [--name N] [--event confirmation|task_status]`，test 用 `notify-test-<nid>` 假卡同步投递到终态。
- 上下游：依赖 `crate::ledger::task`（TaskRecord/TaskStatus/matching）、`crate::config`（NOTIFY 节）、`crate::client::device::stable_device`、reqwest；被账本写回路径（saved）与 CLI 调用，desktop 通道供 TUI 桌面通知。

### `src/update.rs`（916 行）
- 读取深度：全文读取（1–916 行）
- 职责：CLI/TUI 共享的自更新与重载：从主仓 origin/main ff-only 更新源码、cargo release 编译、双重 sha 校验后原子替换 PATH/当前二进制，并按需重启过期 runner 与本机 hub；另提供延后重载 worker（等 hub 空闲）。
- 关键类型/函数/常量：
  - **`RUMI_BIN_NAME = "rumi"`（L10）**、**`PROTECTED_HUB_PORT: u16 = 18787`（L11）**：`protected_deployment()`（L668）/`protected_hub()`（L675）保护 18787 部署（端口、preferred hub、数据目录路径含 `18787` 组件均算），更新直接跳过。
  - `UpdateOptions{restart, progress}`；`UpdateProgress` 3 阶段（不重启）或 4 阶段（重启），stderr 打印累计秒数。
  - 主流程 `build_and_install()`（L256）：① 主仓须在 main 且干净，否则拒绝；② **编译前 `repo_policy::prune_build_caches(repo)` 清过期产物**；③ `git fetch origin main` 线程与当前 HEAD 的 `build_release` **并行**（网络等待藏进编译、预热增量缓存）；④ `checkout_fetched_main()`（L127）只 `merge --ff-only` 到已 fetch 的精确 sha（40/64 位十六进制校验），快进后再核 HEAD；⑤ HEAD 变了才重编，否则用预编译产物；⑥ `validate_install_commit()`（L418）：源码 HEAD == 期望 sha 且 release sha 前缀匹配 HEAD，缺一不安装。
  - `build_release()`（L358）：`cargo build --release --message-format=json-render-diagnostics`，`built_release_path()`（L377）从 compiler-artifact 消息里取 name=="rumi" 且 kind 含 "bin" 的 executable，多个产物报错。
  - `resolve_install_target()`（L779）：PATH 上第一个可执行 `rumi`（须原生二进制，`is_native_binary` L815 检查 ELF/Mach-O magic）优先，否则当前 exe；`install_binary()`（L855）：同尺寸先 32 KiB 分块比较（L841），字节相同跳过；否则同目录临时文件复制 + 保权限/保 mtime + fsync + rename 原子替换。
  - 重启：`restart_outdated_hub()`（L235）经 `hub_action()`（L693）比较构建时间戳（`build+<ts>` 格式），更新则 `reload_hub_force`；`cli::restart_outdated_runners` 重启过期 runner。
  - `worker()`（L714）：4 参数（data/pid/expected_build/lstart），stdin 读 token，`reload.lock` try_lock 防重；`wait_until_idle()`（L750）每秒轮询，PID 或 build 变化即放弃，`active_running_jobs==0` 才 force reload，**上限 86400 秒（24 小时，L757）**。
  - `reload()`（L630）：`/reload` 只支持 loopback hub；`cleanup_legacy_update_state()`（L157）清 `update-activate.json`/`activation.lock`/`rumi-update.json`、git 公共目录里的 `rumi-update.{json,lock}` 与 `runtime/*.update-ready`；`path_binary()`（L648）PATH 找原生 rumi，非原生（脚本包装）回落当前 exe。
- 上下游：依赖 `device_state`（HEAD/脏度/版本采集）、`repo_policy`（prune_build_caches/absolute_common_dir）、`crate::cli`（data_dir/reload_hub_force/HubMeta/restart_outdated_runners）、`crate::client::device`（update_repo_candidate/primary_repo_and_common_dir/collect_runtime_processes）；被 CLI update/reload 命令与 TUI 调用。

### `src/repo_policy.rs`（1624 行）
- 读取深度：全文读取（1–1556 行）
- 职责：仓库任务的 Git 工作区策略：任务分支/worktree 的建立与预检、登记与交付物定位、共享编译目录与过期产物清理、在 worktree 内 rebase+push 落地（land）、卡 done 收尾时的 worktree 自动回收、以及只清「登记且终态干净已推」的运维 worktree prune；并提供仓库根 `AGENTS.md` 读取（供派单提示词注入）。
- 关键类型/函数/常量：
  - 仓库根 `AGENTS.md`：`worktree_root(cwd)`（L1611）用 `git rev-parse --show-toplevel` 取根（不回落到 exe 所在仓库）；`agents_md(cwd)`（L1620）读根目录 `AGENTS.md` 正文，不在仓库里、缺文件或空白则 None——派单提示词只在仓库卡注入（`prompts::task::agents_section`）。
  - `task_branch()`（L5）= `task/<task_id>`；**`task_worktree_path()`（L9）= `<repo_root>/.worktrees/<task_id>`**（id 只允许字母数字-`_`）；旧布局 `../<name>-worktrees/<task>`（L22）仅用于 prune 认旧登记。
  - `preflight()`（L215）：仓库卡必须在 linked worktree 的 `task/<id>` 分支上执行；`prepare_task_worktree()`（L229）要求主仓在 main（主仓只 pull+build），fetch --prune 后从 `origin/task/<id>`（存在时）或 `origin/main` 建 worktree，新分支 `push -u origin`；`prepare_local_task_worktree()`（L234）允许已在 worktree 内直接复用。
  - **共享编译目录 `cargo_target_dir()`（L354）= `$HOME/.rumi/runtime/cargo-target/<sha256_hex(git-common-dir)>`**；`llm_cargo_target()`（L359）仅在 linked worktree 且 `task/` 分支时启用（`CARGO_TARGET_DIR` 环境变量优先），`shared_cargo_target()`（L378）不要求分支，主仓与全部任务 worktree 共用同一哈希目录。`engine_cargo_target()`（L409）供 voice 引擎进程启动时用：进程按仓库复用、环境变量首次启动钉死，故同仓全部 linked worktree（不限 `task/` 分支）都解析到共享目录。`voice_engine_anchor()`（L387）返回（进程启动目录，池键身份）：仓库内锚定主 checkout（`git worktree list` 首条，bare 回落原目录），池键用规范化 common dir。
  - **`prune_build_caches()`（L475）：`MAX_AGE = 7*24*60*60 秒（7 天，L476）`**，对本地 target（env 或 `repo/target`）与共享目录各跑 `prune_stale_build_artifacts()`（L422）：只动 `debug|release` 下 `deps/build/.fingerprint/incremental` 四类子目录，按条目内最新写入时间判过期（`newest_write` L453，符号链接不跟随），返回释放字节数；最终二进制不碰。
  - `WorktreeGuard`：`<git-common-dir>/rumi-worktree-lock` 目录锁，**等待上限 60s、重试间隔 250ms**，撞锁重试、非撞锁立即失败。取锁即在锁内登记 `holder.json`（持锁 PID，登记失败即释放报错）；撞锁时每 5s 探活一次（`ps`/`tasklist`，查不到按活处理）：持锁进程已死的残留锁立即接管（重启/被杀不再卡死任务），活锁绝不自动移除；无元数据的遗留锁按目录年龄兜底（30s 宽限，防误删正在登记的活锁）。
  - 登记 `register_worktree()`（L616）：`<git-common-dir>/rumi-worktrees/<task>.json` 存 `ManagedWorktree{task,repo,path,data}`（全 canonicalize），归属冲突保留目录报错。
  - 交付物读侧：`registered_worktree_output()`（L646，内部 `registered_worktree_output_from` L658）严格校验登记归属+preflight+canonicalize 后路径不逃逸，任一校验不过返回 None；旧 `registered_worktree_output_lenient` 宽松回落已移除。
  - **done 自动回收 `reclaim_done_worktree()`（L706）**：由 `hub/jobs.rs::maybe_finalize` 与 `ledger/control.rs::record`（stop 结案）在卡落成 done 后调用。按登记反查仓库与 worktree，校验归属+preflight；`status --porcelain --untracked-files=all` 非空则保留目录与分支，只记一条内部日志；干净则非阻塞取 worktree 锁后 `git worktree remove`、删登记、`git branch -D task/<id>`。任何失败只记 `log/service/error.log`，不阻塞 done 落盘、不发房间消息、不进巡检或回执正文。
  - `land()`（L1156）：只能在任务 worktree 内、非 main、工作区干净；fetch 后 `rebase origin/main`（冲突自动 abort）再 `push origin HEAD:main`；主 checkout 不做 merge。
  - `worktree_entry()`（L1188）CLI：`rumi worktree land` / `rumi worktree prune [--repo 主仓] [--apply]`；prune 是运维盘点/清理入口，日常回收已由 done 收尾自动完成。prune 默认 dry-run 不联网，`--apply` 才 fetch --all --prune 并二次核 `prune_reason()`（L1076：归属匹配、任务快照 `log/task/<id>.json` 状态为 done/cancelled/failed、`lsof -d cwd` 无活跃工作目录、`status --porcelain --untracked-files=all` 干净（不带 --ignored）、HEAD 已被某远端分支包含）后 `git worktree remove` 并删登记；未登记 worktree 一律保留。
- 上下游：依赖 `crate::cli::data_dir`、`crate::sha256_hex`、`crate::log_err`、外部 git/lsof；被 hub 派发（建 worktree）、hub 收尾与 ledger control（done 自动回收）、执行端（preflight/llm_cargo_target）、交付读侧（registered_worktree_output）、`update.rs`（prune_build_caches）与 CLI worktree 命令调用。

### `src/task_ops.rs`（331 行）
- 读取深度：全文读取（1–341 行）
- 职责：任务卡读侧投影与共享请求编码：`rumi_task` 工具、hub 派发与 TUI 共用的看板/进度视图、外部链接登记、卡面显式命令解析与「手动继续」请求编解码；不连 hub、不打印、不解析自然语言意图。
- 关键类型/函数/常量：
  - `progress_view()`（L38）：状态取 `status` 三态（待开始/在跑/完成），headline 按 `display_steps` 汇总 `done/total 步 · 第N步 …`，结论取 result 的 conclusion 或最后一个 Done 步骤 summary；任务卡不另存进度。
  - `Board{todo, running, done}`（L98）；**`DONE_HARD_MAX: usize = 20`（L135）**，`board_data()`（L138）done_limit 缺省 0（不返回已完成），归档搬走的卡不上板；不再有待验收组（acceptance 已随验收链路删除）。
  - `links_note_first()`（L126）：背景索引 note 链接排前；`link_task()`（L165）登记 `TaskExternalLink`，open 缺省 `rumi task show <id>` 并经 `without_sensitive_query` 脱敏。
  - **`CONTINUE_ACTION = "task_continue"`（L195）、`CONTINUE_PREFIX = "RUMI_TASK_CONTINUE "`（L196）、`CONTINUE_FROM = "[rumi continue request]"`（L197）、`CONTINUE_SUBMISSION_PREFIX = "manual-continue:"`（L198）、`THREAD_KIND = "thread"`（L272）**。
  - `card_command()`（L207）：只认显式 `/reassign <执行器> [交接说明]`（`CardCommand` 仅 `Reassign` 一个变体，L200）；`/verify`、`/close` 与普通中文跟进语（含「验收/补验/复核验收」）都不算命令（负例测试 `ordinary_followups_are_not_task_commands` L228）。旧 `/verify`、`/close`/`/结案` 已随验收链路移除。
  - `ContinueRequest{task_id,kind,session_id,open,text,previous}`（L234）：`encode()` 前缀+JSON 单行；`continue_request()`（L274）取最近一条 `kind=="llm"` 且 `open=="llm --resume <id>"` 的链接续接执行器会话，无则 kind=thread 在任务线开新一轮；retired adapter 拒绝；`prompt()` 带上一轮结论。`continue_message()`（L311）编码为 `ClientMsg::TaskEvent{action: task_continue}`。
  - `resolve_task_id()`（L320）/`resolve_task_alias()`（L327）：卡号 → owner 别名 → 唯一 dispatch_id 匹配 → 旧账本行 owner。
- 上下游：依赖 `crate::ledger::{task, control, task_fold}`、`crate::agent::llm::one_line`、`crate::prompts::task`、`crate::links`、`rumi_core::protocol`；被 `agent/tools`（rumi_task）、hub 派发与 TUI 共用。

### `src/executor.rs`（1100 行）
- 读取深度：全文读取（1–1091 行）
- 职责：执行器身份与配置的核心：`executors/<id>/executor.json` 清单的读写、身份投影（backend 分类）、职责/用法/权限动作、headless 命令与 Python 适配器解析、link_rules 汇总与运行时探活；清单由设备持有，设备入会用 `cards()`/`card()` 生成摘要上报；Hub 只在内存保存投影并决定派发与运行位置。
- 关键类型/函数/常量：
  - **`HEADLESS_TRANSPORT_ARGS = ["--headless", "--stdio"]`（L20）**：command 为裸程序名时自动补的传输参数。
  - **`Manifest`（L50）即 executor.json 结构**：`id`（须与目录一致）、`display_name`（≤40 字）、`description`（≤200 字）、`usage`（展示时截 1000 字，L244）、`rules_scope`（小写无空白）、`command: Option<HeadlessCommand>`（Program 裸路径或 Argv 数组，untagged）、`inherit_mcp: Option<bool>`（缺省：Program 形式 true、Argv 形式 false，L92）、`process: Option<Process>`、`version: Option<Vec<String>>`（探活 argv，任何后端可用，≤32 参数、单参 ≤2048 字节、禁 NUL）、`actions: BTreeMap<String, ExecutorAction{description, command}>`、`session_only: Option<bool>`、`link_rules: Vec<LinkRule>`、`local: bool`、`archived: bool`，`#[serde(flatten)] extra` 收纳 **`adapter`（Python 脚本相对路径）、`env_files`（名称→相对路径映射）、`duty`（职责文件相对路径）、`session_options`（原样透传给执行器会话的 JSON 对象，内核不解释）**。
  - **后端种类（`Identity::from`，L118–131）**：`session_only` → **"session"**；local+command → **"headless"**；local 无 command → **"turn"**（本机回合）；非 local 有 process → **"process"**；extra 含 adapter → **"adapter"**（Python）；否则 **"external"**（外部席位）。内置 `RUMI` 缺省 local turn（`builtin()` L166），不可归档、必须保留本机回合后端。
  - 清单读写：`directory()`（L467）= `<data>/executors/<id>`；`read_manifest()`（L471）校验 `safe_id`（L459：禁 `.`/`..`/反斜杠/控制字符）；`write_manifest()`（L534）0o600 临时文件 + rename（更新）或 hard_link（新建防覆盖）。
  - `executor_actions()`（L262）：动作须显式权限 **`executor_action/<id>/<name>`**（L274，`perm::load(Lane::Session).explicitly_allows`）且 command[0] 为绝对路径。
  - `change_identity()`（L288）：Update（duty/rules_scope/display_name/description/version，`Some([])` 清 version）/ Process / Archive；`create_identity()`（L354）拒绝保留 id；`require_task_executor()`（L254）session-only 执行器禁止建卡派单。
  - `test_runtime()`（L393）探活优先级：version argv 实跑 → process.probe 实跑 → headless 只查命令文件存在（返回 transport_argv，不启动）→ adapter 只验文件解析 → 其余报未配置本机运行方式。
  - **Python 适配器契约**：`PythonAdapter{directory, script, runtime, env_files}`（L601）；`resolve_python_adapter()`（L616）要求 adapter/env_files 都是实例目录内相对文件（canonicalize 后不得逃逸），通用执行端固定为 **`<data>/executors/_runner/executor.py`**（L658，缺失即「任务未执行」）。
  - `ExecutorCommand{bin, args, inherit_mcp, session_options}`（L672）+ `execution_command()`（L680）：headless 会话启动参数；session_options 须为对象否则报错。`local_process()`（L374）：非 local 未归档且仅配置 process 一种方式。
  - `load_link_resolver()`（L185）：汇总所有清单的 link_rules，按 executor.json mtime+id 排序决定优先级，无效规则记日志跳过；`identities()`（L175）注入内置 RUMI；`list_active_names`/`is_registered_active`/`is_archived_name`/`has_local_turn_manifest`（L581–599）供派发与展示查询。
- 上下游：依赖 `rumi_core::protocol`（is_rumi/valid_name/RUMI）、`crate::presentation::links`（LinkResolver/LinkRule）、`crate::security::perm`、`crate::prompts::duty`、`crate::process_util`；子模块 configuration/duty/process；被 hub 派发（execution_command/python_adapter/local_process）、agent 工具层（executor 工具接口）、TUI 展示调用。

### `src/executor/configuration.rs`（198 行）
- 读取深度：全文读取（1–198 行）
- 职责：执行器运行方式（Runtime）的查看与切换：把清单映射为五类 Runtime 展示，`set` 互斥地改写 command/process/adapter/local 字段；另提供 executors 目录浏览与归档恢复。
- 关键类型/函数/常量：
  - **`Runtime` 枚举（L12，serde tag="kind" snake_case）**：`Turn`（本机回合）、`Headless{command, inherit_mcp}`、`Python{adapter, env_files}`、`Process{process}`、`External`。
  - `files()`（L47）：只允许 executors 内相对路径（逐级 symlink_metadata 校验普通目录，`confined_directory` L29），**目录超 200 项报错（L70）**。
  - `checked_manifest()`（L77）：safe_id + RUMI 归一化 + executors/实例目录/executor.json 均须普通目录/文件，再走 `managed_manifest`。
  - `read()`（L105）：按 process → command → extra.adapter → local → external 的优先顺序投影 Runtime，返回 `{identity, runtime, version}`。
  - `set()`（L146）：RUMI 只许 Turn/Headless；切换前清空 local/command/inherit_mcp/process/adapter/env_files；Headless 保留原 inherit_mcp、Python 保留原 env_files（未显式给时）并当场 `resolve_python_adapter` 验证、Process 走 `validate()`。
  - `restore()`（L137）：archived=false 后 save。
- 上下游：use 父模块 `super::{directory, managed_manifest, save, HeadlessCommand, Identity, Manifest, Process}` 与 `resolve_python_adapter`；被 CLI/Hub 的 executor config/set/files/restore 操作调用。

### `src/executor/duty.rs`（149 行）
- 读取深度：全文读取（1–149 行）
- 职责：执行器职责文件（duty.md）的读写与提示词组装：职责路径可由清单 `extra.duty` 指定但必须在实例目录内；内置 Rumi 职责优先软链到源码仓文件，否则写内嵌文本。
- 关键类型/函数/常量：
  - `normalized()`（L10）：`rumi-tui` 与 is_rumi 变体归一为 `RUMI`；`path()`（L18）缺省 `executors/<id>/duty.md`，extra.duty 相对路径须全 Normal 组件且 canonicalize 后不逃逸实例目录。
  - `load()`（L45）/`read_duty()`（L53）：空白内容视为无；只按 id 读文件，不要求 `executor.json` 存在，未登记的设备座位（如 `mac`）同名目录一样生效。`write()`（L66）逐级 ensure_directory（拒绝非目录 symlink），目标非普通文件不覆盖。
  - `sync_duties()`（L81）：Rumi 无职责时，Unix 下先试软链 `<repo>/prompts duty 路径（duty::RUMI_DUTY_PATH）`（仓库根经 `primary_repo(CARGO_MANIFEST_DIR)` 或 cwd 解析，须含该文件且 Cargo.toml 有 `name = "rumi"`），失败回落写 `EMBEDDED_RUMI_DUTY`。
  - `prompt_for()`（L126）/`executor_prompt()`（L131）：组合 `(duty 正文, rules_scope)` 交给 `prompts::duty::prompt_for`；rules_scope 取未归档清单字段。
- 上下游：依赖 `crate::prompts::duty`（EMBEDDED_RUMI_DUTY/RUMI_DUTY_PATH/executor_name/prompt_for）、`crate::client::device`（primary_repo/resolved_update_repo）；被父模块 re-export（read_duty/sync_duties/prompt_for/executor_prompt）供 Hub 与执行端组提示词。

### `src/executor/process.rs`（276 行）
- 读取深度：全文读取（1–276 行）
- 职责：process 后端的受控命令通道：程序绝对路径 + 白名单操作模板（位置占位符 `{0}`/`{1}` 与吞余参 `{@}`），不经 shell 原样 argv 执行并收集回执；也提供通用 `run_command` 供 version 探活复用。
- 关键类型/函数/常量：
  - **`MAX_OUTPUT: u64 = 64 * 1024`（L9，回执上限 64 KiB）**、**`TIMEOUT = 60s`（L10）**、**`REST_SLOT = "{@}"`（L11）**。
  - `Process{program: PathBuf, probe: Option<Vec<String>>, operations: BTreeMap<String, Vec<String>>}`（L15，deny_unknown_fields）；`validate()`（L23）：program 须可执行绝对路径；**操作 1–32 个**，名称 1–32 字符小写字母/数字/`-`；每模板 ≤32 参数、单参 ≤2048 字节、禁 NUL。
  - `argv()`（L62）：任务文本首词为操作名，其余空白切分填模板；`{@}` 至多一个、吃掉剩余全部参数；**参数含 `--yes` 直接拒绝（确认由 Rumi 完成，L73）**；多余/缺失参数、无占位符带参均报错不静默。
  - `run_command()`（L115）：tokio Command，stdin null、stderr null、env `TASK_ENV=1`、kill_on_drop、Unix 独立进程组（`ProcessGroup` Drop 时 kill）；60 秒超时、超 64 KiB 报错、非零退出/空回执/非 UTF-8 均报错，失败文案提醒「如有外部副作用，先核对再重试」。
  - `probe()`（L101）：未配置 process.probe 则拒绝运行。
- 上下游：依赖 `crate::process_util::is_executable_file`、`crate::security::perm::TASK_ENV`、`crate::agent::llm::kill_pid`；被父模块（test_runtime/local_process/set_process）与 hub 的 process 执行路径调用。

### `src/mcp_detect.rs`（376 行）
- 读取深度：部分读取（模块头、`Detected`/`detect` 与候选来源段；其余未逐行）。
- 职责：从本机常见 MCP 客户端（Copilot／Claude／Cursor／Gemini／VS Code／Codex 等）的配置里发现可用的 MCP server，供首次初始化写入 `{data}/mcp.json`；已有 `mcp.json` 时跳过（覆盖判断在 `cli/config.rs::auto_import_mcp`）。
- 关键类型/函数/常量：`Detected{servers: BTreeMap<String, Value>, sources: Vec<PathBuf>, skipped: usize}`（L8）；`detect(home: &Path) -> Detected`（L15）扫描候选配置文件，只保留命令/URL 可用且参数指向的文件存在的 server，按名合并并记录来源与跳过数；`Kind`（L63）区分各客户端的配置布局与字段提取方式；`candidate_files` 枚举候选路径。
- 上下游：只依赖 std 与 serde_json，不碰网络。调用方：`src/cli/config.rs::auto_import_mcp`（L171），结果经 `crate::client::device::save_mcp_config` 落盘。

### `src/onboarding.rs`（656 行）
- 读取深度：部分读取（模块头、常量、公开函数与调用点；其余未逐行）。
- 职责：首次配置与连接失败引导：缺配置/网关/MCP/模型后端时给出可照做的下一步，而不是一句底层报错；含本机 OpenAI 兼容网关探测、TUI 配置向导、连接错误解释与模型协议提示。引导链接指向 `docs/GETTING-STARTED.md` 的「快速开始」与「Rumi agent 回合后端」。
- 关键类型/函数/常量：`QUICKSTART_URL`（L12）/`LLM_GUIDE_URL`（L14）；`COMMON_GATEWAY_PORTS`（L18，3425 magpie / 11434 Ollama / 1234 LM Studio / 4000 LiteLLM / 8000、8080）；`DetectedGateway` 与 `detect_gateways()`（L57）按端口探测本机网关并给默认模型；`auto_setup(data)`（L155）首次拉起前补齐配置并回传用户可读提示；`drain_pending_notes`（L195）/`take_init_changed`（L202）/`stop_stale_local_hub(data, port)`（L207）；`SetupWizard`（L282）/`WizardReply`（L286）、`setup_wizard(data)`（L366）与 `setup_guide(data)`（L382）；`explain_connect_error(data, error, loopback)`（L442）；`llm_protocol_hint(stderr)`（L480）识别不支持 `--headless --stdio` 的后端并给替代方案。
- 上下游：use `crate::config::{config_path, hub_token, key_path}` 与 `client::device` 配置路径；调用方：`cli/mod.rs`（auto_setup）、`cli/config.rs`（setup_guide/detect_gateways）、`client/tui/mod.rs`（setup_wizard/setup_guide/drain_pending_notes/stop_stale_local_hub/explain_connect_error）、`client/send.rs`（explain_connect_error）、`agent/llm.rs`（llm_protocol_hint）。

## 本组要点 · 01b（供主文档）

**落盘路径（相对数据目录 `<data>`，默认 `~/.rumi`）**
- `executors/<id>/executor.json`：执行器清单（0o600，tmp+rename/hard_link 写入；设备持有，不跨设备同步）；`executors/<id>/duty.md`：职责；`executors/_runner/executor.py`：通用 Python 执行端（外部注入必装）。
- `runtime/<pid>.json`：进程注册表（Role/pid/sha/lstart，进程退出即删）；`runtime/hub-tunnel/{control,state.json}` + `runtime/hub-tunnel.lock`：SSH 隧道（兼容旧 `hub-tunnel/`）。
- `runtime/notify/outbox/<sha256(key)>.json(.lock)`：通知外发队列（旧 `notify/outbox` 兼容）；目录 0o700、文件 0o600。
- `ruminations/`：历史遗留、现行代码不读写（旧琢磨/循环意图产物目录）；现行版本不再生成也不读取。
- `$HOME/.rumi/runtime/cargo-target/<sha256_hex(git-common-dir绝对路径)>`：主仓与全部任务 worktree 共享编译目录。
- 仓库侧：任务 worktree `<主仓>/.worktrees/<task_id>`（分支 `task/<id>`；旧布局 `../<name>-worktrees/` 仅 prune 识别）；登记与锁在 git 公共目录 `rumi-worktrees/<task>.json`、`rumi-worktree-lock/`。卡 done 收尾自动回收干净 worktree 与本地分支；脏目录/删除失败保留并只记内部日志。

**执行器外部注入契约要点**
- 后端五类（Identity.backend 实测字符串）：`turn` / `headless` / `process` / `adapter`（Python）/ `external`，另有 `session`（session_only，禁派单）。内置 RUMI 固定本机回合类，不可归档。
- Python 适配器：清单 `adapter` 指向实例目录内相对脚本，`env_files` 为名称→相对路径映射，全部 canonicalize 防逃逸；运行依赖 `executors/_runner/executor.py`。`session_options`（JSON 对象）原样透传，内核不解释。
- headless：command 为 PATH 裸名或绝对路径（Program 形式自动补 `--headless --stdio`，inherit_mcp 缺省 true；Argv 形式参数自定、inherit_mcp 缺省 false）。
- process：绝对路径程序 + 1–32 个小写操作名模板，`{0}`/`{1}` 位置参数、`{@}` 吞余参（至多一个），拒绝 `--yes` 自确认。
- 动作权限：`actions` 须逐条显式授权 `executor_action/<id>/<name>`（Session lane）；探活优先级 version argv > process.probe > headless 文件检查 > adapter 解析。
- link_rules 从各清单汇总，按 executor.json mtime+id 排序定优先级；内核不固化执行器 ID 与业务路由。

**关键数值实测**
- 通知：最多 6 次尝试、HTTP 超时 10s、退避 1s×2^(n-1)、status 只列最近 20 条、sending 崩溃恢复为 uncertain 不重放。
- process 通道：回执 ≤64 KiB、超时 60s、参数 ≤32 个/2048 字节。
- 编译产物清理：7 天阈值（`7*24*60*60`s），只清 debug/release 的 deps/build/.fingerprint/incremental；worktree 管理锁等待 60s、重试 250ms，死持锁者残留锁立即接管（活锁不动）。
- 自更新：18787 端口 hub 受保护跳过；延后重载最长等 24h（86400s）、每秒轮询空闲；二进制比较 32 KiB 分块；ff-only 到已 fetch 的精确 sha，源码 HEAD 与 release sha 双校验。
- 历史遗留、现行代码不读写：琢磨（mulling）/Loop 意图链路（`ruminate`/`rumination_result`、`review_loop_intent`）已退役，Hub 收到即回「琢磨已退役」；`rumi-core` 只保留线上变体与解析兼容，不再生成产物。
- 设备状态上报周期 30s；隧道 ssh ConnectTimeout=10 / ServerAliveInterval=30 / CountMax=3；executors 目录浏览上限 200 项；看板 done 组硬上限 20。
