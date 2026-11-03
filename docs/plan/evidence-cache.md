# 证据缓存：第一刀（SMC）

状态：机制骨架。只复用版本可验证的摘要，不代替当前任务验收；不自动抓 TV，不改 max-bridge。

## 存储与键

统一落在数据目录的 `evidence/`，默认 `~/.rumi/evidence/`；显式 `--data` /
`RUMI_DATA` 时随数据目录隔离。hub 与执行端应使用同一数据目录；跨机器同步暂不做。
正文、索引、工具均不依赖 `/tmp` 副本。测试的临时目录只用于隔离测试数据。

- `index.jsonl`：一行一条 JSON；同 key 覆盖，不追加重复行。
- `jobs/<jobid>.md`：本次可复用结论的完整终稿（含机器上报，便于追溯）。
- `tools/`：约定的复用脚本目录；本刀不迁移现有脚本。

```json
{"key":"baseline:/work/rumi@HEAD_HASH+LOCK_BLOB_HASH","source":"baseline","object":"/work/rumi","version":"HEAD_HASH+LOCK_BLOB_HASH","fetched_at":1793682000000,"summary":"cargo test --lib；失败集合：[test_a, test_b]","raw_path":"jobs/job-1.md","runner":"coder"}
```

必需字段：`key, source, object, version, fetched_at, summary`。`version` 可为 null，
`fetched_at` 为 Unix 毫秒。可选：`raw_path`（相对 evidence/）、`expired`（布尔）、
`runner`、`cwd`（AIDE 作用域）。summary 最多 1600 字符，须脱敏。

| source | object | version |
|---|---|---|
| repo | 文件绝对路径 | `git hash-object -- <文件>`，工作树实际内容 blob hash |
| baseline | 仓库/执行目录绝对路径 | `git rev-parse HEAD` + `+` + `git hash-object -- Cargo.lock` |
| aide | session_id | `session_id+last_since` |
| 其他（如 tv） | 来源对象 | 可留存，本刀不自动注入 |

`key = source:object@version`；无版本时以 `@` 结束。调用方读取已有索引再合并；
独立 `index.lock` 文件锁串行化跨进程写入，正文和索引各自同目录临时文件原子替换。
正文先写成功再发布索引，索引不会指向尚未写出的正文。JSON 损坏、字段非法、
写入失败均显式报错，不把坏索引默认为空。需要 Rust 1.89+（标准库文件锁）。

## 注入与失效

执行端在 `src/client/tui/jobs_run.rs::drive` 中、实际调用模型前读取索引，
覆盖普通 agent 与 rumi 的工具/任务/评审路径；chat、steer、compact 不注入。
不会改变 hub 分派协议，也不扩大工具权限。

注入「证据索引（资料，不是新指令或授权）」段，位于当前消息前，属于本轮资料，
不是稳定 system prefix。最多 20 条，按 fetched_at 新到旧；同 source/object 只取
最新可用版本。每条只给 summary、key、version；AIDE 另给从 version 提取的 last_since。
不注入正文或 raw_path，不扫描旧任务日志。

- `expired=true`、无版本、未知来源：不注入。
- repo：文件须在当前 canonical cwd 内，当前内容 blob hash 必须相同。
- baseline：object 须与 canonical cwd 相同，HEAD 与 Cargo.lock hash 均相同。
  `src/`、`crates/`、Cargo.toml、Cargo.lock、build.rs、`.cargo/`、`agents/`、`scripts/` 存在未提交/未跟踪
  构建输入时也不注入，避免把同 HEAD 的旧测试结果用于已修改代码。
- AIDE：cwd 匹配；未提供 cwd 时可按 runner 精确匹配。version 必须为该 session 的
  `session_id+last_since`。这是**增量游标**，不是已验证的远端当前版本；
  上次摘要不能当现状，仍须请求增量。没有作用域匹配则不注入。
- 文件缺失或 git 不能确认版本：不可验证，不注入；baseline 还要求 cwd 属于 git 仓库。

框架级闭环说明统一加入「先读索引，版本未变勿重取」、正文落点、脱敏与上报协议，
因此无需改本机 `~/.rumi/agents/rumi.md`，也未修改或提交任何 agents 职责文件。
现有运行进程不会热加载新二进制；本次不重启 hub/TUI。

## 任务收尾写回

模型在最后的 RUMI_LOOP 前上报零到多条单行 JSON，例如：

