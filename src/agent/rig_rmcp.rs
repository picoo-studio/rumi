use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;

use reqwest::header::{HeaderName, HeaderValue};
use rig_core::message::ToolName;
use rig_core::tool::{DynamicTool, ToolContext};
use rig_rmcp::rmcp::transport::{
    ConfigureCommandExt, IntoTransport, StreamableHttpClientTransport, TokioChildProcess,
};
use rig_rmcp::rmcp::{
    model::{ContentBlock, Tool},
    RoleClient, ServiceExt,
};
use rig_rmcp::{McpConnection, McpTool};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::sync::{Mutex, OnceCell};

use crate::security::perm::{Lane, PermissionPolicy, Policy};

type CatalogSlot = Arc<OnceCell<Result<Arc<Catalog>, String>>>;
type CatalogCache = Mutex<HashMap<String, HashMap<ServerConfig, CatalogSlot>>>;
static CACHE: OnceLock<CatalogCache> = OnceLock::new();
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_millis(5000);
const DEFAULT_LIST_TOOLS_TIMEOUT: Duration = Duration::from_millis(5000);
/// Mention-read calls used to wrap the raw rmcp peer in a 40s timeout; keep that
/// budget while letting Rig's McpTool own validation, timeout and cancellation.
const MENTION_TOOL_CALL_TIMEOUT: Duration = Duration::from_secs(40);

#[derive(Clone, Default)]
pub(crate) struct Loaded {
    pub(crate) tools: Vec<DynamicTool>,
    pub(crate) warnings: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
struct McpConfig {
    #[serde(rename = "mcpServers", alias = "servers")]
    servers: BTreeMap<String, ServerConfig>,
}

fn session_config(data: &Path) -> Result<Option<Arc<McpConfigSnapshot>>, String> {
    static SNAPSHOTS: OnceLock<StdMutex<HashMap<PathBuf, Arc<McpConfigSnapshot>>>> =
        OnceLock::new();
    let snapshots = SNAPSHOTS.get_or_init(StdMutex::default);
    let path = crate::client::device::mcp_config_path(data);
    let file = match std::fs::File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            snapshots
                .lock()
                .map_err(|_| "MCP 配置缓存不可用")?
                .remove(&path);
            return Ok(None);
        }
        Err(error) => return Err(format!("读取 Hub MCP 配置失败：{}", error.kind())),
    };
    const LIMIT: usize = 1024 * 1024;
    let mut bytes = Vec::new();
    file.take(LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("读取 Hub MCP 配置失败：{}", error.kind()))?;
    if bytes.len() > LIMIT {
        return Err("Hub MCP 配置超过 1 MiB".into());
    }
    let mut snapshots = snapshots.lock().map_err(|_| "MCP 配置缓存不可用")?;
    if let Some(snapshot) = snapshots
        .get(&path)
        .filter(|snapshot| snapshot.raw().as_bytes() == bytes)
    {
        return Ok(Some(Arc::clone(snapshot)));
    }
    let raw = String::from_utf8(bytes).map_err(|_| "Hub MCP 配置不是 UTF-8")?;
    let snapshot = Arc::new(McpConfigSnapshot::new(raw));
    snapshots.insert(path, Arc::clone(&snapshot));
    Ok(Some(snapshot))
}

pub(crate) fn local_server_names(data: &Path) -> Vec<String> {
    session_config(data)
        .ok()
        .flatten()
        .and_then(|snapshot| {
            let mut names: Vec<String> = snapshot
                .decoded()
                .ok()?
                .servers
                .iter()
                .filter(|(name, cfg)| {
                    rumi_core::protocol::valid_name(name) && !cfg.is_disabled()
                })
                .map(|(name, _)| name.clone())
                .collect();
            names.sort();
            names.dedup();
            Some(names)
        })
        .unwrap_or_default()
}

pub(crate) fn session_server_names(data: &Path, policy: &Policy) -> Result<Vec<String>, String> {
    let Some(config) = session_config(data)? else {
        return Ok(Vec::new());
    };
    Ok(config
        .decoded()?
        .servers
        .iter()
        .filter(|(name, cfg)| {
            rumi_core::protocol::valid_name(name)
                && !cfg.is_disabled()
                && policy.explicitly_allows_mcp_server(name)
        })
        .map(|(name, _)| name.clone())
        .collect())
}

#[derive(Deserialize, Serialize)]
#[serde(transparent)]
pub(crate) struct McpConfigSnapshot {
    raw: String,
    #[serde(skip)]
    decoded: OnceLock<Result<McpConfig, &'static str>>,
}

impl McpConfigSnapshot {
    pub(crate) fn new(raw: String) -> Self {
        Self {
            raw,
            decoded: OnceLock::new(),
        }
    }

    pub(crate) fn raw(&self) -> &str {
        &self.raw
    }

    fn decoded(&self) -> Result<&McpConfig, &'static str> {
        self.decoded
            .get_or_init(|| serde_json::from_str(&self.raw).map_err(|_| "MCP 配置无法解析"))
            .as_ref()
            .map_err(|&error| error)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Deserialize)]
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

struct Catalog {
    connection: McpConnection,
    tools: Vec<McpTool>,
    /// 加载期清洗记录（当前只有被剔除的坏 `pattern`），供调用面转成告警。
    notes: Vec<String>,
}

#[derive(Default)]
pub(crate) struct MentionTools {
    selection: Option<MentionSelection>,
}

