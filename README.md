# rumi

极简单进程本地 Agent TUI（`ratatui` + `crossterm` + `rig 0.47.2` + `rig-tools` + `rmcp`），直连 OpenAI 兼容网关（`magpie`）。

## 用法速览

- **对话**：`Enter` 发送，`Shift/Alt+Enter` 或 `Ctrl+J` 换行，`↑`/`↓` 翻输入历史，`PgUp`/`PgDn` 或滚轮翻阅。同一回合的多段回复并成一组，只在首段显示 `rumi  时间`
- **生成中插话**：直接按 `Enter`，下一轮请求生效（不中断当前工具）
- **复制**：左键拖选对话（松开即复制），双击选词、三击选整行，`Esc` 或滚动清选区；`Ctrl+Y` 或 `/copy` 复制上一条回复的原始 Markdown
- **@ 执行器 / # 目标**：输入 `@` 浮出执行器名单（`~/.rumi/config.json` 的 `mentions_file`），输入 `#` 浮出目标清单（`goals_file`：`#1` ＋ `进行中 · 184/256 轮 · 标题`，卡住的也列、归档的不列；`#9` 或 `9#` 两种写法都认，贴在文字后面如 `按#1`／`把1#` 也认）；`↑`/`↓` 选、`Tab`/`Enter` 补成 `@名字 ` / `#9 `。补进去只是插进输入框，不会直接发给对方
- **贴图与链接**：`Ctrl/Alt/Super+V` 贴文字或截图；单击网页链接在本机浏览器打开，单击 `.md` / `[[笔记名]]` 在右侧开面板（顶栏 `‹` `›` `×` 或键盘 `[` `]` `Esc`）
- **斜杠命令**（输入 `/` 浮出候选：`↑`/`↓` 选、`Tab`/`Enter` 补全、`Esc` 收起；候选浮着时 `↑`/`↓` 走候选，收起后才翻输入历史。每条就一句短描述，细节在下面的「细节」里）：
  - `/clear` — 清空对话（上一轮自动存档）
  - `/compact [N|N%]` — 压缩上下文，默认留 10 轮
  - `/model [id]` — 列出或切换模型
  - `/copy [n|all]` — 复制上一条回复的 Markdown
  - `/history [关键词]` — 搜索历史与归档对话
  - `/undo` — 撤销上一轮文件改动
  - `/update` — 检查更新并重编译安装
  - `/restart` — 原地重启，不断 tmux / SSH
  - `/land <host> [--port <端口>]` — 落到那台机器的会话
  - `/session` — 打印会话 ID（给 send 用）
  - `/help`（`/?`）— 显示本速览
- **细节**（不进候选，`/help` 里看）：
  - 变更确认与撤销：写／改／删／shell 执行前默认询问（`y` 允许一次、`a` 本会话放行、`n` 拒绝）；设 `RUMI_APPROVAL=full` 或在 `~/.rumi/config.json` 写 `"approval": "full"` 切回全权；每次写／改／删前自动快照原文件，`/undo` 撤销上一轮改动（新建的删掉、删掉的恢复）
  - 并行与后台：`subagent` 可起独立上下文子代理（同轮可并发，传 `background: true` 转后台）；`shell` 传 `background: true` 转后台，`job_output`/`job_kill` 查看与停止，底栏点 `后台 N` 展开右侧面板，跑完自动落提示并续跑汇报
  - 联网：内置只读 `web_search`（零密钥网页搜索，可配 `RUMI_SEARCH_URL`）与 `web_fetch`（抓网页转正文或用 `pdftotext` 抽 PDF 正文，超 12000 字落 `cache/web/` 回路径）
  - 清空与压缩都不删旧历史：原文件先存档到 `~/.rumi/history/archive/`；`/compact 20%` 可改保留比例，压缩前的历史同样先存档，同一会话接着聊
  - 切模型：`/model` 不带参数列网关给的清单（`/model <id|唯一后缀>` 切换，如 `/model deepseek-v4-pro`）；只换路由、不重建会话，历史原样接着聊、下一轮模型调用就生效；同时写回 `~/.rumi/llm.json` 的 `model`，下次启动直接用它。正在生成时会先拦一句
  - 落到别的机器：`/land` 与 `rumi land` 同一套参数（端口不写就走 `~/.ssh/config`），不带参数列出可用 host（`~/.ssh/config` 的 Host 别名＋`RUMI_ATTACH`），正在生成时会先拦一句
  - 会话 ID：`/session` 打印的就是 `rumi send --session <ID>` 要的那个；同工作区可并排多个会话（各 tmux 会话各一个，或 `RUMI_SESSION=<名>` 指定），新会话会带出工作区旧历史
