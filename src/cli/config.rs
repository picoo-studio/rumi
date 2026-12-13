//! `rumi config`：rumi 自有配置与密钥的落点查询，以及一次性迁移。
//!
//! 迁移只搬 rumi 自己的东西：四个独立配置文件整份搬进 `rumi.config.json`，
//! `llm.json` 里 rumi 自身的参数搬进同一文件的 `runtime` 节（连接参数留在原地），
//! `llm.key`／`hub.token`／`llm.token` 的值复制进 `rumi.key`。
//!
//! 修改前在 `backups/config-migrate/` 按批备份原始文件，保留原文件名；
//! `llm.key`／`hub.token`／`llm.token` 原地不动（外部消费者与 `--token-file` 仍在读）。

use std::{io::Write, path::Path};

use serde_json::{Map, Value};

use crate::backups::{Batch, Kind};
use crate::cli::data_dir;
use crate::config::{config_path, describe_sources, key_path, RUNTIME_FIELDS, SECTIONS};

const USAGE: &str = "rumi config —— rumi 自有配置与密钥

用法
  rumi config show [--data DIR]
      打印五个节（permissions／prefer_hub／notify／aide／runtime）与三个密钥
      （llm／hub_token／github）各自由哪份文件在生效。
  rumi config reflection set '反问' [--project 名称] [--data DIR]
  rumi config reflection show|off [--data DIR]
      授予、查看或暂停任务结案后的常驻反思。默认关闭，仅处理房间任务。
  rumi config migrate [--data DIR] [--force]
      把 permissions.json／prefer-hub.json／notify.json／aide.json 并进 rumi.config.json，
      llm.json 里 rumi 自身的参数并进同一文件的 runtime 节（连接参数留在 llm.json），
      llm.key／hub.token／llm.token 复制进 rumi.key（0600）。
      修改前在 backups/config-migrate/ 按批备份原始文件；密钥旧文件原地不动。
      两个新文件已存在时拒绝覆盖，确认要重写再加 --force。";

/// 迁移时整份搬走的四个文件（runtime 节由 llm.json 单独处理）。
fn moved_files() -> impl Iterator<Item = (&'static str, &'static str)> {
    SECTIONS
        .iter()
        .copied()
        .filter(|(section, _)| *section != "runtime")
}

/// 迁移时复制进 rumi.key 的三个旧文件，键名 → 文件名。
const KEY_SOURCES: [(&str, &str); 3] = [
    ("llm", "llm.key"),
    ("hub_token", "hub.token"),
    ("github", "llm.token"),
];

pub(crate) fn entry(args: &[String]) -> i32 {
    if let Some(args) = args.strip_prefix(&["reflection".into()]) {
        return match reflection(args) {
            Ok(message) => {
                println!("{message}");
                0
            }
            Err(error) => {
                eprintln!("{error}");
                1
            }
        };
    }
    let mut action: Option<String> = None;
    let mut data_flag: Option<String> = None;
    let mut force = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--data" => {
                index += 1;
                match args.get(index) {
                    Some(dir) => data_flag = Some(dir.clone()),
                    None => {
                        eprintln!("--data 缺少目录");
                        return 2;
                    }
                }
            }
            "--force" => force = true,
            "-h" | "--help" | "help" => action = Some("help".into()),
            token if token.starts_with('-') => {
                eprintln!("未知选项 {token}\n\n{USAGE}");
                return 2;
            }
            token => {
                if action.is_none() {
                    action = Some(token.to_string());
                }
            }
        }
        index += 1;
    }
    let data = data_dir(data_flag.as_deref());
    match action.as_deref() {
        None | Some("help") => {
            println!("{USAGE}");
            0
        }
        Some("show") => {
            println!("数据目录：{}", data.display());
            for line in describe_sources(&data) {
                println!("{line}");
            }
            0
        }
        Some("migrate") => match migrate(&data, force) {
            Ok(notes) => {
                for note in notes {
                    println!("{note}");
                }
                0
            }
            Err(message) => {
                eprintln!("{message}");
                1
            }
        },
        Some(other) => {
            eprintln!("未知子命令 {other}\n\n{USAGE}");
            2
        }
    }
}

