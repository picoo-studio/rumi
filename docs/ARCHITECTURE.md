# Rumi 架构文档

本文是 rumi 仓库的架构主文档：只讲稳定的整体形状、依赖方向、落盘布局、主链路与横切约束。逐模块职责、关键类型/函数与不变量见 [architecture/](architecture/) 分册；配置与用法见 [GETTING-STARTED.md](GETTING-STARTED.md)；数据目录维护见 [MAINTENANCE.md](MAINTENANCE.md)。

文档只写稳定事实：不记录行号、文件行数、测试数量或本机测量值。找实现位置用文中的符号名搜索源码；文件清单、本地链接与关键符号的一致性由 `scripts/docs-check.py` 在 CI 中检查。

## 1. 整体形状：一个 Hub 控制平面，多种执行姿态

Rumi 是「单 Hub 多客户端」的房间式协作系统，同时也是围绕任务账本搭起来的单人编排控制平面：所有状态权威集中在 Hub 进程，客户端（TUI、runner、静默工具连接）都通过同一条 TCP 线协议（`rumi-core`）入会。控制平面只做路由、记账、调度、收尾与判停；真正的执行由执行器完成。

同一个 `rumi` 二进制按启动参数承担三种本机姿态：

| 姿态 | 启动方式 | 职责 | 关键入口 |
|---|---|---|---|
| **Hub** | `rumi serve`（缺省端口 8787） | 房间路由、任务账本、队列调度、执行收口、cron 到点调度、权限门控 | `src/hub/mod.rs::start_hub`；启动元数据写 `{data}/hub.json` |
| **TUI 客户端** | `rumi`（交互界面；`--edit` 控制工作区编辑能力，缺省 true） | 人用的聊天/任务/笔记/cron 面板；只渲染与发命令，**本地不做任务状态机**；本机无 Hub 时可自动拉起 | `src/client/tui/mod.rs`；`src/cli/mod.rs::run` |
| **runner 执行端** | `rumi runner` | 领 `ServerMsg::Job`、在本机跑无界面 Rig 回合（LLM + 工具）、上报进度、交回执；占执行位（seat） | `src/client/runner.rs`、`src/client/execution.rs` |

执行器身份由 `~/.rumi/executors/<id>/executor.json` 与职责正文声明（`src/executor.rs`）：`local: true` 的清单由 Hub 在本机运行 Rig 回合；其余由在线设备上的 runner／TUI 承接。跨机命令用 `shell ssh`。外部 process/Python 适配器与 `rumi_executor` 工具已移除。

任务卡可带可选内部执行方式 `agent_driver`（`AgentDriverSpec { name, cwd }`，当前支持 `dsh` 与 `copilot`）：执行端 `client/execution.rs` 遇到 `agent_driver` 时不在本机跑 Rig 回合，而由 `client/external_agent.rs` 启动对应外部编码 Agent 的 headless CLI，把 JSONL 过程映射成同一套 `Prog`/`TaskEvent`。它不新增执行器对象、任务状态或第二本账。会话首轮遇到编码任务默认把新卡交给 `dsh`（用户点名 Copilot 用 `copilot`）；新建卡也可由 `{data}/runtime/config/agent-routing.json` 的 `code` 配置自动分流（显式 `agent_driver` 优先，配置缺省、非法或未知驱动关闭）；聊天、状态快答、自动复查不自动转外部 Agent。

辅助姿态：`rumi send`（静默派发客户端，名字固定 `send`，只可派单）；手机 chat-only 入会（不跑模型、不编辑工作区）；`rumi device`、`rumi result`、`rumi config` 等命令行入口。`rumi service`、`rumi channel`、`rumi worktree`、`rumi executor` 等子命令与旧命令 `fix/task/jobs/log/cron/prefs/agent` 已移除。

