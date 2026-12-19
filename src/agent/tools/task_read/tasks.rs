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
}

pub(crate) fn validate_channel(channel: Option<&str>) -> Result<(), String> {
    let Some(channel) = channel else {
        return Ok(());
    };
    let valid = if channel.contains('/') {
        rumi_core::protocol::device_agent_parts(channel)
            .is_some_and(|(_, _, agent)| rumi_core::protocol::valid_runner(&agent))
    } else {
        rumi_core::protocol::valid_runner(channel) && !channel.chars().any(char::is_control)
    };
    if !valid {
        return Err("channel 须为执行器名或 owner/device/agent".into());
    }
    Ok(())
}

pub(crate) fn validate_page(page: u32, size: u32) -> Result<(), String> {
    if page == 0 || !(1..=100).contains(&size) {
        return Err("执行器分页要求 page >= 1、1 <= size <= 100".into());
    }
    Ok(())
}

pub(crate) fn paginate(
    mut tasks: Vec<ExecutorTask>,
    task: Option<&TaskRecord>,
    page: u32,
    size: u32,
) -> Result<(Vec<ExecutorTask>, usize), String> {
    validate_page(page, size)?;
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

pub(super) async fn list(
    lookup: Option<&TaskLookup>,
    channel: Option<String>,
    task: Option<&TaskRecord>,
    page: u32,
    size: u32,
) -> Result<(Vec<ExecutorTask>, usize), String> {
    validate_channel(channel.as_deref())?;
    let lookup = lookup.ok_or("当前会话没有 Hub 在途任务查询能力")?;
    let tasks = lookup(channel).await?;
    paginate(tasks, task, page, size)
}
