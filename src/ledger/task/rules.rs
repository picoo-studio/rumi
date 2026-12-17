//! Requirements, plan mapping and dispatch validation.
//!
//! 卡 = 目标 + TODO + 一次收尾判断（见 P-Rumi-任务机制极简化设计）。
//! 逐项验收、完成门禁、待决确认与尺寸软警告已删除；这里只保留
//! 需求追加、计划映射与派单坐标校验。

use std::collections::HashSet;

use super::*;
use crate::ledger;

/// 文本比对口径：忽略普通与全角空白、全角半角差异、尾部标点。
/// 折写清单的幂等键用它归一化，措辞差一个标点不算两条事实。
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
    Ok(())
}

pub const GOAL_MAX_BYTES: usize = 16 * ledger::context::BYTES_PER_KB as usize;

fn has_requirement(rec: &TaskRecord, text: &str) -> bool {
    rec.requirement_updates
        .iter()
        .any(|existing| existing.text.split_whitespace().eq(text.split_whitespace()))
}

pub fn merge_requirement(
    data: &Path,
    task_id: &str,
    update: RequirementUpdate,
) -> Result<TaskRecord, String> {
    let mut rec = load(data, task_id).ok_or("续派任务记录不存在")?;
    if rec.deleted {
        return Err("不能续派已删除的任务".into());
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
    // 追加要求后已结案的卡回到 todo：新要求要重新执行与收尾判断。
    if rec.status == TaskStatus::Done {
        rec.status = TaskStatus::Todo;
        rec.finalize_failures = 0;
    }
    // 追加要求＝继续：清除待提出人拍板标记，让新要求重新执行与收尾判断。
    rec.owner_decision = None;
    rec.requirement_updates.push(update);
    rec.updated_ms = rumi_core::protocol::now_ms();
    save(data, &rec).map_err(|error| format!("续派要求保存失败：{error}"))?;
    Ok(rec)
}

/// 执行途中收到的补充（线索、证据、口径）：只追加需求更新，不动 goal。
/// 与 `merge_requirement` 分工：改目标的走那条，纯补充走这条。
/// 之所以要落卡：执行端只在 job 存活期间接追问，卡片一结一轮就暂停，
/// 下一轮的模型只看得到卡，看不到上一轮 job 里的追问。
pub fn record_requirement(
    data: &Path,
    task_id: &str,
    update: RequirementUpdate,
) -> Result<TaskRecord, String> {
    let mut rec = load(data, task_id).ok_or("任务记录不存在")?;
    if rec.deleted {
        return Err("不能向已删除的任务追加补充".into());
    }
    if update.text.trim().is_empty() {
        return Err("补充内容不能为空".into());
    }
    if has_requirement(&rec, &update.text) {
        return Ok(rec);
    }
    rec.requirement_updates.push(update);
    rec.updated_ms = rumi_core::protocol::now_ms();
    save(data, &rec).map_err(|error| format!("补充保存失败：{error}"))?;
    Ok(rec)
}

/// plan 压栈时的「塞种子」入口：在续派基础上拒掉已删除的卡。
/// 直接续跑（resume）不走这里，否则停止的任务就无法续跑了。
pub fn seed_requirement(
    data: &Path,
    task_id: &str,
    update: RequirementUpdate,
) -> Result<TaskRecord, String> {
    let rec = load(data, task_id).ok_or("目标任务记录不存在")?;
    if rec.deleted {
        return Err("任务已删除，不能塞种子".into());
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
        TodoStatus::NoChange => StepStatus::NoChange,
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
            if !item.redo && status == StepStatus::Pending {
                if let Some(p) = prev {
                    if matches!(p.status, StepStatus::Done | StepStatus::NoChange) {
                        status = p.status;
                        kept.push(n);
                    }
                }
            }
            // 「不需改动」是一等了结态，但必须带具体理由＋依据；缺依据降级回 pending，
            // 交给收尾判断判 gap，而不是当作已完成。依据可沿用上一轮已登记的。
            let no_change = item
                .no_change
                .clone()
                .or_else(|| prev.and_then(|p| p.no_change.clone()));
            if status == StepStatus::NoChange
                && !no_change.as_ref().is_some_and(NoChangeNote::is_substantiated)
            {
                status = StepStatus::Pending;
            }
            let no_change = if status == StepStatus::NoChange {
                no_change
            } else {
                None
            };
            let started_ms = prev.map_or(0, |s| s.started_ms);
            let started_ms = if started_ms == 0 && status != StepStatus::Pending {
                now
            } else {
                started_ms
            };
            let ended_ms = match (status, prev.map_or(0, |s| s.ended_ms)) {
                (
                    StepStatus::Done
                    | StepStatus::Failed
                    | StepStatus::Skipped
                    | StepStatus::NoChange,
                    0,
                ) => now,
                (
                    StepStatus::Done
                    | StepStatus::Failed
                    | StepStatus::Skipped
                    | StepStatus::NoChange,
                    t,
                ) => t,
                _ => 0,
            };
            let keep_prev =
                matches!(status, StepStatus::Done | StepStatus::NoChange) && kept.last() == Some(&n);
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
                no_change,
            }
        })
        .collect();
    for prev in old {
        if matches!(prev.status, StepStatus::Done | StepStatus::NoChange)
            && !steps.iter().any(|s| s.n == prev.n)
        {
            steps.push(prev.clone());
            kept.push(prev.n);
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
                && s.status != StepStatus::NoChange
                && items
                    .iter()
                    .enumerate()
                    .any(|(i, item)| item.n.unwrap_or(i as u32 + 1) == s.n)
        })
        .map_or(0, |s| s.n);
    (steps, cursor, kept)
}

