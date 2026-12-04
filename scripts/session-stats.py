#!/usr/bin/env python3
"""会话 lane 自守的观测口：每轮的调用数与耗时分布、超线率。

判据是「一轮的工具调用数」，不是秒数：
  · 秒数会把「一次长生成」误判成问题，又放过「十几次调用的查证」；
  · 工具调用数是执行侧精确事件，符合 R-规则与门禁 §六「按精确事件计数」。
阈值 SESSION_CALL_BUDGET = 2（crates/rumi-core/src/protocol.rs），超了在终态标「超线」，
只标注不中断（R-规则与门禁 §一：行为类走规则兜底，不留硬门禁）。

一轮 = 一个会话 job = 一条消息的完整答复（不是一次模型调用）。

两个来源：
  1. hist.json 的 Hist::Prog.turn（{tool_calls, elapsed_ms}）：会话 lane 权威口径，
     会话/前台对话终态由执行侧写入。有新数据就优先用它。
  2. log/t 回推：一个转写文件就是一轮，调用数按 rig.tool start 数，耗时按
     completion/tool 的 end 累加（生成＋执行占用，不含排队）。hist.json 还是旧格式时用它。

用法：
  scripts/session-stats.py                  # 近 14 天，自动选来源
  scripts/session-stats.py --days 0         # 全量
  scripts/session-stats.py --source hist    # 只看 hist.json
  scripts/session-stats.py --json           # 机器可读，loop 直接报
"""

from __future__ import annotations

import argparse
import glob
import json
import os
import time
from collections import Counter
from pathlib import Path
from statistics import median

HOME = Path.home()
DEFAULT_DATA = HOME / ".rumi"
CALL_BUDGET = 2
SECONDS_LINE = 30
TASK_MARK = "[rumi task state]"
BUCKET_ORDER = ["<10s", "10-30s", "30-60s", "60s+"]


