//! `rumi send`：静默派发。房间留一行系统通知，再由指定 bot 开跑。
//!
//! 派发连接不进 peers，不写进入/离开。任务全文进 Job，通知过长会截断。

use std::io::{self, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use rumi_core::client::Client;

use rumi_core::protocol::{
    received_prefix, valid_name, valid_source, Phase, Scope, ServerMsg, DEFAULT_SOURCE,
};

const LOGIN_WAIT: Duration = Duration::from_secs(10);

/// 这次等待的结局。退出码只从这里来。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WaitEnd {
    Done,
    Failed,
    TimedOut,
}

pub(crate) fn exit_code(end: WaitEnd) -> i32 {
    match end {
        WaitEnd::Done => 0,
        WaitEnd::Failed => 1,
        WaitEnd::TimedOut => 2,
    }
}

#[derive(Debug)]
struct SendOpts {
    from: String,
    from_explicit: bool,
    runner: Option<String>,
    device: Option<String>,
    dm: Option<String>,
    host: String,
    port: u16,
    token: String,
    data: Option<String>,
    no_wait: bool,
    timeout: Duration,
    /// 默认开。失败或没做完会再派，直到验收、交接或卡住。
    loop_on: bool,
    priority: Option<i32>,
    resources: Vec<String>,
    text: String,
}

#[derive(Debug)]
enum Parsed {
    Help,
    Send(SendOpts),
}

pub(crate) async fn entry(args: &[String]) -> i32 {
    match parse_send_args(args) {
        Ok(Parsed::Help) => {
            crate::cli::print_help();
            exit_code(WaitEnd::Done)
        }
        Ok(Parsed::Send(opts)) => execute(opts).await,
        Err(e) => fail(e),
    }
}

fn parse_send_args<I, S>(args: I) -> Result<Parsed, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut from = DEFAULT_SOURCE.to_string();
    let mut from_explicit = false;
    let mut runner = None;
    let mut device = None;
    let mut dm = None;
    let mut host = "127.0.0.1".to_string();
    let mut port = 8787u16;
    let mut token = String::new();
    let mut data = None;
    let mut no_wait = false;
    let mut timeout = Duration::from_secs(600);
    let mut loop_on = true;
    let mut help = false;
    let mut text = Vec::new();

    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        let a = a.as_ref();
        match a {
            "-h" | "--help" => help = true,
            "--from" => {
                from = next_flag(&mut it, "--from")?;
                from_explicit = true;
            }
            // Runner targets (including rumi aliases) are resolved by the hub, not seat validation.
            "--to" => runner = Some(next_flag(&mut it, "--to")?),
            "--device" => {
                let value = next_flag(&mut it, "--device")?;
                if value.trim().is_empty() {
                    return Err("--device 不能为空".into());
                }
                device = Some(value);
            }
            "--dm" => dm = Some(next_flag(&mut it, "--dm")?),
            "--host" => host = next_flag(&mut it, "--host")?,
            "--port" => {
                port = next_flag(&mut it, "--port")?
                    .parse()
                    .map_err(|_| "端口不对".to_string())?;
            }
            "--token" => token = next_flag(&mut it, "--token")?,
            "--data" => data = Some(next_flag(&mut it, "--data")?),
            "--no-wait" => no_wait = true,
            "--loop" => loop_on = true,
            "--no-loop" => loop_on = false,
            "--type" => {
                let ty = next_flag(&mut it, "--type")?;
                return Err(format!("send --type {ty} 已移除；请改用 rumi task"));
            }
            "--phenomenon" | "--rule" | "--targeted-test" | "--file" => {
                return Err(format!("{a} 已移除：修复卡产线已下线，请改用 rumi task"));
            }
            "--goal" | "--target" | "--output" => {
                return Err(format!(
                    "{a} 已移除：AIDE 卡包装已下线，请改用 rumi task + 原生 rumi aide"
                ));
            }
            "--timeout" => {
                let secs: u64 = next_flag(&mut it, "--timeout")?
                    .parse()
                    .map_err(|_| "超时不对".to_string())?;
                timeout = Duration::from_secs(secs);
            }
            other if other.starts_with('-') => return Err(format!("未知参数 {other}")),
            other => text.push(other.to_string()),
        }
    }
    if help {
        return Ok(Parsed::Help);
    }
    let text = text.join(" ").trim().to_string();
    if text.is_empty() {
        return Err("缺少任务文本".into());
    }
    let from = from.trim().to_string();
    if !valid_source(&from) {
        return Err("--from 来源须为 1-24 字符，不能含 / 或控制字符".into());
    }
    if let Some(peer) = dm.as_deref() {
        if device.is_some() {
            return Err("--device 不能与 --dm 同用，请用 --to 指定执行 bot".into());
        }
        if !valid_name(peer) {
            return Err("--dm 座位名须为 1-24 字符，不能含空白、/ 或使用 rumi 别名".into());
        }
    }
    if let Some(target) = runner.as_deref() {
        let target = target.trim();
        if target.contains('/') {
            return Err("--to 暂只支持 bot 名，不支持设备/路径目标".into());
        }
        if !valid_name(target) {
            return Err("--to 目标须为有效 bot 名（1-24，不能含空白或 /）".into());
        }
    }
    let resources = Vec::new();
    let priority = None;
    Ok(Parsed::Send(SendOpts {
        from,
        from_explicit,
        runner,
        device,
        dm,
        host,
        port,
        token,
        data,
        no_wait,
        timeout,
        loop_on,
        priority,
        resources,
        text,
    }))
}

