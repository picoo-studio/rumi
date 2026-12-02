# 餐饮核心业务域（商品 / 订单 / 桌台 / 计价 / 小票）

> 类型：**领域知识**。来源：`projects/SUNMAX(ASSET)/prd/*`、`restaurant_service/_meta/{domain,table}`、
> `restaurant_web/page/`、`restaurant_web/i18n/prod.json`。整理于 2026-11-19，口径 V2.16。
> 标注：**（推断）** 未在运行态核实；**（未核实）** 资料内没有。涉及「文档与代码口径不一致」的地方已单列，不要单方面当规则用。

## 1. 商品域

### 1.1 结构

| 概念 | 要点 |
|---|---|
| 商品类型 | `packageType` 套餐 / `singleType` 单品 / `meterialType` 物料 |
| 主体 | `SpuBO` + `SkuBO`；`ProductBO` 聚合 `skuId / ingredients / customizations / subProducts / packageGroupId` |
| 多规格 | SKU 级 `isDefault`；价格面有 `sellAmount` 售价、`memberAmount` 会员价、`costAmount` 成本价（高精度 8 位小数）、`takeOutAmount`、`deliveryPrice` |
| SKU 其他 | `code` 编码、`businessNumber` 业务唯一编码、`i18LabelValue` 多语言名、`inventoryModel`（true 有库存）、`status`、`sortNumber` |
| 分类 | 父子分类、排序、批量建/删/改名、门店+总部合并查询 |
| 菜单 | `menu` + `timeMenu`（按时段）+ `platform_menu`（按渠道）；状态枚举 `MenuStatus / DataStatus / AmountStatus` |
| 单位 | 主数据 `product_unit`，Web 在 `good/unit_management` |
| 渠道开关 | `sku_sell_channel`：`enableSkuSalesChannelService` / `disable...` |
| 批量运营 | 批量改价、批量上下架、批量上传图片、商品导入 |

### 1.2 做法（Preference）与加料（Modifier）

- 组织方式：**分组 → 分组值（条目）**。
  - 做法：`CustomizationGroupBO`（`customizationGroupId/Name`、`customizationList`、`sortNumber`、`orgId`）
  - 加料：`IngredientGroupBO`（`settingType`、`ingredientGroupList`、`sortNumber`）
- 商品与属性关联：`spuCustomizationRelation` / `spuCustomizationGroup` / `spuIngredientRelation` / `spuIngredientGroup`。
- **命名对照（容易搞混）**：
  | 中文 | 代码 | 英文词条 | 泰文词条 |
  |---|---|---|---|
  | 做法 | `customization` | Preference | ตัวเลือก |
  | 加料 / 小料 | `ingredient` | Modifier | ตัวเลือกเพิ่มเติม |
  | 原料 | `material` | Ingredient | — |
  | 配方 | `recipe` | Recipe | — |
- 必选 / 最多可选：`必选 Required / ที่จำเป็น`、`最多可选 Maximum Selectable / เลือกได้สูงสุด`；校验不受计价规则影响。

### 1.3 做法/加料的计价规则（V2.16 重点）

**改造前**：规则挂在条目上，称重菜品只“按重量循环加价”，非称重只“按数量加价”。

**改造后 P0（本期）**：

| 层级 | 规则 |
|---|---|
| 分组计价模式 | `按分组值计价`（默认，兼容存量）/ `按分组统一计价`（**P1，本期置灰**，点击提示“该能力 P1 版本上线”） |
| 非称重商品 | 每个分组值二选一：`固定计价`（0 元即免费）或 `按数量计价`（单价 × 商品数量） |
| 称重菜品 | 每个分组值二选一：`固定计价`（0 元即免费）或 `按重量计价`（单价 × 实称重量，元/斤） |
| 校验 | 两套规则**必填缺一不可保存**；非免费单价 > 0 且不超上限；金额精确到分 |

**点单/计价套用规则（POS / 扫码 / Kiosk 三端一致）**：

