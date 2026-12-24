# 04 · Hub 派发与调度（dispatch / scheduler / 队列）

本册覆盖 Hub 派发与调度全部 13 个文件：消息路由 dispatch*、队列调度 scheduler、执行位/席位/Outbox，以及派发回归测试集 relay_record_tests.rs。

> 收尾口径：终态收口后由 `jobs::maybe_finalize` 按 `finalize_ready`（TODO 全了结或回执结构化声明无事可做）直接 `settle_done` 结案，不另起收尾推理、不补差续派。历史遗留、现行代码不读写：旧 `verify_task`/`queue_receipt_recheck`/逐项验收门禁/补验回环/结案确认已整体移除。
本组覆盖 Hub 的核心骨架：`mod.rs` 的事件循环与共享状态 `Inner`，`dispatch.rs` 的客户端消息路由与派单入口，`scheduler.rs` 的队列、槽位与调度循环，以及围绕它们的类型（types）、席位选择（runner_seats）、任务池视图（task_pool）、出站队列（outbox）、静默 RPC 与工作区操作（workspace）、房间 @mention 语义路由（mention）、会话命令退役（session_route）与纯工具函数（util）。所有文件均以 view 分页真实读到 EOF，行数与任务清单一致（wc -l 实测合计 7513 行）。

### `src/hub/mod.rs`
- 职责：Hub 会话事件循环与生命周期：绑定 TCP、逐连接读帧派发、维护全部共享状态 `Inner`（clients/seats/jobs/room/dms 等）、启动 cron tick 与保活、装载队列与账本恢复、向本进程工具（device_rpc / task / note / cron）安装 `install_hub_dispatch` 直投闭包。是 `hub` 模块的根，所有子模块经 `use ...::*` 共享 `Inner`。
- 关键类型/函数/常量：
  - 常量：`TASK_FROM: &str = "[rumi task state]"`；`HISTORY: usize = 80`；`PROG_KEEP: usize = 4`；`OUT_SOFT: usize = 48`；`WRITE_TRIES: u32 = 3`；`SESSION_KEEPALIVE = Duration::from_secs(10)`（注释说明旧 30s 静默会被中间设备断链）。
  - `PendingFollowup`：投给在跑 job 的追问，任务线按 task_id 续跑、对话线按 runner/scope/to 重开。
  - `Inner`：全部 Hub 状态——clients/Outbox、silent 静默会话集、seats/seat_gen、jobs、room/dms 历史、pending_room_mentions、pending_executor_actions、followups、task/cron 订阅者、loop_subscribers 等。
  - `Hub`+ `shutdown`（先 clear 四个工具直投再 abort）+ `spawn_http`（port=0 不启动；无白名单只绑 127.0.0.1；等于 hub 端口时不开新监听、只往 `http_reuse` 装 token/白名单）。
  - `accept_conn`（accept 后分流：同端口开了 HTTP 且 `looks_like_http` 窥探为 HTTP 方法时走 `client::http::serve_connection`，其余照旧 `handle`）。
  - 任务 MCP 配置不再由 Hub 缓存/下发：远端任务用执行设备自己的 `mcp.json`。
  - `spawn_session_keepalive`：每 10s 向所有 client 发 DevicePing。
  - `start_hub`：history 装载→executor::sync_duties→scheduler::load_queue→事件目录迁移→ledger::enable_with_history→reconcile_running_task_liveness/ run_data_prune→`prune::enforce_log_total_cap` 启动即总量回收（不等每日清理；旧 retire_offline_confirmations / settle_answered_confirmations 已随确认链路移除）→cron tick→本机 device_state 每 30s 刷新→主 select 循环（shutdown/local_job/task_notice/accept）→阻塞线程做 `jobs::project_paused_task_jobs`→安装四个工具直投闭包（各带 2s try_lock 截止 + 2ms 重试）。
  - `handle`：单连接循环，读帧→join/on_client，坏帧 `skippable_frame` 丢掉不断线，写端死亡经 watch 通知，退出时 leave。
  - 尾部子模块声明：clear/cron/devices/dispatch/external_executor/execution_report/editors/history/jobs/join/link_mcp/outbox/presence/prune/room_result/scheduler/session_route/task_pool/task_publication/types/util。
- 上下游：依赖 `rumi_core::protocol`/`wire`/`tcp`、tokio、bytes、serde，crate 内 `ledger`、`executor`、`notify`、`device_rpc`、`device_state`、`agent::{archive,llm,rig_rmcp,tools}`、`client::{http,device}`。被 `cli`（启动 Hub）与各 hub 子模块（共享 `Inner`、常量）使用；`pub(crate) use session_route::{retired_command, RETIRED_COMMAND}` 对外转发。

