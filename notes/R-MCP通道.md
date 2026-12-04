---
priority: 31
entry: true
summary: MCP 工具缺席时的三层排查
date: 2026-12-03
---

# MCP 通道

管 MCP server 为什么没有工具、配置怎么下发；网络准入见 `R-网络准入`，schema 预算见 `R-工具schema预算`。现在：各条按现码核实。下一步：无。

改写自 `R-工具调用形态` 原 §7 与旧续篇「三层全过仍无工具」。

## 1 缺席判定：三层，前一层没过，后一层结论不算数

`scripts/mcp-probe.py <server>` 一次打三层：**network**（HTTP 连通／命令可执行）→ **config**（`~/.rumi/mcp.json` 与 hub 的 `mcp-configs.json[<device>]` 都要有；后者值是 JSON 内容，空 `mcpServers` 就等于该设备一个 MCP 工具都没有，不是「继承默认」）→ **tools/list**（实测名字与个数；1200ms 常量在 `src/agent/rig_rmcp.rs:17`，超时即该 server 工具缺席，`error.log` 留「rig-rmcp 连接 <server> 失败：获取工具列表超时」）。

脚本不覆盖的三条，仍要人判：

- **重连**：`McpConfig` 只在握手时下发（`src/client/tui/reconnect.rs:174`），改完配置不重连 TUI／不起新 job 永不生效。
- **命名**：注入名 = 服务端名加 `<server>_` 前缀（mind 服务端叫 `get_document`，模型侧是 `mind_get_document`）；以 `tools/list` 实测为准，不照抄文档。
- **白名单**：`tools` 只对 rig 路径生效，CLI spawn 路径原样透传、对方不认（见 `Archive-工具-MCP工具白名单未生效-2026-12-03`）。

## 2 三层全过仍无工具

- **查会话侧曝光，不是再查配置**：2026-12-03 实测 `dingtalk-ai-table` 在 SMC 上网络 200、本机 `mcp.json` 与 hub `mcp-configs.json['smc']` 都有、`tools/list` 返回 139 个工具，但会话工具表里一个 MCP 工具都没有。此类情形直接改走壳层直连：`initialize` → `tools/call`（`curl` + JSON-RPC），实测 `get_base`、`query_records` 均可回真实数据。回写类操作可派 AIDE 会话执行，主会话出清单，不因「工具不在表里」停在原地。
- 同一轮里不要用「别的设备能用」倒推本机：hub 按人名取 `mcp-configs.json`，人名键为空对象就是没有，与设备无关。

## 3 配置改动的生效条件

- `mcp_config` 传的是 **JSON 内容**不是路径（`client/device.rs:858`），换配置要重启新 job 才生效。
- 改盘与重启 hub 必须连着做：hub 只在启动读盘，期间任何客户端握手都会用内存整表回写盘。
