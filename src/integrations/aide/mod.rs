//! Native AIDE HTTP/WebSocket client. Credentials never leave the local client.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt, StreamExt};
use reqwest::header::{HeaderMap, HeaderValue};
use ring::{digest, hmac, rand::SecureRandom};
use rumi_core::protocol::now_ms;
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

pub(crate) mod channel;
mod read;
pub(crate) use read::collect;
pub(crate) mod task_session;
pub use task_session::AideSession;
mod upload;

pub(crate) const NO_USABLE_LOCAL_SENDING_LINK: &str =
    "original session has no usable local sending link; no session was created";
const SEND_ACCEPT_TIMEOUT: Duration = Duration::from_secs(10);
const SEND_ACK_CONFIRM_WINDOW: Duration = Duration::from_millis(1200);
/// 回答前回读提问时最多翻几页历史：待确认提问就在最新一页，翻多了只是白花往返。
const PENDING_QUESTION_PAGES: u32 = 3;
const HISTORY_PAGE_SIZE: u32 = 200;
/// 会话场景：与创建/查询工作空间与会话 payload 里的 `"scenario": "code"` 同源，
/// 浏览器链接也必须带，否则 AIDE 页面不认这个工作空间。
const SCENARIO: &str = "code";

/// 配置读不到时给界面的提示：链接退回落任务里的旧快照，不是当前的 url/workspace。
/// 只写这一句固定的原因，不把凭据或配置字段带到界面与日志里。
pub(crate) const CONFIG_UNREADABLE: &str = "aide 配置读不到，AIDE 链接用的是任务里的旧快照";

pub(crate) fn is_session_id(s: &str) -> bool {
    s.strip_prefix("SES_")
        .is_some_and(|digits| digits.len() >= 6 && digits.bytes().all(|byte| byte.is_ascii_digit()))
}

