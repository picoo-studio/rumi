//! Native, read-only AIDE HTTP API. Credentials never leave the local client.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::header::{HeaderMap, HeaderValue};
use ring::{hmac, rand::SecureRandom};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};

pub(crate) mod cli;
mod read;

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Config(&'static str),
    Credentials(&'static str),
    InvalidRequest(&'static str),
    Signing,
    Timeout,
    Transport,
    Http(u16),
    Business,
    Response,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Config(reason) => write!(f, "AIDE configuration: {reason}"),
            Self::Credentials(reason) => write!(f, "AIDE credentials: {reason}"),
            Self::InvalidRequest(reason) => write!(f, "AIDE request: {reason}"),
            Self::Signing => f.write_str("AIDE signing failed"),
            Self::Timeout => f.write_str("AIDE request timed out"),
            Self::Transport => f.write_str("AIDE transport failed"),
            Self::Http(status) => write!(f, "AIDE HTTP {status}"),
            Self::Business => f.write_str("AIDE API reported a business error"),
            Self::Response => f.write_str("AIDE response has an invalid shape"),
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

    async fn post<T: DeserializeOwned>(&self, method: &str, body: Value) -> Result<T, Error> {
        let body = body.to_string();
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
        serde_json::from_value(envelope["data"].clone()).map_err(|_| Error::Response)
    }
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
