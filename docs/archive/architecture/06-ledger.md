# 06 · 任务账本（ledger 与 ledger/task）

本册覆盖 `src/ledger/` 基础设施（缓存/控制/归档/计划/运行记录）与 `src/ledger/task/` 任务卡账本（状态机/生命周期/收尾/投影/规则/侧车策略/异步复查/测试）。
本组覆盖 `src/ledger/` 下任务卡子系统（`task/`）之外的基础设施：模块入口、执行批次归档（`log/jobs`）的写入/折叠/查询、Hub 与 TUI 的读缓存、TODO 快照（`log/plan`）、任务上下文渲染与字节度量、控制动作（暂停/停止/启动/续跑/删除）的纯判定与落盘、长卡收尾三段式折写、步骤摘要归一化，以及 PARA 归档元数据；另有内置「每日归档清理」的数据流程（见 `src/ledger/mod.rs`）。它们共同支撑「只写一本账」：任务卡快照（`log/task/<id>.json`）是当前状态权威，`log/jobs` 是执行历史，`hist.json` 只是旧会话镜像；缓存只是加速读，不是第二套状态机。

### `src/ledger/mod.rs`
- 职责：账本模块入口与文档注释。声明子模块并 re-export 缓存、计划、执行批次查询的公共 API；模块头注释明确单账本边界——`hist.json` 只留最近会话，`log/jobs` 一行一条快照是执行历史，`log/task` 是任务快照不是第三套执行历史，实时调度在 `src/hub/jobs.rs`。
- 关键类型/函数/常量：
  - 子模块声明：`pub mod context / control / filing / step_summary / task / task_fold`；私有 `mod cache / plan / run`。
  - re-export：`pub(crate) use cache::{enable as enable_cache, enable_with_history, HistoryReplay, TuiJobsCache}`；`plan::{load_plan, save_plan}`；`run::{find, format_ts, is_unfinished_task_phase, job_results, job_root_sender, local_day, pending_tasks, phase_name, root, task_list, Found}`；`pub use run::{persist_meta, persist_progress, query, JobQuery, JobRecord}`。
- 上下游：聚合本目录全部子模块；被 `crate::ledger::*` 的所有调用方使用（hub、cli、client/tui、agent/tools 等）。

### `src/ledger/cache.rs`
- 职责：Hub 与 TUI 的派发热读缓存；其他 CLI 读者直接读盘。维护两套按数据目录隔离的缓存注册表：Hub 侧 `stores`（含任务快照、owner、plan、事件与折叠行，写路径同步入账）与 TUI 侧 `tui_stores`（只缓存 jobs/hist 折叠行，必须观察 hub/runner 的外部写入）。核心是 `log/jobs` 的增量解析：用 (len, mtime) stamp + 尾部指纹判断可否续读，否则全量重建。
- 关键类型/函数/常量：
  - 常量与类型：`JOB_TAIL_BYTES: usize = 256`（增量校验的尾巴长度）；`Stamp = (u64, Option<SystemTime>)`；`State`（records/bytes/owners/plans/events/rows/files/jobs）；`JobCursor`（offset/carry 未闭合行/tail 前缀指纹）；`TuiJobsCache`（open/load/Drop 注册与注销）；`HistoryReplay`（capture hist.json stamp + collect 内存 Hist，版本一致才复用）。
  - 启用与刷新：`enable`/`enable_with_history`（装载归档 + `task::all_disk` 快照 + `log/task/job` owner + `log/plan`；在 tokio runtime 中每 1 秒 spawn_blocking `refresh`，目录消失即注销）；`task_files`（扫 `log/task`、`log/task/job`、`log/plan`）；`refresh`（按 stamp 差分更新 records/plans/owners，jobs/hist 变化分别走 `refresh_jobs`/`refresh_history`）。
  - 写路径同步入账：`saved`、`fresh_record`（stamp 一致才信缓存）、`linked`、`planned`、`persisted`（先写盘再入 events/fold，写后推进 cursor；注释强调追加不改目录 mtime，不能拿目录 stamp 当门禁）。
  - 读路径：`with`、`read_rows`（Hub 缓存优先，退到 TUI 缓存并按 stamp 刷新）、`State::row_or_snapshot`（rows 缺行时用未删除快照补根）、`job_result`、`context_bytes`（度量缓存，record 替换即失效）。
  - 增量引擎：`refresh_jobs`、`refresh_history`（rank==0 的 hist 事件整组重建）、`rebuild_jobs_full`、`stream_jobs`（BufReader.take(limit) 流式读，保留未闭合 carry 与 tail）、`parse_chunk`/`parse_carry_line`/`parse_line`（无效 UTF-8 lossy、去 \r）、`can_incremental`（len 增大且 tail 指纹一致才增量）、`read_range`/`read_tail`。
- 上下游：依赖 `super::run`（Ev/fold/push_ev/line_ev/hist_events/snapshot_root）、`super::task`、`super::plan::load_plan_disk`、`super::context::measured_bytes`、`crate::agent::archive`（job_log_utf8/parse_job_line）、tokio、rumi_core::protocol。调用方：`enable_cache`/`enable_with_history`/`HistoryReplay` 由 `src/hub/mod.rs`等启用；`TuiJobsCache` 由 `src/client/tui/mod.rs`；`saved/fresh_record/linked` 由 `src/ledger/task/store.rs`；`persisted` 由 `run::persist_meta`；`planned` 由 `plan::save_plan`。

### `src/ledger/context.rs`
- 职责：把任务卡渲染成注入执行器/Agent 的上下文 JSON（`task_state`），并静态度量该上下文的文本字节数（`measured_bytes`，供 TUI 显示 KB/MB 徽标）；`assemble` 把交付与回执落盘指引（`task_acceptance_assemble`）与交接输入正文拼进执行 prompt。度量口径与注入字段严格一致，排除 id/cursor 等展示元数据，尺寸不会把自身算进去。
- 关键类型/函数/常量：
  - 常量：`BYTES_PER_KB: u64 = 1024`、`BYTES_PER_MB: u64 = 1024*1024`、`DECIMAL_PLACES: usize = 1`、`STATE_FROM: &str = "__rumi_execution_context__"`（注入消息的 from 标记）、`DEFAULT_EVENT_LIMIT: usize = 5`、`EVENT_LIMIT_ENV = "RUMI_TASK_CONTEXT_EVENT_LIMIT"`。
  - 事件窗口：`event_limit`（env 解析失败回默认并告警）、`event_limit_for`（`max(配置,5 + steps.len)`）、`recent_events`（倒取非空 summary 事件）、`events_hint`（提示用 `rumi_task show detail=events` 看其余）。
  - 字段构造：`context_goal`（goal→original_request→title 兜底，全文不退化为指针）、`progress_state`（done/total/next_n/next_title，区分「没开工/已收工」）、`context_requirement_updates`（去重：已并入 goal 标「（已并入 goal）」，重复标「（与原任务重复，已省略）」）、`context_fields`（goal/original_request/requirement_updates/pending/deferred/scope/no_go/resources/depends_on/decisions/steps/events/events_hint/progress/dispatch/delivery_state/result/refs 全部注入字段；decisions 为建卡时钉定的口径快照）。
  - 出口：`badge`/`label`、`measured_bytes`（只累计 JSON 字符串字节）、`task_state`（context_fields + id + cursor 兼容字段）、`assemble(base, state, cwd)`（有派单（`delivery_state.dispatch_id` 为字符串）时调 `crate::prompts::task::task_acceptance_assemble` 拼交付与回执指引；`cwd` 经 `repo_policy::agents_md` 取仓库根 `AGENTS.md` 正文一并注入，非代码仓库目录不给）、`with_input_body`（附 dispatch.input.reference 实际正文）。
