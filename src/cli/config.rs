//! `rumi config`：rumi 自有配置与密钥的落点查询，以及一次性迁移。
//!
//! 迁移只搬 rumi 自己的东西：四个独立配置文件整份搬进 `rumi.config.json`，
//! `llm.json` 里 rumi 自身的参数搬进同一文件的 `runtime` 节（连接参数留在原地），
//! `llm.key`／`hub.token`／`llm.token` 的值复制进 `rumi.key`。
//!
//! 旧文件一律留着：四个 JSON 配置改名 `.bak`，`llm.json` 先备份再摘走已搬走的字段；
//! `llm.key`／`hub.token`／`llm.token` 原地不动（外部消费者与 `--token-file` 仍在读）。
//! 想退回就把 `.bak` 改回原名。

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::cli::data_dir;
use crate::config::{config_path, describe_sources, key_path, RUNTIME_FIELDS, SECTIONS};

const USAGE: &str = "rumi config —— rumi 自有配置与密钥

用法
  rumi config show [--data DIR]
      打印五个节（permissions／prefer_hub／notify／aide／runtime）与三个密钥
      （llm／hub_token／github）各自由哪份文件在生效。
  rumi config migrate [--data DIR] [--force]
      把 permissions.json／prefer-hub.json／notify.json／aide.json 并进 rumi.config.json，
      llm.json 里 rumi 自身的参数并进同一文件的 runtime 节（连接参数留在 llm.json），
      llm.key／hub.token／llm.token 复制进 rumi.key（0600）。
      四个 JSON 配置改名 .bak 保留不删；llm.json 先备份再摘字段；密钥旧文件原地不动。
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
    for (section, legacy) in moved_files() {
        let path = data.join(legacy);
        if !path.exists() {
            continue;
        }
        let bytes =
            std::fs::read(&path).map_err(|error| format!("读不了 {legacy}：{error}"))?;
        let value: Value = serde_json::from_slice(&bytes).map_err(|error| {
            format!(
                "{legacy} 不是合法 JSON（第 {} 行第 {} 列），先修好再迁移",
                error.line(),
                error.column()
            )
        })?;
        config.insert(section.to_string(), value);
        renamed.push((section, legacy));
    }
    // llm.json：只摘 rumi 自身的字段，LLM 连接参数留在原地。
    let llm_path = data.join("llm.json");
    let mut runtime = Map::new();
    let mut stripped: Option<Value> = None;
    if let Ok(bytes) = std::fs::read(&llm_path) {
        let value: Value = serde_json::from_slice(&bytes).map_err(|error| {
            format!(
                "llm.json 不是合法 JSON（第 {} 行第 {} 列），先修好再迁移",
                error.line(),
                error.column()
            )
        })?;
        if let Some(map) = value.as_object() {
            for field in RUNTIME_FIELDS {
                if let Some(item) = map.get(field) {
                    runtime.insert(field.to_string(), item.clone());
                }
            }
        }
        stripped = Some(value);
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
    if !config.is_empty() {
        write_private(
            &target_config,
            &pretty(&Value::Object(config)),
            false,
        )?;
        notes.push(format!("已写 {}", target_config.display()));
    }
    if !keys.is_empty() {
        write_private(&target_key, &pretty(&Value::Object(keys)), true)?;
        notes.push(format!(
            "已写 {}（0600，{} 项密钥）",
            target_key.display(),
            KEY_SOURCES
                .iter()
                .filter(|(field, _)| crate::config::secret(data, field).is_some())
                .count()
                .max(1)
        ));
        notes.push(
            "llm.key／hub.token／llm.token 原地保留（外部消费者与 --token-file 仍在读）".into(),
        );
    }
    if let Some(mut value) = stripped {
        let mut removed = 0;
        if let Some(map) = value.as_object_mut() {
            for field in RUNTIME_FIELDS {
                if map.remove(field).is_some() {
                    removed += 1;
                }
            }
        }
        if removed > 0 {
            let backup_path = backup(&llm_path)?;
            write_private(&llm_path, &pretty(&value), false)?;
            notes.push(format!(
                "llm.json 摘走 {removed} 项，备份 {}",
                backup_path.display()
            ));
        }
    }
    for (section, legacy) in renamed {
        let backup_path = backup(&data.join(legacy))?;
        notes.push(format!(
            "{section} 节来自 {legacy}，已改名 {}",
            backup_path.display()
        ));
    }
    notes.push("退回办法：把对应 .bak 改回原名即可。".into());
    Ok(notes)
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

/// 备份成 `名字.bak`；已有同名备份就带时间戳，绝不覆盖上一份。
fn backup(path: &Path) -> Result<PathBuf, String> {
    let base = format!("{}.bak", path.display());
    let mut target = PathBuf::from(&base);
    if target.exists() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis())
            .unwrap_or(0);
        target = PathBuf::from(format!("{base}-{stamp}"));
    }
    std::fs::rename(path, &target)
        .map_err(|error| format!("备份 {} 失败：{error}", path.display()))?;
    Ok(target)
}

/// 写文件：先写临时文件再改名，`private` 时收成 0600。
fn write_private(path: &Path, text: &str, private: bool) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("创建目录 {} 失败：{error}", parent.display()))?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text).map_err(|error| format!("写 {} 失败：{error}", tmp.display()))?;
    if private {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
                .map_err(|error| format!("设置 {} 权限失败：{error}", tmp.display()))?;
        }
    }
    std::fs::rename(&tmp, path)
        .map_err(|error| format!("落地 {} 失败：{error}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rumi-migrate-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    /// 四个文件搬进新文件、旧文件改名 .bak；llm.json 的连接参数留在原地。
    #[test]
    fn migrate_moves_config_and_keeps_llm_connection() {
        let dir = temp_dir("full");
        std::fs::write(
            dir.join("permissions.json"),
            r#"{"allow":["read","shell"]}"#,
        )
        .expect("写 permissions");
        std::fs::write(dir.join("notify.json"), r#"{"hooks":[]}"#).expect("写 notify");
        std::fs::write(
            dir.join("llm.json"),
            r#"{"url":"http://gw","model":"m","card_goal_max_chars":6000,"turn_log_active_max_bytes":10}"#,
        )
        .expect("写 llm.json");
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
        assert!(dir.join("permissions.json.bak").exists());
        assert!(!dir.join("permissions.json").exists());

        let llm: Value = serde_json::from_slice(&std::fs::read(dir.join("llm.json")).expect("读"))
            .expect("llm.json 是 JSON");
        assert_eq!(llm["url"], "http://gw");
        assert!(llm.get("card_goal_max_chars").is_none());
        assert!(dir.join("llm.json.bak").exists());

        let keys: Value =
            serde_json::from_slice(&std::fs::read(key_path(&dir)).expect("读密钥"))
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
}
