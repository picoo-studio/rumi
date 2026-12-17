# 05 · Hub 执行收口（jobs）与服务面

本册覆盖 Hub 执行收口 jobs.rs、任务发布投影 task_publication.rs 与服务面全部 15 个文件：入会/在场/历史回放/cron 到点判定/清理裁剪/外部执行器接入/房间结果分页。

> **对账状态（task 1a283a1d9d7-4f9）**：本册「收尾判断（finalize）」节与 05 要点「派单→执行→验收链路中 jobs.rs 的环节」已按现行代码同步（`maybe_finalize` 3343 / `finish_finalize` 3413 / `redispatch_for_gaps` 3457 / `note_finalize_unavailable` 3393 / `card_concluded` 503）。jobs.rs 现 4134 行、scheduler.rs 现 1202 行；旧 `queue_receipt_recheck`/`settle_receipt_review`/`apply_task_verification`/`raise_closure_confirmation`/`project_closure_confirmations` 验收链路已随 d228bbc8 移除。其余逐文件行号（评审基线 5611 行快照）与旧复核测试清单尚待另行对账（见交付回执）。
### `src/hub/jobs.rs`（5443 行）

- 读取深度：全文读取（评审基线 1–5611 行，view 分页至 EOF，含文件尾部测试模块与 `gateway_diag_archive_detail`）；P1 发布投影下沉轮复核发布入口与调用点，其余行号为评审基线快照
- 职责：Hub 侧 job 的执行与收口——把已入队的 job 派到正确执行位置（本机 LLM 会话 / 本机任务执行 / 外部执行器 / 远端 runner），跟踪在途进度与活性，把终态落盘 `log/jobs` 并投影到任务卡，驱动失败/暂停/恢复/失联回排队与一次独立收尾判断（finalize）。文件头自述：「Continue 仅更新任务状态并续派，不向房间发布终态正文」「派发留档、查询与任务模型在 ledger」。

#### 关键类型/函数/常量（按功能块）

**顶层常量（7–27 行，实测值）**
| 常量 | 值 | 行号 | 用途 |
|---|---|---|---|
| `DISCONNECTED` | `"断线取消"` | 7 | 断线终态文案 |
| `MAX_SESSION_UPDATES` | `2` | 8 | 每轮会话进度提示条数上限 |
| `SESSION_UPDATE_GAP` | `12s` | 9 | 会话进度提示最小间隔 |
| `REPORT_REASON_CHARS` | `80` | 14 | 终态失败摘要限长 |
| `RUNNER_HEARTBEAT_LEASE_MS` | `180_000`（3 分钟） | 16 | 判死租约：进度行/心跳/受理时间三者最大值超过即判失联 |
| `EXECUTION_LOST_REQUEUE_MAX` | `2` | 18 | 同卡失联自动回排队上限，超过留暂停 |
| `REQUEUE_LOST_NOTE` / `CONCLUDED_LOST_NOTE` / `LOST_STAYED_NOTE` | 文案 | 20/22/25 | 失联三种去向的说明 |
| `DELETED_TASKS_LIMIT` | `20` | 27 | 「最近删除」一屏条数 |
| `MISSING_REVIEW_OUTPUT` | 文案 | 565 | 复核找不到本地交付物 |

**局部数值（实测）**：发布合并循环空转 `75ms`（task_publication.rs:218）；`dispatch_input_excerpt` 与回执摘录截断 `8_000` 字（652、1162）；本机 LLM 事件通道容量 `32`（1168）、外部执行器网络转发通道 `64`（3777）；去重窗口 `RECENT_MS = 60_000`（1480）；`failure_reason` 首行截 `200`（302 附近）；复核证据/错误摘录截 `300`（review_results、parse 等）；执行者 duty 摘要截 `600`（job_request）；chat 反思问题原文截 `900`（settle）；改派回执 runner 截 `96`、error 截 `256`（reassign_task）。同卡合并上限 **1 次**（`merge_similar_task`：`requirement_updates` 非空即 `Split`）。

**类型**：`MergeOutcome`（30，同主题合并五种结局：AwaitingVerification/Failed/NotMerged/Merged/Split）、`StartIndependentOutcome`（39，Created/Reused）、`TaskJobView`/`TaskPublication`（已下沉 task_publication.rs:12/21，任务列表快照）、`LaunchResult`（383 附近：Handled/Blocked/QueueWriteFailed）、`ReviewResult`（4952 附近，逐项复核 JSON + receipt_id）。`Job`/`Life`/`Inner`/`AskFlags` 等经 `use super::*`（28 行）来自 hub 模块。

**job 启动与入队**
- `start_independent`（1960）：独立派发入口。校验 acceptance/dispatch（`validate_observable_checks`、`validate_dispatch_spec`、ledger 目标可见性）→ 资源/依赖/执行者校验 → 先建 `submission_id` → `duplicate_submission`（1469，60s 窗口同文同图同契约去重）→ chat 命中在途卡号则 `attach_chat_followup` → 非 chat 走 `merge_similar_task`（2208，唯一同主题卡才并；已并过 1 次则 Split 另建卡）→ `assign_checked` 入队；带 dispatch 的 create 用首个 job id 作 dispatch_id；静默客户端发 `created_task_receipt`（2172 附近）。
- `assign` / `assign_checked`（3455/3468）：核心入队。待回执复核的卡拒绝续派；runner 归一（device/agent 三段名、RUMI）；`require_task_executor` 校验；纯 chat 复用 `running_session_job` 在途轮；`runner_host` 定位主机，外部执行器先做 `Backend::Process.argv` 预检；构造 `Job{life: Queued, seq, dispatch_id, …}` 插入 `self.jobs`；非交互 job `save_queue` 持久化（失败回滚）；带 acceptance 时 `archive_card("queued", …, Some(checks))` 建卡，失败即撤 job；`schedule()` 触发调度（cron/defer 除外）。

**执行位置选择（本机/headless/外部执行器/runner）**
- `launch`（3646 附近）→ `launch_eligible`（3659）：`eligible` 不过返回 Blocked；`job_request`（3798）组装 `ServerMsg::Job`（voice、duty、transcript、任务状态 JSON、`dispatch_input_excerpt` 注入 input_body、执行器名册、link_mcp 提示、房间上下文）；非 chat 的 MCP 配置先取发单人快照，本机任务在快照缺失或为空时回落 Hub 的 `mcp.json`（`task_mcp_config`），远端任务交给执行设备自己的 `mcp.json`；置 `Life::Inflight` 并写 `execution_device`（本机取 `local_execution_device`，远端取 seat.device）；非交互先 `save_queue` 出队（失败回滚为 Queued，返回 QueueWriteFailed）。分派：
  1. `request == None` 或 `job.chat` → `launch_local_chat`（1034）：Hub 本机 LLM 会话（`crate::agent::llm::run`，Opts.kind = "chat"/`RECEIPT_REVIEW`，session_mcp 按授权挂载，`archive::open_turn` 开归档，事件经 `forward_local_chat`(403) 限流转 `LocalJobEvent`）。duty 缺省取 RUMI；`job.mention`（点名对话）改注入被点名执行器的 duty+usage，并在主人身份且执行器有登记动作时挂 `executor_action_prepare` 回调（`rumi_executor` prepare_action 经 `LocalJobEvent::ExecutorActionPrepare` 交回 Hub）。
  2. `host == HUB_CHAT_HOST` 非 chat → `launch_local_job`（3755）：`uses_external_executor`（3741，非 rumi 且无本地 turn manifest）为真走 `external_backend`（3745，`executor::local_process` → Process，否则 `python_adapter` → Python）交 `super::external_executor::run`；否则本机 headless 执行 `crate::client::execution::run_from_server_job`。
  3. 其他 host → `send_to(&host, &request)` 发给远端 runner 客户端。
- 取消：`send_job_cancel`（1021 附近）本机走 `local_job_cancels` watch 通道，远端发 `ServerMsg::Cancel`。

