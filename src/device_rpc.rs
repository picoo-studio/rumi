use std::net::IpAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rumi_core::client::Client;
use serde_json::{json, Value};

use rumi_core::protocol::{ClientMsg, DeviceAction, ServerMsg};

struct Connection {
    host: String,
    port: u16,
    token: String,
}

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
    request_with_route(DeviceAction::List, String::new()).await
}

pub(crate) async fn reach_connection_status(target: &str) -> Result<Value, String> {
    let target = target.trim();
    if target.is_empty() {
        return Err("连接状态需要从设备列表取得精确 target".into());
    }
    let result = request_with_route(DeviceAction::Ping, target.to_string()).await?;
    Ok(json!({"hub_authenticated":true,"device":result}))
}

async fn request_with_route(action: DeviceAction, target: String) -> Result<Value, String> {
    let owner = crate::client::saved_name()
        .unwrap_or_else(|| rumi_core::protocol::DEFAULT_SOURCE.to_string());
    let dispatch = HUB_DISPATCH.lock().unwrap().clone();
    if let Some(dispatch) = dispatch {
        return dispatch(action, target, String::new(), owner);
    }
    let fallback;
    let data = match crate::data_dir() {
        Some(data) => data,
        None => {
            fallback = crate::cli::data_dir(None);
            &fallback
        }
    };
    resolve_connection(data)?
        .request(owner, action, target)
        .await
}

pub(crate) async fn device_status(data: &Path, target: &str) -> Result<Value, String> {
    let mut result = resolve_connection(data)?
        .request(String::new(), DeviceAction::List, String::new())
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

fn resolve_connection(data: &Path) -> Result<Connection, String> {
    let hub = crate::client::device::load_preferred_hub(data)?;
    let mut host = hub.host.and_then(|host| normalize_host(&host));
    let mut port = hub.port;
    let mut token = normalize_token(hub.token);
    if host.is_none() {
        if let Some((local_host, local_port)) = local_hub_address(data) {
            host = Some(local_host);
            port = Some(local_port);
        }
    }
    if token.is_none() {
        token = local_hub_token(data);
    }
    let host = host.ok_or(
        "未配置 Hub 地址（未发现 prefer-hub host，且本机没有可用的 hub 地址），设备工具不可用",
    )?;
    Ok(Connection {
        host,
        port: port.unwrap_or(8787),
        token: token.unwrap_or_default(),
    })
}

fn local_hub_address(data: &Path) -> Option<(String, u16)> {
    let launch = crate::cli::read_hub_meta(data)?.launch?;
    let host = normalize_host(&launch.host)?;
    Some((host, launch.port))
}

fn normalize_host(host: &str) -> Option<String> {
    let host = host.trim().to_string();
    if host.is_empty() {
        return None;
    }
    let parsed = host.trim_matches(['[', ']']).parse::<IpAddr>().ok();
    if parsed.is_some_and(|ip| ip.is_unspecified()) {
        return Some("127.0.0.1".into());
    }
    Some(host)
}

fn normalize_token(token: Option<String>) -> Option<String> {
    let token = token?;
    let trimmed = token.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// 本机 hub 口令：先 rumi.key 的 hub_token，再 {data}/hub.token 文件。
fn local_hub_token(data: &Path) -> Option<String> {
    crate::config::hub_token(data)
}

pub(crate) fn is_hub_unconfigured_error(error: &str) -> bool {
    error.contains("未配置 Hub 地址")
}

impl Connection {
    async fn request(
        &self,
        from: String,
        action: DeviceAction,
        target: String,
    ) -> Result<Value, String> {
        tokio::time::timeout(WAIT, async {
            let mut client = Client::connect_silent(&self.host, self.port, &self.token)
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
                    text: String::new(),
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
}
