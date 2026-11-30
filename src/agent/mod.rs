//! Local worker, model and tool implementations; wiring only.

pub(crate) mod archive;
pub(crate) mod backends;
pub(crate) mod brakes;
pub(crate) mod cron_wizard;
pub(crate) mod followup;
pub(crate) mod job_loop;
pub(crate) mod llm;
pub(crate) mod local_model;
pub(crate) mod mid_compact;
pub(crate) mod rig_hook;
pub(crate) mod rig_loop;
pub(crate) mod rig_memory;
pub(crate) mod rig_rmcp;
pub(crate) mod rule_notes;
pub(crate) mod task_thread;
pub(crate) mod tools;
pub(crate) mod turn_stats;

#[cfg(test)]
pub(crate) const DEFAULT_AGENT: &str = include_str!("../../agents/rumi.md");

pub(crate) fn init_agent(dir: &std::path::Path) -> std::io::Result<()> {
    let target = dir.join("agents").join("rumi.md");
    match std::fs::symlink_metadata(&target) {
        Ok(_) => return Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("agents")
        .join("rumi.md");
    let source = std::fs::canonicalize(&source).map_err(|e| {
        std::io::Error::new(
            e.kind(),
            format!("无法找到 rumi agent 权威源 {}: {e}", source.display()),
        )
    })?;
    std::fs::create_dir_all(dir.join("agents"))?;
    #[cfg(unix)]
    let result = std::os::unix::fs::symlink(&source, &target);
    #[cfg(windows)]
    let result = std::os::windows::fs::symlink_file(&source, &target);
    match result {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        result => result,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn init_restores_missing_entry_and_preserves_existing_entries() {
        let data = crate::test_util::scratch();
        let target = data.join("agents/rumi.md");
        init_agent(&data).unwrap();
        assert!(std::fs::symlink_metadata(&target).unwrap().is_symlink());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), DEFAULT_AGENT);
        std::fs::remove_file(&target).unwrap();
        std::fs::write(&target, "custom duty").unwrap();
        init_agent(&data).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "custom duty");
        std::fs::remove_file(&target).unwrap();
        std::os::unix::fs::symlink(data.join("missing"), &target).unwrap();
        init_agent(&data).unwrap();
        assert_eq!(std::fs::read_link(&target).unwrap(), data.join("missing"));
        std::fs::remove_dir_all(data).unwrap();
    }
}
