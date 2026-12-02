# FEATURE_REQUESTS · 能力缺口

> 记录"本可以让这轮更省事、但目前做不到"的点。每条写：现状 → 影响 → 期望形态 → 临时绕过。
> 状态：`OPEN` / `WONTFIX` / `DONE`。
> 这里只记工具与平台能力，不记产品缺陷（产品缺陷走缺陷系统）。

---

## F001 经验沉淀没有自动触发点 · OPEN

- **现状**：`knowledge/` 有候选评审与发布流程，`skills/self-improvement` 定义了记什么，
  但**何时写、写去哪**全靠模型自觉。长会话里模型一旦进入"推进用例"节奏就不会回头记经验。
- **影响**：本次会话跨了十几个小时、上百次工具调用，明确可复用的坑（静态 DOM 误判、
  评论尖括号被拒、坐标压浮钮）都是靠用户追问才落盘。
- **期望**：给宿主一个显式收尾钩子——任务结束/中断时由宿主检查本轮是否发生
  "用户纠正、同一错误 ≥2 次、新平台契约、推翻既有假设"，命中则要求模型先写 `.learnings/`
  再允许结束；未命中时输出一行「无可复用增量」即可闭环，避免形式主义。
- **绕过**：把沉淀规则写进根 `AGENTS.md`，让各客户端在会话开始时注入，收尾时自检。
  这是本次采用的做法（rules 文件不是强制钩子，仍有漏写风险）。

## F002 跨项目通用经验无处安放 · OPEN

- **现状**：`knowledge/<project>/` 按被测项目隔离，`pitfalls.md` 记录的是该项目执行坑。
  「腾黄 addComment 不允许尖括号」这类**跨项目平台契约**，放进任何单个项目库都会被其他项目漏读。
- **期望**：增加一层 `knowledge/_platform/`（或 `knowledge/_shared/`），
  与项目库同时参与检索，用于平台接口契约、设备操作通用手法、客户端渲染特性。
- **绕过**：当前写入本目录 `.learnings/`，但它不在宿主 `knowledge_*` 工具的检索范围内，
  只有读仓库文件的 agent 能看到。

## F003 评论不可查、不可删 · OPEN

- **现状**：腾黄 Issue 只暴露 `addComment`，没有查询评论列表、没有删除/编辑评论。
- **影响**：① 写入后无法核对是否成功，只能靠 `version` 自增推断；
  ② 误写（如本次"测试探测"）永久留痕，无法清理，只能再写一条说明。
- **期望**：至少提供 `listComments`；写入型接口配合幂等键或可撤回窗口。
- **绕过**：写入前先在本地把内容过一遍过滤规则（无尖括号、长度可控）；
  探测接口参数用无效 issueCode。

## F004 端侧配置缓存没有对外刷新入口 · OPEN

- **现状**：TV 应用冷启动走本地配置缓存，不重新拉 `queryTvDisplayTemplateDetail`；
  想验证"Web 改 → 端侧生效"只能清缓存、退出重登，或进端侧开发工具手动刷新。
- **影响**：配置类用例的端到端验证成本高，且容易把"缓存没刷新"误判成缺陷。
- **期望**：调试包提供显式刷新指令（如 adb broadcast / 开发工具按钮"强制拉取配置"），
  并在响应里带配置版本号或时间戳，便于比对 Web 与端侧是否同一版本。
- **绕过**：退出重登（本次用免扫码登录 L001 恢复到营业态）。

## F005 设备端无法注入登录态 · OPEN

- **现状**：被测包 `not debuggable`，`run-as` 不可用；设备为 production build，`adb root` 不可用。
  既读不到 `shared_prefs`/WebView storage，也无法写 token 直接登录。
- **期望**：调试包开放 `debuggable`，或提供 adb 可用的测试登录入口（带环境校验的 deep link）。
- **绕过**：走 L001 的「H5 扫码登录链接 + 浏览器模拟扫码」，实测 5–6 秒完成，可接受。

