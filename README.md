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

## 前置依赖

| 依赖 | 必需性 | 说明 |
|---|---|---|
| Rust stable（edition 2021；`hyper-util` 要 rustc ≥1.85） | 必需 | 编 `rumi` 与 `rumi-core`。仓库不钉版本，跟随本机 stable（`Cargo.toml:8`、`:40`） |
| git | 必需 | **且必须在 git 工作区里编译**：`build.rs` 编译期读 `HEAD`，把前 7 位写进版本号；解压 tar 包后编译会直接 assert 失败（`build.rs:7`、`:31-35`） |
| LLM 通道：`~/.rumi/llm.json`（推荐，见下节）**或** `PATH` 里的 `llm` 二进制 | 必需，二选一 | 有 `llm.json` 就走 OpenAI 兼容网关，没有才去拉外部 `llm`（或 `RUMI_LLM_BIN`）；两者都没有 agent 起不来（`src/agent/llm.rs:1529-1541`、`:1390`、`:3082-3086`） |
| macOS：`scutil`、`launchd` | 装开机守护才需要 | `scutil` 取电脑名，`launchd` 装守护；Linux 走 `systemd`（`src/hub/cron/mod.rs:37`、`src/cli/service.rs:487`） |
| python3 | 只在跑 `scripts/` 下的开发脚本时需要 | 跑 rumi 本身不需要（`scripts/land-check.py:1`） |
| Tailscale CLI | 可选 | 跨机设备同步与可达性探测；不跨机可不装（`src/cli/mod.rs:795`） |
| 钉钉 DWS（`dingtalk-workspace-cli`） | 可选 | 发钉钉消息（`dws chat +dm`）、读钉钉工作区数据；不碰钉钉可不装。装（macOS/Linux，实测 v1.0.71 落 `~/.local/bin/dws`）：`curl -fsSL https://raw.githubusercontent.com/DingTalk-Real-AI/dingtalk-workspace-cli/main/scripts/install.sh \| sh`；装完 `dws auth login` 认证，需浏览器或扫码 |

两条命令能出结果就算前置通过：`cargo --version`、`git rev-parse HEAD`。

## 5 分钟跑起来

只求能跑，其余节留空也能用。数据目录默认 `~/.rumi/`，可用 `--data` 或 `RUMI_DATA` 换。

### 1. 写两个文件

`~/.rumi/rumi.config.json`：

```json
{
  "permissions": {
    "allow": ["read", "write", "edit", "search", "list", "rumi_task", "rumi_note", "rumi_cron", "rumi_plan", "rumi_aide", "rumi_reach", "rumi_bot"]
  }
}
```

`~/.rumi/rumi.key`：

```json
{ "hub_token": "换成你自己的口令" }
```

```bash
chmod 600 ~/.rumi/rumi.key   # 口令文件只给自己读
```

### 2. 选一个 LLM 网关（推荐 magpie）

magpie 是聚合多供应商的 OpenAI 兼容网关：本地起一个端点，rumi 就能把它当 `llm.json` 用。它对外暴露的模型名形如 `copilot/gpt-6.2-sol`、`group/fastest-first`（同源用法见 `third_party/max-qa-agent/docs/TRAINING.md:321-327`）。

- **安装**：从团队分发页装 magpie。下载地址、默认端口、密钥获取方式本仓库**未核实**，一律以 magpie 界面显示为准。
- **模型名**：填你在 magpie 里选中的那个模型名，写法与在该网关里日常用的一致。

`~/.rumi/llm.json` 最小样例（只这三个键，别多写）：

```json
{
  "url": "http://127.0.0.1:<端口>/v1/chat/completions",
  "model": "copilot/gpt-6.2-sol",
  "key_file": "~/.rumi/llm.key"
}
```

`url` 填 magpie 界面里显示的 OpenAI 兼容端点（形如上面那行，端口号以界面为准，本仓库未核实）；`model` 填 magpie 里的模型名；`key_file` 指向存密钥的文件。

