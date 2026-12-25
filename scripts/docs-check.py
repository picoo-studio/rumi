#!/usr/bin/env python3
"""Lightweight checks for repository documentation.

Checks:
- local Markdown links resolve to files in the repository;
- backticked repository source paths point at existing files/directories;
- key architectural symbols are still present in Rust sources;
- volatile/stale documentation artifacts stay out: source line numbers,
  per-file line counts, reading-depth metadata, retired cron wording.

Run from anywhere: python3 scripts/docs-check.py
"""

from __future__ import annotations

import re
import sys
from pathlib import Path
from urllib.parse import unquote

ROOT = Path(__file__).resolve().parents[1]

# Normative docs (the ones contributors and agents read first).
DOC_FILES = [
    ROOT / "README.md",
    ROOT / "AGENTS.md",
    ROOT / "docs/ARCHITECTURE.md",
    ROOT / "docs/GETTING-STARTED.md",
    ROOT / "docs/MAINTENANCE.md",
    *sorted((ROOT / "docs/architecture").glob("*.md")),
]

# Volatile or retired documentation artifacts. These are documentation rules,
# not a ban on the words appearing in runtime behaviour descriptions.
FORBIDDEN = [
    (re.compile(r"\.rs:\d+(?:-\d+)?"), "源码行号引用"),
    (re.compile(r"`:\d+(?:-\d+)?`"), "裸行号引用"),
    (re.compile(r"(?<![A-Za-z0-9_])L\d+(?![A-Za-z0-9_])"), "L 行号引用"),
    (re.compile(r"读取深度[：:]|覆盖率核对表|标行号|行号已对账|函数标大致行号|全文读取（|部分读取（|（约\s*\d+\s*[–\-]\s*\d+|测试（\d+ 个）|共 \d+ 个条目"), "审计/读取进度/数量元数据"),
    (re.compile(r"（\d+\s*行(?:，[^（）]*)?）"), "行数标注"),
    (re.compile(r"source=cron|到点建一张|每次运行建一张|调度成普通任务卡|调度普通任务卡"), "已下线的 cron 建卡口径"),
]

# 已下线口径：12-24／25 大清理移除的能力与子命令，不许再以现行能力写进文档。
# 说明性文字（明确写「已移除／已下线／不再」的行）放行，照 FORBIDDEN 的做法逐行判。
RETIRED_NOTE_RE = re.compile(r"已移除|已下线|已废弃|已退役|不再|移除")
RETIRED = [
    (re.compile(r"rumi_skill"), "已下线的 rumi_skill 工具"),
    (re.compile(r"rumi_reach"), "已下线的 rumi_reach 工具"),
    (re.compile(r"rumi_executor"), "已下线的 rumi_executor 工具"),
    (re.compile(r"rumi_dsbot|DS-Bot"), "已下线的 rumi_dsbot 工具"),
    (re.compile(r"rumi\s+worktree"), "已下线的 rumi worktree 子命令"),
    (re.compile(r"rumi\s+service"), "已下线的 rumi service 子命令"),
    (re.compile(r"rumi\s+channel"), "已下线的 rumi channel 子命令"),
    (re.compile(r"rumi\s+executor"), "已下线的 rumi executor 子命令"),
]

# Central invariants the architecture docs rely on. Renaming one of these is a
# cue to revisit the prose that explains it.
KEY_SYMBOLS = [
    "settle_done",
    "close_by_owner",
    "finalize_ready",
    "todos_all_checked",
    "delivery_declares_no_change",
    "maybe_finalize",
    "finish_inflight",
    "start_independent",
    "duplicate_submission",
    "merge_similar_task",
    "assign_checked",
    "reconcile_running_task_liveness",
    "settle_lost_task",
    "cron_tick",
    "cron_fire",
    "settle_cron_job",
    "apply_receipt_todos",
    "task_acceptance_assemble",
    "default_for_lane",
    "RUMI_SELFCHECK",
    "RUMI_COMMIT",
]

EXPECTED_DEFAULT_SESSION_TOOLS = [
    "rumi_task",
    "rumi_cron",
]

LINK_RE = re.compile(r"\[[^\]]+\]\(([^)\s]+)(?:\s+\"[^\"]*\")?\)")
PATH_RE = re.compile(r"^[A-Za-z0-9_.][A-Za-z0-9_./-]*(?:::[A-Za-z_][A-Za-z0-9_:]*)?$")
ROOT_PREFIXES = (
    "src/",
    "crates/",
    "docs/",
    "scripts/",
    "examples/",
    ".github/",
    ".cargo/",
)
ROOT_FILES = {"README.md", "AGENTS.md", "Cargo.toml", "build.rs", "Cargo.lock"}
SKIP_PATH_MARKERS = ("*", "{", "}", "<", ">", "...", "$", "…")
CALL_RE = re.compile(r"^([a-z_][A-Za-z0-9_]*)\(\)$")