### `src/hub/dispatch.rs`
- 职责：Hub 消息路由中枢：`on_client` 处理房间连接全部 ClientMsg（Say/Dm/Task/Plan/TaskEvent/Retry/订阅等；历史遗留、现行代码不读写：旧 Mull/LoopIntents/ReviewLoopIntent 变体保留线上兼容、一律回「琢磨已退役」），`on_dispatch` 处理静默连接（只许派单/建卡/工作区 RPC），`dispatch` 是 `rumi send`/Assign 的派单入口；同时承载追问注入、runner 心跳、全文分片回放、执行器选择（@mention/设备/身份能力提示与回落）与断线重放。
- 关键类型/函数/常量（按功能块）：
  - 常量：`TURN_CHUNK_ACTION = "turn_chunk"`；`RUNNER_HEARTBEAT_ACTION = "job_heartbeat"`。`TurnChunkMeta`（seq/source/done）。
  - 预检：`preflight_issue_for_dispatch`（身份能力校验）；`block_queued_job`（预检失败把卡回 Todo 并记原因、移出队列）。旧「预检失败挂待确认/补验超时回环」已随确认与验收链路移除。
  - 执行事件：`on_task_event`——continue/追问注入确认/心跳/turn_chunk/llm_session 外链，其余工具事件按「只写一本账」分流：有归属卡进任务事件目录并折叠，无卡进轮次目录（record_tool_event vs record_turn_tool_event）。`on_turn_chunk`按 seq 去重追加全文到 `agent::archive::open_turn`。
  - 追问链：`restart_action`（todo→Resume，其余 None）；`continue_task`（权限=原提出人或代主人；卡命令 reassign 短路；无运行体先 merge_requirement 再重启，重启失败且 held 则报错不开二份活；否则续跑一轮）；`follow_running`（在跑投递 Followup / HUB_CHAT_HOST 进程内直投，落 followup_route 日志）；`followup_injected`；`attach_chat_followup`；`requeue_followups`（未注入的按会话合并续接或按任务 continue_task）。独立回执复核 queue_receipt_recheck 已随验收链路移除。
  - 计划：`reject_plan_with_receipt`；`seed_plan_requirement`（双门槛：similar_request 同意图 + 步骤双字覆盖率 ≥ `STEP_OVERLAP_THRESHOLD`（rules.rs 实测 0.5），候选必须唯一才塞种子）。
  - 路由主体：`on_client`——静默转 on_dispatch；extra 设备禁 Grant/Rumi；`!rumi` 退役命令拒绝；Ask 归一化为 Say/Dm；Say 分支做 @mention 解析（单点/群组/显式 runner/无指定回落）、去重（duplicate_submission）、先 accept_chat 落盘再 fanout，direct_request 分流：**注册执行器**的点名走 `assign` 对话 job（`flags.mention`，正常 chat 循环+被点名者 duty/usage），**会话 MCP 名目标与确认码**仍走 `route_room_mention` 一次性语义路由；无 direct_request 则 assign 对话 job；Dm 类似；Plan 校验归属+validate_plan_items/results→save_plan→on_plan_update→relay_plan→seed；TaskMerge/Compact 已下线回 Err；其余落 `handle_workspace_request`。`ClientMsg::Executors` 由设备上报执行器摘要与 MCP server 名，Hub 只在对应 Seat 的内存中保存。
  - 重放与杂项：`retry_job`（仅本人、非 managed/review、原链确为「断线取消」才可重放，钉住原设备）；`rumi_say`（仅主人）；历史遗留、现行代码不读写：旧 `mull`已随琢磨退役删除。
  - 静默与派单：`on_dispatch`（TaskEvent/Assign/TaskCreate；旧版 Task 帧拒绝提示更新执行端）；`dispatch`（from 校验 valid_source、normalize_resources、拒绝 --depends-on、默认优先级 `AUTO_PRIORITY`（record.rs 实测 i32::MIN）；带 to 走私信 managed job，否则房间 managed job + 预检失败阻塞）；`ack_dispatch` 仅把派单回执 Sys（`dispatch_notice(from,text)`）发回发起连接，供 `rumi send` / HTTP `/assign` 确认，不广播进房间与 DM。
  - 执行器选择：`resolve_runner`；`resolve_unqualified_room_runner`；`sender_device_fallback_reason`（本机离线/无空槽则回落并给理由）；`hinted_runner_for_unqualified_room`（优先 @显式 > 链接设备 > 身份能力设备 > 发送者设备）；`resolve_room_mention_target`（@ 只认执行器名）；`resolve_chat_mention_target`（可命中会话 MCP，需 session_mcp_granted）；`link_device_hint`/`identity_server_hint`/`identity_device_hint`（多设备歧义报错）/`identity_runner_rejection`；`resolve_runner_for_resources`（无显式时选负载最小且槽未满、无资源冲突的 agent）；`resolve_qualified_runner`（`owner/device/agent` 与 `*` 通配、短机名匹配、唯一性校验）。
  - `build_mismatch_warning`（客户端与 Hub 构建版本不一致提示）。测试：restart_action 映射；`mod relay_record_tests`（见 04b）。
- 上下游：依赖 `super::*`（Inner/types/util）、`crate::client::mention`、`crate::{ledger,task_ops,prompts,security}`、`crate::agent::{llm,followup,archive}`、`crate::client::device`、`crate::integrations`（经 ledger）；子模块 mention、workspace。被 `mod.rs::handle`（on_client）、`join.rs`/`presence.rs`（on_dispatch）、jobs/scheduler（resolve_runner 等）、`client::http`（经 dispatch）调用。

