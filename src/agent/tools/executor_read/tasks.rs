use std::{collections::BTreeSet, future::Future, pin::Pin, sync::Arc, time::Duration};

use serde::{Deserialize, Serialize};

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
    pub(crate) copilot_session: String,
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

pub(super) async fn copilot_list(
    tasks: Vec<ExecutorTask>,
    total: usize,
) -> Result<CopilotList, String> {
    corroborate(tasks, total, copilot_local_sessions()).await
}

async fn copilot_local_sessions() -> Result<BTreeSet<String>, String> {
    #[derive(Deserialize)]
    struct SessionList {
        sessions: Vec<Session>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Session {
        resume_id: Option<String>,
    }

    let mut command = tokio::process::Command::new("copilot");
    command
        .args(["sessions", "list", "--local", "--json", "--limit", "100"])
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(5), command.output())
        .await
        .map_err(|_| "Copilot CLI 会话查询超时")?
        .map_err(|error| format!("无法运行 Copilot CLI 会话查询：{error}"))?;
    if !output.status.success() {
        return Err(format!("Copilot CLI 会话查询失败：{}", output.status));
    }
    let list: SessionList = serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("Copilot CLI 会话列表格式无效：{error}"))?;
    Ok(list
        .sessions
        .into_iter()
        .filter_map(|s| s.resume_id)
        .collect())
}

async fn corroborate(
    tasks: Vec<ExecutorTask>,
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
                task_id: task.task_id,
                title: task.title,
                local_session_id: (!task.copilot_session.is_empty()
                    && sessions.contains(&task.copilot_session))
                .then_some(task.copilot_session),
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
                ExecutorTask {
                    task_id: "visible-task".into(),
                    title: "Review".into(),
                    executor: "copilot".into(),
                    runner: "copilot".into(),
                    copilot_session: "observed-session".into(),
                },
                ExecutorTask {
                    task_id: "another-task".into(),
                    title: "Build".into(),
                    executor: "copilot".into(),
                    runner: "copilot".into(),
                    copilot_session: "remote-session".into(),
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
