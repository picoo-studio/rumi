#!/bin/sh
# 一轮改动的验收入口（01-02 定）：一次跑完 cargo test 与 cargo clippy --all-targets。
#   scripts/gate.sh
# 退出码 0 = cargo test 全过 且 clippy warning 不超基线（不新增 warning）。
# 基线随 main 下移时改下面这一行；临时盖基线用 CLIPPY_MAX_WARN=14 scripts/gate.sh。
set -eu
cd "$(dirname "$0")/.."

CLIPPY_MAX_WARN=${CLIPPY_MAX_WARN:-14}
log=$(mktemp "${TMPDIR:-/tmp}/rumi-gate.XXXXXX")
trap 'rm -f "$log"' EXIT

if cargo test -q >"$log" 2>&1; then
    echo "ok   cargo test（$(grep -c '^test result: ' "$log" || true) 组全过）"
else
    echo "FAIL cargo test："
    tail -20 "$log"
    exit 1
fi

if ! cargo clippy --all-targets >"$log" 2>&1; then
    echo "FAIL cargo clippy 跑不起来："
    tail -20 "$log"
    exit 1
fi
w=$(grep -c '^warning' "$log" || true)
if [ "$w" -gt "$CLIPPY_MAX_WARN" ]; then
    echo "FAIL cargo clippy warnings=${w} 超过基线 ${CLIPPY_MAX_WARN}："
    grep -n '^warning' "$log" | head -20
    exit 1
fi
echo "ok   cargo clippy warnings=${w}（基线 ${CLIPPY_MAX_WARN}）"
