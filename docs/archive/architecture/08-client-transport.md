# 08 · 客户端传输与执行端

本组覆盖 `src/client/` 下除 TUI 外的模块：客户端模块入口与登录名（mod）、无头执行端 runner 及其共享执行引擎 execution、登录握手 handshake、Hub 地址候选链与口令选择（device/hub_config）、设备标签与设备侧配置（device）、静默派发通道（`rumi send`）、@ 提及解析（mention）、运行日志（run_log）、主题配色（theme）。它们共同构成「Hub 之外的另一半」：runner 以 `agent=true` 入会领 `ServerMsg::Job`，用 execution 驱动 LLM，把进度（Prog）与工具事件（TaskEvent）经 TCP 回传 Hub；send 则用 `rumi_core::client::Client` 的静默连接派发任务并盯回执。所有连接超时、退避、心跳常量都在本组实测列出。HTTP/Webhook 静默入口、artifact_receipt 与 term_uri 已移除。

### `src/client/mod.rs`
- 职责：client 模块根，声明子模块（device、execution、external_agent、handshake、mention、run_log、runner、send、theme、tui）；管理跨进程共享的登录名文件与客户端启动选项。
- 关键类型/函数/常量：`saved_name`（读名字文件并经 `rumi_core::protocol::valid_name` 校验）；`name_file`（优先 `RUMI_CONFIG_DIR/name`，否则 `XDG_CONFIG_HOME`（缺省 `~/.config`）`/rumi/name`）；`save_name`（建目录后写入，失败静默）；`ClientOpts`：host/port/token/`host_explicit`（显式 `--host` 时不读写 prefer-hub.json）/name/allow_tools/edit/data。
- 上下游：依赖 `rumi_core::protocol::valid_name`；被 `src/cli/mod.rs`（构造 ClientOpts、调 runner/send 入口）、`runner.rs`、`tui/` 使用。

### `src/client/device.rs`
- 职责：多设备在场的设备标签与座位语义（模块文档：name+device+session 决定一个座位，重连替换旧 socket；空 session 沿用旧规则；静默入会不进在场）；同时承载设备侧本地状态：运行版本快照、Rumi 进程扫描、linked-devices.json（设备与职责映射）与 mcp.json 配置管理，并 re-export hub_config 的全部接口。
- 关键类型/函数/常量（按功能块）：
  - 标签：`MAX_CHARS: usize = 32`；`normalize_device`（去控制字符与 `/`、折叠空白、截 32 字符，设备名与会话 id 同规则）、`normalize_session`、`stable_device`（`{data}/device` 文件优先，首次落 hostname；`hostname_label` 先 /etc/hostname 再 `hostname -s`）。
  - 版本/仓库：`UpdateSnapshot`、`local_update_snapshot`（sha 取 `build_commit` 前 12 字符，状态 idle/unknown）；`update_repo_candidate`（可执行文件所在 git 根优先，回落 cwd）、`primary_repo_and_common_dir`（git common dir 推主仓，`GIT_DIR`/`GIT_COMMON_DIR` 覆盖时不复用，回落 `git worktree list --porcelain` 首行）。
  - 进程扫描：`RuntimeProcessInfo`；`collect_runtime_processes`/`scan_runtime_processes`（`ps -axo pid=,lstart=,command=`、LC_ALL=C；用 device_state 注册表按 pid+started_at 防 PID 复用；无注册按子命令猜 hub/runner/tui；`runner_targets_official_hub` 判 `--host` 或 prefer-hub host 非回环）。
  - linked-devices：`LinkedDevices`（synced_ms/devices/roles；untagged 兼容旧两段格式）；路径 `{data}/linked-devices.json`；`load_linked_devices`/`save_linked_devices`（tmp+rename 原子写）；`device_roles`/`set_device_roles`；`normalize_role`（小写、空白转 `-`、上限 64 字节）。旧 `mcp_servers` 字段与 `device_mcp_servers`/`devices_with_mcp_server`/`normalize_mcp_server` 已随设备 MCP 映射移除。
  - MCP 配置：`mcp_config_path`＝`{data}/mcp.json`；`prepare_mcp_config`（本地文件优先，否则 `RUMI_MCP_CONFIG` 环境变量导入）；`save_mcp_config`（0o600＋原子写）；`normalize_mcp_config`（≤1 MiB、须 mcpServers/servers 对象、enabled:false 归一为 disabled:true）。
