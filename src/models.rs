//! 网关模型清单与「当前模型」共享槽：`/model` 切模型只改这里，`turn::ContextHook` 在每次模型调用前
//! 用 `ModelSelectionAction::Select(标签)` 挑它（路由在 build 时全部注册好），因此切换不重建 agent、
//! 不丢上下文，下一轮就生效。
//! 清单来自网关 `GET {base_url}/models`（`id` ＋ `display_name`），拿不到时调用方就只留当前模型一条。

use std::time::Duration;

/// 一个可选模型：`id` 是网关认的模型名（同时是注册给 rig 的路由标签），`name` 是人看的名（`display_name`，缺就用 id）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ModelOption { pub id: String, pub name: String }

/// 当前模型标签：TUI 的 `/model` 改写它，`ContextHook` 每轮读它（同一个 `Arc`）。
pub(crate) type CurrentModel = std::sync::Arc<std::sync::Mutex<String>>;

/// TUI 拿到的两样东西：可选清单 ＋ 当前模型槽。
pub(crate) struct ModelCtl { pub options: Vec<ModelOption>, pub current: CurrentModel }

/// 从 `/models` 响应体解析清单：`data[].id`（非空、去重、保持顺序）；`display_name` 缺或空白就用 id。
pub(crate) fn parse_models(body: &serde_json::Value) -> Vec<ModelOption> {
    let mut out: Vec<ModelOption> = Vec::new();
    for m in body.get("data").and_then(serde_json::Value::as_array).into_iter().flatten() {
        let Some(id) = m.get("id").and_then(serde_json::Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else { continue };
        if out.iter().any(|o| o.id == id) { continue; }
        let name = m.get("display_name").and_then(serde_json::Value::as_str).map(str::trim).filter(|s| !s.is_empty()).unwrap_or(id);
        out.push(ModelOption { id: id.to_string(), name: name.to_string() });
    }
    out
}

/// `GET {base_url}/models` → 模型清单（拿不到就报错，调用方决定怎么回落）。
pub(crate) async fn gateway_models(base_url: &str) -> anyhow::Result<Vec<ModelOption>> {
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let body: serde_json::Value = reqwest::Client::new().get(&url).timeout(Duration::from_secs(5)).send().await?.error_for_status()?.json().await?;
    let out = parse_models(&body);
    anyhow::ensure!(!out.is_empty(), "网关返回的数据里没有模型 id：{url}");
    Ok(out)
}

/// `/model` 的参数 → 清单里的一条：完整 id 优先，其次唯一后缀（`deepseek-v4-pro` → `qwenwork-enterprise/deepseek-v4-pro`）
/// 或显示名；撞多个、找不到都报错（错误里带候选，省得再敲一次 `/model`）。
pub(crate) fn resolve<'a>(options: &'a [ModelOption], typed: &str) -> Result<&'a ModelOption, String> {
    let typed = typed.trim();
    if let Some(m) = options.iter().find(|m| m.id == typed) { return Ok(m); }
    let suffix = format!("/{typed}");
    let hits: Vec<&ModelOption> = options.iter()
        .filter(|m| m.id.ends_with(&suffix) || m.name.eq_ignore_ascii_case(typed))
        .collect();
    match hits.len() {
        1 => Ok(hits[0]),
        0 => Err(format!("没有这个模型：{typed}（输入 /model 看可用清单）")),
        _ => Err(format!("`{typed}` 对上多个模型：{}（写完整 id）", hits.iter().map(|m| m.id.as_str()).collect::<Vec<_>>().join("、"))),
    }
}

/// 把 `model` 并进已有的 llm.json 值（其它键原样保留；纯函数，单测直接喂 JSON）。
pub(crate) fn with_model(existing: serde_json::Value, model: &str) -> serde_json::Value {
    let mut obj = match existing { serde_json::Value::Object(map) => map, _ => serde_json::Map::new() };
    obj.insert("model".into(), serde_json::Value::String(model.to_string()));
    serde_json::Value::Object(obj)
}

/// 写回 `~/.rumi/llm.json`：（可选的 `base_url` 只在文件里没有 `url` 时补上）＋ `model`，其它键原样保留。
fn write_llm(model: &str, base_url: Option<&str>) -> Result<std::path::PathBuf, String> {
    let dir = crate::data_dir().ok_or_else(|| "找不到 HOME，写不了 ~/.rumi/llm.json".to_string())?;
    let path = dir.join("llm.json");
    let existing = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok()).unwrap_or_default();
    let mut doc = with_model(existing, model);
    if let Some(base) = base_url {
        let obj = doc.as_object_mut().ok_or_else(|| "llm.json 不是对象".to_string())?;
        obj.entry("url".to_string()).or_insert_with(|| serde_json::Value::String(format!("{}/chat/completions", base.trim_end_matches('/'))));
    }
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let text = serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?;
    std::fs::write(&path, text + "\n").map_err(|e| e.to_string())?;
    Ok(path)
}

