# 账本身份定案与残留语义清理（2026-12-17 实测）

本文件是 `1a280ad9f95-3aa3` 交付的可回读证据：身份定案、迁移口径、实测数字与逐条对照。代码与长期口径见 `docs/MAINTENANCE.md`。

## 1. `log/jobs` 的身份：执行历史（不是活跃索引）

- 定案：`log/jobs` 是**执行历史**。保留集 = 快照仍在原处的卡（`!archive_moved()`，含软删除、含自动收口）的卡号与 `jobs[]`，外加 `log/queue.json` 里排队中的 job。唯一自动回收路径是归档清理把文件搬走并校验摘录（`archive_moved`）。
- 代码：`src/ledger/task/store.rs` 的 `retention_ids`、`src/hub/prune.rs` 的 `prune_jobs` / `cleanup_task_artifacts`、`src/agent/archive.rs` 头部注释。

### 实测（真实代码跑在 `~/.rumi` 的副本上，不动真实数据目录）

做法：把 `log/jobs`、`log/queue.json`、`log/task/*.json` 拷到临时目录，用 `hub::prune::run` 实际执行一次，再统计 `jobs[]` 引用悬空比例（引用在 `log/jobs` 里找不到对应行的比例）。

| 保留规则 | 执行前悬空 | 执行后悬空 | 本次回收行数 |
|---|---|---|---|
| 旧规则（活跃卡：未删除且未归档搬走） | 1077 / 1602 = 67.23% | 1078 / 1602 = 67.29% | 6002 |
| 新规则（快照仍在原处） | 1077 / 1602 = 67.23% | **1077 / 1602 = 67.23%** | 5902 |

读法：既有 67.23% 的悬空是历史裁剪已经造成的损失，不可恢复；新规则下**处理后悬空比例保持 67.23%，新增悬空 0 条**（旧规则每跑一次还会再丢 1 条引用）。回收的 5902 行只属于已归档搬走的卡。
两次测量之间线上 hub 仍在追加 `log/jobs`，所以两轮执行前总行数略有差异（45608 / 45665），不影响引用统计（refs 均为 1602）。

## 2. `deleted` / `archived` 收敛为一种语义

- `deleted`（布尔）＝可见性；`auto_closed`（布尔）＝自动收口；`archived`（字符串）＝**只存归档目录路径**，不再塞 `auto/done`、`auto/cancelled`。
- 统一判定：`TaskRecord::closed_off() = auto_closed() || archive_moved()`，替换旧代码里散落的 `archived.is_empty()`（`hub/jobs.rs`、`hub/scheduler.rs`、`task_ops.rs`、`notify.rs`、`ledger/task/projection.rs`、`ledger/task/store.rs`）。
- 旧数据迁移：`ledger::task::migrate_legacy` 在读盘（`load_disk`、`cron_input`）与落盘（`save_snapshot`）边界幂等执行：把 `archived` 里的 `auto/*` 标记搬进 `auto_closed=true` 并清空 `archived`。**`deleted` 与终态一律不动**，可见状态不变；`closed_off()` 对迁移前后的卡给出相同结果（`ledger/task/tests.rs` 的 `legacy_auto_archive_marker_migrates_without_changing_visibility`、`archive_path_is_not_touched_by_migration`）。

## 3. 旧数值 priority：逐条对照

处理方式：**不再排期的卡**（`deleted`、已收口/归档搬走、或执行已终态）若 `priority` 不在 {0,1,2} 且非 `AUTO_PRIORITY`，显式归一到 **P1（1）**，原值写入 `legacy_priority` 留底；仍会排期的活跃卡（planned/queued/running/paused）**不改写**，因为调度器按原始整数排序。

实测受影响卡：**40 张**（`~/.rumi/log/task`，2026-12-17 快照；任务描述里的 41 张与本次实测差 1 张，以本次盘上实测为准）。全部为终态或已删除，可排期的 0 张，迁移无调度副作用。

