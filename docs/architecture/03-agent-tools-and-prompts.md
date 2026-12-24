# 03 · Agent 工具与提示词

本组覆盖 rumi 的模型工具面与固定提示词层。工具侧由 `src/agent/tools/` 提供内置工具：headless 桥（LLM CLI `session.create`）广告 `rumi_task`/`rumi_note`/`rumi_cron`/`rumi_skill`/`rumi_dsbot`/`rumi_reach` 六件核心工具，rig 会话桥另加 `rumi_executor` 与工作区五件编码工具 `read`/`write`/`edit`/`search`/`shell`（search 为本地扩展版；会话 lane 默认权限不含 `read`/`search`，显式授权后同样可用）。每次调用先过 `crate::security::perm::PermissionPolicy`（`rumi.config.json` 的 `permissions` 节，按 session/task lane 区分）；写操作统一路由到 Hub（进程内 dispatch 闭包或 TCP 回落），不自建第二本账。提示词侧 `src/prompts/` 按 mod.rs 头注释明确三层划界：**协议**（决策 JSON、机器标记，冻结）、**内核策略与口径**（路由判据、进程证据、修复指令等内核固定持有）、**数据**（duty/usage、链接规则、规则笔记、cron 卡内容等运行期可调，不在 prompts 维护）。回复口径常量 `REPLY_STYLE` 定义在 `src/presentation/reply.rs:1`，prompts/system.rs 仅引用拼装。

### `src/agent/tools/mod.rs`（1423 行）
- 读取深度：部分读取（注册表、广告面与描述预算段；其余未逐行）
- 职责：本地工具注册与两条执行桥（headless CLI 协议 v3 与 rig 会话）的公共入口；负责权限门、lane 选择、工作区根目录约束、shell 参数归一与超时、让位后写锁拒绝，以及工具描述字节预算测试。
- 关键类型/函数/常量：
  - `trait Tool`（L33）：`name/description/parameters/call`，另有 `call_task(args, task_ctx)` 默认转发；工具名须过 CLI 校验 `^[a-zA-Z0-9_-]+$`（`cli_name_ok` L931）。
  - `SESSION_TASK`（L50）：会话 sid→任务 id 进程内绑定（`register_session_task` L54 / `unregister_session_task` / `session_task`），查不到 fail open。
  - `Registry`（L72）：先注册的同名工具保留；`definitions(policy)` 只导出 `cli_name_ok && policy.allow` 的工具。
  - `core_builtin()`（L118）：注册 `task::Task`、`note::Note`、`cron::Cron`、`skill::Skill`、`dsbot::Dsbot`、`reach::Reach` 六件；`advertised_for(policy)`（L207）生成 headless `session.create` 的 tools 数组。
  - `CODING_TOOL_NAMES: [&str; 5] = ["read","write","edit","search","shell"]`（L132）；`tool_exists_in_system` 另认 `executor::NAME`。
  - `advertised_rig_for_session`（L143）：会话桥工具面；`task_read::Access::for_turn` 成立时按 policy 追加 `executor::rig()` 并用 `task_read::rig()` 替换同名 `rumi_task`（读侧优先）。`advertised_rig_for_session_with_policy`（L229）：`allow_tools=false` 返回空；否则按 `Lane::for_turn(kind)` 定权限线走 `advertised_rig_for_at`（旧 RECEIPT_REVIEW 只读工具面已随验收链路移除）。
  - 权限门三处：广告过滤（`rig_tools_for` L402、`push_coding_tool` L679、`push_multi_root_coding_tool` L576 均 `policy.allow`）；执行入口 `invoke`（L1043，先 `policy.allow` 再查注册表，未知/拒绝均不 `call`）；shell 每次执行前再问 `perm::reply(&current_policy(lane), …)` 拿黑名单 denial。`invoke_builtin_async`（L1066）对 `rumi_task` 走 `task::call_async_task`。
  - 让位写锁：`push_coding_tool` 内对 `shell|write|edit` 查 `followup::write_lock(job_id)`，命中即 refused（两个 job 不能改同一 checkout）。
  - 会话 lane 默认权限不含 `read`/`search`（`default_for_lane`），需要时由 `permissions.session.allow` 显式放行；会话侧默认由建卡交执行器处理排障与改码（测试 `session_lane_needs_explicit_permission_to_browse_source`）。
  - 工作区根：`coding_roots_from`（L547）＝cwd（confine=true）+ 配置 `tool_roots` 额外只读根；read/search 多根适配器按 path 选根（`select_root_for_path_arg` L621），目录外错误追加提示（`with_outside_root_guidance` L751：notes 路径→改用 rumi_note，其余→改用 shell）。
  - `normalize_shell_args`（L881）：只认字符串 `command`，兼容 cmd/script 与 argv 数组；`apply_shell_timeout`（L913）：`timeout_secs` 缺省 default、上限 max；`waits_with_sleep`（L937）：命令段以 `sleep`/`wait` 起头即 refused（`SHELL_WAIT_DENIAL`），回合内不等待。
  - `handle_event`（L1231）：协议 v3 `external_tool.requested`→`session.tools.handlePendingToolCall`；校验 sid/requestId/toolName；`read_access` 命中时 executor/task_read 走会话读路径，否则按 lane `invoke_builtin`；无 lane 报 `HEADLESS_TOOLS_DISABLED = "当前执行会话未启用该工具"`（L1229）。
  - `ToolReply`（L987 附近）：`result_type` "success"/"failure"，`wire()` 输出 `textResultForLlm/resultType/isError/content[/error]`（rmcp 格式）。
  - 描述预算测试（L1222）：`BUDGET = [("rumi_task",200,216),("rumi_note",271,288),("rumi_executor",256,272),("rumi_cron",202,208),("rumi_skill",179,192),("rumi_reach",163,176)]`（L1318），`TOTAL_BUDGET = 1290`（L1327）；task schema 测试上限 2800 字节（L347 附近）。
- 上下游：use `rig_core`（DynamicTool/ToolAdapter）、`rig_tools`（Read/Write/Edit/Shell/Seen/Root）、`rmcp`、`security::perm`、`prompts::tools::workspace`、`agent::shell_timeout`、`agent::followup`；被 `agent::llm`（会话工具面）、headless 执行协议（handle_event）、`hub`（install dispatch）调用。

### `src/agent/tools/cron.rs`（370 行）
- 读取深度：全文读取（1–246 行）
- 职责：`rumi_cron` 工具：对话里查/建改/启停删/运行试跑定时任务。连上 Hub 后读侧（list/show）与增量更新都走 Hub RPC（`CronRead`/`CronPatch`），无连接时才回落本地 `log/cron`；写侧经 Hub 鉴权（`may_manage_cron`：发起人或工作区主人），Hub 在本进程走锁内 dispatch，否则按当前连接 Hub TCP RPC；不自建调度状态。
- 关键类型/函数/常量：
  - `Cron` 实现 `Tool`，name `"rumi_cron"`；描述取 `prompts::tools::cron::DESCRIPTION`。
  - `WAIT: Duration = Duration::from_secs(10)`（L25）；超时回执明示「执行状态未知；请先 list/show 核对，不要重发」。
  - `Action` 枚举（L60）：List/Show/Create/Update/Run/Dry/Pause/Resume/Delete；schema enum 同名单，`deny_unknown_fields`。
  - `CronToolRequest`（L31）：`Put{def,from}`（create 及 TCP 回落时本地合并好的 update）、`Patch{id,patch,from}`（Hub 本地锁内合并防读改写竞争）、`Control{id,action,from}`。
  - `install_hub_dispatch`/`clear_hub_dispatch`（L47/L51）：静态 `HUB_DISPATCH` 注入。
  - `resolve_from`（L172）：显式 from 须 `valid_source`（长度 1–24、不含 `/`），否则取 `client::saved_name()`；不自动冒充创建人。
  - `mutate`（L186）：本地 dispatch 优先；有当前 Hub 连接时 Patch 发 `CronPatch` 由 Hub 合并，Control 缺 from 直接报错；仅无连接回落时才本地 `edit::update_def` + `CronSave`。`request`（L217）按当前连接（缺失才 `rpc_target`）发 `ClientMsg::CronSave/CronControl`，等 `ServerMsg::Sys` 回执。
