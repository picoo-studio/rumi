# 06 · 任务账本（ledger 与 ledger/task）

本册覆盖任务账本全部 22 个文件：`src/ledger/` 基础设施（缓存/控制/归档/计划/运行记录）与 `src/ledger/task/` 任务卡账本（状态机/生命周期/收尾判断/投影/规则/侧车策略/测试与性能基准）。
本组覆盖 `src/ledger/` 下任务卡子系统（`task/`）之外的 10 个基础设施文件：模块入口、执行批次归档（`log/jobs`）的写入/折叠/查询、Hub 与 TUI 的读缓存、TODO 快照（`log/plan`）、任务上下文渲染与字节度量、控制动作（暂停/停止/启动/续跑/删除）的纯判定与落盘、长卡收尾三段式折写、步骤摘要归一化、PARA 归档元数据，以及内置「每日归档清理」的数据流程。它们共同支撑「只写一本账」：任务卡快照（`log/task/<id>.json`）是当前状态权威，`log/jobs` 是执行历史，`hist.json` 只是旧会话镜像；缓存只是加速读，不是第二套状态机。

### `src/ledger/mod.rs`（30 行）
- 读取深度：全文读取（1–30 行）。
- 职责：账本模块入口与文档注释。声明子模块并 re-export 缓存、计划、执行批次查询的公共 API；模块头注释明确单账本边界——`hist.json` 只留最近会话，`log/jobs` 一行一条快照是执行历史，`log/task` 是任务快照不是第三套执行历史，实时调度在 `src/hub/jobs.rs`。
- 关键类型/函数/常量：
  - 子模块声明（L11–20）：`pub mod archive_clean / context / control / filing / step_summary / task / task_fold`；私有 `mod cache / plan / run`。
  - re-export（L23–30）：`pub(crate) use cache::{enable as enable_cache, enable_with_history, HistoryReplay, TuiJobsCache}`；`plan::{load_plan, save_plan}`；`run::{find, format_ts, is_unfinished_task_phase, job_results, job_root_sender, local_day, pending_tasks, phase_name, root, task_list, Found}`；`pub use run::{persist_meta, persist_progress, query, JobQuery, JobRecord}`。
- 上下游：聚合本目录全部子模块；被 `crate::ledger::*` 的所有调用方使用（hub、cli、client/tui、agent/tools 等）。

### `src/ledger/archive_clean.rs`（493 行）
- 读取深度：全文读取（1–493 行，含 L452–493 测试）。
- 职责：内置定时任务「每日归档清理+分析+PR」的数据部分：选清单 → 归档（复制 + sha256 索引 + 回读校验）→ 校验通过才移除。只选未删除的 Done 卡（todo/doing 进行中不选）；共享日志（`log/jobs`、`log/chat`）只摘录不改，移除只删任务自己的 `t/`、`out/`、`task/` 文件并把记录标 `deleted + archived`。
- 关键类型/函数/常量：
  - 常量：`BUILTIN_ID: &str = "c-daily-archive"`（L16）；`DEFAULT_LIMIT: usize = 10`（L17）；`date_of` 时区偏移兜底 `unwrap_or(480)` 分钟（L404）；标题脱敏前截断 `clip_head(&rec.title, 80)`（L168）。
  - 类型：`FileEntry`（L21，src/dst/sha256/bytes/excerpt）、`Entry`（L34，任务条目含 jobs 与 files）、`Plan`（L46，entries + skipped 原因计数 + anomaly）。
  - 选择与判定：`last_phases`（L59，扫 `log/jobs` 取每个 job 最后 phase）、`eligible`（L73，已删除拒、Todo/Doing 进行中拒、Done 放行；旧「末 phase 须 accepted/owner_closed 豁免」判据已随验收链路移除，phases 参数保留但未用）、`own_files`（L85，`task/<id>.json|.log|.filing.jsonl|.lock` + `t/<ts>-<job>` + `out/<ts>-<job>-<n>`）、`plan`（L133，按 updated_ms 升序取最久 limit 条，只读）。
  - 归档与移除：`archive`（L192，复制到 `log/archive/<date>/<id>/`，文件名 `/`→`__`，写 `index.json`（tmp+rename），`jobs`/`chat` 摘录为 `<id>/jobs.excerpt`，最后 `verify`）、`load_index`（L247）、`verify`（L254，副本 sha256 与索引一致、未移除源文件与副本一致）、`remove_verified`（L281，复用已校验索引；hub 已删记录只补 archived 标记与文件清理，不重验源文件）。
  - 辅助：`excerpt`（L176）、`redact`（L312，sk-/ghp_/gho_/github_pat_/xox/AKIA/Bearer 前缀且长度>12、≥32 位混合字母数字串、token=/password=/secret= 一律 `[已脱敏]`）、`home`（L354，`/Users/`、`/home/` 用户名→`<user>`）、`builtin`（L372，CronDef：`0 3 * * *`、machine=Studio、不自动安装）、`date_of`（L444，YYYYMMDD）。
- 上下游：依赖 `super::task`（TaskRecord/TaskStatus、load/save/list）、`crate::agent::archive::job_log_id_and_phase`、`crate::integrations::cron`（CronDef/Schedule/CardTemplate、expr::tz_offset/civil_from_days）、`crate::sha256_hex`、serde。调用方：`src/cli/channel/cron.rs`（内置 cron 流程）、`src/ledger/task/record.rs`（archived 相关）。

### `src/ledger/cache.rs`（849 行）
- 读取深度：全文读取（1–849 行；含 L597 起测试模块）。
- 职责：Hub 与 TUI 的派发热读缓存；其他 CLI 读者直接读盘。维护两套按数据目录隔离的缓存注册表：Hub 侧 `stores()`（含任务快照、owner、plan、事件与折叠行，写路径同步入账）与 TUI 侧 `tui_stores()`（只缓存 jobs/hist 折叠行，必须观察 hub/runner 的外部写入）。核心是 `log/jobs` 的增量解析：用 (len, mtime) stamp + 尾部指纹判断可否续读，否则全量重建。
- 关键类型/函数/常量：
  - 常量与类型：`JOB_TAIL_BYTES: usize = 256`（L11，增量校验的尾巴长度）；`Stamp = (u64, Option<SystemTime>)`（L10）；`State`（L20：records/bytes/owners/plans/events/rows/files/jobs）；`JobCursor`（L34：offset/carry 未闭合行/tail 前缀指纹）；`TuiJobsCache`（L52，open/load/Drop 注册与注销）；`HistoryReplay`（L83，capture hist.json stamp + collect 内存 Hist，版本一致才复用）。
  - 启用与刷新：`enable`（L174）/`enable_with_history`（L178，装载归档 + `task::all_disk` 快照 + `log/task/job` owner + `log/plan`；在 tokio runtime 中每 1 秒 spawn_blocking `refresh`，目录消失即注销）；`task_files`（L228，扫 `log/task`、`log/task/job`、`log/plan`）；`refresh`（L245，按 stamp 差分更新 records/plans/owners，jobs/hist 变化分别走 `refresh_jobs`/`refresh_history`）。
  - 写路径同步入账：`saved`（L307）、`fresh_record`（L315，stamp 一致才信缓存）、`linked`（L328）、`planned`（L336）、`persisted`（L344，先写盘再入 events/fold，写后推进 cursor；注释强调追加不改目录 mtime，不能拿目录 stamp 当门禁）。
  - 读路径：`with`（L77）、`read_rows`（L374，Hub 缓存优先，退到 TUI 缓存并按 stamp 刷新）、`State::row_or_snapshot`（L124，rows 缺行时用未删除快照补根）、`job_result`（L133）、`context_bytes`（L150，度量缓存，record 替换即失效）。
  - 增量引擎：`refresh_jobs`（L398）、`refresh_history`（L425，rank==0 的 hist 事件整组重建）、`rebuild_jobs_full`（L448）、`stream_jobs`（L470，BufReader.take(limit) 流式读，保留未闭合 carry 与 tail）、`parse_chunk`（L506）/`parse_carry_line`（L535）/`parse_line`（L542，无效 UTF-8 lossy、去 \r）、`can_incremental`（L553，len 增大且 tail 指纹一致才增量）、`read_range`（L578）/`read_tail`（L589）。
- 上下游：依赖 `super::run`（Ev/fold/push_ev/line_ev/hist_events/snapshot_root）、`super::task`、`super::plan::load_plan_disk`、`super::context::measured_bytes`、`crate::agent::archive`（job_log_utf8/parse_job_line）、tokio、rumi_core::protocol。调用方：`enable_cache`/`enable_with_history`/`HistoryReplay` 由 `src/hub/mod.rs`（L284）等启用；`TuiJobsCache` 由 `src/client/tui/mod.rs`；`saved/fresh_record/linked` 由 `src/ledger/task/store.rs`；`persisted` 由 `run::persist_meta`；`planned` 由 `plan::save_plan`。