执行位置由 Hub 决定：chat 走 Hub 本机 Rig 会话；任务由 `local: true` 的清单在 Hub 本机运行，或交给对应设备的在线 runner。执行器寻址形如 `owner/device/executor`，裸名仅在唯一宿主时可用。有 `agent_driver` 的任务仍按同一队列、执行位与执行位置规则派发，只把执行端内部的 Rig 回合换成外部编码 Agent CLI。

## 2. crate 与模块依赖方向

工作区三个 crate：`rumi`（应用）、`crates/rumi-core`（共享线协议与 TCP 客户端）、`crates/rumi-runtime`（Rig-native 模型执行层，唯一直接对接 Rig 的一层）。**依赖方向单向**：`rumi → rumi-core`、`rumi → rumi-runtime`；两个子 crate 互不依赖，也不依赖应用侧任何代码。

```
crates/rumi-core:  protocol ← wire ← client
                   protocol ← tcp ↗        （帧格式：4 字节 LE 长度 + 单 JSON）
crates/rumi-runtime: model               （一次性模型补全与 Rig 传输；Rumi 自身只管配置形状与代理提示）
        ▲
        │ rumi_core::{protocol, wire, tcp, client} / rumi_runtime::model
src/（rumi 应用）
  cli ──────────► hub（start_hub） / client（tui、send、device）
  hub ──────────► ledger（任务账本） / agent（llm、archive） / executor
                  / integrations（cron 定义） / presentation / security
                  / alarm（停住报警）/ agent_routing（外部 Agent 分流）/ origin_delivery（终态补送）
  client/tui ───► rumi-core + presentation（渲染口径）；不直接碰 ledger
  client/runner ► client/execution ► agent（无界面 Rig 回合）
                                    └► client/external_agent（DSH/Copilot headless）
  agent ────────► agent/tools ► security/perm（权限）+ hub RPC（经 device_rpc 静默客户端）
                  / prompts（提示词装配）/ rig_rmcp（MCP 装载）
  ledger ───────► rumi-core protocol（Task/Phase 等线上类型）；不反向依赖 hub
  横切底座：lib.rs、config.rs、limits.rs（执行位）、links.rs、note_name.rs、process_util.rs、repo_policy.rs、result_page.rs、device_state.rs
```

要点：

- **协议唯一权威**在 `crates/rumi-core/src/protocol.rs`：全部 `ClientMsg`/`ServerMsg`、任务/历史/cron 结构、常量与身份判据。`wire.rs` 编解码，`MAX_FRAME = 16 MiB`；`tcp.rs` 保活（KEEPIDLE 10s / KEEPINTVL 5s）；`client.rs` 是异步 TCP 客户端，有界出向队列 `OUT_CAP`。
- **Hub 是状态权威**：`hub/dispatch.rs` 路由消息，`hub/scheduler.rs` 管队列与调度，`hub/jobs.rs` 管执行与收口，`ledger/` 落盘账本。客户端与 Agent 工具都经 Hub 操作改状态，不另做状态机。
- **Agent 工具改账本走 Hub RPC**：`agent/tools/{task,note,cron}.rs` 经 `device_rpc.rs` 的静默客户端回 Hub，回执超时统一 10s；读侧 `task_read.rs` 本地直读投影，Hub 侧对应 `hub/dispatch/workspace.rs` 的 `task_tool_local`/`cron_tool_local`。
- **呈现层独立**：`presentation/`（回复口径 `REPLY_STYLE`、词条/链接解析、Markdown、表格）被 Hub 与 TUI 共用；终端布局、绘制和点击动作留在 `src/client/tui/`。
- **会话路由与交付判定在执行链外层**：`agent/session_route.rs` 在组装模型/MCP/工具前做结构化首轮路由；`ledger/task/verdict.rs` 判交付结果，缺证据不自动结案。
- **停住报警只报不改生命周期**：`hub/alarm.rs` 每轮调度后扫描账本与本进程内存的活 job，写卡上去重标记、任务日志与月分片报警记录；不新增状态机。
- **外部编码 Agent 只在执行端外挂**：`client/external_agent.rs` 负责 DSH/Copilot CLI 与 JSONL 翻译；`hub/agent_routing.rs` 只决定新建代码卡的可选 `agent_driver`；调度、账本、TUI 核心不写厂商分支。
- **来源终态持久回传**：`hub/origin_delivery.rs` 把来源会话终态写入 `log/origin-delivery.json`，在线随扇出、断线重连幂等补送。

