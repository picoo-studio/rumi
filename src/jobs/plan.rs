//! Job TODO snapshot persistence, separate from query/history aggregation.

use std::path::Path;

pub(crate) fn save_plan(
    data: &Path,
    job_id: &str,
    items: &[crate::protocol::Todo],
) -> std::io::Result<()> {
    let dir = data.join("log/plan");
    std::fs::create_dir_all(&dir)?;
    let bytes = serde_json::to_vec(items).map_err(std::io::Error::other)?;
    let tmp = dir.join(format!("{job_id}.tmp"));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(tmp, dir.join(format!("{job_id}.json")))
}

pub(crate) fn load_plan(data: &Path, job_id: &str) -> Vec<crate::protocol::Todo> {
    let path = data.join("log/plan").join(format!("{job_id}.json"));
    let result = match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(std::io::Error::other),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => Err(error),
    };
    match result {
        Ok(items) => items,
        Err(error) => {
            crate::log_err(data, &format!("任务计划读取失败 {job_id}: {error}"));
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Todo, TodoStatus};

    #[test]
    fn plan_snapshot_round_trips_and_corruption_keeps_legacy_error_logging() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("job-plan-boundary-{}", crate::protocol::nid()));
        let items = vec![Todo {
            id: "one".into(),
            title: "mock".into(),
            status: TodoStatus::Pending,
            ..Default::default()
        }];
        save_plan(&dir, "job", &items).unwrap();
        assert_eq!(load_plan(&dir, "job"), items);
        std::fs::write(dir.join("log/plan/job.json"), b"broken").unwrap();
        assert!(load_plan(&dir, "job").is_empty());
        assert!(std::fs::read_to_string(dir.join("error.log"))
            .unwrap()
            .contains("job"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
