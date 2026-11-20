//! Local evidence facade; no hub connection or service restart required.

use std::collections::BTreeMap;
use std::error::Error;
use std::path::Path;

use crate::evidence::{Entry, Store};

const HELP: &str = "\
rumi evidence [--data DIR] list
rumi evidence [--data DIR] get --key KEY --version CURRENT_VERSION
rumi evidence [--data DIR] put --json ENTRY_JSON
rumi evidence [--data DIR] expire --key KEY
rumi evidence [--data DIR] expire --event EVENT
rumi evidence [--data DIR] emit --event EVENT
rumi evidence [--data DIR] audit [--job JOB_ID]
rumi evidence [--data DIR] tools
put 接受完整索引条目；get 输出 hit 或需重取。list 包含过期条目。";

pub(crate) fn entry(args: &[String]) -> Result<(), Box<dyn Error>> {
    if args.is_empty() || args.iter().any(|a| matches!(a.as_str(), "--help" | "-h")) {
        println!("{HELP}");
        return Ok(());
    }
    let output = execute(args, crate::cli::data_dir)?;
    println!("{output}");
    Ok(())
}

fn execute(
    args: &[String],
    data_dir: impl FnOnce(Option<&str>) -> std::path::PathBuf,
) -> Result<String, Box<dyn Error>> {
    let mut flags = BTreeMap::new();
    let mut action = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg.starts_with("--") {
            if !matches!(
                arg.as_str(),
                "--data" | "--key" | "--version" | "--json" | "--event" | "--job"
            ) {
                return Err(format!("未知参数 {arg}").into());
            }
            let value = it
                .next()
                .filter(|v| !v.is_empty() && !v.starts_with("--"))
                .ok_or_else(|| format!("缺少 {arg} 值"))?;
            if flags.insert(arg.as_str(), value.as_str()).is_some() {
                return Err(format!("重复参数 {arg}").into());
            }
        } else if action.replace(arg.as_str()).is_some() {
            return Err("只能指定一个 evidence 操作".into());
        }
    }
    let action = action.ok_or("缺少 evidence 操作")?;
    let allowed: &[&str] = match action {
        "list" | "tools" => &[],
        "get" => &["--key", "--version"],
        "put" => &["--json"],
        "expire" => &["--key", "--event"],
        "emit" => &["--event"],
        "audit" => &["--job"],
        _ => return Err(format!("未知 evidence 操作 {action}").into()),
    };
    for flag in flags.keys() {
        if *flag != "--data" && !allowed.contains(flag) {
            return Err(format!("{action} 不接受 {flag}").into());
        }
    }
    let required = |flag| {
        flags
            .get(flag)
            .copied()
            .ok_or_else(|| format!("缺少 {flag}"))
    };
    let data = data_dir(flags.get("--data").copied());
    let store = Store::new(Path::new(&data));
    match action {
        "list" => Ok(serde_json::to_string(&store.read()?)?),
        "tools" => Ok(serde_json::to_string(&store.tools()?)?),
        "audit" => Ok(serde_json::to_string(&crate::evidence::audit_jobs(
            &data,
            flags.get("--job").copied(),
        )?)?),
        "get" => Ok(serde_json::to_string(
            &store.get(required("--key")?, required("--version")?)?,
        )?),
        "put" => {
            let entry: Entry = serde_json::from_str(required("--json")?)?;
            store.put(entry)?;
            Ok("{\"stored\":true}".into())
        }
        "expire" => Ok(serde_json::json!({
            "expired": store.expire(flags.get("--key").copied(), flags.get("--event").copied())?,
        })
        .to_string()),
        "emit" => {
            let event = required("--event")?;
            Ok(serde_json::json!({
                "event": event, "expired": store.expire(None, Some(event))?,
            })
            .to_string())
        }
        _ => unreachable!(),
    }
}
