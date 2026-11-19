use super::*;
use rumi_core::client::{Client, Join};
use std::path::PathBuf;

#[test]
fn tool_status_keeps_the_plan_and_a_new_plan_replaces_it() {
    let single = work_status("", "接下来：核对 templates");
    assert!(work_status(&single, "读取文件 prompt.rs").contains("接下来：核对 templates"));
    let plan = work_status(
        "",
        "当前：监听 TV 列表请求\n接下来：核对 templates\n接下来：复验列表",
    );
    let status = work_status(&plan, "读取文件 prompt.rs");
    assert_eq!(
        status,
        "当前：读取 prompt.rs\n接下来：核对 templates\n接下来：复验列表"
    );
    assert_eq!(
        work_status(&status, "当前：已拿到响应\n接下来：复验列表"),
        "当前：已拿到响应\n接下来：复验列表"
    );
}

struct Fixture {
    dir: PathBuf,
    voice: String,
    http: Option<tokio::task::JoinHandle<std::io::Result<()>>>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        copilot::drop_voice(&self.voice);
        copilot::stop_bin(&self.dir.join("copilot.js"));
        if let Some(http) = &self.http {
            http.abort();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn recv(client: &mut Client) -> ServerMsg {
    tokio::time::timeout(Duration::from_secs(20), client.recv())
        .await
        .expect("房间事件超时")
        .expect("连接已关闭")
        .expect("协议错误")
}

#[tokio::test]
async fn task_area_chat_finishes_while_work_waits_and_plan_uses_real_rpc() {
    let fixture = Fixture {
        dir: std::env::current_dir()
            .unwrap()
            .join(format!(".rumi-task-test-{}", crate::protocol::nid())),
        voice: format!("task-{}", crate::protocol::nid()),
        http: None,
    };
    std::fs::create_dir_all(&fixture.dir).unwrap();
    let bin = fixture.dir.join("copilot.js");
    std::fs::write(
        &bin,
        r#"#!/usr/bin/env node
const fs = require("fs");
let buf = Buffer.alloc(0), sid, chat = false;
function emit(msg) {
  const body = Buffer.from(JSON.stringify(msg));
  fs.writeSync(1, `Content-Length: ${body.length}\r\n\r\n`);
  fs.writeSync(1, body);
}
function event(type, data) {
  emit({jsonrpc:"2.0",method:"session.event",params:{sessionId:sid,event:{type,data}}});
}
function finish(text) {
  event("assistant.message", {content:text});
  event("session.idle", {});
}
function onMsg(msg) {
  if (msg.id === undefined) return;
  let result = {};
  if (msg.method === "ping") result = {message:"pong: rumi",protocolVersion:3};
  if (msg.method === "session.create") {
    sid = msg.params.sessionId;
    chat = Array.isArray(msg.params.availableTools) && msg.params.availableTools.length === 0;
    if (chat && msg.params.tools !== undefined) throw Error("chat advertised tools");
    result = {sessionId:sid};
  }
  emit({jsonrpc:"2.0",id:msg.id,result});
  if (msg.method === "session.send") {
    if (chat) return finish("chat-done");
    event("external_tool.requested", {requestId:"plan",toolName:"rumi_plan",
      arguments:{items:[{id:"check",title:"Verify current slice",status:"in_progress"}]}});
  }
  if (msg.method === "session.tools.handlePendingToolCall") {
    if (msg.params.result.resultType !== "success") throw Error("plan rejected");
    const timer = setInterval(() => {
      if (fs.existsSync("release")) { clearInterval(timer); finish("work-done"); }
    }, 10);
  }
}
process.stdin.on("data", chunk => {
  buf = Buffer.concat([buf,chunk]);
  while (true) {
    const sep = buf.indexOf("\r\n\r\n");
    if (sep < 0) return;
    const n = Number(/content-length:\s*(\d+)/i.exec(buf.subarray(0,sep).toString())[1]);
    if (buf.length < sep + 4 + n) return;
    const msg = JSON.parse(buf.subarray(sep+4,sep+4+n).toString());
    buf = buf.subarray(sep+4+n); onMsg(msg);
  }
});
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let (events, mut rx) = mpsc::channel(32);
    let (_cancel, cancel) = watch::channel(false);
    let work_opts = packed(
        bin.clone(),
        fixture.dir.clone(),
        "work".into(),
        "plain",
        None,
    );
    let mut extra_fixtures = Vec::new();
    let mut extra_work = Vec::new();
    for index in 0..2 {
        let dir = fixture.dir.join(format!("worker-{index}"));
        std::fs::create_dir_all(&dir).unwrap();
        let voice = format!("{}-{index}", fixture.voice);
        let guard = Fixture {
            dir: dir.clone(),
            voice: voice.clone(),
            http: None,
        };
        let opts = packed(bin.clone(), dir, "work".into(), "plain", None);
        let (events, mut rx) = mpsc::channel(32);
        let (cancel, cancelled) = watch::channel(false);
        let work =
            tokio::spawn(async move { copilot::run_voice(&voice, opts, events, cancelled).await });
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if matches!(rx.recv().await, Some(Ev::Plan(_))) {
                    break;
                }
            }
        })
        .await
        .expect("background task did not start");
        extra_fixtures.push(guard);
        extra_work.push((work, cancel));
    }
    let voice = fixture.voice.clone();
    let work =
        tokio::spawn(async move { copilot::run_voice(&voice, work_opts, events, cancel).await });
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(Ev::Plan(update)) = rx.recv().await {
                assert_eq!(update.items[0].title, "Verify current slice");
                break;
            }
        }
    })
    .await
    .expect("structured plan did not traverse the SDK callback");
    assert!(!work.is_finished());
    // All three task engines are waiting on a tool. Follow-ups still finish in
    // the independent foreground engine, including ambiguous stop/change text.
    for (gen, text) in ["好了没", "改成另一个", "停"].iter().enumerate() {
        let mut req = super::tests::job(text);
        req.rumi = true;
        req.edit = true;
        req.foreground = true;
        req.duty = crate::agent::prompt::DEFAULT_AGENT.into();
        let (net, mut messages) = mpsc::channel(32);
        let (notes, mut idle) = mpsc::unbounded_channel();
        let _front = start_side(
            req,
            net,
            notes,
            &bin,
            &fixture.dir,
            Arc::default(),
            gen as u64,
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(ClientMsg::Prog {
                    phase: Phase::Done,
                    text,
                    ..
                }) = messages.recv().await
                {
                    assert_eq!(crate::agent::job_loop::public_text(&text), "chat-done");
                    break;
                }
            }
        })
        .await
        .expect("foreground blocked behind background tasks");
        assert!(matches!(idle.recv().await, Some(Note::SideIdle(_))));
        assert!(!work.is_finished(), "follow-up stopped the first task");
        for (running, cancel) in &extra_work {
            assert!(
                !running.is_finished(),
                "follow-up stopped a background task"
            );
            assert!(
                !*cancel.borrow(),
                "foreground changed a background cancellation channel"
            );
        }
    }
    let chat_opts = packed(bin, fixture.dir.clone(), "chat".into(), "chat", None);
    let (events, _rx) = mpsc::channel(32);
    let (_cancel, cancel) = watch::channel(false);
    let reply = tokio::time::timeout(
        Duration::from_secs(5),
        copilot::run_voice(&fixture.voice, chat_opts, events, cancel),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(crate::agent::job_loop::public_text(&reply), "chat-done");
    assert!(!work.is_finished(), "chat must not end the working task");
    std::fs::write(fixture.dir.join("release"), "").unwrap();
    for guard in &extra_fixtures {
        std::fs::write(guard.dir.join("release"), "").unwrap();
    }
    for (work, _cancel) in extra_work {
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), work)
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            "work-done"
        );
    }
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), work)
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        "work-done"
    );
}

