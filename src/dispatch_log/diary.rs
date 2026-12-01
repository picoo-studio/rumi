//! 任务结束时把收尾信息落成 `P-` 日记笔记，便于事后内化成 `R-` 规则。
//!
//! - 触发点：`save_snapshot` 里 `filing` 从「无」变成「有」的那一次，即任务首次进入
//!   终态（`done` / `cancelled`）；续跑后再结束则同篇覆盖。
//! - 落点：`{data}/notes/P-task-<id>.md`。只写 notes 根目录，不碰别处。
//! - 正文带 `auto: task-diary` 标记；同名笔记若没有该标记（人写过或改过）就不覆盖。
//! - 失败只记错误日志，不影响任务快照落盘。

use std::path::Path;

use rumi_core::protocol::StepStatus;

use super::filing::Filing;
use super::task::{TaskRecord, TaskStatus};

/// 自动日记标记；人工维护的同名笔记不会被覆盖。
pub(super) const MARKER: &str = "auto: task-diary";

/// 「已结束」只认完成和用户停止：失败、暂停、阻塞都还要接着处理。
pub fn ended(rec: &TaskRecord) -> bool {
    matches!(rec.status, TaskStatus::Done | TaskStatus::Cancelled)
}

/// 已结束任务的日记笔记名。
pub fn note_name(id: &str) -> String {
    format!("P-task-{id}")
}

/// 终态落一次日记；非终态、已删除、已有非自动笔记时什么都不做。
pub fn write(data: &Path, rec: &TaskRecord) {
    if !ended(rec) || rec.deleted {
        return;
    }
    let Some(filing) = rec.filing.as_ref() else {
        return;
    };
    let notes = data.join("notes");
    let name = note_name(&rec.id);
    let path = notes.join(format!("{name}.md"));
    if let Ok(existing) = std::fs::read_to_string(&path) {
        if !existing.contains(MARKER) {
            return;
        }
    }
    let body = render(rec, filing);
    if let Err(error) = crate::agent::tools::note::write_note(&notes, &name, &body) {
        crate::log_err(data, &format!("任务日记写入失败 {}: {error}", rec.id));
    }
}

fn status_label(status: TaskStatus) -> &'static str {
    match status {
        TaskStatus::Done => "已完成",
        TaskStatus::Cancelled => "已停止",
        _ => "已结束",
    }
}

fn para_label(filing: &Filing) -> String {
    let para = format!("{:?}", filing.para).to_lowercase();
    let bucket = if filing.bucket.trim().is_empty() {
        "未归类"
    } else {
        filing.bucket.trim()
    };
    format!("{para} / {bucket}")
}

fn clip(text: &str, max: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max {
        return trimmed.to_string();
    }
    let head: String = trimmed.chars().take(max).collect();
    format!("{head}…（已截断，全文见 rumi task show）")
}

fn step_mark(status: StepStatus) -> &'static str {
    match status {
        StepStatus::Done => "✓",
        StepStatus::Running => "●",
        StepStatus::Pending => "○",
        StepStatus::Failed => "✗",
        StepStatus::Skipped => "–",
    }
}

