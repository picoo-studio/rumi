//! 同轮追问注入的三步 e2e：真 HTTP 假模型 + 真 rig agent + 真 MidCompactHook。
//!
//! 假模型不引第三方 mock 依赖：一个 tokio TcpListener 手写 HTTP/1.1，
//! 按请求顺序回固定 `chat.completion`，并把收到的请求体留给断言。

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rig_agent::AgentBuilder;
use rig_core::completion::Message;
use rig_core::message::ToolName;
use rig_core::providers::openai::OpenAIConfig;
use rig_core::tool::{DynamicTool, ToolOutput};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};

use crate::agent::followup;
use crate::agent::llm::Ev;
use crate::agent::local_model::ChatConfig;
use crate::agent::mid_compact::{Followups, MidCompactHook};
use crate::agent::rig_memory::MemorySettings;

/// 一次 run 的模型调用上限：三步各一次。
const MAX_TURNS: usize = 6;

/// 假模型：固定的回复队列 + 收到的请求体。
struct FakeModel {
    base_url: String,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl FakeModel {
    async fn start(replies: Vec<Value>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind 假模型");
        let addr = listener.local_addr().expect("假模型地址");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        let replies = Arc::new(Mutex::new(VecDeque::from(replies)));
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let recorded = Arc::clone(&recorded);
                let replies = Arc::clone(&replies);
                tokio::spawn(async move {
                    let Some(body) = read_request(&mut socket).await else {
                        return;
                    };
                    recorded.lock().unwrap().push(body);
                    let reply = replies
                        .lock()
                        .unwrap()
                        .pop_front()
                        .unwrap_or_else(|| text_reply("完成"));
                    let payload = reply.to_string();
                    let head = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(payload.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        Self {
            base_url: format!("http://{addr}"),
            requests,
        }
    }

    /// 第 n 次模型调用收到的请求体（1 起）。
    fn request(&self, n: usize) -> Value {
        self.requests
            .lock()
            .unwrap()
            .get(n - 1)
            .cloned()
            .unwrap_or_else(|| panic!("第 {n} 次模型调用没有发生"))
    }

    fn calls(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

/// 读一个 HTTP/1.1 请求：头读到空行，再按 content-length 读 JSON 体。
async fn read_request(socket: &mut tokio::net::TcpStream) -> Option<Value> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        let read = socket.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(pos) = find(&buffer, b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&buffer[..head_end]).to_ascii_lowercase();
    let length = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    while buffer.len() < head_end + length {
        let read = socket.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    serde_json::from_slice(&buffer[head_end..]).ok()
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// 一条要求调用 `probe` 工具的准备回复：模型必须先跑工具才能走到下一步。
fn tool_call_reply(step: usize) -> Value {
    json!({
        "id": format!("chatcmpl-{step}"),
        "object": "chat.completion",
        "model": "fake-model",
        "choices": [{
            "index": 0,
            "finish_reason": "tool_calls",
            "message": {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": format!("call-{step}"),
                    "type": "function",
                    "function": {
                        "name": "probe",
                        "arguments": format!("{{\"step\":{step}}}"),
                    },
                }],
            },
        }],
    })
}

fn text_reply(text: &str) -> Value {
    json!({
        "id": "chatcmpl-done",
        "object": "chat.completion",
        "model": "fake-model",
        "choices": [{
            "index": 0,
            "finish_reason": "stop",
            "message": {"role": "assistant", "content": text},
        }],
    })
}

/// 测试用探针工具：每次被调用就跑一次 `on_call`，再回一行工具结果。
fn probe_tool(on_call: impl Fn(usize) + Send + Sync + 'static) -> DynamicTool {
    let on_call = Arc::new(on_call);
    DynamicTool::new_with_context(
        ToolName::new("probe").expect("工具名"),
        "e2e 探针：只回一行结果",
        json!({
            "type": "object",
            "properties": {"step": {"type": "integer"}},
            "required": ["step"],
        }),
        move |_context, arguments| {
            let step = arguments
                .get("step")
                .and_then(Value::as_u64)
                .unwrap_or_default() as usize;
            let on_call = Arc::clone(&on_call);
            Box::pin(async move {
                on_call(step);
                Ok(ToolOutput::text(format!("probe step {step} done")))
            })
        },
    )
}

fn fake_config(base_url: &str) -> ChatConfig {
    serde_json::from_value(json!({
        "url": format!("{base_url}/v1/chat/completions"),
        "model": "fake-model",
        "key_file": "",
        "timeout_ms": 10_000,
    }))
    .expect("测试用 ChatConfig")
}

/// 一次 run 的装配：真 OpenAI 客户端 + 真 hook，只把 base_url 换成假模型。
fn test_agent(
    base_url: &str,
    job_id: &str,
    probe: DynamicTool,
) -> (rig_agent::Agent, mpsc::Receiver<Ev>, Followups) {
    let config = fake_config(base_url);
    let settings = MemorySettings::from_config(&config);
    let followups = Followups::for_job(Some(job_id.to_string()), None);
    let (tx, rx) = mpsc::channel(512);
    let (_cancel_tx, cancel) = watch::channel(false);
    let openai = OpenAIConfig::new("test-key")
        .with_base_url(base_url.to_string())
        .client();
    let agent = AgentBuilder::new(openai.chat("fake-model"))
        .preamble("e2e 假模型")
        .dynamic_tools(vec![probe])
        .add_hook(MidCompactHook::new(
            config.clone(),
            settings,
            cancel,
            tx,
            None,
            followups.clone(),
            false,
        ))
        .build();
    (agent, rx, followups)
}

async fn run(agent: rig_agent::Agent, history: Vec<Message>) -> String {
    let run = agent.prompt("开始").max_turns(MAX_TURNS).history(history);
    let response = tokio::time::timeout(Duration::from_secs(30), run)
        .await
        .expect("e2e run 超时")
        .expect("e2e run 失败");
    response.output()
}

fn injected_events(rx: &mut mpsc::Receiver<Ev>) -> Vec<String> {
    let mut out = Vec::new();
    while let Ok(event) = rx.try_recv() {
        if let Ev::ToolEvent { action, target, .. } = event {
            if action == followup::INJECTED_ACTION {
                out.push(target);
            }
        }
    }
    out
}

fn count(body: &Value, needle: &str) -> usize {
    body.to_string().matches(needle).count()
}

/// 三步 e2e：第 1 步模型跑工具、工具里推进追问；第 2 步边界注入；
/// 第 3 步请求带这条追问，且只带一份（rig 的 history 补丁不粘，每边界重放）。
#[tokio::test]
async fn followup_is_injected_at_the_next_boundary_without_repeating() {
    const MARK: &str = "MIDRUN-FOLLOWUP-9f3a";
    let job = "e2e-followup-same-run";
    followup::clear(job);
    let stub = FakeModel::start(vec![
        tool_call_reply(1),
        tool_call_reply(2),
        text_reply("完成"),
    ])
    .await;
    let jid = job.to_string();
    let probe = probe_tool(move |step| {
        if step == 1 {
            followup::push(&jid, "fu-1", MARK);
        }
    });
    let (agent, mut rx, _followups) = test_agent(&stub.base_url, job, probe);
    let answer = run(agent, vec![Message::user("任务卡")]).await;
    assert_eq!(answer, "完成");
    assert_eq!(stub.calls(), 3, "三步各一次模型调用");

    assert_eq!(count(&stub.request(1), MARK), 0, "第 1 步还没有追问");
    assert_eq!(count(&stub.request(2), MARK), 1, "第 2 步边界注入");
    assert_eq!(
        count(&stub.request(3), MARK),
        1,
        "第 3 步重放同一份，不重复"
    );
    assert_eq!(count(&stub.request(3), "【执行途中收到的追问】"), 1);
    assert_eq!(injected_events(&mut rx), vec!["fu-1".to_string()]);
    followup::clear(job);
}

/// 跨轮不重复：本轮 settle 后收件箱已排空，下一轮只在历史里带一份原文。
#[tokio::test]
async fn followup_is_not_injected_again_in_the_next_round() {
    const MARK: &str = "MIDRUN-FOLLOWUP-next-round";
    let job = "e2e-followup-next-round";
    followup::clear(job);
    let stub = FakeModel::start(vec![tool_call_reply(1), text_reply("本轮完成")]).await;
    let jid = job.to_string();
    let probe = probe_tool(move |step| {
        if step == 1 {
            followup::push(&jid, "fu-2", MARK);
        }
    });
    let (agent, _rx, followups) = test_agent(&stub.base_url, job, probe);
    let answer = run(agent, vec![Message::user("任务卡")]).await;
    assert_eq!(answer, "本轮完成");
    assert_eq!(count(&stub.request(2), MARK), 1, "本轮注入一次");
    assert!(followup::drain(job).is_empty(), "注入后收件箱已排空");
    let carried = followups.take_messages();
    assert_eq!(carried.len(), 1, "settle 后这轮只交出这一条追问");

    // 下一轮：新 run、新 hook、同 job；历史里已经有这条追问（hist.json 回写）。
    let next = FakeModel::start(vec![text_reply("下一轮完成")]).await;
    let (agent, _rx, _followups) = test_agent(&next.base_url, job, probe_tool(|_| {}));
    run(agent, vec![Message::user("任务卡"), carried[0].clone()]).await;
    assert_eq!(
        count(&next.request(1), MARK),
        1,
        "下一轮只从历史里带一份，不重新注入"
    );
    followup::clear(job);
}

/// 超长追问按现有口径截断：与 job 文本进 prompt 一致，6000 字 + 省略号。
#[tokio::test]
async fn oversized_followup_is_clipped_to_the_existing_cap() {
    const MARK: &str = "OVERSIZE-FOLLOWUP";
    let job = "e2e-followup-oversized";
    followup::clear(job);
    let huge = format!("{MARK}{}", "长".repeat(7_000));
    let stub = FakeModel::start(vec![tool_call_reply(1), text_reply("完成")]).await;
    let jid = job.to_string();
    let probe = probe_tool(move |step| {
        if step == 1 {
            followup::push(&jid, "fu-3", &huge);
        }
    });
    let (agent, _rx, _followups) = test_agent(&stub.base_url, job, probe);
    run(agent, vec![Message::user("任务卡")]).await;

    let body = stub.request(2);
    let text = body.to_string();
    assert_eq!(text.matches(MARK).count(), 1, "追问进了第 2 步请求");
    assert!(
        !text.contains(&"长".repeat(7_000)),
        "超长原文不能整条进上下文"
    );
    let content = body["messages"]
        .as_array()
        .expect("请求里有 messages")
        .iter()
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .filter_map(|block| block["text"].as_str())
        .find(|text| text.contains(MARK))
        .expect("注入的那条消息");
    let head = "【执行途中收到的追问】\n";
    let tail = "\n（请结合当前进度处理这条追问，再继续本任务。）";
    let wrapped = content
        .strip_prefix(head)
        .and_then(|rest| rest.strip_suffix(tail))
        .expect("注入包装");
    assert_eq!(
        wrapped.chars().count(),
        followup::TEXT_MAX_CHARS,
        "截断到现有口径 {} 字",
        followup::TEXT_MAX_CHARS
    );
    assert!(wrapped.ends_with('…'), "截断带省略号");
    followup::clear(job);
}
