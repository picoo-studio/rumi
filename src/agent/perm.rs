//! 工具权限。copilot 每次要跑工具都会来问（`permission.request` /
//! `permission.requested`），这里决定放行还是拒绝。
//!
//! 数据目录没有 `permissions.json` 时与以前一样全部放行。文件在，就只放行
//! `allow` 里的名字或 `*` 模式。文件坏了则全部拒绝，避免写错配置变成全放行。

use std::path::Path;

use serde_json::{json, Value};

pub const FILE_NAME: &str = "permissions.json";
pub(crate) const TASK_ENV: &str = "RUMI_TASK_EXECUTION";

pub(crate) fn in_task_process() -> bool {
    std::env::var_os(TASK_ENV).is_some()
}

pub(crate) fn task_cli_denial(args: &[String]) -> Option<String> {
    let tokens: Vec<_> = std::iter::once("rumi".to_string())
        .chain(args.iter().cloned())
        .collect();
    command_denial(&tokens).map(|message| message.replace(" shell", "命令"))
}

const MAX_BYTES: u64 = 64 * 1024;
const MAX_RULES: usize = 64;
const MAX_RULE_CHARS: usize = 128;
const MAX_STARS: usize = 8;
const LEGACY_AIDE_MCP_TOOLS: [&str; 8] = [
    "list_aide_sessions",
    "get_aide_session",
    "create_aide_session",
    "send_aide_message",
    "answer_aide_question",
    "stop_aide_session",
    "watch_aide_session",
    "unwatch_aide_session",
];

/// 某次工具调用是否放行。自定义工具可以只问名字；copilot 批准路径用 [`reply`]。
pub trait PermissionPolicy {
    fn allow(&self, tool: &str) -> bool;
}

/// 脚手架默认策略：全部允许。没有配置文件时就是它。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Policy {
    AllowAll,
    AllowList {
        patterns: Vec<String>,
    },
    /// 文件在，但读不了或不是约定的形状。拒绝全部。
    Broken {
        message: String,
    },
}

impl PermissionPolicy for Policy {
    fn allow(&self, tool: &str) -> bool {
        match self {
            Policy::AllowAll => true,
            Policy::Broken { .. } => false,
            Policy::AllowList { patterns } => {
                !patterns.is_empty() && expand(tool).iter().any(|key| listed(patterns, key))
            }
        }
    }
}

impl Default for Policy {
    fn default() -> Self {
        Policy::AllowAll
    }
}

pub fn default_policy() -> Policy {
    Policy::AllowAll
}

/// 给人或日志看的当前策略，一行中文。
pub fn describe(policy: &Policy) -> String {
    match policy {
        Policy::AllowAll => "未配置 permissions.json，工具调用全部放行（与以前相同）".into(),
        Policy::AllowList { patterns } if patterns.is_empty() => {
            "permissions.json 允许名单是空的，工具调用全部拒绝".into()
        }
        Policy::AllowList { patterns } => {
            format!("permissions.json 只放行：{}", patterns.join("、"))
        }
        Policy::Broken { message } => {
            format!("permissions.json 无效，工具调用全部拒绝：{message}")
        }
    }
}

/// 读 `{data}/permissions.json`。目录还没定、或文件不存在：全部放行。
pub fn load(dir: Option<&Path>) -> Policy {
    let Some(dir) = dir else {
        return default_policy();
    };
    load_file(&dir.join(FILE_NAME))
}

pub fn load_file(path: &Path) -> Policy {
    match std::fs::metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => default_policy(),
        Err(e) => Policy::Broken {
            message: format!("打不开：{e}"),
        },
        Ok(meta) if meta.is_dir() => Policy::Broken {
            message: "permissions.json 是目录".into(),
        },
        Ok(meta) if meta.len() > MAX_BYTES => Policy::Broken {
            message: "文件超过 64 KiB".into(),
        },
        Ok(_) => match std::fs::read_to_string(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => default_policy(),
            Err(e) => Policy::Broken {
                message: format!("打不开：{e}"),
            },
            Ok(text) => parse_config(&text),
        },
    }
}

/// 一次批准答复。`result` 原样回给 copilot；`denial` 有字时房间和任务要报这句中文。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub result: Value,
    pub denial: Option<String>,
}

