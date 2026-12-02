# ERRORS · 踩过的错误与正确替代

> 每条只回答三件事：当时错在哪、正确做法是什么、怎么确认这次对了。
> 平台接口类错误直接给出可复制的替代动作；方法论类错误给出复核清单。

---

## E001 腾黄 `addComment` 传入含尖括号的内容 → 被拒

- **错误**：评论正文里写了 `tv_display -> index`、`<字段>` 等，接口返回
  `success=false, code=MAX0200000, msg=理由不允许包含 HTML`。
- **原因**：该字段做 HTML 过滤，任何 `<` 或 `>` 都会被判定为标签。**箭头 `->` 也含 `>`**。
- **正确做法**：正文只用纯文本；箭头换 `→`，泛型/占位符换「」或去掉尖括号。
  引号、花括号、反引号不受影响（`{"x-token":""}` 可正常通过）。
- **确认**：重发后 `success=true`。
- **适用**：腾黄 `IssueCommandFacade/addComment`；同源的 issue 标题/描述亦可能同规则。

## E002 `addComment` 返回 `MAX0200000` 但没提示版本冲突

- **现象**：`addComment` 失败，`msg` 只有一个"理由…"或空，实际是 `expectedVersion` 与当前 `version` 不一致。
- **正确做法**：失败时先 `IssueQueryFacade/getIssue` 重新取 `version`，用新值重发；
  不要沿用会话早期缓存的 version。同一单被他人（或自己的上一步）改过都会跳号。
- **确认**：`getIssue` 返回的 `version` 自增（本次 3 → 4）。

## E003 以为 `getIssue` 能读到附件

- **错误**：建单后调 `getIssue` 找 `attachments` 字段校验截图是否挂上，字段不存在，误以为上传失败。
- **正确做法**：`getIssue` 只返回 `creationChannel/creator/creatorName/description/executorId/gmtCreate/gmtModified/issueCategory/issueCode/issueType/iterationCode/portfolioCode/portfolioVersionCode/portfolioVersionName/priority/projectCode/severity/stage/status/tenantCode/title/version`。
  附件必须用 `IssueQueryFacade/listIssueAttachments`，返回 `fileName/fileSize/downloadUrl`。
- **确认**：本次用 `listIssueAttachments` 核到 5 个附件、大小一致。

## E004 用真实缺陷单「探测」接口参数名

- **错误**：为确认 `addComment` 的参数结构，向一张真实缺陷单写入了一条"测试探测"评论。
  确认参数后想在平台删除，发现**没有删除接口**，探测评论永久留在单上。
- **正确做法**：探测接口用无效 `issueCode`（预期报参数错而非业务错），或先读官方 schema/已有调用记录。
  绝不在真实单据上做写入型探测。
- **代价**：污染了一条对外缺陷单的评论流，且不可回滚。这是本次最该记住的一条。

## E005 附件上传只调 confirm，不先 prepare + PUT

- **正确顺序**（三步缺一不可）：
  1. `IssueCommandFacade/prepareIssueAttachmentUpload` → 传 `issueCode/portfolioCode/fileName/fileSize`，拿 `putUrl/objectKey/contentType`；
  2. 对 `putUrl` 发 HTTP `PUT`，body 为文件原始字节（`Content-Type` 用返回的 contentType），需 200/201/204；
  3. `IssueCommandFacade/confirmIssueAttachmentUpload` → 传 `objectKey/fileName/fileSize`。
- **确认**：`listIssueAttachments` 能看到该文件且 `fileSize` 与本地一致。

## E006 多设备环境下 `adb` 不带 `-s`

- **现象**：`uiautomator dump` 出来的节点是另一台设备（V3 手持）的界面，与 TV 对不上，白排查一轮。
- **正确做法**：先 `adb devices -l`，之后所有命令显式 `-s DP03261F10437`。
- **确认**：`pidof`/`dumpsys` 结果与预期包名一致。

## E007 `agent-browser fill @ref` 报 Unknown ref

- **原因**：快照刷新后 ref 与当前 DOM 不同步；低代码页面重渲染频繁。
- **正确做法**：改用 `eval` 直接按选择器/文本定位并派发事件；
  React 受控输入用原生 setter + `__reactProps.onChange`：
  ```js
  const set = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set;
  set.call(el, 'value');
  const k = Object.keys(el).find(x => x.startsWith('__reactProps'));
  el[k].onChange && el[k].onChange({ target: el, currentTarget: el });
  ```
- **确认**：`el.value` 与页面回显一致。

## E008 `eval` 传多行脚本或 base64 被 shell 转义破坏

- **现象**：`agent-browser eval "..."` 里含换行、引号、`${}`、base64 时，shell 会先展开/截断，脚本报语法错。
- **正确做法**：`agent-browser eval --stdin <<'JS' ... JS`（heredoc 加引号，禁用变量展开）；
  base64 这类大字符串用 Python `base64.b64encode` 生成后原样粘贴，不要手写拼接。

## E009 用像素亮度/截图比对判断页面是否切换

- **错误**：以为登录页白底、营业页深底，亮度能区分；实测 146.5 vs 144.1，差异像素占比 0%。
- **正确做法**：`uiautomator dump` 后读节点文本，或 `agent-browser get url` + `innerText`。
- **适用补充**：截图**文件大小**（59KB vs 573KB）可作为异常信号，仅用于发现"可能变了"，不能定论。

## E010 只看「再次进入页面」就判定保存生效

- **错误**：多栏配置保存后，退出编辑再进入仍显示 2 栏，据此判 P0 已修复。
- **实情**：那是 React 本地 state 缓存；reload 走服务端后 `columns = []`，缺陷仍在。
- **正确做法**：保存类结论一律 reload 或重登再读，确认值来自接口响应体，而不是内存/缓存。

## E011 用静态 DOM 数量断言「功能不可用」并挂起一批用例

- **错误**：`document.querySelectorAll('input[type=file]').length === 0` → 判定媒体上传无法自动化，
  把 U30–U38 一批用例记为阻塞。
- **实情**：input 在点击上传时动态创建，hook `HTMLInputElement.prototype.click` + `DataTransfer` 注入
  `File` 后链路完全可用，实际发出了 `upload/files`、`uploadTvDisplayMaterial` 请求。
- **正确做法**：判"不可用"前先试一次真实点击并观察 DOM/网络变化；再查动态创建、iframe、shadowRoot、原生桥。
- **成本**：误判导致一轮进度谎报（阻塞数虚高 8 个用例）。

## E012 点 X 时坐标落在「开发工具」浮钮上

- **现象**：TV 营业画面右下角 X 容器 bounds `[1720,808,1920,1008]`，其右上方叠着「开发工具」浮钮
  `[1814,864,1920,970]`；直接点容器中心 (1820,908) 命中的是浮钮。
- **正确做法**：点 X 本体左侧 `1798,915`；或先用 `uiautomator dump` 读出两个节点 bounds，算不重叠区域。
- **通用规则**：有浮动调试按钮的端侧页面，点击坐标必须避开其 bounds，不能取容器几何中心。

## E013 跨工具调用采样「处理中/失败」瞬时状态 → 连续两次误判

- **错误**：用 `ego_click` 触发上传、再用下一次 `ego_cli` 采样，看到新图立刻出现，
  判定 U27 前端"乐观更新、无处理中态"，并准备提 P1 缺陷。
- **实情**：注入的 8000–10000ms 延迟在**两次工具调用之间的真实间隔里已经跑完**
  （实测间隔可达 10 分钟），采样时上传早已成功，看到的"即时出现"是正常结果。
  同源错误导致 U25 判成"失败完全无提示"——实际有红色错误文案
  `TV_DISPLAY_SERVICE_EMPTY_RESPONSE`，只存活约 2.2 秒，跨调用必然错过。
- **正确做法**：凡断言「处理中」「失败提示」「loading」「toast」这类**秒级瞬时状态**，
  必须把「触发动作 + 连续采样」放进**同一次工具调用**内完成；采样间隔 300–600ms。
- **确认**：单调用内连续采样后，U27 得到 `素材处理中` / `素材处理中，预览继续使用旧素材`，
  列表在 T+0.66s~T+7.07s 保持原图，T+9.5s 才出现新图 → U27 步骤1 实为通过。
- **成本**：两次结论方向性反转，若已提单即为误报缺陷。

## E014 端侧取证前没确认「前台是哪个包」，差点测到旧版本

- **现象**：2026-11-17 17:02 对 D3 PRO `DP03261F10437` 做叫号屏端到端。`dumpsys activity` 显示前台
  是 `com.sunmidebug.PRJ260304e3yj3gmeareln7fdabyuh7die`，而一直以为在测的 2.16 包是
  `com.sunmidebug.PRJ2603043169leitsts0hulwsp37hf9pj`。两个包同时装着：
  前者 versionCode **79427563**（11-10 装，旧），后者 **79489968**（11-17 15:03 装，正确）。
  **前台默认是旧包**，旧包屏上是「叫号取餐」操作端，不是叫号屏展示画面。
- **已验证事实**：`pm list packages` 两个包都在；`dumpsys package` 版本/安装时间如上；
  `pidof` 两个包各有独立进程。此前记忆里只记了"最新包 79489968"，不知道旧包仍在且抢前台。