### `src/hub/dispatch/mention.rs`
- 职责：房间 @执行器 点名的收口与执行器动作两阶段确认。注册执行器的点名已改走正常 chat 循环（dispatch.rs 分流，`flags.mention`）；本模块的一次性语义路由（`resolve_room_mention` reply/task/read/write 决策）现仅服务**会话 MCP 名目标与确认码**：构造上下文（近期房间线+上一轮问答）交 LLM 决策，异步经 `LocalJobEvent::RoomMention` 回 Hub 收口；write 决策走外部执行器动作 prepare→主人确认→commit 的适配器契约。另提供 `prepare_executor_action_from_session`：点名会话里 `rumi_executor` 的 prepare_action 经 `LocalJobEvent::ExecutorActionPrepare` 交回此处，复用同一草稿发布/确认码流程。
- 关键类型/函数/常量：
  - 常量：`DUTY_WARN_CHARS: usize = 4_000`（超出仅告警仍完整注入）；`CONTEXT_LINE_CHARS: usize = 1_500`；`ACTION_CONFIRMATION_TTL = Duration::from_secs(300)`；`MAX_PENDING_ACTIONS: usize = 32`。上下文条数用 `history::TRANSCRIPT_LINES`（history.rs 实测 8）；内联回执上限 `room_result::INLINE_BYTES`（room_result.rs 实测 24*1024）。
  - `PendingAction`（asker/runner/action/command/draft/expires）；`request_body`（剥出 @ 后正文，rumi 点名不走此路）；`RoomMention`；`MentionContext`；`MentionPrompt`（注入 duty/usage/read_tools/executor_actions/recent_room）。
  - `room_context`：倒扫房间找同 asker+runner 的上一轮问答对（按消息 id 关联 Done 回复），裁到 TRANSCRIPT_LINES。
  - `decide_room_mention`：读 duty/usage、按授权装载会话 MCP 只读工具（失败降级并标 unavailable）、组装 prompt 交 `resolve_room_mention`。
  - 执行器动作：`executor_action_process`（外部命令 env_clear、stdin JSON ≤1 MiB、stdout ≤1 MiB、190s 超时、kill_on_drop；失败话术统一「先核对外部状态，勿重试」）；`prepare_action`（phase=prepare，preview ≤8192 字节）；`confirmation_code`（`confirm-` + 36 位）；`commit_action`（重验授权命令未变，phase=commit）。
  - `Inner` 方法：`publish_action_draft`（仅主人；预览脱敏检查；发 `TAG_EXECUTOR_ACTION_CONFIRM` 待确认消息，5 分钟内一次）；`take_executor_action`；`confirm_executor_action`（ExecutorActionConfirm 帧入口）；`mention_context`；`route_room_mention`（decision_id 防重；can_write 须主人+原始消息+`chat-v1-` id+无图；spawn 异步决策）；`finish_room_mention`（按路由分支收口：PreparedAction→发草稿、ActionResult/ReadResult/Reply→room_result 归档+persist_chat_item+fanout；Task→`assign_checked`（require_new_card、defer_schedule、goal 裁 500 字）+schedule；Err→只发 Error 不派单）。
  - `room_mention_outcome`；适配器契约测试（对照 `agent/fixtures/adapter-contract.json` 互跑 prepare/commit 载荷）。
- 上下游：依赖 `crate::agent::llm::{resolve_room_mention, RoomMentionRoute, SessionCompletion}`、`crate::agent::rig_rmcp::MentionTools`、`crate::client::mention`、`crate::executor`（duty/usage/executor_actions）、`crate::security::{perm,log_redaction}`、`hub::room_result`、`hub::history`。被 `dispatch.rs`（route_room_mention/mention_context/confirm_executor_action）、`mod.rs`/`jobs.rs`（LocalJobEvent::RoomMention→finish_room_mention）使用；`PendingAction`/`RoomMention` 类型被 `Inner` 字段引用。

### `src/hub/dispatch/workspace.rs`
- 职责：房间客户端、静默 RPC 与本进程工具三路共用的工作区操作：`handle_workspace_request` 统一处理 RoomResult/Note/TaskRead/TaskToolRead/TaskUpdate/JobCancel/TaskControl/TaskReassign/CronControl/CronSave/CronRead/CronPatch；`task_tool_local`/`note_tool_local` 是 install_hub_dispatch 的本机工具入口；`create_task_from_silent` 让任务执行中的 rumi_task 工具建卡（提出人记工作区主人）。
- 关键类型/函数/常量：无数值常量。`sys_reply`；`request_actor`（房间用已认证身份、静默 RPC 才认 --from）；`task_tool_local`（Create→resolve_delegated_runner+start_independent，Created 回执注明「建卡成功不代表接单」，Reused 回 duplicate_of；Reassign/Update/Control 各分支）；`note_tool_local`（直转 `agent::tools::note::execute_request_in`）；`reused_create_receipt`；`resolve_delegated_runner`（create 必须显式 assignee）；`create_task_from_silent`（无主人拒绝；normalize_resources+身份预检）；`handle_workspace_request`（返回 bool 表示是否已处理；TaskControl/TaskReassign 失败时房间连接补发 send_tasks 刷新）。验收回执 verify_receipt 与回答提交 submit_task_answer 已随验收/待决链路移除。
- 上下游：依赖 `crate::hub::{jobs::StartIndependentOutcome, scheduler::normalize_resources, types::HUB_CHAT_HOST, Inner}`、`crate::agent::tools::{task,note}`、`crate::ledger::control`、rumi_core protocol。被 `dispatch.rs`（on_client/on_dispatch 兜底分支）、`mod.rs::start_hub`（task/note 工具直投闭包）调用；实际业务落在 scheduler（update）与 jobs（start_independent/control_task/reassign_task）。

### `src/hub/dispatch/task_queries.rs`
- 职责：Hub 侧任务读面：看板裁剪（`board`）、单卡分页（`show`）与执行器任务分页（`tasks`）都只在这里读账本；写路径不在本文件。
- 关键类型/函数/常量：`enum Action{Board,Show,Tasks}`（`deny_unknown_fields`；状态名按核心账本三态归一再筛）；`first_page`/`default_list_size`；`execute_rpc_with`（解析参数并按 `Access` 注入执行器任务提供者）；`read_board`；`execute_read`；`resolve_task`；`list_tasks`/`list_headline`；`show_record`/`show_task`；`show_summary`；`step_preview`；`show_field`/`show_detail`（按 `ShowDetail` 与 `offset` 分页）；`board_tasks`；测试。
- 上下游：依赖 `crate::ledger::task`（`TaskRecord`/`TaskStatus`）、`agent::tools::task::ShowDetail`、`agent::tools::task_read`（`Access`/`ExecutorTask`/`resolve_task_record`）；被 `hub/dispatch/workspace.rs` 的本地工具读请求调用。

