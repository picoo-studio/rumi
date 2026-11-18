//! Bounded Ollama and OpenAI-compatible chat transports.

use std::net::SocketAddr;
use std::time::Duration;

use reqwest::Client;
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum ModelError {
    InvalidConfiguration(String),
    Unavailable(String),
    TimedOut,
    GatewayTimedOut {
        phase: &'static str,
        connect_ms: Option<u128>,
        first_byte_ms: Option<u128>,
        total_ms: u128,
        host: String,
    },
    HttpStatus(u16),
    InvalidResponse,
    ResponseTooLarge,
}

pub(crate) struct ModelConfig {
    pub address: SocketAddr,
    pub model: String,
    pub timeout: Duration,
    pub max_response_bytes: usize,
}

impl ModelConfig {
    pub(crate) fn validate(&self) -> Result<(), ModelError> {
        if !self.address.ip().is_loopback()
            || self.address.port() == 0
            || self.model.is_empty()
            || self.model.len() > 128
            || self.model.to_ascii_lowercase().contains("cloud")
            || !self
                .model
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.:/".contains(&byte))
            || self.timeout < Duration::from_millis(100)
            || self.timeout > Duration::from_secs(60)
            || self.max_response_bytes == 0
            || self.max_response_bytes > 1024 * 1024
        {
            return Err(ModelError::InvalidConfiguration(
                "model transport requires a local model, loopback port and bounded timeout/response"
                    .into(),
            ));
        }
        Ok(())
    }
}

pub(crate) struct LocalModelAdapter {
    config: ModelConfig,
    client: Client,
}

impl LocalModelAdapter {
    pub(crate) fn new(config: ModelConfig) -> Result<Self, ModelError> {
        config.validate()?;
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| {
                ModelError::Unavailable(format!("local HTTP client failed: {error}"))
            })?;
        Ok(Self { config, client })
    }

    pub(crate) async fn chat_content(&self, payload: Value) -> Result<String, ModelError> {
        if payload["model"] != self.config.model
            || payload["stream"] != false
            || payload["think"] != false
        {
            return Err(ModelError::InvalidConfiguration(
                "invalid local chat payload".into(),
            ));
        }
        if serde_json::to_vec(&payload)
            .map_err(|_| {
                ModelError::InvalidConfiguration("chat payload cannot be serialized".into())
            })?
            .len()
            > 128 * 1024
        {
            return Err(ModelError::InvalidConfiguration(
                "local chat request exceeds 128 KiB".into(),
            ));
        }
        let mut response = self
            .client
            .post(format!("http://{}/api/chat", self.config.address))
            .timeout(self.config.timeout)
            .json(&payload)
            .send()
            .await
            .map_err(transport_error)?;
        if !response.status().is_success() {
            return Err(ModelError::HttpStatus(response.status().as_u16()));
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
            if chunk.len() > self.config.max_response_bytes.saturating_sub(body.len()) {
                return Err(ModelError::ResponseTooLarge);
            }
            body.extend_from_slice(&chunk);
        }
        #[derive(Deserialize)]
        struct Message {
            content: String,
        }
        #[derive(Deserialize)]
        struct Response {
            message: Message,
            done: bool,
        }
        let response: Response =
            serde_json::from_slice(&body).map_err(|_| ModelError::InvalidResponse)?;
        if !response.done {
            return Err(ModelError::InvalidResponse);
        }
        Ok(response.message.content)
    }
}

