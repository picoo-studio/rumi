//! PARA metadata is independent of task provenance and never removes execution logs.

use std::path::Path;

use serde::{Deserialize, Serialize};

use super::task::{self, TaskRecord, TaskStatus};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Para {
    Inbox,
    Project,
    Area,
    Resource,
    Archive,
}

impl Para {
    pub fn parse(text: &str) -> Result<Self, String> {
        serde_json::from_value(serde_json::Value::String(text.into()))
            .map_err(|_| "para 必须是 inbox|project|area|resource|archive".into())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Rule,
    Model,
    Manual,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Filing {
    pub para: Para,
    pub bucket: String,
    /// Integer percentage, 0..=100 (also the model response contract).
    pub confidence: u8,
    pub source: Source,
    pub closed_at: u64,
}

pub(super) fn terminal(rec: &TaskRecord) -> bool {
    matches!(rec.status, TaskStatus::Done | TaskStatus::Cancelled)
}

fn inbox(closed_at: u64) -> Filing {
    Filing {
        para: Para::Inbox,
        bucket: String::new(),
        confidence: 0,
        source: Source::Rule,
        closed_at,
    }
}

fn project(bucket: &str, closed_at: u64) -> Filing {
    Filing {
        para: Para::Project,
        bucket: bucket.into(),
        confidence: 100,
        source: Source::Rule,
        closed_at,
    }
}

fn rule(data: &Path, rec: &TaskRecord, closed_at: u64) -> Option<Filing> {
    let mut parent = rec.parent_task.clone();
    let mut visited = std::collections::HashSet::from([rec.id.clone()]);
    while !parent.is_empty() && visited.insert(parent.clone()) && visited.len() <= 64 {
        let Some(ancestor) = task::load_disk(data, &parent) else {
            break;
        };
        if let Some(mut filing) = ancestor
            .filing
            .as_ref()
            .filter(|f| f.para != Para::Inbox)
            .cloned()
        {
            filing.source = Source::Rule;
            filing.closed_at = closed_at;
            return Some(filing);
        }
        if let Some(filing) = metadata_rule(&ancestor, closed_at) {
            return Some(filing);
        }
        parent = ancestor.parent_task;
    }
    metadata_rule(rec, closed_at)
}

fn metadata_rule(rec: &TaskRecord, closed_at: u64) -> Option<Filing> {
    if !rec.project.trim().is_empty() {
        return Some(project(rec.project.trim(), closed_at));
    }
    let repository = rec
        .repository
        .trim()
        .trim_end_matches('/')
        .trim_end_matches(".git");
    if let Some(name) = repository
        .rsplit(['/', ':'])
        .next()
        .filter(|name| !name.is_empty() && *name != "." && *name != "..")
    {
        return Some(project(name, closed_at));
    }
    if rec.commit_files.iter().any(|file| {
        file.starts_with("src/hub/")
            || file.starts_with("crates/rumi-core/")
            || file == "agents/rumi.md"
    }) {
        return Some(project("rumi", closed_at));
    }
    None
}

/// Called with the per-task snapshot lock held. Inbox is durable before any network work.
pub(super) fn prepare(data: &Path, rec: &mut TaskRecord) {
    if !terminal(rec) {
        if rec
            .filing
            .as_ref()
            .is_some_and(|f| f.source != Source::Manual)
        {
            rec.filing = None;
        }
        return;
    }
    if let Some(filing) = &mut rec.filing {
        if filing.closed_at == 0 {
            filing.closed_at = rec.updated_ms.max(rumi_core::protocol::now_ms());
        }
        return;
    }
    let closed_at = if rec.updated_ms == 0 {
        rumi_core::protocol::now_ms()
    } else {
        rec.updated_ms
    };
    let resolved = rule(data, rec, closed_at);
    rec.filing = Some(resolved.unwrap_or_else(|| inbox(closed_at)));
}

pub(super) fn append(data: &Path, id: &str, filing: &Filing) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(data.join("log/task").join(format!("{id}.filing.jsonl")))?;
    let mut bytes = serde_json::to_vec(filing)?;
    bytes.push(b'\n');
    file.write_all(&bytes)
}
