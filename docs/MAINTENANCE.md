# rumi 数据目录维护

只读盘点取值 2026-12-06 19:14（本机实测）；`log/jobs`、`log/chat` 是追加写的，数字会变。

## 一、目录语义与清理安全性

| 路径 | 写入方（源文件） | 增长方式 | 清理安全性 |
|---|---|---|---|
| `log/t/` | `src/agent/archive.rs:180-247`（一轮一个文件） | 每轮追加；**有自动轮转**：活动目录超 `turn_log_active_max_bytes`（默认 50 MiB）就把最旧文件 gz 进 `t-archive`（`:512-517`）；总量超上限时一天前的整轮文件按最旧回收 | 可删（丢历史全文） |
| `log/t-archive/` | `archive.rs:500-524` | **有自动轮转**：超 `turn_log_archive_max_bytes`（默认 200 MiB）删最旧（`:519-524`）；总量超上限时按最旧回收 | 可删 |
| `log/t/event/` | `src/ledger/task/events.rs` 的 `record_turn_tool_event`（经 `hub/dispatch.rs` 的 `on_task_event` 路由） | 无归属卡的执行轮（对话/前台/定时等）一 job 一个 `.jsonl`；由 `prune.rs` 的 `cleanup_tool_events` 按引用回收 | 可删（丢轮次工具证据；读侧 `read_tool_events` 会合并此目录与任务事件目录） |
| `log/out/` | `archive.rs:35`、`:53-77`（`SPILL_BYTES = 256 KiB`） | 一个超长输出一个 `.txt`；总量超上限时按最旧回收（总量回收的第一优先类） | 可删（日志里仍留头尾摘要） |
| `log/chat` | `src/agent/archive.rs` 的 `append_chat`、`read_room_chat_tail`（一行一条） | 追加；**有自动轮转**：超 10 MiB 截断只留尾部（`src/hub/prune.rs` 的 `truncate_chat`） | 需保留（房间回放数据源） |
| `log/room-results/` | 房间长回复全文，聊天预览引用 ID | 独立于 `log/chat`，不随该日志轮转；按 ID 分页读取 | 备份聊天时一并保留 |
| `log/jobs` | `archive.rs`（TSV 一行一次状态变化） | 追加；**身份是执行历史，不是活跃索引**：每日 `prune_jobs` 保留所有快照仍在原处的卡（含软删除、自动收口）的行，只有归档清理搬走文件并校验摘录后才回收（`prune.rs` 的 `prune_jobs`、`ledger::task::retention_ids`） | 需保留（派发留档与执行历史） |
| `log/task/` | `src/ledger/task/mod.rs` | 一张卡一组文件；`event/tool/<job>.jsonl` 只放**归属任务卡**的 job 工具事件（无卡轮次的事件在 `log/t/event/`）；每日清**已归档搬走**卡的 `.log`／`.event` 等，快照仍在原处（含软删除、自动收口）的卡产物保留，`<id>.json` 快照保留（`prune.rs` 的 `cleanup_task_artifacts`） | 需保留（任务卡本体） |
| `log/cron/` | `src/integrations/cron/mod.rs` | **无上限增长**（＝定时任务数） | 需保留 |
| `log/plan/` | `src/ledger/plan.rs` | 一 job 一文件；总量超上限时按最旧回收 | 可删，但丢步骤进度 |
| `log/queue.json` | `src/hub/scheduler.rs:471-489`（tmp+rename） | 有界 | 需保留（队列快照） |
| `log/index` | `archive.rs:622` | 一行一轮；总量超限且可删类收尽后截尾保留 1 MiB（读侧只读尾巴定位上一轮文件） | 可删，但丢轮次→文件映射 |
| `log/index.lock` | `archive.rs:198-204`（0 字节） | 不增长 | 需保留（锁文件） |
| `log/archive/<date>/` | `src/ledger/archive_clean.rs:205-262`（复制 + sha256 + 回读校验后才移除源） | 无 TTL；总量超上限时按最旧回收 | 可删（已校验副本） |
| `log/service/error.log` | `src/lib.rs` | 追加；**有自动轮转**：超 1 MiB 转 `.1`／`.2`；旧根层错误日志仍纳入轮转 | 可删 |
| `log/dev/`、`log/notes-backup*/`、`log/r-*/`、`log/cfg-sync*/`、`log/fact-check/`、`log/rule-usage/`、`log/rule-summary-backup*/`、`log/mcp-backup*/`、`log/*.tgz`、`log/hub-*.log` | **源码中未找到写入方**（全仓 grep 无匹配），疑为历史维护与手工产物 | 不增长 | 可删；语义**未核实** |
| `executors/` | `src/executor.rs` | 按实例增长，无轮转 | 需保留（清单、职责和本机私有配置） |
| `rooms/<room>/` | **源码中未找到写入方**，是旧版按房间分数据目录的遗留 | 不增长（旧数据） | 可删；本机占 1.3 GB，语义**未核实** |
| `notes/` | `src/agent/tools/note.rs:43` | 按笔记数量增长 | 需保留（笔记与长期规则唯一真相） |
| `skills/` | **源码不写**：由用户或外部工具链投放（`src/agent/skills.rs` 只发现与读取） | 按安装的技能数增长，无轮转 | 可删（丢技能手册，rumi 不生成）；另一根 `~/.agents/skills` 不在数据目录内，清理由安装方负责 |
| `rumi.key`、`rumi.config.json`、`hub.token`、`llm.key`、`secrets/` | 口令密钥与合并配置 | 不增长 | 需保留（删了要重配） |
| `runtime/*.json` | 心跳 | 按进程存活清理 | 交给清理器 |
| `runtime/cargo-target/<hash>/` | `src/repo_policy.rs`（任务 worktree 共享编译目录，按主仓 git common dir 哈希） | cargo 只增不删；**有自动清理**：每次 update 编译前 `prune_build_caches` 删除 7 天未写入的 `deps/build/.fingerprint/incremental` 产物条目 | 可删（纯编译缓存，cargo 按需重建） |
| `log/backups/` | 配置迁移与损坏历史的恢复副本 | 按来源与批次写入，当前不自动删除 | 核对恢复需求后手动清理 |
| `backup/`、`notes.bak.*` 等旧副本 | 历史备份或人工快照 | 不归当前备份写入或清理机制管理 | 先确认来源，不按文件名批量清理 |

