//! `rumi task`：列出 / 查看任务记录，停止 / 暂停 / 启动 / 续跑 / 改派。
//!
//! list / show 共享只读事件投影；控制动作走 hub（静默连接 + `TaskControl{from}`），不改进程。
//! 依赖方向：此层依赖 `dispatch_log::task`；上层工具入口 `agent::tools::task` 复用本层能力。

use std::path::Path;
use std::time::Duration;

use rumi_core::client::Client;

use crate::dispatch_log::task::{self, StepStatus};
use rumi_core::protocol::{ClientMsg, ServerMsg, TaskAction};

const WAIT: Duration = Duration::from_secs(10);

struct Opts {
    host: String,
    port: u16,
    token: String,
    data: Option<String>,
    from: Option<String>,
    limit: usize,
    priority: Option<i32>,
    resources: Option<Vec<String>>,
    depends_on: Option<Vec<String>>,
    choice: Option<String>,
    text: Option<String>,
    question_id: Option<String>,
    version: Option<String>,
    submission_id: Option<String>,
    link_kind: Option<String>,
    link_ref: Option<String>,
    link_url: Option<String>,
    link_label: Option<String>,
    done_limit: usize,
    json: bool,
    para: Option<crate::dispatch_log::filing::Para>,
    bucket: Option<String>,
}

pub(crate) async fn entry(args: &[String]) -> i32 {
    let mut opts = Opts {
        host: "127.0.0.1".into(),
        port: 8787,
        token: String::new(),
        data: None,
        from: None,
        limit: 20,
        priority: None,
        resources: None,
        depends_on: None,
        choice: None,
        text: None,
        question_id: None,
        version: None,
        submission_id: None,
        link_kind: None,
        link_ref: None,
        link_url: None,
        link_label: None,
        done_limit: 10,
        json: false,
        para: None,
        bucket: None,
    };
    let mut words = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut val = |flag: &str| it.next().cloned().ok_or(format!("缺少 {flag}"));
        let r: Result<(), String> = match a.as_str() {
            "-h" | "--help" => {
                print_help();
                return 0;
            }
            "--host" => val("--host").map(|v| opts.host = v),
            "--port" => val("--port").and_then(|v| {
                opts.port = v.parse().map_err(|_| "端口不对".to_string())?;
                Ok(())
            }),
            "--token" => val("--token").map(|v| opts.token = v),
            "--data" => val("--data").map(|v| opts.data = Some(v)),
            "--json" => {
                opts.json = true;
                Ok(())
            }
            "--para" => val("--para").and_then(|v| {
                opts.para = Some(crate::dispatch_log::filing::Para::parse(&v)?);
                Ok(())
            }),
            "--bucket" => val("--bucket").map(|v| opts.bucket = Some(v)),
            "--from" => val("--from").map(|v| opts.from = Some(v)),
            "--submission-id" => val("--submission-id").map(|v| opts.submission_id = Some(v)),
            "--kind" => val("--kind").map(|v| opts.link_kind = Some(v)),
            "--ref" => val("--ref").map(|v| opts.link_ref = Some(v)),
            "--url" => val("--url").map(|v| opts.link_url = Some(v)),
            "--label" => val("--label").map(|v| opts.link_label = Some(v)),
            "--done" => val("--done").and_then(|v| {
                opts.done_limit = v.parse().map_err(|_| "完成条数必须是整数".to_string())?;
                Ok(())
            }),
            "--limit" => val("--limit").and_then(|v| {
                opts.limit = v.parse().map_err(|_| "条数不对".to_string())?;
                Ok(())
            }),
            "--priority" => val("--priority").and_then(|v| {
                opts.priority = Some(v.parse().map_err(|_| "优先级必须是32位整数".to_string())?);
                Ok(())
            }),
            "--resource" => {
                val("--resource").map(|v| opts.resources.get_or_insert_with(Vec::new).push(v))
            }
            "--clear-resources" => {
                opts.resources = Some(Vec::new());
                Ok(())
            }
            "--depends-on" => {
                val("--depends-on").map(|v| opts.depends_on.get_or_insert_with(Vec::new).push(v))
            }
            "--clear-depends-on" => {
                opts.depends_on = Some(Vec::new());
                Ok(())
            }
            "--choice" => val("--choice").map(|v| opts.choice = Some(v)),
            "--text" => val("--text").map(|v| opts.text = Some(v)),
            "--question-id" => val("--question-id").map(|v| opts.question_id = Some(v)),
            "--version" => val("--version").map(|v| opts.version = Some(v)),
            other if other.starts_with('-') => Err(format!("未知参数 {other}")),
            other => {
                words.push(other.to_string());
                Ok(())
            }
        };
        if let Err(e) = r {
            return fail(e);
        }
    }
    let data = crate::cli::data_dir(opts.data.as_deref());
    match words
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        [] | ["list"] => list(&data, opts.limit, opts.json, opts.para),
        ["show", id] => show(&data, id, opts.json),
        ["board"] => board(&data, opts.done_limit, opts.json),
        ["link", id] => link(&data, id, &opts),
        ["file", id] => {
            let (Some(para), Some(bucket)) = (opts.para, opts.bucket.as_deref()) else {
                return fail("file 必须指定 --para 和 --bucket");
            };
            let Some(task_id) = resolve_task_id(&data, id) else {
                return fail(format!("没有任务 {id}"));
            };
            match task::file_manually(&data, &task_id, para, bucket) {
                Ok(()) => show(&data, id, opts.json),
                Err(error) => fail(error),
            }
        }
        ["answer", id] => answer(&data, &opts, id).await,
        ["continue", id] => continue_task(&data, &opts, id).await,
        ["reassign", id, runner] => reassign_task(&data, &opts, id, runner).await,
        ["update", id] => control(&data, &opts, id, None).await,
        [verb, id] => {
            let action = match *verb {
                "stop" => TaskAction::Stop,
                "pause" => TaskAction::Pause,
                "start" => TaskAction::Start,
                "resume" => TaskAction::Resume,
                "delete" => TaskAction::Delete,
                other => return fail(format!("未知动作 {other}")),
            };
            control(&data, &opts, id, Some(action)).await
        }
        _ => {
            print_help();
            2
        }
    }
}

