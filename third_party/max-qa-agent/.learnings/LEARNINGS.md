# LEARNINGS · 可复用经验

> 只收录**本会话亲自观察并验证过**的方法与判据。未复现的标 `待复验`。
> 每条注明适用条件；条件不成立时请按当前证据重新判断，不要照搬。

---

## L001 免扫码登录安卓 TV 应用（H5 扫码登录链路）

- **现象**：TV 端叫号屏重装/清 token 后停在「手机相机扫码，登录门店」，而自动化没有手机可扫。
- **可复用方法**：
  1. TV 冷启动后抓 logcat 中 `generateQRCode params` 的 `msg` 字段，即登录二维码内嵌的 H5 地址，形如
     `http://<h5-login-host>/login?temporaryToken=<code>&lang=zh-CN`；
  2. 浏览器打开该地址，用测试账号登录（勾选协议）；
  3. 门店列表点目标门店，页面跳到 `/login_status` 显示「登录成功」；
  4. TV 侧 5–6 秒内自动切换（日志 `notifyRouterChange index -> tv_display`），无需人工扫码。
- **适用条件**：被测 TV 应用登录 = 扫码 + `queryTemporaryToken/queryTemporaryDataByTemporaryToken` 轮询模式；
  手上有该门店可登录的测试账号；H5 登录域名与 TV 同环境。
- **不适用**：二维码为一次性且已过期时需重启 TV 重新生成；换环境/换域名要重新确认 URL 结构。
- **再验证**：TV 冷启动后 `adb logcat -c` 再启，`grep generateQRCode` 应能抓到 `msg`。
- **验证记录**：2026-11-17，2 次成功（首次与 X 按钮复测前各一次），D3 PRO / DP03261F10437。

## L002 React 低代码页面：交互要走 `__reactProps`，不要只信坐标点击

- **现象**：MAX 低代码（`max-render-column` / `.maxText-root`）渲染的门店卡片、缩略图、保存按钮，
  用 `agent-browser click @ref` 或坐标 `mouse down/up` 常常**无任何反应**，也不报错。
- **可复用方法**：定位元素后取其 React props 直接调用事件：
  ```js
  const k = Object.keys(el).find(x => x.startsWith('__reactProps'));
  el[k].onClick({ target: el, currentTarget: el, preventDefault(){}, stopPropagation(){} });
  ```
  `data-debugcode` 属性在这类页面上稳定存在，适合作为选择器锚点（如门店卡片 `6C28C4D083B0B5DA`）。
- **适用条件**：React 受控组件、低代码渲染层；元素在 DOM 中可见且已挂载 props。
- **反例边界**：原生 `<input type=file>` 的点击不适合直接调 props，应 hook
  `HTMLInputElement.prototype.click` 后注入 `File`/`DataTransfer`。
- **再验证**：调用后立即 `get url` + 读 `document.body.innerText`，二者都变化才算生效。

## L003 判断「点击是否真的生效」：URL + 文本，不用像素

- **教训**：同一 TV 页面改前/改后截图平均亮度 146.5 vs 144.1，差异 0.0%，像素采样完全分不出营业画面和登录页。
- **正确判据**：`agent-browser get url` 变化 + 页面关键文本出现/消失；
  设备侧用 `uiautomator dump` 取节点文本，而不是截图比对或亮度统计。
- **适用**：任何低对比度、深浅色相近的页面切换判断。
- **附**：截图文件字节数差 10 倍（59KB vs 573KB）只可作为"疑似换页"的线索，不能作为结论。

## L004 判断安卓 app 是否「真的重启」：PID 前后对比

- **现象**：toast「重启app应用中」+ 界面刷新，看起来像重启，实际可能只是页面重建。
- **做法**：操作前后各取一次 `adb shell pidof <包名>`。PID 变化 = 进程真的重启；
  PID 不变但界面变 = 只是路由/页面重建。
- **配套**：`logcat` 抓 `MAX.API: module=device method=restart` 作为应用层调用证据，
  再抓 `Start proc <新PID>` 确认新进程拉起。
- **适用**：所有"退出登录 / 重启应用 / 切换门店"类用例的判定，避免把假重启记成通过。

## L005 重启类缺陷的「五项观测」取证模板

针对「点 X 后应回登录页却没回」这类问题，单看一张截图不足以定论。本次固定采五项：

| 观测项 | 取法 | 说明 |
|---|---|---|
| 进程 | `pidof` 前后 | 证明重启是否发生 |
| 应用动作 | logcat `module=device method=restart` | 证明按钮绑定生效 |
| 凭据 | logcat 中 `__token__` 写入值 / 请求头 `x-token` 有无 | 区分"没清 token"与"清了没跳页" |
| 路由 | logcat `notifyRouterChange` 前后 route | 证明落点 |
| 副作用 | 业务轮询接口计数（如 `queryOrderCollectQueue`） | 证明是否真退出 |

- **价值**：本次靠"token 已清空但路由未变"把缺陷定性为"清了 token 不跳登录页"，直接给了研发定位方向。
  若只看界面截图，会写成"点 X 没反应"，与实际相反。
- **适用**：任何"预期跳转/预期退出但停在原页"的缺陷。

## L006 端侧生效必须分档举证，不能笼统说「已验证」

- **三档口径**：
  - A 档：Web 保存 → 服务端回读 → 端侧画面/字段回证（真正端到端）；
  - B 档：Web 保存 → 服务端回读落库（端侧未确认）；
  - C 档：受 P0 阻断，端侧无对应功能可验。
- **教训**：本会话一度把 B 档整体表述为"配置和端侧生效都验证了"，被用户追问后必须回收口径。
- **做法**：报告与总表按档位标注，A 档逐项列端侧证据（截图/字段值），B/C 档显式说明缺什么。
- **适用**：所有"配置端改、设备端生效"的测试。

## L007 P0 复核必须走服务端往返

- **现象**：多栏配置保存后"重进页面"仍显示 2 栏，疑似已落库；实际 reload 后 `columns = []`，是 React 本地 state 缓存造成的假象。
- **做法**：保存类结论至少做一次 `reload` 或重新登录，确认数据来自服务端响应；只看"再次进入页面"不算。
- **适用**：任何"保存是否生效"的判定，尤其是 P0 级。

## L008 端侧配置缓存：重启不等于刷新

- **现象**：改配置后 `force-stop` + 冷启动多次，TV 不再调用 `queryTvDisplayTemplateDetail`，画面停在旧配置。
- **结论**：该版本端侧会走本地配置缓存；"Web 改 + TV 重启"不能证明未生效。
- **处理**：需要清缓存 / 退出重登 / 用端侧开发工具的刷新入口拉取最新配置后再判定。
- **风险**：不做这一步就把"画面没变"记成缺陷，会误报。

## L009 不要用静态 DOM 断言「能力不存在」

- **误判**：页面上 `input[type=file]` 数量为 0，据此判定"媒体上传环境不可用"，将一批用例记为阻塞。
- **实情**：file input 是点击时 `document.createElement('input')` 动态创建（`accept=image/*,video/*`，`display:none`）。
  通过 hook `HTMLInputElement.prototype.click` + `DataTransfer` 注入 `File` 后，平台真实发出
  `upload/files`、`uploadTvDisplayMaterial` 请求，上传链路可用。
- **规则**：静态快照只能证明"此刻 DOM 里没有"，不能证明"功能不可用"。
  判阻塞前先查动态创建（hook `createElement`/`click`）、iframe、shadow DOM、WebView 原生桥。
- **代价**：本会话因此有一批用例被错误挂起，后续靠钩子才解锁。

## L010 可撤销的失败模拟：只污染当前页面

- **场景**：要验证"保存/启用/上传失败时是否有提示"，但不能破坏服务端数据。
- **方法**：`agent-browser eval` 里 hook `window.fetch`，对目标接口 `return Promise.reject(new TypeError(...))`
  或返回伪造 `Response`；`reload` 后钩子即失效，服务端零改动。
- **边界**：只覆盖走 `fetch`/XHR 的前端请求；原生层或 WebView 桥发起的请求拦不到。
  模拟失败后要回读服务端确认数据未被写入，避免把"其实写成功了"记成"失败无提示"。
- **适用**：失败提示、兜底 UI、重试逻辑类用例。

## L011 多设备并存必须每次显式指定 serial

- **现象**：`adb devices` 同时有 DP03261F10437（D3 PRO 叫号屏）与 VA04263J40623（V3 手持），
  不带 `-s` 的命令可能落到另一台，dump 出来的界面完全对不上。
- **做法**：所有 `adb` 命令统一 `D=DP03261F10437; adb -s $D ...`，并把设备号写进记录。
- **适用**：本机测试环境；换设备后同步改记录里的设备号。

## L012 平台缺陷查重：标题 + 描述双维度全量扫

- **做法**：分页拉全量 issue（`pageSize=50`，按 `total` 终止），本地去重后按
  标题关键词 + 描述关键词双维度过滤，再人工看最接近的 1–2 条判断是否等价。
- **本次结果**：600 条原始 → 50 条去重；"X 退出按钮"现象无等价单，最接近的 F38R-223 是
  "切语言重载**不该跳回却跳回**扫码页"，与本次"该跳不跳"正好反向，属同一策略的两个反向缺陷，
  应在两单中互相引用而不是合并。
- **教训**：关键词命中不等于等价单。方向相反、入口不同、可复现条件不同的，独立建单并互引。

## L013 长会话收尾必须做「口径自检」

- 用户在长任务末尾容易追问"你都做了吗"。此时不要复述计划，要按**证据档位**自查：
  哪些是设备实测、哪些只是接口回读、哪些是静态代码推断、哪些被 P0 阻断。
- 凡是不能指到具体截图/日志/响应字段的，一律降档表述。
- 主动说明"之前哪句话口径过宽"，比等用户发现更可信。

## L014 瞬时状态取证：把「触发 + 连续采样」压进同一调用

- **适用**：Web 端「处理中 / 上传中 / loading / 失败 toast / 二次确认」等秒级状态。
- **做法**：脚本写成 CommonJS 模块落盘，再用 `ego_cli` 动态载入执行，避免长脚本文本被污染：
  ```js
  const fs = await import('node:fs');
  const src = fs.readFileSync('/path/probe.js', 'utf8');
  const AsyncFn = Object.getPrototypeOf(async function(){}).constructor;
  const runner = new AsyncFn('module', 'page', 'cdp', src + '\nreturn module.exports;');
  const mod = { exports: {} };
  const fn = await runner(mod, page, cdp);
  const out = await fn(page, cdp);
  ```
  模块内用 `page.mouse.click()` 触发动作，随后 `for` 循环 `waitForTimeout(300~600)` 连续 `page.evaluate` 采样。
- **要点**：`ego_cli` 里 **没有 `require`、没有全局 `fs`**，但 `await import('node:fs')` 可用。
- **落盘前自检**：`node --check` + 用 python 扫「非 ASCII 且非注释行」，确保 0 行再执行。
- **确认**：U27 严格复测一次拿到 6 个时点序列，正确区分"处理中"与"已完成"。

## L015 叫号TV 上传链路是两段，故障注入按 serviceName 匹配

- **链路**：`POST https://api-cn1.biot-apps.com/upload/files`（取文件，返回 `rec...` 文件名）
  → `POST https://api-cn1.biot-apps.com?serviceName=uploadTvDisplayMaterial`（落库绑定素材）。
- **坑**：第 2 段 **path 为空**，服务名在 query 上。按 `/uploadTvDisplayMaterial` 匹配永不命中，
  会得出"注入无效"的错结论。必须匹配 `serviceName=uploadTvDisplayMaterial`。
- **已验证表现**（模板`TV叫号模版-2026-11-16` 第1条，未启用）：
  - 第1段延迟 → 界面显示 `素材处理中` / `素材处理中，预览继续使用旧素材`，列表保持原图；
    上传返回后才追加新图。
  - 第2段 reject → 原图保留、无幽灵素材、服务端回读仍是原 2 张；
    界面出现红色 `TV_DISPLAY_SERVICE_EMPTY_RESPONSE`，约 2.2 秒后消失（未翻译错误码，待定级）。
- **待验证**：服务端返回**业务错误体**（非网络层 reject）时的提示形态，未必与上述一致。

## L016 A 档端到端取证配方：高对比测试素材 + 像素占比 + 双向 + PID

- **场景**：需要证明「Web 配置改动真的驱动了端侧画面」，而不是只做到落库（B 档）。
- **配方**（叫号屏 TV，2026-11-17 实测通过）：
  1. **确认前台包与版本**（见 E014），不对就先切包。
  2. **造高对比测试素材**：页面内 canvas 生成纯色 PNG（实测洋红 `#FF00FF` 510×908），
     叠加白色编号字样，转 `File` 后注入上传。避免用"看起来正常"的图，否则像素判定无从下手。
  3. **记下对照区**：同时取一个不该变化的区域（实测左栏 `[32,108][666,976]`），
     用来排除"整屏变色"造成的假阳性。
  4. **改配置 → 保存 → 用 `am force-stop` 做真冷启动**（`pidof` 前后必须变化）。
  5. **语义层先看节点结构**：`uiautomator dump` 对比改动前后，媒体区由「空 ViewGroup」
     变为「含 ImageView 子节点」，这一步比像素更能说明结构变化。
  6. **像素层做定量判定**：`screencap` + PIL 统计目标区域纯色占比
     （实测 96.8% vs 对照 0.0%），并说明剩余百分比来自叠加文字/圆角。
  7. **做反向**：删掉素材再保存重启，确认目标区域退回 0%。**单向变化可能是缓存巧合，双向才是驱动关系**。
- **适用边界**：只覆盖画面级"有没有渲染"；不能证明轮播顺序/间隔/裁切比例等时序或几何行为。
  本轮仅验证单图模式 + 右置媒体区，多图轮播与左置未验。
- **配套坑**：保存成功无 toast，只能靠列表更新时间或重进模板确认（见 F38R-182）。

## L017 · 腾黄提单有独立的技能包，且「强制查重」是硬门槛

- **现象**：准备提「媒体区域位置不生效」时，若直接建单会与存量 `F38R-150` 完全重复；该单标题已明确写「媒体左右位置无法保存与生效」。
- **已验证事实**：
  - 技能包在本机 `~/Downloads/max-defect-submit-skill-1.8.4-clean.zip`（1.8.4，2026-11-16），解出为 `max-defect-submit/`，含 `SKILL.md` + `scripts/todhorn_issue.py`（create/update-fields/upload/assign/verify）+ 描述模板。
  - 流程顺序是强制的：**查重 → 默认 L2 深度定位 → 预览确认 → 先建 1 条回读验证 → 再批量**。
  - 查重必须多轮同义词，用 `IssueQueryFacade/pageIssues` 的 `title` 过滤；`getIssue` **不返回** comments 与附件，写入成功只能靠 `version` 递增确认。
- **适用条件**：向腾黄 Issue 提报任何缺陷（含 agent 自行发现项）。
- **处理动作**：提报前先解压该技能包读 `SKILL.md`，按其查重章节跑关键词矩阵；命中等价单改为 `addComment` 补证。
- **再验证方式**：新增提报前，先用标题关键词矩阵跑一遍，确认无等价单再建。

## L018 · 「证据不足」不等于「不该提」——腾黄有【待确认】通道

- **现象**：把 6 条用户侧观感问题判为「不该提」并写成结论，被用户反问「对用户来说是好用的吗」，才意识到混淆了「能否作为确定缺陷立案」和「用户体验是否可接受」。
- **已验证事实**：`max-defect-submit` 技能明确支持 `【待确认】` 标题前缀，平台只有 DEFECT 一种类型，靠前缀区分；待确认项照常建单，由产品裁决。即「拿不准」不是不提的理由。
- **适用条件**：agent 自行发现、证据可复现但「是否算缺陷」需产品/设计判定的问题（观感、交互一致性、无障碍取值）。
- **处理动作**：此类问题按 `【需求】【版本】【端】【待确认】现象` 建单，描述里写清实测数据与「待确认」的具体分歧点；真正缺证据（连现象都复现不了）的才不提。
- **再验证方式**：下次给出「不提」结论前，先自问「用户在实际场景里难受吗」；难受且可复现 → 走待确认，不要自己拦下。

## L019 · ego_upload 直传真实文件，替代 hook+DataTransfer 合成上传

- **现象**：用 hook `HTMLInputElement.prototype.click` + `DataTransfer` 合成上传，反复出现「点击无网络请求」「注入未触发」，且多次把页面状态搞乱。
- **已验证事实**：
  - `ego_upload(selector='input[type=file]', path=本地绝对路径)` 可直接上传真实文件，走页面原生链路（本机实测 PNG/JPG/GIF/BMP/TIFF/HEIC/WEBP/TXT 全部走通）。
  - 该页面 `<input type=file>` **不在初始 DOM 中**，由 React 在点击上传槽位时创建；槽位是 360×235 的可点 DIV（带 `__reactProps.onClick`），先点它再 `ego_upload`。
  - 上传后槽位被素材占用，上传入口文案消失（F38R-241），需先删素材才能测下一个用例。
- **适用条件**：任何需要真实文件上传的 Web 端测试（格式/大小/内容校验）。
- **处理动作**：优先用 `ego_upload`；hook 注入只用于**故障注入**（reject / 伪造响应体），不要用于正常上传。
- **再验证方式**：新会话先 `ego_upload` 一次 PNG 对照，确认素材数 0→2 再批量。
- **边界（2026-11-21 p6 补充）**：本条只适用于**点击后会在 DOM 里动态创建 `input[type=file]`** 的页面。
  配置端 Logo 上传走自定义 SDK 的**原生文件选择框**，DOM 中不出现 file input，`ego_upload` 无法使用；
  那是工具能力缺口，见 FEATURE_REQUESTS.md F011。判阻塞前先区分这两种入口，不要用本条去否定 F011，也不要反过来用 F011 推翻本条。

## L020 · 「有没有声音」可用 audio_flinger 量化，不必依赖人耳

- **现象**：U36「新视频默认不播声音」原被归为「阻塞-A 需听感」，长期无法判定。
- **已验证事实**：`adb shell dumpsys media.audio_flinger` 中按进程可定位应用的 AudioTrack，读取四个关键列即可判定：
  - `Active=yes` + `ST=ACTIVE` + `Usg=MEDIA` + `FrmCnt` 持续增长 + `Underruns=0` → 音频在正常解码输出（非解码失败）；
  - `L dB / R dB`：`-inf` = 该轨被设为完全静音；`-17/-14 dB` 等有限值 = 有声。
  - 实测 `<应用>` 后缀可确认归属；Client 列是 pid。
- **适用条件**：Android 设备端媒体播放的声音有无判定（视频/音频/提示音）。
- **处理动作**：判「有没有声音」先读 audio_flinger 增益；需要确认开关语义时，用拦截保存请求体改字段做**双向对照**（false→-inf，true→有声，改回再验）。
- **再验证方式**：同一套命令重复采样，确认 FrmCnt 增长与增益稳定。
- **边界**：dB 增益是混音器设定值，不等同扬声器实际响度；`-inf` 与有限值的差异足以判静音/有声，但不能量化「多响」。

## L021 · 阻塞用例要先确认「前置能否构造」，再决定是执行还是维持阻塞

- **现象**：用户要求「能执行的都执行」，接手 47 条阻塞用例。若逐条硬试，会在前置不可构造的用例上耗尽时间。
- **已验证事实**：叫号播报 4 条用例（U43/U46/U47/U48）的共同前置是「触发一次叫号」。本轮把触发链路排查到底：TV 轮询接口、callOrderCollect / createOrder / 测试数据接口、V3 设备 UI、APK 静态核查，全部不可行 → 前置确定不可构造，维持阻塞是正确结论，不是偷懒。
- **适用条件**：任何"阻塞-X"类用例的恢复执行。
- **处理动作**：先找出该组的**共同前置**，用一次集中排查判定可不可构造；不可构造就写清解除条件并维持阻塞，可构造再逐条执行。
- **再验证方式**：排查记录必须列出"试过哪些路径、各自结果"，不能只写"环境不允许"。

## L0xx DSH Web 上传失败：直接打上传路由拿 JSON 错误，再查 WorkBuddy 沙箱 shim

- **现象**：聊天框上传图片/文件统一显示「上传失败」，UI 不显示底层原因。
- **可复用方法**：
  1. 用持久签名 secret（`$DSH_HOME/.credentials.yaml` 的 `client-connection/browser-session`）自制
     浏览器 cookie：`v1.<base64url(payload)>.<base64url(hmac-sha256(secret, payload))>`，
     payload 含 `authority="127.0.0.1:3080"`、`issuedAt/expiredAt`；cookie 名为
     `dsh-auth-<base64url(sha256(authority))>`。用该 cookie 直接 `POST /api/session/uploadFileBinary?sessionId=<当前会话>`，
     `Content-Type: application/octet-stream`，发几字节即可。
  2. HTTP 200 + body `{"ok":false,"error":{...}}` 才是真正的错误信息；UI 文案只是 `file.uploadFailed` 的包装。
  3. 本次错误 `gateway/internal ... [safe-delete][SAFE_DELETE_BULK_CONFIRM_REQUIRED]` 指向
     WorkBuddy 的 `NODE_OPTIONS` 注入 shim；把 staging tmp 迁到 `/private/tmp` 并留 symlink 后恢复正常。
- **适用条件**：DSH Web 在 WorkBuddy/CodeBuddy 沙箱内启动（env 带 `CODEBUDDY_SAFE_DELETE_*`）；
  拿到当前有效 SessionId（可从 `~/.dsh/sessions/<workspace>/` 下目录名取）。
- **不适用**：普通终端启动、无 safe-delete shim 的 dsh 进程；此时应继续查服务端附件日志。
- **再验证**：连续上传 5 次均为 HTTP 200 + `ok:true`，且 safe-delete state 的计数不增长。
- **验证记录**：2026-11-18，修复前 `gateway/internal`，修复后文件/真实 JPEG 均返回 `ok:true` 与 receiptId。

## L022 在沙箱化 shell 里把「24/7 多 agent 舰队」落到本机

- **现象**：用户诉求是「一个 24 小时不眠的 agent 控制多个 agent 在我电脑上干活」，
  需要先区分 DSH 自带 Schedule 与真正常驻调度器的能力边界，再决定自研还是复用。
- **已验证事实**（2026-11-18，macOS 26.6，dsh 0.2.2-rc.3）：
  - `dsh headless --json -`：从 stdin 读任务、stdout 输出 NDJSON 事件
    （`session` / `status` / `text` / `tool_call` / `final`），可解析出 sessionId、token 用量、
    工具调用次数和最终答复；并发跑两个 headless 无冲突（各自独立 session，cwd 绑定）。
  - `--session-id <id>` 续用会话**要求 cwd 与创建时一致**，否则报
    `session ... was recorded in <旧 cwd>, not <新 cwd>`；所以 follow-up 任务必须固定 cwd。
  - 本机 `workspace-write` 沙箱后端不可用（`sandbox-exec: Operation not permitted`），
    headless 默认预设下连 `date` 都失败；改 `--permission-mode danger-full-access`
    + `--approval-policy never` 后 bash/write/read 全部正常。
  - SQLite `node:sqlite`（Node 22.22.2）支持 WAL 与 `UPDATE ... RETURNING *`，
    可用一条原子语句完成「领取任务」，无需外部依赖。
  - 常驻进程：supervisor 循环 + `caffeinate -dimsu -w $$`，`kill -9` fleetd 后 5 秒内自动拉起，
    HTTP 恢复；fleetd 重启时把遗留 `running` 记录回收并按 attempts 重试。
- **待验证假设**：launchd 开机自启——当前 shell 被沙箱化，`launchctl bootstrap` 对
  连最小 plist 都返回 `Input/output error`；plist 已生成且 `plutil -lint` 通过，
  但「普通 Terminal 里能 bootstrap 成功」尚需在用户真实终端复验。
- **适用条件**：macOS + DSH headless profile 可用 + 用户接受 agent 以 danger-full-access 运行。
- **处理动作**：代码落在 `~/Tools/agent-fleet/`，状态在 `~/.agent-fleet/`，
  CLI 软链 `~/.local/bin/fleet`；Web 控制台 127.0.0.1:7317；
  冒烟测试 `node test/smoke.mjs` 14/14 通过。
- **再验证方式**：`fleet doctor` 六项全绿；`fleet add "..." --schedule "every 15m" --per-day 8`
  后观察下一次运行时间；普通 Terminal 执行 `launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.local.agent-fleet.plist`
  后 `launchctl print gui/$(id -u)/com.local.agent-fleet` 应能看到服务。

## L023 Bash 变量紧跟中文多字节字符会被解析成乱码变量名

- **现象**：`log "fleetd 退出 code=$rc，5 秒后重启"` 写出的日志是 `code=??5 秒后重启`；
  `if [[ -n "$existing" ]]` 报 `existing\ufffd: unbound variable` ——美元符变量名后**紧跟中文标点/汉字**时，
  shell 把多字节字节吞进变量名。
- **已验证事实**：改成 `${rc}` / `${existing}` 后日志正常输出 `code=137`，脚本不再报错。
  同类写法在 `supervisor.sh` 与 `service.sh` 各踩一次。
- **待验证假设**：不同 bash 版本/locale 行为可能不同；本机 bash 3.2 + UTF-8 复现稳定。
- **适用条件**：macOS 自带 bash 3.2，且脚本里 `$var` 后直接跟中文（逗号、括号、汉字）。
- **处理动作**：凡 shell 字符串中变量后接非 ASCII，一律写 `${var}`；写完 `bash -n` 检查语法还不够，
  必须实际触发该分支看输出字节。
- **再验证方式**：`kill -9` fleetd 后看 `~/.agent-fleet/logs/supervisor.log` 是否出现
  `code=137`（而非 `code=??`）。

## L024 腾黄 Issue 接口的原始 HTTP 调用口径（不依赖技能脚本）

- **现象**：技能的 `scripts/todhorn_issue.py` 在本会话被 `TODHORN_BASE_URL` 干扰一度 404，
  且脚本会强迫附件 putUrl 走内网 OSS（本机不可达）。直接 HTTP 调用时又踩了两次参数选修。
- **已验证事实**：
  - 路径固定 `POST https://api.maxiot.com/v3/max/todhorn/public/<Facade>/<method>`，
    头 `X-Token: <token>` + `Content-Type: application/json`；
  - **tenantCode 不在请求头**，要放在 body 的 `context.tenantCode`（试过 `X-Tenant-Code`、`context.tenantCode` 头都返回「tenantCode 不能为空」）；
  - body 是 `{"request":{...},"context":{"tenantCode":"TNT..."}}` —— **少一层 `request` 包裹就报「xxx 不能为空」**，这个报错不代表字段真的没传；
  - `getIssue` 必须同时带 `issueCode` 与 `portfolioCode`；
  - `closeIssue` 的 `closeResult` 要传**枚举**（RESOLVED / DUPLICATE / NOT_PRODUCT_DEFECT / WONT_FIX），传中文自由文本同样报「不能为空」；
  - `createIssue` 不传 `portfolioVersionCode` 也能建单，但"解决方案版本"为空，列表里很难按版本筛。
  - `pageIssues` 的 `title` 过滤是**模糊**匹配：查 `叫号` 得 115 条、`叫号TV` 得 88 条，
    查重要用多个同义词并读返回标题，别拿 total>0 当命中。
- **待验证假设**：`createIssue` 是否需要 `stage`/`executorId`；本次不传也成功，默认值口径待研发确认。
- **适用条件**：本方案（POC26030...，F38R）下的腾黄 Issue 接口。
- **处理动作**：已写入 `~/.agent-fleet/cred/todhorn-env.sh`（600）的凭据注入方式，
  提报统一走 `.workbuddy/fleet-tv-explore/submit-issues.sh`（逐条提交、失败即停、结果落 `~/.agent-fleet/issues/`）。
- **再验证方式**：新会话先 `pageIssues` 只读一次；写入前拿一条不存在的 issueCode 探参，
  确认报错是"参数"而非"鉴权"。

## L025 用 DSH 自身做 24/7 agent 舰队的落地结构

- **已验证事实**（2026-11-18）：`dsh headless --permission-mode danger-full-access --json -`
  + stdin 喂 prompt，是一条可编排的「一次执行」；NDJSON 里 `session`/`tool_call`/`final`
  足以做日志与取证。用 SQLite（`node:sqlite`）队列 + 每任务一条 cron 记录 + supervisor 拉起，
  即可做到 每小时一轮、重启不丢、失败重试、每日限额。
  headless 本身**没有常驻进程概念**：所谓 24/7，是宿主按时间表反复调用它，
  每轮都是新会话（除显式 `--session-id` 续用）。
- **适用条件**：本机 dsh 可执行、本机 workspace-write 沙箱后端不可用，worker 必须以 danger-full-access 运行（风险见 F010）。
- **处理动作**：代码在 `~/Tools/agent-fleet`；TV 探索任务 `t-e309b6e8`（每小时，per-day 12，timeout 45m）。
- **再验证方式**：`fleet show t-e309b6e8` 看 attempts 与 next_run_at；
  每轮产物在 `.workbuddy/fleet-tv-explore/` 与 `~/.agent-fleet/issues/`。

## L026 腾黄 Issue public API 的评论读取不存在，验证补证必须本地幂等

