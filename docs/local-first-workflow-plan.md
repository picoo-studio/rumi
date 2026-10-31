# Rumi 本地工作流 MVP — G2 Task 计划

**状态：** **G2 已批准**（2026-10-31，Asia/Shanghai）；关键决策已写入正文；实现可按本计划与权限范围开始
**需求基线（G1，已确认）：** [requirements](local-first-workflow-requirements.md)
**范围：** Rust 核心/桌面端；`mobile/` 不纳入
**分支：** `local`

## 目标与方案

交付单桌面、本机工作区、单执行 agent 的本地 workflow，覆盖需求、计划、执行、证据和最终验收。普通聊天与显式 Copilot 旧模式保持独立。方向是“增量补齐现有能力缺口”，不是另建一套 TUI、Job 引擎、模型 HTTP client 和工具注册系统。

提议沿用现有 `current/tasks` 两页的视觉与交互习惯：在 current 输入 `/workflow ...`，在 tasks 中呈现本地 workflow；不增第三个主页签。普通 `/task` 仍走 Hub Job 路径。workflow 的账本、批准、状态推进与执行证据只写本机 workflow 存储（建议 `RUMI_DATA/workflows/`，默认 `~/.rumi/workflows/`），不经 Hub、不广播；UI 只复用呈现方式，不复用 Hub Job 数据源。tasks 内 UI 采用已决方案 **B**（Hub Jobs / Local workflows 子视图；见「已决事项」）。`/workflow approve <版本>` 打开当前关口的审核表单；G2 在同一表单中分别决定“批准计划”和“批准权限”，任一未批准都不执行。设计取舍放在计划里，不设第四个人工关口。

### 并行拆分原则

T0 存量体验基线已完成，T1 可行性验证可独立进行；两者都作为 T2 共享骨架的输入。随后 T3–T7 五条工作流并行，各自只改分配的模块/文件。并行模块复用已有基础设施，不争改共享入口或相互依赖；最终由 T8 集成、T9 验收。

```text
T0 现状基线 [完成] ─┐
                    ├─ T2 共享骨架 ─┬─ T3 模型适配 ─┐
T1 可行性验证 ─────┘               ├─ T4 批准元数据 ┤
                                    ├─ T5 现有 TUI  ─┤
                                    ├─ T6 工具调用  ─┼─ T8 集成 → T9 验收
                                    └─ T7 离线隔离 ─┘
```

除图示依赖外不添加隐式依赖；任务先后顺序不等于依赖。

### Hub 并行文件边界（2026-10-31）

`src/hub.rs` 已按职责迁入 `src/hub/`；`mod.rs` 仅保留 `Inner`/`Hub` 状态与入口编排，跨文件实现通过 `pub(super)` 协作。保持 Hub 既有运行行为，此前只拆 Hub；根目录归类现已获批，见下表。

| 独占路径 | 职责 |
|---|---|
| `src/hub/mod.rs` | `Inner` 字段、`Hub`、`start_hub`、socket `handle` 与模块接线；共享入口协调者，禁止继续堆业务实现 |
| `src/hub/types.rs` | Hub 内部 Job/Seat/AskFlags/Life/ReviewEvent/CompactPending/AgentRouteRequest |
| `src/hub/outbox.rs` | 有界发送队列、慢客户端重试和帧投递 |
| `src/hub/presence.rs` | peers/agents/device presence、runner/host 解析及本地 agent 路由快照 |
| `src/hub/join.rs` | join/leave/takeover/rename/greet/editor claim 与座位生命周期 |
| `src/hub/dispatch.rs` | 客户端消息分发、Say/HTTP dispatch 入口及 runner 解析 |
| `src/hub/jobs.rs` | Job 创建/排队/启动/结算/提升/交接、review、task 归档与回推 |
| `src/hub/mount.rs` | mount/grant/voice-ready/owner 与 mount/editor 持久化 |
| `src/hub/history.rs` | room/DM fanout、历史与 compact context 的读写和 transcript |
| `src/hub/clear.rs` | clear/compact/cancel 与清理受影响 Job |
| `src/hub/util.rs` | Hub 纯格式化、命名和匹配 helper |
| `src/hub/tests.rs` | Hub 网络/行为/重启回归测试；产品实现文件的 owner 不在此 |

并行时各负责人只修改上表独占路径；跨职责契约不够先集中协调 `mod.rs`，避免多人争改入口。拆分期间仅作可见性调整和实现搬迁，不改变协议或业务规则。离线验收：`cargo check --workspace --offline`、`cargo test --workspace --offline --lib hub:: -- --test-threads=1`。

### 根目录 hub/agent/client 边界（2026-10-31，已批准）

用户已批准根目录职责归类；沿用已拆好的 `hub/`，仅搬迁实现和更新 Rust 路径，不改协议、业务行为或 Cargo 依赖。`copilot.rs` 本波只迁入 `agent/`，进一步拆文件另议。

| 路径 / 独占所有权 | 职责与包含文件 |
|---|---|
| `src/hub/` | 已拆分的 Hub 房间/座位/分派/Job 生命周期；保留上述子文件所有权 |
| `src/agent/` | 本机 worker/模型/工具：`archive.rs`、`backends.rs`、`compact.rs`、`copilot.rs`、`intent.rs`、`job_loop.rs`、`ledger.rs`、`local_intent.rs`、`local_model.rs`、`perm.rs`、`prompt.rs`、`tools/` |
| `src/client/` | 连接/发送/桌面：`device.rs`、`http.rs`、`send.rs`、`theme.rs`、测试用 `core_client.rs`、原样迁入的 `tui/` |
| `src/jobs/`、`src/workflow/`、`src/offline/` | 保持既有物理位置、职责和子文件所有权 |
| `src/cli.rs`、`jobs_cli.rs`、`protocol.rs`、`wire.rs`、`lib.rs`、`main.rs` | 保持根目录；本波仅按需更新调用路径和 `lib.rs` 模块声明 |

**接线规则：** `lib.rs` 声明 `mod agent; mod client;`，两个新 `mod.rs` 仅用 `pub(crate) mod` 声明实现，不设根模块兼容别名、不用 `#[path]`。跨目录使用真实路径（如 `crate::agent::copilot`、`crate::client::tui`）；目录内保留原子模块的 `pub(super)` 边界。HTTP 虽由 Hub 入口启动，本次明确归连接/发送目录 `client/`，不改变运行位置或网络策略。

