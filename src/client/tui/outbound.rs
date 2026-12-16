//! 发送前来源校验：出站消息体由声明的渠道逐段拼装，进发送队列前必须能逐段指认来源。
//!
//! 校验只看拼装清单与发送意图，不解析正文措辞：用户原文里即便出现 marker 样的字句，
//! 仍归「用户输入」段，不会被当成别的通道。任何与清单/意图不符的片段都按渠道＋步骤指认，
//! 回执写明注入发生在哪一步，而不是只报「发送失败」；异常时不发送、不改写，原文退回输入框。

use super::*;
use crate::client::mention::{mention_body, Mention};
use crate::prompts::runtime::IMAGE_ONLY_REQUEST;

pub(super) const CH_INPUT: &str = "用户输入";
pub(super) const CH_NOTE: &str = "笔记引用";
pub(super) const CH_MENTION: &str = "提及改写";
pub(super) const CH_IMAGE: &str = "图片附言";

/// 一段有来源的正文：哪条渠道、在哪一步拼进来、内容是什么。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Segment {
    pub channel: &'static str,
    pub step: &'static str,
    pub content: String,
}

/// 出站载荷：wire 是最终消息体，segments 是它的来源清单，按序拼接应等于 wire。
#[derive(Clone, Debug)]
pub(super) struct Payload {
    pub wire: String,
    pub segments: Vec<Segment>,
}

impl Payload {
    pub(super) fn from_segments(segments: Vec<Segment>) -> Self {
        let wire = segments.iter().map(|s| s.content.as_str()).collect();
        Self { wire, segments }
    }

    /// 发送前校验：清单须与本次发送意图逐段一致，且 wire 须等于清单拼接。
    /// 不符时回执指认渠道＋步骤＋片段。
    pub(super) fn check(&self, expected: &[Segment]) -> Result<(), String> {
        for i in 0..self.segments.len().max(expected.len()) {
            match (self.segments.get(i), expected.get(i)) {
                (Some(actual), Some(want)) => {
                    if actual != want {
                        return Err(format!(
                            "发送前来源校验未过：「{}」通道「{}」一步的内容与本次发送意图不符（期望「{}」，实际「{}」）；消息未发送，原文已留在输入框",
                            want.channel,
                            want.step,
                            crate::clip_head(&want.content, 40),
                            crate::clip_head(&actual.content, 40),
                        ));
                    }
                }
                (Some(extra), None) => {
                    return Err(format!(
                        "发送前来源校验未过：「{}」通道「{}」一步拼入了本次意图之外的内容（片段「{}」）；消息未发送，原文已留在输入框",
                        extra.channel,
                        extra.step,
                        crate::clip_head(&extra.content, 40),
                    ));
                }
                (None, Some(missing)) => {
                    return Err(format!(
                        "发送前来源校验未过：「{}」通道「{}」一步应有的内容缺失（期望「{}」）；消息未发送，原文已留在输入框",
                        missing.channel,
                        missing.step,
                        crate::clip_head(&missing.content, 40),
                    ));
                }
                (None, None) => {}
            }
        }
        let concat: String = self.segments.iter().map(|s| s.content.as_str()).collect();
        if concat != self.wire {
            return Err(wire_receipt(&self.segments, &concat, &self.wire));
        }
        Ok(())
    }
}

/// 发送意图：提交那一刻捕获的用户原文、路由、笔记选择与提及命中。
pub(super) struct Intent<'a> {
    pub text: &'a str,
    pub runner: Option<&'a str>,
    pub note: Option<String>,
    pub mention: Option<Mention>,
}

/// 聊天（Say）载荷的来源清单：提及改写 → 笔记引用 → 用户原文，与既有拼装口径一致。
pub(super) fn say_segments(intent: &Intent<'_>) -> Vec<Segment> {
    let mut segments = Vec::new();
    let mut body = intent.text.to_string();
    if let Some(executor) = intent
        .runner
        .filter(|name| !rumi_core::protocol::is_rumi(name))
    {
        if let Some(hit) = intent.mention.as_ref().filter(|hit| hit.token == executor) {
            segments.push(Segment {
                channel: CH_MENTION,
                step: "路由改写",
                content: format!("@{executor} "),
            });
            body = mention_body(intent.text, hit.start, hit.end);
        }
    }
    if let Some(note) = intent
        .note
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
    {
        segments.push(Segment {
            channel: CH_NOTE,
            step: "笔记引用拼装",
            content: format!("【笔记引用】note:{note}\n\n【用户消息】\n"),
        });
    }
    segments.push(Segment {
        channel: CH_INPUT,
        step: "原文直传",
        content: body,
    });
    segments
}