- 上下游：依赖 `rumi_core::protocol`（ClientKind、ProcessState、now_ms）、serde、`crate::device_state`、`crate::repo_policy`、`crate::build_commit`；被 `src/cli/device.rs`、`src/device_rpc.rs`、`src/device_state.rs`、`src/update.rs`、`src/hub/presence.rs`、`src/executor/duty.rs`、`src/security/perm.rs`、runner 与 TUI 广泛使用。

### `src/client/device/hub_config.rs`
- 职责：Hub 端点配置唯一口径：prefer-hub 配置读取/校验/写回、候选回落链、每跳口令选择、最近成功连接的服务器历史，以及 RPC 单目标解析（写操作可能已落地，禁止换 hub 重试）。
- 关键类型/函数/常量：
  - `DEFAULT_HUB_PORT: u16 = 8787`；`is_loopback_host`（localhost/127.0.0.1/::1，去 `[]` 小写比较）。
  - `PreferredHub`（host/port/token 可选＋`fallback: Vec<PreferredHub>`，`deny_unknown_fields`）；`HubCandidate{host,port,token}`。
  - `rpc_target`：prefer-hub host → `crate::cli::read_hub_meta` 的 launch 地址；`rpc_host`把未指定 IP（0.0.0.0/）折成 127.0.0.1；口令＝prefer-hub token → `crate::config::hub_token`（含 keychain/合并密钥）→ 空。
  - `hub_candidates`：主地址恒在链首＋fallback 按序，(host,port) 去重；每轮重连从链首重跑，主 hub 恢复自然回切。`fallback_token`：候选自带 token → 回环候选用 `local_hub_token` → 主 prefer-hub token → 入参主 token。
  - `load_preferred_hub`：合并配置 `rumi.config.json` 的 `prefer_hub` 节优先，无节才读 `prefer-hub.json`（NotFound＝默认空）；`validate_preferred_hub`（host 须合法、port≠0）；`local_hub_token`（先 `{data}/hub.token` 再 `{data}/token`）；`valid_hub_host`（IP 或主机名：总长 ≤253、每段 ≤63、字母数字与 `-`、不以 `-` 开头结尾）；`save_preferred_hub`（只换 host/port/token、fallback 原样保留、tmp+rename、0o600）。
  - `load_hub_history`/`record_hub_history`：读写 `{data}/hub-history.json` 的最近成功连接列表（`HubHistoryFile`/`HubHistoryEntry`，有界、最近在前、按 host+port 忽略大小写去重并更新口令，tmp+rename、0o600）；缺文件或坏文件当没有历史，不挡启动，不参与自动回落，只供 `/hub` 列出并手动切换。
- 上下游：依赖 `crate::config`（PREFER_HUB/CONFIG_FILE/section/hub_token）、`crate::cli`（read_hub_meta/read_trimmed_token_file）；经 device.rs re-export 被 `src/device_rpc.rs`、`src/agent/tools/task.rs`、`src/agent/tools/cron.rs`、`src/client/tui/hub.rs`（重连候选链）、`tui/mod.rs`、`tui/state.rs` 使用。