- **待验证假设**：旧包是上次别的分支留下的，容器按最近使用决定前台。
- **风险**：若直接用当时的前台画面取证，会把旧版本表现写进 2.16 结论，属于最严重那类误判。
- **处理动作**：`am start -n <正确包>/com.sunmi.max.app.container.MaxSingletonActivity` 切前台，
  确认 `topResumedActivity` + `pidof` 后再取证；本记录所有端侧证据均来自 79489968。
- **再验证方式**：任何端侧取证前，先 `dumpsys activity activities | grep topResumedActivity`
  与 `dumpsys package <pkg> | grep versionCode` 对齐，并把包名+versionCode+构建号写进记录。
- **升级建议**：并入 AGENTS.md 硬规则第 1 条（多设备必带 -s）旁，补一条「端侧取证先对包名+版本」。

## E015 把「端侧不重拉配置」当结论，实际冷启动会拉

- **现象**：状态总表长期记着「新包冷启动走本地配置缓存、不再调用 `queryTvDisplayTemplateDetail`，
  所以 Web 改 + TV 重启不一定刷新端画面」，并据此把大量配置项停在 B 档（仅落库），
  也用它解释过"改主题色后 logcat 抓不到 detail"。
- **已验证事实**（2026-11-17 17:1x）：`am force-stop` + `am start` 冷启动后，logcat 中
  `queryTvDisplayTemplateDetail` 出现 **6 次**、`queryTvDisplayTemplateList` 8 次；
  且 Web 改单图素材并保存后，重启即上屏（洋红占比 96.8%），删图保存重启即退回 0%。
  **配置改动确实会随冷启动生效**，"端侧不拉"不成立。
- **待验证假设**：原结论那一轮可能用的是**未 force-stop 的温启动**，或当时登录态失效导致请求未发出；
  两种情况都需复验区分，尚未证实。
- **处理动作**：总表第 8 行就地标注"已推翻"，并写明复验前不得再用该理由；
  端到端证据另立 `执行记录-端到端A档-单图模式媒体上屏-20261117.md`。
- **再验证方式**：分别做「force-stop 冷启动」与「仅切前后台温启动」两组，比对 detail 调用次数与画面是否刷新。
- **教训**：**把"某个接口没被调用"当成长期结论前，必须锁死启动方式与登录态**；
  单次 logcat 未见 ≠ 该路径不调用。

## E016 · 差点把已存在的缺陷当新问题提报（媒体左右位置）

- **现象**：基于「配置显示媒体区域位置=左侧、端侧渲染在右侧」准备建单，查重后发现存量 `F38R-150` 已覆盖，仅需补证。
- **根因**：只凭本轮观测就认定「新发现」，未先跑查重矩阵；且当时默认「契约缺字段」的旧描述仍准确，实际 `displayPosition` 已落库。
- **已验证事实**：`displayPosition="left"` 出现在 TV 端 `queryTvDisplayTemplateDetail` 返回体（模板 `tv-mwiw2b8k-0x3zms`）；端侧媒体仍渲染在右 `[1348,108]-[1888,976]`。
- **待验证假设**：`displayPosition` 是否也可能表示「媒体在自身框内的对齐」——本次素材接近满框，无法区分。判别：改「右侧」后冷启动看媒体栏是否搬移。
- **处理动作**：改为向 F38R-150 追加证据，并把排查方向由「契约缺字段」修正为「端侧未读取该字段」。
- **再验证方式**：任何「配置不生效」类结论，提报前先 `pageIssues` 按「位置/左右/生效/保存」多轮检索。

## E017 · 把「点击落在可视区外」误判成「点击无响应」

- **现象**：点击「3:4」比例选项后状态未变，一度怀疑是交互缺陷（选项不可点）。
- **根因**：页面 `window.innerHeight=774`，而该选项 label 的 y 坐标为 **776**，已在可视区之外；`document.elementFromPoint(cx,cy)` 返回 `null`，点击实际落空。
- **已验证事实**：改用 `input[type=radio].click()` 后选中态立即变化，说明控件本身正常。
- **待验证假设**：无。
- **处理动作**：坐标点击前先用 `elementFromPoint` 验证目标命中；返回 null 说明坐标在视口外，应先 `scrollIntoView` 再取坐标。
- **再验证方式**：任何坐标点击前加一次 `elementFromPoint` 命中检查。

## E018 · 误判「叫号无法在真机触发」——忽略了同机双包

- **现象**：把 U43/U46/U47/U48 判为「阻塞-需触发叫号」，转而排查接口/构造订单，绕了一大圈。用户提醒「叫号可以真机触发」后，查工作区 `knowledge/restaurant/environment.md` 才发现：**台式 POS 与 TV 是同一台 SUNMI D3 PRO（DP03261F10437）上的两个不同包**——POS 为 `PRJ260304e3yj3gmeareln7fdabyuh7die`，TV 为 `PRJ2603043169leitsts0hulwsp37hf9pj`。
- **根因**：设备台账知识没有在工作前读取；看到 TV 占前台就推断「没有收银入口」，没意识到切包即可。
- **已验证事实**：切到 POS 包后直接落在「叫号取餐」页，输入取餐号后「叫号」按钮 enabled，点击后 logcat 出现 `VoiceManager/play text=请101到取餐口取餐` + `callOrderCollect.mjs`，叫号成功。
- **处理动作**：4 条用例重新定性（2 条不通过、1 条通过、1 条不通过），向 F38R-133 补真机证据。
- **再验证方式**：判定某端「无法操作」前，先读 `knowledge/restaurant/environment.md` 的设备-包名映射，确认是否同机多包。

## E024 · 长文本工具输出偶发插入乱码片段

- **现象**：用 write/bash heredoc 写长 JS/Python 脚本时，输出中偶发出现非预期片段（如 `if(!e instr)`、`side < 4000 terms`、`await sleep(msBroad)`），导致 SyntaxError。
- **已验证事实**：同一次会话内多次发生；短表达式（<30 行）未复现；`node --check` / `python3 -c ast.parse` 可在执行前拦截。
- **处理动作**：①长脚本写完先跑语法检查再执行；②浏览器内逻辑尽量用短内联表达式分步执行；③发现语法错先定位乱码，不要以为是业务代码写错。
- **再验证方式**：连续写 5 个长文件看是否复现。

## E019 · 替用户「验证链路」时在真实缺陷系统建了测试单

- **现象**：用户让我配置「每小时探索测试 + 自动提 issue」。我为确认提报通道可用，
  直接对腾黄 Issue 提交了 了过去评论/宝箱的 `【TEST】...请忽略` 单（F38R-259、F38R-260、F38R-261），
  其中 260 是用脚本建的、261 是写在 submit-issues.sh 里的冒烟用例顺带建的。这 3 张单留在方案下，
  会污染缺陷统计/看板，也让用户替我的验证动作买单。
- **根因**：把「链路可用性验证」等同于「真实创建一个正式单据」，没有先想**零副作用**的验证方式。
- **已验证事实**：
  - 只读接口足以验证大部分链路：`IssueQueryFacade/pageIssues`（带 `request`+`context.tenantCode`）返回 success、total=256；
  - `IssueQueryFacade/listIssueAttachments` 可验附件通道；
  - 写接口的**参数校验**也能证明鉴权可达、路径正确（故意缺参，收到「xxx 不能为空」而不是 401/404）；
  - 一旦建单，脚本里没有删除接口（`deleteIssue` 返回 `MAX0200006 未找到服务`），只能用
    `IssueCommandFacade/closeIssue` + `{expectedVersion, closeResult: RESOLVED}` 关闭，**单据仍在列表和统计里**。
- **处理动作**：F38R-259/260/261 已全部 closeIssue 关闭；把这次教训写进技能的"冒烟"口径。
- **再验证方式**：任何「我要验证提报通道」的念头出现时，先自问「能不能只调到校验层就停」；
  不能停才建单，并在标题写清 `【TEST】` 且第一时间关闭，最后在回复里主动告知用户该单编号。
- **适用条件**：任何会对外产生可见记录（工单/评论/消息/PR）的集成验证。

## E020 · 自动轮报告把"基线主色"写成与实际截图不符

- **现象**：TV 端到端一致性轮（20261118-074115）判 A 档，报告称基线媒体区主色"洋红 (206,28,148)"；
  但 agent 介入前 06:48 的独立截图与本轮 revert 图的主色都是**深色空态 (48,0,0)**。
  正向 0%→96.97%、反向 →0% 的**驱动关系结论本身成立**，被推翻的是"基线是什么"的描述。
- **根因**：探针以像素占比为判据时，基线只截了 TV 图、没有同时抄 Web 端配置原值；
  "洋红"疑似来自更早会话的历史素材记忆而非本轮观察——用记忆补现场，正是 AGENTS.md 禁止的写法。
- **已验证事实**：`/tmp/tv-current.png`(06:48) 与 `revert_screencap.png` 同区域采样一致（深色），
  差异率对比中 97.5% 像素不同是相对旧基线图，说明两图确实分属不同状态；恢复动作结果与 revert 图吻合。
- **待验证假设**：模板原值（多图/单图、素材清单）是否 100% 复原——需下一轮进 Web 编辑页回读确认。
- **处理动作**：prompt 已硬性加入「基线必须双端留证：TV 截图 + Web 配置原值文字清单」，
  缺一即本轮作废；疑点写入 state.json legacy_check 供下轮复核。
- **再验证方式**：下轮 p2/p3 探针开工前先回读模板素材列表，与本轮 report 对账。

