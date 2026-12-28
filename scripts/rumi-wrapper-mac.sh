#!/bin/sh
# 无参数交互启动时统一进入常驻 tmux 会话，实现 Mac / SMC 无缝衔接；
# 传参（如 rumi update）、已在 tmux 内、或非交互调用时直跑本地 release 二进制。
BIN="$HOME/Documents/GitHub/rumi/target/release/rumi"
export RUMI_CLIPBOARD_PNG_CMD="$HOME/.rumi/bin/remote-clipboard-png.sh"
if [ "$#" -eq 0 ] && [ -z "$TMUX" ] && [ -t 0 ] && [ -t 1 ] && [ -x /opt/homebrew/bin/tmux ]; then
    printf '\033]0;rumi (mac)\007'
    exec /opt/homebrew/bin/tmux new-session -A -s rumi -c "$HOME" "$BIN"
fi
exec "$BIN" "$@"
