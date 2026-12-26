//! 任务卡上的通用异步复查信息。
//!
//! 卡片仍是唯一责任主体，生命周期仍只有 todo/doing/done 三态；这里只记录
//! “等外部结果时，下一次何时、用什么授权工具、按什么判据复查”。Hub 到点后
//! 续跑同一张卡；完成后清掉即可，不引入额外状态机或通知系统。

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use rumi_core::protocol::now_ms;

use super::{load, save, TaskRecord, TaskStatus};

const MAX_INTERVAL_SECS: u64 = 30 * 24 * 60 * 60;
const MAX_DEADLINE_SECS: u64 = 90 * 24 * 60 * 60;
const MAX_CHECKS: u32 = 1000;
const MAX_ARGS_BYTES: usize = 16 * 1024;

/// 持久化在任务卡上的异步复查描述；`state` 不另存，卡片三态 + 是否存在本条即表达等待。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeferredFollowUp {
    pub work_id: String,
    pub check_tool: String,
    #[serde(default = "empty_object")]
    pub check_args: Value,
    pub done_when: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub result_hint: String,
    /// 下一次允许续跑复查的 Unix 毫秒时间。
    pub next_check_at_ms: u64,
    #[serde(default = "default_interval_ms")]
    pub interval_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_ms: Option<u64>,
    /// 0 表示不设次数上限；否则达到次数时最后一次复查必须收口。
    #[serde(default)]
    pub max_checks: u32,
    /// 已被调度器安排过的复查次数；模型通过同一 `work_id` 更新时保留。
    #[serde(default)]
    pub attempts: u32,
    /// 上一次无模型探测的结构化结果指纹。同一 work_id/tool/args 续约时保留；
    /// 下一轮到点若指纹未变，只顺延复查，不再启动一次完整模型循环。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe_fingerprint: Option<String>,
    /// 最近一次成功完成无模型探测的 Unix 毫秒时间。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_probe_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub on_blocked: String,
    /// 最近一次「到点复查却派不出去」的时间（Hub 记）；派发成功即清。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_dispatch_fail_ms: Option<u64>,
    /// 这一串派发失败从何时开始（不中断则不清）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch_fail_since_ms: Option<u64>,
    /// 连续派不出去的次数（调度 tick 累加，最多记到 999）。
    #[serde(default, skip_serializing_if = "dispatch_fail_streak_is_zero")]
    pub dispatch_fail_streak: u32,
}

fn dispatch_fail_streak_is_zero(value: &u32) -> bool {
    *value == 0
}

fn empty_object() -> Value {
    json!({})
}

fn default_interval_ms() -> u64 {
    60_000
}

/// 工具入参形状：只接受相对秒数和明确的判据，`next_check_at_ms` 与 `attempts` 由运行时维护。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DeferredFollowUpInput {
    pub work_id: String,
    pub check_tool: String,
    #[serde(default)]
    pub check_args: Value,
    pub done_when: String,
    #[serde(default)]
    pub result_hint: String,
    pub interval_sec: u64,
    /// 省略或传 0 时沿用同一 `work_id` 原来设置的截止时间；首次登记省略/0 即不设截止。
    #[serde(default)]
    pub deadline_sec: Option<u64>,
    /// 省略或传 0 时沿用同一 `work_id` 原来设置的上限；首次登记省略/0 即不设次数上限。
    #[serde(default)]
    pub max_checks: Option<u32>,
    #[serde(default)]
    pub on_blocked: String,
}

fn check_text(value: &str, field: &str, max_chars: usize) -> Result<String, String> {
    let text = value.trim();
    if text.is_empty() {
        return Err(format!("deferred.{field} 不能为空"));
    }
    if text.chars().any(|ch| ch.is_control() && ch != '\n' && ch != '\t') {
        return Err(format!("deferred.{field} 含无效控制字符"));
    }
    if text.chars().count() > max_chars {
        return Err(format!("deferred.{field} 过长（上限 {max_chars} 字）"));
    }
    Ok(text.to_string())
}

