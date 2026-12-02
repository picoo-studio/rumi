# MAX QA Agent 成员上手手册

这份手册面向团队成员，说明如何在自己的电脑上拉取、配置、启动并规范使用 MAX QA Agent，以及如何使用和贡献团队共享知识。
- 如需直接学习**如何按测试用例、UI 设计稿、需求文档执行 Android 与 Web 测试，提报腾黄 Issue，以及使用 DSH（DS Bot）多智能体舰队并行提效**，请直接阅读 **[团队实战培训手册](./TRAINING.md)**。
- 产品完整能力与机制边界见 [项目总览](../README.md)。

> **运行模式：每位成员各自在自己的电脑上运行一份服务。**
> 服务固定监听本机 `127.0.0.1:8080` 且不提供登录认证；不要把它当作公共服务器，也不要通过端口转发或反向代理暴露到局域网/公网。

## 1. 运行前准备

**基础必需：**

- **Git**：拉取仓库与同步共享知识/技能。
- **Go 1.26.8 或更高版本**：运行 `go version` 确认版本。
- **模型网关凭据**：团队分配的模型 API 地址（`baseUrl`）、模型 ID 列表（`models`）与本机 `apiKey`。
- **现代浏览器**：Chrome / Edge / Safari 最新版（GUI 已内嵌进 Go 服务，无需安装 Node.js 即可运行工作台）。

**按测试场景选配：**

- **Android 真机/模拟器测试**：安装 `adb`，连接开启 USB 调试并已授权的设备。仓库 `tools/android-mcp/` 已内置全平台版 `android-mcp`（支持 macOS、Linux、Windows 的 `arm64` 与 `amd64`，自动按主机平台路由）。
- **应用性能追踪（`.max_trace`）**：使用仓库随附的 `tools/app-trace-mcp/app-trace-mcp`（详见 [本地工具说明](../tools/README.md)）。
- **Web 页面测试**：本机安装 Node.js（提供 `npx`），并在 `config.json` 中按需加入 `@playwright/mcp` 等浏览器 MCP。

## 2. 获取代码与傻瓜式初始化（免手动改 JSON）

1. 克隆仓库并进入根目录：

   ```sh
   git clone <团队仓库地址> max-qa-agent
   cd max-qa-agent
   ```

2. 一键启动工作台并自动打开浏览器：

   - **macOS / Linux**：
     ```sh
     ./start.sh
     ```
   - **Windows**：双击根目录的 `start.cmd`（或在 PowerShell 执行 `go run ./cmd -open`）。

