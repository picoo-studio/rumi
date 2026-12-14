//! Model gateway configuration, OpenAI-compatible HTTP transport, and diagnostics.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use reqwest::header::HeaderMap;
use reqwest::Client;
use reqwest::Url;
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum ModelError {
    InvalidConfiguration(String),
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

#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ChatConfig {
    pub url: String,
    pub model: String,
    pub model_routing: ModelRouting,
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
    /// Compact once the request input grows past this many tokens, well before the
    /// model window fills; 0 and absent both mean the default, which is window-only
    /// (the default sits far above any window, so the soft line stays off).
    #[serde(default = "default_compact_at_tokens")]
    pub compact_at_tokens: u64,
    /// Character cap for outline/summary. Zero disables rule-note injection in all modes.
    #[serde(default = "default_rule_notes_preamble_max_chars")]
    pub rule_notes_preamble_max_chars: u64,
    /// `full`: complete Markdown bodies (default); `outline`: `##` headings;
    /// `summary`: one 80-char line per note. Unknown values fall back to `full`.
    #[serde(default = "default_rule_notes_preamble_mode")]
    pub rule_notes_preamble_mode: String,
    /// Max characters of a section's leading sentence; 0 keeps heading names only.
    #[serde(default = "default_rule_notes_section_lead_max_chars")]
    pub rule_notes_section_lead_max_chars: u64,
    /// Fallback scope for rule notes; empty uses the current executor name.
    #[serde(default)]
    pub rule_notes_scope: String,
    pub timeout_ms: u64,
    #[serde(default = "default_turn_log_active_max_bytes")]
    pub turn_log_active_max_bytes: u64,
    #[serde(default = "default_turn_log_archive_max_bytes")]
    pub turn_log_archive_max_bytes: u64,
    #[serde(default = "default_failure_public_ip_probe_url")]
    pub failure_public_ip_probe_url: String,
    #[serde(default = "default_shell_timeout_secs")]
    pub shell_timeout_secs: u64,
    #[serde(default = "default_shell_timeout_max_secs")]
    pub shell_timeout_max_secs: u64,
    /// 建卡目标字数的提醒线（R-任务卡）：0 ＝ 关闭该条检查，缺省取
    /// `ledger::task::DEFAULT_CARD_GOAL_MAX_CHARS`，不在这里另写一个数。
    /// 建卡时由 `ledger::task::card_goal_max_chars` 读同一个值，改完对下一张卡生效。
    #[serde(default = "default_card_goal_max_chars")]
    pub card_goal_max_chars: u64,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ModelRouting {
    pub session: Option<String>,
    pub background: Option<String>,
    #[serde(rename = "classifier_shadow")]
    _retired_classifier_shadow: Option<serde_json::Value>,
}

impl ModelRouting {
    pub(crate) fn validate(&self) -> Result<(), String> {
        for (lane, model) in [
            ("session", self.session.as_deref()),
            ("background", self.background.as_deref()),
        ] {
            if model.is_some_and(|model| {
                model.is_empty()
                    || model
                        .chars()
                        .any(|ch| ch.is_whitespace() || ch.is_control())
            }) {
                return Err(format!(
                    "llm.json 的 model_routing.{lane} 必须是有效的模型名"
                ));
            }
        }
        Ok(())
    }
}

const DEFAULT_GATEWAY_TIMEOUT_MS: u64 = 120_000;
pub(crate) const DEFAULT_CONTEXT_WINDOW_TOKENS: u64 = 128_000;
pub(crate) const DEFAULT_RESERVE_TOKENS: u64 = 16_384;
pub(crate) const DEFAULT_KEEP_RECENT_TOKENS: u64 = 20_000;
/// 输入涨过这个数就先压一轮；远大于任何窗口即等于关闭软线，只按窗口余量压。
/// 旧值 48_000 的依据「只压最长 6%」已被 410 次实测推翻：压缩前 p50 58.6K、p90 96.1K，
/// 压缩后仍高于 48K 的占 40.5%，且窗口线命中 0 次——软线成了唯一触发源，长会话逐边界重复压。
/// 现取 1_000_000（≈任何窗口的 8 倍以上）先放到等于关闭，观察一段再定最终值；
/// 需要软线时在 llm.json 显式写 compact_at_tokens 覆盖。
pub(crate) const DEFAULT_COMPACT_AT_TOKENS: u64 = 1_000_000;
const DEFAULT_TURN_LOG_ACTIVE_MAX_BYTES: u64 = 50 * 1024 * 1024;
const DEFAULT_TURN_LOG_ARCHIVE_MAX_BYTES: u64 = 200 * 1024 * 1024;
const DEFAULT_FAILURE_PUBLIC_IP_PROBE_URL: &str = "https://api64.ipify.org";
pub(crate) const GATEWAY_NO_PROXY: bool = true;

async fn gateway_client() -> Result<&'static Client, reqwest::Error> {
    static CLIENT: tokio::sync::OnceCell<Client> = tokio::sync::OnceCell::const_new();
    CLIENT
        .get_or_try_init(|| async {
            let builder = Client::builder().redirect(reqwest::redirect::Policy::none());
            let builder = if GATEWAY_NO_PROXY {
                builder.no_proxy()
            } else {
                builder
            };
            builder.build()
        })
        .await
}

