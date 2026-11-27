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
    pub(crate) index: Vec<IndexedTool>,
    pub(crate) connections: Vec<rig_rmcp::McpConnection>,
    pub(crate) warnings: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct IndexedTool {
    pub(crate) server: String,
    pub(crate) name: String,
    pub(crate) description: String,
}

impl Loaded {
    pub(crate) fn has_tool(&self, name: &str) -> bool {
        self.index.iter().any(|item| item.name == name)
    }

    pub(crate) fn active_tools(
        &self,
        session_tools: &std::collections::HashSet<String>,
    ) -> Vec<DynamicTool> {
        self.tools
            .iter()
            .filter(|tool| session_tools.contains(tool.name().as_str()))
            .cloned()
            .collect()
    }

    pub(crate) fn discovery_blob(
        &self,
        session_tools: &std::collections::HashSet<String>,
    ) -> Option<String> {
        if self.index.is_empty() {
            return None;
        }
        let mut groups: BTreeMap<&str, Vec<&IndexedTool>> = BTreeMap::new();
        for tool in &self.index {
            groups.entry(&tool.server).or_default().push(tool);
        }
        let mut out = String::from(
            "# mcp_tool_index: 默认不注入 MCP 参数 schema；需要时可直接调用下列工具名按会话加载。",
        );
        for (server, mut tools) in groups {
            tools.sort_by(|a, b| a.name.cmp(&b.name));
            out.push_str("\n- ");
            out.push_str(server);
            out.push_str(": ");
            let names = tools
                .into_iter()
                .map(|tool| {
                    let mut label = if tool.description.is_empty() {
                        tool.name.clone()
                    } else {
                        let short = if tool.description.chars().count() > 60 {
                            format!("{}…", tool.description.chars().take(60).collect::<String>())
                        } else {
                            tool.description.clone()
                        };
                        format!("{} ({short})", tool.name)
                    };
                    if session_tools.contains(&tool.name) {
                        label.push_str("[loaded]");
                    }
                    label
                })
                .collect::<Vec<_>>()
                .join(", ");
            out.push_str(&names);
        }
        Some(out)
    }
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
            index: Vec::new(),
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
        index: Vec::new(),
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
            Ok((mut tools, mut index, connection)) => {
                loaded.tools.append(&mut tools);
                loaded.index.append(&mut index);
                loaded.connections.push(connection);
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
) -> Result<(Vec<DynamicTool>, Vec<IndexedTool>, rig_rmcp::McpConnection), String> {
    let connection = connect(cfg).await?;
    let mut out = Vec::new();
    let mut index = Vec::new();
    let tools = tokio::time::timeout(LIST_TOOLS_TIMEOUT, connection.tools())
        .await
        .map_err(|_| format!("获取工具列表超时（{}ms）", LIST_TOOLS_TIMEOUT.as_millis()))?
        .map_err(|error| format!("获取工具列表失败：{error}"))?;
    for tool in tools {
        let mcp_name = tool.definition().name.clone();
        let key = format!("mcp/{server}/{mcp_name}");
        if !policy.allow("mcp") && !policy.allow(&key) {
            continue;
        }
        let mut tool = tool;
        let description = tool
            .definition()
            .description
            .as_deref()
            .unwrap_or_default()
            .trim()
            .to_string();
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
            let name = dynamic.name().to_string();
            index.push(IndexedTool {
                server: server.to_string(),
                name: name.clone(),
                description,
            });
            out.push(dynamic);
        }
    }
    Ok((out, index, connection))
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
    use std::collections::HashSet;

    #[tokio::test]
    async fn load_empty_config_returns_nothing() {
        let loaded = load(None).await;
        assert!(loaded.tools.is_empty());
        assert!(loaded.index.is_empty());
        assert!(loaded.connections.is_empty());
        assert!(loaded.warnings.is_empty());
    }

    #[tokio::test]
    async fn load_invalid_config_reports_warning() {
        let loaded = load(Some("{")).await;
        assert!(loaded.tools.is_empty());
        assert!(loaded.index.is_empty());
        assert!(loaded.connections.is_empty());
        assert_eq!(loaded.warnings.len(), 1);
    }

    #[tokio::test]
    async fn load_disabled_server_skips_connect() {
        let loaded = load(Some(
            r#"{"mcpServers":{"demo":{"disabled":true,"command":"node","args":["server.js"]}}}"#,
        ))
        .await;
        assert!(loaded.tools.is_empty());
        assert!(loaded.index.is_empty());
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
        assert!(loaded.index.is_empty());
        assert!(loaded.connections.is_empty());
        assert!(loaded.warnings.is_empty());
    }

    #[tokio::test]
    async fn active_tools_and_discovery_blob_are_session_scoped() {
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
            tools: vec![tool.clone()],
            index: vec![IndexedTool {
                server: "fictional-weather".into(),
                name: tool.name().to_string(),
                description: "forecast".into(),
            }],
            connections: Vec::new(),
            warnings: Vec::new(),
        };
        let session_tools = HashSet::new();
        let blob = loaded
            .discovery_blob(&session_tools)
            .expect("has discovery blob");
        assert!(blob.contains("fictional-weather"));
        assert!(blob.contains("mcp_fictional_weather_forecast"));
        assert!(!blob.contains("fictional_secret_param"));
        assert!(loaded.active_tools(&session_tools).is_empty());

        let mut loaded_tools = HashSet::new();
        loaded_tools.insert("mcp_fictional_weather_forecast".to_string());
        let active = loaded.active_tools(&loaded_tools);
        assert_eq!(active.len(), 1);
        let output = active[0]
            .run(json!({"fictional_secret_param":"demo"}))
            .await
            .expect("tool should run");
        assert_eq!(output.as_text(), Some("fictional result"));
    }
}