/// 看一次权限请求（RPC params，或 `permission.requested` 事件）该不该放行。
pub fn reply(policy: &Policy, request: &Value) -> Reply {
    if let Some(message) = hard_denial(request) {
        return Reply::deny(&message);
    }
    match policy {
        Policy::AllowAll => Reply::allow(),
        Policy::Broken { message } => {
            let seen = inspect(request);
            Reply::deny(&broken_line(message, seen.label.as_deref()))
        }
        Policy::AllowList { patterns } if patterns.is_empty() => {
            let seen = inspect(request);
            Reply::deny(&empty_line(seen.label.as_deref()))
        }
        Policy::AllowList { .. } => {
            let seen = inspect(request);
            if seen.keys.is_empty() {
                return Reply::deny("已拒绝未识别的工具调用：不在 permissions.json 允许名单里");
            }
            if seen.keys.iter().any(|key| policy.allow(key)) {
                return Reply::allow();
            }
            Reply::deny(&not_listed(seen.label.as_deref().unwrap_or("工具调用")))
        }
    }
}

fn hard_denial(request: &Value) -> Option<String> {
    if let Some(message) = legacy_aide_mcp_denial(request) {
        return Some(message);
    }
    for command in shell_commands(request) {
        if let Some(message) = shell_denial(&command, 0) {
            return Some(message);
        }
    }
    None
}

pub(crate) fn legacy_aide_mcp_tool(name: &str) -> Option<&'static str> {
    let normalized = normalize(name).replace("__", "-").replace('/', "-");
    LEGACY_AIDE_MCP_TOOLS
        .iter()
        .copied()
        .find(|tool| normalized == *tool || normalized.ends_with(&format!("-{tool}")))
}

fn legacy_aide_mcp_denial(request: &Value) -> Option<String> {
    let legacy = request_objects(request).iter().find_map(|entry| {
        let map = entry.as_object()?;
        ["toolName", "tool", "mcpToolName"]
            .iter()
            .filter_map(|key| field(map, key))
            .find_map(legacy_aide_mcp_tool)
    })?;
    Some(format!(
        "已拒绝 MCP 工具 {legacy}：AIDE 已切流到 rumi 原生工具（rumi aide create/send/show/answer/stop）"
    ))
}

fn shell_denial(command: &str, depth: usize) -> Option<String> {
    if depth > 8 {
        return Some("已拒绝 shell：嵌套过深，无法核对 TUI/Hub 硬约束".into());
    }
    let Some(commands) = shell_tokens(command) else {
        return Some("已拒绝 shell：引号或转义不完整，无法核对 TUI/Hub 硬约束".into());
    };
    for tokens in commands {
        let tokens = unwrapped_command(&tokens);
        if let Some(message) = command_denial(tokens) {
            return Some(message);
        }
        if tokens.first().is_some_and(|token| {
            matches!(command_name(token), "sh" | "bash" | "zsh" | "dash" | "ksh")
        }) {
            if let Some(index) = tokens.iter().position(|token| {
                token.starts_with('-') && !token.starts_with("--") && token[1..].contains('c')
            }) {
                if let Some(script) = tokens.get(index + 1) {
                    if let Some(message) = shell_denial(script, depth + 1) {
                        return Some(message);
                    }
                }
            }
        }
    }
    None
}

fn command_denial(tokens: &[String]) -> Option<String> {
    if launches_rumi_tui(tokens) {
        return Some("已拒绝 shell：任务执行者不得拉起 TUI（rumi 交互界面）".into());
    }
    if touches_local_hub_restart(tokens) {
        return Some("已拒绝 shell：任务执行中禁止本地 hub 重启类命令，避免触碰非官方配置".into());
    }
    if let Some(command) = tokens.first().map(|token| command_name(token)) {
        if matches!(command, "pkill" | "killall") {
            return Some(
                "已拒绝 shell：批量停止进程无法排除本地 hub，请使用已核对的非 Hub PID".into(),
            );
        }
        if command == "kill" {
            let targets = match kill_targets(&tokens[1..]) {
                Ok(targets) => targets,
                Err(reason) => return Some(format!("已拒绝 shell：{reason}")),
            };
            if !targets.is_empty() {
                let data = crate::cli::data_dir(None);
                let processes = match crate::client::device::collect_runtime_processes(
                    crate::data_dir().unwrap_or(&data),
                ) {
                    Ok(processes) => processes,
                    Err(error) => {
                        return Some(format!("已拒绝 shell：无法核对本地 Hub 进程：{error}"))
                    }
                };
                if processes
                    .iter()
                    .any(|process| process.role == "hub" && targets.contains(&process.pid))
                {
                    return Some("已拒绝 shell：目标 PID 属于本地 hub，任务执行者不得停止".into());
                }
            }
        }
    }
    None
}

