---
name: max-defect-submit
description: 向腾黄 Issue 提报缺陷的统一工具集，来源不限：用户在对话里直接给出的问题、代理在测试/日志/预览检查/代码审查中自己发现的问题、以及 Mind 文档或表格里的批量记录。提报前默认做深度定位：提报字段齐全后调用缺陷分析技能（max-defect-discovery）完成全链路分析，再把分析内容转成 Issue 描述；覆盖单条提报、批量清洗提交、执行人匹配、附件上传、标题/执行人维护和状态流转。用户说“提报 issue”“把这些问题提到腾黄”“你自己发现的问题也提”“把 showcase 问题提上去”时使用。Teambition 提报不在本技能范围，TB 工具仍留在 MaxEcoQA 仓库。
version: 1.9.0
compatibility: project
metadata:
  audience: qa-ops
  workflow: max-defect-submit
  target: todhorn-issue
---

# 腾黄 Issue 缺陷提报（统一工具集）

## 执行流程总览

每条缺陷按下列顺序处理，不得跳步；标注「强制」的章节不可跳过。

1. **判定来源与范围**：对话直给 / 代理发现 / 文档清单 / 已有 Issue；确认是提报还是维护。
2. **查重（强制）**：`issue_page` 按标题与同义词检索，给出命中或“已检索”结论。
3. **准备字段**：AI 先从描述、截图、日志、traceID、工程上下文提取推断必填项；推不出的才一次性请用户补充。
4. **缺陷分析（默认 L2）**：调用 `max-defect-discovery` 完成全链路分析，拿到 `report.md`。
5. **生成标题与描述**：标题按三段规范；描述按报告完整转写为单行 HTML。
6. **预览确认**：标题、描述要点、工程、执行人、优先级、严重度、4 个扩展字段一次性给用户确认。
7. **建单 / 更新**：先建 1 条回读验证，其余逐条执行；已有 Issue 走更新接口。
8. **回读核对**：标题、描述、工程、扩展字段、附件、执行人。
9. **沉淀结果**：记录 `issueCode`、报告路径、上下文路径。

## 与旧版（Teambition）的差异

旧版 `max-defect-submit` 提交到 Teambition 缺陷分组，依赖 TB 的分组 ID、分类选项、TCS 内嵌截图和浏览器登录态。本版目标改为腾黄 Issue：

| 旧版（Teambition） | 本版（腾黄 Issue） |
| --- | --- |
| 缺陷分组 / 缺陷分类（`bugsection` / `category`） | `portfolioCode` + `projectCode` + `iterationCode` + 标题需求前缀 |
| 严重程度 `C类-一般` 等枚举 | `severity`：A / B / C / D |
| 缺陷类型 `功能/界面` | `issueCategory`：FUNCTION / PERFORMANCE / DATA / UNKNOWN |
| 发现阶段 / 发现环境 | 扩展字段（见“扩展字段（提交时自动填写）”）；`stage` 仍固定 `DEVELOPMENT`，账号写描述 |
| 执行人 `_userId` | `executorId`（从 Issue 成员列表取 `userId`） |
| 截图 TCS 上传后内嵌备注 | Issue 附件：prepare → PUT → confirm |
| 备注 Markdown 反引号标红（`#C7254E`） | 不适用；Issue 描述是 HTML，用 `<p>` / `<strong>` |
| TB 浏览器登录态 / `mcporter` | 沙箱凭据（`USER_TOKEN` / `TENANT_CODE`）+ 平台 MCP |

TB 的脚本和踩坑记录仍在 MaxEcoQA 仓库的 `tools/teambition/`，本技能不再调用，也不要把 TB 的分组 ID、分类 option ID 带到 Issue。

## 输入来源（不限）

| 来源 | 典型场景 | 处理方式 |
| --- | --- | --- |
| A. 对话直给 | 用户贴一段现象、截图、复现步骤，或说“这几个问题提一下” | 逐条补齐字段后提报；缺信息先问，不编造 |
| B. 代理发现 | 测试执行、日志排查、PreviewCheck 预览、代码审查、接口核对时发现 | 先记录证据并判断影响；向用户说明“发现了什么、是否要提报”，确认后建单 |
| C. 文档/表格 | Mind 文档、showcase 问题记录、清洗清单、表格 | 先清洗（去 DONE、删除线、空行、模板、重复），再批量提交 |
| D. 已有 Issue | 改标题前缀、补截图、指派执行人、状态流转 | 走更新接口，不改无关字段 |

共同原则：

- 只提报有证据的问题；推测写成“待确认”，不要写成确定缺陷。
- 标题按「标题规范与提交前体检」生成：最多 3 个前缀段，顺序固定为 `【showcase】`（仅该来源）→`【需求名·模块】`→`【V版本】`；端、环境不进标题；待确认写在标题末尾 `（待确认）`。
- 工程、迭代、执行人、优先级不确定时先确认，不猜。
- 批量提报前必须让用户确认清单。

## 何时使用

- “把这个问题/这几个问题提个 issue”
- “你自己发现的问题也提报”
- “把 showcase 问题记录清洗后批量提到腾黄”
- “给这些 Issue 加标题前缀 / 补截图 / 指派执行人”
- “把这些 Issue 标记开始处理 / 标记已处理”
- 提报内的深度定位委托 `max-defect-discovery` 执行；纯根因分析、只需要独立分析报告而不提报时，直接使用 `max-defect-discovery`，不经过本技能。
- 不用于：修复代码（`debug-todhorn-issue`）、测试报告（`max-test-report`）、Teambition 提报。

## 前置条件

