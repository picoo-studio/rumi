use super::{Client, Error, Session};
use serde_json::{json, Value};
use std::collections::HashSet;

/// 增量事件一次回传的 JSON 字符预算；超了从最早的事件整条让位，不裁单条正文。
/// 8K：分档后真实会话的 get 响应中位约 5KB，8K 只在长轮次上触发省略。
pub(crate) const GET_EVENTS_MAX_CHARS: usize = 8 * 1024;
/// 分档正文上限（字符）：各事件类型对「判断进展」的价值不同，给不同额度。
const EVENT_MESSAGE_MAX_CHARS: usize = 200;
const EVENT_THINK_HEAD_MAX_CHARS: usize = 60;
const EVENT_TOOL_USE_MAX_CHARS: usize = 200;
const EVENT_TOOL_RESULT_MAX_CHARS: usize = 400;
/// 最终回复单独给足：旧口径下它被结构化瘦身砍到 400 字，累计丢过 2.4 万字。
const LAST_AI_MESSAGE_MAX_CHARS: usize = 2000;
/// history 单行正文上限（字符）：够看清内容，又不会一行顶满上下文。
pub(crate) const HISTORY_LINE_MAX_CHARS: usize = 200;
/// history 一次回传的 JSON 字符预算；与 get 的 events 预算分开，避免整页历史顶满上下文。
const HISTORY_MAX_CHARS: usize = 16 * 1024;

impl Client {
    pub async fn readonly_list_sessions(&self, page: u32, size: u32) -> Result<Value, Error> {
        let sessions = self.list_workspace_sessions(page, size, None).await?;
        let mut body = serde_json::to_value(sessions).map_err(|_| Error::Response)?;
        for session in body["sessions"].as_array_mut().into_iter().flatten() {
            if let Some(object) = session.as_object_mut() {
                if let Some(session_id) = object.remove("sessionId") {
                    object.insert("session_id".into(), session_id);
                }
            }
        }
        body["page"] = json!(page);
        body["size"] = json!(size);
        Ok(body)
    }

    pub async fn readonly_get_session(&self, session_id: &str, since: u64) -> Result<Value, Error> {
        self.get_aide_session(session_id, since).await
    }

    pub async fn readonly_history(
        &self,
        session_id: &str,
        page: u32,
        size: u32,
    ) -> Result<Value, Error> {
        self.workspace_session(session_id).await?;
        self.condensed_history(session_id, page, size).await
    }

    pub(crate) async fn workspace_session(&self, session_id: &str) -> Result<Session, Error> {
        let sessions = self
            .list_workspace_sessions(1, 100, Some(&[session_id.to_owned()]))
            .await?;
        sessions
            .sessions
            .into_iter()
            .find(|session| session.session_id == session_id)
            .ok_or_else(|| {
                Error::Rejected("当前 AIDE 工作区未找到此会话；请核对会话号及工作区".into())
            })
    }

    pub(crate) async fn condensed_history(
        &self,
        session_id: &str,
        page: u32,
        size: u32,
    ) -> Result<Value, Error> {
        let history = self
            .get_chat_message_history(session_id, page, size)
            .await?;
        let mut body = condense_history(&history.messages, HISTORY_MAX_CHARS);
        body["total"] = json!(history.total);
        body["page"] = json!(page);
        body["size"] = json!(size);
        Ok(body)
    }

