use super::*;
use axum::{body::Bytes, extract::OriginalUri, http::StatusCode, routing::post, Router};
use futures_util::{SinkExt, StreamExt};
use tokio::{sync::mpsc, task::JoinHandle};
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message;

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
                "portfolio": "fictional-portfolio",
                "portfolio_version": "PVC_fictional_version",
                "key_file": "key.json"
            })
            .to_string(),
        )
        .unwrap();
        Config::from_file(&path).unwrap()
    }

    fn config_without_pvc(&self, url: &str) -> Config {
        let path = self.0.join("aide-no-pvc.json");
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

    fn client_without_pvc(&self, url: &str) -> Client {
        Client::new(self.config_without_pvc(url), Duration::from_secs(2)).unwrap()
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

#[derive(Clone, Copy)]
enum WsReplyMode {
    Ack,
    Reject,
    Sleep(Duration),
    UnrelatedThenAck(Duration),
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
        .remember_transport("fictional-session", Some(&ws.url))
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
            assert_eq!(frame["payload"]["type"], "chat:prompt");
            assert_eq!(
                frame["payload"]["payload"]["message_content"][0]["displayText"],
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

    async fn with_reply_mode(mode: WsReplyMode) -> Self {
        Self::with_connections_and_mode(1, mode).await
    }

    async fn with_connections(count: usize) -> Self {
        Self::with_connections_and_mode(count, WsReplyMode::Ack).await
    }

    async fn with_connections_and_mode(count: usize, mode: WsReplyMode) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (tx, frames) = mpsc::channel(10);
        let task = tokio::spawn(async move {
            for _ in 0..count {
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = accept_async(stream).await.unwrap();
                if let Some(Ok(Message::Text(frame))) = socket.next().await {
                    let value: Value = serde_json::from_str(&frame).unwrap();
                    tx.send(value.clone()).await.unwrap();
                    match mode {
                        WsReplyMode::Ack => {
                            send_response(&mut socket, build_ack(&value)).await;
                        }
                        WsReplyMode::Reject => {
                            send_response(&mut socket, build_reject(&value)).await;
                        }
                        WsReplyMode::Sleep(duration) => {
                            tokio::time::sleep(duration).await;
                        }
                        WsReplyMode::UnrelatedThenAck(delay) => {
                            send_response(
                                &mut socket,
                                json!({"kind":"response","id":"fictional-unrelated","payload":{"success":true,"code":1}}),
                            )
                            .await;
                            tokio::time::sleep(delay).await;
                            send_response(&mut socket, build_ack(&value)).await;
                        }
                    }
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

async fn send_response(
    socket: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    payload: Value,
) {
    socket
        .send(Message::Text(payload.to_string().into()))
        .await
        .unwrap();
}

fn build_ack(frame: &Value) -> Value {
    let id = frame["id"].as_str().unwrap_or("fictional-request");
    json!({"kind":"response","id":id,"payload":{"success":true,"code":1}})
}

fn build_reject(frame: &Value) -> Value {
    let id = frame["id"].as_str().unwrap_or("fictional-request");
    json!({"kind":"response","id":id,"payload":{"error":{"code":"ML4101"}}})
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
async fn aide_native_card_mocks_registered_create_send_read_answer_stop_without_mcp() {
    let fixture = Fixture::new();
    let mut ws = WsGateway::with_connections(3).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (tx, mut requests) = mpsc::channel(10);
    let router = Router::new().route(
        "/v3/max/orca/public/session/:method",
        post(move |uri: OriginalUri| {
            let tx = tx.clone();
            async move {
                let path = uri.0.path().to_string();
                tx.send(path.clone()).await.unwrap();
                let data = if path.ends_with("/createSession") {
                    json!({"sessionId":"fictional-session","magicLink":"wss://example.test/fictional","status":"IDLE"})
                } else if path.ends_with("/listWorkspaceSessions") {
                    json!({"sessions":[{"sessionId":"fictional-session","status":"IDLE"}],"total":1})
                        } else if path.ends_with("/getChatMessageHistory") {
                            json!({"messages":[{"seq":1,"content":{"type":"chat:msg","payload":[
                                {"event":{"type":"state","state":"IDLE","timestamp":42}},
                                {"event":{"type":"ai_message","message":"fictional result","timestamp":42}}
                            ]}}],"total":1})
                } else {
                            panic!("unexpected AIDE endpoint: {path}");
                };
                axum::Json(json!({"code":1,"data":data}))
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let home = fixture.0.join("home");
    let config = home.join(".rumi");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("key.json"),
        r#"{"token":"fictional-token","app_key":"fictional-key"}"#,
    )
    .unwrap();
    std::fs::write(
        config.join("aide.json"),
        json!({
            "url":url, "workspace":"fictional", "tenant":"fictional",
            "portfolio":"fictional",
            "portfolio_version":"PVC_fictional_version",
            "key_file":"key.json"
        })
        .to_string(),
    )
    .unwrap();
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
            .env("RUMI_TEST_AIDE_WS_URL", &ws.url)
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
            "getChatMessageHistory",
            "getChatMessageHistory"
        ]
    );
    let prompt = ws.frame().await;
    assert_eq!(prompt["kind"], "request");
    assert_eq!(prompt["payload"]["type"], "chat:prompt");
    assert_eq!(
        prompt["payload"]["payload"]["message_content"][0]["displayText"],
        "fictional prompt"
    );
    let answer = ws.frame().await;
    assert_eq!(answer["kind"], "request");
    assert_eq!(answer["payload"]["type"], "chat:answer");
    assert_eq!(
        answer["payload"]["payload"]["message_content"][0]["answer"],
        "fictional answer"
    );
    let interrupt = ws.frame().await;
    assert_eq!(interrupt["kind"], "request");
    assert_eq!(interrupt["payload"]["type"], "chat:interrupt");
}

#[test]
#[ignore = "isolated child of the native AIDE card mock"]
fn aide_native_card_child() {
    assert_eq!(std::env::var("RUMI_TEST_AIDE_NATIVE_CARD").unwrap(), "1");
    let ws_url = std::env::var("RUMI_TEST_AIDE_WS_URL").unwrap();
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
    assert_eq!(
        created["stage"],
        "会话已由服务端创建，尚未发送任何提示、暂无 AI 回复；需调用 send 触发执行。"
    );
    assert_eq!(created["has_magic_link"], true);
    let data = std::path::PathBuf::from(std::env::var_os("HOME").unwrap()).join(".rumi");
    crate::set_data(data.clone());
    let record = crate::dispatch_log::task::TaskRecord {
        id: "fictional-native-card".into(),
        goal: "【AIDE卡】fictional native card".into(),
        ..Default::default()
    };
    crate::dispatch_log::task::save(&data, &record).unwrap();
    let bound = call(json!({
        "action":"bind","task_id":record.id,"session_id":created["session_id"],
        "conclusion":"fictional session created"
    }));
    assert_eq!(bound["bound"], true);
    assert_eq!(
        crate::dispatch_log::task::load(&data, &record.id)
            .unwrap()
            .aide_sessions[0]
            .session_id,
        "fictional-session"
    );
    let sent = call(json!({"action":"send","magic_link":ws_url.clone(),"text":"fictional prompt"}));
    assert_eq!(sent["sent"], true);
    assert_eq!(
        sent["stage"],
        "服务端已受理该提示，AIDE 尚未产出最终回复；不要据此宣称已完成，需用 get 查询最新状态与正文。"
    );
    let sent_json = sent.to_string();
    assert!(sent.get("session_id").is_none());
    assert!(sent.get("target").is_none());
    assert!(sent.get("magic_link").is_none());
    assert!(!sent_json.contains("ws://"));
    assert!(!sent_json.contains("wss://"));
    let read = call(json!({"action":"get","session_id":created["session_id"],"since":0}));
    assert_eq!(read["last_ai_message"], "fictional result");
    assert_eq!(read["last_seq"], 42);
    assert_eq!(
        read["stage"],
        "会话已结束并附有最终回复正文，请仅以 last_ai_message 为准汇报。"
    );
    let history = call(json!({
        "action":"history","session_id":created["session_id"],"page":1,"size":200
    }));
    assert_eq!(history["total"], 1);
    assert_eq!(history["messages"][0]["seq"], 1);
    call(json!({
        "action":"bind","task_id":record.id,"session_id":created["session_id"],
        "conclusion":"fictional result"
    }));
    let answered =
        call(json!({"action":"answer","magic_link":ws_url.clone(),"text":"fictional answer"}));
    assert_eq!(answered["answered"], true);
    assert_eq!(
        answered["stage"],
        "回复已由服务端受理，AIDE 将继续执行，尚未产出最终结果，需用 get 查询。"
    );
    let answered_json = answered.to_string();
    assert!(answered.get("session_id").is_none());
    assert!(answered.get("target").is_none());
    assert!(answered.get("magic_link").is_none());
    assert!(!answered_json.contains("ws://"));
    assert!(!answered_json.contains("wss://"));

    let stopped = call(json!({"action":"stop","magic_link":ws_url.clone()}));
    assert_eq!(stopped["stopped"], true);
    assert_eq!(
        stopped["stage"],
        "停止请求已发给服务端受理，尚未回读确认会话已完全停止，需用 get 确认状态。"
    );
    let stopped_json = stopped.to_string();
    assert!(stopped.get("session_id").is_none());
    assert!(stopped.get("target").is_none());
    assert!(stopped.get("magic_link").is_none());
    assert!(!stopped_json.contains("ws://"));
    assert!(!stopped_json.contains("wss://"));
    assert_eq!(calls.len(), 9);
    assert!(calls
        .iter()
        .all(|request| request["toolName"] == "rumi_aide"));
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
async fn aide_create_session_sends_scenario_and_portfolio_version() {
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
    assert_eq!(
        created.magic_link.as_deref(),
        Some("ws://127.0.0.1:1/fictional")
    );
    assert_eq!(created.extra["status"], "CREATED");
    let (path, _, body) = gateway.request().await;
    assert_eq!(path, "/v3/max/orca/public/session/createSession");
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({
            "request": {
                "workspaceCode":"fictional-workspace",
                "scenario":"code",
                "portfolioVersionCode":"PVC_fictional_version",
                "title":"Fictional Session"
            },
            "context": {"tenantCode":"fictional-tenant"}
        })
    );
}

#[tokio::test]
async fn aide_create_session_accepts_nested_session_shape_and_wss_link() {
    let fixture = Fixture::new();
    let gateway = Gateway::new(
        StatusCode::OK,
        r#"{"code":1,"data":{"result":{"session":{"sessionId":"fictional-session","wsMagicLink":"wss://example.test/fictional","status":"IDLE"}}}}"#,
        Duration::ZERO,
    )
    .await;
    let created = fixture
        .client(&gateway.url)
        .create_session("Fictional Session")
        .await
        .unwrap();
    assert_eq!(created.session_id, "fictional-session");
    assert_eq!(
        created.magic_link.as_deref(),
        Some("wss://example.test/fictional")
    );
    assert_eq!(created.extra["status"], "IDLE");
}

#[tokio::test]
async fn aide_create_session_accepts_snake_case_shape() {
    let fixture = Fixture::new();
    let gateway = Gateway::new(
        StatusCode::OK,
        r#"{"code":1,"data":{"session_id":"fictional-session","magic_link":"wss://example.test/fictional","status":"IDLE"}}"#,
        Duration::ZERO,
    )
    .await;
    let created = fixture
        .client(&gateway.url)
        .create_session("Fictional Session")
        .await
        .unwrap();
    assert_eq!(created.session_id, "fictional-session");
    assert_eq!(
        created.magic_link.as_deref(),
        Some("wss://example.test/fictional")
    );
    assert_eq!(created.extra["status"], "IDLE");
}

#[tokio::test]
async fn aide_create_session_accepts_split_session_and_open_link() {
    let fixture = Fixture::new();
    let gateway = Gateway::new(
        StatusCode::OK,
        r#"{"code":1,"data":{"session":{"sessionId":"fictional-session"},"open":"wss://example.test/fictional"}}"#,
        Duration::ZERO,
    )
    .await;
    let created = fixture
        .client(&gateway.url)
        .create_session("Fictional Session")
        .await
        .unwrap();
    assert_eq!(created.session_id, "fictional-session");
    assert_eq!(
        created.magic_link.as_deref(),
        Some("wss://example.test/fictional")
    );
}

#[tokio::test]
async fn aide_create_session_accepts_open_link_outside_data() {
    let fixture = Fixture::new();
    let gateway = Gateway::new(
        StatusCode::OK,
        r#"{"code":1,"open":"wss://example.test/fictional","data":{"session":{"sessionId":"fictional-session"}}}"#,
        Duration::ZERO,
    )
    .await;
    let created = fixture
        .client(&gateway.url)
        .create_session("Fictional Session")
        .await
        .unwrap();
    assert_eq!(created.session_id, "fictional-session");
    assert_eq!(
        created.magic_link.as_deref(),
        Some("wss://example.test/fictional")
    );
}

#[tokio::test]
async fn aide_create_session_accepts_unknown_field_ws_link_shape() {
    let fixture = Fixture::new();
    let gateway = Gateway::new(
        StatusCode::OK,
        r#"{"code":1,"data":{"session":{"sessionId":"fictional-session"},"transport":{"sendSocket":"wss://example.test/fictional","type":"ws"}}}"#,
        Duration::ZERO,
    )
    .await;
    let created = fixture
        .client(&gateway.url)
        .create_session("Fictional Session")
        .await
        .unwrap();
    assert_eq!(created.session_id, "fictional-session");
    assert_eq!(
        created.magic_link.as_deref(),
        Some("wss://example.test/fictional")
    );
}

#[tokio::test]
async fn aide_create_session_ignores_non_ws_url_when_falling_back() {
    let fixture = Fixture::new();
    let gateway = Gateway::new(
        StatusCode::OK,
        r#"{"code":1,"data":{"session":{"sessionId":"fictional-session"},"docs":"https://example.test/help"}}"#,
        Duration::ZERO,
    )
    .await;
    let created = fixture
        .client(&gateway.url)
        .create_session("Fictional Session")
        .await
        .unwrap();
    assert_eq!(created.session_id, "fictional-session");
    assert_eq!(created.magic_link, None);
}

#[tokio::test]
async fn aide_create_session_accepts_missing_magic_link() {
    let fixture = Fixture::new();
    let gateway = Gateway::new(
        StatusCode::OK,
        r#"{"code":1,"data":{"session":{"sessionId":"fictional-session"}}}"#,
        Duration::ZERO,
    )
    .await;
    let created = fixture
        .client(&gateway.url)
        .create_session("Fictional Session")
        .await
        .unwrap();
    assert_eq!(created.session_id, "fictional-session");
    assert_eq!(created.magic_link, None);
}

#[tokio::test]
async fn aide_create_session_uses_configured_pvc_without_listing() {
    let fixture = Fixture::new();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let router = Router::new().route(
        "/v3/max/orca/public/session/:method",
        post(|uri: OriginalUri, body: Bytes| async move {
            let path = uri.0.path().to_string();
            if path.ends_with("/listWorkspaceSessions") {
                panic!("create with configured PVC must not call listWorkspaceSessions");
            }
            assert!(path.ends_with("/createSession"));
            let req: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(
                req["request"]["portfolioVersionCode"],
                "PVC_fictional_version"
            );
            axum::Json(json!({"code":1,"data":{"sessionId":"fictional-session"}}))
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    fixture
        .client(&url)
        .create_session("Fictional Session")
        .await
        .unwrap();
    server.abort();
}

#[tokio::test]
async fn aide_create_session_resolves_pvc_from_list_then_creates() {
    let fixture = Fixture::new();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let router = Router::new().route(
        "/v3/max/orca/public/session/:method",
        post(|uri: OriginalUri, body: Bytes| async move {
            let path = uri.0.path().to_string();
            if path.ends_with("/listWorkspaceSessions") {
                return axum::Json(json!({
                    "code":1,
                    "data":{
                        "sessions":[
                            {"sessionId":"s1","scenario":"chat","portfolioVersionCode":"PVC_chat","lastActiveAt":999},
                            {"sessionId":"s2","scenario":"code","portfolioVersionCode":"PVC_old","lastActiveAt":100},
                            {"sessionId":"s3","scenario":"code","portfolioVersionCode":"PVC_new","lastActiveAt":200}
                        ],
                        "total":3
                    }
                }));
            }
            assert!(path.ends_with("/createSession"));
            let req: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(req["request"]["scenario"], "code");
            assert_eq!(req["request"]["portfolioVersionCode"], "PVC_new");
            axum::Json(json!({"code":1,"data":{"sessionId":"fictional-session"}}))
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    fixture
        .client_without_pvc(&url)
        .create_session("Fictional Session")
        .await
        .unwrap();
    server.abort();
}

#[tokio::test]
async fn aide_create_session_reports_missing_resolved_pvc_without_create_request() {
    let fixture = Fixture::new();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let router = Router::new().route(
        "/v3/max/orca/public/session/:method",
        post(|uri: OriginalUri| async move {
            let path = uri.0.path().to_string();
            if path.ends_with("/createSession") {
                panic!("missing resolved PVC must not call createSession");
            }
            assert!(path.ends_with("/listWorkspaceSessions"));
            axum::Json(json!({
                "code":1,
                "data":{"sessions":[{"sessionId":"s1","scenario":"code"}],"total":1}
            }))
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let error = fixture
        .client_without_pvc(&url)
        .create_session("Fictional Session")
        .await
        .unwrap_err();
    server.abort();
    assert_eq!(
        error,
        Error::InvalidRequest("cannot resolve portfolioVersionCode from config or session list")
    );
}

#[tokio::test]
async fn aide_create_session_reports_invalid_response_shape() {
    let fixture = Fixture::new();
    let gateway = Gateway::new(
        StatusCode::OK,
        r#"{"code":1,"data":{"result":{"payload":{"unexpected":"shape"}}}}"#,
        Duration::ZERO,
    )
    .await;
    let error = fixture
        .client(&gateway.url)
        .create_session("Fictional Session")
        .await
        .unwrap_err();
    assert_eq!(error, Error::Response);
}

#[tokio::test]
async fn aide_websocket_writes_prompt_answer_and_interrupt() {
    let fixture = Fixture::new();
    let mut prompt = WsGateway::new().await;
    fixture
        .client("https://aide.invalid")
        .send_prompt_with_magic_link(&prompt.url, "fictional prompt")
        .await
        .unwrap();
    let prompt_frame = prompt.frame().await;
    assert_eq!(prompt_frame["kind"], "request");
    assert_eq!(prompt_frame["payload"]["type"], "chat:prompt");
    assert_eq!(
        prompt_frame["payload"]["payload"]["message_content"][0]["displayText"],
        "fictional prompt"
    );

    let mut answer = WsGateway::new().await;
    fixture
        .client("https://aide.invalid")
        .send_answer_with_magic_link(&answer.url, "fictional answer")
        .await
        .unwrap();
    let answer_frame = answer.frame().await;
    assert_eq!(answer_frame["kind"], "request");
    assert_eq!(answer_frame["payload"]["type"], "chat:answer");
    assert_eq!(
        answer_frame["payload"]["payload"]["message_content"][0]["answer"],
        "fictional answer"
    );

    let mut stop = WsGateway::new().await;
    fixture
        .client("https://aide.invalid")
        .interrupt_with_magic_link(&stop.url)
        .await
        .unwrap();
    let stop_frame = stop.frame().await;
    assert_eq!(stop_frame["kind"], "request");
    assert_eq!(stop_frame["payload"]["type"], "chat:interrupt");
    assert!(prompt_frame["payload"]["payload"]["timestamp"]
        .as_u64()
        .is_some_and(|value| value > 0));
}

#[tokio::test]
async fn aide_websocket_send_fails_on_timeout_without_downlink() {
    let fixture = Fixture::new();
    let mut ws = WsGateway::with_reply_mode(WsReplyMode::Sleep(Duration::from_secs(12))).await;
    let error = fixture
        .client("https://aide.invalid")
        .send_prompt_with_magic_link(&ws.url, "fictional prompt")
        .await
        .unwrap_err();
    assert_eq!(error, Error::Timeout);
    assert_eq!(ws.frame().await["payload"]["type"], "chat:prompt");
}

#[tokio::test]
async fn aide_websocket_send_fails_on_matching_response_error() {
    let fixture = Fixture::new();
    let ws = WsGateway::with_reply_mode(WsReplyMode::Reject).await;
    let error = fixture
        .client("https://aide.invalid")
        .send_prompt_with_magic_link(&ws.url, "fictional prompt")
        .await
        .unwrap_err();
    assert_eq!(error, Error::Rejected("send rejected (ML4101)".to_string()));
}

#[tokio::test]
async fn aide_websocket_send_ignores_unrelated_first_frame() {
    let fixture = Fixture::new();
    let ws =
        WsGateway::with_reply_mode(WsReplyMode::UnrelatedThenAck(Duration::from_millis(300))).await;
    let started = std::time::Instant::now();
    fixture
        .client("https://aide.invalid")
        .send_prompt_with_magic_link(&ws.url, "fictional prompt")
        .await
        .unwrap();
    assert!(started.elapsed() >= Duration::from_millis(250));
}

#[test]
fn aide_workspace_magic_link_url_uses_wss_workspace_path() {
    let fixture = Fixture::new();
    let client = fixture.client("https://api.example.test");
    let url = client.workspace_magic_link_url().unwrap();
    assert_eq!(url.scheme(), "wss");
    assert_eq!(
        url.as_str(),
        "wss://api.example.test/v3/max/magic-link/ws/workspaces/fictional-workspace"
    );
}

#[test]
fn aide_pick_portfolio_version_prefers_code_and_recent_activity() {
    let sessions = vec![
        Session {
            session_id: "s1".into(),
            title: None,
            status: None,
            extra: serde_json::from_value(json!({
                "scenario":"chat",
                "portfolioVersionCode":"PVC_chat",
                "lastActiveAt":999
            }))
            .unwrap(),
        },
        Session {
            session_id: "s2".into(),
            title: None,
            status: None,
            extra: serde_json::from_value(json!({
                "scenario":"code",
                "portfolioVersionCode":"PVC_code_old",
                "lastActiveAt":100
            }))
            .unwrap(),
        },
        Session {
            session_id: "s3".into(),
            title: None,
            status: None,
            extra: serde_json::from_value(json!({
                "scenario":"code",
                "portfolioVersionCode":"PVC_code_new",
                "lastActiveAt":200
            }))
            .unwrap(),
        },
    ];
    assert_eq!(
        pick_portfolio_version_from_sessions(&sessions).as_deref(),
        Some("PVC_code_new")
    );
}

#[test]
fn aide_pick_portfolio_version_falls_back_to_created_at_then_order() {
    let sessions = vec![
        Session {
            session_id: "s1".into(),
            title: None,
            status: None,
            extra: serde_json::from_value(json!({
                "scenario":"code",
                "portfolioVersionCode":"PVC_first"
            }))
            .unwrap(),
        },
        Session {
            session_id: "s2".into(),
            title: None,
            status: None,
            extra: serde_json::from_value(json!({
                "scenario":"code",
                "portfolioVersionCode":"PVC_created_recent",
                "createdAt":20
            }))
            .unwrap(),
        },
        Session {
            session_id: "s3".into(),
            title: None,
            status: None,
            extra: serde_json::from_value(json!({
                "scenario":"code",
                "portfolioVersionCode":"PVC_created_old",
                "createdAt":10
            }))
            .unwrap(),
        },
    ];
    assert_eq!(
        pick_portfolio_version_from_sessions(&sessions).as_deref(),
        Some("PVC_created_recent")
    );

    let without_timestamps = vec![
        Session {
            session_id: "s4".into(),
            title: None,
            status: None,
            extra: serde_json::from_value(json!({
                "scenario":"code",
                "portfolioVersionCode":"PVC_order_first"
            }))
            .unwrap(),
        },
        Session {
            session_id: "s5".into(),
            title: None,
            status: None,
            extra: serde_json::from_value(json!({
                "scenario":"code",
                "portfolioVersionCode":"PVC_order_second"
            }))
            .unwrap(),
        },
    ];
    assert_eq!(
        pick_portfolio_version_from_sessions(&without_timestamps).as_deref(),
        Some("PVC_order_first")
    );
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

#[test]
fn aide_rustls_provider_init_is_reentrant() {
    crate::init_rustls_crypto_provider();
    crate::init_rustls_crypto_provider();
}

fn fictional_pending_question() -> Value {
    json!({
        "type": "ai_question",
        "event_id": "EVENT-fictional-question",
        "timestamp": 20,
        "questions": [{
            "id": "call_fictional",
            "name": "计划交付包是否通过？",
            "type": "single",
            "allow_custom": true,
            "custom_option": {"placeholder":"请输入你的回答…","value":""},
            "options": [
                {"label":"通过","value":"通过","description":"fictional"},
                {"label":"跳过","value":"跳过","description":"fictional"}
            ]
        }]
    })
}

#[test]
fn aide_answer_items_use_server_question_id_and_option_value() {
    let items = answer_items(&fictional_pending_question(), " 通过 ").unwrap();
    assert_eq!(
        items,
        vec![json!({
            "type":"ai_question","question_id":"call_fictional","answer":"通过"
        })]
    );
}

#[test]
fn aide_answer_items_translate_option_label_to_value() {
    let question = json!({
        "type":"ai_question","timestamp":20,
        "questions":[{"id":"call_fictional","type":"single","options":[
            {"label":"通过","value":"approve"},
            {"label":"跳过","value":"skip"}
        ]}]
    });
    let items = answer_items(&question, "跳过").unwrap();
    assert_eq!(items[0]["question_id"], "call_fictional");
    assert_eq!(items[0]["answer"], "skip");
}

#[test]
fn aide_answer_items_join_multiple_choices_with_semicolon() {
    let question = json!({
        "type":"ai_question","timestamp":20,
        "questions":[{"id":"call_fictional","type":"multiple","options":[
            {"label":"A","value":"A"},{"label":"B","value":"B"}
        ]}]
    });
    let items = answer_items(&question, "A; B").unwrap();
    assert_eq!(items[0]["answer"], "A; B");
}

#[test]
fn aide_answer_items_reject_unmatched_choice_when_custom_is_closed() {
    let question = json!({
        "type":"ai_question","timestamp":20,
        "questions":[{"id":"call_fictional","type":"single","options":[
            {"label":"通过","value":"通过"},{"label":"跳过","value":"跳过"}
        ]}]
    });
    let error = answer_items(&question, "看着还行").unwrap_err();
    let Error::Rejected(message) = error else {
        panic!("expected rejection");
    };
    assert!(message.contains("通过 / 跳过"), "{message}");
}

#[test]
fn aide_answer_items_keep_custom_text_when_option_allows_it() {
    let items = answer_items(&fictional_pending_question(), "先不推进，等我确认预算").unwrap();
    assert_eq!(items[0]["answer"], "先不推进，等我确认预算");
}

#[test]
fn aide_pending_question_skips_answered_and_advanced_turns() {
    let mut answered = fictional_pending_question();
    answered["answers"] = json!([{"question_id":"call_fictional","answer":"通过"}]);
    assert!(newest_pending_question(&[answered]).is_none());

    let advanced = vec![
        fictional_pending_question(),
        json!({"type":"ai_message","message":"继续执行","timestamp":30}),
    ];
    assert!(newest_pending_question(&advanced).is_none());

    let waiting = vec![
        fictional_pending_question(),
        json!({"type":"status_bar","status":"done","timestamp":30}),
        json!({"type":"think","timestamp":31}),
    ];
    assert_eq!(
        newest_pending_question(&waiting).unwrap()["questions"][0]["id"],
        "call_fictional"
    );
}

#[tokio::test]
async fn aide_answer_resolves_question_id_before_sending() {
    let fixture = Fixture::new();
    let mut ws = WsGateway::new().await;
    let question = fictional_pending_question();
    let router = Router::new().route(
        "/v3/max/orca/public/session/:method",
        post(move |uri: OriginalUri, body: Bytes| {
            let question = question.clone();
            async move {
                let request: Value = serde_json::from_slice(&body).unwrap();
                let data = if uri.0.path().ends_with("/listWorkspaceSessions") {
                    assert_eq!(request["request"]["sessionIds"], json!(["fictional-session"]));
                    json!({"sessions":[{"sessionId":"fictional-session","status":"AWAITING_INPUT"}],"total":1})
                } else {
                    assert!(uri.0.path().ends_with("/getChatMessageHistory"), "{:?}", uri.0);
                    assert_eq!(request["request"]["sessionId"], "fictional-session");
                    json!({"messages":[{"content":{"type":"chat:msg","payload":[{"event":question}]}}],"total":1})
                };
                axum::Json(json!({"code":1,"data":data}))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = fixture.client(&format!("http://{}", listener.local_addr().unwrap()));
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let magic_link = format!("{}?session_id=fictional-session", ws.url);
    client
        .send_answer_with_magic_link(&magic_link, "通过")
        .await
        .unwrap();
    let frame = ws.frame().await;
    server.abort();
    assert_eq!(frame["payload"]["type"], "chat:answer");
    let content = &frame["payload"]["payload"]["message_content"][0];
    assert_eq!(content["type"], "ai_question");
    assert_eq!(content["question_id"], "call_fictional");
    assert_eq!(content["answer"], "通过");
}

#[tokio::test]
async fn aide_answer_refuses_when_session_is_not_waiting() {
    let fixture = Fixture::new();
    let router = Router::new().route(
        "/v3/max/orca/public/session/:method",
        post(move |uri: OriginalUri| async move {
            assert!(
                uri.0.path().ends_with("/listWorkspaceSessions"),
                "{:?}",
                uri.0
            );
            axum::Json(json!({"code":1,"data":{
                "sessions":[{"sessionId":"fictional-session","status":"IDLE"}],"total":1
            }}))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = fixture.client(&format!("http://{}", listener.local_addr().unwrap()));
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let error = client
        .send_answer("fictional-session", "通过")
        .await
        .unwrap_err();
    server.abort();
    let Error::Rejected(message) = error else {
        panic!("expected rejection");
    };
    assert!(message.contains("没有待回答的选项提问"), "{message}");
}

/// 实网端到端：需要一个正停在 AWAITING_INPUT 的真实会话。
/// 用法：RUMI_LIVE_SESSION_ID=SES_xxx RUMI_LIVE_ANSWER=通过 \
///   cargo test --lib aide::tests::aide_live_answer -- --ignored --nocapture
#[tokio::test]
#[ignore = "touches the real AIDE service; needs RUMI_LIVE_SESSION_ID"]
async fn aide_live_answer() {
    let session_id = std::env::var("RUMI_LIVE_SESSION_ID").expect("RUMI_LIVE_SESSION_ID");
    let text = std::env::var("RUMI_LIVE_ANSWER").unwrap_or_else(|_| "通过".to_owned());
    let client = Client::configured().unwrap();
    let items = client
        .pending_answer_items(&session_id, &text)
        .await
        .unwrap();
    println!("resolved message_content = {}", json!(items));
    client.send_answer(&session_id, &text).await.unwrap();
    println!("answered {session_id} with {}", json!(items));
}

/// 实网：给真实会话发一条提示，用来复现/确认发送通道。
/// 用法：RUMI_LIVE_SESSION_ID=SES_xxx RUMI_LIVE_PROMPT='...' \
///   cargo test --lib aide::tests::aide_live_send -- --ignored --nocapture
#[tokio::test]
#[ignore = "touches the real AIDE service; needs RUMI_LIVE_SESSION_ID"]
async fn aide_live_send() {
    let session_id = std::env::var("RUMI_LIVE_SESSION_ID").expect("RUMI_LIVE_SESSION_ID");
    let prompt = std::env::var("RUMI_LIVE_PROMPT").expect("RUMI_LIVE_PROMPT");
    let client = Client::configured().unwrap();
    match client.send_prompt(&session_id, &prompt).await {
        Ok(()) => println!("sent prompt to {session_id}"),
        Err(error) => println!("send failed: {error}"),
    }
}

/// 取自真实会话 SES_2127596848293220352 的 ai_question 事件形状（正文已截短）。
#[test]
fn aide_answer_items_work_on_real_server_question_event() {
    let question = json!({
        "event_id":"EVENT-9b5ab758-0878-4b5a-aeb5-bfc297b22bff","timestamp":1796125991086i64,
        "type":"ai_question",
        "questions":[{
            "allow_custom":true,
            "custom_option":{"placeholder":"请输入你的回答…","value":""},
            "id":"call_bb977638254b448ea6f50a11",
            "name":"计划交付包：是否通过？",
            "options":[
                {"description":"计划通过","label":"通过","value":"通过"},
                {"description":"跳过审核","label":"跳过","value":"跳过"},
                {"description":"退回计划","label":"不通过","value":"不通过"}
            ],
            "type":"single"
        }]
    });
    let events = vec![question];
    let pending = newest_pending_question(&events).unwrap();
    let items = answer_items(pending, "跳过").unwrap();
    assert_eq!(
        items,
        vec![json!({
            "type":"ai_question",
            "question_id":"call_bb977638254b448ea6f50a11",
            "answer":"跳过"
        })]
    );
}