1. **凭据与租户预设**：本机模式下优先读取工作台初始化向导保存的 `.local-credentials.json`（或环境变量 `TODHORN_TOKEN` / 云沙箱 `USER_TOKEN`），任何输出都不打印 token；脚本内置 `--project restaurant`（全球主线 `F38R-*`）与 `--project gpos`（泰国 GPOS `S02R-*`）自动映射 `tenantCode` 与 `portfolioCode`，无需手动记编码。
2. **portfolioCode / portfolioVersionCode**：已知内置项目直接传 `--project restaurant|gpos`；云沙箱或其他方案可用 `max-solution context` 取方案根编码（POC 前缀）和解决方案版本（PVC 前缀）。`portfolioCode` 不是 PVC；`portfolioVersionCode` 默认填当前会话版本，不要留空。
3. **工程与迭代**：从可信 manifest 的 `projectRefs` 取 `projectCode`、`iterationCode`；归属不确定时先在对话里确认。
4. **成员列表**：用 MCP `issue_list_members` 取 `userId`；执行人只能按姓名精确匹配。
5. **扩展字段配置**：用 MCP `issue_get_extension_configuration` 取 `configVersion` 和字段选项，按选项名解析 optionId，不硬编码。
6. **先确认再提交**：标题、描述要点、工程、执行人、优先级、严重度、4 个扩展字段先汇总给用户确认；多条时先建 1 条验证，再逐条提交。
7. **先分析、后补字段**：标题、现象、复现步骤、预期、实际、涉及端与工程、环境、证据（截图 / traceID / 日志至少一项）为分析必填项。先由 AI 从已有输入（描述、截图、日志、traceID、工程上下文）中提取和推断；**只有确实分析不出来的项**，才一次性列出请用户补充，补齐后再进入 L2。不以“字段不齐”为由跳过 AI 可完成的分析。

## 提报前查重（强制）

每次创建 Issue 前必须先查重，单条提报、批量提交、代理自己发现的问题都适用，L0 快速提报也不例外。

1. 用 MCP `issue_page` 的 `title` 过滤检索，覆盖现象词与模块词，必要时替换同义词多查几轮（例如「保存 / 无反应 / 点击」「列表 / 换行 / 卡片」「国际化 / 翻译 / 多语言」）。
2. 已有等价 Issue：不再建单，向用户说明命中的 `issueCode` 与匹配理由。
3. 已有相近但不等价：可以建单，但回复里必须列出相近 Issue 及差异点。
4. 查重无结果时，也说明检索过的关键词，再进入定位与建单。

## 标题规范与提交前体检（强制）

标题只承载「来源 + 需求/模块 + 版本」，其余维度交给扩展字段和描述。历史标题曾堆到 5–6 段（如 `【TV配置端·页面布局】【showcase】【叫号TV优化】【V2.16.1】【配置端】【待确认】`），新增和改名时必须拦住。

| 位置 | 内容 | 规则 |
| --- | --- | --- |
| 第 1 段（可选） | `【showcase】` | 仅 showcase 来源；固定第一位，不与其他来源标签叠加 |
| 第 2 段（必填） | `【需求名·模块】` | 需求名必填，模块可省略；同一需求下最多再带一级模块；**段内已含端时不得再加端** |
| 第 3 段（必填） | `【V2.16.1】` | 必须带 `V`，与 `portfolioVersionName` 对齐；不得写 `2.16` |
| 标题末尾 | `（待确认）` | 待确认项写在描述句之后，不作前缀；转确定后删除 |

- 前缀段数上限 3。`【待确认】`、`【TV端】`、`【配置端】`、`【web-test】`、`【台式】`、`【历史遗留】` 等不再作为前缀段。
- 端与设备信息只写入扩展字段「影响端」，环境只写入「发现环境」；跨端在描述里注明。
- 文档质量类把类型并入模块段：`【需求名·需求文档】【V2.16】问题描述（待确认）`，不另加 `【需求文档】` 前缀。
- 同一需求下的多个 Issue 共用同一段需求名，靠描述区分，不要为每条另造模块名。

提交前逐条体检，任一项不通过就修正后再建单，不要先建再改：

1. 前缀段数不超过 3，顺序符合上表；
2. 段内无重复词（如 `【报表·营业概览】【报表】`、`【TV配置端·媒体素材】【配置端】`）；
3. 模块段与端标签不矛盾（如 `【TV展示端·文案与语言】…【配置端】`）；
4. 版本段匹配 `^V\d+(\.\d+){1,2}$`；
5. 待确认项使用末尾 `（待确认）`，没有 `【待确认】` 前缀。

存量 Issue 不因本规范自动改名；用户明确要求时才批量更新标题，且先给出改名前后对照。

## 提报前的定位（默认调用缺陷分析技能）

提报前必须做定位；**默认 L2，由 `max-defect-discovery` 完成全链路分析**。只有用户明确要求快速提报、或分析所需环境确实不可用时才降档，并在回复里说明降档原因。

| 档位 | 做什么 | 何时使用 |
| --- | --- | --- |
| L0 只提报 | 只整理用户给的信息，不调用分析技能，缺字段标“待补充” | 仅用户明确要求快速提报或时间受限时使用 |
| L1 轻量定位 | 查重、确认复现端与工程、判断影响面、补必要证据 | 用户要求快速但要基本归属；L2 被环境阻塞时的退档 |
| L2 深度分析（默认） | 调用 `max-defect-discovery`：建档 → triage → 跨工程链路排查 → 归因与影响面 → 报告；报告内容转入 Issue 描述 | 默认；单条缺陷提报前执行 |

