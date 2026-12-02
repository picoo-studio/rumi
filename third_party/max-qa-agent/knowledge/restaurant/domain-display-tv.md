# 叫号 TV 屏业务域（Display / queue_display_screen）

> 类型：**领域知识**。来源：`restaurant_tv/`（端侧低代码工程）、`restaurant_web/.../setting_business.page`（后台 TV 设置）、
> `restaurant_service/_meta` 与 `src/domain/order/collect`、`prd/TV 端优化.md` v1.5（2026-10-29）及 `prd/GPOS Display｜TV 端优化/`。
> 整理于 2026-11-19。标注：**（推断）** / **（未核实）**。

## 1. 业务定位

门店公共区域（等候区/取餐区）的**远距离自助取餐信息屏**，解决三件事：

1. 顾客不用问柜台，看屏即知「制作中 / 请取餐」；
2. 把“做好了”从店员口头喊号变成屏幕 + 语音的统一出口，一个店员操作覆盖多个等候区域；
3. 同时是品牌位与广告位（Logo、主题色、图/视频素材）。

角色分工（`prd/TV 端优化.md` 3.1/3.2）：

- **POS**：产生订单、维护取餐号、服务员点「叫号」→ **触发方**。
- **Kiosk / 扫码 H5 / 外卖平台**：产生同一队列里的订单，只是 `subPlatform` 不同。
- **TV**：只做展示 + 播报 + 广告，**消费方**，不产生订单、不改变队列范围。
- **云端**：队列投影 `queryOrderCollectQueue` + 展示配置 `queryTvDisplayConfig/saveTvDisplayConfig`；
  **门店云端配置是唯一事实源**。

业务链路：`订单 → 取餐单 order_collect（取餐号+状态）→ 队列投影（制作中/请取餐）→ TV 轮询渲染 + 叫号播报`。

## 2. 核心概念

| 概念 | 业务含义 | 落地 |
|---|---|---|
| 模板 template | 门店级一套完整展示配置（样式+品牌+媒体+语言+语音）。**V1 按门店聚合，同门店所有 TV 共用** | 表 `tv_display_template` |
| 样式 displayStyle | 平台**预设**版式，商家单选、不可拼装；样式决定能否配媒体 | `styles[]` 目录 |
| 分栏 column | 屏上的业务分区；端侧现有实现是**固定双栏**（制作中 / 请取餐）+ 左侧品牌栏 | 页面 JSON 三个容器 |
| 渠道绑定 | 决定条目上显示哪个来源小图标，**不改变入队规则** | `subPlatform` + `mergeChannels.iconUrl` |
| 媒体 media | 图片（单图/多图轮播）或视频（单视频循环），**图与视频互斥** | `images[]` / `video` / `mediaMode` |
| 品牌主题 | TV 专用 Logo + 主题色 | `tvLogo`、`themeColor`、`themeColorSource` |
| 显示语言 | 屏上系统文案语言，取值来自**所在软件下发的语言清单** | `displayLanguage`、`languageOptions[]` |
| 播报语音 | 叫号语音模式与播报顺序 | `voiceMode`、`voiceSequence[]`、`voiceOptions[]` |
| 取餐号 serialId | 门店当日取餐流水号，3 位补零、1–999 循环、按日重置 | `order_collect_serial_center` |

## 3. 模板数据模型（`tv_display_template`）

| 列 | 业务字段 | 含义 |
|---|---|---|
| `store_id` | storeId | 门店（配置聚合维度） |
| `template_id` | templateId | 唯一索引 `uk_template_id`；新建缺省 `"default"` |
| `template_name` | templateName | 缺省 `"默认模板"`；新建时后台自动命名 `TV叫号模版-YYYY-M-D` |
| `display_style_id` | displayStyleId | 样式 |
| `display_language` | displayLanguage | 展示语言 |
| `theme_color` / `theme_color_source` | — | 主题色、来源 `system` / `customRgb` |
| `ad_switch` | adSwitch | **旧版广告开关**（存量兼容），默认 false |
| `media_type` | mediaType | 媒体类型 |
| `image_assets` | imageAssets | `[{materialId,url,sortOrder}]` |
| `carousel_interval_seconds` | — | 轮播间隔，**表默认 2 秒** |
| `video_asset` / `video_sound_enabled` | — | 视频素材与是否出声（默认 false） |
| `voice_mode` / `voice_sequence` | — | 语音模式（默认 `system`）/ 播报顺序 |
| `is_default` / `is_enabled` | — | 保存时被**强制置 true** |

- 索引：`uk_template_id`、`idx_store_deleted`、`idx_store_enabled_deleted` → 查询口径「门店 + 启用 + 未删」。
- 读取优先级：先 `isDefault=true`，没有再退 `isEnabled=true`，都没有返回空串。
- 保存语义：按 `storeId + isDefault=true` 找记录，有则**原地更新**、无则创建 →
  **每门店实际只有一条默认模板生效**，多模板不是并行生效模型。

