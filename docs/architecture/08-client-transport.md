# 08 · 客户端传输与执行端

本册覆盖 `src/client/` 非 TUI 全部 13 个文件：runner 执行端、headless 执行、设备与 Hub 回落链、HTTP 通道、静默 send、artifact 回执、终端 URI 与主题。
本组覆盖 `src/client/` 下除 TUI 外的 13 个文件：客户端模块入口与登录名（mod）、无头执行端 runner 及其共享执行引擎 execution、登录握手 handshake、Hub 地址候选链与口令选择（device/hub_config）、设备标签与设备侧配置（device）、两条静默派发通道（CLI `rumi send` 与本机 HTTP/Webhook）、执行产物回执 artifact_receipt，以及 @ 提及解析、运行日志、终端链接 URI、主题配色四个共享小模块。它们共同构成「Hub 之外的另一半」：runner 以 `agent=true` 入会领 `ServerMsg::Job`，用 execution 驱动 LLM/外部执行器，把进度（Prog）、工具事件（TaskEvent）、全文分片（turn_chunk）经 TCP 回传 Hub；send/http 则用 `rumi_core::client::Client` 的静默连接派发任务并盯回执。所有连接超时、退避、心跳常量都在本组实测列出。

### `src/client/mod.rs`
- 职责：client 模块根，声明 12 个子模块（artifact_receipt、device、execution、handshake、http、mention、run_log、runner、send、term_uri、theme、tui）；管理跨进程共享的登录名文件与客户端启动选项。
- 关键类型/函数/常量：`saved_name`（读名字文件并经 `rumi_core::protocol::valid_name` 校验）；`name_file`（优先 `RUMI_CONFIG_DIR/name`，否则 `XDG_CONFIG_HOME`（缺省 `~/.config`）`/rumi/name`）；`save_name`（建目录后写入，失败静默）；`ClientOpts`：host/port/token/`host_explicit`（显式 `--host` 时不读写 prefer-hub.json）/name/allow_tools/accept_dm/edit/data。
- 上下游：依赖 `rumi_core::protocol::valid_name`；被 `src/cli/mod.rs`（构造 ClientOpts、调 runner/send/term_uri 入口）、`runner.rs`、`tui/` 使用。

