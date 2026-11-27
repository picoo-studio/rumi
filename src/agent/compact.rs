use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use rumi_core::protocol::{Hist, Line};

pub(crate) const FROM: &str = "[rumi compact]";

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Context {
    pub summary: String,
    pub covered: HashSet<String>,
}

pub(crate) fn key(hist: &Hist) -> Option<String> {
    let _ = hist;
    None
}

pub(crate) fn prompt(
    previous: &str,
    lines: &[Line],
    tasks: &serde_json::Value,
) -> Result<String, String> {
    let _ = (previous, lines, tasks);
    Err("上下文压缩层已移除：请使用 rig-memory".into())
}
