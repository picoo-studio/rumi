use super::super::history::TRANSCRIPT_LINES;
use super::*;
use crate::agent::llm::{resolve_room_mention, RoomMentionRoute, SessionCompletion};
use crate::agent::rig_rmcp::MentionTools;
use crate::client::mention::{locate_mention, mention_body};
use crate::hub::room_result;
use serde::Serialize;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

const DUTY_WARN_CHARS: usize = 4_000;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const CONTEXT_LINE_CHARS: usize = 1_500;
const ACTION_CONFIRMATION_TTL: Duration = Duration::from_secs(300);
const MAX_PENDING_ACTIONS: usize = 32;

type JsonObject = serde_json::Map<String, serde_json::Value>;

pub(in crate::hub) struct PendingAction {
    asker: String,
    runner: String,
    action: String,
    command: Vec<String>,
    draft: JsonObject,
    expires: Instant,
}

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
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    executor_actions: BTreeMap<String, String>,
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
    actions: &BTreeMap<String, crate::executor::ExecutorAction>,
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
        executor_actions: actions
            .iter()
            .map(|(name, action)| (name.clone(), action.description.clone()))
            .collect(),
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

fn action_receipt(action: String, receipt: JsonObject) -> RoomMentionRoute {
    RoomMentionRoute::ActionResult {
        action,
        body: crate::security::log_redaction::tool_log_owned(
            serde_json::Value::Object(receipt).to_string(),
        ),
    }
}

async fn executor_action_process(argv: &[String], args: &JsonObject) -> Result<JsonObject, String> {
    let input = serde_json::to_vec(args).map_err(|_| "无法编码执行器动作参数")?;
    if input.len() > 1024 * 1024 {
        return Err("执行器动作参数超过 1 MiB；未执行".into());
    }
    let mut child = tokio::process::Command::new(&argv[0])
        .args(&argv[1..])
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("执行器动作未启动：{}", error.kind()))?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let mut stdout = child
        .stdout
        .take()
        .expect("piped stdout")
        .take(1024 * 1024 + 1);
    let read = async {
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes).await?;
        drop(stdout);
        Ok::<_, std::io::Error>(bytes)
    };
    let write = async move { stdin.write_all(&input).await };
    let ((), body, status) = tokio::time::timeout(std::time::Duration::from_secs(190), async {
        tokio::try_join!(write, read, child.wait())
    })
    .await
    .map_err(|_| "执行器动作超时；先核对外部状态，勿重试")?
    .map_err(|_| "执行器动作回执读取失败；先核对外部状态，勿重试")?;
    if body.len() > 1024 * 1024 {
        return Err("执行器动作未取得成功回执；先核对外部状态，勿重试".into());
    }
    if !status.success() {
        let error = serde_json::from_slice::<serde_json::Value>(&body).ok();
        return Err(error
            .as_ref()
            .and_then(|value| value.get("error"))
            .and_then(serde_json::Value::as_str)
            .filter(|text| !text.trim().is_empty())
            .map(|text| crate::security::log_redaction::tool_log(&crate::clip_head(text, 500)))
            .unwrap_or_else(|| "执行器动作未取得成功回执；先核对外部状态，勿重试".into()));
    }
    let receipt: JsonObject =
        serde_json::from_slice(&body).map_err(|_| "执行器动作回执无效；先核对外部状态，勿重试")?;
    if receipt.is_empty() {
        return Err("执行器动作没有回执；先核对外部状态，勿重试".into());
    }
    Ok(receipt)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PreparedAction {
    preview: JsonObject,
    draft: JsonObject,
}

pub(in crate::hub) async fn prepare_action(
    actions: &BTreeMap<String, crate::executor::ExecutorAction>,
    action: String,
    arguments: JsonObject,
) -> Result<RoomMentionRoute, String> {
    let entry = actions.get(&action).ok_or("执行器动作未获授权；未执行")?;
    let payload = serde_json::Map::from_iter([
        ("phase".into(), "prepare".into()),
        ("arguments".into(), serde_json::Value::Object(arguments)),
    ]);
    let receipt = executor_action_process(&entry.command, &payload)
        .await
        .map_err(|error| format!("准备执行器动作失败：{error}"))?;
    let PreparedAction { preview, draft } =
        serde_json::from_value(serde_json::Value::Object(receipt))
            .map_err(|_| "执行器动作草稿格式无效；未执行")?;
    if preview.is_empty()
        || draft.is_empty()
        || serde_json::to_vec(&preview).map_or(true, |v| v.len() > 8192)
    {
        return Err("执行器动作草稿为空或预览过长；未执行".into());
    }
    Ok(RoomMentionRoute::PreparedAction {
        action,
        command: entry.command.clone(),
        preview,
        draft,
    })
}

