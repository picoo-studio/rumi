use super::super::history::TRANSCRIPT_LINES;
use super::*;
use crate::agent::llm::{resolve_room_mention, RoomMentionRoute, SessionCompletion};
use crate::agent::rig_rmcp::MentionTools;
use crate::client::mention::{locate_mention, mention_body};
use crate::hub::room_result;
use serde::Serialize;
use std::borrow::Cow;
use std::path::Path;

const DUTY_WARN_CHARS: usize = 4_000;

const CONTEXT_LINE_CHARS: usize = 1_500;

pub(super) fn request_body<'a>(
    text: &'a str,
    leading: Option<(&str, &'a str)>,
    target: Option<&String>,
) -> Option<Cow<'a, str>> {
    if let Some((name, body)) = leading {
        return (!rumi_core::protocol::is_rumi(name)).then_some(Cow::Borrowed(body));
    }
    let target = target.filter(|name| {
        rumi_core::protocol::valid_runner(name) && !rumi_core::protocol::is_rumi(name)
    })?;
    let hit = locate_mention(text, std::slice::from_ref(target))?;
    (hit.token == *target).then(|| Cow::Owned(mention_body(text, hit.start, hit.end)))
}

pub(in crate::hub) struct RoomMention {
    pub(super) id: String,
    pub(super) asker: String,
    pub(super) runner: String,
    pub(super) text: String,
    pub(super) images: Vec<Image>,
}

pub(super) struct MentionContext {
    recent_room: Vec<Line>,
    previous_exchange: Option<Exchange>,
}

#[derive(Serialize)]
struct Exchange {
    answer: String,
    question: String,
}

#[derive(Serialize)]
struct MentionPrompt<'a> {
    duty: Option<&'a str>,
    executor: &'a str,
    message: &'a str,
    previous_exchange: Option<&'a Exchange>,
    read_tools: &'a MentionTools,
    read_tools_unavailable: bool,
    recent_room: &'a [Line],
    speaker: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage: Option<&'a str>,
}

fn room_context(room: &VecDeque<Hist>, asker: &str, runner: &str) -> MentionContext {
    // A settled mention uses the accepted message ID as its reply's job ID.
    let mut replies = HashMap::new();
    let mut recent = Vec::with_capacity(TRANSCRIPT_LINES);
    let mut pair = None;
    for (index, line) in room.iter().enumerate().rev() {
        if recent.len() < TRANSCRIPT_LINES {
            if let Some(line) = hist_line_ref(line) {
                recent.push((index, line));
            }
        }
        if pair.is_some() {
            if recent.len() == TRANSCRIPT_LINES {
                break;
            }
            continue;
        }
        match line {
            Hist::Prog {
                job_id,
                asker: owner,
                runner: source,
                phase: Phase::Done,
                text,
                tag,
                task_id,
                ..
            } if owner == asker
                // 对外投影统一成 rumi；旧历史里仍可能留着执行器名，两种都认。
                && (source == runner || rumi_core::protocol::is_rumi(source))
                && tag.is_empty()
                && task_id.is_empty()
                && !text.trim().is_empty() =>
            {
                replies.entry(job_id.as_str()).or_insert(index);
            }
            Hist::Msg {
                id,
                from,
                tag,
                task_id,
                ..
            } if from == asker
                && !rumi_core::protocol::is_session_update_tag(tag)
                && task_id.is_empty() =>
            {
                pair = replies.get(id.as_str()).map(|&answer| (index, answer));
            }
            _ => {}
        }
    }
    let clip = |text: &str| crate::clip_head(text, CONTEXT_LINE_CHARS);
    let previous_exchange = pair.and_then(|(question, answer)| {
        Some(Exchange {
            question: clip(hist_line_ref(&room[question])?.text),
            answer: clip(hist_line_ref(&room[answer])?.text),
        })
    });
    let mut recent_room: Vec<_> = recent
        .into_iter()
        .filter(|(index, _)| pair.is_none_or(|(q, a)| *index != q && *index != a))
        .take(TRANSCRIPT_LINES - 2 * usize::from(previous_exchange.is_some()))
        .map(|(_, line)| line.project(clip))
        .collect();
    recent_room.reverse();
    MentionContext {
        recent_room,
        previous_exchange,
    }
}