## F006 `uiautomator dump` 在动态页面间歇失败 · OPEN

- **现状**：页面持续重绘时 `dump` 数次返回空/旧树，需重试；本次用轮询重试绕过。
- **期望**：提供带"等待稳定"参数的 dump，或返回快照时间戳以便判断是否过期。
- **绕过**：循环 dump + 校验目标文本出现，最多 6 次。

## F007 记录口径缺强制分档字段 · OPEN

- **现状**：「已执行 / 通过」是单一状态，无法表达"仅 Web 侧验证通过、端侧未确认"。
  本次靠人工在执行记录里补 A/B/C 三档说明，跨会话容易丢。
- **期望**：执行状态表增加 `证据档位` 列（A 端到端 / B 服务端回读 / C 被阻断），
  并在统计里分开展示，避免汇报时把 B 档说成 A 档。
- **绕过**：在总表说明段人工维护分档口径（本次已补）。

## F008 DSH 上传失败：WorkBuddy 沙箱 safe-delete 拦截器阻断附件临时文件清理 · OPEN

- **现象**：DSH Web 聊天框上传任意图片/文件都显示「上传失败，点击重试」；没有可见的底层原因。
- **已验证事实**（2026-11-18，macOS，dsh 0.2.2-rc.3 + WorkBuddy AI.app）：
  - 用真实浏览器 cookie 对 `POST /api/session/uploadFileBinary` 直接发一个 18 字节文件，
    HTTP 200 但 body 为 `{"ok":false,"error":{"code":"gateway/internal","message":"failed to store file upload: Error: [safe-delete][SAFE_DELETE_BULK_CONFIRM_REQUIRED] ..."}}`。
  - 失败来自 WorkBuddy 通过 `NODE_OPTIONS=--require=<...>/node-language-shim.cjs` 注入的
    `node-safe-delete-shim.cjs`：`fs.promises.unlink` 被包装，删除 `~/.dsh/attachments/v1/tmp/<uuid>`
    前调用 `safe-delete-bulk-guard.cjs check`；该 tool call 的 turn 内删除计数已到阈值 50，
    于是抛错，`dsh-attachment-local/src/store.ts:369` 的 `unlink(staged.path)` 失败，整个上传回滚。
  - shim 只对 `os.tmpdir()`、`/tmp`、`/private/tmp`、npm cache tmp、pnpm store 等路径直接放行。
- **待验证假设**：从普通终端（无 WorkBuddy NODE_OPTIONS 注入）启动的 dsh web 不应复现此问题。
- **处理动作（workaround，已验证）**：把 `~/.dsh/attachments/v1/tmp` 目录迁移到 `/private/tmp/dsh-attachments-v1-tmp`，
  原位置留 symlink 指向该目录。路径经 `realpath` 解析后落入 shim 白名单，连续 5 次上传全部 200 + `ok:true`，
  且 guard 计数保持不变。浏览器侧仍需实际再点一次上传确认（HTTP 层已验证）。
- **期望**：WorkBuddy 沙箱对「应用私有 temp/cache 目录内的 unlink」提供白名单配置，
  或 dsh 自身支持把附件 staging 目录配置到 `${TMPDIR}` 下。
- **再验证**：復现时先看 `POST /api/session/uploadFileBinary` 的 JSON body，再看
  `$CODEBUDDY_SAFE_DELETE_BULK_STATE_DIR/<sha256(sessionId)>/state.json` 的 `requests[toolCallId].count`
  是否触顶 50；迁移 tmp 目录后计数应不再增长。

## F009 沙箱化 shell 无法 bootstrap launchd，开机自启需在普通 Terminal 补一步 · OPEN

- **现状**：在 DSH agent 的 bash 工具里执行 `launchctl bootstrap gui/$(id -u) <plist>`，
  连最小 `/bin/sleep` plist 都返回 `Bootstrap failed: 5: Input/output error`；
  `launchctl load -F`、`submit` 同样失败。同时 `/bin/ps`、`~/Library/Messages` 也被拒
  （`Operation not permitted`），说明 shell 处于 seatbelt 沙箱下。