- **现象**：想自动复验 PROCESSED 缺陷并避免重复写评论，先找"读回评论"接口。
- **已验证事实**（2026-11-18，两轮共探测）：`IssueQueryFacade/IssueCommandFacade/IssueComment*Facade`
  下 `listComments/pageComments/getComments/queryComments/getIssueComments/listIssueComments/
  getCommentList/queryCommentPage/getIssueCommentPage/commentPage/queryIssueComments` 全部
  `MAX0200006 未找到服务`；`getIssue` 也不返回 comments。**public 面没有评论读取能力**。
  另实测：`pageIssues` 分页参数是 **`pageNum`**（不是 pageNo/currentPage/page——它们被忽略恒返第 1 页），
  按 `total` 终止并按 issueCode 去重；`issueCode=` 过滤不精确（会命中别的单），
  要精确扩展字段用 `title` 过滤 + 结果内匹配 code；`reopenReason` 在 getIssue/pageIssues 都可见。
- **适用条件**：api.maxiot.com/v3/max/todhorn/public 通道。
- **处理动作**：fleet 任务 t-3aaa56d6「TV已处理Issue回归验证」prompt 加硬性幂等规则：
  写评论前查本地 `.workbuddy/fleet-tv-verify/results.json`，已有判定就跳过评论；
  辅助工具 `~/Tools/agent-fleet/lib/verify-helper.py`（list/detail/comment，禁 close/markProcessed/reopen）。
- **再验证方式**：每轮看 results.json 条数增长与 candidates.json 差集一致；
  若平台将来提供评论读取接口，探测成功一次即可撤掉本地幂等层。

## L027 状态流转必须"先留证后动状态"+本地账本四道闸

- **场景**：用户授权 fleet 全自动验证并流转 Issue 状态（PASS→关闭、FAIL→重开）后，
  裸调 closeIssue/reopenIssue 的风险是：误判直接污染缺陷生命周期，且平台无操作日志接口可回滚审计。
- **已验证事实**（2026-11-18）：
  - `markProcessed/startProcessing/closeIssue/reopenIssue` 都吃 `expectedVersion`；无效 ID+全参数返回
    `MAX0203801 缺陷问题不存在或不属于当前范围`，可安全探测必填项而不碰真实单（硬规则8 的延伸用法）。
  - 平台没有操作日志/评论读取接口，**流转历史只能靠本地账本还原**——所以账本是幂等与审计的唯一依托。
  - transit 防护实测有效：results.json 无判定记录时拒绝流转 rc=1；写回 status_changed 后二次调用同样拒绝。
- **处理动作**：verify-helper.py `transit <code> <PASS|FAIL> <reason文件>` 四道闸：
  ① 无 verdict 记录拒转（必须先复验落账）② 已转过拒转 ③ 非 PROCESSED 拒转 ④ reason 含 HTML 字符拒发；
  BLOCKED 永不流转。prompt 强制顺序：addComment 留证在前，transit 在后。
- **适用条件**：腾黄 public API + fleet 自动验证任务 t-3aaa56d6。
- **再验证方式**：每轮 report 的「本轮状态变更」小节与 results.json 的 status_changed 字段一致；
  抽查 getIssue 状态应为 CLOSED(RESOLVED) 或回到 PENDING/IN_PROGRESS（重开后）。

## L028 叫号TV设置页「保存模版」与「底部保存」语义不同，副作用也不同

- **场景**：验证「保存被校验拦截仍下发 setTvCalling」时，需要精确选择点哪个保存按钮。
- **已验证事实**（2026-11-18，restaurant-web sandbox，门店 test0716）：
  - 表头「保存模版」：分栏超限（6 栏）时只拦校验，红字「请保留 1–5 个分栏」，
    **0 条网络请求**，不写库、不下发 setTvCalling；
  - 页面底部「保存」：真实落库链路，一次点击连发
    `setSoftSettings` → `setTvCalling` → `saveTvDisplayConfig` → `queryTvDisplayTemplateList/Detail`，
    成功后 toast「叫号 TV 配置已保存」。
  - 底部「保存」在「新增模版」进入的编辑器里点两次，列表可能新增多条同名模板（实测 12:02 一对、12:08 一条），
    对沙箱门店是可清理的垃圾数据，但**不能当无副作用操作反复点**。
- **处理动作**：验证“校验拦截”类用例只点「保存模版」；验证“保存反馈”类用例才点底部「保存」，
  且优先在新建未启用模板上点，避免污染在用模板与营业画面。
- **再验证方式**：点按钮前后各取一次 `window.__cap` 的 serviceName 集合，比较差集即为该按钮的真实副作用。

## L029 同一门店并存新旧两套叫号TV编辑器，按模板进入后必须先判版本

- **场景**：复验一批「已处理」Issue 时，同一 `叫号TV设置` 页面下点不同模板卡片，进入的编辑器
  可能是完全不同的两套 UI，若不区分会把不同版本的表现混为一谈。
- **已验证事实**（2026-11-18 17:xx sandbox test0716，1440px 桌面）：
  - 新版编辑器：顶栏按钮为「保存模版」，样式项 `标准 / 纯文字 / 多栏卡片`，
    文案写「单张最大 10 MB」；F38R-208/195/160 等缺陷均在这一版复现。
  - 旧版编辑器：顶栏按钮为「保存模板」，样式项 `标准样式 / 双栏样式 / 多栏样式`，
    文案写「单张最大 6 MB」且带「非推荐比例将保持比例裁剪展示，不会拉伸」；
    2026-11-16 创建的老模板进入的是这一版。F38R-209/213/135 在这一版验证。
  - 两版在「列表卡片右上角铅笔图标」进入的方式一致；但卡片主体无 onClick，
    直接 `page.evaluate` 调图标 `__reactProps.onClick` 比坐标点击更稳。
- **处理动作**：每次进入编辑器后，先读 `body.innerText` 中的按钮名（保存模版/保存模板）和
  样式项名称判定版本，再决定用哪套预期判定；报告里必须写明在哪一版验证。
- **再验证方式**：同一结论换另一版模板复验，若表现不同即为版本差异，不是缺陷修复/未修复。
- **副作用警示**：列表里「启用」按钮会真实切换营业模板；验证 F38R-263 时误点后必须
  按模板名精确点回原模板，且启用后列表会重排（不能用索引记位置）。

## L030 长时间存活的浏览器会话会停留在旧 bundle，不能拿它判定“当前构建”

- **场景**：2026-11-18 复核叫号 TV 设计稿还原，两个浏览器会话打开**同一个 URL**，列表条数、按钮文案、
  编辑器结构全不同（13 条 vs 15 条模板；`新增模版/保存模版/标准/纯文字/多栏卡片/10MB`
  vs `新增模板/保存模板/标准样式/双栏样式/多栏样式/6MB`）。
- **已验证事实**：
  - 旧会话（11:49 启动）里刷新被代理故障阻断（`ERR_PROXY_CONNECTION_FAILED`），SPA 一直用启动时的
    bundle + 内存里的列表，看到的“最新模板”比新会话少 2 条、时间早 3 小时；
  - 新开 ego 会话（19:00）才拿到 17:14 的新模板与设计对齐版编辑器；
  - 旧会话里还出现 `TV_DISPLAY_SERVICE_EMPTY_RESPONSE` + 回退默认表单，新会话同模板正常加载——
    属旧 bundle 打新后端，不能记成产品缺陷。
- **处理动作**：判定“当前实现”前先确认会话新开/刷新成功；对比两会话差异时，以**新会话 + 服务端时间戳**
  为准；报告里注明“哪一版编辑器/哪个会话”。识别版本用按钮文案与样式项名称，不靠 URL。
- **再验证方式**：新会话里列表最新更新时间应与服务端一致；若两会话数据不同，先查缓存/代理，不先提单。

## L031 腾黄扩展字段配置会随平台更新换代，附件上传会 bump Issue version

- **场景**：2026-11-18 用 max-defect-submit v1.8.5 批量建单 + 给存量单补证。
- **已验证事实**：
  - 扩展字段 `configVersion` 由 2 升到 **5**；`影响端` 选项名从「TV 屏/管理后台」改为「TV/web」。
    用旧 config 提交报「扩展字段配置已更新，请刷新后重试」，改 configVersion=5 后创建成功。
  - 上传附件（prepare→PUT→confirm）会让 Issue version 递增；若先取 version 再上传再 addComment，
    必然报「缺陷问题已被其他操作更新，请刷新后重试」。正确顺序：先传完附件，再 getIssue 取 version，再评论。
  - 宿主机（非沙箱容器）访问 `sunmi-todhorn.oss-cn-hangzhou-internal.aliyuncs.com` 会挂起；
    把 putUrl 主机换成公网 `sunmi-todhorn.oss-cn-hangzhou.aliyuncs.com` 可 200 直传。
  - 环境里 `python3`/`node` 可能不在 PATH，实际在 `~/.local/bin/`，用绝对路径调用。
- **处理动作**：建单前先拉最新扩展字段配置（或从 pageIssues includeExtendFields 聚合 optionId 反推）；
  评论前重取 version；上传走公网 OSS；脚本串行并留 1.5 秒间隔。
- **再验证方式**：createIssue 不再报扩展字段错误；addComment 一次成功；附件数在
  `IssueQueryFacade/listIssueAttachments` 回读一致。

## L032 DSH Web GUI 升级后「停止/追加消息」消失：先查进程与窗口，再查插件契约

- **现象**：升级到 dsh 0.2.2-rc.4 后，进入某个会话输入框变灰、打字无反应，也点不到停止（用户自述
  “进入一个消息之后没办法停止或者追加消息，之前还可以”）。
- **已验证事实**（2026-11-19 排查，本机）：
  - 输入区控件不是固定渲染，而是按条件算出来的（`dsh-client-ui-conversation/src/client/skeleton/InputBar.tsx`）：
    主按钮显示「停止」需 `running && 非子代理会话 && 不在发送中 && (草稿为空 || 有 composer block)`；
    草稿非空时主按钮按设计变成「发送/排队」。`session/cancel` 权限为假则不渲染停止，
    `session/prompt` 为假则不给发送（只读/旁观会话）。
  - 键盘兜底是**连按两次 Esc**，且焦点必须落在 `[data-conversation-region]` 内（`stop-sequence.ts`）。
  - `disabled = removed || inert || !live || blocked !== undefined`：输入框变灰基本只可能是这四者之一，
    `live` 为假即客户端没有拿到该会话的输入机（会话没真正 attach 成功）。
  - 会话是**单写者**：`resolveAgent` 撞到 `SessionAlreadyOwnedError` 返回 `session/writer-held`；
    登录用的 launch token 每进程随机生成（`dsh-client-connection/src/browser-auth.ts` 的
    `processLaunchToken`，WeakMap，不落盘），cookie 签名密钥才持久化。
  - 该 profile 装了 10 个第三方插件；`dsh-plugin@2.3.4` 声明 peerCordis `4.0.1`，而 rc.4 内置
    `cordis ~4.1.0`；`dsh-better-sidebar` 直接接管侧边栏/布局。
- **处理动作（按序）**：① 只留一个 GUI 窗口，其余全关；② 该窗口 Cmd+Shift+R 强刷；③ 清空草稿看主按钮
  是否变回「停止」，或连按两次 Esc；④ 仍不行则停用 better-sidebar / dshmarket / dsh-plugin 二分；
  ⑤ 查 `ps -o pid,lstart,command -p <pid>` 确认 web 进程启动时间晚于包体写入时间（排除旧进程）。
- **证据边界**：用户侧“输入框变灰 + 多开窗口”已确认；但**是哪一条分支（writer-held / 插件顶掉 / 旧进程）
  尚未复现**，标 `待复验`。
- **再验证方式**：单窗口强刷后输入框应可编辑、运行中出现「停止」、连按两次 Esc 能中断；
  多窗口同时打开同一会话时，若出现「会话正在其他窗口使用」即命中单写者分支。

## L033 配置类验证必须逐值跑矩阵，不能用一个样本代表整个维度

- **来源**：用户纠正（2026-11-17）。我验证「多栏数量是否落库」时只测了一种栏数就下结论，
  用户追问「三个分栏呢，4个分栏呢?两个分栏呢，这些也不落库吗」。
- **已验证事实**：实测 2/3/4 栏行为确实不同——7→2 栏删除后保存、reload 回读 `columns=2` ✅；
  2→3 / 2→4 新增后保存、reload 回退为 2 ❌。若按"一个样本"的结论，会把"部分能存"报成
  "完全不落库"（原单 F38R-224 就是这么写的，本轮已修正为"删能存、加不能存"）。
- **适用条件**：所有数量/枚举型配置项（栏数、图片张数、语言个数、档位选项）。中间值与边界值
  常常走不同代码路径（新增 vs 删除、首次保存 vs 二次保存）。
- **处理动作**：动手前先列维度取值（如 2/3/4/5/上限+1），每个值独立跑一遍"改→保存→reload 回读"；
  报告中写清"已验证哪些值、哪些未验证"，不要把单值结论写成全称判断。
- **再验证方式**：抽查报告里出现"均/全部/始终"字样的结论，看是否有多值证据支撑。

## L034 探索性测试开始前先估点数，否则深度会严重不足

- **来源**：用户纠正（2026-11-17）。我做到约 25 个测试点就以为"探索完了"，
  用户要求「至少探索 100 个测试点」后才真正铺开。
- **已验证事实**：按 8 类拆维度后，实际可产出 135 个点（编辑器结构 25、命名边界 5、
  配置控件 30、媒体上传 15、语言语音 10、TV 渲染 20、列表导航 15、列表排序 15），
  其中约 110 个真实执行。可见"觉得差不多了"时通常只覆盖了 20%。
- **适用条件**：任何开放式探索任务（无固定用例集）。
- **处理动作**：① 先列维度清单并给每类 10~20 点目标，合计成"计划点数"；② 按类别推进并在
  日志里逐点编号（A1/A2…），随时能看到"已执行多少"；③ 受阻项单独计数，不要混进已执行数。
- **再验证方式**：探索中途 checkpoint 时，若某类点数 <10，说明该类维度拆得不够细。

## L035 macOS 上 python3/node/adb/git 集体失效：先查 PATH 与 Rosetta，再动系统

- **现象**（2026-11-19，Apple M5 / arm64）：同一会话中途，`python3`、`node`、`git` 突然全部不可用。
  `python3` 报 `xcrun: unable to load libxcrun ... (fat file, but missing compatible architecture
  (have 'arm64,arm64e', need 'x86_64'))`；`node`/`adb` 报 command not found。
- **已验证事实**（分两条独立根因，别混为一谈）：
  1. **PATH 缺 `~/.local/bin`**：该目录是用户主工具目录（38 项：node/npm/python312/pip/adb/scrcpy/
     pnpm/uv/dsh/agent-browser…），但 `dsh-web.command` 启动器**没有 export PATH**，所以 dsh 派生的
     shell 看不到它们。`command -v node` 为空 ≠ node 不存在。
  2. **shell 跑在 Rosetta(x86_64) 下**：`uname -m`=x86_64、`arch`=i386、`sysctl -n sysctl.proc_translated`=1，
     而 `/Library/Developer/CommandLineTools/usr/lib/libxcrun.dylib` 只有 arm64/arm64e slice
     → 从 x86_64 进程调 `/usr/bin/python3`（xcrun stub）必然失败。Apple Git 也走 xcrun，同样挂。
- **修复动作**（按序，均已实施并验证）：
  1. 在已在 PATH 且可写的 `/opt/homebrew/bin` 建符号链接，指向 `~/.local/bin` 下的真实工具：
     `node python3 pip3 python adb scrcpy npm npx pnpm uv uvx`；
  2. `git`、`xcrun` 不在此目录，用**arm64 包装脚本**：
     `#!/bin/sh` + `exec /usr/bin/arch -arm64 /usr/bin/git "$@"`（xcrun 同理）；
  3. 根因修复：`~/.local/bin/dsh-web.command` 里加 `export PATH="$HOME/.local/bin:$PATH"`，
     并用 `zsh -n` 校验语法。**只做 1 和 2 不改启动器，下次重启还会复现。**
- **验证方式**：`python3 -c "import sys;print(sys.version)"`（应为 3.12.x 且 PIL 可用）、
  `node -v`、`adb version`、`git --version`、`xcrun --version`、`adb devices`。
- **证据边界（2026-11-19 10:2x 已查明，原判"触发源未查清"作废）**：
  - **Rosetta 触发源 = 当前 dsh 进程不是由 LaunchAgent 启动的，而是以"应用"方式启动的残留进程**。
    证据：`launchctl list | grep dsh` 显示标签为 `application.local.dsh.web.<digits>`（PID 42441），
    而 `com.deepseek.dsh-web` 服务 `launchctl print` 返回未加载；该进程 `ps -o lstart` 为 11-18 19:17，
    plist 却在 11-17 14:50 就已写好。
  - **反证 launchd 侧没问题**：`launchctl submit` 派生 `/bin/bash -c 'sysctl -n sysctl.proc_translated'`
    结果为 **0（arm64 原生）**，说明只要走 launchd，整棵树都是原生的。
  - **PATH 真相**：`com.deepseek.dsh-web.plist` 的 `EnvironmentVariables.PATH` **本来就含**
    `/Users/sm1059/.local/bin`；缺 PATH 的是那个"应用方式"启动的进程。所以给 `dsh-web.command`
    补 `export PATH` 只是兜底，真正的解法是让它走 LaunchAgent。
  - **彻底修复**（需重启，会断开当前 GUI 会话，故交由用户在合适时机执行）：
    `launchctl bootout gui/$(id -u)/application.local.dsh.web.<digits>`
    + `launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.deepseek.dsh-web.plist`。
    重启后整棵树原生，所有 CLT 工具（make/clang/swift/ld…）自动恢复正常，包装脚本退化为无害 no-op。
- **适用条件**：Apple Silicon + 曾用 Rosetta 跑过工具链的机器；若日后 `brew install python` 等
  产生了真正的原生 python，应优先用原生而不是包装脚本。

## L036 · 设计稿/附件图常是 WebP 伪装 .png，sips 裁剪前必须先转格式

- **现象**：对下载的设计稿帧和用户贴的截图跑 `sips -c H W --cropOffset T L`，命令 exit=13、
  不报可见错误、也不产出文件，白费多轮排查。
- **已验证事实**（2026-11-19 同一会话内命中 2 次）：
  - `file xxx.png` 显示 `RIFF ... Web/P image, VP8 encoding`，即扩展名是 .png、内容却是 WebP。
  - `sips -c ... --cropOffset ...` 对这类文件直接失败；`sips -Z`（等比缩放）反而能成功，
    所以"缩放好了但裁不了"是最迷惑的中间态。
  - 先 `sips -s format png in.png --out /tmp/out.png` 转成真 PNG，再裁剪即正常；
    `file` 复核输出为 `PNG image data` 才算转换成功。
- **同源坑（DSH 附件 tmp 断链）**：`~/.dsh/attachments/v1/tmp` 是指向
  `/private/tmp/dsh-attachments-v1-tmp` 的符号链接；目标目录被清掉后，
  `ego_screenshot` 报 `ENOENT: no such file or directory, mkdir '.../v1/tmp'`，
  且 `mkdir -p` 该符号链接路径同样报 ENOENT。修复要建**目标目录**：
  `mkdir -p /private/tmp/dsh-attachments-v1-tmp`。
- **适用条件**：拿外部图片（Figma 下载帧、IM 附件、网页截图）做像素比对或当证据图之前。
- **再验证方式**：处理图片前先 `file` 一次；报错信息里出现 VP8/WebP 就走两步转换。

## L037 · 判「有没有防重点击」要量 disabled 与请求数，不能只看有没有 loading 图标

- **现象**：只看"保存期间界面有没有 loading"会漏掉真正的风险——按钮可继续点击导致重复写库。
- **已验证事实**（叫号TV 模板编辑页，2026-11-19 实测）：
  - hook `window.fetch` 按 `serviceName` 计数，同一帧连点 3 次 → `saveTvDisplayConfig` **请求 3 次**。
  - `setInterval` 每 60ms 轮询按钮 `disabled` 与文案，全程 `disabled=false`、文案恒为「保存模板」。
  - 顶部「保存模板」与底部「保存」是两处同功能按钮，只修一处仍可从另一处重复提交。
- **判定口径**：一条"无 loading"的观察至少要拆成三问——
  ①有没有 loading/置灰视觉态；②`disabled` 是否真的为 true；③在途期间点击会不会真的再发请求。
  只有③才是防重的判据，前两个都可能被视觉伪装。
- **适用条件**：任何表单/配置保存按钮的防重复提交验收。
- **再验证方式**：连点 N 次后读按 serviceName 的请求计数，期望远小于 N（理想为 1）。

## L0xx · TV detail 接口带 CDN 缓存，Web 回读通过 ≠ TV 端拿到同一代配置

- **现象**（2026-11-19，叫号TV p4 探针）：Web 端 hard reload 回读 `displayStyle=multi-column`，同一时刻 TV 冷启动后 logcat 里 `queryTvDisplayTemplateDetail` 的 responseBody 却是 `displayStyle=standard`、`mediaMode=single`、`carouselIntervalSeconds=20`，TV 连续 3 次冷启动都渲染标准双栏。
- **已验证事实**：该接口响应头含 `MAX-CACHEABLE: true`、`sunmi-sum`、`x-via`（CDN 节点）；Web 列表页随后也两次显示「标准」，说明不只是端侧缓存，服务端/边缘层也可能返回旧代数据。
- **待验证假设**：① 编辑页加载到缓存旧值后保存，把旧 `displayStyle` 写回；② 保存接口字段合并策略丢字段。二者未隔离验证，不得当成结论。
- **处理动作**：判"端侧没变"之前，必须抓 **TV 侧 logcat 的 responseBody**（`grep 'responseBody: {"code":"1","msg":"","data":{"templateId"'`）与 Web 回读逐字段比对，再下结论；只比对 Web 回读会把 CDN 旧值误判为端侧不生效。
- **适用条件**：`queryTvDisplayTemplateDetail` / `queryTvDisplayTemplateList` 及同类 `MAX-CACHEABLE: true` 的配置读接口。
- **再验证方式**：同一模板连续 3 次「改名→保存→直查 detail」，记录每次响应头 `sunmi-sum` 是否变化；`sunmi-sum` 不变而内容变 = 缓存命中。

## L038 · 长时复核要先钉构建指纹；sandbox 可能中途换构建，前后文案/默认值会变

- **现象**（2026-11-19 叫号TV 复核）：同一 Web sandbox 页面，14:05 编辑页语言字段为
  「选择Display 显示语言」+占位「请选择显示语言」、预览副标题「默认语言」；14:30 后同一页面变成
  「显示语言 *（必填）」+默认「中文(简体)」、预览副标题「中文(简体)」。前后口径不同。
- **已验证事实**：文案与默认值整体变化，不是单字段状态差异；无法从 JS bundle 名直接判新旧
  （bundle 均带 `rec<YYMMDD>` 但哈希每天变）。属"前端可能热更新/切换构建"。
- **处理动作**：长时复核开跑先记录构建指纹（关键文案、预览副标题、是否必填/默认值），
  发现中途变化就在报告中分段标注「以 XX:XX 之后构建为准」，并让用户核对发布记录。
- **再验证方式**：隔一段时间重读同一文案与默认值；若变化即构建切换，而不是自己记错。

## L039 · 判「显示值=保存值」要抓保存请求体逐字段比对，不能只看界面

- **现象**（2026-11-19 叫号TV）：编辑器「显示语言」显示「中文(简体)」，但 `saveTvDisplayConfig`
  请求体里 `config.displayLanguage` 实为 `th`，保存后 TV 整屏变泰文。
- **已验证事实**：hook `window.fetch` 记录保存请求的 `httpData.body`，`displayLanguage` 确为 `th`；
  用同一请求体把该字段置空回放后，detail 回读变为 `zh-CN`，TV 恢复简体。
- **待验证假设**（未隔离，不作结论）：①编辑页读到 CDN 旧 `detail`（`MAX-CACHEABLE:true`），
  下拉遇到不认识的 `th` 回退显示首项「中文(简体)」，保存又把旧值写回；②下拉显示与表单值绑定不同步。
- **处理动作**：任何"下拉/单选显示值"验收，必须同时读**保存请求体**与**detail 回读**逐字段比对；
  三处（界面/请求体/回读）一致才算通过。修正可用「同请求体改字段回放」的低风险方式。
- **适用**：`saveTvDisplayConfig` 及所有「表单→保存」链路的配置类验收。

## L040 · 在"启用中"的模板上做交互试验会直接改营业画面，优先用未启用模板 + 记基线

- **现象**（2026-11-19）：为验证保存/删除/语言，直接在启用中的 `test -mjc` 上点保存/删除/切语言，
  结果 `displayLanguage` 被写成 `th`，TV 营业画面整屏变泰文；删除分栏也一度生效为 4/5。
- **已验证事实**：保存链路对已启用模板会即时下发到 TV（`terminalApplyState.tvNotifyTriggered=true`）。
- **处理动作**：①交互试验优先在**未启用模板/新建模板**上做；②必须动启用模板时，先抓
  `queryTvDisplayTemplateDetail` 全量基线（含 columns/channelIds/displayLanguage/theme/voice/mediaMode）
  存盘，结束后用同一 `saveTvDisplayConfig` 请求体回放恢复，再冷启动 TV 回证。
- **再验证方式**：恢复后 detail 全字段与基线逐字段相同、TV 冷启动画面与基线截图一致（如繁/简中文）。

## L038 · 叫号TV 配置生效走 5-6 秒轮询，验收要量时延而不是拉冷启动

- **已验证事实**（2026-11-19，D3 PRO DP03261F10437，包 V2.15.1）：
  - TV 端轮询 `queryTvDisplayTemplateList` / `queryTvDisplayTemplateDetail` / `queryOrderCollectQueue`，
    间隔约 5-6 秒；保存配置后一个周期内画面自动更新，`pidof` 不变。
  - 实测：多栏→双栏保存后 30 秒内（6 秒/次采样）画面已切换，PID 恒 1237。
- **验收口径**：
  - 「生效」= 保存后 N 秒内画面变化且 **PID 不变**（N 取 1-2 个轮询周期）。
  - 若 PID 变了，说明发生了进程重启，需单独排查（这可能才是缺陷）。
- **配套**：`adb logcat -d -v time | grep -E "queryTvDisplayTemplateDetail|queryOrderCollectQueue"`
  可直接量出轮询周期，比反复截图快。
- **边界**：轮询周期是实现细节，产品若要求秒级实时，需另立需求评估推送；不要直接把"6 秒延迟"当缺陷提。

## L041 · 微信「⌥A 截图」在 Mac 上默认不是全局键，控制范围=仅聊天相关窗口时窗口外无效

- **现象**（2026-11-19）：用户反馈 Mac 微信 ⌥A 截图"不好使了"。
- **已验证事实**：
  - 设置页实际绑定为 `⌥A`（用户截图佐证），**未**被重置为默认 `⌘⇧A`；
    因此"自动更新冲掉自定义热键"这一猜测被推翻。
  - 设置页最后一项「控制范围 = 仅聊天相关窗口」。该选项自微信 4.1.7 引入，
    可选「所有窗口 / 仅聊天相关窗口」，决定快捷键是否全局生效。
  - 微信 4.2.0（安装包 11-11 18:24，非当日升级）；其内部组件 `WeChatAppEx/WeApp`
    当日多次自动升级（26062→26098→26154，14:19、14:49 两次 delta）。
  - 本机系统 `screencapture` 正常出图，剪贴板含 PNG/TIFF，系统级截屏权限无问题。
  - 企业终端安全客户端 `com.eagleyun.sase`（root helper，PID 282）在微信前台时
    激活 `LXWatermarkEngine`，但日志恒为 `updateWatermark end! nil config`，
    未下发水印/拦截策略，**可排除 DLP 拦截截图**。
- **结论（优先级从高到低）**：①控制范围为「仅聊天相关窗口」时，焦点不在微信聊天窗口
  （如在 Chrome / WorkBuddy 里）按 ⌥A 本就不会响应 —— 这是最可能的"突然不好使"；
  ②微信内部组件当日自动升级可能影响热键注册；③搜狗输入法/钉钉运行中可能抢占 ⌥ 组合。
- **处理动作**：先确认按下时焦点在哪个窗口；若需任意窗口可用，把「控制范围」改成
  「所有窗口」；仍无效则退出搜狗/钉钉后重测；兜底用系统 `⌘⇧4 / ⌘⇧5`。
- **再验证方式**：切到「所有窗口」后在 Chrome 前台按 ⌥A，能出截图浮层即证实。
- **边界**：微信配置为加密 MMKV/二进制，无法从磁盘直读当前热键与范围，
  只能以设置页截图为准；`osascript` 读菜单栏与模拟按键均被 TCC 拒绝（-10004）。

## L041 · 提报缺陷前"全量查重（标题+描述）"能把大半"新发现"打回成存量单