**在途记录与活性**
- `on_job_prog`（1369）：执行端进度分派——Pulse 更新执行态、Streaming/Replace 累积 answer、Thinking/Note 更新 status 并 `touch_job_progress` + `publish_tasks`、Done/Error → `finish_inflight`；`guard_reason` 命中记 guard 不终态；回执复核 job 只认 Done/Error。
- `touch_job_progress`（1673 附近）：`ledger::persist_meta(phase="inflight")` 写 `log/jobs` 进度行（cron 除外）。
- `reconcile_running_task_liveness`（724）：按 `latest_liveness_ts`（进度行 updated_ms、heartbeat_ms、accepted_ms 取最大）超 `RUNNER_HEARTBEAT_LEASE_MS` 判死；交互 lane 也覆盖（否则对话 lane 永久卡死）；有卡的走 `settle_lost_task`（808）：手动暂停不动文案；`card_concluded`（908 附近，有验收结论/步骤全完成/结果非失联说明）→ Paused 不重跑；否则 `requeue_lost` 日志计数 < 2 且 runner 在线 → 先落卡 Queued 再 `assign` 续派（顺序反了会被孤儿判定按回 paused），否则 Paused 留 `LOST_STAYED_NOTE`。第二遍扫账本：Running 但无活 job 且无 pending 的卡 `mark_paused_with_reason(EXECUTION_LOST_NOTE)`。调用点：`scheduler.rs:1398`（每次 schedule）、`join.rs:246`（设备断开）、`mod.rs:287`（周期）。
- `note_turn_stats`（1352 附近）/`interactive_turn`（373 附近）：一轮统计只记交互 lane。
- `end_disconnected`（4174）：任务类 job 断线落 `paused`（`disconnect_pause_note` 带设备+时间戳），线上仍推 Error「断线取消」；普通派发直接 Error 终态。

**回执落盘 log/jobs 与任务投影**
- `archive` / `archive_card`（1700/1705）：`ledger::task::on_job_with_acceptance` 投影卡片（isolated_stop 且同卡还有其他 job 时不动卡）→ `ledger::persist_meta` 写 job 行；done/accepted 但卡未 Done 时改用 `unsettled_card_report`（5277）作失败摘要、phase 换成卡的 display_status。`remember_job`（1662 附近）queued 时补等待原因。
- `project_paused_task_jobs`（919）：**仅 hub 启动时一次**（`mod.rs:354` spawn_blocking 调用）。把 Paused 卡在 `log/jobs` 里仍是未完结 phase（running/continue/handoff 等，`is_unfinished_task_phase`）的行改写为 `paused`——即「重启时仅有在途记录、没有可恢复队列项的卡暂停等待人工核对」的落盘半边；dm 卡只对原提出人可见的投影生效；done/scheduled 行不动（见测试 5330 附近）。
- 任务列表发布：投影与节流已下沉 `task_publication.rs`（见下节）；jobs.rs 只留入口——`send_tasks`（1612）有 tokio runtime 走 `task_publication::queue_task_publication`、否则 `publish_now`；`task_publication`（1622）构造快照上下文（排队位置、依赖阻塞与等待原因仍由调度侧提供）；`publish_tasks`（1676）调度中只置 pending 标志，否则遍历订阅者合并发布；`send_task_detail`/`send_deleted_tasks`（1591/1606）详情与最近删除按需拉取。

**收尾判断（finalize：一次独立推理收口；d228bbc8 极简化后取代旧逐项验收/只读复核链路）**
- 触发 `maybe_finalize`（3343）：job 终态经 `emit_terminal_as`（3289）→`archive_card`→`on_job` 投影到卡后调用。门控＝卡 doing、未删/未暂停、`finalize_ready`（TODO 全了结 **或** 回执结构化声明无事可做）、不在 `finalizing` 集合、无本卡活 job。未配模型→`note_finalize_unavailable`（3393）写「收尾：…停在 doing，可重派或人工处理」一行（这行证明已过触发门，非静默断链）；有模型→spawn `rig_loop::complete_once`（系统提示 `finalize::system_prompt`、输入 `build_input` 含每条 TODO 的 no_change 登记与 self_check 实测基线），结果经 `LocalJobEvent::Finalize`（851）回灌。
- 回灌 `finish_finalize`（3413）：`parse_verdict`（调用/解析失败按「补 TODO」兜底，不新增状态）→`apply_verdict`→save→按卡状态写日志（Done=`finalize:done`、Todo=`finalize:await_owner`、Doing=`finalize:gaps`）→`publish_tasks`；未收尾（closed=false）则 `redispatch_for_gaps`。
- 续派 `redispatch_for_gaps`（3457）：新 TODO 已回卡，按续跑口径 `control::resume_prompt`+`assign` 再派一轮（managed/task、parent 取上一 job、edit 按 `edit_granted`）；执行者不在线停 doing 等重派或人工处理。
- 防无限回环：`apply_verdict` 连续第 `FORCE_CLOSE_AFTER=4` 次判未完成强制收尾；执行器连续声明无事可做（`delivery_declares_no_change`）者**收敛到待提出人拍板**（Todo＋note「待提出人拍板（结案或继续）」＋**可机读标记 `owner_decision{reason,gaps,default:"close",raised_ms}`**，`finish_finalize` 记 `finalize:await_owner`、`closed=true` 故不再 `redispatch_for_gaps`），其余强制 Done。提出人 stop＝结案（control::record 见 owner_decision 置 Done）、start/resume/改派/追加要求＝继续（清标记）。裁判对 no_change 独立复核（依据不足判 gap）。旧 `queue_receipt_recheck`/`settle_receipt_review`/`apply_task_verification`/`raise_closure_confirmation`/`project_closure_confirmations` 验收链路已整体移除（详见 06-ledger finalize.rs/lifecycle.rs 分册）。

**失败/暂停/恢复/控制**
- `finish_inflight`（4207）：终态收口总闸。isolated_stop 强制 Error/STOPPED；cron/复核直接 settle；`QUEUE_SKIPPED` 落 paused 不计失败；`EXECUTION_TOOLS_REQUIRED` → `reject_toolless_job`；`not_executed_report` 须 `check_not_executed` 且卡 Running、dispatch_id 匹配、独占批次才采纳为 not_executed，否则 failed；`unsupported_completion` 无成功工具回执的完成声明打回 Error；STOPPED 不进闭环；正常结束把未确认追问 `requeue_followups` 续跑。
- `settle`（4365）：分流复核/cron/`manual-continue:`（结论回写卡 steps+`continue_result` 日志）/chat（`chat_task_report`）；`STARTUP_FAILED` 直接终态；Error 或空回执 → `mark_blocked`（4792，保留卡上「已做」段，pending 问题走 `pending_gate_notice`）+ `stop_chain_on_pending_gate`（4690 附近，仅卡真有待决才停同链）；成功且卡真 Done → `archive("accepted")` + `tell(Accepted)` + `retire_superseded_queued_jobs`（4652，清同卡更早 seq 的旧排队 job 防双答）。
- `control_task`（2673）：Delete（软删+cleared 落盘）/Stop/Pause（排队 job pause 置 held、stop 移除；落盘失败回滚；在途发 Cancel）/Resume/Start（held 先释放；否则 `resume_prompt` 续派，reroute 交 RUMI，`pinned_runner_for_resume` 钉住原执行者；retired adapter、待回执复核拒绝）。
- `cancel_job`（2588）：单 job 取消，仅发起人；唯一 job 时记 Stop；isolated_stop 不连坐卡。
- `answer_task`/`withdraw_task_answer`：待决问题作答（拼 resume_prompt+答案头/选项/正文/验收脚注，`control::answer` 落盘续派）与撤回（仅 Queued 未执行可撤，撤后无 pending 落 Paused）；结案确认例外——问题号不是 job，直接 `control::answer` 同步收口（close→Done、continue→Paused），不进续跑队列。
- `reassign_task`/`apply_reassign`（2943/2966 附近）：仅主人/发起人/rumi；在途须先停；换 runner、`begin_dispatch(nid())` 新批次、note 入 requirement_updates、`control:reassign` 日志、resume_prompt 续派；改派回执截 96/256 存卡。
- `release_yielded_cards`（3384）：让位交接卡等老 job 真收口才放行（Planned→Queued），用 `tool_event_lines` 重算事实清单防重复写操作；每次调度扫一遍即重启自愈。