### `src/ledger/context.rs`（252 行）
- 读取深度：全文读取（1–252 行，含 L211 起测试）。
- 职责：把任务卡渲染成注入执行器/Agent 的上下文 JSON（`task_state`），并静态度量该上下文的文本字节数（`measured_bytes`，供 TUI 显示 KB/MB 徽标）；`assemble` 把交付与回执落盘指引（`task_acceptance_assemble`）与交接输入正文拼进执行 prompt。度量口径与注入字段严格一致，排除 id/cursor 等展示元数据，尺寸不会把自身算进去。
- 关键类型/函数/常量：
  - 常量：`BYTES_PER_KB: u64 = 1024`（L6）、`BYTES_PER_MB: u64 = 1024*1024`（L7）、`DECIMAL_PLACES: usize = 1`（L8）、`STATE_FROM: &str = "__rumi_execution_context__"`（L9，注入消息的 from 标记）、`DEFAULT_EVENT_LIMIT: usize = 5`（L10）、`EVENT_LIMIT_ENV = "RUMI_TASK_CONTEXT_EVENT_LIMIT"`（L11）。
  - 事件窗口：`event_limit`（L13，env 解析失败回默认并告警）、`event_limit_for`（L31，`max(配置, 5 + steps.len())`）、`recent_events`（L35，倒取非空 summary 事件）、`events_hint`（L47，提示用 `rumi_task show detail=events` 看其余）。
  - 字段构造：`context_goal`（L57，goal→original_request→title 兜底，全文不退化为指针）、`progress_state`（L70，done/total/next_n/next_title，区分「没开工/已收工」）、`context_requirement_updates`（L88，去重：已并入 goal 标「（已并入 goal）」，重复标「（与原任务重复，已省略）」）、`context_fields`（L151，goal/original_request/requirement_updates/pending/scope/no_go/resources/depends_on/steps/events/events_hint/progress/dispatch/delivery_state/result/refs 全部注入字段）。
  - 出口：`badge`（L122）/`label`（L135）、`measured_bytes`（L139，只累计 JSON 字符串字节）、`task_state`（L176，context_fields + id + cursor 兼容字段）、`assemble`（L184，有派单（`delivery_state.dispatch_id` 为字符串）时调 `crate::prompts::task::task_acceptance_assemble` 拼交付与回执指引）、`with_input_body`（L203，附 dispatch.input.reference 实际正文）。
- 上下游：依赖 `super::task::TaskRecord`、`rumi_core::protocol::{StepStatus, TaskStep}`、serde_json、`crate::prompts::task`。调用方：`cache::context_bytes`、`src/ledger/task/{rules,projection}.rs`、`src/client/execution.rs`（用 STATE_FROM 注入/识别上下文消息，L87/L434）、`src/client/tui/tasks.rs`、`src/hub/{jobs,external_executor}.rs`。

### `src/ledger/control.rs`（157 行）

> **对账状态（task 1a2843f6fee-1f0）**：已全量对账到当前代码。确认链路（`pending_confirmation`/`check_answer`/`open_confirmation`/`validate_answer_payload`/`reconcile_blocked_pending`/`answer`/`settle_answered_confirmation`/`confirm_owner_closure`）与 `append_return_reference` 已随 `d228bbc8`「任务卡机制极简化」整体移除；三态（todo/doing/done）下 stop＝结案入口见 `record`。

- 读取深度：全文读取（1–157 行）。
- 职责：任务控制的纯判定 + 记录落盘：pause/stop/start/resume/delete 的状态机检查（`check`）、动作落盘（`record`）、步骤标记与续跑 prompt 组装。hub 只负责派发和取消，判定集中在此便于单测。
- 关键类型/函数/常量：
  - 控制判定：`check`（L20，TaskAction × 三态 × alive 纯判定矩阵：Stop 仅 Done 拒绝、Pause 须 alive 且非 Done、Start/Resume/Delete 须非 alive）。
  - 落盘：`record`（L95，Pause→Todo+pause_req；Stop→Todo+清 pending，**若卡带 `owner_decision` 则 stop＝结案：置 Done＋「提出人拍板结案（close）」并清标记**，note 结案理由经 `task_fold::with_note` 写进 result；Start/Resume→Todo+清零 finalize_failures+**清 `owner_decision`（继续）**；Delete→deleted+清 pending；写 `control:*` 日志，cursor>0 才记）。
  - 展示与续跑：`resume_prompt`（L67，转 `prompts::task::resume_prompt`）、`mark`（L72，✓●○✗–≠，含 NoChange）、`verb`（L83，停止/暂停/启动/继续/删除）；`same_requester_identity` 经 L16 从 rumi_core 重导出。
- 上下游：依赖 `super::task`（load/save/append_log）、`super::task_fold`、`rumi_core::protocol::{TaskAction, now_ms, same_requester_identity}`、`crate::prompts::task`。调用方：`src/hub/{dispatch,scheduler,jobs}.rs`、`src/hub/dispatch/workspace.rs`、`src/task_ops.rs`、`src/agent/tools/task.rs`、`src/client/tui/{task_view,tasks}.rs`、`src/ledger/task/*`。

### `src/ledger/filing.rs`（147 行）
- 读取深度：全文读取（1–147 行）。
- 职责：任务结案时的 PARA 归档元数据（Inbox/Project/Area/Resource/Archive），与任务来源和执行日志解耦、绝不删执行日志。规则优先级：祖先卡已有非 Inbox filing → 祖先/本卡 project 字段 → repository 名 → 命中 rumi 核心路径的 commit_files → Inbox 兜底；Inbox 在任何网络动作前先持久化。
- 关键类型/函数/常量：
  - 类型：`Para`（L11）、`Source`（L21，Rule/Model/Manual）、`Filing`（L29，para/bucket/confidence: u8 0..=100/source/closed_at，`deny_unknown_fields`）。
  - 构造：`inbox`（L38，confidence=0）、`project`（L48，confidence=100）。
  - 规则：`rule`（L58，沿 parent_task 上溯，visited 上限 64 防环）、`metadata_rule`（L83，repository 去尾 `/`、`.git` 后取末段；commit_files 命中 `src/hub/`、`crates/rumi-core/`、`src/executor.rs`、`src/executor/`、`src/prompts/duties/` 归 project "rumi"）。
  - 落盘：`prepare`（L112，持每卡快照锁调用；未结案清掉非 Manual filing；已结案补 closed_at 或按规则解析）、`append`（L138，追加一行 JSON 到 `log/task/<id>.filing.jsonl`）。
- 上下游：依赖 `super::task`（TaskRecord、load_disk）、`rumi_core::protocol::now_ms`、serde。调用方：`src/ledger/task/store.rs` 与 `src/ledger/task/record.rs`（快照保存链路）。

### `src/ledger/plan.rs`（43 行）
- 读取深度：全文读取（1–43 行）。
- 职责：job 级 TODO 快照的持久化，与查询/历史聚合分离。写 `log/plan/<job_id>.json`（tmp+rename 原子替换）并同步缓存；读优先缓存，缓存未启用时读盘，损坏时记错误日志返回空表。
- 关键类型/函数/常量：
  - `save_plan(data, job_id, items: &[rumi_core::protocol::Todo])`（L5–19）：`log/plan/` 建目录 → serde_json → `<id>.tmp` → rename `<id>.json` → `cache::planned`。
  - `load_plan`（L20）：`cache::with` 命中即返回（含空表），否则 `load_plan_disk`。
  - `load_plan_disk`（L29，pub(super)）：NotFound 返回空；解析失败 `crate::log_err` 后返回空。
- 上下游：依赖 `rumi_core::protocol::Todo`、`super::cache`、serde_json。经 mod.rs re-export 后由 `src/hub/dispatch.rs`、`src/hub/jobs.rs` 调用；`load_plan_disk` 被 `cache.rs` 启用/刷新时使用。

### `src/ledger/run.rs`（1042 行）
- 读取深度：全文读取（1–1042 行；含 L761–969 测试模块与 L978 起的本地时间 FFI）。
- 职责：执行批次（job）记录的写入、恢复与查询，是 `log/jobs` 的读侧引擎；`persist_progress` 为执行中进度写只带 ts/id/phase 的轻量行（任务原文仍由 queued/终态行保留，折叠语义不变）。把归档行（rank=1）与 `hist.json` 会话镜像（rank=0）统一为事件流 `Ev`，按 (ts, rank) 折叠成 `JobRecord`；`log/jobs` 的完整终态覆盖较早 hist 镜像，缺失/不完整/更新的旧历史仍参与恢复。另提供任务链根查找、任务列表投影、待处理任务恢复和 id 前缀查找。
- 关键类型/函数/常量（按功能块）：
  - 类型：`JobQuery`（L13，id 精确匹配时忽略 limit）、`JobRecord`（L20，submission_id/id/from/runner/phase/snippet/task/result/created_ms/updated_ms/parent/kind/scope）、`Found`（L38，One/None/Many）、`Ev`（L45，rank：同一时间 hist 先叠、索引后叠索引赢）。
  - 写入：`persist_meta`（L87，经 `cache::persisted` 先写 `archive::append_job_submission` 再入缓存，失败 `log_err`）。
  - 查询：`query`（L139，缓存 `row_or_snapshot` 优先）、`query_ids`（L155，冷读只按 id 过滤归档并为缺行补快照根）、`job_results`（L202）、`find`（L439，精确 id 否则唯一前缀）、`load_all`（L462，缓存或归档折叠 + `append_snapshot_roots`）。
  - 链与投影：`root`（L245）/`job_root_sender`（L249）/`find_root`（L259，parent 链须同 scope，防环）、`task_list`（L287，按根聚合成协议 Task；标题 `clip_head(600)`（L354）、结果 `clip_ends(2000)`（L356））、`pending_tasks`（L395，room 域未完成叶子唤醒房间 agent；原任务正文 + 未完成步骤 `clip_head(1_200)`（L430））、`snapshot_root`（L505，快照补根：有 job 行时 updated_ms 用 created_ms，不算更新的执行事件）。
  - 折叠：`fold`（L556，非空字段后写覆盖；blocked 时结果拼「卡点：…\n\n最近完整回答」）、`effective_events`（L634，找到最后一条完整终态索引行（rank≠0、from/runner/task/result 齐全、scope 为 room/dm）后，忽略更早的 hist 事件）、`snippet_of`（L649，80 字符截断，L661）、`fold_archive_row`（L475）。
  - 事件来源：`archive_events`/`archive_events_for`（L480/L484）、`push_ev`（L532）、`line_ev`（L539）、`HistDisk`/`HistDm`（L667/L675）、`hist_events`/`hist_events_for`（L680/L684）、`history_events`（L707）、`push_hist`（L715，跳过 Note/Pulse/Other；phase 取 card_status 优先；Accepted 不带 result 文本）。
  - 时间与相位：`phase_name`（L61）、`is_unfinished_task_phase`（L79，另认 legacy continue/handoff；旧 `is_live_phase` 已移除）、`format_ts`（L458）/`format_at`（L982）、`local_day`（L978）、`Tm` + `extern "C" fn localtime_r`（L1008/L1041，直接 FFI 取本地时区）。
