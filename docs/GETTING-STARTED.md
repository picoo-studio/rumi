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
| `llm` 二进制（`PATH` 或 `RUMI_LLM_BIN`）**或** `llm.json` 网关 | 二选一，否则 agent 起不来 | `src/agent/llm.rs:3082-3086`；`:1529-1541`（有 `llm.json` 走网关）、`:1390`（没有才拉外部 `llm`） |
| python3 | 只在跑 `scripts/` 下开发脚本时需要，运行 rumi 本身不需要 | `scripts/land-check.py:1` 等 |
| macOS：`scutil` | 取电脑名（cron 执行端身份、TUI 设备名），其它平台回落 `hostname` | `src/hub/cron/mod.rs:37`、`src/client/tui/agents.rs:6` |
| macOS：`launchd` | 装开机守护；Linux 走 `systemd` | `src/cli/service.rs:26-35`、`:487`、`src/client/runner.rs:654` |
| Tailscale CLI | 可选，设备同步与跨机可达性探测 | `src/cli/mod.rs:795`、`:896`；`src/agent/tools/tailscale.rs:47` |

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
    "allow": ["read", "write", "edit", "search", "list", "rumi_task", "rumi_note", "rumi_cron", "rumi_plan", "rumi_aide", "rumi_reach", "rumi_bot"]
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
| 白名单真拦得住 | 让会话跑一条不在名单里的命令 | 回「已拒绝 shell（会话 lane）… 被拒原文：…」 |

### 2.4 从旧配置迁移

已有 `permissions.json`／`prefer-hub.json`／`notify.json`／`aide.json` 的人：

```bash
rumi config migrate
```

它把四个旧 JSON 并进 `rumi.config.json`，`llm.json` 里 rumi 自身参数并进 `runtime` 节，三个旧密钥文件的值复制进 `rumi.key`。**旧文件改名 `.bak` 保留，不删**；退回就把 `.bak` 改回原名（`src/cli/config.rs:36-46`）。两个新文件已存在时拒绝覆盖，确认重写加 `--force`。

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

也可以直接写裸数组 `["read", "write"]`（`perm.rs:801-803`）。上限：**64 条**、单条 **128 字符**、单条最多 **8 个 `*`**（`perm.rs:29-32`）；超了判 `Broken`。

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

#### `shell` 子键：会话里能跑什么

```json
"permissions": {
  "allow": ["read", "shell", "rumi_task"],
  "shell": {
    "commands": ["git status", "git log", "git diff", "ls", "pwd", "wc", "du -sh", "head", "tail"],
    "scripts": ["python3 scripts/mcp-probe.py", "python3 scripts/note-sync-check.py"]
  }
}
```

| 规则 | 细节 | 来源 |
|---|---|---|
| 生效条件 | `allow` 里要有 `shell`，**且** `shell` 子键存在，会话里才拿得到 shell | `src/agent/tools/mod.rs:199-212`、`perm.rs:99-106` |
| `commands` 怎么比 | 按词前缀比：`git status` 认 `git status -s`；`ls` 认 `ls -a` | `perm.rs:294-303` |
| ⚠️ `git` 必须带子命令 | 只写 `"git"` 会放行 `git push`（条目几个词只比几个词） | `perm.rs:294-303` |
| `scripts` 怎么比 | **整条命令行逐字相等**，且最后一个词须以 `scripts/` 开头、不许含 `..`、不许 `/` 或 `~` 开头 | `perm.rs:305-321` |
| 条数上限 | `commands`、`scripts` 各 64 条、单条 128 字符 | `perm.rs:875-899` |

**一律硬拒，写在白名单之前，与名单无关**（`perm.rs:253-291`）：

| 拒什么 | 为什么 |
|---|---|
| 反引号 | 里面的内容会先被执行 |
| `$`（含 `$(`） | 变量展开／命令替换会跑出白名单 |
| `>` `<` | 重定向会写文件／读工作区外 |
| `sh`／`bash`／`zsh`／`dash`／`ksh`／`env`／`xargs`／`eval`／`sudo`／`nohup`／`find` | 解释器与包装器，能间接执行任意命令 |
| 引号／转义不闭合 | 核不了白名单，不猜 |
| 路径参数出工作区 | 与 read/write 的 `confine` 同界 |