**其他**：`retag_msg`/`tag_assign_for_job`（3213/3236 附近）真建卡后把发起发言标 assign+卡号；`result_marker`（4152 附近）任务终态标 TAG_RESULT；`publish`（4841 附近）后台 lane 终态不进 hist.json（`report_hidden`/`hidden_report`），房间长回复走 `room_result::for_chat`；`terminal_report`（4933）Error 只剩「已停止/断线取消/空」时补卡号+80 字失败摘要；`gateway_diag_archive_detail`（5578）网关诊断附进归档正文。文件内测试：启动 paused 投影、复核结论仅供参考（无回执归属/关键词门禁）、JSON 解析四例；快照瘦身单测随投影下沉 task_publication。

#### 上下游

- `use super::*`（28）：Job/Life/Inner/AskFlags/Hist/Phase/LocalJobEvent 等均来自 `src/hub/mod.rs` 及兄弟模块；`mod jobs` 声明于 `mod.rs:517`。
- **scheduler**（`src/hub/scheduler.rs`）：`schedule`（1391）调 `launch`（LaunchResult，1392）与 `reconcile_running_task_liveness`（1398）；jobs.rs 反向调 `scheduler::normalize_resources`、`legacy_queue_confirmation`、`apply_task_verification`（936）、`ensure_independent_verify_allowed`（962）、`eligible`/`save_queue`/`queue_positions`/`blocked_dependency`/`waiting_reason`。
- **ledger**：`crate::ledger::{query, persist_meta, root, job_root_sender, load_plan, is_unfinished_task_phase}`；`ledger::task::{load, save, matching, owner, view, view_one, view_deleted, on_job_with_acceptance, on_progress, merge_requirement, append_log, read_log, mark_paused_with_reason, note_receipt_review, check_not_executed, unsupported_completion, tool_history, tool_event_lines, ledger_checks, review_ledger_delivery, paused_recovery_views, …}`；`ledger::control::{record, check, answer, resume_prompt, pending_confirmation, same_requester_identity}`；`ledger::context::task_state`。
- **executor**：`crate::executor::{require_task_executor, is_archived_name, local_process, python_adapter, prompt_for, executor_prompt, read_duty, read_usage}`。
- **archive/agent**：`crate::agent::archive::open_turn`（chat 归档）；`crate::agent::llm::{run, Opts, Ev, cwd, which_bin, RECEIPT_REVIEW, STARTUP_FAILED, EXECUTION_TOOLS_REQUIRED, ReviewReceipt, ReviewTool}`；`crate::client::execution::run_from_server_job`（本机 headless）；`super::external_executor::{run, Backend}`。
- **dispatch**：`queue_receipt_recheck` 定义在 `dispatch.rs`，由 `emit_terminal_as` 调用；`start_independent`/`control_task`/`answer_task`/`reassign_task` 等被 `dispatch.rs`、`dispatch/workspace.rs` 调用；`session_route::visible_executor_tasks`、`lane_yield`、`room_result`、`link_mcp`、`util::pair` 为兄弟模块。
- **task_publication**（`src/hub/task_publication.rs`）：`send_tasks`/`publish_tasks` 调 `queue_task_publication`/`publish_now`；`task_publication` 构造 `TaskPublication`/`TaskJobView` 并用 `queued_waiting_from_status`。投影只读 Hub 状态，调度权不动。
- **调用点**：`mod.rs:287`（周期活性核对）、`mod.rs:354`（启动 `project_paused_task_jobs`）、`join.rs:246`（设备断线核对）；回归测试在 `dispatch/relay_record_tests.rs`。

### `src/hub/task_publication.rs`（427 行）

- 读取深度：全文读取（1–427 行，含 L233–427 测试模块）。
- 职责：任务发布投影——把 Hub 的排队/执行状态投影成整表任务快照，合并节流后推给订阅客户端。调度权仍在 Hub（jobs/scheduler）：本模块只读状态做投影与发布，不改队列与任务账本；快照构造所需的排队位置、依赖阻塞与等待原因由 jobs.rs 调度侧（`Inner::task_publication`）提供。P1 重构自 jobs.rs 下沉，任务卡协议字段、账本格式与 log/jobs 语义不变。

#### 关键类型/函数/常量

| 名称 | 行号 | 用途 |
|---|---|---|
| `TASK_SNAPSHOT_GAP = 5s` | 10 | 整表任务快照最小推送间隔：发出后歇 5s，期间只保留最新一份，最终态必发 |
| `TaskJobView` | 12 | 单 job 的投影字段（runner/device/priority/resources/waiting/queue_order） |
| `TaskPublication` | 21 | 快照上下文：数据目录、person、Outbox、packed、jobs/active 映射、TaskPool |
| `TaskPublication::message` | 32 | ledger 全量视图 + 在途覆盖（inflight/queue_order/waiting）+ `pause_orphan` + `apply_missing_assignee`；packed 时 `slim_ended_detail` 后经 `pack_tasks` 压缩，失败回落未压缩 `Tasks` |
| `ended_status`/`slim_ended_detail` | 86/92 | 结案卡（done/cancelled/failed/not_executed）列表只留摘要，详情按需 `TaskDetail` 再拉 |
| `queued_waiting_from_status` | 103 | 从 status 的「（排队中：…）」标记提取等待原因 |
| `apply_missing_assignee` | 109 | 执行者已归档的卡补 `MISSING_ASSIGNEE` 标记；结案卡不动、已带标记不重复追加 |
| `queue_task_publication` | 148 | 按 Outbox 指针合并快照（OnceLock 全局槽表）、`deliver_if_changed` 去重、发出后歇 `TASK_SNAPSHOT_GAP`、空转 75ms（:218）；PublicationGuard 在 runtime 关闭时清理合并槽 |
| `publish_now` | 224 | 无 tokio runtime 时的同步发布路径：直接编码投递，不走合并节流 |

- 测试（L233–427）：packed 快照瘦身只留开放卡详情、排队标记提取、缺失执行者标记只作用于归档执行者、message 在途覆盖与孤儿暂停、合并槽每客户端只留最新快照。

#### 上下游

- `use super::*`：Outbox/ServerMsg/deliver/deliver_if_changed/nid 等来自 hub/mod.rs 及兄弟模块；`mod task_publication` 声明于 `mod.rs:538`。
- 依赖：`crate::ledger::{query, JobQuery, load_plan}`、`crate::ledger::task::{view, load, pause_orphan, MISSING_ASSIGNEE}`、`crate::executor::is_archived_name`、`rumi_core::protocol::{TaskPool, pack_tasks}`。
- 调用方：`jobs.rs::send_tasks`（1612）、`jobs.rs::publish_tasks`（1676）、`jobs.rs::task_publication`（1622，构造 `TaskPublication`/`TaskJobView` 并用 `queued_waiting_from_status`）。

## 本组要点 · 05a（供主文档）

