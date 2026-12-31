# rumi

极简单进程本地 Agent TUI（`ratatui` + `crossterm` + `rig 0.47.2` + `rig-tools` + `rmcp`），直连 OpenAI 兼容网关（`magpie`）。

## 用法速览

- **对话**：`Enter` 发送；`Shift/Alt+Enter` 或 `Ctrl+J` 换行；`↑`/`↓` 历史输入；`PgUp`/`PgDn` 或滚轮翻阅。同一回合里 rumi 的多段回复（正文 → 工具行 → 正文 …）并成一组，只在首段显示 `rumi  时间`，中间段不再重复名字（不再画连接线）
- **生成中插话**：直接按 `Enter` 平滑调整方向（不中断当前工具，下一轮请求生效）
- **复制**：左键拖选对话记录，松开即写入系统剪贴板（折行延续行接上不插换行）；双击选词（字母数字/下划线连排，标点只选它自己）、三击选整行；滚动或 `Esc` 清掉选区。键盘：`Ctrl+Y` 或 `/copy` 复制上一条 rumi 回复的原始 Markdown（`/copy 2` 倒数第二条、`/copy all` 整段对话）
- **贴图与链接**：`Ctrl/Alt/Super+V` 贴文字或截图；左键单击（不拖动）HTTP/HTTPS 链接，在 Rumi 所在机器的默认浏览器打开；点击 `.md` / `[[笔记名]]` 链接在右侧打开面板；面板顶栏右侧有 `‹` 后退 / `›` 前进 / `×` 关闭三个可点按钮，键盘 `[` / `]` 后退前进、`Esc` 关闭（输入框为空时）
- **斜杠命令**（输入以 `/` 开头时，输入框上边框之上浮出候选：候选开着时 `↑`/`↓` 选、`Tab` 补全高亮那条、`Esc` 收起，候选关了才轮到 `↑`/`↓` 翻输入历史；`/land ` 之后浮的是可用 host，命令与说明就是从本段抽的）：
  - `/clear` — 清空当前工作区对话（旧历史归档到 `~/.rumi/history/archive/`，不删除）
  - `/compact [N|N%]` — 手动压缩上下文：较早的对话压成一条结构化摘要，默认保留最近 10 轮原文（可传轮数 `/compact 5` 或百分比 `/compact 20%`；保留段里 >2000 字的工具结果折成头部）；旧历史先归档，同一会话接着聊；只手动触发
  - `/copy [n|all]` — 复制上一条 rumi 回复（`/copy <n>` 倒数第 n 条、`/copy all` 整段对话）到系统剪贴板，粘出去是原始 Markdown
  - `/lesson <一句话>` — 追加经验到 `~/.rumi/lessons.md`（重启后自动注入末尾 40 条）
  - `/update` — 后台拉主线、编 release 并原子替换二进制
  - `/restart` — 原地 `exec` 重启当前二进制（不断 `tmux` / SSH）
  - `/land <host> [--port <端口>]` — 退出当前 TUI 并落到 `<host>` 上的常驻会话（跟 `rumi land` 同一套参数；端口不写就听 ssh 配置）；不带参数就列出可用 host（`~/.ssh/config` 的 Host 别名与 `RUMI_ATTACH`，跟 `rumi land` 空参、候选列表同一份）；正在生成时会先拦一句，等这轮跑完再敲
  - `/session` — 显示当前会话 ID（同工作区可并排多个会话：各 tmux 会话各自一个，也可用 `RUMI_SESSION=<名>` 指定；新会话会自动带出工作区旧历史做底），供 `rumi send` 使用
  - `/help`（`/?`）— 显示本速览
- **退出 / 停止**：`Ctrl+C` 运行中立即停止本轮，空闲时 2 秒内连按两次退出；输入为空且空闲时 `Ctrl+D` 直接退出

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

`send` 只投递到同机、同一用户下在线的 TUI。忙时消息排队，当前轮结束后再开新一轮；成功仅表示已入队。队列在内存中，关闭 TUI 不保留未执行的消息；目标离线会报错，不偷偷启动新会话。会话 ID 基于工作目录，同一工作目录只能有一个在线 TUI。

由 cron 调用时请使用 `rumi` 的绝对路径；需要 UI 关闭后仍能执行时，用 `run --headless`，不是 `send`。Rumi 不创建定时任务，也不自动重发确认不明的投递。

环境变量 / `~/.rumi/llm.json`（地址默认走本机 magpie；模型不配就拉网关 `/models` 取第一个并回填 `llm.json`）：
```bash
export MAGPIE_BASE_URL="http://127.0.0.1:3425/v1"   # 默认
export MAGPIE_MODEL="..."                          # 不配就拉 {base_url}/models 取第一个 id 并回填 llm.json
export MAGPIE_API_KEY="..."
```

预算旋钮同走 `llm.json` 或环境变量：`max_turns` / `RUMI_MAX_TURNS`（最多轮次，默认 128）、`max_tokens` / `RUMI_MAX_TOKENS`（单次回复输出上限）、`params`（对象，原样透传网关，如 `{"reasoning_effort":"low"}`）。

- **MCP 懒加载**：在 `~/.rumi/mcp.json`（或 `RUMI_MCP_CONFIG`）配置外部执行器；网关每次调用重读配置，改完无需重启。
- **双机无缝会话**：Mac / SMC 的 `tmux` 与跨机 `Cmd+V` 贴图桥接脚本见 [`scripts/README.md`](scripts/README.md)。
- **架构与约束**：见 [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) 与 [`AGENTS.md`](AGENTS.md)。