**没配 `shell` 子键时**：会话里根本没有 shell 工具（`tools/mod.rs:209-212`），要跑命令得建卡转任务 lane。任务 lane 一直有 shell，只过旧黑名单三条（拉起 TUI／hub 重启／`pkill`-`kill`），不受本节影响。

**写坏会怎样**：`shell` 不是对象、值是数字数组、超上限 → 整份 `permissions` 判 `Broken`，**全部工具拒绝**（`perm.rs:865-899`）。改这段之前先备份。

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

其余键走 `#[serde(default)]`，缺省（`src/agent/local_model.rs:285` 的 `impl Default`）：

```
url      https://llm-gw.maxiot-inc.com/v1/chat/completions
model    sh-Qwen3.8-Flash-Next-FP8
key_file ~/.rumi/llm.key
context_window_tokens 128000 · reserve_tokens 16384 · keep_recent_tokens 20000
compact_at_tokens 1000000 · timeout_ms 120000
```

**这个结构体带 `deny_unknown_fields`**：多写一个不认识的键会直接解析失败并点名字段——别照别人的完整配置乱抄。

> `llm.json` 只放连接参数。rumi 自身参数（日志上限、超时、笔记注入量）在 `rumi.config.json` 的 `runtime` 节（§3.7），`llm.json` 里同名字段仍认（旧文件回落）。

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

```json
"notify": {
  "hooks": [
    { "name": "dingtalk", "url": "https://oapi.dingtalk.com/robot/send?access_token=...", "events": ["confirmation"] }
  ]
}
```

| 要点 | 说明 | 来源 |
|---|---|---|
| `events` 目前只认 `confirmation` | 即「任务在等你的确认」这一件事 | `src/notify.rs:50`、`:126-131` |
| `name` 必须非空且唯一 | 重复会报错 | `notify.rs:72-76` |
| URL 必须是无内嵌凭据的 HTTP(S) | 带用户名密码会被拒 | `notify.rs:85-90` |
| 不配 | 不发通知 | `src/notify.rs:21`（`Default`） |

```bash
rumi notify test --name dingtalk    # 发一条测试
rumi notify status                  # 看最近投递结果
```

（命令来自 `src/cli/mod.rs:800-801`。）

### 3.7 `runtime` —— 调参，不填就用默认

| 字段 | 缺省 | 管什么 |
|---|---|---|
| `card_goal_max_chars` | 4000（`0` ＝ 关掉检查） | 建卡目标字数提醒线 |
| `turn_log_active_max_bytes` | 50 MiB（`local_model.rs:140`） | 单轮日志活动目录上限，超了自动压缩轮转 |
| `turn_log_archive_max_bytes` | 200 MiB（`:141`） | 归档上限，超了删最旧 |
| `rule_notes_preamble_max_chars` | 5600（`:213`） | 规则笔记注入块字数上限 |
| `rule_notes_preamble_mode` | `outline`（`:215`） | 注入形态：`outline`／`summary` |
| `rule_notes_section_lead_max_chars` | 0 ＝ 只留标题名（`:220`） | 每节引导句字数 |
| `rule_notes_scope` | 空 ＝ 全量 | 按执行器收窄注入范围 |
| `shell_timeout_secs` | 60（`src/agent/shell_timeout.rs:9`） | shell 工具默认超时 |
| `shell_timeout_max_secs` | 600（`:10`） | shell 工具超时上限 |

来源：`src/config.rs:39-49`、`src/agent/local_model.rs:140-220`、`src/agent/shell_timeout.rs:9-10`。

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
| `url` | 必须 HTTPS 源站（`http` 只允许 loopback），不许带用户名密码／query／fragment，路径必须 `/` | `src/aide/mod.rs:160-180` |
| `workspace`／`tenant`／`portfolio`／`key_file` | 四者必填，不许空白 | `mod.rs:181-189` |
| `portfolio_version` | 可选，别名 `portfolioVersionCode` | `mod.rs:68-69` |
| `key_file` | 相对路径按 `{data}` 展开 | `mod.rs:92-100` |
| 整节 | `deny_unknown_fields`，多写键会失败 | `mod.rs:61-63` |