def read_docs():
    for path in DOC_FILES:
        if not path.is_file():
            yield path, None
        else:
            yield path, path.read_text(encoding="utf-8")


def check_links(rel: str, text: str, errors: list[str]):
    checked = 0
    for lineno, line in enumerate(text.splitlines(), 1):
        prose = re.sub(r"`[^`\n]*`", "", line)
        for m in LINK_RE.finditer(prose):
            target = m.group(1).strip("<>")
            if not target or target.startswith(("#", "http://", "https://", "mailto:", "rumi-")):
                continue
            path_part = target.split("#", 1)[0]
            if not path_part:
                continue
            resolved = (ROOT / rel).parent / unquote(path_part)
            checked += 1
            if not resolved.exists():
                errors.append(f"{rel}:{lineno}: 本地链接目标不存在: {target}")
    return checked


def check_source_paths(rel: str, text: str, errors: list[str]):
    checked = 0
    for lineno, line in enumerate(text.splitlines(), 1):
        for span in re.findall(r"`([^`\n]+)`", line):
            token = span.strip()
            if any(mark in token for mark in SKIP_PATH_MARKERS):
                continue
            if not (token.startswith(ROOT_PREFIXES) or token in ROOT_FILES):
                continue
            m = PATH_RE.match(token)
            if not m:
                continue
            path_part = token.split("::", 1)[0].rstrip("/")
            if not path_part:
                continue
            checked += 1
            if not (ROOT / path_part).exists():
                errors.append(f"{rel}:{lineno}: 引用的仓库路径不存在: {token}")
    return checked


def check_forbidden(rel: str, text: str, errors: list[str]):
    for lineno, line in enumerate(text.splitlines(), 1):
        for pattern, label in FORBIDDEN:
            if pattern.search(line):
                errors.append(f"{rel}:{lineno}: {label}: {line.strip()[:120]}")
                break
        else:
            if RETIRED_NOTE_RE.search(line):
                continue
            for pattern, label in RETIRED:
                if pattern.search(line):
                    errors.append(f"{rel}:{lineno}: {label}: {line.strip()[:120]}")
                    break


def rust_sources():
    files = sorted((ROOT / "src").rglob("*.rs")) + sorted((ROOT / "crates").rglob("*.rs"))
    return files, "\n".join(p.read_text(encoding="utf-8") for p in files)


def check_symbols(errors: list[str]):
    files, source = rust_sources()
    for symbol in KEY_SYMBOLS:
        if symbol not in source:
            errors.append(f"关键符号不在源码中（文档需同步）: {symbol}")
    # Backticked zero-argument call names in docs should still exist as Rust functions.
    calls = set()
    for _, text in read_docs():
        if text is None:
            continue
        text = re.sub(r"```.*?```", "", text, flags=re.S)
        for span in re.findall(r"`([^`\n]+)`", text):
            m = CALL_RE.match(span.strip())
            if m:
                calls.add(m.group(1))
    for name in sorted(calls):
        if not re.search(r"\bfn\s+" + re.escape(name) + r"\b", source):
            errors.append(f"文档引用的函数不在源码中: {name}()")
    # Default session-lane allow-list is a product boundary stated in docs.
    perm = (ROOT / "src/security/perm.rs").read_text(encoding="utf-8")
    m = re.search(r"fn default_for_lane\(lane: Lane\) -> Policy \{.*?\n\}", perm, re.S)
    if not m:
        errors.append("未找到 default_for_lane，无法核对默认会话名单")
    else:
        for tool in EXPECTED_DEFAULT_SESSION_TOOLS:
            if f'"{tool}"' not in m.group(0):
                errors.append(f"默认会话工具名单缺少 {tool}（或源码语义已变，文档/检查需同步）")
    return len(KEY_SYMBOLS) + len(calls) + len(EXPECTED_DEFAULT_SESSION_TOOLS), len(files)


def main() -> int:
    errors: list[str] = []
    links = paths = 0
    doc_count = 0
    for path, text in read_docs():
        rel = path.relative_to(ROOT).as_posix()
        if text is None:
            errors.append(f"{rel}: 文件缺失")
            continue
        doc_count += 1
        links += check_links(rel, text, errors)
        paths += check_source_paths(rel, text, errors)
        check_forbidden(rel, text, errors)
    symbols, rust_files = check_symbols(errors)
    if errors:
        print(f"docs-check: {len(errors)} 个问题", file=sys.stderr)
        for e in errors:
            print("  - " + e, file=sys.stderr)
        return 1
    print(
        f"docs-check OK: {doc_count} 篇文档，{links} 个本地链接，{paths} 个仓库路径，"
        f"{symbols} 项符号/口径核对，{rust_files} 个 Rust 源文件"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
