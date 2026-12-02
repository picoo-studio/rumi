use super::{Client, Error, Session};
use serde_json::{json, Value};
use std::collections::HashSet;

/// 事件不再按条数截断：只保留一个整体字符预算，撑不下时从最早的事件让位。
/// 预算取上下文窗口的 1/4（128k tokens 窗口 ≈ 128KB 字符），正常增量远小于它。
pub(crate) const GET_EVENTS_MAX_CHARS: usize = 128 * 1024;
/// history 单行正文上限（字符）：够看清内容，又不会一行顶满上下文。
pub(crate) const HISTORY_LINE_MAX_CHARS: usize = 200;
/// history 一次回传的 JSON 字符预算；与 get 的 events 预算分开，避免整页历史顶满上下文。
pub(crate) const HISTORY_MAX_CHARS: usize = 16 * 1024;

impl Client {
    /// Read-only equivalent of get_aide_session. Cursor is event time, never history seq.
    pub async fn get_aide_session(&self, session_id: &str, since: u64) -> Result<Value, Error> {
        let sessions = self
            .list_workspace_sessions(1, 100, Some(&[session_id.to_owned()]))
            .await?;
        let session = sessions
            .sessions
            .into_iter()
            .find(|session| session.session_id == session_id)
            .ok_or(Error::Response)?;
        let mut messages = Vec::new();
        let mut caught_up = false;
        // History is newest-page first. Bound a read even when the server keeps growing.
        for page in 1..=50 {
            let history = self.get_chat_message_history(session_id, page, 200).await?;
            let empty = history.messages.is_empty();
            messages.extend(history.messages);
            if messages.len() as u64 >= history.total {
                caught_up = true;
                break;
            }
            if empty {
                return Err(Error::Response);
            }
        }
        summarize(session, &messages, since, caught_up)
    }

    /// 会话里我们这边是否发过消息：history 行解析出的事件里有 `type == "user_message"`
    /// （send/answer 发出的就是这种事件）。翻不完或格式认不出时返回错误，由调用方按拒绝处理。
    pub async fn has_user_message(&self, session_id: &str) -> Result<bool, Error> {
        let mut read = 0u64;
        for page in 1..=50 {
            let history = self.get_chat_message_history(session_id, page, 200).await?;
            let empty = history.messages.is_empty();
            read += history.messages.len() as u64;
            let mut events = Vec::new();
            for message in &history.messages {
                collect(message, &mut events)?;
            }
            if events.iter().any(|event| event["type"] == "user_message") {
                return Ok(true);
            }
            if read >= history.total {
                return Ok(false);
            }
            if empty {
                return Err(Error::Response);
            }
        }
        Err(Error::Response)
    }
}

/// 把一页 history 压成结构化行 `{ts,type,text 前 N 字}`，再按字符预算取尾段。
/// 认不出的行整体降级成普通文本，不报错：history 原本不因格式失败。
pub(crate) fn condense_history(messages: &[Value], max_chars: usize) -> Value {
    let mut rows = Vec::new();
    for message in messages {
        let mut events = Vec::new();
        if collect(message, &mut events).is_err() || events.is_empty() {
            events = vec![message.clone()];
        }
        rows.extend(events.iter().map(condense_event));
    }
    // 时间戳齐全时按时间升序，缺时间戳就保持服务端原序。
    if rows.iter().all(|row| row["ts"].as_u64().is_some()) {
        rows.sort_by_key(|row| row["ts"].as_u64().unwrap());
    }
    let mut start = rows.len();
    let mut used = 0usize;
    while start > 0 {
        let chars = rows[start - 1].to_string().chars().count();
        if used + chars > max_chars && start < rows.len() {
            break;
        }
        used += chars;
        start -= 1;
    }
    let shown: Vec<Value> = rows[start..].to_vec();
    let omitted = start;
    let mut body = json!({
        "messages": shown,
        "shown": shown.len(),
        "omitted": omitted,
        "line_max_chars": HISTORY_LINE_MAX_CHARS,
    });
    if omitted > 0 {
        body["truncated"] = json!(true);
        body["note"] = json!(format!(
            "只保留最近 {} 条，更早有 {} 条省略（page 越大越早）；用 page/size 翻页，或 get + since 续读。",
            shown.len(),
            omitted
        ));
    }
    body
}

