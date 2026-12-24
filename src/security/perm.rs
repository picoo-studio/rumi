//! 工具权限。执行端每次要跑工具都会来问（`permission.request` /
//! `permission.requested`），这里决定放行还是拒绝。
//!
//! 白名单只读 `{data}/rumi.config.json` 的 `permissions` 节。
//! 没有配置时会话使用安全默认名单，任务不加名单限制。
//! 有配置时使用对应 lane 的 `allow`，未覆盖时沿用共享 `allow`。无效配置拒绝授权。

use std::path::Path;

use serde_json::{json, Value};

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
        if matches!(kind, "chat" | "foreground") {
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
        /// `permissions.<lane>.shell` 的命令前缀规则；非空时 shell 工具照常广告，
        /// 但每次执行前整条命令（拆出的每个子命令）都必须命中其中一条。
        shell: Vec<String>,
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
            Policy::AllowList { patterns, shell } => {
                if patterns.is_empty() {
                    return false;
                }
                if expand(tool).iter().any(|key| listed(patterns, key)) {
                    return true;
                }
                // 配了 shell 命令规则就等于授权 shell 工具本身，命令范围由规则收口。
                !shell.is_empty()
                    && expand(tool)
                        .iter()
                        .any(|key| matches!(key.as_str(), "shell" | "bash"))
            }
        }
    }
}

impl Policy {
    pub(crate) fn explicitly_allows(&self, key: &str) -> bool {
        let Self::AllowList { patterns, .. } = self else {
            return false;
        };
        let key = normalize(key);
        patterns.iter().any(|pattern| normalize(pattern) == key)
    }

    /// 会话 MCP 的服务器门：服务器名必须被字面点名，工具段可以是 `*` 通配
    /// （`mcp/demo/**`、`mcp/demo/read_*`）。服务器段也可以用非空字面前缀加 `*`
    /// 点名（`mcp/mind_**` 放行 `mind_<任意后缀>`，工具段规则不变、可省略）。
    /// `mcp`、`mcp/*`、`mcp/**` 这类没点名服务器的条目不开门。
    pub(crate) fn explicitly_allows_mcp_server(&self, server: &str) -> bool {
        let Self::AllowList { patterns, .. } = self else {
            return false;
        };
        let server = normalize(server);
        let namespace = format!("mcp/{server}/");
        patterns.iter().any(|pattern| {
            let pattern = normalize(pattern);
            if pattern
                .strip_prefix(&namespace)
                .is_some_and(|tool| !tool.is_empty() && !tool.contains('/'))
            {
                return true;
            }
            let Some(rest) = pattern.strip_prefix("mcp/") else {
                return false;
            };
            let (server_pattern, tool) = match rest.split_once('/') {
                Some((server_pattern, tool)) => (server_pattern, Some(tool)),
                None => (rest, None),
            };
            let Some(prefix) = server_pattern.strip_suffix('*') else {
                return false;
            };
            let prefix = prefix.trim_end_matches('*');
            !prefix.is_empty()
                && server.starts_with(prefix)
                && tool.map_or(true, |tool| !tool.is_empty() && !tool.contains('/'))
        })
    }

    /// 会话 MCP 的工具透出：服务器先过 [`Self::explicitly_allows_mcp_server`]，
    /// 再按 `mcp/<服务器>/<工具>` 匹配 allow 名单，`*` 通配与精确条目都可用。
    pub(crate) fn allows_mcp_tool(&self, server: &str, tool: &str) -> bool {
        let Self::AllowList { patterns, .. } = self else {
            return false;
        };
        self.explicitly_allows_mcp_server(server)
            && listed(patterns, &format!("mcp/{server}/{tool}"))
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
            patterns: [
                "rumi_task",
                "rumi_executor",
                "rumi_cron",
                "rumi_skill",
                "rumi_dsbot",
                "rumi_reach",
            ]
            .map(str::to_owned)
            .into(),
            shell: Vec::new(),
        },
    }
}

/// 给人或日志看的当前策略，一行中文。
pub fn describe(policy: &Policy) -> String {
    match policy {
        Policy::AllowAll => "不限制工具名称；硬拒规则仍生效".into(),
        Policy::AllowList { patterns, .. } if patterns.is_empty() => {
            "permissions 允许名单是空的，工具调用全部拒绝".into()
        }
        Policy::AllowList { patterns, shell } => {
            let mut line = format!("工具允许名单：{}", patterns.join("、"));
            if !shell.is_empty() {
                line.push_str(&format!("；shell 仅限命令：{}", shell.join("、")));
            }
            line
        }
        Policy::Broken { message } => {
            format!("permissions 配置无效，工具调用全部拒绝：{message}")
        }
    }
}

