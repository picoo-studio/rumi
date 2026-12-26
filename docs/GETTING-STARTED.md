# rumi Getting Started

从零把 rumi 跑起来、配好、用上。本文合并自旧版 ONBOARDING（怎么跑起来）与 CONFIG-GUIDE（怎么配对），两份旧文已移除。

**三条约定**：关键事实标明仓库内的来源文件或符号，可自行核对，不记行号；未实机验证的标「未核实」，不要当成结论用；与源码冲突时**以源码为准**，本文只是导航与操作口径。

---

## 一、环境准备

### 1.1 依赖

| 依赖 | 必要性 | 来源 |
|---|---|---|
| Rust（edition 2021） | 必需，编 `rumi` 与 `rumi-core` | `Cargo.toml`；workspace 成员 `Cargo.toml` |
| git（仓库内构建） | 必需，`build.rs` 编译期读 `HEAD` | `build.rs`（`expect("Git is required …")`；HEAD 必须是 commit id；前 7 位写进 `RUMI_BUILD_COMMIT`） |
| 模型网关（`llm.json`） | Rumi agent 回合（会话与任务）需要；未配置时回合直接报错，不回落子进程 | §3.4 |
| python3 | 只在跑 `scripts/` 下开发脚本时需要，运行 rumi 本身不需要 | `scripts/land-check.py` 等 |
| macOS：`scutil` | 取电脑名（本机设备名、TUI 设备名），其它平台回落 `hostname` | `src/hub/cron.rs`、`src/client/tui/agents.rs` |

**Rust 版本**：仓库**没有** `rust-toolchain`／`rust-toolchain.toml`，不钉版本，跟随本机 stable。一条需留意：`hyper-util` 要 rustc ≥1.85，已被 `Cargo.lock` 钉在 0.1.20（`Cargo.toml` 注释）。

**必须是 git 工作区**：`build.rs` 会 `git rev-parse HEAD`，在非 git 目录（如解压的 tar 包）编译会直接 assert 失败（`build.rs`），不是虚报。

### 1.2 数据目录

一切状态都在「数据目录」里，默认 `~/.rumi`。

优先级：`--data DIR` > `RUMI_DATA` > `$HOME/.rumi` > `./data`（`src/cli/mod.rs`）。

它同时决定 `rumi.config.json`、`rumi.key`、`hub.token`、`llm.json`、`notes/`、`log/` 的位置。**多套环境靠它隔离**。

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

原因写在同文件注释：本机 14 逻辑核 / 10 性能核，cargo 默认吃满全部核，一次 build 能把整台机器按死几分钟（`.cargo/config.toml`）。放开就删该文件；临时提高用 `CARGO_BUILD_JOBS=8 cargo build`。

### 1.4 开工前预检

| 查 | 命令 | 通过标准 |
|---|---|---|
| Rust | `cargo --version` | 能编 edition 2021 |
| git 工作区 | `git rev-parse HEAD` | 有 commit id，非空仓库 |
| LLM 通道 | `ls ~/.rumi/llm.json` | 已按 §3.4 配好模型网关 |
| 数据目录 | `rumi config show` | 能列出三节三键 |

---

## 二、快速开始

### 2.1 先写两个文件（5 分钟）

只求能跑，其余节留空也能用。最省事的是直接启动 `rumi`：TUI 首次启动时只补基础配置与口令——写出默认 `rumi.config.json`（`permissions` 按 session／task 分 lane：会话默认放行 `shell`／`read`／`rumi_task`／`rumi_note`／`rumi_cron`，任务 `["*"]`）与 `rumi.key`（随机 `hub_token`）；模型网关与 MCP 由用户显式配置（§3.4、§3.8），不探测、不扫描。也可以手动运行 `rumi config init`：写出下面两个文件并生成随机 `hub_token`（已有文件不覆盖），随后打印还缺哪些配置。

**`~/.rumi/rumi.config.json`**

```json
{
  "permissions": {
    "session": {
      "allow": [
        "shell", "read", "rumi_task", "rumi_note", "rumi_cron"
      ]
    },
    "task": { "allow": ["*"] }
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
runtime 节：内建默认
密钥 llm：未配置
密钥 hub_token：rumi.key
密钥 github：未配置
```

> **只做这一步也有价值**：工具被白名单管住、hub 有口令。其余节按需加（§三）。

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
| `serve` | 前台运行 hub；不给 `--host` 默认监听 `0.0.0.0`，端口缺省 8787 | `src/cli/mod.rs` |
| `--edit` | 默认值，作为「rumi 工作空间」接入；`--chat` 只聊天、不占工作空间 | `src/cli/mod.rs` |
| `runner` | 只连已有 Hub、与同设备 TUI 共用一个执行端；断线任务回池、进程内指数退避重连、同 data 目录只跑一个实例 | `src/cli/mod.rs` |
| 开机自起 | 由外部 shell / 系统服务管理器自行配置；`rumi service` 已移除 | — |

**临时 hub + runner 自测（不碰 `~/.rumi`）**：`scripts/tmp-hub.sh` 在 mktemp 出来的空 data 目录里一条命令起停 hub 与 runner：等端口可连后执行给它的命令，跑完（无论成败）收掉两个进程并删临时目录，不用 sleep，后台进程不跨命令残留。

```bash
scripts/tmp-hub.sh -- sh -c 'echo "$RUMI_TMP_HUB_URL $RUMI_DATA"'
scripts/tmp-hub.sh -- <验收脚本或命令>   # 命令里用 $RUMI_DATA、$RUMI_TMP_HUB_PORT、$RUMI_TMP_HUB_TOKEN
```

`--bin`／`RUMI_BIN` 可指到当前分支构建的 rumi；缺省依次找 PATH 的 `rumi` → `target/release/rumi` → `target/debug/rumi`。端口默认取空闲端口，也可用 `--port` 指定。

### 2.3 跑通自检

| 想验 | 怎么验 | 期望 |
|---|---|---|
| Hub 起来了 | 桌面端能连上、顶部显示 `Rumi v<版本>.<7位提交ID>` | 版本与 git HEAD 对得上 |
| 执行体可用 | 对话里发一句普通问题 | 有回复，说明 LLM 通道通 |
| 任务卡能用 | 在对话里明确要求建一张测试卡 | 卡出现在任务列表 |
| 权限生效 | 看 `rumi config show` | 不是「内建默认」这一行 |
| 会话遵守权限 | 未授权 `shell` 时要求跑命令 | 不执行；按需授权或派单 |

### 登记执行器

执行器现在是逐设备登记的轻量身份，`rumi executor` 子命令与 TUI `/executor new` 已移除：

- 在运行端的数据目录（默认 `~/.rumi`）下建 `executors/<id>/`，写 `executor.json`（`id`、`description`、`usage`、`rules_scope`、`local`、`archived` 等字段）与职责正文 `duty.md`。
- `local: true` 的清单由 Hub 在本机跑 Rig 回合；其余由在线设备上的 runner／TUI 承接。跨机命令用 `shell ssh`。
- 旧 Python 执行器适配器与 `rumi executor` 工具已移除；旧的 `adapter.py` 不再被读取。