不配这一节 ＝ 不接 AIDE，AIDE 相关能力不可用（`src/aide/mod.rs:64` 附近）。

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
| 白名单真拦得住 | 让会话跑一条不在名单里的命令 | 回「已拒绝 shell（会话 lane）：`X` 不在 permissions.shell 白名单里 … 被拒原文：…」 |
| `shell` 写坏 | 临时把 `commands` 写成 `[1,2]` | 全部工具被拒，日志出现「shell.commands 里只能写字符串」 |
| 密钥 | `rumi config show` | `密钥 hub_token：rumi.key` |
| LLM | 起一次对话 | 起来了就说明连接参数对 |
| AIDE | 打开一张卡看链接 | 能跳 `aide.*` 页面 |
| notify | `rumi notify test --name X` | 收到消息 |

---

## 四、功能说明

**总览**：Rust 写的单二进制 + 一个核心库 `rumi-core`（线协议 + TCP 客户端），同一个二进制按角色起三种形态——`rumi serve` 是 Hub（权威单点），`rumi --edit` 是带执行端的桌面端，`rumi runner` 是无界面执行端；真正干活的是随编辑工作区运行的 rumi 执行体（LLM + rig + 内置工具，别名 `@rumi`）。所有活都以**任务卡**为单位走完一圈：建卡（必须写 `acceptance`）→ `rumi_plan` 写步骤 → 执行体在 worktree 里做 → `verify` 逐条比对 → 结案。编排之外的长期状态落在笔记（`rumi_note`）与定时任务（`rumi_cron`）里。

下面十节是明细，按「架构 → 部件 → 任务卡 → 工具面 → lane → 定时任务 → 笔记 → AIDE → 跨机 → CLI」排列，各自成表，按需要跳着查即可。

### 4.1 一句话架构

```
[桌面 TUI/runner] ──TCP──> [Hub (rumi serve)] <──HTTP── [外部调用方]
        │                         │
        └── 本地 rumi 执行端
```

Rust 编写，单二进制 + 一个核心库 `rumi-core`（线协议 + TCP 客户端）。

### 4.2 五个部件各管什么

| 部件 | 管什么 |
|---|---|
| **Hub**（`rumi serve`） | 单点权威：路由、任务队列、设备注册、AIDE 会话桥 |
| **桌面端**（`rumi --edit`） | 带 rumi 执行端，接任务并编辑 |
| **Runner**（`rumi runner`） | 无界面执行端，同机多端只有一个持执行权 |
| **rumi 执行体** | 唯一执行者（LLM + rig + 内置工具），随编辑工作区运行，别名 `@rumi` |
| **外部调用方** | 走 HTTP 提交任务，不自带执行端 |

### 4.3 任务卡：从建卡到结案

| 阶段 | 谁做 | 关键点 |
|---|---|---|
| 建卡 | `rumi_task create` | 建卡时必须写 `acceptance`，写不出交付物就该拆卡 |
| 写步骤 | `rumi_plan` | **步骤只能由 `rumi_plan` 产生**，`create` 只建壳 |
| 执行 | 执行体 | 一任务一 worktree，落地只在 worktree 内 |
| 验收 | `rumi_task verify` | `acceptance_result[].text` 必须与卡上 `acceptance` 原文**逐字一致**；`step` 只在 `!= 0` 时校验步骤存在 |
| 结案 | verify 全 pass | 完结三判据，只认 main 上的事实 |

**最常见的死结**：卡上 `acceptance` 为空 → verify 永远无从比对 → 只能以 paused 收场。补写入口：`rumi_task update` 带 `acceptance`，**只在 `Paused` 状态可补**，上限 5 条。

### 4.4 工具面（7 个）

