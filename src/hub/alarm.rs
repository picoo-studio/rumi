//! 停住报警：把「没人管、也没人知道」的任务卡按规则捞出来，去重后报到对话与报警记录。
//!
//! 规则来自 `R-Rumi-停住报警规则清单`（用户 2026-12-26 认可落成代码）。它只用账本上已有的
//! 字段加三个新增字段（`last_progress_ms`、`blocked_since_ms`、`deferred.dispatch_fail_streak`）
//! 和 `alarms` 去重记录，不引入新状态机：三态仍是唯一生命周期，报警只是同一张卡上的一条
//! 记录加一次对话冒泡。
//!
//! 判据顺序跟着清单的 R1-1：已结案/已暂停/已交付 → 等你决定 → 等自动复查 → 受阻 →
//! 在跑无进展 → 排队中（不算停住）→ 其余真无人管。实现只覆盖有明确字段信号的五条，
//! 依赖链互相卡死（`dep_blocked`）与「排队但执行端一直不可达」两条暂不判，见下方注释。

use std::path::{Path, PathBuf};

use serde_json::json;

use crate::ledger::task::{AlarmMark, TaskRecord, TaskStatus};

/// 在跑却无进展多久报第一次。
pub(super) const NO_PROGRESS_MS: u64 = 30 * 60 * 1000;
/// 在跑却无进展多久升级到值班。
pub(super) const NO_PROGRESS_ESCALATE_MS: u64 = 2 * 60 * 60 * 1000;
/// 在跑却无进展：报给用户后的重复间隔（升级后按值班间隔）。
pub(super) const NO_PROGRESS_REGAP_MS: u64 = 2 * 60 * 60 * 1000;
/// 等你决定多久提醒一次。
pub(super) const AWAIT_OWNER_MS: u64 = 4 * 60 * 60 * 1000;
/// 等你决定超过多久升级到值班。
pub(super) const AWAIT_OWNER_ESCALATE_MS: u64 = 24 * 60 * 60 * 1000;
/// 受阻后先留的自愈时间（刚受阻不算停住）。
pub(super) const BLOCKED_GRACE_MS: u64 = 10 * 60 * 1000;
/// 受阻多久升级到值班。
pub(super) const BLOCKED_ESCALATE_MS: u64 = 24 * 60 * 60 * 1000;
/// 自动复查到期后先留的宽限：正常调度 30 秒一轮，宽限内派不出去不算停住。
pub(super) const REVIEW_GRACE_MS: u64 = 10 * 60 * 1000;
/// 自动复查逾期多久升级到值班。
pub(super) const REVIEW_ESCALATE_MS: u64 = 24 * 60 * 60 * 1000;
/// 真无人管：刚进入这个状态先留一点时间，别在建卡/派发的那一瞬间误报。
pub(super) const NOBODY_GRACE_MS: u64 = 5 * 60 * 1000;
/// 真无人管多久升级到值班。
pub(super) const NOBODY_ESCALATE_MS: u64 = 24 * 60 * 60 * 1000;
/// 报给用户后的重复间隔（同一状态不重复刷）。
pub(super) const USER_REGAP_MS: u64 = 24 * 60 * 60 * 1000;
/// 已升级到值班后的重复间隔。
pub(super) const ON_DUTY_REGAP_MS: u64 = 24 * 60 * 60 * 1000;

/// 值班接收人：现在还没这个角色，先按名字记进报警记录，不假装有人接了。
pub(super) const ON_DUTY: &str = "值班（未配置）";
/// 用户本人：报警的默认接收人。
pub(super) const USER: &str = "用户";

/// 单张卡判定所需的事实，全部来自账本字段 + 本进程内存里的活 job，不另取数。
pub(super) struct Facts {
    pub status: TaskStatus,
    pub deleted: bool,
    pub auto_closed: bool,
    pub pause_req: bool,
    /// 已有交付结论（已交付/已停止）：不再当成停住。
    pub delivered: bool,
    pub owner_raised_ms: Option<u64>,
    pub blocked_since_ms: Option<u64>,
    pub deferred: Option<DeferredFacts>,
    /// 有在跑的 job。
    pub active: bool,
    /// 有排队的 job（含等依赖、等席位）。
    pub queued: bool,
    pub last_progress_ms: u64,
    /// 这张卡已有几次失联重排（`requeue_lost` 事件数）：失联中的卡有独立自愈路径，不重复报。
    pub lost_n: usize,
}

