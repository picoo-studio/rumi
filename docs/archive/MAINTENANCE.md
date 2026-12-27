# rumi 数据目录维护

本文讲数据目录各路径的语义与清理安全性，不记录某次本机盘点的体积数字——占用随时会变。要查当前占用，直接看目录：

```sh
# 数据目录总量（`~/.rumi` 为默认路径）
du -sh ~/.rumi
du -sh ~/.rumi/* | sort -hr | head -20

# 最大的日志分支
find ~/.rumi/log -maxdepth 2 -type f -exec du -h {} + | sort -hr | head -20
```

`log/jobs`、`log/chat` 是追加写的，路径语义与清理安全性见下表。

## 一、目录语义与清理安全性

| 路径 | 写入方（源文件） | 增长方式 | 清理安全性 |
|---|---|---|---|
| `log/t/` | `src/agent/archive.rs` 的 `open_turn`/`Rec`（一轮一个文件） | 每轮追加；**有自动轮转**：活动目录超 `turn_log_active_max_bytes`（默认 50 MiB）就把最旧文件 gz 进 `t-archive`；总量超上限时一天前的整轮文件按最旧回收 | 可删（丢历史全文） |
| `log/t-archive/` | `src/agent/archive.rs` | **有自动轮转**：超 `turn_log_archive_max_bytes`（默认 200 MiB）删最旧；总量超上限时按最旧回收 | 可删 |
| `log/t/event/` | `src/ledger/task/events.rs` 的 `record_turn_tool_event`（经 `hub/dispatch.rs` 的 `on_task_event` 路由） | 无归属卡的执行轮（对话/前台/cron 轮等）一 job 一个 `.jsonl`；旧清理器已移除，目录不再自动回收 | 可删（丢轮次工具证据；读侧 `read_tool_events` 会合并此目录与任务事件目录） |
| `log/out/` | `src/agent/archive.rs`（`SPILL_BYTES = 256 KiB`） | 一个超长输出一个 `.txt`；总量超上限时按最旧回收（总量回收的第一优先类） | 可删（日志里仍留头尾摘要） |
| `log/chat` | `src/agent/archive.rs` 的 `append_chat`、`read_room_chat_tail`（一行一条） | 追加；**有自动轮转**：超 10 MiB 截断只留尾部（旧清理器（已移除） 的 `truncate_chat`） | 需保留（房间回放数据源） |
| `log/room-results/` | 房间长回复全文，聊天预览引用 ID | 独立于 `log/chat`，不随该日志轮转；按 ID 分页读取 | 备份聊天时一并保留 |
| `log/jobs` | `src/agent/archive.rs`（TSV 一行一次状态变化） | 追加；**身份是执行历史，不是活跃索引**：每日 `prune_jobs` 保留所有快照仍在原处的卡（含软删除、自动收口）的行，只有归档清理搬走文件并校验摘录后才回收；同一 job 连续 inflight 进度行只留最后一行，执行中进度行轻量且 5s 节流（`persist_progress`） | 需保留（派发留档与执行历史） |
| `log/task/` | `src/ledger/task/mod.rs` | 一张卡一组文件；`event/tool/<job>.jsonl` 只放**归属任务卡**的 job 工具事件（无卡轮次的事件在 `log/t/event/`）；每日清**已归档搬走**卡的 `.log`／`.event` 等，快照仍在原处（含软删除、自动收口）的卡产物保留，`<id>.json` 快照保留 | 需保留（任务卡本体） |
| `log/cron/` | `src/integrations/cron/mod.rs` | **无上限增长**（＝cron 定时任务数） | 需保留 |
| `log/plan/` | `src/ledger/plan.rs` | 一 job 一文件；总量超上限时按最旧回收 | 可删，但丢步骤进度 |
| `log/queue.json` | `src/hub/scheduler.rs` 的 `save_queue`（tmp+rename） | 有界 | 需保留（队列快照） |
| `log/index` | `src/agent/archive.rs` | 一行一轮；总量超限且可删类收尽后截尾保留 1 MiB（读侧只读尾巴定位上一轮文件） | 可删，但丢轮次→文件映射 |
| `log/index.lock` | `src/agent/archive.rs`（0 字节） | 不增长 | 需保留（锁文件） |
| `log/archive/<date>/` | 历史归档副本（归档命令已移除） | 不再增长 | 可删 |
| `log/service/error.log` | `src/lib.rs` | 追加；**有自动轮转**：超 1 MiB 转 `.1`／`.2`；旧根层错误日志仍纳入轮转 | 可删 |
| `log/dev/`、`log/notes-backup*/`、`log/r-*/`、`log/cfg-sync*/`、`log/fact-check/`、`log/rule-usage/`、`log/rule-summary-backup*/`、`log/mcp-backup*/`、`log/*.tgz`、`log/hub-*.log` | **源码中未找到写入方**（全仓 grep 无匹配），疑为历史维护与手工产物 | 不增长 | 可删；语义**未核实** |
| `executors/` | `src/executor.rs` | 按实例增长，无轮转 | 需保留（清单、职责和本机私有配置） |
| `rooms/<room>/` | **源码中未找到写入方**，是旧版按房间分数据目录的遗留 | 不增长（旧数据） | 可删；语义**未核实** |
| `notes/` | `src/agent/tools/note.rs` | 按笔记数量增长 | 需保留（笔记与长期规则唯一真相） |
| `skills/` | 技能发现已移除，本版本不再读取（用户或外部工具链投放的旧目录） | 不增长 | 可删 |
| `rumi.key`、`rumi.config.json`、`hub.token`、`llm.key`、`secrets/` | 口令密钥与合并配置 | 不增长 | 需保留（删了要重配） |
| `hub-history.json` | `src/client/device/hub_config.rs` 的 `record_hub_history`（成功连接后 tmp+rename，权限 600） | 有界（只留最近成功连过的若干台） | 可删（只丢 `/hub` 的快捷列表；文件含服务器口令，按密钥对待） |
| `runtime/*.json` | 心跳 | 按进程存活清理 | 交给清理器 |
| `runtime/cargo-target/<hash>/` | `src/repo_policy.rs`（按主仓 git common dir 哈希的共享编译目录；worktree 自动化已移除，目录仍按同一哈希复用） | cargo 只增不删；**有自动清理**：每次 update 编译前 `prune_build_caches` 删除 7 天未写入的 `deps/build/.fingerprint/incremental` 产物条目 | 可删（纯编译缓存，cargo 按需重建） |
| `log/backups/` | 配置迁移与损坏历史的恢复副本 | 按来源与批次写入，当前不自动删除 | 核对恢复需求后手动清理 |
| `backup/`、`notes.bak.*` 等旧副本 | 历史备份或人工快照 | 不归当前备份写入或清理机制管理 | 先确认来源，不按文件名批量清理 |

