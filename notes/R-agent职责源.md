---
priority: 23
entry: true
summary: agents/ 骨架与 R- 笔记各自的效力
date: 2026-12-03
---

# Agent 职责源：骨架编进二进制，判据留在 R-

首段三行：管 agent 描述与 R- 的分工、谁说了算、怎么改；不管挂载与派发实现（`src/agent/`）。现在：骨架 1730B、上限 1780B 由测试兜底。下一步：无。

## 0 两层与权威顺序

| 层 | 载体 | 生效方式 | 管什么 |
|---|---|---|---|
| 骨架 | `agents/rumi.md`，`rig_loop.rs:47` 用 `include_str!` 编进 `RIG_PREAMBLE` | 改后必须重编 + 重起 hub/tui | 身份一句、取向一句、决策链 1-5 的编号与互斥、沟通形态、路由指针 |
| 细则 | `{data}/notes/R-*.md` | `rumi_note write` 当轮生效，跨设备 tar 同步 | 全部判据、例外、案例、查法 |

- **冲突以 R- 为准**，唯一例外是决策链 1-5 的编号与互斥顺序——那是骨架，改它等于换判定链本身，属决策第 4 条。
- **进不了骨架的就不进骨架**：`rig_loop.rs` 的 `rig_preamble_includes_slim_rumi_rules` 卡 1780B。超限先删冗余或写进 R-，不抬上限。
- 这条分工是为了伸缩：骨架多一行就要多一次重编重起 + 两端二进制对齐；R- 是数据，当场可改。

## 1 恢复

1. `agents/*.md` 正文只在 git 里；本机缺文件时先按名字从仓库恢复，再解析 runner 派发。
2. `git pull --ff-only` 只在真 git 仓库上尝试；没有上游时视为本地权威源，不报错。
3. 不自动 clone 业务仓，不往文件写 token 与路径，不 push main。
4. `{data}/agents/*.md` 是仓库文件的 symlink，`backends.rs::duty()` 运行时读它并经 `Job` 消息发给对端；**rig 提示词走编译期副本**，只改本地文件对 rig 无效。

## 2 Duty 与 Place 分离

1. 职责正文（Duty）来自 git；工作目录与上下文（Place）存本机 mount 配置。
2. `paired()` 只看已有的本地职责文件，不拉取、不回填；配对不因启动目录存在权威源而改变本地文件。
3. `duty()` 仍优先读本地，缺失时才恢复。

## 3 发布

1. `rumi agent publish NAME` 只做本地 `git add/commit`，不推远端。
2. 推远端由人决定，与 publish 分开。

## 来源

- 2026-11-03 设计定稿（原 `docs/plan/agent-duty-git.md`，已从仓库删除，草案见 `9ecfd4c`）。
- 2026-12-04 口述「agent 描述应该更弱化，权限更多拿到 R-」：加 §0，骨架 1966→1654B（`RIG_PREAMBLE` 2045→1734B），测试上限 2176→1780B。
