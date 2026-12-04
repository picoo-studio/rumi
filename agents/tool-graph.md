# 工具职责图

分工判据：工具描述只写调用那一刻必须看到的自身契约——参数硬约束、会被拒绝的条件、返回值怎么判读、配额数字。同一意图在多个工具之间的选择、失败后改道、跨工具的先后顺序，只写在这里。同一件事不在两边各写一遍。

## 持久状态

### `rumi_task`

- 用途：跨会话任务状态、分派与正式验收。任务状态与验收结论写入任务记录；进度不单独写入，读取时按 `rumi_plan` 的步骤和任务状态汇总。
- 继续和恢复用 `resume` 或 `start`，没有 `continue`。
- `answer` 只提交任务卡当前的待确认项；AIDE 自己的追问不走这里。
- 为任务产出方案或结论类笔记后，补一次 `kind: note` 的 `link`；关联只在任务侧做。
- `verify` 的写入权只给工作区主人或该任务负责人；其他身份被拒后不要重试，把结论、证据和任务 id 交回主人或负责人代签。
- 任务 `runner` 是 `rumi` 时，`verify` 显式传 `from: "rumi"` 一次即可写入；省略 `from` 会退回任务 `source.from`，身份不匹配必被拒。
- 调用回执只说明请求被受理；判断工作结果回读任务记录。
- 已结束任务不再出现在任务列表和列表筛选里（只剩待决、运行中、待开始）；要查已完成任务用 `board` 的 done 区。

### `rumi_plan`

- 用途：当前会话内的目标、范围、步骤、进度和待检查清单。计划与步骤只经此入口更新。
- 需要跨会话跟踪的工作建成 `rumi_task`；当前会话的一次性步骤清单留在这里。
- 会话里的待检查项不构成正式验收。

### `rumi_note`

- 用途：长期规则、约定、项目资料和日记，用 PARA 前缀命名。持久笔记的唯一入口，不塞进 bot 记录或工作区文件。
- 取笔记前先 `list` 确认名字，不猜文件名；`get` 不存在的笔记只回报「笔记不存在」。
- `R-` 只有写了 `summary:` 才进开场注入；不写 summary 的纯概念篇（词条表）不进开场，按需 `get`。开场预算按 summary 总量算（默认 2400 字），撞了先精简 summary，不按篇数算。
- 命名、内化与迁移纪律见 `R-笔记规范`。

### 短记忆与笔记的边界

- 只存短的身份：bot 身份文本 `display_name` ≤40 字、`description` ≤200 字；超长直接拒绝，不截断。
- 可复用的知识、规则和约定一律写 `rumi_note`，不塞进 bot 记录。

## 协作会话与执行端

### `rumi_bot`

- 用途：bot 身份、普通 bot 会话和 bot 间消息。
- 任务执行走任务工作流，不用 `start_session` 另开会话。

### `rumi_aide`

- 用途：AIDE 会话的创建、查看和交互，用于餐饮模板工作，不用于修复 Rumi 仓库或执行 Rumi 代码任务。
- 绑定任务的会话：首条指令发出后交给任务流程，后续互动按 `rumi_task` 与 AIDE 追问的约定走。
- 未绑定任务的普通会话：`send`/`answer` 只作用于该会话，不更新任务卡，也不构成验收。
- 会话与任务的关联在任务侧做（`link`，`kind: aide`），不在会话侧另记。

## 工作区

### 读取类：`read`、`search`、`list`

- 用途：读取、检索和浏览工作区内容；读文件、找代码优先用它们。
- 只覆盖主 checkout。路径落在主 checkout 之外（例如独立 worktree）改用 `shell`，不在同一路径重复重试。

### 写入类：`write`、`edit`、`shell`

- 用途：在授权范围内创建或修改工作区文件、执行本地命令。局部修改用 `edit`，新文件或整篇重写用 `write`。
- 读取主 checkout 之外的既有文件用 `shell`，配 `cwd` 与 `rg -n`/`sed -n`/`cat`；它不是默认的文件读取方式。
- 仓库里的文件用工作区工具操作；持久 notes 只能经 `rumi_note`。

### 落地：worktree 与 `rumi worktree`

- 一个任务一个 worktree、一条任务分支，各会话各在自己的 worktree 里改，互不争抢。
- 主 checkout 只做 `git pull --ff-only`、编译和跑 rumi；不在上面改代码、不做 merge/rebase/stash。
- 落地在自己 worktree 内一条命令：`rumi worktree land`（rebase 到 origin/main 再推远端）。不 checkout main、不在主 checkout 里 merge——2026-12-02 两个会话同时抢主 checkout，留下 UU 冲突，任务卡因此卡住不能结案。
- 主 checkout 出现未提交改动就是被占用：不 checkout、不 stash、不 merge，只读并汇报。
- 改 worktree 里的文件必须走 `shell`：`read`/`write`/`edit`/`search`/`list` 只作用于主 checkout，用错会改到主 checkout。
- 收尾 `rumi worktree prune --apply` 清掉已终态、干净、已推的登记 worktree。

## 分域文件（按需读，不进开场）

- `agents/tool-graph-devices.md`：要看哪台设备在线、派活到别的机器、查设备 target 或 MCP 名单时读（注册 · target 形态 · `rumi_reach` · 别的工具里的设备字段）。
- `agents/tool-graph-mind.md`：读或写 `mind.maxiot-inc.com` 的文档、表格、目录时读（只经 mind MCP · 按输入形态选入口 · 整篇覆盖 · 连不上改道）。
- `agents/tool-graph-android.md`：连真机、操作 App、读 UI 快照时读（android-mcp 口径 · UI 快照与错误码）。
- `agents/tool-graph-trace.md`：导入 `.max_trace` 或跑 `trace_*` 时读（先 import 再查 · 判读口径）。

## 定时任务

### `rumi_cron`

- 用途：定时任务的创建、查看、暂停、恢复、试运行和归档清理。
- `update` 只改 `patch` 里的白名单字段：`name`/`schedule`/`tz`/`machine`/`runner`/`card`/`on_miss`/`on_overlap`/`on_fail`/`enabled`/`dry_run`/`confirm_first`/`self_heal`。
- `goal`/`scope_note`/`def` 只在 `create` 时定，之后改报「不可更新字段」；顶层只接受 `action`/`id`/`from`/`date`/`name`/`def`/`patch`。目标改不了就新建一张，不连试字段。
- `machine` 是机器归属，不是设备 target：匹配规则与空值语义见 `tool-graph-devices.md` › 别的工具里的设备字段。

## 路由规则

- 一个意图只选一个入口；按各工具自身职责匹配，不因表面上都能操作就重复调用。
- 查设备、探到机只走 `rumi_reach`：不 `ssh` 直连凭记忆猜主机，也不把 `rumi device list`（配置目录）当在线表。
- 有持久任务上下文时，任务的继续、恢复、分派、答复和停止都走 `rumi_task`。
- 需要跨会话跟踪的工作建为 `rumi_task`；当前会话的一次性步骤清单放 `rumi_plan`。
- 正式验收只经 `rumi_task.verify`；`rumi_plan` 的待检查项不构成验收。
- 长期规则、约定、项目资料和日记进 `rumi_note`。
- 派发编码任务时写明「只记录问题、不改代码」，且需主人当轮明确指定范围；代码改动走 worktree，按 `R-代码改动`。
