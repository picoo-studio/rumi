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

/// 快答是否可用不再由文字词表判断；由结构化语义路由返回的 `intent=check_status`
/// 决定。这里仅定义无自然语言猜测的结构化条件。
pub(crate) fn can_use_status_snapshot(decision: &Decision) -> bool {
    decision.intent == Intent::CheckStatus
        && decision.auth == Authorization::ReadOnly
        && decision.scope == WorkScope::ReadOnly
        && !decision.needs_clarification
        && decision.confidence >= 75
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
    decision: &Decision,
    now: u64,
) -> Option<String> {
    if !can_use_status_snapshot(decision) {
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

const ROUTE_SYSTEM: &str = r#"你是 Rumi 的前置意图路由器，给对话判首轮去向。只输出一个 JSON 对象，不写任何解释文字。

先判断用户当前这句话真正要什么，再给出以下字段：
{
  "route":"reply|inline|handoff|clarify",
  "intent":"answer|check_status|investigate|continue_work|create_work|modify_work|stop_work|clarify",
  "authorization":"read_only|authorized_change|discussion_only|needs_confirmation",
  "scope":"none|read_only|repository_change|business_operation|note_or_document|follow_up",
  "capability":"chat|read_evidence|run_code|external_coding_agent|business_tool|human_decision",
  "continue":"在办卡号，可选",
  "driver":"dsh|copilot，可选",
  "history_need":"none|recent|full",
  "direct_reply":"可选：仅纯寒暄、致谢、确认时给一句直接回复",
  "confidence":0到100的整数,
  "needs_clarification":true|false,
  "reason":"一句内因摘要，不给用户看"
}

路由规则：
- route=reply：只回答、确认、讨论，不需要取新证据或操作系统。
- route=inline：只读查证、清点、读状态，当前一轮能完成。
- route=handoff：需要改代码、改测试、改文档/配置、后台长任务、外部异步跟进、用户明确交办。
- route=clarify：只有范围不可逆、目标不清或必须由用户确认；一次只问缺失的一点。

授权与语义：
- discussion_only 是讨论方向，不是开工授权；authorized_change 只在用户明确要求改/做/提交/部署/继续推进时。
- “怎么样”“进展”“现在什么状态”不一定是 check_status；若在追问原因、要求重查、要求修复、要求继续或扩写，则按动作语义路由，不能只看词。
- 对编码任务，scope=repository_change 且 authorization=authorized_change 时 capability=external_coding_agent。driver 默认 dsh；用户明确点名 Copilot 时 driver=copilot。
- 正在续办在办卡时，continue 必须照抄最匹配的卡号，不能造号；续办沿用原卡执行方式，driver 留空。
- history_need 默认 full；需要旧事实、指代或追问承接时用 full，只需最近几轮承接时用 recent。只有 route=reply、intent=answer、authorization=discussion_only/read_only、scope=none、capability=chat、confidence≥75 且无需任何旧上下文的纯寒暄/致谢/确认，才用 none 并给出 direct_reply；其他情况省略 direct_reply。direct_reply 只写自然短句，不写工具、路径、推測或待办。
- 低于 60 的 confidence 或多个意图互斥、没有可靠目标时，route=clarify。
- 不得用自然语言关键词表机械判 route；看上下文、承接关系、用户授权和实际工作范围。"#;


#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Intent {
    Answer,
    CheckStatus,
    Investigate,
    ContinueWork,
    CreateWork,
    ModifyWork,
    StopWork,
    Clarify,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Authorization {
    ReadOnly,
    AuthorizedChange,
    DiscussionOnly,
    NeedsConfirmation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkScope {
    None,
    ReadOnly,
    RepositoryChange,
    BusinessOperation,
    NoteOrDocument,
    FollowUp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NeededCapability {
    Chat,
    ReadEvidence,
    RunCode,
    ExternalCodingAgent,
    BusinessTool,
    HumanDecision,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Route {
    Reply,
    Inline,
    Handoff,
    Clarify,
}

/// 本轮主模型需要的历史上下文范围；只有纯社交直达路径允许 none。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HistoryNeed {
    None,
    Recent,
    Full,
}

/// recent 模式保留的最近对话条数；完整历史仍在 hist.json，不删不改。
pub(crate) const RECENT_HISTORY_TURNS: usize = 12;
/// direct_reply 的硬上限，防止路由模型把它当成长回答通道。
pub(crate) const DIRECT_REPLY_MAX_CHARS: usize = 120;

/// 首轮路由的结果：去向 + 续办时指名的在办卡。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Decision {
    pub route: Route,
    pub intent: Intent,
    pub auth: Authorization,
    pub scope: WorkScope,
    pub capability: NeededCapability,
    pub continue_task: Option<String>,
    /// 新建 handoff 卡时选用的外部编码 Agent；续办已有卡沿用原卡配置。
    pub driver: Option<rumi_core::protocol::AgentDriverSpec>,
    pub confidence: u8,
    pub needs_clarification: bool,
    pub reason: String,
    pub history_need: HistoryNeed,
    /// 仅纯社交直达用；经 validate_route 严格限定后才能发，不进入主模型循环。
    pub direct_reply: Option<String>,
}

impl Decision {
    pub(crate) fn handoff(continue_task: Option<String>) -> Self {
        Self {
            route: Route::Handoff,
            intent: Intent::CreateWork,
            auth: Authorization::AuthorizedChange,
            scope: WorkScope::RepositoryChange,
            capability: NeededCapability::ExternalCodingAgent,
            continue_task,
            driver: None,
            confidence: 100,
            needs_clarification: false,
            reason: "确定性交给后台执行".into(),
            history_need: HistoryNeed::Full,
            direct_reply: None,
        }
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
    text.push_str("\n已知结构化事实：\n- 在办卡数量、卡号和标题见上方；只准从其中选 continue。\n- 本次是会话 lane，没有自动授权写代码；只有用户当前语义明确要求执行时 authorization 才是 authorized_change。\n- 外部编码驱动可用：dsh、copilot。\n\n用户这句话：\n");
    text.push_str(&clip_chars(prompt.trim(), PROMPT_MAX_CHARS));
    json!([
        {"role": "system", "content": ROUTE_SYSTEM},
        {"role": "user", "content": text},
    ])
}

/// 解析短分类的回话：取第一个 JSON 对象，认 route 三选一与可选的在办卡号。
fn route_enum(value: &Value) -> Option<Route> {
    match value.get("route")?.as_str()?.trim().to_ascii_lowercase().as_str() {
        "reply" => Some(Route::Reply),
        "inline" => Some(Route::Inline),
        "handoff" => Some(Route::Handoff),
        "clarify" => Some(Route::Clarify),
        _ => None,
    }
}

fn intent_enum(value: &Value) -> Option<Intent> {
    match value.get("intent")?.as_str()?.trim().to_ascii_lowercase().as_str() {
        "answer" => Some(Intent::Answer),
        "check_status" => Some(Intent::CheckStatus),
        "investigate" => Some(Intent::Investigate),
        "continue_work" => Some(Intent::ContinueWork),
        "create_work" => Some(Intent::CreateWork),
        "modify_work" => Some(Intent::ModifyWork),
        "stop_work" => Some(Intent::StopWork),
        "clarify" => Some(Intent::Clarify),
        _ => None,
    }
}

fn auth_enum(value: &Value) -> Option<Authorization> {
    match value.get("authorization")?.as_str()?.trim().to_ascii_lowercase().as_str() {
        "read_only" => Some(Authorization::ReadOnly),
        "authorized_change" => Some(Authorization::AuthorizedChange),
        "discussion_only" => Some(Authorization::DiscussionOnly),
        "needs_confirmation" => Some(Authorization::NeedsConfirmation),
        _ => None,
    }
}

fn scope_enum(value: &Value) -> Option<WorkScope> {
    match value.get("scope")?.as_str()?.trim().to_ascii_lowercase().as_str() {
        "none" => Some(WorkScope::None),
        "read_only" => Some(WorkScope::ReadOnly),
        "repository_change" => Some(WorkScope::RepositoryChange),
        "business_operation" => Some(WorkScope::BusinessOperation),
        "note_or_document" => Some(WorkScope::NoteOrDocument),
        "follow_up" => Some(WorkScope::FollowUp),
        _ => None,
    }
}

fn capability_enum(value: &Value) -> Option<NeededCapability> {
    match value.get("capability")?.as_str()?.trim().to_ascii_lowercase().as_str() {
        "chat" => Some(NeededCapability::Chat),
        "read_evidence" => Some(NeededCapability::ReadEvidence),
        "run_code" => Some(NeededCapability::RunCode),
        "external_coding_agent" => Some(NeededCapability::ExternalCodingAgent),
        "business_tool" => Some(NeededCapability::BusinessTool),
        "human_decision" => Some(NeededCapability::HumanDecision),
        _ => None,
    }
}

fn validate_route(decision: &mut Decision, open: &[OpenCard]) -> Option<()> {
    if decision.confidence < 60 {
        return None;
    }
    if decision.needs_clarification || decision.route == Route::Clarify {
        decision.route = Route::Clarify;
        decision.intent = Intent::Clarify;
        decision.capability = NeededCapability::HumanDecision;
        decision.driver = None;
        return Some(());
    }
    if matches!(decision.scope, WorkScope::RepositoryChange)
        && decision.auth == Authorization::AuthorizedChange
    {
        decision.route = Route::Handoff;
        if decision.capability != NeededCapability::ExternalCodingAgent {
            return None;
        }
        if decision.driver.is_none() {
            decision.driver = Some(rumi_core::protocol::AgentDriverSpec {
                name: "dsh".into(),
                cwd: String::new(),
            });
        }
    }
    if decision.route != Route::Handoff {
        decision.driver = None;
    }
    if let Some(id) = decision.continue_task.as_deref() {
        if !open.iter().any(|card| card.id == id) {
            return None;
        }
        decision.driver = None; // 续办沿用原卡驱动。
    }
    if decision.auth == Authorization::DiscussionOnly
        && matches!(decision.route, Route::Handoff | Route::Inline)
    {
        return None;
    }
    let pure_chat = decision.route == Route::Reply
        && decision.intent == Intent::Answer
        && matches!(decision.auth, Authorization::DiscussionOnly | Authorization::ReadOnly)
        && decision.scope == WorkScope::None
        && decision.capability == NeededCapability::Chat
        && decision.confidence >= 75;
    let direct_ok = pure_chat
        && decision.history_need == HistoryNeed::None
        && !decision.needs_clarification
        && decision.direct_reply.as_ref().is_some_and(|text| {
            !text.is_empty()
                && text.chars().count() <= DIRECT_REPLY_MAX_CHARS
                && !text.chars().any(char::is_control)
        });
    if !direct_ok {
        decision.direct_reply = None;
        if decision.history_need == HistoryNeed::None {
            // 只有真正走进直达路径才允许零历史；否则回退完整上下文。
            decision.history_need = HistoryNeed::Full;
        }
    }
    if decision.history_need == HistoryNeed::Recent
        && !matches!(decision.route, Route::Reply | Route::Inline)
    {
        decision.history_need = HistoryNeed::Full;
    }
    Some(())
}

/// 按本轮路由需要裁出送给主模型的历史窗口；不修改落盘历史。
pub(crate) fn trim_history(turns: Vec<HistoryTurn>, need: HistoryNeed) -> Vec<HistoryTurn> {
    match need {
        HistoryNeed::None => Vec::new(),
        HistoryNeed::Recent => {
            let skip = turns.len().saturating_sub(RECENT_HISTORY_TURNS);
            turns.into_iter().skip(skip).collect()
        }
        HistoryNeed::Full => turns,
    }
}

/// 结构化路由不是信任模型文本，而是白名单解析 + 约束校验后的决定。
pub(crate) fn parse_route(reply: &str, open: &[OpenCard]) -> Option<Decision> {
    let start = reply.find('{')?;
    let end = reply.rfind('}')?;
    if end < start {
        return None;
    }
    let value: Value = serde_json::from_str(reply.get(start..=end)?).ok()?;
    let route = route_enum(&value)?;
    let continue_task = ["continue", "continue_task", "task_id"]
        .iter()
        .filter_map(|key| value.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .find(|id| !id.is_empty())
        .map(str::to_owned);
    let driver = match value.get("driver").and_then(Value::as_str).map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("dsh") => Some(rumi_core::protocol::AgentDriverSpec { name: "dsh".into(), cwd: String::new() }),
        Some("copilot") => Some(rumi_core::protocol::AgentDriverSpec { name: "copilot".into(), cwd: String::new() }),
        _ => None,
    };
    let confidence = value.get("confidence")?.as_u64()?;
    if confidence > 100 { return None; }
    let needs_clarification = value.get("needs_clarification")?.as_bool()?;
    let history_need = match value.get("history_need").and_then(Value::as_str).map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("none") => HistoryNeed::None,
        Some("recent") => HistoryNeed::Recent,
        _ => HistoryNeed::Full,
    };
    let direct_reply = value
        .get("direct_reply")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned);
    let mut decision = Decision {
        route,
        intent: intent_enum(&value)?,
        auth: auth_enum(&value)?,
        scope: scope_enum(&value)?,
        capability: capability_enum(&value)?,
        continue_task,
        driver,
        confidence: confidence as u8,
        needs_clarification,
        reason: value.get("reason").and_then(Value::as_str).unwrap_or_default().trim().to_string(),
        history_need,
        direct_reply,
    };
    validate_route(&mut decision, open)?;
    Some(decision)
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
    parse_route(&reply, open)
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
        Route::Reply => "\n\n本轮：直接回答，不建卡；需改仓库或一轮做不完，及时交任务。".to_string(),
        Route::Inline => "\n\n本轮：只读查证后直接答，不建卡；需改仓库或一轮做不完，交任务。".to_string(),
        Route::Handoff | Route::Clarify => String::new(),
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

    fn route_json(extra: serde_json::Value) -> String {
        let mut value = json!({
            "route":"inline",
            "intent":"investigate",
            "authorization":"read_only",
            "scope":"read_only",
            "capability":"read_evidence",
            "confidence":90,
            "needs_clarification":false,
            "reason":"需要只读查证"
        });
        value.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        value.to_string()
    }

    #[test]
    fn parse_route_reads_structured_intent_and_constraints() {
        let reply = route_json(json!({}));
        let decision = parse_route(&reply, &[]).expect("inline decision");
        assert_eq!(decision.route, Route::Inline);
        assert_eq!(decision.intent, Intent::Investigate);
        assert_eq!(decision.auth, Authorization::ReadOnly);
        assert_eq!(decision.scope, WorkScope::ReadOnly);
        assert_eq!(decision.capability, NeededCapability::ReadEvidence);
        assert!(!decision.needs_clarification);
        assert_eq!(decision.confidence, 90);

        let dsh = parse_route(
            &route_json(json!({
                "route":"handoff",
                "intent":"modify_work",
                "authorization":"authorized_change",
                "scope":"repository_change",
                "capability":"external_coding_agent",
                "driver":"dsh"
            })),
            &[],
        ).unwrap();
        assert_eq!(dsh.route, Route::Handoff);
        assert_eq!(dsh.intent, Intent::ModifyWork);
        assert_eq!(dsh.driver.as_ref().unwrap().name, "dsh");

        let copilot = parse_route(
            &route_json(json!({
                "route":"handoff",
                "intent":"modify_work",
                "authorization":"authorized_change",
                "scope":"repository_change",
                "capability":"external_coding_agent",
                "driver":"COPILOT"
            })),
            &[],
        ).unwrap();
        assert_eq!(copilot.driver.as_ref().unwrap().name, "copilot");

        let continued = parse_route(
            &route_json(json!({"route":"handoff","intent":"continue_work","continue":"card-1"})),
            &[open_card("card-1")],
        ).unwrap();
        assert_eq!(continued.continue_task.as_deref(), Some("card-1"));
        assert!(continued.driver.is_none(), "续办沿用原卡，不重选 driver");
    }

    #[test]
    fn parse_route_rejects_invalid_or_low_confidence_constraints() {
        for reply in [
            "".to_string(),
            "好的，知道了".to_string(),
            route_json(json!({"route":"task"})),
            route_json(json!({"intent":"unknown"})),
            route_json(json!({"confidence":59})),
            route_json(json!({"confidence":101})),
            route_json(json!({"authorization":"discussion_only","route":"handoff"})),
            route_json(json!({"continue":"not-open"})),
            route_json(json!({
                "route":"handoff",
                "authorization":"authorized_change",
                "scope":"repository_change",
                "capability":"read_evidence"
            })),
        ] {
            assert_eq!(parse_route(&reply, &[]), None, "{reply}");
        }
    }

    #[test]
    fn repository_change_hardens_to_external_agent() {
        let decision = parse_route(
            &route_json(json!({
                "route":"inline",
                "intent":"modify_work",
                "authorization":"authorized_change",
                "scope":"repository_change",
                "capability":"external_coding_agent"
            })),
            &[],
        ).expect("authorized repo change must harden to handoff");
        assert_eq!(decision.route, Route::Handoff);
        assert_eq!(decision.capability, NeededCapability::ExternalCodingAgent);
        assert_eq!(decision.driver.as_ref().map(|d| d.name.as_str()), Some("dsh"));
    }

    #[test]
    fn direct_reply_is_only_for_pure_social_without_history() {
        let reply = route_json(json!({
            "route":"reply",
            "intent":"answer",
            "authorization":"discussion_only",
            "scope":"none",
            "capability":"chat",
            "history_need":"none",
            "direct_reply":"在，你说。",
            "confidence":95
        }));
        let decision = parse_route(&reply, &[]).unwrap();
        assert_eq!(decision.history_need, HistoryNeed::None);
        assert_eq!(decision.direct_reply.as_deref(), Some("在，你说。"));

        // 需要完整历史时不能直达；direct_reply 被忽略、历史回退 Full。
        let full = parse_route(
            &route_json(json!({
                "route":"reply","intent":"answer","authorization":"discussion_only","scope":"none","capability":"chat",
                "history_need":"full","direct_reply":"不该出现"
            })),
            &[],
        ).unwrap();
        assert_eq!(full.history_need, HistoryNeed::Full);
        assert!(full.direct_reply.is_none());

        // 超长 direct_reply 丢弃，且不允许借此跳过历史。
        let long = "答".repeat(DIRECT_REPLY_MAX_CHARS + 1);
        let long = parse_route(
            &route_json(json!({
                "route":"reply","intent":"answer","authorization":"discussion_only","scope":"none","capability":"chat",
                "history_need":"none","direct_reply":long,"confidence":95
            })),
            &[],
        ).unwrap();
        assert!(long.direct_reply.is_none());
        assert_eq!(long.history_need, HistoryNeed::Full);

        // 有读写/仓库动作的回合即使伪造 direct_reply 也不走直达。
        let work = parse_route(
            &route_json(json!({
                "route":"reply","intent":"answer","authorization":"authorized_change","scope":"repository_change","capability":"external_coding_agent",
                "history_need":"none","direct_reply":"不该出现","confidence":95
            })),
            &[],
        ).unwrap();
        assert!(work.direct_reply.is_none() && work.history_need == HistoryNeed::Full);
        assert_eq!(work.route, Route::Handoff);
    }

    #[test]
    fn history_window_never_mutates_the_full_history() {
        let turns: Vec<HistoryTurn> = (0..20).map(|i| turn("u1", &format!("第{i}条"))).collect();
        let recent = trim_history(turns.clone(), HistoryNeed::Recent);
        assert_eq!(recent.len(), RECENT_HISTORY_TURNS);
        assert_eq!(recent.first().unwrap().text, "第8条");
        assert_eq!(recent.last().unwrap().text, "第19条");
        assert!(trim_history(turns.clone(), HistoryNeed::None).is_empty());
        assert_eq!(trim_history(turns, HistoryNeed::Full).len(), 20);

        let reply = route_json(json!({
            "route":"reply","intent":"answer","authorization":"discussion_only","scope":"none","capability":"chat",
            "history_need":"recent","confidence":95
        }));
        let decision = parse_route(&reply, &[]).unwrap();
        assert_eq!(decision.history_need, HistoryNeed::Recent);
        assert!(decision.direct_reply.is_none(), "recent 仍需主模型，不走直达");
    }

    #[test]
    fn structured_check_status_is_the_only_snapshot_fast_path() {
        let status = parse_route(
            &route_json(json!({
                "route":"inline",
                "intent":"check_status",
                "authorization":"read_only",
                "scope":"read_only",
                "capability":"read_evidence",
                "confidence":95
            })),
            &[],
        ).unwrap();
        assert!(can_use_status_snapshot(&status));

        let asks_to_fix = parse_route(
            &route_json(json!({
                "route":"handoff",
                "intent":"modify_work",
                "authorization":"authorized_change",
                "scope":"repository_change",
                "capability":"external_coding_agent"
            })),
            &[],
        ).unwrap();
        assert!(!can_use_status_snapshot(&asks_to_fix));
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
        assert!(system.contains("history_need") && system.contains("direct_reply"), "{system}");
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
        let reply = route_note(Route::Reply);
        let inline = route_note(Route::Inline);
        assert!(reply.contains("直接回答") && reply.contains("交任务"), "{reply}");
        assert!(inline.contains("只读查证") && inline.contains("交任务"), "{inline}");
        assert!(reply.len() <= 95 && inline.len() <= 95, "去向短句要留在 1KiB 预算里：{reply:?} / {inline:?}");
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
        let decision = parse_route(
            &route_json(json!({
                "route":"inline",
                "intent":"check_status",
                "authorization":"read_only",
                "scope":"read_only",
                "capability":"read_evidence",
                "confidence":95
            })),
            &[],
        ).unwrap();
        assert!(can_use_status_snapshot(&decision));
        let reply = snapshot_reply(&[rec], now).expect("active doing card gives snapshot");
        assert!(reply.contains("票据与批量两线跟进"));
        assert!(reply.contains("票据线已收口"));
        assert!(reply.contains("5 分钟前"));
        assert!(reply.contains("约 20 分钟"));
        assert!(reply.contains("没有重新启动后台复查"), "不能把旧结论冒充实时结果");
    }
}
