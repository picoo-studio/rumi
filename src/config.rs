//! 本机平台细节配置：`~/.rumi/config.json`（不进源码，改完重启生效；`panel_percent` 例外，改完当场生效）。
//! 认四样：`agent_name`（会话里自称的名字；由装进来的那层声明，没声明就用 `rumi`）、
//! `mentions_file`（`@` 候选名单：每行一个可 @ 的名字的 JSON 文件；默认 `~/.rumi/executors/collab/agents.json`）、
//! `goals_file`（`#` 目标候选名册：非归档目标的 JSON 文件；默认 `~/.rumi/executors/manas/data/board/goals.json`）、
//! `paths`（运行目录覆盖：键 `logs`／`cache`／`history`／`inbox`／`notify`／`dicts`／`tmux`，`~/…` 按 HOME 展开；
//! 没配就落在 `<数据目录>/<同名目录>`）、
//! `panel_percent`（右侧面板占屏宽的百分比，默认 75，限 20～90；热加载，改完不用重启）。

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

/// 右侧面板占屏宽百分比的默认值与上下限。
pub(crate) const PANEL_PERCENT_DEFAULT: u16 = 75;
pub(crate) const PANEL_PERCENT_MIN: u16 = 20;
pub(crate) const PANEL_PERCENT_MAX: u16 = 90;

/// 从 `panel_percent` 字段解百分比：数字或数字串都认；缺值／坏值→默认；越界钳到 20～90。
fn panel_percent_of(v: Option<&serde_json::Value>) -> u16 {
    let raw = match v {
        Some(serde_json::Value::Number(n)) => n.as_f64(),
        Some(serde_json::Value::String(s)) => s.trim().parse::<f64>().ok(),
        _ => None,
    };
    match raw {
        Some(n) => (n.round() as i64).clamp(PANEL_PERCENT_MIN as i64, PANEL_PERCENT_MAX as i64) as u16,
        None => PANEL_PERCENT_DEFAULT,
    }
}

/// 右侧面板占屏宽百分比（`~/.rumi/config.json` 的 `panel_percent`，默认 75）。
/// **热加载**：文件 mtime 变了就重读（500ms 内最多 stat 一次），改完不用重启 TUI。
pub(crate) fn panel_percent() -> u16 {
    use std::sync::Mutex;
    use std::time::{Duration, Instant, SystemTime};
    static CACHE: Mutex<Option<(Option<SystemTime>, Instant, u16)>> = Mutex::new(None);
    let path = crate::data_dir().map(|d| d.join("config.json"));
    let stamp = path.as_ref().and_then(|p| std::fs::metadata(p).ok()).and_then(|m| m.modified().ok());
    let mut guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((cached, checked, val)) = *guard
        && cached == stamp && checked.elapsed() < Duration::from_millis(500)
    {
        return val;
    }
    let val = path.as_ref()
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .map(|v| panel_percent_of(v.get("panel_percent")))
        .unwrap_or(PANEL_PERCENT_DEFAULT);
    *guard = Some((stamp, Instant::now(), val));
    val
}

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

    #[test]
    fn panel_percent_reads_number_or_string_and_clamps() {
        let j = |s: &str| -> serde_json::Value { serde_json::from_str(s).unwrap() };
        assert_eq!(panel_percent_of(j(r#"{"panel_percent":60}"#).get("panel_percent")), 60, "数字直接认");
        assert_eq!(panel_percent_of(j(r#"{"panel_percent":"60"}"#).get("panel_percent")), 60, "数字串也认");
        assert_eq!(panel_percent_of(j(r#"{"panel_percent":62.6}"#).get("panel_percent")), 63, "小数四舍五入");
        assert_eq!(panel_percent_of(j(r#"{"panel_percent":5}"#).get("panel_percent")), PANEL_PERCENT_MIN, "太小钳到 20");
        assert_eq!(panel_percent_of(j(r#"{"panel_percent":99}"#).get("panel_percent")), PANEL_PERCENT_MAX, "太大钳到 90");
        assert_eq!(panel_percent_of(None), PANEL_PERCENT_DEFAULT, "没配就是 75");
        assert_eq!(panel_percent_of(j(r#"{"panel_percent":"wide"}"#).get("panel_percent")), PANEL_PERCENT_DEFAULT, "坏值回落默认");
    }
}
