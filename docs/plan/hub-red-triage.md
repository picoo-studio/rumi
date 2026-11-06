# hub 红测试归类（批 A）

依据：main f46e1db；逐个首轮复现。a=过时断言/场景，b=真回归。
规则依据：f94e010 的真实工具步骤、Pn 与验收门闩；job_loop 的源终态门闩、无迭代上限、同源去重；用户本批明确约束。

| 测试名（模块内唯一前缀） | 类别 | 原因 / 修复依据 |
| --- | --- | --- |
| scheduler::confirmation_consumption_recovery… | a | 完成回执未提供真实步骤及验收项，实际 blocked 后的复核不是确认重放。 |
| scheduler::continuation_is_a_persistent_task_todo… | b | 短句启发式吞显式 continue；DISPATCH 要求条件更新持久排队并保留验收。 |
| scheduler::continuation_may_identify_its_own_chain_head… | a | 下一步应在续派内容，不应污染长期目标。 |
| scheduler::foreground_answers_cannot_settle… | b | 短句启发式吞显式执行决定；DISPATCH 允许新需求进入后台队列。 |
| scheduler::foreground_condition_update_waits… | b | 显式 continue 被吞；DISPATCH 要求更新排队、不改变运行中执行。 |
| scheduler::foreground_handoff_keeps_task_link… | b | 显式 handoff 被吞且新增要求未持久合并；DISPATCH 要求条件与原验收一起交接。 |
| scheduler::guard_results_leave_the_runner_live… | a | 真结果无工具步骤/验收不能完成；guard 本身仍应无副作用。 |
| scheduler::task_result_uses_real_runner_and_deduplicates… | a | 复核自动 Pn 优先级高于旧固定零优先级队列夹具。 |
| tests::cron_tick_creates_cron_task_once… | a | 无真实步骤/验收的普通回复不能令 cron 任务完成。 |
| tests::dispatch_resumes_only_explicitly_identified… | b | 显式恢复的条件更新下一轮丢失；DISPATCH 要求更新持久且不替代原验收。 |
| tests::evidence_terminal_writeback… | a | done 夹具同时声明 pending，实际是 continue，不应回写终态证据。 |
| tests::iteration_plans_and_legacy_budgets… | a | 终轮残留 checkpoint.pending 且无真实步骤/验收，不能 done。 |
| tests::loop_continuations_keep_long_goal… | a | 每轮步骤不应追加到长期目标，应断言目标不变与最新检查点。 |
| tests::loop_continues_and_hands_off_beyond_legacy_budget… | a | 最终 done 缺真实步骤/验收，门闩正确阻止 accepted。 |
| tests::pending_task_links_only_after_model_selection… | b | 模型关联后的新增入口在续派目标中丢失；DISPATCH 要求保留条件更新。 |
| tests::room_agent_relay_reaches_target… | a | 依赖前导空格原样保留而非消息转送行为。 |
| tests::rumi_question_keeps_other_agents_idle… | b | 短问句吞显式 handoff；DISPATCH 允许确认后的定向交接。 |
| tests::task_result_returns_to_rumi_silently… | a | 已终态源任务不允许复核 continue/handoff 再派同 worker。 |

归类：a 11，b 7。两轮上限已到，停止修复；未 commit/pull/push，不提交红代码。
hub 专项：132 过、3 败；本批 16/18 通过，另新增 legacy 显式恢复失败。
收尾全量（仅一次）：734 过、10 败、4 忽略（744 个执行；失败数 26→10）。
全量中本批 17/18 通过；relay 改为通过，但非本批 task_review_waits… 超时。
改动尚未达到 hub 清零及无新增失败验收；全部留在未提交工作区。

## 待永杰（不再试跑）
1. dispatch_resumes… 仍超时，且新增 iteration_legacy_exhausted… 超时：恢复路径先持久合并要求可能遇到仅有旧归档、尚无任务记录的情况；选项：撤回该恢复路径改动 / 下一批补旧归档建档与恢复测试。
2. room_agent_relay_reaches… 专项超时、全量通过：未确认时序或实现问题；选项：下一批隔离复现 / 暂保留未提交的行为断言。
3. task_review_waits_for_rumi… 专项通过、全量超时：全量出现额外 hub 失败，不能认定无回归；选项：撤回测试等待助手改动并重新验收 / 下一批定位并行时序。

## 测试临时目录收口

测试夹具统一复用仅在 `cfg(test)` 下编译的 `crate::test_util::scratch()`，目录为
`std::env::temp_dir()/rumi-test/<pid>-<nid>`，不再在 `target/` 写历史或调度夹具。
每个测试进程首次调用时用 `Once` 清理该根目录下修改时间超过一小时的目录；
不跟随符号链接，不删除普通文件。测试可继续主动删除自身目录，异常中断留下的目录由后续测试进程回收。
清理失败会显式使测试失败，不静默积累。

A 验证：全量 738 passed / 7 failed / 4 ignored；剩余七项为本批 B 的 TUI 测试。
全量前后比较 `target/` 的一级目录，未新增测试临时目录；hub WAIT 未改。
