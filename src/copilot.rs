use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot, watch};
use unicode_width::UnicodeWidthChar;

use crate::protocol::{validate_images, Image, Line, Scope, STOPPED};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ev {
    /// Live indicator. The room shows this on the spinner, not as a chat line.
    #[allow(dead_code)]
    Status(String),
    Delta(String),
    Replace(String),
    /// 已确认还会继续工作的公开说明；不是草稿、推理或工具日志。
    Milestone(String),
    /// 固定词表的公开工具状态；不携带参数、输出或推理。
    Activity(String),
    /// Hidden run log. Never a chat line, never sent to the room.
    Trace(String),
}

#[derive(Debug, Default)]
pub struct Acc {
    streamed: String,
    answer: String,
    plain: String,
    status: String,
    pending_note: Option<String>,
    err: Option<String>,
    /// 这一轮有工具被权限名单拒绝。有字时任务以这句中文失败。
    denied: Option<String>,
    saw_json: bool,
    tools: HashMap<String, ToolRun>,
    saw_tools: bool,
    changes: Vec<String>,
    checks: Vec<String>,
    report_root: Option<PathBuf>,
}

#[derive(Debug)]
struct ToolRun {
    label: &'static str,
    keyword: Option<String>,
    path: Option<String>,
    check: Option<&'static str>,
}

pub struct Opts {
    pub bin: PathBuf,
    pub cwd: PathBuf,
    pub prompt: String,
    pub images: Vec<Image>,
    /// Turn log stand-in for `prompt`. Set when the prompt carries a role file
    /// so the archive keeps the path and not the file body.
    pub prompt_log: Option<String>,
    pub kind: &'static str,
    pub rec: Option<std::sync::Arc<crate::archive::Rec>>,
}

/// One warm `copilot --headless --stdio`. Chat and full stay on separate processes.
/// `--no-remote` was removed; passing it exits the process and closes stdout.
pub fn server_args(full: bool) -> Vec<String> {
    let args = vec![
        "--headless".into(),
        "--stdio".into(),
        "--no-auto-update".into(),
        "--log-level".into(),
        "none".into(),
    ];
    let _ = full;
    args
}

pub fn prompt_for(
    agent: &str,
    scope: Scope,
    asker: &str,
    text: &str,
    transcript: &[Line],
    allow_tools: bool,
    edit: bool,
) -> Result<String, String> {
    let identity = if edit {
        let mut id = crate::prompt::section_from(agent, "EDIT")?;
        id.push_str(&crate::intent::brief(agent)?);
        id
    } else if allow_tools {
        crate::prompt::section_from(agent, "ROOM_TOOLS")?
    } else {
        crate::prompt::section_from(agent, "ROOM_ONLY")?
    };
    let mut identity = identity
        + &crate::prompt::section_from(agent, "CONTEXT")?
        + &crate::prompt::loop_contract(agent)
        + crate::prompt::PROGRESS_CONTRACT;
    if allow_tools || edit {
        identity.push_str(crate::prompt::EXECUTION_CONTRACT);
    }
    let channel = if scope == Scope::Room {
        crate::prompt::CHAN_ROOM
    } else {
        crate::prompt::CHAN_DM
    };
    let extra = if edit {
        crate::ledger::hint(text)
    } else {
        String::new()
    };
    let recent = recent_lines(transcript);
    Ok(crate::prompt::assemble(
        &identity, channel, &recent, &extra, asker, text,
    ))
}

fn recent_lines(transcript: &[Line]) -> Vec<(&str, &str)> {
    transcript
        .iter()
        .map(|line| (line.from.as_str(), line.text.as_str()))
        .collect()
}

pub fn steer_prompt(
    agent: &str,
    asker: &str,
    text: &str,
    prior: &str,
    log: &str,
) -> Result<String, String> {
    let mut s = crate::prompt::steer(agent, asker, prior)?;
    s.push_str(&crate::prompt::section_from(agent, "CONTEXT")?);
    let log = log.trim();
    if !log.is_empty() {
        s.push_str("前一段运行日志：\n");
        s.push_str(log);
        s.push('\n');
    }
    s.push_str("原话：");
    s.push_str(text);
    s.push('\n');
    Ok(s)
}

pub fn feed(acc: &mut Acc, line: &str, out: &mut Vec<Ev>) {
    let line = line.trim();
    if line.is_empty() {
        return;
    }
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        if !acc.saw_json {
            acc.plain.push_str(line);
            acc.plain.push('\n');
        }
        return;
    };
    acc.saw_json = true;
    let kind = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
    let data = v.get("data");
    match kind {
        "assistant.turn_start"
        | "model.call_start"
        | "model.turn_started"
        | "model.model_call_started" => {
            // 清掉草稿；公开里程碑等后续工具事件确认。
            acc.streamed.clear();
            if !acc.answer.is_empty() {
                out.push(Ev::Replace(String::new()));
            }
            // 调用刚发出，发送结束还要时间。这段留在发送，别算进思考。关键行为留着。
            if generic_status(&acc.status) {
                push_status(acc, out, "正在发送中");
            }
        }
        "assistant.intent" => {
            let intent = str_field(data, "intent");
            if let Some(line) = public_act(&intent) {
                push_status(acc, out, &line);
                out.push(Ev::Trace(line));
            }
        }
        "assistant.reasoning_delta" => {
            if acc.streamed.is_empty() && generic_status(&acc.status) {
                push_status(acc, out, "正在思考中");
            }
        }
        "assistant.reasoning" => {
            if acc.streamed.is_empty() && generic_status(&acc.status) {
                push_status(acc, out, "正在思考中");
            }
        }
        "tool.execution_start" => {
            flush_note(acc, out);
            if !acc.answer.is_empty() || !acc.streamed.is_empty() {
                out.push(Ev::Replace(String::new()));
            }
            let run = tool_run(data);
            let status = match &run.keyword {
                Some(keyword) => format!("{} · {keyword}", run.label),
                None => tool_step(data).to_string(),
            };
            push_status(acc, out, status);
            out.push(Ev::Trace(tool_trace(data)));
            out.push(Ev::Activity(format!("{}中", run.label)));
            acc.saw_tools = true;
            let id = str_field(data, "toolCallId");
            if !id.is_empty() {
                acc.tools.insert(id, run);
            }
        }
        "tool.execution_progress" => {
            // progressMessage 可以是命令输出，不公开其正文。
        }
        "tool.execution_complete" => {
            if let Some(run) = acc.tools.remove(&str_field(data, "toolCallId")) {
                let success = data.and_then(|d| d.get("success")).and_then(Value::as_bool);
                let exit = data
                    .and_then(|d| d.get("shellExecution"))
                    .and_then(|s| s.get("exitCode"))
                    .and_then(Value::as_i64);
                let state = match (success, exit) {
                    (_, Some(code)) if code != 0 => "失败",
                    (Some(true), _) => "完成",
                    (Some(false), _) => "失败",
                    (None, _) => "结束（结果未报告）",
                };
                out.push(Ev::Activity(format!("{}{state}", run.label)));
                if acc.tools.is_empty() {
                    let suffix = run
                        .keyword
                        .as_ref()
                        .map(|keyword| format!(" · {keyword}"))
                        .unwrap_or_default();
                    push_status(acc, out, format!("{}{state}{suffix}", run.label));
                }
                if success == Some(true) {
                    let mut paths: Vec<_> = run.path.into_iter().collect();
                    if let Some(edits) = data
                        .and_then(|d| d.get("fileEdits"))
                        .and_then(Value::as_array)
                    {
                        paths.extend(
                            edits
                                .iter()
                                .filter_map(|edit| edit.get("path").and_then(Value::as_str))
                                .filter_map(|path| report_path(acc.report_root.as_deref(), path))
                                .take(6),
                        );
                    }
                    for path in paths {
                        if !acc.changes.contains(&path) && acc.changes.len() < 6 {
                            acc.changes.push(path);
                        }
                    }
                }
                if let Some(check) = run.check {
                    let result = match (success, exit) {
                        (Some(true), Some(0)) => "退出 0",
                        (Some(false), _) => "失败",
                        (_, Some(code)) if code != 0 => "失败",
                        _ => "结果未确认",
                    };
                    let line = format!("{check}：{result}");
                    if !acc.checks.contains(&line) && acc.checks.len() < 6 {
                        acc.checks.push(line);
                    }
                }
            }
            if generic_status(&acc.status) {
                push_status(acc, out, "正在整理结果中");
            }
        }
        "assistant.server_tool_progress" => {
            let phrase = match data.and_then(|d| d.get("status")).and_then(|x| x.as_str()) {
                Some("searching") => "正在搜索中",
                Some("completed") => "正在整理结果中",
                _ => "正在查资料中",
            };
            push_status(acc, out, phrase);
        }
        "permission.requested" | "permission.denied" => on_permission(acc, out, &v),
        "assistant.message_start" => leave_send(acc, out),
        "assistant.message_delta" => {
            if let Some(d) = data
                .and_then(|d| d.get("deltaContent"))
                .and_then(|x| x.as_str())
            {
                if !d.is_empty() {
                    leave_send(acc, out);
                    acc.streamed.push_str(d);
                    out.push(Ev::Delta(d.to_string()));
                }
            }
        }
        "assistant.message" => {
            if let Some(c) = data.and_then(|d| d.get("content")).and_then(|x| x.as_str()) {
                if !c.is_empty() {
                    leave_send(acc, out);
                }
                let tools = has_tools(data);
                if !c.trim().is_empty() {
                    acc.pending_note = Some(c.to_string());
                }
                if tools {
                    flush_note(acc, out);
                    // 带工具的正文不作为终稿流式扇出。
                    if !c.is_empty() {
                        acc.answer = c.to_string();
                        out.push(Ev::Replace(String::new()));
                        acc.streamed.clear();
                    }
                } else if !c.is_empty() {
                    if c != acc.streamed {
                        acc.streamed = c.to_string();
                        out.push(Ev::Replace(c.to_string()));
                    }
                    acc.answer = c.to_string();
                }
            }
        }
        // 不把历史会话总结写进房间。回话仍是模型自己的输出。
        "session.compaction_start" | "session.compaction_complete" => {
            push_status(acc, out, "正在整理旧对话中");
        }
        "session.error" => {
            let msg = data
                .and_then(|d| d.get("message"))
                .and_then(|x| x.as_str())
                .unwrap_or("copilot 出错");
            acc.err = Some(msg.to_string());
        }
        "result" => {
            if let Some(code) = v.get("exitCode").and_then(|x| x.as_i64()) {
                if code != 0 && acc.err.is_none() {
                    acc.err = Some(format!("copilot 退出 {code}"));
                }
            }
        }
        _ => {}
    }
}

fn flush_note(acc: &mut Acc, out: &mut Vec<Ev>) {
    if let Some(text) = acc.pending_note.take() {
        let text = crate::job_loop::public_text(&text)
            .lines()
            .map(one_line)
            .filter(|line| !line.is_empty())
            .enumerate()
            .filter(|(index, line)| *index == 0 || line.starts_with("接下来："))
            .map(|(_, line)| line)
            .take(4)
            .collect::<Vec<_>>()
            .join("\n");
        if !text.is_empty() && !secretish(&text) {
            out.push(Ev::Milestone(text));
        }
    }
}

fn tool_run(data: Option<&Value>) -> ToolRun {
    let name = tool_name(data).to_ascii_lowercase();
    let name = name.rsplit(['/', '.']).next().unwrap_or(&name);
    let command = arg_str(data, "command").unwrap_or_default();
    let check = if matches!(name, "bash" | "shell" | "powershell") {
        check_command(&command)
    } else {
        None
    };
    let label = match name {
        "sql" if arg_str(data, "query").is_some_and(|s| s.contains("todos")) => "待办同步",
        "sql" => "数据操作",
        "task" | "agent" => "子代理派发",
        "read_agent" | "list_agents" => "子代理状态核对",
        "write_agent" => "子代理协调",
        _ if name.contains("network") => "网络取证",
        _ if name.contains("computer-use") => "界面检查",
        _ if name.contains("browser")
            || name.contains("playwright")
            || (matches!(name, "bash" | "shell")
                && command.contains("osascript")
                && command.contains("Google Chrome")
                && command.contains("javascript")) =>
        {
            "浏览器检查"
        }
        _ if check.is_some() => "检查/测试",
        _ => match tool_step(data) {
            "正在读文件中" => "读取文件",
            "正在搜索中" => "检索",
            "正在改文件中" => "修改文件",
            "正在跑命令中" => "执行命令",
            "正在查资料中" => "查询资料",
            _ => "工具执行",
        },
    };
    let path = if tool_step(data) == "正在改文件中" {
        ["path", "file", "filePath"]
            .iter()
            .find_map(|key| arg_str(data, key))
            .filter(|s| safe_report_path(s))
    } else {
        None
    };
    let keyword = tool_keyword(data, name, &command);
    ToolRun {
        label,
        keyword,
        path,
        check,
    }
}

