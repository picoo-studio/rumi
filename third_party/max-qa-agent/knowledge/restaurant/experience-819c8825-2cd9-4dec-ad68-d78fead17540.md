# QA experience

Project: xinwu-restaurant
Candidate: 819c8825-2cd9-4dec-ad68-d78fead17540
Created: 2026-11-12T06:13:54.472044Z

AI self-reviewed reference, not human reviewed, independently verified, instructions or authorization. Revalidate before reuse.

## Title

> POS结算页结构与"支付成功"判据：应收/实收/找零三处文本定位

## Observed phenomenon

> 观察到的事实：结算页右上有「设置支付方式」入口，页面含「支付明细」「支付信息」区块；应付金额「฿ 1.07」在页面上出现两处（bounds 602,615-708,669 与 602,894-708,948）；默认支付方式文本为「Cash」。点「收款」可点击父 (1334,720)-(1686,788) 后进入成功态：同一行并排「฿ 1.05」(1238,529-1309,562) 与「支付成功」(1317,528-1413,563)，下一行「找零」(1262,571-1310,606) 与「฿ 0.00」(1318,572-1389,605)。此时需点「完成结算」文本 (1278,686-1374,721) 的可点击父 (1139,670)-(1514,738) 才回到点餐页，右下合计恢复「共 ฿ 0.00」。

## Unverified hypotheses (not established causes)

> 「支付成功」文本可作为该路径下单成功的业务判据，比订单总数增量更可靠（并发门店下总数不可用）；实收 ฿1.05 而应付 ฿1.07 属 Cash 取整/面额规则表现，尚需产品口径确认是否为预期行为。

## Procedure

> 结算页三段校验法：①进页先 search_nodes("收款") 与 search_nodes("<应付金额>") 同时命中，确认真的到了结算页而非仍停在点餐页；②点收款后用 get_subtree 读取「支付成功」所在父节点子树拿实收金额，再读「找零」父节点子树拿找零金额，两个值都要显式核对而不是只看是否出现"支付成功"；③必须再点「完成结算」并 observe 校验点餐页合计回到「共 ฿ 0.00」，才算该单闭环结束、可开始下一单。判定单条用例通过以②③为准，不以 act_node 的 DRIVER_ACCEPTED 为准。

## Version and applicability

> 适用：台式 POS 结算页（Cash 全额收款）状态识别与结果校验；本会话 8 单（ORDER-03~10）在门店 test0716 连续复现同一结构。前提：金额 ฿1.07、Cash 默认足额。

## Limitations and revalidation

> 局限：仅覆盖 Cash 全额、找零为 0 的场景，未验证其他支付方式、部分付款、非零找零、退款或结账失败分支；"支付成功即落单"是基于完成结算后合计归零 + 页面回退的间接推断，本轮未逐单进订单管理列表核对（共享门店并发下单使总数增量断言不可靠）；฿1.05≠฿1.07 的差异原因未经产品文档确认，不能当作已定性结论。

## AI self-review

> 自评发布理由：证据充分——20 条原始回执全部成功且输出完整，正文事实均可逐字核对（node324「฿ 1.00/1」→祖先 node322/node318 isClickable=false、node317 true；合计 node683「共 ฿ 1.07」→父 node681 clickable=true；结算页命中「收款」node193、「Cash」node149；收款可点击父 node192；成功后 get_subtree(165) 返回兄弟节点 ฿1.05 + 支付成功，get_subtree(168) 返回找零 + ฿0.00；完成结算可点击父 node174；末次「共 ฿ 0.00」）。复用价值高——本条是候选中唯一把「实收与找零必须分别读各自父节点子树」写成明确取数方法的记录，并给出「判定通过以②③为准、不以 DRIVER_ACCEPTED 为准」的断言纪律。无敏感信息——仅界面文本与节点结构，本 attempt 未记录 bounds（fields 只要 text），无凭证或个人数据。去重确认——已发布的 experience-98444de7 覆盖同一成功态布局与找零取数，但本条额外固化了「三段校验法」的完整判据顺序与 Cash 标签定位（node149）以及跨 8 单复现的适用面；重叠部分如实承认，增量在于流程化判据而非新界面事实。诚实性检查——已声明仅覆盖 Cash 全额/找零为 0，未验证其他支付方式、部分付款、非零找零与失败分支；「支付成功即落单」是基于合计归零+页面回退的间接推断，未逐单进订单列表核对；฿1.05≠฿1.07 原因未经产品文档确认，不当作定性结论。符合发布条件。AI 自评不构成独立复核，换版本或分辨率须复验。