| 工具 | 管什么 |
|---|---|
| `rumi_task` | 任务卡：建卡、分派、状态与验收 |
| `rumi_plan` | 结构化步骤上报，桌面显示完成比例 |
| `rumi_note` | 持久笔记与长期规则，根固定 `{data}/notes/`，不越出笔记目录 |
| `rumi_cron` | 定时任务：到点建卡，走同一套记录与验收 |
| `rumi_aide` | AIDE 会话与消息桥 |
| `rumi_reach` | 设备与可达性（跨机看状态、单向发消息） |
| `rumi_bot` | bot 身份、会话与消息 |

工具名 `rumi_*` 前缀避免与 rig 内置工具冲突。

### 4.5 两条 lane 与权限

| lane | 拿到什么 | shell |
|---|---|---|
| **会话 lane**（chat／foreground） | read／write／edit／search／list + 白名单里的 `rumi_*` | **默认没有**；配了 `permissions.shell` 才下发，且只放白名单内命令 |
| **任务 lane** | 全量工具面 | 一直有，只过旧黑名单三条 |

会话 lane 的 shell 白名单判序固定：**先黑名单、后白名单**，黑名单永远优先；`Policy::AllowAll` 时白名单也生效。

### 4.6 定时任务

| 要点 | 事实 |
|---|---|
| 到点做什么 | 只建 `source=cron` 的普通卡，走同一套记录与验收 |
| 改定义 | `rumi_cron update` 深合并；策略字段（`steps`／`acceptance`／`no_go`／`scope_note`／`goal`）写在 `card` 子键下 |
| 生效范围 | 定义改动**只影响下一次建卡**，不改已派出的卡 |
| 排队 | 默认跳过，要补跑才开 `defer_when_busy` |
| 频率 | 按状态切四档，判停必须自停 |
| 清理 | 先归档再移除，导出到 `log` 并写索引 |

**已知坑**：卡暂停后，run 记录停在 `started`、`ended_at: 0`，`busy()` 恒真 → 表现为「上次运行未结束，本次跳过」交替出现。

### 4.7 笔记与长期规则

- `rumi_note` 是**笔记与长期规则的唯一入口**，根固定 `{data}/notes/`，不越出笔记目录。
- 不要写进 `rumi_bot` 或 `agents/*.md`。
- 四类前缀：`R-`（规则）、`P-`（进行中事项）、`A-`（长期结论）、`Archive-`（下线归档）。
- `R-*.md` 每篇 ≤ 8KB，超了拆篇，不开续篇。

### 4.8 AIDE 桥

- 由 `rumi_aide` 工具调用，原生 HTTP/WS 桥接 MaxIOT AIDE 会话。
- 会话 URL 由 `Config::session_link` 一处产出，参数 7 个：`tenantCode` → `portfolioCode` → `lang` → `code` → `portfolioVersionCode`（有版本才拼）→ `scenario=code` → `sessionId`（非空才拼）。
- 同时 STREAMING 的会话 ≤ 5；同一事项续用原会话。
- 工作区 `PAUSED` 时 `send` 会被拒：**先重载页面等待**，别急着报「不可恢复」。

### 4.9 设备与跨机

- 只认两类设备：Mac 存 rumi 自身，非 Mac 存业务。
- 默认松散耦合：跨机只做看状态与单向发消息。
- hub 不是 HTTP，判端口用 `nc -z`，不要 `curl`。
- 设备表在 `linked-devices.json`，由 `rumi device sync` 从 Tailscale 写入。

### 4.10 CLI 子命令

```bash
rumi serve              # 启动 Hub
rumi --edit             # 连接桌面端（可编辑）
rumi runner             # 无界面执行端
rumi send               # 向 agent 派发任务
rumi notify test/status # 测试/查看 webhook
rumi device list/sync   # 设备列表与同步
rumi service status     # 守护状态
rumi config show/migrate
```

**已移除的 CLI 壳**：`rumi task`、`rumi cron`、`rumi jobs`、`rumi log`、`rumi aide`、`rumi fix`。任务、定时任务与 AIDE 操作由工具面承接（`rumi_task`／`rumi_cron`／`rumi_aide`）。

