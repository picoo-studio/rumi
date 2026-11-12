use std::path::Path;
use std::time::Duration;

use rumi_core::client::Client;

use crate::protocol::{ClientMsg, ServerMsg};

const WAIT: Duration = Duration::from_secs(15);

#[derive(Default)]
struct Opts {
    host: String,
    port: u16,
    token: String,
    data: Option<String>,
    task: Option<String>,
    from: Option<String>,
}

pub(crate) async fn entry(args: &[String]) -> i32 {
    let mut opts = Opts {
        host: "127.0.0.1".into(),
        port: 8787,
        ..Default::default()
    };
    let mut words = Vec::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut val = |flag: &str| it.next().cloned().ok_or_else(|| format!("缺少 {flag}"));
        let result: Result<(), String> = match arg.as_str() {
            "-h" | "--help" => {
                print_help();
                return 0;
            }
            "--host" => val("--host").map(|v| opts.host = v),
            "--port" => val("--port").and_then(|v| {
                opts.port = v.parse().map_err(|_| "端口不对".to_string())?;
                Ok(())
            }),
            "--token" => val("--token").map(|v| opts.token = v),
            "--data" => val("--data").map(|v| opts.data = Some(v)),
            "--task" => val("--task").map(|v| opts.task = Some(v)),
            "--from" => val("--from").map(|v| opts.from = Some(v)),
            other if other.starts_with('-') => Err(format!("未知参数 {other}")),
            other => {
                words.push(other.to_string());
                Ok(())
            }
        };
        if let Err(error) = result {
            return fail(error);
        }
    }
    let data = crate::cli::data_dir(opts.data.as_deref());
    match words
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        [] | ["status"] => status(&data),
        ["show"] => show(&data, None),
        ["show", id] => show(&data, Some(id)),
        ["run"] => request(&opts, false).await,
        ["dry"] => request(&opts, true).await,
        _ => {
            print_help();
            2
        }
    }
}

fn status(data: &Path) -> i32 {
    match crate::audit::status(data) {
        Ok(status) => {
            println!(
                "watermark={} latest_run={}",
                status.cursor.watermark_ms,
                if status.latest_run.is_empty() {
                    "none"
                } else {
                    &status.latest_run
                }
            );
            0
        }
        Err(error) => fail(error),
    }
}

fn show(data: &Path, id: Option<&str>) -> i32 {
    match crate::audit::show(data, id) {
        Ok(report) => {
            println!(
                "run={} dry={} scanned={} changed={} watermark={}",
                report.id,
                report.options.dry,
                report.scanned,
                report.changed,
                report.next_watermark_ms
            );
            if report.findings.is_empty() && report.cards.is_empty() {
                println!(
                    "{}",
                    if report.note.is_empty() {
                        "无新发现"
                    } else {
                        &report.note
                    }
                );
                return 0;
            }
            for finding in &report.findings {
                println!(
                    "- [{}] {} {}",
                    finding.task_id, finding.code, finding.summary
                );
            }
            for card in &report.cards {
                println!("- [{}] {} {}", card.level, card.key, card.title);
            }
            0
        }
        Err(error) => fail(error),
    }
}

async fn request(opts: &Opts, dry: bool) -> i32 {
    let mut client = match Client::connect_silent(&opts.host, opts.port, &opts.token).await {
        Ok(client) => client,
        Err(error) => return fail(error),
    };
    match tokio::time::timeout(WAIT, client.recv()).await {
        Ok(Some(Ok(ServerMsg::Ok { .. }))) => {}
        Ok(Some(Ok(ServerMsg::Err { message }))) => return fail(format!("进不去: {message}")),
        _ => return fail("登录没有回应"),
    }
    if let Err(error) = client
        .send(ClientMsg::AuditRun {
            dry,
            task: opts.task.clone().unwrap_or_default(),
            from: opts.from.clone(),
        })
        .await
    {
        return fail(error);
    }
    loop {
        match tokio::time::timeout(WAIT, client.recv()).await {
            Ok(Some(Ok(ServerMsg::Sys { text, .. }))) => {
                println!("{text}");
                return 0;
            }
            Ok(Some(Ok(ServerMsg::Err { message }))) => return fail(message),
            Ok(Some(Ok(_))) => continue,
            _ => return fail("hub 没有回应（旧 hub 不认 audit 消息，需升级重启）"),
        }
    }
}

fn fail(error: impl std::fmt::Display) -> i32 {
    eprintln!("rumi audit: {error}");
    1
}

fn print_help() {
    println!(
        "rumi audit status|show [run_id] [--data DIR]\n\
         rumi audit run|dry [--task ID] [--from 名字] [--host H --port P --token T]\n\
         \n\
         run/dry 走 hub 执行增量审计；status/show 只读本地落盘记录。\n\
         未显式传 --host 时沿用 prefer-hub 注入 host/port/token。"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_help_runs() {
        assert_eq!(
            tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(entry(&["--help".into()])),
            0
        );
    }
}