**单条对应**：一条缺陷提报对应一次独立分析，不复用其他条目结论，不合并上下文；即使一次处理多条，也逐条建档、逐条分析。

### L2：调用缺陷分析技能（默认动作）

单条缺陷确定要提报后，按下列顺序执行，不自行手写“初步定位”替代分析。

1. **判定输入完整**：必填项为标题、现象、复现步骤、预期、实际、涉及端与工程、环境、证据（截图 / traceID / 日志 / 接口返回至少一项）。先由 AI 从现有输入中提取、推断、补证；**仅当某项经分析仍无法确定时**，才一次性列出并等待用户补充，补齐后再委托分析。用户明确表示某项无法提供时，标注“待补充（用户确认无法提供）”，并在描述与报告中写明证据缺口，不自行编造。
2. **委托分析**：按 `max-defect-discovery` 的 `SKILL.md` 执行其第 1–5 步，产物写入云盘任务目录。先把本技能字段映射进 discovery 上下文，不重复采集：

| 本技能字段 | discovery 上下文 |
| --- | --- |
| 标题 / 现象 / 复现 / 预期 / 实际 | `title` 与缺陷描述 |
| 环境（test / pre / onl） | `environment` + `environmentSource` |
| 工程与迭代 | `projects[]`（`projectCode`、`iterationCode`） |
| traceID | `traceIDs[]` |
| 既有腾黄 Issue | `todhorn.issueCode` |
| 截图 / 日志 / 接口返回 | `imageAnalysis`、`logs` 与证据文件 |

   - 建档：运行其 `scripts/defect_ctx.py init --root <云盘可写目录>`，把本技能已收集的字段用 `set` / `append` 写入 `defectContext.json`；能定位到腾黄 Issue 时一并写入其 `issueCode`。
   - 初筛与链路：按其 triage、跨工程规则执行；工程集合确认、环境确认用本技能已确认的值，不重复问用户。
   - 产出：`<全局上下文地址>/defect-report/report.md` 与 `defectContext.json` 中的 `attribution` / `assessment`。
3. **跳过其第 6 步**：`max-defect-discovery` 的评论上报在本技能内不执行；描述由本技能写入，避免重复。
4. **完整转写描述**：读 `report.md`，按下文「描述模板（HTML）」转成单行 HTML。**报告内容要完整进描述，不因篇幅删减**：结论、影响面（同类场景 / 关联端 / 历史数据）、复现步骤、预期、实际（关键数值与字段对比）、根因链（触发点 / 机制原因 / 深层原因）、各工程证据（`文件:行号`、traceID、接口/字段、计算分支）、边界对账结果、已验证与推断的区分、修复建议与修复路径，全部写入。只做 Markdown→HTML 的结构转换与去重，不压缩信息；描述较长可以接受。报告与上下文路径仍写入提交结果文件，便于追溯。
5. **沉淀**：把报告路径、上下文路径、`issueCode` 写入提交结果文件，便于追溯与后续修复衔接。

L2 不可用时（`max-defect-discovery` 不可调用、云盘不可写、无日志/数据权限、无对应构建）先说明阻塞点，退 L1 并把“运行态未验证”写进描述；不得因为调用不顺就跳过定位直接提报。

### 定位要点（L1 / L2 共用）

1. **复现与证据**：按来源步骤在对应端复现，记录环境、账号、构建/版本；抓 traceId、日志、接口请求与响应、错误码、页面截图。不能复现时说明原因，并转为静态定位。
2. **工程与代码定位**：先确认涉及工程，必要时用 `prepare_project` 准备代码（提前告知约 1–2 分钟），再用 LSP / Grep 定位页面、组件、逻辑、Biz/Domain/接口，记录 `文件:行号`。
3. **接口与数据核对**：只读方式核对相关接口返回、字段值、计算分支；涉及订单/金额时核对原始数据与快照，不做写操作。
4. **归因**：给出根因（代码位置、接口、字段、计算分支、配置），明确区分“已验证”和“推测”；列出影响面（同类场景、其他端、历史数据）。
5. **写入描述**：统一写“初步定位（待研发确认）”或引用分析报告的对应章节；没有定位到的不要编造。

### 降档与阻塞

- 字段缺失不属于可降档情形：AI 分析不出的必填项必须先向用户补充，不能以“先提报再说”跳过分析；AI 能分析出的不得推给用户。
- 环境不可用、无日志/数据权限、无对应构建时，先说明阻塞点；能做静态定位就做，并在描述里标注“运行态未验证”。
- 深度分析明显超时（例如超过 10 分钟仍无进展）时，先同步进展，由用户决定继续分析还是先提报，不无限期卡住。
- L0 / L1 必须由用户明确要求或确认，不要自行降档。
- 工程归属不清时先确认，不要用定位结果硬猜工程；分析结论不替代研发的最终根因判断。

### 按 traceId 拉取云端日志（L1 / L2 共用）

该步骤在 `max-defect-discovery` 的日志收集阶段同样适用。拿到 traceId 后按下面步骤取日志，再回到 `src/` 定位代码；不要凭 traceId 猜结论。

1. **取工程上下文**：读目标工程 `.max/manifest.json` 的 `tenantCode`、`projectCode`、`projectName`，不猜工程。
2. **列日志**：用 MCP 模型运行日志列表工具（`querymodelruntimelogs`），请求带 `projectName` + `projectCode`、`keyword`、`env`，以及 `timeRange`（或 `startTime`/`endTime`）。
   - `projectName` / `projectCode` 必填：缺这两个字段会返回空，不能当作“没有日志”。
   - `keyword` 用 `content.traceId:<traceId>` 或裸 `<traceId>` 都能匹配；两种都查不到才算无记录。
   - `env` 只能取用户确认的 `test` / `pre` / `onl`，不自行推断、不跨环境轮询。
   - 时间窗默认 `d7`；更早的记录用 Unix 秒的 `startTime`/`endTime`。
