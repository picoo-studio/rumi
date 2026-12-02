use std::collections::{BTreeMap, HashSet};
use std::sync::OnceLock;
use std::time::Duration;

use rig_core::message::ToolName;
use rig_core::tool::DynamicTool;
use rig_rmcp::rmcp::transport::{
    which_command, ConfigureCommandExt, StreamableHttpClientTransport, TokioChildProcess,
};
use rig_rmcp::rmcp::ServiceExt;
use serde::Deserialize;

use crate::security::perm::PermissionPolicy;

static CACHE: OnceLock<tokio::sync::Mutex<BTreeMap<String, Loaded>>> = OnceLock::new();
const CONNECT_TIMEOUT: Duration = Duration::from_millis(1200);
const LIST_TOOLS_TIMEOUT: Duration = Duration::from_millis(1200);

#[derive(Clone)]
pub(crate) struct Loaded {
    pub(crate) tools: Vec<DynamicTool>,
    pub(crate) connections: Vec<rig_rmcp::McpConnection>,
    pub(crate) warnings: Vec<String>,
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
    /// 工具白名单：缺省或空列表表示不限制；支持 `*` 通配（含前缀/后缀）。
    #[serde(default, alias = "allowedTools", alias = "allow")]
    tools: Option<Vec<String>>,
    enabled: Option<bool>,
    #[serde(default)]
    disabled: bool,
}

impl ServerConfig {
    fn is_disabled(&self) -> bool {
        self.disabled || self.enabled.is_some_and(|enabled| !enabled)
    }
}

pub(crate) async fn load(config: Option<&str>) -> Loaded {
    let Some(config) = config.filter(|value| !value.trim().is_empty()) else {
        return Loaded {
            tools: Vec::new(),
            connections: Vec::new(),
            warnings: Vec::new(),
        };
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
    let mut loaded = Loaded {
        tools: Vec::new(),
        connections: Vec::new(),
        warnings: Vec::new(),
    };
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
            Ok((mut tools, connection, warnings)) => {
                loaded.tools.append(&mut tools);
                loaded.connections.push(connection);
                loaded.warnings.extend(warnings);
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
) -> Result<(Vec<DynamicTool>, rig_rmcp::McpConnection, Vec<String>), String> {
    let connection = connect(cfg).await?;
    let mut out = Vec::new();
    let tools = tokio::time::timeout(LIST_TOOLS_TIMEOUT, connection.tools())
        .await
        .map_err(|_| format!("获取工具列表超时（{}ms）", LIST_TOOLS_TIMEOUT.as_millis()))?
        .map_err(|error| format!("获取工具列表失败：{error}"))?;
    let mut warnings = Vec::new();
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
            out.push(dynamic);
        }
    }
    if !patterns.is_empty() {
        for (pattern, hit) in patterns.iter().zip(matched) {
            if !hit && !pattern.trim().is_empty() {
                warnings.push(format!(
                    "rig-rmcp {server} 的 tools 白名单条目「{pattern}」未命中任何工具"
                ));
            }
        }
    }
    Ok((out, connection, warnings))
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

async fn connect(cfg: &ServerConfig) -> Result<rig_rmcp::McpConnection, String> {
    if let Some(command) = cfg
        .command
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        return connect_stdio(command, &cfg.args, &cfg.env).await;
    }
    if let Some(url) = cfg.url.as_deref().filter(|value| !value.trim().is_empty()) {
        return connect_streamable_http(url).await;
    }
    Err("缺少 command 或 url".into())
}

async fn connect_stdio(
    command: &str,
    args: &[String],
    env: &BTreeMap<String, String>,
) -> Result<rig_rmcp::McpConnection, String> {
    let cmd = which_command(command).unwrap_or_else(|_| tokio::process::Command::new(command));
    let transport = TokioChildProcess::new(cmd.configure(|process| {
        process.args(args);
        if !env.is_empty() {
            process.envs(env);
        }
    }))
    .map_err(|error| format!("启动 stdio MCP 进程失败：{error}"))?;
    let service = tokio::time::timeout(
        CONNECT_TIMEOUT,
        rig_rmcp::client_config("rumi-rig", env!("CARGO_PKG_VERSION")).serve(transport),
    )
    .await
    .map_err(|_| format!("stdio MCP 握手超时（{}ms）", CONNECT_TIMEOUT.as_millis()))?
    .map_err(|error| format!("stdio MCP 握手失败：{error}"))?;
    Ok(rig_rmcp::McpConnection::new(service))
}

