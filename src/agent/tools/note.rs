//! `rumi_note`：持久笔记，根固定为 `{data}/notes/`（默认 `~/.rumi/notes/`）。
//!
//! 职责单一：只管笔记（含日记）的写入、修改、列表、读取。
//! - 不做删除、不改名：不能靠本工具删笔记或改笔记名（日期若在文件名里也不会被改掉）。
//! - 不碰其他路径：任意文件读写是工作区 `read`/`write`/`edit` 的职责；本工具的名字不允许含路径分隔符，无法穿越出 notes 根。
//! - 这也是用户要求记下的规则或长期约定的入口；不要写进 rumi_bot 或某个 agent。
//! - 不做任务状态：那是 `rumi_task` 的地盘。
//! 整篇替换用 `write`（同名覆盖）；改一段用 `edit`（`old_text` 必须在文中恰好出现一次，不猜测）。

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

pub struct Note;

const MAX_NAME_BYTES: usize = 120;
const MAX_CONTENT_BYTES: usize = 256 * 1024;
const MAX_READ_BYTES: usize = 1024 * 1024;
const MAX_LIST_ENTRIES: usize = 200;

/// 进程数据目录；hub 未 set 时按 env/HOME 解析（与 task/cron/bot 工具一致）。
fn data_dir() -> PathBuf {
    crate::data_dir()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| crate::cli::data_dir(None))
}

pub(crate) fn notes_dir() -> PathBuf {
    data_dir().join("notes")
}

/// 笔记名规则：字母或数字开头（天然排除 `.` 开头的隐藏文件与 `..`），
/// 其余字符限字母/数字/空格/`.`/`-`/`_`，≤120 字节。不含 `/` 与 `\`，杜绝路径穿越。
pub(crate) fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_alphanumeric()
        && name.len() <= MAX_NAME_BYTES
        && chars.all(|c| c.is_alphanumeric() || matches!(c, ' ' | '.' | '-' | '_'))
}

/// 落盘文件名：不带 `.md` 后缀则补上。
fn file_name(name: &str) -> String {
    if name.ends_with(".md") {
        name.to_string()
    } else {
        format!("{name}.md")
    }
}

fn name_error(name: &str) -> String {
    format!("无效笔记名 {name:?}：需以字母或数字开头，仅含字母/数字/空格/._-，≤{MAX_NAME_BYTES} 字节")
}

/// 写入（同名覆盖）。返回落盘绝对路径。
pub(crate) fn write_note(notes: &Path, name: &str, content: &str) -> Result<PathBuf, String> {
    if !valid_name(name) {
        return Err(name_error(name));
    }
    if content.is_empty() {
        return Err("rumi_note write 需要非空 content；清空或删除笔记请走 shell".into());
    }
    if content.len() > MAX_CONTENT_BYTES {
        return Err(format!(
            "rumi_note content 超过 {MAX_CONTENT_BYTES} 字节，请精简或拆分多篇"
        ));
    }
    std::fs::create_dir_all(notes).map_err(|e| format!("创建笔记目录失败：{e}"))?;
    let path = notes.join(file_name(name));
    std::fs::write(&path, content).map_err(|e| format!("写入笔记失败：{e}"))?;
    Ok(path)
}

pub(crate) fn read_note(notes: &Path, name: &str) -> Result<(PathBuf, String), String> {
    if !valid_name(name) {
        return Err(name_error(name));
    }
    let path = notes.join(file_name(name));
    let meta = std::fs::metadata(&path).map_err(|_| format!("笔记不存在：{}", file_name(name)))?;
    if meta.len() > MAX_READ_BYTES as u64 {
        return Err(format!(
            "笔记超过 {MAX_READ_BYTES} 字节，请用 read 分段读取"
        ));
    }
    let content = std::fs::read_to_string(&path).map_err(|e| format!("读取笔记失败：{e}"))?;
    Ok((path, content))
}

