# rumi

A multi-client chat room. One machine runs the hub. Desktop clients can attach a local Copilot and own the workspace. Other clients only chat.

The wire format and the chat TCP client live in `rumi-core`. The `rumi` binary (hub and TUI) uses that crate.

HTTP ingress listens when `--http-port` is greater than 0. Tool approvals follow the permissions allowlist below.

## 原生 AIDE HTTP/WS 路径

`rumi::aide::Client` 直接调用 AIDE HTTP/WebSocket API，不依赖 max-bridge MCP。
提供分页 `list_workspace_sessions`、原始 `get_chat_message_history`、归并
`get_aide_session`，以及写路径 `create_session`、`chat:prompt`、`chat:answer`、
`chat:interrupt`。删除会话不进入默认自动流程。
历史消息保留原始嵌套 JSON，不在这一层归并事件或推断状态。

`rumi aide sessions [--page N] [--size N]` 输出会话 JSON；
`rumi aide show SESSION_ID [--since TIMESTAMP]` 输出状态及增量事件 JSON。
这两个只读命令不连接 Hub，原有 `rumi aide [选项] TEXT` 发卡保持不变。
Hub/执行器的 `aide_wait` 同样使用本机原生客户端，不再调用 MCP 或按 server 名授权；
旧 `server` 字段仅兼容读取，不再使用。环境和租户只取本机配置，不接受请求覆盖。
轮询仍不占执行槽；提问转待确认、不代答，失败与超时不算完成。
归并按事件 timestamp 去重/推进游标（不使用 history seq），只在 IDLE、
历史已追上且有有效 AI 正文时就绪；轮次上限不算完成。
归并每次最多读取 50 页，未读全标记 history_pending，避免误报完成。

本机 `~/.rumi/aide.json`（不随任务或 MCP 配置同步）：

```json
{"url":"https://api.example.invalid","workspace":"fictional-workspace","tenant":"fictional-tenant","portfolio":"fictional-portfolio","key_file":"aide-key.json"}
```

`url` 是 API 的 HTTPS origin，无路径、查询、用户信息；仅回环 IP 允许 HTTP。
相对 `key_file` 以配置文件目录为基准，绝对路径也可；不展开 `~`。
密钥文件是 JSON，必须含非空字符串 `token` 与 `app_key`（HTTP HMAC-SHA256
签名密钥），由使用者仅在本机填写，建议权限 `0600`。不要将密钥放进
`aide.json`、任务正文、聊天、日志或版本库；配置拒绝未声明字段。
`portfolio` 用于 `create_session` 请求，读接口仍不发送该字段。

库调用：`Client::configured()` 加载默认路径、超时 30 秒；也可
`Config::from_file(path)` 后 `Client::new(config, timeout)` 指定路径和正数超时。
CLI：

```sh
rumi aide create --title "fictional session" [--json]
rumi aide send --magic-link ws://127.0.0.1:12345/aide --text "fictional prompt"
rumi aide answer --magic-link ws://127.0.0.1:12345/aide --text "fictional answer"
rumi aide stop --magic-link ws://127.0.0.1:12345/aide
```
列表页码从 1 开始、每页 1–100，历史每页 1–200；翻页由调用者控制。
每次调用只发一次 HTTP 请求，不自动重试；禁用重定向以防凭据转发。
配置、密钥、超时、网络、HTTP、业务失败及无效响应分别显式返回错误；
错误不包含上游正文、URL 或凭据。测试仅使用回环 mock 与虚构身份：
`cargo test --locked aide::tests`，构建：`cargo build`。

## 待确认出站通知

Hub 本机数据目录的 `~/.rumi/notify.json` 可配置待确认 webhook（指定
`--data` / `RUMI_DATA` 时使用对应本机目录）。文件不存在即关闭，不配置默认地址。
新建未答 confirmation/pending 问题，以及 blocked 中的待决问题都会触发通知；
已回答、已撤回或没有结构化问题的 blocked 不触发。

```json
{"hooks":[{"name":"example-hook","url":"http://127.0.0.1:8080/notify","headers":{"Authorization":"Bearer REPLACE_LOCALLY"},"events":["confirmation"]}]}
```

配置仅留在 Hub 本机，不同步给 runner/客户端。建议文件权限 `0600`。
headers 只从此文件读取，不写入投递记录、日志、任务正文、房间消息或共享清单；
CLI 不显示 headers 或 URL，解析/请求错误脱敏，HTTP 响应正文不记录。
配置每轮后台处理重新读取；删除文件即停止新的投递及重试。禁止 HTTP 重定向，
避免将凭据转发到其他地址；跨机器部署应使用 HTTPS。

POST JSON 字段为 `event`（`confirmation`）、`task_id`、`title`、`question`、
`options`（`[{"id":"...","text":"..."}]`）、`question_id`、`version`、`runner`、
`created_ms`（问题快照时间）和 `hub`（Hub 本机持久设备标识）。
后台线程独立处理网络和落盘，不等待在 Hub 主循环中；每次请求最多 10 秒，
仅 2xx 算成功。失败后按 1、2、4、8、16 秒退避，初次投递之外最多重试 5 次。

每个 hook 按 `task_id + question_id + version` 在本机 `notify/outbox/` 原子落盘去重，
重启不会重发成功或已耗尽重试的版本，尚未到期的重试继续。修改问题版本会新发。
HTTP 无法保证远端 exactly-once：若进程在 POST 与结果落盘之间中断，记录为
`uncertain`，为防重发不自动重放；接收端也应按上述三元组幂等处理。
不要删除 outbox，除非明确需要清除去重历史。修改 hook 名称视为新目标。

```sh
rumi notify test                    # 向全部 confirmation hooks 发测试通知并等待结果
rumi notify test --name example-hook
rumi notify status                  # 最近 20 条投递状态、次数及脱敏结果
```

测试命令使用独立测试事件，不更改任务；失败以非零退出。CLI 只读本机配置及结果，
应在 Hub 所在机器运行，不通过房间或远程 Hub 传递 headers。

桌面顶部标签栏右侧显示 `Rumi v<包版本>.<7 位提交 ID>`，例如 `Rumi v0.1.1.1962564`。
版本取自 `Cargo.toml`，提交 ID 在构建时从 Git HEAD 固定写入，不随运行目录变化。
源码构建需要 Git 和有效的仓库提交；切换提交后重新构建会更新标识。
`rumi --version` 继续输出原有格式，运行中的 Hub/TUI 不会自动重启。

## 桌面公网更新

桌面、Hub 和 runner 启动后在后台检查版本（8 秒超时），不等待网络、不自动安装。
发现新版或检查失败时，桌面显示本机系统消息；Hub/runner 写标准错误，失败同时记录
数据目录的 `error.log`。短命令、帮助、版本查询与服务配置生成不触发后台检查。

```sh
rumi --version
rumi upgrade check
rumi upgrade install
# 仅替换指定的已有文件，适合隔离验证；不操作正在运行的安装：
rumi upgrade install --target /path/to/rumi
```

