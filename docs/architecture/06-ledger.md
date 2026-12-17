# 06 · 任务账本（ledger 与 ledger/task）

本册覆盖任务账本全部 21 个文件：`src/ledger/` 基础设施（缓存/控制/归档/计划/运行记录）与 `src/ledger/task/` 任务卡账本（状态机/生命周期/投影/规则/侧车策略/测试）。
本组覆盖 `src/ledger/` 下任务卡子系统（`task/`）之外的 10 个基础设施文件：模块入口、执行批次归档（`log/jobs`）的写入/折叠/查询、Hub 与 TUI 的读缓存、TODO 快照（`log/plan`）、任务上下文渲染与字节度量、控制动作（暂停/停止/启动/续跑/删除）的纯判定与落盘、长卡收尾三段式折写、步骤摘要归一化、PARA 归档元数据，以及内置「每日归档清理」的数据流程。它们共同支撑「只写一本账」：任务卡快照（`log/task/<id>.json`）是当前状态权威，`log/jobs` 是执行历史，`hist.json` 只是旧会话镜像；缓存只是加速读，不是第二套状态机。

### `src/ledger/mod.rs`（28 行）
- 读取深度：全文读取（1–28 行）。
- 职责：账本模块入口与文档注释。声明子模块并 re-export 缓存、计划、执行批次查询的公共 API；模块头注释明确单账本边界——`hist.json` 只留最近会话，`log/jobs` 一行一条快照是执行历史，`log/task` 是任务快照不是第三套执行历史，实时调度在 `src/hub/jobs.rs`。
- 关键类型/函数/常量：
  - 子模块声明（L11–20）：`pub mod archive_clean / context / control / filing / step_summary / task / task_fold`；私有 `mod cache / plan / run`。
  - re-export（L22–27）：`pub(crate) use cache::{enable as enable_cache, enable_with_history, HistoryReplay, TuiJobsCache}`；`plan::{load_plan, save_plan}`；`run::{find, format_ts, is_live_phase, is_unfinished_task_phase, job_results, job_root_sender, local_day, pending_tasks, phase_name, root, task_list, Found}`；`pub use run::{persist_meta, query, JobQuery, JobRecord}`。
- 上下游：聚合本目录全部子模块；被 `crate::ledger::*` 的所有调用方使用（hub、cli、client/tui、agent/tools 等）。

### `src/ledger/archive_clean.rs`（443 行）
- 读取深度：全文读取（1–443 行，含 L410–443 测试）。
- 职责：内置定时任务「每日归档清理+分析+PR」的数据部分：选清单 → 归档（复制 + sha256 索引 + 回读校验）→ 校验通过才移除。只选终态且已验收（或无需验收）的任务；共享日志（`log/jobs`、`log/chat`）只摘录不改，移除只删任务自己的 `t/`、`out/`、`task/` 文件并把记录标 `deleted + archived`。
- 关键类型/函数/常量：
  - 常量：`BUILTIN_ID: &str = "c-daily-archive"`（L16）；`DEFAULT_LIMIT: usize = 10`（L17）；`date_of` 时区偏移兜底 `unwrap_or(480)` 分钟（L404）；标题脱敏前截断 `clip_head(&rec.title, 80)`（L168）。
  - 类型：`FileEntry`（L21，src/dst/sha256/bytes/excerpt）、`Entry`（L34，任务条目含 jobs 与 files）、`Plan`（L46，entries + skipped 原因计数 + anomaly）。
  - 选择与判定：`last_phases`（L59，扫 `log/jobs` 取每个 job 最后 phase）、`eligible`（L73，终态且 Done 卡最后 phase 须为 `accepted`，`owner_closed` 豁免）、`own_files`（L97，`task/<id>.json|.log|.filing.jsonl|.lock` + `t/<ts>-<job>` + `out/<ts>-<job>-<n>`）、`plan`（L145，按 updated_ms 升序取最久 limit 条，只读）。
  - 归档与移除：`archive`（L204，复制到 `log/archive/<date>/<id>/`，文件名 `/`→`__`，写 `index.json`（tmp+rename），`jobs`/`chat` 摘录为 `<id>/jobs.excerpt`，最后 `verify`）、`load_index`（L259）、`verify`（L266，副本 sha256 与索引一致、未移除源文件与副本一致）、`remove_verified`（L293，复用已校验索引；hub 已删记录只补 archived 标记与文件清理，不重验源文件）。
  - 辅助：`excerpt`（L188）、`redact`（L324，sk-/ghp_/gho_/github_pat_/xox/AKIA/Bearer 前缀且长度>12、≥32 位混合字母数字串、token=/password=/secret= 一律 `[已脱敏]`）、`home`（L366，`/Users/`、`/home/` 用户名→`<user>`）、`builtin`（L383，CronDef：`0 3 * * *`、machine=Studio、不自动安装）、`date_of`（L403，YYYYMMDD）。
- 上下游：依赖 `super::task`（TaskRecord/TaskStatus、load/save/list）、`crate::agent::archive::job_log_id_and_phase`、`crate::integrations::cron`（CronDef/Schedule/CardTemplate、expr::tz_offset/civil_from_days）、`crate::sha256_hex`、serde。调用方：`src/cli/channel/cron.rs`（内置 cron 流程）、`src/ledger/task/record.rs`（archived 相关）。

### `src/ledger/cache.rs`（848 行）
- 读取深度：全文读取（分两段：1–615、616–849；wc -l 为 848，文件末尾无换行差异，以 848 行为准；含 L595 起测试模块）。
- 职责：Hub 与 TUI 的派发热读缓存；其他 CLI 读者直接读盘。维护两套按数据目录隔离的缓存注册表：Hub 侧 `stores()`（含任务快照、owner、plan、事件与折叠行，写路径同步入账）与 TUI 侧 `tui_stores()`（只缓存 jobs/hist 折叠行，必须观察 hub/runner 的外部写入）。核心是 `log/jobs` 的增量解析：用 (len, mtime) stamp + 尾部指纹判断可否续读，否则全量重建。
- 关键类型/函数/常量：
  - 常量与类型：`JOB_TAIL_BYTES: usize = 256`（L11，增量校验的尾巴长度）；`Stamp = (u64, Option<SystemTime>)`（L10）；`State`（L20：records/bytes/owners/plans/events/rows/files/jobs）；`JobCursor`（L34：offset/carry 未闭合行/tail 前缀指纹）；`TuiJobsCache`（L52，open/load/Drop 注册与注销）；`HistoryReplay`（L83，capture hist.json stamp + collect 内存 Hist，版本一致才复用）。
  - 启用与刷新：`enable`（L173）/`enable_with_history`（L177，装载归档 + `task::all_disk` 快照 + `log/task/job` owner + `log/plan`；在 tokio runtime 中每 1 秒 spawn_blocking `refresh`，目录消失即注销）；`task_files`（L227，扫 `log/task`、`log/task/job`、`log/plan`）；`refresh`（L244，按 stamp 差分更新 records/plans/owners，jobs/hist 变化分别走 `refresh_jobs`/`refresh_history`）。
  - 写路径同步入账：`saved`（L306）、`fresh_record`（L314，stamp 一致才信缓存）、`linked`（L327）、`planned`（L335）、`persisted`（L343，先写盘再入 events/fold，写后推进 cursor；注释强调追加不改目录 mtime，不能拿目录 stamp 当门禁）。
  - 读路径：`with`（L77）、`read_rows`（L373，Hub 缓存优先，退到 TUI 缓存并按 stamp 刷新）、`State::row_or_snapshot`（L127，rows 缺行时用未删除快照补根）、`job_result`（L137）、`context_bytes`（L155，度量缓存，record 替换即失效）。
  - 增量引擎：`refresh_jobs`（L397）、`refresh_history`（L424，rank==0 的 hist 事件整组重建）、`rebuild_jobs_full`（L447）、`stream_jobs`（L469，BufReader.take(limit) 流式读，保留未闭合 carry 与 tail）、`parse_chunk`（L505）/`parse_carry_line`（L534）/`parse_line`（L541，无效 UTF-8 lossy、去 \r）、`can_incremental`（L552，len 增大且 tail 指纹一致才增量）、`read_range`（L577）/`read_tail`（L588）。
- 上下游：依赖 `super::run`（Ev/fold/push_ev/line_ev/hist_events/snapshot_root）、`super::task`、`super::plan::load_plan_disk`、`super::context::measured_bytes`、`crate::agent::archive`（job_log_utf8/parse_job_line）、tokio、rumi_core::protocol。调用方：`enable_cache`/`enable_with_history`/`HistoryReplay` 由 `src/hub/mod.rs`（L284）等启用；`TuiJobsCache` 由 `src/client/tui/mod.rs`；`saved/fresh_record/linked` 由 `src/ledger/task/store.rs`；`persisted` 由 `run::persist_meta`；`planned` 由 `plan::save_plan`。

