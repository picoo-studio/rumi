use super::super::history::TRANSCRIPT_LINES;
use super::*;
use crate::agent::llm::{resolve_room_mention, RoomMentionRoute, SessionCompletion};
use crate::agent::rig_rmcp::MentionTools;
use crate::client::mention::{locate_mention, mention_body};
use crate::hub::room_result;
use serde::Serialize;
use std::borrow::Cow;
use std::path::Path;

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
}

fn previous_exchange(room: &VecDeque<Hist>, asker: &str, runner: &str) -> Option<(usize, usize)> {
    // A settled mention uses the accepted message ID as its reply's job ID.
    let mut replies = HashMap::new();
    for (index, line) in room.iter().enumerate().rev() {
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
                && source == runner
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
                && tag != rumi_core::protocol::TAG_SESSION_UPDATE
                && task_id.is_empty() =>
            {
                if let Some(&answer) = replies.get(id.as_str()) {
                    return Some((index, answer));
                }
            }
            _ => {}
        }
    }
    None
}

async fn decide_room_mention(
    data: &Path,
    mention: &RoomMention,
    context: MentionContext,
    mcp_config: Option<&str>,
    dws_preview: bool,
) -> Result<RoomMentionRoute, String> {
    let session = SessionCompletion::load(data)?;
    let duty = crate::executor::read_duty(data, &mention.runner)
        .map(|body| crate::clip_head(&body, 4_000));
    let load_policy =
        || crate::security::perm::load(Some(data), crate::security::perm::Lane::Session);
    let (tools, tools_unavailable) =
        match crate::agent::rig_rmcp::load_mention_tools(mcp_config, &mention.runner, load_policy)
            .await
        {
            Ok(tools) => (tools, false),
            Err(error) => {
                crate::log_err(
                    data,
                    &format!(
                        "@{} 只读工具不可用：{}",
                        mention.runner,
                        crate::security::log_redaction::tool_log(&error),
                    ),
                );
                (Default::default(), true)
            }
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
    })
    .map_err(|error| format!("编码会话请求失败：{error}"))?;
    resolve_room_mention(
        session,
        &prompt,
        &mention.images,
        &tools,
        room_result::INLINE_BYTES,
        dws_preview,
    )
    .await
}

impl Inner {
    pub(super) fn mention_context(&self, asker: &str, runner: &str) -> MentionContext {
        let pair = previous_exchange(&self.room, asker, runner);
        let previous_exchange = pair.and_then(|(question, answer)| {
            Some(Exchange {
                question: context_line(&self.room[question])?.text,
                answer: context_line(&self.room[answer])?.text,
            })
        });
        let mut recent_room: Vec<_> = self
            .room
            .iter()
            .enumerate()
            .rev()
            .filter(|(index, _)| pair.is_none_or(|(q, a)| *index != q && *index != a))
            .filter_map(|(_, line)| context_line(line))
            .take(TRANSCRIPT_LINES - 2 * usize::from(previous_exchange.is_some()))
            .collect();
        recent_room.reverse();
        MentionContext {
            recent_room,
            previous_exchange,
        }
    }

