//! rumi 自有配置与密钥：`~/.rumi/rumi.config.json` 与 `~/.rumi/rumi.key`。
//!
//! 合并范围（与用户定，口径见 `docs/GETTING-STARTED.md`）：配置文件里四个节 ——
//! `permissions`、`prefer_hub`、`notify`，外加 `runtime`（原 `llm.json` 里
//! 属于 rumi 自身的参数，不是 LLM 连接参数）；密钥文件里三个 —— `llm`、`hub_token`、`github`。
//! **不并**：`mcp.json`（设备本机任务运行环境与 Hub 会话清单）、`linked-devices.json`
//! （device sync 写）、`hub.token` 文件本身
//! （`--token-file`／service／客户端候选链在用，保留回落）。
//!
//! 三条行为约定：
//!
//! 1. **逐节独立解析**：某节写错只影响这一节，其它节照旧生效。
//! 2. **按需重读**：每次读都重新开文件，不在启动时缓存，改完下一轮就生效。
//! 3. **新文件优先、旧文件保留**：有旧文件映射的节，新文件没有该节就回落旧文件；
//!    旧文件也没有用内建默认。新旧都写了同一项时以新文件为准，并只提示一次「哪份在生效」。
//!    `permissions`／`tool_roots` 没有旧文件映射，只认 `rumi.config.json`。
//!
//! 密钥内容一律不外泄：报错只说键名与行列号，不带任何值。

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde::Deserialize;
use serde_json::Value;

/// 合并后的配置文件，放在数据目录下。
pub(crate) const CONFIG_FILE: &str = "rumi.config.json";
/// 合并后的密钥文件；权限建议 `0600`。
pub(crate) const KEY_FILE: &str = "rumi.key";

const LLM_KEY: (&str, &str) = ("llm", "llm.key");
const HUB_TOKEN: (&str, &str) = ("hub_token", "hub.token");
const GITHUB_TOKEN: (&str, &str) = ("github", "llm.token");
pub(crate) const KEY_SOURCES: [(&str, &str); 3] = [LLM_KEY, HUB_TOKEN, GITHUB_TOKEN];

pub(crate) const PERMISSIONS: (&str, Option<&str>) = ("permissions", None);
pub(crate) const PREFER_HUB: (&str, Option<&str>) = ("prefer_hub", Some("prefer-hub.json"));
pub(crate) const NOTIFY: (&str, Option<&str>) = ("notify", Some("notify.json"));
pub(crate) const RUNTIME: (&str, Option<&str>) = ("runtime", Some("llm.json"));
pub(crate) const TOOL_ROOTS: (&str, Option<&str>) = ("tool_roots", None);
/// 笔记前缀的注入口径（`rules.inject`）。没有旧文件映射；节缺失或非法时由
/// `agent::rule_notes` 整表回退内建缺省，不让升级或笔误把开场规则清空。
pub(crate) const RULES: (&str, Option<&str>) = ("rules", None);
/// 可调提示词文案（`prompts` 节，字段见 `prompts::texts::PromptTexts`）。没有旧文件
/// 映射；节缺失或非法时由 `prompts::texts` 整表回退内建缺省，不做逐条兜底。
pub(crate) const PROMPTS: (&str, Option<&str>) = ("prompts", None);

/// `rumi config show` 和 `migrate` 管理的顶层节；tool_roots 不作为独立节迁移。
pub(crate) const SECTIONS: [(&str, Option<&str>); 4] = [PERMISSIONS, PREFER_HUB, NOTIFY, RUNTIME];

/// `runtime` 节能写的字段名。`llm.json` 里同名字段仍然认（旧文件回落），
/// 但两边都写时以本文件为准。迁移与重叠判断都按这张表走。
pub(crate) const RUNTIME_FIELDS: [&str; 11] = [
    "turn_log_active_max_bytes",
    "turn_log_archive_max_bytes",
    "log_total_max_bytes",
    "card_goal_max_chars",
    "rule_notes_preamble_max_chars",
    "rule_notes_preamble_mode",
    "rule_notes_section_lead_max_chars",
    "rule_notes_scope",
    "shell_timeout_secs",
    "shell_timeout_max_secs",
    "llm_bin",
];

pub(crate) fn config_path(dir: &Path) -> PathBuf {
    dir.join(CONFIG_FILE)
}

pub(crate) fn key_path(dir: &Path) -> PathBuf {
    dir.join(KEY_FILE)
}

static WARNED: OnceLock<Mutex<Vec<String>>> = OnceLock::new();

/// 同一句提示进程内只出一次：TUI 每轮都会重读配置，不能刷屏。
pub(crate) fn warn_section_error(name: &str, detail: &str) {
    warn_once(
        &format!("section:{name}"),
        &format!("{CONFIG_FILE} 的 {name} 节无效（{detail}）"),
    );
}

