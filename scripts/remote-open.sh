#!/bin/sh
# 网页链接在「正在看这个会话的设备」上打开（RUMI_REMOTE_OPEN_CMD 的默认钩子，参数是链接 URL）。
# 当前最活跃 tmux client 来自 SSH（SMC 这类远端）时，经免密 SSH 在那台机器上 `open` 该链接并退出 0；
# 客户端就在本机、或 ssh 不成 → 退出非 0，让 rumi 回退到自己开本机浏览器。
# tmux 的 socket 目录由 rumi 定在 ~/.rumi/tmux（不在 /tmp），这里跟着指过去。
TMUX_TMPDIR="${TMUX_TMPDIR:-$HOME/.rumi/tmux}"
export TMUX_TMPDIR
url=$1
[ -n "$url" ] || exit 1
# 判「谁在看」：最近活跃的那个 tmux client 的父进程带 SSH_CLIENT 就是从别的机器 ssh 进来的。
# SMC 可能从 Tailscale 或公网入口进来，来源 IP 动态变化，所以只判「来自 ssh」而不钉 IP。
TMUX_BIN=${RUMI_TMUX:-/opt/homebrew/bin/tmux}
client_pid=$("$TMUX_BIN" list-clients -t "${RUMI_SESSION:-rumi}" -F '#{client_activity} #{client_pid}' 2>/dev/null | sort -rn | head -n1 | awk '{print $2}')
[ -n "$client_pid" ] || exit 1
ssh_env=$(ps eww -p "$client_pid" -o command= 2>/dev/null | tr ' ' '\n' | awk -F= '$1=="SSH_CLIENT"{print $2; exit}')
case "$ssh_env" in
  # 回连目标默认是 SMC 的 Tailscale 地址；换个客户端机子用 RUMI_REMOTE_OPEN_TARGET 覆盖（user@host）。
  # 链接走 stdin 送过去，不在远端命令行里拼串（链接里的 ? & % 不会被二次解释）。
  ?*) printf '%s' "$url" | ssh -o BatchMode=yes -o ConnectTimeout=3 "${RUMI_REMOTE_OPEN_TARGET:-sm0397@100.112.144.127}" 'u=$(cat); open "$u"' ;;
  *) exit 1 ;;
esac