点名执行器并交办具体工程问题时，能从请求和上下文确定仓库与改动范围就建卡派发；卡面记录简要目标、仓库与范围，原始请求另行保留。点名的会话工具走 Hub 数据目录的 `mcp.json`：Hub 只下发 `permissions.session.allow` 放行的 `mcp/<名称>/<tool>` 工具（也可写 `mcp/<名称>/**` 整组放行，服务器名必须字面点名）。

房间回复超过 24 KiB 时显示预览并保存全文。按回执提示运行 `rumi result <id>`，可逐页取回全文，也可重定向到文件。要让多个执行器配合，可在房间消息开头连续点名（如 `@alpha @beta 请分别负责……`）；由 Rumi 按分工协调，不会仅因点名就复制派单。Rumi 内置定时不是执行器任务：在对话里创建定时，到点由 Hub 派发。

### 2.4 旧配置与旧文件

旧文件不再迁移，也不再接受 `rumi config migrate`。合并读取仍保留旧文件回落：`prefer-hub.json`、`llm.json` 里 rumi 自身参数与三个旧密钥文件仍在读，新文件优先、旧文件不删（`src/config.rs`）。`permissions.json` 已彻底移除：不再读取，请把内容手工搬进 `rumi.config.json` 的 `permissions` 节后删掉旧文件。

---

## 三、配置示例

### 3.1 全景：两个文件、三节三键

| 文件 | 装什么 | 来源 |
|---|---|---|
| `{data}/rumi.config.json` | `permissions`、`prefer_hub`、`runtime` 三节（`config show` 跟踪、旧文件回落）；同文件另有只认新文件的 `tool_roots`、`rules`（笔记注入口径）与 `prompts`（可调提示词文案，见 3.9） | `src/config.rs` |
| `{data}/rumi.key` | 三个键：`llm`、`hub_token`、`github` | `src/config.rs` |

**三条行为约定**：

| 约定 | 事实 | 来源 |
|---|---|---|
| 逐节独立 | 某节写错只让这一节失效，别的节照常；不会整份炸 | `src/config.rs` |
| 改完即生效 | 每次读都重开文件，不缓存，**不用重启**（`rumi.key` 的 `github` 例外，见 FAQ） | `src/config.rs` |
| 密钥不回声 | 值不进日志、不进报错，报错只说键名与行列号 | `src/config.rs` |

新手第一个动作永远是：

```bash
rumi config show
```

它逐节告诉你「哪份文件在生效」（`src/cli/config.rs`）。

### 3.2 `permissions` —— 最该认真填的一节

#### 三种状态，差别很大

| 写法 | 结果 | 来源 |
|---|---|---|
| 整节不写 | 任务 lane `Policy::AllowAll`（全放行）；会话 lane 落到安全默认名单 `rumi_task`、`rumi_cron` | `src/security/perm.rs` 的 `load`／`default_for_lane` |
| 写了且能解析 | 只放行 `allow` 里的名字或 `*` 模式 | `perm.rs` |
| 写了但解析失败 | `Policy::Broken`：**全部拒绝**，不退回全放行 | `perm.rs` |

**任务 lane 不配就是全开**，所以第一节就该填。默认还叠一层：`--allow-tools` 本身默认开启（`src/cli/mod.rs`），白名单才是最后一道闸。

#### 形状与上限

```json
"permissions": { "allow": ["read", "write"] }
```

也可以直接写裸数组 `["read", "write"]`。要分开配置，在合并配置里写：

```json
"permissions": {
  "session": { "allow": ["rumi_task", "rumi_cron", "read"] },
  "task": { "allow": ["rumi_task", "read", "write", "edit", "shell"] }
}
```

`session` 管聊天和前台，`task` 管任务、续跑和后台执行。各自的 `allow` **替换**共享 `permissions.allow`，不做合并。没写某个 lane 就读共享名单；节已配置但该 lane 和共享都没名单，或该 lane 自己配错，则该 lane 拒绝工具。`[]` 明确关闭该 lane 的工具。配置修改在新一轮生效，无需重启已运行此版本的进程。

普通会话和前台不叠加一份写死的工具名单。将 `rumi_note` 加入 `session.allow` 就可直接读写笔记，不需要建卡。完全未配置时，会话 lane（chat／foreground）落到安全默认名单 `rumi_task`、`rumi_cron`（不含 `read`／`write`／`edit`／`shell`／MCP），任务 lane 默认放行。会话要自己查源码、改文件、跑命令，把对应的 `read`／`write`／`edit`／`shell` 或 `rumi_note` 显式写进 `permissions.session.allow`；排障与改代码默认由会话建卡交给执行器。可用工具就四个 Rig 原生工具 `read`／`write`／`edit`／`shell` 加三个内置工具 `rumi_task`／`rumi_note`／`rumi_cron`，其余能力由 MCP 提供。会话 MCP 可用 `mcp/<名称>/**` 按服务器整组放行，也可用 `mcp/<名称>/read_*` 这类工具段通配；其余工具不要用 `*` 代替精确授权。每份名单上限 **64 条**，单条 **128 字符**、最多 **8 个 `*`**。

#### shell 只开给指定命令（`<lane>.shell`）

想放开 `dws` 这类外部 CLI 而不放开整个 shell，在 lane 里写 `shell` 命令前缀规则：

```json
"permissions": {
  "session": {
    "allow": ["rumi_task"],
    "shell": ["dws", "git status"]
  }
}
```

- 写了非空 `shell` 规则就等于授权该 lane 的 `shell` 工具（不用再把 `shell` 写进 `allow`），但**每次执行前**整条命令拆出的每个子命令（`;`／`&&`／管道／`$()`／反引号／`sh -c` 嵌套／未引号 heredoc 替换）都必须命中一条规则，否则拒绝并报出允许的规则。
- 规则按空白切成 token，逐 token 用 `*` 通配（`dws * --json`），第一个 token 比命令名（`/usr/local/bin/dws` 也算 `dws`）；规则比命令短即前缀命中（`dws` 放行 `dws chat send …`）。
- `allow` 里同时写了裸 `shell` 时，规则更严者生效。`env`／`command`／`nohup` 前缀会剥掉后核对，`sudo` 不剥（`sudo dws` 不命中 `dws`）。
- 引号不完整、嵌套过深一律拒绝；硬拒黑名单永远先于规则：`rumi serve`、`rumi update`、`rumi __reload-hub`、`rumi channel *`（已移除，旧命令仍拦）、`rumi config *`、含 `org.rumi.hub` 的 token、`kill`／`pkill`／`killall` 目标含 rumi 或本地 hub PID。
- 写成对象（旧的 `{"commands":[…]}`）、非字符串数组、多余字段，或超过 64 条／单条 128 字符／8 个 `*`，该 lane 整节判为 Broken，工具全部拒绝。
- `permissions.shell`（节顶层）仍是已移除的旧字段，写了照样拒绝；新规则只在 `session`／`task` 里写。

#### task 动作能力面（复用 `task.allow`）

