//! `rumi_note`：持久笔记，根固定为 `{data}/notes/`（默认 `~/.rumi/notes/`）。
//!
//! 职责单一：只管笔记（含日记）的写入、修改、改名、合并、删除、列表、读取。
//! - 不碰其他路径：任意文件读写是工作区 `read`/`write`/`edit` 的职责；本工具的名字不允许含路径分隔符，无法穿越出 notes 根。
//! - 这也是用户要求记下的规则或长期约定的入口；不要写进 rumi_bot 或某个 agent。
//! - 可复用的知识一律进这里：bot 短身份文本有上限，超长拒写只会提示改用本工具。
//! - 不做任务状态：那是 `rumi_task` 的地盘。
//! `write` 新建或整篇覆盖；`edit` 按原文精确替换一处；`rename` 整理名字；`merge` 多篇合成一篇；`delete` 删除不要的笔记；`get` 读全文；`list` 列目录。
//! `rename`/`merge` 会同步其他笔记里对旧名的引用；`delete` 只列出仍引用它的笔记，不自动改。

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::agent::rule_notes;

pub struct Note;

const MAX_NAME_BYTES: usize = 120;
/// 单篇硬上限：notes 是注入与召回层，不是存储层；大块文本放工作区文件。
const MAX_CONTENT_BYTES: usize = 32 * 1024;
/// 软告警阈值：写入照常成功，只在结果里提示拆分。
const WARN_CONTENT_BYTES: usize = 8 * 1024;
const MAX_READ_BYTES: usize = 128 * 1024;
const MAX_LIST_ENTRIES: usize = 200;
/// 篇数硬上限：达到后只允许覆盖已有笔记，不阻断改名与合并的内部写入。
const MAX_NOTES: usize = 500;
/// R- 规则笔记正文的软阈值：与 P- 同为 8KB；开场只注入 summary 行，正文在 `get` 时才进上下文。
const WARN_RULE_BYTES: usize = 8 * 1024;
/// P- 项目笔记的软阈值：与通用阈值同为 8KB，超线只报 P- 一条；先删冗余，再按概念拆篇。
const WARN_PROJECT_BYTES: usize = 8 * 1024;
/// 目录总量软预算。
const WARN_DIR_BYTES: u64 = 4 * 1024 * 1024;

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
    format!(
        "无效笔记名 {name:?}：需以字母或数字开头，仅含字母/数字/空格/._-，≤{MAX_NAME_BYTES} 字节"
    )
}