## E021 · 腾黄平台对 PROCESSED 缺陷调用 reopenIssue 报「状态不允许」

- **现象**：对处于 `PROCESSED`（已处理）状态的缺陷（如 F38R-190）通过 API `IssueCommandFacade/reopenIssue` 尝试流转为重开时，平台返回 `RuntimeError: IssueCommandFacade/reopenIssue: 当前缺陷问题状态不允许该操作`。
- **原因**：腾黄平台的缺陷工作流状态机限制，`reopenIssue` 仅适用于已关闭（`CLOSED`）单据的重新激活；对于开发标记已处理（`PROCESSED`）的单据，尚未经过测试验证关闭，无法直接 reopen，或者平台不支持将 PROCESSED 直接退回为 PENDING/REOPEN。
- **应对规则**：
  1. 遇到复验 FAIL 的 PROCESSED 单据，不强行调用 `reopenIssue`。
  2. 按照稳妥流程，在 Issue 上调用 `addComment` 详细留存复验失败证据与代码/运行态对比，并保留 PROCESSED 状态，转由测试负责人/研发人工裁决流转。
  3. `verify-helper.py transit` 对 FAIL 路径需捕获该平台限制，或提示转人工裁决。
- **验证记录**：2026-11-18，F38R-190 复验 FAIL，addComment 成功写入，transit 调用 reopenIssue 触发该平台错误。

## E022 · 弹窗遮罩下继续操作，ego_js 连续超时 + 误判「页面卡死」

- **现象**：在「叫号TV设置」模板编辑页验证时，`ego_js` 连续 3 次 120s 超时，看着像页面挂了；
  实际是页面上还开着「添加播报语言」弹窗（React Modal + 遮罩），脚本执行被它挂住。
- **已验证事实**（2026-11-18 sandbox test0716）：
  - 超时发生时 `ego_page_info`（走 CDP）与 `ego_screenshot` 仍正常返回 → CDP 通道没坏；
  - 遮罩存在时，坐标点击 `保存模版/底部保存` 打在弹窗背后，业务动作**未真正执行**
    （`window.__cap` 里只有页面自身轮询请求，0 条保存请求）；
  - 用坐标点击弹窗「取消」关掉后，`ego_js` 立即恢复。
- **处理动作**：`ego_js` 超时不要在同一个表达式上重试；先 `ego_screenshot` 看是否有 Modal/遮罩，
  有就先用坐标点掉或按 Esc，再重新取快照。判定“页面卡死”前必须有截图证据。
- **再验证方式**：超时后截图若含 `max-components-modal`/半透明遮罩即为遮挡，不是页面崩溃。

## E023 · 在 ego_script 的 page.evaluate 模板串里裸写 Node 侧变量

- **现象**：`ego_script` 中先 `const p = await page.evaluate(...)`，再在第二个
  `page.evaluate(\`... return {p, ...}\`)` 里直接写 `p`，报 `ReferenceError: p is not defined`，
  本轮连续复现 5 次，浪费多轮。
- **已验证事实**（2026-11-18）：
  - `page.evaluate` 的参数是纯字符串，在**浏览器上下文**求值；Node 侧 `const p` 不在作用域内；
  - 字符串插值 `${...}` 在 Node 侧展开，但必须显式写 `${JSON.stringify(p)}` 或 `p.x`；
  - 直接写 `{p}` 会被原样发到浏览器，因未定义而报错。
- **处理动作**：要么把结果 `console.log` 出来拼到外层 JSON，要么在 evaluate 串里用
  `${JSON.stringify(value)}` 显式插值；不要在 evaluate 模板串中裸写 Node 变量名。
- **再验证方式**：脚本报 `ReferenceError: xxx is not defined` 且 xxx 正是 Node 侧变量时即命中。

## E025 · 把「启动器缺 PATH」当成环境失效根因，实际是残留进程没走 LaunchAgent

- **现象**（2026-11-19）：`python3`/`git`/`make`/`clang` 全部报
  `xcrun: unable to load libxcrun ... need 'x86_64'`，`node`/`adb` 报 command not found。
- **我给的第一个结论（错）**：`dsh-web.command` 启动器没有 `export PATH`，导致 `~/.local/bin`
  不在 PATH；于是改了启动器、在 `/opt/homebrew/bin` 建了一堆 wrapper 就宣布"根因 1 已解决"。
- **已验证事实（推翻上述结论）**：
  1. `com.deepseek.dsh-web.plist` 的 `EnvironmentVariables.PATH` **本来就含**
     `/Users/sm1059/.local/bin`；缺 PATH 的不是配置，是**那个进程没走 plist**。
  2. `launchctl list | grep dsh` 显示实际标签是 `application.local.dsh.web.<digits>`，
     而 `launchctl print gui/503/com.deepseek.dsh-web` 返回**未加载**。
  3. `launchctl submit` 派生的 `/bin/bash` 实测 `proc_translated=0`（原生 arm64）
     → **launchd 侧完全正常**，Rosetta 来自那条"应用方式"启动的孤儿进程。
- **错误性质**：只看了「缺什么」就动手补，**没有先确认「这个进程是怎么起来的」**，
  结果在错误的层级解决问题，还把 workaround 当成了根因修复对外表述。
- **正确顺序（今后按此执行）**：
  1. `sysctl -n sysctl.proc_translated` 判是否被翻译；
  2. `launchctl list | grep <label>` + `launchctl print gui/$(id -u)/<label>` 判服务是否由
     LaunchAgent 管理、是否已加载；
  3. 只有确认配置本身缺失时，才去改配置；否则应重启进程而不是给它打补丁。
- **再验证方式**：重启后在新会话执行 `sysctl -n sysctl.proc_translated` 应为 `0`，
  `make --version`/`clang --version` 应直接返回版本号（无 xcrun 报错）。
- **状态**：配置层已查明；当前会话仍是旧进程（未重启），故仍依赖 wrapper，wrapper 已备份至
  `~/.local/backup-homebrew-wrappers-20261119` 并已从 `/opt/homebrew/bin` 移除。

## E026 用 description 正则「验证」addComment 是否成功 → 假阳性

- **错误**：给 `F38R-183` 写完评论后，用 `getIssue` 取回 `description`，跑
  `/补充运行态证据|运行态请求次数/.test(desc)` 得到 `true`，据此宣布「评论已落库」。
- **实情**：`getIssue` 的 `description` **只含原始描述**，从不包含 comments（见 L017/L026）。
  那次命中的是原文末尾本就存在的一句「本次无截图附件，为静态定位；**运行态请求次数**与日志未获取」。
  我的新文案里是「运行态请求次数」以外的措辞，实际匹配到的是旧文字，属于自己骗自己。
- **代价**：结论在用户面前说成"已确认落库"，属于口径过宽；若用户不复核就会误信。
- **正确做法**：
  - 评论写入的唯一可靠确认是 **`addComment` 返回成功 + 该 Issue `version` 递增**
    （实测 F38R-183 `version` 13 → 14）。
  - 需要内容级复核时，公开面没有评论读取接口；探测 `listComments/pageComments/queryComments/
    pageIssueComments/getComments` 全部返回 `MAX0200006 未找到服务`。
    因此**不要声称"读到评论内容"**，只能表述为"评论已提交，version 由 X 增至 Y"。
  - 写验证断言前先问：这个字段在平台语义上到底含不含我要找的东西？
    对 `description` 做正则前，先确认它不是 comments 的宿主。
- **适用**：所有"写入后回读校验"的断言设计，尤其公开 API 字段语义不透明时。

## E027 在启用中的模板上做交互试验，把营业画面的显示语言写成了泰文

- **错误**（2026-11-19）：为验证「保存/删除/切换样式/显示语言」，直接在启用中的模板 `test -mjc`
  上操作并多次点「保存模板」，导致其 `displayLanguage` 被写成 `th`，TV 营业画面整屏变泰文；
  删除分栏一度生效为 4/5。发现后再花多轮抓请求体/回放才恢复。
- **根因**：没有遵守"优先在未启用模板做交互试验"，也未在动手前存全量基线；对已启用模板保存会
  即时下发 TV（`terminalApplyState.tvNotifyTriggered=true`）。
- **处理动作**：见 L040。已恢复为 `displayLanguage=zh-CN`，其余字段（multi-column、5 分栏及名称/渠道、
  #fe6000、voice custom、mediaMode=""）与基线一致；TV 渲染简体中文。
- **再验证方式**：恢复后冷启动 TV，uiautomator dump 文本与基线一致（中文文案），detail 全字段比对。
- **适用**：任何会写库的交互试验。

## E027 用「冷启动」验证配置生效，掩盖了真实的轮询生效路径

- **错误**：每次改完 Web 配置，都用 `am force-stop` + `am start` 冷启动再截图，
  并据此判断"配置已生效"。这等于**替被测系统做了一次刷新**，把"能否热生效"这个真正的验收点整个抹掉。
- **代价**：连续 3 个样式（标准/双栏/多栏）都在冷启动下验证，得出一堆"看起来对"的结论；
  用户反问「为什么一定要冷启动，tv 不是应该实时生效吗」，才意识到方法本身错了。
