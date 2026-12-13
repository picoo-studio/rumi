use crate::integrations::aide::channel as aide;
mod cron;

use serde::Deserialize;
use serde_json::{json, Value};
use std::io::IsTerminal;

const HELP: &str = "\
rumi channel <aide|cron|reach> [--data DIR]  # 人工通道维护，从标准输入读一个 JSON 对象
  aide: {\"action\":\"list\"}；也支持 create/upload/get/history/send/answer/stop
  cron: {\"action\":\"list\"}；也支持 show/create/update/run/dry/pause/resume/delete/builtin
        归档维护：clean_plan/clean_archive/clean_verify/clean_remove
  reach: {}（设备列表）或 {\"target\":\"设备名\"}
  日常操作优先使用 Ruminations；模型和任务执行进程不能调用此入口。";

pub(super) async fn entry(args: &[String]) -> Result<(), String> {
    let (channel, data) = match args {
        [] => {
            println!("{HELP}");
            return Ok(());
        }
        [help] if matches!(help.as_str(), "-h" | "--help") => {
            println!("{HELP}");
            return Ok(());
        }
        [channel] => (channel, None),
        [channel, flag, dir] if flag == "--data" => (channel, Some(dir.as_str())),
        _ => return Err(HELP.into()),
    };
    if !matches!(channel.as_str(), "aide" | "cron" | "reach") {
        return Err(format!("未知通道 {channel}\n{HELP}"));
    }
    let input = std::io::stdin();
    if input.is_terminal() {
        return Err("请从标准输入传入一个 JSON 对象；见 rumi channel --help".into());
    }
    let args = serde_json::from_reader(input.lock())
        .map_err(|error| format!("通道参数不是合法 JSON：{error}"))?;
    let data = super::data_dir(data);
    crate::set_data(data.clone());
    let result = match channel.as_str() {
        "aide" => aide::call(args, &data).await?,
        "cron" => cron::call(args).await?,
        "reach" => reach(args).await?,
        _ => unreachable!(),
    };
    println!("{result}");
    Ok(())
}

async fn reach(args: Value) -> Result<Value, String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Args {
        target: Option<String>,
    }

    use crate::device_rpc;
    let args: Args =
        serde_json::from_value(args).map_err(|error| format!("到机参数无效：{error}"))?;
    let Some(target) = args
        .target
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return device_rpc::list_devices().await;
    };
    match device_rpc::reach_connection_status(target).await {
        Ok(result) => Ok(json!({"route":"hub","result":result})),
        Err(error) if device_rpc::is_hub_unconfigured_error(&error) => Err(error),
        Err(hub_error) => Ok(json!({
            "route":"ssh_fallback",
            "hub_error":hub_error,
            "result":crate::integrations::tailscale::reach_probe(target)?
        })),
    }
}
