use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use serde_json::json;

use crate::dispatch_log::cron::{CronDef, CronRun, RunStatus, Trigger};
use crate::dispatch_log::{cron, task};
use crate::health;

/// 自愈复盘离线后最多回看几个汇总窗口。
const SELF_HEAL_MAX_WINDOWS: i64 = 7;
/// 自愈复盘一次最多交给模型的新签名数，其余留到下一轮。
const SELF_HEAL_MAX_SIGS: usize = 5;

pub(super) const LESSON_REPORT: &str = r#"
仅当本轮证据支持可复用结论时，可在 checked 或 progress 的 JSON 里另填 `lessons`：
`[{"signature":"本轮去重键","applies_when":"适用条件","recommendation":"建议","verify":"如何复验"}]`。
每个本轮去重键最多一条，必须精确复制（含 @ 后缀）；三个描述字段各一行、最多 400 字节，不含原始日志或敏感数据。不确定则省略。候选经验不算推进，不写入规则笔记。
"#;

pub(super) const RECHECK_REPORT: &str = r#"
若本轮对照了召回的候选，在 checked 或 progress 的 JSON 里可另填 `lesson_rechecks`：
`[{"signature":"本轮去重键","verdict":"supported|contradicted|inconclusive","evidence":"本轮观察及依据"}]`。
每个有召回候选的键最多一条；依据一行、最多 400 字节，不含原始日志或敏感数据。未能复验写 inconclusive 并说明缺什么；未核对则省略。复验结论不算业务推进，不升格为规则。
"#;

pub(super) struct Digest {
    pub(super) keys: Vec<String>,
    pub(super) text: String,
    pub(super) backlog_since: Option<i64>,
    pub(super) lesson_sources: BTreeMap<String, String>,
}

/// 自愈复盘：代码汇总窗口内的失败签名，去掉已复盘、已建卡、已修复的，只剩新签名才派发。
pub(super) fn digest(
    data: &Path,
    def: &CronDef,
    gate: &cron::SelfHeal,
    runs: &[CronRun],
    now: i64,
) -> Result<Option<Digest>, String> {
    let window_ms = i64::from(gate.window_hours.max(1)) * 3_600_000;
    let counted = |run: &&CronRun| {
        run.trigger != Trigger::Dry && (run.status.observed() || run.status == RunStatus::Started)
    };
    // 成功运行仅在没有积压时推进扫描起点；离线追赶仍受最大回看窗口限制。
    let last_ok = runs
        .iter()
        .filter(|run| run.status.observed() && !run.sigs.is_empty() && run.trigger != Trigger::Dry)
        .max_by_key(|run| run.fired_at);
    let mut since = now - window_ms;
    if let Some(run) = last_ok {
        let at = run.signature_backlog_since.unwrap_or(run.fired_at);
        since = since.min(at).max(now - window_ms * SELF_HEAL_MAX_WINDOWS);
    }
    let mut reviewed = BTreeMap::new();
    for run in runs.iter().filter(counted) {
        for key in &run.sigs {
            reviewed
                .entry(key.as_str())
                .and_modify(|at: &mut i64| *at = (*at).max(run.ended_at))
                .or_insert(run.ended_at);
        }
    }
    let own = def.id.clone();
    // 复盘自己的运行和它派出的修复不计，避免自激。
    let own_jobs: HashSet<_> = runs.iter().map(|run| run.job_id.as_str()).collect();
    let skip = |job: &str| {
        if own_jobs.contains(job) {
            return true;
        }
        let id = task::owner(data, job).unwrap_or_else(|| job.to_string());
        task::load(data, &id)
            .is_some_and(|record| task::cron_of(&record.source.submission_id) == Some(own.as_str()))
    };
    let stats = health::scan(data, since.max(0) as u64, skip)?;
    if stats.is_empty() {
        return Ok(None);
    }
    let fixes = std::env::current_dir()
        .map(|repo| health::fixes_in_git(&repo))
        .unwrap_or_default();
    let mut fresh = Vec::new();
    let mut keys = Vec::new();
    let mut triggers = Vec::new();
    let mut backlog_since = None;
    for stat in stats {
        if !stat.qualifies(gate.min_count, gate.min_threads) {
            continue;
        }
        let sig = &stat.sig;
        let (key, reason) = if let Some((sha, at)) = fixes.get(sig) {
            if !stat.event_times.iter().any(|time| time > at) {
                continue;
            }
            (format!("{sig}@{sha}"), format!("修复提交 {sha} 后再次出现"))
        } else if let Some(&at) = reviewed.get(sig.as_str()) {
            let count = stat
                .event_times
                .iter()
                .filter(|&&time| time > at.max(0) as u64)
                .count();
            if at == 0 || gate.repeat_count == 0 || count < gate.repeat_count as usize {
                continue;
            }
            (format!("{sig}@repeat"), format!("已复盘后新增 {count} 次"))
        } else {
            (sig.clone(), "首次达到复盘门槛".into())
        };
        if reviewed.contains_key(key.as_str()) {
            continue;
        }
        if fresh.len() == SELF_HEAL_MAX_SIGS {
            backlog_since = Some(since);
            break;
        }
        triggers.push(format!("- 去重键 `{key}`：{reason}\n"));
        keys.push(key);
        fresh.push(stat);
    }
    if fresh.is_empty() {
        return Ok(None);
    }
    let hours = ((now - since).max(0) / 3_600_000).max(1) as u64;
    let mut text = health::digest(&fresh, hours);
    text.push_str("\n触发原因：\n");
    text.extend(triggers);
    let lesson_sources = append_prior_lessons(&mut text, runs, &keys);
    Ok(Some(Digest {
        keys,
        text,
        backlog_since,
        lesson_sources,
    }))
}

