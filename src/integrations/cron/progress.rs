use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::Deserialize;
use serde_json::json;

use crate::agent::tools::note;
use crate::integrations::cron::{
    CronDef, CronRun, LessonCandidate, LessonRecheck, LessonVerdict, RunStatus, Trigger, Watch,
};
use crate::ledger::{control, task};
use crate::sha256_hex;

const REPORT: &str = r#"
只用一个 JSON 对象返回结论：{"kind":"checked|no_change|progress|blocked","reason":"结论（有变化就写清变了什么）","evidence":"核对依据（不是复述目标）","next_step":"下一步及负责人"}。
只选一个 kind。checked=核对完成但不能证明业务推进，no_change=明确无变化，blocked=受阻。完成巡检、例行记账、复述旧签名不算 progress。没有下一步时可省略 next_step，但 progress 和 blocked 必填。
"#;

pub(crate) fn append_report(text: &mut String, run: &CronRun) {
    text.push_str(REPORT);
    text.push_str("本轮交付约束（优先于模板中的交付或记账要求）：\n");
    if run.trigger == Trigger::Dry {
        text.push_str("- 试跑不允许 `progress`，不要提交 `task_id` 或 `note`。\n");
        return;
    }
    text.push_str("- `progress` 必须且只能提交一项交付：`task_id`（本轮用 rumi_task.create 实际建立的后续业务卡）");
    if run.output_versions.is_empty() {
        text.push_str("。本轮没有可验收的输出笔记，不要为交付改写例行账本或提交 `note`。\n");
    } else {
        let names = run
            .output_versions
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>();
        text.push_str(&format!(
            "，或 `note`（本轮用 rumi_note 确实修改的已登记输出，只限：{}）。\n",
            names.join("、")
        ));
    }
    text.push_str("- 仅完成核对或形成候选、未产生上述交付时，返回 `checked` 并把结论和证据留在 JSON；不要用例行账本凑交付。\n");
}

pub(crate) fn note_name(name: &str) -> &str {
    name.strip_suffix(".md").unwrap_or(name)
}

pub(crate) fn validate(watch: &Watch) -> Result<(), String> {
    if watch.task_ids.is_empty() && watch.notes.is_empty() && watch.recheck_minutes == 0 {
        return Err("watch 需要至少一个输入，或设置 recheck_minutes".into());
    }
    if watch.task_ids.len() > 256 || watch.notes.len() + watch.output_notes.len() > 128 {
        return Err("watch 最多允许 256 个任务和 128 篇输入/输出笔记".into());
    }
    let mut names = BTreeSet::new();
    for name in watch.notes.iter().chain(&watch.output_notes) {
        if !note::valid_name(name) {
            return Err(format!("watch 笔记名无效：{name}"));
        }
        if !names.insert(note_name(name).to_lowercase()) {
            return Err(format!("watch 输入输出不能重复：{name}"));
        }
    }
    if let Some(id) = watch.task_ids.iter().find(|id| !task::safe(id)) {
        return Err(format!("watch 任务编号无效：{id}"));
    }
    Ok(())
}

fn note_version(data: &Path, name: &str, required: bool) -> Result<Option<String>, String> {
    let notes = data.join("notes");
    let path = notes.join(format!("{}.md", note_name(name)));
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() => {
            let (_, text) = note::read_note(&notes, name)?;
            Ok(Some(sha256_hex(text.as_bytes())))
        }
        Ok(_) => Err(format!("观察笔记不是普通文件：{name}")),
        Err(error) if !required && error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("读取观察笔记 {name}：{error}")),
    }
}

pub(crate) fn input_version(data: &Path, def: &CronDef, watch: &Watch) -> Result<String, String> {
    validate(watch)?;
    let mut inputs = BTreeMap::new();
    for id in &watch.task_ids {
        let rec = task::cron_input(data, id)?;
        let status = control::effective(rec.status.as_str(), &rec.result, Some(&rec));
        inputs.insert(
            id,
            json!({
                "status": status, "deleted": rec.deleted, "runner": rec.runner,
                "result": rec.result, "acceptance": rec.acceptance,
                "acceptance_result": rec.acceptance_result,
                "acceptance_stale": rec.acceptance_stale,
                "verification_rejected_checks": rec.verification_rejected_checks,
                "confirmation": rec.confirmation,
                "delivery_job": rec.delivery_job,
            }),
        );
    }
    let mut notes = BTreeMap::new();
    for name in &watch.notes {
        notes.insert(note_name(name), note_version(data, name, true)?);
    }
    let snapshot = json!({"tasks":inputs, "notes":notes, "template":def.card});
    Ok(sha256_hex(snapshot.to_string().as_bytes()))
}

