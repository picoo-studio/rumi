use std::io::{self, Write};
use std::time::Duration;

use rumi_core::client::Client;
use rumi_core::protocol::{ClientMsg, ServerMsg};

pub(super) async fn entry(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    if args
        .iter()
        .any(|arg| matches!(arg.as_str(), "-h" | "--help"))
    {
        println!("rumi result <id> [--host HOST] [--port PORT] [--token TOKEN] [--data DIR]");
        return Ok(());
    }
    let mut id = None;
    let mut host = "127.0.0.1";
    let mut port = 8787;
    let mut token = "";
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        match arg {
            "--host" | "--port" | "--token" | "--data" => {
                let value = args.next().ok_or_else(|| format!("缺少 {arg}"))?;
                match arg {
                    "--host" => host = value,
                    "--port" => port = value.parse()?,
                    "--token" => token = value,
                    _ => {}
                }
            }
            arg if !arg.starts_with('-') && id.is_none() => id = Some(arg),
            _ => return Err(format!("未知参数 {arg}").into()),
        }
    }
    let id = id.ok_or("缺少房间回执 ID")?;
    let mut client = tokio::time::timeout(
        Duration::from_secs(10),
        Client::connect_silent(host, port, token),
    )
    .await??;
    let mut offset = 0;
    loop {
        let page = tokio::time::timeout(Duration::from_secs(10), async {
            client
                .send(ClientMsg::RoomResult {
                    id: id.into(),
                    offset,
                })
                .await
                .map_err(|error| error.to_string())?;
            loop {
                match client.recv().await {
                    Some(Ok(ServerMsg::RoomResult { id: reply, result })) if reply == id => {
                        return result;
                    }
                    Some(Ok(ServerMsg::Err { message })) => return Err(message),
                    Some(Err(error)) => return Err(error.to_string()),
                    None => return Err("Hub 已断开".into()),
                    _ => {}
                }
            }
        })
        .await??;
        io::stdout().write_all(page.content.as_bytes())?;
        match page.next_offset {
            Some(next) if next > offset => offset = next,
            Some(_) => return Err("Hub 返回的续读位置未前进".into()),
            None => {
                io::stdout().flush()?;
                return Ok(());
            }
        }
    }
}
