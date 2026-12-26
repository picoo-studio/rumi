# 03 · Agent 工具与提示词

本组覆盖 rumi 的模型工具面与固定提示词层。工具侧由 `src/agent/tools/` 提供内置工具：内置 `rumi_` 工具只剩 `rumi_task`/`rumi_note`/`rumi_cron` 三件（`tool_exists_in_system`），rig 会话桥另加工作区四件编码工具 `read`/`write`/`edit`/`shell`；会话 lane 默认只放 `rumi_task`/`rumi_cron`，其余需 `permissions` 显式授权。旧 `rumi_skill`/`rumi_reach`/`rumi_executor`/`rumi_dsbot` 工具与技能清单注入已移除；跨机命令走 `shell ssh`，执行器目录见 `~/.rumi/executors/<id>/`。每次调用先过 `crate::security::perm::PermissionPolicy`（`rumi.config.json` 的 `permissions` 节，按 session/task lane 区分）；写操作统一路由到 Hub（进程内 dispatch 闭包或 TCP 回落），不自建第二本账。提示词侧 `src/prompts/` 按 mod.rs 头注释明确三层划界：**协议**＝机器可解析的标记与固定 JSON 形状（frozen）、**内核策略**＝由运行时规则固定的文案（如刹车出口、待决先自查、回复口径）、**数据/模板**＝卡内容与人物字段等由数据灌入的文本。

### `src/agent/tools/mod.rs`
- 职责：内置工具注册与 rig 会话工具面的公共入口；负责权限门、lane 选择、工作区根目录约束、shell 参数归一与超时，以及工具描述字节预算测试。
- 关键类型/函数/常量：
  - 自定义工具名须过 CLI 校验 `^[a-zA-Z0-9_-]+$`（`cli_name_ok`）；核心三件工具直接构造为 Rig `DynamicTool`，不再经过本地 Tool trait/Registry 桥。
  - `session_task_origin`：会话来源与锚点（`history_key` 加可选 `source_job_id`）；`task-`／`bg-` 前缀的会话不给任务面，返回 `None`。`current_policy(lane)` 按 `perm::load(data_dir, lane)` 取当前权限。
  - `core_tools_for`：直接为 `rumi_task`、`rumi_note`、`rumi_cron` 构造 Rig `DynamicTool`（先过 `cli_name_ok && policy.allow`），闭包内统一走 `invoke_builtin_async`。
  - `CODING_TOOL_NAMES: [&str; 4] = ["read","write","edit","shell"]`；`tool_exists_in_system` 另认 `rumi_task`、`rumi_note`、`rumi_cron`。
  - `advertised_rig_for_session`：会话工具面；`opts.allow_tools=false` 返回空；否则按 `Lane::for_turn(kind)` 定权限线走 `advertised_rig_for_at`＝`core_tools_for` ＋ `coding_tools_for`；`task_read::Access::for_turn` 成立且 `policy.allow(task_read::NAME)` 时追加 `task_read::rig`，并让同名 `rumi_task` 让位（读侧优先）。`is_session_lane` 判会话线。
  - 权限门三处：广告过滤（`core_tools_for`、`push_coding_tool`、`push_multi_root_coding_tool` 均 `policy.allow`）；执行入口 `invoke_builtin_async`（按 `current_policy(lane)` 复查后直接 async 分派 `cron::call_async`、`note::execute_routed_async` 或 `task::call_async_task_from`，未知/拒绝均失败）；shell 每次执行前再问 `perm::reply(&current_policy(lane), …)` 拿黑名单 denial。
  - 会话 lane 默认只放 `rumi_task`/`rumi_cron`（`default_for_lane`），编码工具要 `permissions.session.allow` 显式放行；会话侧默认由建卡交执行器处理排障与改码（测试 `session_lane_needs_explicit_permission_to_browse_source`）。
  - 工作区根：`coding_roots_from`＝cwd（confine=true）加配置 `tool_roots` 额外只读根；`read` 走多根适配器按 path 选根（`select_root_for_path_arg`），`write`/`edit`/`shell` 用主根；描述经 `scoped_tool_description_for_roots` 写入可见根；目录外错误追加提示（`with_outside_root_guidance`：notes 路径→改用 rumi_note，其余→改用 shell）。
  - `normalize_shell_args`：只认字符串 `command`，兼容 cmd/script 与 argv 数组；`apply_shell_timeout`：`timeout_secs` 缺省 default、上限 max；`waits_with_sleep`：命令段以 `sleep`/`wait` 起头即 refused（`SHELL_WAIT_DENIAL`），回合内不等待。
  - `ToolReply`：`text` 与 `result_type`（`success`／`failure`）；`cli_name_ok` 只认字母数字与 `_-`。
  - 描述预算测试：`BUDGET = [("rumi_task",255,283),("rumi_note",614,630),("rumi_cron",202,208)]`，`TOTAL_BUDGET = 1087`。
- 上下游：use `rig_core`（DynamicTool/ToolAdapter）、`rig_tools`（Read/Write/Edit/Shell/Seen/Root）、`security::perm`、`prompts::tools::workspace`、`agent::shell_timeout`、`agent::task_read`；被 `agent::llm`（会话工具面）与 Hub dispatch 调用。

