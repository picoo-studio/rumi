---
priority: 25
entry: true
summary: 定时任务的建、改、清理口径
date: 2026-12-03
---

# 定时任务：只按时间建普通卡，不自己造捷径

首段三行：管 cron（按时间表达式周期触发的调度机制，`rumi_cron` 沿用该语法）的语义与边界，不管调度实现（`src/hub/cron`）。现在：口径已定稿并落码。下一步：无。

## 1 触发与身份

1. 到点只做一件事：建一张 `source=cron` 的普通任务卡，走同一套验收闸门与过程记录。
2. 卡可在 Tasks 页暂停与继续，不设 cron 专属的终止通道。
3. `machine` 字段填跑 hub 的实机名；填昵称会静默不触发（`R-工具调用形态` 第 3 节）。`[cron]` 行核 machine 与 `card.steps`／`acceptance` 是否为空。

## 2 清理

1. 清理＝先归档再移除：导出到 `~/.rumi/log/archive/<日期>/` 并写索引，再从活跃列表移除。
2. 归档保留期 90 天；到期只删归档目录，删前同样写索引。
3. 只挑终态已验收的条目，删前校验 sha256。

## 3 改进与提案

1. 改进类 cron 直接切分支开 draft PR，不自动合入。
2. 每次 ≤3 条提案并带去重表；长期无价值靠「已拒绝」记录收敛。
3. PR 与描述只引用 id 与时间戳，不贴原始日志全文。

## 4 改定义用 patch，不删了重建

- `rumi_cron update` 的 patch 是深合并：允许改的顶层键 `name`／`schedule`／`tz`／`machine`／`runner`／`card`／`on_miss`／`on_overlap`／`on_fail`／`enabled`／`dry_run`／`confirm_first`／`self_heal`；`id` 不可改。
- `card` 往下逐字段合并：`title`／`goal`／`scope_note`／`steps`／`acceptance`／`no_go` 都能改；字符串整段替换、数组整体替换，改一条也要给完整新值。
- 保留 id 就保留 `runs` 与 `created_by`；删了重建换 id、丢运行记录、笔记引用失效。实测 `mac-p-hourly-internalize` 改完标题＋目标＋步骤＋验收后 id 不变、20 条 runs 仍在。
- 只有想改 `id` 本身或定义坏到反序列化不了才重建。
- **`card` 内部字段必须包在 `{"card":{...}}` 里**：顶层白名单只到 `card` 这一层，平铺传 `steps`／`no_go`／`goal` 会被拒并回「不可更新字段」（2026-12-04 实测，先误判成字段不可改、白建了一张新卡，才在 `src/agent/tools/cron.rs:364` 看到白名单逻辑）。判据：回执里出现「不可更新字段」先看是不是没嵌套，别急着重建。
- **`create` 同理**：`title`／`goal`／`steps`／`acceptance`／`no_go` 都要放进 `def.card`，平铺不报错但不生效，会建出一张 `card` 全空的卡（运行时派出的卡没有目标与验收）。建完必须回读 `~/.rumi/log/cron/<id>.json` 看 `card.steps` 非空。

## 5 不设硬上限

不以轮数或时长强停 agent；用落盘引导、阶段进度、连续失败 3 次自动暂停来约束。

## 5.1 排队就跳过，不堆叠

cron 卡在执行端本地队列等超过 30s（`CRON_QUEUE_GRACE_MS`）即出队、回跳过终态（`QUEUE_SKIPPED` 前缀），hub 落 `paused` 不记 error；重发帧、断线、用户任务都不动。定时任务下一轮自己再来，堆着只会让每一轮一起迟到。

## 6 hub 不解释产出

hub 不解析终稿里的提案标记，不从复盘输出自动建任务或派发修复。self-heal 只汇总达阈值的失败签名交给执行者，修复走正常任务流程。

## 来源

- 2026-12-01 设计定稿（原 `docs/plan/cron.md`，已从仓库删除，草案见 commit `9ecfd4c`）。