fn check_command(command: &str) -> Option<&'static str> {
    let mut command = command.trim();
    if let Some((directory, rest)) = command.strip_prefix("cd ").and_then(|s| s.split_once("&&")) {
        let directory = directory.trim();
        if !directory.is_empty()
            && directory
                .chars()
                .all(|c| c.is_alphanumeric() || "/._-~".contains(c))
        {
            command = rest.trim_start();
        }
    }
    let starts = |prefix: &str| {
        command == prefix
            || command
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with(' ') || rest.starts_with("&&"))
    };
    if ["cargo check", "cargo test"].iter().any(|c| starts(c)) {
        Some("Cargo 检查/测试命令")
    } else if starts("node --check") {
        Some("Node 语法检查命令")
    } else if [
        "npm test",
        "npm run test",
        "npm run typecheck",
        "npm run lint",
        "npm run check",
    ]
    .iter()
    .any(|c| starts(c))
    {
        Some("npm 检查/测试命令")
    } else {
        None
    }
}

fn tool_keyword(data: Option<&Value>, name: &str, command: &str) -> Option<String> {
    for key in ["path", "file", "filePath"] {
        if let Some(path) = arg_str(data, key) {
            return Path::new(&path)
                .file_name()
                .and_then(|s| s.to_str())
                .filter(|s| safe_report_path(s))
                .map(str::to_string);
        }
    }
    for key in ["pattern", "glob"] {
        if let Some(pattern) = arg_str(data, key) {
            return safe_keyword(&pattern);
        }
    }
    if matches!(name, "bash" | "shell" | "powershell") {
        let mut words = command.split_whitespace();
        let executable = words.next().unwrap_or("");
        let sub = words.next().unwrap_or("");
        if matches!(
            executable,
            "cargo" | "npm" | "pnpm" | "yarn" | "git" | "node"
        ) && matches!(
            sub,
            "test"
                | "check"
                | "build"
                | "fmt"
                | "run"
                | "lint"
                | "typecheck"
                | "status"
                | "diff"
                | "log"
                | "--check"
                | "--test"
        ) {
            return Some(format!("{executable} {sub}"));
        }
        return (executable == "osascript" && command.contains("Google Chrome"))
            .then(|| "Chrome".to_string());
    }
    name.contains(['_', '-'])
        .then(|| name.rsplit('-').next().unwrap_or(name))
        .and_then(safe_keyword)
}

fn safe_keyword(text: &str) -> Option<String> {
    (!text.is_empty()
        && text.chars().count() <= 48
        && text
            .chars()
            .all(|c| c.is_alphanumeric() || "._-/*|".contains(c))
        && !secretish(text))
    .then(|| text.to_string())
}

fn safe_report_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 96
        && !Path::new(path).is_absolute()
        && !path
            .split('/')
            .any(|p| p == ".." || (p.starts_with('.') && p != ".github"))
        && path
            .chars()
            .all(|c| c.is_alphanumeric() || "/._-".contains(c))
        && !secretish(path)
}

fn report_path(root: Option<&Path>, path: &str) -> Option<String> {
    let path = Path::new(path);
    let relative = if path.is_absolute() {
        path.strip_prefix(root?).ok()?
    } else {
        path
    };
    let relative = relative.to_str()?;
    safe_report_path(relative).then(|| relative.to_string())
}

fn with_changes(acc: &Acc, text: String, review: bool) -> String {
    if !acc.saw_tools
        || (review
            && crate::job_loop::public_text(&text).trim().is_empty()
            && acc.changes.is_empty()
            && acc.checks.is_empty())
    {
        return text;
    }
    let paths = if acc.changes.is_empty() {
        "未记录成功文件写入".into()
    } else {
        acc.changes.join("、")
    };
    let checks = if acc.checks.is_empty() {
        "未记录检查/测试命令".into()
    } else {
        acc.checks.join("、")
    };
    let summary = format!("Changes：{paths}；验证：{checks}");
    // 闭环控制行必须仍是最后一行。
    if let Some(i) = text
        .rfind("\nRUMI_LOOP ")
        .map(|i| i + 1)
        .or_else(|| text.starts_with("RUMI_LOOP ").then_some(0))
    {
        format!("{}\n{summary}\n{}", text[..i].trim_end(), &text[i..])
    } else {
        format!("{}\n{summary}", text.trim_end())
    }
}

fn leave_send(acc: &mut Acc, out: &mut Vec<Ev>) {
    if send_phase(&acc.status) {
        push_status(acc, out, "正在接收中");
    }
}

fn send_phase(t: &str) -> bool {
    matches!(t.trim(), "" | "正在发送中" | "正在接通中")
}

fn push_status(acc: &mut Acc, out: &mut Vec<Ev>, status: impl AsRef<str>) {
    let status = status.as_ref();
    if status.is_empty() || acc.status == status {
        return;
    }
    acc.status = status.to_string();
    out.push(Ev::Status(acc.status.clone()));
}

fn on_permission(acc: &mut Acc, out: &mut Vec<Ev>, event: &Value) {
    on_permission_with(acc, out, &crate::perm::load(crate::data_dir()), event);
}

fn on_permission_with(
    acc: &mut Acc,
    out: &mut Vec<Ev>,
    policy: &crate::perm::Policy,
    event: &Value,
) {
    let carried = if event.get("type").and_then(|t| t.as_str()) == Some("permission.denied") {
        event
            .get("data")
            .and_then(|d| d.get("message"))
            .and_then(|m| m.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    } else {
        None
    };
    let message = carried.or_else(|| crate::perm::reply(policy, event).denial);
    if let Some(message) = message {
        acc.denied = Some(message.clone());
        push_status(acc, out, &message);
        out.push(Ev::Trace(format!(
            "{message}（{}）",
            crate::perm::describe(policy)
        )));
        crate::log_err_here(&message);
        return;
    }
    push_status(acc, out, "正在授权中");
}

fn has_tools(data: Option<&Value>) -> bool {
    data.and_then(|d| d.get("toolRequests"))
        .and_then(|v| v.as_array())
        .is_some_and(|a| !a.is_empty())
}

pub fn one_line(text: &str) -> String {
    let raw = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let raw = raw.trim_start_matches('#').trim();
    let mut out = String::new();
    for (n, ch) in raw.chars().enumerate() {
        if n == 72 {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

/// Path or command. Run log only; public status exposes sanitized keywords.
fn tool_trace(data: Option<&Value>) -> String {
    let step = tool_step(data);
    let target = arg_target(data);
    let shown = if !target.is_empty() {
        target
    } else {
        one_line(&str_field(data, "toolTitle"))
    };
    if shown.is_empty() {
        step.to_string()
    } else {
        one_line(&format!("{step} {shown}"))
    }
}

fn arg_target(data: Option<&Value>) -> String {
    let args = data
        .and_then(|d| d.get("arguments"))
        .or_else(|| data.and_then(|d| d.get("input")));
    let Some(args) = args else {
        return String::new();
    };
    if let Some(s) = args.as_str() {
        return one_line(s);
    }
    for key in [
        "path", "file", "filePath", "command", "cmd", "query", "pattern", "url",
    ] {
        if let Some(s) = args.get(key).and_then(|v| v.as_str()) {
            if !s.is_empty() {
                return one_line(s);
            }
        }
    }
    String::new()
}

fn tool_step(data: Option<&Value>) -> &'static str {
    let primary = str_field(data, "toolName");
    let step = step_for_tool(&primary);
    if step != "正在调用工具中" {
        return step;
    }
    let mcp = str_field(data, "mcpToolName");
    if mcp.is_empty() {
        step
    } else {
        step_for_tool(&mcp)
    }
}

fn str_field(data: Option<&Value>, key: &str) -> String {
    data.and_then(|d| d.get(key))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string()
}

fn step_for_tool(name: &str) -> &'static str {
    let n = name.to_ascii_lowercase();
    let n = n.rsplit(['/', '.']).next().unwrap_or(&n);
    match n {
        "view" | "read" | "read_file" | "cat" | "open" => "正在读文件中",
        "grep" | "glob" | "search" | "rg" | "find" | "list_dir" | "ls" => "正在搜索中",
        "bash" | "shell" | "powershell" | "run" | "exec" => "正在跑命令中",
        "edit" | "str_replace" | "apply_patch" | "write" | "create" | "patch" => "正在改文件中",
        "web_search" | "web_fetch" | "fetch" | "search_web" => "正在查资料中",
        "task" | "agent" => "正在派任务中",
        _ if n.contains("search") || n.contains("grep") || n.contains("glob") => "正在搜索中",
        _ if n.contains("read") || n.contains("view") => "正在读文件中",
        _ if n.contains("bash") || n.contains("shell") || n.contains("command") => "正在跑命令中",
        _ if n.contains("edit")
            || n.contains("write")
            || n.contains("patch")
            || n.contains("create") =>
        {
            "正在改文件中"
        }
        _ if n.contains("web") || n.contains("fetch") => "正在查资料中",
        _ => "正在调用工具中",
    }
}

const ACT_W: usize = 32;

fn tool_name(data: Option<&Value>) -> String {
    let primary = str_field(data, "toolName");
    if step_for_tool(&primary) != "正在调用工具中" {
        return primary;
    }
    let mcp = str_field(data, "mcpToolName");
    if mcp.is_empty() {
        primary
    } else {
        mcp
    }
}

fn arg_str(data: Option<&Value>, key: &str) -> Option<String> {
    let args = data
        .and_then(|d| d.get("arguments"))
        .or_else(|| data.and_then(|d| d.get("input")))?;
    let s = args.get(key).and_then(|v| v.as_str())?;
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

fn public_act(text: &str) -> Option<String> {
    let s = one_line(text);
    if s.is_empty() || secretish(&s) {
        return None;
    }
    let s = clip_width(&s, ACT_W);
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

fn clip_width(s: &str, max: usize) -> String {
    let mut out = String::new();
    let mut w = 0usize;
    for ch in s.chars() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if w + cw > max {
            if !out.is_empty() {
                out.push('…');
            }
            break;
        }
        out.push(ch);
        w += cw;
    }
    out
}

fn secretish(s: &str) -> bool {
    let l = s.to_ascii_lowercase();
    l.contains("sk-")
        || l.contains("ghp_")
        || l.contains("github_pat_")
        || l.contains("xoxb-")
        || l.contains("xoxp-")
        || l.contains("akia")
        || l.contains("begin rsa")
        || l.contains("begin open")
        || l.contains("bearer ")
        || l.contains("api_key=")
        || l.contains("apikey=")
        || l.contains("token=")
        || l.contains("password=")
        || l.contains("secret=")
}

fn generic_status(t: &str) -> bool {
    let t = t.trim();
    t.is_empty()
        || (t.starts_with("正在")
            && t.ends_with('中')
            && !t.contains(' ')
            && t.chars().count() <= 12)
}

pub fn finish(acc: &Acc) -> Result<String, String> {
    if let Some(msg) = &acc.denied {
        if !msg.is_empty() {
            return Err(msg.clone());
        }
    }
    if !acc.answer.is_empty() {
        return Ok(acc.answer.clone());
    }
    if !acc.streamed.is_empty() {
        return Ok(acc.streamed.clone());
    }
    let plain = acc.plain.trim();
    if !plain.is_empty() {
        return Ok(plain.to_string());
    }
    Err(acc.err.clone().unwrap_or_else(|| "没有回复".into()))
}

pub async fn warm(bin: PathBuf, full: bool) -> Result<(), String> {
    engine_for(&bin, full).await.map(|_| ())
}

pub async fn run(
    opts: Opts,
    tx: mpsc::Sender<Ev>,
    mut cancel: watch::Receiver<bool>,
) -> Result<String, String> {
    if *cancel.borrow() {
        return Err(STOPPED.into());
    }
    let _ = tx.send(Ev::Status("正在接通中".into())).await;
    let engine = engine_for(&opts.bin, true).await?;
    let _slot = engine.ask.lock().await;
    engine.turn(&opts, &tx, &mut cancel).await
}

/// Second rumi turn. Does not take the main engine's ask lock.
pub async fn run_side(
    opts: Opts,
    tx: mpsc::Sender<Ev>,
    mut cancel: watch::Receiver<bool>,
) -> Result<String, String> {
    if *cancel.borrow() {
        return Err(STOPPED.into());
    }
    let _ = tx.send(Ev::Status("正在接通中".into())).await;
    let engine = engine_for_key(&side_key(&opts.bin), &opts.bin, true, None).await?;
    let _slot = engine.ask.lock().await;
    engine.turn(&opts, &tx, &mut cancel).await
}

pub(crate) async fn compact(bin: PathBuf, cwd: PathBuf, prompt: String) -> Result<String, String> {
    let opts = Opts {
        bin,
        cwd,
        prompt,
        images: Vec::new(),
        prompt_log: None,
        kind: "compact",
        rec: None,
    };
    let (tx, mut rx) = mpsc::channel(32);
    let (_cancel, mut cancelled) = watch::channel(false);
    let run = async {
        let key = format!("compact\0{}", opts.bin.display());
        let engine = engine_for_key(&key, &opts.bin, false, None).await?;
        let _slot = engine.ask.lock().await;
        engine.turn(&opts, &tx, &mut cancelled).await
    };
    let drain = async { while rx.recv().await.is_some() {} };
    tokio::select! {
        result = run => result,
        _ = drain => Err("压缩事件流中断".into()),
    }
}

fn side_key(bin: &Path) -> String {
    format!("side\0{}", bin.display())
}

/// One copilot process per mounted agent. Does not share the chat engine.
pub async fn run_voice(
    voice: &str,
    opts: Opts,
    tx: mpsc::Sender<Ev>,
    mut cancel: watch::Receiver<bool>,
) -> Result<String, String> {
    if *cancel.borrow() {
        return Err(STOPPED.into());
    }
    let _ = tx.send(Ev::Status("正在接通中".into())).await;
    let engine = engine_for_key(
        &voice_key(voice, &opts.bin, &opts.cwd),
        &opts.bin,
        true,
        Some(&opts.cwd),
    )
    .await?;
    let _slot = engine.ask.lock().await;
    engine.turn(&opts, &tx, &mut cancel).await
}

pub async fn warm_voice(voice: &str, bin: PathBuf, cwd: &Path) -> Result<(), String> {
    engine_for_key(&voice_key(voice, &bin, cwd), &bin, true, Some(cwd))
        .await
        .map(|_| ())
}

pub fn drop_voice(voice: &str) {
    let prefix = format!("voice\0{voice}\0");
    let doomed: Vec<Arc<Engine>> = {
        let mut pool = pool().lock().unwrap();
        let keys: Vec<String> = pool
            .keys()
            .filter(|k| k.starts_with(&prefix))
            .cloned()
            .collect();
        keys.into_iter().filter_map(|k| pool.remove(&k)).collect()
    };
    for engine in doomed {
        engine.kill();
    }
}

fn voice_key(voice: &str, bin: &Path, cwd: &Path) -> String {
    format!("voice\0{voice}\0{}\0{}", bin.display(), cwd.display())
}

fn pool() -> &'static Mutex<HashMap<String, Arc<Engine>>> {
    static POOL: OnceLock<Mutex<HashMap<String, Arc<Engine>>>> = OnceLock::new();
    POOL.get_or_init(|| Mutex::new(HashMap::new()))
}

fn key_lock(key: &str) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    let locks = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = locks.lock().unwrap();
    map.entry(key.to_string())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

fn bin_key(bin: &Path, full: bool) -> String {
    format!("{}\0{}", bin.display(), if full { "full" } else { "chat" })
}

fn voice_name(key: &str) -> Option<String> {
    let mut parts = key.split('\0');
    if parts.next() != Some("voice") {
        return None;
    }
    let name = parts.next()?;
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

fn next_epoch() -> u64 {
    static EPOCH: AtomicU64 = AtomicU64::new(1);
    EPOCH.fetch_add(1, Ordering::SeqCst)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoicePulse {
    pub name: String,
    pub ready: bool,
    pub seq: u64,
}

fn pulse_tx() -> &'static watch::Sender<VoicePulse> {
    static TX: OnceLock<watch::Sender<VoicePulse>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, _rx) = watch::channel(VoicePulse {
            name: String::new(),
            ready: false,
            seq: 0,
        });
        tx
    })
}

