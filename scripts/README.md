# 双机无缝会话与跨设备胶水

常驻会话、跨设备剪贴板都进了 `rumi` 二进制，不再靠这里的 wrapper / 钩子脚本：
- 裸 `rumi` 的交互启动会 `exec` 进 tmux 会话（`tmux new-session -A -s $RUMI_SESSION`，socket 目录固定 `~/.rumi/tmux`，
  启动前清掉连不上的空壳 socket），外层终端标题写成 `rumi (<机器名>)`；
- 另一台机器用 `rumi attach <user@host>` 经 ssh 把那台机器上的会话接过来，或者在它的 `~/.zshrc` 里写一行
  `export RUMI_ATTACH=<user@host>`（更新不会覆盖配置，比 wrapper 稳）：以后裸 `rumi` 就直走 ssh 去接会话；
- 两端 `RUMI_SESSION` 同名（Mac `~/.zshrc` 里 `export RUMI_SESSION=rumi`），历史与收件箱 session key 才对得上；
- **贴图（`src/tui/clipboard.rs`）**：粘贴时若最活跃 tmux client 来自 SSH，就一次性 ssh 到那台机器、用内置 JXA 读
  `NSPasteboard` 拿 PNG（约 0.2~0.4s；无常驻监听、无外部脚本），存本机 `~/.rumi/cache/clipboard/` 后回填输入框。
  对端机器按 **Cmd+V**（`rumi attach` 进程自己盯 `Cmd+V` 并给对端 tmux 发 `C-v`，一次性 ssh）或 **Ctrl+V** 都行。
  回连目标默认 `sm0397@100.112.144.127`，换机器用 `RUMI_REMOTE_TARGET=user@host`。

> 之所以搬进二进制：wrapper 放在 `~/.local/bin/rumi`，`rumi update` 一装 launcher 就把它覆盖掉，多端立刻连不上。

剩下的是没法进二进制（或该留给系统）的胶水：

| 文件 | 部署到 | 作用 |
| --- | --- | --- |
| `tmux.conf` | Mac `~/.tmux.conf` | 启用鼠标、真彩、`allow-passthrough`、`set-titles off` |
| `remote-open.sh` | Mac `~/.rumi/bin/remote-open.sh` | `RUMI_REMOTE_OPEN_CMD` 的默认钩子（点链接时按需发现，装了就用）：当前活跃 tmux client 来自 SSH 时，经免密 SSH 在那台机器上 `open` 链接；本机看会话就退出非 0，回退本机浏览器 |

> 改完脚本后按 `chmod +x` 赋权即可；`rumi update` 只换二进制，不会再碰这些钩子脚本。
