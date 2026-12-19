#!/usr/bin/env python3
"""外部通道健康探测入口（可手动跑，也可被任务调用）。

读 data/channels/capabilities.json（外部通道能力约定，单一事实来源），逐通道只读探测，
把快照写到 health_state_file（默认 ~/.rumi/channel-health.json）。Rumi 调用侧
（src/agent/channels.rs）读到 down 就在第一次调用返回「不可用 + 替代通道」，不再调用、
不再重试；快照超过 health_ttl_secs 自动失效。

约定：不改任何通道自身配置、不重启服务；单个通道失败重试不超过 probe_max_retries（上限 2）。

用法：
  scripts/channel-probe.py                    # 探测全部通道并写状态
  scripts/channel-probe.py --channel aide     # 只探指定通道（逗号分隔可多个）
  scripts/channel-probe.py --json             # 机读输出
  scripts/channel-probe.py --dry-run          # 只列声明与探测方式，不探测不写
  scripts/channel-probe.py --simulate aide=timeout   # 不真调，按给定错误类记 down（验收用，可重复）
  scripts/channel-probe.py --verify           # 核对能力表与代码实际行为逐条是否一致
  scripts/channel-probe.py --state /tmp/x.json --timeout-ms 300  # 换状态文件/缩探测超时
退出码：0 全部 up（或核对全 OK）；1 有通道 down（或核对有差异）；2 用法错。
"""
from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

REPO = Path(__file__).resolve().parents[1]
CONTRACT_PATH = REPO / "data" / "channels" / "capabilities.json"
HOME = Path(os.path.expanduser("~"))
EXECUTORS = HOME / ".rumi" / "executors"
MAX_RETRIES_CAP = 2
DEFAULT_VERIFY_TIMEOUT = 5.0


def now_ms() -> int:
    return int(time.time() * 1000)


def expand(path: str) -> Path:
    return Path(os.path.expanduser(path))


def load_contract() -> dict:
    with CONTRACT_PATH.open(encoding="utf-8") as fh:
        return json.load(fh)


def probe_timeout_s(channel: dict, override_ms: int | None) -> float:
    if override_ms:
        return override_ms / 1000.0
    probe = channel.get("probe") or {}
    ms = probe.get("timeout_ms")
    if not ms:
        single = (channel.get("timeout") or {}).get("single_ms")
        ms = single if isinstance(single, int) else 5000
    return max(0.1, ms / 1000.0)


def tail(text: str, limit: int = 160) -> str:
    text = " ".join((text or "").split())
    return text[-limit:]


# ---------------------------------------------------------------- 各通道探测