fn condense_event(event: &Value) -> Value {
    let kind = event["type"].as_str().unwrap_or("unknown");
    let (text, clipped) = clip_line(&event_text(event));
    let mut row = json!({"type":kind,"text":text});
    if let Some(ts) = event["timestamp"].as_u64() {
        row["ts"] = json!(ts);
    }
    if clipped {
        row["clipped"] = json!(true);
    }
    row
}

fn event_text(event: &Value) -> String {
    if let Some(message) = event_message(event) {
        return message.to_string();
    }
    for key in ["text", "content"] {
        if let Some(text) = event[key].as_str() {
            return text.to_string();
        }
    }
    event.to_string()
}

fn clip_line(text: &str) -> (String, bool) {
    let count = text.chars().count();
    if count <= HISTORY_LINE_MAX_CHARS {
        return (text.to_string(), false);
    }
    let kept: String = text.chars().take(HISTORY_LINE_MAX_CHARS).collect();
    (
        format!("{kept}…（+{} 字）", count - HISTORY_LINE_MAX_CHARS),
        true,
    )
}

/// 事件正文：优先 message 字段，其次 ops 里的 `/message`。get 的摘要和 history 压缩共用。
pub(crate) fn event_message(event: &Value) -> Option<&str> {
    event["message"].as_str().or_else(|| {
        event["ops"].as_array().and_then(|ops| {
            ops.iter().find_map(|op| {
                (op["op"] == "set" && op["path"] == "/message")
                    .then(|| op["value"].as_str())
                    .flatten()
            })
        })
    })
}

/// 事件拍平：把散在 ops 里的正文提到 `text`，去掉可推导的包装字段。
/// 正文一律保留（think/thoughts/工具输出不裁剪），只去结构开销。
pub(crate) fn condense_get_event(event: &Value) -> Value {
    let mut out = event.as_object().cloned().unwrap_or_default();
    out.remove("event_id");
    out.remove("streaming");
    out.remove("ops");
    if let Some(ts) = out.remove("timestamp") {
        out.insert("ts".into(), ts);
    }
    let kind = out.get("type").and_then(Value::as_str).unwrap_or("");
    let text = match kind {
        // ai_message / think：正文是 ops 里 path=/message 的 value。
        "ai_message" | "think" => event["ops"]
            .as_array()
            .and_then(|ops| ops.iter().find_map(|op| op["value"].as_str()))
            .or_else(|| event["message"].as_str()),
        // thoughts：正文是 ops 里 value[0].description。
        "thoughts" => event["ops"].as_array().and_then(|ops| {
            ops.iter().find_map(|op| {
                op["value"].as_array().and_then(|items| {
                    items
                        .first()
                        .and_then(|item| item["description"].as_str())
                })
            })
        }),
        _ => None,
    };
    if let Some(text) = text {
        // 正文已在 message 里时不重复带两份。
        if out.get("message").and_then(Value::as_str) == Some(text) {
            out.remove("message");
        }
        out.insert("text".into(), json!(text));
    }
    Value::Object(out)
}

pub(crate) fn collect(value: &Value, events: &mut Vec<Value>) -> Result<(), Error> {
    if let Some(text) = value.as_str() {
        return collect(
            &serde_json::from_str::<Value>(text).map_err(|_| Error::Response)?,
            events,
        );
    }
    if let Some(values) = value.as_array() {
        for value in values {
            collect(value, events)?;
        }
    } else if let Some(event) = value.get("event") {
        events.push(event.clone());
    } else if value["type"] == "chat:state" {
        let mut state = value["payload"].clone();
        if !state.is_object() {
            state = json!({"state":state});
        }
        state["type"] = json!("state");
        if state.get("timestamp").is_none() {
            state["timestamp"] = value["timestamp"].clone();
        }
        events.push(state);
    } else if let Some(payload) = value.get("payload") {
        collect(payload, events)?;
    } else if let Some(content) = value.get("content") {
        collect(content, events)?;
    } else if value.get("type").is_some() {
        events.push(value.clone());
    } else {
        return Err(Error::Response);
    }
    Ok(())
}

