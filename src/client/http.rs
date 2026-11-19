//! 本机 HTTP / Webhook 派发。
//!
//! `--http-port` > 0 时只绑定 `127.0.0.1`。`POST /assign` 对正在跑的 hub
//! 开一条静默 TCP，发送 `ClientMsg::Assign`，效果与 `rumi send` 相同：
//! 系统行 `从 {from} 收到：…`，全文进 Job，不写进入/离开。

use std::collections::HashSet;
use std::io::{self, ErrorKind};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{ConnectInfo, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use rumi_core::client::Client;
use serde::Deserialize;
use serde::Serialize;
use serde_json::{Map, Value};
use tokio::net::TcpListener;
use tokio::time::timeout;

use crate::protocol::{dispatch_notice, valid_source, Phase, Scope, ServerMsg};

const DEFAULT_FROM: &str = "HTTP";
const WEBHOOK_FROM: &str = "Webhook";
const TOKEN_HEADER: &str = "x-rumi-token";
/// 与 `rumi send` 默认等待一致。
const WAIT_LIMIT: Duration = Duration::from_secs(600);
const ACK_WAIT: Duration = Duration::from_secs(10);
const DIAL_WAIT: Duration = Duration::from_secs(2);
/// 不等待时，认完系统通知后再留一会儿，接上 runner 马上报的 job id。
const JOB_ID_GRACE: Duration = Duration::from_millis(400);

/// 一次 HTTP 派发，字段与 `ClientMsg::Assign` 对齐。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchReq {
    pub text: String,
    pub from: Option<String>,
    pub runner: Option<String>,
    pub to: Option<String>,
    pub wait: bool,
    /// 开了就等到验收、交接或卡住，不把第一轮 done 当成结束。
    pub loop_on: bool,
}

#[derive(Clone)]
struct HttpState {
    token: String,
    hub: SocketAddr,
    allow_ips: HashSet<IpAddr>,
}

#[derive(Debug, Deserialize)]
struct TokenQuery {
    token: Option<String>,
}

#[derive(Clone, Copy)]
enum Kind {
    Assign,
    Webhook,
}

/// 端口为 0 时不监听。未配置 IP 白名单时只绑 127.0.0.1；配置后按传入 addr 监听。
/// `hub` 是正在跑的 hub 地址；每条请求用静默客户端把任务送进去。
pub async fn serve(
    addr: SocketAddr,
    token: String,
    hub: SocketAddr,
    allow_ips: Vec<String>,
) -> io::Result<()> {
    if addr.port() == 0 {
        return Ok(());
    }
    let allow_ips = parse_allow_ips(&allow_ips)?;
    let listener = bind_listener(addr, allow_ips.is_empty()).await?;
    serve_listener(listener, token, hub, allow_ips).await
}

async fn bind_listener(addr: SocketAddr, local_only: bool) -> io::Result<TcpListener> {
    let bind = bind_addr(addr, local_only);
    TcpListener::bind(bind)
        .await
        .map_err(|e| bind_err(bind, e))
}

async fn serve_listener(
    listener: TcpListener,
    token: String,
    hub: SocketAddr,
    allow_ips: HashSet<IpAddr>,
) -> io::Result<()> {
    let app = Router::new()
        .route("/assign", post(post_assign))
        .route("/webhook", post(post_webhook))
        .with_state(HttpState {
            token,
            hub,
            allow_ips,
        });
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await
    .map_err(|e| io::Error::other(format!("HTTP 停了: {e}")))
}

fn bind_addr(addr: SocketAddr, local_only: bool) -> SocketAddr {
    if local_only {
        SocketAddr::from((Ipv4Addr::LOCALHOST, addr.port()))
    } else {
        addr
    }
}

fn hub_dial(addr: SocketAddr) -> SocketAddr {
    if addr.ip().is_unspecified() {
        SocketAddr::from((Ipv4Addr::LOCALHOST, addr.port()))
    } else {
        addr
    }
}

fn bind_err(bind: SocketAddr, err: io::Error) -> io::Error {
    let msg = if err.kind() == ErrorKind::AddrInUse {
        format!("HTTP 端口 {} 已被占用", bind.port())
    } else {
        format!("HTTP 绑不上 {bind}: {err}")
    };
    io::Error::new(err.kind(), msg)
}

async fn post_assign(
    ConnectInfo(remote): ConnectInfo<SocketAddr>,
    State(state): State<HttpState>,
    headers: HeaderMap,
    Query(query): Query<TokenQuery>,
    body: Bytes,
) -> Response {
    handle(Kind::Assign, remote.ip(), &state, &headers, &query, &body).await
}

async fn post_webhook(
    ConnectInfo(remote): ConnectInfo<SocketAddr>,
    State(state): State<HttpState>,
    headers: HeaderMap,
    Query(query): Query<TokenQuery>,
    body: Bytes,
) -> Response {
    handle(Kind::Webhook, remote.ip(), &state, &headers, &query, &body).await
}

async fn handle(
    kind: Kind,
    remote: IpAddr,
    state: &HttpState,
    headers: &HeaderMap,
    query: &TokenQuery,
    body: &[u8],
) -> Response {
    if let Err(err) = authorize_ip(&state.allow_ips, remote) {
        return err.into_response();
    }
    if let Err(err) = authorize(&state.token, headers, query) {
        return err.into_response();
    }
    let req = match parse_body(kind, body).and_then(|req| normalize(req, default_from(kind))) {
        Ok(req) => req,
        Err(message) => return HttpError::new(StatusCode::BAD_REQUEST, message).into_response(),
    };
    match dispatch(state.hub, &state.token, &req).await {
        Ok(outcome) => outcome.into_response(),
        Err(err) => err.into_response(),
    }
}

fn default_from(kind: Kind) -> &'static str {
    match kind {
        Kind::Assign => DEFAULT_FROM,
        Kind::Webhook => WEBHOOK_FROM,
    }
}

fn parse_allow_ips(raw: &[String]) -> io::Result<HashSet<IpAddr>> {
    let mut out = HashSet::new();
    for text in raw {
        let ip = text.trim().parse::<IpAddr>().map_err(|_| {
            io::Error::new(
                ErrorKind::InvalidInput,
                format!("HTTP 白名单 IP 不合法: {text}"),
            )
        })?;
        out.insert(canonical_ip(ip));
    }
    Ok(out)
}

fn authorize_ip(allow_ips: &HashSet<IpAddr>, remote: IpAddr) -> Result<(), HttpError> {
    if allow_ips.is_empty() || allow_ips.contains(&canonical_ip(remote)) {
        return Ok(());
    }
    Err(HttpError::new(StatusCode::FORBIDDEN, "来源 IP 不在白名单"))
}

fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(v6)),
        IpAddr::V4(v4) => IpAddr::V4(v4),
    }
}

fn authorize(expected: &str, headers: &HeaderMap, query: &TokenQuery) -> Result<(), HttpError> {
    if expected.is_empty() {
        return Ok(());
    }
    let tokens = presented_tokens(headers, query);
    if tokens.iter().any(|token| token == expected) {
        return Ok(());
    }
    let message = if tokens.is_empty() {
        "缺少 token"
    } else {
        "token 不对"
    };
    Err(HttpError::new(StatusCode::UNAUTHORIZED, message))
}

fn presented_tokens(headers: &HeaderMap, query: &TokenQuery) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(value) = headers.get(header::AUTHORIZATION) {
        if let Ok(text) = value.to_str() {
            if let Some(token) = bearer(text) {
                out.push(token);
            }
        }
    }
    if let Some(value) = headers.get(TOKEN_HEADER) {
        if let Ok(text) = value.to_str() {
            let text = text.trim();
            if !text.is_empty() {
                out.push(text.to_string());
            }
        }
    }
    if let Some(token) = query
        .token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.push(token.to_string());
    }
    out
}

fn bearer(header: &str) -> Option<String> {
    let (scheme, rest) = header.trim().split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = rest.trim();
    if token.is_empty() {
        None
    } else {
        Some(token.to_string())
    }
}

fn parse_body(kind: Kind, bytes: &[u8]) -> Result<DispatchReq, String> {
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        return Err("缺少任务文本".into());
    }
    match kind {
        Kind::Assign => parse_assign(bytes),
        Kind::Webhook => parse_webhook(bytes),
    }
}

fn parse_assign(bytes: &[u8]) -> Result<DispatchReq, String> {
    let value: Value = serde_json::from_slice(bytes).map_err(|_| "请求格式不对".to_string())?;
    let obj = value.as_object().ok_or("请求格式不对")?;
    let text = field_string(obj, "text")?.ok_or("缺少任务文本")?;
    Ok(DispatchReq {
        text,
        from: field_string(obj, "from")?,
        runner: field_string(obj, "runner")?,
        to: field_string(obj, "to")?,
        wait: field_bool(obj, "wait")?,
        loop_on: field_bool(obj, "loop")?,
    })
}

fn parse_webhook(bytes: &[u8]) -> Result<DispatchReq, String> {
    let trimmed = trim_ascii(bytes);
    if trimmed.is_empty() {
        return Err("缺少任务文本".into());
    }
    if matches!(trimmed[0], b'{' | b'[' | b'"') {
        let value: Value =
            serde_json::from_slice(trimmed).map_err(|_| "请求格式不对".to_string())?;
        return match value {
            Value::String(text) => Ok(plain_req(text)),
            Value::Object(obj) => webhook_object(&obj),
            _ => Err("请求格式不对".into()),
        };
    }
    let text = String::from_utf8(trimmed.to_vec()).map_err(|_| "请求不是 UTF-8".to_string())?;
    Ok(plain_req(text))
}

fn webhook_object(obj: &Map<String, Value>) -> Result<DispatchReq, String> {
    let text = ["text", "message", "content"]
        .into_iter()
        .find_map(|key| match obj.get(key) {
            Some(Value::String(text)) if !text.trim().is_empty() => Some(text.clone()),
            _ => None,
        })
        .ok_or("缺少任务文本")?;
    Ok(DispatchReq {
        text,
        from: field_string(obj, "from")?,
        runner: field_string(obj, "runner")?,
        to: field_string(obj, "to")?,
        wait: field_bool(obj, "wait")?,
        loop_on: field_bool(obj, "loop")?,
    })
}

fn plain_req(text: String) -> DispatchReq {
    DispatchReq {
        text,
        from: None,
        runner: None,
        to: None,
        wait: false,
        loop_on: false,
    }
}

fn field_string(obj: &Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err("请求格式不对".into()),
    }
}

fn field_bool(obj: &Map<String, Value>, key: &str) -> Result<bool, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err("请求格式不对".into()),
    }
}

fn trim_ascii(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map(|i| i + 1)
        .unwrap_or(start);
    &bytes[start..end]
}

fn normalize(mut req: DispatchReq, default_from: &str) -> Result<DispatchReq, String> {
    let from = req
        .from
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .unwrap_or(default_from)
        .to_string();
    if !valid_source(&from) {
        return Err("来源 1-24，不能有 /".into());
    }
    let text = req.text.trim().to_string();
    if text.is_empty() {
        return Err("缺少任务文本".into());
    }
    req.text = text;
    req.from = Some(from);
    req.runner = blank(req.runner);
    req.to = blank(req.to);
    Ok(req)
}

fn blank(value: Option<String>) -> Option<String> {
    value
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
}

#[derive(Debug)]
struct HttpError {
    status: StatusCode,
    message: String,
}

impl HttpError {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    fn into_response(self) -> Response {
        json_response(
            self.status,
            Api {
                ok: false,
                status: None,
                job_id: None,
                text: None,
                error: Some(self.message),
            },
        )
    }
}

fn client_error(message: String) -> HttpError {
    // Hub 对多个 runner 说的是 CLI 的 `--to`。HTTP 里 `to` 是私信，执行者是 `runner`。
    let message = message.replace("用 --to 指定", "请指定 runner");
    let status = if message.contains("token") {
        StatusCode::UNAUTHORIZED
    } else {
        StatusCode::BAD_REQUEST
    };
    HttpError::new(status, message)
}

#[derive(Debug)]
enum Outcome {
    Accepted {
        job_id: Option<String>,
    },
    Done {
        job_id: Option<String>,
        text: String,
    },
    Failed {
        job_id: Option<String>,
        text: String,
    },
    Timeout {
        job_id: Option<String>,
    },
}

impl Outcome {
    fn into_response(self) -> Response {
        match self {
            Self::Accepted { job_id } => json_response(
                StatusCode::ACCEPTED,
                Api {
                    ok: true,
                    status: Some("accepted".into()),
                    job_id,
                    text: None,
                    error: None,
                },
            ),
            Self::Done { job_id, text } => json_response(
                StatusCode::OK,
                Api {
                    ok: true,
                    status: Some("done".into()),
                    job_id,
                    text: empty_none(text),
                    error: None,
                },
            ),
            Self::Failed { job_id, text } => {
                let error = if text.trim().is_empty() {
                    "执行失败".to_string()
                } else {
                    text
                };
                json_response(
                    StatusCode::CONFLICT,
                    Api {
                        ok: false,
                        status: Some("failed".into()),
                        job_id,
                        text: None,
                        error: Some(error),
                    },
                )
            }
            Self::Timeout { job_id } => json_response(
                StatusCode::GATEWAY_TIMEOUT,
                Api {
                    ok: false,
                    status: Some("timeout".into()),
                    job_id,
                    text: None,
                    error: Some("超时".into()),
                },
            ),
        }
    }
}

