use super::{Client, Error, Session};
use serde_json::{json, Value};
use std::collections::HashSet;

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
}

fn collect(value: &Value, events: &mut Vec<Value>) -> Result<(), Error> {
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
                last_message = event["message"].as_str();
            }
            Some("ai_question") => question = event.clone(),
            Some("status_bar") if event["exceeded_upper_limit"] == true => limit = true,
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
    let history_pending = !caught_up || (status == "IDLE" && last_state != Some("IDLE"));
    let last_seq = events
        .iter()
        .map(|event| event["timestamp"].as_u64().unwrap())
        .max()
        .unwrap_or(0)
        .max(since);
    let incremental: Vec<_> = events
        .iter()
        .filter(|event| event["timestamp"].as_u64().unwrap() > since)
        .collect();
    Ok(json!({
        "session_id":session.session_id, "title":session.title,
        "effective_state":effective, "last_state":last_state,
        "history_pending":history_pending, "last_ai_message":last_message,
        "pending_question":question, "limit_reached":limit,
        "last_seq":last_seq, "events":incremental
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(status: &str) -> Session {
        serde_json::from_value(json!({"sessionId":"fictional-session","status":status})).unwrap()
    }

    fn history(events: Value) -> Vec<Value> {
        vec![json!({"seq":9999,"content":{"type":"chat:msg","payload":events}})]
    }

    #[test]
    fn aide_read_deduplicates_replayed_events_and_uses_timestamp_cursor() {
        let event = json!({"event":{"type":"ai_message", "event_id":"fictional-event",
            "message":"full fictional result", "timestamp":42}});
        let messages = history(json!([
            {"event":{"type":"state","state":"IDLE","timestamp":43}},
            event, event
        ]));
        let value = summarize(session("IDLE"), &messages, 41, true).unwrap();
        assert_eq!(value["last_seq"], 43);
        assert_eq!(value["events"].as_array().unwrap().len(), 2);
        assert_eq!(value["last_ai_message"], "full fictional result");
        assert_eq!(value["history_pending"], false);
        let value = summarize(session("IDLE"), &messages, 43, true).unwrap();
        assert!(value["events"].as_array().unwrap().is_empty());
        assert_eq!(value["last_ai_message"], "full fictional result");
        assert_eq!(value["last_seq"], 43);
    }

    #[test]
    fn aide_read_live_status_and_history_lag_do_not_complete_old_turns() {
        let messages = history(json!([
            {"event":{"type":"state","state":"IDLE","timestamp":1}},
            {"event":{"type":"ai_message","message":"old result","timestamp":2}},
            {"event":{"type":"state","state":"RUNNING","timestamp":3}}
        ]));
        for status in ["IDLE", "RUNNING", "ERROR", "STOPPED"] {
            let value = summarize(session(status), &messages, 0, true).unwrap();
            assert_eq!(value["effective_state"], status);
            assert!(value["last_ai_message"].is_null());
            if status == "IDLE" {
                assert_eq!(value["history_pending"], true);
            }
        }
        let value = summarize(session("IDLE"), &[], 42, false).unwrap();
        assert_eq!(value["history_pending"], true);
        assert_eq!(value["last_seq"], 42);
    }

    #[test]
    fn aide_read_preserves_question_and_limit_without_answering() {
        let question = json!({"event":{"type":"ai_question", "timestamp":7,
            "questions":[{"id":"fictional-question","options":[{"value":"fictional-choice"}]}]}});
        let messages = history(json!([question]));
        let value = summarize(session("AWAITING_INPUT"), &messages, 0, true).unwrap();
        assert_eq!(
            value["pending_question"]["questions"][0]["id"],
            "fictional-question"
        );
        let value = summarize(session("IDLE"), &messages, 0, true).unwrap();
        assert!(value["pending_question"].is_null());
        let messages = history(json!([
            {"event":{"type":"status_bar","exceeded_upper_limit":true,"timestamp":8}},
            {"event":{"type":"state","state":"IDLE","timestamp":9}}
        ]));
        assert_eq!(
            summarize(session("IDLE"), &messages, 0, true).unwrap()["effective_state"],
            "LIMIT_REACHED"
        );
        assert!(summarize(
            session("IDLE"),
            &history(json!([{"event":{"type":"ai_message","message":"missing time"}}])),
            0,
            true
        )
        .is_err());
    }
}