- 上下游：use `integrations::cron::edit`（与人工通道 `rumi channel cron` 同一套合并/校验）、`client::device::rpc_target`、`rumi_core::client::Client`、`prompts::tools::cron`；被 mod.rs 注册、Hub 注入 dispatch。

### `src/agent/tools/executor.rs`（427 行）
- 读取深度：全文读取（1–504 行）
- 职责：`rumi_executor` 工具：登记/查看/维护执行身份（list/get/create/update/archive），以及主人专属的运行配置面（help/files/config/configure/restore/test）。只负责工具接口与权限；实际运行位置由 Hub 决定，业务查询走执行器自己的 MCP 工具。点名对话（`Opts.executor_action_prepare` 回调存在，仅主人身份且执行器有登记动作）另广告 `prepare_action`：把写动作草稿准备经 `LocalJobEvent::ExecutorActionPrepare` 交回 Hub（`prepare_executor_action_from_session`），复用执行器动作两阶段主人确认；动作授权仍按 `executor_action/<id>/<name>`。
- 关键类型/函数/常量：
  - `NAME = "rumi_executor"`（L17）、`MANAGE = "rumi_executor/manage"`（L15）、`CONFIGURE = "rumi_executor/configure"`（L16）；DESCRIPTION（L17）：「登记、查看或维护任务执行身份。执行器的业务查询使用其 MCP 工具；明确交办使用 rumi_task 的 assignee。」
  - schema action enum（L52）：`["list","get","create","update","archive"]`——configure/files/config/restore/help/test 不在模型 schema，只走主人会话通道。
  - 权限判定 `execute`（L205）：先 `require(policy, NAME)`；`process` 只接受主人的 create/configure；`runtime` 只接受主人的 configure；`path` 只用于 files、`version` 只用于 update。管理动作 `manage()`：主人且 `policy.allow(CONFIGURE)` 放行，否则要求 `MANAGE`。files/config/restore/configure/help 分支均 `owner` 守卫 + `require(CONFIGURE)`。create 只登记身份与运行方式，带 duty/display_name 等字段报错改用 update；create 带 process 另需 CONFIGURE。
  - `call`（Tool impl）用 `Lane::Task`；`call_session`（L77）用 `Lane::Session`；`owner_session`（L176）主人通道，`test` 需 NAME+CONFIGURE 双授权后 `executor::test_runtime`。
  - `session_args`（L148）：解析 `executor configure ID <runtime JSON>`、list/files/get/config/test/restore 等人工命令；`SESSION_USAGE`（L138）、`HEADLESS_HELP`（L141，headless command 按 argv 原样传递不经 shell、默认不注入 MCP；version 是探活命令 argv，`[]` 清除）。
  - 测试覆盖：只读授权不授予管理（get 可、update 拒）；配置往返保留未管理字段且 manifest 权限 0o600；files 不跟随符号链接、拒绝 `..` 逃逸；python adapter 拒绝目录外脚本。
- 上下游：use `crate::executor`（identities/identity_with_duty/create_identity/change_identity/test_runtime）、`executor::configuration`（files/read/set/restore）、`security::perm`；被 mod.rs 会话桥（`rig()` L79）与 CLI `rumi executor` 通道调用。

### `src/agent/tools/hub_link.rs`（35 行）
- 读取深度：全文读取（1–35 行）。
- 职责：本机工具共用的「当前活动 Hub 端点」：客户端可能走回落候选或运行期切换 Hub，账本类工具（`rumi_task`/`rumi_note`/`rumi_cron`）必须连实际已连上的 Hub，而不是启动参数里那个。
- 关键类型/函数/常量：`static CURRENT: Mutex<Option<HubCandidate>>`（L13）；`normalize_host`（L15，去空白与 `[]`，未指定地址归一为 `127.0.0.1`）；`configure(host, port, token)`（L24，写入当前端点）；`current()`（L36，锁内克隆，poison 时返回 None）。
- 上下游：依赖 `crate::client::device::HubCandidate`、std Mutex；被 `agent/tools/{cron,note,task}.rs` 的写路径与测试夹具读写。