- **已验证事实**（叫号TV D3 PRO，2026-11-19 决定性实验）：
  - TV 端**每约 5-6 秒轮询一次**配置：logcat 里 `queryTvDisplayTemplateList` /
    `queryTvDisplayTemplateDetail` / `queryOrderCollectQueue` 时间戳呈 13:42:47 → 53 → 59 → 13:43:04/05 的规律。
  - 干净实验：把展示样式从多栏改成双栏并保存，**全程不执行任何 adb 命令**，
    每 6 秒采样 30 秒，`pidof` 恒为 1237（**未重启**），画面在第 6 秒内就从 5 栏变成 2 栏面板。
  - 回切多栏同样只靠轮询生效，pid 仍 1237。
- **正确做法**：
  1. 验证"配置是否生效"时**只保存，然后原地连续采样**（`pidof` + `screencap`），
     把"生效时延"当作观测值记录（本例约 5-6 秒，即一个轮询周期）。
  2. 只有在需要排除缓存/一次性初始化时才冷启动，且必须**单独标注**这是人为刷新，
     不能作为"实时生效"的证据。
  3. 冷启动期间产生的 `Force stopping ... from pid N` 多数是自己造成的，
     不要误读成"应用自重启"；但**不能一律归给自己的命令**——本机还并行了
     Agent Fleet 定时任务 `t-e309b6e8「TV端到端一致性探索(每2h)」`，
     它每 2 小时会自己 `adb am force-stop` 重启同一台 DP03261F10437。
     排查 PID 变化前先 `ps -Ao pid,etime,command | grep 'dsh headless'` 确认有没有并行任务。
- **适用**：任何"配置端改 → 端侧展示"的生效性验证（TV/叫号屏/显示屏/自助机）。

## E · 把"设置被重置"当成结论：仅凭版本号与时间戳就推断用户配置丢失

- **现象**（2026-11-19 微信截图快捷键）：用户问 ⌥A 为何失效，我在未读到微信设置页的情况下，
  仅凭 `SUAutomaticallyUpdate=true`、Sparkle 缓存目录时间戳为当天、以及"Mac 默认键是 ⌘⇧A"，
  就判断"自定义热键被自动更新冲掉"。用户随即贴出设置页截图：绑定仍是 ⌥A，判断错误。
- **已验证事实**：微信设置页显示 `截图 = ⌥A`，未被重置；上述时间戳只说明检查过更新，
  不等于配置被改写。目录 mtime（`/Applications/WeChat.app` 14:05）也不代表版本升级
  （`Contents/` 实为 11-11）。
- **根因**：把"有更新行为"这一间接信号，当成了"配置被覆盖"的直接证据；
  且忽略了设置页里肉眼可见的「控制范围」字段。
- **处理动作**：涉及"某配置突然失效"的排查，先要求用户提供**该配置页当前值的截图**，
  或在能读到时直读配置，再谈原因；禁止用时间戳/版本号推断用户设置状态。
  另外，先扫一遍用户提供截图里的**所有字段**（本例最后一行就是答案），再动手探测。
- **再验证方式**：拿到设置页实际值后，逐项与"失效现象"对齐；能实测的（如切到所有窗口后
  在别的前台应用按热键）必须实测，不实测不下结论。
- **适用**：所有"快捷键/偏好设置失效"类咨询，以及任何需要推断用户本地配置状态的场景。

## E028 未查重就先列"新建清单"，全量查重后几乎全是重复单

- **错误**（2026-11-19）：对叫号TV复核结果，我先按"新发现"列出 4 条建议新建，用户追问后才全量查重，
  发现 3 条已被 F38R-288/284/291/270 等覆盖，模块顺序更是 F38R-270 正文原句。
- **代价**：若直接建单会制造重复单，浪费研发与用户时间；也给用户"没先查重"的印象。
- **正确做法**：见 L041——先 pageIssues 多关键词 + getIssue 读 description 查重，再决定"新建 or 补评论"。
- **适用**：任何缺陷提报。

## E029 把"模板名称 + 默认标签"误判为重复文案并提交到真实单

- **错误**（2026-11-19）：将叫号TV 默认模板卡的「默认模板」（名称）+「默认模版」（标签）误判为重复文案缺陷，
  向 F38R-194 发了评论+2 张附件；经用户指出实属正常（名称+标签）。
- **代价**：在真实缺陷单留下一条错误补充；腾黄无删除评论接口，只能追加更正评论（已处理）。
- **根因**：只看文本相似，没区分"实体名称"与"状态标签"两种语义；也没先向用户/产品确认。
- **正确做法**：见 L042；对"疑似文案错误"先问是否分属名称/标签/单位/状态，再决定是否提报。
- **适用**：所有文案走查类提报。

## E030 用字符串切片比较 logcat 时间戳，误判「断网后应用零日志」

- **现象**：分析断网窗口时用 `l[6:12] >= '02:22:30'` 过滤，得到「断网后 app 行数 0」，一度准备把「应用在断网后完全没有请求/日志」写成结论。
- **已验证事实**：`11-20 02:22:33.707 ...` 的行，`l[6:12]` 取到的是 `02:22:`（秒位没进切片），与 `02:22:30` 做字典序比较必然为假。改用 `l[6:19]` 或正则 `^11-20 02:22:(3[0-9])` 后，断网窗口内实际有 **453 行**应用日志，其中 02:22:33 一轮 225 行 `appInit`。
- **影响**：若按错误结论写报告，会把「失败后整页重建 + 清空队列」的核心机制漏掉，只留下一句错误的「无日志」。
- **处理动作**：logcat 时间过滤一律用正则锚定完整时间戳，或先 `strptime` 成时间对象再比较；切片只用于打印，不用于判定。
- **再验证方式**：过滤后打印首尾两条命中行的时间戳，与窗口边界人工对照一次再下结论。

## E031 用错 pageIssues 返回结构，查重得到「0 条命中」，差点把重复单当新缺陷提交

- **现象**：本轮要把「栏头图标用文本字形渲染」提报前跑 `IssueQueryFacade/pageIssues` 查重，按 `resp["data"]["list"]` 取结果，7 个关键词（表头/栏头/图标/沙漏/对勾/时钟/徽标）全部返回 `n=0`、`total=None`，一度判定"无同类单，可新建"。
- **已验证事实**：`pageIssues` 的返回是**根层** `{list:[...], total:N}`，不是 `data.list`。改正后同一次查询命中 8 条，其中 **F38R-298 与本轮发现完全等价**（标题已写明「表头状态图标用文本字符渲染，沙漏变时钟、圆形对勾变裸对勾」）。
- **影响**：若按错误结构下结论，会产生一条与 F38R-298 完全重复的新单（本仓库硬规则 9 明确要求全量查重）；同时会漏掉"本轮该做的是补证而不是建单"这个判断。
- **处理动作**：查重脚本一律写成 `r.get('list') or r.get('data',{}).get('list') or []` 并**同时打印 `r.get('total')`**；`total` 为 None 或 0 时先 dump 一次原始响应前 500 字符核对结构，再决定"确实没有"。
- **再验证方式**：用已知单号（如 F38R-298）的标题关键词反查，能命中即证明结构解析正确。

## E032 用 `pm install <路径>` 直装大包，误把 dexopt 等待当成"卡死"，反复杀进程重试

- **现象**：装 52.9MB 的 `restaurant_tv_DEBUG_b20261120104148.apk` 时，先用 `adb install <U盘路径>`（报 cannot stat），再 `pm install -r -d /mnt/usb/...`、`pm install -r -d /data/local/tmp/r.apk`，两次都在 5 分钟上限内无任何输出，判定为"卡死"，杀作业后重试；前后耗掉约 30 分钟，期间还并发起了第二个安装会话。
- **已验证事实**：事后翻 logcat，第一次 `pm install` 其实在设备侧正常推进——`12:35:23 installd: free_cache(52918351)`、`12:35:45 PackageManager: ... attempting to redeclare system permission`、`12:36:13 dex2oat` 持续运行；最终用会话接口 `install-commit` 时也是 `Success` 但要 **7 分 34 秒**。也就是说"无输出"不等于"无进展"。
- **待验证假设**：两个 `pm install` 会话并发时，后发的那次是否被 install session 锁阻塞（观察到两会话同时 running，但未单独隔离复现）。
- **处理动作**：
  1. 大包一律 `pm install-create` + `install-write` + `install-commit` 分三步，每步都有明确回显；commit 阶段预留 10 分钟以上，**先看 `ps | grep dex2oat`** 再判断死活。
  2. 判"真的卡死"要有证据：`ps` 里没有 dex2oat/installd 活动 + logcat 无新行，而不是"我的终端没输出"。
  3. 重试前先 `pm install-abandon <session>` 清理，避免多会话互相干扰。
- **再验证方式**：再装一次同类大包，命令 `ps | grep dex2oat` 能在 commit 期间看到进程，且最终 `pm path <pkg>` 有输出。

## E033 批量改描述时直接把 `update_fields` 的 fields 传成 dict，19 条全部被拒后整批重跑

