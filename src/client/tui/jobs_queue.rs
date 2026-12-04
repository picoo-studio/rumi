//! jobs queue responsibility extracted from the event loop.

use super::*;

pub(super) fn stop_job(inflight: &mut Option<Inflight>) {
    if let Some(job) = inflight.as_ref() {
        let _ = job.cancel.send(true);
    }
}

pub(super) fn cancel_queued(queue: &mut VecDeque<JobReq>, id: &str) -> Option<JobReq> {
    let index = queue
        .iter()
        .position(|job| !job.reissue && job.job_id == id)?;
    queue.remove(index)
}

pub(super) fn drop_cleared_work(
    inflight: &mut Option<Inflight>,
    side: &mut Option<Inflight>,
    backgrounds: &mut HashMap<String, Inflight>,
    queue: &mut VecDeque<JobReq>,
    voices: &mut HashMap<String, (u64, JobReq, watch::Sender<bool>)>,
    scope: Scope,
    a: &str,
    b: &str,
    me: &str,
) {
    let hit = |job: &JobReq| !job.task && job_in_clear(job, scope, a, b, me);
    cancel_if(inflight, &hit);
    cancel_if(side, &hit);
    backgrounds.retain(|_, job| {
        if hit(&job.job) {
            let _ = job.cancel.send(true);
            false
        } else {
            true
        }
    });
    queue.retain(|job| !hit(job));
    voices.retain(|_, (_, job, cancel)| {
        if hit(job) {
            let _ = cancel.send(true);
            false
        } else {
            true
        }
    });
}

pub(super) fn cancel_if(slot: &mut Option<Inflight>, hit: &impl Fn(&JobReq) -> bool) {
    if slot.as_ref().is_some_and(|job| hit(&job.job)) {
        if let Some(job) = slot.take() {
            let _ = job.cancel.send(true);
        }
    }
}

pub(super) fn reject_queue(queue: &mut VecDeque<JobReq>, net: Option<&mpsc::Sender<ClientMsg>>) {
    let Some(tx) = net else {
        queue.clear();
        return;
    };
    for job in queue.drain(..) {
        // 待重新指派的旧 id 已经作废，Prog 会被 hub 丢掉。/stop 只清本地队列。
        if job.reissue || job.job_id.is_empty() {
            continue;
        }
        let _ = tx.try_send(prog(&job, Phase::Error, STOPPED.into()));
    }
}

pub(super) fn park_job(inflight: &mut Option<Inflight>, queue: &mut VecDeque<JobReq>) -> bool {
    let Some(cur) = inflight.take() else {
        return false;
    };
    let _ = cur.cancel.send(true);
    let mut job = cur.job;
    mark_reissue(&mut job);
    queue.push_front(job);
    true
}

/// 断线：inflight 放回队首，队列里已有的任务也改成待重新指派。与 /stop 清队列不同。
pub(super) fn suspend(
    inflight: &mut Option<Inflight>,
    side: &mut Option<Inflight>,
    backgrounds: &mut HashMap<String, Inflight>,
    queue: &mut VecDeque<JobReq>,
) -> bool {
    let parked = park_job(inflight, queue);
    let parked_side = park_job(side, queue);
    for (_, mut job) in backgrounds.drain() {
        let _ = job.cancel.send(true);
        mark_reissue(&mut job.job);
        queue.push_back(job.job);
    }
    let pending = queue.iter().any(|job| !job.reissue);
    for job in queue.iter_mut() {
        mark_reissue(job);
    }
    parked || parked_side || pending
}

pub(super) fn mark_reissue(job: &mut JobReq) {
    job.reissue = true;
    job.job_id.clear();
}

pub(super) fn retain_replayable(queue: &mut VecDeque<JobReq>, name: &str) {
    // 他人的工作由 hub 回池，独立任务与对话由 hub 维护，不由本席重新发起。
    queue.retain(|job| !job.reissue || (job.asker == name && !job.task && !job.chat));
}

pub(super) fn next_retry(
    inflight: &Option<Inflight>,
    queue: &mut VecDeque<JobReq>,
    online: bool,
) -> Option<JobReq> {
    if inflight.is_some() || !online {
        return None;
    }
    // 待重新指派的不能当活 job 启动，否则会对已作废的 id 发 Prog。
    if queue.front().is_some_and(|job| job.reissue) {
        return None;
    }
    let i = queue
        .iter()
        .position(|job| !job.foreground && !job.reissue)?;
    queue.remove(i)
}