async fn decide_room_mention(
    data: &Path,
    mention: &RoomMention,
    context: MentionContext,
    session_tools_granted: bool,
    card: Option<&rumi_core::protocol::ExecutorCard>,
) -> Result<RoomMentionRoute, String> {
    let session = SessionCompletion::load(data)?;
    let duty = card
        .map(|card| card.duty.clone())
        .filter(|duty| !duty.trim().is_empty());
    if let Some(body) = duty.as_deref() {
        let chars = body.chars().count();
        if chars > DUTY_WARN_CHARS {
            crate::log_err(
                data,
                &format!(
                    "执行器 {} 的 duty 有 {chars} 字符，建议不超过 {DUTY_WARN_CHARS}；超出部分仍会完整注入每轮提示",
                    mention.runner
                ),
            );
        }
    }
    let usage = card
        .map(|card| card.usage.trim())
        .filter(|usage| !usage.is_empty())
        .map(|usage| crate::clip_head(usage, 1_000));
    let (tools, tools_unavailable) = if session_tools_granted {
        let policy = crate::security::perm::load(Some(data), crate::security::perm::Lane::Session);
        match crate::agent::rig_rmcp::load_mention_tools(data, &mention.runner, &policy).await {
            Ok(tools) => (tools, false),
            Err(error) => {
                crate::log_err(
                    data,
                    &format!(
                        "@{} 会话工具不可用：{}",
                        mention.runner,
                        crate::security::log_redaction::tool_log(&error),
                    ),
                );
                (Default::default(), true)
            }
        }
    } else {
        (MentionTools::default(), true)
    };
    let prompt = serde_json::to_string(&MentionPrompt {
        duty: duty.as_deref(),
        executor: &mention.runner,
        message: &mention.text,
        previous_exchange: context.previous_exchange.as_ref(),
        read_tools: &tools,
        read_tools_unavailable: tools_unavailable,
        recent_room: &context.recent_room,
        speaker: &mention.asker,
        usage: usage.as_deref(),
    })
    .map_err(|error| format!("编码会话请求失败：{error}"))?;
    resolve_room_mention(
        session,
        prompt,
        &mention.images,
        &tools,
        room_result::INLINE_BYTES,
    )
    .await
}

impl Inner {
    pub(super) fn mention_context(&self, asker: &str, runner: &str) -> MentionContext {
        room_context(&self.room, asker, runner)
    }

    pub(super) fn route_room_mention(
        &mut self,
        mention: RoomMention,
        context: MentionContext,
        _original_message: bool,
    ) {
        let std::collections::hash_map::Entry::Vacant(pending) =
            self.pending_room_mentions.entry(mention.id.clone())
        else {
            return;
        };
        let decision_id = nid();
        pending.insert(decision_id.clone());
        let data = self.data.clone();
        let tx = self.local_job_tx.clone();
        let card = self.executor_card(&mention.runner);
        let session_tools_granted = self.session_mcp_granted(&mention.asker);
        tokio::spawn(async move {
            let route = decide_room_mention(
                &data,
                &mention,
                context,
                session_tools_granted,
                card.as_ref(),
            )
            .await;
            let _ = tx.send(LocalJobEvent::RoomMention {
                decision_id,
                mention,
                route,
            });
        });
    }

