//! Requirements, plan mapping and acceptance policy.

use std::collections::HashSet;

use super::*;
use crate::ledger;

/// 验收项比对口径：忽略普通与全角空白、全角半角差异、尾部标点。
///
/// 写入（[`apply_acceptance_results`]）与门禁（[`completion_error`]）必须共用这一口径；
/// 两边各写一套时，措辞差一个标点就会出现「写得进但过不了门」——验收项原文一旦
/// 与回报文本不逐字相等，完成就被静默降级成暂停。
pub(crate) fn normalize_check(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        let ch = match ch {
            '\u{3000}' => ' ',
            '。' => '.',
            '，' | '、' => ',',
            '；' => ';',
            '：' => ':',
            other => other,
        };
        let ch = if ('\u{ff01}'..='\u{ff5e}').contains(&ch) {
            char::from_u32(ch as u32 - 0xfee0).unwrap_or(ch)
        } else {
            ch
        };
        if ch.is_whitespace() {
            continue;
        }
        out.push(ch);
    }
    while let Some(last) = out.chars().next_back() {
        if matches!(last, '.' | ',' | ';' | ':') {
            out.pop();
        } else {
            break;
        }
    }
    out
}

pub(super) fn literal_delivery_results(
    rec: &TaskRecord,
    ev: &JobEvent,
) -> Option<Vec<AcceptanceResult>> {
    let strict = !rec.dispatch_id.is_empty();
    if rec.acceptance.is_empty()
        || !rec.acceptance_result.is_empty()
        || rec.acceptance_outdated()
        || keep_verification_repair_context(rec)
        || ev.result.trim().is_empty()
        || if strict {
            !rec.has_current_delivery()
        } else {
            rec.kind != TaskKind::Simple || !rec.steps.is_empty()
        }
    {
        return None;
    }
    let checks = rec
        .acceptance
        .iter()
        .map(|check| literal_delivery_check(check, ev.runner, ev.id, ev.result, strict));
    if strict {
        Some(checks.flatten().collect())
    } else {
        checks.collect()
    }
}

fn literal_delivery_check(
    check: &str,
    runner: &str,
    job_id: &str,
    delivery: &str,
    strict: bool,
) -> Option<AcceptanceResult> {
    let check_body = check.trim();
    let (needle, correct_runner) = if let Some(needle) = check_body
        .strip_prefix("执行器回执中包含字符串「")
        .or_else(|| check_body.strip_prefix("执行器返回实际回执，且回执中包含字符串「"))
    {
        (needle, true)
    } else {
        let (name, needle) = check_body.split_once(" 执行器回执中包含字符串「")?;
        let target = rumi_core::protocol::device_agent_parts(runner);
        let actual = target.as_ref().map_or(runner, |(_, _, name)| name);
        (needle, name.eq_ignore_ascii_case(actual))
    };
    let needle = needle.strip_suffix('」')?;
    if needle.trim().is_empty() || needle.contains(['「', '」']) || !strict && !correct_runner {
        return None;
    }
    let (result, observed) = if !correct_runner {
        ("fail", "执行者与验收项指定的执行者不一致，不能核对")
    } else if delivery.contains(needle) {
        ("pass", "包含")
    } else {
        ("fail", "未包含")
    };
    Some(AcceptanceResult {
        text: check.to_string(),
        result: result.into(),
        evidence: format!("Hub 核对执行回执 {job_id}（{runner}）：{observed}字符串 {needle:?}。"),
        step: 0,
    })
}

fn reconcile_literal_checks(rec: &TaskRecord, results: &mut [AcceptanceResult]) {
    for check in &rec.acceptance {
        let Some(mut observed) = literal_delivery_check(
            check,
            &rec.runner,
            &rec.delivery_job,
            &rec.delivery_result,
            true,
        ) else {
            continue;
        };
        if let Some(result) = results.iter_mut().find(|result| result.text == *check) {
            observed.step = result.step;
            *result = observed;
        }
    }
}

pub(super) fn fill_delivery_checks(
    rec: &TaskRecord,
    results: &mut Vec<AcceptanceResult>,
) -> Vec<String> {
    if rec.acceptance_outdated() || !rec.has_current_delivery() {
        return Vec::new();
    }
    let mut checked = Vec::new();
    for check in &rec.acceptance {
        let normalized = normalize_check(check);
        let existing = results
            .iter_mut()
            .find(|result| normalize_check(&result.text) == normalized);
        if existing
            .as_ref()
            .is_some_and(|result| result.result != "unverified")
        {
            continue;
        }
        let Some(evidence) =
            rumi_core::protocol::delivery_check_evidence(check, &rec.delivery_result)
        else {
            continue;
        };
        let result = AcceptanceResult {
            text: check.clone(),
            result: "pass".into(),
            evidence: format!("Hub 核对执行回执 {}：{evidence}", rec.delivery_job),
            step: existing.as_ref().map_or(0, |result| result.step),
        };
        if let Some(existing) = existing {
            *existing = result;
        } else {
            results.push(result);
        }
        checked.push(check.clone());
    }
    checked
}

pub(crate) fn validate_observable_checks(checks: &[String]) -> Result<(), String> {
    let mut seen = std::collections::HashSet::new();
    for (index, check) in checks.iter().enumerate() {
        let normalized = normalize_check(check);
        let text = normalized.trim_matches([
            '.', ',', ';', ':', '!', '?', '"', '\'', '「', '」', '“', '”',
        ]);
        if matches!(
            text.to_ascii_lowercase().as_str(),
            "" | "完成"
                | "已完成"
                | "任务已完成"
                | "符合要求"
                | "满足要求"
                | "按要求完成"
                | "文件已生成"
                | "产物已生成"
                | "验收通过"
                | "通过"
                | "done"
                | "completed"
        ) {
            return Err(format!(
                "第 {} 条 acceptance「{}」不是可观察判据；请写明核对对象和可见的通过条件",
                index + 1,
                check
            ));
        }
        if !seen.insert(normalized) {
            return Err(format!("第 {} 条 acceptance「{}」重复", index + 1, check));
        }
    }
    Ok(())
}

