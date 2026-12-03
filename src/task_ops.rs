//! 任务读取投影与共享请求编码：`rumi_task` 工具、hub 派发与 TUI 共用这一层。
//!
//! 只做三件事：按记录汇总进度视图与看板行、登记外部链接、编码「手动继续」请求。
//! 不解析命令行、不连接 hub，也不打印；取数、鉴权与写回由调用方负责。

use std::path::Path;

use crate::dispatch_log::task::{self, StepStatus};
use rumi_core::protocol::ClientMsg;

fn execution_label(rec: &task::TaskRecord) -> String {
    if let Some((_, device, agent)) = rumi_core::protocol::device_agent_parts(&rec.runner) {
        return format!(
            "{agent}@{}",
            if rec.execution_device.is_empty() {
                &device
            } else {
                &rec.execution_device
            }
        );
    }
    if rec.execution_device.is_empty() {
        rec.runner.clone()
    } else {
        format!("{}@{}", rec.runner, rec.execution_device)
    }
}

/// 进度视图：状态取自 `status`／待确认，细节取自计划步骤。
///
/// 任务卡不设可单独写入的进度字段：计划只由 `rumi_plan` 更新，
/// 进度由系统按 steps 汇总，避免和会话里的计划各记一本账。
struct ProgressView {
    status: String,
    headline: String,
    conclusion: String,
}

fn progress_view(rec: &task::TaskRecord) -> ProgressView {
    let waiting = rec
        .confirmation
        .as_ref()
        .is_some_and(|confirmation| !confirmation.withdrawn && confirmation.answer.is_none());
    let status = if waiting {
        "等回答"
    } else {
        match rec.status {
            task::TaskStatus::Planned => "待开始",
            task::TaskStatus::Queued => "排队",
            task::TaskStatus::Running => "在跑",
            task::TaskStatus::Paused => "暂停",
            task::TaskStatus::Blocked => "阻塞",
            task::TaskStatus::Done => "完成",
            task::TaskStatus::Failed => "失败",
            task::TaskStatus::Cancelled => "已取消",
        }
    }
    .to_string();
    let steps = task::display_steps(rec);
    let total = steps.len();
    let done = steps
        .iter()
        .filter(|step| step.status == StepStatus::Done)
        .count();
    let active = steps
        .iter()
        .find(|step| step.status == StepStatus::Running)
        .or_else(|| {
            steps
                .iter()
                .find(|step| matches!(step.status, StepStatus::Pending | StepStatus::Failed))
        });
    let headline = match active {
        Some(step) => format!(
            "{done}/{total} 步 · 第{}步 {}",
            step.n,
            crate::agent::llm::one_line(step.title.trim())
        ),
        None if total > 0 => format!("{done}/{total} 步"),
        None => String::new(),
    };
    let conclusion = if !rec.result.trim().is_empty() {
        crate::agent::llm::one_line(crate::dispatch_log::task_fold::conclusion(&rec.result).trim())
    } else {
        steps
            .iter()
            .rev()
            .find(|step| step.status == StepStatus::Done && !step.summary.trim().is_empty())
            .map(|step| crate::agent::llm::one_line(step.summary.trim()))
            .unwrap_or_default()
    };
    ProgressView {
        status,
        headline: headline.trim().to_string(),
        conclusion,
    }
}

#[derive(serde::Serialize)]
pub(crate) struct BoardRow {
    id: String,
    title: String,
    executor: String,
    status: String,
    headline: String,
    conclusion: String,
    summary: String,
    links: Vec<rumi_core::protocol::TaskExternalLink>,
}

#[derive(serde::Serialize, Default)]
pub(crate) struct Board {
    need_answer: Vec<BoardRow>,
    running: Vec<BoardRow>,
    pending_acceptance: Vec<BoardRow>,
    done: Vec<BoardRow>,
}

pub(crate) fn board_row(record: &task::TaskRecord) -> BoardRow {
    let view = progress_view(record);
    let summary = if !view.conclusion.is_empty() {
        view.conclusion.clone()
    } else if !view.headline.is_empty() {
        view.headline.clone()
    } else {
        view.status.clone()
    };
    BoardRow {
        id: record.id.clone(),
        title: crate::agent::llm::one_line(record.title.trim()),
        executor: execution_label(record),
        status: view.status,
        headline: view.headline,
        conclusion: view.conclusion,
        summary,
        links: record.external_links.clone(),
    }
}

/// 背景索引用的链接顺序：note 在前（背景优先），其余保持登记顺序。
pub(crate) fn links_note_first(
    record: &task::TaskRecord,
) -> Vec<rumi_core::protocol::TaskExternalLink> {
    let mut links = record.external_links.clone();
    links.sort_by_key(|link| u8::from(!link.kind.eq_ignore_ascii_case("note")));
    links
}

