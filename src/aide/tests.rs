use super::*;
use axum::{body::Bytes, extract::OriginalUri, http::StatusCode, routing::post, Router};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::{sync::mpsc, task::JoinHandle};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let dir = crate::test_util::scratch();
        std::fs::write(
            dir.join("key.json"),
            r#"{"token":"fictional-token","app_key":"fictional-signing-key"}"#,
        )
        .unwrap();
        Self(dir)
    }

    fn config(&self, url: &str) -> Config {
        let path = self.0.join("aide.json");
        std::fs::write(
            &path,
            json!({
                "url": url, "workspace": "fictional-workspace", "tenant": "fictional-tenant",
                "portfolio": "fictional-portfolio", "key_file": "key.json"
            })
            .to_string(),
        )
        .unwrap();
        Config::from_file(&path).unwrap()
    }

    fn client(&self, url: &str) -> Client {
        Client::new(self.config(url), Duration::from_secs(2)).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

struct Gateway {
    url: String,
    task: JoinHandle<()>,
    requests: mpsc::Receiver<(String, HeaderMap, Bytes)>,
}

impl Gateway {
    async fn new(status: StatusCode, response: &str, delay: Duration) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, requests) = mpsc::channel(10);
        let response = response.to_owned();
        let redirect = format!("{url}/v3/max/orca/public/session/fictionalRedirect");
        let router = Router::new().route(
            "/v3/max/orca/public/session/:method",
            post(move |uri: OriginalUri, headers: HeaderMap, body: Bytes| {
                let tx = tx.clone();
                let response = response.clone();
                let redirect = redirect.clone();
                async move {
                    tx.send((uri.0.path().to_owned(), headers, body))
                        .await
                        .unwrap();
                    tokio::time::sleep(delay).await;
                    let mut headers = HeaderMap::new();
                    if status.is_redirection() {
                        headers.insert("location", redirect.parse().unwrap());
                    }
                    (status, headers, response)
                }
            }),
        );
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self {
            url,
            task,
            requests,
        }
    }

    async fn request(&mut self) -> (String, HeaderMap, Bytes) {
        tokio::time::timeout(Duration::from_secs(2), self.requests.recv())
            .await
            .unwrap()
            .unwrap()
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct WsGateway {
    url: String,
    task: JoinHandle<()>,
    frames: mpsc::Receiver<Value>,
}

#[tokio::test]
async fn manual_continue_aide_sends_to_original_transport_and_reads_only_new_conclusion() {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    let fixture = Fixture::new();
    let mut ws = WsGateway::with_connections(2).await;
    let sent = Arc::new(AtomicBool::new(false));
    let state = sent.clone();
    let router = Router::new().route("/v3/max/orca/public/session/:method",
        post(move |uri: OriginalUri, body: Bytes| {
            let state = state.clone();
            async move {
                let request: Value = serde_json::from_slice(&body).unwrap();
                let data = if uri.0.path().ends_with("/listWorkspaceSessions") {
                    assert_eq!(request["request"]["sessionIds"], json!(["fictional-session"]));
                    json!({"sessions":[{"sessionId":"fictional-session","status":"IDLE"}],"total":1})
                } else {
                    assert!(uri.0.path().ends_with("/getChatMessageHistory"), "must not create session");
                    assert_eq!(request["request"]["sessionId"], "fictional-session");
                    let events = if state.load(Ordering::SeqCst) {
                        json!([{"event":{"type":"ai_message","message":"fictional new conclusion","timestamp":5}},
                               {"event":{"type":"state","state":"IDLE","timestamp":6}}])
                    } else {
                        json!([{"event":{"type":"ai_message","message":"fictional old conclusion","timestamp":1}},
                               {"event":{"type":"state","state":"IDLE","timestamp":2}}])
                    };
                    json!({"messages":[{"content":{"type":"chat:msg","payload":events}}],"total":1})
                };
                axum::Json(json!({"code":1,"data":data}))
            }
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = fixture.client(&format!("http://{}", listener.local_addr().unwrap()));
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    assert!(matches!(
        client
            .continue_session("fictional-session", "", "fictional input")
            .await,
        Err(Error::InvalidRequest(_))
    ));
    client
        .remember_transport("fictional-session", &ws.url)
        .unwrap();
    for open in [String::new(), ws.url.clone()] {
        sent.store(false, Ordering::SeqCst);
        let work = client.continue_session(
            "fictional-session",
            &open,
            "fictional previous → fictional input",
        );
        let observe = async {
            let frame = ws.frame().await;
            assert_eq!(frame["type"], "chat:prompt");
            assert_eq!(
                frame["payload"]["text"],
                "fictional previous → fictional input"
            );
            sent.store(true, Ordering::SeqCst);
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(8), async {
            tokio::join!(work, observe)
        })
        .await
        .unwrap();
        assert_eq!(result.unwrap(), "fictional new conclusion");
        if open.is_empty() {
            std::fs::remove_file(client.transport_path("fictional-session")).unwrap();
        }
    }
    server.abort();
}

impl WsGateway {
    async fn new() -> Self {
        Self::with_connections(1).await
    }

    async fn with_connections(count: usize) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (tx, frames) = mpsc::channel(10);
        let task = tokio::spawn(async move {
            for _ in 0..count {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = stream;
                let mut request = Vec::new();
                let mut chunk = [0u8; 256];
                while request.windows(4).all(|window| window != b"\r\n\r\n") {
                    let read = stream.read(&mut chunk).await.unwrap();
                    if read == 0 {
                        return;
                    }
                    request.extend_from_slice(&chunk[..read]);
                }
                let text = std::str::from_utf8(&request).unwrap();
                let key = text
                    .lines()
                    .find_map(|line| {
                        line.split_once(':').and_then(|(name, value)| {
                            (name.eq_ignore_ascii_case("Sec-WebSocket-Key")).then(|| value.trim())
                        })
                    })
                    .unwrap();
                let mut input = key.to_string();
                input.push_str("258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
                let accept = base64_encode(
                    ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, input.as_bytes())
                        .as_ref(),
                );
                let response = format!(
                    "HTTP/1.1 101 Switching Protocols\r\n\
Upgrade: websocket\r\n\
Connection: Upgrade\r\n\
Sec-WebSocket-Accept: {accept}\r\n\r\n"
                );
                stream.write_all(response.as_bytes()).await.unwrap();
                if let Some(frame) = read_text_frame(&mut stream).await {
                    let value: Value = serde_json::from_slice(&frame).unwrap();
                    tx.send(value).await.unwrap();
                }
            }
        });
        Self { url, task, frames }
    }

    async fn frame(&mut self) -> Value {
        tokio::time::timeout(Duration::from_secs(2), self.frames.recv())
            .await
            .unwrap()
            .unwrap()
    }
}

impl Drop for WsGateway {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn read_text_frame(stream: &mut tokio::net::TcpStream) -> Option<Vec<u8>> {
    let mut head = [0u8; 2];
    stream.read_exact(&mut head).await.ok()?;
    if head[0] & 0x0f != 0x1 {
        return None;
    }
    let masked = head[1] & 0x80 != 0;
    let mut len = (head[1] & 0x7f) as usize;
    if len == 126 {
        let mut ext = [0u8; 2];
        stream.read_exact(&mut ext).await.ok()?;
        len = u16::from_be_bytes(ext) as usize;
    } else if len == 127 {
        let mut ext = [0u8; 8];
        stream.read_exact(&mut ext).await.ok()?;
        len = u64::from_be_bytes(ext) as usize;
    }
    let mut mask = [0u8; 4];
    if masked {
        stream.read_exact(&mut mask).await.ok()?;
    }
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).await.ok()?;
    if masked {
        for (idx, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[idx % 4];
        }
    }
    Some(payload)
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

#[test]
fn aide_config_loads_local_relative_key_file() {
    let fixture = Fixture::new();
    let config = fixture.config("https://aide.invalid");
    assert_eq!(config.key_file, fixture.0.join("key.json"));
    assert_eq!(config.workspace, "fictional-workspace");
    assert_eq!(config.portfolio, "fictional-portfolio");
    assert!(Client::new(config, Duration::from_secs(1)).is_ok());
}

#[test]
fn aide_missing_empty_or_invalid_credentials_fail_closed() {
    let fixture = Fixture::new();
    let mut config = fixture.config("https://aide.invalid");
    config.key_file = fixture.0.join("missing");
    assert!(matches!(
        Client::new(config, Duration::from_secs(1)),
        Err(Error::Credentials("cannot read key_file"))
    ));
    for text in [
        "",
        r#"{"token":"","app_key":"fictional"}"#,
        r#"{"token":"fictional","app_key":""}"#,
        r#"{"token":"fictional\ninjected","app_key":"fictional"}"#,
        r#"{"token":"fictional"}"#,
    ] {
        std::fs::write(fixture.0.join("key.json"), text).unwrap();
        assert!(matches!(
            Client::new(
                fixture.config("https://aide.invalid"),
                Duration::from_secs(1)
            ),
            Err(Error::Credentials(_))
        ));
    }
}

#[test]
fn aide_config_rejects_inline_secrets_and_unsafe_urls() {
    let fixture = Fixture::new();
    let config_path = fixture.0.join("aide.json");
    assert!(matches!(
        Config::from_file(&fixture.0.join("missing")),
        Err(Error::Config(_))
    ));
    for text in ["{", r#"{"token":"fictional-inline"}"#] {
        std::fs::write(&config_path, text).unwrap();
        assert!(matches!(
            Config::from_file(&config_path),
            Err(Error::Config(_))
        ));
    }
    for url in [
        "http://remote.invalid",
        "https://user:fictional@remote.invalid",
        "https://remote.invalid/?token=fictional",
        "https://remote.invalid/#fictional",
        "https://remote.invalid/extra",
        "file:///fictional",
    ] {
        let mut config = fixture.config("https://aide.invalid");
        config.url = url.into();
        assert!(matches!(
            Client::new(config, Duration::from_secs(1)),
            Err(Error::Config(_))
        ));
    }
    let mut config = fixture.config("https://aide.invalid");
    config.workspace.clear();
    assert!(config.validate().is_err());
    assert!(Client::new(fixture.config("https://aide.invalid"), Duration::ZERO).is_err());
}

#[tokio::test]
async fn aide_lists_sessions_with_exact_signed_http_contract() {
    let fixture = Fixture::new();
    let mut gateway = Gateway::new(
        StatusCode::OK,
        r#"{"code":1,"data":{"sessions":[{"sessionId":"fictional-session","title":"Fictional navigator","status":"IDLE","createdAt":123}],"total":3}}"#,
        Duration::ZERO,
    )
    .await;
    let ids = vec!["fictional-session".to_owned()];
    let result = fixture
        .client(&gateway.url)
        .list_workspace_sessions(2, 20, Some(&ids))
        .await
        .unwrap();
    assert_eq!(result.total, 3);
    assert_eq!(result.sessions[0].session_id, "fictional-session");
    assert_eq!(
        result.sessions[0].title.as_deref(),
        Some("Fictional navigator")
    );
    assert_eq!(result.sessions[0].status.as_deref(), Some("IDLE"));
    assert_eq!(result.sessions[0].extra["createdAt"], 123);
    let (path, headers, body) = gateway.request().await;
    assert_eq!(path, "/v3/max/orca/public/session/listWorkspaceSessions");
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({
            "request": {"workspaceCode":"fictional-workspace","page":2,"size":20,"sessionIds":ids},
            "context": {"workspaceCode":"fictional-workspace","tenantCode":"fictional-tenant"}
        })
    );
    assert!(headers["x-token"] == "fictional-token");
    assert_eq!(headers["content-type"], "application/json");
    assert_eq!(headers["x-client-name"], "sunmi.fe.phoenix");
    let timestamp = headers["x-timestamp"].to_str().unwrap();
    assert!(timestamp.parse::<u64>().unwrap() > 0);
    let nonce = headers["x-nonce"].to_str().unwrap();
    assert!(nonce.parse::<u64>().unwrap() < 1_000_000);
    let sign_input = format!(
        "{}fictional-token{timestamp}{nonce}",
        std::str::from_utf8(&body).unwrap()
    );
    let expected = hmac::sign(
        &hmac::Key::new(hmac::HMAC_SHA256, b"fictional-signing-key"),
        sign_input.as_bytes(),
    );
    let expected: String = expected
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert!(headers["x-sign"] == expected);
}

#[tokio::test]
async fn aide_reads_history_without_losing_nested_events() {
    let fixture = Fixture::new();
    let event = json!({"seq":42,"content":{"type":"chat:msg","payload":[{
        "event":{"type":"ai_message","message":"Fictional result","timestamp":1234}
    }]}});
    let response = json!({"success":true,"data":{"messages":[event],"total":11}});
    let mut gateway = Gateway::new(StatusCode::OK, &response.to_string(), Duration::ZERO).await;
    let history = fixture
        .client(&gateway.url)
        .get_chat_message_history("fictional-session", 3, 100)
        .await
        .unwrap();
    assert_eq!(history.total, 11);
    assert_eq!(history.messages, vec![event]);
    let (path, _, body) = gateway.request().await;
    assert_eq!(path, "/v3/max/orca/public/session/getChatMessageHistory");
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({
            "request":{"sessionId":"fictional-session","page":3,"size":100},
            "context":{"tenantCode":"fictional-tenant","sessionId":"fictional-session"}
        })
    );
}

#[tokio::test]
async fn aide_read_session_paginates_and_keeps_capped_history_pending() {
    use std::sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    };

    let fixture = Fixture::new();
    for total in [2, 51] {
        let pages = Arc::new(AtomicU64::new(0));
        let calls = pages.clone();
        let router = Router::new().route(
            "/v3/max/orca/public/session/:method",
            post(move |uri: OriginalUri, body: Bytes| {
                let calls = calls.clone();
                async move {
                    let request: Value = serde_json::from_slice(&body).unwrap();
                    let data = if uri.0.path().ends_with("/listWorkspaceSessions") {
                        assert_eq!(request["request"]["sessionIds"], json!(["fictional-session"]));
                        json!({"sessions":[{"sessionId":"fictional-session","status":"IDLE"}],"total":1})
                    } else {
                        assert!(uri.0.path().ends_with("/getChatMessageHistory"));
                        let page = calls.fetch_add(1, Ordering::SeqCst) + 1;
                        assert_eq!(request["request"]["page"], page);
                        assert_eq!(request["request"]["size"], 200);
                        let events = if page == 1 {
                            json!([
                                {"event":{"type":"ai_message","message":"fictional result","timestamp":2}},
                                {"event":{"type":"state","state":"IDLE","timestamp":3}}
                            ])
                        } else {
                            json!([{"event":{"type":"state","state":"RUNNING","timestamp":1}}])
                        };
                        json!({"messages":[{"seq":9999,"content":{"type":"chat:msg","payload":events}}],"total":total})
                    };
                    axum::Json(json!({"code":1,"data":data}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = fixture.client(&format!("http://{}", listener.local_addr().unwrap()));
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            client.get_aide_session("fictional-session", 1),
        )
        .await;
        server.abort();
        let result = result.unwrap().unwrap();
        assert_eq!(pages.load(Ordering::SeqCst), total.min(50));
        assert_eq!(result["history_pending"], total > 50);
        assert_eq!(result["last_ai_message"], "fictional result");
        assert_eq!(result["last_seq"], 3);
        assert_eq!(result["events"].as_array().unwrap().len(), 2);
    }
}

#[tokio::test]
async fn aide_native_card_mocks_registered_create_send_read_answer_stop_without_mcp() {
    let fixture = Fixture::new();
    let mut ws = WsGateway::with_connections(3).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (tx, mut requests) = mpsc::channel(10);
    let magic_link = ws.url.clone();
    let router = Router::new().route(
        "/v3/max/orca/public/session/:method",
        post(move |uri: OriginalUri| {
            let tx = tx.clone();
            let magic_link = magic_link.clone();
            async move {
                let path = uri.0.path().to_string();
                tx.send(path.clone()).await.unwrap();
                let data = if path.ends_with("/createSession") {
                    json!({"sessionId":"fictional-session","magicLink":magic_link})
                } else if path.ends_with("/listWorkspaceSessions") {
                    json!({"sessions":[{"sessionId":"fictional-session","status":"IDLE"}],"total":1})
                } else {
                    assert!(path.ends_with("/getChatMessageHistory"));
                    json!({"messages":[{"seq":1,"content":{"type":"chat:msg","payload":[
                        {"event":{"type":"state","state":"IDLE","timestamp":42}},
                        {"event":{"type":"ai_message","message":"fictional result","timestamp":42}}
                    ]}}],"total":1})
                };
                axum::Json(json!({"code":1,"data":data}))
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let home = fixture.0.join("home");
    crate::agent::aide_poll::tests::write_config(&home.join(".rumi"), &url);
    let result = tokio::time::timeout(
        Duration::from_secs(15),
        tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "aide::tests::aide_native_card_child",
                "--ignored",
                "--nocapture",
            ])
            .env("HOME", &home)
            .env("RUMI_TEST_AIDE_NATIVE_CARD", "1")
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("native card mock timed out")
    .unwrap();
    server.abort();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let mut paths = Vec::new();
    while let Ok(path) = requests.try_recv() {
        paths.push(path.rsplit('/').next().unwrap().to_string());
    }
    assert_eq!(
        paths,
        [
            "listWorkspaceSessions",
            "createSession",
            "listWorkspaceSessions",
            "getChatMessageHistory"
        ]
    );
    for frame in [
        json!({"type":"chat:prompt","payload":{"text":"fictional prompt"}}),
        json!({"type":"chat:answer","payload":{"text":"fictional answer"}}),
        json!({"type":"chat:interrupt","payload":{}}),
    ] {
        assert_eq!(ws.frame().await, frame);
    }
}

#[test]
#[ignore = "isolated child of the native AIDE card mock"]
fn aide_native_card_child() {
    assert_eq!(std::env::var("RUMI_TEST_AIDE_NATIVE_CARD").unwrap(), "1");
    let mut calls = Vec::new();
    let mut call = |arguments: Value| {
        let request = json!({"toolName":"rumi_aide","arguments":arguments});
        calls.push(request.clone());
        let response = crate::agent::tools::tool_call_result(&request);
        assert_eq!(response["result"]["resultType"], "success", "{response}");
        serde_json::from_str::<Value>(response["result"]["textResultForLlm"].as_str().unwrap())
            .unwrap()
    };
    assert_eq!(
        call(json!({"action":"list","page":1,"size":10}))["total"],
        1
    );
    let created = call(json!({"action":"create","title":"fictional native card"}));
    assert_eq!(created["session_id"], "fictional-session");
    let data = std::path::PathBuf::from(std::env::var_os("HOME").unwrap()).join(".rumi");
    let record = crate::jobs::task::TaskRecord {
        id: "fictional-native-card".into(),
        goal: "【AIDE卡】fictional native card".into(),
        ..Default::default()
    };
    crate::jobs::task::save(&data, &record).unwrap();
    let store = crate::evidence::Store::new(&data);
    let mut entry: crate::evidence::Entry = serde_json::from_value(json!({
        "key":"aide:fictional-session@mock",
        "source":"aide","object":"fictional-session","version":"mock",
        "fetched_at":1,"summary":"fictional session created",
        "task":record.id,"document_paths":[]
    }))
    .unwrap();
    store.put(entry.clone()).unwrap();
    assert_eq!(
        crate::jobs::task::load(&data, &record.id)
            .unwrap()
            .aide_sessions[0]
            .session_id,
        "fictional-session"
    );
    let link = created["magic_link"].as_str().unwrap();
    assert_eq!(
        call(json!({"action":"send","magic_link":link,"text":"fictional prompt"}))["sent"],
        true
    );
    let read = call(json!({"action":"get","session_id":created["session_id"],"since":0}));
    assert_eq!(read["last_ai_message"], "fictional result");
    assert_eq!(read["last_seq"], 42);
    entry.cursor = Some("42".into());
    entry.summary = "fictional result".into();
    entry.fetched_at = 2;
    store.put(entry).unwrap();
    assert_eq!(
        call(json!({"action":"answer","magic_link":link,"text":"fictional answer"}))["answered"],
        true
    );
    assert_eq!(
        call(json!({"action":"stop","magic_link":link}))["stopped"],
        true
    );
    assert_eq!(calls.len(), 6);
    assert!(calls
        .iter()
        .all(|request| request["toolName"] == "rumi_aide"));
    assert!(!serde_json::to_string(&calls)
        .unwrap()
        .contains("max-bridge"));
    let rejected = crate::agent::tools::tool_call_result(&json!({
        "toolName":"rumi_aide","arguments":{"action":"list","page":0,"size":10}
    }));
    assert_eq!(rejected["result"]["resultType"], "failure");
    assert!(rejected["result"]["error"]
        .as_str()
        .unwrap()
        .contains("AIDE request"));
}

#[tokio::test]
async fn aide_create_session_sends_portfolio_and_parses_magic_link() {
    let fixture = Fixture::new();
    let mut gateway = Gateway::new(
        StatusCode::OK,
        r#"{"code":1,"data":{"sessionId":"fictional-session","magicLink":"ws://127.0.0.1:1/fictional","status":"CREATED"}}"#,
        Duration::ZERO,
    )
    .await;
    let created = fixture
        .client(&gateway.url)
        .create_session("Fictional Session")
        .await
        .unwrap();
    assert_eq!(created.session_id, "fictional-session");
    assert_eq!(created.magic_link, "ws://127.0.0.1:1/fictional");
    assert_eq!(created.extra["status"], "CREATED");
    let (path, _, body) = gateway.request().await;
    assert_eq!(path, "/v3/max/orca/public/session/createSession");
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({
            "request": {"workspaceCode":"fictional-workspace","portfolioCode":"fictional-portfolio","title":"Fictional Session"},
            "context": {"workspaceCode":"fictional-workspace","tenantCode":"fictional-tenant"}
        })
    );
}

#[tokio::test]
async fn aide_websocket_writes_prompt_answer_and_interrupt() {
    let fixture = Fixture::new();
    let mut prompt = WsGateway::new().await;
    fixture
        .client("https://aide.invalid")
        .send_prompt(&prompt.url, "fictional prompt")
        .await
        .unwrap();
    assert_eq!(
        prompt.frame().await,
        json!({"type":"chat:prompt","payload":{"text":"fictional prompt"}})
    );

    let mut answer = WsGateway::new().await;
    fixture
        .client("https://aide.invalid")
        .send_answer(&answer.url, "fictional answer")
        .await
        .unwrap();
    assert_eq!(
        answer.frame().await,
        json!({"type":"chat:answer","payload":{"text":"fictional answer"}})
    );

    let mut stop = WsGateway::new().await;
    fixture
        .client("https://aide.invalid")
        .interrupt(&stop.url)
        .await
        .unwrap();
    assert_eq!(
        stop.frame().await,
        json!({"type":"chat:interrupt","payload":{}})
    );
}

#[tokio::test]
async fn aide_string_success_code_and_empty_list() {
    let fixture = Fixture::new();
    let mut gateway = Gateway::new(
        StatusCode::OK,
        r#"{"code":"1","data":{"sessions":[],"total":0}}"#,
        Duration::ZERO,
    )
    .await;
    let result = fixture
        .client(&gateway.url)
        .list_workspace_sessions(1, 1, None)
        .await
        .unwrap();
    assert!(result.sessions.is_empty());
    let (_, _, body) = gateway.request().await;
    assert!(serde_json::from_slice::<Value>(&body).unwrap()["request"]
        .get("sessionIds")
        .is_none());
}

#[tokio::test]
async fn aide_timeout_is_bounded_and_redacted() {
    let fixture = Fixture::new();
    let gateway = Gateway::new(StatusCode::OK, "{}", Duration::from_secs(10)).await;
    let client = Client::new(fixture.config(&gateway.url), Duration::from_millis(40)).unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        client.list_workspace_sessions(1, 20, None),
    )
    .await
    .unwrap();
    assert_eq!(result.unwrap_err(), Error::Timeout);
}

#[tokio::test]
async fn aide_business_http_and_malformed_responses_are_not_successes() {
    let fixture = Fixture::new();
    for (status, body, expected) in [
        (
            StatusCode::OK,
            r#"{"code":0,"message":"fictional-token"}"#,
            Error::Business,
        ),
        (
            StatusCode::OK,
            r#"{"code":1,"data":{"sessions":[]}}"#,
            Error::Response,
        ),
        (
            StatusCode::OK,
            r#"{"code":1,"data":{"sessions":[{}],"total":1}}"#,
            Error::Response,
        ),
        (StatusCode::OK, "fictional-token", Error::Response),
        (
            StatusCode::UNAUTHORIZED,
            "fictional-token",
            Error::Http(401),
        ),
        (StatusCode::FOUND, "fictional-token", Error::Http(302)),
        (StatusCode::BAD_GATEWAY, "fictional-token", Error::Http(502)),
    ] {
        let gateway = Gateway::new(status, body, Duration::ZERO).await;
        let error = fixture
            .client(&gateway.url)
            .list_workspace_sessions(1, 20, None)
            .await
            .unwrap_err();
        assert!(!format!("{error} {error:?}").contains("fictional-token"));
        assert_eq!(error, expected);
    }
    let gateway = Gateway::new(
        StatusCode::OK,
        r#"{"code":1,"data":{"messages":"bad","total":1}}"#,
        Duration::ZERO,
    )
    .await;
    assert_eq!(
        fixture
            .client(&gateway.url)
            .get_chat_message_history("fictional-session", 1, 100)
            .await
            .unwrap_err(),
        Error::Response
    );
    let gateway = Gateway::new(
        StatusCode::OK,
        r#"{"code":1,"data":{"sessionId":"fictional-session"}}"#,
        Duration::ZERO,
    )
    .await;
    assert_eq!(
        fixture
            .client(&gateway.url)
            .create_session("fictional")
            .await
            .unwrap_err(),
        Error::Response
    );
}

#[tokio::test]
async fn aide_invalid_arguments_fail_before_http() {
    let fixture = Fixture::new();
    let client = fixture.client("http://127.0.0.1:1");
    for (page, size) in [(0, 20), (1, 0), (1, 101)] {
        assert!(matches!(
            client.list_workspace_sessions(page, size, None).await,
            Err(Error::InvalidRequest(_))
        ));
    }

    for (session, page, size) in [("", 1, 100), ("fictional", 0, 100), ("fictional", 1, 201)] {
        assert!(matches!(
            client.get_chat_message_history(session, page, size).await,
            Err(Error::InvalidRequest(_))
        ));
    }
    assert!(matches!(
        client.create_session(" ").await,
        Err(Error::InvalidRequest(_))
    ));
    for link in [
        "https://aide.invalid/path",
        "ws://user@127.0.0.1:1/fictional",
        "bad",
    ] {
        assert!(matches!(
            client.send_prompt(link, "fictional").await,
            Err(Error::InvalidRequest(_))
        ));
    }
    assert!(matches!(
        client.send_answer("ws://127.0.0.1:1/fictional", " ").await,
        Err(Error::InvalidRequest(_))
    ));
}

#[tokio::test]
async fn aide_connection_failure_does_not_expose_request() {
    let fixture = Fixture::new();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let error = fixture
        .client(&url)
        .list_workspace_sessions(1, 20, None)
        .await
        .unwrap_err();
    assert_eq!(error, Error::Transport);
    assert!(!format!("{error} {error:?}").contains(&url));
    let ws_error = fixture
        .client("https://aide.invalid")
        .interrupt("ws://127.0.0.1:1/fictional")
        .await
        .unwrap_err();
    assert_eq!(ws_error, Error::WebSocket);
}