struct MentionSelection {
    catalog: Arc<Catalog>,
    allowed: Vec<usize>,
}

impl MentionSelection {
    fn definitions(&self) -> impl Iterator<Item = &Tool> {
        self.allowed
            .iter()
            .map(|&index| self.catalog.tools[index].definition())
    }
}

#[derive(Serialize)]
struct MentionTool<'a> {
    description: &'a str,
    input_schema: &'a Map<String, Value>,
    name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_schema: Option<&'a Map<String, Value>>,
}

impl Serialize for MentionTools {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(
            self.selection
                .iter()
                .flat_map(MentionSelection::definitions)
                .map(|tool| MentionTool {
                    description: tool.description.as_deref().unwrap_or_default(),
                    input_schema: &tool.input_schema,
                    name: &tool.name,
                    output_schema: tool.output_schema.as_deref(),
                }),
        )
    }
}

pub(crate) struct MentionReadReceipt {
    pub(crate) label: String,
    pub(crate) body: String,
}

impl MentionTools {
    pub(crate) async fn call(
        &self,
        name: &str,
        arguments: Map<String, Value>,
    ) -> Result<(MentionReadReceipt, Option<Value>), String> {
        let selection = self.selection.as_ref().ok_or("所选工具不在目标执行器已授权的会话清单中")?;
        let index = selection
            .allowed
            .iter()
            .copied()
            .find(|&index| selection.catalog.tools[index].definition().name == name)
            .ok_or("所选工具不在目标执行器已授权的会话清单中")?;
        let summary = serde_json::to_string(&arguments)
            .map(crate::security::log_redaction::tool_log_owned)
            .map_err(|error| format!("编码工具调用参数失败：{error}"))?;
        // Use the same Rig adapter the agent loop uses: it sends the original MCP
        // name, validates object arguments, owns the per-call timeout/cancellation
        // and publishes the raw CallToolResult to ToolContext for host-side reads.
        let tool = selection.catalog.tools[index]
            .clone()
            .with_timeout(Some(MENTION_TOOL_CALL_TIMEOUT));
        let dynamic = DynamicTool::try_from(tool)
            .map_err(|error| format!("工具 {name} 无法调用：{error}"))?;
        let mut context = ToolContext::new();
        let call = dynamic
            .run_with(&mut context, Value::Object(arguments))
            .await;
        let raw = context
            .result::<rig_rmcp::McpCallToolResult>()
            .map_err(|_| format!("工具 {name} 未返回有效 MCP 回执"))?;
        let Some(raw) = raw else {
            return Err(match call {
                Err(error) if error.kind() == rig_core::tool::ToolErrorKind::Timeout => {
                    format!("工具 {name} 调用超时")
                }
                _ => format!("工具 {name} 未返回有效 MCP 回执"),
            });
        };
        let result = raw.0;
        let (text, unchanged_structure) = if let Some(value) = result.structured_content {
            structured_read_body(value)
        } else {
            let body = join_text_blocks(result.content);
            (crate::security::log_redaction::tool_log_owned(body), None)
        };
        if result.is_error == Some(true) {
            return Err(format!("工具 {name} 调用失败：{text}"));
        }
        if text.trim().is_empty() {
            return Err(format!("工具 {name} 没有返回可显示的回执"));
        }
        Ok((
            MentionReadReceipt {
                label: format!("工具调用 `{name}` {summary}："),
                body: text,
            },
            unchanged_structure,
        ))
    }
}

/// 任务 `deferred.check_tool` 的无模型只读探测：按任务线权限装载已授权 MCP 工具，
/// 只调用指定的一个工具并返回稳定的结果文本。没有工具可调用、权限不允许或调用失败
/// 都明确报错，由调度侧按「探测失败，交给模型复核」处理，不能把空结果当成没变化。
pub(crate) async fn probe_task_tool(
    data: &Path,
    tool_name: &str,
    arguments: &Value,
) -> Result<String, String> {
    let args = arguments
        .as_object()
        .ok_or_else(|| "探测参数不是 JSON 对象".to_string())?
        .clone();
    let policy = crate::security::perm::load(Some(data), Lane::Task);
    let loaded = load(Some(data), None, &policy, Lane::Task).await;
    let Some(tool) = loaded
        .tools
        .into_iter()
        .find(|tool| tool.name().as_str() == tool_name)
    else {
        let warning = loaded.warnings.first().map(String::as_str).unwrap_or("不在已授权工具清单");
        return Err(format!("任务探测工具 `{tool_name}` 不可用：{warning}"));
    };
    let mut context = ToolContext::new();
    let call = tool.run_with(&mut context, Value::Object(args)).await;
    let raw = context
        .result::<rig_rmcp::McpCallToolResult>()
        .map_err(|_| format!("任务探测工具 `{tool_name}` 未返回有效 MCP 回执"))?;
    let Some(raw) = raw else {
        return Err(match call {
            Err(error) if error.kind() == rig_core::tool::ToolErrorKind::Timeout => {
                format!("任务探测工具 `{tool_name}` 调用超时")
            }
            _ => format!("任务探测工具 `{tool_name}` 调用失败"),
        });
    };
    let result = raw.0;
    if let Some(value) = result.structured_content {
        if result.is_error == Some(true) {
            let text = crate::security::log_redaction::tool_log_owned(value.to_string());
            return Err(format!("任务探测工具 `{tool_name}` 返回错误：{}", crate::clip_head(&text, 240)));
        }
        // 结构化回执用于比对：MCP 的结构化内容不含展示层时间戳，稳定序列化后做哈希。
        return serde_json::to_string(&value)
            .map_err(|error| format!("任务探测结果无法序列化：{error}"));
    }
    let text = join_text_blocks(result.content);
    if result.is_error == Some(true) {
        return Err(format!(
            "任务探测工具 `{tool_name}` 返回错误：{}",
            crate::clip_head(&text, 240)
        ));
    }
    if text.trim().is_empty() {
        return Err(format!("任务探测工具 `{tool_name}` 没有返回可核对的结果"));
    }
    Ok(text)
}

