---
priority: 43
entry: true
summary: 验收写在卡上的口径
date: 2026-12-02
commit: 310d928
---

# 任务完成判定：成步 → 验收 → 完结

一句话：**步骤与验收项都归计划层，门禁见空即放行，完结只认 main 上能核对的事实**。线索与追问怎么进到执行里见 `R-追问注入通道`；成步六例原文见 `Archive-任务-成步与完结六例-2026-12-02`。

## 一、成步要点

- 步骤只由 `rumi_plan` 产生，`rumi_task.create` 只建任务壳。三个入口：会话内建计划、长会话（≥3 分钟且已有计划）自动升任务、再次 `rumi_plan` 修订。
- 对齐按 `n`／title 匹配旧步骤并保留 `started_ms`；`redo != true` 时 pending 不覆盖 done；写完 steps 非空即 `kind=Planned`。
- 上限 32 步、`n` 唯一且从 1 起、至多一个 running；最后一步自动加「核对：」前缀。
- 实施类任务缺步骤会被 `Blocked` 拦住，但闸门只查「有步骤」，不查「做完」。

## 二、验收门禁的真实行为

1. **验收项两条来源**：`rumi_plan` 的 `PlanMeta` 与 `rumi_task.create` 的 `acceptance`（`af59c0d` 起写进 schema；建卡后不可改，`update` 不收，换验收项另建承接卡）。`completion_error` 见空即放行——**无验收＝无门禁**。
2. **verify 用规范化比对**（`e45a8e6`）：忽略空白、全半角与尾部标点，仍不得报验收项之外的条目。完成被退回暂停时写 `完成被退回暂停：{reason}` 日志（`0d5a568` 起），不再静默。
3. **代主人可写验收**（`e45a8e6`）：`may_write_acceptance` 认 `acts_for_owner`，仍限工作区主人或该任务负责人；被拒就换核对方式或交人，不反复试。本机 OS 登录用户与工作区主人算同一身份（`ca4d505` 加了 `USER`／`LOGNAME` 别名），仍被拒就显式传 `from=<主人名>`。
4. **`rumi_task.update` 没有 text 参数**：只能改 priority／resources／depends_on，goal 与 acceptance 都改不了。口径变了导致卡上验收作废时，不要硬凑 pass：`stop` 并写明理由，证据落 `R-` 笔记与 commit。
5. **建卡不校验实质内容**：`rumi_task.create` 只查 text 非空，`rumi_cron.create` 只做 serde；空标题、空目标、同名都放行。
6. **verify 后自动结案**（`310d928`）：paused／blocked／planned ＋有验收清单＋结论全 pass 带证据＋步骤全 done／skipped＋门禁空 → 置 done 并写 verify 日志。执行中的卡仍由 job 终态投影收口；无验收清单的卡不自动结案。历史补录逐条复核外部事实，`evidence` 照实写，日志标「补录」，不把补录时间当完成时间。
7. **盘点先滤软删、再滤收口**：`scripts/task-audit.py` 首行就是口径（总／存活／软删／收口），json 只打 `deleted` 标记不删文件。软删＝退出流转、状态不置终态，`7b8c758` 起可 `list include_deleted` 列出并逐张 `stop`。**自动收口**（`6de37be`＋`7d0600f`）：done 且没活干写 `archived=auto/done`、cancelled 写 `auto/cancelled`，记录不搬、按 id 仍可读，续跑自动撤标记，failed／blocked 不收口。两桶都别当活跃事实。
8. **短回复转卡**：对话里的「行」「A」本身不带上下文，任务线又读不到聊天历史，所以**只有命中待答记录才转卡**——提问以选项式收尾并落盘（`pending-questions.json`），命中即建「只有任务记录、没有 job」的卡、停在 `planned` 等人放行，房间回一行「已建卡 X」；寒暄与未命中照旧走对话。实现见 `74893af`，成因见 `Archive-会话-回复语句转零上下文任务-2026-12-03`。
9. **cron 卡没有结构化验收**：hub 把定时卡渲染成正文派发（`src/hub/cron/mod.rs:162-215`，`:463` 走 `AskFlags::task`），落库是 `kind=simple`、`steps=[]`、`acceptance=[]`，`verify` 传逐条结论必报「未约定验收项」。要逐条验收就在任务里另建带 `acceptance` 的卡，或把结论写进 `result`；成因见 `Archive-调度-cron卡未解析步骤与验收-2026-12-03`。

## 三、完结与交接

- 完结三判据、状态回写、结案优先、重启不留卡：见 `R-任务完结与收尾`。
- 本篇只管成步与验收门禁；完结判定不在此重复。
