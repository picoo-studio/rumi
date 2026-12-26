# Rumi 开发入口

Rust 工作区：`rumi` 是应用，`crates/rumi-core` 放共享线协议、帧编解码和 TCP 客户端，`crates/rumi-runtime` 放 Rig-native 模型执行层（唯一直接对接 Rig 的一层）。

## 架构索引

架构事实的权威是 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)：整体形状、依赖方向、落盘布局、主链路与横切约束。逐模块职责、关键类型/函数与不变量见十个分册；分册不记录行号、文件行数或读取进度：

| 分册 | 覆盖范围 |
|---|---|
| [01-core-and-foundation](docs/architecture/01-core-and-foundation.md) | rumi-core、rumi-runtime 两个子 crate + src 顶层基础设施与执行器登记 |
| [02-agent-runtime](docs/architecture/02-agent-runtime.md) | agent 运行时：llm、model_gateway、rig_loop、archive、记忆/追问/MCP 等 |
| [03-agent-tools-and-prompts](docs/architecture/03-agent-tools-and-prompts.md) | agent/tools 全部 + prompts 全部 |
| [04-hub-dispatch](docs/architecture/04-hub-dispatch.md) | hub 派发与调度：dispatch*、scheduler、队列/执行位/让位 |
| [05-hub-jobs-and-services](docs/architecture/05-hub-jobs-and-services.md) | hub/jobs.rs 执行收口 + 服务面（入会/在场/历史/cron/清理/设备） |
| [06-ledger](docs/architecture/06-ledger.md) | ledger 基础设施 + ledger/task 任务卡账本 |
| [07-cli-presentation-security](docs/architecture/07-cli-presentation-security.md) | cli + presentation + security |
| [08-client-transport](docs/architecture/08-client-transport.md) | client 非 TUI（runner/execution/设备/send 等） |
| [09-tui](docs/architecture/09-tui.md) | client/tui 各模块 |
| [10-integrations](docs/architecture/10-integrations.md) | integrations（cron 定义） |

要改什么 → 从哪里读：

| 要改什么 | 从哪里读 |
|---|---|
| 客户端消息与派发路由 | `src/hub/dispatch.rs`；房间／静默 RPC 的工作区操作与本地工具请求看 `src/hub/dispatch/workspace.rs` |
| 队列、执行、回执 | `src/hub/scheduler.rs`（队列与调度）→ `src/hub/jobs.rs`（执行与收口） |
| 执行器身份、职责和配置 | `src/executor.rs`；Hub 决定实际运行位置 |
| 任务账本 | `src/ledger/task/`：`record.rs`（状态）、`lifecycle.rs`（变更）、`store.rs`（读写及排序）、`projection.rs`（读侧视图） |
| 模型调用与 Rig 传输 | `crates/rumi-runtime/`；配置形状与网关提示看 `src/agent/model_gateway.rs` |
| 聊天与执行归档 | `src/agent/archive.rs` 管 `log/chat`、`log/jobs` 的读写格式；日志回收靠 `scripts/log-retention.sh` |
| 命令行、TUI、执行端 | `src/cli/`、`src/client/tui/`、`src/client/runner.rs` |
| 回复口径、格式、Markdown 与词条／链接解析 | `src/presentation/`；终端布局、绘制和点击动作留在 `src/client/tui/` |
| 数据目录 | 启动时由 `src/cli/mod.rs` 解析参数与环境；内部需默认目录时复用 `data_dir_or_default()`，必须已有目录时用 `data_dir()` |
| 配置与密钥来源 | `src/config.rs` 定义读取优先级和旧文件映射；`src/cli/config.rs` 做落点查询、初始化与显式网关配置 |
| 客户端 Hub 地址与回落链 | `src/client/device/hub_config.rs` 负责配置校验、连接候选和口令选择 |
| 模型、工具、提示词、外部能力 | `src/agent/`、`src/prompts/`、`src/integrations/` |