async fn connect_streamable_http(url: &str) -> Result<rig_rmcp::McpConnection, String> {
    let transport = StreamableHttpClientTransport::from_uri(url.to_string());
    let service = tokio::time::timeout(
        CONNECT_TIMEOUT,
        rig_rmcp::client_config("rumi-rig", env!("CARGO_PKG_VERSION")).serve(transport),
    )
    .await
    .map_err(|_| {
        format!(
            "streamable HTTP MCP 握手超时（{}ms）",
            CONNECT_TIMEOUT.as_millis()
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

#[cfg(test)]
mod tests {
    use super::*;
    use rig_core::tool::ToolOutput;
    use serde_json::json;

    #[tokio::test]
    async fn load_empty_config_returns_nothing() {
        let loaded = load(None).await;
        assert!(loaded.tools.is_empty());
        assert!(loaded.connections.is_empty());
        assert!(loaded.warnings.is_empty());
    }

    #[tokio::test]
    async fn load_invalid_config_reports_warning() {
        let loaded = load(Some("{")).await;
        assert!(loaded.tools.is_empty());
        assert!(loaded.connections.is_empty());
        assert_eq!(loaded.warnings.len(), 1);
    }

    #[test]
    fn glob_match_handles_wildcards_and_exact_names() {
        assert!(glob_match("*", "create_base"));
        assert!(glob_match("create_base", "create_base"));
        assert!(!glob_match("create_base", "create_base_v2"));
        assert!(glob_match("dingtalk-*", "dingtalk-doc-read"));
        assert!(glob_match("*_records", "update_records"));
        assert!(!glob_match("*_records", "update_record"));
        assert!(glob_match("query_*_stats", "query_records_stats"));
        assert!(!glob_match("query_*_stats", "query_stats_stats_more"));
        assert!(!glob_match("", "anything"));
    }

    #[test]
    fn server_config_reads_tools_whitelist() {
        let parsed: McpConfig = serde_json::from_str(
            r#"{"mcpServers":{"demo":{"command":"x","tools":["a","b*"]},"other":{"enabled":false,"allowedTools":["c"]}}}"#,
        )
        .expect("config parses");
        assert_eq!(
            parsed.servers["demo"].tools.as_deref(),
            Some(&["a".to_string(), "b*".to_string()][..])
        );
        assert_eq!(
            parsed.servers["other"].tools.as_deref(),
            Some(&["c".to_string()][..])
        );
        assert!(parsed.servers["other"].is_disabled());
        assert!(ServerConfig::default().tools.is_none());
    }

    #[tokio::test]
    async fn load_disabled_server_skips_connect() {
        let loaded = load(Some(
            r#"{"mcpServers":{"demo":{"disabled":true,"command":"node","args":["server.js"]}}}"#,
        ))
        .await;
        assert!(loaded.tools.is_empty());
        assert!(loaded.connections.is_empty());
        assert!(loaded.warnings.is_empty());
    }

    #[tokio::test]
    async fn load_enabled_false_server_skips_connect() {
        let loaded = load(Some(
            r#"{"mcpServers":{"demo":{"enabled":false,"command":"node","args":["server.js"]}}}"#,
        ))
        .await;
        assert!(loaded.tools.is_empty());
        assert!(loaded.connections.is_empty());
        assert!(loaded.warnings.is_empty());
    }

    #[tokio::test]
    async fn loaded_mcp_tools_are_directly_callable() {
        let tool = DynamicTool::new(
            rig_core::message::ToolName::new("mcp_fictional_weather_forecast")
                .expect("valid tool name"),
            "fictional weather forecast",
            json!({
                "type":"object",
                "properties":{"fictional_secret_param":{"type":"string"}}
            }),
            |_| Box::pin(async { Ok(ToolOutput::text("fictional result")) }),
        );
        let loaded = Loaded {
            tools: vec![tool],
            connections: Vec::new(),
            warnings: Vec::new(),
        };
        assert_eq!(loaded.tools.len(), 1);
        let output = loaded.tools[0]
            .run(json!({"fictional_secret_param":"demo"}))
            .await
            .expect("tool should run");
        assert_eq!(output.as_text(), Some("fictional result"));
    }
}