### `src/agent/tools/note.rs`（1616 行）
- 读取深度：全文读取（1–2115 行）
- 职责：`rumi_note` 持久笔记工具，根固定 `{data}/notes/`；write/edit/rename/merge/delete/get/list 七个 action。edit 用 sha256 乐观并发控制 + 唯一原文替换；rename/merge 同步其他笔记与任务卡上的旧名引用（快照回滚保原子性）；路由：本机 Hub dispatch → 当前连接 Hub（`ClientMsg::Note`；登录/candidate 回落/切链时重配，远端失败不回落本地）→ 仅无连接时本地直写。`list` 回执附带 `hint`/`entry`/`dictionary_entries` 供 TUI 词典与补全投影。
- 关键类型/函数/常量（实测值+行号）：
  - `WAIT = Duration::from_secs(10)`（L26）
  - `MAX_NAME_BYTES: usize = 120`（L44）
  - `MAX_CONTENT_BYTES: usize = 32 * 1024`（L46，单篇硬上限，写入拒绝）
  - `WARN_CONTENT_BYTES: usize = 5 * 1024`（L48，软告警：写入照常成功回执带 warn）
  - `MAX_READ_BYTES: usize = 128 * 1024`（L49，get 超此拒绝并提示外部工具写入）
  - `MAX_LIST_ENTRIES: usize = 200`（L50，list 分页页大小）
  - `MAX_NOTES: usize = 500`（L52，篇数硬上限：达到后只允许覆盖已有笔记）
  - `WARN_RULE_BYTES: usize = 5 * 1024`（L54，R- 规则拆篇线）
  - `WARN_PROJECT_BYTES: usize = 5 * 1024`（L56，P- 项目软阈值，超线只报 P- 一条）
  - `WARN_DIR_BYTES: u64 = 4 * 1024 * 1024`（L58，目录总量软预算）
  - 笔记名规则 `valid_name`（L99）：首字符字母/数字（排除 `.` 开头与 `..`），其余限字母/数字/空格/`.`/`-`/`_`，≤120 字节，不含 `/` `\` 杜绝路径穿越；落盘补 `.md` 后缀（`file_name` L110）。注意：代码层不强制 `R-/P-/A-/Archive-` 前缀——该约束写在工具描述（prompts/tools.rs note::DESCRIPTION）里由模型遵守；`is_rule_name`/`is_project_name`（L222/L228）只用于分级软提示。
  - `write_note`（L167）：非空 content、≤32KB；`edit_note`（L289）：`expected_sha256` 须为 64 位 hex 且与当前内容 sha256 一致（大小写不敏感），`replace_unique` 原文须恰好出现一次（含重叠计数），改后不能为空文。
  - `rename_note`（L607）：目标存在不覆盖；先 `plan_ref_updates` 再改名+改引用，失败按快照回滚。`merge_notes`（L677）：target 已存在且非源之一拒绝；先写目标→同步引用→删源，失败回滚。`delete_note`：只列出 `referenced_by`，不自动改。
  - 引用重写 `rewrite_refs`（L857 附近）：`[[名]]`、`note:名`、反引号名、`notes/名.md`（含百分号编码）及边界定界的裸名；`sync_task_links`（L1169 附近）调 `ledger::task::rewrite_note_links` 同步任务卡 note 链接。
  - 排序 `order_notes`（L985）：R- 规则在前、按 frontmatter `priority:` 高→低、同权按名；其余按 mtime 新→旧。`note_links`（L1006）：frontmatter `links:` 解析 `<kind> <ref>`。list 默认过滤 `Archive-*`（`list_action_in` L878 附近），offset 分页。
  - 锁：`.rumi.lock` 文件锁（`notes_lock` L124），edit/rename/merge/delete 独占、get 共享；垃圾文件（`.` 开头、Thumbs.db、desktop.ini）不列不统计。
  - 路由 `execute_routed`（L1466）：prefer_remote 时 HUB_DISPATCH→CONNECTION 远端（edit 失败不回落本地，其余仅「远端不可用」类错误回落）→本地 `execute_action_in`（L1194）。`execute_request_in`（L1491 附近）是 Hub 侧入口。UI 辅助 `list_notes_for_ui`/`read_note_for_ui` 翻页聚合远端列表。
- 上下游：use `rumi_core::client/protocol`（Note/NoteResult）、`agent::rule_notes`（frontmatter）、`crate::note_name`（stem/is_rule/is_archived）、`prompts::tools::note`；被 mod.rs 注册、Hub note 派发、TUI 笔记页、prompts/system.rs（notes_dir）使用。

### `src/agent/tools/search.rs`（393 行）
- 读取深度：全文读取（1–441 行）
- 职责：rig 会话的 `search` 工具：在 `rig_tools::Search`（正文/文件搜索）之上扩展 `tree=true` 目录树模式，带噪声目录跳过、glob 过滤与 offset 分页；只读（annotations read_only=true）。两种模式都先拒绝过宽根（家目录、数据目录 `~/.rumi` 及其祖先），并受单次 30 秒上限约束（`guard`）。
- 关键类型/函数/常量：
  - `NOISE_DIRS: [&str; 12] = [".git","target","cargo-target","node_modules","__pycache__",".venv","venv","dist","build","coverage",".next",".cache"]`（L15；`cargo-target` 是自定义 `CARGO_TARGET_DIR` 名，数据目录里 27G 编译缓存曾整棵扫完）。
  - `DEFAULT_DEPTH = 1`、`MAX_DEPTH = 5`、`DEFAULT_LIMIT = 200`、`MAX_LIMIT = 500`。
  - `Search { root: Root }`，`NAME = "search"`；parameters 基于 rig_tools::Search schema 去掉 required、追加 tree/depth/limit/offset 字段；tree 模式禁传 pattern/files。
  - `call`：tree 走本地 `tree()`；pattern/files 把 `self.root.workspace` 包进 `guard::Bounded`（限时 + 跳过构建缓存）再交 `rig_tools::Search::call`，路径解析与回执仍由 rig 负责。
  - `refuse_broad_root`：家目录、数据目录或其祖先直接 `refused`，报错提示把 `path` 指到具体项目目录或用 `glob` 限定，不要原样重试。
  - `Listing`（tree 模式）：`deadline: Instant`（`SEARCH_TIMEOUT`），walk 每目录先查超时；`Listing::walk` 按名排序 DFS，噪声目录只列一层；`limit+1` 探测得 `next_offset`；结果经 `context.insert_result(FilesListed{…})` 回写 rig 事实。
  - `glob_match`/`wildcard_match`：自实现 `*`/`?` 通配；含 `/` 的 pattern 匹配全路径，否则名字或全路径。
  - `footprint`：`Touches::Reads(Scope::Paths)` 声明只读触达。
- 上下游：use `rig_core::tool`、`rig_tools::{Search, FilesListed, workspace::Root}`、`guard`；仅被 mod.rs `coding_tools_for` 以多根适配器方式装配（每个可读根一个实例；是否下发由权限名单决定，会话 lane 默认不含）。

### `src/agent/tools/search/guard.rs`（214 行）
- 读取深度：全文读取（1–214 行）
- 职责：给 `search` 的正文/文件查找加单次查找硬边界——拒绝过宽根、跳过构建缓存、到点即停，避免整棵树扫几十秒到上百秒。
- 关键类型/函数/常量：
  - `SEARCH_TIMEOUT = 30s`；`TIMEOUT_HINT`（超时错误文案，提示缩小 `path` 或用 `glob`，不要原样重试）。
  - `too_broad(root, home, data)`：文件系统根、家目录/数据目录及其祖先为过宽根。
  - `Bounded { inner: Arc<dyn Workspace>, deadline: Instant }`：实现 `rig_tools::workspace::Workspace`，除 `files`/`read_files` 外全部转发内层；`files` 用 `ignore::WalkBuilder`（沿用 `Listing::keeps` 与 `.gitignore`）加噪声目录过滤并逐条检查 deadline，超时返回 `io::Error`；`read_files` 超时后把余下文件记为 `Observation::Failed`。
  - 测试：过宽根判定、跳过 `cargo-target`/`node_modules`/`target`、零预算立即超时。
- 上下游：use `ignore`（新增直接依赖，版本已在 Cargo.lock）、`rig_tools::workspace::{Workspace, Listing, Listed, Observation, …}`；被 search.rs 在 `call`/`tree` 两处使用。

### `src/agent/tools/skill.rs`（97 行）
- 读取深度：全文读取（1–97 行）
- 职责：`rumi_skill` 工具：列本机技能、加载命中技能的 `SKILL.md` 正文与分册清单、按相对路径读该技能目录内的分册。只读、不经 Hub；发现与读取口径全在 `agent::skills`，本文件只做参数面与回执装配。
- 关键类型/函数/常量：
  - `NAME = "rumi_skill"`（L12）；`Skill` 实现 `Tool`，描述取 `prompts::tools::skill::DESCRIPTION`。
  - `Args`（L18，`deny_unknown_fields`）：可选 `skill`（技能名，省略＝列清单）与 `path`（技能目录内相对路径，省略＝读 `SKILL.md`）；schema `additionalProperties=false`、无 required。
  - `call`（L44）：空 skill → `{"skills":[{name,description}]}`；命中 skill 无 path → `{"skill","dir","content"(去 frontmatter 正文),"files"[,"files_truncated"]}`；带 path → `{"skill","path","content"}`。未命中报「没有技能 X；不带 skill 参数调用可列全」，路径越界与超限由 `skills::read_file` 拒。
  - 测试：未知技能与未知字段都拒且不读盘；schema 只广告 skill/path 两字段。
- 上下游：use `agent::skills`（discover/find/read_file/files/body）、`prompts::tools::skill`；被 mod.rs `core_builtin` 注册（两条桥都广告，会话 lane 默认放行）。

### `src/agent/tools/reach.rs`（211 行）
- 读取深度：全文读取（1–236 行）
- 职责：`rumi_reach` 工具：名册（list）、探活（probe）、派单（assign）、远端命令（ssh）。本文件只管参数面与校验，怎么走由 `crate::reach` 决定；人工通道 `rumi channel reach` 共用同一入口。**assign 不自己建卡**：装配成 `rumi_task create` 入参转交 `task::call_async_task`，dispatch（可选）与 `permissions.task.allow` 由建卡侧校验，旧 acceptance 只并入目标正文，派单只有一条路径。
- 关键类型/函数/常量：
  - `NAME = "rumi_reach"`（L15）；`SSH_DEFAULT_SECS = 60`、`SSH_MAX_SECS = 600`（L16–17，与 shell 硬门禁同档）；描述取 `prompts::tools::reach::DESCRIPTION`。
  - `Action{List,Probe,Assign,Ssh}`（L23，serde lowercase）；`Args`（L32，`deny_unknown_fields`）：必填 `action`，可选 `target`/`text`/`command`/`timeout_secs`/`acceptance`/`dispatch`；schema `additionalProperties=false`、`required=["action"]`。
  - `Request`（L50）：校验后的调用，`Assign(Value)` 存已装配的 create 入参；`prepare`（L103）在进线程前定死参数——probe/assign/ssh 缺 target、assign 缺 text、ssh 缺 command 都直接拒，不碰 Hub 也不起进程；ssh 超时 `clamp(1,600)`，缺省 60s；assign 把 target→assignee、text 原样转交，acceptance／dispatch 有就带上（acceptance 由建卡侧并入目标正文，不再作门禁）。
  - `call`（L82）：`run_async_in_new_thread` 里按 Request 转 `crate::reach::{list,probe,ssh}`；Assign 转 `super::task::call_async_task`（L93）。
  - 测试：缺参先拒、ssh 超时缺省与上下限、assign 装配成 create（assignee/text/acceptance/dispatch 对齐）、未知动作/未知字段拒、schema 只广告四个动作。
- 上下游：use `crate::reach`、`prompts::tools::reach`、`super::{run_async_in_new_thread, task::call_async_task}`；被 mod.rs `core_builtin` 注册（两条桥都广告，会话 lane 默认放行）。

### `src/agent/tools/dsbot.rs`（189 行）
- 读取深度：全文读取（1–189 行）
- 职责：`rumi_dsbot` 工具：给 DS-Bot 发消息，区分通知（写 Bot 长期记忆，静默不唤醒）与任务（走 chat 接口唤醒 Bot 跑一轮）。本文件只管参数面与校验；信封前缀、两个端点与配置读取都在 `crate::dsbot`。
- 关键类型/函数/常量：`NAME = "rumi_dsbot"`；`Action{Bots,Notice,Task,Run}`（serde lowercase）；`Args`（`deny_unknown_fields`）：必填 `action`，可选 `bot`/`text`/`title`/`wait_secs`/`run_id`；schema `additionalProperties=false`、`required=["action"]`；`Request` 与 `prepare`（notice/task 缺 text、run 缺 run_id 直接拒；`wait_secs` 默认 0、`clamp` 到 60）；`call` 在 `run_async_in_new_thread` 里读 `crate::dsbot::settings` 后分发。
- 上下游：use `crate::dsbot`、`prompts::tools::dsbot`、`super::run_async_in_new_thread`；被 mod.rs `core_builtin` 注册（会话 lane 默认放行）。

### `src/agent/tools/read_url.rs`（297 行）
- 读取深度：部分读取（模块头、URL 判定与 `read` 主流程；其余含测试未逐行）。
- 职责：`read` 工具的 URL 输入支持：`file://` 读本机路径（与 shell 能读的范围一致，不经工作区根目录边界），`http(s)://` 直接下载；按内容而非后缀/命名判断返回类型——图片按图片返回（上限同 `rig_tools::attach`），其余按文本给行，`offset`/`limit` 照用。
- 关键类型/函数/常量：`IMAGE_MAX_BYTES`（L17，5 MB 的 3/4）、`TEXT_MAX_BYTES = rig_tools::MAX_FILE_BYTES`（L19）、`TIMEOUT = 20s`（L20）；`url_arg(args) -> Option<&str>`（L23，只认 `http://`/`https://`/`file://` 前缀）；`read(args, url)`（L33，异步：`http(s)` 走下载、`file` 读本地、其它协议报错），下载与大小上限在 `fetch`。
- 上下游：由 `agent/tools/mod.rs`（L17 声明，L748–749 在 `read` 工具执行路径分派）调用；依赖 `rig_core`/`rig_tools` 的图片与 `ReadArgs` 类型、`base64`；图片上限与附件逻辑对齐 rig 工具。

