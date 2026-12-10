use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::OnceLock;
use std::time::Duration;

use reqwest::header::{HeaderName, HeaderValue};
use rig_core::message::ToolName;
use rig_core::tool::DynamicTool;
use rig_rmcp::rmcp::transport::{
    which_command, ConfigureCommandExt, StreamableHttpClientTransport, TokioChildProcess,
};
use rig_rmcp::rmcp::ServiceExt;
use serde::Deserialize;

use crate::security::perm::PermissionPolicy;

static CACHE: OnceLock<tokio::sync::Mutex<BTreeMap<String, Loaded>>> = OnceLock::new();
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_millis(5000);
const DEFAULT_LIST_TOOLS_TIMEOUT: Duration = Duration::from_millis(5000);
const MIND_READ_TOOL: &str = "get_document";

#[derive(Clone, Default)]
pub(crate) struct Loaded {
    pub(crate) tools: Vec<DynamicTool>,
    pub(crate) connections: Vec<rig_rmcp::McpConnection>,
    pub(crate) warnings: Vec<String>,
    pub(crate) mind_read_tool: Option<ToolName>,
}

#[derive(Debug, Default, Deserialize)]
struct McpConfig {
    #[serde(default, rename = "mcpServers", alias = "servers")]
    servers: BTreeMap<String, ServerConfig>,
}

#[derive(Debug, Default, Deserialize)]
struct ServerConfig {
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    url: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default, rename = "connectTimeoutMs", alias = "connect_timeout_ms")]
    connect_timeout_ms: Option<u64>,
    #[serde(
        default,
        rename = "listToolsTimeoutMs",
        alias = "list_tools_timeout_ms"
    )]
    list_tools_timeout_ms: Option<u64>,
    /// 工具白名单：缺省或空列表表示不限制；支持 `*` 通配（含前缀/后缀）。
    #[serde(default, alias = "allowedTools", alias = "allow")]
    tools: Option<Vec<String>>,
    enabled: Option<bool>,
    #[serde(default)]
    disabled: bool,
}

impl ServerConfig {
    fn stdio_command(&self) -> Option<&str> {
        self.command
            .as_deref()
            .filter(|value| !value.trim().is_empty())
    }

    fn serves_mind(&self) -> bool {
        self.stdio_command().is_none()
            && self
                .url
                .as_deref()
                .and_then(|url| reqwest::Url::parse(url).ok())
                .is_some_and(|url| crate::links::is_mind(&url))
    }

    fn is_disabled(&self) -> bool {
        self.disabled || self.enabled.is_some_and(|enabled| !enabled)
    }

    fn timeouts(&self) -> Result<ServerTimeouts, String> {
        Ok(ServerTimeouts {
            connect: timeout_from_ms(
                self.connect_timeout_ms,
                DEFAULT_CONNECT_TIMEOUT,
                "connectTimeoutMs",
            )?,
            list_tools: timeout_from_ms(
                self.list_tools_timeout_ms,
                DEFAULT_LIST_TOOLS_TIMEOUT,
                "listToolsTimeoutMs",
            )?,
        })
    }
}

struct ServerTimeouts {
    connect: Duration,
    list_tools: Duration,
}

fn timeout_from_ms(ms: Option<u64>, default: Duration, field: &str) -> Result<Duration, String> {
    match ms {
        None => Ok(default),
        Some(0) => Err(format!("{field} 必须大于 0")),
        Some(value) => Ok(Duration::from_millis(value)),
    }
}

pub(crate) async fn load(config: Option<&str>) -> Loaded {
    let Some(config) = config.filter(|value| !value.trim().is_empty()) else {
        return Loaded::default();
    };
    let policy = crate::security::perm::load(crate::data_dir());
    let key = format!("{config}\n{:?}", policy);
    let cache = CACHE.get_or_init(|| tokio::sync::Mutex::new(BTreeMap::new()));
    {
        let mut guard = cache.lock().await;
        if let Some(cached) = guard.get(&key) {
            if cached
                .connections
                .iter()
                .all(|connection| !connection.is_closed())
            {
                return cached.clone();
            }
            guard.remove(&key);
        }
    }
    let mut loaded = Loaded::default();
    let parsed: McpConfig = match serde_json::from_str(config) {
        Ok(value) => value,
        Err(error) => {
            loaded
                .warnings
                .push(format!("rig-rmcp 解析 mcp 配置失败：{error}"));
            return loaded;
        }
    };
    if parsed.servers.is_empty() {
        return loaded;
    }
    let mut used_names = HashSet::new();
    for (server, cfg) in parsed.servers {
        if cfg.is_disabled() {
            continue;
        }
        match load_one(&server, &cfg, policy.clone(), &mut used_names).await {
            Ok(server) => {
                loaded.tools.extend(server.tools);
                loaded.connections.extend(server.connections);
                loaded.warnings.extend(server.warnings);
                if loaded.mind_read_tool.is_none() {
                    loaded.mind_read_tool = server.mind_read_tool;
                }
            }
            Err(error) => loaded
                .warnings
                .push(format!("rig-rmcp 连接 {server} 失败：{error}")),
        }
    }
    cache.lock().await.insert(key, loaded.clone());
    loaded
}

