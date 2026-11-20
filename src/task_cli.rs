//! `rumi task`：列出 / 查看任务记录，停止 / 暂停 / 启动 / 续跑。
//!
//! list / show 共享只读事件投影；控制动作走 hub（静默连接 + `TaskControl{from}`），不改进程。

use std::path::Path;
use std::time::Duration;

use rumi_core::client::Client;

use crate::jobs::task::{self, StepStatus};
use crate::protocol::{ClientMsg, ServerMsg, TaskAction};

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
    para: Option<crate::jobs::filing::Para>,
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
                opts.para = Some(crate::jobs::filing::Para::parse(&v)?);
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
            match task::file_manually(&data, id, para, bucket) {
                Ok(()) => show(&data, id, opts.json),
                Err(error) => fail(error),
            }
        }
        ["answer", id] => answer(&data, &opts, id).await,
        ["continue", id] => continue_task(&data, &opts, id).await,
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

fn list(data: &Path, limit: usize, json: bool, para: Option<crate::jobs::filing::Para>) -> i32 {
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
        println!("{}", render_list_record(&rec));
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

pub(crate) fn render_list_record(rec: &task::TaskRecord) -> String {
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
    format!(
        "{}  {:<9} {} {} {}{}  {}",
        rec.id,
        crate::jobs::control::effective(rec.status.as_str(), &rec.result, Some(rec)),
        crate::jobs::task::tier_from_priority(rec.priority).code(),
        execution_label(rec),
        crate::jobs::context::badge(crate::jobs::context::measured_bytes(rec)),
        progress,
        rec.title
    )
}

fn execution_label(rec: &task::TaskRecord) -> String {
    if let Some((_, device, agent)) = crate::protocol::device_agent_parts(&rec.runner) {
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

fn progress_status(rec: &task::TaskRecord) -> String {
    match rec.progress_status.as_str() {
        "running" => "在跑".into(),
        "need_answer" => "等回答".into(),
        "done" => "完成".into(),
        "failed" => "失败".into(),
        _ => rec.status.as_str().to_string(),
    }
}

pub(crate) fn render_record(rec: &task::TaskRecord) -> String {
    let mut out = format!(
        "任务 {}  [{}]\n优先级：{}（{}）\n上下文：{}\n资源：{}\n目标：{}\n",
        rec.id,
        crate::jobs::control::effective(rec.status.as_str(), &rec.result, Some(rec)),
        crate::jobs::task::tier_from_priority(rec.priority).code(),
        crate::jobs::task::tier_from_priority(rec.priority).note(),
        crate::jobs::context::badge(crate::jobs::context::measured_bytes(rec)),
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
    if !rec.execution_device.is_empty() {
        out.push_str(&format!("执行者：{}\n", execution_label(rec)));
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
                crate::jobs::control::mark(s.status),
                s.n,
                s.title,
                s.agent,
                crate::jobs::step_summary::outcome(s.status)
            ));
            for line in crate::jobs::step_summary::normalize(&s.summary, s.status).lines() {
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
    if !rec.progress_status.is_empty() {
        out.push_str(&format!("进度状态：{}\n", progress_status(rec)));
    }
    if !rec.progress_headline.is_empty() {
        out.push_str(&format!("现状：{}\n", rec.progress_headline.trim()));
    }
    if !rec.progress_conclusion.is_empty() {
        out.push_str(&format!("执行器结论：{}\n", rec.progress_conclusion.trim()));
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
        "来源 {} · {} · jobs {}（rumi jobs show <id>）\n",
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
        serde_json::json!(crate::jobs::context::measured_bytes(rec)),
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
    let Some(rec) = task::projected(data, id) else {
        return fail(format!("没有任务 {id}（旧任务用 rumi jobs show）"));
    };
    if json {
        return print_json(&record_json(&rec));
    }
    print!("{}", render_record(&rec));
    for line in task::read_log(data, id)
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
struct BoardRow {
    id: String,
    title: String,
    executor: String,
    status: String,
    headline: String,
    conclusion: String,
    summary: String,
    links: Vec<crate::protocol::TaskExternalLink>,
}

#[derive(serde::Serialize, Default)]
struct Board {
    need_answer: Vec<BoardRow>,
    running: Vec<BoardRow>,
    pending_acceptance: Vec<BoardRow>,
    done: Vec<BoardRow>,
}

fn board_row(record: &task::TaskRecord) -> BoardRow {
    let headline = if !record.progress_headline.trim().is_empty() {
        crate::agent::copilot::one_line(record.progress_headline.trim())
    } else {
        String::new()
    };
    let conclusion = if !record.progress_conclusion.trim().is_empty() {
        crate::agent::copilot::one_line(record.progress_conclusion.trim())
    } else {
        String::new()
    };
    let summary = if !conclusion.is_empty() {
        conclusion.clone()
    } else if !headline.is_empty() {
        headline.clone()
    } else if !record.result.trim().is_empty() {
        crate::agent::copilot::one_line(record.result.trim())
    } else {
        record.status.as_str().to_string()
    };
    BoardRow {
        id: record.id.clone(),
        title: crate::agent::copilot::one_line(record.title.trim()),
        executor: execution_label(record),
        status: progress_status(record),
        headline,
        conclusion,
        summary,
        links: record.external_links.clone(),
    }
}

fn board(data: &Path, done_limit: usize, json: bool) -> i32 {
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

fn link(data: &Path, id: &str, opts: &Opts) -> i32 {
    let Some(kind) = opts.link_kind.as_ref() else {
        return fail("link 需要 --kind");
    };
    let Some(reference) = opts.link_ref.as_ref() else {
        return fail("link 需要 --ref");
    };
    let link = crate::protocol::TaskExternalLink {
        kind: kind.clone(),
        r#ref: reference.clone(),
        open: sanitize_open(
            opts.link_url
                .clone()
                .unwrap_or_else(|| format!("rumi task show {id}")),
        ),
        label: opts
            .link_label
            .clone()
            .unwrap_or_else(|| format!("{}:{}", kind, reference)),
    };
    match task::add_external_link(data, id, link) {
        Ok(()) => show(data, id, opts.json),
        Err(error) => fail(error),
    }
}

fn sanitize_open(open: String) -> String {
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
    pub(crate) fn prompt(&self) -> String {
        format!(
            "上一轮结论：\n{}\n\n用户这句：\n{}",
            self.previous, self.text
        )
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
                    "copilot" => link.open == format!("copilot --resume {id}"),
                    "aide" => !id.contains("://"),
                    _ => false,
                }
        })
        .ok_or("任务没有可用的执行器会话外部链接；未新建会话或任务")?;
    let text = text.unwrap_or("继续").trim();
    if text.is_empty() {
        return Err("继续文本不能为空".into());
    }
    Ok(ContinueRequest {
        task_id: record.id.clone(),
        kind: link.kind.clone(),
        session_id: link.r#ref.clone(),
        open: link.open.clone(),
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
    let Some(record) = task::load(data, id) else {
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
    if let Err(error) = client.send(continue_message(id, from, &request.text)).await {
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

async fn control(data: &Path, opts: &Opts, id: &str, action: Option<TaskAction>) -> i32 {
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
        .or_else(|| task::load(data, id).map(|r| r.source.from))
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
            id: id.into(),
            action,
            from: Some(from),
        },
        None => ClientMsg::TaskUpdate {
            id: id.into(),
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
    let record = task::load(data, id);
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
        .is_some_and(|owner| !crate::jobs::control::same_requester_identity(owner, &from))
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
    let answer = crate::protocol::TaskAnswer {
        task_id: id.into(),
        question_id,
        version,
        submission_id: opts
            .submission_id
            .clone()
            .unwrap_or_else(|| format!("cli-answer:{}", crate::protocol::nid())),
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
         \n\
         continue 仅向已登记的原执行器会话发送文本（默认「继续」）与上一轮结论，结果回写同卡，不自动续跑；无可用链接时报错。\n\
         pause 可续跑；stop 后不自动续跑，可用 start 显式重启并保留进度；resume 从上次未完成的步骤接着做；delete 可直接删除 planned（待开始），或删除已结束、已暂停、阻塞且没有存活 job 的任务。"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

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
            .push(crate::protocol::TaskExternalLink {
                kind: "copilot".into(),
                r#ref: "fictional-job".into(),
                open: "rumi jobs show fictional-job".into(),
                label: "Copilot 续看".into(),
            });
        assert!(continue_request(&record, Some("fictional input")).is_err());
        for kind in ["copilot", "aide"] {
            record
                .external_links
                .push(crate::protocol::TaskExternalLink {
                    kind: kind.into(),
                    r#ref: "fictional-session".into(),
                    open: if kind == "copilot" {
                        "copilot --resume fictional-session".into()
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
        std::env::temp_dir().join(format!("rumi-task-cli-{}", crate::protocol::nid()))
    }

    #[tokio::test]
    async fn para_cli_manual_filing_filter_and_invalid_flags() {
        let data = scratch();
        let mut rec = task::TaskRecord {
            id: "fictional-cli-inbox".into(),
            status: task::TaskStatus::Done,
            ..Default::default()
        };
        task::save(&data, &rec).unwrap();
        rec.id = "fictional-cli-project".into();
        rec.project = "fictional-project".into();
        task::save(&data, &rec).unwrap();
        let args = |words: &[&str]| {
            let mut args: Vec<String> = words.iter().map(|word| (*word).into()).collect();
            args.extend(["--data".into(), data.to_string_lossy().into()]);
            args
        };
        assert_eq!(
            entry(&args(&[
                "list", "--para", "inbox", "--limit", "1", "--json"
            ]))
            .await,
            0
        );
        assert_eq!(
            entry(&args(&[
                "file",
                "fictional-cli-inbox",
                "--para",
                "area",
                "--bucket",
                "fictional-ops",
                "--json"
            ]))
            .await,
            0
        );
        let filed = task::load(&data, "fictional-cli-inbox").unwrap();
        assert_eq!(record_json(&filed)["filing"]["source"], "manual");
        assert_eq!(record_json(&filed)["filing"]["bucket"], "fictional-ops");
        assert!(render_record(&filed).contains("PARA：area"));
        assert_eq!(entry(&args(&["list", "--para", "unknown"])).await, 1);
        assert_eq!(
            entry(&args(&["file", "fictional-cli-inbox", "--para", "area"])).await,
            1
        );
        assert_eq!(
            entry(&args(&[
                "file",
                "fictional-cli-inbox",
                "--para",
                "area",
                "--bucket",
                ""
            ]))
            .await,
            1
        );
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn execution_device_is_shown_from_record_without_guessing_runner() {
        let mut rec = task::TaskRecord {
            runner: "fiction-worker".into(),
            execution_device: "mist-island".into(),
            ..Default::default()
        };
        assert_eq!(execution_label(&rec), "fiction-worker@mist-island");
        assert!(render_record(&rec).contains("执行者：fiction-worker@mist-island"));
        rec.execution_device.clear();
        assert_eq!(execution_label(&rec), "fiction-worker");
        assert!(!render_record(&rec).contains("执行者："));
    }

    #[test]
    fn context_json_exposes_static_bytes_for_unexecuted_tasks() {
        let mut rec = task::TaskRecord {
            id: "fiction-orchid".into(),
            goal: "虚构目标".into(),
            ..Default::default()
        };
        let bytes = crate::jobs::context::measured_bytes(&rec);
        assert_eq!(bytes, "虚构目标".len() as u64);
        let expected = crate::jobs::context::badge(bytes);
        let json = record_json(&rec);
        assert_eq!(json["context_bytes"].as_u64(), Some(bytes));
        assert!(json.get("context_base").is_none());
        assert!(render_list_record(&rec).contains(&expected));
        assert!(render_record(&rec).contains(&expected));
        rec.status = task::TaskStatus::Done;
        assert_eq!(record_json(&rec)["context_bytes"].as_u64(), Some(bytes));
        assert!(render_list_record(&rec).contains(&expected));
        assert!(render_record(&rec).contains(&expected));
    }

    #[test]
    fn render_uses_events_when_steps_are_empty() {
        let rec = task::TaskRecord {
            events: vec![task::TaskStep {
                n: 1,
                title: "执行命令 cargo test".into(),
                status: StepStatus::Running,
                ..Default::default()
            }],
            ..Default::default()
        };
        let listed = render_list_record(&rec);
        assert!(listed.contains(" 0/1"));
        let detail = render_record(&rec);
        assert!(detail.contains("步骤 0/1"));
        assert!(detail.contains("执行命令 cargo test"));
    }

    #[test]
    fn render_shows_commit_fields_for_task_show() {
        let rec = task::TaskRecord {
            commit_sha: "12e20ca73e9087eda08ea9beca1785ba84135558".into(),
            commit_files: vec!["src/a.rs".into(), "src/b.rs".into()],
            commit_message: "1a1c94b3256-8 fix: 验收通过".into(),
            ..Default::default()
        };
        let detail = render_record(&rec);
        assert!(detail.contains("提交 SHA：12e20ca73e9087eda08ea9beca1785ba84135558"));
        assert!(detail.contains("提交文件：src/a.rs, src/b.rs"));
        assert!(detail.contains("提交信息：1a1c94b3256-8 fix: 验收通过"));
    }

    #[test]
    fn render_shows_progress_brief_fields_for_task_show() {
        let rec = task::TaskRecord {
            progress_status: "need_answer".into(),
            progress_headline: "AIDE 会话 fictional-session 等待回答".into(),
            progress_conclusion: "待确认".into(),
            ..Default::default()
        };
        let detail = render_record(&rec);
        assert!(detail.contains("进度状态：等回答"));
        assert!(detail.contains("现状：AIDE 会话 fictional-session 等待回答"));
        assert!(detail.contains("执行器结论：待确认"));
    }

    #[test]
    fn board_row_prefers_progress_brief_over_task_result() {
        let rec = task::TaskRecord {
            id: "fiction-progress".into(),
            title: "fiction title".into(),
            status: task::TaskStatus::Running,
            progress_status: "done".into(),
            progress_headline: "AIDE 会话 fictional-session 已返回有效回复".into(),
            progress_conclusion: "虚构结论".into(),
            result: "不应覆盖".into(),
            ..Default::default()
        };
        let row = board_row(&rec);
        assert_eq!(row.status, "完成");
        assert_eq!(row.headline, "AIDE 会话 fictional-session 已返回有效回复");
        assert_eq!(row.conclusion, "虚构结论");
        assert_eq!(row.summary, "虚构结论");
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
        assert!(render_record(&running).contains("PR-42"));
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

    fn seed_blocked_task(data: &Path) {
        crate::jobs::persist(
            data,
            "q-fiction-1",
            "alice",
            "fiction-worker",
            "blocked",
            "待确认",
            "请选择范围",
            crate::protocol::now_ms(),
        );
        let mut rec = task::TaskRecord {
            id: "task-fiction-1".into(),
            title: "虚构确认任务".into(),
            goal: "确认并继续".into(),
            status: task::TaskStatus::Blocked,
            runner: "fiction-worker".into(),
            source: task::TaskSource {
                from: "alice".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        rec.confirmation = Some(crate::protocol::TaskConfirmation {
            withdrawn: false,
            step: 0,
            question: crate::protocol::TaskQuestion {
                id: "q-fiction-1".into(),
                version: "v-fiction-1".into(),
                allow_input: true,
                options: vec![crate::protocol::TaskOption {
                    id: "local".into(),
                    label: "仅本地".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            answer: None,
        });
        task::save(data, &rec).unwrap();
    }

    #[tokio::test]
    async fn answer_happy_path_uses_task_answer_message() {
        let data = scratch();
        seed_blocked_task(&data);
        let hub = crate::hub::start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        let code = entry(&[
            "--data".into(),
            data.display().to_string(),
            "--host".into(),
            "127.0.0.1".into(),
            "--port".into(),
            hub.addr.port().to_string(),
            "answer".into(),
            "task-fiction-1".into(),
            "--choice".into(),
            "local".into(),
        ])
        .await;
        assert_eq!(code, 0);
        let rec = task::load(&data, "task-fiction-1").unwrap();
        let answer = rec.confirmation.unwrap().answer.unwrap();
        assert_eq!(answer.choice.as_deref(), Some("local"));
        assert!(answer.submission_id.starts_with("cli-answer:"));
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn answer_rejects_non_owner_from_cli() {
        let data = scratch();
        seed_blocked_task(&data);
        let hub = crate::hub::start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        let code = entry(&[
            "--data".into(),
            data.display().to_string(),
            "--host".into(),
            "127.0.0.1".into(),
            "--port".into(),
            hub.addr.port().to_string(),
            "--from".into(),
            "bob".into(),
            "answer".into(),
            "task-fiction-1".into(),
            "--choice".into(),
            "local".into(),
        ])
        .await;
        assert_eq!(code, 1);
        let rec = task::load(&data, "task-fiction-1").unwrap();
        assert!(rec.confirmation.unwrap().answer.is_none());
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }
}