可选 `model_routing` 按会话／后台选网关模型；不配就沿用 `model`。见 [网关模型路由](docs/GETTING-STARTED.md#网关模型路由)。

```bash
chmod 600 ~/.rumi/llm.key    # 密钥文件同样只给自己读
```

三条硬事实：

- 这个结构体带 `deny_unknown_fields`，多写一个不认识的键直接解析失败并点名字段（`src/agent/local_model.rs:285` 的 `impl Default`、`:76`）。
- `rumi.key` 的 `llm` 键可省，缺省时回落 `llm.json` 的 `key_file` 指的文件（`src/config.rs:269-274`）。
- 有 `llm.json` 就走网关，没有才去拉外部 `llm` 二进制（`src/agent/llm.rs:1529-1541`）。

不想用网关也行：让 `PATH` 里有 `llm`，或设 `RUMI_LLM_BIN` 指到它（`src/agent/llm.rs:3082-3086`）。

### 3. 起服务

```bash
cargo build --release                                    # 1. 编译
./target/release/rumi serve --port 8787 --token secret   # 2. 起 Hub
rumi --host 127.0.0.1 --port 8787 --token secret --edit  # 3. 连桌面端（可编辑）
```

**顶部看到 `Rumi v<版本>.<7 位提交ID>` 就算通。**

> 起不来先看 `docs/GETTING-STARTED.md` 的 FAQ Q9。

## 部件与概念速查

| 部件／概念 | 一句话 |
|---|---|
| Hub（`rumi serve`） | 单点权威：路由、任务队列、设备注册、AIDE 会话桥 |
| 桌面端（`rumi --edit`） | 可编辑的 Rumi TUI，可作为执行器接单 |
| Runner（`rumi runner`） | 无界面执行端，同机多端只一个持执行权 |
| 可插拔执行器 | 按能力接单；Rumi TUI、Rumi runner 与外部执行器都走同一套任务握手 |
| 任务卡 Task | 一切活的单位：建卡 → 写步骤 → 执行 → verify → 结案 |
| Ruminations 页 | 任务／笔记／定时三段的页签，名字来由见上一节 |
| 两条 lane | 会话负责沟通和编排，不下发文件写入、shell 或 MCP；执行要建卡派给任务 lane |
| 7 个工具 | `rumi_task`／`rumi_plan`／`rumi_note`／`rumi_cron`／`rumi_aide`／`rumi_reach`／`rumi_bot`，`rumi_*` 前缀避开 rig 内置工具 |
| `rumi-core` | 线协议 + TCP 客户端，被 `rumi` 二进制复用 |

## 接下来读哪里

| 你想做什么 | 去哪 |
|---|---|
| 把配置配对（`permissions`／`rumi.key`／LLM／`prefer_hub`／`notify`／`runtime`／`aide`） | `docs/GETTING-STARTED.md` §三、配置示例 |
| 跑不起来、报错对不上 | `docs/GETTING-STARTED.md` §二、§五 FAQ |
| 弄清 `~/.rumi` 里都是什么、哪个能删、占了多大 | `docs/MAINTENANCE.md` |
| 改代码 | 本文件 §开发 |

## 主要 CLI 子命令

```sh
rumi serve               # 启动 Hub
rumi --edit              # 连接桌面端（可编辑）
rumi runner              # 无界面执行端
rumi send                # 向 agent 派发任务
rumi config show/migrate # 看哪个文件在生效 / 旧配置并进新文件
rumi worktree land/prune # 任务 worktree rebase 后推远端 / 只读盘点
rumi update              # 拉 origin/main、编译并原子安装
rumi open URI            # 把终端词条链接交回来源窗口
rumi notify test/status  # 测试/查看 webhook
rumi device list/sync    # 设备列表与同步
rumi service status      # 守护状态
```

分发见 `src/cli/mod.rs:70`、`:76`、`:79`、`:85`、`:120`。

已移除的 CLI 壳：`rumi task`、`rumi cron`、`rumi jobs`、`rumi log`、`rumi aide`、`rumi fix`、`rumi prefs`（`src/cli/mod.rs:94-119`）。任务、定时任务、AIDE、长期偏好分别由 `rumi_task`／`rumi_cron`／`rumi_aide`／`rumi_note` 承接。

## 权限模型

工具白名单由 `rumi.config.json` 的 `permissions` 节控制：`session.allow`、`task.allow` 可各自覆盖共享 `allow`；没有这一节才读旧 `permissions.json`。两处都不配时，没有配置层白名单，工具仍受 lane 和硬拒规则限制。工具名 `rumi_*` 前缀避免与 rig 内置工具冲突。

## 数据目录

默认 `~/.rumi/`：合并配置 `rumi.config.json` 装 `permissions`／`prefer_hub`／`notify`／`aide`／`runtime` 五节（`src/config.rs:31-38`），口令与密钥在 `rumi.key`，另有 `mcp.json`（**刻意不并**，整份当字符串转发给 hub 与 llm 二进制，`src/config.rs:6`）、`hub.token`、`notes/`（笔记与长期规则）、`log/`（任务、聊天、轮次日志）。

早期的 `aide.json`／`notify.json`／`permissions.json` 已并入 `rumi.config.json`，旧文件只在缺对应节时兜底；`rumi config migrate` 一次性搬迁，旧文件改名 `.bak` 保留。每个目录能不能删、本机实测占多少，见 `docs/MAINTENANCE.md`。

## 开发

源码按角色分区：`src/cli/`（子命令分发）、`src/hub/`（权威中心）、`src/client/`（TUI + runner）、`src/agent/`（agent、工具注册与权限）、`crates/rumi-core/`（线协议 + TCP 客户端）。

```sh
cargo build             # 构建
cargo test --workspace  # 全量测试
cargo test --lib agent  # agent 模块测试
```

## 版本

桌面顶部显示 `Rumi v<包版本>.<7位提交ID>`，构建时从 Git HEAD 写入。`rumi --version` 输出包版本。
