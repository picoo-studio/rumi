use super::super::types::HUB_CHAT_HOST;
use super::*;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};

/// 临时数据目录造一个 hub：不碰 `~/.rumi`。`scheduling` 置真，拦住真去拉起执行。
fn scratch_inner(tag: &str) -> Inner {
    let dir = std::env::temp_dir().join(format!("rumi-relay-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("建临时目录");
    let (local_job_tx, _local_job_rx) = tokio::sync::mpsc::unbounded_channel();
    Inner {
        chat_epoch: "test-epoch".into(),
        chat_receipts: HashMap::new(),
        pending_room_mentions: HashMap::new(),
        pending_executor_actions: HashMap::new(),
        token: String::new(),
        clients: HashMap::new(),
        silent: HashSet::new(),
        seats: HashMap::new(),
        seat_gen: 0,
        device_probes: HashMap::new(),
        local_device: None,
        freshness_sent: HashSet::new(),
        draining_runners: HashSet::new(),
        toolless_seats: HashMap::new(),
        agents: HashSet::new(),
        editor: Some("smc".into()),
        editors: HashSet::new(),
        room: VecDeque::new(),
        dms: HashMap::new(),
        contexts: HashMap::new(),
        legacy_review_receipts: HashMap::new(),
        jobs: HashMap::new(),
        mcp_configs: HashMap::new(),
        scheduling: true,
        task_publication_pending: std::cell::Cell::new(false),
        task_subscribers: HashSet::new(),
        packed_task_subscribers: HashSet::new(),
        cron_subscribers: HashSet::new(),
        turn_chunk_seq: HashMap::new(),
        local_job_tx,
        local_job_cancels: HashMap::new(),
        mulling: HashMap::new(),
        loop_slots: std::sync::Arc::new(tokio::sync::Semaphore::new(4)),
        loop_backlog: std::sync::Arc::new(tokio::sync::Semaphore::new(64)),
        loop_subscribers: HashSet::new(),
        followups: HashMap::new(),
        data: dir,
        seq: 1,
        machine: Vec::new(),
        last_prune_ms: 0,
        cron_deferred: HashMap::new(),
    }
}

fn room_ask(id: &str, text: &str) -> ClientMsg {
    ClientMsg::Say {
        text: text.into(),
        ask: true,
        runner: Some(RUMI.into()),
        id: id.into(),
    }
}

#[tokio::test]
async fn room_executor_action_requires_owner_confirmation_and_commits_once() {
    let mut hub = scratch_inner("executor-action");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    hub.local_job_tx = tx;
    let executor = hub.data.join("executors/bridge");
    std::fs::create_dir_all(&executor).unwrap();
    let calls = hub.data.join("calls");
    let script = hub.data.join("adapter.sh");
    std::fs::write(
        &script,
        r#"set -eu
request=$(/bin/cat)
case "$request" in
  *'"phase":"prepare"'*) printf '%s' '{"preview":{"text":"hello"},"draft":{"text":"hello","target":"resolved"}}' ;;
  *'"phase":"commit"'*) printf '%s' "$request" >> "$1"; printf '%s' '{"message_id":"fixture"}' ;;
  *) exit 1 ;;
esac
"#,
    )
    .unwrap();
    let argv = vec![
        "/bin/sh".into(),
        script.display().to_string(),
        calls.display().to_string(),
    ];
    std::fs::write(
        executor.join("executor.json"),
        json!({"id":"bridge","actions":{"send":{"description":"Send a message","command":argv}}})
            .to_string(),
    )
    .unwrap();
    let permissions = hub.data.join("rumi.config.json");
    std::fs::write(
        &permissions,
        r#"{"permissions":{"allow":["executor_action/bridge/send"]}}"#,
    )
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let key = hub.data.join("test.key");
    std::fs::write(&key, "mock-key").unwrap();
    std::fs::write(
        hub.data.join("llm.json"),
        json!({"url":format!("http://{}/v1/chat/completions",listener.local_addr().unwrap()),"key_file":key,"enable_rig_loop":false}).to_string(),
    )
    .unwrap();
    let server = tokio::spawn(async move {
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(|axum::Json(body): axum::Json<Value>| async move {
                let prompt: Value =
                    serde_json::from_str(body["messages"][1]["content"].as_str().unwrap()).unwrap();
                assert_eq!(prompt["executor_actions"], json!({"send":"Send a message"}));
                axum::Json(json!({"choices":[{"message":{"content":
                    r#"{"kind":"write","action":"send","arguments":{"text":"hello"}}"#
                }}]}))
            }),
        );
        axum::serve(listener, app).await.unwrap();
    });

    hub.on_client(
        "smc",
        room_ask("chat-v1-test-epoch-write", "@bridge please send hello"),
    );
    hub.on_local_job_event(next_local_event(&mut rx).await);
    let code = hub.pending_executor_actions.keys().next().unwrap().clone();
    assert!(!calls.exists(), "preparing is not committing");
    let confirmation = format!("@bridge confirm-{code}");
    let click = ClientMsg::ExecutorActionConfirm {
        confirmation_id: code.clone(),
    };
    hub.on_client("guest", click.clone());
    assert!(rx.try_recv().is_err());
    assert!(!calls.exists());
    assert!(hub.pending_executor_actions.contains_key(&code));

    hub.on_client("smc", click.clone());
    hub.on_client("smc", click);
    hub.on_local_job_event(next_local_event(&mut rx).await);
    let sent = std::fs::read(&calls).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&sent).unwrap(),
        json!({"phase":"commit","confirmation_id":code,"draft":{"text":"hello","target":"resolved"}})
    );
    hub.on_client(
        "smc",
        room_ask("chat-v1-test-epoch-repeated-confirm", &confirmation),
    );
    hub.on_local_job_event(next_local_event(&mut rx).await);
    assert_eq!(std::fs::read(&calls).unwrap(), sent);

    hub.on_client(
        "smc",
        room_ask(
            "chat-v1-test-epoch-write-again",
            "@bridge please send hello",
        ),
    );
    hub.on_local_job_event(next_local_event(&mut rx).await);
    let revoked = hub.pending_executor_actions.keys().next().unwrap().clone();
    std::fs::write(&permissions, r#"{"allow":[]}"#).unwrap();
    hub.on_client(
        "smc",
        ClientMsg::ExecutorActionConfirm {
            confirmation_id: revoked,
        },
    );
    hub.on_local_job_event(next_local_event(&mut rx).await);
    assert_eq!(std::fs::read(&calls).unwrap(), sent);
    assert!(hub.jobs.is_empty());
    assert!(crate::ledger::task::list(&hub.data).is_empty());

    server.abort();
    std::fs::remove_dir_all(&hub.data).unwrap();
}

async fn next_local_event(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<LocalJobEvent>,
) -> LocalJobEvent {
    tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap()
}

#[test]
fn retired_session_commands_are_rejected_before_chat_or_job_creation() {
    let mut hub = scratch_inner("retired-session-commands");
    let sender = Outbox::new();
    hub.clients.insert("smc".into(), sender.clone());
    for (id, message) in [
        (
            "chat-v1-old-task",
            room_ask("chat-v1-old-task", "!rumi task card-123"),
        ),
        (
            "chat-v1-old-executor",
            ClientMsg::Dm {
                id: "chat-v1-old-executor".into(),
                to: RUMI.into(),
                text: "!rumi executor list".into(),
                ask: true,
            },
        ),
        (
            "chat-v1-old-replace",
            room_ask(
                "chat-v1-old-replace",
                "↩ smc：!rumi replace `file` `old` `new`",
            ),
        ),
        (
            "chat-v1-old-script",
            room_ask("chat-v1-old-script", "@rumi !rumi run-read health"),
        ),
    ] {
        hub.on_client("smc", message);
        assert!(
            sender.inner.lock().unwrap().q.iter().any(|item| {
                matches!(serde_json::from_slice(&item.frame[4..]),
                Ok(ServerMsg::ChatRejected { id: rejected, message })
                if rejected == id && message.contains("会话命令已移除"))
            }),
            "{id}"
        );
        assert!(hub.find_line(id).is_none());
    }
    assert!(hub.jobs.is_empty());
    assert!(crate::ledger::task::list(&hub.data).is_empty());
    std::fs::remove_dir_all(&hub.data).unwrap();
}

#[test]
fn room_mention_picker_lists_only_logical_executor_names() {
    let mut hub = scratch_inner("room-mention-picker");
    for name in ["smc", "llm", RUMI] {
        hub.clients.insert(name.into(), Outbox::new());
        hub.agents.insert(name.into());
    }
    for (id, archived) in [("configured", false), ("retired", true), ("llm", false)] {
        let dir = hub.data.join("executors").join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("executor.json"),
            serde_json::json!({"id": id, "archived": archived}).to_string(),
        )
        .unwrap();
    }
    assert!(
        matches!(hub.presence(), ServerMsg::Presence { agents, peers, backends, .. }
        if agents == ["configured", "rumi"]
            && peers.contains(&"smc".into())
            && backends.iter().any(|backend| backend.name == "smc"))
    );
    hub.on_client("smc", room_ask("chat-v1-test-epoch-1", "@llm 普通对话"));
    assert!(hub.jobs.values().any(|job| job.runner == RUMI && job.chat));
    hub.on_client("smc", room_ask("chat-v1-test-epoch-2", "@retired 不派单"));
    assert_eq!(hub.jobs.len(), 1);
    assert!(!hub
        .room
        .iter()
        .any(|entry| matches!(entry, Hist::Msg { text, .. } if text.starts_with("@retired"))));
    std::fs::remove_dir_all(&hub.data).unwrap();
}

#[tokio::test]
async fn room_mention_routes_once_then_reflects_only_on_replies() {
    verify_room_mention_transport(false).await;
    verify_room_mention_transport(true).await;
}

#[test]
fn a_group_address_routes_once_through_rumi_without_implicitly_dispatching() {
    let mut hub = scratch_inner("room-mention-group");
    let requester = Outbox::new();
    hub.clients.insert("smc".into(), requester.clone());
    for runner in ["alpha", "beta", "gamma"] {
        hub.clients.insert(runner.into(), Outbox::new());
    }
    let id = "chat-v1-test-epoch-group";
    let text = "@alpha @beta、@gamma 各自说明分工，再决定是否执行。";
    let send = || ClientMsg::Say {
        id: id.into(),
        text: text.into(),
        ask: true,
        runner: Some("alpha".into()),
    };
    hub.on_client("smc", send());
    hub.on_client("smc", send());
    let job = hub.jobs.values().next().unwrap();
    assert_eq!(hub.jobs.len(), 1);
    assert_eq!(job.runner, RUMI);
    assert_eq!(job.text, text);
    assert!(job.chat && !job.task);
    assert!(hub.pending_room_mentions.is_empty());
    assert!(crate::ledger::task::list(&hub.data).is_empty());

    let invalid = "chat-v1-test-epoch-group-unknown";
    hub.on_client("smc", room_ask(invalid, "@alpha @nobody 请查看"));
    assert!(hub.find_line(invalid).is_none());
    assert!(requester.inner.lock().unwrap().q.iter().any(|item| {
        matches!(serde_json::from_slice(&item.frame[4..]),
            Ok(ServerMsg::ChatRejected { id, message })
            if id == invalid && message.contains("nobody"))
    }));
    std::fs::remove_dir_all(&hub.data).unwrap();
}

#[tokio::test]
async fn room_mention_rejects_unusable_model_before_mcp_discovery() {
    let usable_url = "http://127.0.0.1:1/v1/chat/completions";
    for (url, rig, expected) in [
        (None, false, "Hub 未配置会话模型网关"),
        (Some("http://127.0.0.1:1/v1"), true, "llm.url 必须指向"),
        (Some("invalid-url"), false, "llm.url 不是有效的网址"),
        (Some(usable_url), true, "Hub 未配置可读的模型密钥"),
        (Some(usable_url), false, "Hub 未配置可读的模型密钥"),
    ] {
        verify_room_mention_model_preflight(url, rig, expected).await;
    }
}

async fn verify_room_mention_model_preflight(model_url: Option<&str>, rig: bool, expected: &str) {
    let mut hub = scratch_inner("unusable-mention-model");
    let (tx, mut rx) = mpsc::unbounded_channel();
    hub.local_job_tx = tx;
    let sender = Outbox::new();
    hub.clients.insert("smc".into(), sender.clone());
    let dir = hub.data.join("executors/reviewer");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("executor.json"),
        r#"{"id":"reviewer","local":true}"#,
    )
    .unwrap();
    std::fs::write(
        hub.data.join("rumi.config.json"),
        r#"{"permissions":{"allow":["mcp/reviewer/list_sessions"]}}"#,
    )
    .unwrap();
    if let Some(model_url) = model_url {
        std::fs::write(
            hub.data.join("llm.json"),
            json!({
                "url": model_url,
                "key_file": hub.data.join("missing.key"),
                "enable_rig_loop": rig
            })
            .to_string(),
        )
        .unwrap();
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    std::fs::write(
        hub.data.join("mcp.json"),
        json!({"mcpServers":{"reviewer":{"url":url}}}).to_string(),
    )
    .unwrap();

    let id = "chat-v1-test-epoch-missing-model";
    hub.on_client("smc", room_ask(id, "@reviewer list"));
    let event = tokio::select! {
        biased;
        connection = listener.accept() => panic!("unexpected MCP connection: {connection:?}"),
        event = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv()) => {
            event.unwrap().unwrap()
        }
    };
    hub.on_local_job_event(event);
    assert!(sender.inner.lock().unwrap().q.iter().any(|item| matches!(
        serde_json::from_slice::<ServerMsg>(&item.frame[4..]),
        Ok(ServerMsg::Prog { job_id, phase: Phase::Error, text, .. })
        if job_id == id && text.contains(expected)
    )));
    assert!(hub.jobs.is_empty());
    assert!(crate::ledger::task::list(&hub.data).is_empty());
    std::fs::remove_dir_all(&hub.data).unwrap();
}