fn warn_once(key: &str, message: &str) {
    {
        let mut seen = WARNED
            .get_or_init(|| Mutex::new(Vec::new()))
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if seen.iter().any(|known| known.as_str() == key) {
            return;
        }
        seen.push(key.to_string());
    }
    eprintln!("rumi 配置：{message}");
    crate::log_err_here(&format!("配置：{message}"));
}

/// 读 `{dir}/rumi.config.json` 里的一个节。
///
/// 返回 `None` 表示「新文件里没有这一节」或「整份文件读不了／格式不对」，
/// 有旧文件映射的节由调用方回落旧文件，没有映射的节用内建默认。
/// 整份坏了也只回落，不会连带别的节失败。
pub(crate) fn section(dir: &Path, (name, legacy): (&str, Option<&str>)) -> Option<Value> {
    let fallback = match legacy {
        Some(legacy) => format!("回落 {legacy}"),
        None => "该节不生效".to_string(),
    };
    let path = config_path(dir);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            warn_once(
                &format!("read:{name}"),
                &format!("{CONFIG_FILE} 读不了（{error}），{name} 节{fallback}"),
            );
            return None;
        }
    };
    let doc: Value = match serde_json::from_slice(&bytes) {
        Ok(doc) => doc,
        Err(error) => {
            warn_once(
                &format!("parse:{name}"),
                &format!(
                    "{CONFIG_FILE} 整份格式不对（第 {} 行第 {} 列），{name} 节{fallback}",
                    error.line(),
                    error.column()
                ),
            );
            return None;
        }
    };
    let Some(value) = doc.get(name).filter(|value| !value.is_null()) else {
        return None;
    };
    if name != RUNTIME.0 {
        if let Some(legacy) = legacy.filter(|legacy| dir.join(legacy).exists()) {
            warn_once(
                &format!("both:{name}"),
                &format!("{name} 节：{CONFIG_FILE} 与 {legacy} 同时存在，以 {CONFIG_FILE} 为准"),
            );
        }
    }
    Some(value.clone())
}

/// `runtime` 节：原 `llm.json` 里属于 rumi 自身的参数。
///
/// 单独用 wrapper struct 解析，`deny_unknown_fields` 只作用在本节：字段名写错时报的是
/// 「`rumi.config.json` 的 runtime 节 + 哪个字段」，既不会把 `llm.json` 的连接参数拖下水，
/// 也不会因为一个笔误让整份配置失效。
#[derive(Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Runtime {
    pub turn_log_active_max_bytes: Option<u64>,
    pub turn_log_archive_max_bytes: Option<u64>,
    /// `log/` 目录总量上限（字节）。Hub 清理直接读本节（`hub::prune`），不进 ChatConfig。
    pub log_total_max_bytes: Option<u64>,
    pub card_goal_max_chars: Option<u64>,
    pub rule_notes_preamble_max_chars: Option<u64>,
    pub rule_notes_preamble_mode: Option<String>,
    pub rule_notes_section_lead_max_chars: Option<u64>,
    pub rule_notes_scope: Option<String>,
    pub shell_timeout_secs: Option<u64>,
    pub shell_timeout_max_secs: Option<u64>,
    /// headless 命令（程序名或绝对路径）；环境变量 `RUMI_LLM_BIN` 优先。
    pub llm_bin: Option<String>,
}

impl Runtime {
    /// 把本节显式写了的字段盖到 `ChatConfig` 上；没写的保持 `llm.json` 或内建默认。
    pub(crate) fn apply(&self, config: &mut crate::agent::model_gateway::ChatConfig) {
        if let Some(value) = self.turn_log_active_max_bytes {
            config.turn_log_active_max_bytes = value;
        }
        if let Some(value) = self.turn_log_archive_max_bytes {
            config.turn_log_archive_max_bytes = value;
        }
        if let Some(value) = self.card_goal_max_chars {
            config.card_goal_max_chars = value;
        }
        if let Some(value) = self.rule_notes_preamble_max_chars {
            config.rule_notes_preamble_max_chars = value;
        }
        if let Some(value) = &self.rule_notes_preamble_mode {
            config.rule_notes_preamble_mode = value.clone();
        }
        if let Some(value) = self.rule_notes_section_lead_max_chars {
            config.rule_notes_section_lead_max_chars = value;
        }
        if let Some(value) = &self.rule_notes_scope {
            config.rule_notes_scope = value.clone();
        }
        if let Some(value) = self.shell_timeout_secs {
            config.shell_timeout_secs = value;
        }
        if let Some(value) = self.shell_timeout_max_secs {
            config.shell_timeout_max_secs = value;
        }
    }
}

/// 读 `runtime` 节。节坏了只提示一次并整节回落 `llm.json`，别的节不受影响。
pub(crate) fn runtime(dir: &Path) -> Option<Runtime> {
    runtime_with_legacy(dir, None)
}

