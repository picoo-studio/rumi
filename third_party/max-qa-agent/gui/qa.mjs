import { escapeHTML } from "./protocol.mjs";

const labels = {
  pending: "未执行", running: "执行中", passed: "通过", failed: "失败", blocked: "阻塞",
  interrupted: "中断待核对", skipped: "跳过", proposed: "待评审", approved: "已核准",
  rejected: "已驳回", published: "已发布", unknown: "尚无结果",
  helped: "自报有效", no_effect: "自报无影响",
};
export const qaLabel = value => labels[value] ?? value;
export const qaCandidateLabel = c => c.needs_curation && c.state === "proposed" ? "待提炼（证据索引）" : qaLabel(c.state);
export function qaDiscoveryRequest(c) {
  if (c.origin === "execution") {
    return `整理项目 ${c.project} 的用例执行候选 ${c.id}。先复查本会话原始工具消息或报告，不重放操作；不能仅凭回执哈希推断页面事实。确认该用例已结束或中断后，用 qa_candidate 保存核对后的事实、假设、操作路径、适用版本和局限，plan_id=${JSON.stringify(c.plan_id)}，case_id=${JSON.stringify(c.case_id)}，evidence=${JSON.stringify(c.evidence)}。缺少原始证据就如实报告未决，不伪造结果，不审批或发布。`;
  }
  return `整理项目 ${c.project} 的探索候选 ${c.id}。先复查本会话原始工具消息或报告，不重放操作；不能仅凭回执哈希推断页面事实。用 qa_discovery 保存核对后的事实、假设、操作路径、适用版本和局限，candidate_id=${JSON.stringify(c.id)}，project=${JSON.stringify(c.project)}，evidence=${JSON.stringify(c.evidence)}。缺少原始证据就如实报告未决，不伪造结果，不审批或发布。`;
}

export function qaMetricsText(m) {
  return `用例 ${Object.values(m.cases).reduce((a, b) => a + b, 0)} · 通过 ${m.cases.passed ?? 0} · 失败 ${m.cases.failed ?? 0} · 阻塞 ${m.cases.blocked ?? 0} · 中断 ${m.cases.interrupted ?? 0}
尝试 ${m.attempts} · 中断事件 ${m.interruptions} · 实际工具 ${m.tool_calls} 次 / 错误 ${m.tool_errors} / 结果不明 ${m.uncertain_tool_calls} · 参数等拒发 ${m.rejected_tool_calls} 次 · 工具累计 ${(m.tool_duration_ms / 1000).toFixed(2)} 秒
检索来源 ${m.retrieved_sources} 次 · 实际采用 ${m.adoptions} · 自报有效 ${m.reported_helped} / 无影响 ${m.reported_no_effect} / 阻塞 ${m.reported_blocked}`;
}

export function qaCaseHTML(c) {
  const e = escapeHTML;
  const unmet = (c.unmet_dependencies ?? []).map(d => `${d.id}（${qaLabel(d.status)}）`).join("、");
  return `<details class="qa-card" data-case="${e(c.id)}">
    <summary><strong>${e(c.id)} · ${e(c.title)}</strong><span>${e(qaLabel(c.status))}${unmet ? " · 等待依赖" : ""} · 第 ${c.attempt} 次</span></summary>
    <dl><dt>预期</dt><dd>${e(c.expected)}</dd><dt>依赖（须通过）</dt><dd>${e(c.dependencies.join(", ") || "无")}</dd>
    ${unmet ? `<dt>未满足的直接依赖</dt><dd>${e(unmet)}</dd>` : ""}
    <dt>检查点 / 副作用</dt><dd>${e(c.checkpoint || "尚未记录")}</dd><dt>实际 / 阻塞</dt><dd>${e(c.actual || "尚无结果")}</dd>
    <dt>回执</dt><dd>${e(c.evidence.join(", ") || "无")}</dd></dl>
    ${["interrupted", "blocked", "failed"].includes(c.status) ? `<button type="button" class="cancel-session-button" data-recover="${e(c.id)}" data-plan="${e(c.plan_id)}">带入恢复请求（不自动执行）</button>` : ""}
  </details>`;
}

