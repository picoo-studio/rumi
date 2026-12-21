# Rumi

**单人编排工作台（rumi）**：Hub 维护权威任务账本，负责派单、记账、收尾与判停；实际工作由可插拔执行器完成。Rust 编写，单二进制 + 一个核心库 `rumi-core`。

## 为什么叫 Rumi

Rumi 看重的不是「生成一次」，而是回看同一件事、按真实回执核对进展，再决定下一步。

落到 rumi 上是三处：

- **结果可核**：执行器交付的回执落到卡上（TODO 写回、提交、自验基线）；「执行结束 ≠ 结案」，TODO 全了结或回执结构化声明无事可做，Hub 才把卡结案，不留「差不多就行」。
- **结果回灌成一行**：任务结果在聊天线里只留一行摘要，全文留在任务里被反复回看，不灌进聊天上下文。
- **定时任务也走同一本账**：到点建一张 `source=cron` 的普通卡，走同一套派单、回执、收尾与清理。

## 它能给你什么

Rumi 有六种产品原语：

- **对话**：房间／私信里的聊天与编排；会话负责沟通和建卡，执行交给任务卡。
- **任务卡**：一切活的单位：目标 + TODO，三态 `todo` / `doing` / `done`。执行结束只代表这一轮跑完，卡停在 `doing` 等收尾条件（TODO 全了结，或回执结构化声明无事可做）；满足后 Hub 直接结案。执行端失联且自动重试未恢复时卡落待提出人拍板：`stop` 结案，`start`／`resume`／改派／追加要求继续。
- **笔记**：`~/.rumi/notes/` 的 Markdown，五前缀——`Rule-` 硬规矩（全文注入）、`R-` 参考资料（注入摘要作索引）、`P-` 项目、`A-` 长期口径（注入摘要作索引）、`Archive-` 归档（不注入）。
- **定时任务**：`rumi_cron` 或 `rumi channel cron` 管理，Hub 到点调度；先过观察门槛，再派执行。
- **执行器**：本机执行器（`rumi` / `rumi --edit`）、runner（`rumi runner`）与外部执行器（按适配器契约接入）；执行器由设备持有并上报，Hub 只保留在线投影与路由。
- **通知**：任务状态事件走 `notify` 配置的 webhook；`rumi notify test`／`status` 可测可查。

## 一张图

```
[外部调用方] ──CLI／send／HTTP──> [Hub (rumi serve)：任务账本、派单、收尾、记账、判停]
                                      ↕ 统一任务握手
                             [可插拔执行器]
                              ├── Rumi TUI / Rumi runner
                              └── 外部执行器（适配器契约）
```

## 5 分钟跑起来

先检查[环境依赖](docs/GETTING-STARTED.md#11-依赖)，再按[快速开始](docs/GETTING-STARTED.md#二快速开始)配置并启动 Hub 和桌面端。需要接模型时，见 [LLM 配置](docs/GETTING-STARTED.md#34-rumi-agent-回合后端)。

## 部件与概念速查

| 部件／概念 | 一句话 |
|---|---|
| Hub（`rumi serve`） | 单点权威：路由、任务账本、队列调度、cron、权限门控 |
| 桌面端（`rumi --edit`） | 可编辑的 Rumi TUI，同时可作为执行器接单 |
| Runner（`rumi runner`） | 无界面执行端，同机多端只一个持有执行权 |
| 可插拔执行器 | 本机／runner／外部执行器共用同一套任务握手 |
| 任务卡 Task | 目标 + TODO；三态 `todo` / `doing` / `done`，执行结束 ≠ 结案 |
| 两条 lane | 会话 lane（chat／foreground）负责沟通和编排，不下发 `read`／`search`／`shell`／MCP；执行要建卡派给任务 lane。默认会话名单只开放 `rumi_task`／`rumi_executor`／`rumi_cron`／`rumi_skill`／`rumi_reach`，要会话自己翻源码就把工具写进 `permissions.session.allow` |
| 笔记五前缀 | `Rule-`／`R-`／`P-`／`A-`／`Archive-` |
| 工作台工具 | `rumi_task` 查改任务账本、`rumi_note` 读写笔记、`rumi_skill` 读技能手册、`rumi_cron` 管定时任务、`rumi_reach` 派远程命令、`rumi_executor` 查执行器身份 |
| `rumi-core` | 线协议 + TCP 客户端，被 `rumi` 二进制复用 |

## 接下来读哪里

| 你想做什么 | 去哪 |
|---|---|
| 把配置配对（`permissions`／`rumi.key`／LLM／`prefer_hub`／`notify`／`runtime`） | `docs/GETTING-STARTED.md` §三、配置示例 |
| 跑不起来、报错对不上 | `docs/GETTING-STARTED.md` §二、§五 FAQ |
| 弄清 `~/.rumi` 里都是什么、哪个能删、占了多大 | `docs/MAINTENANCE.md` |
| 看整体架构与逐文件分册 | `docs/ARCHITECTURE.md` |
| 改代码 | [开发入口](AGENTS.md) |

## 主要 CLI 子命令

见[命令速查](docs/GETTING-STARTED.md#410-cli-子命令)。

## 权限模型

工具白名单由 `rumi.config.json` 的 `permissions` 节控制：`session.allow` 与 `task.allow` 各管一条 lane，未写时沿用共享 `allow`；`session.shell`／`task.shell` 单独管命令，任务动作能力面复用 `task.allow`。不配时任务 lane 放行、会话 lane 用安全默认名单（`rumi_task`／`rumi_executor`／`rumi_cron`／`rumi_skill`／`rumi_reach`，不含 `read`／`search`／`shell`／MCP）；配置写错则该 lane 全拒。工具名 `rumi_*` 前缀避免与 rig 内置工具冲突。

## 数据目录

默认 `~/.rumi/`：合并配置 `rumi.config.json` 装 `permissions`／`prefer_hub`／`notify`／`runtime` 四节（`src/config.rs:31-38`），口令与密钥在 `rumi.key`，另有 `mcp.json`（**刻意不并**，整份当字符串转发给 hub 与 llm 二进制，`src/config.rs:6`）、`hub.token`、`notes/`（笔记与长期规则）、`skills/`（本机自有技能，`~/.agents/skills` 为跨 agent 共享）、`log/`（任务、聊天、轮次日志）。

早期的 `prefer-hub.json`／`notify.json` 已并入 `rumi.config.json`，旧文件只在缺对应节时兜底；`rumi config migrate` 一次性搬迁，原文件备份后移除。`permissions.json` 概念已移除，权限只认 `rumi.config.json` 的 `permissions` 节。每个目录能不能删、本机实测占多少，见 `docs/MAINTENANCE.md`。

## 开发

模块归属、状态权威、验证命令与 docs 准入规则统一维护在 [AGENTS.md](AGENTS.md)。

## 版本

桌面顶部显示 `Rumi v<包版本>.<7位提交ID>`，构建时从 Git HEAD 写入。`rumi --version` 输出包版本。
<!-- executor-selftest -->
