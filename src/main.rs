mod cli;
mod compact;
mod config;
mod guard;
mod inbox;
mod models;
mod notify;
mod sandbox;
mod session;
mod theme;
mod tui;
mod turn;
mod update;

use std::{collections::BTreeMap, path::PathBuf, process::Stdio, sync::{Mutex, OnceLock}, time::Duration};

use rig::prelude::*;
use rig::providers::openai::{OpenAIConfig, Route};
use rig::tool::rmcp::{McpConnection, client_config};
use rig_agent::tool::server::{ToolServer, ToolServerHandle};
use rig_core::{message::{AssistantContent, Message, ToolName}, tool::{DynamicTool, ToolExecutionError, ToolOutput}};
use rig_tools::{Delete, Edit, List, Read, Search, Seen, Shell, Write, workspace};
use rmcp::{ServiceExt, transport::{StreamableHttpClientTransport, TokioChildProcess}};
use tokio::process::Command;

fn run_update_cli(args: &[String]) -> anyhow::Result<()> {
    if let Some(arg) = args.first() {
        match arg.as_str() {
            "-h" | "--help" => { println!("用法: rumi update\n检查并安装最新版本：从远端拉取源码、编译后替换当前程序。"); return Ok(()); }
            other if other.starts_with('-') => anyhow::bail!("update 不支持参数 {other}"),
            other => anyhow::bail!("update 不支持位置参数 {other}"),
        }
    }
    let msg = update::run(update::UpdateOptions { progress: true }).map_err(anyhow::Error::msg)?;
    println!("{msg}");
    Ok(())
}

pub(crate) fn data_dir() -> Option<PathBuf> { std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".rumi")) }
/// 会话里自称的名字：`~/.rumi/config.json` 声明的 `agent_name`（如 manas），没声明就是 rumi。
pub(crate) fn agent_name() -> String { crate::config::agent_name() }

/// 把 preamble 第一句的 `你是 rumi` 换成声明的名字（其他内容不动）。
fn preamble_with_name(base: &str, name: &str) -> String {
    if name == "rumi" { base.to_string() } else { base.replacen("你是 rumi", &format!("你是 {name}"), 1) }
}


/// `0.4.0`：`--version`、preamble、TUI 右下角共用（只显示版本号；`build.rs` 的 `RUMI_GIT_SHA` 只留给自更新比较，不外显）。
pub(crate) fn version_tag() -> String { env!("CARGO_PKG_VERSION").to_string() }

/// MCP server 握手 `instructions` 的寄存处：server 名 → 说明正文（去空白、超长截断）。
/// 懒加载网关在 [`expand_server`] 连上时写入；[`mcp_instructions_block`] 每轮拼到 preamble 后面，
/// 让 server 自带的说明（如 aide 的 duty.md）真正进到模型眼前，而不是握手完就丢。
static SERVER_INSTRUCTIONS: OnceLock<Mutex<BTreeMap<String, String>>> = OnceLock::new();

/// 单个 server 说明的上限字数：只留一句话简介与 duty 路径，细节让模型自己读文件，不挤占上下文。
const MAX_INSTRUCTION_CHARS: usize = 600;

fn instructions_registry() -> &'static Mutex<BTreeMap<String, String>> {
    SERVER_INSTRUCTIONS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// 记下某个 server 的 instructions；空白丢弃、家目录脱敏、超长截断（末尾标注截断）。
pub(crate) fn remember_instructions(server: &str, raw: Option<&str>) {
    let Some(text) = raw.map(str::trim).filter(|t| !t.is_empty()).map(|t| turn::redact_home(t, turn::home_dir().as_deref())) else { return };
    let capped = if text.chars().count() > MAX_INSTRUCTION_CHARS {
        let mut out: String = text.chars().take(MAX_INSTRUCTION_CHARS).collect();
        out.push_str("\n…（已截断，细节读该执行器目录的 duty 文档）");
        out
    } else {
        text
    };
    instructions_registry().lock().unwrap_or_else(|e| e.into_inner()).insert(server.to_string(), capped);
}