async fn verify_room_mention_transport(rig: bool) {
    let table_result = || {
        json!({
            "page": 4, "total": 32, "records": [
                {"title":"订单|桌台\n下一行","status":"IDLE","id":"REF_123"},
                {"status":"RUNNING","id":"REF_456"}
            ],
        })
    };
    let mut hub = scratch_inner(if rig { "rig-mention" } else { "http-mention" });
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    hub.local_job_tx = tx;
    let sender = Outbox::new();
    hub.clients.insert("smc".into(), sender.clone());
    let dir = hub.data.join("executors/reviewer");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("executor.json"),
        r#"{"id":"reviewer","local":true,"usage":"查询评审会话走已授权的工具，不发起评审。"}"#,
    )
    .unwrap();
    std::fs::write(dir.join("duty.md"), "维护评审会话，按页查询。").unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    let key = hub.data.join("test.key");
    std::fs::write(&key, "mock-key").unwrap();
    if !rig {
        std::fs::write(hub.data.join("rumi.key"), r#"{"llm":"hub-scoped-key"}"#).unwrap();
    }
    std::fs::write(
        hub.data.join("llm.json"),
        json!({"url":url,"key_file":key,"enable_rig_loop":rig,"model_routing":{"session":"session-model"}}).to_string(),
    )
    .unwrap();
    let (requests, mut calls) = mpsc::unbounded_channel();
    let (tool_calls, mut observed_tools) = mpsc::unbounded_channel();
    let app = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move |headers: axum::http::HeaderMap, axum::Json(body): axum::Json<Value>| {
            let expected = if rig { "Bearer mock-key" } else { "Bearer hub-scoped-key" };
            assert_eq!(headers[axum::http::header::AUTHORIZATION], expected);
            let requests = requests.clone();
            async move {
                let (reply, response) = tokio::sync::oneshot::channel::<String>();
                requests.send((body, reply)).unwrap();
                axum::Json(json!({
                    "id":"test","object":"chat.completion","created":1,"model":"session-model",
                    "choices":[{"index":0,"finish_reason":"stop",
                        "message":{"role":"assistant","content":response.await.unwrap()}}]
                }))
            }
        }),
    ).route("/mcp/:server", axum::routing::post(move |axum::extract::Path(server): axum::extract::Path<String>, axum::Json(body): axum::Json<Value>| {
        let tool_calls = tool_calls.clone();
        async move {
            use axum::response::IntoResponse;
            let result = match body["method"].as_str().unwrap_or_default() {
                "initialize" => json!({
                    "protocolVersion":body["params"]["protocolVersion"],
                    "capabilities":{"tools":{}}, "serverInfo":{"name":"fixture","version":"1"}
                }),
                "notifications/initialized" => return axum::http::StatusCode::ACCEPTED.into_response(),
                "tools/list" => json!({"tools":[
                    {"name":"list_sessions","description":"按页查询评审会话",
                     "annotations":{"readOnlyHint":true,"destructiveHint":false},
                     "inputSchema":{"type":"object","properties":{"page":{"type":"integer"}}}},
                    {"name":"write_session","description":"写评审会话",
                     "inputSchema":{"type":"object"}},
                    {"name":"other_read","description":"另一个只读工具",
                     "annotations":{"readOnlyHint":true},
                     "inputSchema":{"type":"object"}}
                ]}),
                "tools/call" => {
                    tool_calls.send((server, body["params"].clone())).unwrap();
                    match body["params"]["arguments"]["page"].as_u64() {
                        Some(2) => json!({"content":[{"type":"text","text":format!("上游暂不可用{}错误尾", "界".repeat(301))}],"isError":true}),
                        Some(3) => json!({"content":[{"type":"text","text":format!("{}尾", "界".repeat(12_000))}],"isError":false}),
                        Some(4) => json!({"content":[],"structuredContent":table_result(),"isError":false}),
                        _ => json!({"content":[{"type":"text","text":format!("第 1 页：评审会话甲{}页尾", "界".repeat(4_001))}],"isError":false}),
                    }
                }
                _ => panic!("unexpected MCP method"),
            };
            axum::Json(json!({"jsonrpc":"2.0","id":body["id"],"result":result})).into_response()
        }
    }));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let image = Image {
        mime_type: "image/png".into(),
        data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR4nGNgAAAAAgABSK+kcQAAAABJRU5ErkJggg==".into(),
    };

    let cases = [
        ("hey", r#"{"kind":"reply","text":"Hey!"}"#),
        (
            "照刚才的来",
            r#"{"kind":"reply","text":"已派给执行器，任务已开始执行。"}"#,
        ),
        ("开始处理", r#"{"kind":"unknown"}"#),
        ("执行即将清除的请求", r#"{"kind":"task"}"#),
        ("模拟任务卡保存失败", r#"{"kind":"task"}"#),
        (
            "能修好这个失败吗？",
            r#"{"kind":"task","context":"失败现象见用户图片。","goal":"修复示例仓库的评审派发失败，只改派发逻辑。"}"#,
        ),
    ];
    let card_dir = hub.data.join("log/task");
    for (i, (text, answer)) in cases.into_iter().enumerate() {
        let id = format!("chat-v1-test-epoch-room-{i}");
        let inline = i == cases.len() - 1;
        let send = || {
            if i == 0 {
                room_ask(&id, "@reviewer hey")
            } else {
                ClientMsg::Ask {
                    text: if inline {
                        format!("{text} @reviewer")
                    } else {
                        format!("@reviewer {text}")
                    },
                    to: None,
                    runner: Some(if inline { "reviewer" } else { RUMI }.into()),
                    images: vec![image.clone()],
                    id: id.clone(),
                }
            }
        };
        hub.on_client("smc", send());
        hub.on_client("smc", send());
        let (request, reply) =
            tokio::time::timeout(std::time::Duration::from_secs(5), calls.recv())
                .await
                .unwrap()
                .unwrap();
        assert_eq!(request["model"], "session-model");
        let system = &request["messages"][0]["content"];
        let system = system
            .as_str()
            .or_else(|| system[0]["text"].as_str())
            .expect("system prompt text");
        assert!(system.contains("仅当 kind 是 reply 时"));
        assert!(system.contains(crate::presentation::REPLY_STYLE));
        assert!(request
            .get("tools")
            .is_none_or(|tools| tools.as_array().is_some_and(Vec::is_empty)));
        let content = &request["messages"][1]["content"];
        let input = if i == 0 {
            content.as_str().unwrap()
        } else {
            assert_eq!(
                content[1]["image_url"]["url"],
                format!("data:image/png;base64,{}", image.data)
            );
            content[0]["text"].as_str().unwrap()
        };
        let input: Value = serde_json::from_str(input).unwrap();
        assert_eq!(input["executor"], "reviewer");
        assert_eq!(input["duty"], "维护评审会话，按页查询。");
        assert_eq!(input["usage"], "查询评审会话走已授权的工具，不发起评审。");
        assert_eq!(input["read_tools"], json!([]));
        assert_eq!(input["message"], text);
        if i == 1 {
            assert_eq!(input["previous_exchange"]["answer"], "Hey!");
        }
        assert!(hub.jobs.is_empty());
        assert!(crate::ledger::task::list(&hub.data).is_empty());
        if i == 3 {
            hub.clear("smc", None);
        }
        if i == 4 {
            std::fs::write(&card_dir, "not a directory").unwrap();
        }
        reply.send(answer.to_owned()).unwrap();
        if i == 2 {
            let (retry, respond) =
                tokio::time::timeout(std::time::Duration::from_secs(5), calls.recv())
                    .await
                    .unwrap()
                    .unwrap();
            assert_eq!(retry["messages"][1], request["messages"][1]);
            respond.send("仍不是 JSON".into()).unwrap();
        }
        hub.on_local_job_event(
            tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
                .await
                .unwrap()
                .unwrap(),
        );
        if i < cases.len() - 1 {
            assert!(hub.jobs.is_empty());
            assert!(crate::ledger::task::list(&hub.data).is_empty());
            if i == 3 {
                assert!(hub.room.is_empty());
            } else {
                assert!(
                    matches!(hub.find_line(&id), Some(Hist::Msg { task_id, .. }) if task_id.is_empty())
                );
            }
            if i <= 1 {
                let expected = if i == 0 {
                    "Hey!"
                } else {
                    "任务回执：本轮没有可核对的建卡或查卡回执，无法确认所称派单或执行状态。"
                };
                assert!(matches!(hub.room.back(),
                    Some(Hist::Prog { job_id, runner, text, phase: Phase::Done, task_id, .. })
                    if job_id == &id && runner == "reviewer" && text == expected && task_id.is_empty()));
                assert!(sender.inner.lock().unwrap().q.iter().any(|item| {
                    matches!(serde_json::from_slice::<ServerMsg>(&item.frame[4..]),
                        Ok(ServerMsg::Prog { job_id, phase: Phase::Done, text, task_id, .. })
                        if job_id == id && text == expected && task_id.is_empty())
                }));
                let (reflection, respond) =
                    tokio::time::timeout(std::time::Duration::from_secs(5), calls.recv())
                        .await
                        .unwrap()
                        .unwrap();
                let prompt = reflection["messages"][1]["content"].as_str().unwrap();
                let input: Value = serde_json::from_str(prompt).unwrap();
                assert_eq!(input["question"], text);
                assert_eq!(input["answer"], expected);
                respond.send(r#"{"kind":"skip"}"#.into()).unwrap();
            }
            if i == 2 || i == 4 {
                assert!(sender.inner.lock().unwrap().q.iter().any(|item| {
                    matches!(serde_json::from_slice::<ServerMsg>(&item.frame[4..]),
                        Ok(ServerMsg::Prog { job_id, phase: Phase::Error, text, .. })
                        if job_id == id && text.contains(if i == 2 { "未派单" } else { "未派发" }))
                }));
            }
            if i == 4 {
                assert!(super::super::scheduler::load_queue(&hub.data)
                    .unwrap()
                    .is_empty());
                std::fs::remove_file(&card_dir).unwrap();
            }
        } else {
            hub.on_client("smc", send());
            let job = hub.jobs.values().next().unwrap();
            assert_eq!(hub.jobs.len(), 1);
            assert!(!job.chat);
            assert_eq!(job.runner, "reviewer");
            assert_eq!(job.images, [image.clone()]);
            assert_eq!(job.text, text);
            assert_eq!(job.room_context.as_deref(), Some("失败现象见用户图片。"));
            let card = crate::ledger::task::load(&hub.data, &job.id).unwrap();
            assert_eq!(card.runner, "reviewer");
            assert_eq!(card.goal, "修复示例仓库的评审派发失败，只改派发逻辑。");
            assert_eq!(card.title, card.goal);
            assert_eq!(card.original_request, text);
            assert_eq!(card.dispatch_id, job.dispatch_id);
            assert_eq!(
                super::super::scheduler::load_queue(&hub.data)
                    .unwrap()
                    .len(),
                1
            );
            assert!(hub
                .room
                .iter()
                .any(|entry| matches!(entry, Hist::Msg { id: saved, task_id, .. }
                if saved == &id && task_id == &card.id)));
        }
    }
    let mcp_url = url.replace("/v1/chat/completions", "/mcp");
    std::fs::write(
        hub.data.join("mcp.json"),
        json!({"mcpServers":{
            "reviewer":{"url":format!("{mcp_url}/reviewer")},
            "other":{"url":format!("{mcp_url}/other")}
        }})
        .to_string(),
    )
    .unwrap();
    let mcp_config = json!({"mcpServers":{
        "reviewer":{"disabled":true}, "other":{"disabled":true}
    }})
    .to_string();
    hub.sync_mcp_config("smc", Some(mcp_config.clone()));
    let stored = std::fs::read(hub.data.join("mcp-configs.json")).unwrap();
    let stored: HashMap<String, String> = serde_json::from_slice(&stored).unwrap();
    assert_eq!(stored["smc"], mcp_config);
    assert_eq!(
        super::super::load_mcp_configs(&hub.data)["smc"].raw(),
        mcp_config
    );
    std::fs::write(hub.data.join("rumi.config.json"), r#"{"permissions":{"allow":["mcp/reviewer/list_sessions","mcp/reviewer/write_session","mcp/reviewer/*","mcp/other/list_sessions"]}}"#).unwrap();
    assert!(matches!(
        hub.presence(), ServerMsg::Presence { agents, .. }
            if agents.contains(&"other".to_string())
    ));
    let guest = Outbox::new();
    hub.clients.insert("guest".into(), guest.clone());
    let denied_id = "chat-v1-test-epoch-guest-mcp";
    hub.on_client("guest", room_ask(denied_id, "@other 请查询"));
    assert!(hub.find_line(denied_id).is_none());
    assert!(guest.inner.lock().unwrap().q.iter().any(|item| matches!(
        serde_json::from_slice::<ServerMsg>(&item.frame[4..]),
        Ok(ServerMsg::ChatRejected { id, message }) if id == denied_id && message.contains("主人")
    )));
    let policy = crate::security::perm::load(Some(&hub.data), crate::security::perm::Lane::Session);
    let loaded = crate::agent::rig_rmcp::load(
        Some(&hub.data),
        hub.mcp_configs.get("smc").map(|config| config.raw()),
        &policy,
        crate::security::perm::Lane::Session,
    )
    .await;
    assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
    assert_eq!(
        loaded
            .tools
            .iter()
            .map(|tool| tool.name().as_str())
            .collect::<Vec<_>>(),
        ["mcp_other_list_sessions", "mcp_reviewer_list_sessions", "mcp_reviewer_write_session", "mcp_reviewer_other_read"]
    );
    for (tool, expected) in loaded.tools.iter().zip(["other", "reviewer", "reviewer", "reviewer"]) {
        let output = tool.run(json!({"page": 1})).await.unwrap();
        assert!(output
            .as_text()
            .is_some_and(|text| text.contains("第 1 页：评审会话甲")));
        let (server, call) = observed_tools.try_recv().unwrap();
        assert_eq!(server, expected);
        assert_eq!(
            call["name"],
            tool.name().as_str().strip_prefix(&format!("mcp_{expected}_")).unwrap()
        );
        assert_eq!(call["arguments"], json!({"page": 1}));
    }
    let count = crate::ledger::task::list(&hub.data).len();
    for (id, text, tool, page, expected_error) in [
        (
            "chat-v1-test-epoch-read-1",
            "list1",
            "list_sessions",
            1,
            None,
        ),
        (
            "chat-v1-test-epoch-read-2",
            "下一页",
            "list_sessions",
            2,
            Some("错误尾"),
        ),
        (
            "chat-v1-test-epoch-read-3",
            "list1",
            "write_session",
            1,
            None,
        ),
        (
            "chat-v1-test-epoch-read-4",
            "第三页",
            "list_sessions",
            3,
            None,
        ),
        (
            "chat-v1-test-epoch-read-5",
            "第四页用表格",
            "list_sessions",
            4,
            None,
        ),
        (
            "chat-v1-test-epoch-mcp-only",
            "list1",
            "list_sessions",
            1,
            None,
        ),
    ] {
        if page == 2 {
            let first = "chat-v1-test-epoch-read-1";
            let first_question = hub.find_line(first).unwrap();
            let first_answer = hub.room.back().unwrap().clone();
            for (sender, target, key) in [
                ("other", "reviewer", "other-speaker"),
                ("smc", "other", "other-executor"),
            ] {
                let mut question = first_question.clone();
                let Hist::Msg { id, from, text, .. } = &mut question else {
                    panic!("expected query");
                };
                *id = key.into();
                *from = sender.into();
                *text = format!("@{target} list99");
                hub.room.push_back(question);

                let mut answer = first_answer.clone();
                let Hist::Prog {
                    job_id,
                    asker,
                    runner,
                    text,
                    ..
                } = &mut answer
                else {
                    panic!("expected query receipt");
                };
                *job_id = key.into();
                *asker = sender.into();
                *runner = target.into();
                *text = "第 99 页".into();
                hub.room.push_back(answer);
            }
            for index in 0..8 {
                let mut chatter = first_question.clone();
                let Hist::Msg { id, from, text, .. } = &mut chatter else {
                    panic!("expected room message");
                };
                *id = format!("chatter-{index}");
                *from = "other".into();
                *text = if index == 6 {
                    "界".repeat(1_501)
                } else {
                    format!("无关房间消息 {index}")
                };
                hub.room.push_back(chatter);
            }
        }
        let target = if id == "chat-v1-test-epoch-mcp-only" {
            "other"
        } else {
            "reviewer"
        };
        hub.on_client("smc", room_ask(id, &format!("@{target} {text}")));
        let (request, reply) =
            tokio::time::timeout(std::time::Duration::from_secs(8), calls.recv())
                .await
                .unwrap()
                .unwrap();
        let prompt = request["messages"][1]["content"].as_str().unwrap();
        let input: Value = serde_json::from_str(prompt).unwrap();
        assert_eq!(prompt, input.to_string());
        assert_eq!(input["executor"], target);
        if target == "reviewer" {
            assert_eq!(input["duty"], "维护评审会话，按页查询。");
        } else {
            assert!(input["duty"].is_null());
        }
        assert_eq!(input["message"], text);
        if id == "chat-v1-test-epoch-read-1" {
            assert!(input["previous_exchange"].is_null());
        }
        if page == 2 {
            assert_eq!(input["previous_exchange"]["question"], "@reviewer list1");
            assert!(input["previous_exchange"]["answer"]
                .as_str()
                .unwrap()
                .contains("第 1 页：评审会话甲"));
            let recent = input["recent_room"].as_array().unwrap();
            assert_eq!(recent.len(), 6);
            assert_eq!(recent[0]["text"], "无关房间消息 2");
            assert_eq!(recent[4]["text"], format!("{}…", "界".repeat(1_499)));
            assert_eq!(recent[5]["text"], "无关房间消息 7");
            assert!(matches!(
                hub.find_line("chatter-6"),
                Some(Hist::Msg { text, .. }) if text == "界".repeat(1_501).as_str()
            ));
        }
        assert_eq!(
            input["read_tools"],
            if target == "reviewer" {
                json!([
                    {"name":"list_sessions","description":"按页查询评审会话",
                     "input_schema":{"type":"object","properties":{"page":{"type":"integer"}}}},
                    {"name":"write_session","description":"写评审会话",
                     "input_schema":{"type":"object"}},
                    {"name":"other_read","description":"另一个只读工具",
                     "input_schema":{"type":"object"}}
                ])
            } else {
                json!([{
                    "name":"list_sessions","description":"按页查询评审会话",
                    "input_schema":{"type":"object","properties":{"page":{"type":"integer"}}}
                }])
            }
        );
        let mut decision = json!({"kind":"read","tool":tool,"arguments":{"page":page}});
        if page == 4 {
            let previous = &input["previous_exchange"];
            assert_eq!(previous["question"], "@reviewer 第三页");
            assert!(previous["answer"]
                .as_str()
                .unwrap()
                .starts_with("完整回复已保存"));
            let recent = input["recent_room"].as_array().unwrap();
            assert_eq!(recent.len(), 6);
            assert!(recent.iter().all(|line| {
                line["text"] != previous["question"] && line["text"] != previous["answer"]
            }));
            decision["table"] = json!({"rows":"records","title":"会话清单","columns":[
                {"key":"title","label":"标题"},{"key":"status","label":"状态"},{"key":"id","label":"会话 ID"}
            ]});
        }
        let archive_dir = hub.data.join("log/room-results");
        let archived_before = (page == 4).then(|| std::fs::read_dir(&archive_dir).unwrap().count());
        reply.send(decision.to_string()).unwrap();
        let event = tokio::time::timeout(std::time::Duration::from_secs(8), rx.recv())
            .await
            .unwrap()
            .unwrap();
        if let Some(archived_before) = archived_before {
            assert!(matches!(
                &event,
                LocalJobEvent::RoomMention {
                    route: Ok(crate::agent::llm::RoomMentionRoute::ReadResult {
                        markdown: Some(markdown),
                        ..
                    }),
                    ..
                } if markdown.contains("| 标题 | 状态 | 会话 ID |")
            ));
            assert_eq!(
                std::fs::read_dir(&archive_dir).unwrap().count(),
                archived_before
            );
        }
        hub.on_local_job_event(event);
        let (server, call) = observed_tools.try_recv().unwrap();
        assert_eq!(server, target);
        assert_eq!(call["name"], tool);
        assert_eq!(call["arguments"], json!({"page":page}));
        if let Some(expected_error) = expected_error {
            assert!(sender.inner.lock().unwrap().q.iter().any(|item| matches!(
                serde_json::from_slice::<ServerMsg>(&item.frame[4..]),
                Ok(ServerMsg::Prog { job_id, phase: Phase::Error, text, .. })
                if job_id == id && text.contains(expected_error)
            )));
        } else if page == 1 {
            assert!(
                matches!(hub.room.back(), Some(Hist::Prog { job_id, phase: Phase::Done, text, .. })
                if job_id == id && text.contains("第 1 页：评审会话甲") && text.ends_with("页尾"))
            );
        } else {
            let Some(Hist::Prog {
                job_id,
                phase: Phase::Done,
                text,
                ..
            }) = hub.room.back()
            else {
                panic!("missing completed room result");
            };
            assert_eq!(job_id, id);
            let result_id = if page == 4 {
                assert!(text.starts_with("**会话清单 · 第 4 页 · 本页 2 条 · 共 32 条**"));
                assert!(text.contains("| 标题 | 状态 | 会话 ID |"));
                assert!(text.contains("| 订单\\|桌台 下一行 | IDLE | REF\\_123 |"));
                assert!(text.ends_with("| — | RUNNING | REF\\_456 |"));
                assert!(!text.contains("\"records\""));
                let expected = table_result().to_string();
                std::fs::read_dir(hub.data.join("log/room-results"))
                    .unwrap()
                    .map(|entry| entry.unwrap())
                    .find(|entry| std::fs::read_to_string(entry.path()).unwrap() == expected)
                    .expect("table JSON is still archived")
                    .file_name()
                    .into_string()
                    .unwrap()
            } else {
                text.split('`')
                    .nth(1)
                    .unwrap()
                    .strip_prefix("rumi result ")
                    .unwrap()
                    .to_owned()
            };
            let reader = Outbox::new();
            hub.clients.insert("~result-reader".into(), reader.clone());
            let mut assembled = String::new();
            let mut offset = 0;
            loop {
                hub.on_dispatch(
                    "~result-reader",
                    ClientMsg::RoomResult {
                        id: result_id.clone(),
                        offset,
                    },
                );
                let frame = reader.next_frame().await.unwrap();
                let ServerMsg::RoomResult { id, result } =
                    serde_json::from_slice(&frame[4..]).unwrap()
                else {
                    panic!("missing room result page");
                };
                assert_eq!(id, result_id);
                let page = result.unwrap();
                assembled.push_str(&page.content);
                let Some(next) = page.next_offset else { break };
                assert!(next > offset);
                offset = next;
            }
            assert_eq!(
                assembled,
                if page == 4 {
                    table_result().to_string()
                } else {
                    format!(
                        "工具调用 `list_sessions` {{\"page\":3}}：\n{}尾",
                        "界".repeat(12_000)
                    )
                }
            );
        }
        assert!(observed_tools.try_recv().is_err());
        assert_eq!(crate::ledger::task::list(&hub.data).len(), count);
    }
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), calls.recv())
            .await
            .is_err()
    );
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    std::fs::remove_dir_all(&hub.data).unwrap();
}

#[test]
fn missing_local_adapter_rejects_create_but_does_not_gate_a_connected_executor() {
    use crate::agent::tools::task::TaskToolRequest;

    let mut hub = scratch_inner("missing-executor-adapter");
    let dir = hub.data.join("executors/draft");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("executor.json"), r#"{"id":"draft"}"#).unwrap();
    let request = || TaskToolRequest::Create {
        text: "合成指令".into(),
        runner: "draft".into(),
        to: None,
        priority: 0,
        resources: vec![],
        depends_on: vec![],
        from: "smc".into(),
        acceptance: vec!["回执包含字符串「合成结果」".into()],
        dispatch: test_dispatch(),
    };
    let error = hub.task_tool_local(request()).unwrap_err();
    assert!(error.contains("未配置 adapter"), "{error}");
    assert!(hub.jobs.is_empty());
    assert!(!hub.data.join("log/task").exists());
    std::fs::write(
        dir.join("executor.json"),
        r#"{"id":"draft","adapter":"adapter.py"}"#,
    )
    .unwrap();
    std::fs::write(dir.join("adapter.py"), "").unwrap();
    let error = hub.task_tool_local(request()).unwrap_err();
    assert!(error.contains("未安装通用 Python 执行端"), "{error}");
    assert!(hub.jobs.is_empty());
    hub.clients
        .insert("draft".into(), super::super::Outbox::new());
    let receipt = hub.task_tool_local(request()).unwrap();
    let id = receipt["task_id"].as_str().unwrap();
    assert_eq!(hub.jobs[id].host, "draft");
    std::fs::remove_dir_all(&hub.data).unwrap();
}

#[tokio::test]
async fn adapter_removed_after_enqueue_is_reported_without_running() {
    let mut hub = scratch_inner("removed-executor-adapter");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    hub.local_job_tx = tx;
    let dir = hub.data.join("executors/draft");
    let runtime = hub.data.join("executors/_runner");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir_all(&runtime).unwrap();
    std::fs::write(runtime.join("executor.py"), "").unwrap();
    std::fs::write(dir.join("adapter.py"), "").unwrap();
    let manifest = dir.join("executor.json");
    std::fs::write(&manifest, r#"{"id":"draft","adapter":"adapter.py"}"#).unwrap();
    let mut flags = AskFlags::task(None);
    flags.task = true;
    let id = hub
        .assign_checked("draft", Scope::Room, "smc", None, "合成指令".into(), flags)
        .unwrap();
    std::fs::write(manifest, r#"{"id":"draft"}"#).unwrap();
    hub.launch(&id);
    let (phase, message) = direct_terminal(&mut hub, &mut rx).await;
    assert_eq!(phase, Phase::Error);
    assert!(message.contains("未配置 adapter"), "{message}");
    assert!(!hub.jobs.contains_key(&id));
    let card = crate::ledger::task::load(&hub.data, &id).unwrap();
    assert_eq!(card.status, crate::ledger::task::TaskStatus::Paused);
    assert!(card.result.contains("未配置 adapter"), "{}", card.result);
    std::fs::remove_dir_all(&hub.data).unwrap();
}

#[tokio::test]
async fn executor_process_cli_lifecycle_uses_task_receipts() {
    use crate::agent::tools::executor::{owner_session, session_args};
    use crate::agent::tools::task::TaskToolRequest;

    let mut hub = scratch_inner("executor-process-session");
    let (tx, mut rx) = mpsc::unbounded_channel();
    hub.local_job_tx = tx;
    let dir = hub.data.join("executors/alpha");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("executor.json"),
        r#"{"id":"alpha","archived":true,"description":"原有执行器"}"#,
    )
    .unwrap();
    let policy = hub.data.join("rumi.config.json");
    std::fs::write(
        &policy,
        r#"{"permissions":{"session":{"allow":["rumi_executor"]}}}"#,
    )
    .unwrap();
    hub.scheduling = false;
    let data = hub.data.clone();
    let command = |input: &str| owner_session(&data, session_args(input).unwrap());
    let restore = "restore alpha";
    let error = command(restore).await.unwrap_err();
    assert!(error.contains("rumi_executor/configure"), "{error}");
    std::fs::write(
        &policy,
        r#"{"permissions":{"session":{"allow":["rumi_task","rumi_executor","rumi_executor/configure"]},"task":{"allow":[]}}}"#,
    )
    .unwrap();
    let error = command("test alpha").await.unwrap_err();
    assert!(error.contains("已归档"), "{error}");
    for (input, expected) in [
        ("files alpha", json!({"entries":{"executor.json":"file"}})),
        ("config alpha", json!({"runtime":{"kind":"external"}})),
        (
            restore,
            json!({"id":"alpha","archived":false,"description":"原有执行器"}),
        ),
        (
            r#"configure alpha {"kind":"process","process":{"program":"/usr/bin/printf","probe":["ready"],"operations":{"check":["hello; not a shell"]}}}"#,
            json!({"runtime":{"kind":"process","process":{"program":"/usr/bin/printf","probe":["ready"],"operations":{"check":["hello; not a shell"]}}}}),
        ),
        (
            "test alpha",
            json!({"check":"probe","executed":true,"result":"ready"}),
        ),
    ] {
        let reply = command(input).await.unwrap();
        for (key, value) in expected.as_object().unwrap() {
            assert_eq!(&reply[key], value, "{input}: {reply}");
        }
    }
    let request = |text: &str| TaskToolRequest::Create {
        text: text.into(),
        runner: "alpha".into(),
        to: None,
        priority: 0,
        resources: vec![],
        depends_on: vec![],
        from: "smc".into(),
        acceptance: vec!["执行器回执中包含字符串「hello; not a shell」".into()],
        dispatch: test_dispatch(),
    };
    let invalid = hub
        .task_tool_local(request("check --not-allowed"))
        .unwrap_err();
    assert!(invalid.contains("不接受参数"), "{invalid}");
    assert!(hub.jobs.is_empty());
    let created = hub.task_tool_local(request("check")).unwrap();
    let id = created["task_id"].as_str().unwrap();
    hub.scheduling = false;
    hub.schedule();
    let (phase, message) = direct_terminal(&mut hub, &mut rx).await;
    assert_eq!(phase, Phase::Done);
    assert_eq!(message, "hello; not a shell");
    let card = crate::ledger::task::load(&hub.data, id).unwrap();
    assert_eq!(card.status, crate::ledger::task::TaskStatus::Done);
    assert!(
        card.result.contains("hello; not a shell"),
        "{}",
        card.result
    );
    std::fs::remove_dir_all(&hub.data).unwrap();
}

#[tokio::test]
#[ignore = "runs the Python adapter subprocess; requires python3"]
async fn stress_executor_adapters_keep_handoffs_and_failures_isolated() {
    use crate::{agent::tools::task::TaskToolRequest, ledger::task};
    use std::time::Duration;

    let mut hub = scratch_inner("executor-adapter-stress");
    let (tx, mut rx) = mpsc::unbounded_channel();
    hub.local_job_tx = tx;
    let runner_dir = hub.data.join("executors/_runner");
    std::fs::create_dir_all(&runner_dir).unwrap();
    std::fs::write(
        runner_dir.join("executor.py"),
        r#"import runpy
class ExecutionError(Exception):
    pass
def decode_task(value):
    assert len(value["transcript"]) == 1
    return value
def load_adapter(path):
    return runpy.run_path(str(path))["execute"]
def result_text(value):
    return str(value)
"#,
    )
    .unwrap();
    for runner in ["alpha", "beta", "gamma"] {
        let dir = hub.data.join("executors").join(runner);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("executor.json"),
            json!({"id":runner,"adapter":"adapter.py"}).to_string(),
        )
        .unwrap();
        std::fs::write(
            dir.join("adapter.py"),
            format!(
                r#"from executor import ExecutionError
async def execute(task, report):
    await report("started-{runner}")
    if task["text"].startswith("failure-"):
        raise ExecutionError("failed-{runner}")
    return task["text"].split()[0]
"#
            ),
        )
        .unwrap();
    }
    std::fs::write(
        hub.data.join(crate::limits::CONFIG_FILE),
        r#"{"default":8}"#,
    )
    .unwrap();
    let mut make = |runner: &str, label: &str, depends_on: Vec<String>| {
        let receipt = hub
            .task_tool_local(TaskToolRequest::Create {
                text: label.into(),
                runner: runner.into(),
                to: None,
                priority: 0,
                resources: vec![],
                depends_on,
                from: "smc".into(),
                acceptance: vec![format!("执行器回执中包含字符串「{label}」")],
                dispatch: test_dispatch(),
            })
            .unwrap();
        receipt["task_id"].as_str().unwrap().to_owned()
    };
    let failed = make("beta", "failure-fixture", vec![]);
    let blocked = make("gamma", "must-not-run", vec![failed.clone()]);
    let mut pairs = Vec::new();
    for index in 0..12 {
        let parent = make("alpha", &format!("alpha-{index}"), vec![]);
        let child = make("gamma", &format!("gamma-{index}"), vec![parent.clone()]);
        pairs.push((parent, child));
    }
    hub.scheduling = false;
    hub.schedule();
    assert!(hub.jobs[&failed].life == Life::Inflight);
    assert!(hub.jobs[&pairs[0].0].life == Life::Inflight);
    assert!(hub.jobs[&pairs[0].1].life == Life::Queued);
    let mut terminal = HashSet::new();
    tokio::time::timeout(Duration::from_secs(30), async {
        while terminal.len() < 25 {
            let event = rx.recv().await.unwrap();
            if let LocalJobEvent::Prog {
                job_id,
                phase: Phase::Done | Phase::Error,
                ..
            } = &event
            {
                assert!(
                    terminal.insert(job_id.clone()),
                    "duplicate terminal: {job_id}"
                );
            }
            hub.on_local_job_event(event);
        }
    })
    .await
    .unwrap();
    for (parent, child) in pairs {
        assert!(terminal.contains(&parent) && terminal.contains(&child));
        for id in [parent, child] {
            assert_eq!(
                task::load(&hub.data, &id).unwrap().status,
                task::TaskStatus::Done
            );
        }
    }
    assert_ne!(
        task::load(&hub.data, &failed).unwrap().status,
        task::TaskStatus::Done
    );
    assert!(!terminal.contains(&blocked));
    assert_eq!(hub.jobs.len(), 1);
    assert!(hub.jobs[&blocked].life == Life::Queued);
    std::fs::remove_dir_all(&hub.data).unwrap();
}

#[test]
fn chat_replay_does_not_dispatch_again_after_history_rolls() {
    let mut inner = scratch_inner("chat-receipt-replay");
    let id = "chat-v1-test-epoch-1";
    inner.on_client("smc", room_ask(id, "整理会话里的资料"));
    assert_eq!(inner.jobs.len(), 1);
    assert!(inner.find_line(id).is_some());

    inner.jobs.clear();
    inner.room.clear();
    let sender = Outbox::new();
    let other = Outbox::new();
    inner.clients.insert("smc".into(), sender.clone());
    inner.clients.insert("other".into(), other.clone());
    inner.on_client("smc", room_ask(id, "整理会话里的资料"));
    inner.on_client("other", room_ask(id, "整理会话里的资料"));
    let reply = |outbox: &Outbox| {
        let frame = outbox.inner.lock().unwrap().q.pop_front().unwrap().frame;
        serde_json::from_slice::<ServerMsg>(&frame[4..]).unwrap()
    };
    assert!(matches!(reply(&sender), ServerMsg::Msg { id: sent, .. } if sent == id));
    assert!(matches!(reply(&other), ServerMsg::ChatRejected { id: sent, .. } if sent == id));
    assert!(inner.jobs.is_empty());
    assert!(inner.room.is_empty());

    inner.chat_epoch = "new-epoch".into();
    inner.chat_receipts.clear();
    inner.on_client("smc", room_ask(id, "整理会话里的资料"));
    assert!(matches!(reply(&sender), ServerMsg::ChatRejected { id: sent, .. } if sent == id));
    assert!(inner.jobs.is_empty());
    assert!(inner.room.is_empty());
}

#[test]
fn chat_receipt_is_not_issued_if_history_cannot_be_saved() {
    let mut inner = scratch_inner("chat-receipt-save-error");
    std::fs::create_dir(inner.data.join("hist.json")).unwrap();
    let id = "chat-v1-test-epoch-2";
    inner.on_client("smc", room_ask(id, "整理会话里的资料"));
    assert!(inner.find_line(id).is_none());
    assert!(inner.chat_receipts.is_empty());
    assert!(inner.jobs.is_empty());
    std::fs::remove_dir(inner.data.join("hist.json")).unwrap();
    inner.on_client("smc", room_ask(id, "整理会话里的资料"));
    assert!(inner.find_line(id).is_some());
    assert_eq!(inner.jobs.len(), 1);
}

#[test]
fn pinned_executor_job_stays_queued_and_dispatches_when_a_seat_connects() {
    use crate::ledger::task::{self, TaskStatus};

    let mut inner = scratch_inner("pinned-executor-queue");
    crate::client::device::save_linked_devices(&inner.data, vec!["mac".into()]).unwrap();
    let runner = rumi_core::protocol::device_agent_target("workerone", "mac", "workerone");
    let mut flags = AskFlags::task(None);
    flags.task = true;
    let id = inner
        .assign_checked(
            &runner,
            Scope::Room,
            "smc",
            None,
            "检查本地预览".into(),
            flags,
        )
        .unwrap();
    let path = inner.data.join("log/queue.json");
    let mut queue: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    queue[0]["offline_since_ms"] = json!(1);
    std::fs::write(&path, queue.to_string()).unwrap();
    inner.jobs = super::super::scheduler::load_queue(&inner.data).unwrap();
    inner.scheduling = false;
    inner.schedule();
    let job = &inner.jobs[&id];
    assert_eq!(job.runner, runner);
    assert_eq!(
        inner.waiting_reason(job).as_deref(),
        Some("等待执行席位，将自动派发")
    );
    let card = task::load(&inner.data, &id).unwrap();
    assert_eq!(card.status, TaskStatus::Queued);
    assert!(card.confirmation.is_none());

    inner
        .clients
        .insert("workerone".into(), super::super::Outbox::new());
    inner.seats.insert(
        "workerone".into(),
        super::super::types::Seat {
            person: "workerone".into(),
            device: "mac".into(),
            kind: rumi_core::protocol::ClientKind::Desktop,

            sha: String::new(),
            update_state: String::new(),
            update_error: String::new(),
            deployment: None,
            agent: true,
            editor: false,
            gen: 1,
            session: String::new(),
        },
    );
    inner.scheduling = false;
    inner.schedule();
    assert!(inner.jobs[&id].life == Life::Inflight);
}

#[test]
fn retires_only_legacy_queue_confirmations_without_inventing_a_job() {
    use crate::ledger::task::{self, TaskRecord, TaskStatus};
    use rumi_core::protocol::{TaskConfirmation, TaskOption, TaskQuestion};

    let mut inner = scratch_inner("retire-offline-confirmations");
    let mut flags = AskFlags::task(None);
    flags.task = true;
    let queued = inner
        .assign_checked(RUMI, Scope::Room, "smc", None, "执行任务".into(), flags)
        .unwrap();
    for (id, legacy, expected) in [
        (queued.as_str(), true, TaskStatus::Queued),
        ("missing", true, TaskStatus::Paused),
        ("permission", false, TaskStatus::Paused),
    ] {
        let mut record = task::load(&inner.data, id).unwrap_or_else(|| TaskRecord {
            id: id.into(),
            ..Default::default()
        });
        record.status = TaskStatus::Paused;
        record.result = "阻塞原因\n\n已保留的进度".into();
        record.confirmation = Some(TaskConfirmation {
            answer: None,
            withdrawn: false,
            step: 0,
            question: TaskQuestion {
                id: id.into(),
                title: if legacy {
                    "离线排队超时"
                } else {
                    "请授权"
                }
                .into(),
                allow_input: !legacy,
                options: ["continue_wait", "cancel"]
                    .map(|id| TaskOption {
                        id: id.into(),
                        ..Default::default()
                    })
                    .to_vec(),
                ..Default::default()
            },
        });
        task::save(&inner.data, &record).unwrap();
        // save() 补齐创建时间；以落盘快照为基线比较。
        let record = task::load(&inner.data, id).unwrap();
        super::super::scheduler::retire_offline_confirmations(&inner.data, &inner.jobs).unwrap();
        let updated = task::load(&inner.data, id).unwrap();
        assert_eq!(updated.status, expected);
        assert!(updated.result.ends_with("已保留的进度"));
        if legacy {
            assert!(updated.confirmation.is_none());
        } else {
            assert_eq!(updated, record);
        }
    }
    assert_eq!(inner.jobs.len(), 1);
    assert!(inner.jobs.contains_key(&queued));
}

#[test]
fn recovery_leaves_withdrawn_answers_and_pauses_orphaned_active_answers() {
    use crate::ledger::task::{self, TaskRecord, TaskStatus};
    use rumi_core::protocol::{TaskAnswer, TaskConfirmation, TaskQuestion};

    let mut inner = scratch_inner("recover-active-confirmation");
    let make_record = |id: &str, withdrawn| TaskRecord {
        id: id.into(),
        status: TaskStatus::Queued,
        confirmation: Some(TaskConfirmation {
            withdrawn,
            step: 0,
            question: TaskQuestion {
                id: "question".into(),
                ..Default::default()
            },
            answer: Some(TaskAnswer {
                task_id: id.into(),
                question_id: "question".into(),
                submission_id: "submission".into(),
                ..Default::default()
            }),
        }),
        ..Default::default()
    };
    let active = make_record("active", false);
    let withdrawn = make_record("withdrawn", true);
    task::save(&inner.data, &active).unwrap();
    task::save(&inner.data, &withdrawn).unwrap();
    // save() 补齐创建时间；以落盘快照为基线比较。
    let withdrawn = task::load(&inner.data, &withdrawn.id).unwrap();

    assert!(inner.settle_answered_confirmations());
    let recovered = task::load(&inner.data, &active.id).unwrap();
    assert_eq!(recovered.status, TaskStatus::Paused);
    assert!(recovered.result.contains("执行链不完整"));
    assert_eq!(recovered.confirmation, active.confirmation);
    assert_eq!(task::load(&inner.data, &withdrawn.id), Some(withdrawn));
    assert!(inner.jobs.is_empty());
    assert!(!inner.settle_answered_confirmations());
}

fn active_chat(inner: &mut Inner) -> String {
    inner.on_client("smc", room_ask("chat-start", "整理会话里的资料"));
    let job = inner.jobs.values_mut().next().expect("chat job");
    job.life = Life::Inflight;
    job.id.clone()
}

#[tokio::test]
async fn completed_chat_proposes_private_loop_then_approved_match_creates_only_a_draft() {
    let mut hub = scratch_inner("loop-cloud");
    let (events, mut reflected) = mpsc::unbounded_channel();
    hub.local_job_tx = events;
    let owner = Outbox::new();
    let other = Outbox::new();
    hub.clients.insert("smc".into(), owner.clone());
    hub.clients.insert("guest".into(), other.clone());
    hub.on_client("smc", ClientMsg::LoopIntents);
    hub.on_client("guest", ClientMsg::LoopIntents);
    let latest = |outbox: &Outbox| {
        let queue = outbox.inner.lock().unwrap();
        serde_json::from_slice::<ServerMsg>(&queue.q.back().unwrap().frame[4..]).unwrap()
    };

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let key = hub.data.join("test.key");
    std::fs::write(&key, "mock-key").unwrap();
    std::fs::write(
        hub.data.join("llm.json"),
        json!({
            "url": format!("http://{}/v1/chat/completions", listener.local_addr().unwrap()),
            "key_file": key,
            "enable_rig_loop": false,
        })
        .to_string(),
    )
    .unwrap();
    let (calls, mut requests) = mpsc::channel(2);
    let server = tokio::spawn(async move {
        let endpoint = axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let calls = calls.clone();
            async move {
                let (reply, result) = tokio::sync::oneshot::channel::<Value>();
                calls.send((body, reply)).await.unwrap();
                let decision = result.await.unwrap().to_string();
                axum::Json(json!({
                    "choices": [{"message":{"role":"assistant", "content":decision}, "finish_reason":"stop"}]
                }))
            }
        });
        axum::serve(
            listener,
            axum::Router::new().route("/v1/chat/completions", endpoint),
        )
        .await
        .unwrap();
    });
    let wait = std::time::Duration::from_secs(5);
    let initial = active_chat(&mut hub);
    let host = job_host(&hub.jobs[&initial]).to_string();
    hub.on_client(
        "smc",
        room_ask("loop-clarification", "追问后状态卡在已收件"),
    );
    let injected = hub.followups[&initial][0].id.clone();
    hub.on_task_event(
        &host,
        &initial,
        crate::agent::followup::INJECTED_ACTION,
        &injected,
        "",
    );
    hub.finish_inflight(&host, &initial, Phase::Done, "已说明修复方向".into(), None);
    assert!(matches!(
        latest(&owner),
        ServerMsg::Prog {
            phase: Phase::Done,
            ..
        }
    ));
    let (request, reply) = tokio::time::timeout(wait, requests.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(request["messages"].to_string().contains("已说明修复方向"));
    assert!(request["messages"]
        .to_string()
        .contains("追问后状态卡在已收件"));
    assert!(request.get("tools").is_none());
    reply
        .send(json!({
            "kind":"propose","title":"检查追问回执","trigger":"用户报告追问状态卡住",
            "goal":"生成回执链的最小回归测试"
        }))
        .unwrap();
    hub.on_local_job_event(
        tokio::time::timeout(wait, reflected.recv())
            .await
            .unwrap()
            .unwrap(),
    );
    let ServerMsg::LoopIntents {
        result: Ok(pending),
    } = latest(&owner)
    else {
        panic!("no proposed Loop in the cloud");
    };
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].source_id, initial);
    assert!(crate::ledger::task::list(&hub.data).is_empty());
    hub.on_client("guest", ClientMsg::LoopIntents);
    assert!(
        matches!(latest(&other), ServerMsg::LoopIntents { result: Ok(items) } if items.is_empty())
    );
    let id = pending[0].id.clone();
    hub.on_client(
        "guest",
        ClientMsg::ReviewLoopIntent {
            id: id.clone(),
            approve: true,
        },
    );
    assert!(matches!(
        latest(&other),
        ServerMsg::LoopIntentReviewed { result: Err(_), .. }
    ));
    hub.on_client(
        "smc",
        ClientMsg::ReviewLoopIntent {
            id: id.clone(),
            approve: true,
        },
    );
    assert!(
        matches!(latest(&owner), ServerMsg::LoopIntentReviewed { result: Ok(items), .. } if items.is_empty())
    );
    assert!(crate::ledger::task::list(&hub.data).is_empty());

    // The following turn must finish later than the approval, even with a millisecond clock.
    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    hub.on_client("smc", room_ask("loop-new-turn", "追问后又卡住了"));
    let job = hub.jobs.values_mut().next().unwrap();
    job.life = Life::Inflight;
    let next = job.id.clone();
    let host = job_host(job).to_string();
    hub.finish_inflight(&host, &next, Phase::Done, "已收到反馈".into(), None);
    let (request, reply) = tokio::time::timeout(wait, requests.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(request["messages"].to_string().contains(&id));
    reply.send(json!({"kind":"match","id":id})).unwrap();
    hub.on_local_job_event(
        tokio::time::timeout(wait, reflected.recv())
            .await
            .unwrap()
            .unwrap(),
    );
    let cards = crate::ledger::task::list(&hub.data);
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].status, crate::ledger::task::TaskStatus::Planned);
    assert_eq!(cards[0].goal, "生成回执链的最小回归测试");
    assert_eq!(cards[0].source.submission_id, next);
    assert!(hub.jobs.is_empty(), "a Loop must not execute its draft");
    crate::agent::followup::drain(&initial);
    server.abort();
    std::fs::remove_dir_all(&hub.data).unwrap();
}

