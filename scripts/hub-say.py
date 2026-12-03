#!/usr/bin/env python3
"""hub-say — 往一台 rumi 的 hub 房间发一条消息，不建任务卡。

默认形态是松散耦合（R-跨设备笔记归属 第五节）：各机 hub 各自跑，要同步信息就
临时 join 对方 hub，往 room 里说一句，说完断开。发的是 say 帧、ask=false，
hub 只把它记进房间历史并广播（src/hub/dispatch.rs 的 say 分支），不走 assign，
所以不会在对端板面新建任务卡、也不占执行位。

发完自动核对一次卡数：前后一致才算「只同步、没打扰」。

用法
  scripts/hub-say.py "文本"                        # 本机 hub 房间
  scripts/hub-say.py 100.112.144.127:8787 "文本"    # 对端；token 默认沿用本机 ~/.rumi/hub.token
  scripts/hub-say.py -f note.md HOST:PORT           # 正文从文件读
  echo "文本" | scripts/hub-say.py HOST:PORT -      # 正文从 stdin 读
  scripts/hub-say.py --dry-run HOST:PORT "文本"     # 只打印帧，不连不改
  scripts/hub-say.py --ask --yes HOST:PORT "文本"   # 真要建卡才用，见下

--ask 会在对端板面建一张任务卡（对外写，属决策链第 2 条），所以必须同时给
--yes 才执行；默认永远只是房间消息。

非 --silent 时对端 TUI 会闪一行「<名字> 进入 / 离开」，不进 room 历史。
消息会留在对端房间历史里，下次那台 rumi 读上下文会看到。

退出码：0 成功；1 连不上或被 hub 拒；2 参数或 token 有问题。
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
DRAIN = 2.0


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
        return None, None
    launch = info.get("launch") or {}
    host = launch.get("host") or "127.0.0.1"
    if host in ("0.0.0.0", "::", ""):
        host = "127.0.0.1"
    return host, launch.get("port") or 8787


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


def looks_like_target(s):
    """host:port 形态。用来挡住「正文和 target 写反了」这种会发错对象的输入。"""
    head, _, tail = str(s or "").partition(":")
    return bool(head) and tail.isdigit() and not any(c.isspace() for c in str(s))


def task_count(link):
    """只数卡，用来证明 say 没建卡。取不到就返回 None。"""
    link.send({"t": "tasks"})
    for frame in link.drain(DRAIN):
        if frame.get("t") == "tasks":
            return len(frame.get("tasks") or [])
        if frame.get("t") == "err":
            return None
    return None


def main(argv):
    host = port = token_arg = name = text = None
    silent = as_json = dry = ask = yes = False
    positional = []
    i = 0
    while i < len(argv):
        a = argv[i]
        if a == "--silent":
            silent = True
        elif a == "--json":
            as_json = True
        elif a == "--dry-run":
            dry = True
        elif a == "--ask":
            ask = True
        elif a == "--yes":
            yes = True
        elif a in ("-f", "--file"):
            i += 1
            path = argv[i] if i < len(argv) else die("-f 需要一个路径", 2)
            try:
                with open(path, encoding="utf-8") as f:
                    text = f.read()
            except OSError as exc:
                die("读不了 %s — %s" % (path, exc), 2)
        elif a == "--token":
            i += 1
            token_arg = argv[i] if i < len(argv) else die("--token 需要一个值", 2)
        elif a == "--name":
            i += 1
            name = argv[i] if i < len(argv) else die("--name 需要一个值", 2)
        elif a in ("-h", "--help"):
            print(__doc__)
            return 0
        elif a.startswith("-") and a != "-":
            die("不认识的参数：%s" % a, 2)
        else:
            positional.append(a)
        i += 1

    if text is None:
        # 剩下的是「可选 target + 正文」，正文可能是一个 "-"（stdin）
        if positional and positional[-1] == "-":
            text = sys.stdin.read()
            positional = positional[:-1]
        elif positional:
            text = positional[-1]
            positional = positional[:-1]
    elif positional and len(positional) > 1:
        die("给了 -f 就别再给正文", 2)

    if positional and text and looks_like_target(text) and not looks_like_target(positional[0]):
        die("正文看着像 host:port：顺序是 [host:port] 正文，正文在最前会发到本机", 2)

    if not text or not text.strip():
        die("正文是空的", 2)

    if positional:
        target = positional[0]
        host, _, rest = target.partition(":")
        port = int(rest) if rest else 8787
    else:
        host, port = local_hub()
        if not host:
            die("没给目标，也读不到 %s/hub.json" % RUMI, 1)

    if ask and not yes:
        die("--ask 会在对方板面建任务卡（对外写），要真发就再加 --yes", 2)

    frame = {"t": "say", "text": text, "ask": ask, "runner": None, "id": ""}
    if dry:
        print("目标 %s:%s  正文字节 %d  ask=%s" % (host, port, len(text.encode()), ask))
        print(json.dumps(frame, ensure_ascii=False)[:500])
        return 0

    token = read_token(token_arg)
    if not token:
        die("缺 token：给 --token，或把口令放 ~/.rumi/hub.token", 2)

    try:
        link = Link(host, port)
    except OSError as exc:
        die("连不上 %s:%s — %s（端口没开就 nc -z 复核）" % (host, port, exc))
        return 1

    try:
        hello = join(link, name or "hub-say", token, silent)
        if not as_json:
            print("已连上 %s:%s  active_jobs=%s  peers=%s" % (
                host, port, hello.get("active_jobs", "?"),
                ",".join(hello.get("peers") or []) or "-"))
        before = None if ask else task_count(link)

        link.send(frame)
        echo = link.drain(DRAIN)
        ack = next((f for f in echo if f.get("t") in ("err", "job", "msg")), None)
        if ack and ack.get("t") == "err":
            die("hub 拒了：%s" % ack.get("message"))
        if ack and not as_json:
            print("回执 %s  id=%s" % (ack.get("t"), ack.get("id") or ack.get("job_id") or "-"))

        after = None if ask else task_count(link)
        if ask:
            print("已按 --ask 发：对端可能新建了任务卡，去板面核对")
        elif before is not None and after is not None:
            if before == after:
                print("卡数 %d → %d，未建卡（只进房间历史）" % (before, after))
            else:
                print("注意：卡数 %d → %d，这条消息建了卡，去对端板面核对" % (before, after))
        if as_json:
            print(json.dumps({"hub": hello, "echo": echo, "tasks_before": before,
                              "tasks_after": after}, ensure_ascii=False, indent=2))
        return 0
    finally:
        link.close()


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
