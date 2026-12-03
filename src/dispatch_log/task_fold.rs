//! 长任务卡的收尾折写：每轮结束把「已做」折进 `result`，`steps` 只留没做的。
//!
//! 现状：`rec.result` 每轮被本轮终态正文整体覆盖，卡片只剩最后一轮；`steps` 里做完的项
//! 也没人再读。读卡的人只能翻事件流才知道做到哪，卡本身不自解释。
//!
//! 这里在每轮收尾多写一次：
//!
//! - `result` 用三段：`本轮：`（这一轮的结论）、`已做：`（累积清单，每条带落点）、
//!   `还差：`（还没做的）。三段任一为空就不写。
//! - 幂等：清单的键是归一化后的正文（去空白、去项目符号），同一事实重复写回不新增行。
//! - `steps` 里 done/skipped 的项移进清单，不再留在步骤里。
//! - 只对长卡生效（有计划步骤、有验收清单、或已经按三段式写过）；简单问答卡不动。
//!
//! 折写本身是纯内存动作；落盘由 [`settle`] 做，失败只记日志，不回退本轮终态。

use std::collections::HashSet;
use std::path::Path;

use super::task::{load, normalize_check, save, StepStatus, TaskRecord, TaskStep};

/// 卡片正文的三段小标题。读卡顺序：本轮结论 → 已做核对 → 还差什么。
pub const ROUND_HEADING: &str = "本轮：";
pub const DONE_HEADING: &str = "已做：";
pub const LEFT_HEADING: &str = "还差：";

/// 「已做」清单的落盘上限：折几十轮也不该把卡片撑破。
const DONE_MAX_BYTES: usize = 6 * 1024;
/// 单条事实的上限，避免一条长摘要吃掉整段清单。
const LINE_MAX_CHARS: usize = 240;
/// 本轮结论的上限；完整正文还在 `log/t`，卡上只要结论。
const ROUND_MAX_CHARS: usize = 2_000;
/// 清单溢出后的累计标记，形如 `- ……更早 3 条已折叠`。
const TRUNCATED_PREFIX: &str = "……更早 ";
const TRUNCATED_SUFFIX: &str = " 条已折叠";

/// 一次折写的结果。`added` 是新增的「已做」条数，`steps_moved` 是移出 steps 的条数。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FoldReport {
    pub added: usize,
    pub steps_moved: usize,
}

/// 该不该折写。简单问答卡（无步骤、无验收、也没按三段式写过）保持原样，
/// 免得把「结论：已完成」这类短文套上小标题。
pub fn applies(rec: &TaskRecord, previous: &str) -> bool {
    !rec.steps.is_empty()
        || !rec.acceptance.is_empty()
        || has_done_section(previous)
        || has_done_section(&rec.result)
}

/// 卡片结论行：折写过的卡取「本轮」段，没折过的就是整段正文。
pub fn conclusion(text: &str) -> String {
    let parsed = parse(text);
    if parsed.round.trim().is_empty() {
        text.trim().to_string()
    } else {
        parsed.round
    }
}

/// 正文里是否已有「已做」段：折写过的卡靠它认出来。
pub fn has_done_section(text: &str) -> bool {
    parse(text).done_section
}

