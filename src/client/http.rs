//! 本机 HTTP / Webhook 派发。
//!
//! `--http-port` > 0 时只绑定 `127.0.0.1`（无白名单时）。`POST /assign` 对正在跑的 hub
//! 开一条静默 TCP，发送 `ClientMsg::Assign`，效果与 `rumi send` 相同：
//! 系统行 `从 {from} 收到：…`，全文进 Job，不写进入/离开。
//!
//! `--http-port` 等于 `--port` 时不另开监听：hub 的 accept 路径先窥探连接首段，
//! 以 HTTP 方法开头的连接直接交给这里的同一套路由（token、白名单、wait 语义照旧）。
//! 这条路径监听的是 hub 自己的地址（默认 0.0.0.0），所以未配白名单时只放行本机回环来源，
//! 除非配了 `--token-file` 且请求带对了 token（见 `authorize_request`）。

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
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{sleep, timeout};

use rumi_core::protocol::{dispatch_notice, valid_source, Phase, Scope, ServerMsg};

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
}

#[derive(Clone)]
struct HttpState {
    token: String,
    hub: SocketAddr,
    allow_ips: HashSet<IpAddr>,
    /// 未配白名单、也没配 token 时是否只放行本机回环来源（同端口复用路径为 true）。
    local_only: bool,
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
    serve_listener(listener, token, hub, allow_ips, false).await
}

async fn bind_listener(addr: SocketAddr, loopback_bind: bool) -> io::Result<TcpListener> {
    let bind = bind_addr(addr, loopback_bind);
    TcpListener::bind(bind).await.map_err(|e| bind_err(bind, e))
}

fn app_router(
    token: String,
    hub: SocketAddr,
    allow_ips: HashSet<IpAddr>,
    local_only: bool,
) -> Router {
    Router::new()
        .route("/assign", post(post_assign))
        .route("/webhook", post(post_webhook))
        .with_state(HttpState {
            token,
            hub,
            allow_ips,
            local_only,
        })
}

async fn serve_listener(
    listener: TcpListener,
    token: String,
    hub: SocketAddr,
    allow_ips: HashSet<IpAddr>,
    local_only: bool,
) -> io::Result<()> {
    let app = app_router(token, hub, allow_ips, local_only);
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await
    .map_err(|e| io::Error::other(format!("HTTP 停了: {e}")))
}

/// HTTP 方法名 + 空格。帧协议首字节是 4 字节小端长度前缀；
/// 任何一条方法前缀按小端读都远超 `MAX_FRAME`，两种协议不会撞。
const HTTP_METHOD_PREFIXES: &[&[u8]] = &[
    b"GET ",
    b"POST ",
    b"PUT ",
    b"PATCH ",
    b"DELETE ",
    b"HEAD ",
    b"OPTIONS ",
    b"TRACE ",
    b"CONNECT ",
];

/// 窥探连接首段（不消费字节）：以 HTTP 方法开头的连接返回 true。
/// 首字节不是任何方法的前缀时立即判为帧协议；空闲连接最多等 `IDLE_WAIT`。
pub async fn looks_like_http(sock: &TcpStream) -> bool {
    const IDLE_WAIT: Duration = Duration::from_millis(500);
    let deadline = Instant::now() + IDLE_WAIT;
    let mut buf = [0u8; 16];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        let n = match timeout(left.min(Duration::from_millis(200)), sock.peek(&mut buf)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return false,
            Ok(Ok(n)) => n,
        };
        let seen = &buf[..n];
        if HTTP_METHOD_PREFIXES.iter().any(|m| seen.starts_with(m)) {
            return true;
        }
        if !HTTP_METHOD_PREFIXES.iter().any(|m| m.starts_with(seen)) {
            return false;
        }
        // 目前只是方法名的前缀：可能是请求行分片，等后续字节。
        sleep(Duration::from_millis(5)).await;
    }
}