fn list(
    data: &Path,
    limit: usize,
    json: bool,
    para: Option<crate::dispatch_log::filing::Para>,
) -> i32 {
    let mut recs = task::list(data);
    let merged = task::merged_ids(data);
    recs.retain(|record| !merged.contains(&record.id));
    if let Some(para) = para {
        recs.retain(|record| record.filing.as_ref().is_some_and(|f| f.para == para));
    }
    recs.sort_by(|a, b| {
        let queued = |r: &task::TaskRecord| r.status == task::TaskStatus::Queued;
        queued(b).cmp(&queued(a)).then_with(|| {
            if queued(a) && queued(b) {
                b.priority
                    .cmp(&a.priority)
                    .then(a.queue_seq.cmp(&b.queue_seq))
                    .then(a.id.cmp(&b.id))
            } else {
                b.updated_ms.cmp(&a.updated_ms)
            }
        })
    });
    recs.truncate(limit.max(1));
    if json {
        return print_json(&recs.iter().map(record_json).collect::<Vec<_>>());
    }
    if recs.is_empty() {
        println!("没有任务记录");
        return 0;
    }
    for rec in recs {
        println!("{}", render_list_record(data, &rec));
    }
    0
}

fn display_steps(rec: &task::TaskRecord) -> &[task::TaskStep] {
    if rec.steps.is_empty() {
        &rec.events
    } else {
        &rec.steps
    }
}

pub(crate) fn render_list_record(data: &Path, rec: &task::TaskRecord) -> String {
    let steps = display_steps(rec);
    let progress = if steps.is_empty() {
        String::new()
    } else {
        let done = steps
            .iter()
            .filter(|s| s.status == StepStatus::Done)
            .count();
        format!(" {done}/{}", steps.len())
    };
    let missing = if crate::agent::tools::bot::is_archived_name(data, &rec.runner)
        && rec.status != task::TaskStatus::Done
    {
        format!("  {}", task::MISSING_ASSIGNEE)
    } else {
        String::new()
    };
    format!(
        "{}  {:<9} {} {}  {}{}",
        rec.id,
        crate::dispatch_log::control::effective(rec.status.as_str(), &rec.result, Some(rec)),
        execution_label(rec),
        progress,
        rec.title,
        missing
    )
}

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
    let steps = display_steps(rec);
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
        crate::agent::llm::one_line(rec.result.trim())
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