/// 配置里的 headless 命令（`runtime.llm_bin`）；环境变量 `RUMI_LLM_BIN` 优先于它。
pub(crate) fn llm_bin(dir: &Path) -> Option<String> {
    runtime(dir)
        .and_then(|runtime| runtime.llm_bin)
        .map(|bin| bin.trim().to_string())
        .filter(|bin| !bin.is_empty())
}

pub(crate) fn runtime_with_legacy(dir: &Path, legacy_bytes: Option<&[u8]>) -> Option<Runtime> {
    let value = section(dir, RUNTIME)?;
    let runtime = match serde_json::from_value::<Runtime>(value.clone()) {
        Ok(runtime) => runtime,
        Err(error) => {
            warn_section_error("runtime", &format!("{error}；该节整节回落 llm.json"));
            return None;
        }
    };
    let read_legacy;
    let legacy_bytes = match legacy_bytes {
        Some(bytes) => Some(bytes),
        None => {
            read_legacy = std::fs::read(dir.join(RUNTIME.1.expect("runtime 保留 llm.json 回落")))
                .ok();
            read_legacy.as_deref()
        }
    };
    if let Some(overlap) = legacy_bytes.and_then(|bytes| runtime_overlap(bytes, &value)) {
        warn_once(
            "runtime:both",
            &format!("runtime 节与 llm.json 都写了 {overlap}，以 {CONFIG_FILE} 为准"),
        );
    }
    Some(runtime)
}

/// `runtime` 节与 `llm.json` 都写了的字段，顿号连成一句给提示用。
fn runtime_overlap(legacy_bytes: &[u8], section: &Value) -> Option<String> {
    let llm: Value = serde_json::from_slice(legacy_bytes).ok()?;
    let mut both: Vec<&str> = RUNTIME_FIELDS
        .iter()
        .copied()
        .filter(|field| section.get(*field).is_some() && llm.get(*field).is_some())
        .collect();
    both.sort_unstable();
    (!both.is_empty()).then(|| both.join("、"))
}

/// `rumi.key` 里的一个密钥。
///
/// 文件缺失、不是 JSON 对象、键缺失或为空：一律 `None`，由调用方回落旧文件。
/// 报错只说键名与行列号 —— 密钥内容不进日志、不进回执。
pub(crate) fn secret(dir: &Path, key: &str) -> Option<String> {
    let path = key_path(dir);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            warn_once(
                &format!("key:read:{key}"),
                &format!("{KEY_FILE} 读不了（{error}），{key} 回落旧文件"),
            );
            return None;
        }
    };
    let doc: Value = match serde_json::from_slice(&bytes) {
        Ok(doc) => doc,
        Err(error) => {
            warn_once(
                &format!("key:parse:{key}"),
                &format!(
                    "{KEY_FILE} 格式不对（第 {} 行第 {} 列，须是 JSON 对象），{key} 回落旧文件",
                    error.line(),
                    error.column()
                ),
            );
            return None;
        }
    };
    let text = doc.get(key)?;
    let Some(text) = text.as_str().map(str::trim).filter(|text| !text.is_empty()) else {
        warn_once(
            &format!("key:empty:{key}"),
            &format!("{KEY_FILE} 的 {key} 须为非空字符串，该项回落旧文件"),
        );
        return None;
    };
    Some(text.to_string())
}

/// hub 口令：先 `rumi.key` 的 `hub_token`，再 `{dir}/hub.token` 文件（保留的回落）。
pub(crate) fn hub_token(dir: &Path) -> Option<String> {
    secret_or_legacy(dir, HUB_TOKEN)
}

/// LLM 密钥：先 `rumi.key` 的 `llm`，再 `key_file` 指的文件（默认 `~/.rumi/llm.key`）。
pub(crate) fn llm_key(dir: Option<&Path>, key_file: &str) -> Result<String, String> {
    if let Some(key) = dir.and_then(|dir| secret(dir, LLM_KEY.0)) {
        return Ok(key);
    }
    let path = home_path(key_file).ok_or("HOME 未设置")?;
    load_legacy_key(&path)
        .map_err(|error| format!("llm.key 读不了：{error}"))?
        .ok_or_else(|| "llm.key 为空".into())
}

/// GitHub 令牌：先 `rumi.key` 的 `github`，再 `{dir}/llm.token`（原先唯一的来源）。
pub(crate) fn github_token(dir: &Path) -> Option<String> {
    secret_or_legacy(dir, GITHUB_TOKEN)
}

fn secret_or_legacy(dir: &Path, (key, legacy): (&str, &str)) -> Option<String> {
    secret(dir, key).or_else(|| read_legacy_key(&dir.join(legacy)))
}