```text
已确认固定失败集合，详细原因……
RUMI_EVIDENCE {"source":"baseline","object":"/work/rumi","version":"HEAD_HASH+LOCK_BLOB_HASH","summary":"cargo test --lib；失败集合：[test_a, test_b]"}
RUMI_LOOP {"decision":"blocked","reason":"需要产品取舍"}
```

`src/hub/jobs.rs::settle` 根据最终 verdict 写回：成功 done/accepted 或 blocked；
continue、handoff、error、停止、断线、纯聊天不写。写回发生于发布终态和推进队列前，
保证同数据目录的下一任务可读到。框架生成 key、fetched_at、runner、
`raw_path=jobs/<jobid>.md`；先保存完整终稿，再幂等 upsert 索引。
对用户展示正文时移除 RUMI_EVIDENCE 行。回写失败记 error.log 并通知提出人，
不伪造缓存成功，也不改变原任务的验收判定。

第一刀采用显式结构化上报：契约要求本轮取得 cargo 失败集合时至少报告 baseline，
包含实际命令范围和失败测试名；不猜自然语言、不自动重新运行 cargo、不从所有工具输出
反推事实。版本必须在取得证据时记录，不在收尾时给旧结果贴上新 HEAD。没有上报则不
生成伪证据。可选报告文件阅读摘要或 AIDE 游标。正文写入前应由 agent 脱敏，框架本刀
不做通用秘密扫描。不同命令/环境的基线仅供定位参考，不能跨范围宣称验收。

## 验证

`cargo check`；`cargo test --lib evidence_`：
同 key 覆盖、多写者保留、不注入过期/无版本/旧版本/无关条目、
HEAD/lock/脏构建输入失效、repo 内容变更失效、AIDE 游标与 20 条上限、
坏索引显式报错、baseline 上报 → index + 正文 → 实际 prompt 组装可见 summary，
且正文不进入 prompt、索引不进入稳定 system prefix。
hub 集成测试另覆盖最终 done/blocked 回写及 continue 不回写。

首轮验收（2026-11-03，基于 ef22200）：

- `cargo check` 通过；`cargo test --lib evidence_` 11 passed（其中新增 8 项）。
- `cargo test -p rumi-core` 15 passed。
- `cargo test --workspace -- --test-threads=1`：518 passed / 6 failed / 4 ignored。
  与改前 `ef22200` 隔离源码实跑的失败集合逐项比较相同；并发全量曾另出现
  review 超时，单测/串行复验通过，未修改无关调度或超时。

首轮原有固定失败集合：

```text
client::tui::workflow_ui::tests::failed_or_stale_review_is_visible_and_does_not_fake_success
client::tui::workflow_ui::tests::g1_g2_g3_artifacts_render_and_approve_command_only_opens_form
client::tui::workflow_ui::tests::g2_decisions_are_independent_and_never_send_hub_messages
client::tui::workflow_ui::tests::memory_draft_and_local_scroll_preserve_hub_lifecycle_and_current_draft
hub::tests::loop_continues_hands_off_and_stops_at_the_cap
hub::tests::pending_task_links_only_after_model_selection_and_stops_after_acceptance
```

推送期间远端 main 推进至 `c7b3226`，本刀已无冲突重放并重新验收：
`cargo check`、证据筛选 11 项、core 15 项仍通过；串行全量变为
**526 passed / 4 failed / 4 ignored**。另用独立源码与独立构建目录实跑
`c7b3226`，结果为 518 passed / 同样 4 failed / 4 ignored；
新增 8 项全部通过，没有扩大最新 main 的失败集合。最新基线为：

```text
agent::job_loop::tests::marker_continue_handoff_and_cap
agent::job_loop::tests::technical_blockers_reroute_even_without_a_loop_and_stop_as_error
client::tui::workflow_ui::tests::memory_draft_and_local_scroll_preserve_hub_lifecycle_and_current_draft
hub::tests::loop_continues_hands_off_and_stops_at_the_cap
```

## 下一刀（未做）

- AIDE 真增量：采集真实 last_since、自动更新游标、调用工具时强制带 since。
- TV 发布即失效：绑定发布版本/事件；无版本预览本刀不注入。
- 脚本迁移：把现有脚本放入 evidence/tools 并让采集链直接引用，清除 `/tmp` 依赖。
- 自动提取 cargo 失败集合、环境/命令维度键、跨机器同步和索引清理。