**维护边界**：诊断文件按各自的轮转规则处理；任务、队列、聊天回放等持久数据不能按日志目录整体清理。恢复副本与人工快照按各自来源核对后再处理。

worktree 自动化已移除：任务卡结案不再自动回收 `.worktrees/<id>` 或本地 `task/<id>` 分支，也没有 `rumi worktree` 子命令；遗留的 worktree 与分支由人工按需清理。

**日志总量上限**：`runtime.log_total_max_bytes`（缺省 200 MiB，`0` 视为无效回落缺省；旧清理器（已移除） 的 `enforce_log_total_cap`）管 `log/` 总字节数，Hub 启动与每日清理各跑一次。超限时按上表「可删」类从低代价到高代价、类内最旧优先回收：`log/out` → `log/t-archive` → `log/archive` → `log/t`（只收文件名毫秒时间戳前缀早于一天的整轮文件，不碰 `t/event/`）→ `log/plan`；仍超再把 `log/index` 截尾保留 1 MiB（UTF-8/整行对齐，读侧只读尾巴，兼容不变）。表中标「需保留」的数据（chat/jobs/task/cron/queue/room-results/backups 等）永不按总量回收；可删类收尽仍超上限只记错误日志，不强行清持久数据。

编译缓存分两处：主仓 `target/` 与 `runtime/cargo-target/<hash>/`（按主仓 git common dir 哈希复用；worktree 自动化已移除）。dev profile 对依赖关闭 debuginfo、工作区保留行表（见 `Cargo.toml`），产物体积与编译耗时显著下降；release 另加 `strip = "symbols"`，发布二进制去掉符号表（调试走 dev）。update 编译前自动清理两处缓存中 7 天未写入的产物条目（`repo_policy::prune_build_caches`），缺失产物由 cargo 按需重建，无需手工维护。