/// 任务外链里的 AIDE 会话号，两种形态都认：
/// 浏览器网址的 `sessionId=` 参数，以及旧卡上的命令 `rumi aide show <id>`。取不到返回 None。
pub(crate) fn session_id_of(open: &str) -> Option<String> {
    let open = open.trim();
    if let Some(rest) = open.strip_prefix("rumi aide show ") {
        return rest
            .split_whitespace()
            .next()
            .map(str::to_string)
            .filter(|id| !id.is_empty() && id != "--since");
    }
    let (_, query) = open.split_once('?')?;
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| *key == "sessionId")
        .map(|(_, value)| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// 任务外链实际要打开的网址：`kind=aide` 且链接里带会话号时按当前配置重算，
/// 配置读不到或取不到会话号就原样返回卡上登记的网址。
pub(crate) fn resolve_link(kind: &str, open: &str) -> String {
    if !kind.eq_ignore_ascii_case("aide") {
        return open.to_string();
    }
    let Some(session_id) = session_id_of(open) else {
        return open.to_string();
    };
    match Config::load() {
        Ok(config) => config.session_link(&session_id),
        Err(_) => open.to_string(),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Config(&'static str),
    Credentials(&'static str),
    InvalidRequest(&'static str),
    Rejected(String),
    Signing,
    Timeout,
    Transport,
    Http(u16),
    BusinessDetail {
        code: String,
        msg: String,
    },
    WorkspaceAccess {
        code: String,
        msg: String,
        workspace_code: String,
        tenant_code: String,
    },
    Response,
    WebSocket,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Config(reason) => write!(f, "AIDE configuration: {reason}"),
            Self::Credentials(reason) => write!(f, "AIDE credentials: {reason}"),
            Self::InvalidRequest(reason) => write!(f, "AIDE request: {reason}"),
            Self::Rejected(reason) => write!(f, "AIDE request: {reason}"),
            Self::Signing => f.write_str("AIDE signing failed"),
            Self::Timeout => f.write_str("AIDE request timed out"),
            Self::Transport => f.write_str("AIDE transport failed"),
            Self::Http(status) => write!(f, "AIDE HTTP {status}"),
            Self::BusinessDetail { code, msg } => {
                write!(f, "AIDE API business error: code={code}, msg={msg}")
            }
            Self::WorkspaceAccess {
                code,
                msg,
                workspace_code,
                tenant_code,
            } => write!(
                f,
                "AIDE workspace access error: code={code}, msg={msg}；凭据账号不属于该工作空间，需要更新 token（workspaceCode={workspace_code}, tenantCode={tenant_code}）"
            ),
            Self::Response => f.write_str("AIDE response has an invalid shape"),
            Self::WebSocket => f.write_str("AIDE WebSocket failed"),
        }
    }
}

impl std::error::Error for Error {}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub url: String,
    pub workspace: String,
    pub tenant: String,
    pub portfolio: String,
    #[serde(default, alias = "portfolioVersionCode")]
    pub portfolio_version: Option<String>,
    pub key_file: PathBuf,
}

impl Config {
    /// Loads the `aide` section of `~/.rumi/rumi.config.json` first, then `~/.rumi/aide.json`.
    /// Still independent of shared task/MCP configuration.
    pub fn load() -> Result<Self, Error> {
        let home = std::env::var_os("HOME").ok_or(Error::Config("HOME is not set"))?;
        Self::load_from_dir(&PathBuf::from(home).join(".rumi"))
    }

    pub(crate) fn load_from_dir(dir: &Path) -> Result<Self, Error> {
        if let Some(value) = crate::config::section(dir, "aide", "aide.json") {
            return Self::from_value(value, dir);
        }
        Self::from_file(&dir.join("aide.json"))
    }

    /// 合并文件里的 `aide` 节。相对 `key_file` 按数据目录展开，与读 `aide.json` 时一致；
    /// 字段级详情只进一次性提示，不进错误类型，避免把凭据带到日志里。
    fn from_value(value: Value, dir: &Path) -> Result<Self, Error> {
        let mut config: Self = serde_json::from_value(value).map_err(|error| {
            crate::config::warn_section_error("aide", &error.to_string());
            Error::Config("invalid aide section of rumi.config.json")
        })?;
        config.validate()?;
        if config.key_file.is_relative() {
            config.key_file = dir.join(&config.key_file);
        }
        Ok(config)
    }

    pub fn from_file(path: &Path) -> Result<Self, Error> {
        let bytes = std::fs::read(path).map_err(|_| Error::Config("cannot read aide.json"))?;
        let mut config: Self =
            serde_json::from_slice(&bytes).map_err(|_| Error::Config("invalid aide.json"))?;
        config.validate()?;
        if config.key_file.is_relative() {
            config.key_file = path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(&config.key_file);
        }
        Ok(config)
    }

    /// AIDE 浏览器跳转网址：`?…&code=<workspace>&scenario=code` 形态，会话号非空时补 `sessionId=`。
    ///
    /// 只在点击或渲染任务卡时算一下，不发请求、不预取会话列表；参数按 AIDE 页面自己给出的
    /// 链接顺序拼（tenant / portfolio / 语言 / 工作空间码 / 版本 / 场景 / 会话号）。
    /// `scenario` 恒定拼上，空会话模板也带，否则之后再补 `sessionId` 仍缺参数。
    pub fn session_link(&self, session_id: &str) -> String {
        let base = self.page_origin();
        let mut pairs = vec![
            format!("tenantCode={}", self.tenant),
            format!("portfolioCode={}", self.portfolio),
            "lang=zh-CN".to_string(),
            format!("code={}", self.workspace),
        ];
        if let Some(version) = self
            .portfolio_version
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            pairs.push(format!("portfolioVersionCode={version}"));
        }
        pairs.push(format!("scenario={SCENARIO}"));
        let session_id = session_id.trim();
        if !session_id.is_empty() {
            pairs.push(format!("sessionId={session_id}"));
        }
        format!("{base}/?{}", pairs.join("&"))
    }

    /// 浏览器看到的站点原点：配置里存的是 API 主机（`api.*`），页面在同域的 `aide.*` 上，
    /// 与 WebSocket 侧 `ws_origin_and_cookie` 的 pre/正式判断同一口径。
    fn page_origin(&self) -> String {
        let raw = self.url.trim().trim_end_matches('/');
        let Ok(url) = reqwest::Url::parse(raw) else {
            return raw.to_string();
        };
        let Some(host) = url.host_str() else {
            return raw.to_string();
        };
        let page_host = match host.strip_prefix("api.") {
            Some(rest) => format!("aide.{rest}"),
            None => host.to_string(),
        };
        match url.port() {
            Some(port) => format!("{}://{page_host}:{port}", url.scheme()),
            None => format!("{}://{page_host}", url.scheme()),
        }
    }

    fn validate(&self) -> Result<reqwest::Url, Error> {
        let url = reqwest::Url::parse(&self.url).map_err(|_| Error::Config("invalid URL"))?;
        let local = url
            .host_str()
            .and_then(|host| {
                host.trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .ok()
            })
            .is_some_and(|ip| ip.is_loopback());
        if url.host_str().is_none()
            || !(url.scheme() == "https" || (url.scheme() == "http" && local))
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || url.path() != "/"
        {
            return Err(Error::Config(
                "URL must be an HTTPS origin (HTTP only on loopback)",
            ));
        }
        if [&self.workspace, &self.tenant, &self.portfolio]
            .iter()
            .any(|value| value.trim().is_empty())
            || self.key_file.as_os_str().is_empty()
        {
            return Err(Error::Config(
                "workspace, tenant, portfolio and key_file are required",
            ));
        }
        Ok(url)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Credentials {
    token: String,
    app_key: String,
}

pub struct Client {
    config: Config,
    http: reqwest::Client,
    token: HeaderValue,
    signing_key: hmac::Key,
}

#[derive(Debug, Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    pub session_id: String,
    pub title: Option<String>,
    pub status: Option<String>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

#[derive(Debug, Deserialize, serde::Serialize)]
pub struct SessionPage {
    pub sessions: Vec<Session>,
    pub total: u64,
}

#[derive(Debug, Deserialize)]
pub struct HistoryPage {
    /// Preserve upstream content (including nested chat events) without MCP summarization.
    pub messages: Vec<Value>,
    pub total: u64,
}

#[derive(Debug, Deserialize, serde::Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum PromptAttachment {
    File { path: String, name: Option<String> },
    Image { url: String, name: Option<String> },
}

impl PromptAttachment {
    fn message_item(&self) -> Result<Value, Error> {
        fn valid(value: &str) -> bool {
            !value.trim().is_empty() && !value.chars().any(char::is_control)
        }

        match self {
            Self::File { path, name } => {
                let path = path.trim();
                let Some(basename) = path.rsplit('/').next().filter(|name| valid(name)) else {
                    return Err(Error::InvalidRequest(
                        "file attachment needs an AIDE file path",
                    ));
                };
                if !valid(path) || path.contains("://") {
                    return Err(Error::InvalidRequest(
                        "file attachment needs an AIDE file path",
                    ));
                }
                let name = name.as_deref().map(str::trim).unwrap_or(basename);
                if !valid(name) {
                    return Err(Error::InvalidRequest("invalid attachment name"));
                }
                let mut payload = json!({
                    "id": random_uuid_v4()?, "sub_type": "file", "name": name, "path": path
                });
                if let Some((_, ext)) = basename.rsplit_once('.') {
                    if !ext.is_empty() {
                        payload["ext"] = json!(ext);
                    }
                }
                Ok(json!({"type":"asset", "displayText":name, "payload":payload}))
            }
            Self::Image { url, name } => {
                let url = url.trim();
                let parsed = reqwest::Url::parse(url)
                    .ok()
                    .filter(|url| {
                        url.scheme() == "https"
                            && url.host_str().is_some()
                            && url.username().is_empty()
                            && url.password().is_none()
                    })
                    .filter(|_| valid(url))
                    .ok_or(Error::InvalidRequest("image attachment needs an HTTPS URL"))?;
                let basename = parsed
                    .path()
                    .rsplit('/')
                    .next()
                    .filter(|name| !name.is_empty())
                    .unwrap_or("image");
                let name = name.as_deref().map(str::trim).unwrap_or(basename);
                if !valid(name) {
                    return Err(Error::InvalidRequest("invalid attachment name"));
                }
                Ok(json!({"type":"image", "displayText":name, "payload":{"url":url}}))
            }
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreatedSession {
    #[serde(alias = "session_id")]
    pub session_id: String,
    #[serde(
        default,
        alias = "wsMagicLink",
        alias = "magic_link",
        alias = "ws_magic_link",
        alias = "open",
        alias = "wsUrl",
        alias = "ws_url"
    )]
    pub magic_link: Option<String>,
}

impl Client {
    pub fn configured() -> Result<Self, Error> {
        Self::new(Config::load()?, Duration::from_secs(30))
    }

    pub fn new(config: Config, timeout: Duration) -> Result<Self, Error> {
        config.validate()?;
        if timeout.is_zero() {
            return Err(Error::Config("timeout must be positive"));
        }
        let bytes = std::fs::read(&config.key_file)
            .map_err(|_| Error::Credentials("cannot read key_file"))?;
        let credentials: Credentials = serde_json::from_slice(&bytes)
            .map_err(|_| Error::Credentials("key_file must contain token and app_key"))?;
        if credentials.token.trim().is_empty() || credentials.app_key.trim().is_empty() {
            return Err(Error::Credentials("token and app_key must not be empty"));
        }
        let mut token = HeaderValue::from_str(&credentials.token)
            .map_err(|_| Error::Credentials("invalid token"))?;
        token.set_sensitive(true);
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| Error::Transport)?;
        Ok(Self {
            config,
            http,
            token,
            signing_key: hmac::Key::new(hmac::HMAC_SHA256, credentials.app_key.as_bytes()),
        })
    }

    pub async fn list_workspace_sessions(
        &self,
        page: u32,
        size: u32,
        session_ids: Option<&[String]>,
    ) -> Result<SessionPage, Error> {
        validate_page(page, size, 100)?;
        let mut request = json!({
            "workspaceCode": self.config.workspace, "page": page, "size": size
        });
        if let Some(ids) = session_ids {
            request["sessionIds"] = json!(ids);
        }
        let mut page: SessionPage = self
            .post(
                "listWorkspaceSessions",
                json!({
                    "request": request,
                    "context": {
                        "workspaceCode": self.config.workspace, "tenantCode": self.config.tenant
                    }
                }),
            )
            .await?;
        sort_sessions_by_last_active_desc(&mut page.sessions);
        Ok(page)
    }

    pub async fn get_chat_message_history(
        &self,
        session_id: &str,
        page: u32,
        size: u32,
    ) -> Result<HistoryPage, Error> {
        validate_page(page, size, 200)?;
        if session_id.trim().is_empty() {
            return Err(Error::InvalidRequest("session_id must not be empty"));
        }
        self.post(
            "getChatMessageHistory",
            json!({
                "request": {"sessionId": session_id, "page": page, "size": size},
                "context": {"tenantCode": self.config.tenant, "sessionId": session_id}
            }),
        )
        .await
    }

    pub async fn create_session(&self, title: &str) -> Result<CreatedSession, Error> {
        if title.trim().is_empty() {
            return Err(Error::InvalidRequest("title must not be empty"));
        }
        let portfolio_version = self.resolve_portfolio_version_for_create().await?;
        let envelope = self
            .post_envelope(
                "createSession",
                json!({
                    "request": {
                        "workspaceCode": self.config.workspace,
                        "scenario": "code",
                        "portfolioVersionCode": portfolio_version,
                        "title": title
                    },
                    "context": {"tenantCode": self.config.tenant}
                }),
            )
            .await?;
        let data = envelope.get("data").cloned().unwrap_or(Value::Null);
        let mut session = match parse_created_session(data) {
            Ok(session) => session,
            Err(Error::InvalidRequest("missing session_id in create response"))
            | Err(Error::Response) => parse_created_session(envelope.clone())?,
            Err(error) => return Err(error),
        };
        if session.magic_link.is_none() {
            if let Ok(parsed) = parse_created_session(envelope.clone()) {
                if parsed.magic_link.is_some() {
                    session.magic_link = parsed.magic_link;
                }
            }
        }
        self.remember_transport(&session.session_id, session.magic_link.as_deref())?;
        Ok(session)
    }

    async fn resolve_portfolio_version_for_create(&self) -> Result<String, Error> {
        if let Some(value) = self
            .config
            .portfolio_version
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return Ok(value.to_owned());
        }
        let page = self.list_workspace_sessions(1, 100, None).await?;
        pick_portfolio_version_from_sessions(&page.sessions).ok_or(Error::InvalidRequest(
            "cannot resolve portfolioVersionCode from config or session list",
        ))
    }

    fn transport_path(&self, session_id: &str) -> PathBuf {
        let identity = format!(
            "{}\n{}\n{session_id}",
            self.config.url, self.config.workspace
        );
        let hash = digest::digest(&digest::SHA256, identity.as_bytes());
        let name: String = hash
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        self.config
            .key_file
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("aide-transports")
            .join(name)
    }

    fn remember_transport(&self, session_id: &str, magic_link: Option<&str>) -> Result<(), Error> {
        use std::io::Write;
        if let Some(link) = magic_link {
            parse_magic_link(link)?;
        }
        let path = self.transport_path(session_id);
        std::fs::create_dir_all(
            path.parent()
                .ok_or(Error::Config("missing transport directory"))?,
        )
        .map_err(|_| Error::Config("cannot create private transport directory"))?;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let body = json!({
            "session_id": session_id,
            "workspace_code": self.config.workspace,
            "magic_link": magic_link
        })
        .to_string();
        options
            .open(&path)
            .and_then(|mut file| file.write_all(body.as_bytes()))
            .map_err(|_| Error::Config("cannot save private session transport"))
    }

    pub(crate) async fn continue_session(
        &self,
        session_id: &str,
        open: &str,
        text: &str,
    ) -> Result<String, Error> {
        let magic_link = if open.starts_with("ws://") || open.starts_with("wss://") {
            parse_magic_link(open)?;
            Some(open.to_string())
        } else {
            self.read_transport_magic_link(session_id)?
        };
        let before = self.get_aide_session(session_id, 0).await?;
        if before["effective_state"] != "IDLE" || before["history_pending"] != false {
            return Err(Error::InvalidRequest(
                "original session is not ready; prompt was not sent",
            ));
        }
        let since = before["last_seq"].as_u64().ok_or(Error::Response)?;
        if let Some(link) = magic_link {
            self.send_prompt_with_magic_link(&link, text, &[]).await?;
        } else {
            self.send_prompt(session_id, text, &[]).await?;
        }
        // One user-requested turn, not an automatic continuation loop.
        let read_result = async {
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                let reply = self.get_aide_session(session_id, since).await?;
                let state = reply["effective_state"].as_str().ok_or(Error::Response)?;
                if matches!(state, "ERROR" | "STOPPED" | "LIMIT_REACHED")
                    || state.starts_with("AWAITING_")
                {
                    return Err(Error::Rejected(format!(
                        "session ended in state {state}"
                    )));
                }
                let fresh_message = reply["events"]
                    .as_array()
                    .ok_or(Error::Response)?
                    .iter()
                    .any(|event| event["type"] == "ai_message");
                if state == "IDLE" && reply["history_pending"] == false && fresh_message {
                    return reply["last_ai_message"]
                        .as_str()
                        .filter(|text| !text.trim().is_empty())
                        .map(str::to_owned)
                        .ok_or(Error::Response);
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(86_400), read_result)
            .await
            .map_err(|_| Error::Timeout)?
    }

    pub(crate) async fn send_prompt(
        &self,
        session_id: &str,
        text: &str,
        attachments: &[PromptAttachment],
    ) -> Result<(), Error> {
        if session_id.trim().is_empty() {
            return Err(Error::InvalidRequest("session_id must not be empty"));
        }
        self.send_event(
            SendTarget::Session,
            "chat:prompt",
            build_prompt_payload(session_id, text, attachments, &random_uuid_v4()?)?,
        )
        .await
    }

    pub(crate) async fn send_prompt_with_magic_link(
        &self,
        magic_link: &str,
        text: &str,
        attachments: &[PromptAttachment],
    ) -> Result<(), Error> {
        let url = parse_magic_link(magic_link)?;
        let session_id = session_id_from_magic_link(&url).unwrap_or_default();
        self.send_event(
            SendTarget::MagicLink(url),
            "chat:prompt",
            build_prompt_payload(&session_id, text, attachments, &random_uuid_v4()?)?,
        )
        .await
    }

    pub async fn send_answer(&self, session_id: &str, text: &str) -> Result<(), Error> {
        if session_id.trim().is_empty() {
            return Err(Error::InvalidRequest("session_id must not be empty"));
        }
        if text.trim().is_empty() {
            return Err(Error::InvalidRequest("text must not be empty"));
        }
        let answers = self.pending_answer_items(session_id, text).await?;
        self.send_event(
            SendTarget::Session,
            "chat:answer",
            build_answer_payload(session_id, &answers, &random_uuid_v4()?),
        )
        .await
    }

    pub async fn send_answer_with_magic_link(
        &self,
        magic_link: &str,
        text: &str,
    ) -> Result<(), Error> {
        if text.trim().is_empty() {
            return Err(Error::InvalidRequest("text must not be empty"));
        }
        let url = parse_magic_link(magic_link)?;
        let session_id = session_id_from_magic_link(&url).unwrap_or_default();
        // 拿不到 session_id 就无法回读提问，只能按旧格式发出，由服务端兜底。
        let answers = if session_id.trim().is_empty() {
            vec![unmatched_answer_item("", text.trim())]
        } else {
            self.pending_answer_items(&session_id, text).await?
        };
        self.send_event(
            SendTarget::MagicLink(url),
            "chat:answer",
            build_answer_payload(&session_id, &answers, &random_uuid_v4()?),
        )
        .await
    }

    /// 服务端只认 `message_content[].question_id == ai_question.questions[].id`；
    /// question_id 为空时服务端仍回「受理」，但会把回答静默丢弃，所以发之前先回读提问。
    async fn pending_answer_items(
        &self,
        session_id: &str,
        text: &str,
    ) -> Result<Vec<Value>, Error> {
        let sessions = self
            .list_workspace_sessions(1, 100, Some(&[session_id.to_owned()]))
            .await?;
        let state = sessions
            .sessions
            .iter()
            .find(|session| session.session_id == session_id)
            .and_then(|session| session.status.clone())
            .unwrap_or_default();
        if let Some(question) = self.latest_pending_question(session_id, &state).await? {
            return answer_items(&question, text);
        }
        if matches!(state.as_str(), "AWAITING_DECISION" | "AWAITING_APPROVE") {
            return Err(Error::Rejected(format!(
                "会话在 {state}，服务端没有选项提问；改用 send 发一条文字决定，answer 只用于选项提问"
            )));
        }
        Err(Error::Rejected(format!(
            "会话当前状态是 {state}，没有待回答的选项提问；先 get 确认状态，别重复 answer"
        )))
    }

    /// 最新一条仍然悬着的 ai_question：已被回答、或提问后已经有新正文的，都不算悬着。
    async fn latest_pending_question(
        &self,
        session_id: &str,
        state: &str,
    ) -> Result<Option<Value>, Error> {
        if !state.starts_with("AWAITING_") {
            return Ok(None);
        }
        let mut latest: Option<Value> = None;
        for page in 1..=PENDING_QUESTION_PAGES {
            let history = self
                .get_chat_message_history(session_id, page, HISTORY_PAGE_SIZE)
                .await?;
            let empty = history.messages.is_empty();
            let mut events = Vec::new();
            for message in &history.messages {
                collect(message, &mut events)?;
            }
            if let Some(question) = newest_pending_question(&events)
                .filter(|question| question_is_newer(question, latest.as_ref()))
            {
                latest = Some(question.clone());
            }
            if latest.is_some() || empty || u64::from(page * HISTORY_PAGE_SIZE) >= history.total {
                break;
            }
        }
        Ok(latest)
    }

    pub async fn interrupt(&self, session_id: &str) -> Result<(), Error> {
        if session_id.trim().is_empty() {
            return Err(Error::InvalidRequest("session_id must not be empty"));
        }
        self.send_event(
            SendTarget::Session,
            "chat:interrupt",
            build_interrupt_payload(session_id, &random_uuid_v4()?),
        )
        .await
    }

    pub async fn interrupt_with_magic_link(&self, magic_link: &str) -> Result<(), Error> {
        let url = parse_magic_link(magic_link)?;
        let session_id = session_id_from_magic_link(&url).unwrap_or_default();
        self.send_event(
            SendTarget::MagicLink(url),
            "chat:interrupt",
            build_interrupt_payload(&session_id, &random_uuid_v4()?),
        )
        .await
    }

    async fn send_event(
        &self,
        target: SendTarget,
        kind: &str,
        payload: Value,
    ) -> Result<(), Error> {
        let url = match target {
            SendTarget::Session => self.workspace_magic_link_url()?,
            SendTarget::MagicLink(url) => url,
        };
        let request_id = random_uuid_v4()?;
        let session_id = payload["session_id"]
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let frame = json!({
            "kind": "request",
            "id": request_id.clone(),
            "payload": {
                "type": kind,
                "payload": payload
            }
        });
        websocket_send_text(
            self,
            &url,
            &frame.to_string(),
            &request_id,
            session_id.as_deref(),
            kind,
        )
        .await?;
        Ok(())
    }

    async fn post<T: DeserializeOwned>(&self, method: &str, body: Value) -> Result<T, Error> {
        let envelope = self.post_envelope(method, body).await?;
        serde_json::from_value(envelope["data"].clone()).map_err(|_| Error::Response)
    }

    async fn post_envelope(&self, method: &str, body: Value) -> Result<Value, Error> {
        let body = body.to_string();
        let response = self
            .http
            .post(format!(
                "{}/v3/max/orca/public/session/{method}",
                self.config.url.trim_end_matches('/')
            ))
            .headers(self.signed_headers(&body)?)
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await
            .map_err(transport_error)?;
        self.read_envelope(response).await
    }

    fn signed_headers(&self, body: &str) -> Result<HeaderMap, Error> {
        let (timestamp, nonce, signature) = self.sign_request_values(body)?;
        let mut headers = HeaderMap::new();
        headers.insert("x-token", self.token.clone());
        let mut sign = HeaderValue::from_str(&signature).map_err(|_| Error::Signing)?;
        sign.set_sensitive(true);
        headers.insert("x-sign", sign);
        for (name, value) in [
            ("x-timestamp", timestamp.as_str()),
            ("x-nonce", nonce.as_str()),
            ("x-client-name", "sunmi.fe.phoenix"),
            ("x-client-version", "0.0.1"),
            ("x-language", "zh-CN"),
            ("x-timezone", "Asia/Shanghai"),
        ] {
            headers.insert(
                name,
                HeaderValue::from_str(value).map_err(|_| Error::Signing)?,
            );
        }
        Ok(headers)
    }

    async fn read_envelope(&self, response: reqwest::Response) -> Result<Value, Error> {
        if !response.status().is_success() {
            return Err(Error::Http(response.status().as_u16()));
        }
        let bytes = response.bytes().await.map_err(transport_error)?;
        let envelope: Value = serde_json::from_slice(&bytes).map_err(|_| Error::Response)?;
        if let Some(error) = business_error_from_envelope(&envelope, &self.config) {
            return Err(error);
        }
        Ok(envelope)
    }

    fn sign_request_values(&self, body: &str) -> Result<(String, String, String), Error> {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| Error::Signing)?
            .as_secs()
            .to_string();
        let mut random = [0; 8];
        ring::rand::SystemRandom::new()
            .fill(&mut random)
            .map_err(|_| Error::Signing)?;
        let nonce = (u64::from_ne_bytes(random) % 1_000_000).to_string();
        let mut signing = hmac::Context::with_key(&self.signing_key);
        for bytes in [
            body.as_bytes(),
            self.token.as_bytes(),
            timestamp.as_bytes(),
            nonce.as_bytes(),
        ] {
            signing.update(bytes);
        }
        let signature = signing.sign();
        let signature: String = signature
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Ok((timestamp, nonce, signature))
    }

    fn workspace_magic_link_url(&self) -> Result<reqwest::Url, Error> {
        let mut url = self.config.validate()?;
        let ws_scheme = if url.scheme() == "http" { "ws" } else { "wss" };
        url.set_scheme(ws_scheme)
            .map_err(|_| Error::InvalidRequest("invalid workspace websocket URL"))?;
        url.set_query(None);
        url.set_fragment(None);
        {
            let mut segments = url
                .path_segments_mut()
                .map_err(|_| Error::InvalidRequest("invalid workspace websocket URL"))?;
            segments.clear();
            segments.push("v3");
            segments.push("max");
            segments.push("magic-link");
            segments.push("ws");
            segments.push("workspaces");
            segments.push(&self.config.workspace);
        }
        Ok(url)
    }

    fn read_transport_magic_link(&self, session_id: &str) -> Result<Option<String>, Error> {
        let content = std::fs::read_to_string(self.transport_path(session_id)).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                Error::InvalidRequest(NO_USABLE_LOCAL_SENDING_LINK)
            } else {
                Error::Config("cannot read private session transport")
            }
        })?;
        if content.trim_start().starts_with('{') {
            let value: Value = serde_json::from_str(&content)
                .map_err(|_| Error::Config("invalid transport record"))?;
            Ok(value
                .get("magic_link")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned))
        } else {
            Ok(Some(content.trim().to_owned()))
        }
    }

    fn ws_origin_and_cookie(&self) -> Result<(&'static str, &'static str), Error> {
        let host = self
            .config
            .validate()?
            .host_str()
            .unwrap_or_default()
            .to_owned();
        if host.contains(".pre.") {
            Ok(("https://aide.pre.maxiot.com", "X_TOKEN_MAXIOT_PRE"))
        } else {
            Ok(("https://aide.maxiot.com", "X_TOKEN_MAXIOT"))
        }
    }
}

