use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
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
    runner: bool,
    service: Option<String>,
    host: String,
    port: u16,
    http_port: u16,
    http_allow_ips: Vec<String>,
    token: String,
    token_file: Option<PathBuf>,
    name: Option<String>,
    allow_tools: bool,
    accept_dm: bool,
    edit: bool,
    auto_spawn_hub: bool,
    data: Option<String>,
    help: bool,
}

static AUTO_SPAWN_HUB: AtomicBool = AtomicBool::new(true);

fn set_auto_spawn_hub(enabled: bool) {
    AUTO_SPAWN_HUB.store(enabled, Ordering::Relaxed);
}

fn auto_spawn_hub_enabled(data: &Path) -> bool {
    if !AUTO_SPAWN_HUB.load(Ordering::Relaxed) {
        return false;
    }
    match crate::client::device::load_preferred_hub(data) {
        Ok(hub) => hub.host.is_none(),
        Err(_) => true,
    }
}

pub async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    if crate::agent::perm::in_task_process() {
        if let Some(reason) = crate::agent::perm::task_cli_denial(&raw) {
            return Err(reason.into());
        }
    }
    let raw = client_args_with_preferred_hub(raw)?;
    if raw.len() == 1 && matches!(raw.first().map(String::as_str), Some("--version" | "-V")) {
        println!("{}", version_text());
        return Ok(());
    }
    if raw.first().map(String::as_str) == Some("update") {
        return update_entry(&raw[1..]).map_err(Into::into);
    }
    if raw.first().map(String::as_str) == Some("__reload-hub") {
        return crate::update::worker(&raw[1..]).await.map_err(Into::into);
    }
    if raw.first().map(String::as_str) == Some("__activate-update") {
        return crate::update::activation_worker(&raw[1..])
            .await
            .map_err(Into::into);
    }
    if raw.first().map(String::as_str) == Some("upgrade") {
        return upgrade_entry(&raw[1..]).map_err(Into::into);
    }
    if raw.first().map(String::as_str) == Some("worktree") {
        return crate::repo_policy::worktree_entry(&raw[1..]);
    }
    if raw.first().map(String::as_str) == Some("notify") {
        return crate::notify::entry(&raw[1..]).await;
    }
    if raw.first().map(String::as_str) == Some("open") {
        return crate::client::term_uri::entry(&raw[1..])
            .await
            .map_err(Into::into);
    }
    if raw.first().map(String::as_str) == Some("send") {
        let code = crate::client::send::entry(&raw[1..]).await;
        std::process::exit(code);
    }
    if raw.first().map(String::as_str) == Some("fix") {
        let mut args = vec!["--type".to_string(), "fix".to_string()];
        args.extend_from_slice(&raw[1..]);
        let code = crate::client::send::entry(&args).await;
        std::process::exit(code);
    }
    if raw.first().map(String::as_str) == Some("aide") {
        if crate::aide::cli::is_read(&raw[1..]) {
            return crate::aide::cli::entry(&raw[1..]).await;
        }
        let code = crate::aide_cli::entry(&raw[1..]).await;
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
    if raw.first().map(String::as_str) == Some("service") {
        let code = crate::service_cli::entry(&raw[1..]);
        std::process::exit(code);
    }
    if matches!(raw.first().map(String::as_str), Some("jobs" | "log")) {
        let code = if raw.get(1).map(String::as_str) == Some("cancel") {
            crate::jobs_cli::cancel(&raw[2..]).await
        } else {
            crate::jobs_cli::entry(&raw[1..])
        };
        std::process::exit(code);
    }
    if raw.first().map(String::as_str) == Some("stats") {
        let code = crate::stats_cli::entry(&raw[1..]);
        std::process::exit(code);
    }
    if raw.first().map(String::as_str) == Some("prefs") {
        let code = crate::prefs_cli::entry(&raw[1..]);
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
    if !args.serve && !args.runner && crate::agent::perm::in_task_process() {
        return Err("已拒绝命令：任务执行者不得拉起 TUI（rumi 交互界面）".into());
    }
    let data = data_dir(args.data.as_deref());
    crate::set_data(data.clone());
    crate::agent::prompt::init_agent(&data)?;
    if args.serve {
        let _runtime = crate::device_state::Registration::new(&data, "hub")?;
        let hub = start_hub(&args.host, args.port, args.token.clone(), data.clone()).await?;
        let http_port = args.http_port;
        hub.spawn_http(http_port, args.token, args.http_allow_ips.clone());
        if let Err(e) = publish_hub_meta(
            &data,
            HubLaunch {
                host: args.host.clone(),
                port: hub.addr.port(),
                http_port,
                http_allow_ips: args.http_allow_ips.clone(),
                token_file: args.token_file.clone(),
            },
        ) {
            crate::log_err_here(&format!("写 hub.json 失败: {e}"));
        }
        println!("rumi hub {}:{}", hub.addr.ip(), hub.addr.port());
        if http_port > 0 {
            let http_host = if args.http_allow_ips.is_empty() {
                "127.0.0.1"
            } else {
                "0.0.0.0"
            };
            println!("rumi http {http_host}:{http_port}");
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
    if !args.runner && !std::io::stdin().is_terminal() {
        return Err("需要终端".into());
    }
    if let Some(name) = &args.name {
        if !valid_name(name) {
            return Err("名字 1-24，不能有空格或 /".into());
        }
    }
    set_auto_spawn_hub(args.auto_spawn_hub);
    let opts = ClientOpts {
        host: args.host,
        port: args.port,
        token: args.token,
        name: args.name,
        allow_tools: args.allow_tools,
        accept_dm: args.accept_dm,
        edit: args.edit,
        data,
    };
    if args.runner {
        if let Some(kind) = args.service {
            print!("{}", crate::client::runner::service(&kind, &opts)?);
            return Ok(());
        }
        return crate::client::runner::run(opts).await;
    }
    let restart = tui::run_client(opts).await?;
    if restart {
        restart_self()?;
    }
    Ok(())
}

fn version_text() -> String {
    format!(
        "rumi {}.{}",
        env!("CARGO_PKG_VERSION"),
        env!("RUMI_BUILD_COMMIT")
    )
}

#[derive(Default)]
struct UpdateArgs {
    restart_runner_flag: bool,
    help: bool,
}

fn parse_update_args(args: &[String]) -> Result<UpdateArgs, String> {
    let mut parsed = UpdateArgs::default();
    for arg in args {
        match arg.as_str() {
            "--restart-runner" => parsed.restart_runner_flag = true,
            "-h" | "--help" => parsed.help = true,
            other if other.starts_with('-') => {
                return Err(format!("update 不支持参数 {other}"));
            }
            other => return Err(format!("update 不支持位置参数 {other}")),
        }
    }
    Ok(parsed)
}

fn print_update_help() {
    println!(
        "用法: rumi update\n\
         \n\
         在本机 rumi 仓库执行：fetch origin main、快进合并、cargo build --release。\n\
         重启过期 runner；旧版本本机 hub 等运行任务完成后重启，queued 不阻塞。\n\
         永不重启 18787 hub，不代开 TUI；TUI 检测新版后提示并在空闲时自行重载。\n\
         兼容参数：--restart-runner（已默认启用，仅提示）。"
    );
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RunnerRestartPlan {
    pid: u32,
    started_at: String,
    data: PathBuf,
    args: Vec<String>,
    reason: String,
}

pub(crate) fn split_command_tokens(command: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for ch in command.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' if quote != Some('\'') => escaped = true,
            '"' | '\'' if quote.is_none() => quote = Some(ch),
            ch if Some(ch) == quote => quote = None,
            ch if ch.is_whitespace() && quote.is_none() => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(ch),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

pub(crate) fn command_option(tokens: &[String], flag: &str) -> Option<String> {
    let mut index = 0usize;
    while index < tokens.len() {
        let token = &tokens[index];
        if token == flag {
            if let Some(value) = tokens.get(index + 1) {
                return Some(value.clone());
            }
            return None;
        }
        if let Some(value) = token.strip_prefix(&(flag.to_string() + "=")) {
            return Some(value.to_string());
        }
        index += 1;
    }
    None
}

fn runner_restart_data_dir(tokens: &[String]) -> PathBuf {
    command_option(tokens, "--data")
        .map(PathBuf::from)
        .unwrap_or_else(|| data_dir(None))
}

pub(crate) fn update_runner_candidate(
    process: &crate::client::device::RuntimeProcessInfo,
    data: &Path,
) -> bool {
    if process.role != "runner" {
        return false;
    }
    let tokens = split_command_tokens(&process.command);
    let runner_data = runner_restart_data_dir(&tokens);
    matches!((std::fs::canonicalize(&runner_data), std::fs::canonicalize(data)),
        (Ok(a), Ok(b)) if a == b)
        && !crate::update::protected_data_dir(&runner_data)
        && command_option(&tokens, "--port").as_deref() != Some("18787")
}

fn process_runner_restart_plan(
    process: &crate::client::device::RuntimeProcessInfo,
    release_binary: &Path,
    deployment: &crate::protocol::DeploymentState,
) -> Option<RunnerRestartPlan> {
    if process.role != "runner" {
        return None;
    }
    let tokens = split_command_tokens(&process.command);
    let data = runner_restart_data_dir(&tokens);
    if crate::update::protected_data_dir(&data)
        || command_option(&tokens, "--port").as_deref() == Some("18787")
    {
        return None;
    }
    if tokens.len() < 2 || !tokens.iter().skip(1).any(|token| token == "runner") {
        return None;
    }
    let running = deployment.processes.iter().find(|row| {
        row.pid == process.pid && row.role == "runner" && row.started_at == process.started_at
    })?;
    if deployment.needs_restart(running) != Some(true) {
        return None;
    }
    Some(RunnerRestartPlan {
        pid: process.pid,
        started_at: process.started_at.clone(),
        data,
        args: tokens.into_iter().skip(1).collect(),
        reason: format!(
            "{} · release={}",
            deployment.summary(),
            release_binary.display()
        ),
    })
}

fn wait_runner_lock_free(data: &Path, limit: Duration) -> bool {
    let lock_path = data.join("runner.lock");
    let deadline = std::time::Instant::now() + limit;
    loop {
        let opened = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path);
        if let Ok(lock) = opened {
            if lock.try_lock().is_ok() {
                return true;
            }
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn wait_runner_lock_taken(data: &Path, limit: Duration) -> bool {
    let lock_path = data.join("runner.lock");
    let deadline = std::time::Instant::now() + limit;
    loop {
        let opened = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path);
        if let Ok(lock) = opened {
            if lock.try_lock().is_err() {
                return true;
            }
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn spawn_runner(exe: &Path, args: &[String], data: &Path) -> Result<u32, String> {
    std::fs::create_dir_all(data)
        .map_err(|error| format!("创建 runner 数据目录失败（{}）：{error}", data.display()))?;
    let stderr = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(data.join("runner.stderr.log"))
        .map_err(|error| format!("打开 runner stderr 日志失败：{error}"))?;
    let stdout = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(data.join("runner.stdout.log"))
        .map_err(|error| format!("打开 runner stdout 日志失败：{error}"))?;
    let mut command = Command::new(exe);
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(stdout)
        .stderr(stderr);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            command.pre_exec(|| {
                extern "C" {
                    fn setsid() -> i32;
                }
                if setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let child = command
        .spawn()
        .map_err(|error| format!("重启 runner 失败：{error}"))?;
    Ok(child.id())
}

pub(crate) fn restart_outdated_runners(
    processes: &[crate::client::device::RuntimeProcessInfo],
    release_binary: &Path,
    deployment: &crate::protocol::DeploymentState,
) -> Result<Vec<String>, String> {
    let plans: Vec<RunnerRestartPlan> = processes
        .iter()
        .filter_map(|process| process_runner_restart_plan(process, release_binary, deployment))
        .collect();
    let mut events = Vec::new();
    for plan in plans {
        if crate::device_state::process_start(plan.pid)? != plan.started_at {
            return Err(format!("runner PID 已替换，未发送重启信号：{}", plan.pid));
        }
        if !signal_pid(plan.pid, SIGTERM) {
            return Err(format!("发送 SIGTERM 失败，pid={}", plan.pid));
        }
        if !wait_runner_lock_free(&plan.data, Duration::from_secs(6)) {
            return Err(format!(
                "runner 未在时限内释放 lock（pid={}，data={}）",
                plan.pid,
                plan.data.display()
            ));
        }
        let child_pid = spawn_runner(release_binary, &plan.args, &plan.data)?;
        if wait_runner_lock_taken(&plan.data, Duration::from_secs(2)) {
            events.push(format!(
                "pid={} -> pid={}（{}）",
                plan.pid, child_pid, plan.reason
            ));
            continue;
        }
        return Err(format!(
            "新 runner 未成功接管 lock（旧 pid={}，新 pid={}）",
            plan.pid, child_pid
        ));
    }
    Ok(events)
}

fn update_entry(args: &[String]) -> Result<(), String> {
    let parsed = parse_update_args(args)?;
    if parsed.help {
        print_update_help();
        return Ok(());
    }
    println!("{}", crate::update::run()?);
    Ok(())
}

fn upgrade_entry(_args: &[String]) -> Result<(), String> {
    Err("已移除，请用 rumi update".into())
}

fn restart_self() -> Result<(), Box<dyn std::error::Error>> {
    let exe = crate::update::path_binary().ok_or("PATH 中找不到 rumi 二进制")?;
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
    parse_args_from(std::env::args().skip(1))
}

fn client_args_with_preferred_hub(mut raw: Vec<String>) -> Result<Vec<String>, String> {
    if raw.first().map(String::as_str) == Some("aide") && crate::aide::cli::is_read(&raw[1..]) {
        return Ok(raw);
    }
    let Some(command @ ("send" | "fix" | "aide" | "task" | "cron")) =
        raw.first().map(String::as_str)
    else {
        return Ok(raw);
    };
    let mut data = None;
    let mut explicit_host = false;
    let mut explicit_port = false;
    let mut explicit_token = false;
    let mut explicit_token_file = false;
    let mut host = None::<String>;
    let mut action = None;
    let mut it = raw.iter().skip(1);
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "-h" | "--help" => return Ok(raw),
            "--host" | "--port" | "--token" | "--token-file" | "--data" => {
                let value = it.next().ok_or_else(|| format!("缺少 {flag}"))?;
                match flag.as_str() {
                    "--host" => {
                        explicit_host = true;
                        host = Some(value.to_string());
                    }
                    "--port" => explicit_port = true,
                    "--token" => explicit_token = true,
                    "--token-file" => explicit_token_file = true,
                    "--data" => data = Some(value.as_str()),
                    _ => unreachable!(),
                }
            }
            "--json" if command == "task" => {}
            "--no-wait" | "--loop" | "--no-loop" | "--clear-resources" | "--clear-depends-on" => {}
            flag if flag.starts_with("--") => {
                // Skip option values so a literal "--host" or "--help" is not a flag.
                it.next();
            }
            word => {
                action.get_or_insert(word);
            }
        }
    }
    // jobs/log and task/cron list/show/status read local records, not a Hub connection.
    if command != "send"
        && command != "fix"
        && command != "aide"
        && matches!(action, None | Some("list" | "show"))
    {
        return Ok(raw);
    }
    let data = data_dir(data);
    let hub = crate::client::device::load_preferred_hub(&data)?;
    let mut final_host = host.unwrap_or_else(|| "127.0.0.1".into());
    if !explicit_host {
        if let Some(host) = hub.host {
            final_host = host.clone();
            raw.extend(["--host".into(), host]);
        }
    }
    if !explicit_host && !explicit_port {
        if let Some(port) = hub.port {
            raw.extend(["--port".into(), port.to_string()]);
        }
    }
    let preferred_token = if explicit_host {
        None
    } else {
        normalized_token(hub.token)
    };
    if !explicit_token && !explicit_token_file {
        if let Some(token) = preferred_token.clone() {
            raw.extend(["--token".into(), token]);
        } else if let Some(token) = auto_local_loopback_token(
            &data,
            &final_host,
            explicit_token,
            explicit_token_file,
            preferred_token.as_deref(),
        )? {
            raw.extend(["--token".into(), token]);
        }
    }
    Ok(raw)
}

fn parse_args_from(mut it: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut args = Args {
        serve: false,
        runner: false,
        service: None,
        host: "127.0.0.1".into(),
        port: 8787,
        http_port: 0,
        http_allow_ips: Vec::new(),
        token: String::new(),
        token_file: None,
        name: None,
        allow_tools: true,
        accept_dm: true,
        edit: true,
        auto_spawn_hub: true,
        data: None,
        help: false,
    };
    let mut explicit_host = false;
    let mut explicit_port = false;
    let mut explicit_token = false;
    let mut explicit_token_file = false;
    while let Some(a) = it.next() {
        match a.as_str() {
            "serve" => args.serve = true,
            "runner" => args.runner = true,
            "--service" => args.service = Some(next(&mut it, "--service")?),
            "--host" => {
                args.host = next(&mut it, "--host")?;
                explicit_host = true;
            }
            "--port" => {
                args.port = next(&mut it, "--port")?
                    .parse()
                    .map_err(|_| "端口不对".to_string())?;
                explicit_port = true;
            }
            "--http-port" => {
                args.http_port = next(&mut it, "--http-port")?
                    .parse()
                    .map_err(|_| "HTTP 端口不对".to_string())?;
            }
            "--http-allow-ip" => args.http_allow_ips.push(next(&mut it, "--http-allow-ip")?),
            "--token" => {
                args.token = next(&mut it, "--token")?;
                explicit_token = true;
            }
            "--token-file" => {
                args.token_file = Some(PathBuf::from(next(&mut it, "--token-file")?));
                explicit_token_file = true;
            }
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
    if args.serve && args.runner {
        return Err("serve 和 runner 不能同时使用".into());
    }
    if let Some(path) = &args.token_file {
        if (!args.serve && !args.runner) || explicit_token {
            return Err("--token-file 仅用于 serve/runner，且不能与 --token 同用".into());
        }
        if !args.help {
            args.token =
                std::fs::read_to_string(path).map_err(|e| format!("读取 hub 口令文件失败: {e}"))?;
        }
    }
    if args.service.is_some() && !args.runner {
        return Err("--service 仅用于 runner".into());
    }
    if args.service.is_some() && (explicit_host || explicit_port || explicit_token) {
        return Err("服务样例读取已保存的权威 Hub 配置，不接收临时连接参数".into());
    }
    if !args.serve && !args.help {
        let hub = crate::client::device::load_preferred_hub(&data_dir(args.data.as_deref()))?;
        if !explicit_host {
            if let Some(host) = hub.host {
                args.host = host;
                args.auto_spawn_hub = false;
            }
            if !explicit_port {
                if let Some(port) = hub.port {
                    args.port = port;
                }
            }
        } else {
            args.auto_spawn_hub = false;
        }
        let preferred_token = if explicit_host {
            None
        } else {
            normalized_token(hub.token)
        };
        if !explicit_token && !explicit_token_file {
            if let Some(token) = preferred_token.clone() {
                args.token = token;
            } else if let Some(token) = auto_local_loopback_token(
                &data_dir(args.data.as_deref()),
                &args.host,
                explicit_token,
                explicit_token_file,
                preferred_token.as_deref(),
            )? {
                args.token = token;
            }
        }
    } else if explicit_host {
        args.auto_spawn_hub = false;
    }
    Ok(args)
}

fn normalized_token(token: Option<String>) -> Option<String> {
    token.and_then(|token| {
        let trimmed = token.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    })
}

fn auto_local_loopback_token(
    data: &Path,
    host: &str,
    explicit_token: bool,
    explicit_token_file: bool,
    preferred_token: Option<&str>,
) -> Result<Option<String>, String> {
    if explicit_token || explicit_token_file {
        return Ok(None);
    }
    if preferred_token.is_some_and(|token| !token.trim().is_empty()) {
        return Ok(None);
    }
    if !is_loopback(host) {
        return Ok(None);
    }
    let hub_token = read_trimmed_token_file(&data.join("hub.token"))?;
    if hub_token.is_some() {
        return Ok(hub_token);
    }
    read_trimmed_token_file(&data.join("token"))
}

fn read_trimmed_token_file(path: &Path) -> Result<Option<String>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("读取 {} 失败: {error}", path.display())),
    };
    let token = text.trim();
    if token.is_empty() {
        Ok(None)
    } else {
        Ok(Some(token.to_string()))
    }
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
rumi — 多客户端聊天室，驱动本机 LLM

用法
  rumi [选项]           进入房间
  rumi serve [选项]     前台运行 hub
  rumi send [选项] TEXT 派发任务，默认等待执行完成
  rumi fix  [选项] TEXT 修复卡（等价于 send --type fix）
  rumi aide [选项] TEXT AIDE 卡（等价于 send --type aide）
  rumi aide sessions   原生 HTTP 列会话（不连接 Hub）
  rumi aide show ID    原生 HTTP 读历史，可加 --since TIMESTAMP
  rumi aide create ... 原生创建会话并返回 magic-link
  rumi aide send ...   通过 magic-link 发送 chat:prompt
  rumi aide answer ... 通过 magic-link 发送 chat:answer
  rumi aide stop ...   通过 magic-link 发送 chat:interrupt

命令
  rumi task             查看、控制任务；--help 查看参数
  rumi cron             查看、管理定时任务；--help 查看参数
  rumi jobs [ID]        最近派发 / 查看一条记录，rumi log 为别名
  rumi stats            修复卡指标（数量、完成数、token）；--help 查看参数
  rumi prefs ...        偏好档案（list/add/forget/import）
  rumi notify test [--name NAME]
                        测试本机出站 webhook；status 查看最近投递结果
  rumi agent pull       从 git 拉取 agent 规则
  rumi agent publish NAME
                        发布指定 agent 规则
  rumi device sync      从 Tailscale 同步设备到 rumi 配置
  rumi device list      查看设备配置与 roles
  rumi device status    查看 Hub 汇总的源码、release 与进程状态
  rumi device connection-status --device TARGET [--data DIR]
                        验证已配置 Hub 的认证及目标设备回执
  rumi device tunnel-connect --device TARGET --local-port PORT --remote-port PORT [--data DIR]
  rumi device tunnel-status [--data DIR]
  rumi device role ...  设置设备通用职能标签
  rumi service ...      安装/卸载/查看本机 launchd 守护（hub/runner）
  rumi worktree prune   只读盘点登记任务 worktree；--apply 安全移除
  rumi update
                        拉取 origin/main 并 build；默认仅在检测到旧 runner 时重启
  rumi --version        显示版本
  rumi open URI         将终端词条链接交回来源窗口，不直接提交 hub

连接与数据
  --host HOST           hub 地址；显式指定时跳过 prefer-hub.json
  --port PORT           hub 端口，覆盖偏好配置，缺省 8787
  --token TOKEN         共享口令，覆盖偏好配置
  --token-file FILE     serve/runner 从文件读取口令，不在进程参数中暴露口令
  --data DIR            数据目录，默认 ~/.rumi，也可用 RUMI_DATA
                        客户端未传 --host 时读取其 prefer-hub.json；
                        含 send、fix、aide、task/cron 联网动作；jobs/log/stats 与 cron/task 的 list/show/status 等本地读取不连 hub。
                        未配置 host 时默认 127.0.0.1，serve 不读取偏好

客户端选项
  --name NAME           使用指定名字；未指定时在房间用 /name 起名
  --edit                作为 rumi 工作空间（默认）
  --chat                只聊天，不占 rumi 工作空间
  --allow-tools         允许改文件、跑命令（默认开启，仍受权限控制）
  --no-accept-dm        不接受私信触发本机 LLM
  -h, --help            显示帮助

服务端选项（rumi serve）
  --http-port PORT      HTTP 派发端口，默认 0（关闭）
  --http-allow-ip IP    HTTP 客户端 IP 白名单，可重复
                        未配白名单时只监听 127.0.0.1，不限制客户端 IP；
                        配置白名单后监听 0.0.0.0，仅放行指定 IP

无界面执行（rumi runner）
  --name NAME          使用已有登录名和本机 agents.json，无须终端
  --service KIND       输出 launchd / systemd 用户级配置，不安装、不启动
                        运行路径动态解析；连接沿用设备的权威 Hub 配置
  runner 只连接已有 Hub；与同设备 TUI 共用一个执行端，断线任务回池。
  断线后进程内指数退避重连，同一 data 目录只运行一个实例；launchd 仅负责开机拉起。

房间：聊天与会话
  Enter                发送；房间消息未写 @ 时交给 rumi-bot
  @名字 内容           发给指定对象；@rumi、@llm 为 @rumi-bot 的别名
  Tab                  补全 /命令、@名字；未起名时补全本机名
  /name [名字]         起名或改名，记住后下次直接进入
  /stop                停止当前执行并清空待执行队列
  /clear               清空当前会话，重开一列
  /compact             过滤闲聊、归并任务摘要并压缩上下文；
                        保留聊天展示和原始任务记录
  /help                显示房间命令提示
  /quit                退出客户端（别名 /q）

房间：agent
  /agent               列出挂载
  /agent 名字          在本机挂载独立 LLM
  /agent 名字 --cwd 目录 --context 文件
                        指定工作目录和角色文件；均须存在，支持 ~
  /agent -名字         卸载 agent

  挂载写入 agents.json，断线、重启后保留；agents/名字.md 须有职责正文。
  角色正文不进房间，列表只显示目录和上下文状态。
  状态：就绪 = 进程已启动；在线 = 主人在、进程拉起中；已挂 = 主人不在。
  也可对 rumi 说「建一个叫名字的 agent」，未提供名字时会询问。
  rumi-bot 及其别名共用执行池；工具按修改授权和 permissions.json 放行。

房间：连接与更新
  /reconnect           手动重连
  /restart             只重启当前 TUI
  /reload              重启本机 hub 和当前 TUI，不编译
  /update              编译、安装到 PATH/当前落点；不自动重启 hub 或 TUI

  注意：重启 hub 会中断执行中的任务，其他客户端会断线重连。
  /update 完成后需手动执行 /reload（hub+TUI）或 /restart（仅 TUI）使新版本生效。
  本机连不上 hub 时自动后台拉起；发现旧版 hub 仅提示，不自动替换或重启。

派发选项（rumi send）
  --from SOURCE        通知来源，默认 Grok Bot；仅写通知，不进入房间
  --to RUNNER          指定执行 agent；省略时选唯一在线 agent，否则列出
  --device NAME        指定执行设备（设备表/Tailscale 名）；默认 agent 为 rumi-bot
                        仓库卡离线超阈值改派在线同仓挂载；身份/显式 @ 卡等待原设备
                        可与 --to 组合，不可与 --dm 同用
  --dm PEER            改发私信，忽略 --to
  --no-wait            派发后立即退出
  --timeout SECS       等待超时，默认 600 秒
  --loop / --no-loop   开启 / 关闭闭环，默认开启。一次执行内连续完成，直到完成、阻塞、需要人或总体续跑上限
  --type fix|aide      使用内置卡模板
                        fix 必填 --phenomenon/--rule/--targeted-test/--file
                        aide 需 --goal/--target/--output；若 TEXT 含 AIDE 链接且带 sessionId 可省略
  --phenomenon TEXT    修复卡现象（仅 --type fix）
  --rule TEXT          修复卡规则（仅 --type fix）
  --targeted-test TEXT 修复卡定向测试（仅 --type fix）
  --file PATH          预计改动文件（可重复；仅 --type fix）
  --goal TEXT          AIDE 卡目标（仅 --type aide）
  --target TEXT        AIDE 项目/需求（仅 --type aide）
  --output TEXT        AIDE 产出形式（仅 --type aide）

  连接与数据选项同上。进度写入 stdout；闭环等待验收、交接或卡住。
  房间仅留「从 SOURCE 收到：…」通知，过长截断；完整任务写入 Job，
  不写进入/离开记录。退出码：0 完成或已交接，1 失败或卡住，2 超时。

HTTP 派发
  POST /assign         JSON：text、from（默认 HTTP）、runner、
                        to（私信对象）、wait（默认 false）
  POST /webhook        接收 text、message、content 或纯文本；
                        转为相同派发，from 默认 Webhook

  鉴权：Authorization: Bearer 口令、X-Rumi-Token 或 ?token=，与 --token 相同。
  不等待时返回 202，有 job id 则带上；wait=true 等到完成、失败或超时（600 秒）。

记录与恢复
  rumi jobs [ID]       默认最近 20 条；ID 可用唯一前缀，rumi log 相同
  log/jobs             派发记录，不改 log/chat 或 hist.json
  log/chat             对话记录
  log/t/               每轮 LLM 全文
  error.log            断线原因，房间也会留一行提示

  断线后自动重连，未完成任务重新向 hub 申请；已提交未入账的消息重连后补发，
  同一句不会记两次。同机可开多个客户端，互不踢出。
  rumi device sync 读取 tailscale status --json，将设备名写入
  {{data}}/linked-devices.json（默认 ~/.rumi），保留已配置 roles。
  rumi device role set --device NAME --roles ROLE[,ROLE...]
  可为设备写入通用标签，供展示使用；可用 --data DIR 指定目录。
  RUMI_OFFLINE_QUEUE_REROUTE_MS 设置仓库卡连续离线改派阈值（毫秒，默认 60000）。
  同仓库沿用同名 agent 的设备挂载；rumi 随工作空间自动挂载，不要求设备角色标签。
  未声明仓库或身份约束的卡保留离线排队提醒，不自动改派。"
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
            note_stale_hub(data);
        }
        return Ok(());
    }
    if !is_loopback(host) {
        return Err("hub 不在".into());
    }
    if crate::agent::perm::in_task_process() {
        return Err("拒绝启动本地 hub：任务执行者只能连接已有 hub".into());
    }
    if !auto_spawn_hub_enabled(data) {
        return Err("hub 不在（已配置 hub，断线仅重连）".into());
    }
    let launch = HubLaunch {
        host: host.into(),
        port,
        http_port: 0,
        http_allow_ips: Vec::new(),
        token_file: None,
    };
    start_and_wait(host, token, data, &launch).await
}

fn spawn_stderr_path(data: &Path) -> PathBuf {
    data.join(format!("hub-spawn-{}.stderr", std::process::id()))
}

fn read_spawn_stderr_tail(path: &Path) -> String {
    let Ok(text) = std::fs::read_to_string(path) else {
        return String::new();
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    const MAX: usize = 2048;
    if trimmed.len() <= MAX {
        return trimmed.to_string();
    }
    let mut start = trimmed.len() - MAX;
    while start < trimmed.len() && !trimmed.is_char_boundary(start) {
        start += 1;
    }
    format!("…{}", &trimmed[start..])
}

fn hub_start_fail_msg(status: impl std::fmt::Display, stderr_path: &Path) -> String {
    let detail = read_spawn_stderr_tail(stderr_path);
    if detail.is_empty() {
        format!("hub 启动失败: {status}")
    } else {
        format!("hub 启动失败: {status}: {detail}")
    }
}

async fn start_and_wait(
    host: &str,
    token: &str,
    data: &Path,
    launch: &HubLaunch,
) -> Result<(), String> {
    let stderr_path = spawn_stderr_path(data);
    let mut child = spawn_serve(token, data, launch, &stderr_path)?;
    for _ in 0..40 {
        if let Some(status) = child
            .try_wait()
            .map_err(|e| format!("检查 hub 失败: {e}"))?
        {
            return Err(hub_start_fail_msg(status, &stderr_path));
        }
        if read_hub_meta(data).is_some_and(|meta| meta.pid == child.id())
            && can_connect(host, launch.port).await
        {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let detail = read_spawn_stderr_tail(&stderr_path);
    if detail.is_empty() {
        Err("hub 起不来".into())
    } else {
        Err(format!("hub 起不来: {detail}"))
    }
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
pub(crate) struct HubMeta {
    pub(crate) pid: u32,
    pub(crate) exe: String,
    pub(crate) build: String,
    #[serde(default)]
    pub(crate) launch: Option<HubLaunch>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HubLaunch {
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) http_port: u16,
    #[serde(default)]
    pub(crate) http_allow_ips: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) token_file: Option<PathBuf>,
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

pub(crate) fn read_hub_meta(data: &Path) -> Option<HubMeta> {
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

/// 最近一次旧 hub 的手动更新提示，取走即清。
pub(crate) fn take_hub_note() -> Option<String> {
    HUB_NOTE.lock().unwrap_or_else(|e| e.into_inner()).take()
}

/// 只把近期仍在推进的任务视为 running，避免崩溃残留永久阻塞 hub 重启。
const ACTIVE_JOB_WINDOW_MS: u64 = 6 * 60 * 60 * 1000;

fn job_is_running(phase: &str, updated_ms: u64, now_ms: u64) -> bool {
    matches!(
        phase,
        "inflight" | "thinking" | "streaming" | "pulse" | "note"
    ) && now_ms.saturating_sub(updated_ms) < ACTIVE_JOB_WINDOW_MS
}

pub(crate) fn active_running_jobs(data: &Path) -> usize {
    let now_ms = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0);
    crate::jobs::query(
        data,
        &crate::jobs::JobQuery {
            id: None,
            limit: usize::MAX,
        },
    )
    .iter()
    .filter(|record| job_is_running(&record.phase, record.updated_ms, now_ms))
    .count()
}

fn hub_reload_deferred_reason(active: usize) -> Option<String> {
    (active > 0).then(|| format!("有 {active} 个 running 任务，hub 延后重启"))
}

fn note_stale_hub(data: &Path) {
    // 没有 hub.json 的老 hub，或 exe 不是这次的二进制，不动。
    let Some(meta) = read_hub_meta(data) else {
        return;
    };
    let Ok(exe) = current_exe_path() else {
        return;
    };
    let Some(build) = exe_build(&exe) else {
        return;
    };
    if !hub_is_old(&meta.exe, &meta.build, &exe.to_string_lossy(), &build) {
        return;
    }
    *HUB_NOTE.lock().unwrap_or_else(|e| e.into_inner()) =
        Some("本机 hub 版本较旧，未自动重启；请先 /update 再手动 /reload（或直接 /reload）".into());
}

pub(crate) async fn reload_hub(
    host: &str,
    port: u16,
    token: &str,
    data: &Path,
) -> Result<(), String> {
    reload_hub_ex(host, port, token, data, false)
        .await
        .map(|_| ())
}

/// true 表示已重启；false 表示有运行任务，调用方应继续延后等待。
pub(crate) async fn reload_hub_force(
    host: &str,
    port: u16,
    token: &str,
    data: &Path,
) -> Result<bool, String> {
    reload_hub_ex(host, port, token, data, true).await
}

async fn reload_hub_ex(
    host: &str,
    port: u16,
    token: &str,
    data: &Path,
    force_exe: bool,
) -> Result<bool, String> {
    if port == 18787 || crate::update::protected_data_dir(data) {
        return Err("18787 本地 hub 受保护，已跳过".into());
    }
    if !is_loopback(host) {
        return Err("/reload 只支持本机 hub".into());
    }
    // 清掉延后提示，避免成功 toast 误带旧文案。
    let _ = take_hub_note();
    let meta = read_hub_meta(data).ok_or("读不到 hub.json，无法确认本机 hub")?;
    let exe = current_exe_path()?;
    let exe_s = exe.to_string_lossy();
    let path_changed = meta.exe != exe_s.as_ref();
    if path_changed && !force_exe {
        return Err("hub 不是当前安装的二进制，未重启".into());
    }
    let launch = match meta.launch.clone() {
        Some(launch) => launch,
        None if force_exe => {
            return Err("拒绝重启：hub 缺少官方启动配置，避免触碰非官方本地 hub".into())
        }
        None => return Err("hub 缺少启动配置，先用新版重启 hub 一次".into()),
    };
    if launch.port != port {
        return Err("hub.json 端口与当前连接不符，未重启".into());
    }
    if hub_reload_deferred_reason(active_running_jobs(data)).is_some() {
        return Ok(false);
    }
    stop_hub(meta.pid, host, port).await;
    if can_connect(host, port).await {
        return Err("hub 停不掉，未重启 TUI".into());
    }
    start_and_wait(host, token, data, &launch).await?;
    if path_changed {
        *HUB_NOTE.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(format!("hub 已切换到当前二进制（原: {}）", meta.exe));
    }
    Ok(true)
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

pub(crate) fn is_loopback(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "::1")
}

const LOOPBACK_HUB_DETECT_TIMEOUT: Duration = Duration::from_millis(200);
const REMOTE_HUB_DETECT_TIMEOUT: Duration = Duration::from_millis(3000);

fn hub_detect_timeout(host: &str) -> Duration {
    if is_loopback(host) {
        LOOPBACK_HUB_DETECT_TIMEOUT
    } else {
        REMOTE_HUB_DETECT_TIMEOUT
    }
}

async fn can_connect(host: &str, port: u16) -> bool {
    timeout(hub_detect_timeout(host), TcpStream::connect((host, port)))
        .await
        .ok()
        .and_then(|r| r.ok())
        .is_some()
}

fn hub_spawn_exe() -> Result<PathBuf, String> {
    #[cfg(test)]
    {
        if let Some(p) = std::env::var_os("RUMI_TEST_HUB_EXE") {
            if !p.is_empty() {
                return Ok(PathBuf::from(p));
            }
        }
    }
    std::env::current_exe().map_err(|e| e.to_string())
}

fn spawn_serve(
    token: &str,
    data: &Path,
    launch: &HubLaunch,
    stderr_path: &Path,
) -> Result<std::process::Child, String> {
    let exe = hub_spawn_exe()?;
    let mut cmd = serve_command(&exe, token, data, launch, stderr_path)?;
    cmd.spawn().map_err(|e| format!("起 hub 失败: {e}"))
}

fn serve_command(
    exe: &Path,
    token: &str,
    data: &Path,
    launch: &HubLaunch,
    stderr_path: &Path,
) -> Result<Command, String> {
    std::fs::create_dir_all(data).map_err(|e| format!("创建 hub 数据目录失败: {e}"))?;
    let token_file = data.join("hub.token");
    let tmp = data.join(format!("hub.token.{}.tmp", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&tmp)
        .map_err(|e| format!("创建 hub 口令文件失败: {e}"))?;
    let saved = file
        .write_all(token.as_bytes())
        .and_then(|_| std::fs::rename(&tmp, &token_file));
    if let Err(e) = saved {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("保存 hub 口令文件失败: {e}"));
    }
    let stderr_file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(stderr_path)
        .map_err(|e| format!("起 hub 失败: 打不开 stderr 日志: {e}"))?;
    let stdout_file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(data.join("hub.stdout.log"))
        .map_err(|e| format!("起 hub 失败: 打不开 stdout 日志: {e}"))?;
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
    for ip in &launch.http_allow_ips {
        cmd.arg("--http-allow-ip").arg(ip);
    }
    cmd.arg("--token-file").arg(&token_file);
    cmd.stdin(std::process::Stdio::null())
        .stdout(stdout_file)
        .stderr(stderr_file);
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
    Ok(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hub_detect_timeout_is_short_on_loopback() {
        for host in ["127.0.0.1", "localhost", "::1"] {
            assert_eq!(
                hub_detect_timeout(host),
                LOOPBACK_HUB_DETECT_TIMEOUT,
                "{host}"
            );
        }
    }

    #[test]
    fn hub_detect_timeout_is_longer_off_loopback() {
        for host in ["100.112.144.127", "example.com", "0.0.0.0"] {
            assert_eq!(
                hub_detect_timeout(host),
                REMOTE_HUB_DETECT_TIMEOUT,
                "{host}"
            );
        }
    }

    #[tokio::test]
    async fn can_connect_detects_open_loopback_port() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept = tokio::spawn(async move {
            let _ = listener.accept().await;
        });
        assert!(can_connect("127.0.0.1", port).await);
        accept.await.unwrap();
    }

    #[tokio::test]
    async fn can_connect_rejects_closed_loopback_port() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        assert!(!can_connect("127.0.0.1", port).await);
    }

    #[test]
    fn parse_args_reads_hub_token_for_loopback() {
        let data = crate::test_util::scratch();
        std::fs::write(data.join("hub.token"), "  fictional-hub-token \n").unwrap();
        let args = parse_args_from(
            [
                "--data".to_string(),
                data.display().to_string(),
                "--host".to_string(),
                "127.0.0.1".to_string(),
            ]
            .into_iter(),
        )
        .unwrap();
        assert_eq!(args.token, "fictional-hub-token");
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn parse_args_prefers_hub_token_over_token_file() {
        let data = crate::test_util::scratch();
        std::fs::write(data.join("hub.token"), "fictional-hub-token").unwrap();
        std::fs::write(data.join("token"), "fictional-fallback-token").unwrap();
        let args = parse_args_from(["--data".to_string(), data.display().to_string()].into_iter())
            .unwrap();
        assert_eq!(args.token, "fictional-hub-token");
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn parse_args_falls_back_to_token_file_when_hub_token_missing_or_blank() {
        let data = crate::test_util::scratch();
        std::fs::write(data.join("hub.token"), " \n\t ").unwrap();
        std::fs::write(data.join("token"), " fictional-client-token ").unwrap();
        let args = parse_args_from(
            [
                "--data".to_string(),
                data.display().to_string(),
                "--host".to_string(),
                "localhost".to_string(),
            ]
            .into_iter(),
        )
        .unwrap();
        assert_eq!(args.token, "fictional-client-token");
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn parse_args_skips_local_token_on_remote_host() {
        let data = crate::test_util::scratch();
        std::fs::write(data.join("hub.token"), "fictional-hub-token").unwrap();
        let args = parse_args_from(
            [
                "--data".to_string(),
                data.display().to_string(),
                "--host".to_string(),
                "192.0.2.1".to_string(),
            ]
            .into_iter(),
        )
        .unwrap();
        assert!(args.token.is_empty());
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn send_args_inherit_local_loopback_token_when_preferred_hub_has_no_token() {
        let data = crate::test_util::scratch();
        std::fs::write(
            data.join("prefer-hub.json"),
            r#"{"host":"127.0.0.1","port":8787}"#,
        )
        .unwrap();
        std::fs::write(data.join("hub.token"), "fictional-hub-token").unwrap();
        let raw = vec![
            "send".to_string(),
            "--data".to_string(),
            data.display().to_string(),
            "hello".to_string(),
        ];
        let merged = client_args_with_preferred_hub(raw).unwrap();
        let token_pos = merged.iter().position(|v| v == "--token").unwrap();
        assert_eq!(merged[token_pos + 1], "fictional-hub-token");
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn explicit_remote_host_does_not_inherit_prefer_hub_token() {
        let data = crate::test_util::scratch();
        std::fs::write(
            data.join("prefer-hub.json"),
            r#"{"host":"127.0.0.1","port":8787,"token":"fictional-prefer-token"}"#,
        )
        .unwrap();
        std::fs::write(data.join("hub.token"), "fictional-hub-token").unwrap();
        let args = parse_args_from(
            [
                "--data".to_string(),
                data.display().to_string(),
                "--host".to_string(),
                "192.0.2.1".to_string(),
            ]
            .into_iter(),
        )
        .unwrap();
        assert!(args.token.is_empty());
        let raw = vec![
            "send".to_string(),
            "--data".to_string(),
            data.display().to_string(),
            "--host".to_string(),
            "192.0.2.1".to_string(),
            "hello".to_string(),
        ];
        let merged = client_args_with_preferred_hub(raw).unwrap();
        assert!(!merged.iter().any(|v| v == "--token"));
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn upgrade_entry_is_removed_for_any_args() {
        let cases = [
            vec![],
            vec!["check".to_string()],
            vec!["install".to_string()],
            vec!["install".to_string(), "--target".to_string(), "/tmp/fake".to_string()],
            vec!["--help".to_string()],
            vec!["anything".to_string(), "else".to_string()],
        ];
        for args in cases {
            let err = upgrade_entry(&args).unwrap_err();
            assert_eq!(err, "已移除，请用 rumi update");
        }
    }
}
