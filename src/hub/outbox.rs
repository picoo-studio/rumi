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
    /// and are never a reason to drop the peer.
    pub(super) fn push(
        &self,
        frame: Bytes,
        job: Option<String>,
        droppable: bool,
    ) -> Result<(), String> {
        let mut g = self.inner.lock().unwrap();
        if let Some(why) = &g.dead {
            return Err(why.clone());
        }
        if g.closed {
            return Err("连接已关".into());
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

pub(super) fn classify(msg: &ServerMsg) -> (Option<String>, bool) {
    match msg {
        ServerMsg::Prog {
            phase: Phase::Note | Phase::Pulse,
            ..
        } => (None, true),
        ServerMsg::Prog {
            phase: Phase::Thinking | Phase::Streaming | Phase::Replace,
            job_id,
            ..
        } => (Some(job_id.clone()), true),
        _ => (None, false),
    }
}

pub(super) fn deliver(out: &Outbox, msg: &ServerMsg) -> Option<String> {
    let frame = frame_of(msg).ok()?;
    let (job, droppable) = classify(msg);
    out.push(frame, job, droppable).err()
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
