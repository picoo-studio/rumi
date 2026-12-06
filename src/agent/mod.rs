//! Local worker, model and tool implementations; wiring only.

pub(crate) mod archive;
pub(crate) mod backends;
pub(crate) mod cron_wizard;
pub(crate) mod followup;
pub(crate) mod job_loop;
pub(crate) mod llm;
pub(crate) mod local_model;
pub(crate) mod mid_compact;
pub(crate) mod model_catalog;
pub(crate) mod plan_notice;
pub(crate) mod rig_hook;
pub(crate) mod rig_loop;
pub(crate) mod rig_memory;
pub(crate) mod rig_rmcp;
pub(crate) mod rule_notes;
pub(crate) mod shell_timeout;
pub(crate) mod task_thread;
pub(crate) mod tools;

/// Link every duty document from the authoritative repo into `dir/agents`.
///
/// `agents/rumi.md` references its companion docs by relative name (for example
/// `[tool-graph.md](tool-graph.md)`), so linking only the entry file leaves those
/// references dangling at runtime: the duty text tells the model to follow a file
/// that does not exist next to it. Every `*.md` in the repo `agents/` dir is
/// linked; existing targets are never overwritten, so a local customised duty
/// survives.
pub(crate) fn init_agent(dir: &std::path::Path) -> std::io::Result<()> {
    let source_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("agents");
    let source_dir = std::fs::canonicalize(&source_dir).map_err(|e| {
        std::io::Error::new(
            e.kind(),
            format!("无法找到 rumi agent 权威源 {}: {e}", source_dir.display()),
        )
    })?;
    std::fs::create_dir_all(dir.join("agents"))?;
    for entry in std::fs::read_dir(&source_dir)? {
        let path = entry?.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("md") {
            continue;
        }
        let Some(file) = path.file_name() else {
            continue;
        };
        let target = dir.join("agents").join(file);
        match std::fs::symlink_metadata(&target) {
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        #[cfg(unix)]
        let result = std::os::unix::fs::symlink(&path, &target);
        #[cfg(windows)]
        let result = std::os::windows::fs::symlink_file(&path, &target);
        match result {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            result => result?,
        }
    }
    Ok(())
}