fn render(rec: &TaskRecord, filing: &Filing) -> String {
    let closed_ms = if filing.closed_at > 0 {
        filing.closed_at
    } else {
        rec.updated_ms
    };
    let closed = super::format_ts(closed_ms);
    let label = status_label(rec.status);
    let title = match rec.title.trim() {
        "" => rec.goal.lines().next().unwrap_or("未命名任务").trim(),
        title => title,
    };
    let runner = match rec.runner.trim() {
        "" => "未指派",
        runner => runner,
    };
    let mut out = String::new();
    out.push_str("---\n");
    out.push_str(&format!("summary: 任务收尾：{title}（{label}）\n"));
    out.push_str(&format!("{MARKER}\n"));
    out.push_str(&format!("task: {}\n", rec.id));
    out.push_str(&format!("closed: {closed}\n"));
    // 内化状态位：空即未分拣（脏），分拣后由内化流程写成
    // `<日期> · R- <名> / task <id>`。这是判断脏不脏的唯一依据。
    out.push_str("internalized:\n");
    out.push_str("---\n\n");
    out.push_str(&format!("# {title}\n\n"));
    out.push_str(&format!(
        "- 状态：{label} · 负责人：{runner} · 来源：{} · 关闭：{closed}\n",
        rec.source.kind.as_str(),
    ));
    out.push_str(&format!("- 归档：{}\n", para_label(filing)));
    if !rec.commit_sha.trim().is_empty() {
        let files = if rec.commit_files.is_empty() {
            String::new()
        } else {
            format!("（{}）", rec.commit_files.join("、"))
        };
        out.push_str(&format!("- 提交：{}{files}\n", rec.commit_sha.trim()));
    }
    out.push_str(&format!("- 任务：`rumi task show {}`\n", rec.id));

    let goal = clip(&rec.goal, 4000);
    if !goal.is_empty() {
        out.push_str("\n## 目标\n\n");
        out.push_str(&goal);
        out.push('\n');
    }
    let result = clip(&rec.result, 4000);
    if !result.is_empty() {
        out.push_str("\n## 结果\n\n");
        out.push_str(&result);
        out.push('\n');
    }
    let checks = rumi_core::protocol::acceptance_checks(&rec.acceptance, &rec.acceptance_result);
    if !checks.is_empty() {
        out.push_str("\n## 验收\n\n");
        for check in checks {
            let passed = check.result == "pass";
            out.push_str(&format!(
                "- [{}] {}\n",
                if passed { "x" } else { " " },
                check.text.trim()
            ));
            if check.result != "unverified" {
                out.push_str(&format!("  - {}；{}\n", check.label(), check.evidence.trim()));
            }
        }
    }
    if !rec.steps.is_empty() {
        out.push_str("\n## 步骤\n\n");
        for step in &rec.steps {
            let summary = step.summary.lines().next().unwrap_or("").trim();
            let note = if summary.is_empty() {
                String::new()
            } else {
                format!(" · {summary}")
            };
            out.push_str(&format!(
                "- {} {}. {}{note}\n",
                step_mark(step.status),
                step.n,
                clip(&step.title, 200)
            ));
        }
    }
    if !rec.external_links.is_empty() {
        out.push_str("\n## 链接\n\n");
        for link in &rec.external_links {
            let label = match link.label.trim() {
                "" => link.kind.as_str(),
                label => label,
            };
            out.push_str(&format!("- {label}：{}\n", link.open.trim()));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispatch_log::filing::{Para, Source as FilingSource};
    use crate::dispatch_log::task::{SourceKind, TaskSource};

    fn record() -> TaskRecord {
        TaskRecord {
            id: "fictional-task-1".into(),
            title: "fictional task".into(),
            goal: "fictional goal".into(),
            runner: "worker".into(),
            status: TaskStatus::Done,
            result: "结论：已完成".into(),
            acceptance: vec!["fictional check".into()],
            acceptance_result: vec![rumi_core::protocol::AcceptanceResult {
                text: "fictional check".into(),
                result: "pass".into(),
                evidence: "fictional evidence".into(),
                step: 0,
            }],
            source: TaskSource {
                kind: SourceKind::Chat,
                from: "alice".into(),
                submission_id: String::new(),
            },
            filing: Some(Filing {
                para: Para::Project,
                bucket: "rumi".into(),
                confidence: 100,
                source: FilingSource::Rule,
                closed_at: 1_765_000_000_000,
            }),
            updated_ms: 1_765_000_000_000,
            ..TaskRecord::default()
        }
    }

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rumi-diary-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn writes_diary_for_finished_task() {
        let data = temp_dir("done");
        let rec = record();
        write(&data, &rec);
        let path = data.join("notes").join(note_name(&rec.id) + ".md");
        let body = std::fs::read_to_string(&path).unwrap();
        assert!(body.contains(MARKER), "{body}");
        assert!(body.contains("# fictional task"), "{body}");
        assert!(body.contains("- [x] fictional check"), "{body}");
        assert!(body.contains("\ninternalized:\n"), "{body}");
        assert!(!body.contains("## 待内化"), "{body}");
        assert!(body.starts_with("---\nsummary: "), "{body}");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn skips_unfinished_task() {
        let data = temp_dir("running");
        let mut rec = record();
        rec.status = TaskStatus::Running;
        write(&data, &rec);
        assert!(!data.join("notes").join(note_name(&rec.id) + ".md").exists());
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn keeps_hand_written_note() {
        let data = temp_dir("hand");
        let notes = data.join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        let path = notes.join(note_name("fictional-task-1") + ".md");
        std::fs::write(&path, "# 手写\n").unwrap();
        write(&data, &record());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "# 手写\n");
        let _ = std::fs::remove_dir_all(&data);
    }
}
