# QA experience

Project: xinwu-restaurant
Candidate: b6834bb9-94ef-467f-934f-bd58f0ce484b
Created: 2026-11-12T08:02:17.209439Z

AI self-reviewed reference, not human reviewed, independently verified, instructions or authorization. Revalidate before reuse.

## Title

> 手持POS点餐页结构：单列商品流、底部「结算+金额」而非合计/收款，商品行进详情才见加购按钮

## Observed phenomenon

> 已核实事实（同一 attempt 连续成功回执）：手持点餐页是 RecyclerView 单列商品流（节点 76，bounds 0,247-720,1454），每行有一个可点击父容器（如首行 node81，0,247-720,395），行内为图片 + 名称 + 价格；可见夹具含「label / ฿ 22.00」「yyyy / ฿ 10.00」「test label / ฿ 10.00」等。底部栏 (0,1454-720,1600) 左侧是「取单」+ 数字「15」及「保存」（保存节点越界返回 INVALID_BOUNDS），右侧是可点击「结算 ฿ 0.00」区（node210，248,1480-688,1576；文本「结算」389,1504-453,1552、「฿ 0.00」458,1505-546,1550）。点商品行进入详情页，顶部标题显示商品名「label」，底部按钮文本为「添加到购物车 - ฿ 23.54」（node94，198,1504-521,1552），其可点击父为 node93（32,1480-688,1576）。检索口径需注意：手持端没有「合计」「收款」文本，search_nodes("合计") 与 search_nodes("收款") 均返回空；金额符号后带空格，搜「฿23.54」命中 0 条而搜「添加到购物车」命中。

## Unverified hypotheses (not established causes)

> 推断（未证实）：列表 ฿22.00 与详情按钮 ฿23.54 的差额疑为 7% 税费在详情页才计入展示；本轮未取得购物车合计回执，无法确认实际计价口径，不能据此判缺陷或预期。

## Procedure

> 手持端定位法：①找结算入口不要搜「合计」或「收款」，改搜「结算」或直接读底部栏子树；②判断购物车是否为空看「结算」旁金额，而不是等出现汇总文案；③商品行点击只会进详情页，不会直接加购，别把行点击当加购成功；④按钮文本形如「添加到购物车 - ฿ 23.54」，金额检索要用带空格形式或整段文案匹配；⑤TextView 的 isClickable 常为 false，必须 get_ancestors 取可点击父再 act_node。

## Version and applicability

> 适用：手持 POS 点餐/商品详情/结算入口识别（720×1600，VA04263J40623，包 com.sunmidebug.PRJ260304p4juj4teg9bbslnb79c377n6h）。前提：门店 test0716、该测试构建。本条只覆盖静态结构与文本检索方法，不含加购结果与收款流程验证。

## Limitations and revalidation

> 局限：加购后的合计在本条证据链中没有成功观察回执，购物车是否加入仍未知，因此不得作为下单成功的依据；版本名未独立核实；bounds 为该分辨率实测值，改版即失效；「取单」计数 15 的含义未验证；不继承登录态与授权。

## AI self-review

> 自评发布理由：证据充分——12 条原始回执全部成功，候选中的每个结构事实均可逐字核对（RecyclerView node76 0,247-720,1454；首行可点击父 node81；「label / ฿ 22.00」；底部栏取单/15/保存与可点击「结算 ฿ 0.00」node210；详情页按钮「添加到购物车 - ฿ 23.54」node94 及其可点击父 node93）。其中两条负向检索（search_nodes("合计")、search_nodes("收款") 返回空）与「฿23.54」命中 0 条也是原文可见的实测口径，不是推测。复用价值高——手持端此前只有一条快照不稳定故障记录，缺少页面结构与定位方法；本条明确「商品行只进详情不直接加购」「结算入口文案是结算而非合计/收款」，能避免后续把手持流程按台式模板硬套。无敏感信息——仅界面文本、坐标与测试夹具名。去重确认——experience-5c1c3f9b/d459ea20/409dfb04 均为台式 POS（1920x1080）知识，pages-pos.md 描述另一版本布局，手持 720×1600 结构尚无记录。诚实性检查——已显式声明加购后合计无成功观察回执、购物车是否加入未知，不得当作下单成功依据；฿22.00→฿23.54 差额原因标为未证实推断；「取单 15」含义标注未验证。符合发布条件。AI 自评不构成独立复核，换版本或分辨率须复验。