**并行规则：** 目录是职责分类，不是一位负责人独占全部实现；每个文件/工具子文件仍由单一负责人维护。共享入口 `lib.rs`、`agent/mod.rs`、`client/mod.rs`、`hub/mod.rs` 由接线协调者集中维护，功能任务不得堆实现或争改入口；契约变化先协调。旧 T3/T5/T6 及 TUI 表中的所有权跟随新路径，不扩大功能范围。

```text
src/
├── agent/
│   ├── mod.rs
│   ├── archive/backends/compact/copilot/intent/job_loop/ledger.rs
│   ├── local_intent/local_model/perm/prompt.rs
│   └── tools/{mod,echo,plan,workflow}.rs
├── client/
│   ├── mod.rs
│   ├── core_client/device/http/send/theme.rs
│   └── tui/                 # 原子文件整体迁入，仍保持薄入口
├── hub/                     # 已完成拆分，不回退
├── jobs/
├── workflow/
├── offline/
└── cli/jobs_cli/protocol/wire/lib/main.rs
```

**验收方法：** `cargo check --workspace --offline`；仓库内 `TMPDIR` 下定向 `cargo test --workspace --offline --lib agent::`、`client::`（含 `client::tui::`）、`hub::`，各带 `-- --test-threads=1`；变更 Rust 文件 rustfmt 检查和 `git diff --check`。真实模型/真实 Copilot live 测试仍 ignored，不运行安装、下载或公网调用。入口行数：`agent/mod.rs` **14**、`client/mod.rs` **9**、`lib.rs` **58**；Hub 入口仍为 **261**、TUI 入口仍为 **693**。源码逐文件比对确认只发生搬迁、引用/源码指针与 include 路径调整、rustfmt 格式化；`lib.rs` 只改模块接线。

**本波验收结果：** 上述离线 check、64 个变更/迁入 Rust 文件的 rustfmt 检查及 `git diff --check` 通过。`agent::` 129 passed / 4 ignored（tools 15、perm 7）；`client::` 167 passed（含 TUI 119），workspace core-client 另 2 passed；`hub::` 63、`workflow::` 30、`offline::` 4、`jobs::` 13 passed。workflow 工具测试被两个筛选重复命中，去重 **407 passed / 4 ignored**。目录总行数含单测：agent 16 个 Rust 文件 / 10261 行、client 31 / 15671、hub 12 / 8965；只表示搬迁后的规模，不作为功能新增。测试临时数据仅在仓库 `target/`，未安装/下载、未公网调用、未改 Cargo 清单/锁文件、未提交/推送。

## 已决事项（正文约束）

1. **UI：** 采用方案 **B**——在现有 tasks 页增加「Hub Jobs / Local workflows」子视图切换；列表与详情复用当前布局，数据源与生命周期分离。不采用 A（混合列表）或 C（新主页签）。
2. **隔离降级：** macOS 无法证明公网阻断时，T1 以「可证项通过 + 不可证项记 blocked/降级」收口；T7 / 真隔离副作用执行保持 **blocked**，不得伪造成功。账本、UI、mock、模型适配路径可继续推进。
3. **权限边界（本批准）：** 仓库内改动与离线 `cargo fmt/check/test` 可做；**不**授权安装/下载运行时或模型、公网调用、改全局网络、仓库外写入、提交/推送。`RUMI_DATA/workflows/` 属产品运行时另批。`prepare-local-model.sh` 未授权。
4. **根目录归类：** 已批准并完成 `hub/agent/client` 物理边界；`jobs/workflow/offline` 和根协议/CLI 文件位置保持，不回退布局，不继续拆 Copilot。
5. **默认 runtime = local：** 普通房间任务/chat、steer、compact 默认使用本机 Ollama；未配置 runtime 或省略该字段都为 local。本地不可用、超时、坏响应或超限必须明确失败，绝不启动 Copilot 回退。仅 `RUMI_RUNTIME=copilot` 或数据目录 `local-intent.json` 的 `"runtime":"copilot"` 显式选旧模式；环境优先，未知值报错。意图分类仍保持原短超时和原分类/路由失败处理，不决定执行后端。
6. **共用模型配置：** 执行使用同一个 `address`/`model`；未配置时为 `127.0.0.1:11434` / `qwen3:4b`，不自动安装、启动或下载。`timeout_ms` 仍为意图分类（默认 1500 ms），`execution_timeout_ms` 为执行整轮总预算（默认/最大 120000 ms，最小 100 ms）；共享 loopback client 禁代理/重定向/cloud 模型名，请求 128 KiB、响应最多 1 MiB。普通 task 使用现有 `permissions.json` 策略和 Registry，仅有纯 echo/plan；不沿用为 workflow 的 G2 授权，也不宣称真隔离或文件/shell 能力。

### 默认本机执行实施记录

| 独占路径 | 职责 / 接线边界 |
|---|---|
| `src/agent/local_exec.rs` | 严格 runtime/config、Ollama 原生 tool_calls、至多 8 轮、取消/限额/失败关闭、安全进度与本文件 mock 测试 |
| `src/agent/local_model.rs`、`local_intent.rs` | 同一个 HTTP 传输，增加完整 message 响应；共享配置接受 runtime/执行超时，分类超时不扩大 |
| `src/client/tui/jobs_run.rs` | drive/compact 选择后端；注入配置供独立 mock 验收，不增加自动回退 |
| `src/client/tui/agents.rs`、`reporting_tests.rs` | local 禁止 Copilot mount 预热；旧假 Copilot 回归显式选旧模式，不依赖全局环境修改 |

共享入口例外仅 `agent/mod.rs` 声明 `local_exec`、`tui/mod.rs` 启动预热 gating 与 compact helper 调用；不改 `lib.rs` / `workflow/mod.rs`，不回退 Hub/TUI 拆分。进度公开行只有固定 Status/Milestone，Trace 留私有日志，推理字段与工具参数/结果不广播。默认本地的用途是给永杰验证执行机制，不是替代全部云端工具能力。

