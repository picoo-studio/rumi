# GPOS · 已知缺陷与 V2.16 验证台账

> 归档属于 `S02R-*` 单号序列的腾黄已提报单（`POC250807z54j6ukn9c7rkqmrijtgzlyl0` / `PVC261127z8497z905f36m20w80ga1l34j`），以及 2026-11-30 代码对比中已证伪排除的静态假阳性（严禁重复提单）。

## 一、V2.16 已提报腾黄单（截至 `S02R-116`，2026-11-30 核实）

1. **`S02R-99`（CLOSED，P2）**：`【台式】加购商品时，购物车中价格仍显示了算价过程`
2. **`S02R-100`（PENDING，P2）**：`【Web】商品属性管理做法/加料列表计价方式显示为空，接口返回 pricingMode 为空`
3. **`S02R-101`（CLOSED，P1）**：`【商品弹窗·做法加料计价】【V2.16】数量大于1时随数量计价的做法/加料金额未按数量×N展示，小计金额计算错误`
4. **`S02R-102`（PENDING，P2）**：`【帮助中心】【V2.16】真机打开帮助中心右侧内容区显示空白`
5. **`S02R-103`（PENDING，P2）**：`【TV叫号屏】【V2.16.1】老版本TV升级新版本后一直重启，接口返回token expired`
6. **`S02R-104`（PENDING，P2）**：`【订单管理·查看抽屉】【V2.16】结算单与退款单状态文案重复显示两次`
7. **`S02R-105`～`S02R-107`、`S02R-109`、`S02R-110`（PENDING，P2）**：Web/订单管理列表贴边、加载中卡死、「更多」弹层退化为顶部普通块等（外部/并行提报）。
8. **`S02R-108`（CLOSED，P2）**：`【端侧版本号】【V2.16】收银台/手持/自助机版本号仍显示 V2.15.2，应统一为 V2.16.0`
9. **`S02R-111`（PENDING，P2，执行人 纪朋元 `5909`，由 AIDE `SES_2127316459041460224` 提报）**：`【鉴权·会话退登】【V2.16】新网关 token expired(MAX0170004) 未纳入全局响应拦截器退登分支`
   - 覆盖范围：`Gpos_v2`（`SI261124-0076130`）及同源 `Gpos_m`、`Gpos_kiosk`、`Gpos_Report_H5` 的 `initServiceCall` 仅拦截 `10001420` / `MID0073003`，漏拦 `MAX0170004`。
10. **`S02R-112`（PENDING，P3，执行人 纪朋元 `5909`，由 AIDE `SES_2127316471993470976` 提报）**：`【营业设置·叫号TV】【V2.16】新增提示词条泰语(th)译文为空导致泰语界面显示异常`
    - 覆盖范围：`Gpos_web` 4 处叫号 TV 设置提示（泰语界面实测弹出中文 `"广告开启时请至少上传一张有效图片"`）及 `Gpos_v2` / `Gpos_m` 临时菜 `'最多只能启用一种税费'` 的 `th: ""`。
11. **`S02R-113`（PENDING，P2，执行人 纪朋元 `5909`，附件 1 张 `01_web_h5_order_detail_button_clipped.jpg` 已回读核实）**：`【老板助手·订单明细】【V2.16】iPhone 16（393×852）订单明细底部「查看子订单」橙色按钮被裁切仅露顶部边缘`
12. **`S02R-114`（PENDING，P2，执行人 纪朋元 `5909`，附件 1 张 `01_web_h5_spec_input_squeezed.jpg` 已回读核实）**：`【商品管理·规格设置】【V2.16】规格表格列宽被挤压，规格/条码/库存输入框窄至几像素无法输入`（V2.15 曾修，V2.16 复发）
13. **`S02R-115`（PENDING，P2，执行人 纪朋元 `5909`，由 AIDE `SES_2127316429052186624` 提报）**：`【称重商品·下单计价】【V2.16】手持端称重商品数量千分位未取整，浮点尾数进入算价/下单`
    - 根因：`gpos_app` 的 `MGood` 已合入 `Math.round(Number(good.quantity) * 1000)`，手持端 `Gpos_m` 漏同步仍为裸 `* 1000`（如 `0.29 * 1000 = 289.99999999999994`）。