- **派单→执行→验收链路中 jobs.rs 的环节**：`start_independent`（校验/去重 `duplicate_submission`/合并 `merge_similar_task`）→ `assign_checked`（建 Job 入队+`save_queue`+带 acceptance 时 `archive_card` 建卡）→ scheduler.`schedule` 挑中后 `launch`/`launch_eligible` → `job_request` 组装 Job 消息 → 三路执行（`launch_local_chat` / `launch_local_job`（外部 `external_executor::run` 或本机 `run_from_server_job`）/ `send_to` 远端 runner）→ 进度 `on_job_prog`+`touch_job_progress`（log/jobs inflight 行）→ 终态 `finish_inflight` → `settle` → `emit_terminal_as`+`archive_card`（log/jobs 终态行+卡片投影）；卡未结案时 `maybe_finalize`（按 `finalize_ready`）发起独立收尾判断 → `finish_finalize`：`parse_verdict`→`apply_verdict`，done 结案 / gaps 转新 TODO 经 `redispatch_for_gaps` 续派 / 执行器连续声明无事可做收敛到待提出人拍板（详见上节「收尾判断」）。
- **执行位置决策规则**：chat/复核 → Hub 本机 LLM 会话；host==HUB_CHAT_HOST 且非 chat：rumi 或有本地 turn manifest → 本机 headless 执行，否则外部执行器（先 local_process，再 Python adapter，未登记拒派）；其他 host → 远端 runner 客户端。execution_device 本机取 local_execution_device、远端取 seat.device。
- **重启时在途记录的暂停语义**：启动仅一次 `project_paused_task_jobs`（mod.rs:354）把 Paused 卡在 log/jobs 中未完结 phase 的行改写为 paused（done/scheduled 不动）；运行期 `reconcile_running_task_liveness` 按 180s 租约（进度/心跳/受理取最大）判死，`settle_lost_task` 三分去向：手动暂停不动、已有结论（`card_concluded`）Paused 不重跑、否则自动回排队最多 2 次（`EXECUTION_LOST_REQUEUE_MAX`），超限或 runner 离线留 Paused；账本 Running 无活 job 无 pending 的卡 `mark_paused_with_reason` 等人工核对。
- **关键数值实测**（jobs.rs 行号为评审基线快照）：判死租约 180_000ms（:16）、失联回排队上限 2（:18）、快照间隔 5s（task_publication.rs:10）、会话进度 2 条/12s（:8–9）、失败摘要 80 字（:14）、最近删除 20 条（:27）、去重窗口 60_000ms（:1480）、输入/回执摘录 8_000 字（:652、:1162）、发布空转 75ms（task_publication.rs:218）、同卡合并上限 1 次（merge_similar_task :2208 起）。

---

本组覆盖 `src/hub/` 中围绕连接与生命周期的 13 个服务面模块：入会与席位身份（join/presence/devices/editors）、对话历史的落盘与回放（history/clear/room_result）、后台定时与 Loop 意图存储（cron/loop_intents）、数据目录清理（prune），以及执行侧的三块胶水（external_executor/execution_report/link_mcp）。它们都是 `Inner` 的 `impl` 扩展或纯函数模块，经 `super::*` 共享 Hub 状态，由 `dispatch.rs`（客户端消息）、`jobs.rs`（执行收口）、`mod.rs`（启动与定时器）驱动。共同原则与全仓一致：先落盘后回执、失败可见不静默、清理只收无引用数据且留证据。

### `src/hub/cron.rs`（963 行）

- 读取深度：全文读取（1–881 行，分两页 1–523、524–881）。
- 职责：Hub 内的定时任务调度器。每 30 秒扫一遍 `log/cron/*.json`，到点把定义渲染成提示词走现有执行队列（不建任务卡，运行与结果只记在 Cron 定义里）；同一应运行时刻先原子写 `last_due` 再触发，跨重启只触发一次；顺带驱动每日数据清理（`run_data_prune`）。
- 关键类型/函数/常量：
  - 常量：`TICK_MS: i64 = 30_000`（L27）；补跑判定阈值 `now - due > 2 * TICK_MS`（L116）；清理间隔 `24 * 3600 * 1000` ms（L156）。
  - 纯规则层：`machine_names()`（L29，取 `RUMI_MACHINE` 环境变量、`scutil --get ComputerName`、`hostname`、`hostname -s`）；`machine_ok()`（L52，空=本机，显式名忽略大小写与首尾空白精确比对）；`Decision{Idle,Fire,Skip}`（L69）；`busy()`（L83）；`decide()`（L90，不碰磁盘：解析表达式/时区、算 next、区分 Schedule/Catchup、按 `OnMiss::Skip`/`OnOverlap::Skip`/watch 决定跳过）；`run_status()`（L141，任务终态→运行状态：Done→Ok、Failed→Failed、Cancelled/Paused/已删→Stopped、NotExecuted→Skipped）。
  - tick 主循环：`run_ticks()`（L57，`Weak<Mutex<Inner>>` 定时升级）；`Inner::cron_tick()`（L258，先 `run_data_prune`，逐定义 refresh→机器核对→迁移旧 AwaitConfirm→decide→先落 `last_due` 再 Fire/Skip，派不出去回滚 `last_due` 并记 `cron_deferred` 下轮强制补跑）；`cron_refresh()`（L210，重启后收口 Started 运行：有 job 查 `log/cron` 运行账，retired 记 `SELF_HEAL_RETIRED`，否则记 Failed「执行已中断…不会自动重跑」；job 仍在内存但 Inflight 超 `RUNNER_HEARTBEAT_LEASE_MS` 无心跳/进度/受理痕迹的按僵尸轮收口 Failed，reason 带结构化前缀 `CRON_ZOMBIE_REAPED`，并移除僵尸 job，后续轮次不再被 on_overlap: skip 永久挡掉；无 job 兼容旧任务卡查 ledger）；`cron_machine_mismatch()`（L364，机器不符到点落 Failed 运行并按 on_fail 通知/自动暂停，不静默跳过）。
  - 触发与收口：`cron_fire()`（L411，watch 输入核对 `progress::input_version`/`should_review`，无变化记 NoChange；任务线忙时 `defer_when_busy=false` 记 Skipped、true 返回 false 延后补跑；`prompts::cron::render_run` 渲染文本，`AskFlags::task` + `flags.cron=true` + `submission_id="cron:{id}:{run_id}"` 经 `assign` 入队，落盘失败回滚移除 job）；`settle_cron_job()`（L541，按终帧收口：STOPPED→Stopped、QUEUE_SKIPPED→Skipped、`CRON_WORKTREE_PREP_FAILED` 前缀且上一轮 job 仍 Started→Skipped 不计 fail_streak（上一轮已结束仍 Failed）、guard→Failed、结构化 JSON 走 `progress::settle`、完成声明无回执→Failed、带观察门槛缺结构化结论→Failed、纯文本→Checked）；`cron_record()`（L188，追加运行账 + 失败或受阻的通知/自动暂停广播）。
  - 管理与工具入口：`cron_control()`（L661，Pause/Resume/Delete/Run/Dry，运行中不许删）；`may_manage_cron()`（L737，创建人本人、工作区主人、代主人执行的 rumi）；`cron_create_check()`（L747，创建期静态干跑校验：`edit::validate_def`/`validate_steps`、`machine_ok`、`require_task_executor`、`assignee_rejection`、本进程拉起的外部执行器后端可解析且 process 按派发同款 argv 校验渲染正文；只读不派发，不过不落盘）；`cron_put()`（L786，校验表达式/时区/watch，新建先过 `cron_create_check` 再落盘，更新保留原创建人与 runs/last_due/fail_streak、沿用原校验）；`cron_tool_local()`（L854，`rumi_cron` 工具 Put/Patch/Control 共用同一鉴权与落盘）；`cron_actor()`（L886，显式 from 优先否则工作区主人，缺则拒）。
  - 投影：`send_crons()`/`publish_crons()`（L609/L616，推给 `cron_subscribers`）；`item()`（L836，定义→`CronItem` 协议行）；`verb()`（L818）。
- 上下游：依赖 `crate::integrations::cron`（expr/progress/edit、CronDef/CronRun/OnMiss/OnOverlap/RunStatus/Trigger）、`crate::ledger::task`（TaskStatus、`CRON_SUBMISSION="cron:"`）、`crate::prompts::cron`、`rumi_core::protocol::CronAction`、`super::prune`、`super::execution_report`。调用方：`mod.rs:291` spawn `run_ticks`；`dispatch/workspace.rs:370/380`（CronControl/CronSave）；`jobs.rs:4010/4378` 收口；`mod.rs:410` 工具入口。

### `src/hub/devices.rs`（375 行）

