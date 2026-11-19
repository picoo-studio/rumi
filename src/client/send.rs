//! `rumi send`：静默派发。房间留一行系统通知，再由指定 agent 开跑。
//!
//! 派发连接不进 peers，不写进入/离开。任务全文进 Job，通知过长会截断。

use std::io::{self, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use rumi_core::client::Client;

use crate::protocol::{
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

#[derive(Debug, Clone)]
pub(crate) struct FixCard {
    pub(crate) phenomenon: String,
    pub(crate) rule: String,
    pub(crate) targeted_test: String,
    pub(crate) files: Vec<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct AideCard {
    pub(crate) goal: String,
    pub(crate) target: String,
    pub(crate) output: String,
}

#[derive(Debug, Clone)]
enum Card {
    Fix(FixCard),
    Aide(AideCard),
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
    let mut task_type = String::new();
    let mut phenomenon = None;
    let mut rule = None;
    let mut targeted_test = None;
    let mut goal = None;
    let mut target = None;
    let mut output = None;
    let mut files: Vec<String> = Vec::new();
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
            "--type" => task_type = next_flag(&mut it, "--type")?,
            "--phenomenon" => phenomenon = Some(next_flag(&mut it, "--phenomenon")?),
            "--rule" => rule = Some(next_flag(&mut it, "--rule")?),
            "--targeted-test" => targeted_test = Some(next_flag(&mut it, "--targeted-test")?),
            "--goal" => goal = Some(next_flag(&mut it, "--goal")?),
            "--target" => target = Some(next_flag(&mut it, "--target")?),
            "--output" => output = Some(next_flag(&mut it, "--output")?),
            "--file" => files.push(next_flag(&mut it, "--file")?),
            "--loop-max" => {
                return Err(
                    "--loop-max 已废弃：闭环不再限制轮数，请移除此参数；关闭闭环请用 --no-loop"
                        .into(),
                );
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
    let card = if task_type.trim().is_empty() {
        None
    } else {
        match task_type.trim() {
            "fix" => {
                let phenomenon = phenomenon
                    .map(|value| value.trim().to_string())
                    .filter(|value| !value.is_empty())
                    .ok_or("修复卡缺少 --phenomenon")?;
                let rule = rule
                    .map(|value| value.trim().to_string())
                    .filter(|value| !value.is_empty())
                    .ok_or("修复卡缺少 --rule")?;
                let targeted_test = targeted_test
                    .map(|value| value.trim().to_string())
                    .filter(|value| !value.is_empty())
                    .ok_or("修复卡缺少 --targeted-test")?;
                let files: Vec<String> = files
                    .into_iter()
                    .map(|file| file.trim().to_string())
                    .filter(|file| !file.is_empty())
                    .collect();
                if files.is_empty() {
                    return Err("修复卡缺少 --file（至少一个预计改动文件）".into());
                }
                Some(Card::Fix(FixCard {
                    phenomenon,
                    rule,
                    targeted_test,
                    files,
                }))
            }
            "aide" => {
                let inferred_session = aide_session_link(&text);
                let goal = goal
                    .map(|value| value.trim().to_string())
                    .filter(|value| !value.is_empty())
                    .or_else(|| {
                        inferred_session.as_ref().map(|(session_id, link)| {
                            format!("基于 AIDE 会话 {session_id} 继续任务\n{link}")
                        })
                    })
                    .ok_or("AIDE 卡缺少 --goal（或在 TEXT 中提供含 sessionId 的 AIDE 会话链接）")?;
                let target = target
                    .map(|value| value.trim().to_string())
                    .filter(|value| !value.is_empty())
                    .or_else(|| inferred_session.as_ref().map(|(_, link)| link.clone()))
                    .ok_or(
                        "AIDE 卡缺少 --target（或在 TEXT 中提供含 sessionId 的 AIDE 会话链接）",
                    )?;
                let output = output
                    .map(|value| value.trim().to_string())
                    .filter(|value| !value.is_empty())
                    .or_else(|| {
                        inferred_session
                            .as_ref()
                            .map(|_| "结论 + 证据引用".to_string())
                    })
                    .ok_or(
                        "AIDE 卡缺少 --output（或在 TEXT 中提供含 sessionId 的 AIDE 会话链接）",
                    )?;
                Some(Card::Aide(AideCard {
                    goal,
                    target,
                    output,
                }))
            }
            _ => return Err("--type 仅支持 fix 或 aide".into()),
        }
    };
    let from = from.trim().to_string();
    if !valid_source(&from) {
        return Err("--from 来源须为 1-24 字符，不能含 / 或控制字符".into());
    }
    if let Some(peer) = dm.as_deref() {
        if device.is_some() {
            return Err("--device 不能与 --dm 同用，请用 --to 指定执行 agent".into());
        }
        if !valid_name(peer) {
            return Err("--dm 座位名须为 1-24 字符，不能含空白、/ 或使用 rumi 别名".into());
        }
    }
    let mut resources = Vec::new();
    let mut priority = None;
    let text = if let Some(card) = card {
        match card {
            Card::Fix(fix) => {
                priority = Some(crate::jobs::task::PriorityTier::P1.scheduler_value());
                resources = fix
                    .files
                    .iter()
                    .map(|file| format!("file:{file}"))
                    .collect();
                format_fix_card(&text, &fix)
            }
            Card::Aide(aide) => format_aide_card(&text, &aide),
        }
    } else {
        text
    };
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

pub(crate) fn format_fix_card(title: &str, fix: &FixCard) -> String {
    let files = fix
        .files
        .iter()
        .map(|file| format!("- {file}"))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "【修复卡】\n标题：{title}\n现象：{phenomenon}\n规则：{rule}\n定向测试：{targeted_test}\n预计改动文件：\n{files}\n\n执行约束：在本卡独立 worktree 修改，主仓目录只 pull/build；仅提交本卡文件，保留他人改动，不重启。先 fetch 并 rebase origin/main（工作区不干净时不得自动 stash 他人改动）；定向测试 + cargo build 通过后，git push origin HEAD:main，不 force；未推送不得标 done。非快进先核实远端变化再恢复，不盲目重放。\n收尾：中文提交标题含任务卡号与验收结论；回写真实提交及文件清单：RUMI_COMMIT {{\"sha\":\"<commit>\",\"message\":\"<subject>\",\"files\":[\"<path>\"]}}。\nrumi_plan 沿用本卡字段（现象/规则/定向测试）。",
        phenomenon = fix.phenomenon,
        rule = fix.rule,
        targeted_test = fix.targeted_test
    )
}

pub(crate) fn format_aide_card(title: &str, aide: &AideCard) -> String {
    format!(
        "【AIDE卡】\n标题：{title}\n目标：{goal}\nAIDE 项目/需求：{target}\n产出形式：{output}\n规则：每任务新开 AIDE 会话、等待与读回规则。\n\n验收：\n- 核对表记录会话 id、结论、文档路径。\n- 结论须附 AIDE 原文或文档片段引用，无引用不判通过。",
        goal = aide.goal,
        target = aide.target,
        output = aide.output
    )
}

const FIX_PENDING_PREFIX: &str = "待确认：";
const AIDE_PENDING_PREFIX: &str = "待确认：";

pub(crate) fn infer_fix_card_from_brief(brief: &str) -> FixCard {
    let title = brief.trim();
    let normalized = if title.is_empty() {
        "未提供问题描述"
    } else {
        title
    };
    let files = infer_fix_files(normalized);
    let targeted_test = if files
        .iter()
        .any(|file| file.starts_with(FIX_PENDING_PREFIX))
    {
        "待确认：补充覆盖本改动的最小定向测试命令（例如 cargo test --locked <name>）".to_string()
    } else {
        "待确认：补充覆盖本改动的最小定向测试命令".to_string()
    };
    FixCard {
        phenomenon: normalized.to_string(),
        rule: "修复后保持既有行为一致，并补充最小回归验证。".to_string(),
        targeted_test,
        files,
    }
}

pub(crate) fn infer_aide_card_from_brief(brief: &str) -> AideCard {
    let title = brief.trim();
    let normalized = if title.is_empty() {
        "未提供需求描述"
    } else {
        title
    };
    let target = infer_aide_target(normalized);
    let output = infer_aide_output(normalized);
    AideCard {
        goal: normalized.to_string(),
        target,
        output,
    }
}

fn infer_aide_target(brief: &str) -> String {
    for token in brief.split(|ch: char| ch.is_whitespace() || ch == '，' || ch == '。') {
        let candidate = token
            .trim_matches(|ch: char| matches!(ch, ',' | '"' | '\'' | '`' | '(' | ')' | '[' | ']'))
            .trim();
        if looks_like_source_path(candidate) {
            return candidate.to_string();
        }
    }
    format!("{AIDE_PENDING_PREFIX}补充 AIDE 项目/需求目标")
}

fn infer_aide_output(brief: &str) -> String {
    let lower = brief.to_lowercase();
    if lower.contains("结论") || lower.contains("decision") {
        return "结论 + 证据引用".into();
    }
    if lower.contains("清单") || lower.contains("checklist") || lower.contains("list") {
        return "核对清单 + 证据引用".into();
    }
    if lower.contains("报告") || lower.contains("report") {
        return "分析报告 + 证据引用".into();
    }
    if lower.contains("修复") || lower.contains("fix") {
        return "修复建议 + 证据引用".into();
    }
    format!("{AIDE_PENDING_PREFIX}补充期望产出形式")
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

fn infer_fix_files(brief: &str) -> Vec<String> {
    let mut files: Vec<String> = Vec::new();
    for token in brief.split(|ch: char| ch.is_whitespace() || ch == '，' || ch == '。') {
        let candidate = token
            .trim_matches(|ch: char| matches!(ch, ',' | '"' | '\'' | '`' | '(' | ')' | '[' | ']'))
            .trim();
        if looks_like_source_path(candidate) {
            files.push(candidate.to_string());
        }
    }
    if files.is_empty() {
        let lower = brief.to_lowercase();
        let mut push = |keyword: &str, path: &str| {
            if lower.contains(keyword) {
                files.push(path.to_string());
            }
        };
        push("/fix", "src/client/tui/mod.rs");
        push("tui", "src/client/tui/mod.rs");
        push("task", "src/client/tui/tasks.rs");
        push("send", "src/client/send.rs");
        push("cli", "src/cli.rs");
    }
    files.sort();
    files.dedup();
    if files.is_empty() {
        files.push("待确认：预计改动文件".to_string());
    }
    files
}

fn looks_like_source_path(candidate: &str) -> bool {
    if candidate.is_empty() || candidate.starts_with('-') {
        return false;
    }
    let has_slash = candidate.contains('/');
    let has_ext = candidate.rsplit_once('.').is_some_and(|(_, ext)| {
        ext.chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
            && (1..=8).contains(&ext.len())
    });
    has_slash && has_ext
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
        crate::protocol::device_agent_parts(expected),
        crate::protocol::device_agent_parts(actual),
    ) {
        (Some((owner, device, agent)), Some((other_owner, other_device, other_agent))) => {
            (owner == "*" || owner == other_owner)
                && device
                    .split('.')
                    .next()
                    .unwrap_or(&device)
                    .eq_ignore_ascii_case(other_device.split('.').next().unwrap_or(&other_device))
                && (agent == other_agent
                    || crate::protocol::is_rumi(&agent) && crate::protocol::is_rumi(&other_agent))
        }
        (None, None) => crate::protocol::is_rumi(expected) && crate::protocol::is_rumi(actual),
        _ => false,
    }
}

fn hard_stop(text: &str) -> bool {
    text == crate::protocol::STOPPED || text == "断线取消"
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
        crate::protocol::device_agent_target(
            "*",
            device.trim(),
            opts.runner
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .unwrap_or(crate::protocol::RUMI),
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
            None,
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
    use crate::jobs::task::TaskStatus;
    if from_explicit || from != DEFAULT_SOURCE {
        return from.to_string();
    }
    let Some((session_id, _)) = aide_session_link(text) else {
        return from.to_string();
    };
    let mut records: Vec<_> = crate::jobs::task::list(data)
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

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use rumi_core::client::{Client, Join};
    use rumi_core::protocol::{ClientKind, ClientMsg, Hist, Phase, Scope, ServerMsg};

    use super::*;
    use crate::hub::start_hub;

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
    fn device_selection_parses_and_watches_only_the_selected_machine() {
        let opts = parse(&[
            "--device",
            "fiction indigo",
            "--to",
            "fiction-agent",
            "task",
        ]);
        assert_eq!(opts.device.as_deref(), Some("fiction indigo"));
        assert_eq!(opts.runner.as_deref(), Some("fiction-agent"));
        assert!(parse_send_args(args(&["--device"])).is_err());
        assert!(parse_send_args(args(&["--device", "", "task"])).is_err());
        assert!(parse_send_args(args(&[
            "--device",
            "fiction-indigo",
            "--dm",
            "fiction-peer",
            "task"
        ]))
        .is_err());
        let expected =
            crate::protocol::device_agent_target("*", "FICTION-INDIGO.tail.example.", "copilot");
        assert!(same_runner(
            &expected,
            &crate::protocol::device_agent_target("*", "fiction-indigo", crate::protocol::RUMI)
        ));
        assert!(!same_runner(
            &expected,
            &crate::protocol::device_agent_target("*", "fiction-copper", crate::protocol::RUMI)
        ));
        assert!(!same_runner(&expected, crate::protocol::RUMI));
        assert!(crate::protocol::device_agent_parts("*/bad%ZZ/runner").is_none());
        assert_eq!(
            crate::protocol::device_agent_parts(&crate::protocol::device_agent_target(
                "*",
                "fiction 云/%",
                "fiction-agent"
            ))
            .unwrap()
            .1,
            "fiction 云/%"
        );
    }

    #[test]
    fn parse_defaults_and_flags() {
        let opts = parse(&["修一下"]);
        assert_eq!(opts.from, "Grok Bot");
        assert_eq!(opts.text, "修一下");
        assert!(opts.runner.is_none());
        assert!(opts.dm.is_none());
        assert_eq!(opts.host, "127.0.0.1");
        assert_eq!(opts.port, 8787);
        assert!(opts.token.is_empty());
        assert!(opts.data.is_none());
        assert!(!opts.no_wait);
        assert!(opts.loop_on);
        assert_eq!(opts.timeout, Duration::from_secs(600));

        let opts = parse(&[
            "--from",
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
        assert_eq!(opts.from, "pixel");
        assert_eq!(parse(&["--from", "Grok Bot", "hi"]).from, "Grok Bot");
        assert_eq!(opts.runner.as_deref(), Some("mac"));
        assert_eq!(opts.host, "localhost");
        assert_eq!(opts.port, 9);
        assert_eq!(opts.token, "s");
        assert_eq!(opts.data.as_deref(), Some("/tmp/rumi"));
        assert!(opts.no_wait);
        assert!(opts.loop_on);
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
    fn parse_runner_targets_and_source_labels_are_not_join_names() {
        for alias in [crate::protocol::RUMI, "rumi", "copilot"] {
            assert!(crate::protocol::is_rumi(alias));
            for source in ["Fixture Relay", "rumi"] {
                let opts = parse(&["--from", source, "--to", alias, "--no-wait", "ping"]);
                assert_eq!(opts.runner.as_deref(), Some(alias));
                assert_eq!(opts.from, source);
                assert!(opts.no_wait);
            }
        }
        // Runner lookup belongs to the hub, including rejection of unknown targets.
        let opts = parse(&["--to", "missing/runner", "ping"]);
        assert_eq!(opts.runner.as_deref(), Some("missing/runner"));
        assert!(parse_send_args(args(&["--dm", crate::protocol::RUMI, "ping"])).is_err());
    }

    #[test]
    fn parse_no_wait_runner_targets_with_default_and_explicit_sources() {
        for runner in [crate::protocol::RUMI, "rumi", "copilot", "fixture-runner"] {
            let opts = parse(&["--to", runner, "--no-wait", "ping"]);
            assert_eq!(opts.from, DEFAULT_SOURCE);
            assert!(valid_source(&opts.from));
            assert_eq!(opts.runner.as_deref(), Some(runner));
            assert!(opts.dm.is_none());
            assert!(opts.no_wait);
            assert_eq!(opts.text, "ping");

            for source in ["FixtureRelay", "Fixture Relay"] {
                let opts = parse(&["--from", source, "--to", runner, "--no-wait", "ping"]);
                assert_eq!(opts.from, source);
                assert_eq!(opts.runner.as_deref(), Some(runner));
                assert!(opts.dm.is_none());
                assert!(opts.no_wait);
                assert_eq!(opts.text, "ping");
            }
        }
    }

    #[test]
    fn parse_invalid_sources_identify_from_not_seat_names() {
        for source in [
            "",
            "   ",
            "fixture/relay",
            "fixture\nrelay",
            &"x".repeat(25),
        ] {
            let err = parse_send_args(args(&[
                "--from",
                source,
                "--to",
                crate::protocol::RUMI,
                "--no-wait",
                "ping",
            ]))
            .unwrap_err();
            assert!(err.contains("--from"), "{err}");
            assert!(err.contains("来源"), "{err}");
            assert!(!err.contains("名字"), "{err}");
        }
    }

    #[test]
    fn parse_invalid_dm_targets_identify_seat_validation() {
        for peer in [
            crate::protocol::RUMI,
            "rumi",
            "copilot",
            "",
            "fixture relay",
            "fixture/relay",
            &"x".repeat(25),
        ] {
            let err = parse_send_args(args(&["--dm", peer, "ping"])).unwrap_err();
            assert!(err.contains("--dm"), "{err}");
            assert!(err.contains("座位名"), "{err}");
        }
        assert_eq!(
            parse(&["--dm", "fixture-seat", "ping"]).dm.as_deref(),
            Some("fixture-seat")
        );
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
            parse_send_args(args(&["--from", "a/b", "hi"])).unwrap_err(),
            "--from 来源须为 1-24 字符，不能含 / 或控制字符"
        );
        assert!(parse_send_args(args(&["--as", "pixel", "hi"]))
            .unwrap_err()
            .contains("未知参数"));
        assert!(parse_send_args(args(&["--nope", "hi"]))
            .unwrap_err()
            .contains("未知参数"));
        assert_eq!(parse(&["--timeout", "0", "hi"]).timeout, Duration::ZERO);
        assert!(!parse(&["--no-loop", "hi"]).loop_on);
        for value in ["0", "2", "99"] {
            assert!(parse_send_args(args(&["--loop-max", value, "hi"]))
                .unwrap_err()
                .contains("--loop-max 已废弃"));
        }

        assert!(parse_send_args(args(&[
            "--type",
            "fix",
            "--rule",
            "不能回退",
            "--targeted-test",
            "cargo test fix_card",
            "--file",
            "src/lib.rs",
            "修复问题",
        ]))
        .unwrap_err()
        .contains("--phenomenon"));
        assert!(parse_send_args(args(&[
            "--type",
            "fix",
            "--phenomenon",
            "点击后无响应",
            "--rule",
            "不能回退",
            "--targeted-test",
            "cargo test fix_card",
            "修复问题",
        ]))
        .unwrap_err()
        .contains("--file"));
        assert!(parse_send_args(args(&[
            "--type",
            "aide",
            "--target",
            "AIDE 项目",
            "--output",
            "结论清单",
            "调研任务",
        ]))
        .unwrap_err()
        .contains("--goal"));
        assert!(parse_send_args(args(&[
            "--type",
            "aide",
            "--goal",
            "核对文档",
            "--output",
            "结论清单",
            "调研任务",
        ]))
        .unwrap_err()
        .contains("--target"));
        assert!(parse_send_args(args(&[
            "--type",
            "aide",
            "--goal",
            "核对文档",
            "--target",
            "AIDE 项目",
            "调研任务",
        ]))
        .unwrap_err()
        .contains("--output"));
    }

    #[test]
    fn parse_aide_type_formats_card_with_session_rule() {
        let opts = parse(&[
            "--type",
            "aide",
            "--goal",
            "核对文档并形成结论",
            "--target",
            "AIDE 项目 A",
            "--output",
            "风险清单 + 决策建议",
            "AIDE 卡标题",
        ]);
        assert!(opts.text.contains("【AIDE卡】"));
        assert!(opts
            .text
            .contains("规则：每任务新开 AIDE 会话、等待与读回规则。"));
        assert!(opts.text.contains("核对文档并形成结论"));
        assert!(opts.text.contains("AIDE 项目 A"));
        assert!(opts.text.contains("风险清单 + 决策建议"));
    }

    #[test]
    fn repo_policy_fix_card_uses_independent_worktree_and_no_force_push() {
        let opts = parse(&[
            "--type",
            "fix",
            "--phenomenon",
            "现象",
            "--rule",
            "修复 src/lib.rs",
            "--targeted-test",
            "cargo test repo_policy",
            "--file",
            "src/lib.rs",
            "修复问题",
        ]);
        assert!(opts.text.contains("在本卡独立 worktree 修改"));
        assert!(opts.text.contains("主仓目录只 pull/build"));
        assert!(opts.text.contains("git push origin HEAD:main，不 force"));
        assert!(opts.text.contains("未推送不得标 done"));
        assert!(!opts.text.contains("主目录 main 直接修改"));
        assert!(!opts.text.contains("不建 worktree/PR"));
        assert!(opts.text.contains("不得自动 stash 他人改动"));
    }

    #[test]
    fn parse_aide_type_accepts_session_link_without_goal_target_output() {
        let opts = parse(&[
            "--type",
            "aide",
            "AIDE 会话链接 https://aide.maxiot.com/?tenantCode=TNT&code=WKS_1&sessionId=SES_1",
        ]);
        assert!(opts.text.contains("【AIDE卡】"));
        assert!(opts.text.contains("基于 AIDE 会话 SES_1 继续任务"));
        assert!(opts
            .text
            .contains("https://aide.maxiot.com/?tenantCode=TNT&code=WKS_1&sessionId=SES_1"));
        assert!(opts.text.contains("结论 + 证据引用"));
    }

    #[test]
    fn aide_session_link_extracts_session_id() {
        let session = aide_session_link(
            "请看 https://aide.maxiot.com/?tenantCode=TNT&code=WKS_1&sessionId=SES_2。",
        )
        .unwrap();
        assert_eq!(session.0, "SES_2");
        assert!(session.1.contains("sessionId=SES_2"));
        assert!(aide_session_link("https://aide.maxiot.com/?tenantCode=TNT").is_none());
    }

    #[test]
    fn reuse_from_for_aide_session_prefers_existing_task_source() {
        let data = crate::test_util::scratch();
        let event = crate::jobs::task::JobEvent {
            id: "fictional-root",
            from: "永杰",
            runner: "fictional-runner",
            phase: "inflight",
            kind: "task",
            scope: "room",
            text: "AIDE 卡\nhttps://aide.maxiot.com/?tenantCode=TNT&code=WKS_1&sessionId=SES_BIND",
            ..Default::default()
        };
        let mut record = crate::jobs::task::on_job(&data, &event).unwrap();
        record.status = crate::jobs::task::TaskStatus::Running;
        crate::jobs::task::save(&data, &record).unwrap();
        let from = reuse_from_for_aide_session(
            &data,
            "fictional-runner",
            "继续处理 https://aide.maxiot.com/?tenantCode=TNT&code=WKS_1&sessionId=SES_BIND",
            DEFAULT_SOURCE,
            false,
        );
        assert_eq!(from, "永杰");
        let kept = reuse_from_for_aide_session(
            &data,
            "fictional-runner",
            "继续处理 https://aide.maxiot.com/?tenantCode=TNT&code=WKS_1&sessionId=SES_BIND",
            "手工来源",
            true,
        );
        assert_eq!(kept, "手工来源");
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn infer_aide_card_from_brief_falls_back_to_pending_fields() {
        let aide = infer_aide_card_from_brief("帮我在 AIDE 里看一下这个问题");
        assert_eq!(aide.goal, "帮我在 AIDE 里看一下这个问题");
        assert!(aide.target.starts_with(AIDE_PENDING_PREFIX));
        assert!(aide.output.starts_with(AIDE_PENDING_PREFIX));

        let aide = infer_aide_card_from_brief("核对 src/client/tui/mod.rs 并输出结论");
        assert_eq!(aide.target, "src/client/tui/mod.rs");
        assert_eq!(aide.output, "结论 + 证据引用");
    }

    #[test]
    fn infer_fix_card_picks_paths_from_brief() {
        let fix = infer_fix_card_from_brief("修一下 src/client/tui/mod.rs 的 /fix 草稿预览");
        assert_eq!(
            fix.phenomenon,
            "修一下 src/client/tui/mod.rs 的 /fix 草稿预览"
        );
        assert!(fix.files.iter().any(|f| f == "src/client/tui/mod.rs"));
    }

    #[test]
    fn infer_fix_card_falls_back_to_pending_file() {
        let fix = infer_fix_card_from_brief("修复一下任务创建不正确");
        assert!(!fix.rule.trim().is_empty());
        assert!(!fix.targeted_test.trim().is_empty());
        assert!(!fix.files.is_empty());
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

    fn watch(dm: Option<&str>) -> Watch {
        Watch {
            from: "Grok Bot".into(),
            prefix: received_prefix("Grok Bot"),
            runner: "mac".into(),
            dm: dm.map(str::to_string),
            job_id: None,
            acked: false,
            looping: false,
        }
    }

    fn room_sys(text: &str) -> ServerMsg {
        ServerMsg::Sys {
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
            watch_msg(&mut w, &room_prog("old", "Grok Bot", Phase::Done, "旧的")),
            Step::Quiet
        ));
        assert!(!w.acked);
        assert!(matches!(
            watch_msg(&mut w, &room_sys("从别人收到：ping")),
            Step::Quiet
        ));
        assert!(matches!(
            watch_msg(&mut w, &room_sys("从 Grok Bot 收到：ping")),
            Step::Line(line) if line == "从 Grok Bot 收到：ping"
        ));
        assert!(w.acked);
        assert!(matches!(
            watch_msg(&mut w, &room_prog("j", "lee", Phase::Thinking, "别人")),
            Step::Quiet
        ));
        assert!(matches!(
            watch_msg(&mut w, &room_prog("j", "Grok Bot", Phase::Thinking, "正在想")),
            Step::Line(line) if line == "mac: 正在想"
        ));
        assert_eq!(w.job_id.as_deref(), Some("j"));
        assert!(matches!(
            watch_msg(&mut w, &room_prog("other", "Grok Bot", Phase::Done, "不是")),
            Step::Quiet
        ));
        assert!(matches!(
            watch_msg(&mut w, &room_prog("j", "Grok Bot", Phase::Error, "炸了")),
            Step::Failed(text) if text == "炸了"
        ));

        let mut w = watch(None);
        watch_msg(&mut w, &room_sys("从 Grok Bot 收到：ping"));
        assert!(matches!(
            watch_msg(&mut w, &room_prog("j", "Grok Bot", Phase::Done, "好了")),
            Step::Done(text) if text == "好了"
        ));

        let mut w = watch(None);
        assert!(matches!(
            watch_msg(&mut w, &ServerMsg::Err { message: "mac 不在线".into() }),
            Step::Reject(text) if text == "mac 不在线"
        ));
    }

    #[test]
    fn loop_waits_for_accept_and_follows_continue() {
        let mut w = watch(None);
        w.looping = true;
        watch_msg(&mut w, &room_sys("从 Grok Bot 收到：ping"));
        assert!(matches!(
            watch_msg(&mut w, &room_prog("j", "Grok Bot", Phase::Done, "还没好")),
            Step::Line(text) if text == "还没好"
        ));
        assert!(matches!(
            watch_msg(&mut w, &room_prog("j", "Grok Bot", Phase::Continue, "j2")),
            Step::Line(text) if text == "继续 j2"
        ));
        assert_eq!(w.job_id.as_deref(), Some("j2"));
        assert!(matches!(
            watch_msg(&mut w, &room_prog("j", "Grok Bot", Phase::Done, "旧的")),
            Step::Quiet
        ));
        assert!(matches!(
            watch_msg(&mut w, &room_prog("j2", "Grok Bot", Phase::Accepted, "好了")),
            Step::Done(text) if text.is_empty()
        ));

        let mut w = watch(None);
        w.looping = true;
        watch_msg(&mut w, &room_sys("从 Grok Bot 收到：ping"));
        assert!(matches!(
            watch_msg(&mut w, &room_prog("j", "Grok Bot", Phase::Blocked, "缺权限")),
            Step::Failed(text) if text == "缺权限"
        ));
        let mut w = watch(None);
        w.looping = true;
        watch_msg(&mut w, &room_sys("从 Grok Bot 收到：ping"));
        assert!(matches!(
            watch_msg(&mut w, &room_prog("j", "Grok Bot", Phase::Handoff, "交给 scribe")),
            Step::Done(text) if text == "交给 scribe"
        ));
    }

    #[test]
    fn watch_dm_ignores_room_traffic() {
        let mut w = watch(Some("mac"));
        assert!(matches!(
            watch_msg(&mut w, &room_prog("j", "Grok Bot", Phase::Done, "房间")),
            Step::Quiet
        ));
        watch_msg(&mut w, &room_sys("从 Grok Bot 收到：ping"));
        let prog = ServerMsg::Prog {
            job_id: "j".into(),
            scope: Scope::Dm,
            asker: "Grok Bot".into(),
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

    use crate::test_util::scratch;

    fn opts(port: u16, data: &Path, text: &str) -> SendOpts {
        SendOpts {
            from: "Grok Bot".into(),
            from_explicit: false,
            runner: None,
            device: None,
            dm: None,
            host: "127.0.0.1".into(),
            port,
            token: String::new(),
            data: Some(data.display().to_string()),
            no_wait: false,
            timeout: Duration::from_secs(5),
            loop_on: true,
            priority: None,
            resources: Vec::new(),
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
        join_runner(port, name, false).await
    }

    async fn join_runner(port: u16, name: &str, editor: bool) -> Client {
        let mut client = Client::connect("127.0.0.1", port).await.unwrap();
        client
            .join(Join {
                name: name.into(),
                token: String::new(),
                agent: true,
                editor,
                silent: false,
                device: String::new(),
                client_kind: ClientKind::Unknown,
                session: String::new(),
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
    async fn device_selection_send_reaches_only_requested_socket_and_finishes() {
        if !crate::test_util::isolated(
            "client::send::tests::device_selection_send_reaches_only_requested_socket_and_finishes",
        ) {
            return;
        }
        let (hub, port, dir) = boot().await;
        let mut clients = Vec::new();
        for device in ["fiction-copper", "fiction-indigo"] {
            let mut client = Client::connect("127.0.0.1", port).await.unwrap();
            client
                .send(ClientMsg::Join {
                    name: "fiction-seat".into(),
                    token: String::new(),
                    agent: true,
                    editor: true,
                    silent: false,
                    device: device.into(),
                    client_kind: ClientKind::Desktop,
                    session: device.into(),
                })
                .await
                .unwrap();
            assert!(matches!(
                client.recv().await.unwrap().unwrap(),
                ServerMsg::Ok { .. }
            ));
            clients.push(client);
        }
        for agent in [None, Some("fiction-seat")] {
            let mut opts = opts(port, &dir, "fiction pinned task");
            opts.device = Some("FICTION-INDIGO.tail.example.".into());
            opts.runner = agent.map(str::to_string);
            opts.loop_on = false;
            let run = tokio::spawn(execute(opts));
            let job = until_job(&mut clients[1]).await;
            let ServerMsg::Job {
                job_id,
                scope,
                asker,
                to,
                ..
            } = job
            else {
                unreachable!()
            };
            loop {
                match tokio::time::timeout(Duration::from_millis(30), clients[0].recv()).await {
                    Ok(Some(Ok(ServerMsg::Job { .. }))) => panic!("other device claimed task"),
                    Ok(Some(Ok(_))) => {}
                    Err(_) => break,
                    other => panic!("unexpected connection result: {other:?}"),
                }
            }
            clients[1]
                .send(ClientMsg::Prog {
                    job_id,
                    scope,
                    asker,
                    to,
                    phase: Phase::Done,
                    text: "fiction result".into(),
                })
                .await
                .unwrap();
            assert_eq!(run.await.unwrap(), 0);
        }
        let mut invalid = opts(port, &dir, "fiction invalid device");
        invalid.device = Some("fiction-unknown".into());
        assert_eq!(execute(invalid).await, 1);
        assert!(!room(port).await.iter().any(|entry| matches!(entry,
            Hist::Sys { text, .. } if text.contains("fiction invalid device"))));
        hub.shutdown().await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn send_rumi_aliases_wait_for_canonical_results_with_source_labels() {
        if !crate::test_util::isolated(
            "client::send::tests::send_rumi_aliases_wait_for_canonical_results_with_source_labels",
        ) {
            return;
        }
        let (hub, port, dir) = boot().await;
        let mut runner = join_runner(port, "fixture-seat", true).await;
        for alias in [crate::protocol::RUMI, "rumi", "copilot"] {
            for (source, no_wait) in [
                ("Fixture Relay", false),
                ("rumi", false),
                ("Fixture Relay", true),
            ] {
                let mut opts = parse(&[
                    "--from",
                    source,
                    "--to",
                    alias,
                    "--port",
                    &port.to_string(),
                    "--data",
                    dir.to_str().unwrap(),
                    "--no-loop",
                    "--timeout",
                    "2",
                    "fixture task",
                ]);
                opts.no_wait = no_wait;
                let run = tokio::spawn(async move { execute(opts).await });
                let ServerMsg::Job {
                    job_id,
                    scope,
                    asker,
                    to,
                    rumi,
                    text,
                    ..
                } = until_job(&mut runner).await
                else {
                    unreachable!();
                };
                assert!(rumi);
                assert_eq!(asker, source);
                assert_eq!(text, "fixture task");
                runner
                    .send(ClientMsg::Prog {
                        job_id,
                        scope,
                        asker,
                        to,
                        phase: Phase::Done,
                        text: "fixture result".into(),
                    })
                    .await
                    .unwrap();
                assert_eq!(run.await.unwrap(), 0, "alias: {alias}, source: {source}");
            }
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn runner_choices_include_rumi_and_invalid_targets_are_rejected_by_hub() {
        let (hub, port, dir) = boot().await;
        let mut runner = join_runner(port, "fixture-seat", true).await;
        let mut dispatcher = Client::connect_silent("127.0.0.1", port, "").await.unwrap();
        let agents = hello(&mut dispatcher).await.unwrap();
        assert!(agents.iter().any(|name| name == crate::protocol::RUMI));
        assert!(agents.iter().any(|name| name == "fixture-seat"));
        let err = pick_runner(None, &agents).unwrap_err();
        assert!(err.contains(crate::protocol::RUMI), "{err}");
        for (target, expected) in [
            ("missing/runner", "missing/runner 不在线或没有此 agent"),
            ("missing-runner", "missing-runner 不在线"),
        ] {
            dispatcher
                .assign(
                    "fixture task",
                    "Fixture Relay",
                    Some(target.to_string()),
                    None,
                )
                .await
                .unwrap();
            let msg = tokio::time::timeout(Duration::from_secs(2), dispatcher.recv())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let ServerMsg::Err { message } = msg else {
                panic!("{msg:?}");
            };
            assert_eq!(message, expected);
        }
        assert!(!room(port).await.iter().any(|h| matches!(
            h,
            Hist::Sys { text, .. } if text.contains("fixture task")
        )));
        dispatcher
            .assign("fixture task", "Fixture Relay", None, None)
            .await
            .unwrap();
        let ServerMsg::Job { text, asker, .. } = until_job(&mut runner).await else {
            unreachable!();
        };
        assert_eq!(text, "fixture task");
        assert_eq!(asker, "Fixture Relay");
        assert!(room(port).await.iter().any(|h| matches!(
            h,
            Hist::Sys { text, .. } if text == "从 Fixture Relay 收到：fixture task"
        )));
        hub.shutdown().await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn send_waits_for_the_only_runner_and_lands_in_history() {
        if !crate::test_util::isolated(
            "client::send::tests::send_waits_for_the_only_runner_and_lands_in_history",
        ) {
            return;
        }
        let (hub, port, dir) = boot().await;
        let mut mac = join_agent(port, "mac").await;
        let opts = opts(port, &dir, "ping");
        let run = tokio::spawn(async move { execute(opts).await });
        answer(&mut mac, "好了").await;
        assert_eq!(run.await.unwrap(), 0);
        let room = room(port).await;
        assert!(room.iter().any(|h| matches!(
            h,
            Hist::Sys { text, .. } if text == "从 Grok Bot 收到：ping"
        )));
        assert!(room.iter().any(|h| matches!(
            h,
            Hist::Prog { phase: Phase::Done, text, asker, runner, .. }
                if text == "好了" && asker == "Grok Bot" && runner == "mac"
        )));
        assert!(!room.iter().any(|h| matches!(h, Hist::Msg { .. })));
        assert!(!room.iter().any(|h| matches!(
            h,
            Hist::Sys { text, .. } if text.contains("离开") || text.contains("rumi-bot")
        )));
        hub.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn send_to_named_runner_when_several_are_online() {
        if !crate::test_util::isolated(
            "client::send::tests::send_to_named_runner_when_several_are_online",
        ) {
            return;
        }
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
        assert_eq!(asker, "Grok Bot");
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
        if !crate::test_util::isolated(
            "client::send::tests::several_runners_without_to_does_not_post",
        ) {
            return;
        }
        let (hub, port, dir) = boot().await;
        let _mac = join_agent(port, "mac").await;
        let _lee = join_agent(port, "lee").await;
        let code = execute(opts(port, &dir, "不要发出去")).await;
        assert_eq!(code, 1);
        let room = room(port).await;
        assert!(!room.iter().any(|h| matches!(
            h,
            Hist::Msg { text, .. } | Hist::Sys { text, .. } if text.contains("不要发出去")
        )));
        hub.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn dispatch_does_not_enter_or_leave() {
        if !crate::test_util::isolated("client::send::tests::dispatch_does_not_enter_or_leave") {
            return;
        }
        let (hub, port, dir) = boot().await;
        let mut mac = join_agent(port, "mac").await;
        let opts = opts(port, &dir, "通知");
        let run = tokio::spawn(async move { execute(opts).await });
        answer(&mut mac, "好了").await;
        assert_eq!(run.await.unwrap(), 0);
        let mut peek = Client::connect_chat("127.0.0.1", port, "peek", "")
            .await
            .unwrap();
        let ok = tokio::time::timeout(Duration::from_secs(2), peek.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let ServerMsg::Ok { peers, room, .. } = ok else {
            panic!("{ok:?}");
        };
        assert!(peers.iter().any(|p| p == "mac"));
        assert!(!peers
            .iter()
            .any(|p| { p == "Grok Bot" || p == "send" || p == "rumi-bot" || p.starts_with('~') }));
        assert!(room.iter().any(|h| matches!(
            h,
            Hist::Sys { text, .. } if text == "从 Grok Bot 收到：通知"
        )));
        assert!(!room.iter().any(|h| matches!(
            h,
            Hist::Sys { text, .. } if text.contains("离开") || text.contains("rumi-bot") || text.contains("send 进入")
        )));
        hub.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn missing_runner_fails_without_a_room_line() {
        if !crate::test_util::isolated(
            "client::send::tests::missing_runner_fails_without_a_room_line",
        ) {
            return;
        }
        let (hub, port, dir) = boot().await;
        let _mac = join_agent(port, "mac").await;
        let mut opts = opts(port, &dir, "没人");
        opts.runner = Some("ghost".into());
        assert_eq!(execute(opts).await, 1);
        let room = room(port).await;
        assert!(!room.iter().any(|h| matches!(
            h,
            Hist::Msg { text, .. } | Hist::Sys { text, .. } if text.contains("没人")
        )));
        hub.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn wait_timeout_is_exit_two() {
        if !crate::test_util::isolated("client::send::tests::wait_timeout_is_exit_two") {
            return;
        }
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
        if !crate::test_util::isolated(
            "client::send::tests::no_wait_returns_after_the_say_is_in_the_room",
        ) {
            return;
        }
        let (hub, port, dir) = boot().await;
        let mut mac = join_agent(port, "mac").await;
        let mut opts = opts(port, &dir, "先走");
        opts.no_wait = true;
        assert_eq!(execute(opts).await, 0);
        let job = until_job(&mut mac).await;
        assert!(
            matches!(job, ServerMsg::Job { text, asker, .. } if text == "先走" && asker == "Grok Bot")
        );
        let room = room(port).await;
        assert!(room.iter().any(|h| matches!(
            h,
            Hist::Sys { text, .. } if text == "从 Grok Bot 收到：先走"
        )));
        assert!(!room.iter().any(|h| matches!(
            h,
            Hist::Sys { text, .. } if text.contains("离开") || text.contains("rumi-bot")
        )));
        hub.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn dm_is_a_normal_ask_and_is_stored() {
        if !crate::test_util::isolated("client::send::tests::dm_is_a_normal_ask_and_is_stored") {
            return;
        }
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
        assert_eq!(asker, "Grok Bot");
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
        drop(mac);
        let mut back = Client::connect_chat("127.0.0.1", port, "mac", "")
            .await
            .unwrap();
        let ok = tokio::time::timeout(Duration::from_secs(2), back.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let ServerMsg::Ok {
            dm, room, peers, ..
        } = ok
        else {
            panic!("{ok:?}");
        };
        assert!(!peers.iter().any(|p| p == "Grok Bot" || p == "rumi-bot"));
        assert!(dm.iter().any(|h| matches!(
            h,
            Hist::Sys { text, .. } if text == "从 Grok Bot 收到：私信"
        )));
        assert!(dm.iter().any(|h| matches!(
            h,
            Hist::Prog { phase: Phase::Done, text, .. } if text == "私信好了"
        )));
        assert!(!room.iter().any(|h| matches!(
            h,
            Hist::Msg { text, .. } if text == "私信"
        )));
        hub.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