### `src/agent/tools/cron.rs`
- 职责：`rumi_cron` 工具：对话里查/建改/启停删/运行试跑定时任务。连上 Hub 后读侧（list/show）与增量更新都走 Hub RPC（`CronRead`/`CronPatch`），无连接时才回落本地 `log/cron`；写侧经 Hub 鉴权（`may_manage_cron`：发起人或工作区主人），Hub 在本进程走锁内 dispatch，否则按当前连接 Hub TCP RPC；不自建调度状态。
- 关键类型/函数/常量：
  - `Cron` 实现 `Tool`，name `"rumi_cron"`；描述取 `prompts::tools::cron::DESCRIPTION`。
  - `WAIT: Duration = Duration::from_secs(10)`；超时回执明示「执行状态未知；请先 list/show 核对，不要重发」。
  - `Action` 枚举：List/Show/Create/Update/Run/Dry/Pause/Resume/Delete；schema enum 同名单，`deny_unknown_fields`。
  - `CronToolRequest`：`Put{def,from}`（create 及 TCP 回落时本地合并好的 update）、`Patch{id,patch,from}`（Hub 本地锁内合并防读改写竞争）、`Control{id,action,from}`。
  - `install_hub_dispatch`/`clear_hub_dispatch`：静态 `HUB_DISPATCH` 注入。
  - `resolve_from`：显式 from 须 `valid_source`（长度 1–24、不含 `/`），否则取 `client::saved_name`；不自动冒充创建人。
  - `mutate`：本地 dispatch 优先；有当前 Hub 连接时 Patch 发 `CronPatch` 由 Hub 合并，Control 缺 from 直接报错；仅无连接回落时才本地 `edit::update_def` + `CronSave`。`request`按当前连接（缺失才 `rpc_target`）发 `ClientMsg::CronSave/CronControl`，等 `ServerMsg::Sys` 回执。
- 上下游：use `integrations::cron::edit`（合并/校验同一套；人工通道子命令已移除）、`client::device::rpc_target`、`rumi_core::client::Client`、`prompts::tools::cron`；被 mod.rs 注册、Hub 注入 dispatch。

### `src/agent/tools/hub_link.rs`
- 职责：本机工具共用的「当前活动 Hub 端点」：客户端可能走回落候选或运行期切换 Hub，账本类工具（`rumi_task`/`rumi_note`/`rumi_cron`）必须连实际已连上的 Hub，而不是启动参数里那个。
- 关键类型/函数/常量：`static CURRENT: Mutex<Option<HubCandidate>>`；`normalize_host`（去空白与 `[]`，未指定地址归一为 `127.0.0.1`）；`configure(host, port, token)`（写入当前端点）；`current`（锁内克隆，poison 时返回 None）。
- 上下游：依赖 `crate::client::device::HubCandidate`、std Mutex；被 `agent/tools/{cron,note,task}.rs` 的写路径与测试夹具读写。

