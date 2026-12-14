use super::{inspect, TaskStatus};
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

pub(crate) fn dependency_status(data: &Path, id: &str) -> Option<(TaskStatus, bool)> {
    inspect(data, id, |record| (record.status, record.deleted))
}

pub(crate) fn dependency_wait(data: &Path, depends_on: &[String]) -> Option<DependencyWait> {
    dependency_wait_with(depends_on, |id| dependency_status(data, id))
}

pub(super) fn is_dependency_wait_note(result: &str, depends_on: &[String]) -> bool {
    let Some((id, status)) = result
        .strip_prefix("等待依赖 ")
        .and_then(|note| note.split_once("（"))
    else {
        return false;
    };
    depends_on.iter().any(|dep| dep == id)
        && status
            .strip_suffix('）')
            .and_then(TaskStatus::from_name)
            .is_some()
}

pub(crate) fn dependency_wait_with(
    depends_on: &[String],
    mut status_of: impl FnMut(&str) -> Option<(TaskStatus, bool)>,
) -> Option<DependencyWait> {
    let mut pending = None;
    for id in depends_on {
        let Some((status, deleted)) = status_of(id) else {
            continue;
        };
        if deleted || status == TaskStatus::Done {
            continue;
        }
        if matches!(
            status,
            TaskStatus::NotExecuted | TaskStatus::Failed | TaskStatus::Cancelled
        ) {
            return Some(DependencyWait::Blocked(format!(
                "依赖 {id} 未成功结束（{}）；请处理前卡，或明确更新本卡依赖",
                status.as_str()
            )));
        }
        pending.get_or_insert_with(|| {
            DependencyWait::Pending(format!("等待依赖 {id}（{}）", status.as_str()))
        });
    }
    pending
}