3. **取命中项**：只保留 traceId 完全一致的记录，取 `traceId`、`functionName`、`projectName`。
4. **拉详情**：用详情工具（`querymodelruntimelogdetail`），带命中项的 `projectName` + `projectCode` + `functionName` + `traceId` + `env`。
5. **提取证据**：从详情的 `request` / `response` / `logInfo` 取 error / warn 行、异常堆栈、入参与返回码。`logInfo` 里 `console.error` 打印的对象常常就是出问题的原始数据。
6. **回到代码**：用 `Grep` / LSP 在命中工程 `src/` 里搜 `functionName` 及其调用方，读到具体 `文件:行号` 和判定分支；只查命中工程，不扫无关工程。
7. **写进描述**：把 traceId、函数、关键日志、`文件:行号` 与初步根因写进“初步定位（待研发确认）”。

查不到时的处理：

- 先复核工程名/工程编码（不带工程恒为空）和 `env`；必要时把 `timeRange` 扩到 `d7` 只重试一次，不依次探测所有环境。
- 可先做一次连通性自检：`keyword: "ERROR"`、`pageSize: 5`，`total > 0` 说明查询通道正常，再判定该 traceId 在该环境确实无记录。
- 模型运行日志只覆盖模型服务；设备端 / H5 / Web 的应用日志需换应用日志入口，按 `packageName` 查询。

## 场景一：对话直接给出的问题（A）

1. 逐条整理：标题、现象、复现步骤、预期、实际、证据（截图/日志）、涉及端、优先级/严重度。
2. 复现步骤或预期缺失时，先从截图、日志、traceID、代码与接口行为中推断；仍无法确定的才请用户补充，标注“待补充（用户确认无法提供）”，不把推测写成事实。
3. 一条问题对应一个 Issue；同一现象涉及多个端时，提在主要复现端，描述里注明关联端。
4. 字段就绪（已补齐，或已标注用户确认无法提供）后先执行 L2（调用 `max-defect-discovery`，见“提报前的定位”），把报告内容转成描述；再给用户看标题、描述要点和字段预览（含发现阶段、影响端、发现环境、根因分类），确认后创建；有截图一并上传。`issueCategory` 默认 `FUNCTION`，用户指定或性质特别明显时才改。
5. 回读核对后报告 `issueCode`。

## 场景二：代理自己发现的问题（B）

允许在以下活动结束后主动整理发现的问题：测试执行、日志排查、PreviewCheck 视觉检查、代码审查、接口/数据核对。

要求：

1. **先报告再提报**：说明发现位置、现象、影响、证据（traceId、接口返回、截图、文件行号），询问是否提报、提给谁。
2. **证据优先**：没有可复现证据的只作为观察项，不建缺陷单；用户明确要求“先提了再说”时才建单，并在描述里写明证据缺口。
3. **不夸大、不合并无关问题**：一个根因导致的多处表现可合并为一条，并列出现象；不同根因分开。
4. 用户确认后按场景一执行，其中“L2 → 转描述”不得省略。

## 场景三：文档或清单批量提交（C）

> 本场景用于逐条提交多个来源记录；每条仍按「单条对应」独立分析、独立建档，不合并上下文。

### 1. 读取来源

来源可以是 Mind 文档、showcase 问题记录、清洗清单或表格。逐条提取：序号、问题描述、模块/需求分组、截图、原文状态标记。

截图若在 Mind 文档中，用 Mind MCP `get_project_document_blob`（`projectId`、`resourceId`、`blobId`）取 base64 落成本地文件；不要手工重画、压缩或 base64 内嵌到描述。

### 2. 清洗口径

- **保留**：问题描述非空、状态不是 DONE、不是整行删除线、不是模板示例行。
- **排除**：已 DONE、删除线、空描述占位、与已建 Issue 标题完全重复的行。
- **标题**：按「标题规范与提交前体检」生成，最多 3 段：`【showcase】`（仅该来源）→`【需求名·模块】`→`【V版本】`；端、环境不写进标题；待确认项在标题末尾写 `（待确认）`。
- **类型**：Issue 平台当前只有 `DEFECT`；待确认项也用 DEFECT，靠标题前缀区分。
- **严重度映射**：致命/崩溃 → `A`；严重 → `B`；一般 → `C`；提示/轻微 → `D`。
- **优先级映射**：金额错误、阻断支付/下单 → 不低于 `P1`；一般功能问题 → `P2`；提示类 → `P3`（团队有既定口径时以团队为准）。
- **issueCategory**：默认 `FUNCTION`；只有用户明确指定，或问题性质特别明显时才改（性能 → `PERFORMANCE`；数据/金额归集 → `DATA`）。
- **扩展字段**：按“扩展字段（提交时自动填写）”计算发现阶段、影响端、发现环境、根因分类，一并进入清洗清单。
- **工程归属**：按实际复现端选择；跨端问题提在主要复现端，描述里注明关联端。
- **环境与账号**：发现环境填扩展字段；账号、门店、构建仍写描述末尾的“补充”。

输出清洗清单（Markdown/JSON），至少包含：序号、标题、模块、执行人、优先级、严重度、issueCategory、发现阶段、影响端、发现环境、根因分类、portfolioVersionCode、projectCode、iterationCode、附件文件名、备注摘要。

### 3. 执行人匹配（关键规则）

只能从每个模块的原始人员组里匹配，绝不能轮询、随机或跨模块分配：

