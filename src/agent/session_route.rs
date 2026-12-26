//! 会话线首轮路由：把「建不建卡」从超限兜底提成首轮唯一的决策点。
//!
//! 会话线（chat／foreground）第一轮先做一次短分类，三选一：
//! `reply` 问句、咨询、确认，照常回话；`inline` 只读查证、清点、核对，当轮就地办完；
//! `handoff` 要改代码、一轮做不完或会话线权限不够，当轮建卡交出去。
//! 分类过程不外露：判成 reply/inline 照旧进对话循环（只在开场末尾补一句去向），
//! 判成 handoff 不进循环，直接按当前会话轮建卡（已有在办卡就续办到那张）；回给用户的一句由 rig_loop 按用户这句话短推理生成，回落句也带上用户这件事的摘要与本轮进展，不再有全员同一句的固定兜底。
//! 分类超时、失败或解析不出来都按 inline 走原路，路由本身不挡回话。
//!
//! 中途出口另有两处：会话轮里模型自己建卡／续办成功即当轮停止（`rig_hook::HANDOFF_STOP`，
//! 由 `rig_loop` 收尾）；会话轮里点了会话线没授权的工具（权限不够）时，`rig_loop` 就地
//! 按这里给出的 handoff 交接，不等轮次／时间上限。

use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};

use crate::agent::rig_memory::HistoryTurn;
use crate::agent::model_gateway::ChatConfig;
use crate::ledger::task::{self, TaskOrigin};

/// 短分类自己的时限：判不出来就退回原路，不让用户干等。
pub(crate) const ROUTE_SECS: u64 = 15;
/// 喂给分类的当前这句话上限（字符）。
pub(crate) const PROMPT_MAX_CHARS: usize = 800;
/// 喂给分类的最近对话条数与单条上限（字符）。
pub(crate) const RECENT_TURNS: usize = 6;
pub(crate) const RECENT_TURN_MAX_CHARS: usize = 240;
/// 喂给分类的在办卡张数上限（够认出续办即可）。
pub(crate) const OPEN_CARDS: usize = 20;
pub(crate) const OPEN_CARD_TITLE_MAX_CHARS: usize = 60;

/// 纯状态问句才读已落盘快照：不把“继续做/改/发/查/为什么”等动作或诊断请求误当查进度。
pub(crate) fn is_status_query(prompt: &str) -> bool {
    let normalized: String = prompt
        .trim()
        .to_lowercase()
        .chars()
        .filter(|ch| !ch.is_whitespace() && !"，。！？,.!?:：;；、\"'“”‘’（）()".contains(*ch))
        .collect();
    if normalized.is_empty() || normalized.chars().count() > 48 {
        return false;
    }
    const STATUS: &[&str] = &[
        "怎么样", "咋样", "怎样", "还好", "什么情况", "情况如何", "进展", "进度",
        "卡点", "卡在哪", "需要我", "在干嘛", "在做什么", "忙什么", "怎样了",
    ];
    if !STATUS.iter().any(|word| normalized.contains(word)) {
        return false;
    }
    const ACTION: &[&str] = &[
        "帮我", "继续", "接着", "推进", "催", "改", "发", "去做", "做一下", "处理", "修复",
        "安排", "停", "启动", "开始", "重跑", "重试", "查一下", "看看", "检查", "分析",
        "确认", "告诉", "解释", "为什么", "为何", "怎么改", "怎么办", "怎么处理", "怎么回事",
        "怎么做", "怎么弄", "怎么不", "怎么还", "哪个", "哪些", "是谁", "多久", "什么时候",
        "能不能", "可以吗", "行吗", "是否", "请", "麻烦", "不要", "别", "记", "写", "删",
        "提交", "部署", "验证", "测试", "把", "让", "给", "问", "联系", "跟进", "完成",
        "搞定", "同意", "可以按", "选", "重启", "恢复", "查看", "登录", "授权",
    ];
    !ACTION.iter().any(|word| normalized.contains(word))
}

