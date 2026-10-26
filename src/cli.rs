use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use std::process::Command;

use tokio::net::TcpStream;
use tokio::time::timeout;

use crate::hub::start_hub;
use crate::protocol::valid_name;
use crate::tui::{self, ClientOpts};

struct Args {
    serve: bool,
    host: String,
    port: u16,
    token: String,
    name: Option<String>,
    allow_tools: bool,
    accept_dm: bool,
    edit: bool,
    data: Option<String>,
    help: bool,
}

pub async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args = parse_args()?;
    if args.help {
        print_help();
        return Ok(());
    }
    let data = data_dir(args.data.as_deref());
    crate::set_data(data.clone());
    if args.serve {
        let hub = start_hub(&args.host, args.port, args.token, data).await?;
        println!("rumi hub {}:{}", hub.addr.ip(), hub.addr.port());
        let _ = std::io::stdout().flush();
        tokio::signal::ctrl_c().await?;
        hub.shutdown().await;
        return Ok(());
    }
    if !std::io::stdin().is_terminal() {
        return Err("需要终端".into());
    }
    if let Some(name) = &args.name {
        if !valid_name(name) {
            return Err("名字 1-24，不能有空格或 /".into());
        }
    }
    let restart = tui::run_client(ClientOpts {
        host: args.host,
        port: args.port,
        token: args.token,
        name: args.name,
        allow_tools: args.allow_tools,
        accept_dm: args.accept_dm,
        edit: args.edit,
        data,
    })
    .await?;
    if restart {
        restart_self()?;
    }
    Ok(())
}

fn restart_self() -> Result<(), Box<dyn std::error::Error>> {
    let exe = std::env::current_exe()?;
    let args: Vec<String> = std::env::args().skip(1).collect();
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = Command::new(exe).args(&args).exec();
        Err(format!("重启失败: {err}").into())
    }
    #[cfg(not(unix))]
    {
        Command::new(exe).args(&args).spawn()?;
        Ok(())
    }
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        serve: false,
        host: "127.0.0.1".into(),
        port: 8787,
        token: String::new(),
        name: None,
        allow_tools: true,
        accept_dm: true,
        edit: true,
        data: None,
        help: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "serve" => args.serve = true,
            "--host" => args.host = next(&mut it, "--host")?,
            "--port" => {
                args.port = next(&mut it, "--port")?
                    .parse()
                    .map_err(|_| "端口不对".to_string())?;
            }
            "--token" => args.token = next(&mut it, "--token")?,
            "--name" => args.name = Some(next(&mut it, "--name")?),
            "--allow-tools" => args.allow_tools = true,
            "--chat" => args.edit = false,
            "--edit" => args.edit = true,
            "--no-accept-dm" => args.accept_dm = false,
            "--data" => args.data = Some(next(&mut it, "--data")?),
            "-h" | "--help" => args.help = true,
            other => return Err(format!("未知参数 {other}")),
        }
    }
    Ok(args)
}

fn next(it: &mut impl Iterator<Item = String>, flag: &str) -> Result<String, String> {
    it.next().ok_or_else(|| format!("缺少 {flag}"))
}

fn print_help() {
    println!(
        "\
rumi — 聊天室，本机 copilot 子进程回填

  rumi                  进房间
  rumi serve            前台 hub

  --name NAME           用这个名字。没有就进房间后 /名称 起名
  --host HOST           默认 127.0.0.1
  --port PORT           默认 8787
  --token TOKEN         共享口令
  --allow-tools         启动即可改文件、跑命令（默认就是这样）
  --edit                这台是 rumi 工作空间（默认就是）
  --chat                只聊天，不占 rumi 工作空间
  --no-accept-dm        不接受私信触发本机 copilot
  --data DIR            历史目录，默认 ~/.rumi，也可用 RUMI_DATA

回车只发话，不拉 copilot。进房间就能 @。
房间里没写 @ 的话交给 rumi。句中 @copilot 问本机，不续会话。@名字 问对方。@rumi 先认是不是改编辑器，是才改，要授权。
/agent 名字 在这台机器挂一个独立 copilot，写入 agents.json，断线、重启都还在。/agent -名字 卸下。对 rumi 说「建一个叫名字的 agent」同样挂上，没名字会问。
/update 编译并重启。/restart 重启。/stop 停下。/clear 清空当前这列，重开一列。
/ 和 @ 用 Tab 补全。自己的话在右边。
没名字时，输入 /名称 起名，Tab 补本机名。记住之后下次直接进。/名称 可改。本机连不上 hub 时，会在后台拉起一个。
断线原因写在 error.log，房间里留一行。对话在 log/chat，每轮 copilot 全文在 log/t/。断了会重连，未完成的任务会重新向 hub 申请。/reconnect 手动重连。/stop 才清队列。"
    );
}

pub fn data_dir(flag: Option<&str>) -> PathBuf {
    if let Some(p) = flag {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    if let Some(p) = std::env::var_os("RUMI_DATA") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join(".rumi");
    }
    PathBuf::from("data")
}

pub async fn ensure_hub(host: &str, port: u16, token: &str, data: &Path) -> Result<(), String> {
    if can_connect(host, port).await {
        return Ok(());
    }
    if !is_loopback(host) {
        return Err("hub 不在".into());
    }
    spawn_serve(port, token, data)?;
    for _ in 0..40 {
        if can_connect(host, port).await {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Err("hub 起不来".into())
}

fn is_loopback(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "::1")
}

async fn can_connect(host: &str, port: u16) -> bool {
    timeout(Duration::from_millis(200), TcpStream::connect((host, port)))
        .await
        .ok()
        .and_then(|r| r.ok())
        .is_some()
}

fn spawn_serve(port: u16, token: &str, data: &Path) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut cmd = Command::new(exe);
    cmd.arg("serve")
        .arg("--port")
        .arg(port.to_string())
        .arg("--host")
        .arg("127.0.0.1")
        .arg("--data")
        .arg(data);
    if !token.is_empty() {
        cmd.arg("--token").arg(token);
    }
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                extern "C" {
                    fn setsid() -> i32;
                }
                // SAFETY: detach the hub so it outlives the client and ignores the client's SIGINT.
                if setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    cmd.spawn().map_err(|e| format!("起 hub 失败: {e}"))?;
    Ok(())
}
