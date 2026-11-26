use std::path::PathBuf;
use std::time::Instant;

use reqwest::Url;
use rig_agent::AgentBuilder;
use rig_core::providers::openai::OpenAIConfig;
use serde_json::json;
use tokio::sync::{mpsc, watch};

use crate::agent::llm::{Ev, Opts};
use crate::agent::local_model::{chat_completion, ChatConfig};
use crate::agent::rig_memory::{
    apply_compact, checkpoint_dir, is_context_overflow, load_checkpoint, load_turns, log_memory,
    plan_context, summary_prompts, MemorySettings,
};
use crate::protocol::{ExecutionState, STOPPED};

// rig API 强制要求传入 usize；产品决策是不设用户可见轮次上限，因此使用 usize::MAX。
// 若工具持续调用会持续运行，停止依赖现有 cancel 路径。
const RIG_MAX_TURNS: usize = usize::MAX;
pub(crate) const RIG_PREAMBLE: &str = "你是 rumi 的执行助手。输出可读结论，必要时给出下一步。";

pub(crate) async fn run(
    opts: &Opts,
    tx: &mpsc::Sender<Ev>,
    cancel: &mut watch::Receiver<bool>,
    config: &ChatConfig,
) -> Result<String, String> {
    let _ = tx.send(Ev::Status("正在准备上下文".into())).await;
    let _ = tx.send(Ev::Execution(ExecutionState::Running)).await;
    let key = load_key(&config.key_file)?;
    let base_url = base_url_from_chat_url(&config.url)?;
    let openai = OpenAIConfig::new(key).with_base_url(base_url).client();
    let model = openai.chat(config.model.clone());
    let include_integrations =
        crate::agent::tools::should_load_integrations(opts.kind, &opts.prompt);
    let mut tools = if include_integrations {
        crate::agent::tools::advertised_rig_with_integrations()
    } else {
        crate::agent::tools::advertised_rig()
    };
    let rmcp = crate::agent::rig_rmcp::load(opts.mcp_config.as_deref()).await;
    for warning in rmcp.warnings {
        crate::log_err_here(&warning);
    }
    tools.extend(rmcp.tools);
    let _rmcp_connections = rmcp.connections;
    let agent = AgentBuilder::new(model)
        .preamble(RIG_PREAMBLE)
        .dynamic_tools(tools)
        .add_hook(crate::agent::rig_hook::ObservabilityHook::new(
            tx.clone(),
            opts.rec.clone(),
        ))
        .build();
    let tools_blob = if include_integrations {
        crate::agent::tools::advertised_with_integrations().to_string()
    } else {
        crate::agent::tools::advertised().to_string()
    };
    let settings = MemorySettings::from_config(config);
    let data = crate::data_dir();
    let turns = match data {
        Some(dir) if !opts.asker.is_empty() || !opts.history_key.is_empty() => load_turns(
            &dir.join("hist.json"),
            if opts.history_key.is_empty() {
                "room"
            } else {
                &opts.history_key
            },
            &opts.asker,
            &opts.history_peer,
            &opts.runner,
        ),
        _ => Vec::new(),
    };
    let checkpoint = data.and_then(|dir| {
        if opts.history_key.is_empty() && opts.asker.is_empty() {
            None
        } else {
            let key = if opts.history_key.is_empty() {
                "room"
            } else {
                opts.history_key.as_str()
            };
            load_checkpoint(&checkpoint_dir(dir), key)
        }
    });
    let ckpt_dir = data.map(checkpoint_dir);
    let history_key = if opts.history_key.is_empty() {
        "room"
    } else {
        opts.history_key.as_str()
    };

    let mut overflowed = false;
    loop {
        let started = Instant::now();
        let mut prepared = plan_context(
            settings,
            RIG_PREAMBLE,
            &tools_blob,
            &turns,
            &opts.prompt,
            &opts.asker,
            &opts.runner,
            history_key,
            checkpoint.clone(),
            overflowed,
        );
        if prepared.pending.is_some() {
            let _ = tx.send(Ev::Milestone("正在压缩会话上下文".into())).await;
            match compact_with_gateway(config, cancel, &mut prepared, ckpt_dir.as_deref()).await {
                Ok(()) => {}
                Err(_) => {
                    // Keep the already-planned fallback history; do not fail the turn.
                }
            }
        }
        prepared.elapsed_ms = started.elapsed().as_millis() as u64;
        log_memory(opts.rec.as_ref(), &prepared, overflowed);

        let mut run = agent.prompt(opts.prompt.as_str()).max_turns(RIG_MAX_TURNS);
        if !prepared.history.is_empty() {
            run = run.history(prepared.history);
        }
        let result = tokio::select! {
            _ = async { let _ = cancel.wait_for(|cancelled| *cancelled).await; } => {
                return Err(STOPPED.into());
            }
            result = run => result,
        };
        match result {
            Ok(response) => {
                let answer = response.output().trim().to_string();
                if answer.is_empty() {
                    return Err("Rig loop 返回空回复".into());
                }
                let _ = tx.send(Ev::Replace(answer.clone())).await;
                return Ok(answer);
            }
            Err(error) => {
                let message = format!("Rig loop 失败：{error}");
                if !overflowed && is_context_overflow(&message) {
                    overflowed = true;
                    continue;
                }
                return Err(message);
            }
        }
    }
}

async fn compact_with_gateway(
    config: &ChatConfig,
    cancel: &mut watch::Receiver<bool>,
    prepared: &mut crate::agent::rig_memory::PreparedContext,
    checkpoint_dir: Option<&std::path::Path>,
) -> Result<(), String> {
    let Some(pending) = prepared.pending.as_ref() else {
        return Ok(());
    };
    let prompts = summary_prompts(&pending.preparation)?;
    let history =
        summarize_or_cancel(config, cancel, &prompts.history.0, &prompts.history.1).await?;
    let prefix = match &prompts.turn_prefix {
        Some((system, user)) => Some(summarize_or_cancel(config, cancel, system, user).await?),
        None => None,
    };
    if !apply_compact(prepared, history, prefix, checkpoint_dir) {
        return Err("摘要为空或应用失败".into());
    }
    Ok(())
}

async fn summarize_or_cancel(
    config: &ChatConfig,
    cancel: &mut watch::Receiver<bool>,
    system: &str,
    user: &str,
) -> Result<String, String> {
    let messages = json!([
        {"role": "system", "content": system},
        {"role": "user", "content": user},
    ]);
    let result = tokio::select! {
        _ = async { let _ = cancel.wait_for(|cancelled| *cancelled).await; } => {
            return Err(STOPPED.into());
        }
        result = chat_completion(config, messages) => result,
    };
    let text = result.map_err(model_error_text)?;
    if text.trim().is_empty() {
        return Err("摘要为空".into());
    }
    Ok(text)
}

fn model_error_text(error: crate::agent::local_model::ModelError) -> String {
    use crate::agent::local_model::ModelError;
    match error {
        ModelError::InvalidConfiguration(text) | ModelError::Unavailable(text) => text,
        ModelError::TimedOut => "网关超时".into(),
        ModelError::GatewayTimedOut { phase, .. } => format!("网关超时：{phase}"),
        ModelError::HttpStatus(status) => format!("网关 HTTP {status}"),
        ModelError::InvalidResponse => "网关响应无效".into(),
        ModelError::ResponseTooLarge => "网关响应过大".into(),
    }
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

    #[test]
    fn rig_loop_turn_limit_is_effectively_unbounded() {
        assert_eq!(RIG_MAX_TURNS, usize::MAX);
        assert!(RIG_MAX_TURNS > 6);
    }
}
