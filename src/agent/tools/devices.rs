use std::net::IpAddr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use std::{path::Path, path::PathBuf};

use rumi_core::client::Client;
use serde::Deserialize;
use serde_json::{json, Value};

use super::Tool;
use rumi_core::protocol::{ClientMsg, DeviceAction, ServerMsg};

pub struct Devices;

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

impl Tool for Devices {
    fn name(&self) -> &'static str {
        "rumi_devices"
    }

    fn description(&self) -> &'static str {
        "List devices and probe connectivity on the current Rumi hub. list returns exact targets; ping waits for a receipt."
    }

    fn parameters(&self) -> Value {
        json!({
            "type":"object","additionalProperties":false,
            "properties":{
                "action":{"type":"string","enum":["list","ping"]},
                "target":{"type":"string","description":"Copy an exact target from list for ping"}
            },
            "required":["action"]
        })
    }

    fn call(&self, args: &Value) -> Result<Value, String> {
        let args: DeviceArgs = serde_json::from_value(args.clone())
            .map_err(|error| format!("设备工具参数无效：{error}"))?;
        match args.action {
            DeviceAction::List => {
                if !args.target.is_empty() || !args.text.is_empty() {
                    return Err("list 不接受 target/text 参数".into());
                }
                list_devices()
            }
            DeviceAction::Ping => {
                if args.target.trim().is_empty() {
                    return Err("ping 缺少 target；请从 list 复制精确目标".into());
                }
                if !args.text.is_empty() {
                    return Err("ping 不接受 text 参数".into());
                }
                ping_device(&args.target)
            }
            DeviceAction::Assign => Err("派发请改用 rumi_assign".into()),
        }
    }
}

pub(crate) fn list_devices() -> Result<Value, String> {
    request_with_route(DeviceArgs {
        action: DeviceAction::List,
        target: String::new(),
        text: String::new(),
    })
}

pub(crate) fn ping_device(target: &str) -> Result<Value, String> {
    request_with_route(DeviceArgs {
        action: DeviceAction::Ping,
        target: target.trim().to_string(),
        text: String::new(),
    })
}

pub(crate) fn assign_device(target: &str, text: &str) -> Result<Value, String> {
    request_with_route(DeviceArgs {
        action: DeviceAction::Assign,
        target: target.trim().to_string(),
        text: text.trim().to_string(),
    })
}

