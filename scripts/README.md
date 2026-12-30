# 双机无缝会话与跨设备剪贴板脚本

常驻会话已经由 `rumi` 二进制自己托管，不再靠这里的 wrapper 脚本：
- 裸 `rumi` 的交互启动会 `exec` 进 tmux 会话（`tmux new-session -A -s $RUMI_SESSION`，socket 目录固定 `~/.rumi/tmux`，
  启动前清掉连不上的空壳 socket），外层终端标题写成 `rumi (<机器名>)`；
- 另一台机器用 `rumi attach <user@host>` 经 ssh 把那台机器上的会话接过来，或者在它的 `~/.zshrc` 里写一行
  `export RUMI_ATTACH=<user@host>`（更新不会覆盖配置，比 wrapper 稳）：以后裸 `rumi` 就直走 ssh 去接会话；
- 两端 `RUMI_SESSION` 同名（Mac `~/.zshrc` 里 `export RUMI_SESSION=rumi`），历史与收件箱 session key 才对得上。

> 之所以搬进二进制：wrapper 放在 `~/.local/bin/rumi`，`rumi update` 一装 launcher 就把它覆盖掉，多端立刻连不上。

剩下的是没法进二进制（或该留给系统）的胶水：

| 文件 | 部署到 | 作用 |
| --- | --- | --- |
| `tmux.conf` | Mac `~/.tmux.conf` | 启用鼠标、真彩、`allow-passthrough`、`set-titles off` |
| `remote-clipboard-png.sh` | Mac `~/.rumi/bin/remote-clipboard-png.sh` | `RUMI_CLIPBOARD_PNG_CMD` 的默认钩子（rumi 启动时若没设就自动指过去）：当前活跃 tmux client 来自 SMC 时，经 SSH 读 SMC 剪贴板 PNG |
| `remote-open.sh` | Mac `~/.rumi/bin/remote-open.sh` | `RUMI_REMOTE_OPEN_CMD` 的默认钩子（点链接时按需发现，装了就用）：当前活跃 tmux client 来自 SSH 时，经免密 SSH 在那台机器上 `open` 链接；本机看会话就退出非 0，回退本机浏览器 |
| `cmd-v-bridge.py` | SMC `~/.rumi/bin/cmd-v-bridge.py` | 前台是终端且剪贴板只有图片时，按 `Cmd+V` 向 Mac 的 tmux 注入 `C-v`（先设 `TMUX_TMPDIR=$HOME/.rumi/tmux` 才找得到 Mac 的 tmux socket） |

> `cmd-v-bridge.py` 要在 SMC 侧常驻，否则按 Cmd+V 没有反应。用 launchd（`local.rumi.cmd-v-bridge`，`KeepAlive`）拉起 `~/.rumi/bin/cmd-v-bridge.py`，别靠 wrapper（`rumi` 入口已经是二进制，wrapper 会被覆盖）；`python3 -m py_compile` 过一遍后再 `launchctl bootstrap gui/$(id -u)`。
>
> 改完脚本后按 `chmod +x` 赋权即可；`rumi update` 只换二进制，不会再碰这些钩子脚本。
