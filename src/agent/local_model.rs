//! Bounded Ollama and OpenAI-compatible chat transports.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use reqwest::header::HeaderMap;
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

pub(crate) const HTTP_FAILURE_BODY_PREVIEW_BYTES: usize = 2 * 1024;

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) enum HttpErrorKind {
    Timeout,
    Network,
    HttpStatus,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct HttpFailureBody {
    pub preview: String,
    pub truncated: bool,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct HttpRecord {
    pub host: String,
    pub path: String,
    pub model: String,
    pub status: Option<u16>,
    pub request_id: Option<String>,
    pub duration_ms: u128,
    pub error_kind: Option<HttpErrorKind>,
    pub failure_body: Option<HttpFailureBody>,
    pub source_ip: Option<String>,
    pub remote_addr: Option<String>,
    pub dns_ips: Vec<String>,
    pub no_proxy: bool,
    pub public_ip: Option<String>,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct GatewayHttpError {
    pub error: ModelError,
    pub http: HttpRecord,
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
    #[serde(default)]
    pub enable_rig_loop: bool,
    /// Model context window in tokens. Conservative default 128K.
    #[serde(default = "default_context_window_tokens")]
    pub context_window_tokens: u64,
    /// Tokens reserved for the model reply when checking compaction.
    #[serde(default = "default_reserve_tokens")]
    pub reserve_tokens: u64,
    /// Newest history kept as original text when compacting.
    #[serde(default = "default_keep_recent_tokens")]
    pub keep_recent_tokens: u64,
    pub timeout_ms: u64,
    #[serde(default = "default_turn_log_active_max_bytes")]
    pub turn_log_active_max_bytes: u64,
    #[serde(default = "default_turn_log_archive_max_bytes")]
    pub turn_log_archive_max_bytes: u64,
    #[serde(default = "default_failure_public_ip_probe_url")]
    pub failure_public_ip_probe_url: String,
    #[serde(default = "default_soft_turn_limit")]
    pub soft_turn_limit: usize,
    #[serde(default = "default_hard_turn_limit")]
    pub hard_turn_limit: usize,
    #[serde(default = "default_run_timeout_secs")]
    pub run_timeout_secs: u64,
    #[serde(default = "default_consecutive_tool_fail_limit")]
    pub consecutive_tool_fail_limit: usize,
    #[serde(default = "default_shell_timeout_secs")]
    pub shell_timeout_secs: u64,
    #[serde(default = "default_shell_timeout_max_secs")]
    pub shell_timeout_max_secs: u64,
}

const DEFAULT_GATEWAY_TIMEOUT_MS: u64 = 120_000;
pub(crate) const DEFAULT_CONTEXT_WINDOW_TOKENS: u64 = 128_000;
pub(crate) const DEFAULT_RESERVE_TOKENS: u64 = 16_384;
pub(crate) const DEFAULT_KEEP_RECENT_TOKENS: u64 = 20_000;
const DEFAULT_TURN_LOG_ACTIVE_MAX_BYTES: u64 = 50 * 1024 * 1024;
const DEFAULT_TURN_LOG_ARCHIVE_MAX_BYTES: u64 = 200 * 1024 * 1024;
const DEFAULT_FAILURE_PUBLIC_IP_PROBE_URL: &str = "https://api64.ipify.org";
pub(crate) const GATEWAY_NO_PROXY: bool = true;

fn default_gateway_timeout_ms() -> u64 {
    DEFAULT_GATEWAY_TIMEOUT_MS
}

fn default_context_window_tokens() -> u64 {
    DEFAULT_CONTEXT_WINDOW_TOKENS
}

fn default_reserve_tokens() -> u64 {
    DEFAULT_RESERVE_TOKENS
}

fn default_keep_recent_tokens() -> u64 {
    DEFAULT_KEEP_RECENT_TOKENS
}

fn default_turn_log_active_max_bytes() -> u64 {
    DEFAULT_TURN_LOG_ACTIVE_MAX_BYTES
}

fn default_turn_log_archive_max_bytes() -> u64 {
    DEFAULT_TURN_LOG_ARCHIVE_MAX_BYTES
}

fn default_failure_public_ip_probe_url() -> String {
    if cfg!(test) {
        String::new()
    } else {
        DEFAULT_FAILURE_PUBLIC_IP_PROBE_URL.into()
    }
}

fn default_soft_turn_limit() -> usize {
    crate::agent::brakes::DEFAULT_SOFT_TURN_LIMIT
}

fn default_hard_turn_limit() -> usize {
    crate::agent::brakes::DEFAULT_HARD_TURN_LIMIT
}

fn default_run_timeout_secs() -> u64 {
    crate::agent::brakes::DEFAULT_RUN_TIMEOUT_SECS
}

fn default_consecutive_tool_fail_limit() -> usize {
    crate::agent::brakes::DEFAULT_CONSECUTIVE_TOOL_FAIL_LIMIT
}

fn default_shell_timeout_secs() -> u64 {
    crate::agent::brakes::DEFAULT_SHELL_TIMEOUT_SECS
}

fn default_shell_timeout_max_secs() -> u64 {
    crate::agent::brakes::DEFAULT_SHELL_TIMEOUT_MAX_SECS
}

impl Default for ChatConfig {
    fn default() -> Self {
        Self {
            url: "https://llm-gw.maxiot-inc.com/v1/chat/completions".into(),
            model: "sh-Qwen3.8-Flash-Next-FP8".into(),
            key_file: "~/.rumi/llm.key".into(),
            enable_thinking: false,
            enable_rig_loop: false,
            context_window_tokens: default_context_window_tokens(),
            reserve_tokens: default_reserve_tokens(),
            keep_recent_tokens: default_keep_recent_tokens(),
            timeout_ms: default_gateway_timeout_ms(),
            turn_log_active_max_bytes: default_turn_log_active_max_bytes(),
            turn_log_archive_max_bytes: default_turn_log_archive_max_bytes(),
            failure_public_ip_probe_url: default_failure_public_ip_probe_url(),
            soft_turn_limit: default_soft_turn_limit(),
            hard_turn_limit: default_hard_turn_limit(),
            run_timeout_secs: default_run_timeout_secs(),
            consecutive_tool_fail_limit: default_consecutive_tool_fail_limit(),
            shell_timeout_secs: default_shell_timeout_secs(),
            shell_timeout_max_secs: default_shell_timeout_max_secs(),
        }
    }
}

fn gateway_timeout(config: &ChatConfig) -> Result<Duration, ModelError> {
    if !(100..=120_000).contains(&config.timeout_ms) {
        return Err(ModelError::InvalidConfiguration(
            "gateway timeout must be within 100–120000 ms".into(),
        ));
    }
    if config.turn_log_active_max_bytes == 0 || config.turn_log_archive_max_bytes == 0 {
        return Err(ModelError::InvalidConfiguration(
            "turn log cap must be greater than 0".into(),
        ));
    }
    Ok(Duration::from_millis(config.timeout_ms))
}

/// OpenAI-compatible transport. Errors deliberately exclude URLs, bodies and credentials.
pub(crate) async fn chat_completion(
    config: &ChatConfig,
    messages: Value,
) -> Result<String, ModelError> {
    chat_completion_with_http(config, messages)
        .await
        .map(|(content, _)| content)
        .map_err(|error| error.error)
}

/// OpenAI-compatible transport with HTTP record for audit logging.
pub(crate) async fn chat_completion_with_http(
    config: &ChatConfig,
    messages: Value,
) -> Result<(String, HttpRecord), GatewayHttpError> {
    let no_proxy = GATEWAY_NO_PROXY;
    let gateway_timeout = gateway_timeout(config).map_err(|error| GatewayHttpError {
        error,
        http: HttpRecord {
            host: "<unknown>".into(),
            path: "<unknown>".into(),
            model: config.model.clone(),
            status: None,
            request_id: None,
            duration_ms: 0,
            error_kind: None,
            failure_body: None,
            source_ip: None,
            remote_addr: None,
            dns_ips: Vec::new(),
            no_proxy,
            public_ip: None,
        },
    })?;
    let url = reqwest::Url::parse(&config.url).map_err(|_| GatewayHttpError {
        error: ModelError::InvalidResponse,
        http: HttpRecord {
            host: "<unknown>".into(),
            path: "<unknown>".into(),
            model: config.model.clone(),
            status: None,
            request_id: None,
            duration_ms: 0,
            error_kind: None,
            failure_body: None,
            source_ip: None,
            remote_addr: None,
            dns_ips: Vec::new(),
            no_proxy,
            public_ip: None,
        },
    })?;
    let host = redact_host(url.host_str());
    let real_host = url.host_str().unwrap_or("<unknown>").to_string();
    let path = url.path().to_string();
    let model = config.model.clone();
    let dns_ips = resolve_dns_ips(&url).await;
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
        return Err(GatewayHttpError {
            error: ModelError::InvalidResponse,
            http: HttpRecord {
                host: real_host,
                path,
                model,
                status: None,
                request_id: None,
                duration_ms: 0,
                error_kind: None,
                failure_body: None,
                source_ip: None,
                remote_addr: None,
                dns_ips: dns_ips.clone(),
                no_proxy,
                public_ip: None,
            },
        });
    }
    let key_path = if let Some(home_relative) = config.key_file.strip_prefix("~/") {
        std::path::PathBuf::from(std::env::var_os("HOME").ok_or_else(|| GatewayHttpError {
            error: ModelError::InvalidResponse,
            http: HttpRecord {
                host: real_host.clone(),
                path: path.clone(),
                model: model.clone(),
                status: None,
                request_id: None,
                duration_ms: 0,
                error_kind: None,
                failure_body: None,
                source_ip: None,
                remote_addr: None,
                dns_ips: dns_ips.clone(),
                no_proxy,
                public_ip: None,
            },
        })?)
        .join(home_relative)
    } else {
        std::path::PathBuf::from(&config.key_file)
    };
    let key = std::fs::read_to_string(key_path).map_err(|_| GatewayHttpError {
        error: ModelError::InvalidResponse,
        http: HttpRecord {
            host: real_host.clone(),
            path: path.clone(),
            model: model.clone(),
            status: None,
            request_id: None,
            duration_ms: 0,
            error_kind: None,
            failure_body: None,
            source_ip: None,
            remote_addr: None,
            dns_ips: dns_ips.clone(),
            no_proxy,
            public_ip: None,
        },
    })?;
    if key.trim().is_empty() {
        return Err(GatewayHttpError {
            error: ModelError::InvalidResponse,
            http: HttpRecord {
                host: real_host.clone(),
                path: path.clone(),
                model: model.clone(),
                status: None,
                request_id: None,
                duration_ms: 0,
                error_kind: None,
                failure_body: None,
                source_ip: None,
                remote_addr: None,
                dns_ips: dns_ips.clone(),
                no_proxy,
                public_ip: None,
            },
        });
    }
    let payload = serde_json::json!({
        "model": config.model,
        "messages": messages,
        "stream": false,
        "temperature": 0,
        "chat_template_kwargs": {"enable_thinking": config.enable_thinking}
    });
    if serde_json::to_vec(&payload)
        .map_err(|_| GatewayHttpError {
            error: ModelError::InvalidResponse,
            http: HttpRecord {
                host: real_host.clone(),
                path: path.clone(),
                model: model.clone(),
                status: None,
                request_id: None,
                duration_ms: 0,
                error_kind: None,
                failure_body: None,
                source_ip: None,
                remote_addr: None,
                dns_ips: dns_ips.clone(),
                no_proxy,
                public_ip: None,
            },
        })?
        .len()
        > 128 * 1024
    {
        return Err(GatewayHttpError {
            error: ModelError::InvalidResponse,
            http: HttpRecord {
                host: real_host.clone(),
                path: path.clone(),
                model: model.clone(),
                status: None,
                request_id: None,
                duration_ms: 0,
                error_kind: None,
                failure_body: None,
                source_ip: None,
                remote_addr: None,
                dns_ips: dns_ips.clone(),
                no_proxy,
                public_ip: None,
            },
        });
    }
    let mut client_builder = Client::builder().redirect(reqwest::redirect::Policy::none());
    if no_proxy {
        client_builder = client_builder.no_proxy();
    }
    let client = client_builder.build().map_err(|_| GatewayHttpError {
        error: ModelError::InvalidResponse,
        http: HttpRecord {
            host: real_host.clone(),
            path: path.clone(),
            model: model.clone(),
            status: None,
            request_id: None,
            duration_ms: 0,
            error_kind: None,
            failure_body: None,
            source_ip: None,
            remote_addr: None,
            dns_ips: dns_ips.clone(),
            no_proxy,
            public_ip: None,
        },
    })?;
    let started = tokio::time::Instant::now();
    let mut response = tokio::time::timeout(
        gateway_timeout,
        client
            .post(url)
            .bearer_auth(key.trim())
            .json(&payload)
            .send(),
    )
    .await
    .map_err(|_| GatewayHttpError {
        error: ModelError::GatewayTimedOut {
            phase: "connect",
            connect_ms: None,
            first_byte_ms: None,
            total_ms: started.elapsed().as_millis(),
            host: host.clone(),
        },
        http: HttpRecord {
            host: real_host.clone(),
            path: path.clone(),
            model: model.clone(),
            status: None,
            request_id: None,
            duration_ms: started.elapsed().as_millis(),
            error_kind: Some(HttpErrorKind::Timeout),
            failure_body: None,
            source_ip: None,
            remote_addr: None,
            dns_ips: dns_ips.clone(),
            no_proxy,
            public_ip: None,
        },
    })?
    .map_err(|_| GatewayHttpError {
        error: ModelError::InvalidResponse,
        http: HttpRecord {
            host: real_host.clone(),
            path: path.clone(),
            model: model.clone(),
            status: None,
            request_id: None,
            duration_ms: started.elapsed().as_millis(),
            error_kind: Some(HttpErrorKind::Network),
            failure_body: None,
            source_ip: None,
            remote_addr: None,
            dns_ips: dns_ips.clone(),
            no_proxy,
            public_ip: None,
        },
    })?;
    let connect_ms = started.elapsed().as_millis();
    let status = response.status().as_u16();
    let remote_addr = response.remote_addr().map(|addr| addr.to_string());
    let source_ip = response
        .remote_addr()
        .and_then(resolve_source_ip_for_remote)
        .map(|ip| ip.to_string());
    let request_id = response_request_id(response.headers());
    if !response.status().is_success() {
        let failure_body = read_failure_body_preview(
            &mut response,
            gateway_timeout,
            HTTP_FAILURE_BODY_PREVIEW_BYTES,
        )
        .await;
        return Err(GatewayHttpError {
            error: ModelError::HttpStatus(status),
            http: HttpRecord {
                host: real_host.clone(),
                path: path.clone(),
                model: model.clone(),
                status: Some(status),
                request_id,
                duration_ms: started.elapsed().as_millis(),
                error_kind: Some(HttpErrorKind::HttpStatus),
                failure_body,
                source_ip,
                remote_addr,
                dns_ips: dns_ips.clone(),
                no_proxy,
                public_ip: None,
            },
        });
    }
    let mut body = Vec::new();
    let mut first_byte_ms = None;
    while let Some(chunk) = tokio::time::timeout(gateway_timeout, response.chunk())
        .await
        .map_err(|_| GatewayHttpError {
            error: ModelError::GatewayTimedOut {
                phase: if first_byte_ms.is_none() {
                    "first_byte"
                } else {
                    "body"
                },
                connect_ms: Some(connect_ms),
                first_byte_ms,
                total_ms: started.elapsed().as_millis(),
                host: host.clone(),
            },
            http: HttpRecord {
                host: real_host.clone(),
                path: path.clone(),
                model: model.clone(),
                status: Some(status),
                request_id: request_id.clone(),
                duration_ms: started.elapsed().as_millis(),
                error_kind: Some(HttpErrorKind::Timeout),
                failure_body: None,
                source_ip: None,
                remote_addr: remote_addr.clone(),
                dns_ips: dns_ips.clone(),
                no_proxy,
                public_ip: None,
            },
        })?
        .map_err(|_| GatewayHttpError {
            error: ModelError::InvalidResponse,
            http: HttpRecord {
                host: real_host.clone(),
                path: path.clone(),
                model: model.clone(),
                status: Some(status),
                request_id: request_id.clone(),
                duration_ms: started.elapsed().as_millis(),
                error_kind: Some(HttpErrorKind::Network),
                failure_body: None,
                source_ip: None,
                remote_addr: remote_addr.clone(),
                dns_ips: dns_ips.clone(),
                no_proxy,
                public_ip: None,
            },
        })?
    {
        if first_byte_ms.is_none() {
            first_byte_ms = Some(started.elapsed().as_millis());
        }
        if chunk.len() > (16 * 1024usize).saturating_sub(body.len()) {
            return Err(GatewayHttpError {
                error: ModelError::ResponseTooLarge,
                http: HttpRecord {
                    host: real_host.clone(),
                    path: path.clone(),
                    model: model.clone(),
                    status: Some(status),
                    request_id: request_id.clone(),
                    duration_ms: started.elapsed().as_millis(),
                    error_kind: None,
                    failure_body: None,
                    source_ip: None,
                    remote_addr: remote_addr.clone(),
                    dns_ips: dns_ips.clone(),
                    no_proxy,
                    public_ip: None,
                },
            });
        }
        body.extend_from_slice(&chunk);
    }
    let response: Value = serde_json::from_slice(&body).map_err(|_| GatewayHttpError {
        error: ModelError::InvalidResponse,
        http: HttpRecord {
            host: real_host.clone(),
            path: path.clone(),
            model: model.clone(),
            status: Some(status),
            request_id: request_id.clone(),
            duration_ms: started.elapsed().as_millis(),
            error_kind: None,
            failure_body: None,
            source_ip: None,
            remote_addr: remote_addr.clone(),
            dns_ips: dns_ips.clone(),
            no_proxy,
            public_ip: None,
        },
    })?;
    let content = response["choices"][0]["message"]["content"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| GatewayHttpError {
            error: ModelError::InvalidResponse,
            http: HttpRecord {
                host: real_host.clone(),
                path: path.clone(),
                model: model.clone(),
                status: Some(status),
                request_id: request_id.clone(),
                duration_ms: started.elapsed().as_millis(),
                error_kind: None,
                failure_body: None,
                source_ip: None,
                remote_addr: remote_addr.clone(),
                dns_ips: dns_ips.clone(),
                no_proxy,
                public_ip: None,
            },
        })?;
    Ok((
        content,
        HttpRecord {
            host: real_host,
            path,
            model,
            status: Some(status),
            request_id,
            duration_ms: started.elapsed().as_millis(),
            error_kind: None,
            failure_body: None,
            source_ip,
            remote_addr,
            dns_ips,
            no_proxy,
            public_ip: None,
        },
    ))
}

async fn resolve_dns_ips(url: &reqwest::Url) -> Vec<String> {
    let Some(host) = url.host_str() else {
        return Vec::new();
    };
    if let Ok(ip) = host.parse::<IpAddr>() {
        return vec![ip.to_string()];
    }
    let Some(port) = url.port_or_known_default() else {
        return Vec::new();
    };
    let Ok(iter) = tokio::net::lookup_host((host, port)).await else {
        return Vec::new();
    };
    let mut ips = Vec::new();
    for socket in iter {
        let value = socket.ip().to_string();
        if !ips.iter().any(|existing| existing == &value) {
            ips.push(value);
        }
    }
    ips
}

fn resolve_source_ip_for_remote(remote: SocketAddr) -> Option<IpAddr> {
    let bind_addr = if remote.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let socket = std::net::UdpSocket::bind(bind_addr).ok()?;
    socket.connect(remote).ok()?;
    Some(socket.local_addr().ok()?.ip())
}

fn response_request_id(headers: &HeaderMap) -> Option<String> {
    const REQUEST_ID_HEADERS: [&str; 4] = [
        "request-id",
        "x-request-id",
        "x-amzn-requestid",
        "x-amz-request-id",
    ];
    REQUEST_ID_HEADERS.iter().find_map(|name| {
        headers
            .get(*name)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    })
}

async fn read_failure_body_preview(
    response: &mut reqwest::Response,
    gateway_timeout: Duration,
    max_bytes: usize,
) -> Option<HttpFailureBody> {
    let mut body = Vec::new();
    let mut truncated = false;
    loop {
        let chunk = tokio::time::timeout(gateway_timeout, response.chunk()).await;
        let chunk = match chunk {
            Ok(Ok(chunk)) => chunk,
            _ => break,
        };
        let Some(chunk) = chunk else {
            break;
        };
        let room = max_bytes.saturating_sub(body.len());
        if room == 0 {
            truncated = true;
            break;
        }
        if chunk.len() > room {
            body.extend_from_slice(&chunk[..room]);
            truncated = true;
            break;
        }
        body.extend_from_slice(&chunk);
    }
    if body.is_empty() {
        None
    } else {
        Some(HttpFailureBody {
            preview: String::from_utf8_lossy(&body).into_owned(),
            truncated,
        })
    }
}

pub(crate) const UNKNOWN_PUBLIC_IP: &str = "未知";
pub(crate) const DEFAULT_FAILURE_PUBLIC_IP_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
pub(crate) const DEFAULT_FAILURE_PUBLIC_IP_PROBE_CACHE: Duration = Duration::from_secs(600);
pub(crate) const GATEWAY_REASON_HUB_CHARS: usize = 200;
pub(crate) const GATEWAY_REASON_USER_CHARS: usize = 80;

fn public_ip_cache() -> &'static Mutex<HashMap<String, (tokio::time::Instant, String)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (tokio::time::Instant, String)>>> =
        OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn clear_public_ip_probe_cache() {
    if let Ok(mut cache) = public_ip_cache().lock() {
        cache.clear();
    }
}

pub(crate) fn extract_failure_reason(body: &str) -> String {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        if let Some(text) = failure_reason_from_value(&value) {
            return text;
        }
    }
    one_line_reason(trimmed)
}

fn failure_reason_from_value(value: &Value) -> Option<String> {
    for key in ["message", "error", "msg", "reason", "detail"] {
        match value.get(key) {
            Some(Value::String(text)) if !text.trim().is_empty() => {
                return Some(one_line_reason(text));
            }
            Some(nested) if nested.is_object() => {
                if let Some(text) = failure_reason_from_value(nested) {
                    return Some(text);
                }
            }
            _ => {}
        }
    }
    None
}

fn one_line_reason(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .to_string()
}

pub(crate) fn clip_reason(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        if out.chars().count() >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

pub(crate) async fn probe_public_ip(url: &str) -> String {
    probe_public_ip_with_timeout(url, DEFAULT_FAILURE_PUBLIC_IP_PROBE_TIMEOUT).await
}

pub(crate) async fn probe_public_ip_with_timeout(url: &str, timeout: Duration) -> String {
    let url = url.trim();
    if url.is_empty() {
        return UNKNOWN_PUBLIC_IP.into();
    }
    if let Ok(cache) = public_ip_cache().lock() {
        if let Some((at, ip)) = cache.get(url) {
            if tokio::time::Instant::now().saturating_duration_since(*at)
                < DEFAULT_FAILURE_PUBLIC_IP_PROBE_CACHE
            {
                return ip.clone();
            }
        }
    }
    let ip = match tokio::time::timeout(timeout, fetch_public_ip(url)).await {
        Ok(Ok(ip)) if !ip.is_empty() => ip,
        _ => UNKNOWN_PUBLIC_IP.into(),
    };
    if let Ok(mut cache) = public_ip_cache().lock() {
        cache.insert(url.to_string(), (tokio::time::Instant::now(), ip.clone()));
    }
    ip
}

async fn fetch_public_ip(url: &str) -> Result<String, ()> {
    let parsed = reqwest::Url::parse(url).map_err(|_| ())?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(());
    }
    let client = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| ())?;
    let response = client.get(parsed).send().await.map_err(|_| ())?;
    if !response.status().is_success() {
        return Err(());
    }
    let body = response.text().await.map_err(|_| ())?;
    let candidate = body
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .to_string();
    if candidate.parse::<std::net::IpAddr>().is_ok() {
        Ok(candidate)
    } else if let Ok(value) = serde_json::from_str::<Value>(&candidate) {
        ["ip", "origin", "query"]
            .iter()
            .find_map(|key| value.get(*key).and_then(Value::as_str))
            .map(str::trim)
            .filter(|ip| ip.parse::<std::net::IpAddr>().is_ok())
            .map(str::to_string)
            .ok_or(())
    } else {
        Err(())
    }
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
    use super::{
        clip_reason, default_failure_public_ip_probe_url, default_gateway_timeout_ms,
        extract_failure_reason, gateway_timeout, redact_host, ChatConfig, ModelError,
        DEFAULT_FAILURE_PUBLIC_IP_PROBE_URL,
    };
    use crate::agent::brakes::{
        BrakeSettings, DEFAULT_CONSECUTIVE_TOOL_FAIL_LIMIT, DEFAULT_HARD_TURN_LIMIT,
        DEFAULT_RUN_TIMEOUT_SECS, DEFAULT_SHELL_TIMEOUT_MAX_SECS, DEFAULT_SHELL_TIMEOUT_SECS,
        DEFAULT_SOFT_TURN_LIMIT,
    };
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
        assert_eq!(
            gateway_timeout(&config).unwrap(),
            Duration::from_millis(1500)
        );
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

    #[test]
    fn extracts_gateway_message_from_json_body() {
        assert_eq!(
            extract_failure_reason(r#"{"message":"Your IP address is not allowed"}"#),
            "Your IP address is not allowed"
        );
        assert_eq!(
            extract_failure_reason(r#"{"error":{"message":"fictional upstream denied"}}"#),
            "fictional upstream denied"
        );
        assert_eq!(clip_reason("abcd", 3), "abc…");
    }

    #[test]
    fn production_public_ip_probe_default_is_named_constant() {
        assert_eq!(
            DEFAULT_FAILURE_PUBLIC_IP_PROBE_URL,
            "https://api64.ipify.org"
        );
        assert!(default_failure_public_ip_probe_url().is_empty());
    }

    #[test]
    fn brake_fields_deserialize_with_defaults() {
        let config: ChatConfig = serde_json::from_str(
            r#"{
                "url":"https://example.invalid/v1/chat/completions",
                "model":"test-model",
                "key_file":"./llm.key"
            }"#,
        )
        .unwrap();
        assert_eq!(config.soft_turn_limit, DEFAULT_SOFT_TURN_LIMIT);
        assert_eq!(config.hard_turn_limit, DEFAULT_HARD_TURN_LIMIT);
        assert_eq!(config.run_timeout_secs, DEFAULT_RUN_TIMEOUT_SECS);
        assert_eq!(
            config.consecutive_tool_fail_limit,
            DEFAULT_CONSECUTIVE_TOOL_FAIL_LIMIT
        );
        assert_eq!(config.shell_timeout_secs, DEFAULT_SHELL_TIMEOUT_SECS);
        assert_eq!(
            config.shell_timeout_max_secs,
            DEFAULT_SHELL_TIMEOUT_MAX_SECS
        );
    }

    #[test]
    fn brake_fields_deserialize_with_explicit_overrides() {
        let config: ChatConfig = serde_json::from_str(
            r#"{
                "url":"https://example.invalid/v1/chat/completions",
                "model":"test-model",
                "key_file":"./llm.key",
                "soft_turn_limit":28,
                "hard_turn_limit":40,
                "run_timeout_secs":700,
                "consecutive_tool_fail_limit":4,
                "shell_timeout_secs":90,
                "shell_timeout_max_secs":900
            }"#,
        )
        .unwrap();
        assert_eq!(config.soft_turn_limit, 28);
        assert_eq!(config.hard_turn_limit, 40);
        assert_eq!(config.run_timeout_secs, 700);
        assert_eq!(config.consecutive_tool_fail_limit, 4);
        assert_eq!(config.shell_timeout_secs, 90);
        assert_eq!(config.shell_timeout_max_secs, 900);
    }

    #[test]
    fn brake_fields_are_clamped_in_brake_settings() {
        let config: ChatConfig = serde_json::from_str(
            r#"{
                "url":"https://example.invalid/v1/chat/completions",
                "model":"test-model",
                "key_file":"./llm.key",
                "soft_turn_limit":35,
                "hard_turn_limit":35,
                "run_timeout_secs":0,
                "consecutive_tool_fail_limit":0,
                "shell_timeout_secs":120,
                "shell_timeout_max_secs":60
            }"#,
        )
        .unwrap();
        assert_eq!(
            BrakeSettings::from_config(&config),
            BrakeSettings::default()
        );
    }

    #[test]
    fn chat_config_still_rejects_unknown_fields() {
        let err = serde_json::from_str::<ChatConfig>(
            r#"{
                "url":"https://example.invalid/v1/chat/completions",
                "model":"test-model",
                "key_file":"./llm.key",
                "unknown_field":1
            }"#,
        )
        .err()
        .unwrap();
        assert!(err.to_string().contains("unknown field"));
    }
}
