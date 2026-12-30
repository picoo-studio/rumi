# Rumi 架构（极简内核）

单进程本地 Rig Agent，支持 TUI 与单轮无界面执行（当前规模与软上限见「约束」）。旧版多设备 Hub / RPC / 账本架构文档已归档至 `docs/archive/`。

> 本文件是**事实的唯一来源**：模块职责、机制、当前规模与必留功能清单。做事规则（性能门槛、取舍优先级、验证流程）见 `AGENTS.md`，两处不重复。

## 入口与配置
- `src/main.rs`：CLI 分发（`rumi` 启动 TUI，`rumi update` 自更新），提供 `data_dir()` 收口 `~/.rumi` 路径，启动时经 `load_lessons()` 注入 `~/.rumi/lessons.md` 末尾 40 条非空行进 `preamble`；preamble 里带 `rumi 版本：0.4.0 (短sha)`（`version_tag()`，与 `--version`、右下角共用）；直连 OpenAI 兼容网关（`~/.rumi/llm.json` 的 `url` / `model` / `max_turns` / `max_tokens` / `params`，或环境变量 `MAGPIE_BASE_URL` / `MAGPIE_API_KEY` / `MAGPIE_MODEL` / `RUMI_MAX_TURNS` 默认 128 / `RUMI_MAX_TOKENS`），装配 7 个本地 `rig-tools`（`read` / `write` / `edit` / `search` / `list` / `delete` / `shell`）+ 1 个 `mcp` 网关，根目录为启动 `cwd`。**提示词脱敏**：进 preamble 的文本（工作目录、`lessons`、MCP 握手 instructions）先经 `turn::redact_home()` 把 `$HOME` 前缀换成 `~`，不把用户名与本机绝对路径送出去；启动与握手时各一次，不在每轮热路径。
- **MCP 接入**：客户端能力来自 `rig = { features = ["rmcp"] }`（`rig::tool::rmcp::{McpConnection, client_config}` + `rmcp::transport::TokioChildProcess`）。配置统一读 `~/.rumi/mcp.json`（或 `RUMI_MCP_CONFIG`），不硬编码具体 server 名或路径；实现内联在 `src/main.rs`（`mcp_servers()` / `mcp_gateway()` / `expand_server()`）：`url` 配置走 Streamable HTTP（`StreamableHttpClientTransport`）、`command` 走子进程（`TokioChildProcess`）；尚未做热更新（`McpClientHandler`），当前仍内联不拆独立模块。握手回执里的 `initialize.instructions` 由 `remember_instructions()` 脱敏、超 600 字截断后寄存（`SERVER_INSTRUCTIONS`），`ContextHook::patched_preamble()` 每轮把它拼在 preamble 之后（没有 server 说明时不发 preamble patch）。
- **MCP 懒加载**：启动不主动握手任何 server、也不预注册 MCP 工具（TUI 例外：`spawn_mcp_restore()` 启动后在后台按落盘历史里调过的 `<server>__<tool>` 名前缀，把用过且配置仍在的 server 先恢复注册；headless 不恢复）；模型调 `mcp{"server":"<名>"}` 时才握手（单次 5s 超时）、按每 server 的 `tools` 白名单（`*` 为全量，缺省为全量）把工具经 `ToolServerHandle::add_dynamic_tool` 注册进运行期可变注册表（命名 `<server>__<tool>`，下一轮请求生效；`AgentBuilder::dynamic_tools` 只在 build 前一次性生效）。已展开的 server 只查注册表内存，不重连；**`mcp.json` 每次网关调用重读一次（单次小文件读，无缓存），因此改配置无需重启 TUI**；`mcp{}`（省略 `server`）回当前可用名单。
- `src/config.rs`：本机平台细节从 `~/.rumi/config.json` 读（`remote_target` 跨设备回连 user@host、`remote_tmux` 对端 tmux 绝对路径）；`RUMI_REMOTE_TARGET` 环境变量覆盖 `remote_target`；`OnceLock` 读一次（改配置重启生效）；没配置 `remote_target` 就不做跨设备（剪贴板/链接远端打开退回本机）。
- `src/cli.rs`：解析 `run --headless [--cwd <目录>] [--trace <文件>]` 和 `send`；无界面单轮不读写对话历史，只将最终答复写到 stdout，失败返回非零退出码。`--trace` 把这一轮的观测值写成一份 JSON（`docs/TRACE.md`）：端到端与模型耗时、调用数、实报 token、每个工具耗时与成败；模型侧统计由 `turn::Stats`（`ContextHook` 累加）提供。
- `src/turn.rs`：TUI 与 headless 共用 Rig 流式执行、终态与失败事件；有工具调用或可见输出后不重试整轮。**历史不压缩不裁剪**：整段历史原样发给模型，上下文长度交给模型自己的窗口；`seed()` 每用户轮把落盘历史拷成 `Arc` 列表、只把图片折成占位符；`ContextHook::on_completion_call` 只在有插话（`SteerQueue`）或已加载 server 的 instructions 时发 `RequestPatch`（插话追到历史尾部、instructions 拼在 preamble 后），两者都没有则返回 `Continue`（请求原样发出，前缀不变）；`on_outcome` 累加 `Stats`（模型调用数/耗时、provider 实报 `usage.input_tokens`/`output_tokens`）供 `--trace` 落盘。
- `src/inbox.rs`：同用户私有 Unix socket，按**会话 key**寻址（工作区哈希＋tmux 会话或 `RUMI_SESSION`）：同一工作区可并排多个会话，同一会话仍只允许一个在线 TUI（会话锁）；不同设备 `tmux attach` 同一 tmux 会话时用的是同一个进程、同一个会话。接收发件方消息后放入最多 16 条的内存队列；空闲才取下一条。有消息才执行，不做定时轮询，不承诺离线投递或持久化。
- `src/theme.rs`：彩色配色（`TrueColor` / `Ansi256` / `None`），尊重 `RUMI_COLOR`、`NO_COLOR`、`FORCE_COLOR`、`TERM=dumb`；正文必须保持白（对比度优先），灰度只留三档：`SELF_CORNER` 255（白+加粗）→ `BODY` 232（白正文）→ `DIM` 104（次要/补充），调色板只留这三档灰，不再靠中间灰拉层级。
- `src/session.rs`：**常驻会话自托管**（多端无缝会话不再靠外部 wrapper 脚本——它被 `rumi update` 装成 launcher 一覆盖就失效）。裸 `rumi` 交互启动先走 `enter()`：`RUMI_ATTACH` 设了（SMC 这类只当客户端的机器，一行 `~/.zshrc` 就行）且是终端、不在 `TMUX` 里、未设 `RUMI_NO_ATTACH` → `attach` 去接对端会话；否则本机自托管：无参数、stdin/stdout 都是终端、不在 `TMUX` 里、未设 `RUMI_NO_TMUX` 就 `exec tmux new-session -A -s $RUMI_SESSION`（默认 `rumi`）并保持 cwd；socket 目录定在 `~/.rumi/tmux`（不碰 `/tmp`），启动前 `clear_stale_socket` 删掉 `ECONNREFUSED` 的空壳 socket 自愈；同时给 tmux 子进程定住 `RUMI_SESSION`并把终端标题写成 `rumi (<主机名>)`。`rumi attach <user@host> [--port N]` 是另一端入口：`ssh -t` 跑对端的 `rumi`（默认 `$HOME/.local/bin/rumi`，可 `RUMI_REMOTE_BIN` 改），对端自己会 attach 进同一会话；attach 期间本进程（键盘所在那台）照 TUI 本机那套 CGEvent 读法盯 `Cmd+V`，剪贴板只有图就给对端 tmux 发 `C-v`（一次性 ssh send-keys）。
- `src/compact.rs`：手动 `/compact [N|N%]`：把较早的 `Message` 历史压成一条 system 摘要＋保留最近 N 轮原文（默认 10 轮，或总字符 N%；切点退到用户提问处不拆回合），保留段里 >2000 字的工具结果折成头 300 字；同一个 OpenAI client 调一次无工具摘要请求（每条消息截 2000 字、总额 20 万字封顶；摘要模板含「用户偏好与禁忌」等 6 节）；压缩前 `history::archive` 归档，压缩后写回 history/entries 并续同一会话；只在用户敲命令时触发，不做自动压缩。
- `src/update.rs`：主仓定位依次试 `current_exe()` 反推（装在 `target/release/` 里）、二进制旁的 `rumi.source-repo` 标记（安装时写入，装在仓库外时靠它，TUI 的 `/update` 用的是随手的工作目录）、`cwd` 回落；检查干净 `main`，`git fetch` + `cargo build --release`，校验 SHA 后原子替换二进制并写标记。