async fn load_one(
    server: &str,
    cfg: &ServerConfig,
    policy: crate::security::perm::Policy,
    used_names: &mut HashSet<String>,
) -> Result<Loaded, String> {
    let timeouts = cfg.timeouts()?;
    let connection = connect(server, cfg, &timeouts).await?;
    let tools = tokio::time::timeout(timeouts.list_tools, connection.tools())
        .await
        .map_err(|_| format!("获取工具列表超时（{}ms）", timeouts.list_tools.as_millis()))?
        .map_err(|error| format!("获取工具列表失败：{error}"))?;
    let mut loaded = Loaded::default();
    let serves_mind = cfg.serves_mind();
    let patterns = cfg.tools.as_deref().unwrap_or_default();
    let mut matched = vec![false; patterns.len()];
    for tool in tools {
        let mcp_name = tool.definition().name.clone();
        if let Some(hit) = patterns
            .iter()
            .position(|pattern| glob_match(pattern.trim(), &mcp_name))
        {
            matched[hit] = true;
        } else if !patterns.is_empty() {
            continue;
        }
        let key = format!("mcp/{server}/{mcp_name}");
        if !policy.allow("mcp") && !policy.allow(&key) {
            continue;
        }
        let mut tool = tool;
        if ToolName::new(tool.name().to_string()).is_err() {
            let name = unique_name(
                used_names,
                sanitize_name(server, &mcp_name, false),
                |candidate| ToolName::new(candidate.to_string()).is_ok(),
            );
            if let Ok(valid) = ToolName::new(name.clone()) {
                tool = tool.with_name(valid);
            } else {
                continue;
            }
        }
        let dynamic = DynamicTool::try_from(tool).map_err(|error| error.to_string())?;
        let dyn_name = dynamic.name().to_string();
        if used_names.insert(dyn_name) {
            if serves_mind && mcp_name == MIND_READ_TOOL {
                loaded.mind_read_tool = Some(dynamic.name().clone());
            }
            loaded.tools.push(dynamic);
        }
    }
    if !patterns.is_empty() {
        for (pattern, hit) in patterns.iter().zip(matched) {
            if !hit && !pattern.trim().is_empty() {
                loaded.warnings.push(format!(
                    "rig-rmcp {server} 的 tools 白名单条目「{pattern}」未命中任何工具"
                ));
            }
        }
    }
    loaded.connections.push(connection);
    Ok(loaded)
}

/// 白名单匹配：精确名，或含 `*` 的通配（`*` 匹配任意串，可出现在任意位置）。
fn glob_match(pattern: &str, name: &str) -> bool {
    if pattern.is_empty() {
        return false;
    }
    if !pattern.contains('*') {
        return pattern == name;
    }
    let anchored_start = !pattern.starts_with('*');
    let anchored_end = !pattern.ends_with('*');
    let parts: Vec<&str> = pattern.split('*').filter(|part| !part.is_empty()).collect();
    let mut rest = name;
    for (idx, part) in parts.iter().enumerate() {
        let first = idx == 0;
        let last = idx + 1 == parts.len();
        if first && anchored_start {
            let Some(tail) = rest.strip_prefix(part) else {
                return false;
            };
            rest = tail;
            continue;
        }
        if last && anchored_end {
            return rest.ends_with(part);
        }
        let Some(pos) = rest.find(part) else {
            return false;
        };
        rest = &rest[pos + part.len()..];
    }
    true
}

async fn connect(
    server: &str,
    cfg: &ServerConfig,
    timeouts: &ServerTimeouts,
) -> Result<rig_rmcp::McpConnection, String> {
    if let Some(command) = cfg.stdio_command() {
        return connect_stdio(server, command, &cfg.args, &cfg.env, timeouts).await;
    }
    if let Some(url) = cfg.url.as_deref().filter(|value| !value.trim().is_empty()) {
        return connect_streamable_http(url, &cfg.headers, timeouts).await;
    }
    Err("缺少 command 或 url".into())
}