pub fn subscribe_voices() -> watch::Receiver<VoicePulse> {
    pulse_tx().subscribe()
}

#[derive(Default)]
struct VoiceMark {
    epoch: u64,
    ready: bool,
    dead: bool,
}

fn voice_marks() -> &'static Mutex<HashMap<String, VoiceMark>> {
    static MARKS: OnceLock<Mutex<HashMap<String, VoiceMark>>> = OnceLock::new();
    MARKS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn publish_voice(name: &str, ready: bool, epoch: u64) {
    let seq = {
        let mut map = voice_marks().lock().unwrap();
        let slot = map.entry(name.to_string()).or_default();
        if epoch < slot.epoch || (epoch == slot.epoch && slot.dead && ready) {
            return;
        }
        if epoch > slot.epoch {
            let was = slot.ready;
            *slot = VoiceMark {
                epoch,
                ready: was,
                dead: false,
            };
        }
        if !ready {
            slot.dead = true;
        }
        if slot.ready == ready {
            return;
        }
        slot.ready = ready;
        static SEQ: AtomicU64 = AtomicU64::new(1);
        SEQ.fetch_add(1, Ordering::SeqCst)
    };
    let _ = pulse_tx().send(VoicePulse {
        name: name.to_string(),
        ready,
        seq,
    });
}

/// Process is up and has not exited. False when this name has no process.
pub fn voice_ready(name: &str) -> bool {
    let pool = pool().lock().unwrap();
    pool.iter()
        .any(|(key, engine)| voice_name(key).as_deref() == Some(name) && engine.healthy())
}

async fn engine_for(bin: &Path, full: bool) -> Result<Arc<Engine>, String> {
    engine_for_key(&bin_key(bin, full), bin, full, None).await
}

async fn engine_for_key(
    key: &str,
    bin: &Path,
    full: bool,
    cwd: Option<&Path>,
) -> Result<Arc<Engine>, String> {
    let voice = voice_name(key);
    let epoch = next_epoch();
    let gate = key_lock(key);
    let _g = gate.lock().await;
    if let Some(existing) = pool().lock().unwrap().get(key).cloned() {
        if existing.healthy() {
            return Ok(existing);
        }
        pool().lock().unwrap().remove(key);
        existing.kill();
    }
    let engine = match Engine::spawn(bin, full, voice.clone(), epoch, cwd).await {
        Ok(engine) => engine,
        Err(err) => {
            if let Some(name) = &voice {
                publish_voice(name, false, epoch);
            }
            return Err(err);
        }
    };
    let healthy = engine.healthy();
    pool()
        .lock()
        .unwrap()
        .insert(key.to_string(), engine.clone());
    if let Some(name) = voice {
        if healthy {
            publish_voice(&name, true, epoch);
        } else {
            pool().lock().unwrap().remove(key);
            engine.kill();
            return Err("copilot 已退出".into());
        }
    }
    Ok(engine)
}

#[cfg(test)]
fn stop_bin(bin: &Path) {
    for full in [false, true] {
        if let Some(engine) = pool().lock().unwrap().remove(&bin_key(bin, full)) {
            engine.kill();
        }
    }
}

struct Engine {
    pid: Option<u32>,
    child: Mutex<Option<Child>>,
    rpc: Arc<Rpc>,
    ask: tokio::sync::Mutex<()>,
    stderr: Arc<Mutex<String>>,
    voice: Option<String>,
    epoch: u64,
    exited: AtomicBool,
}

struct Rpc {
    stdin: tokio::sync::Mutex<ChildStdin>,
    next_id: AtomicU64,
    pending: Mutex<HashMap<i64, oneshot::Sender<Result<Value, String>>>>,
    events: Mutex<HashMap<String, mpsc::UnboundedSender<Value>>>,
    dead: AtomicBool,
    cause: Mutex<String>,
}

struct Unlisten<'a> {
    rpc: &'a Rpc,
    sid: String,
}

impl Drop for Unlisten<'_> {
    fn drop(&mut self) {
        self.rpc.events.lock().unwrap().remove(&self.sid);
    }
}

fn fallback_token() -> Option<String> {
    for k in ["COPILOT_GITHUB_TOKEN", "GH_TOKEN", "GITHUB_TOKEN"] {
        if std::env::var_os(k).is_some_and(|v| !v.is_empty()) {
            return None;
        }
    }
    let dir = crate::data_dir()?;
    let t = std::fs::read_to_string(dir.join("copilot.token")).ok()?;
    let t = t.trim();
    (!t.is_empty()).then(|| t.to_string())
}

