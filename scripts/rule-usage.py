#!/usr/bin/env python3
"""规则使用率与下线：数「规则描述的场景真发生了几次」，给出下线候选，并归档优先地执行下线。

规则是无条件全量注入的——每条每轮都进上下文，读到概率恒为 100%，没有区分度。
所以这里不用「被读次数」，只用执行侧不可反驳的事实（精确探针）：
  · log/t/* 转写里的 {"type":"rig.tool","phase":"start","tool":X} = 一次工具调用
  · log/task/*.json 字段 = 一次卡行为（commit_sha／requirement_updates／steps／source／acceptance_result）
  · log/cron/runs/*.jsonl 的 run_id = 一次定时触发
关键词命中（「提及」）只作参考列：转写里不存工具入参，词频只能数到讨论，数不到执行。

两条纪律：
  1. 守护类规则（禁止／必须先做）零命中只说明「没出事」，永不计候选。
  2. 下线先进归档：R-x.md → Archive-R-x-<date>.md，正文一字不改，加 status: archived。
     Archive- 前缀既不进开场也不进词条库，随时 rumi_note get 取回；本脚本不删任何文件。

用法：
  scripts/rule-usage.py                       # 近 14 天报告
  scripts/rule-usage.py --days 30 --json      # 机器可读
  scripts/rule-usage.py --archive 网络准入     # 归档（须过冷却期；守护类须 --force）
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
import time
from collections import Counter
from pathlib import Path

HOME = Path.home()
DEFAULT_NOTES = HOME / ".rumi" / "notes"
DEFAULT_LOG = HOME / ".rumi" / "log"
DEFAULT_STATE = HOME / ".rumi" / "log" / "rule-usage" / "state.json"

# 规则 → (类别, 精确探针, 参考关键词)。
#   守护 = 防错类：零命中只说明没出事，永不计候选
#   查法 = 遇到 X 怎么查：场景穷尽后可下线
#   元规则 = 写笔记/建卡怎么组织：写入行为可数
#   偏好 = 手感偏好：不计
# 精确探针：tool:<名> / task:<字段> / cron。空元组 = 数不到（不可判），不拿「数不到」当「没发生」。
RULE_SPECS = {
    "决策边界": ("守护", (), ("决策边界",)),
    "验收门禁": ("守护", ("task:acceptance_result",), ()),
    "追问注入通道": ("守护", ("task:requirement_updates",), ()),
    "派发与回报": ("守护", ("tool:rumi_task", "task:remote"), ()),
    "代码改动": ("守护", ("task:commit_sha",), ("worktree",)),
    "刹车分线": ("守护", (), ("compact", "压缩")),
    "跨设备笔记归属": ("元规则", ("tool:rumi_reach",), ("note-sync",)),
    "任务loop": ("元规则", ("tool:rumi_task",), ()),
    "任务卡单一职责": ("元规则", ("task:steps_gt6",), ()),
    "任务完结与收尾": ("元规则", ("task:done",), ()),
    "定时任务": ("元规则", ("cron", "task:cron"), ()),
    "笔记规范": ("元规则", ("tool:rumi_note",), ()),
    "笔记治理": ("元规则", ("tool:rumi_note",), ()),
    "词条": ("元规则", ("tool:rumi_note",), ("entry: true",)),
    "技术判断自证": ("查法", ("tool:rumi_aide",), ()),
    "AIDE用法": ("查法", ("tool:rumi_aide",), ()),
    "跨设备协作与探视": ("查法", (), ("hub-peek",)),
    "工具调用形态": ("查法", (), ("worktree",)),
    "MCP通道": ("查法", (), ("mcp",)),
    "网络准入": ("查法", (), ("403",)),
    "Chrome脚本": ("查法", (), ("osascript",)),
    "工具schema预算": ("查法", (), ("schema",)),
    "提示词组装": ("查法", (), ("prompt",)),
    "权威Hub工作席": ("查法", (), ("prefer-hub", "--edit")),
    "agent职责源": ("查法", (), ("agents/",)),
    "rig注入": ("查法", (), ("hist.json", "hist.json")),
    "会话分流": ("元规则", ("tool:rumi_task",), ("分流",)),
    "沟通": ("偏好", (), ()),
    "规则下线": ("元规则", ("tool:rumi_note",), ("archive", "归档")),
    "用户倾向": ("偏好", (), ()),
}

ARCHIVE_PREFIX = "Archive-"
FRONTMATTER_RE = re.compile(r"\A---\n(.*?)\n---\n", re.S)


def local_names():
    """本机名：判「远端执行」是否真发生过。"""
    names = {os.uname().nodename}
    host = os.popen("scutil --get LocalHostName 2>/dev/null").read().strip()
    if host:
        names.add(host)
    names.add("mac")
    return {n.lower() for n in names if n}


def window_paths(directory, since_ms):
    out = []
    try:
        for item in directory.iterdir():
            if not item.is_file():
                continue
            try:
                if item.stat().st_mtime * 1000 < since_ms:
                    continue
            except OSError:
                continue
            out.append(item)
    except OSError:
        pass
    return sorted(out)


def count_transcripts(log, since_ms, keywords):
    """一趟扫完转写：精确数 phase=start 的工具调用，顺带数关键词提及行（只作参考）。"""
    tools = Counter()
    words = Counter()
    for path in window_paths(log / "t", since_ms):
        try:
            with path.open("r", errors="replace") as fh:
                for line in fh:
                    if '"type":"rig.tool"' in line:
                        try:
                            event = json.loads(line)
                        except ValueError:
                            continue
                        if event.get("phase") == "start":
                            tools[str(event.get("tool", "?"))] += 1
                        continue
                    if not keywords:
                        continue
                    low = line.lower()
                    for needle in keywords:
                        if needle in low:
                            words[needle] += 1
                            break
        except OSError:
            continue
    return tools, words


def count_tasks(log, since_ms, local):
    """数卡行为：只看窗口内新建、且没被软删的卡。"""
    out = Counter()
    for path in window_paths(log / "task", since_ms):
        if path.suffix != ".json":
            continue
        try:
            card = json.loads(path.read_text())
        except (OSError, ValueError):
            continue
        opened = int(card.get("created_ms") or 0)
        if opened and opened < since_ms:
            continue
        out["task:created"] += 1
        if card.get("deleted"):
            continue
        out["task:all"] += 1
        if card.get("commit_sha"):
            out["task:commit_sha"] += 1
        if card.get("requirement_updates"):
            out["task:requirement_updates"] += 1
        if len(card.get("steps") or []) > 6:
            out["task:steps_gt6"] += 1
        if card.get("acceptance_result"):
            out["task:acceptance_result"] += 1
        if card.get("source") == "cron":
            out["task:cron"] += 1
        if card.get("status") in ("done", "cancelled"):
            out["task:done"] += 1
        device = str(card.get("execution_device") or "").lower()
        if device and not any(name in device for name in local):
            out["task:remote"] += 1
    return out


def count_cron(log, since_ms):
    """定时触发次数：按 run_id 去重，跨不到窗口的 run 不计。"""
    seen = set()
    try:
        for path in (log / "cron" / "runs").glob("*.jsonl"):
            try:
                with path.open("r", errors="replace") as fh:
                    for line in fh:
                        line = line.strip()
                        if not line:
                            continue
                        try:
                            run = json.loads(line)
                        except ValueError:
                            continue
                        fired = int(run.get("fired_at") or 0)
                        if fired and fired < since_ms:
                            continue
                        seen.add(run.get("run_id") or line)
            except OSError:
                continue
    except OSError:
        pass
    return len(seen)


# 规则 → 可机械数出的「当前违规」计数器。这是零命中的反证面：
# 命中数说的是「场景发生过几次」，违规数说的是「现在有多少东西该管而没管」。
# 两个都是 0 才算候选；违规 > 0 说明规则正有活干，哪怕探针是 0。
VIOLATION_MAP = {
    "笔记规范": ("note:over_line",),
    "笔记治理": ("note:meta_missing",),
    "任务卡单一职责": ("task:steps_gt6",),
    "验收门禁": ("task:no_acceptance",),
}

NOTE_LINES = (("R-", 6 * 1024), ("P-", 5 * 1024))


def count_violations(notes, log):
    """按当前状态数违规，不看窗口：违规是「现在存在多少」，不是「发生过几次」。"""
    out = Counter()
    try:
        for name in os.listdir(notes):
            if not name.endswith(".md"):
                continue
            stem = name[:-3]
            if stem.startswith("Archive-"):
                continue
            text = (notes / name).read_text(encoding="utf-8", errors="replace")
            size = len(text.encode("utf-8"))
            limit = 8 * 1024
            for prefix, line in NOTE_LINES:
                if stem.startswith(prefix):
                    limit = line
                    break
            if size > limit:
                out["note:over_line"] += 1
            if stem.startswith("R-"):
                fm = frontmatter(text)
                # 纯术语篇本就不写 summary，也不进词条注入；只有写了 summary 才要求 entry。
                missing = not fm.get("date") or (fm.get("summary") and not fm.get("entry"))
                if missing:
                    out["note:meta_missing"] += 1
    except OSError:
        pass
    try:
        for path in (log / "task").glob("*.json"):
            try:
                card = json.loads(path.read_text())
            except (OSError, ValueError):
                continue
            if card.get("deleted"):
                continue
            status = card.get("status")
            if status in ("done", "cancelled"):
                continue
            if len(card.get("steps") or []) > 6:
                out["task:steps_gt6"] += 1
            if card.get("source") != "cron" and not (card.get("acceptance") or []):
                out["task:no_acceptance"] += 1
    except OSError:
        pass
    return out


def frontmatter(text):
    match = FRONTMATTER_RE.match(text)
    if not match:
        return {}
    out = {}
    for line in match.group(1).splitlines():
        if ":" in line:
            key, value = line.split(":", 1)
            out[key.strip()] = value.strip()
    return out


def rule_notes(notes):
    """读 R-*.md 的 frontmatter。Archive- 前缀不算规则，没有 summary 的不进开场、也不参与统计。"""
    found = {}
    try:
        items = sorted(notes.glob("R-*.md"))
    except OSError:
        return found
    for path in items:
        stem = path.stem
        if stem.startswith(ARCHIVE_PREFIX):
            continue
        try:
            text = path.read_text()
        except OSError:
            continue
        fields = frontmatter(text)
        if str(fields.get("status", "")).strip().lower() in ("archived", "retired", "obsolete"):
            continue
        if not str(fields.get("summary", "")).strip():
            continue
        found[stem[2:]] = {
            "path": path,
            "summary": fields.get("summary", "").strip(),
            "priority": fields.get("priority", ""),
            "date": fields.get("date", ""),
            "bytes": len(text.encode()),
        }
    return found


def probe_value(keys, tools, cards, crons):
    """精确探针求和；没有任何探针 = 不可判。"""
    if not keys:
        return None
    total = 0
    for key in keys:
        kind, _, name = key.partition(":")
        if kind == "tool":
            total += tools.get(name, 0)
        elif kind == "task":
            total += cards.get(key, 0)
        elif kind == "cron":
            total += crons
    return total


def load_state(path):
    try:
        return json.loads(path.read_text())
    except (OSError, ValueError):
        return {}


def save_state(path, state):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(state, ensure_ascii=False, indent=1, sort_keys=True) + "\n")


def days_between(a, b):
    return int((time.mktime(time.strptime(a, "%Y-%m-%d"))
                - time.mktime(time.strptime(b, "%Y-%m-%d"))) // 86400)


def build_report(args):
    since_ms = int((time.time() - args.days * 86400) * 1000)
    notes = Path(args.notes).expanduser()
    log = Path(args.log).expanduser()
    state_path = Path(args.state).expanduser()
    local = local_names()

    keywords = sorted({kw for _, _, kws in RULE_SPECS.values() for kw in kws})
    tools, words = count_transcripts(log, since_ms, keywords)
    cards = count_tasks(log, since_ms, local)
    crons = count_cron(log, since_ms)

    violations = count_violations(notes, log)
    state = load_state(state_path)
    today = time.strftime("%Y-%m-%d")
    rows = []
    for name, meta in rule_notes(notes).items():
        kind, keys, kws = RULE_SPECS.get(name, ("未分类", (), ()))
        hits = probe_value(keys, tools, cards, crons)
        mentions = sum(words[kw] for kw in kws)
        checks = VIOLATION_MAP.get(name)
        bad = sum(violations[key] for key in checks) if checks else None
        if kind in ("守护", "偏好", "未分类"):
            status = kind
        elif (hits or 0) > 0 or (bad or 0) > 0:
            status = "在用"
        elif hits is None:
            status = "不可判"
        else:
            status = "候选"

        entry = state.get(name) if isinstance(state.get(name), dict) else {}
        first_seen = entry.get("first_seen")
        cooled = False
        if status == "候选":
            if not first_seen:
                first_seen = today
                state[name] = {"first_seen": today, "kind": kind}
            cooled = days_between(today, first_seen) >= args.days
        else:
            first_seen = None
            state.pop(name, None)
        rows.append({
            "name": name,
            "kind": kind,
            "status": status,
            "hits": hits,
            "violations": bad,
            "probe": list(keys),
            "mentions": mentions,
            "first_seen": first_seen,
            "cooled": cooled,
            "bytes": meta["bytes"],
            "priority": meta["priority"],
        })
    save_state(state_path, state)
    rows.sort(key=lambda r: (r["status"] != "候选", r["status"] != "不可判", r["name"]))
    return {
        "window_days": args.days,
        "since": time.strftime("%Y-%m-%d %H:%M", time.localtime(since_ms / 1000)),
        "tasks": dict(cards),
        "tools": dict(tools),
        "violations": dict(violations),
        "cron_runs": crons,
        "rules": rows,
        "injected": len(rows),
    }


def print_report(report):
    rows = report["rules"]
    tasks = report["tasks"]
    print("窗口 %d 天（自 %s）· 注入规则 %d 条 · 新建卡 %d 张（存活 %d）· cron 触发 %d 次" % (
        report["window_days"], report["since"], report["injected"],
        tasks.get("task:created", 0), tasks.get("task:all", 0), report["cron_runs"]))
    print()
    print("%-16s%-6s%6s%6s%6s  %-6s%s" % ("规则", "类", "命中", "违规", "提及", "状态", "备注"))
    for row in rows:
        hits = "—" if row["hits"] is None else str(row["hits"])
        bad = "—" if row["violations"] is None else str(row["violations"])
        note = ""
        if row["status"] == "候选":
            note = "自 %s%s" % (row["first_seen"],
                              "，已过冷却期，可 --archive" if row["cooled"] else "，冷却中")
        elif row["status"] == "未分类":
            note = "没登记类别，不算候选（先在 RULE_SPECS 补）"
        elif (row["violations"] or 0) > 0:
            note = "当前有 %d 处违规在管，不算候选" % row["violations"]
        elif row["hits"] is None:
            note = "无精确事件，只能人工判或 --force"
        print("%-16s%-6s%6s%6s%6d  %-6s%s" % (row["name"], row["kind"], hits, bad,
                                             row["mentions"], row["status"], note))
    cands = [r for r in rows if r["status"] == "候选"]
    ready = [r for r in cands if r["cooled"]]
    print()
    print("候选 %d 条（%dB），已过冷却期 %d 条" % (
        len(cands), sum(r["bytes"] for r in cands), len(ready)))
    if ready:
        print("归档：" + " ".join("--archive " + r["name"] for r in ready))


def archive(notes, name):
    """下线先进归档：改名加 Archive- 前缀与日期，正文一字不改，frontmatter 补 status。"""
    source = notes / ("R-%s.md" % name)
    if not source.is_file():
        raise SystemExit("没有 R-%s.md" % name)
    target = notes / ("Archive-R-%s-%s.md" % (name, time.strftime("%Y-%m-%d")))
    if target.exists():
        raise SystemExit("已存在 %s" % target.name)
    text = source.read_text()
    stamp = time.strftime("%Y-%m-%d")
    match = FRONTMATTER_RE.match(text)
    if match:
        head = match.group(1).rstrip("\n")
        text = "---\n%s\nstatus: archived\nofflined: %s\n---\n%s" % (head, stamp, text[match.end():])
    else:
        text = "---\nstatus: archived\nofflined: %s\n---\n%s" % (stamp, text)
    target.write_text(text)
    source.unlink()
    return target


def main():
    parser = argparse.ArgumentParser(description="规则使用率统计与归档优先的下线")
    parser.add_argument("--days", type=int, default=14, help="统计窗口（天），也是冷却期，默认 14")
    parser.add_argument("--notes", default=str(DEFAULT_NOTES))
    parser.add_argument("--log", default=str(DEFAULT_LOG))
    parser.add_argument("--state", default=str(DEFAULT_STATE))
    parser.add_argument("--json", action="store_true", help="输出 JSON")
    parser.add_argument("--archive", nargs="+", metavar="NAME", help="归档这些规则（名字不带 R-）")
    parser.add_argument("--force", action="store_true", help="跳过冷却期与类别判定")
    args = parser.parse_args()

    notes = Path(args.notes).expanduser()
    report = build_report(args)
    index = {row["name"]: row for row in report["rules"]}

    if not args.archive:
        if args.json:
            print(json.dumps(report, ensure_ascii=False, indent=1))
        else:
            print_report(report)
        return 0

    blocked = []
    for name in args.archive:
        row = index.get(name)
        if row is None:
            blocked.append((name, "没有这条规则（或缺 summary，不算注入规则）"))
            continue
        if not args.force:
            if row["kind"] == "未分类":
                blocked.append((name, "没登记类别（先在 RULE_SPECS 补），不自动下线"))
                continue
            if row["kind"] in ("守护", "偏好"):
                blocked.append((name, "%s类零命中只说明没出事，不自动下线；要下线加 --force" % row["kind"]))
                continue
            if row["status"] == "不可判":
                blocked.append((name, "没有精确事件可数，只能人工判；要下线加 --force"))
                continue
            if not row["cooled"]:
                blocked.append((name, "冷却未满（自 %s 起需 %d 天）" % (row["first_seen"], report["window_days"])))
                continue
        target = archive(notes, name)
        print("已归档 %s → %s（%dB 原样保留，不进开场与词条库）" % (name, target.name, row["bytes"]))
    for name, why in blocked:
        print("跳过 %s：%s" % (name, why), file=sys.stderr)
    return 1 if blocked else 0


if __name__ == "__main__":
    sys.exit(main())