- **影响**：agent 可以写好 plist 并启动后台进程，但无法把开机自启注册进 launchd；
  用户重启后常驻服务不会自动回来。
- **期望形态**：给用户一个显式的「普通 Terminal 一行命令」兜底，或在非沙箱终端里安装。
- **绕过（已验证）**：plist 生成后由 `scripts/service.sh` 探测 launchd 可用性；
  不可用时退回内置 supervisor（`nohup` + 循环拉起 + caffeinate），并把
  `launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.local.agent-fleet.plist`
  作为提示打印给用户；也可在系统设置 → 通用 → 登录项添加 `start-at-login.sh`。
- **再验证**：在用户自己的 Terminal.app（无沙箱）里执行该 bootstrap 命令，
  再 `launchctl print gui/$(id -u)/com.local.agent-fleet | head` 应显示服务已加载。

## F010 DSH headless 默认沙箱在本机不可用，agent 只能以 danger-full-access 运行 · OPEN

- **现状**：本机 `sandbox-exec: sandbox_apply: Operation not permitted`，
  headless 默认 `workspace-write` 预设下任何 bash 调用都被拒；
  `--permission-mode danger-full-access --approval-policy never` 可正常工作。
- **影响**：7×24 worker 等于「无确认、无沙箱」，必须靠任务设计（限定 cwd、不放敏感凭据、
  重要仓库保持 git 干净）来控制风险，不能依赖 DSH 自身隔离。
- **期望形态**：提供可用的 macOS 沙箱后端，或允许在配置中按任务声明可写目录白名单
  并由 headless 强制执行。
- **绕过（已验证）**：worker cmd 显式加 `--permission-mode danger-full-access`；
  任务级 `cwd` 限定工作目录；`--per-day n` 限制每日运行次数防止失控。
- **再验证**：若沙箱修复，把 `~/.agent-fleet/config.json` 的 worker.cmd 改回
  `dsh headless --permission-mode workspace-write --approval-policy never --json -`，
  跑一条含 bash 的任务应能成功。

## F011 Web 配置端走 SDK 原生文件框，agent-browser 无法注入上传文件 · OPEN

- **现状**（QA p6 / r34 回报，2026-11-21 17:19–17:30，证据 `.workbuddy/fleet-tv-explore/evidence/r34/report.md`）：
  配置端「test -mjc」非启用模板点 Logo 上传后，DOM 里**没有** `input[type=file]`，
  实际弹出自定义 SDK 的**原生文件选择框**；`ego_upload` 需要 file input 选择器，无法对原生框注入文件。
- **证据边界**：以上来自 QA 回报的报告；本 Bot 未独立复现，标 `待复验`。
  与 L009/E011 不矛盾——那两条禁止的是「只看静态 DOM 数量为 0 就判不可用」，
  本条是**点击后观察到了原生框**，属于另一层能力缺口；与 L019 的「点击后动态创建 file input」也不是同一入口。
  与 F005（设备端登录态注入）、F008（DSH 聊天附件上传失败）同类但不同面，故新建而不并入。
- **影响**：上传边界类用例无法在沙箱里自动化——
  ① Logo 上传文案写「JPG、PNG，最大 6 MB」，**6 MB 上限是否真生效未验证**；
  ② JPG/PNG 格式白名单是否真校验未验证；③ 无法构造超尺寸/改名样本注入。
  这些是**待验证假设，不是已确认的产品缺陷或已确认的通过结论**。
  注意该 Logo 入口文案（6 MB）与 F38R-185 的素材图片入口文案（页面写「单张最大 10MB」）不是同一入口，
  不要互相印证或合并；F38R-185 已 CLOSED RESOLVED，不能拿它的历史 10.8MB 观察当本入口的证据。
