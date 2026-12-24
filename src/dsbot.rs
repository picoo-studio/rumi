//! DS-Bot 通道：从 Rumi 往 DS-Bot 发消息，并区分「通知」与「任务」两类。
//!
//! - 任务走 DS-Bot 现成的 chat 接口（`POST /v1/bots/{bot}/messages`），会唤醒 Bot 跑一轮，回一个 run。
//! - 通知写进 Bot 的长期记忆（`POST /v1/bots/{bot}/memory`），静默落库不唤醒，Bot 下一轮自己读到。
//! - 信封前缀 `[任务]` / `[通知]` 由本模块统一加，调用方只给正文，发不出不带信封的裸消息。
//!
//! 配置：`rumi.config.json` 的 `dsbot` 节（`base_url` 必填，`bot` 可选默认目标）与 `rumi.key` 的
//! `dsbot` 令牌；环境变量 `DS_BOT_API_BASE`、`DS_BOT_API_TOKEN` 可覆盖。令牌在 DS-Bot 里建，
//! 要有 `message`（发任务）与 `memory:write`（发通知）两个 scope。

use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};

/// `rumi.config.json` 里的配置节名。
pub(crate) const SECTION: (&str, Option<&str>) = ("dsbot", None);
const TOKEN_KEY: &str = "dsbot";
pub(crate) const TASK_PREFIX: &str = "[任务]";
pub(crate) const NOTICE_PREFIX: &str = "[通知]";
pub(crate) const NOTICE_TOPIC: &str = "Rumi 通知";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const WAIT_MAX_SECS: u64 = 60;

const BASE_URL_HINT: &str = "未配置 DS-Bot 网关地址：在 rumi.config.json 的 dsbot 节写 base_url（或设 DS_BOT_API_BASE）";
const TOKEN_HINT: &str = "未配置 DS-Bot 令牌：在 rumi.key 写 \"dsbot\"（或设 DS_BOT_API_TOKEN）；令牌在 DS-Bot 创建 API 令牌时给出，需 message 与 memory:write 权限";

pub(crate) struct Settings {
    pub(crate) base_url: String,
    pub(crate) token: String,
    pub(crate) bot: Option<String>,
}

pub(crate) fn settings(dir: &Path) -> Result<Settings, String> {
    let section = crate::config::section(dir, SECTION);
    resolve(
        section.as_ref(),
        env("DS_BOT_API_BASE"),
        env("DS_BOT_API_TOKEN"),
        crate::config::secret(dir, TOKEN_KEY),
    )
}