**只写一本账。** 任务卡快照是当前状态权威；队列只恢复待派单，`log/jobs` 是执行历史（兼容没有批次 ID 的旧卡）。已落盘的交付可继续收尾，不重派；重启时仅有在途记录、没有可恢复队列项的卡暂停等待人工核对。Agent、CLI、TUI 用现有 Hub 操作，不另做一套状态机；`TaskStatus` 区分执行结束与任务结案，失败或未执行的卡仍待处理；`delivery_verdict` 独立于三态，判办成要有结构化证据，缺证据的交付不自动结案。Cron 定义留在集成层，到点交由 Hub 调度普通任务。

**话术不是协议。** 不用固定词句、前缀或关键词推断自然语言意图。自由文本走语义路由；执行、权限和状态以显式命令、结构化数据及真实回执为准。

**执行器外部注入。** 内核不固化执行器 ID、业务逻辑或产品路由。执行器的身份、适用范围与职责由 `~/.rumi/executors/<id>/executor.json` 与 `duty.md` 声明；`local: true` 的清单由 Hub 在本机运行 Rig 回合，其余由在线设备上的 runner／TUI 承接。跨机命令用 `shell ssh`。任务卡可带的 `agent_driver`（`dsh`/`copilot`）只是执行端内部执行方式，不是用户管理的执行器。

## rumi 用法

配置与启动见 [快速开始](docs/GETTING-STARTED.md)：环境依赖与编译（§一）、起 Hub／桌面端／runner（§二）、`permissions`／`rumi.key`／LLM／`prefer_hub`／`runtime` 配置（§三）。CLI 子命令速查见 §4.10；任务卡的建卡、派单、收尾与结案见 §4.3；定时任务（`rumi_cron` 对话入口）见 §4.6。持久数据、清理安全性与兼容边界见 [维护手册](docs/MAINTENANCE.md)。验证用临时数据目录，不碰真实 `~/.rumi`。

## 贡献指引

**验证从小到大。** `cargo test --locked --lib hub::dispatch::` 覆盖派发与工作区回归，测试在 `src/hub/dispatch/relay_record_tests.rs`。其他改动用相应模块过滤；跨模块或改协议时跑 `cargo test --locked --workspace`。CI 跑 `cargo build --locked` 和 `cargo check --locked --all-targets`。

**在任务 worktree 内合入。** 代码任务一任务一 worktree，改动只落在 worktree 内；worktree 由 shell 自行创建（Hub 不做创建、登记或回收）。提交后在任务 worktree 内 rebase 到 origin/main 并推送主线，如 `git fetch origin && git rebase origin/main && git push origin HEAD:main`；落地前用 `scripts/land-check.py` 自检。不在主 checkout 做 merge／rebase／cherry-pick，不裸跑 rumi 交互界面。

**docs/ 准入规则。** `docs/` 只放三类文档：事实（`ARCHITECTURE.md` + `architecture/01..10`、`MAINTENANCE.md`）、引导（`GETTING-STARTED.md`）、贡献（本节）。文档只写稳定事实：不记行号、文件行数、测试数量、读取深度或本机盘点体积；找位置用符号名，当前数量用命令现算。提交前运行 `python3 scripts/docs-check.py`（CI 同样执行）：检查本地链接、源码路径、关键符号与已下线口径。过程文档（改进计划、裁定记录、身份语义定案、存档对照、复盘、迁移记录）一律用 rumi_note 写成 `~/.rumi/notes/` 下的 P- 笔记（`P-Rumi-` 前缀，正文三行头：管什么／现在到哪／下一步，保留原文主体），不进仓库，也不在仓库内留 `archive/docs-process/` 之类的副本。其他文档复述架构分层、模块职责、依赖方向时，改成指向 `ARCHITECTURE.md` 对应分册的相对链接；需要指过程文档的地方改指对应 P- 笔记名；配置项、路径、命令、兼容边界等事实内容保留。