**维护边界**：诊断文件按各自的轮转规则处理；任务、队列、聊天回放等持久数据不能按日志目录整体清理。恢复副本与人工快照按各自来源核对后再处理。

**日志总量上限**：`runtime.log_total_max_bytes`（缺省 200 MiB，`0` 视为无效回落缺省；`src/hub/prune.rs` 的 `enforce_log_total_cap`）管 `log/` 总字节数，Hub 启动与每日清理各跑一次。超限时按上表「可删」类从低代价到高代价、类内最旧优先回收：`log/out` → `log/t-archive` → `log/archive` → `log/t`（只收文件名毫秒时间戳前缀早于一天的整轮文件，不碰 `t/event/`）→ `log/plan`；仍超再把 `log/index` 截尾保留 1 MiB（UTF-8/整行对齐，读侧只读尾巴，兼容不变）。表中标「需保留」的数据（chat/jobs/task/cron/queue/room-results/backups 等）永不按总量回收；可删类收尽仍超上限只记错误日志，不强行清持久数据。

编译缓存分两处：主仓 `target/` 与 `runtime/cargo-target/<hash>/`（任务 worktree 共享）。dev profile 对依赖关闭 debuginfo、工作区保留行表（见 `Cargo.toml`），产物体积与编译耗时显著下降；release 另加 `strip = "symbols"`，发布二进制去掉符号表（调试走 dev）。update 编译前自动清理两处缓存中 7 天未写入的产物条目（`repo_policy::prune_build_caches`），缺失产物由 cargo 按需重建，无需手工维护；旧布局的裸 `runtime/cargo-target/debug/` 已废弃，可直接删除。

Headless 轮次计时的 `prompt_bytes` 是追加职责、规则和附件前的提示字节数；`input_tokens` 和 `cache_read_tokens` 来自后端用量事件，未报告时为 `null`。新日志不再写入按正文估算的 `prompt_tokens` 和 `prompt_token_sections`，旧日志不改写。

