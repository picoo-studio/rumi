use super::{load, TaskStatus};
use std::path::Path;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DependencyWait {
    Pending(String),
    Blocked(String),
}

impl DependencyWait {
    pub(crate) fn reason(self) -> String {
        match self {
            Self::Pending(reason) | Self::Blocked(reason) => reason,
        }
    }
}

pub(crate) fn dependency_wait(data: &Path, depends_on: &[String]) -> Option<DependencyWait> {
    let mut pending = None;
    for id in depends_on {
        let Some(record) = load(data, id) else {
            continue;
        };
        if record.deleted || record.status == TaskStatus::Done {
            continue;
        }
        let status = record.status.as_str();
        if matches!(
            record.status,
            TaskStatus::NotExecuted | TaskStatus::Failed | TaskStatus::Cancelled
        ) {
            return Some(DependencyWait::Blocked(format!(
                "依赖 {id} 未成功结束（{status}）；请处理前卡，或明确更新本卡依赖"
            )));
        }
        pending
            .get_or_insert_with(|| DependencyWait::Pending(format!("等待依赖 {id}（{status}）")));
    }
    pending
}
