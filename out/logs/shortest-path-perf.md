# 最短路径与速度专项：三条链路量化 + 一项 P0 落地

- 基线：`main@7b056828`；交付版本：本卡 worktree（`1a282127afb-de8`）提交，
  经 `rumi worktree land` rebase 推远端。land 时 origin/main 已前进到 `7963e7bf`
  （他卡「方向 B 结案口径」，非本卡改动），本卡提交 rebase 其上；基线前进部分
  与本卡改动文件零重叠（store.rs / archive.rs / projection.rs / Cargo 均未被其触碰）。
- 实测日期：2026-12-17（本机 Mac Studio，darwin）。所有数字均为本轮实测原始输出，
  原始日志见同目录 `bench-before-ledger.log`、`bench-before-hub.log`、
  `bench-after-ledger.log`、`bench-after-hub.log`、`bench-ab-last-job-phase.log`。
- 测量环境：`cargo test` debug（unoptimized）test profile，临时数据目录
  （`std::env::temp_dir()`），不写 `~/.rumi`；归档基准只读复制真实 `~/.rumi/log/jobs`、
  `log/chat` 到临时目录。
- 口径对齐《P-Rumi-架构改进评审》单卡投影基线：rows=4000、rounds=20（冷读 rounds=3、
  归档全量回放 rounds=3、A/B rounds=10）。跨轮绝对值不可直接互比（基线提交与机器负载
  不同），本轮只保证口径一致；P0 收益以同进程交错 A/B 为准，排除跨运行负载差异。
- 日志量级说明：卡面估计 `~/.rumi/log` 约 550MB；本轮实测 `du -sh ~/.rumi/log` = 242MB，
  其中 `log/jobs` ≈ 100MB（基准运行时 100,327,409 字节、60,131 行）、`log/chat` ≈ 5.6MB
  （5,662,677 字节），其余为 archive/t/task 等子目录。基准按实际 jobs/chat 复制件测量。

## 可复跑命令

交付版本（全部基准，环境变量门控，正常 `cargo test` 不运行）：

```sh
RUMI_PERF_SHORTEST_PATH=1 cargo test --locked --lib ledger::task::perf_bench -- --nocapture --test-threads=1
RUMI_PERF_SHORTEST_PATH=1 cargo test --locked --lib hub::dispatch::relay_record_tests::list_sessions_round_trip_at_scale -- --nocapture --test-threads=1
```

基线对照（`bench-before-*.log` 的取法）：在 `7b056828` 检出上仅叠加基准夹具
（`src/ledger/task/perf_bench.rs`、`mod.rs` 注册、`relay_record_tests.rs` 的
`list_sessions_round_trip_at_scale`，不含 `store.rs` 改动），跑同样两条命令。

P0 单测（无门控，随全量测试运行）：

```sh
cargo test --locked --lib ledger::task::store::tests
```

## 路径 1：`store.rs::matching` 列表／依赖可见性／恢复（rows=4000）

夹具：4000 张卡（每 10 张一张 Queued 且依赖前卡）+ 每卡一条 job 行 + 目标卡一条
follow-up error 行。原始输出（`bench-after-ledger.log`，交付版本）：

```text
[perf] matching rows=4000 rounds=20 (cold rounds=3): cold_matching=541ms cold_all_disk=501ms warm_matching=161ms list=177ms list_open=200ms recovery_predicate=3ms dependencies_visible=1670ms
```

折算每轮：cold_matching≈180ms、cold_all_disk≈167ms、warm_matching≈8.1ms、
list≈8.9ms、list_open≈10ms、recovery_predicate≈0.15ms、
**dependencies_visible≈83.5ms**。

占比结论：
- 缓存命中后 `matching` 本身（clone+排序）只占列表路径小头（8.1ms/轮）；
  冷读回落 `all_disk`（逐文件读盘+解析+排序）≈167ms/轮，是冷启动成本。
