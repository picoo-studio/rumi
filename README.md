# Rumi

**单人编排工作台（rumi）**：Hub 维护权威任务账本，负责派单、记账、收尾与判停；实际工作由执行器完成。Rust 工作区三个 crate：`rumi` 应用、`rumi-core` 共享线协议与客户端、`rumi-runtime` 模型执行层。

## 为什么叫 Rumi

Rumi 看重的不是「生成一次」，而是回看同一件事、按真实回执核对进展，再决定下一步。

落到 rumi 上是三处：

- **结果可核**：执行器交付的回执落到卡上（TODO 写回、提交、自验基线）；「执行结束 ≠ 结案」，TODO 全了结或回执结构化声明无事可做，无跳过/失败步骤、无阻塞声明、`deferred` 为空，且交付结果判定有结构化证据（提交、交付物/写文件事件或自验证据）判成办成/确认无需改动，Hub 才把卡结案；缺证据交回提出人，不按办成结案，不留「差不多就行」。
- **结果回灌成一行**：任务结果在聊天线里只留一行摘要，全文留在任务里被反复回看，不灌进聊天上下文。
- **定时任务走同一套队列**：到点由 Hub 调度，占独立的 cron 执行槽；运行与结论记在 Cron，不建任务卡，业务上真要跟进的后续才另建卡。

## 它能给你什么

Rumi 有六种产品原语：

- **对话**：房间里的聊天与编排；会话负责沟通和建卡，执行交给任务卡。
- **任务卡**：一切活的单位：目标 + TODO，三态 `todo` / `doing` / `done`。执行结束只代表这一轮跑完，卡停在 `doing` 等收尾条件（无跳过/失败步骤、无阻塞声明、`deferred` 为空，TODO 全了结或回执结构化声明无事可做，且交付结果有结构化证据；满足后 Hub 直接结案，结构可收尾但缺证据或无结论交回提出人，受阻或步骤失败/跳过不自动结案）。等待外部结果时可登记 `deferred` 通用异步复查，到点由调度续跑同一张卡，无变化不刷对话。执行端失联且自动重试未恢复时卡落待提出人拍板：`stop` 结案，`start`／`resume`／改派／追加要求继续。
- **笔记**：`~/.rumi/notes/` 的 Markdown，五前缀——`Rule-` 硬规矩（全文注入）、`A-` 长期口径（注入摘要作索引）、`R-` 参考资料、`P-` 项目、`Archive-` 归档（后三类不进开场注入）。
- **定时任务**：`rumi_cron` 管理，Hub 到点调度；先过观察门槛，再派执行。
- **执行器**：按设备登记的具名执行器；`local: true` 的清单由 Hub 在本机运行 Rig 回合，其余由同设备 runner（`rumi runner`）或 TUI 承接。任务卡还可带内部执行方式 `agent_driver`（`dsh`／`copilot`），由执行端启动对应外部编码 Agent 的 headless CLI，不另立执行器对象；编码任务首轮默认交给 `dsh`。跨机命令走 `shell ssh`；执行器身份与职责存放在 `~/.rumi/executors/<id>/`。
- **工作台工具**：内置只有 `rumi_task`（查改任务账本）、`rumi_note`（读写笔记）、`rumi_cron`（管定时任务）；读文件、改文件、跑命令分别靠 Rig 的 `read`／`write`／`edit`／`shell` 工具，MCP 走 `~/.rumi/mcp.json`。

## 一张图

```
[CLI／send／TUI] ──TCP──> [Hub (rumi serve)：任务账本、派单、收尾、记账、判停]
                              ↕ 统一任务握手
                     [执行器：Hub 本机 local／runner／TUI]
```

## 5 分钟跑起来

先检查[环境依赖](docs/GETTING-STARTED.md#11-依赖)，再按[快速开始](docs/GETTING-STARTED.md#二快速开始)配置并启动 Hub 和桌面端。需要接模型时，见 [LLM 配置](docs/GETTING-STARTED.md#34-rumi-agent-回合后端)。

## 部件与概念速查

| 部件／概念 | 一句话 |
|---|---|
| Hub（`rumi serve`） | 单点权威：路由、任务账本、队列调度、cron、权限门控 |
| 桌面端（`rumi --edit`） | 可编辑的 Rumi TUI，同时可作为执行端接单 |
| Runner（`rumi runner`） | 无界面执行端，同机多端只一个持有执行权 |
| 执行器 | 设备登记的执行身份（`executors/<id>/executor.json` + 职责正文），Hub 只保留在线投影与路由；任务内的 `agent_driver`（dsh/copilot）是内部执行方式，不是执行器 |
| 任务卡 Task | 目标 + TODO；三态 `todo` / `doing` / `done`，执行结束 ≠ 结案 |
| 两条 lane | 会话 lane（chat／foreground）负责沟通和编排，缺省只放行 `rumi_task`／`rumi_cron`（未配 `permissions` 时的安全默认）；要读文件、跑命令、写笔记需显式授权 `read`／`write`／`edit`／`shell`／`rumi_note` 或 MCP，执行要建卡派给任务 lane。默认名单与授权写法见[配置与权限](docs/GETTING-STARTED.md) |
| 笔记五前缀 | `Rule-`／`A-`／`R-`／`P-`／`Archive-` |
| 工作台工具 | `rumi_task` 查改任务账本、`rumi_note` 读写笔记、`rumi_cron` 管定时任务 |
| `rumi-core` | 线协议 + TCP 客户端，被 `rumi` 二进制复用 |

## 接下来读哪里

| 你想做什么 | 去哪 |
|---|---|
| 把配置配对（`permissions`／`rumi.key`／LLM／`prefer_hub`／`runtime`） | [快速开始](docs/GETTING-STARTED.md) |
| 跑不起来、报错对不上 | [快速开始与 FAQ](docs/GETTING-STARTED.md) |
| 弄清 `~/.rumi` 里都是什么、哪个能删、怎么查当前占用 | [维护手册](docs/MAINTENANCE.md) |
| 看整体架构、模块边界与不变量 | [架构文档](docs/ARCHITECTURE.md) |
| 改代码 | [开发入口](AGENTS.md) |

## 主要 CLI 子命令

见[命令速查](docs/GETTING-STARTED.md#410-cli-子命令)。

## 权限、配置与数据目录

配置配对、lane 默认名单、权限写法归[快速开始](docs/GETTING-STARTED.md)；数据目录各路径的维护归属与清理安全性归[维护手册](docs/MAINTENANCE.md)。README 只保留概念导航，不复述这两处的细节。

## 开发

模块归属、状态权威、文档约定与验证命令统一维护在 [AGENTS.md](AGENTS.md)。

## 版本

桌面顶部显示 `Rumi v<包版本>.<7位提交ID>`，构建时从 Git HEAD 写入。`rumi --version` 输出包版本。

<!-- executor-selftest -->
