//! AIDE polling is one evolving task event, not one step per tool receipt.

use std::{path::Path, time::Duration};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::jobs::task;
use crate::protocol::{StepStatus, TaskStep};

const PREFIX: &str = "get_aide_session ";

#[derive(Deserialize, Serialize)]
struct Receipt {
    session_id: String,
    elapsed_ms: u64,
    timeout_ms: u64,
    polls: u64,
    last_seq: u64,
    outcome: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    session_id: String,
    server: String,
    since: u64,
    timeout_ms: u64,
    intervals_ms: Vec<u64>,
    #[serde(default)]
    env: Option<String>,
    #[serde(default)]
    tenant_code: Option<String>,
}

impl Request {
    pub(crate) fn parse(value: Value) -> Result<Self, String> {
        let request: Self = serde_json::from_value(value)
            .map_err(|error| format!("AIDE 内建等待参数不合法：{error}"))?;
        if !valid_session(&request.session_id)
            || request.server.trim().is_empty()
            || request.timeout_ms == 0
            || request.intervals_ms.is_empty()
            || request.intervals_ms.contains(&0)
            || Instant::now()
                .checked_add(Duration::from_millis(request.timeout_ms))
                .is_none()
        {
            return Err("AIDE 内建等待须提供会话、MCP server、正数时限及非空正数退避间隔".into());
        }
        Ok(request)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Waiting,
    Ready,
    Question,
    Failed,
}

fn outcome(value: &Value) -> Outcome {
    if value
        .get("pending_question")
        .is_some_and(|question| !question.is_null() && question != &Value::Bool(false))
    {
        return Outcome::Question;
    }
    match value["effective_state"].as_str() {
        Some("ERROR" | "STOPPED" | "CANCELLED") => Outcome::Failed,
        Some("IDLE")
            if matches!(value["history_pending"], Value::Null | Value::Bool(false))
                && value["last_ai_message"].as_str().is_some_and(|message| {
                    !message.trim().is_empty() && message.trim() != "工具调用执行已完成"
                }) =>
        {
            Outcome::Ready
        }
        _ => Outcome::Waiting,
    }
}

pub(crate) enum WaitResult {
    Ready(Value),
    Blocked(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct HubWait {
    pub(crate) request: Request,
    pub(crate) marker: Value,
    pub(crate) started_ms: u64,
    pub(crate) polls: u64,
    pub(crate) since: u64,
    pub(crate) next_poll_ms: u64,
}

pub(crate) enum HubPollOutcome {
    Waiting { receipt: Value },
    Ready { value: Value, receipt: Value },
    Blocked { text: String, receipt: Value },
}

impl HubWait {
    pub(crate) fn new(request: Request, marker: Value) -> Self {
        let now = crate::protocol::now_ms();
        let since = request.since;
        Self {
            request,
            marker,
            started_ms: now,
            polls: 0,
            since,
            next_poll_ms: now,
        }
    }

    pub(crate) fn session_id(&self) -> &str {
        &self.request.session_id
    }
}

struct Bridge {
    client: reqwest::Client,
    url: String,
    headers: reqwest::header::HeaderMap,
    session: Option<String>,
    id: u64,
}

impl Bridge {
    fn configured(server: &str) -> Result<Self, String> {
        let path = crate::client::device::managed_mcp_config_path()
            .ok_or("AIDE 等待缺少 MCP 配置路径（~/.rumi/mcp.json 或 COPILOT_MCP_CONFIG）")?;
        let text = std::fs::read_to_string(path)
            .map_err(|error| format!("MCP 配置读取失败：{}", error.kind()))?;
        let config: Value = serde_json::from_str(&text).map_err(|_| "MCP 配置 JSON 不合法")?;
        let config = config
            .get("mcpServers")
            .or_else(|| config.get("servers"))
            .and_then(|servers| servers.get(server))
            .ok_or("MCP 配置缺少指定 server")?;
        let url = config["url"]
            .as_str()
            .ok_or("AIDE 内建等待要求 HTTP MCP server")?;
        let parsed = reqwest::Url::parse(url).map_err(|_| "MCP 地址不合法")?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err("AIDE 内建等待只支持 HTTP(S) MCP server".into());
        }
        let mut headers = reqwest::header::HeaderMap::new();
        if let Some(value) = config.get("headers") {
            for (name, value) in value.as_object().ok_or("MCP headers 必须为对象")? {
                headers.insert(
                    reqwest::header::HeaderName::from_bytes(name.as_bytes())
                        .map_err(|_| "MCP header 名不合法")?,
                    value
                        .as_str()
                        .ok_or("MCP header 值必须为字符串")?
                        .parse()
                        .map_err(|_| "MCP header 值不合法")?,
                );
            }
        }
        Ok(Self {
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|_| "MCP HTTP client 初始化失败")?,
            url: url.into(),
            headers,
            session: None,
            id: 0,
        })
    }

