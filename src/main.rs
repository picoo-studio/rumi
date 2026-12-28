mod theme;
mod tui;
mod update;

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use rig::prelude::*;
use rig::providers::openai::{OpenAIConfig, Route};
use rig::tool::rmcp::{McpConnection, client_config};
use rig_core::message::ToolName;
use rig_core::tool::DynamicTool;
use rig_tools::{Delete, Edit, List, Read, Search, Seen, Shell, Write, workspace};
use rmcp::ServiceExt;
use rmcp::transport::TokioChildProcess;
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

async fn load_aide_tools() -> Vec<DynamicTool> {
    if std::env::var_os("RUMI_AIDE_DISABLE").is_some_and(|v| v == "1" || v == "true") { return Vec::new(); }
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else { return Vec::new() };
    let env_or = |k, rel| std::env::var_os(k).map(PathBuf::from).unwrap_or_else(|| home.join(rel));
    let (script, config) = (env_or("RUMI_AIDE_MCP_SCRIPT", ".rumi/executors/aide/mcp.py"), env_or("RUMI_AIDE_CONFIG", ".rumi/executors/aide/config.json"));
    if !script.is_file() || !config.is_file() { return Vec::new(); }
    let mut cmd = Command::new("python3");
    cmd.arg("-B").arg(script).arg(config);
    let Ok((transport, _)) = TokioChildProcess::builder(cmd).stderr(Stdio::null()).spawn() else { return Vec::new() };
    let Ok(Ok(client)) = tokio::time::timeout(Duration::from_secs(5), client_config("rumi", env!("CARGO_PKG_VERSION")).serve(transport)).await else { return Vec::new() };
    let Ok(tools) = McpConnection::new(client).tools().await else { return Vec::new() };
    tools.into_iter().filter_map(|t| {
        let name = ToolName::new(format!("aide__{}", t.name())).ok()?;
        DynamicTool::try_from(t.with_name(name)).ok()
    }).collect()
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("update") => return run_update_cli(&args[1..]),
        Some("-h" | "--help") => { println!("用法:\n  rumi\n  rumi update"); return Ok(()); }
        _ => {}
    }

    let base_url = std::env::var("MAGPIE_BASE_URL").unwrap_or_else(|_| "http://127.0.0.1:3425/v1".to_string());
    let api_key = std::env::var("MAGPIE_API_KEY").unwrap_or_default();
    let model_name = std::env::var("MAGPIE_MODEL").unwrap_or_else(|_| "group/fastest-first".to_string());
    let client = OpenAIConfig::new(api_key).with_base_url(base_url).with_route(Route::Chat).client();

    let cwd = std::env::current_dir()?;
    let root = workspace::Root { base: Some(cwd.clone()), ..Default::default() };
    let seen = Seen::default();
    let mut shell = Shell::default();
    shell.launcher.cwd = Some(cwd.clone());

    let mcp_tools = load_aide_tools().await;
    let mut builder = AgentBuilder::new(client.completion(&model_name))
        .preamble("You are a concise assistant with access to local file, shell, and optional aide__* MCP tools. Read files before editing them. Answer directly and accurately based on tool outputs.")
        .tool(Read { root: root.clone(), seen: seen.clone() })
        .tool(Write { root: root.clone(), seen: seen.clone() })
        .tool(Edit { root: root.clone(), seen })
        .tool(Search { root: root.clone() })
        .tool(List { root: root.clone() })
        .tool(Delete { root })
        .tool(shell)
        .default_max_turns(128);
    if !mcp_tools.is_empty() { builder = builder.dynamic_tools(mcp_tools); }
    tui::run(builder.build(), model_name, cwd).await
}