### `src/ledger/context.rs`（282 行）
- 读取深度：全文读取（1–282 行，含 L220 起测试）。
- 职责：把任务卡渲染成注入执行器/Agent 的上下文 JSON（`task_state`），并静态度量该上下文的文本字节数（`measured_bytes`，供 TUI 显示 KB/MB 徽标）；`assemble` 把验收清单与交接输入正文拼进执行 prompt。度量口径与注入字段严格一致，排除 id/cursor 等展示元数据，尺寸不会把自身算进去。
- 关键类型/函数/常量：
  - 常量：`BYTES_PER_KB: u64 = 1024`（L6）、`BYTES_PER_MB: u64 = 1024*1024`（L7）、`DECIMAL_PLACES: usize = 1`（L8）、`STATE_FROM: &str = "__rumi_execution_context__"`（L9，注入消息的 from 标记）、`DEFAULT_EVENT_LIMIT: usize = 5`（L10）、`EVENT_LIMIT_ENV = "RUMI_TASK_CONTEXT_EVENT_LIMIT"`（L11）。
  - 事件窗口：`event_limit`（L13，env 解析失败回默认并告警）、`event_limit_for`（L31，`max(配置, 5 + steps.len())`）、`recent_events`（L35，倒取非空 summary 事件）、`events_hint`（L47，提示用 `rumi_task show detail=events` 看其余）。
  - 字段构造：`context_goal`（L57，goal→original_request→title 兜底，全文不退化为指针）、`progress_state`（L70，done/total/next_n/next_title，区分「没开工/已收工」）、`context_requirement_updates`（L83，去重：已并入 goal 标「（已并入 goal）」，重复标「（与原任务重复，已省略）」）、`context_fields`（L147，goal/steps/events/acceptance/dispatch/delivery_state/verification_return/checkpoint 等全部注入字段）。
  - 出口：`badge`（L118）/`label`（L131）、`measured_bytes`（L135，只累计 JSON 字符串字节）、`task_state`（L180，context_fields + id + cursor 兼容字段）、`assemble`（L188，有验收项时调 `crate::prompts::task::task_acceptance_assemble`）、`with_input_body`（L213，附 dispatch.input.reference 实际正文）。
- 上下游：依赖 `super::task::TaskRecord`、`rumi_core::protocol::{StepStatus, TaskStep}`、serde_json、`crate::prompts::task`。调用方：`cache::context_bytes`、`src/ledger/task/{rules,projection}.rs`、`src/client/execution.rs`（用 STATE_FROM 注入/识别上下文消息，L87/L434）、`src/client/tui/tasks.rs`、`src/hub/{jobs,external_executor}.rs`。

### `src/ledger/control.rs`（416 行）
- 读取深度：全文读取（1–416 行）。
- 职责：任务控制（P3）的纯判定 + 记录落盘：pause/stop/start/resume/delete 的状态机检查（`check`）、动作落盘（`record`）、待决确认的回答校验与原子保存（`check_answer`/`answer`）、已答待决的收口（`settle_answered_confirmation`）以及续跑 prompt 组装。hub 只负责派发和取消，判定集中在此便于单测。
- 关键类型/函数/常量：
  - 确认相关：`pending_confirmation`（L18，未回答且未撤回才算待决）、`check_answer`（L25，提出人身份 `same_requester_identity`、删除/取消拒答、撤回/重复/版本过期分类为 Processed/Updated 拒绝、相同提交幂等返回 true）、`open_confirmation`（L87，question.id+version 匹配）、`validate_answer_payload`（L107，submission_id 非空且 ≤128、禁用系统续跑前缀 `crate::task_ops::CONTINUE_SUBMISSION_PREFIX`、text ≤16_000 字节、选项须有效）、`reconcile_blocked_pending`（L65，父 job 仍存活则拒答）。
  - 落盘：`answer`（回答与 PendingContinuation 一起原子保存，状态置 Queued，`archive_confirmation` + `append_log("confirmation:answer")`；**结案确认例外**：选 close 走 `confirm_owner_closure` 即 Done、选 continue 保持 Paused，均不进续跑队列）、`settle_answered_confirmation`（步骤全完且最后非 review job 为 done/accepted 且 completion 无错→Done；否则 Paused 并用 `task_fold::with_note` 写明停止自动续跑；结案确认的回答在此兜底崩溃恢复）。
  - 控制判定与记录：`check`（L229，按 TaskAction × 状态 × alive 的允许矩阵；not_executed 只许 Delete）、`record`（L358，Pause→Paused+pause_req、Stop→Cancelled+清 pending+note 入 result、Start/Resume→Queued+清验收结果与上一轮结案确认、Delete→deleted；写 `control:*` 过程日志，cursor>0 才记）。
  - 展示与续跑：`resume_prompt`（L316）、`append_return_reference`（L324，verification_return 或 Done 卡的 `reopen:<id>` 验收引用）、`mark`（L336，✓●○✗–）、`verb`（L346，停止/暂停/启动/继续/删除）。
- 上下游：依赖 `super::task`（load/save/append_log/completion_error 等）、`super::{query, JobQuery, is_live_phase, task_fold}`、`rumi_core::protocol::{TaskAction, TaskConfirmation, TaskAnswer, TaskAnswerError, now_ms, STOPPED, same_requester_identity}`、`crate::prompts::task`、`crate::task_ops`。调用方：`src/hub/{dispatch,scheduler,jobs}.rs`、`src/hub/dispatch/workspace.rs`、`src/task_ops.rs`、`src/agent/tools/task.rs`、`src/notify.rs`、`src/client/tui/{task_view,tasks}.rs`、`src/ledger/task/*`。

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
  - `load_plan`（L21）：`cache::with` 命中即返回（含空表），否则 `load_plan_disk`。
  - `load_plan_disk`（L28，pub(super)）：NotFound 返回空；解析失败 `crate::log_err` 后返回空。
- 上下游：依赖 `rumi_core::protocol::Todo`、`super::cache`、serde_json。经 mod.rs re-export 后由 `src/hub/dispatch.rs`、`src/hub/jobs.rs` 调用；`load_plan_disk` 被 `cache.rs` 启用/刷新时使用。

### `src/ledger/run.rs`（1049 行）
- 读取深度：全文读取（分两段：1–560、561–1049；含 L767–976 测试模块与 L978 起的本地时间 FFI）。
- 职责：执行批次（job）记录的写入、恢复与查询，是 `log/jobs` 的读侧引擎。把归档行（rank=1）与 `hist.json` 会话镜像（rank=0）统一为事件流 `Ev`，按 (ts, rank) 折叠成 `JobRecord`；`log/jobs` 的完整终态覆盖较早 hist 镜像，缺失/不完整/更新的旧历史仍参与恢复。另提供任务链根查找、任务列表投影、待处理任务恢复和 id 前缀查找。
- 关键类型/函数/常量（按功能块）：
  - 类型：`JobQuery`（L13，id 精确匹配时忽略 limit）、`JobRecord`（L20，submission_id/id/from/runner/phase/snippet/task/result/created_ms/updated_ms/parent/kind/scope）、`Found`（L38，One/None/Many）、`Ev`（L45，rank：同一时间 hist 先叠、索引后叠索引赢）。
  - 写入：`persist_meta`（L91，经 `cache::persisted` 先写 `archive::append_job_submission` 再入缓存，失败 `log_err`）。
  - 查询：`query`（L143，缓存 `row_or_snapshot` 优先）、`query_ids`（L159，冷读只按 id 过滤归档并为缺行补快照根）、`job_results`（L206）、`find`（L446，精确 id 否则唯一前缀）、`load_all`（L469，缓存或归档折叠 + `append_snapshot_roots`）。
  - 链与投影：`root`（L249）/`job_root_sender`（L253）/`find_root`（L263，parent 链须同 scope，防环）、`task_list`（L291，按根聚合成协议 Task；标题 `clip_head(600)`（L358）、结果 `clip_ends(2000)`（L360））、`pending_tasks`（L402，room 域未完成叶子唤醒房间 agent；原任务正文 + 未完成步骤 `clip_head(1_200)`（L437））、`snapshot_root`（L512，快照补根：有 job 行时 updated_ms 用 created_ms，不算更新的执行事件）。
  - 折叠：`fold`（L563，非空字段后写覆盖；blocked 时结果拼「卡点：…\n\n最近完整回答」）、`effective_events`（L641，找到最后一条完整终态索引行（rank≠0、from/runner/task/result 齐全、scope 为 room/dm）后，忽略更早的 hist 事件）、`snippet_of`（L656，80 字符截断，L661）、`fold_archive_row`（L482）。
  - 事件来源：`archive_events`/`archive_events_for`（L487/L491）、`push_ev`（L539）、`line_ev`（L546）、`HistDisk`/`HistDm`（L674/L682）、`hist_events`/`hist_events_for`（L687/L691）、`history_events`（L714）、`push_hist`（L722，跳过 Note/Pulse/Other；phase 取 card_status 优先；Accepted 不带 result 文本）。
  - 时间与相位：`phase_name`（L61）、`is_live_phase`（L78，queued/inflight/running/scheduled）、`is_unfinished_task_phase`（L83，另认 legacy continue/handoff）、`format_ts`（L465）/`format_at`（L989）、`local_day`（L985）、`Tm` + `extern "C" fn localtime_r`（L1015/L1046，直接 FFI 取本地时区）。
