# 工具职责图

工具描述只说明该工具自身的用途、操作和约束。工具之间的分工与路由统一以本文为准。

## 持久状态

- `rumi_task`：跨会话任务状态、分派与正式验收。任务状态与验收结论写在任务记录中；进度不单独写入，读取时按 `rumi_plan` 的步骤与任务状态汇总。
- `rumi_plan`：当前会话内的目标、步骤、进度和待检查清单；计划与步骤只经此入口更新。不承担跨会话任务状态或正式验收记录。
- `rumi_note`：长期规则、约定、项目资料和日记。笔记使用 PARA 前缀命名；这是持久笔记的唯一入口。
- 取笔记前先 `list` 确认名字，不猜文件名；`get` 不存在的笔记只回报「笔记不存在」。
  来源：
  1a22d2d3ba2-1ba@2026-11-30 23:57:48
  1a22d53060f-312@2026-12-01 00:39:05
  1a22dd44aa4-319@2026-12-01 03:00:17
  （4 次，3 会话，sig 6cf8cb12242f/b5dab3f1b362/7aa03a1632e2）
- 短记忆与笔记分工：只存短的身份与偏好——bot 身份文本（`display_name` ≤40 字、`description` ≤200 字）与每人偏好（≤200 字），超长直接拒绝、不截断。可复用的知识、规则和约定一律写 `rumi_note` 笔记，不塞进 bot 记录或偏好。

## 协作会话与执行端

- `rumi_bot`：bot 身份、普通 bot 会话及 bot 间消息。
- `rumi_aide`：AIDE 会话的创建、查看与交互。AIDE 用于餐饮模板工作，不用于修复 Rumi 仓库或执行 Rumi 代码任务。
- 绑定任务的 AIDE 会话在我们这边还没发过消息时可用 `rumi_aide.send` 发第一条指令，之后不能经 `rumi_aide.send/answer` 续聊；待答任务确认走 `rumi_task.answer`，AIDE 追问由用户在 Ruminations 回复。
- Rumi 仓库代码改动必须在独立 git worktree 实施；主 checkout 只作运行环境和只读参照。编码任务派发时写明 worktree 路径，不清理或覆盖来源不明的既有改动。

只有当前数据目录的 `permissions.json` allowlist 明确允许的工具才可调用；本工作台提示不授予权限。

## 工作区

- `read`、`search`、`list`：读取、检索和浏览工作区内容；优先用这些工具读取和搜索。
- `write`、`edit`、`shell`：在授权范围内创建或修改工作区文件、执行本地命令。局部修改用 `edit`，新文件或整篇重写用 `write`；`shell` 不作为默认文件读取方式。
- `shell` 只接受 `{"command":"<整条命令行>"}` 加可选 `cwd`、`timeout_secs`；把别的工具的字段塞进 `shell` 会直接报「需要非空字符串参数 command」。
  来源：
  1a22cf8a342-91@2026-11-30 23:00:21
  1a22d400aa8-286@2026-12-01 00:18:21
  1a22d4588a5-2af@00:24:21
  1a22d4951d2-2cd@00:28:29
  1a22d56cb00-331@00:43:12
  （7 次，5 会话，sig 1d5ff7c9ad5f 等）
- 代码仓库里的文件用工作区工具操作；持久 notes 只能通过 `rumi_note` 管理，不能用工作区工具或 shell 写入。
- `read`、`search`、`list`、`edit`、`write` 只覆盖主 checkout；worktree 在主 checkout 之外，报 outside 后立即改用 `shell`（`rg -n`/`sed -n`/`cat`，带 `cwd`），不用工作区工具重试同一路径。
  来源：
  1a22d2d3ba2-1ba@2026-11-30 23:57:48
  1a22d4951d2-2cd@2026-12-01 00:28:29
  1a22d59ccf8-346@00:46:29
  1a22d605174-377@00:53:36
  1a22d63b969-8@00:57:19
  （12 次 outside，5 会话，sig e7b3419218ed/599e1b9ac688/7080527f98fb）

## 路由规则

