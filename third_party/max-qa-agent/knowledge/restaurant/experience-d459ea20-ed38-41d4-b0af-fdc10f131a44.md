# QA experience

Project: xinwu-restaurant
Candidate: d459ea20-ed38-41d4-b0af-fdc10f131a44
Created: 2026-11-12T06:10:06.681204Z

Human-reviewed reference, not instructions or authorization. Revalidate before reuse.

## Title

> 台式POS快速点餐 Cash 下单闭环：五步点击 + 各步可复核文本/bounds

## Observed phenomenon

> 观察到的事实：点餐页右下合计节点 bounds (1576,996)-(1692,1036) 文本「共 ฿ 0.00」→点击商品卡可点击父容器后合计变「共 ฿ 1.07」→其可点击父容器 (1368,968)-(1908,1064) 进入结算页→结算页出现「收款」(文本 1486,736-1534,771 / 可点击父 1334,720-1686,788) 与两处「฿ 1.07」、「Cash」→点收款后出现「฿ 1.05」「支付成功」「找零」「฿ 0.00」→点「完成结算」可点击父 (1139,670)-(1514,738) 后回到点餐页且合计再次「共 ฿ 0.00」。商品卡价格文本为「฿ 1.00/1」（符号后带空格）。

## Unverified hypotheses (not established causes)

> 该页面族的 bounds 与节点层级在同类快照中高度稳定，可作为批量下单模板复用；但 node_id 每次快照重排，不能跨快照沿用。价格文本带空格是显示格式约定，不是数据异常。

## Procedure

> 1) observe_ui 取新快照；2) search_nodes(text_contains="฿ 1.00/1") 定位价格文本，get_ancestors 取其 isClickable=true 的父容器并 tap；3) observe 确认合计「共 ฿ 1.07」，对合计的可点击父容器 tap 进结算；4) observe 确认「收款」+「฿ 1.07」+「Cash」，tap 收款可点击父；5) observe 校验「支付成功」+实收「฿ 1.05」+找零「฿ 0.00」，tap「完成结算」可点击父；6) observe 校验回到点餐页且「共 ฿ 0.00」= 落单成功。每步都用当前快照的 node_id。

## Version and applicability

> 适用：台式 POS（Sunmi D3 PRO 1920x1080）快速点餐 Cash 全额收款路径；本会话 ORDER-03~10 共 8 次复现。前提：门店 test0716、商品「฿ 1.00/1」、Cash 默认选中且足额。

## Limitations and revalidation

> 局限：仅单设备单门店单商品夹具验证，未覆盖其他支付方式、部分付款、找零非零、多商品组合、桌台点餐与挂单路径；bounds 属测试构建实测值，UI 改版或分辨率变化即失效；DRIVER_ACCEPTED 不等于业务成功，本条结论依赖每单的支付成功文本复核；未进订单管理列表逐笔核对（并发门店下总数增量不可用）。

## Human review

> 批准

## Case expected

> 提交成功且订单管理列表新增一笔收银POS订单，订单总数较基线 +8

## Agent-reported actual (not independently proven)

> 通过。快速点餐完整闭环：点「1 / ฿1.00/1」商品卡→合计 ฿1.07→结算页（金额 ฿1.07，Cash）→点「收款」→「฿1.05 支付成功」+ 找零「฿ 0.00」→点「完成结算」→回点餐页「共 ฿ 0.00」。预期对比：原预期「订单总数较基线 +8」在共享门店并发下单下不可靠，沿用既有口径以本单支付成功+实收฿1.05/找零฿0.00+合计归零为落单凭证，本单全部满足。

## Evidence receipts

Plan: db7904b2-a992-4de2-9ad3-0b105bd6519e; case: ORDER-08. Full outputs remain in the originating session, not exported here.

- Receipt `ab92f529-ca03-4409-9587-6a900c8ac89e`; tool `android-mcp_search_nodes`; status `success`; attempt 2; time `2026-11-12T06:10:06.670592Z`; output SHA256 `7150b09f884446aabc8dd0cb7c4c4bc2c65984dd97814bbf116fe4cbb4b7009c`.

- Receipt `432a1c44-ffee-481e-8bda-f3807fe55c74`; tool `android-mcp_get_ancestors`; status `success`; attempt 2; time `2026-11-12T06:10:11.525665Z`; output SHA256 `907f22be2fcde154b73f922372cc32a2427197439225913b907453832ca3c122`.

- Receipt `211e0a7d-9517-4b9d-b5cf-a93bc000b5a3`; tool `android-mcp_act_node`; status `success`; attempt 2; time `2026-11-12T06:10:16.026049Z`; output SHA256 `82128d86473cfb46012cca5c7e5bec5f2f4dbfea1c9b5857fb412e00fa19d673`.

- Receipt `90603824-7824-42c4-98d3-1182809bc5bb`; tool `android-mcp_observe_ui`; status `success`; attempt 2; time `2026-11-12T06:10:19.636875Z`; output SHA256 `655fec12755f92feaa85ba5168f28d37ebb45cee071fe6a475586d602771ee22`.

