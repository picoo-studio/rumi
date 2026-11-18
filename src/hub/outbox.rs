//! Bounded per-client outbound queue.

use super::*;

#[derive(Clone)]
pub(super) struct Outbox {
    pub(super) inner: Arc<StdMutex<OutInner>>,
    wake: Arc<Notify>,
}

pub(super) struct OutInner {
    pub(super) q: VecDeque<OutItem>,
    dead: Option<String>,
    closed: bool,
}

pub(super) struct OutItem {
    pub(super) frame: Bytes,
    pub(super) job: Option<String>,
    pub(super) droppable: bool,
    slot: Option<&'static str>,
}

impl Outbox {
    pub(super) fn new() -> Self {
        Self {
            inner: Arc::new(StdMutex::new(OutInner {
                q: VecDeque::new(),
                dead: None,
                closed: false,
            })),
            wake: Arc::new(Notify::new()),
        }
    }

    /// Live Prog coalesces to `PROG_KEEP`. Droppable frames stay under `OUT_SOFT`
    /// by dropping the oldest. Sys/Msg/Ok/Err/Presence/Job/终态 are not droppable
    /// and are never a reason to drop the peer. Presence and DevicePing keep
    /// only the latest queued frame (`slot`) and do not consume `PROG_KEEP`.
    pub(super) fn push(
        &self,
        frame: Bytes,
        job: Option<String>,
        droppable: bool,
        slot: Option<&'static str>,
    ) -> Result<(), String> {
        let mut g = self.inner.lock().unwrap();
        if let Some(why) = &g.dead {
            return Err(why.clone());
        }
        if g.closed {
            return Err("连接已关".into());
        }
        if let Some(slot) = slot {
            g.q.retain(|item| item.slot != Some(slot));
        }
        if let Some(id) = &job {
            g.q.retain(|item| item.job.as_deref() != Some(id.as_str()));
            let mut extra = g.q.iter().filter(|item| item.job.is_some()).count();
            while extra >= PROG_KEEP {
                if let Some(i) = g.q.iter().position(|item| item.job.is_some()) {
                    g.q.remove(i);
                    extra -= 1;
                } else {
                    break;
                }
            }
        }
        g.q.push_back(OutItem {
            frame,
            job,
            droppable,
            slot,
        });
        while g.q.iter().filter(|item| item.droppable).count() > OUT_SOFT {
            let Some(i) = g.q.iter().position(|item| item.droppable) else {
                break;
            };
            g.q.remove(i);
        }
        drop(g);
        self.wake.notify_one();
        Ok(())
    }

    pub(super) fn close(&self) {
        self.inner.lock().unwrap().closed = true;
        self.wake.notify_waiters();
    }

    pub(super) fn mark_dead(&self, why: &str) {
        let mut g = self.inner.lock().unwrap();
        if g.dead.is_none() {
            g.dead = Some(why.to_string());
        }
        g.closed = true;
        drop(g);
        self.wake.notify_waiters();
    }

    pub(super) async fn next_frame(&self) -> Option<Bytes> {
        loop {
            {
                let mut g = self.inner.lock().unwrap();
                if let Some(item) = g.q.pop_front() {
                    return Some(item.frame);
                }
                if g.closed || g.dead.is_some() {
                    return None;
                }
            }
            self.wake.notified().await;
        }
    }

    /// Transient write errors are retried. A closed peer (broken pipe / reset) is the only
    /// write failure that marks the outbox dead.
    pub(super) async fn drain(
        self,
        write: &mut tokio::net::tcp::OwnedWriteHalf,
    ) -> Result<(), String> {
        while let Some(frame) = self.next_frame().await {
            let mut tries = 0u32;
            loop {
                match write_frame(write, &frame).await {
                    Ok(()) => break,
                    Err(e) if write_transient(&e) && tries < WRITE_TRIES => {
                        tries += 1;
                        tokio::time::sleep(std::time::Duration::from_millis(20 * u64::from(tries)))
                            .await;
                    }
                    Err(e) => {
                        let why = format!("写出失败 ({e})");
                        self.mark_dead(&why);
                        return Err(why);
                    }
                }
            }
        }
        Ok(())
    }
}

pub(super) fn write_transient(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::WouldBlock
            | std::io::ErrorKind::TimedOut
            | std::io::ErrorKind::Interrupted
    )
}

