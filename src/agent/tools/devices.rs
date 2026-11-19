use std::sync::{Mutex, OnceLock};
use std::time::Duration;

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
        let connection = CONNECTION
            .get()
            .ok_or("当前进程没有 Rumi 连接，设备工具不可用")?;
        let result = request(connection, args)?;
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

fn request_from_data(data: &std::path::Path, args: Args) -> Result<Value, String> {
    let hub = crate::client::device::load_preferred_hub(data)?;
    let host = hub.host.ok_or("未配置 Hub 地址，不能验证目标 Hub")?;
    let connection = Connection {
        host,
        port: hub.port.unwrap_or(8787),
        token: hub.token.unwrap_or_default(),
        owner: Mutex::new(String::new()),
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
    use super::*;
    use crate::agent::perm::default_policy;
    use rumi_core::client::{Client, Join};

    #[test]
    fn device_tools_validate_arguments_and_respect_permissions() {
        for args in [
            json!({}),
            json!({"action":"other"}),
            json!({"action":"ping"}),
            json!({"action":"connection_status"}),
            json!({"action":"connection_status","target":"alice/desk","text":"ignored"}),
            json!({"action":"assign","target":"alice/desk/alice"}),
            json!({"action":"list","text":"do not ignore"}),
            json!({"action":"list","token":"do not accept credentials"}),
        ] {
            assert!(Devices.call(&args).is_err(), "{args}");
        }
        let definitions = super::super::advertised_for(&default_policy());
        assert!(definitions
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["name"] == "rumi_devices"));
        let deny = crate::agent::perm::Policy::AllowList {
            patterns: vec!["rumi_echo".into()],
        };
        assert_eq!(
            super::super::invoke(
                &super::super::builtin(),
                &deny,
                "rumi_devices",
                &json!({"action":"list"})
            )
            .result_type,
            "failure"
        );
    }

    #[tokio::test]
    async fn deployment_cli_status_reads_hub_without_receipt_or_credentials_in_output() {
        let dir = crate::test_util::scratch();
        let hub = crate::hub::start_hub("127.0.0.1", 0, "fixture-secret".into(), dir.clone())
            .await
            .unwrap();
        let mut agent = Client::connect("127.0.0.1", hub.addr.port()).await.unwrap();
        agent
            .join(Join {
                name: "fixture".into(),
                token: "fixture-secret".into(),
                agent: true,
                device: "desk".into(),
                ..Join::chat("fixture", "fixture-secret")
            })
            .await
            .unwrap();
        assert!(matches!(
            agent.recv().await.unwrap().unwrap(),
            ServerMsg::Ok { .. }
        ));
        let mut state = crate::protocol::DeploymentState::default();
        state.repository.head = Some("abcdef1".into());
        state.repository.dirty = Some(true);
        state.repository.behind = Some(2);
        agent
            .send(crate::device_state::status_message(state.clone()))
            .await
            .unwrap();
        loop {
            let msg = tokio::time::timeout(Duration::from_secs(2), agent.recv())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            if matches!(msg, ServerMsg::Presence { ref devices, .. }
                if devices.iter().any(|device| device.deployment == Some(state.clone())))
            {
                break;
            }
        }
        std::fs::write(
            dir.join("prefer-hub.json"),
            json!({"host":"127.0.0.1","port":hub.addr.port(),"token":"fixture-secret"}).to_string(),
        )
        .unwrap();
        let status_dir = dir.clone();
        let result =
            tokio::task::spawn_blocking(move || device_status(&status_dir, "fixture/desk"))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(result["devices"].as_array().unwrap().len(), 1);
        assert_eq!(
            result["devices"][0]["deployment"],
            serde_json::to_value(state).unwrap()
        );
        assert!(!result.to_string().contains("fixture-secret"));
        let status_dir = dir.clone();
        assert!(
            tokio::task::spawn_blocking(move || device_status(&status_dir, "missing"))
                .await
                .unwrap()
                .unwrap_err()
                .contains("不存在或不唯一")
        );
        hub.shutdown().await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn device_tools_transport_lists_assigns_and_times_out_without_device_ack() {
        let dir = std::env::temp_dir().join(format!("rumi-device-tool-{}", crate::protocol::nid()));
        let hub = crate::hub::start_hub("127.0.0.1", 0, "test-secret".into(), dir.clone())
            .await
            .unwrap();
        let port = hub.addr.port();
        // Use the raw transport so the fixture, not Client's pump, controls probe replies.
        let mut agent = tokio::net::TcpStream::connect(hub.addr).await.unwrap();
        crate::wire::write_msg(
            &mut agent,
            &ClientMsg::Join {
                name: "alice".into(),
                token: "test-secret".into(),
                agent: true,
                editor: false,
                silent: false,
                device: "desk".into(),
                client_kind: crate::protocol::ClientKind::Desktop,
                session: String::new(),
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            crate::wire::read_msg::<ServerMsg>(&mut agent)
                .await
                .unwrap(),
            ServerMsg::Ok { .. }
        ));
        let connection = || Connection {
            host: "127.0.0.1".into(),
            port,
            token: "test-secret".into(),
            owner: Mutex::new("alice".into()),
        };
        let conn = connection();
        let listed = tokio::task::spawn_blocking(move || {
            request(
                &conn,
                Args {
                    action: DeviceAction::List,
                    target: String::new(),
                    text: String::new(),
                },
            )
        })
        .await
        .unwrap()
        .unwrap();
        let target = listed["devices"][0]["agents"][0]["target"]
            .as_str()
            .unwrap()
            .to_string();
        let physical = listed["devices"][0]["target"].as_str().unwrap().to_string();
        assert_eq!(target, "alice/desk/alice");

        std::fs::write(
            dir.join("prefer-hub.json"),
            json!({"host":"127.0.0.1","port":port,"token":"test-secret"}).to_string(),
        )
        .unwrap();
        let status_dir = dir.clone();
        let status_target = physical.clone();
        let status =
            tokio::task::spawn_blocking(move || connection_status(&status_dir, &status_target));
        loop {
            let message = tokio::time::timeout(
                Duration::from_secs(2),
                crate::wire::read_msg::<ServerMsg>(&mut agent),
            )
            .await
            .unwrap()
            .unwrap();
            if let ServerMsg::DevicePing { id } = message {
                crate::wire::write_msg(&mut agent, &ClientMsg::DevicePong { id })
                    .await
                    .unwrap();
                break;
            }
        }
        let status = status.await.unwrap().unwrap();
        assert_eq!(status["hub_authenticated"], true);
        assert_eq!(status["device"]["acknowledged"], true);

        std::fs::write(
            dir.join("prefer-hub.json"),
            json!({"host":"127.0.0.1","port":port,"token":"wrong-test-secret"}).to_string(),
        )
        .unwrap();
        let status_dir = dir.clone();
        let status_target = physical.clone();
        let error =
            tokio::task::spawn_blocking(move || connection_status(&status_dir, &status_target))
                .await
                .unwrap()
                .unwrap_err();
        assert!(!error.contains("wrong-test-secret"), "{error}");

        let conn = connection();
        let assigned = tokio::task::spawn_blocking(move || {
            request(
                &conn,
                Args {
                    action: DeviceAction::Assign,
                    target,
                    text: "run only on desk".into(),
                },
            )
        })
        .await
        .unwrap()
        .unwrap();
        assert!(assigned["job_id"].as_str().is_some_and(|id| !id.is_empty()));
        assert_eq!(assigned["status"], "queued");
        loop {
            if let ServerMsg::Job {
                job_id,
                text,
                voice,
                ..
            } = tokio::time::timeout(
                Duration::from_secs(2),
                crate::wire::read_msg::<ServerMsg>(&mut agent),
            )
            .await
            .unwrap()
            .unwrap()
            {
                assert_eq!(job_id, assigned["job_id"].as_str().unwrap());
                assert!(text.contains("run only on desk"));
                assert!(voice.is_empty());
                break;
            }
        }
        let conn = connection();
        let probe_target = physical.clone();
        let ping = tokio::task::spawn_blocking(move || {
            request(
                &conn,
                Args {
                    action: DeviceAction::Ping,
                    target: probe_target,
                    text: String::new(),
                },
            )
        });
        loop {
            let message = tokio::time::timeout(
                Duration::from_secs(2),
                crate::wire::read_msg::<ServerMsg>(&mut agent),
            )
            .await
            .unwrap()
            .unwrap();
            if let ServerMsg::DevicePing { id } = message {
                crate::wire::write_msg(&mut agent, &ClientMsg::DevicePong { id })
                    .await
                    .unwrap();
                break;
            }
        }
        assert_eq!(ping.await.unwrap().unwrap()["acknowledged"], true);
        let conn = connection();
        let error = tokio::task::spawn_blocking(move || {
            request(
                &conn,
                Args {
                    action: DeviceAction::Ping,
                    target: physical,
                    text: String::new(),
                },
            )
        })
        .await
        .unwrap()
        .unwrap_err();
        assert!(error.contains("未取得设备回执"), "{error}");
        assert!(error.contains("超时"), "{error}");
        drop(agent);
        hub.shutdown().await;
        std::fs::remove_dir_all(dir).unwrap();
    }
}