- 上下游：依赖 `crate::agent::archive`（JobLine/read_job_lines/append_job_submission）、`rumi_core::protocol::{Hist, Phase, Task, Scope}`、`super::{cache, task}`、serde。对外经 mod.rs 导出 `persist_meta/query/JobQuery/JobRecord` 等；调用方含 `src/hub/{jobs,scheduler,dispatch,history,clear,prune}.rs`、`src/agent/{tools/task_read,task_thread}.rs`、`src/cli/mod.rs`、`src/client/tui/mod.rs`、`src/ledger/{cache,control}.rs`。

### `src/ledger/step_summary.rs`（335 行）
- 读取深度：全文读取（1–335 行）。
- 职责：任务步骤摘要的共享幂等归一化，供落盘、CLI 与 TUI 共用。只归一化可识别的工具动作行（读取/修改/执行/测试/检索/调用），模型叙述性文字逐字节保留；同名动作合并计时、终态步骤丢弃「进行中」行；超限摘要保头留尾。
- 关键类型/函数/常量：
  - 常量：`STEP_SUMMARY_MAX_CHARS: usize = 2000`（L256，单步摘要字符上限）。
  - 解析：`Action`（L7，name/result/seconds）、`timer`（L13，`bash/rg/grep/glob/view/read_file/apply_patch/edit_file + Ns` 计时行）、`transient`（L26，等模型/授权/整理结果/rumi_plan 等瞬态行）、`action_name`（L37，动词别名归一 + 对象提取；含中文标点或叙述特征则不归一）、`parse`（L110，`[#N · ]动作 · 结果[ · Ns]`，结果只认 过/失败/未确认/进行中）。
  - 出口：`is_action`（L140）、`progress_text`（L145，瞬态→空串，其余识别则归一否则原样）、`normalize`（L154，逐行合并同名/泛化动作、继承计时与结果，终态丢进行中行）、`normalize_steps`（L258，对全部步骤 normalize + clip）、`clip_summary`（L265，超限保留首行 + 「…（早期进度见事件）」+ 最近尾巴）、`with_progress`（L285，去重追加当前进度行再归一）、`outcome`（L300，` · 过/失败/已跳过/无需改动`；本次改动新增 `StepStatus::NoChange`→「 · 无需改动」L305，与 Skipped 同列视同已了结）、`elide`（L311，按显示宽度截断，优先保住「 · 结果」尾巴；ASCII 标识符不可分、CJK 是边界）。
- 上下游：依赖 `super::task::{StepStatus, TaskStep}`、外部 crate `unicode_width`。调用方：`src/ledger/task/{rules,store,lifecycle}.rs`、`src/client/tui/{task_view,net_apply,tasks,progress}.rs`。

### `src/ledger/task_fold.rs`（392 行）
- 读取深度：全文读取（1–392 行）。
- 职责：长任务卡收尾折写：每轮结束把「已做」折进 `result`（三段式：本轮/已做/还差），`steps` 只留没做的（含未答决策的做完步骤保留）。幂等（归一化正文作键），只对长卡生效（有步骤，或正文/结论里已有「已做」段），纯内存动作不单独落盘；另提供 `with_note` 在失联/暂停覆盖 result 时保留清单。
- 关键类型/函数/常量：
  - 常量：`ROUND_HEADING = "本轮："`（L21）、`DONE_HEADING = "已做："`（L22）、`LEFT_HEADING = "还差："`（L23）；`DONE_MAX_BYTES: usize = 6 * 1024`（L26）、`LINE_MAX_CHARS: usize = 240`（L28）、`ROUND_MAX_CHARS: usize = 2_000`（L30）、`TRUNCATED_PREFIX = "……更早 "`（L32）/`TRUNCATED_SUFFIX = " 条已折叠"`（L33）。
  - 入口：`FoldReport`（L37，added/steps_moved）、`applies`（L44）、`conclusion`（L49，取「本轮」段否则整段）、`has_done_section`（L59）、`fold`（L64，继承旧清单 → 并入本轮已做 → 补提交事实 `commit_fact` → Done/Skipped/NoChange 步骤移出待办清单、cursor 重算到首个未了结步骤（否则 0） → 「还差」= 剩余步骤 + 新旧未做项 − 已做 → `trim_done` + `compose`）、`with_note`（L157）。
  - 解析与工具：`Section`/`heading`（L173/L179，认 本轮/本轮结果、已做/已完成、还差/未做/待做/剩余）、`parse`（L207，宽松解析，认不出的行归本轮，信息不丢）、`truncated_count`（L242）、`fact_key`（L251，`normalize_check` + 小写）、`push_fact`/`push_left`（L255/L264）、`clip_chars`（L277）、`step_fact`（L287，标题+摘要首行）、`commit_fact`（L302，sha 前 7 位 + 最多 3 个文件）、`trim_done`（L331，按字节从最旧丢、dropped 累计）、`compose`（L343，三段拼装 + 保留 `RUMI_COMMIT ` 行）。
- 上下游：依赖 `super::task::{normalize_check, StepStatus, TaskRecord, TaskStep}`、`rumi_core::protocol::TaskConfirmation`、`crate::one_line_ws`。调用方：`src/ledger/task/{rules,store,lifecycle,projection}.rs`、`src/ledger/control.rs`、`src/task_ops.rs`、`src/hub/{dispatch,scheduler,jobs}.rs`。

## 本组要点 · 06a（供主文档）

- **单账本原则的落地分层**：`log/task/<id>.json` 任务卡快照是当前状态权威；`log/jobs` 一行一条事件是执行历史（`run.rs` 折叠：rank=1 归档行 vs rank=0 hist 镜像，同 ts 索引赢；`effective_events` 让完整终态归档行屏蔽更早 hist，缺失/更新的旧历史仍参与恢复）；`hist.json` 只是会话镜像。快照缺归档行时 `snapshot_root` 只补链根，有 job 行时用 created_ms，不冒充更新的执行事件（run.rs L512）。
- **落盘路径清单**：`log/jobs`（执行事件追加）、`log/task/<id>.json|.log|.filing.jsonl|.lock`（快照/过程日志/PARA 追加/锁）、`log/task/job/<job>`（job→task owner 映射）、`log/plan/<job>.json`（TODO 快照，tmp+rename）、`log/archive/<date>/<id>/` + `index.json`（归档副本与 sha256 索引，`jobs.excerpt`/`chat.excerpt` 为共享日志摘录）、`log/t/`、`log/out/`（任务私有产物，归档清理可删）、`hist.json`。
- **缓存与一致性**（cache.rs）：Hub `stores()` 与 TUI `tui_stores()` 双注册表按数据目录隔离；写路径「先写盘、写入完成即入账」（`persisted`，追加不改目录 mtime 的坑有注释）；读路径以 `(len, mtime)` stamp + 256 字节尾巴指纹（`JOB_TAIL_BYTES=256`，L11）判定增量续读，carry 保存未闭合行；Hub 后台每 1 秒刷新，TUI 每次读时按 stamp 刷新以观察外部写入。
- **控制操作状态机**（control.rs）：`check` 是 TaskAction×状态×alive 的纯判定矩阵；`record` 落盘并写 `control:*` 日志。**现行三态口径**：Pause→Todo+pause_req、Stop→Todo（带 `owner_decision` 的待拍板卡 stop＝结案置 Done）、Start/Resume→Todo+清零 finalize_failures+清 `owner_decision`、Delete→deleted。旧「待决确认回答校验/结案确认（close/continue）」链路已随 d228bbc8 移除；待提出人拍板改由收尾收敛标记 `owner_decision`＋stop/start/resume 表达（见 control.rs 分册对账注记与「待提出人拍板的入口」要点）。
- **卡片自解释与尺寸预算**：长卡三段式折写（task_fold：已做清单 6KB、单条 240 字符、本轮 2000 字符，溢出记「……更早 N 条已折叠」）；单步摘要 2000 字符上限（step_summary L256）保头留尾；上下文注入事件窗口默认 5 条并随步骤数放大（context.rs，env `RUMI_TASK_CONTEXT_EVENT_LIMIT`），字节度量只算注入文本、排除展示元数据。
- **归档清理安全链**（archive_clean.rs）：plan（只读选单，默认 `DEFAULT_LIMIT=10`）→ archive（复制+sha256+回读 verify）→ remove_verified（只认已校验索引，不重验被 hub 改写的源记录）；只动终态卡（`eligible` 只看是否已删除与三态：Todo/Doing 一律不清理，已删除也不清理）；共享日志只摘录；内置 cron `c-daily-archive` 每日 03:00、不自动安装；标题与摘录经 `redact` 脱敏（令牌前缀与 home 用户名）。
- **PARA 归档元数据**（filing.rs）：结案时按 祖先 filing → project 字段 → repository 名 → rumi 核心路径 commit → Inbox 的规则解析，Inbox 先于任何网络动作持久化，追加写 `log/task/<id>.filing.jsonl`，与执行日志完全解耦。