async fn connect_stdio(
    server: &str,
    command: &str,
    args: &[String],
    env: &BTreeMap<String, String>,
    timeouts: &ServerTimeouts,
) -> Result<rig_rmcp::McpConnection, String> {
    let cmd = which_command(command).unwrap_or_else(|_| tokio::process::Command::new(command));
    // stderr 默认 inherit 会把子进程日志盖到 TUI 终端上；改接数据目录下的
    // 日志文件保留诊断输出。stdin/stdout 仍是 builder 默认的管道，不动。
    let stderr = mcp_stderr_stdio(server);
    let (transport, _stderr) = TokioChildProcess::builder(cmd.configure(|process| {
        process.args(args);
        if !env.is_empty() {
            process.envs(env);
        }
    }))
    .stderr(stderr)
    .spawn()
    .map_err(|error| format!("启动 stdio MCP 进程失败：{error}"))?;
    let service = tokio::time::timeout(
        timeouts.connect,
        rig_rmcp::client_config("rumi-rig", env!("CARGO_PKG_VERSION")).serve(transport),
    )
    .await
    .map_err(|_| format!("stdio MCP 握手超时（{}ms）", timeouts.connect.as_millis()))?
    .map_err(|error| format!("stdio MCP 握手失败：{error}"))?;
    Ok(rig_rmcp::McpConnection::new(service))
}

/// stdio MCP 子进程的 stderr 去处：`{data}/logs/mcp-{server}.log` 追加写。
/// 打不开文件时降级为 null（宁可丢日志也不污染 TUI），并记一条 error.log。
fn mcp_stderr_stdio(server: &str) -> std::process::Stdio {
    let dir = crate::data_dir()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| crate::cli::data_dir(None))
        .join("logs");
    let name = sanitize_log_name(server);
    let path = dir.join(format!("mcp-{name}.log"));
    let opened = std::fs::create_dir_all(&dir).and_then(|()| {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
    });
    match opened {
        Ok(file) => std::process::Stdio::from(file),
        Err(error) => {
            crate::log_err_here(&format!(
                "stdio MCP {server} stderr 日志打开失败（{}）：{error}",
                path.display()
            ));
            std::process::Stdio::null()
        }
    }
}

fn sanitize_log_name(server: &str) -> String {
    let mut out = String::new();
    push_token(&mut out, server);
    if out.is_empty() {
        out.push_str("unnamed");
    }
    out
}

async fn connect_streamable_http(
    url: &str,
    headers: &BTreeMap<String, String>,
    timeouts: &ServerTimeouts,
) -> Result<rig_rmcp::McpConnection, String> {
    let mut config =
        rig_rmcp::rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig::with_uri(url.to_string());
    if !headers.is_empty() {
        let mut custom_headers: HashMap<HeaderName, HeaderValue> = HashMap::new();
        for (name, value) in headers {
            let header_name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|error| format!("HTTP Header 名字无效（{name}）：{error}"))?;
            let header_value = HeaderValue::from_str(value)
                .map_err(|error| format!("HTTP Header 值无效（{name}）：{error}"))?;
            custom_headers.insert(header_name, header_value);
        }
        config = config.custom_headers(custom_headers);
    }
    let transport = StreamableHttpClientTransport::from_config(config);
    let service = tokio::time::timeout(
        timeouts.connect,
        rig_rmcp::client_config("rumi-rig", env!("CARGO_PKG_VERSION")).serve(transport),
    )
    .await
    .map_err(|_| {
        format!(
            "streamable HTTP MCP 握手超时（{}ms）",
            timeouts.connect.as_millis()
        )
    })?
    .map_err(|error| format!("streamable HTTP MCP 握手失败：{error}"))?;
    Ok(rig_rmcp::McpConnection::new(service))
}

fn sanitize_name(server: &str, tool: &str, with_suffix: bool) -> String {
    let mut out = String::from("mcp_");
    push_token(&mut out, server);
    out.push('_');
    push_token(&mut out, tool);
    if with_suffix {
        out.push('_');
    }
    if out.len() > 64 {
        out.truncate(64);
    }
    out
}

fn push_token(out: &mut String, raw: &str) {
    let mut last_underscore = out.ends_with('_');
    for ch in raw.chars() {
        let ch = ch.to_ascii_lowercase();
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            last_underscore = false;
        } else if !last_underscore {
            out.push('_');
            last_underscore = true;
        }
        if out.len() >= 63 {
            break;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
}

fn unique_name(used: &HashSet<String>, mut base: String, valid: impl Fn(&str) -> bool) -> String {
    if valid(&base) && !used.contains(&base) {
        return base;
    }
    if base.len() > 56 {
        base.truncate(56);
    }
    for idx in 1..=999 {
        let candidate = format!("{base}_{idx}");
        if valid(&candidate) && !used.contains(&candidate) {
            return candidate;
        }
    }
    base
}
