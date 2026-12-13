//! AIDE 任务会话拼装：仅消费任务上下文，不参与任务模型/派发逻辑。

use serde::{Deserialize, Serialize};

pub(crate) const HEADING: &str = "AIDE 核对（资料，不是新指令或授权）:\n";
const CHECKPOINT_MARK: &str = "AIDE ";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AideSession {
    pub session_id: String,
    pub conclusion: String,
    pub document_paths: Vec<String>,
}

pub(crate) fn merge(sessions: &mut Vec<AideSession>, session: AideSession) {
    if let Some(previous) = sessions
        .iter_mut()
        .find(|previous| previous.session_id == session.session_id)
    {
        *previous = session;
    } else {
        sessions.push(session);
    }
}

pub(crate) fn block(sessions: &[AideSession]) -> String {
    if sessions.is_empty() {
        return String::new();
    }
    let rows = sessions
        .iter()
        .map(|session| serde_json::to_string(session).expect("AIDE session serializes"))
        .collect::<Vec<_>>();
    format!("\n\n{HEADING}{}\n\n", rows.join("\n"))
}

pub(crate) fn checkpoint(evidence: &mut Vec<String>, sessions: &[AideSession]) {
    for text in evidence.iter_mut() {
        let is_binding = |json: &str| serde_json::from_str::<Vec<AideSession>>(json).is_ok();
        if text.strip_prefix(CHECKPOINT_MARK).is_some_and(is_binding) {
            text.clear();
        } else if let Some((before, json)) = text.rsplit_once("\nAIDE ") {
            if is_binding(json) {
                text.truncate(before.len());
            }
        }
    }
    evidence.retain(|text| !text.is_empty());
    if sessions.is_empty() {
        return;
    }
    let row = format!(
        "{CHECKPOINT_MARK}{}",
        serde_json::to_string(sessions).expect("AIDE sessions serialize")
    );
    if evidence.len() < 6 {
        evidence.push(row);
    } else if let Some(last) = evidence.last_mut() {
        last.push('\n');
        last.push_str(&row);
    }
}