- 读取深度：全文读取（1–375 行）。
- 职责：设备目录、端到端连通性探测（Ping/Pong）与精确 agent 路由。把在线席位展开成 `owner/device/agent` 三段 target，供设备列表、点名派发与 `*/device/agent` 通配解析使用。
- 关键类型/函数/常量：
  - `PROBE_WAIT: Duration = 3s`（L8）；`Probe`（L10，requester/request/host/generation/target/started）。
  - 目录与路由：`devices_list_payload()`（L20，按 target 合并同设备多席位的 agents）；`Endpoint`（L118）；`device_endpoints()`（L125，agent 席位→本人 agent，editor 席位→RUMI agent，host 经 `execution_host` 归一）；`matching_device_endpoint()`（L159，精确匹配或 `*` owner 通配，多连接歧义即报错）；`validate_device_target()`（L183，缺席可重连、只有歧义阻塞派单）；`qualified_host()`（L187，找不到端点时回落 `local_turn_alias`→`HUB_CHAT_HOST`）；`qualified_voice()`（L213，仅执行嗓音去限定，job 上保留限定 runner）；`device_backends()`（L223）。
  - 请求与探测：`devices_tool_local()`（L71，工具通道 List/Ping/Assign，Ping 只查在线即 ack）；`devices_request()`（L242，客户端通道：id 长度 ≤128（L251），探测总量 ≥256（L268）或单人 ≥8（L274）拒绝；Assign 校验 target/text/from 后 `assign` 入队，`flags.managed=true`）；`device_pong()`（L326，核对 host 与席位 generation 才认回执）；`expire_device_probes()`（L349，超时/换代/请求者离线统一回错误）。
- 上下游：依赖 `rumi_core::protocol::{device_agent_target, device_agent_parts, DeviceAction}`、`super::*`（seats/clients/assign）、`presence::local_turn_alias`。调用方：`dispatch.rs:917/921`（Devices/DevicePong 消息）、`dispatch.rs:2362/2397`（派单校验）、`mod.rs:364`（工具）、`mod.rs:474`（定时过期探测）、`jobs.rs:3815`（qualified_voice）、`presence.rs:277`（qualified_host）。

### `src/hub/clear.rs`（218 行）

- 读取深度：全文读取（1–218 行）。
- 职责：`/clear` 的清理责任：清空房间或指定私聊的内存历史与上下文、归档对应 rig checkpoint、丢弃非托管在跑 job；不改 `log/chat` 归档。另承担断线时按 host/runner 取消在途 job 的两个入口。
- 关键类型/函数/常量：
  - `checkpoint_archive_dir()`（L6，`memory/checkpoints-archive`）；`archive_session_checkpoint()`（L10，把活跃 checkpoint rename 进归档目录，文件名 `{ts}-{key}.json`，冲突后缀最多试 `0..1024`（L23））。
  - `clear_dm_history()`（L41，删 dms/contexts、`drop_cleared_jobs`、归档 checkpoint、置空相关 chat_receipts）；`Inner::clear()`（L60，带 to 清指定私聊；不带 to 清房间 + 发起人与 RUMI 的私聊 + pending mentions/executor actions + Room 回执，`legacy_review_receipts` 只保留 managed_task 卡，广播 `Cleared`）。
  - `clear_context()`（L138）；`drop_cleared_jobs()`（L142，Room 清空时把非 managed 的 pending 卡 `persist_meta` 标 "cleared"；移除匹配的非托管 job 记 "cleared" 并 `promote` 补位）。
  - `cancel_host()`（L185，只取消该 socket 上的 Inflight，按 seq 排序 `end_disconnected`）；`cancel_runner()`（L203，按 runner 名取消；排队工作保持持久）。
- 上下游：依赖 `crate::agent::rig_memory`（checkpoint_path/dir、history_key、sanitize_key）、`crate::ledger`（query/pending_tasks/persist_meta）、`super::*`。调用方：`dispatch.rs:1338`（ClientMsg::Clear）；`join.rs:183/397/399/417`（takeover 与 drop_peer 调 cancel_host/cancel_runner）。

### `src/hub/editors.rs`（62 行）

- 读取深度：全文读取（1–62 行）。
- 职责：编辑授权名单：谁能触发 @rumi 的写操作（`flags.edit`），以及 `/grant` 的授权/收回与 `editors.json` 持久化。
- 关键类型/函数/常量：`edit_granted()`（L6，runner 必须是 rumi 且 requester 在 editors 集合）；`grant()`（L10，只有 `self.editor`（工作区主人）能授权，`valid_name` 校验，增删后 `note` 广播并落盘）；`load_editors()`（L41，读 `editors.json`，非法名过滤）；`save_editors()`（L52，排序后写 `editors.json`，失败静默忽略）。
- 上下游：依赖 `rumi_core::protocol::is_rumi`、`super::*`。调用方：`mod.rs:223` 启动加载；`dispatch.rs:1336`（ClientMsg::Grant）；`flags.edit` 判定遍布 `dispatch.rs:1758/2019/2055`、`scheduler.rs:663`、`jobs.rs:861/2042/2481/2913/3159`、`cron.rs:524`；`join.rs` claim_editor/rename/merge 维护集合并落盘。

### `src/hub/execution_report.rs`（41 行）

- 读取深度：全文读取（1–41 行）。
- 职责：任务与 Cron 共用的执行结果解析纯函数：识别守卫回执与「未执行」结构化回执；状态与验收判定留给各自收口方。
- 关键类型/函数/常量：`guard_reason()`（L5，JSON `kind=="guard"` 提取 reason，空则用固定文案「已忽略守卫结果（kind=guard）」）；`not_executed_report()`（L19，`kind=="not_executed"` 时要求对象恰好 3 个字段（L33）、`reason.len() <= 2048`（L34）、`evidence.len() <= 8192`（L35），合格返回「未执行：…\n核对证据：…」，否则返回固定错误「未执行回执须包含非空的 reason 和 evidence，且不得附带其他字段」）。
- 上下游：依赖 `crate::parse_model_report`、serde_json。调用方：`cron.rs:572`（settle_cron_job）、`jobs.rs:1389/4279/4466`（guard）、`jobs.rs:4293`（not_executed）。

### `src/hub/external_executor.rs`（150 行）

- 读取深度：全文读取（1–150 行）。
- 职责：外部执行器的进程内拉起与线协议桥接：把 `ServerMsg::Job` 转成子进程输入，读帧式回执转成 `LocalJobEvent`，是 rumi-executor-python 适配器契约的 Hub 侧实现。
- 关键类型/函数/常量：
  - `Backend`（L12）：`Process(PathBuf, Process)` 本地命令适配器 / `Python(PythonAdapter)`。
  - `Reply`（L19，`#[serde(tag="kind", content="text")]`：Note/Done/Error 三种帧）。
  - `run()`（L25）：只接普通文本任务（chat/foreground/review/带图一律拒「未执行」）；Process 直接 `process.run`；Python 过滤 transcript 只留 `STATE_FROM`/`CONTINUE_FROM` 行，JSON 输入 `{job_id,text,transcript,duty}` 写 stdin，`python3 -IB -c include_str!("external_executor.py")` 加 runtime/script 参数、`env_files` 注入环境、stderr 丢弃、`kill_on_drop` + Unix `process_group(0)`；`rumi_core::wire::read_msg` 循环读 Note→Prog 事件、Done/Error 收口；无有效回执/异常退出报「请核对远端状态，勿盲目重发」；取消 watch 优先（biased select），超时 `Duration::from_secs(3600)`（L133）。
  - `ProcessGroup`（L144，Drop 时 `crate::agent::llm::kill_pid` 杀整组）。
- 上下游：依赖 `crate::executor::{Process, PythonAdapter}`、`rumi_core::wire`/`protocol::{Phase, ServerMsg}`、`crate::ledger::context::STATE_FROM`、`crate::task_ops::CONTINUE_FROM`、同目录 `external_executor.py`（include_str 内嵌）。调用方：`jobs.rs:3767`（本地执行槽 tokio::spawn）。

### `src/hub/history.rs`（642 行）

