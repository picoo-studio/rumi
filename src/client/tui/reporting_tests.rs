use super::*;
use rumi_core::client::{Client, Join};
use std::path::PathBuf;

struct Fixture {
    dir: PathBuf,
    voice: String,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        llm::drop_voice(&self.voice);
        llm::stop_bin(&self.dir.join("copilot.js"));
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn short_chat_has_no_intermediate_reports() {
    tokio::time::timeout(Duration::from_secs(20), reporting_case("short"))
        .await
        .expect("short_chat 测试超时");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn short_tool_task_has_changes_but_no_intermediate_reports() {
    tokio::time::timeout(Duration::from_secs(20), reporting_case("short-tools"))
        .await
        .expect("short_tool_task 测试超时");
}

async fn reporting_case(entry: &str) {
    let fixture = Fixture {
        dir: std::env::current_dir().unwrap().join(format!(
            ".rumi-reporting-test-{}",
            rumi_core::protocol::nid()
        )),
        voice: format!("report-{}", rumi_core::protocol::nid()),
    };
    std::fs::create_dir_all(&fixture.dir).unwrap();
    std::fs::write(fixture.dir.join("input.txt"), "本地测试输入").unwrap();
    let final_text = "已完成：核对本地输入。\n验证通过。".to_string();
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
    event("assistant.message", {content:FINAL_TEXT});
    event("session.idle", {});
  }, 0);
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
    // 普通对话已改为 hub 本机执行，不再向 runner 派发 Job。
    // 本测试检验的是客户端 drive/finish 的汇报行为，因此改为显式任务。
    room.assign("核对本地输入", "observer", Some("mac".into()), None)
        .await
        .unwrap();
    let job = tokio::time::timeout(Duration::from_secs(8), async {
        loop {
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
                    execution_device: "fictional-studio".into(),
                    execution_role: "tui".into(),
                };
            }
        }
    })
    .await
    .expect("runner 未在时限内收到 Job");
    loop {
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
        let (result, gateway_diag) =
            drive(&net, &job, opts, cancel, true, false, &voice, None).await;
        finish_with_diag(&net, &job, result, gateway_diag).await;
    });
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
    let sent = sent.lock().unwrap();
    let execution: Vec<rumi_core::protocol::ExecutionState> = sent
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
    assert!(execution.contains(&rumi_core::protocol::ExecutionState::Running));
    if entry != "short" {
        assert!(
            execution
                .iter()
                .any(|state| matches!(state, rumi_core::protocol::ExecutionState::ToolWait { .. })),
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
    {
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