def hist_items(data: Path) -> list:
    try:
        disk = json.loads((data / "hist.json").read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return []
    items = list(disk.get("room") or [])
    for dm in disk.get("dms") or []:
        items.extend(dm.get("log") or [])
    return [i for i in items if isinstance(i, dict)]


def hist_turns(items: list, since_ms: int) -> list:
    """hist.json 里带 turn 的 Prog：会话 lane 的权威口径。"""
    out = []
    for item in items:
        turn = item.get("turn")
        if item.get("t") != "prog" or not isinstance(turn, dict):
            continue
        ts = int(item.get("ts") or 0)
        if since_ms and ts < since_ms:
            continue
        out.append(
            {
                "tool_calls": int(turn.get("tool_calls") or 0),
                "elapsed_ms": int(turn.get("elapsed_ms") or 0),
            }
        )
    return out


def stamp_ms(base: str) -> int:
    try:
        stamp = int(base.split("-")[0])
    except ValueError:
        return 0
    if stamp > 10**14:  # 纳秒命名的老文件
        stamp //= 1_000_000
    return stamp


def transcript_turns(data: Path, since_ms: int, jobs: set, lane: str) -> list:
    """log/t 回推：一个转写文件就是一轮。

    `jobs` 给了就只算这些 job（hist.json 里出现过的交互 job）；一个都没命中就退回全量。
    会话 lane 与任务 lane 靠 prompt 里的任务状态块区分：任务 lane 带 TASK_MARK。
    """
    found = sorted(glob.glob(str(data / "log" / "t" / "*")))
    picked = [
        name
        for name in found
        if not jobs or any(os.path.basename(name).endswith("-" + job) for job in jobs)
    ]
    out = []
    for name in picked or found:
        if since_ms and 0 < stamp_ms(os.path.basename(name)) < since_ms:
            continue
        calls = 0
        busy_ms = 0
        try:
            fh = open(name, encoding="utf-8", errors="replace")
        except OSError:
            continue
        with fh:
            text = ""
            for line in fh:
                if lane == "chat" and not text:
                    text = line[:200]
                if not line.startswith("{"):
                    continue
                try:
                    ev = json.loads(line)
                except ValueError:
                    continue
                kind, phase = ev.get("type"), ev.get("phase")
                if kind == "rig.tool" and phase == "start":
                    calls += 1
                elif phase == "end" and kind in ("rig.completion", "rig.tool"):
                    busy_ms += int(ev.get("elapsed_ms") or 0)
        if lane == "chat" and is_task_lane(name):
            continue
        if calls or busy_ms:
            out.append({"tool_calls": calls, "elapsed_ms": busy_ms})
    return out


def is_task_lane(name: str) -> bool:
    """转写开头就是完整 prompt：带任务状态块的是任务 lane，不是会话 lane。"""
    try:
        with open(name, encoding="utf-8", errors="replace") as fh:
            return TASK_MARK in fh.read(65536)
    except OSError:
        return False


def bucket_ms(ms: int) -> str:
    sec = ms / 1000
    if sec < 10:
        return "<10s"
    if sec < 30:
        return "10-30s"
    if sec < 60:
        return "30-60s"
    return "60s+"


def bucket_counts(ms: list) -> dict:
    counts = Counter(bucket_ms(x) for x in ms)
    return {k: counts[k] for k in BUCKET_ORDER if counts[k]}


def summarise(turns: list) -> dict:
    ms = [t["elapsed_ms"] for t in turns]
    over = [t for t in turns if t["tool_calls"] > CALL_BUDGET]
    slow = [t for t in turns if t["elapsed_ms"] > SECONDS_LINE * 1000]
    both = sum(1 for t in over if t["elapsed_ms"] > SECONDS_LINE * 1000)
    ordered = sorted(ms)
    total = len(turns)
    return {
        "turns": total,
        "over": len(over),
        "over_rate": round(len(over) / total, 4) if total else 0.0,
        "slow": len(slow),
        "slow_rate": round(len(slow) / total, 4) if total else 0.0,
        "both": both,
        "only_slow": len(slow) - both,
        "only_over": len(over) - both,
        "calls": dict(sorted(Counter(t["tool_calls"] for t in turns).items())),
        "buckets": bucket_counts(ms),
        "median_ms": int(median(ms)) if ms else 0,
        "p90_ms": ordered[min(int(len(ordered) * 0.9), len(ordered) - 1)] if ordered else 0,
        "max_ms": ordered[-1] if ordered else 0,
        "budget": CALL_BUDGET,
        "seconds_line": SECONDS_LINE,
    }


def bars(counter: dict) -> str:
    return "  ".join(f"{k}:{v}" for k, v in counter.items())


def main() -> int:
    ap = argparse.ArgumentParser(description="会话 lane 每轮调用数与耗时分布")
    ap.add_argument("--data", default=str(DEFAULT_DATA), help="数据目录，默认 ~/.rumi")
    ap.add_argument("--days", type=int, default=14, help="窗口天数，0 为全量")
    ap.add_argument("--source", choices=["auto", "hist", "transcript"], default="auto")
    ap.add_argument(
        "--lane",
        choices=["chat", "all"],
        default="chat",
        help="转写回推时排除任务答复（默认 chat；hist 来源不受影响）",
    )
    ap.add_argument("--json", action="store_true", help="机器可读")
    args = ap.parse_args()

    data = Path(args.data).expanduser()
    since = int((time.time() - args.days * 86400) * 1000) if args.days else 0
    items = hist_items(data)

    source = args.source
    turns = []
    if source in ("auto", "hist"):
        turns = hist_turns(items, since)
        if turns:
            source = "hist"
    if not turns and source != "hist":
        jobs = {i["job_id"] for i in items if i.get("job_id")}
        turns = transcript_turns(data, since, jobs, args.lane)
        source = "transcript"
    report = summarise(turns)
    report.update(source=source, data=str(data), days=args.days, lane=args.lane)

    if args.json:
        print(json.dumps(report, ensure_ascii=False, indent=2))
        return 0

    label = {
        "hist": "hist.json（会话 lane 权威口径）",
        "transcript": "log/t 回推（hist.json 还没有 turn 字段）",
    }[source]
    print(f"会话 lane 统计｜来源 {label}")
    scope = "只算对话答复" if (source == "transcript" and args.lane == "chat") else "全部 lane"
    print(f"窗口 近 {args.days or '全'} 天 · {scope} · 判据 一轮调用数 > {CALL_BUDGET}")
    if not report["turns"]:
        print("没有带统计的轮次：先跑一轮会话，或 --days 0 取全量。")
        return 0
    print()
    print(f"轮数         {report['turns']}")
    print(
        f"超线         {report['over']} 轮 · {report['over_rate'] * 100:.1f}%"
        f"（调用数 > {CALL_BUDGET}）"
    )
    print(
        f"旧判据       {report['slow']} 轮 · {report['slow_rate'] * 100:.1f}%"
        f"（秒数 > {SECONDS_LINE}s）"
    )
    print()
    print(f"调用数分布   {bars(report['calls'])}")
    print(f"耗时分布     {bars(report['buckets'])}")
    print(
        f"耗时        中位 {report['median_ms'] / 1000:.1f}s"
        f" · P90 {report['p90_ms'] / 1000:.1f}s"
        f" · 最长 {report['max_ms'] / 1000:.0f}s"
    )
    print()
    print("两种判据的差")
    print(f"  只超秒数     {report['only_slow']} 轮（单次生成慢，秒数误伤）")
    print(f"  只超调用数   {report['only_over']} 轮（调用多但快）")
    print(f"  两边都超     {report['both']} 轮")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