### `src/client/artifact_receipt.rs`
- 职责：执行产物「写入回执」补记：任务卡声明了输出产物但执行器只用 shell 写文件、没报「写入文件」事件时，靠前后指纹对比确认产物真的变了，替它补一条 `ClientMsg::TaskEvent`，让 Hub 的写入闸门放行。仅 execution.rs 内部使用。
- 关键类型/函数/常量：
  - `MAX_BYTES: u64 = 16 * 1024 * 1024`（unix；指纹只核对 ≤16 MiB 普通文件）；`Fingerprint = [u8; 32]`（SHA-256）。
  - `ArtifactReceipt`＋`Baseline`：`Workspace(Option<Fingerprint>)`（工作区相对路径，先取基线指纹）或 `PrivateTempAbsent(String)`（私有临时目录里尚不存在的新文件）。
  - `start`：要求 `state["delivery_state"]["dispatch_id"]` 非空且 `dispatch.output.reference` 存在；spawn_blocking 里建基线。`observe`：只认 `ledger::task::tool_event_succeeded` 的事件；「执行/执行命令」置 shell_succeeded，「写入文件/修改文件/修改」且目标匹配则置 write_recorded。`finish`：仅当 shell 成功、未记写入、且指纹变化（或临时文件新建且 dev/ino 一致）才产出 `TaskEvent{action:"写入文件", result:"完成"}`。
  - 路径安检：`workspace_target`（≤96 字符、禁 `~`/`:`/`\`/控制字符/`.git`、只认 Normal/CurDir 分量）；`private_temp_target`（仅 temp 下「目录/文件」两级，目录 uid=euid 且 mode&0o077==0，事件目标记为 `TMPDIR/{relative}`）；`private_temp_file`（普通文件＋own uid＋nlink==1）；`verify_private_temp_file`；`open_workspace`/`fingerprint`：rustix `openat` 全程 `O_NOFOLLOW|O_DIRECTORY|O_CLOEXEC` 防符号链接逃逸，超 16 MiB 报错（`MAX_BYTES`）。非 unix 桩函数全部拒绝。
- 上下游：依赖 rustix、sha2、`rumi_core::protocol::ClientMsg`、`crate::ledger::task::tool_event_succeeded`；仅被 `execution.rs`（`start_artifact_receipt`、`send_artifact_receipt`、`run_manual_continue`）调用。

### `src/client/device.rs`
- 职责：多设备在场的设备标签与座位语义（模块文档：name+device+session 决定一个座位，重连替换旧 socket；空 session 沿用旧规则；静默入会不进在场）；同时承载设备侧本地状态：运行版本快照、Rumi 进程扫描、linked-devices.json（设备/职责/MCP 服务器映射）与 mcp.json 配置管理，并 re-export hub_config 的全部接口。
- 关键类型/函数/常量（按功能块）：
  - 标签：`MAX_CHARS: usize = 32`；`kind_label`（桌面/手机/未知）、`presence_label`（`桌面 · MacBook`）、`normalize_device`（去控制字符与 `/`、折叠空白、截 32 字符）、`normalize_session`（同规则）、`stable_device`（`{data}/device` 文件优先，首次落 hostname；`hostname_label` 先 /etc/hostname 再 `hostname -s`）。
  - 版本/仓库：`UpdateSnapshot`、`local_update_snapshot`（sha 取 `build_commit` 前 12 字符，状态 idle/unknown）；`update_repo_candidate`（可执行文件所在 git 根优先，回落 cwd）、`primary_repo_and_common_dir`（git common dir 推主仓，`GIT_DIR`/`GIT_COMMON_DIR` 覆盖时不复用，回落 `git worktree list --porcelain` 首行）。
  - 进程扫描：`RuntimeProcessInfo`；`collect_runtime_processes`/`scan_runtime_processes`（`ps -axo pid=,lstart=,command=`、LC_ALL=C；用 device_state 注册表按 pid+started_at 防 PID 复用；无注册按子命令猜 hub/runner/tui；`runner_targets_official_hub` 判 `--host` 或 prefer-hub host 非回环）。
  - linked-devices：`LinkedDevices`（synced_ms/devices/roles/mcp_servers，untagged 兼容旧两段格式）；路径 `{data}/linked-devices.json`；`load_linked_devices`/`save_linked_devices`（tmp+rename 原子写）；`device_roles`/`set_device_roles`；`device_mcp_servers`/`device_has_mcp_server`/`devices_with_mcp_server`；`normalize_mcp_server`（小写、空白转 `-`、上限 96 字节）、`normalize_role`（同法上限 64）。
  - MCP 配置：`mcp_config_path`＝`{data}/mcp.json`；`prepare_mcp_config`（本地文件优先，否则 `RUMI_MCP_CONFIG` 环境变量导入）；`save_mcp_config`（0o600＋原子写）；`normalize_mcp_config`（≤1 MiB、须 mcpServers/servers 对象、enabled:false 归一为 disabled:true）；`managed_mcp_config_path`。
- 上下游：依赖 `rumi_core::protocol`（ClientKind、ProcessState、now_ms）、serde、`crate::device_state`、`crate::repo_policy`、`crate::build_commit`；被 `src/cli/device.rs`、`src/device_rpc.rs`、`src/device_state.rs`、`src/update.rs`、`src/hub/link_mcp.rs`、`src/hub/presence.rs`、`src/executor/duty.rs`、`src/security/perm.rs`、runner 与 TUI 广泛使用。

### `src/client/device/hub_config.rs`
- 职责：Hub 端点配置唯一口径：prefer-hub 配置读取/校验/写回、候选回落链、每跳口令选择，以及 RPC 单目标解析（写操作可能已落地，禁止换 hub 重试）。
- 关键类型/函数/常量：
  - `DEFAULT_HUB_PORT: u16 = 8787`；`is_loopback_host`（localhost/127.0.0.1/::1，去 `[]` 小写比较）。
  - `PreferredHub`（host/port/token 可选＋`fallback: Vec<PreferredHub>`，`deny_unknown_fields`）；`HubCandidate{host,port,token}`。
  - `rpc_target`：prefer-hub host → `crate::cli::read_hub_meta` 的 launch 地址；`rpc_host`把未指定 IP（0.0.0.0/）折成 127.0.0.1；口令＝prefer-hub token → `crate::config::hub_token`（含 keychain/合并密钥）→ 空。
  - `hub_candidates`：主地址恒在链首＋fallback 按序，(host,port) 去重；每轮重连从链首重跑，主 hub 恢复自然回切。`fallback_token`：候选自带 token → 回环候选用 `local_hub_token` → 主 prefer-hub token → 入参主 token。
  - `load_preferred_hub`：合并配置 `rumi.config.json` 的 `prefer_hub` 节优先，无节才读 `prefer-hub.json`（NotFound＝默认空）；`validate_preferred_hub`（host 须合法、port≠0）；`local_hub_token`（先 `{data}/hub.token` 再 `{data}/token`）；`valid_hub_host`（IP 或主机名：总长 ≤253、每段 ≤63、字母数字与 `-`、不以 `-` 开头结尾）；`save_preferred_hub`（只换 host/port/token、fallback 原样保留、tmp+rename、0o600）。
- 上下游：依赖 `crate::config`（PREFER_HUB/CONFIG_FILE/section/hub_token）、`crate::cli`（read_hub_meta/read_trimmed_token_file）；经 device.rs re-export 被 `src/device_rpc.rs`、`src/agent/tools/task.rs`、`src/agent/tools/cron.rs`、`src/cli/channel/cron.rs`、`src/client/tui/hub.rs`（重连候选链）、`tui/mod.rs`、`tui/state.rs` 使用。

### `src/client/execution.rs`
- 职责：共享 Job 执行引擎：把 `ServerMsg::Job` 解析为 `JobReq`，区分聊天/前台/任务/定时 lane，准备工作目录（任务 worktree）、执行上下文（卡快照拼 prompt、外部执行器命令）、会话线（history_key），驱动 `agent::llm` 并把事件流转发回 Hub；传输与 UI 生命周期留在调用方（runner、TUI、hub/jobs）。
- 关键类型/函数/常量（按功能块）：
  - `JobReq`：job_id/runner/scope/asker/to/text/images/transcript/edit/rumi/reissue/voice/chat/task/foreground/cron/queued_ms＋私有 context_state/continue_request/execution_device/execution_role；duty/rules_scope 在 `prepare_execution_context` 用本机数据目录的 `executor_prompt` 现算。`from_server`：从 transcript 抽出首条 `ledger::context::STATE_FROM`（卡快照）与 `task_ops::CONTINUE_FROM`（续跑请求），首条为准、后续标记不覆盖；`is_command_task`（task 且非 chat/foreground/cron）；`local_command`（→ `crate::executor::execution_command`）；`has_retired_adapter`（卡快照 dispatch.executor 非 null 即拒绝）；`context_task_id`。
  - 入口：`run_from_server_job`（Hub 本地执行位用，execution_role="hub"）；`run_plain`/`run_rumi`（cron+edit 先 `repo_policy::prepare_task_worktree`，cron 准备失败带 `CRON_WORKTREE_PREP_FAILED` 前缀回报，hub 据上一轮是否仍在跑判 Skipped/Failed）；`run_manual_continue`（"llm" 走 `llm::resume`，`task_ops::THREAD_KIND` 在任务线新开一轮）；`run_rumi_turn`。旧自动复审拒绝常量 `LEGACY_REVIEW_RETIRED` 已随验收链路移除。
  - 路由与权限：`resolve_rumi_tool_access`（foreground/chat 随席位；任务需 edit 或 task，edit 但席位不可编辑则报错）；`chat_route`（chat→true，task/有卡快照→false）；`light_chat`（恒 false）；`attach_session`（任务走 `task_thread::key`，交互走 `rig_memory::history_key`，后台一 job 一线 `background_key`）；`job_task_id`（续跑请求→卡快照→`ledger::task::owner`）。
  - 驱动与上报：`packed`（Opts 缺省）；`drive`（事件通道容量 32：Execution→Prog Pulse、TurnStats→ClientMsg::TurnStats、ToolEvent→TaskEvent＋artifact.observe、Trace 只进 RunLog、Delta/Replace 更新草稿、Status→Thinking、Milestone→Note；voice 非空走 `llm::run_voice`，side 走 `run_side`，否则 `llm::run`）；`finish`/`finish_with_diag`（Prog Done/Error）；`prog`/`prog_with_diag`。
  - 上下文：`prepare_execution_context`（本地命令执行器改 bin/command_only/omit_rumi_mcp，并 `prepare_local_task_worktree`，缺卡号拒绝启动）；`prepare_task_context`（`ledger::context::assemble` 拼卡快照进 prompt）；`start_artifact_receipt`（chat/foreground/cron/无 job_id 不建）/`send_artifact_receipt`（仅执行成功时发）；`turn_rec_with_relay`（`archive::open_turn_with_relay`）；`job_in_clear`/`dm_other`（/clear 取消匹配）。
- 上下游：依赖 `crate::agent::llm`（Ev/Opts/run*）、`crate::agent::archive`、`crate::task_ops`、`crate::ledger::{context,task}`、`crate::executor`、`crate::repo_policy`、`rumi_core::protocol`、同目录 artifact_receipt/mention/run_log；被 `runner.rs`、`tui/`、`src/hub/jobs.rs`（run_from_server_job）调用。

### `src/client/handshake.rs`
- 职责：入会握手共用件：带超时的帧写入与 Join→Ok 确认，并把登录失败分成「值得换候选」与「明确被拒」两档，供 runner 与 TUI 重连共用。
- 关键类型/函数/常量：`CONNECT_TIMEOUT: Duration = Duration::from_secs(10)`；`write_msg_with_timeout`；`JoinFail`：`Transient`（连不上/写不出/等不到确认，换候选有意义）与 `Refused`（口令错/名字不合法，换候选只会掩盖配置错误），`is_transient`；`send_join_and_confirm`（成功返回 `Vec<Backend>`）；`join_reply`（Ok→欢迎、Err→Refused、其他→Transient）。
- 上下游：依赖 `rumi_core::wire::{read_msg,write_msg}`、`rumi_core::protocol`、tokio；被 `runner.rs`（connection_once）与 `src/client/tui/reconnect.rs` 使用。

### `src/client/http.rs`
- 职责：本机 HTTP/Webhook 派发通道：`rumi serve --http-port` 起的 axum 服务，`POST /assign`、`POST /webhook` 对正在跑的 hub 各开一条静默 TCP 发 Assign，效果与 `rumi send` 相同；wait=true 同步等结果，否则认完系统通知即回 202。`--http-port` 等于 `--port` 时不另开监听：`hub/mod.rs` 的 accept 路径先用 `looks_like_http` 窥探（不消费），HTTP 方法开头的连接进 `serve_connection`（hyper http1 + 同一 Router，token/白名单/wait 照旧），其余进帧协议 `handle`。
- 关键类型/函数/常量：
  - 常量（实测）：`DEFAULT_FROM="HTTP"`、`WEBHOOK_FROM="Webhook"`、`TOKEN_HEADER="x-rumi-token"`、`WAIT_LIMIT = 600s`（与 send 缺省一致）、`ACK_WAIT = 10s`、`DIAL_WAIT = 2s`、`JOB_ID_GRACE = 400ms`（不等待时认完通知再留一会儿接 job id）。
  - 监听与鉴权：`serve`（port=0 不监听；白名单空只绑 127.0.0.1，否则按传入 addr）；路由注册；`authorize_request`（准入顺序固定：白名单 > token > 回环限制；白名单非空时表外来源一律 403、token 对了也不放行；token 已配置时缺失/不对 401、带对则不再要求本机回环；token 为空时白名单空＋`local_only` 只放行回环来源）＋`canonical_ip`（v6-mapped 折 v4）；`authorize`（token 为空放行；来源＝Bearer 头 / x-rumi-token / `?token=`）。
  - 请求解析：`DispatchReq{text,from,runner,to,wait}`；`parse_assign`（严格 JSON 对象）；`parse_webhook`（纯文本 / JSON 字符串 / 对象取 text|message|content）；`normalize`（valid_source 校验 from）。
  - 派发与回执：`dispatch`（每请求 `Client::connect_silent`＋`assign_task_with`；`Watch` 按 `dispatch_notice(from,text)` 全等认系统行，再按 asker/runner/列（Room 或 Dm+to）绑定首个 job_id）；`watch_step`（Done/Accepted/Handoff→Done，Error/Blocked→Failed）；`poll_deadline`（未 ack 超 ACK_WAIT→502；wait 超 WAIT_LIMIT→Timeout；不等待有 job_id 即回，否则等 grace）。`Outcome`→HTTP 码：Accepted 202 / Done 200 / Failed 409 / Timeout 504；JSON 体 `Api{ok,status,job_id,text,error}`。
- 上下游：依赖 axum、hyper、`rumi_core::client::Client`、`rumi_core::protocol::{dispatch_notice,valid_source,Phase,Scope,ServerMsg}`；独立端口由 `src/hub/mod.rs` 的 `spawn_http` 调 `serve`；同端口复用由 accept 路径调 `looks_like_http` + `serve_connection`。

### `src/client/mention.rs`
- 职责：无状态的 @ 路由 token 解析，execution 与 TUI、Hub 派发共用：识别行首房间提及、多目标群发、正文中定位一个可寻址提及，并把 @rumi 从 prompt 里剥掉。
- 关键类型/函数/常量：`leading_room_mention`（行首 `@名字`，分隔符＝空白或中英标点）；`room_mention_group`（连续 ≥2 个提及才算群发，rumi 别名归一为 RUMI）；`Mention{token,start,end}`；`locate_mention`（边界检查＋引用行跳过；已知名字优先，否则认 `is_device_agent_target` 或 `valid_name` 的裸 token）；`prompt_text`（剥 @rumi/@llm）；`mention_body`（挖掉提及段拼余文）；`in_quote_line`（`protocol::is_quote_line`）；`lead_boundary`/`trail_boundary`/`token_start`；`name_cont`（字母数字与 `_ - . /`）；`skip_punct`。
- 上下游：依赖 `rumi_core::protocol::{is_rumi,valid_name,RUMI,is_device_agent_target,is_quote_line}`；被 `execution.rs`（prompt_text）、`src/hub/dispatch.rs` 与 `src/hub/dispatch/mention.rs`、`src/hub/session_route.rs`、TUI 多个绘制/输入模块使用。

### `src/client/run_log.rs`
- 职责：从事件循环抽出的运行日志缓冲：保留最近若干条有价值的 Trace 行与当前输出草稿，供 TUI 侧栏/摘要展示；转圈类短状态不算日志。
- 关键类型/函数/常量：`RunLog{lines: VecDeque<String>, draft: String}`；`push`（`llm::one_line` 压平、worth_log 过滤、与上一条相同去重、上限 12 条（`while self.lines.len > 12`））；`set_draft`；`worth_log`（滤掉「仍在进行/正在思考中/正在接通中…」及「正在…中」≤12 字符无空白的转圈状态）；`draft_clip`（取最后非空行，≤72 字符原样，否则 `…`＋末 71 字符）；`write_log`（side 车道不写日志返回 None）。
- 上下游：依赖 `crate::agent::llm::one_line`；被 `runner.rs`、`execution.rs`（drive 里 Trace/Delta/Replace 写入）、TUI 使用。

### `src/client/runner.rs`
- 职责：无头执行端（`rumi runner`）：单实例锁、以 `agent=true` 入会、循环领 `ServerMsg::Job` 交给 execution 执行、全文分片持久化转发、心跳保活与指数退避重连；绝不自己起 hub。另生成 launchd/systemd 服务样例。
- 关键类型/函数/常量（按功能块）：
  - 常量（实测）：`SESSION: &str = "headless-runner"`、`TURN_CHUNK_ACTION="turn_chunk"`、`JOB_HEARTBEAT_ACTION="job_heartbeat"`、`TURN_CHUNK_BYTES: usize = 8192`。
  - 实例与登录：`instance_lock`（`{data}/runner.lock` try_lock 独占）；`login`（--name 或 saved_name，禁 rumi 别名）。
  - 全文分片：`TurnChunkDisk{seq,source,done,chunk}`→ `TaskEvent{action:"turn_chunk", target:JSON{seq,source,done}, result:chunk}`；落盘 `{data}/log/t/relay/{job_id}.jsonl`；`split_chunks`（按 8192 字节切且保 UTF-8 边界）；`append_turn_chunk`/`read_turn_chunks`（重连后先重放旧分片再续新 seq）。
  - 生命周期：`run`（device_state Registration("runner")、configure task/note 工具、SIGTERM/Ctrl-C watch）；`reconnect_delay`（`200ms << min(failures-1,5)`＝200ms→6.4s 封顶）；`reconnect`（连上 ≥8s 则失败计数清零）；`wait_stop`。
  - 执行：`Running{jobs: HashMap<String,(watch::Sender<bool>,JobReq)>, tasks: JoinSet}`（Drop 取消全部）；`initial_job_dir`（rumi+edit 非 review 非退役适配器：本地命令任务用 base 目录，否则按卡号 `prepare_task_worktree`）；`Running::start`（按 job_id 去重、execution_role="runner"，spawn 分片转发任务＋run_rumi/run_plain，结束补 done 分片）。
  - 连接：`connection_once`：TCP 连接（CONNECT_TIMEOUT=10s）→ `tune_socket` → Join（agent=true、ClientKind::Desktop、session=headless-runner、device=stable_device）→ 上报 `Executors`（本机执行器摘要 + 本地 `mcp.json` 的启用 server 名）、DeviceStatus（版本快照＋deployment）→ 出站 mpsc(64)＋device_state::report；每 30s（interval）发 `Devices List` 探针（等 DeviceReply，超 CONNECT_TIMEOUT 判保活失败）并给每个在跑 job 发 `job_heartbeat` TaskEvent；处理 Job（DM 未开 accept_dm 直接 finish 拒绝）、Cancel、Followup（`agent::followup::push`）、Cleared（job_in_clear 取消）、DevicePing→Pong、Name 改名；坏帧 `skippable_frame` 丢弃继续；断开时取消全部 job、关写端围栏旧 job id、5s 内 drain 任务。
  - `service`：launchd plist（Label `org.rumi.runner`）或 systemd unit（Restart=on-failure、RestartSec=3）。
- 上下游：依赖 execution/handshake/run_log/device、`crate::agent::{llm,followup,tools}`、`crate::device_state`、`crate::repo_policy`、`rumi_core::{protocol,wire,tcp}`；入口在 `src/cli/mod.rs`；`initial_job_dir` 被 execution 测试引用。

### `src/client/send.rs`
- 职责：`rumi send` 静默派发：不进 peers、不写进入/离开，房间只留一行系统通知，任务全文进 Job；随后盯自己那条通知与对应 Prog 直到 Done/Failed/超时，退出码 0/1/2。
- 关键类型/函数/常量：
  - `LOGIN_WAIT = 10s`；`WaitEnd{Done,Failed,TimedOut}`→ `exit_code`。
  - `parse_send_args`：缺省 from=`DEFAULT_SOURCE`（"External"）、host=127.0.0.1、port=8787、timeout=600s；支持 --from/--to/--device/--dm/--host/--port/--token/--data/--no-wait/--timeout；--dm 与 --device 互斥；--to 只认执行器名（含 `/` 拒绝）；已退役旗标 --type/--phenomenon/--rule/--targeted-test/--file/--goal/--target/--output 一律报错指向 `rumi task`。
  - `pick_runner`：未显式指定时仅候选唯一才自动选。`Watch`/`Step`；`watch_msg`：先按 `received_prefix(from)` 认系统通知置 acked，再按 asker/`matches_runner_target`/列匹配绑定首个 job_id；Phase Done/Accepted/Handoff→Done，Error/Blocked→Failed；`same_column`（Dm 须 to 相等，否则 Room）。
  - `execute`：`cli::ensure_hub`（可拉起本机 hub）→ `Client::connect_silent` → `hello`（10s 内等 Ok 取 agents）→ --device 时目标合成 `device_agent_target("*", device, runner||RUMI)` → `assign_task_with` → 等待循环；--no-wait 在 acked 后即退出 0。
- 上下游：依赖 `rumi_core::client::Client`、`rumi_core::protocol`（matches_runner_target/received_prefix/valid_source/DEFAULT_SOURCE 等）、`crate::cli`；入口 `src/cli/mod.rs`（`std::process::exit(entry(args))`）。

### `src/client/term_uri.rs`
- 职责：外部终端链接（`rumi://term/v1/…`）的解析与回投：链接永远回到生成它的来源 TUI（经本机 Unix socket），绝不直连 hub；`rumi open` 是转发入口。
- 关键类型/函数/常量：
  - `MAX_URI: usize = 16 * 1024`；`LinkKind{Option,Explain,Exception,Reference,Locate,Defer}`；`TermUri{source,kind,task,question,version,option,explanation,reference}`。
  - `parse`：仅 ASCII、无控制字符；前缀 `rumi://term/v1/<kind>?`；参数白名单且禁重复；source 须 32 位 hex；source/task/question/version 必填；kind 与 option/explanation/reference 组合矩阵校验。`decode`：手写百分号解码，只认 unreserved 字符，解码后非空、≤1024 字节、无控制字符。
  - unix 实现：`WAIT = 3s`；socket 目录 `/tmp/rumi-term-{source}`（0o700，路径短于 Unix 上限）；`Bridge::start`（/dev/urandom 16 字节→32 hex source，监听 open.sock；先读 u32 长度、超 `MAX_URI+2` 拒绝再分配；source 必须匹配本终端；经 mpsc `Request{link,reply:oneshot}` 交 TUI 确认）；Drop 清理 socket 与目录；`forward`（连来源终端 socket，超时/失败不自动重试——「结果未知，请在来源终端核对」）。非 unix 返回 Unsupported。`entry`（`rumi open 'rumi://term/v1/…'`）。