fn kill_targets(args: &[String]) -> Result<Vec<u32>, &'static str> {
    if matches!(
        args.first().map(String::as_str),
        Some("-l" | "-L" | "--help")
    ) {
        return Ok(Vec::new());
    }
    let mut targets = Vec::new();
    let mut args = args.iter().peekable();
    if args
        .peek()
        .is_some_and(|arg| matches!(arg.as_str(), "-s" | "-n"))
    {
        args.next();
        args.next().ok_or("kill 缺少信号参数")?;
    } else if args
        .peek()
        .is_some_and(|arg| arg.starts_with('-') && arg.as_str() != "--")
    {
        args.next();
    }
    if args.peek().is_some_and(|arg| arg.as_str() == "--") {
        args.next();
    }
    for arg in args {
        let pid = arg
            .parse::<u32>()
            .map_err(|_| "kill 目标不是确定的单进程 PID，无法排除本地 hub")?;
        if pid == 0 {
            return Err("禁止停止进程组，无法排除本地 hub");
        }
        targets.push(pid);
    }
    if targets.is_empty() {
        return Err("kill 缺少可核对的单进程 PID");
    }
    Ok(targets)
}

fn shell_commands(value: &Value) -> Vec<String> {
    let mut commands = Vec::new();
    for obj in request_objects(value) {
        let Some(map) = obj.as_object() else {
            continue;
        };
        if !is_shell_request(map) {
            continue;
        }
        if let Some(command) = command_from_map(map) {
            commands.push(command.to_string());
        }
    }
    commands
}

fn is_shell_request(map: &serde_json::Map<String, Value>) -> bool {
    let kind = field(map, "kind");
    let tool = field(map, "toolName")
        .or_else(|| field(map, "tool"))
        .or_else(|| field(map, "mcpToolName"));
    [kind, tool]
        .into_iter()
        .flatten()
        .map(normalize)
        .any(|value| {
            matches!(
                value.as_str(),
                "shell" | "bash" | "powershell" | "exec" | "run"
            )
        })
}

fn command_from_map<'a>(map: &'a serde_json::Map<String, Value>) -> Option<&'a str> {
    field(map, "fullCommandText")
        .or_else(|| field(map, "command"))
        .or_else(|| {
            map.get("arguments")
                .and_then(Value::as_object)
                .and_then(|arguments| field(arguments, "command"))
        })
}

fn launches_rumi_tui(tokens: &[String]) -> bool {
    if tokens
        .first()
        .is_none_or(|token| command_name(token) != "rumi")
    {
        return false;
    }
    if rumi_help_flag(tokens)
        || (tokens.len() == 2 && matches!(tokens[1].as_str(), "-V" | "--version"))
    {
        return false;
    }
    let subcommand = first_rumi_subcommand(tokens).map(|index| tokens[index].as_str());
    !matches!(
        subcommand,
        Some(
            "serve"
                | "runner"
                | "update"
                | "upgrade"
                | "evidence"
                | "open"
                | "send"
                | "fix"
                | "aide"
                | "cron"
                | "task"
                | "device"
                | "service"
                | "jobs"
                | "log"
                | "agent"
                | "stats"
                | "prefs"
                | "help"
        )
    )
}

fn touches_local_hub_restart(tokens: &[String]) -> bool {
    if tokens.is_empty() {
        return false;
    }
    if matches!(command_name(&tokens[0]), "kill" | "pkill" | "killall")
        && tokens.iter().any(|token| token.contains("rumi"))
    {
        return true;
    }
    if tokens
        .iter()
        .any(|token| token.contains(crate::service_cli::HUB_LABEL))
    {
        return true;
    }
    if command_name(&tokens[0]) != "rumi" {
        return false;
    }
    if rumi_help_flag(tokens) {
        return false;
    }
    if tokens
        .iter()
        .any(|token| matches!(token.as_str(), "/reload" | "/restart"))
    {
        return true;
    }
    let Some(index) = first_rumi_subcommand(tokens) else {
        return false;
    };
    match tokens[index].as_str() {
        "serve" | "update" => true,
        "service" => tokens.get(index + 1).map(String::as_str) != Some("status"),
        _ => false,
    }
}

