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

## 已决事项（正文约束）

1. **UI：** 采用方案 **B**——在现有 tasks 页增加「Hub Jobs / Local workflows」子视图切换；列表与详情复用当前布局，数据源与生命周期分离。不采用 A（混合列表）或 C（新主页签）。
2. **隔离降级：** macOS 无法证明公网阻断时，T1 以「可证项通过 + 不可证项记 blocked/降级」收口；T7 / 真隔离副作用执行保持 **blocked**，不得伪造成功。账本、UI、mock、模型适配路径可继续推进。
3. **权限边界（本批准）：** 仓库内改动与离线 `cargo fmt/check/test` 可做；**不**授权安装/下载运行时或模型、公网调用、改全局网络、仓库外写入、提交/推送。`RUMI_DATA/workflows/` 属产品运行时另批。`prepare-local-model.sh` 未授权。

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

### T2 — 共享骨架、接口与文件所有权

- **范围：** 建立可编译的最小 workflow 模块骨架、必要数据/API 契约和 mock harness；记录既有代码复用边界及 T3–T7 文件所有权。只为真正缺失的功能预留入口，不先造平行模型 client、Job 引擎、TUI 或工具系统。
- **所有权：** 共享类型和入口声明，包括 `src/lib.rs`、`src/workflow/mod.rs`、`src/tui/mod.rs`。在 `src/tui/mod.rs` 留下空的 `/workflow` 路由钩子，并建立可编译的 `src/tui/workflow_ui.rs` 占位；只负责路由/接口，不实现界面。T5 后续只实现 UI 文件，不改 `src/tui/mod.rs`。并行模块不改共享入口，也不新增 Cargo 依赖。
- **完成：** 空实现可编译；各并行模块能只依赖契约独立实现和测试；集成入口无须多个并行任务同时修改。
- **依赖：** T0 基线已记录、T1 通过。

### T3 — 本地模型适配

- **所有权：** 本地推理适配及 `src/local_intent.rs` 的最小接线；不改 TUI/任务入口。
- **内容：** 从现有 local-intent loopback HTTP 能力抽出通用调用层，供意图分类和 workflow 共用；增加 workflow 所需结构化响应和 tool-call 格式；明确失败、不回退。
- **完成：** 复用现有超时、限额、禁代理/重定向模式；mock 覆盖成功、错误 schema、超时、超限响应、HTTP 错误和服务不可用；现有意图分类/路由测试保持通过。
- **依赖：** T2 契约。

### T4 — Workflow 状态与本机账本

- **所有权：** `src/workflow/model.rs`、`src/workflow/store.rs`。
- **内容：** 在 `RUMI_DATA/workflows/`（默认 `~/.rumi/workflows/`）保存 workflow 专属的需求/计划版本、G1/G2/G3 批准、阶段状态和执行证据；不读取/写入 Hub Job/TODO/留档作为 workflow 状态源。
- **完成：** 非法状态/过期批准被拒；修改使相应批准失效；损坏显式报告；从本机 workflow 记录恢复，不重放未知副作用。运行时数据路径须列入 G2 权限确认。
- **依赖：** T2 契约。

### T5 — 三关 TUI 审核

- **所有权：** `src/tui/tasks.rs`、`src/tui/workflow_ui.rs` 及相应测试；不改 `src/tui/mod.rs`（`/workflow` 空路由由 T2 所有并已预留）。
- **内容：** 复用现有 TUI 布局和交互，呈现 workflow 阶段/审核产物；workflow 操作由 T2 路由钩子接到本地 API，不发 Hub 消息。
- **完成：** current 草稿、Tab 导航、旧 tasks 布局与 `/task` 行为不回归；workflow 内容不走 Hub/房间发送路径；只保留 G1/G2/G3 三个审核点，G2 计划与权限同一时机分别决定。
- **依赖：** T2 契约；以 fake workflow API 独立测试。

**UI 约束（已决 B）：** tasks 页「Hub Jobs / Local workflows」子视图；列表/详情复用现布局，数据源与生命周期分离。弃用混合列表（原 A）与新主页签（原 C）。

### T6 — 受限本地工具执行

- **所有权：** 本地模型 tool-call loop 与 `src/tools/` 注册接线；不重做已有工具注册表。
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

**主要依据：** `src/tui/frame.rs::draw/footer`、`src/tui/tasks.rs::layout/draw_tasks`、`src/tui/transcript.rs::lines`、`README.md`“任务报告”。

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

**主要依据：** `src/tui/mod.rs::room_key/handle_cmd`、`src/tui/tasks.rs::send/click/draw_tasks`、`crates/rumi-core/src/protocol.rs::TaskAction`、`README.md`“任务报告”。

## B.3. 当前执行与数据流

- TUI 连接 Hub；房间/私信输入、`/task`、`/chat` 经现有协议交给 Hub 路由。
- 执行由桌面端 `drive` 调用 `copilot::run`、`run_side` 或 `run_voice`；Copilot CLI 是现有主要任务执行路径。
- Hub 记录 `log/jobs` 等 Job 信息；todo 快照另存。进度与最终答复沿现有协议回到房间/任务面板。
- `local_intent.rs` 可选调用 loopback Ollama 服务做分类/路由，但它并不替代 Copilot 执行模型。
- 该分类/路由路径的异常回退只影响分类与路由；不能据此为本地 workflow 的推理或执行引入回退。

**主要依据：** `src/tui/mod.rs::drive`、`src/copilot.rs::run/run_side/run_voice`、`src/local_intent.rs`、`src/jobs.rs`、`README.md`。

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

本节只记录仓库现状，不批准新范围。对照结论：编排骨架大体已有；本地优先工作流缺的是另一类能力，不是再发明一套 jobs。

### 5.1 已有（接近「房间 + 闭环派活」编排）

- `src/job_loop.rs` + `RUMI_LOOP`：`continue` / `handoff` / `done` / `blocked`，含迭代上限。
- `src/jobs.rs` / ledger、`rumi send`、HTTP assign：派发、留档与等待完成。
- 进度汇报：`src/tui` 的进度/Note 通道与 `reporting_tests`；里程碑相关逻辑在 Copilot 执行路径上。
- agents 职责文件（`~/.rumi/agents` / 仓库 `agents/`）、`permissions.json`、多后端与多设备进房入口。
- 执行内核仍是本机 Copilot 子进程（`src/copilot.rs`），不是本机通用模型执行器。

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
- 本地模型接入已有 `src/local_intent.rs` 的 loopback HTTP、超时/限额和结构化 JSON 经验；新的通用模型调用应考虑抽取复用，而非再造一套并行 HTTP client。
- 工具已有 `src/tools::Registry` 与 `PermissionPolicy`；本地模型执行可复用注册/描述/权限接口，只补 Copilot CLI 目前替 Rumi 隐藏的本机工具调用循环及必要工具。
- 现有 Hub Job/任务账本只服务旧 `/task` 路径；workflow 的本机账本、状态推进和证据必须独立且不经 Hub，不能把 Hub Job/TODO/留档作为其真相源。workflow 只新增自身所需状态和证据记录，不复制完整 Job 引擎。
- 具体是否将本地 workflow 条目嵌入现有 tasks 列表，仍是 G2 设计选择；若复用，应清楚区分本地 workflow 与 Hub Job，不能假装两者有同一数据源或生命周期。
