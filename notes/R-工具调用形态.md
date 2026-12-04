---
priority: 34
entry: true
summary: 工具的三类固定调用形态
date: 2026-11-30
internalized: 2026-12-02 · R-tool-conventions
---

# 工具调用形态

管工具怎么调、参数怎么填；MCP 工具缺席见 `R-MCP通道`，429／403 类准入见 `R-网络准入`。现在：各条按现码核实；下一步：无。

## 1 路径：worktree 只能走 shell

- `read`／`write`／`edit`／`search`／`list` 只作用主 checkout；改 worktree 里的文件必须走 `shell`（`cwd` 指向 worktree）。改错方向会写进主 checkout，见 `R-代码改动` 第 6 条。
- 没挂 `shell` 时读不到 worktree，第一轮就报缺哪个工具，别用只读工具猜目录。

## 2 轮次日志 `~/.rumi/log/t`

- 每轮一个文件（文件名 `<seq><ts>-<id>`），不是扁平 JSONL。
- 文件内按轮交替分节：`--- prompt chat`／`--- events`／`--- rig_completion`。
- 解析必须收集全部 `events` 分节，只取头一段会得到 turns=1、tools=0 的假象。

## 3 cron 的 machine 字段

- `machine_ok` 是**双向子串**匹配（`src/hub/cron/mod.rs:52`）。
- 填昵称会静默不触发、无报错；必须填跑 hub 的实机名。

## 4 `rumi_reach` 的 target

- 要精确设备名或 `user@host`；猜别名解析失败。
- 失败一次就向用户要 SSH 用户名，不连续试别名。

## 5 笔记限额

- 单篇 32KB 硬限（超限拒写），超 8KB 回 `warn`（P-／R-／其他统一，`f6018c3`；本机 `fa2e073` 仍 P-5／R-6，重编后切换）；篇数 500 拒新建（覆盖不受限）。超线清单看 `[shape]` 行。
- 撞限先删冗余、再重组、按概念拆，不用「-续」续命（细则见 `R-笔记规范` 第 5 节）；`.DS_Store` 不计入统计（`de4292a`），名字禁括号（`9b2aee7`）。

## 6 复盘类定时任务

产出必须落到会生效的地方（建卡或改文件），口径与代码冲突先修卡。见 `R-派发与回报`。