pub(super) struct DeferredFacts {
    pub next_check_at_ms: u64,
    pub deadline_ms: Option<u64>,
    pub dispatch_fail_streak: u32,
    pub dispatch_fail_since_ms: Option<u64>,
    pub attempts: u32,
}

/// 一条命中的规则：还带着它已经持续多久、什么时候算升级、多久重复一次。
pub(super) struct Hit {
    pub rule: &'static str,
    pub reason: String,
    pub elapsed_ms: u64,
    pub escalate_ms: u64,
    pub regap_ms: u64,
    pub sig: String,
}

impl Hit {
    /// 已经该转给值班了。
    pub(super) fn on_duty(&self) -> bool {
        self.elapsed_ms >= self.escalate_ms
    }

    /// 距离上次报警至少隔多久才能再报。
    pub(super) fn regap(&self) -> u64 {
        if self.on_duty() {
            ON_DUTY_REGAP_MS
        } else {
            self.regap_ms
        }
    }
}

/// 判一张卡现在是否停住。返回 `None` 表示不该报警（在跑、在排队、在等复查、已交付…）。
///
/// 暂不实现的两条：`dep_blocked`（依赖链互相卡死，要拉依赖图）与「排队但执行端一直不可达」
/// （要读队列的 `waiting_reason`）——两条都不是「无人知道」，前者上游还在报，后者队列里看得见。
pub(super) fn evaluate(facts: &Facts, now: u64) -> Option<Hit> {
    if facts.deleted
        || facts.auto_closed
        || facts.status == TaskStatus::Done
        || facts.delivered
        || facts.pause_req
    {
        return None;
    }
    // 等你决定：人工决策没回来，事情停在你这儿，到点了要提醒。
    if let Some(raised) = facts.owner_raised_ms {
        let elapsed = now.saturating_sub(raised);
        if elapsed < AWAIT_OWNER_MS {
            return None;
        }
        return Some(Hit {
            rule: "await_owner",
            reason: format!("等你拍板已经 {} 没回音", humanize(elapsed)),
            elapsed_ms: elapsed,
            escalate_ms: AWAIT_OWNER_ESCALATE_MS,
            regap_ms: USER_REGAP_MS,
            sig: format!("owner={raised}"),
        });
    }
    // 等你自动复查：没到期不报；到期了却一直没跑起来（派不出去）就要报。
    if let Some(deferred) = &facts.deferred {
        if facts.active || facts.queued {
            return None;
        }
        let mut due_at = deferred.next_check_at_ms;
        if let Some(deadline) = deferred.deadline_ms {
            due_at = due_at.min(deadline);
        }
        let since = deferred.dispatch_fail_since_ms.unwrap_or(due_at);
        let elapsed = now.saturating_sub(since);
        let stuck = elapsed >= REVIEW_GRACE_MS || deferred.dispatch_fail_streak >= 3;
        if !stuck {
            return None;
        }
        return Some(Hit {
            rule: "review_overdue",
            reason: format!(
                "自动复查到期 {} 还没跑起来（连续 {} 次没派出去）",
                humanize(elapsed),
                deferred.dispatch_fail_streak
            ),
            elapsed_ms: elapsed,
            escalate_ms: REVIEW_ESCALATE_MS,
            regap_ms: USER_REGAP_MS,
            sig: format!(
                "attempts={};streak={}",
                deferred.attempts,
                deferred.dispatch_fail_streak.min(3)
            ),
        });
    }
    // 受阻：刚受阻先留自愈时间，一直没人解就要报。
    if let Some(since) = facts.blocked_since_ms {
        if !facts.active {
            let elapsed = now.saturating_sub(since);
            if elapsed < BLOCKED_GRACE_MS {
                return None;
            }
            return Some(Hit {
                rule: "blocked",
                reason: format!("卡在受阻状态已经 {}", humanize(elapsed)),
                elapsed_ms: elapsed,
                escalate_ms: BLOCKED_ESCALATE_MS,
                regap_ms: USER_REGAP_MS,
                sig: format!("blocked={since}"),
            });
        }
    }
    // 在跑却无进展：时钟拿 last_progress_ms 算，不被记账写刷新。
    if facts.active {
        let elapsed = now.saturating_sub(facts.last_progress_ms);
        if elapsed < NO_PROGRESS_MS {
            return None;
        }
        return Some(Hit {
            rule: "no_progress",
            reason: format!("在跑但已经 {} 没有任何进展", humanize(elapsed)),
            elapsed_ms: elapsed,
            escalate_ms: NO_PROGRESS_ESCALATE_MS,
            regap_ms: NO_PROGRESS_REGAP_MS,
            sig: format!("progress={}", facts.last_progress_ms),
        });
    }
    // 排队中的不算停住：它在等席位或等上游，队列里看得见。
    if facts.queued {
        return None;
    }
    // 失联中的卡有自己的重排与失联通知路径，不在这里重复报。
    if facts.lost_n > 0 {
        return None;
    }
    // 其余：真无人管。
    let elapsed = now.saturating_sub(facts.last_progress_ms);
    if elapsed < NOBODY_GRACE_MS {
        return None;
    }
    Some(Hit {
        rule: "nobody",
        reason: format!("没人管了：没有在跑的，也没有排着的复查（已经 {}）", humanize(elapsed)),
        elapsed_ms: elapsed,
        escalate_ms: NOBODY_ESCALATE_MS,
        regap_ms: USER_REGAP_MS,
        sig: format!("status={}", facts.status.as_str()),
    })
}