### `src/agent/tools/task_read.rs`（196 行）
- 读取深度：全文读取（1–729 行）
- 职责：会话（chat/foreground）里 `rumi_task` 的读侧实现：board/show/tasks 三个只读 action，按发言人可见性过滤账本（房间只见 room 卡；私信只见自己提出的 dm 卡），非读 action 回落完整任务工具。连上 Hub 后 board/show 经 `ClientMsg::TaskRead` 交 Hub 过滤后回执，避免读本机空账本；也提供 headless `definition()`。
- 关键类型/函数/常量：
  - `NAME = "rumi_task"`（L15）；`DENIED = "任务不存在，或当前会话无权读取"`（L16，存在性与权限合并报同一文案）。
  - `Access`（L19）：`for_turn`（L26）要求 `allow_tools && kind∈{chat,foreground} && asker 非空 && history_key 为 room 或 dm-*`；`can_read`（L50）：`!deleted && (room ? scope=="room" : scope=="dm" && source.from==asker)`。
  - `Action`（L62，serde tag=action）：Board{query,statuses,delivery,completion,page,size}、Show{task_id,detail,offset}、Tasks{channel,task_id,page,size}；`first_page()=1`（L89）、`default_list_size()=20`（L93）。旧 needs_confirmation／acceptance_state（alias acceptance）已随验收链路删除。
  - `parameters()`（L97）：在 `task::Task.parameters()` 基础上把 board/tasks 加进 action enum，追加读侧筛选字段；statuses enum 为 `TaskStatus::all()` 三态（todo/doing/done），旧状态名由 `from_name` 兼容映射（planned/queued/paused/blocked/failed/not_executed/cancelled→todo，running/inflight→doing，accepted→done）；size 上限 100。schema 不再广告 `acceptance_state`（专项回归断言无该键，L512）。
  - `read_board`（L205）：query 1–120 字、按 id/title/goal 小写字面匹配；page≥1、size 1–100、statuses 非空数组且须是账本认得的状态名（三态规范名与旧状态名都映射到三态再筛），delivery ∈ delivered/awaiting/none；未指定 statuses 时只收「有 query 或未结案」的卡；行内给 status/delivery/complete（完成定论＝卡已结案）；返回 tasks/total/counts_by_status/page/size。
  - `call_if_read`（L132）：action 大小写不敏感命中 board/show/tasks 才接管；有当前 Hub 连接时先校验本地权限再发 `ClientMsg::TaskRead`，把 asker/room 交给 Hub `execute_rpc`；本地路径 `resolve_task_record`：`task::projected_if` + `task_ops::resolve_task_alias`，精确新卡优先于缓存的 dispatch 别名（有测试）。
  - `rig(access, task_id)`（L342）：读 action 走本文件，其余回落 `invoke_builtin_async(NAME,…,Lane::Session)`。
- 上下游：use `ledger::task`（投影/状态）、`prompts::task::task_read`、`security::perm`；子模块 `tasks`；被 mod.rs `advertised_rig_for_session` 与 `handle_event` 调用。

### `src/agent/tools/task_read/tasks.rs`（77 行）
- 读取深度：全文读取（1–46 行）
- 职责：`rumi_task tasks`（按执行器查在途任务）的分页实现：经 Hub 注入的 `TaskLookup` 回调取在途列表，可选按当前卡过滤后分页；不查询操作系统进程。
- 关键类型/函数/常量：`TaskLookup`＝`Arc<dyn Fn(Option<String>) -> Future<Result<Vec<ExecutorTask>,String>>>`（L7）；`ExecutorTask{task_id,title,executor,runner}`（L16）；`list`（L23）：`page>=1、1<=size<=100` 否则报「执行器分页要求…」；无 lookup 报「当前会话没有 Hub 在途任务查询能力」；返回 (页内行, total)。
- 上下游：use `ledger::task::TaskRecord`；lookup 由 `agent::llm::Opts.executor_task_lookup` 注入（Hub 提供）；被 task_read.rs `list_tasks` 调用。

