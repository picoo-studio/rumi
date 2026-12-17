//! reach：到另一台机器的唯一入口——名册、探活、远端命令。
//!
//! 派单不在此列：卡只由 `rumi_task create` 建（acceptance／dispatch 必填），reach 只负责把目标找出来。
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

pub(crate) fn ssh(target: &str, command: &str, timeout: Duration) -> Result<Value, String> {
    crate::integrations::tailscale::ssh_exec(target, command, timeout)
}