**验收：** 仓库 `target/local-exec-test-tmp/` 下 `cargo check --workspace --offline`、变更文件 rustfmt 与 `git diff --check` 通过；`agent::local_` **19 passed / 2 ignored**、`client::tui::` **120 passed**、`workflow::` **30 passed**（共 169 passed）。mock 覆盖文本、工具多轮/plan、未知/禁用/坏参数、HTTP/坏响应/超限/超时、不可用、取消与轮次上限；验证总预算不是每次请求各自重新计时。真 Ollama/Copilot live 测试仍不运行。T1 公网出站不可证，T7 真隔离及 workflow 真模型副作用仍 **blocked**；用户 workflow 磁盘写入未启用。未安装/下载、未公网、未提交/推送。

## Tasks

### T0 — 记录存量桌面体验基线（已完成）

- **范围：** 根据桌面 TUI 源码/README 记录现有页面、导航、任务操作、数据流和已有/缺失的人工审核能力。
- **产物：** 本文件附录 B（原独立 baseline 文档）；明确它是代码事实基线，不是运行时截图或目标设计。
- **依赖：** 无；已完成。

### T1 — 本机模型/隔离可行性验证

- **范围：** 核实现有 macOS 进程级隔离能力、loopback 例外和模型服务协议所需能力。
- **限制：** 只用本机策略检查、mock 和 loopback；不向公网发探测，不改全局网络设置，不安装/下载。
- **完成：** 有可重复的隔离策略测试方法和 go/no-go 结论。
- **降级（写进计划，供 G2 确认）：** 若无法在「不改全局网络设置、不安装额外隔离工具」的前提下证明公网出站被拒，则 **T7 执行隔离与依赖真模型的副作用执行标为 blocked**；T2–T6、T8 中不依赖真隔离的账本/UI/mock/模型适配仍可继续。不得把「仅 loopback 通」宣称为离线可用。
- **依赖：** 无。

#### T1 验证记录（2026-10-31）

- **本机策略检查：** macOS 27.2 有 `/usr/bin/sandbox-exec`。本机 mock 验证了 `(allow default)(deny network-outbound)` 会拒绝进程对 loopback mock 的连接；再显式允许 `localhost:<mock-port>` 后，同一进程可访问 loopback mock。可重复执行 `bash scripts/test-local-isolation.sh`；脚本只绑定 `127.0.0.1` 的临时端口，不写文件、不联系非 loopback 地址，也不改系统策略。该脚本是策略能力探针，不是 T7 执行器接线或生产隔离实现。
- **模型协议：** `src/agent/local_intent.rs` 现有 loopback 客户端强制 loopback IP/非零端口，禁用代理和重定向，并限制响应大小及超时。mock 测试覆盖结构化分类/路由、HTTP 错误、重定向、超限响应和超时；无需真实模型或运行时。已通过 `cargo test --workspace --offline --lib local_intent::tests -- --skip optional_config_limits_local_access_and_skips_unbounded_input`（3 passed、2 ignored）；为避免仓库外临时文件，跳过会创建临时目录的配置测试。`cargo check --workspace --offline` 通过。
- **结论：可证项通过，公网出站不可证，T1 降级收口。** 本机验证只证明 macOS 进程策略能拒绝 outbound 并可精确放行一个 loopback mock；按本任务禁止公网探测的约束，不能声称公网出站已被阻断，也不能把本机策略检查当成真实公网封锁证明。
- **对后续的影响：** T7 的执行隔离与依赖真模型的副作用执行保持 **blocked**，不得启用或报告“离线执行成功”。T2–T6、T8 中不依赖真实隔离的账本、UI、mock 与模型适配工作可继续；真实模型/运行时及用户数据路径仍需各自按权限准备和批准。

### T2 — 共享骨架、接口与文件所有权

- **范围：** 建立可编译的最小 workflow 模块骨架、必要数据/API 契约和 mock harness；记录既有代码复用边界及 T3–T7 文件所有权。只为真正缺失的功能预留入口，不先造平行模型 client、Job 引擎、TUI 或工具系统。
- **所有权：** 共享类型和入口声明，包括 `src/lib.rs`、`src/workflow/mod.rs`、`src/client/tui/mod.rs`。预留 `/workflow` 路由钩子（本波 TUI 拆分后位于 `src/client/tui/commands.rs`）及可编译的 `src/client/tui/workflow_ui.rs`；只负责路由/接口，不实现完整界面。T5 后续只实现 UI 文件，不改 `src/client/tui/mod.rs` 或命令路由。并行模块不改共享入口，也不新增 Cargo 依赖。
- **完成：** 空实现可编译；各并行模块能只依赖契约独立实现和测试；集成入口无须多个并行任务同时修改。
- **依赖：** T0 基线已记录、T1 验证已完成（本机可证项通过，公网阻断降级收口）。

#### T2 实施约定

以下占位/边界描述记录 **此前 T2 波次**；当前实现状态以「T3–T7 实施与验收记录」为准。

- `src/workflow/mod.rs` 仅声明模块并 re-export：共享数据在 `types.rs`，进程内 `WorkflowApi`、`WorkflowStore`、`LocalModel`、`WorkflowToolExecutor`、`OfflinePreflight` 在 `ports.rs`，测试 fake 在 `testing.rs`。实现下沉到所有权文件，默认模型/工具失败关闭、隔离为 blocked；不经 Hub。
- 既有能力复用：T3 延续 `src/agent/local_intent.rs` 的 loopback HTTP、代理/重定向禁用、超时/响应限额；T6 复用 `src/agent/tools::Registry` 与 `src/agent/perm::PermissionPolicy`；T5 延续 `src/client/tui/tasks.rs` 布局/交互惯例，但 workflow 数据不复用 Hub Job。T7 受 T1 降级约束，真隔离与真模型副作用执行保持 blocked。
- 本波交付可独立验收的边界而非完整产品：`model.rs` 验证内存版本/G1/G2 审核与失效；`store.rs` 提供纯路径 API、版本化编解码与内存存储；`local_model.rs` 提供 loopback HTTP mock 可测传输（未接旧意图分类、未实现 tool-call/schema 完整校验）；`executor.rs` 默认拒绝；`engine.rs` 只通过 Store trait 读取并拒绝执行命令；`offline` 报资源观察及 blocked 隔离。各文件含本地测试，无 `todo!()` 假实现。不新增 Cargo 依赖。
- `/workflow` 当前仅命中本地占位路由并提示尚未启用，不调用 Hub、不发送消息；TUI 具体子视图及操作留给 T5。