/// 收工回执的 TODO 写回（RUMI_SELFCHECK 的 todos 字段）：没有计划上报工具的
/// 命令式执行器经回执写回账本。只按序号/标题更新已有步骤，不新建、不删除。
/// completed/skipped 必须带摘要（理由），no_change 必须依据充分（可沿用已登记的），
/// 依据不足的条目保持原状，交收尾判断判 gap，而不是当作已完成。
pub fn apply_receipt_todos(
    steps: &mut [TaskStep],
    items: &[Todo],
    job_id: &str,
    agent: &str,
    now: u64,
) -> bool {
    let mut changed = false;
    for item in items {
        let status = step_status(item.status);
        if !matches!(
            status,
            StepStatus::Done | StepStatus::Skipped | StepStatus::NoChange
        ) {
            continue;
        }
        let found = match item.n {
            Some(n) => steps.iter().position(|s| s.n == n),
            None if !item.title.trim().is_empty() => {
                steps.iter().position(|s| s.title == item.title)
            }
            None => None,
        };
        let Some(index) = found else {
            continue;
        };
        let step = &mut steps[index];
        // 已了结的步骤不回退（除非明确 redo），重复回执幂等。
        if !item.redo
            && matches!(
                step.status,
                StepStatus::Done | StepStatus::Skipped | StepStatus::NoChange
            )
        {
            continue;
        }
        let summary_empty = item.summary.trim().is_empty() && step.summary.trim().is_empty();
        let no_change = item
            .no_change
            .clone()
            .or_else(|| step.no_change.clone());
        let substantiated = matches!(status, StepStatus::Done | StepStatus::Skipped)
            && !summary_empty
            || matches!(status, StepStatus::NoChange)
                && no_change.as_ref().is_some_and(NoChangeNote::is_substantiated);
        if !substantiated {
            continue;
        }
        step.status = status;
        step.no_change = if status == StepStatus::NoChange {
            no_change
        } else {
            None
        };
        if !item.summary.is_empty() && !step.summary.lines().any(|line| line == item.summary) {
            if !step.summary.is_empty() {
                step.summary.push('\n');
            }
            step.summary.push_str(&item.summary);
        }
        if step.started_ms == 0 {
            step.started_ms = now;
        }
        if step.ended_ms == 0 {
            step.ended_ms = now;
        }
        step.job_id = job_id.to_string();
        if !agent.trim().is_empty() {
            step.agent = agent.to_string();
        }
        changed = true;
    }
    changed
}

/// TODO 项数不设上限（设计第二节）；只校验 ID/序号/标题/摘要的格式。
pub(crate) fn validate_plan_items(items: &[Todo]) -> Result<(), String> {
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
