use std::io::{self, Write};
use std::path::PathBuf;

use anyhow::{Context, bail};
use rig_agent::agent::Agent;
use tokio::sync::mpsc;

use crate::turn::{self, AgentMsg};

pub(crate) const RUN_HELP: &str = "用法: rumi run --headless [--cwd <目录>] -- <消息>";
pub(crate) const SEND_HELP: &str = "用法: rumi send --session <会话 ID> -- <消息>";

fn split_prompt<'a>(args: &'a [String], usage: &str) -> anyhow::Result<(&'a [String], &'a str)> {
    let (opts, prompt) = args.split_at(args.iter().position(|v| v == "--").context(usage.to_string())?);
    match prompt {
        [_, msg] if !msg.trim().is_empty() => Ok((opts, msg)),
        _ => bail!("{usage}（消息须为一个非空参数）"),
    }
}

pub(crate) fn run_args(args: &[String]) -> anyhow::Result<(PathBuf, &str)> {
    let (opts, prompt) = split_prompt(args, RUN_HELP)?;
    let cwd = match opts {
        [flag] if flag == "--headless" => std::env::current_dir()?,
        [flag, opt, dir] if flag == "--headless" && opt == "--cwd" => PathBuf::from(dir),
        _ => bail!("{RUN_HELP}"),
    };
    let cwd = cwd.canonicalize().with_context(|| format!("找不到工作目录：{}", cwd.display()))?;
    anyhow::ensure!(cwd.is_dir(), "工作路径不是目录：{}", cwd.display());
    Ok((cwd, prompt))
}

pub(crate) fn send(args: &[String]) -> anyhow::Result<()> {
    let (opts, prompt) = split_prompt(args, SEND_HELP)?;
    let [flag, id] = opts else { bail!("{SEND_HELP}") };
    anyhow::ensure!(flag == "--session", "{SEND_HELP}");
    crate::inbox::send(id, prompt)?;
    println!("已入队：{id}（不代表执行完成）");
    Ok(())
}

pub(crate) async fn headless(agent: &Agent, prompt: &str) -> anyhow::Result<()> {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let work = async move { turn::run(agent, prompt.into(), Vec::new(), &tx).await };
    let result = async {
        while let Some(event) = rx.recv().await {
            match event {
                AgentMsg::Finished { output, .. } => return Ok(output),
                AgentMsg::Failed(err) => bail!("{err}"),
                _ => {}
            }
        }
        bail!("运行结束，但未收到最终回执")
    };
    let (_, output) = tokio::join!(work, result);
    writeln!(io::stdout().lock(), "{}", output?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_explicit_workspace_and_preserves_a_single_multiline_prompt() {
        let args = ["--headless", "--cwd", ".", "--", "查状态\n仅只读"].map(str::to_owned);
        let (cwd, prompt) = run_args(&args).unwrap();
        assert_eq!(cwd, std::env::current_dir().unwrap().canonicalize().unwrap());
        assert_eq!(prompt, "查状态\n仅只读");
        assert!(run_args(&args[..4]).is_err());
        assert!(run_args(&["--headless".into(), "--".into(), "  ".into()]).is_err());
    }
}