fn transport_error(error: reqwest::Error) -> ModelError {
    if error.is_timeout() {
        ModelError::TimedOut
    } else {
        ModelError::Unavailable(format!("local HTTP request failed: {error}"))
    }
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ChatConfig {
    pub url: String,
    pub model: String,
    pub key_file: String,
    /// Optional llm.json override; thinking is disabled by default.
    pub enable_thinking: bool,
}

impl Default for ChatConfig {
    fn default() -> Self {
        Self {
            url: "https://llm-gw.maxiot-inc.com/v1/chat/completions".into(),
            model: "sh-Qwen3.8-Flash-Next-FP8".into(),
            key_file: "~/.rumi/llm.key".into(),
            enable_thinking: false,
        }
    }
}

/// OpenAI-compatible transport. Errors deliberately exclude URLs, bodies and credentials.
pub(crate) async fn chat_completion(
    config: &ChatConfig,
    messages: Value,
) -> Result<String, ModelError> {
    const GATEWAY_TIMEOUT: Duration = Duration::from_secs(3);
    let url = reqwest::Url::parse(&config.url).map_err(|_| ModelError::InvalidResponse)?;
    let host = url.host_str().unwrap_or("<unknown>").to_string();
    let loopback = url.host_str().is_some_and(|host| {
        host == "localhost"
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    });
    if !(url.scheme() == "https" || (url.scheme() == "http" && loopback))
        || !url.username().is_empty()
        || url.password().is_some()
        || config.model.trim().is_empty()
    {
        return Err(ModelError::InvalidResponse);
    }
    let key_path = if let Some(path) = config.key_file.strip_prefix("~/") {
        std::path::PathBuf::from(std::env::var_os("HOME").ok_or(ModelError::InvalidResponse)?)
            .join(path)
    } else {
        std::path::PathBuf::from(&config.key_file)
    };
    let key = std::fs::read_to_string(key_path).map_err(|_| ModelError::InvalidResponse)?;
    if key.trim().is_empty() {
        return Err(ModelError::InvalidResponse);
    }
    let payload = serde_json::json!({
        "model": config.model,
        "messages": messages,
        "stream": false,
        "temperature": 0,
        "chat_template_kwargs": {"enable_thinking": config.enable_thinking},
        "response_format": {"type": "json_object"}
    });
    if serde_json::to_vec(&payload)
        .map_err(|_| ModelError::InvalidResponse)?
        .len()
        > 128 * 1024
    {
        return Err(ModelError::InvalidResponse);
    }
    let client = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| ModelError::InvalidResponse)?;
    let started = tokio::time::Instant::now();
    let mut response = tokio::time::timeout(
        GATEWAY_TIMEOUT,
        client.post(url).bearer_auth(key.trim()).json(&payload).send(),
    )
    .await
    .map_err(|_| ModelError::GatewayTimedOut {
        phase: "connect",
        connect_ms: None,
        first_byte_ms: None,
        total_ms: started.elapsed().as_millis(),
        host: host.clone(),
    })?
    .map_err(|_| ModelError::InvalidResponse)?;
    let connect_ms = started.elapsed().as_millis();
    if !response.status().is_success() {
        return Err(ModelError::HttpStatus(response.status().as_u16()));
    }
    let mut body = Vec::new();
    let mut first_byte_ms = None;
    while let Some(chunk) = tokio::time::timeout(
        GATEWAY_TIMEOUT.saturating_sub(started.elapsed()),
        response.chunk(),
    )
    .await
    .map_err(|_| ModelError::GatewayTimedOut {
        phase: if first_byte_ms.is_none() {
            "first_byte"
        } else {
            "body"
        },
        connect_ms: Some(connect_ms),
        first_byte_ms,
        total_ms: started.elapsed().as_millis(),
        host: host.clone(),
    })?
    .map_err(|_| ModelError::InvalidResponse)?
    {
        if first_byte_ms.is_none() {
            first_byte_ms = Some(started.elapsed().as_millis());
        }
        if chunk.len() > (16 * 1024usize).saturating_sub(body.len()) {
            return Err(ModelError::ResponseTooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    let response: Value = serde_json::from_slice(&body).map_err(|_| ModelError::InvalidResponse)?;
    response["choices"][0]["message"]["content"]
        .as_str()
        .map(str::to_owned)
        .ok_or(ModelError::InvalidResponse)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::StatusCode, response::IntoResponse, routing::post, Json, Router};
    use serde_json::json;
    use tokio::net::TcpListener;

    struct Mock {
        model: LocalModelAdapter,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for Mock {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    fn config(address: SocketAddr) -> ModelConfig {
        ModelConfig {
            address,
            model: "mock-model".into(),
            timeout: Duration::from_millis(100),
            max_response_bytes: 8192,
        }
    }

    fn payload() -> Value {
        json!({
            "model": "mock-model",
            "messages": [{"role": "user", "content": "test"}],
            "stream": false,
            "think": false
        })
    }

    async fn mock(status: StatusCode, body: String, delay: Duration) -> Mock {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/api/chat",
            post(move |Json(input): Json<Value>| {
                let body = body.clone();
                async move {
                    assert_eq!(input, payload());
                    tokio::time::sleep(delay).await;
                    (
                        status,
                        [("location", "http://127.0.0.1:9/must-not-follow")],
                        body,
                    )
                        .into_response()
                }
            }),
        );
        Mock {
            model: LocalModelAdapter::new(config(address)).unwrap(),
            task: tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            }),
        }
    }

    #[test]
    fn configuration_rejects_non_loopback_and_unbounded_transport() {
        for address in ["192.0.2.1:11434", "127.0.0.1:0"] {
            assert!(LocalModelAdapter::new(config(address.parse().unwrap())).is_err());
        }
        let mut invalid = config("127.0.0.1:11434".parse().unwrap());
        invalid.model = "test-cloud".into();
        assert!(LocalModelAdapter::new(invalid).is_err());
        let mut invalid = config("127.0.0.1:11434".parse().unwrap());
        invalid.timeout = Duration::ZERO;
        assert!(LocalModelAdapter::new(invalid).is_err());
        let mut invalid = config("127.0.0.1:11434".parse().unwrap());
        invalid.max_response_bytes = 0;
        assert!(LocalModelAdapter::new(invalid).is_err());
    }

    #[tokio::test]
    async fn chat_content_preserves_output_and_requires_completed_response() {
        for content in [r#"{"ok":true}"#, "not JSON"] {
            let body = json!({"message": {"content": content}, "done": true}).to_string();
            let server = mock(StatusCode::OK, body, Duration::ZERO).await;
            assert_eq!(server.model.chat_content(payload()).await.unwrap(), content);
        }
        for body in [
            "not JSON".to_string(),
            json!({"message": {"content": "{}"}, "done": false}).to_string(),
        ] {
            let server = mock(StatusCode::OK, body, Duration::ZERO).await;
            assert_eq!(
                server.model.chat_content(payload()).await,
                Err(ModelError::InvalidResponse)
            );
        }
    }

    #[tokio::test]
    async fn redirect_http_error_size_and_deadline_fail_closed() {
        for status in [
            StatusCode::TEMPORARY_REDIRECT,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            let server = mock(status, String::new(), Duration::ZERO).await;
            assert_eq!(
                server.model.chat_content(payload()).await,
                Err(ModelError::HttpStatus(status.as_u16()))
            );
        }
        let server = mock(StatusCode::OK, "x".repeat(8193), Duration::ZERO).await;
        assert_eq!(
            server.model.chat_content(payload()).await,
            Err(ModelError::ResponseTooLarge)
        );
        let server = mock(StatusCode::OK, String::new(), Duration::from_secs(1)).await;
        let started = std::time::Instant::now();
        assert_eq!(
            server.model.chat_content(payload()).await,
            Err(ModelError::TimedOut)
        );
        assert!(started.elapsed() < Duration::from_millis(800));
    }

    #[tokio::test]
    async fn absent_service_has_no_remote_fallback() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let model = LocalModelAdapter::new(config(address)).unwrap();
        assert!(matches!(
            model.chat_content(payload()).await,
            Err(ModelError::Unavailable(_))
        ));
    }

    #[tokio::test]
    async fn invalid_and_oversized_payloads_are_rejected_before_network() {
        let model = LocalModelAdapter::new(config("127.0.0.1:9".parse().unwrap())).unwrap();
        for (field, value) in [
            ("model", json!("other-model")),
            ("stream", json!(true)),
            ("think", json!(true)),
            ("messages", json!("x".repeat(128 * 1024))),
        ] {
            let mut input = payload();
            input[field] = value;
            assert!(matches!(
                model.chat_content(input).await,
                Err(ModelError::InvalidConfiguration(_))
            ));
        }
    }

    #[tokio::test]
    async fn chat_completion_defaults_thinking_off_and_respects_llm_json_override() {
        struct Scratch(std::path::PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                std::fs::remove_dir_all(&self.0).unwrap();
            }
        }
        let data =
            Scratch(std::env::temp_dir().join(format!("rumi-chat-{}", crate::protocol::nid())));
        std::fs::create_dir_all(&data.0).unwrap();
        let key = data.0.join("mock.key");
        std::fs::write(&key, "fictional-test-key\n").unwrap();
        assert!(!ChatConfig::default().enable_thinking);
        for override_value in [None, Some(false), Some(true)] {
            let expected = override_value.unwrap_or(false);
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let messages = json!([{"role": "user", "content": "fictional task"}]);
            let expected_messages = messages.clone();
            let app = Router::new().route(
                "/v1/chat/completions",
                post(move |Json(body): Json<Value>| {
                    let expected_messages = expected_messages.clone();
                    async move {
                        assert_eq!(
                            body,
                            json!({
                                "model": "fictional-model",
                                "messages": expected_messages,
                                "stream": false,
                                "temperature": 0,
                                "chat_template_kwargs": {"enable_thinking": expected},
                                "response_format": {"type": "json_object"}
                            })
                        );
                        Json(json!({"choices":[{"message":{"content":r#"{"ok":true}"#}}]}))
                    }
                }),
            );
            let mut server = tokio::task::JoinSet::new();
            server.spawn(async move { axum::serve(listener, app).await.unwrap() });
            let mut input = json!({
                "url": format!("http://{address}/v1/chat/completions"),
                "model": "fictional-model",
                "key_file": key
            });
            if let Some(value) = override_value {
                input["enable_thinking"] = json!(value);
            }
            let config: ChatConfig = serde_json::from_value(input).unwrap();
            assert_eq!(
                chat_completion(&config, messages).await.unwrap(),
                r#"{"ok":true}"#
            );
            drop(server);
        }
    }
}
