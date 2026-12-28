mod theme;
mod tui;
mod update;

use std::{path::PathBuf, process::Stdio, time::Duration};

use rig::prelude::*;
use rig::providers::openai::{OpenAIConfig, Route};
use rig::tool::rmcp::{McpConnection, client_config};
use rig_core::{message::ToolName, tool::DynamicTool};
use rig_tools::{Delete, Edit, List, Read, Search, Seen, Shell, Write, workspace};
use rmcp::{ServiceExt, transport::{StreamableHttpClientTransport, TokioChildProcess}};
use tokio::process::Command;

fn run_update_cli(args: &[String]) -> anyhow::Result<()> {
    for arg in args {
        match arg.as_str() {
            "-h" | "--help" => { println!("用法: rumi update\n从 origin/main 拉取、编译 release 并原子替换二进制。"); return Ok(()); }
            other if other.starts_with('-') => anyhow::bail!("update 不支持参数 {other}"),
            other => anyhow::bail!("update 不支持位置参数 {other}"),
        }
    }
    let msg = update::run(update::UpdateOptions { progress: true }).map_err(anyhow::Error::msg)?;
    println!("{msg}");
    Ok(())
}

/// 所有 server 并行握手；`tools` 白名单（支持 `*`，缺省全量）收窄注册进 agent 的工具集。
async fn load_mcp_tools() -> Vec<DynamicTool> {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else { return Vec::new() };
    let path = std::env::var_os("RUMI_MCP_CONFIG").map(PathBuf::from).unwrap_or_else(|| home.join(".rumi/mcp.json"));
    let Ok(raw) = std::fs::read_to_string(&path) else { return Vec::new() };
    let val: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => { eprintln!("[rumi] mcp.json 解析失败：{e}"); return Vec::new(); }
    };
    let Some(servers) = val.get("mcpServers").or_else(|| val.get("servers")).and_then(serde_json::Value::as_object) else { return Vec::new() };
    let on = |cfg: &serde_json::Value| cfg.get("disabled").and_then(serde_json::Value::as_bool) != Some(true) && cfg.get("enabled").and_then(serde_json::Value::as_bool) != Some(false);
    let live = servers.iter().filter(|(_, cfg)| on(cfg)).map(|(server, cfg)| connect_server(server, cfg));
    let mut out = Vec::new();
    for (server, allow, res) in futures::future::join_all(live).await {
        match res {
            Ok(tools) => {
                let before = out.len();
                out.extend(tools.into_iter().filter(|t| allow.is_empty() || allow.iter().any(|p| p == "*" || p.eq_ignore_ascii_case(t.name())))
                    .filter_map(|t| { let name = ToolName::new(format!("{server}__{}", t.name())).ok()?; DynamicTool::try_from(t.with_name(name)).ok() }));
                if out.len() == before && !allow.is_empty() { eprintln!("[rumi] MCP {server}：tools 白名单未匹配到任何工具"); }
            }
            Err(err) => eprintln!("[rumi] MCP {server} 加载失败：{err}"),
        }
    }
    out
}

/// 单个 server 的握手；返回 `(server, tools 白名单, 连接结果)`，便于并行后统一过滤。
async fn connect_server(server: &str, cfg: &serde_json::Value) -> (String, Vec<String>, Result<Vec<rig::tool::rmcp::McpTool>, String>) {
    let allow: Vec<String> = cfg.get("tools").and_then(serde_json::Value::as_array)
        .map(|a| a.iter().filter_map(serde_json::Value::as_str).map(str::to_string).collect()).unwrap_or_default();
    let info = client_config("rumi", env!("CARGO_PKG_VERSION"));
    let res = if let Some(url) = cfg.get("url").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()) {
        connect_mcp(info, StreamableHttpClientTransport::from_uri(url)).await
    } else if let Some(program) = cfg.get("command").and_then(serde_json::Value::as_str) {
        let mut cmd = Command::new(program);
        if let Some(args) = cfg.get("args").and_then(serde_json::Value::as_array) { cmd.args(args.iter().filter_map(serde_json::Value::as_str)); }
        if let Some(env) = cfg.get("env").and_then(serde_json::Value::as_object) { for (k, v) in env { if let Some(s) = v.as_str() { cmd.env(k, s); } } }
        match TokioChildProcess::builder(cmd).stderr(Stdio::null()).spawn() {
            Ok((t, _)) => connect_mcp(info, t).await,
            Err(e) => Err(e.to_string()),
        }
    } else { Err("缺少 url 或 command".to_string()) };
    (server.to_string(), allow, res)
}

async fn connect_mcp<T, E, A>(info: rmcp::model::ClientConfig, transport: T) -> Result<Vec<rig::tool::rmcp::McpTool>, String>
where T: rmcp::transport::IntoTransport<rmcp::RoleClient, E, A>, E: std::error::Error + Send + Sync + 'static {
    let client = tokio::time::timeout(Duration::from_secs(5), info.serve(transport)).await
        .map_err(|_| "连接超时".to_string())?.map_err(|e| e.to_string())?;
    McpConnection::new(client).tools().await.map_err(|e| e.to_string())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("update") => return run_update_cli(&args[1..]),
        Some("-V" | "--version") => { println!("rumi {}", env!("CARGO_PKG_VERSION")); return Ok(()); }
        Some("-h" | "--help") => { println!("用法:\n  rumi\n  rumi update\n\n选项:\n  -h, --help     显示帮助\n  -V, --version  显示版本"); return Ok(()); }
        _ => {}
    }

    let llm: serde_json::Value = std::env::var_os("HOME").and_then(|h| std::fs::read_to_string(PathBuf::from(h).join(".rumi/llm.json")).ok()).and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    let opt = |env, key| std::env::var(env).ok().or_else(|| llm.get(key).and_then(|v| v.as_str()).map(str::to_string)).filter(|s| !s.is_empty());
    let base_url = opt("MAGPIE_BASE_URL", "url").ok_or_else(|| anyhow::anyhow!("缺少 LLM 地址：请配置 ~/.rumi/llm.json 的 url 或 MAGPIE_BASE_URL"))?.trim_end_matches('/').trim_end_matches("/chat/completions").to_string();
    let model_name = opt("MAGPIE_MODEL", "model").ok_or_else(|| anyhow::anyhow!("缺少模型名：请配置 ~/.rumi/llm.json 的 model 或 MAGPIE_MODEL"))?;
    let client = OpenAIConfig::new(opt("MAGPIE_API_KEY", "api_key").unwrap_or_default()).with_base_url(base_url).with_route(Route::Chat).client();

    let cwd = std::env::current_dir()?;
    let root = workspace::Root { base: Some(cwd.clone()), ..Default::default() };
    let seen = Seen::default();
    let mut shell = Shell::default();
    shell.launcher.cwd = Some(cwd.clone());

    let mcp_tools = load_mcp_tools().await;
    let mut builder = AgentBuilder::new(client.completion(&model_name))
        .preamble("You are a concise assistant with access to local file, shell, and optional MCP tools. Read files before editing them. Answer directly and accurately based on tool outputs.")
        .tool(Read { root: root.clone(), seen: seen.clone() }).tool(Write { root: root.clone(), seen: seen.clone() })
        .tool(Edit { root: root.clone(), seen }).tool(Search { root: root.clone() })
        .tool(List { root: root.clone() }).tool(Delete { root }).tool(shell)
        .default_max_turns(128);
    if !mcp_tools.is_empty() { builder = builder.dynamic_tools(mcp_tools); }
    tui::run(builder.build(), model_name, cwd).await
}
