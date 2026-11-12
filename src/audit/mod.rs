use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};

pub(crate) const SUBMISSION_PREFIX: &str = "audit:";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Cursor {
    pub watermark_ms: u64,
    pub blocked_ids: Vec<String>,
    pub last_run_id: String,
    pub fix_keys: BTreeMap<String, String>,
    pub updated_ms: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Finding {
    pub task_id: String,
    pub level: String,
    pub category: String,
    pub key: String,
    pub detail: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RunRecord {
    pub id: String,
    pub dry: bool,
    pub from: String,
    pub task_filter: String,
    pub cursor_before: u64,
    pub cursor_after: u64,
    pub scanned_entries: usize,
    pub scanned_tasks: usize,
    pub changed_tasks: usize,
    pub blocked_tasks: usize,
    pub calibrated_tasks: usize,
    pub fix_cards_created: usize,
    pub findings: Vec<Finding>,
    pub summary: String,
    pub created_ms: u64,
}

#[derive(Debug, Clone, Default)]
pub struct Request {
    pub dry: bool,
    pub from: String,
    pub task: Option<String>,
}

#[derive(Default)]
struct ScanSet {
    ids: Vec<String>,
    changed: usize,
    entries: usize,
    max_mtime_ms: u64,
}

fn now_ms() -> u64 {
    crate::protocol::now_ms()
}

fn log_dir(data: &Path) -> PathBuf {
    data.join("log").join("audit")
}

fn runs_dir(data: &Path) -> PathBuf {
    log_dir(data).join("runs")
}

fn cursor_path(data: &Path) -> PathBuf {
    log_dir(data).join("cursor.json")
}

fn task_dir(data: &Path) -> PathBuf {
    data.join("log").join("task")
}

pub fn load_cursor(data: &Path) -> Cursor {
    let path = cursor_path(data);
    std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Cursor>(&bytes).ok())
        .unwrap_or_default()
}

fn save_cursor(data: &Path, cursor: &Cursor) -> Result<(), String> {
    std::fs::create_dir_all(log_dir(data)).map_err(|e| format!("创建 audit 目录失败：{e}"))?;
    let bytes = serde_json::to_vec_pretty(cursor).map_err(|e| format!("序列化游标失败：{e}"))?;
    std::fs::write(cursor_path(data), bytes).map_err(|e| format!("写入游标失败：{e}"))
}

fn save_run(data: &Path, run: &RunRecord) -> Result<(), String> {
    std::fs::create_dir_all(runs_dir(data)).map_err(|e| format!("创建 audit 运行目录失败：{e}"))?;
    let bytes = serde_json::to_vec_pretty(run).map_err(|e| format!("序列化运行记录失败：{e}"))?;
    std::fs::write(runs_dir(data).join(format!("{}.json", run.id)), bytes)
        .map_err(|e| format!("写入运行记录失败：{e}"))
}

pub fn load_run(data: &Path, id: &str) -> Option<RunRecord> {
    std::fs::read(runs_dir(data).join(format!("{id}.json")))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<RunRecord>(&bytes).ok())
}

pub fn latest_run(data: &Path) -> Option<RunRecord> {
    let mut files: Vec<_> = std::fs::read_dir(runs_dir(data))
        .ok()?
        .filter_map(Result::ok)
        .collect();
    files.sort_by_key(|entry| entry.file_name());
    files
        .pop()
        .and_then(|entry| std::fs::read(entry.path()).ok())
        .and_then(|bytes| serde_json::from_slice::<RunRecord>(&bytes).ok())
}

fn mtime_ms(path: &Path) -> u64 {
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn scan_candidates(data: &Path, cursor: &Cursor, task_filter: Option<&str>) -> ScanSet {
    let mut out = ScanSet::default();
    if let Some(id) = task_filter {
        out.ids.push(id.to_string());
        return out;
    }
    let mut ids = BTreeSet::new();
    if let Ok(entries) = std::fs::read_dir(task_dir(data)) {
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            out.entries += 1;
            let ts = mtime_ms(&path);
            out.max_mtime_ms = out.max_mtime_ms.max(ts);
            let Some(id) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if ts > cursor.watermark_ms {
                out.changed += 1;
                ids.insert(id.to_string());
            }
        }
    }
    for id in &cursor.blocked_ids {
        ids.insert(id.clone());
    }
    out.ids = ids.into_iter().collect();
    out
}