---

## 五、FAQ

### Q1 不配 `permissions` 会怎样

**全放行**，不是「更安全」。`Policy::AllowAll`（`src/security/perm.rs:97`）：模型可以改文件、跑命令。

### Q2 配错 `permissions` 会怎样

**全拒绝**，不是「回落」。`Policy::Broken`（`perm.rs:105-118`）。改之前先备份，改完看 `rumi config show`。

### Q3 配了 `shell` 但会话里还是没 shell

查两处，缺一不可：①`allow` 数组里有 `shell`；②`shell` 子键存在（`src/agent/tools/mod.rs:199-212`）。

### Q4 报「不可更新字段 steps」

这**不是**功能缺失，是写法不对。`rumi_cron update` 的顶层白名单只放 `card`，要写成：

```json
{ "card": { "steps": [ … ] } }
```

`merge_update` 会递归进 `card` 对象，`CardTemplate` 的八个字段都能改（`src/agent/tools/cron.rs:344-366`、`src/dispatch_log/cron.rs:90-97`）。`id`／`created_by`／`runs`／`next_run` 等运行期字段受保护，不该放开。

### Q5 任务卡总是完不成、verify 过不了

按顺序查：

1. 卡上 `acceptance` 是否为空 → 空则 verify 无从比对，先补（`rumi_task update` 带 `acceptance`，仅 `Paused` 可补）。
2. `acceptance_result[].text` 是否与卡上**原文逐字一致** → 差一个字就报「核对结果包含未约定验收项」。
3. `steps` 是否为空数组而步骤只写进 `goal` 文本 → cron 建卡的历史问题；步骤只能由 `rumi_plan` 产生。

### Q6 cron 不跑，一直「上次运行未结束」

`busy()` 只看最新一条 run 是否 `Started`。卡暂停后 run 停在 `started`，就会交替出现「跳过／再跑」。排查看这条 run 的 `ended_at` 是否为 0。

### Q7 AIDE 会话一直 PAUSED，`send` 被拒

**先重载页面等待**，这是可自行恢复的状态，不要报「不可恢复」、不要为此建卡。重载等待无效才查 `/recoverSandbox`。

### Q8 AIDE 链接打不开或缺参数

链接由 `Config::session_link` 一处产出（`src/aide/mod.rs:118`）。缺 `scenario=code` 或参数顺序不对都会出问题，标准形态是 7 个参数，`scenario=code` 在 `sessionId` 之前。已有任务卡里存的旧地址不回写，打开时以现拼结果为准。

### Q9 agent 起不来

第 4 节二选一没满足：`llm.json` 不存在且 `PATH` 里没有 `llm` 二进制（`src/agent/llm.rs:3082-3086`）。写个最小 `llm.json` 或设 `RUMI_LLM_BIN`。

### Q10 磁盘一直涨

先看 §附录 A 的清理安全性表。两个可调上限在 `runtime` 节：`turn_log_active_max_bytes`、`turn_log_archive_max_bytes`。`log/out`、`log/plan`、`log/index`、`log/cron`、`log/archive` 属**无上限增长**，要靠人看。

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
| `已拒绝 shell（会话 lane）：没配 permissions.shell 白名单…` | 会话里没配 shell | 加 `shell` 子键，或建卡转任务 lane |
| `已拒绝 shell（会话 lane）：命令含 $ …` | 命中硬拒 | 去掉 `$`／反引号／重定向，一条单命令 |
| `不可更新字段 X` | `rumi_cron update` 顶层写了子字段 | 包进 `card`，见 Q4 |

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

## 附录 A：`~/.rumi` 里都是什么，能不能删

只读盘点取值 2026-12-06 19:14（本机实测）；`log/jobs`、`log/chat` 是追加写的，数字会变。

### A.1 目录语义与清理安全性

