#!/usr/bin/env python3
"""在 SMC 的终端里按 Cmd+V 且剪贴板只有图片时，向 Mac 的 tmux 会话 rumi 发送 C-v。"""
import ctypes, re, subprocess, sys, time

TERM_BUNDLES = {
    "com.apple.Terminal",
    "com.googlecode.iterm2",
    "dev.warp.Warp-Stable",
    "com.mitchellh.ghostty",
    "com.github.wez.wezterm",
    "org.alacritty",
    "net.kovidgoyal.kitty",
}
cg = ctypes.CDLL("/System/Library/Frameworks/CoreGraphics.framework/CoreGraphics")
cg.CGEventSourceKeyState.argtypes = [ctypes.c_int32, ctypes.c_uint16]
cg.CGEventSourceKeyState.restype = ctypes.c_bool

def cmd_v_down():
    return (cg.CGEventSourceKeyState(1, 55) or cg.CGEventSourceKeyState(1, 54)) and cg.CGEventSourceKeyState(1, 9)

def frontmost_is_terminal():
    f = subprocess.run(["lsappinfo", "front"], capture_output=True, text=True, timeout=1)
    if f.returncode != 0 or not f.stdout.strip():
        return False
    r = subprocess.run(["lsappinfo", "info", "-only", "bundleid", f.stdout.strip()], capture_output=True, text=True, timeout=1)
    m = re.search(r"=\"([^\"]+)\"", r.stdout)
    return r.returncode == 0 and bool(m) and m.group(1) in TERM_BUNDLES

def clipboard_is_image_only():
    r = subprocess.run(["osascript", "-e", "clipboard info"], capture_output=True, text=True, timeout=2)
    if r.returncode != 0:
        return False
    info = r.stdout
    has_img = ("PNGf" in info) or ("TIFF" in info) or ("JPEG" in info)
    has_txt = ("utf8" in info) or ("ut16" in info) or ("«class string»" in info) or ("string," in info)
    return has_img and not has_txt

# Mac 上的 tmux socket 目录被 rumi 定在 ~/.rumi/tmux（不是 /tmp），ssh 过去的裸命令没带 TMUX_TMPDIR 会找不到 server。
REMOTE_SEND_KEYS = (
    "TMUX_TMPDIR=$HOME/.rumi/tmux /opt/homebrew/bin/tmux send-keys -t rumi C-v"
)


def main():
    was_down = False
    while True:
        down = cmd_v_down()
        if down and not was_down:
            try:
                if frontmost_is_terminal() and clipboard_is_image_only():
                    subprocess.Popen(
                        ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=3",
                         "-p", "9802", "briefguo@wt.picoo.studio", REMOTE_SEND_KEYS],
                        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                    )
            except Exception:
                pass
        was_down = down
        time.sleep(0.08)

if __name__ == "__main__":
    sys.exit(main())
