#!/usr/bin/env python3
"""MCP 三层判：网络 → 配置 → tools/list，前一层没过，后一层结论不算数。

判据照 R-外部通道准入 §1：先只测连通；配置看 ~/.rumi/mcp.json 与 hub 的
mcp-configs.json[<device>]（值是 JSON 内容，不是路径）；工具名以 tools/list 实测为准。
本脚本只读，不改配置、不重启任何东西——改完配置要重连客户端/新 job 才生效。

用法：
  scripts/mcp-probe.py                     # 逐层核 mcp.json 里全部 server（device=mac）
  scripts/mcp-probe.py dingtalk-ai-table   # 只核一个
  scripts/mcp-probe.py --device smc        # 换设备看 hub 下发的那份配置
  scripts/mcp-probe.py --json
退出码：0 全部三层过；1 有 server 在某层断；2 用法错。
"""
from __future__ import annotations

import argparse
import json
import os
import select
import subprocess
import sys
import time
import urllib.error
import urllib.request

HOME = os.path.expanduser("~")
MCP = os.path.join(HOME, ".rumi", "mcp.json")
MCP_CONFIGS = os.path.join(HOME, ".rumi", "mcp-configs.json")
LIST_TOOLS_TIMEOUT_MS = 1200
HTTP_HEADERS = {"Content-Type": "application/json", "Accept": "application/json, text/event-stream"}
INIT_PARAMS = {"protocolVersion": "2025-03-26", "capabilities": {},
               "clientInfo": {"name": "rumi-mcp-probe", "version": "1"}}


def load_json(path: str):
    with open(path, encoding="utf-8") as fh:
        return json.load(fh)


def device_servers(device: str, path: str = MCP_CONFIGS) -> dict:
    """hub 按设备下发的那份配置；值是 JSON 内容字符串。"""
    try:
        raw = load_json(path).get(device)
    except (OSError, ValueError):
        return {}
    if isinstance(raw, str):
        try:
            raw = json.loads(raw)
        except ValueError:
            return {}
    return (raw or {}).get("mcpServers") or {}


def transport(spec: dict) -> str:
    if spec.get("url"):
        return "http"
    if spec.get("command"):
        return "stdio"
    return "unknown"


def merged_headers(spec: dict) -> dict[str, str]:
    headers = dict(HTTP_HEADERS)
    extra = spec.get("headers")
    if isinstance(extra, dict):
        for key, value in extra.items():
            if isinstance(key, str) and isinstance(value, str) and key.strip():
                headers[key] = value
    return headers


def http_call(url: str, payload: dict, timeout: float, headers: dict[str, str]) -> dict:
    body = json.dumps(payload).encode()
    req = urllib.request.Request(url, data=body, headers=headers)
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        text = resp.read().decode("utf-8", "replace")
        ctype = resp.headers.get("content-type", "")
    if "text/event-stream" in ctype or text.lstrip().startswith("event:"):
        for line in text.split("\n"):
            line = line.strip()
            if line.startswith("data:"):
                chunk = line[5:].strip()
                if chunk:
                    return json.loads(chunk)
        raise ValueError("SSE 响应里没有 data 行")
    return json.loads(text)


def stdio_call(command: str, args: list[str], timeout: float) -> dict:
    proc = subprocess.Popen([command, *args], stdin=subprocess.PIPE,
                            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                            text=True, bufsize=1)
    try:
        def send(obj: dict) -> None:
            proc.stdin.write(json.dumps(obj) + "\n")
            proc.stdin.flush()

        def recv(want_id: int, deadline: float) -> dict:
            while True:
                remain = deadline - time.time()
                if remain <= 0:
                    raise TimeoutError(f"等 id={want_id} 超时")
                ready, _, _ = select.select([proc.stdout], [], [], remain)
                if not ready:
                    raise TimeoutError(f"等 id={want_id} 超时")
                line = proc.stdout.readline()
                if not line:
                    raise EOFError("stdout 关了")
                line = line.strip()
                if not line:
                    continue
                try:
                    msg = json.loads(line)
                except ValueError:
                    continue
                if msg.get("id") == want_id:
                    return msg

        send({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": INIT_PARAMS})
        recv(1, time.time() + timeout)
        send({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}})
        send({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}})
        return recv(2, time.time() + timeout)
    finally:
        proc.kill()
        try:
            proc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            pass