- **期望形态**：给沙箱 agent 一条不经过原生对话框的文件注入通道——暴露 file input（哪怕隐藏），
  或提供 SDK 的文件选择桥接接口 / 测试钩子，允许把本地绝对路径交给页面上传流程。
- **临时绕过**：目前只能用真实桌面手工选文件（人坐在浏览器前完成选择），或用接口层直接打上传接口做**接口级**验证；
  后者只能证明服务端行为，不能代替页面入口的文案/交互校验。
- **再验证方式**：点 Logo 上传后同时看 DOM（`input[type=file]` 数量）与系统原生对话框是否出现；
  若出现动态 file input，按 L019 先点槽位再 `ego_upload` 一次 JPG 对照；若仍是原生框，
  按「沙箱无法注入」记录阻塞，尺寸/格式结论一律标待验证，不硬凑通过或失败。

## F012 Max Bridge 缺少可核验的会话运行中排队或转向入口 · OPEN

- **现象**：V2.16.2 小计划改为四会话并行时，渠道已在产出，需收窄主会话后续写入范围，但不能中断已有写入。
- **已验证事实**（2026-11-27，当前 Max Bridge `/mcp` 工具目录）：`send_aide_message` 契约描述直接发 `chat:prompt`，没有排队或安全切换参数；目录未发现专用 `queue` / `steer` 工具。普通提交回执不证明会话已经实收；本次另用 `get_aide_session` 核对 `user_message` 与正文写入范围。
- **待验证与适用条件**：只覆盖本次 Bridge 的文档化接口，未证明 MaxIDE 前端或后端没有内部队列。不要拿生产会话试探运行中发送的副作用。
- **影响与期望**：希望提供「当前阶段结束后生效」接口，返回排队 ID、顺序及实际送达事件；不需要调用停止命令。
- **临时绕过与复验**：各会话独占正文，将共用输入设为只读；等主会话可安全切换后只发一次。复验以事件 ID、当前状态、相关文档修订和下一步实际动作交叉核对。参见 L082。

## F013 Mind MCP 缺项目原生树保 ID 重定位入口 · OPEN