执行器会话的工具事件可携带结构化展示字段 `data.display`：`label` 是进度动作名（≤24 字符，仅限 ASCII 字母数字标点、常用汉字与空格，须通过工具事件回执校验），`keyword` 是目标词，`path` 是相对文件路径。内核原样渲染进度并把 `label` 写入工具回执，不再从命令文本推断产品语义（Chrome/osascript、sql+todos 特判已移除）；未提供 `display` 时沿用通用工具词表兜底。验收补验对内核词表外的合法动作按真实成功回执采信；已知非证据动作（修改、派发、调用等）仍排除。

适配器契约的权威样例在 `src/agent/fixtures/adapter-contract.json`：工具事件与渲染期望、`session_options` 合并期望、actions 的 prepare/commit stdin/stdout 形状。内核测试直接消费该文件；rumi-executor-python 等适配器仓库应同步此文件互跑，契约变更先改样例再改两侧实现。

联想（mulling）的线上形状已冻结：`ruminate` 请求携带 `prompt_template` 与一对词条（`label/source/excerpt/kind`；`kind` 缺省 `keyword`，取值 keyword/conversation/note/task/executor/reflection），回执 `rumination_result` 的 `result` 为 `Ok({label,insight,evidence?})` 或 `Err(原因)`；模板占位符固定为 `{{词A}}`、`{{词B}}`、`{{描述A}}`、`{{描述B}}`。琢磨产物是强制检索型：Hub 先从账本卡、笔记和 git 回读真实依据（`evidence` 数组，每项 `kind`∈task/note/git、`reference` 为卡号／笔记名／提交 sha、`excerpt` 由 Hub 检索填充），模型只能引用检索清单里的 reference；检索不到依据就回 `Err`，不凭印象生成，模型未挂依据的产物 `evidence` 为空、按推断对待。`evidence` 缺省省略，旧 `{label,insight}` 形状仍可解析。知识内容（词条、模板、Loop 意图、笔记）是数据，随执行器调优迭代；改 schema 属协议变更，须跑全工作区测试并保持旧形状可解析（见 rumi-core 的 mull 往返测试）。

`src/prompts/` 按协议／内核策略／数据三层划界，各层归属与逐文件职责见 [03-agent-tools-and-prompts](architecture/03-agent-tools-and-prompts.md)。**协议**层（决策 JSON 结构与机器标记——房间点名的 `read/write/reply/task` 决定、独立验收的 JSON 数组（`text/result/receipt_id/evidence`）、`not_executed`、`task_statuses`、`RUMI_COMMIT`、cron 巡检 `REPORT`（`checked/no_change/progress/blocked`）、联想 `MULL_LINK`）冻结，改动须跑全工作区测试并保持解析兼容。**数据**层（执行器 `duty/usage/actions`、`link_rules`、`session_options`、`agent-models.json`、联想模板与词条、规则笔记、cron 卡内容）运行期可调，改进执行器只改这一层，不改 Rust。duty 是参考数据不是指令，不把内核路由策略搬进 duty。

带派单批次 ID 的任务以 `log/task/<id>.json` 为状态权威；看板读取该快照，不用 `log/jobs` 的旧批次回执反推终态。`log/jobs` 的身份是**执行历史**（不是活跃索引）：只要卡片快照仍在原处，它的 job 行就保留，软删除与自动收口都不触发回收；唯一的自动回收路径是归档清理把文件搬走并校验摘录（`archive_moved`）。它同时为未带批次 ID 的旧卡提供兼容投影。`log/queue.json` 只恢复待执行请求，恢复时核对其批次是否仍匹配卡片；它不是第二份任务状态。

### 卡片可见性、收口与归档语义（定案）

三个字段各管一件事，不再混用：

- `deleted`（布尔）＝**可见性**。用户软删除后列表/看板不再显示，与是否收口、是否归档正交。
- `auto_closed`（布尔）＝**自动收口**。完成且确实没活干，或已取消；记录仍在原处，只是不用再跟。取代历史上塞进 `archived` 的 `auto/done`、`auto/cancelled` 标记。
- `archived`（字符串）＝**归档目录路径**。空＝记录仍在原处；非空＝`archive_clean` 已把文件搬走并校验摘录。不再承载任何收口标记。