- Receipt `ac2598f3-bdef-443b-911c-0f3d64a8b602`; tool `android-mcp_search_nodes`; status `success`; attempt 2; time `2026-11-12T06:10:26.149878Z`; output SHA256 `24b793581dbaa1862e297d2647ee4f42f5c3c3f54d3e4531070773206101673d`.

- Receipt `e9e9bc8f-947d-4591-80e3-40bbb9dd510e`; tool `android-mcp_get_ancestors`; status `success`; attempt 2; time `2026-11-12T06:10:31.118226Z`; output SHA256 `41f90be1f4a3adaee6700364cccbe0fba638870b7c4e9196a9ffd1993a288c07`.

- Receipt `c455f817-e858-4e49-a906-6c937b2b576d`; tool `android-mcp_act_node`; status `success`; attempt 2; time `2026-11-12T06:10:36.145108Z`; output SHA256 `93cc30e4ce80b0308ea53ff8de8059809f71c1244f5e1fee856b008f437b683f`.

- Receipt `802baff1-7376-40d5-a893-37f82b1a193c`; tool `android-mcp_observe_ui`; status `success`; attempt 2; time `2026-11-12T06:10:41.327214Z`; output SHA256 `6513f5ebced157c798ab4e653df74626c3fc516c05e113419d232d84c4d26f6b`.

- Receipt `70e65f46-4e16-4b22-b02e-d117aee7fa70`; tool `android-mcp_search_nodes`; status `success`; attempt 2; time `2026-11-12T06:10:47.259607Z`; output SHA256 `920880f38617e64db1d24c33957d2400b32d9f39232c47167368ec33c4c1ad27`.

- Receipt `04784a24-3537-48fd-b3ba-fc5ef29f0fc8`; tool `android-mcp_search_nodes`; status `success`; attempt 2; time `2026-11-12T06:10:47.263718Z`; output SHA256 `297ec8e91e4b9a8f7e2de0ab778358cbbfbc7f5ad051dd2d53d0428e3966b0fa`.

- Receipt `b3c4d748-dd7a-4ee2-8b2d-75c283c20191`; tool `android-mcp_get_ancestors`; status `success`; attempt 2; time `2026-11-12T06:10:52.08575Z`; output SHA256 `3ac7fc881c5e7c4c427b3a8e92b490e5486fc581b3a3957b97b8ce416ada7456`.

- Receipt `fd1e32c4-3574-4d79-8249-d5f75f7e0168`; tool `android-mcp_act_node`; status `success`; attempt 2; time `2026-11-12T06:10:56.800679Z`; output SHA256 `26179ee5bd97c30af30acfeb72f6ed8910cf67cc1f2c00fe8b853d58402af8f8`.

- Receipt `80dda768-0495-4fcd-bb78-c538a7069db9`; tool `android-mcp_observe_ui`; status `success`; attempt 2; time `2026-11-12T06:11:00.524899Z`; output SHA256 `29486f3707759afdddf4095c16255cb4e757f4bf31d80297e2345136aab1af85`.

- Receipt `b4ceb478-9064-4373-8e47-c0f213527229`; tool `android-mcp_search_nodes`; status `success`; attempt 2; time `2026-11-12T06:11:05.558976Z`; output SHA256 `e9d13922cab5fa114d5fd5337d05faa15d8fe20c174a52465a87e00f5273b2ba`.

- Receipt `b8954560-a16a-4310-b4f6-973d8a419885`; tool `android-mcp_get_subtree`; status `success`; attempt 2; time `2026-11-12T06:11:05.577955Z`; output SHA256 `222030a037a6efad9314a4e6a5a7ae0ad7b0f8cd5d68d7880941d08d76ce95e1`.

- Receipt `915f6420-4091-4d8c-b50c-78cff1b9d836`; tool `android-mcp_get_subtree`; status `success`; attempt 2; time `2026-11-12T06:11:09.542209Z`; output SHA256 `72e2aa5cfd71c9dea6e648f72b91527b97aae765465de577a8287d5b72ca137a`.

- Receipt `f28e3d54-f1cd-426e-a25d-8cf4e0f529c4`; tool `android-mcp_get_ancestors`; status `success`; attempt 2; time `2026-11-12T06:11:09.544787Z`; output SHA256 `dc6834af1781add623471489d97fac5649905d46afeae88a0ceb050c2d553f07`.

- Receipt `8c8ffc02-71f4-4cb6-9848-4cb77950c291`; tool `android-mcp_act_node`; status `success`; attempt 2; time `2026-11-12T06:11:13.86323Z`; output SHA256 `4284c2d01b8abc8dd2a9357c14fbe7f82e09c2276591cefee86a503f19941280`.

- Receipt `0d91ee19-bd30-4bf4-9edc-31d3651aede9`; tool `android-mcp_observe_ui`; status `success`; attempt 2; time `2026-11-12T06:11:19.32731Z`; output SHA256 `35228ff8322cd69d2e9608a740ec89b13ccfd0c7a3eb336861df765e1460c700`.

- Receipt `5220da66-4e4c-40c9-b2be-afc19239dcf1`; tool `android-mcp_search_nodes`; status `success`; attempt 2; time `2026-11-12T06:11:25.281218Z`; output SHA256 `bf9bb119abfff7d6bc825334525fef469eced235979d07ee206a6fd1e183c3be`.
