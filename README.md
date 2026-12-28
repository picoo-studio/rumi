# rumi

极简单进程本地 Agent TUI（`ratatui` + `crossterm` + `rig 0.47.2` + `rig-tools` + `rmcp`），直连 OpenAI 兼容网关（`magpie`）。

## 用法速览

- **对话**：`Enter` 发送；`Shift/Alt+Enter` 或 `Ctrl+J` 换行；`↑`/`↓` 历史输入；`PgUp`/`PgDn` 或滚轮翻阅
- **生成中插话**：直接按 `Enter` 平滑调整方向（不中断当前工具，下一轮请求生效）
- **贴图与链接**：`Ctrl/Alt/Super+V` 贴文字或截图；点击对话里的 `.md` / `[[笔记名]]` 链接在右侧打开面板（`Esc` 关闭）
- **斜杠命令**：
  - `/clear` — 清空当前工作区对话与历史
  - `/lesson <一句话>` — 追加经验到 `~/.rumi/lessons.md`（重启后自动注入末尾 40 条）
  - `/update` — 后台拉主线、编 release 并原子替换二进制
  - `/restart` — 原地 `exec` 重启当前二进制（不断 `tmux` / SSH）
  - `/help`（`/?`）— 显示本速览
- **退出 / 停止**：`Ctrl+C` 运行中立即停止本轮，空闲时 2 秒内连按两次退出；输入为空且空闲时 `Ctrl+D` 直接退出

## 运行与配置

```bash
cargo run            # 开发运行
rumi update          # 自更新（拉 origin/main 并原子替换 release）
```

环境变量 / `~/.rumi/llm.json`：
```bash
export MAGPIE_BASE_URL="http://127.0.0.1:3425/v1"
export MAGPIE_MODEL="group/fastest-first"
export MAGPIE_API_KEY="..."
```

- **MCP 懒加载**：在 `~/.rumi/mcp.json`（或 `RUMI_MCP_CONFIG`）配置外部执行器；网关每次调用重读配置，改完无需重启。
- **双机无缝会话**：Mac / SMC 的 `tmux` 与跨机 `Cmd+V` 贴图桥接脚本见 [`scripts/README.md`](scripts/README.md)。
- **架构与约束**：见 [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) 与 [`AGENTS.md`](AGENTS.md)。
