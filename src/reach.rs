//! reach：到另一台机器的唯一入口——名册、探活、派单、远端命令。
//!
//! 传输细节（Hub 的设备 RPC、tailscale ssh）收在本文件之下，调用方只见 reach。

use std::time::Duration;

use serde_json::{json, Value};

pub(crate) async fn list() -> Result<Value, String> {
    crate::device_rpc::list_devices().await
}

/// 探活先走 Hub；只有「没配 Hub 地址」直接报错，其余失败回落 ssh 探一次。
pub(crate) async fn probe(target: &str) -> Result<Value, String> {
    match crate::device_rpc::reach_connection_status(target).await {
        Ok(result) => Ok(json!({"route":"hub","result":result})),
        Err(error) if crate::device_rpc::is_hub_unconfigured_error(&error) => Err(error),
        Err(hub_error) => Ok(json!({
            "route":"ssh_fallback",
            "hub_error":hub_error,
            "result":crate::integrations::tailscale::reach_probe(target)?
        })),
    }
}

/// 派单由 Hub 按普通任务卡入队，回执里的 job_id 才是真实凭据。
pub(crate) async fn assign(target: &str, text: &str) -> Result<Value, String> {
    crate::device_rpc::assign_device(target, text).await
}

pub(crate) fn ssh(target: &str, command: &str, timeout: Duration) -> Result<Value, String> {
    crate::integrations::tailscale::ssh_exec(target, command, timeout)
}

#[cfg(test)]
mod tests {
    use rumi_core::client::{Client, Join};
    use rumi_core::protocol::ClientKind;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn assign_carries_the_task_text_and_queues_on_the_hub() {
        let data = std::env::temp_dir().join(format!("rumi-reach-{}", rumi_core::protocol::nid()));
        std::fs::create_dir_all(&data).unwrap();
        let hub = crate::hub::start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .expect("启动 hub");
        let client = Client::connect("127.0.0.1", hub.addr.port())
            .await
            .expect("连接 hub");
        client
            .join(Join {
                name: "tester".into(),
                token: String::new(),
                agent: true,
                editor: false,
                silent: false,
                device: "mac".into(),
                client_kind: ClientKind::Desktop,
                session: "reach-test".into(),
            })
            .await
            .expect("入会");
        let mut target = String::new();
        for _ in 0..100 {
            let listed = super::list().await.expect("列设备");
            if let Some(row) = listed["devices"].as_array().and_then(|rows| rows.first()) {
                target = row["agents"]
                    .as_array()
                    .and_then(|agents| agents.first())
                    .and_then(|agent| agent["target"].as_str())
                    .unwrap_or_default()
                    .to_string();
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(!target.is_empty(), "设备席位未登记");
        // 正文必须真的送到 Hub：旧实现恒传空 text，Hub 会回「任务不能为空」。
        let receipt = super::assign(&target, "  干活  ").await.expect("派单");
        assert_eq!(receipt["status"], "queued");
        assert!(receipt["job_id"].as_str().is_some_and(|id| !id.is_empty()));
        let _ = std::fs::remove_dir_all(&data);
    }
}
