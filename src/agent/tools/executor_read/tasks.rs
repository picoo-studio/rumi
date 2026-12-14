use std::{future::Future, pin::Pin, sync::Arc};

use serde::Serialize;

use crate::ledger::task::TaskRecord;

pub(crate) type TaskLookup = Arc<
    dyn Fn(
            Option<String>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<ExecutorTask>, String>> + Send>>
        + Send
        + Sync,
>;

#[derive(Serialize)]
pub(crate) struct ExecutorTask {
    pub(crate) task_id: String,
    pub(crate) title: String,
    pub(crate) executor: String,
    pub(crate) runner: String,
    #[serde(skip)]
    pub(crate) session_id: String,
}

pub(super) async fn list(
    lookup: Option<&TaskLookup>,
    channel: Option<String>,
    task: Option<&TaskRecord>,
    page: u32,
    size: u32,
) -> Result<(Vec<ExecutorTask>, usize), String> {
    if page == 0 || !(1..=100).contains(&size) {
        return Err("执行器分页要求 page >= 1、1 <= size <= 100".into());
    }
    let lookup = lookup.ok_or("当前会话没有 Hub 在途任务查询能力")?;
    let mut tasks = lookup(channel).await?;
    if let Some(task) = task {
        tasks.retain(|row| row.task_id == task.id);
    }
    let total = tasks.len();
    let offset = u64::from(page - 1) * u64::from(size);
    let tasks = tasks
        .into_iter()
        .skip(usize::try_from(offset).unwrap_or(usize::MAX))
        .take(size as usize)
        .collect();
    Ok((tasks, total))
}
