use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrefStatus {
    Candidate,
    Active,
    Superseded,
}

impl std::fmt::Display for PrefStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Candidate => "候选",
            Self::Active => "生效",
            Self::Superseded => "已取代",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PrefEntry {
    pub id: String,
    pub person: String,
    pub content: String,
    pub ts_ms: u64,
    pub source_session_id: String,
    pub source_task_id: String,
    pub supersedes: Vec<String>,
    pub status: PrefStatus,
    pub applies_to: Vec<String>,
}

impl Default for PrefEntry {
    fn default() -> Self {
        Self {
            id: String::new(),
            person: String::new(),
            content: String::new(),
            ts_ms: 0,
            source_session_id: String::new(),
            source_task_id: String::new(),
            supersedes: Vec::new(),
            status: PrefStatus::Candidate,
            applies_to: Vec::new(),
        }
    }
}

pub(crate) const INJECTION_FROM: &str = "[rumi preferences]";
pub(crate) const INJECTION_HEADER: &str = "生效偏好（仅适用当前任务，不扩展授权）:\n";

/// 记忆只存短的身份与偏好；可复用的知识一律进 `rumi_note` 笔记。
pub const MAX_CONTENT_CHARS: usize = 200;

/// 一次注入进提示的生效偏好总长上限：偏好占常驻上下文，不能无限增长。
const MAX_INJECTION_CHARS: usize = 1200;