/// 现在该不该真发出去：首次、状态变了、或者距上次已经过了重复间隔。
pub(super) fn due(mark: Option<&AlarmMark>, hit: &Hit, now: u64) -> bool {
    match mark {
        None => true,
        Some(mark) if mark.sig != hit.sig => true,
        Some(mark) => now.saturating_sub(mark.last_ms) >= hit.regap(),
    }
}

fn humanize(ms: u64) -> String {
    let minutes = ms / 60_000;
    if minutes < 60 {
        format!("{minutes} 分钟")
    } else if minutes < 48 * 60 {
        format!("{} 小时", minutes / 60)
    } else {
        format!("{} 天", minutes / (24 * 60))
    }
}

/// 报警记录的月份分片：`log/alarm/<yyyy-mm>.jsonl`（按 UTC 月归档，不引日期库）。
fn alarm_log_path(data: &Path, now: u64) -> PathBuf {
    data.join("log")
        .join("alarm")
        .join(format!("{}.jsonl", month_stamp(now)))
}

fn month_stamp(ms: u64) -> String {
    let (year, month) = civil_from_days((ms / 86_400_000) as i64);
    format!("{year:04}-{month:02}")
}

/// 天数（1970-01-01 起）→（年, 月）：Howard Hinnant 的 civil_from_days。
fn civil_from_days(days: i64) -> (i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (if month <= 2 { year + 1 } else { year }, month)
}

fn push_record(data: &Path, line: &serde_json::Value) {
    use std::io::Write as _;
    let path = alarm_log_path(data, line["ts"].as_u64().unwrap_or_default());
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    else {
        return;
    };
    let _ = writeln!(file, "{line}");
}

impl super::Inner {
    /// 停住报警扫描：每轮调度跑一遍，纯读账本 + 内存 job 状态，只有真要发的时候才写。
    pub(super) fn alarm_scan(&mut self, now: u64) {
        use crate::ledger::task;
        let records = task::matching(&self.data, |record| {
            !record.deleted && record.status != TaskStatus::Done
        });
        for mut record in records {
            let facts = self.stall_facts(&record, now);
            let hit = evaluate(&facts, now);
            let keep = hit.as_ref().map(|hit| hit.rule.to_string());
            let fire = match &hit {
                Some(hit) => due(record.alarms.get(hit.rule), hit, now),
                None => false,
            };
            let mut touched = false;
            if fire {
                let hit = hit.as_ref().expect("fire 只在有命中时为真");
                let on_duty = hit.on_duty();
                self.emit_alarm(&record, hit, on_duty, now);
                let mark = record.alarms.entry(hit.rule.to_string()).or_default();
                mark.last_ms = now;
                mark.count = mark.count.saturating_add(1);
                mark.sig = hit.sig.clone();
                touched = true;
            }
            // 规则不再成立就清掉去重记录：下次再来算新的一次。
            let before = record.alarms.len();
            record
                .alarms
                .retain(|rule, _| keep.as_deref().is_some_and(|hit| hit == rule));
            if !touched && record.alarms.len() == before {
                continue;
            }
            if let Err(error) = task::save(&self.data, &record) {
                crate::log_err(&self.data, &format!("停住报警状态保存失败 {}：{error}", record.id));
            }
        }
    }

