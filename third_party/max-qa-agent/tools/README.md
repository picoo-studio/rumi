# 本地随附 MCP 工具说明

`tools/` 目录存放仓库随附的本地 MCP（Model Context Protocol）可执行程序、跨平台路由脚本与配套资源，供本机 `config.json` 的 `localMcp` 或外部 AI 客户端按需启用。

## 工具清单

| 目录与入口 | 支持平台 | 用途 | 常用启动参数 | 配套技能 |
| --- | --- | --- | --- | --- |
| `android-mcp/android-mcp`（及 `android-mcp.cmd`） | **全平台 6 架构**：macOS（`arm64`/`amd64`）、Linux（`arm64`/`amd64`）、Windows（`amd64`/`arm64`） | 连接本机 ADB 独占并控制 Android 设备、采集截图与 UI 快照；内置端侧辅助应用（同目录保留 `app-debug.apk` 留档） | `["-output-dir", "${SESSION_DIR}"]`（可选 `-state-dir`、`-adb`） | [`skills/android-mcp`](../skills/android-mcp/SKILL.md) |
| `app-trace-mcp/app-trace-mcp` | macOS `arm64` | 导入 `.max_trace` 性能追踪文件，分析热点、时间窗口、调用树与异步网络候选 | `["${SESSION_DIR}"]` | [`skills/app-trace-mcp`](../skills/app-trace-mcp/SKILL.md) |
| `business-code-mcp/business-code-mcp` | macOS `arm64` | 业务代码检索与上下文辅助 | `["--work-dir", "${SESSION_DIR}"]` | 按任务按需调用 |
| `app-execution-mcp/app-execution-mcp` | macOS `arm64`（旧版留档） | 旧版应用执行辅助服务；日常 Android 测试统一使用 `android-mcp` | 按工具版本要求配置 | 已由 `android-mcp` 替代 |

> `${SESSION_DIR}` 会在会话启动 MCP 时由宿主自动替换为当前会话的专属工作目录。相对命令路径（如 `./tools/...`）以 `config.json` 所在目录为基准解析，正斜杠路径在 Windows 与 macOS / Linux 下通用。

## `android-mcp` 多平台目录与双层路由机制

`tools/android-mcp/` 包含 6 个预编译原生二进制与 2 个轻量路由入口（不重复存放未带后缀的大体积二进制）：

```text
tools/android-mcp/
├── android-mcp                    # POSIX 路由入口（macOS / Linux / Git Bash / MSYS2 自动分发）
├── android-mcp.cmd                # Windows 批处理路由入口（CMD / PowerShell / 外部客户端自动分发）
├── android-mcp-darwin-arm64       # macOS Apple Silicon (M 系列芯片)
├── android-mcp-darwin-amd64       # macOS Intel (x86_64)
├── android-mcp-linux-arm64        # Linux ARM64 (aarch64)
├── android-mcp-linux-amd64        # Linux x86_64 (amd64)
├── android-mcp-windows-arm64.exe  # Windows ARM64
├── android-mcp-windows-amd64.exe  # Windows x86_64 (amd64)
└── app-debug.apk                  # 端侧辅助包留档（运行时由二进制内置自动管理）
```

### 1. 内置工作台模式（Go 宿主原生路由）
- `config.json` 中保持统一写法 `"command": "./tools/android-mcp/android-mcp"` 即可，**无需按操作系统手动改文件名**。
- Go 宿主（`core.ResolveMCPCommand`）在加载配置与创建会话时，会自动按当前运行时的 `runtime.GOOS` 与 `runtime.GOARCH` 查找同目录下的 `android-mcp-<os>-<arch>[.exe]` 并**直接拉起原生进程**（在 Windows 下也会直接启动对应 `.exe`，不经过额外的批处理子进程）。
- 若显式填写某个具体二进制路径（如 `./tools/android-mcp/android-mcp-linux-amd64`），宿主会原样保留该路径。

### 2. 外部 Agent 模式（脚本路由或直连二进制）
- **macOS / Linux（以及 Windows Git Bash / WSL）**：MCP `command` 直接指向 `/绝对路径/max-qa-agent/tools/android-mcp/android-mcp`。脚本会自动识别 `uname -s` / `uname -m`（在 Apple Silicon 的 Rosetta 环境下也会优先选用原生 `darwin-arm64`），并通过 `exec` 原地替换为对应二进制进程。
- **Windows（VS Code / Cursor / Claude Code / WorkBuddy 等）**：MCP `command` 可指向 `C:/绝对路径/max-qa-agent/tools/android-mcp/android-mcp.cmd`（自动兼容 WOW64 识别 `AMD64` / `ARM64`），或直接指向 `android-mcp-windows-amd64.exe` / `android-mcp-windows-arm64.exe`。

## 平台权限与首次运行说明

- **macOS**：首次拉取或替换二进制后若遇到系统安全拦截或无执行权限，在仓库根目录执行：

  ```sh
  chmod +x ./tools/android-mcp/android-mcp ./tools/android-mcp/android-mcp-darwin-* ./tools/*/*mcp
  xattr -dr com.apple.quarantine ./tools
  ```

- **Linux**：确认具备执行权限：

  ```sh
  chmod +x ./tools/android-mcp/android-mcp ./tools/android-mcp/android-mcp-linux-*
  ```

- **Windows**：无需 `chmod`，确认 `adb` 已加入系统 `PATH`（在 PowerShell 执行 `adb devices` 能列出设备）即可。若其他随附工具（如 `app-trace-mcp`）尚无对应平台二进制，保持在 `config.json` 的 `localMcp` 中不启用该项即可。

## `config.json` 配置示例

默认 [`config.example.json`](../config.example.json) 仅启用跨平台的 `android-mcp`。如需同时启用性能追踪（macOS `arm64`）或 Web 浏览器测试（Playwright MCP），可在自己本机的 `config.json` 中按需组合：

```json
{
  "localMcp": {
    "android-mcp": {
      "name": "android-mcp",
      "command": "./tools/android-mcp/android-mcp",
      "args": ["-output-dir", "${SESSION_DIR}"]
    },
    "app-trace-mcp": {
      "name": "app-trace-mcp",
      "command": "./tools/app-trace-mcp/app-trace-mcp",
      "args": ["${SESSION_DIR}"]
    },
    "playwright": {
      "name": "playwright",
      "command": "npx",
      "args": ["--yes", "@playwright/mcp@0.0.86", "--browser", "chrome", "--isolated", "--image-responses", "omit", "--output-dir", "${SESSION_USER_DIR}/browser-artifacts"]
    }
  }
}
```

修改 `config.json` 后需重启 Go 服务生效。
