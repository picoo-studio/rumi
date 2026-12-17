# 最短路径性能改进 5：log/jobs 回放索引化，改前/改后同口径对比

- 任务卡：`1a286075812-49e`。输入版本：`origin/main@cdcbe0d1`。
- 代码提交：`2f4cbdd1`（`perf(archive): log/jobs 回放版本缓存索引化，热读免整文件顺读`），
  经 `rumi worktree land` rebase 到 `origin/main` 并推远端。
- 实测日期：本轮（本机 Mac Studio，darwin，共享机器、非沙箱，load ≈3.7）。
  所有数字均为本轮实测原始输出，原始日志见同目录：
  - `shortest-path-perf-5-bench.log`（100MB/59087 行同进程交错 A/B）
  - `shortest-path-perf-5-test.log`（全量 `cargo test --locked -p rumi`，默认线程，绿）
  - `shortest-path-perf-5-test-threads4.log`（同套件 `--test-threads=4`，绿，负载对照）
- 测量环境：`cargo test` debug（unoptimized）test profile；临时数据目录
  （`std::env::temp_dir()`），不写 `~/.rumi`。

## 一、测量方法（同口径 A/B）

新增门控基准 `src/ledger/task/perf_bench.rs::shortest_path_5_ab_at_scale`
（`RUMI_PERF_SHORTEST_PATH=1` 才运行，正常 `cargo test` 不触发）。**同一进程、
同一份数据**上交错计时「改前顺读 old」与「改后索引读 new」，排除跨运行机器
负载差异（共享机器负载波动大，跨进程绝对值不可互比；perf-1 基线的
418ms/105ms 是另一轮运行的绝对值，只作量级参考，不作对比基准）：

- 数据：**合成 log/jobs 100,000,961 字节 / 59,087 行**（行均 ~1.7KB，含多字节
  填充，与 perf-1 基线 100MB/60131 行同量级），`rounds=20`。
- old 闭包即改前链路本身，原样保留为 `#[cfg(test)]` 对照实现：
  ① `read_job_lines_full_forward`（整读 + lossy + lines + filter_map parse）；
  ② `read_job_lines_selected_forward`（`read_selected_job_lines` 逐行顺读过滤）。
  new 闭包即改后 `read_job_lines`。每轮先 old 后 new 交错累加，首轮（冷读）
  单独记数。
- 正确性门：基准内**每轮**断言 old/new 输出逐行一致（`Vec<JobLine>` 全等，
  含全部 11 个字段），不一致即 panic，杜绝「为提速改语义」。
- ids 口径与基线一致：单个末行 id（`job-0059086`）。

可复跑命令：

```sh
RUMI_PERF_SHORTEST_PATH=1 cargo test --locked --lib \
  ledger::task::perf_bench::shortest_path_5_ab_at_scale -- --nocapture --test-threads=1
cargo test --locked -p rumi                       # 全量回归
```

## 二、两条路径改前/改后对比（20 轮累计 / 单次均值）

| 路径 | 口径 | 改前 old | 改后 new | 单次均值 old→new | 提速 |
|---|---|---|---|---|---|
| 全量读（ids=None） | 100MB/59087 行 | 2719ms | 315ms | ≈136.0ms → ≈15.8ms | ≈8.6× |
| ids 过滤 | 同上，单 id | 1648ms | 160ms | ≈82.4ms → ≈8.0ms | ≈10.3× |

原始输出（`shortest-path-perf-5-bench.log`）：

```
[perf] 5 jobs bytes=100000961 rows=59087 rounds=20 (interleaved, same process): full old=2719ms new=315ms (cold old=141ms new=157ms) | selected old=1648ms new=160ms (cold old=82ms new=8ms)
```

冷读（首轮）说明，不回避：

- 全量冷读 new=157ms 略高于 old=141ms：改后冷读除顺读解析外还要把解析行
  克隆进缓存。全量路径的输出本身就是全部行，冷读 O(文件) 不可避免；
  收益在热读（≈8.3ms/轮，仅克隆缓存行，无盘读、无解析）。
- ids 冷读 new=8ms 是因为同一轮里全量读先建好了行缓存，ids 直接内存过滤。
  若进程里 ids 先被调用，冷读为一次顺读建偏移索引（与改前同量级、略增
  建索引开销），热读按偏移直达目标行（O(命中行数)）。
- 稳态（第 2 轮起）两条路径都不再整读文件：这正是本项要消除的 O(文件)
  顺读；版本失配（外部改写/追加）时缓存作废、按冷读口径重建，语义不漂移。

## 三、改动与语义保真