Headless 轮次计时的 `prompt_bytes` 是追加职责、规则和附件前的提示字节数；`input_tokens` 和 `cache_read_tokens` 来自后端用量事件，未报告时为 `null`。新日志不再写入按正文估算的 `prompt_tokens` 和 `prompt_token_sections`，旧日志不改写。

执行器会话的工具事件可携带结构化展示字段 `data.display`：`label` 是进度动作名（≤24 字符，仅限 ASCII 字母数字标点、常用汉字与空格，须通过工具事件回执校验），`keyword` 是目标词，`path` 是相对文件路径。内核原样渲染进度并把 `label` 写入工具回执，不再从命令文本推断产品语义（Chrome/osascript、sql+todos 特判已移除）；未提供 `display` 时沿用通用工具词表兜底；已知非证据动作（修改、派发、调用等）仍排除。

外部执行器（进程/Python 适配器、动作目录、链接规则）已移除：`src/agent/fixtures/adapter-contract.json` 已不被内核测试消费，只作为旧契约样例留在仓库；工具事件 `display` 字段的契约口径与测试仍在 `src/agent/`。

历史遗留、现行代码不读写：琢磨（mulling）已退役。`rumi-core` 仍保留 `ruminate`/`rumination_result` 等线上变体与解析往返测试，仅作旧客户端兼容；Hub 收到 `ClientMsg::Mull` 一律回「琢磨已退役」，不再检索或生成产物。

`src/prompts/` 按协议／内核策略／数据三层划界，各层归属与逐文件职责见 [03-agent-tools-and-prompts](architecture/03-agent-tools-and-prompts.md)。**协议**层（决策 JSON 结构与机器标记——房间点名的 `read/write/reply/task` 决定、`RUMI_COMMIT`、cron 巡检 `REPORT`（`checked/no_change/progress/blocked`））冻结，改动须跑全工作区测试并保持解析兼容；历史遗留、现行代码不读写：旧验收 JSON 数组、`not_executed`、`task_statuses`、联想 `MULL_LINK` 已移除。**数据**层（执行器 `duty/usage/actions`、`link_rules`、`session_options`、`agent-models.json`、cron 卡内容；规则笔记按需读取，不再自动注入 agent 常驻提示）运行期可调，改进执行器只改这一层，不改 Rust。duty 是参考数据不是指令，不把内核路由策略搬进 duty。

带派单批次 ID 的任务以 `log/task/<id>.json` 为状态权威；看板读取该快照，不用 `log/jobs` 的旧批次回执反推终态。`log/jobs` 的身份是**执行历史**（不是活跃索引）：只要卡片快照仍在原处，它的 job 行就保留，软删除与自动收口都不触发回收；唯一的自动回收路径是归档清理把文件搬走并校验摘录（`archive_moved`）。它同时为未带批次 ID 的旧卡提供兼容投影。`log/queue.json` 只恢复待执行请求，恢复时核对其批次是否仍匹配卡片；它不是第二份任务状态。

### 卡片可见性、收口与归档语义（定案）

三个字段各管一件事，不再混用：

- `deleted`（布尔）＝**可见性**。用户软删除后列表/看板不再显示，与是否收口、是否归档正交。
- `auto_closed`（布尔）＝**自动收口**。完成且确实没活干，或已取消；记录仍在原处，只是不用再跟。取代历史上塞进 `archived` 的 `auto/done`、`auto/cancelled` 标记。
- `archived`（字符串）＝**归档目录路径**。空＝记录仍在原处；非空＝`archive_clean` 已把文件搬走并校验摘录。不再承载任何收口标记。

判断「已收口、不再跟进」统一用 `TaskRecord::closed_off()`（＝`auto_closed() || archive_moved()`），替代旧代码散落的 `archived.is_empty()`。

**旧数据迁移**（`ledger::task::migrate_legacy`，在读盘 `load_disk`/`cron_input` 与落盘 `save_snapshot` 边界幂等执行，存量卡不批量改写，下一次读写自然收口）：`archived` 里的 `auto/done`、`auto/cancelled` 搬进 `auto_closed=true` 并清空 `archived`。`deleted` 与终态一律不动，**不静默改变任何既有卡的可见状态**；收口判定（`closed_off`）对迁移前后的卡给出相同结果。

### 历史遗留字段