- 上下游：依赖 `super::task::TaskRecord`、`rumi_core::protocol::{StepStatus, TaskStep}`、serde_json、`crate::prompts::task`。调用方：`cache::context_bytes`、`src/ledger/task/{rules,projection}.rs`、`src/client/execution.rs`（用 STATE_FROM 注入/识别上下文消息）、`src/hub/{jobs,external_executor}.rs`。

### `src/ledger/control.rs`

> 现状口径：三态（todo/doing/done）＋TODO 直接收尾，stop＝结案入口见 `record`。历史遗留、现行代码不读写：旧确认/作答链路（`pending_confirmation`/`check_answer`/`open_confirmation`/`validate_answer_payload`/`reconcile_blocked_pending`/`answer`/`settle_answered_confirmation`/`confirm_owner_closure`）与 `append_return_reference` 已整体移除。

- 职责：任务控制的纯判定 + 记录落盘：pause/stop/start/resume/delete 的状态机检查（`check`）、动作落盘（`record`）、步骤标记与续跑 prompt 组装。hub 只负责派发和取消，判定集中在此便于单测。
- 关键类型/函数/常量：
  - 控制判定：`check`（TaskAction × 三态 × alive 纯判定矩阵：Stop 仅 Done 拒绝、Pause 须 alive 且非 Done、Start/Resume/Delete 须非 alive）。
  - 落盘：`record`（Pause→Todo+pause_req；Stop→Todo+清 pending，**若卡带 `owner_decision` 则 stop＝结案：置 Done＋「提出人拍板结案（close）」并清标记**，note 结案理由经 `task_fold::with_note` 写进 result；Start/Resume→Todo+清零 finalize_failures+**清 `owner_decision`（继续）**；Delete→deleted+清 pending；写 `control:*` 日志，cursor>0 才记）。worktree 自动化已移除：stop 结案不再回收任务 worktree 或分支（旧 `repo_policy::reclaim_done_worktree` 已删）。
  - 展示与续跑：`resume_prompt`（转 `prompts::task::resume_prompt`）、`mark`（✓●○✗–≠，含 NoChange）、`verb`（停止/暂停/启动/继续/删除）；`same_requester_identity` 经 从 rumi_core 重导出。
- 上下游：依赖 `super::task`（load/save/append_log）、`super::task_fold`、`rumi_core::protocol::{TaskAction, now_ms, same_requester_identity}`、`crate::prompts::task`。调用方：`src/hub/{dispatch,scheduler,jobs}.rs`、`src/hub/dispatch/workspace.rs`、`src/task_ops.rs`、`src/agent/tools/task.rs`、`src/client/tui/{task_view,tasks}.rs`、`src/ledger/task/*`。

### `src/ledger/decision.rs`

- 职责：项目决策与口径账（`log/decision/decisions.json`，原子写）。记录已由用户确认、会被后续任务继承的目标、规则、指标定义；不改任务状态，也不替代笔记正文。模型只能 `decision_propose` 草案，生效/替代/撤销由用户经 TUI `/口径` 的 `ClientMsg::Note` 路由触达 Hub 后执行。
- 关键类型/函数/常量：`DecisionKind`（rule/goal/metric）、`DecisionStatus`（draft/active/superseded/retracted）、`DecisionPin`（钉在任务卡/cron 上的 id/revision/scope/kind/title/statement 快照）；`execute_in` 分派 `decision_list/show/propose/confirm/retract`；`active_for_scope` 取作用域生效卡（`global` 始终叠加）；`pin_task` 把当前生效卡钉到 `TaskRecord.decisions`，复用旧卡未显式改作用域时保留原绑定；`confirm` 在同一份账内原子把旧卡置 `superseded` 并让新卡生效。确认/撤销回执列出仍钉旧版的任务与 cron，不静默改写它们；Hub 的 `note_tool_local` 在确认替代或撤销后把仍启用且钉旧版的 cron 自动暂停并写明原因（`pause_cron_for_decision`），旧版任务卡保留旧快照供人工核对/续办。
- 上下游：依赖 `ledger::task`（读写卡快照、影响面）与标准库；被 `agent::tools::note`（`rumi_note` 的 decision_* action 路由）、Hub 任务创建与 cron 保存（钉版本）、`prompts::task_history` / `prompts::cron`（开场注入）、TUI `/口径`（经 Hub Note RPC）使用。测试覆盖草案不生效、确认替代原子性、全局/作用域匹配、旧卡保留旧快照与新卡钉新版、撤销与 Note 路由。

### `src/ledger/filing.rs`
- 职责：任务结案时的 PARA 归档元数据（Inbox/Project/Area/Resource/Archive），与任务来源和执行日志解耦、绝不删执行日志。规则优先级：祖先卡已有非 Inbox filing → 祖先/本卡 project 字段 → repository 名 → 命中 rumi 核心路径的 commit_files → Inbox 兜底；Inbox 在任何网络动作前先持久化。
- 关键类型/函数/常量：
  - 类型：`Para`、`Source`（Rule/Model/Manual）、`Filing`（para/bucket/confidence: u8 0..=100/source/closed_at，`deny_unknown_fields`）。
  - 构造：`inbox`（confidence=0）、`project`（confidence=100）。
  - 规则：`rule`（沿 parent_task 上溯，visited 上限 64 防环）、`metadata_rule`（repository 去尾 `/`、`.git` 后取末段；commit_files 命中 `src/hub/`、`crates/rumi-core/`、`src/executor.rs`、`src/executor/`、`src/prompts/duties/` 归 project "rumi"）。
  - 落盘：`prepare`（持每卡快照锁调用；未结案清掉非 Manual filing；已结案补 closed_at 或按规则解析）、`append`（追加一行 JSON 到 `log/task/<id>.filing.jsonl`）。
- 上下游：依赖 `super::task`（TaskRecord、load_disk）、`rumi_core::protocol::now_ms`、serde。调用方：`src/ledger/task/store.rs` 与 `src/ledger/task/record.rs`（快照保存链路）。

### `src/ledger/plan.rs`
- 职责：job 级 TODO 快照的持久化，与查询/历史聚合分离。写 `log/plan/<job_id>.json`（tmp+rename 原子替换）并同步缓存；读优先缓存，缓存未启用时读盘，损坏时记错误日志返回空表。
- 关键类型/函数/常量：
  - `save_plan(data, job_id, items: &[rumi_core::protocol::Todo])`：`log/plan/` 建目录 → serde_json → `<id>.tmp` → rename `<id>.json` → `cache::planned`。
  - `load_plan`：`cache::with` 命中即返回（含空表），否则 `load_plan_disk`。
  - `load_plan_disk`（pub(super)）：NotFound 返回空；解析失败 `crate::log_err` 后返回空。