---

本组是任务卡账本的模型与持久化层：`TaskRecord` 快照（`log/task/<id>.json`）是当前状态的唯一权威，写侧在 `on_job` 落盘前做一次投影归一（`written_status`），读侧统一回读快照、不再按 `log/jobs` 链重算。文件分工：`record.rs` 定义状态机与卡结构，`rules.rs` 收拢需求追加、计划映射与派单坐标校验（逐项验收、完成门禁、待决确认与尺寸软警告已删除），`lifecycle.rs` 把 job/计划事件写进卡，`store.rs` 管锁、原子写与缓存，`spill.rs` 管侧车压缩/裁剪与链接维护策略（事件侧车裁剪、外链去重、笔记链接重写），`projection.rs` 供任务板/详情读视图，`events.rs` 记录工具证据并做完成声明门禁，`finalize.rs` 一次收尾判断，`dependency.rs` 处理依赖等待，`perf_bench.rs` 为环境变量门控的性能基准。损坏文件只记错误日志当作没有，不崩；旧数据经 `migrate_legacy` 幂等迁移。

### `src/ledger/task/mod.rs`（44 行）

- 读取深度：全文读取（1–44 行）。
- 职责：任务记录模块的兼容入口与文件布局说明。声明并 re-export 9 个子模块（dependency/events/finalize/lifecycle/projection/record/rules/spill/store）与测试模块（tests/perf_bench，均 `#[cfg(test)]`）；从 `rumi_core::protocol` 转口 `StepStatus`/`TaskStep`（L19）。
- 关键类型/函数/常量：无自有逻辑。文件头注释（L1–L11）给出落盘契约：`log/task/<id>.json` 快照原子写（tmp+rename）、`log/task/<id>.log` JSONL 过程记录（只放事件和引用，正文在 `log/t`）、`log/task/job/<job_id>` job→task 归属索引、`log/plan/<job_id>.json` 兼容执行端计划上报（单向映射 steps/cursor，不回写）；没有记录的旧任务由 `jobs::task_list` 从 `log/jobs` 链现场推导。依赖方向注释：`ledger::task`（模型/持久化）← `task_ops`（读取投影/请求编码）。
- 上下游：依赖 `std::io/path/sync::atomic`、`serde`、`rumi_core::protocol`（`Todo`/`TodoStatus` 供本模块内部用）。被 `crate::ledger`（父模块）挂载，全 crate 经 `ledger::task::*` 使用。

### `src/ledger/task/dependency.rs`（57 行）

- 读取深度：全文读取（1–57 行）。
- 职责：依赖等待判定——读前置卡快照状态，三态下前置未 done（todo/doing）一律等待（Pending），不再有「前置失败阻塞（Blocked）」细分。纯读，不改快照。
- 关键类型/函数/常量：
  - `DependencyWait`（L6）：仅 `Pending(String)`，`reason()`（L11）取出说明文案。
  - `dependency_status`（L18）：经 `inspect` 在缓存锁内取 `(status, deleted)`。
  - `dependency_wait`（L22）→ `dependency_wait_with`（L40）：遍历 `depends_on`；前置已删除或 `Done` 跳过；否则记录首个 Pending（文案「等待依赖 {id}（{status}）」）。查不到的前置直接跳过。
  - `is_dependency_wait_note`（L26）：识别 result 是否为「等待依赖 {id}（{状态}）」格式的等待说明，供 inflight 时清除旧等待文案。
- 上下游：依赖 `super::{inspect, TaskStatus}`（store/record）。被 `projection.rs` 的 `queued_dependency_projection`（读侧叠加）与 `lifecycle.rs` 的 `on_job`（清等待说明）调用。

### `src/ledger/task/events.rs`（881 行）

- 读取深度：全文读取（1–881 行）。
- 职责：工具证据（ToolEvent）的记录/读取/迁移，以及基于真实回执的完成声明门禁——模型说「已建卡/已写入」时核对是否有对应成功工具事件，聊天任务回执按账本实况生成。是「话术不是协议」原则的证据侧实现。
- 关键类型/函数/常量（按功能块）：
  - **事件模型与路径**：`ToolEvent`（L11，`job_id/action/target/result/ts`，`deny_unknown_fields`）。任务事件 `log/task/event/tool/<job_id>.jsonl`（`tool_event_path` L29）；旧平铺 `log/task/event/<job_id>.jsonl`（L33）；轮次事件 `log/t/event/<job_id>.jsonl`（`turn_tool_event_path` L43，无归属卡的执行轮不进账本）。`migrate_legacy_tool_event`（L48）：旧平铺原子改名进 `tool/`，两者并存则旧内容并到新文件前面再移除。`next_event_ts`（L70）：`AtomicU64` CAS 保证时间戳严格单调。
  - **写入**：`build_tool_event`（L84）字段约束——action 非空 ≤48 字符、target ≤96 字符、无控制符、result 必须可归类；`record_tool_event`（L120）写事件后折进任务卡：`observe_artifact_write`、事件折成 `TaskStep`（成功→Done/失败→Failed/其余→Pending）、`append_step_note`、save + `append_log("tool_event")`；`record_turn_tool_event`（L190）只写轮次目录不折卡。
  - **动作/结果词表**：`tool_event_action_known`（L216）内核已知动作词表（「待办同步」「管理任务」「写入文件」「检索代码」等 28 个）；`tool_event_action_valid`（L249）词表外允许 ASCII 字母数字标点＋中文＋空格；`ToolEventResultKind`（L265）Success/Failed/Pending；`tool_event_result_kind`（L271）识别「过」「完成」「失败」「未确认」及带耗时后缀「完成（…ms）」（可带「已分页，」「已截断，」前缀）；`is_readback`（L361，管理笔记 get / 管理任务·管理定时 show / 读取文件）、`is_write_action`（L371，写入文件/修改文件/管理笔记 write·edit）。
  - **读取与派生**：`tool_history`（L378）最近 `MAX_ACTIONS: usize = 12`（L379）条动作摘要；`read_tool_events`（L814）合并任务目录（含旧平铺兼容）与轮次目录、按 ts 排序；`tool_event_lines`（L799）交接卡自带落点用；`cron_created_tasks`（L399）/`cron_note_write_receipt`（L406）定时任务产物核对。旧 `check_not_executed`「未执行」结案门禁已随验收链路移除。
  - **完成声明门禁**：`walk_completion_clauses`（L418）按句/子句扫描，跳过代码围栏、引用行、引号内文本（`without_quoted_text` L761）、表格「示例/举例/关键词示例」列（`without_example_cells` L714，用 pulldown_cmark 解析表格）、明确来自快照的历史转述（`historical_statement` L701）；`unsupported_completion`（L617）把「已建卡/已写笔记/已设定时/已写入/已回读」声明映射到所需成功工具事件，缺证据返回声明类别（旧「已通过验收的卡豁免」已随验收链路移除）。`chat_task_report`（L470）按本轮 create/show/wait 事件生成「任务回执：本轮建卡 …（账本状态）」，附执行器回执预览（`clip_head` 1000 字）；`session_handoff_reply`（L461）。
- 上下游：依赖 `pulldown_cmark`（表格解析）、`rumi_core::protocol::now_ms`、`super::*`（store 的 save/load/owner/append_log、record、lifecycle 的 append_step_note/settle_running_events）、`crate::ledger::control`、`crate::{clip_head, log_err}`。被 `hub/jobs.rs`、`hub/dispatch`、`agent/tools/*`、`task_ops.rs`、本模块 rules/lifecycle/record 调用。

### `src/ledger/task/perf_bench.rs`（358 行）