- **依赖可见性是列表/派发链最大单项**：`dependencies_visible`
  （`src/ledger/task/projection.rs:179`）在 `needs_board=true` 时绕过缓存，
  每次走全量 `ledger::query(limit=usize::MAX)` + 全表 `view` 投影，83.5ms/轮，
  约为 warm matching 的 10 倍。调用方：`src/hub/scheduler.rs:444`、
  `src/hub/jobs.rs:1769`（后者恒传 true）。
- 恢复谓词路径（paused+待确认）0.15ms/轮，缓存下可忽略。

## 路径 2：`archive.rs` log/jobs 与 log/chat 回放（真实日志量级）

原始输出（`bench-after-ledger.log`，jobs=100,327,409 字节 / 60,131 行，
chat=5,662,677 字节，source=copy-of-real-~/.rumi/log）：

```text
[perf] archive source=copy-of-real-~/.rumi/log jobs_bytes=100327409 chat_bytes=5662677 job_rows=60131 : read_job_lines_full rounds=3 =1253ms read_job_lines_selected rounds=3 =316ms read_room_chat_tail rounds=20 =242ms save_recent_job rounds=20 =71ms save_no_job rounds=20 =2411ms
```

折算每轮：read_job_lines_full≈418ms、read_job_lines_selected≈105ms、
read_room_chat_tail≈12.1ms、save_recent_job≈3.6ms、save_no_job≈120ms。

线性成本结论：
- `read_job_lines`（`src/agent/archive.rs:381`）全量与按 id 过滤都是 O(文件大小)：
  100MB 全量回放 418ms/轮；过滤只省解析不省读盘（105ms/轮）。
  `read_room_chat_tail`（`src/agent/archive.rs:709`）顺序整读 chat 文件，
  O(文件大小)：5.6MB 时 12.1ms/轮，随 chat 增长线性放大。
- **写路径放大**：每次 `save()` 落卡都经 `check_invariants → last_job_phase`
  整读 `log/jobs`。基线（`bench-before-ledger.log`，7b056828+夹具）：

```text
[perf] archive source=copy-of-real-~/.rumi/log jobs_bytes=98583738 chat_bytes=5649086 job_rows=58996 : read_job_lines_full rounds=3 =698ms read_job_lines_selected rounds=3 =273ms read_room_chat_tail rounds=20 =178ms save_recent_job rounds=20 =1221ms save_no_job rounds=20 =3452ms
```

  基线 save_recent_job≈61ms/轮、save_no_job≈172ms/轮——活跃卡每落一次卡就整读
  一遍 ~100MB 日志，是「派单→执行→交付→复核→结案」全链每次状态落盘的固定税。
  （before/after 为不同进程运行，归档读盘绝对值受机器负载影响有漂移；
  P0 收益以下方同进程交错 A/B 为准。）

## 路径 3：单卡 show／任务追问／list_sessions 往返（rows=4000、rounds=20）

原始输出（`bench-after-ledger.log`）：

```text
[perf] single-card rows=4000 rounds=20: projected=0ms show_tool=1ms legacy_query_view_one=892ms followup_merge_requirement=55ms
```

折算每轮：projected≈0.02ms、show_tool≈0.05ms、legacy_query_view_one≈44.6ms、
followup_merge_requirement≈2.8ms。

list_sessions Hub 段往返（`bench-after-hub.log`，进程内 mock LLM + mock MCP 即时应答，
量 Hub 侧提及路由+工具清单+MCP 往返+房间落账，不含真实 LLM 推理与外网时延）：

```text
[perf] list_sessions rows=4000 rounds=20: hub_round_trip_total=92ms first_round=22ms (in-process mock LLM + mock MCP; no real LLM/network latency)
```

折算：Hub 段≈4.6ms/轮，首轮 22ms（含工具清单/连接建立）。基线对照
（`bench-before-hub.log`）：total=97ms、first_round=26ms——Hub 段本身不是瓶颈。

结论（与《P-Rumi-架构改进评审》同口径 rows=4000、rounds=20）：
- 现行 `projected()` 单卡投影 + `rumi_task show` 工具链已是毫秒级以下
  （0.02 / 0.05ms/轮），评审笔记里「单卡投影优化」收益在本轮口径下保持。