    async fn rpc(
        &mut self,
        method: &str,
        params: Value,
        notification: bool,
    ) -> Result<Value, String> {
        self.id += 1;
        let mut body = json!({"jsonrpc":"2.0", "method":method, "params":params});
        if !notification {
            body["id"] = json!(self.id);
        }
        let mut request = self
            .client
            .post(&self.url)
            .headers(self.headers.clone())
            .header("accept", "application/json, text/event-stream")
            .json(&body);
        if let Some(session) = &self.session {
            request = request.header("mcp-session-id", session);
        }
        let mut response = request
            .send()
            .await
            .map_err(|_| "MCP 请求失败（连接或传输错误）")?;
        if !response.status().is_success() {
            return Err(format!("MCP HTTP {}", response.status().as_u16()));
        }
        if let Some(session) = response.headers().get("mcp-session-id") {
            self.session = Some(
                session
                    .to_str()
                    .map_err(|_| "MCP session header 不合法")?
                    .into(),
            );
        }
        if notification {
            return Ok(Value::Null);
        }
        let mut buffer = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| "MCP 响应读取失败")? {
            buffer.extend_from_slice(&chunk);
            let Ok(text) = std::str::from_utf8(&buffer) else {
                continue;
            };
            for text in std::iter::once(text).chain(
                text.lines()
                    .filter_map(|line| line.strip_prefix("data:").map(str::trim)),
            ) {
                if let Ok(value) = serde_json::from_str::<Value>(text) {
                    if value["id"] != self.id {
                        continue;
                    }
                    if value.get("error").is_some() || value["result"]["isError"] == true {
                        return Err("MCP 返回业务错误；未重发写操作".into());
                    }
                    return value
                        .get("result")
                        .cloned()
                        .ok_or("MCP 响应缺少 result".into());
                }
            }
        }
        Err("MCP 响应缺少匹配的 JSON-RPC result".into())
    }

    async fn initialize(&mut self) -> Result<(), String> {
        self.rpc(
            "initialize",
            json!({
                "protocolVersion":"2024-11-05", "capabilities":{},
                "clientInfo":{"name":"rumi", "version":env!("CARGO_PKG_VERSION")}
            }),
            false,
        )
        .await?;
        self.rpc("notifications/initialized", json!({}), true)
            .await?;
        Ok(())
    }

    async fn read(&mut self, request: &Request, since: u64) -> Result<Value, String> {
        let mut args = json!({"session_id":request.session_id, "since":since});
        for (key, value) in [("env", &request.env), ("tenant_code", &request.tenant_code)] {
            if let Some(value) = value {
                args[key] = json!(value);
            }
        }
        let result = self
            .rpc(
                "tools/call",
                json!({"name":"get_aide_session", "arguments":args}),
                false,
            )
            .await?;
        let text = result["content"]
            .as_array()
            .ok_or("MCP 响应缺少 content")?
            .iter()
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let value: Value = serde_json::from_str(&text).map_err(|_| "AIDE 响应 JSON 不合法")?;
        if value.get("error").is_some_and(|error| !error.is_null()) || value["ok"] == false {
            return Err("AIDE 返回业务错误；未重发写操作".into());
        }
        Ok(value)
    }
}

fn blocked(
    marker: &Value,
    request: &Request,
    receipt: &Receipt,
    reason: &str,
    question: Option<&Value>,
) -> Result<String, String> {
    let mut value = json!({
        "kind":"task", "decision":"blocked", "blocker_kind": if question.is_some() { "product" } else { "external" },
        "reason":reason, "aide_wait":receipt
    });
    for key in ["task_id", "acceptance_result"] {
        if let Some(field) = marker.get(key) {
            value[key] = field.clone();
        }
    }
    if let Some(question) = question {
        // Keep the entire remote question (including all question IDs/options) without choosing an answer.
        let question = crate::protocol::TaskQuestion {
            prompt: format!("AIDE 会话 {} 需要回答：\n{}", request.session_id, question),
            allow_input: true,
            ..Default::default()
        };
        question
            .validate()
            .map_err(|error| format!("AIDE 提问无法转换：{error}"))?;
        value["question"] = serde_json::to_value(question).map_err(|error| error.to_string())?;
    }
    Ok(format!("{reason}\nRUMI_LOOP {value}"))
}