### `src/agent/tools/task.rs`（2146 行）
- 读取深度：全文读取（1–2280 行）
- 职责：`rumi_task` 完整任务工具：action 目录单一来源、参数校验（建卡门禁）、读侧本地投影（list/board/show/wait）、写侧编码为 `ClientMsg` 经三路由发 Hub；wait 用订阅+轮询观察落盘状态，超时不判失败不重派。
- 关键类型/函数/常量：
  - `WAIT = Duration::from_secs(10)`（L22）；`CREATE_RECEIPT_PREFIX = "RUMI_TASK_CREATED "`（L23，create 回执机器前缀）。
  - `Action` 枚举（L77）15 个：Create/Promote/List/Board/Show/Wait/Reassign/Update/Link/Stop/Pause/Cancel/Delete/Resume/Start。**`ACTION_CATALOG`（L104）是 action 名字/标签/参数提示的唯一表**：create(text/assignee)、promote(text/assignee，会话内一条计划升成卡，与 create 同一条建卡通道、不新增卡状态；L107)、list(可选 status/limit)、board(可选 done_limit)、show(task_id)、wait(task_id)、reassign(task_id/assignee)、update(task_id+要改字段)、link(task_id/kind/reference)、stop(task_id 他卡)、pause(task_id)、cancel(task_id 他卡)、delete(task_id)、resume(task_id)、start(task_id)。旧 answer／verify 动作已随验收链路删除。parse、schema enum、报错、描述均由此派生。
  - 动作面权限 `action_surface(dir)`（L180）：按 task lane allow-list 对 `rumi_task`（整工具）或 `rumi_task/<动作>` 做 glob 匹配；默认 AllowAll 全开；配置写坏（Broken）全拒。`prepare`（L444）运行时再查 `surface.allows(action)`，未开放报「action X 未在 permissions.task.allow 开放；当前允许：…」。
  - `TaskArgs`（L192，deny_unknown_fields）：runner/to/priority/resources 等旧字段只兼容解析不下发 schema；旧 acceptance 字段兼容解析后并入目标正文（不再结构化门禁）。`ShowDetail`（L248）9 个字段：title/goal/steps/events/links/delivery_state/delivery_result/dispatch/result（旧 acceptance/acceptance_result/verification_return/pending_confirmation/completion 已移除）。
  - `parameters_for`（L269）：schema 只收 action/task_id/confirm/handoff/await_result/text/assignee/depends_on/dispatch/detail/offset，additionalProperties=false；dispatch 对象内 input{reference,version}+output{reference,subject} 必填（`store_session`、`executor` 等退役字段被拒）。旧 acceptance（minItems=1）、acceptance_result（result enum pass/fail/unverified）、receipt（dispatch_id/receipt_id）字段已随验收链路删除；入参仍兼容解析旧 acceptance，并入目标正文。
  - 建卡校验（prepare 内）：`require_create_text`（L590，非空 text；旧验收项非空时并入正文作「核对参考（原验收项）」，供交付对照，不再作建卡门禁）→ `optional_dispatch`（L570，dispatch 可选，有则校验结构）→ `resolve_assignee`（L600：必须显式 assignee，`valid_runner` 或 `owner/device/agent` 设备目标）。priority 缺省 `ledger::task::AUTO_PRIORITY`。`await_result` 只能用于 create/promote 且不与 handoff 同用（L456–457）。旧 `require_create_acceptance`/`require_dispatch` 强制门禁已移除。
  - 建卡入口两道提醒：`missing_create_elements` 检测目标正文缺「改什么／交付物／怎么验收」（`CREATE_ELEMENTS` 同义说法），`similar_open_tasks` 拿 `ledger::task::list_open` 的在途卡比标题/目标（先经 `strip_create_labels` 去掉三要素标签和固定措辞，避免正常卡误撞），`create_entry_reminder` 命中且未带 `confirm=true` 时返回 `PreparedTask::Notice` 的 `phase=needs_confirm` 回执（`created:false`、`hint`、`missing`、`similar_tasks`，提示 `continue` 续卡）；不硬拒，`TaskArgs.confirm`（schema `confirm`，`prompt::CONFIRM`）同参数重调即落卡，旧调用不传 confirm 在无提醒时照常建卡。
  - 自操作防护：reassign/stop/cancel 不能作用于本卡执行轮（`is_current_task` L998 含 owner 链）；wait 不能等自己（`wait_target` L1006）。旧 `reject_self_verify`（执行者自验拦截）已随验收链路移除。
  - from 解析：`resolve_from`（显式→卡 source.from→连接 owner，`valid_source` 1–24 且不含 `/`）；`resolve_control_from`（L667：显式→task_ctx 卡的 runner（设备目标取 agent 段）→resolve_from）；`resolve_reassign_from`（from 是 rumi 时改取人类发起人/owner）。`resolve_reassign_from` 在 L705。旧 answer 的 `ensure_answer_owner`/`build_answer`（撤回/已答/question_id+version 校验）已随验收链路移除。
  - 读侧：`SHOW_MAX_BYTES = 8*1024`（L827）、`SHOW_FIELD_BYTES = 1536`（L828）、`SHOW_DETAIL_PAGE_BYTES = 1024`（L830，源字节页大小，JSON 转义最多 6 倍膨胀）。`show_summary`（L856）按优先级装字段（delivery_state/dispatch 不封顶，其余每字段 ≤1536），超预算列 truncated_fields；detail 分页 offset 须落在 char boundary，回 next_offset。`observed_task`（L1085）结果预览 `PREVIEW_CHARS = 512`（L1086）。
  - `wait_task_with_poll`（L1034）：`TaskChanges::subscribe` 唤醒 + 250ms 轮询兜底；结案（Done）或 Todo 且已有交付（`has_delivery`）即返回 observed，Doing 继续等；指定 dispatch 被替换报 `wait_superseded`（不读新派单回执）；超时报 `wait_timeout, status:"unknown"`，不改卡不重派。create+await_result 把等待结果挂 `observation`，保留建卡证据。
  - 写路由 `resolve_task_route`（L1212）：InProcess（CONNECTION 已 configure）→ HubLocal（HUB_DISPATCH，owner=saved_name 或 DEFAULT_SOURCE）→ PreferredHub（`rpc_target` TCP）。`send_request`（L1280）编码 TaskCreate/TaskReassign/TaskUpdate/TaskControl（promote 与 create 同参时产出同一个 Create 请求，L470）；create 等 `RUMI_TASK_CREATED ` 前缀 JSON，其余走 `wait_simple_sys`（L1376，phase=reassign/update/control）。旧 TaskAnswer/TaskVerify 与 `TASK_VERIFY_RECEIPT` tag（历史遗留、现行代码不读写）已删除。
  - `handoff_request`（L338）：识别 create/promote+handoff（非 await_result）供会话让位；`created_id`（L324）/`created_task_id`（L329）校验 `phase=="created"` 且 id `safe`；`session_handoff_create`（L436，交互线单轮预算耗尽或首轮路由判成建卡时按当前来源会话自动建卡转后台，返回卡号）；`session_handoff_continue`（L480，判成续办时把这句话续到在办卡（`rumi_task/continue`），不新建第二张，返回卡号）。
- 上下游：use `rumi_core::client::Client`、`rumi_core::protocol::{ClientMsg,ServerMsg,TaskAction}`（`TaskDispatchSpec` 走全路径）、`client::device::{rpc_target,HubCandidate}`、`prompts::task`；`crate::ledger::task`（投影/校验/订阅）与 `task_ops`（resolve/board/links）走全路径；被 mod.rs 两桥、task_read.rs（show_record/parameters 复用）、Hub（install_hub_dispatch/configure/set_owner）调用。

### `src/prompts/mod.rs`（22 行）
- 读取深度：全文读取（1–22 行）
- 职责：prompts 模块入口与三层划界的权威注释（L6–14）：**协议**＝决策 JSON 结构与机器标记（room mention 的 read/write/reply/task、RUMI_COMMIT、cron REPORT），冻结，改动须跑全工作区测试并保持解析兼容（注释中验收 JSON 数组/not_executed/task_statuses 为历史遗留措辞，对应提示词已移除）；**内核策略与口径**＝路由判据、进程证据、会话追问、会话进展、工具反馈、修复指令等，内核固定持有不随执行器调优；**数据**＝执行器 duty/usage/actions、链接规则、session_options、模型钉死、规则笔记、cron 卡内容，运行期可调不在此处（历史遗留、现行代码不读写：旧联想模板与词条已退役）。
- 关键类型/函数/常量：仅 8 个 `pub(crate) mod` 声明：cron/duty/runtime/system/task/task_history/texts/tools（review 已随验收链路移除）。
- 上下游：被 `crate::prompts` 引用；边界详见 docs/MAINTENANCE.md。

### `src/prompts/cron.rs`（136 行）
- 读取深度：全文读取（1–127 行）
- 职责：cron 巡检轮的固定提示词：REPORT 结论 JSON 契约（协议层）＋运行卡渲染与交付约束拼装（内核策略层，卡内容本身是数据由集成层传入）。
- 关键类型/函数/常量：
  - `REPORT`（L3，协议层）：结论先写自然话或模板要求的三段结构，末尾另起一行附完整闭合 JSON 对象 `{"kind":"checked|no_change|progress|blocked","reason","evidence","next_step"}`（字段限长：reason≤80／evidence≤120／next_step≤100 字，防止输出被截断；结算只取末尾 JSON，JSON 后不再写正文）；checked=核对完成但不能证明业务推进，no_change=明确无变化，blocked=受阻；巡检/例行记账不算 progress；progress 和 blocked 必填 next_step。
  - `render_run`（L8）：渲染卡模板（标题/目标/正文/来源/类型/范围/禁区/已拍板/步骤，每步 check 渲染为「验收：…」）；固定口径「本轮运行只记入 Cron；不要为本轮或例行跟进创建任务卡」；dry-run 只做标 dry 的步骤、不改数据不建分支不开 PR。
  - `append_report`（L68）：progress 必须且只能提交一项交付——`task_id`（本轮实际新建的卡）或 `note`（限 run.output_versions 登记的输出笔记）；Dry 触发禁 progress；建卡成功须在 JSON 顶层填 task_id。
  - `watch_triggered_notice`（L64）：普通跟进环触发通知。
- 上下游：use `integrations::cron::{CronDef,CronRun,Trigger}`；被 Hub cron 调度侧调用。分层：REPORT 属协议；render_run/append_report 的约束文案属内核策略；卡字段值属数据。