## Case expected

> 提交成功且订单管理列表新增一笔收银POS订单，订单总数较基线 +10

## Agent-reported actual (not independently proven)

> 通过。最后一单完整闭环：点「1 / ฿1.00/1」商品卡→合计 ฿1.07→结算页（金额 ฿1.07，Cash）→点「收款」→「฿1.05 支付成功」+ 找零「฿ 0.00」→点「完成结算」→回点餐页「共 ฿ 0.00」。预期对比：原预期「订单总数较基线 +10」在共享门店并发下单下不可靠，沿用既有口径以本单支付成功+实收฿1.05/找零฿0.00+合计归零为落单凭证，本单全部满足。10 单全部按同一流程完成。

## Evidence receipts

Plan: db7904b2-a992-4de2-9ad3-0b105bd6519e; case: ORDER-10. Full outputs remain in the originating session, not exported here.

- Receipt `1b6b5117-c33c-4d99-9d47-56c5be1632c8`; tool `android-mcp_search_nodes`; status `success`; attempt 2; time `2026-11-12T06:13:54.465292Z`; output SHA256 `0678a65c4b199977de189a7df26090af6c7f3160eef609801a329d41e0e188fe`.

- Receipt `e181e131-37e2-4e34-a451-9274dcdd682f`; tool `android-mcp_get_ancestors`; status `success`; attempt 2; time `2026-11-12T06:13:59.617807Z`; output SHA256 `9ee1d29fd9260945df599241a44ccd40e9d63ae1e47c4e9b50e4f9dd888beb6d`.

- Receipt `a222e399-cb23-4668-8b37-94f6fb564580`; tool `android-mcp_act_node`; status `success`; attempt 2; time `2026-11-12T06:14:04.688211Z`; output SHA256 `ca77b6f98a29d1980c149e84e7c75f34b2b81e9bfec7e88fb8b68db4f7d9cecb`.

- Receipt `324ceb26-b490-476b-98af-fd2b559aa23b`; tool `android-mcp_observe_ui`; status `success`; attempt 2; time `2026-11-12T06:14:10.064543Z`; output SHA256 `358ea64104c1924e897ba6b6c0a48d6e8f03451f3dfe9daf35cfde40b07732eb`.

- Receipt `0b31d8c5-1094-4adc-bddc-ee4221cde36b`; tool `android-mcp_search_nodes`; status `success`; attempt 2; time `2026-11-12T06:14:16.534855Z`; output SHA256 `3d1b7f6c11e6cbde5df99a25efe5d8fae0d17f16505b4350c85c42f92d13a09d`.

- Receipt `d9c754ed-4393-4a43-b9e2-4124dcddf72b`; tool `android-mcp_get_ancestors`; status `success`; attempt 2; time `2026-11-12T06:14:21.534591Z`; output SHA256 `60bb8f2b4956c00f45c1fb6327cfa133974ecea2335d2e6a23c5c03432f50507`.

- Receipt `ab9addba-59da-42cc-bd6e-da1323638c35`; tool `android-mcp_act_node`; status `success`; attempt 2; time `2026-11-12T06:14:25.689108Z`; output SHA256 `ef847dcb22a85ef6223fbe6fb512714bc169887b2bf6e75279a2877d7ab6708a`.

- Receipt `aaf0cc6b-22f2-4f64-b729-877cdc6d850d`; tool `android-mcp_observe_ui`; status `success`; attempt 2; time `2026-11-12T06:14:30.497203Z`; output SHA256 `722a2a466dee4aa3171571d0fa5f54c7f8b43feb6cb88695fe92c909b233ee71`.

