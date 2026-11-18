//! `rumi cron`：列出 / 查看 / 更新定时任务，立即运行 / 试跑 / 暂停 / 恢复 / 删除 / 放行。
//!
//! list / show 只读 `log/cron/`；更新将 JSON 局部合并后走 `CronSave`，
//! 其余控制走 `CronControl{from}`（静默连接），不改进程。

use std::path::Path;
use std::time::Duration;

use rumi_core::client::Client;

use crate::jobs::archive_clean;
use crate::jobs::cron::{self, CronDef};
use crate::protocol::{ClientMsg, CronAction, ServerMsg};

const WAIT: Duration = Duration::from_secs(10);

pub(crate) struct Opts {
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) token: String,
    data: Option<String>,
    pub(crate) from: Option<String>,
}

pub(crate) async fn entry(args: &[String]) -> i32 {
    let mut opts = Opts {
        host: "127.0.0.1".into(),
        port: 8787,
        token: String::new(),
        data: None,
        from: None,
    };
    let mut words = Vec::new();
    let mut json = None;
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
            "--json" => val("--json").map(|v| json = Some(v)),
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
    let log = data.join("log");
    if json.is_some()
        && !matches!(
            words.first().map(String::as_str),
            Some("update") | Some("create")
        )
    {
        return fail("--json 只用于 create 或 update");
    }
    match words
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        [] | ["list"] => list(&log),
        ["show", id] => show(&log, id),
        ["create"] => {
            let Some(path) = json else {
                return fail("create 缺少 --json 文件路径");
            };
            let text = match std::fs::read_to_string(&path) {
                Ok(text) => text,
                Err(e) => return fail(format!("读取定义失败：{e}")),
            };
            let parsed: CronDef = match serde_json::from_str(&text) {
                Ok(def) => def,
                Err(e) => return fail(format!("定义 JSON 格式不对：{e}")),
            };
            let from = opts
                .from
                .clone()
                .or_else(|| {
                    let name = parsed.created_by.from.clone();
                    (!name.trim().is_empty()).then_some(name)
                })
                .filter(|name| !name.trim().is_empty());
            let Some(from) = from else {
                return fail("缺少 --from（以谁的名义创建）");
            };
            let def = match serde_json::to_string(&parsed) {
                Ok(json) => json,
                Err(e) => return fail(e),
            };
            request(
                &opts,
                ClientMsg::CronSave {
                    def,
                    from: Some(from),
                },
            )
            .await
        }
        ["update", id] => {
            let Some(path) = json else {
                return fail("update 缺少 --json 文件路径");
            };
            let def = match update_def(&log, id, Path::new(&path)) {
                Ok(def) => def,
                Err(e) => return fail(e),
            };
            let from = opts
                .from
                .clone()
                .unwrap_or_else(|| def.created_by.from.clone());
            if from.trim().is_empty() {
                return fail("缺少 --from（找不到创建人）");
            }
            let def = match serde_json::to_string(&def) {
                Ok(json) => json,
                Err(e) => return fail(e),
            };
            request(
                &opts,
                ClientMsg::CronSave {
                    def,
                    from: Some(from),
                },
            )
            .await
        }
        ["builtin", name] => builtin(&opts, name).await,
        ["clean", rest @ ..] => clean(&data, &opts, rest).await,
        [verb, id] => {
            let action = match *verb {
                "run" => CronAction::Run,
                "dry" => CronAction::Dry,
                "pause" => CronAction::Pause,
                "resume" => CronAction::Resume,
                "delete" => CronAction::Delete,
                "approve" => CronAction::Approve,
                other => return fail(format!("未知动作 {other}")),
            };
            let from = opts
                .from
                .clone()
                .or_else(|| cron::load(&log, id).map(|d| d.created_by.from))
                .filter(|s| !s.trim().is_empty());
            let Some(from) = from else {
                return fail("缺少 --from（找不到创建人）");
            };
            let msg = ClientMsg::CronControl {
                id: id.to_string(),
                action,
                from: Some(from),
            };
            request(&opts, msg).await
        }
        _ => {
            print_help();
            2
        }
    }
}

/// 对象递归合并并检查键名，数组整体替换。
fn merge_update(target: &mut serde_json::Value, patch: serde_json::Value) -> Result<(), String> {
    if let serde_json::Value::Object(fields) = patch {
        let object = target.as_object_mut().ok_or("更新字段类型不对")?;
        for (key, value) in fields {
            let field = object
                .get_mut(&key)
                .ok_or_else(|| format!("未知更新字段 {key}"))?;
            merge_update(field, value)?;
        }
    } else {
        *target = patch;
    }
    Ok(())
}