/// 私网段判定：网关落在这些段里只能直连，任何系统代理都会把它挡在门外。
/// 返回应加进代理 Bypass 的 CIDR，用于给出可执行的修法而不只是描述现象。
fn bypass_cidr(ip: std::net::IpAddr) -> Option<&'static str> {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let o = v4.octets();
            if v4.is_loopback() {
                Some("127.0.0.0/8")
            } else if o[0] == 100 && (64..128).contains(&o[1]) {
                Some("100.64.0.0/10")
            } else if o[0] == 10 {
                Some("10.0.0.0/8")
            } else if o[0] == 172 && (16..32).contains(&o[1]) {
                Some("172.16.0.0/12")
            } else if o[0] == 192 && o[1] == 168 {
                Some("192.168.0.0/16")
            } else {
                None
            }
        }
        std::net::IpAddr::V6(v6) => v6.is_loopback().then_some("::1/128"),
    }
}

/// 5xx 失败诊断：网关是私网地址时，常见成因是本地代理（SSR/Clash 增强模式）劫持了私网段，
/// 服务端在公网回不到这台机器。只补成因与修法，不改判定。
pub(crate) fn gateway_hint(config: &ChatConfig) -> Option<String> {
    let url = Url::parse(&config.url).ok()?;
    let host = url.host_str()?.to_string();
    let ip: std::net::IpAddr = host.parse().ok()?;
    let cidr = bypass_cidr(ip)?;
    if !GATEWAY_NO_PROXY {
        return None;
    }
    Some(format!(
        "网关 {host} 是私网地址，rumi 已禁用代理；若同时开着系统代理或 SSR/Clash 增强模式，把 {cidr} 加进 Bypass 再试"
    ))
}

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

fn default_compact_at_tokens() -> u64 {
    DEFAULT_COMPACT_AT_TOKENS
}

const DEFAULT_RULE_NOTES_PREAMBLE_MAX_CHARS: u64 = 5_600;

const DEFAULT_RULE_NOTES_PREAMBLE_MODE: &str = "full";
/// 章节首句截断：0 ＝ 条目只出章节标题。
///
/// 标题已写成判据句（`## 一、<触发条件＋动作>`），首句只是重复，带上去既占预算又把
/// 标题截成半句；关掉后每行都是一条完整判据，且 17 篇全进。
pub(crate) const DEFAULT_RULE_NOTES_SECTION_LEAD_MAX_CHARS: u64 = 0;

impl ChatConfig {
    /// 建卡目标字数提醒线；0 ＝ 关闭该条检查。建卡侧经
    /// `ledger::task::card_goal_max_chars` 读同一路径取这个值。
    pub(crate) fn card_goal_max_chars(&self) -> usize {
        usize::try_from(self.card_goal_max_chars).unwrap_or(usize::MAX)
    }

    /// 规则笔记开场注入的形态与范围；未知形态用全文。
    pub(crate) fn rule_notes_opts(&self) -> crate::agent::rule_notes::RenderOpts {
        use crate::agent::rule_notes::{Mode, RenderOpts};
        let mode = match self
            .rule_notes_preamble_mode
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "summary" => Mode::Summary,
            "outline" => Mode::Outline,
            _ => Mode::Full,
        };
        RenderOpts {
            mode,
            lead_max_chars: usize::try_from(self.rule_notes_section_lead_max_chars)
                .unwrap_or(usize::MAX),
            scope: self.rule_notes_scope.trim().to_ascii_lowercase(),
        }
    }
}

fn default_rule_notes_preamble_mode() -> String {
    DEFAULT_RULE_NOTES_PREAMBLE_MODE.to_string()
}

fn default_rule_notes_section_lead_max_chars() -> u64 {
    DEFAULT_RULE_NOTES_SECTION_LEAD_MAX_CHARS
}

