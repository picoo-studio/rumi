//! Job TODO snapshot persistence, separate from query/history aggregation.

use std::path::Path;

pub(crate) fn save_plan(
    data: &Path,
    job_id: &str,
    items: &[rumi_core::protocol::Todo],
) -> std::io::Result<()> {
    let dir = data.join("log/plan");
    std::fs::create_dir_all(&dir)?;
    let bytes = serde_json::to_vec(items).map_err(std::io::Error::other)?;
    let tmp = dir.join(format!("{job_id}.tmp"));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(tmp, dir.join(format!("{job_id}.json")))?;
    super::cache::planned(data, job_id, items);
    Ok(())
}

pub(crate) fn load_plan(data: &Path, job_id: &str) -> Vec<rumi_core::protocol::Todo> {
    if let Some(items) = super::cache::with(data, |state| {
        state.plans.get(job_id).cloned().unwrap_or_default()
    }) {
        return items;
    }
    load_plan_disk(data, job_id)
}

pub(super) fn load_plan_disk(data: &Path, job_id: &str) -> Vec<rumi_core::protocol::Todo> {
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
