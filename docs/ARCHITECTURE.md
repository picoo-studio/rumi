# Rumi 架构（极简内核）

单进程本地 Rig Agent，支持 TUI 与单轮无界面执行（当前规模与软上限见「约束」）。旧版多设备 Hub / RPC / 账本架构文档已归档至 `docs/archive/`。

> 本文件是**事实的唯一来源**：模块职责、机制、当前规模与必留功能清单。做事规则（性能门槛、取舍优先级、验证流程）见 `AGENTS.md`，两处不重复。

## 入口与配置
- `src/main.rs`：CLI 分发（`rumi` 启动 TUI，`rumi update` 自更新），提供 `data_dir()` 收口 `~/.rumi` 路径，启动时经 `load_lessons()` 注入 `~/.rumi/lessons.md` 末尾 40 条非空行进 `preamble`；直连 OpenAI 兼容网关（`MAGPIE_BASE_URL` / `MAGPIE_API_KEY` / `MAGPIE_MODEL`），装配 7 个本地 `rig-tools`（`read` / `write` / `edit` / `search` / `list` / `delete` / `shell`）+ 1 个 `mcp` 网关，根目录为启动 `cwd`。
- **MCP 接入**：客户端能力来自 `rig = { features = ["rmcp"] }`（`rig::tool::rmcp::{McpConnection, client_config}` + `rmcp::transport::TokioChildProcess`）。配置统一读 `~/.rumi/mcp.json`（或 `RUMI_MCP_CONFIG`），不硬编码具体 server 名或路径；实现内联在 `src/main.rs`（`mcp_servers()` / `mcp_gateway()` / `expand_server()`），只有引入 Streamable HTTP 或热更新（`McpClientHandler`）时才拆独立模块。
- **MCP 懒加载**：启动不握手任何 server、不注册任何 MCP 工具；模型调 `mcp{"server":"<名>"}` 时才握手（单次 5s 超时）、按每 server 的 `tools` 白名单（`*` 为全量，缺省为全量）把工具经 `ToolServerHandle::add_dynamic_tool` 注册进运行期可变注册表（命名 `<server>__<tool>`，下一轮请求生效；`AgentBuilder::dynamic_tools` 只在 build 前一次性生效）。已展开的 server 只查注册表内存，不重连；**`mcp.json` 每次网关调用重读一次（单次小文件读，无缓存），因此改配置无需重启 TUI**；`mcp{}`（省略 `server`）回当前可用名单。
- `src/cli.rs`：解析 `run --headless [--cwd <目录>] [--trace <文件>]` 和 `send`；无界面单轮不读写对话历史，只将最终答复写到 stdout，失败返回非零退出码。`--trace` 把这一轮的观测值写成一份 JSON（`docs/TRACE.md`）：端到端与模型耗时、调用数、上下文前缀与实报 token、每个工具耗时与成败；模型侧统计由 `turn::Stats`（`ContextHook` 累加）提供。
- `src/turn.rs`：TUI 与 headless 共用 Rig 流式执行、终态与失败事件；有工具调用或可见输出后不重试整轮。**上下文压缩**只在 `ContextHook` 里：`on_completion_call` 每次模型调用（含 run 内几十轮工具调用）前用 `rig::memory::HeuristicTokenCounter` 从尾往回算预算（`RUMI_CONTEXT_TOKENS`，默认 24000；前缀越长每轮 prefill 越贵，宁可忘掉老细节，`RUMI_CONTEXT_TOKENS=96000` 可回到旧值），装得下就不动以保住 provider 的 prompt cache，装不下先削旧内容（旧助手回复削到 400 字、旧工具输出削到 1500 字，当前这一轮不削），还装不下才整轮砍到 55%，最新一条无论多大都留，切点经 `safe_start` 保证 tool_call/result 成对；取窗口只克隆 `Arc` 引用，不深拷贝消息；插话（`SteerQueue`）在同一个 hook 里追到尾部，避免两个 history patch 互相覆盖。`on_outcome` 用 provider 报的 `usage.input_tokens` 反推自适应比例（吸收中文按字节低估与 preamble/工具定义开销）。`seed()` 每用户轮只深拷贝窗口尾部并把图片折成占位符，`compact_stored()` 在落盘历史超两倍预算时丢掉最老若干轮、留一行指向 `~/.rumi/notes` 的提示。
- `src/inbox.rs`：同用户私有 Unix socket，按工作区哈希寻址，文件锁保证同一历史只有一个在线 TUI。接收发件方消息后放入最多 16 条的内存队列；空闲才取下一条。有消息才执行，不做定时轮询，不承诺离线投递或持久化。
- `src/theme.rs`：彩色配色（`TrueColor` / `Ansi256` / `None`），尊重 `RUMI_COLOR`、`NO_COLOR`、`FORCE_COLOR`、`TERM=dumb`。
- `src/update.rs`：主仓定位依次试 `current_exe()` 反推（装在 `target/release/` 里）、二进制旁的 `rumi.source-repo` 标记（安装时写入，装在仓库外时靠它，TUI 的 `/update` 用的是随手的工作目录）、`cwd` 回落；检查干净 `main`，`git fetch` + `cargo build --release`，校验 SHA 后原子替换二进制并写标记。