pub(crate) fn read_legacy_key(path: &Path) -> Option<String> {
    load_legacy_key(path).ok().flatten()
}

fn load_legacy_key(path: &Path) -> std::io::Result<Option<String>> {
    let text = std::fs::read_to_string(path)?;
    let text = text.trim();
    Ok((!text.is_empty()).then(|| text.to_string()))
}

/// `~/x` 展开成 `$HOME/x`，其余原样。
fn home_path(path: &str) -> Option<PathBuf> {
    match path.strip_prefix("~/") {
        Some(rest) => {
            let home = std::env::var_os("HOME")?;
            Some(PathBuf::from(home).join(rest))
        }
        None => Some(PathBuf::from(path)),
    }
}

/// 四个节与三个密钥各自由哪份文件在生效，`rumi config show` 用。
pub(crate) fn describe_sources(dir: &Path) -> Vec<String> {
    let mut lines = Vec::new();
    for source @ (name, legacy) in SECTIONS {
        let from_new = section(dir, source).is_some();
        let legacy_existed = legacy.filter(|legacy| dir.join(legacy).exists());
        let source = match (from_new, legacy_existed) {
            (true, Some(legacy)) => format!("{CONFIG_FILE}（{legacy} 也在，新文件优先）"),
            (true, None) => CONFIG_FILE.to_string(),
            (false, Some(legacy)) => legacy.to_string(),
            (false, None) => "内建默认".to_string(),
        };
        lines.push(format!("{name} 节：{source}"));
    }
    for (key, legacy) in KEY_SOURCES {
        let source = if secret(dir, key).is_some() {
            KEY_FILE.to_string()
        } else if dir.join(legacy).exists() {
            legacy.to_string()
        } else {
            "未配置".to_string()
        };
        lines.push(format!("密钥 {key}：{source}"));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rumi-config-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    /// 一节坏不拖累别的节：缺 runtime 节时其它节照读。
    #[test]
    fn sections_parse_independently() {
        let dir = temp_dir("sections");
        std::fs::write(
            config_path(&dir),
            r#"{"prefer_hub":{"host":"127.0.0.1"},"runtime":{"card_goal_max_chars":6000}}"#,
        )
        .expect("写配置");
        assert!(section(&dir, PREFER_HUB).is_some());
        assert!(section(&dir, NOTIFY).is_none());
        assert_eq!(
            runtime(&dir).and_then(|runtime| runtime.card_goal_max_chars),
            Some(6000)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 整份 JSON 坏了只回落，不 panic 也不连带。
    #[test]
    fn broken_file_falls_back() {
        let dir = temp_dir("broken");
        std::fs::write(config_path(&dir), "{ not json").expect("写坏配置");
        assert!(section(&dir, PERMISSIONS).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// runtime 节缺省时返回 None，不覆盖 llm.json 的值。
    #[test]
    fn runtime_absent_returns_none() {
        let dir = temp_dir("runtime");
        assert!(runtime(&dir).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// runtime 节只认自己的字段，写错字段名整节回落而不是带病生效。
    #[test]
    fn runtime_unknown_field_is_rejected() {
        let dir = temp_dir("runtime-typo");
        std::fs::write(config_path(&dir), r#"{"runtime":{"turn_log_max":1}}"#).expect("写配置");
        assert!(runtime(&dir).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 密钥：新文件优先，键缺失回落旧文件；空白当没配。
    #[test]
    fn secrets_prefer_new_file() {
        let dir = temp_dir("secrets");
        std::fs::write(key_path(&dir), r#"{"hub_token":"new-token","llm":"  "}"#).expect("写密钥");
        std::fs::write(dir.join("hub.token"), "old-token").expect("写旧口令");
        std::fs::write(dir.join("custom.key"), " old-key\n").expect("写旧密钥");
        assert_eq!(hub_token(&dir).as_deref(), Some("new-token"));
        let llm_file = dir.join("custom.key").display().to_string();
        assert_eq!(llm_key(Some(&dir), &llm_file).unwrap(), "old-key");
        assert_eq!(llm_key(None, &llm_file).unwrap(), "old-key");
        assert_eq!(secret(&dir, "github"), None);
        std::fs::write(key_path(&dir), r#"{"llm":" new-key "}"#).expect("写新密钥");
        assert_eq!(llm_key(Some(&dir), &llm_file).unwrap(), "new-key");
        std::fs::write(&llm_file, " \n").expect("清空旧密钥");
        assert_eq!(llm_key(None, &llm_file).unwrap_err(), "llm.key 为空");
        std::fs::remove_file(&llm_file).unwrap();
        assert!(llm_key(None, &llm_file)
            .unwrap_err()
            .starts_with("llm.key 读不了："));
        assert_eq!(llm_key(Some(&dir), &llm_file).unwrap(), "new-key");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
