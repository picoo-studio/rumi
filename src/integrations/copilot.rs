use std::{collections::BTreeSet, future::Future, time::Duration};

use serde::Deserialize;

use crate::agent::tools::executor_read::ExecutorTask;

pub(crate) struct CopilotList {
    pub(crate) tasks: Vec<CopilotRow>,
    pub(crate) total: usize,
}

pub(crate) struct CopilotRow {
    pub(crate) task_id: String,
    pub(crate) title: String,
    pub(crate) local_session_id: Option<String>,
}

pub(crate) async fn local_tasks(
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
                local_session_id: (!task.session_id.is_empty()
                    && sessions.contains(&task.session_id))
                .then_some(task.session_id),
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
                    session_id: "observed-session".into(),
                },
                ExecutorTask {
                    task_id: "another-task".into(),
                    title: "Build".into(),
                    executor: "copilot".into(),
                    runner: "copilot".into(),
                    session_id: "remote-session".into(),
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