- 遗留链 `ledger::query(全量) + view_one`（`src/ledger/task/projection.rs:153`，
  Hub 侧调用 `src/hub/jobs.rs:1600`）仍要 44.6ms/轮，是单卡路径的主要残留成本。
- 追问落账段（resolve+load+merge_requirement）2.8ms/轮，可忽略。

## P0 已落地：`last_job_phase` 尾部倒扫（不改协议、不放宽 fail-closed）

改动：`src/ledger/task/store.rs:121`（`last_job_phase`）改为打开文件后交给新增的
`last_job_phase_scan`（`store.rs:132`）：从文件尾按 4MB 块倒扫，命中第一条 id 匹配
行即停；carry 拼接跨块半行，块级 UTF-8 校验（复用 `archive::job_log_utf8`，
release 走 simdutf8），坏块退回逐行校验、坏行跳过；`memchr` 定位块内首个换行。
`Cargo.toml` 增加 `memchr = "2"`（锁文件已有 2.8.3，`Cargo.lock` 仅 +1 行）。

语义边界（与旧整读逐条对齐）：
- 读失败/短读 → None，与旧实现一致（缺证据不做矛盾判断）；
- 旧实现整文件遇坏字节 → 整段检查失效；新实现坏行跳过、合法命中仍检查——
  **只会更严，不会放过原本矛盾的快照**；
- `check_invariants`（`store.rs:92`）的 fail-closed 判据（终态 phase 配
  NotExecuted/Planned 即拒绝）一字未动；写序「先落卡、后补 job 行」的合法领先语义不变。

同进程交错 A/B（`bench-ab-last-job-phase.log`，同一份真实 log/jobs 副本，
rounds=10，recent=尾部最新 id，absent=无命中全扫）：

```text
[perf] last_job_phase A/B jobs_bytes=100335285 rounds=10 (interleaved, same process): recent old=594ms new=21ms | absent old=864ms new=886ms
```

- **recent（活跃卡热路径）：59.4ms → 2.1ms/轮，约 28×**；
  对应 save_recent_job 61ms/轮（基线）→ 3.6ms/轮（交付版本）。
- absent（无 job 行的卡，最坏全扫）：86.4 → 88.6ms/轮，≈1.03×，持平。
  该路径仍是 O(文件)，根治需要索引，见改进项 5。

单测（`store.rs:539` 起 4 个，随全量测试运行，无门控）：
`tail_scan_returns_latest_matching_line`（chunk=1..4096 多块边界）、
`tail_scan_handles_eof_crlf_and_first_line_matches`（末行无换行/CRLF/首行命中/空文件）、
`tail_scan_reassembles_multibyte_lines_split_across_chunks`（多字节字符跨块切断）、
`tail_scan_skips_invalid_utf8_lines_without_losing_valid_matches`（坏行跳过且更新命中仍检出）。

## 改进项（按性价比排序；仅第 1 项本轮落地）

1. **[已落地 P0] `last_job_phase` 尾部倒扫** — `src/ledger/task/store.rs:121-202`。
   收益：活跃卡每次落卡省去整读 ~100MB 日志，59.4→2.1ms/轮（28×，A/B 实测）；
   全链每个状态落盘都受益。成本：~80 行 + 4 单测 + 1 个已有锁内依赖。
2. **[未落地] `dependencies_visible` board 路径短路** —
   `src/ledger/task/projection.rs:179-205`（调用方 `src/hub/jobs.rs:1769`、
   `src/hub/scheduler.rs:444`）。needs_board=true 时只查少量 id 却做全量
   query+全表 view：83.5ms/轮（实测），是列表/派发链最大单项。改为只投影目标 id
   及其 board/merged_from 相关行（或缓存记录+board 行索引），预期 83.5ms→~1ms/轮。
   风险：legacy/DM 来源规则与 board 合并源排除语义须逐条保持，需场景回归。
3. **[未落地] Hub 遗留单卡链迁移到 `projected()`** — `src/hub/jobs.rs:1600`
   （`view_one`，`src/ledger/task/projection.rs:153`）。实测遗留链 44.6ms/轮 vs
   projected 链 0.05ms/轮，预期 ~44ms→<1ms。风险：view_one 的软删卡回落与
   person 可见性语义需等价保留。