### `src/hub/scheduler.rs`
- 职责：队列持久化与调度核心：`load_queue`/`save_queue` 只恢复待派单（log/queue.json），`schedule` 是非抢占调度循环——收口对账、放行让位卡、消费续派待办、待开始卡自动入队，然后按优先级+FIFO 逐个找 eligible 的 job 交 `jobs::launch_eligible`；同时承载槽位计数（后台/定时分池；对话 lane 不设容量上限）、依赖校验、任务更新与验收权限判定。
- 关键类型/函数/常量（按功能块）：
  - 队列装载：`normalize_resources`（去空/控制字符、排序去重）；`load_queue`——只收 Queued 且非 interactive 的 job；跳过退役 self_heal cron、无运行记录的 cron-only、dispatch_id 失配/卡已收口/已交付的批次；退役适配器卡回 Todo 并记 RETIRED_ADAPTER；旧自动复审（review_of）退役不重放；数量变化即回写。`write_queue`（按 seq 排序 tmp+rename）。旧「离线排队超时」确认的识别与退役（legacy_queue_confirmation/retire_offline_confirmations）已随确认机制移除。
  - 依赖：`DependencyStatuses`（带缓存；stale=缺失/已删不拦但留痕）；`blocking_dependency`；`validate_dependencies`（DFS 检循环+传递可见性）；`trace_stale_dependencies`（失效依赖放行写任务日志+卡 result）。
  - 更新门禁：`blocks_task_update`（资源改须不在跑，依赖改仅工具执行中拒）。验收项补写 apply_acceptance_update 与上限 CARD_ACCEPTANCE_MAX 已随验收链路移除。
  - 槽位（按执行节点 `owner/device` 分池）：`execution_node`；`node_background_count`；`node_task_count`（排除 cron）；`node_cron_count`/`node_cron_limit`；`node_background_limit`——上限解析在 `crate::limits`（execution-nodes.json：节点名>default>`BACKGROUND_SLOTS`，rumi-core protocol.rs 实测 8；配 0 或非法报错不派发）。对话（interactive）不按宿主计容，只保留同会话串行（`running_session_job`）；旧 `session` 配置字段仅兼容解析并保留 0 值报错。
  - 续派与待开始：`activate_pending`（消费卡上 pending 待办：撤回/已归档/已排队去重，pinned_runner 钉设备，assign 成功才移除待办）；`queue_planned_tasks`（Todo 无活 job、上一轮未收口且有历史链→resume_prompt 入队；已执行收口的卡不自动重派，须显式 start/resume 或改派）。已答待决恢复 settle_answered_confirmations 已随确认机制移除。
  - 排序与更新：`sorted_queue`/`rank_queue`（优先级降序+seq FIFO+id 决胜）；`queue_positions`；`update_task`（权限=提出人（空 from 放行）；同步改在队 job 的 priority/resources/depends_on，保存失败回滚）。
  - 身份族：`is_workspace_owner_identity(_with)`（人名/设备短名/本机 OS 用户名等价）、`acts_for_owner`、`is_workspace_owner`、`session_mcp_granted`（主人或 editors.json 授权编辑者）、`same_identity`；`local_os_user`（USER/LOGNAME）。验收权限族（verify_task/apply_task_verification/ensure_independent_verify_allowed/may_write_acceptance/is_designated_receipt_reviewer/close_task_by_owner/is_task_assignee）已随验收链路移除。
  - 调度判定：`task_job`（唯一在跑优先，全 held 取最早，多待执行报错）；`conflicts`（同根卡/merge_sources/资源交集）；`runner_host_for_job`（排除 draining）；`eligible`；`waiting_reason(_with_dependency)`——依次判 held、合并来源未结、依赖、席位缺失（区分已登记/无工具/assignee 缺失）、外部执行器同名单飞、交互 lane 同会话收口（不设容量上限）、cron 专用槽、任务链/资源冲突、后台槽满。
  - `schedule`：scheduling 防重入→reconcile_running_task_liveness→trace_stale_dependencies→activate_pending→queue_planned_tasks→循环 launch_eligible（seq 变化重排序；队列写失败只继续 interactive）→刷新等待状态→publish_tasks。`queued_dispatch_order`。
  - 测试：排序决胜、缺失/删除依赖放行、未成终态依赖阻塞投影、三态依赖等到 Done、等待卡可清依赖。
- 上下游：依赖 `crate::limits`、`crate::ledger::{task,control,task_fold}`、`crate::integrations::cron`（经 load_queue）、`super::jobs::LaunchResult`。被 `mod.rs::start_hub`（load_queue）、dispatch/workspace（update/normalize_resources）、jobs（schedule/eligible/waiting_reason/身份族）、task_pool/runner_seats（槽位计数）广泛调用。

### `src/hub/types.rs`
- 职责：Hub 各职责模块共享的数据类型：job 快照与生命周期、派单旗标、进程内事件、席位与上下文，以及「这条 job 算不算有卡/走哪条 lane」的判定函数——是队列分池与单账本口径的类型基础。
- 关键类型/函数/常量：
  - `Life`：Queued / Inflight 两态。
  - `AskFlags`+ `task` 缺省构造（priority 默认 `AUTO_PRIORITY`）：edit/rumi/images/watch/parent/task/goal/room_context/chat/mention/managed/cron/submission_id/foreground/priority/resources/depends_on/create_spec/create_card/require_new_card/defer_schedule。
  - `HUB_CHAT_HOST: &str = "__hub_chat__"`：本进程执行/对话的虚拟宿主。回执复核随卡数据 ReceiptReview 已随验收链路移除。
  - `LocalJobEvent`（types.rs）：RoomMention/SessionUpdate/ExecutorTasks/ExecutorActionPrepare/Prog/TaskEvent/Client——进程内执行结果统一经 mpsc 回 Hub 锁内处理。
  - `Job`：可序列化队列快照——id/scope/asker/runner/host/execution_device/to/text/room_context/goal/images/answer/status/life/seq/edit/rumi/watch/parent/task/chat/mention/isolated_stop/managed/submission_id/dispatch_id/create_spec/accepted_ms/heartbeat_ms/cron/foreground/priority/resources/depends_on/held/turn；execution/session_id/sent_text 等 `#[serde(skip)]` 不落盘。`cron_only`（cron 且非 managed）、`background`（非 chat 非 foreground）。
  - lane 判定：`job_kind`、`hidden_report`（cron 终态不进聊天历史）、`card_owner`、`inspect_job_card`、`carded`（被更晚 job 接替的老排队不算卡）、`interactive`（`(chat||foreground) && !carded`——建了卡的对话必须让出对话 lane）。
  - `Seat`：一条活连接（person/device/kind/sha/update_state/deployment/agent/editor/gen/session）；`Context`：会话摘要与覆盖集。
