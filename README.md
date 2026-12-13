# Rumi

**编排工作台（rumi）**：Hub 维护权威任务账本，负责派单、验收、记账和判停；实际工作由可插拔执行器完成。Rust 编写，单二进制 + 一个核心库 `rumi-core`。

## 为什么叫 Rumi

`rumination` 本义是「反刍」：牛把咽下的草返回嘴里再嚼一遍。这是动物学里的中性词。引申开来，它指反复琢磨同一件事；心理学里多用来形容「反复咀嚼负面念头」，于是带上一点「想太多、绕不出来」的负面味道。

这里则是**贬词褒用**。AI 时代稀缺的不是「生成一次」，而是把同一件事反复回看、逐条对证据。

落到 rumi 上是三处：

- **任务卡带验收**：建卡必须写 `acceptance`，`verify` 逐条比对原文，全 pass 才算结案，不留「差不多就行」。
- **结果回灌成一行**：任务结果在聊天线里只留一行摘要，全文留在任务里被反复回看，不灌进聊天上下文。
- **定时任务自己再核一遍**：到点自己建一张 `source=cron` 的普通卡，走同一套记录、验收与清理。

反刍本身不是优点，**关键在引导**：有验收、有证据、有下一步，反复回头看才是正向复利；缺了这些，同一个循环只是空转。

## 它能给你什么

- **派单、验收、记账**：rumi 把任务派给能做的执行器，按验收项核对回执并记账；读仓库、改代码、跑检查是执行器的活。
- **任务卡带验收能结案**：建卡必须写 `acceptance`，步骤由 `rumi_plan` 产生，`verify` 逐条比对原文，全 pass 才算完结。
- **cron 定时自己跑**：到点只建一张 `source=cron` 的普通卡，走同一套记录、验收与清理。
- **跨设备派单**：本机和跨机执行器共用同一套握手：认领→执行→回执→验收→记分。

## 一张图

```
[外部调用方] ──HTTP 提交──> [Hub (rumi serve)：任务账本、派单、验收、记账、判停]
                                      ↕ 统一任务握手
                             [可插拔执行器]
                              ├── 用户 / Rumi TUI / Rumi runner
                              ├── Copilot CLI headless / AIDE / Cron
                              └── Chrome 脚本 / Figma / DWS
```

## 5 分钟跑起来