fn make_fix_card(
    data: &Path,
    from: &str,
    key: &str,
    finding: &Finding,
    g1: bool,
) -> Result<String, String> {
    let now = now_ms();
    let id = format!("audit-fix-{}", crate::protocol::nid());
    let rec = crate::jobs::task::TaskRecord {
        id: id.clone(),
        title: format!("【rumi audit】{} {}", finding.category, finding.task_id),
        goal: format!(
            "【修复卡】\n标题：自动沉淀（{key}）\n现象：{}\n规则：由 rumi audit 固化，按证据修复并保持原任务目标/验收不变。\n定向测试：待补充最小覆盖命令。\n\n审计证据：{}",
            finding.detail, finding.task_id
        ),
        original_request: finding.detail.clone(),
        source: crate::jobs::task::TaskSource {
            kind: crate::jobs::task::SourceKind::Audit,
            from: from.to_string(),
            submission_id: format!("{SUBMISSION_PREFIX}{id}"),
        },
        status: crate::jobs::task::TaskStatus::Planned,
        kind: crate::jobs::task::TaskKind::Planned,
        scope: "room".into(),
        runner: crate::protocol::device_agent_target("*", "rumi-dev", crate::protocol::RUMI),
        priority: if g1 {
            crate::jobs::task::PriorityTier::P1.scheduler_value()
        } else {
            crate::jobs::task::PriorityTier::P2.scheduler_value()
        },
        acceptance: vec!["按审计证据完成修复并补回归验证".into()],
        created_ms: now,
        updated_ms: now,
        ..Default::default()
    };
    crate::jobs::task::save(data, &rec).map_err(|e| format!("保存 fix 卡失败：{e}"))?;
    Ok(id)
}

