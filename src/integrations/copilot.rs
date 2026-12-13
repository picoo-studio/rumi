use std::{collections::BTreeSet, time::Duration};

use serde::Deserialize;

#[derive(Deserialize)]
struct SessionList {
    sessions: Vec<Session>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Session {
    resume_id: Option<String>,
}

pub(crate) async fn local_sessions() -> Result<BTreeSet<String>, String> {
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
        .filter_map(|session| session.resume_id)
        .collect())
}