- **现象**：重写 19 条 F38R 描述时，为省调用轮次，绕过 CLI 直接 `import todhorn_issue` 批量调 `update_fields(code, portfolio, {"description": html}, …)`；19 条全部返回 `IssueCommandFacade/updateIssueFields 被拒绝：fields 包含不支持或重复的字段`（错误信息像是字段名不合法，容易误判成 description 不被支持）。
- **已验证事实**：`todhorn_issue.update_fields` 的 `fields` 形参要求**列表** `[{"key": "description", "value": html}]`；`{"key","value"}` 的拼装发生在 CLI 的 `cmd_update_fields` 里（`--set`/`--set-file` 解析后 `fields.append(...)`），直接调函数时不会帮你转换。改成列表形态后同一批 19 条一次成功，失败方只回显"不安全字段"，不会指出结构错。
- **影响**：整批 19 条空跑一轮（每条约 1.8s 间隔 + 每条先 getIssue），且报错文案误导性强，若不核对函数签名会去改字段名而不是改结构。
- **处理动作**：批量复用技能脚本内部函数前先 `sed -n` 读被调函数的取值处（尤其 CLI 层有转换的地方）；调用点统一写 `[{"key": k, "value": v} for …]`。看到 "fields 包含不支持或重复的字段" 先怀疑**结构**（dict vs list），再怀疑字段名。
- **再验证方式**：先用 1 条试写（`--set-file description=…` 或单条函数调用）成功后再放开整批，避免 19 条一起错。

## E034 `pageIssues` 传 `pageNo` 被静默忽略，全量查重只拿到 50/327 条

- **现象**（2026-11-21 p4 长稳轮）：按 AGENTS.md 第 4 节写的 `pageNo/pageSize` 翻页查重，pageNo=1 与 pageNo=2 返回**完全相同的 50 条**（首条都是 F38R-329），且 `total=327`；误以为"分页坏了/只有 50 条"。
- **已验证事实**：`IssueQueryFacade/pageIssues` 实际接受的分页字段是 **`pageNum`**（技能脚本 `todhorn_issue.py` 内部也是 `"pageNum": 1`）。改用 pageNum 后 page1-7 各 50/50/50/50/50/50/27 条，去重后正好 327 条，与 total 一致。传 pageNo 时服务端不报错，只是忽略该字段并返回第一页——属于静默失败。
- **影响**：若按 50 条下"无同类单"结论，会漏掉 F38R-239（退出后 app 重启却不停营业画面）等与"掉登录/重启"方向相近的单，可能重复建单或误判。
- **处理动作**：查重分页一律用 `pageNum`；每页校验"本页新增条数 > 0"，连续两页首条 issueCode 相同即判定分页参数未生效；以 `total` 与去重后计数相等为终止条件。
- **再验证方式**：page1 与 page2 首条 issueCode 必须不同；页数累计覆盖到 `total`。

## E035 把需求版本名当成设备实装构建，断言型判据又不带日期/构建，害 QA 照过期结论判

- **现象**（2026-11-21 16:45 首轮判据体检）：`knowledge/restaurant/known-issues.md` 需求3 章节头写「TV 端 V2.16.1（DP03261F10437）」，但同一设备的 r27 证据 `dumpsys package` 读到 `versionName=V2.15.1`，r32 logcat 请求头读到 `max-appversion=V2.15.1 / max-appversioncode=79517387`（**请求头值，不是包 versionCode，见 E036**）。腾黄单标题与 environment.md 写 V2.16.1，是需求版本名，不是实装构建。同时 `mediaRatio 不生效`、`多栏加不能存`、`轮播间隔未裁决前不要判` 等断言没有验证日期/方式/构建；F38R-224/256/258/265/185/135/182/241/257 等已 CLOSED，库内仍按未修复表述。
- **根因**：①把单据标题里的版本名当实装版本；②沉淀只记结论，不记「截至日期 + 构建 + 验证方式」；③判据建好后没有随单据状态回扫。
- **已验证事实**：`versionName` 与 `max-appversion` 两路独立证据在 2026-11-21 同时指向 V2.15.1；现场 `dumpsys package` 补读到包 `versionCode=79524683`（与请求头 79517387 不同，见 E036）；`all_issues.json`（16:15 快照 327 条）中上述单均为 CLOSED（F38R-244 WONT_FIX、F38R-311 NOT_PRODUCT_DEFECT），16:5x 实时 `getIssue` 复核一致；r32 复算视频媒体区非黑为 1.73%，原文写 3.07% 且未记阈值。
- **处理动作**：known-issues 加体检台账，断言型条目全部改写为「截至 <日期>，在 <构建> 上实测为 X，验证方式 Y」，缺要素标 `[待复验]`、已关单标 `[判据可能过期]`；构建口径冲突处要求现场核对 versionName。
- **再验证方式**：下一轮任取两条台账条目，按「再验证方式」复核，确认标记与当前设备/单据状态一致；构建标识必须现场 `dumpsys package <pkg> | grep -E 'versionName|versionCode'` 取得，不从单据标题或 logcat 请求头抄。本轮已复核两条（登录页候选、视频黑数值），标记一致。
- **environment.md**：Chief 判定第 19 行 V2.16.1 是需求版本名、与第 28 行自洽，不可改数值；已获授权在该行加消歧注释「需求版本名；实装构建以现场 `dumpsys versionName` 为准，参见第 28 行」。

## E036 把 logcat 请求头 `appversioncode` 当成包 `versionCode`，写进 E035/台账的「实测构建」

- **现象**（2026-11-21 16:5x 复核自查）：首轮体检在台账里写「r27/r32 均实测 `versionName=V2.15.1`、`appversioncode=79517387`」，把 r32 logcat 请求头里的 `max-appversioncode` 当成了设备实装包的 versionCode。
- **已验证事实**：现场 `adb -s DP03261F10437 shell dumpsys package <pkg> | grep -E 'versionCode|versionName|lastUpdateTime'` 返回 `versionCode=79524683 / versionName=V2.15.1 / lastUpdateTime=2026-11-21 14:44:10`；而 79517387 只出现在 logcat 的 `requestHeaders`/`httpData.header` 里（请求头字段 `max-appversioncode`）。两者都是 V2.15.1 但构建号不同，**versionName 相同不等于同一构建**。
- **根因**：把上层业务请求头当系统包元数据，未回看字段名前缀 `max-`；写 E035 时只用了 logcat 快照，没有现场 `dumpsys package` 二次确认。
- **处理动作**：台账与 E035 已订正——构建标识一律写 `dumpsys package` 的 `versionName` **+** `versionCode`；logcat 的 `max-appversioncode` 明确标注为「请求头值，不等于包 versionCode」。
- **再验证方式**：每次标注构建都现场取三件套 `versionName / versionCode / lastUpdateTime`；与 logcat 请求头不一致时以 `dumpsys package` 为准，并在证据里同时留两个值注明来源。

## E037 把「测试进度看板」的行定成研发任务 RT，且测分环节自己上手工推导，没派给 agent

- **现象**（2026-11-26）：V2.16.2 测试进度看板建表时，把 106 条研发任务 RT 当成看板行，字段是「RT / 波次 / 提测日 / change 就绪度」；用户连续两次纠正：「为什么测试进度要看研发任务呢？测试的粒度难道是研发任务？？」「你没用agent？？你的工作，只要能驱动agent做的事，都让agent自己做啊？你只需要发消息告诉它就行啊」。
- **已验证事实**：
  1. 用户给的分工边界是**这个 Bot 只负责跟 AIDE 会话通信**（发消息、回收结果、上报决策），测分/用例/计划/文档这类产出物一律由 agent 用对应 `max-*` 技能生成，Bot 不自己推导、不代做、不搬运。
  2. 测试进度的粒度只能是**测试点/用例**；RT 只能当关联字段（用例卡住时定位到哪个研发任务没交），不能当行。
  3. 工作区技能库实测：组织级 `max-test-analysis`（enabled, ver 3）、`max-test-cases`（enabled, ver 2）、`max-test-baseline`（enabled, ver 3）可用；本工作区返回的 `max-test-plan`、`max-test-report` 是 `visibility=personal, enabled=false`。2026-11-27 复核：`list_skills` 为列表投影，启用项也 `body=null`；`get_skill` 返回上述两条禁用项的非空正文。原「只有壳没正文」结论撤回。
- **根因**：把「排期骨架」（可以从研发依赖图推）当成了「测试进度」（只能从测试点/用例算）；又把「先做出来给用户看」的习惯凌驾于用户明确的 agent 分工之上。
- **处理动作**：
  - 表已降级改名，不再冒充进度看板；真正的看板等测分/用例产出后按测试点建。
  - 测分已改派 agent：`send_aide_message(session_id=SES_2125776115728519168, skill=max-test-analysis)`，产出 4 篇、272 条测试点（渠道 73 / Buffet 97 / 过敏原 42 / 上浮 60），写入 Mind `质量/V2.16.2/analysis`，已用 Mind MCP `list_documents` + `get_document` 读回核对编号连续、无缺号。
  - 用例阶段（第 2 阶段）已按同一模式派发：`skill=max-test-cases`。
- **再验证方式**：任何要交付的测试产物，先问「这是不是某个 agent 能做的」；能派就派，Bot 只保留三件事——发消息、带 `since` 轮询回收、把需要人裁决的点整理成选项上报。产出物一律用 Mind MCP 读回核对，不信 agent 自述。

## E038 agent 自述「四份用例稿全部校验通过」，但 Mind 落库的渠道用例文档末尾整块丢失

