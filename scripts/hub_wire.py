"""Standard-library transport for the standalone Hub maintenance scripts."""

import json
import os
import socket
import struct
import sys
import time

RUMI = os.path.expanduser("~/.rumi")
DIAL_WAIT = 6.0


def die(msg, code=1):
    print(msg, file=sys.stderr)
    sys.exit(code)


def local_hub():
    """Return the local Hub address and its launch metadata."""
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
    """Hub frames: little-endian 4-byte length followed by JSON."""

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
