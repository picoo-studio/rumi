//! `rumi task`：列出 / 查看任务记录，停止 / 暂停 / 启动 / 续跑。
//!
//! list / show 只读数据目录；控制动作走 hub（静默连接 + `TaskControl{from}`），不改进程。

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
    text: String,
    question_id: Option<String>,
    version: Option<String>,
    submission_id: Option<String>,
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
        text: String::new(),
        question_id: None,
        version: None,
        submission_id: None,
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
            "--from" => val("--from").map(|v| opts.from = Some(v)),
            "--choice" => val("--choice").map(|v| opts.choice = Some(v)),
            "--text" => val("--text").map(|v| opts.text = v),
            "--question-id" => val("--question-id").map(|v| opts.question_id = Some(v)),
            "--version" => val("--version").map(|v| opts.version = Some(v)),
            "--submission-id" => val("--submission-id").map(|v| opts.submission_id = Some(v)),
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
        [] | ["list"] => list(&data, opts.limit),
        ["show", id] => show(&data, id),
        ["answer", id] => answer(&data, &opts, id).await,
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

fn list(data: &Path, limit: usize) -> i32 {
    let mut recs = task::list(data);
    let merged = task::merged_ids(data);
    recs.retain(|record| !merged.contains(&record.id));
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
    if recs.is_empty() {
        println!("没有任务记录");
        return 0;
    }
    for rec in recs.into_iter().take(limit.max(1)) {
        let progress = if rec.steps.is_empty() {
            String::new()
        } else {
            let done = rec
                .steps
                .iter()
                .filter(|s| s.status == StepStatus::Done)
                .count();
            format!(" {done}/{}", rec.steps.len())
        };
        println!(
            "{}  {:<9} {} {}{}  {}",
            rec.id,
            crate::jobs::control::effective(rec.status.as_str(), &rec.result, Some(&rec)),
            crate::jobs::task::tier_from_priority(rec.priority).code(),
            rec.runner,
            progress,
            rec.title
        );
    }
    0
}

pub(crate) fn render_record(rec: &task::TaskRecord) -> String {
    let mut out = format!(
        "任务 {}  [{}]\n优先级：{}（{}）\n资源：{}\n目标：{}\n",
        rec.id,
        crate::jobs::control::effective(rec.status.as_str(), &rec.result, Some(rec)),
        crate::jobs::task::tier_from_priority(rec.priority).code(),
        crate::jobs::task::tier_from_priority(rec.priority).note(),
        rec.resources.join(", "),
        rec.goal.trim()
    );
    if !rec.depends_on.is_empty() {
        out.push_str(&format!("依赖：{}\n", rec.depends_on.join(", ")));
    }
    if !rec.scope_note.is_empty() {
        out.push_str(&format!("范围：{}\n", rec.scope_note));
    }
    if !rec.no_go.is_empty() {
        out.push_str(&format!("范围与禁区：{}\n", rec.no_go.join("；")));
    }
    if !rec.steps.is_empty() {
        let done = rec
            .steps
            .iter()
            .filter(|s| s.status == StepStatus::Done)
            .count();
        out.push_str(&format!("步骤 {done}/{}\n", rec.steps.len()));
        for s in &rec.steps {
            out.push_str(&format!(
                "  {} {}. {}  {}\n",
                crate::jobs::control::mark(s.status),
                s.n,
                s.title,
                s.agent
            ));
        }
    }
    if !rec.acceptance.is_empty() {
        out.push_str(&format!("验收：{}\n", rec.acceptance.join("；")));
    }
    if !rec.result.is_empty() {
        out.push_str(&format!("结果：{}\n", rec.result.trim()));
    }
    out.push_str(&format!(
        "来源 {} · {} · jobs {}（rumi jobs show <id>）\n",
        rec.source.kind.as_str(),
        rec.source.from,
        rec.jobs.join(" ")
    ));
    out
}

fn show(data: &Path, id: &str) -> i32 {
    let Some(rec) = task::load(data, id) else {
        return fail(format!("没有任务 {id}（旧任务用 rumi jobs show）"));
    };
    print!("{}", render_record(&rec));
    for line in task::read_log(data, id).iter().rev().take(10).rev() {
        println!(
            "  · {} {}",
            line["event"].as_str().unwrap_or(""),
            line["note"].as_str().unwrap_or("")
        );
    }
    0
}

async fn control(data: &Path, opts: &Opts, id: &str, action: Option<TaskAction>) -> i32 {
    if action.is_none()
        && opts.priority.is_none()
        && opts.resources.is_none()
        && opts.depends_on.is_none()
    {
        return fail("update 需要 --priority、--resource / --clear-resources 或 --depends-on / --clear-depends-on");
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
    let Some(from) = opts.from.as_ref().filter(|from| !from.trim().is_empty()) else {
        return fail("answer 需要 --from（原任务提出人）");
    };
    let confirmation = task::load(data, id).and_then(|rec| rec.confirmation);
    let question_id = opts
        .question_id
        .clone()
        .or_else(|| confirmation.as_ref().map(|c| c.question.id.clone()));
    let version = opts
        .version
        .clone()
        .or_else(|| confirmation.as_ref().map(|c| c.question.version.clone()));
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
            .unwrap_or_else(crate::protocol::nid),
        choice: opts.choice.clone(),
        text: opts.text.clone(),
    };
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
        .send(ClientMsg::TaskAnswer {
            answer: answer.clone(),
            from: Some(from.clone()),
        })
        .await
    {
        return fail(error);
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
                    println!("任务 {id} 回答已接收（{}）", answer.submission_id);
                    0
                } else {
                    fail(error.unwrap_or_else(|| "回答被拒绝".into()))
                };
            }
            Ok(Some(Ok(ServerMsg::Err { message }))) => return fail(message),
            Ok(Some(Ok(_))) => continue,
            _ => return fail("hub 没有回答回执"),
        }
    }
}

fn fail(e: impl std::fmt::Display) -> i32 {
    eprintln!("rumi task: {e}");
    1
}

fn print_help() {
    println!(
        "rumi task [list] [--limit N]\n\
         rumi task show <id>\n\
         rumi task answer <id> --from 名字 [--choice ID] [--text 文本] [--question-id Q --version V] [--submission-id ID] [--host H --port P --token T]\n\
         rumi task update <id> [--priority N] [--resource KEY ... | --clear-resources] [--depends-on ID ... | --clear-depends-on] [--from 名字]\n\
         rumi task stop|pause|start|resume|delete <id> [--from 名字] [--host H --port P --token T]\n\
         \n\
         pause 可续跑；stop 后不自动续跑，可用 start 显式重启并保留进度；resume 从上次未完成的步骤接着做；delete 只删已结束或已暂停的任务。"
    );
}