- 读取深度：全文读取（1–358 行）。
- 职责：最短路径性能基准（`#[cfg(test)]`，环境变量 `RUMI_PERF_SHORTEST_PATH=1` 门控，正常测试不运行）。临时数据目录（`std::env::temp_dir`），不写 `~/.rumi`；归档基准只读复制真实日志。口径与《P-Rumi-架构改进评审》单卡投影基线一致：rows=4000、rounds=20。运行：`RUMI_PERF_SHORTEST_PATH=1 cargo test --locked --lib ledger::task::perf_bench -- --nocapture --test-threads=1`。
- 关键类型/函数/常量：`ROWS: usize = 4000`（L15）、`ROUNDS: usize = 20`（L16）、`TARGET = "card-00001"`（L17）；`enabled`（L19）读环境变量门控。
  - `fixture`（L25）/`seed`（L33）：4000 张卡 + 每卡一条 job 行 + 目标卡一条 follow-up error 行；每 10 张卡一张待派（todo）且依赖前卡，覆盖依赖投影路径，其余是用户暂停回 todo 的卡。`seed` 供 hub 往返基准复用。
  - `timed`（L83）：rounds 轮计时取总耗时。
  - 基准测试：`matching_paths_at_scale`（L94，匹配路径）、`single_card_chains_at_scale`（L130，单卡链）、`archive_replay_at_real_scale`（L185，归档回放）、`last_job_phase_ab_at_real_scale`（L283，末 job phase A/B）；`fixture_rows`（L273）/`perf_enabled`（L277）供外部基准复用门控与行数。
- 上下游：依赖 `super::*`、`crate::ledger`。仅测试编译；旧 `ledger_receipt.rs`（跨卡账本验收）已随验收链路整体删除，本文件为 task/ 目录新增的性能基准模块。

### `src/ledger/task/finalize.rs`（567 行，含测试）

- 读取深度：全文读取（1–567 行）。
- 职责：卡的**一次收尾判断**纯逻辑——解析模型判定、组装输入、把判定落回卡上。异步推理调用与续派由 Hub（`hub/jobs.rs`）负责。见 P-Rumi-任务机制极简化设计。
- 关键类型/函数/常量：
  - `FORCE_CLOSE_AFTER: u32 = 4`（L20）：连续判未完成达此次数强制收尾。
  - `FinalizeVerdict{done,gaps,owner_gaps}`（L24–32）：gaps＝执行器工作类差距（续派为 TODO），owner_gaps＝提出人决策／环境部署类差距（落 todo＋owner_decision 待拍板，不混进 gaps 空转）。`system_prompt()`（L39）：对照目标做**实质完成判断、不做证据审计**；`status=no_change` 的 reason/evidence 理由成立即接受，不逐条索要文件:行/测试名/命令输出、不因依据格式不全判 gap；基线以 `self_check.baseline_passed` 实测为准、不采信历史报告测试总数；`requirement_updates`＋实测 self_check 显式覆盖 goal 里的过期数字与旧门禁；机制类卡代码落 origin/main 即交付完成，部署核验归提出人；只输出严格 JSON `{"done":bool,"gaps":[...],"owner_gaps":[...]}`（完成时两数组皆空）。旧「你要独立复核…依据不足就判 gap」口径已删（注释 L34–38 明写）。
  - `build_input(rec)`（L58）：组装目标/原始请求/追加要求/TODO 清单（每条含 `no_change` 登记）/当前 result/`self_check` 结构化字段。
  - `parse_verdict(text)`（L90）：容忍代码围栏与前后杂讯（取首个 `{` 到末个 `}`），缺布尔 done 视无效返回 None，gaps 去空白/空条/去重。
  - `apply_verdict(rec,verdict)->bool`（L135，true＝已收尾停止续派）：done→Done＋「收尾：已完成。」、failures 清零、**清 `owner_decision`**；有 gaps→failures+1，未达阈值转新 TODO（Pending）回 doing、重算 cursor（跳过 Done|Skipped|NoChange）；达 `FORCE_CLOSE_AFTER` 时——`delivery_declares_no_change(rec)` 为真则**收敛到待提出人拍板**（Todo＋「待提出人拍板（结案或继续）」＋剩余差距，并落**可机读标记 `owner_decision: OwnerDecision{reason,gaps,default:"close",raised_ms}`**，返回 true 停止续派），否则强制 Done＋「连续 4 次判未完成，强制收尾」、清 `owner_decision`。
- 上下游：依赖 `super::record::{OwnerDecision,TaskRecord,TaskStatus}`、`super::delivery_declares_no_change`、`rumi_core::protocol::{StepStatus,TaskStep,now_ms}`。被 `hub/jobs.rs`（finish_finalize）调用。
- 测试：done 结案/gaps 转 TODO/第 4 次强制收尾/空 gaps 兜底/解析围栏与缺 done；`no_change_loop_converges_to_owner_pending`（无事可做回环收敛 todo，并断言 `owner_decision.default=="close"`/gaps/reason/raised_ms）、`work_loop_without_no_change_still_force_closes`（普通回环仍强制 done）、`done_verdict_clears_owner_decision`（判 done 清标记）、`build_input_carries_no_change_and_self_check`。

### `src/ledger/task/lifecycle.rs`（535 行）

- 读取深度：全文读取（1–535 行）。
- 职责：把执行事件（job phase/结果）与计划上报写进任务卡——建卡或续卡、折叠工具事件、记录交付回执与提交/自验、写侧状态投影归一，是任务卡状态机的写入口；并给出收尾判断的触发前置谓词。
- 关键类型/函数/常量（按功能块）：
  - **步骤/事件维护**：`append_progress_event`（L36）进展折成 Running 事件（同 job 同题同文去重）；`settle_step_endings`（L63）终态时补 ended_ms（NoChange 视同已了结）；`settle_unended_steps`（L80）。
  - **进展**：`on_progress`（L86）按 job 归属找卡，写步骤注记＋进展事件，save + `append_log("progress")`。
  - **写侧投影**：`source_of`（L110）按 submission_id/kind 判来源；`written_status`（L124）落盘前归一——已结案且非未完成 phase 保持 done、有 pending 待决回 todo，其余沿用卡上三态。读侧统一读快照不再重算。
  - **收尾触发谓词**：`todos_all_checked`（L137，Done|Skipped|NoChange 全了结，零步骤平凡全勾）、`delivery_declares_no_change`（L149，`self_check.no_change` 存在即真，**不要求依据充分**——依据不足正是交裁判判 gap 的情形）、`finalize_ready`（L158＝二者或）。
  - **job 落卡**：`on_job`（L163）：归属解析（job 索引→parent 链→沿 `log/jobs` 找 root 补建）；kind 为空的普通对话不建卡；新卡从 `JobEvent` 生成；折叠工具事件重排重编号；记录交付（`delivery_result/delivery_job/delivery_dispatch_id`）；`apply_commit_receipt_from_result`（L317）＋`apply_self_check_from_result`（L318）提取提交回执与交付前自验；**收工 TODO 写回**：回执 `self_check.todos` 非空时经 `apply_receipt_todos`（rules.rs L449）按 n/title 更新已有步骤（completed/skipped 须带摘要、no_change 须依据充分，否则保持原状交裁判判 gap），有变更则重算 cursor（命令式执行器无计划上报工具时的写回通道）；用户暂停/已结案卡的迟到失败不改结论；最后 `written_status` 归一、`task_fold::fold`（L375）折写（已了结步骤移进 result 清单）、save、`append_log("phase:…")`（L396）。job 终态 Done 卡停 doing 等收尾判断（无验收门禁/补验回环/结案确认）。
  - **计划上报**：`on_plan_update`（L401）：meta 合并 goal/scope_note/no_go（L411）；items 经 `steps_from_plan`（L428）映射（保留已了结步骤除非 redo、NoChange 依据不足降级 Pending），计划变更写 `plan_change`（L456），非空计划置 `TaskKind::Planned`（L459），保留完成写 `keep_done`（L488）。
  - **失联文案与孤儿**：`ORPHAN_NOTE = "hub 重启后停在 doing，可重派或人工处理"`（L500）、`DISCONNECT_NOTE = "客户端断线，停在 doing，可重派"`（L502）、`EXECUTION_LOST_NOTE = "执行端重启/断线，进程已不在，停在 doing"`（L504）；`pause_orphan`（L508）hub 内存已无的任务视图标注释。旧 `mark_paused_with_reason` 已移除，失联去向统一走 `hub/jobs.rs::settle_lost_task`。
- 上下游：依赖 `super::*`（store/record/events/rules/dependency）、`crate::ledger`（query/root/control/task_fold/step_summary/is_unfinished_task_phase）、`rumi_core::protocol::{now_ms,STOPPED}`。被 `hub/jobs.rs`（archive_card/on_job/maybe_finalize）、`hub/dispatch`、`client/execution.rs`（计划上报）、`ledger/run.rs` 调用。

### `src/ledger/task/projection.rs`（876 行）