pub(crate) fn validate_dispatch_spec(
    spec: &rumi_core::protocol::TaskDispatchSpec,
) -> Result<(), String> {
    if spec.executor.is_some() {
        return Err(RETIRED_ADAPTER.into());
    }
    let fields = [
        ("input.reference", &spec.input.reference),
        ("input.version", &spec.input.version),
        ("output.reference", &spec.output.reference),
        ("output.subject", &spec.output.subject),
    ];
    for (field, value) in fields {
        if value.chars().any(char::is_control)
            || matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "" | "-" | "?" | "待定" | "未知" | "同上" | "最新" | "latest" | "tbd" | "n/a"
            )
            || (field == "input.version" && value.trim().eq_ignore_ascii_case("head"))
        {
            return Err(format!(
                "create 的 dispatch.{field} 缺少明确坐标或版本：本次未建卡"
            ));
        }
    }
    super::ledger_targets(&spec.output.reference)?;
    Ok(())
}

/// 前瞻完成判据：只按当前证据判「能否结案」，不看快照是否已 Done。
/// 补验/重开（save_verification）与步骤核对判的是新证据而非旧结案，用这一份。
pub(crate) fn completion_gate_error(rec: &TaskRecord) -> Option<&'static str> {
    if rec.status == TaskStatus::NotExecuted {
        return Some("前置条件不成立，原操作未执行，不计为验收通过");
    }
    if !rec.pending.is_empty() || ledger::control::pending_confirmation(rec).is_some() {
        return Some("任务仍有待执行内容或待决问题，不能标记完成");
    }
    // 提出人人工确认结案：交付已收到即可收口，不再要求逐项证据或补验。
    if rec.owner_closed && (rec.dispatch_id.is_empty() || rec.has_current_delivery()) {
        return None;
    }
    if !rec.dispatch_id.is_empty() && !rec.has_current_delivery() {
        return Some("缺少当前派单批次的有效回执，不能标记完成");
    }
    // 建卡时就没有验收项的派单：有效回执本身即收口依据。未结案卡的过期结论由
    // completion_evidence 折成未核验；补验回环靠「退回时结论必不通过」的不变量挡住，
    // 这里不再独立读 acceptance_stale / verification_repair_* 标记。
    acceptance_error(&rec.acceptance, &rec.completion_evidence())
}

/// 单一完成判据（权威读侧）：已结案（Done）卡以快照状态为权威——残留的
/// acceptance_stale / verification_repair_* 标记与旧协议缺项不 retroactively 推翻
/// 已成立的结案；其余状态走前瞻判据。全账本只有这一处决定「卡是否完成」。
pub fn completion_error(rec: &TaskRecord) -> Option<&'static str> {
    if rec.status == TaskStatus::Done {
        return None;
    }
    completion_gate_error(rec)
}

/// 机器完成定论：对「目标是否达成」给出明确结论（完成／未完成＋原因），
/// 未完成时附终止条件。复用单一完成判据 [`completion_error`]，不另立标准。
///
/// `terminal` 表示自动流程已终止（不再自动补验／续跑）：升级编排（补验熔断）、
/// 未执行、用户停止都属于此类——机器据此给出定论，而不是让卡无限 blocked 循环。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionVerdict {
    pub complete: bool,
    pub reason: String,
    pub terminal: bool,
    pub termination: Option<String>,
}

impl CompletionVerdict {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "complete": self.complete,
            "reason": self.reason,
            "terminal": self.terminal,
            "termination": self.termination,
        })
    }
}

/// 计算完成定论。只读，不改快照。
pub(crate) fn completion_verdict(rec: &TaskRecord) -> CompletionVerdict {
    if completion_error(rec).is_none() {
        let reason = if rec.owner_closed {
            "提出人人工确认结案，完成判据满足"
        } else if rec.status == TaskStatus::Done {
            "任务已结案，完成判据满足"
        } else {
            "完成判据满足，可结案"
        };
        return CompletionVerdict {
            complete: true,
            reason: reason.into(),
            terminal: true,
            termination: None,
        };
    }
    let reason = rec.verification_gap_summary();
    let (terminal, termination) = if rec.needs_orchestrator {
        (
            true,
            format!(
                "自动补验已熔断（连续补验失败达上限 {VERIFY_ESCALATE_THRESHOLD} 次或补验超时），\
                 不再自动续跑；需人工 start/reassign 重启，或新建任务"
            ),
        )
    } else if rec.status == TaskStatus::NotExecuted {
        (
            true,
            "原操作未执行，任务已结束；前置条件变化后请新建任务（不支持 start/续跑）".into(),
        )
    } else if rec.status == TaskStatus::Cancelled {
        (
            true,
            "用户已停止，不再自动续跑；可用 start 显式重启".into(),
        )
    } else if rec.awaiting_receipt_review() {
        (
            false,
            "等待回执补验（rumi_task verify）；补验超时将自动熔断并升级编排席".into(),
        )
    } else if crate::ledger::control::pending_confirmation(rec).is_some() {
        (
            false,
            "等待提出人回答待决问题；回答后自动续跑或结案".into(),
        )
    } else if keep_verification_repair_context(rec) {
        let left = VERIFY_ESCALATE_THRESHOLD.saturating_sub(rec.verification_repair_failures);
        (
            false,
            format!("等待执行器补验；剩余 {left} 次自动补验机会后熔断升级"),
        )
    } else if rec.status == TaskStatus::Failed {
        (
            false,
            "执行失败，可 start 重启；前置条件不成立时请新建任务".into(),
        )
    } else if rec.dependency_blocked {
        (
            false,
            "前置任务终态失败，本卡停止等待；需重新指派或新建任务解除依赖".into(),
        )
    } else {
        (
            false,
            "任务尚未结案：续跑并逐条回报验收证据后用 verify 结案".into(),
        )
    };
    CompletionVerdict {
        complete: false,
        reason,
        terminal,
        termination: Some(termination),
    }
}

/// 验收结果枚举（只读筛选口径）：none=无验收项 / passed=逐条通过 /
/// failed=有明确失败项 / unverified=有验收项但未全部通过（缺项／未核验／过期）。
pub(crate) fn acceptance_label(rec: &TaskRecord) -> &'static str {
    if rec
        .acceptance
        .iter()
        .all(|check| normalize_check(check).is_empty())
    {
        return "none";
    }
    let evidence = rec.completion_evidence();
    if evidence.iter().any(|result| result.result == "fail") {
        return "failed";
    }
    if acceptance_error(&rec.acceptance, &evidence).is_none() {
        return "passed";
    }
    "unverified"
}