## 3. 落盘数据布局

数据目录 `{data}` 解析优先级：`--data` 参数 > 环境变量 `RUMI_DATA` > `$HOME/.rumi` > 相对路径 `data`。主要路径（均相对 `{data}`；格式与维护归属的细节见分册与 [MAINTENANCE.md](MAINTENANCE.md)）：

| 路径 | 内容/格式 | 写入/读取方 |
|---|---|---|
| `hist.json` | 房间可见聊天历史；写经临时文件替换；对模型上下文只读不重写 | hub/history.rs、agent/rig_memory.rs |
| `log/chat` | 聊天归档 TSV：`ts\tscope\tfrom\t转义text`，追加写 | agent/archive.rs |
| `log/jobs` | **执行历史**（不是活跃索引）TSV：派发快照与进度/终态行 | agent/archive.rs、hub/jobs.rs |
| `log/origin-delivery.json` | 来源会话终态回传的持久待送达表：待送达终态（含幂等键）与最近已送达幂等键；送进来源连接才销账 | hub/origin_delivery.rs、hub/jobs.rs、hub/join.rs |
| `log/task/`（含 `event/`、`job/`） | **任务卡快照与过程记录**（当前状态权威）：`<id>.json`；工具事件、事件侧车、job→task 归属索引；归档动作追加 `.filing.jsonl` | ledger/task/ |
| `log/agent-driver/<task-id>.json` | 外部 Agent 会话侧车：`driver`/`session_id`/`cwd`/`updated_ms`；原子写，续跑沿用同一外部会话 | client/external_agent.rs |
| `log/alarm/<yyyy-mm>.jsonl` | 停住报警记录，按 UTC 月分片追加；对应卡上 `alarms` 去重标记与任务日志 `alarm` | hub/alarm.rs |
| `log/plan/` | 旧执行端计划上报快照 `<job>.json`；只单向兼容映射为任务步骤，不回写 | ledger/plan.rs、ledger/cache.rs |
| `log/t/`、`log/index`、`log/out/` | 轮次全文归档与索引、长输出落盘；日志不自动回收，由 `scripts/log-retention.sh` 按需保养 | agent/archive.rs |
| `log/decision/decisions.json` | **项目决策与口径账**：稳定 ID、版本、作用域、状态与替代关系的结构化记录；与任务状态、自由笔记分开 | ledger/decision.rs |
| `log/cron/<id>.json`、`log/cron/runs/<id>.jsonl` | cron 定义与运行记录 | integrations/cron/、hub/cron.rs |
| `log/room-results/` | 房间长回复/查询回执分页结果 | hub/room_result.rs |
| `notes/` | 笔记 Markdown，`rumi_note` 按需读写；不再自动注入 agent 常驻提示，旧 `rules.inject` 仅兼容保留。单篇硬上限 32KB | agent/tools/note.rs、agent/rule_notes.rs |
| `memory/checkpoints/<key>.json` | 上下文压缩检查点；键 room／dm-a-b／task-<id>／bg-<job> | agent/rig_memory.rs |
| `mcp.json`、`log/mcp/` | 会话 MCP 配置与 stdio MCP stderr 日志 | agent/rig_rmcp.rs |
| `executors/<id>/` | 执行器清单 `executor.json`、职责正文 `duty.md`、usage；**设备持有，不跨设备同步** | executor.rs 及各客户端 |
| `runtime/` | 进程注册表 `<pid>.json`、更新准备标记、共享编译目录 `cargo-target/` | device_state.rs、repo_policy.rs、update.rs |
| `runtime/config/agent-routing.json` | 可选外部 Agent 分流配置：`{"code":"dsh"}` 或 `{"code":"copilot"}`（兼容 `{data}/agent-routing.json`）；仅新建代码任务生效，缺失、非法或未知驱动关闭 | hub/agent_routing.rs |
| `rumi.config.json`、`rumi.key`、`hub.json`、`prefer-hub.json` | 配置/密钥/启动元数据/客户端首选 Hub；配置还有 `tool_roots`、`rules`、`prompts` 等节 | config.rs、cli/config.rs、client/device/hub_config.rs |

