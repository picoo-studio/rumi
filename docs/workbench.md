# rumi 工作台并行开发 — 文件所有权

基线分支：`feat/assign-sys-dispatch`（PR #3，silent Assign / `rumi send`）。
目标：rumi 成唯一工作台超级入口。按 P0→P2 拆独立 feat 分支 / PR。

本文件是仓库内的所有权矩阵。各 feat 分支只改自己拥有的路径。

## 总原则

- 每分支只改「自己拥有」的路径；共享文件只加最小挂钩，不重写邻居逻辑。
- `hub.rs` 禁止大改：新能力进新模块，hub 只 `mod` + 一行转发。
- 派发真相源：已有 `ClientMsg::Assign` + `Hub::dispatch` / `note(dispatch_notice)`。HTTP / 其它入口只转成 Assign 语义，不另造聊天进出。
- 中文 UI 文案；`cargo check && cargo test --workspace`（可 skip 既有 flaky `hint_is_dim_and_each_action_has_its_own_line`）。
- 不要把无关 rustfmt 扩到全仓库；不要 force-push main。

## 脚手架 PR（先合）`feat/workbench-scaffold`

**拥有：**

- `docs/workbench.md`（本表落地）
- `src/http.rs` — stub：`pub async fn serve(addr, token, dispatch_tx) -> io::Result<()>`，port 未开则立即 Ok。不绑定、不实现路由；真实路由在 `feat/http-ingress`。
- `src/perm.rs` — stub：`PermissionPolicy` trait / 默认 `AllowAll`
- `src/jobs.rs` — stub：Job 查询 API 占位（读 hist / 未来索引）。不加 CLI 子命令。
- `src/lib.rs` / `cli.rs` / `hub.rs` — **仅** `mod` 声明 + `--http-port` 默认关（0）+ hub 启动时若 port>0 则 spawn http stub
- `Cargo.toml` — 为 http 预留可选依赖注释。脚手架不加重依赖；`axum` / `tokio` 已有则只用已有，http stub 用标准库 + 现有 tokio 占位

**禁止：** 实现真实 HTTP 路由、改 `send.rs`、改 Assign 语义。

## P0-1 `feat/http-ingress` — 自动化 HTTP/Webhook

**拥有：** `src/http.rs`（整文件实现）、测试 `src/http*.rs` / `tests/http_*.rs`

**可碰：** `cli.rs`（补全 flag 文案）、`README.md`（HTTP 用法一小节）、`Cargo.toml`（axum/tower/hyper 等）

**禁止：** `send.rs`、`tui/**`、`copilot.rs`、`prompt.rs`、改 protocol Assign 字段含义

**行为：** `POST /assign` JSON `{text, from?, runner?, to?, wait?}`；校验 token（header 或 query）；内部走与 silent Assign 相同效果；可选 `POST /webhook` 薄封装。默认只绑 127.0.0.1。

## P0-2 `feat/multi-device` — 多端

**拥有：** 新 `src/device.rs` 或 protocol 上 `device`/`client_kind` 字段；`tui/` 里 presence 展示相关段落；README 多端说明

**可碰：** `crates/rumi-core/src/protocol.rs`（加可默认字段）、`client.rs` Join 携带、`hub.rs` presence 列表过滤/标注（小改）

**禁止：** `http.rs`、`send.rs`、`perm.rs`、权限逻辑

**行为：** 同一用户多设备可同时在线可辨认；断线重连不丢派发入口体验；手机/桌面标签清晰。

实现在 `src/device.rs` 和 Join 的可选 `device` / `client_kind`（旧客户端省略则是未知）。桌面把标签记在数据目录的 `device` 文件里。同名同标签重连会换掉旧插座，不另写一条「进入」，派发仍打到这个名字。不同标签是第二台（例如 MacBook 与 Pixel）。空标签对不上，第二个同名连接仍是「名字已被占用」。标签只是显示，不是登录。静默派发忽略这两个字段，不进 presence。

## P0-3 `feat/job-archive` — 留档

**拥有：** `src/archive.rs`、`src/ledger.rs`、`src/jobs.rs`、新 CLI 子命令（如 `rumi jobs` / `rumi log`）在 **独立** `src/jobs_cli.rs` 或 `cli.rs` 里只加分支臂

**可碰：** `hub.rs` 写入 job 元数据的最小钩子；`README.md`

**禁止：** `http.rs`、`copilot.rs` 大改、TUI 大改（除非只读展示 job id）

**行为：** 派发/Job/结果可查可回溯；索引清晰；不删现有 chat log。

## P1-1 `feat/multi-backend` — 多后端

**拥有：** agent 挂载/生命周期相关（hub mount、agents.json 读写若已有则增强）、`copilot.rs` 多 agent 进程部分

**禁止：** http、perm 全盘重写

## P1-2 `feat/context` — 上下文

**拥有：** `src/prompt.rs`、archive 注入 prompt 的路径

**禁止：** hub 派发、http

## P2-1 `feat/permissions` — 权限

**拥有：** `src/perm.rs`、`copilot.rs` 里 `permission_result` / 工具批准路径

**禁止：** http、send、tui 大改

## P2-2 `feat/custom-tools` — 自定义工具

**拥有：** 新 `src/tools/`（或 `src/bridge/`）

**依赖：** 最好在 permissions 之后或并行但只接 perm stub

## P3 `feat/multiplayer` — 多人（后置）

暂不动。

## 合并顺序建议

1. assign-sys-dispatch
2. workbench-scaffold
3. P0 三分支可并行审，合入顺序：http-ingress → job-archive → multi-device（或任意，冲突则 rebase scaffold）
4. P1 → P2（multi-backend、context，然后 permissions、custom-tools）
