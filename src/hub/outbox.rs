//! Bounded per-client outbound queue.

use super::*;

#[derive(Clone)]
pub(super) struct Outbox {
    /// 连接级唯一标识：发布合并槽用它做键，避免 Arc 指针被分配器复用后串槽。
    pub(super) id: u64,
    pub(super) inner: Arc<StdMutex<OutInner>>,
    wake: Arc<Notify>,
}

static NEXT_OUTBOX_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// 整表任务快照的队列槽：同一客户端只留最新一份。
const SNAPSHOT_SLOT: &str = "tasks";

pub(super) struct OutInner {
    pub(super) q: VecDeque<OutItem>,
    dead: Option<String>,
    closed: bool,
    /// 最近一次发出（或排队）的整表快照指纹，同内容不再重发。
    snapshot: Option<u64>,
}

pub(super) struct OutItem {
    pub(super) frame: Bytes,
    pub(super) job: Option<String>,
    pub(super) droppable: bool,
    /// 整表快照这类大帧：排在对话与进度之后写出。
    bulk: bool,
    slot: Option<&'static str>,
}

impl Outbox {
    pub(super) fn new() -> Self {
        Self {
            id: NEXT_OUTBOX_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            inner: Arc::new(StdMutex::new(OutInner {
                q: VecDeque::new(),
                dead: None,
                closed: false,
                snapshot: None,
            })),
            wake: Arc::new(Notify::new()),
        }
    }

    pub(super) fn is_closed(&self) -> bool {
        let g = self.inner.lock().unwrap();
        g.closed || g.dead.is_some()
    }

    /// Live Prog coalesces to `PROG_KEEP`. Droppable frames stay under `OUT_SOFT`
    /// by dropping the oldest. Sys/Msg/Ok/Err/Presence/Job/终态 are not droppable
    /// and are never a reason to drop the peer. Presence and DevicePing keep
    /// only the latest queued frame (`slot`) and do not consume `PROG_KEEP`.
    /// The task snapshot keeps only the newest queued one and is skipped when it
    /// repeats the last sent one. `Ok(false)` means nothing was queued.
    pub(super) fn push(
        &self,
        frame: Bytes,
        job: Option<String>,
        droppable: bool,
        slot: Option<&'static str>,
        bulk: bool,
    ) -> Result<bool, String> {
        let mut g = self.inner.lock().unwrap();
        if let Some(why) = &g.dead {
            return Err(why.clone());
        }
        if g.closed {
            return Err("连接已关".into());
        }
        if slot == Some(SNAPSHOT_SLOT) {
            let digest = digest_of(&frame);
            if g.snapshot == Some(digest) {
                return Ok(false);
            }
            g.snapshot = Some(digest);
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
            bulk,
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
        Ok(true)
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
                if let Some(index) = g.q.iter().position(|item| !item.bulk) {
                    if let Some(item) = g.q.remove(index) {
                        return Some(item.frame);
                    }
                }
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

pub(super) fn classify(msg: &ServerMsg) -> (Option<String>, bool, Option<&'static str>, bool) {
    match msg {
        ServerMsg::Prog {
            phase: Phase::Note | Phase::Pulse,
            ..
        } => (None, true, None, false),
        ServerMsg::Prog {
            phase: Phase::Thinking | Phase::Streaming | Phase::Replace,
            job_id,
            ..
        } => (Some(job_id.clone()), true, None, false),
        ServerMsg::Presence { .. } => (None, false, Some("presence"), false),
        ServerMsg::DevicePing { .. } => (None, true, Some("ping"), false),
        // 整表快照按 KB 计，走广域链路要写好几秒：只留最新一份，且让对话先走。
        ServerMsg::Tasks { .. } | ServerMsg::TasksPacked { .. } => {
            (None, false, Some(SNAPSHOT_SLOT), true)
        }
        _ => (None, false, None, false),
    }
}

fn digest_of(frame: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    frame.hash(&mut hasher);
    hasher.finish()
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
            tasks: &'a [&'a rumi_core::protocol::Task],
            #[serde(skip_serializing_if = "Option::is_none")]
            pool: &'a Option<rumi_core::protocol::TaskPool>,
        },
    }

    // send_tasks orders newest first. Only the wire snapshot is shortened;
    // persisted tasks and their verification details are never changed.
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
        Ok(frame) => out.push(frame, None, false, None, false).err(),
        Err(error) => Some(format!("发送错误通知失败：{error}")),
    }
}

pub(super) fn deliver(out: &Outbox, msg: &ServerMsg) -> Option<String> {
    deliver_if_changed(out, msg).err()
}

/// 同 [`deliver`]，另外回答「这次是否真的排进了队列」：整表快照与上一份相同时回 `Ok(false)`，
/// 发布侧据此不再为没变化的快照等待。
pub(super) fn deliver_if_changed(out: &Outbox, msg: &ServerMsg) -> Result<bool, String> {
    let (frame, notice) = match delivery_frame(msg) {
        Ok(framed) => framed,
        Err(error) => {
            let error = format!("发送载荷被拒绝：{error}");
            if let Some(failed) = delivery_notice(out, error.clone()) {
                return Err(failed);
            }
            return Err(error);
        }
    };
    if let Some(notice) = notice {
        if let Some(error) = delivery_notice(out, notice) {
            return Err(error);
        }
    }
    let (job, droppable, slot, bulk) = classify(msg);
    out.push(frame, job, droppable, slot, bulk)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(text: &str) -> Bytes {
        Bytes::from(text.as_bytes().to_vec())
    }

    fn snapshot(text: &str) -> Bytes {
        frame(text)
    }

    #[tokio::test]
    async fn chat_frames_leave_before_queued_snapshots() {
        let out = Outbox::new();
        out.push(snapshot("snapshot"), None, false, Some(SNAPSHOT_SLOT), true)
            .unwrap();
        out.push(frame("chat"), None, false, None, false).unwrap();
        out.close();
        assert_eq!(out.next_frame().await.as_deref(), Some(&b"chat"[..]));
        assert_eq!(out.next_frame().await.as_deref(), Some(&b"snapshot"[..]));
        assert!(out.next_frame().await.is_none());
    }

    #[tokio::test]
    async fn only_the_newest_snapshot_waits_in_the_queue() {
        let out = Outbox::new();
        out.push(snapshot("old"), None, false, Some(SNAPSHOT_SLOT), true)
            .unwrap();
        out.push(snapshot("new"), None, false, Some(SNAPSHOT_SLOT), true)
            .unwrap();
        out.close();
        assert_eq!(out.next_frame().await.as_deref(), Some(&b"new"[..]));
        assert!(out.next_frame().await.is_none());
    }

    #[tokio::test]
    async fn repeated_snapshot_is_not_queued_again() {
        let out = Outbox::new();
        let first = out.push(snapshot("same"), None, false, Some(SNAPSHOT_SLOT), true);
        let again = out.push(snapshot("same"), None, false, Some(SNAPSHOT_SLOT), true);
        assert!(first.unwrap());
        assert!(!again.unwrap());
        out.close();
        assert_eq!(out.next_frame().await.as_deref(), Some(&b"same"[..]));
        assert!(out.next_frame().await.is_none());
    }

    #[test]
    fn task_snapshots_are_bulk_and_coalesce() {
        let msg = ServerMsg::Tasks {
            tasks: Vec::new(),
            pool: None,
        };
        assert_eq!(classify(&msg), (None, false, Some(SNAPSHOT_SLOT), true));
    }
}