- **退出 / 停止**：`Ctrl+C` 运行中停本轮，空闲时 2 秒内连按两次退出；输入为空且空闲时 `Ctrl+D` 退出

## 运行与配置

```bash
cargo run            # 开发运行
rumi update          # 自更新（拉 origin/main 并原子替换 release）
rumi land            # 不带参数：列出可用 host（~/.ssh/config 的 Host 别名 + RUMI_ATTACH）
rumi land <host>     # 经 ssh 落到那台机器上的常驻会话（端口走 ssh 配置，要临时盖掉才用 --port）
```

### 无界面执行与投递

```bash
# 独立执行一轮，最终答复写 stdout；不读写 TUI 历史。
rumi run --headless --cwd /path/to/workspace -- '查 QA 批次，只返回状态，不改任何数据'

# 先在目标 Rumi 窗口执行 /session，填入显示的 ID。
rumi send --session <会话ID> -- '继续跟进当前任务，只读核查并汇报'
```

`send` 只投递到同机、同一用户下在线的 TUI。忙时消息排队，当前轮结束后再开新一轮；成功仅表示已入队。队列在内存中，关闭 TUI 不保留未执行的消息；目标离线会报错，不偷偷启动新会话。会话 ID 基于工作目录，同一工作目录只能有一个在线 TUI；同一个会话再开一个窗口时，原窗口没在执行（不在生成／压缩／更新）就顶替它，正在执行就报错并让你等这轮结束。

由 cron 调用时请使用 `rumi` 的绝对路径；需要 UI 关闭后仍能执行时，用 `run --headless`，不是 `send`。Rumi 不创建定时任务，也不自动重发确认不明的投递。

环境变量 / `~/.rumi/llm.json`（地址默认走本机 magpie；模型不配就拉网关 `/models` 取第一个并回填 `llm.json`；TUI 里 `/model` 换的就是这里的 `model`）：
```bash
export MAGPIE_BASE_URL="http://127.0.0.1:3425/v1"   # 默认
export MAGPIE_MODEL="..."                          # 不配就拉 {base_url}/models 取第一个 id 并回填 llm.json
export MAGPIE_API_KEY="..."
```

预算与思考转写旋钮同走 `llm.json` 或环境变量：`max_turns` / `RUMI_MAX_TURNS`（最多轮次，默认 128）、`max_tokens` / `RUMI_MAX_TOKENS`（单次回复输出上限）、`models.think` / `RUMI_THINK_MODEL`（思考状态转写用模型，默认 `llm/sh-Qwen3.8-Flash-Next-FP8`）、`params`（对象，原样透传网关，如 `{"reasoning_effort":"low"}`）。

`~/.rumi/config.json`（本机细节，改完重启生效）：`agent_name`（会话里自称的名字）、`mentions_file`（`@` 候选名单）、`goals_file`（`#` 目标候选名册）、`paths`（运行目录覆盖，键 `logs`／`cache`／`history`／`inbox`／`notify`／`dicts`／`tmux`，`~/…` 按 HOME 展开；没配就 `~/.rumi/<同名目录>`；环境变量 `RUMI_NOTIFY_DIR`／`RUMI_DICTS_DIR` 仍优先）。

- **MCP 懒加载**：在 `~/.rumi/mcp.json`（或 `RUMI_MCP_CONFIG`）配置外部执行器；网关每次调用重读配置，改完无需重启。
- **双机无缝会话**：Mac / SMC 的 `tmux` 与跨机 `Cmd+V` 贴图桥接脚本见 [`scripts/README.md`](scripts/README.md)。
- **架构与约束**：见 [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) 与 [`AGENTS.md`](AGENTS.md)。