- 上下游：依赖 `rumi_core::protocol::Todo`、`super::cache`、serde_json。经 mod.rs re-export 后由 `src/hub/dispatch.rs`、`src/hub/jobs.rs` 调用；`load_plan_disk` 被 `cache.rs` 启用/刷新时使用。

### `src/ledger/run.rs`
- 职责：执行批次（job）记录的写入、恢复与查询，是 `log/jobs` 的读侧引擎；`persist_progress` 为执行中进度写只带 ts/id/phase 的轻量行（任务原文仍由 queued/终态行保留，折叠语义不变）。把归档行（rank=1）与 `hist.json` 会话镜像（rank=0）统一为事件流 `Ev`，按 (ts, rank) 折叠成 `JobRecord`；`log/jobs` 的完整终态覆盖较早 hist 镜像，缺失/不完整/更新的旧历史仍参与恢复。另提供任务链根查找、任务列表投影、待处理任务恢复和 id 前缀查找。
- 关键类型/函数/常量（按功能块）：
  - 类型：`JobQuery`（id 精确匹配时忽略 limit）、`JobRecord`（submission_id/id/from/runner/phase/snippet/task/result/created_ms/updated_ms/parent/kind/scope）、`Found`（One/None/Many）、`Ev`（rank：同一时间 hist 先叠、索引后叠索引赢）。
  - 写入：`persist_meta`（经 `cache::persisted` 先写 `archive::append_job_submission` 再入缓存，失败 `log_err`）。
  - 查询：`query`（缓存 `row_or_snapshot` 优先）、`query_ids`（冷读只按 id 过滤归档并为缺行补快照根）、`job_results`、`find`（精确 id 否则唯一前缀）、`load_all`（缓存或归档折叠 + `append_snapshot_roots`）。
  - 链与投影：`root`/`job_root_sender`/`find_root`（parent 链须同 scope，防环）、`task_list`（按根聚合成协议 Task；标题 `clip_head(600)`、结果 `clip_ends(2000)`）、`pending_tasks`（room 域未完成叶子唤醒房间 agent；原任务正文 + 未完成步骤 `clip_head(1_200)`）、`snapshot_root`（快照补根：有 job 行时 updated_ms 用 created_ms，不算更新的执行事件）。
  - 折叠：`fold`（非空字段后写覆盖；blocked 时结果拼「卡点：…\n\n最近完整回答」）、`effective_events`（找到最后一条完整终态索引行（rank≠0、from/runner/task/result 齐全、scope 为 room/dm）后，忽略更早的 hist 事件）、`snippet_of`（80 字符截断）、`fold_archive_row`。
  - 事件来源：`archive_events`/`archive_events_for`、`push_ev`、`line_ev`、`HistDisk`、`hist_events`/`hist_events_for`、`history_events`、`push_hist`（跳过 Note/Pulse/Other；phase 取 card_status 优先；Accepted 不带 result 文本）。
  - 时间与相位：`phase_name`、`is_unfinished_task_phase`（另认 legacy continue/handoff；旧 `is_live_phase` 已移除）、`format_ts`/`format_at`、`local_day`、`Tm` + `extern "C" fn localtime_r`（直接 FFI 取本地时区）。
- 上下游：依赖 `crate::agent::archive`（JobLine/read_job_lines/append_job_submission）、`rumi_core::protocol::{Hist, Phase, Task, Scope}`、`super::{cache, task}`、serde。对外经 mod.rs 导出 `persist_meta/query/JobQuery/JobRecord` 等；调用方含 `src/hub/{jobs,scheduler,dispatch,history,clear}.rs`、`src/agent/{tools/task_read,task_thread}.rs`、`src/cli/mod.rs`、`src/client/tui/mod.rs`、`src/ledger/{cache,control}.rs`。

### `src/ledger/step_summary.rs`
- 职责：任务步骤摘要的共享幂等归一化，供落盘、CLI 与 TUI 共用。只归一化可识别的工具动作行（读取/修改/执行/测试/检索/调用），模型叙述性文字逐字节保留；同名动作合并计时、终态步骤丢弃「进行中」行；超限摘要保头留尾。
- 关键类型/函数/常量：
  - 常量：`STEP_SUMMARY_MAX_CHARS: usize = 2000`（单步摘要字符上限）。
  - 解析：`Action`（name/result/seconds）、`timer`（`bash/rg/grep/glob/view/read_file/apply_patch/edit_file + Ns` 计时行）、`transient`（等模型/授权/整理结果/rumi_plan 等瞬态行）、`action_name`（动词别名归一 + 对象提取；含中文标点或叙述特征则不归一）、`parse`（`[#N · ]动作 · 结果[ · Ns]`，结果只认 过/失败/未确认/进行中）。
  - 出口：`progress_text`、`normalize`、`normalize_steps`、`clip_summary`（仅服务已删进展抽屉的 `is_action`/`with_progress`/`outcome`/`elide` 已删除）。
- 上下游：依赖 `super::task::{StepStatus, TaskStep}`。调用方：`src/ledger/task/{rules,store,lifecycle}.rs`、`src/client/tui/net_apply.rs`。

### `src/ledger/task_fold.rs`
- 职责：长任务卡收尾折写：每轮结束把「已做」折进 `result`（三段式：本轮/已做/还差），`steps` 只留没做的（含未答决策的做完步骤保留）。幂等（归一化正文作键），只对长卡生效（有步骤，或正文/结论里已有「已做」段），纯内存动作不单独落盘；另提供 `with_note` 在失联/暂停覆盖 result 时保留清单。
- 关键类型/函数/常量：
  - 常量：`ROUND_HEADING = "本轮："`、`DONE_HEADING = "已做："`、`LEFT_HEADING = "还差："`；`DONE_MAX_BYTES: usize = 6 * 1024`、`LINE_MAX_CHARS: usize = 240`、`ROUND_MAX_CHARS: usize = 2_000`、`TRUNCATED_PREFIX = "……更早 "`/`TRUNCATED_SUFFIX = " 条已折叠"`。
  - 入口：`FoldReport`（added/steps_moved）、`applies`、`conclusion`（取「本轮」段否则整段）、`has_done_section`、`fold`（继承旧清单 → 并入本轮已做 → 补提交事实 `commit_fact` → Done/Skipped/NoChange 步骤移出待办清单、cursor 重算到首个未了结步骤（否则 0） → 「还差」= 剩余步骤 + 新旧未做项 − 已做 → `trim_done` + `compose`）、`with_note`。
  - 解析与工具：`Section`/`heading`（认 本轮/本轮结果、已做/已完成、还差/未做/待做/剩余）、`parse`（宽松解析，认不出的行归本轮，信息不丢）、`truncated_count`、`fact_key`（`normalize_check` + 小写）、`push_fact`/`push_left`、`clip_chars`、`step_fact`（标题+摘要首行）、`commit_fact`（sha 前 7 位 + 最多 3 个文件）、`trim_done`（按字节从最旧丢、dropped 累计）、`compose`（三段拼装 + 保留 `RUMI_COMMIT ` 行）。