`rumi_task` 展示哪些 action、运行时允许哪些 action，不再单独配置，而是复用 `task` lane 的 `allow` 名单（同一套 glob 匹配）：按 `rumi_task`（整工具）或 `rumi_task/<动作>` 判定。

```json
"permissions": {
  "task": { "allow": ["rumi_task/show", "rumi_task/cancel"] }
}
```

- **不写**：task lane 默认全放行，整个动作目录都展示并允许（`create/promote/list/board/show/wait/reassign/update/link/stop/cancel/pause/delete/resume/start/continue`）。
- **`["*"]` 或 `["rumi_task"]` 或 `["rumi_task/*"]`**：同样全开。
- **精确名单**：只展示并允许匹配到的动作；未匹配的动作被工具明确拒绝（报错指向 `permissions.task.allow`）。要整个关闭工具，把 `rumi_task` 移出名单即可。配置写坏（Broken）时与工具名单一致，全部拒绝。

动作目录的唯一定义在 `src/agent/tools/task.rs` 的 `ACTION_CATALOG`；动作面派生在 `action_surface`，匹配复用 `src/security/perm.rs` 的 `Policy::allow`。每次工具调用现读配置，修改在下一轮生效，无需重启。回读核对：人工用 `rumi config show` 看生效文件，或直接读 `~/.rumi/rumi.config.json` 的 `permissions.task.allow`；程序化核对跑 `cargo test --locked --lib agent::tools::task::tests::task_allow_opens_cancel`。此面不影响 shell 硬拒黑名单（`rumi channel` 子命令已移除，仍一律硬拒）。

目录与正文查找已不做成工具（`search` 已移除）：会话要摸目录或搜文本用 `shell`（需授权）或 `read` 配合 `tool_roots`。

#### 任务通道的聚焦清单

只让任务通道做「读写交付 + 记账」时，按下面填：

```json
"permissions": {
  "task": {
    "allow": [
      "read", "write", "edit",
      "rumi_note", "rumi_task"
    ]
  }
}
```

| 留下 | 理由 |
|---|---|
| `read` / `write` / `edit` | 交付物读写，任务里唯一的文件出口 |
| `rumi_note` | 随手记录，不建卡 |
| `rumi_task` | 建卡、续跑、结案 |

| 不给 | 理由 |
|---|---|
| `shell` | 需要命令时再显式开放；开放后仍受硬拒黑名单与前缀规则约束 |
| `mcp/*` 通配 | 只写 `mcp/<server>/<tool>` 精确项，用到哪条加哪条 |

任务通道仍有硬拒规则兜底，黑名单不随名单放行。

#### 名字匹配规则

- 大小写不敏感、自动 trim（`perm.rs`）。
- `*` 通配可写在任意位置（`perm.rs`），例如 `"rumi_*"`。
- **同义词互认**，写一个顶一组（`perm.rs`）：

| 你写的 | 同时认 |
|---|---|
| `shell` | `bash`、`powershell`、`exec` |
| `write` | `edit`、`patch`、`apply_patch` |
| `read` | `view`、`read_file`、`cat`、`open` |

#### 一份保守起点

```json
"allow": ["read", "rumi_task", "rumi_note"]
```

只读 + 任务卡 + 笔记，不含 `write`／`edit`／`shell`。`read` 默认只在任务 lane 生效，会话要自己查需把 `read` 显式写进 `permissions.session.allow`；要它改代码再加 `write`／`edit`。

#### 执行命令

Rig 会话能否用 shell 由 `permissions.session.allow`（或非空 `shell` 前缀规则）决定；命令仍受硬拒规则限制。升级前请删除 `rumi.config.json` 的 `permissions.shell`，否则该权限配置会被拒绝。仅在确实需要时，才在对应 `allow` 数组里加入 `"shell"`。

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
| `llm` | LLM 网关密钥 | 回落 `llm.json` 的 `key_file` 指的文件 | `src/config.rs` |
| `hub_token` | 本机 hub 口令 | 回落 `{data}/hub.token`，再没有才要 `--token`／`--token-file` | 同上 |
| `github` | 注入环境变量 `RUMI_GITHUB_TOKEN` | 不注入 | 同上 |

口令另有三条通道：`--token TOKEN`、`--token-file FILE`（不进进程参数，`src/client/device.rs`）、loopback 下客户端自动读（`src/client/device.rs`）。`rumi.key` 只排最前。

旧文件 `llm.key`／`hub.token`／`llm.token` 仍在读，新文件优先但旧文件不删（`src/cli/config.rs`）。

### 3.4 Rumi agent 回合后端

最省事：用 `rumi config llm --gateway <URL> --model <MODEL> [--key <KEY>]` 显式配置 OpenAI 兼容网关（写 `llm.json` + `rumi.key` 密钥），或交互运行 `rumi config llm`。本版本不探测本地网关，也没有 `--detect` 参数；未配 `llm.json` 时回合直接报错。所有 agent 回合统一走 Rig AgentRunner，可正常调用工具。本机网关不需要密钥时写入占位密钥 `local`。

| 后端 | 默认选择条件 | 职责 |
|---|---|---|
| Rig 模型网关 | 数据目录存在 `llm.json`（唯一本地执行后端） | 经 `rumi-runtime` 的 Rig-native 模型层调用 OpenAI 兼容网关；网关可以在本机，也可以在远端 |

`src/agent/llm.rs` 是回合入口，`src/agent/model_gateway.rs` 只管网关配置和私网代理提示；所有模型传输统一走 `crates/rumi-runtime` 的 Rig-native 模型层。旧的 headless CLI / JSON-RPC 子进程后端、`runtime.llm_bin`/`RUMI_LLM_BIN` 和 `rumi config llm --bin` 已删除；依赖旧 JSON-RPC 协议的 `command` 执行器也不再受支持。执行的登记方式见 §4.4。

最小 `~/.rumi/llm.json`：

```json
{
  "url": "https://你的网关/v1/chat/completions",
  "model": "你的模型名",
  "key_file": "~/.rumi/llm.key"
}
```

**推荐网关：magpie**：magpie 是聚合多供应商的 OpenAI 兼容网关，本地起一个端点即可被 rumi 当 `llm.json` 用；它对外暴露的模型名形如 `provider/model`、`group/fastest-first`。下载地址、默认端口、密钥获取方式本仓库**未核实**，以 magpie 界面显示为准：`url` 填界面里的 OpenAI 兼容端点，`model` 填界面里的模型名，`key_file` 照上面写。

**可选 MaxQA MCP**：Rumi 不随仓库分发 MaxQA。把可信安装的 `tools` 目录放在 `~/.rumi/runtime/integrations/maxqa/tools`，或设 `MAXQA_TOOLS_DIR` 指向它（目录内如 `app-trace-mcp/app-trace-mcp`）。已有克隆若要从旧版恢复，可执行：

```bash
mkdir -p "$HOME/.rumi/runtime/integrations/maxqa"
git archive 5216808:third_party/max-qa-agent tools | tar -xf - -C "$HOME/.rumi/runtime/integrations/maxqa"
```