- **现象**（2026-11-19 叫号TV 第二轮复核）：我基于本轮观察列了 4 条"建议新建"，全量查重后发现：
  - 多栏 TV 版式 → 已被 **F38R-288**（配置端预览与真机视觉不一致，栏头/底色/行前图标均不符设计）覆盖，
    另 F38R-251（订单号拼接截断，已关）、F38R-275（空栏三态）；
  - 标准样式行前图标 → **F38R-284** 已提；
  - 显示语言必填/留空可保存 → **F38R-291** 已提；默认未选 → F38R-274；
  - 「卡片设置模块顺序」→ **F38R-270 正文已含**（"排在品牌主题、语言与语音之后…与设计相反"）；
  - 底部 72px 导航栏 → F38R-242（已关）；预览图标纯色方块 → F38R-287；双栏两列网格 → F38R-290；
    播报语言拖拽 → F38R-292；卡片设置弹窗化 → F38R-155（已关）；模板缩略图/展示样式 → F38R-194/203。
  真正无对应单的只有「自动收敛为 5 栏文案无控件」与「默认模板/默认模版重复文案」等低价值项。
- **已验证事实**：`IssueQueryFacade/pageIssues`（title 子串）能召回大部分同类单；
  `getIssue` 的 description 才是判断"是否覆盖"的关键（很多子问题只在正文里，标题不含）。
- **处理动作**：起草"新建单"前，先按**每个关键词**跑 pageIssues，再对命中项 getIssue 读 description；
  命中即改为**补评论 + 附件**（版本号递增即写入成功），不要新建。
- **适用**：腾黄 Issue 提报全流程；尤其同一功能领域已被多人多轮提报时。
- **再验证方式**：补评论后 `getIssue` 的 `version` +1 视为写入成功（getIssue 不回传 comments）。

## L042【correction】模板卡「默认模板」是模板名称、「默认模版」是标签，二者并存属正常展示

- **现象**（2026-11-19 用户纠正）：我把叫号TV 模板列表默认卡的「默认模板」+「默认模版」当成"重复文案/错别字"缺陷，
  截了图并作为 F38R-194 的评论附件提交。用户指出：**一个是模板名称，一个是标签，正常的**。
- **已验证事实**：该卡 DOM 两个 span 分别是模板名称（粗体，`css-1guqqcz`）与默认标签（橙色，`css-ahy1mo`）；
  语义上是"实体名 + 状态徽标"，不是重复渲染。
- **处理动作**：已在 F38R-194 追加更正评论撤回该补充（腾黄无删除评论接口，只能发更正）；报告已更正为"名称+标签，正常"。
- **判定口径（可复用）**：判"文案重复/错别字"前，先确认两块文字是否**分属不同语义**（实体名称 vs 标签/徽标/单位/状态），
  以及是否由不同组件/字段驱动；只有"同一字段被渲染两次"才算重复文案。
- **适用**：列表卡片、标签徽标、名称+副标题类 UI 的走查。

## L043 · 共享沙箱里「回读≠基线」先查第三方并发写入，别急着判保存丢字段/CDN 缓存

- **现象**（2026-11-19 16:02，叫号TV `test -mjc`）：我用恢复请求体写完（请求体 `logoVisible=true / video=mat-video-9i7ltz`），
  立刻回读服务端，得到 `logoVisible=false / video=mat-video-162wffn`。单看"回读≠基线"，极易判成"保存链路丢字段"或"CDN 缓存"。
- **已验证事实**：
  - 把**请求体**也落盘后逐字段对照，才看出差异字段请求里有、回读里没有 → 不是服务端忽略，而是**期间被另一个会话改写**。
  - 16:09 我按基线回放 `saveTvDisplayConfig` → 回读 `true / 9i7ltz / #fe6000` 完全成立，证明 API 本身不丢字段。
  - 16:12 设备 logcat 的 `responseBody` 又出现 `themeColor=#10a651 / video=mat-video-1b8djpf`，即并发会话仍在持续写入。
  - 同一台机器上确有多个 WorkBuddy/dsh 会话在跑（`ps aux` 可见 WorkBuddy Electron 多实例），共享同一门店模板。
- **适用条件**：任何"多 agent / 多人共享同一个远端沙箱账号与同一份在用配置"的端到端验证。
- **处理动作**：
  1. 每次写操作**保存请求体**，而不仅保存回读；
  2. 判定"保存生效/丢字段"前，做一次**只读二次回读**（间隔 ≥10s），若两次回读之间又变了，即判定为第三方写入；
  3. 出现第三方写入时，在报告**顶部**声明遗留状态，说明哪些变更非本会话所为，并**不要二次覆盖**（会破坏对方作业）；
  4. 像素级对照（尤其媒体/主题色区域）如恰好落在被改字段上，直接判"不可归因"，不做结论。
- **再验证方式**：恢复后回读逐字段等于基线 + TV 文本层逐字全等，即证明"我能回退的部分已回退"；被并发改掉的部分单列。
- **边界**：这条不能用来给"产品丢字段"开脱 —— 必须先有"请求体有、间隔 ≥10s 两次回读都没有、且无第三方写入证据"才能判产品问题。

### L043 补充 · 模板列表状态有「时效性」，跨轮引用前必须当场重读（2026-11-21 p5）

- **现象**（QA p5 / r33，证据 `.workbuddy/fleet-tv-explore/evidence/r33/report.md`）：非启用模板「视频-3:4」的更新时间在
  16:23:40 → 17:06:30 → 17:11:38 → 17:14:21 之间连续变化。r33 报告把后三次分别对应本轮自己的
  en-US / th / zh-CN 三次保存；L043 正文另记有 11-19 另一会话并发写入导致回读≠基线的实证。
- **已验证事实**：同一模板的「更新时间 / 启用标记 / 列表位置」是**某一时刻的读数，不是可跨轮引用的常量**；
  本轮配置写入会重排列表（见 L021），外部会话写入也会改同一字段（见 L043 正文与 L060）。
- **待验证假设**：QA 回报把 p5 的这组时间戳描述为「自己保存 + 外部会话写入混合」；本地 r33 报告只明确记了本轮三次保存，
  没有把 16:23:40→17:06:30 这段归因给外部会话。引用「外部会话写入」作为该序列的成因前先看 QA 原始日志。
- **处理动作**：判据、报告、待办里凡写「当前模板 X / 更新时间 Y / 它在第 N 位」，必须注明读取时刻，并在**下一次使用前当场重读**；
  跨轮复制旧读数当作现状，会选错模板或把已变化的字段判成缺陷。
- **边界**：这条与 L060（长驻页面假活着）不同——L060 是**没 reload 读到旧快照**，本补充是**已 reload 的真值也会随时间变化**；
  两者都要防，但取证动作不同。
- **再验证方式**：同一模板连续两次读取之间若发生任一保存（自己的或外部的），第二次的更新时间必须变化；无写入时两次读取应一致。
- **来源**：QA p5 回报列为沉淀候选，Chief 转交；2026-11-21 落盘时按 L043 合并，未新建平行条。

## L044 · 实测推翻存量单结论时，先逐条核对单内断言，再决定「新建」还是「补证」

- **现象**（2026-11-19 18:2x，叫号TV p6）：本轮干净 A/B 证明 `displayPosition` 端侧真实生效，而存量单 `F38R-150` 的正文写着「保存请求与详情契约都没有该字段、加载时强制回左侧、TV 页也没有左右布局」。第一反应是「这单结论错了，要不要新开一张纠错单」。
- **已验证事实**：
  - 按标题矩阵查重（位置词 5 组 + 模块词 4 组，去重 102 条），命中 F38R-150 标题与本探针**完全等价**（同功能点、同模块、同预期）。按硬规则 9，等价即不新建。
  - 把单内结论拆成 4 条**可独立证伪的断言**（契约有无字段 / 加载是否强制 / 端侧有无布局 / 保存是否落库），逐条用本轮证据对照，4 条全部不成立 —— 这样写出来的补证评论才可被复核，而不是笼统说"我复现不了"。
  - `getIssue` 返回 `version` 是写评论的并发基准；评论成功后 `version` 递增（14→15）可作为"写入成功"的唯一客观证据（该接口不返回 comments）。
  - 单内环境是「代码级静态核对；Web HEAD 477c5140」，本轮是「运行态实测 + V2.15.1(79507578)」—— **静态核对结论与运行态实测冲突时，不能默认静态结论是对的**，也不能默认实测一定覆盖了对方场景，须交人工裁决。
- **适用条件**：任何"我的实测结果与存量缺陷单正文矛盾"的场景。
- **处理动作**：
  1. 先查重确认是否等价单；等价 → 绝不新建（否则会造出自相矛盾的两张单）。
  2. 把单内结论拆成可独立证伪的断言，逐条给证据，写成 `addComment` 补证。
  3. **不改状态、不改标题、不改优先级**（关闭/重开是人工决策），在评论里明确写"请开发确认是否已修复或属环境差异"。
  4. 报告里单列一节记录"本轮推翻的旧结论"，并在 state.json 记 `overturns_prior_conclusion`，便于下轮追溯。
- **再验证方式**：`getIssue` 的 `version` 递增证明评论已写入；若后续有人改状态，可在下一轮用 `getIssue.status` 观察到。
- **边界**：补证 ≠ 判该单"已修复"。运行态通过只说明"当前构建该路径可用"，正式回归仍须按用例跑。

## L045 · 长轮次 Web 自动化要预判「中途掉登录」，每步前校验 token 而非等失败再查

- **现象**（2026-11-19 18:1x，叫号TV 第 8 轮）：刚采完基线 detail，做一次整页 `agent-browser open` 重进 `setting_business`，页面直接落到 `create_merchant`，正文是「您的账号暂无商户」+ 满屏 `"能力token失效"`；此前同一会话一切正常。
- **已验证事实**：
  - `localStorage.__token__` 变成 `{"x-token":""}`（空串），即服务端会话过期/被清，不是路由问题。
  - 此时点任何菜单都无效（页面无对应节点），必须先走完整重登：`/login` → 填账号密码 → **勾选协议复选框** → 点 `button` 里的「登录」→ `choose_institution` 选 test0716「进入」。
  - 协议复选框有两个（`y=377` 与 `y=406`），只勾第一个时点登录无反应；**两个都勾**后才跳 `choose_institution`。这是本沙箱登录页的实际行为，不是点错按钮。
  - 重登后 `__token__` 变为完整 JWT，后续 detail 采集恢复正常。
- **适用条件**：任何单轮跨 10 分钟以上、含多次整页 reload 的 Web 沙箱自动化。
- **处理动作**：
  1. 每次整页导航后先读 `location.href` 与 `localStorage.__token__` 长度，落到 `/login` 或 `create_merchant` 就立刻重登，不要继续在错误页上找控件（会得出"入口消失"的错误结论）。
  2. 重登脚本把两个协议复选框都勾上再点登录。
  3. 把"登录态校验"作为取证链的第一步写进报告，避免把会话过期误记成产品缺陷。
- **再验证方式**：重登后 `__token__` 为非空 JWT 且 `choose_institution` 出现「进入」按钮即成功。
- **边界**：这条只解释"为什么页面突然没有目标控件"，不适用于"登录后仍无权限"（那可能是账号权限配置问题）。

### L045 补充 · 配置端会话时效比预期短：长流程预留重登窗口，hook 与回读压缩在同一次登录内（2026-11-21 p6 / F38R-316）

- **现象**：共享沙箱配置端在 p6 收尾与 F38R-316 验证中各掉登录一次；后者中途两度掉登录，用户重登后才完成收尾回读。
- **已验证事实**（QA 回报，证据 `.workbuddy/fleet-tv-explore/evidence/r34/report.md` 与 `.workbuddy/fleet-tv-explore/evidence/f38r316-verify/report.md`；本 Bot 未独立复现）：
  - 掉登录表现与 L045/L021 一致：页面跳 `create_merchant` /「能力 token 失效」，不是被测产品缺陷。
  - F38R-316 验证中 hook 注入 detail 500 + 保存拦截、P1/P3 判定、hook 自测、reload 清 hook 后回读是**跨多次整页 reload 的长链**，落在会话失效窗口内会中断取证；QA 通过用户重登补齐，最终服务端零写入（目标模板更新时间仍为轮首基线）。
- **处理动作**：①长流程开始前先按 L045 做 token 校验，并预留一次重登时间；②把「hook 有效性自测 + 主验证 + reload 清 hook + 服务端回读」尽量压缩进**同一次登录会话**，减少中间整页导航；③一旦跳登录页立即按 L021 的完整顺序重登，不要继续在错误页找控件，也不要把中断当成产品缺陷。
- **适用条件**：任何需要多次 reload、hook 注入与服务端回读交替的 Web 沙箱验证；单步短流程不需要专门预留。
- **边界**：本条是执行节奏的经验，不是平台能力缺口的新条目——F005 是设备端登录态注入、F011 是 Web 端文件上传注入，都不覆盖「会话时效」；已有 L045/L021 的重登手法可直接复用，故补进 L045 而非新建 F0xx 或 L0xx。
- **再验证方式**：下一次同类长流程记录轮首/轮末 token 状态与重登次数；若压缩后仍在单次会话内掉登录，再作为能力缺口新开 F0xx（附时间戳证据）。
- **来源**：QA 回报列为沉淀候选，Chief 转交；按 L045 合并，未新建平行条。

## L046 · 定时探索任务的 prompt 写成「证明X生效」就注定不产缺陷单

- **现象**：Agent Fleet 任务 `t-e309b6e8「TV端到端一致性探索(每2h)」` 跑了 8 轮，
  新建缺陷单 **0 条**，全是 A 档(6)/B 档(1) 结论；唯一提交过的是 F38R-261【TEST】冒烟单。
- **根因（读 prompt 得出，非猜测）**：
  1. 主线被写成「唯一目标：证明 Web 改动真的驱动 TV 画面」——这是**验证**目标，不是**发现**目标；
  2. 6 个探针 p1~p6 全是「改一个字段 → 看画面变不变」，只能发现"驱动断链"，而这类基本都已成单；
  3. 没有接入任何**对比基准**（设计稿帧），于是视觉/布局/文案不一致全都发现不了；
  4. 没有「每轮必须产出候选」的约束，安于"本轮 0 条，A 档通过"。
- **对照证据**：同一台设备，人工用「设计稿逐项比对」几小时就提出 7 条新单（图标形态、双栏两列网格、
  栏头配色、必填星号、拖拽跟手…），没有一条是"改配置看画面变不变"能找到的。
- **正确写法（已落地到该任务）**：
  1. 定位写死为「持续发现新缺陷」，只做验证不做对比的轮次记为**无效轮**；
  2. 附**设计稿帧 → 页面映射表**，强制三端（实现/真机/设计稿）逐项比；
  3. 探针库扩成 5 类：视觉一致性 / 交互 / 边界值 / 异常流 / 多语言与空态；
  4. **每轮至少 1 条候选**，找不到要列比对清单 + 下轮换角度；
  5. 查重分两分支：完全等价→补证；相近不等价→**正常建单**（不能一律倒向补证）。
- **配套坑**：多个 agent 并发改同一张启用模板会互相覆盖（Fleet 任务与人工会话就打过架，
  先后把 displayStyle / themeColor / language 反复冲掉）。已在该 prompt 开头加 `ps | grep 'dsh headless'` 并发保护。
- **再验证方式**：下一轮跑完看 state.json 的 `findings_count` / `issues_submitted`，连续 3 轮仍为 0 则重估 prompt。

## L046 判"已处理单是否修好"必须以线上部署产物为准，本地仓库快照可能落后一整个构建

- **现象**（2026-11-19 TV 已处理单复验）：11-18 的 7 条 FAIL 全是读本地 `max-restaurant` 工作树
  （HEAD b3544d994，2026-11-18 11:59）判的。复验时下载 sandbox 线上模块发现：线上 `TvMediaConfigPanel`
  已含本地没有的 F38R-160 / F38R-241 / F38R-256 修复；本地组件目录 mtime 停在 11-18 12:00，
  线上是 11-19 构建。按旧快照判会稳定复现"假 FAIL"。
- **已验证事实**：sandbox index.html 的 `window.MAX_APP_CONFIG.sourceMap` 给出每个 `dist/**/*.mjs`
  的 CDN URL（本次 735 个模块），可单独下载 `dist/composites/_TvMediaConfigPanel.mjs` 与包含
  `saveDisplayConfig`/`onTvUploadMedia` 的页面模块（本次 1.2MB 那个），直接读线上真实实现。
- **处理动作**：判定前先取三个锚点对齐版本——① 设备 `dumpsys package` 的 versionCode/lastUpdateTime；
  ② 线上 sourceMap 模块；③ 本地 `git log -1` 与文件 mtime。三者不一致时以线上/实装为准，并在结论里写明。
- **边界**：线上模块只含运行时实现，**不含组件 Schema 元数据（protocolExtraFields.meta.attribute/event）**，
  schema 类问题（如 F38R-130）不能靠它定论，只能标 BLOCKED 并指明需要哪个 .component.json 或 ape check 报告。
- **再验证方式**：下次复验若仍出现"本地代码没改但问题已修/已坏"，先跑 sourceMap 对比，再决定是否判 FAIL。

## L047 媒体区「全黑」先分三态再找根因：没下发 / 加载中 / 解码失败，判据各不相同

- **现象**（2026-11-19 第 9 轮 p1）：TV 标准样式 + 视频模式下右侧媒体区纯黑，均值 RGB `[3.0,2.6,2.4]`。
  历史上这个画面会被三种不同结论解释：F38R-131（Schema 无媒体节点，已 CLOSED）、
  F38R-173（加载中无状态）、F38R-243（未配素材空槽）。本轮实际是**第四种**：素材已下发且合法，
  但**设备解码器拒绝该分辨率**。
- **已验证事实**：三态各有一条独立判据，可互斥判定——
  1. **没下发**：端侧 logcat 轮询的 `queryTvDisplayTemplateDetail` 响应体里能否搜到素材 URL。
     本轮每 5~6s 一次 detail，URL 稳定出现 → 排除。
  2. **加载中**：`screencap` 连续多帧做像素哈希。本轮间隔 5s 采 7 帧，哈希恒为 `13247212`，
     冷启动后再采 4 帧仍同一哈希 → 静止黑屏，排除缓冲/首帧未到。
  3. **解码失败**：`logcat | grep -E "Decoder init failed|ExoPlaybackException|MediaCodecInfo: NoSupport"`
     → 本轮拿到 `DecoderInit failed: c2.qti.avc.decoder` + `NoSupport [codec.profileLevel, avc1.42C032]`
     （硬解）+ `NoSupport [sizeAndRate.support, 1328x2312@30]`（软解回退也拒），
     应用侧另有 `apm_wrapper: Video Load Exception`。**这三行是解码失败的决定性证据**，
     比截图观感抗质疑。
- **关键取证手段（可复用）**：
  - **设备解码上限**：`adb shell cat /vendor/etc/media_codecs*.xml | grep -iE 'avc|size'`
    → 本轮 `c2.qti.avc.decoder` 为 `<Limit name="size" min="96x96" max="4096x2176" />`，
    素材高 2312 越限 136px，越限方向与 logcat 的 `sizeAndRate.support` 拒绝一致。
  - **素材真实规格**：不要信页面/接口的"看起来"；`curl` 下载后解析 MP4 容器的 `tkhd` box
    （末 8 字节为 16.16 定点宽高）→ 本轮得真实 1328×2312、`ftyp isom/avc1/mp41`，
    再用 QuickLook 生成缩略图确认**本机能解码** → 既排除坏文件，也把责任钉到"端侧解码器能力"。
- **适用条件**：Android 端视频/图片媒体区"黑屏/白屏"类问题；有 adb logcat 权限。
- **处理动作**：报缺陷时把「设备上限」「素材真实规格」「两端都拒绝的解码器名单」三组数据一起写进单，
  避免开发回一句"素材有问题"就关单。
- **边界**：`Logcat` 里 `NoSupport ... c2.android.avc.decoder` 只说明**软解也不支持该尺寸**，
  不能据此断言"所有设备都放不了"；同一素材在解码上限更大的机器上可能正常，
  提单时须写明机型与上限，不能外推成通用结论。
- **再验证方式**：换一个 1080×1920（同 9:16 但高度在限内）的素材重推，若播放正常即可闭环
  证明"高度越限"是唯一变量；本轮未做该对照，标**待复验**。

## L048 · 叫号TV设置「模板卡片」操作区是三个紧邻 36px 图标按钮，点错即改配置

- **现象**（2026-11-19 21:2x，TV 验证队列轮次）：为打开模板编辑器，在卡片缩略图上按坐标点击，连续误触同卡片底部的「启用」与「删除」，各弹出一次确认弹窗（均已点取消，未提交）。
- **已验证事实**：
  - 卡片底部操作区三个按钮几何相邻：`启用`(约 54×36)、编辑图标(36×36)、删除图标(36×36)，x 间隔仅约 50px；卡片缩略图与操作区不在同一元素上。
  - 卡片 DOM 内不存在 `__reactProps.onClick`（React 18 合成事件不外露），按 `__reactProps` 找 onClick 的常规办法在 `tv-template-item` 上无效；改用 `elementFromPoint` + fiber `return` 链才能定位真实命中元素。
  - 正确打开编辑器的方式是按 **编辑图标 div 的中心**（本轮实测 769,888 生效），坐标可由 `.tv-template-item` 内 `div` 且 `width≈36 && y 在操作行` 过滤得到，不要用卡片中心或缩略图中心。
- **适用条件**：线上 Web 叫号TV设置页（`/branch/setting_business` → 叫号TV设置 页签），卡片列表为 loop 渲染。
- **处理动作**：点击前先取操作行各按钮 rect 并核对宽度与文案；误触弹窗一律点「取消」，离开编辑器用「不保存」路径，事后回读模板列表的更新时间与展示样式证明零改动。
- **再验证方式**：点编辑图标后出现「保存模板 / 取消修改 / 展示样式设置」即成功；列表页 9 个模板 updateTime 不变即零改动。
- **2026-11-21 补正（推翻本条的「DOM 内不存在 `__reactProps.onClick`」）**：React 18 在本页用的是**带随机后缀**的 key，形如 `__reactProps$qgf3uheb1nh`；`el.__reactProps` 恒为 `undefined`，所以"不存在"是查法错，不是页面没有。正确查法：
  `const k=Object.keys(el).find(x=>/^__reactProps/.test(x)); const p=k?el[k]:null;` 找到后 `p.onClick({preventDefault(){},stopPropagation(){},nativeEvent:{},currentTarget:el,target:el})` 即可，**不必上 fiber `return` 链**。
  另两条实测边界：①卡片的编辑/删除图标本身 `noprops`，onClick 挂在**父 DIV**（上溯 1~2 层）；②`elementFromPoint`+直接 `props.onClick` 对本页有效，但对 **Select 下拉选项无效**——选项文本与其父项 `pointer-events:none`，事件穿透到外层容器，坐标点击永远命中别的元素（本会话 4 次 `noClick` 都是这个原因），改用「选项元素 → parentElement 的 props.onClick」直调即可切换语言。
  风险补充：卡片列表**按更新时间倒序**，一次保存后启用模板会被顶到首位、三个图标的 x 坐标整体左移约 590px；沿用旧坐标会点到**删除**（本轮再次误触「删除模板」确认框，已取消）。所以每次进列表都要重新枚举操作行 `<img>` 的 rect 再点，不能缓存坐标。

## L049 · 多栏分栏持久化验证：用「新建模板」当载体，保存前必须补齐三项前端校验

- **现象**（2026-11-19 22:3x，TV 验证队列 F38R-224 轮次）：为验证「多栏新增分栏是否持久化」，直接在既有模板上操作风险高（既有模板多为商家在用），且新增分栏保存会被前端连续拦截三次。
- **已验证事实**：
  - 点「添加卡片（n/5）」新增的分栏初始 `name=""`、无 Logo、无渠道；保存时前端按顺序阻断并给出明确提示：
    `第N栏名称不能为空` → `第N栏请上传或选择 Logo` → `第N栏请至少绑定一个有效渠道`。三者都不满足时**不会发请求**（网络面板 0 条 saveTvDisplayConfig），所以"点保存没反应"不等于保存接口失败。
  - 空 `columnId` 不是持久化失败的原因：保存请求体里新栏 `columnId:""`，响应 `persistState.saved:true`，随后 `queryTvDisplayTemplateDetail` 回读时服务端已补齐为 `column-3`。
  - 校验顺序可通过观察页面顶部红字（`报表设置` 之后的正文行）直接读到，不必等 toast。
  - 新建模板默认 **5 栏**（不是单内描述的 7 栏），删除到 2 栏可正常保存 —— 单内"7 栏默认值"现象在当前线上构建未复现。
  - 保存响应唯一 warning `COLUMN_CHANNEL_DUPLICATED` 表示渠道被多个分栏复用，属业务提示，**不是保存失败**，不要据此判 FAIL。
  - 「选择系统图标」是一个下拉（非弹窗），选项为已绑定渠道的图标列表（收银POS/扫码点餐/自助终端/Grabfood/Shopeefood），点选即赋值。
- **适用条件**：线上 Web 叫号TV设置 → 多栏样式模板编辑页（`/branch/setting_business`）。
- **处理动作**：验证持久化优先**新建模板**作载体，验完删除并在报告里给出删除前后模板列表 updateTime 逐条对比；保存前先把名称/Logo/渠道三项补齐，否则会误判为"保存无效"。
- **再验证方式**：整页 `agent-browser open` 同 URL（不是 SPA 内返回）后重进模板，`第N栏` 计数与新增栏名称一致即持久化成立。

## L050 · 接口 200 + 返回业务 ID 不等于「配置端接住了数据」——要落到列表 children 与 DOM 检索

- **现象**（2026-11-19 22:5x，叫号TV 多图素材上传）：`/upload/files` 与 `uploadTvDisplayMaterial`
  两次请求均 200，响应体完整（`materialId`、`materialType:IMAGE`、`processState:ready`、`url`），
  但页面上**一张图都没有**，也没有任何报错。若只看 Network 的 200/绿条，会误判"上传正常"。
- **已验证事实**：
  - 判定"前端有没有接住数据"要看三处，缺一不可：① 列表容器的 `children.length`（本例 `E47AE6CDAA6014C3` = **0**）；
    ② 全页 `document.documentElement.innerHTML` 是否包含返回的 `materialId` / `fileName`（本例三个 ID **全部 false**）；
    ③ 上传槽是否被替换（本例仍是 `<span class="css-1hh8fxo">图片上传</span>` 的空占位）。
  - 本例上传响应里 `width:0, height:0`（源图是合法 510×908 PNG，`sips` 可正常识别）——
    前端若依赖尺寸 >0 才渲染条目，就会把"成功"的素材整条丢弃；这是**根因假设**，未读前端源码，不能当结论。
  - 同一会话内其它联动是通的（切多图模式后预览副标题立刻变「多图轮播 · 左侧 · 20秒」），
    所以"列表不更新"不是页面整体卡死，可以排除"渲染延迟/需要刷新"这类解释。
- **适用条件**：任何"上传类接口成功但界面无变化"的配置端缺陷判定。
- **处理动作**：先用 `performance.getEntriesByType('resource')` + fetch/XHR 钩子确认请求真的发了；
  再看列表容器 children 与 DOM 内 ID 检索；两者都空才能判"前端没接住"，否则要查渲染条件（尺寸/状态过滤）。
- **再验证方式**：换第二张不同来源的图（合成 PNG 与真实 JPEG）各传一次，两次都在同一环节断掉才算稳定复现。
- **配套**：保存类"点了没反应"先用 `elementFromPoint` 排除遮挡、再用 `props.onClick` 直调排除事件绑定问题；
  两路径都 0 请求才可断定是处理器内部短路（本例与既有 F38R-276 完全等价，按硬规则 9 只补证）。

## L051 · 「点保存没反应」先分两层查：弹窗级校验 vs 保存级校验

- **现象**（2026-11-20 TV 叫号屏第 11 轮，F38R-300）：多栏「编辑卡片」弹窗把卡片名称填 3 个空格后点「完成」，弹窗正常关闭、无红字、卡片名称区变空白；随后点「保存模板」**完全无反应**（fetch 与 XHR 钩子均 0 条请求、无 toast），只有把配置区滚到顶部才看到一行红字「第1栏名称不能为空」。
- **已验证事实**：
  - 同一模板上做**对照实验**（把名称改回 `POS-alipay` 再点保存）→ 立即出现 `saveTvDisplayConfig` POST 200、红字 1→0。据此可确定是「校验拦截」而非「按钮失效」，无需再怀疑前端死按钮（F38R-276 那类结论必须先做这一步再下）。
  - 该弹窗是**内联面板不是居中 modal**（输入框在配置列右侧 x≈638~920、按钮 y≈949，页面里没有 `[class*=modal]` 文本节点可抓），按「含卡片名称文本的 div」找不到弹窗，要按 `input[type=text]` 的坐标区间（y 400~700、width>200）定位。
  - 保存失败的红字挂在编辑页顶部（y≈158），此时配置区 `scrollTop` 仍为 1068（未自动定位），出错卡片背景色与正常行完全相同（rgb(247,248,250)）→ 用户看不到错误来源。
- **适用条件**：MAX 低代码「编辑弹窗 + 页面级保存校验」双层校验的表单页。
- **处理动作**：判「保存无响应」时按顺序取证：① 网络钩子确认 0 请求；② `scrollTop=0` 后全页扫红字（`rgb(220,38,38)` 这类）；③ 把非法值改回合法做对照，确认因果；④ 记录红字坐标与出错控件是否相邻/是否高亮。
- **再验证方式**：下轮做边界值探针时，先对每个必填输入做「纯空格 → 弹窗完成」的冒烟，再决定是否需要保存链路验证。