### `src/agent/tools/note.rs`
- 职责：`rumi_note` 持久笔记工具，根固定 `{data}/notes/`；write/edit/rename/merge/delete/get/list 七个笔记 action，另有 `decision_list`/`decision_show`/`decision_propose` 三个项目口径卡动作（转 `ledger::decision::execute_in`；只提案与读取，不能确认生效）。edit 用 sha256 乐观并发控制 + 唯一原文替换；rename/merge 同步其他笔记与任务卡上的旧名引用（快照回滚保原子性）；路由：本机 Hub dispatch → 当前连接 Hub（`ClientMsg::Note`；登录/candidate 回落/切链时重配，远端失败不回落本地）→ 仅无连接时本地直写。`list` 回执附带 `hint`/`entry`/`dictionary_entries` 供 TUI 词典与补全投影。
- 关键类型/函数/常量：
  - `WAIT = Duration::from_secs(10)`
  - `MAX_NAME_BYTES: usize = 120`
  - `MAX_CONTENT_BYTES: usize = 32 * 1024`（单篇硬上限，写入拒绝）
  - `WARN_CONTENT_BYTES: usize = 5 * 1024`（软告警：写入照常成功回执带 warn）
  - `MAX_READ_BYTES: usize = 128 * 1024`（get 超此拒绝并提示外部工具写入）
  - `MAX_LIST_ENTRIES: usize = 200`（list 分页页大小）
  - `MAX_NOTES: usize = 500`（篇数硬上限：达到后只允许覆盖已有笔记）
  - `WARN_RULE_BYTES: usize = 5 * 1024`（R- 规则拆篇线）
  - `WARN_PROJECT_BYTES: usize = 5 * 1024`（P- 项目软阈值，超线只报 P- 一条）
  - `WARN_DIR_BYTES: u64 = 4 * 1024 * 1024`（目录总量软预算）
  - 笔记名规则 `valid_name`：首字符字母/数字（排除 `.` 开头与 `..`），其余限字母/数字/空格/`.`/`-`/`_`，≤120 字节，不含 `/` `\` 杜绝路径穿越；落盘补 `.md` 后缀（`file_name`）。注意：代码层不强制 `R-/P-/A-/Archive-` 前缀——该约束写在工具描述（prompts/tools.rs note::DESCRIPTION）里由模型遵守；`prefix_badge`/`is_rule`/`is_archived`（`src/note_name.rs`）只用于分级软提示与排序。
  - `write_note`：非空 content、≤32KB；`edit_note`：`expected_sha256` 须为 64 位 hex 且与当前内容 sha256 一致（大小写不敏感），`replace_unique` 原文须恰好出现一次（含重叠计数），改后不能为空文。
  - `rename_note`：目标存在不覆盖；先 `plan_ref_updates` 再改名+改引用，失败按快照回滚。`merge_notes`：target 已存在且非源之一拒绝；先写目标→同步引用→删源，失败回滚。`delete_note`：只列出 `referenced_by`，不自动改。
  - 引用重写 `rewrite_refs`：`[[名]]`、`note:名`、反引号名、`notes/名.md`（含百分号编码）及边界定界的裸名；`sync_task_links`调 `ledger::task::rewrite_note_links` 同步任务卡 note 链接。
  - 排序 `order_notes`：R- 规则在前、按 frontmatter `priority:` 高→低、同权按名；其余按 mtime 新→旧。`note_links`：frontmatter `links:` 解析 `<kind> <ref>`。list 默认过滤 `Archive-*`（`list_action_in`），offset 分页。
  - 锁：`.rumi.lock` 文件锁（`notes_lock`），edit/rename/merge/delete 独占、get 共享；垃圾文件（`.` 开头、Thumbs.db、desktop.ini）不列不统计。
  - 路由 `execute_routed`/`execute_routed_async`：prefer_remote 时 HUB_DISPATCH→CONNECTION 远端（edit 失败不回落本地，其余仅「远端不可用」类错误回落）→本地 `execute_action_in`。`execute_request_in`是 Hub 侧入口。UI 侧面复用 `list_notes`/`list_notes_with_total`/`read_note`。
- 上下游：use `rumi_core::client/protocol`（Note/NoteResult）、`agent::rule_notes`（frontmatter）、`crate::note_name`（stem/is_rule/is_archived）、`prompts::tools::note`；被 mod.rs 注册、Hub note 派发、TUI 笔记页、prompts/system.rs（notes_dir）使用。

### `src/agent/tools/task_read.rs`
- 职责：会话（chat/foreground）里 `rumi_task` 的读侧实现：board/show/tasks 三个只读 action，按发言人可见性过滤账本（房间只见 room 卡；私信只见自己提出的 dm 卡），非读 action 回落完整任务工具。连上 Hub 后 board/show 经 `ClientMsg::TaskRead` 交 Hub 过滤后回执，避免读本机空账本；也提供 headless `definition`。
- 关键类型/函数/常量：
  - `NAME = "rumi_task"`；`DENIED = "任务不存在，或当前会话无权读取"`（存在性与权限合并报同一文案）。
  - `Access`：`for_turn`要求 `allow_tools && kind∈{chat,foreground} && asker 非空 && history_key 为 room 或 dm-*`；`can_read`：`!deleted && (room ? scope=="room" : scope=="dm" && source.from==asker)`。
  - `Action`（serde tag=action）：Board{query,statuses,delivery,completion,page,size}、Show{task_id,detail,offset}、Tasks{channel,task_id,page,size}；`first_page=1`、`default_list_size=20`。旧 needs_confirmation／acceptance_state（alias acceptance）已随验收链路删除。
  - `parameters`：在 `task::Task.parameters` 基础上把 board/tasks 加进 action enum，追加读侧筛选字段；statuses enum 为 `TaskStatus::all` 三态（todo/doing/done），旧状态名由 `from_name` 兼容映射（planned/queued/paused/blocked/failed/not_executed/cancelled→todo，running/inflight→doing，accepted→done）；size 上限 100。schema 不再广告 `acceptance_state`（专项回归断言无该键）。
  - `read_board`：query 1–120 字、按 id/title/goal 小写字面匹配；page≥1、size 1–100、statuses 非空数组且须是账本认得的状态名（三态规范名与旧状态名都映射到三态再筛），delivery ∈ delivered/awaiting/none；未指定 statuses 时只收「有 query 或未结案」的卡；行内给 status/delivery/complete（完成定论＝卡已结案）；返回 tasks/total/counts_by_status/page/size。
  - `call_if_read`：action 大小写不敏感命中 board/show/tasks 才接管；有当前 Hub 连接时先校验本地权限再发 `ClientMsg::TaskRead`，把 asker/room 交给 Hub `execute_rpc`；本地路径 `resolve_task_record`：`task::projected_if` + `task_ops::resolve_task_alias`，精确新卡优先于缓存的 dispatch 别名（有测试）。
  - `rig(access, task_id)`：读 action 走本文件，其余回落 `invoke_builtin_async(rumi_task,…,Lane::Session)`。
- 上下游：use `ledger::task`（投影/状态）、`prompts::task::task_read`、`security::perm`；子模块 `tasks`；被 `agent/tools/mod.rs`（`task_read::rig` 注册为模型工具）与 `task_read::call_if_read` 调用。

### `src/agent/tools/task_read/tasks.rs`
- 职责：`rumi_task tasks`（按执行器查在途任务）的分页实现：经 Hub 注入的 `TaskLookup` 回调取在途列表，可选按当前卡过滤后分页；不查询操作系统进程。
- 关键类型/函数/常量：`TaskLookup`＝`Arc<dyn Fn(Option<String>) -> Future<Result<Vec<ExecutorTask>,String>>>`；`ExecutorTask{task_id,title,executor,runner}`；`list`：`page>=1、1<=size<=100` 否则报「执行器分页要求…」；无 lookup 报「当前会话没有 Hub 在途任务查询能力」；返回 (页内行, total)。
- 上下游：use `ledger::task::TaskRecord`；lookup 由 `agent::llm::Opts.executor_task_lookup` 注入（Hub 提供）；被 task_read.rs `list_tasks` 调用。

### `src/agent/tools/task.rs`
- 职责：`rumi_task` 完整任务工具：action 目录单一来源、参数校验（建卡门禁）、读侧本地投影（list/board/show/wait）、写侧编码为 `ClientMsg` 经三路由发 Hub；wait 用订阅+轮询观察落盘状态，超时不判失败不重派。
- 关键类型/函数/常量：
  - `WAIT = Duration::from_secs(10)`；`CREATE_RECEIPT_PREFIX = "RUMI_TASK_CREATED "`（create 回执机器前缀）。
  - `Action` 枚举 16 个：Create/Promote/List/Board/Show/Wait/Reassign/Update/Link/Stop/Pause/Cancel/Delete/Resume/Start/Defer。**`ACTION_CATALOG`是 action 名字/标签/参数提示的唯一表**：create(text/assignee)、promote(text/assignee，会话内一条计划升成卡，与 create 同一条建卡通道、不新增卡状态；)、list(可选 status/limit)、board(可选 done_limit)、show(task_id)、wait(task_id)、reassign(task_id/assignee)、update(task_id+要改字段)、link(task_id/kind/reference)、stop(task_id 他卡)、pause(task_id)、cancel(task_id 他卡)、delete(task_id)、resume(task_id)、start(task_id)、defer(task_id+deferred 通用异步复查信息；`clear_deferred=true` 清除)。deferred 支持 work_id/check_tool/check_args/done_when/result_hint/interval_sec/deadline_sec/max_checks/on_blocked，运行时校验后落到现有任务卡；旧 answer／verify 动作已随验收链路删除。parse、schema enum、报错、描述均由此派生。
  - 动作面权限 `action_surface(dir)`：按 task lane allow-list 对 `rumi_task`（整工具）或 `rumi_task/<动作>` 做 glob 匹配；默认 AllowAll 全开；配置写坏（Broken）全拒。`prepare`运行时再查 `surface.allows(action)`，未开放报「action X 未在 permissions.task.allow 开放；当前允许：…」。
  - `TaskArgs`（deny_unknown_fields）：create 可选 `agent_driver={name:"dsh"|"copilot", cwd?}` 走外部 Agent 脚本驱动（仅 schema 与 prepare 白名单校验，缺省走现有 Rumi；不是执行器；编码任务默认 dsh，点名 Copilot 用 copilot）；runner/to/priority/resources 等旧字段只兼容解析不下发 schema；旧 acceptance 字段兼容解析后并入目标正文（不再结构化门禁）。`ShowDetail`9 个字段：title/goal/steps/events/links/delivery_state/delivery_result/dispatch/result（旧 acceptance/acceptance_result/verification_return/pending_confirmation/completion 已移除）。
  - `parameters_for`：schema 只收 action/task_id/confirm/handoff/await_result/text/assignee/depends_on/dispatch/detail/offset，additionalProperties=false；dispatch 对象内 input{reference,version}+output{reference,subject} 必填（`store_session`、`executor` 等退役字段被拒）。旧 acceptance（minItems=1）、acceptance_result（result enum pass/fail/unverified）、receipt（dispatch_id/receipt_id）字段已随验收链路删除；入参仍兼容解析旧 acceptance，并入目标正文。
  - 建卡校验（prepare 内）：`require_create_text`（非空 text；旧验收项非空时并入正文作「核对参考（原验收项）」，供交付对照，不再作建卡门禁）→ `optional_dispatch`（dispatch 可选，有则校验结构）→ `resolve_assignee`（必须显式 assignee，`valid_runner` 或 `owner/device/agent` 设备目标）。priority 缺省 `ledger::task::AUTO_PRIORITY`。`await_result` 只能用于 create/promote 且不与 handoff 同用。旧 `require_create_acceptance`/`require_dispatch` 强制门禁已移除。
  - 建卡入口两道提醒：`missing_create_elements` 检测目标正文缺「改什么／交付物／怎么验收」（`CREATE_ELEMENTS` 同义说法），`similar_open_tasks` 拿 `ledger::task::list_open` 的在途卡比标题/目标（先经 `strip_create_labels` 去掉三要素标签和固定措辞，避免正常卡误撞），`create_entry_reminder` 命中且未带 `confirm=true` 时返回 `PreparedTask::Notice` 的 `phase=needs_confirm` 回执（`created:false`、`hint`、`missing`、`similar_tasks`，提示 `continue` 续卡）；不硬拒，`TaskArgs.confirm`（schema `confirm`，`prompt::CONFIRM`）同参数重调即落卡，旧调用不传 confirm 在无提醒时照常建卡。
  - 自操作防护：reassign/stop/cancel 不能作用于本卡执行轮（`is_current_task` 含 owner 链）；wait 不能等自己（`wait_target`）。旧 `reject_self_verify`（执行者自验拦截）已随验收链路移除。
  - from 解析：`resolve_from`（显式→卡 source.from→连接 owner，`valid_source` 1–24 且不含 `/`）；`resolve_control_from`（显式→task_ctx 卡的 runner（设备目标取 agent 段）→resolve_from）；`resolve_reassign_from`（from 是 rumi 时改取人类发起人/owner）。旧 answer 的 `ensure_answer_owner`/`build_answer`（撤回/已答/question_id+version 校验）已随验收链路移除。
  - 读侧：`SHOW_MAX_BYTES = 8*1024`、`SHOW_FIELD_BYTES = 1536`、`SHOW_DETAIL_PAGE_BYTES = 1024`（源字节页大小，JSON 转义最多 6 倍膨胀）。`show_summary`按优先级装字段（delivery_state/dispatch 不封顶，其余每字段 ≤1536），超预算列 truncated_fields；detail 分页 offset 须落在 char boundary，回 next_offset。`observed_task`结果预览 `PREVIEW_CHARS = 512`。
  - `wait_task_with_poll`：`TaskChanges::subscribe` 唤醒 + 250ms 轮询兜底；结案（Done）或 Todo 且已有交付（`has_delivery`）即返回 observed，Doing 继续等；超时报 `wait_timeout, status:"unknown"`（note 写明执行状态未知、不判失败不重派），不改卡不重派。create+await_result 把等待结果挂 `observation`，保留建卡证据。
  - 写路由 `resolve_task_route`：InProcess（CONNECTION 已 configure）→ HubLocal（HUB_DISPATCH，owner=saved_name 或 DEFAULT_SOURCE）→ PreferredHub（`rpc_target` TCP）。`send_request`编码 TaskCreate/TaskReassign/TaskUpdate/TaskControl（promote 与 create 同参时产出同一个 Create 请求）；create 等 `RUMI_TASK_CREATED ` 前缀 JSON，其余走 `wait_simple_sys`（phase=reassign/update/control）。旧 TaskAnswer/TaskVerify 与 `TASK_VERIFY_RECEIPT` tag（历史遗留、现行代码不读写）已删除。
  - `created_id`/`created_task_id` 校验 `phase=="created"` 且 id `safe`；`session_handoff_create`（会话首轮判 handoff 或超限时按当前来源会话建卡转后台，返回卡号；新建 handoff 可带路由选出的外部 Agent 驱动）；`session_handoff_continue`（判成续办时通过 `TaskToolRequest::Continue` 续到在办卡，不新建第二张）。建卡意图在会话首轮由 `session_route::classify` 判定，不再靠参数里的旧 `handoff` 字段。
- 上下游：use `rumi_core::client::Client`、`rumi_core::protocol::{ClientMsg,ServerMsg,TaskAction}`（`TaskDispatchSpec` 走全路径）、`client::device::{rpc_target,HubCandidate}`、`prompts::task`；`crate::ledger::task`（投影/校验/订阅）与 `task_ops`（resolve/board/links）走全路径；被 mod.rs 两桥、task_read.rs（show_record/parameters 复用）、Hub（install_hub_dispatch/configure/set_owner）调用。

### `src/prompts/mod.rs`
- 职责：prompts 模块入口与三层划界的权威注释：**协议**＝决策 JSON 结构与机器标记（room mention 的 read/write/reply/task、RUMI_COMMIT、cron REPORT），冻结，改动须跑全工作区测试并保持解析兼容（注释中验收 JSON 数组/not_executed/task_statuses 为历史遗留措辞，对应提示词已移除）；**内核策略与口径**＝路由判据、进程证据、会话追问、会话进展、工具反馈、修复指令等，内核固定持有不随执行器调优；**数据**＝执行器 duty/usage/actions、链接规则、session_options、模型钉死、规则笔记、cron 卡内容，运行期可调不在此处（历史遗留、现行代码不读写：旧联想模板与词条已退役）。
- 关键类型/函数/常量：仅 8 个 `pub(crate) mod` 声明：cron/duty/runtime/system/task/task_history/texts/tools（review 已随验收链路移除）。
- 上下游：被 `crate::prompts` 引用；边界详见 docs/MAINTENANCE.md。

### `src/prompts/cron.rs`
- 职责：cron 巡检轮的固定提示词：结论与交付约束（内核策略层）＋运行卡渲染（卡内容本身是数据由集成层传入）；结构化结论由收口时的 Rig typed prompt 抽取。
- 关键类型/函数/常量：
  - `REPORT`（策略层）：要求本轮用自然话写清结论、证据和下一步，不追加机器 JSON；kind 语义见 `CronConclusion`。`CONCLUSION_PROMPT` 是收口抽取器（Rig typed prompt）的指令：只从终稿抽取真实结论，不执行或补造动作。
  - `render_run`：渲染卡模板（标题/目标/正文/来源/类型/范围/禁区/已拍板/步骤，每步 check 渲染为「验收：…」）；固定口径「本轮运行只记入 Cron；不要为本轮或例行跟进创建任务卡」；dry-run 只做标 dry 的步骤、不改数据不建分支不开 PR。
  - `append_report`：progress 必须且只能对应一项已由工具回执验证的交付——`task_id`（本轮实际新建的卡）或 `note`（限 run.output_versions 登记的输出笔记）；Dry 触发禁 progress；建卡成功须在自然话终稿里写出实际新卡号。
  - `watch_triggered_notice`：普通跟进环触发通知。
- 上下游：use `integrations::cron::{CronDef,CronRun,Trigger}`；被 Hub cron 调度侧调用。分层：REPORT 与交付约束属内核策略；render_run 的卡字段值属数据。

### `src/prompts/duty.rs`
- 职责：执行器职责（duty）的装配 helper：内嵌 rumi 默认职责、外部执行器 duty 透传、职责前置拼接与执行器名归一。duty 正文本身是数据层（运行期可调），本文件只是装配逻辑。
- 关键类型/函数/常量：`RUMI_DUTY_PATH = "src/prompts/duties/rumi/duty.md"`（仅 unix）；`EMBEDDED_RUMI_DUTY = include_str!("duties/rumi/duty.md")`；duty 正文要求收尾回执带卡标题链接与结果，并明确「没干完但能独立成事的差距另建新卡独立跟进，主卡按已达成的部分收尾」；`prompt_for`（显式 duty 优先，rumi 执行器用内嵌，其余空；非空 duty 前置「执行器职责：\n…」）；`executor_name`：rumi→RUMI，否则 voice→设备目标 agent 段→runner。
- 上下游：use `rumi_core::protocol::{is_rumi, device_agent_parts, RUMI}`、`std::borrow::Cow`；被 prompts/system.rs（duty_body_in 兜底、executor_scope）与 Hub 执行侧调用。分层：装配属内核策略，duty.md 内容属数据。

### `src/prompts/runtime.rs`
- 职责：运行期会话反馈的固定文案：会话进展播报口径、任务结果历史行、追问包装，以及按需工具装载/旧名纠正/拒绝/缺失/不可用五类工具反馈。全部属内核策略层。
- 关键类型/函数/常量：`IMAGE_ONLY_REQUEST = "请识别图片内容"`；`SESSION_PROGRESS`：只在有新证据/实质阻塞/重要变化时说一句，不播报每个工具、不暴露内部推理；`task_result_history_line`（标题截 40、首行截 80）；`followup_message_text`；`tool_activated_feedback`（已按需装载并声明不是权限拒绝，请原样重发）/`renamed_tool_feedback`（调用名是旧名／裸名但工具在，给规范名让模型重发）/`deferred_tools_block`（按需工具只列名字 schema 未展开，直接按名调用自动装载重试；首报 `unknown or disallowed tool` 属装载步骤不是权限拒绝，不要改用 shell／CLI 或宣布无接口）/`denied_tool_feedback`/`missing_tool_feedback`/`unavailable_tool_feedback`。
- 上下游：use `crate::clip_head`；被 agent::llm、followup、工具装载层调用。

### `src/prompts/system.rs`
- 职责：系统提示词组装中心：开场 8KiB 只含规则笔记块与常驻 `A-`/`R-` 目录（技能清单注入已随 `rumi_skill` 移除）；仓库根 AGENTS.md 正文不经这一节，追加在任务提示词之后、不占这 8KiB。房间点名决策 prompt（ROOM_MENTION）、会话追问、进程证据；按轮类型决定回复口径是否附加。所有分区经 `sections` 统一拼接：固定顺序、空区跳过、标题统一二级（`##`），`# ` 一级标题不进入拼装结果。
- 关键类型/函数/常量：
  - `PREAMBLE_LINE`：「你是 rumi。」；`OPENING_MAX_BYTES = 8 * 1024`（开场静态注入硬上限：规则正文 > 常驻目录，超限按此优先级反截）；`RULE_NOTES_HEADER`/`RULE_NOTES_HINT`、`RULE_INDEX_HEADER`/`RULE_INDEX_HINT`、`NOTE_PARA_BLOCK`。
  - 技能清单注入已随 `rumi_skill` 移除：开场只拼规则笔记与常驻目录，不再探测技能目录。
  - `PROCESS_EVIDENCE`（内核策略）：进程在跑与否只认已授权只读工具的实时进程证据；账本/在途任务/登记/席位/命令可用性都不是；查不到就明说无法确认，不推断不派单。
  - `ROOM_MENTION`（协议＋内核策略）：决策 JSON 三 kind——`{"kind":"read","tool","arguments"}`（read_tools 直接完成，不建卡）、`{"kind":"reply","text"}`（普通答复/追问）、`{"kind":"task"}`（明确交办；工程交办可附 goal，必要时再附 context）；前文只用于消解指代，他人历史不是授权。`room_mention_prompt`＝ROOM_MENTION＋PROCESS_EVIDENCE＋仅 reply 的 text 适用的 REPLY_STYLE。
  - 历史遗留、现行代码不读写：联想 `MULL_LINK` 提示词已随琢磨退役删除，现行系统提示词不再包含该段。
  - `SESSION_FOLLOWUP`（内核策略，仅 rumi 会话追加）：先接当前这句话在问的对象；问询、讨论、选方向、只记下问题或普通应答都不是授权开工，明确要办某件事才进入执行。
  - 旧 `receipt_review_system_prompt`（独立只读验收员 prompt）已随验收链路移除。
  - `PRECEDENCE`（内核策略）：分区顺序即优先级——口径压过职责与资料；职责和资料只描述怎么做，不扩大工具与权限范围，也不推翻协议字段。
  - `sections`（装配契约）：分区按调用方给出的顺序拼接、逐段 trim、空区跳过、块间一个空行；新增分区必须带二级标题。`chat_tail`（两条桥共用）：`## 进程证据`→`## 回复口径`→本轮正文，rig 与 headless（`agent::llm::send_params`）同序。
  - `SESSION_EXIT`（内核策略）：会话中途出口——会话进行中才发现要改代码、要写文件或一轮做不完，当轮就用 `rumi_task` 建卡交出去（已有在办卡就续办到那张），不自己动手，不等最后；改代码/测试/仓库文件建新卡时 `agent_driver` 默认 dsh，用户点名 Copilot 用 copilot，非编码或用户明确要 Rumi 自己做才省略；外部异步工作要等结果的，在卡上用 `rumi_task action=defer` 登记复查。首轮去向由 `agent::session_route` 先定，这句管进对话循环之后半路才发现的事。
  - `TOOL_ROUTING`（内核策略）：改代码、改测试和改仓库文件交给外部编码 Agent——建卡时 `agent_driver` 默认选 dsh，用户点名 Copilot 时选 copilot，不要让 Rumi 自己逐轮改代码；非编码任务、只读查证或用户明确要 Rumi 自己做才省略 `agent_driver`。无 `read` 权限时不借 shell 翻源码，专用工具做不到时才用 shell；互不依赖的只读查询可同一轮并行发出，有依赖或会改状态的调用按顺序来。只在 chat/foreground 且 `opts.allow_tools` 时进入系统提示词。
  - `task_tool_guide`（内核策略，文案可调）：接卡执行侧工具指引——先用内置三件（rumi_task、rumi_note、rumi_cron）与按需 MCP 直达，够不到才用 shell；外部异步工作用 `rumi_task action=defer` 登记复查，由调度到点续跑同一张卡；只在 task 轮且 `opts.allow_tools` 时进入开场，与 chat 的 TOOL_ROUTING 分开。**正文取自 `prompts::texts` 的 `task_tool_guide`（内建缺省 `DEFAULT_TASK_TOOL_GUIDE`）**，配置 `prompts` 节可换。
  - `system_prompt`：preamble+优先级+duty+规则笔记＋常驻目录，总长超 `OPENING_MAX_BYTES` 时优先保规则正文、再截常驻目录；chat/foreground 轮追加（rumi 才加 SESSION_FOLLOWUP）+SELF_CHECK_RULE+DECISION_DEFAULT_RULE+TOOL_ROUTING+SESSION_EXIT+`## 进程证据`+`## 回复口径`＋REPLY_STYLE。**REPLY_STYLE 本体在 `src/presentation/reply.rs`，task 轮不附加**。
  - `compose_prompt`/`rule_notes_block`（cap=config.rule_notes_preamble_max_chars，scope 缺省执行器名）/`duty_body_in`（opts.duty→盘上 duty→内嵌）/`executor_scope`（rumi-tui 归一到 RUMI）/`for_chat_reply`（kind∈{chat,foreground}）。