- 上下游：依赖 `super::task::{normalize_check, StepStatus, TaskRecord, TaskStep}`、`rumi_core::protocol::TaskConfirmation`、`crate::one_line_ws`。调用方：`src/ledger/task/{rules,store,lifecycle,projection}.rs`、`src/ledger/control.rs`、`src/task_ops.rs`、`src/hub/{dispatch,scheduler,jobs}.rs`。

### `src/ledger/task/mod.rs`

- 职责：任务记录模块的兼容入口与文件布局说明。声明并 re-export 子模块（dependency/deferred/events/finalize/lifecycle/projection/record/rules/spill/store）与测试模块 `tests`；从 `rumi_core::protocol` 转口 `StepStatus`/`TaskStep`。
- 关键类型/函数/常量：无自有逻辑。文件头注释给出落盘契约：`log/task/<id>.json` 快照原子写（tmp+rename）、`log/task/<id>.log` JSONL 过程记录（只放事件和引用，正文在 `log/t`）、`log/task/job/<job_id>` job→task 归属索引、`log/plan/<job_id>.json` 兼容执行端计划上报（单向映射 steps/cursor，不回写）；没有记录的旧任务由 `jobs::task_list` 从 `log/jobs` 链现场推导。依赖方向注释：`ledger::task`（模型/持久化）← `task_ops`（读取投影/请求编码）。
- 上下游：依赖 `std::io/path/sync::atomic`、`serde`、`rumi_core::protocol`（`Todo`/`TodoStatus` 供本模块内部用）。被 `crate::ledger`（父模块）挂载，全 crate 经 `ledger::task::*` 使用。

### `src/ledger/task/dependency.rs`

- 职责：依赖等待判定——读前置卡快照状态，三态下前置未 done（todo/doing）一律等待（Pending），不再有「前置失败阻塞（Blocked）」细分。纯读，不改快照。
- 关键类型/函数/常量：
  - `DependencyWait`：仅 `Pending(String)`，`reason`取出说明文案。
  - `dependency_status`：经 `inspect` 在缓存锁内取 `(status, deleted)`。
  - `dependency_wait`→ `dependency_wait_with`：遍历 `depends_on`；前置已删除或 `Done` 跳过；否则记录首个 Pending（文案「等待依赖 {id}（{status}）」）。查不到的前置直接跳过。
  - `is_dependency_wait_note`：识别 result 是否为「等待依赖 {id}（{状态}）」格式的等待说明，供 inflight 时清除旧等待文案。
- 上下游：依赖 `super::{inspect, TaskStatus}`（store/record）。被 `projection.rs` 的 `queued_dependency_projection`（读侧叠加）与 `lifecycle.rs` 的 `on_job`（清等待说明）调用。

### `src/ledger/task/deferred.rs`

- 职责：任务卡上的通用异步复查信息——卡片仍是唯一责任主体，生命周期仍只有 todo/doing/done 三态；这里只记录「等外部结果时，下一次何时、用什么授权工具、按什么判据复查」。Hub 到点续跑同一张卡，完成后清掉，不引入额外状态机或通知系统。
- 关键类型/函数/常量：`DeferredFollowUp`（持久化复查信息：`next_check_at_ms`、`deadline_ms`、`interval_ms`、`max_checks`、`attempts`、`check_args`、`done_when`、`on_blocked` 等，含 `deadline_reached`/`max_checks_reached`）；`DeferredFollowUpInput`（登记/续约输入）；上限常量 `MAX_INTERVAL_SECS`、`MAX_DEADLINE_SECS`、`MAX_CHECKS`、`MAX_ARGS_BYTES`；`validate_deferred_input`（工具准备阶段的前置校验，正式落卡时再由 `set_deferred` 按当前时间重算）；`set_deferred(data, id, input)`（`Some` 登记/续约：置卡为 doing；`None` 清除：done/阻塞/转人工时调用）；`check_prompt`（调度到点续跑时给执行器的复查提示，只描述协议不绑定具体服务）。首次登记/续约必须有 `deadline_sec` 或 `max_checks` 至少一项，续约传 0 保留既有边界。
- 上下游：依赖 `rumi_core::protocol::now_ms`、`super::{load, save, TaskRecord, TaskStatus}`。被 `scheduler.rs::activate_deferred`（到点续跑）、`agent/tools/task.rs`（`defer`/`clear_deferred` 动作）、`ledger/control.rs`（Start/Resume/Stop 清除）与 `finalize.rs`（结案清除）调用。
- **派发失败凭据**：`last_dispatch_fail_ms`/`dispatch_fail_since_ms`/`dispatch_fail_streak`（Hub 记，默认空/0）与 `note_dispatch_failure`/`clear_dispatch_failure`——复查到期却派不出去（执行端不可达／入队失败）时累加并记起点，派发成功或续约即清；供停住报警判「复查到期没跑起来」。这两个动作不参与进展指纹，不会把「多久没进展」的时钟清零。

### `src/ledger/task/events.rs`
- 职责：工具证据（ToolEvent）的记录/读取/迁移，以及基于真实工具事件生成聊天任务回执（`chat_task_report`/`task_chat_conclusion(s)`）。是「话术不是协议」原则的证据侧实现；旧「完成声明门禁」（`walk_completion_clauses`/`unsupported_completion`）已随自由文本替换逻辑移除，现行只认结构化回执。
- 关键类型/函数/常量（按功能块）：
  - **事件模型与路径**：`ToolEvent`（`job_id/action/target/result/ts`，`deny_unknown_fields`）。任务事件 `log/task/event/tool/<job_id>.jsonl`（`tool_event_path`）；旧平铺 `log/task/event/<job_id>.jsonl`；轮次事件 `log/t/event/<job_id>.jsonl`（`turn_tool_event_path`，无归属卡的执行轮不进账本）。`migrate_legacy_tool_event`：旧平铺原子改名进 `tool/`，两者并存则旧内容并到新文件前面再移除。`next_event_ts`：`AtomicU64` CAS 保证时间戳严格单调。
  - **写入**：`build_tool_event`字段约束——action 非空 ≤48 字符、target ≤96 字符、无控制符、result 必须可归类；`record_tool_event`写事件后折进任务卡：`observe_artifact_write`、事件折成 `TaskStep`（成功→Done/失败→Failed/其余→Pending）、`append_step_note`、save + `append_log("tool_event")`；`record_turn_tool_event`只写轮次目录不折卡。
  - **动作/结果词表**：`tool_event_action_known`内核已知动作词表（「待办同步」「管理任务」「写入文件」「检索代码」等 28 个）；`tool_event_action_valid`词表外允许 ASCII 字母数字标点＋中文＋空格；`ToolEventResultKind`Success/Failed/Pending；`tool_event_result_kind`识别「过」「完成」「失败」「未确认」及带耗时后缀「完成（…ms）」（可带「已分页，」「已截断，」前缀）；`is_write_action`（写入文件/修改文件/管理笔记 write·edit）。
  - **读取与派生**：`tool_history`最近 `MAX_ACTIONS: usize = 12`条动作摘要；`read_tool_events`合并任务目录（含旧平铺兼容）与轮次目录、按 ts 排序；`tool_event_lines`交接卡自带落点用；`cron_created_tasks`/`cron_note_write_receipt`定时任务产物核对。旧 `check_not_executed`「未执行」结案门禁已随验收链路移除。
  - **聊天任务回执**：`chat_task_report`按本轮 create/show/wait 事件生成「任务回执：本轮建卡 …（账本状态）」，附执行器回执预览（`clip_head` 1000 字）；`session_handoff_reply`；`task_chat_conclusion`/`task_chat_conclusions`把带结论或交付正文的卡合流成一句汇报（只合流有结论或 `delivery_result` 的卡）。`attach_receipt_status` 现只透传原文，不再改写对话文本。
