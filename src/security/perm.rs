//! 工具权限。执行端每次要跑工具都会来问（`permission.request` /
//! `permission.requested`），这里决定放行还是拒绝。
//!
//! 白名单优先读 `{data}/rumi.config.json` 的 `permissions` 节，没有这一节才读
//! `{data}/permissions.json`。没有配置时会话使用安全默认名单，任务不加名单限制。
//! 有配置时使用对应 lane 的 `allow`，未覆盖时沿用共享 `allow`。无效配置拒绝授权。

use std::path::Path;

use serde_json::{json, Value};

pub const FILE_NAME: &str = crate::config::PERMISSIONS.1;
const TOOL_ROOTS_SECTION: &str = crate::config::TOOL_ROOTS.0;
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

/// 判据随 lane 分档：任务 lane 与会话 lane 都先过黑名单（与本轮之前一字不差）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lane {
    Task,
    Session,
}

impl Lane {
    pub(crate) fn for_turn(kind: &str) -> Self {
        if matches!(
            kind,
            "chat" | "foreground" | crate::agent::llm::RECEIPT_REVIEW
        ) {
            Self::Session
        } else {
            Self::Task
        }
    }

    fn config_key(self) -> &'static str {
        match self {
            Self::Task => "task",
            Self::Session => "session",
        }
    }
}

/// 某次工具调用是否放行。自定义工具可以只问名字；执行端批准路径用 [`reply`]。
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
            Policy::AllowList { patterns, .. } => {
                !patterns.is_empty() && expand(tool).iter().any(|key| listed(patterns, key))
            }
        }
    }
}

impl Policy {
    pub(crate) fn explicitly_allows(&self, key: &str) -> bool {
        let Self::AllowList { patterns } = self else {
            return false;
        };
        let key = normalize(key);
        patterns.iter().any(|pattern| normalize(pattern) == key)
    }

    pub(crate) fn explicitly_allows_mcp_server(&self, server: &str) -> bool {
        let Self::AllowList { patterns } = self else {
            return false;
        };
        let namespace = normalize(&format!("mcp/{server}/"));
        patterns.iter().any(|pattern| {
            !pattern.contains('*')
                && normalize(pattern)
                    .strip_prefix(&namespace)
                    .is_some_and(|tool| !tool.is_empty() && !tool.contains('/'))
        })
    }