### `src/prompts/duty.rs`（39 行）
- 读取深度：全文读取（1–39 行）
- 职责：执行器职责（duty）的装配 helper：内嵌 rumi 默认职责、外部执行器 duty 透传、职责前置拼接与执行器名归一。duty 正文本身是数据层（运行期可调），本文件只是装配逻辑。
- 关键类型/函数/常量：`RUMI_DUTY_PATH = "src/prompts/duties/rumi/duty.md"`（L4，仅 unix）；`EMBEDDED_RUMI_DUTY = include_str!("duties/rumi/duty.md")`（L5）；duty 正文要求收尾回执带卡标题链接与结果，并明确「没干完但能独立成事的差距另建新卡独立跟进，主卡按已达成的部分收尾」；`attach_duty`（L7）：非空 duty 前置「执行器职责：\n…」；`prompt_for`（L16）：显式 duty 优先，rumi 执行器用内嵌，其余空；`executor_name`（L30）：rumi→RUMI，否则 voice→设备目标 agent 段→runner。
- 上下游：use `rumi_core::protocol::{is_rumi, device_agent_parts, RUMI}`、`std::borrow::Cow`；被 prompts/system.rs（duty_body_in 兜底、executor_scope）与 Hub 执行侧调用。分层：装配属内核策略，duty.md 内容属数据。

### `src/prompts/runtime.rs`（76 行）
- 读取深度：全文读取（1–65 行）
- 职责：运行期会话反馈的固定文案：会话进展播报口径、MCP 链接读取提示、任务结果历史行、追问包装，以及按需工具装载/旧名纠正/拒绝/缺失/不可用五类工具反馈。全部属内核策略层。
- 关键类型/函数/常量：`IMAGE_ONLY_REQUEST = "请识别图片内容"`（L1）；`SESSION_PROGRESS`（L3）：只在有新证据/实质阻塞/重要变化时说一句，不播报每个工具、不暴露内部推理；`link_mcp_hint`（L5）；`task_result_history_line`（L14，标题截 40、首行截 80）；`followup_message_text`（L27）；`tool_activated_feedback`（L34，已按需装载并声明不是权限拒绝，请原样重发）/`renamed_tool_feedback`（L39，调用名是旧名／裸名但工具在，给规范名让模型重发）/`deferred_tools_block`（L43，按需工具只列名字 schema 未展开，直接按名调用自动装载重试；首报 `unknown or disallowed tool` 属装载步骤不是权限拒绝，不要改用 shell／CLI 或宣布无接口）/`denied_tool_feedback`（L53）/`missing_tool_feedback`（L59）/`unavailable_tool_feedback`（L63）。
- 上下游：use `crate::clip_head`；被 agent::llm、followup、工具装载层调用。

### `src/prompts/system.rs`（399 行）
- 读取深度：全文读取（1–399 行）
- 职责：系统提示词组装中心：执行助手 preamble＋优先级行＋duty＋规则笔记块＋可用技能清单；房间点名决策 prompt（ROOM_MENTION）、会话追问、进程证据；按轮类型决定回复口径是否附加。所有分区经 `sections` 统一拼接：固定顺序、空区跳过、标题统一二级（`##`），`# ` 一级标题不进入拼装结果。
- 关键类型/函数/常量：
  - `PREAMBLE_LINE`（L9）：「你是 rumi 的执行助手。输出可读结论，必要时给出下一步。」；`RULE_NOTES_HEADER`（L10）/`RULE_NOTES_HINT`（L11）。
  - `SKILLS_HEADER`（L13「## 可用技能」）/`SKILLS_HINT`（L14，内核策略）：技能是外部投放的操作手册，清单只给名字与适用场景；命中先用 rumi_skill 读正文再按正文与分册执行，不凭描述行动、不臆造清单外技能。清单内容由 `agent::skills::preamble_block` 现读磁盘（数据层）。
  - `PROCESS_EVIDENCE`（L26，内核策略）：进程在跑与否只认已授权只读工具的实时进程证据；账本/在途任务/登记/席位/命令可用性都不是；查不到就明说无法确认，不推断不派单。
  - `ROOM_MENTION`（L35，协议＋内核策略）：决策 JSON 四 kind——`{"kind":"read","tool","arguments"}`（read_tools 直接完成，不建卡）、`{"kind":"write","action","arguments"}`（executor_actions 草稿需确认）、`{"kind":"reply","text"}`（普通答复/追问）、`{"kind":"task"}`（明确交办；工程交办附加 goal/context）；read 可附 table{rows,title,columns}；previous_exchange 只用于消解指代；他人历史不是授权。`room_mention_prompt()`（L48）＝ROOM_MENTION+PROCESS_EVIDENCE+REPLY_STYLE（仅 reply 的 text 内适用）。
  - 历史遗留、现行代码不读写：联想 `MULL_LINK` 提示词（旧 L51）已随琢磨退役删除，现行系统提示词不再包含该段。
  - `SESSION_FOLLOWUP`（L53，内核策略）：查进展有卡号 show、只有名称 board；tasks 只列在途不是全部；rumi_executor list 的 usage 只是参考不授权；会话能做的不建卡不重派。
  - 旧 `receipt_review_system_prompt()`（独立只读验收员 prompt）已随验收链路移除。
  - `PRECEDENCE`（内核策略）：分区顺序即优先级——口径压过职责与资料；职责和资料只描述怎么做，不扩大工具与权限范围，也不推翻协议字段。
  - `sections`（装配契约）：分区按调用方给出的顺序拼接、逐段 trim、空区跳过、块间一个空行；新增分区必须带二级标题。`chat_tail`（两条桥共用）：`## 进程证据`→`## 回复口径`→本轮正文，rig 与 headless（`agent::llm::send_params`）同序。
  - `TOOL_ROUTING`（内核策略）：工具选择优先级——任务卡/派单/验收用 rumi_task，笔记用 rumi_note，定时用 rumi_cron，技能用 rumi_skill；排障、查代码、改代码用 `rumi_task create` 建卡交给执行器，会话不自己翻源码，除非权限明确开放 `read`/`search`；专用工具能覆盖的不绕道 shell。只在 chat/foreground 且 `opts.allow_tools` 时进入系统提示词。
  - `SESSION_EXIT`（内核策略，同一条件下进系统提示词）：会话中途出口——会话进行中才发现要改代码、要写文件或一轮做不完，当轮就用 rumi_task 建卡交出去（已有在办卡就续办到那张），不自己动手，不等最后。首轮去向由 `agent::session_route` 先定，这句管进对话循环之后半路才发现的事。
  - `TASK_TOOL_GUIDE`（内核策略，文案可调）：接卡执行侧的工具指引——先用六个内置工具（rumi_task、rumi_note、rumi_cron、rumi_skill、rumi_reach、rumi_dsbot）与 MCP 会话直达，够不到才用 shell；只在 task 轮且 `opts.allow_tools` 时进入开场，与 chat 的 TOOL_ROUTING 分开。**正文取自 `prompts::texts` 的 `task_tool_guide`（内建缺省 `DEFAULT_TASK_TOOL_GUIDE`）**，配置 `prompts` 节可换。占用开场 8KiB 预算的字节靠两处腾位：`NOTE_PARA_BLOCK` 措辞精简、`rule_notes::FALLBACK_SUMMARY_MAX_CHARS` 55（无手写 summary 的兜底摘要）；技能清单保持不被挤掉（测试 `task_lane_opening_carries_tool_guide_within_budget`）。
  - `system_prompt`（L148）：preamble+优先级+duty+规则笔记，`opts.allow_tools` 时追加 `agent::skills::preamble_block(scope)` 的可用技能清单（scope 取 `opts.rules_scope` 非空否则 `executor_scope`，与规则笔记同口径，只收窄清单不改可读范围）；chat/foreground 轮追加（rumi 才加 SESSION_FOLLOWUP）+TOOL_ROUTING+`## 进程证据`+`## 回复口径`＋REPLY_STYLE。**REPLY_STYLE 本体在 `src/presentation/reply.rs:1`，task 轮不附加**（测试 L175 起验证）。
  - `compose_prompt`（L108）/`rule_notes_block`（L122，cap=config.rule_notes_preamble_max_chars，scope 缺省执行器名）/`attach_rules`（L140）/`duty_body_in`（L62，opts.duty→盘上 duty→内嵌）/`executor_scope`（L77，rumi-tui 归一到 RUMI）/`for_chat_reply`（L31，kind∈{chat,foreground}）。