pub(crate) async fn wait(
    request: &Request,
    marker: &Value,
    tx: &mpsc::Sender<super::copilot::Ev>,
) -> Result<WaitResult, String> {
    let policy = crate::agent::perm::load(crate::data_dir());
    use crate::agent::perm::PermissionPolicy;
    if !policy.allow(&format!("{}-get_aide_session", request.server)) {
        return Err("AIDE get_aide_session 未获授权".into());
    }
    let bridge = Bridge::configured(&request.server)?;
    wait_with_bridge(request, marker, tx, bridge).await
}

pub(crate) async fn hub_poll(wait: &mut HubWait) -> Result<HubPollOutcome, String> {
    let policy = crate::agent::perm::load(crate::data_dir());
    use crate::agent::perm::PermissionPolicy;
    if !policy.allow(&format!("{}-get_aide_session", wait.request.server)) {
        let receipt = Receipt {
            session_id: wait.request.session_id.clone(),
            elapsed_ms: crate::protocol::now_ms().saturating_sub(wait.started_ms),
            timeout_ms: wait.request.timeout_ms,
            polls: wait.polls,
            last_seq: wait.since,
            outcome: "failed".into(),
        };
        return Ok(HubPollOutcome::Blocked {
            text: blocked(
                &wait.marker,
                &wait.request,
                &receipt,
                "AIDE get_aide_session 未获授权",
                None,
            )?,
            receipt: serde_json::to_value(receipt).map_err(|error| error.to_string())?,
        });
    }
    let mut bridge = Bridge::configured(&wait.request.server)?;
    bridge.initialize().await?;
    let now = Instant::now();
    let elapsed_ms = crate::protocol::now_ms().saturating_sub(wait.started_ms);
    if elapsed_ms >= wait.request.timeout_ms {
        let receipt = Receipt {
            session_id: wait.request.session_id.clone(),
            elapsed_ms,
            timeout_ms: wait.request.timeout_ms,
            polls: wait.polls,
            last_seq: wait.since,
            outcome: "timeout".into(),
        };
        return Ok(HubPollOutcome::Blocked {
            text: blocked(
                &wait.marker,
                &wait.request,
                &receipt,
                &format!(
                    "AIDE 等待超过配置上限 {}ms，仍无已确认有效回复；未重发或停止远端会话",
                    wait.request.timeout_ms
                ),
                None,
            )?,
            receipt: serde_json::to_value(receipt).map_err(|error| error.to_string())?,
        });
    }
    let value = bridge.read(&wait.request, wait.since).await?;
    wait.polls = wait.polls.saturating_add(1);
    if let Some(cursor) = value.get("last_seq") {
        wait.since = cursor
            .as_u64()
            .filter(|cursor| *cursor >= wait.since)
            .ok_or("AIDE 游标无效或倒退")?;
    }
    let elapsed_ms = crate::protocol::now_ms().saturating_sub(wait.started_ms);
    let state = outcome(&value);
    let outcome = match state {
        Outcome::Ready => "ready",
        Outcome::Question => "question",
        Outcome::Failed => "failed",
        Outcome::Waiting => "waiting",
    }
    .to_string();
    let receipt = Receipt {
        session_id: wait.request.session_id.clone(),
        elapsed_ms,
        timeout_ms: wait.request.timeout_ms,
        polls: wait.polls,
        last_seq: wait.since,
        outcome,
    };
    let receipt_value = serde_json::to_value(&receipt).map_err(|error| error.to_string())?;
    match state {
        Outcome::Ready => Ok(HubPollOutcome::Ready {
            value,
            receipt: receipt_value,
        }),
        Outcome::Question => Ok(HubPollOutcome::Blocked {
            text: blocked(
                &wait.marker,
                &wait.request,
                &receipt,
                "AIDE 提问已转为待确认，未代答",
                Some(&value["pending_question"]),
            )?,
            receipt: receipt_value,
        }),
        Outcome::Failed => Ok(HubPollOutcome::Blocked {
            text: blocked(
                &wait.marker,
                &wait.request,
                &receipt,
                "AIDE 会话错误或已停止，未完成；未重发或停止远端会话",
                None,
            )?,
            receipt: receipt_value,
        }),
        Outcome::Waiting => {
            let elapsed = now.elapsed().as_millis() as u64;
            let index =
                (wait.polls.saturating_sub(1) as usize).min(wait.request.intervals_ms.len() - 1);
            wait.next_poll_ms = crate::protocol::now_ms()
                .saturating_add(wait.request.intervals_ms[index].saturating_sub(elapsed));
            Ok(HubPollOutcome::Waiting {
                receipt: receipt_value,
            })
        }
    }
}

