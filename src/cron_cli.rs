//! `rumi cron`：列出 / 查看定时任务，立即运行 / 试跑 / 暂停 / 恢复 / 删除 / 放行。
//!
//! list / show 只读 `log/cron/`；其余走 hub（静默连接 + `CronControl{from}`），不改进程。

use std::path::Path;
use std::time::Duration;

use rumi_core::client::Client;

use crate::jobs::cron::{self, CronDef};
use crate::protocol::{ClientMsg, CronAction, ServerMsg};

const WAIT: Duration = Duration::from_secs(10);

pub(crate) struct Opts {
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) token: String,
    data: Option<String>,
    pub(crate) from: Option<String>,
}

pub(crate) async fn entry(args: &[String]) -> i32 {
    let mut opts = Opts {
        host: "127.0.0.1".into(),
        port: 8787,
        token: String::new(),
        data: None,
        from: None,
    };
    let mut words = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut val = |flag: &str| it.next().cloned().ok_or(format!("缺少 {flag}"));
        let r: Result<(), String> = match a.as_str() {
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
            other if other.starts_with('-') => Err(format!("未知参数 {other}")),
            other => {
                words.push(other.to_string());
                Ok(())
            }
        };
        if let Err(e) = r {
            return fail(e);
        }
    }
    let data = crate::cli::data_dir(opts.data.as_deref());
    let log = data.join("log");
    match words
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        [] | ["list"] => list(&log),
        ["show", id] => show(&log, id),
        ["builtin", name] => builtin(&opts, name).await,
        [verb, id] => {
            let action = match *verb {
                "run" => CronAction::Run,
                "dry" => CronAction::Dry,
                "pause" => CronAction::Pause,
                "resume" => CronAction::Resume,
                "delete" => CronAction::Delete,
                "approve" => CronAction::Approve,
                other => return fail(format!("未知动作 {other}")),
            };
            let from = opts
                .from
                .clone()
                .or_else(|| cron::load(&log, id).map(|d| d.created_by.from))
                .filter(|s| !s.trim().is_empty());
            let Some(from) = from else {
                return fail("缺少 --from（找不到创建人）");
            };
            let msg = ClientMsg::CronControl {
                id: id.to_string(),
                action,
                from: Some(from),
            };
            request(&opts, msg).await
        }
        _ => {
            print_help();
            2
        }
    }
}

fn line(def: &CronDef) -> String {
    let next = if def.enabled && def.next_run > 0 {
        crate::jobs::format_ts(def.next_run as u64)
    } else {
        "—".into()
    };
    let state = if def.enabled { "启用" } else { "暂停" };
    format!(
        "{}  {}  {}  {}  下次 {}",
        def.id, state, def.name, def.schedule.human, next
    )
}

fn list(log: &Path) -> i32 {
    let all = cron::load_all(log);
    if all.is_empty() {
        println!("没有定时任务");
    }
    for def in &all {
        println!("{}", line(def));
    }
    0
}

fn show(log: &Path, id: &str) -> i32 {
    let Some(def) = cron::load(log, id) else {
        return fail(format!("找不到定时任务 {id}"));
    };
    println!("{}", line(&def));
    println!(
        "表达式 {} · 时区 {} · 机器 {} · 执行 @{} · 创建 {}",
        def.schedule.expr,
        def.tz,
        def.machine,
        if def.runner.is_empty() {
            crate::protocol::RUMI
        } else {
            &def.runner
        },
        def.created_by.from
    );
    if !def.paused_reason.is_empty() {
        println!("暂停原因：{}", def.paused_reason);
    }
    if !def.card.goal.is_empty() {
        println!("目标：{}", def.card.goal);
    }
    for s in &def.card.steps {
        println!("  {}. {}", s.n, s.title);
    }
    // 运行史以 runs/<id>.jsonl 为准（定义里只留最近 20 条）。
    let runs = cron::load_runs(log, id);
    for run in runs.iter().rev().take(10).rev() {
        println!(
            "  {} {:?} {:?} {} {}",
            crate::jobs::format_ts(run.fired_at.max(run.due_at) as u64),
            run.trigger,
            run.status,
            run.task_id,
            run.reason
        );
    }
    0
}

pub(crate) async fn request(opts: &Opts, msg: ClientMsg) -> i32 {
    // 不拉起或替换 hub：没开就直接报错。
    let mut client = match Client::connect_silent(&opts.host, opts.port, &opts.token).await {
        Ok(c) => c,
        Err(e) => return fail(e),
    };
    match tokio::time::timeout(WAIT, client.recv()).await {
        Ok(Some(Ok(ServerMsg::Ok { .. }))) => {}
        Ok(Some(Ok(ServerMsg::Err { message }))) => return fail(format!("进不去: {message}")),
        _ => return fail("登录没有回应"),
    }
    if let Err(e) = client.send(msg).await {
        return fail(e);
    }
    loop {
        match tokio::time::timeout(WAIT, client.recv()).await {
            Ok(Some(Ok(ServerMsg::Sys { text, .. }))) => {
                println!("{text}");
                return 0;
            }
            Ok(Some(Ok(ServerMsg::Err { message }))) => return fail(message),
            Ok(Some(Ok(_))) => continue,
            _ => return fail("hub 没有回应（旧 hub 不认 cron 消息，需升级重启）"),
        }
    }
}

async fn builtin(_opts: &Opts, name: &str) -> i32 {
    fail(format!("没有内置模板 {name}"))
}

fn fail(e: impl std::fmt::Display) -> i32 {
    eprintln!("rumi cron: {e}");
    1
}

fn print_help() {
    println!(
        "rumi cron [list]\n\
         rumi cron show <id>\n\
         rumi cron run|dry|pause|resume|delete|approve <id> [--from 名字] [--host H --port P --token T]\n\
         \n\
         run 立即运行一次；dry 试跑（只出清单与分析，不动数据）；approve 放行待确认的首次运行。"
    );
}
