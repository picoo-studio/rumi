# 餐饮业务术语表（中 / 英 / 泰）

> 类型：**领域知识**。来源：`restaurant_web/i18n/prod.json`（`th` 字段）、服务端枚举 BO、PRD 原文。整理于 2026-11-19。
> 用途：读页面/接口/日志时快速对号，避免把同一概念当成两个东西（或反之）。

## 1. 组织与门店

| 中文 | English | ไทย | 备注 |
|---|---|---|---|
| 租户 | Tenant | — | 仅系统字段 `tntInstCode` |
| 机构（连锁） | Chain | สถาบัน | 机构编号 = Chain ID |
| 总部 | Headquarter | สำนักงานใหญ่ | 管理侧能力集合 |
| 门店 | Store | ร้านค้า | |
| 单店 / 连锁 | single / chain | — | `StoreTypeEnumBO` |
| 收银员 | Cashier | พนักงานคิดเงิน | |
| 服务员 | Waiter / Service staff | — | 订单字段 `serviceUserId` |

## 2. 商品与点餐

| 中文 | English | ไทย | 备注 |
|---|---|---|---|
| 菜品 / 商品 | Item / Product | สินค้า | |
| 菜品名称 | Item Name | ชื่อรายการ | |
| 商品分类 | Category | ชื่อหมวดอาหาร | |
| 规格 | Spec | สเปค | SKU 级 |
| 单位 | Unit | หน่วย | |
| 单价 | Unit Price | ราคาต่อหน่วย | |
| 数量 | Quantity | จำนวน | |
| 套餐 | Combo | คอมโบ | `packageType` |
| 单品 | Single | — | `singleType` |
| 标签 | Tag | แท็ก | |
| 做法 | Preference | ตัวเลือก | 代码 `customization` |
| 加料 / 小料 | Modifier | ตัวเลือกเพิ่มเติม | 代码 `ingredient` |
| 原料 | Ingredient | — | 代码 `material`，与“加料”英文撞车 |
| 配方 | Recipe | — | 代码 `recipe` |
| 做法分组 | Preference Group | กลุ่มตัวเลือก | |
| 加料分组 | Modifier Group | กลุ่มตัวเลือกเพิ่มเติม | |
| 必选 | Required | ที่จำเป็น | |
| 最多可选 | Maximum Selectable | เลือกได้สูงสุด | |
| 固定计价 | Fixed pricing (`FIXED`) | — | 词条无泰文 |
| 随菜品数量计价 | By quantity (`BY_QUANTITY`) | — | PRD 也写“按数量计价” |
| 按重量计价 | By weight | — | **服务端枚举中未见** |
| 称重商品 | Weighing Items / Bulk Item | ชั่งน้ำหนักสินค้า | |
| 称重 | Bulk | ตามน้ำหนัก | |

## 3. 订单与金额

| 中文 | English | ไทย | 备注 |
|---|---|---|---|
| 订单 | Order | ออเดอร์ | |
| 订单来源 | Order Source | ที่มาของออเดอร์ | `platform` |
| 订单渠道 | Order Channel | ช่องทาง | `subPlatform` |
| 服务类型 | Service type | ช่องทางการขาย | ⚠️ 泰文误译为“销售渠道” |
| 用餐类型 | Dining option | ประเภทการรับประทานอาหาร | |
| 堂食 | Dine-in | ทานที่ร้าน | |
| 外带 / 自提 | Takeaway / Pickup | — | |
| 外卖 | Delivery | — | ⚠️ 有一条泰文词条写成 `GrabFood` |
| 已结账 | Complete | ชำระเงิน | |
| 未结账 | Pending / unpaid | ค้างชำระ | |
| 待付款 | Waiting for payment | รอชำระเงิน | |
| 已取消 | Cancelled | ยกเลิก | |
| 已完成 | Completed | เสร็จสิ้น | |
| 退款 | Refund | คืนเงิน | |
| 退款中 | Refunding | กำลังคืนเงิน | |
| 折扣 | Discount | ส่วนลด | |
| 税费 / 税额 | Tax / VAT | ภาษี / ภาษีมูลค่าเพิ่ม | |
| 服务费 | Service fee | ค่าบริการ | |
| 增值费 | Additional Charge | ค่าบริการเพิ่มเติม | 对应 `settings_checkout_fee` |
| 小费 | Tip | — | 独立 `tip` 域 |
| 抹零 | Rounding | การปัดเศษ | 字段 `payChangeFee` |
| 应付 | Payable amount | — | `payableAmount` |
| 实收 | Actual amount | — | `actualAmount`；详情“实收净额=原单−退款” |
| 结算时间 | Settle Time | — | `settleTime`；口径有两份文档冲突 |

