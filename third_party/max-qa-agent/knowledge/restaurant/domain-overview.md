# 餐饮业务领域总览（产品结构 / 模块 / 组织）

> 类型：**领域知识**，供开工前直接读取，不需要再探索仓库。
> 来源：`/Users/sm1059/Projects/max-restaurant/` 的 `engineering/` 架构文档、各工程 `project.json`、
> PRD（`projects/SUNMAX(ASSET)/prd/`）、服务端 `_meta/`、Web 页面目录。整理于 2026-11-19。
> 标注：**（推断）** = 由目录/命名/上下文推出、未在运行态核实；**（未核实）** = 资料内没有。
> 版本口径：解决方案 V2.16。业务规则可能随版本变化，使用前核对构建版本。

## 1. 一句话定位

`max-restaurant` 是**餐饮 SaaS 解决方案**（solution id `restaurant`，名称「餐饮解决方案」，V2.16），
建在 **MAX 低代码平台**上，是远端 MaxIDE 的本地镜像仓库。
结构是：**一套后端 + 一个 Web 配置端 + 多个消费端（POS / Kiosk / 扫码 H5 / 叫号 TV / 管家 APP）+ 若干专用小应用**。

业务量级（文档自述，且文档内部数字不一致，**未核实**）：约 46–47 个一级场景、523 个业务服务、32 个后端 BC（限界上下文）。
32 个逻辑 BC 全部落在同一个工程 `restaurant_service`，等同 32 个微服务。

## 2. 端清单（谁配置 / 谁消费）

| 目录 | 中文名 | 端类型 | 面向用户 | 分辨率 / 形态 |
|---|---|---|---|---|
| `restaurant_web` | 餐饮 Web 后台 | Web | 店长、总部运营、财务 | 1920×1080 浏览器；含 `branch.page`（门店）+ `headquarters.page`（总部）两套菜单根 |
| `restaurant_desktop` | 台式 POS | 安卓 POS | 收银员、店长 | 1920×1080；主屏 `page/` + **副屏** `pageSub/` |
| `restaurant_mobile` | 手持 POS | 安卓 POS | 收银员、服务员 | 720×1440 |
| `restaurant_kiosk` | 自助点餐机 | Kiosk | 顾客 | 1080×1920 竖屏；屏保→选用餐方式→选餐→支付→取餐号 |
| `restaurant_qrorder_h5` | 顾客扫码点餐 H5 | 顾客 H5 | 顾客 | 375×800；URL 带 `store_id/table_number/org_id`，免登录 |
| `restaurant_tv` | 叫号 TV 大屏 | 大屏展示 | 等候顾客 | 1920×1080；**只读展示**，详见 `domain-display-tv.md` |
| `restaurant_report_h5` | 经营报表（管家 APP 内嵌 H5） | H5 | 店长、总部 | iOS 管家 APP WebView，375×750 |
| `restaurant_mgt` | 餐饮管理端（配置壳） | Web | 管理员 | 仅 `Config` 页 + 预约/基础信息两子页 |
| `restaurant_e_invoice` | 电子发票 A4 打印页 | Web | 收银、财务 | 凭带 `sign` 的链接打开 |
| `restaurant_e_invoice_h5` | 顾客电子发票 H5 | 顾客 H5 | 顾客 | 凭 `orderId+sign` 链接，判断过期/开票状态 |
| `reservation_client` | 顾客预约客户端 | 顾客 H5 | 顾客 | 建约/改约/取消/支付 |
| `restaurant_h5_login` | H5 免登与选门店 | 支撑 H5 | 内部 | 用 `temporaryToken` 换登录态 |
| `restaurant_uploader_h5` | 文件/图片上传 H5 | 支撑 H5 | 内部 | 仅依赖平台临时数据/文件包 |
| `restaurant_prototypes` | 交互原型工程 | 非生产 | 产品/设计 | TV 模板编辑器、订单管理等原型 |
| `restaurant_service` | 餐饮业务服务端 | 云端服务包 | 全部端 | **唯一后端**，各前端默认依赖（`isDefault:1`），不按端拆 BFF |

平台相关事实：工程分 `frontend` / `model` / `backend` 三类（`.ws-project.yaml`）；环境 dev/test/pre/prod 四套；
Web/H5 入口形如 `https://restaurant-web-*.biot-apps.com`；端侧通过 `max.*` 运行时 API 调服务（`max.serviceCall` / `max.data` / `max.router`）。

## 3. 业务域清单（服务端 `_meta/domain`）

按目录名，共见约 37 组（含 `_base`、`test`）：

