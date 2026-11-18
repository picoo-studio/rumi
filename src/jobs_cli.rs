//! `rumi jobs` / `rumi log`：列出或查看数据目录里的派发。

use std::path::PathBuf;

use crate::jobs::{self, Found, JobQuery, JobRecord};

const DEFAULT_LIMIT: usize = 20;

pub(crate) async fn cancel(args: &[String]) -> i32 {
    match cancel_job(args).await {
        Ok(id) => {
            println!("job {id} 已停止");
            0
        }
        Err(message) => {
            eprintln!("rumi jobs cancel: {message}");
            1
        }
    }
}

async fn cancel_job(args: &[String]) -> Result<String, String> {
    use crate::protocol::{ClientMsg, ServerMsg};
    use rumi_core::client::Client;
    use std::time::Duration;

    let mut host = "127.0.0.1".to_string();
    let mut port = 8787;
    let mut token = String::new();
    let mut from = None;
    let mut data = None;
    let mut id = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--host" => host = next(&mut it, "--host")?,
            "--port" => {
                port = next(&mut it, "--port")?.parse().map_err(|_| "端口不对")?;
            }
            "--token" => token = next(&mut it, "--token")?,
            "--from" => from = Some(next(&mut it, "--from")?),
            "--data" => data = Some(next(&mut it, "--data")?),
            other if other.starts_with('-') => return Err(format!("未知参数 {other}")),
            other if id.is_none() => id = Some(other.to_string()),
            _ => return Err("只能取消一条".into()),
        }
    }
    let id = id.ok_or("缺少 ID")?;
    let data = crate::cli::data_dir(data.as_deref());
    let row = match jobs::find(&data, &id) {
        Found::One(row) => row,
        Found::None => return Err(format!("没有这条：{id}")),
        Found::Many(_) => return Err("有多条，写完整 id".into()),
    };
    let from = from.unwrap_or(row.from);
    if from.trim().is_empty() {
        return Err("缺少 --from（找不到 job 发起人）".into());
    }
    // 整个连接与回执共用期限；不启动或替换 hub。
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut client = Client::connect_silent(&host, port, &token)
            .await
            .map_err(|error| error.to_string())?;
        match client.recv().await {
            Some(Ok(ServerMsg::Ok { .. })) => {}
            Some(Ok(ServerMsg::Err { message })) => return Err(message),
            _ => return Err("登录没有回应".into()),
        }
        client
            .send(ClientMsg::JobCancel {
                id: row.id.clone(),
                from: Some(from),
            })
            .await
            .map_err(|error| error.to_string())?;
        loop {
            match client.recv().await {
                Some(Ok(ServerMsg::Sys { text, .. }))
                    if text == format!("job {} 已停止", row.id) =>
                {
                    return Ok(row.id);
                }
                Some(Ok(ServerMsg::Err { message })) => return Err(message),
                Some(Ok(_)) => {}
                Some(Err(error)) => return Err(error.to_string()),
                None => return Err("hub 连接已关闭".into()),
            }
        }
    })
    .await
    .map_err(|_| "hub 取消请求超时；请先查询 job 状态再重试".to_string())?
}

pub(crate) fn entry(args: &[String]) -> i32 {
    match parse(args) {
        Ok(Action::Help) => {
            print_help();
            0
        }
        Ok(Action::List { data, limit }) => list(&data, limit),
        Ok(Action::Show { data, id }) => show(&data, &id),
        Err(message) => {
            eprintln!("rumi jobs: {message}");
            2
        }
    }
}

enum Action {
    Help,
    List { data: PathBuf, limit: usize },
    Show { data: PathBuf, id: String },
}

fn parse(args: &[String]) -> Result<Action, String> {
    let mut data = None;
    let mut limit = DEFAULT_LIMIT;
    let mut help = false;
    let mut id = None;
    let mut list = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-h" | "--help" => help = true,
            "--data" => {
                data = Some(next(&mut it, "--data")?);
            }
            "--limit" => {
                let raw = next(&mut it, "--limit")?;
                limit = raw.parse().map_err(|_| "条数不对".to_string())?;
                if limit == 0 {
                    return Err("条数至少 1".into());
                }
            }
            "list" => list = true,
            "show" => {
                if id.is_some() {
                    return Err("只能看一条".into());
                }
                id = Some(next(&mut it, "ID")?);
            }
            other if other.starts_with('-') => return Err(format!("未知参数 {other}")),
            other => {
                if id.is_some() {
                    return Err("只能看一条".into());
                }
                id = Some(other.to_string());
            }
        }
    }
    if help {
        return Ok(Action::Help);
    }
    if list && id.is_some() {
        return Err("列出和指定 id 不能一起用".into());
    }
    let data = crate::cli::data_dir(data.as_deref());
    if let Some(id) = id {
        if id.is_empty() {
            return Err("缺少 ID".into());
        }
        return Ok(Action::Show { data, id });
    }
    Ok(Action::List { data, limit })
}