### `src/client/execution.rs`
- 职责：共享 Job 执行引擎：把 `ServerMsg::Job` 解析为 `JobReq`，区分聊天/前台/任务/cron lane，准备执行上下文（执行器身份与 duty/rules_scope、卡快照拼 prompt）、会话线（history_key），驱动 `agent::llm` 并把事件流转发回 Hub；传输与 UI 生命周期留在调用方（runner、TUI、hub/jobs）。worktree 准备与外部命令执行器分支已移除，工作目录直接取调用方传入的 cwd。
- 关键类型/函数/常量（按功能块）：
  - `JobReq`：job_id/runner/scope/asker/text/images/transcript/edit/rumi/reissue/voice/chat/task/foreground/cron/queued_ms＋私有 context_state/execution_device/execution_role；duty/rules_scope 在 `prepare_execution_context` 用本机数据目录的 `executor_prompt` 现算。`from_server`：从 transcript 抽出首条 `ledger::context::STATE_FROM`（卡快照）与 `task_ops::CONTINUE_FROM`（续跑请求），首条为准、后续标记不覆盖；`task_context`/`context_task_id` 取卡快照上下文与卡号。
  - 入口：`run_from_server_job`（Hub 本地执行位用，execution_role="hub"）；`run_plain`/`run_rumi`（直接用调用方传入的 cwd，不再准备 worktree）；`run_manual_continue`（"llm" 走 `llm::resume`，`task_ops::THREAD_KIND` 在任务线新开一轮）；`run_rumi_turn`。三个执行入口都先看 `JobReq.agent_driver`：有值就转 `external_agent::run`，不走本机 Rig 回合。
  - 路由与权限：`resolve_rumi_tool_access`（foreground/chat 随席位；任务需 edit 或 task，edit 但席位不可编辑则报错）；`chat_route`、`light_chat`；`attach_session`（任务走 `task_thread::key`，交互走 `rig_memory::history_key`，后台一 job 一线 `background_key`）；`job_task_id`（续跑请求→卡快照→`ledger::task::owner`）；`job_in_clear`。
  - 驱动与上报：`packed`（Opts 缺省）；`drive`（事件通道容量 32：Execution→Prog、ToolEvent→TaskEvent、Trace 只进 RunLog、Delta/Replace 更新草稿、Status→Thinking、Milestone→Note；voice 非空走 `llm::run_voice`，否则 `llm::run`）；`finish`（Prog Done/Error）；`prog`。
  - 上下文：`prepare_execution_context`（`executor::job_identity` 定执行器身份，`executor::executor_prompt` 取 duty/rules_scope，失败只记日志）；`prepare_task_context`（`ledger::context::assemble` 拼卡快照进 prompt）；`turn_rec_with_relay`。
- 上下游：依赖 `crate::agent::llm`（`Opts`/`run`/`run_side`/`run_voice`/`resume`/`cwd`/`STARTUP_FAILED`/`EXECUTION_TOOLS_REQUIRED`）、`crate::ledger::run::Ev`、`crate::agent::archive`、`crate::task_ops`、`crate::ledger::{context,task}`、`crate::executor`、`rumi_core::protocol`、同目录 mention/run_log；被 `runner.rs`、`tui/`、`src/hub/jobs.rs`（run_from_server_job）调用。

