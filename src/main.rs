mod theme;
mod tui;
mod update;

use rig::prelude::*;
use rig::providers::openai::{OpenAIConfig, Route};
use rig_tools::{Delete, Edit, List, Read, Search, Seen, Shell, Write, workspace};

fn run_update_cli(args: &[String]) -> anyhow::Result<()> {
    for arg in args {
        match arg.as_str() {
            "-h" | "--help" => {
                println!("用法: rumi update\n从 origin/main 拉取、编译 release 并原子替换二进制。");
                return Ok(());
            }
            other if other.starts_with('-') => {
                anyhow::bail!("update 不支持参数 {other}");
            }
            other => {
                anyhow::bail!("update 不支持位置参数 {other}");
            }
        }
    }
    let msg = update::run(update::UpdateOptions { progress: true })
        .map_err(anyhow::Error::msg)?;
    println!("{msg}");
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("update") => return run_update_cli(&args[1..]),
        Some("-h" | "--help") => {
            println!("用法:\n  rumi\n  rumi update");
            return Ok(());
        }
        _ => {}
    }

    let base_url = std::env::var("MAGPIE_BASE_URL")
        .unwrap_or_else(|_| "http://127.0.0.1:3425/v1".to_string());
    let api_key = std::env::var("MAGPIE_API_KEY").unwrap_or_default();
    let model_name = std::env::var("MAGPIE_MODEL")
        .unwrap_or_else(|_| "group/fastest-first".to_string());

    let client = OpenAIConfig::new(api_key)
        .with_base_url(base_url)
        .with_route(Route::Chat)
        .client();

    let cwd = std::env::current_dir()?;
    let mut root = workspace::Root::default();
    root.base = Some(cwd.clone());

    let seen = Seen::default();
    let mut shell = Shell::default();
    shell.launcher.cwd = Some(cwd.clone());

    let agent = AgentBuilder::new(client.completion(&model_name))
        .preamble(
            "You are a concise assistant with access to local file and shell tools. \
             Read files before editing them. Answer directly and accurately based on tool outputs.",
        )
        .tool(Read {
            root: root.clone(),
            seen: seen.clone(),
        })
        .tool(Write {
            root: root.clone(),
            seen: seen.clone(),
        })
        .tool(Edit {
            root: root.clone(),
            seen,
        })
        .tool(Search { root: root.clone() })
        .tool(List { root: root.clone() })
        .tool(Delete { root })
        .tool(shell)
        .default_max_turns(128)
        .build();

    tui::run(agent, model_name, cwd).await
}
