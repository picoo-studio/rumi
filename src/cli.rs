use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use std::process::Command;

use serde::{Deserialize, Serialize};
use tokio::net::TcpStream;
use tokio::time::timeout;

use crate::client::tui::{self, ClientOpts};
use crate::hub::start_hub;
use crate::protocol::valid_name;

struct Args {
    serve: bool,
    host: String,
    port: u16,
    http_port: u16,
    token: String,
    name: Option<String>,
    allow_tools: bool,
    accept_dm: bool,
    edit: bool,
    data: Option<String>,
    help: bool,
}

pub async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    if raw.first().map(String::as_str) == Some("evidence") {
        return crate::evidence_cli::entry(&raw[1..]);
    }
    if raw.first().map(String::as_str) == Some("send") {
        let code = crate::client::send::entry(&raw[1..]).await;
        std::process::exit(code);
    }
    if raw.first().map(String::as_str) == Some("cron") {
        let code = crate::cron_cli::entry(&raw[1..]).await;
        std::process::exit(code);
    }
    if raw.first().map(String::as_str) == Some("task") {
        let code = crate::task_cli::entry(&raw[1..]).await;
        std::process::exit(code);
    }
    if raw.first().map(String::as_str) == Some("device") {
        let code = crate::device_cli::entry(&raw[1..]);
        std::process::exit(code);
    }
    if matches!(raw.first().map(String::as_str), Some("jobs" | "log")) {
        let code = crate::jobs_cli::entry(&raw[1..]);
        std::process::exit(code);
    }
    if raw.first().map(String::as_str) == Some("agent") {
        let code = agent_entry(&raw[1..]);
        std::process::exit(code);
    }
    let args = parse_args()?;
    if args.help {
        print_help();
        return Ok(());
    }
    let data = data_dir(args.data.as_deref());
    crate::set_data(data.clone());
    crate::agent::prompt::init_agent(&data)?;
    if args.serve {
        let hub = start_hub(&args.host, args.port, args.token.clone(), data.clone()).await?;
        let http_port = args.http_port;
        hub.spawn_http(http_port, args.token);
        if let Err(e) = publish_hub_meta(
            &data,
            HubLaunch {
                host: args.host.clone(),
                port: hub.addr.port(),
                http_port,
            },
        ) {
            crate::log_err_here(&format!("写 hub.json 失败: {e}"));
        }
        println!("rumi hub {}:{}", hub.addr.ip(), hub.addr.port());
        if http_port > 0 {
            println!("rumi http 127.0.0.1:{http_port}");
        }
        let _ = std::io::stdout().flush();
        let stopped = wait_serve_stop().await;
        // 端口先占着，把已经到套接字里的 Say 写进历史，再退出。调用方要等端口空出来才起新 hub。
        tokio::time::sleep(Duration::from_millis(400)).await;
        hub.shutdown().await;
        remove_own_hub_meta(&data);
        stopped?;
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
        http_port: 0,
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
            "--http-port" => {
                args.http_port = next(&mut it, "--http-port")?
                    .parse()
                    .map_err(|_| "HTTP 端口不对".to_string())?;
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

fn agent_entry(args: &[String]) -> i32 {
    let mut it = args.iter();
    let action = it.next().map(String::as_str).unwrap_or("help");
    let name = it.next().map(String::as_str);
    match action {
        "pull" => match crate::agent::backends::git_pull(
            &std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
        ) {
            Ok(root) => {
                println!("已从 git 拉取 agent 规则：{root}");
                0
            }
            Err(message) => {
                eprintln!("{message}");
                1
            }
        },
        "publish" => match name {
            Some(name) => match crate::agent::backends::git_publish(
                &std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
                name,
            ) {
                Ok(text) => {
                    println!("{text}");
                    0
                }
                Err(message) => {
                    eprintln!("{message}");
                    1
                }
            },
            None => {
                eprintln!("用法: rumi agent publish NAME");
                1
            }
        },
        _ => {
            println!("用法: rumi agent pull | rumi agent publish NAME");
            1
        }
    }
}

pub(crate) fn print_help() {
    println!(
        "\
rumi — 聊天室，本机 copilot 子进程回填

  rumi                  进房间
  rumi serve            前台 hub
  rumi send TEXT        系统通知派任务，等 runner 跑完
  rumi jobs             最近派发。rumi jobs ID 看一条。rumi log 相同
  rumi device sync      从 tailscale 同步设备到 rumi 配置
  rumi evidence         证据 get/put/list/expire，--help 查看参数

  --name NAME           用这个名字。没有就进房间后 /name 起名
  --host HOST           默认 127.0.0.1
  --port PORT           默认 8787
  --http-port PORT      本机 HTTP 派发，默认 0（关闭），只绑 127.0.0.1
  --token TOKEN         共享口令
  --allow-tools         启动即可改文件、跑命令（默认就是这样）
  --edit                这台是 rumi 工作空间（默认就是）
  --chat                只聊天，不占 rumi 工作空间
  --no-accept-dm        不接受私信触发本机 copilot
  --data DIR            历史目录，默认 ~/.rumi，也可用 RUMI_DATA

rumi send：--from SOURCE（默认 Grok Bot，只写在通知里，不进房间）、--to RUNNER（不给且只有一个在线 agent 就用它，否则列出）、--dm PEER（改发私信，不看 --to）、--no-wait（派出去就退出）、--timeout SECS（默认 600）、--loop / --no-loop（默认开闭环）、--loop-max N（一条链最多几轮，默认 4，1 到 32）。房间留一行「从 SOURCE 收到：…」，过长会截断，完整任务进 Job。不写进入/离开。进度打在 stdout。闭环会等到验收、交接或卡住，不再停在第一轮。退出码 0 完成或已交接，1 失败或卡住，2 超时。
rumi jobs：列出数据目录里的派发，默认最近 20 条。rumi jobs ID 看一条，id 写开头且唯一即可。记录在 log/jobs，不改 log/chat，不改 hist.json。rumi log 相同。
rumi device sync：读取 tailscale status --json，把当前 tailnet 设备名写入 {{data}}/linked-devices.json（默认 ~/.rumi）。可加 --data DIR。

--http-port 开启后只绑 127.0.0.1。POST /assign 的 JSON：text、from（默认 HTTP）、runner、to（私信对方）、wait（默认 false）。鉴权 Authorization: Bearer 口令，或 X-Rumi-Token，或 ?token=，口令与 --token 相同。不等待时 202，有 job id 就带上；wait 为 true 则等到完成、失败或超时（600 秒）。POST /webhook 把 text、message、content 或纯文本转成同样的派发，from 默认 Webhook。

回车发送给 rumi-bot。进房间就能 @。
房间里没写 @ 的话交给 rumi-bot。@rumi、@copilot 是 @rumi-bot 的兼容别名，同一执行池，不再先分类或限制只能改编辑器。工具仍按修改授权和 permissions.json 放行。@名字 问对方。
/agent 列出挂载。/agent 名字 在这台机器挂一个独立 copilot，写入 agents.json，断线、重启都还在。agents/名字.md 有正文才算这个 agent，正文是职责，缺一边不算。/agent 名字 --cwd 目录 --context 文件 给它单独的工作目录和角色文件（都要存在，~ 会展开）。角色正文不进房间，列表只显示目录和有没有上下文。/agent -名字 卸下。就绪是进程已起来，在线是主人在、进程还在拉起，已挂是主人不在。对 rumi 说「建一个叫名字的 agent」同样挂上，没名字会问。
/update 编译、安装到 PATH/当前落点，并重启本机 hub 和 TUI；hub 重启失败仍会重启 TUI并提示原因。/restart 只重启 TUI。/reload 重启本机 hub 和当前 TUI，不编译；其他客户端会断线重连，执行中的任务会中断。/stop 停下。/clear 清空当前这列，重开一列。/compact 过滤闲聊、归并同类 task 摘要并压缩当前列上下文；保留聊天展示和原始任务记录。
/ 和 @ 用 Tab 补全。自己的话在右边。
没名字时，输入 /name 起名，Tab 补本机名。记住之后下次直接进。/name 可改。本机连不上 hub 时，会在后台拉起一个。本机 hub 比当前二进制旧时，只在确认实时任务为空后自动重启；有任务或旧 hub 无法报告状态时保留，不从历史记录猜数量。
同一台机器上再开一个客户端是另一个座位，不会把先开的踢掉。已提交还没入账的话会留到重连后补发，同一句不会记两次。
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
        if is_loopback(host) {
            replace_stale_hub(host, port, token, data).await?;
        }
        return Ok(());
    }
    if !is_loopback(host) {
        return Err("hub 不在".into());
    }
    let launch = HubLaunch {
        host: host.into(),
        port,
        http_port: 0,
    };
    start_and_wait(host, token, data, &launch).await
}

async fn start_and_wait(
    host: &str,
    token: &str,
    data: &Path,
    launch: &HubLaunch,
) -> Result<(), String> {
    let mut child = spawn_serve(token, data, launch)?;
    for _ in 0..40 {
        if let Some(status) = child
            .try_wait()
            .map_err(|e| format!("检查 hub 失败: {e}"))?
        {
            return Err(format!("hub 启动失败: {status}"));
        }
        if read_hub_meta(data).is_some_and(|meta| meta.pid == child.id())
            && can_connect(host, launch.port).await
        {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Err("hub 起不来".into())
}

const SIGTERM: i32 = 15;
const SIGKILL: i32 = 9;

/// mtime 毫秒 + 文件大小。同一路径上重新编译后会变。
pub(crate) fn build_stamp(mtime_ms: u128, len: u64) -> String {
    format!("{mtime_ms}+{len}")
}

pub(crate) fn exe_build(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    let modified = meta.modified().ok()?;
    let ms = modified.duration_since(UNIX_EPOCH).ok()?.as_millis();
    Some(build_stamp(ms, meta.len()))
}

fn current_exe_path() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    Ok(std::fs::canonicalize(&exe).unwrap_or(exe))
}

/// 同一次安装、build 不同才算旧。缺文件或别的 exe 由调用方先排除。
fn hub_is_old(recorded_exe: &str, recorded_build: &str, self_exe: &str, self_build: &str) -> bool {
    !self_exe.is_empty()
        && !self_build.is_empty()
        && recorded_exe == self_exe
        && recorded_build != self_build
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct HubMeta {
    pid: u32,
    exe: String,
    build: String,
    #[serde(default)]
    launch: Option<HubLaunch>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct HubLaunch {
    host: String,
    port: u16,
    http_port: u16,
}

fn hub_meta_path(data: &Path) -> PathBuf {
    data.join("hub.json")
}

fn write_hub_meta(data: &Path, meta: &HubMeta) -> Result<(), String> {
    let _ = std::fs::create_dir_all(data);
    let text = serde_json::to_vec(meta).map_err(|e| e.to_string())?;
    let tmp = data.join("hub.json.tmp");
    std::fs::write(&tmp, &text).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, hub_meta_path(data)).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        e.to_string()
    })
}

fn read_hub_meta(data: &Path) -> Option<HubMeta> {
    let bytes = std::fs::read(hub_meta_path(data)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn remove_own_hub_meta(data: &Path) {
    if read_hub_meta(data).is_some_and(|m| m.pid == std::process::id()) {
        let _ = std::fs::remove_file(hub_meta_path(data));
    }
}

fn publish_hub_meta(data: &Path, launch: HubLaunch) -> Result<(), String> {
    let exe = current_exe_path()?;
    let build = exe_build(&exe).ok_or_else(|| "读不到二进制".to_string())?;
    write_hub_meta(
        data,
        &HubMeta {
            pid: std::process::id(),
            exe: exe.to_string_lossy().into_owned(),
            build,
            launch: Some(launch),
        },
    )
}

static HUB_NOTE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// 最近一次延后换 hub 的提示，取走即清。
pub(crate) fn take_hub_note() -> Option<String> {
    HUB_NOTE.lock().unwrap_or_else(|e| e.into_inner()).take()
}

async fn active_jobs(host: &str, port: u16, token: &str) -> Result<Option<usize>, String> {
    use crate::protocol::{ClientKind, ClientMsg, ServerMsg};
    use crate::wire::{read_msg, write_msg};

    timeout(Duration::from_secs(2), async {
        let mut sock = TcpStream::connect((host, port)).await?;
        write_msg(
            &mut sock,
            &ClientMsg::Join {
                name: "hub-status".into(),
                token: token.into(),
                agent: false,
                editor: false,
                silent: true,
                device: String::new(),
                client_kind: ClientKind::Unknown,
                session: String::new(),
            },
        )
        .await?;
        match read_msg::<ServerMsg>(&mut sock).await? {
            ServerMsg::Ok { active_jobs, .. } => Ok(active_jobs),
            ServerMsg::Err { message } => Err(std::io::Error::other(message)),
            _ => Err(std::io::Error::other("hub 状态没有回应")),
        }
    })
    .await
    .map_err(|_| "查询 hub 实时任务超时".to_string())?
    .map_err(|e| format!("查询 hub 实时任务失败: {e}"))
}

fn deferred_hub_note(active: Option<usize>) -> Option<String> {
    match active {
        Some(0) | None => None,
        Some(active) => Some(format!("有 {active} 个任务在跑，hub 待空闲后再换")),
    }
}

async fn replace_stale_hub(host: &str, port: u16, token: &str, data: &Path) -> Result<(), String> {
    // 没有 hub.json 的老 hub，或 exe 不是这次的二进制，不动。
    let Some(meta) = read_hub_meta(data) else {
        return Ok(());
    };
    let Ok(exe) = current_exe_path() else {
        return Ok(());
    };
    let Some(build) = exe_build(&exe) else {
        return Ok(());
    };
    if !hub_is_old(&meta.exe, &meta.build, &exe.to_string_lossy(), &build) {
        return Ok(());
    }
    // 只信 hub 内存中的执行状态；旧版本或查询失败不猜数量，也不冒险中断任务。
    let active = match active_jobs(host, port, token).await {
        Ok(active) => active,
        Err(error) => {
            crate::log_err(data, &error);
            None
        }
    };
    if active != Some(0) {
        *HUB_NOTE.lock().unwrap_or_else(|e| e.into_inner()) = deferred_hub_note(active);
        return Ok(());
    }
    stop_hub(meta.pid, host, port).await;
    if can_connect(host, port).await {
        return Err("旧 hub 停不掉".into());
    }
    let launch = meta.launch.unwrap_or_else(|| HubLaunch {
        host: host.into(),
        port,
        http_port: 0,
    });
    start_and_wait(host, token, data, &launch).await
}

pub(crate) async fn reload_hub(
    host: &str,
    port: u16,
    token: &str,
    data: &Path,
) -> Result<(), String> {
    if !is_loopback(host) {
        return Err("/reload 只支持本机 hub".into());
    }
    let meta = read_hub_meta(data).ok_or("读不到 hub.json，无法确认本机 hub")?;
    let exe = current_exe_path()?;
    if meta.exe != exe.to_string_lossy() {
        return Err("hub 不是当前安装的二进制，未重启".into());
    }
    let launch = meta
        .launch
        .ok_or("hub 缺少启动配置，先用新版重启 hub 一次")?;
    if launch.port != port {
        return Err("hub.json 端口与当前连接不符，未重启".into());
    }
    stop_hub(meta.pid, host, port).await;
    if can_connect(host, port).await {
        return Err("hub 停不掉，未重启 TUI".into());
    }
    start_and_wait(host, token, data, &launch).await
}

async fn stop_hub(pid: u32, host: &str, port: u16) {
    let _ = signal_pid(pid, SIGTERM);
    if wait_port_free(host, port, Duration::from_secs(3)).await {
        return;
    }
    let _ = signal_pid(pid, SIGKILL);
    let _ = wait_port_free(host, port, Duration::from_secs(1)).await;
}

async fn wait_port_free(host: &str, port: u16, limit: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        if !can_connect(host, port).await {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn signal_pid(pid: u32, sig: i32) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    if pid <= 1 || pid as u32 == std::process::id() {
        return false;
    }
    #[cfg(unix)]
    {
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        // SAFETY: pid 已排除 0、1 和自己，只向这一个进程发信号。
        unsafe { kill(pid, sig) == 0 }
    }
    #[cfg(not(unix))]
    {
        let _ = sig;
        false
    }
}

async fn wait_serve_stop() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::select! {
            ctrl_c = tokio::signal::ctrl_c() => ctrl_c?,
            _ = terminate.recv() => {}
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await
    }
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

fn spawn_serve(
    token: &str,
    data: &Path,
    launch: &HubLaunch,
) -> Result<std::process::Child, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut cmd = Command::new(exe);
    cmd.arg("serve")
        .arg("--port")
        .arg(launch.port.to_string())
        .arg("--host")
        .arg(&launch.host)
        .arg("--http-port")
        .arg(launch.http_port.to_string())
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
    cmd.spawn().map_err(|e| format!("起 hub 失败: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rumi-hub-meta-{}-{}",
            std::process::id(),
            crate::protocol::nid()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn build_stamp_joins_mtime_ms_and_size() {
        assert_eq!(build_stamp(1_700_000_000_000, 4096), "1700000000000+4096");
        assert_eq!(build_stamp(0, 0), "0+0");
    }

    #[test]
    fn exe_build_matches_file_metadata() {
        let dir = scratch();
        let path = dir.join("bin");
        std::fs::write(&path, b"hello").unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        let ms = meta
            .modified()
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis();
        let stamp = build_stamp(ms, meta.len());
        assert_eq!(exe_build(&path).as_deref(), Some(stamp.as_str()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn publish_writes_this_process_and_remove_only_own_pid() {
        let dir = scratch();
        publish_hub_meta(
            &dir,
            HubLaunch {
                host: "127.0.0.1".into(),
                port: 8787,
                http_port: 8788,
            },
        )
        .unwrap();
        let meta = read_hub_meta(&dir).unwrap();
        let exe = current_exe_path().unwrap();
        assert_eq!(meta.pid, std::process::id());
        assert_eq!(meta.exe, exe.to_string_lossy());
        assert_eq!(meta.build, exe_build(&exe).unwrap());
        assert_eq!(
            meta.launch,
            Some(HubLaunch {
                host: "127.0.0.1".into(),
                port: 8787,
                http_port: 8788,
            })
        );
        remove_own_hub_meta(&dir);
        assert!(read_hub_meta(&dir).is_none());

        write_hub_meta(
            &dir,
            &HubMeta {
                pid: 1,
                exe: meta.exe,
                build: "1+1".into(),
                launch: None,
            },
        )
        .unwrap();
        remove_own_hub_meta(&dir);
        assert!(read_hub_meta(&dir).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hub_json_roundtrip_and_corrupt_is_absent() {
        let dir = scratch();
        let meta = HubMeta {
            pid: 4242,
            exe: "/tmp/rumi".into(),
            build: build_stamp(10, 20),
            launch: None,
        };
        write_hub_meta(&dir, &meta).unwrap();
        let raw = std::fs::read_to_string(hub_meta_path(&dir)).unwrap();
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["pid"], 4242);
        assert_eq!(v["exe"], "/tmp/rumi");
        assert_eq!(v["build"], "10+20");
        assert_eq!(read_hub_meta(&dir), Some(meta));
        std::fs::write(hub_meta_path(&dir), b"not json").unwrap();
        assert!(read_hub_meta(&dir).is_none());
        let _ = std::fs::remove_file(dir.join("hub.json.tmp"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_hub_note_only_reports_confirmed_active_jobs() {
        assert_eq!(deferred_hub_note(Some(0)), None);
        assert_eq!(
            deferred_hub_note(Some(2)).as_deref(),
            Some("有 2 个任务在跑，hub 待空闲后再换")
        );
        assert_eq!(deferred_hub_note(None), None);
    }

    #[tokio::test]
    async fn stale_hub_live_count_ignores_archive_and_checks_token() {
        let dir = scratch();
        crate::jobs::persist(
            &dir,
            "orphan",
            "alice",
            "worker",
            "inflight",
            "old task",
            "",
            crate::protocol::now_ms(),
        );
        let archived = std::fs::read(dir.join("log/jobs")).unwrap();
        let hub = start_hub("127.0.0.1", 0, "secret".into(), dir.clone())
            .await
            .unwrap();
        assert_eq!(
            active_jobs("127.0.0.1", hub.addr.port(), "secret")
                .await
                .unwrap(),
            Some(0)
        );
        assert!(active_jobs("127.0.0.1", hub.addr.port(), "wrong")
            .await
            .unwrap_err()
            .contains("token 不对"));
        assert_eq!(std::fs::read(dir.join("log/jobs")).unwrap(), archived);
        assert!(!dir.join("log/chat").exists());
        assert!(!dir.join("hist.json").exists());
        hub.shutdown().await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn stale_hub_legacy_or_failed_query_never_restarts_or_invents_count() {
        use crate::protocol::ClientMsg;
        use crate::wire::{read_msg, write_msg};
        use tokio::net::TcpListener;

        let dir = scratch();
        let exe = current_exe_path().unwrap();
        let meta = HubMeta {
            pid: 2_000_000_000,
            exe: exe.to_string_lossy().into_owned(),
            build: "old".into(),
            launch: None,
        };
        write_hub_meta(&dir, &meta).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            for reply in [
                Some(serde_json::json!({
                    "t": "ok", "name": "~legacy", "peers": [], "room": [], "dm": []
                })),
                Some(serde_json::json!({"t": "err", "message": "unavailable"})),
                Some(serde_json::json!({"t": "ok", "active_jobs": "invalid"})),
                Some(serde_json::json!({
                    "t": "ok", "name": "~busy", "peers": [], "room": [], "dm": [],
                    "active_jobs": 2
                })),
                None,
            ] {
                let (mut sock, _) = listener.accept().await.unwrap();
                assert!(matches!(
                    read_msg::<ClientMsg>(&mut sock).await.unwrap(),
                    ClientMsg::Join {
                        silent: true,
                        agent: false,
                        editor: false,
                        ..
                    }
                ));
                if let Some(reply) = reply {
                    write_msg(&mut sock, &reply).await.unwrap();
                } else {
                    tokio::time::sleep(Duration::from_secs(3)).await;
                }
            }
        });
        for active in [None, None, None, Some(2), None] {
            replace_stale_hub("127.0.0.1", port, "", &dir)
                .await
                .unwrap();
            let expected_note =
                active.map(|count| format!("有 {count} 个任务在跑，hub 待空闲后再换"));
            assert_eq!(take_hub_note(), expected_note);
            assert_eq!(read_hub_meta(&dir), Some(meta.clone()));
        }
        server.await.unwrap();
        let errors = std::fs::read_to_string(dir.join("error.log")).unwrap();
        assert!(errors.contains("查询 hub 实时任务失败"));
        assert!(errors.contains("查询 hub 实时任务超时"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn hub_is_old_only_for_same_exe_and_different_build() {
        let exe = "/tmp/rumi";
        let old = build_stamp(1, 10);
        let new = build_stamp(2, 11);
        assert!(hub_is_old(exe, &old, exe, &new));
        assert!(!hub_is_old(exe, &old, exe, &old));
        assert!(!hub_is_old("/other/rumi", &old, exe, &new));
        assert!(!hub_is_old("", &old, exe, &new));
        assert!(!hub_is_old(exe, &old, "", &new));
        assert!(!hub_is_old(exe, &old, exe, ""));
    }

    #[test]
    fn reload_reads_legacy_hub_meta_without_launch() {
        let meta: HubMeta =
            serde_json::from_str(r#"{"pid":4242,"exe":"/tmp/rumi","build":"1+1"}"#).unwrap();
        assert_eq!(meta.launch, None);
    }

    #[tokio::test]
    async fn reload_rejects_remote_or_unidentified_hubs() {
        let dir = scratch();
        assert!(reload_hub("example.invalid", 8787, "", &dir)
            .await
            .unwrap_err()
            .contains("只支持本机"));
        assert!(reload_hub("127.0.0.1", 8787, "", &dir)
            .await
            .unwrap_err()
            .contains("读不到 hub.json"));
        let mut meta = HubMeta {
            pid: std::process::id(),
            exe: "/other/rumi".into(),
            build: "1+1".into(),
            launch: None,
        };
        write_hub_meta(&dir, &meta).unwrap();
        assert!(reload_hub("127.0.0.1", 8787, "", &dir)
            .await
            .unwrap_err()
            .contains("不是当前安装"));
        meta.exe = current_exe_path().unwrap().to_string_lossy().into_owned();
        write_hub_meta(&dir, &meta).unwrap();
        assert!(reload_hub("127.0.0.1", 8787, "", &dir)
            .await
            .unwrap_err()
            .contains("缺少启动配置"));
        meta.launch = Some(HubLaunch {
            host: "0.0.0.0".into(),
            port: 8788,
            http_port: 8789,
        });
        write_hub_meta(&dir, &meta).unwrap();
        assert!(reload_hub("127.0.0.1", 8787, "", &dir)
            .await
            .unwrap_err()
            .contains("端口与当前连接不符"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