| 卡号 | 旧 priority | 处理后 priority | legacy_priority | 状态 | 删除 | 归档 |
|---|---|---|---|---|---|---|
| `1a235756ae2-181` | 50 | 1（P1） | 50 | paused | 已删除 | 原处 |
| `1a239a1b340-62` | 3 | 1（P1） | 3 | done | 已删除 | 归档搬走 |
| `1a23a30297a-1fc` | 7 | 1（P1） | 7 | cancelled | 已删除 | 归档搬走 |
| `1a23a3092bf-206` | 6 | 1（P1） | 6 | done | 已删除 | 归档搬走 |
| `1a23a30eda7-20c` | 9 | 1（P1） | 9 | cancelled | 已删除 | 归档搬走 |
| `1a23a30fbb8-20e` | 7 | 1（P1） | 7 | done | 已删除 | 自动收口 |
| `1a23a312ec8-214` | 10 | 1（P1） | 10 | cancelled | 已删除 | 归档搬走 |
| `1a23a312f44-216` | 5 | 1（P1） | 5 | done | 已删除 | 自动收口 |
| `1a23a314397-218` | 4 | 1（P1） | 4 | done | 已删除 | 自动收口 |
| `1a24209f0f7-fa` | 40 | 1（P1） | 40 | done | 已删除 | 自动收口 |
| `1a243ae3c89-32` | 8 | 1（P1） | 8 | done | 已删除 | 自动收口 |
| `1a24a99edb1-183` | 5 | 1（P1） | 5 | paused | 已删除 | 原处 |
| `1a24ac220dc-3c` | 55 | 1（P1） | 55 | cancelled | 未删除 | 自动收口 |
| `1a24ac24787-42` | 50 | 1（P1） | 50 | cancelled | 未删除 | 自动收口 |
| `1a24ac296de-49` | 55 | 1（P1） | 55 | paused | 已删除 | 原处 |
| `1a2599854f8-14f` | 60 | 1（P1） | 60 | paused | 已删除 | 原处 |
| `1a259e3677a-c3` | 80 | 1（P1） | 80 | cancelled | 未删除 | 自动收口 |
| `1a25a62f276-180` | 3 | 1（P1） | 3 | blocked | 已删除 | 原处 |
| `1a25c3d6138-1992` | 5 | 1（P1） | 5 | done | 未删除 | 自动收口 |
| `1a25c67113f-1c05` | 5 | 1（P1） | 5 | done | 未删除 | 自动收口 |
| `1a25c74737a-1ce3` | 60 | 1（P1） | 60 | done | 未删除 | 原处 |
| `1a25fec9579-160` | 5 | 1（P1） | 5 | cancelled | 未删除 | 自动收口 |
| `1a25fff0956-248` | 3 | 1（P1） | 3 | done | 未删除 | 自动收口 |
| `1a26059f068-489` | 90 | 1（P1） | 90 | cancelled | 已删除 | 自动收口 |
| `1a260604467-503` | 60 | 1（P1） | 60 | cancelled | 未删除 | 自动收口 |
| `1a26244f51e-4896` | 90 | 1（P1） | 90 | cancelled | 未删除 | 自动收口 |
| `1a262452cd2-48ab` | 85 | 1（P1） | 85 | cancelled | 未删除 | 自动收口 |
| `1a262457b35-48c7` | 75 | 1（P1） | 75 | cancelled | 未删除 | 自动收口 |
| `1a2660f5cde-119b` | 60 | 1（P1） | 60 | cancelled | 已删除 | 原处 |
| `1a2660f5e87-119e` | 60 | 1（P1） | 60 | cancelled | 已删除 | 原处 |
| `1a2660fe1f9-11b2` | 55 | 1（P1） | 55 | cancelled | 已删除 | 自动收口 |
| `1a2666616e9-148d` | 3 | 1（P1） | 3 | cancelled | 已删除 | 自动收口 |
| `1a266663c5a-1495` | 4 | 1（P1） | 4 | cancelled | 已删除 | 自动收口 |
| `1a2667c5c9a-158c` | 7 | 1（P1） | 7 | cancelled | 已删除 | 原处 |
| `1a2667c8906-1592` | 6 | 1（P1） | 6 | cancelled | 已删除 | 原处 |
| `1a26a3976c3-d` | 99 | 1（P1） | 99 | cancelled | 未删除 | 自动收口 |
| `1a26a3a96fd-47` | 99 | 1（P1） | 99 | cancelled | 未删除 | 自动收口 |
| `1a26a7b66db-2a2` | 80 | 1（P1） | 80 | blocked | 已删除 | 原处 |
| `1a26aefc4bc-14` | 5 | 1（P1） | 5 | blocked | 已删除 | 原处 |
| `1a26ce390c7-43` | 5 | 1（P1） | 5 | blocked | 已删除 | 原处 |

处理前这些值经 `tier_from_priority` 一律显示成 P0；处理后显示 P1 且原值可回读。

## 4. `historical_fields` 里的 4 个未知键

`queue_seq`、`empty_continue_streak`、`technical_continue_streak`、`technical_continue_error` 是上一轮字段清理 retired 的只写内核键，由 `migrate_legacy` 在读盘/落盘边界清除，不再随保存原样保留（实测盘上分别有 856 / 832 / 832 / 832 张卡带这些键，下一次读写即清）。
执行器注入的业务键（`aide_sessions`、`workflow_id`、`iteration`、`aide_execution_session` 等）**保留**：内核不固化也不删除执行器业务字段。

## 5. 验证

`cargo test --locked --workspace`：lib 650 passed / 0 failed / 3 ignored；`rumi_core` 10 passed / 0 failed。