判断「已收口、不再跟进」统一用 `TaskRecord::closed_off()`（＝`auto_closed() || archive_moved()`），替代旧代码散落的 `archived.is_empty()`。

**旧数据迁移**（`ledger::task::migrate_legacy`，在读盘 `load_disk`/`cron_input` 与落盘 `save_snapshot` 边界幂等执行，存量卡不批量改写，下一次读写自然收口）：`archived` 里的 `auto/done`、`auto/cancelled` 搬进 `auto_closed=true` 并清空 `archived`。`deleted` 与终态一律不动，**不静默改变任何既有卡的可见状态**；收口判定（`closed_off`）对迁移前后的卡给出相同结果。

### 旧数值优先级与历史遗留字段

- **旧自由整数 `priority`**：合法档位是 P0=2 / P1=1 / P2=0，另有哨兵 `AUTO_PRIORITY=i32::MIN`。旧卡里超出 {0,1,2} 的自由整数（如 50、99）过去被 `tier_from_priority` 静默显示成 P0。现在 `migrate_legacy` 对**已不再排期**的卡（`deleted`、已收口/归档搬走、或执行已终态）把它们显式归一到 P1，原值存入 `legacy_priority` 备查，不再静默塌成 P0。**仍会排期的活跃卡（planned/queued/running/paused）不改写**：调度器按原始整数排序，那里的自由整数是有意义的排队权重，改写会动到真实调度顺序。实测受影响卡全是终态或已删除，无调度副作用；逐条对照见 P- 笔记 `P-Rumi-账本身份定案-20261217`（`~/.rumi/notes/`，历史定案记录，不进仓库）。
- **`historical_fields`**：上一轮字段清理 retired 的 4 个只写内核键 `queue_seq`、`empty_continue_streak`、`technical_continue_streak`、`technical_continue_error` 由 `migrate_legacy` 清除，不再随保存原样保留。执行器注入的业务键（`aide_sessions`、`workflow_id`、`iteration`、`aide_execution_session` 等）**保留**：内核不固化也不删除执行器业务字段（见「执行器外部注入」原则）。

### 恢复副本

新副本统一写入 `log/backups/<来源>/<批次>/`，保留原文件名；Unix 上备份目录为 `0700`、文件为 `0600`。暂不自动过期。已有 `backups/`、`.bak`、人工快照、`Archive-*` 笔记和 `log/archive/` 不自动迁移。

数据目录的顶层分类为 `log/`、`executors/`、`notes/`、`rooms/`、`runtime/`；主配置和密钥仍在根层。MCP stderr 写到 `log/mcp/`，共享构建缓存、通知待发队列和集成脚本归到 `runtime/`。已有 `notify/outbox/` 在新队列不存在时继续使用，升级不自动搬动旧目录。Figma、Android 等工具可把本地资产放到 `executors/<id>/`；只有安装了可执行适配器并登记清单才可独立派单。

执行器清单与职责统一从 `executors/<id>/` 读取和写入。升级前若有只存在旧目录的执行器，按原 ID 登记 `executor.json` 并保存职责正文；Rumi 不会自动迁移或删除旧文件。任务状态与实际运行位置分别归任务卡和 Hub，不写入执行器清单。

`executor.json` 可选 `link_rules` 数组，用于把 Markdown 链接目标、裸引用和整段行内代码转换成可点链接。例如：

```json
{
  "link_rules": [
    {"match": "regex", "pattern": "SES_(\\d+)", "url_template": "aide://session/$1"}
  ]
}
```

`match` 为 `regex` 或 `prefix`。正则模板用 `$1` 等引用捕获组，前缀模板用 `$1` 引用前缀之后的内容（裸引用到空白为止）；`$0` 是完整匹配。显式 Markdown 目标和行内代码须整段命中，裸引用在词边界匹配。产物 schema 白名单固定为 `http`、`https`、`rumi-note`、`rumi-task`、`aide`：模板必须以其中之一的固定 scheme 开头（`http`/`https`/`aide` 还须写成 `scheme://` 形式），展开后仍要通过同一白名单与 URL 校验（须有非空 host、不得带用户名或口令、不得含空白或控制字符）；白名单之外的 schema 一律不产出链接。规则是数据，不会求值或运行命令；`aide` 等外部协议由操作系统中已安装的处理器打开。