/// 只读合并配置的 permissions 节。缺省保留任务能力，会话使用安全默认名单。
pub fn load(dir: Option<&Path>, lane: Lane) -> Policy {
    let Some(dir) = dir else {
        return default_for_lane(lane);
    };
    match crate::config::section(dir, crate::config::PERMISSIONS) {
        Some(value) => section_policy(&value, lane),
        None => default_for_lane(lane),
    }
}

/// 读路径工具（read/search）的额外根目录配置，只读合并配置里的 `tool_roots` 节。
/// 这个配置与 lane allow 判定解耦：写坏只忽略这项，不影响权限策略本身。
pub fn coding_tool_extra_roots(dir: Option<&Path>) -> Vec<String> {
    let Some(dir) = dir else {
        return Vec::new();
    };
    crate::config::section(dir, crate::config::TOOL_ROOTS)
        .map(|value| parse_tool_roots_section(&value))
        .unwrap_or_default()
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

/// 合并文件里的 `permissions` 节：写坏了全部拒绝，避免写错配置变成全放行。
/// 报错带上节名，指明是哪一份写错了。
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
        !matches!(key.as_str(), "allow" | "session" | "task")
    }) {
        return Policy::Broken {
            message: format!("未知字段 {key}"),
        };
    }
    let key = lane.config_key();
    let Some(config) = root.get(key) else {
        if !root.contains_key("allow") {
            return Policy::Broken {
                message: format!("缺少 {key}.allow 或共享 allow 字符串数组"),
            };
        }
        return parse_value(value);
    };
    let Some(config) = config.as_object() else {
        return Policy::Broken {
            message: format!("{key} 必须是仅含 allow 与可选 shell 的对象"),
        };
    };
    if let Some(unknown) = config
        .keys()
        .find(|name| !matches!(name.as_str(), "allow" | "shell"))
    {
        return Policy::Broken {
            message: format!("{key} 有未知字段 {unknown}"),
        };
    }
    let Some(allow) = config.get("allow").and_then(Value::as_array) else {
        return Policy::Broken {
            message: format!("{key}.allow 必须是字符串数组"),
        };
    };
    let shell = match config.get("shell") {
        None => Vec::new(),
        Some(value) => match parse_shell_rules(value) {
            Ok(rules) => rules,
            Err(message) => {
                return Policy::Broken {
                    message: format!("{key}.shell：{message}"),
                }
            }
        },
    };
    parse_allow_with(allow, shell)
}

