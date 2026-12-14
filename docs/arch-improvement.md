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