pub(super) fn tracked(
    inflight: &Option<Inflight>,
    side: &Option<Inflight>,
    backgrounds: &HashMap<String, Inflight>,
    queue: &VecDeque<JobReq>,
    id: &str,
) -> bool {
    let live = |job: &JobReq| !job.reissue && !job.job_id.is_empty() && job.job_id == id;
    inflight.as_ref().is_some_and(|j| live(&j.job))
        || side.as_ref().is_some_and(|j| live(&j.job))
        || backgrounds.values().any(|j| live(&j.job))
        || queue.iter().any(live)
}

/// 收下 hub 投来的追问：只认本进程承载的 job（前台槽、任务线常驻槽、以及还在
/// queue 里没起跑的——起跑后第一个模型调用边界就会取走）。收下返回 true，
/// 由调用方在 false 时留日志：只认 inflight/side 会让任务线的追问被静默丢掉。
pub(super) fn absorb_followup(
    inflight: &Option<Inflight>,
    side: &Option<Inflight>,
    backgrounds: &HashMap<String, Inflight>,
    queue: &VecDeque<JobReq>,
    job_id: &str,
    id: &str,
    text: &str,
) -> bool {
    if !tracked(inflight, side, backgrounds, queue, job_id) {
        return false;
    }
    crate::agent::followup::push(job_id, id, text);
    true
}

/// 进本地队列：记下等待起点，cron 卡的跳过判据靠它。
pub(super) fn enqueue(queue: &mut VecDeque<JobReq>, job: JobReq) {
    let mut job = job;
    if job.queued_ms == 0 {
        job.queued_ms = rumi_core::protocol::now_ms();
    }
    queue.push_back(job);
}

/// cron 卡在本地队列等超过 grace 就丢掉，并给 hub 回一个跳过终态。
/// 定时任务下一轮会自己再来，堆在队列里只会让每一轮一起迟到；普通任务、
/// 重发帧、没记过时间的都不动。返回跳过的张数。
pub(super) fn skip_stale_cron(
    queue: &mut VecDeque<JobReq>,
    net: Option<&mpsc::Sender<ClientMsg>>,
    now: u64,
    grace_ms: u64,
) -> usize {
    let Some(tx) = net else {
        return 0;
    };
    let mut kept = VecDeque::with_capacity(queue.len());
    let mut skipped = 0;
    while let Some(job) = queue.pop_front() {
        let waited = if job.queued_ms == 0 {
            0
        } else {
            now.saturating_sub(job.queued_ms)
        };
        if job.cron && !job.reissue && waited >= grace_ms {
            skipped += 1;
            let text = format!(
                "{}（队列等待 {}s）",
                rumi_core::protocol::QUEUE_SKIPPED,
                waited / 1000
            );
            let _ = tx.try_send(prog(&job, Phase::Error, text));
        } else {
            kept.push_back(job);
        }
    }
    *queue = kept;
    skipped
}

pub(super) enum Admit {
    Start,
    Side,
    Queue,
    Skip,
}

pub(super) fn admit(busy: bool, side_busy: bool, foreground: bool, known: bool) -> Admit {
    if known {
        Admit::Skip
    } else if foreground {
        if side_busy {
            Admit::Queue
        } else {
            Admit::Side
        }
    } else if !busy {
        Admit::Start
    } else {
        Admit::Queue
    }
}

pub(super) fn take_foreground(queue: &mut VecDeque<JobReq>) -> Option<JobReq> {
    let i = queue.iter().position(|j| j.foreground && !j.reissue)?;
    queue.remove(i)
}

pub(super) fn fill_side(
    side: &mut Option<Inflight>,
    inflight: &Option<Inflight>,
    queue: &mut VecDeque<JobReq>,
    net: Option<&mpsc::Sender<ClientMsg>>,
    notes: &mpsc::UnboundedSender<Note>,
    bin: &std::path::Path,
    cwd: &std::path::Path,
    side_gen: &mut u64,
) {
    if side.is_some() {
        return;
    }
    let log = inflight
        .as_ref()
        .map(|main| main.log.clone())
        .unwrap_or_default();
    let Some(job) = take_foreground(queue) else {
        return;
    };
    let Some(net) = net.cloned() else {
        queue.push_front(job);
        return;
    };
    *side_gen = side_gen.wrapping_add(1);
    *side = Some(start_side(
        job,
        net,
        notes.clone(),
        bin,
        cwd,
        log,
        *side_gen,
    ));
}

pub(super) fn reconnect_toast(again: bool, resumed: bool) -> String {
    match (again, resumed) {
        (true, true) => "已重连 · 断线任务已重试".into(),
        (true, false) => "已重连".into(),
        (false, true) => "断线任务已重试".into(),
        _ => String::new(),
    }
}