## TUI 模块（`src/tui/`）
| 模块 | 职责 |
|---|---|
| `mod.rs` | 终端初始化、事件循环、画完把隐藏的终端光标移回输入光标（否则进行中状态行每 80ms 重画会把输入法候选框带跑）、鼠标事件分发（左键选中交给 `select.rs`，松开且未拖动才算点击链接）、滚轮滚动、视口下方至少藏着 10 轮对话（`Entry::User` 开头的块）时底部居中浮「↓」按钮（本体一行、accent 底色+黑粗箭头（不与 code_bg 撞色），四周背景色空白（上 2 行、下 1 行、左右各 3 列）；最后绘制、盖住底下带底色内容并显式抹回终端默认背景），点击跳回最新）、点击 HTTP/HTTPS 目标开默认浏览器、点击 md 目标开侧栏（`~/`、cwd 相对、`~/.rumi/notes`、`[[笔记名]]` 均可解析）、后台 `/update`、`/restart` 原地 `exec` 重启（不断 `tmux`/SSH） |
| `app.rs` | `UiState`、键盘分发（空闲 2s 内双击 `Ctrl+C` 退出、运行中 `Enter` 平滑插话、`Ctrl+Y` 复制上一条回复、`End`/`Ctrl+End` 跳回最新）、斜杠命令（`/clear`、`/compact`、`/copy`、`/lesson`、`/update`、`/restart`、`/help`） |
| `agent.rs` | UI 侧的流式文本增量、按 `CallId` 匹配工具状态、图片附件、`tool_arg_hint`（剥离 `set -e` 前缀，shell 72 / path & search 48）；`SteerQueue` 由 `agent.rs` 转出、消费在 `turn::ContextHook` |
| `history.rs` | 按工作目录 FNV-1a 哈希持久化到 `~/.rumi/history/<hash>.json`（`version: 1`），原子写；`/clear` 归档（`history/archive/<key>-<时间>.json`，不删除） |
| `view.rs` | 对话流、输入框（每帧把输入光标屏幕坐标存到 `UiState::input_cursor`）、底部单行（左 toast；右下角版本号 `v0.4.0 (短sha)`，sha 由 `build.rs` 编进二进制；无提示行）；用户提问那一句用二档正文色（不抢一档白粗）；工具动作不落行（成功与失败都不留工具行，只存 `Entry::Tool` 供匹配/状态用），只在末尾一行「正在 xxx」现形：与正文首字对齐、无前缀记号、无斜体，运行中工具名单独扫光、带 `：<参数>` 与 ≥2s 的秒数；同一回合的多段回复（正文 → 工具调用 → 正文 …）并成一组，只首段带 `rumi 时间`（`reply_groups` + `Group.grouped`）；`scroll_from_bottom` 钳制至 `max_scroll`；视口下方至少藏着 10 轮对话时底部居中浮「↓」按钮并记命中区（`jump_hit`；最后绘制、块内抹回终端默认背景，优先级高于行内代码底色与选中高亮）；右侧面板展开时左侧整屏降一档（正文压 `dim`，可点链接只降到正文白+下划线，仍看得出可点）；每帧把可见行（原文 + 折行延续标记）交给 `select.rs` |
| `paint.rs` | 软换行（ASCII 代码/路径按整块换行、行内代码整块移行、末行孤字把上一行末字挪下来）、悬挂缩进、中文避头点、滚动条、截断工具函数 |
| `detail.rs` | 通用 Markdown 展示面板：无业务/笔记/任务概念，仅浏览任意目录 `.md` 与渲染单个 `.md`（默认 `./notes` → `~/.rumi/notes` → `cwd`），轻量预扫标题避免双倍渲染，支持目录侧边栏（TOC） |
| `markdown.rs` | 通用 Markdown 渲染（YAML frontmatter 提取、H1 去重、TOC 提取与预扫、`[[wiki]]` 双链、短 URL、表格及窄栏卡片降级）；行内代码有色底时左右各留一格同底色空白（背景不贴字）、折行时整块不拆；**三档明度**——一档 `self_corner` 白+加粗（标题、段落里的 `**加粗**`、结论、卡片标题）> 二档 `body` 白（论点解释、列表后续描述、行内代码与代码块、表格数据，代码靠 `code_bg` 区分；正文保持白，不压灰；**列表项标签与表头（列头）用正文色加粗**（对话与笔记都生效：列表项开头的 `标签：` 自动加粗、手写的 `**标签**` 也保持正文色，不抢纯白）> 三档 `dim`（引用块、补充说明、列表与任务标记、表格边框、分隔线、卡片字段名）；只有真能跳的链接（网页 url、本地 `.md`）才染链接蓝+下划线（本地 `.md` 与网页链接同色，点开走右侧栏），其余本地路径按正文排（形式跟随功能）；本地 `.md` 链接渲染为标准路径（cwd 相对 / `~/` / 绝对） |
| `links.rs` | 网页目标与显示文本独立保存；折行、表格和视口命中保留完整 URL；点击后先问「正在看这个会话的设备」：活跃 tmux client 来自 SSH 就一次性 ssh 过去 `open <URL>`（目标取 `RUMI_REMOTE_TARGET` 或 `~/.rumi/config.json` 的 `remote_target`；URL 走 stdin）退出 0 算远端接走，否则回退本机系统浏览器 |
| `clipboard.rs` | 剪贴板文字与 PNG 截图双向：写文字（`/copy`/鼠标选中）在远端时 ssh `pbcopy`、本机用 arboard；粘贴读文字或 PNG，最活跃 tmux client 来自 SSH 就一次性 ssh 过去用内置 JXA 读 `NSPasteboard`（目标取 `RUMI_REMOTE_TARGET` 或 `~/.rumi/config.json` 的 `remote_target`），存 `~/.rumi/cache/clipboard/clipboard-N.png`（同内容复用已有文件；输入框已有该图占位不重复插入；提交时附件按路径去重） |
| `select.rs` | 鼠标选中对话记录并复制：拖选、双击选词（字母数字/下划线连排，标点单选）、三击整行（含折行延续）；松开即写剪贴板并发 toast；生成中/滚动/`Esc`/单击清选区；只映射视口可见行 |
| `platform.rs` | 时间戳与平台小工具 |

