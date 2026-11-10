//! jobs queue responsibility extracted from the event loop.

use super::*;

pub(super) fn stop_job(inflight: &mut Option<Inflight>) {
    if let Some(job) = inflight.as_ref() {
        let _ = job.cancel.send(true);
    }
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
        ts: crate::protocol::now_ms(),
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
            ts: crate::protocol::now_ms(),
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
mod boundary_tests {
    use super::*;
    use crate::client::tui::tests::*;

    #[test]
    fn image_reissue_retains_attachments_and_route() {
        for scope in [Scope::Room, Scope::Dm] {
            let mut req = job("看图");
            req.scope = scope;
            req.rumi = scope == Scope::Room;
            req.to = (scope == Scope::Dm).then(|| "bob".into());
            req.images.push(image());
            let msg = reissue_msg(&req, "ada").unwrap();
            let ClientMsg::Ask {
                to,
                runner,
                images,
                text,
                ..
            } = msg
            else {
                panic!("expected image request");
            };
            assert_eq!(images, vec![image()]);
            assert_eq!(text, "看图");
            assert_eq!(to, req.to);
            assert_eq!(runner.as_deref(), req.rumi.then_some(RUMI));
        }
    }

    #[test]
    fn task_area_clear_preserves_managed_work_and_reconnect_never_replays_it() {
        let mut req = job("managed");
        req.task = true;
        let (cancel, rx) = watch::channel(false);
        let mut active = Some(Inflight {
            cancel,
            job: req.clone(),
            gen: 1,
            log: Arc::new(Mutex::new(RunLog::default())),
        });
        let mut queued = VecDeque::from([req.clone()]);
        let mut side = None;
        let mut backgrounds = HashMap::new();
        let mut voices = HashMap::new();
        drop_cleared_work(
            &mut active,
            &mut side,
            &mut backgrounds,
            &mut queued,
            &mut voices,
            Scope::Room,
            "",
            "",
            "ada",
        );
        assert!(active.is_some());
        assert!(!*rx.borrow());
        assert_eq!(queued.len(), 1);
        assert!(reissue_msg(&req, "ada").is_err());
    }

    #[test]
    fn down_keeps_queue_and_parks_inflight() {
        let (cancel, _) = watch::channel(false);
        let mut inflight = Some(Inflight {
            cancel,
            job: job("run"),
            gen: 1,
            log: Arc::new(Mutex::new(RunLog::default())),
        });
        let mut queue = VecDeque::from([job("wait")]);
        assert!(park_job(&mut inflight, &mut queue));
        assert!(inflight.is_none());
        assert_eq!(queue.len(), 2);
        assert_eq!(queue[0].text, "run");
        assert!(queue[0].reissue);
        assert!(queue[0].job_id.is_empty());
        assert_eq!(queue[1].text, "wait");
        assert!(!queue[1].reissue);
    }

    #[test]
    fn suspend_marks_queued_for_reissue() {
        let mut queue = VecDeque::from([job("wait")]);
        let mut backgrounds = HashMap::new();
        assert!(suspend(&mut None, &mut None, &mut backgrounds, &mut queue));
        assert!(queue[0].reissue);
        assert!(queue[0].job_id.is_empty());
        assert_eq!(queue[0].text, "wait");
    }

    #[test]
    fn offline_does_not_drop_the_queue() {
        let mut queue = VecDeque::from([job("wait")]);
        let inflight = None;
        assert!(next_retry(&inflight, &mut queue, false).is_none());
        assert_eq!(queue.len(), 1);
        let started = next_retry(&inflight, &mut queue, true).unwrap();
        assert_eq!(started.text, "wait");
        assert!(queue.is_empty());
    }

    #[test]
    fn tracked_job_is_not_started_twice() {
        let (cancel, _) = watch::channel(false);
        let inflight = Some(Inflight {
            cancel,
            job: job("run"),
            gen: 1,
            log: Arc::new(Mutex::new(RunLog::default())),
        });
        let queue = VecDeque::from([job("wait")]);
        assert!(tracked(&inflight, &None, &HashMap::new(), &queue, "run"));
        assert!(tracked(&inflight, &None, &HashMap::new(), &queue, "wait"));
        assert!(!tracked(&inflight, &None, &HashMap::new(), &queue, "other"));
        let mut parked = VecDeque::from([job("old")]);
        mark_reissue(&mut parked[0]);
        assert!(!tracked(&None, &None, &HashMap::new(), &parked, "old"));
    }

    #[test]
    fn foreground_always_uses_its_own_slot() {
        assert!(matches!(admit(false, false, true, false), Admit::Side));
        assert!(matches!(admit(true, false, true, false), Admit::Side));
        assert!(matches!(admit(true, true, true, false), Admit::Queue));
        assert!(matches!(admit(false, true, true, false), Admit::Queue));
        assert!(matches!(admit(false, true, false, false), Admit::Start));
        assert!(matches!(admit(true, false, false, false), Admit::Queue));
        assert!(matches!(admit(true, false, true, true), Admit::Skip));
    }

    #[test]
    fn foreground_queue_never_takes_the_background_slot() {
        let mut front = job("dialogue");
        front.foreground = true;
        let mut queue = VecDeque::from([front, job("work")]);
        assert_eq!(next_retry(&None, &mut queue, true).unwrap().text, "work");
        assert!(next_retry(&None, &mut queue, true).is_none());
        assert_eq!(take_foreground(&mut queue).unwrap().text, "dialogue");
        assert!(queue.is_empty());
    }

    #[test]
    fn parked_pump_reasks_and_does_not_prog_old_id() {
        let (tx, mut rx) = mpsc::channel(4);
        let (notes, _) = mpsc::unbounded_channel();
        let (cancel, _) = watch::channel(false);
        let mut inflight = Some(Inflight {
            cancel,
            job: job("run"),
            gen: 1,
            log: Arc::new(Mutex::new(RunLog::default())),
        });
        let mut queue = VecDeque::from([job("wait")]);
        let mut backgrounds = HashMap::new();
        assert!(suspend(
            &mut inflight,
            &mut None,
            &mut backgrounds,
            &mut queue
        ));
        let mut gen = 1u64;
        let pump = pump_job(
            &mut inflight,
            &mut queue,
            Some(&tx),
            &notes,
            CopilotLoc {
                bin: std::path::Path::new("."),
                cwd: std::path::Path::new("."),
            },
            &mut gen,
            "ada",
        );
        assert!(pump.reissued);
        assert!(pump.failed.is_none());
        assert!(inflight.is_none(), "reissue must not start_job");
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].text, "wait");
        let msg = rx.try_recv().expect("re-ask");
        match msg {
            ClientMsg::Say {
                text, ask, runner, ..
            } => {
                assert!(ask);
                assert_eq!(text, "run");
                assert!(runner.is_none());
            }
            other => panic!("expected Say, got {other:?}"),
        }
        assert!(rx.try_recv().is_err(), "must not Prog the old id");
    }

    #[test]
    fn reissue_of_rumi_uses_rumi_runner() {
        let mut rumi = job("@rumi 改一下");
        rumi.rumi = true;
        mark_reissue(&mut rumi);
        let msg = reissue_msg(&rumi, "ada").unwrap();
        assert!(matches!(
            msg,
            ClientMsg::Say { ask: true, runner: Some(r), .. } if r == RUMI
        ));
    }

    #[test]
    fn reconnect_skips_unreplayable_work_without_failure_notice() {
        for asker in ["ada", "bob"] {
            for (task, chat) in [(false, false), (true, false), (false, true)] {
                if asker == "ada" && !task && !chat {
                    continue;
                }
                let (tx, mut rx) = mpsc::channel(1);
                let (notes, _) = mpsc::unbounded_channel();
                let mut req = job("");
                req.asker = asker.into();
                req.task = task;
                req.chat = chat;
                let mut queue = VecDeque::from([req]);
                suspend(&mut None, &mut None, &mut HashMap::new(), &mut queue);
                retain_replayable(&mut queue, "ada");
                let pump = pump_job(
                    &mut None,
                    &mut queue,
                    Some(&tx),
                    &notes,
                    CopilotLoc {
                        bin: std::path::Path::new("."),
                        cwd: std::path::Path::new("."),
                    },
                    &mut 0,
                    "ada",
                );
                assert!(!pump.reissued);
                assert!(pump.failed.is_none());
                assert!(queue.is_empty());
                assert!(rx.try_recv().is_err());
                let mut ui = sample();
                let bubbles = ui.bubbles.len();
                note_pump(&mut ui, &pump, true, true);
                assert_eq!(ui.toast, "已重连");
                assert_eq!(ui.bubbles.len(), bubbles);
            }
        }
    }

    #[test]
    fn reconnect_filter_preserves_live_work_and_replays_own_request() {
        let (tx, mut rx) = mpsc::channel(1);
        let (notes, _) = mpsc::unbounded_channel();
        let mut foreign = job("foreign");
        foreign.asker = "bob".into();
        let mut queue = VecDeque::from([foreign.clone(), job("own")]);
        suspend(&mut None, &mut None, &mut HashMap::new(), &mut queue);
        queue.push_back(foreign);
        retain_replayable(&mut queue, "ada");
        let pump = pump_job(
            &mut None,
            &mut queue,
            Some(&tx),
            &notes,
            CopilotLoc {
                bin: std::path::Path::new("."),
                cwd: std::path::Path::new("."),
            },
            &mut 0,
            "ada",
        );
        assert!(pump.reissued);
        assert!(pump.failed.is_none());
        assert!(
            matches!(rx.try_recv().unwrap(), ClientMsg::Say { text, ask: true, .. } if text == "own")
        );
        assert!(rx.try_recv().is_err());
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].asker, "bob");
        assert!(!queue[0].reissue);
    }

    #[test]
    fn reconnect_own_invalid_request_still_reports_failure() {
        let (tx, mut rx) = mpsc::channel(1);
        let (notes, _) = mpsc::unbounded_channel();
        let mut req = job("private");
        req.scope = Scope::Dm;
        let mut queue = VecDeque::from([req]);
        suspend(&mut None, &mut None, &mut HashMap::new(), &mut queue);
        retain_replayable(&mut queue, "ada");
        let pump = pump_job(
            &mut None,
            &mut queue,
            Some(&tx),
            &notes,
            CopilotLoc {
                bin: std::path::Path::new("."),
                cwd: std::path::Path::new("."),
            },
            &mut 0,
            "ada",
        );
        assert!(!pump.reissued);
        assert_eq!(pump.failed.as_deref(), Some("私信对象丢了"));
        assert!(rx.try_recv().is_err());
        let mut ui = sample();
        let bubbles = ui.bubbles.len();
        note_pump(&mut ui, &pump, true, true);
        assert_eq!(ui.toast, "已重连 · 断线任务重试失败: 私信对象丢了");
        assert_eq!(ui.bubbles.len(), bubbles + 1);
        assert_eq!(ui.bubbles.last().unwrap().text, ui.toast);
    }

    #[test]
    fn reissue_send_failure_is_not_silent() {
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        let (notes, _) = mpsc::unbounded_channel();
        let mut queue = VecDeque::from([job("run")]);
        mark_reissue(&mut queue[0]);
        retain_replayable(&mut queue, "ada");
        let mut gen = 0u64;
        let pump = pump_job(
            &mut None,
            &mut queue,
            Some(&tx),
            &notes,
            CopilotLoc {
                bin: std::path::Path::new("."),
                cwd: std::path::Path::new("."),
            },
            &mut gen,
            "ada",
        );
        assert!(!pump.reissued);
        assert_eq!(pump.failed.as_deref(), Some("发不出去"));
        assert_eq!(queue.len(), 1);
        assert!(queue[0].reissue);
        let mut ui = sample();
        let bubbles = ui.bubbles.len();
        note_pump(&mut ui, &pump, true, true);
        assert_eq!(ui.toast, "已重连 · 断线任务重试失败: 发不出去");
        assert_eq!(ui.bubbles.len(), bubbles + 1);
        assert_eq!(ui.bubbles.last().unwrap().text, ui.toast);
        note_retry_fail(&mut ui, "未接受私信任务");
        assert_eq!(ui.toast, "断线任务重试失败: 未接受私信任务");
        assert_eq!(ui.bubbles.len(), bubbles + 2);
        assert_eq!(ui.bubbles.last().unwrap().text, ui.toast);
    }

    #[test]
    fn retry_toast_names_the_resume() {
        assert_eq!(reconnect_toast(true, true), "已重连 · 断线任务已重试");
        assert_eq!(reconnect_toast(true, false), "已重连");
        assert_eq!(reconnect_toast(false, true), "断线任务已重试");
        assert!(reconnect_toast(false, false).is_empty());
    }
}
