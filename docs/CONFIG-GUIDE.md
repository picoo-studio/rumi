# rumi 配置指南（从零配好）

给第一次配 rumi 的人：按顺序填两个文件，每步都能自己验证。
每条都标了仓库内来源（`文件:行号`）。**本文按源码写入，未经实机逐条跑过**；与 `docs/ONBOARDING.md` 冲突时以源码为准。

> `ONBOARDING.md` 讲「怎么把它跑起来」（依赖、编译、四条命令）；本篇只讲「怎么把配置填对」。
> 架构、任务卡、AIDE、cron 用法见 `README.md` 与 `agents/*.md`。

---

## 零、先记住三条

| 条 | 事实 | 来源 |
|---|---|---|
| 只有两个文件 | 配置全在 `{data}/rumi.config.json`，密钥全在 `{data}/rumi.key` | `src/config.rs:36-38` |
| 逐节独立 | 某节写错只让这一节失效，别的节照常；不会整份炸 | `src/config.rs:9-11` |
| 改完即生效 | 每次读都重开文件，不缓存；**不用重启**（除个别项，见 §七） | `src/config.rs:10` |

`{data}` 默认 `~/.rumi`。优先级：`--data DIR` > `RUMI_DATA` > `$HOME/.rumi` > `./data`（`src/cli/mod.rs:911-928`）。

`rumi.config.json` 的五个节：`permissions`、`prefer_hub`、`notify`、`aide`、`runtime`（`src/config.rs:31-37`）。
`rumi.key` 的三个键：`llm`、`hub_token`、`github`（`src/config.rs:309`）。

**新手第一个动作**：

```bash
rumi config show
```

它逐节告诉你「哪份文件在生效」（`src/cli/config.rs:20-23`），输出形如：

```
permissions 节：内建默认
prefer_hub 节：内建默认
notify 节：内建默认
aide 节：内建默认
runtime 节：内建默认
密钥 llm：未配置
密钥 hub_token：未配置
密钥 github：未配置
```

「内建默认」＝这一节没配，行为见下面各节。

---

## 一、最小可用配置（5 分钟版）