/// Hub 调度侧的同步快筛：当前 data 的 MCP 配置里确实有这个工具可能归属的服务器，
/// 才值得异步探测；测试或未配置 MCP 的环境直接走原模型复查，不改变旧行为。
pub(crate) fn task_probe_configured(data: &Path, tool_name: &str) -> bool {
    let Ok(Some(snapshot)) = session_config(data) else {
        return false;
    };
    let Ok(parsed) = snapshot.decoded() else {
        return false;
    };
    parsed.servers.iter().any(|(server, cfg)| {
        if cfg.is_disabled() {
            return false;
        }
        let mut prefix = String::from("mcp_");
        push_token(&mut prefix, server);
        prefix.push('_');
        tool_name.starts_with(&prefix)
    })
}

fn structured_read_body(value: Value) -> (String, Option<Value>) {
    let body = value.to_string();
    match crate::security::log_redaction::tool_log_view(&body) {
        std::borrow::Cow::Borrowed(_) => (body, Some(value)),
        std::borrow::Cow::Owned(redacted) => (redacted, None),
    }
}

fn join_text_blocks(blocks: Vec<ContentBlock>) -> String {
    let mut texts = blocks.into_iter().filter_map(|block| match block {
        ContentBlock::Text(text) => Some(text.text),
        _ => None,
    });
    let Some(mut body) = texts.next() else {
        return String::new();
    };
    for text in texts {
        body.push('\n');
        body.push_str(&text);
    }
    body
}

pub(crate) async fn load_mention_tools(
    data: &Path,
    server: &str,
    policy: &Policy,
) -> Result<MentionTools, String> {
    if !policy.explicitly_allows_mcp_server(server) {
        return Ok(MentionTools::default());
    }
    let Some(config) = session_config(data)? else {
        return Ok(MentionTools::default());
    };
    let Some(cfg) = config
        .decoded()?
        .servers
        .get(server)
        .filter(|cfg| !cfg.is_disabled())
    else {
        return Ok(MentionTools::default());
    };
    let cache = CACHE.get_or_init(CatalogCache::default);
    let catalog = catalog(cache, server, cfg, fetch_catalog).await?;
    for note in &catalog.notes {
        crate::log_err_here(note);
    }
    Ok(select_mention_tools(server, cfg, policy, catalog))
}

fn select_mention_tools(
    server: &str,
    cfg: &ServerConfig,
    policy: &Policy,
    catalog: Arc<Catalog>,
) -> MentionTools {
    let patterns = cfg.tools.as_deref().unwrap_or_default();
    let allowed = catalog
        .tools
        .iter()
        .map(McpTool::definition)
        .enumerate()
        .filter_map(|(index, tool)| {
            let allowed = session_tool_allowed(policy, server, tool)
                && (patterns.is_empty()
                    || patterns
                        .iter()
                        .any(|pattern| glob_match(pattern.trim(), &tool.name)));
            allowed.then_some(index)
        })
        .collect();
    MentionTools {
        selection: Some(MentionSelection { catalog, allowed }),
    }
}

fn session_tool_allowed(policy: &Policy, server: &str, tool: &Tool) -> bool {
    policy.allows_mcp_tool(server, tool.name.as_ref())
}

fn timeout_from_ms(ms: Option<u64>, default: Duration, field: &str) -> Result<Duration, String> {
    match ms {
        None => Ok(default),
        Some(0) => Err(format!("{field} 必须大于 0")),
        Some(value) => Ok(Duration::from_millis(value)),
    }
}

