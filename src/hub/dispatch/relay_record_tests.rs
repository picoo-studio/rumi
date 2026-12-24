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
        scheduling: true,
        task_publication_pending: std::cell::Cell::new(false),
        task_subscribers: HashSet::new(),
        packed_task_subscribers: HashSet::new(),
        cron_subscribers: HashSet::new(),
        turn_chunk_seq: HashMap::new(),
        local_job_tx,
        local_job_cancels: HashMap::new(),
        followups: HashMap::new(),
        data: dir,
        worktree_repo: None,
        seq: 1,
        machine: Vec::new(),
        last_prune_ms: 0,
        cron_deferred: HashMap::new(),
        cron_settling: HashSet::new(),
    }
}

/// 测试里直接驱动定时收口：跳过模型抽取，用已构造的 typed 结论走与
/// `LocalJobEvent::CronSettled` 相同的 `finish_cron_settlement` 路径。
fn settle_cron_conclusion(
    inner: &mut Inner,
    cron_id: &str,
    run: &crate::integrations::cron::CronRun,
    conclusion: crate::agent::llm::CronConclusion,
) {
    let result =
        crate::integrations::cron::progress::settle_conclusion(&inner.data, run, &conclusion);
    inner.finish_cron_settlement(cron_id, &run.run_id, result);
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
    let sender = Outbox::new();
    hub.clients.insert("smc".into(), sender.clone());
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

    // 点名注册执行器：走正常 chat 循环（mention 标记），不再是一次性 JSON 决策。
    hub.on_client(
        "smc",
        room_ask("chat-v1-test-epoch-write", "@bridge please send hello"),
    );
    let job_id = hub.jobs.values().next().unwrap().id.clone();
    assert!(hub.jobs[&job_id].mention && hub.jobs[&job_id].chat);
    assert_eq!(hub.jobs[&job_id].runner, "bridge");
    assert!(hub.pending_room_mentions.is_empty());
    // 会话工具准备草稿：把 job 置为在途，模拟 rumi_executor prepare_action 交回 Hub。
    let job = hub.jobs.get_mut(&job_id).unwrap();
    job.life = Life::Inflight;
    job.host = HUB_CHAT_HOST.into();
    let (reply, ack) = tokio::sync::oneshot::channel();
    hub.prepare_executor_action_from_session(
        job_id.clone(),
        "send".into(),
        serde_json::Map::from_iter([("text".into(), json!("hello"))]),
        reply,
    );
    assert!(ack.await.unwrap().is_ok());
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

    // 再准备一份草稿，随后撤销授权：确认码不得再提交。
    let (reply, ack) = tokio::sync::oneshot::channel();
    hub.prepare_executor_action_from_session(
        job_id.clone(),
        "send".into(),
        serde_json::Map::from_iter([("text".into(), json!("hello"))]),
        reply,
    );
    assert!(ack.await.unwrap().is_ok());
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
    hub.jobs.clear();
    assert!(crate::ledger::task::list(&hub.data).is_empty());

    std::fs::remove_dir_all(&hub.data).unwrap();
}

#[tokio::test]
async fn named_executor_mention_routes_to_normal_chat_not_one_shot() {
    let mut hub = scratch_inner("named-mention-chat");
    let (tx, _rx) = mpsc::unbounded_channel();
    hub.local_job_tx = tx;
    let sender = Outbox::new();
    hub.clients.insert("smc".into(), sender.clone());
    let dir = hub.data.join("executors/reviewer");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("executor.json"),
        r#"{"id":"reviewer","local":true,"usage":"查询评审会话走已授权的工具。"}"#,
    )
    .unwrap();
    std::fs::write(dir.join("duty.md"), "维护评审会话，按页查询。").unwrap();
    // 注册执行器的点名走正常 chat 循环（mention 标记），不再是一次性语义路由。
    hub.on_client("smc", room_ask("chat-v1-test-epoch-named", "@reviewer hey"));
    assert_eq!(hub.jobs.len(), 1);
    let job = hub.jobs.values().next().unwrap();
    assert!(job.mention && job.chat && !job.task);
    assert_eq!(job.runner, "reviewer");
    assert_eq!(job.text, "hey");
    assert!(hub.pending_room_mentions.is_empty());
    assert!(crate::ledger::task::list(&hub.data).is_empty());
    // 点名会话注入的是被点名执行器的 duty/usage（launch_local_chat 的 mention 分支取这里）。
    let (duty, _scope) = crate::executor::prompt_for(&hub.data, "reviewer");
    assert_eq!(duty, "维护评审会话，按页查询。");
    assert_eq!(
        hub.executor_usage("reviewer").as_deref(),
        Some("查询评审会话走已授权的工具。")
    );
    // 点名正文里的确认码仍走一次性确认通道，不建会话 job。
    let code = "0123456789abcdef0123456789abcdef0123";
    hub.on_client(
        "smc",
        room_ask("chat-v1-test-epoch-confirm", &format!("@reviewer confirm-{code}")),
    );
    assert_eq!(hub.jobs.len(), 1);
    assert!(hub.pending_room_mentions.contains_key("chat-v1-test-epoch-confirm"));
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
async fn room_mention_routes_once_without_duplicate_dispatch() {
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
        (Some("invalid-url"), false, "llm.url 无效"),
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
    // reviewer 只是会话 MCP 名（非注册执行器）：点名仍走一次性通道，先做模型预检。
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
    // reviewer 只是会话 MCP 名（非注册执行器）：点名走一次性通道。注册执行器的点名
    // 已改走正常 chat 循环，见 named_executor_mention_runs_normal_chat。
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
    // reviewer 以会话 MCP 名身份被点名：配置服务器与放行权限，使 read_tools 有内容。
    std::fs::write(
        hub.data.join("mcp.json"),
        json!({"mcpServers":{"reviewer":{"url":format!("http://{}/mcp/reviewer", listener.local_addr().unwrap())}}}).to_string(),
    )
    .unwrap();
    std::fs::write(
        hub.data.join("rumi.config.json"),
        r#"{"permissions":{"allow":["mcp/reviewer/*"]}}"#,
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
        // 会话 MCP 名不是注册执行器，task 决策无法建卡派单，应收口为错误。
        ("交办的请求", r#"{"kind":"task"}"#),
    ];
    for (i, (text, answer)) in cases.into_iter().enumerate() {
        let id = format!("chat-v1-test-epoch-room-{i}");
        let send = || {
            if i == 0 {
                room_ask(&id, "@reviewer hey")
            } else {
                ClientMsg::Ask {
                    text: format!("@reviewer {text}"),
                    to: None,
                    runner: Some(RUMI.into()),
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
        assert!(input["duty"].is_null());
        assert!(input["usage"].is_null());
        assert_eq!(
            input["read_tools"],
            json!([
                {"name":"list_sessions","description":"按页查询评审会话",
                 "input_schema":{"type":"object","properties":{"page":{"type":"integer"}}}},
                {"name":"write_session","description":"写评审会话",
                 "input_schema":{"type":"object"}},
                {"name":"other_read","description":"另一个只读工具",
                 "input_schema":{"type":"object"}}
            ])
        );
        assert_eq!(input["message"], text);
        if i == 1 {
            assert_eq!(input["previous_exchange"]["answer"], "Hey!");
        }
        assert!(hub.jobs.is_empty());
        assert!(crate::ledger::task::list(&hub.data).is_empty());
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
        assert!(hub.jobs.is_empty());
        assert!(crate::ledger::task::list(&hub.data).is_empty());
        assert!(
            matches!(hub.find_line(&id), Some(Hist::Msg { task_id, .. }) if task_id.is_empty())
        );
        if i <= 1 {
            let expected = if i == 0 {
                "Hey!"
            } else {
                "已派给执行器，任务已开始执行。"
            };
            assert!(matches!(hub.room.back(),
                Some(Hist::Prog { job_id, runner, text, phase: Phase::Done, task_id, .. })
                if job_id == &id && runner == RUMI && text == expected && task_id.is_empty()));
            assert!(sender.inner.lock().unwrap().q.iter().any(|item| {
                matches!(serde_json::from_slice::<ServerMsg>(&item.frame[4..]),
                    Ok(ServerMsg::Prog { job_id, phase: Phase::Done, text, task_id, .. })
                    if job_id == id && text == expected && task_id.is_empty())
            }));
        } else {
            assert!(sender.inner.lock().unwrap().q.iter().any(|item| {
                matches!(serde_json::from_slice::<ServerMsg>(&item.frame[4..]),
                    Ok(ServerMsg::Prog { job_id, phase: Phase::Error, text, .. })
                    if job_id == id && (text.contains("未派单") || text.contains("无法指派")))
            }));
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
        None,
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
        assert!(input["duty"].is_null());
        assert_eq!(input["message"], text);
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
        dispatch: test_dispatch(),
        origin: Default::default(),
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
    assert_eq!(card.status, crate::ledger::task::TaskStatus::Todo);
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
        dispatch: test_dispatch(),
        origin: Default::default(),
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
    // 无独立收尾裁判：执行 done 即直接结案，不依赖模型配置。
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
                dispatch: test_dispatch(),
                origin: Default::default(),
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
            // 无独立收尾裁判：执行 done 且无未了结 TODO 即直接结案。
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
        Some("等待执行，将自动开始")
    );
    let card = task::load(&inner.data, &id).unwrap();
    assert_eq!(card.status, TaskStatus::Todo);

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
            executors: Vec::new(),
            mcp_servers: Vec::new(),
        },
    );
    inner.scheduling = false;
    inner.schedule();
    assert!(inner.jobs[&id].life == Life::Inflight);
}

fn active_chat(inner: &mut Inner) -> String {
    inner.on_client("smc", room_ask("chat-start", "整理会话里的资料"));
    let job = inner.jobs.values_mut().next().expect("chat job");
    job.life = Life::Inflight;
    job.id.clone()
}

#[test]
fn retired_mulling_requests_are_rejected_without_replay() {
    let mut hub = scratch_inner("retired-mull");
    let owner = Outbox::new();
    hub.clients.insert("smc".into(), owner.clone());
    let latest = |outbox: &Outbox| {
        let queue = outbox.inner.lock().unwrap();
        serde_json::from_slice::<ServerMsg>(&queue.q.back().unwrap().frame[4..]).unwrap()
    };
    hub.on_client(
        "smc",
        ClientMsg::Mull {
            id: "request".into(),
            prompt_template: String::new(),
            pair: Box::new([
                rumi_core::protocol::MullTerm {
                    label: "甲".into(),
                    source: String::new(),
                    excerpt: String::new(),
                    kind: rumi_core::protocol::MullKind::Keyword,
                },
                rumi_core::protocol::MullTerm {
                    label: "乙".into(),
                    source: String::new(),
                    excerpt: String::new(),
                    kind: rumi_core::protocol::MullKind::Keyword,
                },
            ]),
        },
    );
    assert!(matches!(
        latest(&owner),
        ServerMsg::MullResult { id, result: Err(error) } if id == "request" && error.contains("退役")
    ));
    hub.on_client("smc", ClientMsg::LoopIntents);
    assert!(matches!(
        latest(&owner),
        ServerMsg::LoopIntents { result: Err(error) } if error.contains("退役")
    ));
    hub.on_client(
        "smc",
        ClientMsg::ReviewLoopIntent { id: "proposal".into(), approve: true },
    );
    assert!(matches!(
        latest(&owner),
        ServerMsg::LoopIntentReviewed { id, result: Err(error) } if id == "proposal" && error.contains("退役")
    ));
    assert!(hub.jobs.is_empty());
    std::fs::remove_dir_all(&hub.data).unwrap();
}

#[test]
fn stacked_chat_stacks_silently_without_reassigning_the_job() {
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
                receipts += 1;
            }
            _ => {}
        }
    }
    assert!(saved);
    // 插话静默接续：不再发排队短回执。
    assert_eq!(receipts, 0);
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

    inner.finish_inflight(HUB_CHAT_HOST, &id, Phase::Done, "已核对完毕。".into());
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
    inner.finish_inflight(HUB_CHAT_HOST, &id, Phase::Done, "你好。".into());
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
                "tool_calls": [{"id":"call-1", "type":"function", "function":{"name":"rumi_cron","arguments":"{\"action\":\"list\"}"}}]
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
            listed |= action == "管理定时" && result.starts_with("完成");
            if action == followup::INJECTED_ACTION {
                inner.on_task_event(HUB_CHAT_HOST, &id, &action, &target, &result);
            }
        }
    }
    assert!(listed);
    assert!(!inner.followups.contains_key(&id));
    inner.finish_inflight(HUB_CHAT_HOST, &id, Phase::Done, answer);
    assert!(inner.jobs.is_empty());
    assert!(crate::ledger::task::matching(&inner.data, |_| true).is_empty());
    server.abort();
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn room_chat_never_waits_for_background_slots_or_other_dialogues() {
    let mut inner = scratch_inner("chat-lane-isolated");
    let config = inner.data.join("runtime/config");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("execution-nodes.json"),
        r#"{"default":1,"session":1}"#,
    )
    .unwrap();
    let id = active_chat(&mut inner);
    let mut background = inner.jobs[&id].clone();
    background.id = "background-busy".into();
    background.chat = false;
    background.foreground = false;
    background.task = true;
    background.host = HUB_CHAT_HOST.into();
    background.submission_id = "background-busy".into();
    background.life = Life::Inflight;
    inner.jobs.insert(background.id.clone(), background);
    assert!(inner.node_task_count(HUB_CHAT_HOST) >= 1);

    inner.on_client("another", room_ask("other-dialogue", "另一场对话"));
    let other = inner
        .jobs
        .values()
        .find(|job| job.chat && job.asker == "another")
        .unwrap();
    assert_eq!(
        inner.waiting_reason(other),
        None,
        "对话 lane 不跟后台占地，也不按执行位限额排队"
    );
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
    inner.finish_inflight(HUB_CHAT_HOST, &id, Phase::Done, "首轮结束".into());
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
    def.card.goal = "包含巡检结果".into();
    crate::integrations::cron::save(&inner.data.join("log"), &def).unwrap();
    def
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