仓库侧：Git worktree 的创建、登记、合并与回收自动化已移除，内核不再管理任务 worktree；代码任务在调用方自己的 checkout／worktree 内执行，`dispatch.output.reference` 的 `worktree:` 坐标按执行工作目录解析。

## 4. 四条主链路

### 4.1 派单 → 执行 → 收尾

1. **建卡/派单**：`rumi_task` 工具或 TUI/静默客户端发 `TaskCreate`/`Assign` → `hub/dispatch.rs` 路由 → `jobs.rs::start_independent`：校验执行者与可选派单坐标 → `duplicate_submission` 短窗口去重 → `merge_similar_task`（同主题唯一卡才并，上限 1 次）→ `assign_checked` 建 `Job{Queued}` 入队并持久化队列。建卡只需目标＋可选 TODO；可带可选 `agent_driver`（`dsh`/`copilot`），`hub/agent_routing.rs` 只在新建代码任务且配置打开时补默认驱动，显式驱动优先。
2. **调度**：`scheduler.rs::schedule` 按执行节点的后台槽位（缺省 `BACKGROUND_SLOTS`，可由 `execution-nodes.json` 配置）、依赖、资源与 lane 让位挑 job → `jobs.rs::launch_eligible` → `launch` 按目标执行器分路：`local: true` 的清单在 Hub 本机跑 Rig 回合／远端设备交给在线 runner。`Job` 带 `agent_driver` 时，执行端在同一执行位置改调 `client::external_agent` 跑 DSH/Copilot headless（不占新的执行器身份）。
3. **在途**：执行端进度与心跳落到 job；活性按 `RUNNER_HEARTBEAT_LEASE_MS`（180s）判死，失联自动回排队上限 `EXECUTION_LOST_REQUEUE_MAX`（2 次），超限停在 doing 并交提出人拍板。可恢复上游错误（429/5xx、上游断连或超时）保留进度自动续跑最多 2 次；带 `deferred` 的复查卡等待期间不占执行位，到期先按已配置 MCP 工具做无模型探测，结果指纹未变只顺延复查。
4. **收口**：执行终态 Done/Error 经 `finish_inflight` → `settle` → `archive_card` 写 `log/jobs` 终态并投影到卡。**执行结束 ≠ 任务结案**：Done 后卡停 doing，等收尾条件满足。自动复查结论与上次相同或明确无进展时标 `TAG_ROUTINE`，只更新卡不写进可见历史；来源会话终态经 `log/origin-delivery.json` 持久待送达，断线重连幂等补送。
5. **收尾**：终态投影触发 `maybe_finalize`：卡未删、未暂停、仍在 doing 且 `finalize_ready`（`ledger/task/lifecycle.rs`）成立——结构上 `deferred` 为空、没有 `Failed`/`Skipped` 步骤、回执没有声明受阻，且 TODO 全了结（`todos_all_checked`）或回执结构化声明无事可做（`delivery_declares_no_change`，`no_change` 的理由与依据都要非空）；同时交付结果判定（`ledger/task/verdict.rs` 的 `delivery_verdict`）须为 `succeeded` 或 `no_change`。判「办成了」必须有结构化证据：提交回执、交付物/写文件事件，或 `self_check` 的 commit/artifacts/command/tests_passed。满足即 `settle_done` 把卡置 done（未了结 TODO 记 skipped、清 `owner_decision` 与 `deferred`、写 result），再唤醒来源会话交代结果；向会话汇报时只合流带结论或交付正文的卡（`task_chat_conclusions`）。结构可收尾但缺证据、没办成或没有结论时（`finalize_needs_owner`），`maybe_finalize` 走已有 `owner_decision` 路径把卡交回提出人并写明缺什么；回执声明受阻、步骤失败/跳过或 `deferred` 未清时不自动结案、卡继续停在 doing。不再另起收尾裁判、不补差续派。执行端失联且重试未恢复时，卡落 todo 并置可机读 `owner_decision`：提出人 stop 经 `close_by_owner` 走同一 `settle_done`，start/resume/改派/追加要求则继续；结案不改写交付结果判定。
6. **重启恢复**：队列只恢复待派单；已落盘交付可继续收尾、不重派；仅有在途记录、没有可恢复队列项的卡暂停等待人工核对。

