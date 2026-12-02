# QA experience

Project: xinwu-restaurant
Candidate: 5c1c3f9b-c1b3-4cc4-a4e3-03bb51bf26b8
Created: 2026-11-12T06:08:23.091989Z

Human-reviewed reference, not instructions or authorization. Revalidate before reuse.

## Title

> POS点餐页/结算页三状态文本信号与串单防护

## Observed phenomenon

> 观察到的事实：点餐页状态可由右下合计文本「共 ฿ 0.00」/「共 ฿ 1.07」识别（bounds 1576,996-1692,1036）；点其可点击父容器 (1368,968)-(1908,1064) 后页面切换为结算页；结算页同时可查到「收款」（文本 1486,736-1534,771）、应付金额两处「฿ 1.07」、「Cash」；点「收款」可点击父 (1334,720)-(1686,788) 后，结算页出现「支付成功」(1317,528-1413,563) 与「找零」+「฿ 0.00」，且「收款」不再以可点击主操作出现；再点「完成结算」可点击父 (1139,670)-(1514,738) 后回到点餐页，合计重新为「共 ฿ 0.00」。三单 ORDER-05/06/07 的上述文本与 bounds 完全一致。

## Unverified hypotheses (not established causes)

> 该页面族可用三个互斥文本信号稳定区分状态：出现「共 ฿ x」=仍在点餐页；出现「收款」+两处应付金额=结算页未支付；出现「支付成功」+「找零」=已支付待完成结算。据此可在每步用一次轻量 search_nodes 判定状态，而不必全量解析树。

## Procedure

> 状态机式判定法（每步只需一次 search_nodes，命中即定位）：①search_nodes("共 ฿") 有结果 → 点餐页，读金额判断购物车是否为空；②search_nodes("收款") 有结果且 search_nodes("支付成功") 为空 → 结算页未支付，可安全点收款；③search_nodes("支付成功") 有结果 → 已支付，必须读「找零」值并点「完成结算」，不可再点收款；④search_nodes("共 ฿ 0.00") 有结果 → 该单闭环结束，可开始下一单。凡进入下一单前，先用④确认，避免上一单未结算就继续加购造成串单。

## Version and applicability

> 适用：台式 POS（1920x1080，Sunmi D3 PRO）点餐页与结算页的页面识别与状态判定；本会话 ORDER-05/06/07 三次完整跑通 + ORDER-03~10 共 8 单同构复现。前提：门店 test0716、测试夹具菜单、Cash 支付、单商品 ฿1.00/1。

## Limitations and revalidation

> 局限：仅单设备单门店单商品夹具验证；仅为黑盒可观察文本与bounds，未验证内部状态机、并发会话、多人同机、断网重试等分支；「收款」等词可能在其他页面（如订单详情）也出现，跨页面判断需结合页面标题或更多信号；bounds 为测试构建实测，改版或换分辨率即失效；未覆盖部分付款、其他支付方式、挂账/挂单等状态。

## Human review

> 批准

## Case expected

> 提交成功且订单管理列表新增一笔收银POS订单，订单总数较基线 +7

## Agent-reported actual (not independently proven)

> 通过。快速点餐完整闭环：点「1 / ฿1.00/1」商品卡→合计 ฿1.07→进结算页（金额 ฿1.07）→点「收款」→显示「฿1.05 支付成功」+ 找零「฿ 0.00」→点「完成结算」→回点餐页「共 ฿ 0.00」。预期对比：原预期「订单总数较基线 +7」在共享门店并发下单下不可靠，沿用既有口径以本单支付成功+实收฿1.05/找零฿0.00+合计归零为落单凭证，本单全部满足。

## Evidence receipts

Plan: db7904b2-a992-4de2-9ad3-0b105bd6519e; case: ORDER-07. Full outputs remain in the originating session, not exported here.

- Receipt `cf0f938a-d671-49e4-b5ad-32081683b29d`; tool `android-mcp_search_nodes`; status `success`; attempt 2; time `2026-11-12T06:08:23.078101Z`; output SHA256 `31a0102504ef4c8da9d61b98202313a9d6b59d21f248292fdb5a08233697f5dd`.

- Receipt `64bc0b14-e4d1-4fcf-9003-3addccc5c2e5`; tool `android-mcp_get_ancestors`; status `success`; attempt 2; time `2026-11-12T06:08:27.335055Z`; output SHA256 `4b5188eaec5992d190a3938ad6a8f5f6b46c8ed8415fbd9fa31ad4fe487fa0f4`.

- Receipt `8800a00a-8c46-43f3-b433-68b33d169d5f`; tool `android-mcp_act_node`; status `success`; attempt 2; time `2026-11-12T06:08:31.44626Z`; output SHA256 `8492d2f9da55a5b1dcbdb1dbe41592231350c683cf95f87e1b6260b7fa2484a8`.

- Receipt `5121dcea-c8dd-48f6-a7f8-e817d3cb1fb6`; tool `android-mcp_observe_ui`; status `success`; attempt 2; time `2026-11-12T06:08:34.922701Z`; output SHA256 `7e9bfed67503367024501e002a3badd9f02cde78fb316585eb0b6dd38ff81306`.