- 上下游：依赖 `rumi_core::protocol::now_ms`、`super::*`（store 的 save/load/owner/append_log、record、lifecycle 的 append_step_note/settle_running_events）、`crate::ledger::control`、`crate::{clip_head, log_err}`。被 `hub/jobs.rs`、`hub/dispatch`、`agent/tools/*`、`task_ops.rs`、本模块 rules/lifecycle/record 调用。

### `src/ledger/task/finalize.rs`

- 职责：卡的收尾落账纯逻辑：把结案判定落回卡上。**独立收尾裁判轮次已砍掉**——TODO 全部了结（或回执结构化声明无事可做）时，Hub 直接调用本模块结案，不再另起推理复判 done/gaps；异步执行与回执由 Hub 负责。
- 关键类型/函数/常量：`settle_done(rec, note)`唯一 done 写入点：未了结 TODO 落 skipped（保证 done 卡满足「TODO 全了结」不变量）、清 `owner_decision` 与 `deferred`、写 result；结案不改写交付结果判定（`delivery_verdict` 仍未知时按内容现算，被拍板结案但缺证据的卡仍是「没办成待决定」）；`close_by_owner(rec)`：提出人拍板结案，经 `settle_done` 落账、不另写 done；`append_result`追加 result 行。
- 上下游：依赖 `super::record::{TaskRecord,TaskStatus}`、`super::verdict::refresh_delivery_verdict`、`rumi_core::protocol::StepStatus`。被 `hub/jobs.rs::maybe_finalize`（直接结案）与 `ledger/control.rs`（stop 结案）调用。
- 测试：`done_closes_and_writes_result`、`done_verdict_closes_unfinished_steps`、`done_verdict_clears_owner_decision`。
- 历史遗留、现行代码不读写：旧独立收尾裁判（`FORCE_CLOSE_AFTER`、`FinalizeVerdict`、`system_prompt`、`build_input`、`parse_verdict`、`apply_verdict`）已随裁判轮次移除。

### `src/ledger/task/verdict.rs`

- 职责：交付结果判定——独立于账本三态的一层事实判定，回答「这一轮交付到底办成没有」；不新增状态机、不新增结案点，结果落在 `TaskRecord::delivery_verdict`。
- 关键类型/函数/常量：`DeliveryVerdict`（unknown/succeeded/no_change/unfinished/stopped，对应「还没有交付结果／办成了／确认无需改动／没办成待决定／已停止」；`is_closable`、`label`、`as_str`/`from_str`）；`delivery_has_evidence`（证据：提交回执 `commit_sha`/`commit_files`、写文件事件 `artifact_write`、或 self_check 的 commit/artifacts/command/tests_passed）；`judge_delivery`（无交付→unknown；声明受阻或有 Failed/Skipped 步骤→unfinished；有效 no_change 声明→no_change；有证据→succeeded；否则 unfinished）；`missing_evidence_gaps`（交回提出人时写明缺什么）；`refresh_delivery_verdict`（写回判定，人停的 stopped 不被内容判定覆盖）。
- 上下游：依赖 `super::record::{TaskRecord,TaskStatus}`、`super::{delivery_declares_blocked,delivery_declares_no_change}`。被 `lifecycle.rs::on_job`、`finalize.rs::settle_done`、`hub/jobs.rs::maybe_finalize`、`ledger/control.rs` 调用。
- 证据门禁：判「办成了」必须带证据；缺证据的交付不能自动结案，由 Hub 走已有 `owner_decision` 路径交回提出人。

### `src/ledger/task/lifecycle.rs`

- 职责：把执行事件（job phase/结果）与计划上报写进任务卡——建卡或续卡、折叠工具事件、记录交付回执与提交/自验、写侧状态投影归一，是任务卡状态机的写入口；并给出收尾的触发前置谓词。
- 关键类型/函数/常量（按功能块）：
  - **步骤/事件维护**：`append_progress_event`进展折成 Running 事件（同 job 同题同文去重）；`settle_step_endings`终态时补 ended_ms（NoChange 视同已了结）；`settle_unended_steps`。
  - **进展**：`on_progress`按 job 归属找卡，写步骤注记＋进展事件，save + `append_log("progress")`。
  - **写侧投影**：`source_of`按 submission_id/kind 判来源；`written_status`落盘前归一——已结案且非未完成 phase 保持 done、有 pending 待决回 todo，其余沿用卡上三态。读侧统一读快照不再重算。
  - **收尾触发谓词**：`todos_all_checked`（Done|Skipped|NoChange 全了结，零步骤平凡全勾）、`delivery_declares_no_change`（`self_check.no_change` 的理由与依据都非空才算有效声明）、`delivery_declares_blocked`（`self_check.blocked` 存在即不能自动结案）、`finalize_structurally_ready`（`deferred` 为空 且 无 Failed/Skipped 步骤 且 未声明受阻 且 （TODO 全了结 或 有效 no_change 声明））、`finalize_ready`（结构可收尾 且 交付结果判成 succeeded/no_change，缺证据不结案）、`finalize_needs_owner`（结构可收尾但交付结果不是办成，交回提出人）。
  - **job 落卡**：`on_job`：归属解析（job 索引→parent 链→沿 `log/jobs` 找 root 补建）；kind 为空的普通对话不建卡；新卡从 `JobEvent` 生成；折叠工具事件重排重编号；记录交付（`delivery_result/delivery_job/delivery_dispatch_id`）；`apply_commit_receipt_from_result`＋`apply_self_check_from_result`提取提交回执与交付前自验；**收工 TODO 写回**：回执 `self_check.todos` 非空时经 `apply_receipt_todos`（rules.rs）按 n/title 更新已有步骤（completed/skipped 须带摘要、no_change 须依据充分，否则保持原状不写回），有变更则重算 cursor（命令式执行器无计划上报工具时的写回通道）；用户暂停/已结案卡的迟到失败不改结论；最后 `written_status` 归一、交付结果判定写回（`refresh_delivery_verdict`：人停记 stopped、新一周期清回 unknown、其余按回执内容现算）、`task_fold::fold`折写（已了结步骤移进 result 清单）、save、`append_log("phase:…")`。job 终态 Done 卡停 doing 等收尾判断（无验收门禁/补验回环/结案确认）。
  - **计划上报已移除**：任务 lane 不再上报 Plan；旧 `log/plan` 仅由 `ledger/plan.rs` 的 `load_plan` 单向兼容读为步骤（不回写）。`TaskKind::Planned` 保留兼容旧卡。
  - **失联文案与孤儿**：`ORPHAN_NOTE = "hub 重启后停在 doing，可重派或人工处理"`、`DISCONNECT_NOTE = "客户端断线，停在 doing，可重派"`、`EXECUTION_LOST_NOTE = "执行端重启/断线，进程已不在，停在 doing"`；`pause_orphan`hub 内存已无的任务视图标注释。旧 `mark_paused_with_reason` 已移除，失联去向统一走 `hub/jobs.rs::settle_lost_task`。
