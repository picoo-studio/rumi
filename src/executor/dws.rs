use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::{Manifest, Process};

const ID: &str = "dws";
const TTL: Duration = Duration::from_secs(600);
static DRAFTS: LazyLock<Mutex<BTreeMap<String, Draft>>> = LazyLock::new(Mutex::default);

struct Draft {
    data: PathBuf,
    asker: String,
    program: PathBuf,
    args: Vec<String>,
    created: Instant,
}

fn args(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|part| (*part).into()).collect()
}

pub(super) fn process(program: PathBuf) -> Process {
    Process::with_probe(
        program,
        args(&[
            "contact",
            "+me",
            "--format",
            "json",
            "--jq",
            r#"{ok,outcome,reachable:(.data.userId | type == "string" and length > 0)}"#,
        ]),
    )
}

pub(super) fn configured(entry: &Manifest) -> bool {
    entry.id == ID && entry.extra.get("dws_session") == Some(&Value::Bool(true))
}

pub(super) fn verify_probe(output: &str) -> Result<(), String> {
    let response: Value =
        serde_json::from_str(output).map_err(|error| format!("DWS 探测回执不是 JSON：{error}"))?;
    if response["ok"] != true || response["reachable"] != true {
        return Err("DWS 未能确认账号连通性".into());
    }
    Ok(())
}

fn active(data: &Path) -> Result<(PathBuf, Process), String> {
    let entry = super::configuration::checked_manifest(data, ID)?;
    if !configured(&entry) || entry.archived {
        return Err("dws 未启用专用后端；请先盘点或配置 dws".into());
    }
    super::local_process(data, ID)?.ok_or("dws 缺少可用进程配置".into())
}

pub(crate) fn enabled(data: &Path) -> bool {
    super::configuration::checked_manifest(data, ID)
        .is_ok_and(|entry| configured(&entry) && !entry.archived)
}

async fn run(process: &Process, dir: &Path, args: &[String]) -> Result<Value, String> {
    let output = process.run(dir, args).await?;
    serde_json::from_str(&output).map_err(|error| format!("DWS 未返回有效 JSON：{error}"))
}

fn required<'a>(value: &'a Value, key: &str) -> Result<&'a str, String> {
    value[key]
        .as_str()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| format!("DWS 回执缺少 {key}"))
}

pub(crate) async fn preview(data: &Path, asker: &str, content: &str) -> Result<Value, String> {
    if asker.is_empty()
        || content.trim().is_empty()
        || content.len() > 4096
        || content.contains('\0')
    {
        return Err("请输入非空正文（最多 4096 字节）".into());
    }
    let (dir, process) = active(data)?;
    let profiles = run(
        &process,
        &dir,
        &args(&["profile", "list", "--format", "json"]),
    )
    .await?;
    let current = required(&profiles, "currentProfile")?;
    let matched = profiles["profiles"]
        .as_array()
        .ok_or("DWS 未返回账号列表")?;
    let mut matches = matched
        .iter()
        .filter(|item| item["profile"] == current && item["isOrgCurrent"] == true);
    if matches.next().is_none() || matches.next().is_some() {
        return Err("DWS 当前组织没有唯一已选账号；未准备发送".into());
    }
    let me = run(
        &process,
        &dir,
        &args(&["--profile", current, "contact", "+me", "--format", "json"]),
    )
    .await?;
    if me["ok"] != true {
        return Err("DWS 未能核对当前账号的本人身份；未准备发送".into());
    }
    let recipient = required(&me["data"], "userId")?;
    let name = required(&me["data"], "name")?;
    let org = required(&me["data"], "org")?;
    let id = rumi_core::protocol::nid();
    let text_arg = format!("--text={content}");
    let invocation = args(&[
        "--profile",
        current,
        "chat",
        "+messages-send",
        "--identity",
        "user",
        "--user",
        recipient,
        &text_arg,
        "--uuid",
        &id,
        "--wait-delivery",
        "--format",
        "json",
    ]);
    let mut dry_run = invocation.clone();
    dry_run.push("--dry-run".into());
    let result = run(&process, &dir, &dry_run).await?;
    if result["dry_run"] != true
        || result["executed"] != false
        || result["failedCount"] != 0
        || result["actionCount"] != 1
    {
        return Err("DWS 未返回成功的发送预览；未发送".into());
    }
    let mut drafts = DRAFTS.lock().map_err(|_| "DWS 预览存储不可用")?;
    drafts.retain(|_, draft| draft.created.elapsed() < TTL);
    drafts.retain(|_, draft| draft.data != data || draft.asker != asker);
    drafts.insert(
        id.clone(),
        Draft {
            data: data.to_owned(),
            asker: asker.into(),
            program: process.program().to_owned(),
            args: invocation,
            created: Instant::now(),
        },
    );
    Ok(json!({
        "status":"pending_confirmation","recipient":name,"organization":org,"text":content,
        "confirm":format!("!rumi executor dws-confirm {id}"),"expires_in_seconds":TTL.as_secs()
    }))
}