- 别名先归一：`珊珊` → `陈珊珊`，`新武` → `肖新武`，`老纪` → `纪朋元`（以团队最新成员表为准）。
- 用归一后的姓名到 `issue_list_members` 精确匹配 `userId`。
- 模块人员组没有可匹配 QA，或姓名不在成员列表：执行人留空，标记 `待匹配测试人员`，默认跳过该行；需要提交时必须先由用户确认。
- 执行人写入用 `executorId`，不要用 memberId、组织 ID 或猜测的数字。

### 4. 预览与保护式提交

1. 先输出清洗清单和“将提交 N 条、跳过 M 条、待匹配 K 条”给用户确认；同时跑 `check-titles --input issues.json`，不通过先修正标题。
2. 只创建 **1 条**并回读验证（标题、工程、优先级、附件）。
3. 第一条成功后再提交剩余；**首次失败立即停止**，保留已完成结果，报告失败原因。
4. 每成功一条都写入结果文件（JSON + Markdown 对照表），记录 `issueCode`、标题、附件、执行人。
5. 幂等续跑：提交前按标题查重（`issue_page` 的 `title` 过滤 + 已有结果文件）；已存在的跳过，不重复建单。
6. 失败重试前先确认“上一次到底建单没有”，避免重复创建。

### 5. 附件上传

每张截图走：`prepareIssueAttachmentUpload` → `PUT` 文件字节 → `confirmIssueAttachmentUpload`。

- 沙箱内公开 OSS 域名不可达，把 `putUrl` 主机替换为 `sunmi-todhorn.oss-cn-hangzhou-internal.aliyuncs.com` 再 PUT，签名仍然有效。
- 附件文件名保留原序号（如 `04_扫码支付金额.png`），便于对照来源。
- 不要用 base64 内嵌图片，也不要上传压缩后的截图。

### 6. 回读与报告

- 单条详情用 `IssueQueryFacade/getIssue`；附件用 MCP `issue_list_attachments`。
- **扩展字段不在 `getIssue` 返回里**：用 `IssueQueryFacade/pageIssues`（`title` 过滤 + `includeExtendFields: true`）按 `issueCode` 精确匹配后读取，或直接重新调 MCP `issue_page`。
- 至少抽查 1 条，核对标题、优先级、严重度、工程、附件数、执行人、4 个扩展字段。
- 最终报告：已提交 / 已跳过 / 待匹配 / 失败数量，结果文件位置，一条已验证的 Issue 编号。

## 场景四：已有 Issue 维护（D）

- 改标题、执行人、优先级、严重度、工程：`updateIssueFields`，`fields: [{key, value}]`，带 `expectedVersion`。
- 补截图：走 prepare/PUT/confirm；同一 Issue 可多张。
- 改扩展字段（发现阶段 / 影响端 / 发现环境 / 根因分类）：走 MCP `issue_update_extend_fields`，带 `configVersion`、`expectedVersion` 和要替换的 `extendFields`；未提交的字段保持不变。`updateIssueFields` 不支持扩展字段。
- 改解决方案版本：走 MCP `issue_update_portfolio_version`，带 `expectedVersion`；传空字符串表示解除版本关联。
- **CLOSED 状态不允许更新扩展字段**，平台返回“当前缺陷问题状态不允许该操作”。需要回填时先由人工决定是否重开，技能不自动重开；解决方案版本不受此限制（已关闭 Issue 仍可更新）。
- 批量回填前先按状态过滤：只处理 PENDING / IN_PROGRESS / PROCESSED，CLOSED 单独列出交用户决定。
- 不支持通过 `updateIssueFields` 设置 `attachments`，会返回“fields 包含不支持或重复的字段”；附件只能走上传链路。
- 改标题或前缀前先确认用户口径；不要自行改版本号。
- **重写描述前先分析**：需要把完整分析写入已有 Issue 描述时，先按 L2 调用 `max-defect-discovery`（把 `issueCode` 作为其输入），再用 `update-fields --set-file description=desc.html` 写入；CLOSED 状态更新描述可能受限，失败时如实报告，不自行重开。

## 场景五：状态流转

- 开始处理：MCP `issue_start_processing` 或 `IssueCommandFacade/startProcessing`。
- 标记已处理：MCP `issue_mark_processed` 或 `IssueCommandFacade/markProcessed`。
- 关闭：MCP `issue_close`，必须给出 `closeResult`（RESOLVED / DUPLICATE / NOT_PRODUCT_DEFECT / WONT_FIX）；未经用户明确要求不要关闭。
- 关闭与重开由人工决策；技能只按指令执行。

## 扩展字段（提交时自动填写）

平台当前有 4 个扩展字段（以提交时 MCP 返回为准，目前 `configVersion: 2`）。建单通过 `configVersion` + `extendFields: [{fieldId, optionIds}]` 写入。**不要硬编码 fieldId / optionId**：提交前先调一次 MCP `issue_get_extension_configuration`，按 `nameZh` 和选项名解析；脚本用 `--extend-config` 读取这份配置。

| 字段 | 类型 | 自动填写规则 |
| --- | --- | --- |
| 影响端 | 多选 | **全自动**：按 `projectCode` 映射；跨端补多选；无法判定留空 |
| 发现环境 | 单选 | **全自动**：按“问题被发现时”的环境映射；无环境证据留空 |
| 发现阶段 | 单选 | **半自动**：按发现场景推断；无信号留空，预览时让用户选 |
| 根因分类 | 单选 | **条件自动**：仅 L2 定位已验证类别时填；“待研发确认”留空 |

### 影响端映射（按工程）

