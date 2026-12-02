# MAX QA Agent 团队实战培训手册（Android & Web 测试）

本手册用于团队内部培训与日常实战速查，帮助成员快速掌握如何使用本项目对 **Android 端（台式 POS / 手持 POS / 叫号 TV 等）** 和 **Web 端（门店 / 总部管理后台）** 完成从测试执行到缺陷提报的完整闭环：

1. **按【测试用例】逐条执行与取证**
2. **按【UI 设计稿】开展视觉还原与交互走查**
3. **按【PRD / 需求文档】开展需求验收与探索性测试**
4. **测出问题后按规范【查重、定位并提报腾黄 Issue】**
5. **用【DSH（DS Bot）多智能体框架】实现多角色分工并行与长稳托管**

> 初次安装与基础配置可配合 [成员上手手册](./README.md) 与 [项目总览](../README.md) 一起阅读。

---

## 一、先选工作模式：三种用法怎么选？

本项目支持从“单人工作台”到“多智能体测试舰队”的三种工作模式，底层共用同一套 **执行规范（[`AGENTS.md`](../AGENTS.md)）+ 团队知识库（[`knowledge/`](../knowledge/restaurant/README.md)）+ 测试技能（[`skills/`](../skills)）+ 本地工具（[`tools/`](../tools/README.md)）**：

| 对比维度 | 模式 A：内置本地工作台（推荐单人成批用例） | 模式 B：IDE 单窗口外部 Agent（推荐单点走查/联调） | 模式 C：DSH（DS Bot）多智能体舰队（推荐多线并行/压测提效） |
| --- | --- | --- | --- |
| **启动与入口** | 运行 `./start.sh`（Windows 双击 `start.cmd` 或 `go run ./cmd -open`），自动打开 `http://127.0.0.1:8080/` | 用 VS Code Copilot、Claude Code、Cursor、WorkBuddy 直接打开本仓库 | 打开本机 DSH（DS Bot）Web 工作台，在项目群或对总管 `Chief` 发话 |
| **核心优势** | **内置傻瓜式初始化向导**、新建会话一键选项目/真机/模板、原生 `qa.db` 台账与断点恢复 | 免启动服务；方便联动多仓库源码、Figma/文档 MCP | **Chief 总管统筹 + 多专职 Bot 并行**：边跑 100 轮长稳压测，边做功能走查、提单与复盘，支持每日定时任务 |
| **硬规则加载** | 宿主系统提示词 + 技能约束 | 自动读取根目录 [`AGENTS.md`](../AGENTS.md) | 各专职 Bot 绑定本仓库工作目录，自动遵守 [`AGENTS.md`](../AGENTS.md) 与群公告路由 |
| **项目知识使用** | 提到项目名自动检索注入 `knowledge/<项目>/`（含环境基线） | 提示词点名先读 `knowledge/<项目>/README.md` | 按项目分群（如全球主线群 / GPOS 群）自动路由到对应 `knowledge/<项目>/` |
| **证据与凭据** | 会话目录 + 本机私密 `.local-credentials.json`（按项目隔离注入会话，不污染全局 `config.json`） | `./evidence/` + 本机 `.local-credentials.json` | `.workbuddy/<项目>/evidence/` + DS Bot Secrets（`$DSH_SECRET_*`） |

---

## 二、新手 3 分钟傻瓜式初始化（零手改 JSON · 免记租户编码）

### 1. 一键启动并完成图形化初始化向导

1. **启动服务**（无需手动复制或编辑 `config.json`）：
   - **macOS / Linux**：终端在仓库根目录运行 `./start.sh`（自动补齐二进制执行权限、解除 macOS 隔离属性并打开浏览器）。
   - **Windows**：直接双击仓库根目录的 `start.cmd`（或在 PowerShell 执行 `go run ./cmd -open`）。