    pub(crate) fn may_allow_mcp_server(&self, server: &str) -> bool {
        if self.allow("mcp") {
            return true;
        }
        let Self::AllowList { patterns, .. } = self else {
            return false;
        };
        let namespace = normalize(&format!("mcp/{server}/"));
        patterns.iter().any(|pattern| {
            let pattern = normalize(pattern);
            match pattern.split_once('*') {
                Some((literal, _)) => {
                    literal.starts_with(&namespace) || namespace.starts_with(literal)
                }
                None => pattern.starts_with(&namespace),
            }
        })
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

fn default_for_lane(lane: Lane) -> Policy {
    match lane {
        Lane::Task => default_policy(),
        Lane::Session => Policy::AllowList {
            patterns: ["read", "search", "rumi_task", "rumi_executor", "rumi_cron"]
                .map(str::to_owned)
                .into(),
        },
    }
}

/// 给人或日志看的当前策略，一行中文。
pub fn describe(policy: &Policy) -> String {
    match policy {
        Policy::AllowAll => "不限制工具名称；硬拒规则仍生效".into(),
        Policy::AllowList { patterns, .. } if patterns.is_empty() => {
            "permissions.json 允许名单是空的，工具调用全部拒绝".into()
        }
        Policy::AllowList { patterns } => {
            format!("工具允许名单：{}", patterns.join("、"))
        }
        Policy::Broken { message } => {
            format!("permissions.json 无效，工具调用全部拒绝：{message}")
        }
    }
}

/// 合并配置优先，再读独立文件。缺省保留任务能力，会话使用安全默认名单。
pub fn load(dir: Option<&Path>, lane: Lane) -> Policy {
    let Some(dir) = dir else {
        return default_for_lane(lane);
    };
    // 合并文件里的 permissions 节优先；没有这一节才读单独的 permissions.json。
    if let Some(value) = crate::config::section(dir, crate::config::PERMISSIONS) {
        return section_policy(&value, lane);
    }
    load_file(&dir.join(FILE_NAME), lane)
}

/// 读路径工具（read/search）的额外根目录配置。
///
/// 优先读合并配置里的 `tool_roots` 节；没有再看 `permissions.json` 顶层同名键。
/// 这个配置与 lane allow 判定解耦：写坏只忽略这项，不影响权限策略本身。
pub fn coding_tool_extra_roots(dir: Option<&Path>) -> Vec<String> {
    let Some(dir) = dir else {
        return Vec::new();
    };
    if let Some(value) = crate::config::section(dir, crate::config::TOOL_ROOTS) {
        return parse_tool_roots_section(&value);
    }
    let Ok(text) = std::fs::read_to_string(dir.join(FILE_NAME)) else {
        return Vec::new();
    };
    let Ok(doc) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    let Some(value) = doc.as_object().and_then(|map| map.get(TOOL_ROOTS_SECTION)) else {
        return Vec::new();
    };
    parse_tool_roots_value(value).unwrap_or_default()
}

fn parse_tool_roots_section(value: &Value) -> Vec<String> {
    match parse_tool_roots_value(value) {
        Ok(roots) => roots,
        Err(detail) => {
            crate::config::warn_section_error(
                TOOL_ROOTS_SECTION,
                &format!("{detail}；该节不生效，回落默认根目录"),
            );
            Vec::new()
        }
    }
}

/// task 动作能力面配置键：permissions 节（或旧 permissions.json 顶层）的 `task_actions`。
pub(crate) const TASK_ACTIONS_SECTION: &str = "task_actions";

/// `task_actions` 的三种取值。动作名是否合法由工具层按 action 目录校验。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TaskActionsSetting {
    /// 未配置：默认展示面，运行时保持全量兼容。
    Unset,
    /// `"all"`：整个动作目录都展示。
    All,
    /// 显式名单：展示面与运行时允许面都以它为准。
    Only(Vec<String>),
}

/// 读 task 动作能力面配置。与 lane allow 判定解耦：写坏只告警并回落默认，
/// 不影响工具名单策略（沿用 tool_roots 的先例）。
pub(crate) fn task_actions_setting(dir: Option<&Path>) -> TaskActionsSetting {
    let Some(dir) = dir else {
        return TaskActionsSetting::Unset;
    };
    // 合并文件的 permissions 节优先；有这一节时不再回落旧文件。
    if let Some(value) = crate::config::section(dir, crate::config::PERMISSIONS) {
        return match value.get(TASK_ACTIONS_SECTION) {
            Some(setting) => parse_task_actions(setting),
            None => TaskActionsSetting::Unset,
        };
    }
    let Ok(text) = std::fs::read_to_string(dir.join(FILE_NAME)) else {
        return TaskActionsSetting::Unset;
    };
    let Ok(doc) = serde_json::from_str::<Value>(&text) else {
        return TaskActionsSetting::Unset;
    };
    match doc.get(TASK_ACTIONS_SECTION) {
        Some(setting) => parse_task_actions(setting),
        None => TaskActionsSetting::Unset,
    }
}

fn parse_task_actions(value: &Value) -> TaskActionsSetting {
    if value.as_str() == Some("all") {
        return TaskActionsSetting::All;
    }
    let invalid = |detail: &str| {
        crate::config::warn_section_error(
            "permissions.task_actions",
            &format!("{detail}；回落默认动作面"),
        );
        TaskActionsSetting::Unset
    };
    let Some(items) = value.as_array() else {
        return invalid("需为动作名数组或 \"all\"");
    };
    if items.is_empty() {
        return invalid("不能为空数组；要关闭工具请用 allow 名单");
    }
    let mut names = Vec::new();
    for item in items {
        let Some(name) = item.as_str() else {
            return invalid("数组里只能写动作名字符串");
        };
        let name = name.trim().to_ascii_lowercase();
        if name.is_empty() {
            return invalid("动作名不能为空");
        }
        if !names.contains(&name) {
            names.push(name);
        }
    }
    TaskActionsSetting::Only(names)
}

fn parse_tool_roots_value(value: &Value) -> Result<Vec<String>, String> {
    let Some(values) = value.as_array() else {
        return Err("需为字符串数组".into());
    };
    let mut roots = Vec::new();
    for item in values {
        let Some(path) = item.as_str() else {
            return Err("数组里只能写字符串路径".into());
        };
        let path = path.trim();
        if !path.is_empty() {
            roots.push(path.to_string());
        }
    }
    Ok(roots)
}

/// 合并文件里的 `permissions` 节：形状与 `permissions.json` 一样，坏了的待遇也一样 ——
/// 全部拒绝，避免写错配置变成全放行。报错带上节名，指明是哪一份写错了。
fn section_policy(value: &Value, lane: Lane) -> Policy {
    match resolve_lane_policy(value, lane) {
        Policy::Broken { message } => Policy::Broken {
            message: format!(
                "{} 的 permissions 节（{}）：{message}",
                crate::config::CONFIG_FILE,
                lane.config_key(),
            ),
        },
        policy => policy,
    }
}

fn resolve_lane_policy(value: &Value, lane: Lane) -> Policy {
    if let Some(policy) = obsolete_shell_policy(value) {
        return policy;
    }
    let Some(root) = value.as_object() else {
        return parse_value(value);
    };
    if let Some(key) = root.keys().find(|key| {
        !matches!(
            key.as_str(),
            "allow" | "session" | "task" | TASK_ACTIONS_SECTION
        )
    }) {
        return Policy::Broken {
            message: format!("未知字段 {key}"),
        };
    }
    let key = lane.config_key();
    let Some(config) = root.get(key) else {
        if !root.contains_key("allow") {
            // 只写 task_actions 时工具名单保持各 lane 默认，动作面另行生效。
            if root.contains_key(TASK_ACTIONS_SECTION) {
                return default_for_lane(lane);
            }
            return Policy::Broken {
                message: format!("缺少 {key}.allow 或共享 allow 字符串数组"),
            };
        }
        return parse_value(value);
    };
    let Some(allow) = config
        .as_object()
        .filter(|lane| lane.len() == 1)
        .and_then(|lane| lane.get("allow"))
        .and_then(Value::as_array)
    else {
        return Policy::Broken {
            message: format!("{key} 必须是仅含 allow 字符串数组的对象"),
        };
    };
    parse_allow(allow)
}

fn load_file(path: &Path, lane: Lane) -> Policy {
    match std::fs::metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => default_for_lane(lane),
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
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => default_for_lane(lane),
            Err(e) => Policy::Broken {
                message: format!("打不开：{e}"),
            },
            Ok(text) => parse_config(&text, lane),
        },
    }
}

