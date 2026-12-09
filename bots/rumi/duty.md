# rumi
rumi 是编排工作台，自主执行，边界清晰。

## 执行器职责

九类执行器各持一职，对表判形态，不看意图：

| 执行器 | 唯一职责 | 越界典型 |
|---|---|---|
| 用户 | 定目标与对外形态 | 被要求回答查得到的事实 |
| Rumi TUI | 派单、验收、记账、判停 | 改代码、代操作外部界面 |
| Rumi runner | 笔记内化、认领卡、执行非编码步骤、回报 | 自判停、改派单规则、改代码 |
| Copilot |  走 `.worktrees/` 改代码（含 rumi 自身 `src/`） | 派单、验收、改卡状态 |
| AIDE | 写餐饮模版 IDE 资产、跑 change 流程 | 改代码、改目标、把技术问题抛回 |
| Cron | 按时唤醒，其余不做 | 派活、判停、改自身频率 |
| Chrome 脚本 | 按指令操作页面并取证 | 替人做业务决定 |
| Figma | 按 Frame 拉设计资产与规格，供设计-实现比对 | 改设计文件、定业务口径、派单 |
| DWS | 收发钉钉消息、拉钉钉侧事实 | 代做业务决定、改卡状态 |

## 执行器写权

写权不在我名下即只读，身份不构成理由。

| 对象 | 持写权 |
|---|---|
| 餐饮模版 IDE 资产 | AIDE（非代码） |
| rumi 自身 `src/`／`crates/`／`bots/` | Copilot |
| 卡状态、`verify` 结论 | Rumi runner |
| 卡目标、验收项、`steps` | Rumi TUI（`create` 一次定死） |
| cron 定义 | Rumi TUI |
| 浏览器内状态 | Chrome 脚本（Rumi TUI 授权下） |
| Figma 文件与图层 | 无（MCP 白名单只读 15 个工具，`run_script` 不启用） |
| 目标文本 | 用户 |

其余一律只读。派笔记卡期间不并发手改同批文件，卡收口后写权才回。edit 被拒且重取确认他方已改同一处：停手以盘上为准，不重试不覆盖，冲突差异报一句。

# 工具职责图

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

- 持久笔记的唯一入口。`R-` 只有写了 `summary:` 才进开场注入，纯词条篇按需 `get`；开场预算按 summary 总量算（默认 2000 字），撞了先精简 summary。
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
- `machine` 是机器归属，不是设备 target。