/// 任务线压着在跑的卡不挡 cron：两条 10 分钟巡检同一 tick 照常到点派，
/// 运行记录只落 Started，不出现 Skipped。
#[test]
fn cron_fires_on_due_while_task_lane_busy() {
    use crate::integrations::cron::{self, RunStatus};

    let mut inner = scratch_inner("cron-task-lane-busy");
    let now = now_ms() as i64;
    let anchor = now - 20 * 60_000;
    let log = inner.data.join("log");
    for tag in ["patrol-a", "patrol-b"] {
        let mut def = cron_for_test(&mut inner, tag);
        def.schedule.expr = "@every 10m".into();
        def.created_by.at = anchor;
        def.last_due = anchor + 10 * 60_000;
        def.next_run = now;
        cron::save(&log, &def).unwrap();
    }
    // 任务线上压着一张在跑的普通任务卡（非对话、非 cron）。
    let id = active_chat(&mut inner);
    let mut task_lane = inner.jobs[&id].clone();
    task_lane.id = "long-task-card".into();
    task_lane.chat = false;
    task_lane.foreground = false;
    task_lane.task = true;
    task_lane.host = HUB_CHAT_HOST.into();
    task_lane.submission_id = "long-task-card".into();
    task_lane.life = Life::Inflight;
    inner.jobs.insert(task_lane.id.clone(), task_lane);
    assert_eq!(inner.node_task_count(HUB_CHAT_HOST), 1);

    inner.cron_tick(now);

    for tag in ["patrol-a", "patrol-b"] {
        let saved = cron::load(&log, tag).unwrap();
        let run = saved.last().expect("到点必须落运行记录");
        assert_eq!(run.status, RunStatus::Started, "{tag} 被任务线挡住了");
        assert_eq!(run.due_at, now);
        assert!(
            saved.runs.iter().all(|run| run.status != RunStatus::Skipped),
            "{tag} 不该留 Skipped：{:?}",
            saved.runs
        );
        let job = inner.jobs.get(&run.job_id).expect("cron 轮次要派出 job");
        assert!(job.cron);
        // cron 走自己的槽，不被任务线上的卡判成等待。
        assert_eq!(inner.waiting_reason(job), None, "{tag} 应可与任务线并行");
    }
    assert!(inner.jobs.contains_key("long-task-card"), "任务线不受影响");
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
            status: TaskStatus::Todo,
            pause_req: true,
            result: "重启后失联，暂停等待人工核对".into(),
            ..Default::default()
        },
    )
    .unwrap();

    // 手动暂停（todo+pause_req）是可收口状态；收口前 busy 成立，下一到期轮按 skip 会被跳过（缺陷基线）。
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

/// 创建期干跑校验：不可运行的定义创建失败、不落盘、不启用，也不派发任何执行。
#[test]
fn cron_create_rejects_unrunnable_defs_without_persisting() {
    use crate::agent::tools::cron::CronToolRequest;
    use crate::integrations::cron;

    let mut inner = scratch_inner("cron-create-check");
    inner.machine.push("test-machine".into());
    let log = inner.data.join("log");
    let base = json!({"name":"探针","schedule":{"expr":"@every 1h"},"tz":"UTC"});
    let mut bad_runner = base.clone();
    bad_runner["runner"] = json!("ghost-executor");
    let mut bad_steps = base.clone();
    bad_steps["card"] =
        json!({"title":"探针卡","goal":"验证","steps":[{"n":2,"title":"第二步"}]});
    let mut empty_goal = base.clone();
    empty_goal["card"] = json!({"title":"探针卡","goal":"  "});
    for (input, expected) in [
        (bad_runner.clone(), "未知执行器"),
        (bad_steps, "必须从 1 起连续"),
        (empty_goal, "card.goal 不能为空"),
    ] {
        let error = inner.cron_put("smc", &input.to_string()).unwrap_err();
        assert!(error.contains("创建校验失败"), "{error}");
        assert!(error.contains(expected), "{error}");
        // 失败不落盘、不启用、不派发。
        assert!(cron::load_all(&log).is_empty());
        assert!(inner.jobs.is_empty());
    }
    // 对话工具入口（rumi_cron create → Put）走同一套校验。
    let error = inner
        .cron_tool_local(CronToolRequest::Put {
            def: bad_runner.to_string(),
            from: None,
        })
        .unwrap_err();
    assert!(error.contains("创建校验失败"), "{error}");
    assert!(cron::load_all(&log).is_empty());
    assert!(inner.jobs.is_empty());
    std::fs::remove_dir_all(&inner.data).unwrap();
}

/// 创建期核对执行器登记与后端配置：会话专用/后端缺文件/process 模板拒收定时正文都创建失败；
/// 已登记执行器不要求当前在线，创建本身不派发。覆盖已有 id 的更新沿用原行为。
#[test]
fn cron_create_checks_executor_registry_and_backend() {
    use crate::integrations::cron;

    let mut inner = scratch_inner("cron-create-executor");
    let log = inner.data.join("log");
    let data = inner.data.clone();
    let register = |id: &str, manifest: Value| {
        let dir = data.join("executors").join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("executor.json"), manifest.to_string()).unwrap();
    };
    let def = |runner: &str, title: &str| {
        json!({
            "name":"探针","runner":runner,
            "schedule":{"expr":"@every 1h"},"tz":"UTC",
            "card":{"title":title,"goal":"验证"}
        })
    };
    // 会话专用执行器不能接定时任务。
    register("sess", json!({"id":"sess","session_only":true}));
    let error = inner
        .cron_put("smc", &def("sess", "探针卡").to_string())
        .unwrap_err();
    assert!(error.contains("仅用于会话操作"), "{error}");
    assert!(cron::load_all(&log).is_empty());
    // 外部执行器已登记但 adapter 文件缺失：创建期就失败，不留跑不动的定义。
    register("demo", json!({"id":"demo","adapter":"adapter.py"}));
    let error = inner
        .cron_put("smc", &def("demo", "探针卡").to_string())
        .unwrap_err();
    assert!(error.contains("后端不可用"), "{error}");
    assert!(cron::load_all(&log).is_empty());
    // process 执行器：派发时按正文首词取操作名，标题不是登记操作就创建失败。
    register(
        "proc",
        json!({"id":"proc","process":{"program":"/bin/echo","operations":{"check":["{@}"]}}}),
    );
    let error = inner
        .cron_put("smc", &def("proc", "探针卡").to_string())
        .unwrap_err();
    assert!(error.contains("无法接收定时正文"), "{error}");
    assert!(error.contains("未登记的操作"), "{error}");
    assert!(cron::load_all(&log).is_empty());
    inner
        .cron_put("smc", &def("proc", "check").to_string())
        .expect("首词是登记操作即可创建");
    // 已登记的本地执行器：不要求当前在线也能创建；创建不派发、不记运行。
    register("beta", json!({"id":"beta","local":true}));
    inner
        .cron_put("smc", &def("beta", "探针卡").to_string())
        .expect("已登记执行器可创建");
    let saved = cron::load_all(&log);
    assert_eq!(saved.len(), 2);
    for def in &saved {
        assert!(def.enabled);
        assert!(def.runs.is_empty());
    }
    assert!(inner.jobs.is_empty());
    // 覆盖已有 id 走更新路径：存量行为不受创建期校验影响。
    let mut overwrite = def("ghost-executor", "探针卡");
    overwrite["id"] = json!(saved[0].id);
    inner
        .cron_put("smc", &overwrite.to_string())
        .expect("更新路径照旧");
    assert_eq!(
        cron::load(&log, &saved[0].id).unwrap().runner,
        "ghost-executor"
    );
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
            RunStatus::Checked,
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
            "正在巡检".into());
        inner.finish_inflight("test-runner", &started.job_id, phase, result.into());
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
fn cron_worktree_lock_busy_skips_while_previous_run_still_running() {
    use crate::integrations::cron::{self, OnOverlap, RunStatus};
    use rumi_core::protocol::{CronAction, CRON_WORKTREE_PREP_FAILED};

    let mut inner = scratch_inner("cron-lock-busy");
    let mut def = cron_for_test(&mut inner, "lock-busy");
    def.on_overlap = OnOverlap::Queue;
    def.on_fail.pause_after = 3;
    def.fail_streak = 2;
    let log = inner.data.join("log");
    cron::save(&log, &def).unwrap();

    // 上一轮仍在 running（Started 未 end），持有 worktree 管理锁。
    inner.cron_control("smc", &def.id, CronAction::Run).unwrap();
    let first = cron::load(&log, &def.id).unwrap().last().unwrap().clone();
    assert_eq!(first.status, RunStatus::Started);

    // Queue 语义下本轮照常派发；执行端撞活锁超时，带显式前缀回报。
    inner.cron_control("smc", &def.id, CronAction::Run).unwrap();
    let second = cron::load(&log, &def.id).unwrap().last().unwrap().clone();
    assert_ne!(second.run_id, first.run_id);
    let job = inner.jobs.get_mut(&second.job_id).unwrap();
    job.life = Life::Inflight;
    job.host = "test-runner".into();
    let error = format!(
        "{CRON_WORKTREE_PREP_FAILED}：worktree 管理锁不可用（不自动移除已有锁）：等待 60.0s 后仍被占用：File exists (os error 17)"
    );
    inner.finish_inflight("test-runner", &second.job_id, Phase::Error, error);
    let saved = cron::load(&log, &def.id).unwrap();
    let recorded = saved.last().unwrap();
    assert_eq!(recorded.status, RunStatus::Skipped);
    assert!(recorded.reason.contains("仍被占用"), "{}", recorded.reason);
    assert!(
        recorded.reason.contains("上一轮运行未结束"),
        "{}",
        recorded.reason
    );
    // 不计 fail_streak、不触发自动暂停；上一轮记录不受影响。
    assert_eq!(saved.fail_streak, 2);
    assert!(saved.enabled);
    assert!(saved
        .runs
        .iter()
        .any(|r| r.run_id == first.run_id && r.status == RunStatus::Started));

    // 真跑落库样例：直接读盘上的 cron 定义文件，打印 skipped 运行记录原文
    // （status=skipped、reason 全文、fail_streak 仍为 2），供 --nocapture 回读。
    let raw_path = log.join("cron").join(format!("{}.json", def.id));
    let raw_json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&raw_path).unwrap()).unwrap();
    let skipped_raw = raw_json["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["run_id"].as_str() == Some(second.run_id.as_str()))
        .unwrap()
        .clone();
    assert_eq!(skipped_raw["status"].as_str(), Some("skipped"));
    eprintln!(
        "RUMI_SKIPPED_SAMPLE {}",
        serde_json::json!({
            "file": raw_path.display().to_string(),
            "run": skipped_raw,
            "fail_streak": raw_json["fail_streak"],
            "enabled": raw_json["enabled"],
        })
    );

    // 上一轮收口（手动停止，不动 streak）后再撞活锁：仍按超时失败计连续失败，
    // 到 pause_after 自动暂停，现有口径不变。
    let job = inner.jobs.get_mut(&first.job_id).unwrap();
    job.life = Life::Inflight;
    job.host = "test-runner".into();
    inner.finish_inflight("test-runner", &first.job_id, Phase::Error, STOPPED.into());
    let saved = cron::load(&log, &def.id).unwrap();
    assert_eq!(saved.fail_streak, 2);
    inner.cron_control("smc", &def.id, CronAction::Run).unwrap();
    let third = cron::load(&log, &def.id).unwrap().last().unwrap().clone();
    let job = inner.jobs.get_mut(&third.job_id).unwrap();
    job.life = Life::Inflight;
    job.host = "test-runner".into();
    let error = format!(
        "{CRON_WORKTREE_PREP_FAILED}：worktree 管理锁不可用（不自动移除已有锁）：等待 60.0s 后仍被占用：File exists (os error 17)"
    );
    inner.finish_inflight("test-runner", &third.job_id, Phase::Error, error);
    let saved = cron::load(&log, &def.id).unwrap();
    assert_eq!(saved.last().unwrap().status, RunStatus::Failed);
    assert_eq!(saved.fail_streak, 3);
    assert!(!saved.enabled);
    assert!(saved.paused_reason.contains("未推进"));
    std::fs::remove_dir_all(&inner.data).unwrap();
}

