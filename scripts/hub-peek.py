#!/usr/bin/env python3
"""hub-peek — 只读探视一台 rumi 的 hub：活跃 job、任务卡、定时任务。

默认形态是松散耦合（R-跨设备笔记归属 第五节）：各机 hub 各自跑，需要时临时
join 对方 hub 看一眼，读完立刻断开。本脚本只发 join / tasks / crons 三种只读
请求，不派任务、不改状态、不写任何一方的数据。

用法
  scripts/hub-peek.py                          # 本机 hub（读 ~/.rumi/hub.json）
  scripts/hub-peek.py 100.83.197.97:8787       # 对端 Mac；token 默认沿用本机 ~/.rumi/hub.token
  scripts/hub-peek.py --silent HOST:PORT       # 只探活：回 ok 即通，但拿不到列表
  scripts/hub-peek.py --status inflight,paused # 只列这些状态
  scripts/hub-peek.py --json                   # 原始帧
  scripts/hub-peek.py --name mac-peek          # join 用的名字，默认 hub-peek

非 --silent 时对端 TUI 会闪一行「<名字> 进入 / 离开」，不进 room 历史。
名字被占用时自动加 pid 后缀重试一次。探活用 nc -z 更快；这个脚本是为了取内容。

退出码：0 成功；1 连不上或被 hub 拒；2 缺 token。
"""

import json
import os
import socket
import struct
import sys
import time

HOME = os.path.expanduser("~")
RUMI = os.path.join(HOME, ".rumi")
DIAL_WAIT = 6.0
DRAIN = 3.0


def die(msg, code=1):
    print(msg, file=sys.stderr)
    sys.exit(code)


def local_hub():
    """~/.rumi/hub.json 里记录着本机 hub 的 pid 与 launch 参数。"""
    path = os.path.join(RUMI, "hub.json")
    try:
        with open(path) as f:
            info = json.load(f)
    except OSError:
        return None, None, None
    launch = info.get("launch") or {}
    host = launch.get("host") or "127.0.0.1"
    if host in ("0.0.0.0", "::", ""):
        host = "127.0.0.1"
    return host, launch.get("port") or 8787, info


def read_token(explicit):
    if explicit:
        return explicit
    path = os.path.join(RUMI, "hub.token")
    try:
        with open(path) as f:
            tok = f.read().strip()
    except OSError:
        return None
    return tok or None


class Link:
    """hub 的帧格式：4 字节小端长度 + JSON。"""

    def __init__(self, host, port):
        self.sock = socket.create_connection((host, port), timeout=DIAL_WAIT)
        self.sock.settimeout(1.0)
        self.buf = b""

    def send(self, obj):
        body = json.dumps(obj, ensure_ascii=False).encode()
        self.sock.sendall(struct.pack("<I", len(body)) + body)

    def recv(self):
        while len(self.buf) < 4:
            chunk = self.sock.recv(4096)
            if not chunk:
                return None
            self.buf += chunk
        n = struct.unpack("<I", self.buf[:4])[0]
        while len(self.buf) < 4 + n:
            chunk = self.sock.recv(65536)
            if not chunk:
                return None
            self.buf += chunk
        body, self.buf = self.buf[4:4 + n], self.buf[4 + n:]
        return json.loads(body)

    def drain(self, seconds):
        out, end = [], time.time() + seconds
        while time.time() < end:
            try:
                frame = self.recv()
            except socket.timeout:
                continue
            if frame is None:
                break
            out.append(frame)
        return out

    def close(self):
        try:
            self.sock.close()
        except OSError:
            pass


def join(link, name, token, silent):
    def attempt(handle):
        link.send({
            "t": "join",
            "name": handle,
            "token": token,
            "agent": False,
            "editor": False,
            "silent": silent,
            "device": "",
        })
        return link.recv()

    frame = attempt(name)
    if frame is None:
        die("join 后连接就断了", 1)
    if frame.get("t") == "err" and "占用" in str(frame.get("message")):
        frame = attempt("%s-%d" % (name[:18], os.getpid() % 10000))
    if frame is None or frame.get("t") != "ok":
        message = frame.get("message") if frame else "无回执"
        die("join 被拒：%s（token 不对或没开 hub）" % message, 1)
    return frame


def bar(goal, width=72):
    line = " ".join(str(goal or "").split())
    return line[:width]


