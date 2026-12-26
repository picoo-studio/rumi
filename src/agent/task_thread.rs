//! 任务线：每个任务自己的一条上下文。由任务卡、卡上记的来源会话那段上下文、该任务的执行过程、
//! 结果和对它的追问组成；不读其他任务。来源会话按卡上的结构化标识直接回读原文，
//! 不再由工具事件提炼成文字。

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;

use crate::agent::rig_memory::HistoryTurn;
use crate::prompts::task_history as prompt;
use rumi_core::protocol::RUMI;
use serde::Deserialize;
use serde_json::Value;

const KEY_PREFIX: &str = "task-";
/// 单条执行结果写进任务线时的上限，避免一条长输出挤掉整条线。
const RESULT_CLIP: usize = 6_000;
/// 连续工具记录合并成一条时最多保留的条数。
const TOOL_BATCH: usize = 12;
/// 挂着自动复查的长期卡只回放有界窗口：原始卡片 + 最近结论，不再每轮重读全部历史。
const DEFERRED_HISTORY_KEEP_TURNS: usize = 8;
const DEFERRED_HISTORY_TURN_CHARS: usize = 1_600;
const DEFERRED_HISTORY_TOTAL_CHARS: usize = 12_000;
const DEFERRED_ORIGIN_KEEP_TURNS: usize = 4;

/// 任务线的记忆键；压缩检查点也按它单独存，不和聊天共用。
pub(crate) fn key(task_id: &str) -> String {
    format!("{KEY_PREFIX}{task_id}")
}

const BACKGROUND_PREFIX: &str = "bg-";

/// 后台 lane 的会话键：一个 job 一条线。不读房间聊天，也不和别的 job 共用一条线，
/// 上下文由派发文本自带（定时卡片、任务状态、agent 交接说明）。
pub(crate) fn background_key(job_id: &str) -> String {
    let id = job_id.trim();
    format!(
        "{BACKGROUND_PREFIX}{}",
        if id.is_empty() { "anonymous" } else { id }
    )
}

pub(crate) fn task_of_key(key: &str) -> Option<&str> {
    key.strip_prefix(KEY_PREFIX)
        .filter(|id| !id.trim().is_empty())
}

/// 读出任务线。`asker` 是本轮提问人（追问作为它的 user 消息），
/// `current_job` 的输入已经是本轮 prompt，不再重复放进历史。
pub(crate) fn load_turns(
    data: &Path,
    task_id: &str,
    asker: &str,
    current_job: Option<&str>,
) -> Vec<HistoryTurn> {
    let Some(record) = crate::ledger::task::load(data, task_id) else {
        return Vec::new();
    };
    let log = match crate::ledger::task::read_log_text(data, task_id) {
        Ok(log) => log,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            crate::log_err(data, &format!("任务线日志读取失败 {task_id}：{error}"));
            String::new()
        }
    };
    let logs: Vec<_> = log
        .lines()
        .enumerate()
        .filter_map(|(index, line)| match ReplayEvent::parse(line) {
            Ok(event) => Some(event),
            Err(error) => {
                crate::log_err(
                    data,
                    &format!("任务线日志格式错误 {task_id}:{}：{error}", index + 1),
                );
                None
            }
        })
        .collect();
    let mut turns = crate::agent::rig_memory::origin_session_turns(
        data,
        &record.source.session,
        &record.source.anchor_job,
        record.created_ms,
    );
    let task_turns = build(
        &record,
        &logs,
        |ids| crate::ledger::job_results(data, ids),
        asker,
        current_job,
    );
    if record.deferred.is_some() {
        if turns.len() > DEFERRED_ORIGIN_KEEP_TURNS {
            turns.drain(..turns.len() - DEFERRED_ORIGIN_KEEP_TURNS);
        }
        turns.extend(compact_deferred_turns(task_turns));
    } else {
        turns.extend(task_turns);
    }
    turns
}