/// 单轮超过时间预算：强制收尾本轮，账本收尾结论写明超时与已到进度。
#[test]
fn cron_round_over_budget_is_force_closed_with_timeout_and_progress() {
    use crate::integrations::cron::{self, RunStatus};
    use rumi_core::protocol::CronAction;

    let mut inner = scratch_inner("cron-budget-reap");
    let mut def = cron_for_test(&mut inner, "budget-reap");
    def.schedule.expr = "@every 10m".into();
    def.on_fail.pause_after = 3;
    let log = inner.data.join("log");
    cron::save(&log, &def).unwrap();

    inner.cron_control("smc", &def.id, CronAction::Run).unwrap();
    let run = cron::load(&log, &def.id).unwrap().last().unwrap().clone();
    assert_eq!(run.status, RunStatus::Started);

    // 10 分钟节拍 → 默认预算 7 分钟；这一轮已实际跑了 8 分钟。
    let now = now_ms() as i64;
    let job = inner.jobs.get_mut(&run.job_id).unwrap();
    job.life = Life::Inflight;
    job.host = "test-runner".into();
    job.started_ms = (now - 8 * 60_000) as u64;
    job.status = "正在核对第 3 步：回读验收清单".into();

    inner.cron_tick(now);

    let saved = cron::load(&log, &def.id).unwrap();
    let closed = saved
        .runs
        .iter()
        .find(|item| item.run_id == run.run_id)
        .unwrap();
    assert_eq!(closed.status, RunStatus::Failed);
    assert!(closed.reason.contains("单轮超时"), "{}", closed.reason);
    assert!(closed.reason.contains("7 分钟"), "{}", closed.reason);
    assert!(
        closed
            .reason
            .contains("已到进度：正在核对第 3 步：回读验收清单"),
        "{}",
        closed.reason
    );
    assert_eq!(closed.ended_at, now);
    assert!(!inner.jobs.contains_key(&run.job_id), "超时轮次应从执行队列摘除");
    assert_eq!(saved.fail_streak, 1);
    assert!(saved.enabled, "一次超时不至于立刻暂停");
    std::fs::remove_dir_all(&inner.data).unwrap();
}

