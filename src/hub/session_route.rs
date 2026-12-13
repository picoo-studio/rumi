use std::{path::Path, sync::Arc, time::Duration};

use rumi_core::protocol::Scope;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::agent::tools::executor_read;
use crate::agent::{archive::Rec, llm, local_model};

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Read<'a> {
    Task(&'a str),
    AideSessions,
}

pub(super) fn direct(text: &str) -> Option<Read<'_>> {
    let text = text.trim();
    if text.lines().count() != 1 {
        return None;
    }
    let text = text.trim_end_matches(['。', '？', '?']).trim_end();
    let normalized = text.to_ascii_lowercase().replace(' ', "");
    if [
        "aide会话",
        "看看aide会话",
        "查aide会话",
        "查一下aide会话",
        "查看aide会话",
        "列出aide会话",
        "aide会话列表",
    ]
    .contains(&normalized.as_str())
    {
        return Some(Read::AideSessions);
    }
    let id = ["查看任务卡", "查看任务", "查任务", "查卡", "任务 "]
        .iter()
        .find_map(|prefix| text.strip_prefix(prefix))
        .or_else(|| text.strip_suffix(" 看看这个"))
        .unwrap_or(text)
        .trim()
        .trim_matches('`');
    let (time, serial) = id.split_once('-')?;
    let hex = |s: &str| s.bytes().all(|ch| ch.is_ascii_hexdigit());
    (time.len() == 11 && (1..=16).contains(&serial.len()) && hex(time) && hex(serial))
        .then_some(Read::Task(id))
}

impl Read<'_> {
    pub(super) fn operation(&self) -> &'static str {
        match self {
            Self::Task(_) => "show",
            Self::AideSessions => "list",
        }
    }

    pub(super) async fn run(
        &self,
        data: &Path,
        scope: Scope,
        asker: &str,
    ) -> Result<String, String> {
        let access =
            executor_read::Access::for_session(scope, asker).ok_or("会话身份不可用，未读取")?;
        let args = match self {
            Self::Task(id) => json!({"action": "show", "task_id": id}),
            Self::AideSessions => json!({"action": "list"}),
        };
        let result = executor_read::call_from(data, &access, &args).await?;
        match self {
            Self::Task(_) => render_task(&result),
            Self::AideSessions => render_aide(&result),
        }
    }
}

fn field<'a>(value: &'a Value, key: &str) -> Result<&'a str, String> {
    value[key]
        .as_str()
        .ok_or_else(|| format!("读取结果缺少 {key}"))
}

fn plain(value: &str, limit: usize) -> String {
    crate::clip_head(&crate::agent::llm::one_line(value), limit)
}

fn render_task(value: &Value) -> Result<String, String> {
    let id = field(value, "task_id")?;
    let status = field(value, "status")?;
    let title = plain(value["task"]["title"].as_str().unwrap_or(""), 100);
    let runner = plain(value["task"]["runner"].as_str().unwrap_or(""), 48);
    let mut text = format!("任务 {id} · {status}");
    if !runner.is_empty() {
        text.push_str(&format!(" · {runner}"));
    }
    if !title.is_empty() {
        text.push_str(&format!("\n{title}"));
    }
    Ok(text)
}

