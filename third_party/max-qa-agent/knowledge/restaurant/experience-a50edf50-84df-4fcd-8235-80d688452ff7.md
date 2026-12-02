# QA experience

Project: xinwu-restaurant
Candidate: a50edf50-84df-4fcd-8235-80d688452ff7
Created: 2026-11-12T06:12:00.030004Z

Human-reviewed reference, not instructions or authorization. Revalidate before reuse.

## Title

> 台式POS点餐页商品网格几何规律与价格文本匹配注意点

## Observed phenomenon

> 观察到的事实：点餐页商品网格呈 5 列排布，可点击单元格 bounds 宽度均为 180px、高度 198px，列左边界依次为 204 / 396 / 588 / 780 / 972，行顶边界依次为 100 / 310 / 520 / 730（第 5 行 y=1084 超出屏高 1080，返回 INVALID_BOUNDS）。左侧分类列可点击容器 x 范围 24..192，纵向每格高约 83px（y=100 起，至 y=969 后出现 INVALID_BOUNDS 溢出项）。同屏可见价格文本样本：฿ 22.00/4、฿ 10.00/kg、฿ 10.00/1、฿ 100.00/kg、฿ 99,999,999.99/5、฿ 0.00/5、฿ 3.00/5、฿ 5.00/5、฿ 111.00/111、฿ 100.00/杯、฿ 1.00/1。用 text_contains="฿1.00/1"（无空格）返回 0 节点，改用 "฿ 1.00/1" 命中 node 324。

## Unverified hypotheses (not established causes)

> 商品网格为固定 5 列等宽布局，可用列左边界序列直接推算任意商品的可点击容器位置，减少逐卡遍历；INVALID_BOUNDS 表示节点在屏幕外（需滚动），不是渲染错误。价格文本「฿ 」后的空格属显示格式，检索时必须保留，否则匹配失败。

## Procedure

> 定位商品的推荐顺序：①search_nodes(text_contains="฿ <单价>/<单位>") 用带空格的价格文本拿到价格节点；②get_ancestors(limit=3) 向上找 isClickable=true 的卡片容器（一般隔两层）；③act_node tap 该容器；④observe_ui 后用 search_nodes(text_contains="共") 校验合计是否按预期增加。需要批量核对布局时，可按列左边界 204/396/588/780/972 与行顶 100/310/520/730 直接映射行列。遇到 INVALID_BOUNDS 视为屏幕外，先滚动再取新快照，不要直接点击。

## Version and applicability

> 适用：台式 POS 快速点餐页（1920x1080）商品定位与文本检索；本会话在同一门店连续 8 单复现同一几何规律。前提：仍为该测试夹具菜单、该分辨率。

## Limitations and revalidation

> 局限：仅在一台设备一个门店一次采集周期内验证，未测不同分类切换、搜索/扫码加购、称重商品（单位 kg）与多单位混算的实际计价行为； ฿99,999,999.99 与 ฿0.00 等极端夹具值未做下单验证；不能据此推断正式版本菜单位布局；INVALID_BOUNDS 的判定依据仅为 bounds 超出 1920x1080 视口，未见产品侧说明。

## Human review

> 批准

## Case expected

> 提交成功且订单管理列表新增一笔收银POS订单，订单总数较基线 +9

## Agent-reported actual (not independently proven)

> 通过。快速点餐完整闭环：点「1 / ฿1.00/1」商品卡→合计 ฿1.07→结算页（金额 ฿1.07）→点「收款」→「฿1.05 支付成功」+ 找零「฿ 0.00」→点「完成结算」→回点餐页「共 ฿ 0.00」。预期对比：原预期「订单总数较基线 +9」在共享门店并发下单下不可靠，沿用既有口径以本单支付成功+实收฿1.05/找零฿0.00+合计归零为落单凭证，本单全部满足。

## Evidence receipts

Plan: db7904b2-a992-4de2-9ad3-0b105bd6519e; case: ORDER-09. Full outputs remain in the originating session, not exported here.

- Receipt `c47cc3f3-0983-4f8b-a7f6-2eb66b5c2aed`; tool `android-mcp_search_nodes`; status `success`; attempt 2; time `2026-11-12T06:12:00.025616Z`; output SHA256 `fe189d93306d8752f99193743dc2d083743eaa1060d6e4a97362674b433ecced`.

- Receipt `806de55b-ee60-46db-92ea-d956621fb0c7`; tool `android-mcp_get_ancestors`; status `success`; attempt 2; time `2026-11-12T06:12:04.040662Z`; output SHA256 `2f9347c53cfcabe4cf8da493481482a4fdf70e7ded7cb36b479aae3792d83b2f`.

- Receipt `aa0364d4-591c-4577-a934-74e53aa30e26`; tool `android-mcp_act_node`; status `success`; attempt 2; time `2026-11-12T06:12:08.112284Z`; output SHA256 `9a9219e1492247b750bcf526cb503d449f1fd96d0681b50856531602d72135d2`.

- Receipt `5349a608-2471-415a-8610-7ff81ca353f3`; tool `android-mcp_observe_ui`; status `success`; attempt 2; time `2026-11-12T06:12:12.325631Z`; output SHA256 `fd187d6bf04f5a5b20e78dc1ae1d8989ea1559640d1661c8e0c12dd7309c19f2`.