pub(super) fn retry_fail(why: &str) -> String {
    format!("断线任务重试失败: {why}")
}

pub(super) struct Pump {
    pub(super) reissued: bool,
    pub(super) failed: Option<String>,
}

pub(super) fn note_retry_fail(ui: &mut UiState, why: &str) {
    let text = retry_fail(why);
    ui.toast = text.clone();
    ui.bubbles.push(Bubble {
        job_id: None,
        scope: Scope::Room,
        peer: None,
        kind: Kind::Sys,
        from: RUMI.into(),
        text,
        status: String::new(),
        phase: Phase::Done,
        ts: rumi_core::protocol::now_ms(),
        tag: String::new(),
        task_id: String::new(),
    });
}

pub(super) fn note_pump(ui: &mut UiState, pump: &Pump, again: bool, always: bool) {
    if let Some(why) = &pump.failed {
        let fail = retry_fail(why);
        ui.toast = if again {
            format!("已重连 · {fail}")
        } else {
            fail
        };
        ui.bubbles.push(Bubble {
            job_id: None,
            scope: Scope::Room,
            peer: None,
            kind: Kind::Sys,
            from: RUMI.into(),
            text: ui.toast.clone(),
            status: String::new(),
            phase: Phase::Done,
            ts: rumi_core::protocol::now_ms(),
            tag: String::new(),
            task_id: String::new(),
        });
        return;
    }
    if always || again || pump.reissued {
        ui.toast = reconnect_toast(again, pump.reissued);
    }
}