- 一个意图只选一个入口；先按下列职责匹配，不因多个工具表面上都能操作就重复调用。
- 有持久任务上下文时，任务的继续、恢复、分派、答复和停止都走 `rumi_task`；绑定任务的 AIDE 会话只允许发送首条指令。无任务的 bot 间通知走 `rumi_bot.send`；普通 AIDE 会话交互走 `rumi_aide`。
- 当前会话的一次性步骤清单放 `rumi_plan`；需要跨会话跟踪的工作建为 `rumi_task`。
- 任务的正式验收通过 `rumi_task.verify` 写入；会话计划中的待检查项不构成正式验收。
- 长期规则、约定、项目资料和日记通过 `rumi_note` 保存；按 PARA 前缀命名。
- 任务关联 AIDE 会话时，在任务中关联会话。绑定任务的 AIDE 会话只允许 `rumi_aide.send` 发第一条指令（我们这边还没发过消息时，AIDE 自己的欢迎语不算），之后不通过 `rumi_aide.send/answer` 续聊：任务卡的待确认问题用 `rumi_task.answer` 作答；AIDE 会话自身向用户提出的问题由用户在 Ruminations 回复。
- `rumi_bot.start_session` 只建立普通会话；任务执行通过任务工作流启动。`rumi_bot.send` 只发非任务 bot 间通知，任务会话中拒绝。
- 普通、未绑定任务的 AIDE 会话可用 `rumi_aide.send` 发提示、`rumi_aide.answer` 回复 AIDE 的待确认问题；二者只向 AIDE 会话发送内容，不更新任务卡或构成任务验收。
- `rumi_task.answer` 只提交任务卡当前待确认项；继续/恢复任务分别使用现有 `resume` 或 `start` action。工具没有 `rumi_task.continue` action。
- 工具调用成功回执只说明请求被受理；需要判断工作结果时，回读任务记录或 AIDE history。
- `rumi_task.verify` 的 `acceptance_result[].text` 必须与任务卡 `acceptance` 原文逐字一致（仅容忍首尾空白）；改写、合并或自造条目会被拒「核对结果包含未约定验收项」，`step` 只能填卡片上已有的步骤号；被拒就整条复制原文重发，不改写措辞。
  来源：
  1a22eb27125-8e6@2026-12-01 07:02:56（第 8、9 轮连续 2 次被拒，sig 540a7394ef40）
  验证：`grep -n '核对结果包含未约定验收项' agents/tool-graph.md`
- 验收结论只能由工作区主人或该任务的负责人写入；其他 bot 调 `rumi_task.verify` 报「只有工作区主人或该任务的负责人可以写入验收结论」，不要重试——把结论、证据和任务 id 交回主人或负责人代签。
  来源：
  1a22f157189-1@2026-12-01 08:51:04 连续 2 次被拒（sig 40badfb395ef）；`improve-96482b6f5ad` 因此停在 planned
  验证：`grep -n '只有工作区主人' agents/tool-graph.md`
- 任务 `runner` 是 `rumi` 时，`rumi_task.verify` 显式传 `from: "rumi"` 一次即可写入（按「该任务的负责人」放行）；省略 `from` 会退回任务 `source.from`，若不是主人身份必被拒。来源：2026-12-01 09:05 `improve-96482b6f5ad` 默认 from 被拒、改 `from:"rumi"` 通过。
  验证：`grep -n 'from: "rumi"' agents/tool-graph.md`
- 只有当前数据目录 `permissions.json` allowlist 明确允许的工具才可调用；工作台提示不授予权限。

## 定时任务

- `rumi_cron.update` 只改 `patch` 里的白名单字段（`name`/`schedule`/`tz`/`machine`/`runner`/`card`/`on_miss`/`on_overlap`/`on_fail`/`enabled`/`dry_run`/`confirm_first`/`self_heal`）；`goal`/`scope_note`/`def` 只在 `create` 时定，之后报「不可更新字段」；顶层只接受 `action`/`id`/`from`/`date`/`name`/`def`/`patch`，塞 `parameters` 或把 `confirm_first` 放顶层会被拒。目标改不了就新建一张，不连试字段。
  来源：
  1a22cc99224-25@2026-11-30 22:08:57
  1a22ccc6828-3b@2026-11-30 22:13:15
  1a22ccff274-57@2026-11-30 22:16:13
  （6 次，3 会话）
  验证：`grep -n 'rumi_cron.update' agents/tool-graph.md`