## 4. 样式与分栏

### 样式（预设，单选）

目录由云端下发，字段：`styleId`、`name`、`thumbnail`、`abilityTags`（如“仅文字”“支持媒体”“可选单图广告”）、`mediaModes`。

| 样式 | 语义 |
|---|---|
| 标准样式（默认样式） | 保留现有布局 + 原单图广告开关；老店开则显示原图、关则不显示；新店广告默认关闭 |
| 纯文字 | 仅文字，不展示媒体设置；无需媒体即可保存 |
| 媒体样式 | 支持图片或视频（二选一），保存时校验有效素材 |

- 样式可**随版本自动更新**：已选该样式的门店自动用新版，资源完整加载后一次性切换，失败沿用旧版；更新不得新增商家必填项。
- ⚠️ **“双栏/多栏”不是样式项**：端侧固定双栏是空间布局；PRD 与代码中都没有以“双栏/多栏”命名的样式。

### 端侧版式（1920×1080，16:9）

```
Container（浅灰底 padding 60）
├ BrandContainer   478px  品牌栏：背景图 + app_logo + 分隔线 + poweredBy
├ PreparingContainer 600px 制作中栏：图标+标题 + 列表（条目宽 49%，2 列）
└ PickupContainer    600px 请取餐栏：图标+标题+**当前叫号大字** + 列表（条目宽 49%，2 列）
```

- 条目高 20%、宽 49% → 每栏最多 **5 行 × 2 列 = 10 格**。
- 条目左右**交替对齐**：`justifyContent = index % 2 === 0 ? flex-start : flex-end`。
- **请取餐栏第 1 条不进列表**：被抽为顶部“当前叫号”大字；列表从第 2 条起、最多 10 条。
- 号码字号：取餐号长度 > 4 用 32px，否则 48px。

## 5. 渠道

渠道主数据**不是硬编码枚举**，是系统配置 `system_config.configName='mergeChannels'`
（字段：`channel`、`channelName`(多语)、`subOrderType`、`type`、`iconUrl`、`serviceTypeList`、`showName`、`enabled`）。

| channel | 中文名 | subOrderType | 业务含义 |
|---|---|---|---|
| `POS` | 收银POS | SELF_POS | 收银台点的单（堂食/外带/自提） |
| `SELF` | 自助终端 | SELF_POS | Kiosk 自助机点餐 |
| `H5` | 扫码点餐 | SELF_QR | 顾客扫桌码/门店码点餐 |
| `GRABFOOD` | Grab外卖 | THIRD_PARTY_TAKEOUT | Grab 外卖 |
| `FOODPANDA` | FoodPanda外卖 | THIRD_PARTY_TAKEOUT | Foodpanda 外卖 |
| `POS-Grabfood` / `POS-Shopeefood` | — | SELF_POS | 店员在 POS 代录的 Grab / ShopeeFood 单 |
| `GRABFOOD-H5` | Grab扫码点单 | SELF_QR | Grab 扫码点单 |

- **端侧真正分支出图标的只有 4 类**：`POS`、`SELF`、`GRABFOOD`、`H5`。
  其余落到 `showPOS` 分支且无文字标识（**推断**）。
- 匹配不到渠道 → `iconUrl` 返回空串（=无图标，不报错）。
- ⚠️ **`mergeChannels` 中没有 `POS-wechat` / `POS-alipay`**。微信/支付宝在本产品里是**支付/扫码方式**，
  不是 TV 队列渠道；后台若出现这两个名字，属另一套枚举（**未核实**是否能作为 TV 渠道）。

### 分栏依据是状态，不是渠道

- 现状按**订单状态**分栏（制作中 / 请取餐），渠道只是条目内小图标，同一栏里各类来源混排。
- PRD 明确：**不新增按来源选择、排序、分组、图标或名称标识能力**；样式与历史展示渠道配置都不改变队列范围，
  旧渠道值不参与校验/响应/持久化映射。

## 6. 叫号链路（状态 → 取餐号 → 播报 → 屏上）

### 触发与落库

1. 服务员在 POS 点「叫号」（入口与内容保持现状）。
2. 服务端 `callOrderCollectService(storeId, orderId?, serialId?)` → `orderCollectCall`：
   `status` PREPARING/READY → **READY**，叫号次数 +1。
   → **“进 READY 列表”等价于“被叫过号”**；请取餐栏 = 已叫号的取餐单。