- 上下游：依赖 `crate::agent::archive`（JobLine/read_job_lines/append_job_submission）、`rumi_core::protocol::{Hist, Phase, Task, Scope}`、`super::{cache, task}`、serde。对外经 mod.rs 导出 `persist_meta/query/JobQuery/JobRecord` 等；调用方含 `src/hub/{jobs,scheduler,dispatch,history,clear,prune}.rs`、`src/agent/{tools/task_read,task_thread}.rs`、`src/cli/mod.rs`、`src/client/tui/mod.rs`、`src/ledger/{cache,control}.rs`。

### `src/ledger/step_summary.rs`（334 行）
- 读取深度：全文读取（1–334 行）。
- 职责：任务步骤摘要的共享幂等归一化，供落盘、CLI 与 TUI 共用。只归一化可识别的工具动作行（读取/修改/执行/测试/检索/调用），模型叙述性文字逐字节保留；同名动作合并计时、终态步骤丢弃「进行中」行；超限摘要保头留尾。
- 关键类型/函数/常量：
  - 常量：`STEP_SUMMARY_MAX_CHARS: usize = 2000`（L256，单步摘要字符上限）。
  - 解析：`Action`（L7，name/result/seconds）、`timer`（L13，`bash/rg/grep/glob/view/read_file/apply_patch/edit_file + Ns` 计时行）、`transient`（L26，等模型/授权/整理结果/rumi_plan 等瞬态行）、`action_name`（L37，动词别名归一 + 对象提取；含中文标点或叙述特征则不归一）、`parse`（L110，`[#N · ]动作 · 结果[ · Ns]`，结果只认 过/失败/未确认/进行中）。
  - 出口：`is_action`（L140）、`progress_text`（L145，瞬态→空串，其余识别则归一否则原样）、`normalize`（L154，逐行合并同名/泛化动作、继承计时与结果，终态丢进行中行）、`normalize_steps`（L258，对全部步骤 normalize + clip）、`clip_summary`（L265，超限保留首行 + 「…（早期进度见事件）」+ 最近尾巴）、`with_progress`（L285，去重追加当前进度行再归一）、`outcome`（L300，` · 过/失败/已跳过`）、`elide`（L310，按显示宽度截断，优先保住「 · 结果」尾巴；ASCII 标识符不可分、CJK 是边界）。
- 上下游：依赖 `super::task::{StepStatus, TaskStep}`、外部 crate `unicode_width`。调用方：`src/ledger/task/{rules,store,lifecycle}.rs`、`src/client/tui/{task_view,net_apply,tasks,progress}.rs`。

### `src/ledger/task_fold.rs`（409 行）
- 读取深度：全文读取（1–409 行）。
- 职责：长任务卡收尾折写：每轮结束把「已做」折进 `result`（三段式：本轮/已做/还差），`steps` 只留没做的（含未答决策的做完步骤保留）。幂等（归一化正文作键），只对长卡生效（有步骤/验收/已三段式），纯内存动作不单独落盘；另提供 `with_note` 在失联/暂停覆盖 result 时保留清单。
- 关键类型/函数/常量：
  - 常量：`ROUND_HEADING = "本轮："`（L23）、`DONE_HEADING = "已做："`（L24）、`LEFT_HEADING = "还差："`（L25）；`DONE_MAX_BYTES: usize = 6 * 1024`（L28）、`LINE_MAX_CHARS: usize = 240`（L30）、`ROUND_MAX_CHARS: usize = 2_000`（L32）、`TRUNCATED_PREFIX = "……更早 "`（L34）/`TRUNCATED_SUFFIX = " 条已折叠"`（L35）。
  - 入口：`FoldReport`（L39，added/steps_moved）、`applies`（L46）、`conclusion`（L54，取「本轮」段否则整段）、`has_done_section`（L64）、`fold`（L69，继承旧清单 → 并入本轮已做 → 补提交事实 `commit_fact` 与 pass 验收结论 → done/skipped 步骤移入清单并清对应 acceptance_result.step、重算 cursor → 「还差」= 剩余步骤 + 新旧未做项 − 已做 → `trim_done` + `compose`）、`with_note`（L174）。
  - 解析与工具：`Section`/`heading`（L190/L196，认 本轮/本轮结果、已做/已完成、还差/未做/待做/剩余）、`parse`（L224，宽松解析，认不出的行归本轮，信息不丢）、`truncated_count`（L259）、`fact_key`（L268，`normalize_check` + 小写）、`push_fact`/`push_left`（L272/L281）、`clip_chars`（L294）、`step_fact`（L304，标题+摘要首行）、`commit_fact`（L319，sha 前 7 位 + 最多 3 个文件）、`trim_done`（L348，按字节从最旧丢、dropped 累计）、`compose`（L360，三段拼装 + 保留 `RUMI_COMMIT ` 行）。
- 上下游：依赖 `super::task::{normalize_check, StepStatus, TaskRecord, TaskStep}`、`rumi_core::protocol::TaskConfirmation`、`crate::one_line_ws`。调用方：`src/ledger/task/{rules,store,lifecycle,projection}.rs`、`src/ledger/control.rs`、`src/task_ops.rs`、`src/hub/{dispatch,scheduler,jobs}.rs`。

## 本组要点 · 06a（供主文档）

- **单账本原则的落地分层**：`log/task/<id>.json` 任务卡快照是当前状态权威；`log/jobs` 一行一条事件是执行历史（`run.rs` 折叠：rank=1 归档行 vs rank=0 hist 镜像，同 ts 索引赢；`effective_events` 让完整终态归档行屏蔽更早 hist，缺失/更新的旧历史仍参与恢复）；`hist.json` 只是会话镜像。快照缺归档行时 `snapshot_root` 只补链根，有 job 行时用 created_ms，不冒充更新的执行事件（run.rs L512）。
- **落盘路径清单**：`log/jobs`（执行事件追加）、`log/task/<id>.json|.log|.filing.jsonl|.lock`（快照/过程日志/PARA 追加/锁）、`log/task/job/<job>`（job→task owner 映射）、`log/plan/<job>.json`（TODO 快照，tmp+rename）、`log/archive/<date>/<id>/` + `index.json`（归档副本与 sha256 索引，`jobs.excerpt`/`chat.excerpt` 为共享日志摘录）、`log/t/`、`log/out/`（任务私有产物，归档清理可删）、`hist.json`。
- **缓存与一致性**（cache.rs）：Hub `stores()` 与 TUI `tui_stores()` 双注册表按数据目录隔离；写路径「先写盘、写入完成即入账」（`persisted`，追加不改目录 mtime 的坑有注释）；读路径以 `(len, mtime)` stamp + 256 字节尾巴指纹（`JOB_TAIL_BYTES=256`，L11）判定增量续读，carry 保存未闭合行；Hub 后台每 1 秒刷新，TUI 每次读时按 stamp 刷新以观察外部写入。
- **控制操作状态机**（control.rs）：`check` 是 TaskAction×状态×alive 的纯判定矩阵；`record` 落盘并写 `control:*` 日志；确认回答有幂等（相同提交复用）、版本过期（Updated）、已处理（Processed）、父 job 存活拒答（Rejected）四类拒绝；submission_id ≤128、回答文本 ≤16000 字节；已答待决收口不自动续跑，需人工「继续/启动」；结案确认由提出人一次拍板（close 即结案、continue 保持暂停），不进续跑队列。
- **卡片自解释与尺寸预算**：长卡三段式折写（task_fold：已做清单 6KB、单条 240 字符、本轮 2000 字符，溢出记「……更早 N 条已折叠」）；单步摘要 2000 字符上限（step_summary L256）保头留尾；上下文注入事件窗口默认 5 条并随步骤数放大（context.rs，env `RUMI_TASK_CONTEXT_EVENT_LIMIT`），字节度量只算注入文本、排除展示元数据。
- **归档清理安全链**（archive_clean.rs）：plan（只读选单，默认 `DEFAULT_LIMIT=10`）→ archive（复制+sha256+回读 verify）→ remove_verified（只认已校验索引，不重验被 hub 改写的源记录）；只动终态且已验收卡（Done 卡最后 job phase 须 `accepted`；提出人人工结案 `owner_closed` 豁免该条）；共享日志只摘录；内置 cron `c-daily-archive` 每日 03:00、不自动安装；标题与摘录经 `redact` 脱敏（令牌前缀与 home 用户名）。
- **PARA 归档元数据**（filing.rs）：结案时按 祖先 filing → project 字段 → repository 名 → rumi 核心路径 commit → Inbox 的规则解析，Inbox 先于任何网络动作持久化，追加写 `log/task/<id>.filing.jsonl`，与执行日志完全解耦。

---

本组是任务卡账本的模型与持久化层：`TaskRecord` 快照（`log/task/<id>.json`）是当前状态的唯一权威，写侧在 `on_job` 落盘前做一次投影归一（`written_status`），读侧统一回读快照、不再按 `log/jobs` 链重算。文件分工：`record.rs` 定义状态机与卡结构，`rules.rs` 收拢全部验收/完成判据与需求合并，`lifecycle.rs` 把 job/计划事件写进卡，`store.rs` 管锁、原子写与缓存，`spill.rs` 管侧车压缩/裁剪与链接维护策略（事件侧车裁剪、外链去重、笔记链接重写），`projection.rs` 供任务板/详情读视图，`events.rs` 记录工具证据并做完成声明门禁，`dependency.rs`/`ledger_receipt.rs` 分别处理依赖等待与跨卡账本验收。损坏文件只记错误日志当作没有，不崩；旧数据经 `migrate_legacy` 幂等迁移。

