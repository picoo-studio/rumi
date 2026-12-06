# 新人上手指南

从零把 rumi 跑起来的最短路径：先装依赖，再准备三份必配，然后四条命令跑通。
每条都标了仓库内的来源（`文件:行号`）；写入本文时未经实测的项标「未核实」。

> 本文只讲怎么起来。架构、任务卡、AIDE、cron 等用法见 `README.md` 与 `agents/*.md`。

---

## 一、依赖

| 依赖 | 必要性 | 来源 |
|---|---|---|
| Rust（edition 2021） | 必需，编 `rumi` 与 `rumi-core` | `Cargo.toml:8`；workspace 成员 `Cargo.toml:1-3` |
| git（仓库内构建） | 必需，`build.rs` 在编译期读 `HEAD` | `build.rs:7`（`expect("Git is required …")`）、`build.rs:31`（HEAD 必须是 commit id）、`build.rs:35`（把前 7 位写进 `RUMI_BUILD_COMMIT`） |
| `llm` 二进制（`PATH` 或 `RUMI_LLM_BIN`）**或** `llm.json` 网关 | 二选一，否则 agent 起不来 | `src/agent/llm.rs:3082-3086`（`which_bin` / `RUMI_LLM_BIN`）；`src/agent/llm.rs:1529-1541` 与 `:1390`（`llm.json` 存在则走网关，不存在才拉外部 `llm`） |
| python3 | 只在跑 `scripts/` 下的开发脚本时需要（`land-check.py`、`task-audit.py`、`note-sync-check.py` …），运行 rumi 本身不需要 | `scripts/land-check.py:1`（`#!/usr/bin/env python3`）及 `scripts/` 同目录脚本 |
| macOS：`scutil` | 取电脑名（cron 执行端身份、TUI 设备名）；macOS 专有，其它平台回落 `hostname` | `src/hub/cron/mod.rs:37`（`scutil --get ComputerName` 后接 `hostname`）、`src/client/tui/agents.rs:6` |
| macOS：`launchd` | 装开机守护；Linux 走 `systemd` | `src/cli/service.rs:26-35`（`hub`/`runner` 两类服务）、`:487`（`launchd_domain`）、`src/client/runner.rs:654`（`--service` 只支持 `launchd` 或 `systemd`） |
| Tailscale CLI | 可选：设备同步与跨机可达性探测走 `tailscale status --json` / `tailscale ssh` | `src/cli/mod.rs:795`、`:896`；`src/agent/tools/tailscale.rs:47`（`run_status`） |

关于 Rust 版本：仓库**没有** `rust-toolchain` / `rust-toolchain.toml`（写入本文时 `ls -a` 已核实无此文件），
所以不钉版本，跟随本机 stable。`Cargo.toml` 里有一条版本约束需要留意：
`hyper-util` 因为要 rustc ≥1.85 已被 `Cargo.lock` 钉在 0.1.20（`Cargo.toml:40` 注释）。

**构建前必须在一个 git 工作区里**：`build.rs` 会 `git rev-parse HEAD`，在非 git 目录（例如解压的 tar 包）
编译会直接 `assert` 失败（`build.rs:31-34`），这不是虚报错误。

---

## 二、必配（不配就跑不起来，或带着风险默认值）

### 1. Hub 口令

`--token TOKEN` 或 `--token-file FILE`，服务端与客户端要一致。

- 来源：`src/cli/mod.rs:812-814`（用法文本）、`src/cli/service.rs:170`（`--token` 解析）、`src/update.rs:153-155`（读 token 文件）。
- 客户端在 loopback 下会自动读 `{data}/hub.token`（`src/client/device.rs:591-595`），所以本机图省事时这个文件就是口令来源。
- `--token-file` 的意义是口令不进进程参数（`ps` 看不到）；生产环境优先用它。

### 2. `llm.json` + `llm.key`

`llm.json` 存在即走 OpenAI 兼容网关；缺省值在 `src/agent/local_model.rs:265-267`：

```
url      https://llm-gw.maxiot-inc.com/v1/chat/completions
model    sh-Qwen3.8-Flash-Next-FP8
key_file ~/.rumi/llm.key
```