impl Engine {
    async fn spawn(
        bin: &Path,
        full: bool,
        voice: Option<String>,
        epoch: u64,
        cwd: Option<&Path>,
    ) -> Result<Arc<Engine>, String> {
        let mut cmd = Command::new(bin);
        cmd.args(server_args(full))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        // SSH 等拿不到钥匙串的会话里，copilot 读不到登录态。没设令牌变量时，
        // 用数据目录里的 copilot.token（权限 600，只读不写日志）补上。
        if let Some(tok) = fallback_token() {
            cmd.env("COPILOT_GITHUB_TOKEN", tok);
        }
        #[cfg(unix)]
        {
            cmd.process_group(0);
        }
        let mut child = cmd.spawn().map_err(|e| format!("拉不起 copilot: {e}"))?;
        let pid = child.id();
        let stdout = child.stdout.take().ok_or("copilot 没有 stdout")?;
        let stderr = child.stderr.take().ok_or("copilot 没有 stderr")?;
        let stdin = child.stdin.take().ok_or("copilot 没有 stdin")?;
        let stderr_buf = Arc::new(Mutex::new(String::new()));
        let tail = stderr_buf.clone();
        tokio::spawn(async move { tail_stderr(stderr, tail).await });
        let rpc = Arc::new(Rpc {
            stdin: tokio::sync::Mutex::new(stdin),
            next_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            events: Mutex::new(HashMap::new()),
            dead: AtomicBool::new(false),
            cause: Mutex::new(String::new()),
        });
        let engine = Arc::new(Engine {
            pid,
            child: Mutex::new(Some(child)),
            rpc: rpc.clone(),
            ask: tokio::sync::Mutex::new(()),
            stderr: stderr_buf,
            voice,
            epoch,
            exited: AtomicBool::new(false),
        });
        let reader = rpc.clone();
        let watcher = engine.clone();
        tokio::spawn(async move {
            if let Err(e) = reader.clone().pump(stdout).await {
                let err = watcher.annotate(e.clone());
                crate::log_err_here(&format!("copilot: {err}"));
                reader.fail_all(&e);
                watcher.kill();
            }
        });
        let monitor = engine.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(200)).await;
                if monitor.rpc.dead.load(Ordering::SeqCst) {
                    break;
                }
                if monitor.exited() {
                    monitor.kill();
                    break;
                }
            }
        });
        match tokio::time::timeout(
            Duration::from_secs(20),
            rpc.call("ping", json!({"message": "rumi"})),
        )
        .await
        {
            Ok(Ok(_)) => Ok(engine),
            Ok(Err(e)) => {
                let err = engine.annotate(e);
                engine.kill();
                Err(err)
            }
            Err(_) => {
                let err = engine.annotate("copilot 启动超时".into());
                engine.kill();
                Err(err)
            }
        }
    }

    fn annotate(&self, err: String) -> String {
        let extra = self.stderr.lock().unwrap().trim().to_string();
        if extra.is_empty() {
            err
        } else {
            format!("{err}: {extra}")
        }
    }

    fn note_down(&self) {
        let Some(name) = &self.voice else {
            return;
        };
        publish_voice(name, false, self.epoch);
    }

    fn healthy(&self) -> bool {
        if self.rpc.dead.load(Ordering::SeqCst) || self.exited.load(Ordering::SeqCst) {
            return false;
        }
        !self.exited()
    }

    fn exited(&self) -> bool {
        if self.exited.load(Ordering::SeqCst) {
            return true;
        }
        let Ok(mut slot) = self.child.try_lock() else {
            return false;
        };
        let gone = match slot.as_mut() {
            Some(child) => child.try_wait().ok().flatten().is_some(),
            None => true,
        };
        if gone {
            self.exited.store(true, Ordering::SeqCst);
        }
        gone
    }

    fn kill(&self) {
        self.rpc.fail_all("copilot 已退出");
        self.note_down();
        kill_pid(self.pid);
        if let Ok(mut child) = self.child.lock() {
            if let Some(child) = child.as_mut() {
                let _ = child.start_kill();
            }
        }
    }

    async fn turn(
        &self,
        opts: &Opts,
        tx: &mpsc::Sender<Ev>,
        cancel: &mut watch::Receiver<bool>,
    ) -> Result<String, String> {
        validate_images(&opts.images)?;
        let sid = session_id();
        let mut events = self.rpc.listen(&sid);
        let _unlisten = Unlisten {
            rpc: &self.rpc,
            sid: sid.clone(),
        };
        self.rpc
            .call(
                "session.create",
                create_params(&sid, &opts.cwd, opts.kind != "compact"),
            )
            .await
            .map_err(|e| self.annotate(e))?;
        if *cancel.borrow() {
            let _ = self
                .rpc
                .call("session.abort", json!({"sessionId": sid}))
                .await;
            return Err(STOPPED.into());
        }
        let _ = tx.send(Ev::Status("正在发送中".into())).await;
        if let Some(rec) = &opts.rec {
            let shown = opts.prompt_log.as_deref().unwrap_or(opts.prompt.as_str());
            rec.section(&format!("prompt {}", opts.kind), shown);
        }
        if let Err(e) = self.rpc.call("session.send", send_params(&sid, opts)).await {
            let e = self.annotate(e);
            if let Some(rec) = &opts.rec {
                rec.section("error", &e);
            }
            return Err(e);
        }
        let mut acc = Acc {
            status: "正在发送中".into(),
            report_root: Some(opts.cwd.clone()),
            ..Acc::default()
        };
        let result = loop {
            tokio::select! {
                biased;
                changed = cancel.changed() => {
                    if changed.is_err() || *cancel.borrow() {
                        let _ = self.rpc.call("session.abort", json!({"sessionId": sid})).await;
                        break Err(STOPPED.into());
                    }
                }
                ev = events.recv() => {
                    let Some(ev) = ev else {
                        break Err(self.annotate(self.rpc.cause()));
                    };
                    let kind = ev.get("type").and_then(|t| t.as_str()).unwrap_or("");
                    let line = serde_json::to_string(&ev).unwrap_or_default();
                    if let Some(rec) = &opts.rec {
                        rec.event(&line);
                    }
                    let mut out = Vec::new();
                    feed(&mut acc, &line, &mut out);
                    for item in out {
                        let _ = tx.send(item).await;
                    }
                    if let Some(msg) = acc.denied.clone() {
                        // 答复已经回给 copilot。这里停掉这一轮，把中文原因交给 runner，
                        // 不再等模型往下说，权限请求也不会把任务挂住。
                        if !self.rpc.dead.load(Ordering::SeqCst) {
                            let _ = tokio::time::timeout(
                                Duration::from_secs(2),
                                self.rpc
                                    .call("session.abort", json!({"sessionId": sid})),
                            )
                            .await;
                        }
                        break Err(msg);
                    }
                    if kind == "session.error" || kind == "session.idle" || kind == "assistant.idle" {
                        break finish(&acc);
                    }
                }
            }
        };
        let result = result
            .map(|s| with_changes(&acc, s, opts.kind == "review"))
            .map_err(|s| {
                if s == STOPPED {
                    s
                } else {
                    with_changes(&acc, s, false)
                }
            });
        if let Some(rec) = &opts.rec {
            match &result {
                Ok(s) => rec.section("result", s),
                Err(e) => rec.section("error", e),
            }
        }
        if !self.rpc.dead.load(Ordering::SeqCst) {
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                self.rpc.call("session.delete", json!({"sessionId": sid})),
            )
            .await;
        }
        result
    }
}

fn send_params(sid: &str, opts: &Opts) -> Value {
    let mut params = json!({"sessionId": sid, "prompt": opts.prompt});
    if !opts.images.is_empty() {
        params["attachments"] = Value::Array(
            opts.images
                .iter()
                .enumerate()
                .map(|(i, image)| {
                    json!({
                        "type": "blob",
                        "data": image.data,
                        "mimeType": image.mime_type,
                        "displayName": format!("clipboard-{}.png", i + 1),
                    })
                })
                .collect(),
        );
    }
    params
}

fn create_params(sid: &str, cwd: &Path, allow_tools: bool) -> Value {
    with_local_tools(sid, cwd, allow_tools, crate::tools::advertised())
}

#[cfg(test)]
fn create_params_with(
    sid: &str,
    cwd: &Path,
    allow_tools: bool,
    policy: &dyn crate::perm::PermissionPolicy,
) -> Value {
    with_local_tools(sid, cwd, allow_tools, crate::tools::advertised_for(policy))
}

fn with_local_tools(sid: &str, cwd: &Path, allow_tools: bool, tools: Value) -> Value {
    let mut params = json!({
        "sessionId": sid,
        "clientName": "rumi",
        "streaming": true,
        // 每次工具调用都来问。放行名单是数据目录里的 permissions.json。
        "requestPermission": true,
        "requestUserInput": false,
        "requestElicitation": false,
        "hooks": true,
        "workingDirectory": cwd.display().to_string(),
        "envValueMode": "direct",
        "infiniteSessions": {"enabled": false},
    });
    // 只广告当前策略放行的本地工具。批准开关仍是 requestPermission。
    if !allow_tools {
        params["availableTools"] = json!([]);
    } else if tools.as_array().is_some_and(|items| !items.is_empty()) {
        params["tools"] = tools;
    }
    params
}

impl Rpc {
    fn listen(&self, sid: &str) -> mpsc::UnboundedReceiver<Value> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.events.lock().unwrap().insert(sid.to_string(), tx);
        rx
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        if self.dead.load(Ordering::SeqCst) {
            return Err(self.cause());
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) as i64;
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        if let Err(e) = self.write(&msg).await {
            self.pending.lock().unwrap().remove(&id);
            self.fail_all(&e);
            return Err(e);
        }
        match rx.await {
            Ok(result) => result,
            Err(_) => Err("copilot 没有回应".into()),
        }
    }

    async fn write(&self, msg: &Value) -> Result<(), String> {
        let body = serde_json::to_vec(msg).map_err(|e| e.to_string())?;
        let mut frame = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
        frame.extend_from_slice(&body);
        let mut stdin = self.stdin.lock().await;
        stdin.write_all(&frame).await.map_err(|e| e.to_string())?;
        stdin.flush().await.map_err(|e| e.to_string())?;
        Ok(())
    }

    async fn pump(self: Arc<Self>, mut stdout: ChildStdout) -> Result<(), String> {
        let mut buf = Vec::new();
        loop {
            let msg = read_frame(&mut stdout, &mut buf).await?;
            self.dispatch(msg).await;
        }
    }

    async fn dispatch(self: &Arc<Self>, msg: Value) {
        if msg.get("method").is_none() {
            self.complete(msg);
            return;
        }
        let method = msg
            .get("method")
            .and_then(|m| m.as_str())
            .unwrap_or("")
            .to_string();
        if let Some(id) = msg.get("id").filter(|id| !id.is_null()) {
            let params = msg.get("params").cloned().unwrap_or(Value::Null);
            self.answer(id.clone(), &method, &params).await;
            return;
        }
        if method == "session.event" {
            self.on_event(msg.get("params").cloned().unwrap_or(Value::Null));
        }
    }

    fn complete(&self, msg: Value) {
        let Some(id) = msg.get("id").and_then(|id| id.as_i64()) else {
            return;
        };
        let Some(tx) = self.pending.lock().unwrap().remove(&id) else {
            return;
        };
        if let Some(err) = msg.get("error") {
            let text = err
                .get("message")
                .and_then(|m| m.as_str())
                .unwrap_or("copilot 出错");
            let _ = tx.send(Err(text.to_string()));
        } else {
            let _ = tx.send(Ok(msg.get("result").cloned().unwrap_or(Value::Null)));
        }
    }

    async fn answer(&self, id: Value, method: &str, params: &Value) {
        let msg = match method {
            "permission.request" => {
                json!({"jsonrpc": "2.0", "id": id, "result": self.permission_decision(params, true)})
            }
            // 协议 v2。v3 走 external_tool.requested，见 on_event。
            "tool.call" => {
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": crate::tools::tool_call_result(params),
                })
            }
            "hooks.invoke" | "systemMessage.transform" => {
                json!({"jsonrpc": "2.0", "id": id, "result": Value::Null})
            }
            _ => {
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "unsupported"}})
            }
        };
        let _ = self.write(&msg).await;
    }

    fn on_event(self: &Arc<Self>, params: Value) {
        let sid = params
            .get("sessionId")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string();
        let Some(ev) = params.get("event").cloned() else {
            return;
        };
        if ev.get("type").and_then(|t| t.as_str()) == Some("permission.requested") {
            if let Some(request_id) = ev.get("data").and_then(|d| d.get("requestId")).cloned() {
                let result = self.permission_decision(&ev, false);
                let sid = sid.clone();
                let rpc = Arc::clone(self);
                tokio::spawn(async move {
                    let _ = rpc
                        .call(
                            "session.permissions.handlePendingPermissionRequest",
                            json!({"sessionId": sid, "requestId": request_id, "result": result}),
                        )
                        .await;
                });
            }
        }
        if ev.get("type").and_then(|t| t.as_str()) == Some("external_tool.requested") {
            let requested = ev.clone();
            let rpc = Arc::clone(self);
            tokio::spawn(async move {
                if let Some(body) = crate::tools::handle_event(&requested) {
                    let _ = rpc.call("session.tools.handlePendingToolCall", body).await;
                }
            });
        }
        if let Some(tx) = self.events.lock().unwrap().get(&sid) {
            let _ = tx.send(ev);
        }
    }

    /// `surface` 为真时，拒绝会推进当前会话的事件流，让这一轮以中文原因结束。
    /// 事件路径自己会把 `permission.requested` 送进同一条流，这里不再发第二次。
    fn permission_decision(&self, params: &Value, surface: bool) -> Value {
        let reply = crate::perm::reply(&crate::perm::load(crate::data_dir()), params);
        if surface {
            if let Some(message) = &reply.denial {
                self.emit_denial(params, message);
            }
        }
        reply.result
    }

    fn emit_denial(&self, params: &Value, message: &str) {
        let ev = json!({
            "type": "permission.denied",
            "data": {"message": message}
        });
        let sid = params
            .get("sessionId")
            .and_then(|s| s.as_str())
            .filter(|s| !s.is_empty());
        let guard = self.events.lock().unwrap();
        if let Some(sid) = sid {
            if let Some(tx) = guard.get(sid) {
                let _ = tx.send(ev);
                return;
            }
        }
        for tx in guard.values() {
            let _ = tx.send(ev.clone());
        }
    }

    fn cause(&self) -> String {
        let c = self.cause.lock().unwrap().clone();
        if c.is_empty() {
            "copilot 连接断了".into()
        } else {
            c
        }
    }

    fn fail_all(&self, msg: &str) {
        if !self.dead.swap(true, Ordering::SeqCst) {
            *self.cause.lock().unwrap() = msg.to_string();
        }
        let pending = std::mem::take(&mut *self.pending.lock().unwrap());
        for (_, tx) in pending {
            let _ = tx.send(Err(self.cause()));
        }
        self.events.lock().unwrap().clear();
    }
}