- 读取深度：全文读取（1–642 行，分两页 1–595、596–642；含 L397–642 测试模块）。
- 职责：对话历史的内存队列、`hist.json` 落盘与启动回放，以及 Hub 的通用发消息底座（send_to/send_person/fanout）。聊天先落盘成功才发收件回执；损坏的 hist.json 按事故备份后从空历史启动。
- 关键类型/函数/常量（按功能块）：
  - 常量/类型：`TRANSCRIPT_LINES: usize = 8`（L6）；`LegacyReviewReceipts = HashMap<String, Value>`（L5）；内存上限用 `mod.rs:35` 的 `HISTORY: usize = 80`；chat_receipts 保留窗 `elapsed < 120s`（L59）。
  - 收件与落盘：`accept_chat()`（L51，先 `persist_chat_item` 成功再插 `chat-v1-` 回执）；`persist_chat_item()`（L66，容量满先弹出队首，`try_save` 失败则回滚内存插入，成功后 `archive::keep` 追加 `log/chat`）；`reject_chat()`（L39，chat-v1 id 回 ChatRejected 否则 Err）。
  - 发送底座：`send_task_notice()`（L9，任务状态 Sys 消息只发发起人在线 Desktop 席位，Paused 细分为待验收/遇到阻塞/已暂停）；`source_tag()`（L94，按注册执行器判 TAG_EXECUTOR，不按 agent 席位）；`send_person()`（L102）；`push_room()`/`push_dm()`（L113/L120，先 archive 后内存 trim+save）；`fanout()`/`send_to()`（L129/L146，投递失败按消息类型决定是否 drop_peer——Presence/DevicePing 失败不踢人，L389）。
  - 落盘与回放：`try_save()`（L163，序列化 `Disk{room,dms,contexts,reviews}` 写 `hist.json.tmp` 再 rename `hist.json`）；`transcript()`（L195，取最近 8 条已收口消息喂执行器）；`Disk`（L236，`legacy_review_receipts` serde rename 为 `reviews` 原样保留不重放）；`DmLog`（L250）；`load_for_startup()`（L269，先 `HistoryReplay::capture` 再收集 room+dms 全量进度——包括被欢迎历史裁掉的行）；`read_disk()`（L283，损坏时 `backups::Batch(Kind::CorruptHistory)` 备份到 `log/backups/history-corrupt` 后移走原件，备份失败则报错保留原文件）；`normalize_disk()`（L338，只留 settled、person_hint 归一、合并同 pair、trim）；`repair_assignment_tags()`（L363，TAG_ASSIGN 必须指向真卡：旧 job 号经归属索引换成卡号，无卡则去标记）。
  - 测试（L397–642）：clear 只清发起人私聊不回灌房间归档、任务通知只达发起人 Desktop、assign 标记修复、损坏历史逐事故备份不覆盖、备份失败原件保留。
- 上下游：依赖 `crate::agent::archive`（keep/read_room_chat_tail）、`crate::ledger::HistoryReplay`、`crate::backups`、`crate::notify::TaskNotice`、`super::util::person_hint`。调用方：`mod.rs:216` 启动 `load_for_startup`；send_to/fanout/push_room 等被整个 hub 模块广泛使用；`jobs.rs`/`dispatch.rs` 的聊天收口经 accept_chat/persist_chat_item。

### `src/hub/join.rs`（735 行）

- 读取深度：全文读取（1–735 行，分两页 1–500、501–735）。
- 职责：入会、席位身份与改名/合并。名字键是派发地址：同人第二设备/会话挂 `/name/device[/session]` 分支键，同键重连走 takeover 换 socket；silent 派发连接不占身份。断线清理保证不留幽灵 inflight。
- 关键类型/函数/常量（按功能块）：
  - 入会分流：`join()`（L6，token 校验→silent 分支→名字校验（1–24、无空格/`/`、不许叫 rumi）→同 (person,device,session) 席位存在则 takeover→名字键被占则 join_extra→否则 join_primary）；`seat_key()`（L62）；`current_seat_key()`（L69，按 generation 找现键）；`next_gen()`（L81，wrapping_add 后 max(1)）。
  - 三种落座：`join_primary()`（L86，名字即键）；`join_extra()`（L124，键 `/{name}/{device}` 或 `/{name}/{device}/{session}`，名字键留给首席位）；`takeover()`（L166，同键换 socket：先 `requeue_runner_host`（runner 对）或 `cancel_host` 取消旧 inflight，再 greet，不发「进入」）。
  - 身份与欢迎：`claim_editor()`（L217，多设备共享执行池：各人 edit 端都能领本设备任务；`self.editor` 只在无人持有时更新）；`greet()`（L231，agent 席位触发 `reconcile_running_task_liveness`，deliver_ok + presence fanout + publish_tasks + schedule）；`deliver_ok()`（L263，`ServerMsg::Ok` 带 chat_epoch、按 ts 排序的本人 DM、房间历史 + 在跑 job 的 Prog 快照、devices/backends，`packed_tasks:true`）；`join_silent()`（L326，键 `~{nid}`，无 chat_epoch、无 presence、`packed_tasks:false`）。
  - 离场：`leave()`（L348）；`drop_peer()`（L355，中止 mull、runner 对先 requeue；清理订阅集合；本人其余席位仍是 agent 则只 `cancel_host` 否则 `cancel_runner`；editor 身份无人接续则置空；presence fanout）。
  - 改名与合并：`rename()`（L434，占用校验；双方都有设备标签时走合并）；`can_merge_people()`（L535，双方席位都带非空 device 才可合并）；`merge_people()`（L553，逐席位搬 socket 换新键（冲突用 `merged-{gen}`），迁移订阅/draining、job 的 runner/host/asker/to/watch 与设备 target 重写、rekey_dms、save_queue，广播「已合并」）；`rekey_seat()`（L670）；`rekey_dms()`（L682，contexts 与 dms 的 pair 键重排合并）；`rename_device_target()`（L726，三段 target 的 owner/agent 换名）。
- 上下游：依赖 `crate::client::device::{normalize_device, normalize_session}`、`crate::client::runner::SESSION`（经 presence）、`rumi_core::protocol::device_agent_parts/target`、`editors::save_editors`、`clear::{cancel_host, cancel_runner}`、`runner_seats::requeue_runner_host`。调用方：`mod.rs:449`（连接首消息 join）、`mod.rs:504`（断线 leave）、`dispatch.rs:1335`（Rename）；person_of/keys_of 等被 presence/dispatch 广泛使用。

### `src/hub/link_mcp.rs`（245 行）

- 读取深度：全文读取（1–245 行，含 L206–245 测试）。
- 职责：链接→MCP 路由：按数据目录里的 `link-mcp-routes.json` 规则从消息文本的 URL 提取节点 ID 与能力要求，找出支持该能力的已链接设备，或给执行器生成提示句。内核不固化任何具体产品域名，全部来自配置。
- 关键类型/函数/常量：
  - `ROUTES_FILE: &str = "link-mcp-routes.json"`（L6）；`LinkMcpBinding{domain,node_id,capabilities}`（L9）；`RouteTable`/`RouteRule{domains,capabilities,path_marker,query_parameter}`（L17/L23，deny_unknown_fields）。
  - `detect()`（L30，`crate::links::urls` 提取 URL，host 去尾点精确匹配域名规则，`extract_id` 取 ID，能力缺省按 host 首段推断 `{label}*`（首段去 `*` 后须 ≥2 字符，L174））；`devices_for_binding()`（L67，扫 linked devices 的 mcp_servers 找支持者）；`device_supports_binding()`（L84）；`executor_hint_sentence()`（L90，设备支持才生成 `prompts::runtime::link_mcp_hint`）。
  - 内部：`load_routes()`（L105，域名/能力归一排序去重，规则缺域名或缺 ID 规则报错）；`extract_id()`（L149，path_marker 后一段或 query 参数，ID 只许 ASCII 字母数字与 `-_.:`）；`normalize_capability()`（L180，保留尾部 `*` 通配）；`supports()`（L192，前缀通配或全等）。
- 上下游：依赖 `crate::links`、`crate::client::device::{load_linked_devices, device_mcp_servers, normalize_mcp_server}`、`crate::prompts::runtime`、reqwest::Url。调用方：`dispatch.rs:2215–2216`（聊天链接路由）、`jobs.rs:3845`（执行器提示句）。

### `src/hub/loop_intents.rs`（144 行）