/// 在已有笔记中把恰好出现一次的 `old_text` 换成 `new_text`。找不到或多于一次都报错，不改文件。
pub(crate) fn edit_note(
    notes: &Path,
    name: &str,
    old_text: &str,
    new_text: &str,
) -> Result<(PathBuf, usize), String> {
    if old_text.is_empty() {
        return Err("rumi_note edit 需要非空 old_text，且必须从笔记里原样复制".into());
    }
    let (path, content) = read_note(notes, name)?;
    let next = replace_unique(&content, old_text, new_text)?;
    if next.is_empty() {
        return Err("rumi_note edit 不能把笔记改成空文；本工具不删除笔记".into());
    }
    write_note(notes, name, &next)?;
    Ok((path, next.len()))
}

/// 按字节位置查找所有出现处（含重叠）；必须恰好一次。
fn replace_unique(content: &str, old_text: &str, new_text: &str) -> Result<String, String> {
    let matches = find_starts(content, old_text);
    if matches.is_empty() {
        return Err("原文在笔记中未找到，未改动。请先 get 再复制要改的原文。".into());
    }
    if matches.len() > 1 {
        return Err(format!(
            "原文在笔记中出现 {} 次，无法确定要改哪一处，未改动。请提供更长、只出现一次的原文。",
            matches.len()
        ));
    }
    let at = matches[0];
    let mut next = String::with_capacity(content.len() - old_text.len() + new_text.len());
    next.push_str(&content[..at]);
    next.push_str(new_text);
    next.push_str(&content[at + old_text.len()..]);
    Ok(next)
}

fn find_starts(content: &str, old_text: &str) -> Vec<usize> {
    let mut starts = Vec::new();
    let mut from = 0;
    while from <= content.len() {
        match content[from..].find(old_text) {
            Some(rel) => {
                let at = from + rel;
                starts.push(at);
                let step = old_text.chars().next().map(|c| c.len_utf8()).unwrap_or(1);
                from = at + step;
            }
            None => break,
        }
    }
    starts
}

pub(crate) struct NoteEntry {
    pub name: String,
    pub bytes: u64,
    pub mtime: i64,
}

/// 列全部笔记文件（含非 .md），mtime 新→旧，同秒按名字序；上限 200。
pub(crate) fn list_notes(notes: &Path) -> Result<Vec<NoteEntry>, String> {
    let entries = match std::fs::read_dir(notes) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("读取笔记目录失败：{e}")),
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        out.push(NoteEntry {
            name: entry.file_name().to_string_lossy().into_owned(),
            bytes: meta.len(),
            mtime,
        });
    }
    out.sort_by(|a, b| b.mtime.cmp(&a.mtime).then(a.name.cmp(&b.name)));
    out.truncate(MAX_LIST_ENTRIES);
    Ok(out)
}

/// epoch 秒 → `"YYYY-MM-DD HH:MM"`（UTC，纯整数算法，不加时区依赖）。
fn format_utc(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (h, m) = (rem / 3_600, rem % 3_600 / 60);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mo <= 2 { yoe + era * 400 + 1 } else { yoe + era * 400 };
    format!("{y:04}-{mo:02}-{d:02} {h:02}:{m:02}")
}