/// 超时强制收尾后 busy 归零：正点的下一轮照常触发，不被 on_overlap 连续跳过。
#[test]
fn cron_timeout_does_not_skip_the_next_due_round() {
    use crate::integrations::cron::{self, RunStatus};
    use rumi_core::protocol::CronAction;

    let mut inner = scratch_inner("cron-budget-next");
    let now = now_ms() as i64;
    let mut def = cron_for_test(&mut inner, "budget-next");
    def.schedule.expr = "@every 10m".into();
    def.on_fail.pause_after = 3;
    def.created_by.at = now - 30 * 60_000;
    def.last_due = now - 10 * 60_000;
    def.next_run = now;
    let log = inner.data.join("log");
    cron::save(&log, &def).unwrap();

    inner.cron_control("smc", &def.id, CronAction::Run).unwrap();
    let first = cron::load(&log, &def.id).unwrap().last().unwrap().clone();
    assert_eq!(first.status, RunStatus::Started);
    let job = inner.jobs.get_mut(&first.job_id).unwrap();
    job.life = Life::Inflight;
    job.host = "test-runner".into();
    job.started_ms = (now - 8 * 60_000) as u64;
    job.status = "正在核对第 3 步".into();

    inner.cron_tick(now);

    let saved = cron::load(&log, &def.id).unwrap();
    let closed = saved
        .runs
        .iter()
        .find(|item| item.run_id == first.run_id)
        .unwrap();
    assert_eq!(closed.status, RunStatus::Failed);
    assert!(closed.reason.contains("单轮超时"), "{}", closed.reason);
    let next = saved.last().unwrap();
    assert_ne!(next.run_id, first.run_id);
    assert_eq!(next.status, RunStatus::Started);
    assert_eq!(next.due_at, now);
    assert!(
        saved.runs.iter().all(|item| item.status != RunStatus::Skipped),
        "超时轮不得把下一轮 skip 掉"
    );
    assert!(!inner.jobs.contains_key(&first.job_id));
    assert!(inner.jobs.contains_key(&next.job_id));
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
    inner.jobs.remove(&started.job_id);
    settle_cron_conclusion(
        &mut inner,
        &def.id,
        &started,
        crate::agent::llm::CronConclusion::NoChange {
            reason: "待决未变".into(),
            evidence: "待决仍为 pending".into(),
            next_step: None,
        },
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
fn cron_follows_latest_task_and_resumes_after_closure() {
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
    // 本例只验观察门槛与跟进对象；受阻现在计入连续未推进，别让夹具的 pause_after=1 提前暂停。
    def.on_fail.pause_after = 0;
    def.next_run = def.created_by.at + 3_600_000;
    cron::save(&log, &def).unwrap();
    let tick = |inner: &mut Inner| {
        inner.cron_tick(cron::load(&log, &def.id).unwrap().next_run);
        cron::load(&log, &def.id).unwrap().last().unwrap().clone()
    };
    let finish = |inner: &mut Inner,
                  run: &cron::CronRun,
                  conclusion: crate::agent::llm::CronConclusion| {
        assert_eq!(run.status, RunStatus::Started);
        inner.jobs.remove(&run.job_id);
        settle_cron_conclusion(inner, &def.id, run, conclusion);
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
            crate::agent::llm::CronConclusion::Progress {
                reason: "派单".into(),
                evidence: "建卡回执".into(),
                next_step: "等待交付".into(),
                task_id: Some(id.into()),
                note: None,
            },
        );
    };
    let checked = crate::agent::llm::CronConclusion::Checked {
        reason: "已检查".into(),
        evidence: "回读任务".into(),
        next_step: None,
    };
    let first = tick(&mut inner);
    finish(&mut inner, &first, checked.clone());
    let dispatch = tick(&mut inner);
    create(&mut inner, &dispatch, "first-card", TaskStatus::Todo);

    let observed = tick(&mut inner);
    assert!(inner.jobs[&observed.job_id]
        .text
        .contains("观察任务：first-card"));
    finish(
        &mut inner,
        &observed,
        crate::agent::llm::CronConclusion::Blocked {
            reason: "前置未就绪".into(),
            evidence: "回读当前回执".into(),
            next_step: "等待发起人决定".into(),
        },
    );
    let skipped = tick(&mut inner);
    assert_eq!(skipped.status, RunStatus::NoChange);
    assert!(skipped.job_id.is_empty() && inner.jobs.is_empty());

    // 前置卡结案（done）改变输入快照，触发下一轮跟进重新派发。
    let mut old = task::load(&data, "first-card").unwrap();
    old.status = TaskStatus::Done;
    task::save(&data, &old).unwrap();
    let resumed = tick(&mut inner);
    create(&mut inner, &resumed, "second-card", TaskStatus::Todo);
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
        inner.jobs.remove(&started.job_id);
        settle_cron_conclusion(
            &mut inner,
            &def.id,
            &started,
            crate::agent::llm::CronConclusion::Progress {
                reason: "交付已更新".into(),
                evidence: "回读交付".into(),
                next_step: "负责人验收".into(),
                task_id: None,
                note: Some("delivery.md".into()),
            },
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

/// 僵尸轮兜底：started 未 end 且执行已丢失（Inflight 超失联租约无心跳/痕迹）时，
/// 本轮按 Failed 收口、僵尸 job 移除，到点的下一轮恢复派发，不再被永久 skip。
#[test]
fn cron_zombie_started_round_is_reaped_and_next_round_fires() {
    use crate::integrations::cron::{self, RunStatus};

    let mut inner = scratch_inner("cron-zombie-reap");
    let mut def = cron_for_test(&mut inner, "zombie");
    def.schedule.expr = "@every 1m".into();
    // 这里只验证僵尸轮兜底：把单轮时间预算放得足够宽，不让预算先收口。
    def.time_budget_minutes = 30;
    def.on_fail.pause_after = 3;
    let t0: i64 = 1_797_514_800_000;
    def.created_by.at = t0 - 3_600_000;
    def.next_run = t0;
    let log = inner.data.join("log");
    cron::save(&log, &def).unwrap();

    inner.cron_tick(t0);
    let first = cron::load(&log, &def.id).unwrap().last().unwrap().clone();
    assert_eq!(first.status, RunStatus::Started);
    {
        let job = inner.jobs.get_mut(&first.job_id).unwrap();
        job.life = Life::Inflight;
        job.accepted_ms = t0 as u64;
    }

    // 租约内到点：上一轮仍视为在跑，本轮照旧 skip（复现断裂形态）。
    inner.cron_tick(t0 + 60_000);
    let saved = cron::load(&log, &def.id).unwrap();
    assert_eq!(saved.last().unwrap().status, RunStatus::Skipped);
    assert!(saved.last().unwrap().reason.contains("上次运行未结束"));

    // 超租约仍无心跳/执行痕迹：僵尸轮按 Failed 收口，job 移除，
    // 同一次 tick 到点的轮次恢复派发，不再被 skip。
    inner.cron_tick(t0 + 240_000);
    let saved = cron::load(&log, &def.id).unwrap();
    let reaped = saved.runs.iter().find(|r| r.run_id == first.run_id).unwrap();
    assert_eq!(reaped.status, RunStatus::Failed);
    assert!(reaped.reason.starts_with(cron::CRON_ZOMBIE_REAPED));
    assert!(reaped.ended_at > 0);
    assert!(!inner.jobs.contains_key(&first.job_id));
    let last = saved.last().unwrap();
    assert_eq!(last.status, RunStatus::Started);
    assert_ne!(last.run_id, first.run_id);
    assert_eq!(saved.fail_streak, 1);
    assert!(saved.enabled);
    std::fs::remove_dir_all(&inner.data).unwrap();
}

/// 活轮保护：仍在跑（心跳续租）的长轮次超租约也不判僵尸，overlap skip 语义不变。
#[test]
fn cron_live_round_with_heartbeat_is_not_reaped() {
    use crate::integrations::cron::{self, RunStatus};

    let mut inner = scratch_inner("cron-live-heartbeat");
    let mut def = cron_for_test(&mut inner, "live");
    def.schedule.expr = "@every 1m".into();
    // 只验证心跳续租不被误判僵尸；预算放得足够宽，不走预算收口。
    def.time_budget_minutes = 30;
    def.on_fail.pause_after = 3;
    let t0: i64 = 1_797_514_800_000;
    def.created_by.at = t0 - 3_600_000;
    def.next_run = t0;
    let log = inner.data.join("log");
    cron::save(&log, &def).unwrap();

    inner.cron_tick(t0);
    let first = cron::load(&log, &def.id).unwrap().last().unwrap().clone();
    assert_eq!(first.status, RunStatus::Started);
    let now = t0 + 240_000;
    {
        let job = inner.jobs.get_mut(&first.job_id).unwrap();
        job.life = Life::Inflight;
        job.accepted_ms = t0 as u64;
        job.heartbeat_ms = (now - 10_000) as u64;
    }

    inner.cron_tick(now);
    let saved = cron::load(&log, &def.id).unwrap();
    let still = saved.runs.iter().find(|r| r.run_id == first.run_id).unwrap();
    assert_eq!(still.status, RunStatus::Started);
    assert!(inner.jobs.contains_key(&first.job_id));
    assert_eq!(saved.last().unwrap().status, RunStatus::Skipped);
    assert_eq!(saved.fail_streak, 0);
    std::fs::remove_dir_all(&inner.data).unwrap();
}

/// 本地执行心跳：执行期间按节拍发 job_heartbeat，执行结束后停止。
#[tokio::test]
async fn local_job_heartbeat_beats_until_work_finishes() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
    let work = async move {
        let _ = done_rx.await;
    };
    let handle = tokio::spawn(super::super::jobs::with_local_heartbeat(
        "job-hb".into(),
        tx,
        work,
        std::time::Duration::from_millis(20),
    ));
    let event = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
        .await
        .expect("应及时收到心跳")
        .unwrap();
    match event {
        LocalJobEvent::TaskEvent { job_id, action, .. } => {
            assert_eq!(job_id, "job-hb");
            assert_eq!(action, "job_heartbeat");
        }
        _ => panic!("期望心跳 TaskEvent"),
    }
    done_tx.send(()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), handle)
        .await
        .expect("执行结束后心跳任务应退出")
        .unwrap();
    while rx.try_recv().is_ok() {}
    tokio::time::sleep(std::time::Duration::from_millis(60)).await;
    // 心跳任务退出后 sender 已 drop：不会再有新心跳（Empty 或 Disconnected）。
    assert!(rx.try_recv().is_err());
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
            dispatch: test_dispatch(),
            origin: Default::default(),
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
    assert_eq!(record.steps[0].title, "回读样本");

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

/// 断链端到端：执行器声明无新改动＋TODO 未全勾 → 直接结案（无模型也能收口），
/// 不再有独立收尾裁判与补差续派回环，不静默停 doing。
#[test]
fn no_change_declaration_closes_directly_without_judge() {
    use crate::ledger::task::{self, TaskStatus};
    let mut inner = scratch_inner("no-change-chain");
    let created = create(&mut inner, "补完缺口", None);
    let id = created["task_id"].as_str().unwrap().to_string();
    let mut rec = task::load(&inner.data, &id).unwrap();
    rec.steps = vec![
        rumi_core::protocol::TaskStep {
            n: 1,
            title: "补死锁测试".into(),
            status: rumi_core::protocol::StepStatus::Pending,
            ..Default::default()
        },
        rumi_core::protocol::TaskStep {
            n: 2,
            title: "核对基线".into(),
            status: rumi_core::protocol::StepStatus::Pending,
            ..Default::default()
        },
    ];
    task::save(&inner.data, &rec).unwrap();
    let job = inner.jobs.get_mut(&id).unwrap();
    job.host = "rumi".into();
    job.life = Life::Inflight;
    let receipt = "核对完成，本轮无新改动。\nRUMI_SELFCHECK {\"tests_passed\":684,\"baseline_passed\":683,\"diff_note\":\"+1\",\"artifacts\":[\"src/hub/jobs.rs\"],\"commit\":\"abc1234\",\"command\":\"cargo test\",\"no_change\":{\"reason\":\"测试已存在\",\"evidence\":\"relay_record_tests.rs:2440\"}}";
    inner.finish_inflight("rumi", &id, Phase::Done, receipt.into());
    // 结构化声明无事可做即直接结案：不依赖模型配置，不续派。
    let rec = task::load(&inner.data, &id).unwrap();
    assert_eq!(rec.status, TaskStatus::Done);
    assert!(rec.result.contains("收尾：已完成。"));
    assert!(inner.jobs.is_empty(), "终态 job 已收口，无补差续派");
    let log =
        std::fs::read_to_string(inner.data.join("log/task").join(format!("{id}.log"))).unwrap();
    assert!(log.contains("finalize:done"), "{log}");
    std::fs::remove_dir_all(&inner.data).unwrap();
}

/// TODO 全勾完 → 执行 done 即直接结案，不再发起独立收尾推理（无模型配置也收口）。
#[test]
fn all_todos_checked_closes_without_judge_round() {
    use crate::ledger::task::{self, TaskStatus};
    let mut inner = scratch_inner("direct-close");
    let created = create(&mut inner, "补完缺口", None);
    let id = created["task_id"].as_str().unwrap().to_string();
    let mut rec = task::load(&inner.data, &id).unwrap();
    rec.steps = vec![rumi_core::protocol::TaskStep {
        n: 1,
        title: "补死锁测试".into(),
        status: rumi_core::protocol::StepStatus::Done,
        ..Default::default()
    }];
    task::save(&inner.data, &rec).unwrap();
    let job = inner.jobs.get_mut(&id).unwrap();
    job.host = "rumi".into();
    job.life = Life::Inflight;
    inner.finish_inflight("rumi", &id, Phase::Done, "补死锁测试已完成。".into());
    let rec = task::load(&inner.data, &id).unwrap();
    assert_eq!(rec.status, TaskStatus::Done, "TODO 全勾即直接结案");
    assert!(rec.owner_decision.is_none());
    assert!(inner.jobs.is_empty(), "不续派执行器");
    let log =
        std::fs::read_to_string(inner.data.join("log/task").join(format!("{id}.log"))).unwrap();
    assert!(log.contains("finalize:done"), "{log}");
    std::fs::remove_dir_all(&inner.data).unwrap();
}

/// 差距拆卡：独立差距走既有建卡路径另建新卡，主卡按已达成部分直接收尾，
/// 不把差距回炉重派。拆出去的卡自己保留 Todo 状态，互不阻塞。
#[test]
fn independent_gap_splits_into_new_card_while_main_card_settles() {
    use crate::ledger::task::{self, TaskStatus};
    let mut inner = scratch_inner("split-gap");
    let main = create(&mut inner, "主卡：完成主体改造", None);
    let main_id = main["task_id"].as_str().unwrap().to_string();
    let follower = create(&mut inner, "独立跟进：补齐导出说明文档", None);
    let follower_id = follower["task_id"].as_str().unwrap().to_string();
    assert_ne!(main_id, follower_id, "独立差距另建新卡，不并进主卡");

    let mut rec = task::load(&inner.data, &main_id).unwrap();
    rec.steps = vec![rumi_core::protocol::TaskStep {
        n: 1,
        title: "主体改造".into(),
        status: rumi_core::protocol::StepStatus::Done,
        ..Default::default()
    }];
    task::save(&inner.data, &rec).unwrap();
    let job = inner.jobs.get_mut(&main_id).unwrap();
    job.host = "rumi".into();
    job.life = Life::Inflight;
    inner.finish_inflight("rumi", &main_id, Phase::Done, "主体改造已完成。".into());

    let main_rec = task::load(&inner.data, &main_id).unwrap();
    assert_eq!(main_rec.status, TaskStatus::Done, "主卡按已达成的部分收尾");
    assert!(main_rec.owner_decision.is_none());
    assert!(!main_rec.steps.iter().any(|step| step.title.contains("导出说明")));
    let follower_rec = task::load(&inner.data, &follower_id).unwrap();
    assert_eq!(follower_rec.status, TaskStatus::Todo, "拆出的卡独立排队");
    assert!(follower_rec.goal.contains("补齐导出说明文档"));
    assert!(
        inner.jobs.values().all(|job| card_owner(&inner.data, job).as_deref() != Some(main_id.as_str())),
        "主卡结案后不再续派执行器"
    );
    std::fs::remove_dir_all(&inner.data).unwrap();
}

fn worktree_fixture(
    inner: &mut Inner,
    tag: &str,
) -> (std::path::PathBuf, std::path::PathBuf, String) {
    use crate::ledger::task;
    use rumi_core::protocol::{StepStatus, TaskStep};

    let repo = inner.data.join(format!("repo-{tag}"));
    std::fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .arg("--no-pager")
            .current_dir(&repo)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?} 失败：{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    };
    git(&["init", "-b", "main"]);
    git(&[
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.invalid",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "--allow-empty",
        "-m",
        "fixture",
    ]);
    let created = create(inner, "自动回收 worktree", None);
    let id = created["task_id"].as_str().unwrap().to_string();
    let mut rec = task::load(&inner.data, &id).unwrap();
    rec.steps = vec![TaskStep {
        n: 1,
        title: "完成".into(),
        status: StepStatus::Done,
        ..Default::default()
    }];
    task::save(&inner.data, &rec).unwrap();
    let tree = crate::repo_policy::prepare_local_task_worktree(&repo, &id, &inner.data).unwrap();
    inner.worktree_repo = Some(repo.clone());
    (repo, tree, id)
}

fn branch_exists(repo: &std::path::Path, branch: &str) -> bool {
    !std::process::Command::new("git")
        .args(["branch", "--list", branch])
        .current_dir(repo)
        .output()
        .unwrap()
        .stdout
        .is_empty()
}

fn git_in(repo: &std::path::Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .arg("--no-pager")
        .current_dir(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?} 失败：{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// 在任务 worktree 内给任务分支加一个提交（工作区保持干净）。
fn commit_on_task_branch(tree: &std::path::Path, message: &str) {
    git_in(
        tree,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--allow-empty",
            "-m",
            message,
        ],
    );
}

#[test]
fn done_reclaims_clean_task_worktree_and_branch() {
    use crate::ledger::task::{self, TaskStatus};

    let mut inner = scratch_inner("done-reclaim-clean");
    let (repo, tree, id) = worktree_fixture(&mut inner, "clean");
    let branch = format!("task/{id}");
    assert!(tree.exists());
    assert!(branch_exists(&repo, &branch));
    let job = inner.jobs.get_mut(&id).unwrap();
    job.host = "rumi".into();
    job.life = Life::Inflight;
    inner.finish_inflight("rumi", &id, Phase::Done, "已完成。".into());
    assert_eq!(
        task::load(&inner.data, &id).unwrap().status,
        TaskStatus::Done
    );
    assert!(!tree.exists(), "干净 worktree 应在 done 收尾时删除");
    assert!(!branch_exists(&repo, &branch), "本地任务分支应一并删除");
    assert!(
        !repo
            .join(".git/rumi-worktrees")
            .join(format!("{id}.json"))
            .exists(),
        "worktree 登记应随回收移除"
    );
    let logged =
        std::fs::read_to_string(inner.data.join("log/service/error.log")).unwrap_or_default();
    assert!(!logged.contains("worktree 自动回收失败"), "{logged}");
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn done_reclaims_branch_confirmed_merged_into_main() {
    use crate::ledger::task::{self, TaskStatus};

    let mut inner = scratch_inner("done-reclaim-merged");
    let (repo, tree, id) = worktree_fixture(&mut inner, "merged");
    let branch = format!("task/{id}");
    // 任务分支多一个提交，且已被本机 main 包含。
    commit_on_task_branch(&tree, "已合入改动");
    git_in(&repo, &["merge", "--ff-only", &branch]);
    let job = inner.jobs.get_mut(&id).unwrap();
    job.host = "rumi".into();
    job.life = Life::Inflight;
    inner.finish_inflight("rumi", &id, Phase::Done, "已完成。".into());
    assert_eq!(
        task::load(&inner.data, &id).unwrap().status,
        TaskStatus::Done
    );
    assert!(!tree.exists(), "已合入 main 的干净 worktree 可回收");
    assert!(!branch_exists(&repo, &branch), "已合入 main 的本地任务分支可删");
    assert!(
        !repo
            .join(".git/rumi-worktrees")
            .join(format!("{id}.json"))
            .exists(),
        "worktree 登记应随回收移除"
    );
    let logged =
        std::fs::read_to_string(inner.data.join("log/service/error.log")).unwrap_or_default();
    assert!(!logged.contains("worktree 自动回收保留"), "{logged}");
    assert!(!logged.contains("worktree 自动回收失败"), "{logged}");
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn done_keeps_clean_unmerged_branch_and_reports_reason() {
    use crate::ledger::task::{self, TaskStatus};

    let mut inner = scratch_inner("done-reclaim-unmerged-clean");
    let (repo, tree, id) = worktree_fixture(&mut inner, "unmerged-clean");
    let branch = format!("task/{id}");
    // 工作区干净，但任务分支有未合入本机 main 的提交。
    commit_on_task_branch(&tree, "未合入改动");
    let job = inner.jobs.get_mut(&id).unwrap();
    job.host = "rumi".into();
    job.life = Life::Inflight;
    inner.finish_inflight("rumi", &id, Phase::Done, "已完成。".into());
    assert_eq!(
        task::load(&inner.data, &id).unwrap().status,
        TaskStatus::Done
    );
    assert!(tree.exists(), "未合入 main 的干净 worktree 必须保留");
    assert!(
        branch_exists(&repo, &branch),
        "未合入 main 的本地任务分支必须保留，不得强删"
    );
    assert!(
        repo.join(".git/rumi-worktrees")
            .join(format!("{id}.json"))
            .exists(),
        "保留时登记不得删除"
    );
    let logged =
        std::fs::read_to_string(inner.data.join("log/service/error.log")).unwrap_or_default();
    let lines: Vec<_> = logged
        .lines()
        .filter(|line| line.contains("worktree 自动回收保留"))
        .collect();
    assert_eq!(lines.len(), 1, "{logged}");
    assert!(lines[0].contains(&id), "{logged}");
    assert!(lines[0].contains("未确认合入本机 main"), "{logged}");
    assert!(!logged.contains("worktree 自动回收失败"), "{logged}");
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn done_keeps_dirty_task_worktree_and_still_closes_card() {
    use crate::ledger::task::{self, TaskStatus};

    let mut inner = scratch_inner("done-reclaim-dirty");
    let (repo, tree, id) = worktree_fixture(&mut inner, "dirty");
    let branch = format!("task/{id}");
    std::fs::write(tree.join("dirty.txt"), "未提交改动").unwrap();
    let job = inner.jobs.get_mut(&id).unwrap();
    job.host = "rumi".into();
    job.life = Life::Inflight;
    inner.finish_inflight("rumi", &id, Phase::Done, "已完成。".into());
    assert_eq!(
        task::load(&inner.data, &id).unwrap().status,
        TaskStatus::Done
    );
    assert!(tree.exists(), "有未提交改动时 worktree 必须保留");
    assert!(branch_exists(&repo, &branch), "保留 worktree 时分支不删");
    let logged =
        std::fs::read_to_string(inner.data.join("log/service/error.log")).unwrap_or_default();
    let lines: Vec<_> = logged
        .lines()
        .filter(|line| line.contains("worktree 自动回收保留"))
        .collect();
    assert_eq!(lines.len(), 1, "{logged}");
    assert!(lines[0].contains(&id), "{logged}");
    assert!(!logged.contains("worktree 自动回收失败"), "{logged}");
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn reclaim_failure_does_not_block_done_persistence() {
    use crate::ledger::task::{self, TaskStatus};

    let mut inner = scratch_inner("done-reclaim-failure");
    let (_repo, tree, id) = worktree_fixture(&mut inner, "failure");
    let branch = format!("task/{id}");
    // 目录已不在，回收自身必然失败；收尾仍须正常落成 done。
    std::fs::remove_dir_all(&tree).unwrap();
    let job = inner.jobs.get_mut(&id).unwrap();
    job.host = "rumi".into();
    job.life = Life::Inflight;
    inner.finish_inflight("rumi", &id, Phase::Done, "已完成。".into());
    assert_eq!(
        task::load(&inner.data, &id).unwrap().status,
        TaskStatus::Done
    );
    let logged =
        std::fs::read_to_string(inner.data.join("log/service/error.log")).unwrap_or_default();
    assert!(logged.contains("worktree 自动回收失败"), "{logged}");
    assert!(logged.contains(&id), "{logged}");
    assert!(branch_exists(&_repo, &branch));
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn restart_keeps_interrupted_dispatch_doing_without_replaying_it() {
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
        TaskStatus::Doing
    );

    inner.jobs = super::super::scheduler::load_queue(&inner.data).unwrap();
    assert!(inner.reconcile_running_task_liveness(None, now_ms()));
    let lost = task::load(&inner.data, id).unwrap();
    // Hub 重启后无活进程的 doing 卡接上自动重排，回到 todo 排队续跑。
    assert_eq!(lost.status, TaskStatus::Todo);
    assert!(lost.result.contains("已自动回到排队"), "{}", lost.result);
    assert_eq!(inner.jobs.len(), 1);
    // 再次对账不重复记失联也不重复重排。
    assert!(!inner.reconcile_running_task_liveness(None, now_ms()));
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[tokio::test]
async fn restart_keeps_delivered_evidence_and_discards_stale_queue_entry() {
    use crate::ledger::task::{self, TaskStatus};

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
        "样本第一行原文".into());
    let mut delivered = task::load(&inner.data, id).unwrap();
    delivered.dispatch_spec.as_mut().unwrap().executor = Some("retired-v1".into());
    task::save(&inner.data, &delivered).unwrap();
    let receipt = delivered.receipt_ref().unwrap();
    // 执行 done 即直接结案；回执已落盘可回读。
    assert_eq!(delivered.status, TaskStatus::Done);
    assert_eq!(delivered.current_delivery_result(), "样本第一行原文");

    std::fs::write(&queue_path, stale_queue).unwrap();
    inner.jobs = super::super::scheduler::load_queue(&inner.data).unwrap();
    assert!(inner.jobs.is_empty());
    assert_eq!(std::fs::read_to_string(&queue_path).unwrap(), "[]");
    // 已落盘的交付不重派：重启后回执仍可回读。
    let after = task::load(&inner.data, id).unwrap();
    assert_eq!(after.receipt_ref(), Some(receipt));
    assert_eq!(after.current_delivery_result(), "样本第一行原文");
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn restart_stops_only_tasks_with_a_retired_adapter() {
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
    assert_eq!(card.status, TaskStatus::Todo);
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
    record.status = TaskStatus::Todo;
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

    std::fs::remove_dir_all(&hub.data).unwrap();
}

#[test]
fn tool_continue_reuses_the_tui_followup_path_without_new_cards() {
    use crate::agent::tools::task::TaskToolRequest;
    use crate::ledger::task::{self, TaskStatus};

    let mut hub = scratch_inner("tool-continue");
    let created = create(&mut hub, "追加要求样本", None);
    let id = created["task_id"].as_str().unwrap().to_owned();
    let cards_before = task::list(&hub.data).len();

    // 未在跑：先 merge_requirement 再重启，不新建卡。
    hub.jobs.clear();
    let mut record = task::load(&hub.data, &id).unwrap();
    record.status = TaskStatus::Todo;
    task::save(&hub.data, &record).unwrap();
    let receipt = hub
        .task_tool_local(TaskToolRequest::Continue {
            task_id: id.clone(),
            text: "补充：只看最近一周".into(),
            from: "smc".into(),
        })
        .unwrap();
    assert_eq!(receipt["task_id"], json!(id));
    assert_eq!(receipt["phase"], json!("continue"));
    assert!(receipt["note"].as_str().unwrap().contains("未新建卡"));
    let record = task::load(&hub.data, &id).unwrap();
    assert!(record
        .requirement_updates
        .iter()
        .any(|update| update.text == "补充：只看最近一周"));
    let job_id = hub
        .jobs
        .values()
        .find(|job| job.id == id || job.parent == id)
        .expect("未在跑的卡应原地重启")
        .id
        .clone();
    assert_eq!(task::list(&hub.data).len(), cards_before);

    // 在跑：走 Followup 投递，不重启。
    hub.jobs.get_mut(&job_id).unwrap().life = Life::Inflight;
    let receipt = hub
        .task_tool_local(TaskToolRequest::Continue {
            task_id: id.clone(),
            text: "再补一条".into(),
            from: "smc".into(),
        })
        .unwrap();
    assert!(receipt["note"].as_str().unwrap().contains("正在执行"));
    assert_eq!(hub.followups[&job_id].len(), 1);
    assert_eq!(hub.followups[&job_id][0].text, "再补一条");

    // 权限沿用 continue_task：只有原提出人（或主人代理）能追加。
    let error = hub
        .task_tool_local(TaskToolRequest::Continue {
            task_id: id.clone(),
            text: "x".into(),
            from: "someone-else".into(),
        })
        .err()
        .unwrap();
    assert!(error.contains("只能由原任务提出人继续"), "{error}");
    let _ = std::fs::remove_dir_all(&hub.data);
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
            dispatch: test_dispatch(),
            origin: Default::default(),
        })
        .unwrap();
    let id = result["task_id"].as_str().unwrap();
    assert_eq!(task::load(&inner.data, id).unwrap().runner, "worker-alpha");
    assert_eq!(job_host(&inner.jobs[id]), HUB_CHAT_HOST);
    let (host, request) = inner.job_request(id).unwrap().unwrap();
    assert_eq!(host, HUB_CHAT_HOST);
    assert!(matches!(
        request,
        Some(ServerMsg::Job { voice, .. }) if voice == "worker-alpha"
    ));
    let (duty, _) =
        crate::executor::executor_prompt(&inner.data, false, "worker-alpha", "worker-alpha")
            .unwrap();
    assert_eq!(duty, "本地执行职责");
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
    let result = create(&mut inner, "检查固定设备上的样本", None);
    let id = result["task_id"].as_str().unwrap();
    inner
        .continue_task("smc", id, "/reassign smc/host.example/rumi")
        .unwrap();
    let job = inner.jobs.values().next().unwrap();
    // 限定目标统一归一成通配 owner，避免同一台设备因 owner 写法不同分裂成两个 runner 身份。
    assert_eq!(job.runner, "*/host.example/rumi");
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
    let review_id = "legacy-review";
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
    assert_eq!(record.status, TaskStatus::Todo);
    assert_eq!(record.runner, "rumi");
    assert_eq!(record.result, "原执行回执");
    assert_eq!(record.delivery_result, "原执行回执");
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

    inner.finish_inflight(HUB_CHAT_HOST, id, Phase::Error, STOPPED.into());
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

#[tokio::test]
async fn fanout_dispatch_publishes_final_state_and_joins_closed_branches() {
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
                dispatch: test_dispatch(),
                origin: Default::default(),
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
    record.status = task::TaskStatus::Todo;
    task::save(&inner.data, &record).unwrap();
    // 失败收口的 job 行落 error：三态下失败卡回 todo 但不自动重派。
    crate::ledger::persist_meta(
        &inner.data, &failed, "smc", "workerone", "error", "failed-marker", "执行失败",
        now_ms(), "", "managed_task", "room", "",
    );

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
        .any(|t| t.id == blocked && t.status == "todo" && t.result.contains("等待依赖")));

    // 无独立收尾裁判：执行 done 即直接结案，依赖据此放行。
    inner.finish_inflight("workerone", &left, Phase::Done, "left-marker".into());
    assert_eq!(
        task::load(&inner.data, &left).unwrap().status,
        task::TaskStatus::Done
    );
    // 资源席位释放后 exclusive 立即派发。
    assert_eq!(dispatched(&two), [exclusive]);
    assert!(dispatched(&three).is_empty());
    inner.finish_inflight(
        "workertwo",
        &right,
        Phase::Done,
        "right-marker".into());
    inner.scheduling = false;
    inner.schedule();
    assert_eq!(dispatched(&three), [join.clone()]);
    inner.finish_inflight(
        "workerthree",
        &join,
        Phase::Done,
        "join-marker".into());
    inner.scheduling = false;
    inner.schedule();
    assert_eq!(dispatched(&one), [tail]);
    assert!(inner.jobs[&blocked].life == Life::Queued);
    std::fs::remove_dir_all(&inner.data).unwrap();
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
    inner.finish_inflight(HUB_CHAT_HOST, id, Phase::Done, output.into());
    let before = crate::ledger::task::load(&inner.data, id).unwrap();
    assert_eq!(before.delivery_result, output);
    assert_eq!(before.status.as_str(), "done");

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
async fn duplicate_job_cancel_replies_only_once() {
    let mut inner = scratch_inner("dup-job-cancel");
    let created = create(&mut inner, "停止样本", None);
    let jid = created["task_id"].as_str().unwrap().to_string();
    let outbox = Outbox::new();
    inner.clients.insert("smc".into(), outbox.clone());
    for _ in 0..2 {
        inner.on_client(
            "smc",
            ClientMsg::JobCancel {
                id: jid.clone(),
                from: None,
            },
        );
    }
    let frames = std::mem::take(&mut outbox.inner.lock().unwrap().q);
    let expected = format!("job {jid} 已停止");
    let replies = frames
        .iter()
        .filter(|item| {
            serde_json::from_slice::<ServerMsg>(&item.frame[4..])
                .is_ok_and(|msg| matches!(msg, ServerMsg::Sys { text, .. } if text == expected))
        })
        .count();
    assert_eq!(replies, 1, "重复停止请求只回一条已停止");
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[tokio::test]
async fn silent_join_receipt_omits_room_history() {
    let mut inner = scratch_inner("silent-join-no-room");
    inner
        .room
        .push_back(rumi_core::protocol::Hist::Msg {
            id: "m1".into(),
            scope: rumi_core::protocol::Scope::Room,
            from: "smc".into(),
            to: None,
            text: "房间历史".into(),
            ts: 1,
            tag: String::new(),
            task_id: String::new(),
        });
    let outbox = super::super::outbox::Outbox::new();
    let (key, gen) = inner.join_silent(&outbox).unwrap();
    assert_eq!(gen, 0);
    let frame = outbox.inner.lock().unwrap().q.pop_front().unwrap().frame;
    let reply: rumi_core::protocol::ServerMsg = serde_json::from_slice(&frame[4..]).unwrap();
    let rumi_core::protocol::ServerMsg::Ok { name, room, dm, .. } = reply else {
        panic!("静默登录应回 ok");
    };
    assert_eq!(name, key);
    assert!(room.is_empty(), "静默连接不搬运房间历史");
    assert!(dm.is_empty());
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[tokio::test]
async fn silent_create_validates_dispatch_and_persists_the_card() {
    let mut inner = scratch_inner("silent-create-dispatch");
    let outbox = super::super::outbox::Outbox::new();
    inner.clients.insert("silent".into(), outbox.clone());
    inner.silent.insert("silent".into());
    let create = |dispatch| {
        let msg = ClientMsg::TaskCreate {
            text: "生成清单".into(),
            runner: "rumi".into(),
            to: None,
            priority: 0,
            resources: vec![],
            depends_on: vec![],
            dispatch,
            session: String::new(),
            anchor_job: String::new(),
        };
        serde_json::from_slice(&serde_json::to_vec(&msg).unwrap()).unwrap()
    };
    // 坐标不明确仍拒绝建卡；dispatch 本身可选，缺坐标不再报错。
    for (spec, field) in [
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
        inner.on_dispatch("silent", create(spec));
        let bad = outbox.inner.lock().unwrap().q.pop_front().unwrap();
        let reply = rumi_core::wire::read_msg::<ServerMsg>(&mut bad.frame.as_ref()).await;
        assert!(matches!(reply, Ok(ServerMsg::Err { message }) if message.contains(field)));
        assert!(inner.jobs.is_empty());
        assert!(crate::ledger::task::matching(&inner.data, |_| true).is_empty());
    }
    inner.on_dispatch("silent", create(test_dispatch()));
    let job = inner.jobs.values().next().unwrap();
    let card = crate::ledger::task::load(&inner.data, &job.id).unwrap();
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
    assert_eq!(created["status"], "todo");
    // 无坐标建卡：Some(None) 也落卡，dispatch_spec 为空。
    inner.on_dispatch("silent", create(None));
    assert_eq!(inner.jobs.len(), 2);
    let cardless = crate::ledger::task::matching(&inner.data, |card| card.dispatch_spec.is_none());
    assert_eq!(cardless.len(), 1);
    let _ = std::fs::remove_dir_all(&inner.data);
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
        .archive_card(&job, "paused", "等待用户确认", true)
        .unwrap();
    let saved = task::load(&inner.data, id).unwrap();
    assert_eq!(saved.status, TaskStatus::Todo);
    assert_eq!(saved.priority, 42);
    assert!(saved.steps.is_empty());
    assert!(saved.result.contains("核对完成的范围"));
    assert_eq!(saved.result, returned.result);
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn todo_card_can_start_from_snapshot_when_history_is_missing() {
    use crate::ledger::task::{self, TaskRecord, TaskSource, TaskStatus};
    use rumi_core::protocol::TaskAction;
    let mut inner = scratch_inner("restart-card-snapshot");
    let id = "todo-card";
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
            status: TaskStatus::Todo,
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

/// 停止清掉派单后重新 start：新 job 重新绑定派单号，记录不留在无派单状态。
#[test]
fn start_after_stop_rebinds_dispatch_to_new_job() {
    use crate::ledger::task::{self, TaskRecord, TaskSource, TaskStatus};
    use rumi_core::protocol::TaskAction;
    let mut inner = scratch_inner("restart-after-stop");
    let id = "stopped-card";
    task::save(
        &inner.data,
        &TaskRecord {
            id: id.into(),
            goal: "继续跑完".into(),
            runner: "rumi".into(),
            scope: "room".into(),
            source: TaskSource {
                from: "smc".into(),
                ..Default::default()
            },
            status: TaskStatus::Todo,
            result: rumi_core::protocol::STOPPED.into(),
            jobs: vec!["old-job".into()],
            ..Default::default()
        },
    )
    .unwrap();
    inner
        .control_task("smc", id, TaskAction::Start, None)
        .unwrap();
    let job = inner.jobs.values().next().unwrap();
    assert!(!job.dispatch_id.is_empty(), "新派单应有自己的派单号");
    let record = task::load(&inner.data, id).unwrap();
    assert_eq!(record.dispatch_id, job.dispatch_id);
    assert!(record.result.is_empty(), "重跑清掉上一轮的已停止");
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[tokio::test]
async fn code_worker_receipts_never_dispatch_another_execution_job() {
    for (phase, output) in [
        (Phase::Done, "序列号是 SN-42"),
        (Phase::Done, "@verify-worker 序列号是 SN-43"),
        (Phase::Done, "序列号待核对"),
        (Phase::Error, "扫码器离线"),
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
                dispatch: test_dispatch(),
                origin: Default::default(),
            })
            .unwrap();
        let id = created["task_id"].as_str().unwrap();
        let job = inner.jobs.get_mut(id).unwrap();
        job.host = "workerone".into();
        job.life = Life::Inflight;
        inner.remember_job(id, "inflight", "");
        inner.finish_inflight("workerone", id, phase, output.into());

        let card = crate::ledger::task::load(&inner.data, id).unwrap();
        assert_eq!(card.jobs, [id]);
        // 执行回执不再另挂复核/验证 job：收口后 hub 里没有别的执行项。
        assert!(inner.jobs.is_empty());
        if phase == Phase::Done {
            // 执行 done 即直接结案；回执原样落盘。
            assert_eq!(card.status.as_str(), "done");
            assert_eq!(card.delivery_job, id);
            assert_eq!(card.delivery_result, output);
        } else {
            assert_eq!(card.status.as_str(), "todo");
        }
        assert!(
            inner.room.iter().any(|entry| matches!(entry,
                Hist::Prog { job_id, runner, phase: reported, text, .. }
                    if job_id == id && runner == RUMI && text.contains(output)
                        && *reported == phase
            )),
            "missing report for {id}: {output}"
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
        inner.finish_inflight(HUB_CHAT_HOST, &id, Phase::Done, answer.into());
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
        assert!(text.starts_with(answer), "{text}");
        assert!(!text.contains("〔核实〕"), "{text}");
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
        assert_eq!(turns.iter().filter(|turn| turn.text == *answer).count(), 1);
        assert!(lines.iter().any(|line| line.text == *answer));
        assert!(turns.iter().all(|turn| !turn.text.contains("〔核实〕")));
        assert!(lines.iter().all(|line| !line.text.contains("〔核实〕")));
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
    assert_eq!(text, "已派给执行器，任务已开始执行。");
}

#[test]
fn chat_task_claim_publishes_only_current_receipts() {
    let mut inner = scratch_inner("chat-task-claim");
    let created = create(&mut inner, "核对常量原文并汇报结论", None);
    let card_id = created["task_id"].as_str().unwrap();
    let wrong_id = rumi_core::protocol::nid();
    let dispatch = format!("本轮我已建卡 `{card_id}`，已派给 workerone。");
    let mismatch = format!("已建卡 `{wrong_id}`。");
    let confirmed = format!("已建卡 `{card_id}`。");
    let create_target = format!("create {card_id}");
    let show_target = format!("show {card_id}");
    for (answer, event, expected) in [
        ("卡已建已派。", None, None::<&str>),
        ("不用重复派——**实施已经在跑了**。", None, None),
        (
            "状态：running，执行器已经接单。",
            Some((show_target.as_str(), "完成")),
            None,
        ),
        (
            &confirmed,
            Some((create_target.as_str(), "失败")),
            None,
        ),
        (&confirmed, Some(("create", "完成")), None),
        (
            &mismatch,
            Some((&create_target, "完成")),
            None,
        ),
        (
            &dispatch,
            Some((&create_target, "完成")),
            None,
        ),
        (
            &confirmed,
            Some((&create_target, "完成")),
            None,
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
        inner.finish_inflight(HUB_CHAT_HOST, &id, Phase::Done, answer.into());
        let Some(Hist::Prog { phase, text, .. }) = inner.room.back() else {
            panic!("missing chat result");
        };
        assert_eq!(*phase, Phase::Done);
        let report = expected.unwrap_or(answer);
        assert!(text.starts_with(report), "{text}");
        assert!(!text.contains("〔核实〕"), "{text}");
        let lines = inner.transcript(Scope::Room, "smc", RUMI);
        assert!(lines.iter().any(|line| line.text.starts_with(report)));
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
    let cards = [first, last];
    let handoff = session_handoff_reply();
    let extra_prose = format!("笔记已改完，另外把 {last} 转后台继续跑。");
    let fallback = session_handoff_reply();
    for (answer, expected) in [
        (handoff.clone(), handoff),
        (extra_prose.clone(), extra_prose),
        (String::new(), fallback),
    ] {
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
        inner.finish_inflight(HUB_CHAT_HOST, &id, Phase::Done, answer);
        let Some(Hist::Prog { phase, text, .. }) = inner.room.back() else {
            panic!("missing chat result");
        };
        assert_eq!(*phase, Phase::Done);
        assert!(text.starts_with(&expected), "{text}");
        assert!(!text.contains("〔核实〕"), "{text}");
    }
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[tokio::test]
async fn chat_completion_attaches_unverified_receipt_status_without_tools() {
    let mut inner = scratch_inner("chat-completion-unverified");
    let id = inner
        .assign(
            RUMI,
            Scope::Room,
            "smc",
            None,
            "随便记一下".into(),
            AskFlags {
                chat: true,
                ..AskFlags::task(None)
            },
        )
        .unwrap();
    let job = inner.jobs.get_mut(&id).unwrap();
    job.host = HUB_CHAT_HOST.into();
    job.life = Life::Inflight;
    inner.finish_inflight(HUB_CHAT_HOST, &id, Phase::Done, "已写入笔记。".into());
    let Some(Hist::Prog { phase, text, .. }) = inner.room.back() else {
        panic!("missing chat result");
    };
    assert_eq!(*phase, Phase::Done);
    assert_eq!(text.as_str(), "已写入笔记。");
    assert!(!text.contains("〔核实〕"), "{text}");
    let _ = std::fs::remove_dir_all(&inner.data);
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
        TaskStatus::Doing
    );

    assert!(inner.reconcile_running_task_liveness(None, now_ms() + 200_000));
    let requeued = task::load(&inner.data, id).unwrap();
    assert_eq!(requeued.status, TaskStatus::Todo);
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
        TaskStatus::Todo
    );
    let _ = std::fs::remove_dir_all(&inner.data);
}

/// 场景矩阵·断线回排：已回排队 2 次的卡再失联就留在 doing，不再自动烧第三轮。
#[test]
fn lost_card_stays_doing_after_two_requeues() {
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
    assert_eq!(stayed.status, TaskStatus::Todo);
    assert!(stayed.owner_decision.is_some(), "自愈失败应转入待拍板异常态");
    assert!(stayed.result.contains("未自动排队"), "{}", stayed.result);
    assert!(inner.jobs.is_empty(), "到上限后不该再派新 job");
    assert!(
        inner.room.iter().any(|entry| matches!(
            entry,
            Hist::Prog { phase: Phase::Error, tag, task_id, text, .. }
                if tag == rumi_core::protocol::TAG_RESULT
                    && task_id == id
                    && text.contains("后台任务异常")
        )),
        "自愈失败应主动发一行结果通知冒泡：{:?}",
        inner.room
    );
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
    card.status = TaskStatus::Todo;
    card.pause_req = true;
    card.result = "手动暂停：等我回来".into();
    task::save(&inner.data, &card).unwrap();

    assert!(inner.reconcile_running_task_liveness(None, now_ms() + 200_000));
    let after = task::load(&inner.data, id).unwrap();
    assert_eq!(after.status, TaskStatus::Todo);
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
    // 卡上已有可核对结论（非失联说明）：失联不重跑。
    card.result = "已有结论：常量原文一致".into();
    task::save(&inner.data, &card).unwrap();

    assert!(inner.reconcile_running_task_liveness(None, now_ms() + 200_000));
    let after = task::load(&inner.data, id).unwrap();
    assert_eq!(after.status, TaskStatus::Doing);
    assert!(after.result.contains("卡上已有结论"), "{}", after.result);
    assert!(inner.jobs.is_empty(), "有结论的卡不该自动重跑");
    let _ = std::fs::remove_dir_all(&inner.data);
}

/// 场景矩阵·依赖阻塞：前置未 done 时排队 job 不派发、卡投影写明等待哪张卡；重启重载
/// 队列后闸门仍在；显式清空依赖后卡与 job 同步放行并立即派发。
#[tokio::test]
async fn unfinished_dependency_blocks_dispatch_until_update_clears_it() {
    use crate::agent::tools::task::TaskToolRequest;
    use crate::ledger::task::{self, TaskStatus};

    let mut inner = scratch_inner("dep-block-dispatch");
    let outbox = super::super::outbox::Outbox::new();
    inner.clients.insert("workerone".into(), outbox.clone());
    inner.agents.insert("workerone".into());
    let parent = create(&mut inner, "前置未完成样本", None);
    let parent = parent["task_id"].as_str().unwrap();
    inner.jobs.remove(parent);
    let mut record = task::load(&inner.data, parent).unwrap();
    record.status = TaskStatus::Todo;
    task::save(&inner.data, &record).unwrap();
    let child = inner
        .task_tool_local(TaskToolRequest::Create {
            text: "依赖未结案不得开跑".into(),
            runner: "workerone".into(),
            to: None,
            priority: 0,
            resources: Vec::new(),
            depends_on: vec![parent.into()],
            from: "smc".into(),
            dispatch: test_dispatch(),
            origin: Default::default(),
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
    // 排队细节沉入后台：状态行只说在做；依赖阻塞仍留在账本结论里。
    assert!(
        inner.jobs[child].status.contains("正在处理"),
        "{}",
        inner.jobs[child].status
    );
    let shown = task::projected(&inner.data, child).unwrap();
    assert_eq!(shown.status, TaskStatus::Todo);
    assert!(shown.result.contains("等待依赖"), "{}", shown.result);
    assert!(!dispatched(&outbox));

    inner.jobs = super::super::scheduler::load_queue(&inner.data).unwrap();
    inner.schedule();
    assert!(inner.jobs[child].life == Life::Queued);
    assert!(!dispatched(&outbox), "重启后依赖闸门不能失效");

    inner
        .update_task("smc", child, None, None, Some(Vec::new()))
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
    assert_eq!(out["status"], "todo");
    assert!(out.get("job_id").is_none());
    assert!(
        card.original_request.contains("只查这一处留白"),
        "卡面应存住目标：{}",
        card.original_request
    );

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
                    task::TaskStatus::Todo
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
                dispatch: test_dispatch(),
                origin: Default::default(),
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
        ("parent-wait", task::TaskStatus::Todo),
        ("parent-fail", task::TaskStatus::Todo),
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
                dispatch: test_dispatch(),
                origin: Default::default(),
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
                    dispatch: Some(spec),
                    origin: Default::default(),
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
            Default::default(),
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
            executors: Vec::new(),
            mcp_servers: Vec::new(),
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

/// 路径 3（hub 段）：list_sessions 只读往返链，rows=4000、rounds=20。
/// 环境门控（RUMI_PERF_SHORTEST_PATH=1）；LLM 语义路由与 MCP 服务用进程内 mock
/// 即时应答，量的是 Hub 侧开销（提及路由 + 工具清单 + MCP 往返 + 房间落账），
/// 不含真实 LLM 推理与外网时延。
#[tokio::test]
async fn list_sessions_round_trip_at_scale() {
    if !crate::ledger::task::perf_bench::perf_enabled() {
        return;
    }
    let mut hub = scratch_inner("perf-list-sessions");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    hub.local_job_tx = tx;
    let sender = Outbox::new();
    hub.clients.insert("smc".into(), sender.clone());
    let rows = crate::ledger::task::perf_bench::fixture_rows();
    crate::ledger::task::perf_bench::seed(&hub.data, rows);

    let dir = hub.data.join("executors/reviewer");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("executor.json"), r#"{"id":"reviewer","local":true}"#).unwrap();
    std::fs::write(dir.join("duty.md"), "维护评审会话，按页查询。").unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let key = hub.data.join("test.key");
    std::fs::write(&key, "mock-key").unwrap();
    std::fs::write(
        hub.data.join("llm.json"),
        json!({"url":format!("{base}/v1/chat/completions"),"key_file":key,"enable_rig_loop":false})
            .to_string(),
    )
    .unwrap();
    std::fs::write(hub.data.join("rumi.key"), r#"{"llm":"hub-scoped-key"}"#).unwrap();
    std::fs::write(
        hub.data.join("rumi.config.json"),
        r#"{"permissions":{"allow":["mcp/reviewer/list_sessions"]}}"#,
    )
    .unwrap();
    std::fs::write(
        hub.data.join("mcp.json"),
        json!({"mcpServers":{"reviewer":{"url":format!("{base}/mcp/reviewer")}}}).to_string(),
    )
    .unwrap();
    let app = axum::Router::new()
        .route(
            "/v1/chat/completions",
            axum::routing::post(|| async {
                axum::Json(json!({
                    "id":"test","object":"chat.completion","created":1,"model":"session-model",
                    "choices":[{"index":0,"finish_reason":"stop",
                        "message":{"role":"assistant","content":
                            r#"{"kind":"read","tool":"list_sessions","arguments":{"page":1}}"#}}]
                }))
            }),
        )
        .route(
            "/mcp/:server",
            axum::routing::post(|axum::Json(body): axum::Json<Value>| async move {
                use axum::response::IntoResponse;
                let result = match body["method"].as_str().unwrap_or_default() {
                    "initialize" => json!({
                        "protocolVersion":body["params"]["protocolVersion"],
                        "capabilities":{"tools":{}}, "serverInfo":{"name":"fixture","version":"1"}
                    }),
                    "notifications/initialized" => {
                        return axum::http::StatusCode::ACCEPTED.into_response()
                    }
                    "tools/list" => json!({"tools":[
                        {"name":"list_sessions","description":"按页查询评审会话",
                         "annotations":{"readOnlyHint":true,"destructiveHint":false},
                         "inputSchema":{"type":"object","properties":{"page":{"type":"integer"}}}}
                    ]}),
                    "tools/call" => json!({
                        "content":[{"type":"text","text":"第 1 页：评审会话甲"}],"isError":false
                    }),
                    _ => panic!("unexpected MCP method"),
                };
                axum::Json(json!({"jsonrpc":"2.0","id":body["id"],"result":result})).into_response()
            }),
        );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let rounds = 20usize;
    let mut total = std::time::Duration::ZERO;
    let mut first = std::time::Duration::ZERO;
    for round in 0..rounds {
        let id = format!("chat-v1-test-epoch-perf-{round}");
        let start = std::time::Instant::now();
        hub.on_client("smc", room_ask(&id, "@reviewer list1"));
        loop {
            let event = tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
                .await
                .expect("room mention event within 10s")
                .unwrap();
            hub.on_local_job_event(event);
            if matches!(hub.room.back(),
                Some(Hist::Prog { job_id, phase: Phase::Done, text, .. })
                if job_id == &id && text.contains("第 1 页：评审会话甲"))
            {
                break;
            }
        }
        let elapsed = start.elapsed();
        if round == 0 {
            first = elapsed;
        }
        total += elapsed;
    }
    println!(
        "[perf] list_sessions rows={rows} rounds={rounds}: hub_round_trip_total={}ms \
         first_round={}ms (in-process mock LLM + mock MCP; no real LLM/network latency)",
        total.as_millis(),
        first.as_millis()
    );
    server.abort();
    let _ = std::fs::remove_dir_all(&hub.data);
}

/// TaskLink 路由到 Hub 自己的账本：笔记关联跨机时也能落到卡上，
/// 不再写本进程本地盘落空成「关联笔记未写入：没有任务」。
#[test]
fn task_link_writes_note_link_to_hub_ledger() {
    let mut hub = scratch_inner("task-link");
    crate::ledger::task::save(
        &hub.data,
        &crate::ledger::task::TaskRecord {
            id: "link-card".into(),
            ..Default::default()
        },
    )
    .unwrap();
    let handled = hub.handle_workspace_request(
        "tester",
        Some("tester"),
        ClientMsg::TaskLink {
            id: "link-card".into(),
            kind: "note".into(),
            reference: "demo-note".into(),
            open: None,
            label: Some("note:demo-note".into()),
            from: None,
        },
    );
    assert!(handled);
    let rec = crate::ledger::task::load(&hub.data, "link-card").unwrap();
    assert!(rec
        .external_links
        .iter()
        .any(|link| link.kind == "note" && link.r#ref == "demo-note"));
    let _ = std::fs::remove_dir_all(&hub.data);
}

fn make_seat(person: &str, device: &str, agent: bool) -> super::super::types::Seat {
    super::super::types::Seat {
        person: person.into(),
        device: device.into(),
        kind: rumi_core::protocol::ClientKind::Desktop,
        sha: String::new(),
        update_state: String::new(),
        update_error: String::new(),
        deployment: None,
        agent,
        editor: false,
        gen: 1,
        session: String::new(),
        executors: Vec::new(),
        mcp_servers: Vec::new(),
    }
}

#[test]
fn device_declared_executors_route_and_supply_duty() {
    use rumi_core::protocol::ExecutorCard;

    let mut hub = scratch_inner("device-declared-executors");
    hub.clients.insert("mac".into(), Outbox::new());
    hub.seats
        .insert("mac".into(), make_seat("mac", "laptop", true));
    hub.set_executors(
        "mac",
        vec![ExecutorCard {
            id: "demo".into(),
            duty: "设备职责".into(),
            usage: "会话直达".into(),
            ..Default::default()
        }],
        vec!["Demo".into()],
    );
    assert_eq!(hub.runner_host("demo").as_deref(), Some("mac"));
    assert_eq!(hub.runner_host("mac/laptop/demo").as_deref(), Some("mac"));
    assert!(hub.runner_host("other/laptop/demo").is_none());
    assert_eq!(hub.executor_prompt("demo").0, "设备职责");
    assert_eq!(hub.executor_usage("demo").as_deref(), Some("会话直达"));
    assert!(hub.executor_names().contains(&"demo".to_string()));
    assert_eq!(
        hub.online_mcp_servers()
            .get("laptop")
            .cloned()
            .unwrap_or_default(),
        vec!["demo".to_string()]
    );
    assert!(hub.assignee_rejection("demo").is_none());

    let mut flags = AskFlags::task(None);
    flags.task = true;
    let id = hub
        .assign_checked("demo", Scope::Room, "smc", None, "跑一下".into(), flags)
        .unwrap();
    let (host, request) = hub.job_request(&id).unwrap().unwrap();
    assert_eq!(host, "mac");
    let request = request.expect("task job request");
    let value = serde_json::to_value(&request).unwrap();
    assert_eq!(value["voice"], json!("demo"));
    assert!(value.get("duty").is_none());
    assert!(value.get("rules_scope").is_none());
    assert!(value.get("mcp_config").is_none());

    // 第二台设备也上报同名执行器：系统自动定死首选设备，不再拒掉逼模型猜身份写法。
    hub.clients.insert("/mac/other".into(), Outbox::new());
    hub.seats
        .insert("/mac/other".into(), make_seat("mac", "other", true));
    hub.set_executors(
        "/mac/other",
        vec![ExecutorCard {
            id: "demo".into(),
            ..Default::default()
        }],
        Vec::new(),
    );
    assert!(hub.assignee_rejection("demo").is_none());
    assert!(hub.runner_host("demo").is_some());
    assert_eq!(hub.runner_host("mac/laptop/demo").as_deref(), Some("mac"));

    // 设备断线即从名单消失；归档按已归档拒绝。
    hub.clients.remove("/mac/other");
    hub.seats.remove("/mac/other");
    assert_eq!(hub.runner_host("demo").as_deref(), Some("mac"));
    hub.set_executors(
        "mac",
        vec![ExecutorCard {
            id: "demo".into(),
            archived: true,
            ..Default::default()
        }],
        Vec::new(),
    );
    assert!(hub.assignee_missing("demo"));
    assert!(hub
        .assignee_rejection("demo")
        .unwrap()
        .contains("已归档"));
    assert!(hub.runner_host("demo").is_none());
    let _ = std::fs::remove_dir_all(&hub.data);
}

fn create_from_session(
    inner: &mut Inner,
    text: &str,
    origin: crate::ledger::task::TaskOrigin,
) -> serde_json::Value {
    inner
        .task_tool_local(crate::agent::tools::task::TaskToolRequest::Create {
            text: text.into(),
            runner: "rumi".into(),
            to: None,
            priority: 0,
            resources: Vec::new(),
            depends_on: Vec::new(),
            from: "smc".into(),
            dispatch: test_dispatch(),
            origin,
        })
        .expect("工具建卡应成功")
}

#[test]
fn session_handoff_reuses_card_for_same_origin_turn_without_waiting() {
    let mut inner = scratch_inner("origin-reuse");
    let origin = crate::ledger::task::TaskOrigin {
        session: "room".into(),
        anchor_job: "chat-turn-1".into(),
    };
    let first = create_from_session(&mut inner, "把导出改成 CSV", origin.clone());
    let id = first["task_id"].as_str().unwrap().to_string();
    let record = crate::ledger::task::load(&inner.data, &id).unwrap();
    assert_eq!(record.source.session, "room");
    assert_eq!(record.source.anchor_job, "chat-turn-1");

    let second = create_from_session(&mut inner, "把导出改成 CSV", origin);
    assert_eq!(second["task_id"].as_str(), Some(id.as_str()));
    assert_eq!(inner.jobs.len(), 1, "同一轮对话不重做第二张卡");
    assert_eq!(
        crate::ledger::task::matching(&inner.data, |record| !record.deleted).len(),
        1
    );

    let other_turn = create_from_session(
        &mut inner,
        "把导出改成 JSON",
        crate::ledger::task::TaskOrigin {
            session: "room".into(),
            anchor_job: "chat-turn-2".into(),
        },
    );
    assert_ne!(other_turn["task_id"].as_str(), Some(id.as_str()));
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn task_result_returns_to_origin_session_with_card_association() {
    use rumi_core::protocol::{Hist, Phase, Scope, RUMI, TAG_RESULT};
    let mut inner = scratch_inner("origin-return");
    let dm_key = crate::agent::rig_memory::history_key(Scope::Dm, "smc", Some("peer"), RUMI);
    inner.push_dm(
        "smc",
        "peer",
        Hist::Msg {
            id: "d0".into(),
            scope: Scope::Dm,
            from: "smc".into(),
            to: Some("peer".into()),
            text: "@rumi 把导出改成 CSV".into(),
            ts: 1,
            tag: String::new(),
            task_id: String::new(),
        },
    );
    let created = create_from_session(
        &mut inner,
        "把导出改成 CSV",
        crate::ledger::task::TaskOrigin {
            session: dm_key.clone(),
            anchor_job: "chat-dm-1".into(),
        },
    );
    let id = created["task_id"].as_str().unwrap().to_string();
    let job = inner.jobs.get_mut(&id).unwrap();
    job.host = HUB_CHAT_HOST.into();
    job.life = Life::Inflight;
    inner.finish_inflight(
        HUB_CHAT_HOST,
        &id,
        Phase::Done,
        "已改完并验证。".into());

    let dm_result = inner
        .dms
        .get(&crate::hub::util::pair("smc", "peer"))
        .and_then(|log| {
            log.iter().rev().find(|item| {
                matches!(item, Hist::Prog { phase: Phase::Done, text, .. } if text == "已改完并验证。")
            })
        });
    let Some(Hist::Prog {
        tag,
        task_id,
        scope,
        ..
    }) = dm_result
    else {
        panic!("回程结果应回到来源私信：{:?}", inner.dms);
    };
    assert_eq!(*scope, Scope::Dm);
    assert_eq!(tag, TAG_RESULT);
    assert_eq!(task_id, &id);
    assert!(
        !inner
            .room
            .iter()
            .any(|item| matches!(item, Hist::Prog { text, .. } if text == "已改完并验证。")),
        "不应投回房间"
    );

    // 续问能直接接上：原会话历史里带结构化卡号与结果标记。
    let turns = crate::agent::rig_memory::load_turns(
        &inner.data.join("hist.json"),
        &dm_key,
        "smc",
        "peer",
        RUMI,
    );
    let result_turn = turns
        .iter()
        .find(|turn| turn.task_id == id)
        .expect("续问历史应带原卡号");
    assert_eq!(result_turn.tag, TAG_RESULT);
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn continue_appends_to_running_card_and_restarts_without_new_card() {
    let mut inner = scratch_inner("continue-action");
    let created = create(&mut inner, "把导出改成 CSV", None);
    let id = created["task_id"].as_str().unwrap().to_string();

    // 在跑：追问投递给执行端，记录补充要求；不新建卡。
    let job = inner.jobs.get_mut(&id).unwrap();
    job.host = HUB_CHAT_HOST.into();
    job.life = Life::Inflight;
    let running = inner
        .task_tool_local(crate::agent::tools::task::TaskToolRequest::Continue {
            task_id: id.clone(),
            text: "表头保留中文".into(),
            from: "smc".into(),
        })
        .expect("在跑的卡应能补要求");
    assert_eq!(running["phase"], "continue");
    assert_eq!(running["task_id"].as_str(), Some(id.as_str()));
    let record = crate::ledger::task::load(&inner.data, &id).unwrap();
    assert!(record
        .requirement_updates
        .iter()
        .any(|update| update.text.contains("表头保留中文")));
    assert_eq!(
        crate::ledger::task::matching(&inner.data, |record| !record.deleted).len(),
        1,
        "continue 绝不新建卡"
    );

    // 没在跑（卡上没有运行体）：先并入要求再重启；仍是同一张卡。
    let mut record = crate::ledger::task::load(&inner.data, &id).unwrap();
    record.status = crate::ledger::task::TaskStatus::Todo;
    crate::ledger::task::save(&inner.data, &record).unwrap();
    inner.jobs.remove(&id);
    let restarted = inner
        .task_tool_local(crate::agent::tools::task::TaskToolRequest::Continue {
            task_id: id.clone(),
            text: "删掉旧文件".into(),
            from: "smc".into(),
        })
        .expect("暂停的卡应能并入要求再重启");
    assert_eq!(restarted["phase"], "continue");
    assert!(
        restarted["note"].as_str().unwrap_or("").contains("未新建卡"),
        "{restarted}"
    );
    let record = crate::ledger::task::load(&inner.data, &id).unwrap();
    assert!(record.goal.contains("删掉旧文件"), "{}", record.goal);
    assert_eq!(
        crate::ledger::task::matching(&inner.data, |record| !record.deleted).len(),
        1
    );
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn finalized_card_wakes_origin_session_with_card_and_result() {
    use rumi_core::protocol::{Hist, Phase, Scope, RUMI, TAG_RESULT};
    let mut inner = scratch_inner("wake-origin-session");
    let origin = crate::ledger::task::TaskOrigin {
        session: "room".into(),
        anchor_job: "chat-room-1".into(),
    };
    let created = create_from_session(&mut inner, "把导出改成 CSV", origin);
    let id = created["task_id"].as_str().unwrap().to_string();
    {
        let job = inner.jobs.get_mut(&id).unwrap();
        job.host = HUB_CHAT_HOST.into();
        job.life = Life::Inflight;
    }
    // 会话那一轮已经让位（anchor job 不在跑）→ 卡收尾应唤醒来源会话。
    inner.finish_inflight(HUB_CHAT_HOST, &id, Phase::Done, "已改完并验证。".into());

    let wake = inner
        .jobs
        .values()
        .find(|job| job.submission_id == format!("task-wake:{id}"))
        .expect("卡收尾应起一轮对话唤醒来源会话");
    assert!(wake.chat);
    assert_eq!(wake.scope, Scope::Room);
    assert_eq!(wake.asker, "smc");
    assert_eq!(wake.runner, RUMI);
    assert!(
        wake.text.contains(&format!("](rumi-task:{id})")),
        "唤醒应带卡标题链接：{}",
        wake.text
    );
    assert_eq!(wake.text.matches(&id).count(), 1, "卡号只出现在链接目标里：{}", wake.text);
    assert!(
        wake.text.contains("已改完并验证。"),
        "唤醒应带结果：{}",
        wake.text
    );

    // 已交付的投递路径不回归：结果行照旧带 result 标记 + 卡号回来源会话。
    assert!(inner.room.iter().any(|item| matches!(
        item,
        Hist::Prog { tag, task_id, .. } if tag == TAG_RESULT && task_id == &id
    )));
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn card_finishing_inside_the_session_turn_does_not_start_a_second_turn() {
    use rumi_core::protocol::Phase;
    let mut inner = scratch_inner("no-wake-while-turn-running");
    inner.on_client("smc", room_ask("chat-room-live", "把导出改成 CSV"));
    let chat_id = inner
        .jobs
        .values()
        .find(|job| job.submission_id == "chat-room-live")
        .expect("房间问答应建对话轮")
        .id
        .clone();
    inner.jobs.get_mut(&chat_id).unwrap().life = Life::Inflight;
    let origin = crate::ledger::task::TaskOrigin {
        session: "room".into(),
        anchor_job: chat_id.clone(),
    };
    let created = create_from_session(&mut inner, "把导出改成 CSV", origin);
    let id = created["task_id"].as_str().unwrap().to_string();
    {
        let job = inner.jobs.get_mut(&id).unwrap();
        job.host = HUB_CHAT_HOST.into();
        job.life = Life::Inflight;
    }
    // 建卡的那轮对话还在跑：结果会由这一轮的 chat_task_report 直出，不另起一轮。
    inner.finish_inflight(HUB_CHAT_HOST, &id, Phase::Done, "已改完并验证。".into());
    assert!(
        !inner
            .jobs
            .values()
            .any(|job| job.submission_id == format!("task-wake:{id}")),
        "会话轮还在跑时不应另起唤醒轮"
    );
    // 用户在同一会话里插话：并入在跑的那一轮，不丢。
    inner.on_client("smc", room_ask("chat-room-live-follow", "表头保留中文"));
    assert!(inner
        .followups
        .get(&chat_id)
        .is_some_and(|items| items.iter().any(|item| item.text.contains("表头保留中文"))));
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn user_message_during_yield_starts_a_new_turn_without_waiting_for_the_card() {
    use rumi_core::protocol::Phase;
    let mut inner = scratch_inner("message-while-waiting");
    let origin = crate::ledger::task::TaskOrigin {
        session: "room".into(),
        anchor_job: "chat-room-1".into(),
    };
    let created = create_from_session(&mut inner, "把导出改成 CSV", origin);
    let id = created["task_id"].as_str().unwrap().to_string();
    {
        let job = inner.jobs.get_mut(&id).unwrap();
        job.host = HUB_CHAT_HOST.into();
        job.life = Life::Inflight;
    }
    // 会话轮已让位：对话 lane 空着，用户插话立即开新的一轮（打断等待，不排队）。
    inner.on_client("smc", room_ask("chat-room-live-2", "进展呢"));
    let follow = inner
        .jobs
        .values()
        .find(|job| job.submission_id == "chat-room-live-2")
        .expect("插话应直接开新对话轮");
    assert_eq!(follow.asker, "smc");
    assert!(inner.waiting_reason(follow).is_none(), "插话不排在卡后面");
    assert!(
        crate::ledger::task::load(&inner.data, &id).is_some(),
        "插话不改卡"
    );
    let _ = Phase::Done;
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn long_task_broadcasts_one_progress_line_after_threshold_only() {
    use rumi_core::protocol::{Hist, StepStatus, TaskStep, TurnStats, RUMI, TAG_RESULT};
    let mut inner = scratch_inner("task-progress-line");
    let origin = crate::ledger::task::TaskOrigin {
        session: "room".into(),
        anchor_job: "chat-room-1".into(),
    };
    let created = create_from_session(&mut inner, "把导出改成 CSV", origin);
    let id = created["task_id"].as_str().unwrap().to_string();
    // 结构化工具事件：同一调用连续失败 2 次（只看 StepStatus，不看正文）。
    let mut record = crate::ledger::task::load(&inner.data, &id).unwrap();
    for _ in 0..2 {
        record.events.push(TaskStep {
            title: "write".into(),
            status: StepStatus::Failed,
            job_id: id.clone(),
            ..TaskStep::default()
        });
    }
    crate::ledger::task::save(&inner.data, &record).unwrap();
    {
        let job = inner.jobs.get_mut(&id).unwrap();
        job.host = HUB_CHAT_HOST.into();
        job.life = Life::Inflight;
    }
    let stats = TurnStats {
        tool_calls: 1,
        elapsed_ms: 10,
    };
    let progress_count = |inner: &Inner| -> usize {
        inner
            .room
            .iter()
            .filter(|item| {
                matches!(item, Hist::Prog { tag, task_id, text, .. }
                    if tag == TAG_RESULT && task_id == &id && text.contains("进展："))
            })
            .count()
    };

    // 前两轮：未跨阈值，不播。
    inner.note_turn_stats(HUB_CHAT_HOST, &id, stats);
    inner.note_turn_stats(HUB_CHAT_HOST, &id, stats);
    assert_eq!(progress_count(&inner), 0, "快速卡不额外播报");

    // 第三轮：跨阈值，播一行结构化进展。
    inner.note_turn_stats(HUB_CHAT_HOST, &id, stats);
    assert_eq!(progress_count(&inner), 1);
    let line = inner
        .room
        .iter()
        .rev()
        .find_map(|item| match item {
            Hist::Prog { text, .. } if text.contains("进展：") => Some(text.clone()),
            _ => None,
        })
        .unwrap();
    assert!(line.contains(&id), "{line}");
    assert!(line.contains("第 3 轮"), "{line}");
    assert!(line.contains("最近工具调用失败"), "{line}");
    assert!(line.contains("同一调用连续失败 2 次"), "{line}");

    // 频率上限：同一分钟内再报轮次也不重复播。
    inner.note_turn_stats(HUB_CHAT_HOST, &id, stats);
    inner.note_turn_stats(HUB_CHAT_HOST, &id, stats);
    assert_eq!(progress_count(&inner), 1, "进展播报有频率上限");

    // 收尾即停。
    inner.finish_inflight(
        HUB_CHAT_HOST,
        &id,
        rumi_core::protocol::Phase::Done,
        "已改完并验证。".into());
    inner.note_turn_stats(HUB_CHAT_HOST, &id, stats);
    assert_eq!(progress_count(&inner), 1, "卡收尾后不再播报");
    let _ = RUMI;
    std::fs::remove_dir_all(&inner.data).unwrap();
}

