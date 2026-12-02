//! 任务线：每个任务自己的一条上下文。只由任务卡、该任务的执行过程、结果和对它的追问组成，
//! 不读房间聊天，也不读其他任务。执行与追问都从这里取历史。

use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::agent::rig_memory::HistoryTurn;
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
    let Some(record) = crate::dispatch_log::task::load(data, task_id) else {
        return Vec::new();
    };
    let logs = crate::dispatch_log::task::read_log(data, task_id);
    let results: HashMap<String, String> = crate::dispatch_log::query(
        data,
        &crate::dispatch_log::JobQuery {
            id: None,
            limit: usize::MAX,
        },
    )
    .into_iter()
    .filter(|row| record.jobs.contains(&row.id) || row.id == record.id)
    .map(|row| (row.id, row.result))
    .collect();
    build(&record, &logs, &results, asker, current_job)
}

fn build(
    record: &crate::dispatch_log::task::TaskRecord,
    logs: &[serde_json::Value],
    results: &HashMap<String, String>,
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
        tools: Vec::new(),
        last_ts: record.created_ms,
    };
    out.push(user, record.created_ms, card(record));

    let covered: HashSet<&str> = logs
        .iter()
        .filter(|line| text(line, "event") == "continue_result")
        .map(|line| text(line, "job_id"))
        .collect();
    let requeued: Vec<(usize, &str)> = logs
        .iter()
        .enumerate()
        .filter(|(_, line)| text(line, "event") == "followup_requeued")
        .map(|(i, line)| (i, text(line, "note")))
        .collect();
    let mut answered: HashSet<&str> = HashSet::new();

    for (index, line) in logs.iter().enumerate() {
        let event = text(line, "event");
        let note = text(line, "note").trim();
        let job = text(line, "job_id");
        let ts = line["ts"].as_u64().unwrap_or(out.last_ts);
        match event {
            "tool_event" if !note.is_empty() => {
                out.tools.push(note.to_string());
                out.last_ts = ts;
            }
            "progress" if !note.is_empty() => out.push(RUMI, ts, note.to_string()),
            "continue_input" if !note.is_empty() => {
                if current_job == Some(job) {
                    continue;
                }
                out.push(user, ts, note.to_string());
            }
            "followup_input" if !note.is_empty() => {
                let later_requeued = requeued
                    .iter()
                    .any(|(at, text)| *at > index && *text == note);
                if !later_requeued {
                    out.push(user, ts, format!("追问：{note}"));
                }
            }
            "confirmation:answer" if !note.is_empty() => {
                out.push(user, ts, format!("确认回答：{note}"));
            }
            "continue_result" if !note.is_empty() => {
                out.push(RUMI, ts, note.to_string());
            }
            "phase:done" | "phase:blocked" | "phase:error" => {
                if job.is_empty()
                    || current_job == Some(job)
                    || covered.contains(job)
                    || !answered.insert(job)
                {
                    continue;
                }
                let Some(result) = results.get(job).map(|text| text.trim()) else {
                    continue;
                };
                if result.is_empty() {
                    continue;
                }
                let body =
                    crate::clip_head(&crate::agent::job_loop::public_text(result), RESULT_CLIP);
                let body = if event == "phase:done" {
                    body
                } else {
                    format!("（这一轮未完成：{}）\n{body}", &event["phase:".len()..])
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
            format!("当前结论：\n{}", crate::clip_head(result, RESULT_CLIP)),
        );
    }
    out.turns
}

/// 任务卡：线的第一条，交代这条线在办什么。
fn card(record: &crate::dispatch_log::task::TaskRecord) -> String {
    let mut out = format!("任务卡 {}", record.id);
    if !record.title.trim().is_empty() {
        out.push_str(&format!("\n标题：{}", record.title.trim()));
    }
    if !record.goal.trim().is_empty() {
        out.push_str(&format!("\n目标：{}", record.goal.trim()));
    }
    let original = record.original_request.trim();
    if !original.is_empty() && original != record.goal.trim() {
        out.push_str(&format!("\n原始需求：{original}"));
    }
    for update in &record.requirement_updates {
        if !update.text.trim().is_empty() {
            out.push_str(&format!("\n需求更新：{}", update.text.trim()));
        }
    }
    out
}

struct Thread<'a> {
    task_id: &'a str,
    turns: Vec<HistoryTurn>,
    tools: Vec<String>,
    last_ts: u64,
}

impl Thread<'_> {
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
        let tools = std::mem::take(&mut self.tools);
        let skipped = tools.len().saturating_sub(TOOL_BATCH);
        let mut body = String::from("执行记录：");
        if skipped > 0 {
            body.push_str(&format!("\n（前 {skipped} 条省略）"));
        }
        for tool in tools.iter().skip(skipped) {
            body.push_str("\n- ");
            body.push_str(tool);
        }
        self.raw_push(RUMI, self.last_ts, body);
    }
}

fn text<'a>(value: &'a serde_json::Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn record() -> crate::dispatch_log::task::TaskRecord {
        let mut record = crate::dispatch_log::task::TaskRecord::default();
        record.id = "fiction-task".into();
        record.title = "整理虚构清单".into();
        record.goal = "整理虚构清单并给出结论".into();
        record.source.from = "林秋白".into();
        record.jobs = vec!["fiction-job-1".into(), "fiction-job-2".into()];
        record
    }

    #[test]
    fn key_round_trip() {
        assert_eq!(task_of_key(&key("fiction-task")), Some("fiction-task"));
        assert_eq!(task_of_key("room"), None);
    }

    #[test]
    fn thread_has_card_process_followups_and_results_only() {
        let logs = vec![
            json!({"ts": 1, "event": "progress", "job_id": "fiction-job-1", "note": "先列出清单"}),
            json!({"ts": 2, "event": "tool_event", "job_id": "fiction-job-1", "note": "读文件 · 完成"}),
            json!({"ts": 3, "event": "followup_input", "job_id": "fu-1", "note": "只看甲类"}),
            json!({"ts": 4, "event": "phase:done", "job_id": "fiction-job-1", "note": ""}),
            json!({"ts": 5, "event": "continue_input", "job_id": "fiction-job-2", "note": "再补乙类"}),
        ];
        let results = HashMap::from([("fiction-job-1".to_string(), "甲类三项".to_string())]);
        let turns = build(&record(), &logs, &results, "林秋白", Some("fiction-job-2"));
        let texts: Vec<_> = turns.iter().map(|turn| turn.text.as_str()).collect();
        assert!(texts[0].starts_with("任务卡 fiction-task"));
        assert!(texts.iter().any(|text| text.contains("追问：只看甲类")));
        assert!(texts.iter().any(|text| text.contains("甲类三项")));
        assert!(!texts.iter().any(|text| text.contains("再补乙类")));
    }

    #[test]
    fn requeued_followup_is_not_duplicated() {
        let logs = vec![
            json!({"ts": 1, "event": "followup_input", "job_id": "fu-1", "note": "改成乙"}),
            json!({"ts": 2, "event": "followup_requeued", "job_id": "fu-1", "note": "改成乙"}),
            json!({"ts": 3, "event": "followup_input", "job_id": "fu-1", "note": "改成乙"}),
        ];
        let turns = build(&record(), &logs, &HashMap::new(), "林秋白", None);
        let count = turns
            .iter()
            .filter(|turn| turn.text.contains("改成乙"))
            .count();
        assert_eq!(count, 1);
    }
}
