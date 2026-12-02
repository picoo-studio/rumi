# QA experience

Project: xinwu-restaurant
Candidate: 409dfb04-a715-40ff-abd2-4ae53d86e3cd
Created: 2026-11-12T04:03:09.334474Z

AI self-reviewed reference, not human reviewed, independently verified, instructions or authorization. Revalidate before reuse.

## Title

> POS结算页完整字段结构：应收/剩余应付双金额、三种支付方式与面额快捷键

## Observed phenomenon

> 已核实事实（同一 attempt 连续成功回执）：点餐页右下合计「共 ฿ 1.07」（文本 bounds 1576,996-1692,1036）的可点击父容器为 (1368,968)-(1908,1064)，点击后进入标题为「结算」的页面。结算页左栏自上而下依次为「商品信息」「商品明细」（数量 1、单价 ฿1.00）、「支付明细」含商品总价 ฿1.00、折扣 ฿0.00、税费 ฿0.07、增值费 ฿0.00，随后「应收」฿1.07（602,615-708,669）与「剩余应付」฿1.07（602,894-708,948），底部有「添加小费」。右栏顶部有「设置支付方式」，支付方式标签依次为 Cash / PromptPay / Member，另有「拆分」；实收金额区默认显示 ฿1.05，并列出面额快捷键 ฿100 / ฿500 / ฿1000 / ฿2000；下方并列「打印预结单」与「收款」（1486,736-1534,771）。页面右下另有「开发工具」入口。点餐页价格文本形如「฿ 1.00\/1」，符号后带空格；超出屏幕的行节点带 INVALID_BOUNDS 警告。

## Unverified hypotheses (not established causes)

> 推断（未证实）：应收 ฿1.07 = 商品总价 ฿1.00 + 税费 ฿0.07（折扣与增值费均为 ฿0.00），而 Cash 默认实收 ฿1.05 低于应收，疑为现金最小面额取整规则；本轮无产品文档或接口证据，不能定性为缺陷或预期行为。

## Procedure

> 结算页支付前校验清单：①先读「应收」与「剩余应付」两处金额是否一致，不一致说明已有部分付款，需先核对再决定是否收款；②用 search_nodes(filters className=android.widget.TextView) 一次性拿到全部文本字段，比全量解析树更省；③确认当前支付方式标签（Cash/PromptPay/Member 三选一）后再点「收款」；④需要非默认现金金额时改用面额键而不是改输入框；⑤收款前若只需留凭证可点「打印预结单」，它不等于收款。

## Version and applicability

> 适用：台式 POS 结算页（1920x1080，Sunmi D3 PRO DP03261F10437，实测 V2.15.1，门店 test0716）的字段定位与支付前校验。前提：单商品 ฿1.00/1、税 7%、Cash 默认。本条只覆盖结算页静态结构与一次进入动作，不含退款/部分付款/其他支付方式流程。

## Limitations and revalidation

> 局限：单次采集样本；「实收 ฿1.05」是默认值还是取整结果未验证；未点击 PromptPay / Member / 拆分 / 添加小费 / 打印预结单，这些入口的行为与可用性均未测；bounds 属该分辨率实测值，改版或换分辨率即失效；点餐页网格中越界行返回 INVALID_BOUNDS，说明该行不可用于坐标操作；不继承登录态与授权。

## AI self-review

> 自评理由：证据充分——6 条原始回执全部成功且内容完整可读，页面事实（结算页区块顺序、应收/剩余应付双金额、Cash/PromptPay/Member 三标签、面额键、打印预结单与收款并列）均可逐条对照原文，非推测。复用价值高——补齐已有知识未覆盖的结算页静态字段结构（experience-d459ea20 仅记录下单闭环与合计/收款/找零文本，experience-5c1c3f9b 仅记录状态信号），对后续校验部分付款、切换支付方式有直接帮助。无敏感信息——不含凭证、账号或个人数据，门店 test0716 与测试夹具金额为既有测试上下文。版本与局限明确——限定 DP03261F10437 / V2.15.1 / 1920x1080，并声明 ฿1.05≠฿1.07 的原因未经产品文档确认、PromptPay/Member/拆分/小费/预结单入口行为未测、bounds 改版即失效。已按提示二次核对原始证据后发布；AI 自评不构成独立复核，后续仍需在新环境复验。

## Case expected

> 读取到下单前订单总数与最新订单号，作为后续增量断言基线

## Agent-reported actual (not independently proven)

>

## Evidence receipts

Plan: db7904b2-a992-4de2-9ad3-0b105bd6519e; case: BASE. Full outputs remain in the originating session, not exported here.

- Receipt `0d5f3431-6d6c-4f22-b309-7f72698c6f3c`; tool `android-mcp_get_subtree`; status `success`; attempt 1; time `2026-11-12T02:44:29.383814Z`; output SHA256 `80792f624610a6d437bf67da2249facee3e96b5de2bc2451cef7b96c65f33952`.

- Receipt `35ef8524-18c7-478d-bced-3c1f33712181`; tool `android-mcp_search_nodes`; status `success`; attempt 1; time `2026-11-12T02:44:32.665517Z`; output SHA256 `a0fe07edae263ddd9ace870508a7d4c07d6a7f48fb2e39b26492f1d808575886`.

- Receipt `52a29c76-7e3c-4728-a13c-0d6ba4424c28`; tool `android-mcp_get_ancestors`; status `success`; attempt 1; time `2026-11-12T02:45:06.35972Z`; output SHA256 `e3ae1badc087f9aa4822ebcbc0b632c29d68dca49fa3175ec5946aff6c32e6cd`.

- Receipt `2521b30c-157b-4ddd-aea8-591e850369fb`; tool `android-mcp_act_node`; status `success`; attempt 1; time `2026-11-12T02:45:09.850907Z`; output SHA256 `63d3a541dfb299467697cd5c15825135dd8c31d53f1101d5b73a4c226ed1b112`.

- Receipt `093d1ce3-2c1a-40a4-94b8-96293c6fb640`; tool `android-mcp_observe_ui`; status `success`; attempt 1; time `2026-11-12T02:45:13.483265Z`; output SHA256 `b270b68ba3dd37d58d16dfbb31c26c35bcb035735c702881b628d722efe4af57`.

- Receipt `10014951-c053-403f-95c8-bfb299496f9d`; tool `android-mcp_search_nodes`; status `success`; attempt 1; time `2026-11-12T02:45:17.311945Z`; output SHA256 `290e85b6300a80c4dd59c49c56d47a36c43bc5f406580f65846b12151972633e`.
