#!/usr/bin/env python3
"""note-sync-check — 逐篇比对两端 ~/.rumi/notes 下的笔记是否真的一致。

默认比 `R-*.md`：规则集是两台机器各自读的活文件，谁改了一边另一边不知道，
两个月后才发现 11 篇双向漂移（P-跨设备R规则漂移）。这个脚本只做一件事——
按文件名逐篇比 sha256，不一致就列出来，退出码非 0，让定时任务有东西可报。

只读：只在两边算哈希、读 mtime，不写、不推、不覆盖任何一边的笔记。
合并仍走人看 hunk（R-跨设备 §4：默认松散耦合，探视即临时）。

用法
  scripts/note-sync-check.py                       # 对端取 runtime/config/peer.json
  scripts/note-sync-check.py -p mac                # -p 名字：peer.json 的键
  scripts/note-sync-check.py --peer user@host      # 直接给 ssh 目标
  scripts/note-sync-check.py --all                 # 比全部 *.md（含 P-、Archive-）
  scripts/note-sync-check.py --json                # 给机器读

对端配置（任一即可，优先级从高到低）
  --peer user@host    命令行
  RUMI_PEER=user@host 环境变量
  ~/.rumi/runtime/config/peer.json   形如 {"mac": "user@host"}，兼容旧根层 peer.json

退出码：0 逐篇一致；1 有漂移；2 连不上对端或参数有问题。
"""

import hashlib
import json
import os
import subprocess
import sys

HOME = os.path.expanduser("~")
NOTES = os.path.join(HOME, ".rumi", "notes")
PEER_FILE = os.path.join(HOME, ".rumi", "runtime", "config", "peer.json")
LEGACY_PEER_FILE = os.path.join(HOME, ".rumi", "peer.json")
SSH_TIMEOUT = 12


def die(msg, code=2):
    print(msg, file=sys.stderr)
    sys.exit(code)


def peer_from_file(key):
    for path in (PEER_FILE, LEGACY_PEER_FILE):
        try:
            with open(path) as f:
                table = json.load(f)
            break
        except FileNotFoundError:
            continue
        except OSError as error:
            die("无法读取 %s：%s" % (path, error))
        except ValueError:
            die("%s 不是合法 JSON" % path)
    else:
        return None
    if isinstance(table, str):
        return table
    if key:
        return table.get(key)
    for k in ("default", "peer", "smc"):
        if table.get(k):
            return table[k]
    return None


def resolve_peer(args):
    if "--peer" in args:
        i = args.index("--peer")
        if i + 1 >= len(args):
            die("--peer 后面要跟 user@host")
        return args[i + 1]
    key = None
    if "-p" in args:
        i = args.index("-p")
        if i + 1 >= len(args):
            die("-p 后面要跟 peer.json 里的键名")
        key = args[i + 1]
    env = os.environ.get("RUMI_PEER")
    if env:
        return env
    found = peer_from_file(key)
    if not found:
        die("没有对端地址：给 --peer user@host，或写 %s" % PEER_FILE)
    return found


def local_notes(glob):
    """{文件名: (sha256, mtime, size)}"""
    out = {}
    try:
        names = os.listdir(NOTES)
    except OSError:
        die("本机没有 %s" % NOTES)
    for name in names:
        if not name.endswith(".md") or not name.startswith(glob):
            continue
        path = os.path.join(NOTES, name)
        if not os.path.isfile(path):
            continue
        h = hashlib.sha256()
        with open(path, "rb") as f:
            for chunk in iter(lambda: f.read(65536), b""):
                h.update(chunk)
        st = os.stat(path)
        out[name] = (h.hexdigest(), int(st.st_mtime), st.st_size)
    return out


def remote_notes(peer, glob):
    # 一次 ssh 往返拿齐：哈希、mtime、大小、文件名（文件名可能带空格，放最后）
    script = (
        'cd "$HOME/.rumi/notes" 2>/dev/null || exit 3; '
        'for f in ' + glob + '*.md; do [ -e "$f" ] || continue; '
        'printf "%s %s %s %s\\n" '
        '"$(shasum -a 256 -- "$f" | cut -c1-64)" '
        '"$(stat -f %m -- "$f")" "$(stat -f %z -- "$f")" "$f"; done'
    )
    try:
        proc = subprocess.run(
            ["ssh", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=no",
             "-o", "ConnectTimeout=%d" % SSH_TIMEOUT, peer, script],
            capture_output=True, text=True, timeout=SSH_TIMEOUT + 20,
        )
    except subprocess.TimeoutExpired:
        die("ssh %s 超时（%ds）" % (peer, SSH_TIMEOUT))
    if proc.returncode == 3:
        die("对端 %s 上没有 ~/.rumi/notes" % peer)
    if proc.returncode != 0:
        die("ssh %s 失败：%s" % (peer, (proc.stderr or "").strip()[:200]))
    out = {}
    for line in proc.stdout.splitlines():
        parts = line.split(" ", 3)
        if len(parts) != 4 or len(parts[0]) != 64:
            continue
        sha, mtime, size, name = parts
        out[name] = (sha, int(mtime), int(size))
    return out


def fmt(ts):
    return __import__("time").strftime("%m-%d %H:%M", __import__("time").localtime(ts))


def main(argv):
    as_json = "--json" in argv
    every = "--all" in argv
    glob = "" if every else "R-"
    peer = resolve_peer(argv)

    mine = local_notes(glob)
    theirs = remote_notes(peer, glob)

    names = sorted(set(mine) | set(theirs))
    rows = []
    for name in names:
        a, b = mine.get(name), theirs.get(name)
        if a and b:
            if a[0] == b[0]:
                verdict = "同"
            else:
                newer = "本机新" if a[1] > b[1] else ("对端新" if b[1] > a[1] else "同刻")
                verdict = "漂·" + newer
        elif a:
            verdict = "仅本机"
        else:
            verdict = "仅对端"
        rows.append({
            "name": name, "verdict": verdict,
            "local": None if not a else {"sha": a[0][:8], "mtime": fmt(a[1]), "size": a[2]},
            "peer": None if not b else {"sha": b[0][:8], "mtime": fmt(b[1]), "size": b[2]},
        })

    drift = [r for r in rows if r["verdict"] != "同"]
    if as_json:
        print(json.dumps({"peer": peer, "glob": glob + "*.md", "total": len(rows),
                          "drift": len(drift), "rows": rows}, ensure_ascii=False, indent=2))
        return 1 if drift else 0

    print("对端 %s  比 %s*.md  共 %d 篇，一致 %d，漂移 %d" % (
        peer, glob, len(rows), len(rows) - len(drift), len(drift)))
    if not drift:
        return 0
    print("")
    print("篇 | 判读 | 本机 | 对端")
    print("---|---|---|---")
    for r in drift:
        def cell(side):
            if not side:
                return "—"
            return "%s %s %dB" % (side["mtime"], side["sha"], side["size"])
        print("%s | %s | %s | %s" % (r["name"], r["verdict"], cell(r["local"]), cell(r["peer"])))
    print("")
    print("只报不改：合并按 R-跨设备 §6 走人看 hunk，别整篇覆盖。")
    return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))