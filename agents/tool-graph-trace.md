# 工具职责图·应用 Trace（app-trace-mcp）

### 口径：先 import 再查，路径用返回的 report_path

- 用户给的 `.max_trace`（顶层 JSON 事件数组）先 `import_trace(file_path=绝对路径)`，成功后才用返回的 `report_path` 查询；`.json`、XML 不能当导入源，`.index.json` 可作查询路径。
- 十个工具的分工：`trace_overview` 先核事件数、时间范围、线程与调用树状态；`trace_hotspots` 找热点、`trace_events` 取可引用的 `event_id`；`trace_window`/`trace_scope`/`trace_tree` 看时序与作用域；`trace_patterns` 查重复、慢事件、帧预算、长尾、瀑布、并行；`trace_async` 查 Network 关联；`trace_compare` 比基线与候选。
- 翻页保持报告路径、过滤条件、排序、页大小不变，`next_cursor` 原样回传不解析；`trace_scope` 的事件和聚合成两套游标（`cursor` / `aggregate_cursor`）。
- 时间单位是微秒，除 1000 得毫秒；跨线程或存在重叠的事件不能直接累加 inclusive 当墙钟。
- 本机已接：`mcp.json` 与 `mcp-configs.json` 的 `mac`/`永杰` 段都写了 `app-trace-mcp`，10 个 `trace_*`／`import_trace` 全放行；工作目录 `~/.rumi/app-trace`（导入副本与索引落点）。开关与体检走 `scripts/maxqa.py enable|disable|doctor|demo`，改配后须重启 hub 才生效。
- 事件格式（2026-12-03 倒推并实测）：顶层扁平 JSON 数组，每条必填 `name`／`router`／`executionThread`／`origin`／`startTime`／`endTime`／`duration`，且 `duration` 必须等于 `endTime - startTime`，否则报 `inconsistent timing`；父子关系由同线程时间区间推断，写 `children` 嵌套会被丢掉（只见到根事件）。

### 判读：观测事实与推断分开写

- 指标口径：`incl` 含子事件、`excl` 是自身耗时（调用树没重建时为 `n/a`，不推断）、`p50`/`p95` 看常态与长尾、`max` 配 `maxEventId` 追单次异常、`busy`/`idle` 只统计普通同步点位。
- Network 等待不计入线程 `busy`、`frame_budget`、`waterfall`、`parallel`；`trace_async` 的 `possible-*` 只是启发式候选，置信度到 `high` 也不是因果；`trace_tree` 的同线程父子同样是时间推断，`tree=ambiguous` 时改看 `trace_window`/`trace_scope`。
- 结论要给报告路径、过滤条件、时间范围、关键指标和 `event_id`，把观测事实、分析推断、调用树不可用等限制分别写明。

