# 工具职责图

工具描述只说明该工具自身的用途、操作和约束。工具之间的分工与路由统一以本文为准。

## 持久状态

- `rumi_task`：跨会话任务状态、分派、进度和正式验收。任务状态与验收结论写在任务记录中。
- `rumi_plan`：当前会话内的临时目标、步骤、进度和待检查清单；不承担跨会话任务状态或正式验收记录。
- `rumi_note`：长期规则、约定、项目资料和日记。笔记使用 PARA 前缀命名；这是持久笔记的唯一入口。

## 协作会话与执行端

- `rumi_bot`：bot 身份、普通 bot 会话及 bot 间消息。
- `rumi_aide`：AIDE 会话的创建、查看与交互。绑定任务的 AIDE 会话在我们这边还没发过消息时可用 `rumi_aide.send` 发第一条指令，之后不能经 `rumi_aide.send/answer` 续聊；待答任务确认走 `rumi_task.answer`，AIDE 追问由用户在 Ruminations 回复。

只有当前数据目录的 `permissions.json` allowlist 明确允许的工具才可调用；本工作台提示不授予权限。

## 工作区

- `read`、`search`、`list`：读取、检索和浏览工作区内容。
- `write`、`edit`、`shell`：在授权范围内创建或修改工作区文件、执行本地命令。

## 路由规则

- 当前会话的一次性步骤清单放 `rumi_plan`；需要跨会话跟踪的工作建为 `rumi_task`。
- 任务的正式验收通过 `rumi_task.verify` 写入；会话计划中的待检查项不构成正式验收。
- 长期规则、约定、项目资料和日记通过 `rumi_note` 保存；按 PARA 前缀命名。
- 任务关联 AIDE 会话时，在任务中关联会话。绑定任务的 AIDE 会话只允许 `rumi_aide.send` 发第一条指令（我们这边还没发过消息时，AIDE 自己的欢迎语不算），之后不通过 `rumi_aide.send/answer` 续聊：任务卡的待确认问题用 `rumi_task.answer` 作答；AIDE 会话自身向用户提出的问题由用户在 Ruminations 回复。
- `rumi_bot.start_session` 只建立普通会话；任务执行通过任务工作流启动。`rumi_bot.send` 只发非任务 bot 间通知，任务会话中拒绝。
- 普通、未绑定任务的 AIDE 会话可用 `rumi_aide.send` 发提示、`rumi_aide.answer` 回复 AIDE 的待确认问题；二者只向 AIDE 会话发送内容，不更新任务卡或构成任务验收。
- `rumi_task.answer` 只提交任务卡当前待确认项；继续/恢复任务分别使用现有 `resume` 或 `start` action。工具没有 `rumi_task.continue` action。