/// `permissions.<lane>.shell`：命令前缀规则数组。规则按空白切成 token，逐 token
/// 用 `*` 通配；第一个 token 比命令名（去掉目录前缀）。写坏就整节拒绝。
fn parse_shell_rules(value: &Value) -> Result<Vec<String>, String> {
    let Some(items) = value.as_array() else {
        return Err("必须是命令前缀字符串数组，如 [\"dws\"]".into());
    };
    let mut rules = Vec::new();
    for item in items {
        let Some(text) = item.as_str() else {
            return Err("数组里只能写字符串".into());
        };
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        if text.chars().count() > MAX_RULE_CHARS {
            return Err("单条规则超过 128 个字符".into());
        }
        if text.chars().filter(|c| *c == '*').count() > MAX_STARS {
            return Err("单条规则里的 * 太多".into());
        }
        rules.push(text.to_string());
    }
    if rules.len() > MAX_RULES {
        return Err("shell 规则超过 64 条".into());
    }
    Ok(rules)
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
        Policy::AllowList { shell, .. } => {
            let seen = inspect(request);
            if seen.keys.is_empty() {
                return Reply::deny("已拒绝未识别的工具调用：不在 permissions 允许名单里");
            }
            if !seen.keys.iter().any(|key| policy.allow(key)) {
                return Reply::deny(&not_listed(seen.label.as_deref().unwrap_or("工具调用")));
            }
            if !shell.is_empty() {
                if let Some(message) = shell_rule_denial(request, shell) {
                    return Reply::deny(&message);
                }
            }
            Reply::allow()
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
    // 尾部重定向不是子命令/参数；管道段已由 shell_tokens 拆开，不会出现在这里。
    let tokens = without_redirections(tokens);
    let tokens = tokens.as_slice();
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

/// 去掉重定向操作符及其目标，保留命令本体：`2>`、`> file`、`2>/dev/null`
/// 整体丢弃；`--version>out` 这类粘连形式保留重定向前的前缀。
fn without_redirections(tokens: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut iter = tokens.iter();
    while let Some(token) = iter.next() {
        let Some(pos) = token.find(['>', '<']) else {
            out.push(token.clone());
            continue;
        };
        let (prefix, op) = token.split_at(pos);
        // 前缀为空或纯 fd 数字（如 `2>`）时整个 token 都是重定向的一部分。
        if !prefix.is_empty() && !prefix.chars().all(|c| c.is_ascii_digit()) {
            out.push(prefix.to_string());
        }
        // 操作符后未粘连目标（如 `>` 或 `2>`）：下一个 token 是目标，跳过。
        if op.trim_matches(['>', '<', '&']).is_empty() {
            iter.next();
        }
    }
    out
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
    let mut commands: Vec<Vec<String>> = Vec::new();
    let mut tokens: Vec<String> = Vec::new();
    let mut token = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut started = false;
    // 本行登记的 heredoc：(定界符, 定界符带引号, <<- 去制表符)。
    let mut pending: Vec<(String, bool, bool)> = Vec::new();
    let mut lines = command.split_inclusive('\n');
    while let Some(line) = lines.next() {
        let chars: Vec<char> = line.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            let ch = chars[i];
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
            } else if ch == '<'
                && chars.get(i + 1) == Some(&'<')
                && chars.get(i + 2) != Some(&'<')
            {
                // heredoc 操作符：正文是喂给命令的数据，不是 shell 源码，
                // 不按 shell 引号分词（否则写文件的 heredoc 会被误判引号不完整）。
                i += 2;
                let mut strip_tabs = false;
                if chars.get(i) == Some(&'-') {
                    strip_tabs = true;
                    i += 1;
                }
                while matches!(chars.get(i), Some(' ') | Some('\t')) {
                    i += 1;
                }
                let mut delim = String::new();
                let mut quoted = false;
                let mut dquote: Option<char> = None;
                while let Some(&c) = chars.get(i) {
                    if c == '\n' {
                        break;
                    }
                    if let Some(q) = dquote {
                        if c == q {
                            dquote = None;
                        } else {
                            delim.push(c);
                        }
                    } else if matches!(c, '\'' | '"') {
                        dquote = Some(c);
                        quoted = true;
                    } else if c == '\\' {
                        match chars.get(i + 1) {
                            Some(&n) if n != '\n' => {
                                delim.push(n);
                                i += 1;
                                quoted = true;
                            }
                            _ => return None,
                        }
                    } else if c.is_whitespace() || matches!(c, ';' | '&' | '|' | '(' | ')' | '<' | '>')
                    {
                        break;
                    } else {
                        delim.push(c);
                    }
                    i += 1;
                }
                if delim.is_empty() || dquote.is_some() {
                    return None;
                }
                pending.push((delim, quoted, strip_tabs));
                started = true;
                continue;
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
            i += 1;
        }
        // 行尾消化 heredoc 正文：直到定界符行。未终止＝不完整的命令，拒。
        if !pending.is_empty() && quote.is_none() && !escaped {
            for (delim, quoted, strip_tabs) in pending.drain(..) {
                let mut body = String::new();
                let mut terminated = false;
                for body_line in lines.by_ref() {
                    let candidate = if strip_tabs {
                        body_line.trim_start_matches('\t')
                    } else {
                        body_line
                    };
                    if candidate.trim_end_matches(['\n', '\r']) == delim {
                        terminated = true;
                        break;
                    }
                    body.push_str(body_line);
                }
                if !terminated {
                    return None;
                }
                if !quoted {
                    // 未引号定界符的正文仍做命令替换：替换片段照过硬约束。
                    for fragment in substitution_fragments(&body)? {
                        commands.extend(shell_tokens(&fragment)?);
                    }
                }
            }
        }
    }
    if escaped || quote.is_some() || !pending.is_empty() {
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

/// 提取 heredoc 正文里的命令替换片段（`$(…)` 配平括号、反引号对）。
/// 提取不了（不配平）就返回 None，由调用方 fail-closed。
fn substitution_fragments(body: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = body.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '$' && chars.get(i + 1) == Some(&'(') {
            let start = i + 2;
            let mut depth = 1;
            let mut j = start;
            while j < chars.len() && depth > 0 {
                match chars[j] {
                    '(' => depth += 1,
                    ')' => depth -= 1,
                    _ => {}
                }
                j += 1;
            }
            if depth != 0 {
                return None;
            }
            out.push(chars[start..j - 1].iter().collect());
            i = j;
        } else if chars[i] == '`' {
            let start = i + 1;
            let mut j = start;
            while j < chars.len() && chars[j] != '`' {
                if chars[j] == '\\' {
                    j += 1;
                }
                j += 1;
            }
            if j >= chars.len() {
                return None;
            }
            out.push(chars[start..j].iter().collect());
            i = j + 1;
        } else {
            i += 1;
        }
    }
    Some(out)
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
    format!("已拒绝 {label}：不在 permissions 允许名单里")
}

fn empty_line(label: Option<&str>) -> String {
    format!(
        "已拒绝 {}：permissions 允许名单是空的",
        label.unwrap_or("工具调用")
    )
}

fn broken_line(detail: &str, label: Option<&str>) -> String {
    match label {
        Some(label) => format!("已拒绝 {label}：permissions 配置无效（{detail}）"),
        None => format!("已拒绝工具调用：permissions 配置无效（{detail}）"),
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
    parse_allow_with(allow, Vec::new())
}

fn parse_allow_with(allow: &[Value], shell: Vec<String>) -> Policy {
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
    Policy::AllowList { patterns, shell }
}

/// 配了 `permissions.<lane>.shell` 时的命令核对：整条命令拆出的每个子命令
/// （含 `sh -c` 嵌套、命令替换、管道与分号）都要命中一条规则，否则拒绝。
fn shell_rule_denial(request: &Value, rules: &[String]) -> Option<String> {
    for command in shell_commands(request) {
        if let Some(message) = command_rule_denial(&command, rules, 0) {
            return Some(message);
        }
    }
    None
}

fn command_rule_denial(command: &str, rules: &[String], depth: usize) -> Option<String> {
    if depth > 8 {
        return Some("已拒绝 shell：嵌套过深，无法核对 permissions 的 shell 规则".into());
    }
    let Some(commands) = shell_tokens(command) else {
        return Some("已拒绝 shell：引号或转义不完整，无法核对 permissions 的 shell 规则".into());
    };
    for tokens in commands {
        let tokens = unwrapped_command(&tokens);
        if !rules.iter().any(|rule| rule_matches(rule, tokens)) {
            let listed = rules.iter().take(5).cloned().collect::<Vec<_>>().join("、");
            return Some(format!(
                "已拒绝 shell：{} 不在 permissions 的 shell 规则里（允许：{listed}{}）",
                tokens.join(" "),
                if rules.len() > 5 { "…" } else { "" }
            ));
        }
        if tokens.first().is_some_and(|token| {
            matches!(command_name(token), "sh" | "bash" | "zsh" | "dash" | "ksh")
        }) {
            if let Some(index) = tokens.iter().position(|token| {
                token.starts_with('-') && !token.starts_with("--") && token[1..].contains('c')
            }) {
                if let Some(script) = tokens.get(index + 1) {
                    if let Some(message) = command_rule_denial(script, rules, depth + 1) {
                        return Some(message);
                    }
                }
            }
        }
    }
    None
}

/// 一条规则是一个命令前缀：按空白切成 token，逐 token 用 `*` 通配，
/// 第一个 token 比命令名（去掉目录前缀），规则比命令短即视为前缀命中。
fn rule_matches(rule: &str, tokens: &[String]) -> bool {
    let parts: Vec<&str> = rule.split_whitespace().collect();
    if parts.is_empty() || parts.len() > tokens.len() {
        return false;
    }
    parts.iter().enumerate().all(|(index, part)| {
        let token = if index == 0 {
            command_name(&tokens[0])
        } else {
            tokens[index].as_str()
        };
        glob_match(part, token)
    })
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
            Policy::AllowList { patterns, .. } => {
                assert_eq!(patterns.len(), 2);
            }
            _ => panic!("期望读合并文件的 permissions 节"),
        }
        let empty = temp_dir("empty");
        let session = load(Some(&empty), Lane::Session);
        assert!(!session.allow("read") && !session.allow("search"));
        assert!(session.allow("rumi_task"));
        assert!(session.allow("rumi_skill"));
        assert!(!session.allow("edit") && !session.allow("shell") && !session.allow("rumi_note"));
        assert_eq!(load(Some(&empty), Lane::Task), Policy::AllowAll);
        // 独立的 permissions.json 已不再是配置来源，写了也不生效。
        std::fs::write(empty.join("permissions.json"), r#"{"allow":["shell"]}"#).unwrap();
        assert!(!load(Some(&empty), Lane::Session).allow("shell"));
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
        std::fs::write(&path, r#"{"permissions":{"allow":["shell"]}}"#).unwrap();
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
    fn session_mcp_allow_accepts_server_wildcards_and_keeps_exact_entries() {
        let session = resolve_lane_policy(
            &json!({"session":{"allow":[
                "mcp/demo/**",
                "mcp/copilot/**",
                "mcp/chrome-script/active_tab",
                "mcp/dws/**",
            ]}}),
            Lane::Session,
        );
        for server in ["demo", "copilot", "chrome-script", "dws"] {
            assert!(session.explicitly_allows_mcp_server(server), "{server}");
            assert!(session.may_allow_mcp_server(server), "{server}");
        }
        assert!(session.allows_mcp_tool("demo", "list_sessions"));
        assert!(session.allows_mcp_tool("copilot", "ask"));
        assert!(session.allows_mcp_tool("dws", "send_message"));
        assert!(session.allows_mcp_tool("chrome-script", "active_tab"));
        assert!(!session.allows_mcp_tool("chrome-script", "evaluate"));
        assert!(!session.explicitly_allows_mcp_server("mind"));
        assert!(!session.allows_mcp_tool("mind", "search_knowledge"));
        // 透出与执行期判定共用同一份名单。
        assert!(session.allow("mcp/demo/list_sessions"));
        assert!(!session.allow("mcp/chrome-script/evaluate"));
    }

    #[test]
    fn session_mcp_wildcards_still_require_a_named_server() {
        for entry in ["mcp", "mcp/*", "mcp/**", "mcp/*/read_doc"] {
            let session =
                resolve_lane_policy(&json!({"session":{"allow":[entry]}}), Lane::Session);
            assert!(!session.explicitly_allows_mcp_server("demo"), "{entry}");
            assert!(!session.allows_mcp_tool("demo", "read_doc"), "{entry}");
        }
        let session = resolve_lane_policy(
            &json!({"session":{"allow":[" mcp/DEMO/read_* "]}}),
            Lane::Session,
        );
        assert!(session.explicitly_allows_mcp_server("demo"));
        assert!(session.allows_mcp_tool("demo", "read_doc"));
        assert!(!session.allows_mcp_tool("demo", "write_doc"));
        assert!(!session.allows_mcp_tool("other", "read_doc"));
        assert!(!default_for_lane(Lane::Session).allows_mcp_tool("demo", "read_doc"));
        assert!(!Policy::AllowAll.allows_mcp_tool("demo", "read_doc"));
        assert!(!Policy::Broken {
            message: "写坏了".into()
        }
        .allows_mcp_tool("demo", "read_doc"));
    }

    #[test]
    fn session_mcp_server_prefix_wildcard_admits_matching_servers() {
        let server = "mind_7e561e46-6470-4744-b425-cfc165da49cd";
        let session =
            resolve_lane_policy(&json!({"session":{"allow":["mcp/mind_**"]}}), Lane::Session);
        assert!(session.explicitly_allows_mcp_server(server));
        assert!(session.may_allow_mcp_server(server));
        assert!(session.allows_mcp_tool(server, "search_knowledge"));
        // 透出与执行期判定共用同一份名单。
        assert!(session.allow(&format!("mcp/{server}/search_knowledge")));
        for other in ["mind", "demo", "other_7e561e46"] {
            assert!(!session.explicitly_allows_mcp_server(other), "{other}");
            assert!(!session.allows_mcp_tool(other, "search_knowledge"), "{other}");
        }

        // 前缀通配加通配工具段：工具段规则保持不变。
        let session = resolve_lane_policy(
            &json!({"session":{"allow":[" mcp/MIND_*/read_* "]}}),
            Lane::Session,
        );
        assert!(session.explicitly_allows_mcp_server(server));
        assert!(session.may_allow_mcp_server(server));
        assert!(session.allows_mcp_tool(server, "read_doc"));
        assert!(!session.allows_mcp_tool(server, "write_doc"));
        assert!(!session.explicitly_allows_mcp_server("mind"));

        // 空前缀（未点名服务器）仍不开门，前缀通配不豁免这条边界。
        for entry in ["mcp", "mcp/*", "mcp/**"] {
            let session =
                resolve_lane_policy(&json!({"session":{"allow":[entry]}}), Lane::Session);
            assert!(!session.explicitly_allows_mcp_server(server), "{entry}");
            assert!(!session.allows_mcp_tool(server, "search_knowledge"), "{entry}");
        }
    }

    #[test]
    fn coding_tool_roots_reads_config_section_only() {
        let dir = temp_dir("tool-roots");
        // 独立 permissions.json 里的 tool_roots 不再生效。
        std::fs::write(
            dir.join("permissions.json"),
            r#"{"allow":["read"],"tool_roots":["~/Desktop","../shared"]}"#,
        )
        .unwrap();
        assert!(coding_tool_extra_roots(Some(&dir)).is_empty());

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

    /// 只读版本查询带尾部重定向/管道不是 TUI 启动：判定只看命令本体。
    #[test]
    fn version_query_with_redirection_or_pipe_is_not_tui_launch() {
        for command in [
            "rumi --version 2>&1 | head -3",
            "rumi -V 2>&1 | head -3",
            "rumi --version > /tmp/rumi-version.txt",
            "rumi --version 2>/dev/null",
        ] {
            assert!(
                session_denial(&Policy::AllowAll, command).is_none(),
                "{command}"
            );
        }
    }

    /// 裸 rumi（含带重定向/管道的裸 rumi）仍须按 TUI 启动拦截。
    #[test]
    fn bare_rumi_with_redirection_or_pipe_still_launches_tui() {
        for command in ["rumi", "rumi 2>&1 | head -3", "rumi > /tmp/rumi-out.txt"] {
            let denial = session_denial(&Policy::AllowAll, command).unwrap();
            assert!(denial.contains("不得拉起 TUI"), "{command}: {denial}");
        }
    }

    /// heredoc 正文是喂给命令的数据，不是 shell 源码：写整份 Rust 文件
    /// （含生命周期 `'a`、字符字面量、中文引号）不再被误判「引号不完整」。
    #[test]
    fn quoted_heredoc_body_is_data_not_shell() {
        let command = "cd /tmp/worktree && cat > src/ledger/task/record.rs <<'EOF'\n\
             fn keep<'a>(s: &'a str) -> &'a str { s }\n\
             let tick = '`';\n\
             pub const NOTE: &str = \"证据回写失败：\";\n\
             // it's fine, quotes are data here\n\
             EOF\n\
             echo written; wc -l src/ledger/task/record.rs";
        assert!(session_denial(&Policy::AllowAll, command).is_none(), "{command}");
    }

    /// heredoc 正文里出现 TUI 拉起字样也只是数据，不执行。
    #[test]
    fn heredoc_body_hiding_tui_launch_is_still_data() {
        let command = "cat <<'EOF'\nrumi --data /tmp\nrumi channel cron\nEOF";
        assert!(session_denial(&Policy::AllowAll, command).is_none());
    }

    /// 未引号定界符的正文会做命令替换：替换片段仍须过硬约束。
    #[test]
    fn unquoted_heredoc_substitution_still_checked() {
        let command = "cat <<EOF\n$(rumi --data /tmp)\nEOF";
        assert!(session_denial(&Policy::AllowAll, command)
            .unwrap()
            .contains("不得拉起 TUI"));
        let command = "cat <<EOF\n`rumi channel cron`\nEOF";
        assert!(session_denial(&Policy::AllowAll, command)
            .unwrap()
            .contains("仅供人工"));
        // 无替换的未引号 heredoc 照常放行。
        let command = "cat <<EOF\nplain $VAR text\nEOF";
        assert!(session_denial(&Policy::AllowAll, command).is_none());
    }

    #[test]
    fn heredoc_strip_tabs_and_termination() {
        // <<- 允许制表符缩进的定界符。
        let command = "cat <<-EOF\n\tbody 'a\n\tEOF";
        assert!(session_denial(&Policy::AllowAll, command).is_none());
        // 未终止的 heredoc 仍按不完整拒绝。
        let command = "cat <<'EOF'\nbody without terminator";
        assert!(session_denial(&Policy::AllowAll, command)
            .unwrap()
            .contains("引号或转义不完整"));
        // heredoc 之后的命令照常核对。
        let command = "cat <<'EOF'\nx\nEOF\nrumi --data /tmp";
        assert!(session_denial(&Policy::AllowAll, command)
            .unwrap()
            .contains("不得拉起 TUI"));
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

    /// `permissions.<lane>.shell` 是命令前缀规则：shell 工具照常广告，
    /// 但每次执行的每个子命令都要命中规则，规则优先于 allow 里的裸 `shell`。
    #[test]
    fn lane_shell_rules_open_shell_and_confine_commands() {
        let session = resolve_lane_policy(
            &json!({"session":{"allow":["read"],"shell":["dws","git status"]}}),
            Lane::Session,
        );
        assert!(session.allow("shell"), "配了规则就该广告 shell 工具");
        assert!(session.allow("read") && !session.allow("write"));
        for command in [
            "dws chat send --to me --text hi",
            "/usr/local/bin/dws doc read abc",
            "git status",
            "dws chat send x && dws contact list",
        ] {
            assert!(
                reply(&session, &shell_request(command)).denial.is_none(),
                "{command} 应放行"
            );
        }
        for command in [
            "git push",
            "rm -rf x",
            "dws chat send x; rm -rf x",
            "dws chat send x && git push",
            "bash -c \"git push\"",
            "dws chat send $(git push)",
            "env git push",
            "sudo dws chat send x",
        ] {
            let denial = reply(&session, &shell_request(command)).denial.unwrap();
            assert!(denial.contains("shell 规则"), "{command}: {denial}");
        }
        // 硬拒黑名单仍先于规则。
        assert!(reply(&session, &shell_request("dws x; rumi channel cron"))
            .denial
            .unwrap()
            .contains("仅供人工"));
        // 引号不完整照样 fail-closed。
        assert!(reply(&session, &shell_request("dws chat send 'x"))
            .denial
            .unwrap()
            .contains("引号或转义不完整"));
        // 规则比 allow 里的裸 shell 更严。
        let both = resolve_lane_policy(
            &json!({"session":{"allow":["shell"],"shell":["dws"]}}),
            Lane::Session,
        );
        assert!(reply(&both, &shell_request("git push")).denial.is_some());
        // 规则只作用于本 lane。
        let task = resolve_lane_policy(
            &json!({"session":{"allow":["read"],"shell":["dws"]},"task":{"allow":["shell"]}}),
            Lane::Task,
        );
        assert!(reply(&task, &shell_request("git push")).denial.is_none());
    }

    /// 通配 token 与写坏的 `shell` 规则。
    #[test]
    fn lane_shell_rules_take_globs_and_fail_closed_when_malformed() {
        let session = resolve_lane_policy(
            &json!({"session":{"allow":["read"],"shell":["dws * --json","rumi-*"]}}),
            Lane::Session,
        );
        assert!(reply(&session, &shell_request("dws chat --json"))
            .denial
            .is_none());
        assert!(reply(&session, &shell_request("dws chat")).denial.is_some());
        assert!(reply(&session, &shell_request("rumi-task list"))
            .denial
            .is_none());

        for bad in [
            json!({"session":{"allow":["read"],"shell":{"commands":["git status"]}}}),
            json!({"session":{"allow":["read"],"shell":["dws",1]}}),
            json!({"session":{"allow":["read"],"shell":"dws"}}),
            json!({"session":{"allow":["read"],"shell":["dws"],"extra":[]}}),
        ] {
            let policy = resolve_lane_policy(&bad, Lane::Session);
            assert!(
                matches!(policy, Policy::Broken { .. }),
                "{bad} 写坏应整节拒绝"
            );
            assert!(!policy.allow("shell"));
        }
    }

    #[test]
    fn obsolete_shell_config_fails_closed_with_migration_guidance() {
        let dir = temp_dir("obsolete-shell");
        std::fs::write(
            dir.join(crate::config::CONFIG_FILE),
            r#"{"permissions":{"allow":["shell"],"shell":{"commands":["git status"]}}}"#,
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