## 约束
- **代码量**：按 `AGENTS.md` 三条护栏管理——量**非测试代码**（截到 `#[cfg(test)]` 前、去文件尾空行；单测不计入预算，也不跑 `cargo fmt`，stable 下基线即红）；当前 `prod = 4,553` 行（核心骨架 `main+agent+app+mod+history` 合计 **1,113 / 1,000 行**，已超软上限，待抽瘦）、21 个 Rust 源文件、69 个单测（`#[test]` 68 + `#[tokio::test]` 1，与 `cargo test` 跑的数一致）。单文件超过 ~500 行（`markdown.rs` 712、`view.rs` 468）继续加功能前先评估抽重复或拆分。
- **构建缓存**：共享缓存靠各机环境变量 `CARGO_TARGET_DIR` 指向主仓 `target/`（写 shell rc），仓库内 `.cargo/config.toml` 不写机器绝对路径（cargo 不展开 `~`）；设了则 worktree 复用主仓已编译的依赖产物，不各自冷编译。
- **外部胶水脚本**：TUI 的能力（跨设备会话、跨设备剪贴板、链接远端打开）全部内置（`src/session.rs` / `src/tui/clipboard.rs` / `src/tui/links.rs`）；`scripts/` 只剩 `tmux.conf`（终端配置）；不再有 `~/.rumi/bin` 下的钩子脚本。
- **必留功能**：右侧详情面板（任务清单、笔记目录、TOC、frontmatter 剥离、H1 去重、窄栏表格卡片降级）、历史持久化、截图粘贴、对话复制（鼠标拖选/双击选词 + `/copy`）、自更新。
- **性能结构**：工具定义每轮随请求下发，新增功能不得增加每轮固定开销（MCP 工具只按需注册，不得启动时全量注册）。
- **性能底线**（热路径）：不做逐项磁盘 IO（存在性检查统一构建 `HashSet` 查表）；不每帧整篇 `clone()`（对话流与详情面板按视口切片渲染）；输入框按光标分段构造 `Span`，不做逐字符堆分配；详情面板先轻量预扫标题再定 TOC 布局，避免双倍读盘与双倍渲染；鼠标选中只映射视口可见行（O(可见行字符数)，不扫整段历史），无选区时不高亮拆 span。
