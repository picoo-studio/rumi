#!/usr/bin/env python3
"""落地前自检：分支、脏文件、冲突标记、空白错误、编译、定向测试、落后/领先计数。

判据照 R-代码改动：一任务一 worktree、落地只在 worktree 内、按范围跑测、
push main 才算完、提交前体检别盲加、核对基线先分清工作区与 origin/main。
脚本不替你 push：只报「还差什么」，最后一行给收口命令。

用法：
  scripts/land-check.py                      # 编译 + 报状态（默认）
  scripts/land-check.py --no-build           # 只查 git 面
  scripts/land-check.py --test repo_policy   # 追加定向测试（可多次）
  scripts/land-check.py --json
退出码：0 全过；1 有拦截项；2 用法/环境错误（不在 worktree、在 main）。
"""
from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys

CONFLICT_RE = re.compile(r"^(<{7}|={7}|>{7})", re.M)


def git(*args: str, cwd: str | None = None) -> tuple[int, str]:
    proc = subprocess.run(["git", *args], capture_output=True, text=True, cwd=cwd)
    return proc.returncode, (proc.stdout + proc.stderr).strip()


def run(cmd: list[str], cwd: str | None = None, timeout: int | None = None) -> tuple[int, str]:
    proc = subprocess.run(cmd, capture_output=True, text=True, cwd=cwd, timeout=timeout)
    return proc.returncode, (proc.stdout + proc.stderr).strip()


def heavy(cmd: list[str]) -> list[str]:
    """编译类命令降优先级：不抢用户前台应用（2026-12-04 用户反馈整机卡住）。

    并发上限靠仓库 `.cargo/config.toml` 的 `build.jobs = 4`，这里只加 nice。
    """
    if sys.platform.startswith(("darwin", "linux")) and shutil.which("nice"):
        return ["nice", "-n", "10", *cmd]
    return cmd


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--no-build", action="store_true")
    ap.add_argument("--test", action="append", default=[], help="定向测试过滤串，可多次")
    ap.add_argument("--json", action="store_true")
    ap.add_argument("--cwd", default=".", help="worktree 路径（默认当前目录）")
    args = ap.parse_args()
    cwd = os.path.abspath(os.path.expanduser(args.cwd))

    ok = True
    report: dict = {"cwd": cwd, "blocks": [], "notes": []}

    def block(msg: str) -> None:
        nonlocal ok
        ok = False
        report["blocks"].append(msg)

    def note(key: str, value) -> None:
        report[key] = value

    code, top = git("rev-parse", "--show-toplevel", cwd=cwd)
    if code != 0:
        print("不在 git 仓库内", file=sys.stderr)
        return 2
    code, common = git("rev-parse", "--path-format=absolute", "--git-common-dir", cwd=cwd)
    linked = os.path.realpath(top) != os.path.realpath(os.path.dirname(common))
    code, branch = git("rev-parse", "--abbrev-ref", "HEAD", cwd=cwd)
    report |= {"root": top, "branch": branch, "linked_worktree": linked}
    if not linked:
        block("主 checkout 里改代码：先 git worktree add ../rumi-worktrees/<task> -b <type>/<slug> main")
    if branch in ("main", "master", "HEAD"):
        block(f"当前分支是 {branch}，不是任务分支")

    # 脏文件：只报不猜，提醒别 git add -A
    code, status = git("status", "--porcelain", cwd=cwd)
    dirty = [line for line in status.split("\n") if line.strip()]
    note("dirty", dirty)
    if dirty:
        report["notes"].append(f"工作区 {len(dirty)} 个改动，逐个确认后再 git add（不用 -A）")

    # 空白错误 + 冲突标记
    code, ws = git("diff", "--check", cwd=cwd)
    note("diff_check_ok", code == 0)
    if code != 0:
        block(f"git diff --check 有空白错误：\n{ws}")

    code, diff = git("diff", "HEAD", cwd=cwd)
    markers = CONFLICT_RE.findall(diff)
    note("conflict_markers", len(markers))
    if markers:
        block(f"diff 里有 {len(markers)} 个冲突标记")

    # 领先/落后 origin/main
    code, ahead = git("rev-list", "--count", "origin/main..HEAD", cwd=cwd)
    code, behind = git("rev-list", "--count", "HEAD..origin/main", cwd=cwd)
    code, short = git("rev-parse", "--short", "HEAD", cwd=cwd)
    note("ahead", ahead.strip())
    note("behind", behind.strip())
    note("head", short.strip())
    if behind.strip() not in ("0", ""):
        report["notes"].append(f"落后 origin/main {behind.strip()} 个提交，落地前先 rebase")

    # 编译
    if not args.no_build:
        code, out = run(heavy(["cargo", "build", "--quiet"]), cwd=cwd, timeout=1800)
        note("build_ok", code == 0)
        if code != 0:
            block("cargo build 失败：\n" + out[-2000:])

    # 定向测试
    tests = []
    for flt in args.test:
        code, out = run(heavy(["cargo", "test", "--lib", flt, "--", "--test-threads=1"]),
                        cwd=cwd, timeout=3600)
        passed = re.search(r"(\d+) passed", out)
        tests.append({"filter": flt, "ok": code == 0,
                      "passed": int(passed.group(1)) if passed else None})
        if code != 0:
            block(f"定向测试 {flt} 失败：\n" + out[-2000:])
    note("tests", tests)

    if args.json:
        print(json.dumps(report, ensure_ascii=False, indent=2))
    else:
        print(f"worktree {top}｜分支 {branch}｜linked={linked}｜HEAD {short.strip()}"
              f"｜领先 {ahead.strip()} / 落后 {behind.strip()}")
        print(f"脏文件 {len(dirty)}｜diff --check {'过' if report.get('diff_check_ok') else '不过'}"
              f"｜冲突标记 {len(markers)}"
              + ("" if args.no_build else f"｜build {'过' if report.get('build_ok') else '不过'}"))
        for t in tests:
            state = "过" if t["ok"] else "不过"
            print(f"测试 {t['filter']}: {state}（passed={t['passed']}）")
        for msg in report["blocks"]:
            print(f"  [拦截] {msg}")
        for msg in report["notes"]:
            print(f"  [提醒] {msg}")
        if ok:
            print(f"可落地：改 {len(dirty)} 个文件 / 测试 {len(tests)} 组 / commit {short.strip()}；"
                  f"落地后 git push origin HEAD:main，再确认 rev-list --count origin/main..HEAD 为 0")
            print("落地后接着跑 scripts/deploy-check.py：它回答二进制是不是 HEAD 建的、在跑的 hub 是不是这个二进制")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