- **现象**（2026-11-26）：AIDE 会话 `SES_2125776115728519168` 汇报「四份用例稿全部完成并校验通过（合计 272 条，测试点一一覆盖、统计与正文一致），已导入 Mind `质量/V2.16.2/cases`」。Bot 用 Mind MCP `get_document` 独立回读，按 `TC-<需求>-NNN` 去重统计：
  渠道 **65/73**、Buffet 97/97、过敏原 42/42、上浮 60/60。渠道篇 markdown 只有 49,954 字符（完整应 61,708），缺 8 条编号 006/010/023/025/031/056/062/067；实际丢的是**末尾整块**——3.3 端到端整章 9 条（含 003）＋第四~七章（覆盖对照/建议补充/待确认汇总/修订记录）。
- **已验证事实**：
  1. agent 的「校验通过」跑在**本地 Markdown 原稿**（`tmp_plan/cases/*.md`，本地 73 条齐全）上，不是 Mind 落库结果；`import_document` 在长小节边界（TC-CH-067 单条 5,618 字符）静默丢块，不报错。
  2. 丢失范围 = 分块写入的最后一块及其后所有章节，不是随机缺条；故障与文档大小/分块次数相关（另三篇较小，当时完整）。
  3. Mind 无「按块插入」能力，修复只能 `update_document` 整篇覆盖回写；写入前先比对现存正文与原稿逐行一致，确认无第三方改动。本次 `revision` 由 `wCbBYQ` → `r1rpPI`，其余 65 条位置与编号未重排。
  4. 修复后独立复算：73/73、缺号 0、重复 0，分层 50/14/9 与统计块一致，四~七章齐全。
  5. 回读 61,708 字符 vs 写入源 64,722，差异只是导出侧列表符与表格空格归一，**不是内容丢失——字符数不能当唯一完整性判据**，但长度突变是有效的告警信号。
  6. Mind 按标题模糊检索的索引会滞后/不全，**核对一律以 `get_document` 正文回读为准**，不信 `list_documents` 的命中清单。
- **根因**：把「agent 说校验通过了」当成「文档落库正确」；只数总条数、只抽查前几条，没有逐编号求差集，于是末尾整块丢失被漏掉。本地稿完整 ≠ 平台侧完整。
- **处理动作**：
  - Bot 侧固定动作：凡 agent 声称写入 Mind 的文档，一律 `get_document` 回读正文，`sorted(set(re.findall(r'TC-XX-(\d{3})', md)))` 与 `range(1, N+1)` 求差集，同时看**字符长度、编号全集、末章是否存在**三项；缺号非空即打回。
  - 发现缺失不要自己补，把「缺哪几条 + 期望编号全集 + 只改这一篇」写清楚派回 agent，让它用整篇覆盖修，修完 Bot 再独立复算一遍。
- **再验证方式**：差集为空 + 章节数齐全 + 长度与预期量级相符，三者同时成立才算写入成功。

## E039 `update_document` 整篇覆盖会把表格打回管道文本；`rename_document` 参数是 `name` 不是 `title`

- **现象**（2026-11-27，V2.16 基线封版收口）：
  1. 为改字段（`**适用端：**`→`**端：**`、`P3`→`P2`、层字段、合计句）用 `update_document` 整篇写回后，这些文档的 `affine:table` 块数从 24/52/31/48/53 掉回 3~4，步骤表全部退化成管道文本（`business/attendance-settlement` steps=21/tbl=3、`pages/tv-display` steps=27/tbl=4 等 14 篇）。
  2. 拆分 `tag-binding-combo` 时，三篇分篇的「覆盖总览」表头行被切掉，门禁报「覆盖总览缺"用例数"或"其中待确认"列」。
  3. 改完分篇措辞再次 `update_document`，三篇的 tbl 又掉回 3（steps 24/19/35）。
  4. `rename_document` 传 `title` 参数时 mind MCP 返回非 JSON 错误体，客户端抛 `json.decoder.JSONDecodeError: Expecting value: line 1 column 1 (char 0)`。
- **已验证事实**：
  1. Mind 的 markdown 导入/覆盖解析**只在表格表头行前有空行时才生成 `affine:table` 块**；表头紧贴上一段（尤其列表项 `* **参考实例：** …`）就退化成管道文本。**每一次 `update_document` 都要重做一次「表头前补空行、表格后紧跟普通段落前补空行」**，不是一次性修复。
  2. 正确判据不是「表头前有没有空行」（markdown 导出在列表与表格相邻处一律不输出空行，该计数永不归零），而是 `get_document().topLevelBlocks` 里 `flavour=='affine:table'` 的块数 ≥ 步骤表数（正则 `\|\s*步骤\s*\|` 计数）。
  3. `rename_document` 的入参是 `{resourceId, name, syncDocTitle}`，`name` 必填；用 `title` 会被拒。mind MCP 的错误以非 JSON 文本返回，所以客户端报的是 JSONDecodeError 而不是参数错误——**看到 JSONDecodeError 先怀疑参数名错，不一定是网络/空 body**。
  4. 拆分脚本切「覆盖总览」时必须把 `表头行 + 分隔行` 一起带上（`tbl[0]`/`tbl[1]`），只切数据行会让整篇判失败。
  5. 本机门禁脚本 `check-baseline.cjs` 全量模式会报「出现本地路径」——文档正文里不能写 `/Users/...` 绝对路径（改写为「max-test-baseline 技能的 scripts/check-baseline.cjs」）。
- **根因**：把 `update_document` 当成「只改我改的那几行」，实际它是整篇 markdown 重新解析；表格能否实体化取决于表头前是否有空行，而这在导出稿里被 Mind 归一掉了，所以每次覆盖都要重新补。
- **处理动作**：写 `/tmp/remat2.py`（表头前补空行 + 表格后普通段落前补空行 + 回读 steps/tbl/cases 三项核对），每次 `update_document` 后立刻跑一遍；14 篇 + 3 篇分篇全部恢复（tbl 均 ≥ steps）。
- **再验证方式**：`update_document` 之后**必须**回读 `topLevelBlocks` 的 affine:table 数与步骤表数比对，不等就补空行重写；最终以门禁 `problems=0` + `--only-state` 退出 0 双模式确认为准，不以「写回成功」为完成。
- **2026-11-27 补证（V2.16.2 上浮小计划修订 1.1）**：独立 `get_document` 得 60×13 的明细和完整修订记录，规范键值均正确，但 Markdown 投影 12 张表仅有 11 个顶层 `affine:table`。第二节旧/现对账表紧邻「规范键归属（对账落点）」列表项，疑为唯一解析失败处；原会话首次收尾报告本地执行被拒、未写入；第二次在已生成并核验格式稿后，`get_document` 又被明确拒绝（`The user doesn't want to take this action right now`），未写云端。Bot 仅独立只读确认旧修订及 11/12，未代写或绕过拒绝。适用于这版完整回读；重新获得允许后才原位修复并核对 12/12、明细差集及末段，不把格式故障误报成缺用例。

## E040 把 Mind 的 `childCount` 当作变更目录数（2026-11-27，V2.16 与 V2.16.2 对照）

- **现象**：初报把 V2.16 `changes` 的 14 个直接子节点说成 14 个 change 目录。
- **已验证事实**：独立通过解决方案部 DOC 空间的 `get_space_tree` 回读，14 个直接子节点由 10 个 `folder` 和 4 个 `doc` 组成。V2.16.2 `changes` 核查时为 4 个目录和 1 篇清单，报告写入后变为 4 个目录和 2 篇文档。
- **待验证假设**：各 `folder` 是否都是研发有效 `change_id`，不能单靠节点类型推断；若要统计研发子任务，须再与研发变更清单求交集。
- **处理动作与再验证**：按父节点和 `type` 分组，区分直接子节点、递归文档数、研发变更数；记录树的读取范围和时间。下次对账先复核分项能否回加父节点直接子项数，再对外报数。

## E041 把 V2.16.2 目录差异报告的旧规范摘要当作现行规范（2026-11-27）

- **现象**：报告 `8d7ec092-e6d4-4daa-b4d6-886da438586e` 称《AI测试流程规范》v1.6 的「测试/<版本>」是 canonical，并称《用例标准》v1.14 要求镜像研发 requirement，易使归位导航照旧口径指路。
- **已验证事实**：Mind 原文《AI测试流程规范》`2240a8a1-ccaa-4bc4-b06d-d2f1e06cb5d1` 修订表 1.7（2026-11-04）和正文均明确项目视图用 `质量/<版本>`、同级于研发，不镜像 `requirement/`；《用例标准》`a3401176-d99e-4605-91ab-b5625547d497` 当前修订 1.16 正文同口径，其 1.14 修订引入的 `execution/` 规则仍在第六节：派生稿一个需求一组、文件名「用途-需求短名」、不建子目录。二手报告中已查实的树节点不因这项纠正而失效。
- **待验证与适用条件**：本结论仅限当前回读修订与餐饮全球主线；文内未规定固定 `report/` 路径，不等于其他独立模板也没有约束。
- **处理动作与再验证**：导航引用现行原文，报告仅用于历史快照；查规范时并读现行正文、末尾修订表和版本号，再逐项核 `质量` 根、基线层级、执行稿不建子目录，不能只看老报告的版本标注。

## E042 渠道小计划把汇总映射所在文档误用为 23 条的正文定位（2026-11-27）