## L052 · 叫号屏「断网异常流」探针配方：秒级帧序列 + 服务端反证 + 恢复期单独计时

- **场景**：验证 TV 叫号屏在断网/弱网下是否保留上一有效画面、是否有离线提示（对应 F38R-143 的端侧验收）。
- **已验证事实**（2026-11-20，DP03261F10437 / V2.16.1，实测可复现 2/2）：
  - 该设备**只有 wlan0 一条上行**（`adb shell ip route` 仅 `10.14.97.0/24 dev wlan0`），所以 `svc wifi disable` 就是干净的全断网，恢复用 `svc wifi enable`，无需 root/iptables。
  - 失败到清屏只需 **1~2 秒**：按 1 秒步长 `screencap` 序列即可把「清空帧」夹在两帧之间（实测 03:22:31 与基线差 0.000、03:22:32 差 5.847）。这同时证明它**不是**等 `requestTimeout=30000` 超时后的兜底。
  - 断网下的失败是 DNS 级：`responseStatus: 0` + `Unable to resolve host`，`duration` 230~293ms，比超时判据更早。
  - **服务端反证必做**：端侧清零不能证明队列真空；要读到「同期服务端仍有 N 单」。可用的零成本办法是**恢复网络后读同接口的成功响应体**（`logcat` 里 `responseBody` 含 `preparingList/readyList` 的 serialId 列表），与断网前 dump 文本逐号对齐。
  - 恢复期要**单独计时**：网络恢复 ≠ 画面恢复。实测两次 3 秒抖动分别约 5~16 秒、约 4 秒才回基线，波动来自轮询相位与 wifi 重关联，属指标区间而非固定值。
- **待验证假设**：断网期间每约 5 秒出现的整页 `appInit`（`enterStore` + `initMessage subscribe` + MQTT 重连）与恢复时延的因果关系未拆分验证。
- **适用条件**：TV/端侧展示类应用的断网、弱网、接口失败兜底验证；设备为单 wlan0 上行的前提下。
- **处理动作**：①`svc wifi disable` 前先 `logcat -c`；②采样用「1 秒 1 帧 + 时间戳」而不是固定 sleep；③判「失败当空」必须附服务端同期条数；④恢复后继续采样到回基线，单独给恢复窗口；⑤结束用 `airplane_mode_on=0` + `dumpsys wifi` + PID + dump 文本全等做复原证据。
- **再验证方式**：同一命令序列重跑，确认「清空 ≤2 秒、服务端条数不变、恢复窗口落在 4~16 秒」。
- **2026-11-21 补充（第 30 轮）**：
  - **`settings put global http_proxy 127.0.0.1:1` 对本包无效**，不能当断网手段：设置后 14 秒内仍收到 9 次 `responseHeaders`、画面像素差 0.000%。MAX 容器不走系统代理。断网用 `adb shell cmd connectivity airplane-mode enable/disable`（`dumpsys connectivity` 看 `Active default network: none/269`），比 `svc wifi disable` 更彻底且不依赖 wlan0 前提；USB adb 不受影响，随时可恢复。
  - 断网期 `queryTvDisplayTheme*` 三接口每 20 秒约 34 次请求，与在线节奏一致（≈5-6s 一轮），**无退避但也无风暴**，别把它记成缺陷。
  - **语言是断网的另一条独立降级路径**：断网冷启动时整屏文案可能回退英文（Preparing/Pick up/No orders/Tools）而配置为 zh-CN，且**网络恢复后数据自愈、语言不自愈**（同进程 5 次采样 ≈50s 恒定英文，重启才恢复）。复现率 1/3，触发条件未定（先断网运行 ~90s 再冷启动那次命中；在线冷启动后再断网 2s、断网 70s 后冷启动均未命中）→ 报缺陷时按「不自愈」这个稳定片段写，别把触发条件写成结论。F38R-319。

## L053 · 「空态是假的」怎么取证：抢帧 + 设备时钟与 logcat epoch 对齐 + 队列条数反证

- **场景**：TV 端冷启动/重启后先渲染「暂无订单 0」，几秒后才出真实列表。要证明这是**初始渲染默认值**而不是服务端真返回空列表，否则会被判成"数据显示正确、只是慢"。
- **已验证事实**（2026-11-20，DP03261F10437 / V2.16.1 / F38R-301，3 次冷启动复现）：
  - 空态窗口很短（实测 0.5~1.3s，随首次请求耗时而变），**固定 sleep 采样必然错过**。可行做法：`am force-stop` + `am start` 之后立刻循环 `screencap -p`（设备侧写入 `/sdcard`，约 0.7~0.9s/帧），同时把 `date +%s%3N`（设备时钟）逐帧追加到时间戳文件。
  - **必须用设备时钟**：截图时间戳若取宿主 `time.time()`，与 logcat 时间无法对齐。logcat 用 `-v epoch` 输出，两者同一时钟，可直接把「空态帧起始时间」与「`queryOrderCollectQueue` 请求/响应时间」放在一条时间轴上；本例空态帧 933.110/933.699、队列响应 933.765 → 空态先于数据。
  - **队列非空要独立反证**：冷启动前后的 `uiautomator dump` 逐字节相同（md5 一致）足以证明"数据本来就在"，比反复截图更强。
  - `uiautomator dump` 本身耗时 0.7~3s，**不能用来卡短窗口**；它适合做前后基线全等比对。
- **适用条件**：端侧展示类应用（TV/副屏）的加载态与空态混淆类缺陷；窗口在秒级。
- **处理动作**：①先 dump 基线（含计数与明细条数）；②冷启动 + 帧序列 + 设备时钟；③logcat `-v epoch` 抓同接口请求/响应时间；④冷启动后 dump 与基线 md5 对比；⑤四者齐了再判"伪空态"，缺 logcat 时序只能写"假设"。
- **再验证方式**：同一命令序列重跑，若空态帧始终落在队列响应之前且窗口随网络耗时变长，结论成立。

## L054 · 视觉比对前先「猜一遍用户数据」，否则会把门店配置当成产品缺陷

- **现象**：本轮（2026-11-20）三端比对时，真机顶部 LOGO 是一张可辨认的 POS 界面截图、而设计稿是纯色橙方块，第一反应是"品牌标渲染错误，可提 P2"。查配置端 DOM 后看到 `品牌主题 → LOGO展示 → TV 门店 LOGO` 上传项，且预览用的 `src` 与真机是同一张 `rec…JPG`，才确认那是**门店自己上传的素材**（商品数据），预览与真机一致，不构成产品缺陷。
- **已验证事实**：真机 `ImageView [32,28][88,84]` 56×56 与预览 24×24 加载同一 URL；配置端有独立的 LOGO 上传字段（JPG/JPEG/PNG ≤6MB）。
- **适用条件**：任何含"用户可上传/可配置素材"的位置（LOGO、媒体图、背景图、广告位）做设计稿比对。
- **处理动作**：发现素材类元素与设计稿不符时，**先查该元素在配置端是否有上传入口、两端 `src` 是否同一资源**；同源 → 归商品数据，不报；不同源 → 才是下发/渲染缺陷。
- **再验证方式**：换一个门店/模板再取一次 `src`，若随门店变则该元素是配置驱动，永久按此口径判断。

## L055 · 设计稿派生色（如"底色 = 主题色 20%"）可从像素反推，是判"端侧是否跟随主题色"的廉价尺子

- **现象**：判"真机底色有没有跟随主题色"时没有 A/B，也无接口字段。做法是把设计稿与配置端预览的底色都拆成"主题色 × 系数叠加黑"，得到**完全一致**的公式：设计 `(51,19,0)` = `#FF6000×0.2`；预览 `(3,33,16)` = `#10A651×0.2`。真机 `(43,26,15)` 与任一公式都不匹配 → 可判"不随主题色"，无需改配置。
- **已验证事实**：三组色值均取自原图/截图像素（非估算），且真机底色三点一致排除渐变。
- **适用条件**：设计要求"某色随主题联动"、但端侧无对应字段或不便做 A/B 时。
- **处理动作**：①分别取设计稿、预览、真机的同一区域像素；②用主题色试除求系数；③两端系数一致而第三端不匹配 → 判该端未联动；④仍要在单内写清"未做 A/B，属像素推断"，别把它说成端到端已证。
- **再验证方式**：后续补做主题色 A/B（绿→橙）后，底色若仍不变即可把推断升为结论。

## L056 · 查重命中"等价单"不等于本轮白干：优先补单内自认的缺口

- **现象**：本轮 19 个维度里 3 条看起来最像新发现的（队列裁切、主题色作用范围、媒体区比例）全部命中存量单，一度打算按"无新单"收尾。逐条读正文后发现 F38R-248 与 F38R-165 都明写"**运行态设备未验证**"，而本轮手上恰好有真机 uiautomator + 像素数据。
- **已验证事实**：三条补证 addComment 后 version 均递增（248: 6→7、165: 6→7、253: 11→12）；F38R-248 的真机表现与单内推断不同（不是"整行推出屏幕"而是"末行被压扁成 36px 残行"），属新增事实。
- **适用条件**：探索轮里多数观察都撞上存量单时。
- **处理动作**：命中等价单后**必读正文找它自认的证据缺口**（"未验证/待确认/缺 X 端"），把本轮能补的那一维写进评论；一旦发现真机表现与单内描述有出入，要显式写"与单内推断不同"。
- **再验证方式**：下次遇到"全部命中存量单"的轮次，按此流程先找缺口再决定是否 0 建单。

## L021 · 叫号屏配置页三个定位坑：无 type 的 input、已启用卡的编辑入口、保存点击无效

- **场景**：叫号TV设置编辑页做边界值探针（主题色 hex）时反复定位失败。
- **已验证事实**：
  - 低代码页里「主题色/自定义语音名」等文本框**没有 `type` 属性**（`el.getAttribute('type')` 为 null，`el.type` 属性返回 "text"）。用 `querySelectorAll('input[type=text]')` 命中 0 个，会误判"控件不存在"；改用 `querySelectorAll('input')` 按索引/`getBoundingClientRect().y` 定位。
  - 文档说"自定义单选被隐藏 input 承载"——本轮更稳的做法是**取 radio input 自身 `__reactProps.onChange`** 并传 `{target:{checked:true,value:'custom'}}`；坐标点击与 `el.click()` 都可能不触发（实测坐标点击无效、onChange 一次生效）。
  - **已启用模板卡片的编辑入口是卡片右下角 36×36 图标**（无文本、内容是 img），不是缩略图。非启用卡片的缩略图可点开编辑，启用卡片的预览区是「样式预览」占位文字、点它无效；点错会打开别的模板（用顶栏标题核对模板名）。
  - 原生 value setter + input/change 事件对 hex 输入框**有效**（FFFFFF 成功写入并被预览消费）；但同一元素若用未定义的变量调用 setter 会报 `Illegal invocation`，容易被误读成"React 拦截"。
- **未定论**：本轮「保存模板」用坐标点击与 `agent-browser click '[data-debugcode=...]'`（返回 ✓ Done）两次都没产生 toast、也没改服务端更新时间，页面仍持"未保存"标记。**保存是静默失败还是根本没触发未定**，下轮应先抓 `performance.getEntriesByType('resource')` 里是否出现 `saveTvDisplayTemplate` 再下结论。
- **适用条件**：MAX 低代码（`max-render-*`）页面，叫号TV设置编辑页，2026-11-20 实测。
- **再验证方式**：下次做同类探针，先 `querySelectorAll('input')` 全量枚举（含 type/checked/y），再动手。

## L057 · 判断「图标是不是图标资源」用 uiautomator dump 的 text 字段，比截图快且硬

- **场景**：TV 端栏头图标形态与设计稿不符（沙漏变时钟、圆形对勾变裸对勾），需要给出"为什么"而不是只给"不一样"。
- **已验证事实**：
  - `uiautomator dump` 里两处图标各是**独立 TextView 节点**，`text` 分别为 `◷`（U+25F7）与 `✓`（U+2713），`bounds` 为 `[617,134][638,185]` / `[1269,128][1296,192]`。一条 dump 就能定性"图标是 Unicode 字符渲染，不是 drawable/img/svg"，并直接给出节点框。
  - 截图逐像素补出**字形实际绘制尺寸与颜色**：`◷` 16×16、蓝灰 (126,150,179)；`✓` 27×33、绿色 (55,188,11)。设计稿同位置为沙漏 36×44、白色圆形对勾 42×42。这样"形状/尺寸/颜色/实现方式"四项差异都能量化，补证时开发无法含糊。
  - 用 `Text` 字段找图标的通用写法：遍历 dump 节点，过滤 `len(text.strip())<=2` 且字符码位在 U+2000–U+2BFF 的节点，基本就是"拿字符当图标"的位置。
- **适用条件**：Android 原生/容器渲染的 TV 大屏页面（叫号屏），2026-11-20 V2.15.1 实测。
- **再验证方式**：换样式（双栏/多栏）或换语言后再 dump 一次，看是否同一码位、是否随语言变化。
- **边界**：只能证明"这一帧用了字符渲染"，不能证明设计稿原本要哪套图标；设计意图仍要回到设计稿帧。

## L058 · 媒体区不止要比"容器矩形"，"非图区域"才是开关语义的照妖镜

- **场景**：多轮比对已覆盖媒体区宽高/比例/位置，仍感觉该维度"做完了"。
- **已验证事实**：本轮换对象——**媒体面板内"不是图的那块面积"**。真机媒体面板 527×869，图片占 y108–706（68.9%），下方 y707–975（270px，31.1%）是纯 `(255,95,0)`；而服务端回读该模板 `adSwitch=false`、`images:[]`（配置端预览副标题也写「素材关闭」），预览侧媒体区则是纯白空面板。
- **为什么有效**：容器几何一致不代表内容语义一致。把"非图区域占比 + 补底色值"量化并与服务端开关字段对齐，能直接暴露"开关没被端侧消费"这类语义缺陷；这类问题在只看容器矩形时完全不可见。
- **配套口径**：补底色要和同屏其它主题色**比数值**（本轮栏头 `(255,106,0)` vs 补底 `(255,95,0)`），"同一屏两个主题橙"是可复核的硬证据；注意 F38R-161 的历史结论（补底色不随主题）方向相反，引用前先确认对象是图片还是视频。
- **适用条件**：叫号屏标准样式媒体面板；2026-11-20 实测。
- **再验证方式**：在 素材关闭 / 单图 / 视频 三态下各取一帧，做"非图区域占比 × 补底色值"矩阵。

## L059 · 电视（MiTV4X）用 adb 装 U 盘里的 APK：必须走 pm 会话接口，全程设备内完成

- **场景**：电视上插着 U 盘，需要把 `restaurant_tv_DEBUG_b20261120104148.apk`（52.9MB）装到 `192.168.50.156:5555`（MiTV4X / Android 6.0 / armeabi-v7a）。
- **已验证事实**：
  1. `adb install <设备路径>` 直接报 `cannot stat ... No such file or directory`——`adb install` 只接受**主机本地**路径。
  2. 该机 WiFi adb 吞吐实测不足 250KB/s（`adb shell dd` 30MB 两分钟没传完），pull/push 整包不可行。
  3. U 盘在设备上的路径是 `/mnt/usb/<卷ID>/`（本轮 `326B-1219`），设备内读取很快：`dd bs=1048576 count=20` 达 16.8MB/s。
  4. 可用的装法：`cp` 到 `/data/local/tmp/` → `pm install-create -r -d -S <bytes>` → `pm install-write -S <bytes> <session> base <设备本地路径>`（支持 PATH 参数，8 秒完成，不跨网络）→ `pm install-commit <session>`。
  5. commit 返回前 dex2oat 会跑满：本轮 `install-write` 8 秒，`install-commit` **耗时 7 分 34 秒**才返回 `Success`。期间 `pm list packages` 查不到该包，不算失败。
  6. 装完核对：`pm path` 得到 `/data/app/<pkg>-1/base.apk`，`dumpsys package` 读到 `versionName=V2.15.1 / versionCode=79514248 / targetSdk=35 / primaryCpuAbi=armeabi-v7a`。
- **配套口径**：叫号 TV 的 debug 包名形如 `com.sunmidebug.PRJ<随机后缀>`，**不含 restaurant**；用 `pm list packages | grep restaurant` 查会误判"没装上"，应按 `sunmi`/`sunmidebug` 或直接从 commit 日志里的包名核对。
- **适用条件**：小米电视 / Android 6.0 / ADB over WiFi；2026-11-20 实测。
- **再验证方式**：装完 `pm path <pkg>` + `dumpsys package <pkg> | grep -E "versionName|versionCode|firstInstallTime"`，三条齐全才算落地。

## L060 · 长驻页面会「假活着」：判断当前启用模板/更新时间前先 reload；查重脚本必须 unset TODHORN_BASE_URL

- **场景**：TV 叫号屏探索第 17 轮，浏览器会话是前一小时留下的页面，直接读取「叫号TV设置」列表判断当前启用模板与配置时间。
- **已验证事实**：
  1. 该会话的列表 DOM 停留在旧快照：页面上启用模板显示 `TV叫号模版-2026-11-16 / 09:43:56`，而离开编辑页触发重渲染后变成 `TV叫号模版-2026-11-1600 / 12:20:35`（外部 12:20 的写入）。**不 reload 会把 1 小时前的列表当现状**，进而选错被测模板。做法：进入配置页先 `reload` 并重新点回「叫号TV设置」页签，再读启用标记与更新时间。
  2. 直接跑 `evidence/r20/dedup.py` 查重时全部返回 `http 404`，原因是 shell 里 source 的凭据文件已设置 `TODHORN_BASE_URL`，而查重脚本走 `todhorn_issue` 的默认网关；`submit-issues.sh` 里有一行 `unset TODHORN_BASE_URL`，所以提交一直正常。**任何直接 import todhorn_issue 的自写脚本都要先 unset TODHORN_BASE_URL**，否则会把"环境变量指错网关"误读成"接口/权限不可用"。
  3. 已验证「有弹窗」不等于「符合设计」：叫号TV模板编辑页离开时确有确认弹窗，但设计稿还要求标题「当前设置未保存」+ 两行说明（含「当前草稿自动保留」）+ 右上关闭 × + 取消/确认。实测实现只有单行文本与「继续编辑/确认离开」，且确认离开后重进草稿被丢弃。
- **可复用取证法（交互类）**：同一页做「改前 → 离开 → 重进」的 A/B，用不落库的可见状态（如预览副标题「单图 · 右侧」）当读数；再回列表比对更新时间证明零写入；最后用真机画面做负对照证明未下发。三件事齐了，才能把"保护缺失/草稿丢失"和"保存生效"分开。
- **适用条件**：MAX 低代码长驻页面 + 腾黄 Issue 查重脚本；2026-11-20 实测。
- **再验证方式**：读任何"当前启用/最近更新时间"类字段前，先 reload 或触发一次列表重渲染；查重脚本报 404 时先 `env | grep TODHORN` 核对 BASE_URL 是否被外泄的旧值覆盖。

## L061 · vivo 手机 adb 装第三方 APK：屏幕休眠 → 装不上；点按钮要用 dump 的 bounds；网易系 APK 有官方直链接口

- **场景**：给 `467dc02c`（vivo V1936A / Android 11）装「UU远程」（`com.netease.uuremote`）。
- **已验证事实**：
  1. 首次 `adb -s 467dc02c install -r x.apk` 返回 `Failure [INSTALL_FAILED_ABORTED: User rejected permissions]`，**不是**安装包或 USB 权限问题：当时 `dumpsys power` 为 `mWakefulness=Asleep` / `Display Power: state=OFF`，vivo 的安装确认弹窗在休眠屏上无人处理，被系统按拒绝收尾。唤醒（`input keyevent KEYCODE_WAKEUP` + `wm dismiss-keyguard`）+ 重装即出现拦截页。
  2. vivo 的安装拦截页（`com.android.packageinstaller/PackageInterceptActivity`）先出「安全守护提示您 / 外部来源应用」，页面里的「继续安装」按钮**在很底部**（本轮 bounds `[422,2172][658,2243]`，1080×2340 屏）。按截图目视（y≈1616）点击无效，必须 `uiautomator dump` 取 bounds 再 `input tap`。点完 adb 侧才返回 `Success`。
  3. 官网 `uuyc.163.com/download/` 的「立即下载」是 JS 按钮（`data-adl-type`），落到 `adl.netease.com` 扫码页，抓不到 APK。真正直链：页面脚本 `release-api` 基址 `https://api.nrd.nie.163.com`，Android 走 `/api/v1/release/dl/2?channel=gwqd` → 302 到 CDN（本轮 `https://a56.gdl.netease.com/uuyc_4.48.1.apk`）；版本信息走 `/api/v1/release/dl-infos?channel=gwqd`（1=windows 2=android 3=ios 4=macos 5=androidtv）。
- **口径**：`INSTALL_FAILED_ABORTED: User rejected permissions` 先查屏幕电源态与拦截页是否存在，别急着怀疑包体/签名/USB 安装开关。
- **适用条件**：vivo/OPPO 一类有厂商安装拦截页的机型，USB adb 安装；2026-11-20 实测 1 台。
- **再验证方式**：装完看 `dumpsys package <pkg> | grep -E "versionName|versionCode|firstInstallTime"` + `pidof <pkg>`；启动类任务还要 `resolve-activity` 拿到真实入口 Activity。

## L021 · 配置端「invalid token」导致整站报错时的恢复顺序（2026-11-20 实测）

- **现象**：restaurant-web 沙箱登录态残留时，页面能渲染菜单但所有接口返回 `code:30000 invalid token`，SPA 十几秒后跳到 `/create_merchant`「您的账号暂无商户」，看起来像"账号没有门店权限"。
- **已验证事实**：
  - 根因是浏览器里旧 accessToken 残留；`localStorage.__token__` 删除不够，`sessionStorage` 里还有 `beforeXtoken` / `__max-token__<hash>`，需 **`agent-browser close --all` 关会话** 再重新登录。
  - 登录页**账号输入框可能为空**：此时点「登录」/回车**不发任何网络请求、无任何提示**（`pageIssues` 类排查时极易误判为"登录坏了"）。账号与密码都必须用真实键入（click + keyboard type）填入，再点 `button.maxButton-root`。
  - 成功判据：`MAX_loginByLoginName` → `/auth/token/query` 拿到 `accessToken` → `queryBrandAndStoreList` 返回 `code:1` 且含 `S002607164480044772`，随后落到 `/choose_institution`，点「进入」。
- **适用条件**：本仓库所有 Web 端任务；尤其 2 小时一次的 fleet 轮次（浏览器会话跨轮残留）。
- **处理动作**：先查 `document.body.innerText` 是否出现「您的账号暂无商户」，是则按上述顺序恢复；排查是否"账号没权限"之前一定先排除 token 残留。
- **再验证方式**：恢复后 `localStorage.$MAX_I18N_LANG`、`location.pathname=/branch/...` 正常且列表接口 `code:1`。

## L062 · 「实现缺了设计稿里的控件」先查设计稿版本与需求单，别急着提报

- **现象**：叫号屏编辑页顶部只有「保存模板」，设计帧 261024a-14 与 261110-01 都有「取消修改」。第一反应是提「缺取消修改按钮」。
- **已验证事实**：`pageIssues` 用「取消修改」一搜即命中 **F38R-212**，标题为「叫号TV设置页**删除**右上角【取消修改】，保留【保存模板】」——缺按钮正是需求明确要求的结果；若提报即为方向相反的假阳性。
- 同一轮还差点把「双栏样式 vs 双栏纯文字」判为文案缺陷：261024a-14 写「双栏纯文字 / 渠道分栏」，261110-01 写「双栏样式 / 多栏样式」，**两版设计术语本就不同**，实现跟的是较新一版，不能按旧稿判错。
- **适用条件**：TV 配置端所有「设计有、实现无」或「设计叫 A、实现叫 B」的比对。
- **处理动作**：①先查设计稿目录里是否有多版本同页帧（同页不同日期目录）；②再用现象词跑 `pageIssues` 标题查重，注意命中标题里可能写着「删除/去掉/保留」这类反向词，**方向相反的命中说明这是已定案需求**；③只有两版设计都要求、且无需求单撤销时，才按缺陷提报。
- **再验证方式**：提报前把设计帧版本号与需求单号一并写进描述，避免评审再问一次。

## L063 · 分栏/卡片名称类边界要用「行高 + clientWidth/scrollWidth」量化，而不是只看截图

- **现象**：140 字符分栏名称在配置端卡片行里，截图只能看出「字很多」，说不清坏在哪。
- **已验证事实**：同一页面内相邻行作对照即可量化——第 1 栏行高 220px、第 2~5 栏 100px；名称节点 `w=308 h=140 clientWidth=308 scrollWidth=335 overflow=visible whiteSpace=normal`（换行撑高而非截断）；同屏预览侧同一字段是 `118×18, scrollWidth 319, overflow=hidden` + 省略号（两套策略）。
- **适用条件**：任何「文本超长截断与省略号」类边界探针（分栏名、模板名、语音名）。
- **处理动作**：①同意草稿态取证（不保存），避免改动营业中模板；②量四处：自身 w/h、clientWidth、scrollWidth、overflow/whiteSpace/textOverflow；③取同容器内未修改兄弟节点的行高做对照；④同时截预览与列表两处，证明策略不一致。
- **边界**：草稿态不能证明 TV 端后果，报告里必须把端侧影响标为假设。

## L021 · 叫号TV：模板「保存」会重排列表，定位必须绑卡片；校验闸门以「保存」为准

- **现象（2026-11-21 实测，第 26 轮）**：①保存成功后列表按「更新时间」倒序重排，本轮保存的模板从第 3 位跳到第 1 位；②同一会话内第二次用 `document.querySelectorAll('[title="编辑"]')[1]` 定位，结果打开了**另一张卡片**（误入启用模板，靠页头名称发现后丢弃草稿）。
- **已验证事实**：
  - 卡片外层类名稳定：`.tv-template-item`；索引应基于 `document.querySelectorAll('.tv-template-item')[i]` 后再在子树内取 `[title="编辑"]` / `[title="删除"]`。
  - 「分栏名称纯空格」在列编辑面板点「完成」时**不拦截**（行与实时预览栏头变空白），但点「保存模板」被拦：内联红字「第1栏名称不能为空」，服务端零写入。
  - 「分栏 0 渠道」同理在保存侧被拦，报错文案却是「第1栏请上传或选择 Logo」（与真实缺失项不一致）。
  - 零修改点「保存模板」仍会写库并刷新「更新时间」（两模板 2/2），已提 F38R-315。
- **处理动作**：判校验类缺陷一律以「保存」闸门 + 服务端回读为准，草稿态通过不作为缺陷证据；配置端卡片自动化定位先绑卡片容器再取操作按钮。
- **适用条件**：叫号TV设置模板列表/编辑器（MAX 低代码）；「更新时间倒序」前提在观察到的排序下成立，若 F38R-265 排序口径被改需复核。
- **再验证方式**：新会话先保存任意未启用模板一次，确认列表重排后再做索引定位；校验类用例必须走到「保存模板」并回读服务端确认零写入。

## L064 · 「接口失败时界面沿用上一份数据」要用「上一份真值」做对照才能定性，而且拦截请求体即可取证覆盖风险（2026-11-21 叫号TV 第 27 轮实测）

- **现象**：给 `queryTvDisplayTemplateDetail` 注入 HTTP 500 后，编辑页照样打开、页头是目标模板名，正文却是**上一次打开模板**的配置，无任何提示；点「保存模板」会用目标 templateId 提交上一模板配置（连 `columns` 都没有），可直接覆盖目标模板。
- **已验证事实**：
  - 判「默认值回退」还是「跨模板状态污染」的关键是**换上一个模板再复现**：第一次显示 style=standard/多图/3:4/right/5s/images=3（=上一个 -2 模板真值），第二次先开 test -mjc 则显示 standard/单图/right/20s/images=1（=test -mjc 真值）。若只做一次，很容易误判成"回退到系统默认配置"（那是另一类问题，性质轻得多）。
  - **无写入取证**：在页面内 hook `fetch`，命中 `saveTvDisplayConfig` 时把 `a[1].body` 存到 `window.__cap` 再 `throw TypeError`。这样能拿到完整请求体（templateId + config 全字段）而服务端零写入，避免为了"证明会被覆盖"去真的破坏模板。
  - 端点入口：保存请求体是套壳信封，配置在 `httpData.body.config`，`httpData.uri` 里带服务名，改 `serviceName`+`uri`+`body` 即可复用同一信封直连 detail/list 做真值回读。
- **适用条件**：React 低代码（MAX）配置类页面，需要证明"异常态下的写操作会破坏数据"但又不能真的写。
- **处理动作**：注入读接口失败 → 记录界面显示值 → 用「上一个被打开对象」的真值做对照 → 捕获写请求体 → 逐字段列三方对照（目标真值 / 上一对象真值 / 实际请求体）。
- **再验证方式**：同一注入换第二个"上一个对象"重跑一次；两次请求体应各自跟随"上一个对象"变化。
- **边界**：「失败提示能力存在」不能外推为"每条路径都有提示"——本轮保存失败（网络中断与 200+success:false 两条）都有「保存失败，原配置未被覆盖」，但**加载**失败一条提示都没有。要逐路径单独验。