| 路径（一个交付物） | 负责人 | 禁止改 |
|---|---|---|
| `src/workflow/types.rs`、`ports.rs`、`testing.rs` | 共享契约协调者 | 并行功能任务不得修改 |
| `src/agent/local_model.rs`（传输）；`src/agent/local_intent.rs` 仅最小接线 | T3 | 共享入口及其他负责人文件 |
| `src/workflow/model.rs`（领域规则） | T4-领域 | 共享入口、store 及其他负责人文件 |
| `src/workflow/store.rs`（路径/编解码/存储） | T4-存储 | 共享入口、model 及其他负责人文件 |
| `src/client/tui/workflow_ui.rs`、`src/client/tui/tasks.rs`（UI=B） | T5 | 共享入口及其他负责人文件 |
| `src/workflow/executor.rs`、`src/agent/tools/**`（注册接线） | T6 | 共享入口及其他负责人文件 |
| `src/offline/**`（资源观察/隔离评估） | T7 | 共享入口及其他负责人文件 |
| `src/workflow/engine.rs`（通过 ports 编排） | T8 | 共享入口及 T3–T7 实现文件 |
| `src/jobs/plan.rs`、`persist.rs`（旧 Job 存储适配） | Job 维护者，按文件单人 | workflow 文件及无关 Job 查询逻辑 |

**并行规则：** 一片可独立验收的交付物对应一位负责人；T4 两文件若并行则分两个负责人。共享入口 `src/lib.rs`、`src/workflow/mod.rs`、`src/client/tui/mod.rs` 一次声明后禁止 T3–T8 再改，契约不足先停下集中协调，不自行扩接口或 Cargo 清单/锁文件。依赖单向：UI → API trait；engine → Store/model/tool/preflight ports；实现不依赖 TUI、不经 Hub。T4-存储仅消费领域公开校验 API，不改领域文件；其余实现仅消费共享 types/ports，以 fake 独立测试，不依赖其他任务的具体实现。

T5 的 `route(ui, args)` 钩子保留（调用已迁至 `commands.rs`）；子视图类型/切换及本地 API 投影在 `workflow_ui.rs`，尚未接入布局，不改变旧 tasks 页面。Job 侧只迁移 `jobs.rs` 为 `jobs/mod.rs`，抽出 plan/persist 并 re-export 原 API，保留旧失败行为与查询/历史测试，不重写 Job 系统。

#### TUI 并行边界（本波加严）

`tui/mod.rs` 由 6409 行缩至 **693 行**，只保留入口声明、共享导入与 `run_client` 编排；状态在 `state.rs`，跨文件 API 用 `pub(super)`。原事件/渲染/任务测试按职责迁入各文件的 `boundary_tests`，`tests.rs` 只保留共享 fixtures；已有 frame/transcript/tasks/reporting 测试保留。单元测试约束主入口不得超过 1200 行。禁止继续向主入口堆实现，契约变化先由入口协调者集中处理。

| 独占路径 `src/client/tui/` | 负责人/职责 | 禁止改 |
|---|---|---|
| `state.rs` | 状态协调者：UiState、消息与任务状态类型 | 其他实现及共享入口 |
| `input.rs` | 输入负责人：键鼠、粘贴、复制、编辑/滚动 | commands、completion、共享入口 |
| `commands.rs` | 命令负责人：slash 分发、普通发送与 workflow 路由 | 输入/任务实现、共享入口 |
| `mentions.rs` | mention 负责人：解析、边界、路由判断 | UI 绘制、共享入口 |
| `completion.rs` | 补全负责人：Hit/Slot、候选及选择 | 命令执行、共享入口 |
| `net_apply.rs` | 收件状态负责人：ServerMsg、hist、气泡、unread | 执行泵、共享入口 |
| `jobs_queue.rs` | 队列负责人：取消、断线挂起、重派与准入 | 执行实现、共享入口 |
| `jobs_run.rs` | 执行负责人：启动/drive/bot/chat 路由 | 队列/网络状态、共享入口 |
| `run_log.rs` | 证据负责人：执行日志与草稿限额 | 执行泵、共享入口 |
| `agents.rs` | agent 负责人：挂载、cwd/context、presence、命名 | 补全/命令分发、共享入口 |
| `reconnect.rs` | 连接负责人：boot/dial/net loop/backoff | Job 重派实现、共享入口 |
| `terminal.rs`、`update.rs` | 分别由终端生命周期/更新负责人维护 | 任务、workflow、共享入口 |
| `workflow_ui.rs` | T5-local：子视图/本地 API 投影 | Hub 数据/共享入口 |
| `tasks.rs` | T5-Hub：旧任务列表/详情/操作（与 T5-local 分人） | workflow 规则/共享入口 |
| `tests.rs`、`reporting_tests.rs` | 测试协调者：fixtures/TCP mock 集成 | 产品实现/共享入口 |

现有 `frame.rs`、`transcript.rs`、`composer.rs`、`clipboard.rs`、`paint.rs`、`status.rs`、`suggest.rs` 各按文件单人负责；不与上述工作者同时改同一文件。任务排序不构成依赖，除共享状态/ports 外可用本文件测试独立验收。实现是移动与可见性调整；唯一行为修正是补齐原回归测试已要求的「滚轮清除旧提示」，原实现缺少该清理。本波没有改变协议、Copilot/Hub 执行路径或导航产品设计。

以下树为此前拆分后的布局；现行位置以「根目录 hub/agent/client 边界」为准。

```text
src/
├── jobs/{mod,persist,plan}.rs
├── local_model.rs
├── offline/mod.rs
├── workflow/{mod,types,ports,model,store,executor,engine,testing}.rs
└── tui/
    ├── mod.rs                   # 入口/编排，不堆实现
    ├── state.rs
    ├── input.rs
    ├── commands.rs
    ├── mentions.rs
    ├── completion.rs
    ├── net_apply.rs
    ├── jobs_queue.rs
    ├── jobs_run.rs
    ├── run_log.rs
    ├── agents.rs
    ├── reconnect.rs
    ├── terminal.rs
    ├── update.rs
    ├── tests.rs
    ├── workflow_ui.rs
    └── tasks/frame/transcript/composer/...  # 已有职责文件保留
```

