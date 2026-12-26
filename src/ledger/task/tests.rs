//! Task regression tests.

use super::*;

#[test]
fn legacy_checkpoint_shape_round_trips_via_historical_fields() {
    let legacy = serde_json::json!({
        "id": "legacy",
        "checkpoint": {
            "acceptance": "旧验收",
            "verified": ["已核对"],
            "pending": ["待核对"],
            "evidence": ["receipt"]
        }
    });
    let card: TaskRecord = serde_json::from_value(legacy.clone()).unwrap();
    assert_eq!(
        serde_json::to_value(card).unwrap()["checkpoint"],
        legacy["checkpoint"]
    );
    // 已删字段进 historical_fields 原样留底：历史快照不删不改。
    for data in [
        serde_json::json!({}),
        serde_json::json!({"checkpoint": null}),
    ] {
        let card: TaskRecord = serde_json::from_value(data.clone()).unwrap();
        assert_eq!(
            serde_json::to_value(card).unwrap().get("checkpoint"),
            data.get("checkpoint")
        );
    }
}

#[test]
fn saved_task_with_retired_dispatch_field_still_deserializes() {
    let record: TaskRecord = serde_json::from_value(serde_json::json!({
        "id": "legacy",
        "dispatch_spec": {
            "input": {"reference": "source", "version": "v1"},
            "output": {"reference": "report", "subject": "rows", "store_session": {}}
        }
    }))
    .unwrap();
    assert_eq!(
        serde_json::to_value(record).unwrap()["dispatch_spec"]["output"],
        serde_json::json!({"reference": "report", "subject": "rows"})
    );
}