pub(super) fn acceptance_error(
    checks: &[String],
    results: &[AcceptanceResult],
) -> Option<&'static str> {
    let checks: Vec<String> = checks
        .iter()
        .map(|check| normalize_check(check))
        .filter(|check| !check.is_empty())
        .collect();
    if checks.is_empty() {
        return None;
    }
    for check in &checks {
        if let Some(error) = acceptance_item_error(check, results) {
            return Some(error);
        }
    }
    if results
        .iter()
        .any(|result| !checks.contains(&normalize_check(&result.text)))
    {
        return Some("验收回报包含未约定依据，不能标记完成");
    }
    None
}

fn acceptance_item_error(check: &str, results: &[AcceptanceResult]) -> Option<&'static str> {
    let mut hits = results
        .iter()
        .filter(|result| normalize_check(&result.text) == check);
    let Some(result) = hits.next() else {
        return Some(VERIFY_MISSING_REASON);
    };
    if hits.next().is_some() {
        return Some("验收依据重复回报，不能标记完成");
    }
    if result.result != "pass" || result.evidence.trim().is_empty() {
        return Some("验收依据未通过或缺少证据，不能标记完成");
    }
    None
}

pub(super) fn verification_repair_note(rec: &TaskRecord, reason: &str) -> String {
    if rec.awaiting_receipt_review() {
        return format!(
            "{}\n{}",
            rec.verification_gap_summary(),
            rec.receipt_review_notice()
        );
    }
    let instruction =
        crate::prompts::review::verification_repair_instruction(rec.dispatch_id.is_empty());
    crate::prompts::review::verification_repair_note(
        reason,
        instruction,
        &verification_missing_payload(rec, reason),
    )
}

pub(super) fn verification_escalation_note(rec: &TaskRecord, reason: &str) -> String {
    crate::prompts::review::verification_escalation_note(
        reason,
        &verification_missing_payload(rec, reason),
    )
}

pub(crate) fn keep_verification_repair_context(rec: &TaskRecord) -> bool {
    rec.verification_repair_attempted || rec.verification_repair_failures > 0
}

pub(crate) fn reset_verification_repair(rec: &mut TaskRecord) {
    rec.verification_repair_attempted = false;
    rec.verification_repair_job.clear();
    rec.verification_rejected_ms = 0;
    rec.verification_rejected_checks.clear();
    rec.verification_repair_failures = 0;
    rec.needs_orchestrator = false;
}

pub(super) fn seed_acceptance_draft(rec: &mut TaskRecord) {
    if rec.acceptance.is_empty() {
        return;
    }
    rec.acceptance_result =
        rumi_core::protocol::acceptance_checks(&rec.acceptance, &rec.acceptance_result);
}

pub(super) fn mark_verification_return(rec: &mut TaskRecord, job_id: &str) {
    rec.verification_repair_attempted = true;
    rec.verification_repair_job = job_id.to_string();
    rec.verification_rejected_ms = next_event_ts();
    rec.verification_repair_failures = rec.verification_repair_failures.saturating_add(1);
    rec.verification_rejected_checks = rec
        .acceptance
        .iter()
        .filter(|check| {
            (!rec.dispatch_id.is_empty() && !rec.has_current_delivery())
                || rec.acceptance_outdated()
                || acceptance_item_error(&normalize_check(check), &rec.acceptance_result).is_some()
        })
        .cloned()
        .collect();
}

fn verification_missing_payload(rec: &TaskRecord, reason: &str) -> String {
    let payload = serde_json::json!({
        "type": "verify_missing",
        "reason": reason,
        "return_ref": rec.verification_return(),
    });
    format!("验收缺口(JSON)：{}", payload)
}

/// 任务目标的硬上限：种子每次都追加，不加闸会自己吃光任务线的上下文预算。
pub const GOAL_MAX_BYTES: usize = 16 * ledger::context::BYTES_PER_KB as usize;

fn has_requirement(rec: &TaskRecord, text: &str) -> bool {
    rec.requirement_updates
        .iter()
        .any(|existing| existing.text.split_whitespace().eq(text.split_whitespace()))
}

/// 建卡尺寸门禁的判据（口径见 R-任务卡）：只回警告，不拒绝。
///
/// 目标字数这条不是常量：默认值只有这一份，运行期可由 `llm.json` 的
/// `card_goal_max_chars` 覆盖（0 ＝ 关闭该条检查），`scripts/task-audit.py` 也取这个默认。
pub const DEFAULT_CARD_GOAL_MAX_CHARS: usize = 4000;
pub const CARD_ACCEPTANCE_MAX: usize = 5;
pub const CARD_STEPS_MAX: usize = 6;

/// 读 `data/llm.json` 里的 `card_goal_max_chars`：文件缺失、格式错、类型不对一律回落默认值。
/// 建卡时才读，改完配置对下一张卡生效，不用重启。
pub fn card_goal_max_chars(data: &Path) -> usize {
    // 优先 rumi.config.json 的 runtime 节，其次 llm.json 的同名字段，最后内置默认。
    if let Some(chars) =
        crate::config::runtime(data).and_then(|runtime| runtime.card_goal_max_chars)
    {
        return usize::try_from(chars).unwrap_or(usize::MAX);
    }
    let Ok(bytes) = std::fs::read(data.join("llm.json")) else {
        return DEFAULT_CARD_GOAL_MAX_CHARS;
    };
    // 整份配置读得通就用配置里的值（网关也读这份，口径一致）；读不通再宽松取这一个字段。
    if let Ok(config) = serde_json::from_slice::<crate::agent::model_gateway::ChatConfig>(&bytes) {
        return config.card_goal_max_chars();
    }
    match serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()
        .and_then(|config| {
            config
                .get("card_goal_max_chars")
                .and_then(serde_json::Value::as_u64)
        }) {
        Some(chars) => usize::try_from(chars).unwrap_or(usize::MAX),
        None => DEFAULT_CARD_GOAL_MAX_CHARS,
    }
}

/// 标题里的并列动宾段数：按「并」「和」「＋」切开后，还剩内容的段数。
fn parallel_clauses(title: &str) -> usize {
    title
        .trim()
        .lines()
        .next()
        .unwrap_or_default()
        .split(['并', '和', '＋', '+'])
        .map(str::trim)
        .filter(|part| part.chars().count() >= 2)
        .count()
}

