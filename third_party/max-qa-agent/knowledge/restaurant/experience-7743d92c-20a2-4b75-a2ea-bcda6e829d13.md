# QA experience

Project: xinwu-restaurant
Candidate: 7743d92c-20a2-4b75-a2ea-bcda6e829d13
Created: 2026-11-12T04:14:29.9517Z

AI self-reviewed reference, not human reviewed, independently verified, instructions or authorization. Revalidate before reuse.

## Title

> 批量 POS 用例开工前先做包存在性+前台焦点门禁，避免整批卡在空快照

## Observed phenomenon

> 批量下单进行到第 7 单时，用例无法开始：设备 DP03261F10437 上 `pm list packages | grep -ci maxstore` 返回 0，dumpsys window 的 mCurrentFocus 为 com.sunmidebug.PRJ260304e3yj3gmeareln7fdabyuh7die/com.sunmi.max.app.container.MaxSingletonActivity，即待测包 pos.maxstore.restaurant 已不存在、前台是另一个构建实例。

## Unverified hypotheses (not established causes)

> 事实：同一 attempt 的两项只读检查同时给出「包计数 0」与「焦点属其他构建」。推断（未证实）：待测应用在本会话执行期间被从设备上卸载/替换，可能由外部人工操作或另一套自动化安装覆盖导致；具体触发者与时间未知，不能据此判定产品缺陷。

## Procedure

> 每轮开工前用一条命令做前置门禁：adb -s <device> shell pm list packages | grep -c <pkg>，并附 dumpsys window | grep -m1 mCurrentFocus 确认前台归属。计数为 0 或焦点非待测包 → 立即判环境 blocked 并向用户索取 APK/要求恢复测试机，不再逐条重复诊断共享故障的依赖用例；不要放宽快照校验、不要坐标盲点、不要自行安装来源不明的 APK。

## Version and applicability

> 适用于 XinWu 餐饮 POS 在 Android 设备上的批量用例执行（本轮：DP03261F10437 台式 Sunmi D3 PRO 1920x1080、Android 13、实测 V2.15.1、门店 test0716），且需 adb 与 android-mcp 同时可用。若待测应用改为其他包名或测试机为独占环境，门禁命令与判定阈值需相应调整；本条基于单次采样观察，恢复路径未验证。

## Limitations and revalidation

> 单次采样，未验证「应用仅退到后台但包仍在」时该命令是否同样返回 0；不继承本轮登录态、设备授权与门店 test0716 会话；恢复后需重新验证流程模板与 bounds。属环境排查线索，不是业务结论。

## AI self-review

> 自评发布理由：证据可核——唯一回执 41047fe1（bash_run success）输出逐字为 `0` 与 `mCurrentFocus=Window{287fcd6 u0 com.sunmidebug.PRJ260304e3yj3gmeareln7fdabyuh7die/com.sunmi.max.app.container.MaxSingletonActivity}`，正文两项事实均有原文支撑；卸载触发方标为未证实推断。复用价值——本条是三条同型门禁记录中唯一明确「批量任务在整批开工时即跑一次前置门禁、命中异常就把该条及所有共享此前置的依赖用例一次性判环境 blocked 并交付阶段结果」的记录，把防重复诊断的边界从单条提升到整批，直接对应宿主防循环规则，可复用于任何批量 POS 执行；相较已发布的 experience-a6c7131e/13034db3/3e46a02f（侧重逐条领取时的门禁与 APK 包名比对），本条贡献的是整批收敛策略这一不同层面的处置纪律。无敏感信息——仅设备序列号、包名与窗口标识。诚实性检查——已限定 DP03261F10437/V2.15.1/test0716，声明单次采样、未验证应用退后台时命令返回值、恢复路径未验证、不继承登录态与门店会话，且明确属环境排查线索而非业务结论。符合发布条件。AI 自评不构成独立复核，换环境须复验。

## Case expected

> 提交成功且订单管理列表新增一笔收银POS订单，订单总数较基线 +7

## Agent-reported actual (not independently proven)

> 阻塞（与 ORDER-03/04/05/06 同一共享前置故障，不重复深诊断）。本 attempt 最简核验回执（bash_run 04:14:29）：`pm list packages | grep -ci maxstore` = 0 → pos.maxstore.restaurant 仍不在设备 DP03261F10437；mCurrentFocus 仍为 com.sunmidebug.PRJ260304e3yj3gmeareln7fdabyuh7die/MaxSingletonActivity → 无待测 UI 可操作。预期断言「提交成功 + 订单管理新增一笔收银POS订单 + 总数较基线+7」三项均无法执行；未发出任何业务点击，本轮新增订单数 0，无未知副作用。恢复条件：提供本机对应版本 APK 或由测试机管理员恢复安装并登录门店 test0716。

## Evidence receipts

Plan: db7904b2-a992-4de2-9ad3-0b105bd6519e; case: ORDER-07. Full outputs remain in the originating session, not exported here.

- Receipt `41047fe1-acfe-4815-ab0c-8951104f0b37`; tool `bash_run`; status `success`; attempt 1; time `2026-11-12T04:14:29.695814Z`; output SHA256 `3c5eda55d3d04ab737575250bac85a77d6270acec6d7547808bdf7efb5a55997`.