按平台选用对应二进制。
用 `scripts/maxqa.py status` 核对路径；已有配置仍引用旧仓内路径的，重新 `scripts/maxqa.py enable <组件名>` 更新配置，再按需重启 Hub。未使用 MaxQA 的环境不需要迁移。

其余键走 `#[serde(default)]`，缺省见 `src/agent/model_gateway.rs` 的 `ChatConfig::default`：

```
url      https://llm-gw.maxiot-inc.com/v1/chat/completions
model    sh-Qwen3.8-Flash-Next-FP8
key_file ~/.rumi/llm.key
context_window_tokens 128000 · reserve_tokens 16384 · keep_recent_tokens 20000
compact_at_tokens 1000000 · keep_head_tokens 4000
history_trim_at_tokens 48000 · tool_result_head_chars 512 · timeout_ms 120000
```

**这个结构体带 `deny_unknown_fields`**：多写一个不认识的键会直接解析失败并点名字段——别照别人的完整配置乱抄。

> `llm.json` 放网关连接与模型参数。rumi 自身参数集中在 `rumi.config.json` 的 `runtime` 节（§3.7）；`llm.json` 里同名 runtime 字段仍认（旧文件回落）。

#### 网关模型路由

在 `llm.json` 可选添加 `model_routing`：

```json
"model_routing": {
  "session": "group/fastest-first",
  "background": "provider/model"
}
```

`session` 用于聊天和前台对话，`background` 用于任务、续跑和后台派发。模型名须是同一网关提供的模型或模型组；没配的 lane 沿用顶层 `model`。选模型不加请求，不换执行器，也不在失败后自动换模型。两条 lane 共用网关连接和上下文预算，预算按所选模型中较小的窗口配置。轮次日志的 `model_route` 记录 lane 和发给网关的模型名。

普通问话由 Rumi 结合会话理解，不根据措辞或单独一个卡号走固定路由。旧 `!rumi` 会话命令已移除，不会转给模型执行。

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
| 只在客户端未传 `--host` 时生效 | 显式 `--host` 直接跳过本节 | `src/cli/mod.rs` |
| 候选链 | 主地址始终在链首，其后 `fallback`；按 (host, port) 去重 | `src/client/device.rs` |
| 本机 fallback 用哪个口令 | 走 `hub.token`，不是主 hub 口令 | `src/client/device.rs` |
| 缺省 | 连 `127.0.0.1:8787` | `src/client/device.rs` |

只支持 `host`／`token` 字符串、`port` 整数（1-65535）、`fallback` 数组；写别的会报「仅支持 …」并指出行列（`src/client/device.rs`）。

在 TUI 输入 `/hub` 可查看当前地址、fallback、可切换服务器和端口探测；探测在后台刷新，再输入 `/hub` 查看结果。「在线」只表示 TCP 端口可达，不代表鉴权通过。成功连过的服务器会记在本机 `hub-history.json`（仅本人可读，含该服务器的口令）并带编号列在 `/hub` 里：用 `/hub <序号>` 切过去，不必重输地址；也可以用 `/hub <host[:port]>` 直接切到新地址，IPv6 指定端口时用 `[addr]:port`。历史只用于手动切换，不参与断线自动回落；删掉这份文件就清空列表。

### 3.7 `runtime` —— 调参，不填就用默认

| 字段 | 缺省 | 管什么 |
|---|---|---|
| `rule_notes_preamble_max_chars` | 5600 | 仅限制大纲、摘要；设为 `0` 则关闭所有模式的注入 |
| `rule_notes_preamble_mode` | `full` | 正文完整注入，不含 frontmatter；也可显式选 `outline` 或 `summary` |
| `rule_notes_section_lead_max_chars` | 0 ＝ 只留标题名 | 仅用于 `outline` |
| `rule_notes_scope` | 空 ＝ 用执行器名 | 实例未设 `rules_scope` 时使用的规则范围 |
| `shell_timeout_secs` | 60（`src/agent/shell_timeout.rs`） | shell 工具默认超时 |
| `shell_timeout_max_secs` | 600 | shell 工具超时上限 |

来源：`src/config.rs`、`src/agent/shell_timeout.rs`。日志上限与任务卡字数提醒字段已移除；日志回收用 `scripts/log-retention.sh`（见维护手册）。

规则笔记按 `rules.inject` 列出的前缀决定注入形态：缺省 `Rule-` 全文注入、`A-` 只把 summary 放进常驻目录；`R-`、`P-`、`Archive-` 默认不注入。对列入注入表的篇，只注入当前执行器匹配的笔记和显式全局项：用 frontmatter `scope: worker-a,worker-b` 指定执行器（优先于文件名中的域推导），用 `scope: global` 标记所有执行器共用；无法判断归属的旧笔记不自动注入，仍可查询和阅读。

**座位的常驻口径有两个来源**：执行器所在设备的 `executors/<id>/duty.md`（职责正文，设备入会时随执行器摘要上报给 Hub，每轮前置注入）和按 `rules.inject` 注入且 scope 匹配的规则/口径笔记。`id` 是本轮执行器名，房间座位名就是它（`mac`、`dws`），不一定是 `rumi`——文件名推导出的 scope 是 `rumi` 的笔记（如 `Rule-Rumi-xxx`）对 `mac` 座位不生效，除非 frontmatter 写了 `scope: global` 或包含 `mac`。duty 只读文件、不需要 `executor.json`（`src/executor/duty.rs` 的 `load`／`executor_prompt`），执行器由设备持有、Hub 只在内存保存上报表。两者都没有时这个座位没有任何常驻口径，每次都要现查身份与手册，轮次自然多。外部 CLI 的固定配方放 duty（例如设备上的 `executors/dws/duty.md`），长期结论与事项才写笔记。

**`deny_unknown_fields` 只作用在自己身上**：字段名打错只让 `runtime` 整节回落，不会把连接参数一起判死（`src/config.rs`）。

### 3.8 几个「不并进来」的独立文件

不是 rumi 的配置语义，各管各的，**不要往 `rumi.config.json` 里塞**（`src/config.rs`）：

| 文件 | 是什么 |
|---|---|
| `mcp.json` | Hub 本机的会话 MCP 服务器清单；设备侧同名文件用于任务运行环境（任务执行端本地读取，Hub 不再下发任务 MCP 配置）。文件权限 `0600`。`mcp-configs.json` 已移除 |
| `linked-devices.json` | 设备名单与 roles（`src/client/device.rs`）；MCP server 能力改由设备入会 `ClientMsg::Executors` 在线申明 |
| `hub.token` | 旧口令文件，`--token-file`／runner `--service`／客户端候选链仍在读，保留回落 |

`mcp.json` 覆盖顺序：`{data}/mcp.json` 已存在直接用；否则看 `RUMI_MCP_CONFIG`，命中即复制进来。所以 `RUMI_MCP_CONFIG` 只是**首次导入来源**，不是每次运行的覆盖。首次初始化不再扫描本机其他客户端的 MCP 配置。

### 3.9 `prompts` —— 可调提示词文案

`{data}/rumi.config.json` 的 `prompts` 节把提示词里可调的句子收进配置：提示词模块只留装配骨架（分区顺序、动态字段、机器协议），改文案不用重新编译、不用重启，下一次装配就生效（`src/prompts/texts.rs` 每次现读）。缺省就是内建那六句。