pub(crate) fn reach_connection_status(target: &str) -> Result<Value, String> {
    if target.trim().is_empty() {
        return Err("连接状态需要从设备列表取得精确 target".into());
    }
    let result = ping_device(target)?;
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

pub(crate) fn connection_status(data: &std::path::Path, target: &str) -> Result<Value, String> {
    if target.trim().is_empty() {
        return Err("连接状态需要从设备列表取得精确 target".into());
    }
    let result = request_from_data(
        data,
        DeviceArgs {
            action: DeviceAction::Ping,
            target: target.into(),
            text: String::new(),
        },
        String::new(),
    )?;
    Ok(json!({"hub_authenticated":true,"device":result}))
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
    let result = std::thread::spawn(move || request(&connection, args))
        .join()
        .map_err(|_| "连接状态检查线程异常退出".to_string())??;
    Ok(result)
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
    // Tool handlers run on the RPC blocking pool; reuse the normal framed client.
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("设备工具运行时创建失败：{error}"))?
        .block_on(async {
            tokio::time::timeout(WAIT, async {
                let mut client =
                    Client::connect_silent(&connection.host, connection.port, &connection.token)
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
        })
}

#[cfg(test)]
mod tests {
    use super::{request_from_data, resolve_device_route, DeviceArgs, DeviceRoute, Devices};
    use crate::agent::tools::Tool;
    use crate::cli::{HubLaunch, HubMeta};
    use rumi_core::protocol::DeviceAction;
    use serde_json::json;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    #[test]
    fn route_prefers_in_process_connection() {
        let route =
            resolve_device_route(true, false, None, None, || PathBuf::from("/tmp/fallback"));
        assert_eq!(route, DeviceRoute::InProcess);
    }

    #[test]
    fn route_uses_fallback_data_dir_when_process_data_missing() {
        let route = resolve_device_route(false, false, None, Some("SavedUser".into()), || {
            PathBuf::from("/tmp/rumi-fallback")
        });
        assert_eq!(
            route,
            DeviceRoute::PreferredHub {
                data: PathBuf::from("/tmp/rumi-fallback"),
                owner: "SavedUser".into()
            }
        );
    }

    #[test]
    fn route_uses_protocol_default_source_when_saved_name_missing() {
        let route = resolve_device_route(false, false, None, None, || {
            PathBuf::from("/tmp/rumi-fallback")
        });
        assert_eq!(
            route,
            DeviceRoute::PreferredHub {
                data: PathBuf::from("/tmp/rumi-fallback"),
                owner: rumi_core::protocol::DEFAULT_SOURCE.to_string()
            }
        );
    }

    #[test]
    fn route_uses_process_data_dir_without_fallback() {
        let route = resolve_device_route(
            false,
            false,
            Some(std::path::Path::new("/tmp/process-data")),
            Some("SavedUser".into()),
            || PathBuf::from("/tmp/ignored"),
        );
        assert_eq!(
            route,
            DeviceRoute::PreferredHub {
                data: PathBuf::from("/tmp/process-data"),
                owner: "SavedUser".into()
            }
        );
    }

    #[test]
    fn route_uses_hub_local_dispatch_when_available() {
        let route = resolve_device_route(false, true, None, Some("SavedUser".into()), || {
            PathBuf::from("/tmp/ignored")
        });
        assert_eq!(
            route,
            DeviceRoute::HubLocal {
                owner: "SavedUser".into()
            }
        );
    }

    #[test]
    fn request_from_data_reports_missing_hub_address() {
        let data = crate::test_util::scratch();
        let err = request_from_data(
            &data,
            DeviceArgs {
                action: DeviceAction::List,
                target: String::new(),
                text: String::new(),
            },
            String::new(),
        )
        .unwrap_err();
        assert_eq!(
            err,
            "未配置 Hub 地址（未发现 prefer-hub host，且本机没有可用的 hub 地址），设备工具不可用"
        );
    }

    #[test]
    fn request_from_data_falls_back_to_local_hub_meta_and_token() {
        let data = crate::test_util::scratch();
        std::fs::write(data.join("hub.token"), "  fictional-hub-token \n").unwrap();
        let meta = HubMeta {
            pid: 123,
            exe: "/tmp/fictional".into(),
            build: "fictional-build".into(),
            launch: Some(HubLaunch {
                host: "0.0.0.0".into(),
                port: 23456,
                http_port: 0,
                http_allow_ips: Vec::new(),
                token_file: None,
            }),
        };
        std::fs::write(data.join("hub.json"), serde_json::to_vec(&meta).unwrap()).unwrap();
        let conn = super::resolve_connection(&data, "SavedUser".into()).unwrap();
        assert_eq!(conn.host, "127.0.0.1");
        assert_eq!(conn.port, 23456);
        assert_eq!(conn.token, "fictional-hub-token");
    }

    #[test]
    fn request_from_data_prefers_prefer_hub_token_over_local_hub_token() {
        let data = crate::test_util::scratch();
        std::fs::write(data.join("hub.token"), "fictional-hub-token").unwrap();
        std::fs::write(
            data.join("prefer-hub.json"),
            r#"{"host":"127.0.0.1","token":"prefer-token"}"#,
        )
        .unwrap();
        let conn = super::resolve_connection(&data, "SavedUser".into()).unwrap();
        assert_eq!(conn.host, "127.0.0.1");
        assert_eq!(conn.port, 8787);
        assert_eq!(conn.token, "prefer-token");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hub_local_dispatch_list_returns_quickly() {
        let data = crate::test_util::scratch();
        std::fs::create_dir_all(&data).unwrap();
        let hub = crate::hub::start_hub("127.0.0.1", 0, "fictional-token".into(), data.clone())
            .await
            .unwrap();
        let started = Instant::now();
        let result = super::request_from_hub_dispatch(
            DeviceArgs {
                action: DeviceAction::List,
                target: String::new(),
                text: String::new(),
            },
            "SavedUser".into(),
        )
        .unwrap();
        assert!(started.elapsed() < Duration::from_millis(500));
        assert!(result["devices"].is_array());
        hub.shutdown().await;
    }

    #[test]
    fn devices_rejects_assign_and_tunnel_actions() {
        let tool = Devices;
        let assign = tool
            .call(&json!({"action":"assign","target":"fictional","text":"do"}))
            .unwrap_err();
        assert_eq!(assign, "派发请改用 rumi_assign");
        let tunnel = tool
            .call(&json!({"action":"tunnel_connect","target":"fictional","local_port":22,"remote_port":22}))
            .unwrap_err();
        assert!(tunnel.contains("设备工具参数无效"));
    }
}