/// 把本轮完成的事实折进 `result`，并把做完的步骤移出 `steps`。重复调用结果不变。
pub fn fold(rec: &mut TaskRecord, previous: &str) -> FoldReport {
    if !applies(rec, previous) {
        return FoldReport::default();
    }
    let old = parse(previous);
    let fresh = parse(&rec.result);

    let mut facts: Vec<String> = Vec::new();
    let mut keys: HashSet<String> = HashSet::new();
    let mut added = 0;
    // 1) 上一轮已经折过的清单原样继承。
    for line in &old.done {
        push_fact(&mut facts, &mut keys, line);
    }
    // 2) 本轮正文自带的「已做」条目。
    for line in &fresh.done {
        if push_fact(&mut facts, &mut keys, line) {
            added += 1;
        }
    }
    // 3) 提交回执与验收结论：这两样落点最硬，模型没写也补上。
    if let Some(fact) = commit_fact(rec) {
        if push_fact(&mut facts, &mut keys, &fact) {
            added += 1;
        }
    }
    for result in &rec.acceptance_result {
        if result.result != "pass" || result.evidence.trim().is_empty() {
            continue;
        }
        let fact = format!(
            "核对「{}」通过：{}",
            one_line(&result.text),
            one_line(&result.evidence)
        );
        if push_fact(&mut facts, &mut keys, &fact) {
            added += 1;
        }
    }
    // 4) 做完的步骤进清单，steps 只留没做的。带未答决策的步骤留着，不然卡片上看不到问题。
    let mut kept: Vec<TaskStep> = Vec::new();
    let mut moved: Vec<u32> = Vec::new();
    for step in std::mem::take(&mut rec.steps) {
        let settled = matches!(step.status, StepStatus::Done | StepStatus::Skipped);
        let pending_decision = step
            .confirmations
            .iter()
            .any(|confirmation| confirmation.answer.is_none() && !confirmation.withdrawn);
        if !settled || pending_decision {
            kept.push(step);
            continue;
        }
        if push_fact(&mut facts, &mut keys, &step_fact(&step)) {
            added += 1;
        }
        moved.push(step.n);
    }
    rec.steps = kept;
    if !moved.is_empty() {
        // 步骤号被移走后，验收结论里的步骤引用清零：留着会让下一次 verify 报「步骤不存在」。
        for result in &mut rec.acceptance_result {
            if moved.contains(&result.step) {
                result.step = 0;
            }
        }
        rec.cursor = rec
            .steps
            .iter()
            .find(|step| !matches!(step.status, StepStatus::Done | StepStatus::Skipped))
            .map_or(0, |step| step.n);
    }

    // 5) 「还差」：剩余步骤打头，再并上本轮/上一轮正文里写过的未做项。
    let mut lefts: Vec<String> = Vec::new();
    let mut left_keys: HashSet<String> = HashSet::new();
    for step in &rec.steps {
        push_left(&mut lefts, &mut left_keys, &one_line(&step.title));
    }
    for line in fresh.left.iter().chain(old.left.iter()) {
        push_left(&mut lefts, &mut left_keys, line);
    }
    // 已经做完的不再算「还差」。
    lefts.retain(|line| !keys.contains(&fact_key(line)));

    let round = if fresh.round.trim().is_empty() {
        old.round
    } else {
        fresh.round
    };
    let (facts, dropped) = trim_done(facts, old.dropped);
    let commit: Vec<String> = rec
        .result
        .lines()
        .filter(|line| line.trim_start().starts_with("RUMI_COMMIT "))
        .map(|line| line.trim().to_string())
        .collect();
    let text = compose(&round, &facts, dropped, &lefts, &commit);
    if !text.is_empty() {
        rec.result = text;
    }
    FoldReport {
        added,
        steps_moved: moved.len(),
    }
}

/// 每轮收尾多写一次：重新读盘后折写，再存回。
///
/// 返回是否写回成功。失败只由调用方记日志——本轮终态已经落好了，不因折写失败回退。
pub fn settle(data: &Path, id: &str, previous: &str) -> bool {
    let Some(mut rec) = load(data, id) else {
        return false;
    };
    if !applies(&rec, previous) {
        return true;
    }
    let before = rec.result.clone();
    let report = fold(&mut rec, previous);
    // 事实没新增、步骤没移出时也要比正文：本轮正文可能刚被覆盖成纯原文，得折回去。
    if rec.result == before && report.steps_moved == 0 {
        return true;
    }
    save(data, &rec).is_ok()
}

/// 用说明覆盖 `result` 时保留清单：失联、暂停之后卡片仍能看出做到哪、还差什么。
/// 没有清单的卡原样返回说明，不额外造小标题。
pub fn with_note(old: &str, note: &str) -> String {
    let parsed = parse(old);
    if parsed.done.is_empty() && parsed.left.is_empty() {
        return note.to_string();
    }
    let (facts, dropped) = trim_done(parsed.done, parsed.dropped);
    let mut text = String::new();
    if !note.trim().is_empty() {
        text.push_str(note.trim());
        text.push('\n');
    }
    text.push_str(&compose("", &facts, dropped, &parsed.left, &[]));
    text.trim_end().to_string()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Round,
    Done,
    Left,
}