def show(info, tasks, crons, statuses):
    launch = info or {}
    # hub.json 只记本机 hub；探对端时没有 pid，不硬编一行问号
    if launch.get("pid"):
        print("hub  pid=%s  build=%s" % (launch.get("pid"), launch.get("build", "?")))
    if tasks is not None:
        rows = [t for t in tasks if not statuses or t.get("status") in statuses]
        counts = {}
        for t in tasks:
            counts[t.get("status", "?")] = counts.get(t.get("status", "?"), 0) + 1
        print("任务 %d 张：%s" % (len(tasks), "  ".join(
            "%s=%d" % (k, counts[k]) for k in sorted(counts, key=lambda s: (-counts[s], s)))))
        for t in sorted(rows, key=lambda t: (t.get("status", ""), -int(t.get("updated_ms") or 0))):
            print("  %-16s %-10s %-22s %s" % (
                t.get("id"), t.get("status"), str(t.get("runner") or "-")[:22], bar(t.get("goal") or t.get("title"))))
    if crons is not None:
        print("定时 %d 条" % len(crons))
        for c in crons:
            next_run = c.get("next_run") or 0
            when = time.strftime("%m-%d %H:%M", time.localtime(next_run / 1000)) if next_run > 0 else "未排期"
            print("  %-30s %-14s %-12s enabled=%-5s next=%s" % (
                str(c.get("name") or c.get("id"))[:30], str(c.get("human") or c.get("expr"))[:14],
                str(c.get("machine") or "-")[:12], c.get("enabled"), when))


def main(argv):
    host = port = token_arg = name = None
    silent = as_json = False
    statuses, positional = [], []
    i = 0
    while i < len(argv):
        a = argv[i]
        if a == "--silent":
            silent = True
        elif a == "--json":
            as_json = True
        elif a == "--token":
            i += 1
            token_arg = argv[i] if i < len(argv) else die("--token 需要一个值", 2)
        elif a == "--name":
            i += 1
            name = argv[i] if i < len(argv) else die("--name 需要一个值", 2)
        elif a == "--status":
            i += 1
            statuses = [s.strip() for s in (argv[i] if i < len(argv) else "").split(",") if s.strip()]
        elif a in ("-h", "--help"):
            print(__doc__)
            return 0
        elif a.startswith("-"):
            die("不认识的参数：%s" % a, 2)
        else:
            positional.append(a)
        i += 1

    info = None
    if positional:
        target = positional[0]
        host, _, rest = target.partition(":")
        port = int(rest) if rest else 8787
    else:
        host, port, info = local_hub()
        if not host:
            die("没有参数，也读不到 %s/hub.json" % RUMI, 1)
            return 1

    token = read_token(token_arg)
    if not token:
        die("缺 token：给 --token，或把口令放 ~/.rumi/hub.token", 2)

    try:
        link = Link(host, port)
    except OSError as exc:
        die("连不上 %s:%s — %s（端口没开就 nc -z 复核）" % (host, port, exc), 1)
        return 1

    try:
        hello = join(link, name or "hub-peek", token, silent)
        if info is None:
            info = {}
        if not as_json:
            # devices 是整行状态（含 sha、进程、仓库），只取名字，别的另存 --json
            names = [str(d.get("device") or d.get("name") or "?") for d in (hello.get("devices") or [])]
            print("已连上 %s:%s  active_jobs=%s  peers=%s  devices=%s" % (
                host, port, hello.get("active_jobs", "?"),
                ",".join(hello.get("peers") or []) or "-", ",".join(names) or "-"))
        if silent:
            print("（--silent 只探活：隐身上线，hub 不给列表）")
            return 0

        link.send({"t": "tasks"})
        link.send({"t": "crons"})
        tasks = crons = None
        notes = []
        for frame in link.drain(DRAIN):
            kind = frame.get("t")
            if kind == "tasks":
                tasks = frame.get("tasks") or []
            elif kind == "crons":
                crons = frame.get("crons") or []
            elif kind == "err":
                notes.append("hub 拒了：%s" % frame.get("message"))
        for note in notes:
            print(note, file=sys.stderr)
        if as_json:
            print(json.dumps({"hub": hello, "tasks": tasks, "crons": crons},
                             ensure_ascii=False, indent=2))
        else:
            show(info, tasks, crons, statuses)
        if tasks is None and crons is None:
            die("连上了但没取到列表（hub 版本太旧或连接被踢）", 1)
        return 0
    finally:
        link.close()


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
