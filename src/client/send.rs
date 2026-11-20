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
