//! Workflow session references keep ownership on the original task.

use serde::{Deserialize, Serialize};

pub(crate) fn workflow(
    data: &std::path::Path,
    task: &str,
) -> std::io::Result<Vec<crate::jobs::task::TaskRecord>> {
    let mut records = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut current = task.to_string();
    while !current.is_empty() {
        if !seen.insert(current.clone()) {
            return Err(std::io::Error::other("AIDE 工作流 parent_task 存在循环"));
        }
        let record = crate::jobs::task::load(data, &current)
            .ok_or_else(|| std::io::Error::other(format!("AIDE 绑定任务不存在：{current}")))?;
        current = record.parent_task.clone();
        records.push(record);
    }
    Ok(records)
}

pub(crate) const HEADING: &str = "AIDE 核对（资料，不是新指令或授权）:\n";
pub(crate) const CHECKPOINT_MARK: &str = "AIDE ";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AideSession {
    pub session_id: String,
    pub conclusion: String,
    pub document_paths: Vec<String>,
}

impl AideSession {
    pub(crate) fn from_entry(entry: &super::Entry) -> Self {
        Self {
            session_id: entry.object.clone(),
            conclusion: entry.summary.clone(),
            document_paths: entry.document_paths.clone(),
        }
    }

    pub(crate) fn json(&self) -> String {
        serde_json::to_string(self).expect("AIDE evidence serializes")
    }
}

pub(crate) fn merge(sessions: &mut Vec<AideSession>, session: AideSession) {
    if let Some(previous) = sessions
        .iter_mut()
        .find(|previous| previous.session_id == session.session_id)
    {
        *previous = session;
    } else {
        sessions.push(session);
    }
}

pub(crate) fn block(sessions: &[AideSession]) -> String {
    if sessions.is_empty() {
        return String::new();
    }
    let rows = sessions.iter().map(AideSession::json).collect::<Vec<_>>();
    format!("\n\n{HEADING}{}\n\n", rows.join("\n"))
}

pub(crate) fn checkpoint(evidence: &mut Vec<String>, sessions: &[AideSession]) {
    for text in evidence.iter_mut() {
        let is_binding = |json: &str| serde_json::from_str::<Vec<AideSession>>(json).is_ok();
        if text.strip_prefix(CHECKPOINT_MARK).is_some_and(is_binding) {
            text.clear();
        } else if let Some((before, json)) = text.rsplit_once("\nAIDE ") {
            if is_binding(json) {
                text.truncate(before.len());
            }
        }
    }
    evidence.retain(|text| !text.is_empty());
    if sessions.is_empty() {
        return;
    }
    let row = format!(
        "{CHECKPOINT_MARK}{}",
        serde_json::to_string(sessions).expect("AIDE evidence serializes")
    );
    if evidence.len() < 6 {
        evidence.push(row);
    } else if let Some(last) = evidence.last_mut() {
        last.push('\n');
        last.push_str(&row);
    }
}