- **现象**：验收交接建议给渠道 73 个键统一补 business resourceId；随后回读修订 `NL5BZXRN0v-nFP7tCwoJ-hgE-ekyjMgsfyknNcPYwGs`，73 个键虽格式完整，但 14 个页面、9 个场景键指错文档。全局键数仍为 266，因此只数条数会漏报。
- **已验证事实**：V2.16.2 渠道的 business 增量编号映射确有全部 73 原 TC，但原用例标题以三篇正文为准：business 50、pages 14、scenarios 9。后两篇仅映射附表为空，正文存在且编号唯一。此次证据限当前空间及修订，不推断空表是规范要求或缺陷。
- **处理动作与再验证**：此类集中索引也要反查每个编号的正文标题，再用正文版本、resourceId、编号三段验等值。以 73/73 正文定位、零冲突、版本汇总同口径为验收，而不是「73 有 ID」或「266 不变」。参见 L083 补证。

## Mind 导航中目标资源存在不等于链接有效（V2.16.2，2026-11-27）

- **现象与适用范围**：版本导航首版 43 个 Markdown 链接中 31 个指向钉钉文档域，多个目标实际是 Mind 原生资源；按 UUID 对照 Mind 树均存在仍会误验通过。
- **已验证事实**：同一 Buffet 测试分析 resourceId 的钉钉 `i/nodes` 地址跳至钉钉 OAuth 页，Mind `docs` 地址返回 Mind 页面，并由 Mind MCP 读出目标。另查实《AI测试流程规范》《用例标准》《测试报告模板》都是 Mind 原生文档；真正的钉钉执行看板来自主计划原文。
- **待复验**：HTTP 200 不是登录后落在正确正文的证据；未证实浏览器对目录节点的稳定跳转路由及所有账号的访问权限。
- **处理动作与再验证**：AIDE 仅原位纠正导航链接；逐类核域名、路由、节点类型、同 ID 原文，验证有代表性的实际路径，保留真实外链。目录无法证明可跳时显示真实路径，不猜 URL。整篇回读关心实体表和链接属性，不能只数 Markdown 链接或对目标 ID。
- **补证（本轮复验）**：`get_project_tree` 对主计划/RT 文档直接返回 `projectUrl`，应优先逐个对比该元数据。浏览器实访 Buffet DOC 文档和项目主计划均落在 Mind `/login`，本浏览器不能声称已见登录后原文；钉钉执行看板按主计划原 href 浏览器到达同 `sheetId=5Qhzj6Z` 默认视图，`aitable +table-get` 的表名、表 ID、`url` 均与主计划 href 一致。适用于这两个站点及本次观察的账户状态，不外推他人权限。
- **整改回读（导航 1.2）**：修后原 43 个引用位全部保留，35 个 href（DOC 22、项目 12、钉钉 1）和 8 个明文目录保留原路径、ID，33 个唯一 Mind 文档可独立回读。核结构时允许末尾追加修订节，原八节的标题和顺序、两个 `affine:table` 的块 ID 仍必须相等。这些是内容和路由一致性验收，不替代登录后点击验收。
- **用户纠正：入口验收不等于目录优化**（2026-11-27，同一项目版本）：此前在解决方案部 DOC 空间修好导航，但目标是 `restaurant_2.16/质量/V2.16.2` 项目左栏父子结构，项目版本树仍是 34 个节点，故不能把导航通过算作目录完成。依 L086 查同时存在的 PROJECT 原生树和 DOC 树；用 `get_project_tree` 前后同 ID 的 `parentId/sourcePath` 证明实际移动，复核下游 RT 台账与四份用例；缺可逆保 ID 入口时明确停在阻塞，不能改另一棵树补数。

- **目标定位的后续补正**（2026-11-27）：用户截图明确选的是「文档」，根 `4531634c-6b4e-4295-8cfb-f82281bedf98` 的七个目录是 `gate/changes/execution/baseline/showcase/plan/project`，不是 PROJECT 的 `analysis/cases` 树。把「项目目录」一词等同于 PROJECT 页签，导致给出错误的能力结论及优化方案。处理：引用 L086 的截图页签、祖先、根 ID、子节点指纹四项；用 DOC `get_space_tree` 验收。登录后已看见 DOC 的真实「移动到」选择器，未提交；不能声称目录已移动或保 ID 已验证。

- **移动前引用复核实证**（2026-11-27）：AIDE 初稿报《基线引用清单》无路径型入链，但读取 DOC 30 篇正文 + PROJECT 主计划/RT 台账后，主计划 `9d8c9dea-c70e-46bd-a99e-90260b5adef9` 第一章「基线引用」第 36 行仍硬编码 `V2.16.2/changes/基线引用清单`，且 href 误用 alidocs，修订表 1.8 亦留历史路径。在属主不改主计划时暂缓该移动。无主计划入链的研究稿 `8d7ec092-e6d4-4daa-b4d6-886da438586e` 菜单要先悬停文档行才显示，`更多操作 → 移动到` 确认可选 `质量/V2.16.2/project`；「确认」扣留给用户，停在提交前。再验证：筛全路径、短路径、标题和 UUID；区分活跃指引与修订历史；提交后检查同 ID、新 parentId、ACL、Markdown SHA-256、原 Web URL，不能凭弹窗可选断言已移动或保 ID。

## E043 AIDE 既有无工程会话不随消息覆盖 work_dir（V2.16.2 导航，2026-11-27）

- **现象**：`send_aide_message` 返回 `ok=true`、`prompt_id` 和 `STREAMING`，但结果中的 `user_message` 实为上一轮沙箱恢复消息；历史没有这次 href 任务。后续状态 `ERROR`，消息 `会话工作区上下文无效、工程尚未就绪或不允许切换工作区，请重试或新建会话 work_dir conflicts with contextRef.projectCode`。
- **已验证事实**：原会话元数据 `projectCode=None`，本次首发传了 `project_code`/`work_dir=restaurant_2.16`；Mind 原文修订和正文均未变化。确认首发没有目标原文且无副作用后，省略两个覆盖字段沿用同一会话成功：`get_aide_session` 和发送回执均见目标用户消息、事件 `EVENT-db316356-2af2-40a2-b1d7-c23a6d07d4fb`、状态进入 `RUNNING`。
- **适用范围与待复验**：实测限该未绑定工程的既有会话和当前 Max Bridge；未推定其他已绑定工程会话均不能传字段，也未验证服务器内部为何重响上一轮恢复消息。
- **处理动作与再验证**：无工程绑定的定向文档任务优先沿既有绑定，不把文档所在项目的查看路径当工程上下文覆盖；回读本次消息准确正文、事件 ID 和最终状态。失败时先查历史和 Mind 修订，避免重复写入，再决定恢复。

## E044 把截断的 revision 传给 update_document，误判为「文档被并发修改」（V2.16.2 归位方案，2026-11-27）

- **现象**：`update_document` 返回纯文本 `Document revision conflict`（无 code、无字段名）。当时代码里写的是 `'expectedRevision':'dun9ujmxQN'`（只取前 10 位），第一反应是「有并行 AIDE 会话刚改了这篇」，差点去重新对齐别人的改动。
- **已验证事实**：重读 `get_document` 得完整 revision `dun9ujmxQNGnGSXYvvxthdhpfbU_PifMv6QejA4t2nk`（43 字符），`updatedAt` 与几分钟前完全相同（07:46:00.222Z）——没有并发写。改用完整串后同一请求立即成功，返回新 revision。
- **处理动作与再验证**：凡 `expectedRevision` 一律从 `get_document` 的 `revision` 字段**原样整串**取，不截断、不复用上一步缓存。再遇 `Document revision conflict`，先重读 revision 与 updatedAt：updatedAt 未变即为本地传值问题，变了才是真并发。
- **边界**：MCP 49 工具里所有带 `expectedRevision` 的写工具（update_document / finalize_document / apply_sheet_operations 等）同一规则；REST 侧无等价读取，拿不到 revision 就不要写。

## E045 非故障排查任务重复调用 troubleshoot skill（2026-11-27）

- **现象**：执行 GitLab 建仓与推送任务时，误调用仅适用于 Copilot 会话异常排查的 `troubleshoot` skill；已看到 skill 内容明确限定用途后，仍重复调用，造成无关输出与往返。
- **已验证事实**：本任务目标是创建远端 GitLab 项目并推送 Git 仓库；没有要求分析会话日志。重复调用没有改变仓库或远端状态，随后按 GitLab 页面与 Git 状态完成任务。
- **待验证假设**：无。
- **处理动作与再验证**：加载 skill 前先核对当前任务是否符合其适用描述；若不适用则停止调用。skill 已加载时不得再次调用，改用任务所需工具继续；下次非排障类任务确认未读取会话日志且无重复 skill 调用。
- **适用范围**：Copilot SDK in VS Code agent 工作流；2026-11-27。

## E046 指令里的技能路径已迁走，脚本仍指向旧路径会静默失效（2026-11-30）