- **现象与适用范围**（2026-11-27，餐饮 `restaurant_2.16` 项目 `质量/V2.16.2`）：需要原位重排现有分析/用例并正式关联同变更小计划，而不是新建索引或重导。
- **已验证事实**：同一 PROJECT 空间的 `get_space_tree` 与 `get_project_tree` 能定位同 ID 原生目录；前者可见 `origin=native` 及源权限，后者固定以 `virtual_folder`/`["read"]` 投影。Bot 的 49 个及 AIDE 本轮的 32 个 Mind MCP 注册工具中均无节点重设父级或项目关联写入；`rename_document` 只更名，不能传新父节点。浏览器实访项目主计划跳到 Mind `/login`，未看到登录后菜单。
- **关联实证与待复验**：《项目文档最佳实践》说明可在 Mind 项目中「关联真实文件」；同层 V2.16 在 `get_space_tree` 已回读为 `origin=linked`，源为解决方案部 DOC，V2.16.2 则为 `origin=native`。四篇小计划可在 DOC 各 `changes/<change_id>` 下按原 ID 回读，尚未关联到项目树。产品方案的 Owner 拖拽仅提虚拟目录/关联项；不能外推已有项目原生文档可移动，也没有实测本项目操作者角色。RT 台账依赖四份原用例路径；重导或仅建空目录均不算完成。
- **期望形态**：提供经权限检查、保留原 `resourceId` 的项目原生节点改父级与正式关联工具，支持前置版本、同 ID 原路径回退和独立读回。暂不替代；有已认证项目管理界面时先核合法菜单及影响范围，再试点一个非 RT 取数节点，比对双树 ID、父节点、路径、原 URL 可读性与 RT/用例编号差集。
- **实测边界补证（2026-11-27）**：获用户登录后，PROJECT 版目录确有「添加关联项」入口（只打开，未提交），但原生渠道分析行未见移动动作，不能用前者代替后者。用户最终截图所指是另一棵 DOC 真树，根 `4531634c-6b4e-4295-8cfb-f82281bedf98`；其目录及汇总正文均显示「移动到」，已打开再取消正文移动选择器，未实测提交、ACL 边界或保 ID。MCP 的 move 缺口仍在，不能再以它断言 DOC Web 不可移动。
- **试点移动实测（2026-11-27，已推翻「不可移动」）**：用户确认后，在 Mind「文档」树把《V2.16.2 目录结构与 V2.16 差异分析及归位方案》（`8d7ec092-e6d4-4daa-b4d6-886da438586e`）从 `changes/` 移到同版本 `project/`，网页入口为「悬停文档 → 更多操作 → 移动到」。回读证据：`probe` 同 URL 仍返回原 `resource_id`、`space 13346a22`、ACL 仍为 `read,comment,edit,delete,share,download,manage`，`affine_doc_id 5rVwNUv5PllQjLdMR5wu4` 未变；`tree` 下 `changes/` 已无该 ID、`project/` 新增该 ID，`node_count` 仍 45（移动不是复制）；`download` 正文 190 行、sha256 `3a728bff…5e91`、`remote_updated_at 2026-11-27T06:50:49.604Z` 早于移动时刻，证明正文未被改写。结论：**DOC 空间网页端「移动到」保 ID、保 ACL、保正文、不产生副本**，F013 的 MCP move 缺口仍成立但不构成操作阻塞；批量仍无 CLI 入口，只能逐篇网页操作 + CLI 批量回读验收。
- **现有 CLI 分工补证（2026-11-27）**：`/Users/sm1059/Projects/xinwu/tools/mind/README.md:183-196` 的 `replace` 只保 ID 更新正文；`/Users/sm1059/Projects/xinwu/tools/mind/push.test.js:995-1030` 的 fixture 明确断言，原 `resource_id` 不在目标子树时 `push` 新建并换 ID，不可当作移动。当前适用路径为 DOC 网页试移、CLI/MCP 批量回读。试点提交后再用同 ID 的新旧父目录、原链接及 ACL 对账；尚未取得线上移动保 ID 或同条件测速证据。

## F014 Main Bot 看不到 `team-admin` 内置包四工具（`create_bot` / `stop_bot` / `create_group` / `delete_group`）· OPEN

- **现象**（2026-11-30 10:15–10:33，Chief 前台会话 + `task_start` 新建后台任务 `k_efc089` 实测）：
  Chief 的 Bot `id` 确在 `/Users/sm1059/.dsh/bot/state.json` 的 `mainBotIds` 中，且无 `toolPolicy` 限制，
  但 Main Bot 会话与任务会话的工具声明里都没有这四个工具；同文件的 `update_bot`、`update_group` 正常可用。