pub(crate) async fn confirm(data: &Path, asker: &str, id: &str) -> Result<Value, String> {
    let (dir, process) = active(data)?;
    let mut draft = {
        let mut drafts = DRAFTS.lock().map_err(|_| "DWS 预览存储不可用")?;
        drafts.retain(|_, draft| draft.created.elapsed() < TTL);
        if !drafts.get(id).is_some_and(|draft| {
            draft.data == data && draft.asker == asker && draft.program == process.program()
        }) {
            return Err("DWS 预览不存在、已过期或已使用；未发送".into());
        }
        drafts.remove(id).expect("checked draft")
    };
    draft.args.push("--yes".into());
    let (exit, output) = process
        .run_output(&dir, &draft.args, true)
        .await
        .map_err(|error| format!("{error}；确认已消耗，请先核对钉钉状态，不要直接重发"))?;
    let receipt: Value = serde_json::from_str(&output).map_err(|error| {
        format!("DWS 投递状态未知：未返回有效 JSON（{exit}，{error}）；不要直接重发")
    })?;
    let delivery = receipt.get("data").unwrap_or(&receipt);
    if !exit.success() || receipt["ok"] == false || receipt["error"].is_object() {
        return Err(format!(
            "DWS 未确认送达（{}）；请先核对钉钉，不要直接重发",
            delivery_details(&receipt, delivery)
        ));
    }
    if receipt["ok"] != true
        && !["messageId", "openMessageId", "openTaskId", "deliveryStatus"]
            .iter()
            .any(|key| required(delivery, key).is_ok())
    {
        return Err(format!(
            "DWS 投递状态未知（{}）；请先核对钉钉，不要直接重发",
            delivery_details(&receipt, delivery)
        ));
    }
    Ok(json!({
        "status":"dws_receipt","outcome":receipt["outcome"],"delivery":delivery,
        "note":"以回执的投递状态为准；未证实送达时请勿直接重发"
    }))
}

fn delivery_details(receipt: &Value, delivery: &Value) -> String {
    let error = receipt.get("error").or_else(|| delivery.get("error"));
    let mut details = Vec::new();
    for (value, key) in [
        (Some(receipt), "outcome"),
        (Some(delivery), "deliveryStatus"),
        (Some(delivery), "openTaskId"),
        (error, "reason"),
        (error, "server_error_code"),
        (error, "trace_id"),
    ] {
        if let Some(value) = value.and_then(|value| value[key].as_str()).filter(|value| {
            !value.is_empty()
                && value.len() <= 128
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_:".contains(&byte))
        }) {
            details.push(format!("{key}={value}"));
        }
    }
    if details.is_empty() {
        "无投递状态或错误代码".into()
    } else {
        details.join("，")
    }
}