fn parse_magic_link(value: &str) -> Result<reqwest::Url, Error> {
    let url =
        reqwest::Url::parse(value).map_err(|_| Error::InvalidRequest("invalid magic_link"))?;
    if !matches!(url.scheme(), "ws" | "wss")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(Error::InvalidRequest(
            "magic_link must be a ws/wss URL without credentials",
        ));
    }
    Ok(url)
}

fn pick_portfolio_version_from_sessions(sessions: &[Session]) -> Option<String> {
    pick_portfolio_version(sessions, true).or_else(|| pick_portfolio_version(sessions, false))
}

fn pick_portfolio_version(sessions: &[Session], code_only: bool) -> Option<String> {
    let mut best: Option<(u64, String)> = None;
    for session in sessions {
        let scenario = session
            .extra
            .get("scenario")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default();
        if code_only && scenario != "code" {
            continue;
        }
        let pvc = session
            .extra
            .get("portfolioVersionCode")
            .or_else(|| session.extra.get("portfolio_version_code"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let Some(pvc) = pvc else {
            continue;
        };
        let activity = session
            .extra
            .get("lastActiveAt")
            .and_then(parse_timestamp)
            .or_else(|| session.extra.get("createdAt").and_then(parse_timestamp))
            .unwrap_or(0);
        if best
            .as_ref()
            .is_none_or(|(best_activity, _)| activity > *best_activity)
        {
            best = Some((activity, pvc));
        }
    }
    best.map(|(_, pvc)| pvc)
}

fn parse_timestamp(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_i64().and_then(|v| (v >= 0).then_some(v as u64)))
        .or_else(|| value.as_str().and_then(|v| v.trim().parse::<u64>().ok()))
}

fn sort_sessions_by_last_active_desc(sessions: &mut [Session]) {
    sessions.sort_by(|left, right| {
        let left_ts = left.extra.get("lastActiveAt").and_then(parse_timestamp);
        let right_ts = right.extra.get("lastActiveAt").and_then(parse_timestamp);
        match (left_ts, right_ts) {
            (Some(left), Some(right)) => right.cmp(&left),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        }
    });
}

fn parse_created_session(data: Value) -> Result<CreatedSession, Error> {
    for candidate in collect_session_candidates(&data) {
        let Ok(mut session) = serde_json::from_value::<CreatedSession>(candidate.clone()) else {
            continue;
        };
        if session.session_id.trim().is_empty() {
            return Err(Error::InvalidRequest(
                "missing session_id in create response",
            ));
        }
        if session
            .magic_link
            .as_deref()
            .is_some_and(|link| link.trim().is_empty())
        {
            session.magic_link = None;
        }
        if session.magic_link.is_none() {
            session.magic_link = find_first_non_empty_string(
                &data,
                &[
                    "magicLink",
                    "wsMagicLink",
                    "magic_link",
                    "ws_magic_link",
                    "open",
                    "wsUrl",
                    "ws_url",
                ],
            );
        }
        if session.magic_link.is_none() {
            session.magic_link = find_first_ws_url_string(&data);
        }
        if let Some(link) = session.magic_link.as_deref() {
            parse_magic_link(link)?;
        }
        return Ok(session);
    }

    let session_id = find_first_non_empty_string(&data, &["sessionId", "session_id"]);
    let magic_link = find_first_non_empty_string(
        &data,
        &[
            "magicLink",
            "wsMagicLink",
            "magic_link",
            "ws_magic_link",
            "open",
            "wsUrl",
            "ws_url",
        ],
    )
    .or_else(|| find_first_ws_url_string(&data));
    if let Some(session_id) = session_id {
        if let Some(link) = magic_link.as_deref() {
            parse_magic_link(link)?;
        }
        return Ok(CreatedSession {
            session_id,
            magic_link,
        });
    }
    if contains_any_key(&data, &["sessionId", "session_id"]) || magic_link.is_some() {
        return Err(Error::InvalidRequest(
            "missing session_id in create response",
        ));
    }
    Err(Error::Response)
}

fn collect_session_candidates(value: &Value) -> Vec<Value> {
    let mut candidates = Vec::new();
    candidates.push(value.clone());
    if let Some(map) = value.as_object() {
        for key in ["session", "result", "payload", "message", "response"] {
            if let Some(nested) = map.get(key) {
                candidates.push(nested.clone());
            }
        }
        for key in ["result", "payload", "response"] {
            if let Some(inner) = map.get(key).and_then(Value::as_object) {
                if let Some(session) = inner.get("session") {
                    candidates.push(session.clone());
                }
            }
        }
    }
    candidates
}

fn contains_any_key(value: &Value, keys: &[&str]) -> bool {
    match value {
        Value::Object(map) => {
            map.keys().any(|key| keys.contains(&key.as_str()))
                || map.values().any(|nested| contains_any_key(nested, keys))
        }
        Value::Array(items) => items.iter().any(|nested| contains_any_key(nested, keys)),
        _ => false,
    }
}

fn find_first_non_empty_string(value: &Value, keys: &[&str]) -> Option<String> {
    match value {
        Value::Object(map) => {
            for key in keys {
                if let Some(text) = map.get(*key).and_then(Value::as_str) {
                    let text = text.trim();
                    if !text.is_empty() {
                        return Some(text.to_string());
                    }
                }
            }
            map.values()
                .find_map(|nested| find_first_non_empty_string(nested, keys))
        }
        Value::Array(items) => items
            .iter()
            .find_map(|nested| find_first_non_empty_string(nested, keys)),
        _ => None,
    }
}

/// 网关字段形状未知时兜底：在响应里任意位置找第一个合法的 ws/wss 链接。
/// 只在已知字段全部缺失时使用；校验口径与 `parse_magic_link` 一致。
fn find_first_ws_url_string(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => {
            let text = text.trim();
            if text.is_empty() {
                return None;
            }
            let parsed = reqwest::Url::parse(text).ok()?;
            if matches!(parsed.scheme(), "ws" | "wss")
                && parsed.host_str().is_some()
                && parsed.username().is_empty()
                && parsed.password().is_none()
                && parsed.fragment().is_none()
            {
                Some(text.to_string())
            } else {
                None
            }
        }
        Value::Object(map) => map.values().find_map(find_first_ws_url_string),
        Value::Array(items) => items.iter().find_map(find_first_ws_url_string),
        _ => None,
    }
}