/// 已加载 server 的说明字数；该 server 没有说明时返回 `None`。
fn instruction_chars(server: &str) -> Option<usize> {
    instructions_registry().lock().unwrap_or_else(|e| e.into_inner()).get(server).map(|t| t.chars().count())
}

/// 所有已加载 server 的 instructions 拼成一段，供每轮 preamble 追加；没有则空串。
pub(crate) fn mcp_instructions_block() -> String {
    let map = instructions_registry().lock().unwrap_or_else(|e| e.into_inner());
    if map.is_empty() { return String::new(); }
    let mut out = String::from("\n\nMCP server 简介：");
    for (server, text) in map.iter() {
        out.push_str(&format!("\n\n### {server}\n{text}"));
    }
    out
}

/// 读 `~/.rumi/mcp.json`（或 `RUMI_MCP_CONFIG`）里启用的 server；网关每次调用都读一次（小文件，几微秒），故改配置无需重启。
fn mcp_servers() -> serde_json::Map<String, serde_json::Value> {
    let Some(path) = std::env::var_os("RUMI_MCP_CONFIG").map(PathBuf::from).or_else(|| data_dir().map(|d| d.join("mcp.json"))) else { return Default::default() };
    let Ok(raw) = std::fs::read_to_string(&path) else { return Default::default() };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw).map_err(|e| eprintln!("[rumi] MCP 配置有误，已忽略：{e}")) else { return Default::default() };
    val.get("mcpServers").or_else(|| val.get("servers")).and_then(serde_json::Value::as_object).cloned().unwrap_or_default()
}

/// preamble 里的 MCP 段（说明段 ＋ 可用 server 名单）；没配任何 server 时返回空串，MCP 提示词整段不注入。
fn mcp_preamble(servers: &serde_json::Map<String, serde_json::Value>) -> String {
    if servers.is_empty() { return String::new(); }
    format!("\n\n{}\n可用 MCP server：{}", include_str!("preamble_mcp.md").trim_end(), servers.keys().map(String::as_str).collect::<Vec<_>>().join("、"))
}

/// MCP 懒加载网关：启动不握手任何 server；模型点名 `server` 才连接一次，按 `tools` 白名单把该 server 的工具注册进注册表（`<server>__<tool>`），已加载时只回注册表里的名字（内存查表，不重连）。每次调用重读 `mcp.json`，改配置无需重启；省略 `server` 列出当前可用。
fn mcp_gateway(handle: ToolServerHandle) -> DynamicTool {
    DynamicTool::new(ToolName::new("mcp").expect("合法工具名"), "按需加载 MCP server 的工具。", serde_json::json!({
        "type": "object", "properties": { "server": { "type": "string" } }, "additionalProperties": false,
    }), move |args| {
        let handle = handle.clone();
        Box::pin(async move {
            let servers = mcp_servers();
            let pick = args.get("server").and_then(serde_json::Value::as_str).unwrap_or_default().trim().to_string();
            if pick.is_empty() { return Ok(ToolOutput::text(format!("可用 MCP server：{}", servers.keys().map(String::as_str).collect::<Vec<_>>().join("、")))); }
            let prefix = format!("{pick}__");
            let names: Vec<String> = handle.toolset().iter().filter(|(n, _)| n.starts_with(&prefix)).map(|(n, _)| n.to_string()).collect();
            if !names.is_empty() { return Ok(ToolOutput::text(format!("{pick} 已加载：{}", names.join(" ")))); }
            let Some(cfg) = servers.get(&pick) else {
                return Err(ToolExecutionError::invalid_args(format!("未配置 MCP server `{pick}`；可用：{}", servers.keys().map(String::as_str).collect::<Vec<_>>().join("、"))));
            };
            match expand_server(&pick, cfg, &handle).await {
                Ok(names) if names.is_empty() => Ok(ToolOutput::text(format!("{pick}：tools 白名单未匹配到任何工具"))),
                Ok(names) => {
                    let mut msg = format!("{pick} 已加载 {} 个工具，此后可直接调用：{}", names.len(), names.join(" "));
                    if let Some(n) = instruction_chars(&pick) { msg.push_str(&format!("（该 server 的 instructions 共 {n} 字，已注入系统提示）")); }
                    Ok(ToolOutput::text(msg))
                }
                Err(err) => Ok(ToolOutput::text(format!("{pick} 加载失败：{err}"))),
            }
        })
    })
}