fn env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn resolve(
    section: Option<&Value>,
    base_env: Option<String>,
    token_env: Option<String>,
    token_file: Option<String>,
) -> Result<Settings, String> {
    if let Some(value) = section {
        if !value.is_object() {
            return Err(format!("rumi.config.json 的 dsbot 节不是对象：{value}"));
        }
    }
    let field = |key: &str| {
        section
            .and_then(|value| value.get(key))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    let base_url = base_env.or_else(|| field("base_url")).ok_or_else(|| BASE_URL_HINT.to_string())?;
    let token = token_env
        .or_else(|| token_file.map(|value| value.trim().to_string()).filter(|text| !text.is_empty()))
        .ok_or_else(|| TOKEN_HINT.to_string())?;
    Ok(Settings {
        base_url: base_url.trim_end_matches('/').to_string(),
        token,
        bot: field("bot"),
    })
}

/// 目标 Bot：调用参数优先，其次配置里的 `dsbot.bot`。
pub(crate) fn resolve_bot(settings: &Settings, given: Option<&str>) -> Result<String, String> {
    given
        .map(str::trim)
        .filter(|bot| !bot.is_empty())
        .map(str::to_owned)
        .or_else(|| settings.bot.clone())
        .ok_or_else(|| "需要 bot：先用 bots 列出，或在 rumi.config.json 的 dsbot.bot 写默认目标".to_string())
}

fn enveloped(prefix: &str, text: &str) -> String {
    let text = text.trim();
    if text.starts_with(prefix) {
        text.to_string()
    } else {
        format!("{prefix} {text}")
    }
}

/// 任务：走 chat 接口的正文。`mode` 不写——DS-Bot 的 `mode: "task"` 已退役，带上会被 410 拒。
pub(crate) fn task_body(text: &str, title: Option<&str>, wait_secs: u64) -> Value {
    let mut body = json!({"text": enveloped(TASK_PREFIX, text)});
    if let Some(title) = title.map(str::trim).filter(|title| !title.is_empty()) {
        body["title"] = json!(enveloped(TASK_PREFIX, title));
    }
    if wait_secs > 0 {
        body["wait"] = json!(wait_secs.clamp(1, WAIT_MAX_SECS));
    }
    body
}

/// 通知：写 Bot 长期记忆的正文与分组。
pub(crate) fn notice_body(text: &str) -> Value {
    json!({"text": enveloped(NOTICE_PREFIX, text), "topic": NOTICE_TOPIC})
}

fn encode_segment(value: &str) -> String {
    let mut out = String::new();
    for byte in value.as_bytes() {
        match *byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(*byte as char),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

fn error_summary(body: &str) -> String {
    if let Ok(value) = serde_json::from_str::<Value>(body) {
        let code = value.pointer("/error/code").and_then(Value::as_str);
        let message = value.pointer("/error/message").and_then(Value::as_str);
        match (code, message) {
            (Some(code), Some(message)) => return format!("{code} {message}"),
            (None, Some(message)) => return message.to_string(),
            (Some(code), None) => return code.to_string(),
            (None, None) => {}
        }
    }
    body.trim().chars().take(300).collect()
}

fn clipped(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let mut cut: String = text.chars().take(max).collect();
        cut.push('…');
        cut
    }
}

fn run_brief(run: &Value) -> Value {
    json!({
        "run_id": run.get("runId").cloned().unwrap_or(Value::Null),
        "status": run.get("status").cloned().unwrap_or(Value::Null),
        "output": run.pointer("/output/text").and_then(Value::as_str).map(|text| clipped(text, 2000)),
    })
}

fn entry_brief(entry: &Value) -> Value {
    json!({
        "id": entry.get("id").cloned().unwrap_or(Value::Null),
        "topic": entry.get("topic").cloned().unwrap_or(Value::Null),
        "text": entry.get("text").cloned().unwrap_or(Value::Null),
    })
}

async fn send_json(method: reqwest::Method, url: &str, token: &str, body: Option<&Value>) -> Result<Value, String> {
    let client = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| format!("DS-Bot 请求构造失败：{error}"))?;
    let mut request = client.request(method, url).bearer_auth(token);
    if let Some(body) = body {
        request = request.json(body);
    }
    let response = request.send().await.map_err(|error| format!("DS-Bot 网关不可达：{error}"))?;
    let status = response.status();
    let text = response.text().await.map_err(|error| format!("DS-Bot 回执读取失败：{error}"))?;
    if !status.is_success() {
        return Err(format!("DS-Bot 拒绝（{status}）：{}", error_summary(&text)));
    }
    serde_json::from_str(&text).map_err(|error| format!("DS-Bot 回执不是 JSON：{error}"))
}

/// `GET /v1/bots`：列出令牌能看到的 Bot（id、名字、角色、是否忙）。
pub(crate) async fn bots(settings: &Settings) -> Result<Value, String> {
    let url = format!("{}/v1/bots", settings.base_url);
    let data = send_json(reqwest::Method::GET, &url, &settings.token, None).await?;
    let bots = data.get("bots").and_then(Value::as_array).cloned().unwrap_or_default();
    let items: Vec<Value> = bots
        .iter()
        .map(|bot| {
            json!({
                "id": bot.get("id").cloned().unwrap_or(Value::Null),
                "name": bot.get("name").cloned().unwrap_or(Value::Null),
                "role": bot.get("role").cloned().unwrap_or(Value::Null),
                "busy": bot.get("busy").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    Ok(json!({"bots": items}))
}

/// 通知：写进 Bot 的长期记忆，不唤醒它。
pub(crate) async fn notice(settings: &Settings, bot: &str, text: &str) -> Result<Value, String> {
    let url = format!("{}/v1/bots/{}/memory", settings.base_url, encode_segment(bot));
    let body = notice_body(text);
    let data = send_json(reqwest::Method::POST, &url, &settings.token, Some(&body)).await?;
    let entry = data.get("entry").map(entry_brief).unwrap_or(Value::Null);
    Ok(json!({"kind": "notice", "bot": bot, "entry": entry}))
}

/// 任务：走 chat 接口唤醒 Bot 跑一轮；`wait_secs > 0` 时 DS-Bot 会等到有结果或超时才回。
pub(crate) async fn task(
    settings: &Settings,
    bot: &str,
    text: &str,
    title: Option<&str>,
    wait_secs: u64,
) -> Result<Value, String> {
    let url = format!("{}/v1/bots/{}/messages", settings.base_url, encode_segment(bot));
    let body = task_body(text, title, wait_secs);
    let data = send_json(reqwest::Method::POST, &url, &settings.token, Some(&body)).await?;
    let run = data.get("run").map(run_brief).unwrap_or(Value::Null);
    let replayed = data.get("replayed").and_then(Value::as_bool).unwrap_or(false);
    Ok(json!({"kind": "task", "bot": bot, "run": run, "replayed": replayed}))
}

/// 查任务跑到哪了。
pub(crate) async fn run(settings: &Settings, run_id: &str) -> Result<Value, String> {
    let url = format!("{}/v1/runs/{}", settings.base_url, encode_segment(run_id));
    let data = send_json(reqwest::Method::GET, &url, &settings.token, None).await?;
    Ok(json!({"kind": "task", "run": run_brief(&data)}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_is_added_once_and_never_skipped() {
        assert_eq!(enveloped(TASK_PREFIX, "  把报告整理一下 "), "[任务] 把报告整理一下");
        assert_eq!(enveloped(TASK_PREFIX, "[任务] 把报告整理一下"), "[任务] 把报告整理一下");
        assert_eq!(enveloped(NOTICE_PREFIX, "口径已更新"), "[通知] 口径已更新");
        assert_eq!(enveloped(NOTICE_PREFIX, "[通知] 口径已更新"), "[通知] 口径已更新");
    }

    #[test]
    fn task_body_is_a_chat_message_with_a_task_envelope() {
        let body = task_body("整理订单表", Some("订单表整理"), 0);
        assert_eq!(body["text"], json!("[任务] 整理订单表"));
        assert_eq!(body["title"], json!("[任务] 订单表整理"));
        assert!(body.get("wait").is_none(), "不等待时不带 wait");
        assert!(body.get("mode").is_none(), "DS-Bot 的 mode=task 已退役，不能被写进请求");
    }

    #[test]
    fn task_wait_is_clamped_and_omitted_when_zero() {
        assert_eq!(task_body("x", None, 5)["wait"], json!(5));
        assert_eq!(task_body("x", None, 9_999)["wait"], json!(WAIT_MAX_SECS));
        assert!(task_body("x", None, 0).get("wait").is_none());
        assert!(task_body("x", Some("  "), 0).get("title").is_none());
    }

    #[test]
    fn notice_body_carries_the_notice_envelope_and_topic() {
        let body = notice_body("清单变了");
        assert_eq!(body["text"], json!("[通知] 清单变了"));
        assert_eq!(body["topic"], json!(NOTICE_TOPIC));
    }

    #[test]
    fn bot_names_and_run_ids_are_url_encoded() {
        assert_eq!(encode_segment("bot-1_a.b"), "bot-1_a.b");
        assert_eq!(encode_segment("主助手"), "%E4%B8%BB%E5%8A%A9%E6%89%8B");
        assert_eq!(encode_segment("a b/c"), "a%20b%2Fc");
    }

    #[test]
    fn error_summary_prefers_the_api_code_and_message() {
        let body = r#"{"error":{"code":"api/invalid","message":"missing scope memory:write"}}"#;
        assert_eq!(error_summary(body), "api/invalid missing scope memory:write");
        assert_eq!(error_summary("plain text"), "plain text");
        assert_eq!(error_summary(&"长".repeat(500)).chars().count(), 300);
    }

    #[test]
    fn settings_error_out_names_where_to_write_the_value() {
        let missing_base = resolve(None, None, None, None).err().unwrap();
        assert!(missing_base.contains("base_url") && missing_base.contains("DS_BOT_API_BASE"), "{missing_base}");
        let missing_token = resolve(Some(&json!({"base_url": "http://127.0.0.1:17830"})), None, None, None).err().unwrap();
        assert!(missing_token.contains("rumi.key") && missing_token.contains("DS_BOT_API_TOKEN"), "{missing_token}");
        assert!(resolve(Some(&json!(["x"])), None, None, None).is_err(), "dsbot 节非对象要报错");
    }

    #[test]
    fn env_overrides_section_and_trailing_slash_is_trimmed() {
        let settings = resolve(
            Some(&json!({"base_url": "http://127.0.0.1:17830/", "bot": "主助手"})),
            Some("http://10.0.0.5:9999".into()),
            Some("dsb_env".into()),
            Some("dsb_file".into()),
        )
        .unwrap();
        assert_eq!(settings.base_url, "http://10.0.0.5:9999");
        assert_eq!(settings.token, "dsb_env");
        assert_eq!(settings.bot.as_deref(), Some("主助手"));
        assert_eq!(resolve_bot(&settings, None).unwrap(), "主助手");
        assert_eq!(resolve_bot(&settings, Some(" 另一个 ")).unwrap(), "另一个");

        let from_section = resolve(
            Some(&json!({"base_url": "http://127.0.0.1:17830/"})),
            None,
            None,
            Some("  dsb_file  ".into()),
        )
        .unwrap();
        assert_eq!(from_section.base_url, "http://127.0.0.1:17830");
        assert_eq!(from_section.token, "dsb_file");
        assert!(resolve_bot(&from_section, None).is_err(), "没有默认 bot 时要求调用方给");
    }

    #[tokio::test]
    async fn notice_and_task_hit_the_two_dsbot_endpoints_with_the_contract() {
        use axum::extract::{Path, State};
        use axum::http::{HeaderMap, StatusCode};
        use axum::routing::{get, post};
        use std::sync::{Arc, Mutex};

        #[derive(Default)]
        struct Seen {
            notice: Option<(Path<String>, HeaderMap, Value)>,
            task: Option<(Path<String>, HeaderMap, Value)>,
        }
        let seen = Arc::new(Mutex::new(Seen::default()));
        let app = axum::Router::new()
            .route(
                "/v1/bots/:bot/memory",
                post(
                    |State(seen): State<Arc<Mutex<Seen>>>, Path(bot): Path<String>, headers: HeaderMap, axum::Json(body): axum::Json<Value>| async move {
                        seen.lock().unwrap().notice = Some((Path(bot), headers, body));
                        (StatusCode::CREATED, axum::Json(json!({"entry": {"id": "m1", "topic": NOTICE_TOPIC, "text": "[通知] 提醒"}})))
                    },
                ),
            )
            .route(
                "/v1/bots/:bot/messages",
                post(
                    |State(seen): State<Arc<Mutex<Seen>>>, Path(bot): Path<String>, headers: HeaderMap, axum::Json(body): axum::Json<Value>| async move {
                        seen.lock().unwrap().task = Some((Path(bot), headers, body));
                        (StatusCode::OK, axum::Json(json!({"run": {"runId": "run-9", "status": "queued", "output": {"text": ""}}, "replayed": false})))
                    },
                ),
            )
            .route(
                "/v1/runs/:run_id",
                get(|Path(run_id): Path<String>| async move {
                    axum::Json(json!({"runId": run_id, "status": "completed", "output": {"text": "做完了"}}))
                }),
            )
            .route("/v1/bots", get(|| async { axum::Json(json!({"bots": [{"id": "b1", "name": "主助手", "role": "主", "busy": false}]})) }))
            .with_state(seen.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let settings = Settings { base_url: format!("http://{addr}"), token: "dsb_test".into(), bot: None };

        let listed = bots(&settings).await.unwrap();
        assert_eq!(listed["bots"][0]["name"], json!("主助手"));

        let noticed = notice(&settings, "b1", "提醒").await.unwrap();
        assert_eq!(noticed["kind"], json!("notice"));
        assert_eq!(noticed["entry"]["id"], json!("m1"));

        let tasked = task(&settings, "b1", "做件事", Some("一件事"), 0).await.unwrap();
        assert_eq!(tasked["run"]["run_id"], json!("run-9"));

        let done = run(&settings, "run-9").await.unwrap();
        assert_eq!(done["run"]["status"], json!("completed"));
        assert_eq!(done["run"]["output"], json!("做完了"));

        let seen = seen.lock().unwrap();
        let (path, headers, body) = seen.notice.as_ref().unwrap();
        assert_eq!(path.0, "b1");
        assert_eq!(headers["authorization"], "Bearer dsb_test");
        assert_eq!(body["text"], json!("[通知] 提醒"));
        assert_eq!(body["topic"], json!(NOTICE_TOPIC));

        let (path, headers, body) = seen.task.as_ref().unwrap();
        assert_eq!(path.0, "b1");
        assert_eq!(headers["authorization"], "Bearer dsb_test");
        assert_eq!(body["text"], json!("[任务] 做件事"));
        assert_eq!(body["title"], json!("[任务] 一件事"));
        assert!(body.get("mode").is_none());
        server.abort();
    }

    #[tokio::test]
    async fn a_rejecting_gateway_surfaces_the_status_and_api_error() {
        use axum::http::StatusCode;
        use axum::routing::post;
        let app = axum::Router::new().route(
            "/v1/bots/:bot/memory",
            post(|| async {
                (
                    StatusCode::FORBIDDEN,
                    axum::Json(json!({"error": {"code": "api/forbidden", "message": "missing scope memory:write"}})),
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let settings = Settings { base_url: format!("http://{addr}"), token: "dsb_test".into(), bot: None };
        let error = notice(&settings, "b1", "提醒").await.err().unwrap();
        assert!(error.contains("403") && error.contains("memory:write"), "{error}");
        server.abort();
    }
}