pub(crate) fn render_record(data: &Path, rec: &task::TaskRecord) -> String {
    let mut out = format!(
        "任务 {}  [{}]\n优先级：{}（{}）\n上下文：{}\n资源：{}\n目标：{}\n",
        rec.id,
        crate::dispatch_log::control::effective(rec.status.as_str(), &rec.result, Some(rec)),
        crate::dispatch_log::task::tier_from_priority(rec.priority).code(),
        crate::dispatch_log::task::tier_from_priority(rec.priority).note(),
        crate::dispatch_log::context::badge(crate::dispatch_log::context::measured_bytes(rec)),
        rec.resources.join(", "),
        rec.goal.trim()
    );
    if let Some(filing) = &rec.filing {
        out.push_str(&format!(
            "PARA：{} · {} · {}% · {:?} · closed_at={}\n",
            serde_json::to_value(filing.para)
                .expect("PARA is serializable")
                .as_str()
                .unwrap(),
            filing.bucket,
            filing.confidence,
            filing.source,
            filing.closed_at
        ));
    }
    if !rec.execution_device.is_empty() || !rec.runner.is_empty() {
        out.push_str(&format!("执行者：{}\n", execution_label(rec)));
    }
    if crate::agent::tools::bot::is_archived_name(data, &rec.runner)
        && rec.status != task::TaskStatus::Done
    {
        out.push_str(&format!("{}\n", task::MISSING_ASSIGNEE));
    }
    if !rec.depends_on.is_empty() {
        out.push_str(&format!("依赖：{}\n", rec.depends_on.join(", ")));
    }
    if !rec.scope_note.is_empty() {
        out.push_str(&format!("范围：{}\n", rec.scope_note));
    }
    if !rec.no_go.is_empty() {
        out.push_str(&format!("范围与禁区：{}\n", rec.no_go.join("；")));
    }
    let steps = display_steps(rec);
    if !steps.is_empty() {
        let done = steps
            .iter()
            .filter(|s| s.status == StepStatus::Done)
            .count();
        out.push_str(&format!("步骤 {done}/{}\n", steps.len()));
        for s in steps {
            out.push_str(&format!(
                "  {} {}. {}  {}{}\n",
                crate::dispatch_log::control::mark(s.status),
                s.n,
                s.title,
                s.agent,
                crate::dispatch_log::step_summary::outcome(s.status)
            ));
            for line in crate::dispatch_log::step_summary::normalize(&s.summary, s.status).lines() {
                if !matches!(line.trim(), "过" | "失败") {
                    out.push_str(&format!("     {line}\n"));
                }
            }
        }
    }
    if !rec.acceptance.is_empty() {
        out.push_str(&format!("验收：{}\n", rec.acceptance.join("；")));
    }
    if !rec.result.is_empty() {
        out.push_str(&format!("结果：{}\n", rec.result.trim()));
    }
    let view = progress_view(rec);
    let progress = if view.headline.is_empty() {
        view.status.clone()
    } else {
        format!("{} · {}", view.status, view.headline)
    };
    out.push_str(&format!("进度：{progress}\n"));
    if rec.result.trim().is_empty() && !view.conclusion.is_empty() {
        out.push_str(&format!("结论：{}\n", view.conclusion));
    }
    if !rec.commit_sha.is_empty() {
        out.push_str(&format!("提交 SHA：{}\n", rec.commit_sha));
    }
    if !rec.commit_files.is_empty() {
        out.push_str(&format!("提交文件：{}\n", rec.commit_files.join(", ")));
    }
    if !rec.commit_message.is_empty() {
        out.push_str(&format!("提交信息：{}\n", rec.commit_message));
    }
    if !rec.external_links.is_empty() {
        out.push_str("外部链接：\n");
        for link in &rec.external_links {
            out.push_str(&format!(
                "  - [{}] {} ({}) -> {}\n",
                link.kind, link.label, link.r#ref, link.open
            ));
        }
    }
    out.push_str(&format!(
        "来源 {} · {} · jobs {}（rumi task show <id>）\n",
        rec.source.kind.as_str(),
        rec.source.from,
        rec.jobs.join(" ")
    ));
    out
}

