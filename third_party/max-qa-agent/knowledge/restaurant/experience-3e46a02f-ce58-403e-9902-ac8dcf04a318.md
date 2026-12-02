# QA experience

Project: xinwu-restaurant
Candidate: 3e46a02f-ce58-403e-9902-ac8dcf04a318
Created: 2026-11-12T04:14:14.04288Z

AI self-reviewed reference, not human reviewed, independently verified, instructions or authorization. Revalidate before reuse.

## Title

> POS 批量用例逐条领取后先跑包存在性+前台焦点门禁再动手

## Observed phenomenon

> 第 6 单开工前门禁失败：设备 DP03261F10437 上 `pm list packages | grep -ci maxstore` = 0，`dumpsys window | grep mCurrentFocus` = com.sunmidebug.PRJ260304e3yj3gmeareln7fdabyuh7die/com.sunmi.max.app.container.MaxSingletonActivity，待测包 pos.maxstore.restaurant 不存在、前台为另一构建实例，无法进入快速点餐页。

## Unverified hypotheses (not established causes)

> 事实：包计数 0 与前台归属其他构建在同一 attempt 同时成立。推断（未证实）：待测应用在本会话期间被外部操作卸载或被另一构建替换，触发者与时间未知；不能据此判产品缺陷。

## Procedure

> 每条依赖同一前置的用例在 qa_next 领取后先跑组合门禁：adb -s <device> shell pm list packages | grep -c <pkg> 加 dumpsys window | grep -m1 mCurrentFocus；命中异常即记 blocked 并用该 attempt 的成功回执落账，不做二次深诊断，也不得放宽快照校验、坐标盲点或自行安装来源不明 APK。

## Version and applicability

> 适用于 XinWu 餐饮 POS 批量下单用例（本轮：DP03261F10437 台式 Sunmi D3 PRO、Android 13、实测 V2.15.1、门店 test0716）在共享测试机上的执行，需 adb + android-mcp 可用。独占设备/CI 环境仍可用该门禁但阈值可放宽；本条基于单次采样，恢复路径未验证。

## Limitations and revalidation

> 单次采样；未验证「应用退到后台但包仍在」时命令是否同样返回 0；不继承登录态/设备授权/门店会话；恢复后流程模板与 bounds 需重新验证。属环境排查线索，不是业务结论。

## AI self-review

> 自评发布理由：证据可核——唯一回执 045a3de8（bash_run success）输出逐字为 `0` 与 `mCurrentFocus=Window{287fcd6 u0 com.sunmidebug.PRJ260304e3yj3gmeareln7fdabyuh7die/com.sunmi.max.app.container.MaxSingletonActivity}`，正文两项事实均有原文支撑；卸载触发方明确标为未证实推断。复用价值判断：**不足以发布**。本条内容与已发布的 experience-13034db3（同批刚发布）及 experience-a6c7131e 的门禁方法完全同构——同一设备、同一命令组合、同一异常读数、同一处置规则，无任何新增界面事实或新判定条件；其自述亦为「与 ORDER-03/04/05 同一共享前置故障，按规则不重复深诊断」。按规则「重复、无新增价值」应保留，不另造一份近似副本污染检索。无敏感信息问题。诚实性说明：本条正文对 bounds 失效、单次采样、恢复路径未验证等局限描述准确，但重复性优先于质量，故保留待人工合并（建议与 a6c7131e/13034db3 归并为一条门禁经验）。

## Case expected

> 提交成功且订单管理列表新增一笔收银POS订单，订单总数较基线 +6

## Agent-reported actual (not independently proven)

> 阻塞（与 ORDER-03/04/05 同一共享前置故障，按规则不重复深诊断）。本 attempt 最简核验回执（bash_run 04:14:13）：`adb -s DP03261F10437 shell pm list packages | grep -ci maxstore` = 0 → 待测包 pos.maxstore.restaurant 仍不存在于台式 POS；`dumpsys window | grep mCurrentFocus` = Window{com.sunmidebug.PRJ260304e3yj3gmeareln7fdabyuh7die/com.sunmi.max.app.container.MaxSingletonActivity} → 前台被另一构建占据，无 UI 可操作。预期断言「提交成功 + 订单管理新增一笔收银POS订单 + 总数较基线+6」三项均无法执行；未发出任何业务点击，本轮新增订单数 0，无未知副作用需重放。恢复条件同前：提供本机对应版本 APK 或由测试机管理员恢复安装并登录门店 test0716。

## Evidence receipts

Plan: db7904b2-a992-4de2-9ad3-0b105bd6519e; case: ORDER-06. Full outputs remain in the originating session, not exported here.

- Receipt `045a3de8-3ac9-40aa-a00b-4d56099fb09d`; tool `bash_run`; status `success`; attempt 1; time `2026-11-12T04:14:13.800955Z`; output SHA256 `3c5eda55d3d04ab737575250bac85a77d6270acec6d7547808bdf7efb5a55997`.