Rumi 启动时读取当前数据目录下的清单（包括归档执行器，便于阅读旧文档），不随执行器操作热更新。有效执行器规则优先于内置链接；同一清单中数组后项优先，跨清单以 `executor.json` 的修改时间为声明顺序，同时间以 ID 字典序靠后者优先。无效声明写入服务错误日志。

外部动作在执行器清单的 `actions` 登记：键是动作名，值包含面向模型的 `description` 和固定绝对路径的 `command` argv。命令通过 stdin 接收 `prepare` / `commit` JSON；适配器实现目标解析、业务规则和外部操作，Hub 只负责精确授权、私有预览、用户确认与一次性提交。仅当 `permissions.session.allow` 精确放行 `executor_action/<执行器>/<动作>` 时，工作区主人才能在房间里用 `@执行器` 提议该动作；普通对话不提供动作工具。业务识别、ID 规则及消息内容都属于适配器，不在 Rust 中固化。

适配器从 stdin 读取 `{"phase":"prepare","arguments":{...}}`，只做预检，不产生写入，返回 `{"preview":{...},"draft":{...}}`。Hub 仅向发起人展示预览，绑定执行器、发起人和草稿；用户点击「确认执行」（终端没有鼠标时可回复该次确认码）后，Hub 重新检查授权并只调用一次 `{"phase":"commit","draft":{...},"confirmation_id":"UUID"}`。适配器须复验外部账号和目标，尽可能以 `confirmation_id` 作为幂等键，并返回真实 JSON 回执。确认五分钟内有效，清屏或重启后失效；状态不明不自动重发，不建任务卡。

`executor.json` 可选 `usage` 字符串，和 `process` 同级，用简短自然语言描述适用场景、走什么入口、哪些事不做。例如 DWS：

```json
{
  "usage": "钉钉业务查询走已授权的 MCP 工具；health 只检查 DWS 连通性，不代表已查询业务数据。"
}
```

把这段字段合并进现有清单，不替换 `process`。房间点名时，Hub 把 `usage` 交给模型理解意图；`rumi_executor` 的 `list` / `get` 也返回它（最多 1,000 字）。它不是指令，不注册操作、不改写 argv、不授予权限。不要写凭据、命令参数或私有数据。

会话 MCP 只从 Hub 本机的 `mcp.json` 加载。若旧配置只存在设备上传的 `mcp-configs.json`，请由 Hub 管理者核对并把需要的服务器登记到 Hub 的 `mcp.json`，再在 `permissions.session.allow` 授予 `mcp/<名称>/<tool>` 精确项或 `mcp/<名称>/**` 整组通配。不会自动把设备上的命令、环境变量或凭据搬到 Hub。任务执行位置和任务侧 MCP 配置不变。

### 任务运行方式

管理员用 `rumi executor --help` 查看本机维护命令；配置运行方式需 `rumi_executor` 和 `rumi_executor/configure`，该授权不授予模型。切换前先清空在途任务；配置改动只影响之后启动的任务。`configure` 保留原身份、职责和归档状态，切换时清除旧后端字段；仅更换 Python 适配器时可省略 `env_files` 保留路径映射。不要把凭据放进命令参数。

`executor test` 优先执行清单顶层可选的 `version` argv（如 `["/usr/local/bin/copilot","--version"]`），任何后端都可登记，真正运行程序并回传 `check: version`、`executed: true` 与程序输出，作为探活依据；用 `executor {"action":"update","id":"<ID>","version":[...]}` 登记，传 `[]` 清除，`configure` 切换后端时保留。未登记 version 时，只有在 `check: probe` 且 `executed: true` 时才真正执行了管理员登记的 `process.probe`。headless/Python/本机回合只检查运行配置，不证明进程已启动、已登录或协议可用；headless 的 `transport_argv` 显示显式数组或旧格式的传输参数。外部执行端另查在线席位。旧 `process` 任务只接受已登记的操作名，参数按 argv 传递，不经 shell；需要理解自然语言的任务使用外部 Python 适配器或已有执行端。任务文本写成「操作名 参数…」时按空白切分为位置参数，替换 `operations` 模板里的 `{0}`、`{1}`；模板没有占位符却带参数、或用到的槽位多于实参，都直接拒绝，不做模糊匹配。模板里写 `{@}` 表示吃掉该位置之后的全部参数，用于 `["{@}"]` 这类整条指令透传，一个模板最多一处。参数中不允许出现 `--yes`：process 通道不能自行确认，确认由 Rumi 完成。

