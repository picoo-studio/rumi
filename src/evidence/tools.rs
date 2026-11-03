//! Discover scripts without executing, moving, or following directory symlinks.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize)]
pub struct ToolsReport {
    pub directory: PathBuf,
    pub scripts: Vec<Tool>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct Tool {
    pub path: PathBuf,
    pub warnings: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    scripts: Vec<PathBuf>,
}

pub(super) fn list(root: &Path) -> io::Result<ToolsReport> {
    let tools = root.join("tools");
    let mut report = ToolsReport {
        directory: tools.clone(),
        scripts: Vec::new(),
        warnings: Vec::new(),
    };
    if !root.try_exists()? {
        report
            .warnings
            .push("evidence 目录不存在；未创建或迁移脚本".into());
        return Ok(report);
    }
    let mut paths = BTreeMap::new();
    collect(root, &tools, &mut paths)?;
    let canonical_root = fs::canonicalize(root)?;
    let linked_tools = match fs::symlink_metadata(&tools) {
        Ok(meta) => meta.is_symlink(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(e),
    };
    let manifest = tools.join("manifest.json");
    let manifest_bytes = if linked_tools {
        report
            .warnings
            .push("tools/ 本身为符号链接；未扫描其目录或清单".into());
        None
    } else {
        match fs::symlink_metadata(&manifest) {
            Ok(meta) if meta.is_symlink() => {
                return Err(super::invalid(
                    "tools/manifest.json 必须是普通文件，不能是符号链接",
                ));
            }
            Ok(_) => Some(fs::read(&manifest)?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        }
    };
    if let Some(bytes) = manifest_bytes {
        let manifest: Manifest = serde_json::from_slice(&bytes)
            .map_err(|e| super::invalid(format!("tools/manifest.json：{e}")))?;
        for path in manifest.scripts {
            if path.as_os_str().is_empty() {
                return Err(super::invalid("tools/manifest.json 脚本路径不能为空"));
            }
            paths.insert(tools.join(path), true);
        }
    }
    let canonical_tools = match fs::canonicalize(&tools) {
        Ok(path) => Some(path),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            report.warnings.push("tools/ 目录不存在".into());
            None
        }
        Err(e) => return Err(e),
    };
    for (path, in_tools) in paths {
        let mut tool = Tool {
            path: path.strip_prefix(root).unwrap_or(&path).to_path_buf(),
            warnings: Vec::new(),
        };
        if !in_tools {
            tool.warnings
                .push("脚本散落在 tools/ 外；请显式迁移并更新引用".into());
        }
        if temporary_path(&path) {
            tool.warnings.push("脚本路径引用临时目录".into());
        }
        let resolved = match fs::canonicalize(&path) {
            Ok(path) => Some(path),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                tool.warnings.push("脚本不存在或符号链接目标缺失".into());
                None
            }
            Err(e) => return Err(e),
        };
        if let Some(resolved) = resolved {
            if temporary_path(&resolved) {
                tool.warnings.push("脚本实际目标位于临时目录".into());
            }
            let contained = canonical_tools
                .as_ref()
                .is_some_and(|tools| resolved.starts_with(tools));
            if in_tools && !contained {
                tool.warnings
                    .push("引用指向 tools/ 外；请迁入 tools/".into());
            }
            if !resolved.is_file() {
                tool.warnings.push("引用不是普通脚本文件".into());
            } else if !resolved.starts_with(&canonical_root) {
                tool.warnings.push("目标在 evidence/ 外，未检查内容".into());
            } else if contained || !in_tools {
                match fs::read_to_string(&path) {
                    Ok(text) if mentions_tmp(&text) => {
                        tool.warnings
                            .push("脚本内容引用 /tmp；请改用 evidence/tools/ 解析路径".into());
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                        tool.warnings.push("非 UTF-8 脚本；未校验内容引用".into());
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        report.scripts.push(tool);
    }
    Ok(report)
}

fn collect(dir: &Path, tools: &Path, paths: &mut BTreeMap<PathBuf, bool>) -> io::Result<()> {
    for item in fs::read_dir(dir)? {
        let item = item?;
        let path = item.path();
        let kind = item.file_type()?;
        if kind.is_dir() {
            if dir != tools.parent().unwrap_or(dir) || item.file_name() != "jobs" {
                collect(&path, tools, paths)?;
            }
        } else if path != tools.join("manifest.json")
            && (path.starts_with(tools) || is_script(&path)?)
        {
            paths.insert(path.clone(), path.starts_with(tools));
        }
    }
    Ok(())
}

fn is_script(path: &Path) -> io::Result<bool> {
    if matches!(
        path.extension().and_then(|s| s.to_str()),
        Some("sh" | "bash" | "zsh" | "fish" | "py" | "js" | "mjs" | "cjs" | "rb" | "pl")
    ) {
        return Ok(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        return Ok(fs::symlink_metadata(path)?.permissions().mode() & 0o111 != 0);
    }
    #[cfg(not(unix))]
    Ok(false)
}

fn temporary_path(path: &Path) -> bool {
    path.starts_with("/tmp") || path.starts_with("/private/tmp")
}

fn mentions_tmp(text: &str) -> bool {
    text.contains("/tmp/")
        || text
            .split(|c: char| c.is_whitespace() || "'\"`=();|<>".contains(c))
            .any(|token| matches!(token, "/tmp" | "/private/tmp"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> PathBuf {
        let data = std::env::temp_dir().join(format!("rumi-tools-{}", crate::protocol::nid()));
        fs::create_dir_all(data.join("evidence/tools/nested")).unwrap();
        data
    }

    #[test]
    fn evidence_tools_lists_nested_and_warns_scattered_missing_and_tmp_references() {
        let data = fixture();
        let root = data.join("evidence");
        fs::write(
            root.join("tools/nested/collect.sh"),
            "#!/bin/sh\nprintf ok\n",
        )
        .unwrap();
        fs::write(root.join("legacy.py"), "open('/tmp/fictional-data')\n").unwrap();
        fs::write(
            root.join("tools/manifest.json"),
            r#"{"scripts":["nested/collect.sh","absent.sh","/tmp/fictional-evidence-script.sh"]}"#,
        )
        .unwrap();
        fs::create_dir(root.join("jobs")).unwrap();
        fs::write(root.join("jobs/ignored.sh"), "/tmp/not-a-tool").unwrap();
        let before = fs::read(root.join("legacy.py")).unwrap();
        let report = super::super::Store::new(&data).tools().unwrap();
        assert_eq!(report.directory, root.join("tools"));
        assert_eq!(report.scripts.len(), 4);
        let temporary = report
            .scripts
            .iter()
            .find(|t| t.path == Path::new("/tmp/fictional-evidence-script.sh"))
            .unwrap();
        assert!(temporary.warnings.iter().any(|w| w.contains("临时目录")));
        let missing = report
            .scripts
            .iter()
            .find(|t| t.path.ends_with("absent.sh"))
            .unwrap();
        assert!(missing.warnings.iter().any(|w| w.contains("不存在")));
        let legacy = report
            .scripts
            .iter()
            .find(|t| t.path == Path::new("legacy.py"))
            .unwrap();
        assert!(legacy.warnings.iter().any(|w| w.contains("散落")));
        assert!(legacy.warnings.iter().any(|w| w.contains("内容引用")));
        assert_eq!(fs::read(root.join("legacy.py")).unwrap(), before);
        assert!(!mentions_tmp("/tmp-like/file"));
        fs::write(root.join("tools/manifest.json"), "{bad").unwrap();
        assert!(super::super::Store::new(&data).tools().is_err());
        fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn evidence_tools_absent_directory_is_read_only_and_empty_manifest_is_valid() {
        let data = fixture();
        fs::write(
            data.join("evidence/tools/manifest.json"),
            r#"{"scripts":[]}"#,
        )
        .unwrap();
        assert!(super::super::Store::new(&data)
            .tools()
            .unwrap()
            .scripts
            .is_empty());
        fs::write(
            data.join("evidence/tools/manifest.json"),
            r#"{"scripts":[""]}"#,
        )
        .unwrap();
        assert!(super::super::Store::new(&data).tools().is_err());
        fs::remove_dir_all(&data).unwrap();
        assert!(!super::super::Store::new(&data)
            .tools()
            .unwrap()
            .warnings
            .is_empty());
        assert!(!data.exists());
    }

    #[cfg(unix)]
    #[test]
    fn evidence_tools_checks_broken_external_and_cyclic_symlinks_without_following_them() {
        use std::os::unix::fs::symlink;
        let data = fixture();
        let tools = data.join("evidence/tools");
        fs::write(data.join("outside.sh"), "printf outside").unwrap();
        symlink(data.join("outside.sh"), tools.join("external.sh")).unwrap();
        symlink(data.join("absent.sh"), tools.join("broken.sh")).unwrap();
        symlink(&tools, tools.join("loop")).unwrap();
        let report = super::super::Store::new(&data).tools().unwrap();
        assert_eq!(report.scripts.len(), 3);
        assert!(report
            .scripts
            .iter()
            .find(|t| t.path.ends_with("external.sh"))
            .unwrap()
            .warnings
            .iter()
            .any(|w| w.contains("tools/ 外")));
        assert!(report
            .scripts
            .iter()
            .find(|t| t.path.ends_with("broken.sh"))
            .unwrap()
            .warnings
            .iter()
            .any(|w| w.contains("目标缺失")));
        assert!(report
            .scripts
            .iter()
            .find(|t| t.path.ends_with("loop"))
            .unwrap()
            .warnings
            .iter()
            .any(|w| w.contains("不是普通")));
        fs::remove_dir_all(data).unwrap();
    }
}
