#!/usr/bin/env bash
# prepare-local-model.sh — rumi 本地模型前置准备（macOS Apple Silicon）
#
# 对应 docs/local-first-workflow-*.md 与 src/local_intent.rs：
#   推理走本机 loopback Ollama HTTP API（默认 127.0.0.1:11434，/api/chat）
# 本脚本只做「进入离线工作流之前」的安装与冒烟；不拉大模型除非显式 --pull。
#
# 用法：
#   ./scripts/prepare-local-model.sh              # 装依赖 + 起服务 + 冒烟
#   ./scripts/prepare-local-model.sh --pull qwen2.5:3b
#   ./scripts/prepare-local-model.sh --check-only
#   ./scripts/prepare-local-model.sh --write-intent-config qwen2.5:3b
#
# 环境（可选）：
#   RUMI_DATA          默认 ~/.rumi（写 local-intent.json 时用）
#   HOMEBREW_*         已设国内镜像则沿用；未设且能检测到大陆网络时用中科大瓶
#   OLLAMA_HOST        默认 127.0.0.1:11434
set -euo pipefail

CHECK_ONLY=0
PULL_MODEL=""
WRITE_INTENT=""
OLLAMA_HOST="${OLLAMA_HOST:-127.0.0.1:11434}"
RUMI_DATA="${RUMI_DATA:-$HOME/.rumi}"
BREW_MIRROR_DEFAULT="https://mirrors.ustc.edu.cn/homebrew-bottles"
LOG_PREFIX="[prepare-local-model]"

log()  { printf '%s %s\n' "$LOG_PREFIX" "$*"; }
die()  { printf '%s ERROR: %s\n' "$LOG_PREFIX" "$*" >&2; exit 1; }
have() { command -v "$1" >/dev/null 2>&1; }

usage() {
  sed -n '2,20p' "$0" | sed 's/^# \{0,1\}//'
  exit "${1:-0}"
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --check-only) CHECK_ONLY=1; shift ;;
    --pull) PULL_MODEL="${2:-}"; [[ -n "$PULL_MODEL" ]] || die "--pull 需要模型名"; shift 2 ;;
    --write-intent-config) WRITE_INTENT="${2:-}"; [[ -n "$WRITE_INTENT" ]] || die "--write-intent-config 需要模型名"; shift 2 ;;
    -h|--help) usage 0 ;;
    *) die "未知参数: $1（见 --help）" ;;
  esac
done

require_macos_arm() {
  [[ "$(uname -s)" == Darwin ]] || die "仅支持 macOS"
  [[ "$(uname -m)" == arm64 ]] || die "仅支持 Apple Silicon（arm64）。当前: $(uname -m)"
  local mem_gb
  mem_gb=$(( $(sysctl -n hw.memsize) / 1024 / 1024 / 1024 ))
  log "机器: $(sysctl -n machdep.cpu.brand_string), 统一内存约 ${mem_gb} GiB"
  if (( mem_gb < 16 )); then
    log "警告: 内存 < 16 GiB，本地工作流建议至少 16 GiB；大模型可能 OOM"
  fi
}

ensure_brew_mirrors_hint() {
  if [[ -z "${HOMEBREW_BOTTLE_DOMAIN:-}" ]]; then
    export HOMEBREW_BOTTLE_DOMAIN="$BREW_MIRROR_DEFAULT"
    export HOMEBREW_API_DOMAIN="${HOMEBREW_API_DOMAIN:-https://mirrors.ustc.edu.cn/homebrew-bottles/api}"
    log "未检测到 Homebrew 镜像，临时使用 USTC bottle/API 镜像"
  else
    log "沿用 HOMEBREW_BOTTLE_DOMAIN=$HOMEBREW_BOTTLE_DOMAIN"
  fi
}

ensure_homebrew() {
  if have brew; then
    log "Homebrew: $(brew --prefix)"
    return
  fi
  die "未找到 brew。请先安装 Homebrew：https://brew.sh （国内可用清华大学/中科大安装脚本镜像）"
}

install_ollama() {
  if have ollama; then
    log "已有 ollama: $(command -v ollama) ($(ollama --version 2>/dev/null | head -1 || echo unknown))"
    return
  fi
  if [[ -x /Applications/Ollama.app/Contents/Resources/ollama ]]; then
    log "发现 Ollama.app，把 CLI 链到 /usr/local/bin（需写权限）或加入 PATH"
    export PATH="/Applications/Ollama.app/Contents/Resources:$PATH"
    if have ollama; then return; fi
  fi
  log "安装 Ollama（brew install --cask ollama）…"
  brew install --cask ollama
  export PATH="/Applications/Ollama.app/Contents/Resources:$PATH"
  have ollama || die "安装后仍找不到 ollama，请打开一次 Ollama.app 或检查 PATH"
}

