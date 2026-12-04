# 工具职责图·Mind 文档

### 口径：`mind.maxiot-inc.com` 下的文档和表格只经 mind MCP 读

- 域名命中 `mind.maxiot-inc.com` 的文档、表格、目录，一律走 mind MCP；不走 `curl`、浏览器、本机/NAS 上的 mind 镜像副本——镜像不是真相源（2026-12-02 有会话改本地 `.../mind/...` 副本当作已落盘）。
- 工具名以服务端 `tools/list` 为准：调用或落笔前实连一次核对，不照抄技能文档和旧笔记；名字对不上先怀疑 server 配置没同步，不猜别名。本节工具名取自仓库内 `third_party/max-qa-agent/skills/mind-docs/SKILL.md`，2026-12-02 本机被 IP 准入挡住，尚未按 `tools/list` 实测。

### 读取：按输入形态选入口

| 输入 | 入口 | 硬约束 |
| --- | --- | --- |
| 文档直链 `/docs/<resourceId>`（含 `/spaces/<docSpaceId>/docs/<resourceId>`） | `mind_get_document` | 只传 `resourceId`；传 `docSpaceId` 触发 schema 校验失败 |
| 上一步返回 `documentKind: "sheet"` | 改 `mind_read_sheet` | 先取工作簿清单，再按 `sheet` + `range`（如 `A1:H100`）分页，`cursor` 未空就继续 |
| 项目文档 `/projects/<projectId>/docs/<resourceId>` | `mind_get_project_document` | 传 `projectId` + `resourceId`；按项目成员鉴权，空间无权限时仍可能可读 |
| 空间/目录路径导航 | `mind_list_spaces` → `mind_get_space_tree`（逐层传 `parentId`）或 `mind_get_project_tree` | 不用 `mind_list_documents` 猜：文件夹不在其中，标题索引滞后 |
| 文档内嵌图片（`blobId`、`blob://`） | 空间文档 `mind_get_document_blob`，项目文档 `mind_get_project_document_blob` | 都在对应文档域内取，不拼外链 |

- `heading` 只返回局部片段（`partial: true`、`revision: null`），不能用来判断「有没有某条」，也不能用于写回；整篇读取不带 `heading`。
- 长文先落会话本地副本再引用；后续轮次读副本，不重复跨网拉整篇。

### 写回：整篇覆盖

- 只在主人明确要求改 Mind 时写；测试执行与需求验收期间对 Mind 一律只读。
- Mind 没有局部补丁：`mind_update_document` 是整篇覆盖——先 `mind_get_document` 取完整正文和完整 `revision` 原样传 `expectedRevision`，写后独立回读核对 `revision` 变化、`updatedAt` 推进、长度与编号集合无断号；调用返回成功不算落盘。
- Markdown 表格后必须空一行，否则后续文本被吞进表格。
- 删除、改名、sheet 批量改（`mind_delete_*`、`mind_rename_document`、`mind_apply_sheet_operations`、`mind_import_document`）同样要显式指令；`mind_rename_document` 的入参是 `resourceId` + `name` + `syncDocTitle`，传 `title` 被拒且返回非 JSON 错误体。

### 连不上时怎么改道

- `403 {"message":"Your IP address is not allowed"}` 是网络准入（出口 IP 不在白名单），不是工具参数问题：不在同一入口重试、不改参数、不退回 `curl`/浏览器——根源在放行 IP，未放行前只能记录口径、无法核对工具名（2026-12-02 本机出口 `124.77.220.159` 对 `/`、`/docs/<id>`、`/api/mind/.../mcp` 全部 403，带 `Bearer` 令牌也一样）。
- 工具表里没有 `mind_*`：先按「设备与跨机路由 › 注册」比对 `mcp-configs.json[<device>]` 与本地 `mcp.json`，再看 TUI 是否重连过——`McpConfig` 只在握手时下发（`src/client/tui/reconnect.rs:110`），进程不重连就永远看不到新 server；2026-12-02 本地加了 mind 而 hub 侧配置停在旧版，工具一直缺席。
- 两处配置一致、连接也正常，才怀疑工具名或参数；此时回到 `tools/list` 核对，不在旧入口重复试。

