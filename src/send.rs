//! `rumi send`：只聊天身份把一句任务交给在线 runner。
//!
//! 任务就是普通 Say/Dm + ask。hub 写房间历史，runner 写 log/t。这边不另开存储。

use std::io::{self, Write};
use std::time::{Duration, Instant};

use rumi_core::client::Client;

use crate::protocol::{valid_name, Phase, Scope, ServerMsg};

const DEFAULT_NAME: &str = "rumi-bot";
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
    name: String,
    runner: Option<String>,
    dm: Option<String>,
    host: String,
    port: u16,
    token: String,
    data: Option<String>,
    no_wait: bool,
    timeout: Duration,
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
    let mut name = DEFAULT_NAME.to_string();
    let mut runner = None;
    let mut dm = None;
    let mut host = "127.0.0.1".to_string();
    let mut port = 8787u16;
    let mut token = String::new();
    let mut data = None;
    let mut no_wait = false;
    let mut timeout = Duration::from_secs(600);
    let mut help = false;
    let mut text = Vec::new();

    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        let a = a.as_ref();
        match a {
            "-h" | "--help" => help = true,
            "--as" => name = next_flag(&mut it, "--as")?,
            "--to" => runner = Some(next_flag(&mut it, "--to")?),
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
    if !valid_name(&name) {
        return Err("名字 1-24，不能有空格或 /".into());
    }
    if let Some(peer) = dm.as_deref() {
        if !valid_name(peer) {
            return Err("名字 1-24，不能有空格或 /".into());
        }
    }
    if let Some(who) = runner.as_deref() {
        if !valid_name(who) {
            return Err("名字 1-24，不能有空格或 /".into());
        }
    }
    Ok(Parsed::Send(SendOpts {
        name,
        runner,
        dm,
        host,
        port,
        token,
        data,
        no_wait,
        timeout,
        text,
    }))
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

/// 不给 runner 时，在线 agent 只有一个就用它，否则列出。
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
        [] => Err("没有在线 runner".into()),
        many => Err(format!("多个 runner，用 --to 指定: {}", many.join(", "))),
    }
}

fn join_failure(name: &str, message: &str) -> String {
    if message == "名字已被占用" {
        format!("名字已被占用，没有抢 {name}")
    } else {
        format!("进不去: {message}")
    }
}

struct Watch {
    name: String,
    text: String,
    runner: String,
    dm: Option<String>,
    job_id: Option<String>,
    echoed: bool,
}

enum Step {
    Quiet,
    Line(String),
    Done(String),
    Failed(String),
    Reject(String),
}

