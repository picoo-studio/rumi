use super::*;
use crate::agent::llm::{resolve_room_mention, RoomMentionRoute};
use crate::client::mention::{locate_mention, mention_body};
use std::borrow::Cow;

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

impl Inner {
    pub(super) fn route_room_mention(&mut self, mention: RoomMention, mut history: Vec<Line>) {
        let std::collections::hash_map::Entry::Vacant(pending) =
            self.pending_room_mentions.entry(mention.id.clone())
        else {
            return;
        };
        let decision_id = nid();
        pending.insert(decision_id.clone());
        for line in &mut history {
            line.text = crate::clip_head(&line.text, 1_500);
        }
        let data = self.data.clone();
        let tx = self.local_job_tx.clone();
        tokio::spawn(async move {
            let prompt = serde_json::json!({
                "executor": mention.runner,
                "speaker": mention.asker,
                "recent_room": history,
                "message": mention.text,
            });
            let route = resolve_room_mention(&data, &prompt.to_string(), &mention.images).await;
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
        match route {
            Ok(RoomMentionRoute::Reply { text: answer }) => {
                let answer = crate::ledger::task::chat_task_report(&self.data, &id, &answer)
                    .unwrap_or(answer);
                let ts = now_ms();
                let hist = Hist::Prog {
                    job_id: id.clone(),
                    scope: Scope::Room,
                    asker: asker.clone(),
                    runner: runner.clone(),
                    to: None,
                    phase: Phase::Done,
                    text: answer.clone(),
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
                    self.room_mention_failed(
                        &asker,
                        &runner,
                        id,
                        "执行器回复未保存，请重新发送".into(),
                    );
                    return;
                }
                self.fanout(
                    &room_mention_outcome(
                        id.clone(),
                        asker.clone(),
                        runner,
                        Phase::Done,
                        answer.clone(),
                        ts,
                    ),
                    None,
                );
                self.reflect_on_chat(&asker, &id, &text, &answer);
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
            }
            Err(error) => {
                let message = format!("@{runner} 未处理，未派单：{error}");
                crate::log_err(&self.data, &message);
                self.room_mention_failed(&asker, &runner, id, message);
            }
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
