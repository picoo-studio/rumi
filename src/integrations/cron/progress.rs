use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::Deserialize;
use serde_json::json;

use crate::agent::tools::note;
use crate::integrations::cron::{CronDef, CronRun, RunStatus, Trigger, Watch};
use crate::ledger::task;
use crate::sha256_hex;

pub(crate) fn append_report(text: &mut String, run: &CronRun) {
    crate::prompts::cron::append_report(text, run);
}

pub(crate) fn note_name(name: &str) -> &str {
    name.strip_suffix(".md").unwrap_or(name)
}

pub(crate) fn validate(watch: &Watch) -> Result<(), String> {
    if !watch.follow_latest_task
        && watch.task_ids.is_empty()
        && watch.notes.is_empty()
        && watch.recheck_minutes == 0
    {
        return Err("watch 需要至少一个输入，或设置 follow_latest_task / recheck_minutes".into());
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

pub(crate) fn watched_tasks<'a>(watch: &'a Watch, runs: &'a [CronRun]) -> BTreeSet<&'a str> {
    let mut ids: BTreeSet<_> = watch.task_ids.iter().map(String::as_str).collect();
    if watch.follow_latest_task {
        if let Some(run) = runs.iter().rev().find(|run| {
            run.status == RunStatus::Progress
                && run.trigger != Trigger::Dry
                && !run.job_id.is_empty()
                && !run.task_id.is_empty()
        }) {
            ids.insert(&run.task_id);
        }
    }
    ids
}

pub(crate) fn input_version(
    data: &Path,
    def: &CronDef,
    watch: &Watch,
    task_ids: &BTreeSet<&str>,
) -> Result<String, String> {
    let mut inputs = BTreeMap::new();
    for &id in task_ids {
        let rec = task::cron_input(data, id)?;
        let status = rec.status.as_str().to_string();
        inputs.insert(
            id,
            json!({
                "status": status, "deleted": rec.deleted, "runner": rec.runner,
                "result": rec.result,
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
struct Report {
    kind: Kind,
    reason: String,
    evidence: String,
    next_step: Option<String>,
    task_id: Option<String>,
    note: Option<String>,
}

pub(crate) struct Settlement {
    pub(crate) status: RunStatus,
    pub(crate) reason: String,
    pub(crate) task_id: Option<String>,
}

pub(crate) fn settle(data: &Path, run: &CronRun, text: &str) -> Result<Settlement, String> {
    let text = text.trim();
    if text.len() > 16_000 {
        return Err("定时结论超过 16000 字节".into());
    }
    let report: Report = match crate::parse_model_report(text) {
        Ok(report) => report,
        Err(error) => match crate::parse_truncated_model_report::<Report>(text) {
            Some(report) => report,
            None => return Err(format!("定时结论格式无效：{error}")),
        },
    };
    let meaningful = |s: &str| !s.trim().is_empty() && s.len() <= 4000;
    let next = report.next_step.as_deref().unwrap_or("").trim();
    if !meaningful(&report.reason)
        || !meaningful(&report.evidence)
        || (!next.is_empty() && !meaningful(next))
        || (matches!(report.kind, Kind::Progress | Kind::Blocked) && next.is_empty())
    {
        return Err("定时结论缺少有效的结论、证据或下一步".into());
    }
    let mut receipt = String::new();
    let mut task_id = None;
    let status = match (report.kind, report.task_id, report.note) {
        (Kind::Checked, None, None) => RunStatus::Checked,
        (Kind::NoChange, None, None) => RunStatus::NoChange,
        (Kind::Blocked, None, None) => RunStatus::Blocked,
        (Kind::Progress, _, _) if run.trigger == Trigger::Dry => {
            return Err("试跑不能记为业务推进".into());
        }
        (Kind::Progress, id, None) => {
            let recovered = id.is_none();
            let created = task::cron_created_tasks(data, &run.job_id);
            let id = match id {
                Some(id) => id,
                None if created.len() == 1 => created.first().unwrap().clone(),
                None => return Err("推进缺少 task_id，且本轮没有唯一的成功建卡回执".into()),
            };
            let record = task::cron_input(data, &id)?;
            if record.deleted
                || record.created_ms < run.fired_at.max(0) as u64
                || !created.contains(&id)
            {
                return Err("推进缺少本轮成功建卡回执及新卡快照".into());
            }
            receipt = format!("\n已核对：新任务 {id}（不代表任务验收通过）");
            if recovered {
                receipt.push_str("；报告缺少 task_id，已从本轮唯一成功建卡回执补全");
            }
            task_id = Some(id);
            RunStatus::Progress
        }
        (Kind::Progress, None, Some(name)) => {
            let before = run
                .output_versions
                .get(note_name(&name))
                .ok_or("推进所报笔记未配置为业务输出")?;
            let after = note_version(data, &name, true)?;
            if before == &after || !task::cron_note_write_receipt(data, &run.job_id, &name) {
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
        task_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fenced_finding_is_checked_without_advancing_the_task() {
        let run = CronRun::default();
        let report = json!({"kind":"checked","reason":"重复超时","evidence":"两次都在同一步失败"});
        let settled = settle(Path::new("."), &run, &format!("```json\n{report}\n```")).unwrap();
        assert_eq!(settled.status, RunStatus::Checked);
        assert!(settled.reason.contains("两次都在同一步失败"));
    }

    #[test]
    fn prose_then_trailing_json_is_settled_as_checked() {
        let run = CronRun::default();
        // 12-22 23:10 那一轮被判失败的结论原文：自然话 + 末尾同一行 JSON。
        let replayed = "目标1会话已接到并按下一批继续；目标2已从“纯重试”转入选路与静态降级取证，但仍无钉钉表事实源可读。按约束不建业务卡。{\"kind\":\"checked\",\"reason\":\"缺陷仍99条，已推B3；设计验收0/56闭环，仍卡模型构建与表格取证。\",\"evidence\":\"已读两会话及Issue清单；缺陷94待处理、2修复中、3待验证；设计线两次构建失败，37/53-56仅本地改。\",\"next_step\":\"缺陷会话续整批B3；设计会话做静态取证，待平台恢复构建，许倩复核。\"}";
        let settled = settle(Path::new("."), &run, replayed).unwrap();
        assert_eq!(settled.status, RunStatus::Checked);
        assert!(settled.reason.contains("缺陷仍99条"));
        assert!(settled.reason.contains("下一步：缺陷会话续整批B3"));

        // 同样形制：自然话后附 ```json 围栏的结论也能结。
        let same_shape = "另外说明：本轮无新交付。\n```json\n{\"kind\":\"no_change\",\"reason\":\"两目标缺口未变\",\"evidence\":\"会话仍在运行，Issue 清单无变化\",\"next_step\":\"下一轮再核对\"}\n```";
        let settled = settle(Path::new("."), &run, same_shape).unwrap();
        assert_eq!(settled.status, RunStatus::NoChange);
        assert!(settled.reason.contains("两目标缺口未变"));
    }

    #[test]
    fn truncated_closing_brace_is_repaired_but_mid_string_truncation_is_rejected() {
        let run = CronRun::default();
        let full = json!({
            "kind": "no_change",
            "reason": "状态无变化",
            "evidence": "会话仍在运行",
            "next_step": "下一轮再核对"
        })
        .to_string();
        let truncated = &full[..full.len() - 1];
        let settled = settle(Path::new("."), &run, truncated).unwrap();
        assert_eq!(settled.status, RunStatus::NoChange);
        assert!(settled.reason.contains("会话仍在运行"));

        let mid_string = r#"{"kind":"checked","reason":"结论","evidence":"写到一半"#;
        assert!(settle(Path::new("."), &run, mid_string).is_err());
    }

    #[test]
    fn missing_progress_task_id_requires_one_verified_creation_by_this_run() {
        let data = std::env::temp_dir().join(format!(
            "rumi-cron-create-receipt-{}",
            rumi_core::protocol::nid()
        ));
        let mut run = CronRun {
            job_id: "cron-job".into(),
            fired_at: 10,
            ..Default::default()
        };
        let mut report = json!({
            "kind": "progress",
            "reason": "派发任务",
            "evidence": "核对派发",
            "next_step": "等交付"
        });
        for id in ["new-card", "other-card"] {
            task::save(
                &data,
                &task::TaskRecord {
                    id: id.into(),
                    created_ms: 10,
                    ..Default::default()
                },
            )
            .unwrap();
        }
        let create = |job, target, result| {
            task::record_tool_event(&data, job, "管理任务", target, result, "rumi").unwrap();
        };
        create("previous-job", "create new-card", "完成");
        create("cron-job", "create other-card", "失败");
        assert!(settle(&data, &run, &report.to_string()).is_err());
        create("cron-job", "create new-card", "完成");
        let result = settle(&data, &run, &report.to_string()).unwrap();
        assert_eq!(result.status, RunStatus::Progress);
        assert_eq!(result.task_id.as_deref(), Some("new-card"));
        assert!(result.reason.contains("唯一成功建卡回执补全"));

        report["task_id"] = json!("other-card");
        assert!(settle(&data, &run, &report.to_string()).is_err());
        report.as_object_mut().unwrap().remove("task_id");
        run.trigger = Trigger::Dry;
        assert!(settle(&data, &run, &report.to_string()).is_err());
        run.trigger = Trigger::Schedule;
        run.fired_at = 11;
        assert!(settle(&data, &run, &report.to_string()).is_err());
        run.fired_at = 10;
        create("cron-job", "create other-card", "完成");
        assert!(settle(&data, &run, &report.to_string()).is_err());
        std::fs::remove_dir_all(&data).unwrap();
    }
}
