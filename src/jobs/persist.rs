//! Job snapshot persistence adapter; keeps archive failure behavior unchanged.

use crate::agent::archive;
use std::path::Path;

fn stored_text(text: &str) -> String {
    let mut chars = text
        .chars()
        .filter(|ch| *ch == '\n' || *ch == '\t' || !ch.is_control());
    let mut stored: String = chars.by_ref().take(archive::JOB_TEXT_CHARS).collect();
    if chars.next().is_some() {
        stored.push('…');
    }
    stored
}

/// hub 写入一条快照。盘失败就当没写，不影响派发。
#[cfg(test)]
pub fn persist(
    data: &Path,
    id: &str,
    from: &str,
    runner: &str,
    phase: &str,
    task: &str,
    result: &str,
    ts: u64,
) {
    persist_meta(
        data, id, from, runner, phase, task, result, ts, "", 0, "", "", "",
    );
}

/// 多记上游、迭代、类型和频道。新增元数据为空时保留旧行格式。
pub fn persist_meta(
    data: &Path,
    id: &str,
    from: &str,
    runner: &str,
    phase: &str,
    task: &str,
    result: &str,
    ts: u64,
    parent: &str,
    iter: u32,
    kind: &str,
    scope: &str,
    submission_id: &str,
) {
    let write = || {
        archive::append_job_submission(
            data,
            ts,
            id,
            from,
            runner,
            phase,
            task,
            result,
            parent,
            iter,
            kind,
            scope,
            submission_id,
        )
    };
    super::cache::persisted(
        data,
        super::Ev {
            submission_id: submission_id.into(),
            ts,
            rank: 1,
            id: id.into(),
            from: from.into(),
            runner: runner.into(),
            phase: phase.into(),
            task: stored_text(task),
            result: stored_text(result),
            parent: parent.into(),
            iter,
            kind: kind.into(),
            scope: scope.into(),
        },
        write,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_adapter_preserves_metadata_and_does_not_touch_chat() {
        let data = crate::test_util::scratch();
        persist_meta(
            &data,
            "job",
            "alice",
            "worker",
            "queued",
            "mock task",
            "",
            1,
            "parent",
            2,
            "task",
            "room",
            "",
        );
        let rows = archive::read_job_lines(&data);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].parent, "parent");
        assert_eq!(rows[0].iter, 2);
        assert!(!data.join("log/chat").exists());
        assert!(!data.join("hist.json").exists());
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn progress_snapshots_skip_only_identical_previous_rows() {
        let data = crate::test_util::scratch();
        let put = |id, runner, phase, result, ts| {
            persist(&data, id, "alice", runner, phase, "task", result, ts);
        };
        put("job", "worker", "inflight", "", 1);
        put("other", "worker", "inflight", "", 1);
        for _ in 0..10 {
            put("job", "worker", "inflight", "", 1);
        }
        assert_eq!(archive::read_job_lines(&data).len(), 2);
        put("job", "worker-2", "inflight", "", 1);
        put("job", "worker-2", "inflight", "progress", 1);
        // A newer timestamp changes updated_ms and must not be discarded.
        put("job", "worker-2", "inflight", "progress", 2);
        put("job", "worker-2", "queued", "", 2);
        put("job", "worker-2", "inflight", "progress", 2);
        put("job", "worker-2", "done", "answer", 3);
        put("job", "worker-2", "done", "answer", 3);
        let rows = archive::read_job_lines(&data);
        assert_eq!(rows.len(), 9);
        assert_eq!(rows[8].phase, "done");
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn progress_snapshots_preserve_legacy_projection_and_history() {
        let old = crate::test_util::scratch();
        let data = crate::test_util::scratch();
        let first = "1\tjob\talice\tworker\tqueued\ttask\t\tparent\t2\ttask\troom\tsubmit\n";
        let progress = "2\tjob\talice\tworker\tinflight\ttask\t\tparent\t2\ttask\troom\tsubmit\n";
        for dir in [&old, &data] {
            std::fs::create_dir_all(dir.join("log")).unwrap();
            std::fs::write(dir.join("log/jobs"), format!("{first}{progress}{progress}")).unwrap();
        }
        let original = std::fs::read(data.join("log/jobs")).unwrap();
        crate::jobs::enable_cache(&data);
        let put = |phase, result, ts| {
            persist_meta(
                &data, "job", "alice", "worker", phase, "task", result, ts, "parent", 2, "task",
                "room", "submit",
            );
        };
        put("inflight", "", 2);
        assert_eq!(std::fs::read(data.join("log/jobs")).unwrap(), original);
        put("inflight", "changed", 3);
        put("inflight", "changed", 3);
        put("done", "answer", 4);
        let mut legacy = std::fs::OpenOptions::new()
            .append(true)
            .open(old.join("log/jobs"))
            .unwrap();
        use std::io::Write;
        for (phase, result, ts) in [
            ("inflight", "", 2),
            ("inflight", "changed", 3),
            ("inflight", "changed", 3),
            ("done", "answer", 4),
        ] {
            writeln!(
                legacy,
                "{ts}\tjob\talice\tworker\t{phase}\ttask\t{result}\tparent\t2\ttask\troom\tsubmit"
            )
            .unwrap();
        }
        let query = crate::jobs::JobQuery {
            id: Some("job".into()),
            limit: 1,
        };
        let expected = crate::jobs::query(&old, &query);
        assert_eq!(crate::jobs::query(&data, &query), expected);
        let disk = crate::test_util::scratch();
        std::fs::create_dir_all(disk.join("log")).unwrap();
        std::fs::copy(data.join("log/jobs"), disk.join("log/jobs")).unwrap();
        assert_eq!(crate::jobs::query(&disk, &query), expected);
        let bytes = std::fs::read(data.join("log/jobs")).unwrap();
        assert!(bytes.starts_with(&original));
        assert_eq!(archive::read_job_lines(&data).len(), 5);
        for dir in [old, data, disk] {
            std::fs::remove_dir_all(dir).unwrap();
        }
    }
}