#[derive(Serialize)]
struct Api {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    job_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn json_response(code: StatusCode, api: Api) -> Response {
    (code, Json(api)).into_response()
}

fn empty_none(text: String) -> Option<String> {
    let text = text.trim().to_string();
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

async fn dispatch(hub: SocketAddr, token: &str, req: &DispatchReq) -> Result<Outcome, HttpError> {
    let mut client = connect_hub(hub, token).await?;
    login(&mut client).await?;
    let from = req
        .from
        .clone()
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| DEFAULT_FROM.to_string());
    client
        .assign_with(
            req.text.clone(),
            from.clone(),
            req.runner.clone(),
            req.to.clone(),
            Some(req.loop_on),
            None,
        )
        .await
        .map_err(|_| HttpError::new(StatusCode::BAD_GATEWAY, "连接断了"))?;

    let mut watch = Watch {
        from: from.clone(),
        notice: dispatch_notice(&from, &req.text),
        runner: req.runner.clone(),
        to: req.to.clone(),
        job_id: None,
        acked: false,
        looping: req.loop_on,
    };
    let ack_deadline = Instant::now() + ACK_WAIT;
    let wait_deadline = Instant::now() + WAIT_LIMIT;
    let mut grace_deadline = None;

    loop {
        let slice = match poll_deadline(
            Instant::now(),
            req.wait,
            watch.acked,
            grace_deadline,
            ack_deadline,
            wait_deadline,
            &watch.job_id,
        ) {
            Idle::Done(result) => return result,
            Idle::Keep(slice) => slice,
        };
        let msg = match timeout(slice, client.recv()).await {
            Err(_) => continue,
            Ok(None) | Ok(Some(Err(_))) => {
                return Err(HttpError::new(StatusCode::BAD_GATEWAY, "连接断了"));
            }
            Ok(Some(Ok(msg))) => msg,
        };
        match watch_step(&mut watch, &msg) {
            Step::Pending => {}
            Step::Reject(message) => return Err(client_error(message)),
            Step::Update => {
                if !req.wait && watch.acked {
                    if watch.job_id.is_some() {
                        return Ok(Outcome::Accepted {
                            job_id: watch.job_id.clone(),
                        });
                    }
                    if grace_deadline.is_none() {
                        grace_deadline = Some(Instant::now() + JOB_ID_GRACE);
                    }
                }
            }
            Step::Done(text) => {
                if req.wait {
                    return Ok(Outcome::Done {
                        job_id: watch.job_id.clone(),
                        text,
                    });
                }
                return Ok(Outcome::Accepted {
                    job_id: watch.job_id.clone(),
                });
            }
            Step::Failed(text) => {
                if req.wait {
                    return Ok(Outcome::Failed {
                        job_id: watch.job_id.clone(),
                        text,
                    });
                }
                return Ok(Outcome::Accepted {
                    job_id: watch.job_id.clone(),
                });
            }
        }
    }
}

async fn connect_hub(hub: SocketAddr, token: &str) -> Result<Client, HttpError> {
    let dial = hub_dial(hub);
    let host = dial.ip().to_string();
    match timeout(DIAL_WAIT, Client::connect_silent(&host, dial.port(), token)).await {
        Ok(Ok(client)) => Ok(client),
        _ => Err(HttpError::new(StatusCode::BAD_GATEWAY, "hub 连不上")),
    }
}

async fn login(client: &mut Client) -> Result<(), HttpError> {
    match timeout(ACK_WAIT, client.recv()).await {
        Err(_) => Err(HttpError::new(StatusCode::BAD_GATEWAY, "登录超时")),
        Ok(None) | Ok(Some(Err(_))) => Err(HttpError::new(StatusCode::BAD_GATEWAY, "连接断了")),
        Ok(Some(Ok(ServerMsg::Ok { .. }))) => Ok(()),
        Ok(Some(Ok(ServerMsg::Err { message }))) => Err(client_error(message)),
        Ok(Some(Ok(_))) => Err(HttpError::new(StatusCode::BAD_GATEWAY, "登录没有回应")),
    }
}

struct Watch {
    from: String,
    notice: String,
    runner: Option<String>,
    to: Option<String>,
    job_id: Option<String>,
    acked: bool,
    looping: bool,
}

enum Step {
    Pending,
    Update,
    Reject(String),
    Done(String),
    Failed(String),
}

fn watch_step(watch: &mut Watch, msg: &ServerMsg) -> Step {
    match msg {
        ServerMsg::Err { message } => Step::Reject(message.clone()),
        ServerMsg::Sys { text, .. } => {
            if !watch.acked && text == &watch.notice {
                watch.acked = true;
                Step::Update
            } else {
                Step::Pending
            }
        }
        ServerMsg::Prog {
            job_id,
            scope,
            asker,
            runner,
            to,
            phase,
            text,
            ..
        } => {
            if !watch.acked || asker != &watch.from || !same_column(watch, *scope, to) {
                return Step::Pending;
            }
            if watch.to.is_none() {
                if let Some(want) = watch.runner.as_deref() {
                    if runner != want {
                        return Step::Pending;
                    }
                }
            }
            if watch.job_id.is_none() {
                watch.job_id = Some(job_id.clone());
                if watch.runner.is_none() {
                    watch.runner = Some(runner.clone());
                }
            } else if watch.job_id.as_deref() != Some(job_id.as_str()) {
                return Step::Pending;
            }
            match phase {
                Phase::Continue if watch.looping => {
                    let next = text.trim();
                    if !next.is_empty() {
                        watch.job_id = Some(next.to_string());
                    }
                    Step::Update
                }
                Phase::Done if watch.looping => Step::Update,
                Phase::Error
                    if watch.looping && text != crate::protocol::STOPPED && text != "断线取消" =>
                {
                    Step::Update
                }
                Phase::Done | Phase::Accepted | Phase::Handoff => Step::Done(text.clone()),
                Phase::Error | Phase::Blocked => Step::Failed(text.clone()),
                _ => Step::Update,
            }
        }
        _ => Step::Pending,
    }
}

fn same_column(watch: &Watch, scope: Scope, to: &Option<String>) -> bool {
    match &watch.to {
        Some(peer) => scope == Scope::Dm && to.as_deref() == Some(peer.as_str()),
        None => scope == Scope::Room,
    }
}

#[derive(Debug)]
enum Idle {
    Keep(Duration),
    Done(Result<Outcome, HttpError>),
}

fn poll_deadline(
    now: Instant,
    wait: bool,
    acked: bool,
    grace: Option<Instant>,
    ack_deadline: Instant,
    wait_deadline: Instant,
    job_id: &Option<String>,
) -> Idle {
    if !wait {
        if let Some(grace) = grace {
            if now >= grace {
                return Idle::Done(Ok(Outcome::Accepted {
                    job_id: job_id.clone(),
                }));
            }
            return Idle::Keep(grace.saturating_duration_since(now));
        }
        if now >= ack_deadline {
            return Idle::Done(Err(HttpError::new(StatusCode::BAD_GATEWAY, "hub 没有回应")));
        }
        return Idle::Keep(ack_deadline.saturating_duration_since(now));
    }
    if !acked {
        if now >= ack_deadline {
            return Idle::Done(Err(HttpError::new(StatusCode::BAD_GATEWAY, "hub 没有回应")));
        }
        return Idle::Keep(ack_deadline.saturating_duration_since(now));
    }
    if now >= wait_deadline {
        return Idle::Done(Ok(Outcome::Timeout {
            job_id: job_id.clone(),
        }));
    }
    Idle::Keep(wait_deadline.saturating_duration_since(now))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use rumi_core::client::Join;
    use rumi_core::protocol::ClientKind;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    use super::*;
    use crate::hub::start_hub;
    use crate::protocol::{ClientMsg, Hist};

    #[test]
    fn dispatch_req_matches_assign_shape() {
        let req = DispatchReq {
            text: "修一下登录".into(),
            from: Some("Grok Bot".into()),
            runner: None,
            to: Some("mac".into()),
            wait: true,
            loop_on: false,
        };
        assert_eq!(req.text, "修一下登录");
        assert_eq!(req.from.as_deref(), Some("Grok Bot"));
        assert!(req.runner.is_none());
        assert_eq!(req.to.as_deref(), Some("mac"));
        assert!(req.wait);
    }

    #[test]
    fn bind_addr_uses_loopback_only_in_local_mode() {
        assert_eq!(
            bind_addr(SocketAddr::from(([0, 0, 0, 0], 8788)), true),
            SocketAddr::from((Ipv4Addr::LOCALHOST, 8788))
        );
        assert_eq!(
            bind_addr("192.168.1.9:9".parse().unwrap(), true).ip(),
            std::net::IpAddr::V4(Ipv4Addr::LOCALHOST)
        );
        let keep: SocketAddr = "0.0.0.0:9".parse().unwrap();
        assert_eq!(bind_addr(keep, false), keep);
    }

    #[test]
    fn hub_dial_rewrites_unspecified_addresses() {
        assert_eq!(
            hub_dial(SocketAddr::from(([0, 0, 0, 0], 8787))),
            SocketAddr::from((Ipv4Addr::LOCALHOST, 8787))
        );
        assert_eq!(
            hub_dial(SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, 7))).ip(),
            std::net::IpAddr::V4(Ipv4Addr::LOCALHOST)
        );
        let keep: SocketAddr = "127.0.0.1:5".parse().unwrap();
        assert_eq!(hub_dial(keep), keep);
    }

    #[test]
    fn normalize_defaults_from_and_rejects_a_slash() {
        let req = normalize(
            parse_body(
                Kind::Assign,
                r#"{"text":" hi ","from":" 告警 "}"#.as_bytes(),
            )
            .unwrap(),
            DEFAULT_FROM,
        )
        .unwrap();
        assert_eq!(req.text, "hi");
        assert_eq!(req.from.as_deref(), Some("告警"));
        assert!(!req.wait);

        let req = normalize(
            parse_body(Kind::Assign, br#"{"text":"hi","runner":"  ","to":""}"#).unwrap(),
            DEFAULT_FROM,
        )
        .unwrap();
        assert_eq!(req.from.as_deref(), Some("HTTP"));
        assert!(req.runner.is_none());
        assert!(req.to.is_none());

        let err = normalize(
            parse_body(Kind::Assign, br#"{"text":"hi","from":"a/b"}"#).unwrap(),
            DEFAULT_FROM,
        )
        .unwrap_err();
        assert_eq!(err, "来源 1-24，不能有 /");
        let err = normalize(
            DispatchReq {
                text: "   ".into(),
                from: None,
                runner: None,
                to: None,
                wait: false,
                loop_on: false,
            },
            DEFAULT_FROM,
        )
        .unwrap_err();
        assert_eq!(err, "缺少任务文本");
        assert_eq!(
            parse_body(Kind::Assign, b"not json").unwrap_err(),
            "请求格式不对"
        );
        assert_eq!(
            parse_body(Kind::Assign, br#"{"wait":true}"#).unwrap_err(),
            "缺少任务文本"
        );

        let wide = "汉".repeat(24);
        let req = normalize(
            DispatchReq {
                text: "t".into(),
                from: Some(wide.clone()),
                runner: None,
                to: None,
                wait: false,
                loop_on: false,
            },
            DEFAULT_FROM,
        )
        .unwrap();
        assert_eq!(req.from.as_deref(), Some(wide.as_str()));
        let err = normalize(
            DispatchReq {
                text: "t".into(),
                from: Some("汉".repeat(25)),
                runner: None,
                to: None,
                wait: false,
                loop_on: false,
            },
            DEFAULT_FROM,
        )
        .unwrap_err();
        assert_eq!(err, "来源 1-24，不能有 /");
    }

    #[test]
    fn webhook_maps_message_content_and_plain_text() {
        let req = normalize(
            parse_body(
                Kind::Webhook,
                r#"{"message":"从钩子来","wait":true,"to":"mac"}"#.as_bytes(),
            )
            .unwrap(),
            WEBHOOK_FROM,
        )
        .unwrap();
        assert_eq!(req.text, "从钩子来");
        assert!(req.wait);
        assert_eq!(req.to.as_deref(), Some("mac"));
        assert_eq!(req.from.as_deref(), Some("Webhook"));

        let req = normalize(
            parse_body(Kind::Webhook, r#"{"content":"正文"}"#.as_bytes()).unwrap(),
            WEBHOOK_FROM,
        )
        .unwrap();
        assert_eq!(req.text, "正文");
        let req = normalize(
            parse_body(Kind::Webhook, b"  \xe4\xbd\xa0\xe5\xa5\xbd  ").unwrap(),
            WEBHOOK_FROM,
        )
        .unwrap();
        assert_eq!(req.text, "你好");
        assert_eq!(req.from.as_deref(), Some("Webhook"));
        let req = normalize(
            parse_body(Kind::Webhook, r#""一行""#.as_bytes()).unwrap(),
            WEBHOOK_FROM,
        )
        .unwrap();
        assert_eq!(req.text, "一行");
        assert_eq!(
            parse_body(Kind::Webhook, b"[]").unwrap_err(),
            "请求格式不对"
        );
    }

    #[test]
    fn watch_binds_the_notice_then_the_job() {
        let mut watch = sample_watch(None, None);
        let early = room_prog("old", "HTTP", "mac", Phase::Done, "太早");
        assert!(matches!(watch_step(&mut watch, &early), Step::Pending));
        assert!(watch.job_id.is_none());
        assert!(matches!(
            watch_step(&mut watch, &room_sys("从 HTTP 收到：别人")),
            Step::Pending
        ));
        assert!(!watch.acked);
        assert!(matches!(
            watch_step(&mut watch, &room_sys(&dispatch_notice("HTTP", "修一下"))),
            Step::Update
        ));
        assert!(watch.acked);
        let thinking = room_prog("j", "HTTP", "mac", Phase::Thinking, "在");
        assert!(matches!(watch_step(&mut watch, &thinking), Step::Update));
        assert_eq!(watch.job_id.as_deref(), Some("j"));
        assert_eq!(watch.runner.as_deref(), Some("mac"));
        let other = room_prog("nope", "HTTP", "lee", Phase::Thinking, "在");
        assert!(matches!(watch_step(&mut watch, &other), Step::Pending));
        let stray = room_prog("other", "HTTP", "mac", Phase::Done, "旁人");
        assert!(matches!(watch_step(&mut watch, &stray), Step::Pending));
        let done = room_prog("j", "HTTP", "mac", Phase::Done, "好了");
        assert!(matches!(watch_step(&mut watch, &done), Step::Done(text) if text == "好了"));
    }

    #[test]
    fn watch_dm_column_ignores_the_room() {
        let mut watch = sample_watch(Some("mac"), Some("mac"));
        watch_step(&mut watch, &room_sys(&dispatch_notice("HTTP", "修一下")));
        let room = room_prog("j", "HTTP", "mac", Phase::Done, "房间");
        assert!(matches!(watch_step(&mut watch, &room), Step::Pending));
        let dm = ServerMsg::Prog {
            job_id: "d".into(),
            scope: Scope::Dm,
            asker: "HTTP".into(),
            runner: "mac".into(),
            to: Some("mac".into()),
            phase: Phase::Error,
            text: "编译失败".into(),
            ts: 2,
        };
        assert!(matches!(
            watch_step(&mut watch, &dm),
            Step::Failed(text) if text == "编译失败"
        ));
        assert_eq!(watch.job_id.as_deref(), Some("d"));
    }

    #[test]
    fn explicit_runner_filters_progress() {
        let mut watch = sample_watch(Some("mac"), None);
        watch_step(&mut watch, &room_sys(&dispatch_notice("HTTP", "修一下")));
        let lee = room_prog("j", "HTTP", "lee", Phase::Done, "不是");
        assert!(matches!(watch_step(&mut watch, &lee), Step::Pending));
        assert!(watch.job_id.is_none());
    }

    #[test]
    fn deadlines_accept_after_grace_and_time_out_after_ack() {
        let now = Instant::now();
        let ack = now + Duration::from_secs(10);
        let wait = now + Duration::from_secs(600);
        let grace = now + JOB_ID_GRACE;
        match poll_deadline(now, false, true, Some(grace), ack, wait, &None) {
            Idle::Keep(slice) => assert!(slice <= JOB_ID_GRACE),
            Idle::Done(_) => panic!("grace still open"),
        }
        match poll_deadline(grace, false, true, Some(grace), ack, wait, &None) {
            Idle::Done(Ok(Outcome::Accepted { job_id })) => assert!(job_id.is_none()),
            other => panic!("{other:?}"),
        }
        match poll_deadline(ack, true, false, None, ack, wait, &None) {
            Idle::Done(Err(err)) => assert_eq!(err.message, "hub 没有回应"),
            other => panic!("{other:?}"),
        }
        match poll_deadline(wait, true, true, None, ack, wait, &Some("j".into())) {
            Idle::Done(Ok(Outcome::Timeout { job_id })) => assert_eq!(job_id.as_deref(), Some("j")),
            other => panic!("{other:?}"),
        }
    }

    fn sample_watch(runner: Option<&str>, to: Option<&str>) -> Watch {
        Watch {
            from: "HTTP".into(),
            notice: dispatch_notice("HTTP", "修一下"),
            runner: runner.map(str::to_string),
            to: to.map(str::to_string),
            job_id: None,
            acked: false,
            looping: false,
        }
    }

    fn room_sys(text: &str) -> ServerMsg {
        ServerMsg::Sys {
            text: text.into(),
            ts: 1,
        }
    }

    fn room_prog(id: &str, asker: &str, runner: &str, phase: Phase, text: &str) -> ServerMsg {
        ServerMsg::Prog {
            job_id: id.into(),
            scope: Scope::Room,
            asker: asker.into(),
            runner: runner.into(),
            to: None,
            phase,
            text: text.into(),
            ts: 2,
        }
    }

    #[tokio::test]
    async fn port_zero_returns_ok() {
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        let hub = SocketAddr::from(([10, 255, 255, 1], 1));
        timeout(
            Duration::from_secs(1),
            serve(addr, String::new(), hub, Vec::new()),
        )
        .await
        .expect("port 0 应马上返回")
        .unwrap();
    }

    #[tokio::test]
    async fn serve_binds_loopback_even_if_asked_for_wildcard() {
        let listener = bind_listener(SocketAddr::from(([0, 0, 0, 0], 0)), true)
            .await
            .unwrap();
        let bound = listener.local_addr().unwrap();
        assert_eq!(bound.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
        let port = bound.port();
        let task = tokio::spawn(async move {
            serve_listener(
                listener,
                "secret".into(),
                SocketAddr::from((Ipv4Addr::LOCALHOST, 1)),
                HashSet::new(),
            )
            .await
            .unwrap();
        });
        wait_http(port).await;
        #[cfg(target_os = "linux")]
        {
            let locals = listening_locals(port);
            assert!(
                !locals.is_empty()
                    && locals.iter().all(|ip| {
                        ip.eq_ignore_ascii_case("0100007F") || v4_mapped_loopback(ip)
                    }),
                "应只监听 127.0.0.1，实际 {locals:?}"
            );
        }
        let (code, body) = http_post(port, "/assign", &[], r#"{"text":"x"}"#).await;
        assert_eq!(code, 401, "{body}");
        assert_eq!(api(&body)["error"], "缺少 token");
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn auth_headers_and_bad_json() {
        let (port, task) = start_serve("secret").await;
        let (code, body) = http_post(port, "/assign", &[], r#"{"text":"hi"}"#).await;
        assert_eq!(code, 401, "{body}");
        assert_eq!(api(&body)["error"], "缺少 token");

        let (code, body) = http_post(
            port,
            "/assign",
            &[("Authorization", "Bearer nope")],
            r#"{"text":"hi"}"#,
        )
        .await;
        assert_eq!(code, 401, "{body}");
        assert_eq!(api(&body)["error"], "token 不对");

        let (code, body) = http_post(
            port,
            "/assign",
            &[("Authorization", "Bearer secret")],
            r#"{"text":"   "}"#,
        )
        .await;
        assert_eq!(code, 400, "{body}");
        assert_eq!(api(&body)["error"], "缺少任务文本");

        let (code, body) =
            http_post(port, "/assign", &[("X-Rumi-Token", "secret")], "not json").await;
        assert_eq!(code, 400, "{body}");
        assert_eq!(api(&body)["error"], "请求格式不对");

        let (code, body) = http_post(
            port,
            "/assign?token=secret",
            &[],
            r#"{"text":"hi","from":"a/b"}"#,
        )
        .await;
        assert_eq!(code, 400, "{body}");
        assert_eq!(api(&body)["error"], "来源 1-24，不能有 /");

        let (code, body) = http_post(
            port,
            "/assign?token=secret",
            &[("Authorization", "Bearer wrong")],
            r#"{"text":"hi"}"#,
        )
        .await;
        assert_eq!(code, 502, "{body}");
        assert_eq!(api(&body)["error"], "hub 连不上");

        let (code, body) = http_post(
            port,
            "/assign",
            &[("Authorization", "Bearer secret")],
            r#"{"text":"hi"}"#,
        )
        .await;
        assert_eq!(code, 502, "{body}");
        assert_eq!(api(&body)["error"], "hub 连不上");
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn empty_hub_token_skips_http_auth() {
        let (port, task) = start_serve("").await;
        let (code, body) = http_post(port, "/assign", &[], r#"{"text":"hi"}"#).await;
        assert_eq!(code, 502, "{body}");
        assert_eq!(api(&body)["error"], "hub 连不上");
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn allow_ip_whitelist_rejects_non_whitelisted_client() {
        let (port, task) = start_serve_with_allow("secret", &["100.64.0.1"]).await;
        let (code, body) = http_post(
            port,
            "/assign",
            &[("Authorization", "Bearer secret")],
            r#"{"text":"hi"}"#,
        )
        .await;
        assert_eq!(code, 403, "{body}");
        assert_eq!(api(&body)["error"], "来源 IP 不在白名单");
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn allow_ip_whitelist_allows_whitelisted_client() {
        let (port, task) = start_serve_with_allow("secret", &["127.0.0.1"]).await;
        let (code, body) = http_post(
            port,
            "/assign",
            &[("Authorization", "Bearer secret")],
            r#"{"text":"hi"}"#,
        )
        .await;
        assert_eq!(code, 502, "{body}");
        assert_eq!(api(&body)["error"], "hub 连不上");
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn assign_posts_sys_line_and_full_job_text() {
        let run = boot("secret").await;
        let mac = join_agent(run.hub_addr, "secret", "mac").await;
        let long = "啊".repeat(90);
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let (seen_tx, seen_rx) = tokio::sync::oneshot::channel::<(String, String, String)>();
        let expect = long.clone();
        tokio::spawn(async move {
            let mut mac = mac;
            let job = take_job(&mut mac).await;
            let (id, text, asker) = match &job {
                ServerMsg::Job {
                    job_id,
                    text,
                    asker,
                    ..
                } => (job_id.clone(), text.clone(), asker.clone()),
                _ => unreachable!(),
            };
            send_prog(&mut mac, &job, Phase::Thinking, "在").await;
            let _ = seen_tx.send((id, text, asker));
            let _ = release_rx.await;
        });
        let body = json!({"text": long, "runner": "mac"}).to_string();
        let (code, resp) = http_post(
            run.http_port,
            "/assign",
            &[("Authorization", "Bearer secret")],
            &body,
        )
        .await;
        assert_eq!(code, 202, "{resp}");
        let value = api(&resp);
        assert_eq!(value["ok"], true);
        assert_eq!(value["status"], "accepted");
        let (id, text, asker) = timeout(Duration::from_secs(2), seen_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(value["job_id"], id);
        assert_eq!(text, expect);
        assert_eq!(asker, "HTTP");

        let (peers, room) = room_snapshot(run.hub_addr, "secret").await;
        let note = dispatch_notice("HTTP", &long);
        assert!(note.ends_with('…'), "{note}");
        assert!(room.iter().any(|item| hist_text(item) == note));
        assert!(!room.iter().any(|item| hist_text(item).contains(&long)));
        assert!(!room.iter().any(|item| matches!(item, Hist::Msg { .. })));
        assert!(!room.iter().any(|item| {
            let text = hist_text(item);
            text.contains("离开") || text.contains("HTTP 进入") || text.contains("send 进入")
        }));
        assert!(!peers
            .iter()
            .any(|peer| peer == "HTTP" || peer == "send" || peer.starts_with('~')));
        drop(release_tx);
        run.shutdown().await;
    }

    #[tokio::test]
    async fn assign_wait_true_returns_done_or_failure() {
        let run = boot("secret").await;
        let mac = join_agent(run.hub_addr, "secret", "mac").await;
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let mut mac = mac;
            let job = take_job(&mut mac).await;
            send_prog(&mut mac, &job, Phase::Done, "好了").await;
            let _ = release_rx.await;
        });
        let (code, resp) = http_post(
            run.http_port,
            "/assign",
            &[("Authorization", "Bearer secret")],
            r#"{"text":"ping","wait":true}"#,
        )
        .await;
        assert_eq!(code, 200, "{resp}");
        let value = api(&resp);
        assert_eq!(value["ok"], true);
        assert_eq!(value["status"], "done");
        assert_eq!(value["text"], "好了");
        assert!(value["job_id"].as_str().is_some(), "{resp}");
        drop(release_tx);

        let mac = join_agent(run.hub_addr, "secret", "lee").await;
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let mut mac = mac;
            let job = take_job(&mut mac).await;
            send_prog(&mut mac, &job, Phase::Error, "编译失败").await;
            let _ = release_rx.await;
        });
        let (code, resp) = http_post(
            run.http_port,
            "/assign",
            &[("X-Rumi-Token", "secret")],
            r#"{"text":"再来","runner":"lee","wait":true}"#,
        )
        .await;
        assert_eq!(code, 409, "{resp}");
        let value = api(&resp);
        assert_eq!(value["ok"], false);
        assert_eq!(value["status"], "failed");
        assert_eq!(value["error"], "编译失败");
        drop(release_tx);
        run.shutdown().await;
    }

    #[tokio::test]
    async fn assign_without_runner_posts_nothing() {
        let run = boot("secret").await;
        let (code, resp) = http_post(
            run.http_port,
            "/assign",
            &[("X-Rumi-Token", "secret")],
            r#"{"text":"没人"}"#,
        )
        .await;
        assert_eq!(code, 400, "{resp}");
        assert_eq!(api(&resp)["error"], "没有在线 runner");
        let (_peers, room) = room_snapshot(run.hub_addr, "secret").await;
        assert!(!room.iter().any(|item| hist_text(item).contains("没人")));
        run.shutdown().await;
    }

    #[tokio::test]
    async fn several_runners_select_an_available_runner() {
        let run = boot("secret").await;
        let mut mac = join_agent(run.hub_addr, "secret", "mac").await;
        let mut lee = join_agent(run.hub_addr, "secret", "lee").await;
        let (code, resp) = http_post(
            run.http_port,
            "/assign",
            &[("Authorization", "Bearer secret")],
            r#"{"text":"选谁"}"#,
        )
        .await;
        assert_eq!(code, 202, "{resp}");
        let job = tokio::select! {
            job = take_job(&mut mac) => job,
            job = take_job(&mut lee) => job,
        };
        assert!(
            matches!(&job, ServerMsg::Job { job_id, text, asker, .. }
                if api(&resp)["job_id"] == *job_id && text == "选谁" && asker == "HTTP"),
            "{job:?}: {resp}"
        );
        let (_peers, room) = room_snapshot(run.hub_addr, "secret").await;
        assert!(room
            .iter()
            .any(|item| hist_text(item) == dispatch_notice("HTTP", "选谁")));
        drop(mac);
        drop(lee);
        run.shutdown().await;
    }

    #[tokio::test]
    async fn wait_false_without_runner_progress_returns_job_id_quickly() {
        let run = boot("secret").await;
        let mac = join_agent(run.hub_addr, "secret", "mac").await;
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let mut mac = mac;
            let _job = take_job(&mut mac).await;
            let _ = release_rx.await;
        });
        let started = Instant::now();
        let (code, resp) = http_post(
            run.http_port,
            "/assign",
            &[("Authorization", "Bearer secret")],
            r#"{"text":"先挂着","runner":"mac"}"#,
        )
        .await;
        assert_eq!(code, 202, "{resp}");
        assert!(api(&resp)["job_id"].is_string(), "{resp}");
        assert!(started.elapsed() < Duration::from_secs(3), "等太久");
        drop(release_tx);
        run.shutdown().await;
    }

    #[tokio::test]
    async fn webhook_message_dispatches_as_webhook() {
        let run = boot("secret").await;
        let mac = join_agent(run.hub_addr, "secret", "mac").await;
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let (seen_tx, seen_rx) = tokio::sync::oneshot::channel::<(String, String)>();
        tokio::spawn(async move {
            let mut mac = mac;
            let job = take_job(&mut mac).await;
            let (text, asker) = match &job {
                ServerMsg::Job { text, asker, .. } => (text.clone(), asker.clone()),
                _ => unreachable!(),
            };
            send_prog(&mut mac, &job, Phase::Thinking, "在").await;
            let _ = seen_tx.send((text, asker));
            let _ = release_rx.await;
        });
        let (code, resp) = http_post(
            run.http_port,
            "/webhook",
            &[("Authorization", "Bearer secret")],
            r#"{"message":"从钩子来"}"#,
        )
        .await;
        assert_eq!(code, 202, "{resp}");
        let (text, asker) = timeout(Duration::from_secs(2), seen_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(text, "从钩子来");
        assert_eq!(asker, "Webhook");
        let (_peers, room) = room_snapshot(run.hub_addr, "secret").await;
        assert!(room
            .iter()
            .any(|item| hist_text(item) == "从 Webhook 收到：从钩子来"));
        drop(release_tx);
        run.shutdown().await;
    }

    #[tokio::test]
    async fn assign_to_peer_is_a_dm_job() {
        let run = boot("secret").await;
        let mac = join_agent(run.hub_addr, "secret", "mac").await;
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let (seen_tx, seen_rx) =
            tokio::sync::oneshot::channel::<(Scope, String, String, Option<String>)>();
        tokio::spawn(async move {
            let mut mac = mac;
            let job = take_job(&mut mac).await;
            let info = match &job {
                ServerMsg::Job {
                    scope,
                    text,
                    asker,
                    to,
                    ..
                } => (*scope, text.clone(), asker.clone(), to.clone()),
                _ => unreachable!(),
            };
            send_prog(&mut mac, &job, Phase::Thinking, "在").await;
            let _ = seen_tx.send(info);
            let _ = release_rx.await;
        });
        let (code, resp) = http_post(
            run.http_port,
            "/assign",
            &[("Authorization", "Bearer secret")],
            r#"{"text":"悄悄","to":"mac"}"#,
        )
        .await;
        assert_eq!(code, 202, "{resp}");
        let (scope, text, asker, to) = timeout(Duration::from_secs(2), seen_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(scope, Scope::Dm);
        assert_eq!(text, "悄悄");
        assert_eq!(asker, "HTTP");
        assert_eq!(to.as_deref(), Some("mac"));
        let (_peers, room) = room_snapshot(run.hub_addr, "secret").await;
        assert!(!room.iter().any(|item| hist_text(item).contains("悄悄")));
        drop(release_tx);
        run.shutdown().await;
    }

    struct Running {
        hub: crate::hub::Hub,
        http: tokio::task::JoinHandle<io::Result<()>>,
        hub_addr: SocketAddr,
        http_port: u16,
        dir: PathBuf,
    }

    impl Running {
        async fn shutdown(self) {
            self.http.abort();
            let _ = self.http.await;
            self.hub.shutdown().await;
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    async fn boot(token: &str) -> Running {
        let dir = scratch();
        let hub = start_hub("127.0.0.1", 0, token.to_string(), dir.clone())
            .await
            .unwrap();
        let hub_addr = hub.addr;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let http_port = listener.local_addr().unwrap().port();
        let token = token.to_string();
        let http = tokio::spawn(async move {
            serve_listener(listener, token, hub_addr, HashSet::new()).await
        });
        wait_http(http_port).await;
        Running {
            hub,
            http,
            hub_addr,
            http_port,
            dir,
        }
    }

    use crate::test_util::scratch;

    async fn start_serve(token: &str) -> (u16, tokio::task::JoinHandle<()>) {
        start_serve_with_allow(token, &[]).await
    }

    async fn start_serve_with_allow(
        token: &str,
        allow_ips: &[&str],
    ) -> (u16, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = token.to_string();
        let allow_ips: HashSet<IpAddr> = allow_ips.iter().map(|ip| ip.parse().unwrap()).collect();
        let task = tokio::spawn(async move {
            serve_listener(
                listener,
                token,
                SocketAddr::from((Ipv4Addr::LOCALHOST, 1)),
                allow_ips,
            )
            .await
            .unwrap();
        });
        wait_http(port).await;
        (port, task)
    }

    async fn wait_http(port: u16) {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if timeout(
                Duration::from_millis(100),
                TcpStream::connect((Ipv4Addr::LOCALHOST, port)),
            )
            .await
            .ok()
            .and_then(|result| result.ok())
            .is_some()
            {
                return;
            }
            if Instant::now() >= deadline {
                panic!("http 没起来: {port}");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn join_agent(addr: SocketAddr, token: &str, name: &str) -> Client {
        let mut client = Client::connect(&addr.ip().to_string(), addr.port())
            .await
            .unwrap();
        client
            .join(Join {
                name: name.into(),
                token: token.into(),
                agent: true,
                editor: false,
                silent: false,
                device: String::new(),
                client_kind: ClientKind::Unknown,
                session: String::new(),
            })
            .await
            .unwrap();
        let ok = timeout(Duration::from_secs(2), client.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(ok, ServerMsg::Ok { .. }), "{ok:?}");
        client
    }

    async fn take_job(client: &mut Client) -> ServerMsg {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "没有 Job");
            let msg = timeout(left, client.recv())
                .await
                .expect("timeout")
                .expect("closed")
                .expect("frame");
            if matches!(msg, ServerMsg::Job { .. }) {
                return msg;
            }
        }
    }

    async fn send_prog(client: &mut Client, job: &ServerMsg, phase: Phase, text: &str) {
        let ServerMsg::Job {
            job_id,
            scope,
            asker,
            to,
            ..
        } = job
        else {
            unreachable!();
        };
        client
            .send(ClientMsg::Prog {
                job_id: job_id.clone(),
                scope: *scope,
                asker: asker.clone(),
                to: to.clone(),
                phase,
                text: text.to_string(),
            })
            .await
            .unwrap();
    }

    async fn room_snapshot(addr: SocketAddr, token: &str) -> (Vec<String>, Vec<Hist>) {
        let mut peek = Client::connect_chat(&addr.ip().to_string(), addr.port(), "peek", token)
            .await
            .unwrap();
        match timeout(Duration::from_secs(2), peek.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
        {
            ServerMsg::Ok { peers, room, .. } => (peers, room),
            other => panic!("{other:?}"),
        }
    }

    fn hist_text(item: &Hist) -> &str {
        match item {
            Hist::Sys { text, .. }
            | Hist::TaskMerged { text, .. }
            | Hist::Msg { text, .. }
            | Hist::Prog { text, .. } => text,
        }
    }

    fn api(body: &str) -> Value {
        serde_json::from_str(body).unwrap_or_else(|err| panic!("json {err}: {body}"))
    }

    async fn http_post(
        port: u16,
        path: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> (u16, String) {
        let mut sock = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        let mut req = format!(
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        );
        for (key, value) in headers {
            req.push_str(key);
            req.push_str(": ");
            req.push_str(value);
            req.push_str("\r\n");
        }
        req.push_str("\r\n");
        req.push_str(body);
        sock.write_all(req.as_bytes()).await.unwrap();
        read_response(&mut sock).await
    }

    async fn read_response(sock: &mut TcpStream) -> (u16, String) {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 2048];
        let split_at = loop {
            let n = timeout(Duration::from_secs(5), sock.read(&mut tmp))
                .await
                .expect("读超时")
                .expect("读");
            assert!(n > 0, "对端提前关掉");
            buf.extend_from_slice(&tmp[..n]);
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i;
            }
            assert!(buf.len() < 64 * 1024, "头太长");
        };
        let head = String::from_utf8_lossy(&buf[..split_at]).into_owned();
        let status = head
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|text| text.parse().ok())
            .expect("状态行");
        let mut body = buf[split_at + 4..].to_vec();
        let lower = head.to_ascii_lowercase();
        if let Some(len) = content_length(&lower) {
            while body.len() < len {
                let n = sock.read(&mut tmp).await.expect("body");
                assert!(n > 0);
                body.extend_from_slice(&tmp[..n]);
            }
            body.truncate(len);
            return (status, String::from_utf8(body).expect("utf8"));
        }
        loop {
            match timeout(Duration::from_millis(200), sock.read(&mut tmp)).await {
                Ok(Ok(0)) | Err(_) => break,
                Ok(Ok(n)) => body.extend_from_slice(&tmp[..n]),
                Ok(Err(_)) => break,
            }
        }
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    fn content_length(head_lower: &str) -> Option<usize> {
        for line in head_lower.lines() {
            if let Some(rest) = line.trim().strip_prefix("content-length:") {
                return rest.trim().parse().ok();
            }
        }
        None
    }

    #[cfg(target_os = "linux")]
    fn listening_locals(port: u16) -> Vec<String> {
        let mut out = Vec::new();
        for path in ["/proc/net/tcp", "/proc/net/tcp6"] {
            let Ok(text) = std::fs::read_to_string(path) else {
                continue;
            };
            for line in text.lines().skip(1) {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() < 4 || parts[3] != "0A" {
                    continue;
                }
                let Some((ip, raw_port)) = parts[1].split_once(':') else {
                    continue;
                };
                if u16::from_str_radix(raw_port, 16).ok() == Some(port) {
                    out.push(ip.to_string());
                }
            }
        }
        out
    }

    #[cfg(target_os = "linux")]
    fn v4_mapped_loopback(ip: &str) -> bool {
        let ip = ip.as_bytes();
        ip.len() > 8
            && ip[..ip.len() - 8]
                .iter()
                .all(|b| *b == b'0' || b.eq_ignore_ascii_case(&b'F'))
            && std::str::from_utf8(&ip[ip.len() - 8..])
                .ok()
                .is_some_and(|tail| tail.eq_ignore_ascii_case("0100007F"))
    }
}