    /// 把一张卡的账本状态翻成判定事实。
    fn stall_facts(&self, record: &TaskRecord, now: u64) -> Facts {
        use crate::ledger::task;
        let mut active = false;
        let mut queued = false;
        for job in self.jobs.values() {
            if task::owner(&self.data, &job.id).as_deref() != Some(record.id.as_str()) {
                continue;
            }
            match job.life {
                super::types::Life::Queued => queued = true,
                super::types::Life::Inflight => active = true,
            }
        }
        let lost_n = task::read_log(&self.data, &record.id)
            .iter()
            .filter(|line| line["event"] == "requeue_lost")
            .count();
        let last_progress_ms = if record.last_progress_ms > 0 {
            record.last_progress_ms
        } else {
            record.updated_ms.min(now)
        };
        Facts {
            status: record.status,
            deleted: record.deleted,
            auto_closed: record.auto_closed,
            pause_req: record.pause_req,
            delivered: !record.delivery_verdict.is_unknown(),
            owner_raised_ms: record.owner_decision.as_ref().map(|owner| owner.raised_ms),
            blocked_since_ms: record.blocked_since_ms,
            deferred: record.deferred.as_ref().map(|deferred| DeferredFacts {
                next_check_at_ms: deferred.next_check_at_ms,
                deadline_ms: deferred.deadline_ms,
                dispatch_fail_streak: deferred.dispatch_fail_streak,
                dispatch_fail_since_ms: deferred.dispatch_fail_since_ms,
                attempts: deferred.attempts,
            }),
            active,
            queued,
            last_progress_ms,
            lost_n,
        }
    }

