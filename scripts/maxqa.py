#!/usr/bin/env python3
"""maxqa — 把 max-qa-agent 随附的本地 MCP 做成可插拔：一处清单，一条命令开关。

清单（COMPONENTS）是唯一事实来源。enable / disable 只改两处配置：
`~/.rumi/mcp.json` 的 mcpServers，以及 `~/.rumi/mcp-configs.json` 里本机段的
内嵌 JSON（段名默认 mac、永杰，跟 android-mcp 现在的摆法一致）。写盘走临时
文件 + rename，写前整份备份到 `~/.rumi/log/mcp-backup-<时间>/`。

doctor 会真的把每个已启用的 server 拉起来跑 initialize / tools/list，核对
「配置里声明的工具」都在服务端清单里，避免白名单写错名字后静默少工具。
demo 造一份合成 .max_trace，走 import → overview → hotspots，证明接线条条通。

用法
  scripts/maxqa.py status [--probe] [--json]   # 清单状态；--probe 顺带报服务端工具数
  scripts/maxqa.py enable app-trace-mcp        # 打开（可多给几个名字）
  scripts/maxqa.py disable app-execution-mcp   # 关掉
  scripts/maxqa.py doctor                      # 已启用项逐个实跑核对
  scripts/maxqa.py demo [--out FILE]           # 合成 trace 跑通分析链路
  scripts/maxqa.py restart --defer             # 等本机 hub 空闲后重启，让配置生效
  scripts/maxqa.py restart --now               # 立刻重启（会打断正在跑的任务）

config 改完必须重启 hub 才生效：hub 只在启动时读盘，运行期的客户端握手会用内存
整表回写，手改的那段会被无声覆盖。--defer 起一个游离子进程，等 active_jobs 连续
一分钟为 0 再重启，因此不会打断调用它的那个任务。

退出码：0 正常；1 有检查没通过；2 用法或环境问题（找不到仓库、配置解析失败）。
"""

import json
import os
import shutil
import signal
import socket
import struct
import subprocess
import sys
import time
from datetime import datetime

HOME = os.path.expanduser("~")
RUMI = os.path.join(HOME, ".rumi")
LOG_DIR = os.path.join(RUMI, "log")
REPO = os.path.dirname(os.path.dirname(os.path.realpath(__file__)))
MAXQA = os.path.join(RUMI, "runtime", "integrations", "maxqa")


def installed_dir(current, legacy):
    return legacy if not os.path.isdir(current) and os.path.isdir(legacy) else current


TOOLS = os.path.abspath(os.path.expanduser(
    os.environ.get("MAXQA_TOOLS_DIR")
    or installed_dir(os.path.join(MAXQA, "tools"), os.path.join(RUMI, "integrations", "maxqa", "tools"))
))
TRACE_WORKDIR = installed_dir(os.path.join(MAXQA, "app-trace"), os.path.join(RUMI, "app-trace"))
CODE_WORKDIR = installed_dir(os.path.join(MAXQA, "biz-code"), os.path.join(RUMI, "biz-code"))
DEFAULT_SECTIONS = ["mac", "永杰"]

