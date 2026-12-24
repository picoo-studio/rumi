mod cron;

use std::io::IsTerminal;

const HELP: &str = "\
rumi channel <cron> [--data DIR]  # 人工通道维护，从标准输入读一个 JSON 对象
  cron: {\"action\":\"list\"}；也支持 show/create/update/run/dry/pause/resume/delete/builtin
        归档维护：clean_plan/clean_archive/clean_verify/clean_remove
  reach: {}（列可达目标）或 {\"target\":\"目标名\"}
  日常操作优先使用对话界面；模型和任务执行进程不能调用此入口。";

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
    if channel.as_str() != "cron" {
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
    let result = cron::call(args).await?;
    println!("{result}");
    Ok(())
}