fn summarize(
    session: Session,
    messages: &[Value],
    since: u64,
    caught_up: bool,
) -> Result<Value, Error> {
    let mut events = Vec::new();
    for message in messages {
        collect(message, &mut events)?;
    }
    // Missing event timestamps must not silently advance or reuse an unstable seq.
    if events
        .iter()
        .any(|event| event["timestamp"].as_u64().is_none())
    {
        return Err(Error::Response);
    }
    events.sort_by_key(|event| event["timestamp"].as_u64().unwrap());
    let mut seen = HashSet::new();
    events.retain(|event| {
        let key = event
            .get("event_id")
            .or_else(|| event.get("id"))
            .map(Value::to_string)
            .unwrap_or_else(|| event.to_string());
        seen.insert(key)
    });
    let mut last_state = None;
    let mut last_message = None;
    let mut question = Value::Null;
    let mut limit = false;
    let mut failed = false;
    for event in &events {
        match event["type"].as_str() {
            Some("state" | "chat:state") => {
                last_state = event["state"].as_str();
                if last_state == Some("RUNNING") {
                    question = Value::Null;
                    limit = false;
                    failed = false;
                    last_message = None;
                }
            }
            Some("ai_message") => {
                last_message = event_message(event);
            }
            Some("ai_question") => question = event.clone(),
            Some("status_bar")
                if event["exceeded_upper_limit"] == true
                    || event["sub_type"] == "exceeded_upper_limit" =>
            {
                limit = true
            }
            Some("error") => failed = true,
            _ => {}
        }
    }
    let status = session.status.as_deref().ok_or(Error::Response)?;
    let effective = if status == "IDLE" && limit {
        "LIMIT_REACHED"
    } else if status == "IDLE" && failed {
        "ERROR"
    } else {
        status
    };
    if !effective.starts_with("AWAITING_") {
        question = Value::Null;
    }
    let history_pending = !caught_up || status != "IDLE";
    let last_seq = events
        .iter()
        .map(|event| event["timestamp"].as_u64().unwrap())
        .max()
        .unwrap_or(0)
        .max(since);
    let incremental: Vec<Value> = events
        .iter()
        .filter(|event| event["timestamp"].as_u64().unwrap() > since)
        .cloned()
        .collect();
    let condensed: Vec<Value> = incremental.iter().map(condense_get_event).collect();
    let window = take_recent_events(&condensed, GET_EVENTS_MAX_CHARS);
    let mut body = json!({
        "session_id":session.session_id, "title":session.title,
        "effective_state":effective, "last_state":last_state,
        "history_pending":history_pending, "last_ai_message":last_message,
        "pending_question":question, "limit_reached":limit,
        "last_seq":last_seq, "events":window.events,
        "events_omitted":window.omitted, "events_from_seq":window.from_seq
    });
    if window.omitted > 0 {
        body["events_note"] = json!("仅保留最近增量；更早事件已省略。可用 since/last_seq 续读。");
    }
    Ok(body)
}

pub(crate) struct EventWindow {
    pub events: Vec<Value>,
    pub omitted: usize,
    pub from_seq: Option<u64>,
}

/// 从增量事件尾部按整体字符预算取窗口：只丢最早的整条事件，不对单条正文做裁剪。
/// 至少保留一条：单条超预算也照原样给出，由下游上下文压缩兜底。
pub(crate) fn take_recent_events(events: &[Value], max_chars: usize) -> EventWindow {
    if events.is_empty() {
        return EventWindow {
            events: Vec::new(),
            omitted: 0,
            from_seq: None,
        };
    }
    let mut start = events.len();
    let mut used = 0usize;
    while start > 0 {
        let index = start - 1;
        let size = serde_json::to_string(&events[index])
            .map(|text| text.chars().count())
            .unwrap_or(0);
        if start < events.len() && used + size > max_chars {
            break;
        }
        used += size;
        start = index;
    }
    let slice = &events[start..];
    EventWindow {
        events: slice.to_vec(),
        omitted: start,
        from_seq: slice.first().and_then(event_seq),
    }
}