pub(super) fn classify(msg: &ServerMsg) -> (Option<String>, bool, Option<&'static str>) {
    match msg {
        ServerMsg::Prog {
            phase: Phase::Note | Phase::Pulse,
            ..
        } => (None, true, None),
        ServerMsg::Prog {
            phase: Phase::Thinking | Phase::Streaming | Phase::Replace,
            job_id,
            ..
        } => (Some(job_id.clone()), true, None),
        ServerMsg::Presence { .. } => (None, false, Some("presence")),
        ServerMsg::DevicePing { .. } => (None, true, Some("ping")),
        _ => (None, false, None),
    }
}

fn delivery_frame(msg: &ServerMsg) -> std::io::Result<(Bytes, Option<String>)> {
    let error = match frame_of(msg) {
        Ok(frame) => return Ok((frame, None)),
        Err(error) => error,
    };
    let ServerMsg::Tasks { tasks, pool } = msg else {
        return Err(error);
    };

    #[derive(Serialize)]
    #[serde(tag = "t", rename_all = "snake_case")]
    enum Snapshot<'a> {
        Tasks {
            tasks: &'a [&'a crate::protocol::Task],
            #[serde(skip_serializing_if = "Option::is_none")]
            pool: &'a Option<crate::protocol::TaskPool>,
        },
    }

    // send_tasks orders newest first. Only the wire snapshot is shortened;
    // persisted tasks and their evidence are never changed.
    let mut kept: Vec<_> = tasks.iter().filter(|task| frame_of(task).is_ok()).collect();
    loop {
        match frame_of(&Snapshot::Tasks { tasks: &kept, pool }) {
            Ok(frame) => {
                let omitted = tasks.len() - kept.len();
                return Ok((
                    frame,
                    Some(format!(
                        "任务快照已裁剪：省略 {omitted} 条旧记录或超大记录，持久记录未改动；{error}"
                    )),
                ));
            }
            Err(error) if kept.is_empty() => return Err(error),
            Err(_) => {
                kept.truncate(kept.len() / 2);
            }
        }
    }
}

fn delivery_notice(out: &Outbox, message: String) -> Option<String> {
    crate::log_err_here(&message);
    match frame_of(&ServerMsg::Err { message }) {
        Ok(frame) => out.push(frame, None, false, None).err(),
        Err(error) => Some(format!("发送错误通知失败：{error}")),
    }
}

pub(super) fn deliver(out: &Outbox, msg: &ServerMsg) -> Option<String> {
    let (frame, notice) = match delivery_frame(msg) {
        Ok(framed) => framed,
        Err(error) => return delivery_notice(out, format!("发送载荷被拒绝：{error}")),
    };
    if let Some(notice) = notice {
        if let Some(error) = delivery_notice(out, notice) {
            return Some(error);
        }
    }
    let (job, droppable, slot) = classify(msg);
    out.push(frame, job, droppable, slot).err()
}