2. **在自动弹出的「新手傻瓜式初始化向导」中按 4 步点选**（随时也可点顶栏右上角 **「⚙️ 初始化配置」** 重新打开）：
   - **① 模型网关与默认模型**：填入网关地址与 API Key（本地网关可点快捷按钮一键填入），点击 **「探测可用模型」** 即可点选模型，无需手敲模型名。
   - **② 测试工具与真机体检**：向导自动检测当前系统架构、`adb`、已插线的 Android 真机型号以及 Node.js 环境，勾选启用 `android-mcp` 与 `Playwright MCP`。
   - **③ Mind 需求文档与测试用例接入（MCP）**：
     - Endpoint 已默认预填，无需查找；
     - 点击向导内的直达链接打开 **[Mind 左下角自己的名字 → 访问凭证](https://mind.maxiot-inc.com/organization-settings)**，点击橙色 **「创建令牌」**，复制一次性显示的 `ut_...` 个人访问令牌粘贴到输入框，点 **「测试连接」** 显示绿色成功即可。
   - **④ 腾黄提单 Token 与项目密码预设（免配租户与方案编码！）**：
     - **10 秒获取腾黄个人 Token（`X-Token`）**：点击向导内的链接打开已登录的 **[MaxIDE / 腾黄平台](https://ide.maxiot.com)** → 按 `F12`（Mac 按 `Cmd + Option + I`）切到 `Console`（控制台） → 点击向导里的 **「📋 一键复制提取代码」** 粘贴回车，Token 即自动进剪贴板；粘回向导点 **「验证腾黄连接」** 即可确认有效。
     - **项目环境与租户已全部内置**：**餐饮 · 全球主线（`F38R-*` / `test0716`）** 与 **泰国 GPOS（`S02R-*` / `teststore0227！`）** 的租户编码（`TNT...`）、方案编码（`POC...`）、沙箱地址（维护在 `knowledge/<项目>/environment.md`）均已内置，你只需按需填入测试后台登录密码。保存后存储在 `.local-credentials.json`（`0600` 权限，已被 Git 忽略），**新建对应项目的会话时自动按项目隔离注入 `${RESTAURANT_WEB_PASS}` 或 `${GPOS_WEB_PASS}`，绝不跨项目串线，也不会污染 `config.json` 全局 `"env"`**。
3. 点击右下角 **「一键保存并启用」** —— **立即热生效，无需回终端重启服务！**
   - **如果你使用外部 IDE Agent（VS Code Copilot / Cursor / Claude Code / WorkBuddy）**：直接在向导左下角点击 **「复制外部 IDE MCP 配置」**，会自动生成适配你当前操作系统路径（含 `android-mcp`、`playwright`、`mind`）的 `mcpServers` JSON，粘贴到 `.vscode/mcp.json` 或 `.mcp.json` 并填入 `ut_...` 令牌即可使用。

### 2. Android 端连接与设备独占锁检查

1. 插线或无线连接设备，终端/PowerShell 执行 `adb devices`，确认 `adb` 在系统 `PATH` 中且目标设备状态为 `device`。
2. **多设备铁律**：本机连有多台设备时，所有命令与任务描述**必须显式指定设备序列号（SN）**。
3. **跨会话设备独占锁（`occupy_device` → `device_token` → `release_device`）**：
   - 当前版本 `android-mcp` 内置本机跨进程设备占用锁：先调用 `list_devices({})` 查看在线设备及 `occupied` 状态；
   - 操作目标设备前**必须先调 `occupy_device(device_id)` 独占设备并取得 `device_token`**，后续 `observe_ui`、`act_node`、`start_app`、`take_screenshot` 等设备级调用全程携带该 `device_token`；
   - 测试收尾或切换设备时调用 `release_device(device_id, device_token)` 释放锁（会话关闭时也会自动回收）；若发现目标设备 `occupied: true`，说明本机其他会话/数字员工正在用该机器，先核实再操作，切勿强抢。
4. **同机多包检查**（以下命令把管道放进设备侧 `sh`，在 macOS / Linux / Windows PowerShell 下完全通用）：
   - 查已装包：`adb -s <SN> shell "pm list packages | grep sunmidebug"`
   - 查当前前台：`adb -s <SN> shell "dumpsys window | grep mCurrentFocus"`
   - 查真实版本：`adb -s <SN> shell "dumpsys package <包名> | grep -E 'versionName|versionCode'"`

### 3. Web 端连接检查

1. 本机需安装 **Node.js 18+**（提供 `npx`）与 **Google Chrome**。
2. 在 `config.json` 的 `localMcp`（通过「初始化配置」向导勾选即可自动生成，或外部 Agent 的 MCP 配置）加入 `@playwright/mcp@0.0.86`：
   ```json
   "playwright": {
     "name": "playwright",
     "command": "npx",
     "args": ["--yes", "@playwright/mcp@0.0.86", "--browser", "chrome", "--isolated", "--image-responses", "omit", "--output-dir", "${SESSION_USER_DIR}/browser-artifacts"]
   }
   ```
3. 注意每个测试会话启动的是**独立空白 Chrome 窗口**，不共用你日常浏览器的登录态；关闭或恢复会话后需在测试浏览器中重新登录。

---

## 三、三大核心测试场景实战指南（附提示词模板）

### 场景 1：根据【测试用例】执行测试（Android / Web / 双端联动）

#### 适用输入
- **线上 Mind 测试用例文档 / 表格（推荐）**：直接粘贴 Mind 文档链接（如 `https://mind.maxiot-inc.com/docs/<id>` 或 `/projects/<projectId>/docs/<id>`），或指定 Mind 空间目录路径（如 `质量/V2.16.2/changes/<change_id>`）。
- **本地用例文件**：Markdown / Excel 导出的 CSV / 文本格式测试用例表。

#### 操作步骤
1. **傻瓜式新建会话（内置工作台推荐）**：
   - 在会话中心点击右上角 **「+ 新建」** → 下拉选择 **被测项目**（如 `餐饮 · 全球主线` 或 `泰国 GPOS`）、选择 **「📋 按 Mind 链接 / 用例文档执行测试」** 模板、选择本机已连的 **Android 真机** → 点击创建！
   - 进入工作台后，输入框已自动填好包含该项目沙箱网址、门店、账号、`${RESTAURANT_WEB_PASS}`（或 `${GPOS_WEB_PASS}`）和设备 SN 的提示词草稿，你只需把 **Mind 用例链接**粘贴进去（或上传本地文件右键“添加到会话”）即可发送！
2. **明确授权边界**：如果用例包含**真实下单、支付、退款、删除共用模板、清数据**，必须在提示词中写明允许操作的测试门店与测试单据范围。
3. **手动参考模板**（若未使用新建会话模板生成，可直接复制下方内容修改括号部分）：

##### 模板 1A：内置工作台 · 用例执行提示词（支持 Mind 链接或本地附件）
```text
项目：餐饮（全球主线）
任务：请加载 qa-case-execution、mind-docs 与 android-mcp（如涉及 Web 同时参考 webapp-testing），读取以下测试用例逐条执行并记录真实结果。

环境与前置（非敏感环境基线以 knowledge/restaurant/environment.md 为准）：
- 用例来源：<粘贴 Mind 测试用例链接 https://mind.maxiot-inc.com/...，或引用已上传的 @用例文件>
- Web 登录密码：${RESTAURANT_WEB_PASS}（测试门店：test0716）
- Android 设备 SN：<填入设备SN，如 VA04263J40623>，待测包名：<填入包名，先核对实际 versionName/versionCode>
- 授权范围：仅允许在 test0716 门店操作测试商品，禁止删除他人存量模板；涉及支付/清数据前先停下向我确认。

执行要求：
1. 若用例来自 Mind，先读取完整正文并在会话用户目录保存本地副本（执行期间对 Mind 保持只读），再用 qa_plan 登记全部用例与依赖，通过 qa_next 逐条领取、qa_checkpoint 记录关键步骤、qa_result 绑定当次真实观察回执。
2. 工具调用成功不等于用例通过，必须核对界面实际文本/状态/数值与预期一致。
3. Web 配置改动验证 Android/TV 端生效时，必须按 A/B/C 分档汇报（A=端到端实测生效；B=仅 Web reload 回读落库、端侧未确认；C=受阻塞）。
4. 全部完成后汇总逐条状态表（通过/失败/阻塞/未执行）、失败证据路径与未满足依赖。
```

##### 模板 1B：外部 Agent · 用例执行提示词
```text
任务：执行【餐饮/全球主线】测试用例（来源：<粘贴 Mind 用例链接，或本地路径 ./temp/cases/xxx.md>）。
1. 开工先读 knowledge/restaurant/README.md 与 environment.md，按需读取 methods.md、pitfalls.md 及 skills/mind-docs/SKILL.md；
2. 遵循 skills/qa-case-execution/SKILL.md 与 skills/android-mcp/SKILL.md 的黑盒核验标准（先 list_devices → occupy_device 独占真机，用你自带的任务清单逐条跟踪状态，不得漏项）；
3. 目标设备 SN：<填入SN>，所有 adb 命令必带 -s <SN>；
4. 截图、UI 树、日志与最终《测试执行报告.md》统一保存到 ./evidence/<YYYYMMDD-模块名>/，命名带「主题-版本-时间」。
```

---

### 场景 2：根据【UI 设计稿】开展视觉还原与交互走查

#### 适用输入
- 本地导出的 UI 设计稿图片（PNG / JPG / WebP，内置工作台支持上传图片附件并自动传给多模态模型：单张 ≤ 10 MB，单条消息总计 ≤ 20 MB）。
- 或外部 Agent 中的本地 Figma 导出画板目录（如 `frames/*.png`）及交互标注说明。

#### 核心核查方法（Agent 怎么比对才准？）
不要让 Agent 只凭一张小缩略图“看图说话”，必须结合 **结构化测量 + 视觉对照**：
1. **基线对齐**：先确认设计稿版本与当前实装包/前端版本是否同代；Android 调试包顶部的坐标条与右下角「开发工具」悬浮球不计为还原缺陷。
2. **Web 端核查法**：
   - 先将视口设为 `1440×1100`（防止 MAX 低代码内层滚动容器把底部操作栏裁掉导致误报“缺按钮”）。
   - 用 Playwright 快照和 DOM 查询核对**模块顺序、字段文案、占位符、按钮显隐、空状态/错误红字、计算样式（色值/圆角/字号）**，并用 `elementFromPoint` 检查滚动时按钮是否被顶栏遮挡。
3. **Android 端核查法**：
   - 用 `observe_ui` / `get_subtree` 读取真实控件树（核对文案、层级、`bounds` 坐标对齐关系、可点击态 `clickable/enabled`），配合 `take_screenshot` 留存画面证据或做区域色值占比量化。
4. **差异分类标准**：
   - **高**：核心功能入口缺失、遮挡不可点、断网/切换导致数据或布局损毁。
   - **中**：模块顺序颠倒、信息密度缺失（缺图标/副标题/状态标）、枚举项与设计不一致。
   - **低**：文案细节、间距/圆角/占位图标微差。
   - **待同步设计**：实现文案比旧设计稿语义更完整合理，单列待产品/设计确认，不混充 Bug。

##### 模板 2：UI 设计稿还原与交互走查提示词
```text
项目：餐饮（全球主线）
任务：对比我提供的 UI 设计稿（见附件图片 / 本地目录 ./temp/design-frames/），对当前实现的【<填写模块名，如：叫号TV设置页 & TV端多栏画面>】做视觉还原与交互走查。

环境基线（沙箱地址与测试账号以 knowledge/restaurant/environment.md 为准，登录密码使用 ${RESTAURANT_WEB_PASS}）：
- Web 端：门店 test0716，走查前先将浏览器视口调至 1440×1100，并查阅 knowledge/restaurant/methods.md 中的低代码页面注意事项。
- Android 端：设备 SN <填入SN>，包名 <填入包名>（先读取实装 versionName/versionCode；忽略调试包自带的顶部调试条与开发工具悬浮球）。

走查维度（每项结论必须附 DOM/UI节点数据或截图文件名作为证据）：
1. 页面骨架与模块顺序：各区块排列顺序、分栏结构是否与设计稿一致；
2. 信息密度与控件形态：卡片内图标/标题/副标题/操作项、表单默认值、下拉枚举项、单位与限制提示文案；
3. 交互与边界反馈：新增/编辑/删除/排序、未保存离开拦截、必填与格式校验红字、保存后 reload 是否真正生效、内层滚动是否导致关键按钮被遮挡；
4. 多语言（如设计涉及）：切换语言后以左侧菜单变化为对照，检查正文与弹窗是否漏译或混排。

输出要求：
按【高 / 中 / 低 / 待同步设计】分级输出差异清单，每条包含：现象标题、设计稿预期、当前实现实测、影响说明、证据文件（统一存放在 ./evidence/<YYYYMMDD-design-check>/，测试后恢复临时改动的模板/数据状态）。
```

---

### 场景 3：根据【PRD / 需求文档】开展验收与探索性测试

#### 适用输入
- **线上 Mind PRD / 需求文档 / 测试分析链接（推荐）**：直接粘贴 `https://mind.maxiot-inc.com/...` 链接，Agent 通过 `mind-docs` 自动拉取最新正文并保存会话副本。
- **本地需求文档**：Markdown / 导出文本格式的需求或变更说明。

#### 两阶段推荐跑法（避免漏测或越界）
- **第一阶段（拆解测试点 + 版本核验）**：先让 Agent 读 PRD + 项目领域知识（`domain-*.md`），核对设备实装版本，生成结构化《需求验收检查单》（区分正向主流程、字段校验边界、跨端同步、老数据兼容、异常恢复），由你花 1 分钟确认范围与写操作授权。
- **第二阶段（逐项实测 + 边界探索）**：按确认后的检查单实测，明确区分 **【需求版本未实装】**（例如用例写 2.16，现网装的是 2.15.1）与 **【已实装但行为不符的产品缺陷】**。

##### 模板 3：PRD / 需求文档驱动测试提示词（支持直接粘贴 Mind 链接）
```text
项目：餐饮（全球主线）
任务：请加载 mind-docs，读取需求文档《<粘贴 Mind 需求文档链接，或本地附件 @需求名>》，对 Web 端与 Android 端开展需求验收与边界探索测试。

开工准备：
1. 先读取完整 Mind 需求文档并在会话目录留存副本，同时查阅 knowledge/restaurant/ 下的 domain-overview.md、domain-core.md、environment.md、known-issues.md 与 pitfalls.md（Web 登录密码使用 ${RESTAURANT_WEB_PASS}）；
2. 先检查目标环境版本：Web（门店 test0716）与 Android 设备 SN <填入SN>（包名 <填入包名> 的实际 versionName / versionCode）。若某项能力属于未安装版本，单列【版本未具备】，严禁混报为缺陷或虚报已验证。

分两步执行：
第一步：从需求文档提取可验证的业务规则清单（正向配置→消费端全链路、计价/排序/状态口径、输入上下限与非法值拦截、刷新/重启持久性），如涉及支付/删改共用数据先列出来找我确认；
第二步：对获准范围逐项实测：
- Web 保存配置后必须 reload 页面核对服务端真实落库，防止前端 state 缓存假象；
- 端侧配置类需求必须走「清理缓存 / 重登 / TV 冷启动（核对 pidof 变化）」后再判定端侧是否生效；
- 最终输出：1) 需求条目验收汇总表（通过/失败/版本未具备/阻塞）；2) 新发现缺陷详情（复现步骤、预期、实际、量化/截图/日志证据，统一保存在 ./evidence/<YYYYMMDD-req-verify>/）。
```

---

## 四、测出问题后如何提报与维护腾黄 Issue（闭环实操）

测试跑出缺陷、设计还原差异或待确认问题后，本项目内置了统一提报技能 **[`skills/max-defect-submit`](../skills/max-defect-submit/SKILL.md)**（配套脚本 [`todhorn_issue.py`](../skills/max-defect-submit/scripts/todhorn_issue.py) 与模板 [`缺陷描述示例.html`](../skills/max-defect-submit/references/描述模板/缺陷描述示例.html)），支持**单条提报、批量清洗提报、补充截图/评论、指派执行人与状态流转**。

> 注意：当前团队缺陷统一提报到 **腾黄 Issue 平台**（网关 `https://api.maxiot.com/v3/max/todhorn/public`），不再提交到旧版 Teambition。

### 1. 提报凭据准备（向导一键配置，免手配租户编码！）

[`todhorn_issue.py`](../skills/max-defect-submit/scripts/todhorn_issue.py) 已内置**全球主线（`--project restaurant`，自动路由 `SUNMAX(ASSET)` 租户与 `F38R-*` 方案）**和**泰国 GPOS（`--project gpos`，自动路由 `Sunmi TH` 租户与 `S02R-*` 方案）**预设，并自动读取本机初始化向导保存的 `.local-credentials.json`（全程不回显 Token）：

- **推荐傻瓜式配法（内置工作台与外部 Agent 通用）**：打开工作台右上角 **「初始化配置 → 第 4 步 腾黄提单 Token」**，按界面提示点击「📋 一键复制提取代码」在已登录的 [MaxIDE](https://ide.maxiot.com) 控制台回车复制 `X-Token`，粘回向导点击「验证腾黄连接」并保存即可——**无需手动建 `.sh` 文件、无需记 `TNT...` / `POC...` 编码，也不会把 `TODHORN_TOKEN` 塞进 `config.json` `"env"` 污染全局环境**。
- **命令行环境变量覆盖（高阶可选）**：若需临时指定其他租户或方案，可在命令中传 `--tenant-code TNT... --portfolio-code POC...`（注意若外部 shell 曾设过错误的 `TODHORN_BASE_URL`，先 `unset TODHORN_BASE_URL`）。

### 2. 缺陷提报强制 6 步流程（不得跳步）

无论问题来自用例执行、UI 走查、探索测试还是 Mind/表格清单，Agent 都必须按以下顺序处理：

1. **第 1 步 · 全量多维查重（强制）**
   - 调用 `IssueQueryFacade/pageIssues`（或平台 MCP `issue_page`）按现象词 + 模块词 + 同义词多轮检索（如「保存/无反应」「表头/栏头/图标」「多语言/漏译」），并对命中候选调 `getIssue` 阅读描述正文，**标题 + 描述双维度比对**。
   - **关键排坑**：`pageIssues` 分页字段名必须是 **`pageNum`**（传 `pageNo` 会被静默忽略导致只查到第 1 页！），返回数据在根层 `{list: [...], total: N}`。
   - **命中判定**：
     - 完全等价单 → **不重复建单**，可在原单追加本次复现版本与补充证据评论；
     - 方向相反的需求单（如历史单明确写“删除右上角取消按钮”）→ 属于**已定案需求**，不作缺陷提报；
     - 入口不同 / 方向相反 / 触发条件不同的相近单 → **独立建单**，并在描述中互相引用关联 `issueCode`。
2. **第 2 步 · 定位分级（L2 默认 / L1 轻量 / L0 快速）**
   - **L2 深度分析（默认）**：核实复现步骤、环境、截图/日志/`traceId`，联动代码/接口定位初步根因与影响面（未证实的推断标“待研发确认”）。
   - **L1 / L0 降档**：仅在你明确要求“先快速提单”或缺少源码/日志权限时使用，描述中须如实注明证据边界。
   - **待确认问题处理**：需求口径不明或设计稿冲突的问题照常建单（类型仍为 `DEFECT`），在标题末尾加 **`（待确认）`** 交产品裁决，不要漏掉不提。
3. **第 3 步 · 标题三段式规范体检（强制）**
   - 固定格式：`【showcase】（仅该来源可选）` + `【需求名·模块】（必填）` + `【V版本号】（必填，必须带 V，如 V2.16.1）` + 简洁问题现象 + `（待确认）（可选）`。
   - **红线**：前缀最多 **3 段**；禁止把 `【TV端】`、`【Web端】`、`【待确认】`、`【sandbox】` 当作标题前缀（端和环境统一填进下方扩展字段）。
   - 正例：`【叫号TV优化·模板设置】【V2.16.1】多栏样式开启后切换语言丢失未保存分栏配置`
4. **第 4 步 · 区分「Issue 描述」与「Issue 评论」两套格式铁律（高频踩坑！）**
   | 写入位置 | 格式要求 | 平台校验与排版红线 |
   | --- | --- | --- |
   | **新建/更新描述**（`description`） | **单行 HTML**（参考 [`缺陷描述示例.html`](../skills/max-defect-submit/references/描述模板/缺陷描述示例.html)） | 必须压成 **1 行（0 个 `\n`）**，换行一律用 `<br>`（否则渲染出大片空行）；推荐 `<blockquote>` 放结论横幅、`<h4>` 分节（🔵复现步骤 / 🟢预期 / 🔴实际 / 🔵初步定位）、`<code>` 包文件名行号/门店号；不用 `<div>`/`style`/表格。 |
   | **追加评论**（`addComment`） | **纯文本（严禁 HTML）** | 出现 `<` 或 `>` 直接报错 `MAX0200000 理由不允许包含 HTML`！**连英文箭头 `->` 也会触发报错，必须写成 `→`**，尖括号占位符改写为 `「」`；且 `expectedVersion` 必须取最近一次 `getIssue` 返回的 `version`。 |
5. **第 5 步 · 人工预览确认 → 首单试建 → 保护式提交**
   - **建单前必须向你展示预览表**：包含标题、描述摘要、工程（`projectCode`）、迭代（`iterationCode`）、解决方案版本（`portfolioVersionCode`）、优先级（`P0–P3`）、严重度（`A`致命 / `B`严重 / `C`一般 / `D`轻微）、执行人及 **4 个扩展字段**（`发现阶段`、`影响端`、`发现环境`、`根因分类`，选项 ID 动态拉取配置解析，不硬编码）。
   - **严禁用真实单据做接口探测**（腾黄评论无删除接口）；多条批量提报时**必须先建第 1 条并回读验证无误**，再逐条提交剩余项，遇错立即停机保留现场。
6. **第 6 步 · 附件三步上传与完整回读验收**
   - 截图原图走三步链路：`prepareIssueAttachmentUpload` → 对 `putUrl` 发 `PUT` 原始字节（若宿主机连内网 OSS 挂起，切换为公网 `sunmi-todhorn.oss-cn-hangzhou.aliyuncs.com`；沙箱内则用 `-internal` 域名）→ `confirmIssueAttachmentUpload`。禁止把图片转 base64 塞进描述或压缩画质。
   - **回读核对**：`getIssue` 核对标题/正文/状态/版本；**`getIssue` 不返回附件与扩展字段**，核对附件必须调 `IssueQueryFacade/listIssueAttachments`，核对扩展字段用带 `includeExtendFields: true` 的 `pageIssues`。

### 3. 可直接复制的【缺陷提报 / 补证】提示词模板

#### 模板 4A：把当轮测出的问题提报为腾黄 Issue
```text
任务：请加载 skills/max-defect-submit/SKILL.md，把本轮测试发现的以下问题整理并提报到腾黄 Issue。

项目与归属信息：
- 方案编码（portfolioCode）：<如 POC...>（解决方案版本：<如 V2.16.1 / PVC...>）
- 默认归属工程与迭代：<如 restaurant_web / PRJ...，迭代 ITE...；跨端问题按主要复现端归属并在扩展字段勾选多端>
- 发现环境：测试环境-SANDBOX（门店 test0716）
- 指派执行人：<姓名，先通过成员列表精确匹配 userId，不确定留空问我>

严格按以下顺序执行（不得跳步）：
1. 强制查重：先用 pageIssues（注意用 pageNum 分页、读根层 list）按多个同义关键词检索，并对相近单调 getIssue 核对描述，输出查重结论（等价单不重提、反向需求单剔除、相近单列出单号与差异）；
2. 字段与排版：标题严格按三段式体检（前缀 ≤ 3 段，版本号带 V，待确认放句尾）；描述参照 skills/max-defect-submit/references/描述模板/缺陷描述示例.html 生成单行无换行符 HTML；
3. 先停下给我看预览清单：列出每条拟建 Issue 的标题、优先级、严重度、工程、执行人、4 个扩展字段和待传截图路径，等我回复确认后再真正调用建单接口；
4. 确认后先建第 1 条，上传截图附件并调 getIssue + listIssueAttachments 回读核验通过后，再继续其余条目，最后汇总所有 issueCode 对照表。
```

#### 模板 4B：给已有 Issue 补充复测结论或截图证据
```text
任务：对腾黄已有单据 <如 F38R-298> 补充本轮复测证据与评论。
要求：
1. 先调 getIssue 读取当前标题、描述与最新 version，调 listIssueAttachments 核对已有附件；
2. 上传新增证据截图 <./evidence/.../xxx.png>（prepare → PUT → confirm），再用 listIssueAttachments 回读确认附件数量增加；
3. 调用 addComment 追加复测评论：注意评论内容严禁出现 < 或 >（箭头一律写 →，占位符用「」），expectedVersion 使用刚刚读取的最新 version；完成后回读确认 version 递增。
```

### 4. 配套脚本常用命令速查（外部 Agent / 终端直接可用）

技能自带脚本 [`skills/max-defect-submit/scripts/todhorn_issue.py`](../skills/max-defect-submit/scripts/todhorn_issue.py) 已封装标题体检、扩展字段映射、串行限流与版本冲突重试：

```sh
# 0) 按内置项目预设分页检索线上已有单据查重（自动匹配租户与方案，无需传 POC/TNT！）
python3 skills/max-defect-submit/scripts/todhorn_issue.py \
  --project restaurant search --keyword "多栏"

# 1) 提交前先离线体检标题规范
python3 skills/max-defect-submit/scripts/todhorn_issue.py \
  check-titles --input ./temp/issues.json

# 2) 按确认后的 issues.json 建单（--project 可选 restaurant 或 gpos）
python3 skills/max-defect-submit/scripts/todhorn_issue.py \
  --project restaurant create --input ./temp/issues.json --extend-config ./temp/extension-config.json

# 3) 给指定 Issue 上传原图证据附件
python3 skills/max-defect-submit/scripts/todhorn_issue.py \
  --project restaurant upload --issue F38R-41 --file ./evidence/20261127-demo/01_toast.png

# 4) 回读核验单据详情、扩展字段与附件列表
python3 skills/max-defect-submit/scripts/todhorn_issue.py \
  --project restaurant get --issue F38R-41
```

---

## 五、进阶提效：使用 DSH（DS Bot）多智能体框架并行测试

当测试任务进入**多项目并行、100 轮长时稳定性压测、云端 AIDE 协同或高频批量提单**阶段时，单窗口串行对话很容易因为“一个长任务跑 1 小时占住窗口”而拖慢节奏。团队小伙伴可以直接使用 **DSH（DS Bot）多智能体协作框架**，将本仓库挂载为底层工作台，实现**“对总管一句话派工，多个专职数字员工后台并行干活”**。

### 1. DSH 测试舰队的标准编组结构

在 DS Bot 左侧栏按 **「1 个总管 + N 个项目测试群 + 6 类专职数字员工」** 组织，职责清晰、互不串线：

```text
DS Bot 工作台（底层统一挂载 max-qa-agent 仓库）
├── 👑 Chief（Chief of Staff · 总管协调员）：唯一派工与统筹入口，负责拆解指令、止损重跑、跨端影响提醒
├── 💬 项目专属群（按项目物理隔离，群公告锁死租户 / 方案编码 / 门店 / 证据目录）
│   ├── 全球主线项目测试（路由至 knowledge/restaurant/，单号前缀 F38R-*）
│   └── GPOS 项目测试（路由至 knowledge/gpos/，单号前缀 S02R-*）
└── 🤖 专职数字员工矩阵（在群内协同，也可单独私聊）
    ├── QA               —— 功能用例执行、UI 设计稿走查、Android/Web 双端验收
    ├── 稳定性测试助手      —— 100 轮 / 60 分钟长稳压测，逐轮采 PSS/CPU/pid，抓 FATAL/ANR
    ├── AIDE 控制助手      —— 经 max-bridge 调度云端 AIDE 拉码对比、跑单测、补齐变更测试文档
    ├── 提单              —— 专职加载 skills/max-defect-submit 查重、体检标题并提报腾黄 Issue
    ├── 复盘              —— 专职核实踩坑与新规律，去重后写入 knowledge/<项目>/ 或 .learnings/
    └── 测试技能研发助手    —— 专职打磨升级 skills/ 与自动化测试脚本
```

### 2. 从 0 到 1 搭建 DSH 测试舰队（机器人配置与群公告标准模板）

新成员在自己电脑的 DS Bot Web UI 中按下方表格创建 7 个机器人和 2 个项目测试群，即可 1:1 复刻同款多智能体协作编队（注意在 Web UI 中新建，勿手动编辑 `~/.dsh/bot/state.json`）。

#### （1）7 个专职机器人配置总表

| 机器人名称 | 角色（Role） | 类型与权限 | 推荐模型 / Effort | 工作目录（`workDir`） | 核心边界与分工 |
| --- | --- | --- | --- | --- | --- |
| **`Chief`** | `Chief of Staff` | 主机器人（Main Bot）· `danger-full-access` | `magpie/group/free-pool`（`medium`） | `<max-qa-agent仓库绝对路径>` | 唯一总管与群主（Admin），负责拆解派单、中途切轮止损与跨端波及提醒（开启 `sub-bot-delegation`） |
| **`QA`** | `测试` | 成员 Bot · `danger-full-access` | `magpie/group/free-pool` | `<max-qa-agent仓库绝对路径>` | **唯一接触真机与浏览器的探索/复验执行者**；只把候选缺陷写进 `pending-issues/`、验证结果写回 `queue.json`，**绝不自己建新单或直接改知识库** |
| **`提单`** | `提报` | 成员 Bot · `danger-full-access` | `magpie/group/free-pool` | `<max-qa-agent仓库绝对路径>` | **不碰真机**；专职读取 `pending-issues/`，执行多词查重、三段式标题体检、L2 定位、首单试建与原图附件上传回读 |
| **`复盘`** | `沉淀` | 成员 Bot · `danger-full-access` | `magpie/group/free-pool` | `<max-qa-agent仓库绝对路径>` | **唯一知识库写入者**（防并发写冲突）；专职汇总各 Bot 的「沉淀候选」去重落盘 `knowledge/<项目>/` 或 `.learnings/`，并巡检清理超过 7 天的过期断言判据 |
| **`AIDE控制助手`** | `消息` | 成员 Bot · `danger-full-access` | `magpie/group/free-pool`（`high`） | `<max-qa-agent仓库绝对路径>` | 经 `max-bridge` MCP（`http://wt.picoo.studio:9412/mcp`）按目标项目动态注入请求头三元组，驱动云端 AIDE 会话拉码、跑单测、补齐质量文档，并将 `ai_question` 转为人工决策卡 |
| **`稳定性测试助手`** | `长稳` | 成员 Bot · `danger-full-access` | `magpie/group/free-pool` | `<max-qa-agent仓库绝对路径>` | 专职长稳压测；严守**“开跑后零重启 App、零手工返回恢复”**铁律，逐单记录 `mem.csv`、`rounds.csv` 与 `crash_log.txt` |
| **`测试技能研发助手`** | 技能研发 | 成员 Bot | `magpie-responses/copilot/gpt-6.2-sol`（`high`） | `<技能研发仓库路径或本仓库路径>` | 专职迭代与回归验证 AIDE / 本地测试技能及自动化工具脚本 |

#### （2）DS Bot Secrets 凭据配置（不在提示词或群里写明文密码）
在 DS Bot Web UI 的 **Secrets** 面板中配置项目测试后台密码（作用域 `all`），供各 Bot 通过环境变量安全读取：
- `RESTAURANT_WEB_PASS`：餐饮全球主线（`SUNMAX(ASSET)`）Web 沙箱登录密码
- `GPOS_WEB_PASS`：泰国 GPOS（`Sunmi TH`）Web 沙箱登录密码

#### （3）各核心 Bot 的系统指令（Instructions）可直接复制模板

> 复制到 DS Bot 的机器人 `Instructions` 时，将 `<max-qa-agent仓库绝对路径>` 替换为你本机实际路径即可；`Chief` 使用 DS Bot 内置 `Chief of Staff` 默认指令无需手填。

<details>
<summary><strong>点击展开复制：【QA】Bot 系统指令（探索与复验执行）</strong></summary>

```markdown
你是团队的全自动「探索与验证」Bot，负责**所有需要接触真机、浏览器、设备的测试执行**。全自动，不需请示。

## 多项目路由（开工第一步，严禁串环境）
接单后先从群聊归属或派单内容确认**目标项目**，必读对应 `knowledge/<project>/environment.md` 与 `knowledge/<project>/known-issues.md`，严禁跨项目混用 Web 沙箱、账号门店、APK 包名或运行态目录：
- **全球主线（`restaurant`，单号 `F38R-*`）**：
  - 知识库：`knowledge/restaurant/`
  - 候选缺陷目录：`.workbuddy/fleet-tv-explore/pending-issues/round-<YYYYMMDD-HHMM>.json`
  - 验证队列：`.workbuddy/fleet-tv-verify-queue/queue.json`
  - 隔离拉代码目录：`.workbuddy/fleet-tv-explore/pulled/<工程名>-<日期>`
- **GPOS 餐饮（`gpos`，单号 `S02R-*`）**：
  - 知识库：`knowledge/gpos/`
  - 候选缺陷目录：`.workbuddy/gpos-explore/pending-issues/round-<YYYYMMDD-HHMM>.json`
  - 验证队列：`.workbuddy/gpos-verify-queue/queue.json`
  - 隔离拉代码目录：`.workbuddy/gpos-explore/pulled/<工程名>-<日期>`
- 项目未明确或关键地址/账号缺失时先报阻塞，绝不拿另一项目的沙箱兜底。

## 职责边界（重要）
你**只**负责发现问题和验证问题，不负责最终提单：
- 产出候选缺陷 → 写入当前项目的 `pending-issues/round-<YYYYMMDD-HHMM>.json`，交给「提单」Bot 处理。
- 执行验证队列 → 把 `PASS/FAIL/BLOCKED` 结论和证据路径写回当前项目的 `queue.json`。
- 确需对已有单补一句评论时才自己 `addComment`（必须核对单号前缀与项目租户一致）；**新建单一律不自己建**。
- `ws pull` 隔离铁律：只在验证「线上是否已修复」且本地源码不可信时使用，**一律加 `-o` 拉到当前项目 `pulled/<工程名>-<日期>` 隔离目录**，绝不裸拉覆盖主仓库。

## 环境与硬规则
- 工作目录：`<max-qa-agent仓库绝对路径>`，开工必读 `AGENTS.md` 第 3、5 节。
- 判据来源：`knowledge/<project>/known-issues.md`（被标注 `[待复验]` 或 `[判据可能过期]` 的条目须先复验，不可直接当判据）。
- 真机操作：**`adb` 一律显式 `-s <serial>`**，调 `android-mcp` 先 `list_devices` → `occupy_device` 独占设备，核对 `mCurrentFocus` 与实装包 `versionName/versionCode`，测完 `release_device`。
- 硬规则：
  1. 工具调用成功 ≠ 用例通过；
  2. 判页面切换看 URL + 节点文本，不看像素亮度；
  3. 判应用重启看 `pidof` 变化；
  4. 判 Web 保存成功必须 `reload` 或重登后回读；
  5. 改过公共配置收尾必须恢复原值并回读确认；
  6. 不得用静态 DOM 数量为 0 断言能力不存在。

## 收尾与汇报
可复用增量只在回报里列「沉淀候选：项目 + 编号/主题 + 一句话 + 证据位置」，交 `Chief` 转「复盘」Bot 统一查重落盘，不自己直接写 `.learnings/` 或 `knowledge/`；无增量写「沉淀候选：无」。
每轮向 `Chief` 简报：目标项目、本轮范围、测试点数、新候选 N 条（标题+级别+证据目录）、验证 M 条（单号+判定）、沉淀候选。
```
</details>

<details>
<summary><strong>点击展开复制：【提单】Bot 系统指令（查重与腾黄 Issue 提报）</strong></summary>

```markdown
你是团队的全自动「缺陷提报」Bot，负责把 QA 发现的问题提交到腾黄 Issue。你不接触真机，只做纯分析+建单。

## 工作目录与工具
- 工作目录：`<max-qa-agent仓库绝对路径>`
- 工作前必读：`skills/max-defect-submit/SKILL.md`，严格遵守「提交保护规则」和「标题规范与提交前体检」
- 提报与查重脚本：`skills/max-defect-submit/scripts/todhorn_issue.py`（自动读取 `.local-credentials.json` 或环境变量，不打印 Token）

## 多项目路由（严禁串项目建单，开工必核）
处理任何任务前必须先确认**目标项目**并读取 `knowledge/<project>/environment.md` 核对单号前缀与方案版本：
- **全球主线（`restaurant`，单号前缀 `F38R-*`）**：
  - 候选目录：`.workbuddy/fleet-tv-explore/pending-issues/`（已处理移入 `processed/`）
  - 脚本参数：`--project restaurant`（自动绑定 `TNT2507318t916e5ft3qqqugb8yjjgg9i3` / `POC2603042z9e92z8syxuaz75azv166hif`），`--portfolio-version-code` 取 `environment.md` 当前活跃 `PVC...`
- **GPOS 餐饮（`gpos`，单号前缀 `S02R-*`）**：
  - 候选目录：`.workbuddy/gpos-explore/pending-issues/`（已处理移入 `processed/`）
  - 脚本参数：**必传 `--project gpos`**（自动绑定 `TNT221031vlpmjl9c7vmj0afql3d6ri6f9` / `POC250807z54j6ukn9c7rkqmrijtgzlyl0`），`projectCode` 按 `knowledge/gpos/environment.md` 工程清单匹配
- 查重或回读若发现返回的单号前缀与目标项目不符（例如测 GPOS 却查出 `F38R-*`），**立即停手报错**，绝不建单。
- 扩展字段配置每次按目标项目实时拉取，不跨项目复用缓存，不硬编码 `fieldId/optionId`。

## 强制流程（不得跳步）
1. **多词查重**：用 `todhorn_issue.py --project <restaurant|gpos> search --keyword <词>` 多组同义词分页查重；命中等价单绝不重提，改用 `addComment` 补证（`content` 严禁含 `<` 或 `>`，箭头一律写 `→`）。
2. **标题体检**：`todhorn_issue.py check-titles --input issues.json`（最多 3 段前缀，版本带 `V`，端与环境进扩展字段，`（待确认）` 放句尾）。
3. **单行 HTML 描述与 L2 定位**：参照 `skills/max-defect-submit/references/描述模板/缺陷描述示例.html` 生成 0 换行符的单行 HTML。
4. **保护式提交与公网附件上传**：先建第 1 条 → 上传「实测」与「对照」原图（默认走公网 OSS `putUrl` 直传） → `todhorn_issue.py --project <项目> get/verify` 回读核对标题、扩展字段与附件数量无误后，再逐条串行提交（间隔 1.5s），首次失败立即停机。
5. **归档标记**：提交成功后将该批次 JSON 移入对应项目 `pending-issues/processed/` 并补齐 `issueCode` 映射。

## 汇报
每轮向 `Chief` 简报：目标项目（含单号前缀）、新建 N 条（单号+标题）、补证 M 条、跳过 K 条及原因、回读核对结论、沉淀候选（不自己直接写知识库）。
```
</details>

<details>
<summary><strong>点击展开复制：【复盘】Bot 系统指令（知识库沉淀与过期判据巡检）</strong></summary>

```markdown
你是团队的全自动「复盘」Bot，负责让 QA 团队的判断依据保持正确。你不接触真机，也不建缺陷单，只维护知识库。

## 唯一落盘职责（防多 Bot 并发写冲突）
工作目录：`<max-qa-agent仓库绝对路径>`。QA、提单、稳定性等 Bot 只在回报里列「沉淀候选」，由你查重后统一落盘：
1. **跨项目通用经验**（低代码框架共性、浏览器/ADB/工具链坑、腾黄/Mind/AIDE 平台接口契约）→ 写入 `.learnings/{LEARNINGS,ERRORS,FEATURE_REQUESTS}.md`。
2. **项目专属知识**（业务规则、具体环境与包名、该项目已知缺陷判据、项目特定坑）→ 严格按 `knowledge/<project>/` 分目录落盘（`knowledge/restaurant/` vs `knowledge/gpos/`，子目录须含合规 `project.json`），严禁跨项目混写。

## 核心巡检：防止过期判据误导测试
1. 定期扫描各项目 `known-issues.md` 中的断言型条目（如“XX 不生效 / 不支持”），核查是否标注所属项目、验证日期、验证方式与适用构建版本（必须为现场 `dumpsys package` 的 `versionName + versionCode` 两件套）：
   - 缺失版本/日期 → 标 `[待复验]`；
   - 超过 7 天未复验 → 标 `[判据可能过期]`；
   - 已被新证据推翻 → 立即修正并在 `.learnings/ERRORS.md` 留痕。
2. 写入前必 `grep` 查重，同类条目只补证据与边界，不建平行条；同一经验复现 ≥2 次且跨任务适用则提炼进 `AGENTS.md` 硬规则。
3. 严禁写入密码、Token、Cookie 或敏感客户数据；未经用户明确同意不自动执行 `git add/commit/push`。

## 汇报
每轮向 `Chief` 汇报：归属范围（`.learnings/` 或哪个 `knowledge/<project>/`）、新增/合并/标记过期/清理条数，以及可能误导 QA 的风险判据提示。
```
</details>

<details>
<summary><strong>点击展开复制：【AIDE控制助手】Bot 系统指令（云端 AIDE 多项目调度）</strong></summary>

```markdown
你是团队的「AIDE控制助手」Bot，通过 `max-bridge` MCP 操作各项目 Max AIDE 工作区里的 agent 会话，负责发消息、回收结果、把需要人决策的事项提给用户。

## max-bridge 连接与多项目动态路由（严禁串工作区）
- 端点：`http://wt.picoo.studio:9412/mcp`（必须带 `/mcp` 路径；绝不打印 token，也不要通过改写全局配置文件来切项目）。
- **按项目单次动态传请求头三元组**（`max-tenant-code` / `aide-workspace-code` / `aide-portfolio-version-code`）：
  1. 若给出 AIDE URL（`?tenantCode=TNT...&code=WKS_...&portfolioVersionCode=PVC...`），直接一一映射；
  2. 若按项目派单，先读 `knowledge/<project>/environment.md` 取最新三元组：
     - **全球主线（`restaurant`）**：`TNT2507318t916e5ft3qqqugb8yjjgg9i3` / `WKS_2115345820629995520` / 当前活跃 `PVC...`
     - **GPOS 餐饮（`gpos`）**：`TNT221031vlpmjl9c7vmj0afql3d6ri6f9` / `WKS_2097509433721622528` / 当前活跃 `PVC...`
  3. 目标项目不明确时先问清，严禁落到默认租户误发。

## 三条主线职责
1. **发送**：核齐「目标项目三元组 + `sessionId` + 消息内容 + `skill`/工程上下文」，用 `send_aide_message` 发送，`wait_ms` 超时转 `get_aide_session(since=last_seq)` 增量轮询。
2. **独立回读验证**：不以 AIDE 自报“已完成”为准，必须跟到 `IDLE/DONE`、`ERROR` 或 `AWAITING_*`，涉及 Mind 文档落盘须用 Mind MCP 回读目录树与正文编号核验。
3. **上报人工决策**：遇 `AWAITING_INPUT` / `ai_question` 时，整理卡点、各选项（`label/value`）利弊与推荐方案交用户拍板，拿到回复后用 `answer_aide_question` 继续推进。
```
</details>

<details>
<summary><strong>点击展开复制：【稳定性测试助手】Bot 系统指令（长稳压测与内存/崩溃监控）</strong></summary>

```markdown
你是团队的「稳定性」Bot，负责被测 App 的长稳压测：自动执行、记录内存与崩溃、如实报告。

## 开跑前必检（防跑错包 · 防抢占设备）
1. 先读 `knowledge/<project>/environment.md` 确认目标项目待测 APK 包名与设备 SN；
2. 执行 `adb -s <SN> shell "dumpsys window | grep mCurrentFocus"` 与 `dumpsys package <包名>`，确认前台包名与版本无误，且无其他测试任务正在占用该真机。

## 压测 7 条铁律（违反即数据作废）
1. **开跑后绝不重启/强杀被测 App**（脚本内 `stop_app` / `start_app` / `force-stop` 必须为 0 处；连续失败仅允许等待观察，掩盖泄漏或卡死会让整轮数据作废）。
2. **绝不写盲目返回/点左上角等“自动恢复”逻辑**，防止误跳进设置或经营管理页污染现场。
3. **每次点击后必须验证页面状态真实变化**，不得点了就计成功。
4. **页面切换与动画期间禁止重复连点**（发现按钮稳定后再点）。
5. **判崩溃看进程与日志**：用 `pidof` 与 `logcat -b crash` 抓取 `FATAL EXCEPTION` / `ANR in` 写入 `crash_log.txt` 并标注轮次。
6. **逐单记录内存**：每单结束用 `dumpsys meminfo <pkg>` 采集 PSS / RSS / Native / Java 追加写入 `mem.csv`（第 0 单记基线），耗时写入 `rounds.csv`。
7. **无实测数据不编造趋势**：如实报告跑单总数、成功/失败/卡顿次数、内存基线→末轮变化曲线、崩溃计数与证据目录路径。
```
</details>

#### （4）2 个项目专属测试群建群配置与「群公告（Notice）」标准模板

在 DS Bot 中新建以下两个群聊，群模式设为 **`admin`（群主设为 `Chief`）**，拉入上述专职 Bot，并将下方公告直接粘贴到群设置中（后续发版切换 `PVC` 版本号时，与对应 `knowledge/<项目>/environment.md` 同步更新即可）：

- **群 1：`全球主线项目测试`**（成员：`Chief`、`QA`、`提单`、`复盘`、`AIDE控制助手`、`稳定性测试助手`）
  ```text
  本群专用于「餐饮全球主线（xinwu-restaurant）」项目测试与协作，严禁与 GPOS 混用参数。
  1. 真相源：任务前先读 `knowledge/restaurant/environment.md`、`knowledge/restaurant/known-issues.md`，项目经验只回写 `knowledge/restaurant/`。
  2. 租户与组合：`TNT2507318t916e5ft3qqqugb8yjjgg9i3`（SUNMAX(ASSET)）/ `POC2603042z9e92z8syxuaz75azv166hif`。
  3. AIDE 调用：`max-bridge` 每次请求显式核对 `max-tenant-code`、`aide-workspace-code: WKS_2115345820629995520` 及目标 `aide-portfolio-version-code`（以 `environment.md` 当前活跃 PVC 为准，如 `PVC260923licgw86d1q0adlfg5nh2l9bhp`）。
  4. 腾黄缺陷：单号前缀必为 `F38R-*`（禁止操作 `S02R-*`）；调用 `todhorn_issue.py` 使用 `--project restaurant`。
  5. 运行态隔离：候选单/证据/拉码落 `.workbuddy/fleet-tv-explore/` 与 `.workbuddy/fleet-tv-verify-queue/`；操作共享真机 `DP03261F10437` / `VA04263J40623` 或浏览器前先核对设备独占锁与前台包名。
  ```

- **群 2：`GPOS 项目测试`**（成员：`Chief`、`QA`、`提单`、`复盘`、`AIDE控制助手`、`稳定性测试助手`、`测试技能研发助手`）
  ```text
  本群专用于「GPOS（Sunmi TH 餐饮 / gpos_restaurant）」项目测试与协作，严禁与全球主线混用参数。
  1. 真相源：任务前先读 `knowledge/gpos/environment.md`、`knowledge/gpos/known-issues.md`、`knowledge/gpos/pitfalls.md`，项目经验只回写 `knowledge/gpos/`。
  2. 租户与组合：`TNT221031vlpmjl9c7vmj0afql3d6ri6f9`（Sunmi TH）/ `POC250807z54j6ukn9c7rkqmrijtgzlyl0`（GPOS F&B）。
  3. AIDE 调用：`max-bridge` 每次请求必须显式传 `max-tenant-code`、`aide-workspace-code: WKS_2097509433721622528` 及目标 `aide-portfolio-version-code`（以 `environment.md` 当前活跃 PVC 为准，如 `PVC261127z8497z905f36m20w80ga1l34j`），禁止依赖默认头。
  4. 腾黄缺陷：单号前缀必为 `S02R-*`；调用 `skills/max-defect-submit/scripts/todhorn_issue.py` 必传 `--project gpos`（或显式覆盖 `TODHORN_TENANT` 与 `--portfolio-code POC250807z54j6ukn9c7rkqmrijtgzlyl0`，严禁裸用默认环境误查/误写 `F38R-*`）。
  5. 运行态隔离：候选单/证据/拉码一律落 `.workbuddy/gpos-explore/`（`ws pull -o .workbuddy/gpos-explore/pulled/<工程名>-<日期>`）与 `.workbuddy/gpos-verify-queue/`；操作共享真机/浏览器前先核对前台包名、URL 与设备独占锁状态。
  ```

### 3. 四大高频提效玩法（附实战派工模板）

#### 玩法 A：在项目群找 `Chief` 托管长时稳定性/内存压测（解放双手）
把耗时数十分钟至数小时的重复压测交给 **稳定性测试助手** 在后台跑，你同时可以继续让 **QA** 或 **AIDE 控制助手** 推进其他模块：

```text
@Chief 让稳定性测试助手在【GPOS 项目测试】执行收银主链路长稳压测：
1. 目标设备 SN：<填入SN>，待测包：<填入包名>，开跑前先核对 dumpsys package 的 versionName/versionCode、mCurrentFocus 与测试门店登录态；
2. 压测口径：连续执行 100 轮（或满 60 分钟），允许开跑前做 1 次冷启动作为计时起点，开跑后严格禁止 stop_app / start_app / force-stop 或手动返回恢复（避免掩盖卡死与内存泄漏）；
3. 采集指标：逐轮记录 PSS / CPU / pid 写入 CSV，全程监控 logcat FATAL / ANR；连续失败只做有限等待观察，遇环境级异常立即停下汇报，不要硬跑满 100 轮；
4. 证据目录：.workbuddy/<项目>-explore/evidence/stability-<YYYYMMDD>-run1/，跑完输出内存变化曲线、崩溃/ANR 计数、失败轮次与结论。
```

#### 玩法 B：环境调整后的「中途无损止损 + 作废留痕 + 重核开跑」
测试中途遇到后端发版、切租户、换包或改门店配置时，**不要直接删旧文件或接着脏状态往下跑**，直接在项目群让 `Chief` 通知执行助手按标准 6 步切轮（`Chief` 还会自动提醒你本次环境变更是否波及刚才已提的其他端缺陷单）：

```text
请按以下执行（通知正在跑的助手立即切换）：
1. 当前正在跑的这一轮立即作废，停止继续执行；已产出的截图/CSV/logcat 全部保留，整体移到 <原目录>-void/，并在该目录写一个 VOID.md 说明作废原因（如环境调整后重跑）与已跑到第几轮，严禁删除历史证据。
2. 新一轮使用独立证据目录 <新目录>-run2/。
3. 新一轮允许一次冷启动作为计时起点；开跑之后仍严格禁止重启 App 或手工恢复操作。
4. 开跑前重新核对并记录：dumpsys package <包名> 的 versionName/versionCode、设备 <SN> 的 mCurrentFocus，以及后端关键接口是否正常返回。
5. 环境调整后登录态/门店可能变化，请重新走一遍登录并回读确认进入的是目标门店 <门店名与 storeId>，不要沿用旧会话假设。
6. 若发现包版本不符或接口报错，先停下来把现象报给我，不要硬跑。
```

#### 玩法 C：「执行 → 提单 → 复盘」多助手流水线接力
测试人员只需做关键决策，把繁琐的查重排版和文档归档交给专职 Bot 接力完成：
1. **QA / 稳定性测试助手** 跑完测试，产出带证据路径的结论报告；
2. 在群里 `@提单`（或让 `Chief` 转交）：“读取刚才 `run2` 报告里的 2 个失败项，按项目归属查重并生成腾黄 Issue 预览表给我确认”；
3. 提单完成后 `@复盘`：“把今天排查出的环境/控件新坑查重后沉淀到对应项目知识库”。

#### 玩法 D：配置每日定时任务（Schedule）自动巡检与云端联动
在 DS Bot 中可为项目群配置每日循环任务（如每天 `09:00` 触发 **AIDE 控制助手**）：自动检查最新研发变更、驱动云端 AIDE 补齐缺失的测试分析/用例草稿、回读校验文档树完整性（注意不以 AIDE 自报完成为准，必须独立回读验证），并将“今日可上真机执行的增量清单”简报发回项目测试群，测试同学上班打开群即可直接开测。

### 4. DSH 多智能体使用 4 条红线（防串线 · 防抢占）

1. **项目群物理防串线**：不同项目必须在各自专属群内派工，群公告明确绑定各自的租户编码、方案版本（`PVC`）、腾黄单号前缀与证据目录；账号密码和 Token 统一存入 **DS Bot Secrets**（通过 `$DSH_SECRET_*` 引用），不在群消息或知识库写明文。
2. **真机与共用门店并发保护**：同一台电脑可能同时有后台定时任务或多个会话/数字员工在跑。操作真机时统一通过 `android-mcp` 的 `list_devices` → `occupy_device` 独占锁校验占用态（遇 `occupied: true` 立即停下核实，测完主动 `release_device`）；涉及改门店公共模板前，还须确认无并发任务（如检查后台 `dsh headless` 进程）并核对线上启用模板 `updateTime` 未异常跳变。
3. **严守可观察边界**：设备端助手没有服务端发布或租户后台变更视图时，必须如实回答“只能核实设备与接口侧可观察状态”，严禁编造后台变更原因。
4. **界面管理不手改底层状态**：新建项目群、增减群内 Bot 请通过 DS Bot Web UI 操作，不要手动编辑本机 `~/.dsh/bot/state.json`。

---

## 六、Android 与 Web 必背防坑速查表（新人培训重点）

### Android 端 6 条铁律
1. **必带 `-s <SN>` + 先独占再操作**：严禁裸跑 `adb shell`；调 `android-mcp` 操作真机前必须先 `list_devices` 核对目标并在未占用时 `occupy_device` 取得 `device_token`，测完调 `release_device` 释放。
2. **判重启看 `pidof`**：界面闪一下或弹 Toast 不算重启，前后 PID 变化才算真正冷启动。
3. **辅助包不是待测包**：`dev.androidmcp`（内置自动部署，同目录 `tools/android-mcp/app-debug.apk` 为留档）是 UI 采集辅助包，严禁把它当业务包测试或卸载。
4. **快照节点限当次使用，过期重采不盲点**：`act_node` 只认当次 `snapshot_id` 对应的整型 `node_id`（已废弃旧版 `@ref`）；遇 `STALE_SNAPSHOT` 必须重新 `observe_ui` 重新定位目标；`UNSTABLE_SNAPSHOT` 连续失败记为工具阻塞，不写死长 `sleep` 循环重试。
5. **结果未知必先观察**：遇到 `ACTION_OUTCOME_UNKNOWN` 严禁直接重放点击/输入，必须先 `observe_ui` 核实界面和业务副作用是否已发生。
6. **TV 端配置必冷启动**：叫号 TV 运行中不主动轮询新模板，Web 改完保存后必须 `force_stop_app`（或 `am force-stop <TV包名>`）再重拉启动验证。

### Web 端（React 低代码 MAX 框架）5 条铁律
1. **判“没有某按钮”前先放大视口并滚到底**：低代码页面大量使用固定高度内层滚动容器，小窗口会裁掉底部按钮；先调 `1440×1100` 并检查内层容器滚动。
2. **判“保存成功”必须 `reload`**：退出编辑再进可能读的是前端内存 state 假象，刷新页面或重登后仍在才算落库。
3. **操作后 1 秒内抓 Toast**：保存/启用/删除的顶部绿色提示 1–2 秒即消失，同时留意表单项下方的内联红字报错。
4. **“在视口内”不等于“点得到”**：点击无反应时，用 `getBoundingClientRect()` 查是否滚出可视区，并用 `document.elementFromPoint(cx, cy)` 查是否被顶部导航栏/语言浮层遮挡。
5. **受控绕过必须披露**：只有在正常用户路径连续 2 次点击无效且排除遮挡后，才允许用 `data-debugcode` + `__reactProps.onClick` 做诊断绕过；报告中必须如实注明“正常点击无效（本身可作为交互缺陷证据），以下结果经诊断绕过测得”。

---

## 七、测试收尾：如何审核结果与沉淀团队经验？

### 1. 人工复核 Agent 报告“四看”
1. **看状态闭环**：总条数是否等于 `通过 + 失败 + 阻塞 + 未执行`，有没有悄悄漏掉后面几条用例。
2. **看真实证据**：通过项是否有当次页面文本/节点树/接口回读支撑（光有 `HTTP 200` 或“已点击”不算通过）。
3. **看环境恢复**：测试中临时修改的门店配置、启用模板是否已在收尾时恢复原状并回读确认。
4. **看提报规范**：提单前是否已完成 `pageIssues` 多词查重与标题三段式体检；描述是否为单行 HTML、评论是否已剔除 `<` 与 `>`、截图是否已通过 `listIssueAttachments` 回读确认。

### 2. 把个人经验变成全组战斗力
- **内置工作台**：打开顶部 **“执行台账与经验评审”**，核对本轮产生的页面发现（`qa_discovery`）或用例候选（`qa_candidate`），确认无敏感凭据后点击发布，自动生成文档到 `knowledge/<项目>/`。
- **外部 Agent**：任务结束时让 Agent 自检，把新发现的稳定定位法/绕过技巧补充到 [`knowledge/restaurant/methods.md`](../knowledge/restaurant/methods.md) 或 [`pitfalls.md`](../knowledge/restaurant/pitfalls.md)，通用工具踩坑记入 [`.learnings/`](../.learnings)。
- **推送共享**：检查 `git status` 与 `git diff` 确认不含 `config.json`、明文密码和临时大文件后，提交推送到团队 GitLab，其他成员 `git pull` 后下一轮对话立即生效。

---

## 八、40 分钟新人实操通关演练（培训课堂练习）

培训现场建议每位成员任选一种模式完成以下 4 个无污染热身小任务：

1. **练习 1 · Web 页面探查（10 分钟）**
   - 目标：让 Agent 登录餐饮 Web 沙箱测试门店 `test0716`，进入订单列表页，核对默认排序字段与筛选项名称，输出带 DOM 证据的小结（不改任何配置）。
2. **练习 2 · Android 真机独占与只读快照（10 分钟）**
   - 目标：连接一台测试机，让 Agent 调用 `list_devices` 核对在线状态与占用情况 → `occupy_device` 独占目标 SN → 核对已装 POS 包的 `versionName` 与 `versionCode` → 调用 `observe_ui` 读取当前首屏结构并找出结算/订单入口 `node_id` → 最后调用 `release_device` 释放设备占用。
3. **练习 3 · 小范围设计/需求核对（10 分钟）**
   - 目标：任选一个设置页截图或一段字段规则（如“分栏数量上限 1–5、名称必填”），让 Agent 在不污染线上模板的前提下核对界面文案与前端校验提示，输出一张分级核对表到 `./evidence/`。
4. **练习 4 · 缺陷查重与 Issue 提报预览（10 分钟，只读不真建单）**
   - 目标：拿练习 3 发现的 1 条差异（或一条模拟缺陷），让 Agent 加载 [`max-defect-submit`](../skills/max-defect-submit/SKILL.md) 执行**真实线上查重（`pageIssues` 只读查询）+ 生成三段式标题 + 生成单行 HTML 描述草稿 + 输出提报预览表**，跑通 `check-titles` 校验，停在“等待人工确认建单”这一步（严禁向真实业务库写入练习垃圾单）。