    pub(super) fn route_room_mention(&mut self, mention: RoomMention, context: MentionContext) {
        let std::collections::hash_map::Entry::Vacant(pending) =
            self.pending_room_mentions.entry(mention.id.clone())
        else {
            return;
        };
        let decision_id = nid();
        pending.insert(decision_id.clone());
        let dws_preview = mention.runner == "dws"
            && mention.images.is_empty()
            && self.is_workspace_owner(&mention.asker)
            && crate::executor::dws::enabled(&self.data);
        if dws_preview {
            if let Some(content) = mention.text.strip_prefix("给我发钉钉：") {
                let route = RoomMentionRoute::DwsSelfDm {
                    content: content.to_owned(),
                };
                self.finish_room_mention(&decision_id, mention, Ok(route));
                return;
            }
        }
        let data = self.data.clone();
        let tx = self.local_job_tx.clone();
        let config = self.mcp_configs.get(&mention.asker).cloned();
        tokio::spawn(async move {
            let route =
                decide_room_mention(&data, &mention, context, config.as_deref(), dws_preview).await;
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
        let (display, reflection) = match route {
            Ok(RoomMentionRoute::DwsSelfDm { content }) => {
                if runner != "dws"
                    || !self.is_workspace_owner(&asker)
                    || !crate::executor::dws::enabled(&self.data)
                    || !text.contains(&content)
                {
                    self.room_mention_failed(
                        &asker,
                        &runner,
                        id,
                        "未能从原消息确认完整正文；未准备发送".into(),
                    );
                    return;
                }
                let command = serde_json::json!({"action":"dws-preview","content":content});
                self.on_client(
                    &asker,
                    ClientMsg::Dm {
                        to: RUMI.into(),
                        text: format!("!rumi executor {command}"),
                        ask: true,
                        id: nid(),
                    },
                );
                return;
            }
            Ok(RoomMentionRoute::ReadResult { receipt, markdown }) => {
                let markdown =
                    markdown.and_then(|text| match room_result::save(&self.data, &receipt.body) {
                        Ok(_) => Some(text),
                        Err(error) => {
                            crate::log_err(&self.data, &format!("保存查询原始回执失败：{error}"));
                            None
                        }
                    });
                let display = match markdown {
                    Some(markdown) => Ok(markdown),
                    None => room_result::for_query(&self.data, &receipt.label, &receipt.body),
                };
                (display, None)
            }
            Ok(RoomMentionRoute::Reply { text: answer }) => {
                let answer =
                    crate::ledger::task::chat_task_report_without_events(&answer).unwrap_or(answer);
                let display = room_result::for_chat(&self.data, &answer)
                    .map(|display| display.unwrap_or_else(|| answer.clone()));
                (display, Some(answer))
            }
            Ok(RoomMentionRoute::Task { context }) => {
                let mut flags = AskFlags::task(None);
                flags.images = images;
                flags.submission_id = id.clone();
                flags.task = true;
                flags.require_new_card = true;
                flags.defer_schedule = true;
                flags.room_context = context.filter(|context| !context.trim().is_empty());
                match self.assign_checked(&runner, Scope::Room, &asker, None, text, flags) {
                    Ok(job_id) => {
                        self.tag_assign_for_job(&job_id);
                        self.schedule();
                    }
                    Err(error) => self.room_mention_failed(&asker, &runner, id, error),
                }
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
                self.room_mention_failed(&asker, &runner, id, "完整回复未保存，请重新发送".into());
                return;
            }
        };
        let hist = Hist::Prog {
            job_id: id.clone(),
            scope: Scope::Room,
            asker: asker.clone(),
            runner: runner.clone(),
            to: None,
            phase: Phase::Done,
            text: display.clone(),
            ts,
            gateway_diag: None,
            turn: None,
            tool_actions: Vec::new(),
            card_status: None,
            tag: String::new(),
            task_id: String::new(),
        };
        if let Err(error) = self.persist_chat_item(&hist, None) {
            crate::log_err(&self.data, &format!("执行器回复保存失败：{error}"));
            self.room_mention_failed(&asker, &runner, id, "执行器回复未保存，请重新发送".into());
            return;
        }
        self.fanout(
            &room_mention_outcome(id.clone(), asker.clone(), runner, Phase::Done, display, ts),
            None,
        );
        if let Some(answer) = reflection {
            self.reflect_on_chat(&asker, &id, &text, &answer);
        }
    }

    fn room_mention_failed(&mut self, asker: &str, runner: &str, id: String, text: String) {
        self.send_person(
            asker,
            &room_mention_outcome(
                id,
                asker.into(),
                runner.into(),
                Phase::Error,
                text,
                now_ms(),
            ),
        );
    }
}

fn context_line(item: &Hist) -> Option<Line> {
    hist_line_with(item, |text| crate::clip_head(text, CONTEXT_LINE_CHARS))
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
        gateway_diag: None,
        details: None,
        tag: String::new(),
        task_id: String::new(),
    }
}
