# Rumi 架构文档

本文是 rumi 仓库的架构主文档，与 `docs/architecture/` 下的正式分册配套：主文档讲整体形状、依赖方向、落盘布局、主链路与横切约束；分册对 `src/` 与 `crates/` 下**每一个 `.rs` 源文件**（实测 183 个：`src/` 178 + `crates/` 5，合计 114415 行）逐文件给出职责、关键类型/函数/常量（数值实测、标行号）、上下游依赖与读取深度标注。

- 实测基线：技能发现改动所在 worktree（`feat/skills-discovery`，父提交 `1936d6c9`）；文档深读起始基线 `53be5991`、上一轮实测基线 `94d8963d`。本轮只重测并更新受改动影响的条目（新增 `src/agent/skills.rs`、`src/agent/tools/skill.rs`，以及 tools/mod、prompts/system、prompts/tools、agent/mod、security/perm 的行数），其余条目沿用上一轮实测，行数可能与当前源码有漂移。P1 任务发布投影下沉轮：新增 `src/hub/task_publication.rs`，重测 jobs.rs/mod.rs 行数与总文件数/行数，其余条目沿用上一轮实测。P1 侧车抽离轮：新增 `src/ledger/task/spill.rs`，重测 ledger/task 的 mod/record/store/tests 行数与总文件数/行数（在含 task_publication 的 origin/main 上实测），其余条目沿用上一轮实测。reach 工具面轮：新增 `src/reach.rs`、`src/agent/tools/reach.rs`，重测 tools/mod、prompts/tools、security/perm、integrations/tailscale、cli/channel/mod、lib 的行数与总文件数/行数（device_rpc 未改）；`src/ledger/task/perf_bench.rs` 为他轮新增，条目待补。
- 文件数与行数取值命令：`find src crates -name '*.rs' | wc -l` → 183；`find src -name '*.rs' | wc -l` → 178；`find crates -name '*.rs' | wc -l` → 5；`find src crates -name '*.rs' -print0 | xargs -0 wc -l | tail -1` → 114415 total。
- 每个分册条目的「读取深度」分三档：**全文读取**（读到 EOF）／**部分读取**（写明实际读到的行段）／**未核实**。全部 183 个文件的条目位置与读取深度见文末覆盖率核对表。

## 1. 整体形状：一个 Hub，四种姿态

Rumi 是「单 Hub 多客户端」的房间式协作系统：所有状态权威集中在 Hub 进程，客户端（人用的 TUI、执行端 runner、外部执行器、手机/静默工具）都通过同一条 TCP 线协议（`rumi-core`）入会。同一个 `rumi` 二进制按启动参数呈现四种姿态：