# 本地工作流偶发从源码编 llama.cpp / 依赖探测用；不强制拉模型。
install_build_helpers() {
  local pkgs=()
  for p in cmake ninja pkg-config git curl; do
    if ! brew list --formula "$p" >/dev/null 2>&1; then
      pkgs+=("$p")
    fi
  done
  if ((${#pkgs[@]})); then
    log "安装构建辅助: ${pkgs[*]}"
    brew install "${pkgs[@]}"
  else
    log "构建辅助已齐: cmake ninja pkg-config git curl"
  fi
}

start_ollama() {
  if curl -fsS --max-time 2 "http://${OLLAMA_HOST}/api/tags" >/dev/null 2>&1; then
    log "Ollama 已在监听 http://${OLLAMA_HOST}"
    return
  fi
  if [[ -d /Applications/Ollama.app ]]; then
    log "启动 Ollama.app…"
    open -a Ollama || true
  fi
  # CLI 兜底：无 GUI 会话时用 serve
  if ! pgrep -qx ollama && ! pgrep -f 'Ollama' >/dev/null 2>&1; then
    log "后台启动 ollama serve…"
    nohup ollama serve >/tmp/ollama-serve.log 2>&1 &
  fi
  local i
  for i in $(seq 1 30); do
    if curl -fsS --max-time 2 "http://${OLLAMA_HOST}/api/tags" >/dev/null 2>&1; then
      log "Ollama 就绪: http://${OLLAMA_HOST}"
      return
    fi
    sleep 1
  done
  die "30s 内未能连上 http://${OLLAMA_HOST}（见 /tmp/ollama-serve.log）"
}

smoke_api() {
  log "冒烟: GET /api/tags"
  curl -fsS --max-time 5 "http://${OLLAMA_HOST}/api/tags" | head -c 400
  printf '\n'
  # rumi local_intent 走 /api/chat；无模型时只检查端点是否拒绝得体
  local code
  code=$(curl -sS -o /tmp/ollama-chat-smoke.json -w '%{http_code}' --max-time 5 \
    -H 'Content-Type: application/json' \
    -d '{"model":"__rumi_smoke_missing__","messages":[{"role":"user","content":"ping"}],"stream":false}' \
    "http://${OLLAMA_HOST}/api/chat" || true)
  log "POST /api/chat（故意不存在的模型）HTTP ${code}（期望 4xx，证明路由活着）"
}

pull_model() {
  local name="$1"
  log "拉取模型: $name（可能较大，需外网；完成后才能真正离线）"
  ollama pull "$name"
  log "已拉取: $name"
}

write_intent_config() {
  local name="$1"
  mkdir -p "$RUMI_DATA"
  local path="$RUMI_DATA/local-intent.json"
  if [[ -f "$path" ]]; then
    log "已存在 $path，不覆盖。需要手改 model 字段为: $name"
    return
  fi
  printf '%s\n' "{\"model\":\"${name}\",\"address\":\"${OLLAMA_HOST}\",\"timeout_ms\":1500}" >"$path"
  chmod 600 "$path"
  log "已写 $path"
}

print_summary() {
  cat <<EOF

$LOG_PREFIX 完成摘要
  Ollama API : http://${OLLAMA_HOST}
  rumi 意图  : ${RUMI_DATA}/local-intent.json（可选，--write-intent-config <model>）
  协议约定   : POST /api/chat（见 src/local_intent.rs）
  文档       : docs/local-first-workflow-requirements.md FR-1/FR-6
  下一步建议 :
    1) ./scripts/prepare-local-model.sh --pull qwen2.5:3b
    2) ./scripts/prepare-local-model.sh --write-intent-config qwen2.5:3b
    3) rumi 进房后验证本地意图分类；大模型再按内存选量化档
EOF
}

main() {
  require_macos_arm
  if (( CHECK_ONLY )); then
    have brew && log "brew: ok" || log "brew: missing"
    have ollama && log "ollama: $(ollama --version 2>/dev/null | head -1)" || log "ollama: missing"
    if curl -fsS --max-time 2 "http://${OLLAMA_HOST}/api/tags" >/dev/null 2>&1; then
      log "api: up"
      ollama list 2>/dev/null || true
    else
      log "api: down"
    fi
    [[ -f "$RUMI_DATA/local-intent.json" ]] && log "intent-config: $RUMI_DATA/local-intent.json" || log "intent-config: absent"
    exit 0
  fi

  ensure_brew_mirrors_hint
  ensure_homebrew
  install_build_helpers
  install_ollama
  start_ollama
  smoke_api
  if [[ -n "$PULL_MODEL" ]]; then
    pull_model "$PULL_MODEL"
  fi
  if [[ -n "$WRITE_INTENT" ]]; then
    write_intent_config "$WRITE_INTENT"
  fi
  print_summary
}

main
