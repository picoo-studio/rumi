# 双机无缝会话与跨设备能力

常驻会话、跨设备剪贴板、链接远端打开全部进了 `rumi` 二进制，不再靠 wrapper / `~/.rumi/bin` 钩子脚本：
- 裸 `rumi` 的交互启动会 `exec` 进 tmux 会话（`tmux new-session -A -s $RUMI_SESSION`，socket 目录固定 `~/.rumi/tmux`，
  启动前清掉连不上的空壳 socket），外层终端标题写成 `rumi (<机器名>)`；
- 另一台机器用 `rumi land <host>` 经 ssh 落到那台机器上的会话（端口走 ssh 配置，要临时盖掉才 `--port`），
  或者在它的 `~/.zshrc` 里写一行 `export RUMI_ATTACH=<user@host>`（更新不会覆盖配置，比 wrapper 稳）：
  以后裸 `rumi` 就直走 ssh 去落会话；
- 两端 `RUMI_SESSION` 同名（Mac `~/.zshrc` 里 `export RUMI_SESSION=rumi`），历史与收件箱 session key 才对得上；
- **贴图（`src/tui/clipboard.rs`）**：粘贴时若最活跃 tmux client 来自 SSH，就一次性 ssh 到那台机器、用内置 JXA 读
  `NSPasteboard` 拿 PNG（约 0.2~0.4s；无外部脚本），存本机 `~/.rumi/cache/clipboard/` 后回填输入框。
  对端机器按 **Cmd+V**（`rumi land` 进程自己盯 `Cmd+V` 并给对端 tmux 发 `C-v`，一次性 ssh）或 **Ctrl+V** 都行。
- **链接远端打开（`src/tui/links.rs`）**：点网页链接时若最活跃 tmux client 来自 SSH，就一次性 ssh 过去 `open <URL>`；
  否则回退本机浏览器。
- 回连目标不配置：取活跃 client 的 `SSH_CLIENT` 来源地址，在 `~/.ssh/config` 里找同 `HostName` 的 `Host` 别名照它回连（与 `rumi land` 同一份候选）；找不到别名就退回本机做法。

> 之所以搬进二进制：wrapper 放在 `~/.local/bin/rumi`，`rumi update` 一装 launcher 就把它覆盖掉，多端立刻连不上。

`scripts/` 只剩没法进内核的终端配置：

| 文件 | 部署到 | 作用 |
| --- | --- | --- |
| `tmux.conf` | Mac `~/.tmux.conf` | 启用鼠标、真彩、`allow-passthrough`、`set-titles off` |
| `gate.sh` | 不用部署（在仓库里跑） | 一轮改动的验收入口：`cargo test` 全过 + `cargo clippy --all-targets` 的 warning 不超基线（预置 14，`CLIPPY_MAX_WARN` 可盖） |