- 只写这三个键也能跑，其余键走 `#[serde(default)]`（`src/agent/local_model.rs:70-112`）。
- 但结构体带 `deny_unknown_fields`：**多写未知键会直接解析失败**（同上）。
- `llm.json` 缺失时才会拉外部 `llm` 二进制（`src/agent/llm.rs:1390`），所以「网关」和「外部 llm」二选一。
- `llm.key` 就是一串密钥，文件权限自己收紧；它和 `hub.token`、`copilot.token`、`secrets/` 同级敏感。

### 3. `permissions.json`（**默认值有风险，必须显式交代**）

- 文件不存在 ⇒ `Policy::AllowAll`：**工具调用全部放行**，模型可以改文件、跑命令（`src/security/perm.rs:76-77`，`:83` 的原话「未配置 permissions.json，工具调用全部放行」）。
- 文件存在但解析失败 / 是目录 / 超过 64 KiB ⇒ `Policy::Broken`：**全部拒绝**（`src/security/perm.rs:25`、`:107-116`）。
- 也就是说这是个「要么全开、要么全关」的闸门：想让 agent 只干某些事，必须显式写允许名单。
- 默认放行还叠一层：`--allow-tools` 本身默认开启（`src/cli/mod.rs:824-825` 用法文本），权限文件才是最后一道闸。
- 新人建议：先写一份只放行必要工具的 `permissions.json`，再放 agent 干活。

---

## 三、可选配

全部放在数据目录（默认 `~/.rumi`）下，缺文件都有安全默认值。

| 文件 | 作用 | 来源 |
|---|---|---|
| `mcp.json` | MCP 服务器清单，规范化后落盘、权限 `0600` | `src/client/device.rs:844-846`（路径）、`:848-867`（从 `RUMI_MCP_CONFIG` 或 `~/.copilot/mcp-config.json` 导入）、`:872-880`（写入并 `0600`） |
| `aide.json` | AIDE 会话桥：`url`/`workspace`/`tenant`/`portfolio`/`portfolio_version`/`key_file`，`deny_unknown_fields` | `src/aide/mod.rs:62-70`（字段）、`:78`（固定读 `~/.rumi/aide.json`） |
| `notify.json` | 出站 webhook：`{"hooks":[{name,url,headers,events}]}` | `src/notify.rs:24-36`（结构）、`:55`（读取路径），`rumi notify test` 可自测 |
| `tailscale.json` | `ssh_users`：Peer → SSH 用户名映射，缺省不猜本机用户名 | `src/agent/tools/tailscale.rs:54`（路径）、`:166`（字段）、`:219`（缺配置时的报错原文） |
| `linked-devices.json` | 设备表与 roles，`device sync` 从 Tailscale 写入 | `src/cli/mod.rs:896-897`、`src/client/device.rs:674` |
| `prefer-hub.json` | 客户端首选 hub（`host`/`port`/`token`/`fallback[]`），显式 `--host` 时跳过 | `src/client/device.rs:599-620`（读取 + 校验）、`src/cli/mod.rs:810`、`:817` |

`mcp.json` 的覆盖顺序：`{data}/mcp.json` 已存在就直接用；否则依次看 `RUMI_MCP_CONFIG` → `~/.copilot/mcp-config.json`
（`src/client/device.rs:848-867`），命中即复制进 `{data}/mcp.json`。所以 `RUMI_MCP_CONFIG` 只是首次导入的来源，不是每次运行的覆盖。

---

## 四、最小跑通

### 0. 编译

```
$ cargo build --release
```

`.cargo/config.toml` 把并发钉在 4：

```toml
[build]
jobs = 4
```

原因写在同文件注释里：本机 14 逻辑核 / 10 性能核，cargo 默认吃满全部核，一次 build 能把整台机器按死几分钟
（2026-12-04 用户反馈，`.cargo/config.toml:1-6`）。要放开就删掉该文件；临时提高用 `CARGO_BUILD_JOBS=8 cargo build`。

### 1. 起 Hub

