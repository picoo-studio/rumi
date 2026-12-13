#!/usr/bin/env python3
"""任务盘面机械核对：口径、尺寸、loop 断点、cron 定义。只读。

判据不在这里发明，全部照规则：
  · R-验收与完结 §二.7 盘点先滤软删、再滤收口（json 只打 deleted 标记不删文件）
  · R-任务卡 §一/§二 尺寸上限与拆卡信号
  · R-任务卡 §七  三条断点判据
  · R-定时任务   machine 必须是实机名、card.steps/acceptance 非空

用法：
  scripts/task-audit.py                # 人读摘要 + 问题行
  scripts/task-audit.py --json         # 机器读
  scripts/task-audit.py --strict       # 有断点即 exit 1（给盘面校准 cron 用）
  scripts/task-audit.py --card <id>    # 只核一张（含终态）
  scripts/task-audit.py --all-cards    # 尺寸检查也覆盖终态卡（默认只看非终态）
"""
from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import time
from pathlib import Path

LOG = Path(os.path.expanduser("~/.rumi/log"))
REPO_ROOT = Path(__file__).resolve().parent.parent
ACC_MAX = 5
STEPS_MAX = 6
EVENTS_HINT = 120
MERGES_MAX = 1
TERMINAL = ("done", "cancelled", "failed")


def source_kind(card: dict) -> str:
    src = card.get("source")
    if isinstance(src, dict):
        return str(src.get("kind") or "slash")
    return str(src or "slash")


def local_names() -> set[str]:
    names = {os.uname().nodename}
    try:
        out = subprocess.run(["scutil", "--get", "LocalHostName"],
                             capture_output=True, text=True, timeout=5).stdout.strip()
        if out:
            names.add(out)
    except (OSError, subprocess.SubprocessError):
        pass
    return {n.lower() for n in names if n}


def load_cards(log: Path = LOG) -> list[dict]:
    cards = []
    directory = log / "task"
    try:
        paths = sorted(directory.glob("*.json"))
    except OSError:
        return cards
    for path in paths:
        try:
            cards.append(json.loads(path.read_text(errors="replace")))
        except (OSError, ValueError):
            continue
    return cards


def count_words(text: str) -> int:
    return len(text or "")


def default_goal_max() -> int:
    """目标字数提醒线的默认值不在这里写第二份：直接取 Rust 侧的 DEFAULT_CARD_GOAL_MAX_CHARS。"""
    src = REPO_ROOT / "src" / "ledger" / "task" / "rules.rs"
    try:
        text = src.read_text(errors="replace")
    except OSError:
        sys.exit(f"读不到 {src}，取不到 card_goal_max_chars 默认值")
    hit = re.search(r"DEFAULT_CARD_GOAL_MAX_CHARS\s*:\s*usize\s*=\s*(\d+)", text)
    if not hit:
        sys.exit(f"{src} 里找不到 DEFAULT_CARD_GOAL_MAX_CHARS，阈值来源断了")
    return int(hit.group(1))


def goal_max(log: Path = LOG) -> int:
    """与 Rust 侧同源：先 rumi.config.json 的 runtime.card_goal_max_chars，其次 llm.json 的同名字段，
    缺字段/类型不对回落默认，0 ＝ 关闭该条检查。"""
    data = log.parent
    for path, pick in (
        (data / "rumi.config.json", lambda doc: doc.get("runtime")),
        (data / "llm.json", lambda doc: doc),
    ):
        try:
            doc = json.loads(path.read_text(errors="replace"))
        except (OSError, ValueError):
            continue
        section = pick(doc) if isinstance(doc, dict) else None
        value = section.get("card_goal_max_chars") if isinstance(section, dict) else None
        if isinstance(value, bool) or not isinstance(value, int) or value < 0:
            continue
        return value
    return default_goal_max()


def card_issues(card: dict, check_sizes: bool, include_terminal: bool = False,
                goal_chars_max: int = 0) -> list[dict]:
    out = []
    cid = str(card.get("id") or "?")
    status = str(card.get("status") or "?")
    kind = source_kind(card)
    terminal = status in TERMINAL

    if not terminal:
        # cron 卡落库是 kind=simple、steps/acceptance 为空，验收按 R-验收与完结 §二.9 渲染进正文，
        # 结构上没有验收清单，不算断点（否则每张 cron 卡都误报）。
        if kind != "cron" and not (card.get("acceptance") or []):
            out.append({"kind": "break", "id": cid, "detail": f"{cid} 无验收清单（空=无门禁，永远无法 verify）"})
        result = str(card.get("result") or "").strip()
        if result and "下一步" not in result:
            out.append({"kind": "break", "id": cid, "detail": f"{cid} result 有结论但没有「下一步」"})

    if not check_sizes or kind == "cron" or (terminal and not include_terminal):
        return out

    goal = str(card.get("goal") or "")
    if goal_chars_max > 0 and count_words(goal) > goal_chars_max:  # 0 ＝ 关闭该条检查
        out.append({"kind": "size", "id": cid,
                    "detail": f"{cid} 目标 {count_words(goal)} 字 > {goal_chars_max}（背景移进笔记，卡里留目标+指针）"})
    acc = card.get("acceptance") or []
    if len(acc) > ACC_MAX:
        out.append({"kind": "size", "id": cid, "detail": f"{cid} 验收 {len(acc)} 项 > {ACC_MAX}"})
    steps = card.get("steps") or []
    if len(steps) > STEPS_MAX:
        out.append({"kind": "size", "id": cid, "detail": f"{cid} 步骤 {len(steps)} 项 > {STEPS_MAX}"})
    merged = card.get("requirement_updates") or []
    if len(merged) > MERGES_MAX:
        out.append({"kind": "size", "id": cid, "detail": f"{cid} 同主题合并 {len(merged)} 次 > {MERGES_MAX}"})
    events = card.get("events") or []
    if len(events) > EVENTS_HINT:
        out.append({"kind": "size", "id": cid, "detail": f"{cid} 事件 {len(events)} 条 > 提示线 {EVENTS_HINT}"})
    return out