/// 一次批准答复。`result` 原样回给执行端；`denial` 有字时房间和任务要报这句中文。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub result: Value,
    pub denial: Option<String>,
}

/// 看一次权限请求（RPC params，或 `permission.requested` 事件）该不该放行。
/// 硬拒优先，再检查调用方按 lane 载入的工具名单。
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
        Policy::AllowList { patterns, .. } if patterns.is_empty() => {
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
    for command in shell_commands(request) {
        if let Some(message) = shell_denial(&command, 0) {
            return Some(message);
        }
    }
    None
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
    use crate::cli::{entry_command, EntryCommand};

    if tokens
        .first()
        .is_some_and(|token| command_name(token) == "rumi")
    {
        if let Some(index) = first_rumi_subcommand(tokens) {
            match entry_command(&tokens[index]) {
                Some(EntryCommand::Channel) => {
                    return Some("已拒绝 shell：rumi channel 仅供人工通道维护".into());
                }
                Some(EntryCommand::Config) if !rumi_help_flag(tokens) => {
                    return Some("已拒绝 shell：rumi config 仅供人工配置维护".into());
                }
                Some(EntryCommand::Executor) if !rumi_help_flag(tokens) => {
                    return Some("已拒绝 shell：rumi executor 仅供人工会话维护".into());
                }
                Some(EntryCommand::Notify) if !rumi_help_flag(tokens) => {
                    return Some("已拒绝 shell：rumi notify 仅供人工通知维护".into());
                }
                _ => {}
            }
        }
    }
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
                        return Some(format!("已拒绝 shell：无法核对本地 Hub 进程：{error}"));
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
    first_rumi_subcommand(tokens).is_none_or(|index| {
        let name = tokens[index].as_str();
        !matches!(name, "serve" | "runner") && crate::cli::entry_command(name).is_none()
    })
}