fn human_age(ms: u64) -> String {
    let seconds = ms / 1000;
    if seconds < 60 {
        "刚刚".into()
    } else if seconds < 3600 {
        format!("{} 分钟前", seconds / 60)
    } else {
        format!("{} 小时 {} 分钟前", seconds / 3600, (seconds % 3600) / 60)
    }
}

fn human_wait(ms: u64) -> String {
    if ms == 0 {
        return "已到复查时间，正在处理".into();
    }
    let seconds = ms / 1000;
    if seconds < 60 {
        "不到 1 分钟".into()
    } else if seconds < 3600 {
        format!("约 {} 分钟", seconds / 60)
    } else {
        format!("约 {} 小时", seconds / 3600)
    }
}

fn snapshot_reply(records: &[task::TaskRecord], now: u64) -> Option<String> {
    let mut active: Vec<&task::TaskRecord> = records
        .iter()
        .filter(|rec| {
            !rec.deleted
                && rec.status == task::TaskStatus::Doing
                && !rec.pause_req
                && !rec.conclusion.trim().is_empty()
        })
        .collect();
    active.sort_by_key(|rec| std::cmp::Reverse(rec.updated_ms));
    if active.is_empty() {
        return None;
    }
    let oldest = active.iter().map(|rec| rec.updated_ms).min().unwrap_or(now);
    let mut text = format!(
        "这是{}任务已记录的进度，这次没有重新启动后台复查：\n",
        if now.saturating_sub(oldest) >= 15 * 60_000 { "最近一次" } else { "" }
    );
    for rec in active.iter().take(3) {
        let title = if rec.title.trim().is_empty() {
            rec.goal.lines().next().unwrap_or("在办事项").trim()
        } else {
            rec.title.trim()
        };
        let title = clip_chars(title, 64);
        let conclusion = clip_chars(rec.conclusion.trim(), 700);
        let age = human_age(now.saturating_sub(rec.updated_ms));
        text.push_str(&format!("- **{title}**（记录于 {age}）：{conclusion}"));
        if let Some(deferred) = rec.deferred.as_ref() {
            let next = deferred
                .next_check_at_ms
                .saturating_sub(now)
                .max(0);
            text.push_str(&format!(" 自动复查还开着，{}。", human_wait(next)));
        }
        text.push('\n');
    }
    text.push_str(
        "\n后台没停，有新变化会在下一次回报；如果你要我继续推进或现在重查，直接说。",
    );
    Some(text)
}

/// 近 24h 对话性能快路径：纯状态问句直接读工作台已经落盘的结论，不调用模型、
/// 不续办整张任务卡，也不伪称实时读数；过期时间会明确给用户看。
pub(crate) fn status_snapshot_reply(
    data: Option<&Path>,
    prompt: &str,
    now: u64,
) -> Option<String> {
    if !is_status_query(prompt) {
        return None;
    }
    let dir = data?;
    let opens = task::list_open(dir);
    let records: Vec<task::TaskRecord> = opens
        .into_iter()
        .filter_map(|rec| task::load(dir, &rec.id).or(Some(rec)))
        .collect();
    snapshot_reply(&records, now)
}

const ROUTE_SYSTEM: &str = "给一轮对话判首轮去向，只回一个 JSON，不写别的：{\"route\":\"reply|inline|handoff\",\"driver\":\"dsh|copilot\",\"continue\":\"在办卡号\"}。\n\
reply：问句、咨询、确认，不用动手就能答。\n\
inline：只读查证、清点、核对，这一轮里就办得完。\n\
handoff：要改代码、要写文件、一轮做不完，或会话线权限办不了，得建卡交给后台做。\n\
新建 handoff 卡时选择执行方式：要修改仓库里的代码、测试、配置或文档，给 \"driver\":\"dsh\"（默认外部编码 Agent）；用户明确点名 Copilot 时给 \"driver\":\"copilot\"；非编码任务、只查不改、或用户明确要 Rumi 自己做，不给 driver。\n\
用户这句话是在续办在办卡里的同一件事（接着做、补要求、催进展）时，route 仍选 handoff，并多给 \"continue\": \"在办卡号\"；续办沿用原卡的执行方式，不用给 driver。没有在办卡就别给这个字段。拿不准选 inline。";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Route {
    Reply,
    Inline,
    Handoff,
}

