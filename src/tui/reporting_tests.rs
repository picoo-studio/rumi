use super::*;
use rumi_core::client::{Client, Join};
use std::path::PathBuf;

struct Fixture {
    dir: PathBuf,
    voice: String,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        copilot::drop_voice(&self.voice);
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
async fn long_task_reports_opening_real_prog_and_full_result_over_tcp() {
    let fixture = Fixture {
        dir: std::env::current_dir()
            .unwrap()
            .join(format!(".rumi-reporting-test-{}", crate::protocol::nid())),
        voice: format!("report-{}", crate::protocol::nid()),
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
  event("tool.execution_start", {toolName:"view"});
  setTimeout(() => {
    const text = fs.readFileSync("input.txt", "utf8");
    if (text !== "本地测试输入") throw Error("本地输入不符");
    event("tool.execution_complete", {});
    event("assistant.message", {content:"已核对本地输入，沿用现有通道"});
    event("tool.execution_start", {toolName:"view"});
    const wait = setInterval(() => {
      if (!fs.existsSync("finish")) return;
      clearInterval(wait);
      event("tool.execution_complete", {});
      event("assistant.message", {content:FINAL_TEXT});
      event("session.idle", {});
    }, 20);
  }, 11000);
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
        script.replace("FINAL_TEXT", &serde_json::to_string(&final_text).unwrap()),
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
    room.say_to("核对本地输入", true, Some("mac".into()))
        .await
        .unwrap();
    let job = loop {
        if let ServerMsg::Job {
            job_id,
            scope,
            asker,
            to,
            text,
            images,
            transcript,
            edit,
            rumi,
            voice,
            prior,
            duty,
        } = recv(&mut runner).await
        {
            break JobReq {
                job_id,
                scope,
                asker,
                to,
                text,
                images,
                transcript,
                edit,
                rumi,
                voice,
                prior,
                duty,
                reissue: false,
            };
        }
    };
    loop {
        match recv(&mut room).await {
            ServerMsg::Sys { text, .. } if text == "从 mac 收到：开始处理：核对本地输入" => {
                break
            }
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
    loop {
        match recv(&mut room).await {
            ServerMsg::Sys { text, .. } if text == "从 mac 收到：已核对本地输入，沿用现有通道" => {
                break
            }
            ServerMsg::Prog {
                phase: Phase::Done | Phase::Error,
                ..
            } => panic!("里程碑前已结束"),
            _ => {}
        }
    }
    assert!(!work.is_finished(), "里程碑必须在运行中可见");
    assert!(sent.lock().unwrap().iter().any(|msg| matches!(
        msg, ClientMsg::Prog { job_id: id, phase: Phase::Note, text, .. }
            if id == &job_id && text == "已核对本地输入，沿用现有通道"
    )));
    std::fs::write(fixture.dir.join("finish"), "").unwrap();
    loop {
        match recv(&mut room).await {
            ServerMsg::Prog {
                job_id: id,
                phase: Phase::Done,
                text,
                ..
            } if id == job_id => {
                assert_eq!(text, final_text, "完整多行结果不得截断");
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
    hub.shutdown().await;
}
