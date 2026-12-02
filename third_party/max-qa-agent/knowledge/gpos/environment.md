# GPOS 环境 / 路由参数 / 工程清单

> 严禁混用全球主线（`knowledge/restaurant/`）的租户、方案编码、门店（`test0716`）或账号。

## 1. 平台与 AIDE / 腾黄路由参数（2026-11-30 实测确认）
- **所属租户**：`Sunmi TH`
  - `tenantCode` / `max-tenant-code` / `TODHORN_TENANT`：`TNT221031vlpmjl9c7vmj0afql3d6ri6f9`
- **解决方案**：`GPOS F&B`（标识 `gpos_restaurant`，描述 `F&B for Thailand`）
  - `portfolioCode` / `TODHORN_PORTFOLIO`：`POC250807z54j6ukn9c7rkqmrijtgzlyl0`
  - `softId`：`SW2403254jbn0igp386p20jws2sqyglim`
- **AIDE 工作区**：
  - `aide-workspace-code`：`WKS_2097509433721622528`
  - 当前活跃 `portfolioVersionCode`（`aide-portfolio-version-code`）：`PVC261127z8497z905f36m20w80ga1l34j`
    - 注：历史会话还存在 `PVC261010gkwfxix23e9e7shnwsdg2kffr`、`PVC2608191cyq7c1arispz8sh9mw7rhpx1`；若任务或用户提供了具体 AIDE URL，以 URL 参数中的 `portfolioVersionCode` 为准。
  - 已启用测试/质量技能（7 个）：`max-test-analysis`、`max-test-plan`、`max-test-cases`、`max-test-baseline`、`max-test-report`、`max-defect-discovery`、`max-defect-verify`。
- **腾黄（Todhorn）缺陷单路由**：
  - 单号前缀：**`S02R-*`**（全球主线为 `F38R-*`，看到前缀不一致立即停手核查环境）
  - 查重与提单必须覆盖租户与方案环境变量（`~/.agent-fleet/cred/todhorn-env.sh` 默认指向全球主线，不可裸用）：
    ```bash
    set -a; source ~/.agent-fleet/cred/todhorn-env.sh; set +a
    unset TODHORN_BASE_URL
    export TODHORN_TENANT="TNT221031vlpmjl9c7vmj0afql3d6ri6f9"
    export TODHORN_PORTFOLIO="POC250807z54j6ukn9c7rkqmrijtgzlyl0"
    ```

## 2. 方案下属工程清单（`POC250807z54j6ukn9c7rkqmrijtgzlyl0` 实测）
| 端 / 类型 | 工程名 | 编码标识 | `projectCode` |
|---|---|---|---|
| 台式 POS（Desktop） | `Gpos_v2` | `gpos_app` | `PRJ230602irw0ytdph34vu8t06siqg7a0r` |
| 手持 POS（Handheld） | `Gpos_m` | `Gpos_m` | `PRJ2402015kl4jevtlcz394zfgjje6bpvn` |
| 叫号屏（TV Calling Screen） | `Gpos_tv` | `Gpos_tv` | `PRJ240814nz8e4a5qsf8b3blg42q37wmkb` |
| 自助点餐机（Kiosk） | `Gpos_kiosk` | `Gpos_kiosk` | `PRJ2601165gxclr0nbef12ct11u2ijppdn` |
| 商家 Web 后台 | `Gpos_web` | `Gpos_web` | `PRJ230611hzdyzuz0mq17wzsvrtza83l28` |
| 扫码点餐 H5 | `qr_order` | `qr_order` | `PRJ230425uu8tv19wg5s123qhk1spm8s0b` |
| 报表 H5 | `Gpos_Report_H5` | `GposReportH5` | `PRJ231007eirb2msbk0t9twkp0z8kg9qn4` |
| H5 资源上传 | `h5_assets_uploader` | `h5_assets_uploader` | `PRJ230814mt4udpcpbhhzh5n6lhqsbxkjm` |
| H5 登录 | `Gpos_h5_login` | `Gpos_h5_login` | `PRJ240814luha4xurgp0m7h83dsk928sbc` |
| 电子发票模板 | `Gpos_e_invoice_template` | `Gpos_e_invoice_template` | `PRJ251208q25g6ky8xh2rrfj2mjer7c8xr` |
| 预订客户端 | `Reservation Client` | `reservation_client` | `PRJ260422eecjln9m9eicdze41q4ai9ryr` |
| 建站前端 | `Gpos_website_builder` | `Gpos_website_builder` | `PRJ260424qbsmugzjb5f2laqxl4s61j29b` |
| 业务模型 | `Gpos` | `retail` | `PRJ230425swmlf7wqxfiwgb1mq7iaj9wke` |
| 建站模型 | `website_builder_service` | `website_builder_service` | `PRJ260425hplwlu65bcdh33nwjpbh2s3s3` |
| 餐饮数据 | `Gpos Restaurant Data` | `restaurant_data` | `PRJ250811g21bscferrgg31pkvx0gb8f05` |

