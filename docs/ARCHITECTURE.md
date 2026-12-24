# Rumi 架构文档

本文是 rumi 仓库的架构主文档：只讲稳定的整体形状、依赖方向、落盘布局、主链路与横切约束。逐模块职责、关键类型/函数与不变量见 [architecture/](architecture/) 分册；配置与用法见 [GETTING-STARTED.md](GETTING-STARTED.md)；数据目录维护见 [MAINTENANCE.md](MAINTENANCE.md)。

文档只写稳定事实：不记录行号、文件行数、测试数量或本机测量值。找实现位置用文中的符号名搜索源码；文件清单、本地链接与关键符号的一致性由 `scripts/docs-check.py` 在 CI 中检查。

## 1. 整体形状：一个 Hub 控制平面，多种执行姿态

Rumi 是「单 Hub 多客户端」的房间式协作系统，同时也是围绕任务账本搭起来的单人编排控制平面：所有状态权威集中在 Hub 进程，客户端（人用的 TUI、执行端 runner、外部执行器、手机/静默工具）都通过同一条 TCP 线协议（`rumi-core`）入会。控制平面只做路由、记账、调度、收尾与判停；真正的执行由可插拔执行器完成。

同一个 `rumi` 二进制按启动参数承担三种本机姿态，外加按适配器契约接入的外部执行器：

| 姿态 | 启动方式 | 职责 | 关键入口 |
|---|---|---|---|
| **Hub** | `rumi serve`（缺省端口 8787） | 房间/DM 路由、任务账本、队列调度、执行收口、cron 到点调度、权限门控；可选 HTTP 派发通道 | `src/hub/mod.rs::start_hub`；启动元数据写 `{data}/hub.json` |
| **TUI 客户端** | `rumi`（交互界面；`--edit` 控制工作区编辑能力，缺省 true） | 人用的聊天/任务/笔记/cron 面板；只渲染与发命令，**本地不做任务状态机**；本机无 Hub 时可自动拉起 | `src/client/tui/mod.rs`；`src/cli/mod.rs::run` |
| **runner 执行端** | `rumi runner` | 领 `ServerMsg::Job`、在本机跑 headless 执行（LLM 回合 + 工具）、上报进度、交回执；占执行位（seat） | `src/client/runner.rs`、`src/client/execution.rs` |
| **外部执行器** | 不启动 rumi 二进制；按 `rumi-executor-python` 适配器契约接入 | 内核不固化执行器 ID/业务路由；执行器归设备持有，清单存本机 `executors/<id>/executor.json` + 职责文件，入会后由设备上报摘要；Hub 只在内存 Seat 保存在线投影、不落盘不同步 | `src/executor.rs`、`src/hub/external_executor.rs` |

辅助姿态：`rumi send`（静默派发客户端，名字固定 `send`，只可派单）；手机 chat-only 入会（不跑模型、不编辑工作区）；`rumi channel cron`、`rumi device`、`rumi notify`、`rumi result` 等命令行入口。旧命令 `fix/task/jobs/log/cron/prefs/agent` 与旧会话命令已移除并给出改用指引。

执行位置由 Hub 决定：chat 走 Hub 本机 LLM 会话；任务类在本机由 `rumi` 回合或 headless runner 执行，外部执行器按登记的进程/Python 适配器拉起；其他主机交给对应设备的在线 runner。执行器寻址形如 `owner/device/executor`，裸名仅在唯一宿主时可用。

## 2. crate 与模块依赖方向

工作区两个 crate：`rumi`（应用）与 `crates/rumi-core`（共享线协议）。**依赖方向单向**：`rumi → rumi-core`，`rumi-core` 不依赖应用侧任何代码。

```
crates/rumi-core:  protocol ← wire ← client
                   protocol ← tcp ↗        （帧格式：4 字节 LE 长度 + 单 JSON）
        ▲
        │ rumi_core::{protocol, wire, tcp, client}
src/（rumi 应用）
  cli ──────────► hub（start_hub） / client（tui、send、device）
  hub ──────────► ledger（任务账本） / agent（llm、archive） / executor
                  / integrations（cron 定义） / presentation / security
  client/tui ───► rumi-core + presentation（渲染口径）；不直接碰 ledger
  client/runner ► client/execution ► agent（headless 执行）
  agent ────────► agent/tools ► security/perm（权限）+ hub RPC（经 device_rpc 静默客户端）
                  / prompts（提示词装配）/ integrations（mcp、cron）
  ledger ───────► rumi-core protocol（Task/Phase 等线上类型）；不反向依赖 hub
  横切底座：lib.rs、config.rs、limits.rs（执行位）、links.rs、health.rs、backups.rs、process_util.rs
```