先检查[环境依赖](docs/GETTING-STARTED.md#11-依赖)，再按[快速开始](docs/GETTING-STARTED.md#二快速开始)配置并启动 Hub 和桌面端。需要接模型时，见 [LLM 配置](docs/GETTING-STARTED.md#34-llm二选一否则-agent-起不来)。

## 部件与概念速查

| 部件／概念 | 一句话 |
|---|---|
| Hub（`rumi serve`） | 单点权威：路由、任务队列、设备注册、AIDE 会话桥 |
| 桌面端（`rumi --edit`） | 可编辑的 Rumi TUI，可作为执行器接单 |
| Runner（`rumi runner`） | 无界面执行端，同机多端只一个持执行权 |
| 可插拔执行器 | 按能力接单；Rumi TUI、Rumi runner 与外部执行器都走同一套任务握手 |
| 任务卡 Task | 一切活的单位：建卡 → 写步骤 → 执行 → verify → 结案 |
| Ruminations 页 | 任务／笔记／定时三段的页签，名字来由见上一节 |
| 思考云 | `Ctrl+R` 即开；无需先建云或设目标 |
| 两条 lane | 会话负责沟通和编排，不下发文件写入、shell 或 MCP；执行要建卡派给任务 lane |
| 工作台工具 | `rumi_task`（另有找卡、控制、门店入口）／`rumi_note`／`rumi_plan`／`rumi_bot`；AIDE、定时和设备通道不下发给模型 |
| `rumi-core` | 线协议 + TCP 客户端，被 `rumi` 二进制复用 |

思考云打开时从近期可见对话、任务和笔记提取线索。方向键移动，Enter 依次选 A、B 并碰撞，也可点击；词可和对话、任务或笔记碰撞。`r` 选中常驻词「反思」，再选一个任务、笔记、对话或执行器。选 B 后才把两份所选材料送往 Hub 配置的模型，不建卡。预览只回到当前连接，按 Enter 或点「保存笔记」才写入本机笔记并加入云。

再按 `Ctrl+R` 或 `Esc` 收起，保留聊天草稿。

选中词后按 Delete 或点「移除」，只从当前云移出，不删源笔记或词典。用 `+` 可以把词重新加回。

**焦点反思**：在任务页选中一张房间任务，`Ctrl+F` 钉住为当前窗口的焦点，切页不会带走它。`Ctrl+T` 打开反思器，直接用下方配置的反问复盘当前焦点，不需要再选两个词。材料没变时回显上次结果；有新证据才重跑。反思器内按 `o` 回任务、按 `Del` 清除焦点。`Ctrl+R` 仍只打开思考云，不会自动触发焦点反思。

**常驻反思（可选）**：在 Hub 所在机器授予一条反问，例如：

```sh
rumi config reflection set '这次执行是不是最短路径？' --project rumi
rumi config reflection show
rumi config reflection off
```

使用自定义数据目录时加 `--data DIR`。只处理启用后真正结案的房间任务，`--project` 精确匹配任务的项目名或仓库名，省略则覆盖全部房间任务。任务结案后，Hub 把任务卡中的有限摘录和同一项目或任务链的近期发现交给已配置的模型；不读私聊或整段日志，不定时重问、不改规则、不自动派单。有效发现进入思考云，重新打开云后选「发现」看引文，按 `o` 打开来源任务。`show` 可查看最近一次复盘的结果或错误。

## 接下来读哪里

| 你想做什么 | 去哪 |
|---|---|
| 把配置配对（`permissions`／`rumi.key`／LLM／`prefer_hub`／`notify`／`runtime`／`aide`） | `docs/GETTING-STARTED.md` §三、配置示例 |
| 跑不起来、报错对不上 | `docs/GETTING-STARTED.md` §二、§五 FAQ |
| 弄清 `~/.rumi` 里都是什么、哪个能删、占了多大 | `docs/MAINTENANCE.md` |
| 改代码 | 本文件 §开发 |

## 主要 CLI 子命令

见[命令速查](docs/GETTING-STARTED.md#410-cli-子命令)。

## 权限模型

工具白名单由 `rumi.config.json` 的 `permissions` 节控制：`session.allow`、`task.allow` 可各自覆盖共享 `allow`；没有这一节才读旧 `permissions.json`。两处都不配时，没有配置层白名单，工具仍受 lane 和硬拒规则限制。工具名 `rumi_*` 前缀避免与 rig 内置工具冲突。

## 数据目录

默认 `~/.rumi/`：合并配置 `rumi.config.json` 装 `permissions`／`prefer_hub`／`notify`／`aide`／`runtime` 五节（`src/config.rs:31-38`），口令与密钥在 `rumi.key`，另有 `mcp.json`（**刻意不并**，整份当字符串转发给 hub 与 llm 二进制，`src/config.rs:6`）、`hub.token`、`notes/`（笔记与长期规则）、`log/`（任务、聊天、轮次日志）。

早期的 `aide.json`／`notify.json`／`permissions.json` 已并入 `rumi.config.json`，旧文件只在缺对应节时兜底；`rumi config migrate` 一次性搬迁，旧文件改名 `.bak` 保留。每个目录能不能删、本机实测占多少，见 `docs/MAINTENANCE.md`。

## 开发

源码按角色分区：`src/cli/`（子命令入口）、`src/hub/`（实时派发与执行协调）、`src/ledger/`（任务账本与执行批次记录）、`src/integrations/`（AIDE、Cron 等外围能力）、`src/client/`（TUI + runner）、`src/agent/`（agent、工具注册与权限）、`crates/rumi-core/`（线协议 + TCP 客户端）。

明确的只读请求由 Hub 直达查询。Agent 提供模型和工具，不持有权威任务状态；Cron 定义、复盘与创建向导归集成层，到点仍交 Hub 调度。

```sh
cargo build             # 构建
cargo test --workspace  # 全量测试
cargo test --lib agent  # agent 模块测试
```

## 版本

桌面顶部显示 `Rumi v<包版本>.<7位提交ID>`，构建时从 Git HEAD 写入。`rumi --version` 输出包版本。
<!-- executor-selftest -->
