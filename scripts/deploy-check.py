#!/usr/bin/env python3
"""生效路径检查：git HEAD、二进制内嵌提交、在跑的 hub 是不是这个二进制。

rumi 有两套生效路径，混起来就会出现「规则已经生效、实现还是旧二进制」：
  · R- 规则是运行期数据（~/.rumi/notes，rumi_note write 当轮生效）
  · agents/ 与 src/ 是编译期（include_str! 与代码，改完必须重编 + 重启 hub）

这里只读，只回答三个问题：
  1. 磁盘上的二进制是不是 HEAD 建出来的？（不是 → 落后多少提交，且只有 build 相关文件才算数）
  2. 在跑的 hub 用的二进制就是这个文件吗？（build 戳 mtime_ms+size 与现况不符 → 该重启）
  3. 落后的是哪一类文件？（只有 notes/文档变了不必重编；src/agents/Cargo 变了必须重编）

用法：
  scripts/deploy-check.py                 # 人读
  scripts/deploy-check.py --json          # 机器读
  scripts/deploy-check.py --quiet         # 只在落后时打印
退出码：0 一致；1 落后（需重编或重启）；2 环境问题（不是仓库/没有二进制/没有 hub.json）
"""
from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys

HOME = os.path.expanduser("~")
HUB_META = os.path.join(HOME, ".rumi", "hub.json")
REPO_DEFAULT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
# 这些路径变了就得重编；其余（docs、scripts）不拦。
BUILD_PATHS = ("src/", "crates/", "agents/", "build.rs", "Cargo.toml", "Cargo.lock")
BUILD_RE = re.compile(rb"Rumi v[\d.]+\.[0-9a-f]{7}")


def git(repo: str, *args: str) -> tuple[int, str]:
    proc = subprocess.run(["git", *args], capture_output=True, text=True, cwd=repo)
    return proc.returncode, (proc.stdout + proc.stderr).strip()


def binary_commit(path: str) -> str | None:
    """二进制里内嵌的构建提交（BUILD_TITLE 的尾巴）。

    不用 `rumi --version`：任务进程里被守卫拒掉，脚本读不了。字符串段在 127MB
    文件的中段，必须整篇分段扫，只读头尾会扫不到。
    """
    found: list[bytes] = []
    try:
        with open(path, "rb") as fh:
            carry = b""
            while True:
                chunk = fh.read(8 << 20)
                if not chunk:
                    break
                found = BUILD_RE.findall(carry + chunk)
                if found:
                    break
                carry = chunk[-64:]
    except OSError:
        return None
    if not found:
        return None
    return found[0].decode().rsplit(".", 1)[-1]


def hub_running(path: str) -> dict | None:
    try:
        with open(path, encoding="utf-8") as fh:
            return json.load(fh)
    except (OSError, ValueError):
        return None


def pid_alive(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


def stamp_of(path: str) -> str | None:
    try:
        stat = os.stat(path)
    except OSError:
        return None
    return f"{int(stat.st_mtime * 1000)}+{stat.st_size}"


def check(repo: str) -> dict:
    code, head = git(repo, "rev-parse", "--short=7", "HEAD")
    if code != 0:
        return {"ok": False, "error": f"取不到 HEAD：{head}"}
    meta = hub_running(HUB_META)
    # 先看 hub 实际跑的哪个二进制：同仓库里 release 与 debug 常同时存在，
    # 挑错一个就会报「落后 47 个提交」，而真正在跑的那个其实是最新的。
    exe = None
    recorded = (meta or {}).get("exe") or ""
    if recorded and os.path.exists(recorded):
        exe = recorded
    for candidate in ("target/release/rumi", "target/debug/rumi"):
        if exe:
            break
        full = os.path.join(repo, candidate)
        if os.path.exists(full):
            exe = full
    if exe is None:
        return {"ok": False, "error": "没有 target/release/rumi 也没有 target/debug/rumi"}
    built = binary_commit(exe)
    report = {"ok": True, "repo": repo, "head": head, "exe": exe, "built": built,
              "stale_build": [], "restart": False, "notes_only": False, "problems": []}
    if built is None:
        report["problems"].append(f"{exe} 里读不到构建提交（不是 rumi 二进制？）")
        return report

    if built != head:
        code, changed = git(repo, "diff", "--name-only", f"{built}..HEAD")
        files = [line for line in changed.split("\n") if line.strip()] if code == 0 else []
        report["behind"] = len(files)
        report["stale_build"] = [f for f in files if f.startswith(BUILD_PATHS)]
        if code != 0:
            report["problems"].append(f"二进制提交 {built} 不在本仓库历史里，无法判断改了哪些文件")
        elif not report["stale_build"]:
            report["notes_only"] = True

    if meta is None:
        report["problems"].append(f"没有 {HUB_META}：hub 没起，或不是本客户端拉起的")
        return report
    report["hub_pid"] = meta.get("pid")
    report["hub_exe"] = meta.get("exe")
    report["hub_alive"] = pid_alive(int(meta.get("pid") or 0))
    report["hub_runs_this_exe"] = os.path.realpath(meta.get("exe") or "") == os.path.realpath(exe)
    current = stamp_of(exe)
    report["hub_stamp_matches"] = current is not None and meta.get("build") == current
    if not report["hub_alive"]:
        report["problems"].append("hub.json 里的 pid 已经不在了")
    elif report["hub_runs_this_exe"] and not report["hub_stamp_matches"]:
        report["restart"] = True
    return report


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--repo", default=REPO_DEFAULT)
    ap.add_argument("--json", action="store_true")
    ap.add_argument("--quiet", action="store_true", help="只在落后时输出")
    args = ap.parse_args()

    report = check(os.path.abspath(args.repo))
    stale = bool(report.get("stale_build")) or bool(report.get("restart")) or not report.get("ok")
    if args.json:
        print(json.dumps(report, ensure_ascii=False, indent=2))
        return 0 if not stale else 1
    if report.get("error"):
        print(f"[deploy] {report['error']}")
        return 2

    verdict: list[str] = []
    if report.get("built") == report.get("head"):
        verdict.append(f"二进制 = HEAD（{report['head']}）")
    elif report.get("notes_only"):
        verdict.append(f"二进制落后 {report.get('behind', 0)} 个提交，但只改了不参与构建的文件：不必重编")
    else:
        verdict.append(f"二进制停在 {report.get('built')}，落后 {report.get('behind', 0)} 个提交，"
                       f"其中 {len(report.get('stale_build') or [])} 个要重编")
        for path in (report.get("stale_build") or [])[:8]:
            verdict.append(f"  需重编：{path}")
    if report.get("hub_alive") is False:
        verdict.append("hub 没在跑（hub.json 的 pid 已不在）")
    elif report.get("hub_runs_this_exe") is False:
        verdict.append(f"在跑的 hub 是另一个二进制：{report.get('hub_exe')}")
    elif report.get("restart"):
        verdict.append("hub 跑的是被覆盖前的旧二进制：需重启 hub（build 戳与现文件不一致）")
    elif report.get("hub_stamp_matches"):
        verdict.append(f"hub pid {report.get('hub_pid')} 就是当前二进制，无需重启")

    if stale or not args.quiet:
        for line in verdict:
            print(f"[deploy] {line}")
    if not stale:
        return 0
    print("[deploy] 收口：cd %s && cargo build && 重启 hub（TUI 里 /reload）" % report["repo"])
    return 1


if __name__ == "__main__":
    sys.exit(main())
