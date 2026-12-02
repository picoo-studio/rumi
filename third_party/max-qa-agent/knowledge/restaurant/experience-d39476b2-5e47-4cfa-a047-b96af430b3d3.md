# QA experience

Project: xinwu-restaurant
Candidate: d39476b2-5e47-4cfa-a047-b96af430b3d3
Created: 2026-11-16T04:10:18.775088Z

AI self-reviewed reference, not human reviewed, independently verified, instructions or authorization. Revalidate before reuse.

## Title

> qa_result 只能写入 running 用例：pending/blocked 用例需先进入 running 或按状态用 qa_reconcile，误设依赖会把后续用例卡在 pending 无法记结果

Origin: non-case project exploration; no test verdict is implied.

## Observed phenomenon

> Web 叫号屏用例台账中：WEB-01 成功 qa_result(failed) 并生成候选；随后 WEB-02 因依赖 WEB-01(failed) 始终 status=pending、attempt=0，qa_next 返回 next=null。直接调用 qa_result(WEB-02, blocked) 报错“only a running case can receive a result; interrupted cases require reconciliation”，qa_reconcile(WEB-02, blocked) 报“only interrupted, blocked or failed cases can be reconciled”。qa_result 连续 3 次同类错误后被宿主在当前用户请求内隔离。

## Unverified hypotheses (not established causes)

> 假设：(1) qa_result 的“仅 running 可写结果”是设计约束，正确顺序应在同一 running 周期内 checkpoint→result；(2) WEB-02 停在 pending 是因为我把不相关的只读观察用例 WEB-01 设为其前置依赖，WEB-01 失败后门控把 WEB-02 卡在 pending、无法进入 running 记录 blocked。均为推断，未查宿主文档证实。

## Procedure

> 1) 领取用例后保持其在 running 状态时立即写结果，不要跨多轮 UI 操作、尤其不要在退出登录/切账号后才补记；2) 若某用例授权基线需“先以另一账号登录观察”，应建成独立无依赖用例，不要挂在只读观察用例后面，否则前者失败会把后者卡在 pending；3) pending 态既不能 qa_result 也不能 qa_reconcile——遇“blocked 但仍 pending”时先设法让用例进入 running(qa_next)，或在下一轮新用户消息(重置工具隔离)后再处理；4) 结果证据只能用 qa_receipts 返回的真实回执 UUID，不能用页面 ref 或旧计划 ID。

## Version and applicability

> 适用：MAX QA Agent Web 端用例执行，宿主 qa_result/qa_next/qa_reconcile 台账流程。前提：用例存在真实依赖关系、断言步骤涉及“切换账号登录”这类会清空会话的操作。

## Limitations and revalidation

> 仅本会话一次观察；qa.db 状态机实现未取源码核实；不能断定所有场景都禁止对 pending 写结果；WEB-02 的业务阻塞结论（测试账号无登录密码凭据 MID0073001）独立于台账问题，仍成立。

## AI self-review

> 自评：候选核心是 qa 台账状态机行为（pending 态既不能 qa_result 也不能 qa_reconcile、误设依赖把后续用例卡在 pending）。但其 evidence 四项回执均为 playwright UI 操作（保存角色权限、勾选复选框、evaluate 读取、navigate），并未包含 qa_result/qa_next/qa_reconcile 的原始报错消息，无法从所附证据直接证实该状态机现象。属于“原始证据不足以支撑关键断言”，按规则保留待处理，不发布，也不重放或编造。待后续能引用真实 qa_* 错误回执时再补全评审。

## Evidence receipts

Non-case exploration. Check original tool messages/reports in the originating session; raw outputs are not exported here.

- Receipt `b02ebe59-c280-46d2-a6f8-098abe8822b3`; tool `playwright_browser_evaluate`; status `success`; attempt 0; time `2026-11-16T04:07:33.987371Z`; output SHA256 `0a3f68fca94eb5d78b307f8c811b3ba527fa14b1e05132f1ab7cc2ee7bfa677d`.

- Receipt `ca4500de-1b59-463d-8845-e372515902d5`; tool `playwright_browser_evaluate`; status `success`; attempt 0; time `2026-11-16T04:07:29.784198Z`; output SHA256 `3b35d75acc5bad65b0214fa4ed41f6d6147ac096bf934d9a976ce6314a1df481`.

- Receipt `59f65413-d276-4c45-ac3b-b206e722b6ef`; tool `playwright_browser_evaluate`; status `success`; attempt 0; time `2026-11-16T04:07:24.607213Z`; output SHA256 `f79152f2de192c19cf97722a758796e7ab29e5c6ca3fe0236144491fbce79acc`.

- Receipt `a93eda6c-d53e-4e6b-8cd3-e6b6dc1b93bb`; tool `playwright_browser_navigate`; status `success`; attempt 0; time `2026-11-16T04:07:38.562347Z`; output SHA256 `357530aed9c11588277b7f0a4a6dd55dcfc77c3de902680874deb7cc2f0afe76`.