/// done 分组单次最多返回的条数：足够看最近完成，不足以把上下文撑大。
pub(crate) const DONE_HARD_MAX: usize = 20;

/// `done_limit` 为 None 时不返回任何已完成任务；归档任务一律不上板。
pub(crate) fn board_data(data: &Path, done_limit: Option<usize>) -> Board {
    let mut recs = task::list(data);
    recs.sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms).then(a.id.cmp(&b.id)));
    let done_limit = done_limit.unwrap_or(0).min(DONE_HARD_MAX);
    let mut board = Board::default();
    for rec in recs {
        // 只有搬进归档目录的卡不上板；自动收口的卡仍按原分组给人看。
        if rec.archive_moved() {
            continue;
        }
        let row = board_row(&rec);
        if rec
            .confirmation
            .as_ref()
            .is_some_and(|confirmation| !confirmation.withdrawn && confirmation.answer.is_none())
        {
            board.need_answer.push(row);
            continue;
        }
        match rec.status {
            task::TaskStatus::Queued | task::TaskStatus::Running => board.running.push(row),
            task::TaskStatus::Done => {
                if board.done.len() < done_limit {
                    board.done.push(row);
                }
            }
            // 待验收区只收真有验收门槛、且还没收口的卡：acceptance 为空即无门禁，
            // 没有可验的项；已取消/已收口的卡不会再有验收结论，落进来只会一直挂着。
            _ => {
                if rec.archived.is_empty() && !rec.acceptance.is_empty() {
                    board.pending_acceptance.push(row);
                }
            }
        }
    }
    board
}

pub(crate) fn link_task(
    data: &Path,
    id: &str,
    kind: &str,
    reference: &str,
    open: Option<String>,
    label: Option<String>,
) -> Result<String, String> {
    let task_id = resolve_task_id(data, id).ok_or_else(|| format!("没有任务 {id}"))?;
    let kind = kind.trim();
    if kind.is_empty() {
        return Err("link 需要 kind".into());
    }
    let reference = reference.trim();
    if reference.is_empty() {
        return Err("link 需要 ref".into());
    }
    let link = rumi_core::protocol::TaskExternalLink {
        kind: kind.to_string(),
        r#ref: reference.to_string(),
        open: sanitize_open(open.unwrap_or_else(|| format!("rumi task show {task_id}"))),
        label: label.unwrap_or_else(|| format!("{kind}:{reference}")),
    };
    task::add_external_link(data, &task_id, link)
        .map_err(|error| error.to_string())
        .map(|_| task_id)
}

pub(crate) fn sanitize_open(open: String) -> String {
    let Some((base, query)) = open.split_once('?') else {
        return open;
    };
    let sensitive = query.split('&').any(|pair| {
        let key = pair
            .split_once('=')
            .map(|(key, _)| key)
            .unwrap_or(pair)
            .to_ascii_lowercase();
        ["token", "secret", "sig", "signature", "auth", "key"]
            .iter()
            .any(|needle| key.contains(needle))
    });
    if sensitive {
        base.to_string()
    } else {
        open
    }
}

pub(crate) const CONTINUE_ACTION: &str = "task_continue";
pub(crate) const CONTINUE_PREFIX: &str = "RUMI_TASK_CONTINUE ";

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct ContinueRequest {
    pub task_id: String,
    pub kind: String,
    pub session_id: String,
    pub open: String,
    pub text: String,
    pub previous: String,
}

impl ContinueRequest {
    /// 手动继续发给执行端的提示：带上上一轮结论，执行端不必回读整张任务卡。
    /// 结论为空时只发用户这句，不输出空标题。
    pub(crate) fn prompt(&self) -> String {
        let previous = self.previous.trim();
        if previous.is_empty() {
            return self.text.clone();
        }
        format!("上一轮结论：\n{previous}\n\n用户这句：\n{}", self.text)
    }

    pub(crate) fn encode(&self) -> String {
        format!(
            "{CONTINUE_PREFIX}{}",
            serde_json::to_string(self).expect("continue serializes")
        )
    }

    pub(crate) fn decode(text: &str) -> Result<Option<Self>, String> {
        let Some(text) = text.strip_prefix(CONTINUE_PREFIX) else {
            return Ok(None);
        };
        serde_json::from_str(text.lines().next().unwrap_or(""))
            .map(Some)
            .map_err(|error| format!("手动继续请求损坏：{error}"))
    }
}

/// 没有可续接的执行器会话时，追问直接在任务线上开新一轮。
pub(crate) const THREAD_KIND: &str = "thread";