fn next<'a>(it: &mut impl Iterator<Item = &'a String>, flag: &str) -> Result<String, String> {
    it.next()
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| format!("缺少 {flag}"))
}

fn list(data: &std::path::Path, limit: usize) -> i32 {
    let rows = jobs::query(data, &JobQuery { id: None, limit });
    if rows.is_empty() {
        println!("还没有派发记录。");
        return 0;
    }
    print!("{}", render_list(&rows));
    0
}

fn show(data: &std::path::Path, id: &str) -> i32 {
    match jobs::find(data, id) {
        Found::One(row) => {
            print!("{}", render_show(&row));
            0
        }
        Found::None => {
            eprintln!("没有这条：{id}");
            1
        }
        Found::Many(rows) => {
            eprintln!("有多条，写完整 id：");
            for row in rows.iter().take(DEFAULT_LIMIT) {
                eprintln!("{}", row.id);
            }
            if rows.len() > DEFAULT_LIMIT {
                eprintln!("还有 {} 条", rows.len() - DEFAULT_LIMIT);
            }
            2
        }
    }
}

pub(crate) fn render_list(rows: &[JobRecord]) -> String {
    let mut out = String::from("id  来源  runner  类型  阶段  时间  摘要\n");
    for row in rows {
        out.push_str(&row.id);
        out.push_str("  ");
        out.push_str(show_field(&row.from));
        out.push_str("  ");
        out.push_str(show_field(&row.runner));
        out.push_str("  ");
        out.push_str(show_field(&row.kind));
        out.push_str("  ");
        out.push_str(show_field(&row.phase));
        if row.phase == "queued" && row.result.contains("等待设备 ") {
            out.push_str("（");
            out.push_str(&row.result);
            out.push('）');
        }
        out.push_str("  ");
        out.push_str(&jobs::format_short(row.updated_ms));
        out.push_str("  ");
        out.push_str(show_field(&row.snippet));
        out.push('\n');
    }
    out
}

pub(crate) fn render_show(row: &JobRecord) -> String {
    let mut out = String::new();
    field(&mut out, "id", &row.id);
    field(&mut out, "来源", &row.from);
    field(&mut out, "runner", &row.runner);
    field(&mut out, "类型", show_field(&row.kind));
    field(&mut out, "阶段", &row.phase);
    let summary = if row.task.is_empty() {
        row.snippet.as_str()
    } else {
        row.task.as_str()
    };
    field(&mut out, "摘要", summary);
    if !row.result.is_empty() && row.result != summary {
        field(&mut out, "结果", &row.result);
    }
    if !row.parent.is_empty() {
        field(&mut out, "上游", &row.parent);
    }
    if row.iter > 0 {
        field(&mut out, "迭代", &row.iter.to_string());
    }
    field(&mut out, "开始", &jobs::format_ts(row.created_ms));
    field(&mut out, "更新", &jobs::format_ts(row.updated_ms));
    out
}

fn field(out: &mut String, key: &str, value: &str) {
    out.push_str(key);
    out.push_str("  ");
    out.push_str(value);
    out.push('\n');
}

fn show_field(value: &str) -> &str {
    if value.is_empty() {
        "-"
    } else {
        value
    }
}