- 上下游：use `agent::llm::Opts`、`agent::model_gateway::ChatConfig`、`agent::tools::note`、`crate::executor`、`presentation::REPLY_STYLE`、`prompts::duty`、`agent::rule_notes`、`agent::skills`（技能清单）；被 agent::llm 各轮与 Hub 房间路由/联想调用。

### `src/prompts/task_history.rs`（49 行）
- 读取深度：全文读取（1–49 行）
- 职责：任务执行历史回放成会话行的格式化：任务卡（标题/目标/原始需求/需求更新）、追问、确认回答、未完成轮、结论、工具批次摘要。内核策略层的固定格式（记录内容本身是数据）。
- 关键类型/函数/常量：`card(record)`（L3）：「任务卡 {id}」+标题/目标/原始需求（与 goal 不同才写）/逐条需求更新；`followup`（L23）「追问：…」；`confirmation_answer`（L27）；`incomplete`（L31）「（这一轮未完成：{phase}）」；`conclusion`（L35）「当前结论：…」；`tool_batch`（L39）「执行记录：」+可省略前 N 条+逐工具行。
- 上下游：use `ledger::task::TaskRecord`；被聊天/执行归档回放（agent::archive、Hub 回放）调用。

### `src/prompts/task.rs`（432 行）
- 读取深度：全文读取（1–240 行）
- 职责：task 相关提示词单一入口：工具描述/action 说明/字段提示、刹车出口、交付拼装（task_acceptance_assemble）、追问/续跑包装、读侧（task_read）描述。action 名单不复制，由 tools/task.rs 的 ACTION_CATALOG 派生传入。
- **执行器收工提示的两条协议**——(1) TODO 写回二选一：勾选完成＋摘要，或登记 `no_change`＋具体理由＋依据（文件:行/测试名/命令输出），消除「自由文本说无新改动而 TODO 仍空」；写回通道有二：有计划上报工具走计划上报，**命令式执行器（无计划上报工具）走回执 `RUMI_SELFCHECK.todos` 字段**（按 n/title 匹配已有步骤，completed/skipped 须带 summary、no_change 须带依据，不新建不删除步骤）；(2) 交付前固定自验阶段（跑相关测试、`git stash` 实测基线、核对交付物在盘且与目标一致），结果以 `RUMI_SELFCHECK {json}` 结构化标记进入回执（tests_passed/baseline_passed/diff_note/artifacts/commit/command/no_change/todos），供 Hub 收尾与追溯直接读取，基线以实测为准、不引用历史报告数字。旧验收/确认链路描述已移除或标注为历史遗留。
- 关键类型/函数/常量：
  - 字段提示常量（内核策略）：`DETAIL`（L7）、`HANDOFF`（L8「只回卡号时 true」）、`AWAIT_RESULT`（L9）、`ASSIGNEE`（L10）、`DEPENDS_ON`（L12）、`OUTPUT_REFERENCE`（L13「worktree:相对路径（本卡 worktree 内的产物坐标）」）、`OFFSET`（L14）、`CONFIRM`（建卡确认参数 `confirm=true` 的字段提示：回执提示缺三要素或撞在途卡时同参数重调才落卡，例外路径不硬拒）；`SELF_REPO_CARD_RULE` 建卡改 Rumi 本仓库读 `AGENTS.md`，`CREATE_CONFIRM_RULE` 是描述里的「缺三要素/重复需confirm」短句。旧 `ACCEPTANCE`/`RECEIPT`/`ACCEPTANCE_RESULT` 字段提示已随验收链路移除。
  - `tool_description(labels, wait_included)`（L17）：标签拼接＋「wait 超时不判失败、不重派。」；`action_description(entries)`（L30）：同参数提示的动作合并成组（如 show/wait: task_id）。
  - `mod task_read`（L47）：读侧 DESCRIPTION/QUERY/STATUSES（三态 todo/doing/done，旧状态名按映射归入；未指定 query/statuses 不列 done）/DELIVERY（delivered/awaiting/none）/COMPLETION（true 已收尾/false 未完成）/CHANNEL（不查询操作系统进程）。旧 NEEDS_CONFIRMATION/ACCEPTANCE 已移除。
  - `HANDOFF_CONTINUATION`（L60）：按原目标续交不从头重跑。
  - 旧 `NOT_EXECUTED_INSTRUCTION`（not_executed 出口提示）已随验收链路移除；not_executed 现仅作为交付/状态数据概念存在于 ledger 与 jobs。
  - `TASK_CONTROL_EXIT`（L64，内核策略）：停本卡结束本轮由人工 /stop；停他卡仅当 enum 提供 stop/cancel。
  - `llm_prompt_for`（L66）：房间/私信频道+最近 8 条消息（from 截 32、text 截 180）+当前消息。
  - `task_acceptance_assemble(base, brief, has_dispatch, agents_md)`（L130）：文案取 `prompts::texts`（`delivery_dispatch`/`delivery_plain`/`interactive_acceptance`/`self_check`），同 `task_acceptance_assemble_with(texts, …)`（L141，单测用内建缺省）。有派单时要求变更前基线、worktree 相对坐标、可回读证据、收工 TODO 二选一写回（计划上报或回执 `RUMI_SELFCHECK.todos`）；`worktree:` 且有派单时附交付前自验 `RUMI_SELFCHECK {tests_passed,baseline_passed,diff_note,artifacts,commit,command,todos,no_change}` 契约＋RUMI_COMMIT 契约 `RUMI_COMMIT {"sha","files","message"}`（协议）＋隔离数据目录验证；无派单时只要求回执写清实际做了什么；末尾统一附 TASK_CONTROL_EXIT，再附 dispatch.input 正文。
  - **仓库根 AGENTS.md 正文注入**：`agents_md` 由 `ledger::context::assemble` 经 `repo_policy::agents_md(cwd)` 传入（`cwd` 在 Git 工作树里且仓库根有 AGENTS.md 才给，不在代码仓库里的卡为 `None`）；`agents_section`（L181）在既有要点之后追加 `\n\n仓库根 AGENTS.md（原文）：\n{正文}`，不管有没有 dispatch、是不是 `worktree:` 交付都带；超 `AGENTS_MD_MAX_BYTES`（L126，8KiB）按字节截断到 char boundary 并附「截断在第 N 行、第 X 字节 / 共 Y 字节」标记，不占开场 8KiB 预算，不挤掉技能清单与已有要点；空正文不出段。旧 `ledger:` 逐卡验收分派已移除。
  - `INTERACTIVE_ACCEPTANCE_RULE`（模板级固定句，与 `AGENTS_READ_RULE` 同层）：交互类改动（输入框、粘贴、TUI）的验收要求「实机操作一次的可见现象；编译与单测通过不算完成」，对所有 task lane 卡生效（有无派单都在），不靠卡目标临时写；文案在 `prompts::texts` 的 `interactive_acceptance`（内建缺省 `DEFAULT_INTERACTIVE_ACCEPTANCE`）。
  - `resume_prompt`（L142）/`continue_request_prompt`（L150）/`merged_followup`（L154）。旧 `append_verification_return_reference`/`append_reopen_checks_reference`/`confirmation_answer_header/footer/option`（确认回答包装）已随确认链路移除。
- 上下游：use `rumi_core::protocol::{Line,Scope}`；被 tools/task.rs、tools/task_read.rs、Hub jobs（交付拼装/续跑）、房间路由调用。

### `src/prompts/texts.rs`（194 行）
- 读取深度：全文读取（1–194 行）
- 职责：可调提示词文案层：从 `{data}/rumi.config.json` 的 `prompts` 节现读六条文案（接卡侧内置工具速查、交互类改动验收句、有/无 dispatch 交付格式、自检句、建卡缺三要素提示模板），提示词模块只留装配骨架；每次装配现读，改完配置下一轮即生效。机器协议（`RUMI_SELFCHECK`／`RUMI_COMMIT` 的 JSON 形状）不在这里，属冻结面。
- 关键类型/函数/常量：`DEFAULT_TASK_TOOL_GUIDE`（L13）／`DEFAULT_INTERACTIVE_ACCEPTANCE`（L16）／`DEFAULT_DELIVERY_DISPATCH`（L19）／`DEFAULT_DELIVERY_PLAIN`（L22）／`DEFAULT_SELF_CHECK`（L25）／`DEFAULT_CREATE_REMINDER`（L28，模板里的 `{verb}`／`{reasons}` 由调用方替换）；`PromptTexts`（L33，`deny_unknown_fields` 六个字段全必填）；`PromptTexts::builtin()`（L44，内建缺省整表）；`texts_in(dir)`（L77）／`texts()`（L91，当前数据目录）；节缺失→缺省，非法（缺字段／空串／多写字段）→ 提示一次并**整表**回退缺省，不做逐条特判。
- 上下游：use `serde::Deserialize`、`crate::config::{section,PROMPTS}`；被 `prompts::system`（task_tool_guide）、`prompts::task`（四条）、`agent::tools::task`（create_reminder）调用。

