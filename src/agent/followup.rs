//! 追问收件箱：任务正在执行时，hub 把追问按 job 投到执行进程，
//! rig 循环在下一次模型调用前取走并插入同一轮。只按 job id 归属，不跨任务、不进聊天。

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

/// 执行端回报“已插入”的任务事件动作名。
pub(crate) const INJECTED_ACTION: &str = "followup_injected";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Followup {
    pub id: String,
    pub text: String,
}

static INBOX: LazyLock<Mutex<HashMap<String, Vec<Followup>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// 收到 hub 转来的追问。空 job 或空文本直接忽略。
pub(crate) fn push(job_id: &str, id: &str, text: &str) {
    if job_id.trim().is_empty() || text.trim().is_empty() {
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

/// 本轮结束：丢弃残留（hub 会把没确认插入的追问另行续跑）。
pub(crate) fn clear(job_id: &str) {
    if job_id.is_empty() {
        return;
    }
    INBOX.lock().unwrap().remove(job_id);
}

/// 插入模型上下文时的原文包装：标明是执行途中收到的追问。
pub(crate) fn message_text(text: &str) -> String {
    format!(
        "【执行途中收到的追问】\n{}\n（请结合当前进度处理这条追问，再继续本任务。）",
        text.trim()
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
}
