# 双机无缝会话与跨设备剪贴板脚本

这些脚本不在 `rumi` 二进制内运行，用于在不侵入内核的前提下实现：
- Mac / SMC 任意一台机器敲 `rumi` 都进同一个常驻 `tmux` 会话；
- 保留外层终端标题 `rumi (mac)` / `rumi (smc)`；
- 在 SMC 上按 `Cmd+V` 贴截图时自动拉取 SMC 剪贴板 PNG 到 Mac。

## 部署位置

| 文件 | 部署到 | 作用 |
| --- | --- | --- |
| `tmux.conf` | Mac `~/.tmux.conf` | 启用鼠标、真彩、`allow-passthrough`、`set-titles off` |
| `rumi-wrapper-mac.sh` | Mac `~/.local/bin/rumi` | 无参数交互启动时 `tmux new-session -A -s rumi` 并设 `RUMI_CLIPBOARD_PNG_CMD` |
| `remote-clipboard-png.sh` | Mac `~/.rumi/bin/remote-clipboard-png.sh` | 若当前活跃 `tmux` client 来自 SMC，经 SSH 读取 SMC 剪贴板 PNG |
| `rumi-wrapper-smc.sh` | SMC `~/.local/bin/rumi` | 启动 `cmd-v-bridge.py` 并经 SSH attach Mac 的 `rumi` 会话 |
| `cmd-v-bridge.py` | SMC `~/.rumi/bin/cmd-v-bridge.py` | 前台是终端且剪贴板只有图片时，按 `Cmd+V` 向 Mac `tmux` 注入 `C-v` |

> 改完脚本后按 `chmod +x` 赋权即可；`rumi update` 只替换 `target/release/rumi`，不会覆盖这些入口脚本。
