#!/bin/sh
# 当 tmux 当前最活跃客户端来自 SMC（SSH）时，经免密 SSH 读取 SMC 剪贴板里的 PNG 字节输出到 stdout。
# SMC 可能从两条路进来：Tailscale（100.112.144.127）或直连公网入口 wt.picoo.studio:9802（SMC 出口 118.143.234.14）。
client_host=$(/opt/homebrew/bin/tmux display-message -p -t rumi '#{client_activity}' 2>/dev/null >/dev/null && \
  /opt/homebrew/bin/tmux list-clients -t rumi -F '#{client_activity} #{client_pid}' 2>/dev/null | sort -rn | head -n1 | awk '{print $2}')
[ -n "$client_host" ] || exit 1
ssh_env=$(ps eww -p "$client_host" -o command= 2>/dev/null | tr ' ' '\n' | awk -F= '$1=="SSH_CLIENT"{print $2; exit}')
case "$ssh_env" in
  100.112.144.127*|118.143.234.14*)
    exec ssh -o BatchMode=yes -o ConnectTimeout=3 sm0397@100.112.144.127 \
      'osascript -e "the clipboard as «class PNGf»" 2>/dev/null | sed "s/^«data PNGf//;s/»$//" | xxd -r -p'
    ;;
  *)
    exit 1
    ;;
esac
