use super::super::types::HUB_CHAT_HOST;
use super::*;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};

/// 临时数据目录造一个 hub：不碰 `~/.rumi`。`scheduling` 置真，拦住真去拉起执行。
fn scratch_inner(tag: &str) -> Inner {
    let dir = std::env::temp_dir().join(format!("rumi-relay-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("建临时目录");
    scratch_inner_at(dir)
}

/// 同一个数据目录再造一个 hub（模拟重启后从磁盘接着读）。
fn scratch_inner_at(dir: std::path::PathBuf) -> Inner {
    let (local_job_tx, _local_job_rx) = tokio::sync::mpsc::unbounded_channel();
    Inner {
        chat_epoch: "test-epoch".into(),
        chat_receipts: HashMap::new(),
        pending_room_mentions: HashMap::new(),
        pending_deferred_probes: HashSet::new(),
        token: String::new(),
        clients: HashMap::new(),
        silent: HashSet::new(),
        seats: HashMap::new(),
        seat_gen: 0,
        device_probes: HashMap::new(),
        local_device: None,
        freshness_sent: HashSet::new(),
        toolless_seats: HashMap::new(),
        agents: HashSet::new(),
        editor: Some("smc".into()),
        editors: HashSet::new(),
        room: VecDeque::new(),
        contexts: HashMap::new(),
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
        seq: 1,
        machine: Vec::new(),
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
    verify_room_mention_transport().await;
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
    for (url, expected) in [
        (None, "Hub 未配置会话模型网关"),
        (Some("http://127.0.0.1:1/v1"), "llm.url 必须指向"),
        (Some("invalid-url"), "llm.url 无效"),
        (Some(usable_url), "Hub 未配置可读的模型密钥"),
    ] {
        verify_room_mention_model_preflight(url, expected).await;
    }
}

async fn verify_room_mention_model_preflight(model_url: Option<&str>, expected: &str) {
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
                "key_file": hub.data.join("missing.key")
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

async fn verify_room_mention_transport() {
    let table_result = || {
        json!({
            "page": 4, "total": 32, "records": [
                {"title":"订单|桌台\n下一行","status":"IDLE","id":"REF_123"},
                {"status":"RUNNING","id":"REF_456"}
            ],
        })
    };
    let mut hub = scratch_inner("rig-mention");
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
    std::fs::write(
        hub.data.join("llm.json"),
        json!({"url":url,"key_file":key,"model_routing":{"session":"session-model"}}).to_string(),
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
            assert_eq!(headers[axum::http::header::AUTHORIZATION], "Bearer mock-key");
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
    let picture = Image {
        data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR4nGNgAAAAAgABSK+kcQAAAABJRU5ErkJggg==".into(),
        mime_type: "image/png".into(),
    };
    inner.on_client(
        "smc",
        ClientMsg::Ask {
            text: "看图".into(),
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
        if job.asker == "another" {
            assert!(inner.waiting_reason(job).is_none());
        }
    }
    crate::agent::followup::drain(&id);
    inner.finish_inflight(HUB_CHAT_HOST, &id, Phase::Done, "首轮结束".into());
    assert_eq!(inner.jobs.len(), 3);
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

fn create(inner: &mut Inner, text: &str, _to: Option<String>) -> serde_json::Value {
    inner
        .task_tool_local(crate::agent::tools::task::TaskToolRequest::Create {
            text: text.into(),
            runner: "rumi".into(),
            priority: 0,
            resources: Vec::new(),
            depends_on: Vec::new(),
            from: "smc".into(),
            dispatch: test_dispatch(),
            agent_driver: None,
            origin: Default::default(),
            decision_scope: String::new(),
        })
        .expect("工具建卡应成功")
}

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
    assert!(!rec.result.contains("收尾：已完成"));
    assert!(inner.jobs.is_empty(), "终态 job 已收口，无补差续派");
    let log =
        std::fs::read_to_string(inner.data.join("log/task").join(format!("{id}.log"))).unwrap();
    assert!(log.contains("finalize:done"), "{log}");
    std::fs::remove_dir_all(&inner.data).unwrap();
}

/// 证据门禁：缺证据的交付不结案、不按「办成了」口吻汇报，交给提出人决定，
/// 并写明卡在谁那里、缺什么。
#[test]
fn delivery_without_evidence_is_handed_back_to_owner() {
    use crate::ledger::task::{self, TaskStatus};
    let mut inner = scratch_inner("evidence-owner");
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
    // 结构上可以收尾，但回执没有任何可核证据。
    inner.finish_inflight("rumi", &id, Phase::Done, "补死锁测试已完成。".into());
    let rec = task::load(&inner.data, &id).unwrap();
    assert_ne!(rec.status, TaskStatus::Done, "缺证据不能结案");
    let decision = rec.owner_decision.expect("缺证据应交回提出人决定");
    assert!(decision.reason.contains("办成"), "{}", decision.reason);
    assert!(decision.reason.contains("卡在"), "{}", decision.reason);
    assert!(!decision.gaps.is_empty(), "应写明缺什么");
    assert_eq!(rec.delivery_verdict, task::DeliveryVerdict::Unfinished);
    assert!(rec.result.contains("缺可核证据"), "{}", rec.result);
    assert!(inner.jobs.is_empty(), "不续派");
    let log =
        std::fs::read_to_string(inner.data.join("log/task").join(format!("{id}.log"))).unwrap();
    assert!(log.contains("evidence:owner_decision"), "{log}");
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
    // 证据门禁：判「办成了」必须带证据，回执里附 self_check 证据项。
    inner.finish_inflight(
        "rumi",
        &id,
        Phase::Done,
        "补死锁测试已完成。\nRUMI_SELFCHECK {\"tests_passed\":1,\"commit\":\"abc1234\",\"artifacts\":[\"src/x.rs\"],\"command\":\"cargo test --locked --lib\"}".into(),
    );
    let rec = task::load(&inner.data, &id).unwrap();
    assert_eq!(rec.status, TaskStatus::Done, "TODO 全勾即直接结案");
    assert!(rec.owner_decision.is_none());
    assert!(inner.jobs.is_empty(), "不续派执行器");
    let log =
        std::fs::read_to_string(inner.data.join("log/task").join(format!("{id}.log"))).unwrap();
    assert!(log.contains("finalize:done"), "{log}");
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn blocked_receipt_reports_reason_to_room_without_completing() {
    use crate::ledger::task::{self, TaskStatus};
    use rumi_core::protocol::{Hist, Phase};
    let mut inner = scratch_inner("blocked-final-report");
    let created = create(&mut inner, "等待生产凭据", None);
    let id = created["task_id"].as_str().unwrap().to_string();
    let job = inner.jobs.get_mut(&id).unwrap();
    job.host = "rumi".into();
    job.life = Life::Inflight;
    let result = "本轮受阻。\nRUMI_SELFCHECK {\"blocked\":{\"reason\":\"缺少生产凭据\",\"evidence\":\"已检查配置\"}}";
    inner.finish_inflight("rumi", &id, Phase::Done, result.into());
    let rec = task::load(&inner.data, &id).unwrap();
    assert_ne!(rec.status, TaskStatus::Done, "受阻回执不能自动结案");
    assert!(rec.delivery_result.contains("本轮受阻"));
    let report = inner
        .room
        .iter()
        .rev()
        .find_map(|line| match line {
            Hist::Prog { job_id, text, phase: Phase::Done, .. } if job_id == &id => Some(text.clone()),
            _ => None,
        })
        .expect("受阻结果应回到来源房间");
    assert!(report.contains("受阻：缺少生产凭据"), "{report}");
    assert!(!report.contains("任务卡") && !report.contains("结案"), "{report}");
    assert!(report.contains(&format!("rumi-task:{id}")), "{report}");
    std::fs::remove_dir_all(&inner.data).unwrap();
}

#[test]
fn all_todos_checked_without_conclusion_does_not_complete() {
    use crate::ledger::task::{self, TaskStatus};
    let mut inner = scratch_inner("direct-close-no-conclusion");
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
    inner.finish_inflight("rumi", &id, Phase::Done, String::new());
    let rec = task::load(&inner.data, &id).unwrap();
    assert_ne!(rec.status, TaskStatus::Done, "没有结论时不能自动写成完成");
    assert!(rec.owner_decision.is_none());
    std::fs::remove_dir_all(&inner.data).unwrap();
}

/// 差距拆卡：独立差距走既有建卡路径另建新卡，主卡按已达成部分直接收尾，
/// 不把差距回炉重派。拆出去的卡自己保留 Todo 状态，互不阻塞。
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
        "样本第一行原文\nRUMI_SELFCHECK {\"tests_passed\":1,\"commit\":\"abc1234\",\"command\":\"cargo test --locked --lib\"}".into());
    let delivered = task::load(&inner.data, id).unwrap();
    let receipt = delivered.receipt_ref().unwrap();
    // 执行 done 即直接结案；回执已落盘可回读。
    assert_eq!(delivered.status, TaskStatus::Done);
    assert!(delivered.current_delivery_result().starts_with("样本第一行原文"));

    std::fs::write(&queue_path, stale_queue).unwrap();
    inner.jobs = super::super::scheduler::load_queue(&inner.data).unwrap();
    assert!(inner.jobs.is_empty());
    assert_eq!(std::fs::read_to_string(&queue_path).unwrap(), "[]");
    // 已落盘的交付不重派：重启后回执仍可回读。
    let after = task::load(&inner.data, id).unwrap();
    assert_eq!(after.receipt_ref(), Some(receipt));
    assert!(after.current_delivery_result().starts_with("样本第一行原文"));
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
            priority: 0,
            resources: Vec::new(),
            depends_on: Vec::new(),
            from: "smc".into(),
            dispatch: test_dispatch(),
            agent_driver: None,
            origin: Default::default(),
            decision_scope: String::new(),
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
                priority,
                resources,
                depends_on,
                from: "smc".into(),
                dispatch: test_dispatch(),
                agent_driver: None,
                origin: Default::default(),
                decision_scope: String::new(),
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

    // 无独立收尾裁判：执行 done 且带证据即直接结案，依赖据此放行。
    inner.finish_inflight(
        "workerone",
        &left,
        Phase::Done,
        "left-marker\nRUMI_SELFCHECK {\"tests_passed\":1,\"commit\":\"abc1234\",\"command\":\"cargo test --locked --lib\"}".into(),
    );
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
        "right-marker\nRUMI_SELFCHECK {\"tests_passed\":1,\"commit\":\"abc1234\",\"command\":\"cargo test --locked --lib\"}".into());
    inner.scheduling = false;
    inner.schedule();
    assert_eq!(dispatched(&three), [join.clone()]);
    inner.finish_inflight(
        "workerthree",
        &join,
        Phase::Done,
        "join-marker\nRUMI_SELFCHECK {\"tests_passed\":1,\"commit\":\"abc1234\",\"command\":\"cargo test --locked --lib\"}".into());
    inner.scheduling = false;
    inner.schedule();
    assert_eq!(dispatched(&one), [tail]);
    assert!(inner.jobs[&blocked].life == Life::Queued);
    std::fs::remove_dir_all(&inner.data).unwrap();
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
            priority: 0,
            resources: vec![],
            depends_on: vec![],
            dispatch,
            agent_driver: None,
            session: String::new(),
            anchor_job: String::new(),
            decision_scope: String::new(),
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
                priority: 0,
                resources: vec![],
                depends_on: vec![],
                from: "smc".into(),
                dispatch: test_dispatch(),
                agent_driver: None,
                origin: Default::default(),
                decision_scope: String::new(),
            })
            .unwrap();
        let id = created["task_id"].as_str().unwrap();
        let job = inner.jobs.get_mut(id).unwrap();
        job.host = "workerone".into();
        job.life = Life::Inflight;
        inner.remember_job(id, "inflight", "");
        // done 的一侧附上证据（证据门禁），error 的一侧保持原样。
        let receipt = if phase == Phase::Done {
            format!(
                "{output}\nRUMI_SELFCHECK {{\"tests_passed\":1,\"commit\":\"abc1234\",\"command\":\"cargo test --locked --lib\"}}"
            )
        } else {
            output.to_string()
        };
        inner.finish_inflight("workerone", id, phase, receipt.into());

        let card = crate::ledger::task::load(&inner.data, id).unwrap();
        assert_eq!(card.jobs, [id]);
        // 执行回执不再另挂复核/验证 job：收口后 hub 里没有别的执行项。
        assert!(inner.jobs.is_empty());
        if phase == Phase::Done {
            // 执行 done 即直接结案；回执原样落盘。
            assert_eq!(card.status.as_str(), "done");
            assert_eq!(card.delivery_job, id);
            assert!(card.delivery_result.starts_with(output));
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
        assert!(turn.is_none());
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
    let mut inner = scratch_inner("chat-handoff-receipt");
    let first = create(&mut inner, "核对订单总数", None);
    let last = create(&mut inner, "生成库存报表", None);
    let first = first["task_id"].as_str().unwrap();
    let last = last["task_id"].as_str().unwrap();
    let cards = [first, last];
    let handoff = "已接手，完成后把结果交到这里。".to_string();
    let extra_prose = format!("笔记已改完，另外把 {last} 转后台继续跑。");
    for (answer, expected) in [
        (handoff.clone(), handoff),
        (extra_prose.clone(), extra_prose),
        (String::new(), String::new()),
    ] {
        let id = inner
            .assign(
                RUMI,
                Scope::Room,
                "smc",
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
            priority: 0,
            resources: Vec::new(),
            depends_on: vec![parent.into()],
            from: "smc".into(),
            dispatch: test_dispatch(),
            agent_driver: None,
            origin: Default::default(),
            decision_scope: String::new(),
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
                    agent_driver: None,
                    origin: Default::default(),
                    decision_scope: String::new(),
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
fn manual_talk_still_records_line() {
    let mut inner = scratch_inner("manual-talk");
    let expected_tag = inner.source_tag("smc");
    let created = inner
        .start_independent(
            HUB_CHAT_HOST,
            "smc",
            "手打一句".into(),
            "rumi".into(),
            false,
            0,
            Vec::new(),
            Vec::new(),
            None,
            true,
            None,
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

fn create_from_session(
    inner: &mut Inner,
    text: &str,
    origin: crate::ledger::task::TaskOrigin,
) -> serde_json::Value {
    inner
        .task_tool_local(crate::agent::tools::task::TaskToolRequest::Create {
            text: text.into(),
            runner: "rumi".into(),
            priority: 0,
            resources: Vec::new(),
            depends_on: Vec::new(),
            from: "smc".into(),
            dispatch: test_dispatch(),
            agent_driver: None,
            origin,
            decision_scope: String::new(),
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
fn failed_wake_job_returns_original_card_conclusion_and_link() {
    use rumi_core::protocol::{Hist, Phase};
    let mut inner = scratch_inner("wake-failure-fallback");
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
    let mut card = crate::ledger::task::load(&inner.data, &id).unwrap();
    card.conclusion = "已改完并验证。".into();
    crate::ledger::task::save(&inner.data, &card).unwrap();
    inner.finish_inflight(
        HUB_CHAT_HOST,
        &id,
        Phase::Done,
        "已改完并验证。\nRUMI_SELFCHECK {\"tests_passed\":1,\"commit\":\"abc1234\",\"command\":\"cargo test --locked --lib\"}\nRUMI_CONCLUSION {\"text\":\"已改完并验证。\"}".into(),
    );
    let wake_id = inner
        .jobs
        .values()
        .find(|job| job.submission_id == format!("task-wake:{id}"))
        .expect("卡收尾应起唤醒轮")
        .id
        .clone();
    {
        let job = inner.jobs.get_mut(&wake_id).unwrap();
        job.host = HUB_CHAT_HOST.into();
        job.life = Life::Inflight;
    }
    inner.finish_inflight(HUB_CHAT_HOST, &wake_id, Phase::Error, "模型请求失败（HTTP 500）".into());
    let report = inner
        .room
        .iter()
        .rev()
        .find_map(|line| match line {
            Hist::Prog { job_id, text, phase: Phase::Error, .. } if job_id == &wake_id => Some(text.clone()),
            _ => None,
        })
        .expect("失败的唤醒轮应把错误汇报回房间");
    assert!(report.contains("模型请求失败"), "{report}");
    assert!(report.contains("已改完并验证。"), "应带回原卡结论：{report}");
    assert!(report.contains(&format!("rumi-task:{id}")), "应带回任务卡链接：{report}");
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
    let mut card = crate::ledger::task::load(&inner.data, &id).unwrap();
    card.conclusion = "已改完并验证。".into();
    crate::ledger::task::save(&inner.data, &card).unwrap();
    // 会话那一轮已经让位（anchor job 不在跑）→ 卡收尾应唤醒来源会话。
    inner.finish_inflight(
        HUB_CHAT_HOST,
        &id,
        Phase::Done,
        "已改完并验证。\nRUMI_SELFCHECK {\"tests_passed\":1,\"commit\":\"abc1234\",\"command\":\"cargo test --locked --lib\"}\nRUMI_CONCLUSION {\"text\":\"已改完并验证。\"}".into(),
    );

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
        wake.text.contains(&format!("](<rumi-task:{id}>)")) || wake.text.contains(&format!("](rumi-task:{id})")),
        "唤醒应带卡标题链接：{}",
        wake.text
    );
    assert_eq!(wake.text.matches(&id).count(), 1, "卡号只出现在链接目标里：{}", wake.text);
    assert!(
        wake.text.contains("已改完并验证。"),
        "唤醒应带结果：{}",
        wake.text
    );

    // 唤醒轮接手后，系统不再同时向房间直出另一条结果行。
    assert!(!inner.room.iter().any(|item| matches!(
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
fn task_create_pins_active_scoped_decisions_and_reports_refs() {
    let mut inner = scratch_inner("task-decision-pins");
    let proposed = crate::ledger::decision::execute_in(
        &inner.data,
        &json!({
            "action": "decision_propose",
            "scope": "餐饮自助餐",
            "kind": "metric",
            "title": "有效用例分母",
            "statement": "分母按平台在册 197 条",
            "evidence": "负责人确认"
        }),
    )
    .unwrap();
    let decision_id = proposed["decision"]["id"].as_str().unwrap().to_string();
    crate::ledger::decision::execute_in(
        &inner.data,
        &json!({"action":"decision_confirm","id":decision_id,"confirmed_by":"owner"}),
    )
    .unwrap();
    let receipt = inner
        .task_tool_local(crate::agent::tools::task::TaskToolRequest::Create {
            text: "按新口径统计自助餐覆盖".into(),
            runner: "rumi".into(),
            priority: 0,
            resources: Vec::new(),
            depends_on: Vec::new(),
            from: "owner".into(),
            dispatch: test_dispatch(),
            agent_driver: None,
            origin: Default::default(),
            decision_scope: "餐饮自助餐".into(),
        })
        .unwrap();
    let task_id = receipt["task_id"].as_str().unwrap();
    assert_eq!(receipt["decision_refs"][0], format!("{decision_id}@v2"));
    let record = crate::ledger::task::load(&inner.data, task_id).unwrap();
    assert_eq!(record.decision_scope, "餐饮自助餐");
    assert_eq!(record.decisions[0].id, decision_id);
    assert_eq!(record.decisions[0].statement, "分母按平台在册 197 条");
    let prompt = crate::prompts::task_history::card(&record);
    assert!(prompt.contains("已定口径"), "{prompt}");
    assert!(prompt.contains(&format!("{decision_id}@v2")), "{prompt}");
    let _ = std::fs::remove_dir_all(&inner.data);
}

#[test]
fn cron_save_pins_active_decisions_and_round_job_carries_them() {
    let mut inner = scratch_inner("cron-decision-pins");
    inner.machine.push("test-machine".into());
    let proposed = crate::ledger::decision::execute_in(
        &inner.data,
        &json!({
            "action": "decision_propose",
            "scope": "餐饮自助餐",
            "kind": "goal",
            "title": "本期目标",
            "statement": "用例覆盖 100%，Issue 只监控",
            "evidence": "负责人确认"
        }),
    )
    .unwrap();
    let decision_id = proposed["decision"]["id"].as_str().unwrap().to_string();
    crate::ledger::decision::execute_in(
        &inner.data,
        &json!({"action":"decision_confirm","id":decision_id,"confirmed_by":"owner"}),
    )
    .unwrap();
    let input = json!({
        "name":"按口径巡检",
        "schedule":{"expr":"@every 1h"},
        "tz":"UTC",
        "card":{"title":"覆盖巡检","goal":"按生效口径汇报","decision_scope":"餐饮自助餐"}
    });
    inner.cron_put("smc", &input.to_string()).unwrap();
    let log = inner.data.join("log");
    let def = crate::integrations::cron::load_all(&log)
        .into_iter()
        .find(|d| d.name == "按口径巡检")
        .unwrap();
    assert_eq!(def.card.decision_pins.len(), 1);
    assert_eq!(def.card.decision_pins[0].id, decision_id);
    inner.cron_tick(def.next_run);
    let saved = crate::integrations::cron::load(&log, &def.id).unwrap();
    let run = saved.last().expect("到点应有运行记录");
    let job = &inner.jobs[&run.job_id];
    assert!(job.text.contains("已定口径（绑定版本"), "{}", job.text);
    assert!(job.text.contains(&format!("{decision_id}@v2")), "{}", job.text);
    assert!(job.text.contains("用例覆盖 100%，Issue 只监控"), "{}", job.text);

    // 新口径确认后，仍钉旧版的 cron 自动暂停，不能继续按旧目标排期。
    let proposed_new = crate::ledger::decision::execute_in(
        &inner.data,
        &json!({
            "action": "decision_propose",
            "scope": "餐饮自助餐",
            "kind": "goal",
            "title": "本期目标",
            "statement": "本期主打订单覆盖，Issue 继续监控",
            "evidence": "负责人再次确认",
            "supersedes": decision_id
        }),
    )
    .unwrap();
    let new_id = proposed_new["decision"]["id"].as_str().unwrap().to_string();
    let out = inner
        .note_tool_local(crate::agent::tools::note::NoteToolRequest {
            action: "decision_confirm".into(),
            args: json!({"action":"decision_confirm","id":new_id,"confirmed_by":"owner"}),
        })
        .unwrap();
    assert_eq!(out["paused_crons"][0], def.id);
    let paused = crate::integrations::cron::load(&log, &def.id).unwrap();
    assert!(!paused.enabled);
    assert!(paused.paused_reason.contains("已替代旧版"), "{}", paused.paused_reason);
    let _ = std::fs::remove_dir_all(&inner.data);
}


/// 读当月报警记录分片里的每一行（每条报警一行 JSON）。
fn alarm_record_lines(data: &std::path::Path) -> Vec<Value> {
    let dir = data.join("log/alarm");
    let mut lines = Vec::new();
    for entry in std::fs::read_dir(&dir)
        .expect("报警记录目录")
        .filter_map(Result::ok)
    {
        let text = std::fs::read_to_string(entry.path()).unwrap_or_default();
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            if let Ok(value) = serde_json::from_str::<Value>(line) {
                lines.push(value);
            }
        }
    }
    lines
}

fn deferred_input(work: &str, interval_sec: u64, max_checks: Option<u32>) -> crate::ledger::task::DeferredFollowUpInput {
    crate::ledger::task::DeferredFollowUpInput {
        work_id: work.into(),
        check_tool: "mcp_demo_get".into(),
        check_args: json!({"work": work}),
        done_when: "外部工作结束并返回可核结果".into(),
        result_hint: "取最终结果与产物".into(),
        interval_sec,
        deadline_sec: None,
        max_checks,
        on_blocked: "需要授权时回来问提出人".into(),
    }
}

#[test]
fn deferred_due_wakes_the_same_task_card_without_adding_a_state() {
    use crate::ledger::task::{self, TaskStatus};
    let mut inner = scratch_inner("deferred-due-wake");
    let created = create(&mut inner, "跟进外部异步结果并验收", None);
    let id = created["task_id"].as_str().unwrap().to_string();
    let mut rec = task::load(&inner.data, &id).unwrap();
    rec.status = TaskStatus::Doing;
    rec.runner = "rumi".into();
    rec.source.from = "smc".into();
    if rec.jobs.is_empty() {
        rec.jobs.push("previous-attempt".into());
    }
    task::save(&inner.data, &rec).unwrap();
    inner.jobs.clear();
    let cards_before = task::list(&inner.data).len();

    let receipt = inner
        .task_tool_local(crate::agent::tools::task::TaskToolRequest::Defer {
            task_id: id.clone(),
            deferred: Some(deferred_input("work-1", 30, Some(3))),
            from: "smc".into(),
        })
        .unwrap();
    assert_eq!(receipt["phase"], json!("deferred"));
    assert_eq!(receipt["task_id"], json!(id));
    assert_eq!(receipt["status"], json!("doing"));
    let saved = task::load(&inner.data, &id).unwrap();
    let deferred = saved.deferred.clone().expect("deferred saved");
    assert_eq!(deferred.attempts, 0);
    assert_eq!(deferred.max_checks, 3);
    assert!(!task::finalize_ready(&saved), "等待外部结果时不能自动收口");

    // 还没到点：不唤醒、不改变次数。
    assert!(!inner.activate_deferred(now_ms()));
    let mut saved = task::load(&inner.data, &id).unwrap();
    let mut due = saved.deferred.clone().unwrap();
    due.next_check_at_ms = now_ms().saturating_sub(1);
    saved.deferred = Some(due);
    task::save(&inner.data, &saved).unwrap();

    assert!(inner.activate_deferred(now_ms()), "due deferred should queue same-card continuation");
    assert_eq!(task::list(&inner.data).len(), cards_before, "不新建第二张卡");
    let job = inner
        .jobs
        .values()
        .find(|job| !interactive(&inner.data, job) && job.text.contains("【到期复查｜异步委派】"))
        .expect("due check job");
    assert!(job.task && job.managed);
    assert!(job.text.contains("mcp_demo_get"));
    assert!(job.text.contains("外部工作结束并返回可核结果"));
    assert!(job.text.contains("work-1"));
    let after = task::load(&inner.data, &id).unwrap();
    assert_ne!(after.status, TaskStatus::Done, "复查续跑仍沿用现有三态，不新增等待状态");
    let after_deferred = after.deferred.clone().unwrap();
    assert_eq!(after_deferred.attempts, 1);
    assert!(after_deferred.next_check_at_ms > now_ms());
    // 同一时刻再调度：已有活的 job 且下次时间未到，不重复派工。
    assert!(!inner.activate_deferred(now_ms()));
    assert_eq!(
        inner
            .jobs
            .values()
            .filter(|job| job.text.contains("【到期复查｜异步委派】"))
            .count(),
        1
    );

    let cleared = inner
        .task_tool_local(crate::agent::tools::task::TaskToolRequest::Defer {
            task_id: id.clone(),
            deferred: None,
            from: "smc".into(),
        })
        .unwrap();
    assert_eq!(cleared["phase"], json!("deferred_cleared"));
    assert!(task::load(&inner.data, &id).unwrap().deferred.is_none());
    let _ = std::fs::remove_dir_all(&inner.data);
}

/// 复查到期却派不出去（执行端不可达）不再静默：卡上留派发失败计数与起点，
/// 任务日志留一条 `deferred_dispatch_failed`，供停住报警判定。
#[test]
fn deferred_dispatch_failure_is_recorded_instead_of_silent() {
    use crate::ledger::task::{self, TaskStatus};
    let mut inner = scratch_inner("deferred-dispatch-fail");
    let created = create(&mut inner, "复查到期却派不出去要留痕", None);
    let id = created["task_id"].as_str().unwrap().to_string();
    let mut rec = task::load(&inner.data, &id).unwrap();
    rec.status = TaskStatus::Doing;
    rec.runner = "rumi".into();
    rec.source.from = "smc".into();
    if rec.jobs.is_empty() {
        rec.jobs.push("previous-attempt".into());
    }
    task::save(&inner.data, &rec).unwrap();
    inner.jobs.clear();
    inner
        .task_tool_local(crate::agent::tools::task::TaskToolRequest::Defer {
            task_id: id.clone(),
            deferred: Some(deferred_input("work-fail", 30, Some(5))),
            from: "smc".into(),
        })
        .unwrap();

    // 到期了，但执行端此刻不可达：派不出去。
    let mut saved = task::load(&inner.data, &id).unwrap();
    let mut due = saved.deferred.clone().expect("deferred saved");
    due.next_check_at_ms = now_ms().saturating_sub(1);
    saved.deferred = Some(due);
    saved.runner = "ghost-runner".into();
    task::save(&inner.data, &saved).unwrap();

    assert!(!inner.activate_deferred(now_ms()), "派不出去就不算唤醒");
    let failed = task::load(&inner.data, &id).unwrap();
    let deferred = failed.deferred.clone().expect("复查还在，不能被丢");
    assert_eq!(deferred.dispatch_fail_streak, 1);
    assert!(deferred.dispatch_fail_since_ms.is_some());
    assert_eq!(deferred.attempts, 0, "派不出去不消耗复查次数");
    assert!(
        task::read_log(&inner.data, &id)
            .iter()
            .any(|line| line["event"] == "deferred_dispatch_failed"),
        "任务日志要留一条派发失败"
    );

    // 下一轮再试还是不行：次数累加，起点不变。
    let since = deferred.dispatch_fail_since_ms;
    assert!(!inner.activate_deferred(now_ms()));
    let again = task::load(&inner.data, &id).unwrap().deferred.unwrap();
    assert_eq!(again.dispatch_fail_streak, 2);
    assert_eq!(again.dispatch_fail_since_ms, since);
    let _ = std::fs::remove_dir_all(&inner.data);
}

/// 执行端回来后同一次复查能正常派出去：失败计数清零，再次算起。
#[test]
fn deferred_dispatch_success_clears_failure_record() {
    use crate::ledger::task::{self, TaskStatus};
    let mut inner = scratch_inner("deferred-dispatch-recover");
    let created = create(&mut inner, "派发恢复后清掉失败计数", None);
    let id = created["task_id"].as_str().unwrap().to_string();
    let mut rec = task::load(&inner.data, &id).unwrap();
    rec.status = TaskStatus::Doing;
    rec.runner = "rumi".into();
    rec.source.from = "smc".into();
    if rec.jobs.is_empty() {
        rec.jobs.push("previous-attempt".into());
    }
    task::save(&inner.data, &rec).unwrap();
    inner.jobs.clear();
    inner
        .task_tool_local(crate::agent::tools::task::TaskToolRequest::Defer {
            task_id: id.clone(),
            deferred: Some(deferred_input("work-recover", 30, Some(5))),
            from: "smc".into(),
        })
        .unwrap();

    let mut saved = task::load(&inner.data, &id).unwrap();
    let mut due = saved.deferred.clone().expect("deferred saved");
    due.next_check_at_ms = now_ms().saturating_sub(1);
    saved.deferred = Some(due);
    saved.runner = "ghost-runner".into();
    task::save(&inner.data, &saved).unwrap();
    assert!(!inner.activate_deferred(now_ms()), "执行端不可达时派不出去");
    assert_eq!(
        task::load(&inner.data, &id).unwrap().deferred.unwrap().dispatch_fail_streak,
        1
    );

    let mut back = task::load(&inner.data, &id).unwrap();
    back.runner = "rumi".into();
    task::save(&inner.data, &back).unwrap();
    assert!(inner.activate_deferred(now_ms()), "执行端恢复后应该派得出去");
    let woke = task::load(&inner.data, &id).unwrap();
    let deferred = woke.deferred.clone().expect("复查还在");
    assert_eq!(deferred.dispatch_fail_streak, 0, "派发成功就清掉失败计数");
    assert!(deferred.dispatch_fail_since_ms.is_none());
    assert!(deferred.last_dispatch_fail_ms.is_none());
    assert_eq!(deferred.attempts, 1, "成功派出去才消耗复查次数");
    let _ = std::fs::remove_dir_all(&inner.data);
}

/// 停住报警：真无人管的卡扫一次报一次，同一状态不重复刷，报警记录落盘。
#[test]
fn alarm_scan_reports_nobody_once_and_logs_it() {
    use crate::ledger::task::{self, TaskStatus};
    let mut inner = scratch_inner("alarm-scan");
    let created = create(&mut inner, "没人管的卡要报警", None);
    let id = created["task_id"].as_str().unwrap().to_string();
    let mut rec = task::load(&inner.data, &id).unwrap();
    rec.status = TaskStatus::Todo;
    inner.jobs.clear();
    task::save(&inner.data, &rec).unwrap();
    // 进展时间停在很久以前（直接改字段不会被落盘时钟覆写：进展指纹没变）。
    let mut stale = task::load(&inner.data, &id).unwrap();
    stale.last_progress_ms = now_ms().saturating_sub(2 * 60 * 60 * 1000);
    task::save(&inner.data, &stale).unwrap();
    assert_eq!(
        task::load(&inner.data, &id).unwrap().last_progress_ms,
        stale.last_progress_ms
    );

    inner.alarm_scan(now_ms());
    let after = task::load(&inner.data, &id).unwrap();
    let mark = after.alarms.get("nobody").expect("应该命中真无人管");
    assert_eq!(mark.count, 1);
    assert!(
        task::read_log(&inner.data, &id)
            .iter()
            .any(|line| line["event"] == "alarm" && line["note"].as_str().unwrap_or_default().contains("rule=nobody")),
        "任务日志要留一条 alarm"
    );
    let note = task::read_log(&inner.data, &id)
        .into_iter()
        .find(|line| line["event"] == "alarm")
        .and_then(|line| line["note"].as_str().map(str::to_string))
        .unwrap_or_default();
    assert!(note.contains("recipient=用户"), "未升级时接收人是用户：{note}");
    let records = alarm_record_lines(&inner.data);
    assert_eq!(records.len(), 1, "报一次写一行到当月分片");
    assert_eq!(records[0]["recipient"], json!("用户"));
    assert_eq!(records[0]["rule"], json!("nobody"));
    let alarm_dir = inner.data.join("log/alarm");
    let alarm_files: Vec<_> = std::fs::read_dir(&alarm_dir)
        .expect("报警记录目录")
        .filter_map(Result::ok)
        .collect();
    assert_eq!(alarm_files.len(), 1, "报一次写一行到当月分片");

    // 立刻再扫：同一状态不重复报。
    inner.alarm_scan(now_ms());
    assert_eq!(
        task::load(&inner.data, &id).unwrap().alarms["nobody"].count,
        1
    );

    // 卡动了（有新回执）：规则不再成立，去重记录跟着清掉。
    let mut moved = task::load(&inner.data, &id).unwrap();
    moved.result = "有新进展".into();
    task::save(&inner.data, &moved).unwrap();
    inner.alarm_scan(now_ms());
    assert!(task::load(&inner.data, &id).unwrap().alarms.is_empty());
    let _ = std::fs::remove_dir_all(&inner.data);
}

/// 停住报警升级后仍报用户：doing 无进展的卡过了升级阈值，recipient 仍是「用户」，文案不提旧角色。
#[test]
fn alarm_escalated_still_reports_to_user() {
    use crate::ledger::task::{self, TaskStatus};
    let mut inner = scratch_inner("alarm-escalate");
    let created = create(&mut inner, "在跑无进展的卡超时升级", None);
    let id = created["task_id"].as_str().unwrap().to_string();
    let mut rec = task::load(&inner.data, &id).unwrap();
    rec.status = TaskStatus::Doing;
    task::save(&inner.data, &rec).unwrap();
    inner.jobs.get_mut(&id).unwrap().life = Life::Inflight;
    let mut stale = task::load(&inner.data, &id).unwrap();
    stale.last_progress_ms = now_ms().saturating_sub(25 * 60 * 60 * 1000);
    task::save(&inner.data, &stale).unwrap();
    let outbox = Outbox::new();
    inner.clients.insert("smc".into(), outbox.clone());

    inner.alarm_scan(now_ms());
    let after = task::load(&inner.data, &id).unwrap();
    assert_eq!(
        after
            .alarms
            .get("no_progress")
            .expect("应该命中在跑无进展")
            .count,
        1
    );
    let note = task::read_log(&inner.data, &id)
        .into_iter()
        .find(|line| line["event"] == "alarm")
        .and_then(|line| line["note"].as_str().map(str::to_string))
        .unwrap_or_default();
    assert!(
        note.contains("recipient=用户"),
        "升级后接收人仍是用户：{note}"
    );
    // 旧角色称谓不设了（升级仍报用户），用转义避免源码里留下残留字样。
    let legacy_role = "\u{503c}\u{73ed}";
    assert!(!note.contains(legacy_role), "任务日志不提旧角色：{note}");
    let records = alarm_record_lines(&inner.data);
    assert_eq!(records.len(), 1, "一次报警写一行报警记录");
    assert_eq!(records[0]["recipient"], json!("用户"));
    assert_eq!(records[0]["rule"], json!("no_progress"));
    assert_eq!(records[0]["task_id"], json!(id));
    let frames = std::mem::take(&mut outbox.inner.lock().unwrap().q);
    let bubble = frames
        .iter()
        .filter_map(|item| serde_json::from_slice::<ServerMsg>(&item.frame[4..]).ok())
        .find_map(|msg| match msg {
            ServerMsg::Prog { task_id, text, .. } if task_id == id => Some(text),
            _ => None,
        })
        .expect("来源会话应收到一条报警冒泡");
    assert!(
        bubble.contains("后台任务停住了") && !bubble.contains(legacy_role),
        "升级后冒泡文案报给用户、不提旧角色：{bubble}"
    );

    // 同一状态再扫：不重复报，也不多写一行。
    inner.alarm_scan(now_ms());
    assert_eq!(alarm_record_lines(&inner.data).len(), 1);
    assert_eq!(
        task::load(&inner.data, &id).unwrap().alarms["no_progress"].count,
        1
    );
    let _ = std::fs::remove_dir_all(&inner.data);
}

#[test]
fn deferred_max_checks_triggers_final_round_and_clears_wait() {
    use crate::ledger::task::{self, TaskStatus};
    let mut inner = scratch_inner("deferred-max-checks");
    let created = create(&mut inner, "最多复查一次的异步跟进", None);
    let id = created["task_id"].as_str().unwrap().to_string();
    let mut rec = task::load(&inner.data, &id).unwrap();
    rec.status = TaskStatus::Doing;
    rec.runner = "rumi".into();
    rec.source.from = "smc".into();
    if rec.jobs.is_empty() {
        rec.jobs.push("previous-attempt".into());
    }
    task::save(&inner.data, &rec).unwrap();
    inner.jobs.clear();
    inner
        .task_tool_local(crate::agent::tools::task::TaskToolRequest::Defer {
            task_id: id.clone(),
            deferred: Some(deferred_input("work-final", 10, Some(1))),
            from: "smc".into(),
        })
        .unwrap();
    let mut saved = task::load(&inner.data, &id).unwrap();
    let mut due = saved.deferred.clone().unwrap();
    due.next_check_at_ms = now_ms().saturating_sub(1);
    saved.deferred = Some(due);
    task::save(&inner.data, &saved).unwrap();
    assert!(inner.activate_deferred(now_ms()));
    let job = inner
        .jobs
        .values()
        .find(|job| job.text.contains("【到期复查｜异步委派】"))
        .expect("final check job");
    assert!(job.text.contains("这是最后一次复查"));
    let after = task::load(&inner.data, &id).unwrap();
    assert!(after.deferred.is_none(), "达到上限后不再安排下一轮");
    assert_ne!(after.status, TaskStatus::Done, "未收口仍是未完成，不伪装完成");
    let _ = std::fs::remove_dir_all(&inner.data);
}

#[test]
fn deferred_probe_skips_unchanged_round_and_wakes_on_change() {
    use crate::ledger::task::{self, TaskStatus};
    let mut inner = scratch_inner("deferred-probe-fingerprint");
    let created = create(&mut inner, "外部状态不变时自动复查不启动模型", None);
    let id = created["task_id"].as_str().unwrap().to_string();
    let mut rec = task::load(&inner.data, &id).unwrap();
    rec.status = TaskStatus::Doing;
    rec.runner = "rumi".into();
    rec.source.from = "smc".into();
    if rec.jobs.is_empty() {
        rec.jobs.push("previous-attempt".into());
    }
    task::save(&inner.data, &rec).unwrap();
    inner.jobs.clear();
    inner
        .task_tool_local(crate::agent::tools::task::TaskToolRequest::Defer {
            task_id: id.clone(),
            deferred: Some(deferred_input("probe-work", 30, Some(6))),
            from: "smc".into(),
        })
        .unwrap();
    let count_jobs = |inner: &Inner| {
        inner
            .jobs
            .values()
            .filter(|job| job.text.contains("【到期复查｜异步委派】"))
            .count()
    };
    let make_due = |inner: &Inner, id: &str| {
        let mut rec = task::load(&inner.data, id).unwrap();
        let mut due = rec.deferred.clone().unwrap();
        due.next_check_at_ms = now_ms().saturating_sub(1);
        rec.deferred = Some(due);
        task::save(&inner.data, &rec).unwrap();
    };

    // 第一次探测只建立基线，仍唤醒模型做首轮判断。
    make_due(&inner, &id);
    inner.finish_deferred_probe(id.clone(), Ok("{\"state\":\"running\",\"seq\":1}".into()));
    assert_eq!(count_jobs(&inner), 1, "首次探测无基线，须唤醒模型");
    let first = task::load(&inner.data, &id).unwrap().deferred.unwrap();
    assert_eq!(first.attempts, 1);
    assert!(first.probe_fingerprint.is_some());
    assert!(first.last_probe_at_ms.is_some());

    // 模拟该轮模型按同一 work_id 续约，探测基线和次数保留。
    inner.jobs.clear();
    inner
        .task_tool_local(crate::agent::tools::task::TaskToolRequest::Defer {
            task_id: id.clone(),
            deferred: Some(deferred_input("probe-work", 30, Some(6))),
            from: "smc".into(),
        })
        .unwrap();
    let saved = task::load(&inner.data, &id).unwrap().deferred.unwrap();
    assert_eq!(saved.probe_fingerprint, first.probe_fingerprint);
    assert_eq!(saved.attempts, 1);

    // 到点探测：回执与上次完全一致 -> 只顺延：不建 job、不占模型时间。
    make_due(&inner, &id);
    inner.finish_deferred_probe(id.clone(), Ok("{\"state\":\"running\",\"seq\":1}".into()));
    assert_eq!(count_jobs(&inner), 0, "指纹未变不能起模型");
    let skipped = task::load(&inner.data, &id).unwrap().deferred.unwrap();
    assert_eq!(skipped.attempts, 2);
    assert_eq!(skipped.probe_fingerprint, first.probe_fingerprint);
    assert!(skipped.next_check_at_ms > now_ms());
    assert_eq!(task::load(&inner.data, &id).unwrap().status, TaskStatus::Doing);

    // 回执变化 -> 同一张卡唤醒模型，指纹更新为新基线。
    make_due(&inner, &id);
    inner.finish_deferred_probe(id.clone(), Ok("{\"state\":\"idle\",\"seq\":2}".into()));
    assert_eq!(count_jobs(&inner), 1, "探测发现变化应唤醒模型");
    let changed = task::load(&inner.data, &id).unwrap().deferred.unwrap();
    assert_eq!(changed.attempts, 3);
    assert_ne!(changed.probe_fingerprint, first.probe_fingerprint);

    // 探测失败 fail-open：不把错误当无变化，仍交给模型复核。
    inner.jobs.clear();
    make_due(&inner, &id);
    inner.finish_deferred_probe(id.clone(), Err("tool timeout".into()));
    assert_eq!(count_jobs(&inner), 1, "探测失败不能静默跳过");
    assert_eq!(task::load(&inner.data, &id).unwrap().deferred.unwrap().attempts, 4);
    let _ = std::fs::remove_dir_all(&inner.data);
}

#[test]
fn transient_upstream_502_retries_same_task_twice_then_reports_error() {
    use crate::ledger::task;
    let mut inner = scratch_inner("transient-502-retry");
    let created = create(&mut inner, "改导出并验证", None);
    let task_id = created["task_id"].as_str().unwrap().to_string();
    let raw = "Rig loop 失败：ProviderResponseError: status 502 Bad Gateway: {\"error\":{\"message\":\"Upstream error\"}}";
    let mut job_id = task_id.clone();

    for attempt in 1..=2 {
        let job = inner.jobs.remove(&job_id).expect("待执行作业应在内存队列");
        inner.settle(job, Phase::Error, raw.into());
        let retries = task::read_log(&inner.data, &task_id)
            .into_iter()
            .filter(|line| line["event"] == "retry_transient")
            .count();
        assert_eq!(retries, attempt, "可恢复 502 应自动接续");
        let rec = task::load(&inner.data, &task_id).unwrap();
        assert!(rec.result.contains("自动重试"), "卡上保留进度并注明重试");
        let next = inner
            .jobs
            .keys()
            .find(|id| **id != job_id)
            .cloned()
            .expect("同一张卡应生成接续作业");
        assert_eq!(task::owner(&inner.data, &next).as_deref(), Some(task_id.as_str()));
        job_id = next;
    }

    let job = inner.jobs.remove(&job_id).expect("第二次重试作业应在队列");
    inner.settle(job, Phase::Error, raw.into());
    let retries = task::read_log(&inner.data, &task_id)
        .into_iter()
        .filter(|line| line["event"] == "retry_transient")
        .count();
    assert_eq!(retries, 2, "重试上限两次，不能无限烧");
    assert!(!task::read_log(&inner.data, &task_id).is_empty());
    let _ = std::fs::remove_dir_all(&inner.data);
}

#[test]
fn routine_unchanged_deferred_result_stays_out_of_room_but_changed_result_notifies() {
    use crate::ledger::task::{self, TaskStatus};
    for (current, expect_room, scheduled) in [
        ("未关闭仍是 9 条。", false, true),
        ("未关闭降到 8 条。", true, true),
        ("未关闭仍是 9 条。", true, false),
    ] {
        let mut inner = scratch_inner("routine-room-quiet");
        let created = create(&mut inner, "自动复查通知收敛", None);
        let id = created["task_id"].as_str().unwrap().to_string();
        let mut rec = task::load(&inner.data, &id).unwrap();
        rec.status = TaskStatus::Doing;
        rec.runner = "rumi".into();
        rec.source.from = "smc".into();
        rec.conclusion = "未关闭仍是 9 条。".into();
        if rec.jobs.is_empty() {
            rec.jobs.push(id.clone());
        }
        task::save(&inner.data, &rec).unwrap();
        inner
            .task_tool_local(crate::agent::tools::task::TaskToolRequest::Defer {
                task_id: id.clone(),
                deferred: Some(deferred_input("notice-work", 900, Some(5))),
                from: "smc".into(),
            })
            .unwrap();
        let before_room = inner.room.len();
        let job = inner.jobs.get_mut(&id).unwrap();
        job.host = "rumi".into();
        job.life = Life::Inflight;
        if scheduled {
            job.text = "【到期复查｜异步委派】\n本次只做自动复查。".into();
        }
        let result = format!(
            "本轮只读复核。\nRUMI_CONCLUSION {{\"text\":\"{current}\"}}"
        );
        inner.finish_inflight("rumi", &id, Phase::Done, result);
        let added_messages = inner.room.len().saturating_sub(before_room);
        if expect_room {
            assert!(added_messages >= 1, "结论变化或用户追问必须照常回应：{current} scheduled={scheduled}");
        } else {
            assert_eq!(added_messages, 0, "结论相同的例行复查不再发新进展：{current}");
            assert!(!inner.room.iter().any(|item| matches!(
                item,
                Hist::Prog { tag, .. } if tag == rumi_core::protocol::TAG_ROUTINE
            )), "例行结果只留在任务卡，不写房间历史");
        }
        let _ = std::fs::remove_dir_all(&inner.data);
    }
}

#[test]
fn task_defer_wire_request_round_trips_generic_deferred() {
    use crate::ledger::task::{self, TaskStatus};
    let mut inner = scratch_inner("deferred-wire");
    let created = create(&mut inner, "远程执行器登记异步复查", None);
    let id = created["task_id"].as_str().unwrap().to_string();
    let mut rec = task::load(&inner.data, &id).unwrap();
    rec.status = TaskStatus::Doing;
    rec.source.from = "smc".into();
    rec.runner = "rumi".into();
    task::save(&inner.data, &rec).unwrap();
    inner.jobs.clear();
    let deferred = json!({
        "work_id": "wire-work",
        "check_tool": "mcp_demo_get",
        "check_args": {"id": "wire-work"},
        "done_when": "状态变为 done",
        "result_hint": "取最终结果",
        "interval_sec": 20,
        "max_checks": 2,
        "on_blocked": "需要授权时回来"
    });
    assert!(inner.handle_workspace_request(
        "smc",
        Some("smc"),
        ClientMsg::TaskDefer {
            id: id.clone(),
            deferred: Some(deferred),
            clear: false,
            from: None,
        },
    ));
    let saved = task::load(&inner.data, &id).unwrap();
    let stored = saved.deferred.expect("wire defer saved");
    assert_eq!(stored.work_id, "wire-work");
    assert_eq!(stored.max_checks, 2);
    assert_eq!(saved.status, TaskStatus::Doing);
    assert!(inner.handle_workspace_request(
        "smc",
        Some("smc"),
        ClientMsg::TaskDefer {
            id: id.clone(),
            deferred: None,
            clear: true,
            from: None,
        },
    ));
    assert!(task::load(&inner.data, &id).unwrap().deferred.is_none());
    let _ = std::fs::remove_dir_all(&inner.data);
}

#[test]
fn waiting_deferred_card_is_not_requeued_as_lost_original_goal() {
    use crate::ledger::task::{self, TaskStatus};
    let mut inner = scratch_inner("deferred-not-lost");
    let created = create(&mut inner, "等待外部结果，不能被失联回收重派", None);
    let id = created["task_id"].as_str().unwrap().to_string();
    let mut rec = task::load(&inner.data, &id).unwrap();
    rec.status = TaskStatus::Doing;
    rec.runner = "rumi".into();
    rec.source.from = "smc".into();
    task::save(&inner.data, &rec).unwrap();
    inner.jobs.clear();
    inner
        .task_tool_local(crate::agent::tools::task::TaskToolRequest::Defer {
            task_id: id.clone(),
            deferred: Some(deferred_input("waiting-work", 900, Some(4))),
            from: "smc".into(),
        })
        .unwrap();
    let before = task::load(&inner.data, &id).unwrap();
    inner.reconcile_running_task_liveness(None, now_ms());
    let after = task::load(&inner.data, &id).unwrap();
    assert!(after.deferred.is_some(), "等待中的卡不能被当成失联单清掉复查");
    assert_eq!(after.status, TaskStatus::Doing);
    assert_eq!(after.jobs, before.jobs);
    assert!(inner.jobs.is_empty(), "等待中的卡不能重派原目标 job");
    let _ = std::fs::remove_dir_all(&inner.data);
}

#[test]
fn lost_deferred_check_job_waits_for_next_check_instead_of_requeueing_goal() {
    use crate::ledger::task::{self, TaskStatus};
    let mut inner = scratch_inner("deferred-check-lost");
    let created = create(&mut inner, "复查执行端失联也不重派原目标", None);
    let id = created["task_id"].as_str().unwrap().to_string();
    let mut rec = task::load(&inner.data, &id).unwrap();
    rec.status = TaskStatus::Doing;
    rec.runner = "rumi".into();
    rec.source.from = "smc".into();
    if rec.jobs.is_empty() {
        rec.jobs.push("previous-attempt".into());
    }
    task::save(&inner.data, &rec).unwrap();
    inner.jobs.clear();
    inner
        .task_tool_local(crate::agent::tools::task::TaskToolRequest::Defer {
            task_id: id.clone(),
            deferred: Some(deferred_input("lost-check", 900, Some(4))),
            from: "smc".into(),
        })
        .unwrap();
    let mut saved = task::load(&inner.data, &id).unwrap();
    let mut due = saved.deferred.clone().unwrap();
    due.next_check_at_ms = now_ms().saturating_sub(1);
    saved.deferred = Some(due);
    task::save(&inner.data, &saved).unwrap();
    assert!(inner.activate_deferred(now_ms()));
    let check_id = inner
        .jobs
        .values()
        .find(|job| job.text.contains("【到期复查｜异步委派】"))
        .expect("check job")
        .id
        .clone();
    let check = inner.jobs.get_mut(&check_id).unwrap();
    check.life = Life::Inflight;
    check.accepted_ms = 1;
    check.heartbeat_ms = 1;
    // 模拟复查 job 执行端长时间无心跳失联。
    inner.reconcile_running_task_liveness(None, now_ms() + 24 * 60 * 60 * 1000);
    assert!(!inner.jobs.contains_key(&check_id), "失联的复查 job 应被收走");
    let after = task::load(&inner.data, &id).unwrap();
    let deferred = after.deferred.expect("保留等待信息等待下次到期");
    assert_ne!(after.status, TaskStatus::Done, "复查中断不等同于任务已收尾");
    assert!(deferred.next_check_at_ms > now_ms());
    assert!(
        inner.jobs.is_empty(),
        "不能因复查 job 失联就按原目标重派一张普通续跑 job"
    );
    let _ = std::fs::remove_dir_all(&inner.data);
}

#[test]
fn deferred_card_stays_open_until_cleared_then_done_auto_finalizes() {
    use crate::ledger::task::{self, TaskStatus};
    let mut inner = scratch_inner("deferred-clear-finish");
    let created = create(&mut inner, "自动复查完成后清掉并自动收口", None);
    let id = created["task_id"].as_str().unwrap().to_string();
    let mut rec = task::load(&inner.data, &id).unwrap();
    rec.status = TaskStatus::Doing;
    rec.source.from = "smc".into();
    task::save(&inner.data, &rec).unwrap();
    let job = inner.jobs.get_mut(&id).unwrap();
    job.host = "rumi".into();
    job.life = Life::Inflight;

    inner
        .task_tool_local(crate::agent::tools::task::TaskToolRequest::Defer {
            task_id: id.clone(),
            deferred: Some(deferred_input("finish-work", 30, Some(3))),
            from: "smc".into(),
        })
        .unwrap();
    // 模型本轮收工但有异步复查未清：卡保持未完成，等待下一次到期检查。
    inner.finish_inflight("rumi", &id, Phase::Done, "本轮先停在这里，外部结果还没回来。".into());
    let waiting = task::load(&inner.data, &id).unwrap();
    assert!(waiting.deferred.is_some());
    assert_ne!(waiting.status, TaskStatus::Done, "有 deferred 时不能自动结案");

    // 拿到结果并清掉复查后再交付 done：自动收口仍走现有唯一结案路径。
    let created = create(&mut inner, "拿到结果后清掉复查并自动收口", None);
    let done_id = created["task_id"].as_str().unwrap().to_string();
    let mut rec = task::load(&inner.data, &done_id).unwrap();
    rec.status = TaskStatus::Doing;
    rec.source.from = "smc".into();
    task::save(&inner.data, &rec).unwrap();
    let job = inner.jobs.get_mut(&done_id).unwrap();
    job.host = "rumi".into();
    job.life = Life::Inflight;
    inner
        .task_tool_local(crate::agent::tools::task::TaskToolRequest::Defer {
            task_id: done_id.clone(),
            deferred: Some(deferred_input("finish-work-2", 30, Some(3))),
            from: "smc".into(),
        })
        .unwrap();
    inner
        .task_tool_local(crate::agent::tools::task::TaskToolRequest::Defer {
            task_id: done_id.clone(),
            deferred: None,
            from: "smc".into(),
        })
        .unwrap();
    assert!(task::load(&inner.data, &done_id).unwrap().deferred.is_none());
    inner.finish_inflight(
        "rumi",
        &done_id,
        Phase::Done,
        "外部结果已取回并核对，交付完成。\nRUMI_SELFCHECK {\"tests_passed\":1,\"commit\":\"abc1234\",\"command\":\"cargo test --locked --lib\"}".into(),
    );
    let done = task::load(&inner.data, &done_id).unwrap();
    assert_eq!(done.status, TaskStatus::Done);
    assert!(done.deferred.is_none());
    let log = std::fs::read_to_string(inner.data.join("log/task").join(format!("{done_id}.log"))).unwrap();
    assert!(log.contains("finalize:done"), "{log}");
    let _ = std::fs::remove_dir_all(&inner.data);
}

/// 连上来的客户端 outbox 里现在有哪些帧（测试用）。
fn frames_of(out: &Outbox) -> Vec<rumi_core::protocol::ServerMsg> {
    out.inner
        .lock()
        .unwrap()
        .q
        .iter()
        .map(|item| serde_json::from_slice(&item.frame[4..]).unwrap())
        .collect()
}

/// 来源连接断开时终态留在持久待送达表；重连后只补送一帧并销账，
/// 同一终态再触发或再重连都不重复投递。
#[tokio::test]
async fn origin_terminal_kept_while_disconnected_and_redelivered_once() {
    let mut inner = scratch_inner("origin-terminal-disconnect");
    inner.scheduling = false;
    let sender = Outbox::new();
    inner.clients.insert("smc".into(), sender.clone());
    inner.on_client("smc", room_ask("chat-origin-1", "@rumi 帮我看下导出的字段"));
    let job_id = inner
        .jobs
        .values()
        .find(|job| job.submission_id == "chat-origin-1")
        .expect("对话应已起一轮")
        .id
        .clone();
    // 来源连接断开（用户关了终端），后台这一轮随后才收口。
    inner.drop_peer("smc", None);
    assert!(inner.clients.is_empty());
    inner.finish_inflight(
        HUB_CHAT_HOST,
        &job_id,
        Phase::Done,
        "查清了：字段在导出第二列。".into(),
    );
    let pending = super::super::origin_delivery::pending_for(&inner.data, "smc");
    assert_eq!(pending.len(), 1, "断线期间的终态应留在持久待送达表");
    assert_eq!(pending[0].job_id, job_id);
    assert_eq!(pending[0].phase, Phase::Done);
    // 同一终态再触发：幂等键去重，不落第二份。
    let msg = pending[0].to_msg();
    inner.record_origin_terminal(&msg);
    assert_eq!(super::super::origin_delivery::pending_count(&inner.data), 1);

    // 重连：deliver_ok 发完房间历史后补送这一帧终态，只补一次，送达即销账。
    let tx = Outbox::new();
    inner
        .join_primary(
            &tx,
            "smc",
            "",
            "",
            rumi_core::protocol::ClientKind::Desktop,
            false,
            false,
        )
        .unwrap();
    let restored: Vec<_> = frames_of(&tx)
        .into_iter()
        .filter(|frame| {
            matches!(
                frame,
                rumi_core::protocol::ServerMsg::Prog { job_id: id, phase: Phase::Done, .. }
                    if id == &job_id
            )
        })
        .collect();
    assert_eq!(restored.len(), 1, "补送的终态只应有一帧");
    assert_eq!(
        super::super::origin_delivery::pending_count(&inner.data),
        0,
        "送达后应销账"
    );

    // 已销账的同一终态再触发、再重连：都不再送第二遍。
    inner.record_origin_terminal(&msg);
    assert_eq!(super::super::origin_delivery::pending_count(&inner.data), 0);
    let again = Outbox::new();
    inner
        .join_primary(
            &again,
            "smc",
            "",
            "",
            rumi_core::protocol::ClientKind::Desktop,
            false,
            false,
        )
        .unwrap();
    let duplicate: Vec<_> = frames_of(&again)
        .into_iter()
        .filter(|frame| {
            matches!(
                frame,
                rumi_core::protocol::ServerMsg::Prog { job_id: id, phase: Phase::Done, .. }
                    if id == &job_id
            )
        })
        .collect();
    assert!(duplicate.is_empty(), "重复投递应被幂等去重");
    std::fs::remove_dir_all(&inner.data).unwrap();
}

/// 待送达记录在磁盘上：Hub 重启后重连照旧补送；幂等键按来源会话/卡，
/// 同一张卡同一句终态换个 job id 再触发也只留一份。
#[test]
fn origin_terminal_survives_restart_and_dedupes_by_card() {
    let mut first = scratch_inner("origin-terminal-restart");
    let data = first.data.clone();
    let terminal = |job_id: &str| rumi_core::protocol::ServerMsg::Prog {
        job_id: job_id.into(),
        scope: rumi_core::protocol::Scope::Room,
        asker: "smc".into(),
        runner: RUMI.into(),
        phase: Phase::Done,
        text: "卡上的结论：已改完并验证。".into(),
        ts: 100,
        details: None,
        tag: rumi_core::protocol::TAG_RESULT.into(),
        task_id: "card-9".into(),
    };
    first.record_origin_terminal(&terminal("job-a"));
    first.record_origin_terminal(&terminal("job-b"));
    let pending = super::super::origin_delivery::pending_for(&data, "smc");
    assert_eq!(pending.len(), 1, "同一来源会话/卡的同一句终态应幂等去重");
    assert_eq!(pending[0].card_id, "card-9");
    drop(first);

    let mut restarted = scratch_inner_at(data.clone());
    let tx = Outbox::new();
    restarted
        .join_primary(
            &tx,
            "smc",
            "",
            "",
            rumi_core::protocol::ClientKind::Desktop,
            false,
            false,
        )
        .unwrap();
    assert!(
        frames_of(&tx).iter().any(|frame| matches!(
            frame,
            rumi_core::protocol::ServerMsg::Prog { job_id, phase: Phase::Done, text, task_id, .. }
                if job_id == "job-a" && text.contains("已改完并验证") && task_id == "card-9"
        )),
        "重启后重连应补送断线期间留下的终态"
    );
    assert_eq!(super::super::origin_delivery::pending_count(&data), 0);
    std::fs::remove_dir_all(&data).unwrap();
}

#[test]
fn agent_driver_persists_on_task_and_is_reused_for_deferred_wake() {
    use crate::ledger::task::{self, TaskStatus};
    let mut inner = scratch_inner("agent-driver-persist");
    let receipt = inner
        .task_tool_local(crate::agent::tools::task::TaskToolRequest::Create {
            text: "分析并修改 Rumi 架构：交付 patch，按测试验收".into(),
            runner: "rumi".into(),
            priority: 0,
            resources: Vec::new(),
            depends_on: Vec::new(),
            from: "smc".into(),
            dispatch: test_dispatch(),
            agent_driver: Some(rumi_core::protocol::AgentDriverSpec {
                name: "dsh".into(),
                cwd: "/tmp/rumi-driver-worktree".into(),
            }),
            origin: Default::default(),
            decision_scope: String::new(),
        })
        .expect("create");
    let id = receipt["task_id"].as_str().unwrap().to_string();
    let rec = task::load(&inner.data, &id).unwrap();
    assert_eq!(rec.agent_driver.as_ref().unwrap().name, "dsh");
    assert_eq!(rec.agent_driver.as_ref().unwrap().cwd, "/tmp/rumi-driver-worktree");
    assert_eq!(inner.jobs[&id].agent_driver.as_ref().unwrap().name, "dsh");

    let mut rec = rec;
    rec.status = TaskStatus::Doing;
    rec.runner = "rumi".into();
    if rec.jobs.is_empty() {
        rec.jobs.push(id.clone());
    }
    task::save(&inner.data, &rec).unwrap();
    inner.jobs.clear();
    inner
        .task_tool_local(crate::agent::tools::task::TaskToolRequest::Defer {
            task_id: id.clone(),
            deferred: Some(deferred_input("driver-check", 30, Some(2))),
            from: "smc".into(),
        })
        .unwrap();
    let mut due = task::load(&inner.data, &id).unwrap();
    let mut deferred = due.deferred.clone().unwrap();
    deferred.next_check_at_ms = now_ms().saturating_sub(1);
    due.deferred = Some(deferred);
    task::save(&inner.data, &due).unwrap();
    assert!(inner.activate_deferred(now_ms()));
    let check = inner
        .jobs
        .values()
        .find(|job| job.text.contains("【到期复查｜异步委派】"))
        .expect("deferred check job");
    assert_eq!(check.agent_driver.as_ref().unwrap().name, "dsh");
    assert_eq!(check.agent_driver.as_ref().unwrap().cwd, "/tmp/rumi-driver-worktree");
    let _ = std::fs::remove_dir_all(&inner.data);
}