3. 在浏览器自动弹出的 **「新手傻瓜式初始化向导」**（也可随时点顶栏右上角 **「⚙️ 初始化配置」** 打开）中完成 4 步点选：
   - **① 模型网关与默认模型**：填入网关地址与 API Key，点击 **「探测可用模型」** 直接勾选默认模型；
   - **② 测试工具开关**：自动检测当前系统平台、`adb`、已连真机与 `Node.js` 状态，勾选启用 `android-mcp` / `Playwright MCP`；
   - **③ Mind 线上用例与需求文档（可选）**：点击向导内置链接打开 [Mind 组织设置 → 成员管理 → 访问凭证](https://mind.maxiot-inc.com/organization-settings) 创建 `ut_...` 个人访问令牌，粘贴后点 **「测试连接」**；
   - **④ 腾黄缺陷提报 Token 与项目测试密码（可选）**：点击向导内 **「📋 一键复制提取代码」** 在已登录的 [MaxIDE](https://ide.maxiot.com) 控制台提取 `X-Token` 并点 **「验证腾黄连接」**；下方已内置全球主线（`F38R-*`）与泰国 GPOS（`S02R-*`）的租户、方案、门店与默认账号，按需填入测试后台密码即可（保存在本机私密 `.local-credentials.json`，新建对应项目会话时自动隔离注入，不污染全局 `config.json`）。
   - 点击 **「一键保存并启用」** 即可热生效（外部 IDE 用户也可点向导左下角 **「复制外部 IDE MCP 配置」** 一键生成 `.vscode/mcp.json` / `.mcp.json`）。

   > 如需手动查看或维护高级字段（如 `nonStreamModels`、`contextMaxBytes`、`modelExclude`），仍可直接编辑本机 `config.json`（已被 `.gitignore` 排除，切勿提交 Git）。

## 3. 启动、停止与执行测试

在仓库根目录启动服务：

```sh
go run ./cmd -config config.json
```

看到 `session server listening on http://127.0.0.1:8080` 后，打开浏览器访问 <http://127.0.0.1:8080/>。停止服务可在终端按 `Ctrl+C`。

**一次标准测试会话怎么跑：**

1. **新建会话**：进入工作台新建会话，按需在输入框旁选择模型。
2. **给出明确任务与前置**：在消息里写明被测项目（例如“餐饮 / 全球主线”）、测试用例（可直接粘贴或上传文件后用 `@` 引用）、目标设备号（多设备必须明确 serial）及账号/环境前置。
3. **观察并核对结果**：
   - Agent 会登记用例台账（`qa_plan`），逐条领取并记录实际观察和工具回执证据（`qa_result`）。
   - **核心原则：工具调用成功 ≠ 业务用例通过。** 没有观察到的页面/数据变化只能记为未执行或阻塞。
   - 涉及下单、支付、删改生产/共用数据的步骤，务必先确认测试范围。
4. **查看台账与排障**：点击顶部 **“执行台账与经验评审”** 查看每条用例状态与检查点；需要排查上下文或模型请求时可启动 [Context Lens](../dev/README.md)。

## 4. 项目知识与经验体系怎么用

仓库内共有三类“知识/经验”，职责清晰分离，互不干扰：

| 位置 | 作用范围 | 工作机制 |
| --- | --- | --- |
| [`knowledge/`](../knowledge/restaurant/README.md) | **团队共享项目知识库**（随 Git 分发） | 配置 `"knowledge": "./knowledge"` 后自动生效。当你在对话中提到对应项目（匹配 `project.json` 中的名称或别名，如 `restaurant`、`餐饮`、`全球主线`），宿主每轮会自动检索相关领域规则、页面结构、环境与历史踩坑，也支持 Agent 调用 `knowledge_list/search/read` 定向查阅。 |
| 会话目录 `qa.db` | **本机单会话台账与经验候选**（不随 Git 提交） | 保存在 `dir`（如 `./data/session_xxx/qa.db`）中，记录用例执行台账与带工具回执的经验候选（`qa_candidate` / `qa_discovery`）。在工作台“执行台账与经验评审”核准并点击发布后，才会生成 `experience-*.md` 写入本地 `knowledge/<project>/`。 |
| `.learnings/` 与 [`AGENTS.md`](../AGENTS.md) | **Agent 协作与防错规范**（随 Git 分发） | 沉淀跨任务的通用排障经验、接口契约与禁止重犯的硬规则（如多设备必带 `-s`、保存生效必 `reload` 等）。 |

**团队如何共建知识库：**
1. 你在本机跑完测试后，将有复用价值的经验候选在工作台评审发布到本地 `knowledge/<project>/`。
2. 提交 Git 前检查新增/修改的 Markdown，确保**不含明文密码、Token、Cookie 或敏感客户数据**。
3. 通过正常的 `git commit` / MR 合入主分支，其他成员 `git pull` 后无需重启服务，下一轮对话即可自动检索到新知识。

## 5. 目录卫生与团队协作约定

为了保持仓库长期干净、所有成员拉下来即用，请遵守以下约定：

- **不要在仓库根目录散放截图、日志、APK 或临时脚本**：会话内的临时文件请放在会话自带的用户工作区（`${SESSION_DIR}/user`），或本机已列入 `.gitignore` 的 `temp/`、`downloads/`、`evidence/` 目录中。
- **不要把临时脚本放进 Go 源码包目录**：`cmd/`、`core/`、`builtin/`、`extend/`、`dev/`、`gui/` 仅存放工作台工程代码与单测。
- **提交前必查状态**：执行 `git status --short` 与 `git diff --cached`，确认未混入 `config.json`、配置备份、会话数据库或未脱敏截图。

## 6. 常见问题排查

| 现象 | 排查与解决方式 |
| --- | --- |
| 启动报 `decode JSON` 或 `unknown field` | `config.json` 启用了严格字段校验：检查 JSON 逗号/引号格式，删除拼写错误的未知字段，并确认 `module.baseUrl`、`module.models`、`dir` 非空。 |
| 启动报 `address already in use`（8080 端口占用） | 说明本机已有工作台或其他进程监听 `127.0.0.1:8080`；先关闭旧进程再启动。 |
| Android MCP 报无法执行、设备找不到或已占用 | macOS/Linux 检查执行权限与隔离属性（见 [`tools/README.md`](../tools/README.md)）；运行 `adb devices` 确认设备为 `device` 状态；若 `list_devices` 显示 `occupied: true`，说明本机其他会话正在使用该设备，等待释放或核实后再调用 `occupy_device`。 |
| 对话中未自动触发项目知识检索 | 在首条提示词中明确写出项目名称或别名（见 `knowledge/<项目>/project.json`），并确认 `config.json` 已设置 `"knowledge": "./knowledge"`。 |
| 切换模型后旧排队消息报错暂停 | 已入队消息绑定入队时的模型；若从 `config.json` 删除了该模型 ID，可点击停止清空队列后用当前可选模型重发。 |

## 7. 文档导航

| 文档 | 适用场景 |
| --- | --- |
| [团队实战培训手册（TRAINING.md）](./TRAINING.md) | 按用例 / UI 设计稿 / PRD 测 Android 与 Web、提报 Issue、使用 DSH 多智能体并行提效 |
| [项目总览（README.md）](../README.md) | 了解整体架构、核心能力与配额边界 |
| [本地随附 MCP 工具说明](../tools/README.md) | 配置 `android-mcp`、`app-trace-mcp`、`business-code-mcp` 与 Playwright |
| [服务端与 API 文档](../cmd/README.md) | 深入查看配置校验、会话并发、HTTP/WebSocket 协议与测试命令 |
| [Context Lens 日志查看器](../dev/README.md) | 查看模型原始请求/响应、上下文裁剪与 Token 估算 |
| [文件操作扩展说明](../extend/README.md) | 了解工作区文件读写工具与目录安全边界 |
| [QA 用例执行技能](../skills/qa-case-execution/SKILL.md) | 了解 Agent 执行用例、记录检查点与提交结果的流程 |
| [腾黄 Issue 缺陷提报技能](../skills/max-defect-submit/SKILL.md) | 了解测出缺陷后的查重、定位、单行 HTML 描述、附件上传与建单流程 |
| [餐饮项目共享知识库](../knowledge/restaurant/README.md) | 查看业务域、页面地图、环境与测试方法沉淀 |
| [Agent 工作约定](../AGENTS.md) | 查看仓库内 AI Agent 强制遵守的实测硬规则 |
