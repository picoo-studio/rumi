//! AIDE polling is one evolving task event, not one step per tool receipt.

use std::{path::Path, time::Duration};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::jobs::task;
use crate::protocol::{StepStatus, TaskStep};

const PREFIX: &str = "rumi_aide get ";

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
    #[serde(default, rename = "server", skip_serializing)]
    _legacy_server: Option<String>,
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
        if request.env.is_some() || request.tenant_code.is_some() {
            return Err("AIDE 原生读取只使用本机 aide.json，不接受 env/tenant_code 覆盖".into());
        }
        if !valid_session(&request.session_id)
            || request.timeout_ms == 0
            || request.intervals_ms.is_empty()
            || request.intervals_ms.contains(&0)
            || Instant::now()
                .checked_add(Duration::from_millis(request.timeout_ms))
                .is_none()
        {
            return Err("AIDE 内建等待须提供会话、正数时限及非空正数退避间隔".into());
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

    pub(crate) fn next_wake_ms(&self) -> u64 {
        self.next_poll_ms
            .min(self.started_ms.saturating_add(self.request.timeout_ms))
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
    tx: &mpsc::Sender<super::llm::Ev>,
) -> Result<WaitResult, String> {
    let bridge = crate::aide::Client::configured().map_err(|error| error.to_string())?;
    wait_with_bridge(request, marker, tx, bridge).await
}

pub(crate) async fn hub_poll(wait: &mut HubWait) -> Result<HubPollOutcome, String> {
    let elapsed = crate::protocol::now_ms().saturating_sub(wait.started_ms);
    if elapsed >= wait.request.timeout_ms {
        return hub_timeout(wait, elapsed);
    }
    let bridge = crate::aide::Client::configured().map_err(|error| error.to_string())?;
    hub_poll_with_client(wait, &bridge).await
}

fn hub_timeout(wait: &HubWait, elapsed_ms: u64) -> Result<HubPollOutcome, String> {
    let receipt = Receipt {
        session_id: wait.request.session_id.clone(),
        elapsed_ms,
        timeout_ms: wait.request.timeout_ms,
        polls: wait.polls,
        last_seq: wait.since,
        outcome: "timeout".into(),
    };
    Ok(HubPollOutcome::Blocked {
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
    })
}

async fn hub_poll_with_client(
    wait: &mut HubWait,
    bridge: &crate::aide::Client,
) -> Result<HubPollOutcome, String> {
    let now = Instant::now();
    let elapsed_ms = crate::protocol::now_ms().saturating_sub(wait.started_ms);
    if elapsed_ms >= wait.request.timeout_ms {
        return hub_timeout(wait, elapsed_ms);
    }
    let remaining = Duration::from_millis(wait.request.timeout_ms - elapsed_ms);
    let value = match tokio::time::timeout(
        remaining,
        bridge.get_aide_session(&wait.request.session_id, wait.since),
    )
    .await
    {
        Ok(value) => value.map_err(|error| error.to_string())?,
        Err(_) => {
            return hub_timeout(
                wait,
                crate::protocol::now_ms().saturating_sub(wait.started_ms),
            );
        }
    };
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
    tx: &mpsc::Sender<super::llm::Ev>,
    bridge: crate::aide::Client,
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
        let mut since = request.since;
        loop {
            if Instant::now() >= deadline {
                receipt.elapsed_ms = started.elapsed().as_millis() as u64;
                return expired(marker, request, &mut receipt, tx).await;
            }
            let value = bridge
                .get_aide_session(&request.session_id, since)
                .await
                .map_err(|error| error.to_string())?;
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
    tx: &mpsc::Sender<super::llm::Ev>,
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

async fn emit(tx: &mpsc::Sender<super::llm::Ev>, receipt: &Receipt) -> Result<(), String> {
    tx.send(super::llm::Ev::ToolEvent {
        action: "AIDE等待".into(),
        target: receipt.session_id.clone(),
        result: serde_json::to_string(receipt).map_err(|error| error.to_string())?,
    })
    .await
    .map_err(|_| "AIDE 等待事件接收端已关闭".into())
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
mod tests {
    use super::*;

    fn request() -> Request {
        Request::parse(json!({
            "session_id":"fictional-session","since":0,
            "timeout_ms":100,"intervals_ms":[1000]
        }))
        .unwrap()
    }

    #[test]
    fn monitor_wakes_at_deadline_even_when_interval_is_longer() {
        let mut wait = HubWait::new(request(), json!({"task_id":"fictional-task"}));
        wait.next_poll_ms = wait.started_ms + 1000;
        assert_eq!(wait.next_wake_ms(), wait.started_ms + 100);
        let HubPollOutcome::Blocked { text, receipt } = hub_timeout(&wait, 100).unwrap() else {
            panic!("expected timeout");
        };
        assert_eq!(receipt["outcome"], "timeout");
        assert!(text.contains("fictional-task"));
        assert!(text.contains("未重发或停止远端会话"));
    }

    #[test]
    fn monitor_preserves_questions_without_answering() {
        let question = json!({"id":"fictional-question","options":["a","b"]});
        let value = json!({"pending_question":question});
        assert_eq!(outcome(&value), Outcome::Question);
        let receipt = Receipt {
            session_id: "fictional-session".into(),
            elapsed_ms: 1,
            timeout_ms: 100,
            polls: 1,
            last_seq: 0,
            outcome: "question".into(),
        };
        let text = blocked(
            &json!({}),
            &request(),
            &receipt,
            "AIDE 提问已转为待确认，未代答",
            Some(&question),
        )
        .unwrap();
        let marker = text.split_once("RUMI_LOOP ").unwrap().1;
        let marker: Value = serde_json::from_str(marker).unwrap();
        assert!(marker["question"]["prompt"]
            .as_str()
            .unwrap()
            .contains("fictional-question"));
        assert_eq!(marker["decision"], "blocked");
    }
}