enum SendTarget {
    Session,
    MagicLink(reqwest::Url),
}

fn build_prompt_payload(
    session_id: &str,
    text: &str,
    attachments: &[PromptAttachment],
    prompt_id: &str,
) -> Result<Value, Error> {
    let mut content = Vec::new();
    if !text.trim().is_empty() {
        content.push(json!({"type":"text","displayText":text}));
    }
    for attachment in attachments {
        content.push(attachment.message_item()?);
    }
    if content.is_empty() {
        return Err(Error::InvalidRequest("send needs text or attachments"));
    }
    Ok(json!({
        "type": "user_message",
        "mode": "agent",
        "session_id": session_id,
        "timestamp": now_ms(),
        "work_dir": "",
        "prompt_id": prompt_id,
        "lang": "zh-CN",
        "scenario": "code",
        "message_content": content
    }))
}

fn build_answer_payload(session_id: &str, answers: &[Value], prompt_id: &str) -> Value {
    json!({
        "type": "user_message",
        "mode": "agent",
        "session_id": session_id,
        "timestamp": now_ms(),
        "work_dir": "",
        "prompt_id": prompt_id,
        "lang": "zh-CN",
        "scenario": "code",
        "message_content": answers,
    })
}

fn unmatched_answer_item(question_id: &str, text: &str) -> Value {
    json!({"type":"ai_question","question_id": question_id,"answer": text})
}