impl DeferredFollowUpInput {
    fn build(
        &self,
        now: u64,
        prior: Option<&DeferredFollowUp>,
    ) -> Result<DeferredFollowUp, String> {
        let work_id = check_text(&self.work_id, "work_id", 200)?;
        let check_tool = check_text(&self.check_tool, "check_tool", 120)?;
        if !check_tool
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || "_.-/".contains(ch))
        {
            return Err("deferred.check_tool 含非法字符".into());
        }
        let done_when = check_text(&self.done_when, "done_when", 2000)?;
        let optional = |value: &str, field: &str| -> Result<String, String> {
            if value.trim().is_empty() {
                Ok(String::new())
            } else {
                check_text(value, field, 2000)
            }
        };
        let result_hint = optional(&self.result_hint, "result_hint")?;
        let on_blocked = optional(&self.on_blocked, "on_blocked")?;
        if self.interval_sec == 0 || self.interval_sec > MAX_INTERVAL_SECS {
            return Err(format!(
                "deferred.interval_sec 需在 1..={MAX_INTERVAL_SECS} 秒之间"
            ));
        }
        // 模型续约时常常只带 work_id/interval_sec 而省略参数；同一工具的参数沿用原值，
        // 否则每次续约都把探测参数清空，指纹快路径永远失效。显式非空参数仍按新值重置基线。
        let prior_same_tool = prior.filter(|old| old.work_id == work_id && old.check_tool == check_tool);
        let check_args = if self.check_args.is_null()
            || (self.check_args.as_object().is_some_and(|m| m.is_empty())
                && prior_same_tool.is_some())
        {
            prior_same_tool.map(|old| old.check_args.clone()).unwrap_or_else(|| json!({}))
        } else {
            self.check_args.clone()
        };
        if !check_args.is_object() {
            return Err("deferred.check_args 必须是 JSON 对象".into());
        }
        if serde_json::to_vec(&check_args)
            .map_err(|error| format!("deferred.check_args 无法序列化：{error}"))?
            .len()
            > MAX_ARGS_BYTES
        {
            return Err("deferred.check_args 过大（上限 16KiB）".into());
        }
        let prior_same = prior.filter(|old| old.work_id == work_id);
        let interval_ms = self.interval_sec.saturating_mul(1000);
        let next_check_at_ms = now.saturating_add(interval_ms);
        let prior_deadline = prior_same.and_then(|old| old.deadline_ms);
        let deadline_ms = match (self.deadline_sec, prior_deadline) {
            // 模型续约时常把未改动的数字字段补成 0；已有截止不能被这样悄悄抹掉。
            (Some(0), Some(prior)) => Some(prior),
            (Some(0), None) => None,
            (Some(secs), _) if secs > MAX_DEADLINE_SECS => {
                return Err(format!(
                    "deferred.deadline_sec 过大（上限 {MAX_DEADLINE_SECS} 秒）"
                ));
            }
            (Some(secs), _) => Some(now.saturating_add(secs.saturating_mul(1000))),
            (None, prior) => prior,
        };
        let prior_max = prior_same.map_or(0, |old| old.max_checks);
        let max_checks = match self.max_checks {
            Some(0) if prior_max > 0 => prior_max,
            Some(value) => value,
            None => prior_max,
        };
        if max_checks > MAX_CHECKS {
            return Err(format!("deferred.max_checks 过大（上限 {MAX_CHECKS}）"));
        }
        if deadline_ms.is_none() && max_checks == 0 {
            return Err(
                "deferred 首次登记或更新后至少要保留一项边界：deadline_sec 或 max_checks"
                    .into(),
            );
        }
        let probe_same = prior_same.is_some_and(|old| {
            old.check_tool == check_tool && old.check_args == check_args
        });
        Ok(DeferredFollowUp {
            work_id,
            check_tool,
            check_args,
            done_when,
            result_hint,
            next_check_at_ms,
            interval_ms,
            deadline_ms,
            max_checks,
            attempts: prior_same.map_or(0, |old| old.attempts),
            probe_fingerprint: probe_same
                .then(|| prior_same.and_then(|old| old.probe_fingerprint.clone()))
                .flatten(),
            last_probe_at_ms: probe_same
                .then(|| prior_same.and_then(|old| old.last_probe_at_ms))
                .flatten(),
            on_blocked,
            // 续约就是重新排期：上一轮的派发失败不再算数。
            last_dispatch_fail_ms: None,
            dispatch_fail_since_ms: None,
            dispatch_fail_streak: 0,
        })
    }
}