async fn read_frame(r: &mut (impl AsyncRead + Unpin), buf: &mut Vec<u8>) -> Result<Value, String> {
    loop {
        if let Some(msg) = take_frame(buf)? {
            return Ok(msg);
        }
        let mut tmp = [0u8; 8192];
        let n = r.read(&mut tmp).await.map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("stdout 已关闭".into());
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > 8 * 1024 * 1024 {
            return Err("copilot 帧过大".into());
        }
    }
}

fn take_frame(buf: &mut Vec<u8>) -> Result<Option<Value>, String> {
    let sep = b"\r\n\r\n";
    let Some(pos) = buf.windows(sep.len()).position(|w| w == sep) else {
        return Ok(None);
    };
    let len = content_length(&buf[..pos])?;
    let start = pos + sep.len();
    if buf.len() < start + len {
        return Ok(None);
    }
    let body = buf[start..start + len].to_vec();
    buf.drain(..start + len);
    serde_json::from_slice(&body)
        .map(Some)
        .map_err(|e| e.to_string())
}

fn content_length(header: &[u8]) -> Result<usize, String> {
    for line in header.split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.len() >= 15 && line[..15].eq_ignore_ascii_case(b"content-length:") {
            let s = std::str::from_utf8(&line[15..]).map_err(|e| e.to_string())?;
            return s
                .trim()
                .parse()
                .map_err(|e: std::num::ParseIntError| e.to_string());
        }
    }
    Err("缺 Content-Length".into())
}

async fn tail_stderr(stderr: impl AsyncRead + Unpin, slot: Arc<Mutex<String>>) {
    let mut lines = BufReader::new(stderr).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let mut tail = slot.lock().unwrap();
        tail.push_str(&line);
        tail.push('\n');
        if tail.len() > 800 {
            let extra = tail.len() - 600;
            tail.drain(..extra);
        }
    }
}

fn kill_pid(pid: Option<u32>) {
    let Some(pid) = pid else {
        return;
    };
    #[cfg(unix)]
    unsafe {
        // SAFETY: pid is the leader of a group we created with process_group(0).
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        kill(-(pid as i32), 9);
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
    }
}