/// 超长即拒绝：不截断、不静默改写，让调用方改走笔记。
fn content_error(content: &str) -> Option<String> {
    let chars = content.trim().chars().count();
    if chars > MAX_CONTENT_CHARS {
        return Some(format!(
            "偏好内容 {chars} 字，超过 {MAX_CONTENT_CHARS} 字上限：偏好只存短的身份与偏好，可复用的知识请写 rumi_note 笔记"
        ));
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct InjectedPref {
    pub id: String,
    pub content: String,
}

pub(crate) fn select(data: &Path, person: &str, goal: &str) -> Result<Vec<InjectedPref>, String> {
    let goal = goal.to_lowercase();
    let mut out = Vec::new();
    let mut budget = MAX_INJECTION_CHARS;
    for entry in load_person(data, person)? {
        if entry.person != person
            || entry.status != PrefStatus::Active
            || entry.id.trim().is_empty()
            || entry.content.trim().is_empty()
            || looks_sensitive(&entry.content)
        {
            continue;
        }
        // 旧记录可能超长：超长条目不再进上下文，按知识处理。
        if content_error(&entry.content).is_some() {
            continue;
        }
        if !entry.applies_to.iter().any(|term| {
            let term = term.trim().to_lowercase();
            !term.is_empty() && goal.contains(&term)
        }) {
            continue;
        }
        let cost = entry.content.chars().count();
        if cost > budget {
            break;
        }
        budget -= cost;
        out.push(InjectedPref {
            id: entry.id,
            content: entry.content,
        });
    }
    Ok(out)
}

pub(crate) fn injection(entries: &[InjectedPref]) -> (String, serde_json::Value) {
    let block = if entries.is_empty() {
        String::new()
    } else {
        format!(
            "{INJECTION_HEADER}{}\n",
            serde_json::to_string(entries).expect("preference strings serialize")
        )
    };
    let usage = serde_json::json!({
        "ids": entries.iter().map(|entry| entry.id.as_str()).collect::<Vec<_>>(),
        "tokens": block.chars().count().div_ceil(4),
        "token_method": "chars_div_ceil_4",
    });
    (block, usage)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateBinding {
    pub person: String,
    pub entry_id: String,
}

/// 只取含标记的那一句：偏好是短句，不是整段消息。
pub fn extract_candidate(text: &str) -> Option<String> {
    const MARKERS: [&str; 4] = ["以后都", "不要再", "我定", "改成"];
    text.split(|ch: char| matches!(ch, '。' | '！' | '？' | '!' | '?' | '；' | ';' | '\n'))
        .map(str::trim)
        .find(|sentence| {
            !sentence.is_empty() && MARKERS.iter().any(|marker| sentence.contains(marker))
        })
        .map(str::to_string)
}

pub fn looks_sensitive(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "token",
        "secret",
        "password",
        "passwd",
        "apikey",
        "api_key",
        "private key",
        "bearer ",
        "密钥",
        "口令",
        "密码",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

pub fn candidate_binding(
    record: &crate::dispatch_log::task::TaskRecord,
) -> Option<CandidateBinding> {
    let raw = record
        .refs
        .iter()
        .find(|value| value.starts_with("pref:candidate:"))?;
    let (_, rest) = raw.split_once("pref:candidate:")?;
    let (person, entry_id) = rest.split_once(':')?;
    if person.is_empty() || entry_id.is_empty() {
        return None;
    }
    Some(CandidateBinding {
        person: person.to_string(),
        entry_id: entry_id.to_string(),
    })
}

pub fn list(data: &Path, person: Option<&str>) -> Result<Vec<PrefEntry>, String> {
    if let Some(person) = person {
        return load_person(data, person);
    }
    let mut out = Vec::new();
    let dir = prefs_dir(data);
    let rd = match std::fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(error) => return Err(format!("读取偏好目录失败：{error}")),
    };
    for entry in rd {
        let entry = entry.map_err(|error| format!("读取偏好目录失败：{error}"))?;
        if !entry
            .file_type()
            .map_err(|error| format!("读取偏好目录失败：{error}"))?
            .is_file()
        {
            continue;
        }
        if entry.path().extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
            continue;
        }
        let Some(name) = entry
            .path()
            .file_stem()
            .and_then(|stem| stem.to_str())
            .map(str::to_string)
        else {
            continue;
        };
        out.extend(load_person(data, &name)?);
    }
    out.sort_by_key(|entry| std::cmp::Reverse(entry.ts_ms));
    Ok(out)
}

pub fn add_active(
    data: &Path,
    person: &str,
    content: &str,
    source_session_id: Option<&str>,
    source_task_id: Option<&str>,
    applies_to: &[String],
) -> Result<PrefEntry, String> {
    if looks_sensitive(content) {
        return Err("偏好内容疑似包含机密（token/密钥等），已拒绝写入".into());
    }
    if let Some(error) = content_error(content) {
        return Err(error);
    }
    let mut entries = load_person(data, person)?;
    let applies_to = normalized_scope(applies_to);
    let superseded = supersede_active(&mut entries, &applies_to);
    let mut entry = new_entry(
        person,
        content,
        source_session_id.unwrap_or_default(),
        source_task_id.unwrap_or_default(),
        PrefStatus::Active,
    );
    entry.supersedes = superseded;
    entry.applies_to = applies_to;
    entries.push(entry.clone());
    save_person(data, person, &entries)?;
    Ok(entry)
}

pub fn append_candidate(
    data: &Path,
    person: &str,
    content: &str,
    source_session_id: Option<&str>,
    source_task_id: Option<&str>,
) -> Result<Option<PrefEntry>, String> {
    if looks_sensitive(content) {
        return Ok(None);
    }
    if let Some(error) = content_error(content) {
        return Err(error);
    }
    let mut entries = load_person(data, person)?;
    if entries.iter().any(|entry| {
        entry.content == content
            && matches!(entry.status, PrefStatus::Candidate | PrefStatus::Active)
    }) {
        return Ok(None);
    }
    let entry = new_entry(
        person,
        content,
        source_session_id.unwrap_or_default(),
        source_task_id.unwrap_or_default(),
        PrefStatus::Candidate,
    );
    entries.push(entry.clone());
    save_person(data, person, &entries)?;
    Ok(Some(entry))
}

pub fn activate_candidate(data: &Path, person: &str, entry_id: &str) -> Result<PrefEntry, String> {
    let mut entries = load_person(data, person)?;
    let mut target = None;
    for (index, entry) in entries.iter().enumerate() {
        if entry.id == entry_id {
            target = Some(index);
            break;
        }
    }
    let Some(index) = target else {
        return Err("偏好候选不存在".into());
    };
    let scope = entries[index].applies_to.clone();
    let superseded = supersede_active(&mut entries, &scope);
    let mut entry = entries[index].clone();
    entry.status = PrefStatus::Active;
    entry.supersedes = superseded;
    entries[index] = entry.clone();
    save_person(data, person, &entries)?;
    Ok(entry)
}

pub fn forget(data: &Path, person: &str, id: &str) -> Result<(), String> {
    let mut entries = load_person(data, person)?;
    let Some(index) = entries.iter().position(|entry| entry.id == id) else {
        return Err("偏好不存在".into());
    };
    entries[index].status = PrefStatus::Superseded;
    entries[index].supersedes.clear();
    save_person(data, person, &entries)
}

pub fn import_jsonl(data: &Path, person: &str, path: &Path) -> Result<usize, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("读取导入文件失败（{}）：{error}", path.display()))?;
    let mut entries = load_person(data, person)?;
    let mut imported = 0usize;
    for (line_no, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut item: PrefEntry = serde_json::from_str(line)
            .map_err(|error| format!("JSONL 第{}行无效：{error}", line_no + 1))?;
        if item.content.trim().is_empty() {
            return Err(format!("JSONL 第{}行 content 为空", line_no + 1));
        }
        if looks_sensitive(&item.content) {
            return Err(format!("JSONL 第{}行疑似含机密，已拒绝导入", line_no + 1));
        }
        if let Some(error) = content_error(&item.content) {
            return Err(format!("JSONL 第{}行：{error}", line_no + 1));
        }
        item.person = person.to_string();
        if item.id.trim().is_empty() {
            item.id = rumi_core::protocol::nid();
        }
        if item.ts_ms == 0 {
            item.ts_ms = rumi_core::protocol::now_ms();
        }
        entries.push(item);
        imported = imported.saturating_add(1);
    }
    save_person(data, person, &entries)?;
    Ok(imported)
}

