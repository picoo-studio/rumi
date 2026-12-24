#!/bin/sh
# 极简日志保养：替代已移除的内置 prune 调度。可交给 cron/launchd 定期跑。
# 用法：scripts/log-retention.sh [DATA_DIR]（默认 ~/.rumi）
set -eu
data=${1:-${RUMI_DATA:-$HOME/.rumi}}
log="$data/log"
[ -d "$log" ] || exit 0
days=${RUMI_LOG_RETENTION_DAYS:-14}
# 只收可再生/可删类，按 mtime 过期删除；不碰任务卡、cron、队列与聊天回放以外的持久数据。
for d in out t-archive plan archive; do
  [ -d "$log/$d" ] && find "$log/$d" -type f -mtime +"$days" -delete
done
# 整轮日志只删旧文件，保留当日；不碰 t/event。
if [ -d "$log/t" ]; then
  find "$log/t" -type f -mtime +"$days" ! -path "$log/t/event/*" -delete
fi
# 追加型 chat/index 超 8 MiB 时只留尾部 1 MiB。
for f in "$log/chat" "$log/index"; do
  [ -f "$f" ] || continue
  size=$(wc -c < "$f" | tr -d ' ')
  if [ "$size" -gt 8388608 ]; then
    tail -c 1048576 "$f" > "$f.tmp.$$" && mv "$f.tmp.$$" "$f"
  fi
done
