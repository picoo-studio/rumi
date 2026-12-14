# Rumi 架构改进评审（基于当前代码）

评审基线：`main@3d5be4f56d372f5c7d2f19f4195cab82e38049e2`（本卡 worktree）。

## 现状痛点（按模块耦合/分层/可测试性）

1. **Hub 核心聚合过重，跨职责耦合高（高）**  
   `src/hub/jobs.rs`（5456 行）、`src/hub/scheduler.rs`（1702 行）、`src/hub/dispatch.rs`（2409 行）同时承载了队列状态、协议路由、任务账本写入、消息回推和降级策略。  
   直接影响：同一需求变更常需要跨多个大文件联动，回归面大，边界回归依赖集成测试。

2. **任务工具路由逻辑在同步/异步路径重复（高）**  
   `src/agent/tools/task.rs` 里 `request_mutating` 与 `request_mutating_async` 各自做一套路由判定（in-process / hub dispatch / preferred hub）与 owner 注入。  
   直接影响：后续改路由策略时易出现“只改了一条路径”的漂移，增加线上行为不一致风险。

3. **持久化层与业务策略耦合（中）**  
   `src/ledger/task/store.rs` 除了快照读写，还内嵌事件侧车裁剪、外链去重、笔记链接重写等策略。  
   直接影响：纯存储层回归难以隔离，策略变更需要覆盖更多 IO 场景。

4. **模块级测试覆盖不均（中）**  
   `src/hub/dispatch/relay_record_tests.rs` 覆盖较完整，但 `src/agent/tools/task.rs` 中关键路由决策此前缺少独立单测。  
   直接影响：重构时只能依赖较重的端到端行为验证，定位成本高。

## 改进项与优先级

| 优先级 | 改进项 | 改动范围 | 风险 |
|---|---|---|---|
| P0 | 收敛 `rumi_task` 变更类请求路由决策，消除 sync/async 路径重复 | `src/agent/tools/task.rs` | 低：仅重构路由决策入口，不改协议与账本格式 |
| P1 | 把 Hub 的“任务发布投影”从 `jobs.rs` 进一步下沉到独立模块（保留 Hub 单点调度权） | `src/hub/jobs.rs`、`src/hub/task_pool.rs`、新增 `src/hub/task_publication.rs` | 中：需确保发布节流、状态兼容 |
| P1 | 将 `ledger/task/store.rs` 的侧车压缩策略抽成策略模块，存储层只保留原子读写 | `src/ledger/task/store.rs`、新增 `src/ledger/task/spill.rs` | 中：涉及事件历史可见性，需做兼容回放 |
| P2 | 对 Hub/ledger 跨模块流程建立更细粒度场景测试矩阵（断线回排、补验超时、依赖阻塞） | `src/hub/*tests*`、`src/ledger/task/tests.rs` | 低：主要新增测试，不改产线行为 |

## 本次已落地（P0）

### 目标
收敛 `rumi_task` 的变更请求路由入口，避免同步/异步路径各自维护同一套路由判定逻辑。

### 实际改动
- 在 `src/agent/tools/task.rs` 新增 `resolve_mutating_route(data: &Path) -> TaskRoute`，统一封装路由决策入口。
- `request_mutating` / `request_mutating_async` 复用该入口，不再各自重复组装 `resolve_task_route` 参数。
- 回落数据目录统一复用 `crate::data_dir_or_default`，与仓库既有数据目录约束保持一致。

### 可测试性改进
新增 5 个路由单元测试，覆盖：
- in-process 优先；
- hub-dispatch 优先；
- 无 saved owner 时默认 owner；
- 有 process data 时不触发 fallback；
- 无 process data 时使用 fallback。

## 变更边界与兼容说明

- 未改动 `crates/rumi-core`（继续仅承载共享协议/编解码/TCP 客户端）。
- 未新增第二套任务状态机；任务状态与任务账本仍以 `src/ledger/task/*` 快照为准。
- 未改动任务卡协议字段、`log/jobs` 语义及“只写一本账”约束。