- 上下游：use `agent::llm::Opts`、`agent::model_gateway::ChatConfig`、`agent::tools::note`、`crate::executor`、`presentation::REPLY_STYLE`、`prompts::duty`、`agent::rule_notes`、`prompts::texts`；被 agent::llm 各轮与 Hub 房间路由调用。

### `src/prompts/task_history.rs`
- 职责：任务执行历史回放成会话行的格式化：任务卡（标题/目标/原始需求/需求更新）、追问、确认回答、未完成轮、结论、工具批次摘要。内核策略层的固定格式（记录内容本身是数据）。
- 关键类型/函数/常量：`card(record)`：「任务卡 {id}」+标题/目标/原始需求（与 goal 不同才写）/逐条需求更新；`followup`「追问：…」；`confirmation_answer`；`incomplete`「（这一轮未完成：{phase}）」；`conclusion`「当前结论：…」；`tool_batch`「执行记录：」+可省略前 N 条+逐工具行。
- 上下游：use `ledger::task::TaskRecord`；被聊天/执行归档回放（agent::archive、Hub 回放）调用。

### `src/prompts/task.rs`
- 职责：task 相关提示词单一入口：工具描述/action 说明/字段提示、刹车出口、交付拼装（task_acceptance_assemble）、追问/续跑包装、读侧（task_read）描述。action 名单不复制，由 tools/task.rs 的 ACTION_CATALOG 派生传入。
- **执行器收工提示的两条协议**——(1) TODO 写回二选一：勾选完成＋摘要，或登记 `no_change`＋具体理由＋依据（文件:行/测试名/命令输出），消除「自由文本说无新改动而 TODO 仍空」；写回通道有二：有计划上报工具走计划上报，**命令式执行器（无计划上报工具）走回执 `RUMI_SELFCHECK.todos` 字段**（按 n/title 匹配已有步骤，completed/skipped 须带 summary、no_change 须带依据，不新建不删除步骤）；(2) 交付前固定自验阶段（跑相关测试、`git stash` 实测基线、核对交付物在盘且与目标一致），结果以 `RUMI_SELFCHECK {json}` 结构化标记进入回执（tests_passed/baseline_passed/diff_note/artifacts/commit/command/no_change/todos），供 Hub 收尾与追溯直接读取，基线以实测为准、不引用历史报告数字。旧验收/确认链路描述已移除或标注为历史遗留。
- 关键类型/函数/常量：
  - 字段提示常量（内核策略）：`DETAIL`、`HANDOFF`（「只回卡号时 true」）、`AWAIT_RESULT`、`ASSIGNEE`、`DEPENDS_ON`、`OUTPUT_REFERENCE`（「worktree:相对路径（本卡 worktree 内的产物坐标）」）、`OFFSET`、`CONFIRM`（建卡确认参数 `confirm=true` 的字段提示：回执提示缺三要素或撞在途卡时同参数重调才落卡，例外路径不硬拒）；`SELF_REPO_CARD_RULE` 建卡改 Rumi 本仓库读 `AGENTS.md`，`CREATE_CONFIRM_RULE` 是描述里的「缺三要素/重复需confirm」短句。旧 `ACCEPTANCE`/`RECEIPT`/`ACCEPTANCE_RESULT` 字段提示已随验收链路移除。
  - `tool_description(labels, wait_included)`：标签拼接＋「wait 超时不判失败、不重派。」；`action_description(entries)`：同参数提示的动作合并成组（如 show/wait: task_id）。
  - `mod task_read`：读侧 DESCRIPTION/QUERY/STATUSES（三态 todo/doing/done，旧状态名按映射归入；未指定 query/statuses 不列 done）/DELIVERY（delivered/awaiting/none）/COMPLETION（true 已收尾/false 未完成）/CHANNEL（不查询操作系统进程）。旧 NEEDS_CONFIRMATION/ACCEPTANCE 已移除。
  - `HANDOFF_CONTINUATION`：按原目标续交不从头重跑。
  - 旧 `NOT_EXECUTED_INSTRUCTION`（not_executed 出口提示）已随验收链路移除；not_executed 现仅作为交付/状态数据概念存在于 ledger 与 jobs。
  - `TASK_CONTROL_EXIT`（内核策略）：停本卡结束本轮由人工 /stop；停他卡仅当 enum 提供 stop/cancel。
  - `llm_prompt_for`：房间/私信频道+最近 8 条消息（from 截 32、text 截 180）+当前消息。
  - `task_acceptance_assemble(base, brief, has_dispatch, agents_md)`：文案取 `prompts::texts`（`delivery_dispatch`/`delivery_plain`/`interactive_acceptance`/`self_check`），同 `task_acceptance_assemble_with(texts, …)`（单测用内建缺省）。有派单时要求变更前基线、worktree 相对坐标、可回读证据、收工 TODO 二选一写回（计划上报或回执 `RUMI_SELFCHECK.todos`）；`worktree:` 且有派单时附交付前自验 `RUMI_SELFCHECK {tests_passed,baseline_passed,diff_note,artifacts,commit,command,todos,no_change}` 契约＋RUMI_COMMIT 契约 `RUMI_COMMIT {"sha","files","message"}`（协议）＋隔离数据目录验证；无派单时只要求回执写清实际做了什么；末尾统一附 TASK_CONTROL_EXIT，再附 dispatch.input 正文。
  - **仓库根 AGENTS.md 正文注入**：`agents_md` 由 `ledger::context::assemble` 经 `repo_policy::agents_md(cwd)` 传入（`cwd` 在 Git 工作树里且仓库根有 AGENTS.md 才给，不在代码仓库里的卡为 `None`）；`agents_section`在既有要点之后追加 `\n\n仓库根 AGENTS.md（原文）：\n{正文}`，不管有没有 dispatch、是不是 `worktree:` 交付都带；超 `AGENTS_MD_MAX_BYTES`（8KiB）按字节截断到 char boundary 并附「截断在第 N 行、第 X 字节 / 共 Y 字节」标记，不占开场 8KiB 预算，不挤掉技能清单与已有要点；空正文不出段。旧 `ledger:` 逐卡验收分派已移除。
  - `INTERACTIVE_ACCEPTANCE_RULE`（模板级固定句，与 `AGENTS_READ_RULE` 同层）：交互类改动（输入框、粘贴、TUI）的验收要求「实机操作一次的可见现象；编译与单测通过不算完成」，对所有 task lane 卡生效（有无派单都在），不靠卡目标临时写；文案在 `prompts::texts` 的 `interactive_acceptance`（内建缺省 `DEFAULT_INTERACTIVE_ACCEPTANCE`）。
  - `resume_prompt`/`continue_request_prompt`/`merged_followup`。旧 `append_verification_return_reference`/`append_reopen_checks_reference`/`confirmation_answer_header/footer/option`（确认回答包装）已随确认链路移除。