/// 工具准备阶段的前置校验；正式落卡时 `set_deferred` 会再次校验并按当前时间计算。
pub fn validate_deferred_input(input: &DeferredFollowUpInput) -> Result<(), String> {
    input.build(now_ms(), None).map(|_| ())
}

impl DeferredFollowUp {
    pub fn deadline_reached(&self, now_ms: u64) -> bool {
        self.deadline_ms.is_some_and(|deadline| now_ms >= deadline)
    }

    pub fn max_checks_reached(&self, next_attempt: u32) -> bool {
        self.max_checks > 0 && next_attempt >= self.max_checks
    }

    /// 复查到期却没派出去（runner 不可用 / assign 失败）：计数+记时，供报警判定，
    /// 不再像以前那样静默 continue 让事情静在那儿。
    pub fn note_dispatch_failure(&mut self, now: u64) {
        self.dispatch_fail_streak = self.dispatch_fail_streak.saturating_add(1).min(999);
        self.dispatch_fail_since_ms.get_or_insert(now);
        self.last_dispatch_fail_ms = Some(now);
    }

    /// 派发成功（或复查本身被替换）：清掉派发失败记录。
    pub fn clear_dispatch_failure(&mut self) {
        self.last_dispatch_fail_ms = None;
        self.dispatch_fail_since_ms = None;
        self.dispatch_fail_streak = 0;
    }
}

/// 登记、更新或清除一张任务卡上的异步复查信息。
/// `input = None` 表示清除（任务完成、阻塞或转入人工处理时调用）。
pub fn set_deferred(
    data: &Path,
    id: &str,
    input: Option<DeferredFollowUpInput>,
) -> Result<TaskRecord, String> {
    let mut rec = load(data, id).ok_or("任务记录不存在")?;
    if rec.deleted {
        return Err("任务已删除，不能登记或清除复查".into());
    }
    let now = now_ms();
    match input {
        None => {
            if rec.deferred.is_some() {
                rec.deferred = None;
                rec.updated_ms = now;
                save(data, &rec).map_err(|error| format!("任务记录保存失败：{error}"))?;
            }
            Ok(rec)
        }
        Some(input) => {
            if rec.status == TaskStatus::Done {
                return Err("任务已完成，不能再登记异步复查".into());
            }
            if rec.pause_req {
                return Err("任务已暂停；恢复后再登记异步复查".into());
            }
            let deferred = input.build(now, rec.deferred.as_ref())?;
            rec.deferred = Some(deferred);
            // 等待外部结果仍是同一张进行中的卡；不新造等待状态，也不让待开始逻辑重复派工。
            rec.status = TaskStatus::Doing;
            rec.updated_ms = now;
            save(data, &rec).map_err(|error| format!("任务记录保存失败：{error}"))?;
            Ok(rec)
        }
    }
}