/// 写入（同名覆盖）。返回落盘绝对路径。
pub(crate) fn write_note(notes: &Path, name: &str, content: &str) -> Result<PathBuf, String> {
    if !valid_name(name) {
        return Err(name_error(name));
    }
    if content.is_empty() {
        return Err("rumi_note write 需要非空 content；删除笔记请用 delete".into());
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

struct NotesStats {
    count: usize,
    bytes: u64,
}

/// 目录统计；目录不存在按全零计。
fn notes_stats(notes: &Path) -> NotesStats {
    let mut stats = NotesStats { count: 0, bytes: 0 };
    let Ok(entries) = std::fs::read_dir(notes) else {
        return stats;
    };
    for entry in entries.flatten() {
        if is_junk_file(&entry.file_name().to_string_lossy()) {
            continue;
        }
        // 跟随软链接：notes 目录里指向仓库文件的链接也要能列出、能看
        let Ok(meta) = std::fs::metadata(entry.path()) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        stats.count += 1;
        stats.bytes += meta.len();
    }
    stats
}

/// 目录里的系统垃圾：`.DS_Store`、`._*`（AppleDouble）、`Thumbs.db`、`desktop.ini`。
/// 笔记名不许以 `.` 开头（见 `valid_name`），所以点开头的一律是外部工具留下的。
/// 只影响列出与统计：不删文件、不参与引用扫描；`rumi_note` 也永远写不出这种名字。
fn is_junk_file(name: &str) -> bool {
    name.starts_with('.')
        || name.eq_ignore_ascii_case("Thumbs.db")
        || name.eq_ignore_ascii_case("desktop.ini")
}

/// `R-` 前缀（PARA 规则层），用于规则笔记的额外提示。
fn is_rule_name(file: &str) -> bool {
    let bytes = file.as_bytes();
    bytes.len() > 2 && matches!(bytes[0], b'R' | b'r') && bytes[1] == b'-'
}

/// `P-` 前缀（PARA 项目层），用于项目笔记的更紧提示。
fn is_project_name(file: &str) -> bool {
    let bytes = file.as_bytes();
    bytes.len() > 2 && matches!(bytes[0], b'P' | b'p') && bytes[1] == b'-'
}

/// 写入成功后的软提示：只提示，不阻断写入。
fn write_warnings(notes: &Path, name: &str, bytes: usize) -> Vec<String> {
    let mut warns = Vec::new();
    let file = file_name(name);
    if is_project_name(&file) {
        if bytes > WARN_PROJECT_BYTES {
            warns.push(format!(
                "P- 项目笔记已 {bytes} 字节，超过 8KB（{WARN_PROJECT_BYTES} 字节）；先删冗余，把独立议题拆成自己的 P- 篇，禁开「<名>-续」"
            ));
        }
    } else if is_rule_name(&file) {
        if bytes > WARN_RULE_BYTES {
            warns.push(format!(
                "R- 规则笔记已 {bytes} 字节，超过建议上限 {WARN_RULE_BYTES} 字节；开场只注入 summary 行，正文先删冗余、再按概念拆成独立篇，禁开「<名>-续」"
            ));
        }
    } else if bytes > WARN_CONTENT_BYTES {
        warns.push(format!(
            "已 {bytes} 字节，超过建议上限 {WARN_CONTENT_BYTES} 字节；notes 是召回层，大块文本请放工作区文件"
        ));
    }
    let stats = notes_stats(notes);
    if is_rule_name(&file) {
        if !crate::agent::rule_notes::has_summary(
            &std::fs::read_to_string(notes.join(&file)).unwrap_or_default(),
        ) {
            warns.push(
                "这篇 R- 没写 summary，开场不会注入；若它是规则就补 summary，纯概念词条可不管"
                    .to_string(),
            );
        }
        // 篇数不是判据：纯概念词条不写 summary 就不占预算，只有摘要总量会顶开场。
        let omitted = crate::agent::rule_notes::preamble_omitted(
            notes,
            usize::try_from(crate::agent::local_model::DEFAULT_RULE_NOTES_PREAMBLE_MAX_CHARS)
                .unwrap_or(usize::MAX),
        );
        if omitted > 0 {
            warns.push(format!(
                "开场规则摘要已超 {} 字预算，{omitted} 条不进开场；请精简 summary，或让纯概念词条不写 summary",
                crate::agent::local_model::DEFAULT_RULE_NOTES_PREAMBLE_MAX_CHARS
            ));
        }
    }
    if stats.bytes > WARN_DIR_BYTES {
        warns.push(format!(
            "notes 目录已 {} 字节，超过软预算 {WARN_DIR_BYTES} 字节；请归档或外迁大文件",
            stats.bytes
        ));
    }
    warns
}

/// 把软提示挂到结果里；没有提示就不加字段。
fn attach_warnings(out: &mut Value, notes: &Path, name: &str, bytes: usize) {
    let warns = write_warnings(notes, name, bytes);
    if !warns.is_empty() {
        out["warn"] = json!(warns.join("；"));
    }
}

pub(crate) fn read_note(notes: &Path, name: &str) -> Result<(PathBuf, String), String> {
    if !valid_name(name) {
        return Err(name_error(name));
    }
    let path = notes.join(file_name(name));
    let meta = std::fs::metadata(&path).map_err(|_| format!("笔记不存在：{}", file_name(name)))?;
    if meta.len() > MAX_READ_BYTES as u64 {
        return Err(format!(
            "笔记超过 {MAX_READ_BYTES} 字节；写入上限是 {MAX_CONTENT_BYTES} 字节，正常写入不会到这个大小，请检查是否被外部工具写入"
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
        return Err("rumi_note edit 不能把笔记改成空文；删除笔记请用 delete".into());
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

fn stem(name: &str) -> &str {
    name.strip_suffix(".md").unwrap_or(name)
}

fn same_note_name(left: &str, right: &str) -> bool {
    stem(&file_name(left)) == stem(&file_name(right))
}

fn existing_note(notes: &Path, name: &str) -> Result<PathBuf, String> {
    if !valid_name(name) {
        return Err(name_error(name));
    }
    let path = notes.join(file_name(name));
    let meta = std::fs::metadata(&path).map_err(|_| format!("笔记不存在：{}", file_name(name)))?;
    if !meta.is_file() {
        return Err(format!("笔记不存在：{}", file_name(name)));
    }
    Ok(path)
}

/// 改名。目标已存在则报错，不覆盖。随后同步其他笔记里的引用。
pub(crate) fn rename_note(
    notes: &Path,
    name: &str,
    new_name: &str,
) -> Result<(PathBuf, PathBuf, Vec<String>), String> {
    if !valid_name(new_name) {
        return Err(name_error(new_name));
    }
    let from = existing_note(notes, name)?;
    let to = notes.join(file_name(new_name));
    if same_note_name(name, new_name) {
        return Err("新旧名字相同，未改名".into());
    }
    if to.exists() {
        return Err(format!("目标笔记已存在：{}，未改名", file_name(new_name)));
    }
    let old_stem = stem(&file_name(name)).to_string();
    let new_stem = stem(&file_name(new_name)).to_string();
    let planned = plan_ref_updates(notes, &[old_stem.clone()], &new_stem, &[file_name(name)])?;
    let original = std::fs::read(&from).map_err(|e| format!("改名失败：{e}"))?;
    let mut snapshots: Vec<(PathBuf, Option<Vec<u8>>)> = Vec::new();
    for (path, _) in &planned {
        snapshot_push(&mut snapshots, path);
    }

    if let Err(error) = (|| -> Result<(), String> {
        std::fs::rename(&from, &to).map_err(|e| format!("改名失败：{e}"))?;
        let body = std::fs::read_to_string(&to).map_err(|e| format!("改名失败：{e}"))?;
        let rewritten = rewrite_refs(&body, &old_stem, &new_stem);
        if rewritten != body {
            write_note(notes, &file_name(new_name), &rewritten)?;
        }
        for (path, body) in &planned {
            let note_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| format!("无法更新引用：{}", path.display()))?;
            write_note(notes, note_name, body)?;
        }
        Ok(())
    })() {
        restore_snapshots(&snapshots);
        if to.exists() {
            let _ = std::fs::remove_file(&to);
        }
        let _ = std::fs::write(&from, &original);
        return Err(error);
    }

    let mut updated: Vec<String> = planned
        .iter()
        .filter_map(|(path, _)| path.file_name()?.to_str().map(str::to_string))
        .collect();
    let original_text = String::from_utf8_lossy(&original);
    if rewrite_refs(&original_text, &old_stem, &new_stem) != original_text {
        updated.insert(0, file_name(new_name));
    }
    Ok((from, to, updated))
}

/// 删除已有笔记。若其他笔记仍引用它，只列出，不自动改。
pub(crate) fn delete_note(notes: &Path, name: &str) -> Result<(PathBuf, Vec<String>), String> {
    let path = existing_note(notes, name)?;
    let referenced_by = find_refs(notes, stem(&file_name(name)), &[file_name(name)]);
    std::fs::remove_file(&path).map_err(|e| format!("删除笔记失败：{e}"))?;
    Ok((path, referenced_by))
}

/// 把多篇源笔记合并为 `target` 的全文（由调用方写好）。成功后删除各源；`target` 可以是其中一个源。
/// 先写目标、再同步引用、最后删源；任一步失败则尽量把已改文件恢复原状。
pub(crate) fn merge_notes(
    notes: &Path,
    sources: &[String],
    target: &str,
    content: &str,
) -> Result<(PathBuf, Vec<String>, Vec<String>), String> {
    if sources.is_empty() {
        return Err("rumi_note merge 需要至少一个源笔记名".into());
    }
    if !valid_name(target) {
        return Err(name_error(target));
    }
    if content.is_empty() {
        return Err("rumi_note merge 需要非空 content".into());
    }
    let mut source_files: Vec<String> = Vec::new();
    for source in sources {
        let path = existing_note(notes, source)?;
        let file = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| format!("笔记不存在：{}", file_name(source)))?
            .to_string();
        if !source_files.iter().any(|existing| existing == &file) {
            source_files.push(file);
        }
    }
    let target_file = file_name(target);
    let target_is_source = source_files.iter().any(|file| file == &target_file);
    let target_path = notes.join(&target_file);
    if target_path.exists() && !target_is_source {
        return Err(format!(
            "目标笔记已存在：{target_file}，且不是源笔记之一，未合并，以免覆盖"
        ));
    }

    let old_stems: Vec<String> = source_files
        .iter()
        .map(|file| stem(file).to_string())
        .filter(|item| item != stem(&target_file))
        .collect();
    let deleted: Vec<String> = source_files
        .iter()
        .filter(|file| *file != &target_file)
        .cloned()
        .collect();
    let mut skip = source_files.clone();
    if !skip.iter().any(|file| file == &target_file) {
        skip.push(target_file.clone());
    }
    let rewritten = rewrite_many(content, &old_stems, stem(&target_file));
    let planned_refs = plan_ref_updates(notes, &old_stems, stem(&target_file), &skip)?;

    let mut snapshots: Vec<(PathBuf, Option<Vec<u8>>)> = Vec::new();
    snapshot_push(&mut snapshots, &target_path);
    for (path, _) in &planned_refs {
        snapshot_push(&mut snapshots, path);
    }
    for file in &deleted {
        snapshot_push(&mut snapshots, &notes.join(file));
    }

    if let Err(error) = (|| -> Result<(), String> {
        write_note(notes, &target_file, &rewritten)?;
        for (path, body) in &planned_refs {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| format!("无法更新引用：{}", path.display()))?;
            write_note(notes, name, body)?;
        }
        for file in &deleted {
            let path = notes.join(file);
            std::fs::remove_file(&path).map_err(|e| format!("删除源笔记 {file} 失败：{e}"))?;
        }
        Ok(())
    })() {
        restore_snapshots(&snapshots);
        return Err(error);
    }

    let updated: Vec<String> = planned_refs
        .iter()
        .filter_map(|(path, _)| path.file_name()?.to_str().map(str::to_string))
        .collect();
    Ok((target_path, deleted, updated))
}

fn snapshot_push(snaps: &mut Vec<(PathBuf, Option<Vec<u8>>)>, path: &Path) {
    if snaps.iter().any(|(existing, _)| existing == path) {
        return;
    }
    let previous = std::fs::read(path).ok();
    snaps.push((path.to_path_buf(), previous));
}

fn restore_snapshots(snaps: &[(PathBuf, Option<Vec<u8>>)]) {
    for (path, previous) in snaps.iter().rev() {
        match previous {
            Some(bytes) => {
                let _ = std::fs::write(path, bytes);
            }
            None => {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

fn plan_ref_updates(
    notes: &Path,
    old_stems: &[String],
    new_stem: &str,
    skip: &[String],
) -> Result<Vec<(PathBuf, String)>, String> {
    if old_stems.is_empty() {
        return Ok(Vec::new());
    }
    let mut planned = Vec::new();
    for entry in list_notes(notes)? {
        if skip.iter().any(|file| file == &entry.name) {
            continue;
        }
        if entry.bytes > MAX_READ_BYTES as u64 {
            continue;
        }
        let path = notes.join(&entry.name);
        let Ok(body) = std::fs::read_to_string(&path) else {
            continue;
        };
        let next = rewrite_many(&body, old_stems, new_stem);
        if next != body {
            planned.push((path, next));
        }
    }
    Ok(planned)
}

fn find_refs(notes: &Path, stem: &str, skip: &[String]) -> Vec<String> {
    let mut found = Vec::new();
    let Ok(entries) = list_notes(notes) else {
        return found;
    };
    for entry in entries {
        if skip.iter().any(|file| file == &entry.name) {
            continue;
        }
        if entry.bytes > MAX_READ_BYTES as u64 {
            continue;
        }
        let path = notes.join(&entry.name);
        let Ok(body) = std::fs::read_to_string(&path) else {
            continue;
        };
        if mentions_note(&body, stem) {
            found.push(entry.name);
        }
    }
    found
}

fn rewrite_many(content: &str, old_stems: &[String], new_stem: &str) -> String {
    let mut stems: Vec<&str> = old_stems
        .iter()
        .map(String::as_str)
        .filter(|stem| *stem != new_stem)
        .collect();
    stems.sort_by(|a, b| b.len().cmp(&a.len()));
    stems.dedup();
    let mut text = content.to_string();
    for old in stems {
        text = rewrite_refs(&text, old, new_stem);
    }
    text
}

fn mentions_note(content: &str, stem: &str) -> bool {
    rewrite_refs(content, stem, "\u{10FFFF}") != content
}

fn rewrite_refs(content: &str, old_stem: &str, new_stem: &str) -> String {
    if old_stem.is_empty() || old_stem == new_stem {
        return content.to_string();
    }
    let old_file = format!("{old_stem}.md");
    let new_file = format!("{new_stem}.md");
    let patterns = [
        (format!("[[{old_file}]]"), format!("[[{new_file}]]")),
        (format!("[[{old_stem}]]"), format!("[[{new_stem}]]")),
        (format!("note:{old_file}"), format!("note:{new_file}")),
        (format!("note:{old_stem}"), format!("note:{new_stem}")),
        (format!("`{old_file}`"), format!("`{new_file}`")),
        (format!("`{old_stem}`"), format!("`{new_stem}`")),
    ];
    let mut text = content.to_string();
    for (needle, replacement) in patterns {
        text = replace_token(&text, &needle, &replacement);
    }
    text = replace_token(
        &text,
        &format!("notes/{old_file}"),
        &format!("notes/{new_file}"),
    );
    let old_enc = percent_encode(&old_file);
    let new_enc = percent_encode(&new_file);
    if old_enc != old_file {
        text = replace_token(
            &text,
            &format!("notes/{old_enc}"),
            &format!("notes/{new_enc}"),
        );
    }
    text = replace_bounded(&text, &old_file, &new_file);
    text = replace_bounded(&text, old_stem, new_stem);
    text
}

fn percent_encode(name: &str) -> String {
    let mut out = String::new();
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn is_name_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '.' | '-' | '_')
}

/// 裸名字匹配用：空格也算名字字符，避免把「更长名字的前缀」改掉
/// （笔记名允许含空格，如 `old-name extra`）。
fn is_name_char_including_space(c: char) -> bool {
    is_name_char(c) || c == ' '
}

/// 裸名字替换：空格算名字字符（保守）。
fn replace_bounded(content: &str, needle: &str, replacement: &str) -> String {
    replace_bounded_by(content, needle, replacement, is_name_char_including_space)
}

/// 显式引用替换：`[[name]]`、`note:name`、`` `name.md` ``、`notes/name.md` 里名字本身
/// 已由分隔符定界，空格即引用结束——否则「见 note:x 与 …」这类行内引用永远改不到。
fn replace_token(content: &str, needle: &str, replacement: &str) -> String {
    replace_bounded_by(content, needle, replacement, is_name_char)
}

fn replace_bounded_by(
    content: &str,
    needle: &str,
    replacement: &str,
    name_char: fn(char) -> bool,
) -> String {
    if needle.is_empty() || needle == replacement {
        return content.to_string();
    }
    let mut out = String::new();
    let mut from = 0;
    while from <= content.len() {
        match content[from..].find(needle) {
            Some(rel) => {
                let at = from + rel;
                let end = at + needle.len();
                let start_ok = at == 0
                    || content[..at]
                        .chars()
                        .next_back()
                        .is_some_and(|c| !name_char(c));
                let end_ok = end == content.len()
                    || content[end..].chars().next().is_some_and(|c| !name_char(c));
                if start_ok && end_ok {
                    out.push_str(&content[from..at]);
                    out.push_str(replacement);
                    from = end;
                } else {
                    let step = content[at..]
                        .chars()
                        .next()
                        .map(|c| c.len_utf8())
                        .unwrap_or(1);
                    out.push_str(&content[from..at + step]);
                    from = at + step;
                }
            }
            None => {
                out.push_str(&content[from..]);
                break;
            }
        }
    }
    out
}

pub(crate) struct NoteEntry {
    pub name: String,
    pub bytes: u64,
    pub mtime: i64,
    /// frontmatter 的 `priority:`，缺省 0；只有 R- 规则参与按权重排序。
    pub priority: i64,
}

/// 列表顺序：R- 规则在前、按 `priority:` 高→低、同权按名；其余按 mtime 新→旧、同名序。
///
/// 规则不按时间排：改一个字就整列翻页，看不出哪条更要紧。`priority` 缺省 0 的规则
/// （纯概念词条）落在有权的规则之后，组内按名字稳定排列。
pub(crate) fn order_notes(left: (&str, i64, i64), right: (&str, i64, i64)) -> std::cmp::Ordering {
    let (left_stem, left_priority, left_mtime) = left;
    let (right_stem, right_priority, right_mtime) = right;
    let left_rule = rule_notes::is_rule_note(left_stem);
    let right_rule = rule_notes::is_rule_note(right_stem);
    right_rule
        .cmp(&left_rule)
        .then_with(|| {
            if left_rule {
                right_priority.cmp(&left_priority)
            } else {
                right_mtime.cmp(&left_mtime)
            }
        })
        .then_with(|| left_stem.cmp(right_stem))
}

/// 读 frontmatter 的 `priority:`：认不出（无 frontmatter、写坏、文件读不了）一律 0，
/// 排序退化回名字序，不因为坏字段把条目藏起来。
fn note_priority(path: &Path) -> i64 {
    let Ok(content) = std::fs::read_to_string(path) else {
        return 0;
    };
    let (fields, _body) = rule_notes::split_frontmatter(&content);
    rule_notes::priority_of(&fields)
}

/// 列全部笔记文件（含非 .md），顺序见 [`order_notes`]；上限 200。
pub(crate) fn list_notes(notes: &Path) -> Result<Vec<NoteEntry>, String> {
    Ok(list_notes_with_total(notes)?.0)
}

/// 是否为归档笔记（与 TUI `note_group` 口径一致：前缀 `Archive-`，大小写不敏感）。
fn is_archived_name(name: &str) -> bool {
    match stem(name).split_once('-') {
        Some((head, rest)) => !rest.is_empty() && head.eq_ignore_ascii_case("Archive"),
        None => false,
    }
}

/// 同 `list_notes`，另给出截断前的总篇数，便于区分「只有这些」与「被截断」。
pub(crate) fn list_notes_with_total(notes: &Path) -> Result<(Vec<NoteEntry>, usize), String> {
    list_notes_filtered(notes, true)
}

fn list_notes_filtered(
    notes: &Path,
    include_archived: bool,
) -> Result<(Vec<NoteEntry>, usize), String> {
    let entries = match std::fs::read_dir(notes) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Vec::new(), 0)),
        Err(e) => return Err(format!("读取笔记目录失败：{e}")),
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_junk_file(&name) {
            continue;
        }
        // 跟随软链接：notes 目录里指向仓库文件的链接也要能列出、能看
        let Ok(meta) = std::fs::metadata(entry.path()) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        if !include_archived && is_archived_name(&name) {
            continue;
        }
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let priority = if rule_notes::is_rule_note(rule_notes::note_stem(&name)) {
            note_priority(&entry.path())
        } else {
            0
        };
        out.push(NoteEntry {
            name,
            bytes: meta.len(),
            mtime,
            priority,
        });
    }
    out.sort_by(|a, b| {
        order_notes(
            (rule_notes::note_stem(&a.name), a.priority, a.mtime),
            (rule_notes::note_stem(&b.name), b.priority, b.mtime),
        )
    });
    let total = out.len();
    out.truncate(MAX_LIST_ENTRIES);
    Ok((out, total))
}

/// `rumi_note list` 的返回体：默认过滤 `Archive-*`，归档仅在 TUI 笔记页分类视图查看。
fn list_action_in(notes: &Path) -> Result<Value, String> {
    let (entries, total) = list_notes_filtered(notes, false)?;
    let mut out = json!({
        "root": crate::short_path(notes),
        "count": entries.len(),
        "total": total,
        "notes": entries
            .iter()
            .map(|e| json!({
                "name": e.name,
                "bytes": e.bytes,
                "mtime": e.mtime,
                "mtime_utc": format_utc(e.mtime),
                "priority": e.priority,
            }))
            .collect::<Vec<_>>(),
    });
    if total > entries.len() {
        out["warn"] = json!(format!(
            "目录共 {total} 篇，只返回前 {MAX_LIST_ENTRIES} 篇（R- 按权重在前）；请归档或清理旧笔记"
        ));
    }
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
    let y = if mo <= 2 {
        yoe + era * 400 + 1
    } else {
        yoe + era * 400
    };
    format!("{y:04}-{mo:02}-{d:02} {h:02}:{m:02}")
}

fn parse_sources(value: Option<&Value>) -> Result<Vec<String>, String> {
    let Some(value) = value else {
        return Err("rumi_note merge 需要 sources".into());
    };
    let Some(items) = value.as_array() else {
        return Err("rumi_note merge 的 sources 须是笔记名数组".into());
    };
    let mut sources = Vec::new();
    for item in items {
        let Some(name) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            return Err("rumi_note merge 的 sources 须是笔记名数组".into());
        };
        sources.push(name.to_string());
    }
    if sources.is_empty() {
        return Err("rumi_note merge 需要至少一个源笔记名".into());
    }
    Ok(sources)
}

/// 笔记改名/合并后把任务卡上指向旧名的 note 链接改到新名；失败不打断改名本身。
fn sync_task_links(old: &str, new: &str) -> usize {
    let Some(data) = crate::data_dir() else {
        return 0;
    };
    crate::dispatch_log::task::rewrite_note_links(data, old, new)
}

impl super::Tool for Note {
    fn name(&self) -> &'static str {
        "rumi_note"
    }

    fn description(&self) -> &'static str {
        "持久笔记、日记与长期规则的唯一入口，落在 {data}/notes/（默认 ~/.rumi/notes/）；日记就是同目录下的普通笔记，没有独立存储。写前定长：P-、R- 与其他都 ≤8KB，到线不是拆「-续」，而是按序三步：删冗余 → 重组 → 按概念拆成各自的篇（名字只能带汉字/字母/数字/空格/._-，括号会被拒）；不把超限整篇落盘。R- 只有写了 `summary:` 才进开场注入，纯概念词条不写 summary 即不占预算（正文按需 get）。单篇 32KB 硬限，篇数 200/500、目录 4MB 会带 warn。只操作 notes/ 内的路径，仓库文件用工作区工具；任务状态不在这里（用 rumi_task）。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["write", "edit", "rename", "merge", "delete", "list", "get"],
                    "description": "write 新建或整篇覆盖；edit 按原文精确替换一处；rename 整理名字；merge 多篇合成一篇；delete 删除不要的笔记；get 读全文；list 列目录（R- 规则按 priority 高→低排在前面，其余按修改时间新→旧）"
                },
                "name": {
                    "type": "string",
                    "description": "笔记名（字母数字开头，可含空格/._-，≤120 字节；缺 .md 自动补）。write/edit/rename/delete/get 使用。"
                },
                "new_name": {
                    "type": "string",
                    "description": "新笔记名（rename 必填，校验规则与 name 相同；已存在则报错，不会覆盖）"
                },
                "sources": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "要合并的源笔记名（merge 必填，至少一个，须已存在）"
                },
                "target": {
                    "type": "string",
                    "description": "合并后的笔记名（merge 必填；可以是其中一个源，若是新名字则不能与已有非源笔记冲突）"
                },
                "content": {
                    "type": "string",
                    "description": "笔记全文（write/merge 必填，非空，≤32KB；write 为整篇覆盖，merge 为合并后的全文。P-、R- 或其他超 8KB 时先删冗余、再按概念拆成独立篇（禁开「-续」）；超限仍会写入，只带 warn，工具不代拆）"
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
            .ok_or("rumi_note 需要 action：write|edit|rename|merge|delete|list|get")?;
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
                if !existed && notes_stats(&notes).count >= MAX_NOTES {
                    return Err(format!(
                        "notes 已有 {MAX_NOTES} 篇，达到硬上限；请归档或删除后再新建"
                    ));
                }
                let path = write_note(&notes, name, content)?;
                let mut out = json!({
                    "ok": true,
                    "path": crate::short_path(&path),
                    "created": !existed,
                    "bytes": std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0),
                });
                attach_warnings(&mut out, &notes, name, content.len());
                Ok(out)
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
                let mut out = json!({
                    "ok": true,
                    "path": crate::short_path(&path),
                    "bytes": bytes,
                    "created": false,
                });
                attach_warnings(&mut out, &notes, name, bytes);
                Ok(out)
            }
            "rename" => {
                let name = args
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or("rumi_note rename 需要 name")?;
                let new_name = args
                    .get("new_name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or("rumi_note rename 需要 new_name")?;
                let (from, to, updated_refs) = rename_note(&notes, name, new_name)?;
                let task_links =
                    sync_task_links(stem(&file_name(name)), stem(&file_name(new_name)));
                Ok(json!({
                    "ok": true,
                    "from": file_name(name),
                    "to": file_name(new_name),
                    "from_path": crate::short_path(&from),
                    "path": crate::short_path(&to),
                    "updated_refs": updated_refs,
                    "updated_task_links": task_links,
                }))
            }
            "merge" => {
                let sources = parse_sources(args.get("sources"))?;
                let target = args
                    .get("target")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or("rumi_note merge 需要 target")?;
                let content = args
                    .get("content")
                    .and_then(Value::as_str)
                    .ok_or("rumi_note merge 需要 content")?;
                let (path, deleted, updated_refs) = merge_notes(&notes, &sources, target, content)?;
                let target_stem = stem(&file_name(target)).to_string();
                let task_links: usize = sources
                    .iter()
                    .map(|source| sync_task_links(stem(&file_name(source)), &target_stem))
                    .sum();
                let mut out = json!({
                    "ok": true,
                    "path": crate::short_path(&path),
                    "target": file_name(target),
                    "deleted": deleted,
                    "updated_refs": updated_refs,
                    "updated_task_links": task_links,
                });
                attach_warnings(&mut out, &notes, target, content.len());
                Ok(out)
            }
            "delete" => {
                let name = args
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or("rumi_note delete 需要 name")?;
                let (path, referenced_by) = delete_note(&notes, name)?;
                Ok(json!({
                    "ok": true,
                    "deleted": file_name(name),
                    "path": crate::short_path(&path),
                    "referenced_by": referenced_by,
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
            "list" => list_action_in(&notes),
            other => Err(format!(
                "未知 rumi_note action：{other}；支持 write|edit|rename|merge|delete|list|get"
            )),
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
        assert_eq!(
            path.file_name().unwrap().to_string_lossy(),
            "decision-log.md"
        );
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
        let (entries, total) = list_notes_with_total(&notes).unwrap();
        let names: Vec<_> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["alpha.md", "beta.md", "gamma.md"]); // 同秒 tie 按名字序，目录不进列表
        assert_eq!(entries[2].bytes, 3);
        assert_eq!(total, 3);
    }

    #[test]
    fn list_and_stats_skip_system_junk() {
        let notes = temp_notes("junk");
        write_note(&notes, "P-live", "live").unwrap();
        // macOS Finder / Windows 同步工具会往目录里塞这些
        std::fs::write(notes.join(".DS_Store"), vec![0u8; 8192]).unwrap();
        std::fs::write(notes.join("._P-live.md"), vec![0u8; 4096]).unwrap();
        std::fs::write(notes.join("Thumbs.db"), vec![0u8; 4096]).unwrap();
        std::fs::write(notes.join("desktop.ini"), "x").unwrap();

        let entries = list_notes(&notes).unwrap();
        let names: Vec<_> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["P-live.md"]);
        assert_eq!(list_notes_with_total(&notes).unwrap().1, 1);

        let listed = list_action_in(&notes).unwrap();
        assert_eq!(listed["count"], 1);
        assert_eq!(listed["total"], 1);

        // 统计也不把垃圾算进篇数与目录字节，软预算不会误报
        let stats = notes_stats(&notes);
        assert_eq!(stats.count, 1);
        assert_eq!(stats.bytes, 4);
        assert!(write_warnings(&notes, "P-live.md", 4).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn list_follows_symlink_into_notes_dir() {
        let notes = temp_notes("symlink");
        let target = temp_notes("symlink-target").join("doc.md");
        std::fs::write(&target, "# doc\n").unwrap();
        std::os::unix::fs::symlink(&target, notes.join("doc.md")).unwrap();
        // 悬空链接不算笔记
        std::os::unix::fs::symlink(notes.join("gone.md"), notes.join("broken.md")).unwrap();

        let entries = list_notes(&notes).unwrap();
        let names: Vec<_> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["doc.md"]);
        assert_eq!(entries[0].bytes, 6);
        assert_eq!(read_note(&notes, "doc.md").unwrap().1, "# doc\n");
        assert_eq!(notes_stats(&notes).count, 1);
    }

    #[test]
    fn list_action_hides_archive_while_list_notes_and_get_keep_them() {
        let notes = temp_notes("hide-archive");
        write_note(&notes, "P-active", "active").unwrap();
        write_note(&notes, "R-rule", "rule").unwrap();
        write_note(&notes, "Archive-old", "archived").unwrap();
        write_note(&notes, "archive-lower", "archived-lower").unwrap();
        write_note(&notes, "Archive", "no-dash").unwrap();

        let listed = list_action_in(&notes).unwrap();
        assert_eq!(listed["count"], 3);
        assert_eq!(listed["total"], 3);
        let names: Vec<_> = listed["notes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["name"].as_str().unwrap())
            .collect();
        // R- 规则排在最前，其余按修改时间（同秒退到名字序）。
        assert_eq!(names, ["R-rule.md", "Archive.md", "P-active.md"]);

        // 共享底层 list_notes / list_notes_with_total 仍全量返回（供 TUI Archive 分类与引用重写）
        let (all, total) = list_notes_with_total(&notes).unwrap();
        assert_eq!(total, 5);
        assert!(all.iter().any(|e| e.name == "Archive-old.md"));
        assert!(all.iter().any(|e| e.name == "archive-lower.md"));

        // 显式 get 归档笔记照常可读
        assert_eq!(read_note(&notes, "Archive-old").unwrap().1, "archived");
    }

    #[test]
    fn list_puts_rules_first_and_orders_them_by_weight() {
        let notes = temp_notes("weight");
        write_note(&notes, "P-fresh", "p").unwrap();
        write_note(
            &notes,
            "R-heavy",
            "---\npriority: 50\nsummary: 重\n---\n正文\n",
        )
        .unwrap();
        write_note(
            &notes,
            "R-light",
            "---\npriority: 10\nsummary: 轻\n---\n正文\n",
        )
        .unwrap();
        write_note(&notes, "R-plain", "只有正文，没有 frontmatter").unwrap();
        write_note(
            &notes,
            "R-broken",
            "---\npriority: 高\nsummary: 坏\n---\n正文\n",
        )
        .unwrap();

        let entries = list_notes(&notes).unwrap();
        let names: Vec<_> = entries.iter().map(|e| e.name.as_str()).collect();
        // 有权重的规则按高→低；缺省/坏字段按 0 落在后面，组内按名字。
        assert_eq!(
            names,
            [
                "R-heavy.md",
                "R-light.md",
                "R-broken.md",
                "R-plain.md",
                "P-fresh.md"
            ]
        );
        let priorities: Vec<_> = entries.iter().map(|e| e.priority).collect();
        assert_eq!(priorities, [50, 10, 0, 0, 0]);

        let listed = list_action_in(&notes).unwrap();
        let first = &listed["notes"][0];
        assert_eq!(first["name"], "R-heavy.md");
        assert_eq!(first["priority"], 50);
    }

    #[test]
    fn list_action_handles_zero_archives() {
        let notes = temp_notes("zero-archive");
        write_note(&notes, "P-only", "only").unwrap();
        let listed = list_action_in(&notes).unwrap();
        assert_eq!(listed["count"], 1);
        assert_eq!(listed["total"], 1);
        assert_eq!(listed["notes"][0]["name"], "P-only.md");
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
        assert_eq!(
            read_note(&notes, "journal").unwrap().1,
            "alpha\nBETA\nalpha-end\n"
        );
        assert_eq!(bytes, "alpha\nBETA\nalpha-end\n".len());

        let missing = edit_note(&notes, "journal", "no-such", "x").unwrap_err();
        assert!(missing.contains("未找到"), "{missing}");
        let twice = edit_note(&notes, "journal", "alpha", "A").unwrap_err();
        assert!(twice.contains("2 次"), "{twice}");
        assert_eq!(
            read_note(&notes, "journal").unwrap().1,
            "alpha\nBETA\nalpha-end\n"
        );

        let empty = edit_note(&notes, "journal", "alpha\nBETA\nalpha-end\n", "").unwrap_err();
        assert!(empty.contains("不能把笔记改成空文"), "{empty}");
        let absent = edit_note(&notes, "missing", "x", "y").unwrap_err();
        assert!(absent.contains("不存在"), "{absent}");
    }

    #[test]
    fn rename_rejects_collision_and_rewrites_refs() {
        let notes = temp_notes("rename");
        write_note(&notes, "old-name", "body\n").unwrap();
        write_note(
            &notes,
            "index",
            "see [[old-name]] and note:old-name and `old-name.md` and old-name-extra\n",
        )
        .unwrap();
        write_note(&notes, "taken", "x\n").unwrap();
        let err = rename_note(&notes, "old-name", "taken").unwrap_err();
        assert!(err.contains("已存在"), "{err}");
        let (_from, to, updated) = rename_note(&notes, "old-name", "new-name").unwrap();
        assert_eq!(to.file_name().unwrap().to_string_lossy(), "new-name.md");
        assert!(!notes.join("old-name.md").exists());
        assert!(updated.contains(&"index.md".to_string()));
        let body = read_note(&notes, "index").unwrap().1;
        assert!(body.contains("[[new-name]]"));
        assert!(body.contains("note:new-name"));
        assert!(body.contains("`new-name.md`"));
        assert!(body.contains("old-name-extra"));
        assert!(!body.contains("[[old-name]]"));
    }

    #[test]
    fn delete_lists_remaining_refs_without_rewriting() {
        let notes = temp_notes("delete");
        write_note(&notes, "doomed", "body\n").unwrap();
        write_note(&notes, "index", "see [[doomed]]\n").unwrap();
        let (_path, referenced) = delete_note(&notes, "doomed").unwrap();
        assert!(!notes.join("doomed.md").exists());
        assert!(referenced.contains(&"index.md".to_string()));
        assert_eq!(read_note(&notes, "index").unwrap().1, "see [[doomed]]\n");
        let missing = delete_note(&notes, "doomed").unwrap_err();
        assert!(missing.contains("不存在"), "{missing}");
    }

    #[test]
    fn merge_writes_target_deletes_sources_and_rolls_back_name_conflict() {
        let notes = temp_notes("merge");
        write_note(&notes, "src-a", "A and [[src-b]]\n").unwrap();
        write_note(&notes, "src-b", "B\n").unwrap();
        write_note(&notes, "index", "see [[src-a]] and [[src-b]]\n").unwrap();
        write_note(&notes, "kept", "stay\n").unwrap();
        let err = merge_notes(
            &notes,
            &["src-a".into(), "src-b".into()],
            "kept",
            "merged\n",
        )
        .unwrap_err();
        assert!(err.contains("已存在"), "{err}");
        assert!(notes.join("src-a.md").exists());
        assert_eq!(read_note(&notes, "kept").unwrap().1, "stay\n");

        let (path, deleted, updated) =
            merge_notes(&notes, &["src-a".into(), "src-b".into()], "src-a", "A+B\n").unwrap();
        assert_eq!(path.file_name().unwrap().to_string_lossy(), "src-a.md");
        assert_eq!(read_note(&notes, "src-a").unwrap().1, "A+B\n");
        assert!(!notes.join("src-b.md").exists());
        assert!(deleted.contains(&"src-b.md".to_string()));
        assert!(updated.contains(&"index.md".to_string()));
        assert_eq!(
            read_note(&notes, "index").unwrap().1,
            "see [[src-a]] and [[src-a]]\n"
        );
    }

    #[test]
    fn write_warnings_flag_large_and_rule_notes() {
        let notes = temp_notes("warn");
        assert!(write_warnings(&notes, "small", 7 * 1024).is_empty());
        let warns = write_warnings(&notes, "big", 9 * 1024);
        assert!(
            warns.iter().any(|w| w.contains("超过建议上限")),
            "{warns:?}"
        );
        write_note(&notes, "R-demo", "body\n").unwrap();
        let warns = write_warnings(&notes, "R-demo.md", WARN_RULE_BYTES + 1);
        assert!(warns.iter().any(|w| w.contains("R- 规则笔记")), "{warns:?}");
        // R- 与通用阈值同为 8KB：超线只报 R- 一条，不再叠通用提示。
        assert!(
            !warns.iter().any(|w| w.contains("notes 是召回层")),
            "{warns:?}"
        );
        write_note(&notes, "P-demo", "body\n").unwrap();
        // R- 线不作用于 P-：正好压线的 P- 一条提示都不该有，只按 P- 自己的 8KB 判。
        let warns = write_warnings(&notes, "P-demo.md", WARN_RULE_BYTES);
        assert!(
            !warns.iter().any(|w| w.contains("R- 规则笔记")),
            "{warns:?}"
        );
        assert!(
            !warns.iter().any(|w| w.contains("P- 项目笔记")),
            "{warns:?}"
        );
        let warns = write_warnings(&notes, "P-demo.md", WARN_PROJECT_BYTES + 1);
        assert!(warns.iter().any(|w| w.contains("P- 项目笔记")), "{warns:?}");
        // P- 与通用阈值同为 8KB：超线只报 P- 一条，不重复报通用提示。
        assert!(write_warnings(&notes, "P-demo.md", WARN_PROJECT_BYTES).is_empty());
        assert!(!write_warnings(&notes, "P-demo.md", WARN_PROJECT_BYTES + 1).is_empty());
        // 通用 8KB 提示不重复报在 P- 上，避免同一篇两条阈值提示。
        let warns = write_warnings(&notes, "P-demo.md", WARN_CONTENT_BYTES + 1);
        assert!(
            !warns.iter().any(|w| w.contains("notes 是召回层")),
            "{warns:?}"
        );
    }

    #[test]
    fn description_tells_you_to_split_by_concept_before_writing() {
        let desc = Note.description();
        // 限额与拆法都写进描述，模型在写之前就知道，而不是写完才看 warn。
        assert!(desc.contains("写前定长"), "{desc}");
        assert!(desc.contains("8KB"), "{desc}");
        assert!(desc.contains("按概念拆"), "{desc}");
        assert!(desc.contains("禁开") || desc.contains("不是拆"), "{desc}");
        assert!(
            desc.contains("summary") && desc.contains("不占预算"),
            "纯概念词条不写 summary 的口径要写在描述里：{desc}"
        );
        let params = Note.parameters();
        let content = params["properties"]["content"]["description"]
            .as_str()
            .unwrap_or_default();
        assert!(content.contains("按概念拆"), "{content}");
        assert!(content.contains("禁开"), "{content}");
    }

    #[test]
    fn warns_when_rule_note_has_no_summary() {
        let notes = temp_notes("nosum");
        write_note(
            &notes,
            "R-plain",
            "---\npriority: 1\n---\n# 标题\n\n正文。\n",
        )
        .unwrap();
        let warns = write_warnings(&notes, "R-plain", 100);
        assert!(
            warns.iter().any(|w| w.contains("没写 summary")),
            "纯概念/漏写的 R- 要提示不注入：{warns:?}"
        );
        write_note(&notes, "R-ok", "---\nsummary: 有摘要\n---\n").unwrap();
        let warns = write_warnings(&notes, "R-ok", 100);
        assert!(
            !warns.iter().any(|w| w.contains("没写 summary")),
            "写了 summary 不该误报：{warns:?}"
        );
        let _ = std::fs::remove_dir_all(&notes);
    }

    #[test]
    fn warns_when_summaries_exceed_preamble_budget() {
        let notes = temp_notes("budget");
        for i in 0..30 {
            // 每条顶到 80 字上限，30 条必然超过 2000 字开场预算
            let summary = format!("第{i}条{}", "摘要".repeat(38));
            write_note(
                &notes,
                &format!("R-{i:02}"),
                &format!("---\npriority: {i}\nsummary: {summary}\n---\n"),
            )
            .unwrap();
        }
        let warns = write_warnings(&notes, "R-00", 100);
        assert!(
            warns.iter().any(|w| w.contains("不进开场")),
            "超开场预算要提示略过条数：{warns:?}"
        );
        for i in 0..30 {
            let _ = std::fs::remove_file(notes.join(format!("R-{i:02}.md")));
        }
        write_note(&notes, "R-only", "---\nsummary: 一条\n---\n").unwrap();
        let warns = write_warnings(&notes, "R-only", 100);
        assert!(
            !warns.iter().any(|w| w.contains("不进开场")),
            "预算够不该报：{warns:?}"
        );
        let _ = std::fs::remove_dir_all(&notes);
    }

    #[test]
    fn write_rejects_above_hard_cap_and_warns_above_soft() {
        let notes = temp_notes("caps");
        let err = write_note(&notes, "too-big", &"z".repeat(MAX_CONTENT_BYTES + 1)).unwrap_err();
        assert!(err.contains("超过"), "{err}");
        write_note(&notes, "fits", &"z".repeat(MAX_CONTENT_BYTES)).unwrap();
        assert_eq!(
            read_note(&notes, "fits").unwrap().1.len(),
            MAX_CONTENT_BYTES
        );
        assert_eq!(MAX_CONTENT_BYTES, 32 * 1024);
        assert_eq!(WARN_CONTENT_BYTES, 8 * 1024);
        assert_eq!(WARN_PROJECT_BYTES, 8 * 1024);
        assert_eq!(WARN_RULE_BYTES, 8 * 1024);
        assert_eq!(MAX_READ_BYTES, 128 * 1024);
    }

    #[test]
    fn utc_format_known_values() {
        assert_eq!(format_utc(0), "1970-01-01 00:00");
        assert_eq!(format_utc(86_399), "1970-01-01 23:59");
        assert_eq!(format_utc(1_700_000_000), "2023-11-14 22:13");
        assert_eq!(format_utc(-86_400), "1969-12-31 00:00");
    }
}