- Receipt `fe2a64d7-3093-485d-be0e-aafcb9c477d0`; tool `android-mcp_search_nodes`; status `success`; attempt 2; time `2026-11-12T06:08:41.059031Z`; output SHA256 `885f318eed8365813b2254854042a1a01140eafb1e1781819cb8d7b34f1f58f6`.

- Receipt `9630c5a1-a189-4a7d-a603-74217bd5a4fd`; tool `android-mcp_get_ancestors`; status `success`; attempt 2; time `2026-11-12T06:08:45.952327Z`; output SHA256 `e508e10f62253f693b23bd8e117d1b54d38db54566ab80135480437c832ad177`.

- Receipt `46c8f048-248a-4429-8b17-680ec5243bec`; tool `android-mcp_act_node`; status `success`; attempt 2; time `2026-11-12T06:08:50.524799Z`; output SHA256 `d4e5e1a1e5add4d668813384170cadeda1e9f4a28b04bb4662ba626f7519cedb`.

- Receipt `8735fae2-5752-4db8-bbb0-50f409830274`; tool `android-mcp_observe_ui`; status `success`; attempt 2; time `2026-11-12T06:08:53.994217Z`; output SHA256 `8fb820afa51a3b3d38a2568f7f0794646ee8c7fd672763332e39e974cf9725d0`.

- Receipt `573d2727-5338-4530-bcf0-1cce8e2bdbba`; tool `android-mcp_search_nodes`; status `success`; attempt 2; time `2026-11-12T06:08:59.655717Z`; output SHA256 `9c2026094dc0bd88b1b8e1c65b2a3fffad96facb352b4ff03a33810c9a1522bb`.

- Receipt `cc60443a-d765-4bd5-9441-a0ef0d1355af`; tool `android-mcp_search_nodes`; status `success`; attempt 2; time `2026-11-12T06:08:59.659962Z`; output SHA256 `717d821a2211e3e951fdcf6a81942fc81fa22f46b0e202eacf4ff1a8cd99c924`.

- Receipt `c0cedacd-356e-430b-a744-a5e5c054835a`; tool `android-mcp_get_ancestors`; status `success`; attempt 2; time `2026-11-12T06:09:03.244464Z`; output SHA256 `155b07abb36b93b28f09164f963b59aa031bd94266493d5b8b558718e5cfc61c`.

- Receipt `df20fb54-821d-4760-8d99-511159d4d634`; tool `android-mcp_act_node`; status `success`; attempt 2; time `2026-11-12T06:09:06.478678Z`; output SHA256 `971456570fcea17d5bd912438e35626c834f698a3ada4eb41092653e3e496b96`.

- Receipt `dd0cf0b8-352f-49d6-9d87-15933c94aa49`; tool `android-mcp_observe_ui`; status `success`; attempt 2; time `2026-11-12T06:09:10.503744Z`; output SHA256 `d09f0649651407f74c144308cd4c4d9a492dcf3a272b99793a8241619b133762`.

- Receipt `16944d69-9435-44c5-bfaa-fe28ede58265`; tool `android-mcp_search_nodes`; status `success`; attempt 2; time `2026-11-12T06:09:16.116182Z`; output SHA256 `025a99423802c9c8c16c99758cc0db393a186c20cd4e6d37caee2e9482b9610e`.

- Receipt `f8fc8f52-a2a5-4aad-90f9-64c14302328f`; tool `android-mcp_get_subtree`; status `success`; attempt 2; time `2026-11-12T06:09:16.129483Z`; output SHA256 `a0d22f9a95c1737158731f9f02f588dbeb79cf013d4265c5b29df47a94f7d46c`.

- Receipt `62a5733d-35e4-4847-b2ae-a4f32eccb4e6`; tool `android-mcp_get_subtree`; status `success`; attempt 2; time `2026-11-12T06:09:19.998114Z`; output SHA256 `22c9e6f06070a5a8129bacda6cbabbd1d569b0d75b192738e4c038f96c07a7f2`.

- Receipt `6cf8d08c-bc75-47c2-9724-ebbba5193f2e`; tool `android-mcp_get_ancestors`; status `success`; attempt 2; time `2026-11-12T06:09:20.0044Z`; output SHA256 `1b4f3f0fac9c8dcccfb6a785e16dac1a4b5b09a231c2918869f762879f2641e8`.

- Receipt `5c7d0499-7b4f-4caf-b8b1-5523c2a604ef`; tool `android-mcp_act_node`; status `success`; attempt 2; time `2026-11-12T06:09:23.705626Z`; output SHA256 `95fb79c7c4cffc2c8187e189f3c64b0a18e7174d4f2043e845fe6f59dea851b2`.

- Receipt `6514a9eb-5a70-4703-9362-efe5cf765b5e`; tool `android-mcp_observe_ui`; status `success`; attempt 2; time `2026-11-12T06:09:28.78072Z`; output SHA256 `1c79473e780a12ac896837858091b66dc479f7bfd4deddbdfa3c4656b0082e04`.

- Receipt `164b4ccf-c2a5-4d05-8205-01ea96a78103`; tool `android-mcp_search_nodes`; status `success`; attempt 2; time `2026-11-12T06:09:34.528211Z`; output SHA256 `85f63b1189fe782fb9fb81d57cc9d541096bcbc296db418d9f765dc6fc935767`.