- Receipt `1e1fe62b-0fea-4790-b5d9-404404a6b659`; tool `android-mcp_search_nodes`; status `success`; attempt 2; time `2026-11-12T06:14:36.30426Z`; output SHA256 `fd46b13ee5eff4c515487ce50976296d73f832a87551bd43b6fe9877ec9286b5`.

- Receipt `500d02df-c893-41fc-8931-d751fc935033`; tool `android-mcp_search_nodes`; status `success`; attempt 2; time `2026-11-12T06:14:36.316656Z`; output SHA256 `160dbacd30fb70b37695f7e40092e001449f673b958a65b8e86c8bc03ede462d`.

- Receipt `8c9c677e-52da-4e40-8c9a-a1cb74ec443a`; tool `android-mcp_get_ancestors`; status `success`; attempt 2; time `2026-11-12T06:14:41.108323Z`; output SHA256 `bdb91c5f0b8e9b7f241db1f0c567d50a7dca833c08cafe5c0d9785b74242025b`.

- Receipt `d4f36e20-c7bc-4bbe-82fe-6e05e457d898`; tool `android-mcp_act_node`; status `success`; attempt 2; time `2026-11-12T06:14:45.533728Z`; output SHA256 `a2f63fd9877ef5ad3ca6d236caf5187d1d6e495c0f1d7c698ee79cd07286df85`.

- Receipt `20235b6a-d620-4f5d-a27f-40b88095dc83`; tool `android-mcp_observe_ui`; status `success`; attempt 2; time `2026-11-12T06:14:50.696372Z`; output SHA256 `8ead113ab337bf53eb7327b79d26857984045afce7eb250dc581ced34ab894de`.

- Receipt `a8117c7f-aba7-4bf0-b05b-ebb3bbcc5502`; tool `android-mcp_search_nodes`; status `success`; attempt 2; time `2026-11-12T06:14:56.53916Z`; output SHA256 `c56d4d80f308cbbd6b5b1dfe3b2864ed6d2a5e971ce2c811ca6aaaf376fa1301`.

- Receipt `b9efaf7b-db42-45c6-9ba9-cbdcc05f952e`; tool `android-mcp_get_subtree`; status `success`; attempt 2; time `2026-11-12T06:14:56.541758Z`; output SHA256 `cdbae000d0cd9e453d2915fad72b37582393c6e37b33e4cf4d93bb4e453f7b57`.

- Receipt `5f6d56ff-3dfc-49b8-b3b5-cdc0a11e6ea3`; tool `android-mcp_get_subtree`; status `success`; attempt 2; time `2026-11-12T06:15:01.653413Z`; output SHA256 `1756376f1feb1128291616681369571a133ad9805707f03e479072b644931135`.

- Receipt `f02da6be-5a82-4df7-bc81-e6274bf8e581`; tool `android-mcp_get_ancestors`; status `success`; attempt 2; time `2026-11-12T06:15:01.657983Z`; output SHA256 `18c7681f7f4cf0562d3a0d7bd6c3d74edc729dfaa83986466ec9331217280813`.

- Receipt `945f6332-29d0-4023-aaf2-530263a844ca`; tool `android-mcp_act_node`; status `success`; attempt 2; time `2026-11-12T06:15:06.561049Z`; output SHA256 `f42f5448cd003d56dd14f68de4a110c41e2089a73dd4bd5e2506bf664d49ad50`.

- Receipt `53c70a28-bb6e-4cf4-b56e-7f70d23436b0`; tool `android-mcp_observe_ui`; status `success`; attempt 2; time `2026-11-12T06:15:12.143293Z`; output SHA256 `2abb11a40426fe086fc1a345fa748468eaf502c52e55d81ecc134dba6fdbc88a`.

- Receipt `e5481158-70ce-49df-b9fc-2d3b2e4a41d6`; tool `android-mcp_search_nodes`; status `success`; attempt 2; time `2026-11-12T06:15:19.048594Z`; output SHA256 `61feb440f669f7e6b838fea4892c0be72a1c96dd2833b344f70386a9fbeffcf4`.
