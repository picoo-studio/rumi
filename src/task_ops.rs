//! 任务读取投影与共享请求编码：`rumi_task` 工具、hub 派发与 TUI 共用这一层。
//!
//! 只做三件事：按记录汇总进度视图与看板行、登记外部链接、编码「手动继续」请求。
//! 不解析命令行、不连接 hub，也不打印；取数、鉴权与写回由调用方负责。

use std::path::Path;

use crate::ledger::task::{self, StepStatus};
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
            task::TaskStatus::NotExecuted => "未执行",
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
        crate::agent::llm::one_line(crate::ledger::task_fold::conclusion(&rec.result).trim())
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
        open: crate::links::without_sensitive_query(
            &open.unwrap_or_else(|| format!("rumi task show {task_id}")),
        )
        .into(),
        label: label.unwrap_or_else(|| format!("{kind}:{reference}")),
    };
    task::add_external_link(data, &task_id, link)
        .map_err(|error| error.to_string())
        .map(|_| task_id)
}

pub(crate) const CONTINUE_ACTION: &str = "task_continue";
pub(crate) const CONTINUE_PREFIX: &str = "RUMI_TASK_CONTINUE ";
pub(crate) const CONTINUE_FROM: &str = "[rumi continue request]";
pub(crate) const CONTINUE_SUBMISSION_PREFIX: &str = "manual-continue:";
pub(crate) const AIDE_SESSION_ACTION: &str = "aide_session";

pub(crate) enum CardCommand<'a> {
    Reassign {
        runner: &'a str,
        note: Option<&'a str>,
    },
    Verify,
}

pub(crate) fn card_command(text: &str) -> Result<Option<CardCommand<'_>>, String> {
    let text = text.trim();
    if matches!(text, "/verify" | "验收" | "补验" | "复核验收") {
        return Ok(Some(CardCommand::Verify));
    }
    if let Some(args) = text
        .strip_prefix("/reassign")
        .filter(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
    {
        let args = args.trim_start();
        let (runner, note) = args
            .split_once(char::is_whitespace)
            .map_or((args, None), |(runner, note)| (runner, Some(note.trim())));
        if runner.is_empty() {
            return Err("用法：/reassign <执行器> [交接说明]".into());
        }
        return Ok(Some(CardCommand::Reassign { runner, note }));
    }
    let text = text.trim_end_matches(['。', '！', '!', ' ']);
    let text = ["你应该把", "请把", "把"]
        .iter()
        .find_map(|prefix| text.strip_prefix(prefix))
        .unwrap_or(text);
    let text = ["这个卡", "这张卡"]
        .iter()
        .find_map(|prefix| text.strip_prefix(prefix));
    if let Some(target) = text
        .and_then(|text| {
            text.trim_start_matches(['，', ',', ' '])
                .strip_prefix("交给")
        })
        .map(|target| {
            target
                .trim()
                .strip_suffix("来做")
                .unwrap_or(target.trim())
                .trim()
        })
    {
        if target.eq_ignore_ascii_case("copilot") || target.eq_ignore_ascii_case("copilot cli") {
            return Ok(Some(CardCommand::Reassign {
                runner: "copilot",
                note: None,
            }));
        }
    }
    Ok(None)
}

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
        crate::prompts::task::continue_request_prompt(previous, &self.text)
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
    let aide = task::runs_on_aide(record);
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
    let (kind, session_id, open) = match (aide, link) {
        _ if aide || !record.aide_execution_session.is_empty() => (
            "aide".into(),
            record.aide_execution_session.clone(),
            String::new(),
        ),
        (_, Some(link)) => (link.kind, link.r#ref, link.open),
        (_, None) => (THREAD_KIND.into(), String::new(), String::new()),
    };
    let mut text = text.to_string();
    crate::ledger::control::append_return_reference(&mut text, record);
    Ok(ContinueRequest {
        task_id: record.id.clone(),
        kind,
        session_id,
        open,
        text,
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
    resolve_task_alias(data, id)
}

pub(crate) fn resolve_task_alias(data: &Path, id: &str) -> Option<String> {
    if let Some(task_id) = task::owner(data, id) {
        return Some(task_id);
    }
    if !id.is_empty() {
        let matches = task::matching(data, |record| !record.deleted && record.dispatch_id == id);
        if let [record] = matches.as_slice() {
            return Some(record.id.clone());
        }
    }
    match crate::ledger::find(data, id) {
        crate::ledger::Found::One(row) => task::owner(data, &row.id),
        _ => None,
    }
}