    /// Cursor is event time, never history seq.
    pub async fn get_aide_session(&self, session_id: &str, since: u64) -> Result<Value, Error> {
        let session = self.workspace_session(session_id).await?;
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
fn condense_history(messages: &[Value], max_chars: usize) -> Value {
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
    let attachments = event_attachments(event);
    if !attachments.is_empty() {
        row["attachments"] = json!(attachments);
    }
    row
}

fn event_text(event: &Value) -> String {
    if let Some(message) = event_message(event) {
        return message.to_string();
    }
    if let Some(text) = message_item_text(event) {
        return text;
    }
    for key in ["text", "content"] {
        if let Some(text) = event[key].as_str() {
            return text.to_string();
        }
    }
    event.to_string()
}

fn message_items(event: &Value) -> Option<&[Value]> {
    event["message"]
        .as_array()
        .or_else(|| event["message_content"].as_array())
        .map(Vec::as_slice)
}

fn message_item_text(event: &Value) -> Option<String> {
    let items = message_items(event)?;
    Some(
        items
            .iter()
            .filter(|item| item["type"] == "text")
            .filter_map(|item| item["displayText"].as_str())
            .collect(),
    )
}

fn event_attachments(event: &Value) -> Vec<Value> {
    let mut attachments = Vec::new();
    for item in message_items(event).unwrap_or_default() {
        let payload = &item["payload"];
        let (kind, key) = match item["type"].as_str() {
            Some("asset") if payload["sub_type"] == "file" => ("file", "path"),
            Some("image") => ("image", "url"),
            _ => continue,
        };
        let Some(reference) = payload[key]
            .as_str()
            .filter(|value| !value.trim().is_empty())
        else {
            continue;
        };
        let mut attachment = json!({"type":kind});
        attachment[key] = json!(reference);
        if let Some(name) = payload["name"]
            .as_str()
            .or_else(|| item["displayText"].as_str())
        {
            attachment["name"] = json!(name);
        }
        if !attachments.contains(&attachment) {
            attachments.push(attachment);
        }
    }
    if event["type"] == "ai_message" {
        for part in event_message(event)
            .unwrap_or_default()
            .split("<ref_file>")
            .skip(1)
        {
            let Some((path, _)) = part.split_once("</ref_file>") else {
                continue;
            };
            let path = path.trim();
            if !path.is_empty()
                && !attachments
                    .iter()
                    .any(|attachment| attachment["path"] == path)
            {
                attachments.push(json!({"type":"file", "path":path}));
            }
        }
    }
    attachments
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

/// 只留 type+ts 的事件：这类事件对进度判断没有正文价值。
fn metadata_only(kind: &str) -> bool {
    matches!(kind, "status_bar" | "context_growth_update") || kind.starts_with("subagent_")
}

/// 从 ops 里取正文：ai_message/think 拿 `set` 的字符串值，thoughts 拿 value[0].description。
fn ops_body<'a>(event: &'a Value, kind: &str) -> Option<&'a str> {
    let ops = event["ops"].as_array()?;
    match kind {
        "thoughts" => ops.iter().find_map(|op| {
            op["value"]
                .as_array()
                .and_then(|items| items.first().and_then(|item| item["description"].as_str()))
        }),
        _ => ops.iter().find_map(|op| op["value"].as_str()),
    }
}

/// 截断字符串，保留可读的省略说明。
fn clip_text(text: &str, cap: usize) -> String {
    let count = text.chars().count();
    if count <= cap {
        return text.to_string();
    }
    format!(
        "{}…（+{} 字）",
        text.chars().take(cap).collect::<String>(),
        count - cap
    )
}

/// think 只留首行前 60 字：够看出在做什么，又不占窗口。
fn think_head(text: &str) -> String {
    let first = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    clip_text(first.trim(), EVENT_THINK_HEAD_MAX_CHARS)
}

/// 把正文类字段压到额度：字符串截断，结构化参数退化成截断后的文本。
fn cap_body_fields(map: &mut serde_json::Map<String, Value>, cap: usize) {
    for key in ["text", "message", "input", "args", "diff"] {
        let Some(field) = map.get_mut(key) else {
            continue;
        };
        match field {
            Value::String(text) => {
                if text.chars().count() > cap {
                    *text = clip_text(text, cap);
                }
            }
            Value::Object(_) | Value::Array(_) => {
                let encoded = serde_json::to_string(field).unwrap_or_default();
                if encoded.chars().count() > cap {
                    *field = json!(clip_text(&encoded, cap));
                }
            }
            _ => {}
        }
    }
}

/// 事件拍平：把散在 ops 里的正文提到 `text`，去掉可推导的包装字段，再按类型分档。
/// think/thoughts 只留摘要（思考正文对判断进展无用），ai_message 与工具输出留额度内文本。
pub(crate) fn condense_get_event(event: &Value) -> Value {
    let mut out = event.as_object().cloned().unwrap_or_default();
    out.remove("event_id");
    out.remove("streaming");
    out.remove("ops");
    if let Some(ts) = out.remove("timestamp") {
        out.insert("ts".into(), ts);
    }
    let kind = out
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let ts = out.get("ts").cloned().unwrap_or(Value::Null);
    if metadata_only(&kind) || kind == "thoughts" {
        // 只留 type 与 ts：正文对判断进展没有价值。
        return json!({"type": kind, "ts": ts});
    }
    if let Some(text) = ops_body(event, &kind).or_else(|| event["message"].as_str()) {
        // 正文已在 message 里时不重复带两份。
        if out.get("message").and_then(Value::as_str) == Some(text) {
            out.remove("message");
        }
        let text = if kind == "think" {
            think_head(text)
        } else {
            text.to_string()
        };
        out.insert("text".into(), json!(text));
    }
    let attachments = event_attachments(event);
    if !attachments.is_empty() {
        if let Some(text) = message_item_text(event) {
            if out.get("message").is_some_and(Value::is_array) {
                out.remove("message");
            }
            out.remove("message_content");
            if !text.is_empty() {
                out.entry("text").or_insert_with(|| json!(text));
            }
        }
        out.insert("attachments".into(), json!(attachments));
    }
    let cap = match kind.as_str() {
        "ai_message" => EVENT_MESSAGE_MAX_CHARS,
        "tool_use" => EVENT_TOOL_USE_MAX_CHARS,
        _ => EVENT_TOOL_RESULT_MAX_CHARS,
    };
    cap_body_fields(&mut out, cap);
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
    let mut last_attachments = Vec::new();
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
                    last_attachments.clear();
                }
            }
            Some("ai_message") => {
                last_message = event_message(event)
                    .map(str::to_owned)
                    .or_else(|| message_item_text(event).filter(|text| !text.is_empty()));
                for attachment in event_attachments(event) {
                    if !last_attachments.contains(&attachment) {
                        last_attachments.push(attachment);
                    }
                }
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
    // 最终回复单独给足额度：尾部事件里的 ai_message 只留摘要，正文靠这个字段。
    let last_message = last_message.map(|text| clip_text(&text, LAST_AI_MESSAGE_MAX_CHARS));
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
    if !last_attachments.is_empty() {
        body["last_ai_attachments"] = json!(last_attachments);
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
    event["ts"].as_u64().or_else(|| event["timestamp"].as_u64())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_and_get_keep_attachment_locations_separate_from_clipped_text() {
        let path = "/mnt/nas/cloud_data/attachments/report.csv";
        let url = "https://example.com/preview.png?version=1";
        let event = json!({
            "type":"user_message","timestamp":10,"message":[
                {"type":"text","displayText":"x".repeat(500)},
                {"type":"asset","displayText":"report.csv","payload":{"sub_type":"file","path":path}},
                {"type":"image","displayText":"preview.png","payload":{"url":url}}
            ]
        });
        let history = condense_history(&[json!({"event":event})], HISTORY_MAX_CHARS);
        let row = &history["messages"][0];
        assert_eq!(row["clipped"], true);
        assert_eq!(row["attachments"][0]["path"], path);
        assert_eq!(row["attachments"][1]["url"], url);
        let compact = condense_get_event(&event);
        assert_eq!(compact["attachments"], row["attachments"]);
        assert!(compact.get("message").is_none());
    }

    #[test]
    fn latest_reply_keeps_file_references_beyond_text_limit_and_cursor() {
        let path = "artifacts/result.csv";
        let reply = json!({
            "type":"ai_message","timestamp":20,"ops":[
                {"op":"set","path":"/message",
                 "value":format!("{} <ref_file>{path}</ref_file>", "x".repeat(2500))}
            ]
        });
        let session = Session {
            session_id: "SES_123456".into(),
            title: None,
            status: Some("IDLE".into()),
            extra: Default::default(),
        };
        let body = summarize(session, &[reply], 20, true).unwrap();
        assert_eq!(body["events"], json!([]));
        assert!(!body["last_ai_message"].as_str().unwrap().contains(path));
        assert_eq!(
            body["last_ai_attachments"],
            json!([{"type":"file","path":path}])
        );
    }
}