pub(crate) async fn load(
    data: Option<&Path>,
    config: Option<&str>,
    policy: &Policy,
    lane: Lane,
) -> Loaded {
    let mut loaded = Loaded::default();
    let session;
    let task;
    let parsed = match lane {
        Lane::Session => {
            let Some(data) = data else {
                return loaded;
            };
            match session_config(data) {
                Ok(Some(snapshot)) => {
                    session = snapshot;
                    session.decoded().map_err(str::to_owned)
                }
                Ok(None) => return loaded,
                Err(error) => Err(error),
            }
        }
        Lane::Task => {
            let snapshot = match config.filter(|value| !value.trim().is_empty()) {
                Some(raw) => Arc::new(McpConfigSnapshot::new(raw.to_string())),
                None => match data.map(session_config) {
                    Some(Ok(Some(snapshot))) => snapshot,
                    Some(Ok(None)) | None => return loaded,
                    Some(Err(error)) => {
                        loaded.warnings.push(error);
                        return loaded;
                    }
                },
            };
            task = snapshot;
            task.decoded().map_err(str::to_owned)
        }
    };
    let parsed = match parsed {
        Ok(value) => value,
        Err(error) => {
            loaded.warnings.push(error);
            return loaded;
        }
    };
    let cache = CACHE.get_or_init(CatalogCache::default);
    // Warm catalogs are a cheap clone; only spawn handshake/discovery tasks for
    // servers that are cold or whose cached connection closed.
    let mut discovered = HashMap::new();
    let mut cold = Vec::new();
    {
        let guard = cache.lock().await;
        for (server, cfg) in &parsed.servers {
            let allowed = match lane {
                Lane::Session => policy.explicitly_allows_mcp_server(server),
                Lane::Task => policy.may_allow_mcp_server(server),
            };
            if cfg.is_disabled() || !allowed {
                continue;
            }
            let cached = guard
                .get(server)
                .and_then(|entries| entries.get(cfg))
                .and_then(|slot| slot.get())
                .filter(|result| {
                    result
                        .as_ref()
                        .is_ok_and(|catalog| !catalog.connection.is_closed())
                })
                .cloned();
            if let Some(result) = cached {
                discovered.insert(server.clone(), (cfg.clone(), result));
            } else {
                cold.push((server.clone(), cfg.clone()));
            }
        }
    }
    // Cold servers are independent processes/endpoints. Start their discovery
    // and handshakes together; admission stays in config order so generated tool
    // names are stable.
    let mut pending = tokio::task::JoinSet::new();
    for (server, cfg) in cold {
        pending.spawn(async move {
            let result = catalog(cache, &server, &cfg, fetch_catalog).await;
            (server, cfg, result)
        });
    }
    while let Some(joined) = pending.join_next().await {
        match joined {
            Ok((server, cfg, result)) => {
                discovered.insert(server, (cfg, result));
            }
            Err(error) => {
                loaded.warnings.push(format!("rig-rmcp 目录加载任务失败：{error}"));
            }
        }
    }
    let mut used_names = HashSet::new();
    for (server, cfg) in &parsed.servers {
        let Some((_, result)) = discovered.remove(server) else {
            continue;
        };
        match result {
            Ok(catalog) => {
                loaded.warnings.extend(catalog.notes.iter().cloned());
                loaded.admit(server, cfg, policy, lane, &mut used_names, &catalog.tools)
            }
            Err(error) => loaded
                .warnings
                .push(format!("rig-rmcp 连接 {server} 失败：{error}")),
        }
    }
    loaded
}

async fn catalog<'a, F>(
    cache: &CatalogCache,
    server: &'a str,
    cfg: &'a ServerConfig,
    fetch: impl FnOnce(&'a str, &'a ServerConfig) -> F,
) -> Result<Arc<Catalog>, String>
where
    F: std::future::Future<Output = Result<Catalog, String>>,
{
    let slot = {
        let mut cache = cache.lock().await;
        if let Some(slot) = cache
            .get_mut(server)
            .and_then(|entries| entries.get_mut(cfg))
        {
            if slot.get().is_some_and(|result| {
                result
                    .as_ref()
                    .is_ok_and(|cached| cached.connection.is_closed())
            }) {
                *slot = CatalogSlot::default();
            }
            Arc::clone(slot)
        } else {
            let slot = CatalogSlot::default();
            cache
                .entry(server.to_owned())
                .or_default()
                .insert(cfg.clone(), Arc::clone(&slot));
            slot
        }
    };
    let result = slot
        .get_or_init(|| async { fetch(server, cfg).await.map(Arc::new) })
        .await;
    if result.is_err() {
        let mut cache = cache.lock().await;
        if let Some(entries) = cache.get_mut(server) {
            if entries
                .get(cfg)
                .is_some_and(|current| Arc::ptr_eq(current, &slot))
            {
                entries.remove(cfg);
            }
            if entries.is_empty() {
                cache.remove(server);
            }
        }
    }
    result.clone()
}

async fn fetch_catalog(server: &str, cfg: &ServerConfig) -> Result<Catalog, String> {
    let timeouts = cfg.timeouts()?;
    let connection = connect(server, cfg, &timeouts).await?;
    let mut notes = Vec::new();
    let tools = connection
        .list_tools(timeouts.list_tools)
        .await
        .map_err(|error| {
            format!(
                "获取工具列表失败（时限 {}ms）：{error}",
                timeouts.list_tools.as_millis()
            )
        })?
        .into_iter()
        .map(|definition| {
            let name = definition.name.to_string();
            let (definition, dropped) = sanitize_tool_schema(definition);
            for pattern in dropped {
                notes.push(format!(
                    "rig-rmcp {server} 工具 {name} 的 schema pattern 无效已忽略：{pattern}"
                ));
            }
            McpTool::new(definition, &connection)
        })
        .collect();
    Ok(Catalog {
        connection,
        tools,
        notes,
    })
}

/// provider 会校验工具 schema，外部 MCP server 下发的一个坏 `pattern` 就能让整份请求
/// 400（实测外部 MCP server 的 `^(default|[a-z0-9][a-z0-9-]{0,31}$` 括号不配对）。这里在目录
/// 落地前递归剔除编译不过的 `pattern`，其余约束原样保留，工具照常注册。
fn sanitize_tool_schema(mut tool: Tool) -> (Tool, Vec<String>) {
    let mut dropped = Vec::new();
    let mut schema = tool.input_schema.as_ref().clone();
    sanitize_schema_object(&mut schema, &mut dropped);
    if !dropped.is_empty() {
        tool.input_schema = Arc::new(schema);
    }
    (tool, dropped)
}