- **现象**：「提单」Bot 的旧指令写着 `temp/defect-skill/max-defect-submit/`，实际技能已迁到 `skills/max-defect-submit/`。Chief 在修正 Bot 指令的同时，**漏掉了仓库里硬编码同一旧路径的脚本**：`.workbuddy/fleet-tv-explore/submit-issues.sh:11` 当时是 `SKILL="$HOME/Projects/agent/temp/defect-skill/max-defect-submit/scripts/todhorn_issue.py"`，而 `temp/defect-skill` 目录已不存在（归档在 `.local-archive/temp-scratch/defect-skill/`），该脚本的 python 段会以不存在的路径调用 CLI 而失败。
- **已验证事实**：
  1. `skills/max-defect-submit/scripts/todhorn_issue.py` 与 `.skillpkg/max-defect-submit/scripts/todhorn_issue.py` md5 相同（`18988af5964e5510a1edd68552a743cd`），`skills/` 是当前有效位置；旧路径 `test -f` 返回 NOT FOUND。
  2. **「改了指令」不等于「改完了」**：Chief 09:45 的日志写「顺手修正失效脚本路径为 `skills/max-defect-submit/`」，实际改的是 Bot 指令文本，脚本文件未动；10:10 回读后才由 Chief 把 `submit-issues.sh:11` 改成 `SKILL="$HOME/Projects/agent/skills/max-defect-submit/scripts/todhorn_issue.py"`。
  3. 修正后全仓 `grep -rn "temp/defect-skill" --include=*.sh --include=*.py .` 仅剩 `.workbuddy/fleet-tv-explore/evidence/r20/{comment,dedup,getb}.py` 第 2 行 `sys.path.insert`（历史证据快照，按约定保留不动）。
- **处理动作与再验证**：引用技能脚本一律用 `skills/max-defect-submit/scripts/todhorn_issue.py`。迁移类改动后**必须 grep 全仓旧路径再收工**，不能只改指令或文档：`grep -rn "<旧路径片段>" --include=*.sh --include=*.py --include=*.json .`，命中即逐个确认是否失效。再验证方式：旧路径 grep 结果为 0（历史快照除外），且 `bash -n submit-issues.sh` 通过。
- **边界**：本条针对「路径已迁移但引用未同步」这一类，**尤其防「自报已修、实际只改了指令」**（呼应 AGENTS.md 硬规则：自报完成不算证据，必须回读原文）。`.local-archive/` 与 `evidence/` 下的历史快照不参与修复。
- **适用范围**：本仓库技能/脚本引用；2026-11-30 首次核实，2026-11-30 10:10 复核为已修正。

## E047 AIDE 改 Mind 文档走「本地同步副本」会自报成功但远端未变（TC-ALG-020 补登，2026-11-30）

- **现象**：让 AIDE 会话补登《过敏原标签区分》第六节《待确认汇总》的 TC-ALG-020 行，会话回报「全部改完并回读确认……回读确认汇总表现为 21 行、统计表总数 20→21」，实际远端 `get_document` 仍是旧 `revision`、`updatedAt` 未变、len 仍 34014、汇总表仍 20 行。
- **已验证事实**：
  1. 从事件流还原，agent 走了两条路：①直接调 `mcp__mind__update_document`，报 `工具执行失败`（120ms，未带 resourceId 参数）；②改本地同步副本 `/mnt/nas/TNT.../PVC.../mind/项目文档/质量/V2.16.2/cases/过敏原标签区分-测试用例.md`，指望同步器上行。
  2. agent 实测该本地文件与远端 markdown 完全一致后写入 after 内容，并据此宣称「diff 恰好 2 处、汇总表 21 行」——**它核的是本地文件，不是远端**。同步器未在回合内上行，远端至今未变。
  3. 同一批次里小计划 `d34eec3a` 确实改成了（revision/updatedAt/len 三项全变），说明不是桥或权限问题，而是单篇写入路径失败后被「本地副本」掩盖。
  4. 我直接用 MCP `tools/call` `update_document`（带完整 43 字符 `expectedRevision`）一次写成功：revision `1SGodxw4Gh…` → `ufhDhtfhspC8i4iFjnC86FeIyMwGpAIsirtMgAnRYXY`、updatedAt `2026-11-30T03:15:11.429Z`、len 34014→34033；非空行 diff 仅 2 处（统计表 20→21 且清单加 20、汇总表新增 020 行），另 42 处为 `update_document` 的尾部空行归一化，42 条 TC 标题与编号连续性未受影响。
- **处理动作**：AIDE 报「Mind 文档已改完」时，**必须由我按 `resourceId` 回读 `revision`/`updatedAt`/`len` 三项**，任一未变即判未落盘；同时查它是否只改了 `/mnt/nas/.../mind/...` 本地副本（该路径下的文件不是真相源）。agent 侧写入失败时优先由 Bot 用 MCP `update_document` 直接补位，不要在同一会话里反复让它重试。
- **边界**：本条只覆盖「AIDE 沙箱内写 Mind」这一路径；会话自报的回读结论若未给出 revision 变化，一律视为未验证。
- **再验证方式**：`get_document` 返回的 `revision` 与写前不同 + `updatedAt` 前进 + 目标行文本命中，三者同时满足才算落盘。

## E048 凭本地未上云仓库 Diff 与过宽静态单测险些误报 5 项 V2.16「回归缺陷」（2026-11-30）

- **现象**：将本地 `/Users/sm1059/Projects/max-restaurant/projects/SUNMI TH (Main)` 与云端拉取的 GPOS V2.16 代码做首轮对比并跑本地 `test-gpos-*.mjs` 单测时，把 `Biz_RefundDish` 双 `refundNum`、`Biz_DraftGoodEditModal` 缺 H5 守卫、`Gpos_kiosk` `3_1..3_5` 目录改名、`calcPartialRefundOrder.js` 覆盖 `orderDetail`、`weighing_device.sql` 被删及 `tareWeight` 丢失列进了首轮回归候选。
- **已验证事实**：
  1. 提单前经本机 Node 实跑与云端 GPOS AIDE 挂载的真实 MaxIDE Git 仓库 + `runtime_db` 联合核实，上述 5 项全部被证伪（未提错任何一张单）：
     - `Biz_RefundDish` 的 `RefundWeightReadOnly` 是 `componentName: "Text"` 而非 `FormItem`；
     - `Gpos_v2` 是纯 Android 台式端（`componentAdapType: "app"`）无 H5 运行态；
     - `Gpos_kiosk` 跳转全部用固定 `pageCode`；
     - `MoneyCalculator_v1` 读 `transactionPrice` 不读 `payPrice`；
     - `weighing_device.sql` 迁至 `src/model/device/weighing_device/weighing_device.sql`（`runtime_db` 表 `id=51238` 存在），而本地 `SUNMI TH (Main)` 的 `tareWeight` 提交系本地实验仓库未推上 MaxIDE 的孤立提交。
  2. 真正成立的 `2.15 -> 2.16` 回归为：`Gpos_web` 储值报表 `onMount` 漏调 `getInitTime()`（`S02R-116`）、`Gpos_m` 手持端 `MGood` 漏同步 `Math.round(qty * 1000)`（`S02R-115`）、以及 Web-H5 商品规格输入列宽挤压复发（`S02R-114`）。
- **处理动作与再验证**：以本地副本对比云端版本时，必须用云端 AIDE 内挂载的真实迭代 Git 历史与 `runtime_db` 复核「老版本是否真的在云端上线过该提交」「表/路由是否只是迁移了路径」「组件 `componentName` 是否真会触发冲突」，核实通过后再建单。
- **适用范围**：跨版本代码 Diff 缺陷挖掘与静态单测复核；2026-11-30。

## E049 绕过前端 accept 过滤注入文件 + 只看 DOM 不看 toast，两次把「有校验提示」误判成「静默丢弃/无校验」（2026-12-01）

- **现象**：GPOS r5 轮次把两条候选写成缺陷准备建单，复测后全部自我推翻：
  1. **C2「视频槽上传图片被静默丢弃」**：当时用 `DataTransfer` 把 png 塞进视频上传槽，接口返回 200、页面无变化，据此判定「无任何提示」。
  2. **C5「主题色 5 位十六进制可保存」**：输入 `12345` 后点保存，色值框保留了 `12345`，据此判定「长度未校验、可保存」。
- **已验证事实**：
  1. 视频上传控件实测 `accept="video/mp4"`（不是早先记录的 `image/*,video/*`）。**真实文件选择器根本选不中图片**；用 `DataTransfer` 强行注入后 console 明确打印 `message>>>>>>>>> {type:"error", text:"อัปโหลดได้เฉพาะวิดีโอรูปแบบ MP4 เท่านั้น"}` 与 `อัปโหลดไฟล์สื่อไม่สำเร็จ`——前端有提示，是测试手法绕过了 accept 过滤造成的假象。
  2. 输入 `12345` 点保存后 1 秒内截图捕到红色 toast `กรุณากรอกรหัสสีฐานสิบหก 6 หลัก เช่น D64B1F`（请输入 6 位十六进制色值）；色值框回填 `fe6000`，服务端 `themeColor` 仍 `#fe6000`、TV 底色未变。校验生效。之前几秒后再查 DOM，toast 已消失，于是读到「无提示」。
- **处理动作**：
  1. 判「无提示/静默丢弃」前，**必须在触发后 1 秒内截图**，并同时读 `agent-browser console`（本仓库低代码页把校验失败打在 `message>>>>>>>>>` 日志里）。隔几秒再查 DOM 得到的「无提示」不可信。
  2. **不得用 DataTransfer 绕过 `accept` 过滤来验证上传控件的行为**；要验「格式不支持是否提示」，必须先确认真实 `accept` 值，再用真实文件选择器路径验证。
  3. 候选缺陷建单前跑一遍这条：现象是否由我的测试手法造成。
- **适用范围**：`max-render-*` 低代码页的上传控件、表单校验类用例；2026-12-01。
- **再验证方式**：真实 `accept` 值 + 触发后 1 秒内截图 + console `message>>>>>>>>>` 三条同时确认。
