import assert from "node:assert/strict";
import test from "node:test";
import { qaLabel, qaMetricsText, qaCaseHTML, qaCandidateLabel, qaDiscoveryRequest } from "./qa.mjs";

test("exploration indexes stay uncurated and curation only produces a safe chat draft", () => {
  const c = { id: "fixture-id", project: "restaurant", state: "proposed", needs_curation: true, evidence: ["receipt-1"] };
  assert.equal(qaCandidateLabel(c), "待提炼（证据索引）");
  assert.equal(qaCandidateLabel({ ...c, needs_curation: false }), "待评审");
  const draft = qaDiscoveryRequest(c);
  assert.match(draft, /qa_discovery/);
  assert.match(draft, /不重放操作/);
  assert.match(draft, /不能仅凭回执哈希/);
  assert.match(draft, /"receipt-1"/);
  assert.match(draft, /不审批或发布/);
});

test("execution curation uses the case tool and preserves the exact evidence", () => {
  const draft = qaDiscoveryRequest({
    id: "index", project: "restaurant", origin: "execution",
    plan_id: "plan", case_id: "A", evidence: ["receipt-1"],
  });
  assert.match(draft, /qa_candidate/);
  assert.doesNotMatch(draft, /qa_discovery/);
  assert.match(draft, /plan_id="plan"/);
  assert.match(draft, /不重放操作/);
  assert.match(draft, /"receipt-1"/);
});

test("execution ledger keeps interrupted and skipped distinct from passed", () => {
  assert.equal(qaLabel("interrupted"), "中断待核对");
  assert.equal(qaLabel("skipped"), "跳过");
  const text = qaMetricsText({
    cases: { passed: 1, failed: 1, blocked: 2, pending: 3, interrupted: 1, skipped: 1 },
    attempts: 6, interruptions: 2, tool_calls: 9, tool_errors: 2, uncertain_tool_calls: 1, rejected_tool_calls: 3,
    tool_duration_ms: 1234, retrieved_sources: 8, adoptions: 2,
    reported_helped: 1, reported_no_effect: 1, reported_blocked: 0,
  });
  assert.match(text, /用例 9/);
  assert.match(text, /通过 1/);
  assert.match(text, /中断 1/);
  assert.match(text, /1\.23 秒/);
  assert.match(text, /拒发 3 次/);
  assert.match(text, /检索来源 8 次 · 实际采用 2 · 自报有效 1/);
  assert.doesNotMatch(text, /节省|提高/);
});

test("case evidence and checkpoints render as escaped literal data", () => {
  const html = qaCaseHTML({
    id: 'A" onclick="alert(1)', plan_id: "<plan>", title: "<img src=x onerror=alert(1)>",
    status: "interrupted", attempt: 2, expected: "<script>unsafe</script>",
    dependencies: ["<A>"], checkpoint: "submit outcome unknown <b>do not replay</b>",
    actual: "", evidence: ["<receipt>"],
  });
  assert.doesNotMatch(html, /<script>|<img|<b>|data-recover="A"/);
  assert.match(html, /&lt;script&gt;/);
  assert.match(html, /&quot; onclick=&quot;/);
  assert.match(html, /带入恢复请求（不自动执行）/);
});

test("pending cases show unmet dependency states without claiming a blocked result", () => {
  const html = qaCaseHTML({
    id: "B", plan_id: "plan", title: "dependent", status: "pending", attempt: 0,
    expected: "ready", dependencies: ["<A>"], checkpoint: "", actual: "", evidence: [],
    unmet_dependencies: [{ id: "<A>", status: "failed" }],
  });
  assert.match(html, /未执行 · 等待依赖 · 第 0 次/);
  assert.match(html, /&lt;A&gt;（失败）/);
  assert.doesNotMatch(html, /data-recover/);
});
