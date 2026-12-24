# Rumi 架构文档

本文是 rumi 仓库的架构主文档，与 `docs/architecture/` 下的正式分册配套：主文档讲整体形状、依赖方向、落盘布局、主链路与横切约束；分册对 `src/` 与 `crates/` 下**每一个 `.rs` 源文件**（实测 186 个：`src/` 181 + `crates/` 5，合计 113549 行）逐文件给出职责、关键类型/函数/常量（数值实测、标行号）、上下游依赖与读取深度标注。

- 基线：以当前 `main` 提交为基线实测；`find src crates -name '*.rs' | wc -l` → 186（`find src -name '*.rs' | wc -l` → 181，`find crates -name '*.rs' | wc -l` → 5）；`find src crates -name '*.rs' -print0 | xargs -0 wc -l | tail -1` → 113549 total。
- 每个分册条目的「读取深度」分三档：**全文读取**（读到 EOF）／**部分读取**（写明实际读到的行段）／**未核实**。全部 186 个文件的条目位置与读取深度见文末覆盖率核对表。

## 1. 整体形状：一个 Hub，四种姿态

Rumi 是「单 Hub 多客户端」的房间式协作系统：所有状态权威集中在 Hub 进程，客户端（人用的 TUI、执行端 runner、外部执行器、手机/静默工具）都通过同一条 TCP 线协议（`rumi-core`）入会。同一个 `rumi` 二进制按启动参数呈现四种姿态：