| 字段 | 管什么 |
|---|---|
| `task_tool_guide` | 接卡侧内置工具速查（task lane 开场那段「## 工具选择」） |
| `interactive_acceptance` | 交互类改动（输入框、粘贴、TUI）必须实机操作一次可见现象那句验收要求 |
| `delivery_dispatch` | 有 dispatch 的卡：基线与回执、收工 TODO 写回格式 |
| `delivery_plain` | 无 dispatch 的卡：交付格式句 |
| `self_check` | `RUMI_SELFCHECK`／`RUMI_COMMIT` 协议骨架前接的自检句 |
| `create_reminder` | 新建任务缺三要素（或撞在途卡）的提示模板，`{verb}` 与 `{reasons}` 由代码填入 |

- **整表生效**：写了 `prompts` 就要写全六条；缺字段、空串、多写字段都算非法，非法时整表回退内建缺省并在日志提示一次，不做逐条回填。
- 机器协议（`RUMI_SELFCHECK`、`RUMI_COMMIT` 的 JSON 形状，以及 `RUMI_CONCLUSION`、`TASK_CONTROL_EXIT`）留在代码里，不进配置。
- 同层的 `rules.inject`（笔记哪些前缀全文注入、哪些只给目录）见 §4.7；那节缺省是 `Rule-` 全文＋`A-` 目录。

### 3.10 每节怎么验

| 想验 | 怎么验 | 期望 |
|---|---|---|
| `permissions` 生效 | `rumi config show` + 运行日志里的 `describe` 一行 | 出现「只放行：…」而不是「全部放行」 |
| 会话遵守权限 | 未授权 `shell` 时要求跑命令 | 不执行；按需授权或派单 |
| `shell` 写坏 | 临时把 `session.shell` 写成 `[1,2]` | 全部工具被拒，日志出现「数组里只能写字符串」 |
| 密钥 | `rumi config show` | `密钥 hub_token：rumi.key` |
| LLM | 起一次对话 | 起来了就说明连接参数对 |

---

## 四、功能说明

**总览**：Hub（`rumi serve`）维护权威任务账本，负责派单、记账、收尾与判停；Rumi TUI（`rumi --edit`）和 Rumi runner（`rumi runner`）是可插拔执行器。任务卡＝目标＋TODO，三态 `todo`/`doing`/`done`。建卡只要求目标正文，`dispatch` 坐标可选（传了就校验结构）；建卡入口有两道提醒：目标正文缺「改什么／交付物／怎么验收」或与在途卡标题/目标高度相似时，先回 `phase=needs_confirm` 提示不落卡（列缺失项与相似在途卡），同参数加 `confirm=true` 再调一次才落卡（不硬拒，旧调用不传 `confirm` 照常建卡）；旧 `acceptance` 仍可传但不再作门禁，只并入正文作「核对参考（原验收项）」。执行结束 ≠ 结案：TODO 全了结或回执结构化声明无事可做时 Hub 直接结案。长期规则落在笔记（`rumi_note`），定时定义由 Hub 调度器读取。

下面十节是明细，按「架构 → 部件 → 任务卡 → 工具面 → lane → 定时任务 → 笔记 → 旧任务迁移 → 跨机 → CLI」排列，各自成表，按需要跳着查即可。

### 4.1 架构总览