/// 在 hub 已接受的同端口连接上按 HTTP/1 服务：路由与独立端口完全一致。
pub async fn serve_connection(
    sock: TcpStream,
    remote: SocketAddr,
    token: String,
    hub: SocketAddr,
    allow_ips: HashSet<IpAddr>,
    local_only: bool,
) -> io::Result<()> {
    let app = app_router(token, hub, allow_ips, local_only);
    let service = hyper::service::service_fn(move |mut req: hyper::Request<hyper::body::Incoming>| {
        let app = app.clone();
        async move {
            req.extensions_mut().insert(ConnectInfo(remote));
            let response = tower::ServiceExt::oneshot(app, req)
                .await
                .unwrap_or_else(|never| match never {});
            Ok::<_, std::convert::Infallible>(response)
        }
    });
    hyper::server::conn::http1::Builder::new()
        .serve_connection(hyper_util::rt::TokioIo::new(sock), service)
        .await
        .map_err(|e| io::Error::other(format!("HTTP 连接出错: {e}")))
}

fn bind_addr(addr: SocketAddr, loopback_bind: bool) -> SocketAddr {
    if loopback_bind {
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
    if let Err(err) = authorize_request(
        &state.allow_ips,
        state.local_only,
        &state.token,
        headers,
        query,
        remote,
    ) {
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

pub(crate) fn parse_allow_ips(raw: &[String]) -> io::Result<HashSet<IpAddr>> {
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

/// 请求准入，判定顺序固定：白名单 > token > 回环限制。
///
/// - 配了白名单（`--http-allow-ip`）：只有表内来源能进，表外一律 403，token 对了也不放行；
/// - 配了 token（`--token-file`）：缺失或不对按原提示 401；带对了就放行，不再要求来源是本机回环；
/// - token 为空（没配 `--token-file`）：白名单为空且 `local_only` 时只放行本机回环来源，
///   不因为「监听开在 0.0.0.0」就把派发口交给公网。
fn authorize_request(
    allow_ips: &HashSet<IpAddr>,
    local_only: bool,
    expected_token: &str,
    headers: &HeaderMap,
    query: &TokenQuery,
    remote: IpAddr,
) -> Result<(), HttpError> {
    if !allow_ips.is_empty() && !allow_ips.contains(&canonical_ip(remote)) {
        return Err(HttpError::new(StatusCode::FORBIDDEN, "来源 IP 不在白名单"));
    }
    authorize(expected_token, headers, query)?;
    if allow_ips.is_empty()
        && expected_token.is_empty()
        && local_only
        && !canonical_ip(remote).is_loopback()
    {
        return Err(HttpError::new(StatusCode::FORBIDDEN, "来源不在本机"));
    }
    Ok(())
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
    })
}

fn plain_req(text: String) -> DispatchReq {
    DispatchReq {
        text,
        from: None,
        runner: None,
        to: None,
        wait: false,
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
        .assign_task_with(
            req.text.clone(),
            from.clone(),
            req.runner.clone(),
            req.to.clone(),
            None,
            Vec::new(),
            Vec::new(),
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
mod source_filter_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;

    const TOKEN: &str = "s3cret";
    const PUBLIC: &str = "203.0.113.5";

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    fn whitelist(ips: &[&str]) -> HashSet<IpAddr> {
        ips.iter().map(|text| ip(text)).collect()
    }

    fn no_query() -> TokenQuery {
        TokenQuery { token: None }
    }

    fn query_token(token: &str) -> TokenQuery {
        TokenQuery {
            token: Some(token.to_string()),
        }
    }

    /// 带 token 的三种现有方式。
    fn token_headers(way: &str, token: &str) -> (HeaderMap, TokenQuery) {
        let mut headers = HeaderMap::new();
        match way {
            "x-rumi-token" => {
                headers.insert(TOKEN_HEADER, token.parse().unwrap());
                (headers, no_query())
            }
            "bearer" => {
                headers.insert(
                    header::AUTHORIZATION,
                    format!("Bearer {token}").parse().unwrap(),
                );
                (headers, no_query())
            }
            "query" => (headers, query_token(token)),
            other => panic!("未知 token 方式: {other}"),
        }
    }

    fn gate(
        allow_ips: &HashSet<IpAddr>,
        local_only: bool,
        expected: &str,
        way: &str,
        token: &str,
        remote: &str,
    ) -> Result<(), HttpError> {
        let (headers, query) = match way {
            "none" => (HeaderMap::new(), no_query()),
            other => token_headers(other, token),
        };
        authorize_request(allow_ips, local_only, expected, &headers, &query, ip(remote))
    }

    fn status(result: Result<(), HttpError>) -> StatusCode {
        result.expect_err("应被拦下").status
    }

    #[test]
    fn empty_whitelist_without_local_only_allows_any_source() {
        let allow = HashSet::new();
        assert!(gate(&allow, false, "", "none", "", PUBLIC).is_ok());
    }

    #[test]
    fn empty_whitelist_with_local_only_allows_loopback_only() {
        let allow = HashSet::new();
        assert!(gate(&allow, true, "", "none", "", "127.0.0.1").is_ok());
        assert!(gate(&allow, true, "", "none", "", "::1").is_ok());
        assert!(gate(&allow, true, "", "none", "", "::ffff:127.0.0.1").is_ok());
        assert_eq!(
            status(gate(&allow, true, "", "none", "", PUBLIC)),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            status(gate(&allow, true, "", "none", "", "192.168.1.20")),
            StatusCode::FORBIDDEN
        );
    }

    #[test]
    fn whitelist_still_filters_sources() {
        let allow = whitelist(&[PUBLIC]);
        assert!(gate(&allow, true, "", "none", "", PUBLIC).is_ok());
        assert_eq!(
            status(gate(&allow, true, "", "none", "", "127.0.0.1")),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            status(gate(&allow, false, "", "none", "", "203.0.113.6")),
            StatusCode::FORBIDDEN
        );
    }

    #[test]
    fn token_pass_allows_public_source_without_whitelist() {
        let allow = HashSet::new();
        for way in ["x-rumi-token", "bearer", "query"] {
            assert!(
                gate(&allow, true, TOKEN, way, TOKEN, PUBLIC).is_ok(),
                "{way} 带对 token 应放行公网来源"
            );
        }
        // 同端口复用：来源非回环但 token 对了，不再看回环。
        assert!(gate(&allow, true, TOKEN, "x-rumi-token", TOKEN, "192.168.1.20").is_ok());
    }

    #[test]
    fn wrong_or_missing_token_from_public_is_401() {
        let allow = HashSet::new();
        for way in ["x-rumi-token", "bearer", "query"] {
            let err = gate(&allow, true, TOKEN, way, "wrong", PUBLIC).unwrap_err();
            assert_eq!(err.status, StatusCode::UNAUTHORIZED, "{way} 错 token");
            assert_eq!(err.message, "token 不对", "{way} 错 token 提示");
        }
        let err = gate(&allow, true, TOKEN, "none", "", PUBLIC).unwrap_err();
        assert_eq!(err.status, StatusCode::UNAUTHORIZED);
        assert_eq!(err.message, "缺少 token");
    }

    #[test]
    fn empty_token_config_from_public_stays_403() {
        let allow = HashSet::new();
        let err = gate(&allow, true, "", "none", "", PUBLIC).unwrap_err();
        assert_eq!(err.status, StatusCode::FORBIDDEN);
        assert_eq!(err.message, "来源不在本机");
        // 没配 token 时带了任何 token 也不放行。
        let err = gate(&allow, true, "", "x-rumi-token", TOKEN, PUBLIC).unwrap_err();
        assert_eq!(err.status, StatusCode::FORBIDDEN);
    }

    #[test]
    fn whitelist_wins_over_token_pass() {
        let allow = whitelist(&["198.51.100.7"]);
        let err = gate(&allow, true, TOKEN, "x-rumi-token", TOKEN, PUBLIC).unwrap_err();
        assert_eq!(err.status, StatusCode::FORBIDDEN);
        assert_eq!(err.message, "来源 IP 不在白名单");
        // 表内来源照旧：token 对就放行。
        assert!(gate(&allow, true, TOKEN, "bearer", TOKEN, "198.51.100.7").is_ok());
        // 表内来源 token 不对仍 401。
        assert_eq!(
            status(gate(&allow, true, TOKEN, "bearer", "wrong", "198.51.100.7")),
            StatusCode::UNAUTHORIZED
        );
    }

    #[test]
    fn loopback_behaviour_unchanged() {
        let allow = HashSet::new();
        // 本机回环：配了 token 仍要带 token。
        assert_eq!(
            status(gate(&allow, true, TOKEN, "none", "", "127.0.0.1")),
            StatusCode::UNAUTHORIZED
        );
        assert!(gate(&allow, true, TOKEN, "x-rumi-token", TOKEN, "127.0.0.1").is_ok());
        // 没配 token：回环照旧放行，公网照旧 403。
        assert!(gate(&allow, true, "", "none", "", "127.0.0.1").is_ok());
        assert!(gate(&allow, true, "", "none", "", "::ffff:127.0.0.1").is_ok());
    }

    /// 走完整 axum 路由：空请求体会在准入之后的解析阶段回 400，
    /// 所以「400」= 过了准入，「401/403」= 被拦下。
    async fn router_status(
        allow_ips: &HashSet<IpAddr>,
        local_only: bool,
        token: &str,
        remote: &str,
        uri: &str,
        headers: &[(&str, &str)],
    ) -> StatusCode {
        let app = app_router(
            token.to_string(),
            SocketAddr::from((Ipv4Addr::LOCALHOST, 1)),
            allow_ips.clone(),
            local_only,
        );
        let mut builder = Request::builder().method("POST").uri(uri);
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let mut req = builder.body(Body::empty()).unwrap();
        let peer: SocketAddr = format!("{remote}:40000").parse().unwrap();
        req.extensions_mut().insert(ConnectInfo(peer));
        let resp = tower::ServiceExt::oneshot(app, req).await.unwrap();
        resp.status()
    }

    #[tokio::test]
    async fn router_gates_public_sources_by_token_or_whitelist() {
        let none = HashSet::new();
        let bearer = format!("Bearer {TOKEN}");
        let with_bearer = [("authorization", bearer.as_str())];
        // 无白名单 + 对 token + 非回环 → 过了准入（三种方式都是）。
        assert_eq!(
            router_status(&none, true, TOKEN, PUBLIC, "/assign", &with_bearer).await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            router_status(&none, true, TOKEN, PUBLIC, "/assign", &[(TOKEN_HEADER, TOKEN)]).await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            router_status(&none, true, TOKEN, PUBLIC, &format!("/assign?token={TOKEN}"), &[]).await,
            StatusCode::BAD_REQUEST
        );
        // 无白名单 + 错/空 token + 非回环 → 401。
        assert_eq!(
            router_status(&none, true, TOKEN, PUBLIC, "/assign", &[]).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            router_status(&none, true, TOKEN, PUBLIC, "/webhook", &[(TOKEN_HEADER, "wrong")]).await,
            StatusCode::UNAUTHORIZED
        );
        // 无白名单 + 空 token 配置 + 非回环 → 403（不把监听开给公网）。
        assert_eq!(
            router_status(&none, true, "", PUBLIC, "/assign", &[(TOKEN_HEADER, TOKEN)]).await,
            StatusCode::FORBIDDEN
        );
        // 有白名单 + 对 token + IP 不在表 → 403。
        let allow = whitelist(&["198.51.100.7"]);
        assert_eq!(
            router_status(&allow, true, TOKEN, PUBLIC, "/assign", &with_bearer).await,
            StatusCode::FORBIDDEN
        );
        // 回环行为不变：没配 token 时回环放行，配了 token 时回环要带 token。
        assert_eq!(
            router_status(&none, true, "", "127.0.0.1", "/assign", &[]).await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            router_status(&none, true, TOKEN, "127.0.0.1", "/assign", &[]).await,
            StatusCode::UNAUTHORIZED
        );
    }
}