- 上下游：依赖 `super::*`（store/record/events/rules/dependency/deferred）、`crate::ledger`（query/root/control/task_fold/step_summary/is_unfinished_task_phase）、`rumi_core::protocol::{now_ms,STOPPED}`。被 `hub/jobs.rs`（archive_card/on_job/maybe_finalize）、`hub/dispatch`、`ledger/run.rs` 调用。

### `src/ledger/task/projection.rs`

- 职责：任务板与详情的读侧视图——一律回读快照（写侧投影），叠加依赖等待，补上无记录的旧对话行；列表压缩长文本，单卡读取按盘上时间戳即时回读。
- 关键类型/函数/常量（按功能块）：
  - **步骤展示**：`display_steps`无计划步骤且未折写时回落事件窗口；`LIST_STEP_SUMMARY_CHARS: usize = 240`、`LIST_STEP_TITLE_CHARS: usize = 120`；`list_steps`列表/推送用截断版。
  - **记录列表**：`merge_sources`递归收集 merged_from；`list`/`project_list`全部未删除记录＋依赖投影；`list_open`过滤 closed_off/is_closed；`projected`/`projected_if`单卡按 `load_current`（盘上时间戳）回读，外部进程落终态后同进程 show 立刻可见，只读不回灌缓存。
  - **依赖投影**：`project_dependency`/`queued_dependency_projection`：仅 Todo 且有依赖时叠加——前置未 done 一律保持 Todo，result 写明「等待依赖 {id}（{状态}）」；旧 Blocked→Paused＋`dependency_blocked` 细分已随三态收敛移除。`legacy_row_status`无记录旧行经 `TaskStatus::from_phase` 归一到三态显示。
  - **任务板视图**：`view`/`view_one`/`paused_recovery_views`/`dependencies_visible`/`view_with_deleted`（软删卡按记录补进变更动作查找）；`task_from_record`记录→线协议 `Task`（result 截 2000 字、title 截 200 字、`delivery_preview` 有交付即带预览截 4000 字，`await_owner`/`blocked` 由 `owner_decision` 与受阻回执派生）；详情与列表快照共用同一 `deferred` 摘要映射，`view_in_repo_recs` 同样带出 `deferred`。
  - **核心组装** `view_in_repo_recs`：记录按 id 建键；job 行经归属索引换任务 id 后 `fresh_record` 刷新；有记录的卡自成控制边界（parent 清空、kind=managed_task）；cleared 只隐藏无记录旧对话；`ledger::task_list` 建链后剔除 deleted/merged；逐卡覆盖快照字段（状态直接取 `rec.status`，job_id 取最新 job 行，`await_owner` 与 `blocked` 同样跟随快照），依赖等待再叠加（前置未 done 停 todo 写明等待）；无记录的 queued/inflight 普通派发补 `[WIP]` 行（title 截 600 字）；按 updated_ms 倒序、同时间 id 升序排序。
  - **内嵌测试**：派单快照不被过期 job 行推翻、列表/单卡读快照不按 job 行重算折写、列表截断旧事件文本（120/240）、列表与推送投影从快照带上 `blocked` 且结案后清除、单卡投影只建目标卡且取最新 job、旧 Paused 快照读成 todo 且忽略 error 行、跨卡 job 不影响本卡状态。
- 上下游：依赖 `super::*`（store 的 snapshots/matching/all/load_current/owner、record、dependency）、`crate::ledger`（query/task_list/root/context/cache/control）、`rumi_core::protocol::{Task, Scope, STOPPED}`。被 `task_ops.rs`、`agent/tools/task_read*`、`client/tui/`（任务页与详情视图）、`hub`（列表推送/恢复）调用。

### `src/ledger/task/record.rs`

