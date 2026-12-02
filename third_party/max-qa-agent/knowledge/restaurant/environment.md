# 环境 / 门店 / 设备

## Web 沙箱
- URL: https://restaurant-web-ng68eh-sc0dev.sandbox.biot-apps.com
- API: https://api-cn1.biot-apps.com
- 门店视角路径: /branch/... ；总部视角: /headquarters/...
- 前端为 React 低代码(MAX)框架，交互注意见 methods.md
- 账号: `assettest0716@sunmi.com`（密码不在知识库写明文；在工作台初始化向导或会话环境变量 `RESTAURANT_WEB_PASS` / Secrets 中配置）。门店 test0716 与总部「主线测试环境店铺0716」共用同一登录。

## 门店 / 组织
- 单店 test0716 (storeId S002607164480044772) —— 手持/Web 同店,便于端到端一致性验证
- 总部下含 teststore1~5

## Android 设备与待测包（各自独立,勿混用包名）
| 端 | 设备SN | 包名 | 实测版本 | 备注 |
|---|---|---|---|---|
| 台式POS | DP03261F10437 | com.sunmidebug.PRJ260304e3yj3gmeareln7fdabyuh7die | V2.15.1 / 79427563 | Restaurant Desktop |
| 手持POS | VA04263J40623 | com.sunmidebug.PRJ260304p4juj4teg9bbslnb79c377n6h | V2.15.1 / 79427568 | Restaurant Mobile |
| **叫号TV** | **DP03261F10437（与台式POS同机）** | **com.sunmidebug.PRJ2603043169leitsts0hulwsp37hf9pj** | V2.16.1 叫号屏（需求版本名；实装构建以现场 `dumpsys versionName` 为准，参见下方第 28 行） | 叫号屏展示/播报；Android 容器 MaxSingletonActivity |

### ⚠️ 同一设备装多个待测包（2026-11-17 实测，踩过大坑）
- **DP03261F10437 一台 D3 PRO 上同时装了 POS 包和 TV 叫号包**，包名同为 `com.sunmidebug.PRJ260304…` 前缀但后半段不同，极易混淆。
- 判定前台是哪个包：`adb -s <SN> shell dumpsys window | grep mCurrentFocus`。
- 启动指定包：`adb -s <SN> shell am start -n <包名>/com.sunmi.max.app.container.MaxSingletonActivity`。
- 列全已装待测包：`adb -s <SN> shell pm list packages | grep sunmidebug`。
- **教训**：曾因"一台设备只有一个待测包"的错误假设，把"叫号无法真机触发"误判为环境阻塞，白花大量时间找接口和静态分析 APK；实际切到 POS 包即可在「叫号取餐」页真实触发。查设备能力前先列包，不要靠假设。

- ⚠️ 用例常要求"全球主线2.16",但现网设备实装 **V2.15.1**。执行时须区分【未具备2.16功能】与【产品缺陷】,不得声称已装2.16。经计价需求实测:V2.15.1 已具备"做法加料计价方式(固定/随数量)"配置与算价能力。
- 辅助应用 dev.androidmcp 非待测包,勿混淆。装远程APK用本机 iapk(见 methods.md)。

## 平台与 AIDE / 腾黄路由参数（多项目隔离核对基准）
- **所属租户**：`SUNMAX(ASSET)`（`tenantCode` / `max-tenant-code` / `TODHORN_TENANT`：`TNT2507318t916e5ft3qqqugb8yjjgg9i3`）
- **解决方案**：餐饮全球主线（`portfolioCode` / `TODHORN_PORTFOLIO`：`POC2603042z9e92z8syxuaz75azv166hif`，腾黄单号前缀 **`F38R-*`**）
- **AIDE 工作区**：`aide-workspace-code`：`WKS_2115345820629995520`；默认 `portfolioVersionCode`：`PVC260923licgw86d1q0adlfg5nh2l9bhp`
- **本机运行态隔离目录**：`.workbuddy/fleet-tv-explore/`（探索/候选单/隔离拉代码 `pulled/`）、`.workbuddy/fleet-tv-verify-queue/`（复验队列）。与 `knowledge/gpos/`（`S02R-*`、`.workbuddy/gpos-explore/`）严格隔离。