/// 单个 server 的握手：连上后按 `tools` 白名单把它的工具注册进注册表，返回注册出的名字（`<server>__<tool>`）。
async fn expand_server(server: &str, cfg: &serde_json::Value, handle: &ToolServerHandle) -> Result<Vec<String>, String> {
    let allow: Vec<String> = cfg.get("tools").and_then(serde_json::Value::as_array)
        .map(|a| a.iter().filter_map(serde_json::Value::as_str).map(str::to_string).collect()).unwrap_or_default();
    let info = client_config("rumi", env!("CARGO_PKG_VERSION"));
    let (tools, instructions) = if let Some(url) = cfg.get("url").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()) {
        connect_mcp(info, StreamableHttpClientTransport::from_uri(url)).await
    } else if let Some(program) = cfg.get("command").and_then(serde_json::Value::as_str) {
        let mut cmd = Command::new(program);
        if let Some(args) = cfg.get("args").and_then(serde_json::Value::as_array) { cmd.args(args.iter().filter_map(serde_json::Value::as_str)); }
        if let Some(env) = cfg.get("env").and_then(serde_json::Value::as_object) { for (k, v) in env { if let Some(s) = v.as_str() { cmd.env(k, s); } } }
        match TokioChildProcess::builder(cmd).stderr(Stdio::null()).spawn() { Ok((t, _)) => connect_mcp(info, t).await, Err(e) => Err(e.to_string()) }
    } else { Err("缺少 url 或 command".to_string()) }?;
    remember_instructions(server, instructions.as_deref());
    let mut names = Vec::new();
    for tool in tools.into_iter().filter(|t| allow.is_empty() || allow.iter().any(|p| p == "*" || p.eq_ignore_ascii_case(t.name()))) {
        let name = format!("{server}__{}", tool.name());
        if let Some(dynamic) = ToolName::new(name.clone()).ok().and_then(|n| DynamicTool::try_from(tool.with_name(n)).ok()) {
            handle.add_dynamic_tool(dynamic);
            names.push(name);
        }
    }
    Ok(names)
}

/// 从历史消息里提取实际调用过的 MCP server 前缀（如 `aide__send` → `aide`），保持首次出现顺序且去重。
fn used_mcp_servers(messages: &[Message]) -> Vec<String> {
    let mut out = Vec::new();
    for msg in messages {
        let Message::Assistant(assistant) = msg else { continue };
        for item in &assistant.content {
            let AssistantContent::ToolCall(call) = item else { continue };
            let Some((server, _)) = call.function.name.as_str().split_once("__") else { continue };
            if !server.is_empty() && !out.iter().any(|s| s == server) {
                out.push(server.to_string());
            }
        }
    }
    out
}

/// 启动时要恢复的 MCP server：历史里用过的（配置仍在）＋ `mcp.json` 里标了 `autoLoad: true` 的常驻 server；去重保序。
fn restore_mcp_servers(used: Vec<String>, servers: &serde_json::Map<String, serde_json::Value>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let auto = servers.iter()
        .filter(|(_, cfg)| cfg.get("autoLoad").and_then(serde_json::Value::as_bool).unwrap_or(false))
        .map(|(name, _)| name.clone());
    for name in used.into_iter().chain(auto) {
        if servers.contains_key(&name) && !out.iter().any(|s| s == &name) {
            out.push(name);
        }
    }
    out
}

/// 后台静默恢复 MCP server（历史里用过的＋autoLoad 常驻的），避免重启后工具缺失、模型退回 shell。
/// 只在 TUI 启动时调用；headless 仍按需（模型调 `mcp` 网关才加载）。
fn spawn_mcp_restore(handle: ToolServerHandle, cwd: PathBuf) {
    tokio::spawn(async move {
        let messages = tui::history::load(&cwd).messages;
        let used = used_mcp_servers(&messages);
        let servers = mcp_servers();
        for name in restore_mcp_servers(used, &servers) {
            let prefix = format!("{name}__");
            if handle.toolset().iter().any(|(n, _)| n.starts_with(&prefix)) { continue; }
            if let Some(cfg) = servers.get(&name) {
                let _ = expand_server(&name, cfg, &handle).await;
            }
        }
    });
}