fn record_json(rec: &task::TaskRecord) -> serde_json::Value {
    let mut value = serde_json::to_value(rec).expect("task records are JSON serializable");
    let object = value.as_object_mut().expect("task record is an object");
    object.insert(
        "context_bytes".into(),
        serde_json::json!(crate::dispatch_log::context::measured_bytes(rec)),
    );
    value
}

fn print_json(value: &impl serde::Serialize) -> i32 {
    match serde_json::to_string_pretty(value) {
        Ok(text) => {
            println!("{text}");
            0
        }
        Err(error) => fail(format!("无法输出任务 JSON：{error}")),
    }
}

fn show(data: &Path, id: &str, json: bool) -> i32 {
    let Some(task_id) = resolve_task_id(data, id) else {
        return fail(format!("没有任务 {id}"));
    };
    let Some(rec) = task::projected(data, &task_id) else {
        return fail(format!("没有任务 {id}"));
    };
    if json {
        return print_json(&record_json(&rec));
    }
    print!("{}", render_record(data, &rec));
    for line in task::read_log(data, &task_id)
        .iter()
        .rev()
        .take(10)
        .rev()
        .filter(|line| !matches!(line["event"].as_str(), Some("progress" | "tool_event")))
    {
        println!(
            "  · {} {}",
            line["event"].as_str().unwrap_or(""),
            line["note"].as_str().unwrap_or("")
        );
    }
    0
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

pub(crate) fn board_data(data: &Path, done_limit: usize) -> Board {
    let mut recs = task::list(data);
    recs.sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms).then(a.id.cmp(&b.id)));
    let mut board = Board::default();
    for rec in recs {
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
                if board.done.len() < done_limit.max(1) {
                    board.done.push(row);
                }
            }
            _ => board.pending_acceptance.push(row),
        }
    }
    board
}