#[test]
fn retired_kernel_fields_are_cleaned_but_executor_fields_survive() {
    let legacy = serde_json::json!({
        "id": "legacy",
        "queue_seq": 42,
        "empty_continue_streak": 3,
        "technical_continue_streak": 2,
        "technical_continue_error": "旧技术错误",
        "executor_sessions": [{"id": "SES_1"}],
        "workflow_id": "wf-1"
    });
    let mut record: TaskRecord = serde_json::from_value(legacy.clone()).unwrap();
    let dir = std::env::temp_dir().join(format!("rumi-retired-fields-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    save(&dir, &record).unwrap();
    record = load(&dir, "legacy").expect("读回卡片");
    let saved = serde_json::to_value(&record).unwrap();
    for key in [
        "queue_seq",
        "empty_continue_streak",
        "technical_continue_streak",
        "technical_continue_error",
    ] {
        assert!(saved.get(key).is_none(), "{key} 应被清理");
    }
    // 执行器注入的业务键内核不删，原样保留。
    assert_eq!(saved["executor_sessions"], legacy["executor_sessions"]);
    assert_eq!(saved["workflow_id"], legacy["workflow_id"]);
    let fresh: TaskRecord = serde_json::from_value(serde_json::json!({"id": "fresh"})).unwrap();
    let fresh = serde_json::to_value(fresh).unwrap();
    assert!(fresh.get("queue_seq").is_none());
    assert!(fresh.get("empty_continue_streak").is_none());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// 旧自动收口标记迁移到 auto_closed：archived 清空、可见状态（deleted/终态）不变，
/// 收口判定 closed_off 迁移前后一致。
#[test]
fn legacy_auto_archive_marker_migrates_without_changing_visibility() {
    for (marker, status) in [
        ("auto/done", TaskStatus::Done),
        ("auto/cancelled", TaskStatus::Todo),
    ] {
        let dir = std::env::temp_dir().join(format!("rumi-migrate-arch-{}", rumi_core::protocol::nid()));
        std::fs::create_dir_all(&dir).unwrap();
        let card = TaskRecord {
            id: "legacy".into(),
            status,
            deleted: true,
            archived: marker.into(),
            ..Default::default()
        };
        // 迁移前：旧标记也算收口。
        assert!(card.closed_off());
        save(&dir, &card).unwrap();
        let loaded = load(&dir, "legacy").unwrap();
        assert!(loaded.auto_closed());
        assert!(loaded.archived.is_empty());
        assert!(!loaded.archive_moved());
        assert!(loaded.closed_off());
        assert!(loaded.deleted, "deleted 不被迁移改动");
        assert_eq!(loaded.status, status, "状态不被迁移改动");
        let saved = serde_json::to_value(&loaded).unwrap();
        assert!(saved.get("archived").is_none() || saved["archived"] == "");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

/// 归档目录路径不被迁移误判为收口标记：archive_moved 保持，auto_closed 不置位。
#[test]
fn archive_path_is_not_touched_by_migration() {
    let dir = std::env::temp_dir().join(format!("rumi-migrate-path-{}", rumi_core::protocol::nid()));
    std::fs::create_dir_all(&dir).unwrap();
    let card = TaskRecord {
        id: "moved".into(),
        status: TaskStatus::Done,
        deleted: true,
        archived: "log/archive/20261210/moved".into(),
        ..Default::default()
    };
    save(&dir, &card).unwrap();
    let loaded = load(&dir, "moved").unwrap();
    assert!(loaded.archive_moved());
    assert!(!loaded.auto_closed());
    assert!(loaded.closed_off());
    assert_eq!(loaded.archived, "log/archive/20261210/moved");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[cfg(test)]
mod requirement_merge_tests {
    use super::{
        load, merge_requirement, record_requirement, save, RequirementUpdate, TaskRecord,
        TaskStatus,
    };
    use std::path::PathBuf;

    /// 临时数据目录：只放这一张卡，不碰 `~/.rumi`。
    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rumi-req-merge-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    fn card(dir: &PathBuf, status: TaskStatus) -> TaskRecord {
        let rec = TaskRecord {
            id: "1a24afafa07-e".into(),
            title: "待开始卡追问".into(),
            goal: "原来的目标：只改这一行".into(),
            original_request: "原来的目标：只改这一行".into(),
            status,
            ..Default::default()
        };
        save(dir, &rec).expect("写卡");
        rec
    }

    /// 没运行体的卡追问：要求以 `新增要求（来源 …）` 落进卡正文，原有目标原文不动。
    #[test]
    fn requirement_lands_in_card_body() {
        let dir = scratch("body");
        let before = card(&dir, TaskStatus::Todo);
        let after = merge_requirement(
            &dir,
            &before.id,
            RequirementUpdate {
                source: "mac".into(),
                text: "再补一句：先看 README".into(),
            },
        )
        .expect("并进卡");
        assert!(
            after.goal.contains("新增要求（来源 mac）："),
            "正文缺标记：{}",
            after.goal
        );
        assert!(after.goal.contains("再补一句：先看 README"));
        assert!(after.goal.starts_with(&before.goal), "原有目标被改写了");
        let disk = load(&dir, &before.id).expect("读回");
        assert_eq!(disk.goal, after.goal);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 同一句话重复提交只落一次：连发追问不该把正文撑大两遍。
    #[test]
    fn requirement_merge_is_idempotent() {
        let dir = scratch("twice");
        let before = card(&dir, TaskStatus::Todo);
        let update = RequirementUpdate {
            source: "mac".into(),
            text: "同一条".into(),
        };
        let once = merge_requirement(&dir, &before.id, update.clone()).expect("第一次");
        let twice = merge_requirement(&dir, &before.id, update).expect("第二次");
        assert_eq!(once.goal, twice.goal);
        assert_eq!(twice.goal.matches("新增要求（来源 mac）").count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn supplements_and_goal_updates_deduplicate_the_same_text_across_sources() {
        let dir = scratch("shared-dedup");
        let before = card(&dir, TaskStatus::Todo);
        let update = |source: &str, text: &str| RequirementUpdate {
            source: source.into(),
            text: text.into(),
        };

        let recorded =
            record_requirement(&dir, &before.id, update("mac", "检查\t README")).unwrap();
        let repeat =
            merge_requirement(&dir, &before.id, update("phone", "\n检查\u{3000}README ")).unwrap();
        assert_eq!(repeat, recorded);
        assert_eq!(repeat.goal, before.goal);

        let merged = merge_requirement(&dir, &before.id, update("phone", "检查README")).unwrap();
        assert!(merged.goal.contains("检查README"));
        assert_eq!(merged.requirement_updates.len(), 2);
        let repeat = record_requirement(&dir, &before.id, update("mac", "\n检查README ")).unwrap();
        assert_eq!(repeat, merged);
        assert_eq!(load(&dir, &before.id).unwrap(), merged);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// 追加要求后已结案的卡回到 todo：新要求要重新执行与收尾判断。
    #[test]
    fn requirement_reopens_done_card_to_todo() {
        let dir = scratch("reopen");
        let mut before = card(&dir, TaskStatus::Done);
        before.finalize_failures = 2;
        save(&dir, &before).expect("写卡");
        let after = merge_requirement(
            &dir,
            &before.id,
            RequirementUpdate {
                source: "mac".into(),
                text: "再补一句：先看 README".into(),
            },
        )
        .expect("并进卡");
        assert_eq!(after.status, TaskStatus::Todo);
        assert_eq!(after.finalize_failures, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// start 是重做：重新入队（todo），清零连续收尾失败计数。
#[test]
fn start_requeues_card_and_resets_finalize_failures() {
    let dir = std::env::temp_dir().join(format!("rumi-start-requeue-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("建临时目录");
    let id = "1a25repair-up";
    let rec = TaskRecord {
        id: id.into(),
        title: "收尾重做".into(),
        goal: "跑完并回报".into(),
        status: TaskStatus::Doing,
        finalize_failures: 3,
        ..Default::default()
    };
    save(&dir, &rec).expect("写卡");
    crate::ledger::control::record(
        &dir,
        id,
        rumi_core::protocol::TaskAction::Start,
        "smc",
        id,
        None,
    )
    .expect("start");
    let after_start = load(&dir, id).expect("读 start 后卡");
    assert_eq!(after_start.status, TaskStatus::Todo);
    assert_eq!(after_start.finalize_failures, 0);
    let _ = std::fs::remove_dir_all(&dir);
}

/// 待提出人拍板的卡：stop＝结案（close，默认动作），卡置 done、清除标记。
#[test]
fn stop_on_owner_decision_card_closes_to_done() {
    let dir = std::env::temp_dir().join(format!("rumi-owner-close-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("建临时目录");
    let id = "1a283a1d9d7-c1";
    let rec = TaskRecord {
        id: id.into(),
        title: "待拍板".into(),
        goal: "跑完并回报".into(),
        status: TaskStatus::Todo,
        finalize_failures: 4,
        owner_decision: Some(crate::ledger::task::OwnerDecision {
            reason: "连续判未完成且执行器无事可做".into(),
            gaps: vec!["仍差一点".into()],
            default: "close".into(),
            raised_ms: 1,
        }),
        ..Default::default()
    };
    save(&dir, &rec).expect("写卡");
    crate::ledger::control::record(
        &dir,
        id,
        rumi_core::protocol::TaskAction::Stop,
        "smc",
        id,
        None,
    )
    .expect("stop");
    let after = load(&dir, id).expect("读 stop 后卡");
    assert_eq!(after.status, TaskStatus::Done, "stop＝结案");
    assert!(after.owner_decision.is_none(), "结案后清除标记");
    assert!(after.result.contains("结案"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// 停止一张在跑的卡：回到 todo 的同时清掉派单与回执标记，彻底退出待回执；
/// 对外投影也不再把它抬成 doing。
#[test]
fn stop_clears_dispatch_and_receipt_marks() {
    let dir = std::env::temp_dir().join(format!("rumi-stop-clear-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("建临时目录");
    let id = "1a283a1d9d7-c3";
    let rec = TaskRecord {
        id: id.into(),
        title: "在跑的卡".into(),
        goal: "跑完并回报".into(),
        status: TaskStatus::Doing,
        dispatch_id: "job-1".into(),
        delivery_job: String::new(),
        delivery_result: String::new(),
        ..Default::default()
    };
    save(&dir, &rec).expect("写卡");
    let before = load(&dir, id).expect("读 stop 前卡");
    assert_eq!(before.delivery_label(), "awaiting", "在跑派单待回执");
    crate::ledger::control::record(
        &dir,
        id,
        rumi_core::protocol::TaskAction::Stop,
        "smc",
        id,
        None,
    )
    .expect("stop");
    let after = load(&dir, id).expect("读 stop 后卡");
    assert_eq!(after.status, TaskStatus::Todo);
    assert!(after.dispatch_id.is_empty(), "清掉在途派单");
    assert!(after.delivery_job.is_empty() && after.delivery_result.is_empty());
    assert_eq!(after.delivery_label(), "none", "不再停在待回执");
    let state = after.delivery_state();
    assert_eq!(state["delivery"], "none");
    assert!(state["dispatch_id"].is_null());
    assert!(state["receipt"].is_null());
    assert!(state["execution_delivered"].is_null());
    // 对外标签与孤儿投影都不把回到 todo 的停止卡算成在做。
    assert_eq!(public_state_label(after.status, after.owner_decision.is_some()), "在办");
    let mut task: rumi_core::protocol::Task = serde_json::from_value(serde_json::json!({
        "id": id, "job_id": id, "scope": "room", "from": "smc", "runner": "mac/rumi",
        "title": "在跑的卡", "status": "todo", "result": rumi_core::protocol::STOPPED,
        "updated_ms": 1
    }))
    .unwrap();
    assert!(!crate::ledger::task::pause_orphan(&mut task, false));
    assert_eq!(task.status, "todo");
    assert_eq!(task.result, rumi_core::protocol::STOPPED);
    // 挂着自动复查的 doing 孤卡正在等下次自动续跑，不能被盖成 ORPHAN_NOTE。
    let mut waiting: rumi_core::protocol::Task = serde_json::from_value(serde_json::json!({
        "id": id, "job_id": id, "scope": "room", "from": "smc", "runner": "mac/rumi",
        "title": "等自动复查的卡", "status": "doing", "result": "上一轮结论",
        "deferred": {"next_check_at_ms": 9999, "interval_ms": 1000, "attempts": 1},
        "updated_ms": 1
    }))
    .unwrap();
    assert!(!crate::ledger::task::pause_orphan(&mut waiting, false));
    assert_eq!(waiting.status, "doing");
    assert_eq!(waiting.result, "上一轮结论");
    assert!(waiting.deferred.is_some());
    let _ = std::fs::remove_dir_all(&dir);
}

/// 重跑清掉残留：stop 后结果栏留着「已停止」，resume 重新进入运行后结果栏必须为空，
/// 转 doing 时也不能把上一终止周期的文案挂回去。
#[test]
fn resume_after_stop_clears_stale_result() {
    let dir = std::env::temp_dir().join(format!("rumi-resume-clear-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("建临时目录");
    let id = "1a283a1d9d7-c4";
    save(
        &dir,
        &TaskRecord {
            id: id.into(),
            title: "停过的卡".into(),
            goal: "重跑并回报".into(),
            status: TaskStatus::Doing,
            dispatch_id: "job-1".into(),
            ..Default::default()
        },
    )
    .expect("写卡");
    // 执行终态落「已停止」：卡回 todo，结果栏留着已停止。
    let stopped = on_job(
        &dir,
        &JobEvent {
            id,
            dispatch_id: "job-1",
            phase: "error",
            kind: "managed_task",
            result: rumi_core::protocol::STOPPED,
            ..JobEvent::default()
        },
    )
    .expect("停止事件");
    assert_eq!(stopped.status, TaskStatus::Todo);
    assert!(stopped.result.contains(rumi_core::protocol::STOPPED));
    // resume 重新进入运行：上一终止周期遗留的 result 清掉。
    crate::ledger::control::record(
        &dir,
        id,
        rumi_core::protocol::TaskAction::Resume,
        "smc",
        "job-1",
        None,
    )
    .expect("resume");
    let resumed = load(&dir, id).expect("读 resume 后卡");
    assert_eq!(resumed.status, TaskStatus::Todo);
    assert!(resumed.result.is_empty(), "重跑前清掉上一轮的已停止");
    // 新派单进 inflight：转 doing，结果栏仍为空。
    let running = on_job(
        &dir,
        &JobEvent {
            id: "job-2",
            parent: id,
            dispatch_id: "job-2",
            phase: "inflight",
            kind: "managed_task",
            ..JobEvent::default()
        },
    )
    .expect("在跑事件");
    assert_eq!(running.status, TaskStatus::Doing);
    assert!(running.result.is_empty(), "doing 不挂上一轮的已停止");
    let _ = std::fs::remove_dir_all(&dir);
}

/// 待提出人拍板的卡：start/resume＝继续（continue），清除标记、清零失败计数、回 todo。
#[test]
fn start_on_owner_decision_card_continues() {
    let dir = std::env::temp_dir().join(format!("rumi-owner-continue-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("建临时目录");
    let id = "1a283a1d9d7-c2";
    let rec = TaskRecord {
        id: id.into(),
        title: "待拍板".into(),
        goal: "跑完并回报".into(),
        status: TaskStatus::Todo,
        finalize_failures: 4,
        owner_decision: Some(crate::ledger::task::OwnerDecision {
            reason: "连续判未完成".into(),
            gaps: vec!["仍差".into()],
            default: "close".into(),
            raised_ms: 1,
        }),
        ..Default::default()
    };
    save(&dir, &rec).expect("写卡");
    crate::ledger::control::record(
        &dir,
        id,
        rumi_core::protocol::TaskAction::Start,
        "smc",
        id,
        None,
    )
    .expect("start");
    let after = load(&dir, id).expect("读 start 后卡");
    assert_eq!(after.status, TaskStatus::Todo);
    assert_eq!(after.finalize_failures, 0);
    assert!(after.owner_decision.is_none(), "继续后清除标记");
    let _ = std::fs::remove_dir_all(&dir);
}

/// 执行终态与三态：done 停 doing 等收尾判断；失败回 todo；断线取消停 doing。
#[cfg(test)]
mod job_phase_three_state_tests {
    use super::{load, on_job, save, JobEvent, TaskRecord, TaskStatus};
    use std::path::PathBuf;

    fn scratch(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("rumi-job-phase-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    fn dispatched_card(dir: &PathBuf, id: &str) -> TaskRecord {
        let mut card = TaskRecord {
            id: id.into(),
            title: "执行收口".into(),
            goal: "跑完并回报".into(),
            ..Default::default()
        };
        card.dispatch_id = id.into();
        card.status = TaskStatus::Doing;
        save(dir, &card).unwrap();
        card
    }

    /// 执行 done 不直接结案：卡停 doing，回执落盘可回读，等一次独立收尾判断。
    #[test]
    fn execution_done_stays_doing_and_keeps_readable_receipt() {
        let dir = scratch("done-doing");
        let id = "1a27cf1dde7-687";
        dispatched_card(&dir, id);
        let finished = on_job(
            &dir,
            &JobEvent {
                id,
                dispatch_id: id,
                phase: "done",
                kind: "managed_task",
                result: "执行回执：改动已提交并落到 main",
                ..JobEvent::default()
            },
        )
        .unwrap();
        assert_eq!(finished.status, TaskStatus::Doing);
        assert_eq!(finished.delivery_result, "执行回执：改动已提交并落到 main");
        assert!(finished.has_delivery());
        let receipt = finished.receipt_ref().expect("回执引用");
        assert_eq!(receipt.dispatch_id, id);
        assert_eq!(receipt.receipt_id, id);
        assert_eq!(load(&dir, id).unwrap().status, TaskStatus::Doing);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 已结案卡不被重复终态事件重开。
    #[test]
    fn settled_done_card_is_not_reopened_by_terminal_events() {
        let dir = scratch("done-stays");
        let id = "1a27cf1dde7-688";
        let mut card = dispatched_card(&dir, id);
        card.status = TaskStatus::Done;
        save(&dir, &card).unwrap();
        let finished = on_job(
            &dir,
            &JobEvent {
                id,
                dispatch_id: id,
                phase: "done",
                kind: "managed_task",
                result: "执行回执：产物已生成",
                ..JobEvent::default()
            },
        )
        .unwrap();
        assert_eq!(finished.status, TaskStatus::Done);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 失败回 todo 待重派；崩溃断线（断线取消）停留 doing。
    #[test]
    fn failure_returns_to_todo_and_disconnect_stays_doing() {
        for (tag, phase, result, expected) in [
            ("failed", "failed", "执行失败", TaskStatus::Todo),
            ("error", "error", "执行出错", TaskStatus::Todo),
            ("disconnect", "error", "断线取消", TaskStatus::Doing),
        ] {
            let dir = scratch(tag);
            let id = "1a27cf1dde7-689";
            dispatched_card(&dir, id);
            let finished = on_job(
                &dir,
                &JobEvent {
                    id,
                    dispatch_id: id,
                    phase,
                    kind: "managed_task",
                    result,
                    ..JobEvent::default()
                },
            )
            .unwrap();
            assert_eq!(finished.status, expected, "{tag}");
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }
}

/// TODO 勾选协议＋收尾触发＋交付前自验：复现 1a283804d77-e7 的断链并核对修复。
#[cfg(test)]
mod no_change_protocol_tests {
    use super::*;
    use rumi_core::protocol::{NoChangeNote, StepStatus, TaskStep, Todo, TodoStatus};
    use std::path::PathBuf;

    fn scratch(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("rumi-no-change-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    fn dispatched_card(dir: &PathBuf, id: &str) -> TaskRecord {
        let mut card = TaskRecord {
            id: id.into(),
            title: "断链复现".into(),
            goal: "把缺口补完".into(),
            ..Default::default()
        };
        card.dispatch_id = id.into();
        card.status = TaskStatus::Doing;
        card.steps = vec![
            TaskStep {
                n: 1,
                title: "补死锁测试".into(),
                status: StepStatus::Pending,
                ..Default::default()
            },
            TaskStep {
                n: 2,
                title: "核对基线".into(),
                status: StepStatus::Pending,
                ..Default::default()
            },
        ];
        save(dir, &card).unwrap();
        card
    }

    const NO_CHANGE_RECEIPT: &str = "核对完成，本轮无新改动。\nRUMI_SELFCHECK {\"tests_passed\":684,\"baseline_passed\":683,\"diff_note\":\"+1 新增测试，零回归\",\"artifacts\":[\"src/hub/jobs.rs\"],\"commit\":\"abc1234\",\"command\":\"cargo test --locked --workspace\",\"no_change\":{\"reason\":\"两条测试已存在，基线已实测\",\"evidence\":\"relay_record_tests.rs:2440；git stash 实测 683+10\"}}";

    /// 断链修复：执行器声明「本轮无新改动」且 TODO 未全勾时，收尾判断仍能被发起，
    /// 不再静默停在 doing。旧口径以 todos_all_checked 为唯一前置，这里会返回 false。
    #[test]
    fn no_change_receipt_triggers_finalize_with_unchecked_todos() {
        let dir = scratch("trigger");
        let id = "1a283a1d9d7-t1";
        dispatched_card(&dir, id);
        let finished = on_job(
            &dir,
            &JobEvent {
                id,
                dispatch_id: id,
                phase: "done",
                kind: "managed_task",
                result: NO_CHANGE_RECEIPT,
                ..JobEvent::default()
            },
        )
        .unwrap();
        // 执行结束≠结案：停 doing 等独立收尾判断。
        assert_eq!(finished.status, TaskStatus::Doing);
        assert!(!todos_all_checked(&finished), "TODO 仍未勾");
        assert!(delivery_declares_no_change(&finished));
        assert!(finalize_ready(&finished), "声明无事可做应能发起收尾判断");
        let check = finished.self_check.as_ref().expect("自验结构化字段");
        assert_eq!(check.baseline_passed, 683);
        assert_eq!(check.tests_passed, 684);
        assert!(check.no_change.as_ref().unwrap().is_substantiated());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 没有声明、TODO 又未勾：不发起收尾（保持原口径），与上一条对照证明触发条件被放宽。
    #[test]
    fn unchecked_todos_without_declaration_do_not_trigger() {
        let dir = scratch("no-trigger");
        let id = "1a283a1d9d7-t2";
        dispatched_card(&dir, id);
        let finished = on_job(
            &dir,
            &JobEvent {
                id,
                dispatch_id: id,
                phase: "done",
                kind: "managed_task",
                result: "做了一半，还剩两条",
                ..JobEvent::default()
            },
        )
        .unwrap();
        assert!(!todos_all_checked(&finished));
        assert!(!delivery_declares_no_change(&finished));
        assert!(!finalize_ready(&finished));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 自验结构化字段每轮回执覆盖：上一轮的「无事可做」声明不带到做了新改动的一轮；
    /// 依据不足的声明仍保留（交给收尾判断判 gap），不静默丢弃。
    #[test]
    fn self_check_resets_each_round_and_keeps_weak_declaration() {
        let dir = scratch("selfcheck-reset");
        let id = "1a283a1d9d7-t4";
        dispatched_card(&dir, id);
        let first = on_job(
            &dir,
            &JobEvent {
                id,
                dispatch_id: id,
                phase: "done",
                kind: "managed_task",
                result: NO_CHANGE_RECEIPT,
                ..JobEvent::default()
            },
        )
        .unwrap();
        assert!(delivery_declares_no_change(&first));
        // 下一轮做了新改动、无 marker：声明清空，不再据此触发。
        let next = on_job(
            &dir,
            &JobEvent {
                id,
                dispatch_id: id,
                phase: "done",
                kind: "managed_task",
                result: "本轮补了测试并提交",
                ..JobEvent::default()
            },
        )
        .unwrap();
        assert!(next.self_check.is_none());
        assert!(!delivery_declares_no_change(&next));
        // 依据不足的声明保留在回执中，但不能触发自动结案。
        let weak = on_job(
            &dir,
            &JobEvent {
                id,
                dispatch_id: id,
                phase: "done",
                kind: "managed_task",
                result: "RUMI_SELFCHECK {\"no_change\":{\"reason\":\"无事可做\",\"evidence\":\"\"}}",
                ..JobEvent::default()
            },
        )
        .unwrap();
        assert!(weak.self_check.as_ref().and_then(|check| check.no_change.as_ref()).is_some());
        assert!(!delivery_declares_no_change(&weak));
        assert!(!finalize_ready(&weak));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn receipt_with_todos(todos: &[Todo]) -> String {
        let check = serde_json::json!({
            "tests_passed": 702,
            "baseline_passed": 694,
            "diff_note": "+8 新增测试，零回归",
            "artifacts": ["src/ledger/task/rules.rs"],
            "commit": "abc1234",
            "command": "cargo test --locked --workspace",
            "todos": todos,
        });
        format!(
            "本轮收工。\nRUMI_SELFCHECK {}",
            serde_json::to_string(&check).unwrap()
        )
    }

    /// 命令式执行器无计划上报工具：经回执 todos 字段写回账本，按 n 匹配已有步骤，
    /// completed 带摘要、no_change 带依据即算了结，收尾判断可发起。
    #[test]
    fn receipt_todos_writeback_updates_steps_and_triggers_finalize() {
        let dir = scratch("receipt-writeback");
        let id = "1a283a1d9d7-r1";
        dispatched_card(&dir, id);
        let todos = vec![
            Todo {
                n: Some(1),
                status: TodoStatus::Completed,
                summary: "死锁测试已补并实跑".into(),
                ..Default::default()
            },
            Todo {
                n: Some(2),
                status: TodoStatus::NoChange,
                no_change: Some(NoChangeNote {
                    reason: "基线已实测".into(),
                    evidence: "git stash 实测 694".into(),
                }),
                ..Default::default()
            },
        ];
        let finished = on_job(
            &dir,
            &JobEvent {
                id,
                dispatch_id: id,
                phase: "done",
                kind: "managed_task",
                result: &receipt_with_todos(&todos),
                ..JobEvent::default()
            },
        )
        .unwrap();
        // 折写把已了结步骤移进 result 清单，steps 只留没做的（既有口径）。
        assert!(finished.steps.is_empty(), "两步均了结，折写后移出 steps");
        assert!(finished.result.contains("死锁测试已补并实跑"));
        assert!(todos_all_checked(&finished), "写回后应全了结");
        assert!(finalize_ready(&finished));
        assert_eq!(finished.cursor, 0, "无剩余待跑步骤");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 回执 todos 用提示词约定的最小格式（只有 n/status/summary，无 id/title）
    /// 也必须能解析并写回：Todo 的 id/title 缺省为空串，按 n 匹配已有步骤。
    #[test]
    fn receipt_todos_minimal_documented_format_parses() {
        let dir = scratch("receipt-minimal");
        let id = "1a283a1d9d7-r0";
        dispatched_card(&dir, id);
        let result = "本轮收工。\nRUMI_SELFCHECK {\"tests_passed\":709,\"baseline_passed\":702,\
             \"diff_note\":\"+7\",\"artifacts\":[\"src/ledger/task/rules.rs\"],\"commit\":\"abc1234\",\
             \"command\":\"cargo test --locked --workspace\",\
             \"todos\":[{\"n\":1,\"status\":\"completed\",\"summary\":\"已补并实跑\"},\
             {\"n\":2,\"status\":\"no_change\",\"no_change\":{\"reason\":\"基线已实测\",\"evidence\":\"git stash 694\"}}]}";
        let finished = on_job(
            &dir,
            &JobEvent {
                id,
                dispatch_id: id,
                phase: "done",
                kind: "managed_task",
                result,
                ..JobEvent::default()
            },
        )
        .unwrap();
        assert!(finished.self_check.is_some(), "最小格式应解析成功");
        assert!(finished.steps.is_empty(), "两步均了结，折写后移出 steps");
        assert!(finished.result.contains("已补并实跑"));
        assert!(todos_all_checked(&finished));
        assert!(finalize_ready(&finished));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// skipped 是明确未完成，不能折进「已做」或触发自动结案。
    #[test]
    fn skipped_receipt_step_is_not_counted_as_done() {
        let dir = scratch("receipt-skipped");
        let id = "1a283a1d9d7-s1";
        dispatched_card(&dir, id);
        let todos = vec![
            Todo {
                n: Some(1),
                status: TodoStatus::Skipped,
                summary: "环境缺少依赖，本轮无法执行".into(),
                ..Default::default()
            },
            Todo {
                n: Some(2),
                status: TodoStatus::Completed,
                summary: "其余部分已核对".into(),
                ..Default::default()
            },
        ];
        let finished = on_job(
            &dir,
            &JobEvent {
                id,
                dispatch_id: id,
                phase: "done",
                kind: "managed_task",
                result: &receipt_with_todos(&todos),
                ..JobEvent::default()
            },
        )
        .unwrap();
        assert_eq!(finished.steps.len(), 1, "skipped 步骤应留在待办里");
        assert_eq!(finished.steps[0].status, StepStatus::Skipped);
        assert!(!finalize_ready(&finished), "跳过不能自动收尾为 done");
        assert!(finished.result.contains("还差："), "结果应把跳过项留在还差里");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// failed 必须作为明确失败状态写回，但不能触发自动结案。
    #[test]
    fn failed_receipt_step_is_visible_and_not_done() {
        let dir = scratch("receipt-failed");
        let id = "1a283a1d9d7-f1";
        dispatched_card(&dir, id);
        let todos = vec![Todo {
            n: Some(1),
            status: TodoStatus::Failed,
            summary: "依赖服务返回 503，已尝试三次".into(),
            ..Default::default()
        }];
        let finished = on_job(
            &dir,
            &JobEvent {
                id,
                dispatch_id: id,
                phase: "done",
                kind: "managed_task",
                result: &receipt_with_todos(&todos),
                ..JobEvent::default()
            },
        )
        .unwrap();
        assert!(finished.steps.iter().any(|step|
            step.n == 1 && step.status == StepStatus::Failed
        ), "失败状态必须落到账本而不是停留 pending");
        assert!(!todos_all_checked(&finished));
        assert!(!finalize_ready(&finished));
        let report = crate::ledger::task::task_chat_conclusion(&finished);
        assert!(report.contains("还在办，有一步没做成"), "{report}");
        assert!(crate::ledger::task::public_task_conclusion(&finished).contains("还在办，有一步没做成"));
        assert!(!report.contains("任务卡") && !report.contains("结案"), "{report}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 即使回执带了充分的 no_change，已经明确失败/跳过的步骤也不能被它盖成完成。
    #[test]
    fn failed_step_blocks_no_change_finalize() {
        let dir = scratch("receipt-failed-nochange");
        let id = "1a283a1d9d7-f2";
        dispatched_card(&dir, id);
        let receipt = serde_json::json!({
            "no_change": {"reason": "其余事项无需改动", "evidence": "已核对当前文件"},
            "todos": [{"n": 1, "status": "failed", "summary": "依赖服务不可用"}]
        });
        let result = format!("本轮收工。\nRUMI_SELFCHECK {receipt}");
        let finished = on_job(
            &dir,
            &JobEvent {
                id,
                dispatch_id: id,
                phase: "done",
                kind: "managed_task",
                result: &result,
                ..JobEvent::default()
            },
        )
        .unwrap();
        assert!(finished.steps.iter().any(|step| step.status == StepStatus::Failed));
        assert!(delivery_declares_no_change(&finished));
        assert!(!finalize_ready(&finished));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 回执明确声明受阻时，即使 TODO 全完成也不能自动结案。
    #[test]
    fn blocked_receipt_prevents_auto_done() {
        let dir = scratch("receipt-blocked");
        let id = "1a283a1d9d7-b1";
        dispatched_card(&dir, id);
        let todos = vec![
            Todo { n: Some(1), status: TodoStatus::Completed, summary: "已核对现有配置".into(), ..Default::default() },
            Todo { n: Some(2), status: TodoStatus::Completed, summary: "已准备变更方案".into(), ..Default::default() },
        ];
        let mut check = serde_json::from_str::<serde_json::Value>(&receipt_with_todos(&todos).split_once("RUMI_SELFCHECK ").unwrap().1).unwrap();
        check["blocked"] = serde_json::json!({"reason": "缺少生产接口凭据，无法完成验证", "evidence": "已检查本机配置与账号权限，均无可用凭据"});
        let result = format!("本轮收工。\nRUMI_SELFCHECK {}", serde_json::to_string(&check).unwrap());
        let finished = on_job(
            &dir,
            &JobEvent {
                id,
                dispatch_id: id,
                phase: "done",
                kind: "managed_task",
                result: &result,
                ..JobEvent::default()
            },
        )
        .unwrap();
        assert!(finished.steps.is_empty());
        assert!(delivery_declares_blocked(&finished));
        assert!(!finalize_ready(&finished), "受阻不能自动收尾为 done");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 未结案的受阻卡在对话汇报里不能写成“已收尾”，应展示受阻原因。
    #[test]
    fn blocked_card_report_is_honest_before_closure() {
        let mut card = TaskRecord {
            id: "blocked-report".into(),
            title: "等待生产凭据".into(),
            status: TaskStatus::Doing,
            ..Default::default()
        };
        card.conclusion = "已全部完成。".into();
        card.self_check = Some(crate::ledger::task::DeliverySelfCheck {
            blocked: Some(NoChangeNote {
                reason: "缺少生产接口凭据，无法完成验证".into(),
                evidence: "已检查本机配置与账号权限".into(),
            }),
            ..Default::default()
        });
        let report = crate::ledger::task::task_chat_conclusion(&card);
        assert!(report.contains("受阻：缺少生产接口凭据"), "{report}");
        assert!(!report.contains("已收尾") && !report.contains("已全部完成"), "{report}");
        assert!(!report.contains("任务卡") && !report.contains("结案"), "{report}");
        assert_eq!(
            crate::ledger::task::blocked_conclusion(&card),
            "受阻：缺少生产接口凭据，无法完成验证"
        );
    }

    /// 受阻声明即使缺依据也不能被自动收尾洗成完成。
    #[test]
    fn weak_blocked_declaration_still_prevents_auto_done() {
        let dir = scratch("receipt-blocked-weak");
        let id = "1a283a1d9d7-b0";
        dispatched_card(&dir, id);
        let receipt = serde_json::json!({
            "blocked": {"reason": "卡住了", "evidence": ""},
            "todos": [
                {"n": 1, "status": "completed", "summary": "部分完成"},
                {"n": 2, "status": "completed", "summary": "部分完成二"}
            ]
        });
        let result = format!("本轮收工。\nRUMI_SELFCHECK {receipt}");
        let finished = on_job(
            &dir,
            &JobEvent {
                id,
                dispatch_id: id,
                phase: "done",
                kind: "managed_task",
                result: &result,
                ..JobEvent::default()
            },
        )
        .unwrap();
        assert!(delivery_declares_blocked(&finished));
        assert!(!finalize_ready(&finished));
        let report = crate::ledger::task::blocked_conclusion(&finished);
        assert!(report.contains("受阻：卡住了") && report.contains("说明还不完整"), "{report}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 新一轮没有写短结论时不能沿用上一轮的短结论；空终态也不复用旧结果。
    #[test]
    fn conclusion_and_empty_done_do_not_inherit_previous_round() {
        let dir = scratch("receipt-conclusion-reset");
        let id = "1a283a1d9d7-c1";
        dispatched_card(&dir, id);
        let first = "本轮已完成。\nRUMI_CONCLUSION {\"text\":\"上一轮已完成\"}";
        let finished = on_job(
            &dir,
            &JobEvent { id, dispatch_id: id, phase: "done", kind: "managed_task", result: first, ..JobEvent::default() },
        )
        .unwrap();
        assert_eq!(finished.conclusion, "上一轮已完成");
        let second_result = "本轮受阻。\nRUMI_SELFCHECK {\"blocked\":{\"reason\":\"缺少凭据\",\"evidence\":\"已检查\"}}";
        let second = on_job(
            &dir,
            &JobEvent { id, dispatch_id: id, phase: "done", kind: "managed_task", result: second_result, ..JobEvent::default() },
        )
        .unwrap();
        assert!(second.conclusion.is_empty(), "新受阻回执不能被上一轮成功短结论盖住");
        let third = on_job(
            &dir,
            &JobEvent { id, dispatch_id: id, phase: "done", kind: "managed_task", result: "", ..JobEvent::default() },
        )
        .unwrap();
        assert!(third.delivery_result.trim().is_empty(), "空终态不保留旧交付回执");
        assert!(third.conclusion.is_empty());
        assert!(third.self_check.is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 用户给受阻任务追加新要求后，旧受阻声明与短结论应清理，等待新回执。
    #[test]
    fn requirement_append_clears_stale_blocked_declaration() {
        let dir = scratch("blocked-requirement");
        let id = "1a283a1d9d7-rq1";
        let mut card = TaskRecord {
            id: id.into(),
            goal: "完成交付".into(),
            title: "完成交付".into(),
            scope: "room".into(),
            status: TaskStatus::Doing,
            conclusion: "受阻：等待凭据".into(),
            ..Default::default()
        };
        card.self_check = Some(DeliverySelfCheck {
            blocked: Some(NoChangeNote {
                reason: "等待凭据".into(),
                evidence: "已核对配置".into(),
            }),
            ..Default::default()
        });
        save(&dir, &card).unwrap();
        let updated = crate::ledger::task::merge_requirement(
            &dir,
            id,
            RequirementUpdate {
                source: "alice".into(),
                text: "凭据已经补到环境里，请继续完成验证".into(),
            },
        )
        .unwrap();
        assert!(updated.self_check.is_none());
        assert!(updated.conclusion.is_empty());
        assert!(!delivery_declares_blocked(&updated));
        assert!(updated.requirement_updates.iter().any(|u| u.text.contains("请继续完成验证")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 空错误终态也不能沿用上一轮成功短结论/自验声明。
    #[test]
    fn empty_error_terminal_clears_previous_success_state() {
        let dir = scratch("receipt-error-empty");
        let id = "1a283a1d9d7-e1";
        dispatched_card(&dir, id);
        let first = "本轮已完成。\nRUMI_CONCLUSION {\"text\":\"上一轮已完成\"}";
        on_job(
            &dir,
            &JobEvent { id, dispatch_id: id, phase: "done", kind: "managed_task", result: first, ..JobEvent::default() },
        )
        .unwrap();
        let failed = on_job(
            &dir,
            &JobEvent { id, dispatch_id: id, phase: "error", kind: "managed_task", result: "", ..JobEvent::default() },
        )
        .unwrap();
        assert!(failed.conclusion.is_empty());
        assert!(failed.self_check.is_none());
        assert!(failed.delivery_result.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 公共投影的 blocked 随未结案状态派生，owner 显式结案后不再显示受阻。
    #[test]
    fn public_task_blocked_flag_follows_open_state() {
        let dir = scratch("blocked-projection");
        let id = "1a283a1d9d7-p1";
        let mut card = TaskRecord {
            id: id.into(),
            title: "等待凭据".into(),
            goal: "完成交付".into(),
            scope: "room".into(),
            dispatch_id: "dispatch-1".into(),
            source: TaskSource { from: "alice".into(), ..Default::default() },
            status: TaskStatus::Doing,
            ..Default::default()
        };
        card.self_check = Some(DeliverySelfCheck {
            blocked: Some(NoChangeNote {
                reason: "缺少生产凭据".into(),
                evidence: "已检查配置".into(),
            }),
            ..Default::default()
        });
        save(&dir, &card).unwrap();
        let view = crate::ledger::task::detail(&dir, "alice", id).unwrap();
        assert!(view.blocked);
        card.status = TaskStatus::Done;
        save(&dir, &card).unwrap();
        let view = crate::ledger::task::detail(&dir, "alice", id).unwrap();
        assert!(!view.blocked, "已结案卡不能再被展示为受阻");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 回执写回的 no_change 缺依据：保持 pending，不当作已完成，交收尾判断判 gap。
    #[test]
    fn receipt_todos_no_change_without_evidence_stays_pending() {
        let dir = scratch("receipt-weak");
        let id = "1a283a1d9d7-r2";
        dispatched_card(&dir, id);
        let todos = vec![
            Todo {
                n: Some(1),
                status: TodoStatus::Completed,
                summary: "已补".into(),
                ..Default::default()
            },
            Todo {
                n: Some(2),
                status: TodoStatus::NoChange,
                no_change: Some(NoChangeNote {
                    reason: "无需改动".into(),
                    evidence: String::new(),
                }),
                ..Default::default()
            },
        ];
        let finished = on_job(
            &dir,
            &JobEvent {
                id,
                dispatch_id: id,
                phase: "done",
                kind: "managed_task",
                result: &receipt_with_todos(&todos),
                ..JobEvent::default()
            },
        )
        .unwrap();
        // step1 completed 折写移出；step2 缺依据保持 pending，留在 steps。
        assert!(finished.result.contains("已补"));
        assert_eq!(finished.steps.len(), 1);
        assert_eq!(finished.steps[0].n, 2);
        assert_eq!(finished.steps[0].status, StepStatus::Pending, "缺依据保持 pending");
        assert!(!todos_all_checked(&finished));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 回执写回 completed 缺摘要：保持 pending（区分「没做」与「做了」）。
    #[test]
    fn receipt_todos_completed_without_summary_stays_pending() {
        let dir = scratch("receipt-nosummary");
        let id = "1a283a1d9d7-r3";
        dispatched_card(&dir, id);
        let todos = vec![Todo {
            n: Some(1),
            status: TodoStatus::Completed,
            summary: String::new(),
            ..Default::default()
        }];
        let finished = on_job(
            &dir,
            &JobEvent {
                id,
                dispatch_id: id,
                phase: "done",
                kind: "managed_task",
                result: &receipt_with_todos(&todos),
                ..JobEvent::default()
            },
        )
        .unwrap();
        assert_eq!(finished.steps[0].status, StepStatus::Pending);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 回执写回只更新已有步骤：未知 n/title 忽略，不新建、不删除步骤。
    #[test]
    fn receipt_todos_do_not_create_or_delete_steps() {
        let dir = scratch("receipt-nocreate");
        let id = "1a283a1d9d7-r4";
        dispatched_card(&dir, id);
        let todos = vec![
            Todo {
                n: Some(99),
                status: TodoStatus::Completed,
                summary: "不存在的序号".into(),
                ..Default::default()
            },
            Todo {
                title: "不存在的步骤".into(),
                status: TodoStatus::Completed,
                summary: "不存在的标题".into(),
                ..Default::default()
            },
        ];
        let finished = on_job(
            &dir,
            &JobEvent {
                id,
                dispatch_id: id,
                phase: "done",
                kind: "managed_task",
                result: &receipt_with_todos(&todos),
                ..JobEvent::default()
            },
        )
        .unwrap();
        assert_eq!(finished.steps.len(), 2, "不新建步骤");
        assert!(finished.steps.iter().all(|s| s.status == StepStatus::Pending));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[test]
fn save_backfills_creation_time_and_rejects_invalid_ids() {
    let dir = std::env::temp_dir().join(format!("rumi-save-invariants-{}", rumi_core::protocol::nid()));
    let _ = std::fs::remove_dir_all(&dir);
    let record = TaskRecord {
        id: "inv-card".into(),
        ..Default::default()
    };
    save(&dir, &record).unwrap();
    assert!(load(&dir, "inv-card").unwrap().created_ms > 0);
    for bad in ["", "../evil", "a/b"] {
        let record = TaskRecord {
            id: bad.into(),
            ..Default::default()
        };
        assert!(save(&dir, &record).is_err(), "id {bad:?} 应被拒绝");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn save_accepts_all_three_states_alongside_delivered_job_rows() {
    let dir = std::env::temp_dir().join(format!("rumi-save-phase-{}", rumi_core::protocol::nid()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("log")).unwrap();
    let mut record = TaskRecord {
        id: "card-x".into(),
        jobs: vec!["job-x".into()],
        ..Default::default()
    };
    // 三态下 todo/doing/done 都可由已交付的 job 合法到达：
    // 失败回 todo、崩溃停 doing、收尾判 done，不再做「矛盾」拒绝。
    std::fs::write(dir.join("log/jobs"), "1\tjob-x\ta\tb\tdone\n").unwrap();
    for status in TaskStatus::all() {
        record.status = status;
        save(&dir, &record).unwrap();
        assert_eq!(load(&dir, "card-x").unwrap().status, status);
    }
    // 没有 job 行时同样可落盘。
    std::fs::remove_file(dir.join("log/jobs")).unwrap();
    save(&dir, &record).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn save_enforces_done_transition_invariants() {
    let dir =
        std::env::temp_dir().join(format!("rumi-save-transition-{}", rumi_core::protocol::nid()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut record = TaskRecord {
        id: "transition-card".into(),
        steps: vec![TaskStep {
            n: 1,
            title: "未完成的步骤".into(),
            status: StepStatus::Pending,
            ..Default::default()
        }],
        ..Default::default()
    };
    save(&dir, &record).unwrap();
    record.status = TaskStatus::Done;
    let error = save(&dir, &record).unwrap_err();
    assert!(error.to_string().contains("未了结 TODO"), "{error}");
    record.steps[0].status = StepStatus::Done;
    save(&dir, &record).unwrap();
    // 终态不可回退：直接改 todo 或 doing 都被拒绝。
    record.status = TaskStatus::Todo;
    let error = save(&dir, &record).unwrap_err();
    assert!(error.to_string().contains("拒绝回退"), "{error}");
    record.status = TaskStatus::Doing;
    assert!(save(&dir, &record).is_err());
    // 追加新要求是显式重开通道。
    record.status = TaskStatus::Todo;
    record.requirement_updates.push(RequirementUpdate {
        source: "owner".into(),
        text: "补一项新要求".into(),
    });
    save(&dir, &record).unwrap();
    assert_eq!(load(&dir, "transition-card").unwrap().status, TaskStatus::Todo);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn save_rejects_no_change_steps_without_substantiated_note() {
    let dir =
        std::env::temp_dir().join(format!("rumi-save-nochange-{}", rumi_core::protocol::nid()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut record = TaskRecord {
        id: "nc-card".into(),
        steps: vec![TaskStep {
            n: 1,
            title: "核对已有测试".into(),
            status: StepStatus::NoChange,
            no_change: Some(NoChangeNote {
                reason: "测试已存在".into(),
                evidence: "tests.rs:save_backfills_creation_time_and_rejects_invalid_ids".into(),
            }),
            ..Default::default()
        }],
        ..Default::default()
    };
    // 依据充分的 no_change 合法落盘。
    save(&dir, &record).unwrap();
    let baseline = std::fs::read(dir.join("log/task/nc-card.json")).unwrap();
    // 缺登记／空理由／空依据都拒绝（InvalidInput），盘上快照不被改写。
    for note in [
        None,
        Some(NoChangeNote {
            reason: String::new(),
            evidence: "tests.rs:1".into(),
        }),
        Some(NoChangeNote {
            reason: "本轮无新改动".into(),
            evidence: "  ".into(),
        }),
    ] {
        record.steps[0].no_change = note;
        let error = save(&dir, &record).expect_err("缺依据的 no_change 应被拒绝");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("nc-card"), "{error}");
        assert_eq!(
            std::fs::read(dir.join("log/task/nc-card.json")).unwrap(),
            baseline,
            "拒绝写入不得改写盘上快照"
        );
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn tool_events_move_to_typed_dir_and_merge_legacy_leftovers() {
    let dir = std::env::temp_dir().join(format!("rumi-tool-mig-{}", rumi_core::protocol::nid()));
    let _ = std::fs::remove_dir_all(&dir);
    let legacy = legacy_tool_event_path(&dir, "job-mig");
    std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
    let line = |target: &str, ts: u64| {
        format!("{{\"job_id\":\"job-mig\",\"action\":\"执行\",\"target\":\"{target}\",\"result\":\"完成\",\"ts\":{ts}}}\n")
    };
    std::fs::write(&legacy, line("t1", 1)).unwrap();
    // 读路径兼容旧平铺位置。
    assert_eq!(tool_event_lines(&dir, "job-mig").len(), 1);
    // 写路径自动搬迁并追加。
    record_tool_event(&dir, "job-mig", "执行", "t2", "完成", "runner").unwrap();
    assert!(!legacy.exists());
    assert!(tool_event_path(&dir, "job-mig").exists());
    assert_eq!(tool_event_lines(&dir, "job-mig").len(), 2);
    // 两者并存（混版窗口）：旧内容并到新文件前面，旧文件移除。
    std::fs::write(&legacy, line("t0", 0)).unwrap();
    assert!(migrate_legacy_tool_event(&dir, "job-mig").unwrap());
    assert!(!legacy.exists());
    let contents = std::fs::read_to_string(tool_event_path(&dir, "job-mig")).unwrap();
    let targets: Vec<String> = contents
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap()["target"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(targets, ["t0", "t1", "t2"]);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn turn_tool_events_stay_out_of_task_ledger_and_merge_on_read() {
    let dir = std::env::temp_dir().join(format!("rumi-turn-event-{}", rumi_core::protocol::nid()));
    let _ = std::fs::remove_dir_all(&dir);
    // 无归属卡的执行轮：事件进轮次目录，不进任务事件目录。
    record_turn_tool_event(&dir, "turn-1", "执行", "t1", "完成").unwrap();
    assert!(turn_tool_event_path(&dir, "turn-1").exists());
    assert!(!tool_event_path(&dir, "turn-1").exists());
    assert_eq!(tool_event_lines(&dir, "turn-1").len(), 1);
    // 同一 job 建卡后落任务事件；读侧按时间合并两个目录，不丢早期轮次证据。
    record_tool_event(&dir, "turn-1", "执行", "t2", "完成", "runner").unwrap();
    assert!(tool_event_path(&dir, "turn-1").exists());
    let lines = tool_event_lines(&dir, "turn-1");
    assert_eq!(lines.len(), 2);
    assert!(lines[0].contains("t1"), "{lines:?}");
    assert!(lines[1].contains("t2"), "{lines:?}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn sidecars_move_to_typed_dir_and_merge_legacy_leftovers() {
    let dir = std::env::temp_dir().join(format!("rumi-sidecar-mig-{}", rumi_core::protocol::nid()));
    let _ = std::fs::remove_dir_all(&dir);
    let legacy = legacy_sidecar_path(&dir, "card-mig");
    std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
    let step = |title: &str| TaskStep {
        title: title.into(),
        ..Default::default()
    };
    std::fs::write(&legacy, serde_json::to_vec(&vec![step("old")]).unwrap()).unwrap();
    // 读路径兼容旧平铺位置。
    assert_eq!(archived_events(&dir, "card-mig").len(), 1);
    assert!(migrate_legacy_sidecar(&dir, "card-mig").unwrap());
    assert!(!legacy.exists());
    assert!(sidecar_dir(&dir).join("card-mig.json").exists());
    assert_eq!(archived_events(&dir, "card-mig")[0].title, "old");
    // 两者并存：旧内容并到新文件前面，旧文件移除。
    std::fs::write(&legacy, serde_json::to_vec(&vec![step("new")]).unwrap()).unwrap();
    assert!(migrate_legacy_sidecar(&dir, "card-mig").unwrap());
    assert!(!legacy.exists());
    let all = archived_events(&dir, "card-mig");
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].title, "new");
    assert_eq!(all[1].title, "old");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// 兼容回放：超限裁剪只移动不删——侧车（原顺序）＋卡内窗口拼回后与压缩前事件流一致；
/// 移出的 Running 事件收成 Done；二次裁剪侧车按序追加、计数累加。
#[test]
fn oversized_card_spills_oldest_events_and_replays_identically() {
    let dir = std::env::temp_dir().join(format!("rumi-spill-replay-{}", rumi_core::protocol::nid()));
    let _ = std::fs::remove_dir_all(&dir);
    let step = |n: usize, filler: char| TaskStep {
        title: format!("step-{n}"),
        summary: filler.to_string().repeat(1024),
        status: StepStatus::Done,
        started_ms: n as u64 + 1,
        ..Default::default()
    };
    let mut events: Vec<TaskStep> = (0..60).map(|n| step(n, 'x')).collect();
    events[0].status = StepStatus::Running;
    let record = TaskRecord {
        id: "spill-card".into(),
        events: events.clone(),
        ..Default::default()
    };
    save(&dir, &record).unwrap();
    let loaded = load(&dir, "spill-card").unwrap();
    assert!(loaded.events.len() < events.len(), "超限应裁剪");
    assert!(loaded.events.len() >= 3, "窗口最少保留 3 条");
    assert_eq!(loaded.events_archived as usize, events.len() - loaded.events.len());
    assert!(sidecar_dir(&dir).join("spill-card.json").exists());
    let archived = archived_events(&dir, "spill-card");
    assert_eq!(archived.len(), loaded.events_archived as usize);
    let mut replay = archived.clone();
    replay.extend(loaded.events.clone());
    assert_eq!(replay.len(), events.len());
    for (got, want) in replay.iter().zip(&events) {
        assert_eq!(got.title, want.title);
        assert_eq!(got.summary, want.summary);
    }
    // 移出的 Running 事件不留永远 running 的侧车记录。
    assert_eq!(archived[0].status, StepStatus::Done);
    assert_eq!(archived[0].ended_ms, archived[0].started_ms);
    let bytes = std::fs::read(dir.join("log/task/spill-card.json")).unwrap();
    assert!(bytes.len() <= 48 * 1024, "卡本身降回上限内：{}", bytes.len());
    // 二次裁剪：侧车按原顺序追加，计数累加，拼回仍无损。
    let mut more = loaded.clone();
    more.events.extend((60..90).map(|n| step(n, 'y')));
    save(&dir, &more).unwrap();
    let loaded2 = load(&dir, "spill-card").unwrap();
    let archived2 = archived_events(&dir, "spill-card");
    assert!(archived2.len() > archived.len());
    assert_eq!(archived2.len(), loaded2.events_archived as usize);
    let mut replay2 = archived2;
    replay2.extend(loaded2.events.clone());
    let titles: Vec<&str> = replay2.iter().map(|e| e.title.as_str()).collect();
    let want: Vec<String> = (0..90).map(|n| format!("step-{n}")).collect();
    assert_eq!(titles, want.iter().map(String::as_str).collect::<Vec<_>>());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// 窗口不超过 EVENTS_MIN_KEEP 时即使超限也不裁剪——宁可卡片大一点，不能清空窗口。
#[test]
fn tiny_event_window_never_spills_even_over_limit() {
    let dir = std::env::temp_dir().join(format!("rumi-spill-min-keep-{}", rumi_core::protocol::nid()));
    let _ = std::fs::remove_dir_all(&dir);
    let record = TaskRecord {
        id: "tiny-window".into(),
        events: (0..3)
            .map(|n| TaskStep {
                title: format!("big-{n}"),
                summary: "x".repeat(30 * 1024),
                status: StepStatus::Done,
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    save(&dir, &record).unwrap();
    let loaded = load(&dir, "tiny-window").unwrap();
    assert_eq!(loaded.events.len(), 3);
    assert_eq!(loaded.events_archived, 0);
    assert!(archived_events(&dir, "tiny-window").is_empty());
    assert!(!sidecar_dir(&dir).join("tiny-window.json").exists());
    let bytes = std::fs::read(dir.join("log/task/tiny-window.json")).unwrap();
    assert!(bytes.len() > 48 * 1024);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// 外链合并兼容：盘上旧链接是历史事实不随新快照丢失；归一后全同的链接去重，
/// 新链接追加；add_external_link 复用已有项、缺有效字段拒收。
#[test]
fn save_merges_external_links_without_losing_history_or_duplicating() {
    let dir = std::env::temp_dir().join(format!("rumi-link-merge-{}", rumi_core::protocol::nid()));
    let _ = std::fs::remove_dir_all(&dir);
    let link = |r#ref: &str| rumi_core::protocol::TaskExternalLink {
        kind: "pr".into(),
        r#ref: r#ref.into(),
        open: format!("https://example.com/pull/{ref}"),
        label: "PR".into(),
    };
    let record = TaskRecord {
        id: "link-card".into(),
        external_links: vec![link("1")],
        ..Default::default()
    };
    save(&dir, &record).unwrap();
    // 过期 Hub 快照只带一条旧链接（含待归一的空白/大小写）和一条新链接。
    let stale = TaskRecord {
        id: "link-card".into(),
        external_links: vec![
            rumi_core::protocol::TaskExternalLink {
                kind: " PR ".into(),
                r#ref: " 1 ".into(),
                open: " https://example.com/pull/1 ".into(),
                label: " PR ".into(),
            },
            link("2"),
        ],
        ..Default::default()
    };
    save(&dir, &stale).unwrap();
    let loaded = load(&dir, "link-card").unwrap();
    assert_eq!(loaded.external_links.len(), 2);
    assert_eq!(loaded.external_links[0].r#ref, "1");
    assert_eq!(loaded.external_links[1].r#ref, "2");
    let again = add_external_link(&dir, "link-card", link("2")).unwrap();
    assert_eq!(again.r#ref, "2");
    assert_eq!(load(&dir, "link-card").unwrap().external_links.len(), 2);
    let bad = add_external_link(
        &dir,
        "link-card",
        rumi_core::protocol::TaskExternalLink {
            kind: "pr".into(),
            r#ref: "  ".into(),
            open: "https://example.com".into(),
            label: String::new(),
        },
    );
    assert!(bad.is_err());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn rewrite_note_links_updates_only_matching_note_links() {
    let dir = std::env::temp_dir().join(format!("rumi-note-rewrite-{}", rumi_core::protocol::nid()));
    let _ = std::fs::remove_dir_all(&dir);
    let record = TaskRecord {
        id: "note-card".into(),
        external_links: vec![
            rumi_core::protocol::TaskExternalLink {
                kind: "note".into(),
                r#ref: "R-old.md".into(),
                label: "R-old 笔记".into(),
                ..Default::default()
            },
            rumi_core::protocol::TaskExternalLink {
                kind: "url".into(),
                r#ref: "https://example.com/R-old".into(),
                label: "R-old".into(),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    save(&dir, &record).unwrap();
    assert_eq!(rewrite_note_links(&dir, "R-old", "R-new"), 1);
    let loaded = load(&dir, "note-card").unwrap();
    assert_eq!(loaded.external_links[0].r#ref, "R-new.md");
    assert_eq!(loaded.external_links[0].label, "R-new 笔记");
    assert_eq!(loaded.external_links[1].r#ref, "https://example.com/R-old");
    assert_eq!(rewrite_note_links(&dir, "R-old", "R-new"), 0);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// 三态迁移：旧账本 `"blocked"` 读盘映射成 `Todo` 并附一行原因，原文字段不丢；
/// 新写入只落三态；旧状态名仍可作筛选别名；规范状态收敛为 3 个。
#[test]
fn legacy_blocked_status_migrates_to_todo_and_stays_readable() {
    let legacy = serde_json::json!({
        "id": "legacy-blocked",
        "status": "blocked",
        "title": "旧阻塞卡",
        "result": "等待外部条件"
    });
    let card = parse_saved(legacy.to_string().as_bytes()).unwrap();
    assert_eq!(card.status, TaskStatus::Todo);
    assert_eq!(card.title, "旧阻塞卡");
    assert!(card.result.contains("等待外部条件"));
    assert!(card.result.contains("回到 todo"));
    assert_eq!(serde_json::to_value(&card).unwrap()["status"], "todo");
    assert_eq!(TaskStatus::from_name("blocked"), Some(TaskStatus::Todo));
    assert_eq!(TaskStatus::from_name("paused"), Some(TaskStatus::Todo));
    assert_eq!(TaskStatus::all().len(), 3);
    assert!(TaskStatus::all().iter().all(|status| status.as_str() != "blocked"));
}


/// 结构化回执的写法容忍度：真实回执里的围栏、跨行 JSON、冒号与 JSON 之后的括号
/// 说明都要能读出负载，否则自验声明与短结论被静默丢掉，收尾门禁形同不存在。
#[cfg(test)]
mod marker_payload_tolerance_tests {
    use super::*;
    use rumi_core::protocol::{StepStatus, TaskStep, TodoStatus};
    use std::path::PathBuf;

    fn scratch(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("rumi-marker-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    fn card(dir: &PathBuf, id: &str) -> TaskRecord {
        let mut card = TaskRecord {
            id: id.into(),
            title: "标记解析".into(),
            goal: "把回执读出来".into(),
            ..Default::default()
        };
        card.dispatch_id = id.into();
        card.status = TaskStatus::Doing;
        card.steps = vec![TaskStep {
            n: 1,
            title: "补死锁测试".into(),
            status: StepStatus::Pending,
            ..Default::default()
        }];
        save(dir, &card).unwrap();
        card
    }

    fn finish(dir: &PathBuf, id: &str, result: &str) -> TaskRecord {
        on_job(
            dir,
            &JobEvent {
                id,
                dispatch_id: id,
                phase: "done",
                kind: "managed_task",
                result,
                ..JobEvent::default()
            },
        )
        .unwrap()
    }

    /// 1a29b039902-3f：JSON 后面跟一句括号说明，整段回执不该作废。
    #[test]
    fn self_check_tolerates_note_after_json() {
        let dir = scratch("trailing-note");
        let id = "1a2ad47d116-t1";
        card(&dir, id);
        let finished = finish(
            &dir,
            id,
            "本轮无步骤。\nRUMI_SELFCHECK {\"todos\":[]}（本卡无 steps）\nRUMI_CONCLUSION {\"text\":\"改动已提交\"}",
        );
        assert!(finished.self_check.is_some(), "JSON 后的括号说明不该让整段丢");
        assert_eq!(finished.conclusion, "改动已提交");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 围栏代码块里跨行打印的 JSON（两种围栏写法都要认）。
    #[test]
    fn self_check_tolerates_fence_and_multiline_json() {
        let dir = scratch("fence");
        let id = "1a2ad47d116-t2";
        card(&dir, id);
        let finished = finish(
            &dir,
            id,
            "收工。\n```RUMI_SELFCHECK\n{\n  \"todos\": [{\"n\": 1, \"status\": \"completed\", \"summary\": \"已补\"}]\n}\n```\n\
             ```RUMI_CONCLUSION\n{\"text\":\"补了死锁测试\"}\n```",
        );
        let check = finished.self_check.as_ref().expect("围栏里的自验要读出来");
        assert_eq!(check.todos.len(), 1);
        assert!(todos_all_checked(&finished), "completed 折写后 TODO 全部了结");
        assert_eq!(check.todos[0].status, TodoStatus::Completed);
        assert_eq!(finished.conclusion, "补了死锁测试");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 只写 `todos: [...]` 与冒号后直接跟结论文字（真实回执里的两种写法）。
    #[test]
    fn receipts_tolerate_todos_shorthand_and_plain_conclusion() {
        let dir = scratch("shorthand");
        let id = "1a2ad47d116-t3";
        card(&dir, id);
        let finished = finish(
            &dir,
            id,
            "收工。\nRUMI_SELFCHECK todos: [{\"n\":1,\"title\":\"补死锁测试\",\"status\":\"completed\",\"summary\":\"已补\"}]\n\
             RUMI_CONCLUSION: 已完成，测试全绿。",
        );
        let check = finished.self_check.as_ref().expect("todos 简写要读出来");
        assert_eq!(check.todos.len(), 1);
        assert!(todos_all_checked(&finished), "completed 折写后 TODO 全部了结");
        assert_eq!(finished.conclusion, "已完成，测试全绿。");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 1a29bbd4ce4-59：步骤状态写成 blocked 时仍算未了结，卡不自动结案。
    #[test]
    fn blocked_todo_status_keeps_card_open() {
        let dir = scratch("blocked-todo");
        let id = "1a2ad47d116-t4";
        card(&dir, id);
        let finished = finish(
            &dir,
            id,
            "这一轮没能推进。\nRUMI_SELFCHECK {\"todos\":[{\"n\":1,\"status\":\"blocked\",\"summary\":\"缺凭据\"}]}",
        );
        let check = finished.self_check.as_ref().expect("blocked 写法的回执不该整段作废");
        assert_eq!(check.todos.len(), 1);
        assert_eq!(finished.steps[0].status, StepStatus::Failed);
        assert!(!finalize_ready(&finished), "受阻的步骤不能当成了结");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

/// 交付结果字段与证据门禁：判「办成了」必须有证据；三态与结案路径不变。
mod delivery_verdict_tests {
    use super::*;
    use std::path::PathBuf;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .join(format!("rumi-verdict-{tag}-{}", rumi_core::protocol::nid()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn dispatched(dir: &PathBuf, id: &str) {
        let mut card = TaskRecord {
            id: id.into(),
            title: "交付结果门禁".into(),
            goal: "跑到有证据为止".into(),
            ..Default::default()
        };
        card.dispatch_id = id.into();
        card.status = TaskStatus::Doing;
        save(dir, &card).unwrap();
    }

    fn finish(dir: &PathBuf, id: &str, result: &str) -> TaskRecord {
        on_job(
            dir,
            &JobEvent {
                id,
                dispatch_id: id,
                phase: "done",
                kind: "managed_task",
                result,
                ..JobEvent::default()
            },
        )
        .unwrap()
    }

    /// 缺证据的交付不得判「办成了」：不自动结案，转「没办成待决定」，三态不变。
    #[test]
    fn missing_evidence_delivery_is_not_succeeded() {
        let dir = scratch("no-evidence");
        let id = "1a2af8b0963-v1";
        dispatched(&dir, id);
        let finished = finish(&dir, id, "做完了，改动已经提交并推送。");
        assert!(!delivery_has_evidence(&finished));
        assert_eq!(finished.delivery_verdict, DeliveryVerdict::Unfinished);
        assert_eq!(judge_delivery(&finished), DeliveryVerdict::Unfinished);
        assert!(finalize_structurally_ready(&finished));
        assert!(!finalize_ready(&finished), "缺证据不能按办成了结案");
        assert!(finalize_needs_owner(&finished), "缺证据要交回提出人");
        assert!(!missing_evidence_gaps(&finished).is_empty());
        // 三态不变：仍在 doing，等提出人决定，不新起状态。
        assert_eq!(finished.status, TaskStatus::Doing);
        assert_eq!(load(&dir, id).unwrap().delivery_verdict, DeliveryVerdict::Unfinished);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 有证据的交付正常结案，结案路径仍是 settle_done 一处。
    #[test]
    fn evidenced_delivery_is_succeeded_and_settles() {
        let dir = scratch("evidence");
        let id = "1a2af8b0963-v2";
        dispatched(&dir, id);
        let receipt = "改动已提交。\nRUMI_SELFCHECK {\"tests_passed\":12,\"baseline_passed\":10,\"diff_note\":\"+2\",\"artifacts\":[\"src/x.rs\"],\"commit\":\"abc1234\",\"command\":\"cargo test --locked --lib\"}";
        let mut finished = finish(&dir, id, receipt);
        assert!(delivery_has_evidence(&finished));
        assert_eq!(finished.delivery_verdict, DeliveryVerdict::Succeeded);
        assert!(finalize_ready(&finished));
        assert!(!finalize_needs_owner(&finished));
        settle_done(&mut finished, "");
        assert_eq!(finished.status, TaskStatus::Done);
        assert_eq!(finished.delivery_verdict, DeliveryVerdict::Succeeded);
        assert_eq!(finished.delivery_state()["verdict"], "succeeded");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 带理由和依据的无改动声明：判「确认无需改动」，可以结案。
    #[test]
    fn substantiated_no_change_is_no_change_verdict() {
        let dir = scratch("no-change");
        let id = "1a2af8b0963-v3";
        dispatched(&dir, id);
        let finished = finish(
            &dir,
            id,
            "核对完成，本轮无新改动。\nRUMI_SELFCHECK {\"no_change\":{\"reason\":\"已核对现状\",\"evidence\":\"读过实现与测试，无需改动\"}}",
        );
        assert_eq!(finished.delivery_verdict, DeliveryVerdict::NoChange);
        assert!(finalize_ready(&finished));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 受阻或步骤失败：一律「没办成待决定」，不许按办成了结案。
    #[test]
    fn blocked_or_failed_delivery_is_unfinished() {
        let dir = scratch("blocked");
        let id = "1a2af8b0963-v4";
        dispatched(&dir, id);
        let finished = finish(
            &dir,
            id,
            "构建失败。\nRUMI_SELFCHECK {\"blocked\":{\"reason\":\"构建失败\",\"evidence\":\"cargo build 报错\"},\"tests_passed\":3}",
        );
        assert_eq!(finished.delivery_verdict, DeliveryVerdict::Unfinished);
        assert!(!finalize_ready(&finished));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 人停的记「已停止」；重跑清掉上一轮判定。
    #[test]
    fn stop_records_stopped_and_start_resets() {
        let dir = scratch("stopped");
        let id = "1a2af8b0963-v5";
        dispatched(&dir, id);
        crate::ledger::control::record(
            &dir,
            id,
            rumi_core::protocol::TaskAction::Stop,
            "alice",
            "job-1",
            None,
        )
        .unwrap();
        let stopped = load(&dir, id).unwrap();
        assert_eq!(stopped.delivery_verdict, DeliveryVerdict::Stopped);
        crate::ledger::control::record(
            &dir,
            id,
            rumi_core::protocol::TaskAction::Start,
            "alice",
            "job-2",
            None,
        )
        .unwrap();
        assert_eq!(load(&dir, id).unwrap().delivery_verdict, DeliveryVerdict::Unknown);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 提出人拍板结案不改写交付结果：缺证据的卡结了案也仍是「没办成待决定」。
    #[test]
    fn owner_close_does_not_upgrade_verdict() {
        let dir = scratch("owner-close");
        let id = "1a2af8b0963-v6";
        dispatched(&dir, id);
        let mut rec = finish(&dir, id, "做完了，没有附证据。");
        assert_eq!(rec.delivery_verdict, DeliveryVerdict::Unfinished);
        close_by_owner(&mut rec);
        assert_eq!(rec.status, TaskStatus::Done);
        assert_eq!(rec.delivery_verdict, DeliveryVerdict::Unfinished);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

mod stall_clock {
    use super::*;
    use rumi_core::protocol::NoChangeNote;

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rumi-stall-{tag}-{}",
            rumi_core::protocol::nid()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    /// 进展时间只在进展指纹变化时推进：记账、去重、报警这类写不刷新它。
    #[test]
    fn progress_clock_only_advances_on_real_progress() {
        let dir = scratch("progress");
        let id = "1a2bstall-1";
        let rec = TaskRecord {
            id: id.into(),
            title: "看进展时钟".into(),
            goal: "跑完并回报".into(),
            status: TaskStatus::Doing,
            ..Default::default()
        };
        save(&dir, &rec).expect("写卡");
        let first = load(&dir, id).expect("读卡");
        assert!(first.last_progress_ms > 0, "首落盘就有进展起点");

        // 只改记账类字段（更新时间、报警去重记录）：进展时间不动。
        let mut bookkeeping = first.clone();
        bookkeeping.updated_ms = first.updated_ms + 60_000;
        bookkeeping.alarms.insert(
            "no_progress".into(),
            AlarmMark {
                last_ms: 1,
                count: 1,
                sig: "x".into(),
            },
        );
        save(&dir, &bookkeeping).expect("记账写");
        let same = load(&dir, id).expect("读卡");
        assert_eq!(same.last_progress_ms, first.last_progress_ms);
        assert_eq!(same.alarms.len(), 1);

        // 真的推进（回执变了）：进展时间往前走。
        let mut moved = same.clone();
        moved.result = "做完了第一步".into();
        moved.updated_ms = same.updated_ms + 60_000;
        save(&dir, &moved).expect("推进写");
        let advanced = load(&dir, id).expect("读卡");
        assert!(advanced.last_progress_ms > first.last_progress_ms);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 受阻起点在首次声明受阻时记下，受阻清掉即清空。
    #[test]
    fn blocked_since_is_stamped_and_cleared() {
        let dir = scratch("blocked");
        let id = "1a2bstall-2";
        let mut rec = TaskRecord {
            id: id.into(),
            title: "受阻时钟".into(),
            goal: "跑完并回报".into(),
            status: TaskStatus::Doing,
            ..Default::default()
        };
        save(&dir, &rec).expect("写卡");
        assert_eq!(load(&dir, id).unwrap().blocked_since_ms, None);

        rec.self_check = Some(DeliverySelfCheck {
            blocked: Some(NoChangeNote {
                reason: "缺环境".into(),
                evidence: "跑不动".into(),
            }),
            ..Default::default()
        });
        save(&dir, &rec).expect("写受阻");
        let blocked = load(&dir, id).expect("读卡");
        let since = blocked.blocked_since_ms.expect("受阻起点");
        // 再次落盘不刷新起点。
        save(&dir, &blocked).expect("再写");
        assert_eq!(load(&dir, id).unwrap().blocked_since_ms, Some(since));

        let mut cleared = load(&dir, id).unwrap();
        cleared.self_check = None;
        save(&dir, &cleared).expect("清受阻");
        assert_eq!(load(&dir, id).unwrap().blocked_since_ms, None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