| 路径 | 写入方（源文件） | 增长方式 | 清理安全性 |
|---|---|---|---|
| `log/t/` | `src/agent/archive.rs:180-247`（一轮一个文件） | 每轮追加；**有自动轮转**：活动目录超 `turn_log_active_max_bytes`（默认 50 MiB）就把最旧文件 gz 进 `t-archive`（`:512-517`） | 可删（丢历史全文） |
| `log/t-archive/` | `archive.rs:500-524` | **有自动轮转**：超 `turn_log_archive_max_bytes`（默认 200 MiB）删最旧（`:519-524`） | 可删 |
| `log/out/` | `archive.rs:35`、`:53-77`（`SPILL_BYTES = 256 KiB`） | **无上限增长**，一个超长输出一个 `.txt` | 可删（日志里仍留头尾摘要） |
| `log/chat` | `archive.rs:607-632`（一行一条） | 追加；**有自动轮转**：超 `CHAT_MAX_BYTES = 10 MiB` 截断只留尾部（`src/hub/prune.rs:10`、`:242-266`） | 需保留（房间回放数据源，`src/hub/history.rs:266`） |
| `log/jobs` | `archive.rs:296-390`（TSV 一行一次状态变化） | 追加；**有自动轮转**：每日 `prune_jobs` 只留活跃任务行（`prune.rs:296-326`） | 需保留（派发留档） |
| `log/task/` | `src/dispatch_log/task.rs:3-5` | 一张卡一组文件；**有自动轮转**：每日清非活跃卡的 `.log`／`.event` 等，`<id>.json` 快照保留（`prune.rs:329-395`） | 需保留（任务卡本体） |
| `log/cron/` | `src/dispatch_log/cron.rs:275-290` | **无上限增长**（＝定时任务数） | 需保留 |
| `log/plan/` | `src/dispatch_log/plan.rs:5-19` | **无上限增长**，一 job 一文件 | 可删，但丢步骤进度 |
| `log/queue.json` | `src/hub/scheduler.rs:471-489`（tmp+rename） | 有界 | 需保留（队列快照） |
| `log/index` | `archive.rs:622` | **无上限增长**，一行一轮 | 可删，但丢轮次→文件映射 |
| `log/index.lock` | `archive.rs:198-204`（0 字节） | 不增长 | 需保留（锁文件） |
| `log/archive/<date>/` | `src/dispatch_log/archive_clean.rs:205-262`（复制 + sha256 + 回读校验后才移除源） | **无上限增长**，无 TTL | 可删（已校验副本） |
| `error.log` | `src/lib.rs:37-52` | 追加；**有自动轮转**：超 1 MiB 转 `.1`／`.2`（`prune.rs:11`、`:221-240`） | 可删 |
| `log/dev/`、`log/notes-backup*/`、`log/r-*/`、`log/cfg-sync*/`、`log/fact-check/`、`log/rule-usage/`、`log/rule-summary-backup*/`、`log/mcp-backup*/`、`log/*.tgz`、`log/hub-*.log` | **源码中未找到写入方**（全仓 grep 无匹配），疑为历史维护与手工产物 | 不增长 | 可删；语义**未核实** |
| `log/bot/` | `src/agent/tools/bot.rs:574-588` | 按 bot 与消息数增长，无轮转 | 需保留（用了 bot 才存在） |
| `rooms/<room>/` | **源码中未找到写入方**，是旧版按房间分数据目录的遗留 | 不增长（旧数据） | 可删；本机占 1.3 GB，语义**未核实** |
| `notes/` | `src/agent/tools/note.rs:43` | 按笔记数量增长 | 需保留（笔记与长期规则唯一真相） |
| `rumi.key`、`rumi.config.json`、`hub.token`、`llm.key`、`copilot.token`、`secrets/` | 口令密钥与合并配置 | 不增长 | 需保留（删了要重配） |
| `runtime/*.json`、`aide-transports/`、`backup/`、`notes.bak.*` | 心跳／AIDE 传输／备份 | 有 TTL 清理（`prune.rs:8-12`、`:87`、`:101-160`） | 可删 |