14. **`S02R-116`（PENDING，P2，执行人 纪朋元 `5909`，由 AIDE `SES_2127316441911922688` 提报）**：`【会员储值报表】【V2.16】门店与总部储值报表 onMount 未复用 getInitTime，缺少 31 天缓存跨度兜底校验`
    - 根因：`crm_DepositReport.component/onMount.ts` 与 `crm_DepositReport_headquarters.component/onMount.ts` 回退了 `25b948967` 的 `reportUtils().getInitTime()`，直接信任跨页 `uniformTime` 缓存且无缓存时默认 7 天（其余会员报表已统一走 `getInitTime()` 并在超 31 天时回退当日）。

15. **`S02R-117`（PENDING，P2/B，执行人 纪朋元 `5909`，附件 2 张已回读核实）**：`【营业设置·叫号TV】【V2.16】泰国租户叫号TV模板默认显示语言为英文，新建模板同样不继承租户语言`
    - 工程 `Gpos_web`（`SI261109-0074832`）。现象：Store Settings → Queue Display TV Settings，默认模板与新建模板的 Display language 均为 `United States (English)`，下拉里虽有 `Thailand (Thai)` 但未选中；脚本刷初始模板时也写死英文。
    - 期望：显示语言跟随模板语言，初始默认模板与新建模板均应为泰语，脚本刷初始模板应写泰文。
    - 与 `S02R-112` 的区别：112 是 i18n 词条 `th` 译文为空（文案缺失），117 是模板默认 Display language 写死 `en-US`（默认值错误），修复点不同，未合并。
16. **`S02R-118`（PENDING，P2/B，执行人 纪朋元 `5909`，无附件）**：`【营业设置·叫号TV】【V2.16】老版本门店TV数据未迁移到初始化模板，升级后仍沿用旧模板配置`
    - 工程 `Gpos_tv`（`SI261013-0071535`）。期望：提供/执行老店 TV 数据清洗，把老版本数据洗成初始化模板。
17. **`S02R-119`（PENDING，P2/B，执行人 纪朋元 `5909`，附件 1 张 `01_tv_network_disconnected_banner.jpg` 99,015 字节已回读核实）**：`【叫号TV·网络状态】【V2.16】网络正常时仍弹出 Network disconnected 红色横幅，且以贴底横幅形式出现应为弹窗`
    - 工程 `Gpos_tv`（`SI261013-0071535`）。截图证据：Preparing=1、0001 订单正常显示、Pick up=0，数据在正常刷新，底部却报断网。
    - 两个层面：①误判（网络正常却报断网，判定条件疑为单次请求失败直接置位 / 首帧未就绪走失败分支，**待研发确认**，无源码证据）②形态（贴底 banner 应为居中 modal，疑复用全局 toast 容器，**待研发确认**）。
    - 查重：107 条里「Network disconnected」「断网」「网络」「network」「离线」「offline」「心跳」「toast」「横幅」0 命中，无等价单。

18. **`S02R-122`（PENDING，P3/C，执行人 纪朋元 `5909`，附件 2 张已回读核实）**：`【营业设置·叫号TV】【V2.16】Web 预览的泰语「取单」文案与 TV 真机不一致`
    - 工程 `Gpos_web`（`ITE261109vn8vpt9fcs9su2xdte2nga580`）。Web 预览泰语「取单」显示 `รับสินค้า`（收货），TV 真机显示 `พร้อมรับออเดอร์`（可取餐）。源码：`Gpos_web/page/branch.page/operations/setting_business.page/resolveTvPreviewStatusTexts.js:16` 的 `th.pickup` vs `Gpos_tv/page/tv-display/tv-display.page/resolveDisplayTexts.js:33` 的 `'th'`。其余 9 语言 × 2 字段两端一致。
19. **`S02R-123`（PENDING，P2/B，执行人 纪朋元 `5909`，附件 2 张已回读核实）**：`【营业设置·叫号TV】【V2.16】泰国租户叫号语音序列无可选泰语，无法配置泰语播报`
    - 工程 `Gpos_web`。显示语言已是泰语，但「叫号语音」自定义序列只有 中文简体 / 中文香港 / 英语 三项，无泰语；服务端 `voice.sequence=["zh-CN","zh-HK","en-US"]`，TV logcat `[VoiceManager/init] lang=zh-CN/zh-HK/en-US`，无 th。
    - AIDE 部分定位（待研发确认）：当前迭代源码候选语种已含泰语，但语音序列上限固定 3 且泰语排第 4，满 3 项时泰语被禁用；也可能与 V2.16 部署构建不一致。三种可能都写进了描述。