pub fn load_person(data: &Path, person: &str) -> Result<Vec<PrefEntry>, String> {
    let path = person_path(data, person);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(format!(
                "读取偏好失败（{}）：{error}",
                crate::short_path(&path)
            ));
        }
    };
    let mut out = Vec::new();
    for (line_no, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut entry: PrefEntry = serde_json::from_str(line).map_err(|error| {
            format!(
                "偏好文件损坏（{} 第{}行）：{error}",
                crate::short_path(&path),
                line_no + 1
            )
        })?;
        if entry.person.trim().is_empty() {
            entry.person = person.to_string();
        }
        out.push(entry);
    }
    Ok(out)
}

fn save_person(data: &Path, person: &str, entries: &[PrefEntry]) -> Result<(), String> {
    std::fs::create_dir_all(prefs_dir(data))
        .map_err(|error| format!("创建偏好目录失败：{error}"))?;
    let path = person_path(data, person);
    let tmp = path.with_extension("jsonl.tmp");
    let mut body = String::new();
    for entry in entries {
        let line =
            serde_json::to_string(entry).map_err(|error| format!("偏好序列化失败：{error}"))?;
        body.push_str(&line);
        body.push('\n');
    }
    std::fs::write(&tmp, body).map_err(|error| format!("写入偏好失败：{error}"))?;
    std::fs::rename(&tmp, &path).map_err(|error| {
        let _ = std::fs::remove_file(&tmp);
        format!("保存偏好失败：{error}")
    })?;
    Ok(())
}

fn normalized_scope(terms: &[String]) -> Vec<String> {
    let mut terms: Vec<_> = terms
        .iter()
        .map(|term| term.trim().to_lowercase())
        .filter(|term| !term.is_empty())
        .collect();
    terms.sort();
    terms.dedup();
    terms
}

fn supersede_active(entries: &mut [PrefEntry], scope: &[String]) -> Vec<String> {
    let scope = normalized_scope(scope);
    let mut superseded = Vec::new();
    for entry in entries {
        if entry.status == PrefStatus::Active && normalized_scope(&entry.applies_to) == scope {
            entry.status = PrefStatus::Superseded;
            superseded.push(entry.id.clone());
        }
    }
    superseded
}

fn new_entry(
    person: &str,
    content: &str,
    source_session_id: &str,
    source_task_id: &str,
    status: PrefStatus,
) -> PrefEntry {
    PrefEntry {
        id: rumi_core::protocol::nid(),
        person: person.to_string(),
        content: content.trim().to_string(),
        ts_ms: rumi_core::protocol::now_ms(),
        source_session_id: source_session_id.trim().to_string(),
        source_task_id: source_task_id.trim().to_string(),
        supersedes: Vec::new(),
        status,
        applies_to: Vec::new(),
    }
}

