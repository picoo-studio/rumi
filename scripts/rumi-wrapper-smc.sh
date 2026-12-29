#!/bin/sh
# 无参数交互启动时直连 Mac Studio 上同一个常驻 tmux 会话，实现双机无缝衔接；
# 同时在连接期间启用 Cmd+V 截图桥接，保留本地 Cmd+V 习惯；
# 传参（如 rumi update）或非交互调用时直跑本地 release 二进制。
BIN="$HOME/Documents/GitHub/rumi/target/release/rumi"
if [ "$#" -eq 0 ] && [ -t 0 ] && [ -t 1 ]; then
    printf '\033]0;rumi (smc)\007'
    wpid=""
    if [ -x "$HOME/.rumi/bin/cmd-v-bridge.py" ]; then
        /usr/bin/python3 -B "$HOME/.rumi/bin/cmd-v-bridge.py" >/dev/null 2>&1 &
        wpid=$!
        trap '[ -n "$wpid" ] && kill "$wpid" 2>/dev/null || true' EXIT INT TERM HUP
    fi
    ATTACH='RUMI_CLIPBOARD_PNG_CMD="$HOME/.rumi/bin/remote-clipboard-png.sh" /opt/homebrew/bin/tmux new-session -A -s rumi -c "$HOME" "$HOME/Documents/GitHub/rumi/target/release/rumi"'
    # 直连公网入口：wt.picoo.studio:9802（家门口路由器端口映射到本机 sshd 22）；连不上（ssh 255）才退回 Tailscale
    ssh -t -o ConnectTimeout=5 -p 9802 briefguo@wt.picoo.studio "$ATTACH"; rc=$?
    if [ "$rc" -eq 255 ]; then ssh -t -o ConnectTimeout=5 briefguo@100.83.197.97 "$ATTACH"; rc=$?; fi
    [ -n "$wpid" ] && kill "$wpid" 2>/dev/null || true
    exit $rc
fi
exec "$BIN" "$@"