fn update_def(log: &Path, id: &str, path: &Path) -> Result<CronDef, String> {
    let old = cron::load(log, id).ok_or_else(|| format!("找不到定时任务 {id}"))?;
    let text = std::fs::read_to_string(path).map_err(|e| format!("读取更新文件失败：{e}"))?;
    let patch: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("更新 JSON 格式不对：{e}"))?;
    let fields = patch.as_object().ok_or("更新 JSON 必须是对象")?;
    if fields.is_empty() {
        return Err("更新 JSON 不能为空对象".into());
    }
    for key in fields.keys() {
        if !matches!(
            key.as_str(),
            "name"
                | "schedule"
                | "tz"
                | "machine"
                | "runner"
                | "card"
                | "on_miss"
                | "on_overlap"
                | "on_fail"
                | "enabled"
                | "dry_run"
                | "confirm_first"
        ) {
            return Err(format!("不可更新字段 {key}"));
        }
    }
    let mut merged = serde_json::to_value(old).map_err(|e| e.to_string())?;
    merge_update(&mut merged, patch)?;
    serde_json::from_value(merged).map_err(|e| format!("更新字段类型不对：{e}"))
}

fn line(def: &CronDef) -> String {
    let next = if def.enabled && def.next_run > 0 {
        crate::jobs::format_ts(def.next_run as u64)
    } else {
        "—".into()
    };
    let state = if def.enabled { "启用" } else { "暂停" };
    format!(
        "{}  {}  {}  {}  下次 {}",
        def.id, state, def.name, def.schedule.human, next
    )
}

fn list(log: &Path) -> i32 {
    let all = cron::load_all(log);
    if all.is_empty() {
        println!("没有定时任务");
    }
    for def in &all {
        println!("{}", line(def));
    }
    0
}

fn show(log: &Path, id: &str) -> i32 {
    let Some(def) = cron::load(log, id) else {
        return fail(format!("找不到定时任务 {id}"));
    };
    println!("{}", line(&def));
    println!(
        "表达式 {} · 时区 {} · 机器 {} · 执行 @{} · 创建 {}",
        def.schedule.expr,
        def.tz,
        def.machine,
        if def.runner.is_empty() {
            crate::protocol::RUMI
        } else {
            &def.runner
        },
        def.created_by.from
    );
    if !def.paused_reason.is_empty() {
        println!("暂停原因：{}", def.paused_reason);
    }
    if !def.card.goal.is_empty() {
        println!("目标：{}", def.card.goal);
    }
    for s in &def.card.steps {
        println!("  {}. {}", s.n, s.title);
    }
    // 运行史以 runs/<id>.jsonl 为准（定义里只留最近 20 条）。
    let runs = cron::load_runs(log, id);
    for run in runs.iter().rev().take(10).rev() {
        println!(
            "  {} {:?} {:?} {} {}",
            crate::jobs::format_ts(run.fired_at.max(run.due_at) as u64),
            run.trigger,
            run.status,
            run.task_id,
            run.reason
        );
    }
    0
}

pub(crate) async fn request(opts: &Opts, msg: ClientMsg) -> i32 {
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
            _ => return fail("hub 没有回应（旧 hub 不认 cron 消息，需升级重启）"),
        }
    }
}

async fn builtin(opts: &Opts, name: &str) -> i32 {
    if name != "daily-archive" {
        return fail(format!("没有内置模板 {name}（现有：daily-archive）"));
    }
    let Some(from) = opts.from.clone().filter(|s| !s.trim().is_empty()) else {
        return fail("缺少 --from（以谁的名义创建）");
    };
    let def = archive_clean::builtin(&from, crate::protocol::now_ms() as i64);
    let def = match serde_json::to_string(&def) {
        Ok(d) => d,
        Err(e) => return fail(e),
    };
    request(
        opts,
        ClientMsg::CronSave {
            def,
            from: Some(from),
        },
    )
    .await
}

