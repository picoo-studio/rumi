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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct InjectedPref {
    pub id: String,
    pub content: String,
}

pub(crate) fn select(data: &Path, person: &str, goal: &str) -> Result<Vec<InjectedPref>, String> {
    let goal = goal.to_lowercase();
    Ok(load_person(data, person)?
        .into_iter()
        .filter(|entry| {
            entry.person == person
                && entry.status == PrefStatus::Active
                && !entry.id.trim().is_empty()
                && !entry.content.trim().is_empty()
                && !looks_sensitive(&entry.content)
                && entry.applies_to.iter().any(|term| {
                    let term = term.trim().to_lowercase();
                    !term.is_empty() && goal.contains(&term)
                })
        })
        .map(|entry| InjectedPref {
            id: entry.id,
            content: entry.content,
        })
        .collect())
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

pub fn extract_candidate(text: &str) -> Option<String> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let markers = ["以后都", "不要再", "我定", "改成"];
    if markers.iter().any(|marker| text.contains(marker)) {
        return Some(text.to_string());
    }
    None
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

pub fn candidate_binding(record: &crate::jobs::task::TaskRecord) -> Option<CandidateBinding> {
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
        item.person = person.to_string();
        if item.id.trim().is_empty() {
            item.id = crate::protocol::nid();
        }
        if item.ts_ms == 0 {
            item.ts_ms = crate::protocol::now_ms();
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
        id: crate::protocol::nid(),
        person: person.to_string(),
        content: content.trim().to_string(),
        ts_ms: crate::protocol::now_ms(),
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

    fn temp() -> PathBuf {
        std::env::temp_dir().join(format!("rumi-prefs-{}", crate::protocol::nid()))
    }

    #[test]
    fn detect_candidate_and_filter_secret() {
        assert!(extract_candidate("以后都用中文提交").is_some());
        assert!(extract_candidate("这只是普通问候").is_none());
        assert!(looks_sensitive("以后都用这个 token=abc"));
        assert!(!looks_sensitive("以后都用中文输出"));
    }

    #[test]
    fn activate_supersedes_old_active_entries() {
        let data = temp();
        std::fs::create_dir_all(&data).unwrap();
        let first = add_active(&data, "fiction-user", "以后都用中文", None, None, &[]).unwrap();
        let candidate = append_candidate(
            &data,
            "fiction-user",
            "不要再自动重启",
            Some("s1"),
            Some("t1"),
        )
        .unwrap()
        .unwrap();
        let active = activate_candidate(&data, "fiction-user", &candidate.id).unwrap();
        let entries = load_person(&data, "fiction-user").unwrap();
        let old = entries.iter().find(|entry| entry.id == first.id).unwrap();
        assert_eq!(old.status, PrefStatus::Superseded);
        assert_eq!(active.status, PrefStatus::Active);
        assert!(active.supersedes.contains(&first.id));
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn preference_injection_selects_only_active_matching_owner_entries() {
        let data = temp();
        let scoped = |id: &str, content: &str, status, terms: &[&str]| PrefEntry {
            id: id.into(),
            person: "fiction-pilot".into(),
            content: content.into(),
            status,
            applies_to: terms.iter().map(|term| (*term).into()).collect(),
            ..Default::default()
        };
        save_person(
            &data,
            "fiction-pilot",
            &[
                scoped(
                    "build",
                    "先验证再交付",
                    PrefStatus::Active,
                    &["星砂", "Astrolabe"],
                ),
                scoped("display", "使用柔和色彩", PrefStatus::Active, &["月影界面"]),
                scoped("candidate", "待确认规则", PrefStatus::Candidate, &["星砂"]),
                scoped("old", "失效规则", PrefStatus::Superseded, &["星砂"]),
                scoped("unscoped", "旧档案", PrefStatus::Active, &[]),
                scoped("empty", "空范围", PrefStatus::Active, &["  "]),
                scoped(
                    "sensitive",
                    "password=fiction",
                    PrefStatus::Active,
                    &["星砂"],
                ),
                PrefEntry {
                    person: "fiction-other".into(),
                    ..scoped("other", "其他人规则", PrefStatus::Active, &["星砂"])
                },
            ],
        )
        .unwrap();
        for goal in ["修复星砂引擎", "repair ASTROLABE"] {
            let selected = select(&data, "fiction-pilot", goal).unwrap();
            assert_eq!(selected.len(), 1);
            assert_eq!(selected[0].id, "build");
        }
        assert_eq!(
            select(&data, "fiction-pilot", "调整月影界面").unwrap()[0].id,
            "display"
        );
        assert!(select(&data, "fiction-pilot", "无关任务")
            .unwrap()
            .is_empty());
        assert!(select(&data, "fiction-stranger", "星砂")
            .unwrap()
            .is_empty());
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn preference_injection_scoped_updates_preserve_other_scopes() {
        let data = temp();
        let scope = vec!["星砂".into(), "Moon".into()];
        let first =
            add_active(&data, "fiction-pilot", "旧规则", None, None, &scope).unwrap();
        let ui = add_active(
            &data,
            "fiction-pilot",
            "展示规则",
            None,
            None,
            &["月影".into()],
        )
        .unwrap();
        let new = add_active(
            &data,
            "fiction-pilot",
            "新规则",
            None,
            None,
            &[" moon ".into(), "星砂".into(), "星砂".into()],
        )
        .unwrap();
        assert_eq!(new.supersedes, vec![first.id]);
        assert_eq!(
            select(&data, "fiction-pilot", "Moon").unwrap()[0].id,
            new.id
        );
        assert_eq!(select(&data, "fiction-pilot", "月影").unwrap()[0].id, ui.id);
        let candidate = append_candidate(&data, "fiction-pilot", "以后都简短", None, None)
            .unwrap()
            .unwrap();
        activate_candidate(&data, "fiction-pilot", &candidate.id).unwrap();
        assert_eq!(
            select(&data, "fiction-pilot", "Moon").unwrap()[0].id,
            new.id
        );
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn preference_injection_legacy_archive_and_read_errors_are_explicit() {
        let data = temp();
        std::fs::create_dir_all(prefs_dir(&data)).unwrap();
        std::fs::write(
            person_path(&data, "fiction-pilot"),
            r#"{"id":"legacy","content":"旧偏好","status":"active"}"#,
        )
        .unwrap();
        assert!(select(&data, "fiction-pilot", "旧偏好").unwrap().is_empty());
        std::fs::write(person_path(&data, "fiction-pilot"), "broken").unwrap();
        assert!(select(&data, "fiction-pilot", "星砂")
            .unwrap_err()
            .contains("偏好文件损坏"));
        std::fs::remove_dir_all(data).unwrap();
    }
}
