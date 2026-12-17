use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rumi_core::client::Client;
use serde_json::{json, Value};

use rumi_core::protocol::{ClientMsg, DeviceAction, ServerMsg};

use crate::client::device::{rpc_target, HubCandidate};

type HubDispatch =
    Arc<dyn Fn(DeviceAction, String, String, String) -> Result<Value, String> + Send + Sync>;
static HUB_DISPATCH: Mutex<Option<HubDispatch>> = Mutex::new(None);
const WAIT: Duration = Duration::from_secs(8);

pub(crate) fn install_hub_dispatch(dispatch: HubDispatch) {
    *HUB_DISPATCH.lock().unwrap() = Some(dispatch);
}

pub(crate) fn clear_hub_dispatch() {
    HUB_DISPATCH.lock().unwrap().take();
}

pub(crate) async fn list_devices() -> Result<Value, String> {
    request_with_route(DeviceAction::List, String::new(), String::new()).await
}

pub(crate) async fn reach_connection_status(target: &str) -> Result<Value, String> {
    let target = target.trim();
    if target.is_empty() {
        return Err("连接状态需要从设备列表取得精确 target".into());
    }
    let result = request_with_route(DeviceAction::Ping, target.to_string(), String::new()).await?;
    Ok(json!({"hub_authenticated":true,"device":result}))
}

/// 把任务派给设备目标：Hub 按普通任务卡入队，回执里的 job_id 才是真实凭据。
pub(crate) async fn assign_device(target: &str, text: &str) -> Result<Value, String> {
    let target = target.trim();
    let text = text.trim();
    if target.is_empty() {
        return Err("设备派发需要从设备列表取得精确 target".into());
    }
    if text.is_empty() {
        return Err("设备派发需要任务正文".into());
    }
    request_with_route(DeviceAction::Assign, target.to_string(), text.to_string()).await
}

async fn request_with_route(
    action: DeviceAction,
    target: String,
    text: String,
) -> Result<Value, String> {
    let owner = crate::client::saved_name()
        .unwrap_or_else(|| rumi_core::protocol::DEFAULT_SOURCE.to_string());
    let dispatch = HUB_DISPATCH.lock().unwrap().clone();
    if let Some(dispatch) = dispatch {
        return dispatch(action, target, text, owner);
    }
    let route = rpc_target(&crate::data_dir_or_default(), "设备工具不可用")?;
    request(route, owner, action, target, text).await
}

pub(crate) async fn device_status(data: &Path, target: &str) -> Result<Value, String> {
    let mut result = request(
        rpc_target(data, "设备工具不可用")?,
        String::new(),
        DeviceAction::List,
        String::new(),
        String::new(),
    )
    .await?;
    if !target.is_empty() {
        let rows = result["devices"].as_array_mut().ok_or("Hub 设备响应无效")?;
        rows.retain(|row| row["device"] == target || row["target"] == target);
        if rows.len() != 1 {
            return Err("设备不存在或不唯一；请使用设备列表中的精确 target".into());
        }
    }
    Ok(result)
}

pub(crate) fn is_hub_unconfigured_error(error: &str) -> bool {
    error.contains("未配置 Hub 地址")
}

async fn request(
    hub: HubCandidate,
    from: String,
    action: DeviceAction,
    target: String,
    text: String,
) -> Result<Value, String> {
    tokio::time::timeout(WAIT, async {
        let mut client = Client::connect_silent(&hub.host, hub.port, &hub.token)
            .await
            .map_err(|error| format!("连接 Hub 失败：{error}"))?;
        async fn receive(client: &mut Client) -> Result<ServerMsg, String> {
            client
                .recv()
                .await
                .ok_or("Hub 已断开，未取得设备回执")?
                .map_err(|error| format!("设备响应读取失败：{error}"))
        }
        match receive(&mut client).await? {
            ServerMsg::Ok { .. } => {}
            ServerMsg::Err { message } => return Err(message),
            _ => return Err("Hub 未确认设备工具登录".into()),
        }
        let request_id = rumi_core::protocol::nid();
        client
            .send(ClientMsg::Devices {
                id: request_id.clone(),
                action,
                target,
                text,
                from,
            })
            .await
            .map_err(|error| format!("设备请求写出失败（提交结果须核对）：{error}"))?;
        loop {
            match receive(&mut client).await? {
                ServerMsg::DeviceReply { id, result, error } if id == request_id => {
                    if let Some(error) = error {
                        return Err(error);
                    }
                    return result.ok_or_else(|| "设备工具响应缺少结果".into());
                }
                ServerMsg::Err { message } => return Err(message),
                _ => {}
            }
        }
    })
    .await
    .map_err(|_| "设备操作超时，未取得回执；派发结果未知时不可直接重发".to_string())?
}