/// 建卡尺寸检查：命中任一条就回一行「建议拆：{超了哪条}」，全都合格返回 None。
///
/// 四条都是机械判定，不估工作量：误报只多一行提示，漏报才会让卡越滚越大。
pub fn split_suggestion(
    title: &str,
    goal: &str,
    acceptance: usize,
    steps: usize,
    goal_max_chars: usize,
) -> Option<String> {
    let mut hits: Vec<String> = Vec::new();
    let goal_chars = goal.trim().chars().count();
    // 0 ＝ 关闭这条检查，不能落成「任何字数都超」。
    if goal_max_chars > 0 && goal_chars > goal_max_chars {
        hits.push(format!("目标 {goal_chars} 字 >{goal_max_chars}"));
    }
    if acceptance == 0 {
        hits.push("验收 0 项，请补门禁".to_string());
    } else if acceptance > CARD_ACCEPTANCE_MAX {
        hits.push(format!("验收 {acceptance} 项 >{CARD_ACCEPTANCE_MAX}"));
    }
    if steps > CARD_STEPS_MAX {
        hits.push(format!("步骤 {steps} 项 >{CARD_STEPS_MAX}"));
    }
    let clauses = parallel_clauses(title);
    if clauses >= 2 {
        hits.push(format!("标题含 {clauses} 个并列动宾"));
    }
    if hits.is_empty() {
        return None;
    }
    Some(format!("建议拆：{}", hits.join("；")))
}

/// 建卡回执用的尺寸提醒：读刚落盘的记录算一遍，命中就回一行。
pub fn create_split_warning(data: &Path, task_id: &str) -> Option<String> {
    let rec = load(data, task_id)?;
    let title = rec.title.trim();
    let title = if title.is_empty() {
        rec.goal.trim()
    } else {
        title
    };
    split_suggestion(
        title,
        &rec.goal,
        rec.acceptance.len(),
        display_steps(&rec).len(),
        card_goal_max_chars(data),
    )
}

pub fn merge_requirement(
    data: &Path,
    task_id: &str,
    update: RequirementUpdate,
) -> Result<TaskRecord, String> {
    let mut rec = load(data, task_id).ok_or("续派任务记录不存在")?;
    if rec.deleted || matches!(rec.status, TaskStatus::Cancelled | TaskStatus::NotExecuted) {
        return Err("不能续派已删除或停止的任务".into());
    }
    if rec.awaiting_receipt_review() {
        return Err(rec.receipt_review_notice());
    }
    if update.text.trim().is_empty() {
        return Err("续派新增要求不能为空".into());
    }
    if has_requirement(&rec, &update.text) {
        return Ok(rec);
    }
    if rec.original_request.is_empty() {
        rec.original_request = rec.goal.clone();
    }
    if !rec.goal.contains(&rec.original_request) {
        rec.goal = format!("{}\n\n{}", rec.original_request, rec.goal);
    }
    let addition = format!("\n\n新增要求（来源 {}）：\n{}", update.source, update.text);
    if rec.goal.len() + addition.len() > GOAL_MAX_BYTES {
        return Err(format!(
            "任务目标已达上限（{}KB），未追加：请另开任务",
            GOAL_MAX_BYTES / ledger::context::BYTES_PER_KB as usize
        ));
    }
    rec.goal.push_str(&addition);
    if !update.acceptance.trim().is_empty() && !rec.acceptance.contains(&update.acceptance) {
        rec.acceptance.push(update.acceptance.clone());
    }
    // 旧结论不清空：清空会把已结案任务打回 planned 并逼它重跑验收，只标 stale。
    if !rec.acceptance_result.is_empty() {
        rec.acceptance_stale = true;
    }
    reset_verification_repair(&mut rec);
    rec.priority = rec.priority.max(infer_priority(&update.text));
    if rec.status == TaskStatus::Done {
        rec.status = TaskStatus::Planned;
    }
    rec.requirement_updates.push(update);
    rec.updated_ms = rumi_core::protocol::now_ms();
    save(data, &rec).map_err(|error| format!("续派要求保存失败：{error}"))?;
    Ok(rec)
}

/// 执行途中收到的补充（线索、证据、口径）：只追加需求更新，不动 goal、不动验收。
/// 与 `merge_requirement` 分工：改目标的走那条，纯补充走这条。
/// 之所以要落卡：执行端只在 job 存活期间接追问，卡片一结一轮就暂停，
/// 下一轮的模型只看得到卡，看不到上一轮 job 里的追问。
pub fn record_requirement(
    data: &Path,
    task_id: &str,
    update: RequirementUpdate,
) -> Result<TaskRecord, String> {
    let mut rec = load(data, task_id).ok_or("任务记录不存在")?;
    if rec.deleted || rec.status == TaskStatus::Cancelled {
        return Err("不能向已删除或停止的任务追加补充".into());
    }
    if update.text.trim().is_empty() {
        return Err("补充内容不能为空".into());
    }
    if has_requirement(&rec, &update.text) {
        return Ok(rec);
    }
    if !rec.acceptance_result.is_empty() {
        rec.acceptance_stale = true;
    }
    rec.requirement_updates.push(update);
    rec.updated_ms = rumi_core::protocol::now_ms();
    save(data, &rec).map_err(|error| format!("补充保存失败：{error}"))?;
    Ok(rec)
}

/// plan 压栈时的「塞种子」入口：在续派基础上拒掉不该被改写意图的状态。
/// 直接续跑（resume）不走这里，否则失败的任务就无法续跑了。
pub fn seed_requirement(
    data: &Path,
    task_id: &str,
    update: RequirementUpdate,
) -> Result<TaskRecord, String> {
    let rec = load(data, task_id).ok_or("目标任务记录不存在")?;
    if rec.is_blocked() {
        return Err("任务在等回答，塞种子会盖掉待确认问题".into());
    }
    if rec.status == TaskStatus::Failed {
        return Err("任务已失败，先看失败原因再另开任务".into());
    }
    merge_requirement(data, task_id, update)
}