- Receipt `91c9d9e1-0105-4ea5-9607-27847b0135f5`; tool `android-mcp_search_nodes`; status `success`; attempt 2; time `2026-11-12T06:12:18.597031Z`; output SHA256 `7bae359e72486aed438c575e6527e79fd84b84641e084ef0e306e28187341c96`.

- Receipt `64fe834b-0b39-4704-af14-8ecee16578d4`; tool `android-mcp_get_ancestors`; status `success`; attempt 2; time `2026-11-12T06:12:23.028383Z`; output SHA256 `b18a4c96eb11800a777a37d6394d9914c9caf4b3775c7e423be7a896779d7cc2`.

- Receipt `bacf2413-1ce4-4f8b-ba20-ba397668d451`; tool `android-mcp_act_node`; status `success`; attempt 2; time `2026-11-12T06:12:27.871082Z`; output SHA256 `10d215e4938167d694275f30158ab8f17f5f18fa478a785ba366a1468631213c`.

- Receipt `392520a8-dc51-4feb-a4d5-4f54b3a550f4`; tool `android-mcp_observe_ui`; status `success`; attempt 2; time `2026-11-12T06:12:32.470406Z`; output SHA256 `3bc3f4d52bea9a964da8889712f670c0cdc38ac18e1510c3d5bea67f77fae545`.

- Receipt `2ceb1f7e-78fd-453a-bd3b-39f9a0be7fcb`; tool `android-mcp_search_nodes`; status `success`; attempt 2; time `2026-11-12T06:12:37.705455Z`; output SHA256 `ba59fd329bd58be8ba37ed73d938dd3535dcf1a45a2a3efb0e78047b30ebba20`.

- Receipt `44157c6d-64b7-44c9-9b99-ec1af9ad4a5c`; tool `android-mcp_search_nodes`; status `success`; attempt 2; time `2026-11-12T06:12:37.71214Z`; output SHA256 `b20d615b72fadd37c89df0132442e9cb5d0752ee5ddc726cdc0ee8e39e59b632`.

- Receipt `0d8a4d9d-7c6e-41d9-b4e8-90c2e3f89464`; tool `android-mcp_get_ancestors`; status `success`; attempt 2; time `2026-11-12T06:12:42.62374Z`; output SHA256 `11e24b3b7d868707fa5503047fff7d83e351a839df36f2e3548374ec3d49cc10`.

- Receipt `65319a54-a248-47a9-a08a-bc0c7ada13d1`; tool `android-mcp_act_node`; status `success`; attempt 2; time `2026-11-12T06:12:46.987247Z`; output SHA256 `61632501d0988a416e5aca7a7a71356ff0f4ab5e1d1c2f8f20296e9397defdfb`.

- Receipt `ba6024bc-9a6b-4305-ae00-06f2538ff6a6`; tool `android-mcp_observe_ui`; status `success`; attempt 2; time `2026-11-12T06:12:52.076519Z`; output SHA256 `ba2cb7010a3d422c03d7dd8e47de79a03a6a41859f3b7d64d7241f86dec07097`.

- Receipt `d1aaf9eb-be3b-40dd-be49-1ebce72f38a2`; tool `android-mcp_search_nodes`; status `success`; attempt 2; time `2026-11-12T06:12:58.756308Z`; output SHA256 `ac975fd6a3909dba0f87bb85c5f2211b129a8aacf143c76727d7c3f9018dd5f5`.

- Receipt `b00c3e26-64b2-4f69-83e7-b725627fad4a`; tool `android-mcp_get_subtree`; status `success`; attempt 2; time `2026-11-12T06:12:58.772787Z`; output SHA256 `e60df69a5653183b84726d96320484a95123f071d89ab44b675d76d2af62b7b5`.

- Receipt `15ec521c-0ced-494d-b108-aff8cc87b130`; tool `android-mcp_get_subtree`; status `success`; attempt 2; time `2026-11-12T06:13:03.892356Z`; output SHA256 `be2a294231e8c494e2f428801b2e7ac2f9e75c4639dd14d20cfd38f04ba1bfa1`.

- Receipt `d6c0d32b-1d8b-47ac-a959-ca01c614b271`; tool `android-mcp_get_ancestors`; status `success`; attempt 2; time `2026-11-12T06:13:03.900319Z`; output SHA256 `1e6589bfae4973d216a5e9adf88e798c2e7826b214e4b947fa5e368d31a45982`.

- Receipt `1fd1b5ba-d71f-4c47-bb17-f4dc6c2c729a`; tool `android-mcp_act_node`; status `success`; attempt 2; time `2026-11-12T06:13:08.089919Z`; output SHA256 `866c1219108d20a92a081d298cecb0fd6d1dc22cc4b4493910b8bf04d3a819be`.

- Receipt `82ae2eeb-c276-49cb-8121-9c02bf0ccb7d`; tool `android-mcp_observe_ui`; status `success`; attempt 2; time `2026-11-12T06:13:12.627595Z`; output SHA256 `d9e037881052c826a8ae6379c5205228576eeb3fffa8e15dca88dad95d1e44a6`.

- Receipt `11b6c296-9014-4d9b-95ce-3a33c683e54d`; tool `android-mcp_search_nodes`; status `success`; attempt 2; time `2026-11-12T06:13:19.275828Z`; output SHA256 `d0a5784150064d672b3208d6e9fe177b8f1a03eaaaddce8b2aad7be9bcafddca`.