**停住报警**：`scheduler.rs::schedule` 每轮派发后调用 `hub/alarm.rs::alarm_scan`，按规则判五类停住——`await_owner`（等你决定超时）、`review_overdue`（自动复查到期没跑起来或连续派不出去）、`blocked`（受阻）、`no_progress`（在跑无进展）、`nobody`（其余没人管）。命中后按卡上 `alarms` 去重记录限频，写一条任务日志 `alarm`、一行 `log/alarm/<yyyy-mm>.jsonl` 与一次来源会话冒泡；规则不再成立即清去重记录。报警只报告，不改三态、不自动结案或改派；已暂停、已交付、排队或正在跑的卡不算停住。

### 4.2 房间对话

入会与历史回放 → `Say`/`Ask` → `dispatch.rs` 语义路由（由模型输出 read/write/reply/task 结构化决定，不靠固定词句猜意图）→ 会话线首轮在组装模型、MCP、system prompt 与工具 schema 之前，由 `agent/session_route.rs` 做一次结构化意图路由：输出 `route`（reply/inline/handoff/clarify）与 `intent`/`authorization`/`scope`/`capability`/`continue`/`driver`/`confidence`/`needs_clarification`，经白名单解析和硬约束校验后才生效；改代码、测试、配置或仓库文档在已授权时强制走 `handoff`，新卡 `driver` 默认 `dsh`（点名 Copilot 用 `copilot`）；续办只接受真实在办卡号并沿用原卡 `agent_driver`；超时、失败、解析不出、低置信度或约束冲突不回落普通工具循环，先回一句澄清；路由决策写入每轮 `timing.route`。`handoff` 不进对话循环，当轮建卡或续办到在办卡并由短回执回话；`intent=check_status` 且只读、高置信时直接读在办卡结论/更新时间/下次复查时间快答并标明快照时间，不启动完整模型循环或整卡续跑；否则 `reply`/`inline` 进对话循环 → chat lane 复用在途会话 job 或启动本机 LLM 会话 → rig 工具循环（交互线硬预算 `SESSION_MAX_TURNS = 20` 轮、`SESSION_MAX_SECS = 300` 秒，超限结束当前轮并用一次短推理回应用户，不代决定是否成任务；任务线总上限 `RIG_MAX_TURNS = 128` 轮，到线交阶段结果、不判失败也不冒充完成；挂 `deferred` 的自动复查卡历史改用有界窗口并绕开旧 checkpoint）→ 事件经 `jobs.rs` 限流转回房间 → 可见历史写 `hist.json`、归档写 `log/chat` 与 `log/t`；长回复走 `log/room-results` 分页。上下文回放与滚动压缩在 `agent/rig_memory.rs`，追问注入见 `followup.rs`/`rig_inbox.rs`；后台 lane 终态不进聊天历史。