| 姿态 | 启动方式 | 职责 | 关键入口 |
|---|---|---|---|
| **Hub** | `rumi --serve`（缺省端口 8787，cli/mod.rs:655；服务安装的 18787 hub 受自更新保护，cli/mod.rs:1269） | 房间/DM 路由、任务账本、队列调度、执行收口、cron 到点调度、权限门控；可选 HTTP 通道（`spawn_http`） | `src/hub/mod.rs::start_hub`；启动元数据写 `{data}/hub.json`（cli/mod.rs:1163） |
| **TUI 客户端** | `rumi`（交互界面；`--edit` 控制工作区编辑能力，缺省 true） | 人用的聊天/任务/笔记/琢磨/cron 面板；只渲染与发命令，**本地不做任务状态机**；本机无 hub 时可自动拉起（`auto_spawn_hub`） | `src/client/tui/mod.rs`；`src/cli/mod.rs::run` |
| **runner 执行端** | `rumi --runner` | 领 `ServerMsg::Job`、在本机跑 headless 执行（LLM 回合 + 工具）、上报进度、交回执；占执行位（seat） | `src/client/runner.rs`、`src/client/execution.rs` |
| **外部执行器** | 不启动 rumi 二进制；按 [rumi-executor-python](https://github.com/picoo-studio/rumi-executor-python) 适配器契约接入 | 内核不固化执行器 ID/业务路由；清单登记在 `executors/<id>/executor.json`，后端五类 `turn`/`headless`/`process`/`adapter`(Python)/`external`（另有 `session` 仅会话禁派单） | `src/executor.rs`、`src/hub/external_executor.rs`、`executors/_runner/executor.py` |

辅助姿态：`rumi send`（静默派发客户端，名字固定 `send`，只可 assign，`rumi-core client.rs::Join::silent`）；手机 chat-only 入会（`agent=false`、`editor=false`、`client_kind=phone`，LLM 与工作区编辑留在桌面进程）；`rumi channel cron`、`rumi device`、`rumi notify`、`rumi result` 等命令行入口（`src/cli/mod.rs::entry_command`）。旧命令 `fix/task/jobs/log/cron/prefs/agent` 已移除并给出改用指引（cli/mod.rs:60–71）。

Hub 内部执行位置决策（jobs.rs `launch`）：chat/回执复核 → Hub 本机 LLM 会话；`host == HUB_CHAT_HOST`（`"__hub_chat__"`，hub/types.rs:66）且非 chat → rumi 或有本地 turn manifest 走本机 headless（`client/execution.rs`），否则外部执行器（先 `local_process` 再 Python adapter，未登记拒派）；其他 host → 远端 runner 客户端。

## 2. crate 与模块依赖方向

工作区两个 crate：`rumi`（应用）与 `crates/rumi-core`（共享线协议）。**依赖方向单向**：`rumi → rumi-core`，`rumi-core` 不依赖应用侧任何代码。

```
crates/rumi-core:  protocol ← wire ← client
                   protocol ← tcp ↗        （帧格式：4 字节 LE 长度 + 单 JSON，t 标记）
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
  横切底座：lib.rs（数据目录 OnceLock、日志、stamp）、config.rs（配置/密钥读取）、
            limits.rs（执行位）、links.rs、health.rs、backups.rs、process_util.rs
```

要点：

- **协议唯一权威**在 `rumi-core/protocol.rs`：全部 `ClientMsg`/`ServerMsg`、任务/历史/cron 结构、常量与身份判据；`wire.rs` 编解码（`MAX_FRAME = 16 MiB`，protocol.rs:9），`tcp.rs` 保活（KEEPIDLE 10s / KEEPINTVL 5s），`client.rs` 异步 TCP 客户端（出向队列 `OUT_CAP = 32`）。
- **Hub 是状态权威**：`hub/dispatch.rs`（消息派发路由）→ `hub/scheduler.rs`（队列与调度）→ `hub/jobs.rs`（执行与收口）→ `ledger/`（落盘账本）。客户端与 Agent 工具都经 Hub 操作改状态，不另做状态机。
- **Agent 工具改账本走 Hub RPC**：`agent/tools/{task,note,cron}.rs` 经 `device_rpc.rs` 的静默客户端回 Hub（回执超时统一 10s），读侧 `task_read.rs` 本地直读；Hub 侧对应 `hub/dispatch/workspace.rs` 的 `task_tool_local`/`cron_tool_local`。
- **呈现层独立**：`presentation/`（回复口径 REPLY_STYLE、词条/链接解析、Markdown、表格）被 hub 与 TUI 共用；终端布局/绘制/点击动作留在 `client/tui/`。

## 3. 落盘数据布局

数据目录 `{data}` 解析优先级：`--data` 参数 > 环境变量 `RUMI_DATA` > `$HOME/.rumi` > 相对路径 `data`（`cli::data_dir`，cli/mod.rs:947；内部经 `lib.rs` 的 `set_data`/`data_dir`/`data_dir_or_default`）。主要路径（均相对 `{data}`，写入方与格式为源码实测）：

| 路径 | 内容/格式 | 写入/读取方 |
|---|---|---|
| `hist.json` | 房间/DM 可见聊天历史（JSON）；写经 `hist.json.tmp`，损坏先备份 `log/backups/history-corrupt/`；对模型上下文**只读不重写** | hub/history.rs:187–327；rig_memory.rs L228 |
| `log/chat` | 聊天归档 TSV：`ts\tscope\tfrom\t转义text`，追加写 | agent/archive.rs `keep`/`append_chat`（L245/L694） |
| `log/jobs` | **执行历史**（非活跃索引）TSV 7–11 列：`ts id from runner phase task result [parent] [kind scope] [submission_id]`；inflight 同 id 同行去重；重启时 Paused 卡的未完结 phase 行改写为 paused | agent/archive.rs L277/L381/L466；hub/jobs.rs `project_paused_task_jobs`（919） |
| `log/task/`（含 `log/task/job/`） | **任务卡快照**（当前状态权威）：`<id>.json`；归档动作追加 `<id>.filing.jsonl` | ledger/task/store.rs:12；ledger/filing.rs:143 |
| `log/plan/` | 计划 `<job>.json` | ledger/plan.rs；ledger/cache.rs:338 |
| `log/t/<ts:020>-<id>` | 轮次全文归档：头行 + `--- 节名` 分节 + `--- events`；prompt 只存 sha256/bytes/head/tail；超 256KiB 单条输出落 `log/out/<id>-<n>.txt`（留头尾各 2048B）；轮转 `log/t-archive/*.gz`（活跃 50MiB/归档 200MiB 默认线）；索引 `log/index` | agent/archive.rs（SPILL_BYTES L35、open_turn L175、enforce_turn_log_cap L587） |
| `log/cron/<id>.json` | cron 定义（tmp+rename 写入）；运行记录追加 `log/cron/runs/<id>.jsonl` | integrations/cron/mod.rs:342–416 |
| `log/room-results/` | 房间长回复分页结果（`PAGE_BYTES = 16 KiB`，result_page.rs:3） | hub/room_result.rs:11（`DIR`） |
| `notes/` | 笔记 Markdown：`R-` 规则／`P-` 项目／`A-` 领域／`Archive-` 归档；单篇硬上限 32KB、软告警 5KB；琢磨联结存 `notes/思考云-<subject>-<key前24>.md` | agent/tools/note.rs:62；mulling.rs |
| `skills/<技能>/` | **只读外部数据**：技能手册 `SKILL.md`（frontmatter 的 name/description ＋正文）与自带分册；rumi 不写这里。另一根是 `~/.agents/skills`（跨 agent 共享），同名以 `{data}/skills` 为准 | agent/skills.rs:74（发现）、:121（读取）；开场清单由 prompts/system.rs:143 注入 |
| `ruminations/` | 琢磨词云 `<sha256(云名)>.json`；循环意图 `ruminations/loop-intents/` | mulling.rs:17；hub/loop_intents.rs:122 |
| `runtime/` | 进程注册表 `<pid>.json`（Role/pid/sha/lstart，退出即删）；`runtime/notify/outbox/`（通知外发队列）；`runtime/hub-tunnel/`（SSH 隧道）；`runtime/cargo-target/<sha256(git-common-dir)>`（主仓与 worktree 共享编译目录）；`runtime/*.update-ready`（更新标记） | device_state.rs:161；notify.rs:239；hub_tunnel.rs；update.rs:191–202 |
| `executors/<id>/` | 执行器清单 `executor.json`（0o600）+ 职责 `duty.md`；`executors/_runner/executor.py` 通用 Python 执行端 | executor.rs、executor/configuration.rs |
| `memory/checkpoints/<key>.json` | 上下文压缩检查点（v2）；键 room／dm-a-b／task-<id>／bg-<job> | agent/rig_memory.rs L219–394 |
| `mcp.json`、`log/mcp/` | Hub 会话 MCP 配置（≤1MiB）；stdio MCP 子进程 stderr | agent/rig_rmcp.rs L43/L637 |
| `rumi.config.json`、`rumi.key` | 配置四节（runtime/permissions/tool_roots/notify…）与三密钥（llm/hub_token/github）；新文件优先、旧文件回落（llm.json、prefer-hub.json、notify.json 等） | config.rs:27–47；cli/config.rs 备份迁移 |
| `hub.json`、`prefer-hub.json` | Hub 启动元数据；客户端首选 Hub（回落链见 client/device/hub_config.rs，`DEFAULT_HUB_PORT = 8787`，L29） | cli/mod.rs:1163；client/device.rs |
| `log/backups/`、`log/service/error.log` | 配置迁移/历史损坏备份；服务错误日志 | backups.rs；lib.rs `log_err` |

仓库侧：任务 worktree `<主仓>/.worktrees/<task_id>`（分支 `task/<id>`），登记与锁在 git 公共目录 `rumi-worktrees/`、`rumi-worktree-lock/`（repo_policy.rs）。

## 4. 四条主链路

### 4.1 派单 → 执行 → 验收

1. **建卡/派单**：`rumi_task` 工具或 TUI/静默客户端发 `TaskCreate`/`Assign` → `hub/dispatch.rs` 路由 → `jobs.rs::start_independent`（1960）：校验 acceptance/dispatch/执行者 → `duplicate_submission`（60s 窗口去重，L1480）→ `merge_similar_task`（同主题唯一卡才并，上限 1 次）→ `assign_checked`（3468）建 `Job{Queued}` 入队 + `save_queue` 持久化 + 带 acceptance 时 `archive_card` 建卡。
2. **调度**：`scheduler.rs::schedule`（1391）按执行位（`BACKGROUND_SLOTS = 8` 兜底、`CRON_SLOTS = 1`）、依赖、资源与 lane 让位挑 job → `jobs.rs::launch`（3646）组装 `ServerMsg::Job`（duty、transcript、任务状态、input 摘录 8000 字）→ 三路执行：Hub 本机 LLM 会话（`launch_local_chat`）／本机 headless 或外部执行器（`launch_local_job` → `external_executor::run` 或 `execution::run_from_server_job`）／远端 runner（`send_to`）。
3. **在途**：执行端 `Prog`/`TurnStats` → `on_job_prog`（1369）→ `touch_job_progress` 写 `log/jobs` inflight 行；活性按 `RUNNER_HEARTBEAT_LEASE_MS = 180_000`（jobs.rs:16）判死，失联自动回排队上限 2 次（:18），超限留 Paused。
4. **收口**：Done/Error → `finish_inflight`（4207）→ `settle`（4365）→ `archive_card` 写 `log/jobs` 终态行 + 卡片投影。**执行结束 ≠ 任务结案**：Done 后卡多为 Paused 待验收。
5. **验收**：`TaskVerify` 逐项回写（pass/fail/unverified + evidence）；交付 job 收口且卡未结案时自动 `queue_receipt_recheck`（dispatch.rs）排**只读复核**（不重跑原执行）：复核 LLM（`RECEIPT_REVIEW` 轮只剩 read+search 工具）逐项取证，pass/fail 须引用本轮登记的成功回执，不限定回执路径、不按验收项措辞派生门禁。**复核结论仅供参考，不拦截结案**：全 pass 自动结案；未全通过挂结案确认待决（`rules.rs::raise_closure_confirmation`，问题正文格式化列出未通过项），提出人一次拍板（结案／继续处理），回答「结案」走 `confirm_owner_closure`，不要求逐项证据。无补验回环、熔断或编排升级；复核经 `scheduler.rs::apply_task_verification` 回写。
6. **重启恢复**：队列只恢复待派单；已落盘交付可继续验收不重派；启动仅一次 `project_paused_task_jobs`（jobs.rs，mod.rs 调用）把 Paused 卡的未完结在途行改写为 paused——仅有在途记录、没有可恢复队列项的卡暂停等人工核对；`project_closure_confirmations` 紧随其后，给已交付、验收未全通过且无待决的暂停卡（含存量补验回环卡）挂结案确认，直接交提出人拍板。

### 4.2 房间对话

入会（`join.rs`：口令/名字校验、历史与快照回放）→ `Say`/`Dm`/`Ask` → `dispatch.rs` 语义路由（自由文本走模型决策，`prompts/system.rs` 的 ROOM_MENTION 决策 JSON：read/write/reply/task；**不用固定词句推断意图**）→ chat lane 复用在途会话 job（`running_session_job`）或 `launch_local_chat` → `agent/llm.rs::run` → rig 循环（`rig_loop.rs`，交互线 12 轮/180s 硬预算）→ 事件经 `jobs.rs::forward_local_chat`（403）限流回房间（`ServerMsg::Msg/Prog`）→ 可见历史写 `hist.json`、归档写 `log/chat` 与 `log/t`；长回复走 `log/room-results` 分页（16KiB/页）。@mention 路由在 `dispatch/mention.rs`；上下文回放与滚动压缩在 `rig_memory.rs`（首尾原文、中间摘要，检查点落 `memory/checkpoints`）；执行途中追问经 `followup.rs`/`rig_inbox.rs` 注入。后台 lane 终态不进 `hist.json`（`report_hidden`）。

### 4.3 cron

定义留在集成层：`integrations/cron/`（表达式解析 expr.rs、编辑 edit.rs、进度 progress.rs），存 `log/cron/<id>.json`，运行记录 `log/cron/runs/<id>.jsonl`。到点由 `hub/cron.rs` 判定（`machine_ok` 执行机器、`busy`/`decide` 只占空当）交 Hub 调度**普通任务**：`CRON_SLOTS = 1`（limits.rs:16），本地队列等候上限 `CRON_QUEUE_GRACE_MS = 30_000`（protocol.rs:1734），超时落 `QUEUE_SKIPPED = "排队超时已跳过"` → paused 而非 error。写入按创建人/主人门控（`may_manage_cron`）；新建先过创建期静态干跑校验（`cron_create_check`：字段/步骤/机器/执行器登记与后端配置，不派发、不过不落盘）；TUI cron 面板（tui/cron.rs）与 `rumi channel cron`（cli/channel/cron.rs）只是命令入口。

### 4.4 本机工具调用

模型侧工具经三道权限门（`security/perm.rs`：广告过滤 → `tools::invoke` 先 allow 再查表 → shell 黑名单）：本地文件工具（read/write/edit/search/shell）就地执行；技能工具（`rumi_skill`）只读本机技能目录（`{data}/skills`、`~/.agents/skills`），清单进开场提示、正文与分册命中后现读，不经 Hub；账本类工具（`rumi_task`/`rumi_note`/`rumi_cron`）经 `device_rpc.rs` 静默客户端回 Hub（回执超时统一 10s，超时口径「状态未知，先核对不重发/不重派」），Hub 侧 `dispatch/workspace.rs` 的 `task_tool_local`/`cron_tool_local` 落到 ledger/integrations；读侧 `task_read.rs` 本地直读投影。MCP 外部工具经 `rig_rmcp.rs` 装载（stdio/HTTP、白名单、命名消毒）；执行器动作（`rumi_executor`）须逐条显式授权 `executor_action/<id>/<name>` 且两阶段主人确认。

## 5. 横切约束

- **只写一本账**：任务卡快照（`log/task`）是当前状态权威；队列只恢复待派单；`log/jobs` 是执行历史。`TaskStatus` 区分执行结束与任务结案，失败或未执行的卡仍待处理。重复终帧/重复验收幂等；改派换 `dispatch_id` 使旧回执整体失效。
- **话术不是协议**：不用固定词句、前缀或关键词推断自然语言意图；执行、权限和状态以显式命令、结构化数据与真实回执为准。声称建卡/派单/写入必须有本轮成功工具回执，否则替换为固定「任务回执」文案（回归测试 `relay_record_tests.rs` 的 12 组矩阵直接编码此原则）。
- **执行器外部注入**：内核不固化执行器 ID、业务逻辑或产品路由；外部执行器按 rumi-executor-python 适配器契约接入，`session_options` 原样透传内核不解释。
- **prompts 三层划界**：协议层（冻结：决策 JSON、NOT_EXECUTED、验收装配、RUMI_COMMIT 契约）／内核策略与口径层（PROCESS_EVIDENCE、REPLY_STYLE 引用、review/runtime/tools 描述）／数据层（duty、链接规则、规则笔记、cron 内容等运行期可调，prompts 只引用拼装）。详见分册 03。
- **权限与隐私**：身份判据三分（`same_agent` 显示归属／`same_requester_identity` 控制权限／`matches_runner_target` 回执等待）；SessionUpdate/终帧 details/Mull 结果只到请求者或主人；日志脱敏（security/log_redaction.rs）；密钥值绝不外泄。
- **退役路径不复活**：旧会话命令、promote_task、self_heal、旧复核队列、retired adapter 一律拒绝或暂停，保留历史不重放。

## 6. 分册索引

| 分册 | 覆盖范围 | 条目数 |
|---|---|---|
| [01-core-and-foundation.md](architecture/01-core-and-foundation.md) | rumi-core crate 全部 5 文件 + src 顶层基础设施与执行器登记（executor*） | 28 |
| [02-agent-runtime.md](architecture/02-agent-runtime.md) | agent 运行时：llm、model_gateway、rig_loop、rig_hook、archive、记忆/追问/MCP/规则笔记/技能发现等 | 15 |
| [03-agent-tools-and-prompts.md](architecture/03-agent-tools-and-prompts.md) | agent/tools 全部 10 文件 + prompts 全部 9 文件 | 19 |
| [04-hub-dispatch.md](architecture/04-hub-dispatch.md) | hub 派发与调度：dispatch*、scheduler、队列/执行位/让位 + 派发回归测试 | 13 |
| [05-hub-jobs-and-services.md](architecture/05-hub-jobs-and-services.md) | hub/jobs.rs 执行收口 + 任务发布投影（task_publication）+ 服务面（入会/在场/历史/cron/清理/外部执行器） | 15 |
| [06-ledger.md](architecture/06-ledger.md) | ledger 基础设施 + ledger/task 任务卡账本全部 | 21 |
| [07-cli-presentation-security.md](architecture/07-cli-presentation-security.md) | cli 全部 7 文件 + presentation 全部 6 文件 + security 全部 3 文件 | 16 |
| [08-client-transport.md](architecture/08-client-transport.md) | client 非 TUI 全部 13 文件（runner/execution/设备/HTTP/send 等） | 13 |
| [09-tui.md](architecture/09-tui.md) | client/tui 全部 36 文件 | 36 |
| [10-integrations.md](architecture/10-integrations.md) | integrations 全部 6 文件（cron 定义 + tailscale） | 6 |

合计 182 个条目（`src/ledger/task/perf_bench.rs` 为他轮新增，条目待补），见下表。

## 7. 覆盖率核对表（183 个文件，182 条已登记）

| 文件 | 行数（实测） | 条目位置 | 读取深度 |
|---|---|---|---|
| `crates/rumi-core/src/client.rs` | 287 | 01-core-and-foundation.md §`crates/rumi-core/src/client.rs` | 全文读取（1–287 行） |
| `crates/rumi-core/src/lib.rs` | 16 | 01-core-and-foundation.md §`crates/rumi-core/src/lib.rs` | 全文读取（1–16 行） |
| `crates/rumi-core/src/protocol.rs` | 2552 | 01-core-and-foundation.md §`crates/rumi-core/src/protocol.rs` | 全文读取（1–2552 行，分 5 页读完，含全部测试） |
| `crates/rumi-core/src/tcp.rs` | 21 | 01-core-and-foundation.md §`crates/rumi-core/src/tcp.rs` | 全文读取（1–21 行） |
| `crates/rumi-core/src/wire.rs` | 116 | 01-core-and-foundation.md §`crates/rumi-core/src/wire.rs` | 全文读取（1–116 行） |
| `src/agent/archive.rs` | 1221 | 02-agent-runtime.md §`src/agent/archive.rs` | 全文读取（1–1221 行，分 1–400、401–800、801–1221 三段读到 EOF） |
| `src/agent/followup.rs` | 94 | 02-agent-runtime.md §`src/agent/followup.rs` | 全文读取（1–94 行） |
| `src/agent/inbox.rs` | 73 | 02-agent-runtime.md §`src/agent/inbox.rs` | 全文读取（1–73 行） |
| `src/agent/llm.rs` | 4184 | 02-agent-runtime.md §`src/agent/llm.rs` | 全文读取（1–4184 行） |
| `src/agent/mod.rs` | 17 | 02-agent-runtime.md §`src/agent/mod.rs` | 全文读取（1–17 行） |
| `src/agent/model_gateway.rs` | 1146 | 02-agent-runtime.md §`src/agent/model_gateway.rs` | 全文读取（1–1146 行） |
| `src/agent/rig_hook.rs` | 1121 | 02-agent-runtime.md §`src/agent/rig_hook.rs` | 全文读取（1–1121 行，分三段：1–529、530–1000、1000–1121）。 |
| `src/agent/rig_inbox.rs` | 219 | 02-agent-runtime.md §`src/agent/rig_inbox.rs` | 全文读取（1–219 行） |
| `src/agent/rig_loop.rs` | 1347 | 02-agent-runtime.md §`src/agent/rig_loop.rs` | 全文读取（1–1347 行，分三段：1–539、539–1000、1001–1347）。 |
| `src/agent/rig_memory.rs` | 1202 | 02-agent-runtime.md §`src/agent/rig_memory.rs` | 全文读取（1–1202 行，分 1–420、421–840、841–1202 三段读到 EOF） |
| `src/agent/rig_rmcp.rs` | 1102 | 02-agent-runtime.md §`src/agent/rig_rmcp.rs` | 全文读取（1–1102 行，分 1–420、421–800、801–1102 三段读到 EOF） |
| `src/agent/rule_notes.rs` | 688 | 02-agent-runtime.md §`src/agent/rule_notes.rs` | 全文读取（1–688 行，分 1–360、361–688 两段读到 EOF） |
| `src/agent/shell_timeout.rs` | 49 | 02-agent-runtime.md §`src/agent/shell_timeout.rs` | 全文读取（1–49 行） |
| `src/agent/skills.rs` | 341 | 02-agent-runtime.md §`src/agent/skills.rs` | 全文读取（1–341 行） |
| `src/agent/task_thread.rs` | 492 | 02-agent-runtime.md §`src/agent/task_thread.rs` | 全文读取（1–492 行） |
| `src/agent/tools/cron.rs` | 246 | 03-agent-tools-and-prompts.md §`src/agent/tools/cron.rs` | 全文读取（1–246 行） |
| `src/agent/tools/executor.rs` | 457 | 03-agent-tools-and-prompts.md §`src/agent/tools/executor.rs` | 全文读取（1–457 行） |
| `src/agent/tools/mod.rs` | 1282 | 03-agent-tools-and-prompts.md §`src/agent/tools/mod.rs` | 部分读取（注册表、广告面与描述预算段；其余沿用上一轮） |
| `src/agent/tools/note.rs` | 1708 | 03-agent-tools-and-prompts.md §`src/agent/tools/note.rs` | 全文读取（1–1708 行） |
| `src/agent/tools/reach.rs` | 233 | 03-agent-tools-and-prompts.md §`src/agent/tools/reach.rs` | 全文读取（1–233 行） |
| `src/agent/tools/search.rs` | 377 | 03-agent-tools-and-prompts.md §`src/agent/tools/search.rs` | 全文读取（1–377 行） |
| `src/agent/tools/skill.rs` | 97 | 03-agent-tools-and-prompts.md §`src/agent/tools/skill.rs` | 全文读取（1–97 行） |
| `src/agent/tools/task.rs` | 2679 | 03-agent-tools-and-prompts.md §`src/agent/tools/task.rs` | 全文读取（1–2679 行） |
| `src/agent/tools/task_read.rs` | 800 | 03-agent-tools-and-prompts.md §`src/agent/tools/task_read.rs` | 全文读取（1–800 行） |
| `src/agent/tools/task_read/tasks.rs` | 46 | 03-agent-tools-and-prompts.md §`src/agent/tools/task_read/tasks.rs` | 全文读取（1–46 行） |
| `src/backups.rs` | 91 | 01-core-and-foundation.md §`src/backups.rs` | 全文读取（1–91 行） |
| `src/cli/channel/cron.rs` | 262 | 07-cli-presentation-security.md §`src/cli/channel/cron.rs` | 全文读取（1–262 行）。 |
| `src/cli/channel/mod.rs` | 66 | 07-cli-presentation-security.md §`src/cli/channel/mod.rs` | 全文读取（1–66 行）。 |
| `src/cli/config.rs` | 420 | 07-cli-presentation-security.md §`src/cli/config.rs` | 全文读取（1–420 行）。 |
| `src/cli/device.rs` | 321 | 07-cli-presentation-security.md §`src/cli/device.rs` | 全文读取（1–321 行）。 |
| `src/cli/mod.rs` | 1470 | 07-cli-presentation-security.md §`src/cli/mod.rs` | 全文读取（1–1470 行，分页 1–630、631–1104、1040–1470，重叠段核对无缺口）。 |
| `src/cli/room_result.rs` | 74 | 07-cli-presentation-security.md §`src/cli/room_result.rs` | 全文读取（1–74 行）。 |
| `src/cli/service.rs` | 567 | 07-cli-presentation-security.md §`src/cli/service.rs` | 全文读取（1–567 行）。 |
| `src/client/artifact_receipt.rs` | 485 | 08-client-transport.md §`src/client/artifact_receipt.rs` | 全文读取（1–485 行，含 L303–485 的 4 个 unix 测试）。 |
| `src/client/device.rs` | 997 | 08-client-transport.md §`src/client/device.rs` | 全文读取（1–997 行，分两页，含 L746–997 测试）。 |
| `src/client/device/hub_config.rs` | 264 | 08-client-transport.md §`src/client/device/hub_config.rs` | 全文读取（1–264 行）。 |
| `src/client/execution.rs` | 1013 | 08-client-transport.md §`src/client/execution.rs` | 全文读取（1–1013 行，分两页，含 L419–581 测试）。 |
| `src/client/handshake.rs` | 75 | 08-client-transport.md §`src/client/handshake.rs` | 全文读取（1–75 行）。 |
| `src/client/http.rs` | 761 | 08-client-transport.md §`src/client/http.rs` | 全文读取（1–761 行，分两页）。 |
| `src/client/mention.rs` | 123 | 08-client-transport.md §`src/client/mention.rs` | 全文读取（1–123 行）。 |
| `src/client/mod.rs` | 54 | 08-client-transport.md §`src/client/mod.rs` | 全文读取（1–54 行）。 |
| `src/client/run_log.rs` | 76 | 08-client-transport.md §`src/client/run_log.rs` | 全文读取（1–76 行）。 |
| `src/client/runner.rs` | 633 | 08-client-transport.md §`src/client/runner.rs` | 全文读取（1–633 行，分两页）。 |
| `src/client/send.rs` | 410 | 08-client-transport.md §`src/client/send.rs` | 全文读取（1–410 行）。 |
| `src/client/term_uri.rs` | 309 | 08-client-transport.md §`src/client/term_uri.rs` | 全文读取（1–309 行）。 |
| `src/client/theme.rs` | 336 | 08-client-transport.md §`src/client/theme.rs` | 全文读取（1–336 行）。 |
| `src/client/tui/activity.rs` | 831 | 09-tui.md §`src/client/tui/activity.rs` | 全文读取（1–831 行）。 |
| `src/client/tui/agents.rs` | 97 | 09-tui.md §`src/client/tui/agents.rs` | 全文读取（1–97 行）。 |
| `src/client/tui/attachments.rs` | 195 | 09-tui.md §`src/client/tui/attachments.rs` | 全文读取（1–195 行）。 |
| `src/client/tui/clipboard.rs` | 47 | 09-tui.md §`src/client/tui/clipboard.rs` | 全文读取（1–47 行）。 |
| `src/client/tui/commands.rs` | 708 | 09-tui.md §`src/client/tui/commands.rs` | 全文读取（1–708 行，分 1–360、361–708 两段）。 |
| `src/client/tui/commands/executor.rs` | 110 | 09-tui.md §`src/client/tui/commands/executor.rs` | 全文读取（1–110 行）。 |
| `src/client/tui/completion.rs` | 778 | 09-tui.md §`src/client/tui/completion.rs` | 全文读取（1–778 行）。 |
| `src/client/tui/composer.rs` | 279 | 09-tui.md §`src/client/tui/composer.rs` | 全文读取（1–279 行）。 |
| `src/client/tui/cron.rs` | 768 | 09-tui.md §`src/client/tui/cron.rs` | 全文读取（1–768 行）。 |
| `src/client/tui/detail.rs` | 233 | 09-tui.md §`src/client/tui/detail.rs` | 全文读取（1–233 行）。 |
| `src/client/tui/dictionary.rs` | 570 | 09-tui.md §`src/client/tui/dictionary.rs` | 全文读取（1–570 行，分 1–300、301–570 两段）。 |
| `src/client/tui/frame.rs` | 422 | 09-tui.md §`src/client/tui/frame.rs` | 全文读取（1–422 行）。 |
| `src/client/tui/hub.rs` | 889 | 09-tui.md §`src/client/tui/hub.rs` | 全文读取（1–889 行）。 |
| `src/client/tui/input.rs` | 1486 | 09-tui.md §`src/client/tui/input.rs` | 全文读取（1–1486 行，分页读完：1–588、589–1090、1091–1486）。 |
| `src/client/tui/jobs_queue.rs` | 408 | 09-tui.md §`src/client/tui/jobs_queue.rs` | 全文读取（1–408 行）。 |
| `src/client/tui/jobs_run.rs` | 259 | 09-tui.md §`src/client/tui/jobs_run.rs` | 全文读取（1–259 行）。 |
| `src/client/tui/markdown.rs` | 1263 | 09-tui.md §`src/client/tui/markdown.rs` | 全文读取（1–1263 行，分页读完：1–450、451–900、901–1263）。 |
| `src/client/tui/mentions.rs` | 53 | 09-tui.md §`src/client/tui/mentions.rs` | 全文读取（1–53 行）。 |
| `src/client/tui/mod.rs` | 1021 | 09-tui.md §`src/client/tui/mod.rs` | 全文读取（1–1021 行，分页读完：1–524、525–963、964–1021）。 |
| `src/client/tui/mull.rs` | 810 | 09-tui.md §`src/client/tui/mull.rs` | 全文读取（1–810 行）。 |
| `src/client/tui/mull/starfield.rs` | 290 | 09-tui.md §`src/client/tui/mull/starfield.rs` | 全文读取（1–290 行）。 |
| `src/client/tui/net_apply.rs` | 723 | 09-tui.md §`src/client/tui/net_apply.rs` | 全文读取（1–723 行）。 |
| `src/client/tui/notes.rs` | 1728 | 09-tui.md §`src/client/tui/notes.rs` | 全文读取（1–1728 行，分页读完） |
| `src/client/tui/outbound.rs` | 359 | 09-tui.md §`src/client/tui/outbound.rs` | 全文读取（1–359 行）。 |
| `src/client/tui/paint.rs` | 552 | 09-tui.md §`src/client/tui/paint.rs` | 全文读取（1–552 行，分 1–280、281–552 两段）。 |
| `src/client/tui/progress.rs` | 443 | 09-tui.md §`src/client/tui/progress.rs` | 全文读取（1–443 行）。 |
| `src/client/tui/reconnect.rs` | 244 | 09-tui.md §`src/client/tui/reconnect.rs` | 全文读取（1–244 行）。 |
| `src/client/tui/state.rs` | 273 | 09-tui.md §`src/client/tui/state.rs` | 全文读取（1–273 行）。 |
| `src/client/tui/status.rs` | 256 | 09-tui.md §`src/client/tui/status.rs` | 全文读取（1–256 行）。 |
| `src/client/tui/suggest.rs` | 145 | 09-tui.md §`src/client/tui/suggest.rs` | 全文读取（1–145 行）。 |
| `src/client/tui/task_followup.rs` | 671 | 09-tui.md §`src/client/tui/task_followup.rs` | 全文读取（1–671 行，分 1–340、341–671 两段）。 |
| `src/client/tui/task_view.rs` | 1064 | 09-tui.md §`src/client/tui/task_view.rs` | 全文读取（1–1064 行，分页读完：1–450、451–900、901–1064）。 |
| `src/client/tui/tasks.rs` | 4920 | 09-tui.md §`src/client/tui/tasks.rs` | 全文读取（1–4920 行，分页读完）。注：view 工具单次输出在约 20KB 处截断，实际按约 500 行/页分页（1–599、590–1100、1101–1713、1700–2200、2195–2692、2688–3200、3150–3650、3645–4150、4145–4650、4630–4920，段间有重叠），已读到 EOF，无未读段。 |
| `src/client/tui/term_links.rs` | 2135 | 09-tui.md §`src/client/tui/term_links.rs` | 全文读取（1–2135 行，分页读完） |
| `src/client/tui/terminal.rs` | 234 | 09-tui.md §`src/client/tui/terminal.rs` | 全文读取（1–234 行；含 main@94d8963d 的 draw 借用修复，修复后全文重读核对）。 |
| `src/client/tui/transcript.rs` | 2933 | 09-tui.md §`src/client/tui/transcript.rs` | 全文读取（1–2933 行，分页读完） |
| `src/config.rs` | 434 | 01-core-and-foundation.md §`src/config.rs` | 全文读取（1–434 行，含测试） |
| `src/device_rpc.rs` | 119 | 01-core-and-foundation.md §`src/device_rpc.rs` | 全文读取（1–119 行） |
| `src/device_state.rs` | 546 | 01-core-and-foundation.md §`src/device_state.rs` | 全文读取（1–546 行） |
| `src/executor.rs` | 1091 | 01-core-and-foundation.md §`src/executor.rs` | 全文读取（1–1091 行） |
| `src/executor/configuration.rs` | 198 | 01-core-and-foundation.md §`src/executor/configuration.rs` | 全文读取（1–198 行） |
| `src/executor/duty.rs` | 149 | 01-core-and-foundation.md §`src/executor/duty.rs` | 全文读取（1–149 行） |
| `src/executor/process.rs` | 276 | 01-core-and-foundation.md §`src/executor/process.rs` | 全文读取（1–276 行） |
| `src/health.rs` | 76 | 01-core-and-foundation.md §`src/health.rs` | 全文读取（1–76 行） |
| `src/hub/clear.rs` | 218 | 05-hub-jobs-and-services.md §`src/hub/clear.rs` | 全文读取（1–218 行）。 |
| `src/hub/cron.rs` | 881 | 05-hub-jobs-and-services.md §`src/hub/cron.rs` | 全文读取（1–881 行，分两页 1–523、524–881）。 |
| `src/hub/devices.rs` | 375 | 05-hub-jobs-and-services.md §`src/hub/devices.rs` | 全文读取（1–375 行）。 |
| `src/hub/dispatch.rs` | 2448 | 04-hub-dispatch.md §`src/hub/dispatch.rs` | 全文读取（1–2448 行，分 1–485 / 486–960 / 961–1435 / 1436–1910 / 1911–2448 五段）。 |
| `src/hub/dispatch/mention.rs` | 811 | 04-hub-dispatch.md §`src/hub/dispatch/mention.rs` | 全文读取（1–811 行，分 1–420 / 421–811 两段）。 |
| `src/hub/dispatch/relay_record_tests.rs` | 6125 | 04-hub-dispatch.md §`src/hub/dispatch/relay_record_tests.rs` | 全文读取（1–6125 行） |
| `src/hub/dispatch/workspace.rs` | 397 | 04-hub-dispatch.md §`src/hub/dispatch/workspace.rs` | 全文读取（1–397 行）。 |
| `src/hub/editors.rs` | 62 | 05-hub-jobs-and-services.md §`src/hub/editors.rs` | 全文读取（1–62 行）。 |
| `src/hub/execution_report.rs` | 41 | 05-hub-jobs-and-services.md §`src/hub/execution_report.rs` | 全文读取（1–41 行）。 |
| `src/hub/external_executor.rs` | 150 | 05-hub-jobs-and-services.md §`src/hub/external_executor.rs` | 全文读取（1–150 行）。 |
| `src/hub/history.rs` | 642 | 05-hub-jobs-and-services.md §`src/hub/history.rs` | 全文读取（1–642 行，分两页 1–595、596–642；含 L397–642 测试模块）。 |
| `src/hub/jobs.rs` | 5443 | 05-hub-jobs-and-services.md §`src/hub/jobs.rs` | 全文读取（评审基线 1–5611 行，view 分页至 EOF，含文件尾部测试模块与 `gateway_diag_archive_detail`）；P1 发布投影下沉轮复核发布入口与调用点（现 5443 行） |
| `src/hub/join.rs` | 735 | 05-hub-jobs-and-services.md §`src/hub/join.rs` | 全文读取（1–735 行，分两页 1–500、501–735）。 |
| `src/hub/lane_yield.rs` | 202 | 04-hub-dispatch.md §`src/hub/lane_yield.rs` | 全文读取（1–202 行）。 |
| `src/hub/link_mcp.rs` | 245 | 05-hub-jobs-and-services.md §`src/hub/link_mcp.rs` | 全文读取（1–245 行，含 L206–245 测试）。 |
| `src/hub/loop_intents.rs` | 144 | 05-hub-jobs-and-services.md §`src/hub/loop_intents.rs` | 全文读取（1–144 行，含 L117–144 测试）。 |
| `src/hub/mod.rs` | 546 | 04-hub-dispatch.md §`src/hub/mod.rs` | 全文读取（评审基线 1–545 行）；P1 轮复核 `mod task_publication;` 声明（现 546 行）。 |
| `src/hub/outbox.rs` | 336 | 04-hub-dispatch.md §`src/hub/outbox.rs` | 全文读取（1–336 行）。 |
| `src/hub/presence.rs` | 327 | 05-hub-jobs-and-services.md §`src/hub/presence.rs` | 全文读取（1–327 行）。 |
| `src/hub/prune.rs` | 1352 | 05-hub-jobs-and-services.md §`src/hub/prune.rs` | 全文读取（1–1352 行；含 L844–1352 测试）。 |
| `src/hub/room_result.rs` | 134 | 05-hub-jobs-and-services.md §`src/hub/room_result.rs` | 全文读取（1–134 行，含 L104–134 测试）。 |
| `src/hub/runner_seats.rs` | 160 | 04-hub-dispatch.md §`src/hub/runner_seats.rs` | 全文读取（1–160 行）。 |
| `src/hub/scheduler.rs` | 1772 | 04-hub-dispatch.md §`src/hub/scheduler.rs` | 全文读取（1–1772 行，分 1–475 / 476–950 / 951–1425 / 1426–1772 四段）。 |
| `src/hub/session_route.rs` | 86 | 04-hub-dispatch.md §`src/hub/session_route.rs` | 全文读取（1–86 行）。 |
| `src/hub/task_pool.rs` | 250 | 04-hub-dispatch.md §`src/hub/task_pool.rs` | 全文读取（1–250 行）。 |
| `src/hub/task_publication.rs` | 427 | 05-hub-jobs-and-services.md §`src/hub/task_publication.rs` | 全文读取（1–427 行，含 L233–427 测试）。 |
| `src/hub/types.rs` | 292 | 04-hub-dispatch.md §`src/hub/types.rs` | 全文读取（1–292 行）。 |
| `src/hub/util.rs` | 221 | 04-hub-dispatch.md §`src/hub/util.rs` | 全文读取（1–221 行）。 |
| `src/hub_tunnel.rs` | 300 | 01-core-and-foundation.md §`src/hub_tunnel.rs` | 全文读取（1–300 行） |
| `src/integrations/cron/edit.rs` | 573 | 10-integrations.md §`src/integrations/cron/edit.rs` | 全文读取（1–573 行）。 |
| `src/integrations/cron/expr.rs` | 328 | 10-integrations.md §`src/integrations/cron/expr.rs` | 全文读取（1–328 行）。 |
| `src/integrations/cron/mod.rs` | 437 | 10-integrations.md §`src/integrations/cron/mod.rs` | 全文读取（1–437 行）。 |
| `src/integrations/cron/progress.rs` | 306 | 10-integrations.md §`src/integrations/cron/progress.rs` | 全文读取（1–306 行）。 |
| `src/integrations/mod.rs` | 2 | 10-integrations.md §`src/integrations/mod.rs` | 全文读取（1–2 行）。 |
| `src/integrations/tailscale.rs` | 650 | 10-integrations.md §`src/integrations/tailscale.rs` | 部分读取（SSH 执行段；其余沿用上一轮） |
| `src/ledger/archive_clean.rs` | 443 | 06-ledger.md §`src/ledger/archive_clean.rs` | 全文读取（1–443 行，含 L410–443 测试）。 |
| `src/ledger/cache.rs` | 848 | 06-ledger.md §`src/ledger/cache.rs` | 全文读取（分两段：1–615、616–849；wc -l 为 848，文件末尾无换行差异，以 848 行为准；含 L595 起测试模块）。 |
| `src/ledger/context.rs` | 282 | 06-ledger.md §`src/ledger/context.rs` | 全文读取（1–282 行，含 L220 起测试）。 |
| `src/ledger/control.rs` | 416 | 06-ledger.md §`src/ledger/control.rs` | 全文读取（1–416 行）。 |
| `src/ledger/filing.rs` | 147 | 06-ledger.md §`src/ledger/filing.rs` | 全文读取（1–147 行）。 |
| `src/ledger/mod.rs` | 28 | 06-ledger.md §`src/ledger/mod.rs` | 全文读取（1–28 行）。 |
| `src/ledger/plan.rs` | 43 | 06-ledger.md §`src/ledger/plan.rs` | 全文读取（1–43 行）。 |
| `src/ledger/run.rs` | 1049 | 06-ledger.md §`src/ledger/run.rs` | 全文读取（分两段：1–560、561–1049；含 L767–976 测试模块与 L978 起的本地时间 FFI）。 |
| `src/ledger/step_summary.rs` | 334 | 06-ledger.md §`src/ledger/step_summary.rs` | 全文读取（1–334 行）。 |
| `src/ledger/task/dependency.rs` | 66 | 06-ledger.md §`src/ledger/task/dependency.rs` | 全文读取（1–66 行）。 |
| `src/ledger/task/events.rs` | 885 | 06-ledger.md §`src/ledger/task/events.rs` | 全文读取（1–885 行，view 分页 1–605、606–885 至 EOF）。 |
| `src/ledger/task/ledger_receipt.rs` | 135 | 06-ledger.md §`src/ledger/task/ledger_receipt.rs` | 全文读取（1–135 行）。 |
| `src/ledger/task/lifecycle.rs` | 794 | 06-ledger.md §`src/ledger/task/lifecycle.rs` | 全文读取（1–794 行，view 分页 1–530、531–794 至 EOF）。 |
| `src/ledger/task/mod.rs` | 42 | 06-ledger.md §`src/ledger/task/mod.rs` | 全文读取（1–42 行）。 |
| `src/ledger/task/projection.rs` | 978 | 06-ledger.md §`src/ledger/task/projection.rs` | 全文读取（1–978 行，view 分页 1–500、501–978 至 EOF；含 L231–590 内嵌测试模块）。 |
| `src/ledger/task/record.rs` | 959 | 06-ledger.md §`src/ledger/task/record.rs` | 全文读取（重构前基线 1–982 行）；P1 移出 maybe_push_external_link 后行号经 grep 复核。 |
| `src/ledger/task/rules.rs` | 1468 | 06-ledger.md §`src/ledger/task/rules.rs` | 全文读取（1–1468 行，view 分页 1–550、551–1100、1101–1468 至 EOF）。 |
| `src/ledger/task/store.rs` | 467 | 06-ledger.md §`src/ledger/task/store.rs` | 全文读取（重构前 1–680 行；重构后 1–467 行逐行复核）。 |
| `src/ledger/task/spill.rs` | 259 | 06-ledger.md §`src/ledger/task/spill.rs` | 全文读取（1–259 行；P1 新建，自 store.rs/record.rs 搬移）。 |
| `src/ledger/task/tests.rs` | 1898 | 06-ledger.md §`src/ledger/task/tests.rs` | 全文读取（重构前基线 1–1760 行）；P1 新增 3 测试与移位行号经 grep 复核。 |
| `src/ledger/task_fold.rs` | 409 | 06-ledger.md §`src/ledger/task_fold.rs` | 全文读取（1–409 行）。 |
| `src/lib.rs` | 319 | 01-core-and-foundation.md §`src/lib.rs` | 部分读取（模块声明段；其余沿用上一轮） |
| `src/limits.rs` | 149 | 01-core-and-foundation.md §`src/limits.rs` | 全文读取（1–149 行，含测试） |
| `src/links.rs` | 59 | 01-core-and-foundation.md §`src/links.rs` | 全文读取（1–59 行） |
| `src/main.rs` | 3 | 01-core-and-foundation.md §`src/main.rs` | 全文读取（1–3 行） |
| `src/mulling.rs` | 786 | 01-core-and-foundation.md §`src/mulling.rs` | 全文读取（1–786 行） |
| `src/note_name.rs` | 20 | 01-core-and-foundation.md §`src/note_name.rs` | 全文读取（1–20 行） |
| `src/notify.rs` | 938 | 01-core-and-foundation.md §`src/notify.rs` | 全文读取（1–938 行） |
| `src/presentation/glossary.rs` | 410 | 07-cli-presentation-security.md §`src/presentation/glossary.rs` | 全文读取（1–410 行）。 |
| `src/presentation/links.rs` | 573 | 07-cli-presentation-security.md §`src/presentation/links.rs` | 全文读取（1–573 行）。 |
| `src/presentation/markdown.rs` | 88 | 07-cli-presentation-security.md §`src/presentation/markdown.rs` | 全文读取（1–88 行）。 |
| `src/presentation/mod.rs` | 10 | 07-cli-presentation-security.md §`src/presentation/mod.rs` | 全文读取（1–10 行）。 |
| `src/presentation/reply.rs` | 85 | 07-cli-presentation-security.md §`src/presentation/reply.rs` | 全文读取（1–85 行）。 |
| `src/presentation/table.rs` | 184 | 07-cli-presentation-security.md §`src/presentation/table.rs` | 全文读取（1–184 行）。 |
| `src/process_util.rs` | 45 | 01-core-and-foundation.md §`src/process_util.rs` | 全文读取（1–45 行） |
| `src/prompts/cron.rs` | 133 | 03-agent-tools-and-prompts.md §`src/prompts/cron.rs` | 全文读取（1–133 行） |
| `src/prompts/duty.rs` | 39 | 03-agent-tools-and-prompts.md §`src/prompts/duty.rs` | 全文读取（1–39 行） |
| `src/prompts/mod.rs` | 22 | 03-agent-tools-and-prompts.md §`src/prompts/mod.rs` | 全文读取（1–22 行） |
| `src/prompts/review.rs` | 26 | 03-agent-tools-and-prompts.md §`src/prompts/review.rs` | 全文读取（1–26 行） |
| `src/prompts/runtime.rs` | 66 | 03-agent-tools-and-prompts.md §`src/prompts/runtime.rs` | 全文读取（1–66 行） |
| `src/prompts/system.rs` | 184 | 03-agent-tools-and-prompts.md §`src/prompts/system.rs` | 全文读取（1–184 行） |
| `src/prompts/task.rs` | 230 | 03-agent-tools-and-prompts.md §`src/prompts/task.rs` | 全文读取（1–230 行） |
| `src/prompts/task_history.rs` | 49 | 03-agent-tools-and-prompts.md §`src/prompts/task_history.rs` | 全文读取（1–49 行） |
| `src/prompts/tools.rs` | 73 | 03-agent-tools-and-prompts.md §`src/prompts/tools.rs` | 全文读取（1–73 行） |
| `src/reach.rs` | 30 | 01-core-and-foundation.md §`src/reach.rs` | 全文读取（1–30 行） |
| `src/repo_policy.rs` | 1074 | 01-core-and-foundation.md §`src/repo_policy.rs` | 全文读取（1–1074 行） |
| `src/result_page.rs` | 19 | 01-core-and-foundation.md §`src/result_page.rs` | 全文读取（1–19 行） |
| `src/security/log_redaction.rs` | 253 | 07-cli-presentation-security.md §`src/security/log_redaction.rs` | 全文读取（1–253 行）。 |
| `src/security/mod.rs` | 2 | 07-cli-presentation-security.md §`src/security/mod.rs` | 全文读取（1–2 行）。 |
| `src/security/perm.rs` | 1811 | 07-cli-presentation-security.md §`src/security/perm.rs` | 部分读取（L184–202 默认名单；其余沿用上一轮） |
| `src/task_ops.rs` | 371 | 01-core-and-foundation.md §`src/task_ops.rs` | 全文读取（1–371 行） |
| `src/update.rs` | 916 | 01-core-and-foundation.md §`src/update.rs` | 全文读取（1–916 行） |