Rust 编写，单二进制 + 一个核心库 `rumi-core`（线协议 + TCP 客户端）。整体形状（一个 Hub、三种本机姿态）、crate 与模块依赖方向、落盘数据布局不在本文复述，见[架构主文档](ARCHITECTURE.md) §1–§3；逐文件职责与关键类型见[分册索引](ARCHITECTURE.md#6-分册索引)。

### 4.2 部件与类型分层

Hub（`rumi serve`）、桌面端（`rumi --edit`）、runner（`rumi runner`）各管什么、执行位置怎么决策，见[架构主文档 §1](ARCHITECTURE.md#1-整体形状一个-hub-控制平面多种执行姿态)；启动命令见 §2.2 与 §4.10。

存储、调度和线协议是不同层的类型（`TaskRecord`/`Job`/`Task`、`CronDef`/`CronItem` 等），分层归属与依赖方向见[架构主文档 §2](ARCHITECTURE.md#2-crate-与模块依赖方向)与[账本分册](architecture/06-ledger.md)。改字段时先弄清谁需要它，不必每层都加。

任务列表快照只带列表要用的字段：已结案卡的 `steps`、`goal` 不进周期推送，客户端打开详情时用 `ClientMsg::TaskDetail` 取一次。整表快照会被每条进度触发，历史卡越厚，广域上行越容易被它占满。

### 4.3 任务卡：从建卡到结案

| 阶段 | 谁做 | 关键点 |
|---|---|---|
| 建卡 | `rumi_task create` | 只要求目标正文（`text`）；`assignee` 指定执行器或设备目标；`dispatch` 坐标可选（传了就按账本口径校验）。目标正文缺「改什么／交付物／怎么验收」或标题/目标与在途卡高度相似时，回执返回 `needs_confirm` 提示并列出相似在途卡，同参数加 `confirm=true` 重调才落卡（不硬拒；同事项优先 `action=continue` 续原卡） |
| 执行 | 认领任务的执行器 | 按任务卡交付并回执；代码任务一任务一 worktree（由 shell 自行创建，Hub 不自动建/回收），改动只落在 worktree 内；收工前把每条 TODO 写回：`completed` 带摘要，或 `no_change` 附理由和依据 |
| 收尾 | Hub | job 终态只代表本轮执行结束，卡停在 `doing` 等收尾条件：TODO 全了结，或回执结构化声明无事可做（`RUMI_SELFCHECK.no_change`）；满足即直接结案（`done`），不另起推理、不补差续派；未了结的卡可继续、改派或追加要求 |
| 待拍板 | 提出人 | 执行端失联且自动重试未恢复时卡落 `todo` 并置 `owner_decision`：`stop` 结案，`start`／`resume`／改派／追加要求继续。底栏只出三枚徽标：`warning N`（等你拍板、受阻、停着且步骤里有失败/跳过）、`error N`（异常信号）、`doing N`（在跑，在跑优先于「有失败/跳过步骤」）；数量为 0 的不显示，顺序固定 warning → error → doing |

Hub 用一次任务快照写入同时保存本轮结论、折叠后的步骤和调度字段。`log/task` 保存任务现状，`log/jobs` 保存执行批次，`hist.json` 保存会话历史；批次查询优先取完整的执行终态，缺行、不完整或有更新的旧历史才参与恢复。旧文件无需迁移。

派单提示词里直接带仓库根 `AGENTS.md` 原文：执行端 `cwd` 落在 Git 工作树里且仓库根有该文件就注入（带不带 dispatch、是不是 `worktree:` 交付都带）；正文追加在既有要点之后，**不占用开场 8 KiB 预算**，超过 8 KiB 按字节截断并标出截断位置（行号与字节）；不在代码仓库里的卡不注入。

例如 `dispatch: {"input":{"reference":"fixtures/orders.csv","version":"v2"},"output":{"reference":"reports/orders.csv","subject":"首行字段"}}`（可选；`worktree:` 前缀的坐标按执行工作目录解析，不再有 Hub 登记的 worktree 根目录）。

`rumi_task show` 默认返回不超过 8 KiB 的摘要。需要原文时指定 `detail`（如 `events`、`steps`、`result` 或 `delivery_result`）；有 `next_offset` 就用它续读。`format=json` 的各页需先拼接 `content` 再解析。

没卡号先在桌面任务列表找卡。查卡可用卡号、关联执行号或当前派单批次号；长期引用请用卡号。`rumi_task create` 通过 `assignee` 指定已登记执行器或已知设备目标；标题无需写执行器前缀。卡片追问栏可直接发送 `/reassign <执行器> [交接说明]`；运行中的卡须先停止并确认退出。改派命令不作为原任务追问执行，`rumi_task show` 摘要可查最近改派结果。

续跑或追加要求后，若任务需回到 Rumi 协调，Rumi 按原目标、已有结果和本轮补充交接未完成部分，不要求从头重做。

### 4.4 执行器与工作台工具

**执行器（executor）是谁接任务；执行端（runner）是任务在哪跑。** `rumi` 是内置执行器；其他执行器有自己的 ID、职责和规则范围。建卡或改派用 `assignee` 指定执行器；只有需要绑定具体设备时才写 `owner/device/agent`。Hub 负责选运行位置；登记名单不代表执行端已在线。协议和既有卡片里的 `runner` 字段是历史命名，记录指派目标，不代表实际运行设备。

执行器由设备持有：每台设备（含 Hub 本机）在自己的 `{data}/executors/<id>/executor.json` 登记（id、display_name、description、usage、rules_scope、local、archived），职责正文 `duty.md` 同目录；入会后由客户端发 `ClientMsg::Executors` 上报摘要（含 MCP server 名）；Hub 只存内存投影、不落盘、不跨设备同步。寻址用 `owner/device/<executor>`，裸名仅在唯一宿主（在线设备上报或 Hub 本机）时可用，多设备同名报歧义；设备断线后其执行器自动从名单消失。

`local: true` 的清单由 Hub 在本机用 §3.4 的回合后端运行；其余由在线设备上的 runner／TUI 承接。跨机命令走 `shell ssh`。旧的外部 process/Python 适配器、`rumi executor` 子命令、`rumi_executor` 工具、TUI `/executor new` 与 `executor_action/*` 权限均已移除。

**内置工作台工具只有三个**（`src/agent/tools/mod.rs` 的 `tool_exists_in_system`；Rig 原生工具只有 `read`／`write`／`edit`／`shell`，外部能力经 MCP）：

| 工具 | 管什么 |
|---|---|
| `rumi_task` | 管理任务卡：建卡/升卡、列卡/看板、查详情、等待、改派、改卡、挂链接、停/暂停/取消/删除、恢复/启动/继续；建卡/升卡缺三要素或撞在途卡先回提示，`confirm=true` 才落卡 |
| `rumi_note` | 持久笔记与长期规则，根固定 `{data}/notes/`，不越出笔记目录 |
| `rumi_cron` | 对话管理定时任务：list/show/create/update/run/dry/pause/resume/delete；写操作经 Hub 归属鉴权 |

旧 `rumi_plan` 不再注册；旧计划上报文件 `log/plan/<job>.json` 只做单向兼容映射，历史步骤仍可查。旧的 `rumi_skill`、`rumi_reach`、`rumi_dsbot` 已移除：技能手册不再注入开场，跨机改用 `shell ssh`，旧 DS-Bot 集成不再存在。

### 4.5 两条 lane 与权限

| lane | 拿到什么 | shell |
|---|---|---|
| **会话 lane**（chat／foreground） | 按 `permissions.session.allow` 下发工具（缺省安全默认仅 `rumi_task`／`rumi_cron`，不含 `read`／`write`／`edit`／`shell`／MCP：排障与改码建卡交执行器；写进 `session.allow` 即可开放）；如允许 `rumi_note` 可直接写笔记 | 需显式授权 `shell` 或非空 `shell` 前缀规则 |
| **任务 lane** | 按任务权限开放执行工具 | 默认策略，仍受硬拒限制 |

查任务用 `rumi_task`。`show` 按 `task_id` 查账本状态、历史和产物。兼容入口 `tasks`（别名 `list`）列 Hub 当前可见的在途任务：不传 `channel` 查全部，传执行器 ID 或 `owner/device/agent` 筛选。可按任务卡限定，并用 `page` / `size` 分页。

会话名单要开放任务查询，请加入 `rumi_task`；只查任务时不需要 `shell` 或 MCP。

任务工具只向模型声明当前动作目录（`create`/`promote`/`list`/`board`/`show`/`wait`/`reassign`/`update`/`link`/`stop`/`pause`/`cancel`/`delete`/`resume`/`start`/`continue`）。旧会话的找卡、控制请求及 `from`、`to`、`priority`、`resources` 参数仍兼容；历史卡和回执无需迁移。

普通会话仍会压缩上下文，不按时长自动转卡。房间 `@` 清单只显示 `@rumi` 和已登记执行器，不混入在线人员或设备。点名执行器后，会话模型结合上下文直接回答、澄清或建卡派发。原卡改派用 `/reassign <执行器>`；普通文字作为追问，不触发这些控制操作。历史遗留、现行代码不读写：旧复核/验收回执链路与 `/verify` 已移除，历史回执保留。

同一发起人、同一房间、同一执行者的文本追问，优先插入当前 Rig 会话的下一次推理，不另起并行轮次。当前轮结束前未确认注入的追问合并续接一次；带图消息保留原图，等同一会话空闲后再执行。

### 4.6 定时任务

| 要点 | 事实 |
|---|---|
| 到点做什么 | 先过观察门槛，再决定是否派执行；到点排入独立的 cron 执行槽走同一套执行与收尾，**不创建任务卡**，运行与结论记在 `log/cron`；有真实业务推进时凭结构化 `progress` 交后续任务卡或输出笔记 |
| 改定义 | 对话用 `rumi_cron`（create/update/delete 等，经 Hub 归属鉴权），TUI 定时面板是同一能力的查看/操作入口。业务步骤写在 `card` 下，观察门槛写在顶层 `watch` |
| 创建校验 | 新建落盘前先做静态干跑校验：卡标题/目标、步骤自洽、`machine` 与本机匹配、执行器已登记且非会话专用。不通过即创建失败并带原因，不落盘、不启用；校验不派发执行、无真实副作用。执行器会话内的工具面无法静态证明，首次 `run`/`dry` 仍是最终确认。覆盖已有 id 的更新沿用原校验 |
| 机器归属 | `machine` 可省略，缺省即本机，不需要手填名字；跨机才显式填机器名，与本机名精确比对（忽略大小写和首尾空白），本机名取 `RUMI_MACHINE`、macOS 电脑名、`hostname` 及短名 `hostname -s`。名字对不上时到点记一条 `failed` 运行并带原因，按 `on_fail` 通知／自动暂停，界面显示「有问题」，不静默跳过 |
| 手动运行/试跑 | `run`/`dry` 对 `machine` 缺省或绑定本机的 Cron 生效，显式绑定他机时回「这条只在「X」执行，本机不跑」。`run` 是手动正式运行；`dry` 仍派一轮执行，但只做标了 dry 的步骤、只出清单和分析，不改数据、不建分支、不开 PR，不消耗观察基线、不能报 `progress`。上次运行未结束且 `on_overlap=skip` 或带 `watch` 时先拒绝 |
| 生效范围 | 定义改动只影响后续派发；老定义不按名字自动改写 |
| 排队 | cron 走自己的执行槽，任务线上有卡在跑也照常到点派（不记 skipped，也不看任务线忙不忙）；槽位满或执行器不在时延后补跑；带观察门槛的同一 Cron 不并跑 |
| 单轮时间预算 | 单轮超预算时 Hub 强制收尾本轮，收尾结论写明超时与已到进度（已到进度取本轮最新状态行），并摘掉本轮执行，下一轮照常到点触发，不再被 `on_overlap=skip` 连续跳过。`time_budget_minutes` 可显式设分钟数；缺省按节拍自动取 70%（每 10 分钟 → 7 分钟，留 30% 收尾余量）。从实际开跑起算，排队等待不计入；超时轮记 `failed`，按 `on_fail` 规则计入连续未推进 |
| 清理 | 先归档再移除，导出到 `log` 并写索引 |

跟进类 Cron 用 `watch.task_ids` 指定任务编号，用 `watch.notes` 指定已有待决或生产端证据笔记。Hub 比对卡状态、回执结果、阻塞及笔记内容，不拿时间戳、轮次、步骤和工具事件充当变化。不要把本轮自己写的跟进账本放进输入或交付输出。只在 MR 等外部系统可见的变化，通过 `watch.recheck_minutes` 定期全查（例如 120；`0` 关闭）；人工运行或试跑也可查，试跑不消耗基线。输入缺失或不可读算失败，不算无变化。

串行派单的 Cron 可设 `watch.follow_latest_task: true`。Hub 自动观察该 Cron 最近一张有成功建卡回执的业务卡，无须每次换卡后改配置。卡状态或结果变化后，下个计划时刻会复查；卡没变化则不派发，除非到了 `recheck_minutes`。仅开启此选项时，首张业务卡产生前仍按原排期巡检。该选项不会取消任务或自动结案。

例如，为既有跟进配置启用门槛（先换成真实编号和笔记名，并把旧的「每轮更新账本」改成「有变化才更新」）：

```json
{"action":"update","id":"c-EXAMPLE","patch":{"watch":{"task_ids":["TASK-ID"],"notes":["P-产品待决"],"recheck_minutes":120}}}
```

旧 `self_heal` 定义已停用，即使同时配了 `watch` 也不再派发或恢复排队运行；历史记录仍可查。若仍需巡检，请另建普通 Cron 或 `watch` Cron。历史遗留、现行代码不读写：旧词云审批与 Loop 意图已随琢磨退役移除。

派发时会列出**本轮**已登记的输出笔记。仅核对时，用 `checked` 留下结论和证据，不把例行账本报为 `progress`；试跑不能报 `progress`。

看板分「已检查／无变化／有推进／受阻」；连续相同的无变化合并展示。「有推进」需要本轮新任务创建回执与卡片，或 `watch.output_notes` 列出的业务输出实际变更并有本轮写入回执。结构化结论同时写清证据和下一步。普通文本结论不能证明推进，任务卡仍按自己的收尾机制走。

### 4.7 笔记与长期规则

- Notes 页按本机日期和最后修改时间筛选普通笔记：「活跃」是今天，「以前」是更早。规则和归档仍独立；`/` 搜索跨全部分类。
- 历史遗留、现行代码不读写：旧 Mulling 页、`Ctrl+R` 词云与 Loop 意图已随琢磨退役移除；旧 `ruminations/` 文件保留但不再生成或读取。
- `rumi_note` 是**笔记与长期规则的唯一入口**，根固定 `{data}/notes/`，不越出笔记目录。
- 不要写进执行器身份的短字段或 `executors/<id>/duty.md`（那是执行器提示词本体，不是笔记）。
- 五类前缀：`Rule-`（硬规矩，全文注入）、`R-`（参考资料，不注入）、`P-`（项目）、`A-`（长期口径，注入 summary 作索引）、`Archive-`（归档，不注入）。
- 注入哪些前缀、全文还是目录，由 `{data}/rumi.config.json` 的 `rules.inject`（`[{"prefix":"…","mode":"full|summary"}]`）决定，缺省 `Rule-` 全文＋`A-` 目录；要调注入口径改配置，不改代码。
- `edit` 成功回执带 `bytes` 与 `sha256`；失败回执（版本冲突／原文未找到／出现多次／缺 `expected_sha256`）一律带当前字节数、`sha256` 与**目标区首行**（命中处所在行，未命中时取最相近行），用来分清「被别的执行器改掉」与「自己抄错原文」。
- 整篇搬进 `notes/Archive-*/` 的笔记，`get` 会回退到归档目录返回正文并标 `archived`／`archived_in`／`hint`（「已归档于 <路径>」）；同名多份只报位置，不替调用方猜。归档目录只读，`edit`／`rename`／`delete` 不动归档目录。
- 单篇硬上限 32KB（超过即拒），篇数硬上限 500；规则笔记注入另受 `rule_notes_preamble_max_chars` 上限约束。

### 4.8 旧任务迁移

旧内置适配器与 `rumi_executor` 工具已移除。旧卡的执行标记、会话引用和回执留在任务快照；未完成的旧卡不自动派发，也不会回退到其他执行端。已交付的旧卡仍可在原卡查看回执与收尾。先在原执行系统确认没有未结的执行，再用已登记的执行器另建任务。任务外链用可访问的 URL，不重建厂商地址。

### 4.9 设备与跨机

桌面聊天的「Hub 已收件」表示消息已写入 Hub 历史，不代表执行成功。短暂断线（30 秒内）重连到同一 Hub 进程且账号不变时，只补发没收到回执的消息，并沿用原消息 ID；已收件的消息不会再次派发。Hub 重启、换 Hub 或账号、等待超时后，不自动重发，先核对历史再手动发送。

`/clear` 清空房间聊天记录（只清房间，不删审计归档）。

- 只认两类设备：Mac 存 rumi 自身，非 Mac 存业务。
- 本机和跨机执行器走同一套握手：认领→执行→回执→收尾→记账。
- 会话里到另一台机器直接用 `shell ssh`（需授权 `shell`，或在任务 lane 里执行）；派单用 `rumi_task create`（`assignee` 填 `owner/device/executor` 或目标设备标识）。
- hub 不是 HTTP，判端口用 `nc -z`，不要 `curl`。
- 设备表在 `linked-devices.json`，用 `rumi device role set/add/remove` 设置设备通用职能标签；旧 Tailscale 同步与 `rumi_reach` 已移除。

### 4.10 CLI 子命令

顶层入口只有 `serve`、`runner` 两种运行形态与六个子命令（`src/cli/mod.rs` 的 `entry_command`）：`update`、`__reload-hub`、`config`、`send`、`result`、`device`。`rumi --version`／`-V` 显示版本，`rumi --help` 打印帮助；无子命令进入 TUI。

```bash
rumi serve              # 启动 Hub（前台）
rumi --edit             # 连接桌面端（可编辑；--chat 只聊天）
rumi runner             # 无界面执行端；--service launchd|systemd 打印服务定义
rumi send [选项] TEXT   # 派发任务，默认等待执行完成
rumi result <id>        # 读取房间长回复全文
rumi config show|init|llm
rumi device list|status|role
rumi update             # 拉取 origin/main、编译并原子安装（默认不重启后台服务）
```

`rumi service`、`rumi worktree`、`rumi channel`、`rumi executor`、`rumi notify`、`rumi open`、`rumi config migrate` 等旧子命令已移除；`rumi worktree land` 不再存在，代码任务按 AGENTS.md 用 git 手动合入。

**TUI 斜杠命令**（`src/client/tui/commands.rs` 的 `COMMANDS`）：`/name`、`/hub`、`/stop`、`/tools`（别名 `/debug`）、`/clear`、`/reconnect`、`/restart`（只重启当前 TUI）、`/reload`（空闲后重载旧版本本机 Hub 和当前 TUI，不编译）、`/update`（拉取主线并原子安装新版本，默认不重启）、`/quit`（别名 `/q`）。旧 `/executor`、`/compact` 等已移除。

**人工通道维护已移除**：`rumi channel <cron|reach>` 不再存在；对话里管理定时任务走 `rumi_cron`。

---

## 五、FAQ

### Q1 不配 `permissions` 会怎样

分 lane：任务 lane 不加名单限制（`Policy::AllowAll`）；会话 lane 用安全默认名单 `rumi_task`、`rumi_cron`（不含 `read`／`write`／`edit`／`shell`／MCP），要开放就显式写进 `permissions.session.allow`。

### Q2 配错 `permissions` 会怎样

**全拒绝**，不是「回落」。`Policy::Broken`（`perm.rs`）。改之前先备份，改完看 `rumi config show`。

### Q3 配了 `shell` 但会话里还是没 shell

会话不会下发 shell；需要执行命令时建任务，并在任务的有效名单里允许 `shell`。

### Q4 报「不可更新字段 steps」

人工更新定时定义时，可在 `patch.card` 中写任务步骤，例如：

```json
{ "card": { "steps": [ … ] } }
```

`id`／`created_by`／`runs`／`next_run` 等运行期字段受保护。

### Q5 任务卡总是完不成、停在 doing

先说结论：**没有独立收尾判断，也不再走旧逐项验收（历史遗留、现行代码不读写）**。卡停在 `doing` 只表示收尾条件还没满足：TODO 要全部了结（`completed`／`skipped`／`no_change`），或执行器在回执里用 `RUMI_SELFCHECK.no_change` 结构化声明本轮无事可做；两者满足之一，Hub 就当场把卡结案（`done`）。执行端失联且自动重试未恢复时卡落 `todo` 并置 `owner_decision`，等提出人拍板（`stop` 结案、`start`／`resume`／改派／追加要求继续）。

若卡不动，按顺序查：

1. 卡上 TODO 是否还没写回 → 执行器收工前要把每条 TODO 写回（`completed` 带摘要，或 `no_change` 附理由和依据）；只在回执里说「无改动」不算了结。
2. 执行端是否还在线 → `rumi_task show` 看状态与回执；断线后可按提示继续、改派或追加要求。
3. 旧 `acceptance` 字段还在也无妨：它不再作门禁，只并入正文作「核对参考（原验收项）」。

### Q6 cron 不跑，一直「上次运行未结束」

`busy()` 只看最新一条 run 是否 `Started`。卡暂停后 run 停在 `started`，就会交替出现「跳过／再跑」。排查看这条 run 的 `ended_at` 是否为 0。

### Q7 agent 起不来

Rumi agent 没找到回合后端：确认数据目录存在有效 `llm.json`（§3.4）；本版本不再支持 headless 命令后端。

### Q8 磁盘一直涨

先看 `docs/MAINTENANCE.md` 的清理安全性表。`runtime` 节的 `log_total_max_bytes`（缺省 200 MiB）管 `log/` 总量：Hub 启动与每日清理时超限就按类回收最旧的可删数据（`log/out` → `log/t-archive` → `log/archive` → 一天前的 `log/t` 整轮 → `log/plan`，仍超再截尾 `log/index`）；任务、聊天、队列等需保留数据不回收。轮次级上限 `turn_log_active_max_bytes`、`turn_log_archive_max_bytes` 仍独立生效。`log/cron` 随定时任务数增长，要靠人看。

### Q9 `rumi.key` 里的 `github` 改完要不要重启

**未核实**是否每轮重读注入环境变量。改完最稳的做法是 `/restart` 一次。

### Q10 报错对照表

| 你看到的 | 什么意思 | 怎么办 |
|---|---|---|
| `rumi.config.json 的 X 节无效（…），X 节回落 …` | 这一节坏了，**别的节正常** | 按提示修这一节，别动别的节 |
| `rumi.config.json 整份格式不对（第 N 行第 M 列）` | JSON 语法错 | 按行列改，通常是多了逗号 |
| `X 节：rumi.config.json 与 X.json 同时存在，以 rumi.config.json 为准` | 新旧都在 | 想用旧的就删掉新文件里这一节 |
| `已拒绝工具调用：permissions 配置无效（…）` | permissions 节写错 → 全拒 | 修 `rumi.config.json` 的 permissions 节；**整节不写反而不会这样**（缺＝按 lane 默认） |
| `allow 超过 64 条`／`单条规则超过 128 个字符` | 超上限 | 拆成更宽的 `*` 模式 |
| `缺少 allow 数组` | 对象里没有 `allow` | 要么 `{"allow":[…]}`，要么裸数组 |
| `shell 必须是对象，形如 {"commands": [...], "scripts": [...]}` | `shell` 写错类型 | 改回对象 |
| `当前执行会话未启用该工具` | 当前不在执行路径或工具未启用 | 建卡派给启用工具的执行者 |
| `不可更新字段 X` | 定时定义更新写了不支持的字段 | 核对 `patch.card` 与运行期字段，见 Q4 |

### Q11 九个最容易踩的

1. **不配 `permissions` ＝ 全放行**，不是「更安全」。
2. **配错 `permissions` ＝ 全拒绝**，不是「回落」。改之前先备份。
3. **`"git"` 一条等于放行 `git push`**，必须写 `"git status"` 这种带子命令的。
4. **`scripts` 是整行逐字比**，参数多一个空格都不匹配。
5. **会话 lane 的 shell 需要两处都有**：`allow` 里有 `shell`，且 `shell` 子键存在。
6. **`llm.json` 使用 `deny_unknown_fields`**，抄别人的完整配置最容易在这里炸。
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