pub fn run(
    data: &Path,
    req: Request,
    active_task_ids: &HashSet<String>,
) -> Result<RunRecord, String> {
    let mut cursor = load_cursor(data);
    let scanned = scan_candidates(data, &cursor, req.task.as_deref());
    let mut findings = Vec::new();
    let mut calibrated = 0usize;
    let mut blocked_ids = BTreeSet::new();
    let mut fix_cards_created = 0usize;
    let mut seen_resources: BTreeMap<String, String> = BTreeMap::new();
    let mut to_save = Vec::new();

    for id in &scanned.ids {
        let Some(mut rec) = crate::jobs::task::load(data, id) else {
            continue;
        };
        let mut needs_save = false;
        if rec.status == crate::jobs::task::TaskStatus::Blocked {
            blocked_ids.insert(rec.id.clone());
        }

        if rec.status == crate::jobs::task::TaskStatus::Running
            && !active_task_ids.contains(&rec.id)
        {
            findings.push(Finding {
                task_id: rec.id.clone(),
                level: "g1".into(),
                category: "status_mismatch".into(),
                key: format!("status-mismatch:{}", rec.id),
                detail: "任务标记 running，但 hub 当前无活跃 job".into(),
            });
            if !req.dry {
                rec.status = crate::jobs::task::TaskStatus::Paused;
                rec.result = "audit 校准：无活跃 job，自动改为 paused".into();
                rec.updated_ms = now_ms();
                needs_save = true;
                calibrated += 1;
            }
        } else if rec.goal.contains("改仓") && !rec.runner.contains("rumi-dev") {
            findings.push(Finding {
                task_id: rec.id.clone(),
                level: "g2".into(),
                category: "route_drift".into(),
                key: format!("route-drift:{}", rec.id),
                detail: format!("疑似改仓任务未路由到 rumi-dev（runner={}）", rec.runner),
            });
        }

        if rec.technical_continue_streak >= 2 || rec.empty_continue_streak >= 2 {
            findings.push(Finding {
                task_id: rec.id.clone(),
                level: "g1".into(),
                category: "looping".into(),
                key: format!("looping:{}", rec.id),
                detail: format!(
                    "连续空转/技术错误（empty={}, technical={}）",
                    rec.empty_continue_streak, rec.technical_continue_streak
                ),
            });
        }

        for resource in &rec.resources {
            if let Some(other) = seen_resources.get(resource) {
                if other != &rec.id {
                    findings.push(Finding {
                        task_id: rec.id.clone(),
                        level: "g2".into(),
                        category: "resource_collision".into(),
                        key: format!("resource-collision:{resource}"),
                        detail: format!("资源冲突 {resource}（与任务 {other}）"),
                    });
                }
            } else {
                seen_resources.insert(resource.clone(), rec.id.clone());
            }
        }
        if needs_save {
            to_save.push(rec);
        }
    }

    if !req.dry {
        for rec in to_save {
            crate::jobs::task::save(data, &rec).map_err(|e| format!("保存校准任务失败：{e}"))?;
        }
        for finding in &findings {
            let g1 = finding.level == "g1";
            let key = format!("{}:{}", finding.level, finding.key);
            if cursor.fix_keys.contains_key(&key) {
                continue;
            }
            let id = make_fix_card(data, &req.from, &key, finding, g1)?;
            cursor.fix_keys.insert(key, id);
            fix_cards_created += 1;
        }
    }

    let now = now_ms();
    let next_watermark = scanned.max_mtime_ms.max(cursor.watermark_ms);
    let summary = if findings.is_empty() {
        "无新发现".to_string()
    } else {
        format!(
            "发现 {} 项；校准 {} 项；沉淀 fix 卡 {} 项",
            findings.len(),
            calibrated,
            fix_cards_created
        )
    };
    let run = RunRecord {
        id: format!("audit-{}", crate::protocol::nid()),
        dry: req.dry,
        from: req.from.clone(),
        task_filter: req.task.unwrap_or_default(),
        cursor_before: cursor.watermark_ms,
        cursor_after: if req.dry {
            cursor.watermark_ms
        } else {
            next_watermark
        },
        scanned_entries: scanned.entries,
        scanned_tasks: scanned.ids.len(),
        changed_tasks: scanned.changed,
        blocked_tasks: blocked_ids.len(),
        calibrated_tasks: calibrated,
        fix_cards_created,
        findings,
        summary,
        created_ms: now,
    };
    save_run(data, &run)?;
    if !req.dry {
        cursor.watermark_ms = run.cursor_after;
        cursor.blocked_ids = blocked_ids.into_iter().collect();
        cursor.last_run_id = run.id.clone();
        cursor.updated_ms = now;
        save_cursor(data, &cursor)?;
    }
    Ok(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> std::path::PathBuf {
        crate::test_util::scratch()
    }

    fn save_task(data: &Path, id: &str, status: crate::jobs::task::TaskStatus, updated_ms: u64) {
        let rec = crate::jobs::task::TaskRecord {
            id: id.into(),
            title: id.into(),
            goal: id.into(),
            source: crate::jobs::task::TaskSource {
                kind: crate::jobs::task::SourceKind::Slash,
                from: "fictional-owner".into(),
                submission_id: format!("fictional-{id}"),
            },
            scope: "room".into(),
            status,
            created_ms: updated_ms,
            updated_ms,
            ..Default::default()
        };
        crate::jobs::task::save(data, &rec).unwrap();
    }

    #[test]
    fn audit_incremental_cursor_skips_unchanged_and_dry_does_not_write() {
        let data = fixture();
        save_task(
            &data,
            "fictional-a",
            crate::jobs::task::TaskStatus::Paused,
            1,
        );
        let first = run(
            &data,
            Request {
                dry: false,
                from: "fictional-auditor".into(),
                task: None,
            },
            &HashSet::new(),
        )
        .unwrap();
        assert!(first.scanned_tasks >= 1);
        let before = load_cursor(&data);
        let second = run(
            &data,
            Request {
                dry: true,
                from: "fictional-auditor".into(),
                task: None,
            },
            &HashSet::new(),
        )
        .unwrap();
        let after = load_cursor(&data);
        assert_eq!(before.watermark_ms, after.watermark_ms);
        assert_eq!(second.cursor_after, before.watermark_ms);
    }

    #[test]
    fn audit_calibration_only_updates_metadata_not_goal_acceptance() {
        let data = fixture();
        let rec = crate::jobs::task::TaskRecord {
            id: "fictional-running".into(),
            title: "fictional-running".into(),
            goal: "fictional-goal".into(),
            acceptance: vec!["fictional-check".into()],
            source: crate::jobs::task::TaskSource {
                kind: crate::jobs::task::SourceKind::Slash,
                from: "fictional-owner".into(),
                submission_id: "fictional".into(),
            },
            scope: "room".into(),
            status: crate::jobs::task::TaskStatus::Running,
            created_ms: 1,
            updated_ms: 1,
            ..Default::default()
        };
        crate::jobs::task::save(&data, &rec).unwrap();
        let run = run(
            &data,
            Request {
                dry: false,
                from: "fictional-auditor".into(),
                task: None,
            },
            &HashSet::new(),
        )
        .unwrap();
        assert!(run.calibrated_tasks >= 1);
        let updated = crate::jobs::task::load(&data, "fictional-running").unwrap();
        assert_eq!(updated.goal, "fictional-goal");
        assert_eq!(updated.acceptance, vec!["fictional-check"]);
        assert_eq!(updated.status, crate::jobs::task::TaskStatus::Paused);
    }
}
