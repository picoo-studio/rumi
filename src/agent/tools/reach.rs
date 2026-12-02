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
        "Single entry for devices and reachability. Omit target to list exact device targets on the current hub; pass a target to reach that machine. Hub is tried first and fallback is chosen internally; callers do not choose routing."
    }

    fn parameters(&self) -> Value {
        json!({
            "type":"object","additionalProperties":false,
            "properties":{
                "target":{"type":"string","description":"Exact machine or agent target; omit to list hub device targets"}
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reach_schema_does_not_expose_route_selection() {
        let params = Reach.parameters();
        let json = params.to_string();
        assert!(!json.contains("\"action\""));
        assert!(!json.contains("hub 或 SSH"));
        assert!(!Reach.description().contains("请选择"));
    }

    #[test]
    fn reach_uses_hub_when_available() {
        let result = reach_with(
            "fictional-target",
            |_| Ok(json!({"hub_authenticated":true})),
            |_| Err("should not run".into()),
        )
        .unwrap();
        assert_eq!(result["route"], "hub");
    }

    #[test]
    fn reach_falls_back_to_ssh_when_hub_route_fails() {
        let result = reach_with(
            "fictional-target",
            |_| Err("Hub 已断开".into()),
            |_| Ok(json!({"target":"u@fictional","exit_code":0})),
        )
        .unwrap();
        assert_eq!(result["route"], "ssh_fallback");
        assert_eq!(result["result"]["exit_code"], 0);
    }

    #[test]
    fn reach_keeps_missing_hub_config_error() {
        let err = reach_with(
            "fictional-target",
            |_| Err("未配置 Hub 地址（未发现 prefer-hub host，且本机没有可用的 hub 地址），设备工具不可用".into()),
            |_| Ok(json!({"target":"u@fictional","exit_code":0})),
        )
        .unwrap_err();
        assert_eq!(
            err,
            "未配置 Hub 地址（未发现 prefer-hub host，且本机没有可用的 hub 地址），设备工具不可用"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn call_async_does_not_panic_inside_multi_thread_runtime_worker() {
        let result = tokio::task::spawn(async move { call_async(&json!({"target":" "})).await })
            .await
            .unwrap();
        // 空白 target 不算指定目标：回落到设备清单（可能因本机无 hub 而报错），
        // 关键是不 panic、不把空白当目标去连。
        match result {
            Ok(value) => assert!(value.is_object() || value.is_array(), "{value}"),
            Err(error) => assert!(!error.is_empty()),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn call_async_does_not_panic_inside_current_thread_runtime_worker() {
        let result = tokio::task::spawn(async move { call_async(&json!({"target":" "})).await })
            .await
            .unwrap();
        match result {
            Ok(value) => assert!(value.is_object() || value.is_array(), "{value}"),
            Err(error) => assert!(!error.is_empty()),
        }
    }

    #[test]
    fn blank_or_missing_target_lists_instead_of_requiring_a_target() {
        assert!(nonempty_target(&None).is_none());
        assert!(nonempty_target(&Some(String::new())).is_none());
        assert!(nonempty_target(&Some("   ".into())).is_none());
        assert_eq!(
            nonempty_target(&Some("fictional-target".into())),
            Some("fictional-target")
        );
        let params = Reach.parameters();
        assert!(!params.to_string().contains("required"));
        assert!(Reach.description().contains("Omit target to list"));
    }
}