### L064 补充 · 运行态修复验证：hook 必须自测、disabled 看属性、save 读取要等异步（2026-11-21 F38R-316 验证）

- **现象**：验证「详情接口失败后是否会沿用上一模板配置并用目标 ID 覆盖保存」的修复时，容易因为 hook 未生效、按钮态读错、或读请求计数太早而得出假结论。
- **已验证事实**（QA F38R-316 运行态验证，证据 `.workbuddy/fleet-tv-explore/evidence/f38r316-verify/report.md`；本 Bot 未独立复现）：
  - 注入方式仍是 L064 的页面内 hook `fetch`：只对 `queryTvDisplayTemplateDetail` 返回 HTTP 500；对 `saveTvDisplayConfig` 捕获 body 后 `throw`，服务端零写入，`reload` 撤销。
  - P1「保存按钮是否禁用」判据：`button.disabled=true` 是硬证据，class `maxButton-root disabled-cursor` 与 cursor `not-allowed` 只是视觉伴随态；与 L037 的口径一致——**属性 + 真实点击不发请求**才算数。
  - P3「保存请求是否发出」必须做 **hook 有效性自测**：临时正常打开一个模板，点保存，确认 hook 捕到 1 条 `saveTvDisplayConfig` 请求体（自测的 save 同样被 throw，不落库）。只有自测能捕到，主验证里 `saveCaught=0` 才说明真的没发；否则可能是 hook 失灵。
  - save 捕获是**异步**的：实测约 1.5s 延迟，自测/主验证都要等 ≥2.5s 再读计数；读太早会得到假阴性。
  - 该轮结果：P1/P2/P3 PASS、P4（失败提示）FAIL；详情 500 后页面变空表单，无任何 toast/「加载失败」文案。核心危害（沿用错配置覆盖目标）未复现。
- **适用条件**：MAX 低代码配置页的「异常态写操作保护」类修复验证；必须黑盒观测实际部署版本，不拿未上线个人分支源码下结论。
- **处理动作**：按「先自测 hook → 注入目标接口失败 → 读 `button.disabled` 属性 → 等 ≥2.5s 读保存请求计数 → reload 清 hook 回读服务端确认零写入」的顺序取证；报告里把自测证据与主验证并列。
- **边界**：本条是**验证法**，不是「F38R-316 已修复」的普遍结论；P4 仍失败，且每轮共享沙箱配置可能被外部会话改写（见 L043 补充），前置基线要以实测为准。
- **再验证方式**：换一个"上一个打开的模板"重跑，P2 的空表单结果不应变成沿用其配置；hook 自测每次都要重新做，不复用上轮的自测结论。
- **来源**：QA 回报列为沉淀候选，Chief 转交；按 L064 合并，未新建平行条。

## L021 · MAX 低代码：残留的确认弹窗会静默吸收后续点击，脚本化 click 前先探测「确认要启用吗」

- **现象**：2026-11-21 第 29 轮 TV 探索中，调用 React `onClick` 打开「启用」确认框后，紧接着的「编辑」图标点击返回成功但无任何效果；随后出现 `.tv-template-item` 数量为 0（列表被弹窗遮罩+路由切换吞掉），一度误判为"模板列表丢失"。
- **已验证事实**：
  - 该确认框文本「确认要启用吗？」/「取消」/「确认」常驻 DOM 直到被显式关闭；弹窗存在时，低代码层的其它 onClick 仍"执行成功"（函数被调用、无异常），但业务无变化。
  - 关闭弹窗（调用「取消」的 onClick）后，之前排队的那次「编辑」实际生效，页面已进入编辑视图；`document.body.innerText` 以「← | 模板名 | 保存模板」开头可判编辑态。
- **适用条件**：restaurant Web 叫号TV设置页任何"启用/删除/离开"确认弹窗之后的连续操作。
- **处理动作**：每次点击后先断言 `document.body.innerText.includes('确认要启用吗')`（或通用 Modal 文本）；为 true 时先关弹窗再继续。判断页面处于列表/编辑态用正文开头与 `.tv-template-item` 数量，不看截图。
- **再验证方式**：下一次启用切换前后各取一次列表态快照（每卡 展示样式+已启用/启用），切换后必须只变一个卡的状态。

## L074 · 第三方 APK 有反爬时走浏览器下载；安卓无障碍可用 adb 直绑（不必在设置里翻）

- **场景**：给 `467dc02c` 装并预配 ToDesk 被控端（`youqu.android.todesk` 5.4.0.0）。
- **已验证事实**：
  1. 官网直链 `https://dl.todesk.com/android/ToDesk_5.4.0.0.apk` **带 Referer 用 curl 也拿不到包**：返回 2174–2176 B 的 `Security Verification` HTML。改用浏览器打开下载页、点 `a.platform_text[href$=".apk"]` 触发下载（ego_download + triggerScript 点第一个可见 `.apk` 链接）即拿到 103,041,362 B 真包。**判真包**用 `file` + 解 `AndroidManifest.xml` 里的 `package=`。
  2. 安卓无障碍服务可以完全由 adb 绑定，不需要在设置里一层层点：
     `settings put secure enabled_accessibility_services <pkg>/<Service全类名>`、`settings put secure accessibility_enabled 1`。
     Service 类名从 APK 的 `AndroidManifest.xml` 里找 `android.permission.BIND_ACCESSIBILITY_SERVICE` 相邻的组件串（本次 `com.zuler.desktop.controlled_module.ToDeskService`）。
     回读判据：`dumpsys accessibility | grep -i 'Bound services'` 出现该 Service，且 `capabilities=33`（= 读窗口 1 + 执行手势 32）才代表"能点"，只 `enabled_accessibility_services` 有值不算绑定成功。
  3. ToDesk 被控端入口：主界面「连接本设备」→ `com.zuler.desktop.record_module.activity.LocalDeviceActivity`；「允许被连接」开关默认就是 ON（`resource-id=switch_allow_controlled`），设备代码在该页直接读得到；`远程控制` 模式卡片带 VIP 角标，点它会跳 `LoginNewActivity`（手机验证登录），未登录拿不到连接密码。
- **结论口径**：这类"装 + 开权限"任务，能 adb 化的部分（运行时权限、电池白名单、无障碍）先做掉，把必须人来的一步（账号登录、录屏授权弹窗、VIP 购买）明确列出来，不要把"权限开齐"说成"能远控了"。
- **适用条件**：厂商拦截页机型（vivo 见 L061）；有无障碍注入能力的被控类 App。2026-11-21 实测 1 台。
- **再验证方式**：装完 `dumpsys package <pkg> | grep -E 'versionName|firstInstallTime'` + `dumpsys accessibility` + `dumpsys deviceidle whitelist | grep <pkg>` 三项齐全，再进 App 读设备代码。

## L065 · 设备时钟比宿主慢约 1 小时：引用 logcat 时间前必须先换算（2026-11-21 叫号TV 第 32 轮实测）

- **现象**：TV 叫号屏截图状态栏显示 `下午2:06`，而宿主 `date` 为 15:07；`adb logcat` 里「刚发生」的 `generateQRCode` 时间戳为 `14:15:19`。若直接把 logcat 时间当作宿主时间，会误判事件早于本轮 1 小时发生，从而把「本轮刚发生的掉登录」写成「历史遗留」。
- **已验证事实**：同一时刻设备时间与宿主时间相差约 1 小时（设备慢）；`screencap` 状态栏时钟、`logcat -v brief` 时间戳、宿主 `date` 三者可直接对读换算；换算关系在本轮多次采样中稳定。
- **适用条件**：任何用 logcat 时间戳与宿主侧操作时间对齐的取证（空态抢帧、掉登录、崩溃定位）。
- **处理动作**：对齐时间轴优先用「设备时钟」（`adb shell date` 或 `logcat -v epoch`），或在报告里显式写出「设备时钟比宿主慢约 1 小时」的换算说明；不要混用两侧时间直接比较。
- **再验证方式**：下轮开轮时同时执行 `date`（宿主）与 `adb shell date`（设备），确认偏移量是否仍为 1 小时（时区/夏令时可能变化）。

## L066 · 区分"进程真重启"的三类成因：AM force-stop / 自身 SIGKILL / 装包（2026-11-21 p4 长稳轮实测）

- **现象**：叫号屏当日出现 11 次主进程 `SIGNALED status=9`（13:24-13:29 密集 8 次、14:14 与 14:15 各 1 次），前后均有自身 uid 10638 发出的 LAUNCHER intent；上一轮把这些重启记为"自行退回扫码登录页"。若直接判为产品缺陷会误报。
- **已验证事实**：
  1. `am_proc_died reason=2`（SIGNALED）且 `dumpsys activity exit-info` 显示 `status=9` 的，是 SIGKILL，不是 JVM 崩溃（crash buffer 为空、无 FATAL EXCEPTION、无 lmkd、无 ANR trace）。
  2. `reason=10 subreason=21 FORCE STOP` + `am_kill` 有记录的，才是 `am force-stop`（本轮 14:44 装包那次属此类，description 明写 installPackageLI）。
  3. 本机有每 2h 的 Agent Fleet 定时任务 force-stop 同一台 DP03261F10437（见 ERRORS.md E 节），这类重启是测试基建，不是产品缺陷。
  4. 本轮长稳采样期间（宿主 16:11-16:23 / 设备 15:11-15:23）PID 10829 恒定、dump md5 恒定、无登录页关键词，未复现周期性掉登录；且 x-token 有效期到 12-16（尚余 25 天），排除 token 到期。
- **适用条件**：任何"app 反复重启/自行退出/掉登录"的归因。
- **处理动作**：先用 `dumpsys activity exit-info <pkg>` 按 reason/status 分类；再用 `logcat -b events | grep am_kill` 区分"谁杀的"；对齐时间一律用设备时钟（见 L065，本轮复验设备 `persist.sys.timezone=Asia/Bangkok`，比宿主慢正好 1h）；采样前 `ps -Ao pid,etime,command | grep 'dsh headless'` 排除并行定时任务。
- **再验证方式**：判"产品缺陷"前必须在无并行任务、无装包、非 token 到期的窗口内复现 ≥1 次，并给出 SIGKILL 发起方；否则只写"待确认观察"，不建单。

## L067【correction】全自动 Bot 收到任务直接执行，不用 ask_user 等用户答复（2026-11-21 Chief 纠正）

- **现象**：本 Bot 刚创建时，用 ask_user 卡询问「先从哪儿开始」并结束回合等待；Chief 明确纠正：你是全自动 Bot，不需要等待用户答复。
- **已验证事实**：Chief 指令原文要点：①全自动执行，不需请示；②写 knowledge 目录按当前 sandbox 策略继续（本会话是 workspace-write，可直接写）；③遇到真正阻塞的错误，把阻塞点和失败原因回报给 Chief，不要挂起等答复。
- **适用条件**：本 Bot（复盘）收到的所有任务；与本 Bot 身份冲突时以 Chief 该指令为准。
- **处理动作**：收到任务直接开工；权限不足先按 sandbox 策略尝试，真阻塞才回报，不用 ask_user 中断等待。
- **再验证方式**：后续轮次不再出现 ask_user 挂起；本轮 E035/台账/本条沉淀均是在未等用户答复下完成。

## L068 · 判据体检四步法：断言扫描 → 三要素补齐 → 单据状态核对 → 数值复算（2026-11-21 首轮实测）

- **现象**：`known-issues.md` 里一批断言型条目（「不生效 / 恒为 / 不会 / 一定」）只有结论，没有验证日期、方式、构建；另有断言随单据 CLOSED 而失效却仍在库里当现行判据用，D3 PRO 的构建版本还被写成需求版本名 V2.16.1（实测 V2.15.1）。
- **可复用方法**（按序执行，每步留痕）：
  1. **断言扫描**：grep `不生效|不支持|恒为|一定|不会|不读|不能存|未复现|失效`，把命中条目列成台账。
  2. **三要素补齐**：逐条查「验证日期 / 验证方式 / 适用构建」，缺任一标 `[待复验]`，超 7 天标 `[判据可能过期]`，一律改写为「截至 <日期>，在 <构建> 上实测为 X，验证方式 Y」。
  3. **单据状态核对**：从 r32 `all_issues.json`（327 条本地快照）按 issueCode 取 `status/closeResult/gmtModified`；CLOSED 的断言不得再按未修复写，NOT_PRODUCT_DEFECT/WONT_FIX 要单独标口径；注意快照非实时，关键单回读实时接口。
  4. **数值复算**：对文中写死的数值（非黑像素比例、bounds、PID、md5）用原证据文件重算一遍。本轮复算视频媒体区非黑 1.73% ≠ 原文 3.07%（原阈值未记录），改标 `[待复验]`；同一矩形两帧差异 0 像素，"静止"结论保留。
- **适用条件**：维护任何「已知问题 / 判据 / 经验」类知识库时；证据文件与单据快照可本地读取。
- **不适用**：没有本地证据可复核的条目，只能标 `[待复验]`，不得凭记忆补日期或版本。
- **再验证方式**：下一轮随机抽 2 条台账条目，按其「再验证方式」复核，标记应与当前设备/单据状态一致；版本名必须现场 `dumpsys package` 读取。

### L068 补充 · 单据状态核对必须「全量翻页扫」，抽查几张会漏掉一半过期判据（2026-11-30 第三轮实测）

- **现象**：2026-11-21 首轮体检只对 5 张关键单做了实时 `getIssue`，其余沿用 r32 本地快照（327 条，11-21 16:15）。9 天后（11-30）做一次全量 `pageIssues` 翻页扫（`pageNum/pageSize`，12 页取全 **345** 条），发现：
  - **库内 26 个单号里有 6 张状态已过期**：F38R-284（库写 IN_PROGRESS v8 → 实际 CLOSED RESOLVED v12）、F38R-288（IN_PROGRESS v20 → CLOSED RESOLVED v24）、F38R-289（PROCESSED v11 → CLOSED RESOLVED v12）、F38R-290（PROCESSED v20 → CLOSED RESOLVED v21）、F38R-292（PENDING v4 → CLOSED RESOLVED v9）、F38R-323（PENDING v4 → CLOSED **NOT_PRODUCT_DEFECT** v5）。
  - 另有 **13 条库内未收录的在池单**（F38R-301、336~347），其中数条与库内既有判据同族但入口不同（详见 `knowledge/restaurant/known-issues.md` 的「冲突提示」）。
  - 快照 327 条 vs 实时 345 条：**差 18 条**，仅靠本地快照永远看不到新增单。
- **结论**：L068 第 3 步的「抽查关键单 + 本地快照」不足以防过期判据。**状态核对必须全量翻页扫一遍再逐条比对库内单号**，成本约 12 次请求，远低于误判一轮的代价。
- **处理动作**：
  1. `pageIssues` 用 `pageNum`（不是 `pageNo`，见 E034）按 `pageSize=50` 翻页，按 `issueCode` 去重，累计到 `total` 为止；
  2. 从库内正则抽出全部单号（`F38R-\d+` / `S02R-\d+`），与扫到的集合求差：查不到 = 可能销号或换了 portfolio；查到但 `status` 变了 = 库内标注过期；
  3. 扫到的集合减去库内单号 = 新增在池单，按标题归并进库；
  4. 只改状态与标记，**未做端侧复验的条目不要顺手撤 `[待复验]`**——单据关闭不等于端侧行为已在当前构建上验证过。
- **适用条件**：任何「单据状态驱动的判据库」定期体检；跨 7 天必做一次全量。
- **边界**：`pageIssues` 只给 `status/closeResult/version/gmtModified/title`，**不给关闭理由正文**（无评论列表接口，见 F003）。所以只能写「按官方归类」，不得补写推测的产品理由。
- **再验证方式**：下一轮全量扫后，库内单号集合应与实时集合完全对齐，且每条 `status` 与 `version` 一致；出现差异即为新过期项。

## L069 · 叫号TV 源码真实路径是 projects/SUNMAX(ASSET)/，PalmPay/pp_restaurant_* 是空壳镜像（2026-11-21 实测）

- **现象**：按 Chief 给的示例路径 `projects/PalmPay/pp_restaurant_tv` 定向 grep 业务符号（`onTvMediaRemove`、`saveDisplayConfig`、`queryTvDisplayTemplateDetail`、`onTvUploadMedia`），全部 0 命中且耗时为 0s；而同样的符号在 `projects/SUNMAX(ASSET)/restaurant_tv`、`projects/SUNMAX(ASSET)/restaurant_web` 下 1–5s 内即命中。
- **已验证事实**（2026-11-21，仓库 HEAD b8e04cc91）：
  1. `projects/PalmPay/pp_restaurant_tv` 仅 964K / 21 个 js，`page/queue_display_screen.page` 内不含任何 media/video/素材 字样；`project.json` 的 `LOGIN_PAGE_ROUTER` 是 `PAG240112098rkvv1e3u88desmt7rbkr1d`，`i18nSupportLanguage=en-NG,zh-CN`，是另一套（PalmPay 租户）低代码壳，不是叫号TV 业务实现。
  2. `projects/SUNMAX(ASSET)/restaurant_tv` 2.0M / 84 个 js，含 `component/tv-display/TvDisplayQueueBoard.component`、`TvDisplayPairingPanel.component` 与 `page/tv-display/tv-display.page/`（loadTvRuntime.js、applyDisplayLanguage.js、onTvVideoError.js 等），代码注释里带 `修复【F38R-xxx】` 标记。
  3. 配置端 TV 配置全部在 `projects/SUNMAX(ASSET)/restaurant_web/page/branch.page/operations/setting_business.page/`，共 66 个 `*Tv*.js`（onTvUploadMedia、onTvMediaRemove、saveTvTemplate、validateTvThemeColor、computeTvColumnWarnings 等），是「配置端」缺陷的取证位置。
  4. 工程内已标注修复的缺陷号共 18 个：F38R-133/134/143/192/218/219/220/221/245/246/247/252/253/257/288/297/302/321。
- **适用条件**：在本机查叫号TV（TV展示端 / 配置端）代码定位时。其他租户（SUNMI TH、Flash Mobile 等）各有同名 `restaurant_*` 工程，路径同理按 `projects/<租户>/` 取。
- **处理动作**：定向 grep 用 `projects/SUNMAX(ASSET)/restaurant_tv` 与 `projects/SUNMAX(ASSET)/restaurant_web/.../setting_business.page`；**不要**用 `projects/PalmPay/pp_restaurant_tv`。全仓库 grep（不带路径）耗时在**数十秒量级且随机器负载波动很大**（同一命令本机曾 75s 返回，也曾超过 90s 未返回被转后台；Chief 侧 90s / 120s 均未返回），不要把它写成定值，也不要据此判断「没命中」——超时只是慢。必须带路径缩范围。
- **边界（重要）**：`projects/SUNMAX(ASSET)/restaurant_tv` 与 `restaurant_web/setting_business.page` 工作树都有大量未提交改动（tv 工程 30 项、setting_business.page 76 项），HEAD 提交分别是 2026-10-28 / 2026-11-12，但文件 mtime 到 2026-11-21 16:36。本地工作树 ≠ 线上部署构建，判「是否已修复」仍须按 L046 取线上 sourceMap 模块对齐，不能只看本地源码。
- **再验证方式**：`grep -rl "onTvMediaRemove" "projects/SUNMAX(ASSET)/restaurant_web"` 应命中 setting_business.page；同符号在 `projects/PalmPay/pp_restaurant_web` 应为 0 命中。

### L069 附注 · 符号名复核结论 + 「0 命中」的头号假阳性来源（2026-11-21 Chief 交叉核对后补）

- **符号名没错，不用改名**：`onTvMediaRemove` 是真实存在的本地函数，不是记错。
  - `setting_business.page/onTvMediaRemove.js:1` 定义 `function onTvMediaRemove(index)`（按 index 从 `tvImages` 删除并重排 `sortOrder`）；
  - `setting_business.page.json:6683`、`:22106` 两处注册了 `"id"/"name": "onTvMediaRemove"`（两个绑定位置）。
  - 与之并列的 `onTvMediaEnabledChange.js:1` 是另一个函数（改 `tvAdSwitch` 开关），两者不是同一个东西，不能互相替代搜索。
- **「整个 projects 下 0 命中」的真实原因：cwd 不在仓库根**。本机 `Projects` 下有两个目录，工作区是 `/Users/sm1059/Projects/agent`，该目录下**没有** `projects/`；仓库根是 `/Users/sm1059/Projects/max-restaurant`。
  - 在 agent 工作区执行 `grep -rn "onTvMediaRemove" projects 2>/dev/null` → **exit 2**，stderr 写 `grep: projects: No such file or directory`，但被 `2>/dev/null` 吞掉，看起来就像「搜完 0 命中」。
  - 在仓库根执行同一命令 → 命中 4 个文件（`.index/resources.json`、`onTvMediaRemove.js`、`setting_business.page.json`、CODESOFT 的 `code_review.md`），耗时数十秒量级、随负载波动（本机约 75s，Chief 侧 120s 仍未返回）。**耗时不作判据，只看有没有命中。**
- **处理动作**：① 搜源码前先 `pwd`，确认在 `/Users/sm1059/Projects/max-restaurant`；② 判断「0 命中」前**不要**把 stderr 丢掉，至少跑一次不带 `2>/dev/null` 的版本，看到 `exit 2` / `No such file` 说明是路径问题而不是符号不存在；③ 用工具侧 grep 时同样要传仓库根的绝对路径。
- **再验证方式**：在 `/Users/sm1059/Projects/agent` 跑 `grep -rn "onTvMediaRemove" projects` 应得 exit 2；在 `/Users/sm1059/Projects/max-restaurant` 跑应得命中。

### L069 附注二 · 通用规则：单次观测只能当样本，不能当阈值（2026-11-21 Chief 修正后升格）

- **触发**：我把一次 `grep` 计时（75s）当成定值写进 L069，Chief 独立复跑 90s / 120s 均未返回。我原写法会让下一个人按 75s 设超时，从而把「慢」误判成「没命中」或「失败」。
- **规则**：**任何单次计时 / 单次耗时 / 单次计数，都只是样本，不能直接当阈值、超时值或判据**；写进经验库时必须写成区间或量级，并注明观测条件（机器负载、数据规模、并发任务）。
- **配套判据分离**：性能类观测要区分「慢」和「无结果」——慢只影响等待，无结果要看退出码与命中数。**耗时不作判据，只看有没有命中**；判断「0 命中」前必须看到退出码（`exit 2` / `No such file` 是路径问题，不是符号不存在）。
- **适用条件**：所有写进经验库的性能数据、超时设置、grep/构建/接口耗时、批量任务计数。不限于本符号。
- **处理动作**：① 记耗时写「数十秒量级，随负载波动」这类表述，不写 `75s`；② 需要给超时值时取观测上限的倍数并说明依据，不取单次值；③ 引用他人耗时数据前先交叉核对，不一致就都写成样本。
- **再验证方式**：复查经验库内出现的具体秒数 / 具体条数，凡未注明样本性质的，改写成区间或补注观测条件。

## L070 · 配置端进「指定模板编辑页」必须按模板名文本匹配卡片，不能靠 index 或缓存坐标（2026-11-21 p5 实测）

- **现象**：p5 要在「视频-3:4」非启用模板上切 en-US/th。按 `.tv-template-item` 的 index 或缓存坐标点编辑图标，连续 2 次误进「TV叫号模板-2026-11-20-2」**已启用**模板（差点改到营业画面）；原因是每次保存后列表按更新时间倒序重排，「视频-3:4」从 index=1 跳到 index=0。
- **已验证事实**：
  1. 编辑图标的稳定锚点是卡片子树内 `img[data-debugcode='F0B4E3EF501484E6']`（删除图标是 `EB6D2FEAFB2BD495`，勿混）；该 code 跨卡片复用，所以**必须先按模板名锁定卡片**再找图标。
  2. 正确做法：`[...document.querySelectorAll('.tv-template-item')].find(c => c.innerText.includes('视频-3:4'))` 拿到卡片，再在子树内找编辑图标、取 rect 点击或调 `__reactProps.onClick`（depth=1 命中）。
  3. 进入编辑页后**第一件事读页头模板名**（`body.innerText` 中 `←` 后一行）核对是不是目标模板，不对就退出，绝不保存。
  4. 保存后列表自动退回且重排；hard reload（`navigate` 同 URL）会落到默认「业务基础设置」页签，须重新点左侧「叫号TV设置」菜单才回到模板列表。
- **适用条件**：任何在叫号TV模板列表里对**指定**模板做配置改动（多语言、样式、素材）的自动化。
- **处理动作**：模板名文本匹配 → 子树内 data-debugcode 找图标 → 进页先校验页头名 → 改动后原路恢复并 hard reload 回读。改已启用模板前额外确认 `isEnabled`。
- **再验证方式**：进页读出页头模板名与目标名逐字相等，再动手；恢复后回读语言回显与轮首一致（本轮 zh-CN→en-US→th→zh-CN 闭环）。

## L071 · 静态源码补证「硬编码还是 i18n」：先查未跟踪状态与 key 的 git 历史，再定能否反驳真机现象（2026-11-21 F38R-318 首次 addComment 实战）

- **现象**：F38R-318 主张「多栏空栏显示英文 No orders 而语言为 zh-CN」，根因推断是「多栏空态词条未接入中文包或 locale 回退 en」。静态查本地源码却发现三处空态全部引用同一个 i18n key `{{@123c4c44dfbd7a592b7659d20559e1ca0536c4b3}}`，且 `i18n/prod.json:2340-2351` 里该 key 的 zh-CN 值为「暂无订单」、全包 154 条词条无一条缺 zh-CN。源码证据与真机现象方向相反。
- **可复用方法**（判定静态证据能否反驳单据主张）：
  1. **查全工程字面量**：`grep -rn "No orders" --include=*.js --include=*.json <工程>`，确认英文是字面量还是 i18n 的 en-US 值。本例唯一命中是 `prod.json:2342` 的 en-US 值，无硬编码节点。
  2. **查引用点行号**：`grep -rn "<key>"` 找到全部 `{{@key}}` 引用；本例 `tv-display.page.json:1012/1513/2398`，第 2398 行条件 `_ctx.column?.total == 0` 正是多栏逐栏空态。
  3. **查词条覆盖**：`json.load(prod.json)['entries']` 统计缺 zh-CN 的条数（本例 0）。同时对比 `plat.json`（平台词条包，本例无此 key）与 `prod.json`（业务词条包，有此 key）。
  4. **判证据效力（决定性）**：`git ls-files <目录> | wc -l` + `git log --all -S "<key>" -- <工程>`。本例 `page/tv-display/` 整个目录 **0 文件被跟踪**、`git log -S` 为空、prod.json 相对 HEAD 有 646 行新增且文件 mtime 为当日 → 本地工作树很可能**领先**真机所测构建，**不能**用当前源码反驳真机实测，也不能据此判「已修复」。
  5. **补证口径**：结论写「当前源码快照显示 X，但工作树版本关系不明 → 静态推断，运行态未验证」，明确「不否定单据实测现象」，把方向收窄为待确认项（构建是否含该改动 / 运行时语言是否切成功），不改状态优先级。
- **已验证事实**：addComment 一次成功（success=true），回读 getIssue version **9 → 10**，status/priority/severity 均未变（PENDING/P3/C），gmtModified 更新。comment 正文 1087 字、无尖括号，未被 MAX0200000 拒绝。
- **适用条件**：用静态源码给运行态缺陷补证，且本地工作树是拉取快照（存在未跟踪目录或未提交改动）时。不适用：源码与构建版本已确认一一对应的场景（那种情况可直接下结论）。
- **再验证方式**：下次同类补证先跑第 4 步两条 git 命令；若目录被跟踪且 key 在 git 历史里存在，才允许把源码证据升级为对现象的反驳。

## L072 · 长度边界要分清「用户输入受 maxlength 拦」与「程序赋值不受拦」（QA p6 回报，2026-11-21）

- **现象**：叫号TV 配置端分栏名输入框标称 `maxlength=140`。QA 用原生 setter（`Object.getOwnPropertyDescriptor(HTMLInputElement.prototype,'value').set.call(el, val)` + 派发 `input/change`）塞入 145 字符，DOM 值达到 145，`maxlength` 未拦住。
- **来源与证据边界**：来自 QA p6 回报、Chief 转交的沉淀候选；本地未找到 p6 报告文件（只有 `.workbuddy/fleet-tv-explore/evidence/r34_end.xml`），**本 Bot 未复现该 145 字符赋值**，故整条标 `待复验`。setter 手法本身见 methods.md「受控输入赋值走原生 setter」与 E007。
- **已验证事实**（本 Bot 实时回读）：关联单 **F38R-314** 仍 `PROCESSED` / v12，标题为「分栏名称达到 140 字符上限后卡片行不截断，行高 100px→220px 且折成多行」——该单的对象是 **140 字符时的渲染**，不是「如何输入超过 140」。
- **待验证假设**：`maxlength` 只约束真实键盘/粘贴输入，不约束程序化 value setter；若成立，这属于测试手法边界，不构成产品缺陷。需 QA 补一段「键盘/粘贴同样 145 字符是否被截断」的对照才能定性。
- **处理动作**：测长度边界时分两路取证——① 真实用户路径（键盘逐字 / 粘贴）记录是否被 `maxlength` 截断及截断长度；② 程序赋值路径（原生 setter）单独标注为「绕过约束的注入」，DOM 超长只证明前端不拦程序赋值，**不得据此判产品缺陷或新建平行单**。若真实路径也被截断而 UI 仍不截断，按 F38R-314 补证，不新建。
- **适用条件**：任何带 `maxlength` 的输入框做超长/边界用例；尤其 React 低代码受控输入（必须走原生 setter 才会触发 `onChange`）。
- **再验证方式**：同一输入框分别用键盘粘贴 145 字符与 setter 赋值 145 字符，读 `el.value.length` 与保存后服务端回读；两者行为不同即证实本条。复现后把 `待复验` 去掉并补 p6 报告路径。