**一句话**：只有 `log/t`、`log/t-archive`、`log/chat`、`log/jobs`、`log/task`、`error.log` 有自动轮转或清理；`log/out`、`log/plan`、`log/index`、`log/cron`、`log/archive` 属无上限增长，要靠人看；其余可删但多是留档。

### A.2 本机实测体积（2026-12-06 19:14，只读）

`~/.rumi` 合计 **1,783,222,272 B（约 1.7 GiB）**，直属文件 62 个（547,203 B）。

| 目录 | 字节 | 文件数 |
|---|---|---|
| `rooms/` | 1,383,710,720 | 815 |
| `log/` | 382,423,040 | 4,557 |
| `bin/` | 9,736,192 | 3 |
| `backup/` | 5,935,104 | 7 |
| `notes/` | 1,024,000 | 173 |
| `notes.bak.20261203-124450-orig/` | 335,872 | 56 |
| `aide-transports/` | 221,184 | 54 |
| `app-trace/` | 86,016 | 20 |
| `notes-migration/` | 32,768 | 3 |
| `archive/`、`runtime/` | 各 8,192 | 1、2 |
| `hub-tunnel/`、`secrets/` | 各 4,096 | 各 1 |
| `agents/`、`spool/` | 0 | 0（`agents/` 是指向仓库的符号链接） |

`log/` 合计 **382,423,040 B（约 365 MiB）**：

| 子目录 / 文件 | 字节 | 文件数 |
|---|---|---|
| `jobs`（文件） | 132,998,434 | 1 |
| `archive/` | 116,215,808 | 679 |
| `t/` | 54,386,688 | 900 |
| `task/` | 40,251,392 | 2,676 |
| `out/` | 15,302,656 | 33 |
| `dev/` | 1,843,200 | 149 |
| `chat`（文件） | 2,609,752 | 1 |
| `cron/` | 520,192 | 11 |
| `index`（文件） | 341,775 | 1 |
| `notes-backup/` | 282,624 | 3 |
| `rule-summary-backup-20261205-003039/` | 159,744 | 30 |
| `plan/` | 151,552 | 37 |
| `r-drift-2026-12-03/` | 98,304 | 15 |
| `cfg-sync-20261204/` | 73,728 | 1 |
| `notes-bak-20261203-2215/` | 69,632 | 1 |
| `fact-check/` | 20,480 | 5 |
| `queue.json`（文件） | 9,399 | 1 |
| `mcp-backup-20261203-233000/` | 12,288 | 2 |
| `rule-usage/` | 4,096 | 1 |
| `index.lock`（文件） | 0 | 1 |
| 5 个 `*.tgz` + 4 个 `hub-*.log`／`maxqa-*.log` | 约 663,000 | 9 |

单个最大文件 top 3：`log/jobs`（127 MiB）、`rooms/smc20502/log/t/relay/1a1ce614a27-66.jsonl`（20 MiB）、`rooms/smc20502/log/t/relay/1a1c4e7bd3c-29.jsonl`（19 MiB）。

---

## 附录 B：本文的未核实清单

| 项 | 状态 |
|---|---|
| `rumi.key` 的 `github` 是否每轮重读注入环境变量 | 未核实，见 Q11 |
| `log/t-archive` 未触发轮转的原因判断（`log/t` 已略超 50 MiB） | 代码推断，非实测 |
| `rooms/`、`log/dev/` 等目录的写入方 | 全仓 grep 无匹配，语义未核实 |
| 各节示例配置的端到端实机验证 | 按源码写成，**未逐条实机跑过** |

---

## 与旧文档的关系

本文合并自：

| 旧文 | 原内容 | 现在在哪 |
|---|---|---|
| `docs/ONBOARDING.md` | 依赖、编译、四条命令、`~/.rumi` 盘点 | 第一章、第二章、附录 A |
| `docs/CONFIG-GUIDE.md` | `permissions`／`rumi.key`／`llm.json`／五个节详解、报错对照 | 第三章、第五章 Q12 |

架构定位与核心概念另见 `README.md`；agent 角色模板见 `agents/*.md`。