- 读取深度：全文读取（1–144 行，含 L117–144 测试）。
- 职责：Loop 意图的落盘与审批：读取待审批列表、批准进 active／拒绝进 rejected，只推给意图主人；不再在对话结束后自动分析或建卡。
- 关键类型/函数/常量：
  - 常量：`MAX_ACTIVE: usize = 40`（L8）。
  - 存储：`Intents{pending,active,rejected}`（L11）；路径 `ruminations/loop-intents/{sha256(owner)}.json`（L24–30，`mulling::storage_dir` 固定 `ruminations`）；`save()`（L40，tmp+rename）；`review()`（L50，批准进 active 记 approved_ms，拒绝进 rejected 归档）。
  - 订阅：`send_loop_intents()`（L73）、`review_loop_intent()`（L82）、`publish_loop_intents()`（L101，只推 owner 本人的 loop_subscribers 席位）。
- 上下游：依赖 `crate::mulling::storage_dir`、`rumi_core::protocol::LoopIntent`。调用方：`dispatch.rs:885/889`（LoopIntents/ReviewLoopIntent 消息）。

### `src/hub/presence.rs`（327 行）

- 读取深度：全文读取（1–327 行）。
- 职责：在场视图与执行位置解析：peers/agents/devices/backends 四类名单的口径，以及「指派给谁合法」「runner 实际在哪台 host 跑」的判定（含 `*/device/agent` 本地别名与 `HUB_CHAT_HOST` 进程内回落）。
- 关键类型/函数/常量（按功能块）：
  - 本地执行：`local_execution_device()`（L6，local_device 优先否则 machine 首名）；`local_turn_alias()`（L13，`*` owner + 本机设备 + 有本地 turn manifest 才成立）；`has_local_turn_manifest()`（L21）。
  - 指派校验：`assignee_rejection()`（L31，空/rumi 放行；带 `/` 走限定解析；已归档报「已归档」；未知名单列出可指派对象）；`assignee_missing()`（L57，归档执行器不能等它回来，必须改派）。
  - 名单口径：`peers()`（L65，去 silent、按 person 去重）；`person_of()`/`keys_of()`（L77/L84）；`live()`（L95）；`agent_socket()`（L104，本人空闲 agent 设备）；`device_list()`（L114，席位聚合 + runner 席位状态优先 + 本机 hub 设备兜底，roles 来自 linked devices）；`deployment_for_device()`（L163，取最新 observed_at 报告，sha 缺失的进程用其他报告按 pid+started_at+role 补）；`agents()`（L203，rumi 恒在列）；`reachable_agents()`/`dispatch_agents()`（L217/L227，静默派发看可达名单，全离线仍列 rumi）；`executor_names()`（L236，注册执行器 + session MCP 服务器名，去 rumi 再补 rumi）；`session_mcp_names()`（L248，Session lane 权限过滤 + 去归档）；`backend_rows()`（L257，名字键 READY + 设备 ONLINE）。
  - 执行位置：`runner_host()`（L275，限定 target 走 qualified_host；归档拒；在线席位经 `execution_host` 归一；rumi/注册执行器兜底 `HUB_CHAT_HOST`（`types.rs:66`，`"__hub_chat__"`））；`runner_host_unselected()`（L293，rumi 找主人的 editor 席位空闲 host，其他找 agent_socket 或名字键）；`presence()`（L319，组装 `ServerMsg::Presence`）。
- 上下游：依赖 `crate::executor`（is_registered_active/is_archived_name/list_active_names/has_local_turn_manifest）、`crate::client::device::load_linked_devices`、`crate::security::perm`、`crate::agent::rig_rmcp`、`devices.rs`（qualified_host/device_backends）。调用方：join.rs greet/deliver_ok/drop_peer 的 presence fanout；scheduler/dispatch/jobs 的 runner_host 与指派校验；cron.rs:497 任务线忙判定。

### `src/hub/prune.rs`（1352 行）

- 读取深度：全文读取（1–1352 行；含 L844–1352 测试）。
- 职责：数据目录的周期性清理（由 cron_tick 每日驱动）：死进程注册、过期 stderr/outbox、日志轮转、`log/chat` 截尾、`log/jobs` 与任务产物按留存卡集裁剪、工具事件按引用核对回收（留证据回执）、后台 lane checkpoint 按天回收、旧布局迁移、`log/` 总量上限回收。原则：只收无引用数据，回收必留可回读证据；需保留数据永不按总量回收。
- 关键类型/函数/常量（按功能块）：
  - 常量：`DAY_MS: u64 = 24*3600*1000`（L8）；`OUTBOX_TTL_MS = 7*DAY_MS`（L9）；`CHAT_MAX_BYTES: u64 = 10*1024*1024`（L10）；`LOG_ROTATE_BYTES: u64 = 1024*1024`（L11）；`SPAWN_STDERR_TTL_MS = DAY_MS`（L12）；`RUNTIME_BATCH_MIN: usize = 8`（L13）；`LOG_TOTAL_MAX_BYTES: u64 = 200*1024*1024`（L15，`log/` 总量缺省上限）；`LOG_INDEX_KEEP_BYTES: u64 = 1024*1024`（L17，index 截尾保留量）；`LANE_CHECKPOINT_TTL_MS = DAY_MS`（L20）；`LAST_RUN_FILE = "log/prune-ms"`（L85）；写回 BufWriter 容量 `64*1024`（L397）。
  - 汇总与入口：`Summary`（L23，13 项计数含 `log_cap_reclaimed`，`changed()`/`describe()`）；`last_run_ms()`/`mark_run()`（L88/L95，tmp+rename 跨进程保留）；`run()`（L103，总编排：留存集来自 `ledger::task::retention_ids`——按落盘卡快照而非投影状态；末尾跑总量上限回收）。
  - 进程与文件：`cleanup_runtime()`（L137，`runtime/<pid>.json` 与文件名 pid 交叉核对，≥8 个注册走一次全量 `process_starts` 否则逐个 `process_start` 探测，started_at 不符即死）；`cleanup_spawn_stderr()`（L205，`hub-spawn-*.stderr` 超 1 天）；`cleanup_outbox()`（L230，delivered/failed 超 7 天连 lock 一起收，空 lock 直接收）；`rotate_file()`（L284，error.log/reload.log 超 1MiB 轮转两代 `.1`/`.2`，data 根与 `log/service` 各一份）；`truncate_chat()`（L305，`log/chat` 超 10MiB 保尾部，UTF-8 续字节对齐 + 跳到下一整行）。
  - 任务侧裁剪：`include_queued_job_ids()`（L339，并入 `log/queue.json` 的 job）；`prune_jobs()`（L355，`log/jobs` 按留存卡 jobs + 排队 job 裁剪；非 UTF-8 不动；无 id 的行保留；保留集为空不动）；`cleanup_task_artifacts()`（L409，`log/task/*.log/.filing.jsonl/.lock` 与事件侧车（新 `event/sidecar/` + 旧平铺）只收不在留存卡集的）。
  - 事件迁移与回收：`migrate_event_layout()`（L463，启动时把旧平铺 `event/*.jsonl`→`tool/`、`*.json`→`sidecar/`，只搬不删）；`ReclaimEvidence`（L492，路径/字节数/sha256/首行 job_id/归属卡/删除标记）；`cleanup_tool_events()`（L535，引用四重核对：留存卡 job 集、排队 job、清理后 log/jobs 行、job→task 归属索引指向活跃卡；首行 job_id 与存储键不符只搬迁不回收；回收前后数量与逐文件证据追加 `log/event-reclaim.jsonl`，写不进则整条进错误日志）。
  - 总量上限：`log_total_cap()`（L680，生效值＝`runtime.log_total_max_bytes` > `llm.json` 同名字段 > 200MiB，0 视为无效回落缺省）；`enforce_log_total_cap()`（L701，每日清理与 Hub 启动各跑一次）→ `enforce_log_total_cap_with()`（L705，超限时按类最旧优先回收：`log/out`→`log/t-archive`→`log/archive`→`log/t`（只收文件名毫秒时间戳早于一天、不递归碰 `t/event/`）→`log/plan`，仍超再截尾 index；需保留数据不在名单；收尽仍超只记错误日志）；`dir_total_size()`（L757，递归累计普通文件字节，不跟随符号链接）；`collect_files()`（L772）/`collect_turn_files()`（L790）；`truncate_index_tail()`（L821，保尾部整行，UTF-8 续字节对齐 + 跳到下一整行）。
  - 收尾：`cleanup_lane_checkpoints()`（L645，`memory/checkpoints/bg-*.json` 超 1 天收；房间/私信/任务线 checkpoint 必留）；`cleanup_legacy_files()`（L673，删 `hub.restart.log`）。
  - 测试（L844–1352）：CRLF 归一、非 UTF-8 不动、prune-ms 跨重启、UTF-8 边界截尾、空留存集只认排队、软删除/自动收口卡保留而归档搬走才回收、runtime 只探注册文件、事件回收回执可回读且第二轮不追加空回执；总量上限四例（类内最旧优先且够了就停、需保留与近轮数据不动、runtime/llm.json 覆盖与 0 回落、index 截尾保整行）＋一例 `#[ignore]` 的 200MiB 缺省上限实测（构造 272MiB 回落到 ≤200MiB，显式 `--ignored` 跑）。
