# 工具职责图

工具描述只说明该工具自身的用途、操作和约束。工具之间的分工与路由统一以本文为准。

## 持久状态

### `rumi_task`

- 用途：跨会话任务状态、分派与正式验收。任务状态与验收结论写入任务记录；进度不单独写入，读取时按 `rumi_plan` 的步骤和任务状态汇总。
- 动作：`create`/`list`/`board`/`show`/`update`/`handoff`/`reassign`/`answer`/`link`/`pause`/`stop`/`delete`/`resume`/`start`/`verify`。继续和恢复用 `resume` 或 `start`，没有 `continue` action。
- `answer` 只提交任务卡当前的待确认项。
- `link` 把 AIDE 会话、笔记或 PR 挂到任务；关联在任务侧做。为任务产出方案或结论类笔记后补一次 `kind: note` 的关联。
- `verify` 写入正式验收：`acceptance_result[].text` 必须与任务卡 `acceptance` 原文逐字一致（仅容忍首尾空白），`step` 只能填卡片上已有的步骤号。改写、合并或自造条目会被拒；被拒后整条复制原文重发，不改写措辞。
- `verify` 的写入权只给工作区主人或该任务负责人。其他身份被拒后不要重试，把结论、证据和任务 id 交回主人或负责人代签。
- 任务的 `runner` 是 `rumi` 时，`verify` 显式传 `from: "rumi"` 一次即可写入；省略 `from` 会退回任务 `source.from`，身份不匹配必被拒。
- 调用回执只说明请求被受理；判断工作结果回读任务记录。
- 任务首次进入终态（`done` / `cancelled`）时自动落一篇收尾日记 `P-task-<id>.md`，写目标、结果、验收、步骤、链接，并在 frontmatter 留空 `internalized:` 状态位（空即未分拣，由内化流程填 `<日期> · R- <名> / task <id>`）；这是收尾副作用，不需要再调 `rumi_note` 补写。失败、暂停、阻塞不算结束，不落日记。
- 已结束任务不再出现在任务列表和列表筛选里（只剩待决、运行中、待开始）；要查已完成任务用 `board` 的 done 区或 `P-task-<id>.md` 日记。

### `rumi_plan`

- 用途：当前会话内的目标、范围、步骤、进度和待检查清单。计划与步骤只经此入口更新。
- 不承担跨会话任务状态或正式验收记录；会话里的待检查项不构成正式验收。
- 当前会话的一次性步骤清单放这里；需要跨会话跟踪的工作建成 `rumi_task`。

### `rumi_note`

- 用途：长期规则、约定、项目资料和日记，用 PARA 前缀命名。持久笔记的唯一入口。
- 取笔记前先 `list` 确认名字，不猜文件名；`get` 不存在的笔记只回报「笔记不存在」。
- 持久 notes 只能经此工具管理，不能用工作区工具或 `shell` 写入。
- 为某个任务写方案、诊断或结论类笔记时，写完用 `rumi_task.link`（`kind: note`，`reference` 填笔记名）挂到该任务；关联只在任务侧记，不往笔记里写回链。
- notes 根目录下的 `P-task-<id>.md` 由任务收尾自动生成，正文带 `auto: task-diary` 标记：同一任务再次结束时整篇重写；人写过或改过的同名笔记没有该标记，自动流程不覆盖。日记里的规则线索不能当已生效规则，可执行规则仍要写成 `R-` 笔记。判断哪篇待内化只看 frontmatter 的 `internalized` 是否为空，不读正文。

### 短记忆与笔记的边界

- 只存短的身份与偏好：bot 身份文本 `display_name` ≤40 字、`description` ≤200 字，每人偏好 ≤200 字；超长直接拒绝，不截断。
- 可复用的知识、规则和约定一律写 `rumi_note`，不塞进 bot 记录或偏好。

## 协作会话与执行端

### `rumi_bot`

- 用途：bot 身份、普通 bot 会话和 bot 间消息。
- `start_session` 只建普通会话；任务执行走任务工作流。
- `send` 只发非任务的 bot 间通知，任务会话中拒绝。

### `rumi_aide`

- 用途：AIDE 会话的创建、查看和交互，用于餐饮模板工作，不用于修复 Rumi 仓库或执行 Rumi 代码任务。
- 绑定任务的会话：我这边还没发过消息时可 `send` 首条指令（AIDE 自己的欢迎语不算），之后不能经 `send`/`answer` 续聊；任务卡待确认项走 `rumi_task.answer`，AIDE 自身向用户提的问题由用户在 Ruminations 回复。
- 未绑定任务的普通会话：可用 `send` 发提示、`answer` 回复 AIDE 的待确认问题；二者只作用于 AIDE 会话，不更新任务卡，也不构成验收。
- 把 AIDE 会话关联到任务时，在任务侧关联，不在会话侧另记。

## 工作区

### 读取类：`read`、`search`、`list`

- 用途：读取、检索和浏览工作区内容；读文件、找代码优先用它们。
- 覆盖范围只有主 checkout。路径落在主 checkout 之外（例如独立 worktree）会报 outside；此时改用 `shell`，不要用同一路径重复重试。

### 写入类：`write`、`edit`、`shell`

- 用途：在授权范围内创建或修改工作区文件、执行本地命令。局部修改用 `edit`，新文件或整篇重写用 `write`。
- `shell` 只接受 `{"command":"<整条命令行>"}`，加可选 `cwd`、`timeout_secs`；把其他工具的参数形状塞进来会报「需要非空字符串参数 command」。
- `shell` 不是默认的文件读取方式；读取主 checkout 之外的既有文件用它，`rg -n`/`sed -n`/`cat` 配 `cwd`。
- 代码仓库里的文件用工作区工具操作；持久 notes 只能经 `rumi_note`。

## 定时任务

### `rumi_cron`

- 用途：定时任务的创建、查看、暂停、恢复、试运行和归档清理。
- `update` 只改 `patch` 里的白名单字段：`name`/`schedule`/`tz`/`machine`/`runner`/`card`/`on_miss`/`on_overlap`/`on_fail`/`enabled`/`dry_run`/`confirm_first`/`self_heal`。
- `goal`/`scope_note`/`def` 只在 `create` 时定，之后改报「不可更新字段」；顶层只接受 `action`/`id`/`from`/`date`/`name`/`def`/`patch`。目标改不了就新建一张，不连试字段。

## 路由规则

- 一个意图只选一个入口；按各工具自身职责匹配，不因表面上都能操作就重复调用。
- 有持久任务上下文时，任务的继续、恢复、分派、答复和停止都走 `rumi_task`。
- 需要跨会话跟踪的工作建为 `rumi_task`；当前会话的一次性步骤清单放 `rumi_plan`。
- 正式验收只经 `rumi_task.verify`；`rumi_plan` 的待检查项不构成验收。
- 长期规则、约定、项目资料和日记进 `rumi_note`。
- Rumi 仓库默认只读：不改代码、不建分支、不建或清理 worktree、不提交、不 rebase、不 merge、不 push。主 checkout 只作运行环境与只读参照；`shell` 在这些目录里只用于读取和运行，不用于写仓库文件。
- 发现问题先记录再改进：用 `rumi_note` 写 `R-rumi-issues-diary-<日期>` 或更新对应 `P-` 项目卡，带 `file:line` 证据与复现条件，按影响排序；未获当轮授权不动代码。
- 派发编码任务时写明「只记录问题、不改代码」，且需主人当轮明确指定范围；worktree 不再作为代码改动实施路线。