pub(super) fn confirmation_code(text: &str) -> Option<&str> {
    let code = text.trim().strip_prefix("confirm-")?;
    (code.len() == 36 && code.bytes().all(|ch| ch.is_ascii_hexdigit() || ch == b'-'))
        .then_some(code)
}

async fn commit_action(
    data: &Path,
    code: String,
    pending: PendingAction,
) -> Result<RoomMentionRoute, String> {
    let actions = crate::executor::executor_actions(data, &pending.runner)?;
    if actions
        .get(&pending.action)
        .map(|entry| &entry.command)
        != Some(&pending.command)
    {
        return Err("执行器动作授权或命令已变更；未执行".into());
    }
    let payload = serde_json::Map::from_iter([
        ("phase".into(), "commit".into()),
        ("draft".into(), serde_json::Value::Object(pending.draft)),
        ("confirmation_id".into(), code.into()),
    ]);
    let receipt = executor_action_process(&pending.command, &payload).await?;
    if receipt.get("error").is_some_and(|error| !error.is_null())
        || receipt.get("ok").and_then(serde_json::Value::as_bool) == Some(false)
        || receipt.get("success").and_then(serde_json::Value::as_bool) == Some(false)
    {
        return Err("执行器动作未取得成功回执；先核对外部状态，勿重试".into());
    }
    Ok(action_receipt(pending.action, receipt))
}

impl Inner {
    pub(in crate::hub) fn publish_action_draft(
        &mut self,
        id: String,
        asker: String,
        runner: String,
        prepared: RoomMentionRoute,
    ) -> Result<(), String> {
        let RoomMentionRoute::PreparedAction {
            action,
            command,
            preview,
            draft,
        } = prepared
        else {
            return Err("执行器动作未准备；未执行".into());
        };
        if !self.is_workspace_owner(&asker)
            || crate::executor::executor_actions(&self.data, &runner)?
                .get(&action)
                .map(|entry| &entry.command)
                != Some(&command)
        {
            return Err("执行器动作授权已变更；未执行".into());
        }
        let now = Instant::now();
        self.pending_executor_actions
            .retain(|_, pending| pending.expires > now);
        if self.pending_executor_actions.len() >= MAX_PENDING_ACTIONS {
            return Err("待确认操作过多；未执行".into());
        }
        let preview = serde_json::Value::Object(preview).to_string();
        if matches!(
            crate::security::log_redaction::tool_log_view(&preview),
            Cow::Owned(_)
        ) {
            return Err("执行器动作预览含敏感信息；未执行".into());
        }
        let code = crate::agent::llm::session_id();
        self.pending_executor_actions.insert(
            code.clone(),
            PendingAction {
                asker: asker.clone(),
                runner: runner.clone(),
                action,
                command,
                draft,
                expires: now + ACTION_CONFIRMATION_TTL,
            },
        );
        let text = format!(
            "待确认，尚未执行：\n```json\n{preview}\n```\n确认后回复 `@{runner} confirm-{code}`（5 分钟内，仅一次）。"
        );
        let mut outcome = room_mention_outcome(
            id,
            asker.clone(),
            rumi_core::protocol::RUMI.to_string(),
            Phase::Done,
            text,
            now_ms(),
        );
        if let ServerMsg::Prog { tag, .. } = &mut outcome {
            *tag = format!("{}{code}", rumi_core::protocol::TAG_EXECUTOR_ACTION_CONFIRM);
        }
        self.send_person(&asker, &outcome);
        Ok(())
    }

    fn take_executor_action(
        &mut self,
        asker: &str,
        runner: Option<&str>,
        code: &str,
    ) -> Option<PendingAction> {
        if !self.is_workspace_owner(asker)
            || !self
                .pending_executor_actions
                .get(code)
                .is_some_and(|pending| {
                    pending.asker == asker
                        && runner.is_none_or(|runner| pending.runner == runner)
                        && pending.expires > Instant::now()
                })
        {
            return None;
        }
        self.pending_executor_actions.remove(code)
    }

    pub(super) fn confirm_executor_action(
        &mut self,
        asker: &str,
        code: String,
    ) -> Result<(), String> {
        let pending = self
            .take_executor_action(asker, None, &code)
            .ok_or("没有匹配的待确认操作，或确认已过期；未执行")?;
        let mention = RoomMention {
            id: nid(),
            asker: asker.into(),
            runner: pending.runner.clone(),
            text: String::new(),
            images: Vec::new(),
        };
        let decision_id = nid();
        self.pending_room_mentions
            .insert(mention.id.clone(), decision_id.clone());
        let data = self.data.clone();
        let tx = self.local_job_tx.clone();
        tokio::spawn(async move {
            let route = commit_action(&data, code, pending).await;
            let _ = tx.send(LocalJobEvent::RoomMention {
                decision_id,
                mention,
                route,
            });
        });
        Ok(())
    }