独立更新读取公开资产仓库
[`picoo-studio/rumi-releases`](https://github.com/picoo-studio/rumi-releases) 的
`latest.json`，支持 macOS arm64/x64、Linux x64（glibc 2.35+）。
清单使用语义版本，并限定本仓库不可变提交中的资产；拒绝降级、预发布版本、
重复平台、无效校验及超大下载。二进制先下载至安装目录内临时文件，大小与 SHA-256
全部匹配后保留原权限并原子替换；失败保留原文件并清理临时文件。
SHA-256 防止损坏，不替代发布者签名；信任边界为 GitHub HTTPS 与资产仓库写权限。
现有进程继续运行旧映像，用户另行重启后使用新版本。**不接入 `/update`，不自动重启
或停止 Hub/TUI**；原 `/update` 的本地编译流程不变。

发布在**私有源码仓库**的 `Desktop production assets` Actions 中手动触发，
或推送指向发布提交的 `desktop-v<版本号>` 标签（首次发布无需先合入默认分支）：
先提高 `Cargo.toml` 版本并提交锁文件，三平台执行定向测试和 release 构建；
检查产物 `--version`、大小和 SHA-256 后，只将三份二进制、`SHA256SUMS` 和
`latest.json` 推入公开资产仓库。清单地址固定，二进制 URL 固定到资产提交。
不复制源码、构建日志或凭据。工作流使用 `DESKTOP_ASSET_DEPLOY_KEY`：
它必须是仅有公开资产仓库写权限的部署密钥，不使用个人 token 或私有源码读取凭据。
每次发布版本必须严格递增，并发发布串行化；失败不会推送半成品清单。

## 无界面 runner

`rumi runner` 不要求终端，也不启动或重启 Hub。它读取已保存的登录名（可用
`--name` 指定）、本机数据目录中的 `agents.json` 和职责文件，连接设备已保存的
权威 Hub；临时连接可用既有 `--host`、`--port`、`--token`、`--data` 参数。
挂载仍需 Hub 存在相应职责文件；沿用现有 agent 规则同步方式。
执行、工具权限、进度及终态回报与 TUI 共用 `src/client/execution.rs`，
使用挂载的工作目录与上下文，不维护第二份执行实现。

TUI 或 runner 登录时会按登录名同步 Copilot MCP 配置：本机保存为数据目录的
`mcp.json`（默认 `~/.rumi/mcp.json`），Hub 保存按登录名隔离的副本；同一登录名
在另一台设备登录后会恢复这份配置。配置只用于本地 Copilot 启动和 MCP 等待，
不会写入聊天、任务或进度日志。

runner 使用独立会话，同机 TUI 可以同时连接；最早在线的可执行连接持有该机的
执行端，后来者待命，不接第二份 Job。执行端离开后重新选择；runner 相关执行端的
未完成后台任务保留原 Job ID 回到持久队列，重新接通后由 Hub 调度，不由客户端重新提交。
这可能重新执行已经产生副作用但尚未回报的工作，任务本身仍须核对已有证据，不能假设
外部操作具有 exactly-once 保证。普通、没有 runner 的客户端断线行为保持不变。
同一数据目录只能运行一个 runner，使用进程持有的文件锁，退出即释放。
退出用 Ctrl-C 或服务管理器的 SIGTERM，日志沿用数据目录的 `error.log`。

### 用户级服务样例

以下是**手动部署示例**，生成配置本身不会安装、启动或重启服务。先用安装好的
`rumi` 在所需工作目录运行生成命令；程序通过 `current_exe`、`HOME` 和当前目录
解析路径，并捕获当前 `PATH`（需能找到 Copilot）。连接信息运行时读取保存的
设备配置，生成服务时不接受临时 Hub 参数、不把 token 写进服务文件。

macOS launchd：

```sh
mkdir -p "$HOME/Library/LaunchAgents"
rumi runner --service launchd > "$HOME/Library/LaunchAgents/org.rumi.runner.plist"
# 需要启用时由用户手动执行：
launchctl bootstrap "gui/$(id -u)" "$HOME/Library/LaunchAgents/org.rumi.runner.plist"
```

Linux systemd 用户服务：

```sh
mkdir -p "${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
rumi runner --service systemd > "${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/rumi-runner.service"
# 需要启用时由用户手动执行：
systemctl --user daemon-reload
systemctl --user enable --now rumi-runner.service
```

不要求注销后继续运行时，无须启用 linger。启用 linger 涉及系统策略，按本机管理要求处理。

### 当前范围

保留聊天、Copilot 任务执行与控制、多设备 runner、AIDE 和业务定时任务。
移除本地 workflow / 离线模型工作流实验，以及独立的 `rumi audit` / `/audit`
审核校准功能及其协议入口；旧客户端的审核请求不再受支持。
已有任务、日志和证据缓存不删除，任务验收、确认、暂停续跑及现有可选本地意图路由保持不变。

## Context the agent sees

Each room or DM job gets a bounded pack with labeled sections, not the archive dumped in whole. Budgets live in `src/agent/prompt.rs`.

`rumi-bot` unifies the former `@rumi` and `@copilot` entry points and is
automatically mounted on the active editing workspace. Both old names remain
routing aliases; completion and the mount table use `rumi-bot`. Bare room
messages use it too. All three names share one independent conversation lane
and the global three-task background pool.
Authorized tasks use the normal tool-enabled Copilot prompt directly, without
a mandatory EDIT/CHAT classifier or editor-only scope. Standalone conversation
can use the conservative no-tool lane described below.
Editing grants and `permissions.json` still apply. A completed answer is
published once, without a second copy as a system notice.
Identity prompts tell agents not to prefix or sign replies with their names;
the interface already displays the sender.

### 任务报告

桌面仅保留 **current / tasks** 两个页签：current 显示会话与当前计划，
tasks 页左侧显示任务列表，右侧显示选中任务的详情，不占用 current 页空间。
列表仅展示状态与事项；上方「全部 / agent」页签按执行者筛选，页签较多时可在页签行滚轮切换。
列表上下各留一行空白，内容与右侧滚动条之间留一列空白；当前分组标题吸顶，滚到下一组时替换。
Cron 列表沿用 tasks 的列宽、留白、分组、滚动条和 `›` 加粗选中态；
保留启用/暂停圆标、计划摘要及右侧定时详情，↑↓ 选择、空输入时空格停用/继续、Enter 查看最近任务。
Tab 优先补全，Shift-Tab 反向选择候选；没有候选时切页，也可点击页签或用 `/tasks` 切页。
仅 current 显示输入区；tasks 不接收输入或粘贴，底部只保留状态提示，Tab / Shift-Tab 直接切回 current。
切页保留草稿与聊天滚动位置；Ctrl-Space 也可补全（↑↓ 选择），未登录仍可用 Tab 补本机名。
任务页的列表、详情独立滚动，PageUp / PageDown 翻动列表。
列表、详情及 current 会话在内容溢出时显示竖向滚动条；滚轮按悬停区域滚动。

- `/task [@agent] 内容` 新建独立任务；房间默认交给 `rumi-bot`，私信交给当前对方。
  后台全局最多 3 项并行；同一执行者可并行处理独立任务，同执行者或同工作区本身不构成冲突。
  同任务链、未完成的显式依赖或共享资源冲突才串行；交叉写入及独占设备等用相同资源标识保护。
  独立任务立即利用空闲槽，不因其他冲突项排队而阻塞，也不转交给无关的空闲执行者。
  待执行数量不设上限，持久化到 `log/queue.json`，重启恢复排队，出队重检冲突，不抢占。
  `/task --priority 10 --resource project-x @agent 内容` 设置优先级和共享资源标识；
  数值越大越优先（默认 P0），同优先级按提交顺序，冲突项等待但不挡住独立任务。
  Tasks 中优先级统一显示为 `P{n}`，即字面 `P` 加调度整数（如 P0、P12、P-5），不做分档映射；
  列表显示 `#排队序号 Pn`（如 `#1 P12`），详情显示「优先级 Pn（数值越大越先执行）」及资源。
  `/task priority 完整任务id 20` 修改优先级（命令参数仍使用整数），
  `/task resources 完整任务id project-x,device-y` 更新资源（`-` 清空，执行中不可修改资源）。
  `/task pause|stop|resume|start|delete 完整任务id` 只控制指定任务；指代不明不执行。
  命令行同样支持 `rumi task update ID --priority 20 --resource project-x`，
  `rumi task list/show` 可读取持久化的优先级和资源。
- 任务进入 `done/cancelled` 时，`filing` 同步记录 `para`（inbox/project/area/resource/archive）、
  `bucket`、`confidence`（0–100 整数）、`source`（rule/model/manual）、`closed_at`（Unix 毫秒）。
  与原有任务来源 `source`、日志清理路径 `archived` 分开，旧记录无需迁移。
  规则依次取 `parent_task` 父卡/根卡归组、`project`、`repository` 仓库名，
  最后用已知 rumi 路径（`src/hub/`、`crates/rumi-core/`、`agents/rumi.md`）映射项目。
  不确定时先落 Inbox，后台快模型在 3 秒内补分类；超时、配置/解析失败保留 Inbox，不阻塞收卡。
  默认配置 `~/.rumi/llm.json`：
  `{"url":"https://llm-gw.maxiot-inc.com/v1/chat/completions","model":"sh-Qwen3.8-Flash-Next-FP8","key_file":"~/.rumi/llm.key"}`。
  配置不存在时使用这些默认值；密钥只从文件读取，不写正文、日志或提示词。
  自定义 `--data DIR` 时配置从 `DIR/llm.json` 读取；`key_file` 支持 `~/`，不会从环境变量读取密钥。
  OpenAI 兼容接口仅接收标题、最多 1000 字符摘要、仓库、最多 100 个改动文件；
  输出必须是单行 `{"para":"project","bucket":"示例","confidence":95}`，不接受 Markdown 包裹。
  `rumi task file ID --para area --bucket 运维` 人工修正，manual 不被自动规则、模型或旧快照覆盖；
  `rumi task list --para inbox` 查看 Inbox，`show --json` 查看完整归档字段。
  每次归档变更追加 `log/task/ID.filing.jsonl`，保留原执行日志；本试点不做每周整理。
- Tasks 列表按「待确认·卡住 → 待开始 → 运行中 → 暂停 → 已结束」展示；
  `blocked` 任务优先置顶等待用户确认，组内沿用原排序；运行中任务按优先级从高到低、
  同优先级按创建时间从早到晚展示，同时间按任务 ID 稳定排序，不随进度更新重排。
  待执行任务仍按 Hub 的优先级排队顺序展示，其余任务保持原相对顺序。仅改变展示，不改变调度。
- `/chat [@agent] 内容` 走独立只读模型通道，执行长任务时也能讨论；
  不调用工具、不自动修改、恢复或验收任务。要影响原执行，须明确指定任务并操作，普通追问不再中断后台。
- `@rumi-bot` 使用独立前台槽，只回答与路由；执行需求转入共享三槽后台池。
  满载或与在途工作冲突时持久排队，不抢占；实际出队时重检任务链、依赖及资源冲突。
- `/task` 创建的任务不随 `/clear` 清除或中断。断线／Hub 重启后从任务账本恢复展示，
  不自动重放未知副作用；检查已有工作后手动继续。既有普通 `@` 与清空行为保持不变。
  桌面聊天不显示“断线取消”提示，重连历史同样隐藏；保留已有正文，不新增未读，
  仅结束对应处理状态，不改变任务暂停与续跑；其他错误和手动停止仍正常显示。
- 会话 todos 由可选本地工具 `rumi_plan` 结构化上报：顶部显示当前步骤与完成比例，
  面板显示清单。不解析任意 SQL 或正文猜状态，不自动把清单完成当作任务验收。
  该工具同样遵守 `permissions.json`；使用工具白名单时需允许 `rumi_plan` 或 `rumi_*`。

任务复用 `log/jobs`，todo 快照存于 `log/plan/<job-id>.json`，不挤进聊天正文。
私信任务、结果和 todos 只向双方发送；仅发起人可操作任务。此任务面板仅实现桌面端。
需更新 Hub 与桌面客户端后生效；不会自动重启当前运行实例。

Hub 受理提交时同步将用户原话写入 `log/chat` 并回推各客户端，无须等 Copilot 首个事件。
同一次受理即在人名旁显示「执行者名 正在处理」的单条状态，执行者由路由动态解析；
排队时明确显示「排队中」，启动后依次由接通、冷启动（加载 MCP／索引）、运行、工具和计划步骤更新覆盖，
完成或失败以完整结果或错误替换同一处理区，不刷屏。重连补发当前状态；
过程不追加 `log/chat`，用户原话与终态仍持久留档。
同执行者、同文本及图片在 60 秒内已有运行中 job 时，保留本次原话并显示
「已有相同任务在处理（本句未派发）」，不静默重复派发、不自动合并到旧任务；
私信只在同一双方范围内检查和提示。相同提交 ID 的断线重发仍按既有幂等确认处理。

桌面对话区只展示最新一条对话关联的执行过程；切换新对话后，旧任务继续运行，
过程不再混入聊天。正常历史消息和终稿保留，历史任务仍在 Tasks 查询。
对话区左上角固定显示三个圆形槽，左缘与人名对齐，以 `/` 分隔（如 `○/●/●`），圆标固定五列一行（另加一列人名缩进，不足时裁剪），不显示“后台”、计数或进度文案，不覆盖输入框与滚动条：仅 `○` 未运行、`●` 运行两态；工具等待仍属运行，不随动画、进度长度或滚动跳动。
动作进度始终随进行中气泡展示，滚出视口时仍吸底到输入框上方，与顶部圆标互不挤动；工具等待的安全工具名和已等待秒数保留在动作进度中，排队状态同时在关联对话及 Tasks 页可见，排队与前台对话不占后台槽。
槽位来自 Hub 的实时调度快照，不从 agent 的 ready 状态或任务历史推断；
旧 Hub 未提供快照或连接断开时也显示 `○/○/○`，仅表示未观测到运行，不据此判断设备在线或调度槽空闲。
只显示当前正在做的事情（例如「检索 · templates」）；过长截断，不换行、不提示下一步。
`@`、`rumi send`、HTTP（含闭环）共用这条进度通道。面对面请求不再生成
`从 X 收到：开始处理：…`；`从 X 收到：…` 仅保留给 HTTP、send、agent 交接等外部来源通知。
工具阶段用 `Prog::Thinking` 更新当前动作，模型通过 `Prog::Note` 更新当前阶段或卡点；
`Thinking`（含任意工具的耗时更新）只覆盖实时状态，不追加任务步骤或步骤摘要；
`Note` 保留阶段说明，独立工具调用的完成／失败仍由结构化工具事件分别记录，不按工具名合并。
后续工具事件覆盖当前状态。过程覆盖同一处理区，不追加会话，不做定时心跳。
读取/修改显示安全文件名，检索显示安全关键词，命令只显示已识别的程序/子命令，
其他工具显示工具名；不回显完整命令、绝对路径、描述、输出或隐藏推理。
无法安全提取关键词时保留动作类别，不猜测、不泄露敏感参数。
终稿替换处理区，每个 Job 单独成条，不再把同一 agent 的多个任务总结合成一段。
终态仍发送完整回答一次，不再追加 `Changes：路径；验证：结果` 尾行；
正文中已展示的变更与验证不重复堆在最后一段，以免重复拼接和误导阅读。
只有关联 `toolCallId` 且明确成功的文件工具写入才计入正文中的安全相对路径，
检查/测试命令必须有退出码才能确认结果，退出 0 不等于「全部测试通过」。
摘要最多列 6 个安全相对路径和 6 项验证结果。补丁完成事件提供的 `fileEdits` 也计入；
工作目录内的绝对路径转为相对路径，目录外路径及敏感路径不展示，允许 `.github/` 技能路径。
识别 Cargo 检查/测试、Node 语法检查和 npm 检查/测试命令，支持简单的 `cd 目录 &&` 前缀。
未提供结构化路径的 Shell 间接写入、未识别的检查命令不自动推断，验收由模型在正文如实补充；
未观测到时明确写「未记录」，不冒充无改动或已验证。
闭环控制行保持在最后，验收、继续、交接和卡点沿用原有 Job。
仅终稿和来源通知留在现有 `hist.json` / `log/chat`；过程仍留在运行留档中，不进入聊天历史。
桌面与 Android 都使用单行提示；私信沿用隔离路由，不向房间泄露任务。
框架会给旧数据目录的描述补充同一报告契约，无须覆盖现有角色文件。

协议依据：本机 Copilot CLI **1.0.105**（2026-10-29）实际 `-p --output-format json`：
`tool.execution_start` 提供 `toolCallId/toolName/arguments`，
`tool.execution_complete` 提供同一 ID、`success`，shell 另有 `shellExecution.exitCode`；
待办 SQL 也是这一组工具事件，不是假定存在 `todo.*`。
子代理沿用 `task/read_agent/write_agent` 的工具操作，不把派发成功冒充代理完成；
代理内的实际状态与阶段结论由模型的公开说明报告。未核实的专用事件一律不解析。
`assistant.message` 进度说明仍需后续工具确认会继续工作；草稿、推理、shell 输出不进入会话。

完整长任务链路（需 Node.js，无付费模型、不影响当前服务）：

```sh
cargo test --lib client::tui::reporting_tests
cargo test --lib copilot::tests
cargo test --workspace milestone
```

这些集成测试启动独立端口的 hub 和项目内假 Copilot 进程，实际经过 headless RPC、
`drive`、`ClientMsg::Prog`、TCP 房间；同一长任务覆盖 @ 路由、真实 send 入口和 HTTP loop。
假进程读取输入、写入 `result.js`、实际运行 `node --check`；
收到真实进度与后续计划后才放行终态，校验完整多行结果、真实 Changes、过程与历史隔离。
另覆盖短闲聊、快速工具任务和长私信不外泄。测试文件在项目内自动清理，不影响当前服务。

### 卡点选择

技术障碍先排查并尝试替代路径；已有授权且范围内的修复、已挂载 agent 交接不重复询问。
确需人决定时，先说明具体卡点与取舍，再依据已有信息给出 2–3 个编号方案，
标明推荐及依据，每项包含执行者、动作、代价或风险和验收方式；仅有一条可行路径时不凑数。
用户可回复编号或填写其他方案。编号上下文不明确时先回查记录，不猜测、不把推荐当授权，
收到选择后仍须完成原任务验收。缺必要信息则问具体缺项，不编造候选方案。
这是参考 Copilot CLI 选择式问询的**聊天交互**，尚未接入原生 `ask_user` 或方向键选择菜单。
契约由框架给所有 agent 的房间、私信任务补充，已有自定义 `LOOP` 和旧角色文件同样生效，
不覆盖职责文件；代码更新需运行实例重载后生效。

Its description is `agents/rumi.md` in the data directory (`~/.rumi` by default).
The repository's [agents/rumi.md](agents/rumi.md) seeds that file on first start;
existing descriptions are never overwritten. Edit the data-directory file to
change the next job without rebuilding. Its `ROOM_TOOLS`,
`ROOM_ONLY`, `STEER`, and `CONTEXT` sections hold the
behavior prompts; code only selects modes and assembles context. Templates use
`{asker}` and `{prior}` where applicable. Missing or empty required
sections fail the job explicitly. A legacy nonempty `intent.txt` is migrated
into `INTENT` when the description is first created; later changes belong in
`agents/rumi.md`, not `intent.txt`. The filename is retained for compatibility.
`ROOM_TOOLS`, `ROOM_ONLY`, `STEER`, and `CONTEXT` drive `rumi-bot`; old
`RUMI_CHAT` and `CLASSIFY` sections in existing files are ignored.
`DISPATCH` holds rumi-bot's collaboration policy: decide whether to answer or
explicitly hand off, avoid duplicate full answers, and keep responding to follow-up
questions. Older descriptions without this section use the built-in policy;
custom descriptions are not overwritten. With a local model configured, the
Rust hub can first select one matching expert for an unaddressed room request;
rumi retains ambiguous dispatch and task coordination. Explicit requests and
handoffs keep their existing routes; agents never compete on the same message.

Included on every such prompt:

- **身份** — role text (tools or chat-only). Room and DM prompts also name the channel.
- **房间最近** — settled lines already attached to the job, at most 8, each clipped. This is the room as workbench memory. After `/clear` the hub attaches none, and this section is left out. `log/chat` is not read back to fill it.
- **上一轮** — one line from the previous archived turn (who, and a short ask). Not the turn file, and not a path list.

`/compact` compresses the current room or DM context using the initiating desktop's
model, without tools. It drops irrelevant small talk, normalizes and groups tasks
with matching goals, scope, and acceptance criteria, then produces a summary
without a fixed length limit, compression deadline, or strict JSON requirement.
The summary is injected without clipping. Pending work, distinct states,
constraints, decisions, and verification evidence take priority. Grouping changes only the summary, not
the actual task records. Chat display and archives remain unchanged.

The summary replaces covered history in subsequent prompts, alongside up to eight
new settled lines. Automatic previous-turn summaries are suppressed; explicitly
requesting logs still works. Summaries persist in `hist.json`, separately for the
room and each DM. New messages during compression remain outside the snapshot;
failed compression leaves the old context intact. `/clear` also drops that
column's summary and invalidates pending compression.

Included only when the user message contains 日志 or 留档:

- **上一轮摘录** — head and tail of that previous turn, clipped, with a reminder not to write out secrets.

Referring to 上一轮 alone keeps the summary, without adding the raw excerpt.

Not pasted in: the whole of `log/chat`, older turns, and full run events. Those stay on disk under `log/`. Foreground conversation cannot cancel or redirect background work.

Turn files use `log/t/<20-digit Unix milliseconds>-<job-id>`, so filename
sorting follows time and simultaneous jobs do not collide. Reopening a job
appends to its original file. Existing ID-only files remain readable and are
not renamed; `log/chat`, `log/index`, and `log/jobs` keep their names.

A mounted agent with `--context` also gets that file as a **角色** section in front of its own prompts. The room, `/agent` listing, and the turn log record the path (or “有上下文”), not the file body.

A frame is a 4-byte little-endian length prefix plus one JSON object tagged with `t` (`ClientMsg`, `ServerMsg`, `Hist`, `Phase`, `Scope`).

## Custom tools

Local tools are registered in `src/agent/tools/` and advertised on `session.create` (`tools`). The Copilot CLI stays unchanged. When it asks the client to run a tool (`external_tool.requested`, or the older `tool.call`), rumi runs the registered handler and answers with `session.tools.handlePendingToolCall` (v2: the `tool.call` result).

`rumi_echo` is the demo. `rumi_tailscale` is the built-in tailnet bridge: `action=status` lists current devices, and `action=ssh` runs a command on a target device with `tailscale ssh`. GitHub, Teambition, and DingTalk bridges register on this same hook later; they are not in this tree.

`rumi_devices` operates on the **currently connected Rumi hub**, without SSH or
user-wide DMs. `{"action":"list"}` returns online devices and their actual agent
targets. Copy a device or agent `target` into `{"action":"ping","target":"..."}`;
success requires that exact desktop connection's round-trip receipt (3-second
timeout), not merely its presence. Old clients without probe support time out.
`{"action":"assign","target":"...","text":"..."}` requires an agent target and
returns a queued job ID, **not task completion**. Attribution uses the local
connected user's name and never grants workspace edit permission.

