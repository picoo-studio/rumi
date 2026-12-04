# 工具职责图

- **管什么**：同一意图在多个工具之间怎么选、失败后怎么改道、跨工具的先后顺序。
- **现在到哪**：主表 4715B，`src/agent/mod.rs` 有 8KB 硬闸；细则分四处（devices／mind／android／trace）按需读。
- **下一步**：无。

分工判据：工具描述只写调用那一刻必须看到的自身契约（参数硬约束、被拒条件、返回值判读、配额数字）；选择、改道、顺序只写在这里。同一件事只写一遍；`R-` 笔记已定过的细则不重抄，只留一行指路。

## 选一个入口

| 意图 | 入口 | 不要 |
|---|---|---|
| 跨会话、要验收的活 | `rumi_task` | `rumi_plan` 不构成验收 |
| 本会话的一次性步骤 | `rumi_plan` | 不进任务列表 |
| 长期规则、约定、资料、日记 | `rumi_note` | bot 记录、工作区文件 |
| 设备在线、跨机派活 | `rumi_reach` | `ssh` 猜主机、把 `rumi device list` 当在线表 |
| 定时任务 | `rumi_cron` | — |
| 读／改仓库文件 | `read` `search` `list` / `write` `edit` `shell` | 见「文件读改」 |
| AIDE 会话 | `rumi_aide` | `rumi_bot` 另开会话 |

一个意图只调一个入口；同一路径两次失败无新信息就换路。

## 任务

### `rumi_task`

- 继续、恢复用 `resume` 或 `start`，没有 `continue`。
- `answer` 只提交任务卡当前待确认项；AIDE 自己的追问走 AIDE。
- `verify` 只给工作区主人或该任务负责人；被拒不要重试，把结论、证据和任务 id 交回主人代签。任务 `runner` 是 `rumi` 时显式传 `from: "rumi"`，省略会退回 `source.from` 必被拒。
- 回执只说明请求被受理，工作结果回读任务记录。
- 为任务产出方案或结论类笔记后补一次 `kind: note` 的 `link`；关联只存任务侧。

### `rumi_plan`

- 当前会话的目标、范围、步骤、进度只经此更新；跨会话的活建成 `rumi_task`。

## 笔记

### `rumi_note`

- 持久笔记的唯一入口。`R-` 只有写了 `summary:` 才进开场注入，纯词条篇按需 `get`；开场预算按 summary 总量算（默认 2400 字），撞了先精简 summary。
- 取前先 `list` 确认名字，不猜文件名；`get` 不存在的只回报「笔记不存在」。
- 命名、内化、拆分见 `R-笔记规范`。

### 短记忆与笔记的边界

- bot 身份只存短文本：`display_name` ≤40 字、`description` ≤200 字，超长直接拒绝不截断。可复用的知识、规则、约定一律写 `rumi_note`。

## 会话

### `rumi_bot`、`rumi_aide`

- 任务执行走任务工作流，不 `start_session` 另开会话。
- AIDE 不用于修 Rumi 仓库或跑 Rumi 代码任务；会话与任务的关联在任务侧 `link`（`kind: aide`），会话侧不另记。
- 绑定任务的会话首条指令后交给任务流程；未绑定任务的会话 `send`／`answer` 只作用于该会话，不更新任务卡也不构成验收。

## 文件读改

- 按路径选区：主 checkout 用 `read`／`search`／`list`／`write`／`edit`；主 checkout 之外的既有文件（含 worktree）用 `shell` 配 `cwd` 与 `rg -n`／`sed -n`／`cat`。改 worktree 必须走 `shell`，走错会写进主 checkout（`R-代码改动` 第 6 条）。
- 没挂 `shell` 时第一轮就报缺哪个工具，不用只读工具猜目录。

## 落地

- 一任务一 worktree；主 checkout 只 `git pull --ff-only`、编译、跑 rumi，不在上面改代码、merge、rebase、stash（命令与代价见 `R-代码改动`）。
- 主 checkout 出现未提交改动就是被占用：只读并汇报。
- 收尾 `rumi worktree prune --apply`，清掉已终态、干净、已推的登记 worktree。

## 定时任务

### `rumi_cron`

- `update` 只改 `patch` 里的白名单字段；`goal`／`scope_note`／`def` 建卡后不可改，要换目标就新建一张，不连试字段。
- `machine` 是机器归属，不是设备 target：匹配规则见 `tool-graph-devices.md` › 别的工具里的设备字段。

## 分域文件（按需读，不进开场）

- `agents/tool-graph-devices.md`：要看哪台设备在线、派活到别的机器、查设备 target 或 MCP 名单时读（注册 · target 形态 · `rumi_reach` · 别的工具里的设备字段）。
- `agents/tool-graph-mind.md`：读或写 `mind.maxiot-inc.com` 的文档、表格、目录时读（只经 mind MCP · 按输入形态选入口 · 整篇覆盖 · 连不上改道）。
- `agents/tool-graph-android.md`：连真机、操作 App、读 UI 快照时读（android-mcp 口径 · UI 快照与错误码）。
- `agents/tool-graph-trace.md`：导入 `.max_trace` 或跑 `trace_*` 时读（先 import 再查 · 判读口径）。