- 上下游：use `rumi_core::protocol::{Line,Scope}`；被 tools/task.rs、tools/task_read.rs、Hub jobs（交付拼装/续跑）、房间路由调用。

### `src/prompts/texts.rs`
- 职责：可调提示词文案层：从 `{data}/rumi.config.json` 的 `prompts` 节现读六条文案（接卡侧内置工具速查、交互类改动验收句、有/无 dispatch 交付格式、自检句、建卡缺三要素提示模板），提示词模块只留装配骨架；每次装配现读，改完配置下一轮即生效。机器协议（`RUMI_SELFCHECK`／`RUMI_COMMIT` 的 JSON 形状）不在这里，属冻结面。
- 关键类型/函数/常量：`DEFAULT_TASK_TOOL_GUIDE`／`DEFAULT_INTERACTIVE_ACCEPTANCE`／`DEFAULT_DELIVERY_DISPATCH`／`DEFAULT_DELIVERY_PLAIN`／`DEFAULT_SELF_CHECK`／`DEFAULT_CREATE_REMINDER`（模板里的 `{verb}`／`{reasons}` 由调用方替换）；`PromptTexts`（`deny_unknown_fields` 六个字段全必填）；`PromptTexts::builtin`（内建缺省整表）；`texts_in(dir)`／`texts`（当前数据目录）；节缺失→缺省，非法（缺字段／空串／多写字段）→ 提示一次并**整表**回退缺省，不做逐条特判。
- 上下游：use `serde::Deserialize`、`crate::config::{section,PROMPTS}`；被 `prompts::system`（task_tool_guide）、`prompts::task`（四条）、`agent::tools::task`（create_reminder）调用。