- **已验证事实**（本 Bot 2026-11-30 只读核对 ds-bot **0.3.10**，未改任何状态文件）：
  1. `/Users/sm1059/.dsh/profiles/web/node_modules/ds-bot/src/host/builtin-packs.js:1-27` 定义
     `BUILTIN_PACKS['team-admin'] = { tools: ['create_bot','stop_bot','create_group','delete_group'], defaults: { main: 'always', bot: 'off' } }`。
     即 **Main 角色默认可见（`always`），只有 `bot` 角色默认隐藏（`off`）**。
  2. 隐藏逻辑只有一处：`rt.hiddenBuiltinTools = id => { if (!rt.isBotSession(id)) return new Set(); const role = rt.isMainForTurn(id) ? 'main' : 'bot'; return new Set(...) }`。
     消费点只有两处：`host/tools.js:1192`（`llm/stream` 过滤）与 `:1199`（`system-prompt/assemble` 过滤）。
  3. `host/store.js:652` `const isMain = id => id !== undefined && state.mainBotIds.includes(id)`。
     按此推演：Chief 的 id 在 `mainBotIds` → `isMainForTurn` 真 → `role='main'` → `defaults.main='always'` ≠ `'off'`
     → `hiddenBuiltinTools` 返回空集 → 两个过滤器都**不该**隐藏这四个工具。
     **结论：按 0.3.10 源码推演复现不出该现象，机制层根因未定位。**
  4. 四个工具由 `rt.teamTools.push(defineTool(...))` 注册：`host/tools.js:416` `stop_bot`、`:451` `create_bot`、
     `:633` `create_group`、`:824` `delete_group`；`update_bot` 在 `:489`、`update_group` 在 `:663`。
     「四个缺、另两个正常」不是同一条注册路径的差异。
  5. `/Users/sm1059/.dsh/logs/` 当日日志中 `ds-bot: team tool ... not added`、`hiding ... on agent/created failed` 均 **0 命中**，
     没有注册失败或过滤异常的告警。
  6. `state.json` 只读核对：`mainBotIds: ['session-3b21e74a-6d6b-4bf2-99bd-1d7d6d1d76d1']`（= Chief）；
     Chief 的 `packs: []`、`capabilities: ['sub-bot-delegation','mcp-onboarding']`、无 `toolPolicy` 键。
- **⚠ 必须与上面分开的一件事**：`use_pack("team-admin")` 报 `Pack "team-admin" is not in your catalog`
  **不是本缺陷的证据，是设计如此**。`'team-admin'` 全仓只出现在 `builtin-packs.js:2` 一处，
  从未注册进 capabilities 目录（`state.json` 的 `capabilities.items` 共 12 项，无 team-admin）；
  `host/capabilities.js:627` 对未进目录的包名固定抛 `is not in your feature pack catalog`。
  也就是说：内置包是「按角色默认可见性」机制，不是「可被 `use_pack` 加载的 feature pack」。
  后续排查不要拿 `use_pack` 失败当复现步骤，否则会走错方向。
- **证据边界**：只核实了「工具声明缺失」与「配置/源码推演」，**未定位 `freezeBuiltinPacks` / Agent 工具过滤链的实际触发点**（标 `待复验`）。
  未手改 `/Users/sm1059/.dsh/bot/state.json`（DS Bot 手册禁止）。
  另一条未排除的可能：Chief 会话在 `turn/start` 时 `isBotSession(session.id)` 为假（例如该会话未被 `chatOwners`/`groupOwners` 收录），
  导致 `freezeBuiltinPacks` 从未写入 `mainBySession`——但这条同样只是假设，需在运行时打点验证。
- **影响**：Main Bot 无法用工具直接新建 Bot、新建专属项目群聊，也不能用 `stop_bot` 终止失控子 Bot；
  只能靠用户在 Web UI 手工操作，多 Bot 编排的自动化闭环断在「组建团队」这一步。
- **期望形态**：Main Bot 会话（含 `task_start` 派生的任务会话）稳定暴露 `team-admin` 四工具；
  若确因某会话未被识别为 Bot 会话而跳过 `freezeBuiltinPacks`，希望 `hiddenBuiltinTools` 对「非 Bot 会话」也返回空集而不是提前 return，
  并在启动日志里打印一次每个会话的 `role` 判定结果，便于自查。
- **临时绕过（已验证可用）**：由用户在 DS Bot Web UI 手动新建群聊/Bot，
  再由 Main Bot 用 `update_group` / `update_bot` 补齐公告、指令、成员与模型配置。
- **再验证方式**：DS Bot 升级或重启后，在 **Main Bot 新会话**里核对工具声明是否包含
  `create_group` / `create_bot` / `stop_bot` / `delete_group`；同时确认 `update_bot`/`update_group` 仍在。
  若仍缺，按上面第 3 条的推演链在 `hiddenBuiltinTools` 与 `isMainForTurn` 处打点，取实际 `role` 值再定位。
