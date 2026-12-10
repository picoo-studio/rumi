#!/usr/bin/env python3
"""笔记事实校准：把笔记里的可反驳断言和真实状态对一遍。

只读。检查项：
  ref     笔记引用是否存在：反引号内的 R-/P-/Archive-，以及正文裸写的 Archive- 篇名
          （通配、Archive-<..> 占位与「Archive-缺陷台账」式前缀枚举不算引用）
  size    文中写的字节数（如 `R-x` 2711B）与文件实际大小是否一致
  budget  开场注入的篇数/字数；大纲和摘要还查是否超预算（见 --budget）
  shape   笔记元数据与体量线
  name    篇名只能用汉字/字母/数字/空格/._-，不能带括号，不能以「-续」续命
  field   frontmatter 字段：P- 不写 priority/status；priority 必须是整数；规则篇必须 entry: true
  section 大纲模式下，检查章节是否会进开场
  assert  登记过的可重算断言（笔记原文 ＋ 一条命令 ＋ 期望输出）重算一遍
  compact 上下文回收是否真在发生（--compact，数转写里的 rig.memory 事件）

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
import subprocess
import sys
import time

NOTES = os.path.expanduser("~/.rumi/notes")
REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ASSERTIONS = os.path.expanduser("~/.rumi/log/fact-check/assertions.json")
BUDGET_FALLBACK = 2200
# 运行期取值先 ~/.rumi/rumi.config.json 的 runtime 节，其次 ~/.rumi/llm.json：hub 先读配置、
# 没配才用源码常量。这里按同一顺序取值，否则校准和实跑两套数——2026-12-06 就报过
# 「14/17 篇 5596/5600」，而实际是「9 篇 1978/2000」。
CONFIG_SOURCES = (
    os.path.expanduser("~/.rumi/rumi.config.json"),
    os.path.expanduser("~/.rumi/llm.json"),
)


def config_raw(key: str):
    """按 rumi 的读法取一个 runtime 字段：新文件优先、其次 llm.json；读不到返回 None。"""
    for path in CONFIG_SOURCES:
        try:
            with open(path, encoding="utf-8") as fh:
                doc = json.load(fh)
        except (OSError, ValueError):
            continue
        if not isinstance(doc, dict):
            continue
        runtime = doc.get("runtime")
        if isinstance(runtime, dict):
            doc = runtime
        if key in doc:
            return doc[key]
    return None


def config_value(key: str):
    """配置里的整数值；读不到或类型不对返回 None（bool 是 int 子类，要挡掉）。"""
    value = config_raw(key)
    if isinstance(value, bool) or not isinstance(value, int):
        return None
    return value


def constant_value(name: str, fallback: int) -> int:
    """源码常量：配置没写时的缺省，与 local_model.rs 同值。"""
    path = os.path.join(REPO, "src/agent/local_model.rs")
    try:
        with open(path, encoding="utf-8") as fh:
            text = fh.read()
    except OSError:
        return fallback
    m = re.search(rf"{name}: u64 = ([\d_]+)", text)
    if not m:
        return fallback
    return int(m.group(1).replace("_", ""))


def budget_chars() -> int:
    """注入预算：配置优先，其次源码常量，都不行才用兜底。"""
    value = config_value("rule_notes_preamble_max_chars")
    if value is not None:
        return value
    return constant_value("DEFAULT_RULE_NOTES_PREAMBLE_MAX_CHARS", BUDGET_FALLBACK)


# 必过段下限：开场里 priority ≥ 这一档的篇被丢才算事故，其余是设计的尾部丢弃。
MUST_PASS_PRIORITY = 49

BUDGET_CHARS = budget_chars()
# 与 src/agent/rule_notes.rs 逐字一致：块头 + 块尾 + 单条开销。字数按 char 计（汉字=1）。
PREAMBLE_HEADER = "## 规则笔记\n"
PREAMBLE_HINT = "每篇一节，条目取正文 `##` 章节；判据细节用 rumi_note 读全文。\n"
SUMMARY_MAX_CHARS = 80
def section_lead_max() -> int:
    """章节首句截断：配置优先，其次源码常量。"""
    value = config_value("rule_notes_section_lead_max_chars")
    if value is not None:
        return value
    return constant_value("DEFAULT_RULE_NOTES_SECTION_LEAD_MAX_CHARS", 0)


def preamble_mode() -> str:
    """与 hub 一致，默认使用完整正文。"""
    value = str(config_raw("rule_notes_preamble_mode") or "").strip().lower()
    return value if value in ("outline", "summary") else "full"


SECTION_LEAD_MAX = section_lead_max()
PREAMBLE_MODE = preamble_mode()
SECTION_TITLE_MAX = 70
CHINESE_NUMERALS = "一二三四五六七八九十"
RETIRED_STATUS = {"archived", "archive", "obsolete", "void", "voided", "retired", "deprecated", "cancelled",
                  "canceled", "作废", "已作废", "已归档", "归档"}
R_LINE = 8 * 1024  # R- 与 P- 同为 8KB
P_LINE = 8 * 1024
OTHER_LINE = 8 * 1024
SIZE_TOL = 50

# 反引号引用：R-/P- 与 Archive- 都要查。Archive- 漏查过一次——8 处指向
# 不存在的归档篇，fact-check 报 0 漂移，等于门禁没盖到收口那一层。
REF_RE = re.compile(r"`((?:[RP]|Archive)-[^`]*?)`")
# 裸写的 Archive- 名（无反引号）同样算引用：会话来源行就是这种写法。
ARCHIVE_BARE_RE = re.compile(r"(?<!`)(Archive-[^\s`（）()「」『』，,、。；;:｜|\[\]]+)")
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


def is_front_enum(ref: str, notes: dict) -> bool:
    """裸写的「Archive-缺陷台账」这类前缀枚举：恰好是某篇名的开头，按写法放过，不算死链。"""
    return any(stem.startswith(ref) for stem in notes)


def check_refs(notes: dict) -> list[dict]:
    out = []
    for stem, note in notes.items():
        if note["archived"]:
            continue
        for i, line in enumerate(note["text"].split("\n"), 1):
            if "→" in line:
                continue  # 改名/合并记录，指名旧篇是正文事实
            seen: set[str] = set()  # 反引号与裸写会重报同一个篇名
            cands = [(m.group(1), False) for m in REF_RE.finditer(line)]
            cands += [(m.group(1), True) for m in ARCHIVE_BARE_RE.finditer(line)]
            for cand, bare in cands:
                ref = cand.strip().strip("「」『』").rstrip(".")  # 全角括注与句末点不算篇名
                if ref in seen:
                    continue
                seen.add(ref)
                if is_placeholder(ref):
                    continue
                if bare and is_front_enum(ref, notes):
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


def omitted_line(names: list[str]) -> str:
    """块尾点名：只写条数模型不知道该读哪篇，等于那几条不存在。"""
    if not names:
        return ""
    return f"另有 {len(names)} 篇未展示：{'、'.join(names)}。\n"


def _is_index_section(title: str) -> bool:
    """与 rule_notes.rs::is_index_section 同判据：只收「序号＋概念」章节。"""
    text = title.strip()
    if not text:
        return False
    if text[0].isdigit():
        rest = text.lstrip("0123456789.")
    elif text[0] in CHINESE_NUMERALS:
        rest = text.lstrip(CHINESE_NUMERALS)
    else:
        return False
    return bool(rest.lstrip("、.． \u3000").strip())


def _lead_of(line: str, lead_max: int) -> str:
    """与 rule_notes.rs::lead_of 同判据：去列表符与强调标记，取第一个句号前，截 lead_max。"""
    if lead_max == 0:
        return ""
    body = line.strip()
    for marker in ("- ", "* ", "+ "):
        if body.startswith(marker):
            body = body[len(marker):].lstrip()
            break
    if ". " in body:
        head, rest = body.split(". ", 1)
        if head.isdigit():
            body = rest.lstrip()
    body = body.replace("**", "").replace("`", "")
    head = body.split("\u3002")[0]
    if len(head) < 6:
        head = body
    return clip_clause(head, lead_max)


def clip_clause(text: str, limit: int) -> str:
    """与 rule_notes::clip_clause 同判据：超长先回退到停顿标点，不在词中间切。"""
    trimmed = " ".join(text.split())
    if limit == 0 or not trimmed:
        return ""
    if len(trimmed) <= limit:
        return trimmed
    stops = "，、；： "
    window = trimmed[:limit]
    pos = max((window.rfind(ch) for ch in stops), default=-1)
    if pos + 1 > limit // 2:
        return trimmed[:pos]
    return trimmed[: limit - 1] + "…"


def _sections(text: str, lead_max: int) -> list[tuple[str, str]]:
    """与 rule_notes.rs::sections_of 同判据：`## ` 开章节，非序号章节占位后滤掉。"""
    body = text
    if body.startswith("---"):
        parts = body.split("\n---", 1)
        if len(parts) == 2:
            body = parts[1]
    out: list[list[str]] = []
    for raw in body.splitlines():
        line = raw.rstrip()
        if line.startswith("## "):
            title = line[3:].strip()
            out.append([title if _is_index_section(title) else "", ""])
            continue
        if not out or out[-1][1]:
            continue
        text_line = line.strip()
        if not text_line or text_line.startswith("#") or text_line.startswith("|"):
            continue
        out[-1][1] = _lead_of(text_line, lead_max)
    return [(t, lead) for t, lead in out if t]


def clip_to(text: str, limit: int) -> str:
    """复刻 rule_notes::clip：空白折叠，超长取 limit-1 字加省略号。"""
    trimmed = " ".join(text.split())
    if len(trimmed) <= limit:
        return trimmed
    return trimmed[: limit - 1] + "…"


def check_budget(notes: dict, show: bool = False) -> tuple[list[dict], dict]:
    """全文只报体量，旧形态继续检查预算。"""
    rules = [n for n in notes.values()
             if n["stem"][:2].lower() == "r-" and len(n["stem"]) > 2
             and str(n["fm"].get("status", "")).strip().strip("'\"") not in RETIRED_STATUS]
    rules.sort(key=lambda n: (-priority_of(n), n["stem"]))
    if PREAMBLE_MODE == "full":
        bodies = [(n["stem"], _body_of(n["text"])) for n in rules]
        bodies = [(stem, body.rstrip("\r\n")) for stem, body in bodies if body.strip()]
        enabled = BUDGET_CHARS != 0
        text = PREAMBLE_HEADER + "".join(
            f"### {stem}\n{body}\n\n" for stem, body in bodies
        ) if enabled and bodies else ""
        info = {"rules": len(bodies), "kept": len(bodies) if enabled else 0,
                "chars": len(text), "left": None,
                "dropped": [] if enabled else [stem for stem, _ in bodies]}
        if show:
            print(f"[budget] 全文注入 {info['kept']}/{info['rules']} 篇，{info['chars']} 字"
                  + ("，不限字数" if enabled else "（已关闭）"))
        return [], info
    blocks: list[tuple[str, str, list[str]]] = []
    for n in rules:
        sections = [] if PREAMBLE_MODE == "summary" else _sections(n["text"], SECTION_LEAD_MAX)
        if sections:
            lines = []
            for title, lead in sections:
                text = f"{title}：{lead}" if lead else title
                lines.append(f"- {text}\n")
            blocks.append((n["stem"], f"### {n['stem']}\n", lines))
        elif n["fm"].get("summary"):
            lines = [f"- {clip_summary(n['fm']['summary'])}\n"]
            blocks.append((n["stem"], f"### {n['stem']}\n", lines))

    def render(taken: list[int]) -> str:
        out = PREAMBLE_HEADER
        for (_, head, lines), k in zip(blocks, taken):
            if k == 0:
                continue
            out += head + "".join(lines[:k])
        out += PREAMBLE_HINT
        out += omitted_line([stem for (stem, _, lines), k in zip(blocks, taken)
                             if k == 0 and lines])
        return out

    taken = [0] * len(blocks)
    if len(render(taken)) > BUDGET_CHARS:
        char_total = len(render(taken))
    else:
        for i, (_, _, lines) in enumerate(blocks):
            got = 0
            for k in range(1, len(lines) + 1):
                taken[i] = k
                if len(render(taken)) > BUDGET_CHARS:
                    taken[i] = got
                    break
                got = k
            taken[i] = got
            if got < len(lines):
                break
        char_total = len(render(taken))

    kept = [stem for (stem, _, _), k in zip(blocks, taken) if k]
    dropped = [stem for (stem, _, _), k in zip(blocks, taken) if not k]
    info = {"rules": len(blocks), "kept": len(kept), "chars": char_total,
            "left": BUDGET_CHARS - char_total, "dropped": dropped}
    out = []
    # 尾部丢篇是设计（块尾点名，模型按需 get），报成告警就变成每次都响的噪音。
    # 真事故只有一种：必过段（priority ≥ MUST_PASS_PRIORITY）被挤掉。
    must_dropped = [stem for stem in dropped
                    if priority_of(next(n for n in rules if n["stem"] == stem))
                    >= MUST_PASS_PRIORITY]
    if must_dropped:
        out.append({"kind": "budget", "note": "-",
                    "detail": f"注入丢必过篇 {len(must_dropped)} 篇：{'、'.join(must_dropped)}；"
                              f"预算 {BUDGET_CHARS} 字装不下，先并进同概念篇，不加篇"})
    elif not dropped and char_total * 10 > BUDGET_CHARS * 9:
        out.append({"kind": "budget", "note": "-",
                    "detail": f"注入 {char_total}/{BUDGET_CHARS} 字已过 90% 线（余 {info['left']} 字）："
                              f"新增规则先并进同概念篇，不先加篇"})
    if show:
        print(f"[budget] 可注入 {len(blocks)} 篇，进开场 {len(kept)} 篇，占 {char_total}/{BUDGET_CHARS} 字，余 {info['left']}")
        if dropped:
            print(f"[budget] 被丢：{'、'.join(dropped)}")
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


def check_assertions(notes: dict, path: str = ASSERTIONS) -> list[dict]:
    """重算登记过的断言：笔记里那句结论，配一条命令，对一次。

    只认「可重算」的断言：结论能写成一句原文、真值能用一条命令取到。
    登记表缺省在 ~/.rumi/log/fact-check/assertions.json，条目形如
      {"note": "R-x", "says": "原文片段", "cmd": "命令", "want": "输出里必含", "why": "为什么"}
    """
    if not os.path.exists(path):
        return []
    try:
        with open(path, encoding="utf-8") as fh:
            items = json.load(fh)
    except (OSError, ValueError) as e:
        return [{"kind": "assert", "note": "-", "detail": f"断言登记表读不了：{e}"}]
    out = []
    for index, item in enumerate(items, 1):
        note, says = item.get("note"), (item.get("says") or "").strip()
        cmd, want = item.get("cmd"), str(item.get("want") or "")
        why = item.get("why") or f"第 {index} 条"
        if not (note and cmd and want):
            out.append({"kind": "assert", "note": "-",
                        "detail": f"断言登记第 {index} 条缺 note/cmd/want"})
            continue
        target = notes.get(note)
        if target is None:
            out.append({"kind": "assert", "note": note,
                        "detail": f"{why}：登记指向不存在的笔记 {note}"})
            continue
        if says and says not in target["text"]:
            out.append({"kind": "assert", "note": note,
                        "detail": f"{note} 里已找不到「{says}」，登记要更新（{why}）"})
            continue
        try:
            proc = subprocess.run(cmd, shell=True, cwd=REPO, capture_output=True,
                                  text=True, timeout=120)
        except subprocess.TimeoutExpired:
            out.append({"kind": "assert", "note": note, "detail": f"{why}：命令超时"})
            continue
        got = (proc.stdout + proc.stderr).strip()
        if want not in got:
            out.append({"kind": "assert", "note": note,
                        "detail": f"{why}：{note} 的断言漂了——命令输出 {got[:120]!r}，期望含 {want!r}"})
    return out


AGENTS = os.path.join(REPO, "agents")
DATA_AGENTS = os.path.expanduser("~/.rumi/agents")


def sha256_of(path: str) -> str:
    import hashlib

    with open(path, "rb") as fh:
        return hashlib.sha256(fh.read()).hexdigest()


# 不进开场是设计的 `##` 章节：出处、附注、背景不是判据。写在这里等于豁免，
# 别的非序号章节一律报，因为 hub 只收「序号＋概念」式章节名（rule_notes.rs::is_index_section）。
SECTION_PASSTHROUGH = {"来源", "附注", "背景"}


def _body_of(text: str) -> str:
    text = text.removeprefix("\ufeff")
    if text.startswith("---\n"):
        parts = text[4:].split("\n---\n", 1)
        if len(parts) == 2:
            return parts[1].lstrip("\r\n")
    return text


def check_sections(notes: dict) -> list[dict]:
    """章节是开场注入的唯一来源，三件事一起判：进不进得去、标题读不读得通、首句有没有。

    大纲模式默认只出章节标题（首句截断置 0）。所以：没有序号章节 → 整篇不进；标题带 `：`
    → 与渲染补的那个冒号串成三段；标题超 70 字 → 把同节其余判据挤出开场。判据写成
    散文段或 `1.` 列表，hub 不报错也不注入——这类漏没有声音，所以在这里数出来。

    合并前这两个检查各自一个 `check_sections`，同名后定义盖掉前定义，冒号与超长那套
    静默失效；现在合成一个函数，三套判据同轮生效。
    """
    out = []
    for stem, note in notes.items():
        if note["archived"] or not stem.startswith("R-"):
            continue
        if str(note["fm"].get("status", "")).strip() in RETIRED_STATUS:
            continue
        body = _body_of(note["text"])
        heads = [ln.rstrip()[3:].strip() for ln in body.splitlines() if ln.startswith("## ")]
        numbered = [h for h in heads if _is_index_section(h)]
        if not numbered:
            if note["fm"].get("summary"):
                out.append({"kind": "section", "note": stem,
                            "detail": f"{stem} 没有 `## 序号 概念` 章节，开场只注入一行 summary"
                                      f"（正文 {len(body)} 字不进）；改成分节即进开场"})
            elif len(body) > 600:
                out.append({"kind": "section", "note": stem,
                            "detail": f"{stem} 既无序号章节也无 summary：{len(body)} 字正文整篇不进开场"})
            continue
        for head in heads:
            if not _is_index_section(head):
                if head not in SECTION_PASSTHROUGH:
                    out.append({"kind": "section", "note": stem,
                                "detail": f"{stem} 的 `## {head}` 不是序号章节，开场不进："
                                          f"判据写在这里等于没写（要豁免就改名成 来源/附注/背景）"})
                continue
            # 序号章节进得了开场，标题本身就得能直接读：标题带上 `：` 会与渲染追加的
            # 那个冒号串成三段；超 70 字会把同节其余判据挤出开场，该拆节。
            if "\uff1a" in head or ":" in head:
                out.append({"kind": "section", "note": stem,
                            "detail": f"{stem} 的 `## {head}` 标题带冒号，渲染会串成三段"})
            if len(head) > SECTION_TITLE_MAX:
                out.append({"kind": "section", "note": stem,
                            "detail": f"{stem} 的 `## {head}` 标题 {len(head)} 字超 {SECTION_TITLE_MAX}，该拆节"})
        # 首句截断关掉时（lead_max == 0）本来就取不到首句，不是缺漏。
        for title, lead in _sections(note["text"], SECTION_LEAD_MAX):
            if SECTION_LEAD_MAX and not lead:
                out.append({"kind": "section", "note": stem,
                            "detail": f"{stem} 的 `## {title}` 没有首句（首行是空行/表格/标题），"
                                      f"开场只剩章节名"})
    return out


def clipped_leads(notes: dict) -> list[tuple[str, str, int]]:
    """首句超长被截的条目：`(篇, 章节, 原句字数)`。--budget 里报数，不当漂移。"""
    out = []
    for stem, note in notes.items():
        if note["archived"] or not stem.startswith("R-"):
            continue
        if str(note["fm"].get("status", "")).strip() in RETIRED_STATUS:
            continue
        for title, lead in _sections(note["text"], SECTION_LEAD_MAX):
            if lead.endswith("…"):
                out.append((stem, title, len(lead)))
    return out


def check_summary(notes: dict) -> list[dict]:
    """summary 是开场总览的唯一内容，写成什么样就注入什么样，除了长度。

    超过 80 字会被 hub 的 clip 静默截断（`src/agent/rule_notes.rs`），作者以为
    写了全文、模型只看到前 79 字——这是没有报错的一类漂移，所以在这里数。
    折叠空白后再数：多打空格、换行不影响截断结果。
    """
    out = []
    for stem, note in notes.items():
        if note["archived"] or not stem.startswith("R-"):
            continue
        raw = note["fm"].get("summary")
        if raw is None:
            continue  # 词条篇：不写 summary 就不进开场，合规
        text = " ".join(raw.split())
        if not text:
            out.append({"kind": "summary", "note": stem,
                        "detail": f"{stem} 的 summary 是空值：不进开场，等于这条规则不存在"})
            continue
        if len(text) > SUMMARY_MAX_CHARS:
            out.append({"kind": "summary", "note": stem,
                        "detail": f"{stem} 的 summary 写 {len(text)} 字，开场静默截到 "
                                  f"{SUMMARY_MAX_CHARS}，第 {SUMMARY_MAX_CHARS + 1} 字起没人看见"})
    return out


def check_agents(notes: dict, agents_dir: str = AGENTS,
                 data_dir: str = DATA_AGENTS) -> list[dict]:
    """开场总览是现算的，规则改名/合并后它自己就变，无需同步。

    会漂的是总览的引用面，三处脚本以前都没盖：
      1. `agents/*.md` 里手写的 `R-`／`P-` 篇名——改篇名漏同步，模型读到死链。
         笔记之间的引用归 check_refs，职责文档侧一直没人查。
      2. `{data}/agents/` 的副本——仓库删了/改名，副本留成悬空链接或旧实文件；
         `init_agent` 只建不清理，跑起来读的是过期职责文档。
      3. 仓库有、副本缺——新增 agents 文档没被 symlink，模型 read 不到。
    """
    out: list[dict] = []
    if not os.path.isdir(agents_dir):
        return out
    for name in sorted(os.listdir(agents_dir)):
        if not name.endswith(".md"):
            continue
        path = os.path.join(agents_dir, name)
        try:
            with open(path, encoding="utf-8") as fh:
                lines = fh.read().split("\n")
        except OSError:
            continue
        for i, line in enumerate(lines, 1):
            if "→" in line:
                continue  # 改名记录，指名旧篇是正文事实
            for m in REF_RE.finditer(line):
                ref = m.group(1).strip().strip("「」『』").rstrip(".")
                if is_placeholder(ref) or ref in notes or ref.removesuffix(".md") in notes:
                    continue
                out.append({"kind": "agent", "note": name,
                            "detail": f"agents/{name}:{i} 引用的笔记不存在：{ref}"})
    if not os.path.isdir(data_dir):
        return out
    copies = sorted(os.listdir(data_dir))
    for name in copies:
        copy, origin = os.path.join(data_dir, name), os.path.join(agents_dir, name)
        if not os.path.exists(origin):
            state = "悬空链接" if os.path.islink(copy) else "多余副本"
            out.append({"kind": "agent", "note": name,
                        "detail": f"{data_dir}/{name} 是{state}：仓库没有 agents/{name}，"
                                  f"init_agent 只建不清理"})
        elif not os.path.islink(copy) and sha256_of(copy) != sha256_of(origin):
            out.append({"kind": "agent", "note": name,
                        "detail": f"{data_dir}/{name} 是实文件且与仓库不同：应当 symlink，"
                                  f"跑起来读的是旧职责文档"})
    for name in sorted(os.listdir(agents_dir)):
        if name.endswith(".md") and name not in copies and os.path.isdir(data_dir):
            out.append({"kind": "agent", "note": name,
                        "detail": f"agents/{name} 没有同步到 {data_dir}：模型 read 不到"})
    return out


TURN_LOG = os.path.expanduser("~/.rumi/log/t")


def compact_stats(days: int) -> dict:
    """数上下文回收事件：trim 是便宜的轮内砍，compact 是付摘要的那一次。

    只看 `rig.memory` 事件，不解析别的行；按文件 mtime 框窗口，读不到就跳过。
    """
    cutoff = time.time() - days * 86400
    stats = {"days": days, "runs": 0, "trim": 0, "compact": 0, "tokens_before": []}
    for root, _dirs, files in os.walk(TURN_LOG):
        for name in files:
            path = os.path.join(root, name)
            try:
                if os.path.getmtime(path) < cutoff:
                    continue
                with open(path, encoding="utf-8", errors="replace") as fh:
                    lines = fh.readlines()
            except OSError:
                continue
            for line in lines:
                if '"rig.memory"' not in line:
                    continue
                try:
                    event = json.loads(line)
                except ValueError:
                    continue
                if event.get("type") != "rig.memory":
                    continue
                stats["runs"] += 1
                if event.get("compacted"):
                    stats["compact"] += 1
                if event.get("trimmed"):
                    stats["trim"] += 1
                before = event.get("tokens_before")
                if isinstance(before, int):
                    stats["tokens_before"].append(before)
    tokens = sorted(stats.pop("tokens_before"))
    if tokens:
        stats["p50_tokens_before"] = tokens[len(tokens) // 2]
        stats["max_tokens_before"] = tokens[-1]
    return stats


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("-d", "--dir", default=NOTES)
    ap.add_argument("-p", "--note", help="只校这一篇（文件名去掉 .md）")
    ap.add_argument("--json", action="store_true")
    ap.add_argument("--budget", action="store_true", help="打印注入预算明细")
    ap.add_argument("--strict", action="store_true", help="有漂移就 exit 1")
    ap.add_argument("--assertions", default=ASSERTIONS, help="断言登记表路径")
    ap.add_argument("--compact", type=int, nargs="?", const=7, default=None,
                    metavar="DAYS", help="数上下文回收事件（默认近 7 天）")
    args = ap.parse_args()

    notes = load(args.dir)
    if args.note:
        keep = {args.note}
        notes = {k: v for k, v in notes.items() if k in keep or not v["archived"]}
    findings = (check_refs(notes) + check_sizes(notes) + check_shape(notes)
                + check_names(notes) + check_fields(notes)
                + check_agents(notes)
                + check_assertions(notes, args.assertions))
    if PREAMBLE_MODE != "full":
        findings += check_summary(notes)
    if PREAMBLE_MODE == "outline":
        findings += check_sections(notes)
    budget_findings, info = check_budget(notes, show=args.budget)
    findings += budget_findings

    compact = compact_stats(args.compact) if args.compact is not None else None

    if args.json:
        body = {"findings": findings, "budget": info}
        if compact is not None:
            body["compact"] = compact
        print(json.dumps(body, ensure_ascii=False, indent=2))
    else:
        by_kind: dict[str, list[dict]] = {}
        for f in findings:
            by_kind.setdefault(f["kind"], []).append(f)
        size = f"{info['chars']} 字（全文）" if PREAMBLE_MODE == "full" else f"{info['chars']}/{BUDGET_CHARS} 字"
        print(f"笔记 {len(notes)} 篇｜注入 {info['kept']}/{info['rules']} 篇 {size}"
              f"｜漂移 {len(findings)} 处")
        if compact is not None:
            print(f"[compact] 近 {compact['days']} 天 rig.memory 事件 {compact['runs']} 次｜"
                  f"trim {compact['trim']}／compact {compact['compact']}｜"
                  f"输入 p50 {compact.get('p50_tokens_before', '-')} token"
                  f"／峰值 {compact.get('max_tokens_before', '-')} token")
        for kind in ("ref", "size", "budget", "shape", "meta", "name", "section",
                     "field", "summary", "agent", "assert"):
            for f in by_kind.get(kind, []):
                print(f"  [{kind}] {f['detail']}")
    return 1 if (args.strict and findings) else 0


if __name__ == "__main__":
    sys.exit(main())