- 读取深度：全文读取（1–876 行；含 L226–530 内嵌测试模块）。
- 职责：任务板与详情的读侧视图——一律回读快照（写侧投影），叠加依赖等待，补上无记录的旧对话行；列表压缩长文本，单卡读取按盘上时间戳即时回读。
- 关键类型/函数/常量（按功能块）：
  - **步骤展示**：`display_steps`（L8）无计划步骤且未折写时回落事件窗口；`LIST_STEP_SUMMARY_CHARS: usize = 240`（L18）、`LIST_STEP_TITLE_CHARS: usize = 120`（L19）；`list_steps`（L21）列表/推送用截断版。
  - **记录列表**：`merge_sources`（L36）递归收集 merged_from；`list`（L53）/`project_list`（L57）全部未删除记录＋依赖投影；`list_open`（L65）过滤 closed_off/is_closed；`projected`（L77）/`projected_if`（L81）单卡按 `load_current`（盘上时间戳）回读，外部进程落终态后同进程 show 立刻可见，只读不回灌缓存。
  - **依赖投影**：`project_dependency`（L99）/`queued_dependency_projection`（L108）：仅 Todo 且有依赖时叠加——前置未 done 一律保持 Todo，result 写明「等待依赖 {id}（{状态}）」；旧 Blocked→Paused＋`dependency_blocked` 细分已随三态收敛移除。`legacy_row_status`（L123）无记录旧行经 `TaskStatus::from_phase` 归一到三态显示。
  - **任务板视图**：`view`（L138）/`view_one`（L148）/`paused_recovery_views`（L166）/`dependencies_visible`（L174）/`view_with_deleted`（L212，软删卡按记录补进变更动作查找）；`view_deleted`（L536）最近删除列表；`task_from_record`（L544）记录→线协议 `Task`（result 截 2000 字、title 截 200 字、`delivery_preview` L600 有交付即带预览截 4000 字）。
  - **核心组装** `view_in_repo_recs`（L618–876）：记录按 id 建键；job 行经归属索引换任务 id 后 `fresh_record` 刷新；有记录的卡自成控制边界（parent 清空、kind=managed_task）；cleared 只隐藏无记录旧对话；`ledger::task_list` 建链后剔除 deleted/merged；逐卡覆盖快照字段（状态直接取 `rec.status`/`display_status`，job_id 取最新 job 行），依赖等待再叠加（前置未 done 停 todo 写明等待）；无记录的 queued/inflight 普通派发补 `[WIP]` 行（title 截 600 字）；按 updated_ms 倒序、同时间 id 升序排序。
  - **内嵌测试**（L226–530，6 个）：派单快照不被过期 job 行推翻、列表/单卡读快照不按 job 行重算折写、列表截断旧事件文本（120/240）、单卡投影只建目标卡且取最新 job、旧 Paused 快照读成 todo 且忽略 error 行、跨卡 job 不影响本卡状态。
- 上下游：依赖 `super::*`（store 的 snapshots/matching/all/load_current/owner、record、dependency）、`crate::ledger`（query/task_list/root/context/cache/control）、`rumi_core::protocol::{Task, Scope, STOPPED}`。被 `task_ops.rs`、`agent/tools/task_read*`、`client/tui/tasks.rs`、`hub`（列表推送/恢复）调用。

### `src/ledger/task/record.rs`（732 行）

