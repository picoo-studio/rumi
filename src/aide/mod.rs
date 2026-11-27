//! Native AIDE HTTP/WebSocket client. Credentials never leave the local client.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt, StreamExt};
use reqwest::header::{HeaderMap, HeaderValue};
use ring::{digest, hmac, rand::SecureRandom};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

pub(crate) mod cli;
mod read;
pub(crate) mod task_session;
pub use task_session::AideSession;

pub(crate) const NO_USABLE_LOCAL_SENDING_LINK: &str =
    "original session has no usable local sending link; no session was created";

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
    Business,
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
            Self::Business => f.write_str("AIDE API reported a business error"),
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
    /// Loads ~/.rumi/aide.json, independently of shared task/MCP configuration.
    pub fn load() -> Result<Self, Error> {
        let home = std::env::var_os("HOME").ok_or(Error::Config("HOME is not set"))?;
        Self::from_file(&PathBuf::from(home).join(".rumi/aide.json"))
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
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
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
        self.post(
            "listWorkspaceSessions",
            json!({
                "request": request,
                "context": {
                    "workspaceCode": self.config.workspace, "tenantCode": self.config.tenant
                }
            }),
        )
        .await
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
            self.send_prompt_with_magic_link(&link, text).await?;
        } else {
            self.send_prompt(session_id, text).await?;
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
                    return Err(Error::Business);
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

    pub async fn send_prompt(&self, session_id: &str, text: &str) -> Result<(), Error> {
        if session_id.trim().is_empty() {
            return Err(Error::InvalidRequest("session_id must not be empty"));
        }
        if text.trim().is_empty() {
            return Err(Error::InvalidRequest("text must not be empty"));
        }
        self.send_event(
            SendTarget::Session,
            "chat:prompt",
            build_prompt_payload(session_id, text, &random_uuid_v4()?),
        )
        .await
    }

    pub async fn send_prompt_with_magic_link(&self, magic_link: &str, text: &str) -> Result<(), Error> {
        if text.trim().is_empty() {
            return Err(Error::InvalidRequest("text must not be empty"));
        }
        let url = parse_magic_link(magic_link)?;
        let session_id = session_id_from_magic_link(&url).unwrap_or_default();
        self.send_event(
            SendTarget::MagicLink(url),
            "chat:prompt",
            build_prompt_payload(&session_id, text, &random_uuid_v4()?),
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
        self.send_event(
            SendTarget::Session,
            "chat:answer",
            build_answer_payload(session_id, text, &random_uuid_v4()?),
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
        self.send_event(
            SendTarget::MagicLink(url),
            "chat:answer",
            build_answer_payload(&session_id, text, &random_uuid_v4()?),
        )
            .await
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

    async fn send_event(&self, target: SendTarget, kind: &str, payload: Value) -> Result<(), Error> {
        let url = match target {
            SendTarget::Session => self.workspace_magic_link_url()?,
            SendTarget::MagicLink(url) => url,
        };
        let frame = json!({
            "kind": "request",
            "id": random_uuid_v4()?,
            "payload": {
                "type": kind,
                "payload": payload
            }
        });
        websocket_send_text(self, &url, &frame.to_string()).await?;
        Ok(())
    }

    async fn post<T: DeserializeOwned>(&self, method: &str, body: Value) -> Result<T, Error> {
        let envelope = self.post_envelope(method, body).await?;
        serde_json::from_value(envelope["data"].clone()).map_err(|_| Error::Response)
    }

    async fn post_envelope(&self, method: &str, body: Value) -> Result<Value, Error> {
        let body = body.to_string();
        let (timestamp, nonce, signature) = self.sign_request_values(&body)?;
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
            ("content-type", "application/json"),
        ] {
            headers.insert(
                name,
                HeaderValue::from_str(value).map_err(|_| Error::Signing)?,
            );
        }
        let response = self
            .http
            .post(format!(
                "{}/v3/max/orca/public/session/{method}",
                self.config.url.trim_end_matches('/')
            ))
            .headers(headers)
            .body(body)
            .send()
            .await
            .map_err(transport_error)?;
        if !response.status().is_success() {
            return Err(Error::Http(response.status().as_u16()));
        }
        let bytes = response.bytes().await.map_err(transport_error)?;
        let envelope: Value = serde_json::from_slice(&bytes).map_err(|_| Error::Response)?;
        if envelope["success"] != true && envelope["code"] != 1 && envelope["code"] != "1" {
            return Err(Error::Business);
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
        let content = std::fs::read_to_string(self.transport_path(session_id)).map_err(|_| {
            Error::InvalidRequest(NO_USABLE_LOCAL_SENDING_LINK)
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
        let host = self.config.validate()?.host_str().unwrap_or_default().to_owned();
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
    );
    if let Some(session_id) = session_id {
        if let Some(link) = magic_link.as_deref() {
            parse_magic_link(link)?;
        }
        return Ok(CreatedSession {
            session_id,
            magic_link,
            extra: serde_json::Map::new(),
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

enum SendTarget {
    Session,
    MagicLink(reqwest::Url),
}

fn build_prompt_payload(session_id: &str, text: &str, prompt_id: &str) -> Value {
    json!({
        "type": "user_message",
        "mode": "agent",
        "session_id": session_id,
        "timestamp": 0,
        "work_dir": "",
        "prompt_id": prompt_id,
        "lang": "zh-CN",
        "scenario": "code",
        "message_content": [{"type":"text","displayText": text}]
    })
}

fn build_answer_payload(session_id: &str, text: &str, prompt_id: &str) -> Value {
    json!({
        "type": "user_message",
        "mode": "agent",
        "session_id": session_id,
        "timestamp": 0,
        "work_dir": "",
        "prompt_id": prompt_id,
        "lang": "zh-CN",
        "scenario": "code",
        "message_content": [{"type":"ai_question","question_id":"","answer": text}]
    })
}

fn build_interrupt_payload(session_id: &str, prompt_id: &str) -> Value {
    json!({
        "type": "user_message",
        "mode": "agent",
        "session_id": session_id,
        "timestamp": 0,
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

async fn websocket_send_text(client: &Client, url: &reqwest::Url, text: &str) -> Result<(), Error> {
    if url.scheme() != "wss" {
        return websocket_send_text_plain(url, text).await;
    }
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
    headers.insert("x-timestamp", timestamp.parse().map_err(|_| Error::Signing)?);
    headers.insert("x-nonce", nonce.parse().map_err(|_| Error::Signing)?);
    headers.insert("x-client-name", HeaderValue::from_static("sunmi.fe.phoenix"));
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
    let (mut ws, _) = tokio_tungstenite::connect_async(request)
        .await
        .map_err(|_| Error::WebSocket)?;
    ws.send(Message::Text(text.to_owned().into()))
        .await
        .map_err(|_| Error::WebSocket)?;
    let wait = tokio::time::timeout(Duration::from_millis(900), async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(reply))) => {
                    let value: Value = serde_json::from_str(&reply).map_err(|_| Error::Response)?;
                    if value["kind"] == "response" && value["payload"]["error"].is_object() {
                        let code = value["payload"]["error"]["code"]
                            .as_str()
                            .or_else(|| value["payload"]["error"]["errorCode"].as_str())
                            .unwrap_or("UNKNOWN");
                        return Err(Error::Rejected(format!("send rejected ({code})")));
                    }
                    return Ok(());
                }
                Some(Ok(Message::Ping(data))) => {
                    ws.send(Message::Pong(data)).await.map_err(|_| Error::WebSocket)?;
                }
                Some(Ok(Message::Close(_))) | None => return Ok(()),
                Some(Ok(_)) => {}
                Some(Err(_)) => return Err(Error::WebSocket),
            }
        }
    })
    .await;
    let _ = ws.close(None).await;
    match wait {
        Ok(result) => result,
        Err(_) => Ok(()),
    }
}

async fn websocket_send_text_plain(url: &reqwest::Url, text: &str) -> Result<(), Error> {
    let host = url.host_str().ok_or(Error::WebSocket)?;
    let port = url.port_or_known_default().ok_or(Error::WebSocket)?;
    let mut stream = TcpStream::connect((host, port))
        .await
        .map_err(|_| Error::WebSocket)?;
    let mut key_raw = [0u8; 16];
    ring::rand::SystemRandom::new()
        .fill(&mut key_raw)
        .map_err(|_| Error::Signing)?;
    let key = base64_encode(&key_raw);
    let mut path = if url.path().is_empty() {
        "/".to_string()
    } else {
        url.path().to_string()
    };
    if let Some(query) = url.query() {
        path.push('?');
        path.push_str(query);
    }
    let host_header = match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    };
    let request = format!(
        "GET {path} HTTP/1.1\r\n\
Host: {host_header}\r\n\
Upgrade: websocket\r\n\
Connection: Upgrade\r\n\
Sec-WebSocket-Key: {key}\r\n\
Sec-WebSocket-Version: 13\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .await
        .map_err(|_| Error::WebSocket)?;
    let mut response = Vec::new();
    let mut chunk = [0u8; 256];
    while response.windows(4).all(|window| window != b"\r\n\r\n") {
        let read = stream
            .read(&mut chunk)
            .await
            .map_err(|_| Error::WebSocket)?;
        if read == 0 {
            return Err(Error::WebSocket);
        }
        response.extend_from_slice(&chunk[..read]);
        if response.len() > 8192 {
            return Err(Error::WebSocket);
        }
    }
    let response_text = std::str::from_utf8(&response).map_err(|_| Error::WebSocket)?;
    if !response_text.starts_with("HTTP/1.1 101") && !response_text.starts_with("HTTP/1.0 101") {
        return Err(Error::WebSocket);
    }
    write_ws_frame(&mut stream, 0x1, text.as_bytes()).await?;
    write_ws_frame(&mut stream, 0x8, &[]).await?;
    Ok(())
}

async fn write_ws_frame(stream: &mut TcpStream, opcode: u8, payload: &[u8]) -> Result<(), Error> {
    let mut frame = Vec::with_capacity(payload.len() + 16);
    frame.push(0x80 | opcode);
    if payload.len() <= 125 {
        frame.push(0x80 | payload.len() as u8);
    } else if payload.len() <= 65_535 {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    } else {
        frame.push(0x80 | 127);
        frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
    }
    let mut mask = [0u8; 4];
    ring::rand::SystemRandom::new()
        .fill(&mut mask)
        .map_err(|_| Error::Signing)?;
    frame.extend_from_slice(&mask);
    for (idx, byte) in payload.iter().enumerate() {
        frame.push(*byte ^ mask[idx % 4]);
    }
    stream.write_all(&frame).await.map_err(|_| Error::WebSocket)
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    let mut index = 0usize;
    while index + 3 <= bytes.len() {
        let chunk = ((bytes[index] as u32) << 16)
            | ((bytes[index + 1] as u32) << 8)
            | bytes[index + 2] as u32;
        out.push(TABLE[((chunk >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((chunk >> 12) & 0x3f) as usize] as char);
        out.push(TABLE[((chunk >> 6) & 0x3f) as usize] as char);
        out.push(TABLE[(chunk & 0x3f) as usize] as char);
        index += 3;
    }
    match bytes.len() - index {
        1 => {
            let chunk = (bytes[index] as u32) << 16;
            out.push(TABLE[((chunk >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((chunk >> 12) & 0x3f) as usize] as char);
            out.push('=');
            out.push('=');
        }
        2 => {
            let chunk = ((bytes[index] as u32) << 16) | ((bytes[index + 1] as u32) << 8);
            out.push(TABLE[((chunk >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((chunk >> 12) & 0x3f) as usize] as char);
            out.push(TABLE[((chunk >> 6) & 0x3f) as usize] as char);
            out.push('=');
        }
        _ => {}
    }
    out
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
mod tests;