fn first_rumi_subcommand(tokens: &[String]) -> Option<usize> {
    let mut index = 1usize;
    while index < tokens.len() {
        let token = &tokens[index];
        if token == "--" {
            return tokens.get(index + 1).map(|_| index + 1);
        }
        if let Some((flag, _)) = token.split_once('=') {
            if flag.starts_with('-') {
                index += 1;
                continue;
            }
        }
        if token.starts_with('-') {
            if rumi_option_takes_value(token) {
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }
        return Some(index);
    }
    None
}

fn rumi_option_takes_value(token: &str) -> bool {
    matches!(
        token,
        "--host"
            | "--port"
            | "--http-port"
            | "--http-allow-ip"
            | "--token"
            | "--token-file"
            | "--name"
            | "--data"
            | "--service"
    )
}

fn rumi_help_flag(tokens: &[String]) -> bool {
    let mut args = tokens.iter().skip(1);
    while let Some(token) = args.next() {
        if rumi_option_takes_value(token) {
            args.next();
        } else if matches!(token.as_str(), "-h" | "--help") {
            return true;
        }
    }
    false
}

fn command_name(token: &str) -> &str {
    token.rsplit(['/', '\\']).next().unwrap_or(token)
}

fn unwrapped_command(mut tokens: &[String]) -> &[String] {
    while let Some(first) = tokens.first() {
        if first.contains('=') && !first.starts_with('-')
            || matches!(command_name(first), "env" | "command" | "exec" | "nohup")
        {
            tokens = &tokens[1..];
        } else {
            break;
        }
    }
    tokens
}

fn shell_tokens(command: &str) -> Option<Vec<Vec<String>>> {
    let mut commands = Vec::new();
    let mut tokens = Vec::new();
    let mut token = String::new();
    let mut quote = None;
    let mut escaped = false;
    let mut started = false;
    for ch in command.chars() {
        if escaped {
            if ch != '\n' {
                token.push(ch);
            }
            escaped = false;
        } else if ch == '\\' && quote != Some('\'') {
            escaped = true;
            started = true;
        } else if quote == Some(ch) {
            quote = None;
        } else if quote.is_some() {
            token.push(ch);
        } else if matches!(ch, '\'' | '"') {
            quote = Some(ch);
            started = true;
        } else if ch.is_whitespace() || matches!(ch, ';' | '&' | '|' | '(' | ')') {
            if started {
                tokens.push(std::mem::take(&mut token));
                started = false;
            }
            if matches!(ch, '\n' | ';' | '&' | '|' | '(' | ')') && !tokens.is_empty() {
                commands.push(std::mem::take(&mut tokens));
            }
        } else {
            token.push(ch);
            started = true;
        }
    }
    if escaped || quote.is_some() {
        return None;
    }
    if started {
        tokens.push(token);
    }
    if !tokens.is_empty() {
        commands.push(tokens);
    }
    Some(commands)
}

impl Reply {
    fn allow() -> Self {
        Self {
            result: json!({"kind": "approve-once"}),
            denial: None,
        }
    }

    fn deny(message: &str) -> Self {
        Self {
            result: json!({"kind": "reject", "feedback": message}),
            denial: Some(message.to_string()),
        }
    }
}

fn not_listed(label: &str) -> String {
    format!("已拒绝 {label}：不在 permissions.json 允许名单里")
}

fn empty_line(label: Option<&str>) -> String {
    format!(
        "已拒绝 {}：permissions.json 允许名单是空的",
        label.unwrap_or("工具调用")
    )
}

fn broken_line(detail: &str, label: Option<&str>) -> String {
    match label {
        Some(label) => format!("已拒绝 {label}：permissions.json 读不了（{detail}）"),
        None => format!("已拒绝工具调用：permissions.json 读不了（{detail}）"),
    }
}

fn parse_config(text: &str) -> Policy {
    let text = text.trim_start_matches('\u{feff}').trim();
    if text.is_empty() {
        return Policy::Broken {
            message: "文件是空的".into(),
        };
    }
    let value: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(_) => {
            return Policy::Broken {
                message: "不是合法的 JSON".into(),
            }
        }
    };
    let allow = if let Some(arr) = value.as_array() {
        arr
    } else if let Some(obj) = value.as_object() {
        match obj.get("allow") {
            Some(v) => match v.as_array() {
                Some(arr) => arr,
                None => {
                    return Policy::Broken {
                        message: "allow 必须是字符串数组".into(),
                    }
                }
            },
            None => {
                return Policy::Broken {
                    message: "缺少 allow 数组".into(),
                }
            }
        }
    } else {
        return Policy::Broken {
            message: "需要 {\"allow\": [...]} 或字符串数组".into(),
        };
    };
    let mut patterns = Vec::new();
    for item in allow {
        let Some(s) = item.as_str() else {
            return Policy::Broken {
                message: "allow 里只能写字符串".into(),
            };
        };
        let s = s.trim();
        if s.is_empty() {
            continue;
        }
        if s.chars().count() > MAX_RULE_CHARS {
            return Policy::Broken {
                message: "单条规则超过 128 个字符".into(),
            };
        }
        if s.chars().filter(|c| *c == '*').count() > MAX_STARS {
            return Policy::Broken {
                message: "单条规则里的 * 太多".into(),
            };
        }
        patterns.push(s.to_string());
    }
    if patterns.len() > MAX_RULES {
        return Policy::Broken {
            message: "allow 超过 64 条".into(),
        };
    }
    Policy::AllowList { patterns }
}