**未交付：** 真实模型选择、通用 tool-call loop、磁盘 workflow 写入、执行许可与取消、完整 G1→G3 编排/UI/端到端；T7 真隔离和真模型副作用执行仍 blocked。离线验证用 `cargo check --workspace --offline`；相关单测分别筛选 `workflow::`、`offline::`、`local_model::`、`workflow_ui::`、`jobs::`。Job 与旧 local-intent 配置测试须将 `TMPDIR` 指向仓库内专用临时目录，不写 `RUMI_DATA/workflows/`。

**本波边界验证：** `cargo check --workspace --offline` 通过；TUI 全部 116、workflow 13、offline 2、local_model 4、jobs 13、旧 local-intent 4 项测试通过（真实模型 2 项仍 ignored）。修改文件 rustfmt 与 `git diff --check` 通过；测试临时目录均通过 `TMPDIR` 限制在仓库内。模型 mock 在指向 loopback 无效端口的代理环境下仍通过；只验证禁代理/重定向与本地响应限额，不证明真实公网阻断。逐函数对照原 TUI 的 226 个函数体，除既有 `/workflow` 钩子及上述滚轮提示修正外保持一致。

#### T3–T7 实施与验收记录

T3–T7 波次按既有所有权实现功能；此后根目录 hub/agent/client 归类已另获批准。**可证部分交付；真隔离与真实副作用执行仍 blocked，不宣称完整产品闭环。**

| 任务 / 独占路径 | 本波交付 | 结论 / 边界 |
|---|---|---|
| T3 `local_model.rs`、`local_intent.rs` | 共用 loopback HTTP；禁代理/重定向；100 ms–120 s 传输上限（执行波次扩至 120 s；意图配置仍至多 5 s）、128 KiB 请求、配置化响应上限（至多 1 MiB）；输出 schema 与 final/tool_calls 协议校验 | 成功、坏 schema、重复 call ID、未知工具、HTTP、超限、超时、不可用 mock 通过；旧分类/路由 prompt 与选项保留；workflow 无 Copilot 回退 |
| T4 `workflow/model.rs` | 版本/批准失效、G1/G2/G3、合法迁移、取消、缺项与隔离阻断、未知副作用恢复 | 禁止越关、过期批准、执行中修订、终态复活；恢复执行/验证态为 blocked，不自动重放 |
| T4 `workflow/store.rs` | 版本化编解码、内存及显式目录文件存储；4 MiB 上限；校验产物/版本/摘要一致；排他 pending、sync/原子替换、比较保存 | 损坏/错版本/错 ID/符号链接/未完成事务显式失败；拒绝回滚与同版本改产物；旧模型结果不能覆盖新批准需求；文件测试只写仓库 `target/` |
| T5 `tui/workflow_ui.rs`、必要的 `tasks.rs` | UI=B；独立本地列表/详情/滚动；三关产物/批准展示；`approve <版本>` 只开表单；G2 分别选择计划/权限，再提交；fake API 验证 | 不发送 Hub 消息，旧 `/task` 与 current 草稿/导航回归通过；默认仅本会话内存 API，退出不保留，未启用用户磁盘账本 |
| T6 `workflow/executor.rs`、`tools/workflow.rs`、工具入口声明 | workflow 专用默认拒绝 `PermissionPolicy`；每次重新读取批准状态；绑定精确 workflow/task/版本/cwd/路径/工具/参数；复用 Registry | 仅固定无 I/O 的纯 echo 可在批准 mock 中返回实际 JSON，退出码为 `None`；越界/符号链接/改参数/未批准/取消均拒绝；旧 Copilot 默认权限不变 |
| T7 `offline/mod.rs` | 显式本机资源 manifest；工作区、非空模型文件、可执行位、缓存目录/所列文件可读性检查；缺失/空缓存/未知资源拒绝 | 不启动运行时、不下载、不探公网；生产构造不接受 mock 资源观察；所有报告始终携带 T1 blocked 原因与复测脚本 |
| T8 `workflow/engine.rs`（部分） | 注入 model/store/preflight；草稿、修订、审核、取消、恢复；内存 API 工厂集中在 engine，UI 操作只走 WorkflowApi | mock 跑通草稿→G1→模型计划→G2→持久状态 blocked；即使 mock 报 Enforced 也不启动执行器；本地模型失败记录 blocked、无回退 |
| T9 两份 local-first docs（部分） | 本表、重跑方法、已证/缺口清单 | 非真实模型/真实隔离端到端验收，不宣称生产可用 |

**契约集中补齐：** `types.rs` 增加需求/计划修订与取消命令，并拒绝 tool invocation 未知字段；`ports.rs` 增加审核产物读取 `inspect` 与 `save_if_current` 比较保存（文件存储在 pending 锁内比较）；`testing.rs` 补产物 fake、显式响应状态和仓库内 fixture。这些是串行协调补丁，之后仍归共享契约协调者，不授权并行任务任意改入口。`lib.rs`、`workflow/mod.rs`、`tui/mod.rs` 本波未改；`commands.rs` 仅更新旧占位测试断言，命令路由未变；`tools/mod.rs` 仅声明 workflow 工具子模块，旧 builtin/权限未变。

**协议与使用约定：**