/// 首轮路由的结果：去向 + 续办时指名的在办卡。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Decision {
    pub route: Route,
    pub continue_task: Option<String>,
    /// 新建 handoff 卡时选用的外部编码 Agent；续办已有卡沿用原卡配置。
    pub driver: Option<rumi_core::protocol::AgentDriverSpec>,
}

impl Decision {
    pub(crate) fn handoff(continue_task: Option<String>) -> Self {
        Self { route: Route::Handoff, continue_task, driver: None }
    }

    pub(crate) fn with_driver(mut self, driver: Option<rumi_core::protocol::AgentDriverSpec>) -> Self {
        self.driver = driver;
        self
    }
}

/// 在办卡的一张快照：分类只认卡号与标题，续办只认在办卡。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OpenCard {
    pub id: String,
    pub status: String,
    pub title: String,
}

/// 交出去的结果：新建了哪张卡，或续到了哪张在办卡。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Handoff {
    Created(String),
    Continued(String),
}

/// 在办卡快照：没有数据目录（单测等）时给空表。
pub(crate) fn open_cards(data: Option<&Path>) -> Vec<OpenCard> {
    let Some(dir) = data else {
        return Vec::new();
    };
    task::list_open(dir)
        .into_iter()
        .take(OPEN_CARDS)
        .map(|record| {
            let title = if record.title.trim().is_empty() {
                record.goal.lines().next().unwrap_or("").trim().to_string()
            } else {
                record.title.trim().to_string()
            };
            OpenCard {
                id: record.id,
                status: record.status.as_str().to_string(),
                title: clip_chars(&title, OPEN_CARD_TITLE_MAX_CHARS),
            }
        })
        .collect()
}

/// 首轮分类的请求体：系统提示 + 在办卡、最近对话、当前这句话。
pub(crate) fn route_messages(prompt: &str, recent: &[HistoryTurn], open: &[OpenCard]) -> Value {
    let mut text = String::new();
    if open.is_empty() {
        text.push_str("在办卡：无\n");
    } else {
        text.push_str("在办卡（要续办就照抄卡号）：\n");
        for card in open {
            text.push_str(&format!("- {}（{}）：{}\n", card.id, card.status, card.title));
        }
    }
    let lines: Vec<String> = recent
        .iter()
        .rev()
        .filter(|turn| !turn.text.trim().is_empty())
        .take(RECENT_TURNS)
        .map(|turn| {
            let who = if turn.from.trim().is_empty() { "对方" } else { turn.from.trim() };
            format!("{who}：{}", clip_chars(turn.text.trim(), RECENT_TURN_MAX_CHARS))
        })
        .collect();
    if !lines.is_empty() {
        text.push_str("\n最近对话：\n");
        for line in lines.iter().rev() {
            text.push_str(line);
            text.push('\n');
        }
    }
    text.push_str("\n用户这句话：\n");
    text.push_str(&clip_chars(prompt.trim(), PROMPT_MAX_CHARS));
    json!([
        {"role": "system", "content": ROUTE_SYSTEM},
        {"role": "user", "content": text},
    ])
}

/// 解析短分类的回话：取第一个 JSON 对象，认 route 三选一与可选的在办卡号。
pub(crate) fn parse_route(reply: &str) -> Option<Decision> {
    let start = reply.find('{')?;
    let end = reply.rfind('}')?;
    if end < start {
        return None;
    }
    let value: Value = serde_json::from_str(reply.get(start..=end)?).ok()?;
    let route = match value.get("route")?.as_str()?.trim().to_ascii_lowercase().as_str() {
        "reply" => Route::Reply,
        "inline" => Route::Inline,
        "handoff" => Route::Handoff,
        _ => return None,
    };
    let continue_task = ["continue", "continue_task", "task_id"]
        .iter()
        .filter_map(|key| value.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .find(|id| !id.is_empty())
        .map(str::to_owned);
    let driver = if route == Route::Handoff {
        match value.get("driver").and_then(Value::as_str).map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("dsh") => Some(rumi_core::protocol::AgentDriverSpec { name: "dsh".into(), cwd: String::new() }),
            Some("copilot") => Some(rumi_core::protocol::AgentDriverSpec { name: "copilot".into(), cwd: String::new() }),
            _ => None,
        }
    } else {
        None
    };
    Some(Decision { route, continue_task, driver })
}