/// 轻量相似判断：ASCII 单词按整词、其余（中文等）按单字作为比较单元；
/// 判不准时返回 false（宁可多开任务）。
pub fn similar_request(left: &str, right: &str) -> bool {
    let normalize = |text: &str| {
        let mut units: Vec<String> = Vec::new();
        let mut word = String::new();
        for ch in text.chars().flat_map(char::to_lowercase) {
            if ch.is_ascii_alphanumeric() {
                word.push(ch);
                continue;
            }
            if !word.is_empty() {
                units.push(std::mem::take(&mut word));
            }
            if ch.is_alphanumeric() {
                units.push(ch.to_string());
            }
        }
        if !word.is_empty() {
            units.push(word);
        }
        units
    };
    let left = normalize(left);
    let right = normalize(right);
    if left.is_empty() || right.is_empty() {
        return false;
    }
    if left == right {
        return true;
    }
    let (short, long) = if left.len() <= right.len() {
        (&left, &right)
    } else {
        (&right, &left)
    };
    if short.len() >= 3
        && long
            .windows(short.len())
            .any(|part| part == short.as_slice())
    {
        return true;
    }

    let longest = left.len().max(right.len());
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    for (i, a) in left.iter().enumerate() {
        let mut current = Vec::with_capacity(right.len() + 1);
        current.push(i + 1);
        for (j, b) in right.iter().enumerate() {
            current.push(
                (previous[j + 1] + 1)
                    .min(current[j] + 1)
                    .min(previous[j] + usize::from(a != b)),
            );
        }
        previous = current;
    }
    if previous[right.len()] * 4 <= longest {
        return true;
    }

    let (shorter, longer) = if left.len() <= right.len() {
        (&left, &right)
    } else {
        (&right, &left)
    };
    if shorter.len() < 3 {
        return false;
    }
    let mut covered = vec![false; shorter.len()];
    for (index, pair) in shorter.windows(2).enumerate() {
        if longer.windows(2).any(|other| other == pair) {
            covered[index] = true;
            covered[index + 1] = true;
        }
    }
    let shared = covered.into_iter().filter(|covered| *covered).count();
    shared >= 3 && shared * 3 >= shorter.len()
}

/// 双字覆盖率：plan 的步骤标题里有多少相邻字对在候选任务的步骤标题里出现过。
/// 用量：只有覆盖率 ≥ [`STEP_OVERLAP_THRESHOLD`] 才算「同一批工作」。
pub const STEP_OVERLAP_THRESHOLD: f64 = 0.5;

fn double_chars(text: &str) -> Vec<(char, char)> {
    let chars: Vec<char> = text.chars().filter(|c| !c.is_whitespace()).collect();
    chars.windows(2).map(|pair| (pair[0], pair[1])).collect()
}

pub fn step_overlap(plan_titles: &[String], steps: &[TaskStep]) -> f64 {
    let left: Vec<(char, char)> = plan_titles
        .iter()
        .flat_map(|title| double_chars(title))
        .collect();
    if left.is_empty() {
        return 0.0;
    }
    let right: std::collections::HashSet<(char, char)> = steps
        .iter()
        .flat_map(|step| double_chars(&step.title))
        .collect();
    if right.is_empty() {
        return 0.0;
    }
    let hit = left.iter().filter(|pair| right.contains(pair)).count();
    hit as f64 / left.len() as f64
}

fn step_status(s: TodoStatus) -> StepStatus {
    match s {
        TodoStatus::Pending => StepStatus::Pending,
        TodoStatus::InProgress => StepStatus::Running,
        TodoStatus::Completed => StepStatus::Done,
        TodoStatus::Failed => StepStatus::Failed,
        TodoStatus::Skipped => StepStatus::Skipped,
    }
}

fn settle_previous_running_steps(steps: &mut [TaskStep], now: u64) {
    let Some(keep_n) = steps
        .iter()
        .filter(|step| step.status == StepStatus::Running)
        .map(|step| step.n)
        .max()
    else {
        return;
    };
    let keep_started = steps
        .iter()
        .find(|step| step.n == keep_n)
        .map_or(0, |step| step.started_ms);
    let close_ts = if keep_started > 0 { keep_started } else { now };
    for step in steps {
        if step.status != StepStatus::Running || step.n == keep_n {
            continue;
        }
        step.status = StepStatus::Done;
        if step.started_ms == 0 {
            step.started_ms = close_ts;
        }
        if step.ended_ms == 0 {
            step.ended_ms = close_ts.max(step.started_ms);
        }
    }
}

/// 执行端计划快照 → steps/cursor（单向）。按序号 n（缺省按位置）对齐旧步骤：
/// 保留起止时间；已 done 的步骤若新 plan 标 pending 或缺失，保留 done（除非 redo）。
/// 返回 (steps, cursor, 被保留的序号)。
pub fn steps_from_plan(
    old: &[TaskStep],
    items: &[Todo],
    job_id: &str,
    agent: &str,
    now: u64,
) -> (Vec<TaskStep>, u32, Vec<u32>) {
    let mut kept = Vec::new();
    let mut steps: Vec<TaskStep> = items
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let n = item.n.unwrap_or(i as u32 + 1);
            let prev = old
                .iter()
                .find(|s| s.n == n)
                .or_else(|| old.iter().find(|s| s.title == item.title));
            let mut status = step_status(item.status);
            if status == StepStatus::Done
                && item.summary.trim().is_empty()
                && prev.is_none_or(|step| step.summary.trim().is_empty())
            {
                status = StepStatus::Pending;
            }
            if !item.redo
                && status == StepStatus::Pending
                && prev.is_some_and(|p| p.status == StepStatus::Done)
            {
                status = StepStatus::Done;
                kept.push(n);
            }
            let started_ms = prev.map_or(0, |s| s.started_ms);
            let started_ms = if started_ms == 0 && status != StepStatus::Pending {
                now
            } else {
                started_ms
            };
            let ended_ms = match (status, prev.map_or(0, |s| s.ended_ms)) {
                (StepStatus::Done | StepStatus::Failed | StepStatus::Skipped, 0) => now,
                (StepStatus::Done | StepStatus::Failed | StepStatus::Skipped, t) => t,
                _ => 0,
            };
            let keep_prev = status == StepStatus::Done && kept.last() == Some(&n);
            TaskStep {
                n,
                title: item.title.clone(),
                status,
                agent: if !item.agent.is_empty() {
                    item.agent.clone()
                } else if keep_prev {
                    prev.map_or(agent.to_string(), |p| p.agent.clone())
                } else {
                    agent.to_string()
                },
                started_ms,
                ended_ms,
                summary: {
                    let mut summary = prev.map(|s| s.summary.clone()).unwrap_or_default();
                    if !item.summary.is_empty() && !summary.lines().any(|line| line == item.summary)
                    {
                        if !summary.is_empty() {
                            summary.push('\n');
                        }
                        summary.push_str(&item.summary);
                    }
                    summary
                },
                job_id: if keep_prev {
                    prev.map_or(job_id.to_string(), |p| p.job_id.clone())
                } else {
                    job_id.to_string()
                },
                confirmations: prev
                    .filter(|s| s.n == n)
                    .map(|s| s.confirmations.clone())
                    .unwrap_or_default(),
            }
        })
        .collect();
    for prev in old {
        if (prev.status == StepStatus::Done || !prev.confirmations.is_empty())
            && !steps.iter().any(|s| s.n == prev.n)
        {
            steps.push(prev.clone());
            if prev.status == StepStatus::Done {
                kept.push(prev.n);
            }
        }
    }
    settle_previous_running_steps(&mut steps, now);
    ledger::step_summary::normalize_steps(&mut steps);
    steps.sort_by_key(|s| s.n);
    let cursor = steps
        .iter()
        .find(|s| {
            s.status != StepStatus::Done
                && s.status != StepStatus::Skipped
                && items
                    .iter()
                    .enumerate()
                    .any(|(i, item)| item.n.unwrap_or(i as u32 + 1) == s.n)
        })
        .map_or(0, |s| s.n);
    (steps, cursor, kept)
}