async fn wait_with_bridge(
    request: &Request,
    marker: &Value,
    tx: &mpsc::Sender<super::copilot::Ev>,
    mut bridge: Bridge,
) -> Result<WaitResult, String> {
    let started = Instant::now();
    let deadline = started + Duration::from_millis(request.timeout_ms);
    let mut receipt = Receipt {
        session_id: request.session_id.clone(),
        elapsed_ms: 0,
        timeout_ms: request.timeout_ms,
        polls: 0,
        last_seq: request.since,
        outcome: "waiting".into(),
    };
    let polling = async {
        bridge.initialize().await?;
        let mut since = request.since;
        loop {
            if Instant::now() >= deadline {
                receipt.elapsed_ms = started.elapsed().as_millis() as u64;
                return expired(marker, request, &mut receipt, tx).await;
            }
            let value = bridge.read(request, since).await?;
            receipt.polls += 1;
            if let Some(cursor) = value.get("last_seq") {
                let cursor = cursor
                    .as_u64()
                    .filter(|cursor| *cursor >= since)
                    .ok_or("AIDE 游标无效或倒退")?;
                since = cursor;
            }
            receipt.elapsed_ms = started.elapsed().as_millis() as u64;
            receipt.last_seq = since;
            if Instant::now() >= deadline {
                return expired(marker, request, &mut receipt, tx).await;
            }
            let state = outcome(&value);
            receipt.outcome = match state {
                Outcome::Ready => "ready",
                Outcome::Question => "question",
                Outcome::Failed => "failed",
                Outcome::Waiting => "waiting",
            }
            .into();
            emit(tx, &receipt).await?;
            match state {
                Outcome::Ready => return Ok(WaitResult::Ready(value)),
                Outcome::Question => {
                    return Ok(WaitResult::Blocked(blocked(
                        marker,
                        request,
                        &receipt,
                        "AIDE 提问已转为待确认，未代答",
                        Some(&value["pending_question"]),
                    )?))
                }
                Outcome::Failed => {
                    return Ok(WaitResult::Blocked(blocked(
                        marker,
                        request,
                        &receipt,
                        "AIDE 会话错误或已停止，未完成；未重发或停止远端会话",
                        None,
                    )?))
                }
                Outcome::Waiting => {}
            }
            let index =
                (receipt.polls.saturating_sub(1) as usize).min(request.intervals_ms.len() - 1);
            tokio::time::sleep(
                Duration::from_millis(request.intervals_ms[index])
                    .min(deadline.saturating_duration_since(Instant::now())),
            )
            .await;
        }
    };
    match tokio::time::timeout_at(deadline, polling).await {
        Ok(result) => result,
        Err(_) => {
            receipt.elapsed_ms = started.elapsed().as_millis() as u64;
            expired(marker, request, &mut receipt, tx).await
        }
    }
}

async fn expired(
    marker: &Value,
    request: &Request,
    receipt: &mut Receipt,
    tx: &mpsc::Sender<super::copilot::Ev>,
) -> Result<WaitResult, String> {
    receipt.outcome = "timeout".into();
    emit(tx, receipt).await?;
    Ok(WaitResult::Blocked(blocked(
        marker,
        request,
        receipt,
        &format!(
            "AIDE 等待超过配置上限 {}ms，仍无已确认有效回复；未重发或停止远端会话",
            request.timeout_ms
        ),
        None,
    )?))
}

