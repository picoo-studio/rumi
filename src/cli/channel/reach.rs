use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    #[serde(default)]
    target: Option<String>,
}

pub(super) async fn call(args: Value) -> Result<Value, String> {
    let args: Args =
        serde_json::from_value(args).map_err(|error| format!("到机参数无效：{error}"))?;
    let target = args
        .target
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    match target {
        Some(target) => reach_target(target).await,
        None => crate::device_rpc::list_devices().await,
    }
}

async fn reach_target(target: &str) -> Result<Value, String> {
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