### `src/client/external_agent.rs`
- 职责：把外部 Agent 的 JSONL 过程接到 Rumi 现有任务执行流，不新增执行器对象、任务状态或第二本账。`JobReq.agent_driver` 有值时，execution 不走本机 Rig，而运行对应驱动；驱动事件只翻译成现有 `Prog`/`TaskEvent`。
- 驱动按 `AgentDriverSpec.name` 分派。`dsh`：启动 `dsh --profile headless --json`，`--permission-mode workspace-write --approval-policy never`，stdin 注入 Rumi 任务上下文与交付/证据要求（改代码前读 AGENTS.md 与架构文档）；Git worktree 时额外授权 common dir。DSH headless 禁用交互式凭据库，使用启动环境或 DSH 自身的 `$DSH_HOME/.env` 回退，缺凭据按错误交付。`copilot`：运行 GitHub Copilot CLI `--output-format json --no-ask-user` 并从 stdin 读任务；只显式授予 `read`/`write`/`shell`（不开 allow-all 工具/路径/URL），Git worktree 授权 common dir；按 session 侧车传 `--session-id` 续同一会话。执行环境继承现有环境，驱动不读取/存储模型密钥。DSH 默认入口 `dsh`、可用 `RUMI_DSH_BIN` 指定；Copilot 默认 `copilot`、可用 `RUMI_COPILOT_BIN` 指定。
- Copilot 事件映射：`session.start`→会话侧车；`assistant.message`→已提交回答/进度，`result` 的 `exitCode` 与最后一条非空回答共同决定完成；`tool.execution_start/complete`→现有工具进度与 `TaskEvent`（Copilot 的 arguments/result 常是字符串化映射，取 path/command 做短摘要）。未知遥测事件忽略。
- 中立契约：`DriverEvent::{Session,Progress,Answer,ToolStart,ToolEnd,Final,Result}`；DSH 原生事件投影 `session/status/text/tool_call/tool_result/final/error`，Copilot 投影 `session.start/assistant.message/tool.execution_*/result`。tool result 只写 Rumi 可识别的完成/失败结果，工具参数与长结果裁短，不进任务首屏。DSH 要求进程退出 0 且 `final.reason.kind=completed`；Copilot 要求进程退出 0 且 `result.exitCode=0`。
- 续跑：按任务 id 原子保存 `{data}/log/agent-driver/<task-id>.json`（driver/session_id/cwd/updated_ms）；下次 deferred/resume 继续 `--session-id` 同一个外部会话，等待期间不驻留进程；已有会话的驱动不能被另一驱动替换（不符时报错）。取消时 kill 后等待子进程退出；无 job 心跳风险由执行端现有 heartbeat 周期负责。
- 扩展边界：调度、账本、TUI 核心不写 DSH/Copilot 分支；厂商差异只在外层 `external_agent` 驱动模块内。新 Agent 只增加驱动选择、命令构造和 JSONL/ACP 解析器，最终仍翻译为同一个 `DriverEvent`；`AgentDriverSpec` 是内部执行方式，不是用户管理的执行器。

### `src/client/handshake.rs`
- 职责：入会握手共用件：带超时的帧写入与 Join→Ok 确认，并把登录失败分成「值得换候选」与「明确被拒」两档，供 runner 与 TUI 重连共用。
- 关键类型/函数/常量：`CONNECT_TIMEOUT: Duration = Duration::from_secs(10)`；`write_msg_with_timeout`；`JoinFail`：`Transient`（连不上/写不出/等不到确认，换候选有意义）与 `Refused`（口令错/名字不合法，换候选只会掩盖配置错误），`is_transient`；`send_join_and_confirm`（成功返回 `Vec<Backend>`）；`join_reply`（Ok→欢迎、Err→Refused、其他→Transient）。
- 上下游：依赖 `rumi_core::wire::{read_msg,write_msg}`、`rumi_core::protocol`、tokio；被 `runner.rs`（connection_once）与 `src/client/tui/reconnect.rs` 使用。

### `src/client/mention.rs`
- 职责：无状态的 @ 路由 token 解析，execution 与 TUI、Hub 派发共用：识别行首房间提及、多目标群发、正文中定位一个可寻址提及，并把 @rumi 从 prompt 里剥掉。
- 关键类型/函数/常量：`leading_room_mention`（行首 `@名字`，分隔符＝空白或中英标点）；`room_mention_group`（连续 ≥2 个提及才算群发，rumi 别名归一为 RUMI）；`Mention{token,start,end}`；`locate_mention`（边界检查＋引用行跳过；已知名字优先，否则认 `is_device_agent_target` 或 `valid_name` 的裸 token）；`prompt_text`（剥 @rumi/@llm）；`mention_body`（挖掉提及段拼余文）；`in_quote_line`（`protocol::is_quote_line`）；`lead_boundary`/`trail_boundary`/`token_start`；`name_cont`（字母数字与 `_ - . /`）；`skip_punct`。
- 上下游：依赖 `rumi_core::protocol::{is_rumi,valid_name,RUMI,is_device_agent_target,is_quote_line}`；被 `execution.rs`（prompt_text）、`src/hub/dispatch.rs` 与 `src/hub/dispatch/mention.rs`、`src/hub/session_route.rs`、TUI 多个绘制/输入模块使用。