- 职责：任务卡的持久化模型与不变量——`TaskStatus` 三态状态机（执行结束 vs 任务结案）、`TaskRecord` 全部字段、交付/自验/收口的派生判定、提交与自验回执解析、旧数据幂等迁移。
- 关键类型/函数/常量（按功能块）：
  - **常量**：`RETIRED_ADAPTER`、`MISSING_ASSIGNEE`、`AUTO_PRIORITY: i32 = i32::MIN`（线协议优先级哨兵）、`CRON_SUBMISSION = "cron:"`、`AUDIT_SUBMISSION = "audit:"`、`AUTO_ARCHIVED = "auto/done"`、`AUTO_CANCELLED = "auto/cancelled"`（仅供迁移识别）。
  - **状态机**：`TaskStatus`三态 Todo(默认)/Doing/Done（d228bbc8 由旧 8 态收敛）。`from_name`、`all -> [Self; 3]`、`is_closed`（Done）、`is_execution_terminal`（Done）、`as_str`、`from_phase`（job 阶段→状态：done/accepted→Done、running/inflight/continue/handoff→Doing、error+"断线取消"→Doing、queued/planned/blocked/paused/failed/not_executed/cancelled→Todo）。旧名经 serde alias 与 `legacy_status_mapped`/`migrate_status_value`幂等迁移。
  - **来源与链接**：`TaskKind`（Simple/Planned）、`SourceKind`、`cron_of`、`audit_submission`；`detect_url_links`、`auto_register_external_links`。外链归一＋去重原语在 spill.rs。
  - **卡结构**：`TaskSource`、`RequirementUpdate`、`PendingContinuation`、`TaskRecord`（goal/original_request/requirement_updates、pending、`deferred: Option<DeferredFollowUp>`（通用异步复查协议，挂在现有卡上；不新增状态，done/stop/delete 清除，等待时 `finalize_ready` 拦自动结案；首次登记/续约结果必须有 `deadline_sec` 或 `max_checks` 至少一项，续约传 0 保留既有边界）、`agent_driver: Option<AgentDriverSpec>`（可选内部执行方式，缺省走 Rumi；创建时持久化并在 continue/deferred/resume 时继承，外部 session/cwd 在 `{data}/log/agent-driver/` 侧车，不新增状态机）、`historical_fields`（serde flatten 保留执行器业务键）、dispatch_spec/dispatch_id/delivery_dispatch_id/delivery_job/delivery_result、commit_sha/files/message、**`self_check: Option<DeliverySelfCheck>`**、finalize_failures、**`delivery_verdict: DeliveryVerdict`（交付结果判定，独立于三态；判 succeeded 必须有证据）**、**`owner_decision: Option<OwnerDecision>`（待提出人拍板标记）**、merged_from、steps/events/events_archived/cursor、jobs、pause_req/deleted/archived/auto_closed、created_ms/updated_ms、**`last_progress_ms`**（最近一次真实进展的时间，落盘时按进展指纹变化推进，记账/去重写不刷新）、**`blocked_since_ms`**（首次声明受阻的起点，受阻清掉即清空）、**`alarms: BTreeMap<String, AlarmMark>`**（停住报警去重记录：规则号→`{last_ms, count, sig}`）、`progress_key`（上次落盘的进展指纹，仅内部比较）、**`AlarmMark`**（单条规则的上次报警：`last_ms`/`count`/`sig`））。旧验收/补验字段（owner_closed/verification_repair_*/needs_orchestrator/dependency_blocked 等）已移除，存量卡经迁移清理。
  - **进展与停住时钟**：`progress_signature`（把 status/cursor/steps/result/pending/deferred/owner/blocked/runner/pause_req/deleted/auto_closed/conclusion/delivery/verdict 归一成摘要；刻意不含 `updated_ms`、`alarms`、`progress_key`、受阻起点、派发失败计数）。
  - **派生判定**：`has_delivery`、`receipt_ref`、`current_delivery_result`、`delivery_state`（JSON 含 receipt/delivery/**self_check**/**deferred**/**owner_decision**/completion/**verdict**（交付结果判定））、`delivery_label`（none/awaiting/delivered）、`observe_artifact_write`、`active_step_n`。
  - **提交回执与交付前自验**：`parse_commit_receipt`（`RUMI_COMMIT ` 标记行，sha 7–40 位 hex、files 非空）、`apply_commit_receipt_from_result`；`DeliverySelfCheck{tests_passed,baseline_passed,diff_note,artifacts,commit,command,no_change,todos}`（**`todos: Vec<Todo>` 为收工 TODO 写回通道**，serde 默认空、空则不序列化）、`parse_self_check`（`RUMI_SELFCHECK ` 标记 JSON，字段 trim，no_change 仍保留在回执里，是否成立由 `is_substantiated`（理由与依据都非空）在收尾与写回入口判定，依据不足不算有效无改动声明；todos 各项 summary/no_change trim）、`apply_self_check_from_result`（**每轮回执覆盖**，无标记则清空上一轮声明）。
  - **待提出人拍板标记**：`OwnerDecision{reason,gaps,default:"close",raised_ms}`（收尾收敛时落卡，可机读）：提出人 stop＝结案（close，默认）、start/resume/改派/追加要求＝继续（continue）；见 control.rs 与 finalize.rs。
  - **收口与迁移**：`auto_closed`/`archive_moved`/`closed_off`；`done_no_work_left`（Done＋步骤全 Done|Skipped|NoChange）、`should_auto_close`（Done 且没活干；todo/doing 不收口）、`sync_auto_archive`（保存路径按条件置/撤 auto_closed）；`migrate_legacy`（auto/* 标记搬进 auto_closed、清 retired 内核键，执行器业务键不动）、`parse_saved`；`JobEvent`（hub 留档时的一次 job 快照，lifecycle 的输入）。
- 上下游：依赖 `super::*`、`crate::ledger`（filing/control）、`rumi_core::protocol`（TaskReceiptRef/TaskDispatchSpec/TaskExternalLink/NoChangeNote/device_agent_parts）。被本模块全部文件及 `ledger::{cache,control,filing,run}`、`hub`、`task_ops`、`agent/tools` 广泛使用。

### `src/ledger/task/rules.rs`

- 职责：需求合并、计划映射与建卡校验的单一实现处。完成与否由 `finalize_ready` 触发 Hub 直接 `settle_done` 结案。历史遗留、现行代码不读写：旧逐项验收门禁/完成判据/结案确认（`completion_gate_error`/`acceptance_error`/`raise_closure_confirmation`/`apply_receipt_verification` 等）已移除。
- 关键类型/函数/常量（按功能块）：
  - **口径与建卡校验**：`normalize_check`忽略全半角/空白/尾部标点；`validate_dispatch_spec`拒 retired executor、四坐标占位值（待定/最新/tbd 等）与 input.version=HEAD。
  - **需求合并**：`GOAL_MAX_BYTES = 16KB`；`merge_requirement`续派追加「新增要求（来源 …）」、超 16KB 拒收、**已结案 Done 卡打回 Todo 并清零收尾失败计数**（新要求要重新执行与收尾）、**清 `owner_decision`**（追加要求＝继续）；`record_requirement`纯补充不动 goal；`seed_requirement`塞种子。
  - **相似与计划**：`similar_request`整词/单字单元＋子串＋编辑距离＋双字覆盖率；`STEP_OVERLAP_THRESHOLD = 0.5`、`step_overlap`；`step_status`TodoStatus→StepStatus（含 NoChange→NoChange）；`settle_previous_running_steps`；`steps_from_plan`按序号/标题对齐旧步骤、保留起止时间与已了结（Done|NoChange，除非 redo）、无摘要的 done 降级 Pending、**NoChange 依据不足（`is_substantiated` 假）降级 Pending**、沿用有效 no_change 登记，返回 (steps, cursor, kept)；**`apply_receipt_todos`（收工回执写回）按 n（给了 n 只按 n）/title 匹配已有步骤，只更新状态/摘要/no_change，不新建不删除、已了结不回退（除非 redo），completed/skipped 须带摘要、no_change 须依据充分（可沿用已登记的），依据不足保持原状不写回**；`validate_plan_items`≤32 步、ID 唯一、标题/摘要长度、同时只允许一步 InProgress。
- 上下游：依赖 `super::*`、`crate::ledger`（context）、`rumi_core::protocol`（PlanMeta/Todo/TodoStatus/StepStatus/NoChangeNote）。被 `lifecycle.rs`（on_plan_update）、`agent/tools/task.rs`（create）、`hub/dispatch`、`task_ops.rs` 调用。

### `src/ledger/task/spill.rs`

- 职责：侧车压缩/裁剪与链接维护策略的单一实现处（P1 自 store.rs 抽离）——事件侧车裁剪、外链归一＋去重合并、笔记链接重写；存储原语（锁/原子读写）留在 store.rs，本模块调用它们完成落盘。纯结构重构：账本格式、侧车布局与回放行为不变。
- 关键类型/函数/常量（按功能块）：
  - **侧车裁剪**：`CARD_LIMIT_BYTES: usize = 48 * 1024`（单卡落盘上限 48KB）、`EVENTS_MIN_KEEP: usize = 3`（窗口最少保留 3 条）；`spill_events`（pub(super)，store::save_snapshot 落盘前回调）超限时把最早整条事件移进侧车（预算＝上限−正文−512，单条宽度＝pretty 长度+16；移出的 Running 收成 Done、ended_ms 补 started_ms；只移动不删，`events_archived` 计数；侧车写失败保持原样）。
  - **侧车布局与读写**：侧车 `log/task/event/sidecar/<id>.json`（`event_sidecar` /`sidecar_dir`），旧平铺 `event/<id>.json`（`legacy_sidecar_path`）读兼容；`migrate_legacy_sidecar`旧平铺搬进 `sidecar/`，两者并存（混版窗口）旧内容并到新文件前面再移除旧文件；`write_sidecar`（先搬迁再追加，tmp+rename 原子写）；`archived_events`（已移出的早期事件按原顺序读回，展示层接在卡内窗口之前）。
  - **外链去重**：`maybe_push_external_link`（自 record.rs 移入；kind 小写、字段 trim，kind/ref/open 任一为空拒收，四字段全同复用已有项）、`merge_external_links`（store::save 回调：盘上旧链接是历史事实沿用，带来的归一去重后追加）、`add_external_link`（卡锁→读当前快照→去重追加→save_locked）。
  - **笔记链接重写**：`note_stem`（剥 `.md` 后缀）；`rewrite_note_links`笔记改名/合并后逐卡持锁改 `kind=note` 链接（保留 .md 写法、label 同步替换；先无锁扫候选，一次只持一把卡锁，读不到/写不进跳过不打断改名）。
- 上下游：依赖 `super::store`（dir/safe/snapshot_lock/save_locked/load_current/all_disk）、`super::*`（TaskRecord/TaskStep/StepStatus/Serialize）、`rumi_core::protocol::{TaskExternalLink, now_ms}`、`crate::log_err`。被 `store.rs`（spill_events/merge_external_links）、`record.rs`（maybe_push_external_link，经 mod re-export）、`hub/dispatch.rs`/`task_ops.rs`（add_external_link）、`agent/tools/note.rs`（rewrite_note_links）与本模块测试调用。

### `src/ledger/task/store.rs`

- 职责：任务快照与索引的持久化——每卡 flock、落盘不变量校验、原子写（tmp+rename）、缓存/通知联动、job 归属索引与卡变更 watch。侧车压缩/裁剪与链接维护策略已移入 `spill.rs`（P1），本文件只保留存储原语，落盘前回调 `spill::spill_events`/`spill::merge_external_links`。
- 关键类型/函数/常量（按功能块）：
  - **路径与锁**：`dir`＝`log/task`；`safe`id 非空 ≤128 字节、ASCII 字母数字加 `-_.`、不以 `.` 开头；`cron_input`定时侧严格读（损坏即报错，不静默）；`snapshot_lock`（pub(super)，spill 亦用）每卡 `<id>.lock` flock，注释规定锁序：卡锁→（短暂叶级）缓存锁/SUBSCRIBERS/WAITERS，同线程不得嵌套两把卡锁，持锁内核走 `save_locked`。
  - **写路径**：`save`取卡锁后与盘上/缓存旧快照合并（filing、historical_fields；外链经 `spill::merge_external_links` 并入）——过期 Hub 快照不得撤销 CLI 修正；`save_with_previous` 调 `stamp_progress`（所有写路径统一维护两个时间戳：`last_progress_ms` 只在进展指纹变化时推进；`blocked_since_ms` 首次声明受阻记下、清掉即清空）；`save_locked`（pub(super)，spill 亦用）补 created_ms、`check_invariants`：卡号合法、创建时间非零、**`no_change` 步骤须理由＋依据均非空**（与计划/回执入口的降级口径一致，堵住绕过入口直接落盘的写路径；违规报错不静默改写。旧「已交付末行与 NotExecuted/Planned 矛盾拒落盘」校验已随验收链路移除；`last_job_phase_scan` 尾部倒扫仅测试用）；`save_snapshot`filing prepare/append、normalize steps、`spill::spill_events`、`sync_auto_archive`、pretty JSON tmp+rename、`ledger::cache::saved`，状态或 dispatch_id 变化时 `notify_watchers`。
  - **读路径与排序**：`load`→`inspect`（缓存锁内投影，不得再调账本）；`load_current`按盘上时间戳取新鲜快照；`load_disk`损坏记 `log_err` 当没有；`by_recent_update`updated_ms 倒序、同时间 id 升序；`snapshots`/`matching`/`all`/`all_disk`；`snapshot_stamp`。
  - **过程日志与索引**：`append_log``<id>.log` JSONL 追加 `{ts,event,step,job_id,note}`；`read_log`/`read_log_text`；`owner`读 `log/task/job/<job_id>`（缓存优先）；`link`写归属索引并同步缓存。
  - **变更订阅**：`WAITERS`（全局 OnceLock<Mutex<注册表>>）＋`TaskChanges`（`subscribe` 引用计数、`changed` tokio watch await、Drop 减计数清理）；`notify_watchers`。
- 上下游：依赖 `tokio::sync::watch`、`super::*`、`super::spill`（spill_events/merge_external_links）、`crate::ledger`（cache/filing/step_summary）、`crate::agent::archive`（job_log 解析）、`rumi_core::protocol::{TaskReceiptRef, now_ms}`。被本模块全部文件与 `ledger::{cache,control,run}`、`hub`、`task_ops`（TaskChanges 等卡变更）使用；存储原语（dir/safe/snapshot_lock/save_locked/load_current/all_disk）供 `spill.rs` 调用。旧 `note_receipt_review`（回执评审写 Paused 卡）已随验收链路移除。

### `src/ledger/task/tests.rs`

- 职责：任务账本回归测试，全部用临时数据目录（`std::env::temp_dir`），不碰真实 `~/.rumi`。按测试行为分组概述：
  - **旧数据兼容与迁移**：checkpoint 旧形态往返、retired dispatch 字段（store_session）可读不可写、4 个 retired 内核键被清而执行器业务键（workflow_id 等）保留、auto/done·auto/cancelled 标记迁移不改可见性、归档路径不被误判。
  - **需求合并**（`requirement_merge_tests`）：追问以「新增要求（来源 …）」落卡正文、原目标不动、同文重复提交幂等、跨来源按空白归一去重。
  - **控制动作与待拍板**：start 重新入队并清零 finalize_failures、待拍板卡 stop＝结案到 Done、待拍板卡 start＝继续（清 owner_decision）；`deferred` 登记/续约/清除与收尾拦截。
  - **job 相位三态**（`job_phase_three_state_tests`）：job 终态 Done 卡停 doing 等收尾、失败/未执行回 todo、旧相位名归一。
  - **计划兼容**：旧 `log/plan` 任务计划上报已移除，仅保留 `ledger/plan.rs::load_plan` 单向读取；`log/plan/` 条目由 `ledger/cache.rs` 与 `ledger/run.rs` 只为兼容旧数据而引用。
  - **NoChange 协议**（`no_change_protocol_tests`）：no_change 依据充分才算成立、依据不足降级 Pending、收工回执 todos 写回（apply_receipt_todos）按 n/title 匹配只更新不新建、已了结不回退。
  - **保存不变量**：补 created_ms、拒非法 id（空/`../evil`/`a/b`）、三态卡与已交付 job 行并存可落盘、`no_change` 步骤缺理由/依据拒落盘。
  - **目录迁移与链接**：工具事件/侧车搬进类型目录并合并混版残留（旧内容在前）、轮次事件不进账本读侧按时间合并、save 过期快照合并不丢外链历史不重复（kind/ref 归一去重）、笔记改名只改匹配的 note 链接、旧 `"blocked"` 状态迁移成 todo 且仍可读。
  - **P1 侧车策略兼容**（spill.rs 抽离回归）：超卡事件整条进侧车且「侧车＋窗口」回放与溢出前逐字节一致、窗口 ≤3 条即使超限也不溢出。
- 上下游：依赖 `super::*` 全部转口、`rumi_core::protocol`（TaskStep/Todo/StepStatus）、`crate::ledger::control`（resume_prompt/record）；仅测试编译（`#[cfg(test)]`）。旧验收回环/交付收口/单一完成判据等测试模块已随验收链路移除。