# 每个组件：怎么起、给哪些工具、为什么是这个默认值。
# tools 只列只读项；写设备/装包这类动作要单独放行，属对外写。
COMPONENTS = {
    "android-mcp": {
        "command": os.path.join(TOOLS, "android-mcp", "android-mcp"),
        "args": [],
        "tools": [
            "list_devices", "observe_ui", "get_subtree", "get_node", "search_nodes",
            "get_ancestors", "get_app_info", "get_foreground_app", "is_app_running",
            "is_app_foreground", "take_screenshot",
        ],
        "default": True,
        "workdir": None,
        "why": "只读白名单 11 项；起 Android 前先 occupy_device",
    },
    "app-trace-mcp": {
        "command": os.path.join(TOOLS, "app-trace-mcp", "app-trace-mcp"),
        "args": [TRACE_WORKDIR],
        "tools": [
            "import_trace", "trace_async", "trace_compare", "trace_events",
            "trace_hotspots", "trace_overview", "trace_patterns", "trace_scope",
            "trace_tree", "trace_window",
        ],
        "default": True,
        "workdir": TRACE_WORKDIR,
        "why": "只读分析本地 .max_trace；工作目录放导入副本与索引",
    },
    "app-execution-mcp": {
        "command": os.path.join(TOOLS, "app-execution-mcp", "app-execution-mcp"),
        "args": [],
        "tools": [
            "devices_list", "app_info", "is_installed", "is_running",
            "ui_snapshot_overview", "ui_actionable_elements", "ui_element_details",
            "ui_find", "ui_overlays", "now_element_ui_tree", "now_page_router",
        ],
        "default": False,
        "workdir": None,
        "why": "含 install/uninstall/click 等写设备动作（22 项），属对外写，默认关；旧版已被 android-mcp 替代",
    },
    "business-code-mcp": {
        "command": os.path.join(TOOLS, "business-code-mcp", "business-code-mcp"),
        "args": ["--work-dir", CODE_WORKDIR],
        "tools": [],
        "default": False,
        "workdir": CODE_WORKDIR,
        "why": "必须给绝对 --work-dir，工具集与产出未验；默认关",
    },
}

C_OK = "\033[32m"
C_WARN = "\033[33m"
C_ERR = "\033[31m"
C_DIM = "\033[2m"
C_END = "\033[0m"
if not sys.stdout.isatty():
    C_OK = C_WARN = C_ERR = C_DIM = C_END = ""


def die(msg, code=2):
    print(msg, file=sys.stderr)
    sys.exit(code)


def now_stamp():
    return datetime.now().strftime("%Y%m%d-%H%M%S")


# ---------- 配置读写 ----------

def mcp_json_path():
    return os.path.join(RUMI, "mcp.json")


def mcp_configs_path():
    return os.path.join(RUMI, "mcp-configs.json")


def read_json(path, default):
    try:
        with open(path, "r", encoding="utf-8") as fh:
            return json.load(fh)
    except FileNotFoundError:
        return default
    except json.JSONDecodeError as exc:
        die(f"{path} 不是合法 JSON：{exc}", 2)


def write_json_atomic(path, obj):
    tmp = path + ".maxqa.tmp"
    with open(tmp, "w", encoding="utf-8") as fh:
        json.dump(obj, fh, ensure_ascii=False, indent=2)
        fh.write("\n")
        fh.flush()
        os.fsync(fh.fileno())
    os.chmod(tmp, 0o600)
    os.replace(tmp, path)


def backup_configs():
    dest = os.path.join(LOG_DIR, f"mcp-backup-{now_stamp()}")
    os.makedirs(dest, exist_ok=True)
    for src in (mcp_json_path(), mcp_configs_path()):
        if os.path.exists(src):
            shutil.copy2(src, os.path.join(dest, os.path.basename(src)))
    return dest


def server_spec(name):
    comp = COMPONENTS[name]
    spec = {
        "type": "local",
        "command": comp["command"],
        "args": comp["args"],
        "tools": comp["tools"],
        "note": f"max-qa-agent tools 层；{comp['why']}",
    }
    return spec