- 上下游：`use super::*` 取协议类型；依赖 `crate::ledger::task`（owner/inspect/AUTO_PRIORITY）、`crate::agent::llm`。被全部 hub 子模块使用（Job/AskFlags/Life/interactive 是调度与派单的公共词汇）。

### `src/hub/util.rs`
- 职责：Hub 纯函数工具箱：进度行裁剪、runner 展示与设备钉扎、历史行投影、消息 id 验收等，无状态、无 IO（除 nid 生成）。
- 关键类型/函数/常量：无数值常量（内联裁剪长度：progress_line 状态 24 字/需求 12 字）。`image_caption`；`job_matches_clear`；`pair`（`\0` 连接的有序对键）；`progress_line`+`requirement_line`（剥「原任务：/原始需求：/任务需求：」前缀取首行）；`room_line`；`shown_runner`（rumi 且非设备目标显示 RUMI）；`pinned_runner`/`pinned_runner_parts`（续跑/resume 钉住原执行设备为 `*/device/agent`，避免同名 agent 重新选设备）；`job_host`（host 空则 runner 即宿主）；`person_hint`（`/人/设备` 取人名）；`settled_hist`（Note/Pulse 不算落定）；`hist_line`/`HistoryLine`/`hist_line_ref`（Msg 与非空 Done/Error 才可入上下文，assistant 加 `·assistant` 后缀）；`accept_line_id`（1–64 位字母数字连字符才保留客户端 id 作回放键，否则 nid）；`stored_msg`。
- 上下游：`use super::*`；依赖 `crate::clip_prefix_with_ellipsis`、rumi_core protocol。被 dispatch/scheduler/task_pool/runner_seats/history/presence/jobs 等调用（pinned_runner_parts 与 job_host 是调度关键 helper）。

### `src/hub/session_route.rs`
- 职责：两件事：判定并拒绝已退役的 `!rumi` 会话命令（管理执行器改走终端 `rumi executor`）；按访问权限与频道过滤，列出各执行器当前在跑任务（ExecutorTasks RPC 的数据源）。
- 关键类型/函数/常量：`RETIRED_COMMAND: &str = "!rumi 会话命令已移除；管理执行器请在终端运行 rumi executor。"`；`retired_command`（剥回放包装与前导 @mention 及标点后首词==`!rumi`）；`visible_executor_tasks`（`task_read::Access::for_session` 门禁，Inflight 按 seq 倒序，`llm` 别名归一为 RUMI，`owner/device/agent` 频道按实际席位归属匹配，`*` 通配 owner，按 task_id 去重）。
- 上下游：依赖 `crate::agent::tools::task_read`、`crate::client::mention`、rumi_core protocol。`retired_command`/`RETIRED_COMMAND` 经 `mod.rs` pub(crate) 转发，被 dispatch（Say/Dm/Ask 拒绝、retry_job）使用；`visible_executor_tasks` 被 jobs.rs 的 ExecutorTasks 事件处理调用。

### `src/hub/task_pool.rs`
- 职责：任务池视图（Tasks 快照里的 `TaskPool`）：按执行节点画设备、容量与占用槽（在跑后台 job 填槽、超额计数），列出排队数与可见 LiveTurn；另处理执行端上报的结构化执行状态（ExecutionState）。
- 关键类型/函数/常量：无数值常量（容量来自 `crate::limits::NodeLimits`，`.max(1)` 兜底；配置坏了记日志按缺省画，真正门禁在 node_background_limit）。`parse_host_node`；`node_label`；`DeviceView`（node 是 `owner/device` 身份，name 只是机名可能重名）；`pool_device_node`（host→runner 设备→execution_device→席位反查的归属链）；`task_pool`——可见性=房间/本人提出/本人执行/私信对象；active 按 seq 排；不可见 job 的 ToolWait 工具名隐为「工具」；设备排序按 (name,node,capacity,占用数) 保证快照可复现；slots 是各设备 capacity 之和；queued 排除 foreground/chat/cron_only；`update_execution`（空文本视为旧客户端心跳；JSON 解析失败记日志；状态变化才 publish_tasks，cron_only 不发布）。
- 上下游：依赖 `rumi_core::protocol::{ExecutionState, LiveTurn, TaskPool, TaskPoolDevice, TaskPoolSlot}`、`crate::limits::NodeLimits`、super（shown_runner/execution_node）。被 `jobs.rs`/`presence.rs`（send_tasks 组装快照）与 Prog 处理路径（update_execution）调用。

### `src/hub/runner_seats.rs`
- 职责：执行席位选择：同一人+设备+能力（agent/editor）的多条连接共享一个执行席位，取最早 gen 的那条（第二次登录不抢正在跑的 job 或下一个槽）；处理无工具席位回池与执行端断线回池。
- 关键类型/函数/常量：无数值常量；用 `crate::client::runner::SESSION`（runner.rs 实测 `"headless-runner"`）作首选会话标记。`execution_job_host`（chat→HUB_CHAT_HOST；foreground 直取 runner_host；toolless_seats 按 gen 排除无工具连接后在同设备同人席位里选 `(session!=SESSION,gen)` 最小者）；`reject_toolless_job`（记 toolless gen、job 钉设备回 Queued、写 routing 日志 `EXECUTION_TOOLS_REQUIRED`、promote）；`idle_runner_host`（候选按 (是否满槽,在跑数,gen) 排序取最小）；`has_runner_pair`（同设备是否有 headless-runner 连接）；`execution_host`（同设备同能力取最早 gen）；`requeue_runner_host`（断线：对其全部 Inflight job 发 Cancel、清 host/execution_device/answer/execution、状态「执行端断线，已回到任务池」、archive+save_queue）。
- 上下游：`use super::*` 与 `crate::client::runner::SESSION`；调用 scheduler 的 node_background_limit/count、util 的 pinned_runner。被 scheduler（runner_host_for_job/execution_job_host）、jobs（launch 选宿主、断线处理）、dispatch（sender_device_fallback_reason 经 idle_runner_host）使用。

