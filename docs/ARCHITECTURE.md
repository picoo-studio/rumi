# Rumi 架构（极简内核）

单进程本地 Rig Agent TUI（总代码硬上限 **5,000 行**，当前 **4,387 行 / 16 文件**）。旧版多设备 Hub / RPC / 账本架构文档已归档至 `docs/archive/`。

## 入口与配置
- `src/main.rs`：CLI 分发（`rumi` 启动 TUI，`rumi update` 自更新），直连 OpenAI 兼容网关（`MAGPIE_BASE_URL` / `MAGPIE_API_KEY` / `MAGPIE_MODEL`），装配 7 个本地 `rig-tools`（`read` / `write` / `edit` / `search` / `list` / `delete` / `shell`），根目录为启动 `cwd`。
- `src/theme.rs`：彩色配色（`TrueColor` / `Ansi256` / `None`），尊重 `RUMI_COLOR`、`NO_COLOR`、`FORCE_COLOR`、`TERM=dumb`。
- `src/update.rs`：从 `current_exe()` 反推主仓（找不到再回落 `cwd`），检查干净 `main`，并行 `git fetch` 与 `cargo build --release`，校验 SHA 后原子替换二进制。

## TUI 模块（`src/tui/`）
| 模块 | 职责 |
|---|---|
| `mod.rs` | 终端初始化、事件循环、鼠标点击（底栏角标切换面板）、后台 `/update` |
| `app.rs` | `UiState`、键盘分发、斜杠命令（`/tasks` `/t`、`/notes` `/n`、`/note`、`/update`、`/clear`、`/exit`、`/help`） |
| `agent.rs` | 调用 `agent.prompt(...).history(...).stream()`，流式文本增量、按 `CallId` 匹配工具状态、图片附件 |
| `history.rs` | 按工作目录 FNV-1a 哈希持久化到 `~/.rumi/history/<hash>.json`（`version: 1`），原子写；`/clear` 删除 |
| `view.rs` | 对话流、输入框、底部状态栏与可点击角标（`等你决定` / `在办` / `笔记`） |
| `paint.rs` | 软换行、悬挂缩进、中文避头点、滚动条、截断工具函数 |
| `detail.rs` | 右侧详情面板：读取 `~/.rumi/log/task` 与 `./notes` / `~/.rumi/notes/*.md`，支持目录侧边栏（TOC） |
| `detail_doc.rs` | YAML frontmatter 提取、笔记 H1 去重、reader 渲染入口 |
| `markdown.rs` | 统一 Markdown 渲染（标题、代码、列表、引用、表格及窄栏卡片降级、链接保留） |
| `md_text.rs` | `[[笔记]]` 解析、emoji 清理、长 URL 缩短（`host ↗`）、H1 与笔记名匹配 |
| `links.rs` | 内置链接（`rumi-note:` / `rumi-task:` / `http(s)://`）、任务号、笔记名边界识别 |
| `clipboard.rs` | 剪贴板文字与 PNG 截图粘贴（存 `~/.rumi/cache/clipboard/clipboard-N.png`） |
| `platform.rs` | 时间戳与平台小工具 |

## 约束
- 代码量硬上限：`wc -l src/*.rs src/tui/*.rs` 总计不超过 **5,000 行**。
- 右侧详情面板、历史持久化、图片粘贴、自更新均为必留功能。