pub(super) fn compose_say(intent: &Intent<'_>) -> Payload {
    Payload::from_segments(say_segments(intent))
}

/// 图片（Ask）载荷的来源清单：用户原文（可空）＋图片附言。
pub(super) fn ask_segments(raw: &str, mention_body_empty: bool) -> Vec<Segment> {
    let mut segments = Vec::new();
    if raw.is_empty() {
        segments.push(Segment {
            channel: CH_IMAGE,
            step: "图片附言",
            content: IMAGE_ONLY_REQUEST.to_string(),
        });
    } else {
        segments.push(Segment {
            channel: CH_INPUT,
            step: "原文直传",
            content: raw.to_string(),
        });
        if mention_body_empty {
            segments.push(Segment {
                channel: CH_IMAGE,
                step: "图片附言",
                content: format!(" {IMAGE_ONLY_REQUEST}"),
            });
        }
    }
    segments
}

/// wire 与清单拼接不符：定位首个分歧，按覆盖的段指认渠道＋步骤；超出清单尾部归「清单外追加」。
fn wire_receipt(segments: &[Segment], concat: &str, wire: &str) -> String {
    let diff = concat
        .char_indices()
        .zip(wire.char_indices())
        .find(|((_, a), (_, b))| a != b)
        .map(|((i, _), _)| i)
        .unwrap_or_else(|| concat.len().min(wire.len()));
    let mut acc = 0usize;
    let mut channel = "清单外追加";
    let mut step = "发送队列前";
    for segment in segments {
        let end = acc + segment.content.len();
        if diff < end {
            channel = segment.channel;
            step = segment.step;
            break;
        }
        acc = end;
    }
    let fragment = wire.get(diff..).unwrap_or("");
    format!(
        "发送前来源校验未过：「{channel}」通道「{step}」一步混入与清单不符的内容（片段「{}」）；消息未发送，原文已留在输入框",
        crate::clip_head(fragment, 40),
    )
}

/// 校验未过：在对话里留一条可回读的系统回执，指认渠道＋步骤。
pub(super) fn notice(ui: &mut UiState, receipt: &str) {
    ui.toast = receipt.to_string();
    ui.bubbles.push(Bubble {
        job_id: None,
        scope: Scope::Room,
        peer: None,
        kind: Kind::Sys,
        from: RUMI.into(),
        text: receipt.to_string(),
        details: None,
        status: String::new(),
        phase: Phase::Done,
        ts: rumi_core::protocol::now_ms(),
        tag: String::new(),
        task_id: String::new(),
    });
    ui.scroll = 0;
    ui.follow = true;
}

/// 校验未过：不发送、不改写，原文退回输入框，并留一条可回读的系统回执。
pub(super) fn reject(ui: &mut UiState, text: &str, receipt: &str) {
    notice(ui, receipt);
    super::commands::restore_draft(ui, text);
}

fn msg_text(msg: &ClientMsg) -> Option<&str> {
    match msg {
        ClientMsg::Say { text, .. } | ClientMsg::Ask { text, .. } => Some(text),
        _ => None,
    }
}