fn sanitize_schema_object(schema: &mut Map<String, Value>, dropped: &mut Vec<String>) {
    let invalid: Vec<String> = schema
        .iter()
        .filter_map(|(key, value)| match value {
            Value::String(pattern) if key == "pattern" && regex::Regex::new(pattern).is_err() => {
                Some(pattern.clone())
            }
            _ => None,
        })
        .collect();
    for pattern in invalid {
        schema.remove("pattern");
        dropped.push(pattern);
    }
    for value in schema.values_mut() {
        sanitize_schema_value(value, dropped);
    }
}

fn sanitize_schema_value(value: &mut Value, dropped: &mut Vec<String>) {
    match value {
        Value::Object(map) => sanitize_schema_object(map, dropped),
        Value::Array(items) => {
            for item in items {
                sanitize_schema_value(item, dropped);
            }
        }
        _ => {}
    }
}

impl Loaded {
    fn admit(
        &mut self,
        server: &str,
        cfg: &ServerConfig,
        policy: &Policy,
        lane: Lane,
        used_names: &mut HashSet<String>,
        tools: &[McpTool],
    ) {
        let patterns = cfg.tools.as_deref().unwrap_or_default();
        let mut matched = vec![false; patterns.len()];
        for tool in tools {
            let mcp_name = tool.definition().name.as_ref();
            if let Some(hit) = patterns
                .iter()
                .position(|pattern| glob_match(pattern.trim(), mcp_name))
            {
                matched[hit] = true;
            } else if !patterns.is_empty() {
                continue;
            }
            let allowed = match lane {
                Lane::Session => session_tool_allowed(policy, server, tool.definition()),
                Lane::Task => {
                    policy.allow("mcp") || policy.allow(&format!("mcp/{server}/{mcp_name}"))
                }
            };
            if !allowed {
                continue;
            }
            let mut tool = tool.clone();
            // 两条 lane 同一套名字：会话里写的 `mcp_<服务器>_<工具>` 在任务／cron lane 同样成立，
            // 不再出现「会话有 mcp_demo_send、cron 只有 send」这种同能力两个名字。
            let name = unique_name(
                used_names,
                sanitize_name(server, mcp_name, false),
                |candidate| ToolName::new(candidate.to_string()).is_ok(),
            );
            if let Ok(valid) = ToolName::new(name.clone()) {
                tool = tool.with_name(valid);
            } else {
                continue;
            }
            let dynamic = match DynamicTool::try_from(tool) {
                Ok(tool) => tool,
                Err(error) => {
                    self.warnings.push(format!(
                        "rig-rmcp {server} 工具 {mcp_name} 无法注册：{error}"
                    ));
                    continue;
                }
            };
            let dyn_name = dynamic.name().to_string();
            if used_names.insert(dyn_name) {
                self.tools.push(dynamic);
            }
        }
        if !patterns.is_empty() {
            for (pattern, hit) in patterns.iter().zip(matched) {
                if !hit && !pattern.trim().is_empty() {
                    self.warnings.push(format!(
                        "rig-rmcp {server} 的 tools 白名单条目「{pattern}」未命中任何工具"
                    ));
                }
            }
        }
    }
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
) -> Result<McpConnection, String> {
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
) -> Result<McpConnection, String> {
    let cmd = tokio::process::Command::new(command);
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
    handshake(transport, timeouts.connect, "stdio").await
}

/// stdio MCP 子进程的 stderr 去处：`{data}/log/mcp/mcp-{server}.log` 追加写。
/// 打不开文件时降级为 null（宁可丢日志也不污染 TUI），并记一条服务错误日志。
fn mcp_stderr_stdio(server: &str) -> std::process::Stdio {
    let dir = crate::data_dir_or_default().join("log/mcp");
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
) -> Result<McpConnection, String> {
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
    handshake(transport, timeouts.connect, "streamable HTTP").await
}