/// `rumi cron clean plan|archive|verify|remove`：内置归档模板各步骤的确定性实现。
async fn clean(data: &Path, opts: &Opts, rest: &[&str]) -> i32 {
    let today = || archive_clean::date_of(crate::protocol::now_ms() as i64, "Asia/Shanghai");
    let root = |date: &str| data.join("log/archive").join(date);
    match rest {
        ["plan"] => {
            let plan = archive_clean::plan(data, archive_clean::DEFAULT_LIMIT);
            println!(
                "{}",
                serde_json::to_string_pretty(&plan).unwrap_or_default()
            );
            0
        }
        ["archive"] | ["archive", _] => {
            let date = rest.get(1).map(|d| d.to_string()).unwrap_or_else(today);
            let plan = archive_clean::plan(data, archive_clean::DEFAULT_LIMIT);
            if plan.entries.is_empty() {
                return fail("没有可归档的任务");
            }
            match archive_clean::archive(data, &date, &plan) {
                Ok(dir) => {
                    println!(
                        "已归档 {} 条到 {}，sha256 校验通过",
                        plan.entries.len(),
                        dir.display()
                    );
                    if !plan.anomaly.is_empty() {
                        println!("注意：{}", plan.anomaly);
                    }
                    0
                }
                Err(e) => fail(e),
            }
        }
        ["verify", date] => match archive_clean::verify(data, &root(date)) {
            Ok(index) => {
                println!("{} 条，sha256 一致", index.len());
                0
            }
            Err(e) => fail(e),
        },
        ["remove", date] => {
            let dir = root(date);
            let index = match archive_clean::verify(data, &dir) {
                Ok(i) => i,
                Err(e) => return fail(format!("校验没过，不移除：{e}")),
            };
            // 先经 hub 删除（cleared + 刷新 Tasks 页），hub 不在就什么都不动。
            for entry in &index {
                let from = opts.from.clone().unwrap_or_else(|| entry.from.clone());
                let msg = ClientMsg::TaskControl {
                    id: entry.id.clone(),
                    action: crate::protocol::TaskAction::Delete,
                    from: Some(from),
                };
                if request(opts, msg).await != 0 {
                    return fail(format!("hub 删除 {} 失败，停止移除", entry.id));
                }
            }
            match archive_clean::remove(data, &dir) {
                Ok(n) => {
                    println!("已移除 {n} 条（归档在 {}）", dir.display());
                    0
                }
                Err(e) => fail(e),
            }
        }
        _ => {
            print_help();
            2
        }
    }
}

fn fail(e: impl std::fmt::Display) -> i32 {
    eprintln!("rumi cron: {e}");
    1
}

