//! Read-only analysis of archived tool starts, never tool results or prompt text.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, BufRead, BufReader};
use std::path::Path;

use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Default, Serialize)]
pub struct Audit {
    pub files_scanned: usize,
    pub calls_scanned: usize,
    pub suspected_bypass: Vec<RepeatedRead>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct RepeatedRead {
    pub job: String,
    pub tool: String,
    pub arguments: Value,
    pub count: usize,
    pub locations: Vec<String>,
}

pub fn audit_jobs(data: &Path, job: Option<&str>) -> io::Result<Audit> {
    if job.is_some_and(|job| !safe_job(job)) {
        return Err(super::invalid("audit --job 必须是完整合法 job id"));
    }
    let mut report = Audit::default();
    let logs = match fs::read_dir(data.join("log/t")) {
        Ok(logs) => logs,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            report
                .warnings
                .push("没有本机 log/t 工具日志；不能判断是否绕过".into());
            return Ok(report);
        }
        Err(e) => return Err(e),
    };
    let mut paths = Vec::new();
    for log in logs {
        let log = log?;
        if log.file_type()?.is_file() {
            paths.push(log.path());
        }
    }
    paths.sort();
    let mut reads: BTreeMap<(String, String, String), RepeatedRead> = BTreeMap::new();
    let mut seen_calls = BTreeSet::new();
    for path in paths {
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let id = name
            .split_once('-')
            .filter(|(ts, _)| ts.len() == 20 && ts.bytes().all(|c| c.is_ascii_digit()))
            .map_or(name, |(_, id)| id);
        if !safe_job(id) || job.is_some_and(|job| job != id) {
            continue;
        }
        report.files_scanned += 1;
        let mut events = true;
        for (n, line) in BufReader::new(fs::File::open(&path)?).lines().enumerate() {
            let line = line?;
            if line.starts_with("--- ") {
                events = line == "--- events";
                continue;
            }
            if !events || !line.trim_start().starts_with('{') {
                continue;
            }
            let location = format!("log/t/{name}:{}", n + 1);
            let event: Value = match serde_json::from_str(&line) {
                Ok(event) => event,
                Err(e) => {
                    report
                        .warnings
                        .push(format!("{location}: 事件 JSON 损坏：{e}"));
                    continue;
                }
            };
            if event.get("rumi_spilled").is_some() {
                report
                    .warnings
                    .push(format!("{location}: 大事件已外置，本次未解析"));
                continue;
            }
            let (body, name, args, call_id) = match event["type"].as_str() {
                Some("tool.execution_start" | "external_tool.requested") => {
                    let body = &event["data"];
                    (
                        body,
                        body["toolName"].as_str(),
                        body.get("arguments"),
                        body["toolCallId"].as_str(),
                    )
                }
                Some("tool_use") => (
                    &event,
                    event["name"].as_str(),
                    event.get("input"),
                    event["id"].as_str(),
                ),
                _ => continue,
            };
            let Some(name) = name else {
                report.warnings.push(format!("{location}: 缺少工具名"));
                continue;
            };
            if !is_read(name) {
                continue;
            }
            let Some(args) = args.filter(|a| a.is_object()) else {
                report
                    .warnings
                    .push(format!("{location}: 读取工具缺少对象型参数"));
                continue;
            };
            if let Some(call_id) = call_id.filter(|s| !s.is_empty()) {
                let session = body["sessionId"].as_str().unwrap_or("");
                if !seen_calls.insert((id.to_string(), session.to_string(), call_id.to_string())) {
                    continue;
                }
            }
            let mut args = args.clone();
            if let Some(object) = args.as_object_mut() {
                for key in ["description", "toolTitle", "tool_title"] {
                    object.remove(key);
                }
            }
            if args.as_object().is_some_and(|args| args.is_empty()) {
                report
                    .warnings
                    .push(format!("{location}: 没有可关联对象的关键参数"));
                continue;
            }
            let canonical = canonical_json(&args);
            report.calls_scanned += 1;
            let read = reads
                .entry((id.into(), name.into(), canonical))
                .or_insert_with(|| RepeatedRead {
                    job: id.into(),
                    tool: name.into(),
                    arguments: args,
                    count: 0,
                    locations: Vec::new(),
                });
            read.count += 1;
            read.locations.push(location);
        }
    }
    report.suspected_bypass = reads.into_values().filter(|read| read.count > 1).collect();
    if report.files_scanned == 0 {
        report
            .warnings
            .push("未找到匹配 job 的本机日志；不能判断是否绕过".into());
    }
    Ok(report)
}

