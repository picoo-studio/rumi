---
name: app-trace-mcp
description: 通过 app-trace-mcp 工具导入已有的应用性能追踪 .max_trace 文件，查询事件、热点、时间窗口、调用树、Network 异步候选并对比基线与候选报告。
---

## 功能清单

| 工具 | 功能 |
| --- | --- |
| `import_trace` | 导入用户提供的 `.max_trace` 文件：规范化索引中的线程名、转存原始报告并生成结构化摘要和查询索引；用户提供 Trace 文件时必须先调用本工具，之后才能执行分析与查询。 |
| `trace_overview` | 汇总 Trace 元数据、同步点位的线程忙碌/空闲指标、独立的 Network 等待指标、异步关联候选数和调用树状态。 |
| `trace_async` | 分页查看普通点位与 Network 点位的启发式关联候选（`possible-wait-for`、`possible-initiation`、`possible-resume-after`）、置信度和证据；候选不证明因果。 |
| `trace_hotspots` | 聚合并排行性能热点；支持事件、名称、origin、线程、路由、耗时和时间范围过滤，可按总含子调用耗时、自身耗时、最大耗时或次数排序并分页。Network 点位的自身耗时不可用。 |
| `trace_events` | 查询原始事件；支持精确/前缀/包含/正则名称匹配、origin、推断出的同步父子关系、线程、路由、耗时和时间范围过滤，以及排序和分页。 |
| `trace_window` | 查看指定事件前后的时间窗口，或查询显式起止时间范围；锚点事件与分页窗口事件分开返回，时间区间按半开区间处理。 |
| `trace_patterns` | 检测重复、慢事件、帧预算超限、长尾、瀑布流和并行等时序模式，并支持 origin、阈值、线程、路由和分页条件。Network 等待不参与线程帧预算、瀑布流或并行分析。 |
| `trace_scope` | 分析根事件或显式时间范围内包含、重叠或后代关系的事件，返回分页事件、按 origin 区分的聚合、同步线程指标及独立 Network 等待指标。 |
| `trace_tree` | 按事件浏览普通同步点位的同线程祖先和后代；Network 根节点或关系不可用时会说明原因，部分重叠时会列出冲突区间。 |
| `trace_compare` | 按共同过滤条件和分组比较基线与候选 Trace，按 origin 区分结果并分页返回次数、总含子调用耗时、P95 和最大耗时的差值。 |


### 导入用户提供的 Trace

用户提供 `.max_trace` 文件时，必须先调用
`import_trace` 导入，导入成功后才能执行后续的分析、查询和检索流程；不要在导入前
直接尝试分析、查询或检索用户提供的 Trace 文件：

```text
import_trace(file_path=/absolute/path/to/trace.max_trace)
```

- `file_path` 必须是本机可访问的 `.max_trace` 文件的绝对路径；文件内容为顶层 JSON 事件数组。不接受 `.json`、XML 或 `.index.json` 作为新导入源。
- 导入时复制原始文件到工作目录，只在索引中规范化 `executionThread`
  （`main` → `RenderThread`，`MAX-ENGINE-` 前缀 → `LogicThread-`），并生成结构化摘要和查询索引。
- 成功返回后，后续 `trace_*` 查询的 `report_path` 使用响应中的原始报告路径
  （`.max_trace`）或查询索引路径（`.index.json`）均可；推荐优先使用查询索引。旧版已导入的 `.json` 报告仍可查询。
- 若导入失败，先根据错误修正文件再重试；失败的报告不会保留为可查询产物。
  每次成功导入生成独立副本，后续使用本次返回的路径。

### Trace 查询与分析流程

#### 查询路径

用户提供 Trace 文件时，先导入再查询；导入返回的路径即 `report_path`：

```text
import_trace(file_path=/absolute/path/to/user_provided_trace.max_trace)
trace_overview(report_path)
trace_hotspots(report_path, router=target_route, sort_by=inclusive_duration)
trace_events(report_path, router=target_route, origin=target_origin,
             min_duration=threshold_us)
trace_window(report_path, event_id=slow_event_id, context_us=...)
trace_scope(report_path, root_event_id=slow_event_id, relation=overlap,
            group_by=name_thread_router)
trace_patterns(report_path, router=target_route, pattern_type=slow,
               threshold_us=...)
trace_tree(report_path, event_id=slow_event_id, direction=both)
trace_async(report_path, event_id=network_event_id)
```

- `trace_hotspots` 的 `sort_by` 可为 `inclusive_duration`、
  `exclusive_duration`、`max_duration` 或 `count`；`trace_events` 用于取得
  可引用的具体 `event_id`。
- `trace_window` 展示锚点前后的时序，适合识别重叠的请求、布局和回调。
- `trace_scope` 可由 `root_event_id` 定义范围，也可由显式
  `start_time/end_time` 定义范围；它同时返回事件、聚合和每线程
  `busy`/`idle`。这些线程指标只统计普通同步点位；Network 点位另有
  `networkWaitDurationSum`（等待时长累加）和 `networkWaitUnionDuration`（等待区间并集）。
  `relation` 可为 `contained`、`overlap` 或 `descendants`。
- `trace_async` 只在相同逻辑线程和路由上下文内查找 Network 点位的异步关联候选：
  `possible-wait-for` 表示普通点位时间范围包含 Network 生命周期；
  `possible-initiation` 表示匹配标识的前序或包围普通点位可能发起了请求；
  `possible-resume-after` 表示 Network 完成后首个匹配标识的普通点位可能是恢复执行。
  `low` 表示仅有时间/上下文依据，`medium` 表示匹配一个 `assetId` 或 `originTag`，
  `high` 表示两个标识均匹配；候选关系和时间邻近都不是已证明的因果关系。
