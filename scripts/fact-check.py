#!/usr/bin/env python3
"""笔记事实校准：把笔记里的可反驳断言和真实状态对一遍。

只读。四类检查：
  ref     反引号内的笔记引用是否存在
  size    文中写的字节数（如 `R-x` 2711B）与文件实际大小是否一致
  budget  开场注入的条数/字数是否超 2000 字预算（按渲染口径估算，见 --budget）
  shape   R- 是否缺 summary/date、是否有篇越过体量线
  name    篇名只能用汉字/字母/数字/空格/._-，不能带括号，不能以「-续」续命
  field   frontmatter 字段：P- 不写 priority/status；priority 必须是整数；规则篇必须 entry: true

用法：
  scripts/fact-check.py                # 全量，人读
  scripts/fact-check.py --json         # 全量，机器读
  scripts/fact-check.py -p R-笔记治理   # 只校一篇
  scripts/fact-check.py --strict       # 有漂移即 exit 1（给 cron 门禁用）
"""
from __future__ import annotations

import argparse
import json
import os
import re
import sys

NOTES = os.path.expanduser("~/.rumi/notes")
BUDGET_CHARS = 2000
# 与 src/agent/rule_notes.rs 逐字一致：块头 + 块尾 + 单条开销。字数按 char 计（汉字=1）。
PREAMBLE_HEADER = "## 规则笔记\n"
PREAMBLE_HINT = "需要全文时用 rumi_note 读。\n"
SUMMARY_MAX_CHARS = 80
ITEM_OVERHEAD = 2 + 1 + 1  # "- " + "：" + "\n"
R_LINE = 5 * 1024
P_LINE = 5 * 1024
OTHER_LINE = 8 * 1024
SIZE_TOL = 50

REF_RE = re.compile(r"`([RP]-[^`]*?)`")
NAME_OK_RE = re.compile(r"^[\u3400-\u9fff A-Za-z0-9._-]+$")
SIZE_CLAIM_RE = re.compile(r"([RP]-[^\s`（）()，、。]{2,40})`?[ 　]*[（(]?([\d,]{3,7})B")


def parse_front(text: str) -> dict[str, str]:
    if not text.startswith("---"):
        return {}
    out, key = {}, None
    for line in text.split("\n")[1:]:
        if line.strip() == "---":
            break
        m = re.match(r"^([A-Za-z_][\w-]*):\s*(.*)$", line)
        if m:
            key = m.group(1)
            out[key] = m.group(2).strip()
        elif key and line.startswith(" "):
            out[key] += " " + line.strip()
    return out


def load(directory: str) -> dict[str, dict]:
    notes = {}
    for name in sorted(os.listdir(directory)):
        if not name.endswith(".md"):
            continue
        path = os.path.join(directory, name)
        with open(path, encoding="utf-8") as fh:
            text = fh.read()
        stem = name[:-3]
        notes[stem] = {
            "stem": stem,
            "path": path,
            "bytes": os.path.getsize(path),
            "text": text,
            "fm": parse_front(text),
            "archived": stem.startswith("Archive-"),
        }
    return notes


def is_placeholder(name: str) -> bool:
    return (
        name in ("R-", "P-")
        or "*" in name
        or "<" in name
        or name.endswith("-")
        or name.startswith("R-x")
    )


def check_refs(notes: dict) -> list[dict]:
    out = []
    for stem, note in notes.items():
        if note["archived"]:
            continue
        for i, line in enumerate(note["text"].split("\n"), 1):
            if "→" in line:
                continue  # 改名/合并记录，指名旧篇是正文事实
            for m in REF_RE.finditer(line):
                ref = m.group(1).strip()
                if is_placeholder(ref):
                    continue
                if ref in notes:
                    continue
                if ref.endswith(".md") and ref[:-3] in notes:
                    continue
                out.append({"kind": "ref", "note": stem,
                            "detail": f"{stem}:{i} 引用的笔记不存在：{ref}"})
    return out


def check_sizes(notes: dict) -> list[dict]:
    out = []
    for stem, note in notes.items():
        if note["archived"]:
            continue
        for i, line in enumerate(note["text"].split("\n"), 1):
            for m in SIZE_CLAIM_RE.finditer(line):
                ref, claimed = m.group(1).strip(), int(m.group(2).replace(",", ""))
                target = notes.get(ref) or notes.get(ref[:-3]) if ref.endswith(".md") else notes.get(ref)
                if not target:
                    continue
                if abs(target["bytes"] - claimed) > SIZE_TOL:
                    out.append({"kind": "size", "note": stem, "ref": ref,
                                "detail": f"{stem}:{i} 写 {claimed}B，实际 {target['bytes']}B"})
    return out


def priority_of(note: dict) -> int:
    """坏值/缺省都当 0，与 hub 侧行为一致，不让一个坏字段把整次校准打断。"""
    raw = str(note["fm"].get("priority") or "0").strip()
    return int(raw) if raw.lstrip("-").isdigit() else 0


def clip_summary(text: str) -> str:
    """复刻 rule_notes::clip：空白折叠，超长取 79 字加省略号（共 80 字）。"""
    trimmed = " ".join(text.split())
    if len(trimmed) <= SUMMARY_MAX_CHARS:
        return trimmed
    return trimmed[: SUMMARY_MAX_CHARS - 1] + "…"


def omitted_line(omitted: int) -> str:
    return f"另有 {omitted} 条未展示。\n" if omitted else ""