| 姿态 | 启动方式 | 职责 | 关键入口 |
|---|---|---|---|
| **Hub** | `rumi serve`（缺省端口 8787，cli/mod.rs:655；服务安装的 18787 hub 受自更新保护，cli/mod.rs:1269） | 房间/DM 路由、任务账本、队列调度、执行收口、cron 到点调度、权限门控；可选 HTTP 通道（`spawn_http`） | `src/hub/mod.rs::start_hub`；启动元数据写 `{data}/hub.json`（cli/mod.rs:1163） |
| **TUI 客户端** | `rumi`（交互界面；`--edit` 控制工作区编辑能力，缺省 true） | 人用的聊天/任务/笔记/cron 面板；只渲染与发命令，**本地不做任务状态机**；本机无 hub 时可自动拉起（`auto_spawn_hub`） | `src/client/tui/mod.rs`；`src/cli/mod.rs::run` |
| **runner 执行端** | `rumi runner` | 领 `ServerMsg::Job`、在本机跑 headless 执行（LLM 回合 + 工具）、上报进度、交回执；占执行位（seat） | `src/client/runner.rs`、`src/client/execution.rs` |
| **外部执行器** | 不启动 rumi 二进制；按 [rumi-executor-python](https://github.com/picoo-studio/rumi-executor-python) 适配器契约接入 | 内核不固化执行器 ID/业务路由；**执行器归设备持有**：清单只存设备本机 `executors/<id>/executor.json` + `duty.md`，Join 后由设备发 `ClientMsg::Executors` 上报摘要（duty/usage/rules_scope/session_only/archived）与 MCP server 名，Hub 只在内存 Seat 保存投影、不落盘不同步；后端五类 `turn`/`headless`/`process`/`adapter`(Python)/`external`（另有 `session` 仅会话禁派单） | `src/executor.rs`、`src/hub/external_executor.rs`、`executors/_runner/executor.py` |

辅助姿态：`rumi send`（静默派发客户端，名字固定 `send`，只可 assign，`rumi-core client.rs::Join::silent`）；手机 chat-only 入会（`agent=false`、`editor=false`、`client_kind=phone`，LLM 与工作区编辑留在桌面进程）；`rumi channel cron`、`rumi device`、`rumi notify`、`rumi result` 等命令行入口（`src/cli/mod.rs::entry_command`）。旧命令 `fix/task/jobs/log/cron/prefs/agent` 已移除并给出改用指引（cli/mod.rs:60–71）。

Hub 内部执行位置决策（jobs.rs `launch`）：chat → Hub 本机 LLM 会话；`host == HUB_CHAT_HOST`（`"__hub_chat__"`，hub/types.rs:66）且非 chat → rumi 或有本地 turn manifest 走本机 headless（`client/execution.rs`），否则外部执行器（先 `local_process` 再 Python adapter，未登记拒派）；其他 host → 远端 runner 客户端。执行器寻址：`owner/device/<executor>`（设备端点由席位上报的执行器扩展），裸名仅在唯一宿主（在线设备上报或 Hub 本机目录）时可用，多设备同名报歧义；Hub 本身是持有 `{hub_data}/executors` 的一台设备。`ServerMsg::Job` 不携带 duty/rules_scope/mcp_config，执行端启动时从本机数据目录读取。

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
| `log/cron/<id>.json` | cron 定义（tmp+rename 写入）；运行记录追加 `log/cron/runs/<id>.jsonl` | integrations/cron/mod.rs:343–446 |
| `log/room-results/` | 房间长回复分页结果（`PAGE_BYTES = 16 KiB`，result_page.rs:3） | hub/room_result.rs:11（`DIR`） |
| `notes/` | 笔记 Markdown，五前缀：`Rule-` 硬规矩（全文注入）／`R-` 参考资料／`P-` 项目／`A-` 长期口径（注入 summary 作索引）／`Archive-` 归档（不注入、不进索引）；注入口径由 `rumi.config.json` 的 `rules.inject` 决定（缺省 `Rule-` 全文＋`A-` 目录）；单篇硬上限 32KB、篇数上限 500 | agent/tools/note.rs:37–44；agent/rule_notes.rs:24 |
| `skills/<技能>/` | **只读外部数据**：技能手册 `SKILL.md`（frontmatter 的 name/description ＋正文）与自带分册；rumi 不写这里。另一根是 `~/.agents/skills`（跨 agent 共享），同名以 `{data}/skills` 为准 | agent/skills.rs:74（发现）、:121（读取）；开场清单由 prompts/system.rs:160 注入 |
| `ruminations/` | 历史遗留、现行代码不读写：旧琢磨/循环意图产物目录，现行版本不再生成也不读取 | — |
| `runtime/` | 进程注册表 `<pid>.json`（Role/pid/sha/lstart，退出即删）；`runtime/notify/outbox/`（通知外发队列）；`runtime/hub-tunnel/`（SSH 隧道）；`runtime/cargo-target/<sha256(git-common-dir)>`（主仓与 worktree 共享编译目录）；`runtime/*.update-ready`（更新标记） | device_state.rs:161；notify.rs:239；hub_tunnel.rs；update.rs:191–202 |
| `executors/<id>/` | 执行器清单 `executor.json`（0o600）+ 职责 `duty.md`；**设备持有**（各设备含 Hub 本机的数据目录各管各的，不跨设备同步）；`executors/_runner/executor.py` 通用 Python 执行端 | executor.rs、executor/configuration.rs、client/runner.rs、client/tui/reconnect.rs |
| `memory/checkpoints/<key>.json` | 上下文压缩检查点（v2）；键 room／dm-a-b／task-<id>／bg-<job> | agent/rig_memory.rs L219–394 |
| `mcp.json`、`log/mcp/` | Hub 本机会话 MCP 配置（≤1MiB）；设备侧同名文件用于任务运行环境，远端任务不经 Hub 下发、用执行设备自己的 `mcp.json`；stdio MCP 子进程 stderr | agent/rig_rmcp.rs L43/L637、client/device.rs |
| `rumi.config.json`、`rumi.key` | 配置五节（runtime/permissions/tool_roots/notify…）＋`rules`（笔记注入口径）与 `prompts`（可调提示词文案）与三密钥（llm/hub_token/github）；新文件优先、旧文件回落（llm.json、prefer-hub.json、notify.json 等） | config.rs:27–49；cli/config.rs 备份迁移 |
| `hub.json`、`prefer-hub.json` | Hub 启动元数据；客户端首选 Hub（回落链见 client/device/hub_config.rs，`DEFAULT_HUB_PORT = 8787`，L29） | cli/mod.rs:1163；client/device.rs |
| `log/backups/`、`log/service/error.log` | 配置迁移/历史损坏备份；服务错误日志 | backups.rs；lib.rs `log_err` |

仓库侧：任务 worktree `<主仓>/.worktrees/<task_id>`（分支 `task/<id>`），登记与锁在 git 公共目录 `rumi-worktrees/`、`rumi-worktree-lock/`（repo_policy.rs）。卡落成 done 时由收尾路径自动回收：无未提交改动即删目录与本地分支；有未提交改动或删除失败只保留并记内部日志，不阻塞结案、不进对话。`rumi worktree prune` 仅作运维盘点/清理入口。

## 4. 四条主链路

### 4.1 派单 → 执行 → 收尾

1. **建卡/派单**：`rumi_task` 工具或 TUI/静默客户端发 `TaskCreate`/`Assign` → `hub/dispatch.rs` 路由 → `jobs.rs::start_independent`（1503）：校验 dispatch 坐标（可选）与执行者 → `duplicate_submission`（1013，60s 窗口去重）→ `merge_similar_task`（1736，同主题唯一卡才并，上限 1 次）→ `assign_checked`（2784）建 `Job{Queued}` 入队 + `save_queue` 持久化。建卡不再要求验收清单与交付坐标：目标＋可选 TODO 即可。
2. **调度**：`scheduler.rs::schedule`（978）按执行位（`BACKGROUND_SLOTS = 8` 兜底、`CRON_SLOTS = 1`）、依赖、资源与 lane 让位挑 job → `jobs.rs::launch_eligible`（2953）→ `launch`（2942）组装 `ServerMsg::Job`（transcript、任务状态、input 摘录 8000 字；duty/mcp_config 由执行端本地读）→ 三路执行：Hub 本机 LLM 会话（`launch_local_chat` 643）／本机 headless 或外部执行器（`launch_local_job` 3049 → `external_executor::run` 或 `execution::run_from_server_job`）／远端 runner（`send_to`）。
3. **在途**：执行端 `Prog`/`TurnStats` → `on_job_prog`（919）→ `touch_job_progress`（1218）写 `log/jobs` inflight 行；活性按 `RUNNER_HEARTBEAT_LEASE_MS = 180_000`（jobs.rs:14）判死，失联自动回排队上限 `EXECUTION_LOST_REQUEUE_MAX = 2`（jobs.rs:16），超限停在 doing（卡上已有结论则不重跑），不引入新状态。
4. **收口**：Done/Error → `finish_inflight`（3551）→ `settle`（3861）→ `archive_card`（1249）写 `log/jobs` 终态行 + 卡片投影。**执行结束 ≠ 任务结案**：Done 后卡停 doing，要等收尾条件满足才由 Hub 直接结案。
5. **收尾**：job 终态经 `emit_terminal_as`（3505）投影到卡后触发 `maybe_finalize`（3624）：卡未删/未暂停/仍在 doing 且 `finalize_ready`（lifecycle.rs:158）＝TODO 全了结**或**回执结构化声明无事可做时，直接 `settle_done` 把卡置 done（清未了结 TODO、清待拍板标记、写 result、回收 worktree），再唤醒来源会话交代结果；不再另起收尾推理、不补差续派。执行端失联且自动重试未恢复时卡落 Todo 并置待提出人拍板标记 `owner_decision`（提出人 stop＝结案、start/resume/改派/追加要求＝继续；`ledger/control.rs` 经 `close_by_owner` 走同一 `settle_done`）。历史遗留、现行代码不读写：旧 `TaskVerify` 逐项回写、`queue_receipt_recheck` 只读复核、`raise_closure_confirmation`/`confirm_owner_closure` 结案确认、`apply_task_verification` 回写与 `project_closure_confirmations` 已移除。
6. **重启恢复**：队列只恢复待派单；已落盘交付可继续收尾、不重派；启动仅一次 `project_paused_task_jobs`（jobs.rs:558，`hub/mod.rs:360` 调用）把 Todo+pause_req 卡在 `log/jobs` 里仍未完结 phase 的行改写为 `paused`——仅有在途记录、没有可恢复队列项的卡暂停等人工核对。

### 4.2 房间对话

入会（`join.rs`：口令/名字校验、历史与快照回放）→ `Say`/`Dm`/`Ask` → `dispatch.rs` 语义路由（自由文本走模型决策，`prompts/system.rs` 的 ROOM_MENTION 决策 JSON：read/write/reply/task；**不用固定词句推断意图**）→ chat lane 复用在途会话 job（`running_session_job`）或 `launch_local_chat` → `agent/llm.rs::run` → 会话线首轮路由（`session_route.rs`：会话第一轮短分类 reply/inline/handoff，handoff 当轮建卡交出去或续办到在办卡）→ rig 循环（`rig_loop.rs`，交互线 20 轮/300s 硬预算（超限转后台，收口回话走一次短推理），保留作路由漏网的兜底）→ 事件经 `jobs.rs::forward_local_chat`（403）限流回房间（`ServerMsg::Msg/Prog`）→ 可见历史写 `hist.json`、归档写 `log/chat` 与 `log/t`；长回复走 `log/room-results` 分页（16KiB/页）。@mention 路由在 `dispatch/mention.rs`；上下文回放与滚动压缩在 `rig_memory.rs`（首尾原文、中间摘要，检查点落 `memory/checkpoints`）；执行途中追问经 `followup.rs`/`rig_inbox.rs` 注入。后台 lane 终态不进 `hist.json`（`report_hidden`）。

### 4.3 cron

定义留在集成层：`integrations/cron/`（表达式解析 expr.rs、编辑 edit.rs、进度 progress.rs），存 `log/cron/<id>.json`，运行记录 `log/cron/runs/<id>.jsonl`。到点由 `hub/cron.rs` 判定（`decide` 纯规则，`busy` 只管同一 Cron 上一轮未完不叠跑）交 Hub 调度**普通任务**：`CRON_SLOTS = 1`（limits.rs:16），本地队列等候上限 `CRON_QUEUE_GRACE_MS = 30_000`（protocol.rs:1339），超时落 `QUEUE_SKIPPED = "排队超时已跳过"` → paused 而非 error。写入按创建人/主人门控（`may_manage_cron`），创建期先经 `cron_create_check` 静态干跑校验（定义/步骤合法、执行器可达——按在线设备上报与 Hub 本机目录），不合法当场拒绝不落盘；`runner` 裸名/限定名直接决定执行设备（无独立 `machine` 字段）。TUI cron 面板（`tui/detail.rs` 的 `Target::Cron`／`build_cron_view`，入口在 `tui/commands.rs`）与 `rumi channel cron`（cli/channel/cron.rs）只是命令入口。

### 4.4 本机工具调用

模型侧工具经三道权限门（`security/perm.rs`：广告过滤 → `tools::invoke` 先 allow 再查表 → shell 黑名单）：本地文件工具（read/write/edit/search/shell，会话 lane 默认不放 read/search，按名单可开）就地执行；技能工具（`rumi_skill`）只读本机技能目录（`{data}/skills`、`~/.agents/skills`），清单进开场提示、正文与分册命中后现读，不经 Hub；账本类工具（`rumi_task`/`rumi_note`/`rumi_cron`）经 `device_rpc.rs` 静默客户端回 Hub（回执超时统一 10s，超时口径「状态未知，先核对不重发/不重派」），Hub 侧 `dispatch/workspace.rs` 的 `task_tool_local`/`cron_tool_local` 落到 ledger/integrations；读侧 `task_read.rs` 本地直读投影。MCP 外部工具经 `rig_rmcp.rs` 装载（stdio/HTTP、白名单、命名消毒）；执行器动作（`rumi_executor`）须逐条显式授权 `executor_action/<id>/<name>` 且两阶段主人确认。

## 5. 横切约束

- **只写一本账**：任务卡快照（`log/task`）是当前状态权威；队列只恢复待派单；`log/jobs` 是执行历史。`TaskStatus` 区分执行结束与任务结案，失败或未执行的卡仍待处理。重复终帧幂等；改派换 `dispatch_id` 使旧回执整体失效。
- **话术不是协议**：不用固定词句、前缀或关键词推断自然语言意图；执行、权限和状态以显式命令、结构化数据与真实回执为准。声称建卡/派单/写入必须有本轮成功工具回执，否则替换为固定「任务回执」文案（回归测试 `relay_record_tests.rs` 的 12 组矩阵直接编码此原则）。
- **执行器外部注入**：内核不固化执行器 ID、业务逻辑或产品路由；执行器由设备持有并上报（`ClientMsg::Executors`），Hub 只保留在线投影与路由；外部执行器按 rumi-executor-python 适配器契约接入，`session_options` 原样透传内核不解释。`rumi_executor` 写动作只对 Hub 本机执行器可用。
- **prompts 三层划界**：协议层（冻结：决策 JSON、交付与回执拼装 `task_acceptance_assemble`（函数名与签名保留，口径已是交付/回执指引）、RUMI_COMMIT 契约）／内核策略与口径层（PROCESS_EVIDENCE、REPLY_STYLE 引用、runtime/tools 描述；历史遗留、现行代码不读写：旧复核提示词模块与 NOT_EXECUTED 出口提示已删除）／数据层（duty、链接规则、规则笔记、cron 内容等运行期可调，prompts 只引用拼装）。详见分册 03。
- **权限与隐私**：身份判据三分（`same_agent` 显示归属／`same_requester_identity` 控制权限／`matches_runner_target` 回执等待）；SessionUpdate/终帧 details、退役协议变体的拒绝回执只到请求者或主人；日志脱敏（security/log_redaction.rs）；密钥值绝不外泄。
- **退役路径不复活**：旧会话命令、promote_task、self_heal、旧复核队列、retired adapter 一律拒绝或暂停，保留历史不重放。

## 6. 分册索引

| 分册 | 覆盖范围 | 条目数 |
|---|---|---|
| [01-core-and-foundation.md](architecture/01-core-and-foundation.md) | rumi-core crate 全部 5 文件 + src 顶层基础设施（含 MCP 检测/首次引导）与执行器登记（executor*） | 29 |
| [02-agent-runtime.md](architecture/02-agent-runtime.md) | agent 运行时：llm、model_gateway、rig_loop、rig_hook、archive、记忆/追问/MCP/规则笔记/技能发现/通道闸门/重复失败保护等 | 17 |
| [03-agent-tools-and-prompts.md](architecture/03-agent-tools-and-prompts.md) | agent/tools 全部 13 文件 + prompts 全部 8 文件 | 21 |
| [04-hub-dispatch.md](architecture/04-hub-dispatch.md) | hub 派发与调度：dispatch*、scheduler、队列/执行位/让位 + 派发回归测试 | 13 |
| [05-hub-jobs-and-services.md](architecture/05-hub-jobs-and-services.md) | hub/jobs.rs 执行收口 + 任务发布投影（task_publication）+ 服务面（入会/在场/历史/cron/清理/外部执行器） | 14 |
| [06-ledger.md](architecture/06-ledger.md) | ledger 基础设施 + ledger/task 任务卡账本全部 | 22 |
| [07-cli-presentation-security.md](architecture/07-cli-presentation-security.md) | cli 全部 7 文件 + presentation 全部 6 文件 + security 全部 3 文件 | 16 |
| [08-client-transport.md](architecture/08-client-transport.md) | client 非 TUI 全部 13 文件（runner/execution/设备/HTTP/send 等） | 13 |
| [09-tui.md](architecture/09-tui.md) | client/tui 全部 31 文件 | 31 |
| [10-integrations.md](architecture/10-integrations.md) | integrations 全部 6 文件（cron 定义 + tailscale） | 6 |

合计 183 个条目，全部已登记，见下表。

## 7. 覆盖率核对表（183 个文件，183 条已登记）

| 文件 | 行数（实测） | 条目位置 | 读取深度 |
|---|---|---|---|
| `crates/rumi-core/src/client.rs` | 287 | 01-core-and-foundation.md §`crates/rumi-core/src/client.rs` | 全文读取（当前 1–287 行） |
| `crates/rumi-core/src/lib.rs` | 16 | 01-core-and-foundation.md §`crates/rumi-core/src/lib.rs` | 全文读取（当前 1–16 行） |
| `crates/rumi-core/src/protocol.rs` | 2247 | 01-core-and-foundation.md §`crates/rumi-core/src/protocol.rs` | 全文读取（当前 1–2247 行） |
| `crates/rumi-core/src/tcp.rs` | 21 | 01-core-and-foundation.md §`crates/rumi-core/src/tcp.rs` | 全文读取（当前 1–21 行） |
| `crates/rumi-core/src/wire.rs` | 116 | 01-core-and-foundation.md §`crates/rumi-core/src/wire.rs` | 全文读取（当前 1–116 行） |
| `src/agent/archive.rs` | 1634 | 02-agent-runtime.md §`src/agent/archive.rs` | 全文读取（当前 1–1634 行） |
| `src/agent/channels.rs` | 513 | 02-agent-runtime.md §`src/agent/channels.rs` | 部分读取（模块头、契约/健康结构、公开闸门函数与测试段；其余未逐行） |
| `src/agent/followup.rs` | 49 | 02-agent-runtime.md §`src/agent/followup.rs` | 全文读取（当前 1–49 行） |
| `src/agent/inbox.rs` | 70 | 02-agent-runtime.md §`src/agent/inbox.rs` | 全文读取（当前 1–70 行） |
| `src/agent/llm.rs` | 4463 | 02-agent-runtime.md §`src/agent/llm.rs` | 全文读取（当前 1–4463 行） |
| `src/agent/mod.rs` | 20 | 02-agent-runtime.md §`src/agent/mod.rs` | 全文读取（当前 1–20 行） |
| `src/agent/model_gateway.rs` | 1210 | 02-agent-runtime.md §`src/agent/model_gateway.rs` | 全文读取（当前 1–1210 行） |
| `src/agent/repeat_guard.rs` | 620 | 02-agent-runtime.md §`src/agent/repeat_guard.rs` | 部分读取（模块头、阈值常量、钩子骨架与测试入口；其余未逐行） |
| `src/agent/rig_hook.rs` | 1180 | 02-agent-runtime.md §`src/agent/rig_hook.rs` | 全文读取（当前 1–1180 行） |
| `src/agent/rig_inbox.rs` | 193 | 02-agent-runtime.md §`src/agent/rig_inbox.rs` | 全文读取（当前 1–193 行） |
| `src/agent/rig_loop.rs` | 2545 | 02-agent-runtime.md §`src/agent/rig_loop.rs` | 全文读取（当前 1–2545 行） |
| `src/agent/rig_memory.rs` | 1356 | 02-agent-runtime.md §`src/agent/rig_memory.rs` | 全文读取（当前 1–1356 行） |
| `src/agent/rig_rmcp.rs` | 1310 | 02-agent-runtime.md §`src/agent/rig_rmcp.rs` | 全文读取（当前 1–1310 行） |
| `src/agent/rule_notes.rs` | 967 | 02-agent-runtime.md §`src/agent/rule_notes.rs` | 全文读取（当前 1–967 行） |
| `src/agent/session_route.rs` | 404 | 02-agent-runtime.md §`src/agent/session_route.rs` | 全文读取（当前 1–404 行） |
| `src/agent/shell_timeout.rs` | 49 | 02-agent-runtime.md §`src/agent/shell_timeout.rs` | 全文读取（当前 1–49 行） |
| `src/agent/skills.rs` | 331 | 02-agent-runtime.md §`src/agent/skills.rs` | 全文读取（当前 1–331 行） |
| `src/agent/task_thread.rs` | 547 | 02-agent-runtime.md §`src/agent/task_thread.rs` | 全文读取（当前 1–547 行） |
| `src/agent/tools/cron.rs` | 370 | 03-agent-tools-and-prompts.md §`src/agent/tools/cron.rs` | 全文读取（当前 1–370 行） |
| `src/agent/tools/executor.rs` | 427 | 03-agent-tools-and-prompts.md §`src/agent/tools/executor.rs` | 全文读取（当前 1–427 行） |
| `src/agent/tools/hub_link.rs` | 35 | 03-agent-tools-and-prompts.md §`src/agent/tools/hub_link.rs` | 全文读取（当前 1–35 行） |
| `src/agent/tools/mod.rs` | 1423 | 03-agent-tools-and-prompts.md §`src/agent/tools/mod.rs` | 部分读取（注册表、广告面与描述预算段；其余未逐行） |
| `src/agent/tools/note.rs` | 1616 | 03-agent-tools-and-prompts.md §`src/agent/tools/note.rs` | 全文读取（当前 1–1616 行） |
| `src/agent/tools/reach.rs` | 211 | 03-agent-tools-and-prompts.md §`src/agent/tools/reach.rs` | 全文读取（当前 1–211 行） |
| `src/agent/tools/dsbot.rs` | 189 | 03-agent-tools-and-prompts.md §`src/agent/tools/dsbot.rs` | 全文读取（当前 1–189 行） |
| `src/agent/tools/read_url.rs` | 297 | 03-agent-tools-and-prompts.md §`src/agent/tools/read_url.rs` | 部分读取（模块头、URL 判定与 `read` 主流程；其余含测试未逐行） |
| `src/agent/tools/search.rs` | 393 | 03-agent-tools-and-prompts.md §`src/agent/tools/search.rs` | 全文读取（当前 1–393 行） |
| `src/agent/tools/search/guard.rs` | 214 | 03-agent-tools-and-prompts.md §`src/agent/tools/search/guard.rs` | 全文读取（当前 1–214 行） |
| `src/agent/tools/skill.rs` | 97 | 03-agent-tools-and-prompts.md §`src/agent/tools/skill.rs` | 全文读取（当前 1–97 行） |
| `src/agent/tools/task.rs` | 2146 | 03-agent-tools-and-prompts.md §`src/agent/tools/task.rs` | 全文读取（当前 1–2146 行） |
| `src/agent/tools/task_read.rs` | 196 | 03-agent-tools-and-prompts.md §`src/agent/tools/task_read.rs` | 全文读取（当前 1–196 行） |
| `src/agent/tools/task_read/tasks.rs` | 77 | 03-agent-tools-and-prompts.md §`src/agent/tools/task_read/tasks.rs` | 全文读取（当前 1–77 行） |
| `src/backups.rs` | 91 | 01-core-and-foundation.md §`src/backups.rs` | 全文读取（当前 1–91 行） |
| `src/cli/channel/cron.rs` | 262 | 07-cli-presentation-security.md §`src/cli/channel/cron.rs` | 全文读取（当前 1–262 行） |
| `src/cli/channel/mod.rs` | 66 | 07-cli-presentation-security.md §`src/cli/channel/mod.rs` | 全文读取（当前 1–66 行） |
| `src/cli/config.rs` | 1169 | 07-cli-presentation-security.md §`src/cli/config.rs` | 全文读取（当前 1–1169 行） |
| `src/cli/device.rs` | 321 | 07-cli-presentation-security.md §`src/cli/device.rs` | 全文读取（当前 1–321 行） |
| `src/cli/mod.rs` | 1481 | 07-cli-presentation-security.md §`src/cli/mod.rs` | 全文读取（当前 1–1481 行） |
| `src/cli/room_result.rs` | 74 | 07-cli-presentation-security.md §`src/cli/room_result.rs` | 全文读取（当前 1–74 行） |
| `src/cli/service.rs` | 567 | 07-cli-presentation-security.md §`src/cli/service.rs` | 全文读取（当前 1–567 行） |
| `src/client/artifact_receipt.rs` | 510 | 08-client-transport.md §`src/client/artifact_receipt.rs` | 全文读取（当前 1–510 行） |
| `src/client/device.rs` | 891 | 08-client-transport.md §`src/client/device.rs` | 全文读取（当前 1–891 行） |
| `src/client/device/hub_config.rs` | 264 | 08-client-transport.md §`src/client/device/hub_config.rs` | 全文读取（当前 1–264 行） |
| `src/client/execution.rs` | 1068 | 08-client-transport.md §`src/client/execution.rs` | 全文读取（当前 1–1068 行） |
| `src/client/handshake.rs` | 75 | 08-client-transport.md §`src/client/handshake.rs` | 全文读取（当前 1–75 行） |
| `src/client/http.rs` | 834 | 08-client-transport.md §`src/client/http.rs` | 全文读取（当前 1–834 行） |
| `src/client/mention.rs` | 123 | 08-client-transport.md §`src/client/mention.rs` | 全文读取（当前 1–123 行） |
| `src/client/mod.rs` | 54 | 08-client-transport.md §`src/client/mod.rs` | 全文读取（当前 1–54 行） |
| `src/client/run_log.rs` | 76 | 08-client-transport.md §`src/client/run_log.rs` | 全文读取（当前 1–76 行） |
| `src/client/runner.rs` | 633 | 08-client-transport.md §`src/client/runner.rs` | 全文读取（当前 1–633 行） |
| `src/client/send.rs` | 414 | 08-client-transport.md §`src/client/send.rs` | 全文读取（当前 1–414 行） |
| `src/client/term_uri.rs` | 305 | 08-client-transport.md §`src/client/term_uri.rs` | 全文读取（当前 1–305 行） |
| `src/client/theme.rs` | 336 | 08-client-transport.md §`src/client/theme.rs` | 全文读取（当前 1–336 行） |
| `src/client/tui/activity.rs` | 428 | 09-tui.md §`src/client/tui/activity.rs` | 全文读取（当前 1–428 行） |
| `src/client/tui/agents.rs` | 46 | 09-tui.md §`src/client/tui/agents.rs` | 全文读取（当前 1–46 行） |
| `src/client/tui/attachments.rs` | 398 | 09-tui.md §`src/client/tui/attachments.rs` | 全文读取（当前 1–398 行） |
| `src/client/tui/clipboard.rs` | 160 | 09-tui.md §`src/client/tui/clipboard.rs` | 全文读取（当前 1–160 行） |
| `src/client/tui/commands.rs` | 734 | 09-tui.md §`src/client/tui/commands.rs` | 全文读取（当前 1–734 行） |
| `src/client/tui/commands/executor.rs` | 110 | 09-tui.md §`src/client/tui/commands/executor.rs` | 全文读取（当前 1–110 行） |
| `src/client/tui/completion.rs` | 790 | 09-tui.md §`src/client/tui/completion.rs` | 全文读取（当前 1–790 行） |
| `src/client/tui/composer.rs` | 211 | 09-tui.md §`src/client/tui/composer.rs` | 全文读取（当前 1–211 行） |
| `src/client/tui/detail.rs` | 4176 | 09-tui.md §`src/client/tui/detail.rs` | 全文读取（当前 1–4176 行） |
| `src/client/tui/detail_doc.rs` | 1196 | 09-tui.md §`src/client/tui/detail_doc.rs` | 部分读取（1–160 行＋全文件符号清单）。 |
| `src/client/tui/dictionary.rs` | 656 | 09-tui.md §`src/client/tui/dictionary.rs` | 全文读取（当前 1–656 行） |
| `src/client/tui/frame.rs` | 559 | 09-tui.md §`src/client/tui/frame.rs` | 全文读取（当前 1–559 行） |
| `src/client/tui/hub.rs` | 878 | 09-tui.md §`src/client/tui/hub.rs` | 全文读取（当前 1–878 行） |
| `src/client/tui/input.rs` | 2326 | 09-tui.md §`src/client/tui/input.rs` | 全文读取（当前 1–2326 行） |
| `src/client/tui/jobs_queue.rs` | 382 | 09-tui.md §`src/client/tui/jobs_queue.rs` | 全文读取（当前 1–382 行） |
| `src/client/tui/jobs_run.rs` | 259 | 09-tui.md §`src/client/tui/jobs_run.rs` | 全文读取（当前 1–259 行） |
| `src/client/tui/markdown.rs` | 1468 | 09-tui.md §`src/client/tui/markdown.rs` | 全文读取（当前 1–1468 行） |
| `src/client/tui/mentions.rs` | 53 | 09-tui.md §`src/client/tui/mentions.rs` | 全文读取（当前 1–53 行） |
| `src/client/tui/mod.rs` | 1135 | 09-tui.md §`src/client/tui/mod.rs` | 全文读取（当前 1–1135 行） |
| `src/client/tui/net_apply.rs` | 748 | 09-tui.md §`src/client/tui/net_apply.rs` | 全文读取（当前 1–748 行） |
| `src/client/tui/notes.rs` | 819 | 09-tui.md §`src/client/tui/notes.rs` | 全文读取（当前 1–819 行） |
| `src/client/tui/outbound.rs` | 346 | 09-tui.md §`src/client/tui/outbound.rs` | 全文读取（当前 1–346 行） |
| `src/client/tui/paint.rs` | 609 | 09-tui.md §`src/client/tui/paint.rs` | 全文读取（当前 1–609 行） |
| `src/client/tui/progress.rs` | 127 | 09-tui.md §`src/client/tui/progress.rs` | 全文读取（当前 1–127 行） |
| `src/client/tui/reconnect.rs` | 642 | 09-tui.md §`src/client/tui/reconnect.rs` | 全文读取（当前 1–642 行） |
| `src/client/tui/state.rs` | 304 | 09-tui.md §`src/client/tui/state.rs` | 全文读取（当前 1–304 行） |
| `src/client/tui/status.rs` | 404 | 09-tui.md §`src/client/tui/status.rs` | 全文读取（当前 1–404 行） |
| `src/client/tui/suggest.rs` | 173 | 09-tui.md §`src/client/tui/suggest.rs` | 全文读取（当前 1–173 行） |
| `src/client/tui/term_links.rs` | 84 | 09-tui.md §`src/client/tui/term_links.rs` | 全文读取（当前 1–84 行） |
| `src/client/tui/terminal.rs` | 289 | 09-tui.md §`src/client/tui/terminal.rs` | 全文读取（当前 1–289 行） |
| `src/client/tui/transcript.rs` | 3194 | 09-tui.md §`src/client/tui/transcript.rs` | 全文读取（当前 1–3194 行） |
| `src/config.rs` | 451 | 01-core-and-foundation.md §`src/config.rs` | 全文读取（当前 1–451 行） |
| `src/device_rpc.rs` | 122 | 01-core-and-foundation.md §`src/device_rpc.rs` | 全文读取（当前 1–122 行） |
| `src/device_state.rs` | 546 | 01-core-and-foundation.md §`src/device_state.rs` | 全文读取（当前 1–546 行） |
| `src/dsbot.rs` | 422 | 01-core-and-foundation.md §`src/dsbot.rs` | 全文读取（当前 1–422 行） |
| `src/executor.rs` | 1100 | 01-core-and-foundation.md §`src/executor.rs` | 全文读取（当前 1–1100 行） |
| `src/executor/configuration.rs` | 198 | 01-core-and-foundation.md §`src/executor/configuration.rs` | 全文读取（当前 1–198 行） |
| `src/executor/duty.rs` | 149 | 01-core-and-foundation.md §`src/executor/duty.rs` | 全文读取（当前 1–149 行） |
| `src/executor/process.rs` | 276 | 01-core-and-foundation.md §`src/executor/process.rs` | 全文读取（当前 1–276 行） |
| `src/health.rs` | 76 | 01-core-and-foundation.md §`src/health.rs` | 全文读取（当前 1–76 行） |
| `src/hub/clear.rs` | 230 | 05-hub-jobs-and-services.md §`src/hub/clear.rs` | 全文读取（当前 1–230 行） |
| `src/hub/cron.rs` | 916 | 05-hub-jobs-and-services.md §`src/hub/cron.rs` | 全文读取（当前 1–916 行） |
| `src/hub/devices.rs` | 407 | 05-hub-jobs-and-services.md §`src/hub/devices.rs` | 全文读取（当前 1–407 行） |
| `src/hub/dispatch.rs` | 2148 | 04-hub-dispatch.md §`src/hub/dispatch.rs` | 全文读取（当前 1–2148 行） |
| `src/hub/dispatch/mention.rs` | 885 | 04-hub-dispatch.md §`src/hub/dispatch/mention.rs` | 全文读取（当前 1–885 行） |
| `src/hub/dispatch/relay_record_tests.rs` | 6057 | 04-hub-dispatch.md §`src/hub/dispatch/relay_record_tests.rs` | 全文读取（当前 1–6057 行） |
| `src/hub/dispatch/task_queries.rs` | 994 | 04-hub-dispatch.md §`src/hub/dispatch/task_queries.rs` | 部分读取（1–100 行＋全文件符号清单）。 |
| `src/hub/dispatch/workspace.rs` | 437 | 04-hub-dispatch.md §`src/hub/dispatch/workspace.rs` | 全文读取（当前 1–437 行） |
| `src/hub/editors.rs` | 62 | 05-hub-jobs-and-services.md §`src/hub/editors.rs` | 全文读取（当前 1–62 行） |
| `src/hub/execution_report.rs` | 17 | 05-hub-jobs-and-services.md §`src/hub/execution_report.rs` | 全文读取（当前 1–17 行） |
| `src/hub/external_executor.rs` | 163 | 05-hub-jobs-and-services.md §`src/hub/external_executor.rs` | 全文读取（当前 1–163 行） |
| `src/hub/history.rs` | 718 | 05-hub-jobs-and-services.md §`src/hub/history.rs` | 全文读取（当前 1–718 行） |
| `src/hub/jobs.rs` | 4434 | 05-hub-jobs-and-services.md §`src/hub/jobs.rs` | 全文读取（当前 1–4434 行） |
| `src/hub/join.rs` | 738 | 05-hub-jobs-and-services.md §`src/hub/join.rs` | 全文读取（当前 1–738 行） |
| `src/hub/link_mcp.rs` | 256 | 05-hub-jobs-and-services.md §`src/hub/link_mcp.rs` | 全文读取（当前 1–256 行） |
| `src/hub/mod.rs` | 547 | 04-hub-dispatch.md §`src/hub/mod.rs` | 全文读取（当前 1–547 行） |
| `src/hub/outbox.rs` | 346 | 04-hub-dispatch.md §`src/hub/outbox.rs` | 全文读取（当前 1–346 行） |
| `src/hub/presence.rs` | 585 | 05-hub-jobs-and-services.md §`src/hub/presence.rs` | 全文读取（当前 1–585 行） |
| `src/hub/prune.rs` | 1403 | 05-hub-jobs-and-services.md §`src/hub/prune.rs` | 全文读取（当前 1–1403 行） |
| `src/hub/room_result.rs` | 134 | 05-hub-jobs-and-services.md §`src/hub/room_result.rs` | 全文读取（当前 1–134 行） |
| `src/hub/runner_seats.rs` | 160 | 04-hub-dispatch.md §`src/hub/runner_seats.rs` | 全文读取（当前 1–160 行） |
| `src/hub/scheduler.rs` | 1148 | 04-hub-dispatch.md §`src/hub/scheduler.rs` | 全文读取（当前 1–1148 行） |
| `src/hub/session_route.rs` | 86 | 04-hub-dispatch.md §`src/hub/session_route.rs` | 全文读取（当前 1–86 行） |
| `src/hub/task_pool.rs` | 250 | 04-hub-dispatch.md §`src/hub/task_pool.rs` | 全文读取（当前 1–250 行） |
| `src/hub/task_publication.rs` | 483 | 05-hub-jobs-and-services.md §`src/hub/task_publication.rs` | 全文读取（当前 1–483 行） |
| `src/hub/types.rs` | 294 | 04-hub-dispatch.md §`src/hub/types.rs` | 全文读取（当前 1–294 行） |
| `src/hub/util.rs` | 227 | 04-hub-dispatch.md §`src/hub/util.rs` | 全文读取（当前 1–227 行） |
| `src/hub_tunnel.rs` | 300 | 01-core-and-foundation.md §`src/hub_tunnel.rs` | 全文读取（当前 1–300 行） |
| `src/integrations/cron/edit.rs` | 562 | 10-integrations.md §`src/integrations/cron/edit.rs` | 全文读取（当前 1–562 行） |
| `src/integrations/cron/expr.rs` | 328 | 10-integrations.md §`src/integrations/cron/expr.rs` | 全文读取（当前 1–328 行） |
| `src/integrations/cron/mod.rs` | 492 | 10-integrations.md §`src/integrations/cron/mod.rs` | 全文读取（当前 1–492 行） |
| `src/integrations/cron/progress.rs` | 326 | 10-integrations.md §`src/integrations/cron/progress.rs` | 全文读取（当前 1–326 行） |
| `src/integrations/mod.rs` | 2 | 10-integrations.md §`src/integrations/mod.rs` | 全文读取（当前 1–2 行） |
| `src/integrations/tailscale.rs` | 726 | 10-integrations.md §`src/integrations/tailscale.rs` | 部分读取（SSH 执行段；其余未逐行） |
| `src/ledger/archive_clean.rs` | 490 | 06-ledger.md §`src/ledger/archive_clean.rs` | 全文读取（当前 1–490 行） |
| `src/ledger/cache.rs` | 849 | 06-ledger.md §`src/ledger/cache.rs` | 全文读取（当前 1–849 行） |
| `src/ledger/context.rs` | 271 | 06-ledger.md §`src/ledger/context.rs` | 全文读取（当前 1–271 行） |
| `src/ledger/control.rs` | 189 | 06-ledger.md §`src/ledger/control.rs` | 全文读取（当前 1–189 行） |
| `src/ledger/filing.rs` | 147 | 06-ledger.md §`src/ledger/filing.rs` | 全文读取（当前 1–147 行） |
| `src/ledger/mod.rs` | 30 | 06-ledger.md §`src/ledger/mod.rs` | 全文读取（当前 1–30 行） |
| `src/ledger/plan.rs` | 43 | 06-ledger.md §`src/ledger/plan.rs` | 全文读取（当前 1–43 行） |
| `src/ledger/run.rs` | 1118 | 06-ledger.md §`src/ledger/run.rs` | 全文读取（当前 1–1118 行） |
| `src/ledger/step_summary.rs` | 278 | 06-ledger.md §`src/ledger/step_summary.rs` | 全文读取（当前 1–278 行） |
| `src/ledger/task/dependency.rs` | 57 | 06-ledger.md §`src/ledger/task/dependency.rs` | 全文读取（当前 1–57 行） |
| `src/ledger/task/events.rs` | 654 | 06-ledger.md §`src/ledger/task/events.rs` | 全文读取（当前 1–654 行） |
| `src/ledger/task/finalize.rs` | 109 | 06-ledger.md §`src/ledger/task/finalize.rs` | 全文读取（当前 1–109 行） |
| `src/ledger/task/lifecycle.rs` | 529 | 06-ledger.md §`src/ledger/task/lifecycle.rs` | 全文读取（当前 1–529 行） |
| `src/ledger/task/mod.rs` | 44 | 06-ledger.md §`src/ledger/task/mod.rs` | 全文读取（当前 1–44 行） |
| `src/ledger/task/perf_bench.rs` | 539 | 06-ledger.md §`src/ledger/task/perf_bench.rs` | 全文读取（当前 1–539 行） |
| `src/ledger/task/projection.rs` | 994 | 06-ledger.md §`src/ledger/task/projection.rs` | 全文读取（当前 1–994 行） |
| `src/ledger/task/record.rs` | 800 | 06-ledger.md §`src/ledger/task/record.rs` | 全文读取（当前 1–800 行） |
| `src/ledger/task/rules.rs` | 555 | 06-ledger.md §`src/ledger/task/rules.rs` | 全文读取（当前 1–555 行） |
| `src/ledger/task/spill.rs` | 260 | 06-ledger.md §`src/ledger/task/spill.rs` | 全文读取（当前 1–260 行） |
| `src/ledger/task/store.rs` | 615 | 06-ledger.md §`src/ledger/task/store.rs` | 全文读取（当前 1–615 行） |
| `src/ledger/task/tests.rs` | 1485 | 06-ledger.md §`src/ledger/task/tests.rs` | 全文读取（当前 1–1485 行） |
| `src/ledger/task_fold.rs` | 392 | 06-ledger.md §`src/ledger/task_fold.rs` | 全文读取（当前 1–392 行） |
| `src/lib.rs` | 520 | 01-core-and-foundation.md §`src/lib.rs` | 部分读取（模块声明段；其余未逐行） |
| `src/limits.rs` | 139 | 01-core-and-foundation.md §`src/limits.rs` | 全文读取（当前 1–139 行） |
| `src/links.rs` | 59 | 01-core-and-foundation.md §`src/links.rs` | 全文读取（当前 1–59 行） |
| `src/main.rs` | 3 | 01-core-and-foundation.md §`src/main.rs` | 全文读取（当前 1–3 行） |
| `src/mcp_detect.rs` | 376 | 01-core-and-foundation.md §`src/mcp_detect.rs` | 部分读取（模块头、`Detected`/`detect` 与候选来源段；其余未逐行） |
| `src/note_name.rs` | 20 | 01-core-and-foundation.md §`src/note_name.rs` | 全文读取（当前 1–20 行） |
| `src/notify.rs` | 774 | 01-core-and-foundation.md §`src/notify.rs` | 全文读取（当前 1–774 行） |
| `src/onboarding.rs` | 656 | 01-core-and-foundation.md §`src/onboarding.rs` | 部分读取（模块头、常量、公开函数与调用点；其余未逐行） |
| `src/presentation/glossary.rs` | 467 | 07-cli-presentation-security.md §`src/presentation/glossary.rs` | 全文读取（当前 1–467 行） |
| `src/presentation/links.rs` | 602 | 07-cli-presentation-security.md §`src/presentation/links.rs` | 全文读取（当前 1–602 行） |
| `src/presentation/markdown.rs` | 254 | 07-cli-presentation-security.md §`src/presentation/markdown.rs` | 全文读取（当前 1–254 行） |
| `src/presentation/mod.rs` | 10 | 07-cli-presentation-security.md §`src/presentation/mod.rs` | 全文读取（当前 1–10 行） |
| `src/presentation/reply.rs` | 93 | 07-cli-presentation-security.md §`src/presentation/reply.rs` | 全文读取（当前 1–93 行） |
| `src/presentation/table.rs` | 184 | 07-cli-presentation-security.md §`src/presentation/table.rs` | 全文读取（当前 1–184 行） |
| `src/process_util.rs` | 45 | 01-core-and-foundation.md §`src/process_util.rs` | 全文读取（当前 1–45 行） |
| `src/prompts/cron.rs` | 136 | 03-agent-tools-and-prompts.md §`src/prompts/cron.rs` | 全文读取（当前 1–136 行） |
| `src/prompts/duty.rs` | 39 | 03-agent-tools-and-prompts.md §`src/prompts/duty.rs` | 全文读取（当前 1–39 行） |
| `src/prompts/mod.rs` | 22 | 03-agent-tools-and-prompts.md §`src/prompts/mod.rs` | 全文读取（当前 1–22 行） |
| `src/prompts/runtime.rs` | 76 | 03-agent-tools-and-prompts.md §`src/prompts/runtime.rs` | 全文读取（当前 1–76 行） |
| `src/prompts/system.rs` | 399 | 03-agent-tools-and-prompts.md §`src/prompts/system.rs` | 全文读取（当前 1–399 行） |
| `src/prompts/task.rs` | 432 | 03-agent-tools-and-prompts.md §`src/prompts/task.rs` | 全文读取（当前 1–432 行） |
| `src/prompts/task_history.rs` | 49 | 03-agent-tools-and-prompts.md §`src/prompts/task_history.rs` | 全文读取（当前 1–49 行） |
| `src/prompts/texts.rs` | 194 | 03-agent-tools-and-prompts.md §`src/prompts/texts.rs` | 全文读取（当前 1–194 行） |
| `src/prompts/tools.rs` | 75 | 03-agent-tools-and-prompts.md §`src/prompts/tools.rs` | 全文读取（当前 1–75 行） |
| `src/reach.rs` | 30 | 01-core-and-foundation.md §`src/reach.rs` | 全文读取（当前 1–30 行） |
| `src/repo_policy.rs` | 1624 | 01-core-and-foundation.md §`src/repo_policy.rs` | 全文读取（当前 1–1624 行） |
| `src/result_page.rs` | 19 | 01-core-and-foundation.md §`src/result_page.rs` | 全文读取（当前 1–19 行） |
| `src/security/log_redaction.rs` | 253 | 07-cli-presentation-security.md §`src/security/log_redaction.rs` | 全文读取（当前 1–253 行） |
| `src/security/mod.rs` | 2 | 07-cli-presentation-security.md §`src/security/mod.rs` | 全文读取（当前 1–2 行） |
| `src/security/perm.rs` | 1858 | 07-cli-presentation-security.md §`src/security/perm.rs` | 部分读取（L184–202 默认名单；其余未逐行） |
| `src/task_ops.rs` | 331 | 01-core-and-foundation.md §`src/task_ops.rs` | 全文读取（当前 1–331 行） |
| `src/update.rs` | 916 | 01-core-and-foundation.md §`src/update.rs` | 全文读取（当前 1–916 行） |