### `src/client/run_log.rs`
- 职责：从事件循环抽出的运行日志缓冲：保留最近若干条有价值的 Trace 行与当前输出草稿，供 TUI 侧栏/摘要展示；转圈类短状态不算日志。
- 关键类型/函数/常量：`RunLog{draft: String}`（只保留当前输出草稿，Trace 行不再缓存列表）；`set_draft`；`draft_clip`（取最后非空行，≤72 字符原样，否则 `…`＋末 71 字符）；`write_log`（side 车道不写日志返回 None）。
- 上下游：依赖 `crate::agent::llm::one_line`；被 `runner.rs`、`execution.rs`（drive 里 Trace/Delta/Replace 写入）、TUI 使用。

### `src/client/runner.rs`
- 职责：无头执行端（`rumi runner`）：单实例锁、以 `agent=true` 入会、循环领 `ServerMsg::Job` 交给 execution 执行、全文分片持久化转发、心跳保活与指数退避重连；绝不自己起 hub。另生成 launchd/systemd 服务样例。
- 关键类型/函数/常量（按功能块）：
  - 常量（实测）：`SESSION: &str = "headless-runner"`、`TURN_CHUNK_ACTION="turn_chunk"`、`JOB_HEARTBEAT_ACTION="job_heartbeat"`、`TURN_CHUNK_BYTES: usize = 8192`。
  - 实例与登录：`instance_lock`（`{data}/runner.lock` try_lock 独占）；`login`（--name 或 saved_name，禁 rumi 别名）。
  - 全文分片：`TurnChunkDisk{seq,source,done,chunk}`→ `TaskEvent{action:"turn_chunk", target:JSON{seq,source,done}, result:chunk}`；落盘 `{data}/log/t/relay/{job_id}.jsonl`；`split_chunks`（按 8192 字节切且保 UTF-8 边界）；`append_turn_chunk`/`read_turn_chunks`（重连后先重放旧分片再续新 seq）。
  - 生命周期：`run`（device_state Registration("runner")、configure task/note 工具、SIGTERM/Ctrl-C watch）；`reconnect_delay`（`200ms << min(failures-1,5)`＝200ms→6.4s 封顶）；`reconnect`（连上 ≥8s 则失败计数清零）；`wait_stop`。
  - 执行：`Running{jobs: HashMap<String,(watch::Sender<bool>,JobReq)>, tasks: JoinSet}`（Drop 取消全部）；`initial_job_dir` 直接回调用方给的 base 目录（worktree 自动化已移除）；`Running::start`（按 job_id 去重、execution_role="runner"，spawn 分片转发任务＋run_rumi/run_plain，结束补 done 分片）。
  - 连接：`connection_once`：TCP 连接（CONNECT_TIMEOUT=10s）→ `tune_socket` → Join（agent=true、ClientKind::Desktop、session=headless-runner、device=stable_device）→ 上报 `Executors`（本机执行器摘要 + 本地 `mcp.json` 的启用 server 名）、DeviceStatus（版本快照＋deployment）→ 出站 mpsc(64)＋device_state::report；每 30s（interval）发 `Devices List` 探针（等 DeviceReply，超 CONNECT_TIMEOUT 判保活失败）并给每个在跑 job 发 `job_heartbeat` TaskEvent；处理 Job、Cancel、Followup（`agent::followup::push`）、Cleared（job_in_clear 取消）、DevicePing→Pong、Name 改名；坏帧 `skippable_frame` 丢弃继续；断开时取消全部 job、关写端围栏旧 job id、5s 内 drain 任务。
  - `service`：launchd plist（Label `org.rumi.runner`）或 systemd unit（Restart=on-failure、RestartSec=3）。
- 上下游：依赖 execution/handshake/run_log/device、`crate::agent::{llm,followup,tools}`、`crate::device_state`、`rumi_core::{protocol,wire,tcp}`；入口在 `src/cli/mod.rs`。