async fn emit(tx: &mpsc::Sender<super::copilot::Ev>, receipt: &Receipt) -> Result<(), String> {
    tx.send(super::copilot::Ev::ToolEvent {
        action: "AIDE等待".into(),
        target: receipt.session_id.clone(),
        result: serde_json::to_string(receipt).map_err(|error| error.to_string())?,
    })
    .await
    .map_err(|_| "AIDE 等待事件接收端已关闭".into())
}

pub(crate) fn target(name: &str, session: &str) -> Option<String> {
    (name.ends_with("get_aide_session") && valid_session(session))
        .then(|| format!("{PREFIX}{session}"))
}

fn valid_session(session: &str) -> bool {
    !session.is_empty()
        && session.len() <= 72
        && session
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
}

pub(crate) fn record(
    data: &Path,
    job_id: &str,
    action: &str,
    target: &str,
    result: &str,
    runner: &str,
) -> Result<(), String> {
    if action == "AIDE等待" {
        let receipt: Receipt = serde_json::from_str(result)
            .map_err(|error| format!("AIDE 等待回执不合法: {error}"))?;
        if receipt.session_id != target
            || !valid_session(target)
            || receipt.timeout_ms == 0
            || !matches!(
                receipt.outcome.as_str(),
                "waiting" | "ready" | "question" | "failed" | "timeout"
            )
        {
            return Err("AIDE 等待回执会话或时限不合法".into());
        }
        let id = task::owner(data, job_id).ok_or("AIDE 等待回执缺少关联任务")?;
        let mut rec = task::load(data, &id).ok_or("AIDE 等待关联任务不存在")?;
        let now = crate::protocol::now_ms();
        update(&mut rec, job_id, target, "未确认", runner, now)?;
        let step = rec
            .events
            .iter_mut()
            .find(|step| step.title == format!("等待 AIDE {target}"))
            .ok_or("AIDE 等待步骤不存在")?;
        step.started_ms = step.started_ms.min(now.saturating_sub(receipt.elapsed_ms));
        let count =
            poll_count(&step.summary)?.saturating_sub(u64::from(receipt.outcome == "timeout"));
        let state = match receipt.outcome.as_str() {
            "ready" => "已取得有效回复",
            "question" => "待确认",
            "failed" => "会话失败",
            "timeout" => "等待超限",
            _ => "继续等待",
        };
        step.summary = format!(
            "轮询 {count} 次 · 已等 {}s · {state}（会话未验收）",
            now.saturating_sub(step.started_ms) / 1000,
        );
        if receipt.outcome != "waiting" {
            step.status = if receipt.outcome == "ready" {
                StepStatus::Done
            } else {
                StepStatus::Failed
            };
            step.ended_ms = now;
        }
        rec.updated_ms = now;
        return task::save(data, &rec)
            .map_err(|error| format!("AIDE 等待步骤保存失败 {id}: {error}"));
    }
    let Some(session) = target
        .strip_prefix(PREFIX)
        .filter(|session| action == "调用" && valid_session(session))
    else {
        return task::record_tool_event(data, job_id, action, target, result, runner);
    };
    if !matches!(result, "过" | "失败" | "未确认") {
        return Err("AIDE 轮询结果不合法".into());
    }
    let Some(id) = task::owner(data, job_id) else {
        return task::record_tool_event(data, job_id, action, target, result, runner);
    };
    let mut rec = task::load(data, &id).ok_or("AIDE 轮询关联任务不存在")?;
    update(
        &mut rec,
        job_id,
        session,
        result,
        runner,
        crate::protocol::now_ms(),
    )?;
    task::save(data, &rec).map_err(|error| format!("AIDE 轮询步骤保存失败 {id}: {error}"))
}

fn update(
    rec: &mut task::TaskRecord,
    job_id: &str,
    session: &str,
    result: &str,
    runner: &str,
    now: u64,
) -> Result<(), String> {
    let title = format!("等待 AIDE {session}");
    let index = match rec.events.iter().position(|step| step.title == title) {
        Some(index) => index,
        None => {
            rec.events.push(TaskStep {
                n: rec.events.last().map_or(1, |step| step.n.saturating_add(1)),
                title,
                started_ms: now,
                ..Default::default()
            });
            rec.events.len() - 1
        }
    };
    let step = &mut rec.events[index];
    let count = poll_count(&step.summary)?.saturating_add(1);
    step.summary = format!(
        "轮询 {count} 次 · 已等 {}s · 工具{result}（不代表会话完成）",
        now.saturating_sub(step.started_ms) / 1000
    );
    // A successful get is only a receipt; terminal task state comes from verification.
    step.status = StepStatus::Running;
    step.ended_ms = 0;
    step.agent = runner.to_string();
    step.job_id = job_id.to_string();
    rec.updated_ms = now;
    Ok(())
}

