//! 任务线：每个任务自己的一条上下文。只由任务卡、该任务的执行过程、结果和对它的追问组成，
//! 不读房间聊天，也不读其他任务。执行与追问都从这里取历史。

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;

use crate::agent::rig_memory::HistoryTurn;
use crate::prompts::task_history as prompt;
use rumi_core::protocol::RUMI;

const KEY_PREFIX: &str = "task-";
/// 单条执行结果写进任务线时的上限，避免一条长输出挤掉整条线。
const RESULT_CLIP: usize = 6_000;
/// 连续工具记录合并成一条时最多保留的条数。
const TOOL_BATCH: usize = 12;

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
    let logs = crate::ledger::task::read_log(data, task_id);
    let results = OnceCell::new();
    let result = |job: &str| {
        results
            .get_or_init(|| {
                let ids = record
                    .jobs
                    .iter()
                    .map(String::as_str)
                    .chain(std::iter::once(record.id.as_str()))
                    .collect();
                crate::ledger::job_results(data, &ids)
            })
            .get(job)
            .map(String::as_str)
    };
    build(&record, &logs, result, asker, current_job)
}

fn build<'a>(
    record: &crate::ledger::task::TaskRecord,
    logs: &[serde_json::Value],
    result: impl Fn(&str) -> Option<&'a str>,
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
    for (index, line) in logs.iter().enumerate() {
        let job = text(line, "job_id");
        match text(line, "event") {
            "continue_result" => {
                covered.insert(job);
            }
            "followup_requeued" if !job.is_empty() => {
                requeued.insert(job, index);
            }
            _ => {}
        }
    }
    let mut answered: HashSet<&str> = HashSet::new();

    for (index, line) in logs.iter().enumerate() {
        let event = text(line, "event");
        let note = text(line, "note").trim();
        let job = text(line, "job_id");
        let ts = line["ts"].as_u64().unwrap_or(out.last_ts);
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
            "phase:done" | "phase:blocked" | "phase:error" | "phase:paused" => {
                if job.is_empty()
                    || current_job == Some(job)
                    || covered.contains(job)
                    || !answered.insert(job)
                {
                    continue;
                }
                let Some(result) = result(job).map(str::trim) else {
                    continue;
                };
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

fn text<'a>(value: &'a serde_json::Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::{self, task};

    #[test]
    fn task_replay_preserves_tool_batch_order_count_and_boundaries() {
        let record = task::TaskRecord {
            id: "card".into(),
            ..task::TaskRecord::default()
        };
        let mut logs: Vec<_> = (1..=15)
            .map(|index| {
                serde_json::json!({"event":"tool_event","note":format!("tool-{index}"),"ts":index})
            })
            .collect();
        logs.push(serde_json::json!({"event":"progress","note":"已找到原因","ts":16}));
        logs.push(serde_json::json!({"event":"tool_event","note":"复核","ts":17}));

        let turns = build(&record, &logs, |_| None, "owner", None);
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
        let logs = [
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
        })
        .collect::<Vec<_>>();

        let turns = build(&record, &logs, |_| None, "owner", Some("resume"));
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
}
