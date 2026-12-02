---
name: mind-docs
description: 通过 Mind MCP 读取线上测试用例、测试计划、测试分析与 PRD 需求文档，供 Android / Web 用例执行或需求验收使用。
---

# Mind 文档与测试用例读取指南（Mind MCP）

当用户提供 Mind 链接、文档 ID，或要求从 Mind 空间/项目中拉取**测试用例、测试计划、测试分析、PRD 需求文档**来执行测试时使用本技能。

> 若当前轮次工具列表中尚未下发 `mind_*` 工具，先调用 `tool_load({"family": "mind"})` 补发 Mind 工具族。

## 1. 按输入形态精准定位与读取

优先按精确 URL / ID 直读，不要盲目全空间模糊搜索：

| 用户提供的信息 | 调用工具与参数 | 注意事项 |
| --- | --- | --- |
| 文档直链 `https://mind.maxiot-inc.com/docs/<resourceId>` 或 `/spaces/<docSpaceId>/docs/<resourceId>` | `mind_get_document({"resourceId": "<resourceId>"})` | **只传 `resourceId`**（不要传 `docSpaceId`，否则触发 Schema 校验失败）。若返回 `documentKind: "sheet"`，改调 `mind_read_sheet({"resourceId": "<resourceId>"})`。 |
| 项目文档链接 `https://mind.maxiot-inc.com/projects/<projectId>/docs/<resourceId>` | `mind_get_project_document({"projectId": "<projectId>", "resourceId": "<resourceId>"})` | 项目文档按项目成员权限鉴权；即使源文档空间无直接权限，`get_project_document` 仍可能可读。 |
| 空间名称 / 目录路径（如“解决方案部 / 餐饮模版研发 / 质量 / V2.16.2 / changes”） | 先 `mind_list_spaces({})` 找到目标 `DOC` 或 `PROJECT` 空间的 `id` → 再用 `mind_get_space_tree({"docSpaceId": "<id>", "depth": 2})`（逐层传 `parentId` 下钻）或 `mind_get_project_tree({"projectId": "<id>"})` | **不要只信 `mind_list_documents(titleKeyword=...)`**：文件夹不会出现在 `list_documents` 中，且标题索引可能滞后；目录导航一律以 `get_space_tree` / `get_project_tree` 为准。 |
| 在线表格（Sheet 类型用例表 / 台账） | 先 `mind_read_sheet({"resourceId": "<id>"})` 读取工作簿清单，再传 `sheet` 与 `range`（如 `"A1:H100"`）分页读取，或用 `mind_search_sheet` 按关键词检索行 | 表格内容可能分页返回，注意检查 `cursor` 继续读取直至完整覆盖目标范围。 |
| 文档内嵌原型图 / 设计图（`images[].blobId` 或 `blob://`） | 文档空间调 `mind_get_document_blob`，项目文档调 `mind_get_project_document_blob` | 需要结合多模态查看时可提取图片或配合 `includeImageDisplayUrls: true`（`ut_` 个人令牌可用）。 |

## 2. 完整读取与会话副本留存（防长任务上下文裁剪丢失）

1. **禁止用 `heading` 参数判“有没有某条用例”**：
   - `mind_get_document` 传入 `heading` 时只返回局部片段（`partial: true, revision: null`），且未知标题返回的标题列表约在 50 条处截断。
   - 执行测试前，必须不带 `heading` 读取完整 Markdown 正文（若为 `html` 类型文档，可传 `format: "text"` 读取纯文本辅助理解，但切勿把 `partial: true` 的内容用于写回）。
2. **先落盘 `${SESSION_USER_DIR}` 副本再开测**：
   - 长批次 Android / Web 测试往往持续数十轮，早期轮次的 `mind_get_document` 大输出会被宿主的请求体积预算截取。
   - 拿到完整测试用例或 PRD 正文后，**立即用 `file_write` 在 `${SESSION_USER_DIR}/` 保存一份本地工作副本**（例如 `${SESSION_USER_DIR}/mind-cases-<slug>.md`），在文件头部记录来源 URL、`resourceId`、`revision` 与 `updatedAt`。
   - 核对副本条数/编号无误后，用 `qa_plan` 登记用例清单；后续轮次或上下文整理后直接按行号分块读取 `${SESSION_USER_DIR}/` 下的副本，无需重复跨网拉取整篇文档。

## 3. 安全边界（默认只读，写操作严格受控）

- **测试执行与需求验收期间，对 Mind 严格保持只读**：
  - 严禁未经用户明确指令调用 `mind_update_document`、`mind_delete_document`、`mind_delete_folder`、`mind_rename_document`、`mind_finalize_document`、`mind_apply_sheet_operations`、`mind_restore_document_*` 或 `mind_import_document`。
  - 测试执行台账、检查点与测试报告默认保存在本会话 `qa.db` 与 `${SESSION_USER_DIR}/` 中，不擅自回写污染线上用例主稿或 PRD。
- **仅当用户明确要求新建或修改 Mind 文档时**，必须遵守以下铁律：
  1. Mind 没有局部补丁接口，`mind_update_document` 是**整篇覆盖**——改前必须先调 `mind_get_document` 拿最新完整正文与完整 `revision` 字符串（原样传入 `expectedRevision`，不得截断或复用旧缓存）；
  2. Markdown 表格后若紧跟普通文本行会被解析器吞入表格，**每个 Markdown 表格末尾必须空一行**；
  3. 写入后必须再次调用 `mind_get_document` 独立回读，同时核对 **`revision` 已变化、`updatedAt` 已推进、字符长度合理、用例编号集合（如 `TC-XXX-001..N`）无缺号断号**，绝不能只看调用返回成功就声称已落盘。