| projectName | 影响端 |
| --- | --- |
| restaurant_desktop | 桌面收银机 |
| restaurant_kiosk | Kiosk 自助机 |
| restaurant_mobile | 手持端 |
| restaurant_tv | TV 屏 |
| restaurant_mgt / restaurant_web | 管理后台 |
| reservation_client | 预订端 |
| restaurant_e_invoice / restaurant_e_invoice_h5 | 电子发票 |
| restaurant_qrorder_h5 | 扫码点餐 |
| restaurant_report_h5 | 报表 |
| restaurant_uploader_h5 | 上传工具 |
| website_builder / website_builder_service | 官网/建站 |
| restaurant_service | 后端服务 |
| restaurant_h5_login | TV 屏（TV 端登录工具） |
| restaurant_data | 报表（待确认） |
| restaurant_prototypes | 不映射 |

- Issue 没有 `projectCode`（文档/清单来源常见）时，按来源模块名匹配端；匹配不到留空，不猜。
- 跨端问题在主要复现端之外补选关联端；该字段是多选。
- 工程描述变化时以 `max-solution project get` 的实际描述为准，不只看工程名。

### 发现环境映射

| 证据环境 | 取值 |
| --- | --- |
| test | 测试环境-SANDBOX |
| pre | 预发环境-PRE |
| onl | 生产环境-PROD |

取“发现时的环境”，不是本次复现/定位的环境。用户报线上问题、代理在测试环境复现，发现环境仍填生产。没有环境证据就留空。

### 发现阶段推断

| 发现场景 | 取值 |
| --- | --- |
| 需求/用例/基线核查、showcase、Mind 文档静态发现 | 测试分析 |
| 开发同学自测发现 | 开发自测 |
| 执行冒烟用例发现 | 冒烟测试 |
| 执行模块/功能用例发现 | 模块测试 |
| 跨模块、端到端联调发现 | 集成测试 |
| 用户/客户/线上反馈 | 线上反馈 |
| 无信号 | 留空，预览时让用户选 |

不要为了“填满”默认成模块测试；发现阶段是统计口径，宁可留空等确认。

### 根因分类

- L2 定位已**验证**类别时才填：代码逻辑错误 / 需求设计问题 / 第三方依赖 / 性能、安全问题 / 安装配置问题 / 合并问题 / 复制问题 / 其他原因 / 其他。
- 只有“初步定位（待研发确认）”或推测时留空，不要把推测写成官方归因；研发关闭时再补。
- 性能、安全问题可直接填“性能、安全问题”。

### 提交前

1. 调 MCP `issue_get_extension_configuration` 拉配置，落成本地 JSON 供脚本解析；
2. 把 4 个字段值写进预览清单（影响端可多值），和标题、执行人一起确认；
3. 批量提交时每条单独计算，不共用一套值；
4. 回读时核对扩展字段，空值要说明是“无信号留空”还是“失败”。

## 字段口径（Issue）

| 字段 | 取值 | 说明 |
| --- | --- | --- |
| portfolioCode | POC 前缀 | 当前方案根编码，不是 PVC |
| portfolioVersionCode | PVC 前缀 | 默认取当前会话版本（`max-solution context`），脚本自动填充；用户指定其他版本时以指定为准 |
| projectCode | PRJ 前缀 | 按实际复现端选择 |
| iterationCode | ITE 前缀 | 与工程匹配的迭代 |
| title | `【需求名·模块】【V2.16】问题描述` | 最多 3 段；showcase 来源在最前加 `【showcase】`；待确认写末尾 `（待确认）`；端/环境不进标题 |
| description | 单行 HTML | 结论、影响、复现、预期、实际、影响面、根因、证据、修复建议；L2 时完整承载分析报告 |
| priority | P0–P3 | 金额/阻断类不低于 P1 |
| severity | A–D | 致命 A、严重 B、一般 C、提示 D |
| issueType | `DEFECT` | 当前平台唯一类型 |
| stage | `DEVELOPMENT` | 流程阶段；与“发现阶段”扩展字段不是一回事 |
| issueCategory | FUNCTION / PERFORMANCE / DATA / UNKNOWN | **默认 `FUNCTION`**；用户指定或性质特别明显时才改 |
| extendFields | 4 个扩展字段 | 见上一节；带 `configVersion` 提交 |
| executorId | 成员列表 userId | 不猜、不随机 |

## 描述模板（HTML）

L2 时描述主体来自 `max-defect-discovery` 的报告，不是另写一份：报告信息完整写入，结论、影响面、根因链、证据、对账结果、修复建议必须与报告一致，不得另编，也不因篇幅删减。

```html
<blockquote><strong>🔴 结论</strong>　一句话说清现象与损失，含影响范围。</blockquote>
<p><strong>⚠️ 影响</strong>　业务影响、波及端与场景、数据或金额影响。<br><strong>环境</strong>　P1 / 严重度 B；门店 <code>…</code>；构建 <code>…</code></p>
<h4>🔵 复现步骤</h4>
<p>1. …；<br>2. …；<br>3. …</p>
<h4>🟢 预期</h4>
<p>…（引用设计稿 / 需求 / 契约依据）</p>
<h4>🔴 实际</h4>
<p>…（关键数值、字段、状态对比）</p>
<h4>🔵 影响面</h4>
<p>同类场景 …；关联端 …；历史数据 …</p>
<h4>🔵 根因分析</h4>
<p>触发点 … <code>文件:行号</code>；机制原因 …；深层原因 …<br>证据：traceID <code>…</code>、接口 <code>…</code>、字段 <code>…</code>；边界对账：…</p>
<h4>🔵 证据与验证</h4>
<p>已验证 …；推断（待研发确认）…；未取得 …</p>
<h4>🔵 修复建议</h4>
<p>修复路径 R? …；改动点 … <code>文件:行号</code>；回归范围 …</p>
<p><strong>说明</strong>　截图见附件；完整分析见缺陷分析报告。</p>
```

