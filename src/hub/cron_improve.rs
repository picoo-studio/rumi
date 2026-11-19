use std::collections::BTreeSet;
use std::path::{Component, Path};

use serde::Deserialize;

use crate::jobs::cron::{CardTemplate, CronDef, CronRun};
use crate::jobs::task::{self, SourceKind, TaskKind, TaskRecord, TaskSource, TaskStatus};

pub(super) const OUTPUT_CONTRACT: &str = "\
复盘若产出修复提案，在终稿另起一行输出 RUMI_PROPOSALS 后接单行 JSON 数组；无提案可省略。
每项格式：{\"action\":\"fix\",\"card\":{\"title\":\"标题\",\"goal\":\"具体修复目标\",\"kind\":\"code或doc\",\"scope_note\":\"领地\",\"no_go\":[],\"acceptance\":[\"验收原文\"],\"steps\":[]},\"files\":[\"相对文件路径\"],\"territories\":[\"领地\"],\"checks\":[{\"type\":\"test或cmd\",\"text\":\"验收原文\",\"how\":\"定向命令\"}],\"product_decision\":false,\"large_change\":false}。
仅 fix 建卡；只读核对/续审用 action=review，不产生任务。禁止为本次复盘生成续审链。
G1=单领地且≤2文件或纯 agents/*.md 文案，并有逐项 cmd/test 验收；产品取舍、大改、跨模块均为 G2。
Hub 单次收口、去重后建 planned；G2 标记待人审，不自动执行、合入或恢复用户 blocked 任务。\n";

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Fix,
    Review,
}

#[derive(Deserialize)]
struct Check {
    #[serde(rename = "type")]
    kind: String,
    text: String,
    how: String,
}

#[derive(Deserialize)]
struct Proposal {
    action: Action,
    card: CardTemplate,
    files: Vec<String>,
    territories: Vec<String>,
    checks: Vec<Check>,
    #[serde(default)]
    product_decision: bool,
    #[serde(default)]
    large_change: bool,
}

fn files(proposal: &Proposal) -> Result<BTreeSet<String>, String> {
    proposal
        .files
        .iter()
        .map(|file| {
            let path = Path::new(file.trim());
            if path.as_os_str().is_empty()
                || path
                    .components()
                    .any(|part| !matches!(part, Component::Normal(_)))
            {
                return Err("提案文件必须是仓库内相对路径".into());
            }
            Ok(path.to_string_lossy().into_owned())
        })
        .collect()
}

fn is_g1(proposal: &Proposal, files: &BTreeSet<String>) -> bool {
    let territories: BTreeSet<_> = proposal
        .territories
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    let agents_only = proposal.card.kind == "doc"
        && !files.is_empty()
        && files
            .iter()
            .all(|file| file.starts_with("agents/") && file.ends_with(".md"));
    !proposal.product_decision
        && !proposal.large_change
        && (agents_only || (territories.len() == 1 && (1..=2).contains(&files.len())))
        && proposal.card.acceptance.iter().all(|text| {
            proposal.checks.iter().any(|check| {
                check.text == *text
                    && matches!(check.kind.as_str(), "cmd" | "test")
                    && !check.how.trim().is_empty()
            })
        })
}

pub(super) fn create(
    data: &Path,
    def: &CronDef,
    run: &CronRun,
    source: &TaskRecord,
    now: u64,
) -> Result<Vec<String>, String> {
    let mut proposals = Vec::new();
    for line in source.result.lines() {
        if let Some(json) = line.trim().strip_prefix("RUMI_PROPOSALS ") {
            proposals.extend(
                serde_json::from_str::<Vec<Proposal>>(json)
                    .map_err(|error| format!("提案格式不对：{error}"))?,
            );
        }
    }
    let mut records = Vec::new();
    for proposal in proposals {
        if matches!(proposal.action, Action::Review) {
            continue;
        }
        let card = &proposal.card;
        if def.created_by.from.trim().is_empty()
            || card.title.trim().is_empty()
            || card.goal.trim().is_empty()
            || card.scope_note.trim().is_empty()
            || card.acceptance.is_empty()
            || card.acceptance.iter().any(|text| text.trim().is_empty())
        {
            return Err("修复提案缺少提出人、标题、目标、范围或验收".into());
        }
        let files = files(&proposal)?;
        // Stable across runs; a terminal/deleted card remains a deduplication tombstone.
        let key = serde_json::to_vec(&(
            def.created_by.from.trim(),
            card.goal.split_whitespace().collect::<Vec<_>>().join(" "),
            &files,
        ))
        .map_err(|error| error.to_string())?;
        let id = format!("improve-{}", crate::jobs::archive_clean::sha256_hex(&key));
        if task::load(data, &id).is_some()
            || records.iter().any(|record: &TaskRecord| record.id == id)
        {
            continue;
        }
        let g1 = is_g1(&proposal, &files);
        let mut no_go = card.no_go.clone();
        no_go.push("不自动合入代码；不自动恢复用户 blocked 任务；不生成复盘续审任务".into());
        if !g1 {
            no_go.push("G2：待人审，未经明确授权不得启动实施".into());
        }
        let mut repair_card = card.clone();
        repair_card.no_go = no_go.clone();
        let mut goal = super::render_card_text(
            &CronDef {
                card: repair_card,
                ..def.clone()
            },
            run,
            false,
        );
        for check in &proposal.checks {
            goal.push_str(&format!("\n验收方式：{} — {}", check.text, check.how));
        }
        records.push(TaskRecord {
            id,
            title: card.title.clone(),
            original_request: goal.clone(),
            goal,
            source: TaskSource {
                kind: SourceKind::Cron,
                from: def.created_by.from.clone(),
                submission_id: format!("cron:{}:{}:improve", def.id, run.run_id),
            },
            status: TaskStatus::Planned,
            kind: TaskKind::Planned,
            scope: source.scope.clone(),
            runner: source.runner.clone(),
            priority: task::infer_priority(&card.goal),
            resources: files.into_iter().collect(),
            scope_note: card.scope_note.clone(),
            no_go,
            acceptance: card.acceptance.clone(),
            refs: vec![source.id.clone(), run.run_id.clone()],
            steps: card
                .steps
                .iter()
                .map(|step| crate::protocol::TaskStep {
                    n: step.n,
                    title: step.title.clone(),
                    summary: format!(
                        "{}；验收：{}；依赖：{:?}",
                        step.target, step.check, step.deps
                    ),
                    ..Default::default()
                })
                .collect(),
            result: if g1 {
                "G1：待开始"
            } else {
                "G2：待人审"
            }
            .into(),
            created_ms: now,
            updated_ms: now,
            ..Default::default()
        });
    }
    let mut ids = Vec::new();
    for record in records {
        task::save(data, &record).map_err(|error| format!("修复任务保存失败：{error}"))?;
        ids.push(record.id);
    }
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::cron::{CreatedBy, RunStatus, Trigger};
    use serde_json::{json, Value};

    fn proposal() -> Value {
        json!({
            "action": "fix",
            "card": {
                "title": "修复虚构灯塔计数",
                "goal": "虚构灯塔不重复计数",
                "kind": "code",
                "scope_note": "fiction/lighthouse",
                "acceptance": ["虚构计数正确"],
                "steps": [{"n": 1, "title": "修正计数", "target": "fiction/lighthouse.rs", "check": "cargo test fictional_counter", "dry": true}]
            },
            "files": ["fiction/lighthouse.rs"],
            "territories": ["fiction/lighthouse"],
            "checks": [{"type": "test", "text": "虚构计数正确", "how": "cargo test fictional_counter"}]
        })
    }

    fn fixture() -> (CronDef, CronRun, TaskRecord) {
        let def = CronDef {
            id: "c-fictional-beacon".into(),
            created_by: CreatedBy {
                from: "fictional-owner".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let run = CronRun {
            cron_id: def.id.clone(),
            run_id: "r-fictional".into(),
            task_id: "fictional-review".into(),
            status: RunStatus::Started,
            ..Default::default()
        };
        let source = TaskRecord {
            id: run.task_id.clone(),
            scope: "room".into(),
            runner: "fictional-worker".into(),
            status: TaskStatus::Done,
            ..Default::default()
        };
        (def, run, source)
    }

    #[test]
    fn cron_improve_deduplicates_planned_across_runs_and_deleted_cards() {
        let data = crate::test_util::scratch();
        let (def, mut run, mut source) = fixture();
        source.result = format!("RUMI_PROPOSALS {}", json!([proposal(), proposal()]));
        let ids = create(&data, &def, &run, &source, 42).unwrap();
        assert_eq!(ids.len(), 1);
        let mut record = task::load(&data, &ids[0]).unwrap();
        assert_eq!(record.status, TaskStatus::Planned);
        assert_eq!(record.source.from, "fictional-owner");
        assert_eq!(record.runner, "fictional-worker");
        assert_eq!(record.acceptance, vec!["虚构计数正确"]);
        assert_eq!(record.resources, vec!["fiction/lighthouse.rs"]);
        assert_eq!(record.steps.len(), 1);
        assert!(record.goal.contains("cargo test fictional_counter"));
        assert!(record.goal.contains("不自动合入"));
        assert!(record.result.starts_with("G1"));
        run.run_id = "r-fictional-next".into();
        record.deleted = true;
        task::save(&data, &record).unwrap();
        assert!(create(&data, &def, &run, &source, 43).unwrap().is_empty());
        assert_eq!(task::load(&data, &ids[0]).unwrap(), record);
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn cron_improve_g2_never_queued_and_agents_docs_are_g1() {
        let data = crate::test_util::scratch();
        let (def, run, mut source) = fixture();
        let mut variants = Vec::new();
        for field in [
            "product_decision",
            "large_change",
            "files",
            "territories",
            "checks",
        ] {
            let mut item = proposal();
            item["card"]["goal"] = json!(format!("虚构取舍 {field}"));
            item[field] = match field {
                "files" => json!(["fiction/a.rs", "fiction/b.rs", "fiction/c.rs"]),
                "territories" => json!(["fiction/one", "fiction/two"]),
                "checks" => json!([]),
                _ => json!(true),
            };
            variants.push(item);
        }
        source.result = format!("RUMI_PROPOSALS {}", json!(variants));
        let ids = create(&data, &def, &run, &source, 42).unwrap();
        assert_eq!(ids.len(), 5);
        for id in ids {
            let record = task::load(&data, &id).unwrap();
            assert_eq!(record.status, TaskStatus::Planned);
            assert_eq!(record.result, "G2：待人审");
            assert!(record.goal.contains("未经明确授权不得启动实施"));
            assert!(record.pending.is_empty());
            assert!(record.jobs.is_empty());
        }
        let mut docs = proposal();
        docs["card"]["kind"] = json!("doc");
        docs["files"] = json!(["agents/fable.md", "agents/myth.md", "agents/tale.md"]);
        docs["territories"] = json!([]);
        source.result = format!("RUMI_PROPOSALS {}", json!([docs]));
        let ids = create(&data, &def, &run, &source, 43).unwrap();
        assert!(task::load(&data, &ids[0]).unwrap().result.starts_with("G1"));
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn cron_improve_refresh_single_close_without_review_chain() {
        let data = crate::test_util::scratch();
        let hub = super::super::start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        let (mut def, run, mut source) = fixture();
        let mut review = proposal();
        review["action"] = json!("review");
        source.result = format!("RUMI_PROPOSALS {}", json!([proposal(), review]));
        task::save(&data, &source).unwrap();
        let source = task::load(&data, &source.id).unwrap();
        def.runs.push(run);
        let mut inner = hub.inner.lock().await;
        assert!(inner.cron_refresh(&mut def, 42));
        assert_eq!(def.runs[0].status, RunStatus::Ok);
        assert!(!inner.cron_refresh(&mut def, 43));
        let records = task::list(&data);
        assert_eq!(records.len(), 2);
        let repair = records.iter().find(|r| r.id != source.id).unwrap();
        assert!(repair.pending.is_empty());
        assert!(repair.jobs.is_empty());
        assert!(!repair.goal.contains("RUMI_PROPOSALS"));
        assert!(!repair.goal.contains("dry-run"));
        assert_eq!(task::load(&data, &source.id).unwrap(), source);

        for (trigger, status) in [
            (Trigger::Dry, TaskStatus::Done),
            (Trigger::Manual, TaskStatus::Failed),
            (Trigger::Manual, TaskStatus::Blocked),
        ] {
            let (mut def, mut run, mut source) = fixture();
            source.result = "RUMI_PROPOSALS invalid-json".into();
            source.status = status;
            task::save(&data, &source).unwrap();
            run.trigger = trigger;
            def.runs.push(run);
            inner.cron_refresh(&mut def, 44);
            assert_eq!(task::list(&data).len(), 2);
            if status == TaskStatus::Blocked {
                assert_eq!(def.runs[0].status, RunStatus::Started);
            }
        }
        let (mut def, run, mut source) = fixture();
        source.result = "RUMI_PROPOSALS invalid-json".into();
        task::save(&data, &source).unwrap();
        def.runs.push(run);
        assert!(inner.cron_refresh(&mut def, 45));
        assert_eq!(def.runs[0].status, RunStatus::Failed);
        assert!(def.runs[0].reason.contains("提案格式不对"));
        assert!(!inner.cron_refresh(&mut def, 46));
        drop(inner);
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn cron_improve_invalid_proposal_does_not_partially_create() {
        let data = crate::test_util::scratch();
        let (def, run, mut source) = fixture();
        let mut invalid = proposal();
        invalid["files"] = json!(["../outside.rs"]);
        source.result = format!("RUMI_PROPOSALS {}", json!([proposal(), invalid]));
        assert!(create(&data, &def, &run, &source, 42).is_err());
        assert!(task::list(&data).is_empty());
        std::fs::remove_dir_all(data).unwrap();
    }
}