## TUI 模块（`src/tui/`）
| 模块 | 职责 |
|---|---|
| `mod.rs` | 终端初始化、事件循环、画完把隐藏的终端光标移回输入光标（否则进行中状态行每 80ms 重画会把输入法候选框带跑）、鼠标滚轮滚动、点击 HTTP/HTTPS 目标开默认浏览器、点击 md 目标开侧栏（`~/`、cwd 相对、`~/.rumi/notes`、`[[笔记名]]` 均可解析）、后台 `/update`、`/restart` 原地 `exec` 重启（不断 `tmux`/SSH） |
| `app.rs` | `UiState`、键盘分发（空闲 2s 内双击 `Ctrl+C` 退出、运行中 `Enter` 平滑插话）、斜杠命令（`/clear`、`/lesson`、`/update`、`/restart`、`/help`） |
| `agent.rs` | UI 侧的流式文本增量、按 `CallId` 匹配工具状态、图片附件、`tool_arg_hint`（剥离 `set -e` 前缀，shell 72 / path & search 48）；`SteerQueue` 由 `agent.rs` 转出、消费在 `turn::ContextHook` |
| `history.rs` | 按工作目录 FNV-1a 哈希持久化到 `~/.rumi/history/<hash>.json`（`version: 1`），原子写；`/clear` 删除 |
| `view.rs` | 对话流、输入框（每帧把输入光标屏幕坐标存到 `UiState::input_cursor`）、底部单行（仅 toast，无提示行）；工具行落在对应 rumi 答复内容尾部，运行中工具名单独扫光高亮、参数弱化分开显示；`scroll_from_bottom` 钳制至 `max_scroll` |
| `paint.rs` | 软换行、悬挂缩进、中文避头点、滚动条、截断工具函数 |
| `detail.rs` | 通用 Markdown 展示面板：无业务/笔记/任务概念，仅浏览任意目录 `.md` 与渲染单个 `.md`（默认 `./notes` → `~/.rumi/notes` → `cwd`），轻量预扫标题避免双倍渲染，支持目录侧边栏（TOC） |
| `markdown.rs` | 通用 Markdown 渲染（YAML frontmatter 提取、H1 去重、TOC 提取与预扫、`[[wiki]]` 双链、短 URL、表格及窄栏卡片降级）；本地 `.md` 链接渲染为标准路径（cwd 相对 / `~/` / 绝对） |
| `links.rs` | 网页目标与显示文本独立保存；折行、表格和视口命中保留完整 URL，按需异步调用系统浏览器 |
| `clipboard.rs` | 剪贴板文字与 PNG 截图粘贴（支持 `RUMI_CLIPBOARD_PNG_CMD` 外部钩子读远端剪贴板，存 `~/.rumi/cache/clipboard/clipboard-N.png`） |
| `platform.rs` | 时间戳与平台小工具 |

## 约束
- **代码量**：按 `AGENTS.md` 三条护栏管理——先 `cargo fmt --check` 再量**非测试代码**（`#[cfg(test)]` 单测不计入预算）；当前 `prod = 3,706` 行（核心骨架 `main+agent+app+mod+history` 合计 **951 / 1,000 行**）、17 个 Rust 源文件、35 个单测。单文件超过 ~500 行（目前仅 `markdown.rs` 706 prod）继续加功能前先评估抽重复或拆分。
- **构建缓存**：`.cargo/config.toml` 把 `target-dir` 指到主仓 `target/`（本机绝对路径），worktree 复用主仓已编译的依赖产物，不各自冷编译。
- **外部胶水脚本**：双机 `tmux` 无缝会话与 SMC `Cmd+V` 贴图桥接脚本归档在 `scripts/`（不进 Rust 二进制内核）。
- **必留功能**：右侧详情面板（任务清单、笔记目录、TOC、frontmatter 剥离、H1 去重、窄栏表格卡片降级）、历史持久化、截图粘贴、自更新。
- **性能结构**：工具定义每轮随请求下发，新增功能不得增加每轮固定开销（MCP 工具只按需注册，不得启动时全量注册）。
- **性能底线**（热路径）：不做逐项磁盘 IO（存在性检查统一构建 `HashSet` 查表）；不每帧整篇 `clone()`（对话流与详情面板按视口切片渲染）；输入框按光标分段构造 `Span`，不做逐字符堆分配；详情面板先轻量预扫标题再定 TOC 布局，避免双倍读盘与双倍渲染。