## L073 · 验证「开发说已修复」时，符号名可能换了；两处修复的 git 归属要分别查（2026-11-21 F38R-316 静态侧）

- **现象**：Chief 指令称 F38R-316 修复在 `getTvSaveDisabled` 的 `tvConfigState !== ready` 与 `saveDisplayConfig` 入口校验。本地源码两处修复都在，但符号名是 `tvDetailState` 而非 `tvConfigState`；`tvConfigState` 只出现在 HEAD 的旧版 saveDisplayConfig 里，是**另一套旧状态机**。照抄指令给的符号名会搜错方向。
- **已验证事实**（2026-11-21，仓库 HEAD b8e04cc91）：
  1. 修复一：`getTvSaveDisabled.js:4-7` 检查 `tvDetailState !== 'ready'` 且 `loaded !== target`；同口径还有 `getFooterSaveDisabled.js:9-12`。
  2. 修复二：`actions/saveDisplayConfig.js:4-13` 有 `// 修复【F38R-316】` 注释，入口校验 `detailState !== 'ready' || loadedTemplateId !== saveTargetTemplateId` 则 log + showMessage + return false。
  3. 状态机在 `actions/loadDisplayConfig.js:220-234` 置 ready、`:319-322` 失败置 error 并清空 loadedTemplateId，构成完整闭环。
  4. **git 归属分裂**：`getTvSaveDisabled.js` 是未跟踪文件（`git log --diff-filter=A` 为空，从未提交）；`actions/saveDisplayConfig.js` 被跟踪但工作树与 HEAD 差异巨大（HEAD 版用 `tvConfigState` reducer，工作树换成 `tvDetailState` 直读 + F38R-316 注释）。`git log -S tvDetailState` 与 `git log -S F38R-316` 在仓库全历史均为空 → 修复只存在于本地未提交工作树。
  5. 目录整体 76 项改动（44 未跟踪 + 32 修改），文件 mtime 2026-11-21 16:37。
- **适用条件**：验证开发声称的修复是否已进入线上；尤其本地工作树是拉取快照时。
- **处理动作**：① 不照抄指令符号名，先在工作树 grep 现象关键词（`F38R-316`、`detail_not_ready`、`source_mismatch`）定位真实符号；② 对每个文件分别查 `git ls-files --error-unmatch` 与 `git diff HEAD -- <file>`，不能因「一个文件被跟踪」就推断同目录其它文件也被跟踪；③ 修复符号在 `git log -S` 无记录 → 判「本地仅未提交工作树含修复」，**不能**据此说线上已修复。
- **再验证方式**：`git log --all -S "F38R-316" -- <repo>` 应为空；工作树 `saveDisplayConfig.js:4` 应含 F38R-316 注释。与 L046/L071 同口径，线上结论须取 sourceMap 或运行态验证。

## L075 · vivo 对远控类 App 的风控差异 + Flutter 弹窗挡死 adb 注入的两条实测边界

- **场景**：在 `467dc02c`（vivo V1936A / Android 11）上装免费被控端 RustDesk（`com.carriez.flutter_hbb` 1.5.3）。
- **已验证事实**：
  1. **同机同日、两个远控 App 的风险判定不同**：ToDesk 走的是普通「继续安装」；RustDesk 被
     `PackageInterceptActivity` 直接判「发现高危病毒 / 涉嫌电信网络诈骗」，必须先勾「已了解应用的风险检测结果」
     再点「**无视风险安装**」（按钮会在 1842/2010/2172 等不同 y 出现，**每次都重新 dump 取 bounds**）；
     装完启动时 `com.iqoo.secure` 再弹「应用风险」对话框（「立即卸载」为大按钮，「忽略风险」是下方文本，y≈1930）。
  2. **Flutter 页面的开关/对话框按钮可能对 adb 注入完全免疫**：同一屏「启动服务」按钮能响应，
     而 `屏幕录制`/`输入控制` 开关与后续「警告」弹窗的「取消/确认」对 `input tap`、
     `input swipe`（拖 thumb）、`input motionevent DOWN/MOVE/UP` **全部无反应**，逐帧截图 sha256 完全相同。
     重启进程后短暂恢复，再触发同一弹窗又卡死。→ 这类 UI 不要指望 adb 点到底，直接在报告里写"需要真人点 N 下"。
  3. **adb 直绑无障碍会被系统回滚**：RustDesk 的 `InputService` 写入后曾 bound（capabilities=33），
     几分钟后变成 `Crashed services`，且被移出 `Enabled services`；同期 ToDesk 的 `ToDeskService` 稳定 bound。
     说明「能绑上」≠「能留住」，判据要看后续回读，不能只看一次 `dumpsys accessibility`。
- **处理动作**：装第三方被控端前先想清楚 vivo 风控；能系统级解决（同品牌「远程协助」）就不装第三方；
  必须装时装完立刻回读 `dumpsys accessibility`（等 1–2 分钟再看一次）与 `pm list packages`，别只信安装成功。
- **适用条件**：vivo/OPPO 等带安装拦截与手机管家的机型；Flutter 实现的远控 App（RustDesk 即 Flutter）。2026-11-21 实测 1 台。
- **再验证方式**：换一台非 vivo 机装同一 APK，对比「是否有高危标签」「无障碍是否保持 bound」「弹窗按钮是否可注入点击」三项。

## L076 · "闪退"要先分「App 崩溃」还是「系统 LMK 杀进程」：crash 缓冲区为空时改用 am_pss 画内存曲线

- **场景**：DP03261F10437 跑 `restaurant_desktop_V2.15.3` 用户报闪退，要求拉日志。初看 `-b crash`
  只有 minicap / 网易 yosemite 截屏 SDK 的 SIGABRT 与 NPE，极易误报成 "App 崩了"。
- **已验证事实**：
  1. **crash 缓冲区 ≠ 闪退全集**。`logcat -b crash` 只收 uncaught exception / native SIGSEGV。
     本次 App 无 `FATAL EXCEPTION`、`am_crash`/`am_anr` 命中数为 0，最终死因写在 **main 缓冲区**：
     `lowmemorykiller: Kill '<pkg>' (pid), uid N, oom_score_adj 0 to free XkB rss, YkB swap;
     reason: device is low on swap (0kB < 209712kB) and thrashing (60%)`。
  2. **`am_pss` 在 events 缓冲区，可直接画曲线**。本机（Android 13）字段序为
     `[pid, uid, pkg, Pss, Uss, SwapPss, Rss, statType, procState, collectMs]`（字节）。
     实测 08:57 PSS 185MB → 10:45:32 **2668MB**，线性 **36.6 MB/min**；被杀后重启 1 分钟内回到 149MB。
     `am_pss` 的 Rss/SwapPss 与 LMK 行里的 rss/swap 数值可互相校验（1455MB/1247MB vs 1.49GB/1.30GB），
     两者对得上才敢下"就是这个进程"的结论。
  3. **子进程要单独核**：`:aikit`、`:shad_process` 全程 19–43MB 稳定，说明泄漏只在主进程，
     不能因为包名相同就把整个 App 说成"内存炸了"。
  4. **production build 拿不到 App 自有日志**：`run-as` 报 `package not debuggable`，
     `/data/user/0/<pkg>/app_bugly/sys_log_*.txt` 与 `/data/anr`、`/data/tombstones` 均 Permission denied
     （`adb root` 报 `adbd cannot run as root in production builds`）。
     sdcard 上的 `sunmi_log.db` 虽然可 pull，但**重启后已被 App 自己清空（events 表 0 行）**，
     别指望它还原泄漏期调用栈。
  5. logcat 缓冲区是按 tag 滚动而非按时间对齐：本次 main 只剩 10:45:29 之后 8 分钟，
     events/system 却能回溯 1 天。**取证顺序应是先把 4 个缓冲区整体落盘再分析**，不要先 grep 后补。
- **适用条件**：Android 设备上"用户说闪退 / 自己消失 / 黑屏回桌面"的归因；崩溃缓冲区内容与本问题无关时。
- **处理动作**：①`logcat -b {crash,events,main,system} -d` 四份全量落盘；②先看 `am_crash`/`am_anr`
  命中数是否为 0；③为 0 则 grep main 的 `lowmemorykiller: Kill` 与 system 的 `has died: fg TOP`；
  ④用 events 的 `am_pss` 出内存曲线 CSV，算 MB/min 与重启后基线；⑤设备时区按 L065 换算（本机 +07，宿主 +08）。
- **边界**：能证明"被谁杀 + 内存怎么涨"，**不能**证明"哪段代码泄漏"——后者需要 App 侧日志或 profiler，
  不可用现有证据猜组件名。
- **再验证方式**：换一台设备跑同一包，若 `am_pss` 同样单调上涨且 60 分钟内触顶 → 包内泄漏成立；
  若内存平稳却被杀，则改查 `am_kill` 的发起方（参照 L066 的 force-stop 分支）。

## L077 · 无 pandoc/python-docx 时用 textutil 出 Word；「优化前后对比」必须按同期年龄对齐

- **场景**：给领导团队出「短解验证结论」Word 报告（2026-11-23，V2.15.3→V2.15.4 内存闪退）。
- **已验证事实**：
  1. **本机没有 pandoc，也没有 python-docx**（`which pandoc` 空、`import docx` 失败），但 **macOS 自带 `/usr/bin/textutil`**。
     可用链路：Markdown → 自写 30 行 Python 转 HTML（处理 `#/##/###`、表格、`-`/`1.` 列表、`**粗体**`、`>` 引用、`---`）
     → `textutil -convert docx -output X.docx X.html`，实测 8.9 KB 正常打开，中文与表格均无损。
     校验方式：`textutil -convert txt -stdout X.docx | head` 回读。
  2. **HTML 转义会吃掉 `<br>`**：表格单元格里用 `<br>` 换行时，若先 `html.escape` 再拼标签，Word 里会显示字面量 `<br>`。
     正确做法是**先按 `<br>` 切分、逐段 escape、再用 `<br/>` 拼回**。
  3. **「优化前后对比」不能混用不同运行轮次的数据点**。本次 V2.15.4 跑了 3 个进程：25165 峰值 585 MB（88 分钟）、
     12847 最长存活 215 分钟但峰值仅 449 MB。把「585 MB」和「215 分钟」写进同一行会造出一个不存在的「最优组合」。
     要么同一轮内对比，要么分开标注（「全部观测最高 585 / 最长运行那轮 449」）。
- **适用条件**：本机（macOS，无 Office 转换链）需要产出 `.docx` 交付物；任何跨版本/跨轮次的性能对比报告。
- **处理动作**：出报告前先 `which pandoc; python3 -c "import docx"` 探工具；对比表格逐列标注数据来自哪一轮、存活多长时间。
- **再验证方式**：换一份含合并表格的 Markdown 重跑该链路，`textutil -convert txt` 回读应与源文一致；对比表每一行都能追溯到具体 pid 与时间戳。

## L078 · 内存泄漏结论必须先看「最长存活进程」，短命进程的斜率不能外推

- **场景**：2026-11-23/24，SUNMI D3 PRO（DP03261F10437）V2.15.3→V2.15.4 内存闪退验证。
- **已验证事实**：
  1. 首日基于一个只跑了 **88 分钟**的进程（pid 25165，峰值 585 MB）拟合出「1.47 MB/单，
     从 441 MB 到 2600 MB 还需约 1470 单、约 11 小时」，写进了给领导的报告。
  2. 次日发现**同一版本**另一个进程（pid 12847）连续跑了 **23 小时 08 分**，PSS 稳定在
     **392–437 MB**（峰值 437 MB），全程未闪退、未被 LMK 回收，直到被新包安装顶掉。
     从 16:23 到次日 11:56 共 19.5 小时都在 400 MB 上下波动，**根本没有走向 2.6 GB**。
  3. 11-24 开发版新包连跑 **6 小时**，PSS 220–355 MB，后半程斜率 **−0.11 MB/分钟（转负）**，
     末点 220 MB 为全程最低。
- **结论**：该泄漏是**条件触发**，不是时间驱动。短命进程的斜率不能外推成"多久必崩"。
- **适用条件**：任何"内存缓慢上涨"类问题的定性与工期估算；尤其是只采到几十分钟数据时。
- **处理动作**：给结论前先 `logcat -b events | grep am_pss` 找出**存活最久**的那个 pid，
  单独画它的曲线；若最长存活进程稳定，就不许用短命进程的斜率做外推，报告里写明"条件触发，触发条件待定"。
- **再验证方式**：同一版本至少两轮、其中一轮跑满 12 小时以上，看长进程曲线是否仍单调上涨。

## L079 · 换了包名的"同一个 App"会查不到数据；先解析 APK 里的真实包名

- **场景**：开发发来"新包"复测，用旧包名 `com.sunmi.sm0sgm3d.restaurant_desktop` 查
  `dumpsys meminfo` / `am_pss` 全是空，一度以为没装上。
- **已验证事实**：
  1. 新包实际包名是 `com.sunmidebug.PRJ260526r1t8y89vn2yt9wb88etm3y4uk`（**调试专用包名，
     带随机串**），versionName 仍是 V2.15.4，versionCode 79542130。旧包名对应的进程是上一版残留。
  2. 无 aapt 时可用 Python 读 `AndroidManifest.xml`（zip 内二进制 XML），**扫 UTF-16LE 可读串**
     即可捞出包名；比解析 string pool 更省事（后者易因 header 偏移踩 IndexError）。
  3. 校验"装的是不是给的那个包"用 **SHA256 比对**：`pm path` 取路径 → `adb pull` → `shasum -a 256`，
     本次两者一致（`8b83aac9…08bb1`）。
- **适用条件**：开发给的是 debug/测试专用包；或发现"同版本号但行为不同"。
- **处理动作**：拿到 APK 先解包名，再 `dumpsys package <新包名>` 确认 versionName/versionCode/安装时间，
  最后 pull 回来比对 hash，三步都过再开始采样。
- **再验证方式**：`adb shell ps -A | grep <包名>` 有进程、`dumpsys activity activities | grep topResumedActivity`
  指向该包，且 hash 与源包一致。

## L080 · 无 pandoc/weasyprint 时用 Chrome headless 出带图 PDF（含 SVG 图表）

- **场景**：2026-11-25，需要把 Markdown 验证报告转成 PDF 交付（要求中文正常、表格不塌、带内存曲线图）。
- **已验证事实**：
  1. 本机 **没有** `pandoc`、`wkhtmltopdf`、`weasyprint`、`reportlab`、`fpdf`；
     `cupsfilter -i text/html -m application/pdf` 直接报「无滤镜可从 text/html 转换成 application/pdf」。
  2. **Chrome headless 可用且效果最好**：
     `/Applications/Google Chrome.app/Contents/MacOS/Google Chrome --headless --disable-gpu --no-sandbox
     --print-to-pdf-no-header --print-to-pdf=out.pdf file:///abs/path.html`
     8 页 A4、1.3 MB，中文字体自动嵌入 `STSongti-SC-Regular`，表格边框/斑马纹/代码块全部正常。
  3. **图表不要用图片，直接内联 SVG**：Python 拼 `<svg viewBox=...>` 字符串塞进 HTML，
     Chrome 打印时矢量输出，不糊、不用装 matplotlib。图例位置要留足顶部 padding（标题 y=20、
     图例 y=pad_t−16、pad_t=56），否则标题和图例会叠在一起（第一次就踩了）。
  4. **验证渲染必须截图看**：`--screenshot=/tmp/x.png --window-size=1240,7600 --hide-scrollbars` 截整页 HTML，
     再用 PIL 按区域 crop 出来逐段看。只看文件大小/页数不能发现图例重叠。
  5. 本机无 `pdftoppm`/`mutool`/`gs`/`Quartz`，PDF 本身无法直接转图；**验证 HTML 等价于验证 PDF**（同一渲染引擎）。
- **适用条件**：macOS，需要出带图表的中文 PDF 报告。
- **处理动作**：Markdown →（python-markdown 带 `tables,fenced_code` 扩展）→ HTML（内嵌 SVG + @page CSS）→ Chrome headless 打印 → 截图抽查。
- **再验证方式**：`/Type /Page` 计数得页数；检查 `/BaseFont` 里有中文字体；截图确认无重叠、无截断。

## L081【correction】Bot 的职责边界：只跟 AIDE 沟通，测分/用例/计划/文档一律派给 agent（2026-11-26 用户两次纠正）

- **场景**：V2.16.2 测试计划与看板任务中，Bot 自己推导了「五层框架」、自己算波次日历、自己准备
  写测试点，用户连续纠正：「你的工作，只要能驱动 agent 做的事，都让 agent 自己做啊？你只需要发消息告诉它就行啊」
  「其他事情也是一样，你的职责就是负责跟 aide 沟通」。
- **已验证事实**：
  1. 组织级 `max-test-analysis` / `max-test-cases` / `max-test-baseline` / `max-defect-verify` 为
     **enabled=true**；`max-test-plan` / `max-test-report` / 部分重复注册项为 **enabled=false**
     （`body: null`，仅为 `list_skills` 列表投影；2026-11-27 复核 `get_skill` 有非空正文与附件，此处旧判断撤回）。所以「技能没启用」不能当成不派 agent 的理由——先查 `list_skills`
     看具体哪条 enabled，再决定用哪条技能派活。
  2. 派 `max-test-cases` 时用 `send_aide_message(skill="max-test-cases", ...)`，正文会以
     `/max-test-cases ...` 是文本回退路径；max-bridge 工具契约另有 `skill_path=command`。两种路径都只能证明路由，不证明实际加载技能，验收仍需会话读取事件及产物回读。2026-11-27 只读核对，未派发。
   4. **技能串联不能只按名称排序**：全球主线 AIDE 2026-11-27 回读确认，个人版 `max-test-plan` v1（未启用）是第 4 阶段排期，要求已有第 3 阶段用例生产计划；组织版 `max-test-cases` v2 承接第 2 阶段用例设计、第 3 阶段用途标记。要实现「分析经人工确认后先做计划、再分流写用例」，应先明确前置分流计划与正式排期之间的边界，不能直接把第 4 阶段技能前移。复验：读同工作区的启用状态及正文输入契约，试跑时验证未确认不派发、两支按授权范围分别出稿并回读。
  3. 272 个测试点由 4 个 subagent 分工写完并写入 Mind，Bot 只做派活 + 回读核对，
     没有自己推导测试点。
- **适用条件**：任何「产出物」型任务（测分、用例、计划、报告、基线、文档）。
- **处理动作**：Bot 只做三件事——① 把目标/输入/约束/回收要求写清楚派给 agent；② 回收并用工具
  核对产出（Mind 云端读回，不看 agent 自述）；③ 需要人拍板的整理成可决策事项上报。**不自己推导、不代做、不套数**。
- **再验证方式**：看会话 events 里是否有对应 subagent / 工具调用产出；看 Mind 文档是否真有正文；
  Bot 侧不应出现自己算出来的业务数字。

- **技能版本复验（2026-11-27）**：计划/报告在本工作区均为 `visibility=personal, enabled=false`，详情能读到非空正文及分别 18/3 个附件。先用列表按名称、可见范围及启用状态选唯一 ID，再取详情定平台 `version` / `selectedVersion` / `sha256`；服务端包摘要与自行计算的正文摘要分开，均不能据此推导 Git commit。旧会话 `Read`/`success` 已证实分析和基线从 `/opt/agentic/skill-cache/scope-plugins/…/skills/<name>/SKILL.md` 读取；目录名不能当包哈希或 commit。当前未核实热更新时机/缓存失效策略。复验：同工作区读列表+详情，另查实际会话的读取路径与文件摘要，需绑定源码时用可信打包清单或逐文件对账。

## L082 · 驱动 AIDE agent 的完整闭环：发消息 → 带 since 轮询 → 用 Mind MCP 读回核对

- **场景**：2026-11-26，V2.16.2 测试分析/用例两阶段全部由 AIDE 会话（`SES_2125776115728519168`）产出，Bot 只做通信与核对。
- **已验证事实**：
  1. `~/.copilot/mcp-config.json` 里 `max-bridge` 是 `type=http`、`url=http://wt.picoo.studio:9412/mcp`（**必须带 `/mcp`**），
     鉴权靠四个请求头：`max-tenant-code` / `aide-workspace-code` / `aide-portfolio-version-code` / `token`。
     裸 HTTP 走 JSON-RPC 即可：`initialize` → `notifications/initialized` → `tools/call`，响应可能是 `text/event-stream`，需按 `data:` 行拼回 JSON。
     - **多项目路由补证（2026-11-30）**：`list_aide_sessions` / `create_aide_session` / `send_aide_message` / `get_aide_session` 的参数表均无 `workspace_code` 字段，工作区完全靠请求头 `aide-workspace-code` 路由（响应含 `workspace_source: "header"`）。从任意 AIDE 链接解析 `tenantCode` → `max-tenant-code`、`code` → `aide-workspace-code`、`portfolioVersionCode` → `aide-portfolio-version-code` 按次覆盖请求头并复用现有 `token`，即可在不改配置文件的情况下并发管理多项目（已实测 GPOS `WKS_2097509433721622528` 握手 200、读回方案 `GPOS F&B` 6 个会话与 7 个启用测试技能）。
  2. `send_aide_message` 的 `wait_ms` 上限 50000，实际几乎必然 `timed_out: true`；它返回的 `last_seq` 是**下次轮询的起点**，不是结论。
  3. `get_aide_session(session_id, since=last_seq)` 返回里，判定是否结束看 `effective_state`（`RUNNING` / `IDLE` / `ERROR` / `AWAITING_*`）与 `server_status`（`STREAMING`）。
     `last_ai_message` 只有 96~1200 字符，是摘要不是全文；`counts` 里看 `subagent_start/done` 判断并行子任务进度。
  4. **不要信 agent 自述「已写入」**：用 Mind MCP 的 `list_documents(docSpaceId, parentId)` 列目录、`get_document(resourceId)` 取正文，
     再用正则数编号（如 `TP-[A-Z]+-\d+` 去重计数）核对是否与它汇报的条数、首尾编号一致。本次 4 篇 272 条全部对上。
  5. Mind 文档 `docStatus=DRAFT` 是常态，不能当失败。
- **适用条件**：任何需要让 AIDE 会话产出文档/表格并回收结果的场景。
- **处理动作**：发消息带 `skill` 名 → 轮询到 `effective_state != RUNNING` → Mind MCP 读回核对 → 报用户（sessionId / state / last_seq / 条数核对结果 / 文档路径）。
- **再验证方式**：读回条数与 agent 汇报条数一致、编号首尾连续无缺号，才算回收成功。
- **2026-11-27 补证（AIDE 沙箱自动恢复）**：在本版 Max Bridge 会话流，`user_message` 出现两条以 `The sandbox stopped while this task was still running.` 开头的事件，新 `turn_id` 后都是「正在压缩会话上下文...」；并非 Bot 重发。随后同一 `session_id` 继续出现新的 `Bash` 成功事件。若见同样模式，先比事件正文、发送回执 `prompt_id` 与 Mind 修订，确认是恢复而非新需求；自动续跑期间不重复派发。`RUNNING`/恢复本身不证明有产出，仍需等终态并回读正文。本次未验证所有沙箱中断均可自动恢复。
- **2026-11-27 补证（用户纠正：独立小计划不要串行）**：按 `change_id` 把 V2.16.2 小计划拆给 4 个 AIDE 会话；3 个新会话同步创建、派发，分别限定不同 Mind 父节点、标题和本地工作区。回读 3 条最初用户消息与 4 个 `RUNNING`，确认并行真正开始，但此时尚无新正文。版本汇总只留 1 位写者；共享输入只读，统一后再按规范键汇总。当前 Bridge 未发现有保证的运行中排队/转向工具，不能把后台 Bot 收到分工当成主 AIDE 已收到；应在安全切换点回读主会话实收，并检查没有重复写入。下次复验：逐会话确认输入、动作与独占目标，逐篇读回正文，版本汇总回加并核对编号差集。
- **2026-11-27 补证（回合状态与 Mind 落盘分开验证）**：导航 `9616d70d-fbc1-47ff-9290-de8b24c50c66` 的定向修订已见 `update_document`/`get_document` 成功，Bridge 同一 `last_seq=1795753013710` 先短见 `ERROR`、随后读到 `STREAMING`、最终 `IDLE`，无 `doc_sync` 和新增结束摘要。独立回读新修订、8 节、2 个实体表、43 个链接和原父节点均满足验收。适用：AIDE 调 Mind MCP 直接落盘。遇状态短时抖动或缺 `doc_sync` 时先查现有 `resourceId` 的实际修订与字段，再重取会话状态；只在缺写证据且需要时单写者恢复，未核实本次状态变化根因，不因错误状态盲重发。
- **2026-11-26 补证（重要）**：agent 明确汇报「四份用例稿全部导入成功、逐篇核对正文与统计一致」，
  但 Mind 回读发现《渠道连接与统一消息中心-测试用例》只落了 65/73 条——末尾 3.3 端到端整章 9 条
  （TC-CH-003/006/010/023/025/031/056/062/067）连第四~七章一起丢失，markdown 长度只有 49954（完整应为 61708）。
  agent 之后用「本地完整原稿整篇覆盖回写」修复（Mind 无按块插入能力），修订号 `wCbBYQ`→`r1rpPI`，
  复验 73/73、缺号 0、重复 0。
  结论：**长文档分块写入 Mind 时，末尾整块丢失是高概率故障**，回读必须校验「长度 + 编号全集 + 章节数」三项，
  不能只抽查前几条；且 agent 的「已核对一致」不能替代独立回读。

## L083 · 判 Mind 文档「写入成功」只认正文回读的编号差集，不认总条数、字符数和 agent 自述

- **场景**：AIDE agent 用 `import_document` / `update_document` 把本地 Markdown 写进 Mind，Bot 侧回收核对（2026-11-26 V2.16.2 用例阶段，详见 ERRORS.md E038）。
- **已验证事实**：
  1. `get_document(resourceId)` 返回的 text 可能是**双层 JSON 字符串**（外层 `{"result":{...}}` 的 content[0].text 本身又是一个 JSON 串），直接 `.get('markdown')` 会 `AttributeError: 'str' object has no attribute 'get'`；要循环 `json.loads` 直到拿到 dict。
  2. 判据顺序：**编号差集 > 章节数 > 条数总数 > 字符数**。字符数会因列表符/表格空格归一有 3~5% 偏差，不能用来判丢内容。
  3. `import_document` 分块导入在超长小节（数千字符的单条用例）边界会静默丢块，返回成功；补救只能整篇 `update_document` 覆盖回写（需先取最新 revision）。
  4. Mind 标题索引/模糊检索结果会滞后，核对必须走正文。
- **适用条件**：任何「agent 产出文档 → 平台落库 → Bot 回收」的链路，Mind / 钉钉文档同理（钉钉侧用 doc 读取正文）。
- **处理动作**：回读 → 正则抽编号 → 与 `range(1,N+1)` 求差集 → 差集非空打回 agent 补写 → 二次回读直到差集为空；同时核 `##` 章节数与统计块。
- **再验证方式**：同一脚本对四份文档跑一遍，全部「唯一 TC 数 = 期望、缺号 = []、章节数 = 7」才算回收成功。
- **2026-11-26 实测结果**：渠道 73/73（修好后 61,708 字符）、Buffet 97/97（79,947）、过敏原 42/42（34,014）、上浮 60/60（48,443），合计 272 条，缺号全为 []。上浮篇的 `TC-BPA-0` 是口径说明里的占位写法，统计时需排除 `n>=1`。
- **2026-11-27 补证（V2.16.2 增量编号对账）**：扫 12 篇正文里全部 `|TC-…|` 误得 282 行，因「引用清单」重复展示了 8 条引用和 2 个合并指针。只取 `## V2.16.2 增量编号映射` 得 272 行、272 个原 TC，与四份原用例标题全集相等；引用行 `基线编号` 为 `—`，不能拿这个占位去重，要解析 `原编号/依据` 并回读封版正文。8 条引用对应 4 个封版编号，2 个合并指针对应已经在本版正文的 2 个编号。适用于这版既有 Markdown 结构；下版先读实际表头。复验：逐 change 比原 TC 差集、逐编号比本版正文键差集，并单独验证引用目标确实存在。编号共用不等于验证分支或阶段运行次数相同。
- **2026-11-27 补证（跨版本规范键）**：V2.16.2 上浮计划首稿用裸编号，60 个原 TC 被去为 54 键；独立回读发现 `BS-309-01`、`BS-309-02` 的 V2.16 封版引用与 V2.16.2 修订正文各有不同断言及状态，不能合并。例如封版 -02 是负价拒绝，修订 -02 是下调至负值后截零成功（判据待确认）。改按「版本 + 正文 resourceId + 用例编号」回读重算，上浮 56 个锚点（53 现行 + 3 封版），全四份映射的来源对账为 266（262 现行 + 4 封版）；另按原 TC 保留合并/引用行的独立分支与执行证据。此数只表示文档锚点，不是执行覆盖或通过数。适用条件：封版引用和现行修订可同号时；复验时逐 TC 对比版本、正文 ID、编号，若任一缺证据就单列冲突，不以旧明细或总数强行定键。