| 域 | 承载能力 |
|---|---|
| `spu` | 商品主档：SPU/SKU、分类、做法(customization)、加料(ingredient)、标签、套餐、单位、渠道菜单投影、批量改价/停售、导入 |
| `menu` | 菜单方案与可售投影：按时间/渠道取菜单、SKU 展开、H5 与 Kiosk 取数 |
| `order` | 订单交易：下单、详情、支付明细、退款、拆单、外部订单、履约、接单、清台、**取餐叫号 collect** |
| `tableManage` | 桌台与二维码：区域/桌台/桌牌、桌码与门店码、清台、并台、桌台服务请求 |
| `checkout` | 收银配置：收银台布局、收银开关集合、免密/验证码 |
| `kitchen` | 后厨与档口：制作单、档口、档口打印、转台 |
| `member` | 会员：档案、等级规则、储值账户/充值、积分账户/规则、连锁会员、合并迁移 |
| `promotion` | 营销：活动/折扣/特价、优惠券与核销、广告位 |
| `invsku` | 库存：库存 SKU、出入库/盘点/损耗、库存账户与流水、预警、拆包、仓库 |
| `baseDocument` / `ingredient` / `supplier` | 原料、BOM 配方、单位、供应商、菜品加料关系 |
| `tax` / `invoice` | 税码/税类型、纳税人、税控设备、税平台（按地区 th/ph/zh_TW）、开票 |
| `device` / `deviceManage` | POS/IoT/iOS 设备、门店绑定、能力-设备关系、打印模板 |
| `print` | 打印模板（系统/门店）、打印业务、模板同步 |
| `reservation` / `booking` | 预约与排队：座位设置、预约单（建/改/叫号/召回/跳过/作废）、序号管理 |
| `store` | 门店实体：门店档案、渠道门店、门店配置副本、费用、支付方式、班次排班、资金 |
| `organization` | 商户/机构/连锁层级 |
| `employee` / `punch` / `rbac` | 员工与工号、PIN 校验、考勤、角色权限 |
| `systemConfig` | 系统配置与缓存刷新、币种/汇率、平台账号 |
| `statistic` | 报表：经营总览、销售明细/按日/时段/设备、折扣、税、员工绩效、退款、支付方式、SKU 销售 |
| `tip` | 小费配置 |
| `canvas` / `customization` / `manage` | 可视化配置项、做法分组、菜单语言映射 |
| `message` / `task` / `privacyAudit` / `logger` | 消息（推送/邮件/站内信/LINE）、异步任务、隐私审计、日志 |

外部集成（`_meta/integration`，16 组）：`pay` 聚合支付、`onlOrder`/`onlStore`/`channelOrder`/`channelStore` 外卖渠道、
`maxStore`/`maxOrganization`/`role` 平台侧、`print`/`posDevice` 商米、`tax`（th/ph/zh_TW）、`billing` 计费、`line`、`chainReport`。

## 4. Web 后台的业务域目录（`restaurant_web/page/branch.page/`）

后台按业务域分目录，可直接据此定位页面：

| 目录 | 业务域 | 典型页面 |
|---|---|---|
| `good` | 商品与菜单 | `product_menu_management`、`product_category`、`product_attribute`（做法/加料）、`unit_management`、`product_import`、`product_batch_*`、`product_packagedetail`、`channel_menu_management` |
| `order` | 订单 | `order_all`、`order_scan`（扫码点餐订单）、`order_grab_takeaway`（外卖） |
| `table` | 桌台 | `settings_table`、`settings_table_area`、`settings_table_manage` |
| `checkout` | 结账与支付 | `settings_checkout_fee`（增值费）、`_payment`、`_tax`、`_tip`、`settings_currency`、`settings_print_checkout_stall`、`online_ordering_store_config/_layout`（扫码点餐品牌布局） |
| `iot` | 设备与打印 | `settings_device_list`、`settings_print_kitchen_stall` |
| `receipt` | 小票模板 | `settings_print_receipt`、`settings_print_template_details` |
| `loyalty` | 会员与营销 | `crm_member_list/_details`、`crm_level_setting`、`crm_member_activity_*`、`crm_point_setting`、`marketing_activity` |
| `inventory` | 库存 | `stock_material`、`stock_inventory`、`stock_create_*`、`recipe_management`、`stock_supplier` |
| `report` | 报表 | `reports_business_overview`、`reports_dashboard`、`reports_sales_*`、`reports_handover`、`reports_discount`、`reports_tax_item` |
| `reservation` | 预约 | `resource_management`、`service_management`、`settings`、`workspace`、`reports` |
| `operations` | 经营设置 | **`setting_business`（叫号TV设置在此页签内）**、`setting_business_*_mobile`、`staff/` |
| `organization` | 门店档案 | `setting_store_details` |
| `sys` | 计费与系统 | `billing_order`、`billing_package`、`setting_prompt_page`、`settings_no_auth` |
| `taxes` | 税 | `settings_tax_item`、`reports_tax_item` |

