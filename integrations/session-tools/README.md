# 会话直达工具

| 入口示例 | 能做什么 | 不做什么 |
|---|---|---|
| `@dws 看未读会话` | 查询未读、读指定群消息、预览发送纯文本 | 不接任务卡，不自动确认 |
| `@copilot 看当前 diff` | 查看绑定仓库的状态、差异、HEAD 文本文件 | 不在会话里改代码；原编码任务照常派单 |
| `@chrome-script 看当前标签页` | 读取 Chrome 活动页标题及去掉凭据、查询串和 fragment 的 URL | 不启动浏览器、不导航、不执行网页脚本 |

DWS 发送需要真实 `userId` 或 `openConversationId`。核对预览中的组织、目标、正文后，由工作区主人原样输入回执中的 `@dws /confirm {...}`。预览十分钟内有效、只能使用一次。`delivery_unconfirmed` 不代表送达，先核对原会话，不要直接重发。

## 接入

把 `mcp.py` 和 `active-tab.applescript` 放在同一受信任目录。Hub `mcp.json` 为每个执行器用同名 `mcpServers` 记录，`command` 为 Python 3 绝对路径，`args` 为脚本、该执行器配置文件的绝对路径。`tools` 和 `permissions.session.allow` 仅登记下列工具（权限名为 `mcp/<服务名>/<工具名>`）；不加到任务权限。

| 服务 | `tools` | 配置字段（另需 `provider`，值同服务名） |
|---|---|---|
| `dws` | `unread_chats`, `group_messages`, `preview_send` | `program` 为 dws 绝对路径；`approval_key` 为 32 随机字节的私有 0600 文件；`approval_used` 为私有 0700 目录 |
| `copilot` | `working_tree_status`, `working_tree_diff`, `read_committed_file` | `program` 为 git 绝对路径；`workspace` 为受信任 Git 仓库绝对路径 |
| `chrome-script` | `active_tab` | `program` 为 `/usr/bin/osascript`；Hub 所在 macOS 会话需有 Chrome 自动化许可 |

DWS 和 Chrome 的 `executor.json` 设 `session_only: true`。DWS 另设 `session_commands.confirm`，argv 为 `[Python, 脚本, DWS配置, "confirm"]`（前三项均为绝对路径）；不要将 `confirm` 注册为 MCP 工具。Copilot 保留既有任务后端及 `command`，无需添加确认命令。已有 `session_commands` 且没声明 `session_only` 的执行器仍默认为仅会话。
