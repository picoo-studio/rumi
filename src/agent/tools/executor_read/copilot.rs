use std::{collections::BTreeSet, future::Future, pin::Pin, sync::Arc};

use serde::{Deserialize, Serialize};

use crate::ledger::task::TaskRecord;

pub(crate) type CopilotLookup = Arc<
    dyn Fn() -> Pin<Box<dyn Future<Output = Result<Vec<CopilotTask>, String>> + Send>>
        + Send
        + Sync,
>;

pub(crate) struct CopilotTask {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) session: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct CopilotList {
    pub(crate) tasks: Vec<CopilotRow>,
    pub(crate) total: usize,
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct CopilotRow {
    pub(crate) task_id: String,
    pub(crate) title: String,
    pub(crate) local_session_id: Option<String>,
}

pub(super) async fn list(
    lookup: Option<&CopilotLookup>,
    task: Option<&TaskRecord>,
    page: u32,
    size: u32,
) -> Result<CopilotList, String> {
    if page == 0 || !(1..=100).contains(&size) {
        return Err("Copilot 分页要求 page >= 1、1 <= size <= 100".into());
    }
    let lookup = lookup.ok_or("当前会话没有 Hub Copilot 任务查询能力")?;
    let mut tasks = lookup().await?;
    if let Some(task) = task {
        tasks.retain(|row| row.id == task.id);
    }
    let total = tasks.len();
    let offset = u64::from(page - 1) * u64::from(size);
    let tasks = tasks
        .into_iter()
        .skip(usize::try_from(offset).unwrap_or(usize::MAX))
        .take(size as usize)
        .collect();
    corroborate(tasks, total, crate::integrations::copilot::local_sessions()).await
}

async fn corroborate(
    tasks: Vec<CopilotTask>,
    total: usize,
    lookup: impl Future<Output = Result<BTreeSet<String>, String>>,
) -> Result<CopilotList, String> {
    if tasks.is_empty() {
        return Ok(CopilotList {
            tasks: vec![],
            total,
        });
    }
    let sessions = lookup.await?;
    Ok(CopilotList {
        total,
        tasks: tasks
            .into_iter()
            .map(|task| CopilotRow {
                task_id: task.id,
                title: task.title,
                local_session_id: (!task.session.is_empty() && sessions.contains(&task.session))
                    .then_some(task.session),
            })
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_reports_local_sessions_bound_to_visible_tasks() {
        let empty = corroborate(vec![], 0, async {
            panic!("empty page must skip CLI lookup")
        })
        .await
        .unwrap();
        assert!(empty.tasks.is_empty());

        let list = corroborate(
            vec![
                CopilotTask {
                    id: "visible-task".into(),
                    title: "Review".into(),
                    session: "observed-session".into(),
                },
                CopilotTask {
                    id: "another-task".into(),
                    title: "Build".into(),
                    session: "remote-session".into(),
                },
            ],
            2,
            async {
                Ok(BTreeSet::from([
                    "observed-session".into(),
                    "unrelated-session".into(),
                ]))
            },
        )
        .await
        .unwrap();
        assert_eq!(
            list.tasks[0].local_session_id.as_deref(),
            Some("observed-session")
        );
        assert_eq!(list.tasks[1].local_session_id, None);
    }
}