先求能跑，再逐节加。把下面两份文件写好，其余节全部留空也能用。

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
rumi config show      # 应显示 permissions 节：rumi.config.json / 密钥 hub_token：rumi.key
```

这两份到位就够了：**工具被白名单管住，hub 有口令**。下面 §二～§七是按需加的。

---

## 二、`permissions` —— 最该认真填的一节

### 2.1 三种状态，差别很大

| 写法 | 结果 | 来源 |
|---|---|---|
| 整节不写（也没有 `permissions.json`） | `Policy::AllowAll`：**工具调用全部放行** | `src/security/perm.rs:97`、`:112` |
| 写了且能解析 | 只放行 `allow` 里的名字或 `*` 模式 | `perm.rs:99-106` |
| 写了但解析失败 | `Policy::Broken`：**全部拒绝**，不会退回全放行 | `perm.rs:105-118` |

**「不配」比「配错」危险**：不配是全开。所以第一节就该填。

### 2.2 形状与上限

```json
"permissions": { "allow": ["read", "write"] }
```

也可以直接写裸数组 `["read", "write"]`（`perm.rs:801-803`）。上限：**64 条**、单条 **128 字符**、单条最多 **8 个 `*`**（`perm.rs:29-32`）；超了判 `Broken`。

### 2.3 名字匹配规则

- 大小写不敏感、自动 trim（`perm.rs:1025-1027`）。
- `*` 是通配，可写在任意位置（`perm.rs:1031-1063`），例如 `"rumi_*"`。
- **同义词互认**，写一个顶一组（`perm.rs:974-993`）：

| 你写的 | 同时认 |
|---|---|
| `shell` | `bash`、`powershell`、`exec` |
| `write` | `edit`、`patch`、`apply_patch` |
| `read` | `view`、`read_file`、`cat`、`open` |

### 2.4 一份保守起点

```json
"allow": ["read", "search", "list", "rumi_task", "rumi_plan", "rumi_note"]
```

只读 + 任务卡 + 笔记，不含 `write`／`edit`／`shell`。想让它改代码再加 `write`。

### 2.5 `shell` 子键：会话里能跑什么（新能力）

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
| ⚠️ `git` 必须带子命令 | 只写 `"git"` 会放行 `git push`（条目几个词就只比几个词） | `perm.rs:294-303` |
| `scripts` 怎么比 | **整条命令行逐字相等**，且最后一个词必须以 `scripts/` 开头、不许含 `..`／`/` 开头／`~` 开头 | `perm.rs:305-321` |
| 条数上限 | `commands`、`scripts` 各 64 条、单条 128 字符 | `perm.rs:875-899` |

**一律硬拒（写在白名单之前，与白名单无关）**（`perm.rs:253-291`）：

| 拒什么 | 为什么 |
|---|---|
| 反引号 | 里面的内容会先被执行 |
| `$`（含 `$(`） | 变量展开／命令替换会跑出白名单 |
| `>` `<` | 重定向会写文件／读工作区外 |
| `sh`／`bash`／`zsh`／`dash`／`ksh`／`env`／`xargs`／`eval`／`sudo`／`nohup`／`find` | 解释器与包装器，能间接执行任意命令 |
| 引号／转义不闭合 | 核不了白名单，不猜 |
| 路径参数出工作区 | 与 read/write 的 `confine` 同界（`perm.rs:322` 起） |

**没配 `shell` 子键时**：会话里根本没 shell 工具（`tools/mod.rs:209-212`），要跑命令得建卡转任务 lane。任务 lane 一直有 shell，只过旧黑名单，不受本节影响。

**写坏会怎样**：`shell` 不是对象、值是数字数组、超上限 → 整份 `permissions` 判 `Broken`，**全部工具拒绝**（`perm.rs:865-899`）。所以改这一段之前先备份。

---

## 三、`rumi.key` —— 三个密钥

```json
{
  "llm": "LLM 网关密钥",
  "hub_token": "本机 hub 口令",
  "github": "GitHub 令牌"
}
```

| 键 | 作用 | 缺失时 | 来源 |
|---|---|---|---|
| `llm` | LLM 网关密钥 | 回落 `llm.json` 的 `key_file` 指的文件 | `src/config.rs:309` |
| `hub_token` | 本机 hub 口令 | 回落 `{data}/hub.token`，再没有才要 `--token`／`--token-file` | 同上 |
| `github` | 注入环境变量 `RUMI_GITHUB_TOKEN` | 不注入 | 同上 |

```bash
chmod 600 ~/.rumi/rumi.key
```

- 值不会进日志、不进报错，报错只说键名与行列号（`src/config.rs:9-11`）。
- 口令还有两条不落盘的通道：`--token TOKEN`、`--token-file FILE`（`src/cli/service.rs:170-176`）。
- 旧文件 `llm.key`／`hub.token`／`llm.token` 仍在读，新文件优先但旧文件不删（`src/cli/config.rs:6-9`）。

---

## 四、LLM：二选一，否则 agent 起不来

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

其余键都有默认值：`context_window_tokens 128000`、`reserve_tokens 16384`、`keep_recent_tokens 20000`、`timeout_ms 120000`（`src/agent/local_model.rs:285` 的 `impl Default`）。
**这个结构体带 `deny_unknown_fields`**：多写一个不认识的键会直接解析失败并点名字段——所以别照别人的完整配置乱抄。

> `llm.json` 里只放连接参数。rumi 自身的参数（日志上限、超时、笔记注入量）已经挪到 `rumi.config.json` 的 `runtime` 节（§七）。

---

## 五、`prefer_hub` —— 只连一台就不用配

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
| 缺省 | 连 `127.0.0.1:8787` | `src/client/device.rs:600` |

只支持 `host`／`token` 字符串、`port` 整数（1-65535）、`fallback` 数组；写别的会报「仅支持 …」并指出行列（`device.rs:609-612`）。

---

## 六、`notify` —— 出站 webhook，可选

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

---

## 七、`runtime` —— 调参，不填就用默认

| 字段 | 缺省 | 管什么 |
|---|---|---|
| `card_goal_max_chars` | 4000（`0` ＝ 关掉检查） | 建卡目标字数提醒线 |
| `turn_log_active_max_bytes` | 50 MiB | 单轮日志活动目录上限，超了自动压缩轮转 |
| `turn_log_archive_max_bytes` | 200 MiB | 归档上限，超了删最旧 |
| `rule_notes_preamble_max_chars` | 5600 | 规则笔记注入块字数上限 |
| `rule_notes_preamble_mode` | `outline` | 注入形态：`outline`／`summary` |
| `rule_notes_section_lead_max_chars` | 0 ＝ 只留标题名 | 每节引导句字数 |
| `rule_notes_scope` | 空 ＝ 全量 | 按执行器收窄注入范围 |
| `shell_timeout_secs` | 60 | shell 工具默认超时 |
| `shell_timeout_max_secs` | 600 | shell 工具超时上限 |

来源：`src/config.rs:39-49`、`src/agent/local_model.rs:140-220`、`src/agent/shell_timeout.rs:9-10`。

**这一节 `deny_unknown_fields` 只作用在自己身上**：字段名打错只让 `runtime` 整节回落 `llm.json`，不会把连接参数一起判死（`src/config.rs:131-136`）。

磁盘吃紧时，先改这两个：

```json
"runtime": { "turn_log_active_max_bytes": 20971520, "turn_log_archive_max_bytes": 104857600 }
```

（20 MiB / 100 MiB。）

---

## 八、`aide` —— 接 AIDE 才配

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
| `url` | 必须是 HTTPS 源站（`http` 只允许 loopback），不许带用户名密码／query／fragment，路径必须 `/` | `src/aide/mod.rs:160-180` |
| `workspace`／`tenant`／`portfolio`／`key_file` | 四者都必填，不许空白 | `mod.rs:181-189` |
| `portfolio_version` | 可选，别名 `portfolioVersionCode` | `mod.rs:68-69` |
| `key_file` | 相对路径按 `{data}` 展开 | `mod.rs:92-100` |
| 整节 | `deny_unknown_fields`，多写键会失败 | `mod.rs:61-63` |

不配这一节 = 不接 AIDE，AIDE 相关能力不可用（`src/aide/mod.rs:64` 附近）。

---

## 九、配完怎么验

一条命令看全局：

```bash
rumi config show
```

每节再各自验一次：

| 想验 | 怎么验 | 期望 |
|---|---|---|
| `permissions` 生效 | `rumi config show` 显示 `permissions 节：rumi.config.json`；再看运行日志里的 `describe` 一行 | 出现「只放行：…」而不是「全部放行」 |
| 白名单真拦得住 | 让会话跑一条不在名单里的命令 | 回「已拒绝 shell（会话 lane）：`X` 不在 permissions.shell 白名单里 … 被拒原文：…」 |
| `shell` 写坏 | 临时把 `commands` 写成 `[1,2]` | 全部工具被拒，日志出现「shell.commands 里只能写字符串」 |
| 密钥 | `rumi config show` | `密钥 hub_token：rumi.key` |
| LLM | 起一次对话 | 起来了就说明连接参数对 |
| AIDE | 打开一张卡看链接 | 能跳 `aide.*` 页面 |
| notify | `rumi notify test --name X` | 收到消息 |

**旧配置迁移**（已有 `permissions.json` 等旧文件的人）：

```bash
rumi config migrate
```

它把四个旧 JSON 并进 `rumi.config.json`，`llm.json` 里 rumi 自身参数并进 `runtime` 节，三个旧密钥文件的值复制进 `rumi.key`。**旧文件改名 `.bak` 保留，不删**；想退回就把 `.bak` 改回原名（`src/cli/config.rs:36-46`）。两个新文件已存在时会拒绝覆盖，确认要重写加 `--force`。

---

## 十、报错对照表

| 你看到的 | 什么意思 | 怎么办 |
|---|---|---|
| `rumi.config.json 的 X 节无效（…），X 节回落 …` | 这一节坏了，**别的节正常** | 按提示修这一节；不看别的节 |
| `rumi.config.json 整份格式不对（第 N 行第 M 列）` | JSON 语法错 | 按行列改，通常是多了逗号 |
| `X 节：rumi.config.json 与 X.json 同时存在，以 rumi.config.json 为准` | 新旧都在 | 想用旧的就删掉新文件里这一节 |
| `已拒绝工具调用：permissions.json 读不了（…）` | 配置读不了 → 全拒 | 修文件；缺文件反而不会这样（缺＝全放行） |
| `allow 超过 64 条`／`单条规则超过 128 个字符` | 超上限 | 拆成更宽的 `*` 模式 |
| `缺少 allow 数组` | 对象里没有 `allow` | 要么写 `{"allow":[…]}`，要么写裸数组 |
| `shell 必须是对象，形如 {"commands": [...], "scripts": [...]}` | `shell` 写错类型 | 改回对象 |
| `已拒绝 shell（会话 lane）：没配 permissions.shell 白名单…` | 会话里没配 shell | 加 `shell` 子键，或建卡转任务 lane |
| `已拒绝 shell（会话 lane）：命令含 $ …` | 命中了硬拒 | 去掉 `$`／反引号／重定向，一条单命令 |

## 十一、九个最容易踩的

1. **不配 `permissions` ＝ 全放行**，不是「更安全」。
2. **配错 `permissions` ＝ 全拒绝**，不是「回落」。改之前先备份。
3. **`"git"` 一条等于放行 `git push`**，必须写 `"git status"` 这种带子命令的。
4. **`scripts` 是整行逐字比**，参数多一个空格都不匹配。
5. **会话 lane 的 shell 需要两处都有**：`allow` 里有 `shell`，且 `shell` 子键存在。
6. **`llm.json` 和 `aide` 节都 `deny_unknown_fields`**，抄别人的完整配置最容易在这里炸。
7. **`runtime` 字段名打错只影响自己这一节**，去日志里找「该节整节回落 llm.json」。
8. **旧文件不用急着删**，新文件没写某节时它还在兜底；`rumi config show` 会告诉你是谁在生效。
9. **改配置不用重启**，但 `rumi.key` 里的 `github` 是启动时注入环境变量的（未核实是否每轮重读，标待测）；改完最稳的做法是 `/restart` 一次。

---

## 附：四个「不并进来」的文件

这四个不是 rumi 的配置语义，各管各的，不要往 `rumi.config.json` 里塞（`src/config.rs:6-8`）：

| 文件 | 是什么 |
|---|---|
| `mcp.json` | MCP 服务器清单，整份当字符串转发给 hub 与 llm 二进制 |
| `linked-devices.json` | `rumi device sync` 的写入目标 |
| `mcp-configs.json` | hub 运行态按人分片 |
| `hub.token` | 旧口令文件，`--token-file`／service／客户端候选链仍在读，保留回落 |

`tailscale.json`（Peer → SSH 用户名映射）也是独立文件，缺省不猜本机用户名（`src/agent/tools/tailscale.rs:54`、`:166`）。

---

## 附：`~/.rumi` 里什么能删

见 `docs/ONBOARDING.md` 附录 A。一句话：只有 `log/t`、`log/t-archive`、`log/chat`、`log/jobs`、`log/task`、`error.log` 有自动轮转或清理；
`log/out`、`log/plan`、`log/index`、`log/cron`、`log/archive` 属无上限增长，得靠人看。
