use std::net::IpAddr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use std::{path::Path, path::PathBuf};

use rumi_core::client::Client;
use serde::Deserialize;
use serde_json::{json, Value};

use rumi_core::protocol::{ClientMsg, DeviceAction, ServerMsg};

struct Connection {
    host: String,
    port: u16,
    token: String,
    owner: Mutex<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DeviceRoute {
    InProcess,
    HubLocal { owner: String },
    PreferredHub { data: PathBuf, owner: String },
}

static CONNECTION: OnceLock<Connection> = OnceLock::new();
type HubDispatch =
    Arc<dyn Fn(DeviceAction, String, String, String) -> Result<Value, String> + Send + Sync>;
static HUB_DISPATCH: Mutex<Option<HubDispatch>> = Mutex::new(None);
const WAIT: Duration = Duration::from_secs(8);

pub(crate) fn configure(host: &str, port: u16, token: &str) {
    CONNECTION.get_or_init(|| Connection {
        host: host.into(),
        port,
        token: token.into(),
        owner: Mutex::new(String::new()),
    });
}

pub(crate) fn set_owner(name: &str) {
    if let Some(connection) = CONNECTION.get() {
        *connection.owner.lock().unwrap() = name.into();
    }
}

pub(crate) fn install_hub_dispatch(dispatch: HubDispatch) {
    *HUB_DISPATCH.lock().unwrap() = Some(dispatch);
}

pub(crate) fn clear_hub_dispatch() {
    HUB_DISPATCH.lock().unwrap().take();
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DeviceArgs {
    pub(crate) action: DeviceAction,
    #[serde(default)]
    pub(crate) target: String,
    #[serde(default)]
    pub(crate) text: String,
}

pub(crate) fn list_devices() -> Result<Value, String> {
    request_with_route(DeviceArgs {
        action: DeviceAction::List,
        target: String::new(),
        text: String::new(),
    })
}

pub(crate) async fn list_devices_async() -> Result<Value, String> {
    request_with_route_async(DeviceArgs {
        action: DeviceAction::List,
        target: String::new(),
        text: String::new(),
    })
    .await
}

pub(crate) fn ping_device(target: &str) -> Result<Value, String> {
    request_with_route(DeviceArgs {
        action: DeviceAction::Ping,
        target: target.trim().to_string(),
        text: String::new(),
    })
}

pub(crate) async fn ping_device_async(target: &str) -> Result<Value, String> {
    request_with_route_async(DeviceArgs {
        action: DeviceAction::Ping,
        target: target.trim().to_string(),
        text: String::new(),
    })
    .await
}

pub(crate) fn reach_connection_status(target: &str) -> Result<Value, String> {
    if target.trim().is_empty() {
        return Err("连接状态需要从设备列表取得精确 target".into());
    }
    let result = ping_device(target)?;
    Ok(json!({"hub_authenticated":true,"device":result}))
}

pub(crate) async fn reach_connection_status_async(target: &str) -> Result<Value, String> {
    if target.trim().is_empty() {
        return Err("连接状态需要从设备列表取得精确 target".into());
    }
    let result = ping_device_async(target).await?;
    Ok(json!({"hub_authenticated":true,"device":result}))
}

fn request_with_route(args: DeviceArgs) -> Result<Value, String> {
    let route = resolve_device_route(
        CONNECTION.get().is_some(),
        hub_dispatch_available(),
        crate::data_dir(),
        crate::client::saved_name(),
        || crate::cli::data_dir(None),
    );
    match route {
        DeviceRoute::InProcess => {
            let connection = CONNECTION
                .get()
                .ok_or("当前进程没有 Rumi 连接，设备工具不可用")?;
            request(connection, args)
        }
        DeviceRoute::HubLocal { owner } => request_from_hub_dispatch(args, owner),
        DeviceRoute::PreferredHub { data, owner } => request_from_data(&data, args, owner),
    }
}

async fn request_with_route_async(args: DeviceArgs) -> Result<Value, String> {
    let route = resolve_device_route(
        CONNECTION.get().is_some(),
        hub_dispatch_available(),
        crate::data_dir(),
        crate::client::saved_name(),
        || crate::cli::data_dir(None),
    );
    match route {
        DeviceRoute::InProcess => {
            let connection = CONNECTION
                .get()
                .ok_or("当前进程没有 Rumi 连接，设备工具不可用")?;
            request_async(connection, args).await
        }
        DeviceRoute::HubLocal { owner } => request_from_hub_dispatch(args, owner),
        DeviceRoute::PreferredHub { data, owner } => {
            request_from_data_async(&data, args, owner).await
        }
    }
}

pub(crate) fn device_status(data: &std::path::Path, target: &str) -> Result<Value, String> {
    let mut result = request_from_data(
        data,
        DeviceArgs {
            action: DeviceAction::List,
            target: String::new(),
            text: String::new(),
        },
        String::new(),
    )?;
    if !target.is_empty() {
        let rows = result["devices"].as_array_mut().ok_or("Hub 设备响应无效")?;
        rows.retain(|row| row["device"] == target || row["target"] == target);
        if rows.len() != 1 {
            return Err("设备不存在或不唯一；请使用设备列表中的精确 target".into());
        }
    }
    Ok(result)
}

fn resolve_device_route<F>(
    has_in_process_connection: bool,
    has_hub_dispatch: bool,
    process_data_dir: Option<&Path>,
    saved_name: Option<String>,
    fallback_data_dir: F,
) -> DeviceRoute
where
    F: FnOnce() -> PathBuf,
{
    if has_in_process_connection {
        return DeviceRoute::InProcess;
    }
    let owner = saved_name.unwrap_or_else(|| rumi_core::protocol::DEFAULT_SOURCE.to_string());
    if has_hub_dispatch {
        return DeviceRoute::HubLocal { owner };
    }
    let data = process_data_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(fallback_data_dir);
    DeviceRoute::PreferredHub { data, owner }
}

fn request_from_data(data: &Path, args: DeviceArgs, owner: String) -> Result<Value, String> {
    let connection = resolve_connection(data, owner)?;
    request(&connection, args)
}

async fn request_from_data_async(
    data: &Path,
    args: DeviceArgs,
    owner: String,
) -> Result<Value, String> {
    let connection = resolve_connection(data, owner)?;
    request_async(&connection, args).await
}

fn request_from_hub_dispatch(args: DeviceArgs, owner: String) -> Result<Value, String> {
    let Some(dispatch) = HUB_DISPATCH.lock().unwrap().clone() else {
        return Err("本机 Hub 未就绪，设备工具不可用".into());
    };
    dispatch(args.action, args.target, args.text, owner)
}

fn resolve_connection(data: &Path, owner: String) -> Result<Connection, String> {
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
        owner: Mutex::new(owner),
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

fn local_hub_token(data: &Path) -> Option<String> {
    let path = data.join("hub.token");
    let bytes = std::fs::read(path).ok()?;
    let token = String::from_utf8(bytes).ok()?;
    normalize_token(Some(token))
}

fn hub_dispatch_available() -> bool {
    HUB_DISPATCH.lock().unwrap().is_some()
}

pub(crate) fn is_hub_unconfigured_error(error: &str) -> bool {
    error.contains("未配置 Hub 地址")
}

fn request(connection: &Connection, args: DeviceArgs) -> Result<Value, String> {
    let from = connection
        .owner
        .lock()
        .map_err(|_| "设备工具连接身份不可用")?
        .clone();
    let host = connection.host.clone();
    let port = connection.port;
    let token = connection.token.clone();
    super::run_async_in_new_thread(
        "设备工具运行时创建失败",
        "连接状态检查线程异常退出",
        move || request_inner(host, port, token, from, args),
    )
}

async fn request_async(connection: &Connection, args: DeviceArgs) -> Result<Value, String> {
    let from = connection
        .owner
        .lock()
        .map_err(|_| "设备工具连接身份不可用")?
        .clone();
    request_inner(
        connection.host.clone(),
        connection.port,
        connection.token.clone(),
        from,
        args,
    )
    .await
}

async fn request_inner(
    host: String,
    port: u16,
    token: String,
    from: String,
    args: DeviceArgs,
) -> Result<Value, String> {
    tokio::time::timeout(WAIT, async {
        let mut client = Client::connect_silent(&host, port, &token)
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
                action: args.action,
                target: args.target,
                text: args.text,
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