The `@` menu includes device-qualified agents, `owner/device/agent`; whitespace
and separators inside labels are percent-escaped. Existing unqualified names
keep their routing. Each device lists its own Copilot, named mounts actually
hosted there, and `rumi-bot` only when that connection has workspace capability.
Qualified addresses never fall back to another device:
offline or ambiguous connections fail explicitly. List/ping do not create chat
messages or ask the model on the target device. Tools require their usual
`permissions.json` allowance. These additions require updated hub and desktop
binaries; building or testing does not restart running instances.

For SSH, pass `{"action":"ssh","target":"user-x@host-a","command":"uname -s"}`.
Every SSH call reads `tailscale status --json` and matches only its `Peer` list,
including offline peers. HostName and MagicDNS match case-insensitive prefixes,
ignoring trailing dots and `.local`; Tailscale IPs match exactly (IPv4 or IPv6).
There must be exactly one matching peer, even if one of several matches is exact.
Missing or ambiguous targets fail with candidate details; there is no guessed
host or OS hostname lookup. SSH uses the matched peer's Tailscale IP, or MagicDNS
if no valid IP is available.

The SSH user comes only from explicit `user@host`, or an optional
`~/.rumi/tailscale.json` file (always under HOME, independent of `--data` /
`RUMI_DATA`). Create it yourself; rumi never writes or seeds it:

```json
{
  "ssh_users": {
    "host-a.tail.test": "user-x",
    "host-b": "user-y"
  }
}
```

Config keys must match a peer's full HostName, MagicDNS, or IP, not a prefix;
name comparison ignores case, trailing dots and `.local`. Conflicting aliases,
invalid usernames, malformed JSON and unreadable files fail explicitly.
Explicit users bypass the config. Missing users fail with supported target
syntax; neither the local OS username nor the status owner is an SSH fallback.
Keep this personal config out of Git (`.rumi/` is ignored in this repository).

Errors distinguish `target_resolution_failed`, `target_ambiguous`,
`ssh_user_required`, `config_error`, `ssh_user_denied`,
`tailscale_check_required`, `network_unreachable`, `tailscale_status_failed`,
and other `ssh_failed` errors. Check authorization errors include the complete
original stderr: open its authorization URL in a browser once, then retry.
Unknown SSH failures retain exit code and stderr rather than guessing a cause.
To verify manually, list peers with `action=status` and `include_offline=true`,
then run `uname -s` against an explicit fictional-example-style `user@host`
replaced with your real peer/user. Try an ambiguous prefix, an unknown host,
and a host without a configured user: all must fail before SSH. With explicit
user omitted, the config above should select the corresponding user. A denied
user, a peer requiring check, and an unreachable peer should report their
respective categories without trying another user.
Already running hub/TUI processes are not restarted or hot-patched.