```
$ ./target/release/rumi serve --host 0.0.0.0 --port 8787 --token secret
```

- 该子命令前台运行 hub（`src/cli/mod.rs:786`）；未指定 `--host` 时默认监听 `0.0.0.0`，客户端未指定 `--host` 时默认连 `127.0.0.1`（`:810-818`）。
- 端口缺省 8787（`:812`）。

### 2. 连桌面端（可编辑）

```
$ rumi --host 127.0.0.1 --port 8787 --token secret --edit
```

`--edit` 是默认值（`src/cli/mod.rs:621`、`:824`），即作为一个「rumi 工作空间」接入；`--chat` 只聊天、不占工作空间。

### 3. 起无界面执行端

```
$ rumi runner
```

runner 只连已有 Hub、与同设备 TUI 共用一个执行端，断线任务回池、进程内指数退避重连、同一 data 目录只跑一个实例
（`src/cli/mod.rs:837-840`）。要开机自起，用 `service` 子命令装 `runner` 守护（`src/cli/service.rs:26-35`）。

### 4. 数据目录覆盖

```
$ rumi serve --data /path/to/data --token secret
$ RUMI_DATA=/path/to/data rumi --host 127.0.0.1 --port 8787 --edit
```

优先级：`--data DIR` > `RUMI_DATA` > `$HOME/.rumi` > `./data`（`src/cli/mod.rs:905-919`）。
`--data` 同时决定 `hub.token`、`llm.json`、`permissions.json`、`notes/`、`log/` 的位置，多套环境就靠它隔离。

---

## 附录：`~/.rumi` 里都是什么，能不能删

只读盘点取值为 2026-12-06 19:14（本机实测）；`log/jobs`、`log/chat` 是追加写的，隔一会数字就会变。

### A. 目录语义与清理安全性