/// 提问之后已经又跑过一轮（正文/工具/思考），或服务端已记下答案的，都不算悬着的提问。
fn newest_pending_question(events: &[Value]) -> Option<&Value> {
    let question = events
        .iter()
        .filter(|event| event["type"] == "ai_question")
        .max_by_key(|event| event_timestamp(event))?;
    if question["answers"]
        .as_array()
        .is_some_and(|a| !a.is_empty())
    {
        return None;
    }
    let asked_at = event_timestamp(question)?;
    let advanced = events.iter().any(|event| {
        matches!(
            event["type"].as_str(),
            Some("ai_message" | "tool_use" | "tool_result")
        ) && event_timestamp(event).is_some_and(|timestamp| timestamp > asked_at)
    });
    (!advanced).then_some(question)
}

fn question_is_newer(question: &Value, latest: Option<&Value>) -> bool {
    let asked_at = event_timestamp(question).unwrap_or(0);
    asked_at >= latest.and_then(event_timestamp).unwrap_or(0)
}

fn event_timestamp(event: &Value) -> Option<u64> {
    event["timestamp"].as_u64().or_else(|| event["ts"].as_u64())
}

fn answer_items(question: &Value, text: &str) -> Result<Vec<Value>, Error> {
    let text = text.trim();
    let questions = question["questions"].as_array().ok_or(Error::Response)?;
    if questions.is_empty() {
        return Err(Error::Response);
    }
    if questions.len() == 1 {
        return Ok(vec![answer_item(&questions[0], text)?]);
    }
    let items: Vec<Value> = questions
        .iter()
        .filter_map(|question| answer_item(question, text).ok())
        .collect();
    if items.is_empty() {
        let hints: Vec<String> = questions.iter().map(option_hints).collect();
        return Err(Error::Rejected(format!(
            "服务端同时有 {} 个提问，回答要和其中一个的选项原文一致：{}",
            questions.len(),
            hints.join(" | ")
        )));
    }
    Ok(items)
}

