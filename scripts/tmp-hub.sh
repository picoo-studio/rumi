#!/usr/bin/env bash
# tmp-hub.sh — 一条命令起停「隔离 data 目录的临时 hub + runner」，用于端到端验收自测。
#
# 用法：
#   scripts/tmp-hub.sh [--bin <rumi>] [--port <端口>] -- <要执行的命令...>
#
# 在一个 mktemp 出来的空数据目录里起 hub 与 runner，等 hub 端口可连后执行命令，
# 命令退出（无论成败）就收掉两个进程并删除临时目录。不 poll、不 sleep。
# 传给命令的环境变量：
#   RUMI_DATA           临时数据目录
#   RUMI_TMP_HUB_PORT   hub 端口（默认每次取一个空闲端口）
#   RUMI_TMP_HUB_TOKEN  hub token
#   RUMI_TMP_HUB_URL    http://127.0.0.1:<port>
#   RUMI_TMP_HUB_LOG    hub / runner 合一的日志文件
#
# rumi 可执行文件查找顺序：--bin > RUMI_BIN > PATH 里的 rumi > 仓内 target/release/rumi、
# target/debug/rumi。跑当前分支的改动时用 --bin 或 RUMI_BIN 指到那份构建产物。
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN="${RUMI_BIN:-}"
PORT="${RUMI_TMP_HUB_PORT:-}"
while [ $# -gt 0 ]; do
  case "$1" in
    --bin) BIN="${2:?--bin 需要一个路径}"; shift 2 ;;
    --port) PORT="${2:?--port 需要一个端口}"; shift 2 ;;
    -h|--help) sed -n '2,16p' "$0"; exit 0 ;;
    --) shift; break ;;
    *) break ;;
  esac
done
if [ $# -eq 0 ]; then
  echo "用法：$0 [--bin <rumi>] [--port <端口>] -- <命令...>" >&2
  exit 2
fi

if [ -z "$BIN" ]; then
  for cand in "$(command -v rumi 2>/dev/null || true)" "$ROOT/target/release/rumi" "$ROOT/target/debug/rumi"; do
    if [ -n "$cand" ] && [ -x "$cand" ]; then BIN="$cand"; break; fi
  done
fi
[ -n "$BIN" ] && [ -x "$BIN" ] || { echo "找不到 rumi 可执行文件，用 --bin 或 RUMI_BIN 指定" >&2; exit 2; }

if [ -z "$PORT" ]; then
  PORT=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')
fi

DATA=$(mktemp -d "${TMPDIR:-/tmp}/rumi-tmphub.XXXXXX")
LOG="$DATA/tmp-hub.log"
TOKEN="tmp-hub-token"
HUB_PID=""
RUNNER_PID=""
cleanup() {
  [ -n "$RUNNER_PID" ] && kill "$RUNNER_PID" 2>/dev/null || true
  [ -n "$HUB_PID" ] && kill "$HUB_PID" 2>/dev/null || true
  wait 2>/dev/null || true
  rm -rf "$DATA"
}
trap cleanup EXIT

"$BIN" serve --data "$DATA" --host 127.0.0.1 --port "$PORT" --token "$TOKEN" >"$LOG" 2>&1 &
HUB_PID=$!

# 等端口可连：用 python 探，不用 sleep。
if ! python3 - "$PORT" <<'PY'
import socket, sys, time
port = int(sys.argv[1])
deadline = time.time() + 15
while time.time() < deadline:
    try:
        socket.create_connection(("127.0.0.1", port), 0.2).close()
        sys.exit(0)
    except OSError:
        time.sleep(0.05)
sys.exit(1)
PY
then
  echo "临时 hub 没能在 15s 内起来（端口 $PORT），日志末尾：" >&2
  tail -n 20 "$LOG" >&2 || true
  exit 1
fi

"$BIN" runner --data "$DATA" --host 127.0.0.1 --port "$PORT" --token "$TOKEN" >>"$LOG" 2>&1 &
RUNNER_PID=$!

export RUMI_DATA="$DATA"
export RUMI_TMP_HUB_PORT="$PORT"
export RUMI_TMP_HUB_TOKEN="$TOKEN"
export RUMI_TMP_HUB_URL="http://127.0.0.1:$PORT"
export RUMI_TMP_HUB_LOG="$LOG"

set +e
"$@"
code=$?
set -e
exit "$code"
