# 最短路径性能改进 2/3/4：改前/改后同口径对比

- 任务卡：`1a28562aa87-499`（第三次派发）。输入版本：`origin/main@45ccc292`。
- 代码提交：`be624cdf`（`perf(ledger/archive): 最短路径 2/3/4 同口径提速`），
  经 `rumi worktree land` rebase 到 `origin/main` 并推远端。land 时
  `origin/main` 仍在 `45ccc292`，本卡提交直接快进其上，代码提交号不变。
- 实测日期：本轮（本机 Mac Studio，darwin，共享机器、非沙箱）。所有数字均为
  本轮实测原始输出，原始日志见同目录：
  - `shortest-path-perf-2-bench.log`（10k 卡／100MB 同进程交错 A/B）
  - `shortest-path-perf-2-test-default.log`（全量 `cargo test --locked -p rumi`，默认线程，绿）
  - `shortest-path-perf-2-test.log`（同套件 `--test-threads=4`，绿，留作负载对照）
- 测量环境：`cargo test` debug（unoptimized）test profile；临时数据目录
  （`std::env::temp_dir()`），不写 `~/.rumi`。

## 一、测量方法（同口径 A/B）

新增门控基准 `src/ledger/task/perf_bench.rs::shortest_path_234_ab_at_scale`
（`RUMI_PERF_SHORTEST_PATH=1` 才运行，正常 `cargo test` 不触发）。**同一进程、
同一份数据**上交错计时「改前链路 old」与「改后链路 new」，排除跨运行机器负载
差异（共享机器负载波动大，跨进程绝对值不可互比）：

- 卡规模：**10,000 张现代房间卡**（来源字段齐全、有 `dispatch_id`、`scope=room`，
  每 10 张一张依赖前卡），每卡一条 job 行；`rounds=20`。
- chat 规模：**100MB 合成 room 聊天**（`100,000,046` 字节，纯 room 行、含多字节），
  `limit=50`，`rounds=20`。
- old 闭包即改前链路本身：① `query(limit=usize::MAX)+view` 全量投影；
  ② `query(MAX)+view_one`；③ `read_room_chat_tail_forward`（保留的改前顺读实现，
  `#[cfg(test)]`）。new 闭包即改后链路。每轮先 old 后 new 交错累加。
- 正确性门：基准内断言 old/new 输出一致（可见性布尔、单卡 `Some`、chat 50 条
  逐条 id 相等），不一致即 panic，杜绝「为提速改语义」。

可复跑命令：

```sh
RUMI_PERF_SHORTEST_PATH=1 cargo test --locked --lib \
  ledger::task::perf_bench::shortest_path_234_ab_at_scale -- --nocapture --test-threads=1
cargo test --locked -p rumi                       # 全量回归
```

## 二、三条链路改前/改后对比（20 轮累计 / 单次均值）

| 链路 | 口径 | 改前 old | 改后 new | 单次均值 old→new | 提速 |
|---|---|---|---|---|---|
| ① `dependencies_visible`（needs_board=true） | 10k 卡 | 2508ms | 720ms | ≈125.4ms → ≈36.0ms | ≈3.5× |
| ② Hub 单卡详情 `send_task_detail` | 10k 卡 | 1479ms | 0ms | ≈74.0ms → <0.05ms | >1000× |
| ③ `read_room_chat_tail` | 100MB chat | 9765ms | 0ms | ≈488.3ms → <0.05ms | >1000× |

原始输出（`shortest-path-perf-2-bench.log`）：

```
[perf] 234 cards rows=10000 rounds=20 (interleaved, same process): dependencies_visible old=2508ms new=720ms | single_card_detail old=1479ms new=0ms
[perf] 234 chat chat_bytes=100000046 rounds=20 (interleaved, same process): read_room_chat_tail old=9765ms new=0ms
```

`new=0ms` 表示 20 轮累计不足 1ms（`Instant::elapsed().as_millis()` 截断），
即单次亚毫秒级；②③ 改后均为 O(1)／O(尾部块) 量级。

## 三、各链路改动与语义保真

### ① `dependencies_visible`（`src/ledger/task/projection.rs`）

**卡面原文要求「needs_board 时短路（board 不需要依赖可见性判定）」未照字面实现，
原因如下（语义保真，不放宽 fail-closed）：**

`needs_board=true` 的真实含义是「依赖里含**旧对话行／DM 卡**，需要按来源规则做
完整可见性判定」，**不是**现代 board 卡。若按字面在 `needs_board=true` 时直接
`return true`，会放宽 DM 传递可见性，直接破坏既有回归
`hub::dispatch::relay_record_tests::dependency_lookup_preserves_visibility_and_checks_transitive_edges`
（guest 依赖 public 卡、其传递依赖 private 是 owner 的 DM，必须被拒）。该回归本轮
仍通过。故改为**保语义快捷路径**：

- 缓存命中且**每个目标 id 都是非软删、来源字段（from/goal）齐全、scope 为
  room/dm 的记录卡**时，可见性完全由记录决定：用**空 job 行＋目标过滤**复用同一套
  `view_in_repo` 判定，省去整读 `log/jobs` 与全表投影富化。