模板按报告实际内容取舍：报告里没有的节不写，已有的证据与根因不得删减。

标签与正文之间用全角空格 `　` 分隔，避免“标签贴正文”糊成一片。

**描述 HTML 必须压成一行（单行是格式要求，不代表内容要短）。** 腾黄渲染器会保留 HTML 里的换行和空行，每个分节前后在原有边距之外再叠加 1–2 个空行，整篇空白会明显放大。实测：F38R-95 的描述有 24 个换行、6 处空行，分节之间出现大片空白；F38R-93 同为 5 个 `<h4>` + 7 个 `<p>`，但换行数为 0，渲染正常。换行一律用 `<br>` 控制；脚本 `compact_html` 会在建单和改描述时自动去掉换行，但源文件也应直接写成单行。

Issue 描述渲染实测（2026-10-30，已由用户截图确认）：

- 保留：`<strong>`、`<code>`、`<br>`、`<table>`、`<blockquote>`、`<ul>/<ol>`、https 链接（href 必须是 https）。
- 清洗：`style="color:…"`、`<font color>`、`<mark>`、`class`、`<div>`；**正文无法设置字体颜色**，只有链接保留默认蓝色。
- **能力实测（2026-10-30，同一渲染器）**：可用 —— `<h4>`（加粗放大，是唯一能做出字号层级的手段）、`<blockquote>`（左侧灰竖线 + 缩进，可用作结论横幅）、`<table>`（带框线，看着像表单）、`<strong>`、`<code>`、`<br>`、`<ul>/<ol>`。被清洗 —— `<hr>`、`<h5>`（约等于正文）、`<u>`、`<em>`、`<del>`、`<sup>/<sub>`、`<details>/<summary>`。
- **默认排版：结论用 blockquote 横幅 + 正文用 `<h4>` 分节**（每节一个小段，节内 `<br>` 分条）。层级来自 H4 的字号，颜色来自标题前的 emoji，两者都不能丢。
- 备用：`<h4>` 的段前段后留白偏大，描述会显得松散；需要更紧凑时改用单个 `<p>` + `<br><br>` 分节（无字号层级，但更短）。
- 不要用表格：即使单列表格，每行也带框线，看起来像表单，用户明确评价“丑”。
- 不要用两列表格：第一列会被渲染成等宽列，短标签也压不窄。
- 不要用 `<ul>/<ol>` 做正文结构：列表和多个 `<p>` 都会产生明显段距。
- **不要用 ①②③ 替代 emoji 做分节**（实测丢掉唯一的颜色锚点，整篇变平，用户判为更差）。emoji 圆点是清洗规则下唯一可用的颜色线索，必须保留。反过来，`<blockquote>` 本身是好用的，之前的失败是因为同时换了编号、只剩引用块结构。
- `<code>` 只用在确需扫读的短片段（`文件:行号`、账号、门店号），不要整句包 code。
- 内容以信息完整为先，允许描述较长；不要为了压短删减证据和根因细节，也不要留无意义空行。
- **排版改动后必须看真实渲染**：沙箱打不开开发者中心页面，改完要请用户截图确认，不能只凭存储的 HTML 判断“好看”。
- 用彩色标记区分信息：🔴 问题/实际、🟢 预期、🔵 分节、⚠️ 影响、ℹ️ 说明。
- 长描述用 `--set-file description=desc.html` 从文件传。
- 示例模板见 `references/描述模板/缺陷描述示例.html`。

## 提交保护规则

1. 先出清单，人工确认。
2. 只提交 1 条并验证成功。
3. 第一条成功后才提交剩余。
4. 每成功一条持久化结果。
5. 首次失败立即停止，保留部分结果并报告原因。
6. 重试前先确认是否已建单。

## 限流与冲突

- 接口有频率限制：短时间大量请求后查询可能返回空数据，写入可能返回“缺陷问题已被其他操作更新，请刷新后重试”。
- 串行执行，条目间隔 1.5–2 秒；冲突时重读版本后重试，最多 3–4 次；仍失败就停下报告。
- 不要并发轰炸，也不要靠循环重试掩盖权限或字段问题。

## 常见错误

**编码与版本**
- 把 PVC 版本编码当 portfolioCode。
- 建单只传 `portfolioCode`、不传 `portfolioVersionCode`，导致列表里“解决方案版本”为空；脚本已自动取当前会话版本。
- 把 TB 的分组 ID、分类 option ID 带到 Issue。

**查重与标题**
- 未查重就建单，产生重复缺陷。
- 标题堆到 4 段以上前缀，把端、环境、待确认全塞进标题；或同一维度重复（`【报表·营业概览】【报表】`、`【TV配置端·媒体素材】【配置端】`）。
- 模块段与端标签矛盾（`【TV展示端·文案与语言】…【配置端】`），导致按端筛选时判断错误。

**分析与证据**
- 把没有证据的观察写成确定缺陷。
- 把初步定位写成确定根因，或者因为定位不出来就拖着不提报。
- 默认应做深度定位却只做轻量定位、直接提报；降档必须先说明原因并得到用户认可。
- 用户只想快速提报时，自作主张做深度排查。
- L2 提报前没有调用 `max-defect-discovery`，直接手写“初步定位”当分析结论。
- 把 `max-defect-discovery` 第 6 步的评论当成描述更新；描述由本技能写入，两者不重复。
- AI 未先尝试分析就直接向用户索要必填字段。
- 用猜测填补分析不出的字段，而不是如实请用户补充。
- 查 traceId 日志时不带 `projectName`/`projectCode`，返回空就误判“没有日志”。
- 只按用户口头环境查询、查不到也不复核环境就下结论；`env` 必须是用户确认的 test/pre/onl。
- 把 traceId 命中记录之外的摘要当作同一条链路的证据。