/// 调度器到点续跑同一张卡时附带的提示：只描述协议与本次复查职责，不绑定任何具体服务。
pub fn check_prompt(record: &TaskRecord, deferred: &DeferredFollowUp, final_round: bool) -> String {
    let args = serde_json::to_string(&deferred.check_args).unwrap_or_else(|_| "{}".into());
    let limit = if deferred.max_checks > 0 {
        format!(
            "{}/{}",
            deferred.attempts.saturating_add(1),
            deferred.max_checks
        )
    } else {
        format!("{}（不设次数上限）", deferred.attempts.saturating_add(1))
    };
    let deadline = deferred
        .deadline_ms
        .map(|ms| format!("{ms}（Unix ms）"))
        .unwrap_or_else(|| "未设置".into());
    let title = if record.title.trim().is_empty() {
        record.goal.lines().next().unwrap_or("任务").trim()
    } else {
        record.title.trim()
    };
    let mut text = format!(
        "【到期复查｜异步委派】\n任务 [{title}](rumi-task:{id}) 此前登记了外部异步工作，现在到复查时间。\n\
         - 工作标识：{work}\n\
         - 检查工具：`{tool}`，参数：{args}\n\
         - 完成判据：{done}\n\
         - 取结果提示：{hint}\n\
         - 本次检查：第 {limit} 次；最晚截止：{deadline}\n\
         - 阻塞处置：{blocked}\n\
         现在只做这次复查，不重复发送原始请求，也不把“已发出/已受理”当作完成。\n",
        id = record.id,
        work = deferred.work_id,
        tool = deferred.check_tool,
        done = deferred.done_when,
        hint = if deferred.result_hint.is_empty() {
            "无额外提示，按完成判据取回可核结果"
        } else {
            deferred.result_hint.as_str()
        },
        blocked = if deferred.on_blocked.is_empty() {
            "如实记录卡点与已做的检查，不伪装完成"
        } else {
            deferred.on_blocked.as_str()
        },
    );
    if final_round {
        text.push_str(
            "\n这是最后一次复查（已达次数上限或截止时间）：不要再次只安排等待。\
             核清现状后按现有口径如实收口：完成就取回结果并结案；受阻/失败就写明卡点和已做检查并清掉复查信息，不能写成完工。\n",
        );
    } else {
        text.push_str(
            "\n按结果处理：\n\
             1) 仍未完成：用 rumi_task action=\"defer\" 更新这同一张卡的复查信息（同一个 work_id，带新的 interval_sec），然后结束本轮，不要关闭卡。\n\
             2) 已完成：取回最终结果并按卡片目标/验收自验，清掉复查信息（rumi_task action=\"defer\" + clear_deferred=true）后按现有方式收口。\n\
             3) 受阻或失败：写明具体卡点、已试过的检查和需要什么，清掉复查信息后如实收口，不能把受阻写成完成。\n",
        );
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::task::{
        finalize_needs_owner, finalize_ready, finalize_structurally_ready, save, settle_done,
        TaskSource, TaskStatus,
    };

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rumi-deferred-{tag}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn record(id: &str) -> TaskRecord {
        TaskRecord {
            id: id.into(),
            dispatch_id: id.into(),
            scope: "room".into(),
            title: "跟进外部异步结果".into(),
            goal: "拿到外部结果并验收".into(),
            status: TaskStatus::Doing,
            source: TaskSource {
                from: "alice".into(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn input(work: &str) -> DeferredFollowUpInput {
        DeferredFollowUpInput {
            work_id: work.into(),
            check_tool: "mcp_aide_get_session".into(),
            check_args: json!({"session_id": "SES-1"}),
            done_when: "会话空闲且最终回复给出可核结果".into(),
            result_hint: "取会话历史与产物".into(),
            interval_sec: 30,
            deadline_sec: Some(600),
            max_checks: Some(5),
            on_blocked: "需要登录授权时回来问我".into(),
        }
    }

    #[test]
    fn deferred_follow_up_persists_rearms_and_clears_on_same_card() {
        let dir = scratch("persist");
        save(&dir, &record("card-1")).unwrap();
        let rec = set_deferred(&dir, "card-1", Some(input("SES-1"))).unwrap();
        let first = rec.deferred.clone().expect("deferred");
        assert_eq!(rec.status, TaskStatus::Doing);
        assert_eq!(first.work_id, "SES-1");
        assert_eq!(first.check_tool, "mcp_aide_get_session");
        assert_eq!(first.done_when, "会话空闲且最终回复给出可核结果");
        assert_eq!(first.attempts, 0);
        assert_eq!(first.max_checks, 5);
        assert!(first.next_check_at_ms > now_ms());
        assert!(!finalize_ready(&rec), "等待外部结果时不能自动结案");

        // 调度已复查过一次后重新登记同一 work_id：保留次数与截止，只推进下次时间。
        let mut stored = load(&dir, "card-1").unwrap();
        let mut updated = stored.deferred.clone().unwrap();
        updated.attempts = 2;
        stored.deferred = Some(updated);
        save(&dir, &stored).unwrap();
        let mut rearm = input("SES-1");
        rearm.interval_sec = 90;
        rearm.deadline_sec = None;
        rearm.max_checks = None;
        rearm.check_args = json!({});
        let rec = set_deferred(&dir, "card-1", Some(rearm)).unwrap();
        let again = rec.deferred.unwrap();
        assert_eq!(again.attempts, 2);
        assert_eq!(again.max_checks, 5);
        assert_eq!(again.check_args, json!({"session_id": "SES-1"}), "续约省略参数应沿用原探测参数");
        assert!(again.deadline_ms.is_some());
        assert!(again.next_check_at_ms >= now_ms() + 89_000);
        let mut zeroes = input("SES-1");
        zeroes.interval_sec = 120;
        zeroes.deadline_sec = Some(0);
        zeroes.max_checks = Some(0);
        let kept = set_deferred(&dir, "card-1", Some(zeroes)).unwrap().deferred.unwrap();
        assert_eq!(kept.max_checks, 5, "续约传 0 不能抹掉既有次数上限");
        assert_eq!(kept.deadline_ms, again.deadline_ms, "续约传 0 不能抹掉既有截止");
        assert_eq!(kept.attempts, 2);
        let projected = crate::ledger::task::detail(&dir, "alice", "card-1").expect("可见卡投影");
        let view = projected.deferred.expect("详情投影应带自动复查");
        assert_eq!(view.attempts, 2);
        assert_eq!(view.max_checks, 5);
        assert_eq!(view.interval_ms, 120_000);
        assert_eq!(view.done_when, "会话空闲且最终回复给出可核结果");

        let cleared = set_deferred(&dir, "card-1", None).unwrap();
        assert!(cleared.deferred.is_none());
        // 清掉复查后结构上可以收尾，但这一轮还没有任何交付与证据：
        // 不许判「办成了」，只能交回提出人决定。
        assert!(finalize_structurally_ready(&cleared));
        assert!(!finalize_ready(&cleared), "缺证据的交付不能自动结案");
        assert!(finalize_needs_owner(&cleared));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn deferred_rejects_bad_protocol_inputs() {
        let bad = |mutate: fn(&mut DeferredFollowUpInput)| {
            let mut value = input("SES-1");
            mutate(&mut value);
            validate_deferred_input(&value)
        };
        assert!(bad(|v| v.work_id = " ".into()).is_err());
        assert!(bad(|v| v.check_tool = "rm -rf".into()).is_err());
        assert!(bad(|v| v.done_when.clear()).is_err());
        assert!(bad(|v| v.check_args = json!(["not-object"])).is_err());
        assert!(bad(|v| v.interval_sec = 0).is_err());
        assert!(bad(|v| v.deadline_sec = Some(u64::MAX)).is_err());
        assert!(bad(|v| v.max_checks = Some(1001)).is_err());
        assert!(bad(|v| {
            v.deadline_sec = None;
            v.max_checks = None;
        })
        .is_err());
        assert!(bad(|v| {
            v.deadline_sec = Some(0);
            v.max_checks = Some(0);
        })
        .is_err());
        assert!(validate_deferred_input(&input("SES-1")).is_ok());
    }

    #[test]
    fn done_settlement_clears_deferred_and_prompt_stays_generic() {
        let mut rec = record("card-2");
        rec.deferred = Some(input("SES-1").build(now_ms(), None).unwrap());
        let prompt = check_prompt(&rec, rec.deferred.as_ref().unwrap(), false);
        assert!(prompt.contains("【到期复查｜异步委派】"));
        assert!(prompt.contains("mcp_aide_get_session"));
        assert!(prompt.contains("SES-1"));
        assert!(prompt.contains("会话空闲且最终回复给出可核结果"));
        assert!(!prompt.contains("AIDE 专用"));
        let final_prompt = check_prompt(&rec, rec.deferred.as_ref().unwrap(), true);
        assert!(final_prompt.contains("这是最后一次复查"));
        settle_done(&mut rec, "收尾：已完成。");
        assert!(rec.deferred.is_none());
        assert_eq!(rec.status, TaskStatus::Done);
    }

    /// 复查派不出去的失败计数：累加有上限、起点只记第一次、清空归零；
    /// 落盘往返保留，且这类记账写不推进 `last_progress_ms`；续约重新排期即清掉。
    #[test]
    fn dispatch_failure_counter_persists_caps_and_clears() {
        let dir = scratch("dispatch-fail");
        save(&dir, &record("card-3")).unwrap();
        let first = set_deferred(&dir, "card-3", Some(input("SES-1"))).unwrap();
        assert!(first.deferred.is_some());
        let mut failed = load(&dir, "card-3").unwrap();
        let baseline_progress = failed.last_progress_ms;
        assert!(baseline_progress > 0, "首落盘就有进展起点");

        failed.updated_ms = failed.updated_ms + 60_000;
        let deferred = failed.deferred.as_mut().unwrap();
        deferred.note_dispatch_failure(1_000);
        deferred.note_dispatch_failure(2_000);
        assert_eq!(deferred.dispatch_fail_streak, 2);
        assert_eq!(deferred.dispatch_fail_since_ms, Some(1_000), "起点只记第一次");
        assert_eq!(deferred.last_dispatch_fail_ms, Some(2_000), "最近一次时间跟着走");
        save(&dir, &failed).unwrap();

        let stored = load(&dir, "card-3").unwrap();
        let kept = stored.deferred.clone().unwrap();
        assert_eq!(kept.dispatch_fail_streak, 2, "失败计数要落盘");
        assert_eq!(kept.dispatch_fail_since_ms, Some(1_000));
        assert_eq!(kept.last_dispatch_fail_ms, Some(2_000));
        assert_eq!(
            stored.last_progress_ms, baseline_progress,
            "派发失败的记账不能把「多久没进展」的时钟清零"
        );

        // 同一次登记的续约就是重新排期：上一轮的派发失败不再算数。
        let renewed = set_deferred(&dir, "card-3", Some(input("SES-1")))
            .unwrap()
            .deferred
            .unwrap();
        assert_eq!(renewed.dispatch_fail_streak, 0);
        assert!(renewed.dispatch_fail_since_ms.is_none());
        assert!(renewed.last_dispatch_fail_ms.is_none());

        // 计数封顶不溢出；清空后三个字段一起归零。
        let mut capped = input("SES-1").build(now_ms(), None).unwrap();
        capped.dispatch_fail_streak = 999;
        capped.note_dispatch_failure(5_000);
        assert_eq!(capped.dispatch_fail_streak, 999, "上限 999，不溢出");
        capped.note_dispatch_failure(6_000);
        assert_eq!(capped.dispatch_fail_streak, 999);
        assert_eq!(capped.last_dispatch_fail_ms, Some(6_000), "计数封顶也要更新最近时间");
        capped.clear_dispatch_failure();
        assert_eq!(capped.dispatch_fail_streak, 0);
        assert!(capped.dispatch_fail_since_ms.is_none());
        assert!(capped.last_dispatch_fail_ms.is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