### `src/prompts/tools.rs`（75 行）
- 读取深度：全文读取（1–74 行）
- 职责：工具描述与参数说明的固定文案库，按工具分六个子模块：note、cron、skill、dsbot、reach、workspace。属内核策略层（描述是内核固定的工具契约口径）。
- 关键类型/函数/常量：
  - `mod note`（L1）：DESCRIPTION（L2）＝「管理持久笔记和长期规则；一篇到 5KB 就按概念拆篇（禁开「名-续」），写入过 5KB 回执里告警，32KB 硬拒。名字只从 `R-`/`P-`/`A-`/`Archive-` 起头；`P-`/`A-`/`Archive-` 正文写「管什么／现在到哪／下一步」三行。」＋ACTION/NAME/NEW_NAME/SOURCES/TARGET/CONTENT/OLD_TEXT/EXPECTED_SHA256（「edit 必填：先 get，原样传入该次回执的 sha256」）/NEW_TEXT。
  - `mod cron`（L14）：DESCRIPTION（list/show 查，create/update 建改，run/dry 运行试跑，pause/resume/delete 启停删；仅发起人或主人可改删；machine 缺省本机；dry 只出清单分析不改数据）＋ACTION/ID/FROM/DEF/PATCH。
  - `mod skill`（L23）：DESCRIPTION（L24「读本机技能手册：不带 skill 列清单；给 skill 出正文与分册清单；再加 path 读该技能目录内的分册。命中清单里的技能先读正文再动手。」179 字节）＋SKILL（技能名，省略列全部）/PATH（技能目录内相对路径，省略读 SKILL.md 正文）。
  - `mod reach`（L30）：DESCRIPTION（L31「reach：list 列可达目标，probe 探活，assign 派任务，ssh 在目标上跑命令。target 取 list 回执里 agents 的 target；ssh 默认 60s 超时。」163 字节）＋ACTION/TARGET/TEXT/COMMAND/TIMEOUT_SECS/ACCEPTANCE（L37「可选：核对参考，并入目标正文供交付对照（不再是建卡门禁）」）/DISPATCH（L38，同 rumi_task create）；文案只说 reach，不出现 device/tailscale。
  - `mod workspace`（L42）：`NOTES_PATH_HINT`（L45「~/.rumi/notes 下路径请改用 rumi_note get/write。」）、`OUTSIDE_ROOT_HINT`（L46「其余目录外路径请改用 shell。」）、`SHELL_OBJECT_REQUIRED`/`SHELL_COMMAND_REQUIRED`（L47/L49）；`scoped_description(base, roots)`（L51）：根目录写进描述＋「此限制不是安全边界」；`shell(default_secs, max_secs, session)`（L64）：sh -c 执行、默认/最大超时，session lane 注明同受 allow 名单与黑名单约束。
- 上下游：workspace 子模块 use `std::path::PathBuf`；被 tools/note.rs、tools/cron.rs、tools/skill.rs、tools/reach.rs、tools/mod.rs（编码工具描述与 shell 报错）引用。

## 本组要点（供主文档）

**工具清单（模型可见名）**
- headless 桥（`advertised_for`）：`rumi_task`、`rumi_note`、`rumi_cron`、`rumi_skill`、`rumi_dsbot`、`rumi_reach`（core_builtin 六件，过 policy 后广告）。
- rig 会话桥另加：`read`、`write`、`edit`、`search`（本地 tree 扩展版）、`shell`；`read`/`search` 是否广告由权限名单决定：会话 lane 默认名单不含，写进 `session.allow` 才下发。chat/foreground 轮按权限追加 `rumi_executor`，并以读侧版替换 `rumi_task`（board/show/tasks 本地读，其余回落完整工具）。
- `rumi_executor` 模型 schema 只有 list/get/create/update/archive；configure/files/config/restore/test/help 仅主人会话通道。点名对话且主人身份、执行器有登记动作时，rig 会话桥另在 schema 追加 `prepare_action`（action_name＋arguments），草稿准备交回 Hub 走两阶段确认。

**权限判定入口**
- 统一策略：`crate::security::perm::load(dir, Lane)`，`Lane::for_turn(kind)` 区分 Session/Task；配置源 `rumi.config.json` 的 `permissions` 节。
- 三道门：广告过滤（Registry::definitions / rig_tools_for / push_coding_tool）、执行入口 `tools::invoke`（先 allow 再查表）、shell 执行前 `perm::reply` 黑名单。
- 动作级：`rumi_task` 的 `action_surface` 按 `rumi_task/<action>` glob 派生 schema enum 与运行时允许，Broken 全拒；`rumi_executor` 用子权限 `rumi_executor/manage`、`rumi_executor/configure`（configure 面还需 owner 身份）。
- 附加防线：让位写锁（followup::write_lock 拒 shell/write/edit）、执行者不能 wait/reassign/stop 本卡、cron 写侧 Hub `may_manage_cron`、task_read 的 Access.can_read 卡片可见性。

**prompts 三层划界归属**
- 协议（冻结）：system.rs 的 ROOM_MENTION 决策 JSON（read/write/reply/task）；task.rs 的 task_acceptance_assemble 内 RUMI_SELFCHECK/RUMI_COMMIT 契约；cron.rs 的 REPORT。
- 内核策略与口径：system.rs 的 PROCESS_EVIDENCE/SESSION_FOLLOWUP/PREAMBLE_LINE/SKILLS_HEADER/SKILLS_HINT；runtime.rs 全部（会话进展/工具反馈/让位写拒）；task.rs 字段提示与刹车出口；tools.rs 全部工具描述；task_history.rs 回放格式；duty.rs/cron.rs 的装配逻辑。REPLY_STYLE 本体在 `src/presentation/reply.rs`，system.rs 仅对 chat/foreground 轮引用。
- 数据（不在 prompts 维护）：执行器 duty/usage/actions、链接规则、session_options、模型钉死、规则笔记（notes）、技能目录（`{data}/skills`、`~/.agents/skills` 的 SKILL.md 与分册）、cron 卡内容——运行期可调，prompts 只负责引用与拼装。

**关键限制数值速查**
- note：名字 ≤120B；单篇硬上限 32KB、软告警 5KB（R-/P- 同 5KB）；get 上限 128KB；list 页 200；篇数上限 500；目录软预算 4MB；edit 须 64 位 hex sha256 且原文唯一。
- task：ACTION_CATALOG 14 动作；show 摘要 ≤8KB、普通字段 ≤1536B、detail 页 1024 源字节；wait 预算 10s、轮询 250ms、结果预览 512 字符；create 必填 text+assignee，dispatch 可选，旧 acceptance 只并入目标正文（不再作门禁）；from 1–24 字符不含 `/`。
- task_read：board query ≤120 字、size 1–100（默认 20）、页 ≥1。
- search tree：depth 默认 1 上限 5；limit 默认 200 上限 500；12 个噪声目录（含 `cargo-target`）。
- search 硬边界：单次查找超时 30 秒（正文查找与目录树同）；家目录、数据目录 `~/.rumi` 及其祖先拒绝扫描；构建缓存目录不进 walk。
- cron/note/task 的 Hub 回执超时统一 10s，超时口径均为「状态未知，先核对不重发/不重派」。
- 工具描述预算：rumi_task ≤216B、rumi_note ≤288B、rumi_executor ≤272B、rumi_cron ≤208B、rumi_skill ≤192B，合计 ≤1120B；rumi_task schema ≤2800B。
- skill：清单块 ≤16KiB（超出只列前几条并提示用 rumi_skill 列全）；单次读取 ≤256KiB（超限拒读，不截断）；分册清单最多列 200 篇（超出报 files_truncated）。