/// 自动复查线程的有界上下文：保留原始任务卡与最近几轮，单条与总字符数都有上限。
/// 旧结论仍在任务账本和日志里，需要时可按卡号查；每轮不再重放几十轮的原始正文。
fn compact_deferred_turns(turns: Vec<HistoryTurn>) -> Vec<HistoryTurn> {
    if turns.len() <= 2 {
        return turns;
    }
    let mut iter = turns.into_iter();
    let Some(mut first) = iter.next() else {
        return Vec::new();
    };
    first.text = crate::clip_head(&first.text, DEFERRED_HISTORY_TOTAL_CHARS / 2);
    let mut total = first.text.chars().count();
    let mut tail: VecDeque<HistoryTurn> = VecDeque::new();
    let mut omitted = 0usize;
    for mut turn in iter.collect::<Vec<_>>().into_iter().rev() {
        if tail.len() >= DEFERRED_HISTORY_KEEP_TURNS {
            omitted += 1;
            continue;
        }
        turn.text = crate::clip_head(&turn.text, DEFERRED_HISTORY_TURN_CHARS);
        let cost = turn.text.chars().count();
        if !tail.is_empty() && total + cost > DEFERRED_HISTORY_TOTAL_CHARS {
            omitted += 1;
            continue;
        }
        total += cost;
        tail.push_front(turn);
    }
    let mut out = vec![first];
    if omitted > 0 {
        out.push(HistoryTurn {
            id: "deferred#omitted".into(),
            from: RUMI.into(),
            text: format!(
                "（自动复查只回放最近 {} 轮；更早的 {omitted} 轮已省略，完整记录仍在本任务账本里，需要时按任务卡日期查。）",
                tail.len()
            ),
            ..Default::default()
        });
    }
    out.extend(tail);
    out
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplayEvent<'a> {
    #[serde(default, borrow)]
    event: Cow<'a, str>,
    #[serde(default, borrow)]
    job_id: Cow<'a, str>,
    #[serde(default, borrow)]
    note: Cow<'a, str>,
    ts: Option<u64>,
    #[serde(rename = "step")]
    _step: Option<u32>,
}

impl<'a> ReplayEvent<'a> {
    fn parse(line: &'a str) -> serde_json::Result<Self> {
        if line.trim_start().starts_with('{') {
            if let Ok(event) = serde_json::from_str(line) {
                return Ok(event);
            }
        }
        // Older logs can contain extra fields or values that the old projection ignored.
        let mut value: Value = serde_json::from_str(line)?;
        let mut field = |key| match value.get_mut(key).map(Value::take) {
            Some(Value::String(text)) => Cow::Owned(text),
            _ => Cow::Borrowed(""),
        };
        Ok(Self {
            event: field("event"),
            job_id: field("job_id"),
            note: field("note"),
            ts: value["ts"].as_u64(),
            _step: None,
        })
    }
}

fn terminal_event(event: &str) -> bool {
    matches!(
        event,
        "phase:done" | "phase:blocked" | "phase:error" | "phase:paused"
    )
}