fn board(data: &Path, done_limit: usize, json: bool) -> i32 {
    let board = board_data(data, done_limit);
    if json {
        return print_json(&board);
    }
    for (title, rows) in [
        ("需要我回答", &board.need_answer),
        ("在跑", &board.running),
        ("待验收", &board.pending_acceptance),
        ("已完成", &board.done),
    ] {
        println!("{title}:");
        if rows.is_empty() {
            println!("  （空）");
            continue;
        }
        for row in rows {
            println!(
                "  {} | {} | {} | {} | {}",
                row.title,
                row.executor,
                row.status,
                if row.headline.is_empty() {
                    "—"
                } else {
                    &row.headline
                },
                if row.conclusion.is_empty() {
                    &row.summary
                } else {
                    &row.conclusion
                },
            );
            for link in &row.links {
                println!(
                    "    - [{}] {} ({}) -> {}",
                    link.kind, link.label, link.r#ref, link.open
                );
            }
        }
    }
    0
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

fn link(data: &Path, id: &str, opts: &Opts) -> i32 {
    let Some(kind) = opts.link_kind.as_ref() else {
        return fail("link 需要 --kind");
    };
    let Some(reference) = opts.link_ref.as_ref() else {
        return fail("link 需要 --ref");
    };
    match link_task(
        data,
        id,
        kind,
        reference,
        opts.link_url.clone(),
        opts.link_label.clone(),
    ) {
        Ok(_) => show(data, id, opts.json),
        Err(error) => fail(error),
    }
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

async fn continue_task(data: &Path, opts: &Opts, id: &str) -> i32 {
    let Some(task_id) = resolve_task_id(data, id) else {
        return fail(format!("没有任务 {id}"));
    };
    let Some(record) = task::load(data, &task_id) else {
        return fail(format!("没有任务 {id}"));
    };
    let request = match continue_request(&record, opts.text.as_deref()) {
        Ok(request) => request,
        Err(error) => return fail(error),
    };
    let from = opts.from.as_deref().unwrap_or(&record.source.from);
    if from.trim().is_empty() {
        return fail("缺少 --from（找不到任务发起人）");
    }
    let mut client = match Client::connect_silent(&opts.host, opts.port, &opts.token).await {
        Ok(client) => client,
        Err(error) => return fail(error),
    };
    match tokio::time::timeout(WAIT, client.recv()).await {
        Ok(Some(Ok(ServerMsg::Ok { .. }))) => {}
        Ok(Some(Ok(ServerMsg::Err { message }))) => return fail(message),
        _ => return fail("登录没有回应"),
    }
    if let Err(error) = client
        .send(continue_message(&task_id, from, &request.text))
        .await
    {
        return fail(error);
    }
    let reply = async {
        loop {
            match client.recv().await {
                Some(Ok(ServerMsg::Sys { text, .. })) => {
                    println!("{text}");
                    return 0;
                }
                Some(Ok(ServerMsg::Err { message })) => return fail(message),
                Some(Ok(_)) => {}
                _ => return fail("hub 连接已断开；请核对任务记录，勿盲目重发"),
            }
        }
    };
    tokio::time::timeout(WAIT, reply)
        .await
        .unwrap_or_else(|_| fail("hub 没有回应；发送结果未知，请核对任务记录，勿盲目重发"))
}

async fn reassign_task(data: &Path, opts: &Opts, id: &str, runner: &str) -> i32 {
    let Some(task_id) = resolve_task_id(data, id) else {
        return fail(format!("没有任务 {id}"));
    };
    let runner = runner.trim();
    if runner.is_empty() {
        return fail("请指定要改派的执行者");
    }
    let from = opts
        .from
        .clone()
        .or_else(|| task::load(data, &task_id).map(|r| r.source.from))
        .filter(|s| !s.trim().is_empty());
    let Some(from) = from else {
        return fail("缺少 --from（找不到任务发起人）");
    };
    let mut client = match Client::connect_silent(&opts.host, opts.port, &opts.token).await {
        Ok(c) => c,
        Err(e) => return fail(e),
    };
    match tokio::time::timeout(WAIT, client.recv()).await {
        Ok(Some(Ok(ServerMsg::Ok { .. }))) => {}
        Ok(Some(Ok(ServerMsg::Err { message }))) => return fail(format!("进不去: {message}")),
        _ => return fail("登录没有回应"),
    }
    if let Err(e) = client
        .send(ClientMsg::TaskReassign {
            id: task_id.clone(),
            runner: runner.to_string(),
            from: Some(from),
        })
        .await
    {
        return fail(e);
    }
    loop {
        match tokio::time::timeout(WAIT, client.recv()).await {
            Ok(Some(Ok(ServerMsg::Sys { text, .. }))) => {
                println!("{text}");
                return 0;
            }
            Ok(Some(Ok(ServerMsg::Err { message }))) => return fail(message),
            Ok(Some(Ok(_))) => continue,
            _ => return fail("hub 没有回应"),
        }
    }
}

async fn control(data: &Path, opts: &Opts, id: &str, action: Option<TaskAction>) -> i32 {

    let Some(task_id) = resolve_task_id(data, id) else {
        return fail(format!("没有任务 {id}"));
    };
    if action.is_none()
        && opts.priority.is_none()
        && opts.resources.is_none()
        && opts.depends_on.is_none()
    {
        return fail(
            "update 需要 --priority、--resource / --clear-resources 或 --depends-on / --clear-depends-on",
        );
    }
    if action.is_some()
        && (opts.priority.is_some() || opts.resources.is_some() || opts.depends_on.is_some())
    {
        return fail("调度参数请用 update，未执行控制动作");
    }
    let from = opts
        .from
        .clone()
        .or_else(|| task::load(data, &task_id).map(|r| r.source.from))
        .filter(|s| !s.trim().is_empty());
    let Some(from) = from else {
        return fail("缺少 --from（找不到任务发起人）");
    };
    // 不拉起或替换 hub：没开就直接报错。
    let mut client = match Client::connect_silent(&opts.host, opts.port, &opts.token).await {
        Ok(c) => c,
        Err(e) => return fail(e),
    };
    match tokio::time::timeout(WAIT, client.recv()).await {
        Ok(Some(Ok(ServerMsg::Ok { .. }))) => {}
        Ok(Some(Ok(ServerMsg::Err { message }))) => return fail(format!("进不去: {message}")),
        _ => return fail("登录没有回应"),
    }
    let msg = match action {
        Some(action) => ClientMsg::TaskControl {
            id: task_id.clone(),
            action,
            from: Some(from),
        },
        None => ClientMsg::TaskUpdate {
            id: task_id.clone(),
            priority: opts.priority,
            resources: opts.resources.clone(),
            depends_on: opts.depends_on.clone(),
            from: Some(from),
        },
    };
    if let Err(e) = client.send(msg).await {
        return fail(e);
    }
    loop {
        match tokio::time::timeout(WAIT, client.recv()).await {
            Ok(Some(Ok(ServerMsg::Sys { text, .. }))) => {
                println!("{text}");
                return 0;
            }
            Ok(Some(Ok(ServerMsg::Err { message }))) => return fail(message),
            Ok(Some(Ok(_))) => continue,
            _ => return fail("hub 没有回应"),
        }
    }
}

async fn answer(data: &Path, opts: &Opts, id: &str) -> i32 {
    let Some(task_id) = resolve_task_id(data, id) else {
        return fail(format!("没有任务 {id}"));
    };
    let record = task::load(data, &task_id);
    let confirmation = record
        .as_ref()
        .and_then(|record| record.confirmation.as_ref());
    if let Some(confirmation) = confirmation {
        if confirmation.withdrawn {
            return fail("该回复已撤回，旧链接已失效");
        }
        // 同一 submission_id 重试交给 hub 幂等回执；其它重复回答本地即拒。
        if confirmation.answer.as_ref().is_some_and(|previous| {
            opts.submission_id.as_deref() != Some(previous.submission_id.as_str())
        }) {
            return fail("该问题已处理");
        }
    } else if record.is_some() {
        return fail("任务没有待决确认");
    }
    let owner = record.as_ref().map(|record| record.source.from.clone());
    let from = opts
        .from
        .clone()
        .or_else(|| owner.clone())
        .unwrap_or_default()
        .trim()
        .to_string();
    if from.is_empty() {
        return fail("缺少 --from（找不到任务发起人）");
    }
    if owner
        .as_ref()
        .is_some_and(|owner| !crate::dispatch_log::control::same_requester_identity(owner, &from))
    {
        return fail("只能由原任务提出人回答");
    }
    let question_id = opts
        .question_id
        .clone()
        .or_else(|| confirmation.map(|c| c.question.id.clone()));
    let version = opts
        .version
        .clone()
        .or_else(|| confirmation.map(|c| c.question.version.clone()));
    let (Some(question_id), Some(version)) = (question_id, version) else {
        return fail("找不到确认问题；远程回答需 --question-id 和 --version");
    };
    let answer = rumi_core::protocol::TaskAnswer {
        task_id: task_id.clone(),
        question_id,
        version,
        submission_id: opts
            .submission_id
            .clone()
            .unwrap_or_else(|| format!("cli-answer:{}", rumi_core::protocol::nid())),
        choice: opts.choice.clone(),
        text: opts.text.clone().unwrap_or_default(),
    };
    let mut client = match Client::connect_silent(&opts.host, opts.port, &opts.token).await {
        Ok(c) => c,
        Err(e) => return fail(e),
    };
    match tokio::time::timeout(WAIT, client.recv()).await {
        Ok(Some(Ok(ServerMsg::Ok { .. }))) => {}
        Ok(Some(Ok(ServerMsg::Err { message }))) => return fail(format!("进不去: {message}")),
        _ => return fail("登录没有回应"),
    }
    if let Err(e) = client
        .send(ClientMsg::TaskAnswer {
            answer: answer.clone(),
            from: Some(from),
        })
        .await
    {
        return fail(e);
    }
    loop {
        match tokio::time::timeout(WAIT, client.recv()).await {
            Ok(Some(Ok(ServerMsg::TaskAnswerReceipt {
                task_id,
                question_id,
                submission_id,
                accepted,
                error,
                ..
            }))) if task_id == answer.task_id
                && question_id == answer.question_id
                && submission_id == answer.submission_id =>
            {
                return if accepted {
                    println!("已写回确认 {}", answer.submission_id);
                    0
                } else {
                    fail(error.unwrap_or_else(|| "确认回答被拒绝".into()))
                };
            }
            Ok(Some(Ok(ServerMsg::Err { message }))) => return fail(message),
            Ok(Some(Ok(_))) => continue,
            _ => return fail("hub 没有回应"),
        }
    }
}

fn fail(e: impl std::fmt::Display) -> i32 {
    eprintln!("rumi task: {e}");
    1
}

fn print_help() {
    println!(
        "rumi task [list] [--limit N] [--para inbox|project|area|resource|archive] [--json]\n\
         rumi task show <id> [--json]\n\
         rumi task board [--done N] [--json]\n\
         rumi task link <id> --kind K --ref R [--url U] [--label L] [--json]\n\
         rumi task file <id> --para inbox|project|area|resource|archive --bucket 名称 [--json]\n\
         rumi task update <id> [--priority N] [--resource KEY ... | --clear-resources] [--depends-on ID ... | --clear-depends-on] [--from 名字]\n\
         rumi task answer <id> [--choice ID] [--text 文本] [--from 名字] [--question-id Q --version V] [--submission-id ID] [--host H --port P --token T]\n\
         rumi task continue <id> [--text 文本] [--from 名字] [--host H --port P --token T]\n\
         rumi task stop|pause|start|resume|delete <id> [--from 名字] [--host H --port P --token T]\n\
         rumi task reassign <id> <bot> [--from 名字] [--host H --port P --token T]\n\
         \n\
         continue 仅向已登记的原执行器会话发送文本（默认「继续」）与上一轮结论，结果回写同卡，不自动续跑；无可用链接时报错。\n\
         pause 可续跑；stop 后不自动续跑，可用 start 显式重启并保留进度；resume 从上次未完成的步骤接着做；delete 可直接删除 planned（待开始），或删除已结束、已暂停、阻塞且没有存活 job 的任务。\n\
         reassign 把排队、暂停、阻塞或失败的任务改派给 rumi、已配置的 bot 或在线设备；进行中的任务须先停止，已完成的不能改派；改派后回到排队，在原任务线程里接着跑。"
    );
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

    #[tokio::test]
    async fn manual_continue_requires_registered_session_not_job_link() {
        let data = crate::test_util::scratch();
        let mut record = task::TaskRecord {
            id: "fictional-card".into(),
            result: "fictional previous conclusion".into(),
            ..Default::default()
        };
        task::save(&data, &record).unwrap();
        let args = vec![
            "continue".into(),
            record.id.clone(),
            "--data".into(),
            data.to_string_lossy().into_owned(),
        ];
        assert_eq!(entry(&args).await, 1);
        assert_eq!(task::list(&data).len(), 1);
        assert!(task::load(&data, &record.id).unwrap().jobs.is_empty());
        record
            .external_links
            .push(rumi_core::protocol::TaskExternalLink {
                kind: "llm".into(),
                r#ref: "fictional-job".into(),
                open: "rumi task show fictional-job".into(),
                label: "LLM 续看".into(),
            });
        assert_eq!(
            continue_request(&record, Some("fictional input")).unwrap().kind,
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
        std::fs::remove_dir_all(data).unwrap();
    }

    fn scratch() -> std::path::PathBuf {
        crate::test_util::scratch()
    }

    #[tokio::test]
    async fn link_command_persists_and_board_json_groups_rows() {
        let data = scratch();
        let mut running = task::TaskRecord {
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
            entry(&[
                "--data".into(),
                data.display().to_string(),
                "link".into(),
                "fiction-running".into(),
                "--kind".into(),
                "pr".into(),
                "--ref".into(),
                "42".into(),
                "--url".into(),
                "https://github.com/example/repo/pull/42".into(),
                "--label".into(),
                "PR-42".into(),
            ])
            .await,
            0
        );
        running = task::load(&data, "fiction-running").unwrap();
        assert_eq!(running.external_links.len(), 1);
        assert_eq!(running.external_links[0].kind, "pr");
        assert!(render_record(Path::new("/tmp"), &running).contains("PR-42"));
        assert_eq!(
            entry(&[
                "--data".into(),
                data.display().to_string(),
                "--json".into(),
                "board".into(),
                "--done".into(),
                "1".into(),
            ])
            .await,
            0
        );
        std::fs::remove_dir_all(data).unwrap();
    }
}