export function createQAPanel({ $, api, report, toast, sessionURL, isBusy, requestRecovery, requestDiscovery }) {
  let data, selectedPlan = "", loading = false, saving = false, candidate, preview;
  let casesSignature = "", candidateSignature = "";
  const send = (path, body) => api(sessionURL(path), {
    method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body),
  });
  function controls() {
    const disabled = isBusy() || saving;
    for (const id of ["qaApprove", "qaReject", "qaPublish", "qaReviewNote", "qaReviewConfirm"]) $(id).disabled = disabled;
    $("qaRefresh").disabled = loading || saving;
    $("qaReviewClose").disabled = saving;
    $("qaReviewDialog").setAttribute("aria-busy", String(saving));
    for (const button of $("qaCandidates").querySelectorAll("button")) button.disabled = saving;
    $("qaReviewStatus").textContent = isBusy() ? "执行中可查看；本轮结束后才能评审或发布。" : "";
  }
  async function refresh() {
    if (!$("qaDialog").open || loading || saving || $("qaReviewDialog").open) return;
    loading = true;
    controls();
    $("qaError").hidden = true;
    try {
      const [state, global] = await Promise.all([
        api(sessionURL(`/qa${selectedPlan ? `?plan=${encodeURIComponent(selectedPlan)}` : ""}`)),
        api("/api/qa/metrics"),
      ]);
      data = state;
      $("qaLocalMetrics").textContent = qaMetricsText(state.metrics);
      $("qaGlobalMetrics").textContent = `${global.sessions} 个会话\n${qaMetricsText(global.metrics)}`;
      const plans = $("qaPlans");
      plans.replaceChildren();
      for (const plan of state.plans) {
        const option = document.createElement("option");
        option.value = plan.id;
        option.textContent = `${plan.title} · ${plan.project}`;
        plans.append(option);
      }
      if (state.plans.some(p => p.id === selectedPlan)) plans.value = selectedPlan;
      selectedPlan = plans.value;
      $("qaEmpty").hidden = state.plans.length > 0;
      const cases = state.cases.map(qaCaseHTML).join("");
      if (cases !== casesSignature) {
        const opened = new Set([...$("qaCases").querySelectorAll("details[open]")].map(d => d.dataset.case));
        $("qaCases").innerHTML = cases;
        for (const details of $("qaCases").querySelectorAll("details")) details.open = opened.has(details.dataset.case);
        casesSignature = cases;
      }
      const candidates = JSON.stringify(state.candidates);
      if (candidates !== candidateSignature) {
        $("qaCandidates").replaceChildren();
        for (const c of state.candidates) {
          const row = document.createElement("div"), name = document.createElement("span"), button = document.createElement("button");
          row.className = "environment-row";
          name.className = "environment-key";
          name.textContent = `${c.title} · ${c.project} · ${c.origin === "exploration" ? "页面/项目探索" : "用例经验"} · ${qaCandidateLabel(c)}${c.reviewer === "ai" ? " · AI 自评" : ""}`;
          button.className = "cancel-session-button";
          button.type = "button";
          button.textContent = "查看 / 评审";
          button.addEventListener("click", report(() => openCandidate(c)));
          row.append(name, button);
          if (c.needs_curation && c.state === "proposed") {
            const curate = document.createElement("button");
            curate.type = "button";
            curate.className = "cancel-session-button";
            curate.textContent = "带入整理请求（不自动执行）";
            curate.addEventListener("click", () => { $("qaDialog").close(); requestDiscovery(c); });
            row.append(curate);
          }
          $("qaCandidates").append(row);
        }
        candidateSignature = candidates;
      }
      $("qaCandidatesEmpty").hidden = state.candidates.length > 0;
      $("qaReceipts").textContent = JSON.stringify({ receipts: state.receipts, sources: state.sources, adoptions: state.uses }, null, 2);
    } catch (error) {
      $("qaError").textContent = error.message;
      $("qaError").hidden = false;
      throw error;
    } finally { loading = false; controls(); }
  }
  async function openCandidate(c) {
    candidate = c;
    preview = await api(sessionURL(`/qa/candidates/${encodeURIComponent(c.id)}/preview`));
    $("qaPreview").textContent = preview.content;
    $("qaReviewTitle").textContent = `${c.title} · ${qaCandidateLabel(c)}`;
    $("qaReviewNote").value = c.review_note || "";
    $("qaReviewNote").required = c.state === "proposed";
    $("qaReviewNote").readOnly = c.state !== "proposed";
    $("qaReviewConfirm").checked = false;
    $("qaReject").hidden = c.state !== "proposed";
    $("qaApprove").hidden = c.state !== "proposed" || c.needs_curation;
    $("qaPublish").hidden = c.state !== "approved" || c.needs_curation;
    $("qaConfirmLabel").textContent = c.state === "approved"
      ? "我已核对以上待发布内容，确认写入本地团队知识库（不会自动提交或推送 Git）。"
      : "我已核对事实、假设、适用版本、局限及原始证据，确认提交此评审决定。";
    $("qaReviewError").hidden = true;
    controls();
    $("qaReviewDialog").showModal();
  }
  async function review(action) {
    if (!candidate || saving || isBusy()) throw new Error("请等待执行结束后操作");
    if (!$("qaReviewConfirm").checked) throw new Error("请先明确勾选确认");
    if (action !== "publish" && !$("qaReviewNote").value.trim()) throw new Error("请填写证据及适用性评审意见");
    saving = true;
    controls();
    try {
      if (action === "publish") {
        await send("/qa/publish", { candidate_id: candidate.id, sha256: preview.sha256, confirmed: true });
        toast("已写入共享知识；未自动提交或推送 Git");
      } else {
        await send("/qa/review", {
          candidate_id: candidate.id, decision: action, note: $("qaReviewNote").value, confirmed: true,
        });
        toast("已保存评审决定；发布仍需另行确认");
      }
      $("qaReviewDialog").close();
    } catch (error) {
      $("qaReviewError").textContent = error.message;
      $("qaReviewError").hidden = false;
      throw error;
    } finally { saving = false; controls(); }
    await refresh();
  }
  $("qaButton").addEventListener("click", report(async () => { $("qaDialog").showModal(); await refresh(); }));
  $("qaClose").addEventListener("click", () => $("qaDialog").close());
  $("qaRefresh").addEventListener("click", report(refresh));
  $("qaPlans").addEventListener("change", report(async () => { selectedPlan = $("qaPlans").value; await refresh(); }));
  $("qaReviewClose").addEventListener("click", () => { if (!saving) $("qaReviewDialog").close(); });
  $("qaReviewDialog").addEventListener("cancel", event => { if (saving) event.preventDefault(); });
  $("qaReviewForm").addEventListener("submit", event => {
    event.preventDefault();
    report(() => review(event.submitter.value))();
  });
  $("qaCases").addEventListener("click", event => {
    const button = event.target.closest("[data-recover]");
    if (!button) return;
    requestRecovery(button.dataset.plan, button.dataset.recover);
    $("qaDialog").close();
  });
  return { refresh, controls };
}