- 上下游：依赖 tokio UnixListener/UnixStream、`rumi_core::wire`；被 `src/client/tui/term_links.rs`（Bridge/Request）与 `src/cli/mod.rs`（Open 子命令）使用。

### `src/client/theme.rs`
- 职责：TUI 主题与色深解析：主题（彩色/灰阶）与色深（无/16/256/真彩）分开；环境变量优先级 RUMI_COLOR > NO_COLOR/FORCE_COLOR > 终端探测；弱终端降级不发 `38;2`，灰阶只走 Indexed 232..255。
- 关键类型/函数/常量：
  - `ColorLevel{None,Basic,Ansi256,TrueColor}`、`ThemeKind{Color,Gray}`、`Palette`（accent/you/peer/self_corner/body/dim/gold/mist/summary/err/online/ink/code_bg/rule/mention/reply 共 16 色位）。
  - RGB 常量（实测）：`ACCENT=(186,154,255)`、`YOU=(126,214,168)`、`PEER=(126,196,232)`、`SELF_CORNER=(255,255,255)`、`BODY=(232,234,240)`、`DIM=(128,128,140)`、`GOLD=(214,178,92)`、`MIST=(168,170,178)`、`SUMMARY`＝MIST 与纯白中点、`ERR=(232,112,112)`、`ONLINE=(72,199,116)`、`RULE=(189,147,249)`、`MENTION=(90,170,255)`、`REPLY=(168,168,168)`、`CODE_BG=(48,48,58)`；灰阶档 `CODE_BG_RAMP: u8 = 237`、`REPLY_RAMP: u8 = 248`、`BODY_RAMP: u8 = 252`。
  - `ColorEnv`（NO_COLOR/FORCE_COLOR/RUMI_COLOR/RUMI_THEME/COLORTERM/TERM/TERM_PROGRAM）；`load`/`detect`；`level_of`（RUMI_COLOR=truecolor|256|16|0 最优先；NO_COLOR 且无 FORCE_COLOR→None；FORCE_COLOR 0|1|2|3）；`auto_level`（TERM=dumb→None，COLORTERM=truecolor/24bit→真彩，256color 或 Apple_Terminal→256，其余 color 系→16）；`theme_of`（仅 gray/grey 用灰阶）。
  - `Palette::resolve`/`plain`（全 Reset）/`color`（三档映射）/`gray`（真彩也用 Indexed 防老 Terminal 漂色）；`cube`（`STEPS=[0,95,135,175,215,255]`，最近邻量化 `16+36r+6g+b`）。
- 上下游：依赖 ratatui::style::Color；被 `src/client/tui/`（paint/state/mod/transcript/cron/tasks）使用。