fn reflection(args: &[String]) -> Result<String, String> {
    let mut args = args.iter().map(String::as_str);
    let action = args.next().unwrap_or("show");
    let mut data = None;
    let mut project = None;
    let mut question = None;
    while let Some(arg) = args.next() {
        match arg {
            "--data" if data.is_none() => data = Some(args.next().ok_or("--data 缺少目录")?),
            "--project" if project.is_none() && action == "set" => {
                project = Some(args.next().ok_or("--project 缺少名称")?);
            }
            text if action == "set" && question.is_none() && !text.starts_with('-') => {
                question = Some(text);
            }
            _ => return Err(format!("无效的 reflection 参数：{arg}")),
        }
    }
    let data = data_dir(data);
    match action {
        "set" => crate::reflector::set(&data, question.ok_or("缺少反问")?, project)?,
        "off" => crate::reflector::off(&data)?,
        "show" => {}
        "-h" | "--help" | "help" => return Ok(USAGE.into()),
        _ => return Err(format!("未知 reflection 子命令：{action}")),
    }
    crate::reflector::status(&data)
}

fn migrate(data: &Path, force: bool) -> Result<Vec<String>, String> {
    if !data.is_dir() {
        return Err(format!("数据目录不存在：{}", data.display()));
    }
    let (target_config, target_key) = (config_path(data), key_path(data));
    if !force && (target_config.exists() || target_key.exists()) {
        return Err(format!(
            "{} 或 {} 已存在；确认要重写就加 --force",
            target_config.display(),
            target_key.display()
        ));
    }
    let mut notes = Vec::new();
    let mut config = Map::new();
    let mut renamed: Vec<(&str, &str)> = Vec::new();
    let mut originals = Vec::new();
    for (section, legacy) in moved_files() {
        let path = data.join(legacy);
        let Some(bytes) = read_optional(&path)? else {
            continue;
        };
        let value: Value = serde_json::from_slice(&bytes).map_err(|error| {
            format!(
                "{legacy} 不是合法 JSON（第 {} 行第 {} 列），先修好再迁移",
                error.line(),
                error.column()
            )
        })?;
        config.insert(section.to_string(), value);
        renamed.push((section, legacy));
        originals.push((legacy, bytes));
    }
    // llm.json：只摘 rumi 自身的字段，LLM 连接参数留在原地。
    let llm_path = data.join("llm.json");
    let mut runtime = Map::new();
    let mut stripped: Option<Value> = None;
    if let Some(bytes) = read_optional(&llm_path)? {
        let value: Value = serde_json::from_slice(&bytes).map_err(|error| {
            format!(
                "llm.json 不是合法 JSON（第 {} 行第 {} 列），先修好再迁移",
                error.line(),
                error.column()
            )
        })?;
        if let Value::Object(mut map) = value {
            for field in RUNTIME_FIELDS {
                if let Some(item) = map.remove(field) {
                    runtime.insert(field.to_string(), item);
                }
            }
            if !runtime.is_empty() {
                originals.push(("llm.json", bytes));
                stripped = Some(Value::Object(map));
            }
        }
    }
    if !runtime.is_empty() {
        notes.push(format!(
            "llm.json 的 {} 个 rumi 自身参数并进 runtime 节",
            runtime.len()
        ));
        config.insert("runtime".to_string(), Value::Object(runtime));
    }
    // 密钥：只复制值，旧文件原地保留。
    let mut keys = Map::new();
    for (field, file) in KEY_SOURCES {
        if let Some(text) = read_trimmed(&data.join(file)) {
            keys.insert(field.to_string(), Value::String(text));
        }
    }
    if config.is_empty() && keys.is_empty() {
        return Err(format!("{} 里没有可迁移的旧配置", data.display()));
    }
    if force {
        for (will_write, path, name) in [
            (
                !config.is_empty(),
                &target_config,
                crate::config::CONFIG_FILE,
            ),
            (!keys.is_empty(), &target_key, crate::config::KEY_FILE),
        ] {
            if will_write {
                if let Some(bytes) = read_optional(path)? {
                    originals.push((name, bytes));
                }
            }
        }
    }
    let batch = if originals.is_empty() {
        None
    } else {
        let batch = Batch::new(data, Kind::ConfigMigration)
            .map_err(|error| format!("创建配置迁移备份失败，未修改原配置：{error}"))?;
        for (name, bytes) in originals {
            batch.save(name, &bytes).map_err(|error| {
                format!(
                    "备份 {name} 到 {} 失败，未修改原配置：{error}",
                    batch.path().display()
                )
            })?;
        }
        Some(batch)
    };
    let result = (|| -> Result<(), String> {
        if !config.is_empty() {
            write_private(&target_config, &pretty(&Value::Object(config)), false)?;
            notes.push(format!("已写 {}", target_config.display()));
        }
        if !keys.is_empty() {
            let count = keys.len();
            write_private(&target_key, &pretty(&Value::Object(keys)), true)?;
            notes.push(format!(
                "已写 {}（0600，{count} 项密钥）",
                target_key.display(),
            ));
            notes.push(
                "llm.key／hub.token／llm.token 原地保留（外部消费者与 --token-file 仍在读）".into(),
            );
        }
        if let Some(value) = stripped {
            write_private(&llm_path, &pretty(&value), false)?;
            notes.push("已从 llm.json 摘去迁入 runtime 的字段".into());
        }
        for (section, legacy) in renamed {
            std::fs::remove_file(data.join(legacy))
                .map_err(|error| format!("移除已备份的旧配置 {legacy} 失败：{error}"))?;
            notes.push(format!("{section} 节来自 {legacy}，原文件已备份"));
        }
        Ok(())
    })();
    if let Some(batch) = batch {
        result.map_err(|error| format!("{error}；原文件备份：{}", batch.path().display()))?;
        notes.push(format!("本批原文件备份：{}", batch.path().display()));
        notes.push("退回办法：将备份按原文件名复制回数据目录；若要回退本次新建的合并文件，先移开它们，否则仍会优先生效。".into());
    } else {
        result?;
    }
    Ok(notes)
}