struct Seen {
    label: Option<String>,
    keys: Vec<String>,
}

/// 从请求里抽出可比对的名字。权限种类和常见工具名互认：
/// `shell`/`bash`、`write`/`edit`、`read`/`view`。
fn inspect(value: &Value) -> Seen {
    let mut seen = Seen {
        label: None,
        keys: Vec::new(),
    };
    for obj in request_objects(value) {
        let Some(map) = obj.as_object() else {
            continue;
        };
        let tool = field(map, "toolName")
            .or_else(|| field(map, "tool"))
            .or_else(|| field(map, "mcpToolName"));
        let server = field(map, "serverName");
        let kind = field(map, "kind");
        if seen.label.is_none() {
            seen.label = match (server, tool, kind) {
                (Some(server), Some(tool), _) => Some(format!("{server}/{tool}")),
                (_, Some(tool), _) => Some(tool.to_string()),
                (_, _, Some(kind)) => Some(kind.to_string()),
                _ => None,
            };
        }
        if let Some(tool) = tool {
            push_keys(&mut seen.keys, &expand(tool));
        }
        if let (Some(server), Some(tool)) = (server, tool) {
            push_key(&mut seen.keys, &format!("{server}/{tool}"));
            push_key(&mut seen.keys, &format!("mcp/{server}/{tool}"));
        }
        if let Some(kind) = kind {
            push_keys(&mut seen.keys, &expand(kind));
        }
    }
    seen
}

fn request_objects(value: &Value) -> Vec<&Value> {
    let mut out = Vec::new();
    collect_objects(value, 0, &mut out);
    out
}

fn collect_objects<'a>(value: &'a Value, depth: usize, out: &mut Vec<&'a Value>) {
    if depth > 3 {
        return;
    }
    let Some(obj) = value.as_object() else {
        return;
    };
    out.push(value);
    for key in ["permissionRequest", "request", "data", "params"] {
        if let Some(child) = obj.get(key) {
            collect_objects(child, depth + 1, out);
        }
    }
}

fn field<'a>(map: &'a serde_json::Map<String, Value>, key: &str) -> Option<&'a str> {
    map.get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn expand(name: &str) -> Vec<String> {
    let key = normalize(name);
    if key.is_empty() {
        return Vec::new();
    }
    let aliases: &[&str] = match key.as_str() {
        "shell" | "bash" | "powershell" | "exec" => &["shell", "bash"],
        "write" | "edit" | "patch" | "str_replace" | "apply_patch" | "create" => &["write", "edit"],
        "read" | "view" | "read_file" | "cat" | "open" => &["read", "view"],
        "url" | "web_fetch" | "fetch" => &["url"],
        "mcp" => &["mcp"],
        "custom-tool" | "custom_tool" => &["custom-tool"],
        "memory" => &["memory"],
        "hook" => &["hook"],
        _ => &[],
    };
    let mut keys = vec![key];
    for alias in aliases {
        push_key(&mut keys, alias);
    }
    keys
}