- 输出 schema 支持 `type/properties/required/additionalProperties/items/enum/const/oneOf/minItems/maxItems/minLength/maxLength`；不支持的关键字在 HTTP 前显式失败，不假装支持完整 JSON Schema。tool-call 使用 `kind=tool_calls` 与 `calls[{id,name,arguments}]`，一次 1–8 个、ID 唯一、工具和参数必须匹配公布 schema；模型响应不是批准。
- 账本路径仍由 `LedgerPaths::new(已批准 data dir)` 纯计算为 `workflows/<id>.json`。`FileWorkflowStore::open` 必须显式给出已批准的绝对目录，不读 HOME/RUMI_DATA、不自动接到桌面；测试目录在仓库内。磁盘记录只支持当前快照，不是完整追加审计历史；现有私有稳定目录是前提，路径检查不是系统隔离的替代品。
- `/workflow <需求>` 创建内存草稿；`/workflow list`、`show <id>` 查看；`approve <版本>` 打开当前 G1/G2/G3 表单；`cancel` 取消所选 workflow。默认桌面未接自动真模型规划，G2/G3 UI 由注入 fake API 独立验证；内存会话不能被当作已完成磁盘恢复。
- 预检 manifest 是本地路径存在/类型/可读性观察，不证明运行时健康、模型已加载或所有依赖均齐；必须显式列出所需固定资源。`bash scripts/test-local-isolation.sh` 只作 loopback 复测，成功仍不等于公网出站被阻断，预检不会自动运行脚本。

**blocked / 未验收：** T7 真隔离、T6 真实文件/命令副作用工具及其非零退出/运行中取消测试，均受 T1 降级阻断；没有提供绕过标志或未隔离的命令执行后门。真实模型/运行时未准备或实测，未做公网探测；用户 `RUMI_DATA/workflows/` 写入仍未授权。完整规格/任务 DAG、通用执行 tool-call loop、追加证据历史、自动验收汇总及真模型 G1→G3 属尚未完成的 T8/T9 产品验收，不以 mock 成功代替。

**离线重跑（只写仓库测试目录）：**

```sh
mkdir -p target/local-workflow-tests/tmp
cargo check --workspace --offline
for suite in workflow:: agent::local_model:: offline:: client::tui:: agent::local_intent:: agent::tools:: jobs:: agent::perm::; do
  TMPDIR="$PWD/target/local-workflow-tests/tmp" \
    cargo test --workspace --offline --lib "$suite" -- --test-threads=1 || exit 1
done
```

模型 mock 已在 `HTTP_PROXY/HTTPS_PROXY/ALL_PROXY=http://127.0.0.1:9`、空 `NO_PROXY` 的进程环境下重跑 `local_model::` 与 `local_intent::` 通过，证明客户端确实禁代理而非依赖环境豁免。

**最终验收记录：** `cargo check --workspace --offline`、定向 rustfmt 检查、`git diff --check` 通过。TUI 119、workflow 筛选 30、local_model 7、offline 4、旧 local_intent 4（真模型 2 ignored）、tools 15、jobs 13、perm 7 通过；`tools::workflow` 在 workflow/tools 两个筛选中重复，去重共 **198 passed、2 ignored**。临时文件仅在仓库 `target/local-workflow-tests/`，fixture 已清理。共享入口 `tui/mod.rs` 仍为 **693 行**；未新增依赖、未运行准备脚本、未安装/下载模型、未公网探测、未改全局网络、未写用户 workflow 目录、未提交/推送。

### T3 — 本地模型适配

- **所有权：** 本地推理适配及 `src/agent/local_intent.rs` 的最小接线；不改 TUI/任务入口。
- **内容：** 从现有 local-intent loopback HTTP 能力抽出通用调用层，供意图分类和 workflow 共用；增加 workflow 所需结构化响应和 tool-call 格式；明确失败、不回退。
- **完成：** 复用现有超时、限额、禁代理/重定向模式；mock 覆盖成功、错误 schema、超时、超限响应、HTTP 错误和服务不可用；现有意图分类/路由测试保持通过。
- **依赖：** T2 契约。

### T4 — Workflow 状态与本机账本

- **所有权：** `src/workflow/model.rs`、`src/workflow/store.rs`。
- **内容：** 在 `RUMI_DATA/workflows/`（默认 `~/.rumi/workflows/`）保存 workflow 专属的需求/计划版本、G1/G2/G3 批准、阶段状态和执行证据；不读取/写入 Hub Job/TODO/留档作为 workflow 状态源。
- **完成：** 非法状态/过期批准被拒；修改使相应批准失效；损坏显式报告；从本机 workflow 记录恢复，不重放未知副作用。运行时数据路径须列入 G2 权限确认。
- **依赖：** T2 契约。

### T5 — 三关 TUI 审核

- **所有权：** `src/client/tui/tasks.rs`、`src/client/tui/workflow_ui.rs` 及相应测试；不改 `src/client/tui/mod.rs`（`/workflow` 空路由由 T2 所有并已预留）。
- **内容：** 复用现有 TUI 布局和交互，呈现 workflow 阶段/审核产物；workflow 操作由 T2 路由钩子接到本地 API，不发 Hub 消息。
- **完成：** current 草稿、Tab 导航、旧 tasks 布局与 `/task` 行为不回归；workflow 内容不走 Hub/房间发送路径；只保留 G1/G2/G3 三个审核点，G2 计划与权限同一时机分别决定。
- **依赖：** T2 契约；以 fake workflow API 独立测试。

**UI 约束（已决 B）：** tasks 页「Hub Jobs / Local workflows」子视图；列表/详情复用现布局，数据源与生命周期分离。弃用混合列表（原 A）与新主页签（原 C）。

### T6 — 受限本地工具执行

- **所有权：** 本地模型 tool-call loop 与 `src/agent/tools/` 注册接线；不重做已有工具注册表。
- **内容：** 复用 `tools::Registry`、工具定义及 `PermissionPolicy`；新增 workflow 专用、默认拒绝的策略实现，并只补现有 Copilot CLI 才提供的必要文件/命令工具。每次调用绑定 task、批准版本、cwd 与路径范围。
- **完成：** 临时工作区验证越界路径/符号链接、未授权工具/命令、非零退出、取消和真实工具结果；没有 G2 明确批准的命令/参数不得运行；旧 Copilot/`permissions.json` 默认行为不变。
- **依赖：** T2 契约；以 fake policy 独立测试。

### T7 — 离线资源预检与隔离

- **所有权：** 新增 `src/offline/**`。
- **内容：** 检查本地模型/运行时、构建工具、依赖缓存和工作区；用 T1 验证的进程级机制隔离本地工具子进程，拒绝公网出站及自动下载。
- **完成：** 缺失资源在副作用前阻断；loopback 例外保留；不改全局网络设置。若 T1 为 no-go，本任务不宣称完成隔离，只交付「blocked + 原因 + 可重复检测方法」，不实现虚假离线成功路径。
- **依赖：** T2 契约；以 mock 子进程独立测试。受 T1 go/no-go 约束。