1. 按商品基本类型（称重 / 非称重）自动选规则集；**套餐按子菜自身类型**取规则。
2. 商品行金额 = 商品原价 × 份数 + 全部加料金额 + 全部做法金额。
3. 改实称重量 → **仅**按重量项重算，固定项不变；改数量 → **仅**按数量项随数量变化，固定项不变。
4. 展示：循环/按重量项显示 `+单价 × n`；固定项只显示金额，0 元显示“免费”，不显示倍数。
5. 跨分组按「做法 / 加料」两列分别汇总。
6. **提交订单时固化计价快照**，后续配置变更不回写历史订单；旧终端只读展示快照金额，禁止按旧规则重算。
7. 端不支持新规则 → **禁止受影响商品下单并提示升级，不得按旧规则静默计价**。
8. 免费项小票不打印价格；优惠适用范围维持现状。

**服务端实际落地口径（重要，与 PRD 有差）**：
- 枚举 `PricingModeEnumBO` 只有 `FIXED`（固定计价）/ `BY_QUANTITY`（随菜品数量计价）。
- 落在**条目级**：`CustomizationListVO.pricingMode`、`IngredientVO.pricingMode`。
- 计价引擎：`pricingMode` 以请求回传为准，**缺失时按 `BY_QUANTITY` 兜底**，不读商品配置
  （`orchestration/sale&service/order_process_store/order_calculate/orderPriceCalculateEngineV1`）。
- **未见到「按重量计价」枚举值**；PRD 的称重规则可能由其他字段承载或尚未实现（**推断**）。

**P1 规划（不做，仅预留）**：按分组统一计价 + 固定/阶梯/规格/规格阶梯 4 种分组加价规则；
非目标：预修饰符、按时段节假日定价、平台统一计价配置入口。

### 1.4 标签（普通标签 / 过敏原）

| 维度 | 普通标签 | 过敏原标签 |
|---|---|---|
| 创建 | 仅手动 | 系统预设 14 大类（不可删/改名/停用，仅能改“收银台弹窗”开关）+ 预设外可手动建 |
| C 端筛选 | 勾选=**仅展示含该标签**，多选 **AND** | 勾选=**剔除含任一**所选过敏原，多选 **OR** |
| 组合 | 先执行过敏原剔除，再执行标签筛选 | |
| 收银台 | 不弹窗 | 按分组配置开关，命中即弹窗（多命中合并），弹窗展示全量详情 + 全部标签 |
| 套餐 | — | 按**必选子菜**聚合参与剔除；可选子菜不参与 |

事实：Web 词条中**未检索到“过敏原”**，该功能可能尚未上线（**推断**）。

### 1.5 销售配置与称重

`ProductConfigBO`：临期提醒、自动下架、预警开关、**件数商品上下限**、**称重商品上下限**、
出库规则、是否允许超售、配送价格设置、商品组合。
称重菜品是商品基本类型之一（词条 `Bulk / ตามน้ำหนัก`）。

## 2. 订单域

### 2.1 来源 / 渠道 / 服务类型

| 维度 | 取值 |
|---|---|
| 一级渠道 `platform` | `pos` / `qr`（扫码）/ `self`（自助）/ `delivery`（外卖） |
| 二级渠道 `subPlatform` | `pos` / `h5` / `grabfood`（TV 端另有 `SELF`，见 TV 文档） |
| 订单类型 `subOrderType` | `selfPos` / `thirdPartyPos` / `selfQr` / `thirdPartyQr` / `selfTakeout` / `thirdPartyTakeout` |
| 服务类型 `serviceType` | `dinein` 堂食 / `takeout` 外带 / `pickup` 自提 / `delivery` 外卖 |
| 菜单侧服务类型 | `dineIn` / `pickup` / `delivery`（3 值，比订单侧少 takeout） |
| 经营类型 `businessType` | `fsr` 正餐 / `qsr` 快餐 |

### 2.2 关键字段（`OrderBO`）