def apply_toggle(names, enable, sections=None):
    """把组件名单写进 / 移出两处配置。返回 (变更条数, 备份目录)。"""
    sections = sections or DEFAULT_SECTIONS
    targets = []  # (描述, dict, 取 mcpServers 的函数)

    global_cfg = read_json(mcp_json_path(), {"mcpServers": {}})
    global_cfg.setdefault("mcpServers", {})
    targets.append(("mcp.json", global_cfg, lambda c: c["mcpServers"]))

    per_cfg = read_json(mcp_configs_path(), {})
    for section in sections:
        raw = per_cfg.get(section)
        inner = {}
        if isinstance(raw, str) and raw.strip():
            try:
                inner = json.loads(raw)
            except json.JSONDecodeError as exc:
                die(f"mcp-configs.json 的 {section} 段不是合法 JSON 字符串：{exc}", 2)
        inner.setdefault("mcpServers", {})
        targets.append((f"mcp-configs.json[{section}]", inner, lambda c: c["mcpServers"]))
        per_cfg[section] = inner  # 先占位，稍后回写为字符串

    changed = 0
    for name in names:
        for _label, holder, pick in targets:
            servers = pick(holder)
            if enable:
                servers[name] = server_spec(name)
                changed += 1
            elif name in servers:
                del servers[name]
                changed += 1

    if changed:
        backup = backup_configs()
        write_json_atomic(mcp_json_path(), global_cfg)
        for section in sections:
            per_cfg[section] = json.dumps(per_cfg[section], ensure_ascii=False)
        write_json_atomic(mcp_configs_path(), per_cfg)
    else:
        backup = None

    for name in names:
        comp = COMPONENTS[name]
        if enable and comp.get("workdir"):
            os.makedirs(comp["workdir"], exist_ok=True)
    return changed, backup


def enabled_map(sections=None):
    """返回 {组件名: {位置: 工具数}}，只统计本机段与 mcp.json。"""
    sections = sections or DEFAULT_SECTIONS
    where = {}

    global_cfg = read_json(mcp_json_path(), {})
    for name in global_cfg.get("mcpServers", {}):
        where.setdefault(name, {})["mcp.json"] = len(
            global_cfg["mcpServers"][name].get("tools") or []
        )

    per_cfg = read_json(mcp_configs_path(), {})
    for section in sections:
        raw = per_cfg.get(section)
        if not isinstance(raw, str) or not raw.strip():
            continue
        try:
            inner = json.loads(raw)
        except json.JSONDecodeError:
            continue
        for name, spec in (inner.get("mcpServers") or {}).items():
            where.setdefault(name, {})[section] = len(spec.get("tools") or [])
    return where


# ---------- stdio 探针 ----------

def executable(path):
    return os.path.isfile(path) and os.access(path, os.X_OK)