pub(crate) fn validate_plan_items(items: &[Todo]) -> Result<(), String> {
    if items.len() > 32 {
        return Err("任务计划最多 32 步".into());
    }
    let mut ids = HashSet::new();
    let mut numbers = HashSet::new();
    let mut running = None;
    for (index, item) in items.iter().enumerate() {
        let step = index + 1;
        if item.id.trim().is_empty()
            || item.id.len() > 80
            || !ids.insert(&item.id)
            || item.title.trim().is_empty()
            || item.title.chars().count() > 240
        {
            return Err(format!(
                "第 {step} 步的 ID 须唯一且不超过 80 字节，标题须为 1–240 字"
            ));
        }
        if item.n.is_some_and(|n| n == 0 || !numbers.insert(n)) {
            return Err(format!("第 {step} 步的序号须为正数且唯一"));
        }
        if item.summary.chars().count() > 400 {
            return Err(format!("第 {step} 步的摘要不能超过 400 字"));
        }
        if item.status == TodoStatus::InProgress {
            if let Some(previous) = running {
                return Err(format!("第 {previous}、{step} 步不能同时进行"));
            }
            running = Some(step);
        }
    }
    Ok(())
}

pub fn validate_plan_results(
    data: &Path,
    job_id: &str,
    items: Option<&[Todo]>,
    meta: Option<&rumi_core::protocol::PlanMeta>,
) -> Result<(), String> {
    let _ = items;
    if let Some(meta) = meta {
        if meta.acceptance_result.is_some() {
            return Err("验收结论请用 rumi_task.verify 写入，计划只保留待验清单".into());
        }
        validate_observable_checks(&meta.acceptance)?;
        if !meta.acceptance.is_empty()
            && owner(data, job_id)
                .and_then(|id| load(data, &id))
                .is_some_and(|rec| rec.dispatch_spec.is_some() && rec.acceptance != meta.acceptance)
        {
            return Err("派单验收项由建卡方确定；执行者不能通过计划改写".into());
        }
    }
    Ok(())
}

/// 写入任务的官方验收结论，供完成门禁使用。空列表表示清除已有结论。
#[cfg(test)]
pub fn apply_acceptance_results(
    data: &Path,
    task_id: &str,
    results: Vec<AcceptanceResult>,
) -> Result<TaskRecord, String> {
    apply_verified_results(data, task_id, results, None, None)
}

pub(crate) fn apply_verified_results(
    data: &Path,
    task_id: &str,
    mut results: Vec<rumi_core::protocol::AcceptanceResult>,
    hub_rechecker: Option<&str>,
    receipt: Option<&rumi_core::protocol::TaskReceiptRef>,
) -> Result<TaskRecord, String> {
    rumi_core::protocol::validate_acceptance_results(&results)?;
    let rec = load(data, task_id).ok_or("找不到任务记录")?;
    if rec.status == TaskStatus::NotExecuted {
        return Err("原操作未执行，无交付可验收".into());
    }
    if !rec.dispatch_id.is_empty() {
        return apply_receipt_verification(data, rec, results, receipt, hub_rechecker);
    }
    map_verification_results(&rec, &mut results)?;
    let receipt_checks = if !results.is_empty() || keep_verification_repair_context(&rec) {
        fill_delivery_checks(&rec, &mut results)
    } else {
        Vec::new()
    };
    fill_readonly_checks(data, &rec, &mut results);
    let rechecker = hub_rechecker.filter(|_| keep_verification_repair_context(&rec));
    if keep_verification_repair_context(&rec) {
        ensure_fresh_verification(data, &rec, &results, &receipt_checks, rechecker.is_some())?;
    }
    save_verification(data, rec, results, rechecker)
}

fn map_verification_results(
    rec: &TaskRecord,
    results: &mut [AcceptanceResult],
) -> Result<(), String> {
    let checks: Vec<_> = rec
        .acceptance
        .iter()
        .map(|check| normalize_check(check))
        .collect();
    if checks.is_empty() && !results.is_empty() {
        return Err("核对结果包含未约定验收项：该卡验收 0 项，请先为原卡补写验收项".into());
    }
    let mut seen = std::collections::HashSet::new();
    for result in results {
        let normalized = normalize_check(&result.text);
        let Some(index) = checks.iter().position(|check| check == &normalized) else {
            let acceptance_preview = rec
                .acceptance
                .iter()
                .take(5)
                .map(std::string::String::as_str)
                .collect::<Vec<_>>()
                .join("\n");
            return Err(format!(
                "核对结果包含未约定验收项：{}\n该卡验收项原文清单（最多 5 条）：\n{}",
                result.text, acceptance_preview
            ));
        };
        if !seen.insert(index) {
            return Err(format!("核对结果重复：{}", rec.acceptance[index]));
        }
        if !rec.dispatch_id.is_empty() {
            result.text = rec.acceptance[index].clone();
        }
        if rec.steps.is_empty() {
            result.step = 0;
        } else if result.step != 0 && !rec.steps.iter().any(|step| step.n == result.step) {
            return Err("核对结果关联的步骤不存在".into());
        }
    }
    Ok(())
}

