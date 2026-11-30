use std::collections::BTreeSet;
use std::path::{Component, Path};

use serde::Deserialize;

use crate::dispatch_log::cron::{CardTemplate, CronDef, CronRun};
use crate::dispatch_log::task::{self, SourceKind, TaskKind, TaskRecord, TaskSource, TaskStatus};

/// 追加在复盘派发文本末尾的产出契约：Hub 只认这一行格式建修复卡。
pub(super) const OUTPUT_CONTRACT: &str = "\
复盘若产出修复提案，在终稿另起一行输出 RUMI_PROPOSALS 后接单行 JSON 数组；无提案可省略。
每项格式：{\"action\":\"fix\",\"sig\":\"失败签名（针对工具失败签名的提案必填，原样抄写；其他提案留空）\",\"card\":{\"title\":\"标题\",\"goal\":\"具体修复目标\",\"kind\":\"code或doc\",\"scope_note\":\"领地\",\"no_go\":[],\"acceptance\":[\"验收原文\"],\"steps\":[]},\"files\":[\"相对文件路径\"],\"territories\":[\"领地\"],\"checks\":[{\"type\":\"test或cmd\",\"text\":\"验收原文\",\"how\":\"定向命令\"}],\"product_decision\":false,\"large_change\":false}。
仅 fix 建卡；只读核对/续审用 action=review，不产生任务。禁止为本次复盘生成续审链。
G1=单领地且≤2文件或纯 agents/*.md 文案，并有逐项 cmd/test 验收；产品取舍、大改、跨模块均为 G2。
带失败签名的 G1 由 Hub 直接派给执行者开工；其余去重后建 planned，G2 标记待人审，不自动执行、合入或恢复用户 blocked 任务。\n";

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
        let id = format!(
            "improve-{}",
            crate::dispatch_log::archive_clean::sha256_hex(&key)
        );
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
                .map(|step| rumi_core::protocol::TaskStep {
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