    pub(in crate::hub) fn finish_room_mention(
        &mut self,
        decision_id: &str,
        mention: RoomMention,
        route: Result<RoomMentionRoute, String>,
    ) {
        if self
            .pending_room_mentions
            .get(&mention.id)
            .map(String::as_str)
            != Some(decision_id)
        {
            return;
        }
        self.pending_room_mentions.remove(&mention.id);
        let RoomMention {
            id,
            asker,
            runner,
            text,
            images,
        } = mention;
        let display = match route {
            Ok(RoomMentionRoute::ReadResult { receipt, markdown }) => {
                let markdown =
                    markdown.and_then(|text| match room_result::save(&self.data, &receipt.body) {
                        Ok(_) => Some(text),
                        Err(error) => {
                            crate::log_err(&self.data, &format!("保存查询原始回执失败：{error}"));
                            None
                        }
                    });
                match markdown {
                    Some(markdown) => Ok(markdown),
                    None => room_result::for_query(&self.data, &receipt.label, &receipt.body),
                }
            }
            Ok(RoomMentionRoute::Reply { text: answer }) => room_result::for_chat(&self.data, &answer)
                .map(|display| display.unwrap_or_else(|| answer.clone())),
            Ok(RoomMentionRoute::Task { context, goal }) => {
                let mut flags = AskFlags::task(None);
                flags.images = images;
                flags.submission_id = id.clone();
                flags.task = true;
                flags.require_new_card = true;
                flags.defer_schedule = true;
                flags.goal = goal
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| crate::clip_head(s, 500));
                flags.room_context = context
                    .filter(|context| !context.trim().is_empty())
                    .or_else(|| flags.goal.clone());
                match self.assign_checked(&runner, Scope::Room, &asker, None, text, flags) {
                    Ok(job_id) => {
                        self.tag_assign_for_job(&job_id);
                        self.schedule();
                    }
                    Err(error) => self.room_mention_failed(&asker, &runner, id, error),
                }
                return;
            }
            Ok(RoomMentionRoute::Write { .. }) => {
                self.room_mention_failed(&asker, &runner, id, "执行器写动作已移除；未执行".into());
                return;
            }
            Err(error) => {
                let message = format!("@{runner} 未处理，未派单：{error}");
                crate::log_err(&self.data, &message);
                self.room_mention_failed(&asker, &runner, id, message);
                return;
            }
        };
        let ts = now_ms();
        let display = match display {
            Ok(display) => display,
            Err(error) => {
                crate::log_err(&self.data, &format!("保存房间长回复失败：{error}"));
                self.room_mention_failed(&asker, &runner, id, "执行器回复未保存，请重新发送".into());
                return;
            }
        };
        let hist = Hist::Prog {
            job_id: id.clone(),
            scope: Scope::Room,
            asker: asker.clone(),
            runner: rumi_core::protocol::RUMI.to_string(),
            to: None,
            phase: Phase::Done,
            text: display.clone(),
            ts,
            turn: None,
            tool_actions: Vec::new(),
            card_status: None,
            tag: String::new(),
            task_id: String::new(),
        };
        if let Err(error) = self.persist_chat_item(&hist) {
            crate::log_err(&self.data, &format!("执行器回复保存失败：{error}"));
            self.room_mention_failed(&asker, &runner, id, "执行器回复未保存，请重新发送".into());
            return;
        }
        self.fanout(
            &room_mention_outcome(
                id.clone(),
                asker.clone(),
                rumi_core::protocol::RUMI.to_string(),
                Phase::Done,
                display,
                ts,
            ),
            None,
        );
    }

    fn room_mention_failed(&mut self, asker: &str, _runner: &str, id: String, text: String) {
        self.send_person(
            asker,
            &room_mention_outcome(
                id,
                asker.into(),
                rumi_core::protocol::RUMI.to_string(),
                Phase::Error,
                text,
                now_ms(),
            ),
        );
    }
}

fn room_mention_outcome(
    id: String,
    asker: String,
    runner: String,
    phase: Phase,
    text: String,
    ts: u64,
) -> ServerMsg {
    ServerMsg::Prog {
        job_id: id,
        scope: Scope::Room,
        asker,
        runner,
        to: None,
        phase,
        text,
        ts,
        details: None,
        tag: String::new(),
        task_id: String::new(),
    }
}
