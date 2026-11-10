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
}
