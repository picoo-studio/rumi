---
priority: 28
entry: true
summary: 工具面预算的量法与阈值
date: 2026-12-03
---

# 工具 schema 预算

管工具面预算怎么量、阈值在哪。现在：基线与命令由 12-03 复量确认。下一步：无。

改写自工具口径原 §9（2026-12-03 按概念分篇）。

- 命令：`cargo test --lib probe_tool_schema_sizes -- --ignored --nocapture`；量另一份配置加 `RUMI_PROBE_MCP=<mcp.json 路径>`。
- 估算必须序列化**本轮真正下发的**工具面（`compose_tools_blob`，含 MCP schema）。只算核心工具会少算约 100KB，压缩阈值永不触发（`327f823` 修的就是这个）。
- MCP 工具 ≥8 个（`DEFER_MCP_TOOLS_MIN`）自动转两级：核心与编码工具常驻，MCP 只列名字（preamble 的 `deferred_tools_block`），模型按名调时装载并重跑一轮。删掉名字清单等于这些工具不可见。
- 本机基线（2026-12-03 01:00，两轮复量一致）：eager 13 工具 18,067B / MCP 30 工具 47,724B / deferred 名字 30 项 653B。名字清单涨过 30KB 才按 server 分档。
- `mcp_config` 传的是 **JSON 内容**不是路径（`client/device.rs:858`），换配置要重启新 job 才生效。