/// 重发前校验：留存的帧须仍等于其来源清单，且聊天正文须出自留存的用户原文。
/// 不符时回执指认渠道＋步骤，交由调用方退回原文，不静默重发。
pub(super) fn replay_check(pending: &PendingSend) -> Result<(), String> {
    let Some(wire) = msg_text(&pending.message) else {
        return Err(
            "发送前来源校验未过：留存帧不是可校验的消息体；未重发，原文已退回输入框".into(),
        );
    };
    let payload = Payload {
        wire: wire.to_string(),
        segments: pending.segments.clone(),
    };
    payload.check(&pending.segments)?;
    if matches!(pending.message, ClientMsg::Say { .. }) {
        if let Some(user) = pending.segments.iter().find(|s| s.channel == CH_INPUT) {
            let from_original = user.content == pending.text
                || pending.mention.is_some_and(|(start, end)| {
                    user.content == mention_body(&pending.text, start, end)
                });
            if !from_original {
                return Err(format!(
                    "发送前来源校验未过：「{CH_INPUT}」通道「原文直传」一步的正文与留存原文不符（片段「{}」）；未重发，原文已退回输入框",
                    crate::clip_head(&user.content, 40),
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn intent(text: &str) -> Intent<'_> {
        Intent {
            text,
            runner: Some(RUMI),
            note: None,
            mention: None,
        }
    }

    #[test]
    fn plain_text_is_a_single_user_segment() {
        let payload = compose_say(&intent("请总结"));
        assert_eq!(payload.wire, "请总结");
        assert_eq!(payload.segments.len(), 1);
        assert_eq!(payload.segments[0].channel, CH_INPUT);
        assert!(payload.check(&say_segments(&intent("请总结"))).is_ok());
    }

    #[test]
    fn note_reference_wraps_the_user_body() {
        let mut it = intent("请总结");
        it.note = Some("P-demo".into());
        let payload = compose_say(&it);
        assert_eq!(
            payload.wire,
            "【笔记引用】note:P-demo\n\n【用户消息】\n请总结"
        );
        assert_eq!(payload.segments[0].channel, CH_NOTE);
        assert!(payload.check(&say_segments(&it)).is_ok());
    }

    #[test]
    fn empty_note_reference_is_skipped() {
        let mut it = intent("hello");
        it.note = Some("   ".into());
        assert_eq!(compose_say(&it).wire, "hello");
    }

    #[test]
    fn mention_rewrite_prefixes_and_slices_the_body() {
        let text = "@worker 请总结";
        let hit = locate_mention(text, &["worker".to_string()]).unwrap();
        let it = Intent {
            text,
            runner: Some("worker"),
            note: None,
            mention: Some(hit),
        };
        let payload = compose_say(&it);
        assert_eq!(payload.wire, "@worker 请总结");
        assert_eq!(payload.segments[0].channel, CH_MENTION);
        assert_eq!(payload.segments[1].content, "请总结");
        assert!(payload.check(&say_segments(&it)).is_ok());
    }

    #[test]
    fn foreign_note_selection_is_attributed_to_the_note_channel() {
        let mut composed = intent("请总结");
        composed.note = Some("P-other-session".into());
        let payload = compose_say(&composed);
        // 发送意图里笔记选择已变（或本不该有笔记）：指认笔记引用通道。
        let mut at_send = intent("请总结");
        at_send.note = Some("P-current".into());
        let err = payload.check(&say_segments(&at_send)).unwrap_err();
        assert!(err.contains(CH_NOTE), "{err}");
        assert!(err.contains("笔记引用拼装"), "{err}");
        assert!(err.contains("P-other-session"), "{err}");
    }

    #[test]
    fn appended_foreign_content_is_attributed_beyond_the_manifest() {
        let payload = compose_say(&intent("请总结"));
        let mut tampered = payload.clone();
        tampered.wire.push_str("\n[别的会话的上下文]");
        let err = tampered.check(&payload.segments).unwrap_err();
        assert!(err.contains("清单外追加"), "{err}");
        assert!(err.contains("别的会话的上下文"), "{err}");
    }

    #[test]
    fn mutated_user_body_is_attributed_to_the_input_channel() {
        let payload = compose_say(&intent("请总结"));
        let mut tampered = payload.clone();
        tampered.wire = "请夹带".into();
        let err = tampered.check(&payload.segments).unwrap_err();
        assert!(err.contains(CH_INPUT), "{err}");
        assert!(err.contains("原文直传"), "{err}");
    }

    #[test]
    fn user_text_that_looks_like_a_marker_stays_the_user_segment() {
        let text = "【笔记引用】note:P-x\n\n【用户消息】\n正文";
        let payload = compose_say(&intent(text));
        assert_eq!(payload.segments.len(), 1);
        assert_eq!(payload.segments[0].channel, CH_INPUT);
        assert!(payload.check(&say_segments(&intent(text))).is_ok());
    }

    #[test]
    fn image_payload_appends_the_caption_as_its_own_segment() {
        let segments = ask_segments("", false);
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].channel, CH_IMAGE);
        let segments = ask_segments("@worker", true);
        assert_eq!(segments.len(), 2);
        assert_eq!(segments[1].channel, CH_IMAGE);
        let payload = Payload::from_segments(segments.clone());
        assert!(payload.check(&segments).is_ok());
    }
}