### 4.3 cron

定义留在集成层：`integrations/cron/` 管表达式、编辑校验与进度判定，存 `log/cron/<id>.json`，运行记录 `log/cron/runs/<id>.jsonl`。Hub 的 `hub/cron.rs` 周期扫描，到点按 `decide` 纯规则判 Fire/Skip/Idle：先原子写 `last_due` 再触发，跨重启同一时刻只触发一次；派不出去则回滚并记 `cron_deferred` 下轮补跑。**cron 运行排入独立 cron 执行槽（`CRON_SLOTS = 1`），不创建任务卡**，运行与结果只记在 Cron；本轮有真实业务推进时，结构化 `progress` 必须且只能交付一项：新任务卡 `task_id`（`rumi_task.create` 实际建立）或 `output_versions` 登记的输出笔记。单轮时间预算超限强制收尾并写明已到进度，不阻塞下一轮。写入按创建人/主人门控，创建期先静态干跑校验。`rumi_cron` 与 TUI 定时面板只是命令入口。

任务卡的通用异步复查（`ledger/task/deferred.rs` 的 `deferred`）由 `scheduler.rs::activate_deferred` 周期驱动：到点或到达 deadline 时续跑同一张卡（`rumi_task` 的 `defer` 登记、`clear_deferred` 清除），卡仍是唯一责任主体，不引入额外状态机或通知系统；`deferred` 非空时 `finalize_ready` 拦住自动结案。到期先按已配置 MCP 工具做一次无模型只读探测（`rig_rmcp::probe_task_tool`）：同一 `work_id`/`check_tool`/`check_args` 的结果指纹未变只顺延次数与下次时间，不新建 job；首次建基线、发现变化、到次数/截止边界或探测失败才唤醒同一张卡。挂 `deferred` 的任务线历史用有界窗口；例行复查结论与上次相同或明确无进展时标 `TAG_ROUTINE`，只更新卡不刷对话；到期派不出去会在 `deferred` 记连续失败凭据，交给停住报警。

### 4.4 本机工具调用

模型侧工具经三道权限门（`security/perm.rs`：广告过滤 → 执行入口 `invoke_builtin_async` 复查后分派 → shell 每次执行前再问黑名单与命令拒）。本地 Rig 工具只有 read/write/edit/shell 四个，任务 lane 默认放行，会话 lane 默认不广告，需显式写进 `permissions.session.allow`。内置 rumi 工具只剩 `rumi_task`/`rumi_note`/`rumi_cron`（`tool_exists_in_system`），经静默 RPC 回 Hub，超时回口径「状态未知，先核对不重发/不重派」；读侧 `task_read.rs` 本地直读投影。MCP 外部工具经 `rig_rmcp.rs` 从 `{data}/mcp.json` 装载（stdio/HTTP、白名单、命名消毒）。任务若带 `agent_driver`，工具面改由外部 Agent CLI 自己负责（DSH headless 以 `workspace-write`／`--approval-policy never` 启动，Copilot CLI 只显式授予 read/write/shell，不开 allow-all），Rumi 只接收其 JSONL 工具事件与最终交付文本，不把外部 Agent 动作当成本机权限门内的工具调用。技能清单、`rumi_reach`、`rumi_dsbot` 与外部执行器动作均已移除；跨机命令走 `shell ssh`。

## 5. 横切约束