pub(crate) fn continue_request(
    record: &task::TaskRecord,
    text: Option<&str>,
) -> Result<ContinueRequest, String> {
    let link = record
        .external_links
        .iter()
        .rev()
        .find(|link| {
            let id = link.r#ref.trim();
            !id.is_empty()
                && !id.contains(char::is_whitespace)
                && match link.kind.as_str() {
                    "llm" => link.open == format!("llm --resume {id}"),
                    "aide" => !id.contains("://"),
                    _ => false,
                }
        })
        .cloned();
    let text = text.unwrap_or("继续").trim();
    if text.is_empty() {
        return Err("继续文本不能为空".into());
    }
    let (kind, session_id, open) = match link {
        Some(link) => (link.kind, link.r#ref, link.open),
        None => (THREAD_KIND.to_string(), String::new(), String::new()),
    };
    Ok(ContinueRequest {
        task_id: record.id.clone(),
        kind,
        session_id,
        open,
        text: text.into(),
        previous: record.result.clone(),
    })
}

pub(crate) fn continue_message(id: &str, from: &str, text: &str) -> ClientMsg {
    ClientMsg::TaskEvent {
        job_id: id.into(),
        action: CONTINUE_ACTION.into(),
        target: from.into(),
        result: text.into(),
    }
}

pub(crate) fn resolve_task_id(data: &Path, id: &str) -> Option<String> {
    if task::load(data, id).is_some() {
        return Some(id.to_string());
    }
    if let Some(task_id) = task::owner(data, id) {
        return Some(task_id);
    }
    match crate::dispatch_log::find(data, id) {
        crate::dispatch_log::Found::One(row) => task::owner(data, &row.id),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_view_sums_from_plan_steps() {
        let mut record = task::TaskRecord {
            id: "fictional-card".into(),
            status: task::TaskStatus::Running,
            ..Default::default()
        };
        record.steps = vec![
            rumi_core::protocol::TaskStep {
                n: 1,
                title: "定位入口".into(),
                status: StepStatus::Done,
                summary: "已定位 improve.rs".into(),
                ..Default::default()
            },
            rumi_core::protocol::TaskStep {
                n: 2,
                title: "移除派发".into(),
                status: StepStatus::Running,
                ..Default::default()
            },
        ];
        record.cursor = 2;
        let view = progress_view(&record);
        assert_eq!(view.status, "在跑");
        assert_eq!(view.headline, "1/2 步 · 第2步 移除派发");
        assert_eq!(view.conclusion, "已定位 improve.rs");
        assert_eq!(board_row(&record).status, "在跑");
    }

    #[test]
    fn legacy_progress_keys_are_ignored() {
        // 旧记录里的 progress_* 键已无写入方：反序列化忽略，进度只看 status 与步骤。
        let record: task::TaskRecord = serde_json::from_str(
            r#"{"id":"fictional-card","status":"running","progress_status":"done","progress_headline":"旧口径","progress_conclusion":"旧结论"}"#,
        )
        .unwrap();
        let view = progress_view(&record);
        assert_eq!(view.status, "在跑");
        assert!(view.headline.is_empty());
        assert!(view.conclusion.is_empty());
        assert_eq!(board_row(&record).summary, "在跑");
    }

    #[test]
    fn manual_continue_prompt_carries_previous_conclusion() {
        let record = task::TaskRecord {
            id: "fictional-card".into(),
            result: "上一轮结论正文".into(),
            ..Default::default()
        };
        let request = continue_request(&record, Some("再来一次")).unwrap();
        assert!(request.prompt().contains("上一轮结论正文"));
        assert!(request.prompt().contains("再来一次"));
    }

    #[test]
    fn manual_continue_prompt_skips_empty_previous() {
        let record = task::TaskRecord {
            id: "fictional-card".into(),
            ..Default::default()
        };
        let request = continue_request(&record, Some("再来一次")).unwrap();
        assert_eq!(request.prompt(), "再来一次");
    }

    #[test]
    fn manual_continue_requires_registered_session_not_job_link() {
        let mut record = task::TaskRecord {
            id: "fictional-card".into(),
            result: "fictional previous conclusion".into(),
            ..Default::default()
        };
        // 只有 job 链接（不是注册会话）时退回任务线，不续接执行器会话。
        record
            .external_links
            .push(rumi_core::protocol::TaskExternalLink {
                kind: "llm".into(),
                r#ref: "fictional-job".into(),
                open: "rumi task show fictional-job".into(),
                label: "LLM 续看".into(),
            });
        assert_eq!(
            continue_request(&record, Some("fictional input"))
                .unwrap()
                .kind,
            THREAD_KIND
        );
        for kind in ["llm", "aide"] {
            record
                .external_links
                .push(rumi_core::protocol::TaskExternalLink {
                    kind: kind.into(),
                    r#ref: "fictional-session".into(),
                    open: if kind == "llm" {
                        "llm --resume fictional-session".into()
                    } else {
                        "rumi aide show fictional-session --since 0".into()
                    },
                    label: "fictional session".into(),
                });
            let request = continue_request(&record, Some("fictional input")).unwrap();
            assert_eq!(request.kind, kind);
            assert_eq!(request.session_id, "fictional-session");
            assert!(request.prompt().contains("fictional previous conclusion"));
            assert!(request.prompt().contains("fictional input"));
            assert_eq!(
                ContinueRequest::decode(&request.encode())
                    .unwrap()
                    .unwrap()
                    .task_id,
                record.id
            );
        }
    }

    #[test]
    fn link_records_task_and_board_groups_rows() {
        let data = crate::test_util::scratch();
        let running = task::TaskRecord {
            id: "fiction-running".into(),
            title: "running".into(),
            status: task::TaskStatus::Running,
            runner: "fiction-worker".into(),
            ..Default::default()
        };
        task::save(&data, &running).unwrap();
        let done = task::TaskRecord {
            id: "fiction-done".into(),
            title: "done".into(),
            status: task::TaskStatus::Done,
            runner: "fiction-worker".into(),
            ..Default::default()
        };
        task::save(&data, &done).unwrap();
        assert_eq!(
            link_task(
                &data,
                "fiction-running",
                "pr",
                "42",
                Some("https://github.com/example/repo/pull/42".into()),
                Some("PR-42".into()),
            )
            .unwrap(),
            "fiction-running"
        );
        let running = task::load(&data, "fiction-running").unwrap();
        assert_eq!(running.external_links.len(), 1);
        assert_eq!(running.external_links[0].kind, "pr");
        assert_eq!(running.external_links[0].label, "PR-42");
        let board = board_data(&data, Some(1));
        assert_eq!(board.running.len(), 1);
        assert_eq!(board.running[0].id, "fiction-running");
        assert_eq!(board.done.len(), 1);
        assert_eq!(board.done[0].id, "fiction-done");
        // 不传 done_limit 就不返回已完成任务。
        assert!(board_data(&data, None).done.is_empty());
        // 归档卡在任何分组都不上板。
        let mut archived = task::load(&data, "fiction-done").unwrap();
        archived.archived = "log/archive/fiction".into();
        task::save(&data, &archived).unwrap();
        assert!(board_data(&data, Some(20)).done.is_empty());
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn board_done_respects_hard_cap() {
        let data = crate::test_util::scratch();
        for index in 0..DONE_HARD_MAX + 5 {
            task::save(
                &data,
                &task::TaskRecord {
                    id: format!("fiction-done-{index}"),
                    title: format!("虚构已完成 {index}"),
                    status: task::TaskStatus::Done,
                    ..Default::default()
                },
            )
            .unwrap();
        }
        let board = board_data(&data, Some(1000));
        assert_eq!(board.done.len(), DONE_HARD_MAX);
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn board_pending_acceptance_skips_cards_without_gates() {
        let data = crate::test_util::scratch();
        for (id, status, gates) in [
            ("fiction-cancelled", task::TaskStatus::Cancelled, 0usize),
            ("fiction-cancelled-gated", task::TaskStatus::Cancelled, 1),
            ("fiction-paused", task::TaskStatus::Paused, 0),
            ("fiction-paused-gated", task::TaskStatus::Paused, 1),
        ] {
            let mut record = task::TaskRecord {
                id: id.into(),
                title: format!("虚构任务 {id}"),
                status,
                ..Default::default()
            };
            for n in 1..=gates {
                record.acceptance.push(format!("虚构验收项 {n}"));
            }
            task::save(&data, &record).unwrap();
        }
        let board = board_data(&data, None);
        let ids: Vec<&str> = board
            .pending_acceptance
            .iter()
            .map(|row| row.id.as_str())
            .collect();
        // 无验收项的卡没有可验的门槛，不上板。
        // 已取消的卡即使带门槛也不上板：它已收口，不会再有验收结论。
        // 暂停的卡带门槛仍要人看一眼。
        assert_eq!(ids, vec!["fiction-paused-gated"], "{ids:?}");
        assert!(!task::load(&data, "fiction-cancelled-gated")
            .unwrap()
            .archived
            .is_empty());
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn sanitize_open_drops_sensitive_query() {
        assert_eq!(
            sanitize_open("https://example.com/a?token=fictional".into()),
            "https://example.com/a"
        );
        assert_eq!(
            sanitize_open("https://example.com/a?page=2".into()),
            "https://example.com/a?page=2"
        );
    }
}