def probe(command, args, timeout=12.0):
    """拉起来跑 initialize + tools/list，返回 (工具名列表, schema 字节, 错误)。"""
    if not os.path.isfile(command):
        return None, 0, f"找不到可执行文件 {command}"
    if not os.access(command, os.X_OK):
        return None, 0, f"没有可执行位 {command}"
    try:
        proc = subprocess.Popen(
            [command, *args], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
    except OSError as exc:
        return None, 0, f"起不来：{exc}"

    frames = [
        {"jsonrpc": "2.0", "id": 1, "method": "initialize",
         "params": {"protocolVersion": "2024-11-05", "capabilities": {},
                    "clientInfo": {"name": "maxqa-doctor", "version": "0"}}},
        {"jsonrpc": "2.0", "method": "notifications/initialized"},
        {"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}},
    ]
    started = time.time()
    try:
        for frame in frames:
            proc.stdin.write((json.dumps(frame) + "\n").encode())
            proc.stdin.flush()
        tools, schema_bytes = None, 0
        while time.time() - started < timeout:
            line = proc.stdout.readline()
            if not line:
                if proc.poll() is not None:
                    break
                time.sleep(0.05)
                continue
            text = line.decode("utf-8", "replace").strip()
            if not text.startswith("{"):
                continue
            try:
                msg = json.loads(text)
            except json.JSONDecodeError:
                continue
            if msg.get("id") != 2:
                continue
            listed = (msg.get("result") or {}).get("tools") or []
            tools = [t.get("name") for t in listed]
            schema_bytes = len(json.dumps(listed, ensure_ascii=False))
            break
        if tools is None:
            err = (proc.stderr.read(400).decode("utf-8", "replace").strip()
                   if proc.stderr else "")
            return None, 0, f"没拿到 tools/list（{timeout:.0f}s 内）{('：' + err) if err else ''}"
        return tools, schema_bytes, None
    finally:
        try:
            proc.stdin.close()
        except Exception:
            pass
        proc.terminate()
        try:
            proc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            proc.kill()


# ---------- hub 进程信息 ----------

def hub_info():
    meta = read_json(os.path.join(RUMI, "hub.json"), {})
    pid = meta.get("pid")
    info = {"pid": pid, "started": None, "command": None, "port": None, "exe": meta.get("exe")}
    launch = meta.get("launch") or {}
    info["port"] = launch.get("port")
    if pid:
        try:
            started = subprocess.run(["ps", "-o", "lstart=", "-p", str(pid)],
                                     capture_output=True, text=True).stdout.strip()
            info["started"] = started or None
            info["command"] = subprocess.run(["ps", "-o", "args=", "-p", str(pid)],
                                             capture_output=True, text=True).stdout.strip() or None
        except OSError:
            pass
    return info


def config_mtime():
    times = []
    for path in (mcp_json_path(), mcp_configs_path()):
        if os.path.exists(path):
            times.append(os.path.getmtime(path))
    return max(times) if times else 0.0


def hub_started_epoch(pid):
    try:
        out = subprocess.run(["ps", "-o", "lstart=", "-p", str(pid)],
                             capture_output=True, text=True).stdout.strip()
        if not out:
            return None
        return time.mktime(time.strptime(out))
    except (OSError, ValueError):
        return None


# ---------- 子命令 ----------

def cmd_status(args):
    probe_on = "--probe" in args
    as_json = "--json" in args
    where = enabled_map()
    hub = hub_info()
    started = hub_started_epoch(hub["pid"]) if hub["pid"] else None
    cfg_mtime = config_mtime()
    stale = bool(started and cfg_mtime and cfg_mtime > started)

    rows = []
    for name, comp in COMPONENTS.items():
        placed = where.get(name, {})
        enabled = bool(placed)
        row = {
            "name": name,
            "enabled": enabled,
            "default": comp["default"],
            "placed": placed,
            "exe_ok": executable(comp["command"]),
            "tools_declared": len(comp["tools"]),
            "workdir": comp["workdir"],
            "why": comp["why"],
        }
        if probe_on:
            tools, schema_bytes, err = probe(comp["command"], comp["args"])
            row["tools_advertised"] = len(tools) if tools is not None else None
            row["schema_bytes"] = schema_bytes
            row["probe_error"] = err
        rows.append(row)

    if as_json:
        print(json.dumps({"hub": hub, "config_mtime": cfg_mtime, "stale": stale, "tools_dir": TOOLS,
                          "components": rows}, ensure_ascii=False, indent=2))
        return 0

    print(f"仓库 {REPO}")
    print(f"MaxQA 工具目录 {TOOLS}")
    print(f"hub  pid={hub['pid']} 起于 {hub['started'] or '未知'} 端口 {hub['port']}")
    if stale:
        print(f"{C_WARN}配置比 hub 新：改动要重启 hub 才生效（scripts/maxqa.py restart --defer）{C_END}")
    header = f"{'组件':<20}{'状态':<8}{'位置':<26}{'工具':<6}{'二进制':<6}"
    if probe_on:
        header += f"{'服务端':<8}{'schema':<9}"
    print(header)
    for row in rows:
        state = f"{C_OK}开{C_END}" if row["enabled"] else f"{C_DIM}关{C_END}"
        placed = ",".join(row["placed"].keys()) if row["placed"] else "-"
        if len(placed) > 25:
            placed = placed[:24] + "…"
        tools = str(row["tools_declared"]) if row["tools_declared"] else "?"
        exe = f"{C_OK}✓{C_END}" if row["exe_ok"] else f"{C_ERR}✗{C_END}"
        line = f"{row['name']:<20}{state:<8}{placed:<26}{tools:<6}{exe:<6}"
        if probe_on:
            adv = row["tools_advertised"]
            adv_s = str(adv) if adv is not None else f"{C_ERR}✗{C_END}"
            line += f"{adv_s:<8}{row['schema_bytes']:<9}"
        print(line)
        print(f"{C_DIM}  └ {row['why']}{C_END}")
        if probe_on and row.get("probe_error"):
            print(f"{C_ERR}  └ {row['probe_error']}{C_END}")
    return 0


def parse_names(args):
    names = [a for a in args if not a.startswith("-")]
    if not names:
        die("要给组件名，可选：" + "、".join(COMPONENTS), 2)
    unknown = [n for n in names if n not in COMPONENTS]
    if unknown:
        die("清单里没有：" + "、".join(unknown) + "；可选：" + "、".join(COMPONENTS), 2)
    return names


def cmd_enable(args):
    names = parse_names(args)
    missing = [COMPONENTS[name]["command"] for name in names
               if not executable(COMPONENTS[name]["command"])]
    if missing:
        die("缺少可执行 MCP，请安装 MaxQA 或设置 MAXQA_TOOLS_DIR：\n" + "\n".join(missing), 2)
    changed, backup = apply_toggle(names, True)
    print(f"已打开 {len(names)} 项，改 {changed} 处" + (f"，备份 {backup}" if backup else "（无变化）"))
    print("生效要重启 hub：scripts/maxqa.py restart --defer")
    return 0


def cmd_disable(args):
    names = parse_names(args)
    changed, backup = apply_toggle(names, False)
    print(f"已关掉 {len(names)} 项，改 {changed} 处" + (f"，备份 {backup}" if backup else "（无变化）"))
    if changed:
        print("生效要重启 hub：scripts/maxqa.py restart --defer")
    return 0


def cmd_doctor(args):
    where = enabled_map()
    failed = 0
    hub = hub_info()
    started = hub_started_epoch(hub["pid"]) if hub["pid"] else None
    cfg_mtime = config_mtime()
    stale = bool(started and cfg_mtime and cfg_mtime > started)

    print(f"hub pid={hub['pid']} 起于 {hub['started'] or '未知'}；配置 mtime "
          f"{datetime.fromtimestamp(cfg_mtime).strftime('%m-%d %H:%M:%S') if cfg_mtime else '无'}")
    if stale:
        print(f"{C_WARN}配置比 hub 新：以下核对代表「重启后能起来」，当前会话仍用旧 tool 面{C_END}")
    print()

    for name, comp in COMPONENTS.items():
        placed = where.get(name)
        if not placed:
            continue
        print(f"[{name}] 位置 {','.join(placed.keys())}")
        if comp.get("workdir"):
            try:
                os.makedirs(comp["workdir"], exist_ok=True)
                print(f"  工作目录 {comp['workdir']} ok")
            except OSError as exc:
                print(f"  {C_ERR}工作目录建不出来：{exc}{C_END}")
                failed += 1
        tools, schema_bytes, err = probe(comp["command"], comp["args"])
        if err:
            print(f"  {C_ERR}✗ {err}{C_END}")
            failed += 1
            print()
            continue
        declared = comp["tools"]
        missing = [t for t in declared if t not in tools]
        print(f"  initialize + tools/list ok：服务端 {len(tools)} 项，schema {schema_bytes} B")
        if declared and missing:
            print(f"  {C_ERR}✗ 配置声明的工具服务端没有：{'、'.join(missing)}{C_END}")
            failed += 1
        elif declared:
            print(f"  {C_OK}✓ 配置声明的 {len(declared)} 项都在服务端清单里{C_END}")
        else:
            print(f"  {C_WARN}· 清单未声明工具（按服务端全量装载）：{'、'.join(tools[:8])}"
                  f"{' …' if len(tools) > 8 else ''}{C_END}")
        print()
    if failed:
        print(f"{C_ERR}doctor 有 {failed} 项没过{C_END}")
        return 1
    print(f"{C_OK}doctor 全过{C_END}")
    return 0


def build_demo_trace():
    """合成一份 Android 冷启动样本：扁平事件数组，含同步子事件与一个 Network 点位。

    顶层必须是扁平数组；父子关系由同线程时间区间推断，嵌套 children 会被丢掉。
    """
    base = 1733000000000000  # 微秒级绝对时间，够大不至于被判 1970

    def ev(eid, name, start, end, thread="RenderThread", origin="business",
           asset_id=None, origin_tag=None):
        node = {"id": eid, "name": name, "router": "/home", "executionThread": thread,
                "origin": origin, "startTime": base + start, "endTime": base + end,
                "duration": end - start}
        if asset_id:
            node["assetId"] = asset_id
        if origin_tag:
            node["originTag"] = origin_tag
        return node

    return [
        ev(10, "onLaunch", 0, 700000),
        ev(11, "inflate_home", 20000, 182000),
        ev(12, "measure", 182000, 214000),
        ev(13, "layout", 214000, 248000),
        ev(14, "draw", 248000, 372000),
        ev(15, "decodeBitmap", 372000, 690000),
        ev(20, "GET /api/home/feed", 90000, 520000, thread="LogicThread-1",
           origin="network", asset_id="feed", origin_tag="home_feed"),
    ]


def cmd_demo(args):
    out = None
    if "--out" in args:
        idx = args.index("--out")
        if idx + 1 >= len(args):
            die("--out 后面要给文件名", 2)
        out = args[idx + 1]

    os.makedirs(TRACE_WORKDIR, exist_ok=True)
    sample = os.path.join(TRACE_WORKDIR, "demo.max_trace")
    events = build_demo_trace()
    with open(sample, "w", encoding="utf-8") as fh:
        json.dump(events, fh, ensure_ascii=False)
    print(f"合成样本 {sample}（{len(events)} 个扁平事件）")

    comp = COMPONENTS["app-trace-mcp"]
    tools, _bytes, err = probe(comp["command"], comp["args"])
    if err:
        print(f"{C_ERR}✗ {err}{C_END}")
        return 1
    print(f"服务端 {len(tools)} 工具可用")

    lines = ["# app-trace-mcp 接线实证", "",
             f"样本：`{sample}`", f"时间：{datetime.now().strftime('%Y-%m-%d %H:%M:%S')}", ""]

    def call(name, arguments, timeout=25.0):
        proc = subprocess.Popen([comp["command"], *comp["args"]], stdin=subprocess.PIPE,
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        try:
            for frame in (
                {"jsonrpc": "2.0", "id": 1, "method": "initialize",
                 "params": {"protocolVersion": "2024-11-05", "capabilities": {},
                            "clientInfo": {"name": "maxqa-demo", "version": "0"}}},
                {"jsonrpc": "2.0", "method": "notifications/initialized"},
                {"jsonrpc": "2.0", "id": 2, "method": "tools/call",
                 "params": {"name": name, "arguments": arguments}},
            ):
                proc.stdin.write((json.dumps(frame) + "\n").encode())
                proc.stdin.flush()
            started = time.time()
            while time.time() - started < timeout:
                line = proc.stdout.readline()
                if not line:
                    if proc.poll() is not None:
                        break
                    time.sleep(0.05)
                    continue
                text = line.decode("utf-8", "replace").strip()
                if not text.startswith("{"):
                    continue
                try:
                    msg = json.loads(text)
                except json.JSONDecodeError:
                    continue
                if msg.get("id") != 2:
                    continue
                result = msg.get("result") or {}
                text_out = "".join(part.get("text", "")
                                   for part in result.get("content", [])
                                   if part.get("type") == "text")
                return text_out, bool(result.get("isError")), None
            return "", True, f"{timeout:.0f}s 内没有返回"
        finally:
            try:
                proc.stdin.close()
            except Exception:
                pass
            proc.terminate()
            try:
                proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                proc.kill()

    failed = 0
    imported, is_err, call_err = call("import_trace", {"file_path": sample})
    if is_err or call_err:
        print(f"{C_ERR}✗ import_trace：{call_err or imported}{C_END}")
        return 1
    print(f"{C_OK}✓ import_trace{C_END}")
    lines += ["## import_trace", "```", imported.strip(), "```", ""]

    paths = {}
    for line in imported.splitlines():
        stripped = line.strip().lstrip("-* ").strip()
        if ":" not in stripped:
            continue
        key, _, value = stripped.partition(":")
        value = value.strip().strip("`")
        if value.startswith("/"):
            paths[key.strip()] = value
    target = paths.get("查询索引") or paths.get("原始报告", "")
    if not target:
        print(f"{C_WARN}· 从回执里没解析出路径，后续查询跳过{C_END}")
        lines += ["（回执未含路径，后续查询跳过）", ""]
    else:
        for name, arguments in (
            ("trace_overview", {"report_path": target}),
            ("trace_hotspots", {"report_path": target, "sort_by": "inclusive_duration"}),
        ):
            text_out, is_err, call_err = call(name, arguments)
            if is_err or call_err:
                print(f"{C_ERR}✗ {name}：{(call_err or text_out)[:200]}{C_END}")
                failed += 1
                continue
            print(f"{C_OK}✓ {name}{C_END}")
            lines += [f"## {name}", "```", text_out.strip()[:4000], "```", ""]

    body = "\n".join(lines)
    dest = out or os.path.join(TRACE_WORKDIR, "demo-report.md")
    os.makedirs(os.path.dirname(os.path.abspath(dest)) or ".", exist_ok=True)
    with open(dest, "w", encoding="utf-8") as fh:
        fh.write(body)
    print(f"报告写到 {dest}")
    if failed:
        print(f"{C_ERR}demo 有 {failed} 项没过{C_END}")
        return 1
    print(f"{C_OK}demo 全过{C_END}")
    return 0


def resting_hub_command():
    hub = hub_info()
    command = hub.get("command")
    if not command:
        die("读不到 hub 命令行，无法重启", 2)
    argv = command.split()
    if argv and argv[0].endswith(("rumi", "rumi.exe")):
        return argv
    # ps 只给 args= 时首项是二进制路径；缺了就用 hub.json 的 exe
    if hub.get("exe"):
        return [hub["exe"], *argv]
    die("hub 命令行里找不到可执行文件", 2)


def do_restart():
    hub = hub_info()
    pid = hub["pid"]
    if not pid:
        die("hub.json 里没有 pid", 2)
    argv = resting_hub_command()
    os.makedirs(LOG_DIR, exist_ok=True)
    log_path = os.path.join(LOG_DIR, f"hub-restart-{now_stamp()}.log")
    record = os.path.join(LOG_DIR, "maxqa-restart.log")

    def note(msg):
        line = f"{datetime.now().strftime('%Y-%m-%d %H:%M:%S')} {msg}"
        with open(record, "a", encoding="utf-8") as fh:
            fh.write(line + "\n")

    note(f"restart 开始 pid={pid} argv={' '.join(argv)}")
    try:
        os.kill(pid, signal.SIGTERM)
    except ProcessLookupError:
        note("pid 已不存在，直接起")
    port = hub.get("port") or 8787
    deadline = time.time() + 8
    while time.time() < deadline:
        probe_sock = subprocess.run(["nc", "-z", "127.0.0.1", str(port)],
                                    capture_output=True)
        if probe_sock.returncode != 0:
            break
        time.sleep(0.2)

    with open(log_path, "ab") as logfh:
        proc = subprocess.Popen(argv, stdout=logfh, stderr=logfh, stdin=subprocess.DEVNULL,
                                start_new_session=True, cwd=REPO)
    note(f"新 hub 起 pid={proc.pid} 日志 {log_path}")

    deadline = time.time() + 30
    while time.time() < deadline:
        ready = subprocess.run(["nc", "-z", "127.0.0.1", str(port)], capture_output=True)
        if ready.returncode == 0:
            note("端口已通")
            print(f"hub 已重启，pid={proc.pid}，日志 {log_path}")
            return 0
        time.sleep(0.3)
    note("30 秒内端口没起来")
    print(f"{C_ERR}新 hub 30 秒内没起来，看 {log_path}{C_END}")
    return 1


def hub_active_jobs():
    """隐身上线问一句 active_jobs。silent join 不广播 presence，不会在 TUI 闪行。"""
    meta = read_json(os.path.join(RUMI, "hub.json"), {})
    port = (meta.get("launch") or {}).get("port")
    if not port:
        return None
    token_path = (meta.get("launch") or {}).get("token_file") or os.path.join(RUMI, "hub.token")
    try:
        with open(os.path.expanduser(token_path), "r", encoding="utf-8") as fh:
            token = fh.read().strip()
    except OSError:
        return None
    frame = json.dumps({"t": "join", "name": f"maxqa-idle-{os.getpid() % 10000}",
                        "token": token, "agent": False, "editor": False,
                        "silent": True, "device": ""}).encode()
    try:
        sock = socket.create_connection(("127.0.0.1", int(port)), timeout=6)
    except OSError:
        return None
    try:
        sock.sendall(struct.pack("<I", len(frame)) + frame)
        head = sock.recv(4)
        if len(head) < 4:
            return None
        size = struct.unpack("<I", head)[0]
        buf = b""
        while len(buf) < size:
            chunk = sock.recv(size - len(buf))
            if not chunk:
                return None
            buf += chunk
        reply = json.loads(buf)
        if reply.get("t") != "ok":
            return None
        return reply.get("active_jobs")
    except (OSError, json.JSONDecodeError, struct.error):
        return None
    finally:
        sock.close()


def cmd_restart(args):
    if "--now" in args:
        return do_restart()
    if "--defer" not in args and "--_wait-idle" not in args:
        die("要么 --now，要么 --defer", 2)

    if "--_wait-idle" in args:
        # 游离等待者：hub 空闲满 60 秒再重启，因此不会打断触发它的那个任务。
        idx = args.index("--_wait-idle")
        minutes = float(args[idx + 1]) if idx + 1 < len(args) else 480.0
        deadline = time.time() + minutes * 60
        quiet_needed = 60.0
        quiet_since = None
        while time.time() < deadline:
            active = hub_active_jobs()
            if active == 0:
                quiet_since = quiet_since or time.time()
                if time.time() - quiet_since >= quiet_needed:
                    return do_restart()
            else:
                quiet_since = None
            time.sleep(10)
        with open(os.path.join(LOG_DIR, "maxqa-restart.log"), "a", encoding="utf-8") as fh:
            fh.write(f"{datetime.now().strftime('%Y-%m-%d %H:%M:%S')} 等不到空闲，放弃重启\n")
        return 1

    log_path = os.path.join(LOG_DIR, f"maxqa-defer-{now_stamp()}.log")
    os.makedirs(LOG_DIR, exist_ok=True)
    with open(log_path, "ab") as logfh:
        proc = subprocess.Popen(
            [sys.executable, os.path.realpath(__file__), "restart", "--_wait-idle", "480"],
            stdout=logfh, stderr=logfh, stdin=subprocess.DEVNULL,
            start_new_session=True, cwd=REPO)
    print(f"已挂等待者 pid={proc.pid}：hub 空闲满 60 秒后自动重启（最多等 8 小时）")
    print(f"日志 {log_path}；不想等就 kill {proc.pid}，或立刻重启用 restart --now")
    return 0


def main(argv):
    if len(argv) < 2:
        die(__doc__.strip().splitlines()[0] + "\n\n子命令：status / enable / disable / doctor / demo / restart", 2)
    cmd, rest = argv[1], argv[2:]
    if cmd in ("-h", "--help", "help"):
        print(__doc__)
        return 0
    handlers = {
        "status": cmd_status,
        "enable": cmd_enable,
        "disable": cmd_disable,
        "doctor": cmd_doctor,
        "demo": cmd_demo,
        "restart": cmd_restart,
    }
    handler = handlers.get(cmd)
    if not handler:
        die(f"未知子命令 {cmd}；可选：{'、'.join(handlers)}", 2)
    return handler(rest)


if __name__ == "__main__":
    sys.exit(main(sys.argv))