20. **`S02R-124`（PENDING，P3/C，执行人 纪朋元 `5909`，附件 2 张已回读核实）**：`【营业设置·叫号TV】【V2.16】多栏样式第 5 栏栏头文字被卡片边界裁切且无省略号`
    - 工程 `Gpos_tv`（`ITE261013bzaguvyvpyeih4drrjzpttv4h`）。5 栏卡片 x 边界 32-379 / 403-750 / 774-1122 / 1146-1493 / 1517-1864，第 5 栏栏头 `GRABFOOD-H5` 在 x=1864 处被切断；Web 预览同元素 `overflow:hidden` + `text-overflow:clip`，两端均无省略号。
21. **`S02R-125`（PENDING，P3/C，执行人 纪朋元 `5909`，附件 2 张已回读核实）**：`【营业设置·叫号TV】【V2.16】多栏编辑页提示文案引用「自动收敛为 5 栏」按钮但页面无此按钮`
    - 工程 `Gpos_web`。5 栏时提示文案仍引用「รวมอัตโนมัติเหลือ 5 คอลัมน์」，但按钮不渲染。**AIDE 复核更正**：按钮实际存在，仅在 >5 栏且非只读时渲染，所以定性为「提示未随栏数条件化」而非「按钮完全缺失」。
22. **`S02R-126`（PENDING，P2/B，执行人 纪朋元 `5909`，附件 2 张已回读核实）**：`【营业设置·叫号TV】【V2.16】叫号语音与显示语言的可选语言项与系统支持语言不一致：多出中国香港（中文-香港）、缺少缅甸语`
    - 工程 `Gpos_web`。TV 侧显示语言 = 中国（中文-简体）/中国香港（中文-香港）/美国（英语）/泰国（泰语）；系统右上角语言切换器 = English / ไทย / မြန်မာ / 中文(简体)。多出香港中文、缺缅甸语、命名格式不统一；叫号语音列表同样含香港中文。
    - 与 `S02R-123` 相邻但不合并：123 是语音列表缺泰语（功能缺失），126 是语言项集合与命名口径不对。查重差异已写进 126 描述（`S02R-112` 泰语词条为空、`S02R-117` 默认显示语言为英文）。

## 二、已证伪排除的静态假阳性（非缺陷，勿重复建单）

1. **`Biz_RefundDish.component.json` 双 `refundNum`**：`F24064B8FFDFB823`（`RefundWeightReadOnly`）为纯展示 `Text` 节点而非 `FormItem`，不注册表单字段，`test-gpos-scale-consumption.mjs` 因未区分 `componentName` 误报。
2. **`Biz_DraftGoodEditModal` 的 `ScaleWeightReadOnlyHint`**：`Gpos_v2` 固定为 Android 台式端（`componentAdapType: "app"`），不存在 H5 子平台运行态，且父容器 CSS flex 已居中。
3. **`Gpos_kiosk` 的 `3_1-..3_5-` 目录重命名**：全工程跳转均走不可变的 `pageCode`（`PAG260116...`），不依赖页面目录名。
4. **`calcPartialRefundOrder.js` 覆盖 `orderDetail`**：`MoneyCalculator_v1` 内部读取 `transactionPrice` 而非 `payPrice`，且从未改写行级 `payPrice`；旧单测报错系将整单算价器误当成逐行减数量工具所致。
5. **`weighing_device.sql` 删除与本地 `tareWeight` 差异**：云端表定义实际迁至 `src/model/device/weighing_device/weighing_device.sql`（`runtime_db` 表 `id=51238` 正常存在）；本地 `SUNMI TH (Main)` 的 `resolveDetailScaleMeta(tareWeight)` 提交系本地 Copilot 仓库未上云实验提交，云端 MaxIDE `2.15.0`～`2.15.2` 从未上线该逻辑。
6. **r5 候选 C2「视频槽上传图片被静默丢弃」**：视频上传控件实测 `accept="video/mp4"`，真实文件选择器无法选中图片；用 DataTransfer 绕过 accept 强行注入 png 后 console 明确报 `อัปโหลดได้เฉพาะวิดีโอรูปแบบ MP4 เท่านั้น` 与 `อัปโหลดไฟล์สื่อไม่สำเร็จ`，前端有提示。原「静默丢弃」是测试手法绕过 accept 过滤造成的假象，**勿建单**。
7. **r5 候选 C5「主题色 5 位十六进制可保存」**：输入 `12345` 点保存，1 秒内捕获红色 toast `กรุณากรอกรหัสสีฐานสิบหก 6 หลัก เช่น D64B1F`（请输入 6 位十六进制色值），色值框回填 `fe6000`，服务端 `themeColor` 未变。校验生效，**勿建单**。