要点：

- **协议唯一权威**在 `crates/rumi-core/src/protocol.rs`：全部 `ClientMsg`/`ServerMsg`、任务/历史/cron 结构、常量与身份判据。`wire.rs` 编解码，`MAX_FRAME = 16 MiB`；`tcp.rs` 保活（KEEPIDLE 10s / KEEPINTVL 5s）；`client.rs` 是异步 TCP 客户端，有界出向队列 `OUT_CAP`。
- **Hub 是状态权威**：`hub/dispatch.rs` 路由消息，`hub/scheduler.rs` 管队列与调度，`hub/jobs.rs` 管执行与收口，`ledger/` 落盘账本。客户端与 Agent 工具都经 Hub 操作改状态，不另做状态机。
- **Agent 工具改账本走 Hub RPC**：`agent/tools/{task,note,cron}.rs` 经 `device_rpc.rs` 的静默客户端回 Hub，回执超时统一 10s；读侧 `task_read.rs` 本地直读投影，Hub 侧对应 `hub/dispatch/workspace.rs` 的 `task_tool_local`/`cron_tool_local`。
- **呈现层独立**：`presentation/`（回复口径 `REPLY_STYLE`、词条/链接解析、Markdown、表格）被 Hub 与 TUI 共用；终端布局、绘制和点击动作留在 `src/client/tui/`。

## 3. 落盘数据布局

数据目录 `{data}` 解析优先级：`--data` 参数 > 环境变量 `RUMI_DATA` > `$HOME/.rumi` > 相对路径 `data`。主要路径（均相对 `{data}`；格式与维护归属的细节见分册与 [MAINTENANCE.md](MAINTENANCE.md)）：

| 路径 | 内容/格式 | 写入/读取方 |
|---|---|---|
| `hist.json` | 房间/DM 可见聊天历史；写经临时文件替换，损坏先备份；对模型上下文只读不重写 | hub/history.rs、agent/rig_memory.rs |
| `log/chat` | 聊天归档 TSV：`ts\tscope\tfrom\t转义text`，追加写 | agent/archive.rs |
| `log/jobs` | **执行历史**（不是活跃索引）TSV：派发快照与进度/终态行 | agent/archive.rs、hub/jobs.rs |
| `log/task/`（含 `event/`、`job/`） | **任务卡快照与过程记录**（当前状态权威）：`<id>.json`；工具事件、事件侧车、job→task 归属索引；归档动作追加 `.filing.jsonl` | ledger/task/ |
| `log/plan/` | 执行端计划上报快照 `<job>.json` | ledger/plan.rs、ledger/cache.rs |
| `log/t/`、`log/t-archive/`、`log/index`、`log/out/` | 轮次全文归档与索引、gzip 轮转、超长输出落盘；按配置的日志上限回收 | agent/archive.rs |
| `log/cron/<id>.json`、`log/cron/runs/<id>.jsonl` | cron 定义与运行记录 | integrations/cron/、hub/cron.rs |
| `log/room-results/` | 房间长回复/查询回执分页结果 | hub/room_result.rs |
| `notes/` | 笔记 Markdown。默认 `Rule-` 全文注入、`A-` 只注入 summary 目录；`R-`/`P-`/`Archive-` 默认不注入。口径由 `rumi.config.json` 的 `rules.inject` 决定；单篇硬上限 32KB | agent/tools/note.rs、agent/rule_notes.rs |
| `skills/<技能>/` | **只读外部数据**：技能手册 `SKILL.md` 与分册；另一根是 `~/.agents/skills`，同名本机优先 | agent/skills.rs、agent/tools/skill.rs |
| `memory/checkpoints/<key>.json` | 上下文压缩检查点；键 room／dm-a-b／task-<id>／bg-<job> | agent/rig_memory.rs |
| `mcp.json`、`log/mcp/` | 会话 MCP 配置与 stdio MCP stderr 日志 | agent/rig_rmcp.rs |
| `executors/<id>/` | 执行器清单 `executor.json`、职责、适配器文件与私有配置；**设备持有，不跨设备同步** | executor.rs 及各客户端 |
| `runtime/` | 进程注册表 `<pid>.json`、通知 outbox、SSH 隧道、共享编译目录与更新标记 | device_state.rs、notify.rs、hub_tunnel.rs、update.rs |
| `rumi.config.json`、`rumi.key`、`hub.json`、`prefer-hub.json` | 配置/密钥/启动元数据/客户端首选 Hub；配置还有 `rules`、`prompts` 等节 | config.rs、cli/config.rs、client/device/hub_config.rs |

