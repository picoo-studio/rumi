//! Model gateway configuration, OpenAI-compatible HTTP transport, and diagnostics.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use bytes::Bytes;
use reqwest::header::{HeaderMap, CONTENT_TYPE};
use reqwest::Client;
use reqwest::Url;
use serde::{Deserialize, Serialize};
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

#[derive(Debug, Clone, Default, Eq, PartialEq)]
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

impl HttpRecord {
    fn failure(&self, error: ModelError) -> GatewayHttpError {
        GatewayHttpError {
            error,
            http: self.clone(),
        }
    }

    fn timed_failure(
        &self,
        error: ModelError,
        kind: Option<HttpErrorKind>,
        duration_ms: u128,
    ) -> GatewayHttpError {
        let mut failure = self.failure(error);
        failure.http.duration_ms = duration_ms;
        failure.http.error_kind = kind;
        failure
    }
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
    /// Tokens kept verbatim at the head of history when compacting.
    #[serde(default = "default_keep_head_tokens")]
    pub keep_head_tokens: u64,
    /// While a turn runs, clip old tool outputs once history grows past this many
    /// tokens (takes effect earlier if compact_at_tokens is lower).
    #[serde(default = "default_history_trim_at_tokens")]
    pub history_trim_at_tokens: u64,
    /// Characters of a clipped tool output kept as head.
    #[serde(default = "default_tool_result_head_chars")]
    pub tool_result_head_chars: u64,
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
    /// 遗留配置位：建卡尺寸软警告已随验收链路删除，账本不再读这个值。
    /// 字段保留只为兼容 `rumi.config.json` 的 runtime 节与旧 `llm.json` 解析
    /// （`config::Runtime::apply` 仍会写它），不再产生任何门禁或警告。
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
/// 压缩时首部保留原文的预算（方案 B）：会话开头的原始目标与早期结论
/// 逐字保留，不进摘要，避免关键结论随反复重述漂移。
pub(crate) const DEFAULT_KEEP_HEAD_TOKENS: u64 = 4_000;
/// 输入涨过这个数就先压一轮；远大于任何窗口即等于关闭软线，只按窗口余量压。
/// 旧值 48_000 的依据「只压最长 6%」已被 410 次实测推翻：压缩前 p50 58.6K、p90 96.1K，
/// 压缩后仍高于 48K 的占 40.5%，且窗口线命中 0 次——软线成了唯一触发源，长会话逐边界重复压。
/// 现取 1_000_000（≈任何窗口的 8 倍以上）先放到等于关闭，观察一段再定最终值；
/// 需要软线时在 llm.json 显式写 compact_at_tokens 覆盖。
pub(crate) const DEFAULT_COMPACT_AT_TOKENS: u64 = 1_000_000;
/// 回合内历史涨过它就先压旧工具输出（token）；与 compact_at_tokens 取更早者。
pub(crate) const DEFAULT_HISTORY_TRIM_AT_TOKENS: u64 = 48_000;
/// 工具输出被压短时保留的开头字符数。
pub(crate) const DEFAULT_TOOL_RESULT_HEAD_CHARS: u64 = 512;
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

fn default_keep_head_tokens() -> u64 {
    DEFAULT_KEEP_HEAD_TOKENS
}

fn default_history_trim_at_tokens() -> u64 {
    DEFAULT_HISTORY_TRIM_AT_TOKENS
}

fn default_tool_result_head_chars() -> u64 {
    DEFAULT_TOOL_RESULT_HEAD_CHARS
}

const DEFAULT_RULE_NOTES_PREAMBLE_MAX_CHARS: u64 = 5_600;

const DEFAULT_RULE_NOTES_PREAMBLE_MODE: &str = "full";
/// 章节首句截断：0 ＝ 条目只出章节标题。
///
/// 标题已写成判据句（`## 一、<触发条件＋动作>`），首句只是重复，带上去既占预算又把
/// 标题截成半句；关掉后每行都是一条完整判据，且 17 篇全进。
pub(crate) const DEFAULT_RULE_NOTES_SECTION_LEAD_MAX_CHARS: u64 = 0;

impl ChatConfig {
    /// 规则笔记开场注入的形态与范围；未知形态用全文。
    /// 本开关只作用于注入表里 `full` 的前缀；`summary` 前缀恒进目录块。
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

/// 遗留默认值（原 `ledger::task::DEFAULT_CARD_GOAL_MAX_CHARS`）：尺寸门禁已删，
/// 这里只为旧配置文件保留可解析的缺省值。
fn default_card_goal_max_chars() -> u64 {
    4000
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
            keep_head_tokens: default_keep_head_tokens(),
            history_trim_at_tokens: default_history_trim_at_tokens(),
            tool_result_head_chars: default_tool_result_head_chars(),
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
    let bytes = match std::fs::read(
        data.join(crate::config::RUNTIME.1.expect("runtime 保留 llm.json 回落")),
    ) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("llm.json 读不了：{error}")),
    };
    let mut config = serde_json::from_slice::<ChatConfig>(&bytes)
        .map_err(|error| format!("llm.json 格式不对：{error}"))?;
    config.model_routing.validate()?;
    // The runtime section overrides legacy runtime fields in llm.json.
    if let Some(runtime) = crate::config::runtime_with_legacy(data, Some(&bytes)) {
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
    messages: impl Serialize,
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

#[derive(Serialize)]
pub(crate) struct CompletionMessage<T> {
    pub(crate) content: T,
    pub(crate) role: &'static str,
}

#[derive(Serialize)]
struct ChatTemplateKwargs {
    enable_thinking: bool,
}

#[derive(Serialize)]
struct CompletionRequest<'a, M> {
    chat_template_kwargs: ChatTemplateKwargs,
    messages: M,
    model: &'a str,
    stream: bool,
    temperature: u8,
}

const MAX_COMPLETION_REQUEST_BYTES: usize = 128 * 1024;
const MAX_COMPLETION_RESPONSE_BYTES: usize = 16 * 1024;

#[derive(Default)]
struct CompletionBody(Vec<u8>);

impl io::Write for CompletionBody {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_COMPLETION_REQUEST_BYTES - self.0.len() {
            return Err(io::ErrorKind::WriteZero.into());
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Default)]
enum CompletionResponse {
    #[default]
    Empty,
    Single(Bytes),
    Joined(Vec<u8>),
}

impl CompletionResponse {
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Empty => &[],
            Self::Single(chunk) => chunk,
            Self::Joined(bytes) => bytes,
        }
    }

    fn push(&mut self, chunk: Bytes) -> Result<(), ModelError> {
        if chunk.len() > MAX_COMPLETION_RESPONSE_BYTES - self.as_slice().len() {
            return Err(ModelError::ResponseTooLarge);
        }
        if chunk.is_empty() {
            return Ok(());
        }
        match self {
            Self::Empty => *self = Self::Single(chunk),
            Self::Single(first) => {
                let mut bytes = Vec::with_capacity(first.len() + chunk.len());
                bytes.extend_from_slice(first);
                bytes.extend_from_slice(&chunk);
                *self = Self::Joined(bytes);
            }
            Self::Joined(bytes) => bytes.extend_from_slice(&chunk),
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(super) struct DirectEndpoint {
    url: Url,
    timeout: Duration,
    http: HttpRecord,
}

impl DirectEndpoint {
    pub(super) fn load(config: &ChatConfig) -> Result<Self, ModelError> {
        prepare_direct_endpoint(config).map_err(|error| error.error)
    }

    pub(super) fn timeout(&self) -> Duration {
        self.timeout
    }

    pub(super) async fn complete(
        self,
        config: &ChatConfig,
        key: &str,
        messages: impl Serialize,
    ) -> Result<String, ModelError> {
        send_completion(self, config, key, messages, false)
            .await
            .map(|(content, _)| content)
            .map_err(|error| error.error)
    }
}

fn prepare_direct_endpoint(config: &ChatConfig) -> Result<DirectEndpoint, GatewayHttpError> {
    let mut http = HttpRecord {
        host: "<unknown>".into(),
        path: "<unknown>".into(),
        model: config.model.clone(),
        no_proxy: GATEWAY_NO_PROXY,
        ..HttpRecord::default()
    };
    let timeout = gateway_timeout(config).map_err(|error| http.failure(error))?;
    let url = Url::parse(&config.url).map_err(|_| {
        http.failure(ModelError::InvalidConfiguration(
            "llm.url 不是有效的网址".into(),
        ))
    })?;
    http.host = url.host_str().unwrap_or("<unknown>").to_string();
    http.path = url.path().to_string();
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
        return Err(http.failure(ModelError::InvalidConfiguration(reason.into())));
    }
    Ok(DirectEndpoint { url, timeout, http })
}

async fn request_completion(
    config: &ChatConfig,
    messages: impl Serialize,
    audit_network: bool,
) -> Result<(String, HttpRecord), GatewayHttpError> {
    let mut endpoint = prepare_direct_endpoint(config)?;
    if audit_network {
        endpoint.http.dns_ips = resolve_dns_ips(&endpoint.url).await;
    }
    let key = crate::config::llm_key(crate::data_dir(), &config.key_file)
        .map_err(|_| endpoint.http.failure(ModelError::InvalidResponse))?;
    send_completion(endpoint, config, &key, messages, audit_network).await
}

async fn send_completion(
    endpoint: DirectEndpoint,
    config: &ChatConfig,
    key: &str,
    messages: impl Serialize,
    audit_network: bool,
) -> Result<(String, HttpRecord), GatewayHttpError> {
    let DirectEndpoint {
        url,
        timeout: gateway_timeout,
        mut http,
    } = endpoint;
    let host = redact_host(url.host_str());
    let mut payload = CompletionBody::default();
    serde_json::to_writer(
        &mut payload,
        &CompletionRequest {
            chat_template_kwargs: ChatTemplateKwargs {
                enable_thinking: config.enable_thinking,
            },
            messages,
            model: &config.model,
            stream: false,
            temperature: 0,
        },
    )
    .map_err(|_| http.failure(ModelError::InvalidResponse))?;
    let client = gateway_client()
        .await
        .map_err(|_| http.failure(ModelError::InvalidResponse))?;
    let started = tokio::time::Instant::now();
    let mut response = tokio::time::timeout(
        gateway_timeout,
        client
            .post(url)
            .bearer_auth(key)
            .header(CONTENT_TYPE, "application/json")
            .body(payload.0)
            .send(),
    )
    .await
    .map_err(|_| {
        let total_ms = started.elapsed().as_millis();
        http.timed_failure(
            ModelError::GatewayTimedOut {
                phase: "connect",
                connect_ms: None,
                first_byte_ms: None,
                total_ms,
                host: host.clone(),
            },
            Some(HttpErrorKind::Timeout),
            total_ms,
        )
    })?
    .map_err(|_| {
        http.timed_failure(
            ModelError::InvalidResponse,
            Some(HttpErrorKind::Network),
            started.elapsed().as_millis(),
        )
    })?;
    let connect_ms = started.elapsed().as_millis();
    let status = response.status().as_u16();
    http.status = Some(status);
    http.remote_addr = response.remote_addr().map(|addr| addr.to_string());
    http.request_id = response_request_id(response.headers());
    let source_ip = if audit_network {
        response
            .remote_addr()
            .and_then(resolve_source_ip_for_remote)
            .map(|ip| ip.to_string())
    } else {
        None
    };
    if !response.status().is_success() {
        http.failure_body = read_failure_body_preview(
            &mut response,
            gateway_timeout,
            HTTP_FAILURE_BODY_PREVIEW_BYTES,
        )
        .await;
        http.source_ip = source_ip;
        return Err(http.timed_failure(
            ModelError::HttpStatus(status),
            Some(HttpErrorKind::HttpStatus),
            started.elapsed().as_millis(),
        ));
    }
    let mut body = CompletionResponse::default();
    let mut first_byte_ms = None;
    while let Some(chunk) = tokio::time::timeout(gateway_timeout, response.chunk())
        .await
        .map_err(|_| {
            let total_ms = started.elapsed().as_millis();
            http.timed_failure(
                ModelError::GatewayTimedOut {
                    phase: if first_byte_ms.is_none() {
                        "first_byte"
                    } else {
                        "body"
                    },
                    connect_ms: Some(connect_ms),
                    first_byte_ms,
                    total_ms,
                    host: host.clone(),
                },
                Some(HttpErrorKind::Timeout),
                total_ms,
            )
        })?
        .map_err(|_| {
            http.timed_failure(
                ModelError::InvalidResponse,
                Some(HttpErrorKind::Network),
                started.elapsed().as_millis(),
            )
        })?
    {
        if first_byte_ms.is_none() {
            first_byte_ms = Some(started.elapsed().as_millis());
        }
        body.push(chunk)
            .map_err(|error| http.timed_failure(error, None, started.elapsed().as_millis()))?;
    }
    http.duration_ms = started.elapsed().as_millis();
    let mut response: Value = serde_json::from_slice(body.as_slice())
        .map_err(|_| http.failure(ModelError::InvalidResponse))?;
    let Some(Value::String(content)) = response
        .get_mut("choices")
        .and_then(|choices| choices.get_mut(0))
        .and_then(|choice| choice.get_mut("message"))
        .and_then(|message| message.get_mut("content"))
        .map(Value::take)
    else {
        return Err(http.failure(ModelError::InvalidResponse));
    };
    http.duration_ms = started.elapsed().as_millis();
    http.source_ip = source_ip;
    Ok((content, http))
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
    use axum::response::IntoResponse;
    use serde_json::json;

    #[test]
    fn model_config_reloads_legacy_and_applies_runtime_overrides() {
        let data =
            std::env::temp_dir().join(format!("rumi-model-config-{}", rumi_core::protocol::nid()));
        std::fs::create_dir(&data).unwrap();
        assert!(config_from(&data).unwrap().is_none());
        std::fs::write(
            data.join(crate::config::RUNTIME.1.unwrap()),
            r#"{"model":"first","card_goal_max_chars":800,"shell_timeout_secs":42}"#,
        )
        .unwrap();
        assert_eq!(
            config_from(&data).unwrap().unwrap().card_goal_max_chars,
            800
        );

        std::fs::write(
            data.join(crate::config::CONFIG_FILE),
            r#"{"runtime":{"card_goal_max_chars":900}}"#,
        )
        .unwrap();
        std::fs::write(
            data.join(crate::config::RUNTIME.1.unwrap()),
            r#"{"model":"second","card_goal_max_chars":700,"shell_timeout_secs":43}"#,
        )
        .unwrap();
        let config = config_from(&data).unwrap().unwrap();
        assert_eq!(config.model, "second");
        assert_eq!(config.card_goal_max_chars, 900);
        assert_eq!(config.shell_timeout_secs, 43);
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn context_budget_keys_parse_default_and_reload_live() {
        let data = std::env::temp_dir().join(format!(
            "rumi-model-budget-config-{}",
            rumi_core::protocol::nid()
        ));
        std::fs::create_dir(&data).unwrap();
        let file = data.join(crate::config::RUNTIME.1.unwrap());
        std::fs::write(&file, r#"{"model":"m"}"#).unwrap();
        let defaults = config_from(&data).unwrap().unwrap();
        assert_eq!(defaults.keep_head_tokens, DEFAULT_KEEP_HEAD_TOKENS);
        assert_eq!(
            defaults.history_trim_at_tokens,
            DEFAULT_HISTORY_TRIM_AT_TOKENS
        );
        assert_eq!(
            defaults.tool_result_head_chars,
            DEFAULT_TOOL_RESULT_HEAD_CHARS
        );

        std::fs::write(
            &file,
            r#"{"model":"m","keep_head_tokens":600,"history_trim_at_tokens":30000,"tool_result_head_chars":128}"#,
        )
        .unwrap();
        let tuned = config_from(&data).unwrap().unwrap();
        assert_eq!(tuned.keep_head_tokens, 600);
        assert_eq!(tuned.history_trim_at_tokens, 30_000);
        assert_eq!(tuned.tool_result_head_chars, 128);

        std::fs::write(&file, r#"{"model":"m","history_trim_at_tokens":9000}"#).unwrap();
        assert_eq!(
            config_from(&data).unwrap().unwrap().history_trim_at_tokens,
            9_000
        );
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn gateway_response_reuses_single_chunk_and_checks_cumulative_bytes() {
        let payload = br#"{"choices":[{"message":{"content":"mock answer"}}]}"#;
        let mut body = CompletionResponse::default();
        body.push(Bytes::from_static(payload)).unwrap();
        assert_eq!(body.as_slice().as_ptr(), payload.as_ptr());

        let remaining = MAX_COMPLETION_RESPONSE_BYTES - payload.len();
        body.push(Bytes::from(vec![b' '; remaining])).unwrap();
        assert_eq!(body.as_slice().len(), MAX_COMPLETION_RESPONSE_BYTES);
        assert_eq!(&body.as_slice()[..payload.len()], payload);
        assert_eq!(
            body.push(Bytes::from_static(b" ")),
            Err(ModelError::ResponseTooLarge)
        );
        assert_eq!(body.as_slice().len(), MAX_COMPLETION_RESPONSE_BYTES);
    }

    #[tokio::test]
    async fn gateway_preserves_wire_messages_size_limit_and_error_diagnostics() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://localhost:{}/v1/chat/completions",
            listener.local_addr().unwrap().port()
        );
        let (sent, mut observed) = tokio::sync::mpsc::unbounded_channel();
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move |body: axum::body::Bytes| {
                let sent = sent.clone();
                async move {
                    let parsed: Value = serde_json::from_slice(&body).unwrap();
                    if parsed["messages"][0]["content"] == "mock-error" {
                        return (
                            axum::http::StatusCode::SERVICE_UNAVAILABLE,
                            [("x-request-id", "mock-503")],
                            "mock unavailable",
                        )
                            .into_response();
                    }
                    sent.send(body).unwrap();
                    axum::Json(json!({"choices":[{"message":{"content":"mock answer"}}]}))
                        .into_response()
                }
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
        let content = "「订单」进度？\n请引用 \"status\"。";
        let messages = json!([{"role":"user","content":content}]);
        let short = request_completion(
            &config,
            [CompletionMessage {
                content,
                role: "user",
            }],
            false,
        )
        .await;
        let audited = chat_completion_with_http(&config, messages.clone()).await;
        let legacy_payload = json!({
            "model": config.model,
            "messages": messages,
            "stream": false,
            "temperature": 0,
            "chat_template_kwargs": {"enable_thinking": config.enable_thinking}
        });
        let mut empty_payload = legacy_payload.clone();
        empty_payload["messages"][0]["content"] = json!("");
        let room = MAX_COMPLETION_REQUEST_BYTES - serde_json::to_vec(&empty_payload).unwrap().len();
        let mut content = "x".repeat(room - 2);
        content.push('\\');
        let exact = chat_completion(
            &config,
            [CompletionMessage {
                content: content.as_str(),
                role: "user",
            }],
        )
        .await;
        content.push('x');
        let oversize = chat_completion(
            &config,
            [CompletionMessage {
                content: content.as_str(),
                role: "user",
            }],
        )
        .await;
        let failed =
            chat_completion_with_http(&config, json!([{"role":"user","content":"mock-error"}]))
                .await;
        server.abort();
        std::fs::remove_file(key).unwrap();
        let (short_answer, short_http) = short.unwrap();
        let (audited_answer, audited_http) = audited.unwrap();
        assert_eq!(short_answer, audited_answer);
        for _ in 0..2 {
            assert_eq!(
                observed.try_recv().unwrap().as_ref(),
                serde_json::to_vec(&legacy_payload).unwrap()
            );
        }
        assert_eq!(exact.unwrap(), "mock answer");
        assert_eq!(
            observed.try_recv().unwrap().len(),
            MAX_COMPLETION_REQUEST_BYTES
        );
        assert_eq!(oversize, Err(ModelError::InvalidResponse));
        assert!(observed.try_recv().is_err());
        assert!(short_http.dns_ips.is_empty());
        assert!(short_http.source_ip.is_none());
        assert!(audited_http.dns_ips.iter().any(|ip| ip == "127.0.0.1"));
        assert_eq!(audited_http.source_ip.as_deref(), Some("127.0.0.1"));
        let failure = failed.unwrap_err();
        assert_eq!(failure.error, ModelError::HttpStatus(503));
        assert_eq!(failure.http.status, Some(503));
        assert_eq!(failure.http.request_id.as_deref(), Some("mock-503"));
        assert_eq!(
            failure.http.failure_body.unwrap().preview,
            "mock unavailable"
        );
    }
}