3. 门店级广播：向门店所有在线 TV 发送、各播放一次；POS 不发声；离线不补播；单台失败不提示 POS。
   端侧落地痕迹：TV 连 MQTT（topic=storeId），收到 `action=clearCache` 且 `templateId ∈ {t001104,t001101}` 时清缓存并
   `max.event.emit('TVReload')`，主屏监听后延迟 800ms 重取广告图。

### 取餐号呈现

`queryOrderCollectQueue` 返回 `{preparingList, readyList}`，条目：
`serialId`、`platform`、`subPlatform`、`customerName`、`kioskMenuNumber`、`iconUrl`、`pickupNumMixText`。

`pickupNumMixText` 规则：若订单有 `platformOrderId` 且 `subPlatform ∉ {GRABFOOD, FOODPANDA}` → 取外部订单的该字段；
否则为 null，回退 `serialId`。端侧用 **`·`（U+00B7）** 切分：[0] 号码、[1] 附加码（如 Kiosk 姓名）。

主屏消费：`pickUpSerialId = readyList[0].pickupNumMixText` 的 `·` 前段 → 顶部大字；
`readyList.length <= 1` 时清空列表；否则 `slice(1, 11)` 入列表。

### 状态文案（i18n key 已核实）

| 用途 | key 前缀 | zh-CN | en-US | th（现状） |
|---|---|---|---|---|
| 制作中标题（**当前生效**） | `6e92cd65…` | 准备中 | Preparing | `Preparing`（**未本地化**） |
| 制作中标题（备用，组件被隐藏） | `dcd9700d…` | 准备中 | Preparing | `เตรียม` |
| 请取餐栏标题 | `2a8b948f…` | 取单 | Pick up | `Pick up`（**未本地化**） |
| 请取餐提示（备用，被隐藏） | `2deb9579…` | 请取餐 | Please collect your food | `เสร็จ` |

PRD 目标泰文（**当前资源中不存在**）：Preparing = `กำลังเตรียม`；Pick up = `พร้อมรับออเดอร์`；
配对二维码标题 = `สแกนคิวอาร์โค้ด`（不得截断）。

### 刷新与容错（`restaurant_tv/globalFn/config.js` + `init.js`）

| 项 | 值 |
|---|---|
| 轮询接口 | `queryOrderCollectQueue`（无入参） |
| 基础间隔 `interval` | **1000 ms** |
| 扩展间隔 `extendedInterval` | **5000 ms** |
| `maxFailures` | **50**（连续失败 >50 次降频，任一次成功即回 1s 并清零） |
| 防并发 | `lastRequestTime` + `isRequestInProgress` |
| 请取餐列表容量 | 服务端 `limit 11`，端侧第 1 条变顶部大字、列表最多 10 条 |
| 屏幕常亮 | `MaxAPI.device.keepScreenOn(true)` |
| 广告图 | `queryAd(platform:'POS', section:'TV_SCREEN')`，受 `getSoftSettings(TV_CALLING_NUM)=="open"` 开关控制，无图用默认图兜底 |

## 7. 配置项 → 端侧渲染（重要结论）

### 服务端契约字段（`QueryTvDisplayConfigRespVO`）

`templateId`、`templateName`、`isDefaultTemplate`、`isEnabled`、`displayStyle`、`displayLanguage`、`tvLogo`、
`themeColor`、`themeColorSource`、`adSwitch`、`images[]`、`carouselIntervalSeconds`、`video`、
`voice`/`voiceMode`/`voiceSequence`、`styles[]`、`mediaOptions[]`、`languageOptions[]`、`voiceOptions[]`。

接口：`queryTvDisplayTemplateList`、`queryTvDisplayTemplateDetail`、`saveTvDisplayConfig`、
`renameTvDisplayTemplate`、`deleteTvDisplayTemplate`、`enableTvDisplayTemplate`、`uploadTvDisplayMaterial`。

### 关键结论

1. **队列/取餐号**：服务端 → TV 是**拉模式轮询（1s）**，不依赖设备回执；
   **云端保存成功 ≠ 端侧已生效**，后台文案也区分「已通知在线 TV，等待终端加载」/「已持久化，终端应用状态待确认」。
2. ⚠️ **`restaurant_tv` 工程没有读取 `tv_display_template` 的任何字段**：
   端侧只消费队列接口 + `SYS.APP_LOGO` + `queryAd`；主屏 JSON 无 template/样式/主题色/媒体/语言/语音绑定，
   后台另有提示「样式目录暂未接入，当前仅保留现有样式」。
   → **“新版式能力”当前是后台可配、端侧仍跑旧版式**（**推断**：端侧渲染未在本工程实现）。
3. **不存在 `mediaRatio` 字段**（全仓无命中）；图片比例只以“推荐 1:1.33、691×918”表达，端侧靠 `objectFit` 承载。
4. `displayPosition`（left/right）只有页面变量与 setter，**不进 payload、无组件引用** → 预留未启用（**推断**）。

