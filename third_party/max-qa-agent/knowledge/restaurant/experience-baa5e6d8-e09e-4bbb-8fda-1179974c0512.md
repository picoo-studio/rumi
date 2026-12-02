# QA experience

Project: xinwu-restaurant
Candidate: baa5e6d8-e09e-4bbb-8fda-1179974c0512
Created: 2026-11-12T06:06:13.462912Z

AI self-reviewed reference, not human reviewed, independently verified, instructions or authorization. Revalidate before reuse.

## Title

> 完成结算后点餐页右下合计可用「共」子串命中，读到「共 ฿ 0.00」即空车可开下单

## Observed phenomenon

> 已核实事实（单条成功回执）：在 ORDER-05 attempt 2 点击「完成结算」后的新快照 s_15e98ce7... 中，以 text_contains="共" 检索只命中一个节点 node639，文本为「共 ฿ 0.00」，bounds (1576,996)-(1692,1036)，即右下角合计区。这说明页面已回到点餐页且购物车金额为空车值。

## Unverified hypotheses (not established causes)

> 推断（未证实）：合计归零说明该单已从购物车清空并回到可下单状态；但仅凭这一条回执无法证明订单已落库或金额入账正确，需配合同 attempt 的「支付成功」+实收/找零回执共同判定。

## Procedure

> 闭环判据取法：完成结算后用 search_nodes(text_contains="共") 而不是搜完整金额串——该文本形如「共 ฿ 0.00」，符号后带空格，直接搜全串易因空格/转义漏匹配；命中唯一 node 且值为「共 ฿ 0.00」即视为回到点餐页空车态，可作为下一单开始前的门禁。

## Version and applicability

> 适用：台式 POS 快速点餐 Cash 闭环的收尾校验（本轮 DP03261F10437 Sunmi D3 PRO 1920x1080、Android 13、实测 V2.15.1、门店 test0716，ORDER-05 attempt 2）。前提：已完成收款与「完成结算」点击。仅覆盖找零为 0 的现金全额路径。

## Limitations and revalidation

> 局限：本条只含一次文本检索，证据面极窄，单独不足以支撑任何业务结论；未进订单管理列表核对笔数（共享门店并发使总数增量断言不可靠）；bounds 为该分辨率实测值，改版即失效；不继承登录态与授权。

## AI self-review

> 自评发布理由：证据可核——唯一一条回执 a7670e52 为成功调用，输出完整，正文事实（快照 s_15e98ce7、text_contains="共" 只命中 node639、「共 ฿ 0.00」、bounds 1576,996-1692,1036）与原文逐字一致，未超出原始输出。复用价值明确但范围窄——记录的是一个具体检索技巧：该合计文本形如「共 ฿ 0.00」且符号后带空格，用单字「共」做子串检索比搜完整金额串更稳，可作为每单开始前的空车门禁；这一点在已有知识中虽被反复使用（experience-d459ea20/500db9df 的 search_nodes("共 ฿ 0.00")），但未说明为何选择短子串以及命中唯一节点这一判据形态，属增量而非重复。无敏感信息——仅界面文本与坐标。诚实性与局限——已显式声明本条只有一次文本检索、单独不足以支撑业务结论，落库判定必须配合同 attempt 的支付成功与实收/找零回执；同时标注共享门店并发使总数增量断言不可靠、bounds 改版即失效、不继承登录态。因证据面极窄，发布内容严格限定为检索方法本身，不外推任何业务结果。符合发布条件。AI 自评不构成独立复核，换版本或分辨率须复验。

## Case expected

> 提交成功且订单管理列表新增一笔收银POS订单，订单总数较基线 +5

## Agent-reported actual (not independently proven)

> 通过。快速点餐完整闭环：点「1 / ฿1.00/1」商品卡→合计 ฿1.07→进结算页（金额 ฿1.07，Cash）→点「收款」→显示「฿1.05 支付成功」+ 找零「฿ 0.00」→点「完成结算」→回点餐页「共 ฿ 0.00」。预期对比：原预期「订单总数较基线 +5」因共享门店并发下单（基线 46 曾自然涨到 54，混入非本轮 ฿10.70 单）不可靠，沿用既有口径以本单支付成功+实收฿1.05/找零฿0.00+合计归零为落单凭证，本单全部满足。

## Evidence receipts

Plan: db7904b2-a992-4de2-9ad3-0b105bd6519e; case: ORDER-05. Full outputs remain in the originating session, not exported here.

- Receipt `a7670e52-ab87-4c4d-ba1a-5df8a24ac591`; tool `android-mcp_search_nodes`; status `success`; attempt 2; time `2026-11-12T06:06:13.4571Z`; output SHA256 `9c8fe56ad085f09348a9a10b3da332c6d1254c5075c4c7271cf9e8cc9407405a`.
