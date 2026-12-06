use serde::Deserialize;
use serde_json::{json, Value};

use super::Tool;

pub struct Reach;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    #[serde(default)]
    target: Option<String>,
}

impl Tool for Reach {
    fn name(&self) -> &'static str {
        "rumi_reach"
    }

    fn description(&self) -> &'static str {
        "设备与可达性的唯一入口：省略 target 列出可访问设备，传 target 连到那台机器；路由在内部选定。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type":"object","additionalProperties":false,
            "properties":{
                "target":{"type":"string","description":"设备或 Agent 名称；省略时列出可访问设备"}
            }
        })
    }

    fn call(&self, args: &Value) -> Result<Value, String> {
        let args: Args = serde_json::from_value(args.clone())
            .map_err(|error| format!("到机参数无效：{error}"))?;
        match nonempty_target(&args.target) {
            Some(target) => reach_target(target),
            None => crate::agent::tools::devices::list_devices(),
        }
    }
}

pub(crate) async fn call_async(args: &Value) -> Result<Value, String> {
    let args: Args =
        serde_json::from_value(args.clone()).map_err(|error| format!("到机参数无效：{error}"))?;
    match nonempty_target(&args.target) {
        Some(target) => reach_target_async(target).await,
        None => crate::agent::tools::devices::list_devices_async().await,
    }
}

fn nonempty_target(target: &Option<String>) -> Option<&str> {
    target
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn reach_target(target: &str) -> Result<Value, String> {
    reach_with(
        target,
        crate::agent::tools::devices::reach_connection_status,
        crate::agent::tools::tailscale::reach_probe,
    )
}

async fn reach_target_async(target: &str) -> Result<Value, String> {
    match crate::agent::tools::devices::reach_connection_status_async(target).await {
        Ok(result) => Ok(json!({"route":"hub","result":result})),
        Err(error) if crate::agent::tools::devices::is_hub_unconfigured_error(&error) => Err(error),
        Err(hub_error) => Ok(json!({
            "route":"ssh_fallback",
            "hub_error":hub_error,
            "result":crate::agent::tools::tailscale::reach_probe(target)?
        })),
    }
}

fn reach_with<FH, FS>(target: &str, hub: FH, ssh: FS) -> Result<Value, String>
where
    FH: FnOnce(&str) -> Result<Value, String>,
    FS: FnOnce(&str) -> Result<Value, String>,
{
    match hub(target) {
        Ok(result) => Ok(json!({"route":"hub","result":result})),
        Err(error) if crate::agent::tools::devices::is_hub_unconfigured_error(&error) => Err(error),
        Err(hub_error) => Ok(json!({
            "route":"ssh_fallback",
            "hub_error":hub_error,
            "result":ssh(target)?
        })),
    }
}