`orderId/orgId/storeId`、`orderTime` 下单、`payTime` 最新支付、**`settleTime` 结算时间**、`completeTime`、
`tableId`、`roomId` 包间、`seatedNum` 实际就餐人数、`memberId`、
`serviceUserId` 服务员、`cashUserId` 收银员、`platform`、`subPlatform`、`orderType`、`serviceType`、
`serialId`/`storeSerial`（取餐号）、`refundTime` 整单退款时间、`refundUserId`、`version`。

金额字段：`orderAmount` 原单金额、`discountAmount`+`discountInfo`、`packFee` 打包费、`serviceFee` 服务费、
`roomFee` 包间费、`deliveryFee`、`tipAmount` 小费、`taxAmount`+`taxInfo`、
`payableAmount` 应付、`actualAmount` 实收、**`payChangeFee` 抹零**、`auxCurrencyPayableAmount` 辅助币种。

商品行（`OrderDetailBO`）：`spuId/spuName/skuId/skuName`、`quantity`、`price`、`unit`、`originalSellPrice`、
`displayPrice`、`ingredients`、`customizations`、`taxInfo`、`includedTaxPrice`、`includedOrderAmount`、
`discountAmount`、`feeAmount`+`feeInfo`、`remark`、`categoryId`、`subOrderDetails`+`packageGroupId`（套餐子菜）、
`seatId`（按座分组）、`orderBatchNo`（下单批次）、`isRefund`、`costPrice`。

**界面金额口径**：`总计 = 商品行金额 + 增值费(Additional Charge) − 折扣 + 税`；
商品行 = `原价 × 份数 + 加料合计 + 做法合计`；小票/购物车/订单详情/报表金额必须一致。

### 2.3 状态

| 状态族 | 取值 |
|---|---|
| 订单主状态 `OrderStatusBO` | `create` 创建 / `refund` 退单 / `settled` 提交 / `cancel` 取消 / `pending` 待接单 |
| 外卖履约 `TakeawayOrderStatusEnumBO` | `create → pending → accepted → preparing → ready → delivering → completed`；异常 `cancel` / `failed` |
| 履约状态 `OrderFulfillmentStatusEnumBO` | `pending` / `preparing` / `ready` / `delivering` / `settled` / `cancel` / `refund` |
| 接单请求 | `pending` 待接单 / `accept` 已接单 / `reject` 已回绝 |
| 退款 | `init → refunding → sucess / fail` |

**取餐叫号状态机**（`order/collect`，TV 分栏依赖它）：

```
WAITING(待准备) --prepare--> PREPARING(制作中) --call/complete--> READY(待取餐,已叫号) --complete--> COMPLETED(已取餐)
```

- `orderCollectCall` 仅 PREPARING/READY 可叫号，叫号后 `status=READY` 且计数 +1；
  **“进 READY 列表”等价于“被叫过号”**。
- 注释里出现过 `COLLECTED`，代码实际用 `COMPLETED`（口径不一致）。

### 2.4 结账与结算时间（对账口径）

- **结算时间 = 订单流转到「已结账」状态的时间**；已结账前提是“无剩余应付”；
  快速点单（支付后自动结账）与桌台（手动结账）只是路径差异，状态机统一为「未结账 → 已结账」。
- 未支付 / 已取消 / 已支付未结算 → **无结算时间**。
- 订单管理页维度分段 `[下单时间 | 结算时间]`，默认下单时间；**维度同时决定筛选字段与列表排序字段**。
- 筛选**确认式应用**：条件改动不立即生效，点「确定」统一查询；有未应用改动时「确定」高亮。
- 维度=结算时间：无结算时间的订单**不进结果**（即使未改日期范围）。维度=下单时间：无结算时间的订单照常出现、排末尾、时间位显示 `—`。
- 部分退款/整单退款仍按**其最终结算时间**参与筛选；一笔订单只出现一次。
- 金额：列表展示**原单金额**；详情展示**实收净额 = 原单金额 − 退款额**；整单退实收 0。
- 三端（Web / 手持 / 台式）交互与结果一致；默认按下单时间倒序，无升序切换控件。
- 导出：异步任务，≤60s 生成，单次上限 20,000 条，状态 `排队中/生成中/已完成/已失败`，下载链接 24h 有效。
- 泰国本地化：适配 PromptPay / TrueMoney 结算回调；UTC 存储、当地时区展示。

