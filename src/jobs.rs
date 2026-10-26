//! Job 查询 API 占位。
//!
//! `feat/job-archive` 再从 hist / `log/` 建索引，并加 `rumi jobs` / `rumi log`。
//! 这里不读盘、不改现有 chat log、不加 CLI 子命令。尚无调用方。
#![allow(dead_code)]

use std::path::Path;

/// 按 id 或最近若干条查 Job。字段留给归档索引，当前忽略。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobQuery {
    pub id: Option<String>,
    pub limit: usize,
}

/// 一条可回溯的派发记录。脚手架不填充。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobRecord {
    pub id: String,
    pub status: String,
    pub text: String,
}

/// 读 hist / 未来索引。占位实现恒为空，不打开 `data`。
pub fn query(_data: &Path, _q: &JobQuery) -> Vec<JobRecord> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_returns_empty_without_reading_disk() {
        let q = JobQuery {
            id: Some("job-1".into()),
            limit: 10,
        };
        assert!(query(Path::new("/no/such/rumi-data"), &q).is_empty());
        assert_eq!(q.limit, 10);
        assert_eq!(q.id.as_deref(), Some("job-1"));
    }

    #[test]
    fn record_keeps_id_status_and_text() {
        let row = JobRecord {
            id: "job-1".into(),
            status: "done".into(),
            text: "修一下登录".into(),
        };
        assert_eq!(row.id, "job-1");
        assert_eq!(row.status, "done");
        assert_eq!(row.text, "修一下登录");
    }
}