/// 跑一次首轮分类：超时、失败、回话解析不出来都返回 None，调用方按原路走。
pub(crate) async fn classify(
    config: &ChatConfig,
    prompt: &str,
    recent: &[HistoryTurn],
    open: &[OpenCard],
) -> Option<Decision> {
    let messages = route_messages(prompt, recent, open);
    let content = messages
        .as_array()?
        .get(1)?
        .get("content")?
        .as_str()?
        .to_string();
    let gateway = super::rig_loop::OneShotGateway::load(crate::data_dir(), config).ok()?;
    let reply = tokio::time::timeout(
        Duration::from_secs(ROUTE_SECS),
        gateway.complete_limited(
            config,
            ROUTE_SYSTEM,
            rig_core::message::Message::user(content),
            1024,
        ),
    )
    .await
    .ok()?
    .ok()?;
    parse_route(&reply)
}

/// 判成 handoff 后把这件事交出去：在办卡里认得出就续办那张，否则按当前会话轮建卡。
pub(crate) async fn handoff(
    prompt: &str,
    asker: &str,
    origin: &TaskOrigin,
    decision: &Decision,
    open: &[OpenCard],
) -> Result<Handoff, String> {
    if let Some(task_id) = decision.continue_task.as_deref() {
        // 没有在办卡表可用（拿不到数据目录）时按分类给的卡号走，交出去失败再回落新建。
        if open.is_empty() || open.iter().any(|card| card.id == task_id) {
            match crate::agent::tools::task::session_handoff_continue(task_id, prompt, asker).await {
                Ok(id) => return Ok(Handoff::Continued(id)),
                Err(error) => crate::log_err_here(&format!(
                    "会话首轮路由续办在办卡失败，改走新建：{error}"
                )),
            }
        }
    }
    let id = crate::agent::tools::task::session_handoff_create(
        prompt,
        asker,
        origin,
        decision.driver.as_ref(),
    )
    .await?;
    Ok(Handoff::Created(id))
}

/// 判成 reply/inline 时补在开场末尾的一句：说清这一轮的去向与中途出口，不外露给用户。
pub(crate) fn route_note(route: Route) -> String {
    match route {
        Route::Reply => "\n\n【首轮去向】这一轮判为直接回话：直接答，不建卡；中途发现要改代码或一轮做不完，当轮建卡交出去。".to_string(),
        Route::Inline => "\n\n【首轮去向】这一轮判为就地办完：只读查证后直接答，不建卡；中途发现要改代码或一轮做不完，当轮建卡交出去。".to_string(),
        Route::Handoff => String::new(),
    }
}