> **口径冲突（未裁决）**：另一份 PRD 把结算时间定义为「资金实际到账时间，由支付渠道回调写入，非支付完成时间」。
> 两者在“未回调/延迟回调”场景取值不同，**使用前需确认以哪份为准**。

### 2.5 挂单 / 退单

- **“挂单”在 PRD 与 Web 词条中均未出现**。相近能力只有词条 `暂存 Save draft`（上下文为盘点单）、
  服务端 `PreOrderBO` / `createPreOrderService` / `confirmPreOrderService`（位于 `order/abandon/`）、
  未结账订单查询（`queryUnsettledOrdersByStoreId`、`queryTablePendingOrderService` 等）。
  **挂单的入口、时效、是否占桌、跨端恢复规则未核实**。
- 退单/退菜：`OrderDetailBO.isRefund` + `refundReason`；订单级 `refundTime`；
  退款明细走 `orderRefundDetail` / `payRefundService` / `refundPaidOrder`；退菜需展示退项的做法/加料金额构成。

## 3. 桌台域

| 概念 | 实体 / 服务 |
|---|---|
| 区域（餐区） | `DiningSectionBO`：`saveDiningSectionService`、`batchSave...`、`checkSectionTableNumService`、`refreshSectionMessageService` |
| 桌台 | `DiningTableBO`：`tableId`、`tableName`、`capacity`、`status`、`sectionId`、`sortInSection`、`version` |
| 包间 | 订单侧 `roomId` + `roomFee`；词条 包间 `Private Room / ห้องส่วนตัว` |
| 桌台操作 | 合并桌台、清台 `diningTableCleanService`、留桌 `holdTableService`、桌台呼叫服务 `createDiningTableServiceService`、灵活状态 `TableFlexStatusEnumBO`（`progress`/`complete`） |

桌台 `status` 的具体枚举值（空闲/占用/待清台）**未核实**。

### 二维码三级

| 码 | 作用 |
|---|---|
| 总部码 `HQ QR Code` | 顾客先选实际门店，再进入门店码；**选择前不得使用门店级能力**（含会员），且只展示已启用扫码点餐的门店 |
| 门店码 `Store QR code` | 进入时已确定门店 |
| 桌台码 `Table QR code` | 进入时已确定门店 + 桌台 |

桌码实现：`DiningCodeBO`（`diningCode`、有效期 `startTime/endTime`、`status`）；
`QrCodeSettingsBO`：`orderSwitch` 扫码下单、`paySwitch` 扫码支付、`afterSettleExpire` 结账后失效、
`timeLimit`、`effectiveTime`、`reprintTempQrCode`、`tableInfoChange`/`tableSortChange`（桌台变更刷新码）；
刷新/下载：`refreshDiningCode`、`createTableDiningCodeService`、`downloadTableQRCodeService`（对应门店/总部版）。

### 排队与预约

- 服务端同时存在 `reservation` 与 `booking` 两域，**分工与边界未核实**。
- 预约动作：`createReservationService`、`callReservationService`（叫号）、`recallReservationService`（重呼）、
  `skipReservationService`（过号）、`voidReservationService`（作废）、`querySeqService`/`refreshSeqService`（取号序列）。
- 取餐叫号（自取场景）在 `order/collect`，见 2.3。

## 4. 会员与营销（模块级）

**会员**：档案（`MemberBO`，含手机号唯一校验）、等级（`MemberLevelBO`/`MemberRuleBO`，支持每日重算与规则变更应用）、
储值（`BalanceAccountBO` + 充值单 + 支付明细）、积分（`PointsAccountBO` + 规则 + 过期）、
会员活动与储值活动、会员合并/迁移、连锁会员统计。