    /// 真发一次报警：任务日志一条、报警记录一行、来源会话冒泡一句。
    fn emit_alarm(&mut self, record: &TaskRecord, hit: &Hit, on_duty: bool, now: u64) {
        let recipient = if on_duty { ON_DUTY } else { USER };
        crate::ledger::task::append_log(
            &self.data,
            &record.id,
            "alarm",
            None,
            "",
            &format!(
                "停住报警 rule={} recipient={} {}",
                hit.rule, recipient, hit.reason
            ),
        );
        push_record(
            &self.data,
            &json!({
                "ts": now,
                "task_id": record.id,
                "rule": hit.rule,
                "recipient": recipient,
                "elapsed_ms": hit.elapsed_ms,
                "reason": hit.reason,
            }),
        );
        let title_raw = record
            .title
            .lines()
            .next()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .unwrap_or(&record.id);
        let title = crate::clip_head(title_raw, 60);
        let text = if on_duty {
            format!(
                "后台任务停住了：{title}（{}）。这事一直没动静，值班现在还接不了报警，我先记在报警记录里。",
                hit.reason
            )
        } else {
            format!(
                "后台任务停住了：{title}（{}）。要我接着办就说一声，不要了就说停。",
                hit.reason
            )
        };
        let is_cron = record
            .source
            .submission_id
            .starts_with(crate::ledger::task::CRON_SUBMISSION);
        let job_id = record
            .jobs
            .last()
            .cloned()
            .unwrap_or_else(|| record.id.clone());
        self.publish(
            super::ServerMsg::Prog {
                job_id,
                scope: super::Scope::Room,
                asker: record.source.from.clone(),
                runner: rumi_core::protocol::RUMI.to_string(),
                phase: super::Phase::Error,
                text,
                ts: now,
                details: None,
                tag: rumi_core::protocol::TAG_RESULT.to_string(),
                task_id: record.id.clone(),
            },
            None,
            Some(is_cron),
            Some(record.status.as_str()),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(status: TaskStatus) -> Facts {
        Facts {
            status,
            deleted: false,
            auto_closed: false,
            pause_req: false,
            delivered: false,
            owner_raised_ms: None,
            blocked_since_ms: None,
            deferred: None,
            active: false,
            queued: false,
            last_progress_ms: 9_000_000_000,
            lost_n: 0,
        }
    }

    const NOW: u64 = 10_000_000_000;

    #[test]
    fn active_without_progress_reports_then_escalates() {
        let mut f = facts(TaskStatus::Doing);
        f.active = true;
        f.last_progress_ms = NOW - NO_PROGRESS_MS - 1;
        let hit = evaluate(&f, NOW).expect("无进展该报");
        assert_eq!(hit.rule, "no_progress");
        assert!(!hit.on_duty());
        assert_eq!(hit.regap(), NO_PROGRESS_REGAP_MS);

        f.last_progress_ms = NOW - NO_PROGRESS_ESCALATE_MS - 1;
        let hit = evaluate(&f, NOW).expect("该升级");
        assert!(hit.on_duty());
        assert_eq!(hit.regap(), ON_DUTY_REGAP_MS);

        f.last_progress_ms = NOW - NO_PROGRESS_MS + 60_000;
        assert!(evaluate(&f, NOW).is_none(), "刚推进过不该报");
    }

    #[test]
    fn review_due_but_undispatched_reports() {
        let mut f = facts(TaskStatus::Doing);
        f.deferred = Some(DeferredFacts {
            next_check_at_ms: NOW - REVIEW_GRACE_MS - 1,
            deadline_ms: None,
            dispatch_fail_streak: 0,
            dispatch_fail_since_ms: None,
            attempts: 1,
        });
        let hit = evaluate(&f, NOW).expect("复查到期没跑起来该报");
        assert_eq!(hit.rule, "review_overdue");

        // 刚到期、还在宽限内不报。
        f.deferred.as_mut().unwrap().next_check_at_ms = NOW - 1_000;
        assert!(evaluate(&f, NOW).is_none());

        // 连续派不出去 3 次不看时长直接报。
        f.deferred.as_mut().unwrap().next_check_at_ms = NOW + 60_000;
        f.deferred.as_mut().unwrap().dispatch_fail_streak = 3;
        let hit = evaluate(&f, NOW).expect("连续派不出去该报");
        assert_eq!(hit.rule, "review_overdue");

        // 在跑就不算停住。
        f.active = true;
        assert!(evaluate(&f, NOW).is_none());
    }

    #[test]
    fn paused_delivered_queued_are_not_stalls() {
        let mut f = facts(TaskStatus::Todo);
        f.last_progress_ms = NOW - 86_400_000 * 3;
        assert_eq!(evaluate(&f, NOW).map(|hit| hit.rule), Some("nobody"));

        f.pause_req = true;
        assert!(evaluate(&f, NOW).is_none());
        f.pause_req = false;

        f.delivered = true;
        assert!(evaluate(&f, NOW).is_none());
        f.delivered = false;

        f.queued = true;
        assert!(evaluate(&f, NOW).is_none());
        f.queued = false;

        f.deleted = true;
        assert!(evaluate(&f, NOW).is_none());
    }

    #[test]
    fn owner_and_blocked_get_their_own_rules() {
        let mut f = facts(TaskStatus::Doing);
        f.owner_raised_ms = Some(NOW - AWAIT_OWNER_MS - 1);
        let hit = evaluate(&f, NOW).expect("等你决定该提醒");
        assert_eq!(hit.rule, "await_owner");
        f.owner_raised_ms = Some(NOW - 60_000);
        assert!(evaluate(&f, NOW).is_none());

        let mut f = facts(TaskStatus::Doing);
        f.blocked_since_ms = Some(NOW - BLOCKED_GRACE_MS - 1);
        let hit = evaluate(&f, NOW).expect("受阻该报");
        assert_eq!(hit.rule, "blocked");
        f.blocked_since_ms = Some(NOW - 60_000);
        assert!(evaluate(&f, NOW).is_none(), "刚受阻先留自愈时间");
    }

    #[test]
    fn dedup_respects_gap_and_state_change() {
        let mut f = facts(TaskStatus::Doing);
        f.active = true;
        f.last_progress_ms = NOW - NO_PROGRESS_MS - 1;
        let hit = evaluate(&f, NOW).unwrap();
        assert!(due(None, &hit, NOW), "第一次必报");
        let mark = AlarmMark {
            last_ms: NOW,
            count: 1,
            sig: hit.sig.clone(),
        };
        assert!(!due(Some(&mark), &hit, NOW + 60_000), "同一状态不重复刷");
        assert!(
            due(Some(&mark), &hit, NOW + NO_PROGRESS_REGAP_MS),
            "到重复间隔再报"
        );
        // 状态变了（进展时间变了）立刻再报。
        f.last_progress_ms = NOW - NO_PROGRESS_MS - 5_000;
        let changed = evaluate(&f, NOW + 60_000).unwrap();
        assert!(due(Some(&mark), &changed, NOW + 60_000));
    }

    #[test]
    fn alarm_log_is_sharded_by_utc_month() {
        // 2026-12-26T00:00:00Z
        assert_eq!(month_stamp(1_798_243_200_000), "2026-12");
        // 2027-01-01T00:00:00Z
        assert_eq!(month_stamp(1_798_761_600_000), "2027-01");
        // 1970-01-01T00:00:00Z
        assert_eq!(month_stamp(0), "1970-01");
    }
}
