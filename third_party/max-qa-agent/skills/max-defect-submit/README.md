# max-defect-submit（腾黄 Issue 版）安装说明

版本 1.8.3。目标平台从 Teambition 切换为腾黄 Issue，保留了旧版的“清洗 → 执行人匹配 → 预览 → 先建 1 条 → 保护式批量 → 持久化 → 回读验证”流程。

提报前默认做 L2 深度定位：复现、抓证据、定位到代码/接口/数据、给出初步根因与影响面。只有用户明确要求快速提报或环境不具备时，才降档到 L1（轻量）或 L0（只提报），并说明原因。L2 定位新增「按 traceId 拉取云端日志」步骤：工程上下文 → 日志列表 → 详情 → 回代码定位；日志列表必须带 `projectName`/`projectCode`，`env` 只取用户确认的 test/pre/onl，查不到先复核工程与环境再做一次 `ERROR` 连通性自检。

解决方案版本：建单时默认取当前会话的 `portfolioVersionCode`（`max-solution context`），脚本自动填充；不传会导致列表里“解决方案版本”为空。可用 `--portfolio-version-code` 覆盖，或在 issues.json 的条目里单独指定。

扩展字段：腾黄 Issue 现有“发现阶段 / 影响端 / 发现环境 / 根因分类”4 个扩展字段，建单时自动填写。影响端按 `projectCode` 全自动映射，发现环境按“发现时的环境”（test/pre/onl → SANDBOX/PRE/PROD）全自动，发现阶段按来源场景推断、无信号留空，根因分类只在 L2 定位已验证时填写。`issueCategory` 默认 `FUNCTION`，用户指定或性质特别明显时才改。提交前用 MCP `issue_get_extension_configuration` 拉配置，按选项名解析 optionId，不硬编码 ID。

描述排版：平台会清洗 `style`、`<font color>`、`<mark>`、`class`、`<div>`，正文颜色不可用；用 🔴/🟢/🔵/⚠️ 标记。**默认结构：结论用 `<blockquote>` 做横幅（左侧灰竖线），正文用 `<h4>` 分节（唯一能做出字号层级的标签），每节一个小段、节内 ` <br> ` 分条**。已实测被清洗：`<hr>`、`<h5>`、`<u>`、`<em>`、`<del>`、`<sup>/<sub>`、`<details>`；表格虽保留但带框线像表单，两列表格首列等宽压不窄，都不要用；`<ul>/<ol>` 和多 `<p>` 段距过大。分节不要用 ①②③ 替代 emoji（会丢掉唯一的颜色锚点）。`<code>` 只包文件行号、账号、门店号这类短片段。排版改动后要请用户截图确认真实渲染。

**描述 HTML 必须压成一行**：渲染器会保留换行和空行，每个分节前后会多出 1–2 个空行，整篇空白明显放大（实测 F38R-95 有 24 个换行，分节之间大片空白；F38R-93 为 0 个换行，渲染正常）。换行一律用 `<br>`；脚本在建单和改描述时会自动去掉换行。长描述用 `--set-file description=desc.html` 从文件读取，示例见 `references/描述模板/缺陷描述示例.html`。

支持三种来源：对话里直接给出的问题、代理在测试/日志/预览检查/代码审查中自己发现的问题、Mind 文档或表格中的批量记录。文档来源才需要清洗；对话直给和自测发现按条确认后提报。

## 目录

```text
max-defect-submit/
├── SKILL.md
├── README.md
├── scripts/
│   └── todhorn_issue.py
└── references/_bundled/工作台/提交缺陷/showcase问题记录/
    ├── showcase问题记录_TB缺陷清洗清单.md
    └── showcase问题记录_TB提交结果.md
```

两份 references 是旧版 TB 清洗/结果示例，只用于参考清洗口径和结果格式，其中的 TB 字段不再使用。

## 安装

```bash
mkdir -p ~/.claude/personal-skills
cp -r max-defect-submit ~/.claude/personal-skills/
```

也可以直接导入 `max-defect-submit.zip`。安装后新会话里应能看到 `max-defect-submit` 技能。

## 依赖

- 沙箱能读取本地环境（`USER_TOKEN`、`TENANT_CODE`）。
- 当前方案存在 `portfolioCode`（POC 前缀），可用 `max-solution context` 查询。
- 附件上传需要访问 OSS 内网域名；脚本会自动把公开域名替换为内网域名。
- 执行人姓名到 `userId` 的解析需要 MCP `issue_list_members`。

## 快速验证

```bash
python3 scripts/todhorn_issue.py --portfolio-code POC... verify --issues F38R-40 --extend-config extension-config.json
```

输出应包含标题、状态、优先级、工程、执行人、issueCategory 和扩展字段（带配置时还原成选项名），且不打印 token。

## 批量建单

```bash
python3 scripts/todhorn_issue.py --portfolio-code POC... create --input issues.json --extend-config extension-config.json
```

`extension-config.json` 保存 MCP `issue_get_extension_configuration` 返回的 `data`（含 `configVersion` 和 `fields`）。`issues.json` 用 `extend` 按选项名填写，脚本负责解析成 `fieldId` / `optionId`：

```json
[
  {
    "title": "【showcase】【做法加料计价方式优化】【V2.16】购物车小计闪跳",
    "description": "<p><strong>现象：</strong>…</p><p><strong>复现步骤：</strong>…</p><p><strong>预期：</strong>…</p><p><strong>实际：</strong>…</p>",
    "priority": "P2",
    "severity": "C",
    "projectCode": "PRJ...",
    "iterationCode": "ITE...",
    "issueType": "DEFECT",
    "stage": "DEVELOPMENT",
    "issueCategory": "FUNCTION",
    "extend": {
      "发现阶段": "模块测试",
      "影响端": ["手持端", "后端服务"],
      "发现环境": "测试环境-SANDBOX",
      "根因分类": "代码逻辑错误"
    }
  }
]
```

- `portfolioVersionCode` 缺省自动取当前会话版本；需要指定其他版本时在条目里单独写。
- `issueCategory` 缺省为 `FUNCTION`。
- 影响端是数组；其余三个字段是单值。
- `根因分类` 未验证时省略该键，不要传“待确认”。
- 配置里的选项名或 ID 变化时只需重新拉配置，不用改脚本。

## 上传附件与指派

```bash
python3 scripts/todhorn_issue.py --portfolio-code POC... upload --issue F38R-41 --file 01.png
python3 scripts/todhorn_issue.py --portfolio-code POC... assign --issues F38R-40,F38R-41 --user-id 5909
```

接口有频率限制，脚本默认串行并间隔 1.5 秒；遇到版本冲突会自动重读版本后重试。