**营销**：活动（整单/品类/商品折扣、商品特价、兑换）、优惠券（折扣/代金/兑换 + 适用范围 + 批量核销/退回）、
广告位 `AdSettingsBO`、角色折扣权限。

**扫码点餐会员（分层契约，理解成本低但别混层）**：

| 层 | 回答什么 |
|---|---|
| `SunmaxAccountIdentity/Session` | 顾客是谁、是否登录（Account Center `sunmiUserId`） |
| `PrivateMembershipContext` | 是否已认领该品牌/连锁或独立门店的私域会员 |
| `ServiceProviderMembership` | 服务商大会员（后续独立建设，本期不做） |
| `OrderingSession` | 购物车/桌台/扫码上下文 |
| 订单会员快照 | 会员归属在**订单创建同一请求中固化** |

范围规则：连锁在连锁范围内、独立店仅自身范围，**不跨品牌不跨独立门店**；同手机号/同 `sunmiUserId` 重复提交必须**幂等**。
本期不支持：积分抵扣、余额支付、资料编辑、资产修改。OTP 只证明手机号控制权，**≠ 会员创建成功**；认证前不展示任何会员资料。

## 5. 小票与打印

### 模型

- 模板：`SysPrintTemplateBO`（含 **`defaultLang` / `lang`**、`bizKey`、`isDefault`、`types`、`columns`、`version`）、
  `SysPrintBizBO`、`StorePrintTemplateBO`、`synStoreTemplate`（门店同步）。
- 业务类型（词条）：收银小票 Receipt、结账小票 Checkout Receipt、**预结单 Pre-bill receipt**、
  储值小票 Top-up Receipt、交班小票 Shift Handover Receipt、日结小票 Daily Receipt、转台单 Transfer table slip。

### 双语小票规则

- 配置：总部管理员在模板配置器启用双语 → 选**主语言 + 辅语言** → 编辑头/尾多语言文本 → 导入菜单多语言对照表；
  配置下发并缓存到 POS 本地。Feature Flag `gpos-bilingual-print-v25` 控制，关闭回退单语。
- 排版：58mm / 80mm 两档；菜品名主语第一行、**辅语第二行缩进 2 字符**，辅语最多折 3 行，超出以 `...` 截断；
  财务标签 80mm 可同行拼装、58mm 自动折行；**缺失辅语不渲染该行**（不打印空行/null）；金额右对齐。
- 泰国合规：保留 RD 泰文法定标识（`TAX INVOICE (ABB.) / ใบกำกับภาษีอย่างย่อ`、Tax ID、POS ID、Receipt No）；
  日期用**佛历**（2026 → 2569）；货币 `฿`；泰文四层音符重叠校正。
- 补打：**禁止实时读商品库**，结算瞬间落盘「下单多语言快照」（本地 `order_bilingual_snapshot`），补打取快照；
  头部尾部加印比正文大 50% 加粗的 `补打 / REPRINT`（泰 `ใบสำเนา`）水印；旧单无快照走单语兜底。
- 渲染：文字转位图（Graphic Mode）本地渲染，<200ms、数据流 ≤300KB；
  异常时 **1.5 秒内安全退化为单语（主语泰文）纯文本 ESC/POS**，不卡结账。
- 数据迁移：`item_name` 保留，新增 `item_name_lang` 双写。
- 交叉规则：小票各项金额须与实际计价规则一致；固定 0 元项打印“免费”；KDS 双语为 P1、双语标签自定义为 P2，本期不做。

## 6. 使用提醒

1. 判断金额类问题先确认口径：列表看原单金额、详情看实收净额。
2. 计价类问题先确认商品基本类型（称重/非称重）与分组值计价模式，再核对快照。
3. 不要假设“挂单”“过敏原”等词条能力一定已上线，见各节标注。
4. 泰文词条存在误译（详见 `glossary.md` 末尾），直接复用文案前需核对语义。