async fn connect_mcp<T, E, A>(info: rmcp::model::ClientConfig, transport: T) -> Result<(Vec<rig::tool::rmcp::McpTool>, Option<String>), String>
where T: rmcp::transport::IntoTransport<rmcp::RoleClient, E, A>, E: std::error::Error + Send + Sync + 'static {
    let client = tokio::time::timeout(Duration::from_secs(5), info.serve(transport)).await
        .map_err(|_| "连接超时".to_string())?.map_err(|e| e.to_string())?;
    let conn = McpConnection::new(client);
    // 握手回执里 server 自带的 instructions（MCP `initialize.instructions`），取不到就是没写。
    let instructions = conn.peer().peer_info().and_then(|info| info.instructions.clone());
    let tools = conn.tools().await.map_err(|e| e.to_string())?;
    Ok((tools, instructions))
}

/// 轮次与输出预算：`llm.json`（或 `RUMI_MAX_TURNS` / `RUMI_MAX_TOKENS`）可调，`params` 原样透传给网关。
struct Knobs { max_turns: usize, max_tokens: Option<u64>, params: Option<serde_json::Value> }

fn knobs_of(llm: &serde_json::Value) -> Knobs {
    let num = |env: &str, key: &str| std::env::var(env).ok().and_then(|s| s.trim().parse::<u64>().ok())
        .or_else(|| llm.get(key).and_then(serde_json::Value::as_u64)).filter(|n| *n > 0);
    Knobs {
        max_turns: num("RUMI_MAX_TURNS", "max_turns").unwrap_or(128) as usize,
        max_tokens: num("RUMI_MAX_TOKENS", "max_tokens"),
        params: llm.get("params").filter(|v| v.is_object()).cloned(),
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // 裸 `rumi` 的交互启动先决定去向：`RUMI_ATTACH` 设了就去接那台机器的会话，否则本机自托管进 tmux
    //（exec 成功不返回；不满足条件就照常直跑 TUI）。
    if args.is_empty() { session::enter()?; }
    let headless = match args.first().map(String::as_str) {
        None => None,
        Some("run") => {
            if args.len() == 2 && matches!(args[1].as_str(), "-h" | "--help") { println!("{}", cli::RUN_HELP); return Ok(()); }
            Some(cli::run_args(&args[1..])?)
        }
        Some("send") => {
            if args.len() == 2 && matches!(args[1].as_str(), "-h" | "--help") { println!("{}", cli::SEND_HELP); return Ok(()); }
            return cli::send(&args[1..]);
        }
        Some("update") => return run_update_cli(&args[1..]),
        Some("land") => return session::land(&args[1..]),
        Some("-V" | "--version") => { println!("rumi {}", version_tag()); return Ok(()); }
        Some("-h" | "--help") => { println!("用法:\n  rumi\n  rumi update\n  {}\n  {}\n  {}\n\n选项:\n  -h, --help     显示帮助\n  -V, --version  显示版本", cli::RUN_HELP.trim_start_matches("用法: "), cli::SEND_HELP.trim_start_matches("用法: "), session::LAND_HELP.trim_start_matches("用法: ")); return Ok(()); }
        Some(other) => anyhow::bail!("未知命令：{other}（运行 rumi --help）"),
    };

    let llm: serde_json::Value = data_dir().and_then(|d| std::fs::read_to_string(d.join("llm.json")).ok()).and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    let opt = |env, key| std::env::var(env).ok().or_else(|| llm.get(key).and_then(|v| v.as_str()).map(str::to_string)).filter(|s| !s.is_empty());
    // 没配就走 magpie 默认（127.0.0.1:3425 / group/fastest-first），不要求先建 llm.json。
    let base_url = opt("MAGPIE_BASE_URL", "url").unwrap_or_else(|| "http://127.0.0.1:3425/v1".to_string()).trim_end_matches('/').trim_end_matches("/chat/completions").to_string();
    // 可选模型清单（`/model` 用，一次 GET）：拿不到就空着（下面只补当前模型一条，仍能列/选回当前）。
    // 每个都注册成 rig 的一条路由（标签＝网关模型名），`/model` 切换靠 `Select(标签)`，不重建 agent。
    let (mut model_options, list_err) = match models::gateway_models(&base_url).await {
        Ok(list) => (list, None),
        Err(err) => (Vec::new(), Some(err.to_string())),
    };
    let model_name = match opt("MAGPIE_MODEL", "model") {
        Some(m) => m,
        None => {
            // 没配模型名：取清单第一个 id，并回填 llm.json。
            let m = model_options.first().map(|m| m.id.clone())
                .ok_or_else(|| anyhow::anyhow!("没配模型名，自动从网关取也失败：{}（可在 ~/.rumi/llm.json 里填 model）", list_err.unwrap_or_else(|| "网关没给出模型".to_string())))?;
            models::backfill_llm(&base_url, &m);
            m
        }
    };
    if !model_options.iter().any(|m| m.id == model_name) {
        model_options.insert(0, models::ModelOption { id: model_name.clone(), name: model_name.clone() });
    }
    let current_model: models::CurrentModel = std::sync::Arc::new(std::sync::Mutex::new(model_name.clone()));
    let knobs = knobs_of(&llm);
    let client = OpenAIConfig::new(opt("MAGPIE_API_KEY", "api_key").unwrap_or_default()).with_base_url(base_url).with_route(Route::Chat).client();

    let cwd = match headless.as_ref() {
        Some((cwd, _, _)) => cwd.clone(),
        None => std::env::current_dir()?,
    };
    // headless 轮进 macOS 沙箱：不靠授权身份也不靠提示词，受保护目录（~/Documents 等）在内核层就拒
    if headless.is_some() { sandbox::enter(&cwd)?; }
    let root = workspace::Root { base: Some(cwd.clone()), ..Default::default() };
    let seen = Seen::default();
    let mut shell = Shell::default();
    shell.launcher.cwd = Some(cwd.clone());

    let handle = ToolServer::new().owner("rumi").run();
    if headless.is_none() { spawn_mcp_restore(handle.clone(), cwd.clone()); }
    let steer = tui::SteerQueue::default();
    let stats = turn::StatsHandle::default();
    // 基础 preamble 随二进制走（src/preamble.md），后面接工作目录与 MCP 段（没配 server 就没有）；MCP server 简介由 ContextHook 每轮追在最后。
    let name = agent_name();
    let mut preamble = format!(
        "{}\nrumi 版本：{}\n工作目录：{}{}",
        preamble_with_name(include_str!("preamble.md").trim_end(), &name),
        version_tag(),
        turn::redact_home(&cwd.to_string_lossy(), turn::home_dir().as_deref()),
        mcp_preamble(&mcp_servers()),
    );
    // 选项链接只有 TUI 能点：只在 TUI 启动时注入写法说明，headless 不带。
    if headless.is_none() {
        preamble.push_str("\n\n");
        preamble.push_str(include_str!("preamble_choice.md").trim());
    }
    let mut builder = AgentBuilder::new(client.completion(&model_name))
        .preamble(&preamble)
        .add_hook(turn::ContextHook::new(steer.clone(), stats.clone(), preamble.clone()).with_model(current_model.clone()))
        .tool_server_handle(handle.clone())
        .tool(Read { root: root.clone(), seen: seen.clone() }).tool(Write { root: root.clone(), seen: seen.clone() })
        .tool(Edit { root: root.clone(), seen }).tool(guard::GuardedSearch(Search { root: root.clone() }))
        .tool(guard::GuardedList(List { root: root.clone() })).tool(Delete { root }).tool(guard::GuardedShell(shell))
        .dynamic_tool(mcp_gateway(handle))
        .default_max_turns(knobs.max_turns);
    for m in &model_options { builder = builder.model_route(m.id.clone(), client.completion(&m.id)); }
    if let Some(n) = knobs.max_tokens { builder = builder.max_tokens(n); }
    if let Some(p) = knobs.params { builder = builder.additional_params(p); }
    let agent = builder.build();
    match headless {
        Some((_, trace, prompt)) => cli::headless(&agent, prompt, &model_name, trace.as_deref(), &stats).await,
        None => tui::run(agent, steer, models::ModelCtl { options: model_options, current: current_model }, cwd, stats, client).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preamble_name_follows_declaration() {
        let base = include_str!("preamble.md").trim_end();
        assert!(preamble_with_name(base, "rumi").starts_with("你是 rumi"), "没声明时还是 rumi");
        assert!(preamble_with_name(base, "manas").starts_with("你是 manas"), "声明了就用声明的名字");
        assert_eq!(preamble_with_name(base, "manas").matches("manas").count(), 1, "只换第一句的名字");
    }

    #[test]
    fn mcp_preamble_absent_without_any_server() {
        assert!(mcp_preamble(&Default::default()).is_empty(), "没配 MCP 时不注入任何 MCP 提示词");
        assert!(!include_str!("preamble.md").contains("MCP"), "基础 preamble 里不该常驻 MCP 字样");
        let mut one = serde_json::Map::new();
        one.insert("aide".into(), serde_json::json!({"command": "aide"}));
        let block = mcp_preamble(&one);
        assert!(block.contains("MCP："), "配了就带说明段：{block}");
        assert!(block.contains("可用 MCP server：aide"), "配了就带名单：{block}");
        assert!(block.contains("没有 `mcp__` 前缀"), "要写明工具名没有 mcp__ 前缀（模型拼错前缀会被判 unknown tool）：{block}");
    }

    #[test]
    fn version_tag_is_bare_package_version() {
        assert_eq!(version_tag(), env!("CARGO_PKG_VERSION"), "只显示版本号");
        assert!(!version_tag().contains(env!("RUMI_GIT_SHA")), "外显不带短 sha（sha 只留给自更新比较）");
    }

    #[test]
    fn used_mcp_servers_extracts_unique_prefixes() {
        use rig_core::message::{AssistantMessage, CallId, ToolCall, ToolFunction};
        use rig_core::serde_json::Map;
        let tc = |name: &str| AssistantContent::ToolCall(ToolCall {
            id: CallId::from_wire("c1"),
            function: ToolFunction { name: ToolName::new(name).unwrap(), arguments: Map::new(), invalid_arguments: None },
            native: None,
        });
        let msgs = vec![
            Message::Assistant(AssistantMessage::new(vec![tc("read"), tc("aide__send"), tc("aide__get_session"), tc("note__list")])),
            Message::Assistant(AssistantMessage::new(vec![tc("tasks__board"), tc("aide__send")])),
        ];
        assert_eq!(used_mcp_servers(&msgs), vec!["aide", "note", "tasks"]);
    }

    #[test]
    fn restore_servers_include_autoload_and_skip_unknown() {
        let servers = serde_json::json!({
            "manas": {"command": "m"},
            "aide": {"command": "a", "autoLoad": true},
            "figma": {"command": "f"},
        });
        let map = servers.as_object().unwrap().clone();
        assert_eq!(restore_mcp_servers(vec!["figma".into(), "gone".into()], &map), vec!["figma", "aide"]);
        assert_eq!(restore_mcp_servers(vec!["aide".into()], &map), vec!["aide"], "用过的 autoLoad 不重复");
        assert_eq!(restore_mcp_servers(vec![], &map), vec!["aide"], "没用过历史也能恢复常驻 server");
    }

    #[test]
    fn mcp_instructions_reach_the_model_preamble() {
        assert!(mcp_instructions_block().is_empty(), "无事前为空");
        remember_instructions("aide", Some("  用 send 前先读 §6。\n"));
        remember_instructions("note", Some("   "));
        remember_instructions("tasks", None);
        remember_instructions("big", Some(&"字".repeat(MAX_INSTRUCTION_CHARS + 10)));
        let block = mcp_instructions_block();
        assert!(block.contains("### aide\n用 send 前先读 §6。"), "说明去空白后按 server 分段注入：{block}");
        assert!(!block.contains("### note") && !block.contains("### tasks"), "空白/缺失的说明不注入");
        assert!(block.contains("已截断"), "超长说明截断");
        assert_eq!(instruction_chars("aide"), Some("用 send 前先读 §6。".chars().count()));
        assert_eq!(instruction_chars("note"), None);
    }
}