Every call goes through `PermissionPolicy` (`src/agent/perm.rs`): the data directory's `permissions.json`, the same allowlist as Copilot tool approvals. No file means allow-all. A name or wildcard in `allow` (for example `rumi_echo` or `rumi_*`) is what puts that tool on `session.create`.

### Add a tool

1. Add `src/agent/tools/<name>.rs` with a type that implements `Tool`: `name`, `description`, a JSON Schema `parameters`, and `call`.
2. In `src/agent/tools/mod.rs`, add `mod <name>;` and `reg.register(...);` inside `builtin()`.
3. Name it `rumi_<name>` so it does not collide with a Copilot built-in. Only ASCII letters, digits, `_`, and `-`; a `.` fails `session.create`.
4. Run `cargo test --workspace`. Cover `call`, and the `external_tool.requested` path when the arguments are easy to get wrong.

`call` runs on the client when the model invokes the tool. Keep it short; `rumi_echo` is the pattern (read arguments, return a string or an error). `builtin()` is the only registration list. A tool the current policy does not `allow` is omitted from `session.create` and is not executed.

## Desktop

```sh
cargo build --release
./target/release/rumi serve --host 0.0.0.0 --port 8787 --token secret
```

已安装 `rumi` 时，可后台启动 Hub，关闭终端后仍运行：

```sh
nohup rumi serve --host 127.0.0.1 --port 8787 > "$HOME/rumi-hub.log" 2>&1 &
```

查看日志：`tail -f ~/rumi-hub.log`。停止 Hub：`kill <启动时显示的进程号>`。
其他设备需要连接时，将 `127.0.0.1` 改为 `0.0.0.0`；原有 `--token`、`--data` 参数需照带。

On the Mac that should run Copilot and apply edits, join with `--edit` (the default):

```sh
rumi --host 127.0.0.1 --port 8787 --token secret --edit
```

The hub checks online `rumi-dev` devices every 60 seconds against GitHub's
latest `main` SHA and the `CI` workflow (`ci.yml`, push to main). An update is
allowed when Build succeeds, Test finishes normally, and its failed-test set
contains no additions to the last allowed version. The first complete result
seeds the baseline, including historical failures. The hub atomically persists
the baseline and current verdict in `ci-gate.json` in its data directory.
New failures, failed builds, cancelled/timed-out tests and incomplete logs block
updates; device status includes the reason and any newly failing test names,
without posting chat. Unknown/running CI remains pending.
This requires authenticated `gh` access to the origin repository; missing
credentials or failed queries block updates.

Automatic updates, `rumi update` and TUI `/update` share the hub's persisted CI
verdict for the exact latest SHA (an unavailable or not-yet-updated hub blocks
manual updates), fetch,
`merge --ff-only origin/main`, release build and atomic installation. Only the
primary worktree on branch `main` is modified; task worktrees are untouched.
Dirty/non-fast-forward/build failures leave running binaries unchanged.
An attempt is recorded before modifying the repository, under its Git common
directory (`rumi-update.json`), so the same SHA is never attempted twice, even
after a reconnect/restart or a manual `/update`.
After building, a bounded internal activation worker asks each outdated local
runner to drain, waits for its acknowledgement, completed work and flushed
results, then restarts it with the original arguments. Local hub activation
uses the existing deferred reload path. No external script or system daemon is
installed. Activation failures are recorded in device status and `reload.log`.
`/reload` uses the same activation module without pulling or compiling.
An outdated local hub restarts only after running jobs finish; queued jobs
waiting for a device do not block it. Bind address, TCP/HTTP ports, token and
data directory are preserved. Remote hubs and port 18787 (including its data
directory) are never restarted. Unchanged binaries do not trigger a restart.
The CLI never opens a TUI. An existing TUI checks the PATH binary, shows
`已有新版本，/reload 生效` once, and execs it when local work and input are idle.
`/restart` restarts only the current TUI, preserving its command-line options.

When a newer local binary connects, automatic hub replacement checks the hub's
live queued/inflight count, not archived job records. Busy hubs stay running.
If an older hub cannot report that count, or the check fails, the client quietly
keeps the hub without guessing a task count or showing a startup warning.
Query failures are still recorded in `error.log`.

`rumi send` does not join the room. It posts one system line and starts a job on an online agent. The default source is `Grok Bot` (`--from`); that label is not a peer. The room shows `从 Grok Bot 收到：…` (long text is truncated; the job keeps the full task). The dispatcher never appears in presence and never writes enter/leave.

Use `rumi send --device NAME [--to AGENT] "task"` to pin execution to a device
(`rumi-bot` by default). Names resolve against connected devices and the hub's
`rumi device sync` table, including case-insensitive Tailscale host/DNS names.
Unknown or ambiguous names fail before dispatch; unknown names list online devices.
Known offline devices keep their jobs queued: Tasks and `rumi jobs` show `等待设备 NAME`,
without falling back to another machine for identity-bound or explicitly assigned jobs.
After the offline reminder threshold these jobs become blocked, offering continue
waiting or cancel. Queued device waits do not delay hub reload.
The recorded execution device appears in Tasks
and `rumi task list`. In the TUI use `/task --device NAME [@agent] 内容`
(double-quote names containing spaces), or select a device filter in Tasks before
adding a task; an existing `@owner/device/agent` completion also pins the device.

By default the dispatch stays in a closed loop (`--no-loop` turns it off, `--loop-max N` caps the chain, default 4). After each Copilot turn the hub reads a `RUMI_LOOP` decision and either continues the same chain, hands the task to another mounted agent, accepts it, or stops with a blocker. `rumi send` waits for accept, handoff, or blocked instead of the first `done`.

### Task worktree build cache and cleanup

Copilot processes launched in `task/*` linked worktrees inherit a repository-specific
`CARGO_TARGET_DIR` under `~/.rumi/cargo-target/<hash-of-canonical-git-common-dir>`.
Their shell/tool Cargo commands share this cache across cards. An explicit
`CARGO_TARGET_DIR` is preserved (including relative paths); no global environment
or checked-in Cargo configuration is changed. Manually launched shells must set
that environment themselves. Cargo's native target-directory lock serializes
concurrent builds; no extra build slots or target deletion is performed.

`rumi worktree prune --repo /path/to/main-repo` defaults to dry-run. `--apply`
fetches remote refs, rechecks candidates, then uses non-force `git worktree remove`.
Worktrees are registered in the common Git directory when Rumi prepares them,
with the exact task ID, repository, path and task-data root. Existing task branches
and worktrees are reused without resetting their commits or working files.

Only registered worktrees with a matching task snapshot in `done`, `cancelled` or
`failed`, no working/untracked/ignored files, HEAD contained in a remote-tracking
branch, and no detected process working directory inside them can be removed.
Unverifiable ownership, missing snapshots, active directories or failed checks are
reported and retained. Legacy unregistered worktrees are retained; directory names
are not evidence of task ownership. Main repositories, branches, task records and
shared targets are never deleted. Dry-run uses local remote refs (not fresh push
proof); apply requires a successful fetch. Run cleanup only while runners are idle:
the management lock excludes concurrent Rumi preparation/removal, not arbitrary
external shells entering a directory.

### Several named agents

One room stays the entry. Work fans out by agent name: `@coder` in the room, or `rumi send --to coder`. Each name is its own `copilot` process on the desktop that mounted it.

An agent's completed room reply beginning with `@name` also sends the remaining
text as a job to that agent. The original reply stays in the room; the new job
uses the speaking agent's name as its source. Only the leading address routes:
mentions inside prose, streaming updates, errors, and DMs do not. Relays do not
grant editing permission. An unavailable mounted target or a repeated agent in the same
relay chain produces a room notice instead of silently dropping work or looping.

Inside the TUI on that machine:

```text
/agent coder
/agent scribe
/agent max-restaurant --cwd ~/Documents/GitHub/max-restaurant --context ~/.rumi/agents/max-restaurant.md
/agent
```

`--cwd` and `--context` are optional. `~` expands to the home directory. The directory must exist and be a folder; the context path must be an existing file. Both are stored on the mount in `agents.json` and survive disconnect and a hub restart. An old row with only `name` and `owner` (such as `max-bridge`) keeps working. Omitting the flags on a later `/agent name` does not clear a saved place.

The copilot process for that name starts in `--cwd` (session `workingDirectory` is the same path). The context file is prepended to that agent's prompts only. `/agent` with no name lists the directory and whether a context file is set. The file body is not written into the room.