### `src/ledger/task/mod.rs`（42 行）

- 读取深度：全文读取（1–42 行）。
- 职责：任务记录模块的兼容入口与文件布局说明。声明并 re-export 9 个子模块（dependency/events/ledger_receipt/lifecycle/projection/record/rules/spill/store）与测试模块；从 `rumi_core::protocol` 转口 `StepStatus`/`TaskStep`。
- 关键类型/函数/常量：无自有逻辑。文件头注释（L1–L10）给出落盘契约：`log/task/<id>.json` 快照原子写（tmp+rename）、`log/task/<id>.log` JSONL 过程记录（只放事件和引用，正文在 `log/t`）、`log/task/job/<job_id>` job→task 归属索引、`log/plan/<job_id>.json` 兼容执行端计划上报（单向映射 steps/cursor，不回写）；没有记录的旧任务由 `jobs::task_list` 从 `log/jobs` 链现场推导。依赖方向注释：`ledger::task`（模型/持久化）← `task_ops`（读取投影/请求编码）。
- 上下游：依赖 `std::io/path/sync::atomic`、`serde`、`rumi_core::protocol`（`Todo`/`TodoStatus` 供本模块内部用）。被 `crate::ledger`（父模块）挂载，全 crate 经 `ledger::task::*` 使用。

### `src/ledger/task/dependency.rs`（66 行）

- 读取深度：全文读取（1–66 行）。
- 职责：依赖等待判定——读前置卡快照状态，决定本卡是继续排队等待（Pending）还是因前置终态失败而阻塞（Blocked）。纯读，不改快照。
- 关键类型/函数/常量：
  - `DependencyWait`（L5）：`Pending(String)` / `Blocked(String)`，`reason()`（L11）取出说明文案。
  - `dependency_status`（L17）：经 `inspect` 在缓存锁内取 `(status, deleted)`。
  - `dependency_wait`（L21）→ `dependency_wait_with`（L38）：遍历 `depends_on`；前置已删除或 `Done` 跳过；`NotExecuted | Failed | Cancelled` 立即返回 Blocked（文案「依赖 {id} 未成功结束（…）；请处理前卡，或明确更新本卡依赖」）；否则记录首个 Pending（文案「等待依赖 {id}（{status}）」）。查不到的前置直接跳过。
  - `is_dependency_wait_note`（L25）：识别 result 是否为「等待依赖 {id}（{状态}）」格式的等待说明，供 inflight 时清除旧等待文案。
- 上下游：依赖 `super::{inspect, TaskStatus}`（store/record）。被 `projection.rs` 的 `queued_dependency_projection`（读侧叠加）与 `lifecycle.rs` 的 `on_job_with_acceptance`（清等待说明）调用。

### `src/ledger/task/events.rs`（885 行）

- 读取深度：全文读取（1–885 行，view 分页 1–605、606–885 至 EOF）。
- 职责：工具证据（ToolEvent）的记录/读取/迁移，以及基于真实回执的完成声明门禁——模型说「已建卡/已写入」时核对是否有对应成功工具事件，聊天任务回执按账本实况生成。是「话术不是协议」原则的证据侧实现。
- 关键类型/函数/常量（按功能块）：
  - **事件模型与路径**：`ToolEvent`（L12，`job_id/action/target/result/ts`，`deny_unknown_fields`）。任务事件 `log/task/event/tool/<job_id>.jsonl`（`tool_event_path` L29）；旧平铺 `log/task/event/<job_id>.jsonl`（L33）；轮次事件 `log/t/event/<job_id>.jsonl`（`turn_tool_event_path` L43，无归属卡的执行轮不进账本）。`migrate_legacy_tool_event`（L49）：旧平铺原子改名进 `tool/`，两者并存则旧内容并到新文件前面再移除。`next_event_ts`（L71）：`AtomicU64` CAS 保证时间戳严格单调。
  - **写入**：`build_tool_event`（L85）字段约束——action 非空 ≤48 字符、target ≤96 字符、无控制符、result 必须可归类；`record_tool_event`（L121）写事件后折进任务卡：`observe_artifact_write`、事件折成 `TaskStep`（成功→Done/失败→Failed/其余→Pending）、`append_step_note`、save + `append_log("tool_event")`；`record_turn_tool_event`（L191）只写轮次目录不折卡。
  - **动作/结果词表**：`tool_event_action_known`（L217）内核已知动作词表（「待办同步」「管理任务」「写入文件」「检索代码」等 28 个）；`tool_event_action_valid`（L250）词表外允许 ASCII 字母数字标点＋中文＋空格；`ToolEventResultKind`（L266）Success/Failed/Pending；`tool_event_result_kind`（L272）识别「过」「完成」「失败」「未确认」及带耗时后缀「完成（…ms）」（可带「已分页，」「已截断，」前缀）；`is_readback`（L325，管理笔记 get / 管理任务·管理定时 show / 读取文件）、`is_write_action`（L334，写入文件/修改文件/管理笔记 write·edit）。
  - **读取与派生**：`tool_history`（L341）最近 `MAX_ACTIONS: usize = 12`（L342）条动作摘要；`read_tool_events`（L818）合并任务目录（含旧平铺兼容）与轮次目录、按 ts 排序；`tool_event_lines`（L803）交接卡自带落点用；`cron_created_tasks`（L398）/`cron_note_write_receipt`（L405）定时任务产物核对；`check_not_executed`（L362）「未执行」结案门禁：卡上无交付/写入/待办/待决问题，本轮无写操作、且有成功的前置核对工具记录。
  - **完成声明门禁**：`walk_completion_clauses`（L417）按句/子句扫描，跳过代码围栏、引用行、引号内文本（`without_quoted_text` L765）、表格「示例/举例/关键词示例」列（`without_example_cells` L718，用 pulldown_cmark 解析表格）、明确来自快照的历史转述（`historical_statement` L705）；`unsupported_completion`（L616）把「已建卡/已写笔记/已设定时/已写入/已回读」声明映射到所需成功工具事件，缺证据返回声明类别；已通过验收的卡豁免。`chat_task_report`（L469）按本轮 create/show/wait 事件生成「任务回执：本轮建卡 …（账本状态）」，附执行器回执预览（`clip_head` 1000 字）；`session_handoff_reply`（L460）。
- 上下游：依赖 `pulldown_cmark`（表格解析）、`rumi_core::protocol::now_ms`、`super::*`（store 的 save/load/owner/append_log、record、lifecycle 的 append_step_note/settle_running_events）、`crate::ledger::control`、`crate::{clip_head, log_err}`。被 `hub/jobs.rs`、`hub/dispatch`、`agent/tools/*`、`task_ops.rs`、本模块 rules/lifecycle/record 调用。

### `src/ledger/task/ledger_receipt.rs`（135 行）

- 读取深度：全文读取（1–135 行）。
- 职责：跨卡「账本验收」——派单 output.reference 写 `ledger:卡1,卡2` 时，验收项须逐卡核对状态，Hub 独立回读各目标卡快照作证据，不采信执行器单方声明。
- 关键类型/函数/常量：`PREFIX: &str = "ledger:"`（L9）；`MAX_TARGETS: usize = 20`（L10）。
  - `ledger_targets`（L12）：解析目标集合，要求 1–20 个不重复的合法完整任务 ID。
  - `LedgerChecks`（L26）与 `ledger_checks`（L28）：验收项格式 `ledger:任务ID=状态`，每目标恰好核对一次、全覆盖，状态名须合法。
  - `ledger_target`（L55）：目标须未删除且 `scope == "room"`。
  - `review_ledger_delivery`（L75）：解析交付回执 JSON 的 `task_statuses`（`Delivery`/`DeliveryRow`，L63/L68），要求无未登记/重复任务；对每条 unverified 的账本验收项，核对「回执声称状态 == 预期 == 目标卡实际状态」，全对给 pass（证据「Hub 独立回读：{id}={状态}（账本更新时间 {updated_ms}）」），任一不符留 unverified 并写明原因。
- 上下游：依赖 `rumi_core::protocol::AcceptanceResult`、`super::{TaskRecord, TaskStatus, safe, load_current}`。被 `rules.rs::validate_dispatch_spec`（校验 output.reference）、`agent/tools/task.rs`（verify）与 hub 侧复核使用。

### `src/ledger/task/lifecycle.rs`（796 行）