def cron_issues(names: set[str], log: Path = LOG) -> tuple[list[dict], dict]:
    """cron 定义核对：machine 实机名、card.steps/acceptance 非空。"""
    out, info = [], {"total": 0, "enabled": 0}
    for path in sorted((log / "cron").glob("*.json")):
        try:
            cron = json.loads(path.read_text(errors="replace"))
        except (OSError, ValueError):
            continue
        info["total"] += 1
        cid = str(cron.get("id") or path.stem)
        if cron.get("enabled", True):
            info["enabled"] += 1
        machine = str(cron.get("machine") or "").lower()
        if not machine:
            out.append({"kind": "cron", "id": cid, "detail": f"{cid} 缺 machine（不会触发）"})
        elif not any(name in machine or machine in name for name in names):
            out.append({"kind": "cron", "id": cid, "detail": f"{cid} machine={machine} 与本机名不匹配（双向子串匹配，昵称静默不触发）"})
        card = cron.get("card") or {}
        if not (card.get("steps") or []):
            out.append({"kind": "cron", "id": cid, "detail": f"{cid} card.steps 为空（cron 卡落库 steps=[]，逐条验收只能另建卡）"})
        if not (card.get("acceptance") or []):
            out.append({"kind": "cron", "id": cid, "detail": f"{cid} card.acceptance 为空（空=无门禁）"})
    return out, info


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--json", action="store_true")
    ap.add_argument("--strict", action="store_true", help="有断点即 exit 1")
    ap.add_argument("--card", help="只核这一张（含终态与 cron 源）")
    ap.add_argument("--all-cards", action="store_true", help="尺寸检查也覆盖终态卡")
    ap.add_argument("--log", default=str(LOG), help="换一个 log 目录（造 fixture 验判据用）")
    args = ap.parse_args()
    log = Path(os.path.expanduser(args.log))

    cards = load_cards(log)
    if args.card:
        cards = [c for c in cards if str(c.get("id")) == args.card]
        if not cards:
            print(f"找不到任务卡 {args.card}", file=sys.stderr)
            return 2

    counts = {"total": len(cards), "live": 0, "deleted": 0, "archived": 0}
    by_status: dict[str, int] = {}
    for card in cards:
        if card.get("deleted"):
            counts["deleted"] += 1
            continue
        counts["live"] += 1
        if card.get("archived"):
            counts["archived"] += 1
        status = str(card.get("status") or "?")
        by_status[status] = by_status.get(status, 0) + 1

    findings: list[dict] = []
    goal_chars_max = goal_max(log)
    for card in cards:
        if card.get("deleted"):
            continue  # 软删＝退出流转，不参与清理（R-验收与完结 §二.7）
        findings += card_issues(card, check_sizes=args.all_cards or not args.card,
                                include_terminal=args.all_cards, goal_chars_max=goal_chars_max)
    cron_findings, cron_info = ([], {"total": 0, "enabled": 0}) if args.card else cron_issues(local_names(), log)
    findings += cron_findings

    cron_simple = sum(1 for c in cards if not c.get("deleted") and not c.get("archived")
                      and source_kind(c) == "cron" and str(c.get("status") or "") not in TERMINAL)
    breaks = [f for f in findings if f["kind"] == "break"]
    sizes = [f for f in findings if f["kind"] == "size"]
    crons = [f for f in findings if f["kind"] == "cron"]

    if args.json:
        print(json.dumps({"counts": counts, "by_status": by_status, "cron": cron_info,
                          "findings": findings}, ensure_ascii=False, indent=2))
    else:
        status_line = " / ".join(f"{k} {v}" for k, v in sorted(by_status.items())) or "无"
        print(f"盘面 {counts['total']} 卡｜存活 {counts['live']}（{status_line}）"
              f"｜软删 {counts['deleted']}｜收口 {counts['archived']}")
        cron_line = "cron 略（--card 只核单卡）" if args.card else (
            f"cron {cron_info['total']} 条（启用 {cron_info['enabled']}）问题 {len(crons)}")
        print(f"断点 {len(breaks)}｜尺寸 {len(sizes)}｜{cron_line}"
              + (f"｜cron 源卡 {cron_simple} 张无结构化验收（§9，不计断点）" if cron_simple else ""))
        for group in (breaks, sizes, crons):
            for f in group:
                print(f"  [{f['kind']}] {f['detail']}")
    return 1 if (args.strict and breaks) else 0


if __name__ == "__main__":
    sys.exit(main())