### V2.16（`PVC261127z8497z905f36m20w80ga1l34j`）核心工程绑定迭代与本地基线（2026-11-30 实测）
- **本地老版本基线**：`/Users/sm1059/Projects/max-restaurant/projects/SUNMI TH (Main)`（停在 2026-11-18 V2.15.x，引擎 `3.9.3` / `3.9.4.gpos`）
- **V2.16 云端绑定迭代**（11-24～11-27 从全球主线跨方案同步升级）：
  - `Gpos`：`SI261124-0076187`（`ITE261124wagcprt9ielyp5wd1gsisjy2p`，`feat-2.16.1`）
  - `Gpos_v2`：`SI261124-0076130`（`ITE261124862czpwfgvygiqtwizyasddnn`，`feat-2.16.1`，Muse `3.11.0`）
  - `Gpos_m`：`SI261124-0076146`（`ITE2611244jtebud5iwith4twi8q92ssp7`，`feat-2.16.1`，Muse `3.11.0`）
  - `Gpos_web`：`SI261109-0074832`（`ITE261109vn8vpt9fcs9su2xdte2nga580`，Muse `3.11.0`）
  - `Gpos_tv`：`SI261013-0071535`（`ITE261013bzaguvyvpyeih4drrjzpttv4h`，`3.10.1`）
  - `Gpos_kiosk`：`SI261028-0073813`（`ITE261028w9jnyd9xmg34cs3jjp3snwszk`，Muse `3.11.0`，注意 APK `versionName` 仍为 `2.15.1`）
  - `qr_order`：`SI261028-0073663`（`ITE261028bc1yzmd8ua0vpeu9ek6lh23lk`，Muse `3.11.0`）
  - `Gpos_Report_H5`：`SI261028-0073674`（`ITE261028ihaxsvqqxiwxki9y2f3ngxyhh`，Muse `3.11.0`）
  - `Gpos Restaurant Data`：`SI261110-0074885`（`ITE261110iqwuq4h6pt44svj2p9ccp1y0s`）

## 3. Web 沙箱 / 门店 / 账号 / 设备（2026-11-30 实测回填）
- **Web 测试地址**：`https://gpos-web--sc1f4g.sandbox.biot-apps.com`（登录页 `/login`，登录后落在 `/branch/setting_business`）
- **测试门店**：`teststore0227！`（`shopId`/`storeId` = `S002602279025029692`）；历史单据中的 `Store5` 是另一套环境，勿混用
- **测试账号**：`gpostest0227@sunmi.com`（`userId` = `789358`）；密码走 Secrets 变量 `$DSH_SECRET_GPOS_WEB_PASS`，**知识库不写明文口令**
  - 读取方式：登录态已存在时，可从 `localStorage.userLoginInfo` 回读账号（值为 `[{account, userId}]`，password 字段为空串）
- **门店员工 PIN 码**：`1234`（2026-12-01 用户提供；用于手持/台式 POS 收银员登录。此前试 1111 被拒）
- **配置端界面语言**：右上角地球图标切换，已验证 中文(简体)/English/ไทย/မြန်မာဘာသာ 四项
- **真机与包名**：
  - 若复用物理设备 `DP03261F10437`（D3_PRO）或 `VA04263J40623`（V3），动机前必须：
    1. 检查「稳定性测试助手」或全球主线 QA 是否正在占机；
    2. 执行 `adb -s <SN> shell pm list packages | grep -iE 'sunmi|gpos'` 与 `dumpsys window | grep mCurrentFocus`，确认目标 APK 包名与 `versionName/versionCode`，不得把全球主线包当成 GPOS 包。

## 4. 本机运行态隔离目录
- 探索状态与证据：`.workbuddy/gpos-explore/`（含 `state.json`、`evidence/`、`pending-issues/`、`pending-issues/processed/`、`pulled/`）
- 缺陷复验队列：`.workbuddy/gpos-verify-queue/`
- 源码拉取隔离：`ws pull` 一律显式传 `-o .workbuddy/gpos-explore/pulled/<工程名>-<日期>`
