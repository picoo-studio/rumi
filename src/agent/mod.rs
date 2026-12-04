//! Local worker, model and tool implementations; wiring only.

pub(crate) mod archive;
pub(crate) mod backends;
pub(crate) mod cron_wizard;
pub(crate) mod followup;
#[cfg(test)]
mod followup_e2e;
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

#[cfg(test)]
pub(crate) const DEFAULT_AGENT: &str = include_str!("../../agents/rumi.md");
#[cfg(test)]
pub(crate) const DEFAULT_TOOL_GRAPH: &str = include_str!("../../agents/tool-graph.md");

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
        let graph = data.join("agents/tool-graph.md");
        assert!(std::fs::symlink_metadata(&graph).unwrap().is_symlink());
        assert_eq!(std::fs::read_to_string(&graph).unwrap(), DEFAULT_TOOL_GRAPH);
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

    /// `agents/rumi.md` points at `tool-graph.md` by relative name. Linking only
    /// the entry file left that reference dangling at runtime, so restoring the
    /// entry alone is not enough: companions must come back and local overrides
    /// must survive.
    /// 工具职责图按域拆开：主表只留路由，长细则落 `tool-graph-*.md`，按需读。
    ///
    /// 主表被引用的分域文件必须真实存在，否则模型照着主表去找会扑空；
    /// 主表自己也要守住体量——它随每轮一起进上下文的那部分，涨回去就等于没拆。
    #[test]
    fn tool_graph_routes_to_existing_domain_files() {
        assert!(
            DEFAULT_TOOL_GRAPH.len() <= 8 * 1024,
            "主表 {}B 超过 8KB，长细则该下沉到分域文件",
            DEFAULT_TOOL_GRAPH.len()
        );
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("agents");
        let mut seen = 0;
        for name in DEFAULT_TOOL_GRAPH
            .split(|ch: char| !(ch.is_alphanumeric() || ch == '-' || ch == '_' || ch == '.'))
            .filter(|token| token.starts_with("tool-graph-") && token.ends_with(".md"))
        {
            seen += 1;
            assert!(dir.join(name).exists(), "主表指向不存在的分域文件 {name}");
        }
        assert!(seen >= 4, "只找到 {seen} 个分域文件，拆分丢了引用");
    }

    #[test]
    fn init_links_companion_docs_and_preserves_local_override() {
        let data = crate::test_util::scratch();
        std::fs::create_dir_all(data.join("agents")).unwrap();
        let graph = data.join("agents/tool-graph.md");
        std::fs::write(&graph, "custom graph").unwrap();
        init_agent(&data).unwrap();
        assert_eq!(std::fs::read_to_string(&graph).unwrap(), "custom graph");
        std::fs::remove_file(&graph).unwrap();
        init_agent(&data).unwrap();
        assert!(std::fs::symlink_metadata(&graph).unwrap().is_symlink());
        assert_eq!(std::fs::read_to_string(&graph).unwrap(), DEFAULT_TOOL_GRAPH);
        assert!(std::fs::read_to_string(&graph)
            .unwrap()
            .contains("# 工具职责图"));
        std::fs::remove_dir_all(data).unwrap();
    }
}