fn apply_receipt_verification(
    data: &Path,
    rec: TaskRecord,
    mut updates: Vec<AcceptanceResult>,
    receipt: Option<&rumi_core::protocol::TaskReceiptRef>,
    hub_rechecker: Option<&str>,
) -> Result<TaskRecord, String> {
    // 提出人提交空结论＝人工确认结案：交付已收到即可收口，不要求逐项证据。
    if updates.is_empty() {
        if let Some(who) = hub_rechecker {
            return confirm_owner_closure(data, &rec.id, who);
        }
        return Err("请至少提交一项验收结论；空列表不会清除本轮证据".into());
    }
    let current = rec.receipt_ref().ok_or_else(|| {
        format!(
            "缺少当前派单批次的有效回执，不能验收；待核验原文：{}",
            rec.acceptance.join("；")
        )
    })?;
    if receipt != Some(&current) {
        return Err(
            "验收回执引用缺失或已失效；请用 show 读取 delivery_state.receipt 后补验".into(),
        );
    }
    if rec.deleted || rec.archive_moved() || rec.status == TaskStatus::Cancelled {
        return Err("任务已停止、删除或归档，不能验收".into());
    }
    if matches!(rec.status, TaskStatus::Queued | TaskStatus::Running) {
        return Err("当前任务仍在排队或执行；请等本轮回执后再验收".into());
    }
    validate_observable_checks(&rec.acceptance)?;
    if rec.acceptance.is_empty() {
        return Err("任务没有可核对的验收项；请提出人确认结案（verify 提交空结论）".into());
    }
    map_verification_results(&rec, &mut updates)?;
    let mut results = rec.current_acceptance_checks();
    for update in updates {
        let item = results
            .iter_mut()
            .find(|item| item.text == update.text)
            .ok_or_else(|| format!("验收项已变更：{}", update.text))?;
        if update.result == "pass"
            && reuses_prior_evidence(
                &update,
                std::iter::once(&*item).filter(|old| old.result != "pass"),
            )
        {
            return Err(format!("验收项「{}」缺少新的核对证据", update.text));
        }
        *item = update;
    }
    fill_delivery_checks(&rec, &mut results);
    fill_readonly_checks(data, &rec, &mut results);
    reconcile_literal_checks(&rec, &mut results);
    if results == rec.acceptance_result && !rec.acceptance_outdated() {
        return Ok(rec);
    }
    save_verification(data, rec, results, None)
}

/// 提出人人工确认结案：交付已收到即可收口。用于验收写不进、无人能独立复核，
/// 或派单本就没有验收项的卡——不再退回暂停/阻塞，由人拍板。
pub(crate) fn confirm_owner_closure(
    data: &Path,
    task_id: &str,
    who: &str,
) -> Result<TaskRecord, String> {
    let mut rec = load(data, task_id).ok_or("找不到任务记录")?;
    if rec.deleted || rec.archive_moved() || rec.status == TaskStatus::Cancelled {
        return Err("任务已停止、删除或归档，不能结案".into());
    }
    if matches!(rec.status, TaskStatus::Queued | TaskStatus::Running) {
        return Err("当前任务仍在排队或执行；请等本轮回执后再结案".into());
    }
    if !rec.dispatch_id.is_empty() && !rec.has_current_delivery() {
        return Err("缺少当前派单批次的有效回执，不能确认结案".into());
    }
    rec.owner_closed = true;
    rec.acceptance_stale = false;
    reset_verification_repair(&mut rec);
    rec.pending.clear();
    rec.status = TaskStatus::Done;
    rec.cursor = 0;
    let note = format!("提出人 {who} 确认结案：交付已收到，验收由人工确认。");
    rec.result = ledger::task_fold::with_note(&rec.result, &note);
    rec.updated_ms = rumi_core::protocol::now_ms();
    save(data, &rec).map_err(|error| format!("结案保存失败：{error}"))?;
    append_log(data, &rec.id, "control:close", None, &rec.id, &note);
    Ok(rec)
}

/// 「全程只读」这类否定性验收：核对系统自己记下的工具事件，不要求复核方
/// 证明一件它看不到的事。有写入记录判 fail，无写入判 pass；完全没有事件
/// 记录时不臆断，留待人工。只补 unverified/缺项，不覆盖已有明确结论。
pub(crate) fn fill_readonly_checks(
    data: &Path,
    rec: &TaskRecord,
    results: &mut Vec<AcceptanceResult>,
) {
    if rec.acceptance_outdated() {
        return;
    }
    let readonly: Vec<&String> = rec
        .acceptance
        .iter()
        .filter(|check| check.contains("只读"))
        .collect();
    if readonly.is_empty() {
        return;
    }
    let mut events = Vec::new();
    for job in rec.jobs.iter().map(String::as_str).chain([rec.id.as_str(), rec.delivery_job.as_str()]) {
        if !job.is_empty() {
            events.extend(read_tool_events(data, job));
        }
    }
    if events.is_empty() {
        return;
    }
    let writes: Vec<&ToolEvent> = events.iter().filter(|event| event.is_write_action()).collect();
    for check in readonly {
        let normalized = normalize_check(check);
        let existing = results
            .iter_mut()
            .find(|result| normalize_check(&result.text) == normalized);
        if existing
            .as_ref()
            .is_some_and(|result| result.result != "unverified")
        {
            continue;
        }
        let (result, evidence) = if writes.is_empty() {
            (
                "pass",
                format!(
                    "Hub 核对系统工具事件记录（{} 条）：无写入类动作（写入文件/修改文件/笔记写入）。",
                    events.len()
                ),
            )
        } else {
            let sample = writes
                .iter()
                .take(3)
                .map(|event| format!("{} {}", event.action, event.target))
                .collect::<Vec<_>>()
                .join("；");
            (
                "fail",
                format!(
                    "Hub 核对系统工具事件记录：发现 {} 处写入动作，如 {sample}。",
                    writes.len()
                ),
            )
        };
        let row = AcceptanceResult {
            text: check.clone(),
            result: result.into(),
            evidence,
            step: existing.as_ref().map_or(0, |result| result.step),
        };
        match existing {
            Some(existing) => *existing = row,
            None => results.push(row),
        }
    }
}

