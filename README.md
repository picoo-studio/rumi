# rumi

**多客户端协作聊天室**：一台机器跑 Hub，桌面端挂载本地 agent（LLM + rig + 内置工具构成的执行体）负责执行与编辑，其他客户端只聊天。Rust 编写，单二进制 + 一个核心库 `rumi-core`。

## 一句话架构

```
[桌面 TUI/runner] ──TCP──> [Hub (rumi serve)] <──HTTP── [外部调用方]
        │                         │
        └── 本地 agent 进程 ──>  [挂载的 agent 们]
```

- **Hub**：权威中心，管路由、任务队列、设备注册、AIDE 会话桥。
- **桌面端**：可挂载 agent（执行者），可挂多个 named agent。
- **Runner**：无界面执行端，同机多端只一个持执行权。
- **rumi-core crate**：线协议 + TCP 客户端，被 `rumi` 二进制复用。

## 快速开始

```sh
# 构建
cargo build --release

# 启动 Hub
./target/release/rumi serve --host 0.0.0.0 --port 8787 --token secret

# 连接桌面端（可编辑）
rumi --host 127.0.0.1 --port 8787 --token secret --edit

# 无界面 runner（后台执行）
rumi runner
```

## 核心概念

| 概念 | 说明 |
|---|---|
| **Hub** | 单点权威，管任务调度、设备、agent 路由 |
| **Agent** | 挂载在桌面/runner 上的本地执行体（LLM + rig + 内置工具），按名字路由任务 |
| **Task** | `/task` 或 `rumi send` 创建，持久化到 `log/queue.json`，支持优先级与资源锁 |
| **rumi-bot** | 内置统一 agent，自动挂在编辑工作区，别名 `@rumi` |
| **AIDE** | 原生 HTTP/WS 桥接 MaxIOT AIDE 会话，`rumi aide` 子命令 |
| **rumi_plan** | 结构化 todo 上报工具，桌面显示步骤与完成比例 |
| **Custom tools** | `src/agent/tools/` 注册的本地工具，模型可调用 |

## 目录结构

```
src/
├── main.rs / lib.rs     # 入口
├── cli.rs               # 主 CLI 分发
├── protocol.rs / wire.rs # 线协议
├── hub/                 # Hub 实现
├── client/              # 桌面 TUI + runner
├── agent/               # agent 管理、工具注册、权限
│   └── tools/           # 自定义工具 (rumi_devices, rumi_tailscale, ...)
├── aide/                # AIDE 会话客户端
├── jobs/                # 任务队列与调度
├── notify.rs            # 待确认 webhook 通知
└── ...
crates/rumi-core/        # 线协议 + TCP 客户端库
agents/rumi.md           # agent 角色描述模板
docs/                    # 计划与审计文档
```

## 主要 CLI 子命令

```sh
rumi serve              # 启动 Hub
rumi --edit             # 连接桌面端（可编辑）
rumi runner             # 无界面执行端
rumi send               # 向 agent 派发任务
rumi task list/show     # 任务管理
rumi jobs               # 任务历史
rumi aide sessions      # AIDE 会话列表
rumi aide show ID       # AIDE 会话详情
rumi notify test        # 测试 webhook
rumi devices list       # 设备列表（via rumi_devices 工具）
```

## 开发

```sh
cargo build             # 构建
cargo test --workspace  # 全量测试
cargo test --lib agent  # agent 模块测试
```

## 权限模型

所有自定义工具经 `permissions.json`（数据目录）白名单控制。未配置 = 全允许。工具名 `rumi_*` 前缀避免与 rig 内置工具冲突。

## 数据目录

默认 `~/.rumi/`，含：`agents.json`、`mcp.json`、`aide.json`、`notify.json`、`permissions.json`、`log/`（任务、聊天、轮次日志）。

## 版本

桌面顶部显示 `Rumi v<包版本>.<7位提交ID>`，构建时从 Git HEAD 写入。`rumi --version` 输出包版本。