#[test]
fn stacked_chat_acknowledges_the_new_submission_without_reassigning_the_job() {
    let mut inner = scratch_inner("stacked-chat-receipt");
    let job = active_chat(&mut inner);
    let sender = Outbox::new();
    inner.clients.insert("smc".into(), sender.clone());
    let id = "chat-v1-test-epoch-followup";
    let text = "补充：只看刚才那一份";

    inner.on_client("smc", room_ask(id, text));
    inner.on_client("smc", room_ask(id, text));

    let frames = sender.inner.lock().unwrap();
    let mut saved = false;
    let mut receipts = 0;
    for frame in &frames.q {
        match serde_json::from_slice::<ServerMsg>(&frame.frame[4..]).unwrap() {
            ServerMsg::Msg { id: sent, .. } if sent == id => saved = true,
            ServerMsg::Prog {
                job_id,
                phase: Phase::Accepted,
                scope: Scope::Room,
                ..
            } if job_id == id => {
                assert!(saved, "routing receipt must follow the saved message");
                receipts += 1;
            }
            _ => {}
        }
    }
    assert_eq!(receipts, 1);
    assert_eq!(inner.jobs.len(), 1);
    assert_eq!(inner.jobs[&job].submission_id, "chat-start");
    assert_eq!(inner.followups[&job].len(), 1);
    assert_eq!(inner.followups[&job][0].text, text);
    assert_eq!(crate::agent::followup::drain(&job).len(), 1);
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn natural_design_worker_reply_is_an_ordinary_chat_followup() {
    let mut inner = scratch_inner("workertwo-as-ordinary-chat");
    let job = active_chat(&mut inner);
    let text = "回复 DESIGN_WORKER REF_100001：请先预览";

    inner.on_client("smc", room_ask("workertwo-followup", text));

    assert_eq!(inner.jobs.len(), 1);
    assert_eq!(inner.followups[&job][0].text, text);
    assert!(inner.dms.is_empty());
    assert_eq!(crate::agent::followup::drain(&job).len(), 1);
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[tokio::test]
async fn session_update_requires_public_prose_and_suppresses_rapid_repeats() {
    use super::super::{jobs::forward_local_chat, types::LocalJobEvent};
    use crate::agent::llm::Ev;

    let (ev_tx, ev_rx) = mpsc::channel(5);
    let (tx, mut rx) = mpsc::unbounded_channel();
    for event in [
        Ev::Status("正在查找".into()),
        Ev::Milestone("内部明细".into()),
        Ev::SessionProgress("已定位到任务书。".into()),
        Ev::SessionProgress("已定位到任务书。".into()),
        Ev::SessionProgress("已找到第二个位置。".into()),
    ] {
        ev_tx.send(event).await.unwrap();
    }
    drop(ev_tx);
    forward_local_chat("chat", ev_rx, &tx).await;
    assert!(matches!(
        rx.try_recv(),
        Ok(LocalJobEvent::Prog {
            phase: Phase::Thinking,
            ..
        })
    ));
    assert!(matches!(
        rx.try_recv(),
        Ok(LocalJobEvent::Prog {
            phase: Phase::Note,
            ..
        })
    ));
    assert!(matches!(
        rx.try_recv(),
        Ok(LocalJobEvent::SessionUpdate { job_id, text })
            if job_id == "chat" && text == "已定位到任务书。"
    ));
    assert!(
        rx.try_recv().is_err(),
        "rapid updates must not fill the chat"
    );
}

#[test]
fn session_update_is_private_and_preserves_the_final_reply() {
    use super::super::{outbox::Outbox, types::LocalJobEvent};
    let mut inner = scratch_inner("private-session-update");
    let id = active_chat(&mut inner);
    let job = inner.jobs.get_mut(&id).unwrap();
    job.scope = Scope::Dm;
    job.to = Some(RUMI.into());
    let requester = Outbox::new();
    let outsider = Outbox::new();
    inner.clients.insert("smc".into(), requester.clone());
    inner.clients.insert("other".into(), outsider.clone());
    let update = || LocalJobEvent::SessionUpdate {
        job_id: id.clone(),
        text: "已定位到任务书，正在核对验收结果。".into(),
    };
    inner.on_local_job_event(update());
    let to_requester: ServerMsg = {
        let queue = requester.inner.lock().unwrap();
        serde_json::from_slice(&queue.q.back().unwrap().frame[4..]).unwrap()
    };
    assert!(
        matches!(to_requester, ServerMsg::Msg { scope: Scope::Dm, text, .. } if text == "已定位到任务书，正在核对验收结果。")
    );
    assert!(outsider.inner.lock().unwrap().q.is_empty());
    let log = &inner.dms[&pair("smc", RUMI)];
    assert!(
        matches!(log.back(), Some(Hist::Msg { tag, .. }) if tag == rumi_core::protocol::TAG_SESSION_PROGRESS)
    );
    assert!(hist_line(log.back().unwrap()).is_none());
    assert!(inner.jobs[&id].life == Life::Inflight);

    inner.finish_inflight(HUB_CHAT_HOST, &id, Phase::Done, "已核对完毕。".into(), None);
    inner.on_local_job_event(update());
    let log = &inner.dms[&pair("smc", RUMI)];
    assert_eq!(log.len(), 2);
    assert!(
        matches!(log.back(), Some(Hist::Prog { phase: Phase::Done, text, .. }) if text == "已核对完毕。")
    );
    std::fs::remove_dir_all(&inner.data).unwrap();
}

async fn direct_terminal(
    inner: &mut Inner,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<super::super::types::LocalJobEvent>,
) -> (Phase, String) {
    direct_terminal_with_timeout(inner, rx, std::time::Duration::from_secs(2)).await
}

async fn direct_terminal_with_timeout(
    inner: &mut Inner,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<super::super::types::LocalJobEvent>,
    timeout: std::time::Duration,
) -> (Phase, String) {
    tokio::time::timeout(timeout, async {
        loop {
            let event = rx.recv().await.unwrap();
            let report = match &event {
                super::super::types::LocalJobEvent::Prog { phase, text, .. }
                    if matches!(phase, Phase::Done | Phase::Error) =>
                {
                    Some((*phase, text.clone()))
                }
                _ => None,
            };
            inner.on_local_job_event(event);
            if let Some(report) = report {
                break report;
            }
        }
    })
    .await
    .expect("direct action returned without a model")
}

#[test]
fn natural_progress_never_changes_the_explicit_task_lane() {
    use crate::ledger::task::{self, TaskRecord, TaskSource};

    let mut inner = scratch_inner("named-progress-visibility");
    for (id, title, deleted) in [
        ("private-progress", "本周发布", false),
        ("deleted-progress", "旧发布", true),
    ] {
        task::save(
            &inner.data,
            &TaskRecord {
                id: id.into(),
                title: title.into(),
                deleted,
                scope: "dm".into(),
                source: TaskSource {
                    from: "smc".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();
    }
    for text in ["本周发布进度如何？", "本周发布现在怎么样了"] {
        let id = inner
            .assign_checked(
                RUMI,
                Scope::Dm,
                "smc",
                Some(RUMI.into()),
                text.into(),
                AskFlags::task(None),
            )
            .unwrap();
        assert!(!inner.jobs[&id].foreground, "{text}");
    }
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[tokio::test]
async fn cardless_turn_starts_and_settles_despite_task_queue_write_failure() {
    let mut inner = scratch_inner("cardless-without-queue-write");
    let card = create(&mut inner, "不能写入队列的后台样本", None);
    let card_id = card["task_id"].as_str().unwrap();
    std::fs::create_dir(inner.data.join("log/queue.json.tmp")).unwrap();
    inner.scheduling = false;

    inner.on_client("smc", room_ask("plain-chat", "@rumi 简短问候"));
    let job = inner
        .jobs
        .values()
        .find(|job| job.submission_id == "plain-chat")
        .unwrap();
    assert!(job.chat && job.life == Life::Inflight);
    let id = job.id.clone();
    inner.finish_inflight(HUB_CHAT_HOST, &id, Phase::Done, "你好。".into(), None);
    assert!(!inner.jobs.contains_key(&id));
    assert!(inner.room.iter().any(|item| {
        matches!(item, Hist::Prog { job_id, phase: Phase::Done, text, .. }
            if job_id == &id && text == "你好。")
    }));
    assert_eq!(crate::ledger::task::list(&inner.data).len(), 1);
    assert!(inner.jobs[card_id].life == Life::Queued);
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn executor_lookup_filters_by_assignee_instead_of_backend() {
    use crate::ledger::task;
    use rumi_core::protocol::{TaskDispatchSpec, TaskInputBaseline, TaskOutputLocation};

    let mut inner = scratch_inner("executor-lookup-scope");
    for (scope, asker, runner, life, retired) in [
        (Scope::Dm, "smc", "worker", Life::Inflight, false),
        (Scope::Dm, "other", "worker", Life::Inflight, false),
        (Scope::Room, "smc", "worker", Life::Inflight, false),
        (Scope::Dm, "smc", "custom", Life::Queued, false),
        (Scope::Dm, "smc", "worker", Life::Inflight, true),
        (Scope::Dm, "smc", "custom", Life::Inflight, false),
        (Scope::Dm, "smc", "smc/laptop/custom", Life::Inflight, false),
        (Scope::Dm, "smc", "observer", Life::Inflight, false),
        (Scope::Dm, "smc", RUMI, Life::Inflight, false),
    ] {
        let id = rumi_core::protocol::nid();
        let job_id = inner
            .assign_checked(
                RUMI,
                scope,
                asker,
                None,
                format!("fixture {id}"),
                AskFlags::task(None),
            )
            .unwrap();
        task::save(
            &inner.data,
            &task::TaskRecord {
                id: job_id.clone(),
                scope: if scope == Scope::Room { "room" } else { "dm" }.into(),
                source: task::TaskSource {
                    from: asker.into(),
                    ..Default::default()
                },
                dispatch_spec: retired.then(|| TaskDispatchSpec {
                    input: TaskInputBaseline {
                        reference: "input".into(),
                        version: "v1".into(),
                    },
                    output: TaskOutputLocation {
                        reference: "output".into(),
                        subject: "result".into(),
                    },
                    executor: Some("retired-v1".into()),
                }),
                ..Default::default()
            },
        )
        .unwrap();
        let job = inner.jobs.get_mut(&job_id).unwrap();
        job.runner = runner.into();
        job.host = "test-runner".into();
        job.life = life;
        inner.on_task_event("test-runner", &job_id, "llm_session", &id, "已登记");
        assert_eq!(
            inner.jobs[&job_id].session_id,
            if life == Life::Inflight {
                id.as_str()
            } else {
                ""
            }
        );
    }
    let tasks = |scope, asker, channel| {
        super::super::session_route::visible_executor_tasks(&inner, scope, asker, channel)
    };
    assert_eq!(tasks(Scope::Dm, "smc", None).len(), 6);
    let rows = tasks(Scope::Dm, "smc", Some("worker"));
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row.executor == "worker"));
    assert_eq!(tasks(Scope::Dm, "smc", Some("custom")).len(), 2);
    assert_eq!(tasks(Scope::Dm, "smc", Some("observer")).len(), 1);
    assert_eq!(tasks(Scope::Dm, "smc", Some("llm"))[0].runner, RUMI);
    assert_eq!(tasks(Scope::Dm, "smc", Some("*/laptop/custom")).len(), 1);
    assert!(tasks(Scope::Dm, "smc", Some("other/laptop/custom")).is_empty());
    assert_eq!(tasks(Scope::Room, "smc", None).len(), 1);
    assert!(tasks(Scope::Dm, "stranger", None).is_empty());
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn natural_approval_and_followup_stay_in_chat_with_the_preceding_choice() {
    let mut inner = scratch_inner("natural-followup-history");
    inner.on_client("smc", room_ask("initial", "订单预览现在该怎么处理？"));
    let id = inner.jobs.keys().next().unwrap().clone();
    let job = inner.jobs.remove(&id).unwrap();
    let reply = "你选哪个？\nA. 看原环境\nB. 看预览环境";
    inner.emit_terminal(&job, Phase::Done, reply.into());

    for text in [
        "嗯",
        "做 B 吧",
        "那块还等我拍板不？",
        "查看 DESIGN_WORKER 会话",
        "Workerone 在忙什么？",
    ] {
        inner.on_client("smc", room_ask(&nid(), text));
        let id = inner.jobs.keys().next().unwrap().clone();
        let next = inner.jobs.remove(&id).unwrap();
        assert!(next.chat && !next.task && !next.managed, "{text}");
        let turns = crate::agent::rig_memory::load_turns(
            &inner.data.join("hist.json"),
            "room",
            "smc",
            "",
            RUMI,
        );
        assert!(turns.iter().any(|turn| turn.text == reply));
        assert_eq!(turns.last().unwrap().text, text);
    }
    assert!(crate::ledger::task::list(&inner.data).is_empty());
    std::fs::remove_dir_all(&inner.data).unwrap();
}

/// 把一条完整 chat.completion 拆成 OpenAI 流式 chunk（SSE）：
/// rig 循环现在走流式驱动，干跑 mock 必须回 text/event-stream。
fn completion_sse(completion: &Value) -> String {
    let choice = &completion["choices"][0];
    let msg = &choice["message"];
    let mut out = String::new();
    let mut push = |delta: Value, finish: Value| {
        out.push_str(&format!(
            "data: {}\n\n",
            json!({
                "id":"test","object":"chat.completion.chunk","created":1,"model":"mock",
                "choices":[{"index":0,"delta":delta,"finish_reason":finish}]
            })
        ));
    };
    let mut first = json!({"role":"assistant"});
    if let Some(content) = msg["content"].as_str() {
        first["content"] = json!(content);
    }
    if let Some(calls) = msg["tool_calls"].as_array() {
        first["tool_calls"] = json!(calls
            .iter()
            .enumerate()
            .map(|(i, call)| json!({
                "index": i,
                "id": call["id"],
                "type": "function",
                "function": {
                    "name": call["function"]["name"],
                    "arguments": call["function"]["arguments"],
                }
            }))
            .collect::<Vec<_>>());
    }
    push(first, json!(null));
    push(json!({}), choice["finish_reason"].clone());
    out.push_str("data: [DONE]\n\n");
    out
}

#[tokio::test]
async fn stacked_chat_is_sent_in_the_running_rig_jobs_next_completion() {
    use crate::agent::{followup, llm, model_gateway::ChatConfig, rig_loop};
    use tokio::{sync::oneshot, time::timeout};

    let mut inner = scratch_inner("stacked-rig");
    let id = active_chat(&mut inner);
    assert_eq!(job_host(&inner.jobs[&id]), HUB_CHAT_HOST);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let key = inner.data.join("test.key");
    std::fs::write(&key, "mock-key").unwrap();
    let config = ChatConfig {
        url: format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        ),
        key_file: key.to_string_lossy().into_owned(),
        ..Default::default()
    };
    let (calls_tx, mut calls) = mpsc::channel::<(Value, oneshot::Sender<Value>)>(2);
    let server = tokio::spawn(async move {
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                let calls_tx = calls_tx.clone();
                async move {
                    let (reply, response) = oneshot::channel();
                    calls_tx.send((body, reply)).await.unwrap();
                    axum::response::Response::builder()
                        .header("content-type", "text/event-stream")
                        .body(axum::body::Body::from(completion_sse(
                            &response.await.unwrap(),
                        )))
                        .unwrap()
                }
            }),
        );
        axum::serve(listener, app).await.unwrap();
    });
    let mut opts = llm::Opts::for_test();
    opts.cwd = inner.data.clone();
    opts.allow_tools = true;
    opts.source_job_id = Some(id.clone());
    opts.prompt = inner.jobs[&id].text.clone();
    let (ev_tx, mut events) = mpsc::channel(64);
    let (_cancel_tx, mut cancel) = tokio::sync::watch::channel(false);
    let run = tokio::spawn(async move { rig_loop::run(&opts, &ev_tx, &mut cancel, &config).await });
    let response = |message: Value, finish_reason: &str| {
        json!({
            "id": "test", "object": "chat.completion", "created": 1, "model": "mock",
            "choices": [{"index": 0, "message": message, "finish_reason": finish_reason}]
        })
    };
    let wait = std::time::Duration::from_secs(10);
    let (first, reply) = timeout(wait, calls.recv()).await.unwrap().unwrap();
    let followup = "补充：只看刚才那一份";
    assert!(!first["messages"].to_string().contains(followup));
    inner.on_client("smc", room_ask("chat-followup", followup));
    inner.on_client("smc", room_ask("chat-followup", followup));
    assert_eq!(inner.jobs.len(), 1);
    assert_eq!(inner.followups[&id].len(), 1);
    reply
        .send(response(
            json!({
                "role": "assistant", "content": "接下来查看资料清单。",
                "tool_calls": [{"id":"call-1", "type":"function", "function":{"name":"search","arguments":"{\"tree\":true}"}}]
            }),
            "tool_calls",
        ))
        .unwrap();

    let (second, reply) = timeout(wait, calls.recv()).await.unwrap().unwrap();
    assert_eq!(second["messages"].to_string().matches(followup).count(), 1);
    reply
        .send(response(
            json!({"role":"assistant", "content":"完成"}),
            "stop",
        ))
        .unwrap();
    let answer = timeout(wait, run).await.unwrap().unwrap().unwrap();
    let mut listed = false;
    while let Ok(event) = events.try_recv() {
        if let llm::Ev::ToolEvent {
            action,
            target,
            result,
        } = event
        {
            listed |= action == "列出文件" && result.starts_with("完成");
            if action == followup::INJECTED_ACTION {
                inner.on_task_event(HUB_CHAT_HOST, &id, &action, &target, &result);
            }
        }
    }
    assert!(listed);
    assert!(!inner.followups.contains_key(&id));
    inner.finish_inflight(HUB_CHAT_HOST, &id, Phase::Done, answer, None);
    assert!(inner.jobs.is_empty());
    assert!(crate::ledger::task::matching(&inner.data, |_| true).is_empty());
    server.abort();
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn session_stack_falls_back_once_and_does_not_cross_dialogues() {
    let mut inner = scratch_inner("stacked-session-fallback");
    let id = active_chat(&mut inner);
    inner.on_client("smc", room_ask("stack-one", "补充一"));
    inner.on_client("smc", room_ask("stack-two", "补充二"));
    inner.on_client("another", room_ask("another-room", "另一人的对话"));
    inner
        .clients
        .insert(RUMI.into(), super::super::outbox::Outbox::new());
    inner.on_client(
        "smc",
        ClientMsg::Dm {
            to: RUMI.into(),
            text: "这句只发私信".into(),
            ask: true,
            id: "another-dm".into(),
        },
    );
    let picture = Image {
        data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR4nGNgAAAAAgABSK+kcQAAAABJRU5ErkJggg==".into(),
        mime_type: "image/png".into(),
    };
    inner.on_client(
        "smc",
        ClientMsg::Ask {
            text: "看图".into(),
            to: None,
            runner: Some(RUMI.into()),
            images: vec![picture.clone()],
            id: "stack-image".into(),
        },
    );
    assert_eq!(inner.followups[&id].len(), 2);
    let image_job = inner
        .jobs
        .values()
        .find(|job| !job.images.is_empty())
        .unwrap();
    assert_eq!(image_job.images, [picture]);
    assert_eq!(
        inner.waiting_reason(image_job).unwrap(),
        format!("等待同一会话 {id} 收口")
    );
    for job in inner.jobs.values() {
        if job.asker == "another" || job.scope == Scope::Dm {
            assert!(inner.waiting_reason(job).is_none());
        }
    }
    assert!(inner.jobs.values().any(|job| job.scope == Scope::Dm));
    crate::agent::followup::drain(&id);
    inner.finish_inflight(HUB_CHAT_HOST, &id, Phase::Done, "首轮结束".into(), None);
    assert_eq!(inner.jobs.len(), 4);
    let followup_jobs: Vec<_> = inner
        .jobs
        .values()
        .filter(|job| job.submission_id.starts_with("chat-followup:"))
        .collect();
    assert_eq!(followup_jobs.len(), 1);
    assert_eq!(followup_jobs[0].text, "补充一\n\n补充二");
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn workspace_edit_grant_applies_only_to_rumi_and_can_be_revoked() {
    let mut inner = scratch_inner("edit-grant");
    inner.grant("guest", "guest", true);
    assert!(!inner.edit_granted("guest", RUMI));
    inner.grant("smc", "guest", true);
    assert!(inner.edit_granted("guest", RUMI));
    assert!(!inner.edit_granted("guest", "workerone"));
    inner.grant("smc", "guest", false);
    assert!(!inner.edit_granted("guest", RUMI));
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn cron_migrates_pending_first_run_into_normal_schedule_once() {
    use crate::integrations::cron::{self, RunStatus};

    let mut inner = scratch_inner("cron-first-run-migration");
    inner.machine.push("test-machine".into());
    let now = now_ms() as i64;
    let due = now - 500;
    let id = "legacy-cron";
    let log = inner.data.join("log");
    let dir = cron::dir(&log);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{id}.json"));
    let legacy = json!({
        "id": id, "name": "旧定时", "enabled": true, "confirm_first": true,
        "schedule": {"expr": "@every 1h"}, "tz": "UTC", "runner": "rumi", "machine": "test-machine",
        "created_by": {"from": "smc", "at": due - 3_600_000},
        "last_due": due, "next_run": due + 3_600_000,
        "runs": [{"run_id": "waiting", "cron_id": id, "status": "await_confirm", "due_at": due}]
    });
    std::fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();

    inner.cron_tick(now);
    inner.cron_tick(now + 1_000);

    let runs = cron::load_runs(&log, id);
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0].run_id, "waiting");
    assert_eq!(runs[0].status, RunStatus::Stopped);
    assert_eq!(runs[1].due_at, due);
    assert_eq!(runs[1].status, RunStatus::Started);
    assert!(runs[1].task_id.is_empty());
    assert!(inner.jobs.contains_key(&runs[1].job_id));
    assert!(crate::ledger::task::list(&inner.data).is_empty());
    assert_eq!(inner.jobs.len(), 1);
    let saved: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert!(saved.get("confirm_first").is_none());
    std::fs::remove_dir_all(&inner.data).unwrap();
}

fn cron_for_test(inner: &mut Inner, tag: &str) -> crate::integrations::cron::CronDef {
    use crate::integrations::cron::{CreatedBy, CronDef, OnFail, Schedule};

    inner.machine.push("test-machine".into());
    let mut def = CronDef {
        id: tag.into(),
        name: tag.into(),
        machine: "test-machine".into(),
        schedule: Schedule {
            expr: "@every 1h".into(),
            ..Default::default()
        },
        created_by: CreatedBy {
            from: "smc".into(),
            at: now_ms() as i64,
            ..Default::default()
        },
        on_fail: OnFail {
            pause_after: 1,
            ..Default::default()
        },
        ..Default::default()
    };
    def.card.acceptance = vec!["包含巡检结果".into()];
    crate::integrations::cron::save(&inner.data.join("log"), &def).unwrap();
    def
}

#[test]
fn cron_rejects_partial_machine_names() {
    use crate::integrations::cron;
    use rumi_core::protocol::CronAction;

    let mut inner = scratch_inner("cron-exact-machine");
    let mut def = cron_for_test(&mut inner, "exact-machine");
    for wrong in ["test", "test-machine-backup"] {
        def.machine = wrong.into();
        cron::save(&inner.data.join("log"), &def).unwrap();
        for action in [CronAction::Run, CronAction::Dry] {
            let error = inner.cron_control("smc", &def.id, action).unwrap_err();
            assert!(error.contains("本机不跑"), "{error}");
        }
        assert!(inner.jobs.is_empty());
    }
    def.machine = " TEST-MACHINE ".into();
    cron::save(&inner.data.join("log"), &def).unwrap();
    inner.cron_control("smc", &def.id, CronAction::Run).unwrap();
    assert_eq!(inner.jobs.len(), 1);
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn cron_put_defaults_to_local_machine_and_tick_claims_it() {
    use crate::integrations::cron::{self, RunStatus};

    let mut inner = scratch_inner("cron-machine-default");
    inner.machine.push("test-machine".into());
    // 缺省 machine：不再拒绝，空值即本机，连本机名都取不到时也认领。
    let input = json!({"name":"默认本机","schedule":{"expr":"@every 1h"},"tz":"UTC"});
    inner.cron_put("smc", &input.to_string()).unwrap();
    let log = inner.data.join("log");
    let def = cron::load_all(&log)
        .into_iter()
        .find(|d| d.name == "默认本机")
        .unwrap();
    assert!(def.machine.trim().is_empty());
    assert!(crate::hub::cron::machine_ok(&inner.machine, &def.machine));
    assert!(crate::hub::cron::machine_ok(&[], &def.machine));
    // 拨到应运行时刻：缺省 machine 的定义必须被本机调度器认领执行。
    let due = def.next_run;
    assert!(due > 0);
    inner.cron_tick(due);
    let saved = cron::load(&log, &def.id).unwrap();
    let run = saved.last().expect("到点必须落运行记录");
    assert_eq!(run.status, RunStatus::Started);
    assert!(inner.jobs.contains_key(&run.job_id));
    assert_eq!(saved.last_due, due);
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn cron_card_text_reaches_round_job_face() {
    use crate::integrations::cron::{self, RunStatus};

    let mut inner = scratch_inner("cron-card-text");
    inner.machine.push("test-machine".into());
    let body = "执行说明：先核对盘上基线，再动手改代码；不碰真实数据目录。";
    let input = json!({
        "name":"正文透传","schedule":{"expr":"@every 1h"},"tz":"UTC",
        "card":{"title":"探针卡","goal":"验证 text 透传","text":body}
    });
    inner.cron_put("smc", &input.to_string()).unwrap();
    let log = inner.data.join("log");
    let def = cron::load_all(&log)
        .into_iter()
        .find(|d| d.name == "正文透传")
        .unwrap();
    // create 不再丢 text：定义里原样保留，show 回读同样可见。
    assert_eq!(def.card.text, body);
    let shown = crate::integrations::cron::edit::show(&log, &def.id).unwrap();
    assert_eq!(shown["cron"]["card"]["text"], json!(body));
    inner.cron_tick(def.next_run);
    let saved = cron::load(&log, &def.id).unwrap();
    let run = saved.last().expect("到点必须落运行记录");
    assert_eq!(run.status, RunStatus::Started);
    // 轮次卡卡面（派给执行器的 job 正文）必须带上执行说明。
    let job = &inner.jobs[&run.job_id];
    assert!(job.text.contains(body), "{}", job.text);
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn cron_machine_mismatch_records_visible_failure_not_silent_skip() {
    use crate::integrations::cron::{self, RunStatus};

    let mut inner = scratch_inner("cron-machine-mismatch");
    let mut def = cron_for_test(&mut inner, "mismatch");
    def.machine = "other-machine".into();
    let now = now_ms() as i64;
    let due = now - 500;
    def.created_by.at = due - 3_600_000;
    def.next_run = due;
    let log = inner.data.join("log");
    cron::save(&log, &def).unwrap();

    inner.cron_tick(now);

    // 到点没跑必须落一条 failed 运行并带原因，不许静默 continue。
    let saved = cron::load(&log, &def.id).unwrap();
    let run = saved.last().expect("机器对不上也要落记录");
    assert_eq!(run.status, RunStatus::Failed);
    assert!(run.reason.contains("other-machine"), "{}", run.reason);
    assert!(run.reason.contains("test-machine"), "{}", run.reason);
    assert!(run.reason.contains("到点未执行"), "{}", run.reason);
    assert!(inner.jobs.is_empty());
    assert_eq!(saved.last_due, run.due_at);
    assert!(saved.fail_streak >= 1);
    // cron_for_test 的 pause_after=1：连续失败自动暂停，状态不再是绿色启用。
    assert!(!saved.enabled);
    assert!(saved.paused_reason.contains("失败"));
    assert_eq!(cron::load_runs(&log, &def.id).len(), 1);
    // 同一应运行时刻不重复记失败。
    inner.cron_tick(now + 1_000);
    assert_eq!(cron::load_runs(&log, &def.id).len(), 1);
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn cron_paused_task_closes_run_and_next_due_fires() {
    use crate::integrations::cron::{self, CronRun, RunStatus};
    use crate::ledger::task::{self, TaskRecord, TaskStatus};

    let mut inner = scratch_inner("cron-paused-close");
    let mut def = cron_for_test(&mut inner, "paused-close");
    def.schedule.expr = "@every 15m".into();
    let now = now_ms() as i64;
    let anchor = now - 40 * 60_000;
    let due1 = anchor + 15 * 60_000;
    let due2 = anchor + 30 * 60_000;
    def.created_by.at = anchor;
    def.last_due = due1;
    def.next_run = due2;
    def.runs.push(CronRun {
        run_id: "r-paused".into(),
        cron_id: def.id.clone(),
        due_at: due1,
        fired_at: due1,
        task_id: "paused-card".into(),
        status: RunStatus::Started,
        ..Default::default()
    });
    let log = inner.data.join("log");
    cron::save(&log, &def).unwrap();
    task::save(
        &inner.data,
        &TaskRecord {
            id: "paused-card".into(),
            status: TaskStatus::Paused,
            result: "重启后失联，暂停等待人工核对".into(),
            ..Default::default()
        },
    )
    .unwrap();

    // paused 是可收口状态；收口前 busy 成立，下一到期轮按 skip 会被跳过（缺陷基线）。
    let rec = task::load(&inner.data, "paused-card").unwrap();
    assert_eq!(
        crate::hub::cron::run_status(&rec),
        Some(RunStatus::Stopped)
    );
    assert!(crate::hub::cron::busy(&def));
    let (before, _) = crate::hub::cron::decide(&def, now);
    assert!(matches!(
        before,
        crate::hub::cron::Decision::Skip { reason, .. } if reason == "上次运行未结束，本次跳过"
    ));

    inner.cron_tick(now);

    let saved = cron::load(&log, &def.id).unwrap();
    let closed = saved
        .runs
        .iter()
        .find(|run| run.run_id == "r-paused")
        .expect("paused 轮次的运行记录必须还在");
    assert_eq!(closed.status, RunStatus::Stopped);
    assert_eq!(closed.ended_at, now);
    // paused 收口不算失败：不累计连续失败，也不触发自动暂停。
    assert_eq!(saved.fail_streak, 0);
    assert!(saved.enabled);
    // 下一到期轮不再因「上次运行未结束」被跳过，正常派发。
    let next = saved.last().expect("下一到期轮必须落运行记录");
    assert_ne!(next.run_id, "r-paused");
    assert_eq!(next.due_at, due2);
    assert_eq!(next.status, RunStatus::Started);
    assert!(inner.jobs.contains_key(&next.job_id));
    assert_eq!(saved.last_due, due2);
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn cron_machine_names_cover_short_hostname() {
    // 设备身份（client/device.rs）用 hostname -s；hub 认领 cron 的机器名必须包含它，
    // 否则全名带 .local 等后缀时精确比对永远不中。
    let Ok(out) = std::process::Command::new("hostname").arg("-s").output() else {
        return;
    };
    let short = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() || short.is_empty() {
        return;
    }
    let names = crate::hub::cron::machine_names();
    assert!(
        crate::hub::cron::machine_ok(&names, &short),
        "本机短名 {short} 不在 {names:?}"
    );
}

#[test]
fn cron_tool_local_gates_writes_by_owner_and_merges_patch() {
    use crate::agent::tools::cron::CronToolRequest;
    use crate::integrations::cron;
    use rumi_core::protocol::CronAction;

    let mut inner = scratch_inner("cron-tool-local");
    let def = cron_for_test(&mut inner, "tool-local");
    let log = inner.data.join("log");

    // 新建：省略 from 时创建人记为工作区主人。
    let fresh = json!({"name":"对话新建","schedule":{"expr":"@every 2h"},"machine":"test-machine"});
    let receipt = inner
        .cron_tool_local(CronToolRequest::Put {
            def: serde_json::to_string(&fresh).unwrap(),
            from: None,
        })
        .expect("主人可建");
    assert_eq!(receipt["phase"], "saved");
    let created = cron::load_all(&log)
        .into_iter()
        .find(|d| d.name == "对话新建")
        .expect("新定义落盘");
    assert_eq!(created.created_by.from, "smc");

    // 增量更新在 Hub 锁内合并：省略 from 回落工作区主人（也是创建人）。
    let receipt = inner
        .cron_tool_local(CronToolRequest::Patch {
            id: def.id.clone(),
            patch: json!({"name":"改名后的巡检"}),
            from: None,
        })
        .expect("主人可改");
    assert_eq!(receipt["phase"], "updated");
    assert_eq!(receipt["changed"]["name"], json!("改名后的巡检"));
    assert_eq!(cron::load(&log, &def.id).unwrap().name, "改名后的巡检");

    // 非创建人/非主人不能删。
    let error = inner
        .cron_tool_local(CronToolRequest::Control {
            id: def.id.clone(),
            action: CronAction::Delete,
            from: Some("outsider".into()),
        })
        .unwrap_err();
    assert!(error.contains("不能操作"), "{error}");
    assert!(cron::load(&log, &def.id).is_some());

    // 主人删除：定义移除。
    let receipt = inner
        .cron_tool_local(CronToolRequest::Control {
            id: def.id.clone(),
            action: CronAction::Delete,
            from: None,
        })
        .expect("主人可删");
    assert!(receipt["note"].as_str().unwrap().contains("已删除"));
    assert!(cron::load(&log, &def.id).is_none());
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn cron_only_runs_write_results_in_cron_without_task_cards() {
    use crate::integrations::cron::{self, RunStatus};
    use rumi_core::protocol::{CronAction, QUEUE_SKIPPED};

    let mut inner = scratch_inner("cron-run-only");
    let def = cron_for_test(&mut inner, "run-only");
    let log = inner.data.join("log");
    for (action, phase, result, expected) in [
        (
            CronAction::Run,
            Phase::Done,
            "结论：无变化",
            RunStatus::Checked,
        ),
        (
            CronAction::Dry,
            Phase::Error,
            QUEUE_SKIPPED,
            RunStatus::Skipped,
        ),
        (CronAction::Run, Phase::Error, STOPPED, RunStatus::Stopped),
        (
            CronAction::Run,
            Phase::Done,
            "已创建任务卡",
            RunStatus::Failed,
        ),
    ] {
        inner.cron_control("smc", &def.id, action).unwrap();
        let started = cron::load(&log, &def.id).unwrap().last().unwrap().clone();
        assert_eq!(started.status, RunStatus::Started);
        assert!(started.task_id.is_empty());
        assert!(inner.task_pool("smc").turns.is_empty());
        assert!(super::super::scheduler::load_queue(&inner.data)
            .unwrap()
            .contains_key(&started.job_id));
        let job = inner.jobs.get_mut(&started.job_id).unwrap();
        assert!(job.cron_only());
        assert!(job.text.contains("包含巡检结果"));
        if matches!(action, CronAction::Dry) {
            assert!(job.text.contains("试跑不允许 `progress`"));
            assert!(!job.text.contains("本轮用 rumi_task.create"));
        }
        job.life = Life::Inflight;
        job.host = "test-runner".into();
        inner.on_job_prog(
            "test-runner",
            started.job_id.clone(),
            Phase::Note,
            "正在巡检".into(),
            None,
        );
        inner.finish_inflight("test-runner", &started.job_id, phase, result.into(), None);
        let saved = cron::load(&log, &def.id).unwrap();
        let recorded = saved.last().unwrap();
        assert_eq!(recorded.status, expected);
        assert!(recorded.ended_at > 0);
        assert!(recorded.task_id.is_empty());
        if expected == RunStatus::Failed {
            assert!(recorded.reason.contains("缺少本轮对应的成功工具回执"));
            assert!(!saved.enabled);
        } else {
            assert_eq!(recorded.reason, result);
            assert!(saved.enabled);
        }
    }
    assert_eq!(cron::load_runs(&log, &def.id).len(), 4);
    assert!(crate::ledger::task::list(&inner.data).is_empty());
    assert!(!inner.data.join("hist.json").exists());
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn cron_watch_skips_unchanged_inputs_after_restart_and_surfaces_a_missing_source() {
    use crate::integrations::cron::{self, RunStatus, Watch};
    use rumi_core::protocol::CronAction;

    let mut inner = scratch_inner("cron-watch");
    let mut def = cron_for_test(&mut inner, "watch");
    let log = inner.data.join("log");
    let notes = inner.data.join("notes");
    std::fs::create_dir_all(&notes).unwrap();
    let source = notes.join("decision.md");
    std::fs::write(&source, "pending").unwrap();
    def.watch = Some(Watch {
        notes: vec!["decision".into()],
        ..Default::default()
    });
    cron::save(&log, &def).unwrap();
    inner.cron_control("smc", &def.id, CronAction::Run).unwrap();
    let started = cron::load(&log, &def.id).unwrap().last().unwrap().clone();
    let job = inner.jobs.get_mut(&started.job_id).unwrap();
    job.life = Life::Inflight;
    job.host = "test-runner".into();
    let result = json!({"kind":"no_change","reason":"待决未变","evidence":"待决仍为 pending"});
    inner.finish_inflight(
        "test-runner",
        &started.job_id,
        Phase::Done,
        result.to_string(),
        None,
    );
    assert_eq!(
        cron::load(&log, &def.id).unwrap().last().unwrap().status,
        RunStatus::NoChange
    );
    inner.jobs = super::super::scheduler::load_queue(&inner.data).unwrap();

    let due = def.created_by.at + 3_600_000;
    let mut saved = cron::load(&log, &def.id).unwrap();
    saved.next_run = due;
    cron::save(&log, &saved).unwrap();
    std::fs::write(&source, "pending").unwrap();
    inner.cron_tick(due);
    let saved = cron::load(&log, &def.id).unwrap();
    let skipped = saved.last().unwrap();
    assert_eq!(skipped.status, RunStatus::NoChange);
    assert!(skipped.job_id.is_empty());
    assert!(inner.jobs.is_empty());

    std::fs::remove_file(&source).unwrap();
    inner.cron_tick(saved.next_run);
    let saved = cron::load(&log, &def.id).unwrap();
    assert_eq!(saved.last().unwrap().status, RunStatus::Failed);
    assert!(saved.last().unwrap().reason.contains("decision"));
    assert!(inner.jobs.is_empty());

    std::fs::write(&source, "approved").unwrap();
    inner
        .cron_control("smc", &def.id, CronAction::Resume)
        .unwrap();
    let mut saved = cron::load(&log, &def.id).unwrap();
    saved.next_run = due + 7_200_000;
    cron::save(&log, &saved).unwrap();
    inner.cron_tick(saved.next_run);
    assert_eq!(
        cron::load(&log, &def.id).unwrap().last().unwrap().status,
        RunStatus::Started
    );
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn cron_follows_latest_verified_task_and_resumes_after_cancellation() {
    use crate::integrations::cron::{self, RunStatus, Watch};
    use crate::ledger::task::{self, TaskRecord, TaskStatus};

    let mut inner = scratch_inner("cron-follow-latest");
    let mut def = cron_for_test(&mut inner, "follow-latest");
    let data = inner.data.clone();
    let log = data.join("log");
    def.watch = Some(Watch {
        follow_latest_task: true,
        ..Default::default()
    });
    def.next_run = def.created_by.at + 3_600_000;
    cron::save(&log, &def).unwrap();
    let tick = |inner: &mut Inner| {
        inner.cron_tick(cron::load(&log, &def.id).unwrap().next_run);
        cron::load(&log, &def.id).unwrap().last().unwrap().clone()
    };
    let finish = |inner: &mut Inner, run: &cron::CronRun, report: Value| {
        assert_eq!(run.status, RunStatus::Started);
        let job = inner.jobs.get_mut(&run.job_id).unwrap();
        job.life = Life::Inflight;
        job.host = "test-runner".into();
        inner.finish_inflight(
            "test-runner",
            &run.job_id,
            Phase::Done,
            report.to_string(),
            None,
        );
    };
    let create = |inner: &mut Inner, run: &cron::CronRun, id: &str, status| {
        task::save(
            &data,
            &TaskRecord {
                id: id.into(),
                status,
                created_ms: run.fired_at as u64,
                ..Default::default()
            },
        )
        .unwrap();
        task::record_tool_event(
            &data,
            &run.job_id,
            "管理任务",
            &format!("create {id}"),
            "完成",
            "rumi",
        )
        .unwrap();
        finish(
            inner,
            run,
            json!({
                "kind":"progress", "task_id":id, "reason":"派单",
                "evidence":"建卡回执", "next_step":"等待交付"
            }),
        );
    };
    let checked = json!({"kind":"checked", "reason":"已检查", "evidence":"回读任务"});
    let first = tick(&mut inner);
    finish(&mut inner, &first, checked.clone());
    let dispatch = tick(&mut inner);
    create(&mut inner, &dispatch, "first-card", TaskStatus::Paused);

    let observed = tick(&mut inner);
    assert!(inner.jobs[&observed.job_id]
        .text
        .contains("观察任务：first-card"));
    finish(
        &mut inner,
        &observed,
        json!({
            "kind":"blocked", "reason":"独立验收失败", "evidence":"回读当前回执",
            "next_step":"等待发起人决定"
        }),
    );
    let skipped = tick(&mut inner);
    assert_eq!(skipped.status, RunStatus::NoChange);
    assert!(skipped.job_id.is_empty() && inner.jobs.is_empty());

    let mut old = task::load(&data, "first-card").unwrap();
    old.status = TaskStatus::Cancelled;
    task::save(&data, &old).unwrap();
    let resumed = tick(&mut inner);
    create(&mut inner, &resumed, "second-card", TaskStatus::Queued);
    let next = tick(&mut inner);
    assert!(inner.jobs[&next.job_id]
        .text
        .contains("观察任务：second-card"));
    assert!(!inner.jobs[&next.job_id].text.contains("first-card"));
    finish(&mut inner, &next, checked);

    old.result = "历史卡补记".into();
    task::save(&data, &old).unwrap();
    assert_eq!(tick(&mut inner).status, RunStatus::NoChange);
    assert!(inner.jobs.is_empty());
    std::fs::remove_dir_all(&data).unwrap();
}

#[test]
fn cron_progress_requires_matching_write_receipt_and_output_change() {
    use crate::integrations::cron::{self, RunStatus, Watch};
    use rumi_core::protocol::CronAction;

    let mut inner = scratch_inner("cron-receipt");
    let mut def = cron_for_test(&mut inner, "progress");
    let log = inner.data.join("log");
    let notes = inner.data.join("notes");
    std::fs::create_dir_all(&notes).unwrap();
    std::fs::write(notes.join("decision.md"), "input").unwrap();
    std::fs::write(notes.join("delivery.md"), "old").unwrap();
    def.watch = Some(Watch {
        notes: vec!["decision".into()],
        output_notes: vec!["delivery".into()],
        ..Default::default()
    });
    cron::save(&log, &def).unwrap();
    for (target, contents, expected) in [
        ("edit ledger", "different", RunStatus::Failed),
        ("edit delivery", "different", RunStatus::Failed),
        ("edit delivery", "verified", RunStatus::Progress),
    ] {
        inner.cron_control("smc", &def.id, CronAction::Run).unwrap();
        let started = cron::load(&log, &def.id).unwrap().last().unwrap().clone();
        let job = inner.jobs.get_mut(&started.job_id).unwrap();
        job.life = Life::Inflight;
        job.host = "test-runner".into();
        std::fs::write(notes.join("delivery.md"), contents).unwrap();
        inner.on_task_event("test-runner", &started.job_id, "管理笔记", target, "完成");
        let result = json!({
            "kind":"progress", "reason":"交付已更新", "evidence":"回读交付",
            "next_step":"负责人验收", "note":"delivery.md"
        });
        inner.finish_inflight(
            "test-runner",
            &started.job_id,
            Phase::Done,
            result.to_string(),
            None,
        );
        assert_eq!(
            cron::load(&log, &def.id).unwrap().last().unwrap().status,
            expected
        );
    }
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn retired_self_heal_never_dispatches_and_keeps_its_history() {
    use crate::integrations::cron::{self, RunStatus, Watch};
    use rumi_core::protocol::CronAction;

    let mut inner = scratch_inner("retired-self-heal");
    let mut def = cron_for_test(&mut inner, "retired-review");
    let log = inner.data.join("log");
    def.watch = Some(Watch {
        recheck_minutes: 1,
        ..Default::default()
    });
    cron::save(&log, &def).unwrap();
    inner.cron_control("smc", &def.id, CronAction::Run).unwrap();
    inner.save_queue().unwrap();
    let mut legacy = serde_json::to_value(cron::load(&log, &def.id).unwrap()).unwrap();
    legacy["self_heal"] = json!({"min_count": 1});
    legacy["runs"][0]["sigs"] = json!(["previous-signature"]);
    assert!(inner
        .cron_put("smc", &legacy.to_string())
        .unwrap_err()
        .contains("已下线"));
    let path = cron::dir(&log).join(format!("{}.json", def.id));
    std::fs::write(&path, legacy.to_string()).unwrap();

    inner.jobs = super::super::scheduler::load_queue(&inner.data).unwrap();
    assert!(inner.jobs.is_empty());
    inner.cron_tick(def.next_run + 3_600_000);
    let saved = cron::load(&log, &def.id).unwrap();
    assert!(!saved.enabled && saved.next_run == 0);
    assert_eq!(saved.runs.len(), 1);
    assert_eq!(saved.runs[0].status, RunStatus::Stopped);
    assert_eq!(saved.runs[0].sigs, ["previous-signature"]);
    assert_eq!(cron::read_runs(&log, &def.id).unwrap(), saved.runs);
    for action in [CronAction::Run, CronAction::Dry, CronAction::Resume] {
        assert!(inner
            .cron_control("smc", &def.id, action)
            .unwrap_err()
            .contains("已下线"));
    }
    assert!(inner
        .cron_put("smc", &serde_json::to_string(&def).unwrap())
        .is_err());
    assert!(inner.jobs.is_empty());
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn cron_only_interrupted_run_is_not_replayed_after_restart() {
    use crate::integrations::cron::{self, RunStatus};
    use rumi_core::protocol::CronAction;

    let mut inner = scratch_inner("cron-run-interrupted");
    let def = cron_for_test(&mut inner, "interrupted");
    let log = inner.data.join("log");
    inner.cron_control("smc", &def.id, CronAction::Run).unwrap();
    let started = cron::load(&log, &def.id).unwrap().last().unwrap().clone();
    inner.jobs.get_mut(&started.job_id).unwrap().life = Life::Inflight;
    inner.save_queue().unwrap();
    inner.jobs = super::super::scheduler::load_queue(&inner.data).unwrap();
    inner.cron_tick(now_ms() as i64);
    let saved = cron::load(&log, &def.id).unwrap();
    assert_eq!(saved.last().unwrap().status, RunStatus::Failed);
    assert!(saved.last().unwrap().reason.contains("不会自动重跑"));
    assert!(inner.jobs.is_empty());
    std::fs::remove_dir_all(&inner.data).unwrap();
}

fn test_dispatch() -> Option<rumi_core::protocol::TaskDispatchSpec> {
    Some(
        serde_json::from_value(json!({
            "input": {"reference": "fixture/snapshot", "version": "v1"},
            "output": {"reference": "fixture/output", "subject": "第 1 行"}
        }))
        .unwrap(),
    )
}

fn create(inner: &mut Inner, text: &str, to: Option<String>) -> serde_json::Value {
    inner
        .task_tool_local(crate::agent::tools::task::TaskToolRequest::Create {
            text: text.into(),
            runner: "rumi".into(),
            to,
            priority: 0,
            resources: Vec::new(),
            depends_on: Vec::new(),
            from: "smc".into(),
            acceptance: vec!["回读常量原文".into()],
            dispatch: test_dispatch(),
        })
        .expect("工具建卡应成功")
}

#[test]
fn external_plan_reports_update_existing_steps_and_reject_duplicate_ids() {
    let mut inner = scratch_inner("external-plan");
    let created = create(&mut inner, "检查样本原文", None);
    let id = created["task_id"].as_str().unwrap();
    let host = "workerone";
    let out = Outbox::new();
    inner.clients.insert(host.into(), out.clone());
    let job = inner.jobs.get_mut(id).unwrap();
    job.host = host.into();
    job.life = Life::Inflight;

    let item = json!({"id":"step-1","title":"回读样本","status":"pending"});
    let plan = |items| ClientMsg::Plan {
        job_id: id.into(),
        items: serde_json::from_value(items).unwrap(),
        meta: None,
        meta_only: false,
    };
    inner.on_client(host, plan(json!([item])));
    let record = crate::ledger::task::load(&inner.data, id).unwrap();
    assert_eq!(record.steps.len(), 1);
    assert_eq!(record.steps[0].title, "核对：回读样本");

    inner.on_client(host, plan(json!([item, item])));
    assert_eq!(
        crate::ledger::task::load(&inner.data, id).unwrap().steps,
        record.steps
    );
    assert!(out.inner.lock().unwrap().q.iter().any(|entry| matches!(
        serde_json::from_slice::<ServerMsg>(&entry.frame[4..]),
        Ok(ServerMsg::PlanRejected { job_id, reason }) if job_id == id && reason.contains("唯一")
    )));
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn restart_pauses_an_interrupted_dispatch_without_replaying_it() {
    use crate::ledger::task::{self, TaskStatus};

    let mut inner = scratch_inner("restart-active-dispatch");
    let created = create(&mut inner, "检查样本原文", None);
    let id = created["task_id"].as_str().unwrap();
    let job = inner.jobs.get_mut(id).unwrap();
    job.life = Life::Inflight;
    let job = job.clone();
    inner.save_queue().unwrap();
    inner.archive(&job, "inflight", "");
    assert_eq!(
        task::load(&inner.data, id).unwrap().status,
        TaskStatus::Running
    );

    inner.jobs = super::super::scheduler::load_queue(&inner.data).unwrap();
    assert!(inner.reconcile_running_task_liveness(None, now_ms()));
    let paused = task::load(&inner.data, id).unwrap();
    assert_eq!(paused.status, TaskStatus::Paused);
    assert_eq!(paused.acceptance, ["回读常量原文"]);
    assert!(paused.result.contains(task::EXECUTION_LOST_NOTE));
    assert!(inner.jobs.is_empty());
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn restart_keeps_delivered_evidence_and_discards_stale_queue_entry() {
    use crate::ledger::task::{self, TaskStatus};
    use rumi_core::protocol::AcceptanceResult;

    let mut inner = scratch_inner("restart-delivered-dispatch");
    let created = create(&mut inner, "核对样本第一行", None);
    let id = created["task_id"].as_str().unwrap();
    let queue_path = inner.data.join("log/queue.json");
    let stale_queue = std::fs::read(&queue_path).unwrap();
    assert!(super::super::scheduler::load_queue(&inner.data)
        .unwrap()
        .contains_key(id));
    let job = inner.jobs.get_mut(id).unwrap();
    job.life = Life::Inflight;
    job.host = HUB_CHAT_HOST.into();
    inner.save_queue().unwrap();
    inner.finish_inflight(
        HUB_CHAT_HOST,
        id,
        Phase::Done,
        "样本第一行原文".into(),
        None,
    );
    let mut delivered = task::load(&inner.data, id).unwrap();
    delivered.dispatch_spec.as_mut().unwrap().executor = Some("retired-v1".into());
    task::save(&inner.data, &delivered).unwrap();
    let receipt = delivered.receipt_ref().unwrap();
    assert_eq!(delivered.status, TaskStatus::Paused);

    std::fs::write(&queue_path, stale_queue).unwrap();
    inner.jobs = super::super::scheduler::load_queue(&inner.data).unwrap();
    assert!(inner.jobs.is_empty());
    assert_eq!(std::fs::read_to_string(&queue_path).unwrap(), "[]");
    let verified = inner
        .verify_task(
            "smc",
            id,
            vec![AcceptanceResult {
                text: "回读常量原文".into(),
                result: "pass".into(),
                evidence: "独立回读核对：样本第一行原文".into(),
                step: 0,
            }],
            Some(receipt),
        )
        .unwrap();
    assert_eq!(verified.status, TaskStatus::Done);
    assert_eq!(verified.current_delivery_result(), "样本第一行原文");
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn restart_pauses_only_tasks_with_a_retired_adapter() {
    use crate::ledger::task::{self, TaskStatus, RETIRED_ADAPTER};

    let mut inner = scratch_inner("restart-retired-adapter");
    let old = create(&mut inner, "历史任务", None);
    let id = old["task_id"].as_str().unwrap();
    let current = create(&mut inner, "普通新任务", None);
    let current_id = current["task_id"].as_str().unwrap();
    let path = inner.data.join("log/task").join(format!("{id}.json"));
    let mut snapshot = serde_json::to_value(task::load(&inner.data, id).unwrap()).unwrap();
    snapshot["dispatch_spec"]["executor"] = json!("retired-v1");
    snapshot["result"] = json!("原执行进度");
    snapshot["historical_sessions"] = json!([{"id":"old-session","result":"原始证据"}]);
    std::fs::write(&path, serde_json::to_vec_pretty(&snapshot).unwrap()).unwrap();

    let error = inner.job_request(id).err().unwrap();
    assert_eq!(error, RETIRED_ADAPTER);
    inner.jobs = super::super::scheduler::load_queue(&inner.data).unwrap();
    assert!(!inner.jobs.contains_key(id));
    assert!(inner.jobs.contains_key(current_id));
    let card = task::load(&inner.data, id).unwrap();
    assert_eq!(card.status, TaskStatus::Paused);
    assert!(card.result.starts_with("原执行进度"));
    assert!(card.result.ends_with(RETIRED_ADAPTER));
    assert_eq!(
        crate::task_ops::continue_request(&card, None)
            .err()
            .as_deref(),
        Some(RETIRED_ADAPTER)
    );
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(
        saved["historical_sessions"],
        snapshot["historical_sessions"]
    );
    assert_eq!(saved["dispatch_spec"], snapshot["dispatch_spec"]);
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn resuming_a_pinned_local_command_uses_the_same_executor_without_a_remote_seat() {
    use crate::ledger::task::{self, TaskStatus};

    let mut hub = scratch_inner("resume-pinned-local-command");
    hub.machine.push("fixture-mac".into());
    let executor = hub.data.join("executors/beta");
    std::fs::create_dir_all(&executor).unwrap();
    std::fs::write(
        executor.join("executor.json"),
        r#"{"id":"beta","local":true,"command":"beta-fixture"}"#,
    )
    .unwrap();
    let id = create(&mut hub, "非交互构建验证", None)["task_id"]
        .as_str()
        .unwrap()
        .to_owned();
    hub.jobs.clear();
    let mut record = task::load(&hub.data, &id).unwrap();
    record.status = TaskStatus::Paused;
    record.runner = "beta".into();
    record.execution_device = "fixture-mac".into();
    task::save(&hub.data, &record).unwrap();

    hub.continue_task("smc", &id, "继续").unwrap();
    let resumed = hub.jobs.values().next().unwrap();
    assert_eq!(resumed.runner, "*/fixture-mac/beta");
    assert!(hub.eligible(resumed));
    let (host, request) = hub.job_request(&resumed.id).unwrap().unwrap();
    assert_eq!(host, HUB_CHAT_HOST);
    assert!(!hub.uses_external_executor(&resumed.runner));
    assert!(matches!(request, Some(ServerMsg::Job { voice, .. }) if voice == "beta"));
    assert!(hub.runner_host("*/other-mac/beta").is_none());
    assert!(hub.runner_host("other/fixture-mac/beta").is_none());
    record.runner = resumed.runner.clone();
    hub.editor = Some("beta".into());
    assert!(hub
        .ensure_independent_verify_allowed("beta", &record)
        .is_err());

    std::fs::remove_dir_all(&hub.data).unwrap();
}

#[test]
fn registered_executors_share_the_same_dispatch_and_archive_rules() {
    use crate::{executor, ledger::task};

    let mut inner = scratch_inner("registered-executors");
    assert!(executor::list_active_names(&inner.data).is_empty());
    assert!(inner.resolve_runner(Some("worker-alpha")).is_err());
    assert!(inner.runner_host("worker-alpha").is_none());
    let registry = inner.data.join("executors");
    let dir = registry.join("worker-alpha");
    let beta = registry.join("worker-beta");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir_all(&beta).unwrap();
    std::fs::write(
        dir.join("executor.json"),
        r#"{"id":"worker-alpha","local":true}"#,
    )
    .unwrap();
    std::fs::write(
        beta.join("executor.json"),
        r#"{"id":"worker-beta","local":true}"#,
    )
    .unwrap();
    std::fs::write(dir.join("duty.md"), "本地执行职责").unwrap();
    let result = inner
        .task_tool_local(crate::agent::tools::task::TaskToolRequest::Create {
            text: "检查样本记录".into(),
            runner: "worker-alpha".into(),
            to: None,
            priority: 0,
            resources: Vec::new(),
            depends_on: Vec::new(),
            from: "smc".into(),
            acceptance: vec!["回读常量原文".into()],
            dispatch: test_dispatch(),
        })
        .unwrap();
    let id = result["task_id"].as_str().unwrap();
    assert_eq!(task::load(&inner.data, id).unwrap().runner, "worker-alpha");
    assert_eq!(job_host(&inner.jobs[id]), HUB_CHAT_HOST);
    let (host, request) = inner.job_request(id).unwrap().unwrap();
    assert_eq!(host, HUB_CHAT_HOST);
    assert!(matches!(
        request,
        Some(ServerMsg::Job { voice, duty, .. })
            if voice == "worker-alpha" && duty == "本地执行职责"
    ));
    inner
        .continue_task("smc", id, "/reassign worker-beta")
        .unwrap();
    assert_eq!(task::load(&inner.data, id).unwrap().runner, "worker-beta");
    assert_eq!(job_host(inner.jobs.values().next().unwrap()), HUB_CHAT_HOST);

    let error = inner.resolve_runner(Some("not-an-executor")).unwrap_err();
    assert!(error.contains("未知执行器") && error.contains("worker-alpha"));

    std::fs::write(
        dir.join("executor.json"),
        r#"{"id":"worker-alpha","local":true,"archived":true}"#,
    )
    .unwrap();
    assert!(inner.resolve_runner(Some("worker-alpha")).is_err());
    assert!(inner.assignee_missing("worker-alpha"));
    assert!(inner.runner_host("worker-alpha").is_none());
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn dispatch_recognizes_linked_devices_without_seats() {
    let mut inner = scratch_inner("linked-device-without-seat");
    crate::client::device::save_linked_devices(&inner.data, vec!["host.example".into()]).unwrap();
    assert_eq!(
        inner.resolve_runner(Some("*/host/rumi")).unwrap(),
        "*/host.example/rumi"
    );
    let target = "smc/host.example/rumi";
    let result = create(&mut inner, "检查固定设备上的样本", None);
    let id = result["task_id"].as_str().unwrap();
    inner
        .continue_task("smc", id, &format!("/reassign {target}"))
        .unwrap();
    let job = inner.jobs.values().next().unwrap();
    assert_eq!(job.runner, target);
    assert!(job.life == Life::Queued);
    assert!(inner.job_request(&job.id).unwrap().is_none());
    let error = inner.resolve_runner(Some("*/missing/rumi")).unwrap_err();
    assert_eq!(error, "未知设备 missing；已知设备：host.example");
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn retired_review_queue_is_not_replayed_or_projected_over_delivery() {
    use crate::ledger::task::{self, TaskStatus};
    let mut inner = scratch_inner("retired-review-queue");
    let id = create(&mut inner, "旧复审原任务", None)["task_id"]
        .as_str()
        .unwrap()
        .to_string();
    let ordinary = create(&mut inner, "仍应执行的任务", None)["task_id"]
        .as_str()
        .unwrap()
        .to_string();
    let mut record = task::load(&inner.data, &id).unwrap();
    record.result = "原执行回执".into();
    record.delivery_result = record.result.clone();
    let acceptance = record.acceptance.clone();
    let review_id = "legacy-review";
    record.jobs.push(review_id.into());
    task::save(&inner.data, &record).unwrap();
    let mut review = serde_json::to_value(&inner.jobs[&id]).unwrap();
    review["id"] = json!(review_id);
    review["runner"] = json!("retired-reviewer");
    review["parent"] = json!(id);
    review["review_of"] = json!(id);
    let dir = inner.data.join("log");
    let path = dir.join("queue.json");
    std::fs::write(
        &path,
        serde_json::to_vec(&json!([review, inner.jobs[&ordinary]])).unwrap(),
    )
    .unwrap();

    for _ in 0..2 {
        let queue = super::super::scheduler::load_queue(&inner.data).unwrap();
        assert!(!queue.contains_key(review_id));
        assert!(queue.contains_key(&ordinary));
    }
    let record = task::load(&inner.data, &id).unwrap();
    assert_eq!(record.status, TaskStatus::Paused);
    assert_eq!(record.runner, "rumi");
    assert_eq!(record.result, "原执行回执");
    assert_eq!(record.delivery_result, "原执行回执");
    assert_eq!(record.acceptance, acceptance);
    let rows = crate::ledger::query(
        &inner.data,
        &crate::ledger::JobQuery {
            id: None,
            limit: 20,
        },
    );
    let cards = task::view(&inner.data, &rows, "smc");
    let card = cards.iter().find(|card| card.id == id).unwrap();
    assert_eq!(card.job_id, id);
    assert_eq!(card.runner, "rumi");
    assert_eq!(card.result, "原执行回执");
    assert!(card.jobs.iter().any(|job| job == review_id));
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn plain_handoff_text_does_not_reassign_and_explicit_note_reaches_new_runner() {
    use crate::ledger::task;
    let mut inner = scratch_inner("retired-handoff");
    let created = create(&mut inner, "交接样本", None);
    let id = created["task_id"].as_str().unwrap();
    let text = format!("@workerone 请接手任务 {id}：不要重复执行");
    inner.continue_task("smc", id, &text).unwrap();
    assert_eq!(inner.jobs[id].runner, "rumi");
    let before = task::load(&inner.data, id).unwrap();
    assert!(before
        .requirement_updates
        .iter()
        .any(|update| update.text == text));
    inner
        .clients
        .insert("workerone".into(), super::super::outbox::Outbox::new());
    inner.agents.insert("workerone".into());
    assert!(inner
        .reassign_task("someone-else", id, "workerone", Some("不应写入"))
        .is_err());
    assert_eq!(
        task::load(&inner.data, id).unwrap().requirement_updates,
        before.requirement_updates
    );
    inner
        .reassign_task("smc", id, "workerone", Some("沿用原证据"))
        .unwrap();
    let record = task::load(&inner.data, id).unwrap();
    assert_eq!(record.acceptance, before.acceptance);
    assert!(record
        .requirement_updates
        .iter()
        .any(|update| update.text.contains("沿用原证据")));
    assert!(inner
        .jobs
        .values()
        .any(|job| job.runner == "workerone" && job.text.contains("沿用原证据")));
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn card_reassign_command_never_creates_an_original_runner_continuation() {
    use crate::ledger::task;
    let mut inner = scratch_inner("card-reassign-command");
    inner
        .clients
        .insert("workerone".into(), super::super::outbox::Outbox::new());
    inner.agents.insert("workerone".into());
    let created = create(&mut inner, "显式改派样本", None);
    let id = created["task_id"].as_str().unwrap();
    inner.jobs.get_mut(id).unwrap().life = Life::Inflight;
    assert_eq!(
        inner
            .continue_task("smc", id, "/reassign workerone")
            .unwrap_err(),
        "请先停止任务再改派"
    );
    assert_eq!(inner.jobs.len(), 1);
    let blocked = task::load(&inner.data, id).unwrap();
    assert!(blocked.requirement_updates.is_empty());
    assert_eq!(
        blocked.last_reassign.unwrap().error.as_deref(),
        Some("请先停止任务再改派")
    );

    inner.finish_inflight(HUB_CHAT_HOST, id, Phase::Error, STOPPED.into(), None);
    assert!(inner
        .continue_task("smc", id, "/reassign workerone")
        .unwrap()
        .contains("未启动原执行的续跑轮"));
    assert_eq!(inner.jobs.len(), 1);
    let job = inner.jobs.values().next().unwrap();
    assert_eq!(job.runner, "workerone");
    let reassigned = task::load(&inner.data, id).unwrap();
    assert!(reassigned.requirement_updates.is_empty());
    assert!(reassigned.last_reassign.unwrap().error.is_none());
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn receipt_review_runs_once_without_reopening_delivery() {
    for (automatic, partial) in [(true, false), (true, true), (false, true)] {
        run_receipt_review_without_reopening_delivery(automatic, partial);
    }
}

#[tokio::test]
async fn fanout_dispatch_publishes_final_state_and_joins_verified_branches() {
    use crate::{agent::tools::task::TaskToolRequest, ledger::task};

    let mut inner = scratch_inner("fanout-dispatch");
    let board = super::super::outbox::Outbox::new();
    for runner in ["workerone", "workertwo", "workerthree"] {
        inner.clients.insert(runner.into(), Outbox::new());
        inner.agents.insert(runner.into());
    }
    inner.clients.insert("smc".into(), board.clone());
    let create = |inner: &mut Inner, runner: &str, label: &str, priority, resources, depends_on| {
        let receipt = inner
            .task_tool_local(TaskToolRequest::Create {
                text: format!("生成并返回测试标记 {label}"),
                runner: runner.into(),
                to: None,
                priority,
                resources,
                depends_on,
                from: "smc".into(),
                acceptance: vec![format!("执行器回执中包含字符串「{label}」")],
                dispatch: test_dispatch(),
            })
            .unwrap();
        assert_eq!(receipt["phase"], "created");
        let id = receipt["task_id"].as_str().unwrap();
        let card = crate::ledger::task::load(&inner.data, id).unwrap();
        assert_eq!(receipt["dispatch_id"], card.dispatch_id);
        id.to_owned()
    };
    let left = create(
        &mut inner,
        "workerone",
        "left-marker",
        20,
        vec!["fixture".into()],
        vec![],
    );
    let right = create(&mut inner, "workertwo", "right-marker", 10, vec![], vec![]);
    let exclusive = create(
        &mut inner,
        "workertwo",
        "exclusive-marker",
        15,
        vec!["fixture".into()],
        vec![],
    );
    let join = create(
        &mut inner,
        "workerthree",
        "join-marker",
        30,
        vec![],
        vec![left.clone(), right.clone()],
    );
    let tail = create(
        &mut inner,
        "workerone",
        "tail-marker",
        40,
        vec![],
        vec![join.clone()],
    );
    let failed = create(&mut inner, "workerone", "failed-marker", 0, vec![], vec![]);
    let blocked = create(
        &mut inner,
        "workerthree",
        "blocked-marker",
        50,
        vec![],
        vec![failed.clone()],
    );
    inner.jobs.remove(&failed).unwrap();
    let mut record = task::load(&inner.data, &failed).unwrap();
    record.status = task::TaskStatus::Cancelled;
    task::save(&inner.data, &record).unwrap();

    let dispatched = |runner: &Outbox| {
        runner
            .inner
            .lock()
            .unwrap()
            .q
            .drain(..)
            .filter_map(
                |item| match serde_json::from_slice(&item.frame[4..]).unwrap() {
                    ServerMsg::Job { job_id, .. } => Some(job_id),
                    _ => None,
                },
            )
            .collect::<Vec<_>>()
    };
    inner.task_subscribers.insert("smc".into());
    let [one, two, three] =
        ["workerone", "workertwo", "workerthree"].map(|runner| inner.clients[runner].clone());
    inner.scheduling = false;
    inner.schedule();
    assert_eq!(dispatched(&one), [left.clone()]);
    assert_eq!(dispatched(&two), [right.clone()]);
    assert!(dispatched(&three).is_empty());

    let tasks = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let frame = board.next_frame().await.unwrap();
            if let ServerMsg::Tasks { tasks, .. } = serde_json::from_slice(&frame[4..]).unwrap() {
                break tasks;
            }
        }
    })
    .await
    .unwrap();
    for id in [&left, &right] {
        assert!(tasks.iter().any(|t| &t.id == id && t.status == "inflight"));
    }
    assert!(tasks
        .iter()
        .any(|t| t.id == blocked && t.status == "blocked" && t.queue_order == 0));

    inner.finish_inflight("workerone", &left, Phase::Done, "left-marker".into(), None);
    assert_eq!(
        task::load(&inner.data, &left).unwrap().status,
        task::TaskStatus::Done
    );
    assert_eq!(dispatched(&two), [exclusive]);
    assert!(dispatched(&three).is_empty());
    inner.finish_inflight(
        "workertwo",
        &right,
        Phase::Done,
        "right-marker".into(),
        None,
    );
    assert_eq!(dispatched(&three), [join.clone()]);
    inner.finish_inflight(
        "workerthree",
        &join,
        Phase::Done,
        "join-marker".into(),
        None,
    );
    assert_eq!(dispatched(&one), [tail]);
    assert!(inner.jobs[&blocked].life == Life::Queued);
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn manual_verification_dispatches_downstream_without_another_event() {
    use crate::{agent::tools::task::TaskToolRequest, ledger::task};
    use rumi_core::protocol::AcceptanceResult;

    let mut inner = scratch_inner("verify-releases-dependency");
    inner
        .clients
        .insert("workerone".into(), super::super::outbox::Outbox::new());
    inner.agents.insert("workerone".into());
    let parent = create(&mut inner, "核对前置文档", None);
    let parent = parent["task_id"].as_str().unwrap();
    inner.jobs.get_mut(parent).unwrap().life = Life::Inflight;
    inner.finish_inflight(HUB_CHAT_HOST, parent, Phase::Done, "执行回执".into(), None);
    let delivered = task::load(&inner.data, parent).unwrap();
    assert_eq!(delivered.status, task::TaskStatus::Paused);

    let child = inner
        .task_tool_local(TaskToolRequest::Create {
            text: "只在前卡通过后读取下一份文档".into(),
            runner: "workerone".into(),
            to: None,
            priority: 0,
            resources: vec![],
            depends_on: vec![parent.into()],
            from: "smc".into(),
            acceptance: vec!["回读文档原文".into()],
            dispatch: test_dispatch(),
        })
        .unwrap();
    let child = child["task_id"].as_str().unwrap();
    inner.scheduling = false;
    inner.schedule();
    assert!(inner.jobs[child].life == Life::Queued);
    // 空结论对提出人是确认结案；对原执行器仍被自验禁令拦下，不会释放依赖。
    assert!(inner.verify_task("rumi", parent, vec![], None).is_err());
    assert!(inner.jobs[child].life == Life::Queued);
    let accepted = inner
        .verify_task(
            "smc",
            parent,
            vec![AcceptanceResult {
                text: "回读常量原文".into(),
                result: "pass".into(),
                evidence: "独立回读夹具，原文一致".into(),
                step: 0,
            }],
            delivered.receipt_ref(),
        )
        .unwrap();
    assert_eq!(accepted.status, task::TaskStatus::Done);
    assert!(inner.jobs[child].life == Life::Inflight);
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn owner_close_card_command_settles_a_delivered_card() {
    use crate::ledger::task;
    let mut inner = scratch_inner("owner-close-card");
    let id = create(&mut inner, "核对前置文档", None)["task_id"]
        .as_str()
        .unwrap()
        .to_string();
    inner.jobs.get_mut(&id).unwrap().life = Life::Inflight;
    inner.finish_inflight(HUB_CHAT_HOST, &id, Phase::Done, "执行回执".into(), None);
    assert_eq!(
        task::load(&inner.data, &id).unwrap().status,
        task::TaskStatus::Paused
    );
    inner.continue_task("smc", &id, "/close").unwrap();
    let closed = task::load(&inner.data, &id).unwrap();
    assert_eq!(closed.status, task::TaskStatus::Done);
    assert!(closed.owner_closed);
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn designated_receipt_reviewer_may_write_acceptance() {
    use crate::ledger::task;
    use rumi_core::protocol::AcceptanceResult;
    let mut inner = scratch_inner("reviewer-write");
    let id = create(&mut inner, "核对前置文档", None)["task_id"]
        .as_str()
        .unwrap()
        .to_string();
    let mut review_job = inner.jobs[&id].clone();
    inner.jobs.get_mut(&id).unwrap().life = Life::Inflight;
    inner.finish_inflight(HUB_CHAT_HOST, &id, Phase::Done, "执行回执".into(), None);
    let delivered = task::load(&inner.data, &id).unwrap();
    // 挂一个本卡回执复核 job，发起人既不是主人也不是原执行器。
    review_job.id = format!("{id}-review");
    review_job.asker = "outsider".into();
    review_job.receipt_review = Some(super::super::types::ReceiptReview {
        task_id: id.clone(),
        receipt: delivered.receipt_ref().unwrap(),
        checks: delivered.acceptance.clone(),
        evidence: Vec::new(),
        checked: Vec::new(),
    });
    inner.jobs.insert(review_job.id.clone(), review_job);
    // 指定复核方有权写验收，不再被「无权写入本卡验收结论」拦下。
    assert!(inner
        .ensure_independent_verify_allowed("outsider", &delivered)
        .is_ok());
    let verified = inner
        .verify_task(
            "outsider",
            &id,
            vec![AcceptanceResult {
                text: "回读常量原文".into(),
                result: "pass".into(),
                evidence: "独立回读夹具，原文一致".into(),
                step: 0,
            }],
            delivered.receipt_ref(),
        )
        .unwrap();
    assert_eq!(verified.status, task::TaskStatus::Done);
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[tokio::test]
async fn ledger_receipt_review_closes_only_when_every_target_is_corroborated() {
    use crate::ledger::task::{self, TaskStatus};

    for variant in ["complete", "missing", "different"] {
        let mut inner = scratch_inner("ledger-receipt-review");
        let (events, mut incoming) = tokio::sync::mpsc::unbounded_channel();
        inner.local_job_tx = events;
        let cancelled = create(&mut inner, "旧卡", None)["task_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let blocked = create(&mut inner, "保留卡", None)["task_id"]
            .as_str()
            .unwrap()
            .to_owned();
        for (id, status) in [
            (&cancelled, TaskStatus::Cancelled),
            (&blocked, TaskStatus::Paused),
        ] {
            let mut record = task::load(&inner.data, id).unwrap();
            record.status = status;
            task::save(&inner.data, &record).unwrap();
            inner.jobs.remove(id);
        }
        inner
            .clients
            .insert("workerone".into(), super::super::outbox::Outbox::new());
        inner.agents.insert("workerone".into());
        let mut spec = test_dispatch().unwrap();
        spec.output.reference = format!("ledger:{cancelled},{blocked}");
        let check = format!("ledger:{cancelled}=cancelled,{blocked}=blocked");
        let request = |acceptance| crate::agent::tools::task::TaskToolRequest::Create {
            text: "批量任务状态处置".into(),
            runner: "workerone".into(),
            to: None,
            priority: 0,
            resources: Vec::new(),
            depends_on: Vec::new(),
            from: "smc".into(),
            acceptance,
            dispatch: Some(spec.clone()),
        };
        assert!(inner
            .task_tool_local(request(vec![format!("ledger:{cancelled}=cancelled")]))
            .unwrap_err()
            .contains("未覆盖"));
        let created = inner.task_tool_local(request(vec![check])).unwrap();
        let id = created["task_id"].as_str().unwrap();
        let job = inner.jobs.get_mut(id).unwrap();
        job.host = "workerone".into();
        job.life = Life::Inflight;
        let mut rows = vec![json!({"task_id": cancelled, "status": "cancelled"})];
        if variant != "missing" {
            rows.push(json!({"task_id": blocked, "status": "blocked"}));
        }
        inner.finish_inflight(
            "workerone",
            id,
            Phase::Done,
            json!({"task_statuses": rows}).to_string(),
            None,
        );
        let before = task::load(&inner.data, id).unwrap();
        assert_eq!(before.status, TaskStatus::Paused);
        assert!(before.depends_on.is_empty());
        assert_eq!(inner.jobs.len(), 1);
        if variant == "different" {
            let mut record = task::load(&inner.data, &blocked).unwrap();
            record.status = TaskStatus::Done;
            task::save(&inner.data, &record).unwrap();
        }
        assert!(inner.continue_task("smc", id, "/verify").is_ok());
        assert_eq!(inner.jobs.len(), 1);
        let review = inner.jobs.values().next().unwrap();
        let review_id = review.id.clone();
        if review.life == Life::Queued {
            inner.launch(&review_id);
        }
        let event = tokio::time::timeout(std::time::Duration::from_secs(2), incoming.recv())
            .await
            .expect("账本复核不依赖模型")
            .unwrap();
        assert!(
            matches!(&event, LocalJobEvent::Prog { job_id, phase: Phase::Done, .. }
            if job_id == &review_id)
        );
        inner.on_local_job_event(event);
        let after = task::load(&inner.data, id).unwrap();
        let row = &after.acceptance_result[0];
        match variant {
            "complete" => {
                assert_eq!(after.status, TaskStatus::Done);
                assert_eq!(row.result, "pass");
                assert!(row.evidence.contains(&cancelled) && row.evidence.contains(&blocked));
            }
            "missing" => {
                assert_eq!(after.status, TaskStatus::Paused);
                assert_eq!(row.result, "unverified");
                assert!(row.evidence.contains("未报告预期状态"));
            }
            _ => {
                assert_eq!(after.status, TaskStatus::Paused);
                assert_eq!(row.result, "unverified");
                assert!(row.evidence.contains("账本状态为 done"));
            }
        }
        assert!(inner.jobs.is_empty());
        assert_eq!(after.jobs, before.jobs);
        assert_eq!(after.receipt_ref(), before.receipt_ref());
        std::fs::remove_dir_all(&inner.data).unwrap();
    }
}

fn run_receipt_review_without_reopening_delivery(automatic: bool, partial: bool) {
    use crate::ledger::task::{self, TaskStatus};
    let mut inner = scratch_inner("card-receipt-recheck");
    let rig_config = r#"{"enable_rig_loop":true}"#;
    if automatic {
        std::fs::write(inner.data.join("llm.json"), rig_config).unwrap();
    }
    inner
        .clients
        .insert("workerone".into(), super::super::outbox::Outbox::new());
    inner.agents.insert("workerone".into());
    let id = create(&mut inner, "独立复核样本", None)["task_id"]
        .as_str()
        .unwrap()
        .to_string();
    let output = inner.data.join("output");
    std::fs::create_dir(&output).unwrap();
    let source = output.join("source");
    std::fs::write(&source, "const SAMPLE: u8 = 17;\n").unwrap();
    let mut record = task::load(&inner.data, &id).unwrap();
    record.dispatch_spec.as_mut().unwrap().output.reference = output.display().to_string();
    if partial {
        record.acceptance.push("cargo test 通过".into());
        record.acceptance.push("另一项待核对".into());
        record.acceptance.push("确认对应交付物".into());
        record
            .acceptance
            .push("全仓搜索 old_api 结果为 0 处".into());
        record
            .acceptance
            .push("全仓搜索 other_api 结果为 0 处".into());
    }
    task::save(&inner.data, &record).unwrap();
    inner
        .continue_task("smc", &id, "/reassign workerone")
        .unwrap();
    let job = inner.jobs.values_mut().next().unwrap();
    job.host = "workerone".into();
    job.life = Life::Inflight;
    let delivered = job.id.clone();
    inner.finish_inflight(
        "workerone",
        &delivered,
        Phase::Done,
        "执行回执".into(),
        None,
    );
    let before = task::load(&inner.data, &id).unwrap();
    assert_eq!(before.status, TaskStatus::Paused);
    assert_eq!(inner.jobs.len(), usize::from(automatic));
    assert!(inner.continue_task("guest", &id, "/verify").is_err());
    if !automatic {
        assert!(inner
            .continue_task("smc", &id, "/verify")
            .unwrap_err()
            .contains("Rig"));
        inner
            .verify_task(
                "smc",
                &id,
                vec![rumi_core::protocol::AcceptanceResult {
                    text: "全仓搜索 other_api 结果为 0 处".into(),
                    result: "fail".into(),
                    evidence: "上轮独立检索仍有匹配".into(),
                    step: 0,
                }],
                before.receipt_ref(),
            )
            .unwrap();
        std::fs::write(inner.data.join("llm.json"), rig_config).unwrap();
    }
    for text in ["/verify", "/verify"] {
        assert!(inner
            .continue_task("smc", &id, text)
            .unwrap()
            .contains("独立复核"));
    }
    assert_eq!(inner.jobs.len(), 1);
    let review = inner.jobs.values().next().unwrap();
    assert_eq!(review.runner, RUMI);
    assert!(review.chat && !review.edit && !review.task && review.parent.is_empty());
    assert!(review.receipt_review.is_some());
    assert!(review.text.contains(&delivered));
    assert!(task::owner(&inner.data, &review.id).is_none());
    let after = task::load(&inner.data, &id).unwrap();
    assert_eq!(after.receipt_ref(), before.receipt_ref());
    assert_eq!(after.jobs, before.jobs);
    assert_eq!(after.status, TaskStatus::Paused);
    let review_id = review.id.clone();
    let review = inner.jobs.get_mut(&review_id).unwrap();
    review.host = HUB_CHAT_HOST.into();
    review.life = Life::Inflight;
    inner.on_local_job_event(LocalJobEvent::ReviewReceipt {
        job_id: review_id.clone(),
        receipt: crate::agent::llm::ReviewReceipt {
            id: "local-search".into(),
            tool: crate::agent::llm::ReviewTool::Search,
            path: source.canonicalize().unwrap(),
            search_pattern: Some("SAMPLE".into()),
            unfiltered_no_matches: false,
        },
    });
    let mut results = vec![json!({
        "text":"回读常量原文", "result":"pass", "receipt_id":"local-search",
        "evidence":"检索到预期常量"
    })];
    if partial {
        inner.on_local_job_event(LocalJobEvent::ReviewReceipt {
            job_id: review_id.clone(),
            receipt: crate::agent::llm::ReviewReceipt {
                id: "outside-output".into(),
                tool: crate::agent::llm::ReviewTool::Read,
                path: inner.data.canonicalize().unwrap().join("unrelated"),
                search_pattern: None,
                unfiltered_no_matches: false,
            },
        });
        inner.on_local_job_event(LocalJobEvent::ReviewReceipt {
            job_id: review_id.clone(),
            receipt: crate::agent::llm::ReviewReceipt {
                id: "empty-search".into(),
                tool: crate::agent::llm::ReviewTool::Search,
                path: output.canonicalize().unwrap(),
                search_pattern: Some("old_api".into()),
                unfiltered_no_matches: true,
            },
        });
        results.push(json!({
            "text":"cargo test 通过", "result":"pass", "receipt_id":"local-search",
            "evidence":"执行者声称测试通过"
        }));
        results.push(json!({
            "text":"另一项待核对", "result":"pass", "receipt_id":"foreign",
            "evidence":"未登记的回执"
        }));
        results.push(json!({
            "text":"确认对应交付物", "result":"pass", "receipt_id":"outside-output",
            "evidence":"同一轮读取的无关产物"
        }));
        for text in [
            "全仓搜索 old_api 结果为 0 处",
            "全仓搜索 other_api 结果为 0 处",
        ] {
            results.push(json!({
                "text":text, "result":"pass", "receipt_id":"empty-search",
                "evidence":"没有匹配项"
            }));
        }
    }
    inner.on_job_prog(
        HUB_CHAT_HOST,
        review_id,
        Phase::Done,
        json!(results).to_string(),
        None,
    );
    let settled = task::load(&inner.data, &id).unwrap();
    assert_eq!(
        settled.status,
        if partial {
            TaskStatus::Paused
        } else {
            TaskStatus::Done
        }
    );
    assert_eq!(settled.acceptance_result[0].result, "pass");
    assert!(settled.acceptance_result[0]
        .evidence
        .contains("search [local-search]"));
    if partial {
        assert_eq!(settled.acceptance_result[1].result, "unverified");
        assert!(settled.acceptance_result[1]
            .evidence
            .contains("独立构建或测试回执"));
        assert_eq!(settled.acceptance_result[2].result, "unverified");
        assert!(settled.acceptance_result[2].evidence.contains("本轮成功"));
        assert_eq!(settled.acceptance_result[3].result, "unverified");
        assert!(settled.acceptance_result[3]
            .evidence
            .contains("不属于指定交付物"));
        assert_eq!(settled.acceptance_result[4].result, "pass");
        if automatic {
            assert_eq!(settled.acceptance_result[5].result, "unverified");
            assert!(settled.acceptance_result[5].evidence.contains("指定词"));
        } else {
            assert_eq!(settled.acceptance_result[5].result, "fail");
            assert_eq!(
                settled.acceptance_result[5].evidence,
                "上轮独立检索仍有匹配"
            );
        }
        assert!(settled.verification_gap_summary().contains("cargo test"));
        assert!(!settled.verification_gap_summary().contains("回读常量原文"));
        assert_eq!(
            settled.verification_return().unwrap()["details"][0]["text"],
            "cargo test 通过"
        );

        let receipt = settled.receipt_ref();
        let supply = |check: &str, evidence: &str| rumi_core::protocol::AcceptanceResult {
            text: check.into(),
            result: "pass".into(),
            evidence: evidence.into(),
            step: 0,
        };
        // 空结论对提出人是确认结案；原执行器自验仍被拦下。
        assert!(inner
            .verify_task("workerone", &id, Vec::new(), receipt.clone())
            .is_err());
        assert!(inner
            .verify_task(
                "smc",
                &id,
                vec![
                    supply("cargo test 通过", "同一版本测试 2 项通过"),
                    supply("cargo test 通过。", "同一版本测试 2 项通过"),
                ],
                receipt.clone(),
            )
            .unwrap_err()
            .contains("重复"));
        let still_blocked = inner
            .verify_task(
                "smc",
                &id,
                vec![supply("cargo test 通过", "同一版本测试 2 项通过")],
                receipt.clone(),
            )
            .unwrap();
        assert_eq!(still_blocked.status, TaskStatus::Paused);
        assert_eq!(
            still_blocked.acceptance_result[0],
            settled.acceptance_result[0]
        );
        let done = inner
            .verify_task(
                "smc",
                &id,
                vec![
                    supply("另一项待核对", "核对第二行，内容一致"),
                    supply("确认对应交付物", "确认交付路径为 output/source"),
                    supply("全仓搜索 other_api 结果为 0 处", "独立检索交付根目录无结果"),
                ],
                receipt,
            )
            .unwrap();
        assert_eq!(done.status, TaskStatus::Done);
        assert_eq!(done.result, "执行回执");
        assert_eq!(
            done.acceptance_result[1],
            still_blocked.acceptance_result[1]
        );
        assert_eq!(done.jobs, before.jobs);
    }
    assert_eq!(settled.jobs, before.jobs);
    assert_eq!(settled.receipt_ref(), before.receipt_ref());
    assert!(inner.jobs.is_empty());
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn receipt_review_cannot_pass_without_readback_or_on_changed_checks() {
    use crate::ledger::task::{self, TaskStatus};
    for stale in [false, true] {
        let mut inner = scratch_inner(if stale {
            "review-stale"
        } else {
            "review-no-read"
        });
        inner
            .clients
            .insert("workerone".into(), super::super::outbox::Outbox::new());
        inner.agents.insert("workerone".into());
        let id = create(&mut inner, "只读复核保护样本", None)["task_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let output = inner.data.join("output");
        std::fs::create_dir(&output).unwrap();
        std::fs::write(inner.data.join("llm.json"), r#"{"enable_rig_loop":true}"#).unwrap();
        let mut record = task::load(&inner.data, &id).unwrap();
        record.dispatch_spec.as_mut().unwrap().output.reference = output.display().to_string();
        task::save(&inner.data, &record).unwrap();
        inner
            .continue_task("smc", &id, "/reassign workerone")
            .unwrap();
        let job = inner.jobs.values_mut().next().unwrap();
        job.host = "workerone".into();
        job.life = Life::Inflight;
        let delivered = job.id.clone();
        inner.finish_inflight(
            "workerone",
            &delivered,
            Phase::Done,
            "执行回执".into(),
            None,
        );
        let review = inner.jobs.values_mut().next().unwrap();
        review.host = HUB_CHAT_HOST.into();
        review.life = Life::Inflight;
        let review_id = review.id.clone();
        if stale {
            let mut record = task::load(&inner.data, &id).unwrap();
            record.acceptance.push("新增验收项".into());
            task::save(&inner.data, &record).unwrap();
            inner.on_task_event(
                HUB_CHAT_HOST,
                &review_id,
                "读取文件",
                "fixture/output",
                "完成",
            );
        }
        inner.finish_inflight(
            HUB_CHAT_HOST,
            &review_id,
            Phase::Done,
            json!([{"text":"回读常量原文","result":"pass","evidence":"fixture/output:1"}])
                .to_string(),
            None,
        );
        let record = task::load(&inner.data, &id).unwrap();
        assert_eq!(record.status, TaskStatus::Paused);
        assert!(record
            .acceptance_result
            .iter()
            .all(|item| item.result == "unverified"));
        assert!(inner.jobs.is_empty());
        std::fs::remove_dir_all(&inner.data).unwrap();
    }
}

#[test]
fn code_worker_receipt_keeps_independent_checks_when_the_reviewer_is_unavailable() {
    use crate::ledger::task::{self, TaskStatus};
    use rumi_core::protocol::AcceptanceResult;

    let mut inner = scratch_inner("workerone-partial-review");
    inner
        .clients
        .insert("workerone".into(), super::super::outbox::Outbox::new());
    inner.agents.insert("workerone".into());
    let id = create(&mut inner, "复核 Workerone 交付", None)["task_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let output = inner.data.join("output");
    std::fs::create_dir(&output).unwrap();
    std::fs::write(inner.data.join("llm.json"), r#"{"enable_rig_loop":true}"#).unwrap();
    let zero = "全仓库搜索 old_api（含隐藏文件）零命中";
    let tests = "cargo test 全部通过";
    let baseline = "工作区其他未提交改动保持原样";
    let mut task = task::load(&inner.data, &id).unwrap();
    task.dispatch_spec.as_mut().unwrap().output.reference = output.display().to_string();
    task.acceptance = [zero, "核对两个文件的内容", tests, baseline]
        .map(str::to_owned)
        .to_vec();
    task::save(&inner.data, &task).unwrap();
    inner
        .continue_task("smc", &id, "/reassign workerone")
        .unwrap();
    let job = inner.jobs.values_mut().next().unwrap();
    job.host = "workerone".into();
    job.life = Life::Inflight;
    let delivery = job.id.clone();
    inner.finish_inflight(
        "workerone",
        &delivery,
        Phase::Done,
        "Workerone 原回执".into(),
        None,
    );
    let delivered = task::load(&inner.data, &id).unwrap();
    let review = inner.jobs.values_mut().next().unwrap();
    review.host = HUB_CHAT_HOST.into();
    review.life = Life::Inflight;
    let review_id = review.id.clone();
    inner.on_local_job_event(LocalJobEvent::ReviewChecks {
        job_id: review_id.clone(),
        checks: vec![AcceptanceResult {
            text: zero.into(),
            result: "pass".into(),
            evidence: "独立 Git 检索无命中".into(),
            step: 0,
        }],
    });
    inner.finish_inflight(
        HUB_CHAT_HOST,
        &review_id,
        Phase::Error,
        "复核网关不可用".into(),
        None,
    );
    let card = task::load(&inner.data, &id).unwrap();
    assert_eq!(card.status, TaskStatus::Paused);
    assert_eq!(card.receipt_ref(), delivered.receipt_ref());
    assert_eq!(card.jobs, delivered.jobs);
    assert_eq!(card.delivery_result, delivered.delivery_result);
    let checks = card.current_acceptance_checks();
    assert_eq!(checks[0].result, "pass");
    assert_eq!(checks[1].result, "unverified");
    assert!(checks[2].evidence.contains("独立构建或测试回执"));
    assert!(checks[3].evidence.contains("变更前基线"));
    assert!(card.result.contains("复核网关不可用"));
    assert!(inner.jobs.is_empty());
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn impossible_automatic_reviews_leave_the_delivery_unverified_without_a_job() {
    use crate::ledger::task::{self, TaskStatus};

    for (case, expected) in [
        ("execution", "cargo test 通过 — 需要独立构建或测试回执"),
        ("missing-output", "Hub 找不到本地交付物"),
        ("no-permission", "会话权限未放行 read 或 search"),
        ("no-rig", "未配置或启用 Rig"),
    ] {
        let mut inner = scratch_inner(case);
        inner
            .clients
            .insert("workerone".into(), super::super::outbox::Outbox::new());
        inner.agents.insert("workerone".into());
        let id = create(&mut inner, "复核路由样本", None)["task_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let output = inner.data.join("output");
        if case != "missing-output" {
            std::fs::create_dir(&output).unwrap();
        }
        if case != "no-rig" {
            std::fs::write(inner.data.join("llm.json"), r#"{"enable_rig_loop":true}"#).unwrap();
        }
        if case == "no-permission" {
            std::fs::write(
                inner.data.join(crate::config::CONFIG_FILE),
                r#"{"permissions":{"session":{"allow":["rumi_task"]}}}"#,
            )
            .unwrap();
        }
        let mut record = task::load(&inner.data, &id).unwrap();
        record.dispatch_spec.as_mut().unwrap().output.reference = output.display().to_string();
        if case == "execution" {
            record.acceptance = vec!["cargo test 通过".into()];
        }
        task::save(&inner.data, &record).unwrap();
        inner
            .continue_task("smc", &id, "/reassign workerone")
            .unwrap();
        let job = inner.jobs.values_mut().next().unwrap();
        job.host = "workerone".into();
        job.life = Life::Inflight;
        let delivered = job.id.clone();
        inner.finish_inflight(
            "workerone",
            &delivered,
            Phase::Done,
            "原执行回执".into(),
            None,
        );
        let card = task::load(&inner.data, &id).unwrap();
        assert_eq!(card.delivery_job, delivered);
        assert_eq!(card.delivery_result, "原执行回执");
        assert_eq!(card.status, TaskStatus::Paused);
        assert!(card.result.contains(expected), "{case}: {}", card.result);
        assert!(inner.jobs.is_empty(), "{case}");
        assert!(
            inner.room.iter().any(|entry| matches!(entry,
                Hist::Prog { job_id, text, .. }
                    if job_id == &delivered && text.contains(expected)
            )),
            "{case}"
        );
        std::fs::remove_dir_all(&inner.data).unwrap();
    }
}

#[tokio::test]
async fn retired_auto_promotion_reports_error_without_creating_task() {
    let mut inner = scratch_inner("retired-auto-promotion");
    let outbox = super::super::outbox::Outbox::new();
    inner.clients.insert("smc".into(), outbox.clone());
    let old_msg = json!({"t": "promote_task", "job_id": "chat", "items": []});
    inner.on_client("smc", serde_json::from_value(old_msg).unwrap());
    let item = outbox.inner.lock().unwrap().q.pop_front().unwrap();
    let reply = rumi_core::wire::read_msg::<ServerMsg>(&mut item.frame.as_ref()).await;
    assert!(matches!(reply, Ok(ServerMsg::Err { message })
        if message.contains("会话不再自动转任务")));
    assert!(inner.jobs.is_empty());
    assert!(crate::ledger::task::matching(&inner.data, |_| true).is_empty());
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[tokio::test]
async fn legacy_review_receipt_survives_reconnect_without_dispatch() {
    let mut inner = scratch_inner("legacy-review-receipt");
    let created = create(&mut inner, "回读样本", None);
    let id = created["task_id"].as_str().unwrap();
    let job = inner.jobs.get_mut(id).unwrap();
    job.host = HUB_CHAT_HOST.into();
    job.life = Life::Inflight;
    let output = "样本常量为 42。";
    inner.finish_inflight(HUB_CHAT_HOST, id, Phase::Done, output.into(), None);
    let before = crate::ledger::task::load(&inner.data, id).unwrap();
    assert_eq!(before.delivery_result, output);
    assert_eq!(before.status.as_str(), "paused");

    let history_path = inner.data.join("hist.json");
    let mut snapshot: Value =
        serde_json::from_slice(&std::fs::read(&history_path).unwrap()).unwrap();
    let receipt = json!({
        "asker": "smc", "runner": "workerone", "goal": "回读样本",
        "phase": "done", "result": output, "review_id": "",
    });
    snapshot["reviews"] = json!({ (id): receipt });
    std::fs::write(&history_path, serde_json::to_vec(&snapshot).unwrap()).unwrap();
    (
        inner.room,
        inner.dms,
        inner.contexts,
        inner.legacy_review_receipts,
    ) = super::super::load_disk(&inner.data).unwrap();

    let data = inner.data.clone();
    let hub = std::sync::Arc::new(tokio::sync::Mutex::new(inner));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let (server, _) = listener.accept().await.unwrap();
    let conn = tokio::spawn(super::super::handle(server, hub.clone()));
    rumi_core::wire::write_msg(
        &mut client,
        &ClientMsg::Join {
            name: "smc".into(),
            token: String::new(),
            agent: false,
            editor: false,
            silent: false,
            device: String::new(),
            client_kind: Default::default(),
            session: String::new(),
        },
    )
    .await
    .unwrap();
    let reply = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        rumi_core::wire::read_msg::<ServerMsg>(&mut client),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!matches!(reply, ServerMsg::Err { .. }));
    {
        let state = hub.lock().await;
        assert!(state.jobs.is_empty(), "reconnect replayed an old review");
        state.try_save().unwrap();
    }
    let saved: Value = serde_json::from_slice(&std::fs::read(history_path).unwrap()).unwrap();
    assert_eq!(saved["reviews"], snapshot["reviews"]);
    let after = crate::ledger::task::load(&data, id).unwrap();
    assert_eq!(after.status, before.status);
    assert_eq!(after.delivery_result, output);
    assert_eq!(after.jobs, [id]);
    drop(client);
    conn.await.unwrap();
    std::fs::remove_dir_all(&data).unwrap();
}

#[tokio::test]
async fn silent_create_validates_checks_and_persists_them_with_the_card() {
    let mut inner = scratch_inner("silent-create-acceptance");
    let outbox = super::super::outbox::Outbox::new();
    inner.clients.insert("silent".into(), outbox.clone());
    inner.silent.insert("silent".into());
    let create = |acceptance, dispatch| {
        let msg = ClientMsg::TaskCreate {
            text: "生成清单".into(),
            runner: "rumi".into(),
            to: None,
            priority: 0,
            resources: vec![],
            depends_on: vec![],
            acceptance,
            dispatch,
        };
        serde_json::from_slice(&serde_json::to_vec(&msg).unwrap()).unwrap()
    };
    inner.on_dispatch("silent", create(vec!["已完成".into()], test_dispatch()));
    let bad = outbox.inner.lock().unwrap().q.pop_front().unwrap();
    let reply = rumi_core::wire::read_msg::<ServerMsg>(&mut bad.frame.as_ref()).await;
    assert!(matches!(reply, Ok(ServerMsg::Err { message })
        if message.contains("不是可观察判据")));
    assert!(inner.jobs.is_empty());
    let acceptance = vec!["out.csv 首行为 id,name".into()];
    for (spec, field) in [
        (None, "缺 dispatch"),
        (
            {
                let mut spec = test_dispatch().unwrap();
                spec.input.version = "latest".into();
                Some(spec)
            },
            "input.version",
        ),
        (
            {
                let mut spec = test_dispatch().unwrap();
                spec.output.subject = "待定".into();
                Some(spec)
            },
            "output.subject",
        ),
    ] {
        inner.on_dispatch("silent", create(acceptance.clone(), spec));
        let bad = outbox.inner.lock().unwrap().q.pop_front().unwrap();
        let reply = rumi_core::wire::read_msg::<ServerMsg>(&mut bad.frame.as_ref()).await;
        assert!(matches!(reply, Ok(ServerMsg::Err { message }) if message.contains(field)));
        assert!(inner.jobs.is_empty());
        assert!(crate::ledger::task::matching(&inner.data, |_| true).is_empty());
    }
    inner.on_dispatch("silent", create(acceptance.clone(), test_dispatch()));
    let job = inner.jobs.values().next().unwrap();
    let card = crate::ledger::task::load(&inner.data, &job.id).unwrap();
    assert_eq!(card.acceptance, acceptance);
    assert_eq!(card.dispatch_spec, test_dispatch());
    let frames = std::mem::take(&mut outbox.inner.lock().unwrap().q);
    let mut created = None;
    for frame in frames {
        if let Ok(ServerMsg::Sys { text, .. }) =
            rumi_core::wire::read_msg::<ServerMsg>(&mut frame.frame.as_ref()).await
        {
            if let Some(payload) =
                text.strip_prefix(crate::agent::tools::task::CREATE_RECEIPT_PREFIX)
            {
                created = Some(serde_json::from_str::<serde_json::Value>(payload).unwrap());
            }
        }
    }
    let created = created.expect("silent create returns a receipt");
    assert_eq!(created["task_id"], card.id);
    assert_eq!(created["dispatch_id"], card.dispatch_id);
    assert_eq!(created["job_id"], job.id);
    assert_eq!(created["runner"], card.runner);
    assert_eq!(created["phase"], "created");
    assert_eq!(created["status"], "queued");
    let _ = std::fs::remove_dir_all(&inner.data);
}

#[test]
fn queued_acceptance_update_applies_to_the_first_job_and_its_delivery() {
    use crate::agent::tools::task::TaskToolRequest;
    use crate::ledger::task::{self, TaskStatus};

    let mut inner = scratch_inner("workerone-text-delivery");
    inner
        .clients
        .insert("workerone".into(), super::super::outbox::Outbox::new());
    inner.agents.insert("workerone".into());
    let acceptance = "Workerone 执行器回执中包含字符串「hi」";
    let created = inner
        .task_tool_local(TaskToolRequest::Create {
            text: "只回复 hi".into(),
            runner: "workerone".into(),
            to: None,
            priority: 0,
            resources: vec![],
            depends_on: vec![],
            from: "smc".into(),
            acceptance: vec!["Workerone 执行器回执中包含字符串「bye」".into()],
            dispatch: test_dispatch(),
        })
        .unwrap();
    let id = created["task_id"].as_str().unwrap();
    let update = |from: &str| TaskToolRequest::Update {
        task_id: id.into(),
        priority: None,
        resources: None,
        depends_on: None,
        acceptance: Some(vec![acceptance.into()]),
        from: from.into(),
    };
    assert!(inner.task_tool_local(update("workerone")).is_err());
    let reply = inner.task_tool_local(update("smc")).unwrap();
    assert!(reply["note"].as_str().unwrap().contains("立即生效"));
    let card = task::load(&inner.data, id).unwrap();
    assert_eq!(card.status, TaskStatus::Queued);
    assert_eq!(card.acceptance, [acceptance]);
    let (_, Some(ServerMsg::Job { transcript, .. })) = inner.job_request(id).unwrap().unwrap()
    else {
        panic!("执行器应收到更新后的任务卡");
    };
    let state = transcript
        .iter()
        .find(|line| line.from == crate::ledger::context::STATE_FROM)
        .unwrap();
    let state: Value = serde_json::from_str(&state.text).unwrap();
    assert_eq!(state["acceptance"], json!([acceptance]));

    let job = inner.jobs.get_mut(id).unwrap();
    job.host = "workerone".into();
    job.life = Life::Inflight;
    let error = inner.task_tool_local(update("smc")).unwrap_err();
    assert!(error.contains("正在执行"), "{error}");
    inner.remember_job(id, "inflight", "");
    inner.finish_inflight("workerone", id, Phase::Done, "hi".into(), None);

    let card = task::load(&inner.data, id).unwrap();
    assert_eq!(card.status, TaskStatus::Done);
    assert_eq!(card.jobs, [id]);
    assert_eq!(card.delivery_job, id);
    assert_eq!(card.delivery_result, "hi");
    assert_eq!(card.acceptance_result[0].text, acceptance);
    assert_eq!(card.acceptance_result[0].result, "pass");
    assert!(card.verification_return().is_none());
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn planned_card_without_steps_uses_current_receipt_instead_of_a_plan_gate() {
    use crate::ledger::task::{self, TaskKind, TaskStatus};

    let literal = "Workerone 执行器回执中包含字符串「alpha」";
    let paired = "回执含 `alpha` 和 `beta`";
    for (case, output, checks, expected) in [
        (
            "pass",
            "alpha beta",
            vec![literal, paired],
            vec!["pass", "pass"],
        ),
        (
            "mixed",
            "alpha beta",
            vec![literal, "cargo test 通过", paired],
            vec!["pass", "unverified", "pass"],
        ),
        ("fail", "beta", vec![literal], vec!["fail"]),
        ("empty", " ", vec![literal], vec![]),
    ] {
        let mut inner = scratch_inner(case);
        inner
            .clients
            .insert("workerone".into(), super::super::outbox::Outbox::new());
        inner.agents.insert("workerone".into());
        let created = inner
            .task_tool_local(crate::agent::tools::task::TaskToolRequest::Create {
                text: "回报本次执行结果".into(),
                runner: "workerone".into(),
                to: None,
                priority: 0,
                resources: vec![],
                depends_on: vec![],
                from: "smc".into(),
                acceptance: checks.into_iter().map(str::to_string).collect(),
                dispatch: test_dispatch(),
            })
            .unwrap();
        let id = created["task_id"].as_str().unwrap();
        let job = inner.jobs.get_mut(id).unwrap();
        job.host = "workerone".into();
        job.life = Life::Inflight;
        inner.remember_job(id, "inflight", "");
        let mut card = task::load(&inner.data, id).unwrap();
        card.kind = TaskKind::Planned;
        assert!(card.steps.is_empty());
        task::save(&inner.data, &card).unwrap();

        inner.finish_inflight("workerone", id, Phase::Done, output.into(), None);
        let card = task::load(&inner.data, id).unwrap();
        assert_eq!(card.status == TaskStatus::Done, case == "pass", "{case}");
        assert_eq!(
            card.acceptance_result
                .iter()
                .map(|result| result.result.as_str())
                .collect::<Vec<_>>(),
            expected,
            "{case}"
        );
        if case == "empty" {
            assert!(card.receipt_ref().is_none());
            assert!(card.result.contains("执行未返回交付回执"));
        } else {
            assert_eq!(card.delivery_result, output);
        }
        assert!(inner.jobs.is_empty(), "{case}");
        std::fs::remove_dir_all(&inner.data).unwrap();
    }
}

#[test]
fn checked_unmet_precondition_ends_without_delivery_or_verification() {
    use crate::ledger::task::{self, TaskStatus};
    for (case, event, structured, expected) in [
        ("checked", Some("执行"), true, TaskStatus::NotExecuted),
        ("unproven", None, true, TaskStatus::Failed),
        ("edited", Some("修改"), true, TaskStatus::Failed),
        ("plain-report", Some("检索"), false, TaskStatus::Paused),
    ] {
        let mut inner = scratch_inner(case);
        let created = create(&mut inner, "先确认唯一命中，否则不覆盖", None);
        let id = created["task_id"].as_str().unwrap();
        let job = inner.jobs.get_mut(id).unwrap();
        job.host = HUB_CHAT_HOST.into();
        job.life = Life::Inflight;
        let job = job.clone();
        inner.archive(&job, "inflight", "");
        if let Some(action) = event {
            task::record_tool_event(&inner.data, id, action, "notes", "完成", "rumi").unwrap();
        }
        let report = if structured {
            json!({"kind":"not_executed","reason":"不满足唯一匹配","evidence":"笔记目录查询命中 0 篇"}).to_string()
        } else {
            "未执行：查询命中 0 篇".into()
        };
        inner.finish_inflight(HUB_CHAT_HOST, id, Phase::Done, report, None);
        let card = task::projected(&inner.data, id).unwrap();
        assert_eq!(card.status, expected, "{case}: {}", card.result);
        assert!(inner.jobs.is_empty(), "{case}");
        assert_eq!(card.delivery_state()["gate_released"], false);
        if expected == TaskStatus::NotExecuted {
            assert!(card.receipt_ref().is_none());
            assert!(card.verification_return().is_none());
            assert!(card.result.contains("查询命中 0 篇"));
            assert!(inner
                .continue_task("smc", id, "继续")
                .unwrap_err()
                .contains("已结束"));
            assert!(matches!(crate::ledger::find(&inner.data, id),
                crate::ledger::Found::One(row) if row.phase == "not_executed"));
        }
        std::fs::remove_dir_all(&inner.data).unwrap();
    }
}

#[test]
fn archive_keeps_folded_steps_and_queue_metadata_in_the_same_snapshot() {
    use crate::ledger::task::{self, StepStatus, TaskStatus, TaskStep};

    let mut inner = scratch_inner("single-task-snapshot");
    let created = create(&mut inner, "检查范围并等待下一步", None);
    let id = created["task_id"].as_str().unwrap();
    let mut record = task::load(&inner.data, id).unwrap();
    record.steps.push(TaskStep {
        n: 1,
        title: "核对完成的范围".into(),
        status: StepStatus::Done,
        ..Default::default()
    });
    task::save(&inner.data, &record).unwrap();
    let mut job = inner.jobs[id].clone();
    job.priority = 42;
    let returned = inner
        .archive_card(&job, "paused", "等待用户确认", true, None)
        .unwrap();
    let saved = task::load(&inner.data, id).unwrap();
    assert_eq!(saved.status, TaskStatus::Paused);
    assert_eq!(saved.priority, 42);
    assert!(saved.steps.is_empty());
    assert!(saved.result.contains("核对完成的范围"));
    assert_eq!(saved.result, returned.result);
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn cancelled_card_can_start_from_snapshot_when_history_is_missing() {
    use crate::ledger::task::{self, TaskRecord, TaskSource, TaskStatus};
    use rumi_core::protocol::TaskAction;
    let mut inner = scratch_inner("restart-card-snapshot");
    let id = "cancelled-card";
    task::save(
        &inner.data,
        &TaskRecord {
            id: id.into(),
            goal: "定位唯一文件，才允许修改".into(),
            runner: "rumi".into(),
            scope: "room".into(),
            source: TaskSource {
                from: "smc".into(),
                ..Default::default()
            },
            status: TaskStatus::Cancelled,
            jobs: vec!["missing-job".into()],
            ..Default::default()
        },
    )
    .unwrap();
    inner
        .control_task("smc", id, TaskAction::Start, None)
        .unwrap();
    assert_eq!(inner.jobs.len(), 1);
    let job = inner.jobs.values().next().unwrap();
    assert_eq!(job.parent, id);
    assert_eq!(task::owner(&inner.data, &job.id).as_deref(), Some(id));
    assert!(job.text.contains("定位唯一文件，才允许修改"));
    assert!(inner
        .control_task("smc", id, TaskAction::Start, None)
        .is_err());
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn reassignment_invalidates_receipt_and_replays_do_not_count_twice() {
    use crate::ledger::task::{self, TaskStatus};
    use rumi_core::protocol::AcceptanceResult;

    let mut inner = scratch_inner("dispatch-receipt-epoch");
    inner
        .clients
        .insert("workerone".into(), super::super::outbox::Outbox::new());
    inner.agents.insert("workerone".into());
    let created = create(&mut inner, "逐条核对原文", None);
    let id = created["task_id"].as_str().unwrap();
    let check = "回读常量原文";
    let pass = vec![AcceptanceResult {
        text: check.into(),
        result: "pass".into(),
        evidence: "独立核对新版本第 1 行".into(),
        step: 0,
    }];
    assert!(inner
        .verify_task("smc", id, pass.clone(), None)
        .unwrap_err()
        .contains(check));
    let job = inner.jobs.get_mut(id).unwrap();
    job.host = HUB_CHAT_HOST.into();
    job.life = Life::Inflight;
    inner.finish_inflight(HUB_CHAT_HOST, id, Phase::Done, "旧版本回执".into(), None);
    let original = task::load(&inner.data, id).unwrap().receipt_ref().unwrap();
    let stale_index = [crate::ledger::JobRecord {
        id: id.into(),
        phase: "inflight".into(),
        ..match crate::ledger::find(&inner.data, id) {
            crate::ledger::Found::One(row) => row,
            _ => panic!("missing completed job"),
        }
    }];
    assert_eq!(
        task::view(&inner.data, &stale_index, "smc")[0].status,
        "blocked"
    );
    assert!(inner
        .reassign_task("smc", id, "workerone", None)
        .unwrap_err()
        .contains("原执行不重跑"));
    assert!(inner
        .control_task("smc", id, rumi_core::protocol::TaskAction::Start, None)
        .unwrap_err()
        .contains("原执行不重跑"));
    assert!(inner
        .continue_task("smc", id, "继续")
        .unwrap_err()
        .contains("原执行不重跑"));
    let failed_original = vec![AcceptanceResult {
        result: "fail".into(),
        evidence: "独立回读：旧版本实际不匹配".into(),
        ..pass[0].clone()
    }];
    inner
        .verify_task("smc", id, failed_original, Some(original.clone()))
        .unwrap();
    inner
        .reassign_task("smc", id, "workerone", Some("只修复第 1 行的不匹配"))
        .unwrap();
    let queued = task::load(&inner.data, id).unwrap();
    assert!(queued.receipt_ref().is_none());
    assert!(queued.current_delivery_result().is_empty());
    assert_ne!(queued.dispatch_id, original.dispatch_id);
    assert_eq!(
        crate::task_ops::resolve_task_id(&inner.data, &queued.dispatch_id).as_deref(),
        Some(id)
    );
    assert!(inner
        .verify_task("smc", id, pass.clone(), Some(original.clone()))
        .is_err());

    let job = inner.jobs.values_mut().next().unwrap();
    let new_job = job.id.clone();
    job.host = "workerone".into();
    job.life = Life::Inflight;
    inner.finish_inflight(
        "workerone",
        &new_job,
        Phase::Done,
        "新版本回执".into(),
        None,
    );
    let pending = task::load(&inner.data, id).unwrap();
    assert_eq!(pending.status, TaskStatus::Paused);
    let current = pending.receipt_ref().unwrap();
    assert_eq!(current.receipt_id, new_job);
    assert!(inner
        .verify_task("smc", id, pass.clone(), Some(original))
        .unwrap_err()
        .contains("失效"));
    let failed = vec![AcceptanceResult {
        result: "fail".into(),
        evidence: "第 1 行不匹配".into(),
        ..pass[0].clone()
    }];
    let returned = inner
        .verify_task("smc", id, failed, Some(current.clone()))
        .unwrap();
    assert_eq!(returned.status, TaskStatus::Paused);
    assert_eq!(
        returned.verification_return().unwrap()["checks"],
        json!([check])
    );
    let done = inner
        .verify_task("smc", id, pass.clone(), Some(current.clone()))
        .unwrap();
    assert_eq!(done.status, TaskStatus::Done);
    let entries = task::read_log(&inner.data, id).len();
    inner.finish_inflight("workerone", &new_job, Phase::Done, "重复回执".into(), None);
    let replay = inner.verify_task("smc", id, pass, Some(current)).unwrap();
    assert_eq!(replay.updated_ms, done.updated_ms);
    assert_eq!(replay.current_delivery_result(), "新版本回执");
    assert_eq!(task::read_log(&inner.data, id).len(), entries);
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn rejected_receipt_can_return_to_same_executor_only_with_repair_instructions() {
    use crate::ledger::task::{self, TaskStatus};
    use rumi_core::protocol::AcceptanceResult;

    let mut hub = scratch_inner("same-executor-repair");
    hub.clients
        .insert("workerone".into(), super::super::outbox::Outbox::new());
    hub.agents.insert("workerone".into());
    let created = create(&mut hub, "核对产物", None);
    let id = created["task_id"].as_str().unwrap();
    hub.reassign_task("smc", id, "workerone", None).unwrap();
    let job = hub.jobs.values_mut().next().unwrap();
    job.host = "workerone".into();
    job.life = Life::Inflight;
    let job_id = job.id.clone();
    hub.finish_inflight("workerone", &job_id, Phase::Done, "旧交付".into(), None);
    let receipt = task::load(&hub.data, id).unwrap().receipt_ref().unwrap();
    let note = "修正产物，不要重复原操作";
    assert!(hub
        .reassign_task("smc", id, "workerone", Some(note))
        .is_err());
    hub.verify_task(
        "smc",
        id,
        vec![AcceptanceResult {
            text: "回读常量原文".into(),
            result: "fail".into(),
            evidence: "独立核对发现实际值不匹配".into(),
            step: 0,
        }],
        Some(receipt.clone()),
    )
    .unwrap();
    assert!(hub.reassign_task("smc", id, "workerone", None).is_err());
    hub.reassign_task("smc", id, "workerone", Some(note))
        .unwrap();
    let record = task::load(&hub.data, id).unwrap();
    assert_eq!(record.status, TaskStatus::Queued);
    assert_eq!(record.runner, "workerone");
    assert_ne!(record.dispatch_id, receipt.dispatch_id);
    assert!(record.receipt_ref().is_none());
    assert_eq!(hub.jobs.len(), 1);
    assert!(hub.jobs.values().next().unwrap().text.contains(note));
    assert!(hub
        .reassign_task("smc", id, "workerone", Some(note))
        .is_err());
    std::fs::remove_dir_all(&hub.data).unwrap();
}

#[test]
fn verification_cannot_override_a_failed_literal_receipt_check() {
    use crate::ledger::task::{self, TaskStatus};
    let mut inner = scratch_inner("verify-literal-receipt");
    let check = "执行器回执中包含字符串「hi」";
    let created = inner
        .task_tool_local(crate::agent::tools::task::TaskToolRequest::Create {
            text: "回执包含问候词".into(),
            runner: "rumi".into(),
            to: None,
            priority: 0,
            resources: vec![],
            depends_on: vec![],
            from: "smc".into(),
            acceptance: vec![check.into()],
            dispatch: test_dispatch(),
        })
        .unwrap();
    let id = created["task_id"].as_str().unwrap();
    let job = inner.jobs.get_mut(id).unwrap();
    job.host = HUB_CHAT_HOST.into();
    job.life = Life::Inflight;
    inner.remember_job(id, "inflight", "");
    inner.finish_inflight(HUB_CHAT_HOST, id, Phase::Done, "bye".into(), None);
    let receipt = task::load(&inner.data, id).unwrap().receipt_ref().unwrap();
    let after = inner
        .verify_task(
            "smc",
            id,
            vec![rumi_core::protocol::AcceptanceResult {
                text: check.into(),
                result: "pass".into(),
                evidence: "口头称符合".into(),
                step: 0,
            }],
            Some(receipt),
        )
        .unwrap();
    assert_eq!(after.status, TaskStatus::Paused);
    assert_eq!(after.acceptance_result[0].result, "fail");
    assert_eq!(
        after.verification_return().unwrap()["checks"],
        json!([check])
    );
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn code_worker_receipts_never_dispatch_another_execution_job() {
    let check = "点检实物标签上的序列号";
    for (verified, phase, output) in [
        (true, Phase::Done, "序列号是 SN-42"),
        (true, Phase::Done, "@verify-worker 序列号是 SN-43"),
        (false, Phase::Done, "序列号待核对"),
        (false, Phase::Error, "扫码器离线"),
    ] {
        let mut inner = scratch_inner("workerone-direct-report");
        inner
            .clients
            .insert("workerone".into(), super::super::outbox::Outbox::new());
        inner.agents.insert("workerone".into());
        inner
            .clients
            .insert("verify-worker".into(), super::super::outbox::Outbox::new());
        inner.agents.insert("verify-worker".into());
        assert!(inner.agents().iter().any(|agent| agent == "verify-worker"));
        assert!(inner.runner_host("verify-worker").is_some());
        let created = inner
            .task_tool_local(crate::agent::tools::task::TaskToolRequest::Create {
                text: format!("读取序列号：{output}"),
                runner: "workerone".into(),
                to: None,
                priority: 0,
                resources: vec![],
                depends_on: vec![],
                from: "smc".into(),
                acceptance: vec![check.into()],
                dispatch: test_dispatch(),
            })
            .unwrap();
        let id = created["task_id"].as_str().unwrap();
        let job = inner.jobs.get_mut(id).unwrap();
        job.host = "workerone".into();
        job.life = Life::Inflight;
        inner.remember_job(id, "inflight", "");
        inner.finish_inflight("workerone", id, phase, output.into(), None);
        if verified {
            let receipt = crate::ledger::task::load(&inner.data, id)
                .unwrap()
                .receipt_ref();
            inner
                .verify_task(
                    "smc",
                    id,
                    vec![rumi_core::protocol::AcceptanceResult {
                        text: check.into(),
                        result: "pass".into(),
                        evidence: "人工点检实物标签".into(),
                        step: 0,
                    }],
                    receipt,
                )
                .unwrap();
        }

        let card = crate::ledger::task::load(&inner.data, id).unwrap();
        assert_eq!(card.jobs, [id]);
        assert!(inner.jobs.is_empty());
        let expected = match (verified, phase) {
            (true, _) => {
                assert_eq!(card.status.as_str(), "done");
                "Hub 找不到本地交付物"
            }
            (false, Phase::Done) => {
                assert_eq!(card.status.as_str(), "paused");
                "Hub 找不到本地交付物"
            }
            (false, _) => {
                assert_ne!(card.status.as_str(), "done");
                output
            }
        };
        if phase == Phase::Done {
            assert_eq!(card.delivery_job, id);
            assert_eq!(card.delivery_result, output);
        }
        let reported_phase = Phase::Error;
        assert!(
            inner.room.iter().any(|entry| matches!(entry,
                Hist::Prog { job_id, runner, phase, text, .. }
                    if job_id == id && runner == "workerone" && text.contains(expected)
                        && *phase == reported_phase
            )),
            "missing report for {id}: {expected}"
        );
        std::fs::remove_dir_all(&inner.data).unwrap();
    }
}

#[test]
fn cardless_chat_tool_events_go_to_turn_dir_not_task_ledger() {
    let mut inner = scratch_inner("turn-event-routing");
    let id = active_chat(&mut inner);
    let host = job_host(&inner.jobs[&id]).to_string();
    inner.on_task_event(&host, &id, "管理笔记", "write sample", "完成");
    // 轮次证据进自己的目录，不污染任务事件目录。
    assert!(crate::ledger::task::turn_tool_event_path(&inner.data, &id).exists());
    assert!(!crate::ledger::task::tool_event_path(&inner.data, &id).exists());
    // 读侧（聊天回执核对/工具历史）仍能看到这条轮次证据。
    assert_eq!(crate::ledger::task::tool_history(&inner.data, &id).len(), 1);
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn chat_completion_preserves_original_text_and_tool_receipts() {
    let mut inner = scratch_inner("completion-receipt");
    let with_receipts = "已写入笔记，回读命中。";
    let snapshot = "源码已落盘但还没提交。";
    let explanation = "上轮报错的原因：\n\n| 例子 |\n| --- |\n| 已建卡 |";
    for (answer, events) in [
        (
            with_receipts,
            vec![
                ("管理笔记", "write sample", "完成（2ms）"),
                ("管理笔记", "get sample", "完成（已截断，5ms）"),
            ],
        ),
        (snapshot, vec![]),
        (explanation, vec![]),
    ] {
        let id = inner
            .assign(
                "rumi",
                Scope::Room,
                "smc",
                None,
                "请记录这个例子".into(),
                AskFlags {
                    chat: true,
                    ..AskFlags::task(None)
                },
            )
            .expect("queued chat");
        if answer == snapshot {
            assert!(inner
                .transcript(Scope::Room, "smc", RUMI)
                .iter()
                .any(|line| line.text == with_receipts));
            let (_, Some(ServerMsg::Job { transcript, .. })) =
                inner.job_request(&id).unwrap().unwrap()
            else {
                panic!("missing local chat request");
            };
            assert!(transcript.is_empty());
        }
        let job = inner.jobs.get_mut(&id).unwrap();
        job.host = HUB_CHAT_HOST.into();
        job.life = Life::Inflight;
        job.turn = Some(rumi_core::protocol::TurnStats {
            tool_calls: events.len() as u32,
            elapsed_ms: 1000,
        });
        let receipt_count = events.len();
        for (action, target, result) in events {
            inner.on_task_event(HUB_CHAT_HOST, &id, action, target, result);
        }
        inner.finish_inflight(HUB_CHAT_HOST, &id, Phase::Done, answer.into(), None);
        let Some(Hist::Prog {
            phase: actual,
            text,
            turn,
            tool_actions,
            ..
        }) = inner.room.back()
        else {
            panic!("missing chat result");
        };
        assert_eq!(*actual, Phase::Done);
        assert_eq!(text, answer);
        assert_eq!(tool_actions.len(), receipt_count);
        assert!(turn.is_some());
        if receipt_count > 0 {
            assert_eq!(
                tool_actions,
                &[
                    "管理笔记 write → 完成（2ms）",
                    "管理笔记 get → 完成（已截断，5ms）"
                ]
            );
        }
    }
    let hist = inner.data.join("hist.json");
    let turns = crate::agent::rig_memory::load_turns(&hist, "room", "smc", "", "rumi");
    let lines = inner.transcript(Scope::Room, "smc", "rumi");
    for answer in [with_receipts, snapshot, explanation] {
        assert_eq!(turns.iter().filter(|turn| turn.text == answer).count(), 1);
        assert!(lines.iter().any(|line| line.text == answer));
    }
    assert!(turns.iter().all(|turn| !turn.text.contains("本轮工具回执")));
    assert!(lines.iter().all(|line| !line.text.contains("本轮工具回执")));
    let _ = std::fs::remove_dir_all(&inner.data);
}

#[test]
fn direct_mention_reply_does_not_use_old_tool_events_as_evidence() {
    let mut hub = scratch_inner("mention-reply-old-evidence");
    let card = create(&mut hub, "核对常量原文", None);
    let card_id = card["task_id"].as_str().unwrap();
    let id = "chat-v1-test-epoch-room-stale";
    crate::ledger::task::record_tool_event(
        &hub.data,
        id,
        "管理任务",
        &format!("create {card_id}"),
        "完成",
        "reviewer",
    )
    .unwrap();
    hub.pending_room_mentions
        .insert(id.into(), "decision".into());
    hub.finish_room_mention(
        "decision",
        mention::RoomMention {
            id: id.into(),
            asker: "smc".into(),
            runner: "reviewer".into(),
            text: "照刚才的来".into(),
            images: Vec::new(),
        },
        Ok(crate::agent::llm::RoomMentionRoute::Reply {
            text: "已派给执行器，任务已开始执行。".into(),
        }),
    );
    let result = hub.room.pop_back();
    std::fs::remove_dir_all(&hub.data).unwrap();
    let Some(Hist::Prog {
        text,
        phase: Phase::Done,
        ..
    }) = result
    else {
        panic!("missing direct reply");
    };
    assert_eq!(
        text,
        "任务回执：本轮没有可核对的建卡或查卡回执，无法确认所称派单或执行状态。"
    );
}

#[test]
fn chat_task_claim_publishes_only_verified_receipts() {
    let mut inner = scratch_inner("chat-task-claim");
    let created = create(&mut inner, "核对常量原文并汇报结论", None);
    let card_id = created["task_id"].as_str().unwrap();
    let wrong_id = rumi_core::protocol::nid();
    let dispatch = format!("本轮我已建卡 `{card_id}`，已派给 workerone。");
    let mismatch = format!("已建卡 `{wrong_id}`。");
    let confirmed = format!("已建卡 `{card_id}`。");
    let create_target = format!("create {card_id}");
    let show_target = format!("show {card_id}");
    let check = "任务回执：本轮没有可核对的建卡或查卡回执，无法确认所称派单或执行状态。";
    let queued = format!(
        "任务回执：本轮建卡 {card_id}（queued）。括号内为账本状态；建卡不代表执行器已接单。"
    );
    let checked = format!("任务回执：账本显示 {card_id}（queued）；本轮未确认新建或重新派发。");
    for (answer, event, expected) in [
        ("卡已建已派。", None, Some(check)),
        ("不用重复派——**实施已经在跑了**。", None, Some(check)),
        (
            "状态：running，执行器已经接单。",
            Some((show_target.as_str(), "完成")),
            Some(checked.as_str()),
        ),
        (
            &confirmed,
            Some((create_target.as_str(), "失败")),
            Some(check),
        ),
        (&confirmed, Some(("create", "完成")), Some(check)),
        (
            &mismatch,
            Some((&create_target, "完成")),
            Some(queued.as_str()),
        ),
        (
            &dispatch,
            Some((&create_target, "完成")),
            Some(queued.as_str()),
        ),
        (
            &confirmed,
            Some((&create_target, "完成")),
            Some(queued.as_str()),
        ),
        ("不是「已建卡」，而是还没建卡。", None, None),
        ("`已建卡` 是关键词。", None, None),
        ("已建卡了吗？", None, None),
        (
            "查到旧卡交付：工具未注册，不是列表为空。",
            Some((show_target.as_str(), "完成")),
            None,
        ),
    ] {
        let id = inner
            .assign(
                RUMI,
                Scope::Room,
                "smc",
                None,
                "帮我看看任务".into(),
                AskFlags {
                    chat: true,
                    ..AskFlags::task(None)
                },
            )
            .unwrap();
        let job = inner.jobs.get_mut(&id).unwrap();
        job.host = HUB_CHAT_HOST.into();
        job.life = Life::Inflight;
        if let Some((target, result)) = event {
            inner.on_task_event(HUB_CHAT_HOST, &id, "管理任务", target, result);
        }
        inner.finish_inflight(HUB_CHAT_HOST, &id, Phase::Done, answer.into(), None);
        let Some(Hist::Prog { phase, text, .. }) = inner.room.back() else {
            panic!("missing chat result");
        };
        assert_eq!(*phase, Phase::Done);
        let report = expected.unwrap_or(answer);
        assert_eq!(*text, report);
        let lines = inner.transcript(Scope::Room, "smc", RUMI);
        assert!(lines.iter().any(|line| line.text == report));
    }
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn chat_handoff_reports_only_cards_from_the_current_receipts() {
    use crate::ledger::task::session_handoff_reply;

    let mut inner = scratch_inner("chat-handoff-receipt");
    let first = create(&mut inner, "核对订单总数", None);
    let last = create(&mut inner, "生成库存报表", None);
    let first = first["task_id"].as_str().unwrap();
    let last = last["task_id"].as_str().unwrap();
    let mut cards = [first, last];
    cards.sort_unstable();
    let [a, b] = cards;
    let states = format!("{a}（queued）、{b}（queued）");
    let handoff = session_handoff_reply(last);
    let extra_prose = format!("已派单：{last}。先看库存报表。后续看任务通知。");
    let unverified = session_handoff_reply(&format!("{last}、{}", rumi_core::protocol::nid()));
    let expected =
        format!("任务回执：本轮建卡 {states}。括号内为账本状态；建卡不代表执行器已接单。");
    for answer in [handoff, extra_prose, unverified] {
        let id = inner
            .assign(
                RUMI,
                Scope::Room,
                "smc",
                None,
                "派单后告诉我卡号".into(),
                AskFlags {
                    chat: true,
                    ..AskFlags::task(None)
                },
            )
            .unwrap();
        let job = inner.jobs.get_mut(&id).unwrap();
        job.host = HUB_CHAT_HOST.into();
        job.life = Life::Inflight;
        for card in cards {
            inner.on_task_event(
                HUB_CHAT_HOST,
                &id,
                "管理任务",
                &format!("create {card}"),
                "完成",
            );
        }
        inner.finish_inflight(HUB_CHAT_HOST, &id, Phase::Done, answer, None);
        let Some(Hist::Prog { phase, text, .. }) = inner.room.back() else {
            panic!("missing chat result");
        };
        assert_eq!(*phase, Phase::Done);
        assert_eq!(*text, expected);
    }
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[tokio::test]
async fn task_completion_rejects_claim_without_current_receipt() {
    let mut inner = scratch_inner("task-completion-claim");
    create(&mut inner, "核对常量原文并汇报结论", None);
    let job = inner.jobs.values_mut().next().unwrap();
    let id = job.id.clone();
    job.host = HUB_CHAT_HOST.into();
    job.life = Life::Inflight;
    inner.finish_inflight(HUB_CHAT_HOST, &id, Phase::Done, "已写入笔记。".into(), None);
    assert!(
        inner.room.iter().any(|entry| matches!(entry,
            Hist::Prog { job_id, phase: Phase::Error, text, .. }
                if job_id == &id && text.contains("完成声明未验证：写笔记缺少本轮对应的成功工具回执")
        )),
        "{:?}",
        inner.room
    );
    let _ = std::fs::remove_dir_all(&inner.data);
}

#[tokio::test]
async fn mull_uses_a_background_slot_and_replies_only_to_the_requesting_socket() {
    verify_mull_transport(false).await;
}

#[tokio::test]
async fn mull_uses_the_configured_rig_transport_without_tools_or_history() {
    verify_mull_transport(true).await;
}

async fn verify_mull_transport(rig: bool) {
    use rumi_core::protocol::{MullKind, MullTerm};

    let mut inner = scratch_inner(if rig { "rig-mull" } else { "direct-mull" });
    let requester = super::super::outbox::Outbox::new();
    let outsider = super::super::outbox::Outbox::new();
    inner.clients.insert("smc".into(), requester.clone());
    inner.clients.insert("other".into(), outsider.clone());
    let (events, mut replies) = tokio::sync::mpsc::unbounded_channel();
    inner.local_job_tx = events;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    let key = inner.data.join("test.key");
    std::fs::write(&key, "mock-key").unwrap();
    std::fs::write(
        inner.data.join("llm.json"),
        json!({"url":url,"key_file":key,"enable_rig_loop":rig,"model_routing":{"background":"background-model"}}).to_string(),
    )
    .unwrap();
    let app = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| async move {
            let messages = body["messages"].as_array().unwrap();
            assert_eq!(messages.len(), 2);
            assert!(body.get("tools").is_none_or(|tools| tools.as_array().is_some_and(Vec::is_empty)));
            assert_eq!(body["model"], "background-model");
            assert_eq!(body["max_tokens"].as_u64(), rig.then_some(4096));
            let input: Value = serde_json::from_str(messages[1]["content"].as_str().unwrap()).unwrap();
            assert!(input["evidence"].as_array().is_some_and(|items| !items.is_empty()));
            if rig {
                assert_eq!(input["instruction"], "用一句话概括只传所选笔记摘要");
                assert_eq!(input["terms"][1]["excerpt"], "只传所选笔记摘要");
                assert!(!input.to_string().contains("未选中的笔记正文"));
            } else {
                assert_eq!(input["instruction"], "比较甲和乙");
                assert_eq!(input["terms"][0]["excerpt"], "只传所选词材料");
            }
            let evidence_ref = if rig { "选中" } else { "甲" };
            let content = format!(
                "{{\"label\":\"联结\",\"insight\":\"新想法\",\"evidence\":[\"{evidence_ref}\"]}}"
            );
            axum::Json(json!({
                "id":"mock-completion", "object":"chat.completion", "model":"background-model",
                "choices":[{
                    "index":0, "finish_reason":"stop",
                    "message":{"role":"assistant","content":content}
                }]
            }))
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let notes = inner.data.join("notes");
    let (prompt_template, pair) = if rig {
        for (name, body) in [("选中", "所选笔记当前正文"), ("未选中", "未选中的笔记正文")]
        {
            crate::agent::tools::note::create_note_once(&notes, name, body).unwrap();
        }
        (
            "用一句话概括{{描述B}}".into(),
            [
                MullTerm {
                    label: "反思".into(),
                    source: "常驻词".into(),
                    excerpt: String::new(),
                    kind: MullKind::Reflection,
                },
                MullTerm {
                    label: "笔记 · 选中".into(),
                    source: "选中".into(),
                    excerpt: "只传所选笔记摘要".into(),
                    kind: MullKind::Note,
                },
            ],
        )
    } else {
        crate::agent::tools::note::create_note_once(&notes, "甲", "甲的依据正文").unwrap();
        (
            "比较{{词A}}和{{词B}}".into(),
            ["甲", "乙"].map(|label| MullTerm {
                label: label.into(),
                source: "测试词典".into(),
                excerpt: "只传所选词材料".into(),
                kind: MullKind::Keyword,
            }),
        )
    };
    inner.on_client(
        "smc",
        ClientMsg::Mull {
            id: "empty".into(),
            prompt_template: String::new(),
            pair: Box::new(pair.clone()),
        },
    );
    assert_eq!(inner.node_task_count(HUB_CHAT_HOST), 0);
    {
        let queue = requester.inner.lock().unwrap();
        let message: ServerMsg =
            serde_json::from_slice(&queue.q.back().unwrap().frame[4..]).unwrap();
        assert!(
            matches!(message, ServerMsg::MullResult { id, result: Err(error) }
            if id == "empty" && error.contains("提示词为空"))
        );
    }
    inner.on_client(
        "smc",
        ClientMsg::Mull {
            id: "request".into(),
            prompt_template,
            pair: Box::new(pair),
        },
    );
    assert_eq!(inner.node_task_count(HUB_CHAT_HOST), 1);
    let event = tokio::time::timeout(std::time::Duration::from_secs(5), replies.recv())
        .await
        .unwrap()
        .unwrap();
    inner.on_local_job_event(event);
    let message: ServerMsg = {
        let queue = requester.inner.lock().unwrap();
        serde_json::from_slice(&queue.q.back().unwrap().frame[4..]).unwrap()
    };
    assert!(
        matches!(&message, ServerMsg::MullResult { id, result: Ok(link) } if id == "request" && link.label == "联结"),
        "{message:?}"
    );
    if let ServerMsg::MullResult {
        result: Ok(link), ..
    } = &message
    {
        assert_eq!(link.evidence.len(), 1, "{message:?}");
        assert_eq!(
            link.evidence[0].kind,
            rumi_core::protocol::MullEvidenceKind::Note
        );
        assert_eq!(link.evidence[0].reference, if rig { "选中" } else { "甲" });
    }
    assert!(outsider.inner.lock().unwrap().q.is_empty());
    assert!(inner.jobs.is_empty() && inner.room.is_empty() && inner.dms.is_empty());
    assert_eq!(
        crate::agent::tools::note::list_notes_with_total(&notes)
            .unwrap()
            .1,
        if rig { 2 } else { 1 }
    );
    assert_eq!(inner.node_task_count(HUB_CHAT_HOST), 0);
    server.abort();
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[tokio::test]
async fn private_turn_details_follow_the_terminal_frame_only_to_its_participants() {
    let mut inner = scratch_inner("private-turn-details");
    let requester = super::super::outbox::Outbox::new();
    let outsider = super::super::outbox::Outbox::new();
    inner.clients.insert("smc".into(), requester.clone());
    inner.clients.insert("other".into(), outsider.clone());
    crate::ledger::task::record_tool_event(
        &inner.data,
        "private-job",
        "管理笔记",
        "get private",
        "完成（3ms）",
        "rumi",
    )
    .unwrap();
    inner.publish(
        ServerMsg::Prog {
            job_id: "private-job".into(),
            scope: Scope::Dm,
            asker: "smc".into(),
            runner: "rumi".into(),
            to: Some("rumi".into()),
            phase: Phase::Done,
            text: "已核对。".into(),
            ts: 1,
            gateway_diag: None,
            details: None,
            tag: String::new(),
            task_id: String::new(),
        },
        None,
        Some(false),
        None,
        None,
    );
    let sent: ServerMsg = {
        let queue = requester.inner.lock().unwrap();
        serde_json::from_slice(&queue.q.back().unwrap().frame[4..]).unwrap()
    };
    let ServerMsg::Prog {
        text,
        details: Some(details),
        ..
    } = sent
    else {
        panic!("missing terminal details");
    };
    assert_eq!(text, "已核对。");
    assert_eq!(details.tool_actions, ["管理笔记 get → 完成（3ms）"]);
    assert!(outsider.inner.lock().unwrap().q.is_empty());
    assert!(inner.room.is_empty());
    let _ = std::fs::remove_dir_all(&inner.data);
}

#[tokio::test]
async fn rejected_card_accepts_hub_readback_in_cli_verify_receipt() {
    let mut inner = scratch_inner("rejected-completion");
    let created = create(&mut inner, "核对常量原文并汇报结论", None);
    let task_id = created["task_id"].as_str().unwrap();
    let job = inner.jobs.values_mut().next().unwrap();
    let id = job.id.clone();
    job.host = HUB_CHAT_HOST.into();
    job.life = Life::Inflight;
    inner.finish_inflight(
        HUB_CHAT_HOST,
        &id,
        Phase::Done,
        "结论：常量原文一致。".into(),
        None,
    );
    let mut record = crate::ledger::task::load(&inner.data, task_id).unwrap();
    assert_eq!(record.status.as_str(), "paused");
    assert!(matches!(crate::ledger::find(&inner.data, &id),
        crate::ledger::Found::One(row) if row.phase == "blocked"));
    assert!(
        matches!(inner.room.back(), Some(Hist::Prog { phase: Phase::Error, text, .. })
        if text.contains("本轮未结案") && text.contains("blocked") && text.contains("Rumi 是原执行器"))
    );
    assert_eq!(
        record.verification_return().unwrap()["checks"],
        json!(["回读常量原文"])
    );
    record.runner = "workerone".into();
    crate::ledger::task::save(&inner.data, &record).unwrap();
    let sample = inner.data.join("sample");
    std::fs::write(&sample, "const SAMPLE: u8 = 17;\n").unwrap();
    let readback = std::fs::read_to_string(sample).unwrap();
    let results = vec![rumi_core::protocol::AcceptanceResult {
        text: "回读常量原文".into(),
        result: "pass".into(),
        evidence: format!("sample:1 回读：{readback}"),
        step: 0,
    }];
    assert!(inner
        .verify_task("workerone", task_id, results.clone(), record.receipt_ref())
        .unwrap_err()
        .contains("独立验收方"));
    let outbox = super::super::outbox::Outbox::new();
    inner.clients.insert("silent".into(), outbox.clone());
    inner.clients.insert("guest".into(), outbox.clone());
    let verify = |from: Option<&str>| ClientMsg::TaskVerify {
        id: task_id.into(),
        acceptance_result: results.clone(),
        receipt: record.receipt_ref(),
        from: from.map(str::to_owned),
    };
    inner.on_client("guest", verify(Some("smc")));
    inner.on_dispatch("silent", verify(None));
    for expected in ["权限拒绝", "缺少 --from"] {
        let frame = outbox.inner.lock().unwrap().q.pop_front().unwrap();
        let reply = rumi_core::wire::read_msg::<ServerMsg>(&mut frame.frame.as_ref()).await;
        assert!(matches!(reply, Ok(ServerMsg::Err { message }) if message.contains(expected)));
    }
    inner.on_dispatch("silent", verify(Some(" smc ")));
    let receipt = outbox.inner.lock().unwrap().q.pop_front().unwrap();
    let receipt = rumi_core::wire::read_msg::<ServerMsg>(&mut receipt.frame.as_ref()).await;
    let shown = crate::ledger::task::projected(&inner.data, task_id).unwrap();
    assert_eq!(shown.status.as_str(), "done");
    assert!(
        matches!(receipt, Ok(ServerMsg::Sys { tag, task_id: id, .. })
        if id == task_id && tag == format!("{}done", rumi_core::protocol::TASK_VERIFY_RECEIPT))
    );
    let _ = std::fs::remove_dir_all(&inner.data);
}

#[test]
fn returned_paused_and_queued_tasks_stop_waiting_at_deadline() {
    use crate::ledger::task::{self, TaskStatus};

    let mut inner = scratch_inner("verify-timeout");
    let paused = create(&mut inner, "暂停补验", None);
    let paused = paused["task_id"].as_str().unwrap();
    let queued = create(&mut inner, "排队补验", None);
    let queued = queued["task_id"].as_str().unwrap();
    inner.jobs.remove(paused).unwrap();
    for (id, status) in [(paused, TaskStatus::Paused), (queued, TaskStatus::Queued)] {
        let mut card = task::load(&inner.data, id).unwrap();
        card.status = status;
        card.verification_repair_attempted = true;
        card.verification_rejected_ms = 100;
        card.updated_ms = 125;
        task::save(&inner.data, &card).unwrap();
    }
    inner.expire_verification_repairs(174, 50);
    assert!(inner.jobs.contains_key(queued));
    assert_eq!(
        task::load(&inner.data, paused).unwrap().status,
        TaskStatus::Paused
    );
    inner.expire_verification_repairs(175, 50);
    assert!(!inner.jobs.contains_key(queued));
    for id in [paused, queued] {
        let card = task::projected(&inner.data, id).unwrap();
        assert_eq!(card.status, TaskStatus::Paused);
        assert!(card.needs_orchestrator && card.result.contains("可重新指派"));
    }
    inner
        .clients
        .insert("workerone".into(), super::super::outbox::Outbox::new());
    inner.agents.insert("workerone".into());
    inner
        .reassign_task("smc", queued, "workerone", None)
        .unwrap();
    assert_eq!(
        task::load(&inner.data, queued).unwrap().status,
        TaskStatus::Queued
    );
    assert!(inner
        .jobs
        .values()
        .any(|job| job.runner == "workerone"
            && card_owner(&inner.data, job).as_deref() == Some(queued)));
    let _ = std::fs::remove_dir_all(&inner.data);
}

/// 补验熔断升级后不再被超时循环反复升级：needs_orchestrator 卡跳过 expire，
/// 结果与更新时间保持不变，不做无限 blocked 循环。
#[test]
fn escalated_repair_card_is_not_re_escalated_by_timeout_loop() {
    use crate::ledger::task::{self, TaskStatus};

    let mut inner = scratch_inner("verify-no-loop");
    let created = create(&mut inner, "已熔断补验", None);
    let id = created["task_id"].as_str().unwrap();
    inner.jobs.remove(id);
    let mut card = task::load(&inner.data, id).unwrap();
    card.status = TaskStatus::Paused;
    card.verification_repair_attempted = true;
    card.needs_orchestrator = true;
    card.verification_rejected_ms = 100;
    card.updated_ms = 125;
    card.result = "已升级编排席".into();
    task::save(&inner.data, &card).unwrap();
    let before = task::load(&inner.data, id).unwrap();
    for now in [200, 400, 800] {
        inner.expire_verification_repairs(now, 50);
        let after = task::load(&inner.data, id).unwrap();
        assert_eq!(after.status, TaskStatus::Paused);
        assert!(after.needs_orchestrator);
        assert_eq!(after.result, before.result);
        assert_eq!(after.updated_ms, before.updated_ms);
    }
    let _ = std::fs::remove_dir_all(&inner.data);
}

/// 场景矩阵·断线回排：执行者接通时，失联的在途卡自动回排队、留 requeue_lost 痕，
/// 新 job 还在排队时下一轮活性核对不再动这张卡。
#[test]
fn lost_inflight_card_requeues_to_connected_runner() {
    use crate::ledger::task::{self, TaskStatus};

    let mut inner = scratch_inner("lost-requeue");
    inner
        .clients
        .insert("workerone".into(), super::super::outbox::Outbox::new());
    inner.agents.insert("workerone".into());
    let created = create(&mut inner, "失联回排样本", None);
    let id = created["task_id"].as_str().unwrap();
    let mut card = task::load(&inner.data, id).unwrap();
    card.runner = "workerone".into();
    task::save(&inner.data, &card).unwrap();
    let job = inner.jobs.get_mut(id).unwrap();
    job.runner = "workerone".into();
    job.host = "workerone".into();
    job.rumi = false;
    job.life = Life::Inflight;
    let job = job.clone();
    inner.save_queue().unwrap();
    inner.archive(&job, "inflight", "");
    assert_eq!(
        task::load(&inner.data, id).unwrap().status,
        TaskStatus::Running
    );

    assert!(inner.reconcile_running_task_liveness(None, now_ms() + 200_000));
    let requeued = task::load(&inner.data, id).unwrap();
    assert_eq!(requeued.status, TaskStatus::Queued);
    assert!(
        requeued.result.contains("已自动回到排队"),
        "{}",
        requeued.result
    );
    assert!(!inner.jobs.contains_key(id), "失联的旧 job 应被回收");
    let next = inner
        .jobs
        .values()
        .find(|job| card_owner(&inner.data, job).as_deref() == Some(id))
        .expect("回排应留下一路新 job");
    assert_eq!(next.runner, "workerone");
    assert!(next.life == Life::Queued);
    assert_eq!(
        task::read_log(&inner.data, id)
            .iter()
            .filter(|line| line["event"] == "requeue_lost")
            .count(),
        1
    );
    assert!(!inner.reconcile_running_task_liveness(None, now_ms() + 400_000));
    assert_eq!(
        task::load(&inner.data, id).unwrap().status,
        TaskStatus::Queued
    );
    let _ = std::fs::remove_dir_all(&inner.data);
}

/// 场景矩阵·断线回排：已回排队 2 次的卡再失联就留在暂停，不再自动烧第三轮。
#[test]
fn lost_card_stays_paused_after_two_requeues() {
    use crate::ledger::task::{self, TaskStatus};

    let mut inner = scratch_inner("lost-requeue-cap");
    inner
        .clients
        .insert("workerone".into(), super::super::outbox::Outbox::new());
    inner.agents.insert("workerone".into());
    let created = create(&mut inner, "反复失联样本", None);
    let id = created["task_id"].as_str().unwrap();
    let mut card = task::load(&inner.data, id).unwrap();
    card.runner = "workerone".into();
    task::save(&inner.data, &card).unwrap();
    let job = inner.jobs.get_mut(id).unwrap();
    job.runner = "workerone".into();
    job.host = "workerone".into();
    job.rumi = false;
    job.life = Life::Inflight;
    let job = job.clone();
    inner.save_queue().unwrap();
    inner.archive(&job, "inflight", "");
    for _ in 0..2 {
        task::append_log(&inner.data, id, "requeue_lost", None, "old-job", "回排");
    }

    assert!(inner.reconcile_running_task_liveness(None, now_ms() + 200_000));
    let stayed = task::load(&inner.data, id).unwrap();
    assert_eq!(stayed.status, TaskStatus::Paused);
    assert!(stayed.result.contains("未自动排队"), "{}", stayed.result);
    assert!(inner.jobs.is_empty(), "到上限后不该再派新 job");
    assert_eq!(
        task::read_log(&inner.data, id)
            .iter()
            .filter(|line| line["event"] == "requeue_lost")
            .count(),
        2
    );
    let _ = std::fs::remove_dir_all(&inner.data);
}

/// 场景矩阵·断线回排：用户手动暂停的卡失联后文案不被盖成「执行端失联」。
#[test]
fn manually_paused_card_keeps_its_pause_note_when_lost() {
    use crate::ledger::task::{self, TaskStatus};

    let mut inner = scratch_inner("lost-manual-pause");
    let created = create(&mut inner, "手动暂停样本", None);
    let id = created["task_id"].as_str().unwrap();
    inner.jobs.get_mut(id).unwrap().life = Life::Inflight;
    inner.save_queue().unwrap();
    let mut card = task::load(&inner.data, id).unwrap();
    card.status = TaskStatus::Paused;
    card.pause_req = true;
    card.result = "手动暂停：等我回来".into();
    task::save(&inner.data, &card).unwrap();

    assert!(inner.reconcile_running_task_liveness(None, now_ms() + 200_000));
    let after = task::load(&inner.data, id).unwrap();
    assert_eq!(after.status, TaskStatus::Paused);
    assert_eq!(after.result, "手动暂停：等我回来");
    assert!(after.pause_req);
    assert!(inner.jobs.is_empty());
    assert!(task::read_log(&inner.data, id)
        .iter()
        .all(|line| line["event"] != "requeue_lost"));
    let _ = std::fs::remove_dir_all(&inner.data);
}

/// 场景矩阵·断线回排：卡上已有可核对结论时失联不重跑，只写清下一步。
#[test]
fn concluded_card_is_not_requeued_after_loss() {
    use crate::ledger::task::{self, TaskStatus};

    let mut inner = scratch_inner("lost-concluded");
    inner
        .clients
        .insert("workerone".into(), super::super::outbox::Outbox::new());
    inner.agents.insert("workerone".into());
    let created = create(&mut inner, "已有结论样本", None);
    let id = created["task_id"].as_str().unwrap();
    let mut card = task::load(&inner.data, id).unwrap();
    card.runner = "workerone".into();
    task::save(&inner.data, &card).unwrap();
    let job = inner.jobs.get_mut(id).unwrap();
    job.runner = "workerone".into();
    job.host = "workerone".into();
    job.rumi = false;
    job.life = Life::Inflight;
    let job = job.clone();
    inner.save_queue().unwrap();
    inner.archive(&job, "inflight", "");
    let mut card = task::load(&inner.data, id).unwrap();
    card.acceptance_result = vec![rumi_core::protocol::AcceptanceResult {
        text: "回读常量原文".into(),
        result: "pass".into(),
        evidence: "独立回读一致".into(),
        step: 0,
    }];
    task::save(&inner.data, &card).unwrap();

    assert!(inner.reconcile_running_task_liveness(None, now_ms() + 200_000));
    let after = task::load(&inner.data, id).unwrap();
    assert_eq!(after.status, TaskStatus::Paused);
    assert!(after.result.contains("卡上已有结论"), "{}", after.result);
    assert!(inner.jobs.is_empty(), "有结论的卡不该自动重跑");
    let _ = std::fs::remove_dir_all(&inner.data);
}

/// 场景矩阵·补验超时：补验 job 还在途时不熔断；收口后超时才升级编排席，
/// 并留下 verify_timeout 卡日志与 blocked 的 job 归档行。
#[test]
fn inflight_repair_shields_card_from_verification_timeout() {
    use crate::ledger::task::{self, TaskStatus};

    let mut inner = scratch_inner("verify-inflight-shield");
    let created = create(&mut inner, "补验在跑样本", None);
    let id = created["task_id"].as_str().unwrap();
    inner.jobs.get_mut(id).unwrap().life = Life::Inflight;
    let mut card = task::load(&inner.data, id).unwrap();
    card.status = TaskStatus::Paused;
    card.verification_repair_attempted = true;
    card.verification_rejected_ms = 100;
    card.updated_ms = 125;
    task::save(&inner.data, &card).unwrap();

    inner.expire_verification_repairs(1000, 50);
    let shielded = task::load(&inner.data, id).unwrap();
    assert_eq!(shielded.status, TaskStatus::Paused);
    assert!(!shielded.needs_orchestrator, "在途补验不该被熔断");
    assert!(inner.jobs.contains_key(id));

    inner.jobs.get_mut(id).unwrap().life = Life::Queued;
    inner.expire_verification_repairs(1001, 50);
    let escalated = task::load(&inner.data, id).unwrap();
    assert_eq!(escalated.status, TaskStatus::Paused);
    assert!(escalated.needs_orchestrator);
    assert!(escalated.result.contains("可重新指派"));
    assert!(inner.jobs.is_empty());
    assert!(task::read_log(&inner.data, id)
        .iter()
        .any(|line| line["event"] == "verify_timeout"));
    let row = crate::ledger::query(
        &inner.data,
        &crate::ledger::JobQuery {
            id: Some(id.into()),
            limit: 1,
        },
    )
    .pop()
    .expect("超时应归档一条 blocked job 行");
    assert_eq!(row.phase, "blocked");
    assert!(row.result.contains("补验超时"), "{}", row.result);
    let _ = std::fs::remove_dir_all(&inner.data);
}

/// 场景矩阵·补验超时：调度 tick 只熔断超时的补验卡，刚退回的补验不受影响。
#[test]
fn scheduler_tick_expires_only_overdue_repairs() {
    use crate::ledger::task::{self, TaskStatus};

    let mut inner = scratch_inner("verify-tick");
    let overdue = create(&mut inner, "超时补验样本", None);
    let overdue = overdue["task_id"].as_str().unwrap();
    let fresh = create(&mut inner, "刚退回样本", None);
    let fresh = fresh["task_id"].as_str().unwrap();
    for (id, since) in [(overdue, 1_u64), (fresh, now_ms())] {
        inner.jobs.remove(id);
        let mut card = task::load(&inner.data, id).unwrap();
        card.status = TaskStatus::Paused;
        card.verification_repair_attempted = true;
        card.verification_rejected_ms = since;
        card.updated_ms = since;
        task::save(&inner.data, &card).unwrap();
    }
    inner.scheduling = false;
    inner.schedule();
    let escalated = task::load(&inner.data, overdue).unwrap();
    assert_eq!(escalated.status, TaskStatus::Paused);
    assert!(escalated.needs_orchestrator);
    assert!(escalated.result.contains("可重新指派"));
    let waiting = task::load(&inner.data, fresh).unwrap();
    assert!(!waiting.needs_orchestrator, "未超时的补验不该被熔断");
    let _ = std::fs::remove_dir_all(&inner.data);
}

/// 场景矩阵·依赖阻塞：前置失败时排队 job 不派发、卡投影为阻塞；重启重载队列后
/// 闸门仍在；显式清空依赖后卡与 job 同步放行并立即派发。
#[test]
fn failed_dependency_blocks_dispatch_until_update_clears_it() {
    use crate::agent::tools::task::TaskToolRequest;
    use crate::ledger::task::{self, TaskStatus};

    let mut inner = scratch_inner("dep-block-dispatch");
    let outbox = super::super::outbox::Outbox::new();
    inner.clients.insert("workerone".into(), outbox.clone());
    inner.agents.insert("workerone".into());
    let parent = create(&mut inner, "前置失败样本", None);
    let parent = parent["task_id"].as_str().unwrap();
    inner.jobs.remove(parent);
    let mut record = task::load(&inner.data, parent).unwrap();
    record.status = TaskStatus::Failed;
    task::save(&inner.data, &record).unwrap();
    let child = inner
        .task_tool_local(TaskToolRequest::Create {
            text: "依赖失败后不得开跑".into(),
            runner: "workerone".into(),
            to: None,
            priority: 0,
            resources: Vec::new(),
            depends_on: vec![parent.into()],
            from: "smc".into(),
            acceptance: vec!["回读常量原文".into()],
            dispatch: test_dispatch(),
        })
        .unwrap();
    let child = child["task_id"].as_str().unwrap();
    let dispatched = |out: &super::super::outbox::Outbox| {
        out.inner.lock().unwrap().q.iter().any(|item| {
            matches!(
                serde_json::from_slice(&item.frame[4..]),
                Ok(ServerMsg::Job { job_id, .. }) if job_id == child
            )
        })
    };

    inner.scheduling = false;
    inner.schedule();
    assert!(inner.jobs[child].life == Life::Queued);
    assert!(
        inner.jobs[child].status.contains("已阻塞"),
        "{}",
        inner.jobs[child].status
    );
    assert!(inner.jobs[child].status.contains(parent));
    let shown = task::projected(&inner.data, child).unwrap();
    assert_eq!(shown.status, TaskStatus::Paused);
    assert!(shown.result.contains("未成功结束"), "{}", shown.result);
    assert!(!dispatched(&outbox));

    inner.jobs = super::super::scheduler::load_queue(&inner.data).unwrap();
    inner.schedule();
    assert!(inner.jobs[child].life == Life::Queued);
    assert!(!dispatched(&outbox), "重启后依赖闸门不能失效");

    inner
        .update_task("smc", child, None, None, Some(Vec::new()), None)
        .unwrap();
    inner.schedule();
    assert!(inner.jobs[child].life == Life::Inflight);
    assert!(dispatched(&outbox), "清空依赖后应立即派发");
    let _ = std::fs::remove_dir_all(&inner.data);
}

/// 工具建卡（房间）不再往会话记录里写 `@runner` 派发行，卡本身照建、submission_id 照旧有值。
#[test]
fn tool_create_writes_no_relay_line_in_room() {
    let mut inner = scratch_inner("tool-create-room");
    let out = create(&mut inner, "只查这一处留白", None);
    assert!(inner.room.is_empty(), "工具建卡不该往房间历史写派发行");
    assert!(inner.dms.is_empty(), "工具建卡不该写私信历史");

    let task_id = out["task_id"].as_str().expect("回执应带 task_id");
    let card = crate::ledger::task::load(&inner.data, task_id).expect("卡应可 show 到");
    assert_eq!(out["dispatch_id"], card.dispatch_id);
    assert_eq!(out["runner"], card.runner);
    assert_eq!(out["phase"], "created");
    assert_eq!(out["status"], "queued");
    assert!(out.get("job_id").is_none());
    assert!(
        card.original_request.contains("只查这一处留白"),
        "卡面应存住目标：{}",
        card.original_request
    );
    assert_eq!(card.acceptance, vec!["回读常量原文".to_string()]);

    let job = inner
        .jobs
        .values()
        .find(|job| crate::ledger::task::owner(&inner.data, &job.id).as_deref() == Some(task_id))
        .expect("建卡应留下一路 job");
    assert!(
        !job.submission_id.is_empty(),
        "submission_id 必须照旧生成，否则同一轮去重与合并定位退化"
    );
}

/// 私信建卡同样不落库，但卡照建。
#[test]
fn tool_create_writes_no_relay_line_in_dm() {
    let mut inner = scratch_inner("tool-create-dm");
    let out = create(&mut inner, "私信这一处", Some("rumi".into()));
    assert!(inner.room.is_empty(), "私信建卡不该写房间历史");
    assert!(inner.dms.is_empty(), "私信建卡不该写私信历史");
    let task_id = out["task_id"].as_str().expect("回执应带 task_id");
    assert!(crate::ledger::task::load(&inner.data, task_id).is_some());
}

#[test]
fn tool_create_returns_merged_receipt_with_duplicate_of() {
    let mut inner = scratch_inner("tool-create-merged-receipt");
    let first = create(&mut inner, "核对这段任务正文是否会并入", None);
    let first_id = first["task_id"].as_str().unwrap().to_string();
    let second = create(&mut inner, "核对这段任务正文是否会并入", None);
    assert_eq!(second["phase"], "merged");
    assert_eq!(second["duplicate_of"], first_id);
    assert_eq!(second["task_id"], second["duplicate_of"]);
    assert_eq!(second["duplicate_hint"], "先 show 该卡判断续跑");
}

#[test]
#[ignore]
fn measure_structured_dependency_dispatch() {
    use crate::{agent::tools::task::TaskToolRequest, ledger::task};
    use std::time::Instant;

    let mut inner = scratch_inner("structured-dispatch-bench");
    for i in 0..1000 {
        let id = format!("fixture-{i}");
        task::save(
            &inner.data,
            &task::TaskRecord {
                id: id.clone(),
                dispatch_id: id,
                scope: "room".into(),
                runner: "rumi".into(),
                goal: "历史任务的正文。".repeat(64),
                original_request: "历史任务的正文。".repeat(64),
                delivery_result: "历史回执。".repeat(128),
                source: task::TaskSource {
                    from: "smc".into(),
                    ..Default::default()
                },
                status: if i == 0 {
                    task::TaskStatus::Paused
                } else {
                    task::TaskStatus::Done
                },
                ..Default::default()
            },
        )
        .unwrap();
    }
    crate::ledger::enable_cache(&inner.data);
    inner.scheduling = false;
    let start = Instant::now();
    for i in 0..25 {
        let out = inner
            .task_tool_local(TaskToolRequest::Create {
                text: format!("读取当前夹具第 {i} 行"),
                runner: "rumi".into(),
                to: None,
                priority: 0,
                resources: vec![],
                depends_on: vec!["fixture-0".into()],
                from: "smc".into(),
                acceptance: vec!["回读夹具原文".into()],
                dispatch: test_dispatch(),
            })
            .unwrap();
        assert_eq!(out["phase"], "created");
    }
    assert!(inner.jobs.values().all(|job| job.life == Life::Queued));
    eprintln!(
        "25 structured creates + scheduling, 1000 historical cards: {:?}",
        start.elapsed()
    );
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[tokio::test]
#[ignore]
async fn measure_fanout_dispatch_with_subscriber() {
    use crate::{agent::tools::task::TaskToolRequest, ledger::task};
    use std::time::Instant;

    let mut inner = scratch_inner("fanout-dispatch-bench");
    inner
        .clients
        .insert("workerone".into(), super::super::outbox::Outbox::new());
    inner.agents.insert("workerone".into());
    std::fs::write(
        inner.data.join(crate::limits::CONFIG_FILE),
        r#"{"default":16}"#,
    )
    .unwrap();
    for (id, status) in [
        ("parent-done", task::TaskStatus::Done),
        ("parent-wait", task::TaskStatus::Paused),
        ("parent-fail", task::TaskStatus::Failed),
    ] {
        task::save(
            &inner.data,
            &task::TaskRecord {
                id: id.into(),
                dispatch_id: id.into(),
                scope: "room".into(),
                runner: "rumi".into(),
                source: task::TaskSource {
                    from: "smc".into(),
                    ..Default::default()
                },
                goal: "历史任务正文。".repeat(512),
                delivery_result: "实际工具回执。".repeat(4096),
                status,
                ..Default::default()
            },
        )
        .unwrap();
    }
    crate::ledger::enable_cache(&inner.data);
    for i in 0..180 {
        let deps = match i {
            0..16 => vec!["parent-done".into()],
            16..98 => vec!["parent-done".into(), "parent-wait".into()],
            _ => vec![
                "parent-done".into(),
                "parent-wait".into(),
                "parent-fail".into(),
            ],
        };
        inner
            .task_tool_local(TaskToolRequest::Create {
                text: format!("处理组合任务 {i}"),
                runner: "workerone".into(),
                to: None,
                priority: i,
                resources: vec![],
                depends_on: deps,
                from: "smc".into(),
                acceptance: vec!["核对输入标记".into()],
                dispatch: test_dispatch(),
            })
            .unwrap();
    }
    inner.task_subscribers.insert("workerone".into());
    inner.scheduling = false;
    let start = Instant::now();
    inner.schedule();
    let first = start.elapsed();
    assert_eq!(
        inner
            .jobs
            .values()
            .filter(|job| job.life == Life::Inflight)
            .count(),
        16
    );
    let start = Instant::now();
    for _ in 0..8 {
        inner.schedule();
    }
    eprintln!(
        "180-job fan-out: dispatch 16 = {first:?}; 8 warm passes = {:?}",
        start.elapsed()
    );
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn tool_create_returns_duplicate_receipt_with_duplicate_of() {
    let mut inner = scratch_inner("tool-create-duplicate-receipt");
    let first = create(&mut inner, "60 秒内重复提交这段正文", None);
    let first_id = first["task_id"].as_str().unwrap().to_string();
    let job = inner.jobs.values_mut().next().expect("应有在跑任务");
    job.life = Life::Inflight;
    job.accepted_ms = now_ms();

    let second = create(&mut inner, "60 秒内重复提交这段正文", None);
    assert_eq!(second["phase"], "duplicate");
    assert_eq!(second["duplicate_of"], first_id);
    assert_eq!(second["task_id"], second["duplicate_of"]);
    assert_eq!(second["duplicate_hint"], "先 show 该卡判断续跑");
}

#[test]
fn tool_create_keeps_different_dispatch_contracts_separate() {
    use crate::{agent::tools::task::TaskToolRequest, ledger::task};

    for inflight in [false, true] {
        let mut inner = scratch_inner("tool-create-contract");
        let prerequisite = create(&mut inner, "读取前置夹具", None);
        let prerequisite = prerequisite["task_id"].as_str().unwrap();
        let text = "从固定夹具读取内容并记录这一行";
        let first = create(&mut inner, text, None);
        let first = first["task_id"].as_str().unwrap();
        if inflight {
            let job = inner.jobs.get_mut(first).unwrap();
            job.life = Life::Inflight;
            job.accepted_ms = now_ms();
        }
        for change in [
            "dependency",
            "version",
            "output",
            "checks",
            "resource",
            "priority",
        ] {
            let mut spec = test_dispatch().unwrap();
            if change == "version" {
                spec.input.version = "v2".into();
            }
            if change == "output" {
                spec.output.reference = "fixture/other".into();
            }
            let out = inner
                .task_tool_local(TaskToolRequest::Create {
                    text: text.into(),
                    runner: "rumi".into(),
                    to: None,
                    priority: i32::from(change == "priority"),
                    resources: if change == "resource" {
                        vec!["fixture".into()]
                    } else {
                        vec![]
                    },
                    depends_on: if change == "dependency" {
                        vec![prerequisite.into()]
                    } else {
                        vec![]
                    },
                    from: "smc".into(),
                    acceptance: vec![if change == "checks" {
                        "回读常量第二行"
                    } else {
                        "回读常量原文"
                    }
                    .into()],
                    dispatch: Some(spec),
                })
                .unwrap();
            assert_eq!(out["phase"], "created", "{change}: {out}");
            let id = out["task_id"].as_str().unwrap();
            assert_ne!(id, first);
            if change == "dependency" {
                let job = &inner.jobs[id];
                assert!(job.life == Life::Queued);
                assert_eq!(job.depends_on, [prerequisite]);
                assert!(inner.waiting_reason(job).unwrap().contains(prerequisite));
            }
        }
        let original = task::load(&inner.data, first).unwrap();
        assert!(original.requirement_updates.is_empty());
        assert!(original.depends_on.is_empty());
        std::fs::remove_dir_all(&inner.data).unwrap();
    }
}

#[test]
fn dependency_lookup_preserves_visibility_and_checks_transitive_edges() {
    use crate::ledger::task;

    let inner = scratch_inner("dependency-lookup");
    let put = |id: &str, scope: &str, depends_on: &[&str], merged_from: &[&str]| {
        task::save(
            &inner.data,
            &task::TaskRecord {
                id: id.into(),
                dispatch_id: id.into(),
                scope: scope.into(),
                runner: "workerone".into(),
                goal: "核对文档".into(),
                source: task::TaskSource {
                    from: "owner".into(),
                    ..Default::default()
                },
                depends_on: depends_on.iter().map(|id| (*id).into()).collect(),
                merged_from: merged_from.iter().map(|id| (*id).into()).collect(),
                ..Default::default()
            },
        )
        .unwrap();
    };
    put("private", "dm", &[], &[]);
    put("public", "room", &["private"], &[]);
    put("absorbed", "room", &[], &[]);
    put("merge", "room", &[], &["absorbed"]);
    put("cycle", "room", &["cycle"], &[]);
    crate::ledger::enable_cache(&inner.data);
    assert_eq!(
        inner
            .validate_dependencies("owner", "", vec!["public".into(), "public".into()])
            .unwrap(),
        ["public"]
    );
    for id in ["public", "absorbed", "missing"] {
        let error = inner
            .validate_dependencies("guest", "", vec![id.into()])
            .unwrap_err();
        assert!(error.contains("不存在或不可见"), "{id}: {error}");
    }
    assert!(inner
        .validate_dependencies("guest", "", vec!["cycle".into()])
        .unwrap_err()
        .contains("形成循环"));
    std::fs::remove_dir_all(&inner.data).unwrap();
}

/// 用户手打的 `Talk` 仍照旧落库，正文与 tag 与改动前一致。
#[test]
fn manual_talk_still_records_line() {
    let mut inner = scratch_inner("manual-talk");
    let expected_tag = inner.source_tag("smc");
    let created = inner
        .start_independent(
            HUB_CHAT_HOST,
            "smc",
            "手打一句".into(),
            "rumi".into(),
            None,
            false,
            0,
            Vec::new(),
            Vec::new(),
            None,
            true,
            None,
        )
        .expect("手打消息应成功");
    assert!(
        matches!(
            created,
            crate::hub::jobs::StartIndependentOutcome::Created { .. }
        ),
        "手打消息应建卡"
    );
    assert_eq!(inner.room.len(), 1, "手打消息仍要落进房间历史");
    match inner.room.front().expect("应有一条记录") {
        Hist::Msg {
            text, tag, task_id, ..
        } => {
            assert_eq!(text, "@rumi 手打一句");
            assert_eq!(tag, expected_tag, "tag 与改动前一致（人发的留空）");
            assert!(task_id.is_empty(), "刚发出时还没有卡号");
        }
        other => panic!("手打消息应是 Hist::Msg，实际 {other:?}"),
    }
}

#[test]
fn session_mcp_grant_covers_owner_aliases_and_authorized_editors() {
    let mut hub = scratch_inner("session-mcp-grant");
    // scratch_inner 的主人固定是 smc；编辑者集合初始为空。
    assert!(hub.session_mcp_granted("smc"));
    assert!(!hub.session_mcp_granted("mac"));
    hub.editors.insert("mac".into());
    assert!(hub.session_mcp_granted("mac"));
    assert!(!hub.session_mcp_granted("stranger"));
    // 主人的设备坐席别名仍按主人放行。
    hub.seats.insert(
        "/smc/smc-studio".into(),
        super::super::types::Seat {
            person: "smc".into(),
            device: "smc-studio".into(),
            kind: rumi_core::protocol::ClientKind::Desktop,
            sha: String::new(),
            update_state: String::new(),
            update_error: String::new(),
            deployment: None,
            agent: false,
            editor: true,
            gen: 1,
            session: String::new(),
        },
    );
    assert!(hub.session_mcp_granted("smc-studio"));
    std::fs::remove_dir_all(&hub.data).unwrap();
}

#[test]
fn chat_mention_mcp_target_accepts_editors_not_strangers() {
    let mut hub = scratch_inner("chat-mcp-target");
    std::fs::write(
        hub.data.join("mcp.json"),
        r#"{"mcpServers":{"office":{"command":"echo","tools":["read"]}}}"#,
    )
    .unwrap();
    std::fs::write(
        hub.data.join("rumi.config.json"),
        r#"{"permissions":{"session":{"allow":["mcp/office/read"]}}}"#,
    )
    .unwrap();
    hub.editors.insert("mac".into());
    assert_eq!(
        hub.resolve_chat_mention_target("smc", "office").unwrap(),
        "office"
    );
    assert_eq!(
        hub.resolve_chat_mention_target("mac", "office").unwrap(),
        "office"
    );
    let err = hub
        .resolve_chat_mention_target("stranger", "office")
        .unwrap_err();
    assert!(err.contains("授权编辑者"), "拒绝话术应说明主人或授权编辑者：{err}");
    assert!(hub.resolve_chat_mention_target("mac", "not-a-server").is_err());
    std::fs::remove_dir_all(&hub.data).unwrap();
}