4. **[未落地] `read_room_chat_tail` 尾部化** — `src/agent/archive.rs:709`。
   现顺序整读 chat 文件（O(文件)，5.6MB 时 12.1ms/轮，随量线性涨）；复用本轮
   P0 的分块倒扫只读尾部 N 行，预期 O(文件)→O(尾部)，当前量级 12.1ms→~1ms/轮。
5. **[未落地] `read_job_lines` 回放索引化 / `save_no_job` 最坏路径** —
   `src/agent/archive.rs:381`、`src/ledger/run.rs:493`；`src/ledger/task/store.rs:132`。
   全量回放 418ms/轮、过滤 105ms/轮均 O(文件)；无 job 行的卡每次 save 仍全扫
   （~100ms@100MB，A/B 与旧持平）。根治需 job 行偏移索引或「卡→job 行存在性」
   侧车，涉及落盘布局与兼容回放，属 P1 量级，本轮不动。

## 机制必须项（不可改，本轮均未改）

- `check_invariants` fail-closed 矛盾判据（`store.rs:92-118`）：终态 phase 配
  NotExecuted/Planned 拒绝落盘；本轮只改读取方式，判据与 acceptance 语义未动。
- 自动复核 fail-closed 判据：未触碰任何相关文件（改动文件清单见下）。
- 「只写一本账」：任务卡快照为状态权威；写序「先落卡、后补 job 行」及终态卡配
  活跃 phase 的合法过渡语义不变；`TaskStatus` 执行结束与任务结案的区分不变。
- `crates/rumi-core` 协议字段：零改动（`git diff 7b056828 -- crates/rumi-core` 为空）。
- 坏证据处理只能更严：新尾扫对坏 UTF-8 行跳过而非整段失效，不会放宽检查。

## 未实测项（如实标注）

- 真实 LLM 推理时延与真实外网 MCP 服务往返：hub 基准用进程内 mock 即时应答，
  只量 Hub 段开销；list_sessions 工具端真实会话存储查询成本未量。
- 真实 TCP 客户端↔Hub 往返：基准走进程内 `on_client`，不含网络与序列化往返。
- release profile 绝对数字：全部基准为 debug test profile；release 下
  `job_log_utf8` 走 simdutf8、各循环优化不同，绝对值会变化（相对收益方向不变，
  但未实测 release 数字）。
- TUI 渲染／点击动作链时延。
- 卡面「~/.rumi/log 约 550MB」为估计值，本轮实测 242MB（见开头），未按 550MB
  合成样本外推。
- 跨轮与《P-Rumi-架构改进评审》历史绝对值（如 chain baseline≈7756ms/20）的直接
  对比：基线提交与机器状态不同，只对齐口径，不复用历史数字。

## 改动文件清单（交付版本 vs 7b056828）

| 文件 | 改动 |
|---|---|
| `Cargo.toml` | +`memchr = "2"`（锁内已有 2.8.3） |
| `Cargo.lock` | +1 行：rumi deps 增加 memchr |
| `src/ledger/task/store.rs` | `last_job_phase` 尾扫 + `last_job_phase_scan` + 4 单测 |
| `src/ledger/task/mod.rs` | 注册 `#[cfg(test)] perf_bench` 模块 |
| `src/ledger/task/perf_bench.rs` | 新增：环境门控基准（4 个测试） |
| `src/hub/dispatch/relay_record_tests.rs` | +`list_sessions_round_trip_at_scale`（门控） |
| `out/logs/shortest-path-perf*.md/.log`、`out/logs/bench-*.log` | 报告与原始输出 |

`crates/rumi-core` 零改动；`docs/` 零新增；自动复核与 acceptance 相关文件零改动。

## 全量测试

交付版本（land rebase 后的 worktree HEAD）`cargo test --locked -p rumi` 原样输出见
`out/logs/shortest-path-perf-test.log`（退出码见文件末行）。