fn print_help() {
    println!(
        "\
rumi jobs — 查出派发过的任务

  rumi jobs                 最近 {DEFAULT_LIMIT} 条
  rumi jobs --limit N       改条数
  rumi jobs ID              看一条。id 可以只写开头，只要能对上唯一一条
  rumi jobs cancel ID       取消单条 job，保留原记录（支持 --host/--port/--token/--from）
  rumi jobs --data DIR      数据目录，默认 ~/.rumi，也可用 RUMI_DATA
  rumi log                  和 rumi jobs 一样

一行是 id、来源、runner、类型、阶段、时间、摘要。
task 是需要继续跟进的任务；房间有新消息时优先重评该发送者的未完成 task。
阶段有 queued、inflight、done、error、cleared，闭环还有 continue、handoff、accepted、blocked。
记录在数据目录的 log/jobs，追加写。不改 log/chat，不改 hist.json。
continue 是同一条链的下一棒，handoff 是交给另一个 agent。accepted 是验收，blocked 是卡住等人。
旧的 hist.json 里如果还有终态，没有索引的那些也能列出来。"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::{persist, JobRecord};

    use crate::test_util::scratch;

    #[test]
    fn show_finds_merge_snapshot_without_dispatch_index() {
        let data = scratch();
        crate::jobs::task::save(
            &data,
            &crate::jobs::task::TaskRecord {
                id: "merge-fiction-alpha".into(),
                goal: "fiction goal".into(),
                runner: "fiction-worker".into(),
                scope: "room".into(),
                source: crate::jobs::task::TaskSource {
                    from: "fiction-owner".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();
        let listed = jobs::query(
            &data,
            &JobQuery {
                id: None,
                limit: 20,
            },
        );
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "merge-fiction-alpha");
        assert_eq!(show(&data, &listed[0].id), 0);
        assert!(matches!(
            jobs::find(&data, "merge-fiction"),
            Found::One(row) if row == listed[0]
        ));
        persist(
            &data,
            "merge-fiction-alpha",
            "fiction-owner",
            "fiction-worker",
            "done",
            "indexed goal",
            "indexed result",
            10,
        );
        assert!(matches!(
            jobs::find(&data, "merge-fiction-alpha"),
            Found::One(row) if row.phase == "done" && row.task == "indexed goal"
        ));
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn list_and_show_read_the_data_dir() {
        let dir = scratch();
        std::fs::create_dir_all(dir.join("log")).unwrap();
        std::fs::write(dir.join("log/chat"), "stay\n").unwrap();
        persist(
            &dir,
            "ab-1",
            "Grok Bot",
            "mac",
            "done",
            "修一下登录",
            "改好了",
            1_700_000_000_000,
        );
        persist(
            &dir,
            "ab-2",
            "Ada",
            "mac",
            "error",
            "另一条",
            "失败",
            1_700_000_100_000,
        );
        let data = dir.display().to_string();
        assert_eq!(
            entry(&["--data".into(), data.clone(), "--limit".into(), "1".into()]),
            0
        );
        assert_eq!(entry(&["--data".into(), data.clone(), "ab-1".into()]), 0);
        assert_eq!(entry(&["--data".into(), data.clone(), "cd".into()]), 1);
        assert_eq!(entry(&["--data".into(), data.clone(), "ab".into()]), 2);
        assert_eq!(entry(&["--limit".into(), "0".into()]), 2);
        assert_eq!(entry(&["--help".into()]), 0);
        let listed = jobs::query(&dir, &JobQuery { id: None, limit: 1 });
        let text = render_list(&listed);
        assert!(text.contains("ab-2"), "{text}");
        assert!(text.contains("另一条"), "{text}");
        assert!(text.contains("来源"), "{text}");
        let shown = render_show(&JobRecord {
            submission_id: String::new(),
            id: "ab-1".into(),
            from: "Grok Bot".into(),
            runner: "mac".into(),
            phase: "done".into(),
            snippet: "修一下登录".into(),
            task: "修一下登录".into(),
            result: "改好了".into(),
            created_ms: 1_700_000_000_000,
            updated_ms: 1_700_000_000_500,
            parent: "aa-0".into(),
            iter: 2,
            kind: "task".into(),
            scope: "room".into(),
        });
        assert!(shown.contains("来源  Grok Bot"), "{shown}");
        assert!(shown.contains("runner  mac"), "{shown}");
        assert!(shown.contains("类型  task"), "{shown}");
        assert!(shown.contains("阶段  done"), "{shown}");
        assert!(shown.contains("摘要  修一下登录"), "{shown}");
        assert!(shown.contains("结果  改好了"), "{shown}");
        assert!(shown.contains("开始  "), "{shown}");
        assert!(shown.contains("更新  "), "{shown}");
        assert!(shown.contains("上游  aa-0"), "{shown}");
        assert!(shown.contains("迭代  2"), "{shown}");
        assert_eq!(
            std::fs::read_to_string(dir.join("log/chat")).unwrap(),
            "stay\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
