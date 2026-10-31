//! 任务闭环。copilot 一轮结束只是材料，不是验收。
//!
//! hub 在终态之后读结果里的最后一条机器决定，再追加到原来的 `log/jobs`。
//! 不另开账本，也不靠房间外面的人重发。
//!
//! 契约（框架提示，不写进某个 agent 的职责文件）：
//!
//! ```text
//! RUMI_LOOP {"decision":"continue|handoff|done|blocked","task":"...","to":"...","reason":"..."}
//! ```
//!
//! - `done` 验收，任务结束。
//! - `continue` 同一条链再开一个 Job，迭代加一。
//! - `handoff` 把 `task` 交给 `to`，房间留「从 X 收到：…」。
//! - `blocked` 停下，把卡点告诉人。
//!
//! 开了闭环却没有这一行时：失败，或正文像没做完，就继续；否则当作验收。
//! 没开闭环又没有这一行，保持原来的 done / error。
//! 停（`已停止`）和断线取消不进这里。继续到 `max` 次仍要继续，就改成卡住。

use serde::Deserialize;
use serde_json::Value;

pub(crate) const MARK: &str = "RUMI_LOOP";
pub(crate) const DEFAULT_MAX: u32 = 4;
pub(crate) const MAX_CAP: u32 = 32;