仓库侧：代码任务在 `<主仓>/.worktrees/<task_id>`、分支 `task/<id>` 中执行，登记与锁在 git 公共目录；卡落成 done 时由收尾路径自动回收：无未提交改动即删目录与本地分支，脏目录只保留并记内部日志。`rumi worktree prune` 仅作运维盘点/清理入口。

## 4. 四条主链路

### 4.1 派单 → 执行 → 收尾

1. **建卡/派单**：`rumi_task` 工具或 TUI/静默客户端发 `TaskCreate`/`Assign` → `hub/dispatch.rs` 路由 → `jobs.rs::start_independent`：校验执行者与可选派单坐标 → `duplicate_submission` 短窗口去重 → `merge_similar_task`（同主题唯一卡才并，上限 1 次）→ `assign_checked` 建 `Job{Queued}` 入队并持久化队列。建卡只需目标＋可选 TODO。
2. **调度**：`scheduler.rs::schedule` 按执行节点的后台槽位（缺省 `BACKGROUND_SLOTS`，可由 `execution-nodes.json` 配置）、依赖、资源与 lane 让位挑 job → `jobs.rs::launch_eligible` → `launch` 三路执行：Hub 本机 LLM 会话／本机 headless 或外部执行器／远端 runner。
3. **在途**：执行端进度与心跳落到 job；活性按 `RUNNER_HEARTBEAT_LEASE_MS`（180s）判死，失联自动回排队上限 `EXECUTION_LOST_REQUEUE_MAX`（2 次），超限停在 doing 并交提出人拍板。
4. **收口**：执行终态 Done/Error 经 `finish_inflight` → `settle` → `archive_card` 写 `log/jobs` 终态并投影到卡。**执行结束 ≠ 任务结案**：Done 后卡停 doing，等收尾条件满足。
5. **收尾**：终态投影触发 `maybe_finalize`：卡未删、未暂停、仍在 doing 且 `finalize_ready`＝TODO 全了结（`Done|Skipped|NoChange`）**或**回执结构化声明无事可做时，直接 `settle_done` 把卡置 done（未了结 TODO 记 skipped、清 `owner_decision`、写 result、回收 worktree），再唤醒来源会话交代结果；不再另起收尾裁判、不补差续派。执行端失联且重试未恢复时，卡落 todo 并置可机读 `owner_decision`：提出人 stop 经 `close_by_owner` 走同一 `settle_done`，start/resume/改派/追加要求则继续。
6. **重启恢复**：队列只恢复待派单；已落盘交付可继续收尾、不重派；仅有在途记录、没有可恢复队列项的卡暂停等待人工核对。

### 4.2 房间对话

入会与历史回放 → `Say`/`Dm`/`Ask` → `dispatch.rs` 语义路由（由模型输出 read/write/reply/task 结构化决定，不靠固定词句猜意图）→ chat lane 复用在途会话 job 或启动本机 LLM 会话 → rig 工具循环（交互线有轮次/时长硬预算，超限先转后台卡并用一次短推理回应用户）→ 事件经 `jobs.rs` 限流转回房间 → 可见历史写 `hist.json`、归档写 `log/chat` 与 `log/t`；长回复走 `log/room-results` 分页。上下文回放与滚动压缩在 `agent/rig_memory.rs`，追问注入见 `followup.rs`/`rig_inbox.rs`；后台 lane 终态不进聊天历史。

### 4.3 cron

定义留在集成层：`integrations/cron/` 管表达式、编辑校验与进度判定，存 `log/cron/<id>.json`，运行记录 `log/cron/runs/<id>.jsonl`。Hub 的 `hub/cron.rs` 周期扫描，到点按 `decide` 纯规则判 Fire/Skip/Idle：先原子写 `last_due` 再触发，跨重启同一时刻只触发一次；派不出去则回滚并记 `cron_deferred` 下轮补跑。**cron 运行排入独立 cron 执行槽（`CRON_SLOTS = 1`），不创建任务卡**，运行与结果只记在 Cron；本轮有真实业务推进时，结构化 `progress` 必须且只能交付一项：新任务卡 `task_id`（`rumi_task.create` 实际建立）或 `output_versions` 登记的输出笔记。单轮时间预算超限强制收尾并写明已到进度，不阻塞下一轮。写入按创建人/主人门控，创建期先静态干跑校验。TUI cron 面板与 `rumi channel cron` 只是命令入口。

