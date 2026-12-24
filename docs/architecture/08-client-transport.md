# 08 · 客户端传输与执行端

本册覆盖 `src/client/` 非 TUI 全部 13 个文件：runner 执行端、headless 执行、设备与 Hub 回落链、HTTP 通道、静默 send、artifact 回执、终端 URI 与主题。
本组覆盖 `src/client/` 下除 TUI 外的 13 个文件：客户端模块入口与登录名（mod）、无头执行端 runner 及其共享执行引擎 execution、登录握手 handshake、Hub 地址候选链与口令选择（device/hub_config）、设备标签与设备侧配置（device）、两条静默派发通道（CLI `rumi send` 与本机 HTTP/Webhook）、执行产物回执 artifact_receipt，以及 @ 提及解析、运行日志、终端链接 URI、主题配色四个共享小模块。它们共同构成「Hub 之外的另一半」：runner 以 `agent=true` 入会领 `ServerMsg::Job`，用 execution 驱动 LLM/外部执行器，把进度（Prog）、工具事件（TaskEvent）、全文分片（turn_chunk）经 TCP 回传 Hub；send/http 则用 `rumi_core::client::Client` 的静默连接派发任务并盯回执。所有连接超时、退避、心跳常量都在本组实测列出。

### `src/client/mod.rs`（54 行）
- 读取深度：全文读取（1–54 行）。
- 职责：client 模块根，声明 12 个子模块（artifact_receipt、device、execution、handshake、http、mention、run_log、runner、send、term_uri、theme、tui，L5–16）；管理跨进程共享的登录名文件与客户端启动选项。
- 关键类型/函数/常量：`saved_name()`（L18，读名字文件并经 `rumi_core::protocol::valid_name` 校验）；`name_file()`（L24，优先 `RUMI_CONFIG_DIR/name`，否则 `XDG_CONFIG_HOME`（缺省 `~/.config`）`/rumi/name`）；`save_name()`（L35，建目录后写入，失败静默）；`ClientOpts`（L43–54）：host/port/token/`host_explicit`（显式 `--host` 时不读写 prefer-hub.json）/name/allow_tools/accept_dm/edit/data。
- 上下游：依赖 `rumi_core::protocol::valid_name`；被 `src/cli/mod.rs`（构造 ClientOpts、调 runner/send/term_uri 入口）、`runner.rs`、`tui/` 使用。