def check_budget(notes: dict, show: bool = False) -> tuple[list[dict], dict]:
    """按 hub 真实渲染逐条试放：块头+块尾+「- 名：摘要\n」+「另有 N 条未展示」。

    上一版按每条 +3 算、且漏了块尾省略行，实测把「28 条全进」报成了 1977 字，
    而 hub 自己报「1 条不进开场」——差 25 字。预算必须逐字复刻，否则这道门禁是假绿。
    """
    rules = [n for n in notes.values()
             if n["stem"].startswith("R-") and not n["archived"] and n["fm"].get("summary")]
    rules.sort(key=lambda n: (-priority_of(n), n["stem"]))
    total = len(PREAMBLE_HEADER) + len(PREAMBLE_HINT)
    kept: list[str] = []
    for n in rules:
        omitted_if_take = len(rules) - (len(kept) + 1)
        cost = len(n["stem"]) + len(clip_summary(n["fm"]["summary"])) + ITEM_OVERHEAD
        candidate = total + cost + len(omitted_line(omitted_if_take))
        if candidate > BUDGET_CHARS:
            break
        total += cost
        kept.append(n["stem"])
    omitted = len(rules) - len(kept)
    chars = total + len(omitted_line(omitted))
    info = {"rules": len(rules), "kept": len(kept), "chars": chars,
            "left": BUDGET_CHARS - chars, "dropped": [n["stem"] for n in rules[len(kept):]]}
    out = []
    if omitted:
        out.append({"kind": "budget", "note": "-",
                    "detail": f"注入丢 {omitted} 条：{'、'.join(info['dropped'])}"})
    if show:
        print(f"[budget] 规则 {len(rules)} 条，进开场 {len(kept)} 条，占 {chars}/{BUDGET_CHARS} 字，余 {info['left']}")
        if omitted:
            print(f"[budget] 被丢：{'、'.join(info['dropped'])}")
    return out, info


def check_shape(notes: dict) -> list[dict]:
    out = []
    for stem, note in notes.items():
        if note["archived"]:
            continue
        limit = R_LINE if stem.startswith("R-") else (P_LINE if stem.startswith("P-") else OTHER_LINE)
        if note["bytes"] > limit:
            out.append({"kind": "shape", "note": stem,
                        "detail": f"{stem} {note['bytes']}B 超 {limit // 1024}KB 线"})
        if stem.startswith(("R-", "P-")) and not note["fm"].get("date"):
            out.append({"kind": "meta", "note": stem, "detail": f"{stem} 缺 date:"})
        if stem.startswith("P-") and not note["fm"].get("summary"):
            out.append({"kind": "meta", "note": stem, "detail": f"{stem} 缺 summary:"})
    return out


def check_names(notes: dict) -> list[dict]:
    out = []
    for stem, note in notes.items():
        if note["archived"]:
            continue
        if not NAME_OK_RE.match(stem):
            bad = "".join(sorted({ch for ch in stem if not NAME_OK_RE.match(ch)}))
            out.append({"kind": "name", "note": stem,
                        "detail": f"{stem} 篇名含非法字符「{bad}」（只允许汉字/字母/数字/空格/._-）"})
        if stem.endswith("-续"):
            out.append({"kind": "name", "note": stem,
                        "detail": f"{stem} 以「-续」续命，应按概念拆成各自一篇"})
    return out


def check_fields(notes: dict) -> list[dict]:
    out = []
    for stem, note in notes.items():
        if note["archived"]:
            continue
        fm = note["fm"]
        if stem.startswith("P-") and "priority" in fm:
            out.append({"kind": "field", "note": stem,
                        "detail": f"{stem} 写了 priority（那是 R- 的注入权重，P- 不参与注入）"})
        if "priority" in fm and not fm["priority"].isdigit():
            out.append({"kind": "field", "note": stem,
                        "detail": f"{stem} priority 不是整数：{fm['priority']}"})
        if stem.startswith("R-") and fm.get("summary") and not fm.get("entry"):
            out.append({"kind": "field", "note": stem,
                        "detail": f"{stem} 有 summary 却没 entry: true（规则篇也该进词条库）"})
    return out


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("-d", "--dir", default=NOTES)
    ap.add_argument("-p", "--note", help="只校这一篇（文件名去掉 .md）")
    ap.add_argument("--json", action="store_true")
    ap.add_argument("--budget", action="store_true", help="打印注入预算明细")
    ap.add_argument("--strict", action="store_true", help="有漂移就 exit 1")
    args = ap.parse_args()

    notes = load(args.dir)
    if args.note:
        keep = {args.note}
        notes = {k: v for k, v in notes.items() if k in keep or not v["archived"]}
    findings = (check_refs(notes) + check_sizes(notes) + check_shape(notes)
                + check_names(notes) + check_fields(notes))
    budget_findings, info = check_budget(notes, show=args.budget)
    findings += budget_findings

    if args.json:
        print(json.dumps({"findings": findings, "budget": info}, ensure_ascii=False, indent=2))
    else:
        by_kind: dict[str, list[dict]] = {}
        for f in findings:
            by_kind.setdefault(f["kind"], []).append(f)
        print(f"笔记 {len(notes)} 篇｜注入 {info['kept']}/{info['rules']} 条 {info['chars']}/{BUDGET_CHARS} 字"
              f"｜漂移 {len(findings)} 处")
        for kind in ("ref", "size", "budget", "shape", "meta", "name", "field"):
            for f in by_kind.get(kind, []):
                print(f"  [{kind}] {f['detail']}")
    return 1 if (args.strict and findings) else 0


if __name__ == "__main__":
    sys.exit(main())