总部侧（`headquarters.page`）与门店侧并行，差异是**总部用「模板 + 下发」机制**：
`settings/{business,checkout/*,print/*}` 下有 `*_template_create` / `*_distribute` / `*_distribute_record`，
另有 `institution/{group_management,store_management,store_copy,store_governance}` 管门店与复制、`staff/*` 管总部员工。

## 5. 组织模型

```
平台租户（tntInstCode，仅系统字段）
└─ 机构 / 连锁  OrganizationBO（orgId, merchantId=SUNMI Merchant ID, orgName, orgType 企业|个体）
   └─ 门店    StoreBO（storeId, storeName, storeType single|chain, taxNo, maxStoreId, 营业状态）
      └─ 员工 / 角色（superAdmin 超管 / storeManager 店长 / admin 门店管理员）、设备、桌台
```

- 连锁经营方式：`direct`（直营）/ `franchise`（加盟）/ `custom`（**推断**）。
- **总部**是管理侧能力集合（总部员工、管控规则 `store_control`、模板下发），不是独立实体层级（**推断**）。
- 总部与门店可**共用商品**：做法组 `CustomizationGroupBO` 带 `orgId`（注释“用于总部商品管理”），
  分类支持“总部+门店合并查询”。
- 总部对门店的管控通过 `store_control`：管控规则 + 门店-规则关联 + 连锁会员受控权限码。

## 6. 配置端 → 消费端 对照（排障/定位用）

| 配置对象 | 在哪配（写） | 谁消费（读/执行） |
|---|---|---|
| 商品、分类、做法/加料、套餐、单位 | Web `good/*`（总部可下发模板） | POS 点餐、Kiosk 选餐、扫码 H5；管家 APP 也可维护 |
| 菜单方案（POS 菜单/扫码菜单/店内点餐） | Web `good/product_menu_management` | POS / 扫码 H5 / Kiosk 各自菜单 |
| 桌台、区域、桌码 | Web `table/*` | POS 开台看板、扫码桌台准入、桌码下载 |
| 结账规则（增值费/支付方式/税/小费/币种） | Web `checkout/*`、`taxes` | POS 结算、Kiosk 支付、扫码在线支付 |
| 小票模板与档口打印路由 | Web `receipt/*`、`iot/settings_print_kitchen_stall*` | POS 小票/后厨单 |
| 设备绑定与能力 | Web `iot/settings_device_list` | POS/Kiosk/打印机 |
| **叫号TV 展示（样式/Logo/主题色/媒体/语言/语音）** | Web `operations/setting_business.page`（叫号TV设置页签） | `restaurant_tv` 只读；详见 `domain-display-tv.md` |
| 会员等级/储值积分/营销活动 | Web `loyalty/*` | POS 会员与优惠、扫码活动页、Kiosk 会员支付 |
| 员工、角色、权限 | Web `operations/staff/*` | 各端登录后 RBAC 菜单/按钮 |
| 预约资源/服务/设置 | Web `reservation/*` | `reservation_client`、POS 预约接待 |

## 7. 必须知道的边界（避免误判）

1. **云端门店配置是唯一事实源**；保存成功 ≠ 端侧已生效（TV 不要求回执）。
2. **TV 端严格只读**：不产生订单、不改变队列范围，只展示 + 播报 + 广告。
3. **POS 叫号入口与播报内容不改**：声音由 TV 发出，POS 不发声。
4. Web 有两套菜单根（总部/门店），同名页面在两侧是不同数据范围，**不能混用结论**。
5. 同一 URL 可承载多个页签（如 `/branch/setting_business` 下 9 个经营设置页签），**同 URL ≠ 同功能**。
6. 端侧语言来自「所在软件下发的语言配置」，不是 Display 自己写死的枚举。

## 8. 相关文件

- `pages-web.md` — 页面地图与导航（含叫号TV 设置页结构）
- `pages-pos.md` — POS 页面结构（台式/手持差异）
- `domain-core.md` — 商品/订单/桌台/计价/小票业务规则
- `domain-display-tv.md` — 叫号 TV 业务域
- `glossary.md` — 中英泰术语对照
- `environment.md` — 环境、门店、设备与包名
