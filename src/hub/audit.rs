//! hub 侧任务审核：先快照活 job，再在阻塞线程跑引擎，不占登录热路径。

use super::*;
use crate::audit::{self, Options, Snapshot};
use crate::protocol::{ClientMsg, ServerMsg};
use std::collections::BTreeSet;
use std::sync::Arc;
use tokio::sync::Mutex;

pub(super) struct Request {
    pub reply_to: String,
    pub data: std::path::PathBuf,
    pub snap: Snapshot,
    pub opts: Options,
}

impl Inner {
    pub(super) fn audit_snapshot(&self) -> Snapshot {
        let mut snap = Snapshot {
            live_jobs: self.jobs.keys().cloned().collect(),
            rumi_dev: crate::client::device::load_linked_devices(&self.data)
                .devices
                .into_iter()
                .filter(|name| {
                    crate::client::device::device_has_role(
                        &self.data,
                        name,
                        crate::hub::scheduler::RUMI_DEV_ROLE,
                    )
                })
                .collect(),
            agent_devices: Default::default(),
        };
        for ((agent, _owner, device), _) in &self.device_mounts {
            if agent.is_empty() || device.is_empty() {
                continue;
            }
            snap.agent_devices
                .entry(agent.clone())
                .or_insert_with(BTreeSet::new)
                .insert(device.clone());
        }
        snap
    }

    pub(super) fn begin_audit(&self, who: &str, msg: ClientMsg) -> Result<Request, String> {
        match msg {
            ClientMsg::AuditRun { dry, task_id, from } => {
                let from = from.unwrap_or_default();
                let from = if from.trim().is_empty() {
                    who.to_string()
                } else {
                    from
                };
                if from.trim().is_empty() {
                    return Err("缺少 --from".into());
                }
                Ok(Request {
                    reply_to: who.to_string(),
                    data: self.data.clone(),
                    snap: self.audit_snapshot(),
                    opts: Options { dry, task_id, from },
                })
            }
            _ => Err("不是审核请求".into()),
        }
    }

    pub(super) fn audit_query(&self, msg: ClientMsg) -> Result<String, String> {
        match msg {
            ClientMsg::AuditQuery { action, id, .. } => match action.as_str() {
                "status" => Ok(audit::status_text(&self.data)),
                "show" => {
                    let run = if id.trim().is_empty() {
                        audit::latest_run(&self.data)
                    } else {
                        audit::load_run(&self.data, id.trim())
                    };
                    match run {
                        Some(run) => Ok(audit::format_run(&run)),
                        None if id.trim().is_empty() => Ok("还没有审核记录".into()),
                        None => Err(format!("没有这条审核记录: {id}")),
                    }
                }
                other => Err(format!("未知审核查询 {other}")),
            },
            _ => Err("不是审核查询".into()),
        }
    }
}

pub(super) async fn finish(hub: Arc<Mutex<Inner>>, req: Request) {
    let reply_to = req.reply_to.clone();
    let result = tokio::task::spawn_blocking(move || audit::run(&req.data, &req.snap, &req.opts))
        .await
        .map_err(|e| format!("审核线程失败: {e}"))
        .and_then(|r| r.map_err(|e| e.to_string()));
    let mut state = hub.lock().await;
    let msg = match result {
        Ok(run) => {
            state.schedule();
            ServerMsg::Sys {
                text: audit::format_run(&run),
                ts: now_ms(),
            }
        }
        Err(message) => ServerMsg::Err { message },
    };
    state.send_to(&reply_to, &msg);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::task::{self, TaskRecord, TaskStatus};
    use crate::protocol::nid;
    use rumi_core::client::Client;

    #[tokio::test]
    async fn audit_run_over_hub_calibrates_stale_task() {
        let dir = std::env::temp_dir().join(format!("rumi-audit-hub-{}", nid()));
        std::fs::create_dir_all(dir.join("log/task")).unwrap();
        let now = now_ms();
        for (id, title) in [
            ("fiction-hub-a", "改同一文件甲"),
            ("fiction-hub-b", "改同一文件乙"),
        ] {
            task::save(
                &dir,
                &TaskRecord {
                    id: id.into(),
                    title: title.into(),
                    goal: "保持".into(),
                    status: TaskStatus::Queued,
                    resources: vec!["file:src/fiction.rs".into()],
                    created_ms: now,
                    updated_ms: now,
                    ..Default::default()
                },
            )
            .unwrap();
        }
        let token = "secret-token";
        let hub = crate::hub::start_hub("127.0.0.1", 0, token.into(), dir.clone())
            .await
            .unwrap();
        let addr = hub.addr;
        let mut client = Client::connect_silent(&addr.ip().to_string(), addr.port(), token)
            .await
            .unwrap();
        match tokio::time::timeout(std::time::Duration::from_secs(5), client.recv()).await {
            Ok(Some(Ok(ServerMsg::Ok { .. }))) => {}
            other => panic!("login failed: {other:?}"),
        }
        client
            .send(ClientMsg::AuditRun {
                dry: false,
                task_id: String::new(),
                from: Some("织".into()),
            })
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut text = String::new();
        while std::time::Instant::now() < deadline {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            match tokio::time::timeout(left, client.recv()).await {
                Ok(Some(Ok(ServerMsg::Sys { text: body, .. }))) => {
                    text = body;
                    break;
                }
                Ok(Some(Ok(ServerMsg::Err { message }))) => panic!("{message}"),
                Ok(Some(Ok(_))) => continue,
                other => panic!("unexpected {other:?}"),
            }
        }
        assert!(
            text.contains("fiction-hub-a") && text.contains("同时占用"),
            "unexpected report: {text}"
        );
        assert_eq!(task::load(&dir, "fiction-hub-a").unwrap().goal, "保持");
        assert_eq!(
            task::load(&dir, "fiction-hub-a").unwrap().status,
            TaskStatus::Queued
        );
        hub.shutdown().await;
        std::fs::remove_dir_all(&dir).ok();
    }
}