- **只写一本账**：任务卡快照 `log/task` 是当前状态权威；队列只恢复待派单，`log/jobs` 是执行历史。`TaskStatus` 只有 todo/doing/done，区分执行结束与任务结案；`delivery_verdict`（交付结果判定）独立于三态，不新增状态机。重复终帧幂等；改派换 `dispatch_id` 使旧回执整体失效。项目已拍板的目标、规则和指标定义单独存 `log/decision`，只由用户显式确认生效/替代/撤销；任务卡与 cron 只钉住 `id@revision` 快照并在开场注入，不把口径复制回任务状态机。外部 Agent 会话侧车只存 session/cwd，报警只存去重标记与记录，都不是第二本账。
- **话术不是协议**：不用固定词句、前缀或关键词推断自然语言意图；执行、权限和状态以显式命令、结构化数据及真实回执为准。旧的自由文本完成声明替换逻辑已移除（`attach_receipt_status` 只透传原文，回归测试 `hub::dispatch::relay_record_tests` 断言对话里不出现人工附加的核实标记）；完成与否只按 `RUMI_SELFCHECK` 等结构化回执和 TODO 写回落账，交付结果按证据门禁（提交、交付物/写文件事件或 self_check 证据）判定。
- **执行器外部注入**：内核不固化执行器 ID、业务逻辑或产品路由；执行器由设备持有并上报，Hub 只保留在线投影与路由。`AgentDriverSpec` 是任务内部执行方式（`dsh`/`copilot`），不是用户管理的执行器；厂商差异收在 `client/external_agent.rs`。
- **对外只说三词**：TUI 任务列表、卡片详情、cron 关联摘要与会话通知统一主状态「在办／等你决定／已结束」，第二行情况词只留「排队中／正在做／会自动复查／受阻／有一步没做成／上次中断」；`REPLY_STYLE` 只保留「先结果、自然中文」；内部术语、裸编号由 `warn_reply_style` 出口扫描提示，状态词由展示层负责。账本三态仍是唯一生命周期，对外词只是呈现口径。
- **prompts 三层划界**：协议层（冻结：决策 JSON、交付/回执拼装、`RUMI_COMMIT`/`RUMI_SELFCHECK` 契约）／内核策略与口径层（`PROCESS_EVIDENCE`、`REPLY_STYLE` 引用、runtime/tools 描述）／数据层（duty、usage、链接规则、cron 内容、`prompts` 配置等，运行期可调）；规则笔记改为按需读取。详见分册 03。
- **权限与隐私**：身份判据三分（显示归属／控制权限／回执等待）；SessionUpdate/终帧 details 只到请求者或主人；日志脱敏，密钥值绝不外泄。
- **退役路径不复活**：旧会话命令、promote_task、self_heal、旧复核队列、retired adapter 一律拒绝或暂停，保留历史不重放。

## 6. 分册索引

分册按模块给稳定职责、关键类型/函数与不变量；不记录行号、文件行数、读取进度或历史审计摘要。

| 分册 | 覆盖范围 |
|---|---|
| [01-core-and-foundation.md](architecture/01-core-and-foundation.md) | `rumi-core` + 应用基础设施与执行器登记 |
| [02-agent-runtime.md](architecture/02-agent-runtime.md) | 模型网关、rig 循环、归档、记忆压缩、追问、MCP、规则笔记与任务线程 |
| [03-agent-tools-and-prompts.md](architecture/03-agent-tools-and-prompts.md) | 内置工具与提示词三层 |
| [04-hub-dispatch.md](architecture/04-hub-dispatch.md) | Hub 消息派发、队列调度、席位与 Outbox |
| [05-hub-jobs-and-services.md](architecture/05-hub-jobs-and-services.md) | 执行收口、任务发布投影、入会/在场/历史/cron/清理/设备 |
| [06-ledger.md](architecture/06-ledger.md) | 任务账本、状态机、生命周期、收尾、投影与侧车 |
| [07-cli-presentation-security.md](architecture/07-cli-presentation-security.md) | CLI、呈现层、权限与日志脱敏 |
| [08-client-transport.md](architecture/08-client-transport.md) | runner、无界面执行、设备回落、静默 send、连接与登录 |
| [09-tui.md](architecture/09-tui.md) | TUI 主循环、输入、转录、笔记/任务/cron 面板、命令与重连 |
| [10-integrations.md](architecture/10-integrations.md) | cron 定义、表达式与进度判定 |