fn push_keys(keys: &mut Vec<String>, more: &[String]) {
    for key in more {
        push_key(keys, key);
    }
}

fn push_key(keys: &mut Vec<String>, raw: &str) {
    let key = normalize(raw);
    if key.is_empty() || keys.iter().any(|k| k == &key) {
        return;
    }
    keys.push(key);
}

fn listed(patterns: &[String], key: &str) -> bool {
    let key = normalize(key);
    patterns
        .iter()
        .any(|pattern| glob_match(&normalize(pattern), &key))
}

fn normalize(s: &str) -> String {
    s.trim().to_ascii_lowercase()
}

fn glob_match(pattern: &str, text: &str) -> bool {
    fn rec(pattern: &[char], text: &[char]) -> bool {
        let mut i = 0;
        let mut j = 0;
        while i < pattern.len() {
            if pattern[i] == '*' {
                while i < pattern.len() && pattern[i] == '*' {
                    i += 1;
                }
                if i == pattern.len() {
                    return true;
                }
                while j <= text.len() {
                    if rec(&pattern[i..], &text[j..]) {
                        return true;
                    }
                    if j == text.len() {
                        return false;
                    }
                    j += 1;
                }
                return false;
            }
            if j == text.len() || pattern[i] != text[j] {
                return false;
            }
            i += 1;
            j += 1;
        }
        j == text.len()
    }
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    rec(&pattern, &text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn allow_all_permits_every_tool() {
        let policy = default_policy();
        assert!(policy.allow("shell"));
        assert!(PermissionPolicy::allow(&policy, "edit"));
        assert!(policy.allow(""));
        assert!(describe(&policy).contains("全部放行"));
    }

    #[test]
    fn missing_file_is_allow_all() {
        let dir = std::env::temp_dir().join(format!("rumi-perm-missing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(load(Some(&dir)), Policy::AllowAll);
        assert_eq!(load(None), Policy::AllowAll);
        let reply = reply(&load(Some(&dir)), &json!({"kind": "shell"}));
        assert_eq!(reply.result["kind"], "approve-once");
        assert!(reply.denial.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn allowlist_matches_kind_alias_and_glob() {
        let policy = parse_config(r#"{"allow":["View","bash","mcp/github/*"],"note":"ignored"}"#);
        assert!(policy.allow("view"));
        assert!(policy.allow("read"));
        assert!(policy.allow("BASH"));
        assert!(policy.allow("shell"));
        assert!(!policy.allow("edit"));
        assert!(!policy.allow("write"));

        let read = reply(&policy, &json!({"kind": "read", "path": "src/main.rs"}));
        assert!(read.denial.is_none());
        assert_eq!(read.result["kind"], "approve-once");

        let shell = reply(
            &policy,
            &json!({"kind": "shell", "fullCommandText": "rm -rf /", "commands": [{"identifier": "rm"}]}),
        );
        assert!(shell.denial.is_none(), "{shell:?}");

        let write = reply(
            &policy,
            &json!({"kind": "write", "fileName": "src/main.rs"}),
        );
        assert_eq!(
            write.denial.as_deref(),
            Some("已拒绝 write：不在 permissions.json 允许名单里")
        );
        assert_eq!(write.result["kind"], "reject");
        assert_eq!(write.result["feedback"], write.denial.as_deref().unwrap());

        let mcp = reply(
            &policy,
            &json!({
                "sessionId": "s",
                "permissionRequest": {
                    "kind": "mcp",
                    "serverName": "GitHub",
                    "toolName": "search_repositories"
                }
            }),
        );
        assert!(mcp.denial.is_none(), "{mcp:?}");

        let other = reply(
            &policy,
            &json!({"kind": "mcp", "serverName": "slack", "toolName": "post"}),
        );
        assert_eq!(
            other.denial.as_deref(),
            Some("已拒绝 slack/post：不在 permissions.json 允许名单里")
        );
    }

    #[test]
    fn event_shape_and_legacy_tool_field() {
        let policy = parse_config(r#"["edit"]"#);
        let event = json!({
            "type": "permission.requested",
            "data": {
                "requestId": "r1",
                "permissionRequest": {"kind": "write", "fileName": "a.rs"}
            }
        });
        assert!(reply(&policy, &event).denial.is_none());
        let bash = json!({"tool": "bash", "toolName": "bash"});
        let denied = reply(&policy, &bash);
        assert!(denied.denial.unwrap().contains("已拒绝 bash"));
    }

    #[test]
    fn empty_list_denies_and_unknown_is_closed() {
        let empty = parse_config(r#"{"allow":["  ",""]}"#);
        assert!(describe(&empty).contains("空的"));
        let denied = reply(&empty, &json!({"kind": "read"}));
        assert_eq!(
            denied.denial.as_deref(),
            Some("已拒绝 read：permissions.json 允许名单是空的")
        );
        let listed = parse_config(r#"{"allow":["read"]}"#);
        let unknown = reply(&listed, &json!({}));
        assert_eq!(
            unknown.denial.as_deref(),
            Some("已拒绝未识别的工具调用：不在 permissions.json 允许名单里")
        );
        assert_eq!(unknown.result["kind"], "reject");
    }

    #[test]
    fn broken_file_denies_with_reason() {
        let dir = std::env::temp_dir().join(format!("rumi-perm-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(FILE_NAME);
        std::fs::write(&path, "{").unwrap();
        let policy = load_file(&path);
        assert!(describe(&policy).contains("不是合法的 JSON"));
        let denied = reply(&policy, &json!({"kind": "shell"}));
        let msg = denied.denial.unwrap();
        assert!(msg.contains("已拒绝 shell"), "{msg}");
        assert!(msg.contains("不是合法的 JSON"), "{msg}");
        assert_eq!(
            parse_config(r#"{"allow":"bash"}"#),
            Policy::Broken {
                message: "allow 必须是字符串数组".into()
            }
        );
        assert_eq!(
            parse_config(r#"{"allow":[1]}"#),
            Policy::Broken {
                message: "allow 里只能写字符串".into()
            }
        );
        assert_eq!(
            parse_config("{}"),
            Policy::Broken {
                message: "缺少 allow 数组".into()
            }
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn star_matches_the_whole_name() {
        let policy = parse_config(r#"{"allow":["*"]}"#);
        assert!(reply(&policy, &json!({"kind": "shell"})).denial.is_none());
        assert!(glob_match("mcp/*", "mcp/github/search"));
        assert!(!glob_match("mcp/*", "mcp"));
        assert!(glob_match("*search*", "search_repositories"));
    }

    #[test]
    fn aide_guard_rejects_all_legacy_names_but_preserves_skill_and_editor_tools() {
        for tool in LEGACY_AIDE_MCP_TOOLS {
            for name in [
                tool.to_string(),
                format!("max-bridge-{tool}"),
                format!("max-bridge/{tool}"),
                format!("mcp__max-bridge__{tool}"),
            ] {
                let denied = reply(
                    &default_policy(),
                    &json!({"kind":"mcp","serverName":"max-bridge","toolName":name}),
                );
                assert!(denied.denial.is_some(), "{name}");
            }
        }
        for name in [
            "rumi_aide",
            "list_skills",
            "upload_skill",
            "switch_iteration_editor",
        ] {
            let allowed = reply(
                &default_policy(),
                &json!({"kind":"mcp","serverName":"max-bridge","toolName":name}),
            );
            assert!(allowed.denial.is_none(), "{name}");
        }
    }

    #[test]
    fn hard_guard_rejects_legacy_aide_mcp_tools() {
        let denied = reply(
            &default_policy(),
            &json!({
                "type":"permission.requested",
                "data":{
                    "permissionRequest":{
                        "kind":"mcp",
                        "serverName":"max-bridge",
                        "toolName":"send_aide_message"
                    }
                }
            }),
        );
        let message = denied.denial.expect("legacy aide MCP tool must be denied");
        assert!(message.contains("send_aide_message"), "{message}");
        assert!(
            message.contains("rumi aide create/send/show/answer/stop"),
            "{message}"
        );
        assert_eq!(denied.result["kind"], "reject");
    }

    #[test]
    fn hard_guard_blocks_rumi_tui_start_in_shell_requests() {
        let denied = reply(
            &default_policy(),
            &json!({"kind":"shell","fullCommandText":"rumi --data /tmp/fictional"}),
        );
        assert_eq!(
            denied.denial.as_deref(),
            Some("已拒绝 shell：任务执行者不得拉起 TUI（rumi 交互界面）")
        );
    }

    #[test]
    fn hard_guard_blocks_local_hub_restart_commands() {
        let denied = reply(
            &default_policy(),
            &json!({"kind":"shell","fullCommandText":"cd /tmp && rumi service install hub --data /tmp/fictional"}),
        );
        assert_eq!(
            denied.denial.as_deref(),
            Some("已拒绝 shell：任务执行中禁止本地 hub 重启类命令，避免触碰非官方配置")
        );
    }

    #[test]
    fn hard_guard_allows_non_interactive_rumi_subcommands() {
        let allowed = reply(
            &default_policy(),
            &json!({"kind":"shell","fullCommandText":"rumi task list --json"}),
        );
        assert!(allowed.denial.is_none(), "{allowed:?}");
    }

    #[test]
    fn hard_guard_checks_each_shell_command_and_absolute_paths() {
        for command in [
            "true && /fiction/bin/rumi",
            "true; /fiction/bin/rumi serve",
            "false || rumi update",
            "printf ok\nrumi --data /fiction/data",
            "printf ok | rumi",
            "env FICTION_MODE=1 command /fiction/bin/rumi --data /fiction/data",
            "/bin/bash --norc -lc 'true && /fiction/bin/rumi'",
            "/bin/zsh -c 'rumi service install hub'",
            "/bin/killall rumi",
            "kill -- -42",
            "kill 0",
            "kill \"$FICTION_PID\"",
        ] {
            let denied = reply(
                &default_policy(),
                &json!({"kind":"shell", "fullCommandText":command}),
            );
            assert!(denied.denial.is_some(), "{command}");
        }
    }

    #[test]
    fn hard_guard_preserves_quoted_arguments_and_read_only_commands() {
        for command in [
            "printf '%s' 'true; rumi'",
            "echo 'rumi serve'",
            "/fiction/bin/rumi task list --json",
            "env FICTION_MODE=1 /fiction/bin/rumi stats",
            "rumi update --help",
            "rumi service status hub",
            "rumi --data /fiction/data service status",
            "git status && cargo build --locked",
        ] {
            let allowed = reply(
                &default_policy(),
                &json!({"kind":"shell", "fullCommandText":command}),
            );
            assert!(allowed.denial.is_none(), "{command}: {allowed:?}");
        }
    }

    #[test]
    fn hard_guard_cli_rejects_task_tui_and_lifecycle_commands_before_startup() {
        for args in [
            vec![],
            vec!["--data", "/fiction/data"],
            vec!["--name", "--help"],
            vec!["--data", "--version"],
            vec!["serve", "--port", "0"],
            vec!["service", "install", "hub"],
            vec!["update"],
        ] {
            let args: Vec<_> = args.into_iter().map(str::to_string).collect();
            assert!(
                task_cli_denial(&args).is_some_and(|message| message.starts_with("已拒绝命令：")),
                "{args:?}"
            );
        }
        for args in [
            vec!["--version"],
            vec!["--help"],
            vec!["task", "list", "--json"],
        ] {
            let args: Vec<_> = args.into_iter().map(str::to_string).collect();
            assert!(task_cli_denial(&args).is_none(), "{args:?}");
        }
    }

    #[test]
    fn hard_guard_resolves_only_explicit_single_process_kill_targets() {
        for (args, expected) in [
            (vec!["-TERM", "420001"], vec![420001]),
            (
                vec!["-s", "TERM", "--", "420001", "420002"],
                vec![420001, 420002],
            ),
            (vec!["-l"], vec![]),
        ] {
            let args: Vec<_> = args.into_iter().map(str::to_string).collect();
            assert_eq!(kill_targets(&args).unwrap(), expected);
        }
        for args in [vec!["0"], vec!["-9", "-420001"], vec!["$FICTION_PID"]] {
            let args: Vec<_> = args.into_iter().map(str::to_string).collect();
            assert!(kill_targets(&args).is_err(), "{args:?}");
        }
    }
}