fn safe_job(job: &str) -> bool {
    !job.is_empty()
        && job
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
}

fn is_read(tool: &str) -> bool {
    let tool = tool.rsplit(['/', ':']).next().unwrap_or(tool);
    let tool = tool.rsplit("__").next().unwrap_or(tool);
    let tool = tool.rsplit('-').next().unwrap_or(tool);
    matches!(tool, "view" | "rg" | "grep" | "glob" | "web_fetch")
        || ["get_", "read_", "list_", "query_", "search_"]
            .iter()
            .any(|prefix| tool.starts_with(prefix))
}

fn canonical_json(value: &Value) -> String {
    match value {
        Value::Object(object) => {
            let sorted: BTreeMap<_, _> = object
                .iter()
                .map(|(key, value)| (key, canonical_json(value)))
                .collect();
            format!(
                "{{{}}}",
                sorted
                    .into_iter()
                    .map(|(key, value)| {
                        format!("{}:{value}", serde_json::to_string(key).expect("JSON key"))
                    })
                    .collect::<Vec<_>>()
                    .join(",")
            )
        }
        Value::Array(values) => format!(
            "[{}]",
            values
                .iter()
                .map(canonical_json)
                .collect::<Vec<_>>()
                .join(",")
        ),
        _ => value.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> std::path::PathBuf {
        let data = std::env::temp_dir().join(format!("rumi-audit-{}", crate::protocol::nid()));
        fs::create_dir_all(data.join("log/t")).unwrap();
        data
    }

    #[test]
    fn evidence_audit_fictional_archive_reports_repeated_reads_not_replayed_calls() {
        let data = fixture();
        fs::write(
            data.join("log/t/00000000000000000001-fictional-job"),
            include_str!("fixtures/repeated.log"),
        )
        .unwrap();
        fs::write(data.join("log/t/fictional-other"),
            "{\"type\":\"tool.execution_start\",\"data\":{\"toolName\":\"view\",\"arguments\":{\"path\":\"/fictional/spec\"}}}\n").unwrap();
        let report = audit_jobs(&data, None).unwrap();
        assert_eq!(report.files_scanned, 2);
        assert_eq!(report.calls_scanned, 4);
        assert!(report.warnings.is_empty());
        assert_eq!(report.suspected_bypass.len(), 1);
        let read = &report.suspected_bypass[0];
        assert_eq!(read.job, "fictional-job");
        assert_eq!(read.tool, "view");
        assert_eq!(read.count, 2);
        assert_eq!(
            read.arguments,
            serde_json::json!({"path":"/fictional/spec","view_range":[1,8]})
        );
        assert_eq!(read.locations.len(), 2);
        assert_eq!(
            audit_jobs(&data, Some("fictional-other"))
                .unwrap()
                .calls_scanned,
            1
        );
        fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn evidence_audit_boundaries_warn_and_do_not_mix_parameters_or_jobs() {
        let data = fixture();
        let mut log = String::new();
        for since in [1, 2] {
            log.push_str(&format!(
                "{}\n",
                serde_json::json!({
                    "type":"tool_use","id":format!("call-{since}"),"name":"mcp__get_aide_session",
                    "input":{"session_id":"fictional-session","since":since}
                })
            ));
        }
        log.push_str("{bad\n{\"type\":\"tool.execution_start\",\"rumi_spilled\":\"external\"}\n");
        fs::write(data.join("log/t/fictional-job"), &log).unwrap();
        fs::write(data.join("log/t/fictional-next"), &log).unwrap();
        let report = audit_jobs(&data, None).unwrap();
        assert_eq!(report.calls_scanned, 4);
        assert!(report.suspected_bypass.is_empty());
        assert_eq!(report.warnings.len(), 4);
        assert!(audit_jobs(&data, Some("../escape")).is_err());
        assert!(!audit_jobs(&data, Some("absent"))
            .unwrap()
            .warnings
            .is_empty());
        assert_eq!(
            canonical_json(&serde_json::json!({"b":{"y":2,"x":1},"a":[1,2]})),
            "{\"a\":[1,2],\"b\":{\"x\":1,\"y\":2}}"
        );
        fs::remove_dir_all(&data).unwrap();
        assert!(!audit_jobs(&data, None).unwrap().warnings.is_empty());
    }

    #[test]
    fn evidence_audit_archive_filter_keeps_tool_counts_and_repeated_reads() {
        let original = fixture();
        let filtered = fixture();
        let rec =
            crate::agent::archive::open_turn(&filtered, "audit-job", "alice", "task").unwrap();
        let prompt = "prompt-copy".repeat(crate::agent::archive::SPILL_BYTES / 10 + 1);
        rec.section("prompt bot", &prompt);
        let mut events = vec![
            serde_json::json!({"type":"hook.start","data":{"prompt":prompt}}),
            serde_json::json!({"type":"assistant.tool_call_delta","data":{"delta":"partial"}}),
        ];
        for (kind, id) in [
            ("tool.execution_start", "call-1"),
            ("external_tool.requested", "call-1"),
            ("external_tool.requested", "call-2"),
            ("tool_use", "call-3"),
        ] {
            events.push(if kind == "tool_use" {
                serde_json::json!({
                    "type":kind, "id":id, "name":"view", "input":{"path":"/fictional/spec"}
                })
            } else {
                serde_json::json!({
                    "type":kind, "data":{
                        "toolCallId":id, "toolName":"view", "arguments":{"path":"/fictional/spec"}
                    }
                })
            });
        }
        events.push(serde_json::json!({
            "type":"tool.execution_complete", "data":{"toolCallId":"call-1","result":"output"}
        }));
        events.push(serde_json::json!({"type":"assistant.message","data":{"content":"done"}}));
        let mut raw = String::new();
        for event in events {
            let line = event.to_string();
            raw.push_str(&line);
            raw.push('\n');
            rec.event(&line);
        }
        drop(rec);
        fs::write(original.join("log/t/audit-job"), raw).unwrap();
        let before = audit_jobs(&original, Some("audit-job")).unwrap();
        let after = audit_jobs(&filtered, Some("audit-job")).unwrap();
        assert_eq!(after.files_scanned, before.files_scanned);
        assert_eq!(after.calls_scanned, before.calls_scanned);
        assert_eq!(after.calls_scanned, 3);
        assert_eq!(after.warnings, before.warnings);
        assert!(after.warnings.is_empty());
        assert_eq!(after.suspected_bypass.len(), before.suspected_bypass.len());
        assert_eq!(after.suspected_bypass.len(), 1);
        let before = &before.suspected_bypass[0];
        let after = &after.suspected_bypass[0];
        assert_eq!(after.job, before.job);
        assert_eq!(after.tool, before.tool);
        assert_eq!(after.arguments, before.arguments);
        assert_eq!(after.count, before.count);
        assert_eq!(after.locations.len(), before.locations.len());
        assert!(!filtered.join("log/out").exists());
        fs::remove_dir_all(original).unwrap();
        fs::remove_dir_all(filtered).unwrap();
    }
}