fn clip_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn(from: &str, text: &str) -> HistoryTurn {
        HistoryTurn {
            id: "t".into(),
            ts: 0,
            from: from.into(),
            text: text.into(),
            task_id: String::new(),
            tag: String::new(),
        }
    }

    fn open_card(id: &str) -> OpenCard {
        OpenCard { id: id.into(), status: "doing".into(), title: "把导出改成 CSV".into() }
    }

    #[test]
    fn parse_route_reads_the_three_routes_and_the_continue_card() {
        assert_eq!(
            parse_route("{\"route\":\"reply\"}"),
            Some(Decision { route: Route::Reply, continue_task: None, driver: None })
        );
        assert_eq!(
            parse_route("```json\n{\"route\": \"Inline\"}\n```"),
            Some(Decision { route: Route::Inline, continue_task: None, driver: None })
        );
        assert_eq!(
            parse_route("{\"route\":\"handoff\",\"continue\":\"card-1\"}"),
            Some(Decision { route: Route::Handoff, continue_task: Some("card-1".into()), driver: None })
        );
        assert_eq!(
            parse_route("{\"route\":\"handoff\",\"continue_task\":\" card-2 \"}"),
            Some(Decision { route: Route::Handoff, continue_task: Some("card-2".into()), driver: None })
        );
        assert_eq!(
            parse_route("{\"route\":\"handoff\"}"),
            Some(Decision { route: Route::Handoff, continue_task: None, driver: None })
        );
        assert_eq!(
            parse_route("{\"route\":\"handoff\",\"driver\":\"DSH\"}"),
            Some(Decision {
                route: Route::Handoff,
                continue_task: None,
                driver: Some(rumi_core::protocol::AgentDriverSpec { name: "dsh".into(), cwd: String::new() }),
            })
        );
        assert_eq!(
            parse_route("{\"route\":\"handoff\",\"driver\":\"copilot\"}"),
            Some(Decision {
                route: Route::Handoff,
                continue_task: None,
                driver: Some(rumi_core::protocol::AgentDriverSpec { name: "copilot".into(), cwd: String::new() }),
            })
        );
        assert_eq!(
            parse_route("{\"route\":\"handoff\",\"driver\":\"unknown\"}"),
            Some(Decision { route: Route::Handoff, continue_task: None, driver: None })
        );
        assert_eq!(
            parse_route("{\"route\":\"inline\",\"driver\":\"dsh\"}"),
            Some(Decision { route: Route::Inline, continue_task: None, driver: None })
        );
    }

    #[test]
    fn parse_route_rejects_anything_that_is_not_a_route() {
        for reply in [
            "",
            "好的，知道了",
            "{\"route\":\"task\"}",
            "{\"route\":1}",
            "{\"route\":\"reply\"",
            "{\"continue\":\"card-1\"}",
        ] {
            assert_eq!(parse_route(reply), None, "{reply}");
        }
    }

    #[test]
    fn route_messages_carry_the_sentence_open_cards_and_recent_turns() {
        let messages = route_messages(
            "帮我改一下导出",
            &[turn("u1", "先看看导出在哪"), turn("rumi", "在 src/export.rs")],
            &[open_card("card-1")],
        );
        let system = messages[0]["content"].as_str().unwrap();
        assert!(system.contains("handoff"));
        assert!(system.contains("\"driver\""), "路由提示要包含执行方式选择：{system}");
        assert!(system.contains("copilot") && system.contains("dsh"), "{system}");
        let body = messages[1]["content"].as_str().unwrap();
        assert!(body.contains("card-1（doing）：把导出改成 CSV"), "{body}");
        assert!(body.contains("u1：先看看导出在哪"), "{body}");
        assert!(body.contains("rumi：在 src/export.rs"), "{body}");
        assert!(body.ends_with("帮我改一下导出"), "{body}");
    }

    #[test]
    fn route_messages_only_keep_the_recent_turns_and_clip_long_text() {
        let mut turns: Vec<HistoryTurn> = (0..RECENT_TURNS + 4)
            .map(|index| turn("u1", &format!("第{index}条")))
            .collect();
        turns.push(turn("u1", &"很长的历史".repeat(200)));
        let messages = route_messages(&"要改的话".repeat(500), &turns, &[]);
        let body = messages[1]["content"].as_str().unwrap();
        assert!(body.contains("在办卡：无"), "{body}");
        assert!(!body.contains("第0条") && body.contains("第9条"), "{body}");
        assert!(body.contains('…'), "{body}");
        assert!(body.chars().count() < PROMPT_MAX_CHARS + RECENT_TURNS * RECENT_TURN_MAX_CHARS + 400);
    }

    #[test]
    fn route_note_only_speaks_for_the_two_keep_talking_routes() {
        assert!(route_note(Route::Reply).contains("直接回话"));
        assert!(route_note(Route::Inline).contains("只读查证"));
        assert!(route_note(Route::Handoff).is_empty());
    }

    #[test]
    fn zero_information_fallbacks_are_gone() {
        // 零信息兜底回话（固定「好，我来看一眼」那类与只交代转后台的回落句）不得再出现在源码里。
        let banned = [
            concat!("好，我看", "一下"),
            concat!("已经接手继续处理", "，完成后把结果交到这里。"),
            concat!("这件事我接过去做了", "，做完把结果送到这里。"),
            concat!("这件事接着原来的做", "，做完把结果送到这里。"),
        ];
        for source in [
            concat!(env!("CARGO_MANIFEST_DIR"), "/src/agent/session_route.rs"),
            concat!(env!("CARGO_MANIFEST_DIR"), "/src/agent/rig_loop.rs"),
        ] {
            let text = std::fs::read_to_string(source).expect("读源码");
            for phrase in banned {
                assert!(!text.contains(phrase), "{source} 还留着零信息兜底：{phrase}");
            }
        }
        let rig_loop =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/agent/rig_loop.rs"))
                .expect("读 rig_loop.rs");
        assert!(
            rig_loop.contains("没查到") && rig_loop.contains("卡在"),
            "回落句要直说没查到、卡在哪"
        );
    }

    #[tokio::test]
    async fn handoff_continues_the_open_card_instead_of_creating_a_second_one() {
        let _guard = crate::agent::tools::task::hub_dispatch_test_lock().lock().await;
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let recorder = std::sync::Arc::clone(&seen);
        crate::agent::tools::task::install_hub_dispatch(std::sync::Arc::new(move |request| {
            let name = match &request {
                crate::agent::tools::task::TaskToolRequest::Create { .. } => "create",
                crate::agent::tools::task::TaskToolRequest::Continue { .. } => "continue",
                _ => "other",
            };
            recorder.lock().unwrap().push(name.to_string());
            Ok(json!({"phase": "continued", "task_id": "card-1", "runner": "rumi"}))
        }));
        let origin = TaskOrigin { session: "room".into(), anchor_job: "job-1".into() };
        let decision = Decision::handoff(Some("card-1".into()));
        let done = handoff("接着把那张改完", "u1", &origin, &decision, &[open_card("card-1")])
            .await
            .expect("续办应成功");
        crate::agent::tools::task::clear_hub_dispatch();
        assert_eq!(done, Handoff::Continued("card-1".into()));
        assert_eq!(*seen.lock().unwrap(), vec!["continue".to_string()]);
    }

    #[tokio::test]
    async fn handoff_creates_when_the_named_card_is_not_open_any_more() {
        let _guard = crate::agent::tools::task::hub_dispatch_test_lock().lock().await;
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let recorder = std::sync::Arc::clone(&seen);
        crate::agent::tools::task::install_hub_dispatch(std::sync::Arc::new(move |request| {
            let name = match &request {
                crate::agent::tools::task::TaskToolRequest::Create { .. } => "create",
                crate::agent::tools::task::TaskToolRequest::Continue { .. } => "continue",
                _ => "other",
            };
            recorder.lock().unwrap().push(name.to_string());
            Ok(json!({"phase": "created", "task_id": "card-new", "runner": "rumi"}))
        }));
        let origin = TaskOrigin { session: "room".into(), anchor_job: "job-1".into() };
        let decision = Decision::handoff(Some("card-closed".into()));
        let done = handoff("再帮我改一下导出", "u1", &origin, &decision, &[open_card("card-1")])
            .await
            .expect("建卡应成功");
        crate::agent::tools::task::clear_hub_dispatch();
        assert_eq!(done, Handoff::Created("card-new".into()));
        assert_eq!(*seen.lock().unwrap(), vec!["create".to_string()]);
    }

    #[tokio::test]
    async fn handoff_creates_when_there_is_no_continue_target() {
        let _guard = crate::agent::tools::task::hub_dispatch_test_lock().lock().await;
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let recorder = std::sync::Arc::clone(&seen);
        crate::agent::tools::task::install_hub_dispatch(std::sync::Arc::new(move |request| {
            let name = match &request {
                crate::agent::tools::task::TaskToolRequest::Create { .. } => "create",
                crate::agent::tools::task::TaskToolRequest::Continue { .. } => "continue",
                _ => "other",
            };
            recorder.lock().unwrap().push(name.to_string());
            Ok(json!({"phase": "created", "task_id": "card-new", "runner": "rumi"}))
        }));
        let origin = TaskOrigin { session: "room".into(), anchor_job: "job-1".into() };
        let decision = Decision::handoff(None);
        let done = handoff("帮我改一下导出", "u1", &origin, &decision, &[])
            .await
            .expect("建卡应成功");
        crate::agent::tools::task::clear_hub_dispatch();
        assert_eq!(done, Handoff::Created("card-new".into()));
        assert_eq!(*seen.lock().unwrap(), vec!["create".to_string()]);
    }

    #[tokio::test]
    async fn handoff_passes_selected_driver_to_new_card() {
        let _guard = crate::agent::tools::task::hub_dispatch_test_lock().lock().await;
        let captured = std::sync::Arc::new(std::sync::Mutex::new(None));
        let seen = std::sync::Arc::clone(&captured);
        crate::agent::tools::task::install_hub_dispatch(std::sync::Arc::new(move |request| {
            if let crate::agent::tools::task::TaskToolRequest::Create { agent_driver, .. } = &request {
                *seen.lock().unwrap() = Some(agent_driver.clone());
            }
            Ok(json!({"phase": "created", "task_id": "card-new", "runner": "rumi"}))
        }));
        let origin = TaskOrigin { session: "room".into(), anchor_job: "job-1".into() };
        let selected = rumi_core::protocol::AgentDriverSpec { name: "dsh".into(), cwd: String::new() };
        let decision = Decision::handoff(None).with_driver(Some(selected.clone()));
        let done = handoff("帮我改一下导出", "u1", &origin, &decision, &[])
            .await
            .expect("建卡应成功");
        crate::agent::tools::task::clear_hub_dispatch();
        assert_eq!(done, Handoff::Created("card-new".into()));
        assert_eq!(*captured.lock().unwrap(), Some(Some(selected)));
    }

    #[test]
    fn status_fast_path_only_accepts_plain_progress_questions() {
        for prompt in [
            "目前进展怎么样",
            "怎么样了 目前这个事情 有卡点么 需要我么",
            "你咋样了",
            "还在忙什么呀",
            "现在情况如何？",
        ] {
            assert!(is_status_query(prompt), "应走快答：{prompt}");
        }
        for prompt in [
            "目前的事情，需要我催你才能继续么",
            "剩下的问题，都能改么",
            "继续推进一下",
            "帮我看看为什么卡住了",
            "把设计会话的进展同步给 smc",
            "怎么样了之后记得通知我",
        ] {
            assert!(!is_status_query(prompt), "动作或诊断不能走快答：{prompt}");
        }
    }

    #[test]
    fn status_fast_path_reads_last_recorded_conclusion_not_live_work() {
        let now = 1_800_000_000_000u64;
        let mut rec = task::TaskRecord {
            title: "票据与批量两线跟进".into(),
            status: task::TaskStatus::Doing,
            conclusion: "票据线已收口，批量线正在复验最后两条。".into(),
            updated_ms: now - 5 * 60_000,
            ..Default::default()
        };
        rec.deferred = Some(task::DeferredFollowUp {
            work_id: "w".into(),
            check_tool: "mcp_demo_get".into(),
            check_args: json!({}),
            done_when: "done".into(),
            result_hint: String::new(),
            next_check_at_ms: now + 20 * 60_000,
            interval_ms: 20 * 60_000,
            deadline_ms: None,
            max_checks: 5,
            attempts: 2,
            probe_fingerprint: None,
            last_probe_at_ms: None,
            on_blocked: String::new(),
            last_dispatch_fail_ms: None,
            dispatch_fail_since_ms: None,
            dispatch_fail_streak: 0,
        });
        let reply = snapshot_reply(&[rec], now).expect("active doing card gives snapshot");
        assert!(reply.contains("票据与批量两线跟进"));
        assert!(reply.contains("票据线已收口"));
        assert!(reply.contains("5 分钟前"));
        assert!(reply.contains("约 20 分钟"));
        assert!(reply.contains("没有重新启动后台复查"), "不能把旧结论冒充实时结果");
    }
}