fn render_aide(value: &Value) -> Result<String, String> {
    let sessions = value["sessions"]
        .as_array()
        .ok_or("读取结果缺少 sessions")?;
    let total = value["total"].as_u64().ok_or("读取结果缺少 total")?;
    let count = sessions.len().min(20);
    let mut text = format!("AIDE 会话：共 {total} 个，显示 {count} 个");
    for session in sessions.iter().take(count) {
        let id = plain(field(session, "session_id")?, 96);
        let status = plain(session["status"].as_str().unwrap_or("状态未知"), 32);
        let title = plain(session["title"].as_str().unwrap_or("无标题"), 100);
        text.push_str(&format!("\n- {id} · {status} · {title}"));
    }
    Ok(text)
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Choice {
    Answer,
    Read,
    Task,
    Clarify,
}

pub(super) fn shadow(data: &Path, text: &str, rec: Arc<Rec>) {
    if text.chars().take(241).count() > 240 {
        return;
    }
    let normalized = text.to_ascii_lowercase();
    if !["aide", "任务", "派单", "卡片", "查卡"]
        .iter()
        .any(|term| normalized.contains(term))
    {
        return;
    }
    let shadow = match llm::gateway_config_from(data) {
        Ok(Some(config)) => config.model_routing.classifier_shadow,
        Ok(_) => return,
        Err(error) => {
            crate::log_err(data, &error);
            return;
        }
    };
    let Some(shadow) = shadow else {
        return;
    };
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    let Ok(slot) = SLOTS.try_acquire() else {
        return;
    };
    let config = local_model::ChatConfig {
        url: shadow.url,
        model: shadow.model,
        key_file: shadow.key_file,
        timeout_ms: 500,
        ..Default::default()
    };
    let text = text.to_owned();
    tokio::spawn(async move {
        let _slot = slot;
        rec.section("session-route-shadow", classify(&config, &text).await);
    });
}

async fn classify(config: &local_model::ChatConfig, text: &str) -> &'static str {
    let loopback = reqwest::Url::parse(&config.url).ok().is_some_and(|url| {
        url.host_str()
            .and_then(|host| {
                host.trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .ok()
            })
            .is_some_and(|ip| ip.is_loopback())
    });
    if !loopback {
        return "skipped: gateway is not a loopback IP";
    }
    let messages = json!([
        {"role":"system","content":"Classify the user request. Reply with exactly one JSON string: \"answer\", \"read\", \"task\", or \"clarify\". Read means an explicit read-only lookup. Task means an action that needs execution."},
        {"role":"user","content":text}
    ]);
    match tokio::time::timeout(
        Duration::from_millis(500),
        local_model::chat_completion(config, messages),
    )
    .await
    {
        Ok(Ok(body)) => match serde_json::from_str::<Choice>(&body) {
            Ok(Choice::Answer) => "answer",
            Ok(Choice::Read) => "read",
            Ok(Choice::Task) => "task",
            Ok(Choice::Clarify) => "clarify",
            Err(_) => "invalid response",
        },
        Ok(Err(_)) => "gateway error",
        Err(_) => "timeout",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_exact_standalone_reads_bypass_the_model() {
        let id = "1a26d7e8840-1b";
        assert_eq!(direct(id), Some(Read::Task(id)));
        assert_eq!(direct(&format!("查卡 `{id}`？")), Some(Read::Task(id)));
        assert_eq!(direct(&format!("{id} 看看这个")), Some(Read::Task(id)));
        assert_eq!(direct("看看 AIDE 会话。"), Some(Read::AideSessions));
        for text in [
            "不要查 AIDE 会话",
            "看 AIDE 会话，然后清理",
            "看看 AIDE 会话\n清理任务",
            "AIDE 会话有问题，发给 copilot",
            "aide会话记录帮我看看",
            "1a26d7e8840-1b 看看这个，然后继续",
            "1a26d7e8840-1b 看看这个\n顺便恢复",
            "1a26d7e8840-1b 1a26d7e8840-1c 看看这个",
            "查卡 todo-123",
            "不用查卡 1a26d7e8840-1b",
        ] {
            assert_eq!(direct(text), None, "{text}");
        }
    }

    #[tokio::test]
    async fn classifier_reads_only_from_loopback_and_returns_a_fixed_choice() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(|axum::Json(body): axum::Json<Value>| async move {
                assert_eq!(body["model"], "local-router");
                assert_eq!(body["messages"][1]["content"], "查任务近况");
                axum::Json(json!({"choices": [{"message": {"content": "\"read\""}}]}))
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let key = std::env::temp_dir().join(format!("rumi-router-{}", rumi_core::protocol::nid()));
        std::fs::write(&key, "test").unwrap();
        let config = local_model::ChatConfig {
            url,
            model: "local-router".into(),
            key_file: key.display().to_string(),
            ..Default::default()
        };
        assert_eq!(classify(&config, "查任务近况").await, "read");
        let remote = local_model::ChatConfig {
            url: "https://example.invalid/v1/chat/completions".into(),
            ..config
        };
        assert_eq!(
            classify(&remote, "查任务近况").await,
            "skipped: gateway is not a loopback IP"
        );
        std::fs::remove_file(key).unwrap();
        server.abort();
    }
}