## 4. 桌台与二维码

| 中文 | English | ไทย | 备注 |
|---|---|---|---|
| 桌台 | Table | โต๊ะ | |
| 区域（餐区） | Area | โซน | ⚠️ 与地理 Region/ภูมิภาค 同词不同义 |
| 包间 | Private Room | ห้องส่วนตัว | `roomId` |
| 桌台二维码 | Table QR code | รหัส QR ของโต๊ะ | |
| 门店二维码 | Store QR code | รหัส QR ของร้าน | |
| 总部二维码 | HQ QR Code | QR สำนักงานใหญ่ | 需先选门店 |
| 清台 | Clean table | — | `diningTableCleanService` |
| 并台 | Merge table | — | |
| 排队叫号 | Queue calling | หมายเลขคิว | 预约域 `reservation` |
| 取餐号 | Pickup number | หมายเลขรับ | 订单域 `order/collect` |

## 5. 叫号 TV（Display）

| 中文 | English | ไทย | 备注 |
|---|---|---|---|
| 制作中 / 准备中 | Preparing | กำลังเตรียม（目标） | 现状资源为英文未译 |
| 请取餐 | Pick up / Please collect your food | พร้อมรับออเดอร์（目标） | 现状栏标题为「取单 / Pick up」 |
| 叫号 | Call number | — | POS 触发 |
| 叫号 TV 设置 | Queue display TV settings | — | Web 经营设置页签 |
| 显示语言 | Display language | — | 取自所在软件 |
| 叫号语音 | Calling voice | — | 独立于显示语言 |
| 取餐方式（按号/按姓名） | — | — | Kiosk 自填姓名才显示 |
| 扫码登录门店 | Scan the QR code to login | สแกนคิวอาร์โค้ดเพื่อเข้าสู่ระบบ | 配对页 |
| 扫码成功 | Scanned successfully | สำเร็จ | |

## 6. 打印与小票

| 中文 | English | ไทย | 备注 |
|---|---|---|---|
| 小票 | Receipt | ใบเสร็จรับเงิน | |
| 结账小票 | Checkout Receipt | ใบเสร็จชำระเงิน | |
| 预结单 | Pre-bill receipt | ใบเรียกเก็บเงิน | |
| 储值小票 | Top-up Receipt | ใบเสร็จการเติมเงิน | |
| 交班小票 | Shift Handover Receipt | ใบปิดกะ | |
| 日结小票 | Daily Receipt | ใบเสร็จสรุปรายวัน | |
| 补打 | REPRINT | ใบสำเนา | 水印，字号比正文大 50% 加粗 |
| 档口 | Stall | — | 厨房档口/结账档口 |

## 7. 会员与营销

| 中文 | English | ไทย | 备注 |
|---|---|---|---|
| 会员 | Member | สมาชิก | |
| 会员等级 | Membership Level | ระดับ（สมาชิก） | |
| 积分 | Points | พอยท์ | |
| 储值 | Top up | เติมเงิน | |
| 优惠券 | Coupon | คูปอง | |
| 促销活动 | Promotions | รายละเอียดส่วนลด | |

## 8. 词条质量提醒（复用文案前必看）

1. `服务类型 Service type` 的泰文是“ช่องทางการขาย（销售渠道）”，语义错位。
2. `外卖 Delivery` 有词条泰文直接写成 `GrabFood`。
3. `区域` 同时承载“餐区 Area/โซน”与“地理区域 Region/ภูมิภาค”。
4. `原料 Ingredient` 与 `小料 Modifier` 的英文词条交叉混用。
5. `制作中` / `请取餐` 的泰文在 TV 资源里仍是英文（`Preparing` / `Pick up`），PRD 目标串未进资源。
6. 全局限定：`SYS.LANGUAGE_MAP` 58 项是能力上限，实际翻译资源 11 项（TV 端），不要混用。