impl super::Tool for Note {
    fn name(&self) -> &'static str {
        "rumi_note"
    }

    fn description(&self) -> &'static str {
        "Persistent notes, journals, and long-lived rules, anchored to {data}/notes/ (default ~/.rumi/notes/). Journals are ordinary notes in this same directory; there is no separate diary store. This is the only entry for that kind of record; do not write them into rumi_bot, a writable agent, or the workspace. Name new notes with PARA prefixes (P-/A-/R-/Archive-). Actions: write (create or replace the full markdown by name), edit (replace one exact old_text with new_text; errors if the old text is missing or appears more than once — it does not guess), get (read full text), list (name/bytes/mtime, newest first). It never deletes, never renames (so a date in the filename cannot be changed), never touches paths outside notes/ (use workspace read/write/edit for the repo), and never stores task state (use rumi_task)."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["write", "edit", "list", "get"],
                    "description": "write 新建或整篇覆盖；edit 按原文精确替换一处；get 读全文；list 列目录"
                },
                "name": {
                    "type": "string",
                    "description": "笔记名（字母数字开头，可含空格/._-，≤120 字节；缺 .md 自动补）。edit/get 只改已有笔记，不能改名。"
                },
                "content": {
                    "type": "string",
                    "description": "笔记全文（write 必填，非空，≤256KB；整篇替换=get 后 write 同名）"
                },
                "old_text": {
                    "type": "string",
                    "description": "要替换的原文（edit 必填，非空，须与笔记中一段完全一致，且只出现一次）"
                },
                "new_text": {
                    "type": "string",
                    "description": "替换后的文本（edit 必填；可以较短，但不能让整篇变成空文）"
                }
            },
            "required": ["action"]
        })
    }

    fn call(&self, args: &Value) -> Result<Value, String> {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .ok_or("rumi_note 需要 action：write|edit|list|get")?;
        let notes = notes_dir();
        match action {
            "write" => {
                let name = args
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or("rumi_note write 需要 name")?;
                let content = args
                    .get("content")
                    .and_then(Value::as_str)
                    .ok_or("rumi_note write 需要 content")?;
                let existed = notes.join(file_name(name)).is_file();
                let path = write_note(&notes, name, content)?;
                Ok(json!({
                    "ok": true,
                    "path": crate::short_path(&path),
                    "created": !existed,
                    "bytes": std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0),
                }))
            }
            "edit" => {
                let name = args
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or("rumi_note edit 需要 name")?;
                let old_text = args
                    .get("old_text")
                    .and_then(Value::as_str)
                    .ok_or("rumi_note edit 需要 old_text")?;
                let new_text = args
                    .get("new_text")
                    .and_then(Value::as_str)
                    .ok_or("rumi_note edit 需要 new_text")?;
                let (path, bytes) = edit_note(&notes, name, old_text, new_text)?;
                Ok(json!({
                    "ok": true,
                    "path": crate::short_path(&path),
                    "bytes": bytes,
                    "created": false,
                }))
            }
            "get" => {
                let name = args
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or("rumi_note get 需要 name")?;
                let (path, content) = read_note(&notes, name)?;
                Ok(json!({
                    "name": file_name(name),
                    "path": crate::short_path(&path),
                    "content": content,
                }))
            }
            "list" => {
                let entries = list_notes(&notes)?;
                Ok(json!({
                    "root": crate::short_path(&notes),
                    "count": entries.len(),
                    "notes": entries
                        .iter()
                        .map(|e| json!({
                            "name": e.name,
                            "bytes": e.bytes,
                            "mtime": e.mtime,
                            "mtime_utc": format_utc(e.mtime),
                        }))
                        .collect::<Vec<_>>(),
                }))
            }
            other => Err(format!("未知 rumi_note action：{other}；支持 write|edit|list|get")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::tools::Tool;

    fn temp_notes(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "rumi-note-tool-{tag}-{}",
            rumi_core::protocol::nid()
        ));
        std::fs::create_dir_all(&root).expect("create temp notes dir");
        root
    }

    #[test]
    fn write_get_roundtrip_appends_md() {
        let notes = temp_notes("roundtrip");
        let path = write_note(&notes, "decision-log", "first line\n").unwrap();
        assert_eq!(path.file_name().unwrap().to_string_lossy(), "decision-log.md");
        let (got_path, content) = read_note(&notes, "decision-log").unwrap();
        assert_eq!(got_path, path);
        assert_eq!(content, "first line\n");
        // 带 .md 传入不重复追加
        write_note(&notes, "decision-log.md", "second\n").unwrap();
        assert_eq!(read_note(&notes, "decision-log").unwrap().1, "second\n");
    }

    #[test]
    fn write_rejects_bad_names_and_content() {
        let notes = temp_notes("reject");
        for bad in [
            "",
            ".hidden",
            "..",
            "../escape",
            "a/b",
            "a\\b",
            "tab\tname",
            &"x".repeat(121),
        ] {
            assert!(!valid_name(bad), "{bad:?} should be invalid");
            assert!(write_note(&notes, bad, "x").is_err(), "{bad:?}");
            assert!(read_note(&notes, bad).is_err(), "{bad:?}");
        }
        assert!(write_note(&notes, "ok-name", "").is_err());
        assert!(write_note(&notes, "big", &"y".repeat(MAX_CONTENT_BYTES + 1)).is_err());
    }

    #[test]
    fn list_sorted_capped_and_missing_dir_is_empty() {
        let missing = temp_notes("missing").join("nope");
        assert_eq!(list_notes(&missing).unwrap().len(), 0);

        let notes = temp_notes("list");
        write_note(&notes, "alpha", "a").unwrap();
        write_note(&notes, "beta", "bb").unwrap();
        write_note(&notes, "gamma.md", "ccc").unwrap();
        std::fs::create_dir_all(notes.join("subdir")).unwrap();
        let entries = list_notes(&notes).unwrap();
        let names: Vec<_> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["alpha.md", "beta.md", "gamma.md"]); // 同秒 tie 按名字序，目录不进列表
        assert_eq!(entries[2].bytes, 3);
    }

    #[test]
    fn get_missing_note_reports_name() {
        let notes = temp_notes("absent");
        let err = read_note(&notes, "not-there").unwrap_err();
        assert!(err.contains("not-there.md"), "{err}");
    }

    #[test]
    fn call_dispatches_actions_and_validates_args() {
        let note = Note;
        assert!(note.call(&json!({})).is_err());
        assert!(note.call(&json!({"action": "fictional"})).is_err());
        assert!(note.call(&json!({"action": "write", "name": "x"})).is_err());
        assert!(note.call(&json!({"action": "get"})).is_err());
        let listed = note.call(&json!({"action": "list"})).unwrap();
        assert!(listed["root"].is_string());
        assert!(listed["notes"].is_array());
    }

    #[test]
    fn edit_replaces_unique_and_rejects_ambiguous_or_missing() {
        let notes = temp_notes("edit");
        write_note(&notes, "journal", "alpha\nbeta\nalpha-end\n").unwrap();
        let (path, bytes) = edit_note(&notes, "journal", "beta", "BETA").unwrap();
        assert_eq!(path.file_name().unwrap().to_string_lossy(), "journal.md");
        assert_eq!(read_note(&notes, "journal").unwrap().1, "alpha\nBETA\nalpha-end\n");
        assert_eq!(bytes, "alpha\nBETA\nalpha-end\n".len());

        let missing = edit_note(&notes, "journal", "no-such", "x").unwrap_err();
        assert!(missing.contains("未找到"), "{missing}");
        let twice = edit_note(&notes, "journal", "alpha", "A").unwrap_err();
        assert!(twice.contains("2 次"), "{twice}");
        assert_eq!(read_note(&notes, "journal").unwrap().1, "alpha\nBETA\nalpha-end\n");

        let empty = edit_note(&notes, "journal", "alpha\nBETA\nalpha-end\n", "").unwrap_err();
        assert!(empty.contains("不能把笔记改成空文"), "{empty}");
        let absent = edit_note(&notes, "missing", "x", "y").unwrap_err();
        assert!(absent.contains("不存在"), "{absent}");
    }

    #[test]
    fn utc_format_known_values() {
        assert_eq!(format_utc(0), "1970-01-01 00:00");
        assert_eq!(format_utc(86_399), "1970-01-01 23:59");
        assert_eq!(format_utc(1_700_000_000), "2023-11-14 22:13");
        assert_eq!(format_utc(-86_400), "1969-12-31 00:00");
    }
}