fn answer_item(question: &Value, text: &str) -> Result<Value, Error> {
    let question_id = question["id"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_owned();
    if question_id.is_empty() {
        return Err(Error::Response);
    }
    let answer = match option_values(question, text) {
        Some(answer) => answer,
        None if allows_custom_answer(question) => text.to_owned(),
        None => {
            return Err(Error::Rejected(format!(
                "回答与选项不匹配，请按原文作答：{}",
                option_hints(question)
            )))
        }
    };
    Ok(json!({"type":"ai_question","question_id": question_id,"answer": answer}))
}

/// 浏览器点选项时发的是选项的 `value`（不是 `label`）；多选用 "; " 拼接。
fn option_values(question: &Value, text: &str) -> Option<String> {
    let options = question["options"].as_array()?;
    let matched = |candidate: &str| -> Option<String> {
        options.iter().find_map(|option| {
            let value = option["value"].as_str().unwrap_or_default();
            let label = option["label"].as_str().unwrap_or_default();
            (candidate == value || candidate == label).then(|| value.to_owned())
        })
    };
    if let Some(value) = matched(text) {
        return Some(value);
    }
    if question["type"] != "multiple" {
        return None;
    }
    let parts: Vec<&str> = text
        .split(';')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    if parts.len() < 2 {
        return None;
    }
    parts
        .iter()
        .map(|part| matched(part))
        .collect::<Option<Vec<String>>>()
        .map(|values| values.join("; "))
}

fn allows_custom_answer(question: &Value) -> bool {
    question["allow_custom"] == true
        || question["custom_option"]
            .as_object()
            .is_some_and(|option| !option.is_empty())
}

fn option_hints(question: &Value) -> String {
    let hints: Vec<String> = question["options"]
        .as_array()
        .map(|options| {
            options
                .iter()
                .filter_map(|option| {
                    option["value"]
                        .as_str()
                        .filter(|value| !value.is_empty())
                        .or_else(|| option["label"].as_str())
                })
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if hints.is_empty() {
        "（无选项，可直接写文字）".to_owned()
    } else {
        hints.join(" / ")
    }
}

fn build_interrupt_payload(session_id: &str, prompt_id: &str) -> Value {
    json!({
        "type": "user_message",
        "mode": "agent",
        "session_id": session_id,
        "timestamp": now_ms(),
        "work_dir": "",
        "prompt_id": prompt_id,
        "lang": "zh-CN",
        "scenario": "code",
        "message_content": {}
    })
}

fn session_id_from_magic_link(url: &reqwest::Url) -> Option<String> {
    url.query_pairs()
        .find_map(|(key, value)| (key == "session_id").then(|| value.to_string()))
        .filter(|value| !value.trim().is_empty())
}

fn random_uuid_v4() -> Result<String, Error> {
    let mut bytes = [0u8; 16];
    ring::rand::SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| Error::Signing)?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],bytes[1],bytes[2],bytes[3],bytes[4],bytes[5],bytes[6],bytes[7],bytes[8],bytes[9],bytes[10],bytes[11],bytes[12],bytes[13],bytes[14],bytes[15]
    ))
}

async fn websocket_send_text(
    client: &Client,
    url: &reqwest::Url,
    text: &str,
    request_id: &str,
    session_id: Option<&str>,
    request_kind: &str,
) -> Result<(), Error> {
    let (mut ws, _) = if url.scheme() == "wss" {
        crate::init_rustls_crypto_provider();
        let (timestamp, nonce, signature) = client.sign_request_values("{}")?;
        let token = client.token.to_str().map_err(|_| Error::Signing)?;
        let (origin, cookie_name) = client.ws_origin_and_cookie()?;
        let mut request = url
            .as_str()
            .into_client_request()
            .map_err(|_| Error::WebSocket)?;
        let headers = request.headers_mut();
        headers.insert("x-token", token.parse().map_err(|_| Error::Signing)?);
        headers.insert("x-sign", signature.parse().map_err(|_| Error::Signing)?);
        headers.insert(
            "x-timestamp",
            timestamp.parse().map_err(|_| Error::Signing)?,
        );
        headers.insert("x-nonce", nonce.parse().map_err(|_| Error::Signing)?);
        headers.insert(
            "x-client-name",
            HeaderValue::from_static("sunmi.fe.phoenix"),
        );
        headers.insert("x-client-version", HeaderValue::from_static("0.0.1"));
        headers.insert("x-language", HeaderValue::from_static("zh-CN"));
        headers.insert("x-timezone", HeaderValue::from_static("Asia/Shanghai"));
        headers.insert("origin", origin.parse().map_err(|_| Error::Signing)?);
        headers.insert(
            "referer",
            format!("{origin}/").parse().map_err(|_| Error::Signing)?,
        );
        headers.insert(
            "cookie",
            format!("{cookie_name}={token}")
                .parse()
                .map_err(|_| Error::Signing)?,
        );
        tokio_tungstenite::connect_async(request)
            .await
            .map_err(|_| Error::WebSocket)?
    } else {
        tokio_tungstenite::connect_async(url.as_str())
            .await
            .map_err(|_| Error::WebSocket)?
    };
    ws.send(Message::Text(text.to_owned().into()))
        .await
        .map_err(|_| Error::WebSocket)?;

    let start = Instant::now();
    let mut acked = false;
    let mut acked_at: Option<Instant> = None;
    let accepted = loop {
        let timeout = if let Some(at) = acked_at {
            let waited = at.elapsed();
            if waited >= SEND_ACK_CONFIRM_WINDOW {
                break true;
            }
            SEND_ACK_CONFIRM_WINDOW - waited
        } else {
            let waited = start.elapsed();
            if waited >= SEND_ACCEPT_TIMEOUT {
                break false;
            }
            SEND_ACCEPT_TIMEOUT - waited
        };
        let next = tokio::time::timeout(timeout, ws.next()).await;
        let Some(message) = (match next {
            Ok(message) => message,
            Err(_) => {
                if acked {
                    break true;
                }
                break false;
            }
        }) else {
            break acked;
        };
        match message {
            Ok(Message::Text(reply)) => {
                let value: Value = serde_json::from_str(&reply).map_err(|_| Error::Response)?;
                if let Some(result) = classify_response_ack(&value, request_id) {
                    result?;
                    if !acked {
                        acked = true;
                        acked_at = Some(Instant::now());
                    }
                    continue;
                }
                if session_accepted_by_event(&value, session_id, request_kind) {
                    break true;
                }
            }
            Ok(Message::Ping(data)) => {
                ws.send(Message::Pong(data))
                    .await
                    .map_err(|_| Error::WebSocket)?;
            }
            Ok(Message::Close(_)) => break acked,
            Ok(_) => {}
            Err(_) => {
                if acked {
                    break true;
                }
                return Err(Error::WebSocket);
            }
        }
    };
    let _ = ws.close(None).await;
    if accepted {
        Ok(())
    } else {
        Err(Error::Timeout)
    }
}