fn aide_session_link(text: &str) -> Option<(String, String)> {
    text.split_whitespace().find_map(|token| {
        let link =
            token.trim_matches(|ch: char| matches!(ch, ')' | ']' | '}' | '，' | '。' | '"' | '\''));
        let Some((base, query)) = link.split_once('?') else {
            return None;
        };
        if !base.starts_with("https://aide.maxiot.com/") {
            return None;
        }
        for pair in query.split('&').filter(|pair| !pair.is_empty()) {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            if key == "sessionId" && !value.is_empty() {
                return Some((value.to_string(), link.to_string()));
            }
        }
        None
    })
}

fn next_flag<I, S>(it: &mut I, flag: &str) -> Result<String, String>
where
    I: Iterator<Item = S>,
    S: AsRef<str>,
{
    it.next()
        .map(|s| s.as_ref().to_string())
        .ok_or_else(|| format!("缺少 {flag}"))
}

/// 不给 runner 时，在线 bot 只有一个就用它，否则列出。
pub(crate) fn pick_runner(explicit: Option<&str>, agents: &[String]) -> Result<String, String> {
    if let Some(name) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(name.to_string());
    }
    let mut names = Vec::new();
    for name in agents {
        if !name.is_empty() && !names.contains(name) {
            names.push(name.clone());
        }
    }
    match names.as_slice() {
        [one] => Ok(one.clone()),
        [] => Err("没有在线 bot".into()),
        many => Err(format!("多个 bot，用 --to 指定: {}", many.join(", "))),
    }
}

struct Watch {
    from: String,
    prefix: String,
    runner: String,
    dm: Option<String>,
    job_id: Option<String>,
    acked: bool,
    /// 开了就等到验收、交接或卡住。中途的 done / error 只是一轮。
    looping: bool,
}

enum Step {
    Quiet,
    Line(String),
    Done(String),
    Failed(String),
    Reject(String),
}