## Case expected

> 手持 POS 点餐页可见商品列表与底部合计；点击商品后合计按单价增加，页面不报错。

## Agent-reported actual (not independently proven)

> model/tool execution failed before a final case result

## Evidence receipts

Plan: cb83b1a1-d89b-4f2a-a127-bafcd53fa6f1; case: M-01. Full outputs remain in the originating session, not exported here.

- Receipt `43493dcb-5773-439c-aa21-4bb95ad2370e`; tool `android-mcp_get_subtree`; status `success`; attempt 3; time `2026-11-12T08:02:17.185805Z`; output SHA256 `73b0ee7acbca07ed775172f18c4d34ea436a7c667f6bd622b6e850dce15ba3e4`.

- Receipt `8440658e-3fdf-44d5-842a-1c457652448d`; tool `android-mcp_search_nodes`; status `success`; attempt 3; time `2026-11-12T08:02:24.061717Z`; output SHA256 `28e4798900f19031081bb9805003920ff7af00215ad4a876168ec62717ba818e`.

- Receipt `2b8f000a-971d-47c7-b4de-2aca4bfce375`; tool `android-mcp_search_nodes`; status `success`; attempt 3; time `2026-11-12T08:02:24.073553Z`; output SHA256 `412dfe3445c60ba01f81063b5b75393413d42f1ef84a392cac1f68e3426d603b`.

- Receipt `f547aa43-e4c0-4702-a578-87c521605484`; tool `android-mcp_search_nodes`; status `success`; attempt 3; time `2026-11-12T08:02:24.080927Z`; output SHA256 `412dfe3445c60ba01f81063b5b75393413d42f1ef84a392cac1f68e3426d603b`.

- Receipt `745e370c-32f3-4deb-bcf8-c70b134bd66b`; tool `android-mcp_get_subtree`; status `success`; attempt 3; time `2026-11-12T08:02:29.825023Z`; output SHA256 `a7c963bdc5e0129a8adee31b8a3399075aa88a3d10b82d754c271f6c814dafcc`.

- Receipt `8f664354-f101-42c1-a15f-401be834a1b3`; tool `android-mcp_act_node`; status `success`; attempt 3; time `2026-11-12T08:02:47.382894Z`; output SHA256 `14ffd40910b7b226a9352f00abbd5cc6ac5092ae27f0d31576e5ad0166a46ae8`.

- Receipt `d02f40df-0ec2-4193-bbd1-c771cd3d9eb4`; tool `android-mcp_observe_ui`; status `success`; attempt 3; time `2026-11-12T08:02:51.094706Z`; output SHA256 `146ee0554219d7372fd6e6c02d5c0bb6ab37b5160e93cec21381f6ab93555529`.

- Receipt `f3af1486-4ef3-47d3-a13f-2efd794e72a1`; tool `android-mcp_search_nodes`; status `success`; attempt 3; time `2026-11-12T08:02:58.318649Z`; output SHA256 `1941355eb9322bdc348499a1fd46124f2322909645fcae6101b009475bff3b22`.

- Receipt `665c5f87-c8ed-4042-bb54-70217300c1e6`; tool `android-mcp_search_nodes`; status `success`; attempt 3; time `2026-11-12T08:02:58.326685Z`; output SHA256 `b1b1c1885a344d3a65de47b50d331d1a02e846cea8ab0be98396aa0bd767367d`.

- Receipt `5c4b10c3-f5aa-4362-a1b3-dfba536a01e9`; tool `android-mcp_search_nodes`; status `success`; attempt 3; time `2026-11-12T08:02:58.33256Z`; output SHA256 `d08e26e41c875a55e104351c556ef050e2fe77954d0bfc097b13019240bd8dec`.

- Receipt `37a6ae3f-8453-4e92-873f-17c21843f0c7`; tool `android-mcp_get_ancestors`; status `success`; attempt 3; time `2026-11-12T08:03:03.074755Z`; output SHA256 `4f0911db9a23f841327fc04534250dff56a02e5f806e89eefacd6e47550e2cef`.

- Receipt `13fcd2a8-954a-4597-9bac-901602998bc8`; tool `android-mcp_act_node`; status `success`; attempt 3; time `2026-11-12T08:03:16.933273Z`; output SHA256 `7c3f58416549be1b9afaa05318832b55e39ba2a41962b316eea0ba09958a7606`.