/// 把解析到的模型名（以及缺的 url）回填进 `~/.rumi/llm.json`，下次直接命中、不再拉 `/models`。
/// 思考状态转写用模型（`RUMI_THINK_MODEL` > `llm.json` 的 `models.think` > 默认 `llm/sh-Qwen3.8-Flash-Next-FP8`）。
const DEFAULT_THINK_MODEL: &str = "llm/sh-Qwen3.8-Flash-Next-FP8";

pub(crate) fn think_model_in(llm: &serde_json::Value) -> String {
    if let Ok(v) = std::env::var("RUMI_THINK_MODEL") && !v.trim().is_empty() { return v.trim().to_string(); }
    llm.get("models").and_then(|m| m.get("think")).and_then(serde_json::Value::as_str).map(str::trim).filter(|s| !s.is_empty()).unwrap_or(DEFAULT_THINK_MODEL).to_string()
}

pub(crate) fn think_model() -> &'static str {
    static THINK: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    THINK.get_or_init(|| {
        let llm = crate::data_dir()
            .and_then(|d| std::fs::read_to_string(d.join("llm.json")).ok())
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .unwrap_or_default();
        think_model_in(&llm)
    })
}

pub(crate) fn backfill_llm(base_url: &str, model: &str) { let _ = write_llm(model, Some(base_url)); }

/// `/model` 切换后写回 `model`（下次启动直接用它）；返回写到的文件，失败给一句为什么。
/// 单测不碰真 `~/.rumi`（合并与保留其它键的逻辑由 `with_model` 那几条单测盯）。
#[cfg(not(test))]
pub(crate) fn save_current(model: &str) -> Result<std::path::PathBuf, String> { write_llm(model, None) }

#[cfg(test)]
pub(crate) fn save_current(_model: &str) -> Result<std::path::PathBuf, String> { Ok(std::path::PathBuf::from("/dev/null")) }

#[cfg(test)]
mod tests {
    use super::*;

    fn opts(pairs: &[(&str, &str)]) -> Vec<ModelOption> {
        pairs.iter().map(|(id, name)| ModelOption { id: id.to_string(), name: name.to_string() }).collect()
    }

    #[test]
    fn parse_models_keeps_order_dedups_and_falls_back_to_id() {
        let body = serde_json::json!({"data":[
            {"id":"a/x","display_name":"  X  "},
            {"id":"a/x","display_name":"重复的跳过"},
            {"id":"  "},
            {"id":"b/y"}
        ]});
        assert_eq!(parse_models(&body), opts(&[("a/x", "X"), ("b/y", "b/y")]), "去重、去空白、没 display_name 就用 id");
        assert!(parse_models(&serde_json::json!({})).is_empty());
        assert_eq!(parse_models(&serde_json::json!({"data":[{"id":"a"},{"id":"b"}]})).first().map(|m| m.id.as_str()), Some("a"), "清单第一个就是没配模型名时拿的那个");
    }

    #[test]
    fn resolve_matches_exact_then_unique_suffix_or_name() {
        let list = opts(&[
            ("qwenwork-enterprise/deepseek-flash", "DeepSeek V4.1 Flash"),
            ("qwenwork-enterprise/deepseek-v4-pro", "DeepSeek V4 Pro"),
            ("copilot/gpt-5.3-codex", "GPT-5.3 Codex"),
        ]);
        assert_eq!(resolve(&list, "copilot/gpt-5.3-codex").unwrap().name, "GPT-5.3 Codex", "完整 id 直接命中");
        assert_eq!(resolve(&list, "deepseek-v4-pro").unwrap().id, "qwenwork-enterprise/deepseek-v4-pro", "唯一后缀");
        assert_eq!(resolve(&list, "gpt-5.3 codex").unwrap().id, "copilot/gpt-5.3-codex", "显示名（不分大小写）");
        assert!(resolve(&list, "deepseek").unwrap_err().contains("没有这个模型"), "前缀不算（不是唯一后缀）：{:?}", resolve(&list, "deepseek").unwrap_err());

        let dup = opts(&[("a/flash", "A"), ("b/flash", "B")]);
        let err = resolve(&dup, "flash").unwrap_err();
        assert!(err.contains("a/flash") && err.contains("b/flash"), "歧义要把候选写出来：{err}");
    }

    #[test]
    fn with_model_overwrites_only_the_model_key() {
        let base = serde_json::json!({"url":"http://x/v1/chat/completions","model":"old","params":{"reasoning_effort":"low"}});
        let v = with_model(base, "new");
        assert_eq!(v["model"], "new");
        assert_eq!(v["url"], "http://x/v1/chat/completions", "其它键原样保留");
        assert_eq!(v["params"]["reasoning_effort"], "low");
        assert_eq!(with_model(serde_json::Value::Null, "m")["model"], "m", "没有旧文件也能建起来");
    }

    #[test]
    fn think_model_reads_llm_json_with_default_fallback() {
        assert_eq!(think_model_in(&serde_json::json!({"models": {"think": "custom/flash"}})), "custom/flash");
        assert_eq!(think_model_in(&serde_json::json!({"models": {"think": "  "}})), DEFAULT_THINK_MODEL);
        assert_eq!(think_model_in(&serde_json::Value::Null), DEFAULT_THINK_MODEL);
    }
}