`/agent` with no name lists every backend:

| 状态 | 含义 |
| --- | --- |
| 就绪 | The process is up. `@name` and Assign land on it. |
| 在线 | The owner is connected. The process is still starting, or it has exited and will be started for the next task. Work still routes to that machine. |
| 已挂 | The name is saved in `agents.json`, but the owner is away. `@name` and Assign do not run. |

Mounts survive disconnect and a hub restart. A name counts only when `agents.json` has that `{name, owner}` row and `agents/{name}.md` has a body. The markdown is the duty and is sent with the job. Missing either side is not that agent; the json row is still the mount. `/agent -coder` removes one. Saying “建一个叫 coder 的 agent” to rumi mounts it the same way. Up to 8 names per client.

rumi-bot also has a mount row and description and appears in `/agent`. Its mount
follows the editing workspace automatically; it cannot be manually mounted or
removed and does not consume one of the eight custom-agent slots. It keeps the
workspace's independent conversation lane, shared background task pool, and editing
permissions. Existing `rumi` mount rows migrate to `rumi-bot`.
`rumi send --to rumi-bot` (also `--to rumi` or `--to copilot`) uses that same pool, not a separate plain-chat
backend. The hub sends its description with each rumi job, so remote execution
uses the hub's current description too. Runner choices list the canonical
`rumi-bot` target once, not its aliases.

A dead process is noticed without waiting on the next stdout EOF. The next task starts a fresh process for that name only. Warming several names at reconnect does not queue them behind one shared lock.

`rumi send` with no `--to` uses the names that can take a job. A saved name whose owner is away is left out while another backend is up. If the only listed name is away, the hub answers that the owner is away.
The choices include `rumi-bot` when reachable; `--to` is resolved by the hub (including `rumi` / `copilot` aliases), while `--from` remains a notification label, not a room Join name.

```sh
rumi send --to mac "修一下登录"
```

### HTTP

`rumi serve --http-port 8788` listens on **127.0.0.1:8788** only. `POST /assign` opens a silent hub client and sends `Assign`, the same path as `rumi send`: one system line `从 HTTP 收到：…`, the full task on the job, and no dispatcher enter or leave.

```sh
curl -sS -H 'Authorization: Bearer secret' \
  -H 'Content-Type: application/json' \
  -d '{"text":"修一下登录","runner":"mac"}' \
  http://127.0.0.1:8788/assign
```

`X-Rumi-Token: secret` and `?token=secret` are accepted too. The token is the hub `--token`. If that token is empty, the HTTP routes do not require one.

`from` defaults to `HTTP`. `runner` picks the agent. `to` is a DM peer instead of the room. `wait` defaults to false and returns **202** (`status: accepted`) with `job_id` when the runner has already reported progress. `{"wait":true}` blocks until the job is done (**200**, `status: done`), failed (**409**), or the 600s timeout (**504**). `{"loop":true}` keeps waiting through continue turns until the chain is accepted, handed off, or blocked. Errors are Chinese JSON (`error`).

`POST /webhook` maps `text`, `message`, `content`, a JSON string, or plain text into the same dispatch. Omitted `from` is `Webhook`.

## Jobs

`rumi jobs` lists recent dispatches from the data directory (`~/.rumi`, or `--data` / `RUMI_DATA`). `rumi jobs ID` shows one job. `rumi log` is the same command.
`rumi jobs cancel ID` stops a single job through the running hub, including legacy jobs
without a task record. It appends a stopped terminal record without deleting logs.
Connection options are `--host`, `--port`, `--token`, `--from`, and `--data`.
`rumi stats` reports fix-card quality metrics from `log/jobs` + `log/task`: first-pass rate, average rounds, average per-card token usage, and empty-loop counts. Add `--week` for weekly buckets.

The hub appends a snapshot to `log/jobs` when a job is queued, starts, finishes, or is cleared. `log/chat` and `hist.json` are left as they are. `hist.json` only keeps the latest room and DM lines and does not store the task text on the job, so the index is the record you query. A finished job that predates the index still shows up when `hist.json` has its progress entry.

```sh
rumi jobs
rumi jobs --limit 5
rumi jobs 19a3c-1
rumi jobs --data ~/.rumi
rumi stats --week
```

Each row is the id, from, runner, kind, phase (`queued`, `inflight`, `done`, `error`, `cleared`, and for the loop `continue`, `handoff`, `accepted`, `blocked`), a short snippet of the task, and created/updated timestamps. The id may be a unique prefix. `rumi jobs ID` also prints the stored task and result, plus the parent id and iteration when the job is part of a chain.

A finished Copilot turn is not acceptance. The built-in prompt asks for one machine-readable line:

```text
RUMI_LOOP {"decision":"continue|handoff|done|blocked","task":"...","to":"...","reason":"..."}
```

The hub appends the next stage to `log/jobs`. `continue` opens another job on the same chain. `handoff` opens a job on another mounted agent and posts `从 X 收到：…`. `accepted` closes the chain. `blocked` stops and tells the room why. With the loop enabled, a failure or an answer that still looks unfinished continues until the cap, then blocks. Room `@` jobs use the same review. HTTP assign stays one shot unless the body sets `"loop": true` or the answer itself carries a decision. `rumi send` enables the loop unless `--no-loop` is set.

Automatic continuations keep the original goal separately from the current step,
including across handoffs, instead of nesting earlier continuation prompts.
A `continue` decision may include
`"checkpoint":{"acceptance":"one verifiable next-turn condition","verified":["..."],"pending":["..."],"evidence":["..."]}`.
The optional acceptance condition is capped at 240 characters. The next turn
receives relevant progress sections (up to six entries of 240 characters each)
and the next step; agents without a checkpoint retain the
bounded previous-result excerpt. Checkpoints do not grant authorization or
replace acceptance against the original goal. Passing a slice does not accept
the whole task: unfinished work continues or hands off with its evidence.

Normal Copilot turns bound each create/send RPC to 20 seconds, model waiting
between tool batches to 24 hours, and each individual tool to 24 hours.
Streaming fragments, heartbeats, and completion of another parallel tool do not
extend a deadline. Timeouts stop waiting, request abort of that session only,
and return a blocked result rather than automatically retrying the operation.
Abort and cleanup requests each have a two-second bound; abort failure is reported.
An external tool's side effects may remain uncertain even after abort, so results
must be checked before any replay. The shared engine and other sessions are not
killed. Explicit stop retains its existing semantics. `/compact` keeps unlimited
model waiting; its control-plane RPCs remain bounded.

Turn logs add a numeric `timing` section: `preflight_ms` (engine startup/queueing),
`setup_ms`, `model_wait_ms`, `tool_wait_ms`, nullable `first_tool_result_ms`,
and nullable `first_text_ms` (first nonempty model answer, not reasoning/status).
`response_ms` ends when the model result is ready; `total_ms` includes startup,
queueing and session cleanup before returning the complete reply to the client.
These are runner timings, not client-network/rendering measurements.
`kind`, `prompt_bytes`, `success`, `model_calls`, `tool_calls`, reported `model`, `input_tokens` and
`cache_read_tokens` help compare lanes and cache use. Parallel tools count as wall-clock waiting, not summed tool durations;
the first tool result is an observation, not proof of business acceptance.

Desktop rumi-bot uses a conservative local conversation lane: unambiguous
greetings, and self-contained thanks/small talk without task candidates, use the
same configured model with low reasoning and no tools. Replies are generated,
not canned greetings. Rules run first; an optional local model can supplement
standalone conversation detection as described below. This lane carries
identity and recent conversation, omits task/agent inventories and archive
lookups, removes coding instructions, and retains the SDK safety section.
Unknown messages, numbered choices, “继续”, “好了没”, linked chains, running-turn
follow-ups, reviews, images and explicitly addressed workers stay on the task
path. Ambiguous acknowledgements do not select or accept a task. The conversation
lane cannot emit task associations or dispatch decisions, even if the model
returns them. No-tool permissions are enforced in the session, not just prose.

Identity and contracts move to a stable system prefix; history, task state and
current input remain turn data, including when a mounted agent has a role file.
Task sessions retain the configured reasoning effort.
Their SDK tool-efficiency section prioritizes batching deterministic steps,
reusing verified collectors, bounded condition waits and propagating script
failures, without removing safety instructions or changing permissions.
Read-only/no-tool requests and compaction retain their configured reasoning.
Execution processes request native deferred tool
discovery via the CLI's `TOOL_SEARCH` feature flag; availability still depends on
the installed CLI/model and upstream feature assignment. Permission policy is
unchanged. Processes remain pooled, but sessions stay isolated per turn; this
change does not claim session/MCP connection reuse or a three-second SLA.

