//! 本机平台细节配置：`~/.rumi/config.json`（不进源码，改完重启生效）。
//! 认三样：`agent_name`（会话里自称的名字；由装进来的那层声明，没声明就用 `rumi`）、
//! `mentions_file`（`@` 候选名单：每行一个可 @ 的名字的 JSON 文件；默认 `~/.rumi/executors/collab/agents.json`）、
//! `goals_file`（`#` 目标候选名册：非归档目标的 JSON 文件；默认 `~/.rumi/executors/manas/data/board/goals.json`）、
//! `paths`（运行目录覆盖：键 `logs`／`cache`／`history`／`inbox`／`notify`／`dicts`／`tmux`，`~/…` 按 HOME 展开；
//! 没配就落在 `<数据目录>/<同名目录>`）。

use std::path::PathBuf;
use std::sync::OnceLock;

fn conf() -> &'static serde_json::Value {
    static CONF: OnceLock<serde_json::Value> = OnceLock::new();
    CONF.get_or_init(|| {
        let Some(path) = crate::data_dir().map(|d| d.join("config.json")) else { return serde_json::Value::Null };
        std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(serde_json::Value::Null)
    })
}

fn str_of(v: Option<&serde_json::Value>) -> Option<String> {
    v.and_then(serde_json::Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

fn value(key: &str) -> Option<String> { str_of(conf().get(key)) }

/// `~/…` 按 HOME 展开，其余原样。
fn expand(s: &str) -> PathBuf {
    match s.strip_prefix("~/") {
        Some(rest) => std::env::var_os("HOME").map(|h| PathBuf::from(h).join(rest)).unwrap_or_else(|| PathBuf::from(s)),
        None => PathBuf::from(s),
    }
}

/// 会话里自称的名字：`~/.rumi/config.json` 的 `agent_name`（由装进来的那层声明，如 manas）；没声明就用 `rumi`。
/// 若配了 `agent_version_file`（如 `~/.../VERSION`），自动拼成 `名字 (版本)`，免得每次发版都要改 config.json。
pub(crate) fn agent_name() -> String {
    let name = value("agent_name").unwrap_or_else(|| "rumi".to_string());
    if let Some(vf) = value("agent_version_file")
        && let Ok(ver) = std::fs::read_to_string(expand(&vf))
        && let Some(ver) = Some(ver.trim()).filter(|s| !s.is_empty())
    {
        return format!("{name} ({ver})");
    }
    name
}

/// 变更类工具（写／改／删／shell）执行前要不要先问用户：默认问；
/// `RUMI_APPROVAL=full` 或 `~/.rumi/config.json` 的 `approval: "full"` 切回全权（本会话按 `a` 也可放行）。
pub(crate) fn approval_ask() -> bool {
    let off = |s: &str| matches!(s.trim().to_ascii_lowercase().as_str(), "full" | "off" | "never" | "0" | "false");
    if let Ok(v) = std::env::var("RUMI_APPROVAL") && !v.trim().is_empty() { return !off(&v); }
    !value("approval").is_some_and(|v| off(&v))
}

/// `@` 候选名单文件（JSON，`{"agents":[{"agent_id":"…","host_type":"…","effective_status":"online",…}]}`）：
/// `RUMI_MENTIONS_FILE` 环境变量 > `~/.rumi/config.json` 的 `mentions_file`；都没配 →
/// `<数据目录>/executors/collab/agents.json`（文件不存在就只是没有候选，不报错）。
pub(crate) fn mentions_file() -> Option<PathBuf> {
    if let Some(v) = std::env::var("RUMI_MENTIONS_FILE").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) { return Some(expand(&v)); }
    if let Some(v) = value("mentions_file") { return Some(expand(&v)); }
    crate::data_dir().map(|d| d.join("executors").join("collab").join("agents.json"))
}

/// `#` 目标候选名册（JSON，`{"goals":[{"id":1,"phase":"active","title":"…","rounds":184,"max_rounds":256}]}`）：
/// `RUMI_GOALS_FILE` 环境变量 > `~/.rumi/config.json` 的 `goals_file`；都没配 →
/// `<数据目录>/executors/manas/data/board/goals.json`（manas 的 goals_board.py 写；文件不存在就只是没有候选）。
pub(crate) fn goals_file() -> Option<PathBuf> {
    if let Some(v) = std::env::var("RUMI_GOALS_FILE").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) { return Some(expand(&v)); }
    if let Some(v) = value("goals_file") { return Some(expand(&v)); }
    crate::data_dir().map(|d| d.join("executors").join("manas").join("data").join("board").join("goals.json"))
}

/// 从已解析的配置里取 `paths.<key>`（纯函数，单测直接喂 JSON）。
fn paths_in(conf: &serde_json::Value, key: &str) -> Option<PathBuf> {
    str_of(conf.get("paths")?.get(key)).map(|s| expand(&s))
}

/// 运行目录覆盖：`~/.rumi/config.json` 的 `paths.<key>`；没配就是 `None`（调用方回落默认位置）。
pub(crate) fn paths(key: &str) -> Option<PathBuf> { paths_in(conf(), key) }

/// 取一个运行目录：`paths.<key>` → `<数据目录>/<sub>`（连数据目录都定不到就 `None`）。
pub(crate) fn dir(key: &str, sub: &str) -> Option<PathBuf> {
    if let Some(p) = paths(key) { return Some(p); }
    crate::data_dir().map(|d| d.join(sub))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_reads_nested_keys_and_expands_home() {
        let c: serde_json::Value = serde_json::from_str(r#"{"paths":{"logs":"~/logs-rumi","cache":"/tmp/rc","notes":"  "}}"#).unwrap();
        assert_eq!(paths_in(&c, "logs"), std::env::var_os("HOME").map(|h| PathBuf::from(h).join("logs-rumi")), "~/ 展开成 HOME");
        assert_eq!(paths_in(&c, "cache"), Some(PathBuf::from("/tmp/rc")), "绝对路径原样");
        assert_eq!(paths_in(&c, "notes"), None, "空串当没配");
        assert_eq!(paths_in(&c, "inbox"), None, "没这个键就是 None");
        assert_eq!(paths_in(&serde_json::Value::Null, "logs"), None, "没有 paths 段");
        let flat: serde_json::Value = serde_json::from_str(r#"{"logs":"/tmp/old"}"#).unwrap();
        assert_eq!(paths_in(&flat, "logs"), None, "顶层同名键不算（只认 paths 段）");
    }
}