fn build(
    record: &crate::ledger::task::TaskRecord,
    logs: &[ReplayEvent<'_>],
    load_results: impl FnOnce(&HashSet<&str>) -> HashMap<String, String>,
    asker: &str,
    current_job: Option<&str>,
) -> Vec<HistoryTurn> {
    let user = if asker.is_empty() {
        record.source.from.as_str()
    } else {
        asker
    };
    let mut out = Thread {
        task_id: &record.id,
        turns: Vec::new(),
        tools: VecDeque::new(),
        skipped_tools: 0,
        last_ts: record.created_ms,
    };
    out.push(user, record.created_ms, prompt::card(record));

    let mut covered = HashSet::new();
    let mut requeued = HashMap::new();
    let mut terminal = HashSet::new();
    for (index, line) in logs.iter().enumerate() {
        let job = line.job_id.as_ref();
        match line.event.as_ref() {
            "continue_result" => {
                covered.insert(job);
            }
            "followup_requeued" if !job.is_empty() => {
                requeued.insert(job, index);
            }
            event if terminal_event(event) && !job.is_empty() && current_job != Some(job) => {
                terminal.insert(job);
            }
            _ => {}
        }
    }
    terminal.retain(|job| !covered.contains(job));
    let mut results = HashMap::new();
    if !terminal.is_empty() {
        let ids = record
            .jobs
            .iter()
            .map(String::as_str)
            .chain(std::iter::once(record.id.as_str()))
            .filter(|id| terminal.contains(id))
            .collect::<HashSet<_>>();
        if !ids.is_empty() {
            results = load_results(&ids);
        }
    }

    for (index, line) in logs.iter().enumerate() {
        let event = line.event.as_ref();
        let note = line.note.trim();
        let job = line.job_id.as_ref();
        let ts = line.ts.unwrap_or(out.last_ts);
        match event {
            "tool_event" if !note.is_empty() => {
                out.record_tool(ts, note);
            }
            "progress" if !note.is_empty() => out.push(RUMI, ts, note.to_string()),
            "continue_input" if !note.is_empty() => {
                if current_job == Some(job) {
                    continue;
                }
                out.push(user, ts, note.to_string());
            }
            "followup_input" if !note.is_empty() => {
                let later_requeued = requeued.get(job).is_some_and(|&at| at > index);
                if !later_requeued {
                    out.push(user, ts, prompt::followup(note));
                }
            }
            "confirmation:answer" if !note.is_empty() => {
                out.push(user, ts, prompt::confirmation_answer(note));
            }
            "continue_result" if !note.is_empty() => {
                out.push(RUMI, ts, note.to_string());
            }
            event if terminal_event(event) => {
                let Some(result) = results.remove(job) else {
                    continue;
                };
                let result = result.trim();
                if result.is_empty() {
                    continue;
                }
                let body = crate::clip_head(result, RESULT_CLIP);
                let body = if event == "phase:done" {
                    body
                } else {
                    prompt::incomplete(&event["phase:".len()..], &body)
                };
                out.push(RUMI, ts, body);
            }
            _ => {}
        }
    }
    out.flush_tools();
    let result = record.result.trim();
    if !result.is_empty()
        && !out
            .turns
            .iter()
            .rev()
            .find(|turn| turn.from == RUMI)
            .is_some_and(|turn| turn.text.contains(result))
    {
        out.push(
            RUMI,
            out.last_ts,
            prompt::conclusion(&crate::clip_head(result, RESULT_CLIP)),
        );
    }
    out.turns
}

struct Thread<'a> {
    task_id: &'a str,
    turns: Vec<HistoryTurn>,
    tools: VecDeque<&'a str>,
    skipped_tools: usize,
    last_ts: u64,
}

impl<'a> Thread<'a> {
    fn record_tool(&mut self, ts: u64, note: &'a str) {
        if self.tools.len() == TOOL_BATCH {
            self.tools.pop_front();
            self.skipped_tools += 1;
        }
        self.tools.push_back(note);
        self.last_ts = ts;
    }

    fn push(&mut self, from: &str, ts: u64, text: String) {
        self.flush_tools();
        self.raw_push(from, ts, text);
    }

    fn raw_push(&mut self, from: &str, ts: u64, text: String) {
        let id = format!("{}#{}", self.task_id, self.turns.len());
        self.last_ts = ts.max(self.last_ts);
        self.turns.push(HistoryTurn {
            id,
            ts,
            from: from.to_string(),
            text,
            ..Default::default()
        });
    }