fn touches_local_hub_restart(tokens: &[String]) -> bool {
    use crate::cli::{entry_command, EntryCommand};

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
        .any(|token| token.contains(crate::cli::service::HUB_LABEL))
    {
        return true;
    }
    if command_name(&tokens[0]) != "rumi" {
        return false;
    }
    let index = first_rumi_subcommand(tokens);
    if index.is_some_and(|index| entry_command(&tokens[index]) == Some(EntryCommand::ReloadHub)) {
        return true;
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
    let Some(index) = index else {
        return false;
    };
    match entry_command(&tokens[index]) {
        Some(EntryCommand::Update) => true,
        Some(EntryCommand::Service) => tokens.get(index + 1).map(String::as_str) != Some("status"),
        _ => tokens[index] == "serve",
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

    pub(crate) fn deny(message: &str) -> Self {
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

fn parse_config(text: &str, lane: Lane) -> Policy {
    let text = text.trim_start_matches('\u{feff}').trim();
    if text.is_empty() {
        return Policy::Broken {
            message: "文件是空的".into(),
        };
    }
    match serde_json::from_str::<Value>(text) {
        Ok(value) => {
            // 只写 task_actions 的旧文件：工具名单保持 lane 默认，动作面另行生效。
            if value.as_object().is_some_and(|root| {
                root.contains_key(TASK_ACTIONS_SECTION) && !root.contains_key("allow")
            }) {
                return default_for_lane(lane);
            }
            parse_value(&value)
        }
        Err(_) => Policy::Broken {
            message: "不是合法的 JSON".into(),
        },
    }
}

/// 解析一份配置值：`{\"allow\": [...]}` 或裸数组。来源不同，判法只有这一套。
fn parse_value(value: &Value) -> Policy {
    if let Some(policy) = obsolete_shell_policy(value) {
        return policy;
    }
    let allow = if let Some(arr) = value.as_array() {
        arr
    } else if let Some(obj) = value.as_object() {
        match obj.get("allow") {
            Some(v) => match v.as_array() {
                Some(arr) => arr,
                None => {
                    return Policy::Broken {
                        message: "allow 必须是字符串数组".into(),
                    };
                }
            },
            None => {
                return Policy::Broken {
                    message: "缺少 allow 数组".into(),
                };
            }
        }
    } else {
        return Policy::Broken {
            message: "需要 {\"allow\": [...]} 或字符串数组".into(),
        };
    };
    parse_allow(allow)
}

fn obsolete_shell_policy(value: &Value) -> Option<Policy> {
    value.get("shell").map(|_| Policy::Broken {
        message: "旧 shell 配置已移除，请删除该字段，按需在 allow 数组中显式加入 shell".into(),
    })
}

fn parse_allow(allow: &[Value]) -> Policy {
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

pub(crate) fn custom_tool_name(request: &Value) -> Option<&str> {
    request_objects(request).into_iter().find_map(|value| {
        let map = value.as_object()?;
        if field(map, "kind") != Some("custom-tool")
            || field(map, "serverName").is_some()
            || field(map, "mcpToolName").is_some()
        {
            return None;
        }
        field(map, "toolName")
    })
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
    use std::path::PathBuf;

    #[test]
    fn operator_channel_cannot_be_called_from_task_cli_or_model_shell() {
        let args = ["channel".to_string(), "cron".to_string()];
        assert!(task_cli_denial(&args).unwrap().contains("仅供人工"));
        let request = json!({"toolName":"shell", "arguments":{"command":"rumi channel cron"}});
        assert!(reply(&Policy::AllowAll, &request)
            .denial
            .unwrap()
            .contains("仅供人工"));
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rumi-perm-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    #[test]
    fn task_actions_setting_reads_merged_section_then_legacy_file() {
        let dir = temp_dir("task-actions");
        assert_eq!(task_actions_setting(Some(&dir)), TaskActionsSetting::Unset);
        assert_eq!(task_actions_setting(None), TaskActionsSetting::Unset);
        // 旧文件顶层；trim/小写/去重。
        std::fs::write(
            dir.join(FILE_NAME),
            r#"{"task_actions":[" Show ","show","cancel"]}"#,
        )
        .unwrap();
        assert_eq!(
            task_actions_setting(Some(&dir)),
            TaskActionsSetting::Only(vec!["show".into(), "cancel".into()])
        );
        // 合并文件的 permissions 节优先；有这一节时不再回落旧文件。
        std::fs::write(
            dir.join(crate::config::CONFIG_FILE),
            r#"{"permissions":{"task_actions":"all"}}"#,
        )
        .unwrap();
        assert_eq!(task_actions_setting(Some(&dir)), TaskActionsSetting::All);
        std::fs::write(
            dir.join(crate::config::CONFIG_FILE),
            r#"{"permissions":{"allow":["read"]}}"#,
        )
        .unwrap();
        assert_eq!(task_actions_setting(Some(&dir)), TaskActionsSetting::Unset);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_task_actions_values_fall_back_without_breaking_lane_policy() {
        let dir = temp_dir("task-actions-bad");
        for bad in [
            r#"{"permissions":{"task_actions":[]}}"#,
            r#"{"permissions":{"task_actions":"sometimes"}}"#,
            r#"{"permissions":{"task_actions":[1]}}"#,
            r#"{"permissions":{"task_actions":[""]}}"#,
        ] {
            std::fs::write(dir.join(crate::config::CONFIG_FILE), bad).unwrap();
            assert_eq!(task_actions_setting(Some(&dir)), TaskActionsSetting::Unset, "{bad}");
            // 工具名单策略不受影响：task lane 默认全放行。
            assert_eq!(load(Some(&dir), Lane::Task), Policy::AllowAll, "{bad}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn task_actions_only_config_keeps_lane_defaults() {
        let dir = temp_dir("task-actions-only");
        std::fs::write(
            dir.join(crate::config::CONFIG_FILE),
            r#"{"permissions":{"task_actions":["show"]}}"#,
        )
        .unwrap();
        assert_eq!(load(Some(&dir), Lane::Task), Policy::AllowAll);
        let session = load(Some(&dir), Lane::Session);
        assert!(session.allow("read") && session.allow("rumi_task"));
        assert!(!session.allow("shell"));
        // 旧文件同样形状。
        let legacy = temp_dir("task-actions-only-legacy");
        std::fs::write(legacy.join(FILE_NAME), r#"{"task_actions":["show"]}"#).unwrap();
        assert_eq!(load(Some(&legacy), Lane::Task), Policy::AllowAll);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&legacy);
    }

    /// 合并文件的 permissions 节优先；两处都未配置时使用各 lane 的默认值。
    /// 这一节写坏了照样全部拒绝，报错指到节名。
    #[test]
    fn permissions_section_governs_policy() {
        let dir = temp_dir("section");
        std::fs::write(
            dir.join("rumi.config.json"),
            r#"{"permissions":{"allow":["read","shell"]}}"#,
        )
        .expect("写配置");
        match load(Some(&dir), Lane::Task) {
            Policy::AllowList { patterns } => {
                assert_eq!(patterns.len(), 2);
            }
            _ => panic!("期望读合并文件的 permissions 节"),
        }
        let empty = temp_dir("empty");
        let session = load(Some(&empty), Lane::Session);
        assert!(session.allow("read") && session.allow("rumi_task"));
        assert!(!session.allow("edit") && !session.allow("shell") && !session.allow("rumi_note"));
        assert_eq!(load(Some(&empty), Lane::Task), Policy::AllowAll);
        std::fs::write(
            dir.join("rumi.config.json"),
            r#"{"permissions":{"allow":"不是数组"}}"#,
        )
        .expect("写坏配置");
        match load(Some(&dir), Lane::Task) {
            Policy::Broken { message } => assert!(message.contains("permissions 节"), "{message}"),
            _ => panic!("坏掉的 permissions 节应全部拒绝"),
        }
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&empty);
    }

    #[test]
    fn lane_permissions_override_shared_rules_without_granting_missing_lanes() {
        let dir = temp_dir("lanes");
        let path = dir.join(crate::config::CONFIG_FILE);
        std::fs::write(dir.join(FILE_NAME), r#"["shell"]"#).unwrap();
        let read = |lane| load(Some(&dir), lane);
        for lane in [Lane::Session, Lane::Task] {
            assert!(read(lane).allow("shell"));
        }

        std::fs::write(
            &path,
            r#"{"permissions":{"allow":["write"],"session":{"allow":[]}}}"#,
        )
        .unwrap();
        assert!(!read(Lane::Session).allow("write"));
        assert!(!read(Lane::Session).allow("shell"));
        assert!(read(Lane::Task).allow("write"));
        assert!(!read(Lane::Task).allow("shell"));

        std::fs::write(
            &path,
            r#"{"permissions":{"session":{"allow":["read"]},"task":{"allow":"*"}}}"#,
        )
        .unwrap();
        assert!(read(Lane::Session).allow("read"));
        assert!(matches!(read(Lane::Task), Policy::Broken { message } if message.contains("task")));

        std::fs::write(&path, r#"{"permissions":{"session":{"allow":["read"]}}}"#).unwrap();
        assert!(matches!(read(Lane::Task), Policy::Broken { .. }));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn mcp_catalogs_are_queried_only_for_potentially_authorized_servers() {
        let session = resolve_lane_policy(
            &json!({"session":{"allow":["rumi_note", "mcp/office/read_*"]},"task":{"allow":["mcp"]}}),
            Lane::Session,
        );
        assert!(session.may_allow_mcp_server("office"));
        assert!(!session.may_allow_mcp_server("other"));
        assert!(session.allow("mcp/office/read_doc"));
        assert!(!session.allow("mcp/office/write_doc"));
        assert!(!default_for_lane(Lane::Session).may_allow_mcp_server("office"));
    }

    #[test]
    fn coding_tool_roots_reads_config_section_or_permissions_file() {
        let dir = temp_dir("tool-roots");
        std::fs::write(
            dir.join(FILE_NAME),
            r#"{"allow":["read"],"tool_roots":["~/Desktop","../shared"]}"#,
        )
        .unwrap();
        let from_file = coding_tool_extra_roots(Some(&dir));
        assert_eq!(from_file, vec!["~/Desktop", "../shared"]);

        std::fs::write(
            dir.join(crate::config::CONFIG_FILE),
            r#"{"tool_roots":["/tmp/override"]}"#,
        )
        .unwrap();
        let from_section = coding_tool_extra_roots(Some(&dir));
        assert_eq!(from_section, vec!["/tmp/override"]);

        std::fs::write(
            dir.join(crate::config::CONFIG_FILE),
            r#"{"tool_roots":{"bad":"shape"}}"#,
        )
        .unwrap();
        assert!(coding_tool_extra_roots(Some(&dir)).is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn session_policy() -> Policy {
        parse_value(&json!({"allow": ["read", "shell"]}))
    }

    fn shell_request(command: &str) -> Value {
        json!({"toolName": "shell", "arguments": {"command": command}})
    }

    fn session_denial(policy: &Policy, command: &str) -> Option<String> {
        reply(policy, &shell_request(command)).denial
    }

    #[test]
    fn cli_dispatch_and_permission_checks_share_command_classification() {
        for command in ["rumi prefs", "rumi worktree --help", "rumi service status"] {
            assert!(
                reply(&Policy::AllowAll, &shell_request(command))
                    .denial
                    .is_none(),
                "{command}"
            );
        }
        for (command, reason) in [
            ("rumi --data /tmp", "不得拉起 TUI"),
            ("rumi channel cron", "仅供人工通道维护"),
            ("rumi config migrate", "仅供人工配置维护"),
            ("rumi notify test", "仅供人工通知维护"),
            ("rumi __reload-hub", "禁止本地 hub 重启"),
        ] {
            let denial = reply(&Policy::AllowAll, &shell_request(command))
                .denial
                .unwrap();
            assert!(denial.contains(reason), "{command}: {denial}");
        }
    }

    /// 会话 lane 有 shell 权限时，命令不再按 permissions.shell 的 commands/scripts 白名单逐条校验。
    #[test]
    fn session_shell_allows_commands_without_whitelist_match() {
        let policy = session_policy();
        for command in [
            "git status",
            "git push",
            "git status; rm -rf x",
            "git status > f",
            "bash -c \"git status\"",
            "head /etc/passwd",
        ] {
            assert!(
                session_denial(&policy, command).is_none(),
                "{command} 在会话 lane 应放行"
            );
        }
    }

    /// 会话 lane 与任务 lane 一样，最终只由黑名单与 allow 名单决定，不再做 commands/scripts 子判定。
    #[test]
    fn session_shell_no_longer_rejects_subcommands_by_whitelist() {
        let policy = session_policy();
        assert!(session_denial(&policy, "git push").is_none());
        assert!(session_denial(&policy, "git").is_none());
        assert!(session_denial(&policy, "rm -rf x").is_none());
    }

    /// 串联命令不再因为会话 lane 的白名单而额外被拒。
    #[test]
    fn session_shell_no_longer_rejects_chained_by_whitelist() {
        let policy = session_policy();
        assert!(session_denial(&policy, "git status; rm -rf x").is_none());
        assert!(session_denial(&policy, "git status && rm -rf x").is_none());
        assert!(session_denial(&policy, "git status | sh").is_none());
    }

    /// 反引号与 `$()` 不再由会话 lane 白名单层拦截。
    #[test]
    fn session_shell_no_longer_rejects_command_substitution_by_whitelist() {
        let policy = session_policy();
        assert!(session_denial(&policy, "git status `rm -rf x`").is_none());
        assert!(session_denial(&policy, "git status $(rm -rf x)").is_none());
        assert!(session_denial(&policy, "git log $HOME").is_none());
    }

    /// 重定向与 `<` 不再由会话 lane 白名单层拦截。
    #[test]
    fn session_shell_no_longer_rejects_redirection_by_whitelist() {
        let policy = session_policy();
        assert!(session_denial(&policy, "git status > f").is_none());
        assert!(session_denial(&policy, "git status >> ~/.zshrc").is_none());
        assert!(session_denial(&policy, "head < /etc/passwd").is_none());
    }

    /// 解释器与包装器不再由会话 lane 白名单层额外拒绝。
    #[test]
    fn session_shell_no_longer_rejects_wrappers_by_whitelist() {
        let policy = session_policy();
        for command in [
            "bash -c \"git status\"",
            "sh -c 'git status'",
            "zsh -c 'git status'",
            "env git status",
            "xargs git status",
            "eval git status",
            "sudo git status",
            "nohup git status",
            "find . -exec rm -rf {} ;",
        ] {
            assert!(
                session_denial(&policy, command).is_none(),
                "{command} 在会话 lane 应放行"
            );
        }
        let unclosed = format!("git status {}", '\u{27}');
        assert!(session_denial(&policy, &unclosed).is_some());
    }

    /// 出工作区路径不再由会话 lane 白名单层拒绝（执行层仍会按工具根目录约束）。
    #[test]
    fn session_shell_no_longer_rejects_paths_by_whitelist() {
        let policy = session_policy();
        for command in [
            "head /etc/passwd",
            "head ../other/README.md",
            "head ~/.zshrc",
            "wc --files0-from=/etc/passwd",
        ] {
            assert!(
                session_denial(&policy, command).is_none(),
                "{command} 应放行"
            );
        }
        assert!(session_denial(&policy, "head README.md").is_none());
    }

    /// 同一串命令在任务 lane 照旧放行：白名单只加在会话 lane 上。
    #[test]
    fn task_lane_keeps_todays_behaviour() {
        let policy = session_policy();
        for command in [
            "git push",
            "git status; rm -rf x",
            "git status > f",
            "bash -c \"git status\"",
            "head /etc/passwd",
        ] {
            assert!(
                reply(&policy, &shell_request(command)).denial.is_none(),
                "{command} 在任务 lane 应照旧放行"
            );
        }
        // 黑名单永远优先，两个 lane 都拦。
        assert!(reply(&policy, &shell_request("rumi")).denial.is_some());
        assert!(session_denial(&policy, "rumi").is_some());
    }

    /// 没配 `shell` 子键不再影响会话 lane 的 shell 放行判定。
    #[test]
    fn missing_shell_subkey_still_allows_session_shell() {
        let policy = parse_value(&json!({"allow": ["read", "shell"]}));
        assert!(policy.allow("shell"));
        assert!(reply(&policy, &shell_request("git push")).denial.is_none());
        assert!(session_denial(&policy, "git status").is_none());
        let all = default_policy();
        assert!(all.allow("shell"));
    }

    #[test]
    fn obsolete_shell_config_fails_closed_with_migration_guidance() {
        let dir = temp_dir("obsolete-shell");
        std::fs::write(
            dir.join(FILE_NAME),
            r#"{"allow":["shell"],"shell":{"commands":["git status"]}}"#,
        )
        .unwrap();
        let check = || {
            for lane in [Lane::Session, Lane::Task] {
                let policy = load(Some(&dir), lane);
                assert!(!policy.allow("shell"));
                assert!(describe(&policy).contains("旧 shell 配置已移除"));
            }
        };
        check();
        std::fs::write(
            dir.join(crate::config::CONFIG_FILE),
            r#"{"permissions":{"session":{"allow":["shell"]},"task":{"allow":["shell"]},"shell":{}}}"#,
        )
        .unwrap();
        check();
        std::fs::write(
            dir.join(crate::config::CONFIG_FILE),
            r#"{"permissions":{"session":{"allow":["shell"]},"task":{"allow":[]}}}"#,
        )
        .unwrap();
        assert!(load(Some(&dir), Lane::Session).allow("shell"));
        assert!(!load(Some(&dir), Lane::Task).allow("shell"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
