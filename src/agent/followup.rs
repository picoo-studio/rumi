//! 追问收件箱：任务正在执行时，hub 把追问按 job 投到执行进程，
//! rig 循环在下一次模型调用前取走并插入同一轮。只按 job id 归属，不跨任务、不进聊天。
//!
//! 同一个收件箱也送「让位」：房间来了新消息时，hub 把这一轮快照成任务卡并把写入权
//! 转给那张卡，本 job 要在下一次工具调用边界收口。让位信号复用追问通道，靠 id 前缀
//! 区分，因此老执行端也能安全收到。

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

/// 执行端回报“已插入”的任务事件动作名。
pub(crate) const INJECTED_ACTION: &str = "followup_injected";

/// 让位信号在追问通道里的 id 前缀；与 hub 侧 `lane_yield::YIELD_ID_PREFIX` 同值。
pub(crate) const YIELD_ID_PREFIX: &str = "yield:";

/// 收口时回给 rig 循环的原因前缀：rig 循环看到它就把这一轮按「已让位」收尾，
/// 不再当失败重试。
pub(crate) const YIELD_STOP_PREFIX: &str = "__rumi_yield__:";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Followup {
    pub id: String,
    pub text: String,
}

static INBOX: LazyLock<Mutex<HashMap<String, Vec<Followup>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// job → 接管写入权的任务卡。收到让位即写，直到进程退出。
static YIELDS: LazyLock<Mutex<HashMap<String, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// 收到 hub 转来的追问。空 job 或空文本直接忽略。
///
/// id 带让位前缀时不是追问，而是「这一轮该收口了」：记下接管写入权的任务卡。
pub(crate) fn push(job_id: &str, id: &str, text: &str) {
    if job_id.trim().is_empty() {
        return;
    }
    if let Some(card_id) = id.strip_prefix(YIELD_ID_PREFIX) {
        request_yield(job_id, card_id);
        return;
    }
    if text.trim().is_empty() {
        return;
    }
    let mut inbox = INBOX.lock().unwrap();
    let list = inbox.entry(job_id.to_string()).or_default();
    if list.iter().any(|item| item.id == id) {
        return;
    }
    list.push(Followup {
        id: id.to_string(),
        text: text.to_string(),
    });
}

/// 取走该 job 尚未插入的追问。
pub(crate) fn drain(job_id: &str) -> Vec<Followup> {
    if job_id.is_empty() {
        return Vec::new();
    }
    INBOX.lock().unwrap().remove(job_id).unwrap_or_default()
}

/// hub 让位：本 job 的这一轮在下一次工具调用边界收口，文件写入权转给 `card_id`。
pub(crate) fn request_yield(job_id: &str, card_id: &str) {
    if job_id.trim().is_empty() || card_id.trim().is_empty() {
        return;
    }
    YIELDS
        .lock()
        .unwrap()
        .insert(job_id.to_string(), card_id.trim().to_string());
}

/// 接管写入权的任务卡（有值即这一轮只读）。工具层用它拒绝写入。
pub(crate) fn write_lock(job_id: &str) -> Option<String> {
    YIELDS.lock().unwrap().get(job_id).cloned()
}

/// 取走让位信号：拿到卡号就表示要在这次边界收口，只生效一次。
pub(crate) fn take_yield(job_id: &str) -> Option<String> {
    YIELDS.lock().unwrap().remove(job_id)
}

/// 本轮结束：丢弃残留（hub 会把没确认插入的追问另行续跑）。
pub(crate) fn clear(job_id: &str) {
    if job_id.is_empty() {
        return;
    }
    INBOX.lock().unwrap().remove(job_id);
    YIELDS.lock().unwrap().remove(job_id);
}

/// 写入被拒时的错误原文：必须点明写入权去了哪张卡，否则模型会反复重试。
pub(crate) fn write_denial(card_id: &str) -> String {
    format!("写入权已转任务 {card_id}（这一轮让位后只读），改文件请在 {card_id} 里继续")
}

/// 追问进模型上下文的字数上限：沿用任务文本进 prompt 的既有口径
/// （`job_loop::resume_task` 的 6_000 字 `clip_head`，带省略号），
/// 避免一条超长追问把整轮上下文顶爆；原文本体在收件箱与续跑里不截断。
pub(crate) const TEXT_MAX_CHARS: usize = 6_000;

/// 插入模型上下文时的原文包装：标明是执行途中收到的追问。
pub(crate) fn message_text(text: &str) -> String {
    format!(
        "【执行途中收到的追问】\n{}\n（请结合当前进度处理这条追问，再继续本任务。）",
        crate::clip_head(text.trim(), TEXT_MAX_CHARS)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inbox_is_scoped_by_job() {
        push("fiction-job-a", "fu-1", "补充：只看甲");
        push("fiction-job-b", "fu-2", "补充：只看乙");
        push("fiction-job-a", "fu-1", "重复投递");
        let a = drain("fiction-job-a");
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].text, "补充：只看甲");
        assert!(drain("fiction-job-a").is_empty());
        assert_eq!(drain("fiction-job-b").len(), 1);
    }

    #[test]
    fn yield_id_is_not_a_followup_and_locks_writes() {
        push("fiction-job-yield", "yield:fiction-card-1", "");
        assert!(
            drain("fiction-job-yield").is_empty(),
            "让位不是追问，不能混进模型上下文"
        );
        assert_eq!(
            write_lock("fiction-job-yield").as_deref(),
            Some("fiction-card-1")
        );
        assert_eq!(
            take_yield("fiction-job-yield").as_deref(),
            Some("fiction-card-1")
        );
        assert!(take_yield("fiction-job-yield").is_none(), "让位只生效一次");
        clear("fiction-job-yield");
        assert!(write_lock("fiction-job-yield").is_none());
    }

    #[test]
    fn oversized_followup_is_clipped_when_wrapped() {
        let long = "长".repeat(TEXT_MAX_CHARS + 200);
        let wrapped = message_text(&long);
        assert!(!wrapped.contains(&long), "超长原文不能整条进上下文");
        assert!(wrapped.contains('…'), "截断要带省略号");
        let body = wrapped
            .trim_start_matches("【执行途中收到的追问】\n")
            .trim_end_matches("\n（请结合当前进度处理这条追问，再继续本任务。）");
        assert_eq!(body.chars().count(), TEXT_MAX_CHARS);
        assert_eq!(message_text("  短追问  "), message_text("短追问"));
    }

    #[test]
    fn write_denial_names_the_card() {
        assert!(write_denial("fiction-card-2").contains("fiction-card-2"));
    }

    #[test]
    fn yield_signal_is_scoped_by_job() {
        request_yield("fiction-job-x", "fiction-card-3");
        assert!(write_lock("fiction-job-y").is_none());
        assert!(take_yield("fiction-job-y").is_none());
        assert_eq!(
            take_yield("fiction-job-x").as_deref(),
            Some("fiction-card-3")
        );
    }
}