- 上下游：依赖 `crate::ledger::task`（retention_ids/owner/safe/migrate_legacy_*/tool_event_dir 等）、`crate::agent::archive`（CHAT_LOG_PATH/job_log_utf8/job_log_id）、`crate::config`（runtime 节读总量上限）、`crate::device_state`（process_start/process_starts）、`crate::notify::outbox`。调用方：`cron.rs:159–160`（run_data_prune 每日）；`mod.rs:234/238`（启动 migrate_event_layout 与 last_run_ms）、`mod.rs:290`（启动即总量回收，不等每日清理）。

### `src/hub/room_result.rs`（134 行）

- 读取深度：全文读取（1–134 行，含 L104–134 测试）。
- 职责：超长房间回复/查询回执的落盘与分页回读：超过内联上限的文本存 `log/room-results/<id>`，聊天里只留预览与 `rumi result <id>` 指引；CLI/工作区按 offset 分页读全文。
- 关键类型/函数/常量：
  - `INLINE_BYTES: usize = 24*1024`（L9）；`PREVIEW_CHARS: usize = 600`（L10）；`DIR = "log/room-results"`（L11）；分页用 `crate::result_page::PAGE_BYTES = 16*1024`（result_page.rs L3），读窗口 `PAGE_BYTES + 4`（L88）容忍跨页 UTF-8 截断。
  - `for_chat()`（L13）/`for_query()`（L17，label+"\n"+body 合并计长，超限才落盘）；`for_chat_parts()`（L22，预览取 600 字符加 `…`，提示「完整回复已保存（N 字节）。在终端运行 `rumi result {id}` 读取全文」）；`save_parts()`（L44，`nid()` 为文件名，create_new + Unix `0o600`（L52），写完 sync_all，失败删半成品）；`read()`（L70，ID 须为两段 ≤16 位 hex 以 `-` 连接（L73））；`read_file()`（L80，offset 越界报错，UTF-8 尾部截断容错，`text_page` 产 `ResultPage` 并把 next_offset 换算回绝对偏移）。
- 上下游：依赖 `crate::result_page::{invalid_offset, text_page, PAGE_BYTES}`、`rumi_core::protocol::{nid, ResultPage}`。调用方：`dispatch/mention.rs:575–597`（执行器动作回执与聊天答复）、`jobs.rs:4871`（房间终稿）、`dispatch/workspace.rs:288`（ResultRead 分页）。

## 本组要点 · 04c（供主文档）

- **入会与身份（join/presence/devices/editors）**：名字键是派发地址；同人多设备挂 `/name/device[/session]` 分支键，同 (person,device,session) 重连走 takeover（先取消/重排旧 socket 的 inflight 再 greet，不发「进入」）；silent 派发连接键 `~{nid}`，不进 presence。席位 generation 单调递增（wrapping 后 max 1），DevicePong 与探测过期都按 gen 防串线。工作区主人 `self.editor` 只在无人持有时认领；edit 授权集合落 `editors.json`，`flags.edit` 只对 runner=rumi 生效。改名双方都有设备标签时走 merge_people，重写 job 五元组与设备 target 并 save_queue。执行位置兜底链：限定 target→在线席位（execution_host 归一）→rumi/注册执行器→`HUB_CHAT_HOST="__hub_chat__"`（types.rs L66）进程内直投；`*/device/agent` 通配仅在本机设备且有本地 turn manifest 时成立。
- **历史与回放（history/clear/room_result）**：欢迎历史内存上限 `HISTORY=80`（mod.rs L35），落盘 `hist.json`（tmp+rename），归档追加 `log/chat`；先落盘成功才发 `chat-v1-` 收件回执（回执窗 120s），失败回滚内存。启动 `load_for_startup` 用 `HistoryReplay` 收集全量进度（含被裁掉的行）；损坏 hist.json 逐事故备份到 `log/backups/history-corrupt` 后从空历史启动，备份失败保留原件报错。`/clear` 只清内存与上下文并把 rig checkpoint 归档到 `memory/checkpoints-archive`，不动 `log/chat`。超长回复超 `INLINE_BYTES=24KiB` 落 `log/room-results/<nid>`（0o600），预览 600 字符，`rumi result` 按 16KiB 页回读。
- **cron 到点调度（cron/execution_report）**：`TICK_MS=30_000`，定义在 `log/cron/*.json`；先原子写 `last_due` 再触发（跨重启同一时刻只触发一次），派不出去回滚 last_due 记 deferred 下轮补跑；错过多周期只补最近一次，`now-due > 2*TICK_MS` 算 Catchup。机器缺省即本机（RUMI_MACHINE/scutil/hostname/短名精确比对），不符到点落 Failed 不静默。运行不建任务卡，`submission_id="cron:{id}:{run_id}"` 走普通队列；任务线忙时按 `defer_when_busy` 跳过或延后。收口区分 STOPPED/QUEUE_SKIPPED/guard/结构化 progress::settle/完成声明核对/纯文本 Checked；失败不重试，失败或受阻连续到 `on_fail.pause_after` 轮自动暂停（受阻仍算一次观察，输入基线照更）。权限：创建人、工作区主人、代主人的 rumi。
- **清理与裁剪（prune，经 cron_tick 每日一次，间隔 24h，时间戳落 `log/prune-ms`）**：留存权威是落盘卡快照（`retention_ids`，含软删除与自动收口），不是投影状态；`log/jobs` 行、任务产物、工具事件只在卡被归档搬走且无排队/日志/归属引用时回收。事件回收四重引用核对 + 首行 job_id 交叉验证，不符只搬迁不回收，证据（sha256、引用核对、前后数量）追加 `log/event-reclaim.jsonl`。阈值：outbox 7 天、`log/chat` 10MiB 截尾（UTF-8/整行对齐）、error/reload.log 1MiB 轮转两代、spawn stderr 与 `bg-*` lane checkpoint 1 天；房间/私信/任务线 checkpoint 永不按 TTL 收。`log/` 总量上限（`runtime.log_total_max_bytes`，缺省 200MiB）每日清理与 Hub 启动各核一次：超限按类最旧优先回收可删数据（out→t-archive→archive→一天前的 t 整轮→plan，仍超截尾 index 保 1MiB），需保留数据永不按总量回收。
- **外部执行器接入（external_executor）**：Python 适配器经 `python3 -IB -c`（内嵌 external_executor.py）拉起，stdin 传 `{job_id,text,transcript,duty}`（transcript 只留状态/续跑行），stdout 帧协议 note/done/error；1 小时超时、进程组 kill_on_drop，取消/超时/异常退出统一提示「请核对远端状态，勿盲目重发」——不自动重放未知副作用。链接路由（link_mcp）不固化产品逻辑：全凭 `link-mcp-routes.json`；Loop 意图只保留待审批列表的读取与审批，存 `ruminations/loop-intents/{sha256(owner)}.json`，不再自动分析对话或建卡。