fn default_rule_notes_preamble_max_chars() -> u64 {
    DEFAULT_RULE_NOTES_PREAMBLE_MAX_CHARS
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

fn default_shell_timeout_secs() -> u64 {
    crate::agent::shell_timeout::DEFAULT_SHELL_TIMEOUT_SECS
}

fn default_shell_timeout_max_secs() -> u64 {
    crate::agent::shell_timeout::DEFAULT_SHELL_TIMEOUT_MAX_SECS
}

fn default_card_goal_max_chars() -> u64 {
    u64::try_from(crate::ledger::task::DEFAULT_CARD_GOAL_MAX_CHARS).unwrap_or(u64::MAX)
}

impl Default for ChatConfig {
    fn default() -> Self {
        Self {
            url: "https://llm-gw.maxiot-inc.com/v1/chat/completions".into(),
            model: "sh-Qwen3.8-Flash-Next-FP8".into(),
            model_routing: ModelRouting::default(),
            key_file: "~/.rumi/llm.key".into(),
            enable_thinking: false,
            enable_rig_loop: false,
            context_window_tokens: default_context_window_tokens(),
            reserve_tokens: default_reserve_tokens(),
            keep_recent_tokens: default_keep_recent_tokens(),
            compact_at_tokens: default_compact_at_tokens(),
            rule_notes_preamble_max_chars: default_rule_notes_preamble_max_chars(),
            rule_notes_preamble_mode: default_rule_notes_preamble_mode(),
            rule_notes_section_lead_max_chars: default_rule_notes_section_lead_max_chars(),
            rule_notes_scope: String::new(),
            timeout_ms: default_gateway_timeout_ms(),
            turn_log_active_max_bytes: default_turn_log_active_max_bytes(),
            turn_log_archive_max_bytes: default_turn_log_archive_max_bytes(),
            failure_public_ip_probe_url: default_failure_public_ip_probe_url(),
            shell_timeout_secs: default_shell_timeout_secs(),
            shell_timeout_max_secs: default_shell_timeout_max_secs(),
            card_goal_max_chars: default_card_goal_max_chars(),
        }
    }
}

pub(crate) fn config_from(data: &Path) -> Result<Option<ChatConfig>, String> {
    let path = data.join("llm.json");
    if !path.exists() {
        return Ok(None);
    }
    let bytes = std::fs::read(&path).map_err(|error| format!("llm.json 读不了：{error}"))?;
    let mut config = serde_json::from_slice::<ChatConfig>(&bytes)
        .map_err(|error| format!("llm.json 格式不对：{error}"))?;
    config.model_routing.validate()?;
    // The runtime section overrides legacy runtime fields in llm.json.
    if let Some(runtime) = crate::config::runtime(data) {
        runtime.apply(&mut config);
    }
    Ok(Some(config))
}

pub(crate) fn gateway_timeout(config: &ChatConfig) -> Result<Duration, ModelError> {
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
    request_completion(config, messages, false)
        .await
        .map(|(content, _)| content)
        .map_err(|error| error.error)
}

/// OpenAI-compatible transport with HTTP record for audit logging.
pub(crate) async fn chat_completion_with_http(
    config: &ChatConfig,
    messages: Value,
) -> Result<(String, HttpRecord), GatewayHttpError> {
    request_completion(config, messages, true).await
}

async fn request_completion(
    config: &ChatConfig,
    messages: Value,
    audit_network: bool,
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
        error: ModelError::InvalidConfiguration("llm.url 不是有效的网址".into()),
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
    let loopback = url.host_str().is_some_and(|host| {
        host == "localhost"
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    });
    let invalid = if !(url.scheme() == "https" || (url.scheme() == "http" && loopback)) {
        Some("直连模式只支持 HTTPS 或本机 HTTP 网关")
    } else if !url.username().is_empty() || url.password().is_some() {
        Some("llm.url 不支持内嵌用户名或密码")
    } else if config.model.trim().is_empty() {
        Some("llm.model 不能为空")
    } else {
        None
    };
    if let Some(reason) = invalid {
        return Err(GatewayHttpError {
            error: ModelError::InvalidConfiguration(reason.into()),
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
                dns_ips: Vec::new(),
                no_proxy,
                public_ip: None,
            },
        });
    }
    let dns_ips = if audit_network {
        resolve_dns_ips(&url).await
    } else {
        Vec::new()
    };
    let key = crate::config::llm_key(crate::data_dir(), &config.key_file).map_err(|_| {
        GatewayHttpError {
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
        }
    })?;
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
    let client = gateway_client().await.map_err(|_| GatewayHttpError {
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
        client.post(url).bearer_auth(&key).json(&payload).send(),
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
    let source_ip = if audit_network {
        response
            .remote_addr()
            .and_then(resolve_source_ip_for_remote)
            .map(|ip| ip.to_string())
    } else {
        None
    };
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
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn short_completion_omits_network_probes_but_audited_turn_keeps_them() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://localhost:{}/v1/chat/completions",
            listener.local_addr().unwrap().port()
        );
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(|| async {
                axum::Json(json!({"choices":[{"message":{"content":"mock answer"}}]}))
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let key = std::env::temp_dir().join(format!(
            "rumi-gateway-diagnostics-{}.key",
            rumi_core::protocol::nid()
        ));
        std::fs::write(&key, "mock-key").unwrap();
        let config = ChatConfig {
            url,
            key_file: key.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let messages = json!([{"role":"user","content":"现在到哪一步了？"}]);
        let short = request_completion(&config, messages.clone(), false).await;
        let audited = chat_completion_with_http(&config, messages).await;
        server.abort();
        std::fs::remove_file(key).unwrap();
        let (short_answer, short_http) = short.unwrap();
        let (audited_answer, audited_http) = audited.unwrap();
        assert_eq!(short_answer, audited_answer);
        assert!(short_http.dns_ips.is_empty());
        assert!(short_http.source_ip.is_none());
        assert!(audited_http.dns_ips.iter().any(|ip| ip == "127.0.0.1"));
        assert_eq!(audited_http.source_ip.as_deref(), Some("127.0.0.1"));
    }
}