fn classify_response_ack(value: &Value, request_id: &str) -> Option<Result<(), Error>> {
    if value["kind"] != "response" || value["id"] != request_id {
        return None;
    }
    let payload = value.get("payload").and_then(Value::as_object);
    let rejected = payload
        .and_then(|payload| {
            if payload.get("error").is_some_and(Value::is_object)
                || payload
                    .get("error")
                    .is_some_and(|v| v.as_str().is_some_and(|s| !s.is_empty()))
                || payload.get("success") == Some(&Value::Bool(false))
            {
                return Some(true);
            }
            payload
                .get("code")
                .and_then(response_code_as_i64)
                .map(|code| !matches!(code, 0 | 1 | 200))
        })
        .unwrap_or(false);
    if rejected {
        let code = payload
            .and_then(|payload| {
                payload
                    .get("error")
                    .and_then(Value::as_object)
                    .and_then(|error| {
                        error
                            .get("code")
                            .and_then(Value::as_str)
                            .or_else(|| error.get("errorCode").and_then(Value::as_str))
                            .map(str::to_owned)
                    })
                    .or_else(|| {
                        payload
                            .get("code")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .or_else(|| {
                        payload
                            .get("code")
                            .and_then(Value::as_i64)
                            .map(|v| v.to_string())
                    })
            })
            .unwrap_or_else(|| "UNKNOWN".to_string());
        let detail = payload.and_then(rejection_detail);
        let mut message = format!("send rejected ({code})");
        if let Some(detail) = detail {
            message.push_str(": ");
            message.push_str(&detail);
        }
        return Some(Err(Error::Rejected(message)));
    }
    Some(Ok(()))
}

/// 服务端拒绝时的可读原因：优先 error.message，其次顶层 message。过长则截断。
fn rejection_detail(payload: &serde_json::Map<String, Value>) -> Option<String> {
    let detail = payload
        .get("error")
        .and_then(Value::as_object)
        .and_then(|error| {
            error
                .get("message")
                .or_else(|| error.get("msg"))
                .and_then(Value::as_str)
        })
        .or_else(|| payload.get("message").and_then(Value::as_str))?;
    let detail = detail.trim();
    if detail.is_empty() {
        return None;
    }
    Some(detail.chars().take(200).collect())
}

fn response_code_as_i64(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_u64().and_then(|v| i64::try_from(v).ok()))
        .or_else(|| value.as_str().and_then(|v| v.parse::<i64>().ok()))
}

fn business_error_from_envelope(envelope: &Value, config: &Config) -> Option<Error> {
    if envelope["success"] == true || envelope["code"] == 1 || envelope["code"] == "1" {
        return None;
    }
    let code = envelope_business_code(envelope).unwrap_or_else(|| "UNKNOWN".to_string());
    let msg = envelope_business_msg(envelope).unwrap_or_else(|| "unknown".to_string());
    if is_workspace_access_error(&code, &msg) {
        return Some(Error::WorkspaceAccess {
            code,
            msg,
            workspace_code: config.workspace.clone(),
            tenant_code: config.tenant.clone(),
        });
    }
    Some(Error::BusinessDetail { code, msg })
}

fn envelope_business_code(envelope: &Value) -> Option<String> {
    envelope
        .get("code")
        .and_then(value_as_non_empty_string)
        .or_else(|| {
            envelope
                .get("error")
                .and_then(Value::as_object)
                .and_then(|error| error.get("code"))
                .and_then(value_as_non_empty_string)
        })
}

fn envelope_business_msg(envelope: &Value) -> Option<String> {
    envelope
        .get("msg")
        .and_then(value_as_non_empty_string)
        .or_else(|| envelope.get("message").and_then(value_as_non_empty_string))
        .or_else(|| {
            envelope
                .get("error")
                .and_then(Value::as_object)
                .and_then(|error| {
                    error
                        .get("msg")
                        .or_else(|| error.get("message"))
                        .or_else(|| error.get("errorMessage"))
                })
                .and_then(value_as_non_empty_string)
        })
}

fn value_as_non_empty_string(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => {
            let text = text.trim();
            (!text.is_empty()).then(|| text.to_string())
        }
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn is_workspace_access_error(code: &str, msg: &str) -> bool {
    code == "MAX0211201"
        || code.starts_with("MAX02112")
        || msg.contains("不属于您")
        || msg.contains("不属于该工作空间")
}

fn session_accepted_by_event(value: &Value, session_id: Option<&str>, request_kind: &str) -> bool {
    let Some(session_id) = session_id.filter(|value| !value.is_empty()) else {
        return false;
    };
    if value["kind"] != "event" {
        return false;
    }
    let payload = &value["payload"];
    match (request_kind, payload["type"].as_str()) {
        ("chat:prompt", Some("chat:msg")) => event_items(payload)
            .iter()
            .any(|item| item_session_matches(item, session_id)),
        ("chat:prompt", Some("chat:state")) => event_items(payload).iter().any(|item| {
            item_session_matches(item, session_id)
                && item["state"] == "STREAMING"
        }),
        ("chat:interrupt", Some("chat:state")) => event_items(payload)
            .iter()
            .any(|item| item_session_matches(item, session_id) && item["state"] == "STOPPED"),
        _ => false,
    }
}

fn event_items<'a>(payload: &'a Value) -> Vec<&'a Value> {
    if let Some(items) = payload["payload"].as_array() {
        return items.iter().collect();
    }
    payload
        .get("payload")
        .and_then(Value::as_object)
        .map(|_| vec![&payload["payload"]])
        .unwrap_or_default()
}

fn item_session_matches(item: &Value, session_id: &str) -> bool {
    item.get("session_id")
        .and_then(Value::as_str)
        .is_some_and(|value| value == session_id)
}