    pub(super) fn mention_context(&self, asker: &str, runner: &str) -> MentionContext {
        room_context(&self.room, asker, runner)
    }

    /// 点名会话（正常对话的增强）里准备执行器写动作草稿：复用既有草稿发布与确认码
    /// 流程。即时回执只报校验结果；草稿与确认提示经 `finish_room_mention` 单独发给用户。
    pub(in crate::hub) fn prepare_executor_action_from_session(
        &mut self,
        job_id: String,
        action: String,
        arguments: JsonObject,
        reply: tokio::sync::oneshot::Sender<Result<String, String>>,
    ) {
        let Some(job) = self.jobs.get(&job_id).filter(|job| {
            job.mention
                && job.chat
                && job_host(job) == HUB_CHAT_HOST
                && job.life == Life::Inflight
        }) else {
            let _ = reply.send(Err("当前会话不能准备执行器动作；未执行".into()));
            return;
        };
        if !self.is_workspace_owner(&job.asker) {
            let _ = reply.send(Err("仅工作空间主人可准备执行器动作；未执行".into()));
            return;
        }
        let actions = match crate::executor::executor_actions(&self.data, &job.runner) {
            Ok(actions) => actions,
            Err(error) => {
                let _ = reply.send(Err(error));
                return;
            }
        };
        if !actions.contains_key(&action) {
            let _ = reply.send(Err(format!("执行器动作 {action} 未获授权；未执行")));
            return;
        }
        let mention = RoomMention {
            id: nid(),
            asker: job.asker.clone(),
            runner: job.runner.clone(),
            text: String::new(),
            images: Vec::new(),
        };
        let decision_id = nid();
        self.pending_room_mentions
            .insert(mention.id.clone(), decision_id.clone());
        let tx = self.local_job_tx.clone();
        let _ = reply.send(Ok(
            "已请求准备执行器动作草稿；确认提示将单独发送，确认前不执行。".into(),
        ));
        tokio::spawn(async move {
            let route = prepare_action(&actions, action, arguments).await;
            let _ = tx.send(LocalJobEvent::RoomMention {
                decision_id,
                mention,
                route,
            });
        });
    }