fn print_help() {
    println!(
        "rumi cron [list]\n\
         rumi cron show <id>\n\
         rumi cron create --json <文件> [--from 名字] [--data DIR] [--host H --port P --token T]\n\
         rumi cron update <id> --json <文件> [--from 名字] [--data DIR] [--host H --port P --token T]\n\
         rumi cron run|dry|pause|resume|delete|approve <id> [--from 名字] [--host H --port P --token T]\n\
         \n\
         rumi cron builtin daily-archive --from 名字   安装内置「每日归档清理+分析」（默认 03:00、首次待放行）\n\
         rumi cron clean plan | archive [日期] | verify <日期> | remove <日期>\n\
         \n\
         run 立即运行一次；dry 试跑（只出清单与分析，不动数据）；approve 放行待确认的首次运行。\n\
         create 用完整定义新建（与 builtin 一样走 CronSave）；id 可省略由 hub 生成。\n\
         update 仅更新已有 id；从 --data 的定义合并 JSON 后交 hub 校验所有者并保存，不直接改文件。\n\
         可更新 name/schedule/tz/machine/runner/card/on_miss/on_overlap/on_fail/enabled/dry_run/confirm_first。\n\
         对象局部合并，数组整体替换（[] 清空）；省略项不变；运行史、创建信息不可修改。\n\
         例：{{\"card\":{{\"goal\":\"新的目标\",\"acceptance\":[\"完成检查\"],\"steps\":[{{\"n\":1,\"title\":\"检查\"}}]}},\"schedule\":{{\"expr\":\"0 9 * * *\"}}}}"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::cron::{CardStep, CardTemplate, CreatedBy};

    #[tokio::test]
    async fn update_entry_saves_through_hub_and_rejects_non_owner() {
        let data = std::env::temp_dir().join(format!("rumi-cron-entry-{}", crate::protocol::nid()));
        let hub = crate::hub::start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        let log = data.join("log");
        let old = CronDef {
            id: "c-fiction".into(),
            name: "虚构更新".into(),
            created_by: CreatedBy {
                from: "fictional-owner".into(),
                at: 123,
                ..Default::default()
            },
            fail_streak: 2,
            ..Default::default()
        };
        cron::save(&log, &old).unwrap();
        let path = data.join("patch.json");
        std::fs::write(&path, r#"{"card":{"goal":"经 CLI 更新"}}"#).unwrap();
        let mut args = vec![
            "update".into(),
            old.id.clone(),
            "--json".into(),
            path.to_string_lossy().into_owned(),
            "--data".into(),
            data.to_string_lossy().into_owned(),
            "--port".into(),
            hub.addr.port().to_string(),
            "--from".into(),
            "fictional-other".into(),
        ];
        assert_eq!(entry(&args).await, 1);
        assert_eq!(cron::load(&log, &old.id).unwrap(), old);
        args.truncate(args.len() - 2);
        assert_eq!(entry(&args).await, 0);
        let updated = cron::load(&log, &old.id).unwrap();
        assert_eq!(updated.card.goal, "经 CLI 更新");
        assert_eq!(updated.created_by.from, old.created_by.from);
        assert_eq!(updated.fail_streak, old.fail_streak);
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn create_entry_saves_new_def_through_hub() {
        let data =
            std::env::temp_dir().join(format!("rumi-cron-create-{}", crate::protocol::nid()));
        let hub = crate::hub::start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        let path = data.join("fiction-create.json");
        let def = CronDef {
            id: "c-fiction-create".into(),
            name: "虚构新建".into(),
            machine: "fiction-host".into(),
            runner: "rumi-bot".into(),
            confirm_first: true,
            card: CardTemplate {
                title: "虚构新建".into(),
                goal: "fiction goal".into(),
                kind: "ops".into(),
                acceptance: vec!["列出待开始".into()],
                steps: vec![CardStep {
                    n: 1,
                    title: "盘点".into(),
                    dry: true,
                    ..Default::default()
                }],
                ..Default::default()
            },
            ..Default::default()
        };
        std::fs::write(&path, serde_json::to_vec_pretty(&def).unwrap()).unwrap();
        let code = entry(&[
            "create".into(),
            "--host".into(),
            "127.0.0.1".into(),
            "--port".into(),
            hub.addr.port().to_string(),
            "--data".into(),
            data.to_string_lossy().into_owned(),
            "--from".into(),
            "fictional-owner".into(),
            "--json".into(),
            path.to_string_lossy().into_owned(),
        ])
        .await;
        assert_eq!(code, 0);
        let saved = cron::load(&data.join("log"), "c-fiction-create").unwrap();
        assert_eq!(saved.name, "虚构新建");
        assert_eq!(saved.created_by.from, "fictional-owner");
        assert!(saved.confirm_first);
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn update_merges_card_and_schedule_without_losing_state() {
        let data =
            std::env::temp_dir().join(format!("rumi-cron-update-{}", crate::protocol::nid()));
        let log = data.join("log");
        let old = CronDef {
            id: "c-fiction".into(),
            name: "虚构例行检查".into(),
            machine: "fictional-node".into(),
            card: CardTemplate {
                goal: "旧目标".into(),
                no_go: vec!["保留限制".into()],
                steps: vec![CardStep {
                    n: 1,
                    title: "旧步骤".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            created_by: CreatedBy {
                from: "fictional-owner".into(),
                at: 123,
                ..Default::default()
            },
            fail_streak: 2,
            ..Default::default()
        };
        cron::save(&log, &old).unwrap();
        let path = data.join("patch.json");
        std::fs::write(
            &path,
            r#"{"card":{"goal":"新目标","steps":[{"n":2,"title":"新步骤"}],"acceptance":["新验收"]},"schedule":{"expr":"@every 2h"}}"#,
        )
        .unwrap();
        let updated = update_def(&log, &old.id, &path).unwrap();
        assert_eq!(updated.card.goal, "新目标");
        assert_eq!(updated.card.steps.len(), 1);
        assert_eq!(updated.card.steps[0].n, 2);
        assert_eq!(updated.card.acceptance, vec!["新验收"]);
        assert_eq!(updated.card.no_go, old.card.no_go);
        assert_eq!(updated.schedule.expr, "@every 2h");
        assert_eq!(updated.id, old.id);
        assert_eq!(updated.created_by, old.created_by);
        assert_eq!(updated.fail_streak, 2);
        assert_eq!(updated.machine, old.machine);
        assert_eq!(cron::load(&log, &old.id).unwrap(), old);
        std::fs::write(&path, r#"{"card":{"steps":[]}}"#).unwrap();
        assert!(update_def(&log, &old.id, &path)
            .unwrap()
            .card
            .steps
            .is_empty());
        for invalid in [
            r#"{"id":"other"}"#,
            r#"{"created_by":{"from":"other"}}"#,
            r#"{"runs":[]}"#,
            r#"{"card":{"gaol":"typo"}}"#,
            r#"{"schedule":null}"#,
            r#"{"enabled":"yes"}"#,
            "[]",
            "{}",
            "{",
        ] {
            std::fs::write(&path, invalid).unwrap();
            assert!(update_def(&log, &old.id, &path).is_err(), "{invalid}");
        }
        assert!(update_def(&log, "c-absent", &path).is_err());
        assert!(update_def(&log, &old.id, &data.join("absent.json")).is_err());
        std::fs::remove_dir_all(data).unwrap();
    }
}
