---
priority: 40
entry: true
summary: 追问怎么送进运行中的任务
date: 2026-12-03
---

# 追问注入通道

管后补线索怎么进到执行体，不管卡怎么结案（那是 `R-验收门禁`）。现在：三条通道边界已由代码核实。下一步：无。

要点：**要合并两路线索，必须落到同一张卡**；不同卡之间没有合并机制。

- 追问注入只在 **job 存活**期间生效：`hub/dispatch.rs::follow_running` 判 `Life::Inflight`，`agent/mid_compact.rs::absorb`（L677）在下一次模型调用前按 `job_id` 取走。卡一 pause 就没有活着的 job，注入无处可落。
- 收件箱**按 job 严格隔离**（`agent/followup.rs`：「只按 job id 归属，不跨任务、不进聊天」）。同工作区两路并行＝两个 job、两个收件箱，互相收不到；往 AIDE 会话 send 也不进这条通道。
- 卡不在跑时，正确通道是 **resume/handoff 带 text**：`dispatch.rs` 先把文本落成「需求更新」，下一轮任务线第一条「任务卡」里带 `需求更新：`（`agent/task_thread.rs::card`）。
- 卡 paused 却指望追问生效等于空投：先 resume 再发。
- 实例：12-03 两张卡各改一次同样 10 列 `DM_DECIMAL`、现场互相矛盾（一卡记 17:31 改单参、另一卡记 17:43 回退双参）。已收口为 `1a23b562b91-c`（DDL+标度）与 `1a23b562bdd-e`（档位数据幂等），旧三卡 stop。
