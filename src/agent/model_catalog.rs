//! 运行时取网关模型清单，作为「可用模型」块注入开场提示。
//!
//! 名称只来自 `GET {base}/models`，不写死在提示词里；取不到时给一句降级提示，
//! 让模型沿用 `llm.json` 的 model 而不是自己拼别名。

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// 清单缓存时长：网关加模型后最多这么晚才出现在提示里。
const CACHE_TTL: Duration = Duration::from_secs(600);
/// 取失败后的冷却，避免每轮都等超时。
const FAIL_TTL: Duration = Duration::from_secs(60);
const FETCH_TIMEOUT: Duration = Duration::from_secs(8);
/// 提示里最多列多少个 id，防止超大清单把 preamble 撑爆。
const MAX_IDS: usize = 40;

enum State {
    Fresh(Vec<String>, Instant),
    Failed(Instant),
}

static CACHE: Mutex<Option<(String, State)>> = Mutex::new(None);

/// 取当前可用模型 id；拿不到就是空列表（调用方按降级渲染）。
pub(crate) async fn available_ids(base_url: &str, key: &str) -> Vec<String> {
    if let Some(ids) = memory(base_url) {
        return ids;
    }
    let (ids, ok) = match fetch(base_url, key).await {
        Ok(ids) if !ids.is_empty() => (ids, true),
        _ => (Vec::new(), false),
    };
    record(base_url, &ids, ok);
    ids
}

fn memory(base_url: &str) -> Option<Vec<String>> {
    let guard = CACHE.lock().ok()?;
    let (base, state) = guard.as_ref()?;
    if base != base_url {
        return None;
    }
    match state {
        State::Fresh(ids, at) if at.elapsed() < CACHE_TTL => Some(ids.clone()),
        State::Fresh(_, _) => None,
        State::Failed(at) if at.elapsed() < FAIL_TTL => Some(Vec::new()),
        State::Failed(_) => None,
    }
}

fn record(base_url: &str, ids: &[String], ok: bool) {
    let Ok(mut guard) = CACHE.lock() else {
        return;
    };
    let state = if ok {
        State::Fresh(ids.to_vec(), Instant::now())
    } else {
        State::Failed(Instant::now())
    };
    *guard = Some((base_url.to_string(), state));
}

async fn fetch(base_url: &str, key: &str) -> Result<Vec<String>, String> {
    let client = reqwest::Client::builder()
        .timeout(FETCH_TIMEOUT)
        .build()
        .map_err(|error| format!("模型清单客户端建不起来：{error}"))?;
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let response = client
        .get(url)
        .bearer_auth(key)
        .send()
        .await
        .map_err(|error| format!("模型清单请求失败：{error}"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("模型清单接口返回 {status}"));
    }
    let body = response
        .text()
        .await
        .map_err(|error| format!("模型清单响应读不了：{error}"))?;
    parse_ids(&body)
}

/// 解析 OpenAI 兼容的 `{"data":[{"id":..}]}`，按 id 排序去重。
pub(crate) fn parse_ids(body: &str) -> Result<Vec<String>, String> {
    let value: serde_json::Value =
        serde_json::from_str(body).map_err(|error| format!("模型清单不是 JSON：{error}"))?;
    let data = value
        .get("data")
        .and_then(|data| data.as_array())
        .ok_or_else(|| "模型清单缺 data 数组".to_string())?;
    let mut ids: Vec<String> = data
        .iter()
        .filter_map(|item| item.get("id").and_then(|id| id.as_str()))
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .collect();
    ids.sort();
    ids.dedup();
    Ok(ids)
}

/// 开场提示里的「可用模型」块；清单为空时给降级说明。
pub(crate) fn block(ids: &[String]) -> String {
    let mut text = String::from("## 可用模型\n");
    if ids.is_empty() {
        text.push_str("- 清单这次没取到（网关 /models 无响应或没配）：沿用 llm.json 里的 model，不自拼别名。\n");
        return text;
    }
    text.push_str(
        "- 调用模型只能从下面这些 id 原样复制，不自拼别名；报 unknown/no model 就换成其中一个。\n",
    );
    for id in ids.iter().take(MAX_IDS) {
        text.push_str("- ");
        text.push_str(id);
        text.push('\n');
    }
    if ids.len() > MAX_IDS {
        text.push_str("- 还有更多 id 未列出：不确定时先查清单再调用。\n");
    }
    text
}