| 路径 | 写入方（源文件） | 增长方式 | 清理安全性 |
|---|---|---|---|
| `log/t/` | `src/agent/archive.rs:180-247`（`open_turn`，一轮一个文件） | 每轮追加一个文件；**有自动轮转**：活动目录超 `turn_log_active_max_bytes`（默认 50 MiB，`src/agent/local_model.rs:127`）就把最旧文件 gz 进 `t-archive`（`src/agent/archive.rs:512-517`） | 可删（丢历史全文） |
| `log/t-archive/` | `src/agent/archive.rs:500-524`（`enforce_turn_log_cap`，`:509` 建 `log/t-archive`） | **有自动轮转**：超 `turn_log_archive_max_bytes`（默认 200 MiB，`src/agent/local_model.rs:128`）删最旧（`src/agent/archive.rs:519-524`） | 可删；本机当前不存在该目录（未触发过轮转；`log/t` 51.9 MiB 已略超 50 MiB，下一次 LLM 轮次才会转，属代码推断） |
| `log/out/` | `src/agent/archive.rs:35`、`:53-77`（`SPILL_BYTES = 256 KiB`，超长输出整段落盘） | **无上限增长**，一个超长输出一个 `.txt` | 可删（轮次产物，日志里仍留头尾摘要） |
| `log/chat` | `src/agent/archive.rs:607-632`（`append_chat`，一行一条） | 追加；**有自动轮转**：超 `CHAT_MAX_BYTES = 10 MiB` 截断只留尾部（`src/hub/prune.rs:10`、`:242-266`） | 需保留（房间历史回放与 `fallback_room_from_chat` 的数据源，`src/hub/history.rs:266`） |
| `log/jobs` | `src/agent/archive.rs:296-390`（`append_job_submission`，TSV 一行一次状态变化） | 追加；**有自动轮转**：hub 每日 `prune_jobs` 只保留仍是活跃任务的 job 行（`src/hub/prune.rs:296-326`） | 需保留（派发留档与 `last_phases` 来源，`src/dispatch_log/archive_clean.rs:58-70`） |
| `log/task/` | `src/dispatch_log/task.rs:3-5`（`<id>.json` 快照原子写、`<id>.log` JSONL、`job/<job_id>` 归属索引、`event/<id>.json` 侧车） | 一张卡一组文件；**有自动轮转**：每日清掉非活跃卡的 `.log`/`.filing.jsonl`/`.lock`/`event`（`src/hub/prune.rs:329-395`），`<id>.json` 快照保留 | 需保留（任务卡本体） |
| `log/cron/` | `src/dispatch_log/cron.rs:275-290`（`<id>.json`） | **无上限增长**（数量＝定时任务数） | 需保留 |
| `log/plan/` | `src/dispatch_log/plan.rs:5-19`（`<job_id>.json`） | **无上限增长**，一个 job 一个文件 | 可删，但删了丢步骤进度 |
| `log/queue.json` | `src/hub/scheduler.rs:471-489`（tmp+rename 原子写） | 有界（＝待处理队列长度） | 需保留（hub 队列快照） |
| `log/index` | `src/agent/archive.rs:622`（`append_index`，每轮首见时追加一行） | **无上限增长**，一行一轮 | 可删，但丢轮次→文件映射 |
| `log/index.lock` | `src/agent/archive.rs:198-204`（`flock` 目标，0 字节） | 不增长 | 需保留（锁文件，删了会重建但并发会打架） |
| `log/archive/<date>/` | `src/dispatch_log/archive_clean.rs:205-262`（内置 cron `c-daily-archive`：复制 + sha256 + 回读校验后才允许移除源） | **无上限增长**（每跑一次多一个日期目录，无 TTL） | 可删（是已校验的副本，删了就没有留档） |
| `error.log` | `src/lib.rs:37-52`（`log_err`，一行一条） | 追加；**有自动轮转**：超 `LOG_ROTATE_BYTES = 1 MiB` 转成 `.1`/`.2`（`src/hub/prune.rs:11`、`:221-240`） | 可删 |
| `log/dev/`、`log/notes-backup*/`、`log/r-*/`、`log/cfg-sync*/`、`log/fact-check/`、`log/rule-usage/`、`log/rule-summary-backup*/`、`log/mcp-backup*/`、`log/*.tgz`、`log/hub-*.log` | **源码中未找到写入方**（全仓 grep 无匹配），疑为历史维护与手工产物 | 不增长（静态文件） | 可删；语义**未核实** |
| `log/bot/` | `src/agent/tools/bot.rs:574-588`（`bots.json`/`sessions.json`/`messages.json`） | 按 bot 与其消息数增长，无轮转 | 需保留（用了 bot 才存在；本机当前不存在） |
| `rooms/<room>/` | **源码中未找到写入方**（当前 `src/` 无 `rooms` 字面量），是旧版按房间分数据目录的遗留 | 不增长（旧数据） | 可删；本机占 1.3 GB，语义**未核实** |
| `notes/` | `src/agent/tools/note.rs:43`（`{data}/notes`） | 按笔记数量增长 | 需保留（笔记与长期规则唯一真相） |
| `hub.token`、`llm.key`、`copilot.token`、`secrets/`、`aide-native-credentials.json` | 口令与密钥 | 不增长 | 需保留（删了要重配） |
| `runtime/*.json`、`aide-transports/`、`backup/`、`notes.bak.*` | 进程心跳 / AIDE 传输 / 备份 | 有 TTL 清理（`src/hub/prune.rs:8-12`、`:87`、`:101-160`） | 可删 |

一句话结论：**只有 `log/t`、`log/t-archive`、`log/chat`、`log/jobs`、`log/task`、`error.log` 有自动轮转或清理；
`log/out`、`log/plan`、`log/index`、`log/cron`、`log/archive` 属无上限增长，要靠人看；其余可删但多是留档。**

### B. 本机实测体积（2026-12-06 19:14，只读）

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
| 5 个 `*.tgz` + 4 个 `hub-*.log`/`maxqa-*.log` | 约 663,000 | 9 |

单个最大文件 top 3：`log/jobs`（127 MiB）、`rooms/smc20502/log/t/relay/1a1ce614a27-66.jsonl`（20 MiB）、
`rooms/smc20502/log/t/relay/1a1c4e7bd3c-29.jsonl`（19 MiB）。