def probe(name: str, spec: dict, device_servers_map: dict, timeout: float, local_spec: dict) -> dict:
    out = {"server": name, "transport": transport(spec), "layers": []}
    kind = out["transport"]

    # 第一层 网络/可执行
    started = time.time()
    if kind == "http":
        headers = merged_headers(spec)
        try:
            http_call(spec["url"], {"jsonrpc": "2.0", "id": 0, "method": "initialize",
                                    "params": INIT_PARAMS}, timeout, headers)
            out["layers"].append({"layer": "network", "ok": True,
                                  "detail": f"HTTP 连通 {int((time.time() - started) * 1000)}ms"})
        except (urllib.error.URLError, urllib.error.HTTPError, TimeoutError, ValueError, OSError) as exc:
            code = getattr(exc, "code", None)
            out["layers"].append({"layer": "network", "ok": False,
                                  "detail": f"HTTP 不通：{type(exc).__name__}{' ' + str(code) if code else ''} {exc}"})
            return out
    elif kind == "stdio":
        command = spec["command"]
        if not (os.path.isfile(command) and os.access(command, os.X_OK)):
            out["layers"].append({"layer": "network", "ok": False,
                                  "detail": f"命令不存在或不可执行：{command}"})
            return out
        out["layers"].append({"layer": "network", "ok": True, "detail": f"命令可执行 {command}"})
    else:
        out["layers"].append({"layer": "network", "ok": False, "detail": "既无 url 也无 command"})
        return out

    # 第二层 配置：本机 mcp.json + hub 按设备下发的那份
    here = name in local_spec
    there = name in device_servers_map
    out["layers"].append({"layer": "config", "ok": here and there,
                          "detail": f"mcp.json {'有' if here else '缺'}｜mcp-configs[{device_servers_map.get('__device__', '?')}] "
                                    f"{'有' if there else '缺'}"})
    if not (here and there):
        return out

    # 第三层 tools/list：以服务端实测为准，名字由 rumi 加 <server>_ 前缀
    started = time.time()
    try:
        if kind == "http":
            resp = http_call(spec["url"], {"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}},
                             max(timeout, LIST_TOOLS_TIMEOUT_MS / 1000), merged_headers(spec))
        else:
            resp = stdio_call(spec["command"], spec.get("args") or [], max(timeout, 1.0))
        tools = [t.get("name") for t in ((resp.get("result") or {}).get("tools") or [])]
        elapsed = int((time.time() - started) * 1000)
        out["layers"].append({"layer": "tools", "ok": bool(tools),
                              "detail": f"tools/list {len(tools)} 个 {elapsed}ms"
                                        + (f"｜例：{', '.join(t for t in tools[:5] if t)}" if tools else "")})
        out["tools"] = [t for t in tools if t]
        whitelist = spec.get("tools") or []
        if whitelist and whitelist != ["*"]:
            missing = [t for t in whitelist if t not in tools]
            if missing:
                out["layers"].append({"layer": "whitelist", "ok": False,
                                      "detail": f"白名单里服务端没有这些名：{', '.join(missing[:5])}"})
    except (urllib.error.URLError, urllib.error.HTTPError, TimeoutError, ValueError, OSError, EOFError) as exc:
        out["layers"].append({"layer": "tools", "ok": False,
                              "detail": f"tools/list 失败：{type(exc).__name__} {exc}"
                                        f"（{LIST_TOOLS_TIMEOUT_MS}ms 是 rig 侧常量，超时即该 server 工具缺席）"})
    return out


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("servers", nargs="*")
    ap.add_argument("--device", default="mac", help="hub 下发配置的设备键（默认 mac）")
    ap.add_argument("--timeout", type=float, default=3.0, help="单层超时秒（默认 3）")
    ap.add_argument("--json", action="store_true")
    ap.add_argument("--mcp", default=MCP, help="换一个 mcp.json（造 fixture 验判据用）")
    ap.add_argument("--mcp-configs", default=MCP_CONFIGS, help="换一个 mcp-configs.json")
    args = ap.parse_args()

    try:
        local = (load_json(args.mcp).get("mcpServers") or {})
    except (OSError, ValueError) as exc:
        print(f"读不到 {args.mcp}: {exc}", file=sys.stderr)
        return 2
    remote = device_servers(args.device, args.mcp_configs)
    remote_probe = dict(remote)
    remote_probe["__device__"] = args.device

    names = args.servers or sorted(set(local) | set(remote))
    results = [probe(name, local.get(name) or remote.get(name) or {}, remote_probe, args.timeout, local)
               for name in names]

    broken = 0
    if args.json:
        print(json.dumps(results, ensure_ascii=False, indent=2))
    else:
        for res in results:
            first_bad = next((l for l in res["layers"] if not l["ok"]), None)
            state = "断在 " + first_bad["layer"] if first_bad else "三层全过"
            if first_bad:
                broken += 1
            print(f"{res['server']}（{res['transport']}）→ {state}")
            for layer in res["layers"]:
                print(f"  {'✓' if layer['ok'] else '✗'} {layer['layer']}: {layer['detail']}")
        print(f"共 {len(results)} 个 server，{broken} 个有断点")
        if results and all(l["ok"] for r in results for l in r["layers"]):
            print("提示：三层全过但会话里没有工具，就改走壳层 initialize → tools/call（curl + JSON-RPC），"
                  "不再改配置；改过配置要重连客户端或起新 job 才生效")
    return 1 if broken else 0


if __name__ == "__main__":
    sys.exit(main())
