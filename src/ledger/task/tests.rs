//! Task regression tests.

use super::*;

#[test]
fn task_checkpoint_round_trips_legacy_card_shape() {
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
    for data in [
        serde_json::json!({}),
        serde_json::json!({"checkpoint": null}),
    ] {
        let card: TaskRecord = serde_json::from_value(data).unwrap();
        assert_eq!(card.checkpoint, TaskCheckpoint::default());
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
        "aide_sessions": [{"id": "SES_1"}],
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
    assert_eq!(saved["aide_sessions"], legacy["aide_sessions"]);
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
        ("auto/cancelled", TaskStatus::Cancelled),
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
        assert_eq!(loaded.status, status, "终态不被迁移改动");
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

/// 旧自由整数优先级：不再排期的卡显式归一到 P1 并留底；合法档位、AUTO 哨兵与
/// 仍会排期的活跃卡一律不动（调度按原始整数排序，改写会动到真实排队顺序）。
#[test]
fn legacy_numeric_priority_is_normalized_and_preserved() {
    let dir = std::env::temp_dir().join(format!("rumi-migrate-pri-{}", rumi_core::protocol::nid()));
    std::fs::create_dir_all(&dir).unwrap();
    let at_rest = |id: &str, priority: i32, mutate: &dyn Fn(&mut TaskRecord)| {
        let mut card = TaskRecord {
            id: id.into(),
            priority,
            ..Default::default()
        };
        mutate(&mut card);
        save(&dir, &card).unwrap();
        load(&dir, id).unwrap()
    };
    // 已删除 / 执行终态 / 已收口 / 已归档搬走：都算不再排期。
    for (id, priority, mutate) in [
        ("deleted", 50, (&|rec: &mut TaskRecord| rec.deleted = true) as &dyn Fn(&mut TaskRecord)),
        ("done", 99, &|rec: &mut TaskRecord| rec.status = TaskStatus::Done),
        ("cancelled", 3, &|rec: &mut TaskRecord| rec.status = TaskStatus::Cancelled),
        ("failed", 7, &|rec: &mut TaskRecord| rec.status = TaskStatus::Failed),
        (
            "moved",
            60,
            &|rec: &mut TaskRecord| rec.archived = "log/archive/20261210/moved".into(),
        ),
    ] {
        let loaded = at_rest(id, priority, mutate);
        assert_eq!(loaded.priority, 1, "{id} 应归一到 P1");
        assert_eq!(loaded.legacy_priority, Some(priority), "{id} 原值留底");
        assert_eq!(
            crate::ledger::task::tier_from_priority(loaded.priority),
            crate::ledger::task::PriorityTier::P1,
            "{id} 不再静默塌成 P0"
        );
        // 幂等：再存一次不覆盖留底。
        save(&dir, &loaded).unwrap();
        let again = load(&dir, id).unwrap();
        assert_eq!(again.legacy_priority, Some(priority), "{id}");
        assert_eq!(again.priority, 1, "{id}");
    }
    // 活跃卡：自由整数照旧，调度顺序不动。
    for (id, status) in [
        ("planned", TaskStatus::Planned),
        ("paused", TaskStatus::Paused),
        ("running", TaskStatus::Running),
    ] {
        let loaded = at_rest(id, 42, &|rec: &mut TaskRecord| rec.status = status);
        assert_eq!(loaded.priority, 42, "{id} 活跃卡不改写");
        assert_eq!(loaded.legacy_priority, None, "{id}");
    }
    // 合法档位与 AUTO 哨兵不动。
    for (input, expect) in [
        (2, 2),
        (1, 1),
        (0, 0),
        (crate::ledger::task::AUTO_PRIORITY, crate::ledger::task::AUTO_PRIORITY),
    ] {
        let id = format!("pri-{input}");
        let loaded = at_rest(&id, input, &|rec: &mut TaskRecord| rec.deleted = true);
        assert_eq!(loaded.priority, expect, "input={input}");
        assert_eq!(loaded.legacy_priority, None, "input={input}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[cfg(test)]
mod card_goal_max_chars_tests {
    use super::{card_goal_max_chars, split_suggestion, DEFAULT_CARD_GOAL_MAX_CHARS};
    use std::path::PathBuf;

    /// 临时目录造 `llm.json`，不碰 `~/.rumi`。
    fn scratch(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("rumi-card-goal-max-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    #[test]
    fn goal_max_chars_reads_config_and_falls_back() {
        assert_eq!(DEFAULT_CARD_GOAL_MAX_CHARS, 4000);
        let dir = scratch("cards");

        // 缺字段 → 默认 4000；5000 字超线。
        std::fs::write(dir.join("llm.json"), r#"{"url":"http://gw"}"#).expect("写 llm.json");
        assert_eq!(card_goal_max_chars(&dir), 4000);
        let goal = "字".repeat(5000);
        assert!(split_suggestion("标题", &goal, 1, 1, 4000).is_some());
        assert!(split_suggestion("标题", &goal, 1, 1, 6000).is_none());

        // 设 6000 → 5000 字不超线。
        std::fs::write(dir.join("llm.json"), r#"{"card_goal_max_chars":6000}"#)
            .expect("写 llm.json");
        assert_eq!(card_goal_max_chars(&dir), 6000);

        // 设 0 → 关闭该条检查，不能反成「任何字数都超」。
        std::fs::write(dir.join("llm.json"), r#"{"card_goal_max_chars":0}"#).expect("写 llm.json");
        assert_eq!(card_goal_max_chars(&dir), 0);
        let long = "字".repeat(9000);
        assert!(split_suggestion("标题", &long, 1, 1, 0).is_none());

        // 格式错、文件缺失 → 回落默认。
        std::fs::write(dir.join("llm.json"), b"{ not json").expect("写 llm.json");
        assert_eq!(card_goal_max_chars(&dir), 4000);
        std::fs::remove_file(dir.join("llm.json")).expect("删 llm.json");
        assert_eq!(card_goal_max_chars(&dir), 4000);

        // 换到 rumi.config.json 的 runtime 节：新文件优先，缺这一节再回落 llm.json。
        std::fs::write(
            dir.join("rumi.config.json"),
            r#"{"runtime":{"card_goal_max_chars":7000}}"#,
        )
        .expect("写 rumi.config.json");
        std::fs::write(dir.join("llm.json"), r#"{"card_goal_max_chars":2000}"#)
            .expect("写 llm.json");
        assert_eq!(card_goal_max_chars(&dir), 7000);
        std::fs::write(dir.join("rumi.config.json"), r#"{"notify":{"hooks":[]}}"#)
            .expect("写 rumi.config.json");
        assert_eq!(card_goal_max_chars(&dir), 2000);

        let _ = std::fs::remove_dir_all(&dir);
    }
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

    /// 没运行体的卡追问：要求以 `新增要求（来源 …）` 落进卡正文，原有目标与验收原文不动。
    #[test]
    fn requirement_lands_in_card_body() {
        let dir = scratch("body");
        let before = card(&dir, TaskStatus::Paused);
        let after = merge_requirement(
            &dir,
            &before.id,
            RequirementUpdate {
                source: "mac".into(),
                text: "再补一句：先看 README".into(),
                acceptance: String::new(),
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
        assert_eq!(after.acceptance, before.acceptance);
        let disk = load(&dir, &before.id).expect("读回");
        assert_eq!(disk.goal, after.goal);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 同一句话重复提交只落一次：连发追问不该把正文撑大两遍。
    #[test]
    fn requirement_merge_is_idempotent() {
        let dir = scratch("twice");
        let before = card(&dir, TaskStatus::Paused);
        let update = RequirementUpdate {
            source: "mac".into(),
            text: "同一条".into(),
            acceptance: String::new(),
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
        let before = card(&dir, TaskStatus::Paused);
        let update = |source: &str, text: &str| RequirementUpdate {
            source: source.into(),
            text: text.into(),
            acceptance: source.into(),
        };

        let recorded =
            record_requirement(&dir, &before.id, update("mac", "检查\t README")).unwrap();
        let repeat =
            merge_requirement(&dir, &before.id, update("phone", "\n检查\u{3000}README ")).unwrap();
        assert_eq!(repeat, recorded);
        assert_eq!(repeat.goal, before.goal);
        assert_eq!(repeat.acceptance, before.acceptance);

        let merged = merge_requirement(&dir, &before.id, update("phone", "检查README")).unwrap();
        assert!(merged.goal.contains("检查README"));
        assert_eq!(merged.requirement_updates.len(), 2);
        let repeat = record_requirement(&dir, &before.id, update("mac", "\n检查README ")).unwrap();
        assert_eq!(repeat, merged);
        assert_eq!(load(&dir, &before.id).unwrap(), merged);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod completion_claim_guard_tests {
    use super::{
        chat_task_report, link, save, unsupported_completion, AcceptanceResult, TaskRecord,
        TaskStatus,
    };
    use std::path::PathBuf;

    fn scratch(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("rumi-claim-guard-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    #[test]
    fn chat_claim_checks_current_statements_after_quotes_and_questions() {
        let dir = scratch("chat-current");
        let background = "快照显示：已派；「已建卡」只是例子。已建卡？";
        assert_eq!(chat_task_report(&dir, "job-chat-current", background), None);
        assert_eq!(
            chat_task_report(
                &dir,
                "job-chat-current",
                &format!("{background}\n本轮我**已*经*建卡**。")
            )
            .as_deref(),
            Some("任务回执：本轮没有可核对的建卡或查卡回执，无法确认所称派单或执行状态。")
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn snapshot_progress_does_not_claim_a_write_in_this_turn() {
        let dir = scratch("snapshot");
        let snapshot =
            "查了本地的会话快照（`tmp/design_worker_recent_sessions.md`），注意这是快照，不是实时状态：\n\
                        \n**最新活跃会话的进展**（结算页任务书，最后 AI 回复 12-12 11:38）：\n\
                        - **关键点：源码已落盘但还没提交**——这是待办，卡在 DESIGN_WORKER 侧的提交动作。";
        let check = |text: &str| unsupported_completion(&dir, "job-snapshot", text);
        assert_eq!(check(snapshot), None);
        assert_eq!(check("快照显示：源码已落盘但还没提交。"), None);
        assert_eq!(
            check("**最新活跃会话的进展**：\n- 报告已落盘。"),
            Some("写入")
        );
        assert_eq!(check("快照显示：旧报告已写入。已建卡"), Some("建卡"));
        assert_eq!(
            check("快照显示：旧报告已写入；「已建卡」只是例子。\n已写入新报告，已建卡。"),
            Some("写入")
        );
        assert_eq!(
            check(&format!("{snapshot}\n- 本轮已写入结算报告。")),
            Some("写入")
        );
        assert_eq!(
            check(&format!("{snapshot}\n\n**本轮结果**：\n- 报告已落盘。")),
            Some("写入")
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn table_examples_are_not_claims_but_result_cells_still_are() {
        let dir = scratch("claim-examples");
        let examples = "| 声明关键词（举例） | 要求的成功工具回执 |\n\
                        |---|---|\n\
                        | 已建卡 / 建卡成功 | 管理任务 create |\n\
                        | **已写入 / 写入成功 / 已落盘** | **写入文件 / 修改文件（或写笔记）** |";
        let check = |text: &str| unsupported_completion(&dir, "job-claim-examples", text);
        assert_eq!(check(examples), None);
        assert_eq!(check(&format!("{examples}\n\n已建卡。")), Some("建卡"));
        assert_eq!(
            check("示例 | 本轮结果\n---|---\n已建卡 | 报告已落盘"),
            Some("写入")
        );
        assert_eq!(
            check("| 操作 | 结果 |\n|---|---|\n| 任务卡 | 已建卡 |"),
            Some("建卡")
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn verified_task_skips_completion_claim_guard() {
        let dir = scratch("verified");
        let task_id = "1a-claim-verified";
        let job_id = "job-claim-verified";
        let mut rec = TaskRecord {
            id: task_id.into(),
            status: TaskStatus::Running,
            acceptance: vec!["甲项".into()],
            acceptance_result: vec![AcceptanceResult {
                text: "甲项".into(),
                result: "pass".into(),
                evidence: "已有证据".into(),
                step: 0,
            }],
            ..Default::default()
        };
        rec.updated_ms = 1;
        save(&dir, &rec).expect("写卡");
        link(&dir, job_id, task_id);
        assert_eq!(
            unsupported_completion(&dir, job_id, "已写入并完成"),
            None,
            "已通过验收的卡不应再被声明回执门禁覆盖"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unverified_task_still_requires_tool_receipt() {
        let dir = scratch("unverified");
        let task_id = "1a-claim-unverified";
        let job_id = "job-claim-unverified";
        let rec = TaskRecord {
            id: task_id.into(),
            status: TaskStatus::Running,
            acceptance: vec!["甲项".into()],
            ..Default::default()
        };
        save(&dir, &rec).expect("写卡");
        link(&dir, job_id, task_id);
        assert_eq!(
            unsupported_completion(&dir, job_id, "已写入并完成"),
            Some("写入")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod verify_without_steps_tests {
    use super::{apply_acceptance_results, save, TaskRecord, TaskStatus};
    use rumi_core::protocol::{AcceptanceResult, StepStatus, TaskStep};
    use std::path::{Path, PathBuf};

    /// 临时数据目录：只放这一张卡，不碰 `~/.rumi`。
    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rumi-nosteps-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    fn card(dir: &Path, tag: &str, steps: Vec<TaskStep>) -> TaskRecord {
        let rec = TaskRecord {
            id: format!("1a25nosteps-{tag}"),
            title: "追问后的卡".into(),
            goal: "把这件事做完".into(),
            status: TaskStatus::Paused,
            acceptance: vec!["甲项".into(), "乙项".into()],
            steps,
            ..Default::default()
        };
        save(dir, &rec).expect("写卡");
        rec
    }

    fn result(text: &str, step: u32) -> AcceptanceResult {
        AcceptanceResult {
            text: text.into(),
            result: "pass".into(),
            evidence: format!("{text}的证据"),
            step,
        }
    }

    /// 没有步骤的卡：模型给的步骤号落不下来，按任务级验收收下，结论能写、卡能收口。
    #[test]
    fn no_steps_card_accepts_results_and_settles() {
        let dir = scratch("empty");
        let rec = card(&dir, "empty", Vec::new());
        let after =
            apply_acceptance_results(&dir, &rec.id, vec![result("甲项", 3), result("乙项", 0)])
                .expect("无步骤的卡该受理 verify");
        assert_eq!(after.acceptance_result.len(), 2);
        assert!(after.acceptance_result.iter().all(|item| item.step == 0));
        assert_eq!(after.status, TaskStatus::Done);
        // 读侧统一读快照：已收口的卡即便旧链是 failed，投影仍是 done。
        assert_eq!(
            crate::ledger::task::projected(&dir, &after.id).unwrap().status,
            TaskStatus::Done
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn passing_acceptance_does_not_release_gate_while_execution_is_running() {
        let dir = scratch("running-verified");
        let mut rec = card(&dir, "running", Vec::new());
        rec.status = TaskStatus::Running;
        save(&dir, &rec).unwrap();
        let verified =
            apply_acceptance_results(&dir, &rec.id, vec![result("甲项", 0), result("乙项", 0)])
                .unwrap();
        let state = verified.delivery_state();
        assert_eq!(state["acceptance_passed"], true);
        assert_eq!(state["gate_released"], false);
        assert!(state["execution_delivered"].is_null());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 有步骤的卡口径不变：指到不存在的步骤仍被拒，不许拿任务级结论糊过去。
    #[test]
    fn stepped_card_still_rejects_unknown_step() {
        let dir = scratch("stepped");
        let step = TaskStep {
            n: 1,
            title: "第一步".into(),
            status: StepStatus::Done,
            ..TaskStep::default()
        };
        let rec = card(&dir, "stepped", vec![step]);
        let error = apply_acceptance_results(&dir, &rec.id, vec![result("甲项", 5)])
            .expect_err("步骤号不存在该拒");
        assert_eq!(error, "核对结果关联的步骤不存在");
        let after = apply_acceptance_results(&dir, &rec.id, vec![result("甲项", 1)])
            .expect("指到已有步骤该受理");
        assert_eq!(after.acceptance_result.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mismatch_acceptance_reports_input_and_card_acceptance_preview() {
        let dir = scratch("mismatch-preview");
        let mut rec = card(&dir, "mismatch-preview", Vec::new());
        rec.acceptance = vec![
            "甲项原文".into(),
            "乙项原文".into(),
            "丙项原文".into(),
            "丁项原文".into(),
            "戊项原文".into(),
            "己项原文".into(),
        ];
        save(&dir, &rec).unwrap();
        let error = apply_acceptance_results(&dir, &rec.id, vec![result("写错的验收项", 0)])
            .expect_err("验收项文本不一致应拒绝");
        assert!(error.contains("核对结果包含未约定验收项：写错的验收项"));
        assert!(error.contains("该卡验收项原文清单（最多 5 条）："));
        assert!(error.contains("甲项原文"));
        assert!(error.contains("戊项原文"));
        assert!(!error.contains("己项原文"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn zero_acceptance_card_returns_specific_hint() {
        let dir = scratch("zero-acceptance");
        let mut rec = card(&dir, "zero-acceptance", Vec::new());
        rec.acceptance.clear();
        save(&dir, &rec).unwrap();
        let error = apply_acceptance_results(&dir, &rec.id, vec![result("甲项", 0)])
            .expect_err("卡上没有验收项应给出补写提示");
        assert_eq!(
            error,
            "核对结果包含未约定验收项：该卡验收 0 项，请先为原卡补写验收项"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod verification_repair_loop_tests {
    use super::{load, on_job, save, AcceptanceResult, JobEvent, TaskRecord, TaskStatus};
    use std::path::PathBuf;

    fn scratch(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("rumi-verify-repair-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    fn base_card(id: &str) -> TaskRecord {
        TaskRecord {
            id: id.into(),
            title: "验收回环".into(),
            goal: "跑完并回报验收".into(),
            status: TaskStatus::Running,
            acceptance: vec!["甲项".into()],
            ..Default::default()
        }
    }

    fn result(text: &str) -> AcceptanceResult {
        AcceptanceResult {
            text: text.into(),
            result: "pass".into(),
            evidence: "证据".into(),
            step: 0,
        }
    }

    #[test]
    fn delivered_dispatch_without_acceptance_items_closes_instead_of_pausing() {
        let dir = scratch("no-acceptance-delivery");
        for (id, output, expected) in [
            (
                "1a27cf1dde7-687",
                "执行回执：改动已提交并落到 main",
                TaskStatus::Done,
            ),
            ("1a27cf1dde7-688", "", TaskStatus::Paused),
        ] {
            let mut card = base_card(id);
            card.acceptance.clear();
            card.begin_dispatch(id.into());
            save(&dir, &card).unwrap();
            let finished = on_job(
                &dir,
                &JobEvent {
                    id,
                    dispatch_id: id,
                    phase: "done",
                    kind: "managed_task",
                    result: output,
                    ..JobEvent::default()
                },
            )
            .unwrap();
            assert_eq!(finished.status, expected, "{id}");
            if expected == TaskStatus::Done {
                assert_eq!(finished.delivery_state()["gate_released"], true);
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn delivery_keeps_original_output_without_bypassing_other_checks() {
        for (tag, runner, output, extra, expected) in [
            ("mismatch", "workerone", "bye", None, "fail"),
            ("wrong-runner", "rumi", "hi", None, "unverified"),
            (
                "mixed",
                "workerone",
                "hi",
                Some("检查变更范围"),
                "unverified",
            ),
        ] {
            let dir = scratch(tag);
            let id = "1a26939c8f4-1079";
            let mut card = base_card(id);
            card.acceptance = vec!["Workerone 执行器回执中包含字符串「hi」".into()];
            card.acceptance.extend(extra.map(str::to_string));
            save(&dir, &card).unwrap();
            let card = on_job(
                &dir,
                &JobEvent {
                    id,
                    runner,
                    phase: "done",
                    kind: "managed_task",
                    result: output,
                    ..JobEvent::default()
                },
            )
            .unwrap();
            assert_eq!(card.status, TaskStatus::Paused, "{tag}");
            assert_eq!(card.acceptance_result[0].result, expected, "{tag}");
            assert_eq!(load(&dir, id).unwrap().delivery_result, output, "{tag}");
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn literal_inline_probe_checks_the_current_receipt_not_just_a_completion_claim() {
        let dir = scratch("literal-inline-probe");
        for (id, output, expected) in [
            ("1a26939c8f4-1080", "FIXTURE-OK", "pass"),
            ("1a26939c8f4-1081", "已完成", "fail"),
        ] {
            let mut card = base_card(id);
            card.begin_dispatch(id.into());
            card.acceptance = vec!["执行器返回实际回执，且回执中包含字符串「FIXTURE-OK」".into()];
            save(&dir, &card).unwrap();
            let finished = on_job(
                &dir,
                &JobEvent {
                    id,
                    dispatch_id: id,
                    runner: "workertwo",
                    phase: "done",
                    kind: "managed_task",
                    result: output,
                    ..JobEvent::default()
                },
            )
            .unwrap();
            assert_eq!(finished.acceptance_result[0].result, expected);
            assert_eq!(finished.status == TaskStatus::Done, expected == "pass");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn verify_replays_readme_receipt_from_returned_card() {
        let dir = scratch("readme-receipt");
        let id = "1a2697108f6-182";
        let mut card = base_card(id);
        let check = "回执含改动后第 3 行原文与 `git diff -- README.md` 输出";
        let old = "**编排工作台**：Hub 维护权威任务账本，负责派单、验收、记账和判停；实际工作由可插拔执行器完成。Rust 编写，单二进制 + 一个核心库 `rumi-core`。";
        let new = old.replacen("工作台", "工作台（rumi）", 1);
        let patch = format!(
            "diff --git a/README.md b/README.md\nindex 8be852b..64d19c5 100644\n\
             --- a/README.md\n+++ b/README.md\n@@ -1,6 +1,6 @@\n # Rumi\n \n-{old}\n+{new}\n \n ## 为什么叫 Rumi"
        );
        let checks = [
            "README.md 第 3 行现以 `**编排工作台（rumi）**：` 开头，且该行除插入 `（rumi）` 外其余文字与基线完全一致",
            "`git diff -- README.md` 仅显示第 3 行这一处改动，无其他行、其他文件增删",
        ];
        card.acceptance = checks
            .into_iter()
            .chain([check])
            .map(str::to_string)
            .collect();
        let results = vec![
            AcceptanceResult {
                evidence: "与基线逐字比对".into(),
                ..result(checks[0])
            },
            AcceptanceResult {
                evidence: "仅一个 hunk 和一行增删".into(),
                ..result(checks[1])
            },
        ];
        card.acceptance_result = results.clone();
        card.status = TaskStatus::Paused;
        card.delivery_job = id.into();
        super::mark_verification_return(&mut card, id);
        super::seed_acceptance_draft(&mut card);
        for output in [
            format!("**README.md 第 3 行原文**\n\n```text\n{new}\n```"),
            format!("**`git diff -- README.md`**\n\n```diff\n{patch}\n```"),
            format!(
                "{new}\n```diff\n{}\n```",
                patch.replace("@@ -1,6 +1,6 @@", "@@ -2,6 +2,6 @@")
            ),
        ] {
            card.delivery_result = output;
            save(&dir, &card).unwrap();
            assert!(super::apply_acceptance_results(&dir, id, results.clone())
                .unwrap_err()
                .contains("未逐条回报"));
        }
        card.delivery_result = format!(
            "**README.md 第 3 行原文**\n\n```text\n{new}\n```\n\n**`git diff -- README.md`**\n\n```diff\n{patch}\n```"
        );
        save(&dir, &card).unwrap();
        let after = super::apply_acceptance_results(&dir, id, results).unwrap();
        assert_eq!(after.status, TaskStatus::Done);
        assert_eq!(after.acceptance_result[2].text, check);
        assert_eq!(after.acceptance_result[2].result, "pass");
        assert!(after.acceptance_result[2].evidence.contains(&new));
        assert!(after.verification_return().is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn text_delivery_checks_both_literals_without_covering_unrelated_items() {
        let dir = scratch("two-literals");
        let id = "1a25repair-literals";
        let mut card = base_card(id);
        card.acceptance = vec!["回执含 `alpha与beta` 和 「gamma」".into(), "甲项".into()];
        save(&dir, &card).unwrap();
        let card = on_job(
            &dir,
            &JobEvent {
                id,
                phase: "done",
                kind: "managed_task",
                result: "alpha与beta\ngamma",
                ..JobEvent::default()
            },
        )
        .unwrap();
        assert_eq!(card.status, TaskStatus::Paused);
        assert_eq!(card.acceptance_result[0].result, "pass");
        assert_eq!(
            card.verification_return().unwrap()["checks"],
            serde_json::json!(["甲项"])
        );
        assert!(
            rumi_core::protocol::delivery_check_evidence(&card.acceptance[0], "gamma").is_none()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rejected_verification_requires_fresh_evidence_and_fresh_tool_receipt() {
        let dir = scratch("fresh-evidence");
        let id = "1a25repair-fresh";
        let mut card = base_card(id);
        card.acceptance.push("乙项".into());
        let old = AcceptanceResult {
            result: "fail".into(),
            ..result("甲项")
        };
        card.acceptance_result = vec![old, result("乙项")];
        save(&dir, &card).unwrap();
        super::record_tool_event(&dir, id, "写入文件", "sample", "失败", "rumi").unwrap();
        super::record_tool_event(&dir, id, "读取文件", "sample", "完成", "rumi").unwrap();
        assert!(load(&dir, id).unwrap().delivery_state()["artifact_written"].is_null());
        let rejected = on_job(
            &dir,
            &JobEvent {
                id,
                phase: "done",
                kind: "managed_task",
                result: "本轮完成",
                ts: 1,
                ..JobEvent::default()
            },
        )
        .unwrap();
        assert_eq!(rejected.status, TaskStatus::Paused);
        let persisted = load(&dir, id).unwrap();
        assert_eq!(
            persisted.verification_return().unwrap()["checks"],
            serde_json::json!(["甲项"])
        );
        assert_eq!(persisted.delivery_state()["execution_delivered"], id);
        assert_eq!(persisted.delivery_state()["acceptance_passed"], false);
        assert_eq!(persisted.delivery_state()["gate_released"], false);
        let prompt =
            crate::ledger::control::resume_prompt(id, "原目标", "补了新证据再交", Some(&persisted));
        assert!(prompt.contains("甲项") && !prompt.contains("乙项"));
        let fresh = AcceptanceResult {
            evidence: "sample 第二次核对通过".into(),
            ..result("甲项")
        };
        assert!(
            super::apply_acceptance_results(&dir, id, vec![fresh.clone(), result("乙项")])
                .unwrap_err()
                .contains("缺少补验成功")
        );
        super::record_tool_event(&dir, id, "写入文件", "sample", "完成", "rumi").unwrap();
        super::record_tool_event(&dir, id, "读取文件", "sample", "完成", "rumi").unwrap();
        for evidence in ["证据", "甲项。"] {
            let claimed = AcceptanceResult {
                evidence: evidence.into(),
                ..result("甲项")
            };
            assert!(
                super::apply_acceptance_results(&dir, id, vec![claimed, result("乙项")])
                    .unwrap_err()
                    .contains("必须补交新证据")
            );
        }
        let verified =
            super::apply_acceptance_results(&dir, id, vec![fresh, result("乙项")]).unwrap();
        assert_eq!(verified.status, TaskStatus::Done);
        let state = verified.delivery_state();
        assert_eq!(state["artifact_written"]["target"], "sample");
        assert_eq!(state["acceptance_passed"], true);
        assert_eq!(state["gate_released"], true);
        let reopen = crate::ledger::control::resume_prompt(id, "原目标", "", Some(&verified));
        assert!(
            reopen.contains("重开核对引用") && reopen.contains("甲项") && reopen.contains("乙项")
        );
        let request = crate::task_ops::continue_request(&verified, Some("补了新证据再交")).unwrap();
        assert!(request.text.contains("重开核对引用") && request.text.contains("甲项"));
        let failed = AcceptanceResult {
            result: "fail".into(),
            ..result("乙项")
        };
        let returned =
            super::apply_acceptance_results(&dir, id, vec![result("甲项"), failed]).unwrap();
        assert_eq!(returned.status, TaskStatus::Paused);
        assert_eq!(
            returned.verification_return().unwrap()["checks"],
            serde_json::json!(["乙项"])
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn adapter_custom_actions_count_as_fresh_evidence_but_known_edits_do_not() {
        for (tag, action, expect_ok) in [
            ("custom", "Chrome 脚本", true),
            ("known-edit", "修改", false),
        ] {
            let dir = scratch(tag);
            let id = "1a25repair-custom";
            let mut card = base_card(id);
            card.acceptance_result = vec![AcceptanceResult {
                result: "fail".into(),
                ..result("甲项")
            }];
            save(&dir, &card).unwrap();
            let rejected = on_job(
                &dir,
                &JobEvent {
                    id,
                    phase: "done",
                    kind: "managed_task",
                    result: "本轮完成",
                    ts: 1,
                    ..JobEvent::default()
                },
            )
            .unwrap();
            assert_eq!(rejected.status, TaskStatus::Paused, "{tag}");
            super::record_tool_event(&dir, id, action, "sample", "完成", "rumi").unwrap();
            let fresh = AcceptanceResult {
                evidence: "sample 第二次核对通过".into(),
                ..result("甲项")
            };
            let outcome = super::apply_acceptance_results(&dir, id, vec![fresh]);
            if expect_ok {
                assert_eq!(outcome.unwrap().status, TaskStatus::Done, "{tag}");
            } else {
                assert!(outcome.unwrap_err().contains("缺少补验成功"), "{tag}");
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn missing_verify_downgrade_once_per_job() {
        let dir = scratch("dup");
        let id = "1a25repair-dup";
        save(&dir, &base_card(id)).expect("写卡");
        let done = JobEvent {
            id,
            phase: "done",
            result: "本轮完成",
            kind: "managed_task",
            ts: 1,
            ..JobEvent::default()
        };
        let accepted = JobEvent {
            id,
            phase: "accepted",
            result: "本轮完成",
            kind: "managed_task",
            ts: 2,
            ..JobEvent::default()
        };
        on_job(&dir, &done).expect("done 应落卡");
        on_job(&dir, &accepted).expect("accepted 应更新卡");
        let rec = load(&dir, id).expect("读卡");
        assert_eq!(rec.status, TaskStatus::Paused);
        assert!(rec.verification_repair_attempted);
        assert_eq!(rec.verification_repair_failures, 1);
        assert_eq!(rec.verification_repair_job, id);
        assert_eq!(rec.acceptance_result.len(), 1, "首轮失败应补齐验收草稿");
        assert_eq!(rec.acceptance_result[0].result, "unverified");
        let log = std::fs::read_to_string(dir.join("log/task").join(format!("{id}.log")))
            .expect("读日志");
        assert_eq!(log.matches("完成被退回暂停").count(), 1);
        assert!(log.contains("验收缺口(JSON)："));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 补验轮的新回执仍由 Hub 自动核对：核对通过就结案，不再永久停在补验等待。
    #[test]
    fn repair_round_rechecks_the_fresh_delivery() {
        let dir = scratch("recheck");
        let id = "1a25repair-recheck";
        let mut card = base_card(id);
        card.acceptance = vec!["执行器回执中包含字符串「OK」".into()];
        card.begin_dispatch("d-recheck".into());
        save(&dir, &card).expect("写卡");

        let returned = on_job(
            &dir,
            &JobEvent {
                id,
                dispatch_id: "d-recheck",
                phase: "done",
                kind: "managed_task",
                result: "本轮完成",
                ts: 1,
                ..JobEvent::default()
            },
        )
        .expect("首轮 done");
        assert_eq!(returned.status, TaskStatus::Paused);
        assert!(returned.verification_repair_attempted);

        super::link(&dir, "job2", id);
        on_job(
            &dir,
            &JobEvent {
                id: "job2",
                parent: id,
                dispatch_id: "d-recheck",
                phase: "inflight",
                kind: "managed_task",
                ts: 2,
                ..JobEvent::default()
            },
        )
        .expect("补验轮开工");
        let closed = on_job(
            &dir,
            &JobEvent {
                id: "job2",
                parent: id,
                dispatch_id: "d-recheck",
                phase: "done",
                kind: "managed_task",
                result: "OK 已落地",
                ts: 3,
                ..JobEvent::default()
            },
        )
        .expect("补验轮 done");
        assert_eq!(closed.status, TaskStatus::Done, "新回执核对通过就该结案");
        assert_eq!(closed.acceptance_result[0].result, "pass");
        assert!(!closed.needs_orchestrator);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn start_keeps_results_in_repair_round() {
        let dir = scratch("escalate");
        let id = "1a25repair-up";
        let mut rec = base_card(id);
        rec.acceptance_result = vec![result("甲项")];
        rec.verification_repair_attempted = true;
        rec.status = TaskStatus::Paused;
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
        assert_eq!(
            after_start.acceptance_result.len(),
            1,
            "修复轮内不清已有 verify"
        );
        assert!(after_start.verification_repair_attempted);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn second_missing_verify_escalates_to_orchestrator() {
        let dir = scratch("escalate-2");
        let id = "1a25repair-up2";
        let mut rec = base_card(id);
        rec.verification_repair_attempted = true;
        rec.verification_repair_failures = 1;
        rec.status = TaskStatus::Running;
        save(&dir, &rec).expect("写卡");

        super::link(&dir, "job2", id);
        let done = JobEvent {
            id: "job2",
            parent: id,
            phase: "done",
            result: "再次完成",
            kind: "managed_task",
            ts: 3,
            ..JobEvent::default()
        };
        on_job(&dir, &done).expect("二次 done");
        let upgraded = load(&dir, id).expect("读升级后卡");
        assert_eq!(upgraded.status, TaskStatus::Paused);
        assert!(upgraded.needs_orchestrator);
        assert_eq!(upgraded.verification_repair_failures, 2);
        assert!(
            upgraded.result.contains("needs_orchestrator=true"),
            "卡上要可见熔断标记"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn first_missing_verify_stays_paused_without_orchestrator() {
        let dir = scratch("pause-first");
        let id = "1a25repair-first";
        save(&dir, &base_card(id)).expect("写卡");
        on_job(
            &dir,
            &JobEvent {
                id,
                phase: "done",
                result: "本轮完成",
                kind: "managed_task",
                ts: 1,
                ..JobEvent::default()
            },
        )
        .expect("首轮 done");
        let rec = load(&dir, id).expect("读卡");
        assert_eq!(rec.status, TaskStatus::Paused);
        assert!(!rec.needs_orchestrator);
        assert_eq!(rec.verification_repair_failures, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod delivery_closure_tests {
    use super::{
        completion_error, confirm_owner_closure, fill_readonly_checks, load, record_tool_event,
        save, AcceptanceResult, TaskRecord, TaskStatus,
    };
    use std::path::PathBuf;

    fn scratch(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("rumi-delivery-closure-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    /// 已交付、验收还没通过的派单卡。
    fn delivered_card(id: &str, acceptance: Vec<String>) -> TaskRecord {
        let mut card = TaskRecord {
            id: id.into(),
            title: "交付收尾".into(),
            goal: "做完并回报".into(),
            status: TaskStatus::Paused,
            acceptance,
            ..Default::default()
        };
        card.begin_dispatch(id.into());
        card.delivery_job = id.into();
        card.delivery_dispatch_id = id.into();
        card.delivery_result = "执行回执：产物已生成".into();
        card
    }

    #[test]
    fn owner_empty_verify_closes_delivered_card_without_evidence() {
        let dir = scratch("owner-close");
        let id = "1a27c36e4c1-2b5";
        let mut card = delivered_card(id, vec!["甲项".into()]);
        card.acceptance_result = vec![AcceptanceResult {
            text: "甲项".into(),
            result: "unverified".into(),
            evidence: "待核对".into(),
            step: 0,
        }];
        save(&dir, &card).unwrap();
        let closed = confirm_owner_closure(&dir, id, "owner").unwrap();
        assert_eq!(closed.status, TaskStatus::Done);
        assert!(closed.owner_closed);
        assert!(completion_error(&closed).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn owner_closes_dispatched_card_that_has_no_acceptance_items() {
        let dir = scratch("no-acceptance");
        let id = "1a27a34317f-d";
        let card = delivered_card(id, vec![]);
        save(&dir, &card).unwrap();
        let closed = confirm_owner_closure(&dir, id, "owner").unwrap();
        assert_eq!(closed.status, TaskStatus::Done);
        assert!(completion_error(&closed).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 回执为空的派单卡也能由提出人拍板结案：人工出口不再被回执前置卡死。
    #[test]
    fn owner_closes_without_a_current_delivery() {
        let dir = scratch("no-delivery");
        let id = "1a27a30c38e-201";
        let mut card = delivered_card(id, vec!["甲项".into()]);
        card.delivery_result.clear();
        save(&dir, &card).unwrap();
        let closed = confirm_owner_closure(&dir, id, "owner").expect("无回执也该能人工结案");
        assert_eq!(closed.status, TaskStatus::Done);
        assert!(closed.owner_closed);
        assert!(completion_error(&closed).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn readonly_check_is_decided_from_recorded_write_events() {
        for (tag, write, expected) in [
            ("clean", false, "pass"),
            ("dirty", true, "fail"),
        ] {
            let dir = scratch(tag);
            let id = "1a27c20c80d-194";
            let mut card = delivered_card(id, vec!["全程只读".into()]);
            card.jobs = vec![id.into()];
            save(&dir, &card).unwrap();
            record_tool_event(&dir, id, "读取文件", "sample", "完成", "rumi").unwrap();
            if write {
                record_tool_event(&dir, id, "写入文件", "sample", "完成", "rumi").unwrap();
            }
            let card = load(&dir, id).unwrap();
            let mut results = card.current_acceptance_checks();
            fill_readonly_checks(&dir, &card, &mut results);
            assert_eq!(results[0].result, expected, "{tag}");
            assert!(results[0].evidence.contains("系统工具事件记录"), "{tag}");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn readonly_check_stays_unverified_without_any_event_record() {
        let dir = scratch("no-events");
        let id = "1a27c20c80d-195";
        let mut card = delivered_card(id, vec!["全程只读".into()]);
        card.jobs = vec![id.into()];
        save(&dir, &card).unwrap();
        let card = load(&dir, id).unwrap();
        let mut results = card.current_acceptance_checks();
        fill_readonly_checks(&dir, &card, &mut results);
        assert_eq!(results[0].result, "unverified");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod single_completion_criterion_tests {
    use super::{
        apply_acceptance_results, completion_error, completion_gate_error, load, save,
        AcceptanceResult, TaskRecord, TaskStatus,
    };
    use std::path::PathBuf;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rumi-single-criterion-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    fn pass(text: &str) -> AcceptanceResult {
        AcceptanceResult {
            text: text.into(),
            result: "pass".into(),
            evidence: "已核对通过".into(),
            step: 0,
        }
    }

    /// 已结案、已交付的派单卡（新数据形态基线）。
    fn done_delivered_card(id: &str, acceptance: Vec<String>) -> TaskRecord {
        let mut card = TaskRecord {
            id: id.into(),
            title: "单一完成判据".into(),
            goal: "收口".into(),
            status: TaskStatus::Done,
            acceptance,
            ..Default::default()
        };
        card.begin_dispatch(id.into());
        card.delivery_job = id.into();
        card.delivery_dispatch_id = id.into();
        card.delivery_result = "执行回执：产物已生成".into();
        card
    }

    /// 旧形态：Done 卡残留 acceptance_stale / verification_repair_* 标记，但证据逐条通过。
    /// 对应账本里 1a24b8f3433-5c / 1a25fbcff27-f2 / 1a1b0b112a5-a：结案结论不得被残留标记推翻。
    #[test]
    fn done_card_with_residual_flags_stays_closed() {
        let dir = scratch("residual-flags");
        let id = "1a280ad6e0a-r1";
        let mut card = done_delivered_card(id, vec!["甲项".into(), "乙项".into()]);
        card.acceptance_result = vec![pass("甲项"), pass("乙项")];
        card.acceptance_stale = true;
        card.verification_repair_attempted = true;
        card.verification_repair_failures = 2;
        save(&dir, &card).unwrap();
        let loaded = load(&dir, id).unwrap();
        assert!(completion_error(&loaded).is_none());
        assert!(completion_gate_error(&loaded).is_none());
        let state = loaded.delivery_state();
        assert_eq!(state["gate_released"], true);
        assert_eq!(state["acceptance_passed"], true);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 旧形态：旧协议 Done 卡有验收项却没有结构化结论（对应 1a1a9270877-4）。
    /// 快照权威保住结案（gate_released），但证据不齐所以不自动收口归档。
    #[test]
    fn legacy_done_card_without_structured_results_stays_closed() {
        let dir = scratch("legacy-missing");
        let id = "1a280ad6e0a-r2";
        let mut card = done_delivered_card(id, vec!["甲项".into()]);
        card.acceptance_stale = true;
        save(&dir, &card).unwrap();
        let loaded = load(&dir, id).unwrap();
        assert!(completion_error(&loaded).is_none());
        assert!(completion_gate_error(&loaded).is_some());
        assert_eq!(loaded.delivery_state()["gate_released"], true);
        assert!(!loaded.auto_closed());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 新形态：干净的 Done 卡，结论不变且自动收口。
    #[test]
    fn clean_done_card_is_unchanged_and_auto_archived() {
        let dir = scratch("clean-done");
        let id = "1a280ad6e0a-r3";
        let mut card = done_delivered_card(id, vec!["甲项".into()]);
        card.acceptance_result = vec![pass("甲项")];
        save(&dir, &card).unwrap();
        let loaded = load(&dir, id).unwrap();
        assert!(completion_error(&loaded).is_none());
        assert_eq!(loaded.delivery_state()["gate_released"], true);
        assert_eq!(loaded.delivery_state()["acceptance_passed"], true);
        assert!(loaded.auto_closed());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 未结案卡：过期结论被折成未核验，门禁仍然挡住（stale 只在未结案时生效）。
    #[test]
    fn non_done_stale_card_still_blocked() {
        let dir = scratch("stale-open");
        let id = "1a280ad6e0a-r4";
        let mut card = done_delivered_card(id, vec!["甲项".into()]);
        card.status = TaskStatus::Paused;
        card.acceptance_result = vec![pass("甲项")];
        card.acceptance_stale = true;
        save(&dir, &card).unwrap();
        let loaded = load(&dir, id).unwrap();
        assert!(completion_error(&loaded).is_some());
        assert_eq!(loaded.delivery_state()["gate_released"], false);
        assert_eq!(loaded.delivery_state()["acceptance_passed"], false);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 未结案补验卡：结论未通过，门禁仍然挡住（补验不变量）。
    #[test]
    fn non_done_repair_card_still_blocked() {
        let dir = scratch("repair-open");
        let id = "1a280ad6e0a-r5";
        let mut card = done_delivered_card(id, vec!["甲项".into()]);
        card.status = TaskStatus::Paused;
        card.acceptance_result = vec![AcceptanceResult {
            result: "unverified".into(),
            evidence: "待补验".into(),
            ..pass("甲项")
        }];
        card.verification_repair_attempted = true;
        save(&dir, &card).unwrap();
        let loaded = load(&dir, id).unwrap();
        assert!(completion_error(&loaded).is_some());
        assert_eq!(loaded.delivery_state()["gate_released"], false);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 未约定依据只提示不关门：约定项齐了就能结案，多出来的项在读侧点名。
    #[test]
    fn undeclared_result_does_not_block_open_card() {
        let dir = scratch("undeclared");
        let id = "1a280ad6e0a-r6";
        let mut card = done_delivered_card(id, vec!["甲项".into()]);
        card.status = TaskStatus::Paused;
        card.acceptance_result = vec![pass("甲项"), pass("丙项")];
        save(&dir, &card).unwrap();
        let loaded = load(&dir, id).unwrap();
        assert!(completion_error(&loaded).is_none());
        assert_eq!(loaded.delivery_state()["undeclared_results"][0], "丙项");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 已结案卡补验交回 fail 结论时仍要重开（前瞻判据，不被快照权威短路）。
    #[test]
    fn done_card_reopens_on_failed_reverification() {
        let dir = scratch("reopen-fail");
        let id = "1a280ad6e0a-r7";
        let mut card = TaskRecord {
            id: id.into(),
            title: "重开核对".into(),
            goal: "补验".into(),
            status: TaskStatus::Done,
            acceptance: vec!["甲项".into(), "乙项".into()],
            ..Default::default()
        };
        card.acceptance_result = vec![pass("甲项"), pass("乙项")];
        save(&dir, &card).unwrap();
        let returned = apply_acceptance_results(
            &dir,
            id,
            vec![
                pass("甲项"),
                AcceptanceResult {
                    result: "fail".into(),
                    evidence: "复核发现缺陷".into(),
                    ..pass("乙项")
                },
            ],
        )
        .unwrap();
        assert_eq!(returned.status, TaskStatus::Paused);
        assert!(returned.verification_repair_attempted);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod plan_lands_steps_tests {
    use super::{on_plan_update, save, TaskKind, TaskRecord, TaskStatus};
    use rumi_core::protocol::{Todo, TodoStatus};
    use std::path::PathBuf;

    fn scratch(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("rumi-plan-steps-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    /// 任务的 `ClientMsg::Plan` 一进来，卡上就该有步骤：这条映射以前只有对话转卡那条线在走，
    /// 任务 lane 自己发的计划没人接，卡就一直是 `simple` + `steps=[]`。
    #[test]
    fn plan_update_fills_card_steps() {
        let dir = scratch("fills");
        let rec = TaskRecord {
            id: "1a25plan-1".into(),
            title: "追问后的卡".into(),
            goal: "把这件事做完".into(),
            status: TaskStatus::Running,
            ..Default::default()
        };
        save(&dir, &rec).expect("写卡");
        super::link(&dir, "1a25plan-1", &rec.id);
        let items = vec![
            Todo {
                id: "s1".into(),
                title: "第一步".into(),
                status: TodoStatus::InProgress,
                ..Default::default()
            },
            Todo {
                id: "s2".into(),
                title: "第二步".into(),
                status: TodoStatus::Pending,
                ..Default::default()
            },
        ];
        let after =
            on_plan_update(&dir, "1a25plan-1", "smc", Some(&items), None).expect("计划该写进卡");
        assert_eq!(after.steps.len(), 2);
        assert_eq!(after.steps[0].n, 1);
        assert_eq!(after.steps[0].status, super::StepStatus::Running);
        assert_eq!(after.cursor, 1);
        assert_eq!(after.kind, TaskKind::Planned);
        let _ = std::fs::remove_dir_all(&dir);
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
fn save_rejects_cards_contradicting_a_delivered_job_phase() {
    let dir = std::env::temp_dir().join(format!("rumi-save-phase-{}", rumi_core::protocol::nid()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("log")).unwrap();
    let mut record = TaskRecord {
        id: "card-x".into(),
        jobs: vec!["job-x".into()],
        ..Default::default()
    };
    // 末行已交付，卡却声称未执行/仍在计划：矛盾，拒绝落盘。
    std::fs::write(dir.join("log/jobs"), "1\tjob-x\ta\tb\tdone\n").unwrap();
    for status in [TaskStatus::NotExecuted, TaskStatus::Planned] {
        record.status = status;
        let error = save(&dir, &record).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("矛盾"));
    }
    // 写序是先落卡后补行：终态卡配活跃末行、未执行卡配活跃末行都是合法过渡。
    record.status = TaskStatus::Done;
    save(&dir, &record).unwrap();
    std::fs::write(dir.join("log/jobs"), "1\tjob-x\ta\tb\tinflight\n").unwrap();
    record.status = TaskStatus::NotExecuted;
    save(&dir, &record).unwrap();
    // 没有 job 行时不做矛盾判断。
    std::fs::remove_file(dir.join("log/jobs")).unwrap();
    save(&dir, &record).unwrap();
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

/// 状态收敛迁移：旧账本 `"blocked"` 经 serde alias 读成 `Paused`，原文字段不丢；
/// 新写入只落收敛后的 `paused`；旧状态名仍可作筛选别名；规范状态收敛为 8 个。
#[test]
fn legacy_blocked_status_migrates_to_paused_and_stays_readable() {
    let legacy = serde_json::json!({
        "id": "legacy-blocked",
        "status": "blocked",
        "title": "旧阻塞卡",
        "result": "等待外部条件"
    });
    let card: TaskRecord = serde_json::from_value(legacy).unwrap();
    assert_eq!(card.status, TaskStatus::Paused);
    assert_eq!(card.title, "旧阻塞卡");
    assert_eq!(card.result, "等待外部条件");
    assert_eq!(serde_json::to_value(&card).unwrap()["status"], "paused");
    assert_eq!(TaskStatus::from_name("blocked"), Some(TaskStatus::Paused));
    assert_eq!(TaskStatus::from_name("paused"), Some(TaskStatus::Paused));
    assert_eq!(TaskStatus::all().len(), 8);
    assert!(TaskStatus::all().iter().all(|status| status.as_str() != "blocked"));
}

/// 完成定论：对「目标是否达成」给出完成／未完成＋原因，未完成时附终止条件。
/// 完成判据满足→完成且终态；编排升级／未执行→未完成但自动流程已终止；
/// 依赖终态失败→未完成并给出解除依赖的终止条件。
#[test]
fn completion_verdict_gives_definite_conclusion_and_termination() {
    use rumi_core::protocol::AcceptanceResult;

    let done = TaskRecord {
        id: "done".into(),
        status: TaskStatus::Done,
        acceptance: vec!["check".into()],
        acceptance_result: vec![AcceptanceResult {
            text: "check".into(),
            result: "pass".into(),
            evidence: "回读一致".into(),
            step: 0,
        }],
        ..Default::default()
    };
    let verdict = done.completion_verdict();
    assert!(verdict.complete && verdict.terminal);
    assert!(verdict.termination.is_none());

    let escalated = TaskRecord {
        id: "escalated".into(),
        status: TaskStatus::Paused,
        needs_orchestrator: true,
        acceptance: vec!["check".into()],
        ..Default::default()
    };
    let verdict = escalated.completion_verdict();
    assert!(!verdict.complete && verdict.terminal);
    assert!(verdict.termination.unwrap().contains("熔断"));

    let skipped = TaskRecord {
        id: "skipped".into(),
        status: TaskStatus::NotExecuted,
        ..Default::default()
    };
    let verdict = skipped.completion_verdict();
    assert!(!verdict.complete && verdict.terminal);

    let mut dep = TaskRecord {
        id: "dep".into(),
        status: TaskStatus::Paused,
        dispatch_id: "d1".into(),
        acceptance: vec!["check".into()],
        ..Default::default()
    };
    dep.dependency_blocked = true;
    let verdict = dep.completion_verdict();
    assert!(!verdict.complete);
    assert!(verdict.termination.unwrap().contains("依赖"));
    assert_eq!(dep.display_status(), "blocked");
}