pub fn which_bin() -> PathBuf {
    std::env::var_os("RUMI_COPILOT_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("copilot"))
}

pub fn cwd() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

pub fn session_id() -> String {
    let mut b = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        let _ = f.read_exact(&mut b);
    } else {
        let n = crate::protocol::now_ms();
        b[..8].copy_from_slice(&n.to_le_bytes());
    }
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_create_uses_the_working_directory() {
        let params = create_params("sid", Path::new("/tmp/max-restaurant"), true);
        assert_eq!(params["workingDirectory"], "/tmp/max-restaurant");
    }

    #[test]
    fn session_create_advertises_rumi_echo() {
        let params = create_params("sid", Path::new("/tmp"), true);
        let names: Vec<&str> = params["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert!(names.contains(&"rumi_echo"), "{names:?}");
    }

    #[test]
    fn session_create_skips_tools_the_policy_denies() {
        let policy = crate::perm::Policy::AllowList {
            patterns: vec!["read".into()],
        };
        let params = create_params_with("sid", Path::new("/tmp"), true, &policy);
        assert!(params.get("tools").is_none(), "{params}");
    }

    #[test]
    fn session_create_advertises_echo_named_by_the_allowlist() {
        let policy = crate::perm::Policy::AllowList {
            patterns: vec!["rumi_echo".into()],
        };
        let params = create_params_with("sid", Path::new("/tmp"), true, &policy);
        assert_eq!(params["tools"][0]["name"], "rumi_echo");
    }

    #[test]
    fn every_prompt_uses_the_supplied_agent_description() {
        let body = "\
## EDIT
custom-edit
## INTENT
custom-intent
## ROOM_TOOLS
custom-tools
## ROOM_ONLY
custom-only
## STEER
custom-steer {asker} {prior}
## CONTEXT
custom-context
";
        for (tools, edit, marker) in [
            (true, true, "custom-edit\ncustom-intent"),
            (true, false, "custom-tools"),
            (false, false, "custom-only"),
        ] {
            let prompt = prompt_for(body, Scope::Room, "ada", "ask", &[], tools, edit).unwrap();
            assert!(prompt.contains(marker), "{prompt}");
            assert!(prompt.contains("custom-context"), "{prompt}");
            assert!(
                prompt.contains(crate::prompt::PROGRESS_CONTRACT),
                "{prompt}"
            );
            assert!(prompt.contains(crate::prompt::BLOCKER_CONTRACT), "{prompt}");
            assert_eq!(
                prompt.contains(crate::prompt::EXECUTION_CONTRACT),
                tools || edit,
                "{prompt}"
            );
            assert!(!prompt.contains("你是 rumi"), "{prompt}");
        }
        let steer = steer_prompt(body, "ada", "ask", "progress", "log").unwrap();
        assert!(steer.contains("custom-steer ada progress"), "{steer}");
        assert!(steer.contains("log"), "{steer}");
        assert!(prompt_for("", Scope::Room, "ada", "ask", &[], true, true).is_err());
        assert!(steer_prompt("", "ada", "ask", "", "").is_err());
    }

    #[test]
    fn tool_prompt_does_not_split_first_line() {
        let agent = crate::prompt::DEFAULT_AGENT;
        let room = prompt_for(agent, Scope::Room, "ada", "改输入框", &[], true, false).unwrap();
        assert!(room.contains("开场和工具状态由框架显示"), "{room}");
        assert!(!room.contains("第一句要短"), "{room}");
        assert!(!room.contains("然后再调工具"), "{room}");
        let edit = prompt_for(agent, Scope::Room, "ada", "改输入框", &[], true, true).unwrap();
        assert!(edit.contains("已经收到回复"));
        assert!(edit.contains("不要先另发一句开场"), "{edit}");
        assert!(edit.contains("触发："), "{edit}");
        assert!(!edit.contains("然后再调工具"), "{edit}");
        assert!(edit.contains("src/tui/composer.rs"), "{edit}");
        let missed = prompt_for(agent, Scope::Room, "ada", "写一首诗", &[], true, true).unwrap();
        assert!(missed.contains("没有命中"), "{missed}");
        let chat = prompt_for(agent, Scope::Dm, "ada", "在吗", &[], false, false).unwrap();
        assert!(!room.contains("触发："), "{room}");
        assert!(!chat.contains("然后再调工具"));
        assert!(!chat.contains("账本"));
        assert!(!chat.contains("触发："));
        assert!(room.starts_with("身份:\n"), "{room}");
        assert!(chat.starts_with("身份:\n"), "{chat}");
        assert!(room.contains("RUMI_LOOP"), "{room}");
        assert!(edit.contains("RUMI_LOOP"), "{edit}");
    }

    #[test]
    fn mounted_voice_and_dm_receive_blocker_choices_with_existing_descriptions() {
        let agent = crate::prompt::DEFAULT_AGENT;
        for scope in [Scope::Room, Scope::Dm] {
            let prompt = prompt_for(agent, scope, "ada", "继续验收", &[], true, false).unwrap();
            let prompt = crate::prompt::voice_lead("max-aide", "验证预览流程") + &prompt;
            assert!(prompt.contains(crate::prompt::BLOCKER_CONTRACT));
            assert!(prompt.contains("已有授权且范围内的修复"));
            assert!(prompt.contains("已挂载 agent 交接直接推进"));
            assert!(prompt.contains("每项说清谁做什么"));
            assert!(prompt.contains(crate::prompt::EXECUTION_CONTRACT));
        }
    }

    #[test]
    fn room_recent_is_labeled_and_clipped() {
        let long = "字".repeat(400);
        let prompt = prompt_for(
            crate::prompt::DEFAULT_AGENT,
            Scope::Room,
            "bea",
            "在吗",
            &[Line {
                from: "ada".into(),
                text: long.clone(),
            }],
            false,
            false,
        )
        .unwrap();
        assert!(prompt.contains("房间最近:\n"), "{prompt}");
        assert!(prompt.contains("ada: "), "{prompt}");
        assert!(!prompt.contains(&long), "{prompt}");
        assert!(prompt.contains('…'), "{prompt}");
        let room_at = prompt.find("房间最近:").expect(&prompt);
        let ask_at = prompt.find("当前消息（来自 bea）:").expect(&prompt);
        assert!(room_at < ask_at, "{prompt}");
        let chat = prompt_for(
            crate::prompt::DEFAULT_AGENT,
            Scope::Room,
            "bea",
            "在吗",
            &[Line {
                from: "ada".into(),
                text: "你好".into(),
            }],
            false,
            false,
        )
        .unwrap();
        assert!(chat.contains("房间最近:\nada: 你好\n"), "{chat}");
        assert!(chat.contains("频道: 房间"), "{chat}");
    }

    #[test]
    fn parses_streamed_pong() {
        let mut acc = Acc::default();
        let mut out = Vec::new();
        for line in [
            r#"{"type":"assistant.turn_start","data":{"turnId":"0"}}"#,
            r#"{"type":"assistant.message_delta","data":{"deltaContent":"pon"}}"#,
            r#"{"type":"assistant.message_delta","data":{"deltaContent":"g"}}"#,
            r#"{"type":"assistant.message","data":{"content":"pong"}}"#,
            r#"{"type":"assistant.idle","data":{}}"#,
        ] {
            feed(&mut acc, line, &mut out);
        }
        assert!(out
            .iter()
            .any(|e| matches!(e, Ev::Status(s) if s == "正在发送中")));
        assert!(out
            .iter()
            .any(|e| matches!(e, Ev::Status(s) if s == "正在接收中")));
        assert!(out
            .iter()
            .all(|e| !matches!(e, Ev::Status(s) if s == "正在思考中")));
        let deltas: String = out
            .iter()
            .filter_map(|e| match e {
                Ev::Delta(s) => Some(s.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(deltas, "pong");
        assert!(!out.iter().any(|e| matches!(e, Ev::Replace(_))));
        assert_eq!(finish(&acc).unwrap(), "pong");
    }

    #[test]
    fn send_end_stays_send_until_reasoning() {
        let mut acc = Acc {
            status: "正在发送中".into(),
            ..Acc::default()
        };
        let mut out = Vec::new();
        for line in [
            r#"{"type":"assistant.turn_start","data":{}}"#,
            r#"{"type":"model.call_start","data":{"model":"grok-4.7"}}"#,
            r#"{"type":"model.model_call_started","data":{}}"#,
        ] {
            feed(&mut acc, line, &mut out);
        }
        assert!(out
            .iter()
            .all(|e| !matches!(e, Ev::Status(s) if s == "正在思考中" || s == "正在接收中")));
        assert_eq!(acc.status, "正在发送中");
        feed(
            &mut acc,
            r#"{"type":"assistant.reasoning_delta","data":{"deltaContent":"先看"}}"#,
            &mut out,
        );
        assert_eq!(acc.status, "正在思考中");
        feed(
            &mut acc,
            r#"{"type":"assistant.message_delta","data":{"deltaContent":"好"}}"#,
            &mut out,
        );
        assert_eq!(acc.status, "正在思考中");
    }

    #[test]
    fn speak_then_work_keeps_the_answer_off_the_live_line() {
        let mut acc = Acc::default();
        let mut out = Vec::new();
        feed(
            &mut acc,
            r#"{"type":"assistant.turn_start","data":{}}"#,
            &mut out,
        );
        feed(
            &mut acc,
            r#"{"type":"assistant.message","data":{"content":"先看输入框"}}"#,
            &mut out,
        );
        assert_eq!(acc.answer, "先看输入框");
        assert!(out
            .iter()
            .all(|e| !matches!(e, Ev::Status(s) if s.contains("先看输入框"))));
        feed(
            &mut acc,
            r#"{"type":"assistant.turn_start","data":{}}"#,
            &mut out,
        );
        assert!(out
            .iter()
            .any(|e| matches!(e, Ev::Replace(s) if s.is_empty())));
        assert!(acc.streamed.is_empty());
        assert_eq!(acc.answer, "先看输入框");
        assert_eq!(finish(&acc).unwrap(), "先看输入框");
    }

    #[test]
    fn tool_start_sets_status_without_echoing_the_line() {
        let mut acc = Acc::default();
        let mut out = Vec::new();
        feed(
            &mut acc,
            r#"{"type":"assistant.message_delta","data":{"deltaContent":"先看输入框"}}"#,
            &mut out,
        );
        feed(
            &mut acc,
            r#"{"type":"assistant.message","data":{"content":"先看输入框"}}"#,
            &mut out,
        );
        feed(
            &mut acc,
            r#"{"type":"tool.execution_start","data":{"toolName":"view"}}"#,
            &mut out,
        );
        assert!(out
            .iter()
            .any(|e| matches!(e, Ev::Replace(s) if s.is_empty())));
        assert!(out
            .iter()
            .any(|e| matches!(e, Ev::Status(s) if s == "正在读文件中")));
        assert!(out
            .iter()
            .all(|e| !matches!(e, Ev::Status(s) if s.contains("先看输入框"))));
        assert_eq!(acc.answer, "先看输入框");
        assert_eq!(finish(&acc).unwrap(), "先看输入框");
    }

    #[test]
    fn message_without_delta_replaces() {
        let mut acc = Acc::default();
        let mut out = Vec::new();
        feed(
            &mut acc,
            r#"{"type":"assistant.turn_start","data":{}}"#,
            &mut out,
        );
        feed(
            &mut acc,
            r#"{"type":"assistant.message","data":{"content":"你好"}}"#,
            &mut out,
        );
        assert!(out
            .iter()
            .any(|e| matches!(e, Ev::Replace(s) if s == "你好")));
        assert_eq!(finish(&acc).unwrap(), "你好");
    }

    #[test]
    fn server_is_persistent_not_oneshot() {
        let chat = server_args(false);
        assert!(chat.iter().any(|a| a == "--stdio"));
        assert!(chat.iter().any(|a| a == "--headless"));
        assert!(!chat
            .iter()
            .any(|a| a == "--allow-all" || a == "--allow-all-tools"));
        assert!(!chat.iter().any(|a| a == "--no-remote"));
        assert!(!chat.iter().any(|a| a == "--disable-builtin-mcps"));
        let full = server_args(true);
        assert!(!full
            .iter()
            .any(|a| a == "--allow-all" || a == "--allow-all-tools"));
        assert!(!full.iter().any(|a| a == "--disable-builtin-mcps"));
        for args in [&chat, &full] {
            assert!(!args.iter().any(|a| {
                a == "-p" || a == "--session-id" || a == "--resume" || a == "--prompt"
            }));
        }
    }

    #[test]
    fn decodes_content_length_frame() {
        let body = br#"{"jsonrpc":"2.0","id":1,"result":{"message":"pong"}}"#;
        let mut buf = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
        buf.extend_from_slice(body);
        let msg = take_frame(&mut buf).unwrap().unwrap();
        assert_eq!(msg["result"]["message"], "pong");
        assert!(buf.is_empty());
    }

    #[test]
    fn tool_title_stays_in_trace_not_public_status() {
        let mut acc = Acc::default();
        let mut out = Vec::new();
        feed(
            &mut acc,
            r#"{"type":"tool.execution_start","data":{"toolName":"view","toolTitle":"看 auth"}}"#,
            &mut out,
        );
        assert!(out
            .iter()
            .any(|e| matches!(e, Ev::Status(s) if s == "正在读文件中")));
        assert!(out
            .iter()
            .any(|e| matches!(e, Ev::Trace(s) if s.contains("看 auth"))));
        for (name, want) in [
            ("bash", "正在跑命令中"),
            ("grep", "正在搜索中"),
            ("edit", "正在改文件中"),
            ("mystery", "正在调用工具中"),
        ] {
            let mut acc = Acc::default();
            let mut out = Vec::new();
            feed(
                &mut acc,
                &format!(r#"{{"type":"tool.execution_start","data":{{"toolName":"{name}"}}}}"#),
                &mut out,
            );
            assert!(
                out.iter().any(|e| matches!(e, Ev::Status(s) if s == want)),
                "{name} -> {out:?}"
            );
        }
    }

    #[test]
    fn tool_status_hides_arguments_trace_keeps_the_path() {
        let mut acc = Acc::default();
        let mut out = Vec::new();
        feed(
            &mut acc,
            r#"{"type":"tool.execution_start","data":{"toolName":"view","toolTitle":"Viewing file","arguments":{"path":"/Users/ada/rumi/src/tui/mod.rs"}}}"#,
            &mut out,
        );
        assert!(out
            .iter()
            .any(|e| matches!(e, Ev::Status(s) if s == "读取文件 · mod.rs")));
        assert!(out
            .iter()
            .all(|e| !matches!(e, Ev::Status(s) if s.contains("/Users/"))));
        assert!(out.iter().any(
            |e| matches!(e, Ev::Trace(s) if s.contains("src/tui/mod.rs") && !s.contains("Viewing"))
        ));
    }

    #[test]
    fn spinner_shows_safe_tool_category_and_never_reasoning() {
        let mut acc = Acc::default();
        let mut out = Vec::new();
        feed(
            &mut acc,
            r#"{"type":"tool.execution_start","data":{"toolName":"grep","toolTitle":"Searching files","arguments":{"pattern":"正在处理中"}}}"#,
            &mut out,
        );
        assert!(out
            .iter()
            .any(|e| matches!(e, Ev::Status(s) if s == "检索 · 正在处理中")));
        feed(
            &mut acc,
            r#"{"type":"tool.execution_complete","data":{}}"#,
            &mut out,
        );
        feed(
            &mut acc,
            r#"{"type":"assistant.turn_start","data":{}}"#,
            &mut out,
        );
        assert!(out.iter().all(|e| !matches!(
            e, Ev::Status(s) if s.contains("Searching files")
        )));
        let mut acc = Acc::default();
        let mut out = Vec::new();
        feed(
            &mut acc,
            r#"{"type":"tool.execution_start","data":{"toolName":"bash","toolTitle":"Running command","arguments":{"command":"export TOKEN=ghp_secret && ls","description":"删日志，其余挪进 Asset"}}}"#,
            &mut out,
        );
        assert!(out
            .iter()
            .any(|e| matches!(e, Ev::Status(s) if s == "正在跑命令中")));
        assert!(out.iter().all(|e| match e {
            Ev::Status(s) => !s.contains("ghp_") && !s.contains("TOKEN"),
            _ => true,
        }));
        let mut acc = Acc::default();
        let mut out = Vec::new();
        feed(
            &mut acc,
            r#"{"type":"assistant.reasoning","data":{"content":"先对一下转圈上的字"}}"#,
            &mut out,
        );
        assert!(out
            .iter()
            .all(|e| !matches!(e, Ev::Status(s) | Ev::Trace(s) if s.contains("先对一下"))));
        let mut acc = Acc::default();
        let mut out = Vec::new();
        feed(
            &mut acc,
            r#"{"type":"assistant.reasoning","data":{"content":"先看输入框\n然后改"}}"#,
            &mut out,
        );
        assert!(out
            .iter()
            .all(|e| !matches!(e, Ev::Status(s) if s.contains("输入框"))));
    }

    #[test]
    fn summary_with_tools_is_a_milestone_not_a_draft() {
        let mut acc = Acc::default();
        let mut out = Vec::new();
        feed(
            &mut acc,
            r#"{"type":"assistant.message","data":{"content":"先看输入框\n然后改","toolRequests":[{"name":"view"}]}}"#,
            &mut out,
        );
        assert!(out
            .iter()
            .any(|e| matches!(e, Ev::Replace(s) if s.is_empty())));
        assert!(out.iter().all(|e| match e {
            Ev::Status(s) | Ev::Delta(s) | Ev::Replace(s) | Ev::Trace(s) => {
                !s.contains("先看输入框")
            }
            Ev::Milestone(s) => s == "先看输入框",
            Ev::Activity(_) => true,
        }));
        assert_eq!(
            out.iter().filter(|e| matches!(e, Ev::Milestone(_))).count(),
            1
        );
        feed(
            &mut acc,
            r#"{"type":"tool.execution_start","data":{"toolName":"view"}}"#,
            &mut out,
        );
        assert_eq!(
            out.iter().filter(|e| matches!(e, Ev::Milestone(_))).count(),
            1
        );
        assert!(acc.streamed.is_empty());
        assert_eq!(finish(&acc).unwrap(), "先看输入框\n然后改");
    }

    #[test]
    fn final_message_is_the_answer() {
        let mut acc = Acc::default();
        let mut out = Vec::new();
        feed(
            &mut acc,
            r#"{"type":"assistant.message","data":{"content":"改好了"}}"#,
            &mut out,
        );
        feed(&mut acc, r#"{"type":"session.idle","data":{}}"#, &mut out);
        assert_eq!(finish(&acc).unwrap(), "改好了");
        assert!(out
            .iter()
            .all(|e| !matches!(e, Ev::Status(s) if s.contains("改好了"))));
        assert!(!out.iter().any(|e| matches!(e, Ev::Milestone(_))));
    }

    #[test]
    fn milestones_require_public_speech_and_continued_work() {
        let mut acc = Acc::default();
        let mut out = Vec::new();
        for line in [
            r#"{"type":"assistant.reasoning","data":{"content":"内部推理"}}"#,
            r#"{"type":"tool.execution_start","data":{"toolName":"bash","arguments":{"command":"secret"}}}"#,
            r#"{"type":"tool.execution_progress","data":{"progressMessage":"命令输出"}}"#,
            r#"{"type":"tool.execution_complete","data":{}}"#,
            r#"{"type":"assistant.message_delta","data":{"deltaContent":"尚未定稿"}}"#,
        ] {
            feed(&mut acc, line, &mut out);
        }
        assert!(!out.iter().any(|e| matches!(e, Ev::Milestone(_))));
        for line in [
            r#"{"type":"assistant.message","data":{"content":"已确认原因，沿用原协议\nRUMI_LOOP {\"decision\":\"continue\"}"}}"#,
            r#"{"type":"assistant.message","data":{"content":"","toolRequests":[{"name":"edit"}]}}"#,
            r#"{"type":"tool.execution_start","data":{"toolName":"edit"}}"#,
        ] {
            feed(&mut acc, line, &mut out);
        }
        let notes: Vec<_> = out
            .iter()
            .filter_map(|e| match e {
                Ev::Milestone(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(notes, ["已确认原因，沿用原协议"]);
    }

    #[test]
    fn next_tool_confirms_the_previous_message_as_a_milestone() {
        let mut acc = Acc::default();
        let mut out = Vec::new();
        feed(
            &mut acc,
            r#"{"type":"assistant.message","data":{"content":"查完了"}}"#,
            &mut out,
        );
        feed(
            &mut acc,
            r#"{"type":"tool.execution_start","data":{"toolName":"edit"}}"#,
            &mut out,
        );
        assert!(out
            .iter()
            .any(|e| matches!(e, Ev::Status(s) if s == "正在改文件中")));
        assert!(out
            .iter()
            .all(|e| !matches!(e, Ev::Status(s) if s.contains("查完了"))));
        assert!(out
            .iter()
            .any(|e| matches!(e, Ev::Milestone(s) if s == "查完了")));
        assert_eq!(finish(&acc).unwrap(), "查完了");
    }

    #[test]
    fn compaction_summary_stays_out_of_the_room() {
        let mut acc = Acc::default();
        let mut out = Vec::new();
        feed(
            &mut acc,
            r#"{"type":"assistant.message","data":{"content":"改好了"}}"#,
            &mut out,
        );
        out.clear();
        feed(
            &mut acc,
            r#"{"type":"session.compaction_complete","data":{"summaryContent":"旧对话：输入框还是单行","success":true}}"#,
            &mut out,
        );
        assert!(out.iter().all(|e| match e {
            Ev::Delta(s) | Ev::Replace(s) | Ev::Trace(s) => !s.contains("输入框还是单行"),
            Ev::Status(_) | Ev::Milestone(_) | Ev::Activity(_) => true,
        }));
        assert_eq!(finish(&acc).unwrap(), "改好了");
    }

    #[test]
    fn permission_request_without_config_stays_authorizing() {
        let mut acc = Acc::default();
        let mut out = Vec::new();
        feed(
            &mut acc,
            r#"{"type":"permission.requested","data":{"requestId":"r","permissionRequest":{"kind":"shell","fullCommandText":"ls"}}}"#,
            &mut out,
        );
        assert!(out
            .iter()
            .any(|e| matches!(e, Ev::Status(s) if s == "正在授权中")));
        assert!(acc.denied.is_none());
        assert_eq!(finish(&acc).unwrap_err(), "没有回复");
    }

    #[test]
    fn denied_tool_fails_the_turn_in_chinese() {
        let policy = crate::perm::Policy::AllowList {
            patterns: vec!["read".into(), "view".into()],
        };
        let mut acc = Acc::default();
        let mut out = Vec::new();
        let event = serde_json::json!({
            "type": "permission.requested",
            "data": {
                "requestId": "r",
                "permissionRequest": {"kind": "shell", "fullCommandText": "rm -rf tmp"}
            }
        });
        on_permission_with(&mut acc, &mut out, &policy, &event);
        feed(
            &mut acc,
            r#"{"type":"assistant.message","data":{"content":"命令跑完了"}}"#,
            &mut out,
        );
        assert!(out
            .iter()
            .any(|e| matches!(e, Ev::Status(s) if s.contains("已拒绝 shell"))));
        assert_eq!(
            finish(&acc).unwrap_err(),
            "已拒绝 shell：不在 permissions.json 允许名单里"
        );
    }

    #[test]
    fn carried_denial_ends_the_turn_even_if_policy_allows_all() {
        let mut acc = Acc::default();
        let mut out = Vec::new();
        feed(
            &mut acc,
            r#"{"type":"permission.denied","data":{"message":"已拒绝 bash：不在 permissions.json 允许名单里"}}"#,
            &mut out,
        );
        assert_eq!(
            finish(&acc).unwrap_err(),
            "已拒绝 bash：不在 permissions.json 允许名单里"
        );
    }

    #[test]
    fn intent_becomes_status() {
        let mut acc = Acc::default();
        let mut out = Vec::new();
        feed(
            &mut acc,
            r#"{"type":"assistant.intent","data":{"intent":"在改输入框"}}"#,
            &mut out,
        );
        assert!(out
            .iter()
            .any(|e| matches!(e, Ev::Status(s) if s == "在改输入框")));
    }

    struct Stop(PathBuf);

    impl Drop for Stop {
        fn drop(&mut self) {
            stop_bin(&self.0);
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[tokio::test]
    async fn mock_bin_returns_pong() {
        mock_turn(false, false).await;
    }

    #[tokio::test]
    async fn mock_bin_receives_image_blob_attachments() {
        mock_turn(true, false).await;
    }

    #[tokio::test]
    async fn compact_model_turn_disables_tools_and_keeps_unbounded_plain_text() {
        mock_turn(false, true).await;
    }

    async fn mock_turn(with_images: bool, compact_mode: bool) {
        let path = std::env::temp_dir().join(format!("rumi-mock-{}.js", session_id()));
        let _stop = Stop(path.clone());
        std::fs::write(
            &path,
            r#"#!/usr/bin/env node
const fs = require("fs");
let buf = Buffer.alloc(0);
let sid = null;
let readOnly = false;
function emit(obj) {
  const body = Buffer.from(JSON.stringify(obj));
  fs.writeSync(1, `Content-Length: ${body.length}\r\n\r\n`);
  fs.writeSync(1, body);
}
function take() {
  const sep = buf.indexOf("\r\n\r\n");
  if (sep < 0) return null;
  const head = buf.slice(0, sep).toString();
  const m = /content-length:\s*(\d+)/i.exec(head);
  if (!m) return null;
  const n = Number(m[1]);
  const start = sep + 4;
  if (buf.length < start + n) return null;
  const body = JSON.parse(buf.slice(start, start + n).toString());
  buf = buf.slice(start + n);
  return body;
}
function onMsg(msg) {
  const method = msg.method;
  const id = msg.id;
  if (id === 9001) {
    const ev = (type, data) => emit({jsonrpc:"2.0", method:"session.event", params:{sessionId:sid, event:{type, data}}});
    const kind = msg.result && msg.result.kind;
    if (kind !== "approve-once") {
      ev("session.error", {message:"权限答复不是 approve-once"});
      ev("session.idle", {});
      return;
    }
    ev("assistant.message_delta", {deltaContent:"pong"});
    ev("assistant.message", {content:"pong"});
    ev("session.idle", {});
    return;
  }
  if (method === "ping") {
    emit({jsonrpc:"2.0", id, result:{message:"pong: rumi", protocolVersion:3}});
  } else if (method === "session.create") {
    sid = msg.params.sessionId;
    readOnly = Array.isArray(msg.params.availableTools) &&
      msg.params.availableTools.length === 0 && msg.params.tools === undefined;
    emit({jsonrpc:"2.0", id, result:{sessionId:sid}});
  } else if (method === "session.send") {
    if (msg.params.prompt.startsWith("你是上下文压缩器")) {
      if (!readOnly) {
        emit({jsonrpc:"2.0", id, error:{code:-1, message:"compact tools were not disabled"}});
        return;
      }
      const ev = (type, data) => emit({jsonrpc:"2.0", method:"session.event", params:{sessionId:sid, event:{type, data}}});
      emit({jsonrpc:"2.0", id, result:{messageId:"compact"}});
      ev("assistant.message", {content:"已验证；".repeat(700) + "登录修复：待复现；验收登录测试"});
      ev("session.idle", {});
      return;
    }
    const attachments = msg.params.attachments;
    if (msg.params.prompt === "describe") {
      const ok = attachments?.length === 2 && attachments.every((a, i) =>
        a.type === "blob" && a.mimeType === "image/png" &&
        a.displayName === `clipboard-${i + 1}.png` &&
        a.data === "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aX1cAAAAASUVORK5CYII=");
      if (!ok) {
        emit({jsonrpc:"2.0", id, error:{code:-32602, message:"invalid image attachments"}});
        return;
      }
    } else if (attachments !== undefined) {
      emit({jsonrpc:"2.0", id, error:{code:-32602, message:"text-only turn included attachments"}});
      return;
    }
    emit({jsonrpc:"2.0", id, result:{messageId:"m1"}});
    emit({jsonrpc:"2.0", id:9001, method:"permission.request", params:{}});
  } else if (id !== undefined) {
    emit({jsonrpc:"2.0", id, result:{success:true}});
  }
}
process.stdin.on("data", (c) => {
  buf = Buffer.concat([buf, c]);
  for (;;) {
    const msg = take();
    if (!msg) break;
    onMsg(msg);
  }
});
process.stdin.on("end", () => process.exit(0));
"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perm = std::fs::metadata(&path).unwrap().permissions();
            perm.set_mode(0o755);
            std::fs::set_permissions(&path, perm).unwrap();
        }
        if compact_mode {
            let prompt = crate::compact::prompt(
                "",
                &[
                    Line {
                        from: "alice".into(),
                        text: "你好".into(),
                    },
                    Line {
                        from: "alice".into(),
                        text: "修复登录；验收登录测试".into(),
                    },
                    Line {
                        from: "alice".into(),
                        text: "修复登录；仍待复现".into(),
                    },
                ],
                &json!([]),
            )
            .unwrap();
            let summary = tokio::time::timeout(
                Duration::from_secs(8),
                compact(path.clone(), std::env::temp_dir(), prompt),
            )
            .await
            .expect("compact mock 超时")
            .unwrap();
            assert_eq!(
                summary,
                format!("{}登录修复：待复现；验收登录测试", "已验证；".repeat(700))
            );
            return;
        }
        let (tx, mut rx) = mpsc::channel(8);
        let (_ctx, crx) = watch::channel(false);
        let opts = Opts {
            bin: path.clone(),
            cwd: std::env::temp_dir(),
            prompt: if with_images { "describe" } else { "hi" }.into(),
            images: if with_images {
                vec![Image {
                    data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aX1cAAAAASUVORK5CYII=".into(),
                    mime_type: "image/png".into(),
                }; 2]
            } else {
                Vec::new()
            },
            prompt_log: None,
            kind: "test",
            rec: None,
        };
        let run = tokio::spawn(async move { run(opts, tx, crx).await });
        let saw = tokio::time::timeout(Duration::from_secs(8), async {
            let mut saw = false;
            while let Some(ev) = rx.recv().await {
                if matches!(ev, Ev::Delta(s) if s == "pong") {
                    saw = true;
                }
            }
            let text = run.await.unwrap().unwrap();
            (saw, text)
        })
        .await
        .expect("mock 超时");
        assert!(saw.0);
        assert_eq!(saw.1, "pong");
    }

    #[test]
    fn exit_wins_over_a_stale_ready_mark() {
        let name = format!("mark-{}", session_id());
        publish_voice(&name, true, 5);
        publish_voice(&name, false, 5);
        publish_voice(&name, true, 5);
        let map = voice_marks().lock().unwrap();
        let slot = map.get(&name).unwrap();
        assert!(!slot.ready);
        assert!(slot.dead);
        drop(map);
        publish_voice(&name, true, 6);
        let map = voice_marks().lock().unwrap();
        let slot = map.get(&name).unwrap();
        assert!(slot.ready);
        assert!(!slot.dead);
        assert_eq!(slot.epoch, 6);
    }

    struct VoiceStop(String);

    impl Drop for VoiceStop {
        fn drop(&mut self) {
            drop_voice(&self.0);
        }
    }

    fn write_mock(body: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("rumi-voice-{}.js", session_id()));
        std::fs::write(&path, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perm = std::fs::metadata(&path).unwrap().permissions();
            perm.set_mode(0o755);
            std::fs::set_permissions(&path, perm).unwrap();
        }
        path
    }

    fn ping_script(after: &str) -> String {
        format!(
            r#"#!/usr/bin/env node
const fs = require("fs");
let buf = Buffer.alloc(0);
function emit(obj) {{
  const body = Buffer.from(JSON.stringify(obj));
  fs.writeSync(1, `Content-Length: ${{body.length}}\r\n\r\n`);
  fs.writeSync(1, body);
}}
function take() {{
  const sep = buf.indexOf("\r\n\r\n");
  if (sep < 0) return null;
  const head = buf.slice(0, sep).toString();
  const m = /content-length:\s*(\d+)/i.exec(head);
  if (!m) return null;
  const n = Number(m[1]);
  const start = sep + 4;
  if (buf.length < start + n) return null;
  const body = JSON.parse(buf.slice(start, start + n).toString());
  buf = buf.slice(start + n);
  return body;
}}
process.stdin.on("data", (c) => {{
  buf = Buffer.concat([buf, c]);
  for (;;) {{
    const msg = take();
    if (!msg) break;
    if (msg.method === "ping") {{
      {after}
    }} else if (msg.id !== undefined) {{
      emit({{jsonrpc:"2.0", id: msg.id, result:{{success:true}}}});
    }}
  }}
}});
process.stdin.on("end", () => process.exit(0));
"#
        )
    }

    #[tokio::test]
    async fn named_voices_warm_without_blocking_each_other() {
        let dir = std::env::temp_dir().join(format!("rumi-par-{}", session_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let flag_a = dir.join("a");
        let flag_b = dir.join("b");
        let wait = r#"
          fs.writeFileSync(mine, "1");
          const start = Date.now();
          while (!fs.existsSync(peer)) {
            if (Date.now() - start > 2000) {
              emit({jsonrpc:"2.0", id: msg.id, error:{code:-1, message:"blocked"}});
              return;
            }
          }
          emit({jsonrpc:"2.0", id: msg.id, result:{message:"pong: rumi", protocolVersion:3}});
        "#;
        let script = |mine: &std::path::Path, peer: &std::path::Path| {
            let body = wait
                .replace("mine", &format!("{:?}", mine))
                .replace("peer", &format!("{:?}", peer));
            write_mock(&ping_script(&body))
        };
        let bin_a = script(&flag_a, &flag_b);
        let bin_b = script(&flag_b, &flag_a);
        let name_a = format!("par-a-{}", session_id());
        let name_b = format!("par-b-{}", session_id());
        let _stop_a = VoiceStop(name_a.clone());
        let _stop_b = VoiceStop(name_b.clone());
        let left = warm_voice(&name_a, bin_a, &dir);
        let right = warm_voice(&name_b, bin_b, &dir);
        let joined =
            tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(left, right) })
                .await
                .expect("并行挂载超时");
        assert!(joined.0.is_ok(), "{:?}", joined.0);
        assert!(joined.1.is_ok(), "{:?}", joined.1);
        assert!(voice_ready(&name_a));
        assert!(voice_ready(&name_b));
    }

    #[tokio::test]
    async fn dead_voice_is_not_left_ready() {
        let name = format!("dead-{}", session_id());
        let _stop = VoiceStop(name.clone());
        let bin = write_mock(&ping_script(
            r#"emit({jsonrpc:"2.0", id: msg.id, result:{message:"pong: rumi", protocolVersion:3}});
               setTimeout(() => process.exit(0), 50);"#,
        ));
        let mut pulses = subscribe_voices();
        warm_voice(&name, bin, std::env::temp_dir().as_path())
            .await
            .expect("warm");
        assert!(voice_ready(&name));
        let down = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                pulses.changed().await.expect("pulse");
                let pulse = pulses.borrow().clone();
                if pulse.name == name && !pulse.ready {
                    break;
                }
            }
        })
        .await;
        assert!(down.is_ok(), "进程退出后应标成未就绪");
        assert!(!voice_ready(&name));
    }

    #[tokio::test]
    async fn voice_process_starts_in_its_directory() {
        let root = std::env::temp_dir().join(format!("rumi-voice-cwd-{}", session_id()));
        let work = root.join("max-restaurant");
        std::fs::create_dir_all(&work).unwrap();
        let flag = root.join("cwd.txt");
        let after = format!(
            "fs.writeFileSync({:?}, process.cwd());\nemit({{jsonrpc:\"2.0\", id: msg.id, result:{{message:\"pong: rumi\", protocolVersion:3}}}});",
            &flag
        );
        let bin = write_mock(&ping_script(&after));
        let name = format!("cwd-{}", session_id());
        let _stop = VoiceStop(name.clone());
        warm_voice(&name, bin, &work).await.expect("warm");
        let written = std::fs::read_to_string(&flag).expect("cwd file");
        let got = std::fs::canonicalize(written.trim()).unwrap();
        let want = std::fs::canonicalize(&work).unwrap();
        assert_eq!(got, want, "进程应在挂载目录里启动");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tool_keywords_show_targets_without_echoing_commands_or_secrets() {
        for (name, arguments, expected) in [
            ("rg", json!({"pattern": "templates"}), "检索 · templates"),
            (
                "bash",
                json!({"command": "cargo test --token ghp_PRIVATE && echo PRIVATE"}),
                "检查/测试 · cargo test",
            ),
            (
                "view",
                json!({"path": "/Users/PRIVATE/.env"}),
                "正在读文件中",
            ),
            ("rg", json!({"pattern": "token=PRIVATE"}), "正在搜索中"),
            (
                "max-bridge-get_aide_session",
                json!({"session_id": "PRIVATE"}),
                "工具执行 · get_aide_session",
            ),
        ] {
            let mut acc = Acc::default();
            let mut events = Vec::new();
            feed(
                &mut acc,
                &json!({
                    "type": "tool.execution_start",
                    "data": {"toolName": name, "arguments": arguments}
                })
                .to_string(),
                &mut events,
            );
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e, Ev::Status(s) if s == expected)),
                "{events:?}"
            );
            assert!(events
                .iter()
                .all(|e| !matches!(e, Ev::Status(s) if s.contains("PRIVATE"))));
        }
    }

    #[test]
    fn browser_and_network_reports_use_safe_categories() {
        for (name, label) in [
            ("browser_click", "浏览器检查"),
            ("browser_network_requests", "网络取证"),
            ("mcp__computer-use__get_window_state", "界面检查"),
        ] {
            let mut acc = Acc::default();
            let mut events = Vec::new();
            feed(
                &mut acc,
                &json!({
                    "type": "tool.execution_start",
                    "data": {
                        "toolCallId": "capture",
                        "toolName": name,
                        "arguments": {"url": "PRIVATE", "description": "PRIVATE"},
                        "toolTitle": "PRIVATE"
                    }
                })
                .to_string(),
                &mut events,
            );
            feed(
                &mut acc,
                r#"{"type":"tool.execution_complete","data":{"toolCallId":"capture","success":false,"result":{"content":"PRIVATE"}}}"#,
                &mut events,
            );
            let reports: Vec<_> = events
                .iter()
                .filter_map(|event| match event {
                    Ev::Activity(text) => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(reports, [format!("{label}中"), format!("{label}失败")]);
        }
    }

    #[test]
    fn public_tool_reports_use_correlated_results_not_parameters_or_output() {
        let mut acc = Acc::default();
        let mut out = Vec::new();
        for line in [
            r#"{"type":"tool.execution_start","data":{"toolCallId":"bad","toolName":"edit","arguments":{"path":"src/failed.rs","description":"PRIVATE"}}}"#,
            r#"{"type":"tool.execution_complete","data":{"toolCallId":"bad","success":false,"result":{"content":"PRIVATE"}}}"#,
            r#"{"type":"tool.execution_start","data":{"toolCallId":"good","toolName":"create","arguments":{"path":"src/good.rs"}}}"#,
            r#"{"type":"tool.execution_complete","data":{"toolCallId":"unrelated","success":true}}"#,
            r#"{"type":"tool.execution_complete","data":{"toolCallId":"good","success":true}}"#,
            r#"{"type":"tool.execution_start","data":{"toolCallId":"test","toolName":"bash","arguments":{"command":"cargo test --lib -- --skip existing_failure","description":"PRIVATE"}}}"#,
            r#"{"type":"tool.execution_complete","data":{"toolCallId":"test","success":true,"shellExecution":{"exitCode":0},"result":{"content":"PRIVATE"}}}"#,
            r#"{"type":"tool.execution_progress","data":{"progressMessage":"PRIVATE"}}"#,
            r#"{"type":"assistant.reasoning","data":{"content":"PRIVATE"}}"#,
        ] {
            feed(&mut acc, line, &mut out);
        }
        assert_eq!(acc.changes, ["src/good.rs"]);
        assert_eq!(acc.checks, ["Cargo 检查/测试命令：退出 0"]);
        assert!(out
            .iter()
            .any(|e| matches!(e, Ev::Activity(s) if s == "修改文件失败")));
        assert!(out.iter().all(|e| match e {
            Ev::Activity(s) | Ev::Status(s) => !s.contains("PRIVATE"),
            _ => true,
        }));
        let answer = with_changes(
            &acc,
            "仍有基线问题\nRUMI_LOOP {\"decision\":\"blocked\"}".into(),
            false,
        );
        assert_eq!(
            answer.lines().last().unwrap(),
            "RUMI_LOOP {\"decision\":\"blocked\"}"
        );
        assert!(answer.contains("Changes：src/good.rs；验证：Cargo 检查/测试命令：退出 0"));
        assert!(!answer.contains("failed.rs"));
    }

    #[test]
    fn changes_do_not_claim_unknown_tool_results_or_unknown_validation() {
        let mut acc = Acc::default();
        let mut out = Vec::new();
        for line in [
            r#"{"type":"tool.execution_start","data":{"toolCallId":"write","toolName":"create","arguments":{"path":".env"}}}"#,
            r#"{"type":"tool.execution_complete","data":{"toolCallId":"write","success":true}}"#,
            r#"{"type":"tool.execution_start","data":{"toolCallId":"test","toolName":"bash","arguments":{"command":"echo cargo test"}}}"#,
            r#"{"type":"tool.execution_complete","data":{"toolCallId":"test","success":true,"shellExecution":{"exitCode":0}}}"#,
            r#"{"type":"tool.execution_start","data":{"toolCallId":"check","toolName":"bash","arguments":{"command":"cargo check"}}}"#,
            r#"{"type":"tool.execution_complete","data":{"toolCallId":"check","success":true}}"#,
            r#"{"type":"tool.execution_start","data":{"toolCallId":"pending","toolName":"edit","arguments":{"path":"src/pending.rs"}}}"#,
        ] {
            feed(&mut acc, line, &mut out);
        }
        assert!(acc.changes.is_empty());
        assert_eq!(acc.checks, ["Cargo 检查/测试命令：结果未确认"]);
        assert!(with_changes(&acc, "未验收".into(), false).contains("未记录成功文件写入"));
        for name in ["task", "read_agent", "write_agent", "sql"] {
            let run = tool_run(Some(&json!({"toolName":name})));
            assert!(run.path.is_none());
            assert!(run.check.is_none());
        }
    }

    #[test]
    fn reflection_npm_checks_report_failed_and_successful_shell_results() {
        let mut acc = Acc::default();
        let mut out = Vec::new();
        for line in [
            r#"{"type":"tool.execution_start","data":{"toolCallId":"root","toolName":"bash","arguments":{"command":"npm test && npm run typecheck"}}}"#,
            r#"{"type":"tool.execution_complete","data":{"toolCallId":"root","success":true,"shellExecution":{"exitCode":1}}}"#,
            r#"{"type":"tool.execution_start","data":{"toolCallId":"submodule","toolName":"bash","arguments":{"command":"cd examples/max-tech-design && npm test && npm run typecheck"}}}"#,
            r#"{"type":"tool.execution_complete","data":{"toolCallId":"submodule","success":true,"shellExecution":{"exitCode":0},"result":{"content":"PRIVATE"}}}"#,
            r#"{"type":"tool.execution_start","data":{"toolCallId":"echo","toolName":"bash","arguments":{"command":"echo 'npm test'"}}}"#,
            r#"{"type":"tool.execution_complete","data":{"toolCallId":"echo","success":true,"shellExecution":{"exitCode":0}}}"#,
        ] {
            feed(&mut acc, line, &mut out);
        }
        assert_eq!(
            acc.checks,
            ["npm 检查/测试命令：失败", "npm 检查/测试命令：退出 0"]
        );
        assert!(out
            .iter()
            .any(|event| matches!(event, Ev::Activity(text) if text == "检查/测试失败")));
        assert!(!with_changes(&acc, "已复核".into(), false).contains("PRIVATE"));
    }

    #[test]
    fn reflection_patch_reports_use_correlated_relative_file_edits() {
        let mut acc = Acc {
            report_root: Some(PathBuf::from("/workspace/rumi")),
            ..Acc::default()
        };
        let mut out = Vec::new();
        for line in [
            r#"{"type":"tool.execution_start","data":{"toolCallId":"patch","toolName":"apply_patch","arguments":"*** Begin Patch\nPRIVATE\n*** End Patch"}}"#,
            r#"{"type":"tool.execution_complete","data":{"toolCallId":"unrelated","success":true,"fileEdits":[{"kind":"edit","path":"src/unrelated.rs"}]}}"#,
            r#"{"type":"tool.execution_complete","data":{"toolCallId":"patch","success":true,"fileEdits":[{"kind":"edit","path":"/workspace/rumi/src/good.rs"},{"kind":"edit","path":"src/good.rs"},{"kind":"edit","path":"/workspace/rumi/.github/skills/review/SKILL.md"},{"kind":"edit","path":"/workspace/rumi/.env"},{"kind":"edit","path":"/private/outside.rs"}],"result":{"content":"PRIVATE"}}}"#,
            r#"{"type":"tool.execution_start","data":{"toolCallId":"failed","toolName":"apply_patch","arguments":"PRIVATE"}}"#,
            r#"{"type":"tool.execution_complete","data":{"toolCallId":"failed","success":false,"fileEdits":[{"kind":"edit","path":"src/failed.rs"}]}}"#,
        ] {
            feed(&mut acc, line, &mut out);
        }
        assert_eq!(
            acc.changes,
            ["src/good.rs", ".github/skills/review/SKILL.md"]
        );
        let answer = with_changes(&acc, "已复核".into(), false);
        assert!(!answer.contains("PRIVATE"));
        assert!(!answer.contains(".env"));
        assert!(!answer.contains("/private"));
    }

    #[test]
    fn read_only_review_stays_silent_but_real_changes_and_answers_are_reported() {
        let mut acc = Acc {
            saw_tools: true,
            ..Acc::default()
        };
        let silent = "RUMI_LOOP {\"decision\":\"done\"}";
        assert_eq!(with_changes(&acc, silent.into(), true), silent);
        assert!(with_changes(&acc, silent.into(), false).contains("Changes"));
        assert!(with_changes(&acc, format!("new evidence\n{silent}"), true).contains("Changes"));
        acc.changes.push("src/result.rs".into());
        assert!(with_changes(&acc, silent.into(), true).contains("src/result.rs"));
    }
}