- **`historical_fields`**：上一轮字段清理 retired 的 4 个只写内核键 `queue_seq`、`empty_continue_streak`、`technical_continue_streak`、`technical_continue_error` 由 `migrate_legacy` 清除，不再随保存原样保留。执行器注入的业务键（`workflow_id`、`iteration` 等）**保留**：内核不固化也不删除执行器业务字段（见「执行器外部注入」原则）。

### 恢复副本

新副本统一写入 `log/backups/<来源>/<批次>/`，保留原文件名；Unix 上备份目录为 `0700`、文件为 `0600`。暂不自动过期。已有 `backups/`、`.bak`、人工快照、`Archive-*` 笔记和 `log/archive/` 不自动迁移。

数据目录的顶层分类为 `log/`、`executors/`、`notes/`、`rooms/`、`runtime/`；主配置和密钥仍在根层。MCP stderr 写到 `log/mcp/`，共享构建缓存、通知待发队列和集成脚本归到 `runtime/`。已有 `notify/outbox/` 在新队列不存在时继续使用，升级不自动搬动旧目录。`executors/<id>/` 放执行器清单（`executor.json`）与职责正文；外部可执行适配器已移除，`local: true` 的清单让 Hub 在本机跑 Rig 回合，其余任务由在线设备上的 runner/TUI 承接。

执行器清单与职责统一从 `executors/<id>/` 读取和写入。升级前若有只存在旧目录的执行器，按原 ID 登记 `executor.json` 并保存职责正文；Rumi 不会自动迁移或删除旧文件。任务状态与实际运行位置分别归任务卡和 Hub，不写入执行器清单。

`executor.json` 的 `link_rules`（外部链接规则）与 `actions`（外部动作目录）字段已废弃且不再读取：链接只做内置解析，外部动作的授权/预览/确认链路随外部执行器移除。旧清单里留着这两个字段不报错，但不会生效。

`executor.json` 可选 `usage` 字符串，用简短自然语言描述适用场景、走什么入口、哪些事不做。例如 DWS：

```json
{
  "usage": "钉钉业务查询走已授权的 MCP 工具；health 只检查 DWS 连通性，不代表已查询业务数据。"
}
```

把这段字段合并进现有清单即可。房间点名时，Hub 把 `usage` 交给模型理解意图（裁到 1,000 字）；它不是指令，不注册操作、不改写 argv、不授予权限。不要写凭据、命令参数或私有数据。旧的 `rumi_executor` 工具已移除，不再有对应的 list/get 入口。

会话 MCP 只从 Hub 本机的 `mcp.json` 加载，并在 `permissions.session.allow` 授予 `mcp/<名称>/<tool>` 精确项或 `mcp/<名称>/**` 整组通配。`mcp-configs.json` 按人快照已移除，不会自动把设备上的命令、环境变量或凭据搬到 Hub。任务执行端一律使用执行设备自己的 `mcp.json`（Hub 本机任务即 Hub 的 `mcp.json`），Hub 不再随 Job 下发 MCP 配置。执行器清单与 MCP server 能力由设备持有并在入会时上报，不跨设备同步。

### 任务运行方式

执行器清单里不再有运行方式（后端）配置：`rumi executor` 子命令与 `rumi_executor` 工具均已移除，配置改动只影响之后启动的任务；切换执行位置由任务的 `dispatch` 契约决定，任务状态归任务卡、实际运行位置归 Hub。不要把凭据放进命令参数。

`executor test` 与清单里可选的 `version` argv 字段随外部执行器一并移除：探活与实际执行由设备上的 runner/TUI 承接，清单不再登记可执行程序。

Hub 和 runner 的服务日志新写入 `log/service/`。节点配额首选 `runtime/config/execution-nodes.json`，未找到时仍读取旧根层文件。

`rumi device tunnel-connect`/`tunnel-status` 与 SSH 隧道状态目录已随隧道适配移除；旧 `hub-tunnel/` 目录不再读写，可人工清理。

- `config-migrate/`：从命令回执定位批次。停用相关进程后，将原文件按名复制回数据目录并保留私有权限；只移开本次新建、迁移前不存在的合并文件，否则新配置仍优先生效。不要用旧批次覆盖之后的有效修改。
- `history-corrupt/`：从错误日志定位批次。副本可能不是合法 JSON，只用于取证或离线修复；不要直接覆盖可用的 `hist.json`。备份失败时 Hub 拒绝启动并保留原文件。