### `src/client/artifact_receipt.rs`（510 行）
- 读取深度：全文读取（1–508 行，含 L326–508 的 4 个 unix 测试）。
- 职责：执行产物「写入回执」补记：任务卡声明了输出产物但执行器只用 shell 写文件、没报「写入文件」事件时，靠前后指纹对比确认产物真的变了，替它补一条 `ClientMsg::TaskEvent`，让 Hub 的写入闸门放行。仅 execution.rs 内部使用。
- 关键类型/函数/常量：
  - `MAX_BYTES: u64 = 16 * 1024 * 1024`（L8，unix；指纹只核对 ≤16 MiB 普通文件）；`Fingerprint = [u8; 32]`（L9，SHA-256）。
  - `ArtifactReceipt`（L11）＋`Baseline`（L20）：`Workspace(Option<Fingerprint>)`（工作区相对路径，先取基线指纹）或 `PrivateTempAbsent(String)`（私有临时目录里尚不存在的新文件）。
  - `start()`（L26）：要求 `state["delivery_state"]["dispatch_id"]` 非空且 `dispatch.output.reference` 存在；spawn_blocking 里建基线。`observe()`（L71）：只认 `ledger::task::tool_event_succeeded` 的事件；「执行/执行命令」置 shell_succeeded，「写入文件/修改文件/修改」且目标匹配则置 write_recorded。`finish()`（L85）：仅当 shell 成功、未记写入、且指纹变化（或临时文件新建且 dev/ino 一致）才产出 `TaskEvent{action:"写入文件", result:"完成"}`。
  - 路径安检：`workspace_target`（L137，≤96 字符、禁 `~`/`:`/`\`/控制字符/`.git`、只认 Normal/CurDir 分量）；`private_temp_target`（L162，仅 temp 下「目录/文件」两级，目录 uid=euid 且 mode&0o077==0，事件目标记为 `TMPDIR/{relative}`）；`private_temp_file`（L208，普通文件＋own uid＋nlink==1）；`verify_private_temp_file`（L224）；`open_workspace`（L252）/`fingerprint`（L263）：rustix `openat` 全程 `O_NOFOLLOW|O_DIRECTORY|O_CLOEXEC` 防符号链接逃逸，超 16 MiB 报错（`MAX_BYTES` L8）。非 unix 桩函数全部拒绝（L236 起）。
- 上下游：依赖 rustix、sha2、`rumi_core::protocol::ClientMsg`、`crate::ledger::task::tool_event_succeeded`；仅被 `execution.rs`（`start_artifact_receipt` L886、`send_artifact_receipt` L893、`run_manual_continue`）调用。

### `src/client/device.rs`（891 行）
- 读取深度：全文读取（1–997 行，分两页，含 L746–997 测试）。
- 职责：多设备在场的设备标签与座位语义（模块文档 L1–32：name+device+session 决定一个座位，重连替换旧 socket；空 session 沿用旧规则；静默入会不进在场）；同时承载设备侧本地状态：运行版本快照、Rumi 进程扫描、linked-devices.json（设备/职责/MCP 服务器映射）与 mcp.json 配置管理，并 re-export hub_config 的全部接口（L41–44）。
- 关键类型/函数/常量（按功能块）：
  - 标签：`MAX_CHARS: usize = 32`（L45）；`kind_label`（L47，桌面/手机/未知）、`presence_label`（L56，`桌面 · MacBook`）、`normalize_device`（L70，去控制字符与 `/`、折叠空白、截 32 字符）、`normalize_session`（L65，同规则）、`stable_device`（L94，`{data}/device` 文件优先，首次落 hostname；`hostname_label` L337 先 /etc/hostname 再 `hostname -s`）。
  - 版本/仓库：`UpdateSnapshot`（L112）、`local_update_snapshot`（L163，sha 取 `build_commit()` 前 12 字符，状态 idle/unknown）；`update_repo_candidate`（L180，可执行文件所在 git 根优先，回落 cwd）、`primary_repo_and_common_dir`（L194，git common dir 推主仓，`GIT_DIR`/`GIT_COMMON_DIR` 覆盖时不复用，回落 `git worktree list --porcelain` 首行）。
  - 进程扫描：`RuntimeProcessInfo`（L119）；`collect_runtime_processes`（L222）/`scan_runtime_processes`（L229，`ps -axo pid=,lstart=,command=`、LC_ALL=C；用 device_state 注册表按 pid+started_at 防 PID 复用；无注册按子命令猜 hub/runner/tui；`runner_targets_official_hub` L308 判 `--host` 或 prefer-hub host 非回环）。
  - linked-devices：`LinkedDevices`（L359，synced_ms/devices/roles/mcp_servers，untagged 兼容旧两段格式 L360）；路径 `{data}/linked-devices.json`（L378）；`load_linked_devices`（L386）/`save_linked_devices`（L409，tmp+rename 原子写）；`device_roles`（L434）/`set_device_roles`（L446）；`device_mcp_servers`（L484）/`device_has_mcp_server`（L496）/`devices_with_mcp_server`（L506）；`normalize_mcp_server`（L524，小写、空白转 `-`、上限 96 字节）、`normalize_role`（L665，同法上限 64）。
  - MCP 配置：`mcp_config_path`＝`{data}/mcp.json`（L549）；`prepare_mcp_config`（L553，本地文件优先，否则 `RUMI_MCP_CONFIG` 环境变量导入）；`save_mcp_config`（L569，0o600＋原子写）；`normalize_mcp_config`（L595，≤1 MiB、须 mcpServers/servers 对象、enabled:false 归一为 disabled:true）；`managed_mcp_config_path`（L646）。
- 上下游：依赖 `rumi_core::protocol`（ClientKind、ProcessState、now_ms）、serde、`crate::device_state`、`crate::repo_policy`、`crate::build_commit`；被 `src/cli/device.rs`、`src/device_rpc.rs`、`src/device_state.rs`、`src/update.rs`、`src/hub/link_mcp.rs`、`src/hub/presence.rs`、`src/executor/duty.rs`、`src/security/perm.rs`、runner 与 TUI 广泛使用。

### `src/client/device/hub_config.rs`（264 行）
- 读取深度：全文读取（1–264 行）。
- 职责：Hub 端点配置唯一口径：prefer-hub 配置读取/校验/写回、L2 候选回落链、每跳口令选择，以及 RPC 单目标解析（写操作可能已落地，禁止换 hub 重试）。
- 关键类型/函数/常量：
  - `DEFAULT_HUB_PORT: u16 = 8787`（L29）；`is_loopback_host`（L9，localhost/127.0.0.1/::1，去 `[]` 小写比较）。
  - `PreferredHub`（L19–26，host/port/token 可选＋`fallback: Vec<PreferredHub>`，`deny_unknown_fields`）；`HubCandidate{host,port,token}`（L33）。
  - `rpc_target`（L40）：prefer-hub host → `crate::cli::read_hub_meta` 的 launch 地址；`rpc_host`（L68）把未指定 IP（0.0.0.0/::）折成 127.0.0.1；口令＝prefer-hub token → `crate::config::hub_token`（含 keychain/合并密钥）→ 空。
  - `hub_candidates`（L92）：主地址恒在链首＋fallback 按序，(host,port) 去重；每轮重连从链首重跑，主 hub 恢复自然回切。`fallback_token`（L127）：候选自带 token → 回环候选用 `local_hub_token` → 主 prefer-hub token → 入参主 token。
  - `load_preferred_hub`（L151）：合并配置 `rumi.config.json` 的 `prefer_hub` 节优先，无节才读 `prefer-hub.json`（NotFound＝默认空）；`validate_preferred_hub`（L186，host 须合法、port≠0）；`local_hub_token`（L202，先 `{data}/hub.token` 再 `{data}/token`）；`valid_hub_host`（L214，IP 或主机名：总长 ≤253、每段 ≤63、字母数字与 `-`、不以 `-` 开头结尾）；`save_preferred_hub`（L232，只换 host/port/token、fallback 原样保留、tmp+rename、0o600）。
- 上下游：依赖 `crate::config`（PREFER_HUB/CONFIG_FILE/section/hub_token）、`crate::cli`（read_hub_meta/read_trimmed_token_file）；经 device.rs re-export 被 `src/device_rpc.rs`、`src/agent/tools/task.rs`、`src/agent/tools/cron.rs`、`src/cli/channel/cron.rs`、`src/client/tui/hub.rs`（重连候选链）、`tui/mod.rs`、`tui/state.rs` 使用。

### `src/client/execution.rs`（1068 行）
- 读取深度：全文读取（1–1010 行，分两页，含 L419–581 测试）。
- 职责：共享 Job 执行引擎：把 `ServerMsg::Job` 解析为 `JobReq`，区分聊天/前台/任务/定时 lane，准备工作目录（任务 worktree）、执行上下文（卡快照拼 prompt、外部执行器命令）、会话线（history_key），驱动 `agent::llm` 并把事件流转发回 Hub；传输与 UI 生命周期留在调用方（runner、TUI、hub/jobs）。
- 关键类型/函数/常量（按功能块）：
  - `JobReq`（L15–44）：job_id/runner/scope/asker/to/text/images/transcript/edit/rumi/reissue/voice/chat/task/foreground/cron/queued_ms＋私有 context_state/continue_request/execution_device/execution_role；duty/rules_scope 在 `prepare_execution_context` 用本机数据目录的 `executor_prompt` 现算。`from_server`（L58）：从 transcript 抽出首条 `ledger::context::STATE_FROM`（卡快照）与 `task_ops::CONTINUE_FROM`（续跑请求），首条为准、后续标记不覆盖；`is_command_task`（L47，task 且非 chat/foreground/cron）；`local_command`（L51 → `crate::executor::execution_command`）；`has_retired_adapter`（L132，卡快照 dispatch.executor 非 null 即拒绝）；`context_task_id`（L144）。
  - 入口：`run_from_server_job`（L150，Hub 本地执行位用，execution_role="hub"）；`run_plain`（L205）/`run_rumi`（L254，cron+edit 先 `repo_policy::prepare_task_worktree`，cron 准备失败带 `CRON_WORKTREE_PREP_FAILED` 前缀回报，hub 据上一轮是否仍在跑判 Skipped/Failed）；`run_manual_continue`（L315，"llm" 走 `llm::resume`，`task_ops::THREAD_KIND` 在任务线新开一轮）；`run_rumi_turn`（L581）。旧自动复审拒绝常量 `LEGACY_REVIEW_RETIRED` 已随验收链路移除。
  - 路由与权限：`resolve_rumi_tool_access`（L638，foreground/chat 随席位；任务需 edit 或 task，edit 但席位不可编辑则报错）；`chat_route`（L667，chat→true，task/有卡快照→false）；`light_chat`（L662，恒 false）；`attach_session`（L697，任务走 `task_thread::key`，交互走 `rig_memory::history_key`，后台一 job 一线 `background_key`）；`job_task_id`（L718，续跑请求→卡快照→`ledger::task::owner`）。
  - 驱动与上报：`packed`（L730，Opts 缺省）；`drive`（L768，事件通道容量 32：Execution→Prog Pulse、TurnStats→ClientMsg::TurnStats、ToolEvent→TaskEvent＋artifact.observe、Trace 只进 RunLog、Delta/Replace 更新草稿、Status→Thinking、Milestone→Note；voice 非空走 `llm::run_voice`，side 走 `run_side`，否则 `llm::run`）；`finish`/`finish_with_diag`（L968/L976，Prog Done/Error）；`prog`/`prog_with_diag`（L991/L995）。
  - 上下文：`prepare_execution_context`（L907，本地命令执行器改 bin/command_only/omit_rumi_mcp，并 `prepare_local_task_worktree`，缺卡号拒绝启动）；`prepare_task_context`（L946，`ledger::context::assemble` 拼卡快照进 prompt）；`start_artifact_receipt`（L883，chat/foreground/cron/无 job_id 不建）/`send_artifact_receipt`（L890，仅执行成功时发）；`turn_rec_with_relay`（L688，`archive::open_turn_with_relay`）；`job_in_clear`（L185）/`dm_other`（L196，/clear 取消匹配）。
- 上下游：依赖 `crate::agent::llm`（Ev/Opts/run*）、`crate::agent::archive`、`crate::task_ops`、`crate::ledger::{context,task}`、`crate::executor`、`crate::repo_policy`、`rumi_core::protocol`、同目录 artifact_receipt/mention/run_log；被 `runner.rs`、`tui/`、`src/hub/jobs.rs`（run_from_server_job）调用。

### `src/client/handshake.rs`（75 行）
- 读取深度：全文读取（1–75 行）。
- 职责：入会握手共用件：带超时的帧写入与 Join→Ok 确认，并把登录失败分成「值得换候选」与「明确被拒」两档，供 runner 与 TUI 重连共用。
- 关键类型/函数/常量：`CONNECT_TIMEOUT: Duration = Duration::from_secs(10)`（L9）；`write_msg_with_timeout`（L11）；`JoinFail`（L22）：`Transient`（连不上/写不出/等不到确认，换候选有意义）与 `Refused`（口令错/名字不合法，换候选只会掩盖配置错误），`is_transient`（L30）；`send_join_and_confirm`（L47，成功返回 `Vec<Backend>`）；`join_reply`（L58，Ok→欢迎、Err→Refused、其他→Transient）。
- 上下游：依赖 `rumi_core::wire::{read_msg,write_msg}`、`rumi_core::protocol`、tokio；被 `runner.rs`（connection_once）与 `src/client/tui/reconnect.rs` 使用。

### `src/client/http.rs`（1117 行）
- 读取深度：全文读取（1–1117 行，分两页）。
- 职责：本机 HTTP/Webhook 派发通道：`rumi serve --http-port` 起的 axum 服务，`POST /assign`、`POST /webhook` 对正在跑的 hub 各开一条静默 TCP 发 Assign，效果与 `rumi send` 相同；wait=true 同步等结果，否则认完系统通知即回 202。`--http-port` 等于 `--port` 时不另开监听：`hub/mod.rs` 的 accept 路径先用 `looks_like_http` 窥探（不消费），HTTP 方法开头的连接进 `serve_connection`（hyper http1 + 同一 Router，token/白名单/wait 照旧），其余进帧协议 `handle`。
- 关键类型/函数/常量：
  - 常量（实测）：`DEFAULT_FROM="HTTP"`（L32）、`WEBHOOK_FROM="Webhook"`（L33）、`TOKEN_HEADER="x-rumi-token"`（L34）、`WAIT_LIMIT = 600s`（L36，与 send 缺省一致）、`ACK_WAIT = 10s`（L37）、`DIAL_WAIT = 2s`（L38）、`JOB_ID_GRACE = 400ms`（L40，不等待时认完通知再留一会儿接 job id）。
  - 监听与鉴权：`serve`（L74，port=0 不监听；白名单空只绑 127.0.0.1，否则按传入 addr）；路由注册 L100–101；`authorize_request`（L293，准入顺序固定：白名单 > token > 回环限制；白名单非空时表外来源一律 403、token 对了也不放行；token 已配置时缺失/不对 401、带对则不再要求本机回环；token 为空时白名单空＋`local_only` 只放行回环来源）＋`canonical_ip`（L315，v6-mapped 折 v4）；`authorize`（L325，token 为空放行；来源＝Bearer 头 / x-rumi-token / `?token=`，L341 起）。
  - 请求解析：`DispatchReq{text,from,runner,to,wait}`（L44）；`parse_assign`（L392，严格 JSON 对象）；`parse_webhook`（L405，纯文本 / JSON 字符串 / 对象取 text|message|content）；`normalize`（L479，valid_source 校验 from）。
  - 派发与回执：`dispatch`（L644，每请求 `Client::connect_silent`＋`assign_task_with`；`Watch` 按 `dispatch_notice(from,text)` 全等认系统行，再按 asker/runner/列（Room 或 Dm+to）绑定首个 job_id）；`watch_step`（L774，Done/Accepted/Handoff→Done，Error/Blocked→Failed）；`poll_deadline`（L836，未 ack 超 ACK_WAIT→502；wait 超 WAIT_LIMIT→Timeout；不等待有 job_id 即回，否则等 grace）。`Outcome`→HTTP 码（L547 起）：Accepted 202 / Done 200 / Failed 409 / Timeout 504；JSON 体 `Api{ok,status,job_id,text,error}`（L619）。
- 上下游：依赖 axum、hyper、`rumi_core::client::Client`、`rumi_core::protocol::{dispatch_notice,valid_source,Phase,Scope,ServerMsg}`；独立端口由 `src/hub/mod.rs` 的 `spawn_http` 调 `serve`；同端口复用由 accept 路径调 `looks_like_http` + `serve_connection`。

### `src/client/mention.rs`（123 行）
- 读取深度：全文读取（1–123 行）。
- 职责：无状态的 @ 路由 token 解析，execution 与 TUI、Hub 派发共用：识别行首房间提及、多目标群发、正文中定位一个可寻址提及，并把 @rumi 从 prompt 里剥掉。
- 关键类型/函数/常量：`leading_room_mention`（L5，行首 `@名字`，分隔符＝空白或中英标点）；`room_mention_group`（L15，连续 ≥2 个提及才算群发，rumi 别名归一为 RUMI）；`Mention{token,start,end}`（L28）；`locate_mention`（L34，边界检查＋引用行跳过；已知名字优先，否则认 `is_device_agent_target` 或 `valid_name` 的裸 token）；`prompt_text`（L71，剥 @rumi/@llm）；`mention_body`（L79，挖掉提及段拼余文）；`in_quote_line`（L91，`protocol::is_quote_line`）；`lead_boundary`/`trail_boundary`/`token_start`（L101–107）；`name_cont`（L109，字母数字与 `_ - . /`）；`skip_punct`（L113）。
- 上下游：依赖 `rumi_core::protocol::{is_rumi,valid_name,RUMI,is_device_agent_target,is_quote_line}`；被 `execution.rs`（prompt_text）、`src/hub/dispatch.rs` 与 `src/hub/dispatch/mention.rs`、`src/hub/session_route.rs`、TUI 多个绘制/输入模块使用。

### `src/client/run_log.rs`（76 行）
- 读取深度：全文读取（1–76 行）。
- 职责：从事件循环抽出的运行日志缓冲：保留最近若干条有价值的 Trace 行与当前输出草稿，供 TUI 侧栏/摘要展示；转圈类短状态不算日志。
- 关键类型/函数/常量：`RunLog{lines: VecDeque<String>, draft: String}`（L8）；`push`（L14，`llm::one_line` 压平、worth_log 过滤、与上一条相同去重、上限 12 条（L23 `while self.lines.len() > 12`））；`set_draft`（L28）；`worth_log`（L33，滤掉「仍在进行/正在思考中/正在接通中…」及「正在…中」≤12 字符无空白的转圈状态）；`draft_clip`（L54，取最后非空行，≤72 字符原样，否则 `…`＋末 71 字符）；`write_log`（L70，side 车道不写日志返回 None）。
- 上下游：依赖 `crate::agent::llm::one_line`；被 `runner.rs`、`execution.rs`（drive 里 Trace/Delta/Replace 写入）、TUI 使用。

### `src/client/runner.rs`（633 行）
- 读取深度：全文读取（1–633 行，分两页）。
- 职责：无头执行端（`rumi runner`）：单实例锁、以 `agent=true` 入会、循环领 `ServerMsg::Job` 交给 execution 执行、全文分片持久化转发、心跳保活与指数退避重连；绝不自己起 hub。另生成 launchd/systemd 服务样例。
- 关键类型/函数/常量（按功能块）：
  - 常量（实测）：`SESSION: &str = "headless-runner"`（L22）、`TURN_CHUNK_ACTION="turn_chunk"`（L23）、`JOB_HEARTBEAT_ACTION="job_heartbeat"`（L24）、`TURN_CHUNK_BYTES: usize = 8192`（L25）。
  - 实例与登录：`instance_lock`（L27，`{data}/runner.lock` try_lock 独占）；`login`（L121，--name 或 saved_name，禁 rumi 别名）。
  - 全文分片：`TurnChunkDisk{seq,source,done,chunk}`（L40）→ `TaskEvent{action:"turn_chunk", target:JSON{seq,source,done}, result:chunk}`（L48）；落盘 `{data}/log/t/relay/{job_id}.jsonl`（L63–68）；`split_chunks`（L71，按 8192 字节切且保 UTF-8 边界）；`append_turn_chunk`（L95）/`read_turn_chunks`（L110，重连后先重放旧分片再续新 seq）。
  - 生命周期：`run`（L133，device_state Registration("runner")、configure task/note 工具、SIGTERM/Ctrl-C watch）；`reconnect_delay`（L154，`200ms << min(failures-1,5)`＝200ms→6.4s 封顶）；`reconnect`（L158，连上 ≥8s 则失败计数清零）；`wait_stop`（L186）。
  - 执行：`Running{jobs: HashMap<String,(watch::Sender<bool>,JobReq)>, tasks: JoinSet}`（L200，Drop 取消全部）；`initial_job_dir`（L212，rumi+edit 非 review 非退役适配器：本地命令任务用 base 目录，否则按卡号 `prepare_task_worktree`）；`Running::start`（L236，按 job_id 去重、execution_role="runner"，spawn 分片转发任务＋run_rumi/run_plain，结束补 done 分片）。
  - 连接：`connection_once`（L344）：TCP 连接（CONNECT_TIMEOUT=10s）→ `tune_socket` → Join（agent=true、ClientKind::Desktop、session=headless-runner、device=stable_device）→ 上报 `Executors`（本机执行器摘要 + 本地 `mcp.json` 的启用 server 名）、DeviceStatus（版本快照＋deployment）→ 出站 mpsc(64)＋device_state::report；每 30s（L403 interval）发 `Devices List` 探针（等 DeviceReply，超 CONNECT_TIMEOUT 判保活失败）并给每个在跑 job 发 `job_heartbeat` TaskEvent；处理 Job（DM 未开 accept_dm 直接 finish 拒绝）、Cancel、Followup（`agent::followup::push`）、Cleared（job_in_clear 取消）、DevicePing→Pong、Name 改名；坏帧 `skippable_frame` 丢弃继续；断开时取消全部 job、关写端围栏旧 job id、5s 内 drain 任务（L552）。
  - `service`（L561）：launchd plist（Label `org.rumi.runner`）或 systemd unit（Restart=on-failure、RestartSec=3）。
- 上下游：依赖 execution/handshake/run_log/device、`crate::agent::{llm,followup,tools}`、`crate::device_state`、`crate::repo_policy`、`rumi_core::{protocol,wire,tcp}`；入口在 `src/cli/mod.rs:211/214`；`initial_job_dir` 被 execution 测试引用。

### `src/client/send.rs`（414 行）
- 读取深度：全文读取（1–410 行）。
- 职责：`rumi send` 静默派发：不进 peers、不写进入/离开，房间只留一行系统通知，任务全文进 Job；随后盯自己那条通知与对应 Prog 直到 Done/Failed/超时，退出码 0/1/2。
- 关键类型/函数/常量：
  - `LOGIN_WAIT = 10s`（L15）；`WaitEnd{Done,Failed,TimedOut}`（L19）→ `exit_code`（L25，0/1/2）。
  - `parse_send_args`（L67）：缺省 from=`DEFAULT_SOURCE`（"External"）、host=127.0.0.1、port=8787、timeout=600s（L79）；支持 --from/--to/--device/--dm/--host/--port/--token/--data/--no-wait/--timeout；--dm 与 --device 互斥；--to 只认执行器名（含 `/` 拒绝）；已退役旗标 --type/--phenomenon/--rule/--targeted-test/--file/--goal/--target/--output 一律报错指向 `rumi task`（L110–120）。
  - `pick_runner`（L190）：未显式指定时仅候选唯一才自动选。`Watch`/`Step`（L207/L216）；`watch_msg`（L226）：先按 `received_prefix(from)` 认系统通知置 acked，再按 asker/`matches_runner_target`/列匹配绑定首个 job_id；Phase Done/Accepted/Handoff→Done，Error/Blocked→Failed；`same_column`（L273，Dm 须 to 相等，否则 Room）。
  - `execute`（L280）：`cli::ensure_hub`（可拉起本机 hub）→ `Client::connect_silent` → `hello`（L380，10s 内等 Ok 取 agents）→ --device 时目标合成 `device_agent_target("*", device, runner||RUMI)` → `assign_task_with` → 等待循环；--no-wait 在 acked 后即退出 0。
- 上下游：依赖 `rumi_core::client::Client`、`rumi_core::protocol`（matches_runner_target/received_prefix/valid_source/DEFAULT_SOURCE 等）、`crate::cli`；入口 `src/cli/mod.rs:134`（`std::process::exit(entry(args))`）。

### `src/client/term_uri.rs`（305 行）
- 读取深度：全文读取（1–305 行）。
- 职责：外部终端链接（`rumi://term/v1/…`）的解析与回投：链接永远回到生成它的来源 TUI（经本机 Unix socket），绝不直连 hub；`rumi open` 是转发入口。
- 关键类型/函数/常量：
  - `MAX_URI: usize = 16 * 1024`（L8）；`LinkKind{Option,Explain,Exception,Reference,Locate,Defer}`（L11）；`TermUri{source,kind,task,question,version,option,explanation,reference}`（L21）。
  - `parse`（L37）：仅 ASCII、无控制字符；前缀 `rumi://term/v1/<kind>?`；参数白名单且禁重复；source 须 32 位 hex；source/task/question/version 必填；kind 与 option/explanation/reference 组合矩阵校验（L92–103）。`decode`（L116）：手写百分号解码，只认 unreserved 字符，解码后非空、≤1024 字节、无控制字符。
  - unix 实现（L144–269）：`WAIT = 3s`（L157）；socket 目录 `/tmp/rumi-term-{source}`（L161，0o700，路径短于 Unix 上限）；`Bridge::start`（L170，/dev/urandom 16 字节→32 hex source，监听 open.sock；先读 u32 长度、超 `MAX_URI+2` 拒绝再分配；source 必须匹配本终端；经 mpsc `Request{link, reply:oneshot}` 交 TUI 确认）；Drop 清理 socket 与目录（L232）；`forward`（L249，连来源终端 socket，超时/失败不自动重试——「结果未知，请在来源终端核对」）。非 unix 返回 Unsupported（L271–298）。`entry`（L300，`rumi open 'rumi://term/v1/…'`）。
