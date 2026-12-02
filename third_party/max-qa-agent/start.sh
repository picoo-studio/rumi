#!/bin/sh
set -eu

REPO_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
cd "$REPO_DIR"

# 自动定位本机 Go 工具链（兼容常见安装路径）
if ! command -v go >/dev/null 2>&1; then
  for candidate in \
    "/usr/local/go/bin" \
    "/opt/homebrew/bin" \
    "${HOME}/go/bin" \
    "${HOME}/sdk/go/bin" \
    "${REPO_DIR}/../go/bin"
  do
    if [ -x "${candidate}/go" ]; then
      PATH="${candidate}:${PATH}"
      export PATH
      break
    fi
  done
fi

if ! command -v go >/dev/null 2>&1; then
  echo "未检测到 Go 环境，请先安装 Go 1.26.8+（https://go.dev/dl/）后再运行 ./start.sh" >&2
  exit 1
fi

# 自动补齐本地 MCP 可执行权限，并在 macOS 下移除下载隔离属性
chmod +x ./tools/android-mcp/android-mcp ./tools/android-mcp/android-mcp-darwin-* ./tools/android-mcp/android-mcp-linux-* 2>/dev/null || true
chmod +x ./tools/*/*mcp 2>/dev/null || true
if [ "$(uname -s 2>/dev/null || echo unknown)" = "Darwin" ] && command -v xattr >/dev/null 2>&1; then
  xattr -dr com.apple.quarantine ./tools 2>/dev/null || true
fi

echo "正在启动 MAX QA Agent 工作台（首次运行将在浏览器自动弹出一键初始化配置向导）..."
exec go run ./cmd -config config.json -open