fn event_seq(event: &Value) -> Option<u64> {
    event["ts"]
        .as_u64()
        .or_else(|| event["timestamp"].as_u64())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(ts: u64, message: &str) -> Value {
        json!({"type":"ai_message","message":message,"timestamp":ts})
    }

    #[test]
    fn condense_history_rows_keep_ts_type_and_short_text() {
        let events = vec![
            event(10, &"fictional-long-".repeat(40)),
            json!({"type":"ai_question","timestamp":20,"message":"fictional-question"}),
        ];
        let out = condense_history(&[history(&events)], HISTORY_MAX_CHARS);
        let rows = out["messages"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["ts"], 10);
        assert_eq!(rows[0]["type"], "ai_message");
        assert_eq!(rows[0]["clipped"], true);
        let text = rows[0]["text"].as_str().unwrap();
        assert!(text.chars().count() > HISTORY_LINE_MAX_CHARS);
        assert!(text.contains("字）"));
        assert_eq!(rows[1]["type"], "ai_question");
        assert_eq!(rows[1]["text"], "fictional-question");
        assert!(rows[1].get("clipped").is_none());
        assert_eq!(out["omitted"], 0);
        assert!(out.get("truncated").is_none());
    }

    #[test]
    fn condense_history_keeps_tail_within_budget_and_notes_omitted() {
        let events: Vec<_> = (1..=40)
            .map(|i| event(i * 10, &format!("fictional-body-{i}-").repeat(5)))
            .collect();
        let out = condense_history(&[history(&events)], 1200);
        let rows = out["messages"].as_array().unwrap();
        assert!(!rows.is_empty());
        assert!(out.to_string().chars().count() < 2000);
        assert_eq!(out["shown"], rows.len());
        assert_eq!(out["omitted"], 40 - rows.len());
        assert_eq!(out["truncated"], true);
        assert_eq!(rows.last().unwrap()["ts"], 400);
        assert!(out["note"].as_str().unwrap().contains("page"));
    }

    #[test]
    fn condense_history_falls_back_on_unknown_shape() {
        let messages = vec![
            json!({"whatever":{"deep":[1,2,3]}}),
            history(&[event(7, "fictional-ok")]),
        ];
        let out = condense_history(&messages, HISTORY_MAX_CHARS);
        let rows = out["messages"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["type"], "unknown");
        assert!(rows[0]["text"].as_str().unwrap().contains("whatever"));
        assert_eq!(rows[1]["ts"], 7);
    }

    #[test]
    fn take_recent_events_keeps_short_incremental() {
        let events = vec![event(10, "fictional-one"), event(20, "fictional-two")];
        let window = take_recent_events(&events, GET_EVENTS_MAX_CHARS);
        assert_eq!(window.omitted, 0);
        assert_eq!(window.events.len(), 2);
        assert_eq!(window.from_seq, Some(10));
    }

    #[test]
    fn take_recent_events_drops_oldest_beyond_budget() {
        let events: Vec<_> = (1..=8)
            .map(|i| event(i * 10, &format!("fictional-{i}")))
            .collect();
        let one = serde_json::to_string(&events[0]).unwrap().chars().count();
        let window = take_recent_events(&events, one * 3);
        assert_eq!(window.events.len(), 3);
        assert_eq!(window.omitted, 5);
        assert_eq!(window.from_seq, Some(60));
        assert_eq!(window.events.last().unwrap()["message"], "fictional-8");
    }

    #[test]
    fn take_recent_events_keeps_one_event_over_budget() {
        let events = vec![
            event(1, &"fictional-alpha-".repeat(20)),
            event(2, &"fictional-bravo-".repeat(20)),
            event(3, "fictional-tail"),
        ];
        let window = take_recent_events(&events, 10);
        assert_eq!(window.events.len(), 1);
        assert_eq!(window.omitted, 2);
        assert_eq!(window.events[0]["message"], "fictional-tail");
        assert_eq!(window.from_seq, Some(3));
    }

    #[test]
    fn condense_get_event_flattens_ops_text_and_drops_packaging() {
        let event = json!({
            "type":"think",
            "timestamp":10,
            "event_id":"fictional-event",
            "streaming":false,
            "ops":[{"op":"set","path":"/message","value":"fictional-thought"}]
        });
        let out = condense_get_event(&event);
        assert_eq!(out["text"], "fictional-thought");
        assert_eq!(out["ts"], 10);
        assert!(out.get("ops").is_none());
        assert!(out.get("event_id").is_none());
        assert!(out.get("streaming").is_none());
        assert!(out.get("timestamp").is_none());
    }

    #[test]
    fn condense_get_event_reads_thoughts_description() {
        let event = json!({
            "type":"thoughts",
            "timestamp":20,
            "ops":[{"op":"set","path":"","value":[{"description":"fictional-plan","status":"success","title":"fictional-title"}]}]
        });
        let out = condense_get_event(&event);
        assert_eq!(out["text"], "fictional-plan");
        assert_eq!(out["ts"], 20);
    }

    #[test]
    fn condense_get_event_keeps_tool_result_body() {
        let event = json!({
            "type":"tool_result",
            "timestamp":30,
            "event_id":"fictional-event",
            "tool_use_id":"fictional-tool",
            "message":"fictional-output",
            "diff":"fictional-diff",
            "status":"success"
        });
        let out = condense_get_event(&event);
        assert_eq!(out["message"], "fictional-output");
        assert_eq!(out["diff"], "fictional-diff");
        assert_eq!(out["tool_use_id"], "fictional-tool");
        assert_eq!(out["ts"], 30);
    }

    fn session() -> Session {
        Session {
            session_id: "fictional-session".into(),
            title: Some("fictional title".into()),
            status: Some("IDLE".into()),
            extra: serde_json::Map::new(),
        }
    }

    fn history(events: &[Value]) -> Value {
        json!({
            "content": {
                "type": "chat:msg",
                "payload": events.iter().map(|event| json!({"event": event})).collect::<Vec<_>>()
            }
        })
    }

    #[test]
    fn summarize_full_read_returns_all_incremental() {
        let events: Vec<_> = (1..=25)
            .map(|i| event(i * 10, &format!("fictional-{i}")))
            .collect();
        let out = summarize(session(), &[history(&events)], 0, true).unwrap();
        assert_eq!(out["last_seq"], 250);
        assert_eq!(out["last_ai_message"], "fictional-25");
        // 条数不再设上限：预算内全量保留，只把包装字段拍平。
        assert_eq!(out["events"].as_array().unwrap().len(), 25);
        assert_eq!(out["events_omitted"], 0);
        assert_eq!(out["events_from_seq"], 10);
        assert!(out.get("events_note").is_none());
        assert_eq!(out["events"][0]["text"], "fictional-1");
        assert_eq!(out["events"][0]["ts"], 10);
        assert!(out["events"][0].get("timestamp").is_none());
    }

    #[test]
    fn summarize_incremental_keeps_new_events_after_since() {
        let events = vec![
            event(10, "fictional-old"),
            event(20, "fictional-mid"),
            event(30, "fictional-new"),
        ];
        let out = summarize(session(), &[history(&events)], 10, true).unwrap();
        assert_eq!(out["last_seq"], 30);
        assert_eq!(out["events_omitted"], 0);
        assert_eq!(out["events"].as_array().unwrap().len(), 2);
        assert_eq!(out["events"][0]["text"], "fictional-mid");
        assert_eq!(out["events"][1]["text"], "fictional-new");
        assert!(out.get("events_note").is_none());
    }

    #[test]
    fn summarize_reads_ai_message_from_ops() {
        let events = vec![json!({
            "type":"ai_message",
            "timestamp":10,
            "ops":[{"op":"set","path":"/message","value":"fictional-from-ops"}]
        })];
        let out = summarize(session(), &[history(&events)], 0, true).unwrap();
        assert_eq!(out["last_ai_message"], "fictional-from-ops");
    }

    #[test]
    fn summarize_idle_caught_up_without_state_is_not_pending() {
        let events = vec![event(10, "fictional-only-message")];
        let out = summarize(session(), &[history(&events)], 0, true).unwrap();
        assert_eq!(out["history_pending"], false);
    }

    #[test]
    fn summarize_status_bar_sub_type_marks_limit_reached() {
        let events = vec![json!({
            "type":"status_bar",
            "timestamp":10,
            "status":"done",
            "sub_type":"exceeded_upper_limit"
        })];
        let out = summarize(session(), &[history(&events)], 0, true).unwrap();
        assert_eq!(out["effective_state"], "LIMIT_REACHED");
        assert_eq!(out["limit_reached"], true);
    }
    /// 临时验证：真实 get 响应的体积与事件条数。
    #[tokio::test]
    #[ignore]
    async fn probe_verify() {
        let client = Client::configured().unwrap();
        let page = client.list_workspace_sessions(1, 20, None).await.unwrap();
        let mut lines = Vec::new();
        let mut over16 = 0;
        let mut over128 = 0;
        for session in page.sessions.iter() {
            let body = client.get_aide_session(&session.session_id, 0).await.unwrap();
            let text = serde_json::to_string(&body).unwrap();
            let bytes = text.chars().count();
            if bytes > 16 * 1024 { over16 += 1; }
            if bytes > 128 * 1024 { over128 += 1; }
            let events = body["events"].as_array().map(|a| a.len()).unwrap_or(0);
            let omitted = body["events_omitted"].as_u64().unwrap_or(0);
            let last = body["last_ai_message"].as_str().map(|s| s.chars().count()).unwrap_or(0);
            lines.push(format!("bytes={bytes} events={events} omitted={omitted} last_ai_chars={last}"));
        }
        lines.push(format!("over16k={over16} over128k={over128} total={}", page.sessions.len()));
        std::fs::write("/tmp/aide_verify.txt", lines.join("\n")).unwrap();
    }
}