An optional `agent-models.json` in the data directory selects a model for each
named tool-enabled worker, for example `{"max-restaurant":"gpt-6-luna"}`.
The map is read on each turn. Unlisted workers, the coordinator, editor,
reviews, conversation and compaction retain the CLI model. Model selection
does not change reasoning effort, permissions or acceptance requirements.
Malformed configuration and unavailable models fail explicitly; there is no
silent model fallback.

Run `cargo test --lib copilot::tests::live_chat_latency -- --ignored --exact --nocapture`
for an explicit 40-request comparison (20 per lane, same reported model).
It compares synthetic greetings outside the repository, reports startup separately
and P95 first-text/result/complete-return timings, and fails on tools or model
mismatch. The latency target remains P95 ≤ 3 seconds, not merely an earlier spinner.

#### Optional local intent model

Install Ollama (`brew install ollama` on macOS), start a loopback-only server
with cloud models disabled, then pull the model in another terminal:

```sh
OLLAMA_HOST=127.0.0.1:11434 OLLAMA_NO_CLOUD=1 OLLAMA_KEEP_ALIVE=30m ollama serve
OLLAMA_HOST=127.0.0.1:11434 ollama pull qwen3:4b
```

Add `local-intent.json` to the Rumi data directory:

```json
{"model":"qwen3:4b","address":"127.0.0.1:11434","timeout_ms":1500}
```

The file is optional and read for each eligible turn. Only literal loopback
addresses are allowed; proxies, redirects and cloud model names are disabled.
For the conversation classifier, only the current user message (at most 512 characters), fixed instructions and
fixed classification examples go to the classifier, not history, task state,
role files or tools. It runs without thinking and produces
strict JSON: `chat`, `task`, `progress` or `unclear`. Only `chat` can enter the
existing no-tool lane; every other result keeps the original task/cloud path.
This does not replace the answer model, planner, execution model or control
steering, and cannot grant tools, stop work, associate or accept tasks.

Existing task candidates/links, compacted task context, running-turn follow-ups,
reviews, images and named workers bypass the model. Deterministic greetings and
controls do not wait for inference. Concurrent classifications do not queue.
Unavailable/busy service, invalid configuration/output and timeouts preserve
the original route and report the reason in `error.log` and the turn's `intent`
section, without copying the message or raw model output. The timeout covers
the HTTP response and must be 100–5000 ms. Cold loading can exceed the default
budget and safely fall back; models remain loaded for 30 minutes after use.
Keep the server running; it is not automatically started by Rumi.

Run `cargo test --lib agent::local_intent::tests::live_chinese_routing -- --ignored --exact --nocapture`
for 20 real Chinese routing cases, including operations, follow-ups and prompt
injection. It warms the model separately, then reports classifier P50/P95 under
the configured deadline. These timings do not include cloud reply generation
or task execution.
On the development machine (24 GB Apple Silicon, Ollama 0.40.13, Qwen3 4B Q4_K_M),
all 20 routing cases passed with warm P50 654 ms, P95 845 ms and max 908 ms
using the shared 4096-token context.
This checks chat versus the original route, not perfect four-class accuracy or
a universal latency guarantee; control decisions never use these labels.

The hub also uses the same configuration for **local agent selection** before
rumi dispatch. Unaddressed desktop room requests can go directly to one reachable
agent with a nonempty `agents/{name}.md`; unmounted/offline agents without an
execution host are not candidates. The selector receives only the current text,
candidate names and short role excerpts (the first 240 characters of `## 角色`,
or the description head when that section is absent), plus fixed examples.
No conversation history, private messages, task records, context files or tools
are sent. The output is a strict, range-checked candidate ID, not rewritten task
text, a tool call or a permission grant.

A unique role match bypasses the rumi assignment turn and uses normal worker
execution, queueing, sender identity and acceptance/review rules. General chat,
unmatched/ambiguous requests, multi-agent work and explicit model uncertainty
go to rumi. Malformed results, unavailable/busy service or the configured timeout
also return to rumi, with errors in `error.log`. There are at most eight
candidates; larger rosters and messages over 512 characters bypass selection.
Explicit `@agent`/`@rumi`, private messages, images, control messages, mounting
requests, existing task candidates, running work for the sender and compacted
room context preserve the original route rather than guessing task associations.
The hub mutex is released during inference; role/host/task changes invalidate
the selection, and `/clear` cancels a pending selection instead of reviving it.

Run `cargo test --lib agent::local_intent::tests::live_agent_routing -- --ignored --exact --nocapture`
with the `max-bridge` and `max-restaurant` role files to reproduce the live
selection check. On the same machine, all 13 cases passed: six expert matches
and seven rumi fallbacks, warm P50 473 ms and P95/max 511 ms. This is a finite
sample, not a guarantee of perfect routing. This feature runs in the **hub**:
after building, an idle-time `/reload` is needed for an existing local hub;
`/restart` alone only replaces the TUI. Reload interrupts running tasks, so
do not use it while work must be preserved.

Run `cargo test --lib copilot::tests::live_execution_latency -- --ignored --exact --nocapture`
for eight real read-only tasks (four per lane, alternating order). It compares
the previous execution profile with the optimized profile on the same reported
model, checks valid JSON totals and detection of an invalid fixture, and reports
mean/median latency plus model/tool call counts. This synthetic check is not a
browser end-to-end benchmark or a latency guarantee.
Set `RUMI_BENCH_MODEL` to compare a candidate execution model instead of requiring
the same model in both lanes; the test checks the reported candidate model ID.

Engine startup failures add `preflight` (`stage:"startup"`, `elapsed_ms`,
`task_sent:false`) and `error` sections before any model input is sent.
They remain errors, without business-loop continuation or interpreting error text
as model decisions. Ordinary questions do not become pending tasks; existing tasks
remain unaccepted and their failure is still returned to the coordinator.

Jobs also show a `task` kind for work that needs delivery and acceptance.
An agent can mark it with `"kind":"task"` in its `RUMI_LOOP` object;
continue, handoff, and blocked decisions mark it automatically. Ordinary
accepted questions are not added to the pending task list.

Bare desktop room input uses local expert selection when eligible and configured,
otherwise rumi-bot; `@agent` goes directly to that agent.
Both receive the original sender's room task state and available agents. The model
links a follow-up by adding an exact `"task_id":"..."` to its `RUMI_LOOP` object;
the hub validates ownership and scope instead of picking the newest task.
Unlinked task candidates carry `detail:false`, with goal/step summaries of up to
160 characters and result summaries of up to 240. The linked chain retains full
stored details, including its latest blocked/done/error source across continuation
wrappers. To obtain full candidate evidence, associate its exact `task_id` and
continue; the hub supplies details on the next turn, including to remote runners.
When the archive is locally accessible, `rumi jobs show ID` is another option.
Do not interpret a clipped choice or claim acceptance from a summary.
Available-agent duties are capped at 600 characters;
the selected agent's own role is still loaded separately. Archives are not rewritten.
Ambiguous updates require clarification. Other agents are not automatically awakened.
For blocked tasks, the stored result keeps both the latest blocker and the preceding
answer, including numbered choices, within the existing result budget. A short
blocked snapshot no longer replaces those choices; older append-only records also
benefit when read, without rewriting the archive.
Status-only questions about an already queued or running worker finish as ordinary
answers, without linking or accepting that task. The worker keeps running and its
result returns as an event; observers should not spend continuation rounds polling it.
Greetings do not trigger historical lookups or resume old tasks. Recent small talk,
idle agents or an empty task list alone do not prove that no unfinished work exists.

An agent's task result returns to rumi-bot as a targeted, persisted event. Rumi's
`DISPATCH` and `REVIEW` policies decide whether to continue, hand off, clarify, or
accept against the original goal. It can dispatch the same agent again on a new
round. Results are data, not new user instructions or authorization. A review
with only a `done` decision is silent, avoiding a second copy of the agent's answer.
Ordinary questions and DMs do not trigger result reviews.
Pending events survive disconnection and hub restart, resume when rumi is online,
and are removed by room `/clear`; completed reviews are not replayed.
Loop-enabled CLI/HTTP dispatches retain their existing unfinished-task lookup;
one-shot dispatches and DMs retain their existing behavior.
Clearing the room also marks its pending tasks as cleared, so later messages
cannot silently restore a cleared conversation. Private task records are unchanged.