### 4.4 本机工具调用

模型侧工具经三道权限门（`security/perm.rs`：广告过滤 → `tools::invoke` 先 allow 再查表 → shell 黑名单）。本地文件工具（read/write/edit/search/shell）在任务 lane 默认放行，会话 lane 默认不广告 `read`/`search`，需显式写进 `permissions.session.allow`。技能工具 `rumi_skill` 只读本机技能目录，清单进开场、正文按需现读、不经 Hub。账本类工具 `rumi_task`/`rumi_note`/`rumi_cron` 经静默 RPC 回 Hub，超时回口径「状态未知，先核对不重发/不重派」；读侧 `task_read.rs` 本地直读投影。MCP 外部工具经 `rig_rmcp.rs` 装载（stdio/HTTP、白名单、命名消毒），会话 MCP 需显式授权。执行器动作 `rumi_executor` 须逐条显式授权 `executor_action/<id>/<name>` 且两阶段主人确认。

## 5. 横切约束

- **只写一本账**：任务卡快照 `log/task` 是当前状态权威；队列只恢复待派单，`log/jobs` 是执行历史。`TaskStatus` 只有 todo/doing/done，区分执行结束与任务结案。重复终帧幂等；改派换 `dispatch_id` 使旧回执整体失效。
- **话术不是协议**：不用固定词句、前缀或关键词推断自然语言意图；执行、权限和状态以显式命令、结构化数据及真实回执为准。声称建卡/派单/写入必须有本轮成功工具回执，否则替换为固定「任务回执」文案（回归测试 `hub::dispatch::relay_record_tests`）。
- **执行器外部注入**：内核不固化执行器 ID、业务逻辑或产品路由；执行器由设备持有并上报，外部执行器按适配器契约接入。写动作只对 Hub 本机执行器可用且需主人确认。
- **prompts 三层划界**：协议层（冻结：决策 JSON、交付/回执拼装、`RUMI_COMMIT`/`RUMI_SELFCHECK` 契约）／内核策略与口径层（`PROCESS_EVIDENCE`、`REPLY_STYLE` 引用、runtime/tools 描述）／数据层（duty、usage、链接规则、规则笔记、cron 内容、`prompts` 配置等，运行期可调）。详见分册 03。
- **权限与隐私**：身份判据三分（显示归属／控制权限／回执等待）；SessionUpdate/终帧 details 只到请求者或主人；日志脱敏，密钥值绝不外泄。
- **退役路径不复活**：旧会话命令、promote_task、self_heal、旧复核队列、retired adapter 一律拒绝或暂停，保留历史不重放。

## 6. 分册索引

分册按模块给稳定职责、关键类型/函数与不变量；不记录行号、文件行数、读取进度或历史审计摘要。

| 分册 | 覆盖范围 |
|---|---|
| [01-core-and-foundation.md](architecture/01-core-and-foundation.md) | `rumi-core` + 应用基础设施与执行器登记 |
| [02-agent-runtime.md](architecture/02-agent-runtime.md) | 模型网关、rig 循环、归档、记忆压缩、追问、MCP、规则笔记、技能与任务线程 |
| [03-agent-tools-and-prompts.md](architecture/03-agent-tools-and-prompts.md) | 内置工具与提示词三层 |
| [04-hub-dispatch.md](architecture/04-hub-dispatch.md) | Hub 消息派发、队列调度、席位与 Outbox |
| [05-hub-jobs-and-services.md](architecture/05-hub-jobs-and-services.md) | 执行收口、任务发布投影、入会/在场/历史/cron/清理/外部执行器 |
| [06-ledger.md](architecture/06-ledger.md) | 任务账本、状态机、生命周期、收尾、投影与侧车 |
| [07-cli-presentation-security.md](architecture/07-cli-presentation-security.md) | CLI、呈现层、权限与日志脱敏 |
| [08-client-transport.md](architecture/08-client-transport.md) | runner、headless 执行、设备回落、HTTP、静默 send、artifact 回执 |
| [09-tui.md](architecture/09-tui.md) | TUI 主循环、输入、转录、笔记/任务/cron 面板、命令与重连 |
| [10-integrations.md](architecture/10-integrations.md) | cron 定义、表达式、进度判定与 Tailscale 适配 |