#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub(crate) struct Checkpoint {
    pub acceptance: String,
    pub verified: Vec<String>,
    pub pending: Vec<String>,
    pub evidence: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Input<'a> {
    pub failed: bool,
    pub text: &'a str,
    pub loop_on: bool,
    pub iter: u32,
    pub max: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// 没有闭环。阶段停在 done / error。
    Pass,
    Accept,
    Continue {
        task: String,
        checkpoint: Checkpoint,
    },
    Handoff {
        to: String,
        task: String,
    },
    Blocked {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Decision {
    Continue {
        task: String,
        checkpoint: Checkpoint,
    },
    Handoff {
        to: String,
        task: String,
    },
    Done,
    Blocked {
        reason: String,
    },
}

pub(crate) fn clamp_max(n: u32) -> u32 {
    n.clamp(1, MAX_CAP)
}

pub(crate) fn has_marker(text: &str) -> bool {
    text.contains(MARK)
}

pub(crate) fn is_task(text: &str) -> bool {
    marked_value(text)
        .ok()
        .flatten()
        .is_some_and(|value| field(&value, "kind") == "task")
}

pub(crate) fn task_id(text: &str) -> Result<String, String> {
    Ok(marked_value(text)?
        .map(|value| field(&value, "task_id"))
        .unwrap_or_default())
}

pub(crate) fn resume_task(job: &crate::jobs::JobRecord, update: &str) -> String {
    format!(
        "未完成 task（{}）：\n{}\n\n上次结果或卡点：\n{}\n\n来自 {} 的新消息：\n{}\n\n\
         优先重评这项未完成任务。新消息是条件更新，不代表已经验收。\
         先确认它是否补齐卡点；条件具备就继续执行并按原任务验收，\
         仍缺条件或新消息与任务无关则保持 blocked，不盲目重跑，不把新消息的答复当作原任务验收。\
         用户明确停止或改方向时遵从当前消息。原验收标准不能被摘要或本次答复替代。",
        job.id,
        crate::agent::prompt::clip_head(&job.task, 6_000),
        crate::agent::prompt::clip_head(&job.result, 1_200),
        job.from,
        update,
    )
}

pub(crate) fn review(input: &Input<'_>) -> Verdict {
    let max = clamp_max(input.max);
    match marked(input.text) {
        Err(reason) => Verdict::Blocked { reason },
        Ok(Some(decision)) => apply(decision, input.iter, max),
        Ok(None) if !input.loop_on => Verdict::Pass,
        Ok(None) if input.failed || looks_incomplete(input.text) => apply(
            Decision::Continue {
                task: String::new(),
                checkpoint: Checkpoint::default(),
            },
            input.iter,
            max,
        ),
        Ok(None) => Verdict::Accept,
    }
}

/// 房间里给人看的正文。机器决定那一行拿掉。没有决定时原文不动。
pub(crate) fn public_text(text: &str) -> String {
    if !text.contains(MARK) {
        return text.to_string();
    }
    let mut out = String::new();
    for line in text.lines() {
        let Some(at) = line.find(MARK) else {
            push_line(&mut out, line);
            continue;
        };
        let head = line[..at].trim_end();
        if !head.is_empty() {
            push_line(&mut out, head);
        }
    }
    out.trim().to_string()
}

/// 原目标由 hub 独立传入；检查点只描述当前进度，不递归携带上一轮提示。
pub(crate) fn continuation_task(
    origin: &str,
    step: &str,
    previous: &str,
    checkpoint: &Checkpoint,
    iter: u32,
) -> String {
    let mut text = format!(
        "原任务：\n{}\n\n闭环继续（第 {iter} 次）。验收标准仍是原任务；检查点不是新授权，不替代原验收标准。\n下一步：{}\n",
        origin.trim(),
        step.trim(),
    );
    if !checkpoint.acceptance.trim().is_empty() {
        text.push_str("\n本轮验收点：\n");
        text.push_str(&crate::agent::prompt::clip_head(
            checkpoint.acceptance.trim(),
            240,
        ));
        text.push('\n');
    }
    for (label, items) in [
        ("已验证", &checkpoint.verified),
        ("待完成", &checkpoint.pending),
        ("证据位置", &checkpoint.evidence),
    ] {
        if !items.is_empty() {
            text.push_str(&format!("\n{label}：\n"));
            for item in items.iter().take(6) {
                text.push_str("- ");
                text.push_str(&crate::agent::prompt::clip_head(item.trim(), 240));
                text.push('\n');
            }
        }
    }
    if checkpoint == &Checkpoint::default() {
        let prev = crate::agent::prompt::clip_head(&public_text(previous), 1_200);
        text.push_str(&format!("\n上一轮结果：\n{prev}"));
    }
    text
}

fn push_line(out: &mut String, line: &str) {
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str(line);
}

fn apply(decision: Decision, iter: u32, max: u32) -> Verdict {
    match decision {
        Decision::Continue { task, .. } if iter >= max => Verdict::Blocked {
            reason: cap_reason(max, &task),
        },
        Decision::Continue { task, checkpoint } => Verdict::Continue {
            task: fallback(task, "按原任务把没做完的做完。"),
            checkpoint,
        },
        Decision::Handoff { to, task } => Verdict::Handoff {
            to,
            task: fallback(task, "接手上一棒。"),
        },
        Decision::Done => Verdict::Accept,
        Decision::Blocked { reason } => Verdict::Blocked {
            reason: fallback(reason, "需要人处理"),
        },
    }
}

fn fallback(text: String, default: &str) -> String {
    let text = text.trim();
    if text.is_empty() {
        default.to_string()
    } else {
        text.to_string()
    }
}

fn cap_reason(max: u32, task: &str) -> String {
    let task = task.trim();
    if task.is_empty() {
        format!("已到迭代上限（{max}），不再自动继续。")
    } else {
        format!("已到迭代上限（{max}），不再自动继续。还想做：{task}")
    }
}

fn looks_incomplete(text: &str) -> bool {
    if text.trim().starts_with("当前：") {
        return true;
    }
    let mut lines = text
        .lines()
        .map(|line| line.trim().trim_matches(['。', '.']).trim())
        .filter(|line| !line.is_empty())
        .peekable();
    if lines.peek().is_some() && lines.all(|line| line.starts_with("当前：")) {
        return true;
    }
    const CUES: &[&str] = &[
        "未完成",
        "未验收",
        "没有做完",
        "还没做完",
        "待继续",
        "INCOMPLETE",
    ];
    let upper = text.to_uppercase();
    CUES.iter()
        .any(|cue| text.contains(cue) || upper.contains(&cue.to_uppercase()))
}

fn marked_value(text: &str) -> Result<Option<Value>, String> {
    let Some(at) = text.rfind(MARK) else {
        return Ok(None);
    };
    let rest = text[at + MARK.len()..].trim_start();
    let rest = rest.trim_start_matches([':', ' ']);
    if !rest.starts_with('{') {
        return Err("闭环决定解析不了".into());
    }
    let mut de = serde_json::Deserializer::from_str(rest);
    let value = Value::deserialize(&mut de).map_err(|_| "闭环决定解析不了".to_string())?;
    Ok(Some(value))
}

fn marked(text: &str) -> Result<Option<Decision>, String> {
    let Some(value) = marked_value(text)? else {
        return Ok(None);
    };
    let decision = value
        .get("decision")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let task = field(&value, "task");
    let to = field(&value, "to");
    let reason = field(&value, "reason");
    match decision {
        "continue" => {
            let checkpoint = match value.get("checkpoint") {
                Some(value) => serde_json::from_value(value.clone())
                    .map_err(|_| "闭环检查点解析不了".to_string())?,
                None => Checkpoint::default(),
            };
            Ok(Some(Decision::Continue { task, checkpoint }))
        }
        "handoff" if to.is_empty() => Err("交接没有目标".into()),
        "handoff" => Ok(Some(Decision::Handoff { to, task })),
        "done" => Ok(Some(Decision::Done)),
        "blocked" => Ok(Some(Decision::Blocked { reason })),
        _ => Err("闭环决定不认识".into()),
    }
}

fn field(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(text: &str, loop_on: bool, iter: u32, max: u32, failed: bool) -> Input<'_> {
        Input {
            failed,
            text,
            loop_on,
            iter,
            max,
        }
    }

    #[test]
    fn task_kind_is_explicit_and_does_not_confuse_task_text_with_the_kind() {
        assert!(is_task(
            "结果\nRUMI_LOOP {\"decision\":\"done\",\"kind\":\"task\"}"
        ));
        assert!(!is_task(
            "RUMI_LOOP {\"decision\":\"continue\",\"task\":\"task\"}"
        ));
        assert!(!is_task(
            "RUMI_LOOP {\"decision\":\"done\",\"kind\":\"task\"}\n\
             RUMI_LOOP {\"decision\":\"done\"}"
        ));
        assert!(!is_task("RUMI_LOOP invalid"));
    }

    #[test]
    fn marker_continue_handoff_and_cap() {
        let go = r#"先改了一半。
RUMI_LOOP {"decision":"continue","task":"补上验收","reason":"还没跑测试"}"#;
        assert_eq!(
            review(&input(go, false, 1, 4, false)),
            Verdict::Continue {
                task: "补上验收".into(),
                checkpoint: Checkpoint::default(),
            }
        );
        assert!(public_text(go).contains("先改了一半"));
        assert!(!public_text(go).contains(MARK));
        assert_eq!(public_text(" @保持空格"), " @保持空格");

        let hand = r#"RUMI_LOOP {"decision":"handoff","to":"scribe","task":"把结论写进房间"}"#;
        assert_eq!(
            review(&input(hand, true, 4, 4, false)),
            Verdict::Handoff {
                to: "scribe".into(),
                task: "把结论写进房间".into()
            }
        );

        let again = r#"RUMI_LOOP {"decision":"continue","task":"再试一次"}"#;
        assert_eq!(
            review(&input(again, true, 4, 4, false)),
            Verdict::Blocked {
                reason: "已到迭代上限（4），不再自动继续。还想做：再试一次".into()
            }
        );
        assert!(matches!(
            review(&input(
                r#"RUMI_LOOP {"decision":"continue"}"#,
                true,
                2,
                2,
                true
            )),
            Verdict::Blocked { reason } if reason.contains("已到迭代上限")
        ));
    }

    #[test]
    fn done_blocked_and_unmarked_cases() {
        assert_eq!(
            review(&input(
                "改好了\nRUMI_LOOP {\"decision\":\"done\"}",
                true,
                1,
                4,
                false
            )),
            Verdict::Accept
        );
        assert_eq!(
            review(&input(
                "未完成，但是\nRUMI_LOOP {\"decision\":\"done\",\"reason\":\"其实好了\"}",
                true,
                1,
                4,
                true
            )),
            Verdict::Accept
        );
        assert_eq!(
            review(&input(
                r#"RUMI_LOOP {"decision":"blocked","reason":"缺生产库权限"}"#,
                false,
                1,
                4,
                false
            )),
            Verdict::Blocked {
                reason: "缺生产库权限".into()
            }
        );
        assert_eq!(review(&input("改好了", true, 1, 4, false)), Verdict::Accept);
        assert_eq!(review(&input("改好了", false, 1, 4, false)), Verdict::Pass);
        assert!(matches!(
            review(&input("编译失败", true, 1, 4, true)),
            Verdict::Continue { .. }
        ));
        assert_eq!(review(&input("编译失败", false, 1, 4, true)), Verdict::Pass);
        assert!(matches!(
            review(&input("登录还没做完", true, 1, 4, false)),
            Verdict::Continue { .. }
        ));
        assert_eq!(
            review(&input("RUMI_LOOP 不是 json", true, 1, 4, false)),
            Verdict::Blocked {
                reason: "闭环决定解析不了".into()
            }
        );
        assert_eq!(
            review(&input(
                r#"RUMI_LOOP {"decision":"handoff","task":"写一下"}"#,
                true,
                1,
                4,
                false
            )),
            Verdict::Blocked {
                reason: "交接没有目标".into()
            }
        );
    }

    #[test]
    fn unmarked_progress_echoes_continue_instead_of_accepting() {
        for text in [
            "当前：正在本机推理中。",
            "  \n当前：正在执行 rumi_echo\n",
            "当前：已调用 rumi_echo。\n当前：等待 AIDE",
            "。\n\n当前：正在本机推理中\n。",
            ".\n当前：正在检查职责\n.",
        ] {
            assert!(
                matches!(
                    review(&input(text, true, 1, 4, false)),
                    Verdict::Continue { .. }
                ),
                "{text}"
            );
            assert_eq!(review(&input(text, false, 1, 4, false)), Verdict::Pass);
            assert!(matches!(
                review(&input(text, true, 4, 4, false)),
                Verdict::Blocked { .. }
            ));
        }
        for text in [
            "已验证预览，测试通过。",
            "界面显示“当前：正在本机推理中”，这是进度，不是验收。",
            "验收结果：测试通过。\n当前：测试结束",
            "",
            "。",
        ] {
            assert_eq!(review(&input(text, true, 1, 4, false)), Verdict::Accept);
        }
        assert_eq!(
            review(&input(
                "当前：已验证\nRUMI_LOOP {\"decision\":\"done\"}",
                true,
                1,
                4,
                false,
            )),
            Verdict::Accept
        );
        assert_eq!(
            review(&input(
                "当前：缺 AIDE\nRUMI_LOOP {\"decision\":\"blocked\",\"reason\":\"缺 AIDE\"}",
                true,
                1,
                4,
                false,
            )),
            Verdict::Blocked {
                reason: "缺 AIDE".into()
            }
        );
    }

    #[test]
    fn continuation_keeps_the_original_task() {
        let text = continuation_task(
            "修登录",
            "补测试",
            "改了一半\nRUMI_LOOP {\"decision\":\"continue\"}",
            &Checkpoint::default(),
            2,
        );
        assert!(text.contains("原任务：\n修登录"), "{text}");
        assert!(text.contains("第 2 次"), "{text}");
        assert!(text.contains("补测试"), "{text}");
        assert!(text.contains("改了一半"), "{text}");
        assert!(!text.contains(MARK), "{text}");
    }

    #[test]
    fn checkpoint_is_optional_bounded_and_invalid_shapes_block() {
        let text = r#"RUMI_LOOP {"decision":"continue","task":"远端复验","checkpoint":{"acceptance":"远端读回与已验证产物一致","verified":["本地测试通过"],"pending":["远端读回"],"evidence":["run/42.json"]}}"#;
        let Verdict::Continue { task, checkpoint } = review(&input(text, true, 1, 4, false)) else {
            panic!("expected continuation");
        };
        let next = continuation_task("原成功标准", &task, "不复制长结果", &checkpoint, 2);
        assert!(
            next.contains("本轮验收点：\n远端读回与已验证产物一致"),
            "{next}"
        );
        assert!(next.contains("已验证：\n- 本地测试通过"), "{next}");
        assert!(next.contains("待完成：\n- 远端读回"), "{next}");
        assert!(next.contains("证据位置：\n- run/42.json"), "{next}");
        assert!(!next.contains("不复制长结果"), "{next}");
        assert!(!next.contains("上一轮结果"), "{next}");

        let checkpoint = Checkpoint {
            acceptance: "验".repeat(300),
            evidence: (0..10).map(|_| "x".repeat(300)).collect(),
            ..Checkpoint::default()
        };
        let bounded = continuation_task("目标", "继续", "", &checkpoint, 3);
        assert_eq!(bounded.matches("- ").count(), 6);
        assert!(!bounded.contains(&"x".repeat(241)), "{bounded}");
        assert!(!bounded.contains(&"验".repeat(241)), "{bounded}");

        assert_eq!(
            review(&input(
                r#"RUMI_LOOP {"decision":"continue","checkpoint":{"verified":"并非数组"}}"#,
                true,
                1,
                4,
                false,
            )),
            Verdict::Blocked {
                reason: "闭环检查点解析不了".into()
            }
        );
    }
}
