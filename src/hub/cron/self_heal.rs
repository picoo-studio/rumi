use std::collections::HashSet;
use std::path::Path;

use crate::dispatch_log::cron::{CronDef, CronRun, RunStatus, Trigger};
use crate::dispatch_log::{cron, task};
use crate::health;

/// 自愈复盘离线后最多回看几个汇总窗口。
const SELF_HEAL_MAX_WINDOWS: i64 = 7;
/// 自愈复盘一次最多交给模型的新签名数，其余留到下一轮。
const SELF_HEAL_MAX_SIGS: usize = 5;

/// 自愈复盘：代码汇总窗口内的失败签名，去掉已复盘、已建卡、已修复的，只剩新签名才派发。
pub(super) fn digest(
    data: &Path,
    def: &CronDef,
    gate: &cron::SelfHeal,
    runs: &[CronRun],
    now: i64,
) -> Result<Option<(Vec<String>, String)>, String> {
    let window_ms = i64::from(gate.window_hours.max(1)) * 3_600_000;
    let counted = |run: &&CronRun| {
        run.trigger != Trigger::Dry && (run.status.observed() || run.status == RunStatus::Started)
    };
    // 离线错过的时段也要覆盖：从上次成功运行算起，最多回看 SELF_HEAL_MAX_WINDOWS 个窗口。
    let last_ok = runs
        .iter()
        .filter(|run| run.status.observed() && !run.sigs.is_empty() && run.trigger != Trigger::Dry)
        .map(|run| run.fired_at)
        .max();
    let mut since = now - window_ms;
    if let Some(at) = last_ok {
        since = since.min(at).max(now - window_ms * SELF_HEAL_MAX_WINDOWS);
    }
    let mut reviewed = std::collections::BTreeMap::new();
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
        triggers.push(format!("- {sig}：{reason}\n"));
        keys.push(key);
        fresh.push(stat);
        if fresh.len() == SELF_HEAL_MAX_SIGS {
            break;
        }
    }
    if fresh.is_empty() {
        return Ok(None);
    }
    let hours = ((now - since).max(0) / 3_600_000).max(1) as u64;
    let mut digest = health::digest(&fresh, hours);
    digest.push_str("\n触发原因：\n");
    digest.extend(triggers);
    Ok(Some((keys, digest)))
}