**描述与附件**
- 把 `max-defect-discovery` 的 Markdown 报告原样贴进描述（应为压成一行的 HTML）。
- 用 `IssueCommandFacade/getIssue` 查详情（应使用 `IssueQueryFacade/getIssue`）。
- 试图用 `updateIssueFields` 改附件（不支持，只能上传）。
- 用公开 OSS 域名 PUT 附件（沙箱不可达，需换内网域名）。
- 用 base64 内嵌截图，或压缩、重画证据图。

**工程与执行人**
- 执行人用 memberId 或组织 ID（应为成员列表的 `userId`）。
- 随机或跨模块分配执行人，而不是从模块原人员组匹配。

**扩展字段**
- 硬编码扩展字段的 fieldId / optionId（配置改名、加选项后失效）。
- 把“发现环境”填成本次复现环境，而不是问题被发现时的环境。
- 把“初步定位/推测”填进根因分类，把推测写成官方归因。
- 发现阶段没有信号时默认填“模块测试”凑满字段。
- 用 `updateIssueFields` 改扩展字段（应走 MCP `issue_update_extend_fields`）。
- 用 `IssueQueryFacade/getIssue` 回读扩展字段并得出“没填上”的结论（该接口不返回扩展字段）。
- 对已关闭 Issue 批量回填扩展字段，整批失败并反复重试（CLOSED 状态不允许该操作）。
- 没有依据就把 `issueCategory` 从默认的 `FUNCTION` 改成其他类型。

**提交与状态**
- 没有先建 1 条验证就直接批量创建。
- 未经用户确认关闭 Issue。

## 脚本

`scripts/todhorn_issue.py`：

```bash
python3 scripts/todhorn_issue.py check-titles --input issues.json
python3 scripts/todhorn_issue.py --portfolio-code POC... create --input issues.json --extend-config extension-config.json
python3 scripts/todhorn_issue.py --portfolio-code POC... update-fields --issue F38R-41 --set title="..."
python3 scripts/todhorn_issue.py --portfolio-code POC... update-fields --issue F38R-41 --set-file description=desc.html
python3 scripts/todhorn_issue.py --portfolio-code POC... upload --issue F38R-41 --file 01.png
python3 scripts/todhorn_issue.py --portfolio-code POC... assign --issues F38R-40,F38R-41 --user-id 5909
python3 scripts/todhorn_issue.py --portfolio-code POC... verify --issues F38R-40,F38R-41 --extend-config extension-config.json
```

`issues.json` 为数组，字段同建单接口；`issueCategory` 缺省为 `FUNCTION`。扩展字段用 `extend` 按选项名填写，脚本从 `--extend-config` 解析 optionId：

```json
{
  "title": "【订单】【V2.16】…",
  "projectCode": "PRJ...",
  "iterationCode": "ITE...",
  "issueCategory": "FUNCTION",
  "extend": {
    "发现阶段": "模块测试",
    "影响端": ["手持端", "后端服务"],
    "发现环境": "测试环境-SANDBOX",
    "根因分类": "代码逻辑错误"
  }
}
```

- `根因分类` 未验证时直接省略该键，不要传空串或“待确认”。
- 影响端是数组；`发现阶段` / `发现环境` / `根因分类` 是单值。
- `extension-config.json` 保存 MCP `issue_get_extension_configuration` 返回的 `data`（含 `configVersion` 和 `fields`），每次提报前重新拉取。

脚本从沙箱环境读取凭据，串行执行并做冲突重试。

## 参考文档

- `references/_bundled/工作台/提交缺陷/showcase问题记录/showcase问题记录_TB缺陷清洗清单.md`：旧版清洗清单示例，可参考清洗口径与执行人匹配表；其中的 TB 字段仅作历史参考。
- `references/_bundled/工作台/提交缺陷/showcase问题记录/showcase问题记录_TB提交结果.md`：旧版提交结果示例，可参考结果记录格式。

## 文档质量类缺陷（2026-11-02 补）

适用：需求/设计文档互相矛盾、同一文档自相矛盾、口径缺失、正文未随裁决更新。

- 标题：`【需求名·需求文档】【V2.16】问题描述（待确认）`；类型并入模块段，不另加 `【需求文档】` 前缀。
- 类型 `UNKNOWN`；严重度按是否影响实现或验收：影响实现/验收用 B、P1；仅表述不一致用 D、P3。
- 描述结构：结论 / 影响 / 冲突内容（A、B、C 各自出处）/ 证据位置（文档 + 章节或行号）/ 建议 / 说明（静态比对，未执行运行时验证）。
- 需求更新后，原 `（待确认）` Issue 变成确定缺陷时，更新标题（去掉末尾标记）、优先级和描述，不新建重复单。
- 只列冲突和出处，不替产品裁决。

### 两个易错点

- **HTML 转义**：路径里的 `&` 直接写 `&`，不要写 `&amp;`，否则会被二次转义，页面显示 `&amp;`。
- **契约变更后的参数错位**：被调服务新增参数后，检查仍按位置传参的调用方是否少传一个参数、导致后续实参整体左移。这类问题静态即可定位，描述写「静态推断，运行态未验证」。