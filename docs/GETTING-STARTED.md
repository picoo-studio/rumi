# rumi Getting Started

从零把 rumi 跑起来、配好、用上。本文合并自 `docs/ONBOARDING.md`（怎么跑起来）与 `docs/CONFIG-GUIDE.md`（怎么配对），两份旧文将被本文取代。

**三条约定**：每条事实后面标了仓库内来源（`文件:行号`），可自行核对；未实机验证的标「未核实」，不要当成结论用；与源码冲突时**以源码为准**，本文只是导航。

---

## 一、环境准备

### 1.1 依赖

| 依赖 | 必要性 | 来源 |
|---|---|---|
| Rust（edition 2021） | 必需，编 `rumi` 与 `rumi-core` | `Cargo.toml:8`；workspace 成员 `Cargo.toml:1-3` |
| git（仓库内构建） | 必需，`build.rs` 编译期读 `HEAD` | `build.rs:7`（`expect("Git is required …")`）、`:31`（HEAD 必须是 commit id）、`:35`（前 7 位写进 `RUMI_BUILD_COMMIT`） |
| `llm` 二进制（`PATH` 或 `RUMI_LLM_BIN`）**或** `llm.json` 网关 | 二选一，否则 agent 起不来；推荐用 magpie 作网关，见 §3.4 | `src/agent/llm.rs:3082-3086`；`:1529-1541`（有 `llm.json` 走网关）、`:1390`（没有才拉外部 `llm`） |
| python3 | 只在跑 `scripts/` 下开发脚本时需要，运行 rumi 本身不需要 | `scripts/land-check.py:1` 等 |
| macOS：`scutil` | 取电脑名（cron 执行端身份、TUI 设备名），其它平台回落 `hostname` | `src/hub/cron.rs`、`src/client/tui/agents.rs:6` |
| macOS：`launchd` | 装开机守护；Linux 走 `systemd` | `src/cli/service.rs:26-35`、`:487`、`src/client/runner.rs:654` |
| Tailscale CLI | 可选，设备同步与跨机可达性探测 | `src/cli/mod.rs:795`、`:896`；`src/agent/tools/tailscale.rs:47` |
| 钉钉 DWS | 可选，读工作区数据和发钉钉消息 | [安装 DWS](https://github.com/DingTalk-Real-AI/dingtalk-workspace-cli)，再运行 `dws auth login` |

**Rust 版本**：仓库**没有** `rust-toolchain`／`rust-toolchain.toml`，不钉版本，跟随本机 stable。一条需留意：`hyper-util` 要 rustc ≥1.85，已被 `Cargo.lock` 钉在 0.1.20（`Cargo.toml:40` 注释）。

**必须是 git 工作区**：`build.rs` 会 `git rev-parse HEAD`，在非 git 目录（如解压的 tar 包）编译会直接 assert 失败（`build.rs:31-34`），不是虚报。

### 1.2 数据目录

一切状态都在「数据目录」里，默认 `~/.rumi`。

优先级：`--data DIR` > `RUMI_DATA` > `$HOME/.rumi` > `./data`（`src/cli/mod.rs:911-928`）。

它同时决定 `rumi.config.json`、`rumi.key`、`hub.token`、`llm.json`、`permissions.json`、`notes/`、`log/` 的位置。**多套环境靠它隔离**。

```bash
rumi serve --data /path/to/data --token secret
RUMI_DATA=/path/to/data rumi --host 127.0.0.1 --port 8787 --edit
```

### 1.3 编译

```bash
cargo build --release
```

`.cargo/config.toml` 把并发钉在 4：

```toml
[build]
jobs = 4
```

原因写在同文件注释：本机 14 逻辑核 / 10 性能核，cargo 默认吃满全部核，一次 build 能把整台机器按死几分钟（`.cargo/config.toml:1-6`）。放开就删该文件；临时提高用 `CARGO_BUILD_JOBS=8 cargo build`。

### 1.4 开工前预检

| 查 | 命令 | 通过标准 |
|---|---|---|
| Rust | `cargo --version` | 能编 edition 2021 |
| git 工作区 | `git rev-parse HEAD` | 有 commit id，非空仓库 |
| LLM 通道二选一 | `ls ~/.rumi/llm.json` 或 `which llm` | 至少命中一个 |
| 数据目录 | `rumi config show` | 能列出五节三键 |

---

## 二、快速开始

### 2.1 先写两个文件（5 分钟）

只求能跑，其余节留空也能用。

**`~/.rumi/rumi.config.json`**

```json
{
  "permissions": {
    "allow": ["read", "write", "edit", "search", "list", "rumi_task", "rumi_note", "rumi_plan", "rumi_bot"]
  }
}
```

**`~/.rumi/rumi.key`**

```json
{ "hub_token": "换成你自己的口令" }
```

```bash
chmod 600 ~/.rumi/rumi.key
rumi config show
```

期望输出（「内建默认」＝这一节没配）：

```
permissions 节：rumi.config.json
prefer_hub 节：内建默认
notify 节：内建默认
aide 节：内建默认
runtime 节：内建默认
密钥 llm：未配置
密钥 hub_token：rumi.key
密钥 github：未配置
```

> **只做这一步也有价值**：工具被白名单管住、hub 有口令。剩下五节按需加（§三）。

### 2.2 起服务（四条命令）

```bash
# 1. 编译
cargo build --release

# 2. 起 Hub（前台）
./target/release/rumi serve --host 0.0.0.0 --port 8787 --token secret

# 3. 连桌面端（可编辑）
rumi --host 127.0.0.1 --port 8787 --token secret --edit

# 4. 无界面执行端（可选，同机后台执行）
rumi runner
```

| 命令 | 要点 | 来源 |
|---|---|---|
| `serve` | 前台运行 hub；不给 `--host` 默认监听 `0.0.0.0`，端口缺省 8787 | `src/cli/mod.rs:137`、`:817`、`:818`、`:826` |
| `--edit` | 默认值，作为「rumi 工作空间」接入；`--chat` 只聊天、不占工作空间 | `src/cli/mod.rs:625`、`:624` |
| `runner` | 只连已有 Hub、与同设备 TUI 共用一个执行端；断线任务回池、进程内指数退避重连、同 data 目录只跑一个实例 | `src/cli/mod.rs:843-848` |
| 开机自起 | `service` 子命令装 `runner` 守护（Linux 为 systemd） | `src/cli/service.rs:26-35` |

### 2.3 跑通自检

| 想验 | 怎么验 | 期望 |
|---|---|---|
| Hub 起来了 | 桌面端能连上、顶部显示 `Rumi v<版本>.<7位提交ID>` | 版本与 git HEAD 对得上 |
| 执行体可用 | 对话里发一句普通问题 | 有回复，说明 LLM 通道通 |
| 任务卡能用 | `/task 试一下` 或让它建一张卡 | 卡出现在任务列表 |
| 权限生效 | 看 `rumi config show` | 不是「内建默认」这一行 |
| 会话遵守权限 | 未授权 `shell` 时要求跑命令 | 不执行；按需授权或派单 |

### 2.4 从旧配置迁移

已有 `permissions.json`／`prefer-hub.json`／`notify.json`／`aide.json` 的人：

```bash
rumi config migrate
```

它把四个旧 JSON 并进 `rumi.config.json`，`llm.json` 里 rumi 自身参数并进 `runtime` 节，三个旧密钥文件的值复制进 `rumi.key`。修改前把原始字节按原名保存到 `backups/config-migrate/<批次>/`，包括 `--force` 覆盖的既有合并文件。合并文件已存在时默认拒绝覆盖。回退时参见[恢复副本](MAINTENANCE.md#恢复副本)。

---

## 三、配置示例

### 3.1 全景：两个文件、五节、三键

| 文件 | 装什么 | 来源 |
|---|---|---|
| `{data}/rumi.config.json` | 五个节：`permissions`、`prefer_hub`、`notify`、`aide`、`runtime` | `src/config.rs:31-37` |
| `{data}/rumi.key` | 三个键：`llm`、`hub_token`、`github` | `src/config.rs:309` |

**三条行为约定**：

| 约定 | 事实 | 来源 |
|---|---|---|
| 逐节独立 | 某节写错只让这一节失效，别的节照常；不会整份炸 | `src/config.rs:9-11` |
| 改完即生效 | 每次读都重开文件，不缓存，**不用重启**（`rumi.key` 的 `github` 例外，见 FAQ） | `src/config.rs:10` |
| 密钥不回声 | 值不进日志、不进报错，报错只说键名与行列号 | `src/config.rs:9-11` |

新手第一个动作永远是：

```bash
rumi config show
```

它逐节告诉你「哪份文件在生效」（`src/cli/config.rs:20-23`）。

### 3.2 `permissions` —— 最该认真填的一节

#### 三种状态，差别很大

| 写法 | 结果 | 来源 |
|---|---|---|
| 整节不写（也没有 `permissions.json`） | `Policy::AllowAll`：**工具调用全部放行** | `src/security/perm.rs:97`、`:112` |
| 写了且能解析 | 只放行 `allow` 里的名字或 `*` 模式 | `perm.rs:99-106` |
| 写了但解析失败 | `Policy::Broken`：**全部拒绝**，不退回全放行 | `perm.rs:105-118` |

**「不配」比「配错」危险**：不配是全开。所以第一节就该填。

默认还叠一层：`--allow-tools` 本身默认开启（`src/cli/mod.rs:832`），白名单才是最后一道闸。

#### 形状与上限

```json
"permissions": { "allow": ["read", "write"] }
```

也可以直接写裸数组 `["read", "write"]`。要分开配置，在合并配置里写：

```json
"permissions": {
  "session": { "allow": ["rumi_task", "rumi_executor", "read"] },
  "task": { "allow": ["rumi_task", "read", "write", "shell"] }
}
```

`session` 管聊天和前台，`task` 管任务、续跑和后台执行。各自的 `allow` **替换**共享 `permissions.allow`，不做合并。没写某个 lane 就读共享名单；节已配置但该 lane 和共享都没名单，或该 lane 自己配错，则该 lane 拒绝工具。`[]` 明确关闭该 lane 的工具。配置修改在新一轮生效，无需重启已运行此版本的进程。

普通会话和前台不再叠加一份写死的工具名单。将 `rumi_note` 加入 `session.allow` 就可直接读写笔记，不需要建卡。完全未配置时，会话默认开放 `read`、`search`、`list`、`rumi_task`、`rumi_executor`，任务默认放行。Rig 会话也可显式授权文件写入、`shell` 和已配置的 MCP；Copilot 会话仅下发配置放行的 Rumi 自定义工具，原生工具仍由执行器承载。不要用 `*` 代替精确授权。独立验收只读，不跟随普通会话权限开放写入。旧 `permissions.json` 仍只支持共享名单。每份名单上限 **64 条**，单条 **128 字符**、最多 **8 个 `*`**。

#### 名字匹配规则

- 大小写不敏感、自动 trim（`perm.rs:1025-1027`）。
- `*` 通配可写在任意位置（`perm.rs:1031-1063`），例如 `"rumi_*"`。
- **同义词互认**，写一个顶一组（`perm.rs:974-993`）：

| 你写的 | 同时认 |
|---|---|
| `shell` | `bash`、`powershell`、`exec` |
| `write` | `edit`、`patch`、`apply_patch` |
| `read` | `view`、`read_file`、`cat`、`open` |

#### 一份保守起点

```json
"allow": ["read", "search", "list", "rumi_task", "rumi_plan", "rumi_note"]
```

只读 + 任务卡 + 笔记，不含 `write`／`edit`／`shell`。要它改代码再加 `write`。

#### 执行命令

Rig 会话能否用 shell 由 `permissions.session.allow` 决定；命令仍受硬拒规则限制。升级前请删除 `rumi.config.json` 的 `permissions.shell`（或旧 `permissions.json` 的顶层 `shell`），否则该权限配置会被拒绝。仅在确实需要时，才在对应 `allow` 数组里加入 `"shell"`。

### 3.3 `rumi.key` —— 三个密钥

```json
{
  "llm": "LLM 网关密钥",
  "hub_token": "本机 hub 口令",
  "github": "GitHub 令牌"
}
```

```bash
chmod 600 ~/.rumi/rumi.key
```

| 键 | 作用 | 缺失时 | 来源 |
|---|---|---|---|
| `llm` | LLM 网关密钥 | 回落 `llm.json` 的 `key_file` 指的文件 | `src/config.rs:309` |
| `hub_token` | 本机 hub 口令 | 回落 `{data}/hub.token`，再没有才要 `--token`／`--token-file` | 同上 |
| `github` | 注入环境变量 `RUMI_GITHUB_TOKEN` | 不注入 | 同上 |

口令另有三条通道：`--token TOKEN`、`--token-file FILE`（不进进程参数，`src/cli/service.rs:170-176`）、loopback 下客户端自动读（`src/client/device.rs:591`）。`rumi.key` 只排最前。

旧文件 `llm.key`／`hub.token`／`llm.token` 仍在读，新文件优先但旧文件不删（`src/cli/config.rs:6-9`）。

### 3.4 LLM：二选一，否则 agent 起不来

| 路径 | 条件 | 来源 |
|---|---|---|
| `llm.json` 存在 → 走 OpenAI 兼容网关 | 最省事 | `src/agent/llm.rs:1529-1541` |
| `llm.json` 缺失 → 拉外部 `llm` 二进制 | 需 `PATH` 里有 `llm` 或设 `RUMI_LLM_BIN` | `src/agent/llm.rs:1390`、`:3082-3086` |

最小 `~/.rumi/llm.json`：

```json
{
  "url": "https://你的网关/v1/chat/completions",
  "model": "你的模型名",
  "key_file": "~/.rumi/llm.key"
}
```

**推荐网关：magpie**：magpie 是聚合多供应商的 OpenAI 兼容网关，本地起一个端点即可被 rumi 当 `llm.json` 用；它对外暴露的模型名形如 `copilot/gpt-6.2-sol`、`group/fastest-first`。下载地址、默认端口、密钥获取方式本仓库**未核实**，以 magpie 界面显示为准：`url` 填界面里的 OpenAI 兼容端点，`model` 填界面里的模型名，`key_file` 照上面写。

**可选 MaxQA MCP**：Rumi 不随仓库分发 MaxQA。把可信安装的 `tools` 目录放在 `~/.rumi/integrations/maxqa/tools`，或设 `MAXQA_TOOLS_DIR` 指向它（目录内如 `app-trace-mcp/app-trace-mcp`）。已有克隆若要从旧版恢复，可执行：

```bash
mkdir -p "$HOME/.rumi/integrations/maxqa"
git archive 5216808:third_party/max-qa-agent tools | tar -xf - -C "$HOME/.rumi/integrations/maxqa"
```

按平台选用对应二进制。
用 `scripts/maxqa.py status` 核对路径；已有配置仍引用旧仓内路径的，重新 `scripts/maxqa.py enable <组件名>` 更新配置，再按需重启 Hub。未使用 MaxQA 的环境不需要迁移。

其余键走 `#[serde(default)]`，缺省（`src/agent/local_model.rs:285` 的 `impl Default`）：

```
url      https://llm-gw.maxiot-inc.com/v1/chat/completions
model    sh-Qwen3.8-Flash-Next-FP8
key_file ~/.rumi/llm.key
context_window_tokens 128000 · reserve_tokens 16384 · keep_recent_tokens 20000
compact_at_tokens 1000000 · timeout_ms 120000
```

**这个结构体带 `deny_unknown_fields`**：多写一个不认识的键会直接解析失败并点名字段——别照别人的完整配置乱抄。

> `llm.json` 放网关连接与模型参数。rumi 自身参数（日志上限、超时、笔记注入量）在 `rumi.config.json` 的 `runtime` 节（§3.7），`llm.json` 里同名字段仍认（旧文件回落）。

#### 网关模型路由

在 `llm.json` 可选添加 `model_routing`：

```json
"model_routing": {
  "session": "group/fastest-first",
  "background": "copilot/gpt-6.2-sol"
}
```

`session` 用于聊天和前台对话，`background` 用于任务、续跑和后台派发。模型名须是同一网关提供的模型或模型组；没配的 lane 沿用顶层 `model`。选模型不加请求，不换执行器，也不在失败后自动换模型。两条 lane 共用网关连接和上下文预算，预算按所选模型中较小的窗口配置。轮次日志的 `model_route` 记录 lane 和发给网关的模型名；磁盘上的 Copilot CLI 配置、AIDE 会话不受影响。

普通问话由 Rumi 结合会话理解，不根据措辞或单独一个卡号走固定路由。要跳过模型，可在 Rumi 会话明确发送 `!rumi task <卡号>`、`!rumi aide-sessions` 或 `!rumi copilot-tasks`。这些命令使用现有会话权限，不建卡；失败直接报错。

`!rumi copilot-tasks` 以 Hub 当前在途任务为准：有可见任务才调用 `copilot sessions list --local --json` 核对绑定。CLI 不提供运行状态，不返回无关会话，也不把本机未核对到的会话当成任务已结束。

有 Hub 编辑授权的用户可私信 Rumi：``!rumi replace `docs/example.md` `原文` `新文` ``。会话策略必须允许 `edit`，Hub 必须从目标 Git 工作区根目录启动。只替换已有普通文件中唯一匹配的单行文本，不经模型、不建卡；隐藏路径、软链接和 Rumi 数据目录不能编辑。失败直接返回原因，不自动派单。提交、推送、命令和外部写入不走这条路径。

**接入只读脚本（macOS/Linux）**：把以下示例保存为 Hub 数据目录中的 `integrations/read/health`（默认 `~/.rumi/integrations/read/health`），设为可执行（`chmod +x`）。工作空间主人在 Rumi 私信发 `!rumi run-read health` 即可；不重启、不建卡、不调用模型。

```sh
#!/bin/sh
printf '%s\n' '{"text":"服务正常"}'
```

脚本不接收聊天内容、参数或 stdin；stdout 只返回一个含非空 `text` 的 JSON 对象，最多 16 KiB、限时 5 秒。沿用 `rumi_executor` 会话白名单。脚本由 Hub 用户执行，不是沙箱，只安装可信且确实只读的脚本；目前不支持接单或写操作。

旧配置 `model_routing.classifier_shadow` 已停用，可以删掉。

### 3.5 `prefer_hub` —— 只连一台就不用配

```json
"prefer_hub": {
  "host": "10.1.2.3",
  "port": 8787,
  "token": "那台 hub 的口令",
  "fallback": [{ "host": "10.1.2.4", "port": 8787 }]
}
```

| 行为 | 说明 | 来源 |
|---|---|---|
| 只在客户端未传 `--host` 时生效 | 显式 `--host` 直接跳过本节 | `src/cli/mod.rs:816` |
| 候选链 | 主地址始终在链首，其后 `fallback`；按 (host, port) 去重 | `src/client/device.rs:536-573` |
| 本机 fallback 用哪个口令 | 走 `hub.token`，不是主 hub 口令 | `device.rs:583-607` |
| 缺省 | 连 `127.0.0.1:8787` | `device.rs:600` |

只支持 `host`／`token` 字符串、`port` 整数（1-65535）、`fallback` 数组；写别的会报「仅支持 …」并指出行列（`device.rs:609-612`）。

### 3.6 `notify` —— 出站 webhook，可选

任务阻塞、暂停、失败、未执行或验收完成，默认通知发起人的在线桌面端，不进入共享聊天历史。离线时可在重连后查看任务卡；需要离线推送时，另外配置 webhook。

```json
"notify": {
  "hooks": [
    { "name": "bridge", "url": "https://notify.example.com/rumi", "events": ["confirmation", "task_status"] }
  ]
}
```

| 要点 | 说明 | 来源 |
|---|---|---|
| `confirmation` | 任务在等你的确认 | `src/notify.rs` |
| `task_status` | 状态变为阻塞、暂停、失败、未执行或验收完成时推送；阻塞若在等确认，走 `confirmation`。同一状态反复保存不发，不补发历史状态 | `src/notify.rs` |
| `name` 必须非空且唯一 | 重复会报错 | `notify.rs:72-76` |
| URL 必须是无内嵌凭据的 HTTP(S) | 带用户名密码会被拒 | `notify.rs:85-90` |
| 不配 | 不发通知 | `src/notify.rs:21`（`Default`） |

```bash
rumi notify test --name bridge --event task_status  # 测试状态事件；默认测试 confirmation
rumi notify status                                 # 看最近投递结果
```

状态事件只发送任务号、状态、派单号、是否待补验、时间和 Hub 标识，不发送任务标题、正文或产物。接收端须接受 Rumi 的 JSON；若要发到聊天机器人，应由桥接端转换成机器人消息格式。
失败投递会重试；接收端应按 Hub、任务号、派单号、状态和事件时间去重，并按 `created_ms` 判断新旧，不以 HTTP 到达顺序为准。

### 3.7 `runtime` —— 调参，不填就用默认

| 字段 | 缺省 | 管什么 |
|---|---|---|
| `card_goal_max_chars` | 4000（`0` ＝ 关掉检查） | 建卡目标字数提醒线 |
| `turn_log_active_max_bytes` | 50 MiB（`local_model.rs:140`） | 单轮日志活动目录上限，超了自动压缩轮转 |
| `turn_log_archive_max_bytes` | 200 MiB（`:141`） | 归档上限，超了删最旧 |
| `rule_notes_preamble_max_chars` | 5600 | 仅限制大纲、摘要；设为 `0` 则关闭所有模式的注入 |
| `rule_notes_preamble_mode` | `full` | 正文完整注入，不含 frontmatter；也可显式选 `outline` 或 `summary` |
| `rule_notes_section_lead_max_chars` | 0 ＝ 只留标题名 | 仅用于 `outline` |
| `rule_notes_scope` | 空 ＝ 用执行器名 | bot 未设 `rules_scope` 时使用的规则范围 |
| `shell_timeout_secs` | 60（`src/agent/shell_timeout.rs:9`） | shell 工具默认超时 |
| `shell_timeout_max_secs` | 600（`:10`） | shell 工具超时上限 |

来源：`src/config.rs:39-49`、`src/agent/local_model.rs:140-220`、`src/agent/shell_timeout.rs:9-10`。

`R-` 规则只注入当前执行器匹配的笔记和显式全局规则。用 frontmatter `scope: rumi,copilot` 指定执行器（优先于 `R-Copilot-…` 这样的文件名前缀），用 `scope: global` 标记全局规则。没有归属的旧笔记不再自动注入，仍可查询和阅读。

**`deny_unknown_fields` 只作用在自己身上**：字段名打错只让 `runtime` 整节回落，不会把连接参数一起判死（`src/config.rs:131-136`）。

磁盘吃紧时先改这两个：

```json
"runtime": { "turn_log_active_max_bytes": 20971520, "turn_log_archive_max_bytes": 104857600 }
```

（20 MiB / 100 MiB。）

### 3.8 `aide` —— 接 AIDE 才配

```json
"aide": {
  "url": "https://api.aide.maxiot.com",
  "workspace": "WKS_...",
  "tenant": "TNT...",
  "portfolio": "POC...",
  "portfolio_version": "PVC...",
  "key_file": "aide-credentials.json"
}
```

| 字段 | 约束 | 来源 |
|---|---|---|
| `url` | 必须 HTTPS 源站（`http` 只允许 loopback），不许带用户名密码／query／fragment，路径必须 `/` | `src/integrations/aide/mod.rs:160-180` |
| `workspace`／`tenant`／`portfolio`／`key_file` | 四者必填，不许空白 | `mod.rs:181-189` |
| `portfolio_version` | 可选，别名 `portfolioVersionCode` | `mod.rs:68-69` |
| `key_file` | 相对路径按 `{data}` 展开 | `mod.rs:92-100` |
| 整节 | `deny_unknown_fields`，多写键会失败 | `mod.rs:61-63` |

不配这一节 ＝ 不接 AIDE，AIDE 相关能力不可用（`src/integrations/aide/mod.rs:64` 附近）。

### 3.9 四个「不并进来」的独立文件

不是 rumi 的配置语义，各管各的，**不要往 `rumi.config.json` 里塞**（`src/config.rs:6-8`）：

| 文件 | 是什么 |
|---|---|
| `mcp.json` | MCP 服务器清单，整份当字符串转发给 hub 与 llm 二进制；权限 `0600`（`src/client/device.rs:856-857`、`:882-898`） |
| `linked-devices.json` | `rumi device sync` 的写入目标（`src/client/device.rs:685`、`:716`） |
| `mcp-configs.json` | hub 运行态按人分片 |
| `hub.token` | 旧口令文件，`--token-file`／service／客户端候选链仍在读，保留回落 |

`tailscale.json`（Peer → SSH 用户名映射）也独立，缺省不猜本机用户名（`src/agent/tools/tailscale.rs:54`、`:166`、`:219`）。

`mcp.json` 覆盖顺序：`{data}/mcp.json` 已存在直接用；否则依次看 `RUMI_MCP_CONFIG` → `~/.copilot/mcp-config.json`（`device.rs:860-880`），命中即复制进来。所以 `RUMI_MCP_CONFIG` 只是**首次导入来源**，不是每次运行的覆盖。

### 3.10 每节怎么验

| 想验 | 怎么验 | 期望 |
|---|---|---|
| `permissions` 生效 | `rumi config show` + 运行日志里的 `describe` 一行 | 出现「只放行：…」而不是「全部放行」 |
| 会话遵守权限 | 未授权 `shell` 时要求跑命令 | 不执行；按需授权或派单 |
| `shell` 写坏 | 临时把 `commands` 写成 `[1,2]` | 全部工具被拒，日志出现「shell.commands 里只能写字符串」 |
| 密钥 | `rumi config show` | `密钥 hub_token：rumi.key` |
| LLM | 起一次对话 | 起来了就说明连接参数对 |
| AIDE | 打开一张卡看链接 | 能跳 `aide.*` 页面 |
| notify | `rumi notify test --name X` | 收到消息 |

---

## 四、功能说明

**总览**：Hub（`rumi serve`）维护权威任务账本，负责派单、验收、记账和判停；Rumi TUI（`rumi --edit`）和 Rumi runner（`rumi runner`）是可插拔执行器。建任务卡时必须写 `acceptance`；只有需要跟踪步骤时才用 `rumi_plan`。结案看当前交付回执与逐项证据，不要求补写计划。Hub 能直接核对的回执项当场记账，未核实的项再用 `verify`。长期规则落在笔记（`rumi_note`），定时定义由 Hub 调度器读取。

下面十节是明细，按「架构 → 部件 → 任务卡 → 工具面 → lane → 定时任务 → 笔记 → AIDE → 跨机 → CLI」排列，各自成表，按需要跳着查即可。

### 4.1 一句话架构

```
[外部调用方] ──HTTP 提交──> [Hub (rumi serve)：任务账本、派单、验收、记账、判停]
                                      ↕ 统一任务握手
                             [可插拔执行器]
                              ├── 用户 / Rumi TUI / Rumi runner
                              ├── Copilot CLI headless / AIDE / Cron
                              └── Chrome 脚本 / Figma / DWS
```

Rust 编写，单二进制 + 一个核心库 `rumi-core`（线协议 + TCP 客户端）。

### 4.2 五个部件各管什么

| 部件 | 管什么 |
|---|---|
| **Hub**（`rumi serve`） | 单点权威：路由、任务队列、设备注册、AIDE 会话桥 |
| **桌面端**（`rumi --edit`） | 可编辑的 Rumi TUI，可作为执行器接单 |
| **Runner**（`rumi runner`） | 无界面执行端，同机多端只有一个持执行权 |
| **可插拔执行器** | 九类按能力接单：用户、Rumi TUI、Rumi runner、Copilot CLI headless、AIDE、Cron、Chrome 脚本、Figma、DWS |
| **外部调用方** | 走 HTTP 提交任务；提交和认领是不同角色，同一方也可作为执行器接单 |

存储、调度和线协议并非同一张表：`CronDef` 保存调度策略，`CronItem` 是展示投影；Hub 的 `Job` 保存队列状态，`ServerMsg::Job` 只下发执行所需字段；`TaskRecord` 是任务账本，`Task` 是面向客户端的视图。改字段时先弄清谁需要它，不必每层都加。

### 4.3 任务卡：从建卡到结案

| 阶段 | 谁做 | 关键点 |
|---|---|---|
| 建卡 | `rumi_task create` | 必填 `dispatch` 和可核对的 `acceptance`；只给输入版本、产物坐标和通过条件，不指定执行手段 |
| 写步骤 | `rumi_plan` | **步骤只能由 `rumi_plan` 产生**，`create` 只建壳 |
| 执行 | 认领任务的执行器 | 按任务卡交付并提交回执；代码任务一任务一 worktree，改动只落在 worktree 内 |
| 验收 | Hub 或独立验收方 | Hub 可自动核对明确的字面回执；其它检查由独立验收方用 `verify` 并原样带上 `show` 返回的 `delivery_state.receipt`，逐项引用 `acceptance` 原文 |
| 结案 | Hub | 必须有当前派单的有效回执且逐项通过；改派后旧回执只留档，同一回执重复提交不重复记账 |

Hub 用一次任务快照写入同时保存本轮结论、折叠后的步骤和调度字段。`log/task` 保存任务现状，`log/jobs` 保存执行批次，`hist.json` 保存会话历史；批次查询优先取完整的执行终态，缺行、不完整或有更新的旧历史才参与恢复。旧文件无需迁移。

例如 `dispatch: {"input":{"reference":"fixtures/orders.csv","version":"v2"},"output":{"reference":"reports/orders.csv","subject":"首行字段"}}`。旧卡不补造历史回执，改派时启用新批次门禁。

脚本生成文件时，运行器只为 `dispatch.output.reference` 指定的工作目录相对路径补记写入：本轮命令成功，且该普通文件（不超过 16 MiB、不经过符号链接）从无到有或内容指纹确实改变。命令成功本身不算写入，写入回执也不等于验收通过。

**最常见的死结**：卡上 `acceptance` 为空 → verify 无从比对。由发起人补写原卡验收项，上限 5 条。未交付的计划或排队卡可以直接改，已暂停的卡也可补写；立即生效，不用重启 Hub。执行中的卡不能改验收标准。

`rumi_task show` 默认返回不超过 8 KiB 的摘要。需要原文时指定 `detail`（如 `events`、`steps`、`result` 或 `delivery_result`）；有 `next_offset` 就用它续读。`format=json` 的各页需先拼接 `content` 再解析。

没卡号先在桌面任务列表找卡。查卡可用卡号、关联执行号或当前派单批次号；长期引用请用卡号。`rumi_task create` 必须显式指定 `assignee_bot`（Copilot CLI 用 `copilot`），回执会给出选中的执行器。卡片追问栏可直接发送 `/reassign <执行器> [交接说明]`；运行中的卡须先停止并确认退出。改派命令不作为原任务追问执行，`rumi_task show` 摘要可查最近改派结果。

收到非 Rumi 执行器的有效回执后，Hub 对未验证、可定位交付物的只读验收项自动排一次独立复核。`worktree:.` 指本卡已登记的 worktree 根目录；Copilot 的相对产物路径也相对本卡 worktree，不回退到主仓库。形如「全仓搜索 `old_api` 零命中」的单一固定词检查，在会话放行 `search` 时由 Hub 用 Git 直接核对（含隐藏和忽略文件），不依赖模型。其他只读项仍需 Rig 和 `read` 或 `search` 回执。复核结果或不能复核的原因写回任务卡，不重跑原任务。

批量处置房间任务、只交账本状态时，`dispatch.output.reference` 用 `ledger:<完整卡号>,<完整卡号>`；这些卡号由 `show` 的 `ledger_targets` 展示，不是 `depends_on`。验收项示例：`ledger:1a000-1=cancelled,1a000-2=not_executed`。可分组，但每张登记卡恰好核对一次。执行器交付纯 JSON，例如 `{"task_statuses":[{"task_id":"1a000-1","status":"cancelled"},{"task_id":"1a000-2","status":"not_executed"}]}`。Hub 对照原回执和目标卡当前快照，不读文件、不调用模型；少一张或状态不符就保留未验证。这只证明状态一致，不证明「由本次操作改变」「已实际派发过」等过程，额外验收项仍须独立补证。

构建、测试需同一份交付的独立运行回执；「其他未提交改动保持原样」需变更前基线。没有证据的项保留未验证，不覆盖已核实项。可在卡片追问栏发 `/verify`；若 Rumi 本身是执行器，须由其他独立验收方复核。

核对确认前置条件不成立（例如唯一匹配为 0 篇），或工具明确拒绝所需权限，且未开始修改时，执行器可回报 `{"kind":"not_executed","reason":"…","evidence":"…"}`。Hub 核对当前批次、本轮工具记录和已记录的写入或交付，符合时单独以「未执行」结束：不造交付回执、不触发补验、不算通过也不解锁依赖。该回报不是对任意 shell 副作用的证明。

### 4.4 工作台工具

macOS/Linux 上，Hub 启动时找到 Rumi 主仓库，会把运行目录 `bots/<bot>/duty.md` 软链到主仓库的 `src/prompts/duties/<bot>/duty.md`。指向同一主仓库旧默认路径的软链会自动迁移；已有普通文件保留为同目录的 `duty.md.local-*.bak`，不覆盖自定义 Bot 和外部软链。后续改主仓库职责即可，不用重启 Hub；`rumi_bot` 不会通过软链写主仓库。派单和续跑按实际执行器下发职责，包括 Copilot CLI 和原生 AIDE（即使 AIDE 任务经另一个 Bot 的席位接收）。

| 工具 | 管什么 |
|---|---|
| `rumi_task` | `create` 建卡、`show` 查详情、`wait` 等回执并返回结果摘要、`verify` 验收 |
| `rumi_executor` | 会话内只读查执行器在途任务、任务卡或已支持的原生会话 |
| `rumi_plan` | 结构化步骤上报，桌面显示完成比例 |
| `rumi_note` | 持久笔记与长期规则，根固定 `{data}/notes/`，不越出笔记目录 |
| `rumi_bot` | bot 身份、职责和规则范围 |

会话和任务的工具边界见下表。旧 `rumi_cron`、`rumi_reach` 不再注册；旧白名单可移除这两个名字，存量任务或定时定义中的旧调用说明不会自动改写。

### 4.5 两条 lane 与权限

| lane | 拿到什么 | shell |
|---|---|---|
| **会话 lane**（chat／foreground） | 按 `permissions.session.allow` 下发该后端支持的工具；如允许 `rumi_note` 可直接写笔记 | Rig 可显式授权 |
| **任务 lane** | 按任务权限开放执行工具 | 保持原策略 |

`rumi_executor` 只读、不建卡。`show` 按 `task_id` 查账本状态、历史和产物。`tasks` 列 Hub 当前可见的 Rumi 在途任务：不传 `channel` 查全部；传执行器名或 `owner/device/agent` 可筛选，支持内置、自定义和设备执行器。可用 `task_id` 限定卡片，用 `page` / `size` 分页。`tasks` 不调用执行器的原生接口。

| 兼容调用 | 动作 |
| --- | --- |
| `channel: "aide"` 或省略 | `list` / `get` / `history`：查任务登记的执行会话；省略 `task_id` 则走配置设备的 AIDE 只读接口。不枚举整个工作区，不接受手填挂载链接作为任务授权。 |
| `channel: "copilot"` | `list`：在途任务外，还核对已经绑定到任务批次的本机 CLI 会话 ID；CLI 列表不代表运行状态。 |
| 其他 `channel` | `list` 与 `tasks` 相同。 |

房间只能查房间卡；私信只能查本人发起的私信卡。若白名单 `permissions.session.allow` 仍使用旧名 `rumi_executor_read`，需改为 `rumi_executor`。人工 `rumi channel` 的权限、执行器内部轮询和写操作不变。

**可选 Langfuse 查询工具。** 在实际执行查询的机器上安装 `@langfuse/cli`，让 runner 的 `PATH` 能找到 `langfuse`。在该进程的数据目录放置 `{data}/integrations/langfuse.env`（建议权限 `0600`），写入 `LANGFUSE_BASE_URL`、`LANGFUSE_PUBLIC_KEY` 和 `LANGFUSE_SECRET_KEY`。不读取任务工作区的 `.env`。将 `rumi_langfuse` 精确加入对应 lane 的 `allow`；默认放行和通配符都不会开启它。只在信任调用者和模型的运行环境启用；读取权限覆盖该 Langfuse 项目，不按 Rumi 房间隔离。

`list_sessions` 按 `user_id` 和 `from_start_time` 查会话 ID，`get_session` 按 `session_id` 查观测。时间使用带时区的 ISO 8601。两者每页最多 20 条观测，有 `next_cursor` 就可用原筛选条件继续翻页；只有显式传 `include_io: true` 才读取输入输出。不提供写操作，也不新增派单执行器。

本地模型的纯 HTTP 模式不调用工具；使用此能力需启用 Rig 循环。

任务工具只向模型声明 `create`、`show`、`wait`、`verify`。旧会话的找卡、控制请求及 `from`、`to`、`priority`、`resources` 参数仍兼容；历史卡和回执无需迁移。

会话仍会压缩上下文，不再按时长自动转卡。需要执行时显式建卡；要换执行者就在原卡发 `/reassign`。旧自动复审不再派发，历史回执保留；补验走原卡。Copilot 工具桥使用 v3，不再处理 v2 `tool.call`。旧 `rumi_bot` 会话与消息不再读写，不删除存量文件。

同一发起人、同一房间或私信、同一执行者的文本追问，优先插入当前 Rig 会话的下一次推理，不另起并行轮次。当前轮结束前未确认注入的追问合并续接一次；带图消息保留原图，等同一会话空闲后再执行。

### 4.6 定时任务

| 要点 | 事实 |
|---|---|
| 到点做什么 | 先过观察门槛，再决定是否派执行；本轮只记 Cron，不为例行运行建任务卡 |
| 改定义 | 人工用 `rumi channel cron` 提交 JSON，业务步骤写在 `card` 下，观察门槛写在顶层 `watch` 或 `self_heal` |
| 生效范围 | 定义改动只影响后续派发；老定义不按名字自动改写 |
| 排队 | 默认跳过，要补跑才开 `defer_when_busy`；带观察门槛的同一 Cron 不并跑 |
| 清理 | 先归档再移除，导出到 `log` 并写索引 |

跟进类 Cron 用 `watch.task_ids` 指定任务编号，用 `watch.notes` 指定已有待决或生产端证据笔记。Hub 比对卡状态、验收、阻塞及笔记内容，不拿时间戳、轮次、步骤和工具事件充当变化。不要把本轮自己写的跟进账本放进输入或交付输出。只在 MR、AIDE 等外部系统可见的变化，通过 `watch.recheck_minutes` 定期全查（例如 120；`0` 关闭）；人工运行或试跑也可查，试跑不消耗基线。输入缺失或不可读算失败，不算无变化。

例如，为既有跟进配置启用门槛（先换成真实编号和笔记名，并把旧的「每轮更新账本」改成「有变化才更新」）：

```json
{"action":"update","id":"c-EXAMPLE","patch":{"watch":{"task_ids":["TASK-ID"],"notes":["P-产品待决"],"recheck_minutes":120}}}
```

`self_heal` 的签名门槛跟 `watch` 独立任一命中即唤醒：只处理首次达标、复盘后新增失败达到 `repeat_count`（默认 10，`0` 关闭）、或当前 Git 检出包含的修复提交之后再次出现的签名。每个升级条件只派一次；修复后的发生时间以新版本日志记录为准，不从旧日志的文件更新时间猜。纯笔记巡检若也要独立触发，应另列 `watch` 输入或单独排程。

每轮最多派 5 个签名。还有待复盘的签名时，下轮保留扫描起点并跳过已经复盘的签名；离线补跑仍最多回看 7 个汇总窗口。

正式复盘可在 `checked` 或已核验交付的 `progress` 结论中附上 `lessons`。每条必须引用本轮完整去重键，并写清适用条件、建议和复验方法；结论中没证据就不写。候选随 Cron 运行记录保存（`rumi channel cron` 的 `show` 返回 `runs[].lessons`）；同一签名再次复盘时，只带上最新候选及来源运行和执行编号。候选不算业务推进，不注入普通任务，也不会自动升成 `R-` 规则；确认适用范围并复验后，再通过现有笔记入口整理成规则。

本轮对照了召回候选时，可在 `lesson_rechecks` 记录 `signature`、`verdict`（`supported` / `contradicted` / `inconclusive`）和本轮 `evidence`。Hub 按实际召回绑定 `source_run`，不接受模型指定来源。后续召回同一候选时附上最近的复验结论；它仍是复盘记录，不代表 Hub 独立验证或批准为规则。

派发时会列出**本轮**已登记的输出笔记。只有签名门槛触发、普通跟进未触发时，不接收笔记作为交付，即使定义里配置了 `watch.output_notes`。仅核对或形成候选时，用 `checked` 留下结论和证据，不把例行账本报为 `progress`；试跑不能报 `progress`。

看板分「已检查／无变化／有推进／受阻」；连续相同的无变化合并展示。「有推进」需要本轮新任务创建回执与卡片，或 `watch.output_notes` 列出的业务输出实际变更并有本轮写入回执。结构化结论同时写清证据和下一步。普通文本结论不能证明推进，任务卡仍按自己的验收机制走。

### 4.7 笔记与长期规则

- Ruminations → Notes 按本机日期和最后修改时间筛选普通笔记：「活跃」是今天，「以前」是更早。规则和归档仍独立；`/` 搜索跨全部分类。
- `rumi_note` 是**笔记与长期规则的唯一入口**，根固定 `{data}/notes/`，不越出笔记目录。
- 不要写进 `rumi_bot` 的身份短字段或 `bots/{bot}/duty.md`（那是执行器提示词本体，不是笔记）。
- 四类前缀：`R-`（规则）、`P-`（进行中事项）、`A-`（长期结论）、`Archive-`（下线归档）。
- `R-*.md` 每篇 ≤ 8KB，超了拆篇，不开续篇。

### 4.8 AIDE 桥

- 建卡时在原有 `dispatch.input` / `dispatch.output` 旁设置 `"executor":"aide"`。该卡由配置了 AIDE 的 runner 执行，不调用本地模型。runner 创建会话后等 Hub 落盘确认才首发；续跑复用登记的执行会话，仅在本机缺少发送记录时重建并改绑。远端执行需要 Hub 和 runner 均升级。
- 关联资料会话只登记会话、结论和文档坐标，不会把它切成新卡的执行会话，也不会发送消息。结果仍由 Hub 按任务验收规则处理；Rumi 的任务确认在原卡回答。
- 人工维护用 Ruminations 或 `rumi channel aide`；CLI 新建会话不自动挂卡。任务 runner 不自动上传本地附件、不接受内联图片；请提供 AIDE 工作区资料坐标。AIDE 自己的待确认项不会自动转成 Rumi 任务确认；它和远端停止仍由人工通道处理。
- 在 Rumi 当前聊天框输入 `/aide` 看用法，不用切换页面。`/aide list [页 [条数]]`、`/aide get SES_<会话号>`、`/aide history SES_<会话号> [页 [条数]]` 直接查询；命令和回执只回给发起人，仍受会话读权限控制。
- 工作区主人可用 `/aide send <SES_ID> <原文>` 回复独立 AIDE 会话。命令不建卡、不二次确认；聊天展示目标和正文，实际受理结果私发给发起者。普通聊天不会触发发送。
- 工作区主人可用同一前缀执行 `create <标题>`、`send SES_<会话号> <原文>`、`answer SES_<会话号> <选项>`、`stop SES_<会话号>`。原 `!rumi aide-reply` 仍可用。命令不调用模型、不建卡，只等受理回执；普通聊天不会写入。挂卡会话的发信、答题和停止留在 Ruminations 原任务。未确认受理时先查原会话，不要直接重发。
- `/aide upload <Hub 工作区相对路径>` 上传后返回 `attachment`；粘贴到 `/aide send-json {"session_id":"SES_123456","attachments":[...],"text":"请看附件"}`（用回执里的附件对象替换 `...`）。上传的是 Hub 上的文件，不是聊天客户端本地文件；附件命令不接受浏览器链接或会话传输凭据。
- `upload` 接收 `local_path`，把 Rumi 当前工作目录内的普通文件上传到已配置的 AIDE 工作区，不发消息。上限 20 MiB，不接受隐藏路径；回执包含 `attachment`、`bytes` 和服务端返回的 `file_id`（若有），把 `attachment` 放入 `send.attachments` 即可。
- `send` 的 `attachments` 可传 `{"type":"file","path":"docs/report.csv"}`（AIDE 工作区已有文件）或 `{"type":"image","url":"https://example.com/preview.png"}`（AIDE 可访问的图片），可省略 `text`。这不会上传本机文件。
- `get` / `history` 在事件里返回 `attachments`；最新回复的文件引用另见 `get.last_ai_attachments`，不受正文截断影响。
- 会话 URL 由 `Config::session_link` 一处产出，参数 7 个：`tenantCode` → `portfolioCode` → `lang` → `code` → `portfolioVersionCode`（有版本才拼）→ `scenario=code` → `sessionId`（非空才拼）。
- 同时 STREAMING 的会话 ≤ 5；同一事项续用原会话。
- 工作区 `PAUSED` 时 `send` 会被拒：**先重载页面等待**，别急着报「不可恢复」。

### 4.9 设备与跨机

桌面聊天的「Hub 已收件」表示消息已写入 Hub 历史，不代表执行成功。短暂断线（30 秒内）重连到同一 Hub 进程且账号不变时，只补发没收到回执的消息，并沿用原消息 ID；已收件的消息不会再次派发。Hub 重启、换 Hub 或账号、等待超时后，不自动重发，先核对历史再手动发送。

`/clear` 清房间和当前账号在主聊天页看到的 Rumi 私聊（含 AIDE 操作记录），不删其他账号的私聊、AIDE 服务端会话或审计归档。

- 只认两类设备：Mac 存 rumi 自身，非 Mac 存业务。
- 本机和跨机执行器走同一套握手：认领→执行→回执→验收→记分。
- hub 不是 HTTP，判端口用 `nc -z`，不要 `curl`。
- 设备表在 `linked-devices.json`，由 `rumi device sync` 从 Tailscale 写入。

### 4.10 CLI 子命令

```bash
rumi serve              # 启动 Hub
rumi --edit             # 连接桌面端（可编辑）
rumi runner             # 无界面执行端
rumi send               # 向 agent 派发任务
rumi worktree land/prune # 任务 worktree 落地 / 只读盘点
rumi update             # 拉取、编译并安装更新
rumi open URI           # 把终端词条链接交回来源窗口
rumi notify test/status # 测试/查看 webhook
rumi device list/sync   # 设备列表与同步
rumi service status     # 守护状态
rumi config show/migrate
```

**人工通道维护**：`rumi channel <aide|cron|reach> [--data DIR]` 从标准输入接收一个 JSON 对象并输出 JSON，例如 `printf '%s\n' '{"action":"list"}' | rumi channel cron`。模型任务不能使用该入口。

---

## 五、FAQ

### Q1 不配 `permissions` 会怎样

**全放行**，不是「更安全」。`Policy::AllowAll`（`src/security/perm.rs:97`）：模型可以改文件、跑命令。

### Q2 配错 `permissions` 会怎样

**全拒绝**，不是「回落」。`Policy::Broken`（`perm.rs:105-118`）。改之前先备份，改完看 `rumi config show`。

### Q3 配了 `shell` 但会话里还是没 shell

会话不会下发 shell；需要执行命令时建任务，并在任务的有效名单里允许 `shell`。

### Q4 报「不可更新字段 steps」

人工更新定时定义时，可在 `patch.card` 中写任务步骤，例如：

```json
{ "card": { "steps": [ … ] } }
```

`id`／`created_by`／`runs`／`next_run` 等运行期字段受保护。

### Q5 任务卡总是完不成、verify 过不了

按顺序查：

1. 卡上 `acceptance` 是否为空 → 空则 verify 无从比对，先为原卡补写（未交付的计划或排队卡、已暂停的卡可补）。
2. `acceptance_result[].text` 是否与卡上**原文逐字一致** → 差一个字就报「核对结果包含未约定验收项」。
3. `steps` 是否为空数组而步骤只写进 `goal` 文本 → cron 建卡的历史问题；步骤只能由 `rumi_plan` 产生。

能明确核对的回执包含项（例如 ``回执含 `alpha` 与 `beta` ``）可从自由文本执行回执逐项生成结论；其余验收项仍需提交证据。退回后，工作区主人或代主人核验的 Hub 可先用只读工具核对，再通过 `verify` 提交新证据，不必等原执行器补交工具事件。退回的暂停或排队任务若无执行中的补验，等待超过 `RUMI_OFFLINE_QUEUE_REROUTE_MS`（默认 60000 毫秒）会停止排队并标为阻塞，可改派或继续由 Hub 补验。

### Q6 cron 不跑，一直「上次运行未结束」

`busy()` 只看最新一条 run 是否 `Started`。卡暂停后 run 停在 `started`，就会交替出现「跳过／再跑」。排查看这条 run 的 `ended_at` 是否为 0。

### Q7 AIDE 会话一直 PAUSED，`send` 被拒

**先重载页面等待**，这是可自行恢复的状态，不要报「不可恢复」、不要为此建卡。重载等待无效才查 `/recoverSandbox`。

### Q8 AIDE 链接打不开或缺参数

链接由 `Config::session_link` 一处产出（`src/integrations/aide/mod.rs:118`）。缺 `scenario=code` 或参数顺序不对都会出问题，标准形态是 7 个参数，`scenario=code` 在 `sessionId` 之前。已有任务卡里存的旧地址不回写，打开时以现拼结果为准。

### Q9 agent 起不来

第 4 节二选一没满足：`llm.json` 不存在且 `PATH` 里没有 `llm` 二进制（`src/agent/llm.rs:3082-3086`）。写个最小 `llm.json` 或设 `RUMI_LLM_BIN`。

### Q10 磁盘一直涨

先看 `docs/MAINTENANCE.md` 的清理安全性表。两个可调上限在 `runtime` 节：`turn_log_active_max_bytes`、`turn_log_archive_max_bytes`。`log/out`、`log/plan`、`log/index`、`log/cron`、`log/archive` 属**无上限增长**，要靠人看。

### Q11 `rumi.key` 里的 `github` 改完要不要重启

**未核实**是否每轮重读注入环境变量。改完最稳的做法是 `/restart` 一次。

### Q12 报错对照表

| 你看到的 | 什么意思 | 怎么办 |
|---|---|---|
| `rumi.config.json 的 X 节无效（…），X 节回落 …` | 这一节坏了，**别的节正常** | 按提示修这一节，别动别的节 |
| `rumi.config.json 整份格式不对（第 N 行第 M 列）` | JSON 语法错 | 按行列改，通常是多了逗号 |
| `X 节：rumi.config.json 与 X.json 同时存在，以 rumi.config.json 为准` | 新旧都在 | 想用旧的就删掉新文件里这一节 |
| `已拒绝工具调用：permissions.json 读不了（…）` | 配置读不了 → 全拒 | 修文件；**缺文件反而不会这样**（缺＝全放行） |
| `allow 超过 64 条`／`单条规则超过 128 个字符` | 超上限 | 拆成更宽的 `*` 模式 |
| `缺少 allow 数组` | 对象里没有 `allow` | 要么 `{"allow":[…]}`，要么裸数组 |
| `shell 必须是对象，形如 {"commands": [...], "scripts": [...]}` | `shell` 写错类型 | 改回对象 |
| `当前 Copilot 会话未启用工具` | 当前不在执行路径或工具未启用 | 建卡派给启用工具的执行者 |
| `不可更新字段 X` | 定时定义更新写了不支持的字段 | 核对 `patch.card` 与运行期字段，见 Q4 |

### Q13 九个最容易踩的

1. **不配 `permissions` ＝ 全放行**，不是「更安全」。
2. **配错 `permissions` ＝ 全拒绝**，不是「回落」。改之前先备份。
3. **`"git"` 一条等于放行 `git push`**，必须写 `"git status"` 这种带子命令的。
4. **`scripts` 是整行逐字比**，参数多一个空格都不匹配。
5. **会话 lane 的 shell 需要两处都有**：`allow` 里有 `shell`，且 `shell` 子键存在。
6. **`llm.json` 和 `aide` 节都 `deny_unknown_fields`**，抄别人的完整配置最容易在这里炸。
7. **`runtime` 字段名打错只影响自己这一节**，去日志里找「该节整节回落」。
8. **旧文件不用急着删**，新文件没写某节时它还在兜底；`rumi config show` 会告诉你是谁在生效。
9. **改配置不用重启**，但 `rumi.key` 的注入类字段（`github`）例外，见 Q11。

---

## 附录 A：~/.rumi 里都是什么 → 见 docs/MAINTENANCE.md

## 附录 B：本文的未核实清单

| 项 | 状态 |
|---|---|
| `rumi.key` 的 `github` 是否每轮重读注入环境变量 | 未核实，见 Q11 |
| `log/t-archive` 未触发轮转的原因判断（`log/t` 已略超 50 MiB） | 代码推断，非实测 |
| `rooms/`、`log/dev/` 等目录的写入方 | 全仓 grep 无匹配，语义未核实 |
| 各节示例配置的端到端实机验证 | 按源码写成，**未逐条实机跑过** |

