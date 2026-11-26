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
    pub timeout_ms: u64,
}

const DEFAULT_GATEWAY_TIMEOUT_MS: u64 = 120_000;

fn default_gateway_timeout_ms() -> u64 {
    DEFAULT_GATEWAY_TIMEOUT_MS
}

impl Default for ChatConfig {
    fn default() -> Self {
        Self {
            url: "https://llm-gw.maxiot-inc.com/v1/chat/completions".into(),
            model: "sh-Qwen3.8-Flash-Next-FP8".into(),
            key_file: "~/.rumi/llm.key".into(),
            enable_thinking: false,
            timeout_ms: default_gateway_timeout_ms(),
        }
    }
}

fn gateway_timeout(config: &ChatConfig) -> Result<Duration, ModelError> {
    if !(100..=120_000).contains(&config.timeout_ms) {
        return Err(ModelError::InvalidConfiguration(
            "gateway timeout must be within 100–120000 ms".into(),
        ));
    }
    Ok(Duration::from_millis(config.timeout_ms))
}

/// OpenAI-compatible transport. Errors deliberately exclude URLs, bodies and credentials.
pub(crate) async fn chat_completion(
    config: &ChatConfig,
    messages: Value,
) -> Result<String, ModelError> {
    let gateway_timeout = gateway_timeout(config)?;
    let url = reqwest::Url::parse(&config.url).map_err(|_| ModelError::InvalidResponse)?;
    let host = redact_host(url.host_str());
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
        "chat_template_kwargs": {"enable_thinking": config.enable_thinking}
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
        gateway_timeout,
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
    while let Some(chunk) = tokio::time::timeout(gateway_timeout, response.chunk())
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

fn redact_host(host: Option<&str>) -> String {
    let Some(host) = host else {
        return "<unknown>".into();
    };
    if let Ok(ipv4) = host.parse::<std::net::Ipv4Addr>() {
        let [a, b, c, _] = ipv4.octets();
        return format!("{a}.{b}.{c}.x");
    }
    if host.parse::<std::net::Ipv6Addr>().is_ok() {
        return "xxxx:xxxx::".into();
    }
    if host.eq_ignore_ascii_case("localhost") {
        return "localhost".into();
    }
    let labels: Vec<&str> = host.split('.').filter(|label| !label.is_empty()).collect();
    match labels.as_slice() {
        [] => "<unknown>".into(),
        [single] => {
            let mut chars = single.chars();
            match chars.next() {
                Some(first) => format!("{first}***"),
                None => "***".into(),
            }
        }
        [name, tld] => {
            let mut chars = name.chars();
            let prefix = chars.next().unwrap_or('*');
            format!("{prefix}***.{tld}")
        }
        [first, .., tld] => format!("{first}.***.{tld}"),
    }
}

#[cfg(test)]
mod tests {
    use super::{default_gateway_timeout_ms, gateway_timeout, redact_host, ChatConfig, ModelError};
    use std::time::Duration;

    #[test]
    fn redacts_domain_host() {
        assert_eq!(redact_host(Some("llm-gw.maxiot-inc.com")), "llm-gw.***.com");
    }

    #[test]
    fn redacts_ipv4_host() {
        assert_eq!(redact_host(Some("10.2.3.4")), "10.2.3.x");
    }

    #[test]
    fn gateway_timeout_default_is_120_seconds() {
        let config: ChatConfig = serde_json::from_str(
            r#"{
                "url":"https://example.invalid/v1/chat/completions",
                "model":"test-model",
                "key_file":"./llm.key"
            }"#,
        )
        .unwrap();
        assert_eq!(config.timeout_ms, default_gateway_timeout_ms());
        assert_eq!(gateway_timeout(&config).unwrap(), Duration::from_secs(120));
    }

    #[test]
    fn gateway_timeout_explicit_config_overrides_default() {
        let config: ChatConfig = serde_json::from_str(
            r#"{
                "url":"https://example.invalid/v1/chat/completions",
                "model":"test-model",
                "key_file":"./llm.key",
                "timeout_ms":1500
            }"#,
        )
        .unwrap();
        assert_eq!(config.timeout_ms, 1500);
        assert_eq!(gateway_timeout(&config).unwrap(), Duration::from_millis(1500));
    }

    #[test]
    fn gateway_timeout_rejects_out_of_range() {
        let mut config = ChatConfig::default();
        config.timeout_ms = 99;
        assert!(matches!(
            gateway_timeout(&config),
            Err(ModelError::InvalidConfiguration(_))
        ));
    }
}