fn validate_page(page: u32, size: u32, max: u32) -> Result<(), Error> {
    if page == 0 || size == 0 || size > max {
        return Err(Error::InvalidRequest("invalid page or size"));
    }
    Ok(())
}

fn transport_error(error: reqwest::Error) -> Error {
    // Never propagate reqwest URLs, server bodies, or credential-bearing headers.
    if error.is_timeout() {
        Error::Timeout
    } else {
        Error::Transport
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_sends_native_file_and_image_items_without_reading_local_files() {
        let payload = build_prompt_payload(
            "SES_123456",
            "对照附件",
            &[
                PromptAttachment::File {
                    path: "/mnt/nas/cloud_data/attachments/report.csv".into(),
                    name: None,
                },
                PromptAttachment::Image {
                    url: "https://example.com/preview.png?version=1".into(),
                    name: Some("预览".into()),
                },
            ],
            "prompt",
        )
        .unwrap();
        let items = payload["message_content"].as_array().unwrap();
        assert_eq!(items[0], json!({"type":"text","displayText":"对照附件"}));
        assert_eq!(items[1]["type"], "asset");
        assert_eq!(items[1]["payload"]["sub_type"], "file");
        assert_eq!(items[1]["payload"]["name"], "report.csv");
        assert_eq!(items[1]["payload"]["ext"], "csv");
        assert_eq!(
            items[1]["payload"]["path"],
            "/mnt/nas/cloud_data/attachments/report.csv"
        );
        assert_eq!(
            items[2],
            json!({
                "type":"image","displayText":"预览","payload":{"url":"https://example.com/preview.png?version=1"}
            })
        );
    }

    #[test]
    fn prompt_allows_attachments_only_but_rejects_empty_or_invalid_input() {
        let file = PromptAttachment::File {
            path: "docs/report.csv".into(),
            name: None,
        };
        let payload = build_prompt_payload("SES_123456", "", &[file], "prompt").unwrap();
        assert_eq!(payload["message_content"].as_array().unwrap().len(), 1);
        assert!(build_prompt_payload("SES_123456", " ", &[], "prompt").is_err());
        let image = PromptAttachment::Image {
            url: "data:image/png;base64,abc".into(),
            name: None,
        };
        assert!(build_prompt_payload("SES_123456", "text", &[image], "prompt").is_err());
    }

    /// 合并文件的 aide 节：相对 key_file 按数据目录展开。
    #[test]
    fn aide_section_reads_relative_key_file() {
        let dir = PathBuf::from("/tmp/rumi-aide-section");
        let value: Value = serde_json::from_str(
            r#"{"url":"https://aide.example.com","workspace":"w","tenant":"t","portfolio":"p","key_file":"k.json"}"#,
        )
        .expect("fixture");
        let config = Config::from_value(value, &dir).expect("读到 aide 节");
        assert_eq!(config.key_file, dir.join("k.json"));
    }

    fn fixture() -> Config {
        Config {
            url: "https://api.maxiot.com".into(),
            workspace: "WKS_1".into(),
            tenant: "TNT_1".into(),
            portfolio: "POC_1".into(),
            portfolio_version: Some("PVC_1".into()),
            key_file: PathBuf::from("k.json"),
        }
    }

    /// 浏览器链接固定七参、顺序固定，`scenario=code` 与 `sessionId` 都不能缺。
    #[test]
    fn session_link_keeps_param_order() {
        assert_eq!(
            fixture().session_link("S1"),
            "https://aide.maxiot.com/?tenantCode=TNT_1&portfolioCode=POC_1&lang=zh-CN&code=WKS_1&portfolioVersionCode=PVC_1&scenario=code&sessionId=S1"
        );
        assert_eq!(
            fixture().session_link("  "),
            "https://aide.maxiot.com/?tenantCode=TNT_1&portfolioCode=POC_1&lang=zh-CN&code=WKS_1&portfolioVersionCode=PVC_1&scenario=code"
        );
    }

    /// 从任务卡上的旧链接里取会话号；取不到的（旧命令形态）一律不动。
    #[test]
    fn session_id_of_reads_task_links_only() {
        assert_eq!(
            session_id_of("https://aide.maxiot.com/?tenantCode=T&sessionId=S1&code=W").as_deref(),
            Some("S1")
        );
        assert_eq!(session_id_of("https://aide.maxiot.com/?code=W"), None);
        assert_eq!(
            session_id_of("rumi aide show SES_2129610656167628800 --since 0").as_deref(),
            Some("SES_2129610656167628800")
        );
        assert_eq!(session_id_of("rumi aide show --since 0"), None);
        assert_eq!(session_id_of("rumi aide list"), None);
        assert_eq!(session_id_of("https://aide.maxiot.com/?sessionId="), None);
    }

    #[test]
    fn business_error_keeps_server_code_and_message() {
        let error = business_error_from_envelope(
            &json!({
                "success": false,
                "code": "MAX0001001",
                "msg": "上游原话"
            }),
            &fixture(),
        )
        .expect("should classify as business error");
        assert_eq!(
            error.to_string(),
            "AIDE API business error: code=MAX0001001, msg=上游原话"
        );
        assert!(matches!(
            error,
            Error::BusinessDetail { ref code, ref msg }
            if code == "MAX0001001" && msg == "上游原话"
        ));
    }

    #[test]
    fn workspace_access_error_has_token_hint_and_workspace_clues() {
        let error = business_error_from_envelope(
            &json!({
                "success": false,
                "code": "MAX0211201",
                "msg": "这个工作空间不属于您"
            }),
            &fixture(),
        )
        .expect("should classify as workspace access error");
        let text = error.to_string();
        assert!(text.contains("code=MAX0211201, msg=这个工作空间不属于您"));
        assert!(text.contains("凭据账号不属于该工作空间，需要更新 token"));
        assert!(text.contains("workspaceCode=WKS_1"));
        assert!(text.contains("tenantCode=TNT_1"));
        assert!(matches!(error, Error::WorkspaceAccess { .. }));
    }

    #[test]
    fn business_classifier_keeps_success_path_unchanged() {
        assert!(business_error_from_envelope(
            &json!({"success": true, "code": "MAX0211201", "msg": "这个工作空间不属于您"}),
            &fixture()
        )
        .is_none());
        assert!(business_error_from_envelope(
            &json!({"success": false, "code": 1, "msg": "ignored"}),
            &fixture()
        )
        .is_none());
        assert!(business_error_from_envelope(
            &json!({"success": false, "code": "1", "msg": "ignored"}),
            &fixture()
        )
        .is_none());
    }

    #[test]
    fn sort_sessions_orders_by_last_active_at_and_keeps_non_numeric_tail_stable() {
        fn session(id: &str, last_active_at: Option<Value>) -> Session {
            let mut extra = serde_json::Map::new();
            if let Some(value) = last_active_at {
                extra.insert("lastActiveAt".into(), value);
            }
            Session {
                session_id: id.into(),
                title: None,
                status: None,
                extra,
            }
        }

        let mut sessions = vec![
            session("s_missing_1", None),
            session("s_100", Some(json!(100))),
            session("s_bad", Some(json!("invalid"))),
            session("s_300", Some(json!(300))),
            session("s_missing_2", None),
            session("s_200", Some(json!(200))),
        ];
        sort_sessions_by_last_active_desc(&mut sessions);
        let ordered: Vec<&str> = sessions.iter().map(|s| s.session_id.as_str()).collect();
        assert_eq!(
            ordered,
            vec![
                "s_300",
                "s_200",
                "s_100",
                "s_missing_1",
                "s_bad",
                "s_missing_2"
            ]
        );
    }
}