- 任一目标缺记录或来源字段（旧对话行）→ **回落原全量 `query+view` 路径**，
  可见性语义一字不放宽。

实测 ≈3.5×（125ms→36ms）。改后仍有的 ≈36ms 来自 `view_in_repo` 内 `all(data)`
对 10k 记录文件的读取——这是**刻意复用同一套 view 判定以保证语义零分歧**的代价；
若手写一套缓存可见性判定可再降到 O(目标数)，但需复刻 `task_list` 的 room/dm 过滤、
merge 源排除、cleared 处理等全部边界，超出 patch 尺度且有语义漂移风险，本轮不做。
真实调用方 `scheduler::validate_dependencies` 对现代卡算得 `needs_board=false`，
本就走 merge 缓存短路（无盘读）；本快捷路径覆盖的是 `needs_board=true` 中目标恰为
现代记录卡的子集。

### ② Hub 单卡详情链（`src/hub/jobs.rs::send_task_detail` + `projection::detail`）

新增 `projection::detail(data, person, id)`：走 `projected(data, id)`（O(1) 单记录
投影＋依赖叠加）。软删卡按 `task_from_record` 补进（不按提出人过滤、不计
context_bytes，与 `view_with_deleted` 一致）；现代卡按 scope 判可见（room 全员、
dm 仅 from/runner），merge 源排除走缓存，context_bytes 取缓存或实测。
**仅对「明确可见的现代记录卡／软删卡」返回 `Some`，其余一律 `None`**；
`send_task_detail` 先试 `detail`，`None` 时**回落原 `query(MAX)+view_one`**。
故 `Some(detail) ⟹ Some(view_one)`，不放宽可见性。新增等价回归
`projection::tests::detail_matches_view_one_visibility`（room/dm-owner/dm-guest/
软删/被吸收/merge 卡 × owner/guest，断言 `detail.is_some()==view_one.is_some()`
且 id/status/goal/title 一致）。实测 >1000×（74ms→亚毫秒）。

### ③ `read_room_chat_tail` 尾部化（`src/agent/archive.rs`）

改前：`BufReader` 从文件头顺读整文件收集 room 行。改后：从文件尾按 **64KB 块倒扫**，
`memchr` 定位行边界、`job_log_utf8` 校验块、`decode_log_field` 解析，收集到
`2*cap` 条 room 行或文件头即止；`cap=limit.max(1)`。id 口径
`chat-{ts}-{slot}` 完全保留：未达文件头时所有保留行 `slot=cap`；达文件头共 k 行时
`slot=min(k-1-i, cap)`，与改前顺读的全局序号 `min(j, limit)` 逐条一致（客户端
`seen_hist` 去重依赖该 id 稳定）。新增等价回归
`archive::tests::room_chat_tail_matches_forward_on_clean_files`（4000 行、含 dm 与
多字节、跨多块，limits `[0,1,2,50,80,5000]` 断言 new==forward）。实测 >1000×
（488ms→亚毫秒）。

**一处有意的行为变化（非 fail-closed 放宽）：** 改前顺读遇到首个非法 UTF-8 行会
`BufReader::read_line` 报错并**中断整读**（其后所有行丢失）；改后倒扫**跳过坏行**
继续（与 `store::last_job_phase_scan` 的 P0 先例一致，基线报告已背书）。
`room_chat_tail_preserves_legacy_rows_and_escapes` 的坏行用例期望据此更新
（坏行后仍取到后续有效行）。fail-closed 指 `check_invariants`／自动验收，本轮未触碰。

## 四、全量测试

`cargo test --locked -p rumi`：**736 passed; 0 failed; 4 ignored**（默认线程，
日志 `shortest-path-perf-2-test-default.log`）。

负载说明：共享机器默认并行下，`agent::rig_loop::tests::streaming_reasoning_reaches_the_session_before_the_final_answer`
（起真实 TCP server＋5s 超时的流式测试）曾在两次默认线程运行中因机器负载超时失败；
该测试单独运行通过、`--test-threads=4` 全量通过（736/0）、基线 `45ccc292` 默认线程
全量亦通过（733/0），且本卡改动仅涉 archive/jobs/projection/perf_bench 四文件、
与 rig_loop 无共享代码路径——确认为共享机器负载抖动，非本卡回归。最终默认线程
全量复跑已绿（736/0），见 primary 日志。

## 五、尺度与边界

- 仅 patch 级修复：保持现有结构与公共接口签名，未重写模块、未换架构、未搬移文件。
  `detail` 为新增 `pub fn`（经 `pub use projection::*` 导出），`send_task_detail`
  仅加「先 detail 后回落」分支；`read_room_chat_tail_forward` 为 `#[cfg(test)]` 对照。
- 不改协议、不放宽 fail-closed；可见性快捷路径均带回落，语义零放宽（见 §三）。
- 卡面「10k 卡」口径：基线报告 `shortest-path-perf.md` 实为 rows=4000；本轮按验收
  要求提升到 **10k 卡／100MB** 同口径重测，数字以本轮 A/B 为准。