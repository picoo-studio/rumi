//! 工具权限。copilot 每次要跑工具都会来问（`permission.request` /
//! `permission.requested`），这里决定放行还是拒绝。
//!
//! 数据目录没有 `permissions.json` 时与以前一样全部放行。文件在，就只放行
//! `allow` 里的名字或 `*` 模式。文件坏了则全部拒绝，避免写错配置变成全放行。

use std::path::Path;

use serde_json::{json, Value};

pub const FILE_NAME: &str = "permissions.json";

const MAX_BYTES: u64 = 64 * 1024;
const MAX_RULES: usize = 64;
const MAX_RULE_CHARS: usize = 128;
const MAX_STARS: usize = 8;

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

    fn hard_denial(request: &Value) -> Option<String> {
        for command in shell_commands(request) {
            if launches_rumi_tui(&command) {
                return Some("已拒绝 shell：任务执行者不得拉起 TUI（rumi 交互界面）".into());
            }
            if touches_local_hub_restart(&command) {
                return Some("已拒绝 shell：任务执行中禁止本地 hub 重启类命令，避免触碰非官方配置".into());
            }
        }
        None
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
            .any(|value| matches!(value.as_str(), "shell" | "bash" | "powershell" | "exec" | "run"))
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

    fn launches_rumi_tui(command: &str) -> bool {
        let segment = effective_shell_segment(command);
        let tokens = shell_tokens(segment);
        if tokens.is_empty() || tokens[0] != "rumi" {
            return false;
        }
        if tokens
            .iter()
            .any(|token| matches!(token.as_str(), "-h" | "--help" | "-v" | "-V" | "--version"))
        {
            return false;
        }
        let subcommand = first_rumi_subcommand(&tokens);
        !matches!(
            subcommand.as_deref(),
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
                    | "help"
            )
        )
    }

    fn touches_local_hub_restart(command: &str) -> bool {
        let segment = effective_shell_segment(command);
        let tokens = shell_tokens(segment);
        if tokens.is_empty() {
            return false;
        }
        if matches!(tokens[0].as_str(), "kill" | "pkill" | "killall")
            && tokens.iter().any(|token| token.contains("rumi"))
        {
            return true;
        }
        if tokens.iter().any(|token| token.contains("org.rumi.hub")) {
            return true;
        }
        if tokens[0] != "rumi" {
            return false;
        }
        if segment.contains("/reload") || segment.contains("/restart") {
            return true;
        }
        let subcommand = first_rumi_subcommand(&tokens);
        if matches!(subcommand.as_deref(), Some("serve" | "service")) {
            return true;
        }
        subcommand.as_deref() == Some("update")
            && tokens
                .iter()
                .any(|token| token == "--restart-runner" || token == "--restart-hub")
    }

    fn first_rumi_subcommand(tokens: &[String]) -> Option<String> {
        let mut index = 1usize;
        while index < tokens.len() {
            let token = &tokens[index];
            if token == "--" {
                return tokens.get(index + 1).cloned();
            }
            if let Some((flag, _)) = token.split_once('=') {
                if flag.starts_with('-') {
                    index += 1;
                    continue;
                }
            }
            if token.starts_with('-') {
                if matches!(
                    token.as_str(),
                    "--host"
                        | "--port"
                        | "--http-port"
                        | "--http-allow-ip"
                        | "--token"
                        | "--token-file"
                        | "--name"
                        | "--data"
                ) {
                    index += 2;
                } else {
                    index += 1;
                }
                continue;
            }
            return Some(token.clone());
        }
        None
    }

    fn effective_shell_segment(command: &str) -> &str {
        for segment in command.split("&&") {
            let trimmed = segment.trim().trim_matches(';').trim();
            if trimmed.is_empty() || is_shell_prefix(trimmed) {
                continue;
            }
            return trimmed;
        }
        command.trim()
    }

    fn is_shell_prefix(segment: &str) -> bool {
        let first = segment.split_whitespace().next().unwrap_or("").trim();
        match first {
            "cd" | "pushd" | "popd" | "source" | "." => true,
            "export" | "unset" | "set" | "alias" | "ulimit" => true,
            _ if segment.contains('=') && !segment.contains(char::is_whitespace) => true,
            _ => false,
        }
    }

    fn shell_tokens(segment: &str) -> Vec<String> {
        segment
            .split_whitespace()
            .map(|token| {
                token
                    .trim_matches(|ch: char| {
                        matches!(ch, '"' | '\'' | ';' | ',' | '(' | ')' | '[' | ']')
                    })
                    .to_ascii_lowercase()
            })
            .filter(|token| !token.is_empty())
            .collect()
    }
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
}