### `src/hub/outbox.rs`
- 职责：每客户端有界出站队列：慢客户端只丢可丢帧不踢人；进度按 job 合并、Presence/DevicePing 单槽只留最新；整表任务快照（bulk）单槽去重且排在对话/进度之后写出；超大 Tasks 快照只裁线缆帧不动持久记录；写失败有限重试，BrokenPipe/Reset 才判断线。
- 关键类型/函数/常量：
  - `SNAPSHOT_SLOT: &str = "tasks"`；容量常量复用 mod.rs：`PROG_KEEP=4`、`OUT_SOFT=48`、`WRITE_TRIES=3`。
  - `Outbox`（Arc<StdMutex<OutInner>>+Notify）；`OutInner`（q/dead/closed/snapshot 指纹）；`OutItem`（frame/job/droppable/bulk/slot）。
  - `push`：快照同指纹跳过（Ok(false)）；slot 去旧；同 job 进度合并到 PROG_KEEP；droppable 超 OUT_SOFT 丢最旧；Sys/Msg/终态不可丢也不因此踢人。`close`/`mark_dead`；`next_frame`（非 bulk 优先）；`drain`（transient 重试 ≤3 次、20/40/60ms 退避）。
  - `write_transient`（WouldBlock/TimedOut/Interrupted）；`classify`（Note/Pulse 可丢无 job；Thinking/Streaming/Replace 按 job 合并；Presence/ping 单槽；Tasks/TasksPacked→bulk+tasks 槽）；`digest_of`（DefaultHasher）；`delivery_frame`（超帧上限的 Tasks 折半裁剪旧记录直至可编码，附「任务快照已裁剪…持久记录未改动」通知）；`deliver`/`deliver_if_changed`（回答是否真的入队）。
  - 测试：chat 先于快照、快照只留最新、同快照不重发、classify 归类。
- 上下游：依赖 `rumi_core::wire::{frame_of, write_frame}`、bytes、tokio。被 `mod.rs::handle`（每连接 drain）、`presence.rs`/`history.rs`/`jobs.rs`（deliver/deliver_if_changed 发帧）使用。

### `src/hub/dispatch/relay_record_tests.rs`

- **职责**：这是 `hub::dispatch` 的回归测试集（`cargo test --locked --lib hub::dispatch::` 的目标），以 `super::*` 直接驱动 Hub 内部结构 `Inner`，覆盖派单、收尾（direct settle）、回执、点名路由、工作区操作、Cron 调度与重启恢复。旧验收/回执复核/补验/结案确认测试组已整体移除（历史遗留、现行代码不读写）。

## 测试覆盖面（按行为分组，覆盖全文件）

**1. 房间点名 / 语义路由**
`room_mention_routes_once_without_duplicate_dispatch`（HTTP 与 rig 双通道，经 `verify_room_mention_transport`）是最重的用例：mock LLM 网关 + mock MCP 服务器，以**会话 MCP 名**目标验证一次性通道只路由一次、reply/task/read/unknown 四种语义决策（MCP 名 task 建卡被拒）、长结果归档 `log/room-results` 并经 `RoomResult` 分页回读、表格渲染与转义、`recent_room`/`previous_exchange` 上下文裁剪。`named_executor_mention_routes_to_normal_chat_not_one_shot`：**注册执行器**点名改走正常 chat 循环（`flags.mention`、剥 @ 正文、不建一次性决策），duty/usage 取被点名者，确认码仍回一次性通道。配套：`room_mention_picker_lists_only_logical_executor_names`（presence 只列未归档执行器）、`a_group_address_routes_once_through_rumi_without_implicitly_dispatching`（多 @ 收敛为一条 rumi 会话，不隐式派单）、`room_mention_rejects_unusable_model_before_mcp_discovery`（模型预检失败不触碰 MCP）、`direct_mention_reply_does_not_use_old_tool_events_as_evidence`（旧轮工具事件不算本轮证据）。

**2. 执行器动作确认与权限**
`room_executor_action_requires_owner_confirmation_and_commits_once`：prepare/commit 两阶段外部命令，只有主人确认才 commit 且幂等，撤权后确认不执行。`workspace_edit_grant_applies_only_to_rumi_and_can_be_revoked`、`session_mcp_grant_covers_owner_aliases_and_authorized_editors`、`chat_mention_mcp_target_accepts_editors_not_strangers`：编辑授权/MCP 放行仅限主人（含设备坐席别名）与授权编辑者。

**3. 执行器适配器与进程生命周期**
`missing_local_adapter_rejects_create_but_does_not_gate_a_connected_executor`、`adapter_removed_after_enqueue_is_reported_without_running`（入队后适配器消失→报错并暂停，不执行）、`executor_process_cli_lifecycle_uses_task_receipts`（restore/configure/test 走权限门，process 执行结果按字面回执收口）、`stress_executor_adapters_keep_handoffs_and_failures_isolated`（ignored，25 卡并发依赖隔离）、`registered_executors_share_the_same_dispatch_and_archive_rules`、`resuming_a_pinned_local_command_uses_the_same_executor_without_a_remote_seat`、`dispatch_recognizes_linked_devices_without_seats`（`*/device/runner` 解析与排队）。