Hub 和 runner 的服务日志新写入 `log/service/`。节点配额首选 `runtime/config/execution-nodes.json`，未找到时仍读取旧根层文件。

`tunnel-connect` 的 SSH 隧道状态写入 `runtime/hub-tunnel/`；旧根层 `hub-tunnel/` 的控制套接字仍受支持。`tunnel-status` 用 `stopped` 表示无状态、`starting` 表示正在连接、`stale` 表示有目录但没有控制路径；控制路径存在时，须通过 SSH 检查才报告 `running`。重连可回收新位置的残留状态，不自动移除控制路径或旧目录。

- `config-migrate/`：从命令回执定位批次。停用相关进程后，将原文件按名复制回数据目录并保留私有权限；只移开本次新建、迁移前不存在的合并文件，否则新配置仍优先生效。不要用旧批次覆盖之后的有效修改。
- `history-corrupt/`：从错误日志定位批次。副本可能不是合法 JSON，只用于取证或离线修复；不要直接覆盖可用的 `hist.json`。备份失败时 Hub 拒绝启动并保留原文件。

## 二、本机实测体积

`~/.rumi` 合计 **1,783,222,272 B（约 1.7 GiB）**，直属文件 62 个（547,203 B）。

| 目录 | 字节 | 文件数 |
|---|---|---|
| `rooms/` | 1,383,710,720 | 815 |
| `log/` | 382,423,040 | 4,557 |
| `bin/` | 9,736,192 | 3 |
| `backup/` | 5,935,104 | 7 |
| `notes/` | 1,024,000 | 173 |
| `notes.bak.20261203-124450-orig/` | 335,872 | 56 |
| `app-trace/` | 86,016 | 20 |
| `notes-migration/` | 32,768 | 3 |
| `archive/`、`runtime/` | 各 8,192 | 1、2 |
| `hub-tunnel/`、`secrets/` | 各 4,096 | 各 1 |
| `executors/`、`spool/` | 0 | 0（仓库默认职责在 `src/prompts/duties/`） |

`log/` 合计 **382,423,040 B（约 365 MiB）**：

| 子目录 / 文件 | 字节 | 文件数 |
|---|---|---|
| `jobs`（文件） | 132,998,434 | 1 |
| `archive/` | 116,215,808 | 679 |
| `t/` | 54,386,688 | 900 |
| `task/` | 40,251,392 | 2,676 |
| `out/` | 15,302,656 | 33 |
| `dev/` | 1,843,200 | 149 |
| `chat`（文件） | 2,609,752 | 1 |
| `cron/` | 520,192 | 11 |
| `index`（文件） | 341,775 | 1 |
| `notes-backup/` | 282,624 | 3 |
| `rule-summary-backup-20261205-003039/` | 159,744 | 30 |
| `plan/` | 151,552 | 37 |
| `r-drift-2026-12-03/` | 98,304 | 15 |
| `cfg-sync-20261204/` | 73,728 | 1 |
| `notes-bak-20261203-2215/` | 69,632 | 1 |
| `fact-check/` | 20,480 | 5 |
| `queue.json`（文件） | 9,399 | 1 |
| `mcp-backup-20261203-233000/` | 12,288 | 2 |
| `rule-usage/` | 4,096 | 1 |
| `index.lock`（文件） | 0 | 1 |
| 5 个 `*.tgz` + 4 个 `hub-*.log`／`maxqa-*.log` | 约 663,000 | 9 |

单个最大文件 top 3：`log/jobs`（127 MiB）、`rooms/smc20502/log/t/relay/1a1ce614a27-66.jsonl`（20 MiB）、`rooms/smc20502/log/t/relay/1a1c4e7bd3c-29.jsonl`（19 MiB）。