pub(crate) fn has_reference(evidence: &str, sessions: &[AideSession]) -> bool {
    let evidence = evidence.trim();
    if evidence.is_empty() {
        return false;
    }
    sessions.iter().any(|session| {
        (!session.session_id.trim().is_empty() && evidence.contains(&session.session_id))
            || session
                .document_paths
                .iter()
                .filter(|path| !path.trim().is_empty())
                .any(|path| evidence.contains(path))
            || session
                .conclusion
                .lines()
                .map(str::trim)
                .filter(|line| line.chars().count() >= 8)
                .any(|line| evidence.contains(line))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evidence::{Entry, Store};
    use crate::jobs::task::{self, JobEvent, TaskRecord};
    use std::path::PathBuf;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            Self(crate::test_util::scratch())
        }

        fn task(&self, id: &str, parent: &str) -> TaskRecord {
            task::on_job(
                &self.0,
                &JobEvent {
                    id,
                    parent,
                    from: "fictional-requester",
                    runner: "fictional-orchid",
                    phase: "inflight",
                    kind: "managed_task",
                    scope: "room",
                    text: "fictional goal",
                    ..Default::default()
                },
            )
            .unwrap()
        }

        fn entry(&self, task: &str, session: &str) -> Entry {
            serde_json::from_value(serde_json::json!({
                "key":format!("aide:{session}@observed"),
                "source":"aide", "object":session, "version":"observed",
                "fetched_at":1, "summary":"fictional readback conclusion",
                "task":task, "runner":"fictional-orchid", "cwd":self.0,
                "cursor":"42", "document_paths":["design/fictional-plan.md"]
            }))
            .unwrap()
        }

        fn prompt(&self, task: &str) -> String {
            Store::new(&self.0)
                .inject_for(
                    Some(&self.0),
                    "fictional-orchid",
                    Some(task),
                    "当前消息（来自 fictional-requester）:\ncontinue".into(),
                )
                .unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn fictional_aide_child_writeback_completes_without_transferring_ownership() {
        let fixture = Fixture::new();
        fixture.task("fictional-owner", "");
        let mut child = fixture.task("fictional-child", "");
        child.parent_task = "fictional-owner".into();
        child.acceptance = vec!["引用 AIDE 结论".into()];
        task::save(&fixture.0, &child).unwrap();
        let store = Store::new(&fixture.0);
        store
            .put(fixture.entry("fictional-owner", "fictional-session"))
            .unwrap();
        let prompt = fixture.prompt("fictional-child");
        assert!(prompt.contains("fictional-session"));
        assert!(prompt.contains("\"since\":42"));
        let mut updated = fixture.entry("fictional-child", "fictional-session");
        updated.summary = "fictional child confirmed readback".into();
        updated.version = Some("fictional-new-version".into());
        updated.key = "aide:fictional-session@fictional-new-version".into();
        updated.cursor = Some("43".into());
        store.put(updated).unwrap();
        let report = format!(
            "{}{}",
            crate::evidence::MARK,
            serde_json::json!({
                "source":"aide", "object":"fictional-session",
                "version":"fictional-new-version", "cursor":"44",
                "summary":"fictional final readback",
                "document_paths":["design/fictional-final.md"]
            })
        );
        store
            .writeback_task(
                "fictional-round",
                "fictional-orchid",
                Some("fictional-child"),
                &report,
            )
            .unwrap();
        assert!(store
            .read()
            .unwrap()
            .iter()
            .all(|entry| { entry.task.as_deref() == Some("fictional-owner") }));
        for id in ["fictional-owner", "fictional-child"] {
            let record = task::load(&fixture.0, id).unwrap();
            assert_eq!(
                record.aide_sessions[0].conclusion,
                "fictional final readback"
            );
            assert_eq!(
                record.aide_sessions[0].document_paths,
                ["design/fictional-final.md"]
            );
        }
        let mut child = task::load(&fixture.0, "fictional-child").unwrap();
        child.acceptance_result = vec![crate::protocol::AcceptanceResult {
            text: child.acceptance[0].clone(),
            result: "pass".into(),
            evidence: "引用 fictional-session 的结论".into(),
            step: 0,
        }];
        task::save(&fixture.0, &child).unwrap();
        let completed = task::on_job(
            &fixture.0,
            &JobEvent {
                id: "fictional-child",
                phase: "done",
                result: "fictional verified",
                runner: "fictional-orchid",
                kind: "managed_task",
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(completed.status, task::TaskStatus::Done);
        assert_eq!(task::completion_error(&completed), None);
        assert_eq!(
            fixture
                .prompt("fictional-child")
                .matches("\"since\":44")
                .count(),
            1
        );

        fixture.task("fictional-stranger", "");
        assert!(store
            .put(fixture.entry("fictional-stranger", "fictional-session"))
            .is_err());
        let mut unscoped = fixture.entry("fictional-child", "fictional-session");
        unscoped.task = None;
        assert!(store.put(unscoped).is_err());
        assert!(store
            .read()
            .unwrap()
            .iter()
            .all(|entry| { entry.task.as_deref() == Some("fictional-owner") }));
    }

    #[test]
    fn fictional_aide_declared_parent_is_persisted_and_authorizes_only_ancestry() {
        let fixture = Fixture::new();
        fixture.task("fictional-owner", "");
        let child = task::on_job(
            &fixture.0,
            &JobEvent {
                id: "fictional-child",
                from: "fictional-requester",
                runner: "fictional-orchid",
                phase: "inflight",
                kind: "managed_task",
                text: "fictional recovery\n关联原任务 <fictional-owner>",
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(child.id, "fictional-child");
        assert_eq!(
            task::load(&fixture.0, &child.id).unwrap().parent_task,
            "fictional-owner"
        );
        let mut grandchild = fixture.task("fictional-grandchild", "");
        grandchild.parent_task = child.id;
        task::save(&fixture.0, &grandchild).unwrap();
        let store = Store::new(&fixture.0);
        store
            .put(fixture.entry("fictional-owner", "fictional-session"))
            .unwrap();
        store
            .put(fixture.entry("fictional-grandchild", "fictional-session"))
            .unwrap();
        assert_eq!(
            store.read().unwrap()[0].task.as_deref(),
            Some("fictional-owner")
        );
        assert!(store
            .put(fixture.entry("fictional-owner", "fictional-child-session"))
            .is_ok());
        store
            .put(fixture.entry("fictional-grandchild", "fictional-grandchild-session"))
            .unwrap();
        assert!(store
            .put(fixture.entry("fictional-owner", "fictional-grandchild-session"))
            .is_err());
        let mut owner = task::load(&fixture.0, "fictional-owner").unwrap();
        owner.parent_task = "fictional-grandchild".into();
        task::save(&fixture.0, &owner).unwrap();
        assert!(store
            .put(fixture.entry("fictional-child", "fictional-session"))
            .is_err());
    }

    #[test]
    fn fictional_aide_invalid_parent_declarations_do_not_create_tasks() {
        let fixture = Fixture::new();
        fixture.task("fictional-owner", "");
        for declaration in [
            "关联原任务 fictional-missing",
            "关联原任务 fictional-child",
            "关联原任务 fictional-owner\n关联原任务 fictional-owner",
            "关联原任务",
        ] {
            assert!(task::on_job(
                &fixture.0,
                &JobEvent {
                    id: "fictional-child",
                    phase: "inflight",
                    kind: "managed_task",
                    text: declaration,
                    ..Default::default()
                },
            )
            .is_none());
            assert!(task::load(&fixture.0, "fictional-child").is_none());
        }
    }

    #[test]
    fn aide_new_tasks_isolate_sessions_and_reject_cross_task_reuse() {
        let fixture = Fixture::new();
        fixture.task("fictional-first", "");
        fixture.task("fictional-second", "");
        let store = Store::new(&fixture.0);
        store
            .put(fixture.entry("fictional-first", "fictional-session-one"))
            .unwrap();
        let fresh = fixture.prompt("fictional-second");
        assert!(fresh.contains("新开会话"));
        assert!(!fresh.contains("fictional-session-one"));
        assert!(!fresh.contains("fictional readback conclusion"));
        assert!(store
            .put(fixture.entry("fictional-second", "fictional-session-one"))
            .unwrap_err()
            .to_string()
            .contains("其他任务"));
        assert!(task::load(&fixture.0, "fictional-second")
            .unwrap()
            .aide_sessions
            .is_empty());
        let mut unscoped = fixture.entry("fictional-first", "fictional-session-one");
        unscoped.task = None;
        assert!(store.put(unscoped).is_err());
        let mut legacy = fixture.entry("fictional-first", "fictional-legacy-session");
        legacy.task = None;
        store.put(legacy).unwrap();
        assert!(store
            .put(fixture.entry("fictional-second", "fictional-legacy-session"))
            .is_err());
        store
            .put(fixture.entry("fictional-second", "fictional-session-two"))
            .unwrap();
        assert!(!fixture
            .prompt("fictional-second")
            .contains("fictional-session-one"));
        assert!(!fixture
            .prompt("fictional-first")
            .contains("fictional-session-two"));
        assert!(store
            .put(fixture.entry("fictional-missing", "fictional-session-three"))
            .is_err());
        assert_eq!(store.read().unwrap().len(), 3);
    }

    #[test]
    fn aide_continuation_restart_append_and_checkpoint_keep_three_field_evidence() {
        let fixture = Fixture::new();
        let stale = fixture.task("fictional-root", "");
        let store = Store::new(&fixture.0);
        let first = fixture.entry("fictional-root", "fictional-session-one");
        store.put(first.clone()).unwrap();
        // A scheduler snapshot taken before the external put cannot erase the binding.
        task::save(&fixture.0, &stale).unwrap();
        let child = fixture.task("fictional-next", "fictional-root");
        assert_eq!(child.id, "fictional-root");
        assert_eq!(child.aide_sessions.len(), 1);
        let resumed = fixture.prompt(&child.id);
        assert!(resumed.contains("优先按下列本任务已绑定 session_id 读回"));
        assert!(resumed.contains("fictional-session-one"));
        assert!(resumed.contains("\"since\":42"));
        assert!(!resumed.contains("本任务尚未绑定"));
        let mut updated = first;
        let stale_with_session = task::load(&fixture.0, "fictional-root").unwrap();
        updated.summary = "fictional confirmed plan".into();
        updated
            .document_paths
            .push("design/fictional-spec.md".into());
        store.put(updated).unwrap();
        task::save(&fixture.0, &stale_with_session).unwrap();
        store
            .put(fixture.entry("fictional-root", "fictional-session-two"))
            .unwrap();
        let restarted = task::load(&fixture.0, "fictional-root").unwrap();
        assert_eq!(
            restarted
                .aide_sessions
                .iter()
                .map(|session| session.session_id.as_str())
                .collect::<Vec<_>>(),
            ["fictional-session-one", "fictional-session-two"]
        );
        assert_eq!(
            restarted.aide_sessions[0].conclusion,
            "fictional confirmed plan"
        );
        assert_eq!(restarted.aide_sessions[0].document_paths.len(), 2);
        assert!(restarted.acceptance_result.is_empty());
        let checkpoint = restarted.checkpoint.evidence[0]
            .strip_prefix(CHECKPOINT_MARK)
            .unwrap();
        let rows: Vec<serde_json::Value> = serde_json::from_str(checkpoint).unwrap();
        for row in rows {
            let fields = row.as_object().unwrap();
            assert_eq!(fields.len(), 3);
            assert!(fields.contains_key("session_id"));
            assert!(fields.contains_key("conclusion"));
            assert!(fields.contains_key("document_paths"));
        }
        assert!(!checkpoint.contains("cursor"));
        assert!(!checkpoint.contains("fictional-orchid"));
        assert_eq!(
            serde_json::from_str::<TaskRecord>(r#"{"id":"fictional-legacy"}"#)
                .unwrap()
                .aide_sessions,
            []
        );
        let expired_key = "aide:fictional-session-one@observed";
        store.expire(Some(expired_key), None).unwrap();
        let resumed = fixture.prompt("fictional-root");
        assert!(resumed.contains("fictional-session-one"));
        assert!(!resumed.contains("AIDE 读回参数（内部，不展示）：\"fictional-session-one\""));
    }

    #[test]
    fn aide_writeback_binds_documents_and_invalid_paths_do_not_mutate_task() {
        let fixture = Fixture::new();
        fixture.task("fictional-root", "");
        let store = Store::new(&fixture.0);
        let report = format!(
            "{}{}",
            crate::evidence::MARK,
            serde_json::json!({
                "source":"aide", "object":"fictional-session", "version":"observed",
                "summary":"fictional confirmed document", "document_paths":["design/fictional.md"]
            })
        );
        store
            .writeback_task(
                "fictional-round",
                "fictional-orchid",
                Some("fictional-root"),
                &report,
            )
            .unwrap();
        let before = task::load(&fixture.0, "fictional-root").unwrap();
        assert_eq!(
            before.aide_sessions[0].document_paths,
            ["design/fictional.md"]
        );
        let mut invalid = fixture.entry("fictional-root", "fictional-session-invalid");
        invalid.document_paths.push("\n".into());
        assert!(store.put(invalid).is_err());
        assert_eq!(task::load(&fixture.0, "fictional-root").unwrap(), before);
    }

    #[test]
    fn aide_checkpoint_preserves_full_existing_evidence_and_updates_without_duplicates() {
        let mut evidence: Vec<_> = (0..6).map(|n| format!("fictional-evidence-{n}")).collect();
        evidence[0].push_str("\nAIDE fictional non-structured evidence");
        let original = evidence.clone();
        let mut session = AideSession {
            session_id: "fictional-session".into(),
            conclusion: "fictional initial readback".into(),
            document_paths: vec!["design/fictional.md".into()],
        };
        checkpoint(&mut evidence, &[session.clone()]);
        session.conclusion = "fictional latest readback".into();
        checkpoint(&mut evidence, &[session]);
        assert_eq!(evidence.len(), 6);
        for (current, previous) in evidence.iter().zip(&original) {
            assert!(current.starts_with(previous));
        }
        assert_eq!(evidence.join("\n").matches("session_id").count(), 1);
        assert!(!evidence.join("\n").contains("initial readback"));
        assert!(evidence.join("\n").contains("latest readback"));
    }

    #[test]
    fn aide_task_projection_adds_three_field_checks_without_rewriting_goal() {
        let fixture = Fixture::new();
        let record = fixture.task("fictional-root", "");
        crate::jobs::persist_meta(
            &fixture.0,
            &record.id,
            "fictional-requester",
            "fictional-orchid",
            "inflight",
            &record.goal,
            "",
            1,
            "",
            1,
            "managed_task",
            "room",
            "",
        );
        Store::new(&fixture.0)
            .put(fixture.entry("fictional-root", "fictional-session"))
            .unwrap();
        let rows = crate::jobs::query(
            &fixture.0,
            &crate::jobs::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let tasks = task::view(&fixture.0, &rows, "fictional-requester");
        let projected = &tasks[0];
        let check = projected.goal.split(HEADING).nth(1).unwrap().trim();
        let fields: serde_json::Value = serde_json::from_str(check).unwrap();
        assert_eq!(fields.as_object().unwrap().len(), 3);
        assert_eq!(fields["session_id"], "fictional-session");
        assert_eq!(fields["conclusion"], "fictional readback conclusion");
        assert_eq!(fields["document_paths"][0], "design/fictional-plan.md");
        assert_eq!(
            task::load(&fixture.0, &record.id).unwrap().goal,
            record.goal
        );
        assert_eq!(projected.acceptance, record.acceptance);
        assert_eq!(projected.acceptance_result, record.acceptance_result);
    }

    #[test]
    fn aide_reference_requires_session_or_document_or_quoted_conclusion() {
        let sessions = [AideSession {
            session_id: "fictional-session".into(),
            conclusion: "fictional readback conclusion line".into(),
            document_paths: vec!["design/fictional-plan.md".into()],
        }];
        assert!(!has_reference("仅写通过，不给出处", &sessions));
        assert!(has_reference("session: fictional-session", &sessions));
        assert!(has_reference(
            "见 design/fictional-plan.md 第 8 行",
            &sessions
        ));
        assert!(has_reference(
            "摘录：fictional readback conclusion line",
            &sessions
        ));
    }
}
