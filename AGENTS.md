# Rumi 开发入口

Rust 工作区：`rumi` 是应用，`crates/rumi-core` 只放共享线协议、帧编解码和 TCP 客户端。

| 要改什么 | 从哪里读 |
|---|---|
| 客户端消息与派发路由 | `src/hub/dispatch.rs`；房间／静默 RPC 的工作区操作与本地工具请求看 `src/hub/dispatch/workspace.rs` |
| 队列、执行、回执 | `src/hub/scheduler.rs`（队列与调度）→ `src/hub/jobs.rs`（执行与收口） |
| 执行器身份、职责和配置 | `src/executor.rs`；`src/agent/tools/executor.rs` 只负责工具接口和权限；Hub 决定实际运行位置 |
| 任务账本 | `src/ledger/task/`：`record.rs`（状态）、`lifecycle.rs`（变更）、`store.rs`（读写及排序）、`projection.rs`（读侧视图） |
| 聊天与执行归档 | `src/agent/archive.rs` 管 `log/chat`、`log/jobs` 的读写格式；Hub 负责何时回放和清理 |
| 命令行、TUI、执行端 | `src/cli/`、`src/client/tui/`、`src/client/runner.rs` |
| 回复口径、格式、Markdown 与词条／链接解析 | `src/presentation/`；终端布局、绘制和点击动作留在 `src/client/tui/` |
| 数据目录 | 启动时由 `src/cli/mod.rs` 解析参数与环境；内部需默认目录时复用 `data_dir_or_default()`，必须已有目录时用 `data_dir()` |
| 配置与密钥来源 | `src/config.rs` 定义读取优先级和旧文件映射；`src/cli/config.rs` 做备份和迁移 |
| 客户端 Hub 地址与回落链 | `src/client/device/hub_config.rs` 负责配置校验、连接候选和口令选择 |
| 模型、工具、提示词、外部能力 | `src/agent/`、`src/prompts/`、`src/integrations/` |

**只写一本账。** 任务卡快照是当前状态权威；队列只恢复待派单，`log/jobs` 是执行历史（兼容没有批次 ID 的旧卡）。已落盘的交付可继续验收，不重派；重启时仅有在途记录、没有可恢复队列项的卡暂停等待人工核对。Agent、CLI、TUI 用现有 Hub 操作，不另做一套状态机；`TaskStatus` 区分执行结束与任务结案，失败或未执行的卡仍待处理。Cron 定义留在集成层，到点交由 Hub 调度普通任务。

**话术不是协议。** 不用固定词句、前缀或关键词推断自然语言意图。自由文本走语义路由；执行、权限和状态以显式命令、结构化数据及真实回执为准。

**执行器外部注入。** 内核不固化执行器 ID、业务逻辑或产品路由。外部执行器按 [rumi-executor-python](https://github.com/picoo-studio/rumi-executor-python) 的适配器契约接入。

**验证从小到大。** `cargo test --locked --lib hub::dispatch::` 覆盖派发与工作区回归，测试在 `src/hub/dispatch/relay_record_tests.rs`。其他改动用相应模块过滤；跨模块或改协议时跑 `cargo test --locked --workspace`。CI 跑 `cargo build --locked` 和 `cargo check --locked --all-targets`。

配置与使用见 [快速开始](docs/GETTING-STARTED.md)，持久数据与兼容边界见 [维护手册](docs/MAINTENANCE.md)。验证用临时数据目录，不碰真实 `~/.rumi`。