fn read_optional(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("读不了 {}：{error}", path.display())),
    }
}

fn read_trimmed(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

fn pretty(value: &Value) -> String {
    let mut text = serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".into());
    text.push('\n');
    text
}

/// 写文件：先写临时文件再改名，`private` 时收成 0600。
fn write_private(path: &Path, text: &str, private: bool) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("创建目录 {} 失败：{error}", parent.display()))?;
    }
    let tmp = path.with_extension(format!(
        "{}-{}.tmp",
        rumi_core::protocol::nid(),
        std::process::id()
    ));
    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = private;
    let mut file = options
        .open(&tmp)
        .map_err(|error| format!("创建 {} 失败：{error}", tmp.display()))?;
    let written = file.write_all(text.as_bytes());
    drop(file);
    if let Err(error) = written.and_then(|()| std::fs::rename(&tmp, path)) {
        let mut message = format!("写入 {} 失败：{error}", path.display());
        if let Err(cleanup) = std::fs::remove_file(&tmp) {
            message.push_str(&format!("；清理 {} 失败：{cleanup}", tmp.display()));
        }
        return Err(message);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rumi-migrate-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    fn backup_dir(data: &Path) -> PathBuf {
        let mut batches = std::fs::read_dir(data.join("backups/config-migrate")).unwrap();
        let batch = batches.next().unwrap().unwrap().path();
        assert!(batches.next().is_none());
        batch
    }

    #[test]
    fn migrate_moves_config_and_keeps_llm_connection() {
        let dir = temp_dir("full");
        let permissions_original = r#"{"allow":["read","shell"]}"#;
        std::fs::write(dir.join("permissions.json"), permissions_original).expect("写 permissions");
        std::fs::write(dir.join("notify.json"), r#"{"hooks":[]}"#).expect("写 notify");
        let llm_original = r#"{"url":"http://gw","model":"m","card_goal_max_chars":6000,"turn_log_active_max_bytes":10}"#;
        std::fs::write(dir.join("llm.json"), llm_original).expect("写 llm.json");
        std::fs::write(dir.join("llm.key"), "sk-test\n").expect("写口令");
        std::fs::write(dir.join("hub.token"), "hub-token\n").expect("写 hub 口令");

        let notes = migrate(&dir, false).expect("迁移成功");
        assert!(!notes.is_empty());

        let config: Value =
            serde_json::from_slice(&std::fs::read(config_path(&dir)).expect("读新配置"))
                .expect("新配置是 JSON");
        assert_eq!(config["runtime"]["card_goal_max_chars"], 6000);
        assert!(config["permissions"]["allow"].is_array());
        assert!(config["notify"]["hooks"].is_array());
        let batch = backup_dir(&dir);
        assert_eq!(
            std::fs::read_to_string(batch.join("permissions.json")).unwrap(),
            permissions_original
        );
        assert!(!dir.join("permissions.json.bak").exists());
        assert!(!dir.join("permissions.json").exists());

        let llm: Value = serde_json::from_slice(&std::fs::read(dir.join("llm.json")).expect("读"))
            .expect("llm.json 是 JSON");
        assert_eq!(llm["url"], "http://gw");
        assert!(llm.get("card_goal_max_chars").is_none());
        assert_eq!(
            std::fs::read_to_string(batch.join("llm.json")).unwrap(),
            llm_original
        );

        let keys: Value = serde_json::from_slice(&std::fs::read(key_path(&dir)).expect("读密钥"))
            .expect("密钥是 JSON");
        assert_eq!(keys["llm"], "sk-test");
        assert_eq!(keys["hub_token"], "hub-token");
        assert!(dir.join("hub.token").exists(), "hub.token 文件原地保留");
        assert_eq!(crate::config::hub_token(&dir).as_deref(), Some("hub-token"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 目标文件已存在时拒绝，不覆盖用户手写的新配置。
    #[test]
    fn migrate_refuses_existing_target() {
        let dir = temp_dir("refuse");
        std::fs::write(config_path(&dir), "{}").expect("写新配置");
        let error = migrate(&dir, false).expect_err("应拒绝");
        assert!(error.contains("--force"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn force_migration_backs_up_replaced_targets_privately() {
        let dir = temp_dir("force");
        std::fs::write(config_path(&dir), r#"{"old":true}"#).unwrap();
        std::fs::write(key_path(&dir), r#"{"llm":"old"}"#).unwrap();
        std::fs::write(dir.join("permissions.json"), r#"{"allow":["read"]}"#).unwrap();
        std::fs::write(dir.join("llm.key"), "new").unwrap();
        migrate(&dir, true).unwrap();
        let batch = backup_dir(&dir);
        assert_eq!(
            std::fs::read_to_string(batch.join(crate::config::CONFIG_FILE)).unwrap(),
            r#"{"old":true}"#
        );
        let backup_key = batch.join(crate::config::KEY_FILE);
        assert_eq!(
            std::fs::read_to_string(&backup_key).unwrap(),
            r#"{"llm":"old"}"#
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for (path, mode) in [
                (&batch, 0o700),
                (&backup_key, 0o600),
                (&key_path(&dir), 0o600),
            ] {
                assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, mode);
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn migration_keeps_originals_when_backup_is_unavailable() {
        let dir = temp_dir("blocked");
        let old = dir.join("permissions.json");
        std::fs::write(&old, r#"{"allow":[]}"#).unwrap();
        std::fs::write(dir.join("backups"), "occupied").unwrap();
        assert!(migrate(&dir, false).unwrap_err().contains("备份失败"));
        assert_eq!(std::fs::read_to_string(old).unwrap(), r#"{"allow":[]}"#);
        assert!(!config_path(&dir).exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
