//! 待答记录的 hub 接线：rumi 提问时落一条，用户下一条命中就转成一张零上下文任务卡。
//!
//! 两件事：
//! 1. 对话轮结束（`settle` 的 chat 分支）时，如果这轮回答以选项式提问收尾，
//!    就把问题、选项、来源轮次落成一条待答记录。
//! 2. 用户下一条消息进 `assign` 时先查待答记录：命中就按记录解释「行/A/按这个」
//!    的指代，建一张停在 `planned` 的卡，房间回一行回执；不命中照旧当普通对话。
//!
//! 卡先停一步（`planned`，不 `queued`）：与「会话 lane 让位」那套直接开跑相反，
//! 这儿的短回复只是把指代固定下来，值不值得干还得人扫一眼。

use super::pending_question as pq;
use super::*;

/// 一张待答卡的全部输入：短回复按记录解释出来的原问题、被选答案与来源。
struct PlannedCard<'a> {
    runner: &'a str,
    scope: Scope,
    asker: &'a str,
    question: &'a pq::PendingQuestion,
    reply: &'a str,
    picked: &'a pq::PendingOption,
}

impl Inner {
    /// rumi 在对话里提出选项式问题：落一条待答记录，用户下一句才有指代可查。
    pub(super) fn remember_pending_question(&mut self, job: &Job, answer: &str) {
        if !job.chat || super::session_route::aide_draft(answer).is_some() {
            return;
        }
        let Some((prompt, options)) = pq::parse_question(answer) else {
            return;
        };
        let session = pq::session_key(job.scope == Scope::Room, job.to.as_deref().unwrap_or(""));
        let created_ms = now_ms();
        let version = pq::version_of(&prompt, &options);
        let mut rows = pq::load(&self.data);
        // 同一会话只留最新一条待答：新问题取代旧问题，旧记录不再解释新消息。
        for row in rows
            .iter_mut()
            .filter(|row| row.source_session == session && row.status == pq::PendingStatus::Pending)
        {
            row.status = pq::PendingStatus::Expired;
        }
        rows.push(pq::PendingQuestion {
            question_id: pq::question_id(&version, created_ms),
            version,
            prompt,
            options,
            source_session: session,
            source_turn: job.id.clone(),
            asker: job.asker.clone(),
            created_ms,
            status: pq::PendingStatus::Pending,
            ..Default::default()
        });
        if let Err(error) = pq::save(&self.data, &rows) {
            crate::log_err(&self.data, &format!("待答记录保存失败：{error}"));
        }
    }

    /// 用户下一条消息：命中待答记录就建一张停在 `planned` 的卡并回执。
    ///
    /// 返回新卡号；`None` 表示没命中（这条消息照旧走普通对话）。
    pub(super) fn answer_pending_question(
        &mut self,
        runner: &str,
        scope: Scope,
        asker: &str,
        to: Option<&str>,
        text: &str,
    ) -> Option<String> {
        let session = pq::session_key(scope == Scope::Room, to.unwrap_or(""));
        let now = now_ms();
        let mut rows = pq::load(&self.data);
        if rows.is_empty() {
            return None;
        }
        let index = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.status == pq::PendingStatus::Pending)
            .filter(|(_, row)| row.source_session == session && row.asker == asker)
            .max_by_key(|(_, row)| row.created_ms)
            .map(|(index, _)| index)?;
        if now.saturating_sub(rows[index].created_ms) > pq::MAX_AGE_MS {
            // 过期就不再拿它解释新消息，也不留着一个永远解释不了的指代。
            rows[index].status = pq::PendingStatus::Expired;
            if let Err(error) = pq::save(&self.data, &rows) {
                crate::log_err(&self.data, &format!("待答记录保存失败：{error}"));
            }
            return None;
        }
        let picked_index = pq::interpret(text, &rows[index].options)?;
        let question = rows[index].clone();
        let picked = question.options[picked_index].clone();
        let card_id = self.create_planned_card(PlannedCard {
            runner,
            scope,
            asker,
            question: &question,
            reply: text,
            picked: &picked,
        });
        rows[index].status = pq::PendingStatus::Answered;
        rows[index].answer = format!("{}（{}）", picked.id, picked.label);
        rows[index].card_id = card_id.clone();
        if let Err(error) = pq::save(&self.data, &rows) {
            crate::log_err(&self.data, &format!("待答记录保存失败：{error}"));
        }
        self.publish_tasks();
        let receipt = format!("已建卡 {card_id}，结论在卡里");
        let tag = rumi_core::protocol::TAG_DISPATCH;
        if scope == Scope::Room {
            self.note_tagged(&receipt, tag, &card_id);
        } else {
            self.send_person(
                asker,
                &ServerMsg::Sys {
                    text: receipt,
                    ts: now_ms(),
                    tag: tag.into(),
                    task_id: card_id.clone(),
                },
            );
        }
        Some(card_id)
    }

    /// 建卡但不开跑：只有任务记录，没有 job，状态停在 `planned` 等人放行。
    fn create_planned_card(&mut self, card: PlannedCard<'_>) -> String {
        use crate::ledger::task::{self, SourceKind, TaskKind, TaskRecord, TaskStatus};
        let PlannedCard {
            runner,
            scope,
            asker,
            question,
            reply,
            picked,
        } = card;
        let card_id = rumi_core::protocol::nid();
        let ts = now_ms();
        let body = pq::card_body(question, reply, picked);
        let record = TaskRecord {
            id: card_id.clone(),
            title: pq::card_title(picked),
            goal: body.clone(),
            original_request: body,
            source: task::TaskSource {
                kind: SourceKind::Chat,
                from: asker.to_string(),
                submission_id: format!("pending-answer:{}", question.question_id),
            },
            status: TaskStatus::Planned,
            kind: TaskKind::Planned,
            scope: if scope == Scope::Room { "room" } else { "dm" }.to_string(),
            runner: runner.to_string(),
            created_ms: ts,
            updated_ms: ts,
            steps: vec![rumi_core::protocol::TaskStep {
                n: 1,
                title: format!("按被选答案「{}」执行", picked.label),
                status: rumi_core::protocol::StepStatus::Pending,
                ..Default::default()
            }],
            acceptance: vec![crate::prompts::task::pending_answer_acceptance(&picked.label)],
            no_go: vec![crate::prompts::task::PENDING_ANSWER_NO_GO.into()],
            ..Default::default()
        };
        if let Err(error) = task::save(&self.data, &record) {
            crate::log_err(
                &self.data,
                &format!("待答转任务卡写入失败 {card_id}: {error}"),
            );
            return card_id;
        }
        task::append_log(
            &self.data,
            &card_id,
            "pending_answer",
            None,
            &question.source_turn,
            &format!("按待答记录 {} 解释短回复后建卡", question.question_id),
        );
        self.publish_tasks();
        card_id
    }
}