/// 先认自己的系统通知，再绑定 asker/runner/列对得上的第一段 Prog。
/// 通知之前的进度不当成这次的。
fn watch_msg(watch: &mut Watch, msg: &ServerMsg) -> Step {
    match msg {
        ServerMsg::Err { message } => Step::Reject(message.clone()),
        ServerMsg::Sys { text, .. } => {
            if !watch.acked && text.starts_with(&watch.prefix) {
                watch.acked = true;
                Step::Line(text.clone())
            } else {
                Step::Quiet
            }
        }
        ServerMsg::Prog {
            job_id,
            scope,
            asker,
            runner,
            to,
            phase,
            text,
            ..
        } => {
            if !watch.acked
                || asker != &watch.from
                || !same_runner(&watch.runner, runner)
                || !same_column(watch, *scope, to)
            {
                return Step::Quiet;
            }
            if watch.job_id.is_none() {
                watch.job_id = Some(job_id.clone());
            } else if watch.job_id.as_deref() != Some(job_id) {
                return Step::Quiet;
            }
            match phase {
                Phase::Done if watch.looping => Step::Line(text.clone()),
                Phase::Done => Step::Done(text.clone()),
                Phase::Error if watch.looping && !hard_stop(text) => Step::Line(text.clone()),
                Phase::Error => Step::Failed(text.clone()),
                Phase::Accepted => Step::Done(String::new()),
                Phase::Blocked => Step::Failed(text.clone()),
                Phase::Handoff => Step::Done(text.clone()),
                Phase::Continue if watch.looping => {
                    let next = text.trim();
                    if !next.is_empty() {
                        watch.job_id = Some(next.to_string());
                        Step::Line(format!("继续 {next}"))
                    } else {
                        Step::Quiet
                    }
                }
                _ if text.is_empty() => Step::Quiet,
                _ => Step::Line(format!("{runner}: {text}")),
            }
        }
        _ => Step::Quiet,
    }
}

fn same_runner(expected: &str, actual: &str) -> bool {
    if expected == actual {
        return true;
    }
    match (
        rumi_core::protocol::device_agent_parts(expected),
        rumi_core::protocol::device_agent_parts(actual),
    ) {
        (Some((owner, device, agent)), Some((other_owner, other_device, other_agent))) => {
            (owner == "*" || owner == other_owner)
                && device
                    .split('.')
                    .next()
                    .unwrap_or(&device)
                    .eq_ignore_ascii_case(other_device.split('.').next().unwrap_or(&other_device))
                && (agent == other_agent
                    || rumi_core::protocol::is_rumi(&agent)
                        && rumi_core::protocol::is_rumi(&other_agent))
        }
        (None, None) => {
            rumi_core::protocol::is_rumi(expected) && rumi_core::protocol::is_rumi(actual)
        }
        _ => false,
    }
}

fn hard_stop(text: &str) -> bool {
    text == rumi_core::protocol::STOPPED || text == "断线取消"
}

fn same_column(watch: &Watch, scope: Scope, to: &Option<String>) -> bool {
    match &watch.dm {
        Some(peer) => scope == Scope::Dm && to.as_deref() == Some(peer.as_str()),
        None => scope == Scope::Room,
    }
}

async fn execute(opts: SendOpts) -> i32 {
    let text = opts.text.trim().to_string();
    if text.is_empty() {
        return fail("缺少任务文本");
    }
    let data = crate::cli::data_dir(opts.data.as_deref());
    crate::set_data(data.clone());
    if let Err(e) = crate::cli::ensure_hub(&opts.host, opts.port, &opts.token, &data).await {
        return fail(e);
    }
    if let Some(note) = crate::cli::take_hub_note() {
        eprintln!("{note}");
    }
    let mut client = match Client::connect_silent(&opts.host, opts.port, &opts.token).await {
        Ok(client) => client,
        Err(e) => return fail(e),
    };
    let agents = match hello(&mut client).await {
        Ok(agents) => agents,
        Err(e) => return fail(e),
    };
    let runner = if let Some(peer) = opts.dm.clone() {
        peer
    } else if let Some(device) = &opts.device {
        if opts
            .runner
            .as_deref()
            .is_some_and(|runner| runner.contains('/'))
        {
            return fail("--device 不能与设备限定的 --to 同用");
        }
        rumi_core::protocol::device_agent_target(
            "*",
            device.trim(),
            opts.runner
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .unwrap_or(rumi_core::protocol::RUMI),
        )
    } else {
        match pick_runner(opts.runner.as_deref(), &agents) {
            Ok(name) => name,
            Err(e) => return fail(e),
        }
    };
    let from = reuse_from_for_aide_session(&data, &runner, &text, &opts.from, opts.from_explicit);
    if let Err(e) = client
        .assign_task_with(
            &text,
            &from,
            Some(runner.clone()),
            opts.dm.clone(),
            Some(opts.loop_on),
            opts.priority,
            opts.resources.clone(),
            Vec::new(),
        )
        .await
    {
        return fail(e);
    }
    let mut watch = Watch {
        from: from.clone(),
        prefix: received_prefix(&from),
        runner,
        dm: opts.dm,
        job_id: None,
        acked: false,
        looping: opts.loop_on,
    };
    let deadline = Instant::now() + opts.timeout;
    loop {
        if opts.no_wait && watch.acked {
            return exit_code(WaitEnd::Done);
        }

        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return timed_out();
        }
        let msg = match tokio::time::timeout(left, client.recv()).await {
            Err(_) => return timed_out(),
            Ok(None) => return fail("连接断了"),
            Ok(Some(Err(e))) => return fail(e),
            Ok(Some(Ok(msg))) => msg,
        };
        match watch_msg(&mut watch, &msg) {
            Step::Quiet => {}
            Step::Line(line) => emit(&line),
            Step::Done(text) => {
                emit_result(&text);
                return exit_code(WaitEnd::Done);
            }
            Step::Failed(text) => {
                emit_result(&text);
                return exit_code(WaitEnd::Failed);
            }
            Step::Reject(message) => return fail(message),
        }
    }
}