### T8 — 单点集成与 Workflow 编排

- **所有权：** `src/workflow/engine.rs`；只调用 T2 发布的接口，不回改 T3–T7 的模块或共享入口。
- **内容：** 串联本地模型、账本、三关 UI、执行器和离线预检；模型/工具事件不能自行推进批准状态或扩大权限。
- **完成：** G1/G2 未批准时无副作用；只运行已批准且依赖就绪的 task；失败、拒绝、修改和取消均有明确状态；Copilot 不可作为本地模式回退。
- **依赖：** T3–T7 的契约实现完成。

### T9 — 端到端验收与交付文档

- **所有权：** workflow 集成测试，以及 `docs/local-first-workflow-requirements.md` / `docs/local-first-workflow-plan.md`（仅文档同步）；不改各并行模块的实现文件。
- **内容：** 验证完整 G1→G2→执行→证据→G3，恢复、断网、缺失模型及权限拒绝场景。
- **完成：** mock/offline 测试通过；真实模型若尚未由用户准备，明确标记未验证，不宣称生产可用。
- **依赖：** T8。

## G2 文件与命令权限

**允许修改：** `src/**`、`AGENTS.md` 和本地 workflow spec 文档；仅限仓库内。根 `Cargo.toml`/`Cargo.lock` 不在并行任务修改范围；若确认必须加依赖，由集成阶段单一所有者修订计划并重新申请授权。明确排除 `mobile/`、`.git` 历史和仓库外用户文件。

**允许验证：** `cargo fmt --check`、`cargo check --workspace --offline`、`cargo test --workspace --offline`，以及本机 loopback mock、专用临时工作区和子进程测试。缺失 Cargo 缓存时停止，不联网补依赖。

**将来 workflow 执行权限：** 文件工具限制在 G2 批准的工作区/路径；命令执行默认拒绝，每个 task 的确切命令、参数和工作目录必须列入该 workflow 的 G2 计划并获批。产品运行时写入 `RUMI_DATA/workflows/`（默认 `~/.rumi/workflows/`）须由该 workflow 的 G2 明确批准；当前实现阶段的代码修改仍仅限仓库内，测试数据只能写入专用临时目录。当前对本仓库 Cargo 验证的授权不自动扩大为 agent 的任意 Shell 权限或仓库外写入。

**不授权：** 安装/下载运行时、模型或依赖；访问公网；修改全局 PF/Firewall 或其他系统设置；提权；删除用户数据；提交/推送；写入仓库外路径。若后续确有需要，另行申请。

## G2 审核

**G2 结论（已写入正文，实施以「已决事项」为准）：**

1. **计划：** 已批准 T1–T9、T2 后并行与 T8 集成；复用现有 TUI / 模型 HTTP / 工具注册；Hub Job 仅旧 `/task`；workflow 本机独立账本。
2. **权限：** 已批准仓库内改动与离线 `cargo fmt/check/test`；**未**批准仓库外写入、安装/下载运行时或模型、公网、全局网络、提交/推送。`RUMI_DATA/workflows/` 属产品运行时，逐 workflow 另批。`prepare-local-model.sh` 未授权。

实施不得越过正文权限边界。


## G2 批准记录

- **时间：** 2026-10-31（Asia/Shanghai）
- **拍板：** 批准本计划正文（含「已决事项」：UI=B、隔离降级、权限边界）。
- **说明：** 约束以正文为准；本段只作审计时间戳。


---

## 附录 B — 桌面端现状基线（原 baseline，非投票）

挂在本计划下供对照；不单独审批。

## B.1. 页面结构

- 客户端是终端 TUI，使用 Ratatui/Crossterm 绘制与处理键鼠事件。
- 页面顶端有且只有两个主页签：`current` 与 `tasks`。底部是状态提示；`current` 页另显示多行输入区。
- `current` 主体是房间/私信 transcript，支持单行状态/进度、气泡消息、滚动条；如果当前任务有 todos，transcript 上方额外显示执行者、完成数和当前步骤。
- `tasks` 主体为左右分栏：左侧约 38% 显示执行者筛选、任务列表及“新任务”；右侧显示所选任务详情。详情包含状态、执行者/发起人、事项、todo 快照和最近结果。
- 两页共用主页签与底部区域。切到 `tasks` 后隐藏输入区，底部只显示状态提示；页面会保留 current 草稿和聊天滚动位置。
- 列表、详情与 transcript 内容超出可视区时有各自的竖向滚动条；活动任务进度贴近 transcript 区显示。

**主要依据：** `src/client/tui/frame.rs::draw/footer`、`src/client/tui/tasks.rs::layout/draw_tasks`、`src/client/tui/transcript.rs::lines`、`README.md`“任务报告”。

## B.2. 已有交互

### 输入与导航

- `Enter` 发送 current 输入；Tab 补全，Shift-Tab 反向选择；无补全候选时 Tab/Shift-Tab 可切换 `current/tasks`；Ctrl-Space 也可启动补全，↑↓选择候选。
- current 页的 PageUp/PageDown 按视口翻 transcript；tasks 页的 PageUp/PageDown 翻任务列表。鼠标滚轮按悬停区域滚动，任务页列表与详情分别滚动。
- 可点击主页签、任务页筛选/任务行/操作按钮；transcript 支持选择复制、点击名字补 `@名字`、引用回复，以及对错误提示执行交接。
- `tasks` 页不编辑/粘贴/发送输入；Tab/Shift-Tab 返回 current。当前输入框支持多行输入及图片粘贴。
- 底部提示会随连接、补全、图片、排队、私信和当前页状态变化。

### 当前任务操作

- `/task [@agent] 内容` 立即提交独立任务；房间未指定 agent 时交给 `rumi-bot`，私信按当前对方处理。
- `/chat [@agent] 内容` 提交独立只读对话，不调用工具、不自动修改或验收任务。
- tasks 列表展示状态/事项；详情可“对话”。发起人可以对排队/执行中任务“停止”，对 blocked/error/done 任务“继续”。
- 这些操作通过 `ClientMsg` 发给 Hub。状态和任务由现有 Hub/Job 体系管理；todo 由 `rumi_plan` 上报，作为执行计划快照展示。