- 上下游：依赖 tokio UnixListener/UnixStream、`rumi_core::wire`；被 `src/client/tui/term_links.rs`（Bridge/Request）与 `src/cli/mod.rs:131`（Open 子命令）使用。

### `src/client/theme.rs`（336 行）
- 读取深度：全文读取（1–336 行）。
- 职责：TUI 主题与色深解析：主题（彩色/灰阶）与色深（无/16/256/真彩）分开；环境变量优先级 RUMI_COLOR > NO_COLOR/FORCE_COLOR > 终端探测；弱终端降级不发 `38;2`，灰阶只走 Indexed 232..255。
- 关键类型/函数/常量：
  - `ColorLevel{None,Basic,Ansi256,TrueColor}`（L14）、`ThemeKind{Color,Gray}`（L22）、`Palette`（L28，accent/you/peer/self_corner/body/dim/gold/mist/summary/err/online/ink/code_bg/rule/mention/reply 共 16 色位）。
  - RGB 常量（实测）：`ACCENT=(186,154,255)`（L50）、`YOU=(126,214,168)`（L51）、`PEER=(126,196,232)`（L52）、`SELF_CORNER=(255,255,255)`（L53）、`BODY=(232,234,240)`（L55）、`DIM=(128,128,140)`（L56）、`GOLD=(214,178,92)`（L57）、`MIST=(168,170,178)`（L58）、`SUMMARY`＝MIST 与纯白中点（L59）、`ERR=(232,112,112)`（L64）、`ONLINE=(72,199,116)`（L65）、`RULE=(189,147,249)`（L66）、`MENTION=(90,170,255)`（L67）、`REPLY=(168,168,168)`（L69）、`CODE_BG=(48,48,58)`（L71）；灰阶档 `CODE_BG_RAMP: u8 = 237`（L72）、`REPLY_RAMP: u8 = 248`（L73）、`BODY_RAMP: u8 = 252`（L75）。
  - `ColorEnv`（L77，NO_COLOR/FORCE_COLOR/RUMI_COLOR/RUMI_THEME/COLORTERM/TERM/TERM_PROGRAM）；`load`（L105）/`detect`（L110）；`level_of`（L125，RUMI_COLOR=truecolor|256|16|0 最优先；NO_COLOR 且无 FORCE_COLOR→None；FORCE_COLOR 0|1|2|3）；`auto_level`（L153，TERM=dumb→None，COLORTERM=truecolor/24bit→真彩，256color 或 Apple_Terminal→256，其余 color 系→16）；`theme_of`（L118，仅 gray/grey 用灰阶）。
  - `Palette::resolve`（L181）/`plain`（L191，全 Reset）/`color`（L212，三档映射）/`gray`（L274，真彩也用 Indexed 防老 Terminal 漂色）；`cube`（L325，`STEPS=[0,95,135,175,215,255]`（L326），最近邻量化 `16+36r+6g+b`）。