- `trace_patterns` 支持 `repeated`、`slow`、`frame_budget`、`long_tail`、
  `waterfall` 和 `parallel`。`slow` 可用于发现高延迟 Network 点位；
  Network 等待不代表线程占用，因此不参与 `frame_budget`、`waterfall` 或
  `parallel` 的线程执行分析。
- `trace_tree` 只浏览普通同步点位的、基于同线程时间区间推断的祖先和后代，不证明业务因果。
  Network 点位没有同步父子关系；若响应显示 `tree=ambiguous` 或
  `relationships=false`，先查看不可用原因和冲突区间，再用 `trace_window`、
  `trace_scope` 或 `trace_async` 核对时序证据。
- `overlap` 时间范围按半开区间 `[startTime, endTime)` 处理；刚好接触边界的点位不重叠，
  零时长点位不会被当作时间重叠。

#### 数据分析方法

**核心指标：**

| 指标 | 含义 | 使用方式 |
| --- | --- | --- |
| `n` / `count` | 匹配事件的数量。 | 判断调用频率和重复开销；不能单独用于判断单次调用是否缓慢。 |
| `incl` / `inclusiveDurationSum` | 事件持续时间之和，包含嵌套或重叠区间。 | 用于识别累计热点，不能直接作为墙钟耗时。 |
| `excl` / `exclusiveDurationSum` | 扣除子事件覆盖时间后的自身耗时。 | 仅在同线程调用树成功重建时有效；值为 `n/a` 时不要推断自身耗时。 |
| `p50` / `p95` | 典型耗时和尾部耗时。 | `p50` 观察常态，`p95` 观察慢尾；同时结合样本数判断可信度。 |
| `max` / `maxEventId` | 最大单次耗时及对应事件 ID。 | 用 `maxEventId` 继续查询该次异常的时序和作用域。 |
| `wall` | 当前分析范围的墙钟时长。 | 作为 `busy`、`idle` 的范围基准。 |
| `event sum` / `busy` / `idle` / `overlap` | 普通同步点位的时长总和、合并后的执行区间、未覆盖时长和重复覆盖时长。 | 衡量逻辑线程同步事件覆盖情况；Network 等待不计入这些指标，也不等同于操作系统 CPU 使用率。 |
| `networkWaitDurationSum` / `networkWaitUnionDuration` | 关联到逻辑线程上下文的 Network 等待时长累加值及其区间并集。 | 累加值可能包含并发请求的重复等待时间；并集用于观察等待区间覆盖，两者都不是线程忙碌时间。 |

**判读顺序：**

1. **确认样本范围**：先核对 `trace_overview` 中的事件数、时间范围、线程和
   调用树状态，再通过路由、名称或时间过滤限定目标场景，排除采集过早、过晚或
   范围过大的样本。
2. **区分累计与单次问题**：
   - `incl` 和 `count` 同时较高：优先排查高频重复调用。
   - `max` 很高但 `p50` 较低：优先排查偶发卡顿。
   - `p95` 明显高于 `p50`：优先排查长尾波动。
   - 调用树可用且 `excl` 较高：优先检查事件自身；`incl` 高而 `excl` 低时，
     继续检查其子事件。
3. **建立事件证据链**：从热点的 `maxEventId` 出发，依次使用 `trace_events`、
   `trace_window` 和 `trace_scope` 核对事件本身、相邻时序和局部线程指标；
   仅在关系可用时使用 `trace_tree` 检查推断的祖先和后代，不将其当作因果证明。
4. **识别重复与时序模式**：使用 `trace_patterns` 验证高频、慢事件、帧预算超限、
   长尾、瀑布流和跨线程重叠。检查网络依赖时改用 `trace_async`；瀑布流只表示普通
   同步事件在时间上连续，`parallel` 只表示普通同步事件跨线程时间重叠，两者都不能
   单独证明因果关系。
5. **形成可复核结论**：记录报告路径、过滤条件、时间范围、关键指标和
   `event_id`，明确区分观测事实、分析推断和调用树不可用等限制。

所有时间均为微秒；换算为毫秒时除以 1,000。不同线程或存在重叠关系的事件不能通过
直接累加 `inclusive duration` 得到墙钟耗时。

### Trace 查询分页

- Trace 查询返回不透明游标。请求下一页时，将响应中的 `next_cursor` 原样传给
  `cursor`；不要解析、编辑或跨查询复用。
- 翻页时必须保持报告路径、过滤条件、排序方式和页面大小不变。
- `trace_scope` 包含两套独立分页：事件结果使用 `cursor`，聚合结果使用
  `aggregate_cursor`。

### Trace 基线对比

使用 `trace_compare` 比较基线与候选 Trace：

```text
trace_compare(
  baseline_report_path=...,
  candidate_report_path=...,
  router=target_route,
  group_by=name_thread_router,
  sort_by=inclusive_duration_delta
)
```

**对比前提：**

- 基线和候选必须保持相同的起始业务状态、目标动作和采样边界。
- 两侧共用 `router`、`name`/`name_match`、`thread`、`min_duration`、
  `origin`、`relation` 和 `group_by` 等过滤及分组条件；分组结果始终按 origin 区分。
- 若限定根事件范围，必须同时传入 `baseline_root_event_id` 和
  `candidate_root_event_id`。

**结果解读：**

- 所有 delta 均按“候选值减基线值”计算；正值表示增加，负值表示减少。
- 基线累计耗时为 0 时，耗时变化百分比显示为 `n/a`。
- 优先关注绝对增量和样本数，再参考百分比变化；极短事件可能产生很高的变化比例，
  但未必是用户可感知的主要原因。