**4. 聊天回执、追问与私有进度**
`chat_replay_does_not_dispatch_again_after_history_rolls`（chat_receipts 幂等，跨 epoch 拒绝）、`chat_receipt_is_not_issued_if_history_cannot_be_saved`（先落盘后回执）、`stacked_chat_acknowledges_the_new_submission_without_reassigning_the_job` 与 `stacked_chat_is_sent_in_the_running_rig_jobs_next_completion`（追问注入下一次 completion，只注入一次）、`session_stack_falls_back_once_and_does_not_cross_dialogues`（同会话回落合并，不跨人/跨私信）、`natural_approval_and_followup_stay_in_chat_with_the_preceding_choice`（自然语言选择留在聊天，不建卡）、`natural_design_worker_reply_is_an_ordinary_chat_followup`（设计执行器回复按普通追问处理）、`session_update_requires_public_prose_and_suppresses_rapid_repeats`/`session_update_is_private_and_preserves_the_final_reply`（SessionProgress 只发请求者、抑制连发、不覆盖终稿）、`chat_completion_preserves_original_text_and_tool_receipts`（工具回执附在 details，不污染正文与 rig 记忆）、`cardless_turn_starts_and_settles_despite_task_queue_write_failure`、`cardless_chat_tool_events_go_to_turn_dir_not_task_ledger`、`private_turn_details_follow_the_terminal_frame_only_to_its_participants`、`manual_talk_still_records_line`。

**5. Loop 意图（历史遗留、现行代码不读写）**
旧 `loop_intents_are_private_to_their_owner_and_review_requires_the_owner` 测试已随琢磨/循环意图退役移除。

**6. Cron 定时**
`cron_for_test` 夹具：首次运行迁移（`cron_migrates_pending_first_run_into_normal_schedule_once`）、卡面 text 透传（`cron_card_text_reaches_round_job_face`）、paused 卡收口后下一到期正常派发（`cron_paused_task_closes_run_and_next_due_fires`）、工具写入按主人门控与 patch 合并（`cron_tool_local_gates_writes_by_owner_and_merges_patch`）、run-only 轮不建任务卡（`cron_only_runs_write_results_in_cron_without_task_cards`）、上一轮在跑 worktree 锁占用跳过（`cron_worktree_lock_busy_skips_while_previous_run_still_running`）、watch 输入未变跳过/丢源报错（`cron_watch_skips_unchanged_inputs_after_restart_and_surfaces_a_missing_source`）、跟随最新卡与结案后恢复（`cron_follows_latest_task_and_resumes_after_closure`）、progress 需匹配写回执且产出真变化（`cron_progress_requires_matching_write_receipt_and_output_change`）、self_heal 已下线不复活（`retired_self_heal_never_dispatches_and_keeps_its_history`）、重启不重放中断轮（`cron_only_interrupted_run_is_not_replayed_after_restart`）。

**7. 重启恢复、失联回队与单账本**
`restart_keeps_interrupted_dispatch_doing_without_replaying_it`（在途无队列项→保持 Doing＋EXECUTION_LOST_NOTE，不重放）、`restart_keeps_delivered_evidence_and_discards_stale_queue_entry`（已交付证据保留，陈旧队列清空，仍可收尾结案）、`restart_stops_only_tasks_with_a_retired_adapter`（RETIRED_ADAPTER 卡暂停且保留历史会话）、`retired_review_queue_is_not_replayed_or_projected_over_delivery`（旧复核队列不重放、不覆盖交付投影）、`legacy_review_receipt_survives_reconnect_without_dispatch`（真 TCP 重连不触发旧复核）、`pinned_executor_job_stays_queued_and_dispatches_when_a_seat_connects`、`archive_keeps_folded_steps_and_queue_metadata_in_the_same_snapshot`、`todo_card_can_start_from_snapshot_when_history_is_missing`。失联回队组：`lost_inflight_card_requeues_to_connected_runner`（失联在途卡回队到已连接执行器）、`lost_card_stays_doing_after_two_requeues`（两次回队仍失联保持 Doing）、`manually_paused_card_keeps_its_pause_note_when_lost`（人工暂停卡失联保留暂停原因）、`concluded_card_is_not_requeued_after_loss`（已收口卡失联不重派）、`unfinished_dependency_blocks_dispatch_until_update_clears_it`（未了结依赖阻塞派发直到更新清除）。旧 `retires_only_legacy_queue_confirmations`/`recovery_leaves_withdrawn_answers…` 等待决/确认恢复测试已随确认机制移除。

**8. 派单、依赖与扇出**
`fanout_dispatch_publishes_final_state_and_joins_closed_branches`（优先级/资源互斥/依赖 join/取消阻塞）、`external_plan_reports_update_existing_steps_and_reject_duplicate_ids`、`tool_create_writes_no_relay_line_in_room/_dm`（工具建卡不写会话派发行）、`tool_create_returns_merged_receipt_with_duplicate_of` 与 `tool_create_returns_duplicate_receipt_with_duplicate_of`（60 秒去重/合并回执）、`tool_create_keeps_different_dispatch_contracts_separate`（契约任一字段不同即新卡）、`dependency_lookup_preserves_visibility_and_checks_transitive_edges`（可见性、传递边、循环检测）、两个 ignored 基准（`measure_structured_dependency_dispatch`、`measure_fanout_dispatch_with_subscriber`）。旧 `manual_verification_dispatches_downstream_without_another_event`（人工验收释放依赖）已随验收链路移除。

**9. 改派与交接**
`plain_handoff_text_does_not_reassign_and_explicit_note_reaches_new_runner`（自然语言 @ 不改派；显式 reassign 权限+备注透传）、`card_reassign_command_never_creates_an_original_runner_continuation`（在跑先停、`/reassign` 不开原执行续跑轮）。旧 `reassignment_invalidates_receipt_and_replays_do_not_count_twice`/`rejected_receipt_can_return_to_same_executor_only_with_repair_instructions`/`returned_paused_and_queued_tasks_stop_waiting_at_deadline`/`escalated_repair_card_is_not_re_escalated_by_timeout_loop`（驳回回修、补验超时熔断）已随验收/补验链路移除。