fn reuse_from_for_aide_session(
    data: &Path,
    runner: &str,
    text: &str,
    from: &str,
    from_explicit: bool,
) -> String {
    use crate::dispatch_log::task::TaskStatus;
    if from_explicit || from != DEFAULT_SOURCE {
        return from.to_string();
    }
    let Some((session_id, _)) = aide_session_link(text) else {
        return from.to_string();
    };
    let mut records: Vec<_> = crate::dispatch_log::task::list(data)
        .into_iter()
        .filter(|record| {
            !record.deleted
                && record.runner == runner
                && matches!(
                    record.status,
                    TaskStatus::Queued | TaskStatus::Running | TaskStatus::Paused
                )
                && record
                    .aide_sessions
                    .iter()
                    .any(|session| session.session_id == session_id)
        })
        .collect();
    records.sort_by_key(|record| record.updated_ms);
    records
        .pop()
        .map(|record| record.source.from)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| from.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_rejects_removed_fix_card_flags() {
        let error = parse_send_args(["--type", "fix", "fictional task"])
            .expect_err("removed type fix must fail");
        assert!(error.contains("已移除"));
    }

    #[test]
    fn parse_rejects_removed_aide_card_flags() {
        let error = parse_send_args(["--goal", "fictional", "fictional task"])
            .expect_err("removed aide card flags must fail");
        assert!(error.contains("AIDE 卡包装已下线"));
    }

    #[test]
    fn parse_rejects_non_bot_to_target() {
        let error = parse_send_args(["--to", "dev/device/bot", "fictional task"])
            .expect_err("non-bot target must fail");
        assert!(error.contains("--to 暂只支持 bot 名"));
    }

    #[test]
    fn parse_accepts_plain_bot_to_target() {
        let parsed = parse_send_args(["--to", "buffet", "fictional task"])
            .expect("plain bot target should pass");
        match parsed {
            Parsed::Send(opts) => assert_eq!(opts.runner.as_deref(), Some("buffet")),
            Parsed::Help => panic!("unexpected help result"),
        }
    }
}

async fn hello(client: &mut Client) -> Result<Vec<String>, String> {
    match tokio::time::timeout(LOGIN_WAIT, client.recv()).await {
        Err(_) => Err("登录超时".into()),
        Ok(None) => Err("连接断了".into()),
        Ok(Some(Err(e))) => Err(e.to_string()),
        Ok(Some(Ok(ServerMsg::Ok { agents, .. }))) => Ok(agents),
        Ok(Some(Ok(ServerMsg::Err { message }))) => Err(format!("进不去: {message}")),
        Ok(Some(Ok(_))) => Err("登录没有回应".into()),
    }
}

fn emit(line: &str) {
    println!("{line}");
    let _ = io::stdout().flush();
}

fn emit_result(text: &str) {
    if !text.is_empty() {
        emit(text);
    }
}

fn fail(msg: impl std::fmt::Display) -> i32 {
    eprintln!("rumi: {msg}");
    exit_code(WaitEnd::Failed)
}

fn timed_out() -> i32 {
    eprintln!("rumi: 超时");
    exit_code(WaitEnd::TimedOut)
}