### 媒体业务规则

- 图片：逐张上传，单店 **最多 10 张**；JPG/JPEG/PNG，单张 **≤10MB**；推荐比例 **1:1.33（691×918）**；
  非推荐比例不强制裁剪，屏上等比居中铺满、自动裁切、**不拉伸不留白**；可排序/上移下移/删除，可删到 0 张，
  但启用图片时保存至少 1 张。达到 10 张禁用上传。
- 视频：**仅 MP4**，单店 1 个，**≤500MB**，不限时长，加载后自动播放并循环；可替换/删除；
  **声音默认关闭**；叫号时降至原音量 **20%**、结束恢复；后台预览始终静音。
- 图与视频互斥，不做混播；V1 不做时间轴/排期。
- 存量兼容：旧「广告开关 + 单图」继续可用，不自动升级成轮播、不自动打开。
- **轮播间隔存在三处口径**（事实，使用前确认）：PRD 写 1–60 秒默认 2；表默认 2；后台白名单 `[5,10,20,30,60]` 且兜底 20。

### 品牌主题

- `tvLogo`：TV 专用门店 Logo；未配置时沿用门店 Logo（端侧读 `SYS.APP_LOGO`）。JPG/JPEG/PNG、**≤6MB**；删除专用 Logo 自动恢复门店 Logo。
- `themeColor` + `themeColorSource`：`system` 预设 / `customRgb` 自定义（改色即置 customRgb）。
  作用域：栏目标题、当前叫号、选中态等**系统强调区**，不加工商家上传的媒体；对比度不足**只提醒不拦截**。

## 8. 多语言与语音

- 端工程支持 **11 种**语言：`zh-CN, en-US, zh-TW, zh-HK, id, th, km, my, ms, fil, vi`；`defaultTypeface: Noto-Sans-Thai`。
  `SYS.LANGUAGE_MAP` 全局有 58 项 → **能力上限（58）≠ 实际翻译资源（11）**，不要混用。
- 显示语言取值来自云端 `languageOptions`（`languageCode`+`name`），由**所在软件**下发，不是 Display 固定枚举。
- 语音**独立于显示语言**：`voiceMode`（`system`/`custom`）+ `voiceSequence`（顺序）+ `voiceOptions[]`；
  **不假定语音与显示语言一一对应**。
- 姓名：仅 Kiosk 顾客自填姓名会在队列里返回；外卖及其他非 Kiosk 来源姓名**不展示**；Kiosk 未填写不显示姓名。
  （事实补充：主屏页面 JSON **未绑定姓名**，当前屏上不显示姓名。）

## 9. 异常与降级（PRD 明确定义）

| 场景 | 处理 |
|---|---|
| 样式列表加载失败 | 保留当前样式、禁止切换；无法确认完整性时禁用保存 |
| 图片上传失败 | 失败图不入列表，提示具体原因，不影响成功图 |
| 视频替换失败 | 页面与 TV 继续用旧视频 |
| 素材处理中 | 预览继续显旧素材并标记处理中；未完成素材不计入保存校验 |
| 保存失败 | 保留编辑内容并提示原因 |
| TV 配置获取失败 | 继续用上一次成功配置 |
| TV 断网 | 展示缓存队列与素材，固定显示「网络已断开」 |
| 单台 TV 叫号失败 | POS 不提示、不自动重试、不影响其他 TV |
| 离屏 TV | 不播放，恢复后**不补历史** |

## 10. 未核实 / 需注意

1. 端侧语音播放实现、播报文案模板、视频降音逻辑、断网提示 UI —— **`restaurant_tv` 工程内均无实现**。
2. 端侧对 `tv_display_template` 任何字段的读取 —— 无。
3. `mediaRatio` 字段 —— 不存在。
4. `POS-wechat` / `POS-alipay` 作为 TV 渠道 —— `mergeChannels` 中无。
5. 「双栏/多栏」命名的样式项 —— 不存在（双栏是布局）。
6. PRD 目标泰语串未进 i18n 资源。
7. 叫号计数：聚合代码写 `callNum += 1`，BO/表字段为 `recall_num`/`recallNum`（命名不一致）。
8. 配对页现状只有**一个**门店登录二维码；PRD FR-01 要求的「绑定 + 教程」双码，教程码未在本工程实现。
9. 页面板 `editConfig.visible=false` 隐藏了若干组件（备用标题、NoData 占位图、部分来源标记等），
   运行时是否严格按该配置渲染**未在设备核实**。

## 11. 相关文件

- `pages-web.md` — 叫号TV设置页的页面结构（列表页 / 编辑页字段清单）
- `domain-overview.md` — 端与配置消费分工
- `glossary.md` — 术语中英泰
