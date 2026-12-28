# Rumi Agent 工作指引

每次修改本仓库前，先完成以下动作，再动手改代码：

## 1. 必读文档
- 先读 `docs/ARCHITECTURE.md`，理解当前极简内核结构与模块职责（`docs/archive/` 是旧版多设备 Hub 归档，不要按旧架构设计）。
- 若涉及代码结构或增删模块，同步更新 `docs/ARCHITECTURE.md` 中的文件表与行数。

## 2. Rig 与 MCP 约定
- 动手前先看 `Cargo.toml` 锁定的 `rig` / `rmcp` 版本（当前为 `rig 0.47.x`、`rmcp 3.x`）。
- **以实际依赖源码为准，不凭记忆或旧文档写 API**：网上文档可能停在旧版本（例如 `rig 0.44` 的 `McpTool::from_mcp_server`），修改前应直接查看 `~/.cargo/registry/src/*/rig-*/` 下的 `README.md` 与源码签名。
- **优先复用 Rig 官方能力，不重复造轮子**：
  - MCP 客户端统一走 `rig = { features = ["rmcp"] }` → `rig::tool::rmcp::{McpConnection, client_config}` + `rmcp::transport::TokioChildProcess`，不要手写 JSON-RPC / `std::process::Command` 协议层。
  - MCP server 统一从 `~/.rumi/mcp.json`（或 `RUMI_MCP_CONFIG`）通用加载，不硬编码具体 server 名或路径；内联在 `src/main.rs::load_mcp_tools()`，只有引入 Streamable HTTP 或热更新（`McpClientHandler`）时再拆独立模块。每个 server 可配 `tools` 白名单（`*` 为全量，缺省为全量），启动时各 server 并行握手、单个 5s 超时，不做运行期懒加载（rig 的 `dynamic_tools` 只在 build 前生效）。
  - 本地工具复用 `rig-tools`（`read` / `write` / `edit` / `search` / `list` / `delete` / `shell`）。

## 3. 规模与性能硬约束
- **方案取舍优先级**：架构完整（不破坏模块边界、不留半成品语义）→ 架构极简（不引入新抽象层）→ 性能最优 → 代码最少。新功能先在这把尺子上过一遍，再动手。
- **代码总量硬上限**：`wc -l src/*.rs src/tui/*.rs` 总计不超过 **3,000 行**（当前 **2,982 行 / 13 文件**）。新增代码前先确认是否可复用/合并/精简现有逻辑。
- **必留功能**：右侧详情面板（任务清单、笔记目录、TOC、frontmatter 剥离、H1 去重、窄栏表格卡片降级）、历史持久化、截图粘贴、自更新。
- **性能底线**：
  - 渲染热路径不做逐项磁盘 IO（如笔记存在性检查统一构建 `HashSet` 查表）。
  - 避免每帧整篇 `clone()`：对话流与详情面板按视口切片渲染。
  - 输入框按光标分段构造 `Span`，不做逐字符堆分配。
  - 详情面板通过轻量标题预扫确定 TOC 布局，避免双倍读盘与双倍渲染。

## 4. 验证
- 每次改动后运行：
  - `cargo test`（确保零 warning 且全部通过）
  - `wc -l src/*.rs src/tui/*.rs`（确认未突破 3,000 行）