fn person_path(data: &Path, person: &str) -> PathBuf {
    prefs_dir(data).join(format!("{}.jsonl", sanitize_person(person)))
}

fn prefs_dir(data: &Path) -> PathBuf {
    data.join("prefs")
}

fn sanitize_person(person: &str) -> String {
    let person = person.trim();
    let person = if person.is_empty() { "unknown" } else { person };
    person
        .chars()
        .map(|ch| {
            if ch == '/' || ch == '\\' || ch.is_control() {
                '_'
            } else {
                ch
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_data_dir(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "rumi-prefs-{}-{}",
            name,
            rumi_core::protocol::nid()
        ));
        std::fs::create_dir_all(&root).expect("create temp data dir");
        root
    }

    #[test]
    fn overlong_preference_is_rejected_at_the_boundary() {
        let root = temp_data_dir("cap");
        let at_limit = "很".repeat(MAX_CONTENT_CHARS);
        add_active(&root, "永杰", &at_limit, None, None, &[]).unwrap();
        let over = "很".repeat(MAX_CONTENT_CHARS + 1);
        let error = add_active(&root, "永杰", &over, None, None, &[]).unwrap_err();
        assert!(error.contains("rumi_note"), "{error}");
        let error = append_candidate(&root, "永杰", &over, None, None).unwrap_err();
        assert!(error.contains(&MAX_CONTENT_CHARS.to_string()), "{error}");
        let other_at_limit = "好".repeat(MAX_CONTENT_CHARS);
        assert!(append_candidate(&root, "永杰", &other_at_limit, None, None)
            .unwrap()
            .is_some());
    }

    #[test]
    fn candidate_keeps_only_the_marker_sentence() {
        let marker = "以后都用中文回复";
        let text = format!("先聊别的。{marker}。后面还有一大段背景说明，不该整段变成偏好。");
        assert_eq!(extract_candidate(&text).as_deref(), Some(marker));
        assert_eq!(extract_candidate("没有任何标记的一段话"), None);
        assert_eq!(extract_candidate(""), None);
    }

    #[test]
    fn long_marker_sentence_is_rejected_not_truncated() {
        let root = temp_data_dir("long");
        let text = format!("以后都{}", "很长".repeat(MAX_CONTENT_CHARS));
        let candidate = extract_candidate(&text).expect("marker sentence");
        assert!(candidate.chars().count() > MAX_CONTENT_CHARS);
        assert!(append_candidate(&root, "永杰", &candidate, None, None).is_err());
        assert!(load_person(&root, "永杰").unwrap().is_empty());
    }

    #[test]
    fn legacy_overlong_entry_is_not_injected() {
        let root = temp_data_dir("legacy");
        std::fs::create_dir_all(prefs_dir(&root)).unwrap();
        let entry = PrefEntry {
            id: "old".into(),
            person: "永杰".into(),
            content: "旧".repeat(MAX_CONTENT_CHARS + 50),
            ts_ms: 1,
            status: PrefStatus::Active,
            applies_to: vec!["任务".into()],
            ..Default::default()
        };
        std::fs::write(
            person_path(&root, "永杰"),
            format!("{}\n", serde_json::to_string(&entry).unwrap()),
        )
        .unwrap();
        assert!(select(&root, "永杰", "任务").unwrap().is_empty());
    }

    #[test]
    fn injection_budget_is_bounded() {
        let root = temp_data_dir("budget");
        let content = "常".repeat(MAX_CONTENT_CHARS);
        let mut goal = String::new();
        for index in 0..7 {
            let term = format!("任务{index}");
            add_active(&root, "永杰", &content, None, None, &[term.clone()]).unwrap();
            goal.push_str(&term);
        }
        let selected = select(&root, "永杰", &goal).unwrap();
        let total: usize = selected.iter().map(|entry| entry.content.chars().count()).sum();
        assert_eq!(selected.len(), MAX_INJECTION_CHARS / MAX_CONTENT_CHARS);
        assert!(total <= MAX_INJECTION_CHARS);
    }
}
