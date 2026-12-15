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
const WRITE_CONFIRMATION_TTL: Duration = Duration::from_secs(300);
const MAX_PENDING_WRITES: usize = 32;

type JsonObject = serde_json::Map<String, serde_json::Value>;

pub(in crate::hub) struct PendingWrite {
    asker: String,
    runner: String,
    action: String,
    command: Vec<String>,
    draft: JsonObject,
    in_chat_only: bool,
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
    write_actions: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_target: Option<&'a str>,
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
    workspace_owner: bool,
    reply_target: Option<&str>,
    writes: &BTreeMap<String, crate::executor::SessionWrite>,
) -> Result<RoomMentionRoute, String> {
    let session = SessionCompletion::load(data)?;
    let duty = crate::executor::read_duty(data, &mention.runner);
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
    let usage = crate::executor::read_usage(data, &mention.runner);
    let (tools, tools_unavailable) = if workspace_owner {
        let policy = crate::security::perm::load(Some(data), crate::security::perm::Lane::Session);
        match crate::agent::rig_rmcp::load_mention_tools(data, &mention.runner, &policy).await {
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
        }
    } else {
        (MentionTools::default(), true)
    };
    let message = if reply_target.is_some() {
        Cow::Owned(rumi_core::protocol::unquoted(&mention.text))
    } else {
        Cow::Borrowed(mention.text.as_str())
    };
    let prompt = serde_json::to_string(&MentionPrompt {
        duty: duty.as_deref(),
        executor: &mention.runner,
        message: &message,
        previous_exchange: context.previous_exchange.as_ref(),
        read_tools: &tools,
        read_tools_unavailable: tools_unavailable,
        write_actions: writes
            .iter()
            .map(|(name, action)| (name.clone(), action.description.clone()))
            .collect(),
        reply_target,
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

async fn run_session_action(
    data: &Path,
    mention: &RoomMention,
    workspace_owner: bool,
) -> Result<RoomMentionRoute, String> {
    if !workspace_owner || !mention.id.starts_with("chat-v1-") || !mention.images.is_empty() {
        return Err("会话直达动作仅接受工作区主人发出的无图片原始消息".into());
    }
    let (action, input) = mention
        .text
        .strip_prefix('/')
        .and_then(|text| text.split_once(char::is_whitespace))
        .filter(|(action, input)| !action.is_empty() && input.len() <= 1024 * 1024)
        .ok_or("用法：@执行器 /动作 {JSON 参数}")?;
    let args: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(input.trim()).map_err(|error| {
            format!(
                "会话直达需要 JSON 对象参数（{error}）；原文前 200 字符：{}",
                crate::clip_prefix_with_ellipsis(input.trim(), 200)
            )
        })?;
    execute_session_action(data, &mention.runner, action, &args).await
}

fn literal_reply_body(message: &str, session_id: &str, text: &str) -> bool {
    let text_is_quoted = [("\"", "\""), ("“", "”"), ("「", "」"), ("`", "`")]
        .iter()
        .any(|(open, close)| message.contains(&format!("{open}{text}{close}")));
    let message = message.trim();
    let word = |ch: char| ch.is_ascii_alphanumeric() || ch == '_';
    let at_edge = message
        .strip_prefix(text)
        .is_some_and(|after| !text.ends_with(word) || !after.starts_with(word))
        || message
            .strip_suffix(text)
            .is_some_and(|before| !text.starts_with(word) || !before.ends_with(word));
    !text.trim().is_empty()
        && !text.contains(session_id)
        && (at_edge || text_is_quoted)
}

async fn execute_session_action(
    data: &Path,
    runner: &str,
    action: &str,
    args: &serde_json::Map<String, serde_json::Value>,
) -> Result<RoomMentionRoute, String> {
    let argv = crate::executor::session_command(data, runner, action)?;
    let receipt = session_process(&argv, args).await?;
    Ok(action_receipt(action.into(), receipt))
}

fn action_receipt(action: String, receipt: JsonObject) -> RoomMentionRoute {
    RoomMentionRoute::ActionResult {
        action,
        body: crate::security::log_redaction::tool_log_owned(
            serde_json::Value::Object(receipt).to_string(),
        ),
    }
}

async fn session_process(argv: &[String], args: &JsonObject) -> Result<JsonObject, String> {
    let input = serde_json::to_vec(args).map_err(|_| "无法编码会话直达参数")?;
    if input.len() > 1024 * 1024 {
        return Err("会话直达参数超过 1 MiB；未发送".into());
    }
    let mut child = tokio::process::Command::new(&argv[0])
        .args(&argv[1..])
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("会话直达未启动：{}", error.kind()))?;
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
    .map_err(|_| "会话直达超时；先核对原会话，勿重发")?
    .map_err(|_| "会话直达回执读取失败；先核对原会话，勿重发")?;
    if body.len() > 1024 * 1024 {
        return Err("会话直达未取得成功回执；先核对原会话，勿重发".into());
    }
    if !status.success() {
        let error = serde_json::from_slice::<serde_json::Value>(&body).ok();
        return Err(error
            .as_ref()
            .and_then(|value| value.get("error"))
            .and_then(serde_json::Value::as_str)
            .filter(|text| !text.trim().is_empty())
            .map(|text| crate::security::log_redaction::tool_log(&crate::clip_head(text, 500)))
            .unwrap_or_else(|| "会话直达未取得成功回执；先核对原会话，勿重发".into()));
    }
    let receipt: JsonObject =
        serde_json::from_slice(&body).map_err(|_| "会话直达回执无效；先核对原会话，勿重发")?;
    if receipt.is_empty() {
        return Err("会话直达没有回执；先核对原会话，勿重发".into());
    }
    Ok(receipt)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PreparedWrite {
    preview: JsonObject,
    draft: JsonObject,
}

async fn prepare_write(
    writes: &BTreeMap<String, crate::executor::SessionWrite>,
    action: String,
    arguments: JsonObject,
) -> Result<RoomMentionRoute, String> {
    let entry = writes.get(&action).ok_or("会话写操作未获授权；未执行")?;
    let payload = serde_json::Map::from_iter([
        ("phase".into(), "prepare".into()),
        ("arguments".into(), serde_json::Value::Object(arguments)),
    ]);
    let receipt = session_process(&entry.command, &payload)
        .await
        .map_err(|error| format!("准备会话写操作失败：{error}"))?;
    let PreparedWrite { preview, draft } =
        serde_json::from_value(serde_json::Value::Object(receipt))
            .map_err(|_| "会话写操作草稿格式无效；未执行")?;
    if preview.is_empty()
        || draft.is_empty()
        || serde_json::to_vec(&preview).map_or(true, |v| v.len() > 8192)
    {
        return Err("会话写操作草稿为空或预览过长；未执行".into());
    }
    Ok(RoomMentionRoute::PreparedWrite {
        action,
        command: entry.command.clone(),
        preview,
        draft,
    })
}

pub(in crate::hub) fn chat_draft_tool(
    data: &Path,
    job_id: &str,
    tx: &mpsc::UnboundedSender<LocalJobEvent>,
) -> Result<Option<rig_core::tool::DynamicTool>, String> {
    use rig_core::tool::{DynamicTool, ToolExecutionError, ToolOutput};

    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct DraftRequest {
        capability: String,
        arguments: JsonObject,
    }

    let writes = crate::executor::chat_session_writes(data)?;
    if writes.is_empty() {
        return Ok(None);
    }
    let description = format!(
        "为用户当前明确要求的外部操作准备一份草稿，不会执行。先用只读工具核对唯一目标；\
         没有唯一匹配就向用户澄清，不猜、不群发。草稿由用户核对后确认。可用能力：{}",
        writes
            .iter()
            .map(|(key, entry)| format!("{key}: {}", entry.description))
            .collect::<Vec<_>>()
            .join("；"),
    );
    let parameters = serde_json::json!({
        "type":"object","properties":{
            "capability":{"type":"string","enum":writes.keys().collect::<Vec<_>>()},
            "arguments":{"type":"object"}
        },"required":["capability","arguments"],"additionalProperties":false
    });
    let data = data.to_owned();
    let job_id = job_id.to_owned();
    let tx = tx.clone();
    let advertised = std::sync::Arc::new(writes);
    let published = std::sync::Arc::new(tokio::sync::Mutex::new(false));
    Ok(Some(DynamicTool::new(
        rig_core::message::ToolName::new("rumi_session_draft").expect("valid draft tool name"),
        description,
        parameters,
        move |args| {
            let advertised = advertised.clone();
            let (data, job_id, tx, published) =
                (data.clone(), job_id.clone(), tx.clone(), published.clone());
            Box::pin(async move {
                let DraftRequest {
                    capability,
                    arguments,
                } = serde_json::from_value(args)
                    .map_err(|error| ToolExecutionError::invalid_args(error.to_string()))?;
                if !advertised.contains_key(&capability) {
                    return Err(ToolExecutionError::invalid_args("会话写能力未开放；未发送"));
                }
                let (runner, action) = capability
                    .split_once('/')
                    .ok_or_else(|| ToolExecutionError::other("无效会话写能力；未发送"))?;
                let mut published = published.lock().await;
                if *published {
                    return Err(ToolExecutionError::other(
                        "本轮已展示一份待确认草稿；未发送",
                    ));
                }
                let mut writes = crate::executor::session_writes(&data, runner)
                    .map_err(ToolExecutionError::other)?;
                writes.retain(|_, entry| entry.in_chat);
                let draft = prepare_write(&writes, action.to_owned(), arguments)
                    .await
                    .map_err(ToolExecutionError::other)?;
                let (reply, result) = tokio::sync::oneshot::channel();
                tx.send(LocalJobEvent::SessionDraft {
                    job_id,
                    runner: runner.to_owned(),
                    draft,
                    reply,
                })
                .map_err(|_| ToolExecutionError::other("Hub 无法接收草稿；未发送"))?;
                result
                    .await
                    .map_err(|_| ToolExecutionError::other("Hub 未确认展示草稿；未发送"))?
                    .map_err(ToolExecutionError::other)?;
                *published = true;
                Ok(ToolOutput::text(
                    "已向发起人私下展示草稿，待确认；尚未发送。",
                ))
            })
        },
    )))
}

fn confirmation_code(text: &str) -> Option<&str> {
    let code = text.trim().strip_prefix("confirm-")?;
    (code.len() == 36 && code.bytes().all(|ch| ch.is_ascii_hexdigit() || ch == b'-'))
        .then_some(code)
}

async fn commit_write(
    data: &Path,
    code: String,
    pending: PendingWrite,
) -> Result<RoomMentionRoute, String> {
    let writes = crate::executor::session_writes(data, &pending.runner)?;
    if writes
        .get(&pending.action)
        .filter(|entry| !pending.in_chat_only || entry.in_chat)
        .map(|entry| &entry.command)
        != Some(&pending.command)
    {
        return Err("会话写操作权限或命令已变更；未执行".into());
    }
    let payload = serde_json::Map::from_iter([
        ("phase".into(), "commit".into()),
        ("draft".into(), serde_json::Value::Object(pending.draft)),
        ("confirmation_id".into(), code.into()),
    ]);
    let receipt = session_process(&pending.command, &payload).await?;
    if receipt.get("error").is_some_and(|error| !error.is_null())
        || receipt.get("ok").and_then(serde_json::Value::as_bool) == Some(false)
        || receipt.get("success").and_then(serde_json::Value::as_bool) == Some(false)
    {
        return Err("会话写操作未取得成功回执；先核对外部状态，勿重试".into());
    }
    Ok(action_receipt(pending.action, receipt))
}

impl Inner {
    pub(in crate::hub) fn publish_write_draft(
        &mut self,
        id: String,
        asker: String,
        runner: String,
        prepared: RoomMentionRoute,
        in_chat_only: bool,
    ) -> Result<(), String> {
        let RoomMentionRoute::PreparedWrite {
            action,
            command,
            preview,
            draft,
        } = prepared
        else {
            return Err("会话写操作未准备；未执行".into());
        };
        if !self.is_workspace_owner(&asker)
            || crate::executor::session_writes(&self.data, &runner)?
                .get(&action)
                .filter(|entry| !in_chat_only || entry.in_chat)
                .map(|entry| &entry.command)
                != Some(&command)
        {
            return Err("会话写操作权限已变更；未执行".into());
        }
        let now = Instant::now();
        self.pending_session_writes
            .retain(|_, pending| pending.expires > now);
        if self.pending_session_writes.len() >= MAX_PENDING_WRITES {
            return Err("待确认操作过多；未执行".into());
        }
        let preview = serde_json::Value::Object(preview).to_string();
        if matches!(
            crate::security::log_redaction::tool_log_view(&preview),
            Cow::Owned(_)
        ) {
            return Err("会话写操作的预览含敏感信息；未执行".into());
        }
        let code = crate::agent::llm::session_id();
        self.pending_session_writes.insert(
            code.clone(),
            PendingWrite {
                asker: asker.clone(),
                runner: runner.clone(),
                action,
                command,
                draft,
                in_chat_only,
                expires: now + WRITE_CONFIRMATION_TTL,
            },
        );
        let text = format!("待确认，尚未执行：\n```json\n{preview}\n```\n确认后回复 `@{runner} confirm-{code}`（5 分钟内，仅一次）。");
        let mut outcome =
            room_mention_outcome(id, asker.clone(), runner, Phase::Done, text, now_ms());
        if let ServerMsg::Prog { tag, .. } = &mut outcome {
            *tag = format!("{}{code}", rumi_core::protocol::TAG_SESSION_WRITE_CONFIRM);
        }
        self.send_person(&asker, &outcome);
        Ok(())
    }

    fn take_session_write(
        &mut self,
        asker: &str,
        runner: Option<&str>,
        code: &str,
    ) -> Option<PendingWrite> {
        if !self.is_workspace_owner(asker)
            || !self
                .pending_session_writes
                .get(code)
                .is_some_and(|pending| {
                    pending.asker == asker
                        && runner.is_none_or(|runner| pending.runner == runner)
                        && pending.expires > Instant::now()
                })
        {
            return None;
        }
        self.pending_session_writes.remove(code)
    }

    pub(super) fn confirm_session_write(
        &mut self,
        asker: &str,
        code: String,
    ) -> Result<(), String> {
        let pending = self
            .take_session_write(asker, None, &code)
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
            let route = commit_write(&data, code, pending).await;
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

    pub(super) fn route_room_mention(
        &mut self,
        mention: RoomMention,
        context: MentionContext,
        explicit_action: bool,
        reply_target: Option<String>,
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
        let workspace_owner = self.is_workspace_owner(&mention.asker);
        let can_write = workspace_owner
            && original_message
            && mention.id.starts_with("chat-v1-")
            && mention.images.is_empty();
        let confirmation = confirmation_code(&mention.text).map(|code| {
            let pending = can_write
                .then(|| self.take_session_write(&mention.asker, Some(&mention.runner), code))
                .flatten();
            (code.to_owned(), pending)
        });
        tokio::spawn(async move {
            let route = if let Some((code, pending)) = confirmation {
                match pending {
                    Some(pending) => commit_write(&data, code, pending).await,
                    None => Err("没有匹配的待确认操作，或确认已过期；未执行".into()),
                }
            } else if explicit_action {
                run_session_action(&data, &mention, workspace_owner).await
            } else {
                async {
                    let writes = if can_write {
                        crate::executor::session_writes(&data, &mention.runner)?
                    } else {
                        BTreeMap::new()
                    };
                    match decide_room_mention(
                        &data,
                        &mention,
                        context,
                        workspace_owner,
                        reply_target.as_deref(),
                        &writes,
                    )
                    .await
                    {
                        Ok(RoomMentionRoute::Send { session_id, text })
                            if workspace_owner
                                && reply_target.as_deref() == Some(session_id.as_str())
                                && literal_reply_body(
                                    &rumi_core::protocol::unquoted(&mention.text),
                                    &session_id,
                                    &text,
                                ) =>
                        {
                            Ok(RoomMentionRoute::Send { session_id, text })
                        }
                        Ok(RoomMentionRoute::Send { .. }) => {
                            Err("不能从当前原文确认唯一会话或发送正文；未发送".into())
                        }
                        Ok(RoomMentionRoute::Write { action, arguments }) => {
                            prepare_write(&writes, action, arguments).await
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
        let route = match route {
            Ok(RoomMentionRoute::Send { session_id, text }) => {
                if self.is_workspace_owner(&mention.asker) {
                    let decision_id = nid();
                    self.pending_room_mentions
                        .insert(mention.id.clone(), decision_id.clone());
                    let data = self.data.clone();
                    let tx = self.local_job_tx.clone();
                    tokio::spawn(async move {
                        let source = rumi_core::protocol::unquoted(&mention.text);
                        let route = match crate::executor::session_reply_target(
                            &data,
                            Some(&mention.runner),
                            &source,
                        ) {
                            Ok(Some((_, target))) if target == session_id => {
                                let args = [
                                    ("session_id".into(), serde_json::Value::String(session_id)),
                                    ("text".into(), serde_json::Value::String(text)),
                                ]
                                .into_iter()
                                .collect();
                                execute_session_action(&data, &mention.runner, "send", &args).await
                            }
                            Ok(_) => Err("会话发送授权已变更；未发送".into()),
                            Err(error) => Err(error),
                        };
                        let _ = tx.send(LocalJobEvent::RoomMention {
                            decision_id,
                            mention,
                            route,
                        });
                    });
                    return;
                }
                Err("会话发送仅接受工作区主人发出的原始消息；未发送".into())
            }
            route => route,
        };
        self.pending_room_mentions.remove(&mention.id);
        let RoomMention {
            id,
            asker,
            runner,
            text,
            images,
        } = mention;
        let (display, reflection, action_receipt) = match route {
            Ok(draft @ RoomMentionRoute::PreparedWrite { .. }) => {
                if let Err(error) = self.publish_write_draft(
                    id.clone(),
                    asker.clone(),
                    runner.clone(),
                    draft,
                    false,
                ) {
                    self.room_mention_failed(&asker, &runner, id, error);
                }
                return;
            }
            Ok(RoomMentionRoute::Write { .. }) => {
                self.room_mention_failed(&asker, &runner, id, "会话写操作未准备；未执行".into());
                return;
            }
            Ok(RoomMentionRoute::Send { .. }) => {
                self.room_mention_failed(&asker, &runner, id, "会话发送未执行".into());
                return;
            }
            Ok(RoomMentionRoute::ActionResult { action, body }) => (
                room_result::for_query(&self.data, &format!("会话直达 `{action}` 回执："), &body),
                None,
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
                (display, None, false)
            }
            Ok(RoomMentionRoute::Reply { text: answer }) => {
                let answer =
                    crate::ledger::task::chat_task_report_without_events(&answer).unwrap_or(answer);
                let display = room_result::for_chat(&self.data, &answer)
                    .map(|display| display.unwrap_or_else(|| answer.clone()));
                (display, Some(answer), false)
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
            "会话直达已有回执但保存失败；先核对原会话，勿重发"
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
            self.room_mention_failed(&asker, &runner, id, save_error.into());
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
