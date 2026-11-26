use std::path::PathBuf;

use reqwest::Url;
use rig_agent::AgentBuilder;
use rig_core::providers::openai::OpenAIConfig;
use tokio::sync::{mpsc, watch};

use crate::agent::llm::{Ev, Opts};
use crate::agent::local_model::ChatConfig;
use crate::protocol::STOPPED;

const RIG_MAX_TURNS: usize = 6;

pub(crate) async fn run(
    opts: &Opts,
    tx: &mpsc::Sender<Ev>,
    cancel: &mut watch::Receiver<bool>,
    config: &ChatConfig,
) -> Result<String, String> {
    let key = load_key(&config.key_file)?;
    let base_url = base_url_from_chat_url(&config.url)?;
    let openai = OpenAIConfig::new(key).with_base_url(base_url).client();
    let model = openai.chat(config.model.clone());
    let agent = AgentBuilder::new(model)
        .preamble("你是 rumi 的执行助手。输出可读结论，必要时给出下一步。")
        .dynamic_tools(crate::agent::tools::advertised_rig())
        .add_hook(crate::agent::rig_hook::ObservabilityHook::new(
            tx.clone(),
            opts.rec.clone(),
        ))
        .build();
    let run = agent.prompt(opts.prompt.as_str()).max_turns(RIG_MAX_TURNS);
    let response = tokio::select! {
        _ = async { let _ = cancel.wait_for(|cancelled| *cancelled).await; } => return Err(STOPPED.into()),
        result = run => result.map_err(|error| format!("Rig loop 失败：{error}"))?,
    };
    let answer = response.output().trim().to_string();
    if answer.is_empty() {
        return Err("Rig loop 返回空回复".into());
    }
    let _ = tx.send(Ev::Replace(answer.clone())).await;
    Ok(answer)
}

fn load_key(key_file: &str) -> Result<String, String> {
    let path = resolve_home_path(key_file)?;
    let key = std::fs::read_to_string(path).map_err(|error| format!("llm.key 读不了：{error}"))?;
    let key = key.trim().to_string();
    if key.is_empty() {
        return Err("llm.key 为空".into());
    }
    Ok(key)
}

fn resolve_home_path(path: &str) -> Result<PathBuf, String> {
    if let Some(home_relative) = path.strip_prefix("~/") {
        let home = std::env::var_os("HOME").ok_or("HOME 未设置")?;
        Ok(PathBuf::from(home).join(home_relative))
    } else {
        Ok(PathBuf::from(path))
    }
}

fn base_url_from_chat_url(url: &str) -> Result<String, String> {
    let mut parsed = Url::parse(url).map_err(|error| format!("llm.url 无效：{error}"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("llm.url 不支持内嵌用户名或密码".into());
    }
    let path = parsed.path().to_string();
    let base_path = path
        .strip_suffix("/chat/completions")
        .ok_or("llm.url 必须指向 /chat/completions")?;
    let base_path = if base_path.is_empty() { "/" } else { base_path };
    parsed.set_path(base_path);
    parsed.set_query(None);
    parsed.set_fragment(None);
    Ok(trim_trailing_slash(parsed).to_string())
}

fn trim_trailing_slash(mut url: Url) -> Url {
    if url.path() != "/" {
        let trimmed = url.path().trim_end_matches('/').to_string();
        if !trimmed.is_empty() {
            url.set_path(&trimmed);
        }
    }
    url
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_chat_completion_suffix() {
        let base = base_url_from_chat_url("https://example.com/v1/chat/completions").unwrap();
        assert_eq!(base, "https://example.com/v1");
    }

    #[test]
    fn rejects_non_chat_completion_url() {
        assert!(base_url_from_chat_url("https://example.com/v1/responses").is_err());
    }
}