#[tokio::test]
async fn long_task_reports_opening_real_prog_and_full_result_over_tcp() {
    reporting_case("mention").await;
}

#[tokio::test]
async fn send_defaults_report_the_same_long_task() {
    if !crate::test_util::isolated(
        "client::tui::reporting_tests::send_defaults_report_the_same_long_task",
    ) {
        return;
    }
    reporting_case("send").await;
}

#[tokio::test]
async fn http_loop_reports_the_same_long_task() {
    reporting_case("http").await;
}

#[tokio::test]
async fn short_chat_has_no_intermediate_reports() {
    reporting_case("short").await;
}

#[tokio::test]
async fn short_tool_task_has_changes_but_no_intermediate_reports() {
    reporting_case("short-tools").await;
}

#[tokio::test]
async fn private_long_task_never_leaks_reports_or_changes_to_room() {
    reporting_case("private").await;
}

async fn reporting_case(entry: &str) {
    let short = matches!(entry, "short" | "short-tools");
    let mut fixture = Fixture {
        dir: std::env::current_dir()
            .unwrap()
            .join(format!(".rumi-reporting-test-{}", crate::protocol::nid())),
        voice: format!("report-{}", crate::protocol::nid()),
        http: None,
    };
    std::fs::create_dir_all(&fixture.dir).unwrap();
    std::fs::write(fixture.dir.join("input.txt"), "本地测试输入").unwrap();
    let final_text = format!(
        "已完成：核对本地输入。\n验证通过。\n{}",
        "完整结果".repeat(100)
    );
    let bin = fixture.dir.join("copilot.js");
    let script = r#"#!/usr/bin/env node
const fs = require("fs");
let buf = Buffer.alloc(0), sid;
function emit(msg) {
  const body = Buffer.from(JSON.stringify(msg));
  fs.writeSync(1, `Content-Length: ${body.length}\r\n\r\n`);
  fs.writeSync(1, body);
}
function event(type, data) {
  emit({jsonrpc:"2.0", method:"session.event", params:{sessionId:sid, event:{type, data}}});
}
function onMsg(msg) {
  if (msg.id === undefined) return;
  let result = {success:true};
  if (msg.method === "ping") result = {message:"pong: rumi", protocolVersion:3};
  if (msg.method === "session.create") {
    sid = msg.params.sessionId;
    result = {sessionId:sid};
  }
  emit({jsonrpc:"2.0", id:msg.id, result});
  if (msg.method !== "session.send") return;
  event("assistant.turn_start", {});
  if (SHORT) {
    event("assistant.message", {content:FINAL_TEXT});
    event("session.idle", {});
    return;
  }
  event("assistant.reasoning", {content:"HIDDEN_REASONING"});
  event("tool.execution_start", {toolCallId:"read", toolName:"view", arguments:{path:"input.txt", description:"PRIVATE_ARGUMENT"}});
  event("tool.execution_progress", {toolCallId:"read", progressMessage:"PRIVATE_OUTPUT"});
  setTimeout(() => {
    const text = fs.readFileSync("input.txt", "utf8");
    if (text !== "本地测试输入") throw Error("本地输入不符");
    event("tool.execution_complete", {toolCallId:"read", success:true});
    event("assistant.message", {content:"当前：已核对本地输入\n接下来：写入结果\n接下来：语法检查"});
    event("tool.execution_start", {toolCallId:"todo", toolName:"sql", arguments:{query:"UPDATE todos SET status = 'done'"}});
    event("tool.execution_complete", {toolCallId:"todo", success:true});
    event("tool.execution_start", {toolCallId:"edit", toolName:"create", arguments:{path:"result.js"}});
    fs.writeFileSync("result.js", "module.exports = 42;\n");
    event("tool.execution_complete", {toolCallId:"edit", success:true});
    event("tool.execution_start", {toolCallId:"check", toolName:"bash", arguments:{command:"node --check result.js", description:"PRIVATE_ARGUMENT"}});
    const checked = require("child_process").spawnSync(process.execPath, ["--check", "result.js"]);
    event("tool.execution_complete", {toolCallId:"check", success:checked.status === 0, shellExecution:{exitCode:checked.status}, result:{content:"PRIVATE_OUTPUT"}});
    // 重复的公开结论、工具状态与原始日志不得刷屏。
    event("assistant.message", {content:"当前：语法检查通过\n接下来：整理验收结果"});
    event("tool.execution_start", {toolCallId:"repeat", toolName:"view"});
    event("tool.execution_complete", {toolCallId:"repeat", success:true});
    fs.writeFileSync("ready", "");
    if (SHORT_TOOLS) {
      event("assistant.message", {content:FINAL_TEXT});
      event("session.idle", {});
      return;
    }
    const wait = setInterval(() => {
      if (!fs.existsSync("finish")) return;
      clearInterval(wait);
      event("tool.execution_complete", {});
      event("assistant.message", {content:FINAL_TEXT});
      event("session.idle", {});
    }, 20);
  }, SHORT_TOOLS ? 0 : 3500);
}
process.stdin.on("data", chunk => {
  buf = Buffer.concat([buf, chunk]);
  for (;;) {
    const sep = buf.indexOf("\r\n\r\n");
    if (sep < 0) break;
    const n = Number(/content-length:\s*(\d+)/i.exec(buf.subarray(0, sep).toString())[1]);
    const start = sep + 4;
    if (buf.length < start + n) break;
    const msg = JSON.parse(buf.subarray(start, start + n).toString());
    buf = buf.subarray(start + n);
    onMsg(msg);
  }
});
process.stdin.on("end", () => process.exit(0));
"#;
    std::fs::write(
        &bin,
        script
            .replace(
                "FINAL_TEXT",
                &serde_json::to_string(&format!(
                    "{final_text}\nRUMI_LOOP {{\"decision\":\"done\",\"kind\":\"task\"}}"
                ))
                .unwrap(),
            )
            .replace(
                "SHORT_TOOLS",
                if entry == "short-tools" {
                    "true"
                } else {
                    "false"
                },
            )
            .replace("SHORT", if entry == "short" { "true" } else { "false" }),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let hub = crate::hub::start_hub("127.0.0.1", 0, String::new(), fixture.dir.join("data"))
        .await
        .unwrap();
    let mut runner = Client::connect("127.0.0.1", hub.addr.port()).await.unwrap();
    runner
        .join(Join {
            agent: true,
            ..Join::chat("mac", "")
        })
        .await
        .unwrap();
    while !matches!(recv(&mut runner).await, ServerMsg::Ok { .. }) {}
    let mut room = Client::connect_chat("127.0.0.1", hub.addr.port(), "observer", "")
        .await
        .unwrap();
    while !matches!(recv(&mut room).await, ServerMsg::Ok { .. }) {}
    let mut outsider = Client::connect_chat("127.0.0.1", hub.addr.port(), "outsider", "")
        .await
        .unwrap();
    while !matches!(recv(&mut outsider).await, ServerMsg::Ok { .. }) {}
    let mut dispatch = None;
    match entry {
        // 与 TUI 的 @ 路由相同：保留原话，显式携带 ask 和 runner。
        "mention" => room
            .say_to("@mac 核对本地输入", true, Some("mac".into()))
            .await
            .unwrap(),
        "short" | "short-tools" => room
            .say_to("核对本地输入", true, Some("mac".into()))
            .await
            .unwrap(),
        "private" => room.dm("mac", "核对本地输入", true).await.unwrap(),
        "send" => {
            let args = vec![
                "--host".into(),
                "127.0.0.1".into(),
                "--port".into(),
                hub.addr.port().to_string(),
                "--data".into(),
                fixture.dir.join("data").display().to_string(),
                "--to".into(),
                "mac".into(),
                "核对本地输入".into(),
            ];
            dispatch = Some(tokio::spawn(async move {
                assert_eq!(crate::client::send::entry(&args).await, 0);
            }));
        }
        "http" => {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            drop(listener);
            fixture.http = Some(tokio::spawn(crate::client::http::serve(
                addr,
                String::new(),
                hub.addr,
                Vec::new(),
            )));
            let mut socket = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Ok(socket) = tokio::net::TcpStream::connect(addr).await {
                        break socket;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("HTTP 未启动");
            let body = r#"{"text":"核对本地输入","runner":"mac","wait":true,"loop":true}"#;
            socket.write_all(format!(
                "POST /assign HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()
            ).as_bytes()).await.unwrap();
            dispatch = Some(tokio::spawn(async move {
                let mut reply = String::new();
                socket.read_to_string(&mut reply).await.unwrap();
                assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
                assert!(reply.contains("\"status\":\"done\""), "{reply}");
            }));
        }
        _ => unreachable!(),
    }
    let job = loop {
        if let ServerMsg::Job {
            job_id,
            scope,
            asker,
            to,
            text,
            mcp_config,
            images,
            transcript,
            edit,
            rumi,
            review,
            voice,
            prior,
            duty,
            chat,
            task,
            foreground,
        } = recv(&mut runner).await
        {
            break JobReq {
                job_id,
                runner: "mac".into(),
                scope,
                asker,
                to,
                text,
                mcp_config,
                images,
                transcript,
                edit,
                rumi,
                review,
                voice,
                prior,
                duty,
                chat,
                task,
                foreground,
                reissue: false,
                context_state: None,
            };
        }
    };
    while entry != "private" {
        match recv(&mut room).await {
            ServerMsg::Prog {
                phase: Phase::Thinking,
                ..
            } => break,
            ServerMsg::Prog {
                phase: Phase::Done | Phase::Error,
                ..
            } => panic!("开场前已结束"),
            _ => {}
        }
    }
    let (net, mut outgoing) = mpsc::channel::<ClientMsg>(32);
    let sent = Arc::new(Mutex::new(Vec::new()));
    let observed = sent.clone();
    let relay = tokio::spawn(async move {
        while let Some(msg) = outgoing.recv().await {
            observed.lock().unwrap().push(msg.clone());
            runner.send(msg).await.unwrap();
        }
        runner
    });
    let job_id = job.job_id.clone();
    let opts = packed(
        bin,
        fixture.dir.clone(),
        "核对本地输入".into(),
        "test",
        None,
    );
    let voice = fixture.voice.clone();
    let (_cancel, cancel) = watch::channel(false);
    let work = tokio::spawn(async move {
        let result = drive(&net, &job, opts, cancel, true, false, &voice, None).await;
        finish(&net, &job, result).await;
    });
    let mut notes = Vec::new();
    while !short && entry != "private" {
        match recv(&mut room).await {
            ServerMsg::Prog {
                phase: Phase::Note,
                text,
                ..
            } => {
                let ready = text.contains("接下来：整理验收结果");
                notes.push(text);
                if ready {
                    break;
                }
            }
            ServerMsg::Sys { text, .. } if text.starts_with("从 mac 收到：") => {
                panic!("过程不应进入会话：{text}")
            }
            ServerMsg::Prog {
                phase: Phase::Done | Phase::Error,
                ..
            } => panic!("里程碑前已结束"),
            _ => {}
        }
    }
    if !short {
        assert!(!work.is_finished(), "过程必须在运行中可见");
        if entry == "private" {
            tokio::time::timeout(Duration::from_secs(10), async {
                while !fixture.dir.join("ready").exists() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("私信任务未推进");
        } else {
            assert!(
                notes.iter().any(|text| text.contains("接下来：语法检查")),
                "{notes:?}"
            );
        }
        std::fs::write(fixture.dir.join("finish"), "").unwrap();
    }
    loop {
        match recv(&mut room).await {
            ServerMsg::Prog {
                job_id: id,
                phase: Phase::Done,
                text,
                ..
            } if id == job_id => {
                if entry == "short" {
                    assert_eq!(text, final_text, "完整多行结果不得截断");
                } else {
                    assert_eq!(text, final_text);
                    assert_eq!(
                        std::fs::read_to_string(fixture.dir.join("result.js")).unwrap(),
                        "module.exports = 42;\n"
                    );
                }
                break;
            }
            ServerMsg::Prog {
                phase: Phase::Error,
                text,
                ..
            } => panic!("任务失败：{text}"),
            _ => {}
        }
    }
    work.await.unwrap();
    let _runner = relay.await.unwrap();
    if let Some(dispatch) = dispatch {
        dispatch.await.unwrap();
    }
    let sent = sent.lock().unwrap();
    let execution: Vec<crate::protocol::ExecutionState> = sent
        .iter()
        .filter_map(|msg| match msg {
            ClientMsg::Prog {
                phase: Phase::Pulse,
                text,
                ..
            } => Some(serde_json::from_str(text).expect("structured execution pulse")),
            _ => None,
        })
        .collect();
    assert!(execution.contains(&crate::protocol::ExecutionState::Running));
    if entry != "short" {
        assert!(
            execution
                .iter()
                .any(|state| matches!(state, crate::protocol::ExecutionState::ToolWait { .. })),
            "real tool events did not reach the hub channel"
        );
    }
    if entry == "short" {
        assert!(sent.iter().all(|m| !matches!(
            m,
            ClientMsg::Prog {
                phase: Phase::Note,
                ..
            }
        )));
    }
    for msg in sent.iter() {
        let public = serde_json::to_string(msg).unwrap();
        for hidden in ["HIDDEN_REASONING", "PRIVATE_ARGUMENT", "PRIVATE_OUTPUT"] {
            assert!(!public.contains(hidden), "{public}");
        }
    }
    drop(sent);
    if entry == "private" {
        while let Ok(Some(Ok(msg))) =
            tokio::time::timeout(Duration::from_millis(100), outsider.recv()).await
        {
            let public = serde_json::to_string(&msg).unwrap();
            for private in [
                "核对本地输入",
                "result.js",
                "Changes",
                "读取文件",
                "待办同步",
            ] {
                assert!(!public.contains(private), "私信泄露：{public}");
            }
            assert!(!matches!(
                msg,
                ServerMsg::Prog {
                    scope: Scope::Dm,
                    ..
                }
            ));
        }
    } else {
        let mut replay = Client::connect_chat("127.0.0.1", hub.addr.port(), "replay", "")
            .await
            .unwrap();
        let history = loop {
            if let ServerMsg::Ok { room, .. } = recv(&mut replay).await {
                break room;
            }
        };
        assert!(!history.iter().any(|h| matches!(h,
            Hist::Sys { text, .. } if text.starts_with("从 mac 收到：开始处理：")
        )));
        for note in notes {
            assert!(!history
                .iter()
                .any(|h| matches!(h, Hist::Sys { text, .. } if text == &note)));
        }
        assert!(history.iter().any(|h| matches!(h,
            Hist::Prog { phase: Phase::Done, text, .. } if text.starts_with(&final_text)
        )));
        assert!(history.iter().all(|h| !matches!(
            h,
            Hist::Prog {
                phase: Phase::Note | Phase::Pulse,
                ..
            }
        )));
    }
    hub.shutdown().await;
}