改动仅两文件：`src/agent/archive.rs`、`src/ledger/task/perf_bench.rs`。
手段为**内存侧车索引**（复用本文件既有的 `jobs_mu` 版本缓存槽，按
`(文件长度, mtime)` 判版本——与 inflight 查重缓存同一套判据与先例），
不新增落盘文件、不改 `log/jobs` 追加格式，`log/jobs` 仍是唯一执行历史账。

1. **全量路径**：冷读代码与改前逐字一致（整读 + `from_utf8_lossy` +
   `lines()` + `filter_map(parse_job_line)`），解析行按版本缓存；热读克隆
   缓存行。缺文件返回空、其他错误 `log_err` 后返回空，口径不变。
2. **ids 路径**：冷读逐行语义与改前一致（`read_until(b'\n')`、lossy、取首行、
   转义 id 解码后比对集合），顺带记录每个解码 id 的行首字节偏移；热读把
   命中偏移排序后逐行 seek 直达，解析口径相同，输出仍为文件序。不可解析
   但 id 命中的行同样记偏移，热读重解析仍得 None，输出不变。
3. **追加维护**：`append_job_submission` 写成功后同步推进缓存（行缓存 push、
   偏移索引记新行偏移）。两道守卫，任一不满足即作废读缓存、下次冷读重建：
   ① 文件恰好增长本行字节数（外部写者抢跑即失配）；② 追加前文件以 `\n`
   结尾（否则旧末行与新行会并成一行——这是等价测试实际抓到的边界，
   顺读重解析得并行、增量缓存不能假装两行）。
4. **查重语义不变**：`latest` 改为按需构建（`Option`）；仅有读缓存的槽在
   首个 inflight 追加时按原扫描口径重建 `latest`，同 id 同行去重行为与改前
   一致（既有回归 `inflight_dedup_rebuilds_after_an_external_rewrite_and_a_regular_append`
   仍绿）。
5. **不放宽 fail-closed**：`check_invariants`／自动验收未触碰；协议字段零改动；
   版本判据沿用既有 `(len, mtime)` 先例，未引入新的放宽。
6. 代价说明：Hub 长驻进程会按数据目录保留解析行/偏移直至版本变化，内存
   占用与文件规模同阶（100MB 文件约百余 MB）；这与既有 `latest` 缓存同槽
   同生命周期，外部改写即释放重建。

## 四、正确性门与全量测试

- 新增等价回归 `agent::archive::tests::job_lines_cache_matches_forward_replay`：
  缺文件、坏 UTF-8 行、malformed/空行、转义 id（`old\id`）、多字节 id、
  坏 ts 但 id 命中、旧 11 列数字迭代行、重复 id、`\r\n`、无尾换行（含追加
  并行边界）、空 ids 集；覆盖冷 ids→热 ids→冷全量→热全量→混合命中、
  追加后缓存一致、仅读缓存时 inflight 查重、外部改写后作废重建，全部与
  保留的改前顺读实现逐行断言相等。
- 既有 `streamed_job_selection_matches_bulk_replay_on_legacy_records` 保留，
  `read_selected_job_lines` 原样转为 `#[cfg(test)]` 对照实现。
- 基准内每轮 old/new 全等断言（见 §一）。
- 全量 `cargo test --locked -p rumi`：**738 passed; 0 failed; 4 ignored**
  （默认线程，`shortest-path-perf-5-test.log`）；`--test-threads=4` 同样
  738/0/4 绿（`shortest-path-perf-5-test-threads4.log`）。
- 负载抖动说明：共享机器上 `agent::rig_loop::tests::streaming_reasoning_reaches_the_session_before_the_final_answer`
  （起真实 TCP server＋5s 超时）本轮在默认线程与 threads-4 下各出现过
  超时失败；该测试单独运行通过、两种线程数的最终全量复跑均绿，且本卡
  改动仅涉 archive/perf_bench 两文件、与 rig_loop 无共享代码路径——
  与 perf-2 报告记录的负载抖动一致，非本卡回归。
- `cargo check --locked --all-targets` 通过；唯一 warning（`VecDeque`
  unused import）经 stash 对照确认为基线 `cdcbe0d1` 既有，不顺手清理。

## 五、尺度与边界

- 仅 patch 级修复：`read_job_lines` 公共签名不变，`JobSnapshots` 为私有
  结构扩展字段，未重写模块、未换架构、未搬移文件；改前实现原样保留为
  `#[cfg(test)]` 对照。
- 不改协议、不放宽 fail-closed、不改追加格式；`docs/` 零新增零改动。