**10. 收尾与建卡契约**
`no_change_declaration_closes_directly_without_judge`（执行器声明无事可做时直接结案、无独立裁判）、`finalized_card_wakes_origin_session_with_card_and_result`（结案后唤醒来源会话交代卡与结果）、`silent_create_validates_dispatch_and_persists_the_card`（静默 RPC 建卡校验 dispatch 契约并落卡）、`code_worker_receipts_never_dispatch_another_execution_job`（编码执行器回执不再另派执行 job）。历史遗留、现行代码不读写：旧验收/回执复核组（`run_receipt_review_without_reopening_delivery`、`receipt_review_cannot_pass_without_readback_or_on_changed_checks`、`ledger_receipt_review_closes_only_when_every_target_is_corroborated`、`designated_receipt_reviewer_may_write_acceptance`、`owner_close_card_command_settles_a_delivered_card`、`queued_acceptance_update_applies_to_the_first_job_and_its_delivery`、`planned_card_without_steps_uses_current_receipt_instead_of_a_plan_gate`、`checked_unmet_precondition_ends_without_delivery_or_verification`、`verification_cannot_override_a_failed_literal_receipt_check`、`rejected_card_accepts_hub_readback_in_cli_verify_receipt` 等）与旧裁判测试已整体移除；现行收尾回归见 06 分册 finalize.rs/tests.rs。

**11. 完成声明核对**
`chat_task_claim_publishes_only_current_receipts`（措辞×回执矩阵：声称建卡/派单必须有本轮成功工具回执，否则替换为固定任务回执文案；疑问句/否定句不误伤）、`chat_handoff_reports_only_cards_from_the_current_receipts`、`task_completion_rejects_claim_without_current_receipt`（「已写入笔记」无回执→完成声明未验证）。

**12. Mull 后台联想（历史遗留、现行代码不读写）**
旧 `mull_uses_a_background_slot_and_replies_only_to_the_requesting_socket` 与 `mull_uses_the_configured_rig_transport_without_tools_or_history` 测试已随琢磨退役移除；Hub 收到 `ClientMsg::Mull` 只回「琢磨已退役」。

**13. 已退役命令拒绝**
`retired_session_commands_are_rejected_before_chat_or_job_creation`（`!rumi task/executor/replace/run-read` 在建卡前拒绝）、`retired_auto_promotion_reports_error_without_creating_task`（promote_task 已下线）。

**14. 可见性、执行器查询与会话列表**
`natural_progress_never_changes_the_explicit_task_lane`（自然语言进度询问不改任务 lane）、`executor_lookup_filters_by_assignee_instead_of_backend`（visible_executor_tasks 按 scope/asker/assignee 过滤，含设备通配）、`list_sessions_round_trip_at_scale`（会话列表规模化往返）。

## 关键夹具 / 辅助函数

- **`scratch_inner(tag)`**：在 `std::env::temp_dir` 下建 `rumi-relay-{tag}-{pid}` 临时数据目录构造完整 `Inner`（主人固定 `smc`，`chat_epoch="test-epoch"`，`scheduling=true` 拦住真拉起执行）；各测试结束 `remove_dir_all` 清理，不碰真实 `~/.rumi`。
- **`room_ask(id, text)`**：构造 `ClientMsg::Say{ask:true, runner:RUMI}`；消息 id 统一 `chat-v1-{epoch}-{tag}` 格式。
- **`create(inner, text, to)` / `test_dispatch`**：经 `task_tool_local(Create)` 建标准卡，附固定 `TaskDispatchSpec`（input `fixture/snapshot@v1`、output `fixture/output`）。
- **`active_chat` / `direct_terminal(_with_timeout)` / `next_local_event`**：起一轮在跑聊天；用 mpsc 通道替换 `local_job_tx`，泵 `LocalJobEvent` 直到 Done/Error 终帧（带超时），完全离线驱动，不拉真执行器。
- **mock 网关**：`tokio::net::TcpListener` + axum 起本机 `/v1/chat/completions`（oneshot 通道由测试逐轮喂答案）与 `/mcp/:server`（JSON-RPC initialize/tools/list/tools/call）；`completion_sse` 把整条 completion 拆成流式 chunk 供 rig 循环。写 `llm.json`/`rumi.config.json`/`mcp.json`/`executors/*/executor.json` 到临时目录控制配置与权限。
- **`cron_for_test`**：`@every 1h`、machine=test-machine、pause_after=1 的标准 CronDef。
- 重启模拟统一手法：`save_queue` 落盘 → `scheduler::load_queue` 回读覆盖 `inner.jobs` → 再驱动 `schedule`/`cron_tick`/`reconcile_running_task_liveness`。

## 上下游（被测模块）

- 直接被测：`src/hub/dispatch/`（含 `mention`、`session_route`、`workspace` 的 `task_tool_local`/`cron_tool_local`）、`src/hub/scheduler.rs`（load_queue/schedule）、`src/hub/jobs.rs`（finish_inflight/forward_local_chat/archive）、`src/hub/cron.rs`（busy/decide/run_status）。
- 协作依赖：`src/ledger/task/`（load/save/projected/view/receipt_ref）、`src/ledger/`（query/find/enable_cache）、`src/agent/`（rig_loop、llm、followup、rig_memory、rig_rmcp、tools::{task,executor,cron,note}）、`src/integrations/cron/`（mod/edit/expr/progress）、`src/security/perm.rs`、`src/presentation`（REPLY_STYLE、表格渲染）、`crates/rumi-core`（protocol 消息、wire 帧编解码）、`src/client/device`（save_linked_devices）。