fn save_verification(
    data: &Path,
    mut rec: TaskRecord,
    results: Vec<AcceptanceResult>,
    rechecker: Option<&str>,
) -> Result<TaskRecord, String> {
    rec.acceptance_result = results;
    rec.acceptance_stale = false;
    reset_verification_repair(&mut rec);
    let now = rumi_core::protocol::now_ms();
    update_step_checks(&mut rec, now);
    let returned = if rec.status == TaskStatus::Done
        || (!rec.dispatch_id.is_empty() && !rec.acceptance.is_empty())
    {
        completion_gate_error(&rec).map(|reason| {
            if !matches!(rec.status, TaskStatus::Running | TaskStatus::Queued) {
                rec.status = TaskStatus::Paused;
            }
            let job_id = if rec.delivery_job.is_empty() {
                rec.id.clone()
            } else {
                rec.delivery_job.clone()
            };
            mark_verification_return(&mut rec, &job_id);
            if rec.awaiting_receipt_review()
                && !matches!(rec.status, TaskStatus::Running | TaskStatus::Queued)
            {
                rec.status = TaskStatus::Paused;
            }
            let note = verification_repair_note(&rec, reason);
            rec.result = ledger::task_fold::with_note(&rec.result, &note);
            (job_id, note)
        })
    } else {
        None
    };
    let settled = settle_after_verify(&mut rec);
    if rec.status == TaskStatus::Done && !rec.dispatch_id.is_empty() && settled.is_some() {
        rec.result = ledger::task_fold::with_note(&rec.result, &rec.delivery_result);
    }
    rec.updated_ms = now;
    save(data, &rec).map_err(|error| format!("验收结论保存失败：{error}"))?;
    append_log(
        data,
        &rec.id,
        "verify",
        None,
        &rec.id,
        &format!(
            "验收结论 {} 项；任务状态 {}{}",
            rec.acceptance_result.len(),
            rec.status.as_str(),
            rechecker.map_or_else(String::new, |who| format!("；Hub 补验者 {who}"))
        ),
    );
    if let Some(note) = settled {
        append_log(data, &rec.id, "verify", None, &rec.id, note);
    }
    if let Some((job_id, note)) = returned {
        append_log(data, &rec.id, "verify", None, &job_id, &note);
    }
    Ok(rec)
}

/// 「新证据」口径：证据不能为空、不能照抄验收项原文、不能与既有结论的证据逐字相同。
/// 回执验收写入与退回后的补验门禁共用这一处，避免两套实现各判各的。
fn reuses_prior_evidence<'a>(
    result: &AcceptanceResult,
    prior: impl IntoIterator<Item = &'a AcceptanceResult>,
) -> bool {
    let evidence = normalize_check(&result.evidence);
    evidence.is_empty()
        || evidence == normalize_check(&result.text)
        || prior
            .into_iter()
            .any(|old| normalize_check(&old.evidence) == evidence)
}

fn ensure_fresh_verification(
    data: &Path,
    rec: &TaskRecord,
    results: &[AcceptanceResult],
    receipt_checks: &[String],
    hub_recheck: bool,
) -> Result<(), String> {
    if let Some(error) = acceptance_error(&rec.acceptance, results) {
        return Err(format!("验收退回后须提交完整的通过结论：{error}"));
    }
    let prior_evidence =
        |result: &AcceptanceResult| reuses_prior_evidence(result, rec.acceptance_result.iter());
    let was_passed = |result: &AcceptanceResult| {
        if rec
            .verification_rejected_checks
            .iter()
            .any(|check| normalize_check(check) == normalize_check(&result.text))
        {
            return false;
        }
        let mut previous = rec
            .acceptance_result
            .iter()
            .filter(|old| normalize_check(&old.text) == normalize_check(&result.text));
        let passed = previous
            .next()
            .is_some_and(|old| old.result == "pass" && !old.evidence.trim().is_empty());
        passed && previous.next().is_none()
    };
    if !results.iter().any(|result| !prior_evidence(result))
        || results
            .iter()
            .any(|result| !was_passed(result) && prior_evidence(result))
    {
        return Err("验收退回后必须补交新证据，不能重用旧证据或照抄验收项".into());
    }
    if hub_recheck
        || results
            .iter()
            .filter(|result| !was_passed(result))
            .all(|result| receipt_checks.contains(&result.text))
    {
        return Ok(());
    }
    let rejected_ms = verification_return_ms(data, rec);
    let has_fresh_receipt = rec
        .jobs
        .iter()
        .map(String::as_str)
        .chain([rec.id.as_str()])
        .any(|job| {
            read_tool_events(data, job).iter().any(|event| {
                event.ts > rejected_ms
                    && event.succeeded()
                    && (event.is_readback()
                        || matches!(
                            event.action.as_str(),
                            "检查/测试"
                                | "测试"
                                | "执行命令"
                                | "执行"
                                | "检索"
                                | "检索代码"
                                | "网络取证"
                                | "浏览器检查"
                                | "界面检查"
                                | "查询资料"
                                | "子代理状态核对"
                        )
                        // 适配器自定义动作不在内核词表内，按真实成功回执采信。
                        || !tool_event_action_known(event.action.as_str()))
            })
        });
    if !has_fresh_receipt {
        return Err("验收退回后缺少补验成功的工具回执".into());
    }
    Ok(())
}

pub(crate) fn verification_return_ms(data: &Path, rec: &TaskRecord) -> u64 {
    if rec.verification_rejected_ms != 0 {
        rec.verification_rejected_ms
    } else {
        read_log(data, &rec.id)
            .iter()
            .filter(|line| {
                line["job_id"].as_str() == Some(rec.verification_repair_job.as_str())
                    && matches!(line["event"].as_str(), Some("verify" | "verify_escalated"))
            })
            .filter_map(|line| line["ts"].as_u64())
            .max()
            .unwrap_or(rec.created_ms)
    }
}

/// 验收一过就结案：口径是「干完就显示已完成」，而不是等人再确认一句。
///
/// 只在卡片确实没有活干时生效——有验收清单、结论已覆盖全部验收项、步骤全
/// done/skipped。执行中的卡片不在这里收口：那一轮由 job 终态投影决定，抢跑
/// 之后紧接着的 queued 事件会把 done 改回去。没有验收清单的卡片也不自动结案，
/// 否则任何「步骤都点完了」的暂停卡都会被当成完成。
fn settle_after_verify(rec: &mut TaskRecord) -> Option<&'static str> {
    if !matches!(rec.status, TaskStatus::Paused | TaskStatus::Planned) {
        return None;
    }
    if rec.acceptance.is_empty() || rec.acceptance_result.is_empty() {
        return None;
    }
    if rec
        .steps
        .iter()
        .any(|step| !matches!(step.status, StepStatus::Done | StepStatus::Skipped))
    {
        return None;
    }
    if completion_error(rec).is_some() {
        return None;
    }
    rec.status = TaskStatus::Done;
    if rec.kind == TaskKind::Simple {
        rec.cursor = 0;
    }
    Some("验收全部通过且步骤已清空，自动结案为已完成")
}
