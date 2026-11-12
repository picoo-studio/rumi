use std::path::Path;
use std::time::Duration;

use rumi_core::client::Client;

use crate::protocol::{AuditAction, ClientMsg, ServerMsg};

const WAIT: Duration = Duration::from_secs(20);

struct Opts {
    host: String,
    port: u16,
    token: String,
    data: Option<String>,
    from: Option<String>,
    task: Option<String>,
}

pub(crate) async fn entry(args: &[String]) -> i32 {
    let mut opts = Opts {
        host: "127.0.0.1".into(),
        port: 8787,
        token: String::new(),
        data: None,
        from: None,
        task: None,
    };
    let mut words = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut val = |flag: &str| it.next().cloned().ok_or(format!("缺少 {flag}"));
        let parsed: Result<(), String> = match a.as_str() {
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
            "--from" => val("--from").map(|v| opts.from = Some(v)),
            "--task" => val("--task").map(|v| opts.task = Some(v)),
            other if other.starts_with('-') => Err(format!("未知参数 {other}")),
            other => {
                words.push(other.to_string());
                Ok(())
            }
        };
        if let Err(error) = parsed {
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
        ["show", id] => show(&data, id),
        ["run"] => request(&opts, AuditAction::Run).await,
        ["dry"] => request(&opts, AuditAction::Dry).await,
        _ => {
            print_help();
            2
        }
    }
}

fn status(data: &Path) -> i32 {
    let cursor = crate::audit::load_cursor(data);
    println!("watermark: {}", cursor.watermark_ms);
    if cursor.last_run_id.is_empty() {
        println!("last_run: -");
    } else {
        println!("last_run: {}", cursor.last_run_id);
    }
    if let Some(run) = crate::audit::latest_run(data) {
        println!("latest: {} {}", run.id, run.summary);
    }
    0
}

fn show(data: &Path, id: &str) -> i32 {
    let Some(run) = crate::audit::load_run(data, id) else {
        return fail(format!("找不到 audit 运行记录 {id}"));
    };
    println!(
        "{} {} from={} scanned={} changed={} blocked={} calibrated={} fixes={}",
        run.id,
        if run.dry { "dry" } else { "run" },
        run.from,
        run.scanned_tasks,
        run.changed_tasks,
        run.blocked_tasks,
        run.calibrated_tasks,
        run.fix_cards_created
    );
    println!("{}", run.summary);
    for finding in run.findings {
        println!(
            "  - {} {} {} {}",
            finding.level, finding.task_id, finding.category, finding.detail
        );
    }
    0
}

async fn request(opts: &Opts, action: AuditAction) -> i32 {
    let mut client = match Client::connect_silent(&opts.host, opts.port, &opts.token).await {
        Ok(client) => client,
        Err(error) => return fail(error),
    };
    match tokio::time::timeout(WAIT, client.recv()).await {
        Ok(Some(Ok(ServerMsg::Ok { .. }))) => {}
        Ok(Some(Ok(ServerMsg::Err { message }))) => return fail(format!("进不去: {message}")),
        _ => return fail("登录没有回应"),
    }
    let msg = ClientMsg::Audit {
        action,
        task: opts.task.clone(),
        from: opts.from.clone(),
    };
    if let Err(error) = client.send(msg).await {
        return fail(error);
    }
    loop {
        match tokio::time::timeout(WAIT, client.recv()).await {
            Ok(Some(Ok(ServerMsg::Audit {
                run_id,
                dry,
                summary,
            }))) => {
                println!("{} {} {}", if dry { "dry" } else { "run" }, run_id, summary);
                return 0;
            }
            Ok(Some(Ok(ServerMsg::Err { message }))) => return fail(message),
            Ok(Some(Ok(_))) => continue,
            _ => return fail("hub 没有回应（旧 hub 不认 audit 消息，需升级重启）"),
        }
    }
}

fn print_help() {
    println!(
        "\
用法：rumi audit [status|show ID|run|dry] [选项]
  rumi audit status              查看当前 audit 水位和最近运行
  rumi audit show ID             查看一次运行详情
  rumi audit run [--task ID]     在 hub 侧执行审计并校准
  rumi audit dry [--task ID]     仅产出报告，不校准不建卡

选项：
  --host HOST  --port PORT  --token TOKEN  --data DIR
  --from NAME   审计发起人（run/dry 可选）
  --task ID     仅审计单任务
"
    );
}

fn fail(message: impl std::fmt::Display) -> i32 {
    eprintln!("{message}");
    2
}