def probe_aide(channel: dict, timeout: float) -> tuple[bool, str, str]:
    base = EXECUTORS / "aide"
    config = base / "config.json"
    if not config.is_file():
        return False, "credential_missing", "config.json 不存在"
    try:
        spec = json.loads(config.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return False, "credential_missing", "config.json 不可读"
    key_file = spec.get("key_file") if isinstance(spec, dict) else None
    if not isinstance(key_file, str) or not key_file.strip():
        return False, "credential_missing", "config.json 缺 key_file"
    if not (base / key_file).is_file():
        return False, "credential_missing", f"凭据文件 {key_file} 不存在"
    binary = base / "transport"
    if not binary.is_file():
        return False, "transport_exit", "transport 可执行文件不存在"
    payload = json.dumps({"action": "list", "size": 1}).encode()
    try:
        proc = subprocess.run([str(binary), str(config), "call"], input=payload,
                              capture_output=True, timeout=timeout)
    except subprocess.TimeoutExpired:
        return False, "timeout", f"AIDE 传输超时（{int(timeout * 1000)}ms）"
    except OSError as exc:
        return False, "transport_exit", f"transport 无法启动（errno {exc.errno}）"
    if proc.returncode != 0:
        detail = tail(proc.stderr.decode("utf-8", "replace")) or tail(proc.stdout.decode("utf-8", "replace"))
        return False, "transport_exit", f"transport 退出（状态码 {proc.returncode}）：{detail}"
    text = proc.stdout.decode("utf-8", "replace").strip()
    try:
        data = json.loads(text)
    except ValueError:
        return False, "invalid_receipt", f"回执非 JSON：{tail(text)}"
    if isinstance(data, dict) and (data.get("ok") is False or data.get("error") or data.get("success") is False):
        detail = str(data.get("error") or data.get("message") or tail(text))
        low = detail.lower()
        klass = "login_invalid" if any(word in low for word in ("401", "403", "login", "unauthorized", "token", "auth")) else "invalid_receipt"
        return False, klass, detail[:160]
    return True, "", ""


def probe_dws(channel: dict, timeout: float) -> tuple[bool, str, str]:
    program = "dws"
    manifest = EXECUTORS / "dws" / "executor.json"
    try:
        manifest_data = json.loads(manifest.read_text(encoding="utf-8"))
        candidate = (manifest_data.get("process") or {}).get("program")
        if isinstance(candidate, str) and candidate:
            program = candidate
    except (OSError, ValueError):
        pass
    try:
        proc = subprocess.run([program, "auth", "status", "--format", "json"],
                              capture_output=True, timeout=timeout)
    except subprocess.TimeoutExpired:
        return False, "timeout", f"dws auth status 超时（{int(timeout * 1000)}ms）"
    except OSError as exc:
        return False, "not_logged_in", f"dws 无法启动（errno {exc.errno}）"
    text = proc.stdout.decode("utf-8", "replace").strip()
    try:
        data = json.loads(text)
    except ValueError:
        return False, "upstream_http", f"dws 回执非 JSON：{tail(text) or tail(proc.stderr.decode('utf-8', 'replace'))}"
    if data.get("authenticated") is True:
        return True, "", ""
    reason = str(data.get("reason") or "")
    message = str(data.get("message") or "")
    klass = "keychain_unavailable" if reason == "keychain_unavailable" else "not_logged_in"
    return False, klass, message or reason or "authenticated=false"


def probe_max_bridge(channel: dict, timeout: float) -> tuple[bool, str, str]:
    url = (channel.get("probe") or {}).get("url") or ""
    if not url:
        return False, "access_denied", "合同缺 probe.url"
    try:
        with urllib.request.urlopen(url, timeout=timeout) as resp:
            text = resp.read().decode("utf-8", "replace")
    except urllib.error.HTTPError as exc:
        if exc.code == 403:
            return False, "access_denied", "403（IP 不在白名单或缺/错 x-auth-secret）"
        return False, "upstream_http", f"HTTP {exc.code}"
    except (urllib.error.URLError, TimeoutError, OSError) as exc:
        reason = getattr(exc, "reason", exc)
        if "timed out" in str(reason):
            return False, "timeout", f"/health 超时（{int(timeout * 1000)}ms）"
        return False, "unreachable", f"/health 连不上：{reason}"
    try:
        data = json.loads(text)
    except ValueError:
        return False, "upstream_http", f"/health 回执非 JSON：{tail(text)}"
    if data.get("ok") is True:
        return True, "", ""
    return False, "upstream_http", f"/health ok!=true：{tail(text)}"


def probe_browser(channel: dict, timeout: float) -> tuple[bool, str, str]:
    base = EXECUTORS / "browser"
    config = base / "config.json"
    if not config.is_file():
        return False, "config_missing", "BROWSER_CONFIG（config.json）缺失"
    try:
        spec = json.loads(config.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return False, "config_missing", "config.json 不可读"
    copilot = spec.get("copilot_bin") or "copilot"
    if not Path(copilot).is_file():
        return False, "config_missing", f"copilot_bin 不存在：{copilot}"
    if not (base / "bin" / "browser").is_file():
        return False, "config_missing", "bin/browser 缺失"
    if not (base / "profile").is_dir():
        return False, "config_missing", "profile 目录缺失（专用 Profile 未初始化）"
    # 登录态由外部站点决定：这里只核配置与可执行文件，登录有效性标待探测。
    return True, "", ""


def probe_chrome_script(channel: dict, timeout: float) -> tuple[bool, str, str]:
    tools = EXECUTORS / "_session_tools"
    config = tools / "chrome-script.json"
    if not config.is_file():
        return False, "program_missing", "chrome-script.json 缺失"
    try:
        spec = json.loads(config.read_text(encoding="utf-8"))
        program = spec.get("program") or ""
    except (OSError, ValueError):
        return False, "program_missing", "chrome-script.json 不可读"
    script = tools / "active-tab.applescript"
    if not script.is_file():
        return False, "program_missing", "active-tab.applescript 缺失"
    if not isinstance(program, str) or not program.startswith("/") or not Path(program).is_file():
        return False, "program_missing", f"osascript 非绝对路径或不存在：{program!r}"
    try:
        proc = subprocess.run([program, str(script)], capture_output=True, timeout=timeout)
    except subprocess.TimeoutExpired:
        return False, "timeout", f"osascript 超时（{int(timeout * 1000)}ms）"
    except OSError as exc:
        return False, "program_missing", f"osascript 无法启动（errno {exc.errno}）"
    if proc.returncode != 0:
        detail = tail(proc.stderr.decode("utf-8", "replace"))
        low = detail.lower()
        if "not authorized" in low or "1743" in low:
            detail = f"未授权 Chrome 自动化：{detail}"
        return False, "no_readable_tab", detail or f"osascript 退出码 {proc.returncode}"
    lines = [line for line in proc.stdout.decode("utf-8", "replace").splitlines() if line.strip()]
    if len(lines) < 2 or not lines[0].startswith(("http://", "https://")):
        return False, "no_readable_tab", f"活动标签页不是 HTTP(S) 页面：{tail(proc.stdout.decode('utf-8', 'replace'))}"
    return True, "", ""


PROBES = {
    "aide_transport": probe_aide,
    "dws_auth_status": probe_dws,
    "http_health": probe_max_bridge,
    "browser_env": probe_browser,
    "chrome_script": probe_chrome_script,
}


def run_probe(channel: dict, timeout: float) -> tuple[bool, str, str]:
    kind = (channel.get("probe") or {}).get("kind") or ""
    fun = PROBES.get(kind)
    if fun is None:
        return False, "probe_unknown", f"未知 probe.kind：{kind!r}"
    try:
        return fun(channel, timeout)
    except Exception as exc:  # noqa: BLE001 - 探测入口要兜住任何异常并落成一条结果
        return False, "probe_error", f"{type(exc).__name__}: {exc}"


# ---------------------------------------------------------------- 状态读写

def load_state(path: Path) -> dict:
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
        if isinstance(data, dict) and isinstance(data.get("channels"), dict):
            return data
    except (OSError, ValueError):
        pass
    return {"version": 1, "channels": {}}


def write_state(path: Path, state: dict) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    state["updated_ms"] = now_ms()
    tmp = path.with_name(path.name + ".tmp")
    tmp.write_text(json.dumps(state, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    os.replace(tmp, path)


def simulate_map(items: list[str]) -> dict[str, str]:
    out: dict[str, str] = {}
    for item in items or []:
        if "=" not in item:
            raise ValueError(f"--simulate 需形如 aide=timeout：{item!r}")
        name, klass = item.split("=", 1)
        out[name.strip()] = klass.strip() or "timeout"
    return out


def main() -> int:
    parser = argparse.ArgumentParser(description="外部通道健康探测入口")
    parser.add_argument("--channel", action="append", default=[], help="只探这些通道（可重复/逗号分隔）")
    parser.add_argument("--json", action="store_true", help="机读输出")
    parser.add_argument("--state", default="", help="状态文件路径（缺省用约定里的 health_state_file）")
    parser.add_argument("--retries", type=int, default=1, help="失败后重试次数（上限 2）")
    parser.add_argument("--timeout-ms", type=int, default=0, help="探测超时（毫秒），0=用约定里的值")
    parser.add_argument("--simulate", action="append", default=[], help="不真调，按 channel=error_class 记 down")
    parser.add_argument("--dry-run", action="store_true", help="只列声明，不探测不写状态")
    parser.add_argument("--verify", action="store_true", help="核对能力表与代码实际行为")
    args = parser.parse_args()

    try:
        contract = load_contract()
    except (OSError, ValueError) as exc:
        print(f"读不到能力约定 {CONTRACT_PATH}：{exc}", file=sys.stderr)
        return 2
    channels = contract["channels"]
    by_id = {channel["id"]: channel for channel in channels}

    if args.verify:
        return verify(contract)

    wanted = [name.strip() for item in args.channel for name in item.split(",") if name.strip()]
    if wanted:
        unknown = [name for name in wanted if name not in by_id]
        if unknown:
            print(f"未知通道：{', '.join(unknown)}；可选：{', '.join(by_id)}", file=sys.stderr)
            return 2
        selected = [by_id[name] for name in wanted]
    else:
        selected = channels

    if args.dry_run:
        rows = [
            {
                "channel": channel["id"],
                "probe": (channel.get("probe") or {}).get("kind"),
                "timeout_ms": (channel.get("probe") or {}).get("timeout_ms")
                or (channel.get("timeout") or {}).get("single_ms"),
                "fallback": [item["channel"] for item in channel.get("fallback") or []],
            }
            for channel in selected
        ]
        if args.json:
            print(json.dumps({"channels": rows}, ensure_ascii=False, indent=2))
        else:
            for row in rows:
                print(f"{row['channel']:<14} probe={row['probe']} timeout_ms={row['timeout_ms']} fallback={'/'.join(row['fallback'])}")
        return 0

    try:
        simulated = simulate_map(args.simulate)
    except ValueError as exc:
        print(str(exc), file=sys.stderr)
        return 2
    for name in simulated:
        if name not in by_id:
            print(f"--simulate 未知通道：{name}；可选：{', '.join(by_id)}", file=sys.stderr)
            return 2

    retries = args.retries
    if retries < 0:
        print("--retries 不能为负", file=sys.stderr)
        return 2
    if retries > MAX_RETRIES_CAP:
        print(f"--retries 上限 {MAX_RETRIES_CAP}（探测同一通道失败不重试超过 2 次）", file=sys.stderr)
        return 2

    state_path = expand(args.state) if args.state else expand(contract["health_state_file"])
    state = load_state(state_path)
    results = []
    for channel in selected:
        name = channel["id"]
        timeout = probe_timeout_s(channel, args.timeout_ms or None)
        attempts = 0
        ok, error_class, reason = False, "", ""
        while attempts <= retries:
            attempts += 1
            if name in simulated:
                ok, error_class, reason = False, simulated[name], f"模拟 {simulated[name]}（未真调通道）"
                continue
            ok, error_class, reason = run_probe(channel, timeout)
            if ok:
                break
        entry = {
            "status": "up" if ok else "down",
            "error_class": "" if ok else error_class,
            "reason": "" if ok else reason,
            "attempts": attempts,
            "checked_ms": now_ms(),
        }
        if name in simulated or attempts > 1:
            entry["simulated"] = name in simulated
        state["channels"][name] = entry
        results.append({"channel": name, **entry})

    state["version"] = contract.get("version", 1)
    state["probe_max_retries"] = MAX_RETRIES_CAP
    write_state(state_path, state)

    down = [row for row in results if row["status"] == "down"]
    if args.json:
        print(json.dumps({"state_file": str(state_path), "channels": results}, ensure_ascii=False, indent=2))
    else:
        for row in results:
            suffix = f"{row['error_class']}: {row['reason']}" if row["status"] == "down" else ""
            print(f"{row['channel']:<14} {row['status']:<4} attempts={row['attempts']} {suffix}".rstrip())
        print(f"已写 {state_path}（{len(down)}/{len(results)} down）")
    return 1 if down else 0


# ---------------------------------------------------------------- 能力表核对

def verify(contract: dict) -> int:
    """逐条核对能力表与代码实际行为；输出 OK/DIFF，不写状态。"""
    by_id = {channel["id"]: channel for channel in contract["channels"]}
    checks: list[tuple[str, bool, str]] = []

    def add(name: str, ok: bool, detail: str) -> None:
        checks.append((name, ok, detail))

    def read(path: Path) -> str:
        try:
            return path.read_text(encoding="utf-8", errors="replace")
        except OSError:
            return ""

    # AIDE：代码里的读/写超时与声明一致
    code = read(EXECUTORS / "aide" / "mcp.py")
    match = re.search(r"timeout\s*=\s*(\d+)\s+if action not in WRITES else\s+(\d+)", code)
    declared = by_id.get("aide", {}).get("timeout") or {}
    if match:
        declared_read = declared.get("single_ms")
        declared_write = declared.get("write_ms")
        add("aide.timeout.single_ms", declared_read == int(match.group(1)) * 1000,
            f"表={declared_read} 代码={int(match.group(1)) * 1000}")
        add("aide.timeout.write_ms", declared_write == int(match.group(2)) * 1000,
            f"表={declared_write} 代码={int(match.group(2)) * 1000}")
    else:
        add("aide.timeout", False, "mcp.py 里找不到 timeout 表达式，表可能过期")

    # chrome-script：TIMEOUT 与 LIMIT
    code = read(EXECUTORS / "_session_tools" / "mcp.py")
    match = re.search(r"TIMEOUT\s*=\s*(\d+)", code)
    declared = by_id.get("chrome-script", {})
    add("chrome-script.timeout.single_ms",
        bool(match) and (declared.get("timeout") or {}).get("single_ms") == int(match.group(1)) * 1000,
        f"表={(declared.get('timeout') or {}).get('single_ms')} 代码={int(match.group(1)) * 1000 if match else '缺失'}")
    match = re.search(r"LIMIT\s*=\s*(\d+)\s*\*\s*(\d+)", code)
    detail = str((declared.get("returns") or {}).get("detail") or "")
    limit = int(match.group(1)) * int(match.group(2)) if match else 0
    add("chrome-script.returns.limit", bool(match) and f"{limit // 1024} KiB" in detail,
        f"代码 LIMIT={limit} bytes；表 detail 含 {limit // 1024} KiB = {f'{limit // 1024} KiB' in detail}")

    # browser：timeout_seconds 与 DELIVERY_LIMIT
    try:
        cfg = json.loads((EXECUTORS / "browser" / "config.json").read_text(encoding="utf-8"))
    except (OSError, ValueError):
        cfg = {}
    declared = by_id.get("browser", {})
    declared_ms = (declared.get("timeout") or {}).get("single_ms")
    add("browser.timeout.single_ms", isinstance(declared_ms, int) and cfg.get("timeout_seconds") == declared_ms / 1000,
        f"表={declared_ms} config={cfg.get('timeout_seconds')}")
    code = read(EXECUTORS / "browser" / "adapter.py")
    match = re.search(r"DELIVERY_LIMIT\s*=\s*(\d+)\s*\*\s*(\d+)", code)
    detail = str((declared.get("returns") or {}).get("detail") or "")
    limit = int(match.group(1)) * int(match.group(2)) if match else 0
    add("browser.returns.delivery_limit", bool(match) and f"{limit // 1024} KiB" in detail,
        f"代码 DELIVERY_LIMIT={limit} bytes；表 detail 含 {limit // 1024} KiB = {f'{limit // 1024} KiB' in detail}")

    # max-bridge：/health 现在可达且返回 ok（服务端无显式超时，表里已写明）
    channel = by_id.get("max-bridge", {})
    ok, error_class, reason = probe_max_bridge(channel, DEFAULT_VERIFY_TIMEOUT)
    add("max-bridge.probe.http_health", ok, "ok" if ok else f"{error_class}: {reason}")
    code = read(HOME / "Public" / "max-bridge" / "src" / "max" / "request.ts")
    timeout_detail = str((channel.get("timeout") or {}).get("detail") or "")
    add("max-bridge.timeout.no_abort_signal", "AbortSignal" in timeout_detail and "AbortSignal" not in code,
        "表写「fetch 未设 AbortSignal」，代码同")

    # dingtalk：auth status 的字段与表里 error_classes 对得上
    channel = by_id.get("dingtalk", {})
    ok, error_class, reason = probe_dws(channel, DEFAULT_VERIFY_TIMEOUT)
    classes = {item.get("class") for item in channel.get("error_classes") or []}
    add("dingtalk.probe.dws_auth_status", error_class in ("", "keychain_unavailable", "not_logged_in") or ok,
        f"ok={ok} error_class={error_class or '-'} classes 含={error_class in classes or ok}")

    width = max(len(name) for name, _, _ in checks)
    failed = 0
    for name, ok, detail in checks:
        if not ok:
            failed += 1
        print(f"{'OK  ' if ok else 'DIFF'} {name:<{width}} {detail}")
    print(f"核对 {len(checks)} 条，{'全一致' if failed == 0 else f'{failed} 条不一致'}")
    return 0 if failed == 0 else 1


if __name__ == "__main__":
    sys.exit(main())