fn poll_count(summary: &str) -> Result<u64, String> {
    if summary.is_empty() {
        return Ok(0);
    }
    summary
        .strip_prefix("轮询 ")
        .and_then(|text| text.split_whitespace().next())
        .and_then(|count| count.parse::<u64>().ok())
        .ok_or("AIDE 轮询次数记录不合法".into())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn request(timeout_ms: u64, intervals_ms: Vec<u64>) -> Request {
        Request::parse(json!({
            "session_id":"fictional-session", "server":"fictional-bridge",
            "since":0, "timeout_ms":timeout_ms, "intervals_ms":intervals_ms,
        }))
        .unwrap()
    }

    async fn bridge(
        replies: Vec<Value>,
        stall: bool,
    ) -> (Bridge, tokio::task::JoinHandle<Vec<Value>>) {
        let (url, server) = mock_server(replies, stall).await;
        (
            Bridge {
                client: reqwest::Client::builder().no_proxy().build().unwrap(),
                url,
                headers: Default::default(),
                session: None,
                id: 0,
            },
            server,
        )
    }

    pub(crate) async fn mock_server(
        replies: Vec<Value>,
        stall: bool,
    ) -> (String, tokio::task::JoinHandle<Vec<Value>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            let mut poll = 0;
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                let (body_start, size) = loop {
                    let mut buf = [0; 1024];
                    let n = stream.read(&mut buf).await.unwrap();
                    assert_ne!(n, 0);
                    bytes.extend_from_slice(&buf[..n]);
                    if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                        let header = String::from_utf8_lossy(&bytes[..end]).to_lowercase();
                        let size = header
                            .lines()
                            .find_map(|line| line.strip_prefix("content-length:"))
                            .unwrap()
                            .trim()
                            .parse::<usize>()
                            .unwrap();
                        if bytes.len() >= end + 4 + size {
                            break (end + 4, size);
                        }
                    }
                };
                let request: Value =
                    serde_json::from_slice(&bytes[body_start..body_start + size]).unwrap();
                let method = request["method"].as_str().unwrap();
                if method == "notifications/initialized" {
                    stream.write_all(b"HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").await.unwrap();
                    continue;
                }
                let result = if method == "initialize" {
                    json!({"protocolVersion":"2024-11-05", "capabilities":{}})
                } else {
                    assert_eq!(method, "tools/call");
                    assert_eq!(request["params"]["name"], "get_aide_session");
                    requests.push(request["params"]["arguments"].clone());
                    if stall {
                        std::future::pending::<()>().await;
                    }
                    let reply = &replies[poll.min(replies.len() - 1)];
                    poll += 1;
                    json!({"content":[{"type":"text", "text":reply.to_string()}]})
                };
                let response = json!({"jsonrpc":"2.0", "id":request["id"], "result":result});
                // SSE is deliberately left open: the client must read the matched RPC, not wait for EOF.
                let body = format!("data: {response}\n\n");
                let header = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n";
                stream
                    .write_all(format!("{header}{:x}\r\n{body}\r\n", body.len()).as_bytes())
                    .await
                    .unwrap();
                if poll >= replies.len() && !stall {
                    return requests;
                }
            }
        });
        (format!("http://{address}"), server)
    }

    #[test]
    fn aide_poll_only_accepts_idle_caught_up_nonempty_real_message() {
        for state in [
            "IDLE",
            "RUNNING",
            "UNKNOWN",
            "AWAITING_INPUT",
            "LIMIT_REACHED",
        ] {
            for message in [
                "",
                "  ",
                "工具调用执行已完成",
                " \n工具调用执行已完成\n",
                "fictional result",
            ] {
                for pending in [false, true] {
                    let value = json!({"effective_state":state, "history_pending":pending, "last_ai_message":message});
                    assert_eq!(
                        outcome(&value),
                        if state == "IDLE" && !pending && message == "fictional result" {
                            Outcome::Ready
                        } else {
                            Outcome::Waiting
                        }
                    );
                }
            }
        }
        assert_eq!(
            outcome(&json!({"effective_state":"IDLE", "last_ai_message":null})),
            Outcome::Waiting
        );
        assert_eq!(
            outcome(&json!({"effective_state":"ERROR"})),
            Outcome::Failed
        );
    }

    #[tokio::test]
    async fn aide_poll_native_wait_advances_cursor_and_merges_receipts_without_model_turns() {
        let (bridge, server) = bridge(vec![
            json!({"effective_state":"IDLE", "last_ai_message":"", "last_seq":7}),
            json!({"effective_state":"IDLE", "last_ai_message":"工具调用执行已完成", "last_seq":8}),
            json!({"effective_state":"IDLE", "history_pending":true, "last_ai_message":"fictional result", "last_seq":9}),
            json!({"effective_state":"IDLE", "history_pending":false, "last_ai_message":"fictional result", "last_seq":10}),
        ], false).await;
        let (tx, mut rx) = mpsc::channel(16);
        let request = request(3000, vec![5, 10, 20]);
        let started = Instant::now();
        let result = wait_with_bridge(&request, &json!({}), &tx, bridge)
            .await
            .unwrap();
        assert!(started.elapsed() >= Duration::from_millis(35));
        assert!(matches!(result, WaitResult::Ready(ref value) if value["last_seq"] == 10));
        let calls = server.await.unwrap();
        assert_eq!(
            calls
                .iter()
                .map(|call| call["since"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            [0, 7, 8, 9]
        );
        let data = crate::test_util::scratch();
        task::on_job(
            &data,
            &task::JobEvent {
                id: "fictional-job",
                kind: "managed_task",
                phase: "inflight",
                runner: "fictional-worker",
                ..Default::default()
            },
        )
        .unwrap();
        while let Ok(super::super::copilot::Ev::ToolEvent {
            action,
            target,
            result,
        }) = rx.try_recv()
        {
            record(
                &data,
                "fictional-job",
                &action,
                &target,
                &result,
                "fictional-worker",
            )
            .unwrap();
        }
        let rec = task::load(&data, "fictional-job").unwrap();
        assert_eq!(rec.events.len(), 1);
        assert!(rec.events[0].summary.starts_with("轮询 4 次 · 已等 "));
        assert_eq!(rec.events[0].status, StepStatus::Done);
        assert!(rec.acceptance_result.is_empty());
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn aide_poll_native_deadline_covers_requests_and_sleep_and_blocks() {
        for stall in [false, true] {
            let (bridge, server) = bridge(
                vec![json!({"effective_state":"IDLE", "last_ai_message":""})],
                stall,
            )
            .await;
            let (tx, _rx) = mpsc::channel(16);
            let request = request(80, vec![5000]);
            let marker = json!({"task_id":"fictional-task", "acceptance_result":[{
                "text":"fictional acceptance", "result":"unverified", "evidence":"fictional pending"
            }]});
            let started = Instant::now();
            let result = wait_with_bridge(&request, &marker, &tx, bridge)
                .await
                .unwrap();
            assert!(started.elapsed() < Duration::from_secs(2));
            let WaitResult::Blocked(text) = result else {
                panic!("empty AIDE reply completed");
            };
            assert!(text.contains("80ms"));
            assert!(text.contains("fictional-task"));
            assert!(matches!(
                super::super::job_loop::review(&super::super::job_loop::Input {
                    text: &text,
                    failed: false,
                    loop_on: true,
                    iter: 1,
                    max: 4,
                    review: false,
                    source_status: None
                }),
                super::super::job_loop::Verdict::Blocked { .. }
            ));
            assert_eq!(
                super::super::job_loop::acceptance_results(&text)
                    .unwrap()
                    .unwrap()[0]
                    .text,
                "fictional acceptance"
            );
            server.abort();
            let _ = server.await;
        }
    }

    #[tokio::test]
    async fn aide_poll_native_pending_question_becomes_valid_confirmation_without_answering() {
        let pending = json!({"questions":[{"id":"fictional-question", "name":"fictional choice",
            "options":[{"value":"fictional-option", "label":"fictional label"}]}]});
        let (bridge, server) = bridge(
            vec![json!({
                "effective_state":"AWAITING_INPUT", "pending_question":pending, "last_seq":7
            })],
            false,
        )
        .await;
        let (tx, _rx) = mpsc::channel(16);
        let result = wait_with_bridge(&request(3000, vec![5]), &json!({}), &tx, bridge)
            .await
            .unwrap();
        let WaitResult::Blocked(text) = result else {
            panic!("question completed");
        };
        let question = super::super::job_loop::question(&text).unwrap().unwrap();
        assert!(question.allow_input);
        assert!(question.prompt.contains("fictional-question"));
        assert!(question.prompt.contains("fictional-option"));
        assert!(question.id.is_empty() && question.version.is_empty());
        assert_eq!(server.await.unwrap().len(), 1);
    }

    #[test]
    fn aide_poll_rejects_missing_or_zero_timing_configuration() {
        for value in [
            json!({"session_id":"fictional-session", "server":"fictional-bridge", "since":0}),
            json!({"session_id":"fictional-session", "server":"fictional-bridge", "since":0, "timeout_ms":0, "intervals_ms":[1]}),
            json!({"session_id":"fictional-session", "server":"fictional-bridge", "since":0, "timeout_ms":10, "intervals_ms":[]}),
            json!({"session_id":"fictional-session", "server":"fictional-bridge", "since":0, "timeout_ms":10, "intervals_ms":[0]}),
        ] {
            assert!(Request::parse(value).is_err());
        }
    }

    #[test]
    fn aide_poll_merges_same_session_across_rounds_without_touching_other_steps() {
        let mut rec = task::TaskRecord::default();
        for (job, session, time) in [
            ("fictional-round-1", "fictional-session", 1000),
            ("fictional-round-1", "fictional-other", 2000),
            ("fictional-round-2", "fictional-session", 9000),
        ] {
            update(&mut rec, job, session, "过", "fictional-worker", time).unwrap();
        }
        assert_eq!(rec.events.len(), 2);
        assert_eq!(
            rec.events[0].summary,
            "轮询 2 次 · 已等 8s · 工具过（不代表会话完成）"
        );
        assert_eq!(rec.events[0].status, StepStatus::Running);
        assert_eq!(rec.events[0].ended_ms, 0);
        assert!(rec.steps.is_empty());
        let mut restored: task::TaskRecord =
            serde_json::from_str(&serde_json::to_string(&rec).unwrap()).unwrap();
        update(
            &mut restored,
            "fictional-round-3",
            "fictional-session",
            "失败",
            "fictional-worker",
            12000,
        )
        .unwrap();
        assert_eq!(restored.events.len(), 2);
        assert!(restored.events[0].summary.contains("轮询 3 次 · 已等 11s"));
    }

    #[test]
    fn aide_poll_target_is_session_scoped_and_rejects_control_or_long_values() {
        assert_eq!(
            target("fictional-bridge-get_aide_session", "fictional-session"),
            Some("get_aide_session fictional-session".into())
        );
        assert!(target("other_tool", "fictional-session").is_none());
        assert!(target("get_aide_session", "fictional\nsession").is_none());
        assert!(target("get_aide_session", &"x".repeat(73)).is_none());
    }

    #[test]
    fn aide_poll_persisted_task_keeps_one_row_after_job_refresh() {
        let data = std::env::temp_dir().join(format!(
            "rumi-fictional-aide-{}-{}",
            std::process::id(),
            crate::protocol::now_ms()
        ));
        let event = task::JobEvent {
            id: "fictional-job",
            kind: "task",
            phase: "inflight",
            runner: "fictional-worker",
            text: "Fictional wait",
            ts: 1,
            ..Default::default()
        };
        task::on_job(&data, &event).unwrap();
        for _ in 0..3 {
            record(
                &data,
                event.id,
                "调用",
                "get_aide_session fictional-session",
                "过",
                event.runner,
            )
            .unwrap();
            task::on_job(&data, &event).unwrap();
        }
        let rec = task::load(&data, event.id).unwrap();
        assert_eq!(rec.events.len(), 1);
        assert!(rec.events[0].summary.starts_with("轮询 3 次 · 已等 "));
        assert_eq!(rec.events[0].status, StepStatus::Running);
        record(
            &data,
            event.id,
            "读取文件",
            "fictional.txt",
            "过",
            event.runner,
        )
        .unwrap();
        let rec = task::load(&data, event.id).unwrap();
        assert_eq!(rec.events.len(), 2);
        assert_eq!(rec.events[1].title, "读取文件 fictional.txt");
        std::fs::remove_dir_all(data).unwrap();
    }
}