```
id  来源  runner  类型  阶段  时间  摘要
19a3c-1  Grok Bot  mac  task  accepted  10-26 15:04  修一下登录
```

### Terminal keyboard compatibility

When keyboard enhancements are supported, iTerm2 and sessions without
`TERM_PROGRAM` use a text-compatible mode so IME commits can reach the TUI.
Other identified terminals retain the full key-reporting mode. For iTerm2,
Cron's space shortcut and the task detail `e` and `v` shortcuts ignore
repeated presses until the key is released. This release tracking is enabled
only when `TERM_PROGRAM` identifies iTerm2; other terminals may not report
releases for text keys in the compatible mode. Release tracking is also
disabled in SSH, tmux, and screen sessions, where the intermediary may change
the reported events.

### Paste images

Copy an image or screenshot to the system clipboard, focus the TUI input, and press
**Ctrl+V**. Press **Enter** to send it to the model, optionally with a question.
You can paste multiple images before sending. There is no image preview: the
input only shows the pending image count. With an empty text input, **Backspace**
removes the last image. Ctrl+V also pastes ordinary clipboard text.

Image messages follow the usual routing: the room defaults to `@rumi-bot`;
`@rumi` and `@copilot` are aliases, `@name` selects another agent, and a DM sends the images to the peer's
model. An image without a question asks the model to describe its contents.
The selected model must support image input.

On macOS, **Cmd+V** also works when the terminal forwards the key or sends a
bracketed paste event. An empty paste event triggers a system clipboard read,
so a screenshot can be attached even when the terminal supplies no text.
If your terminal sends neither a key nor a paste event for clipboard images,
map Cmd+V to send Ctrl+V (byte `0x16`). For example, in iTerm2, add a Cmd+V key
mapping with **Send Hex Codes** set to `0x16`.

Clipboard images are encoded as PNG. Each message can contain up to **10 MiB**
of PNG data in total; oversized images are rejected with an explicit message.
Image data is sent as Copilot `blob` attachments only to the executing desktop,
not broadcast to the room or saved in chat history. History contains the text and
image count, so old images cannot be reopened or reattached from history.
Images use the existing plain TCP connection; use a trusted network.

Upgrade the hub and executing desktop together for image support. The protocol's
frame limit is now **16 MiB** to allow for Base64 encoding and message metadata;
text-only message formats remain unchanged.

Receive loops retain each in-flight frame read while sending messages. Cancelling
and restarting a partial read would interpret JSON body bytes as a length prefix
(for example, `":17` becomes `925973026`), not an actual oversized message.
Oversized frames remain fatal; unknown JSON messages are skipped only after their
complete frame has been consumed.

## CI tests

CI and local verification use `cargo build --locked` and `cargo test --locked`
with the normal parallel test runner. The repository retains 46 test attributes
(`#[test]` and `#[tokio::test]`, including parameterized attributes); dedicated
test files, including `src/hub/tests.rs`, stay below 1,500 lines. Fixtures use
isolated project-local directories and ephemeral ports, never the running hub.

The retained regression suite covers hub connections, multi-device task pools,
dispatch, external links, workspace board, lightweight progress, manual
`continue`, and native AIDE session create/send/read/answer/stop.
Removed-contract tests (completion gates, exclusive evidence binding, automatic
review/continuation, full process feedback, and long agent-rule wording) and
pixel-level layout assertions are removed. Tests use local mocks rather than
live services. The one ignored AIDE child entry is executed by its parent test
in an isolated process, not skipped behavior.

Task-pool snapshot publication coalesces updates per subscriber. Cancelling its
runtime releases the pending publication slot, so later subscriptions can
publish again rather than waiting indefinitely. The review-return regression
checks silent completion and dispatching a new request to the same executor.
Path fixtures accept both absolute and home-relative workspace displays.

## Tool permissions

The desktop answers every Copilot tool approval (`permission.request` and `permission.requested`). There is no `--allow-all` on the Copilot process.

With no `permissions.json`, rumi still approves each request once (`approve-once`), which is the previous behavior. To keep an always-on desktop from running every tool, put an allowlist in the data directory (`~/.rumi`, or `--data` / `RUMI_DATA`):

```json
{
  "allow": ["read", "view", "grep", "shell"]
}
```

The file is read again on each request. Delete it to go back to allow-all.

Rules:

- Names are case-insensitive. `*` is a wildcard (`mcp/*`, `mcp/github/*`, `*`).
- A missing file allows every tool. `"allow": []` denies every tool.
- A file that is empty, not JSON, or the wrong shape denies every tool until it is fixed. A typo does not fall open.
- Matching uses the permission kind and the tool name. Kinds are `shell`, `write`, `read`, `mcp`, `url`, `memory`, `custom-tool`, and `hook`.
- These names are the same gate: `shell` and `bash`; `write` and `edit`; `read` and `view`.
- `shell` or `bash` allows every command. The file does not look at the command text.
- MCP tools also match `server/tool` and `mcp/server/tool`.

A denial is sent straight back to Copilot as `reject` with a Chinese reason, and the job ends with that reason instead of waiting on the approval. The room and `rumi send` show the same line, and it is appended to `error.log`. For example: `已拒绝 shell：不在 permissions.json 允许名单里`. A broken file says `permissions.json 读不了`.

## Phone

A Pixel (or any Android phone) on the same LAN can join as chat-only: `agent = false`, `editor = false`. It does not run Copilot. See [mobile/android/README.md](mobile/android/README.md).

The installable APK is built by the **Android APK** GitHub Actions workflow. After a green run, download it from that run’s **Artifacts** section (`rumi-apk` → `rumi.apk`). Details, including how to add `SIGNING_*` secrets, are in the Android README.

## Several devices

The same name can be online more than once. `Join` takes an optional `device` label (`MacBook`, `Pixel`) and `client_kind` (`desktop`, `phone`, or omitted for unknown). Presence shows those as 桌面, 手机, or 未知. The desktop client sends `desktop` and stores the label in the data directory (`device`, next to the chat log). `Join::chat` in `rumi-core` is a phone; set `device` to something stable.

A reconnect with the same name and the same label replaces the old socket. The room does not get a second "进入", and dispatch still targets that name. A different label is a second live client. An empty label cannot be matched, so another join of that name is still rejected with 名字已被占用. The label is a display hint, not a login: deleting the file or changing it looks like a new device, and it does not prove who is connecting. `rumi send` ignores the fields and stays out of presence. Jobs still run on the seat that joined with `agent` (the desktop that holds the name, or another agent device of that person).

### Deployment status

`rumi device status [--device DEVICE_OR_EXACT_TARGET] [--data DIR]` reads the
configured Hub's device directory as JSON. It never starts a Hub or changes the
preferred connection. Each device has one `deployment` snapshot and a `summary`
shared with the TUI device rows (`落后 N`, `脏`, `需重启 hub/runner/tui`).
`待构建` distinguishes source newer than the release binary from a process
that only needs restarting.
Hub, runner and TUI refresh snapshots every 30 seconds; the newest online
snapshot for a device is used by both directory replies and presence.

Snapshots include the repository path, full HEAD, dirty flag, local
`refs/remotes/origin/main` SHA and behind count, release path/version/SHA/mtime,
and each live process's PID, compiled-in version/SHA and start time. The behind
count is relative to the **last fetched** tracking ref, not a remote network
probe. Cargo metadata resolves the configured target directory. Processes
self-register under the data directory's `runtime/`; exited/reused PIDs are
excluded using the OS process start identity. Commands and credentials are not
included in snapshots. Missing refs, binaries or version reports remain
unknown, not zero/clean/current. Older processes that do not self-report cannot
have their running SHA inferred from a replaced executable.

`rumi update` uses the same collector and restart predicate after fetching,
fast-forwarding and building the release binary. A changed SHA or a release
mtime newer than process registration marks a known process for restart.
Known outdated runners are drained and restarted, retaining their arguments; an older
local hub is queued for idle-time restart by the same module as `/reload`.
The one-line summary includes HEAD, binary version, and runner/hub activation
status. Deferred-worker errors are written to `reload.log`; waiting is bounded
to 24 hours. Building alone does not prove that running processes adopted it.
