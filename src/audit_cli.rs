//! `rumi audit`：走官方 hub 审核任务，本机只读查询也经 hub，避免扫到旁路数据目录。

use rumi_core::client::Client;

use crate::audit;

use crate::protocol::{ClientMsg, ServerMsg};

const WAIT: std::time::Duration = std::time::Duration::from_secs(30);

pub fn print_help() {
    println!(
        "\
rumi audit — 按任务日志审核并校准任务，改进编排与策略，必要时沉淀机制

用法
  rumi audit run [--task ID] [--from 名字]
  rumi audit dry [--task ID] [--from 名字]
  rumi audit show [RUN_ID]
  rumi audit status

说明
  默认连 prefer-hub（官方 hub），在服务端增量扫描任务记录。
  不改目标与验收，不自动启动或恢复已取消、需显式启动的任务。
  日志证明的僵死运行、空转、同一技术错误会先暂停。
  会话里用 /audit，先预览再 /audit confirm。
  本命令不改动现有 cron。"
    );
}

pub async fn entry(raw: &[String]) -> i32 {
    if raw.iter().any(|a| a == "-h" || a == "--help") || raw.is_empty() {
        print_help();
        return 0;
    }
    let action = raw[0].as_str();
    match action {
        "run" | "dry" | "show" | "status" => {}
        _ => {
            eprintln!("未知子命令 {action}。见 rumi audit --help");
            return 2;
        }
    }
    match parse(raw) {
        Err(error) => {
            eprintln!("{error}");
            2
        }
        Ok(req) => match request(req).await {
            Ok(text) => {
                if !text.is_empty() {
                    println!("{text}");
                }
                0
            }
            Err(error) => {
                eprintln!("{error}");
                1
            }
        },
    }
}

struct Req {
    msg: ClientMsg,
    host: String,
    port: u16,
    token: String,
}

fn parse(raw: &[String]) -> Result<Req, String> {
    let mut host = None;
    let mut port = None;
    let mut token = None;
    let mut data = None;
    let mut from = None;
    let mut task_id = String::new();
    let mut show_id = String::new();
    let action = raw[0].as_str();
    let mut it = raw[1..].iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--host" => host = Some(need(arg, it.next())?),
            "--port" => {
                let value = need(arg, it.next())?;
                port = Some(
                    value
                        .parse()
                        .map_err(|_| format!("--port 不是数字: {value}"))?,
                );
            }
            "--token" => token = Some(need(arg, it.next())?),
            "--data" => data = Some(need(arg, it.next())?),
            "--from" => from = Some(need(arg, it.next())?),
            "--task" => task_id = need(arg, it.next())?,
            flag if flag.starts_with('-') => return Err(format!("未知参数 {flag}")),
            word if action == "show" && show_id.is_empty() => show_id = word.to_string(),
            word => return Err(format!("多余参数 {word}")),
        }
    }
    let msg = match action {
        "run" | "dry" => ClientMsg::AuditRun {
            dry: action == "dry",
            task_id,
            from,
        },
        "show" | "status" => ClientMsg::AuditQuery {
            action: action.into(),
            id: show_id,
            from,
        },
        _ => unreachable!(),
    };
    let _ = data;
    Ok(Req {
        msg,
        host: host.unwrap_or_else(|| "127.0.0.1".into()),
        port: port.unwrap_or(8787),
        token: token.unwrap_or_default(),
    })
}

fn need(flag: &str, value: Option<&String>) -> Result<String, String> {
    value
        .cloned()
        .filter(|v| !v.is_empty())
        .ok_or_else(|| format!("缺少 {flag}"))
}

async fn request(req: Req) -> Result<String, String> {
    let mut client = Client::connect_silent(&req.host, req.port, &req.token)
        .await
        .map_err(|e| format!("连不上 hub: {e}"))?;
    match tokio::time::timeout(WAIT, client.recv()).await {
        Ok(Some(Ok(ServerMsg::Ok { .. }))) => {}
        Ok(Some(Ok(ServerMsg::Err { message }))) => return Err(format!("进不去: {message}")),
        _ => return Err("登录没有回应".into()),
    }
    client
        .send(req.msg)
        .await
        .map_err(|e| format!("发送失败: {e}"))?;
    loop {
        match tokio::time::timeout(WAIT, client.recv()).await {
            Ok(Some(Ok(ServerMsg::Sys { text, .. }))) => return Ok(text),
            Ok(Some(Ok(ServerMsg::Err { message }))) => return Err(message),
            Ok(Some(Ok(_))) => continue,
            _ => return Err("hub 没有回应（旧 hub 不认 audit 消息，需升级重启）".into()),
        }
    }
}

#[allow(dead_code)]
pub fn format_local(data: &std::path::Path, id: &str) -> String {
    if id.is_empty() {
        audit::latest_run(data)
            .map(|run| audit::format_run(&run))
            .unwrap_or_else(|| "还没有审核记录".into())
    } else {
        audit::load_run(data, id)
            .map(|run| audit::format_run(&run))
            .unwrap_or_else(|| format!("没有这条审核记录: {id}"))
    }
}