- 上下游：依赖 ratatui::style::Color；被 `src/client/tui/`（paint/state/mod/transcript/cron/tasks）使用。

## 本组要点 · 08a（供主文档）

- **runner 领 Job/上报/交回执闭环**：`rumi runner` 单实例（`{data}/runner.lock`），以 `Join{agent:true, client_kind:Desktop, session:"headless-runner", device:stable_device}` 入会（handshake 10s 超时，`JoinFail::Refused` 不换候选）；收 `ServerMsg::Job` → `JobReq::from_server`（剥出卡快照/续跑标记）→ `initial_job_dir` 按卡号建 `.worktrees/{task_id}` → execution::run_rumi/run_plain 驱动。上报三类：`Prog`（Thinking/Note/Pulse/Done/Error）、`TaskEvent`（工具事件＋产物回执）、`turn_chunk` 全文分片（8192 字节/片，落 `{data}/log/t/relay/{job_id}.jsonl`，重连按 seq 重放）。保活：每 30s 发 `Devices List` 探针（10s 无 DeviceReply 判死）＋每 job 一条 `job_heartbeat`；重连退避 200ms×2^n 封顶 6.4s，连稳 8s 清零。断开先取消全部 job、关写端围栏旧 job id，5s drain。
- **Hub 地址回落链与口令选择（hub_config）**：候选链＝主地址（链首）＋prefer-hub `fallback` 数组，(host,port) 去重，每轮重连从链首重跑；缺省端口 8787。切候选同步切口令：候选自带 token → 回环候选用 `{data}/hub.token`→`{data}/token` → 主 prefer-hub token → 主 token。配置来源：`rumi.config.json` 的 `prefer_hub` 节优先，回落 `prefer-hub.json`；写回只换主地址、保留 fallback、0o600。**RPC 单目标不重试**（`rpc_target`）：写可能已落地，prefer-hub host 缺失才回落本机 `hub.json` launch 地址（未指定 IP 折 127.0.0.1），口令走 `config::hub_token`（含 keychain）。
- **设备语义与设备 RPC 支撑**：`{data}/device` 存稳定标签（≤32 字符，首启抄 hostname）；name+device+session 三元组决定座位，重连替换旧 socket，不同 session 可同机多座位（runner＋人）。linked-devices.json 存设备/职责（role ≤64）/MCP 服务器（≤96）映射，供 `device_rpc.rs`、职责路由与权限判定；mcp.json ≤1 MiB、0o600，runner 入会即上报、缺省接受 Hub 下发。进程扫描用 pid+started_at 防 PID 复用。
- **artifact 回执**：卡有 `delivery_state.dispatch_id`＋`dispatch.output.reference` 才建基线；shell 成功、未报写入、SHA-256 指纹变化（≤16 MiB，rustix O_NOFOLLOW 防链接逃逸）才补 `TaskEvent{写入文件,完成}`；私有临时产物只认 temp 下两级、0o700 目录、own uid、nlink=1 的新普通文件，事件目标记 `TMPDIR/…`。
- **rumi send 静默派发**：`Client::connect_silent` 不进 peers；先按 `received_prefix(from)` 认系统通知，再按 asker/runner/列绑定首个 job_id；Done/Accepted/Handoff→0，Error/Blocked→1，超时（缺省 600s）→2；--no-wait 认完通知即退；--device 合成 `*/device/agent` 目标交 Hub 解析；旧修复卡旗标全部报错指向 `rumi task`。
- **HTTP 通道**：hub 启动时挂 `client::http::spawn_http`（`src/hub/mod.rs`）；独立端口无 IP 白名单只绑 127.0.0.1，`--http-port == --port` 时同端口复用、在 accept 路径分流；鉴权 Bearer/x-rumi-token/?token=，准入顺序白名单 > token > 回环限制（配了 token-file 且带对 token 时公网来源可直入，配了白名单时表外来源一律 403，没配 token 时只剩回环）；/assign 严格 JSON、/webhook 兼容纯文本与 text|message|content；每请求一条静默 TCP，回执码 202/200/409/504，ack 10s、同步等待 600s、不等待时 400ms grace 接 job id。
- **终端链接**：`rumi://term/v1/{option|explain|exception|reference|locate|defer}`，source＝32 hex 终端标识，经 `/tmp/rumi-term-{source}/open.sock`（0o700、3s 超时）回投来源 TUI，失败不自动重试；`rumi open` 只转发不直连 hub。
- **共享判据不分叉**：@ 提及解析（mention）被客户端与 Hub 派发同源使用；登录握手/超时（handshake）被 runner 与 TUI 重连同源使用；主题色深（theme）与运行日志（run_log）是 TUI/执行端共享的纯函数件。