    fn flush_tools(&mut self) {
        if self.tools.is_empty() {
            return;
        }
        let body = prompt::tool_batch(
            std::mem::take(&mut self.skipped_tools),
            self.tools.drain(..),
        );
        self.raw_push(RUMI, self.last_ts, body);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::{self, task};

    #[test]
    fn task_replay_borrows_current_logs_and_preserves_legacy_field_rules() {
        let current = ReplayEvent::parse(
            r#"{"ts":5,"event":"progress","step":null,"job_id":"run","note":"已完成"}"#,
        )
        .unwrap();
        assert!(matches!(current.note, Cow::Borrowed("已完成")));
        assert_eq!(current.ts, Some(5));

        let legacy = ReplayEvent::parse(
            r#"{"event":"progress","note":"旧内容","job_id":null,"ts":"6","note":"新\n内容","extra":{}}"#,
        )
        .unwrap();
        assert_eq!(legacy.note, "新\n内容");
        assert_eq!(legacy.job_id, "");
        assert_eq!(legacy.ts, None);
        assert!(
            ReplayEvent::parse(r#"["progress","run","不应回放",7,null]"#)
                .unwrap()
                .event
                .is_empty()
        );
    }

    #[test]
    fn task_replay_preserves_tool_batch_order_count_and_boundaries() {
        let record = task::TaskRecord {
            id: "card".into(),
            ..task::TaskRecord::default()
        };
        let mut lines: Vec<_> = (1..=15)
            .map(|index| {
                serde_json::json!({"event":"tool_event","note":format!("tool-{index}"),"ts":index})
                    .to_string()
            })
            .collect();
        lines.push(r#"{"event":"progress","note":"已找到原因","ts":16}"#.into());
        lines.push(r#"{"event":"tool_event","note":"复核","ts":17}"#.into());
        let logs: Vec<_> = lines
            .iter()
            .map(|line| ReplayEvent::parse(line).unwrap())
            .collect();

        let turns = build(
            &record,
            &logs,
            |_| panic!("unexpected lookup"),
            "owner",
            None,
        );
        let expected = "执行记录：\n（前 3 条省略）\n- tool-4\n- tool-5\n- tool-6\n- tool-7\n\
                        - tool-8\n- tool-9\n- tool-10\n- tool-11\n- tool-12\n- tool-13\n\
                        - tool-14\n- tool-15";
        assert_eq!(turns.len(), 4);
        assert_eq!((turns[1].ts, turns[1].text.as_str()), (15, expected));
        assert_eq!(turns[2].text, "已找到原因");
        assert_eq!(turns[3].text, "执行记录：\n- 复核");
    }

    #[test]
    fn task_replay_does_not_drop_an_earlier_followup_with_the_same_text() {
        let record = task::TaskRecord {
            id: "card".into(),
            ..task::TaskRecord::default()
        };
        let note = "还有要我拍板的吗？";
        let lines = [
            ("followup_input", "fu-first"),
            ("progress", "run"),
            ("followup_input", "fu-second"),
            ("followup_requeued", "fu-second"),
            ("continue_input", "resume"),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, (event, id))| {
            serde_json::json!({
                "event": event, "job_id": id, "ts": index + 1,
                "note": if event == "progress" { "已确认上一项。" } else { note },
            })
            .to_string()
        })
        .collect::<Vec<_>>();
        let logs: Vec<_> = lines
            .iter()
            .map(|line| ReplayEvent::parse(line).unwrap())
            .collect();

        let turns = build(
            &record,
            &logs,
            |_| panic!("unexpected lookup"),
            "owner",
            Some("resume"),
        );
        let replayed: Vec<_> = turns[1..]
            .iter()
            .map(|turn| (turn.ts, turn.text.as_str()))
            .collect();
        let first = prompt::followup(note);
        assert_eq!(replayed, [(1, first.as_str()), (2, "已确认上一项。")]);
    }

    #[test]
    fn task_replay_gets_only_its_results_with_or_without_the_hub_cache() {
        let data =
            std::env::temp_dir().join(format!("rumi-task-replay-{}", rumi_core::protocol::nid()));
        std::fs::create_dir(&data).unwrap();
        let card = task::TaskRecord {
            id: "card".into(),
            title: "核对交付".into(),
            jobs: vec!["run".into(), "current".into()],
            result: "旧卡的交付".into(),
            ..task::TaskRecord::default()
        };
        task::save(&data, &card).unwrap();
        for (job, result) in [
            ("run", "上次执行回执"),
            ("current", "本轮回执不应回放"),
            ("unrelated", "另一张卡的回执"),
        ] {
            ledger::persist_meta(
                &data, job, "owner", RUMI, "done", "", result, 1, "", "task", "room", "",
            );
        }
        for job in ["card", "run", "current", "unrelated"] {
            task::append_log(&data, &card.id, "phase:done", None, job, "");
        }

        let cold = load_turns(&data, &card.id, "owner", Some("current"));
        ledger::enable_cache(&data);
        let cached = load_turns(&data, &card.id, "owner", Some("current"));
        std::fs::remove_dir_all(&data).unwrap();
        assert_eq!(cold, cached);
        let receipts: Vec<_> = cached
            .iter()
            .filter(|turn| turn.from == RUMI)
            .map(|turn| turn.text.as_str())
            .collect();
        assert_eq!(
            receipts,
            [
                "旧卡的交付",
                "上次执行回执",
                &prompt::conclusion("旧卡的交付")
            ]
        );
    }

    #[test]
    fn task_replay_looks_up_only_uncovered_terminal_jobs_from_the_card() {
        let record = task::TaskRecord {
            id: "card".into(),
            jobs: ["live", "covered", "current", "run"]
                .map(str::to_owned)
                .into(),
            ..task::TaskRecord::default()
        };
        let logs: Vec<_> = [
            r#"{"event":"phase:done","job_id":"unrelated"}"#,
            r#"{"event":"phase:done","job_id":"card"}"#,
            r#"{"event":"phase:paused","job_id":"run"}"#,
            r#"{"event":"phase:done","job_id":"run"}"#,
            r#"{"event":"phase:done","job_id":"covered"}"#,
            r#"{"event":"continue_result","job_id":"covered","note":"已回执"}"#,
            r#"{"event":"phase:done","job_id":"current"}"#,
        ]
        .into_iter()
        .map(|line| ReplayEvent::parse(line).unwrap())
        .collect();
        let turns = build(
            &record,
            &logs,
            |ids| {
                assert_eq!(*ids, HashSet::from(["card", "run"]));
                HashMap::from([
                    ("card".into(), "卡号兼容回执".into()),
                    ("run".into(), "等待复核".into()),
                ])
            },
            "owner",
            Some("current"),
        );
        let history: Vec<_> = turns[1..].iter().map(|turn| turn.text.as_str()).collect();
        assert_eq!(
            history,
            [
                "卡号兼容回执",
                "（这一轮未完成：paused）\n等待复核",
                "已回执"
            ]
        );
    }
    #[test]
    fn opening_reads_origin_session_conversation_from_card_source() {
        let data = std::env::temp_dir().join(format!("rumi-task-origin-{}", rumi_core::protocol::nid()));
        let _ = std::fs::remove_dir_all(&data);
        std::fs::create_dir_all(&data).unwrap();
        let msg = |id: &str, from: &str, text: &str, ts: u64| rumi_core::protocol::Hist::Msg {
            id: id.into(),
            scope: rumi_core::protocol::Scope::Room,
            from: from.into(),
            text: text.into(),
            ts,
            tag: String::new(),
            task_id: String::new(),
        };
        let hist = serde_json::json!({
            "room": [
                msg("turn-1", "smc", "把导出改成 CSV，别动其他列。", 10),
                msg("turn-2", RUMI, "收到，这就安排。", 15),
            ]
        });
        std::fs::write(data.join("hist.json"), serde_json::to_vec(&hist).unwrap()).unwrap();
        let card = task::TaskRecord {
            id: "1a28abc1234-1".into(),
            title: "导出改 CSV".into(),
            goal: "导出改 CSV".into(),
            original_request: "导出改 CSV".into(),
            created_ms: 20,
            source: task::TaskSource {
                from: "smc".into(),
                session: "room".into(),
                anchor_job: "turn-2".into(),
                ..task::TaskSource::default()
            },
            ..task::TaskRecord::default()
        };
        task::save(&data, &card).unwrap();
        let turns = load_turns(&data, &card.id, "smc", None);
        std::fs::remove_dir_all(&data).unwrap();
        let texts: Vec<&str> = turns.iter().map(|turn| turn.text.as_str()).collect();
        assert!(texts.len() >= 2, "{texts:?}");
        assert_eq!(texts[0], "把导出改成 CSV，别动其他列。");
        assert!(texts[1].contains("收到"), "{texts:?}");
        assert!(turns[0].id.starts_with("origin#"));
        assert!(texts.last().unwrap().contains("任务卡 1a28abc1234-1"));
    }

    #[test]
    fn deferred_history_keeps_original_card_and_recent_bounded_turns() {
        let turns: Vec<HistoryTurn> = (0..122)
            .map(|index| HistoryTurn {
                id: format!("turn-{index}"),
                from: if index % 2 == 0 { "owner" } else { RUMI }.into(),
                text: format!("第 {index} 轮：{}", "状态和证据".repeat(700)),
                ..Default::default()
            })
            .collect();
        let before: usize = turns.iter().map(|turn| turn.text.chars().count()).sum();
        let kept = compact_deferred_turns(turns);
        let after: usize = kept.iter().map(|turn| turn.text.chars().count()).sum();
        assert!(before > 70_000, "baseline {before}");
        assert!(after <= 12_500, "bounded {after}");
        assert_eq!(kept[0].id, "turn-0", "原始任务卡保留");
        assert_eq!(kept[1].id, "deferred#omitted");
        assert!(kept.iter().any(|turn| turn.id == "turn-121"));
        assert!(kept.iter().all(|turn| turn.text.chars().count() <= 6_100));
        assert!(kept.iter().any(|turn| turn.text.contains("更早的")));
    }

}