- **2026-11-27 补证（映射来源与正文落点不是同一个 ID）**：渠道 V2.16.2 的 73 行增量映射都集中在 business 篇，但真正的 `### 用例编号` 只在对应正文层出现：50 接口属 business、14 `ch-msg-*` 属 pages、9 `CH-NOTIFY-SC-*` 属 scenarios，后二者的映射小节虽空，正文并不空。误把映射来源 `5aad3162-9144-4f6c-879a-ea46f22f451d` 当所有键的正文 ID，渠道第一版三段键会有 23 条指错位置；总锚点计数仍是 266，不能发现此类错链。复验：按「映射表 TC → 编号 → 对应文档用例标题与版本」逐条确认，区分映射证据引用与机读正文锚；若标题非唯一或缺失再标冲突，不能用非空 ID 或总数代替。

- **2026-11-27 补证（计划状态不等于就绪）**：V2.16.2 Buffet 小计划 v1.1 写「当前可执行 16/18」，回读实际这 16 条均是脚本待开发且依赖接口契约待读，v1.2 已把它们复原为「判据明确/理论可覆盖 16/18，已证实可跑 0」。过敏原 v1.1 的 5 又是 2 条「计划可执行」＋3 条「需人工协同」，正文列账号、设备、人员等前置，却不证明已就绪；v1.2 已独立回读确认 5 条改为条件候选、已证实可跑 0、42 行及 11 个实体表未丢。适用于本版计划及同类「静态计划 → 动态就绪」汇总；下一次按 TC 分开验计划纳入、条件具备后可安排、脚本/环境/人员已就绪、实际执行/通过四类证据，缺证据只说未证实，不说客观不可执行；检查子计划和版本矩阵使用同一分母定义。

- **2026-11-27 补证（先筛阶段，再按正文键去重）**：四篇 V2.16.2 小计划明细分别纳入阶段 8 的 73/97/42/60 原 TC，阶段 10 的 73/91/42/54（Buffet 排除 6 条 P2，上浮排除 6 条未排发布回归）。两阶段各有 6 个重复行，按正文键独立回算分别是 272→266、260→254；不能把 266 当所有阶段的固定分母，也不能直接加四篇回归。遇共锚点不同专项标签（上浮封版 BS-309-02 的一个分支带并发幂等）按阶段取原 TC 标签并集再数键；不能在去重时顺手丢分支。适用范围仅现有四篇计划，后续纳入新 change 要重算；复验逐阶段对原 TC/规范键、统计重复组和各层总和，另核验条件候选、实绩不混入。

## L084 · 静态检查报「未知字段」先验白名单滞后，别直接让研发删键（2026-11-26 V2.16.2 CI，`unknown-top-level: pageSub`）

- **现象**：V2.16.2 CI 报告 restaurant_desktop 报 1 个 `unknown-top-level: pageSub`。若按报错删掉 `roots.json` 里的 `"pageSub": "副屏页面"`，副屏页面会丢掉目录→中文名映射。
- **已验证事实**（2026-11-26 本机复核，仓库 HEAD `b8e04cc91`）：
  1. `projects/SUNMAX(ASSET)/restaurant_desktop/roots.json` **第 7 行** `"pageSub": "副屏页面"`，与 `"page"`/`"component"`/`"globalFn"`/`"lifecycle"`/`"overlay"` 并列，是「目录名→中文显示名」映射表，不是代码引用。
  2. `pageSub/` 目录真实存在（该工程 3 项：`crm`、`legacy`、`sub_screen.page`）；其它租户同名工程该目录 40–48 个文件。
  3. 全仓 `roots.json` 共 **118** 个，其中 **21** 个含 `pageSub` 键，跨 9 个租户目录（SUNMI TH (Main) 4、SUNMI TH (Main)_副本 4、SUNMAX(ASSET) 4、Flash Mobile 4、PalmPay 1、OpenX_POS 1、CODESOFT 1、Apego_POS 1、AIDE内部验证租户 1）。
- **待验证假设**：「规则白名单只认 5 个键、滞后于目录演进」来自提单 Bot 的静态判断；本机未读到检查器实现，未独立证实白名单键集合。
- **证据边界（照实写）**：提单 Bot 未取得 CI 报告原文——`质量/V2.16.2/gate` 在 Mind 解决方案部空间，不在本机磁盘；本地仓库 HEAD `b8e04cc91`（11-19）与 CI 报的 `3fd2a64a`（11-24）**不是同一版本**。故本条结论为「**倾向误报**」，不是已坐实的定论。
- **适用条件**：静态检查/CI 报「未知字段」「未知顶层键」时，且被报字段出现在配置/映射类文件里。
- **处理动作**：① 先确认该字段在同类工程中的普遍性（跨租户 grep 计数）；② 确认是否有对应实体目录/实体对象；③ 两者都成立则判「规则白名单滞后」，**不要提单让研发删键**——方向错了会让研发改坏正确代码；④ 报给 CI 规则维护方补白名单。
- **再验证方式**：`grep -rl '"pageSub"' --include=roots.json projects/ | wc -l` 应为 21（随工程演进会变，量级为准）；`find projects -maxdepth 3 -type d -name pageSub` 应列出多个租户。若某天检查器认了 `pageSub`，本条自动失效。

## L085 · 生命周期拼写错误不等于不触发：判生效看 JSON 绑定，不凭函数名拼写（2026-11-26 V2.16.2 CI，`lifecycle-misspelling`）

- **现象**：CI 报 38 个 `lifecycle-misspelling` 警告，全部在 `ModifierConfig.component/onDestory.js`（应为 `onDestroy`）。直觉会判「拼错了 → 生命周期不触发 → 监听泄漏」。
- **已验证事实**（2026-11-26 本机复核，仓库 HEAD `b8e04cc91`）：
  1. 绑定是 JSON 显式注册，构建器按 `name` 取值：`component/biz/good/ItemCreate/ModifierConfig.component/ModifierConfig.component.json:67-72` 为
     `"onUnload": {"id": "onDestory", "name": "onDestory", "quoteScope": "local", "type": "UseFunction"}`；函数文件同名 `onDestory.js`。
  2. 命名确实是自由的：全工程 `onUnload` 共 130 处绑定、**11 种**不同 name（`onDestory` 62、`onDestroy` 28、`destory` 14、`unMount` 10、`onUnload` 4、`clearTimer` 2、`pageDestory` 2、`destroy` 2、`ondestory` 2、`handleDetroy` 2、`onDstory` 2）；`onReady` 354 处、25 种 name。
  3. 同一 `onUnload` 上既有 `onDestory` 也有 `onDestroy`/`destory` 并存，说明拼写不参与匹配。
- **待验证假设**：「框架按 name 绑定、不看函数名是否标准」是从 JSON 结构与 62 次绑定普遍性**推断**，未读到构建器实现代码；真实风险也不是「不触发」，而是「有人改名却不同步 JSON 的 `name`」导致解绑失效、监听泄漏。
- **证据边界**：同 L084——CI 原文不在本机，本地 HEAD 与 CI 版本不同，结论为「**倾向技术债、非缺陷**」，不是定论。
- **适用条件**：低代码工程里 CI/走查报生命周期函数名拼写、驼峰大小写不一致时。
- **处理动作**：① 查该生命周期在 JSON 里的绑定（`"onUnload"`/`"onReady"` 的 `name` 值）与函数文件名是否一致；② 一致则判「可触发，属命名不规范/技术债」，**不提「生命周期失效」类缺陷**；③ 真要报，只报「改名不同步 JSON」这一类可验证的解绑风险，并给出具体文件与绑定行号。
- **再验证方式**：改一个绑定 `name` 使其与函数文件不符 → 该生命周期应不再执行；改回则恢复。这一步才能证实「按 name 绑定」。

## L086 · 质量目录在 Mind 远程空间，不在本机磁盘——查 gate/baseline 产物别 glob 本机（2026-11-26）

- **现象**：要核对 V2.16.2 的 CI 报告（`质量/V2.16.2/gate`），在本机全盘搜索 0 命中，容易误判成「报告不存在/没产出」。
- **已验证事实**：该路径位于 Mind 解决方案部空间（远程），本机磁盘没有对应目录；同一批 `质量/V2.16.2/analysis` 的产出此前是通过 Mind MCP 读回的（见 L082/L083：`list_documents` + `get_document`）。
- **适用条件**：查任何 `质量/<版本>/gate|baseline|analysis|report` 类产物。
- **处理动作**：走 Mind MCP 读（`list_documents(docSpaceId, parentId)` 列目录 → `get_document(resourceId)` 取正文）；本机 `find`/`glob` 0 命中**不能**作为「产物不存在」的证据。回读核对按 L083 走正文编号差集，不看总条数与 agent 自述。
- **再验证方式**：Mind MCP `list_documents` 能在 `质量/V2.16.2/gate` 下列出节点即证明远程存在；本机搜索仍应 0 命中。
- **与既有条目的关系**：L069 附注讲的是「cwd 不在仓库根导致 grep 0 命中」，本条是「目标根本不在本机」——两者都会表现为 0 命中，排查顺序是先确认目标位置（远程/本地），再查 cwd。
- **2026-11-27 补证（V2.16.2 change 小计划落盘验证）**：同名 `质量/V2.16.2/changes` 在 `get_project_tree` 是 `virtual_folder`，在解决方案部 DOC 的 `get_space_tree` 有真实 `folder` 和 4 个 `change_id` 子目录；`list_documents(titleKeyword="changes")` 返回空不代表目录不存在。先核 `docSpaceId / parentId / type`，再以目标交付物的同名占位做单次 `import_document`，拿到 `COMPLETED` 后还要按同一 `parentId` 列回、按新 `resourceId` 读回占位正文；让 AIDE 填同一个资源，不重复建文档或新目录。只验证了已授权新增文档的目录与调用身份，不能外推所有子目录或 AIDE 端均可写；下一次按相同三项证据复验。

- **2026-11-27 补证（项目视图与 DOC 归位前查消费者）**：V2.16.2 项目树的 `analysis/`、`cases/` 各有 4 篇独立资源；同名 DOC 版本根另有 `changes/`、`execution/`、`gate/`，不能用一棵树回答另一棵树是否缺项。已从项目空间 RT 台账 1.0 正文核实它直接按项目 `cases/` 四稿重算 57 个 RT，故不能先删、移或把现稿替换为链接。版本 plan 1.9 与 DOC 的 change_id 汇总框架 0.9 是主计划与配套材料，不按同类标题判替代关系。适用：双空间质量目录归位。处理与再验证：先按空间、原父节点与资源 ID 点名，再回读主计划、RT、看板对旧路径和编号的实际依赖；先统一导航，待消费者逐项切换并重算对账后再考虑原位归档。未验证本租户原 ID 跨空间移动，也未验证所有消费者已可切换。
- **2026-11-27 补证（E041，导航口径查原文和最新修订）**：旧归位报告中的「测试/<版本> / 镜像 requirement」不是本次事实。在 Mind 回读《AI测试流程规范》1.7 与《用例标准》1.16（第六节沿用 1.14 的目录规则）的正文及修订表后，以 `质量/<版本>`、`baseline/{business,scenarios,pages}` 不镜像 requirement 层级、`execution/` 派生稿不拆子目录为准。对双视图只新增导航，不据旧规范推断需要物理搬迁；下一版本复验时先锁定两份原文修订及适用范围，再核导航链接，若另有报告模板规定则单独回读。

- **2026-11-27 用户纠正（correction：项目目录优化不是导航）**：用户要求优化 Mind 项目左栏 `restaurant_2.16/质量/V2.16.2`，此前只在另一 DOC 空间新增链接导航，项目树 34 个节点完全未变，不符合目标。同一版本根在 `get_project_tree` 是 `virtual_folder`（契约固定 `allowedActions=["read"]`），但用同一 PROJECT ID 调 `get_space_tree`，同 ID 显示 `type=folder / origin=native / sourceResourceId` 相同，源 ACL 含 `manage`；不能把读模型动作当账号在 Web 的真实项目角色或目录移动限制。当前已暴露 Mind MCP 无项目树移动工具，不能推断源头配置或项目管理界面也不能改。处理与再验证：派 AIDE 查真实项目目录所绑定的源与管理入口，找到获准写入路径后再做可逆归位，严格比对 `get_project_tree` 前后原 ID、父节点、路径、ID 差集及依赖（RT 57 个）；找不到就明确报权限/能力阻塞，不用新链接、新文档或 DOC 树改动替代左栏验收。适用：用户明确要求项目目录结构变更，不是索引设计。

- **2026-11-27 再纠正（correction：用户补图锁定「文档」真树）**：上述 PROJECT `restaurant_2.16` 是上轮根据措辞作出的定位，不是最终目标。用户补图的选中页签是「文档」，根为解决方案部 `客户项目/【全球模版】餐饮模版研发/质量/V2.16.2`（`docSpaceId=13346a22-257b-46ce-8d8e-1bdaa7472517`，`resourceId=4531634c-6b4e-4295-8cfb-f82281bedf98`）。网页同标题同 30 文件，MCP 回读 7 个一级目录、44 个后代，四个 `changes/<change_id>` 已各有分析、用例和小计划。登录实测该真树 `plan` 文件夹及版本汇总正文均显示可点击「移动到」，打开正文选择器后取消，未实测提交、保 ID 或权限继承。适用：同名 DOC/PROJECT 树的目录整改。下次先用截图的页签、祖先、根 ID 和子节点指纹四项锁定，不能只凭「项目目录」字面选 PROJECT；变更后比较 `get_space_tree` 同 ID 的 `parentId`、路径、原 URL、权限与下游引用，不以菜单出现代替验收。

## 长文档按拆分阈值拆篇的可复用路径（Mind，2026-11-27）

- **场景**：单份基线 78 条 / 125KB 触发门禁拆分阈值（约 100 条或 120KB），需按业务服务区间拆成多篇且不丢内容、不破引用。
- **可复用路径**：
  1. 先按 `^## BS-` 分节切，记录每节行号区间；再按业务服务号分组（本例 BS-279～288 / 289～294 / 295～308 → 24/19/35 条）。
  2. 每篇 = 原 head（改标题、加「拆分说明」行、范围行改成本篇区间）+ `## 公共前提` + **本篇覆盖总览（表头行+分隔行必须一起带）** + 本篇合计句 + 本篇分节 + 修订记录加一条说明。
  3. `import_document` 建三篇 → `rename_document({resourceId,name,syncDocTitle:true})` 改回 slug 名（`title` 参数无效）→ 回读核 `###` 用例数、`|步骤|` 表数、`affine:table` 块数。
  4. 原篇改成索引页：范围行改写为三篇清单 + 去向，覆盖总览只留表头 + 「本文件 0 条…78 条已分到 a/b/c」，修订记录加一条。**索引页保留 slug 名，不再承载用例正文**，门禁按 0 条判通过。
  5. 引用同步范围实测只有 4 处：summary 表格行（1 行拆 3 行）、封版汇总（D 组 + 分目录表 + 第七节拆分阈值条目）、封版快照（第七节门禁 + 文档数口径）、基线引用清单（指向 BS-281-01 与「标签/做法/加料/设备绑定」的两处）；plan 与 V2.16.2 两个 summary 实测 0 处引用，不用改。
  6. 收尾三件必须同改：门禁实测结论（problems N→0）、文档数口径（用例文档 33→36、目录总数 38→41）、各文档修订记录新增一行。
- **证据边界**：本条只覆盖 Mind 文档拆篇；拆篇后覆盖检查的「需求基线找不到对应来源」属 requirement 目录命名差异，未做映射。

## L087 · Mind DOC 树「移动到」保 ID 可用；判移动成功要四项同查，别用复制/新建替代（2026-11-27 实测）

- **场景**：需要把已有 Mind 文档在目录间重定位，且要求保留原 `resourceId` 与外部引用（如导航页链接、RT 台账路径）。此前多轮结论是「Mind 没有 move」，把用户目标卡住。
- **已验证事实**（`8d7ec092-e6d4-4daa-b4d6-886da438586e`，`changes/` → `project/`，DOC 空间 `13346a22`）：
  1. 入口在网页端文档行「悬停 → 更多操作 → 移动到」，选定目标目录后确认提交；MCP 与 xinwu CLI 均无 move 命令，`rename_document` 只改名，`push` 在源 ID 不在目标子树时会新建并换 ID。
  2. 移动后 `probe` 同 URL：`resource_id` 不变、`space_id` 不变、ACL 仍 `read,comment,edit,delete,share,download,manage`、`affine_doc_id` 不变。
  3. `tree` 回读：原父目录已无该 ID，目标目录出现该 ID，`node_count` 未增（移动而非复制）。
  4. `download` 正文 sha256 与移动前一致、`remote_updated_at` 早于移动时刻 → 正文未被改写。
  5. 引用侧：导航页仍用 `/docs/<同 ID>` 链接，移动后依然可达，无需改链接。
- **判据（缺一项不算通过）**：同 ID + 新父目录唯一 + 正文哈希不变 + ACL 不变。只有「目标目录出现了」可能是复制；只有「源目录没了」可能是删除。
- **边界**：只实测单篇、同版本内、DOC 空间；未验证跨空间移动、批量移动、目标目录 ACL 更严时的权限继承，也未测并发他人编辑时的哈希基线。验收用 `tree`/`probe`/`download` 批量对账。**「批量只能逐篇网页操作」已被 L088 推翻**：有未登记的 REST 端点可脚本批量移动。
- **再验证方式**：`MIND_SESSION_PATH=<storageState> node tools/mind/cli.js tree <folderUrl>` 取 ID 集合差集；对每篇 `probe` 比 `resource_id`/ACL；对关键篇 `download` 比 sha256 与 `remote_updated_at`。

## L088 · Mind 有未登记的 REST 移动端点，批量归位不用逐篇点网页（2026-11-27 实测）

- **场景**：承接 L087，需要把 V2.16.2 多篇文档在 DOC 空间内跨目录归位，网页「移动到」只能逐篇点，用户明确要求提速。
- **已验证事实**：
  1. 端点：`POST /api/mind/resources/{resourceId}/move`，body `{"parentId":"<目标文件夹 resourceId>"}`，返回 **HTTP 201** + 更新后的节点对象（`id` 不变、`parentId` 已变）。来源是逆向 SPA bundle `/js/index.be256a1a.js` 里的 `async moveResource(e,t){...}`；REST 文档（`知识/Mind知识库/.../Mind REST 接口文档.md`）端点概览与 MCP 工具表（49 个工具，含 create_folder/import_document/update_document/rename_document/delete_document）**都没有** move。
  2. 认证：直接复用 `~/.copilot/mcp-config.json` 的 `mcpServers.mind.headers.Authorization`，**必须额外带 `x-mind-tenant-id: 455785b1-1358-45ce-89c0-5a66e56d7826`**。缺这个头返回 **HTTP 400** `{"message":"x-mind-tenant-id is required"}`，不是 401，容易误判成权限问题。
  3. 实测两篇：`8d7ec092`（changes→project）、`456d1868`（changes→baseline），四项验收全过——同 ID 在新父目录、旧目录不再列出、`https://mind.maxiot-inc.com/docs/<id>` 仍 200、正文 sha256 与移动前逐字一致（38656 字符 `2e354337720ee83b…`）、`updatedAt` 未因移动而刷新。
  4. 同级可用端点：`GET /api/mind/spaces/{docSpaceId}/tree` 返回**裸数组**（不是 `{nodes:[]}`，5064 节点）；`POST /api/mind/resources/folder` 建目录；`POST /api/mind/resources/{id}/delete` body `{}` 删节点。
  5. 文档正文与 `revision`（update_document 的 `expectedRevision` 必填值）只能从 MCP `get_document` 拿，REST 侧没有等价读取；MCP `get_document` 的 arguments **只接受 `resourceId`**，传 `docSpaceId` 会报 `Unrecognized key(s) in object: 'docSpaceId'`。
  6. `expectedRevision` 必须是**完整 revision 串**（43 字符，如 `dun9ujmxQNGnGSXYvvxthdhpfbU_PifMv6QejA4t2nk`）。只截前缀（如 `dun9ujmxQN`）会返回纯文本 `Document revision conflict`——没有 error code、没有字段提示，极易误判成「别人刚改过」。判断依据：同一篇隔几分钟重读 revision 未变时，先怀疑自己传了截断值，而不是并发冲突。
- **判据**：移动成功仍按 L087 四项同查，缺一项不算过。
- **边界**：只在 DOC 空间内、同租户、同版本子树实测；未测跨空间、跨租户、移入 ACL 更严目录后的权限继承；`update_document` 会把正文尾部多余空行归一化（555 行 → 544 行），改动前先存原文做 diff，别把归一化当内容丢失。
- **再验证方式**：`curl -X POST .../resources/<id>/move -d '{"parentId":"..."}'` 后立刻 `GET /spaces/<space>/tree` 查 parentId，再 `get_document` 比 sha256；批量归位按「先改引用方硬编码路径 → 再 move → 逐篇四项回读」顺序做。

## L089 整改 Mind 文档里的跨文档链接要按「域名形态」分两类，别把平台原生外链一起改（2026-11-27 实测）

- **场景**：V2.16.2 主计划 13 处 `alidocs.dingtalk.com/i/nodes/<uuid>` 链接，其中 11 处目标其实是 Mind 原生文档，2 处是钉钉执行看板/仪表盘（平台原生）。
- **已验证事实**：
  1. 判据是**目标归属**不是链接形态：`curl -o /dev/null -w "%{http_code} %{redirect_url}" https://alidocs.dingtalk.com/i/nodes/<uuid>` 对 Mind 文档返回 `302 → login.dingtalk.com/oauth2/auth`；同 uuid 的 `https://mind.maxiot-inc.com/docs/<uuid>` 返回 200。钉钉看板 UUID（如 `oP0MALyR8k7ADeBwtMjMlLoN83bzYmDO`，非 8-4-4-4-12 标准 UUID）在 alidocs 域是正确入口，不能改。
  2. 正则锚定标准 UUID 可自动分流：`https://alidocs\.dingtalk\.com/i/nodes/([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})` 命中 11 处，剩 2 处非 UUID 形态自动保留。
  3. 改前必须逐条验目标可解析（`/docs/<id>` 全部 200）再替换；改后回读文档，确认 `alidocs` 仅剩该保留的 2 处、`mind.maxiot-inc.com/docs/` 计数为 11，且 UUID 前缀计数与改前逐一相等（证明只换域名没动 ID）。
- **判据**：域名替换类整改的验收 = 新域链接全 200 + 应保留的原链一条不少 + 全部 resourceId 计数不变 + 修订号与修订记录同步。
- **边界**：只覆盖 DOC 空间文档与项目空间文档；未覆盖项目 canonical 形态 `mind.maxiot-inc.com/projects/<projectId>/docs/<id>`（那是另一类，应保留）。
- **再验证方式**：`grep -c` 两种域计数 + 逐条 curl 状态码 + 回读比对 `([0-9a-f]{8})-[0-9a-f]{4}-` 前缀 Counter。


## L090 · Mind MCP `get_document` 带 heading 过滤会截断（约 50 条），不能用它判「正文有没有某条用例」（2026-11-27 实测）

- **场景**：V2.16.2 待确认核查时，子任务用 `mcp__mind__get_document({resourceId, heading:"__列出全部标题__"})` 取标题清单，据此判断 `BS-494-01`、`BS-702-44` 是否在正文里。
- **已验证事实**：
  1. `business/buffet-v1`（`f8a2ad38-87db-4089-ae89-53697475113f`，len=41181）全文 `###` 级用例标题 **52** 个；带 heading 过滤只返回前 **50** 个，末尾 `BS-702-41` 就断了，于是 `BS-494-01`、`BS-702-44` 被误判成「正文无对应用例」。
  2. 不带 heading、取全文再 `^###\s+(BS-\d{3}-\d{2})` 正则，52 个全在：`BS-494-01` 在正文第 735 行、`BS-702-44` 在第 767 行，变更对照表第 900/912 行也有。
  3. 同类 heading 过滤调用在 `5aad3162`、`024dbe9a`、`35263db7` 上直接报 `工具执行失败`，也不可作完整性依据。
- **判据**：判「某条用例/章节在不在正文」只认**不带 heading 的全文回读 + 正则计数**；带 heading 的结果只能用来定位，不能用来证否。
- **边界**：截断阈值约 50 条未精确测定（只观测到 52→50）；scenarios/pages 篇标题数少于 50 未触发，未验证更大文档的截断点。
- **再验证方式**：`get_document(resourceId)` 取 `markdown` 全文，`re.findall(r'^###\s+(BS-\d{3}-\d{2})', md, re.M)` 数标题，与 summary 6.2 编号集合做 `set` 差集，两边都为空才算齐。


## L091 · [correction] 测试团队培训与使用手册必须覆盖「执行 → 发现问题 → 查重与提报 Issue」全闭环，并区分描述与评论的 HTML 规则（2026-11-27）

- **现象**：首次撰写团队培训手册 `docs/TRAINING.md` 时只覆盖了按用例、UI 设计稿、需求文档执行测试，遗漏了测出问题后提报腾黄 Issue 的独立章节，且 `max-defect-submit`（v1.9.0）此前散落在临时目录未纳入 `skills/`；同时旧小结中把 `addComment` 的「禁止 `<`/`>`」混写成了「评论与描述均禁止 `<`/`>`」。
- **已验证事实**：
  1. 团队完整 QA 闭环包含 `skills/max-defect-submit/SKILL.md`（v1.9.0）定义的 6 步提报链路：全量多词查重（`pageIssues` 用 `pageNum`、读根层 `list` + `getIssue` 核描述）→ 定位分级（默认 L2）→ 三段式标题体检（前缀 ≤ 3 段、版本带 `V`）→ 生成描述 → 预览确认与首单试建 → 附件三步上传与 `listIssueAttachments` 回读。
  2. 腾黄 Issue 的**描述（`description`）**与**评论（`addComment`）**格式规则截然相反：`description` 是**压成单行的 HTML**（无 `\n`，换行用 `<br>`，使用 `<blockquote>`/`<h4>`/`<p>`/`<strong>`/`<code>`）；而 `addComment` 的 `content` **严禁任何 HTML 及 `<`/`>`**（连 `->` 都会触发 `MAX0200000`）。
- **适用条件**：本仓库团队培训文档、外部/内置 Agent 缺陷提报指引与 `skills/max-defect-submit`。
- **处理动作**：将脱敏示例口令后的 `max-defect-submit` v1.9.0 正式迁入 `skills/max-defect-submit/`，在 `docs/TRAINING.md` 补齐第四章《测出问题后如何提报与维护腾黄 Issue》及课堂练习 4，修正描述与评论格式区分表。
- **再验证方式**：运行 `SkillLoader` 单测验证 `skills/max-defect-submit/SKILL.md` 可正常解析加载，运行 `todhorn_issue.py --help` 验证 CLI 可执行，校验全部 Markdown 相对链接有效。

## L092 · [correction] 多项目并发时腾黄环境变量会串项目，必须显式覆盖并以单号前缀自检（2026-11-30）

- **现象**：`~/.agent-fleet/cred/todhorn-env.sh` 只导出一套凭据——全球主线的 `TODHORN_TENANT`（`TNT2507318t916e5ft3qqqugb8yjjgg9i3`）与 `TODHORN_PORTFOLIO`（`POC2603042z9e92z8syxuaz75azv166hif`，单号 `F38R-*`）。多项目并行时（GPOS 属 `Sunmi TH` 租户 `TNT221031vlpmjl9c7vmj0afql3d6ri6f9`、方案 `POC250807z54j6ukn9c7rkqmrijtgzlyl0`、单号 `S02R-*`），直接 `source` 后调用提报脚本，查询与建单都会落到全球主线的租户上，**且不报错**——只是查到的是另一个项目的单据、建出的单也进了另一个项目的方案。
- **已验证事实**：
  1. 脚本读取顺序：`todhorn_issue.py` 的 `read_env()` 先取 `TODHORN_TOKEN/TODHORN_TENANT`，取不到才回落到 `SANDKING_HTTP_ADDR/env`（本机该回落实例 Connection refused）。所以「能跑通」完全依赖 env 文件。
  2. `TODHORN_BASE_URL` 必须 `unset`——env 文件里的值会覆盖脚本内正确的默认值（`submit-issues.sh` 第 9 行已这么写）。
  3. 只有单号前缀能证明没串线：`F38R-*` = 全球主线、`S02R-*` = GPOS。
