use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use std::{path::Path, path::PathBuf};

use rumi_core::client::Client;
use serde::Deserialize;
use serde_json::{json, Value};

use super::Tool;
use crate::protocol::{ClientMsg, DeviceAction, ServerMsg};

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
    PreferredHub { data: PathBuf, owner: String },
}

static CONNECTION: OnceLock<Connection> = OnceLock::new();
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    action: DeviceAction,
    #[serde(default)]
    target: String,
    #[serde(default)]
    text: String,
}

impl Tool for Devices {
    fn name(&self) -> &'static str {
        "rumi_devices"
    }

    fn description(&self) -> &'static str {
        "Manage devices on the current Rumi hub. list returns exact agent targets; ping and connection_status wait for a receipt; assign only queues work. tunnel_connect creates a temporary local SSH tunnel to a uniquely resolved Tailscale device, without switching or starting a runner. tunnel_status only checks that tunnel; it does not prove Hub authentication."
    }

    fn parameters(&self) -> Value {
        json!({
            "type":"object","additionalProperties":false,
            "properties":{
                "action":{"type":"string","enum":["list","ping","assign","connection_status","tunnel_connect","tunnel_status"]},
                "target":{"type":"string","description":"Copy an exact device or agent target from list for ping; assign requires an agent target"},
                "text":{"type":"string","description":"Task text; required only for assign"},
                "local_port":{"type":"integer","minimum":1,"maximum":65535},
                "remote_port":{"type":"integer","minimum":1,"maximum":65535}
            },
            "required":["action"]
        })
    }

    fn call(&self, args: &Value) -> Result<Value, String> {
        let action = args.get("action").and_then(Value::as_str);
        if matches!(action, Some("tunnel_connect" | "tunnel_status")) {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct TunnelArgs {
                action: String,
                #[serde(default)]
                target: String,
                local_port: Option<u16>,
                remote_port: Option<u16>,
            }
            let opts: TunnelArgs = serde_json::from_value(args.clone())
                .map_err(|error| format!("隧道参数无效：{error}"))?;
            let data = crate::data_dir().ok_or("当前进程没有数据目录")?;
            return if opts.action == "tunnel_status" {
                if !opts.target.is_empty()
                    || opts.local_port.is_some()
                    || opts.remote_port.is_some()
                {
                    return Err("tunnel_status 不接受其他参数".into());
                }
                crate::hub_tunnel::status(data)
            } else {
                if opts.target.trim().is_empty() {
                    return Err("tunnel_connect 需要 Tailscale 目标设备".into());
                }
                crate::hub_tunnel::connect(
                    data,
                    &opts.target,
                    opts.local_port.ok_or("tunnel_connect 需要 local_port")?,
                    opts.remote_port.ok_or("tunnel_connect 需要 remote_port")?,
                )
            };
        }
        let mut args = args.clone();
        let status = args.get("action").and_then(Value::as_str) == Some("connection_status");
        if status {
            args["action"] = json!("ping");
        }
        let args: Args =
            serde_json::from_value(args).map_err(|error| format!("设备工具参数无效：{error}"))?;
        if args.action != DeviceAction::List && args.target.trim().is_empty() {
            return Err("设备工具缺少 target；请从 list 复制精确目标".into());
        }
        if args.action == DeviceAction::Assign && args.text.trim().is_empty() {
            return Err("设备派发缺少 text".into());
        }
        if args.action == DeviceAction::List && (!args.target.is_empty() || !args.text.is_empty())
            || args.action == DeviceAction::Ping && !args.text.is_empty()
        {
            return Err("此设备操作不接受 target/text 等多余参数".into());
        }
        let route = resolve_device_route(
            CONNECTION.get().is_some(),
            crate::data_dir(),
            crate::client::saved_name(),
            || crate::cli::data_dir(None),
        );
        let result = match route {
            DeviceRoute::InProcess => {
                let connection = CONNECTION
                    .get()
                    .ok_or("当前进程没有 Rumi 连接，设备工具不可用")?;
                request(connection, args)?
            }
            DeviceRoute::PreferredHub { data, owner } => request_from_data(&data, args, owner)?,
        };
        if status {
            Ok(json!({"hub_authenticated":true,"device":result}))
        } else {
            Ok(result)
        }
    }
}

pub(crate) fn connection_status(data: &std::path::Path, target: &str) -> Result<Value, String> {
    if target.trim().is_empty() {
        return Err("连接状态需要从设备列表取得精确 target".into());
    }
    let result = request_from_data(
        data,
        Args {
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
        Args {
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
    let data = process_data_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(fallback_data_dir);
    let owner = saved_name.unwrap_or_else(|| crate::protocol::DEFAULT_SOURCE.to_string());
    DeviceRoute::PreferredHub { data, owner }
}

fn request_from_data(data: &Path, args: Args, owner: String) -> Result<Value, String> {
    let hub = crate::client::device::load_preferred_hub(data)?;
    let host = hub
        .host
        .ok_or("未配置 Hub 地址（prefer-hub.json 缺少 host），设备工具不可用")?;
    let connection = Connection {
        host,
        port: hub.port.unwrap_or(8787),
        token: hub.token.unwrap_or_default(),
        owner: Mutex::new(owner),
    };
    let result = std::thread::spawn(move || request(&connection, args))
        .join()
        .map_err(|_| "连接状态检查线程异常退出".to_string())??;
    Ok(result)
}

fn request(connection: &Connection, args: Args) -> Result<Value, String> {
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
                let request_id = crate::protocol::nid();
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
    use super::{request_from_data, resolve_device_route, Args, DeviceRoute};
    use crate::protocol::DeviceAction;
    use std::path::PathBuf;

    #[test]
    fn route_prefers_in_process_connection() {
        let route = resolve_device_route(true, None, None, || PathBuf::from("/tmp/fallback"));
        assert_eq!(route, DeviceRoute::InProcess);
    }

    #[test]
    fn route_uses_fallback_data_dir_when_process_data_missing() {
        let route = resolve_device_route(false, None, Some("SavedUser".into()), || {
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
        let route = resolve_device_route(false, None, None, || PathBuf::from("/tmp/rumi-fallback"));
        assert_eq!(
            route,
            DeviceRoute::PreferredHub {
                data: PathBuf::from("/tmp/rumi-fallback"),
                owner: crate::protocol::DEFAULT_SOURCE.to_string()
            }
        );
    }

    #[test]
    fn route_uses_process_data_dir_without_fallback() {
        let route = resolve_device_route(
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
    fn request_from_data_reports_missing_prefer_hub_host() {
        let data = crate::test_util::scratch();
        let err = request_from_data(
            &data,
            Args {
                action: DeviceAction::List,
                target: String::new(),
                text: String::new(),
            },
            String::new(),
        )
        .unwrap_err();
        assert_eq!(
            err,
            "未配置 Hub 地址（prefer-hub.json 缺少 host），设备工具不可用"
        );
    }
}