/// 等价的重新申请。asker 必须是自己，否则协议里伪造不了发起人。
pub(super) fn reissue_msg(job: &JobReq, name: &str) -> Result<ClientMsg, String> {
    if job.text.trim().is_empty() {
        return Err("任务内容是空的".into());
    }

    if job.asker != name {
        return Err("不是你发起的，需要对方重试".into());
    }
    if job.task || job.chat {
        return Err("独立任务或对话不会自动重放；请在任务面板核对后继续".into());
    }
    if !job.images.is_empty() {
        let (to, runner) = match job.scope {
            Scope::Room => (
                None,
                if job.rumi {
                    Some(RUMI.into())
                } else if !job.voice.is_empty() {
                    Some(job.voice.clone())
                } else {
                    None
                },
            ),
            Scope::Dm => (
                Some(
                    job.to
                        .clone()
                        .filter(|to| !to.is_empty())
                        .ok_or("私信对象丢了")?,
                ),
                None,
            ),
        };
        return Ok(ClientMsg::Ask {
            text: job.text.clone(),
            to,
            runner,
            images: job.images.clone(),
            id: String::new(),
        });
    }
    match job.scope {
        Scope::Room if job.rumi => Ok(ClientMsg::Say {
            text: job.text.clone(),
            ask: true,
            runner: Some(RUMI.into()),
            id: String::new(),
        }),
        Scope::Room => Ok(ClientMsg::Say {
            text: job.text.clone(),
            ask: true,
            runner: None,
            id: String::new(),
        }),
        Scope::Dm => {
            let Some(to) = job.to.clone().filter(|to| !to.is_empty()) else {
                return Err("私信对象丢了".into());
            };
            Ok(ClientMsg::Dm {
                to,
                text: job.text.clone(),
                ask: true,
                id: String::new(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(id: &str, reissue: bool) -> JobReq {
        JobReq {
            job_id: id.into(),
            runner: String::new(),
            scope: Scope::Room,
            asker: String::new(),
            to: None,
            text: String::new(),
            mcp_config: None,
            images: vec![],
            transcript: vec![],
            edit: false,
            rumi: false,
            review: false,
            reissue,
            voice: String::new(),
            prior: String::new(),
            duty: String::new(),
            chat: false,
            task: false,
            foreground: false,
            cron: false,
            queued_ms: 0,
            context_state: None,
            execution_device: String::new(),
            execution_role: String::new(),
        }
    }

    fn inflight(id: &str) -> Inflight {
        let (cancel, _) = watch::channel(false);
        Inflight {
            cancel,
            job: job(id, false),
            gen: 0,
            log: Arc::new(Mutex::new(RunLog::default())),
        }
    }

    /// 任务线的 job 跑在 backgrounds 里，追问必须能落到它的收件箱；
    /// queue 里的 job 还没起跑，但一定由本进程起，也要先收下。
    #[test]
    fn followup_reaches_the_inbox_for_every_slot_this_process_hosts() {
        let mut backgrounds: HashMap<String, Inflight> = HashMap::new();
        backgrounds.insert("tui-bg".into(), inflight("tui-bg"));
        let queue = VecDeque::from([job("tui-queued", false)]);
        let inflight_slot = Some(inflight("tui-main"));
        let side = Some(inflight("tui-side"));
        for id in ["tui-main", "tui-side", "tui-bg", "tui-queued"] {
            assert!(
                absorb_followup(
                    &inflight_slot,
                    &side,
                    &backgrounds,
                    &queue,
                    id,
                    "fu",
                    "问一句"
                ),
                "{id} 应算本进程承载"
            );
            let got = crate::agent::followup::drain(id);
            assert_eq!(got.len(), 1, "{id} 的追问应进收件箱");
            assert_eq!(got[0].text, "问一句");
        }
        // 不在本进程的 job 不收：发了也没处取，只会占收件箱。
        assert!(!absorb_followup(
            &inflight_slot,
            &side,
            &backgrounds,
            &queue,
            "tui-elsewhere",
            "fu",
            "问一句"
        ));
        assert!(crate::agent::followup::drain("tui-elsewhere").is_empty());
        // 重发帧不是承载：同一 job 的 reissue 不该被当成在跑。
        let mut retry = VecDeque::from([job("tui-reissued", true)]);
        assert!(!absorb_followup(
            &inflight_slot,
            &side,
            &backgrounds,
            &retry,
            "tui-reissued",
            "fu",
            "问一句"
        ));
        retry.clear();
    }

    /// cron 卡排队到线就跳过并回终态；用户任务、重发帧、刚到的不动。
    #[test]
    fn stale_cron_job_is_skipped_while_user_job_keeps_waiting() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut cron_old = job("cron-old", false);
        cron_old.cron = true;
        cron_old.queued_ms = 1_000;
        let mut user_old = job("user-old", false);
        user_old.queued_ms = 1_000;
        let mut cron_new = job("cron-new", false);
        cron_new.cron = true;
        cron_new.queued_ms = 9_000;
        let mut queue = VecDeque::from([cron_old, user_old, cron_new]);

        assert_eq!(skip_stale_cron(&mut queue, Some(&tx), 10_000, 5_000), 1);
        let left: Vec<_> = queue.iter().map(|j| j.job_id.as_str()).collect();
        assert_eq!(left, vec!["user-old", "cron-new"]);

        let msg = rx.try_recv().expect("跳过的 cron 卡要回终态给 hub");
        let ClientMsg::Prog {
            job_id,
            phase,
            text,
            ..
        } = msg
        else {
            panic!("expected prog");
        };
        assert_eq!(job_id, "cron-old");
        assert_eq!(phase, Phase::Error);
        assert!(
            text.starts_with(rumi_core::protocol::QUEUE_SKIPPED),
            "{text}"
        );
        assert!(text.contains("9s"), "要说明等了多久：{text}");

        // 重发帧不跳：那一轮要还给 hub 重新指派。
        let mut reissue = job("cron-reissue", true);
        reissue.cron = true;
        reissue.queued_ms = 1_000;
        let mut queue = VecDeque::from([reissue]);
        assert_eq!(skip_stale_cron(&mut queue, Some(&tx), 10_000, 5_000), 0);
        assert_eq!(queue.len(), 1);

        // 断线时没有通道：一张都不丢，等重连统一重发。
        let mut queue = VecDeque::from([job("cron-offline", false)]);
        queue[0].cron = true;
        queue[0].queued_ms = 1_000;
        assert_eq!(skip_stale_cron(&mut queue, None, 10_000, 5_000), 0);
        assert_eq!(queue.len(), 1);
    }

    /// 入队就记等待起点，后面才判得出「等了多久」。
    #[test]
    fn enqueue_stamps_the_waiting_start() {
        let mut queue = VecDeque::new();
        enqueue(&mut queue, job("fresh", false));
        assert!(queue.front().unwrap().queued_ms > 0);
        let stamped = queue[0].queued_ms;
        let again = queue[0].clone();
        enqueue(&mut queue, again);
        assert_eq!(queue[1].queued_ms, stamped, "已记过的起点不覆盖");
    }

    #[test]
    fn cancel_removes_only_the_matching_live_queued_job() {
        let mut queue = VecDeque::from([job("other", false), job("target", false), job("", true)]);
        assert_eq!(
            cancel_queued(&mut queue, "target").unwrap().job_id,
            "target"
        );
        assert_eq!(queue.len(), 2);
        assert!(cancel_queued(&mut queue, "").is_none());
        assert_eq!(queue.front().unwrap().job_id, "other");
    }
}