- 读取深度：全文读取（1–732 行）。
- 职责：任务卡的持久化模型与不变量——`TaskStatus` 三态状态机（执行结束 vs 任务结案）、`TaskRecord` 全部字段、交付/自验/收口的派生判定、提交与自验回执解析、旧数据幂等迁移。
- 关键类型/函数/常量（按功能块）：
  - **常量**：`RETIRED_ADAPTER`（L7）、`MISSING_ASSIGNEE`（L10）、`AUTO_PRIORITY: i32 = i32::MIN`（L95，线协议优先级哨兵）、`CRON_SUBMISSION = "cron:"`（L174）、`AUDIT_SUBMISSION = "audit:"`（L175）、`AUTO_ARCHIVED = "auto/done"`（L518）、`AUTO_CANCELLED = "auto/cancelled"`（L521，仅供迁移识别）。
  - **状态机**：`TaskStatus`（L33）三态 Todo(默认)/Doing/Done（d228bbc8 由旧 8 态收敛）。`from_name`（L46）、`all() -> [Self; 3]`（L57）、`is_closed`（L62＝Done）、`is_execution_terminal`（L67＝Done）、`as_str`（L71）、`from_phase`（L81，job 阶段→状态：done/accepted→Done、running/inflight/continue/handoff→Doing、error+"断线取消"→Doing、queued/planned/blocked/paused/failed/not_executed/cancelled→Todo）。旧名经 serde alias 与 `legacy_status_mapped`（L645）/`migrate_status_value`（L667）幂等迁移。
  - **来源与链接**：`TaskKind`（L153，Simple/Planned）、`SourceKind`（L161）、`cron_of`（L178）、`audit_submission`（L40）；`detect_url_links`（L97）、`auto_register_external_links`（L142）。外链归一＋去重原语在 spill.rs。
  - **卡结构**：`TaskSource`（L199）、`RequirementUpdate`（L207）、`PendingContinuation`（L214）、`TaskRecord`（L235：goal/original_request/requirement_updates、pending、`historical_fields`（serde flatten 保留执行器业务键）、dispatch_spec/dispatch_id/delivery_dispatch_id/delivery_job/delivery_result、commit_sha/files/message、**`self_check: Option<DeliverySelfCheck>`（L290）**、finalize_failures、**`owner_decision: Option<OwnerDecision>`（待提出人拍板标记）**、merged_from、steps/events/events_archived/cursor、jobs、pause_req/deleted/archived/auto_closed、created_ms/updated_ms）。旧验收/补验字段（owner_closed/verification_repair_*/needs_orchestrator/dependency_blocked 等）已移除，存量卡经迁移清理。
  - **派生判定**：`has_retired_adapter`（L334）、`has_delivery`（L341）、`receipt_ref`（L345）、`current_delivery_result`（L354）、`delivery_state`（L358，JSON 含 receipt/delivery/**self_check**（L360）/**owner_decision**/completion）、`delivery_label`（L375，none/awaiting/delivered）、`observe_artifact_write`（L385）、`active_step_n`（L526）。
  - **提交回执与交付前自验**：`parse_commit_receipt`（L457，`RUMI_COMMIT ` 标记行，sha 7–40 位 hex、files 非空）、`apply_commit_receipt_from_result`（L483）；`DeliverySelfCheck{tests_passed,baseline_passed,diff_note,artifacts,commit,command,no_change,todos}`（L435，**`todos: Vec<Todo>` 为收工 TODO 写回通道**，serde 默认空、空则不序列化）、`parse_self_check`（L491，`RUMI_SELFCHECK ` 标记 JSON，字段 trim，no_change 即便依据不足也保留交裁判判 gap，todos 各项 summary/no_change trim）、`apply_self_check_from_result`（L520，**每轮回执覆盖**，无标记则清空上一轮声明）。
  - **待提出人拍板标记**：`OwnerDecision{reason,gaps,default:"close",raised_ms}`（收尾收敛时落卡，可机读）：提出人 stop＝结案（close，默认）、start/resume/改派/追加要求＝继续（continue）；见 control.rs 与 finalize.rs。
  - **收口与迁移**：`auto_closed`（L561）/`archive_moved`（L566）/`closed_off`（L572）；`done_no_work_left`（L578，Done＋步骤全 Done|Skipped|NoChange）、`should_auto_close`（L589＝Done 且没活干；todo/doing 不收口）、`sync_auto_archive`（L597，保存路径按条件置/撤 auto_closed）；`migrate_legacy`（L619，auto/* 标记搬进 auto_closed、清 retired 内核键，执行器业务键不动）、`parse_saved`（L632）；`JobEvent`（L716，hub 留档时的一次 job 快照，lifecycle 的输入）。
- 上下游：依赖 `super::*`、`crate::ledger`（filing/control）、`rumi_core::protocol`（TaskReceiptRef/TaskDispatchSpec/TaskExternalLink/NoChangeNote/device_agent_parts）。被本模块全部文件及 `ledger::{cache,control,filing,run}`、`hub`、`task_ops`、`agent/tools` 广泛使用。

### `src/ledger/task/rules.rs`（555 行）

- 读取深度：全文读取（1–555 行）。
- 职责：需求合并、计划映射与建卡校验的单一实现处。极简化后**不再含逐项验收门禁/完成判据/结案确认**（`completion_gate_error`/`acceptance_error`/`raise_closure_confirmation`/`apply_receipt_verification` 等已随 d228bbc8 移除，完成与否改由 finalize.rs 一次收尾判断决定）。
- 关键类型/函数/常量（按功能块）：
  - **口径与建卡校验**：`normalize_check`（L14）忽略全半角/空白/尾部标点；`validate_dispatch_spec`（L45）拒 retired executor、四坐标占位值（待定/最新/tbd 等）与 input.version=HEAD。
  - **需求合并**：`GOAL_MAX_BYTES = 16KB`（L73）；`merge_requirement`（L81）续派追加「新增要求（来源 …）」、超 16KB 拒收、**已结案 Done 卡打回 Todo 并清零 finalize_failures**（新要求要重新执行与收尾判断）、**清 `owner_decision`**（追加要求＝继续）；`record_requirement`（L127）纯补充不动 goal；`seed_requirement`（L150）塞种子。
  - **相似与计划**：`similar_request`（L164）整词/单字单元＋子串＋编辑距离＋双字覆盖率；`STEP_OVERLAP_THRESHOLD = 0.5`（L245）、`step_overlap`（L252）；`step_status`（L271）TodoStatus→StepStatus（含 NoChange→NoChange）；`settle_previous_running_steps`（L282）；`steps_from_plan`（L313）按序号/标题对齐旧步骤、保留起止时间与已了结（Done|NoChange，除非 redo）、无摘要的 done 降级 Pending、**NoChange 依据不足（`is_substantiated` 假）降级 Pending**、沿用有效 no_change 登记，返回 (steps, cursor, kept)；**`apply_receipt_todos`（L449，收工回执写回）按 n（给了 n 只按 n）/title 匹配已有步骤，只更新状态/摘要/no_change，不新建不删除、已了结不回退（除非 redo），completed/skipped 须带摘要、no_change 须依据充分（可沿用已登记的），依据不足保持原状交裁判判 gap**；`validate_plan_items`（L525）≤32 步、ID 唯一、标题/摘要长度、同时只允许一步 InProgress。
- 上下游：依赖 `super::*`、`crate::ledger`（context）、`rumi_core::protocol`（PlanMeta/Todo/TodoStatus/StepStatus/NoChangeNote）。被 `lifecycle.rs`（on_plan_update）、`agent/tools/task.rs`（create）、`hub/dispatch`、`task_ops.rs` 调用。

### `src/ledger/task/spill.rs`（259 行）

- 读取深度：全文读取（1–259 行；P1 抽离新建文件，内容自 store.rs/record.rs 原样搬移＋调用点改写）。
- 职责：侧车压缩/裁剪与链接维护策略的单一实现处（P1 自 store.rs 抽离）——事件侧车裁剪、外链归一＋去重合并、笔记链接重写；存储原语（锁/原子读写）留在 store.rs，本模块调用它们完成落盘。纯结构重构：账本格式、侧车布局与回放行为不变。
- 关键类型/函数/常量（按功能块）：
  - **侧车裁剪**：`CARD_LIMIT_BYTES: usize = 48 * 1024`（L16，单卡落盘上限 48KB）、`EVENTS_MIN_KEEP: usize = 3`（L18，窗口最少保留 3 条）；`spill_events`（L42，pub(super)，store::save_snapshot 落盘前回调）超限时把最早整条事件移进侧车（预算＝上限−正文−512，单条宽度＝pretty 长度+16；移出的 Running 收成 Done、ended_ms 补 started_ms；只移动不删，`events_archived` 计数；侧车写失败保持原样）。
  - **侧车布局与读写**：侧车 `log/task/event/sidecar/<id>.json`（`event_sidecar` L21/`sidecar_dir` L25），旧平铺 `event/<id>.json`（`legacy_sidecar_path` L29）读兼容；`migrate_legacy_sidecar`（L107）旧平铺搬进 `sidecar/`，两者并存（混版窗口）旧内容并到新文件前面再移除旧文件；`write_sidecar`（L130，先搬迁再追加，tmp+rename 原子写）；`archived_events`（L143，已移出的早期事件按原顺序读回，展示层接在卡内窗口之前）。
  - **外链去重**：`maybe_push_external_link`（L152，自 record.rs 移入；kind 小写、字段 trim，kind/ref/open 任一为空拒收，四字段全同复用已有项）、`merge_external_links`（L177，store::save 回调：盘上旧链接是历史事实沿用，带来的归一去重后追加）、`add_external_link`（L188，卡锁→读当前快照→去重追加→save_locked）。
  - **笔记链接重写**：`note_stem`（L205，剥 `.md` 后缀）；`rewrite_note_links`（L214）笔记改名/合并后逐卡持锁改 `kind=note` 链接（保留 .md 写法、label 同步替换；先无锁扫候选，一次只持一把卡锁，读不到/写不进跳过不打断改名）。
- 上下游：依赖 `super::store`（dir/safe/snapshot_lock/save_locked/load_current/all_disk）、`super::*`（TaskRecord/TaskStep/StepStatus/Serialize）、`rumi_core::protocol::{TaskExternalLink, now_ms}`、`crate::log_err`。被 `store.rs`（spill_events/merge_external_links）、`record.rs`（maybe_push_external_link，经 mod re-export）、`hub/prune.rs`（sidecar_dir/migrate_legacy_sidecar）、`hub/dispatch.rs`/`task_ops.rs`（add_external_link）、`agent/tools/note.rs`（rewrite_note_links）、`client/tui/tasks.rs`（archived_events）调用。

### `src/ledger/task/store.rs`（568 行）

- 读取深度：全文读取（1–568 行）。
- 职责：任务快照与索引的持久化——每卡 flock、落盘不变量校验、原子写（tmp+rename）、缓存/通知联动、job 归属索引与卡变更 watch。侧车压缩/裁剪与链接维护策略已移入 `spill.rs`（P1），本文件只保留存储原语，落盘前回调 `spill::spill_events`/`spill::merge_external_links`。
- 关键类型/函数/常量（按功能块）：
  - **路径与锁**：`dir`（L12）＝`log/task`；`safe`（L16）id 非空 ≤128 字节、ASCII 字母数字加 `-_.`、不以 `.` 开头；`cron_input`（L25）定时侧严格读（损坏即报错，不静默）；`snapshot_lock`（L44，pub(super)，spill 亦用）每卡 `<id>.lock` flock，注释规定锁序：卡锁→（短暂叶级）缓存锁/SUBSCRIBERS/WAITERS，同线程不得嵌套两把卡锁，持锁内核走 `save_locked`。
  - **写路径**：`save`（L59）取卡锁后与盘上/缓存旧快照合并（filing、historical_fields；外链经 `spill::merge_external_links` 并入）——过期 Hub 快照不得撤销 CLI 修正；`save_locked`（L76，pub(super)，spill 亦用）补 created_ms、`check_invariants`（L94）：卡号合法、创建时间非零、**`no_change` 步骤须理由＋依据均非空**（与计划/回执入口的降级口径一致，堵住绕过入口直接落盘的写路径；违规报错不静默改写。旧「已交付末行与 NotExecuted/Planned 矛盾拒落盘」校验已随验收链路移除；`last_job_phase_scan` L124 尾部倒扫仅测试用）；`save_snapshot`（L196）filing prepare/append、normalize steps、`spill::spill_events`、`sync_auto_archive`、pretty JSON tmp+rename、`crate::notify::saved`、`ledger::cache::saved`，状态或 dispatch_id 变化时 `notify_watchers`。
  - **读路径与排序**：`load`（L238）→`inspect`（L243，缓存锁内投影，不得再调账本）；`load_current`（L253）按盘上时间戳取新鲜快照；`load_disk`（L261）损坏记 `log_err` 当没有；`by_recent_update`（L275）updated_ms 倒序、同时间 id 升序；`snapshots`（L279）/`matching`（L285）/`all`（L321）/`all_disk`（L325）；`retention_ids`（L305）产物/job 行保留集合——快照仍在原处（含软删/自动收口）即保留，唯一回收路径是归档搬走（archive_moved）；`snapshot_stamp`（L229）。
  - **过程日志与索引**：`append_log`（L351）`<id>.log` JSONL 追加 `{ts,event,step,job_id,note}`；`reject_plan`（L378）计划写入失败留痕；`read_log`（L398）/`read_log_text`（L406）；`owner`（L410）读 `log/task/job/<job_id>`（缓存优先）；`link`（L422）写归属索引并同步缓存。
  - **变更订阅**：`WAITERS`（全局 OnceLock<Mutex<注册表>>，L442）＋`TaskChanges`（L444；`subscribe` L451 引用计数、`changed` L469 tokio watch await、Drop L477 减计数清理）；`notify_watchers`（L492）。
- 上下游：依赖 `tokio::sync::watch`、`super::*`、`super::spill`（spill_events/merge_external_links）、`crate::ledger`（cache/filing/step_summary）、`crate::notify`、`crate::agent::archive`（job_log 解析）、`rumi_core::protocol::{TaskReceiptRef, now_ms}`。被本模块全部文件与 `ledger::{cache,control,run,archive_clean}`、`hub`、`task_ops`（TaskChanges 等卡变更）使用；存储原语（dir/safe/snapshot_lock/save_locked/load_current/all_disk）供 `spill.rs` 调用。旧 `note_receipt_review`（回执评审写 Paused 卡）已随验收链路移除。

### `src/ledger/task/tests.rs`（1385 行）

- 读取深度：全文读取（1–1385 行）；40 个 `#[test]`，行号经 grep 复核。
- 职责：任务账本回归测试，全部用临时数据目录（`std::env::temp_dir`），不碰真实 `~/.rumi`。按测试行为分组概述：
  - **旧数据兼容与迁移**（L6–138）：checkpoint 旧形态往返、retired dispatch 字段（store_session）可读不可写、4 个 retired 内核键被清而执行器业务键（aide_sessions/workflow_id）保留、auto/done·auto/cancelled 标记迁移不改可见性、归档路径不被误判。
  - **需求合并**（`requirement_merge_tests` L141）：追问以「新增要求（来源 …）」落卡正文、原目标不动、同文重复提交幂等、跨来源按空白归一去重。
  - **完成声明门禁**（`completion_claim_guard_tests` L259）：引号例句/问句/快照转述不算声明、表格「示例」列豁免但结果列仍核对、缺工具证据的完成声明被挡。
  - **控制动作与待拍板**（L361–465）：start 重新入队并清零 finalize_failures、待拍板卡 stop＝结案到 Done、待拍板卡 start＝继续（清 owner_decision）。
  - **job 相位三态**（`job_phase_three_state_tests` L468）：job 终态 Done 卡停 doing 等收尾、失败/未执行回 todo、旧相位名归一。
  - **计划落卡**（`plan_lands_steps_tests` L575）：任务 lane 的 Plan 上报写进 steps/cursor/kind=Planned。
  - **NoChange 协议**（`no_change_protocol_tests` L629）：no_change 依据充分才算成立、依据不足降级 Pending、收工回执 todos 写回（apply_receipt_todos）按 n/title 匹配只更新不新建、已了结不回退。
  - **保存不变量**（L1028、L1048、L1072）：补 created_ms、拒非法 id（空/`../evil`/`a/b`）、三态卡与已交付 job 行并存可落盘、`no_change` 步骤缺理由/依据拒落盘。
  - **目录迁移与链接**（L1119–1198、L1253–1368）：工具事件/侧车搬进类型目录并合并混版残留（旧内容在前）、轮次事件不进账本读侧按时间合并、save 过期快照合并不丢外链历史不重复（kind/ref 归一去重）、笔记改名只改匹配的 note 链接、旧 `"blocked"` 状态迁移成 todo 且仍可读。
  - **P1 侧车策略兼容**（L1151–1234，spill.rs 抽离回归）：超卡事件整条进侧车且「侧车＋窗口」回放与溢出前逐字节一致、窗口 ≤3 条即使超限也不溢出。
- 上下游：依赖 `super::*` 全部转口、`rumi_core::protocol`（TaskStep/Todo/StepStatus）、`crate::ledger::control`（resume_prompt/record）；仅测试编译（`#[cfg(test)]`）。旧验收回环/交付收口/单一完成判据等测试模块已随验收链路移除。

## 本组要点 · 06b（供主文档）

> 现状口径：`d228bbc8`「任务卡机制极简化」把旧 8 态＋逐项验收门禁＋结案确认收敛为**三态＋TODO＋一次收尾判断**，旧的 `completion_gate_error`/`raise_closure_confirmation`/`owner_closed`/`verify_task`/`ensure_independent_verify_allowed` 等验收链路已整体移除。本册全部分册已按现行代码全量对账（task 1a2843f6fee-1f0）。

- **TaskStatus 状态机：执行结束 ≠ 任务结案。** 三态（record.rs L33）：todo（默认）/doing/done。旧名经 serde alias 幂等迁移：queued/planned/blocked/paused/failed/not_executed/cancelled→todo，running/inflight→doing，accepted→done（`from_name` L46、`from_phase` L81）。`is_closed`（L62）与 `is_execution_terminal`（L67）均＝Done。job 终态 Done 只表示本轮执行结束，卡仍停 doing 等独立收尾判断，不直接结案；失败/未执行的卡回 todo 仍待处理。
- **TODO 勾选协议：「无需改动」是一等状态。** `StepStatus`（protocol.rs）含 Pending/Running/Done/Skipped/NoChange。执行器收工对每条 TODO 二选一写回账本：勾选完成（done＋摘要），或登记 `no_change`（`NoChangeNote{reason,evidence}`，二者 trim 后均非空才算依据成立，`is_substantiated`）。写回有两条通道：有计划上报工具的执行器走 `on_plan_update`→`steps_from_plan`（rules.rs L313）；**命令式执行器（无计划上报工具，如 copilot headless）走回执 `RUMI_SELFCHECK.todos` 字段→`apply_receipt_todos`（rules.rs），按 n/title 匹配已有步骤只更新状态/摘要/no_change，不新建不删除**。两条通道同口径：保留已了结步骤（Done|NoChange，除非 redo）、沿用有效 no_change 登记，依据不足的 NoChange 降级回 Pending；`todos_all_checked`（lifecycle.rs L137）把 Done|Skipped|NoChange 都算全了结（零步骤平凡全勾）。区分「没做」（Pending）与「做了、判断不需要改」（NoChange）。
- **一次收尾判断（finalize.rs）。** 执行器 job 终态 Done 后 Hub 发起一次独立推理（不复用勾选步骤那次输出），对照目标判完成，模型只回 `{"done":bool,"gaps":[...],"owner_gaps":[...]}`。触发门 `finalize_ready`（lifecycle.rs L158）＝`todos_all_checked || delivery_declares_no_change`：TODO 全勾、或执行器结构化声明无事可做（`self_check.no_change`，只看声明是否存在、不要求依据充分）都能发起，不再以全勾为唯一硬前置。`apply_verdict`：done→结案 Done（清 `owner_decision`）；有 gaps→转成新 TODO 回 doing 续派（不算失败）；连续第 `FORCE_CLOSE_AFTER=4` 次仍判未完成→强制收尾，其中执行器连续声明无事可做者**收敛到待提出人拍板**（todo＋note「待提出人拍板（结案或继续）」＋**可机读标记 `owner_decision: OwnerDecision{reason,gaps,default:"close",raised_ms}`**，停止自动续派、不静默停 doing），其余强制 done。裁判对 no_change 只做实质完成判断：理由成立即接受，不逐条索要文件:行/测试名/命令输出，也不因依据格式不全判 gap（不做证据审计）。
- **待提出人拍板的入口（control.rs / jobs.rs / rules.rs）。** 收敛标记 `owner_decision` 可机读（`delivery_state` 暴露），提出人据此拍板：**stop＝结案（close，默认）**——`control::record` 见 `owner_decision` 置 Done＋「提出人拍板结案（close）」并清标记；**start/resume＝继续（continue）**——清标记、清零 finalize_failures、回 todo；**改派（jobs.rs reassign）/追加要求（rules.rs merge_requirement）＝继续**——同样清标记。结案后 `archive_clean::eligible` 按非删除 Done 卡可选归档。
- **交付前自验（结构化字段）。** 执行器交付回执带 `RUMI_SELFCHECK` 标记 JSON，`parse_self_check`/`apply_self_check_from_result`（record.rs L491/L520）解析成 `DeliverySelfCheck{tests_passed,baseline_passed,diff_note,artifacts,commit,command,no_change,todos}`（L435），每轮回执覆盖（清上一轮声明，避免陈旧 no_change 带到做了新改动的一轮）。基线以实测 `baseline_passed` 为准（git stash 等等价实测），收尾裁判据此做实质完成判断（不做证据审计），不采信历史报告里的测试总数。`todos` 字段兼作命令式执行器的收工 TODO 写回通道（见上「TODO 勾选协议」）。`delivery_state`（L358）暴露 self_check 与 owner_decision 供读侧。
- **生命周期与写侧投影。** `on_job`（lifecycle.rs L163）是唯一 job→卡写入口：归属沿 `log/task/job/<job_id>` 索引与 parent 链解析；记录交付回执、`apply_commit_receipt_from_result`＋`apply_self_check_from_result` 提取提交与自验；`written_status`（L124）落盘前归一（已结案保持 done、有 pending 待决回 todo），读侧（projection.rs）一律回读快照、不再按 `log/jobs` 重算。job 终态 Done 卡停 doing 等收尾判断；无验收门禁/补验回环/结案确认（已移除，改由一次收尾判断收口）。
- **读写排序与读侧投影。** 排序统一 updated_ms 倒序、同时间 id 升序（store.rs `by_recent_update`；projection.rs 视图同口径）。单卡 `projected` 按盘上时间戳即时回读；列表步骤截断 title 120 / summary 240 字符（projection.rs L18–19）；依赖等待保持 todo 并在 result 写明「等待依赖 {id}（{状态}）」（旧 `dependency_blocked` 展示层 blocked 标记已移除）。
- **落盘与容量。** 每卡 flock（`<id>.lock`）→不变量校验→pretty JSON tmp+rename；单卡上限 `CARD_LIMIT_BYTES = 48 * 1024`（spill.rs L16），超限最早事件整条移侧车（最少留 `EVENTS_MIN_KEEP = 3` 条，spill.rs L18），`events_archived` 计数、读时拼回不丢。落盘路径：快照 `log/task/<id>.json`、过程 `log/task/<id>.log`（JSONL）、归属 `log/task/job/<job_id>`、任务工具事件 `log/task/event/tool/<job_id>.jsonl`、事件侧车 `log/task/event/sidecar/<id>.json`、轮次工具事件 `log/t/event/<job_id>.jsonl`；旧平铺位置读写均兼容并自动搬迁合并。
- **依赖与规则校验。** 前置 Done/已删除跳过；前置未了结使依赖卡停 todo 等待（result 写明等待哪张卡）。建卡尺寸：目标硬上限 `GOAL_MAX_BYTES = 16KB`（rules.rs L73）；计划 ≤32 步、同时仅一步 InProgress（`validate_plan_items` L525）；步骤重合阈值 `STEP_OVERLAP_THRESHOLD = 0.5`（L245）。优先级只作调度权重，不分档位；`AUTO_PRIORITY = i32::MIN` 哨兵仍用于默认值。
- **收口与保留。** 自动收口 `auto_closed`：`should_auto_close`（record.rs L589）＝Done 且 `done_no_work_left`（L578，步骤全 Done|Skipped|NoChange）；todo/doing 仍要人看，一律不收口。归档搬走 `archive_moved` 正交于软删 `deleted`；`retention_ids`：快照仍在原处（含软删/收口）其 job 行与产物一律保留，唯一回收路径是归档清理搬走文件。
