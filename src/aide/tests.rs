use super::*;
use axum::{body::Bytes, extract::OriginalUri, http::StatusCode, routing::post, Router};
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
}