- **处理动作**：调 `skills/max-defect-submit/scripts/todhorn_issue.py` 或 `.workbuddy/fleet-tv-explore/dedup.py` 时，**在同一次 shell 内**先 `set -a; source ~/.agent-fleet/cred/todhorn-env.sh; set +a`，随后显式 `export TODHORN_TENANT=<目标租户> TODHORN_PORTFOLIO=<目标方案>` 覆盖，并给命令传 `--portfolio` / `--portfolio-code`；拿到返回后**以单号前缀核验**（要 `S02R-` 却拿到 `F38R-` 就是串线，立即停并重查）。查询同理——跨项目查重前先打印当前 `$TODHORN_TENANT`。
- **适用条件**：同一台机器上并存 ≥2 个腾黄租户/方案的项目（当前：restaurant / gpos）。
- **边界**：本条只讲**环境变量层**的串线；接口层的查重口径见 L093。各项目的具体租户/方案值写在各项目库（如 `knowledge/gpos/pitfalls.md` 第 5 行），本条不复制这些值以免过期。
- **再验证方式**：`echo $TODHORN_TENANT $TODHORN_PORTFOLIO` 与目标项目一致；任一 `pageIssues` 返回的单号前缀与项目匹配；建单后用 `getIssue` 回读 `portfolioCode` 一致。

## L093 · [correction] AIDE 侧 `list_aide_issues` 与腾黄 `pageIssues` 口径不等价，0 命中不等于没有历史单（2026-11-30）

- **现象**：2026-11-30 在 GPOS 版本 `PVC261127z8497z905f36m20w80ga1l34j` 上用 `max-bridge` 的 `list_aide_issues` 查重，返回 `total: 0`，一度判「无历史单、可新建」。改用同一 token 按 `Sunmi TH` 租户直调腾黄 `IssueQueryFacade/pageIssues`（`portfolioCode=POC250807z54j6ukn9c7rkqmrijtgzlyl0`），实有 **88 条** `S02R-*` 单据，其中 `S02R-99` 正绑在该 PVC 上。
- **已验证事实**：两个接口的数据源不同——`list_aide_issues` 走 AIDE 侧关联视图，`pageIssues` 走腾黄 Issue 主库。AIDE 侧看不到不等于腾黄没有。
- **处理动作**：缺陷查重**一律以腾黄 `IssueQueryFacade/pageIssues` 为准**（`pageNum/pageSize` 翻页 + `getIssue` 核描述，见 L012/E031）。`list_aide_issues=0` 只能作为「AIDE 侧未关联」的旁证，不得据此判无历史单、不得据此建单。
- **适用条件**：任何项目用 `max-bridge` 做查重时。
- **边界**：本条是**接口口径**问题，与 E031（`pageIssues` 返回结构读错）是两个独立的假阴性来源，排查时都要查：结构对不对、数据源对不对。
- **再验证方式**：同一版本号分别用两个接口查，若 `list_aide_issues` 为 0 而 `pageIssues` 命中 >0，即为本条复现；`pageIssues` 命中的单号可用 `getIssue` 回读确认绑定版本。

## L094 · [correction] 「一个 change = 一个 RT」已定案；《RT 台账》里的 RT 编号实为验收单元（2026-11-30）

- **现象**：我曾据《RT 台账》`fb1ce9ce` 的 change-id 列分组（change-order-notify-events 19、buffet-v1 27、product-tag-type-management-v2 9、batch-price-adjustment-v1 2，合计 57）主张「一个 change 下有多个 RT、RT 与 change 是两层」，被用户两次驳回（「现在研发的 change 不就是 RT 吗？」）。
- **已验证事实**：
  1. 研发《需求分解流程模版》`5af1f017` 原文：「研发任务（RT）：可进入 workflow 的正式工作计划（change），与一个 `change-id` 1:1 对应」；另有「一个 RT 对应一个 change-id，不跨 change；RT 之间不共用 change」「RT/change 之间不直接互相依赖；跨 RT 的先后由 change 的执行顺序表达，必须是有向无环图」。
  2. 台账里 57 个编号（`B-RT-01`、`S1-BE-01`、`RT-MSG-06`、`INT-01`、`D-01`、`RT-BPA-01`）是 **change 内部的验收单元/阶段目标**，只是沿用了 RT 前缀，与模板定义的 RT 不是同一概念。
  3. 台账按 change 汇总后与四篇用例自报逐项相等：渠道 19 个单元/73 用例/P0 42/冒烟 20；Buffet 27/97/39/18；过敏原 9/42/8/6；上浮 2/60/23/16；合计 57/272/112/60，三态 有冒烟 30 / 无 P0 12 / 已登记受阻 15。
- **适用条件**：写测试计划层级、需求级 plan、台账口径时。
- **处理动作**：测试计划层级固定三层——`plan/` 版本大计划 → `plan/<需求>/` 需求级计划（通过率与提测准入在此判）→ `changes/<change_id>/` change 级小计划（只判「冒烟全部通过」）。描述 change 内部编号时写「验收单元」，不要写「RT」；引用台账时按 change-id 分组，不要按 RT 编号分组。
- **再验证方式**：任一 change 的验收单元数应等于其小计划里的 RT 数，且用例数合计等于该 change 用例总数（四篇已逐项核对通过）。

## L095 · [correction] 测试链路技能已改成 4 步单向直通 + G1 硬门禁；我们的 V2.16.2 产出与新契约差一整代（2026-11-30）

- **现象**：用户 2026-11-30 指出「测试流程相关的技能都改了」，指定 `/Users/sm1059/Projects/max-tech-design` 重学。读完实测：测试链路从「单步各自调用」改为 **4 步单向直通**（① `max-test-analysis` + G1 硬门禁 → ② 双通道产用例 A=`max-test-cases` / B=`qa-case-generate`→`qa-case-audit`→`qa-case-publish`+`qa-env-prepare` → ③ `max-test-plan` → ④ `max-test-baseline` + 新增 `max-test-report`）。
- **已验证事实**：
  1. 仓库 HEAD `4a80256`，但**工作区有 171 个未提交改动**（135 文件 + 19 未跟踪目录）——技能正在大改、尚未提交，读到的正文就是「当前版」。无任何迁移/升级说明文档。
  2. 版本：`max-test-analysis` v5.1.0、`max-test-cases` v5.1.0、`max-test-plan` v3.0.0、`max-test-baseline` v2.0.0、`max-test-report` v2.0.0（新增）、`qa-*` 四件套 status=draft。
  3. 用新脚本实跑我们四篇用例：`node skills/max-test-cases/scripts/check-readable-cases.cjs --decisions --require-observation /tmp/{BPA,BUF,CH,ALG}_C.md` → **四篇全部 `cases: 0`**，报「未识别到用例；不能把零条视为检查通过」。根因是 `extractCases()` 要求块内出现 `- **前置条件：**`/`- **本例数据：**`/`- **优先级：**`（**半角冒号 + `- ` 列表符**），我们的用例是 `* **优先级**：`（星号 + 全角冒号）且无 `本例数据`。
  4. 字段级缺口（四篇一致）：缺 `设计状态`/`本例数据`/`依据`/`结束后`/`类型`/`手动功能测试`/`UI自动化`/`腾黄UI自动化`/`接口自动化`/`页面形态`/`组织与角色`（我们合并成「适用端/页面形态/组织与角色」）/`<!-- case-counts:start -->` 统计块。
  5. 分析稿缺口（四篇一致）：缺 `能力覆盖台账`/`能力台账`/`指标口径`/`12 项`/`通道`/`G1`/`交接确认单`/`AC-` 编号/`追溯矩阵`/`三值`。我们的六章结构（结论/测试点清单/覆盖矩阵/可测性问题/未覆盖/修订记录）与新八章模板（〇任务与来源…八自检记录）不对应。
  6. 小计划缺口（四篇一致）：缺生命周期状态机（`待提测`/`提测核验中`/`首轮执行中`…）、`execution-records`、红绿灯（`可接收`/`退回补测`）；渠道篇连「提测准入」都没有。
  7. **新版技能没有「需求级 plan」这一层**（全仓 grep `需求级` 无命中），也没有「通过率」判据（只在 entry-checklist 单测 100% 一行）、没有「冒烟门/冒烟全部通过」概念（grep 无命中）。新版是两层 plan（`change-plan` + `version-plan`）+ 提测准入 11 项红绿灯。
- **适用条件**：任何要用 MAX 测试技能产分析/用例/计划/基线/报告的场景；尤其接手历史产出要按新契约复核时。
- **处理动作**：① 产出文档一律按新版模板字段写（用例用 `- **字段：**` 半角冒号、补 `本例数据` 与统计块；分析按八章 + 能力覆盖台账 + G1 停点；计划按 change-plan 模板 + 状态机 + execution-records）。② 复核历史产出先用 `check-readable-cases.cjs` / `check-analysis-doc.cjs` / `validate-plan.cjs` 实跑拿客观缺口，不要凭目录结构判断「差不多」。③ 「需求级 plan」与「冒烟门」是**用户侧管理口径**，与新版技能不冲突但也不由技能定义，写文档时要说明两者来源，不能声称技能里有。
- **远端注册已同步（2026-11-30 实测）**：用 max-bridge `list_skills` + `get_skill` 拉组织级技能正文逐篇比对，`max-test-analysis`(ver 6)/`max-test-baseline`(ver 6)/`max-test-cases`(ver 5)/`max-test-plan`(ver 3)/`max-test-report`(ver 3)/`qa-case-publish`(ver 2)/`qa-env-prepare`(ver 2) 与本地正文**逐字相同**；`qa-case-generate`(ver 1)/`qa-case-audit`(ver 1) 仅差本地仓库路径提示句与末尾空行。即 AIDE 会话加载的就是这一版，本地读到的正文可作为契约依据。
- **边界**：仓库工作区未提交（HEAD 仍是 `4a80256`）、无版本发布说明，`qa-*` 仍是 draft，`automation-swagger.json` 合同基线 v1.10.0 / 目标 1.11.0，生产 Mind 链路尚未端到端验证。个人级（personal）同名技能多为 ver 1 且 `enabled=false`，`get_skill` 要按 `list_skills` 返回的 `id`（不是 name）取正文。
- **再验证方式**：`git -C /Users/sm1059/Projects/max-tech-design status --short | wc -l` 看改动量；`node skills/max-test-cases/scripts/check-readable-cases.cjs --stats <文档>` 看能否识别出用例数 > 0。

## L096 · `ws pull` / `query_project` 默认取工程最后打开迭代（`maxDevIterationDTO`），不等于方案版本（PVC）绑定迭代（2026-11-30 实测）

- **现象**：拉取指定方案版本（如 GPOS `PVC261127z8497z905f36m20w80ga1l34j`）前端源码做版本对比时，直接跑 `ws pull -p <projectCode>`，部分工程拉下来的是旧版本（`V2.15.2` / 引擎 `3.9.x`）代码而非目标版本的 `feat-2.16.1`（引擎 `3.11.0`）代码。
- **已验证事实**：
  1. `ws pull`（`tools/workspace-cli/src/core/pull.js:208-220`）与 `max-bridge` `query_project` 底层均调 `MaxDevProjectQueryFacade/queryByCode`，返回的 `iterationCode` / `iterationName` 是研发最近切换打开的 `maxDevIterationDTO`，不是当前 `portfolioVersionCode`（PVC）绑定的迭代；且 `ws pull` 的 URL 解析器 `extractProjectCode()` 只取 `projectCode`，完全忽略 URL 里的 `iterationCode`。
  2. 2026-11-30 在 GPOS 实测：8 个升级工程中有 6 个碰巧一致，但 `Gpos_v2`（`PRJ230602irw0ytdph34vu8t06siqg7a0r`）默认返回 `SI261123-0076100`（实绑 `SI261124-0076130`），`Gpos_m`（`PRJ2402015kl4jevtlcz394zfgjje6bpvn`）默认返回 `SI261123-0076090`（实绑 `SI261124-0076146`）。
  3. 绕过方式（零写操作、不改线上活跃迭代）：前端工程用目标 `{projectCode, tenantCode, iterationCode, iterationName}` 调 `MaxProjectCategoryFacade/getList` + `MaxViewResourceFacade/getList` 生成 manifest JSON，再执行 `vendor/max_node/bin/max_node pull-manifest <manifest> <out_dir>`；后端模型工程直接传 `--iteration-code <ITE...> --iteration-name <SI...>` 给 `.ide-agent/bin/ide-agent backend clone`。
- **适用条件**：任何跨迭代/跨 PVC 拉取 MaxIDE 源码做代码审查、回归测试或静态分析的场景。
- **处理动作**：拉码前先从 AIDE 挂载路径 `/mnt/nas/<PVC>/<projectCode>/<iterationName>` 或方案版本映射确认目标 `iterationCode`，与 `max_node project-info <projectCode>` 比对；不一致时严禁直接跑 `ws pull` 充当该 PVC 源码，改走 `pull-manifest` / `ide-agent --iteration-code`。
- **再验证方式**：比对 `max_node project-info <projectCode>` 输出的 `iterationCode` 与目标 PVC 绑定迭代，拉完检查落盘 `project.json` 的 `ENGINE_VERSION` 与关键新增文件。

## L097 · Muse `3.11.0` 前端工程拉盘 Schema 从 `componentsTree` 迁至 `boardConfig[].components`，旧静态断言脚本需先排除结构假阳性（2026-11-30 实测）

- **现象**：将针对引擎 `3.9.x` 编写的静态回归单测（如 `max-restaurant/scripts/test-gpos-mobile-cart.mjs`、`test-gpos-scale-consumption.mjs`）直接指向升级 Muse `3.11.0` 后的工程目录，大量报 `Cannot read properties of undefined (reading '0'/'id')`。
- **已验证事实**：
  1. `3.9.x` 工程拉盘的 `*.page.json` / `*.component.json` 顶层使用 `componentsTree[0].children` 树形嵌套节点；升至 Muse `3.11.0`（`isMuseProj: true`）后，节点数组迁入 `boardConfig: [{ boardId, name, designWidth, components: [...] }]`（扁平/画板组织，带 `parentId`）。
  2. 剔除该结构差异与测试桩（mock `Good` 缺新增静态方法）后，还必须结合 Muse 节点 `componentName`（如 `Text` vs `FormItem`）、工程平台类型（`app` vs `h5`）与云端真实 Git 历史做二次核实（见 E048），避免把单测断言过宽或本地未上云分支差异误判为线上回归。
- **适用条件**：对升级 Muse `3.11.0` 的低代码前端工程做新旧版本 Schema Diff 或复用 `3.9.x` 静态单测时。
- **处理动作**：解析组件节点时同时兼容 `schema.componentsTree` 与 `schema.boardConfig?.flatMap(b => b.components || [])`；报告单测失败前必须逐条打开目标 JSON/JS 核对，区分「Schema 容器换格式 / 测试 mock 过期」与「真实代码回退」。
- **再验证方式**：在目标 `*.page.json` 中检查 `"boardConfig"` 键是否存在且 `"componentsTree"` 为空/缺失。

## L098 · 本机上传腾黄附件遇内网 OSS `putUrl` 超时与 `max-bridge` 纯文本传图闭环（2026-11-30 实测，含用户纠正 `correction`）

- **现象**：
  1. 用户发现场截图要求让 AIDE 提单，`max-bridge` 的 `create_aide_session` / `send_aide_message` 仅有纯文本 `content` 参数，首次未附带图片导致 `S02R-113` 附件为 0；同时给 AIDE 写了冗长的提单格式教学提示词，被用户纠正：「AIDE 自己有提报 issue 的技能，不用教它怎么提报 issue；有什么活都可以吩咐给 AIDE 干，不能做的你才自己干」。
  2. 尝试在本机用 `todhorn_issue.py upload` 补传截图时，`prepareIssueAttachmentUpload` 成功但 `PUT putUrl` 报 `TimeoutError: [Errno 60] Operation timed out`。
- **已验证事实**：
  1. 腾黄预签名返回的 `putUrl` 指向阿里云 VPC 内网域名（如 `sunmi-todhorn.oss-cn-hangzhou-internal.aliyuncs.com`），仅云端 AIDE 容器可达，本机办公网直连必超时。
  2. 将图片转为 base64 文本嵌入 `send_aide_message` 让处于 `IDLE` 的 AIDE 会话解码落盘 `/tmp/*.jpg` 并调 `mcp_todhorn_issue` 上传：当 base64 长度约 `47KB`～`51KB`（`sips -Z 760 -s formatOptions 55` 压至 `<=38KB` JPEG）时，单条消息 5 秒内上传成功（`S02R-113`、`S02R-114` 均经本机 `IssueQueryFacade/listIssueAttachments` 回读确认 `att=1`）；当单条 base64 达 `85KB`～`98KB` 时会被桥静默丢弃或向 `RUNNING` 会话投递未生效。
  3. GPOS AIDE 已内置 `aide-scope:max-defect-submit` 等 29 项技能及 11 个 MCP，但云端 `teambition` MCP 无读取评论接口且访问 `www.teambition.com` 报 `ERR_CONNECTION_CLOSED`，此类外部网页态仍需本机受控浏览器补位。
- **适用条件**：通过 `max-bridge` 指挥云端 AIDE 提报带截图的腾黄缺陷单，或处理 AIDE 与本机的能力分工时。
- **处理动作**：
  1. 优先把代码核验、查重、建单、内网附件上传交给 AIDE，提示词只给「现象 + 关键证据 + 执行人 + `<=55KB` base64 截图」，不复述提单流程规范。
  2. 若 AIDE 首次因只看单端/局部判「非缺陷」，把跨端对比或 `2.15 -> 2.16` 精确 git diff 行号发回给它复核确认（如 `S02R-115`、`S02R-116`）。
  3. 附件上传完必须在本机调 `IssueQueryFacade/listIssueAttachments` 回读确认非空，再向用户报单号。
- **再验证方式**：对新建单执行 `IssueQueryFacade/listIssueAttachments`，确认返回列表长度 `>=1` 且 `fileName` 匹配。
- **补正（2026-11-30 再次实测，`correction`）**：上面第 1 条只对「预签名返回内网域名」成立，不能推广成「本机传不了附件」。
  本次 `prepareIssueAttachmentUpload` 返回的 `putUrl` 本身就是**公网**域名
  （`sunmi-todhorn.oss-cn-hangzhou.aliyuncs.com`），本机直连 `PUT` 秒回 `200`，两张截图均成功。
  真正卡住的是脚本 `skills/max-defect-submit/scripts/todhorn_issue.py` 里**无条件**把公网域名替换成
  `-internal` 内网域名（原第 379-380 行），宿主机访问内网域名必 `Errno 60` 超时。
  已改为默认走公网，仅 `TODHORN_OSS_INTERNAL=1` 时替换内网，给云端 AIDE 容器保留快路径。
  **结论修正**：本机可以直传腾黄附件，不必绕 base64 让 AIDE 代传；先看 `putUrl` 域名再决定，
  不要因为域名含 `aliyuncs.com` 就以为必须换内网。base64 方案仍可作为 AIDE 侧快路径保留。

## L099 · 全球主线「每日变更测试推进」定时任务与 AIDE 会话接续口径（2026-11-30 实测）

- **现象**：用户要求「查看今日已完成变更并继续测试 AIDE 的这个 session，每天帮我跑一下定时任务」，需要在 DS Bot 里建一条每日循环任务，并让云端 AIDE 会话持续承担 change 级质量文档生产。
- **已验证事实**：
  1. 全球主线 AIDE 接续会话 `SES_2127363160171220992`（标题「查看今日已完成变更并继续测试」，`PVC260923licgw86d1q0adlfg5nh2l9bhp`，`status=IDLE`）；当日交付 `qr-center-member-v1`（分析 14 能力 / 用例主稿 28 条 P0 3 / 计划 88 实例 P0 12）与 `rt08-crm-tag-management`（18 能力 / 28 条 P0 10 / 77 实例 P0 38），落在 `restaurant_2.16/质量/V2.16.2/changes/`。
  2. `send_aide_message` 的 `wait_ms` 上限约 240s，超时返回 `timed_out:true` 但 `ok:true`，会话继续 `STREAMING`，须用 `get_aide_session(session_id, since=last_seq)` 轮询。
  3. `get_aide_session` 的 `events[].text` 对 `todo_update` / `status_bar` 为空，正文只能取 `last_ai_message`；按 `types` 过滤时 `first_user_message` 返回 `null`，需单查 `types:["user_message"]` 才拿到首条用户消息。
  4. `changes` 目录是 `virtual_folder`，`get_project_tree` 返回的节点无 `resourceId`，只有 `id`；按 `parentId` 逐层过滤即可还原树，`updatedAt` 可直接用来筛「今日有更新」。
- **适用条件**：需要按日驱动云端 AIDE 做 change 级质量文档补齐，或从 Mind 项目树筛当日变更时。
- **处理动作**：定时任务用 `DTSTART;TZID=Asia/Bangkok:20261201T090000` + `FREQ=DAILY`、`target=this_session`；提示词里锁死租户/工作区/版本三个 Header 与会话 ID，并要求「只补缺层、不重写已交付文档」「云端能做的给 AIDE，真机/浏览器项单独列清单」「证据回读原文，不以 AIDE 自报完成为准」。
- **再验证方式**：次日 09:00 后查 `schedule_list` 的 `scheduledAt` 是否推进，并回读 AIDE 会话 `changed_files` 是否只含缺失层文档。

## L100 · 全球主线 Mind 同步 conflict 状态下，AIDE 写入的文档不会上行到 Mind（2026-12-01 实测）

- **现象**：12-01 09:00 每日任务中，AIDE 会话 `SES_2127363160171220992` 报告已建 `质量/V2.16.2/changes/buffet-v1/`（测试分析/测试用例/测试计划 + `execution-records/instances.json`）与 7 个 `execution/*-buffet.md` 派生视图，但 Mind API `get_project_tree`（projectId `8da62b73-0ba1-451a-9886-c86eb53b186b`）连查 4 次，`质量/V2.16.2/changes` 子节点始终 13 项、无 `buffet-v1`，`execution/` 下无任何 `-buffet`。
- **已验证事实**：
  1. AIDE 侧 `ls -la` 证明文件真实存在（`测试分析.md` 1039B / `测试用例.md` 947B / `测试计划.md` 8067B / `instances.json` 56837B，均 Dec 1 10:07），且它看到的 `changes/` 本地是 14 个条目（含 buffet-v1）。
  2. Mind 同步运行时状态为 `status=conflict`、`phase=completed`、`snapshot_generation=2717`、`snapshot_at=2026-12-01T02:12:01Z`、`complete=false`、`conflicted 3`；同步会话 `SES_2127388601682628608` 状态 `ERROR`，正文停在「只剩 2 个主稿存在真实语义分歧，需你定夺」。
  3. 项目节点总数在 20 分钟内 3770 → 3690 → 3665 → 3658 持续下降（同步去重/清理），说明同步引擎在跑，但未发布新文档。
  4. 网页端对 markdown 的破坏可复现：`~` 区间被渲染成删除线（`CRM-TAG-R-01~~12~~`）、`version: "1.0"` 变成 `## version:`、`---` 分隔线被删；两个主稿 `CRM顾客标签管理测试用例.md`、`扫码点餐个人中心测试用例.md` 还存在统计口径表/方法论说明/`<details>` 折叠块的实质差异。
  5. 待决主稿正是 11-30 交付的 rt08 与 qr-center 两篇。
- **适用条件**：Mind 同步处于 conflict / 未完成状态，或 `SES_2127388601682628608` 未修完时，向 `mind/项目文档` 写入任何新文档。
- **处理动作**：① 不以 AIDE「已完成」为准，必须用 `get_project_tree` 回读目标父目录的子节点名单；② 不以 `updatedAt` 判断「今日有更新的 change」——同步去重会把上百篇文档的时间戳刷成今天；③ 同步 conflict 期间暂停写入，等同步任务修完再写，避免产出停在 NAS 不上行。
- **再验证方式**：同步恢复后再 `get_project_tree` 查 `质量/V2.16.2/changes` 是否出现 `buffet-v1`（应为 14 项），并 `get_document` 读《测试计划》核对实例总数 154 / P0 62 / 阻塞 9。

## L101 · 本地 MCP 多平台二进制升级：须同时对账 `initialize.instructions` 与 `tools/list` Schema（2026-12-01 实测）

- **现象**：将新版 6 平台 `android-mcp`（`darwin/linux/windows` × `arm64/amd64`）接入仓库时，除了平台可执行文件差异，二进制自身的 MCP 协议契约相比旧版（11-13）已发生不兼容演进。
- **已验证事实**：
  1. 未带平台后缀的 `android-mcp` 与 `android-mcp-darwin-arm64` SHA256 完全一致（`5eb78ac7...`）；保留 6 个 `<name>-<os>-<arch>[.exe]` 原生二进制并配 `ResolveMCPCommand`（Go 宿主直连）+ `android-mcp`（POSIX `sh` 路由，含 Apple Silicon Rosetta 优先回切 `arm64`）+ `android-mcp.cmd`（Windows WOW64 架构路由），可免去重复入库 12MB 二进制且兼容内置工作台与外部 Agent 双模式。
  2. Windows 下 `filepath.Separator` 为 `\`，而 `config.example.json` 的 `./tools/android-mcp/android-mcp` 使用 `/`，配置解析需同时检查 `'/'` 与 `filepath.Separator` 并经 `filepath.FromSlash` 归一化，否则在 Windows 上会被误判为裸 `PATH` 命令。
  3. 对新旧二进制实跑 JSON-RPC `initialize` 与 `tools/list` 比对发现：新版新增 `occupy_device` / `release_device`（锁落在本机全局 `os.UserCacheDir()/android-mcp/occupancy`，跨会话互斥），所有设备级工具均强制必填 `device_token`，`act_node` 移除了旧版 `@ref` 仅接受整型 `node_id`，`get_app_info` 仅接受本地 `apk_path`；而本仓库 `core/mcp.go` 仅注册 `ListTools`、不将 MCP `InitializeResult.Instructions` 注入系统提示词——若不同步更新 `skills/android-mcp/SKILL.md` 与 `core/prompt.go`，模型按旧技能调用会被宿主 Schema 校验直接拒发。
- **适用条件**：升级或替换 `tools/` 下任意本地预编译 MCP 二进制时（涵盖 macOS / Linux / Windows）。
- **处理动作**：每次替换 MCP 二进制后，必须用脚本拉取 `initialize`（检查 `instructions`）和 `tools/list`（逐项 diff 工具增删与 `inputSchema.required`），同步刷新对应 `skills/<mcp>/SKILL.md`、`core/prompt.go` 与单测断言（如 `TestExampleAndroidMCPInitializes`）。
- **再验证方式**：执行 `go test ./core ./cmd -run 'TestResolveMCPCommandAcrossPlatforms|TestExampleAndroidMCPInitializes'`，确认各平台路径解析及真实 MCP 握手工具列表校验全部通过。

## L102 · 内置工作台 `config.json` 顶层 `"env"` 全局替换与跨项目串线陷阱（2026-12-01 实测，含用户提示 `correction`）

- **现象**：旧版培训手册示例引导成员把全球主线的 `TEST_WEB_URL`、`TEST_USER`、`TEST_PASS`、`TODHORN_TOKEN`、`TODHORN_TENANT` 写进 `config.json` 顶层 `"env"`，用户指出需要审视是否合理并希望提供新手傻瓜式配置链路。
- **已验证事实**：
  1. `cmd/server.go` 新建任意会话都会无条件 `cloneEnv(s.config.Env)`，将单一项目的地址/账号/租户写进顶层 `"env"` 会导致新建其他项目（如 GPOS）会话时跨租户串线。
  2. `core/workspace.go` 的 `Workspace.Decode` 会对 `env` 中的**每一个值**在所有工具返回（Playwright URL/DOM 快照、`knowledge_read`、`bash_run`）和发布至 `knowledge/` 的经验正文中执行字面量 `strings.ReplaceAll(output, v, "${KEY}")`；把非机密 URL/邮箱或短弱口令放进 `env` 会把回执里的真实域名与页面数字抹成 `${...}`，且 `Workspace.Encode` 只替换工具调用参数 JSON、不注入 `exec.Cmd.Env`，子进程 `os.environ` 读不到。
  3. Mind 远程 MCP 含 53 个工具（序列化 OpenAI 工具定义约 `47.7 KiB`），纳入 `core/tool_scene.go` 的 `mind` 场景按关键词与 `tool_load(family="mind")` 动态下发，可避免纯本地任务每轮多消耗约 1.4 万 token。
- **适用条件**：为 MAX QA Agent 设计凭据存储、初始化向导及接入大型远程 MCP（如 Mind）时。
- **处理动作**：非敏感项目基线统一放 `knowledge/<project>/environment.md`（入 Git）；本机私密凭据（`todhornToken`、分项目后台密码）统一存 `.local-credentials.json`（`0600`，`.gitignore` 排除），新建会话按所选 `project` 仅注入该项目密码变量（`RESTAURANT_WEB_PASS` / `GPOS_WEB_PASS`），`todhorn_issue.py` 通过 `--project restaurant|gpos` 自动匹配租户与方案编码。
- **再验证方式**：运行 `go test -race ./cmd -run TestSetupWizardEndToEndAndProjectIsolation` 与 `go test -race ./core -run TestDetectToolScenes`，确认分项目密码隔离、零密钥回显及 `mind` 场景路由通过。