- 读取深度：全文读取（1–794 行，view 分页 1–530、531–794 至 EOF）。
- 职责：把执行事件（job phase/结果）与计划上报写进任务卡——建卡或续卡、折叠工具事件、记录交付回执、验收未过退回暂停、写侧状态投影归一，是任务卡状态机的写入口。
- 关键类型/函数/常量（按功能块）：
  - **步骤/事件维护**：`append_step_note`（L6）往确认步骤 summary 追加去重行并 normalize；`settle_running_events`（L19）把遗留 Running 事件收成 Done；`append_progress_event`（L33）进展折成 Running 事件（同 job 同题同文去重）；`update_step_checks`（L60）把验收结论映射回步骤状态（有 fail→Failed，全 pass 且有证据→Done，否则 Pending），重算 cursor；`settle_unended_steps`（L126）终态/暂停时补 ended_ms。
  - **进展**：`on_progress`（L132）：按 job 归属找卡，写步骤注记＋进展事件，save + `append_log("progress")`。
  - **写侧投影**：`source_of`（L156）按 submission_id/kind 判来源（Cron/Audit/Slash/Agent/Chat）；`written_status`（L172）把本次 phase 与卡上控制字段合并成落盘状态——已结案保持 done、cancelled/not_executed 保留、待回执复核/待决问题归 blocked（再经 from_phase 落 Paused）、cleared/blocked 及未过门禁的 done 按 pending/verified 落 queued/done/paused。注释明确：这是投影的写侧本体，读侧统一读快照不再重算。
  - **job 落卡**：`on_job`（L245）→ `on_job_with_acceptance`（L249）：归属解析（job 索引→parent 索引→parent 即卡→沿 `log/jobs` 链找 root 补建）；kind 为空的普通对话不建卡；新卡从 `JobEvent` 生成（title 截 200 字、「关联原任务」声明校验唯一指向已存在他卡）；`auto_register_external_links`；折叠全部 jobs 的工具事件并按 (started_ms, job_id, n) 重排重编号；续跑清验收结论（步骤全完成的收尾轮除外；重做使上一轮结案确认失效）；记录交付（`delivery_result/delivery_job/delivery_dispatch_id`，旧批次交付到达时清结论）；`literal_delivery_results`/`fill_delivery_checks`/`fill_readonly_checks` 自动核对（补验轮照跑，running/paused 的终态回执都核对）；`apply_commit_receipt_from_result` 提取提交回执；done 但门禁不过时 `seed_acceptance_draft` 补齐草稿、落 Paused 等只读复核或提出人拍板（方向 B：无补验回环/熔断/编排升级）；结案确认待决不随普通终态事件清除；确认类任务的评审回传不覆盖等待状态（confirmation_review）；用户暂停（pause_req）/已结案卡的迟到失败不改结论；最后 `written_status` 归一、`task_fold::fold` 折写、save、`append_log("phase:…")`。
  - **计划上报**：`on_plan_update`（L616）：先 `validate_plan_results`；meta 合并 goal/scope_note/no_go/acceptance（有 requirement_updates 时只追加验收不覆盖）；items 经 `steps_from_plan` 映射（保留已完成步骤，除非 redo），最后一步加「核对：」前缀，计划变更写 `plan_change` 日志，非空计划置 `TaskKind::Planned`；保留完成写 `keep_done` 日志。
  - **暂停文案与孤儿**：`ORPHAN_NOTE = "hub 重启后已暂停，可续跑"`（L764）、`DISCONNECT_NOTE = "客户端断线，已暂停，可续跑"`（L766）、`EXECUTION_LOST_NOTE = "执行端重启/断线，进程已不在"`（L768）；`pause_orphan`（L772）hub 内存已无的排队/执行任务视图落 paused；`mark_paused_with_reason`（L782）把 Queued/Running 记录落 Paused 并记原因。
- 上下游：依赖 `super::*`（store/save/load/owner/link、record/TaskStatus、events/read_tool_events、rules/验收与字面核对、dependency）、`crate::ledger`（query/root/control/task_fold/step_summary/is_unfinished_task_phase）、`rumi_core::protocol::{now_ms, STOPPED}`。被 `hub/jobs.rs`（archive_card/on_job）、`hub/dispatch`、`client/execution.rs`（计划上报）、`ledger/run.rs` 等调用。

### `src/ledger/task/projection.rs`（978 行）

- 读取深度：全文读取（1–978 行，view 分页 1–500、501–978 至 EOF；含 L231–590 内嵌测试模块）。
- 职责：任务板与详情的读侧视图——一律回读快照（写侧投影），叠加依赖等待，补上无记录的旧对话行；列表压缩长文本，单卡读取按盘上时间戳即时回读。
- 关键类型/函数/常量（按功能块）：
  - **步骤展示**：`display_steps`（L8）无计划步骤且未折写时回落事件窗口；`LIST_STEP_SUMMARY_CHARS: usize = 240`（L18）、`LIST_STEP_TITLE_CHARS: usize = 120`（L19）；`list_steps`（L21）列表/推送用截断版。
  - **记录列表**：`merge_sources`（L36）递归收集 merged_from；`list`（L53）/`project_list`（L57）全部未删除记录＋依赖投影；`list_open`（L65）过滤 closed_off/is_closed；`projected`（L77）/`projected_if`（L81）单卡按 `load_current`（盘上时间戳）回读，外部进程落终态后同进程 show 立刻可见，只读不回灌缓存。
  - **依赖投影**：`project_dependency`（L99）/`queued_dependency_projection`（L109）：仅 Queued 且有依赖时叠加——Blocked→Paused＋`dependency_blocked=true`（显示归 blocked），Pending→保持 Queued 换 result 说明。`legacy_row_status`（L126）无记录旧行归一（error+STOPPED→cancelled，cleared/blocked/continue/handoff→paused）。
  - **任务板视图**：`view`（L143）/`view_one`（L153）/`paused_recovery_views`（L171）/`dependencies_visible`（L179）/`view_with_deleted`（L217，软删卡按记录补进变更动作查找）；`view_deleted`（L600）最近删除列表；`task_from_record`（L608）记录→线协议 `Task`（result 截 2000 字、title 截 200 字、`delivery_preview` L667 仅 Paused/Failed 带交付预览截 4000 字）。
  - **核心组装** `view_in_repo_recs`（L686–978）：记录按 id 建键；job 行经归属索引换任务 id 后 `fresh_record` 刷新；有记录的卡自成控制边界（parent 清空、kind=managed_task）；cleared 只隐藏无记录旧对话；`ledger::task_list` 建链后剔除 deleted/merged；逐卡覆盖快照字段（状态直接取 `rec.status`/`display_status`，job_id 取最新非 review job），依赖等待再叠加（Blocked 显示 "blocked"）；无记录的 queued/inflight 普通派发补 `[WIP]` 行（title 截 600 字）；按 updated_ms 倒序、同时间 id 升序排序。
  - **内嵌测试**（L231–590，6 个）：派单快照不被过期 job 行推翻、列表/单卡读快照不按 job 行重算折写、列表截断旧事件文本（120/240）、单卡投影只建目标卡且忽略后续 error 行、忽略 review 行、Paused 旧快照不被 error 行翻成 Failed、跨卡 job 不影响本卡状态。
- 上下游：依赖 `super::*`（store 的 snapshots/matching/all/load_current/owner、record、dependency）、`crate::ledger`（query/task_list/root/context/cache/control）、`rumi_core::protocol::{Task, Scope, STOPPED}`。被 `task_ops.rs`、`agent/tools/task_read*`、`client/tui/tasks.rs`、`hub`（列表推送/恢复）调用。

### `src/ledger/task/record.rs`（959 行）