### `src/prompts/tools.rs`
- 职责：工具描述与参数说明的固定文案库，按工具分三个子模块：note、cron、workspace；技能（skill）与 reach 子模块已随对应工具移除。属内核策略层（描述是内核固定的工具契约口径）。
- 关键类型/函数/常量：
  - `mod note`：DESCRIPTION＝「管理持久笔记。`Rule-`＝Rules 硬规矩，全文注入；`R-`＝Resources 参考资料，不注入；`P-`＝Projects；`A-`＝Areas，注入 summary 作索引（索引不是口径，动手前读全文）；`Archive-`＝Archives，不注入。新建或改名前先 list 对齐既有族；分类按「我现在和它的关系」不按学科主题；命名 `<前缀>-<域>-<主题>`，同族合并，新增域先问用户。其余笔记自由正文，自动沉淀与召回。单篇 32KB 硬拒。」＋ACTION/NAME/NEW_NAME/SOURCES/TARGET/CONTENT/OLD_TEXT/EXPECTED_SHA256（「edit 必填：先 get，原样传入该次回执的 sha256」）/NEW_TEXT。
  - `mod cron`：DESCRIPTION（list/show/create/update/run/dry/pause/resume/delete；到点后台跑完，有结果才汇报；仅发起人或主人可改删；machine 缺省本机；dry 只分析）＋ACTION/ID/FROM/DEF（单轮时间预算、创建前静态可运行性校验）/PATCH。
  - `mod workspace`：`NOTES_PATH_HINT`（「~/.rumi/notes 下路径请改用 rumi_note get/write。」）、`OUTSIDE_ROOT_HINT`（「其余目录外路径请改用 shell。」）、`SHELL_OBJECT_REQUIRED`/`SHELL_COMMAND_REQUIRED`；`scoped_description(base, roots)`：根目录写进描述＋「此限制不是安全边界」；`shell(default_secs, max_secs, session)`：sh -c 执行、默认/最大超时，session lane 注明同受 allow 名单与黑名单约束。
- 上下游：workspace 子模块 use `std::path::PathBuf`；被 tools/note.rs、tools/cron.rs、tools/mod.rs（编码工具描述与 shell 报错）引用。