pub(super) fn leave_text(data: &Path, name: &str, why: Option<&str>) -> String {
    match why.map(str::trim).filter(|w| !w.is_empty()) {
        Some(w) => {
            let path = crate::log_err(data, &format!("{name} 离开: {w}"));
            format!("{name} 离开: {w} · {path}")
        }
        None => format!("{name} 离开"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Task, MAX_FRAME};

    fn task(id: &str, result: String) -> Task {
        serde_json::from_value(serde_json::json!({
            "id": id, "job_id": id, "scope": "room", "peer": null,
            "from": "fictional-requester", "runner": "fictional-worker",
            "title": id, "status": "done", "result": result, "updated_ms": 0
        }))
        .unwrap()
    }

    fn queued(out: &Outbox) -> Vec<ServerMsg> {
        out.inner
            .lock()
            .unwrap()
            .q
            .iter()
            .map(|item| {
                assert!(item.frame.len() <= MAX_FRAME + 4);
                serde_json::from_slice(&item.frame[4..]).unwrap()
            })
            .collect()
    }

    #[test]
    fn oversized_tasks_snapshot_omits_large_records_without_mutating_source() {
        let out = Outbox::new();
        let msg = ServerMsg::Tasks {
            tasks: vec![
                task(
                    "fictional-large",
                    "证据".repeat(MAX_FRAME / "证据".len() + 1),
                ),
                task("fictional-small", "完整结果".into()),
            ],
            pool: Some(crate::protocol::TaskPool {
                slots: vec![None; crate::protocol::BACKGROUND_SLOTS],
                devices: Vec::new(),
                queued: 0,
                turns: vec![],
            }),
        };
        assert!(deliver(&out, &msg).is_none());
        let messages = queued(&out);
        assert!(matches!(&messages[0], ServerMsg::Err { message }
            if message.contains("省略 1 条") && message.contains("frame too big")));
        assert!(
            matches!(&messages[1], ServerMsg::Tasks { tasks, pool: Some(_) }
            if tasks.len() == 1 && tasks[0].id == "fictional-small"
                && tasks[0].result == "完整结果")
        );
        assert!(matches!(&msg, ServerMsg::Tasks { tasks, .. }
            if tasks.len() == 2 && tasks[0].result.len() > MAX_FRAME));
        assert!(out.inner.lock().unwrap().dead.is_none());
    }

    #[test]
    fn aggregate_snapshot_keeps_newest_records_and_normal_snapshot_is_unchanged() {
        let tasks: Vec<_> = (0..3)
            .map(|n| task(&format!("fictional-{n}"), "x".repeat(MAX_FRAME / 2)))
            .collect();
        let msg = ServerMsg::Tasks { tasks, pool: None };
        let (frame, notice) = delivery_frame(&msg).unwrap();
        assert!(notice.unwrap().contains("省略 2 条"));
        assert!(
            matches!(serde_json::from_slice::<ServerMsg>(&frame[4..]).unwrap(),
            ServerMsg::Tasks { tasks, pool: None } if tasks.len() == 1 && tasks[0].id == "fictional-0")
        );

        let small = ServerMsg::Tasks {
            tasks: vec![task("fictional-normal", "unchanged".into())],
            pool: None,
        };
        let (frame, notice) = delivery_frame(&small).unwrap();
        assert!(notice.is_none());
        assert_eq!(frame, frame_of(&small).unwrap());
    }

    #[test]
    fn rejected_payload_reports_error_and_connection_can_deliver_next_message() {
        let out = Outbox::new();
        let huge = ServerMsg::Sys {
            text: "x".repeat(MAX_FRAME),
            ts: 0,
        };
        assert!(deliver(&out, &huge).is_none());
        assert!(deliver(
            &out,
            &ServerMsg::Sys {
                text: "next".into(),
                ts: 0
            }
        )
        .is_none());
        let messages = queued(&out);
        assert!(matches!(&messages[0], ServerMsg::Err { message }
            if message.contains("发送载荷被拒绝") && message.contains("frame too big")));
        assert!(matches!(&messages[1], ServerMsg::Sys { text, .. } if text == "next"));
        assert!(out.inner.lock().unwrap().dead.is_none());
    }

    fn presence(peers: &[&str]) -> ServerMsg {
        ServerMsg::Presence {
            peers: peers.iter().map(|s| (*s).to_string()).collect(),
            agents: Vec::new(),
            devices: Vec::new(),
            backends: Vec::new(),
        }
    }

    #[test]
    fn later_presence_replaces_queued_presence() {
        let out = Outbox::new();
        assert!(deliver(&out, &presence(&["fictional-a"])).is_none());
        assert!(deliver(&out, &presence(&["fictional-a", "fictional-b"])).is_none());
        let messages = queued(&out);
        assert_eq!(messages.len(), 1);
        assert!(matches!(
            &messages[0],
            ServerMsg::Presence { peers, .. }
                if peers == &["fictional-a".to_string(), "fictional-b".to_string()]
        ));
        assert!(out.inner.lock().unwrap().dead.is_none());
    }

    #[test]
    fn later_keepalive_ping_replaces_queued_ping() {
        let out = Outbox::new();
        assert!(deliver(
            &out,
            &ServerMsg::DevicePing {
                id: "fiction-ping-1".into()
            }
        )
        .is_none());
        assert!(deliver(
            &out,
            &ServerMsg::DevicePing {
                id: "fiction-ping-2".into()
            }
        )
        .is_none());
        let messages = queued(&out);
        assert_eq!(messages.len(), 1);
        assert!(matches!(
            &messages[0],
            ServerMsg::DevicePing { id } if id == "fiction-ping-2"
        ));
    }
}