- 读取深度：全文读取（重构前基线 1–982 行）；P1 抽离仅移出 `maybe_push_external_link`（原 L212–233，去 spill.rs），其后条目行号上移 23，本次经 grep 逐项复核。
- 职责：任务卡的持久化模型与不变量——`TaskStatus` 状态机（执行结束 vs 任务结案的区分）、`TaskRecord` 全部字段、优先级档位、交付/复核/收口的派生判定、旧数据幂等迁移。
- 关键类型/函数/常量（按功能块）：
  - **常量（实测）**：`RETIRED_ADAPTER`（L7，旧适配器退出文案）、`MISSING_ASSIGNEE`（L10）、`VERIFY_MISSING_REASON`（L11）、`AUTO_PRIORITY: i32 = i32::MIN`（L136，未显式指定优先级的线协议哨兵）、`CRON_SUBMISSION = "cron:"`（L289）、`AUDIT_SUBMISSION = "audit:"`（L290）、`WRITEBACK_ERROR_NOTE_PREFIX = "证据回写失败："`（L717）、`AUTO_ARCHIVED = "auto/done"`（L816）、`AUTO_CANCELLED = "auto/cancelled"`（L819，均仅供迁移识别）、`RETIRED_KERNEL_FIELDS: [&str; 4]`（L884：queue_seq、empty_continue_streak、technical_continue_streak、technical_continue_error）。
  - **状态机**：`TaskStatus`（L36）8 态：Planned(默认)/Queued/Running/Paused/Done/Failed/NotExecuted/Cancelled；旧 `blocked` 经 `#[serde(alias)]` 读成 Paused，阻塞细分改由上下文派生。`from_name`（L56，blocked 仍作筛选别名）、`all() -> [Self; 8]`（L76）、`is_closed`（L90，Done|Cancelled＝已结案不进默认视图）、`is_execution_terminal`（L95，Done|Failed|NotExecuted|Cancelled＝执行已结束≠已结案）、`from_phase`（L116，job 阶段→状态：error+STOPPED→Cancelled、error+"断线取消"→Paused、blocked/paused/cleared→Paused、done/accepted→Done 等）。
  - **优先级**：`PriorityTier`（L139）P0 阻塞/P1 功能/P2 体验，`scheduler_value`（L166）P0=2/P1=1/P2=0；`tier_from_priority`（L175）、`infer_priority`（L185）关键词启发（阻塞词→P0，体验词→P2，默认 P1）。
  - **来源与链接**：`TaskKind`（L268，Simple/Planned）、`SourceKind`（L276，chat/send/slash/audit/agent/api/cron）、`cron_of`（L293）、`audit_submission`（L51）；`detect_url_links`（L212，URL→pr/branch/other，剥敏感 query）、`auto_register_external_links`（L257）。外链归一＋去重原语 `maybe_push_external_link` 已移入 spill.rs（经 mod re-export 调用）。
  - **卡结构**：`TaskSource`（L314）、`RequirementUpdate`（L322）、`PendingContinuation`（L332，续接待办）、`ReassignReceipt`（L346）、`TaskRecord`（L354，约 60 字段：goal/original_request/requirement_updates、pending/confirmation、checkpoint、`historical_fields`（serde flatten 保留执行器业务键）、dispatch_spec/dispatch_id/delivery_dispatch_id/delivery_job/delivery_result、artifact_write、commit_sha/files/message、verification_repair_attempted/job/failures/rejected_ms/rejected_checks、needs_orchestrator（补验回环字段仅存量卡兼容保留，不再写入）、`dependency_blocked`（`#[serde(skip)]` 只读投影标记）、owner_closed、merged_from、steps/events/events_archived/cursor、jobs、pause_req/deleted/archived/auto_closed、created_ms/updated_ms）；`ArtifactWrite`（L465）、`TaskCheckpoint`（L695）。
  - **派生判定**（L472–687）：`begin_dispatch`（L479，新批次清结论/提交/写入/收口标记）、`has_current_delivery`（L491，delivery_dispatch_id==dispatch_id 且回执非空）、`receipt_ref`（L497）、`awaiting_receipt_review`（L506，已交付＋验收未全通过＋Paused，等只读复核或结案确认；纯状态派生，不依赖补验标记）、`is_blocked`（L518，非终态且待决问题/回执复核/旧编排升级标记/依赖阻塞任一）、`display_status`（L528，阻塞派生 "blocked" 标签，落盘仍 8 态）、`acceptance_outdated`（L544，stale 且非 Done）、`completion_evidence`（L550，过期结论折成 unverified）、`current_acceptance_checks`（L574）、`verification_gap_summary`（L583）、`delivery_state`（L607，JSON：artifact_written/receipt/delivery 三态/completion 定论/acceptance_passed/gate_released/undeclared_results 未约定依据点名）、`delivery_label`（L642，none/awaiting/delivered）、`verification_return`（L654，旧补验引用 JSON，仅存量卡兼容投影）、`observe_artifact_write`（L669）。
  - **提交回执与确认**：`parse_commit_receipt`（L719，`RUMI_COMMIT ` 标记行，sha 7–40 位 hex、files 非空）、`apply_commit_receipt_from_result`（L745）；`confirmation_step`（L753）/`bind_confirmation`（L771）/`archive_confirmation`（L790，已答确认归档进步骤，防后续问题覆盖决策）。
  - **收口与迁移**：`auto_closed`/`archive_moved`/`closed_off`（L828/833/839）；`done_no_work_left`（L849，Done＋步骤全 done/skipped＋`completion_gate_error` 通过）、`should_auto_close`（L862，Done 没活干或 Cancelled；failed/blocked 不收口）、`sync_auto_archive`（L874，保存路径按条件置/撤 auto_closed）；`priority_at_rest`（L895）、`migrate_legacy`（L907，幂等三步：auto/* 标记搬进 auto_closed；不再排期的卡旧自由整数优先级归一 P1 留底 legacy_priority；清 4 个 retired 内核键，执行器业务键不动）；`answer_withdrawn`（L925）；`JobEvent`（L942，hub 留档时的一次 job 快照，lifecycle 的输入）。
- 上下游：依赖 `super::*`、`crate::ledger`（filing/control）、`crate::prompts::review`、`rumi_core::protocol`（AcceptanceResult/TaskReceiptRef/TaskDispatchSpec/TaskExternalLink/TaskConfirmation/acceptance_checks/device_agent_parts）。被本模块全部文件及 `ledger::{cache,control,filing,run}`、`hub`、`task_ops`、`agent/tools` 广泛使用。

### `src/ledger/task/rules.rs`（1460 行）

- 读取深度：全文读取（1–1468 行，view 分页 1–550、551–1100、1101–1468 至 EOF）。
- 职责：需求、计划映射与验收策略的单一实现处——验收项归一比对口径、单一完成判据（权威读侧＋前瞻门禁）、完成定论、结案确认待决（方向 B：机器复核仅供参考，提出人一次拍板）、需求合并/塞种子、建卡尺寸门禁与计划校验。
- 关键类型/函数/常量（按功能块）：
  - **口径与自动核对**：`normalize_check`（L13）忽略全半角/空白/尾部标点——写入与门禁必须共用，防「写得进但过不了门」；`literal_delivery_results`（L44）/`literal_delivery_check`（L73）识别「（{执行者} ）执行器回执中包含字符串「…」」字面验收项并核对当前回执（执行者不符判 fail）；`reconcile_literal_checks`（L111）；`fill_delivery_checks`（L129）经 `rumi_core::protocol::delivery_check_evidence` 自动补 pass（证据「Hub 核对执行回执 {job}：…」）。
  - **建卡校验**：`validate_observable_checks`（L169）拒绝「完成/符合要求/done」等不可观察判据与重复项；`validate_dispatch_spec`（L204）拒 retired executor、四个坐标字段的占位值（待定/最新/tbd/n\a 等）与 input.version=HEAD，校验 ledger 目标。
  - **完成判据**：`completion_gate_error`（L234）前瞻门禁——NotExecuted 不通过；有 pending/待决问题不通过；`owner_closed` 即放行（人工拍板，不要求回执）；派单卡缺当前批次回执不通过；其余走 `acceptance_error`＋`completion_evidence`。`completion_error`（L257）权威读侧：Done 卡以快照为权威（残留 stale/repair 标记不推翻结案），其余走前瞻门禁——全账本只有这一处决定「卡是否完成」。`CompletionVerdict`（L270，complete/reason/terminal/termination）与 `completion_verdict`（L289）：未完成时给终止条件（未执行/用户停止＝terminal；待复核/待拍板/失败/依赖＝可继续；旧 needs_orchestrator 标记不再构成终态）。`acceptance_label`（L366）none/passed/failed/unverified；`acceptance_error`（L384）/`acceptance_item_error`（L406）逐项须 pass 且有证据、不许重复回报；未约定依据不关门，由 `delivery_state.undeclared_results` 点名。
  - **结案确认（方向 B）**：`CLOSURE_OPTION_CLOSE/CLOSURE_OPTION_CONTINUE` 选项常量、`closure_question_id`（`close:{task_id}` 结构化问题号）、`is_closure_confirmation`、`raise_closure_confirmation`（格式化列出未通过项＋参考证据，选项 close/continue，默认 close，allow_input；`bind_closure_confirmation` 只挂现有步骤不新建执行步骤）；`reset_verification_repair` 清旧补验标记（兼容存量卡）、`seed_acceptance_draft` 补齐验收草稿。补验回环（新证据/新回执要求、熔断、编排升级）已移除。
  - **需求与尺寸**：`GOAL_MAX_BYTES: usize = 16 * BYTES_PER_KB`（L499，目标 16KB 硬上限）；`DEFAULT_CARD_GOAL_MAX_CHARS: usize = 4000`（L511）、`CARD_ACCEPTANCE_MAX: usize = 5`（L512）、`CARD_STEPS_MAX: usize = 6`（L513）；`card_goal_max_chars`（L517）优先 rumi.config.json runtime 节＞llm.json＞默认，0＝关闭该条；`split_suggestion`（L559）四条机械判定（目标超字/验收 0 项或 >5/步骤 >6/标题 ≥2 个并列动宾）只回「建议拆」警告不拒绝；`create_split_warning`（L591）；`merge_requirement`（L608）续派追加「新增要求（来源 …）」、旧结论只标 stale 不清空、Done 打回 Planned；`record_requirement`（L662）纯补充不动 goal/验收；`seed_requirement`（L688）阻塞/失败卡拒绝塞种子。
  - **相似与计划**：`similar_request`（L705）整词/单字单元＋子串＋编辑距离 ≤ 最长/4＋双字覆盖率；`STEP_OVERLAP_THRESHOLD: f64 = 0.5`（L786）、`step_overlap`（L793）；`steps_from_plan`（L853）按序号对齐旧步骤、保留起止时间与已完成（除非 redo）、无摘要的 done 降级 Pending、返回 (steps, cursor, kept)；`validate_plan_items`（L959）≤32 步、ID 唯一 ≤80 字节、标题 1–240 字、摘要 ≤400 字、同时只允许一步 InProgress；`validate_plan_results`（L994）计划不得携带验收结论（须走 verify）、派单验收项执行者不可改写。
  - **验收写入**：`apply_acceptance_results`（L1014，cfg(test) 入口）→ `apply_verified_results`（L1022）；`map_verification_results`（L1051）归一匹配、拒未约定/重复项、步骤号校验；`apply_receipt_verification`（L1094）派单卡须携带匹配的 `delivery_state.receipt` 引用、排队/执行中拒收、空结论＋提出人＝`confirm_owner_closure`（人工确认结案即 Done，不要求当前回执，清 pending/补验标记；字段收口单一权威 `apply_owner_closure`）；`fill_readonly_checks`（L1186）「只读」否定性验收按系统工具事件判（有写入 fail、无写入 pass、无事件不臆断）；`save_verification` 落结论、验收补齐则结案确认自动失效、门禁不过则 Paused＋`raise_closure_confirmation` 挂结案确认，`settle_after_verify` 验收全过且步骤清空即自动结案 Done。
- 上下游：依赖 `super::*`、`crate::ledger`（context/control/task_fold/step_summary）、`crate::prompts::review`、`crate::config::runtime`、`crate::agent::model_gateway::ChatConfig`、`rumi_core::protocol`（validate_acceptance_results/delivery_check_evidence/acceptance_checks/PlanMeta/Todo）。被 `lifecycle.rs`、`agent/tools/task.rs`（verify/create）、`hub/jobs.rs`（自动复核）、`task_ops.rs`、`ledger/control.rs` 调用。

### `src/ledger/task/spill.rs`（259 行）

- 读取深度：全文读取（1–259 行；P1 抽离新建文件，内容自 store.rs/record.rs 原样搬移＋调用点改写）。
- 职责：侧车压缩/裁剪与链接维护策略的单一实现处（P1 自 store.rs 抽离）——事件侧车裁剪、外链归一＋去重合并、笔记链接重写；存储原语（锁/原子读写）留在 store.rs，本模块调用它们完成落盘。纯结构重构：账本格式、侧车布局与回放行为不变。
- 关键类型/函数/常量（按功能块）：
  - **侧车裁剪**：`CARD_LIMIT_BYTES: usize = 48 * 1024`（L16，单卡落盘上限 48KB）、`EVENTS_MIN_KEEP: usize = 3`（L18，窗口最少保留 3 条）；`spill_events`（L42，pub(super)，store::save_snapshot 落盘前回调）超限时把最早整条事件移进侧车（预算＝上限−正文−512，单条宽度＝pretty 长度+16；移出的 Running 收成 Done、ended_ms 补 started_ms；只移动不删，`events_archived` 计数；侧车写失败保持原样）。
  - **侧车布局与读写**：侧车 `log/task/event/sidecar/<id>.json`（`event_sidecar` L21/`sidecar_dir` L25），旧平铺 `event/<id>.json`（`legacy_sidecar_path` L29）读兼容；`migrate_legacy_sidecar`（L107）旧平铺搬进 `sidecar/`，两者并存（混版窗口）旧内容并到新文件前面再移除旧文件；`write_sidecar`（L130，先搬迁再追加，tmp+rename 原子写）；`archived_events`（L143，已移出的早期事件按原顺序读回，展示层接在卡内窗口之前）。
  - **外链去重**：`maybe_push_external_link`（L152，自 record.rs 移入；kind 小写、字段 trim，kind/ref/open 任一为空拒收，四字段全同复用已有项）、`merge_external_links`（L177，store::save 回调：盘上旧链接是历史事实沿用，带来的归一去重后追加）、`add_external_link`（L188，卡锁→读当前快照→去重追加→save_locked）。
  - **笔记链接重写**：`note_stem`（L205，剥 `.md` 后缀）；`rewrite_note_links`（L214）笔记改名/合并后逐卡持锁改 `kind=note` 链接（保留 .md 写法、label 同步替换；先无锁扫候选，一次只持一把卡锁，读不到/写不进跳过不打断改名）。
- 上下游：依赖 `super::store`（dir/safe/snapshot_lock/save_locked/load_current/all_disk）、`super::*`（TaskRecord/TaskStep/StepStatus/Serialize）、`rumi_core::protocol::{TaskExternalLink, now_ms}`、`crate::log_err`。被 `store.rs`（spill_events/merge_external_links）、`record.rs`（maybe_push_external_link，经 mod re-export）、`hub/prune.rs`（sidecar_dir/migrate_legacy_sidecar）、`hub/dispatch.rs`/`task_ops.rs`（add_external_link）、`agent/tools/note.rs`（rewrite_note_links）、`client/tui/tasks.rs`（archived_events）调用。

### `src/ledger/task/store.rs`（467 行）

- 读取深度：全文读取（重构前 1–680 行；重构后 1–467 行，删移与调用点改写逐行复核）。
- 职责：任务快照与索引的持久化——每卡 flock、落盘不变量校验、原子写（tmp+rename）、缓存/通知联动、job 归属索引与卡变更 watch。侧车压缩/裁剪与链接维护策略已移入 `spill.rs`（P1），本文件只保留存储原语，落盘前回调 `spill::spill_events`/`spill::merge_external_links`。
- 关键类型/函数/常量（按功能块）：
  - **路径与锁**：`dir`（L12）＝`log/task`；`safe`（L16）id 非空 ≤128 字节、ASCII 字母数字加 `-_.`、不以 `.` 开头；`cron_input`（L25）定时侧严格读（损坏即报错，不静默）；`snapshot_lock`（L46，pub(super)，spill 亦用）每卡 `<id>.lock` flock，注释规定锁序：卡锁→（短暂叶级）缓存锁/SUBSCRIBERS/WAITERS，同线程不得嵌套两把卡锁，持锁内核走 `save_locked`。
  - **写路径**：`save`（L61）取卡锁后与盘上/缓存旧快照合并（filing、historical_fields、legacy_priority 留底；外链经 `spill::merge_external_links` 并入）——过期 Hub 快照不得撤销 CLI 修正；`save_locked`（L82，pub(super)，spill 亦用）补 created_ms、`check_invariants`（L92）：卡号合法、创建时间非零、最新 job 末行已终态（done/accepted/error/failed/cancelled）时卡不得声称 NotExecuted/Planned（`last_job_phase` L121 读 `log/jobs` 末行；写序「先落卡后补 job 行」的合法领先不判矛盾）；`save_snapshot`（L162）filing prepare/append、normalize steps、`spill::spill_events`、`sync_auto_archive`、pretty JSON tmp+rename、`crate::notify::saved`、`ledger::cache::saved`，状态或 dispatch_id 变化时 `notify_watchers`。
  - **读路径与排序**：`load`（L204）→`inspect`（L209，缓存锁内投影，不得再调账本）；`load_current`（L219）按盘上时间戳取新鲜快照；`load_disk`（L227）损坏记 `log_err` 当没有；`by_recent_update`（L242）updated_ms 倒序、同时间 id 升序；`snapshots`（L246）/`matching`（L252）/`all`（L288）/`all_disk`（L292）；`retention_ids`（L272）产物/job 行保留集合——快照仍在原处（含软删/自动收口）即保留，唯一回收路径是归档搬走（archive_moved）；`snapshot_stamp`（L195）。
  - **过程日志与索引**：`append_log`（L318）`<id>.log` JSONL 追加 `{ts,event,step,job_id,note}`；`reject_plan`（L345）计划写入失败留痕；`read_log`（L365）/`read_log_text`（L373）；`owner`（L377）读 `log/task/job/<job_id>`（缓存优先）；`link`（L389）写归属索引并同步缓存。
  - **变更订阅**：`WAITERS`（全局 OnceLock<Mutex<注册表>>，L409）＋`TaskChanges`（L411；`subscribe` L418 引用计数、`changed` L436 tokio watch await、Drop L444 减计数清理）；`notify_watchers`（L459）。
  - **回执评审**：`note_receipt_review`（L135）复核提示写进 Paused 卡 result。
- 上下游：依赖 `tokio::sync::watch`、`super::*`、`super::spill`（spill_events/merge_external_links）、`crate::ledger`（cache/filing/step_summary）、`crate::notify`、`crate::agent::archive`（job_log 解析）、`rumi_core::protocol::{TaskReceiptRef, now_ms}`。被本模块全部文件与 `ledger::{cache,control,run,archive_clean}`、`hub`、`task_ops`（TaskChanges 等卡变更）使用；存储原语（dir/safe/snapshot_lock/save_locked/load_current/all_disk）供 `spill.rs` 调用。

### `src/ledger/task/tests.rs`（1898 行）

- 读取深度：全文读取（重构前基线 1–1760 行，view 分页至 EOF）；P1 新增 3 个测试（L1656/L1711/L1740）与移位后的既有测试行号经 grep 复核。
- 职责：任务账本回归测试，全部用临时数据目录（`std::env::temp_dir`），不碰真实 `~/.rumi`。按测试行为分组概述：
  - **旧数据兼容与迁移**（L6–202、L1625）：checkpoint 旧形态往返、retired dispatch 字段（store_session）可读不可写、4 个 retired 内核键被清而执行器业务键（aide_sessions/workflow_id）保留、auto/done·auto/cancelled 标记迁移不改可见性、归档路径不被误判、旧自由整数优先级仅对不再排期的卡归一 P1 留底（活跃卡/合法档位/AUTO 哨兵不动、幂等）、旧 `"blocked"` 状态 serde alias 读成 Paused 且规范态恰 8 个。
  - **建卡尺寸配置**（`card_goal_max_chars_tests` L204）：默认 4000、llm.json 覆盖、0＝关闭检查、格式错/缺失回落、rumi.config.json runtime 节优先。
  - **需求合并**（`requirement_merge_tests` L264）：追问以「新增要求（来源 …）」落卡正文、原目标/验收不动、同文重复提交幂等、跨来源按空白归一去重。
  - **完成声明门禁**（`completion_claim_guard_tests` L366）：引号例句/问句/快照转述不算声明、表格「示例」列豁免但结果列仍核对、已过验收的卡豁免门禁、未验收卡仍须工具回执。
  - **无步骤卡验收**（`verify_without_steps_tests` L499）：无步骤卡结论落任务级（step=0）并可收口、执行中 acceptance_passed 但 gate_released=false、有步骤卡拒未知步骤号、验收项不匹配回显原文清单（最多 5 条）、0 验收项给补写提示。
  - **验收回环**（`verification_repair_loop_tests`，模块名沿旧称）：无验收项派单有回执即结案/空回执暂停、字面验收核对当前回执（执行者不符 fail/unverified）、内联探针只认实际回执不认「已完成」、README diff 回执重放（缺项不再拒收，挂结案确认）、双字面核对不掩盖无关项、缺验收暂停不进补验回环、续跑轮新回执自动核对通过即结案、start 清上一轮结论、验收未全通过挂结案确认（close/continue 选项、默认 close）且提出人回答「结案」即收口。
  - **交付收口**（`delivery_closure_tests` L1172）：提出人空结论人工结案（有交付即可、无验收项也可）、无当前回执也能人工结案、「全程只读」按写入事件判 pass/fail、无事件记录留 unverified。
  - **单一完成判据**（`single_completion_criterion_tests` L1290）：Done 卡残留 stale/repair 标记不推翻结案、旧协议 Done 缺结构化结论保住结案但不自动收口、干净 Done 自动收口、未结案 stale/补验卡仍被门禁挡、未约定依据不关门（读侧点名）、Done 卡复核交 fail 仍重开（挂结案确认，不再记补验标记）。
  - **计划落卡**（`plan_lands_steps_tests` L1411）：任务 lane 的 Plan 上报写进 steps/cursor/kind=Planned。
  - **保存不变量**（L1464、L1484）：补 created_ms、拒非法 id（空/`../evil`/`a/b`）、已交付末行与 NotExecuted/Planned 矛盾拒落盘（合法过渡与无 job 行放行）。
  - **目录迁移与链接**（L1514–1651、L1792–1843）：工具事件/侧车搬进类型目录并合并混版残留（旧内容在前）、轮次事件不进账本读侧按时间合并、笔记改名只改匹配的 note 链接。
  - **P1 侧车策略兼容**（L1653–1790，spill.rs 抽离回归）：超卡事件整条进侧车且「侧车＋窗口」回放与溢出前逐字节一致、移出的 Running 收 Done、二次溢出顺序保持、卡落盘 ≤48KB；窗口 ≤3 条即使超限也不溢出；save 过期快照合并不丢外链历史不重复（kind/ref 归一去重）、add_external_link 复用已有项且空 ref 拒收。
  - **完成定论**（L1848）：完成→complete+terminal；未执行/用户停止→未完成但 terminal；旧熔断标记不再构成终态；结案确认待决→未完成、等提出人拍板；依赖终态失败→给出解除依赖终止条件且 display_status="blocked"。
- 上下游：依赖 `super::*` 全部转口、`rumi_core::protocol`（AcceptanceResult/TaskStep/Todo/StepStatus）、`crate::ledger::control`（resume_prompt/record）、`crate::task_ops::continue_request`；仅测试编译（`#[cfg(test)]`）。

## 本组要点 · 06b（供主文档）

- **TaskStatus 状态机：执行结束 ≠ 任务结案。** 收敛后 8 态（record.rs L36）：planned/queued/running/paused/done/failed/not_executed/cancelled；旧 `blocked` 经 serde alias 迁移读成 Paused，阻塞细分（待决问题/回执复核/旧编排升级标记/依赖终态失败）由 `is_blocked`（L518）派生，仅展示层 `display_status` 出 "blocked" 标签，落盘不写。`is_execution_terminal`（L95）＝Done|Failed|NotExecuted|Cancelled；`is_closed`（L90）＝Done|Cancelled——失败/未执行的卡执行虽结束但仍待处理，不进「已结案」也不自动收口。
- **单一完成判据。** `completion_error`（rules.rs L257）：Done 卡以快照为权威，残留 stale/补验标记不推翻结案；其余走前瞻门禁 `completion_gate_error`（L234）：无 pending/待决问题、派单卡须有当前批次回执（delivery_dispatch_id==dispatch_id）、验收逐项 pass 且证据非空、无重复依据；未约定依据只由 `delivery_state.undeclared_results` 点名，不关门；`owner_closed`（提出人 verify 空结论或 /close）直接放行，不要求回执。`CompletionVerdict`（L270）给「完成/未完成＋原因＋终止条件」，避免无限 blocked 循环。
- **生命周期与写侧投影。** `on_job_with_acceptance`（lifecycle.rs L249）是唯一 job→卡写入口：归属沿 `log/task/job/<job_id>` 索引与 parent 链解析；`written_status`（L172）在落盘前把 phase 与控制字段归一，读侧（projection.rs）一律回读快照、不再按 `log/jobs` 重算。方向 B：done 但门禁不过→Paused＋补齐验收草稿，等只读复核（参考结论）；复核或 verify 后仍未全通过→`raise_closure_confirmation` 挂结案确认待决，提出人回答「结案」走 `confirm_owner_closure` 收口、「继续处理」保持暂停；无补验回环、新证据禁令、熔断或编排升级。
- **验收回执与证据。** 派单卡验收必须携带 `delivery_state.receipt`（dispatch_id+receipt_id）引用；字面验收项（「回执中包含字符串「…」」）与「全程只读」由 Hub 按真实回执/工具事件自动核对；跨卡账本验收 `ledger:卡=状态`（ledger_receipt.rs，`MAX_TARGETS = 20`，L10）由 Hub 独立回读目标卡快照出证据。验收比对口径 `normalize_check` 写入与门禁共用。
- **读写排序与读侧投影。** 排序统一 updated_ms 倒序、同时间 id 升序（store.rs `by_recent_update` L242；projection.rs 视图同口径）。单卡 `projected` 按盘上时间戳即时回读；列表步骤截断 title 120 / summary 240 字符（projection.rs L18–19）；依赖等待只对 Queued 叠加（Pending 保持排队、Blocked→Paused＋dependency_blocked，显示 blocked）。
- **落盘与容量。** 每卡 flock（`<id>.lock`）→不变量校验→pretty JSON tmp+rename；单卡上限 `CARD_LIMIT_BYTES = 48 * 1024`（spill.rs L16，P1 前位于 store.rs），超限最早事件整条移侧车（最少留 `EVENTS_MIN_KEEP = 3` 条，spill.rs L18），`events_archived` 计数、读时拼回不丢。落盘路径：快照 `log/task/<id>.json`、过程 `log/task/<id>.log`（JSONL）、归属 `log/task/job/<job_id>`、任务工具事件 `log/task/event/tool/<job_id>.jsonl`、事件侧车 `log/task/event/sidecar/<id>.json`、轮次工具事件 `log/t/event/<job_id>.jsonl`；旧平铺位置读写均兼容并自动搬迁合并。
- **依赖与规则校验。** 前置 Done/已删除跳过；NotExecuted/Failed/Cancelled 使依赖卡停止等待（Blocked）；其余 Pending。建卡尺寸只警告不拒绝：目标默认 `DEFAULT_CARD_GOAL_MAX_CHARS = 4000`（rules.rs L511，runtime 配置＞llm.json＞默认，0＝关闭）、验收 `CARD_ACCEPTANCE_MAX = 5`（L512）、步骤 `CARD_STEPS_MAX = 6`（L513）；目标硬上限 `GOAL_MAX_BYTES = 16KB`（L499）；计划 ≤32 步、同时仅一步 InProgress（L959）；步骤重合阈值 `STEP_OVERLAP_THRESHOLD = 0.5`（L786）。优先级 P0/P1/P2＝调度值 2/1/0，`AUTO_PRIORITY = i32::MIN` 哨兵；旧自由整数只对不再排期的卡归一 P1 留底。
- **收口与保留。** 自动收口 `auto_closed`（Done 且证据齐＋步骤清空，或 Cancelled）与归档搬走 `archive_moved` 正交于软删 `deleted`；`retention_ids`：快照仍在原处（含软删/收口）其 job 行与产物一律保留，唯一回收路径是归档清理搬走文件。