**主要依据：** `src/client/tui/mod.rs::room_key/handle_cmd`、`src/client/tui/tasks.rs::send/click/draw_tasks`、`crates/rumi-core/src/protocol.rs::TaskAction`、`README.md`“任务报告”。

## B.3. 当前执行与数据流

- TUI 连接 Hub；房间/私信输入、`/task`、`/chat` 经现有协议交给 Hub 路由。
- 桌面 `jobs_run::drive` 默认调用 `local_exec`；仅显式 runtime=copilot 才调用 `copilot::run/run_side/run_voice`，local 错误不回退。
- Hub 记录 `log/jobs` 等 Job 信息；todo 快照另存。进度与最终答复沿现有协议回到房间/任务面板。
- `local_intent.rs` 可选做短时限分类/路由；`local_exec` 共用其 address/model 与传输，单独使用执行预算。
- 该分类/路由路径的异常回退只影响分类与路由；不能据此为本地 workflow 的推理或执行引入回退。

**主要依据：** `src/client/tui/jobs_run.rs::drive`、`src/agent/local_exec.rs`、`src/agent/copilot.rs::run/run_side/run_voice`、`src/agent/local_intent.rs`、`src/jobs/`、`README.md`。

## B.4. 当前已有与尚不存在的审核能力

### 已有

- 任务状态、运行进度、todo 完成数、最近结果，以及停止/继续/对话控制。
- `done`、`accepted` 等 Job 状态展示；它们来自现有 Job/闭环，不等同于本地 workflow 的需求、计划和产物版本审批。

### 尚不存在

- 没有需求规格版本及 G1 用户批准记录。
- 没有在执行前由用户批准、带明确 task 颗粒度/依赖/权限的 G2 计划审核面。
- 没有把实际产物及逐项证据提交给用户决定接受/修改/拒绝的 G3 workflow 关口。
- 现有 todos 是执行中计划快照，不是已批准 task DAG，也不能单独作为最终验收。
- 当前 `tasks` 页由 Hub 的 Job/Task 数据驱动；本机 workflow 账本和不经 Hub 的交互尚未实现。

## B.5. 编排相关代码事实：已有与缺口

本节的缺口列表保留原设计阶段基线，不批准新范围；已落地的本地执行和 workflow 边界以正文实施记录为准。对照结论：编排骨架大体已有；本地优先工作流缺的是另一类能力，不是再发明一套 jobs。

### 5.1 已有（接近「房间 + 闭环派活」编排）

- `src/agent/job_loop.rs` + `RUMI_LOOP`：`continue` / `handoff` / `done` / `blocked`，含迭代上限。
- `src/jobs.rs` / ledger、`rumi send`、HTTP assign：派发、留档与等待完成。
- 进度汇报：`src/client/tui` 的进度/Note 通道与 `reporting_tests`；里程碑相关逻辑在 Copilot 执行路径上。
- agents 职责文件（`~/.rumi/agents` / 仓库 `agents/`）、`permissions.json`、多后端与多设备进房入口。
- 执行内核默认是 loopback Ollama（`src/agent/local_exec.rs`）；Copilot 子进程保留为显式旧模式，不是本地失败回退。

### 5.2 尚不存在（相对「本地优先工作流 + 协调者」）

1. **本地推理主路径：** 仅有 `local_intent`（分类/路由）；没有通用 `local_model` 适配层，也没有 workflow 状态机模块（如 `src/workflow/`）。
2. **人机三关口一等公民：** G1/G2/G3 目前主要是文档与 prompt/loop 约定；没有可版本化的需求/计划批准账本，也没有独立于 Hub Job 的批准记录存储。
3. **编排身份：** 产品形态仍偏「房间 + 派活给 Copilot」；还不是独立协调者（自行拆解任务、盯多个闭环、仅在关口找用户）。现有 `RUMI_LOOP` 是执行者闭环标记，不是协调者调度器。
4. **跨机编排产品化：** 多设备可进同一房间，但「主机调度另一台机器跑 job」未产品化。首版需求亦明确不包含跨设备执行。
5. **docs/skills 自检：** 文档权威顺序与交叉对照流程尚未技能化/脚本化；仓库里没有自动化 docs 一致性检查。

### 5.3 对解读的约束

- 不要把「已有 job_loop / 进度 / send」读成「本地 workflow 已实现」。
- 不要把补齐本地 workflow 理解成重做 Job 引擎；应在独立本机账本上补推理、关口与执行边界。

## B.6. 对新设计的约束性启示（不是现状事实）


- 新 workflow 可以复用 current/tasks 的页签、提示栏、任务列表/详情、滚动和键盘交互习惯；不能把当前 `/task` 的“提交即运行”语义直接套用到需要 G1/G2 的 workflow。
- 新增的审核状态必须和现有 Job 状态、todo 快照区分显示与持久化；`done` 或全部 todo 完成不能隐式等同 G3 接受。
- workflow 状态必须本机独立存储/不经 Hub；tasks UI 必须明确区分本地 workflow 数据与 Hub Job，且不能沿用会广播的普通发送路径；不意味着需要另建页面。
- 本地模型接入已有 `src/agent/local_intent.rs` 的 loopback HTTP、超时/限额和结构化 JSON 经验；新的通用模型调用应考虑抽取复用，而非再造一套并行 HTTP client。
- 工具已有 `src/agent/tools::Registry` 与 `PermissionPolicy`；本地模型执行可复用注册/描述/权限接口，只补 Copilot CLI 目前替 Rumi 隐藏的本机工具调用循环及必要工具。
- 现有 Hub Job/任务账本只服务旧 `/task` 路径；workflow 的本机账本、状态推进和证据必须独立且不经 Hub，不能把 Hub Job/TODO/留档作为其真相源。workflow 只新增自身所需状态和证据记录，不复制完整 Job 引擎。
- 具体是否将本地 workflow 条目嵌入现有 tasks 列表，仍是 G2 设计选择；若复用，应清楚区分本地 workflow 与 Hub Job，不能假装两者有同一数据源或生命周期。