pub(crate) fn should_review(
    runs: &[CronRun],
    input_version: &str,
    now: i64,
    recheck_minutes: u32,
) -> bool {
    let last = runs.iter().rev().find(|run| {
        run.trigger != Trigger::Dry
            && run.status.observed()
            && !run.job_id.is_empty()
            && !run.input_version.is_empty()
    });
    last.is_none_or(|run| {
        run.input_version != input_version
            || (recheck_minutes > 0
                && now.saturating_sub(run.fired_at) >= i64::from(recheck_minutes) * 60_000)
    })
}

pub(crate) fn output_versions(
    data: &Path,
    watch: &Watch,
) -> Result<BTreeMap<String, Option<String>>, String> {
    watch
        .output_notes
        .iter()
        .map(|name| {
            Ok((
                note_name(name).to_string(),
                note_version(data, name, false)?,
            ))
        })
        .collect()
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Checked,
    NoChange,
    Progress,
    Blocked,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecheckReport {
    signature: String,
    verdict: LessonVerdict,
    evidence: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Report {
    kind: Kind,
    reason: String,
    evidence: String,
    next_step: Option<String>,
    task_id: Option<String>,
    note: Option<String>,
    #[serde(default)]
    lessons: Vec<LessonCandidate>,
    #[serde(default)]
    lesson_rechecks: Vec<RecheckReport>,
}

pub(crate) struct Settlement {
    pub(crate) status: RunStatus,
    pub(crate) reason: String,
    pub(crate) lessons: Vec<LessonCandidate>,
    pub(crate) lesson_rechecks: Vec<LessonRecheck>,
}

fn short_line(field: &str) -> bool {
    !field.trim().is_empty() && field.len() <= 400 && !field.chars().any(char::is_control)
}

fn validate_lessons(run: &CronRun, report: &Report) -> Result<(), String> {
    if report.lessons.is_empty() {
        return Ok(());
    }
    if run.trigger == Trigger::Dry || run.sigs.is_empty() {
        return Err("仅正式自愈签名复盘可以提交候选经验".into());
    }
    if !matches!(report.kind, Kind::Checked | Kind::Progress) {
        return Err("只有完成核对或有交付回执的自愈复盘可以提交候选经验".into());
    }
    if report.lessons.len() > run.sigs.len() {
        return Err("每个本轮签名最多提交一条候选经验".into());
    }
    let mut seen = BTreeSet::new();
    for lesson in &report.lessons {
        if !run.sigs.contains(&lesson.signature) || !seen.insert(&lesson.signature) {
            return Err("候选经验必须引用本轮完整去重键，且不能重复".into());
        }
        for field in [&lesson.applies_when, &lesson.recommendation, &lesson.verify] {
            if !short_line(field) {
                return Err("候选经验的适用条件、建议、复验方法必须各为一行，1–400 字节".into());
            }
        }
    }
    Ok(())
}

fn build_rechecks(run: &CronRun, report: &Report) -> Result<Vec<LessonRecheck>, String> {
    if report.lesson_rechecks.is_empty() {
        return Ok(Vec::new());
    }
    if run.trigger == Trigger::Dry || !matches!(report.kind, Kind::Checked | Kind::Progress) {
        return Err("只有正式完成的自愈核对可以提交经验复验".into());
    }
    let mut seen = BTreeSet::new();
    report
        .lesson_rechecks
        .iter()
        .map(|recheck| {
            let source_run = run
                .lesson_sources
                .get(&recheck.signature)
                .filter(|_| run.sigs.contains(&recheck.signature))
                .ok_or("经验复验必须引用本轮有召回候选的完整去重键")?;
            if !seen.insert(&recheck.signature) {
                return Err("同一签名的经验复验不能重复".into());
            }
            if !short_line(&recheck.evidence) {
                return Err("经验复验依据必须为一行，1–400 字节".into());
            }
            Ok(LessonRecheck {
                signature: recheck.signature.clone(),
                source_run: source_run.clone(),
                verdict: recheck.verdict,
                evidence: recheck.evidence.trim().to_string(),
            })
        })
        .collect()
}

pub(crate) fn settle(data: &Path, run: &CronRun, text: &str) -> Result<Settlement, String> {
    let text = text.trim();
    if text.len() > 16_000 {
        return Err("定时结论超过 16000 字节".into());
    }
    let report: Report =
        crate::parse_model_report(text).map_err(|error| format!("定时结论格式无效：{error}"))?;
    let meaningful = |s: &str| !s.trim().is_empty() && s.len() <= 4000;
    let next = report.next_step.as_deref().unwrap_or("").trim();
    if !meaningful(&report.reason)
        || !meaningful(&report.evidence)
        || (!next.is_empty() && !meaningful(next))
        || (matches!(report.kind, Kind::Progress | Kind::Blocked) && next.is_empty())
    {
        return Err("定时结论缺少有效的结论、证据或下一步".into());
    }
    validate_lessons(run, &report)?;
    let lesson_rechecks = build_rechecks(run, &report)?;
    let mut receipt = String::new();
    let status = match (report.kind, report.task_id, report.note) {
        (Kind::Checked, None, None) => RunStatus::Checked,
        (Kind::NoChange, None, None) => RunStatus::NoChange,
        (Kind::Blocked, None, None) => RunStatus::Blocked,
        (Kind::Progress, _, _) if run.trigger == Trigger::Dry => {
            return Err("试跑不能记为业务推进".into());
        }
        (Kind::Progress, Some(id), None) => {
            let record = task::cron_input(data, &id)?;
            if record.deleted
                || record.created_ms < run.fired_at.max(0) as u64
                || !task::cron_write_receipt(data, &run.job_id, Some(&id), None)
            {
                return Err("推进缺少本轮成功建卡回执及新卡快照".into());
            }
            receipt = format!("\n已核对：新任务 {id}（不代表任务验收通过）");
            RunStatus::Progress
        }
        (Kind::Progress, None, Some(name)) => {
            let before = run
                .output_versions
                .get(note_name(&name))
                .ok_or("推进所报笔记未配置为业务输出")?;
            let after = note_version(data, &name, true)?;
            if before == &after || !task::cron_write_receipt(data, &run.job_id, None, Some(&name)) {
                return Err("推进缺少本轮笔记写入回执或内容未变化".into());
            }
            receipt = format!("\n已核对：业务输出笔记 {name}");
            RunStatus::Progress
        }
        _ => return Err("只有推进结论允许并且必须提供一项交付回执".into()),
    };
    let mut reason = format!("{}\n证据：{}", report.reason.trim(), report.evidence.trim());
    if !next.is_empty() {
        reason.push_str(&format!("\n下一步：{next}"));
    }
    reason.push_str(&receipt);
    Ok(Settlement {
        status,
        reason,
        lessons: report.lessons,
        lesson_rechecks,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fenced_finding_is_checked_without_advancing_the_task() {
        let run = CronRun {
            sigs: vec!["sig".into()],
            ..Default::default()
        };
        let report = json!({
            "kind": "checked", "reason": "重复超时", "evidence": "两次都在同一步失败",
            "lessons": [{
                "signature":"sig", "applies_when":"同一步超时",
                "recommendation":"核对配置", "verify":"重跑相同输入"
            }]
        });
        let settled = settle(Path::new("."), &run, &format!("```json\n{report}\n```")).unwrap();
        assert_eq!(settled.status, RunStatus::Checked);
        assert_eq!(settled.lessons[0].signature, "sig");
    }

    #[test]
    fn recheck_rejects_unrecalled_keys_and_model_selected_sources() {
        let run = CronRun {
            sigs: vec!["sig@repeat".into(), "other".into()],
            lesson_sources: BTreeMap::from([("sig@repeat".into(), "source-run".into())]),
            ..Default::default()
        };
        let candidate =
            json!({"signature":"sig@repeat","verdict":"inconclusive","evidence":"缺少对照"});
        let mut unrecalled = candidate.clone();
        unrecalled["signature"] = json!("other");
        let mut replaced_source = candidate.clone();
        replaced_source["source_run"] = json!("invented");
        for (rechecks, expected) in [
            (json!([unrecalled]), "有召回候选"),
            (json!([candidate, candidate]), "不能重复"),
            (json!([replaced_source]), "unknown field"),
        ] {
            let body = json!({
                "kind":"checked","reason":"结论","evidence":"依据","lesson_rechecks":rechecks
            });
            let error = settle(Path::new("."), &run, &body.to_string())
                .err()
                .unwrap();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[test]
    fn candidate_requires_a_completed_non_dry_review_and_its_exact_key() {
        let run = CronRun {
            sigs: vec!["sig@repeat".into(), "other".into()],
            ..Default::default()
        };
        let candidate = json!({
            "signature":"sig@repeat","applies_when":"识别到同一错误",
            "recommendation":"核对配置","verify":"重跑相同输入"
        });
        let report = |kind, lessons| {
            json!({"kind":kind,"reason":"结论","evidence":"依据","lessons":lessons}).to_string()
        };
        let mut wrong_key = candidate.clone();
        wrong_key["signature"] = json!("sig");
        let mut missing_check = candidate.clone();
        missing_check["verify"] = json!(" ");
        for (run, body, expected) in [
            (
                CronRun {
                    trigger: Trigger::Dry,
                    ..run.clone()
                },
                report("checked", json!([candidate])),
                "仅正式自愈",
            ),
            (
                CronRun::default(),
                report("checked", json!([candidate])),
                "仅正式自愈",
            ),
            (
                run.clone(),
                report("no_change", json!([candidate])),
                "只有完成核对",
            ),
            (
                run.clone(),
                report("checked", json!([wrong_key])),
                "完整去重键",
            ),
            (
                run.clone(),
                report("checked", json!([candidate, candidate])),
                "不能重复",
            ),
            (run, report("checked", json!([missing_check])), "复验方法"),
        ] {
            let error = settle(Path::new("."), &run, &body).err().unwrap();
            assert!(error.contains(expected), "{error}");
        }
    }
}