fn heading(line: &str) -> Option<Section> {
    let line = line
        .trim()
        .trim_start_matches(['-', '*', '#', '`', ' ', '\t'])
        .trim_end_matches(['*', '`', ' ', '\t']);
    let line = line.trim_end_matches([':', '：']).trim();
    match line {
        "本轮" | "本轮结果" => Some(Section::Round),
        "已做" | "已完成" => Some(Section::Done),
        "还差" | "未做" | "待做" | "剩余" => Some(Section::Left),
        _ => None,
    }
}

fn bullet(text: &str) -> &str {
    text.trim().trim_start_matches(['-', '*', '·', '•']).trim()
}

struct Parsed {
    round: String,
    done: Vec<String>,
    left: Vec<String>,
    /// 之前溢出折掉的条数，跟着清单走。
    dropped: usize,
    done_section: bool,
}

/// 不严格解析：只认小标题和行内容，认不出的行按本轮正文处理（信息不丢）。
fn parse(text: &str) -> Parsed {
    let mut parsed = Parsed {
        round: String::new(),
        done: Vec::new(),
        left: Vec::new(),
        dropped: 0,
        done_section: false,
    };
    let mut section: Option<Section> = None;
    let mut round: Vec<&str> = Vec::new();
    for line in text.lines() {
        if let Some(next) = heading(line) {
            section = Some(next);
            if next == Section::Done {
                parsed.done_section = true;
            }
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match section {
            Some(Section::Done) => match truncated_count(trimmed) {
                Some(count) => parsed.dropped = parsed.dropped.saturating_add(count),
                None => parsed.done.push(bullet(trimmed).to_string()),
            },
            Some(Section::Left) => parsed.left.push(bullet(trimmed).to_string()),
            _ => round.push(trimmed),
        }
    }
    parsed.round = round.join("\n");
    parsed
}

fn truncated_count(line: &str) -> Option<usize> {
    let line = bullet(line);
    let rest = line
        .strip_prefix(TRUNCATED_PREFIX)?
        .strip_suffix(TRUNCATED_SUFFIX)?;
    rest.trim().parse().ok()
}

/// 清单的幂等键：口径与验收比对一致，只多了一步忽略大小写。
fn fact_key(text: &str) -> String {
    normalize_check(bullet(text)).to_lowercase()
}

fn push_fact(facts: &mut Vec<String>, keys: &mut HashSet<String>, text: &str) -> bool {
    let line = clip_chars(&one_line(text), LINE_MAX_CHARS);
    if line.is_empty() || !keys.insert(fact_key(&line)) {
        return false;
    }
    facts.push(line);
    true
}

fn push_left(lefts: &mut Vec<String>, keys: &mut HashSet<String>, text: &str) -> bool {
    let line = clip_chars(&one_line(text), LINE_MAX_CHARS);
    if line.is_empty() || !keys.insert(fact_key(&line)) {
        return false;
    }
    lefts.push(line);
    true
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clip_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.trim().to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// 步骤一行的落点：标题 + 摘要首行（摘要里通常是文件、提交、测试结果）。
fn step_fact(step: &TaskStep) -> String {
    let summary = step
        .summary
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    let title = one_line(&step.title);
    if summary.is_empty() || summary == title {
        title
    } else {
        format!("{title}：{summary}")
    }
}

fn commit_fact(rec: &TaskRecord) -> Option<String> {
    if rec.commit_sha.is_empty() {
        return None;
    }
    let sha: String = rec.commit_sha.chars().take(7).collect();
    let files = if rec.commit_files.is_empty() {
        String::new()
    } else {
        let head: Vec<&str> = rec
            .commit_files
            .iter()
            .take(3)
            .map(String::as_str)
            .collect();
        if rec.commit_files.len() > head.len() {
            format!("：{} 等 {} 个文件", head.join("、"), rec.commit_files.len())
        } else {
            format!("：{}", head.join("、"))
        }
    };
    let message = one_line(&rec.commit_message);
    Some(if message.is_empty() {
        format!("提交 {sha}{files}")
    } else {
        format!("提交 {sha}「{message}」{files}")
    })
}

/// 清单按字节从最旧的开始丢，丢掉的条数累计进 `dropped`，卡片不会无限长。
fn trim_done(facts: Vec<String>, dropped: usize) -> (Vec<String>, usize) {
    let mut dropped = dropped;
    let mut total: usize = facts.iter().map(|fact| fact.len() + 3).sum();
    let mut keep = facts;
    while total > DONE_MAX_BYTES && keep.len() > 1 {
        let removed = keep.remove(0);
        total = total.saturating_sub(removed.len() + 3);
        dropped += 1;
    }
    (keep, dropped)
}

fn compose(
    round: &str,
    facts: &[String],
    dropped: usize,
    lefts: &[String],
    commit: &[String],
) -> String {
    let mut text = String::new();
    let round = clip_chars(round, ROUND_MAX_CHARS);
    if !round.is_empty() {
        text.push_str(ROUND_HEADING);
        text.push('\n');
        text.push_str(&round);
        text.push('\n');
    }
    if !facts.is_empty() || dropped > 0 {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(DONE_HEADING);
        text.push('\n');
        if dropped > 0 {
            text.push_str(&format!(
                "- {TRUNCATED_PREFIX}{dropped}{TRUNCATED_SUFFIX}\n"
            ));
        }
        for fact in facts {
            text.push_str("- ");
            text.push_str(fact);
            text.push('\n');
        }
    }
    if !lefts.is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(LEFT_HEADING);
        text.push('\n');
        for line in lefts {
            text.push_str("- ");
            text.push_str(line);
            text.push('\n');
        }
    }
    for line in commit {
        text.push_str(line);
        text.push('\n');
    }
    text.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispatch_log::task::{save, TaskStatus};

    fn step(n: u32, title: &str, status: StepStatus, summary: &str) -> TaskStep {
        TaskStep {
            n,
            title: title.into(),
            status,
            summary: summary.into(),
            ..Default::default()
        }
    }

    fn card(steps: Vec<TaskStep>) -> TaskRecord {
        TaskRecord {
            id: "fictional-card".into(),
            title: "长任务卡".into(),
            status: TaskStatus::Running,
            steps,
            ..Default::default()
        }
    }

    #[test]
    fn one_round_folds_done_steps_into_done_list() {
        let mut rec = card(vec![
            step(
                1,
                "改折写模块",
                StepStatus::Done,
                "src/dispatch_log/task_fold.rs 新增",
            ),
            step(2, "补测试", StepStatus::Pending, ""),
        ]);
        rec.result = "结论：第一轮做完折写骨架".into();
        let report = fold(&mut rec, "");
        assert_eq!(report.steps_moved, 1);
        assert_eq!(rec.steps.len(), 1, "做完的步骤应移出 steps");
        assert_eq!(rec.steps[0].n, 2);
        assert_eq!(rec.cursor, 2);
        assert!(rec.result.contains(DONE_HEADING), "{}", rec.result);
        assert!(
            rec.result
                .contains("改折写模块：src/dispatch_log/task_fold.rs 新增"),
            "{}",
            rec.result
        );
        // 「还差」只列剩余步骤。
        let left = rec
            .result
            .split(LEFT_HEADING)
            .nth(1)
            .unwrap_or_default()
            .to_string();
        assert!(left.contains("- 补测试"), "{}", rec.result);
        assert!(!left.contains("改折写模块"), "{}", rec.result);
    }

    #[test]
    fn repeated_writeback_stays_byte_identical() {
        let mut rec = card(vec![
            step(
                1,
                "改折写模块",
                StepStatus::Done,
                "src/dispatch_log/task_fold.rs",
            ),
            step(2, "补测试", StepStatus::Pending, ""),
        ]);
        rec.result = "本轮：骨架写完\n已做：\n- 折写模块落地 src/dispatch_log/task_fold.rs".into();
        fold(&mut rec, "");
        let once = rec.result.clone();
        let steps = rec.steps.len();
        // 同一轮再写回一次：事实不重复，正文不变。
        fold(&mut rec, &once.clone());
        assert_eq!(rec.result, once);
        assert_eq!(rec.steps.len(), steps);
        assert_eq!(rec.result.matches("折写模块落地").count(), 1);
        // 新一轮带着同样的正文再来一次，仍然只有一行。
        fold(&mut rec, &once);
        assert_eq!(rec.result.matches("折写模块落地").count(), 1);
    }

    #[test]
    fn facts_from_commit_and_acceptance_are_folded_once() {
        let mut rec = card(vec![step(1, "补测试", StepStatus::Pending, "")]);
        rec.acceptance = vec!["构建通过".into()];
        rec.acceptance_result = vec![rumi_core::protocol::AcceptanceResult {
            text: "构建通过".into(),
            result: "pass".into(),
            evidence: "cargo check --bins 通过".into(),
            ..Default::default()
        }];
        rec.commit_sha = "abcdef0123456789".into();
        rec.commit_files = vec!["src/dispatch_log/task_fold.rs".into()];
        rec.commit_message = "feat(task): 收尾折写".into();
        rec.result = "本轮：提交了".into();
        fold(&mut rec, "");
        let once = rec.result.clone();
        assert!(
            once.contains("提交 abcdef0「feat(task): 收尾折写」"),
            "{once}"
        );
        assert!(
            once.contains("核对「构建通过」通过：cargo check --bins 通过"),
            "{once}"
        );
        fold(&mut rec, &once);
        assert_eq!(rec.result.matches("提交 abcdef0").count(), 1);
        assert_eq!(rec.result.matches("核对「构建通过」").count(), 1);
    }

    #[test]
    fn simple_card_is_left_alone() {
        let mut rec = card(Vec::new());
        rec.result = "结论：已完成\n\n后续：观察 24h".into();
        assert_eq!(fold(&mut rec, ""), FoldReport::default());
        assert_eq!(rec.result, "结论：已完成\n\n后续：观察 24h");
    }

    #[test]
    fn done_list_trims_oldest_facts_and_counts_them() {
        let mut rec = card(Vec::new());
        rec.acceptance = vec!["构建通过".into()];
        let mut previous = String::from(DONE_HEADING);
        previous.push('\n');
        for index in 0..400 {
            previous.push_str(&format!("- 事实 {index}：log/plan/job-{index}.json\n"));
        }
        rec.result = "本轮：继续".into();
        fold(&mut rec, &previous);
        assert!(rec.result.len() < DONE_MAX_BYTES + 2 * 1024, "清单要截断");
        assert!(rec.result.contains(TRUNCATED_PREFIX), "{}", rec.result);
        // 截断后仍然是幂等的：再折一次不再缩、不再长。
        let once = rec.result.clone();
        fold(&mut rec, &once);
        assert_eq!(rec.result, once);
    }

    #[test]
    fn note_overwrite_keeps_done_and_left() {
        let old = format!("已做：\n- 折写落地 src/a.rs\n\n{LEFT_HEADING}\n- 补测试");
        let text = with_note(&old, "执行端重启/断线，进程已不在");
        assert!(text.starts_with("执行端重启/断线，进程已不在"));
        assert!(text.contains("- 折写落地 src/a.rs"), "{text}");
        assert!(text.contains("- 补测试"), "{text}");
        // 没有清单的卡只留说明，不造小标题。
        assert_eq!(with_note("", "已暂停"), "已暂停");
        assert_eq!(with_note("结论：做完了", "已暂停"), "已暂停");
    }

    #[test]
    fn settle_keeps_round_state_when_writeback_fails() {
        let data = crate::test_util::scratch();
        let rec = card(vec![
            step(1, "改折写模块", StepStatus::Done, "src/a.rs"),
            step(2, "补测试", StepStatus::Pending, ""),
        ]);
        save(&data, &rec).unwrap();
        // 让第二次保存写不进：目标临时文件的位置被一个目录占住。
        let tmp = data.join("log/task").join(format!("{}.json.tmp", rec.id));
        std::fs::create_dir_all(&tmp).unwrap();
        assert!(!settle(&data, &rec.id, ""), "折写写回失败要能被调用方看见");
        let kept = load(&data, &rec.id).unwrap();
        assert_eq!(kept.status, TaskStatus::Running);
        assert_eq!(kept.result, "", "写回失败不覆盖本轮结果");
        assert_eq!(kept.steps.len(), 2, "写回失败不动步骤");
    }

    #[test]
    fn settle_writes_back_when_disk_is_healthy() {
        let data = crate::test_util::scratch();
        let rec = card(vec![
            step(1, "改折写模块", StepStatus::Done, "src/a.rs"),
            step(2, "补测试", StepStatus::Pending, ""),
        ]);
        save(&data, &rec).unwrap();
        assert!(settle(&data, &rec.id, ""));
        let kept = load(&data, &rec.id).unwrap();
        assert!(kept.result.contains(DONE_HEADING), "{}", kept.result);
        assert_eq!(kept.steps.len(), 1);
    }
}