    pub(super) fn route_room_mention(
        &mut self,
        mention: RoomMention,
        context: MentionContext,
        original_message: bool,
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
        let workspace_owner = self.is_workspace_owner(&mention.asker);
        let session_tools_granted = self.session_mcp_granted(&mention.asker);
        let can_write = workspace_owner
            && original_message
            && mention.id.starts_with("chat-v1-")
            && mention.images.is_empty();
        let confirmation = confirmation_code(&mention.text).map(|code| {
            let pending = can_write
                .then(|| self.take_executor_action(&mention.asker, Some(&mention.runner), code))
                .flatten();
            (code.to_owned(), pending)
        });
        tokio::spawn(async move {
            let route = if let Some((code, pending)) = confirmation {
                match pending {
                    Some(pending) => commit_action(&data, code, pending).await,
                    None => Err("没有匹配的待确认操作，或确认已过期；未执行".into()),
                }
            } else {
                async {
                    let actions = if can_write {
                        crate::executor::executor_actions(&data, &mention.runner)?
                    } else {
                        BTreeMap::new()
                    };
                    match decide_room_mention(
                        &data,
                        &mention,
                        context,
                        session_tools_granted,
                        &actions,
                        card.as_ref(),
                    )
                    .await
                    {
                        Ok(RoomMentionRoute::Write { action, arguments }) => {
                            prepare_action(&actions, action, arguments).await
                        }
                        route => route,
                    }
                }
                .await
            };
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
        let (display, action_receipt) = match route {
            Ok(draft @ RoomMentionRoute::PreparedAction { .. }) => {
                if let Err(error) = self.publish_action_draft(
                    id.clone(),
                    asker.clone(),
                    runner.clone(),
                    draft,
                ) {
                    self.room_mention_failed(&asker, &runner, id, error);
                }
                return;
            }
            Ok(RoomMentionRoute::Write { .. }) => {
                self.room_mention_failed(&asker, &runner, id, "执行器动作未准备；未执行".into());
                return;
            }
            Ok(RoomMentionRoute::ActionResult { action, body }) => (
                room_result::for_query(&self.data, &format!("执行器动作 `{action}` 回执："), &body),
                true,
            ),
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
                (display, false)
            }
            Ok(RoomMentionRoute::Reply { text: answer }) => {
                let answer =
                    crate::ledger::task::chat_task_report_without_events(&answer).unwrap_or(answer);
                let display = room_result::for_chat(&self.data, &answer)
                    .map(|display| display.unwrap_or_else(|| answer.clone()));
                (display, false)
            }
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
            Err(error) => {
                let message = format!("@{runner} 未处理，未派单：{error}");
                crate::log_err(&self.data, &message);
                self.room_mention_failed(&asker, &runner, id, message);
                return;
            }
        };
        let save_error = if action_receipt {
            "执行器动作已有回执但保存失败；先核对外部状态，勿重试"
        } else {
            "执行器回复未保存，请重新发送"
        };
        let ts = now_ms();
        let display = match display {
            Ok(display) => display,
            Err(error) => {
                crate::log_err(&self.data, &format!("保存房间长回复失败：{error}"));
                self.room_mention_failed(&asker, &runner, id, save_error.into());
                return;
            }
        };
        let hist = Hist::Prog {
            job_id: id.clone(),
            scope: Scope::Room,
            asker: asker.clone(),
            // 对外只露 rumi；执行器身份留在内部路由。
            runner: rumi_core::protocol::RUMI.to_string(),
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
            self.room_mention_failed(&asker, &runner, id, save_error.into());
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
        gateway_diag: None,
        details: None,
        tag: String::new(),
        task_id: String::new(),
    }
}

#[cfg(test)]
mod adapter_contract_tests {
    use super::*;
    use serde_json::{json, Value};

    /// 权威样例见 src/agent/fixtures/adapter-contract.json；适配器仓库同步互跑。
    #[tokio::test]
    async fn action_payloads_match_the_adapter_contract_fixture() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../agent/fixtures/adapter-contract.json"
        ))
        .unwrap();
        let sample = &fixture["actions"];
        let dir = std::env::temp_dir().join(format!(
            "rumi-adapter-action-{}",
            rumi_core::protocol::nid()
        ));
        std::fs::create_dir_all(dir.join("executors/bridge")).unwrap();
        let script = dir.join("adapter.sh");
        let capture = dir.join("capture.jsonl");
        std::fs::write(
            &script,
            r#"set -eu
request=$(/bin/cat)
printf '%s\n' "$request" >> "$1"
case "$request" in
  *'"phase":"prepare"'*) printf '%s' "$2" ;;
  *'"phase":"commit"'*) printf '%s' "$3" ;;
  *) exit 1 ;;
esac
"#,
        )
        .unwrap();
        let command: Vec<String> = vec![
            "/bin/sh".into(),
            script.display().to_string(),
            capture.display().to_string(),
            sample["prepare_receipt"].to_string(),
            sample["commit_receipt"].to_string(),
        ];
        let mut actions = BTreeMap::new();
        actions.insert(
            "send".to_string(),
            crate::executor::ExecutorAction {
                description: "Send a message".into(),
                command: command.clone(),
            },
        );
        let arguments = sample["prepare_request"]["arguments"]
            .as_object()
            .unwrap()
            .clone();
        let route = prepare_action(&actions, "send".into(), arguments).await.unwrap();
        let RoomMentionRoute::PreparedAction { draft, .. } = route else {
            panic!("prepare 应返回私有草稿");
        };
        assert_eq!(
            serde_json::Value::Object(draft.clone()),
            sample["prepare_receipt"]["draft"]
        );

        std::fs::write(
            dir.join("executors/bridge/executor.json"),
            json!({"id":"bridge","actions":{"send":{"description":"Send a message","command":command}}})
                .to_string(),
        )
        .unwrap();
        std::fs::write(
            dir.join("rumi.config.json"),
            r#"{"permissions":{"allow":["executor_action/bridge/send"]}}"#,
        )
        .unwrap();
        let code = sample["commit_request"]["confirmation_id"]
            .as_str()
            .unwrap()
            .to_string();
        let pending = PendingAction {
            asker: "owner".into(),
            runner: "bridge".into(),
            action: "send".into(),
            command,
            draft,
            expires: Instant::now() + Duration::from_secs(300),
        };
        let route = commit_action(&dir, code, pending).await.unwrap();
        assert!(matches!(route, RoomMentionRoute::ActionResult { action, .. } if action == "send"));

        let sent = std::fs::read_to_string(&capture).unwrap();
        let mut lines = sent.lines();
        let prepare: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        let commit: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert_eq!(prepare, sample["prepare_request"]);
        assert_eq!(commit, sample["commit_request"]);
        assert!(lines.next().is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