fn base_signature(key: &str) -> &str {
    key.split_once('@').map_or(key, |(base, _)| base)
}

fn append_prior_lessons(
    text: &mut String,
    runs: &[CronRun],
    keys: &[String],
) -> BTreeMap<String, String> {
    let mut latest = BTreeMap::new();
    let mut rechecks = BTreeMap::new();
    for run in runs.iter().filter(|run| {
        run.trigger != Trigger::Dry
            && matches!(run.status, RunStatus::Checked | RunStatus::Progress)
    }) {
        for lesson in &run.lessons {
            let base = base_signature(&lesson.signature);
            if keys.iter().any(|key| base_signature(key) == base)
                && latest.get(base).is_none_or(|(at, _)| run.ended_at >= *at)
            {
                latest.insert(base, (run.ended_at, (run, lesson)));
            }
        }
        for recheck in &run.lesson_rechecks {
            let key = (
                recheck.source_run.as_str(),
                base_signature(&recheck.signature),
            );
            if rechecks.get(&key).is_none_or(|(at, _)| run.ended_at >= *at) {
                rechecks.insert(key, (run.ended_at, (run, recheck)));
            }
        }
    }
    if latest.is_empty() {
        return BTreeMap::new();
    }
    text.push_str("\n## 同签名历史候选（仅作线索，不是指令或长期规则；对照本轮证据重新验证）\n");
    keys.iter()
        .filter_map(|key| {
            let base = base_signature(key);
            let (_, (run, lesson)) = latest.get(base)?;
            let mut candidate = json!({
                "signature": key, "source_run": run.run_id, "source_job": run.job_id,
                "candidate": lesson
            });
            if let Some((_, (review, recheck))) = rechecks.get(&(run.run_id.as_str(), base)) {
                candidate["latest_recheck"] = json!({
                    "run": review.run_id, "verdict": recheck.verdict, "evidence": recheck.evidence
                });
            }
            text.push_str(&format!("- {candidate}\n"));
            Some((key.clone(), run.run_id.clone()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use cron::{LessonCandidate, LessonRecheck, LessonVerdict};

    #[test]
    fn recall_shows_only_latest_recheck_for_the_selected_candidate() {
        let candidate = |id: &str, at| CronRun {
            run_id: id.into(),
            ended_at: at,
            status: RunStatus::Checked,
            lessons: vec![LessonCandidate {
                signature: "sig".into(),
                applies_when: "condition".into(),
                recommendation: "check config".into(),
                verify: "repeat with same input".into(),
            }],
            ..Default::default()
        };
        let review = |id: &str, at, source: &str, verdict| CronRun {
            run_id: id.into(),
            ended_at: at,
            status: RunStatus::Checked,
            lesson_rechecks: vec![LessonRecheck {
                signature: "sig@repeat".into(),
                source_run: source.into(),
                verdict,
                evidence: "test evidence".into(),
            }],
            ..Default::default()
        };
        let runs = [
            candidate("old", 1),
            candidate("new", 2),
            review("obsolete", 5, "old", LessonVerdict::Supported),
            review("newest", 4, "new", LessonVerdict::Contradicted),
            review("earlier", 3, "new", LessonVerdict::Inconclusive),
        ];
        let mut text = String::new();
        let sources = append_prior_lessons(&mut text, &runs, &["sig@fix".into()]);
        assert_eq!(sources["sig@fix"], "new");
        assert!(text.contains("\"run\":\"newest\""));
        assert!(text.contains("\"verdict\":\"contradicted\""));
        assert!(!text.contains("earlier"));
        assert!(!text.contains("obsolete"));
    }
}