### `src/client/send.rs`
- 职责：`rumi send` 静默派发：不进 peers、不写进入/离开，房间只留一行系统通知，任务全文进 Job；随后盯自己那条通知与对应 Prog 直到 Done/Failed/超时，退出码 0/1/2。
- 关键类型/函数/常量：
  - `LOGIN_WAIT = 10s`；`WaitEnd{Done,Failed,TimedOut}`→ `exit_code`。
  - `parse_send_args`：缺省 from=`DEFAULT_SOURCE`（"External"）、host=127.0.0.1、port=8787、timeout=600s；支持 --from/--to/--device/--dm/--host/--port/--token/--data/--no-wait/--timeout；--dm 与 --device 互斥；--to 只认执行器名（含 `/` 拒绝）；已退役旗标 --type/--phenomenon/--rule/--targeted-test/--file/--goal/--target/--output 一律报错指向 `rumi task`。
  - `pick_runner`：未显式指定时仅候选唯一才自动选。`Watch`/`Step`；`watch_msg`：先按 `received_prefix(from)` 认系统通知置 acked，再按 asker/`matches_runner_target`/列匹配绑定首个 job_id；Phase Done/Accepted/Handoff→Done，Error/Blocked→Failed。
  - `execute`：`cli::ensure_hub`（可拉起本机 hub）→ `Client::connect_silent` → `hello`（10s 内等 Ok 取 agents）→ --device 时目标合成 `device_agent_target("*", device, runner||RUMI)` → `assign_task_with` → 等待循环；--no-wait 在 acked 后即退出 0。
- 上下游：依赖 `rumi_core::client::Client`、`rumi_core::protocol`（matches_runner_target/received_prefix/valid_source/DEFAULT_SOURCE 等）、`crate::cli`；入口 `src/cli/mod.rs`（`std::process::exit(entry(args))`）。

### `src/client/theme.rs`
- 职责：TUI 主题与色深解析：主题（彩色/灰阶）与色深（无/16/256/真彩）分开；环境变量优先级 RUMI_COLOR > NO_COLOR/FORCE_COLOR > 终端探测；弱终端降级不发 `38;2`，灰阶只走 Indexed 232..255。
- 关键类型/函数/常量：
  - `ColorLevel{None,Basic,Ansi256,TrueColor}`、`ThemeKind{Color,Gray}`、`Palette`（accent/you/peer/self_corner/body/dim/gold/mist/summary/err/online/ink/code_bg/rule/mention/reply 共 16 色位）。
  - RGB 常量（实测）：`ACCENT=(186,154,255)`、`YOU=(126,214,168)`、`PEER=(126,196,232)`、`SELF_CORNER=(255,255,255)`、`BODY=(232,234,240)`、`DIM=(128,128,140)`、`GOLD=(214,178,92)`、`MIST=(168,170,178)`、`SUMMARY`＝MIST 与纯白中点、`ERR=(232,112,112)`、`ONLINE=(72,199,116)`、`RULE=(189,147,249)`、`MENTION=(90,170,255)`、`REPLY=(168,168,168)`、`CODE_BG=(48,48,58)`；灰阶档 `CODE_BG_RAMP: u8 = 237`、`REPLY_RAMP: u8 = 248`、`BODY_RAMP: u8 = 252`。
  - `ColorEnv`（NO_COLOR/FORCE_COLOR/RUMI_COLOR/RUMI_THEME/COLORTERM/TERM/TERM_PROGRAM）；`load`/`detect`；`level_of`（RUMI_COLOR=truecolor|256|16|0 最优先；NO_COLOR 且无 FORCE_COLOR→None；FORCE_COLOR 0|1|2|3）；`auto_level`（TERM=dumb→None，COLORTERM=truecolor/24bit→真彩，256color 或 Apple_Terminal→256，其余 color 系→16）；`theme_of`（仅 gray/grey 用灰阶）。
  - `Palette::resolve`/`plain`（全 Reset）/`color`（三档映射）/`gray`（真彩也用 Indexed 防老 Terminal 漂色）；`cube`（`STEPS=[0,95,135,175,215,255]`，最近邻量化 `16+36r+6g+b`）。
- 上下游：依赖 ratatui::style::Color；被 `src/client/tui/`（paint/state/mod/transcript/detail 等）使用。