/// 绑定发出去之后、asker/runner/列对得上的第一段 Prog。
/// Job 只发给 runner，这边靠回推认。回推早于自己的 Msg 的，不当成这次的。
fn watch_msg(watch: &mut Watch, msg: &ServerMsg) -> Step {
    match msg {
        ServerMsg::Err { message } => Step::Reject(message.clone()),
        ServerMsg::Msg {
            from,
            text,
            scope,
            to,
            ..
        } => {
            if from == &watch.name && text == &watch.text && same_column(watch, *scope, to) {
                watch.echoed = true;
                Step::Line(format!("{from}: {text}"))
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
            if asker != &watch.name || runner != &watch.runner || !same_column(watch, *scope, to) {
                return Step::Quiet;
            }
            if watch.job_id.is_none() {
                if !watch.echoed {
                    return Step::Quiet;
                }
                watch.job_id = Some(job_id.clone());
            } else if watch.job_id.as_deref() != Some(job_id) {
                return Step::Quiet;
            }
            match phase {
                Phase::Done => Step::Done(text.clone()),
                Phase::Error => Step::Failed(text.clone()),
                _ if text.is_empty() => Step::Quiet,
                _ => Step::Line(format!("{runner}: {text}")),
            }
        }
        _ => Step::Quiet,
    }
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
    let mut client =
        match Client::connect_chat(&opts.host, opts.port, &opts.name, &opts.token).await {
            Ok(client) => client,
            Err(e) => return fail(e),
        };
    let agents = match hello(&mut client, &opts.name).await {
        Ok(agents) => agents,
        Err(e) => return fail(e),
    };
    let runner = if let Some(peer) = opts.dm.clone() {
        peer
    } else {
        match pick_runner(opts.runner.as_deref(), &agents) {
            Ok(name) => name,
            Err(e) => return fail(e),
        }
    };
    let sent = if opts.dm.is_some() {
        client.dm(&runner, &text, true).await
    } else {
        client.say_to(&text, true, Some(runner.clone())).await
    };
    if let Err(e) = sent {
        return fail(e);
    }
    let mut watch = Watch {
        name: opts.name,
        text,
        runner,
        dm: opts.dm,
        job_id: None,
        echoed: false,
    };
    let deadline = Instant::now() + opts.timeout;
    loop {
        if opts.no_wait && watch.echoed {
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

async fn hello(client: &mut Client, name: &str) -> Result<Vec<String>, String> {
    match tokio::time::timeout(LOGIN_WAIT, client.recv()).await {
        Err(_) => Err("登录超时".into()),
        Ok(None) => Err("连接断了".into()),
        Ok(Some(Err(e))) => Err(e.to_string()),
        Ok(Some(Ok(ServerMsg::Ok { agents, .. }))) => Ok(agents),
        Ok(Some(Ok(ServerMsg::Err { message }))) => Err(join_failure(name, &message)),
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

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use rumi_core::client::{Client, Join};
    use rumi_core::protocol::{ClientMsg, Hist, Phase, Scope, ServerMsg};

    use super::*;
    use crate::hub::start_hub;
    use crate::protocol::nid;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_string()).collect()
    }

    fn parse(list: &[&str]) -> SendOpts {
        match parse_send_args(args(list)).unwrap() {
            Parsed::Send(opts) => opts,
            Parsed::Help => panic!("help"),
        }
    }

    #[test]
    fn parse_defaults_and_flags() {
        let opts = parse(&["修一下"]);
        assert_eq!(opts.name, "rumi-bot");
        assert_eq!(opts.text, "修一下");
        assert!(opts.runner.is_none());
        assert!(opts.dm.is_none());
        assert_eq!(opts.host, "127.0.0.1");
        assert_eq!(opts.port, 8787);
        assert!(opts.token.is_empty());
        assert!(opts.data.is_none());
        assert!(!opts.no_wait);
        assert_eq!(opts.timeout, Duration::from_secs(600));

        let opts = parse(&[
            "--as",
            "pixel",
            "--to",
            "mac",
            "--host",
            "localhost",
            "--port",
            "9",
            "--token",
            "s",
            "--data",
            "/tmp/rumi",
            "--timeout",
            "3",
            "--no-wait",
            "hello",
            "world",
        ]);
        assert_eq!(opts.name, "pixel");
        assert_eq!(opts.runner.as_deref(), Some("mac"));
        assert_eq!(opts.host, "localhost");
        assert_eq!(opts.port, 9);
        assert_eq!(opts.token, "s");
        assert_eq!(opts.data.as_deref(), Some("/tmp/rumi"));
        assert!(opts.no_wait);
        assert_eq!(opts.timeout, Duration::from_secs(3));
        assert_eq!(opts.text, "hello world");

        let opts = parse(&["--dm", "mac", "悄悄"]);
        assert_eq!(opts.dm.as_deref(), Some("mac"));
        assert_eq!(opts.text, "悄悄");
        assert!(matches!(
            parse_send_args(args(&["--help"])),
            Ok(Parsed::Help)
        ));
        assert!(matches!(
            parse_send_args(args(&["-h", "x"])),
            Ok(Parsed::Help)
        ));
    }

    #[test]
    fn parse_rejects_bad_input() {
        assert_eq!(parse_send_args(args(&[])).unwrap_err(), "缺少任务文本");
        assert_eq!(parse_send_args(args(&["  "])).unwrap_err(), "缺少任务文本");
        assert_eq!(
            parse_send_args(args(&["--port"])).unwrap_err(),
            "缺少 --port"
        );
        assert_eq!(
            parse_send_args(args(&["--port", "no"])).unwrap_err(),
            "端口不对"
        );
        assert_eq!(
            parse_send_args(args(&["--timeout", "x", "hi"])).unwrap_err(),
            "超时不对"
        );
        assert_eq!(
            parse_send_args(args(&["--as", "has space", "hi"])).unwrap_err(),
            "名字 1-24，不能有空格或 /"
        );
        assert!(parse_send_args(args(&["--nope", "hi"]))
            .unwrap_err()
            .contains("未知参数"));
        assert_eq!(parse(&["--timeout", "0", "hi"]).timeout, Duration::ZERO);
    }

    #[test]
    fn pick_runner_uses_the_only_agent_or_lists() {
        assert_eq!(pick_runner(None, &["mac".into()]).unwrap(), "mac");
        assert_eq!(
            pick_runner(Some("lee"), &["mac".into(), "lee".into()]).unwrap(),
            "lee"
        );
        assert_eq!(
            pick_runner(Some("  "), &["mac".into()]).unwrap(),
            "mac",
            "空白 --to 当没给"
        );
        assert_eq!(pick_runner(None, &[]).unwrap_err(), "没有在线 runner");
        let err = pick_runner(None, &["lee".into(), "mac".into(), "lee".into()]).unwrap_err();
        assert_eq!(err, "多个 runner，用 --to 指定: lee, mac");
        assert_eq!(
            pick_runner(Some("ghost"), &["mac".into()]).unwrap(),
            "ghost"
        );
    }

    #[test]
    fn exit_code_maps_outcome() {
        assert_eq!(exit_code(WaitEnd::Done), 0);
        assert_eq!(exit_code(WaitEnd::Failed), 1);
        assert_eq!(exit_code(WaitEnd::TimedOut), 2);
    }

    #[test]
    fn name_taken_does_not_claim_the_name() {
        assert_eq!(
            join_failure("rumi-bot", "名字已被占用"),
            "名字已被占用，没有抢 rumi-bot"
        );
        assert_eq!(join_failure("rumi-bot", "token 不对"), "进不去: token 不对");
    }

    fn watch(dm: Option<&str>) -> Watch {
        Watch {
            name: "rumi-bot".into(),
            text: "ping".into(),
            runner: "mac".into(),
            dm: dm.map(str::to_string),
            job_id: None,
            echoed: false,
        }
    }

    fn room_msg(from: &str, text: &str) -> ServerMsg {
        ServerMsg::Msg {
            id: "m".into(),
            scope: Scope::Room,
            from: from.into(),
            to: None,
            text: text.into(),
            ts: 1,
        }
    }

    fn room_prog(id: &str, asker: &str, phase: Phase, text: &str) -> ServerMsg {
        ServerMsg::Prog {
            job_id: id.into(),
            scope: Scope::Room,
            asker: asker.into(),
            runner: "mac".into(),
            to: None,
            phase,
            text: text.into(),
            ts: 2,
        }
    }

    #[test]
    fn watch_binds_this_job_and_maps_terminal_phases() {
        let mut w = watch(None);
        assert!(matches!(
            watch_msg(&mut w, &room_prog("old", "rumi-bot", Phase::Done, "旧的")),
            Step::Quiet
        ));
        assert!(!w.echoed);
        assert!(matches!(
            watch_msg(&mut w, &room_msg("lee", "ping")),
            Step::Quiet
        ));
        assert!(matches!(
            watch_msg(&mut w, &room_msg("rumi-bot", "ping")),
            Step::Line(line) if line == "rumi-bot: ping"
        ));
        assert!(w.echoed);
        assert!(matches!(
            watch_msg(&mut w, &room_prog("j", "lee", Phase::Thinking, "别人")),
            Step::Quiet
        ));
        assert!(matches!(
            watch_msg(&mut w, &room_prog("j", "rumi-bot", Phase::Thinking, "正在想")),
            Step::Line(line) if line == "mac: 正在想"
        ));
        assert_eq!(w.job_id.as_deref(), Some("j"));
        assert!(matches!(
            watch_msg(&mut w, &room_prog("other", "rumi-bot", Phase::Done, "不是")),
            Step::Quiet
        ));
        assert!(matches!(
            watch_msg(&mut w, &room_prog("j", "rumi-bot", Phase::Error, "炸了")),
            Step::Failed(text) if text == "炸了"
        ));

        let mut w = watch(None);
        watch_msg(&mut w, &room_msg("rumi-bot", "ping"));
        assert!(matches!(
            watch_msg(&mut w, &room_prog("j", "rumi-bot", Phase::Done, "好了")),
            Step::Done(text) if text == "好了"
        ));

        let mut w = watch(None);
        assert!(matches!(
            watch_msg(&mut w, &ServerMsg::Err { message: "mac 不在线".into() }),
            Step::Reject(text) if text == "mac 不在线"
        ));
    }

    #[test]
    fn watch_dm_ignores_room_traffic() {
        let mut w = watch(Some("mac"));
        assert!(matches!(
            watch_msg(&mut w, &room_msg("rumi-bot", "ping")),
            Step::Quiet
        ));
        let dm = ServerMsg::Msg {
            id: "m".into(),
            scope: Scope::Dm,
            from: "rumi-bot".into(),
            to: Some("mac".into()),
            text: "ping".into(),
            ts: 1,
        };
        assert!(matches!(watch_msg(&mut w, &dm), Step::Line(_)));
        let prog = ServerMsg::Prog {
            job_id: "j".into(),
            scope: Scope::Dm,
            asker: "rumi-bot".into(),
            runner: "mac".into(),
            to: Some("mac".into()),
            phase: Phase::Done,
            text: "悄悄好了".into(),
            ts: 2,
        };
        assert!(matches!(
            watch_msg(&mut w, &prog),
            Step::Done(text) if text == "悄悄好了"
        ));
    }

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rumi-send-{}-{}", std::process::id(), nid()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn opts(port: u16, data: &Path, text: &str) -> SendOpts {
        SendOpts {
            name: "rumi-bot".into(),
            runner: None,
            dm: None,
            host: "127.0.0.1".into(),
            port,
            token: String::new(),
            data: Some(data.display().to_string()),
            no_wait: false,
            timeout: Duration::from_secs(5),
            text: text.into(),
        }
    }

    async fn boot() -> (crate::hub::Hub, u16, PathBuf) {
        let dir = scratch();
        let hub = start_hub("127.0.0.1", 0, String::new(), dir.clone())
            .await
            .unwrap();
        let port = hub.addr.port();
        (hub, port, dir)
    }

    async fn join_agent(port: u16, name: &str) -> Client {
        let mut client = Client::connect("127.0.0.1", port).await.unwrap();
        client
            .join(Join {
                name: name.into(),
                token: String::new(),
                agent: true,
                editor: false,
            })
            .await
            .unwrap();
        let ok = tokio::time::timeout(Duration::from_secs(2), client.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(ok, ServerMsg::Ok { .. }), "{ok:?}");
        client
    }

    async fn until_job(client: &mut Client) -> ServerMsg {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "no job");
            let msg = tokio::time::timeout(left, client.recv())
                .await
                .expect("timeout")
                .expect("closed")
                .expect("frame");
            if matches!(msg, ServerMsg::Job { .. }) {
                return msg;
            }
        }
    }

    async fn answer(client: &mut Client, text: &str) {
        let job = until_job(client).await;
        let ServerMsg::Job {
            job_id,
            scope,
            asker,
            to,
            ..
        } = job
        else {
            unreachable!();
        };
        client
            .send(ClientMsg::Prog {
                job_id: job_id.clone(),
                scope,
                asker: asker.clone(),
                to: to.clone(),
                phase: Phase::Thinking,
                text: "正在想".into(),
            })
            .await
            .unwrap();
        client
            .send(ClientMsg::Prog {
                job_id,
                scope,
                asker,
                to,
                phase: Phase::Done,
                text: text.into(),
            })
            .await
            .unwrap();
    }

    async fn room(port: u16) -> Vec<Hist> {
        let mut peek = Client::connect_chat("127.0.0.1", port, "peek", "")
            .await
            .unwrap();
        match tokio::time::timeout(Duration::from_secs(2), peek.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
        {
            ServerMsg::Ok { room, .. } => room,
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn send_waits_for_the_only_runner_and_lands_in_history() {
        let (hub, port, dir) = boot().await;
        let mut mac = join_agent(port, "mac").await;
        let opts = opts(port, &dir, "ping");
        let run = tokio::spawn(async move { execute(opts).await });
        answer(&mut mac, "好了").await;
        assert_eq!(run.await.unwrap(), 0);
        let room = room(port).await;
        assert!(room.iter().any(|h| matches!(
            h,
            Hist::Msg { from, text, scope: Scope::Room, .. } if from == "rumi-bot" && text == "ping"
        )));
        assert!(room.iter().any(|h| matches!(
            h,
            Hist::Prog { phase: Phase::Done, text, asker, runner, .. }
                if text == "好了" && asker == "rumi-bot" && runner == "mac"
        )));
        hub.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn send_to_named_runner_when_several_are_online() {
        let (hub, port, dir) = boot().await;
        let mut mac = join_agent(port, "mac").await;
        let _lee = join_agent(port, "lee").await;
        let mut opts = opts(port, &dir, "问 mac");
        opts.runner = Some("mac".into());
        let run = tokio::spawn(async move { execute(opts).await });
        let job = until_job(&mut mac).await;
        let ServerMsg::Job {
            job_id,
            scope,
            asker,
            to,
            text,
            ..
        } = job
        else {
            unreachable!();
        };
        assert_eq!(text, "问 mac");
        mac.send(ClientMsg::Prog {
            job_id,
            scope,
            asker,
            to,
            phase: Phase::Done,
            text: "mac 答了".into(),
        })
        .await
        .unwrap();
        assert_eq!(run.await.unwrap(), 0);
        hub.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn several_runners_without_to_does_not_post() {
        let (hub, port, dir) = boot().await;
        let _mac = join_agent(port, "mac").await;
        let _lee = join_agent(port, "lee").await;
        let code = execute(opts(port, &dir, "不要发出去")).await;
        assert_eq!(code, 1);
        let room = room(port).await;
        assert!(!room.iter().any(|h| matches!(
            h,
            Hist::Msg { text, .. } if text == "不要发出去"
        )));
        hub.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn taken_name_is_not_stolen() {
        let (hub, port, dir) = boot().await;
        let mut holder = Client::connect_chat("127.0.0.1", port, "rumi-bot", "")
            .await
            .unwrap();
        let ok = tokio::time::timeout(Duration::from_secs(2), holder.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(ok, ServerMsg::Ok { .. }));
        let code = execute(opts(port, &dir, "挤进来")).await;
        assert_eq!(code, 1);
        holder.say("still-here", false).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut saw = false;
        while Instant::now() < deadline {
            let left = deadline.saturating_duration_since(Instant::now());
            let msg = tokio::time::timeout(left, holder.recv())
                .await
                .expect("timeout")
                .expect("closed")
                .expect("frame");
            if let ServerMsg::Msg { text, .. } = msg {
                assert_eq!(text, "still-here");
                saw = true;
                break;
            }
        }
        assert!(saw, "占用者还在，没有被挤掉");
        hub.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn missing_runner_fails_without_a_room_line() {
        let (hub, port, dir) = boot().await;
        let _mac = join_agent(port, "mac").await;
        let mut opts = opts(port, &dir, "没人");
        opts.runner = Some("ghost".into());
        assert_eq!(execute(opts).await, 1);
        let room = room(port).await;
        assert!(!room.iter().any(|h| matches!(
            h,
            Hist::Msg { text, .. } if text == "没人"
        )));
        hub.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn wait_timeout_is_exit_two() {
        let (hub, port, dir) = boot().await;
        let _mac = join_agent(port, "mac").await;
        let mut opts = opts(port, &dir, "别回");
        opts.timeout = Duration::from_millis(400);
        assert_eq!(execute(opts).await, exit_code(WaitEnd::TimedOut));
        hub.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn no_wait_returns_after_the_say_is_in_the_room() {
        let (hub, port, dir) = boot().await;
        let mut mac = join_agent(port, "mac").await;
        let mut opts = opts(port, &dir, "先走");
        opts.no_wait = true;
        assert_eq!(execute(opts).await, 0);
        let job = until_job(&mut mac).await;
        assert!(
            matches!(job, ServerMsg::Job { text, asker, .. } if text == "先走" && asker == "rumi-bot")
        );
        let room = room(port).await;
        assert!(room.iter().any(|h| matches!(
            h,
            Hist::Msg { from, text, .. } if from == "rumi-bot" && text == "先走"
        )));
        hub.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn dm_is_a_normal_ask_and_is_stored() {
        let (hub, port, dir) = boot().await;
        let mut mac = join_agent(port, "mac").await;
        let mut opts = opts(port, &dir, "私信");
        opts.dm = Some("mac".into());
        let run = tokio::spawn(async move { execute(opts).await });
        let job = until_job(&mut mac).await;
        let ServerMsg::Job {
            job_id,
            scope,
            asker,
            to,
            text,
            ..
        } = job
        else {
            unreachable!();
        };
        assert_eq!(scope, Scope::Dm);
        assert_eq!(text, "私信");
        assert_eq!(asker, "rumi-bot");
        mac.send(ClientMsg::Prog {
            job_id,
            scope,
            asker,
            to,
            phase: Phase::Done,
            text: "私信好了".into(),
        })
        .await
        .unwrap();
        assert_eq!(run.await.unwrap(), 0);
        let mut back = Client::connect_chat("127.0.0.1", port, "rumi-bot", "")
            .await
            .unwrap();
        let ok = tokio::time::timeout(Duration::from_secs(2), back.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let ServerMsg::Ok { dm, .. } = ok else {
            panic!("{ok:?}");
        };
        assert!(dm.iter().any(|h| matches!(
            h,
            Hist::Msg { text, scope: Scope::Dm, .. } if text == "私信"
        )));
        assert!(dm.iter().any(|h| matches!(
            h,
            Hist::Prog { phase: Phase::Done, text, .. } if text == "私信好了"
        )));
        hub.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