async fn handshake<T, E, A>(
    transport: T,
    deadline: Duration,
    kind: &str,
) -> Result<McpConnection, String>
where
    T: IntoTransport<RoleClient, E, A>,
    E: std::error::Error + Send + Sync + 'static,
{
    let service = tokio::time::timeout(
        deadline,
        rig_rmcp::client_config("rumi-rig", env!("CARGO_PKG_VERSION")).serve(transport),
    )
    .await
    .map_err(|_| format!("{kind} MCP 握手超时（{}ms）", deadline.as_millis()))?
    .map_err(|error| format!("{kind} MCP 握手失败：{error}"))?;
    Ok(McpConnection::new(service))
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
    use rig_rmcp::rmcp::{
        model::{
            CallToolRequestParams, CallToolResponse, CallToolResult, ErrorData, ListToolsResult,
            PaginatedRequestParams, ServerCapabilities, ServerConfig as ServerInfo, Tool,
            ToolAnnotations,
        },
        service::{RequestContext, RoleServer},
        ServerHandler,
    };

    #[test]
    fn structured_receipts_only_reuse_json_when_redaction_leaves_it_unchanged() {
        let intent: crate::presentation::TableIntent = serde_json::from_value(serde_json::json!({
            "title": "会话", "rows": "items", "columns": [{"key":"name","label":"标题"}]
        }))
        .unwrap();
        let clean = serde_json::json!({"items":[{"name":1.2345678901234567}]});
        let (body, structured) = structured_read_body(clean.clone());
        assert_eq!(body, clean.to_string());
        assert_eq!(structured.as_ref(), Some(&clean));
        let expected = intent.markdown(&body, None, 4096).unwrap();
        assert_eq!(
            intent.markdown(&body, structured.as_ref(), 4096),
            Some(expected)
        );

        let (body, structured) = structured_read_body(serde_json::json!({
            "items":[{"name":"https://example.test/fixture"}]
        }));
        assert!(structured.is_none());
        assert_eq!(body, r#"{"items":[{"name":"[url]"}]}"#);
        assert!(intent
            .markdown(&body, structured.as_ref(), 4096)
            .unwrap()
            .ends_with(r"| \[url\] |"));
    }

    #[test]
    fn mention_receipt_reuses_the_single_text_buffer() {
        let text = "会话".repeat(8192);
        let original = text.as_ptr();
        let body = join_text_blocks(vec![
            ContentBlock::image("", "image/png"),
            ContentBlock::text(text),
        ]);
        assert_eq!(body.as_ptr(), original);
    }

    #[test]
    fn mention_receipt_keeps_text_block_order_and_empty_separators() {
        let body = join_text_blocks(vec![
            ContentBlock::text(""),
            ContentBlock::text("第一行"),
            ContentBlock::image("", "image/png"),
            ContentBlock::text("第二行"),
            ContentBlock::text(""),
        ]);
        assert_eq!(body, "\n第一行\n第二行\n");
    }

    #[tokio::test]
    async fn session_does_not_fall_back_to_client_configuration() {
        let data =
            std::env::temp_dir().join(format!("rumi-session-mcp-{}", rumi_core::protocol::nid()));
        let policy = Policy::AllowList {
            patterns: vec!["mcp/reviewer/allowed".into()],
            shell: Vec::new(),
        };
        let tools = load_mention_tools(&data, "reviewer", &policy)
            .await
            .unwrap();
        assert_eq!(serde_json::to_string(&tools).unwrap(), "[]");
        let loaded = load(
            Some(&data),
            Some("invalid client config"),
            &policy,
            Lane::Session,
        )
        .await;
        assert!(loaded.tools.is_empty() && loaded.warnings.is_empty());

        std::fs::create_dir(&data).unwrap();
        let file = data.join("mcp.json");
        std::fs::write(&file, "{}").unwrap();
        assert!(load_mention_tools(&data, "reviewer", &policy)
            .await
            .is_err());
        let loaded = load(Some(&data), None, &policy, Lane::Session).await;
        assert!(loaded.tools.is_empty() && !loaded.warnings.is_empty());
        let invalid = session_config(&data).unwrap().unwrap();
        assert!(Arc::ptr_eq(
            &invalid,
            &session_config(&data).unwrap().unwrap()
        ));
        std::fs::write(&file, r#"{"mcpServers":{}}"#).unwrap();
        let updated = session_config(&data).unwrap().unwrap();
        assert!(!Arc::ptr_eq(&invalid, &updated));
        assert!(updated.decoded().unwrap().servers.is_empty());
        // 任务 lane 没有派发配置时读执行设备自己的 mcp.json；坏配置要出警告，空清单静默。
        let task = load(Some(&data), None, &policy, Lane::Task).await;
        assert!(task.tools.is_empty() && task.warnings.is_empty());
        std::fs::write(&file, "{}").unwrap();
        let task = load(Some(&data), None, &policy, Lane::Task).await;
        assert!(task.tools.is_empty() && !task.warnings.is_empty());
        std::fs::write(&file, r#"{"mcpServers":{}}"#).unwrap();
        std::fs::remove_file(file).unwrap();
        assert!(session_config(&data).unwrap().is_none());
        std::fs::remove_dir(&data).unwrap();
    }

    #[derive(Clone)]
    struct ToolServer;

    impl ServerHandler for ToolServer {
        fn get_info(&self) -> ServerInfo {
            ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
        }

        async fn call_tool(
            &self,
            request: CallToolRequestParams,
            _: RequestContext<RoleServer>,
        ) -> Result<CallToolResponse, ErrorData> {
            if request.name != "allowed" {
                return Err(ErrorData::invalid_params("unknown fixture tool", None));
            }
            let mut response = CallToolResult::structured(
                serde_json::json!({"items":[{"name":"fixture"}]}),
            );
            response.content.clear();
            Ok(response.into())
        }

        async fn list_tools(
            &self,
            _: Option<PaginatedRequestParams>,
            _: RequestContext<RoleServer>,
        ) -> Result<ListToolsResult, ErrorData> {
            Ok(ListToolsResult::with_all_items(
                ["allowed", "other"]
                    .map(|name| {
                        let input =
                            Map::from_iter([("type".into(), Value::String("object".into()))]);
                        let annotations = if name == "allowed" {
                            ToolAnnotations::default().read_only(true)
                        } else {
                            ToolAnnotations::default().read_only(false).destructive(true)
                        };
                        let mut tool = Tool::new(name, name, Arc::new(input))
                            .with_annotations(annotations);
                        tool.output_schema = Some(Arc::new(Map::from_iter([(
                            "type".into(),
                            Value::String("object".into()),
                        )])));
                        tool
                    })
                    .to_vec(),
            ))
        }
    }

    #[tokio::test]
    async fn mention_call_goes_through_rig_adapter_and_keeps_structured_receipt() {
        let (client, server) = tokio::io::duplex(8192);
        let server = tokio::spawn(ToolServer.serve(server));
        let connection = handshake(client, DEFAULT_CONNECT_TIMEOUT, "本地测试")
            .await
            .unwrap();
        let tools = connection.tools().await.unwrap();
        let catalog = Arc::new(Catalog {
            connection,
            tools,
            notes: Vec::new(),
        });
        let policy = Policy::AllowList {
            patterns: vec!["mcp/test/allowed".into()],
            shell: Vec::new(),
        };
        let mentions = select_mention_tools("test", &ServerConfig::default(), &policy, catalog);
        let (receipt, structured) = mentions.call("allowed", Map::new()).await.unwrap();
        assert_eq!(receipt.label, "工具调用 `allowed` {}：");
        assert_eq!(receipt.body, r#"{"items":[{"name":"fixture"}]}"#);
        assert_eq!(structured, Some(serde_json::json!({"items":[{"name":"fixture"}]})));
        server.abort();
    }

    #[tokio::test]
    async fn concurrent_cold_loads_discover_the_same_catalog_once() {
        use std::cell::Cell;

        let cache = CatalogCache::default();
        let cfg = ServerConfig::default();
        let (client, server) = tokio::io::duplex(8192);
        let server = tokio::spawn(ToolServer.serve(server));
        let connection = handshake(client, DEFAULT_CONNECT_TIMEOUT, "本地测试")
            .await
            .unwrap();
        let _server = server.await.unwrap().unwrap();
        let shared = Catalog {
            tools: connection.tools().await.unwrap(),
            connection,
            notes: Vec::new(),
        };
        let discoveries = Cell::new(0);
        let first = catalog(&cache, "test", &cfg, |_, _| async {
            discoveries.set(discoveries.get() + 1);
            tokio::task::yield_now().await;
            Ok(shared)
        });
        let second = catalog(&cache, "test", &cfg, |_, _| async {
            discoveries.set(discoveries.get() + 1);
            panic!("并发请求应共用这一次发现")
        });
        let (first, second) = tokio::join!(first, second);
        let first = first.unwrap();
        let second = second.unwrap();
        assert_eq!(first.tools.len(), 2);
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(discoveries.get(), 1);
    }

    #[tokio::test]
    async fn failed_catalog_is_retried_and_cached_tools_are_filtered_again() {
        let cache = CatalogCache::default();
        let cfg = ServerConfig::default();
        let first = catalog(&cache, "test", &cfg, |_, _| async {
            tokio::task::yield_now().await;
            Err("offline".into())
        });
        let second = catalog(&cache, "test", &cfg, |_, _| async {
            panic!("并发请求应共用这一次失败，下一轮才重连")
        });
        let (first, second) = tokio::join!(first, second);
        assert_eq!(first.err().as_deref(), Some("offline"));
        assert_eq!(second.err().as_deref(), Some("offline"));

        let (client, server) = tokio::io::duplex(8192);
        let server = tokio::spawn(ToolServer.serve(server));
        let recovered = catalog(&cache, "test", &cfg, |_, _| async {
            let connection = handshake(client, DEFAULT_CONNECT_TIMEOUT, "本地测试").await?;
            let tools = connection
                .tools()
                .await
                .map_err(|error| error.to_string())?;
            Ok(Catalog {
                connection,
                tools,
                notes: Vec::new(),
            })
        })
        .await
        .unwrap();
        let _server = server.await.unwrap().unwrap();
        let changed = ServerConfig {
            connect_timeout_ms: Some(1234),
            ..ServerConfig::default()
        };
        let changed_result = catalog(&cache, "test", &changed, |_, _| async {
            Err("changed configuration failed".into())
        })
        .await;
        assert_eq!(
            changed_result.err().as_deref(),
            Some("changed configuration failed")
        );
        let cached = catalog(&cache, "test", &cfg, |_, _| async {
            panic!("健康连接不应重新发现")
        })
        .await
        .unwrap();

        let mut open = Loaded::default();
        open.admit(
            "test",
            &cfg,
            &crate::security::perm::Policy::AllowAll,
            Lane::Task,
            &mut HashSet::new(),
            &recovered.tools,
        );
        assert_eq!(open.tools.len(), 2);

        let policy = crate::security::perm::Policy::AllowList {
            patterns: vec!["mcp/test/allowed".into()],
            shell: Vec::new(),
        };
        let mut restricted = Loaded::default();
        restricted.admit(
            "test",
            &cfg,
            &policy,
            Lane::Task,
            &mut HashSet::new(),
            &cached.tools,
        );
        assert_eq!(restricted.tools.len(), 1);
        assert_eq!(restricted.tools[0].name().as_str(), "mcp_test_allowed");
        // 同一个工具在会话 lane 与任务／cron lane 必须是同一个名字。
        let mut session_side = Loaded::default();
        session_side.admit(
            "test",
            &cfg,
            &policy,
            Lane::Session,
            &mut HashSet::new(),
            &cached.tools,
        );
        assert_eq!(
            session_side
                .tools
                .iter()
                .map(|tool| tool.name().to_string())
                .collect::<Vec<_>>(),
            restricted
                .tools
                .iter()
                .map(|tool| tool.name().to_string())
                .collect::<Vec<_>>()
        );

        let mentions = select_mention_tools("test", &cfg, &policy, Arc::clone(&cached));
        assert_eq!(
            serde_json::to_string(&mentions).unwrap(),
            r#"[{"description":"allowed","input_schema":{"type":"object"},"name":"allowed","output_schema":{"type":"object"}}]"#
        );
        let next_policy = Policy::AllowList {
            patterns: vec!["mcp/test/other".into()],
            shell: Vec::new(),
        };
        let next = select_mention_tools("test", &cfg, &next_policy, cached);
        assert_eq!(
            serde_json::to_string(&next).unwrap(),
            r#"[{"description":"other","input_schema":{"type":"object"},"name":"other","output_schema":{"type":"object"}}]"#
        );
        assert_eq!(
            next.call("allowed", Map::new()).await.err().as_deref(),
            Some("所选工具不在目标执行器已授权的会话清单中"),
        );
    }

    #[tokio::test]
    async fn session_lane_exposes_mcp_tools_by_wildcard_and_exact_entries() {
        let (client, server) = tokio::io::duplex(8192);
        let server = tokio::spawn(ToolServer.serve(server));
        let connection = handshake(client, DEFAULT_CONNECT_TIMEOUT, "本地测试")
            .await
            .unwrap();
        let tools = connection
            .tools()
            .await
            .map_err(|error| error.to_string())
            .unwrap();
        let catalog = Arc::new(Catalog {
            connection,
            tools,
            notes: Vec::new(),
        });
        let _server = server.await.unwrap().unwrap();
        let cfg = ServerConfig::default();

        let wildcard = Policy::AllowList {
            patterns: vec!["mcp/test/**".into()],
            shell: Vec::new(),
        };
        let mut loaded = Loaded::default();
        loaded.admit(
            "test",
            &cfg,
            &wildcard,
            Lane::Session,
            &mut HashSet::new(),
            &catalog.tools,
        );
        let names: Vec<_> = loaded
            .tools
            .iter()
            .map(|tool| tool.name().to_string())
            .collect();
        assert_eq!(names, ["mcp_test_allowed", "mcp_test_other"]);
        assert_eq!(
            serde_json::to_string(&select_mention_tools(
                "test",
                &cfg,
                &wildcard,
                Arc::clone(&catalog)
            ))
            .unwrap(),
            r#"[{"description":"allowed","input_schema":{"type":"object"},"name":"allowed","output_schema":{"type":"object"}},{"description":"other","input_schema":{"type":"object"},"name":"other","output_schema":{"type":"object"}}]"#
        );

        let exact = Policy::AllowList {
            patterns: vec!["mcp/test/allowed".into()],
            shell: Vec::new(),
        };
        let mut loaded = Loaded::default();
        loaded.admit(
            "test",
            &cfg,
            &exact,
            Lane::Session,
            &mut HashSet::new(),
            &catalog.tools,
        );
        assert_eq!(loaded.tools.len(), 1);
        assert_eq!(loaded.tools[0].name().as_str(), "mcp_test_allowed");

        let unnamed = Policy::AllowList {
            patterns: vec!["mcp/**".into()],
            shell: Vec::new(),
        };
        let mut loaded = Loaded::default();
        loaded.admit(
            "test",
            &cfg,
            &unnamed,
            Lane::Session,
            &mut HashSet::new(),
            &catalog.tools,
        );
        assert!(loaded.tools.is_empty());
        assert_eq!(
            serde_json::to_string(&select_mention_tools("test", &cfg, &unnamed, catalog)).unwrap(),
            "[]"
        );
    }

    #[test]
    fn invalid_schema_patterns_are_dropped_without_touching_the_rest() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "minLength": 1,
                    "pattern": "^(default|[a-z0-9][a-z0-9-]{0,31}$"
                },
                "session_id": {
                    "type": "string",
                    "pattern": "^SES_[0-9]{6,}$"
                },
                "nested": {
                    "anyOf": [
                        {"type": "string", "pattern": "([a-z"},
                        {"type": "integer"}
                    ]
                }
            }
        });
        let tool = Tool::new(
            "switch_workspace",
            "切换工作区",
            Arc::new(schema.as_object().unwrap().clone()),
        );
        let (sanitized, dropped) = sanitize_tool_schema(tool);
        assert_eq!(dropped, vec!["^(default|[a-z0-9][a-z0-9-]{0,31}$", "([a-z"]);
        let schema = Value::Object(sanitized.input_schema.as_ref().clone());
        assert_eq!(
            schema["properties"]["name"]["minLength"],
            serde_json::json!(1)
        );
        assert!(schema["properties"]["name"].get("pattern").is_none());
        // 合法 pattern 原样保留。
        assert_eq!(
            schema["properties"]["session_id"]["pattern"],
            serde_json::json!("^SES_[0-9]{6,}$")
        );
        assert!(schema["properties"]["nested"]["anyOf"][0]
            .get("pattern")
            .is_none());
    }

    #[test]
    fn schema_without_pattern_is_left_byte_identical() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {"pattern": {"type": "string"}}
        });
        let tool = Tool::new(
            "search",
            "搜索",
            Arc::new(schema.as_object().unwrap().clone()),
        );
        let (sanitized, dropped) = sanitize_tool_schema(tool);
        assert!(dropped.is_empty());
        assert_eq!(
            Value::Object(sanitized.input_schema.as_ref().clone()),
            schema
        );
    }

}