## 性能专项：历史问话/会话查询提速（本卡增量）

### 1) 实测路径与瓶颈定位（按调用链）

- `src/ledger/task/projection.rs`
  - `projected()` → `project_records()`（单卡 `show`/历史任务追问高频路径）此前会走全量 `ledger::query(...limit=usize::MAX)`，再进入 `view_in_repo()` 构建任务视图，包含对全部任务记录与整条 lineage 的投影。
  - 对“只查一张卡”的场景，这条链路包含大量无关任务/派发行处理，不是最短路径。
- `src/ledger/task/store.rs`
  - `matching()` 在列表、依赖可见性、恢复流程里被反复调用；缓存命中后仍需 clone + 排序返回，属于历史查询的基础开销点。
- `src/agent/archive.rs`
  - `read_job_lines()`/`read_room_chat_tail()` 是 `log/jobs`、`log/chat` 回放入口；历史数据量增长时，回放与过滤的线性成本会放大。
- `src/hub/dispatch.rs`
  - 房间问答 `ClientMsg::Say` 分支中，历史问话会进入 `mention_history` / `transcript` 与后续派发链；当任务状态查询慢时会拖慢问答响应。
- `list_sessions` 链路
  - 该链路通过 `hub/dispatch` 的只读工具路由落到执行器工具调用；会话列表本身是工具端查询，但 Hub 侧任务/历史投影仍影响最终回包时延（见 `src/hub/dispatch/relay_record_tests.rs` 的 `list_sessions` 路由与回执覆盖）。

### 2) 已落地的高优先级改进

- 在 `src/ledger/task/projection.rs` 为**单卡投影**新增快速路径：
  - `project_records()` 在 `records.len()==1` 时走 `project_single_record()`，不再构建整板 `view_in_repo()` 结果后再回填单卡状态。
  - 新增 `latest_row_for_record()`：只在该卡相关 lineage 内决策最新状态（保留时间戳、祖先关系、ID tie-break 规则）。
  - 保留既有约束：`project_accepted()` 终态恢复逻辑、`cleared` 的 `pending` 清理、`TaskStatus::from_phase` 状态映射都不变。
- 该改动不改账本格式、不新增状态机，仍满足“只写一本账”。

### 3) 同口径实测（非交互测试夹具，临时数据目录）

- **样本与口径**
  - 样本：`rows=4000`（4000 张任务卡 + 对目标卡 1 条 follow-up error 行）。
  - 轮次：`rounds=20`。
  - 环境：`cargo test` 单元测试夹具，临时目录 `std::env::temp_dir()`，不触碰 `~/.rumi`。
  - 对比口径：
    - 局部路径：仅比较单卡投影核心逻辑（旧路径 vs 新路径）。
    - 整条链：比较**单卡查询入口链**（旧链路模拟 vs 现行 `projected()`），不等于完整历史问话链。

- **可复跑命令**
  - `CARGO_TARGET_DIR=/tmp/rumi-target-1a275193ed9-61 RUMI_PERF_PROJECTION_BENCH=1 cargo test --locked --lib ledger::task::projection::tests::single_card_projection_keeps_its_latest_job_without_building_other_cards -- --nocapture`

- **实测结果（本次运行原始输出）**
  - `single-card projection latency (rows=4000, rounds=20): local baseline=7967ms fast=5575ms; chain baseline=8115ms fast=5438ms`

- **结论**
  - 局部路径：`7967ms → 5575ms`（约 `30.0%` 降低）。
  - 单卡查询入口链：`8115ms → 5438ms`（约 `33.0%` 降低）。

- **未实测项（本卡如实保留）**
  - `src/ledger/task/store.rs::matching()` 在大样本下的端到端占比尚未单独量化。
  - `src/agent/archive.rs` 的 `log/chat` / `log/jobs` 回放链路尚未做同口径延迟对比。
  - `list_sessions` 的完整往返链（Hub 路由 + 工具端会话查询）尚未做同口径延迟对比。
