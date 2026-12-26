//! `rumi_note`：持久笔记，根固定为 `{data}/notes/`（默认 `~/.rumi/notes/`）。
//!
//! 职责单一：只管笔记（含日记）的写入、修改、改名、合并、删除、列表、检索、读取。
//! - 不碰其他路径：任意文件读写是工作区 `read`/`write`/`edit` 的职责；本工具的名字不允许含路径分隔符，无法穿越出 notes 根。
//! - 这也是用户要求记下的规则或长期约定的入口；不要写进 执行器职责。
//! - 可复用的知识一律进这里：执行器短描述有上限，超长拒写只会提示改用本工具。
//! - 不做任务状态：那是 `rumi_task` 的地盘。
//! `write` 新建或整篇覆盖；`edit` 按原文精确替换一处；`rename` 整理名字；`merge` 多篇合成一篇；`delete` 删除不要的笔记；`get` 读全文；`list` 列目录；`search` 按篇名、摘要和正文检索。
//! `rename`/`merge` 会同步其他笔记里对旧名的引用；`delete` 只列出仍引用它的笔记，不自动改。

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rumi_core::client::Client;
use rumi_core::protocol::{ClientMsg, ServerMsg};
use serde_json::{json, Value};
use crate::agent::rule_notes;
use crate::note_name::{self, stem};
use crate::presentation::glossary::{entry_from_note, entry_to_json, note_hint, parse_entries};
use crate::prompts::tools::note as prompt;

pub struct Note;

const WAIT: Duration = Duration::from_secs(10);

pub(crate) type HubDispatch = Arc<dyn Fn(NoteToolRequest) -> Result<Value, String> + Send + Sync>;
static HUB_DISPATCH: Mutex<Option<HubDispatch>> = Mutex::new(None);

#[derive(Debug, Clone)]
pub(crate) struct NoteToolRequest {
    pub action: String,
    pub args: Value,
}

const MAX_NAME_BYTES: usize = 120;
/// 单篇硬上限：notes 是注入与召回层，不是存储层；大块文本放工作区文件。
const MAX_CONTENT_BYTES: usize = 32 * 1024;
/// 软告警阈值：写入照常成功，只在结果里提示拆分。
const MAX_READ_BYTES: usize = 128 * 1024;
const MAX_LIST_ENTRIES: usize = 200;
/// 篇数硬上限：达到后只允许覆盖已有笔记，不阻断改名与合并的内部写入。
const MAX_NOTES: usize = 500;
/// 搜索默认/最多返回篇数与单条摘录的字符上限。
const SEARCH_DEFAULT_LIMIT: usize = 5;
const SEARCH_MAX_LIMIT: usize = 10;
const SEARCH_SNIPPET_CHARS: usize = 160;

/// 进程数据目录；hub 未 set 时按 env/HOME 解析（与 任务与定时 工具一致）。
pub(crate) fn notes_dir() -> PathBuf {
    crate::data_dir_or_default().join("notes")
}

pub(crate) fn configure(host: &str, port: u16, token: &str) {
    super::hub_link::configure(host, port, token);
}

pub(crate) fn install_hub_dispatch(dispatch: HubDispatch) {
    *HUB_DISPATCH.lock().unwrap() = Some(dispatch);
}

pub(crate) fn clear_hub_dispatch() {
    HUB_DISPATCH.lock().unwrap().take();
}

pub(crate) fn request_local(request: NoteToolRequest) -> Result<Value, String> {
    let Some(dispatch) = HUB_DISPATCH.lock().unwrap().clone() else {
        return Err("本机 Hub 未就绪，rumi_note 不可用".into());
    };
    dispatch(request)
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

fn required_name<'a>(args: &'a Value, action: &str, field: &str) -> Result<&'a str, String> {
    args.get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("rumi_note {action} 需要 {field}"))
}

fn required_text<'a>(args: &'a Value, action: &str, field: &str) -> Result<&'a str, String> {
    args.get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("rumi_note {action} 需要 {field}"))
}

fn notes_lock(notes: &Path, shared: bool) -> std::io::Result<File> {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(notes.join(".rumi.lock"))?;
    if shared {
        lock.lock_shared()?;
    } else {
        lock.lock()?;
    }
    Ok(lock)
}


/// 写入（同名覆盖）。由上层持写锁。返回落盘绝对路径。
fn write_note(notes: &Path, name: &str, content: &str) -> Result<PathBuf, String> {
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
/// 返回落盘路径、新正文字节数与新正文 sha256；失败回执一律带当前字节数、sha256 与目标区首行。
fn edit_note(
    notes: &Path,
    name: &str,
    old_text: &str,
    new_text: &str,
    expected_sha256: &str,
) -> Result<(PathBuf, usize, String), String> {
    if old_text.is_empty() {
        return Err("rumi_note edit 需要非空 old_text，且必须从笔记里原样复制".into());
    }
    let (path, content) =
        read_note(notes, name).map_err(|error| with_archive_hint(notes, name, error))?;
    let current_sha = crate::sha256_hex(content.as_bytes());
    let version = || edit_diagnostics(&content, &current_sha, old_text);
    if !expected_sha256.eq_ignore_ascii_case(&current_sha) {
        return Err(format!(
            "笔记版本冲突，未改动。{}。请先 get，再按新版重新编辑。",
            version()
        ));
    }
    let next = replace_unique(&content, old_text, new_text)
        .map_err(|error| format!("{error} {}", version()))?;
    if next.is_empty() {
        return Err(format!(
            "rumi_note edit 不能把笔记改成空文；删除笔记请用 delete。{}",
            version()
        ));
    }
    write_note(notes, name, &next)?;
    let sha256 = crate::sha256_hex(next.as_bytes());
    Ok((path, next.len(), sha256))
}

/// 失败回执的诊断：当前字节数、sha256、目标区首行。
/// 目标区首行＝`old_text` 命中处所在行（多处在行号后各列一行，最多 3 处）；
/// 未命中时取与 `old_text` 公共子串最长的一行，用来区分「被别人改掉」与「自己抄错原文」。
fn edit_diagnostics(content: &str, sha256: &str, old_text: &str) -> String {
    let mut out = format!("当前 bytes={}，sha256={sha256}", content.len());
    match target_area_first_lines(content, old_text) {
        Some(lines) => out.push_str(&format!("；目标区首行：{lines}")),
        None => out.push_str("；目标区首行：原文未命中，笔记内无相近行"),
    }
    out
}

fn target_area_first_lines(content: &str, old_text: &str) -> Option<String> {
    let starts = find_starts(content, old_text);
    if !starts.is_empty() {
        let mut parts: Vec<String> = starts
            .iter()
            .take(3)
            .map(|at| {
                let (line_no, line) = line_at(content, *at);
                format!("第{line_no}行「{}」", clip_line(line))
            })
            .collect();
        if starts.len() > 3 {
            parts.push(format!("…共 {} 处", starts.len()));
        }
        return Some(parts.join("；"));
    }
    nearest_line(content, old_text).map(|(line_no, line)| {
        format!(
            "第{line_no}行「{}」（原文未命中，取最相近行）",
            clip_line(line)
        )
    })
}

/// 字节位置所在的行号（从 1 起）与该行原文。
fn line_at(content: &str, at: usize) -> (usize, &str) {
    let at = at.min(content.len());
    let head = &content[..at];
    let line_no = head.matches('\n').count() + 1;
    let start = head.rfind('\n').map(|index| index + 1).unwrap_or(0);
    let end = content[at..]
        .find('\n')
        .map(|index| at + index)
        .unwrap_or(content.len());
    (line_no, &content[start..end])
}

/// 与 `old_text` 公共子串最长的一行；公共不足 3 字视为没有相近行，避免报错里塞无关正文。
fn nearest_line<'a>(content: &'a str, old_text: &str) -> Option<(usize, &'a str)> {
    let needle: Vec<char> = old_text.chars().take(120).collect();
    let need = 3.min(needle.len().max(1));
    let mut best: Option<(usize, usize, &'a str)> = None;
    for (index, line) in content.lines().enumerate() {
        let hay: Vec<char> = line.chars().take(120).collect();
        let score = longest_common_substring(&hay, &needle);
        if score < need {
            continue;
        }
        if best.as_ref().is_none_or(|current| score > current.0) {
            best = Some((score, index + 1, line));
        }
    }
    best.map(|(_, line_no, line)| (line_no, line))
}

fn longest_common_substring(left: &[char], right: &[char]) -> usize {
    if left.is_empty() || right.is_empty() {
        return 0;
    }
    let mut previous = vec![0usize; right.len() + 1];
    let mut best = 0;
    for left_char in left {
        let mut current = vec![0usize; right.len() + 1];
        for (index, right_char) in right.iter().enumerate() {
            if left_char == right_char {
                current[index + 1] = previous[index] + 1;
                best = best.max(current[index + 1]);
            }
        }
        previous = current;
    }
    best
}

/// 回执里的行文本：去首尾空白，超长截断，免得失败回执比笔记还长。
fn clip_line(line: &str) -> String {
    crate::clip_prefix_with_ellipsis(line.trim(), 80)
}

/// 归档目录：`notes/` 下的 `Archive-*` 子目录，整篇搬进去后根目录就查不到。
fn is_archive_dir_name(name: &str) -> bool {
    note_name::is_archived(stem(name))
}

/// 归档目录里与 `name` 同篇的文件（最多下探 3 层），按路径排序去重。
fn archived_note_paths(notes: &Path, name: &str) -> Vec<PathBuf> {
    if !valid_name(name) {
        return Vec::new();
    }
    let want = file_name(name);
    let want_stem = stem(&want).to_string();
    let archived_stem = format!("Archive-{want_stem}");
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(notes) else {
        return found;
    };
    for entry in entries.flatten() {
        let dir = entry.file_name().to_string_lossy().into_owned();
        if !is_archive_dir_name(&dir) || !entry.path().is_dir() {
            continue;
        }
        collect_archived(
            &entry.path(),
            &want,
            &want_stem,
            &archived_stem,
            0,
            &mut found,
        );
    }
    found.sort();
    found.dedup();
    found
}

fn collect_archived(
    dir: &Path,
    want: &str,
    want_stem: &str,
    archived_stem: &str,
    depth: usize,
    out: &mut Vec<PathBuf>,
) {
    if depth > 3 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let file = entry.file_name().to_string_lossy().into_owned();
        if is_junk_file(&file) {
            continue;
        }
        let Ok(meta) = std::fs::metadata(entry.path()) else {
            continue;
        };
        if meta.is_dir() {
            collect_archived(
                &entry.path(),
                want,
                want_stem,
                archived_stem,
                depth + 1,
                out,
            );
            continue;
        }
        if !meta.is_file() {
            continue;
        }
        let file_stem = stem(&file);
        if file == want || file_stem == want_stem || file_stem.eq_ignore_ascii_case(archived_stem) {
            out.push(entry.path());
        }
    }
}

/// 根目录读不到时点明归档位置，别把「已归档」误报成「不存在」。
fn with_archive_hint(notes: &Path, name: &str, error: String) -> String {
    let found = archived_note_paths(notes, name);
    if found.is_empty() {
        return error;
    }
    let listed = found
        .iter()
        .map(|path| crate::short_path(path))
        .collect::<Vec<_>>()
        .join("、");
    format!("{error}；该篇已归档于 {listed}（归档只读，edit/rename/delete 不动归档目录）")
}

/// `get` 在根目录查不到时的归档回退：唯一命中就返回正文，多份同名只报位置，不替调用方猜。
fn archived_note_receipt(notes: &Path, name: &str, root_error: String) -> Result<Value, String> {
    let found = archived_note_paths(notes, name);
    let [path] = found.as_slice() else {
        if found.is_empty() {
            return Err(root_error);
        }
        let listed = found
            .iter()
            .map(|path| crate::short_path(path))
            .collect::<Vec<_>>()
            .join("、");
        return Err(format!(
            "笔记不在 notes 根目录，已归档于 {listed}（同名 {} 份）；请确认要取哪一篇，必要时直接按归档路径读取",
            found.len()
        ));
    };
    let meta = std::fs::metadata(path).map_err(|e| format!("读取归档笔记失败：{e}"))?;
    if meta.len() > MAX_READ_BYTES as u64 {
        return Err(format!(
            "归档笔记超过 {MAX_READ_BYTES} 字节；写入上限是 {MAX_CONTENT_BYTES} 字节，正常写入不会到这个大小，请检查是否被外部工具写入"
        ));
    }
    let content =
        std::fs::read_to_string(path).map_err(|e| format!("读取归档笔记失败：{e}"))?;
    let path_text = crate::short_path(path);
    let hint = format!("已归档于 {path_text}");
    Ok(json!({
        "name": file_name(name),
        "path": path_text.clone(),
        "bytes": content.len(),
        "sha256": crate::sha256_hex(content.as_bytes()),
        "content": content,
        "archived": true,
        "archived_in": path_text,
        "hint": hint,
    }))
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
fn rename_note(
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
fn delete_note(notes: &Path, name: &str) -> Result<(PathBuf, Vec<String>), String> {
    let path = existing_note(notes, name)?;
    let referenced_by = find_refs(notes, stem(&file_name(name)), &[file_name(name)]);
    std::fs::remove_file(&path).map_err(|e| format!("删除笔记失败：{e}"))?;
    Ok((path, referenced_by))
}

/// 把多篇源笔记合并为 `target` 的全文（由调用方写好）。成功后删除各源；`target` 可以是其中一个源。
/// 先写目标、再同步引用、最后删源；任一步失败则尽量把已改文件恢复原状。
fn merge_notes(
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
    let left_rule = note_name::is_rule(left_stem);
    let right_rule = note_name::is_rule(right_stem);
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

/// 列全部笔记文件（含非 .md），顺序见 [`order_notes`]。
pub(crate) fn list_notes(notes: &Path) -> Result<Vec<NoteEntry>, String> {
    Ok(list_notes_with_total(notes)?.0)
}

/// 同 `list_notes`，另给出总篇数。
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
        let stem = stem(&name);
        if !include_archived && note_name::is_archived(stem) {
            continue;
        }
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let priority = if note_name::is_rule(stem) {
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
            (stem(&a.name), a.priority, a.mtime),
            (stem(&b.name), b.priority, b.mtime),
        )
        .then_with(|| a.name.cmp(&b.name))
    });
    let total = out.len();
    Ok((out, total))
}

/// `rumi_note list` 的返回体：默认过滤 `Archive-*`，归档仅在 TUI 笔记页分类视图查看。
fn list_action_in(notes: &Path, offset: usize) -> Result<Value, String> {
    let (entries, total) = list_notes_filtered(notes, false)?;
    if offset > total {
        return Err("笔记列表 offset 超出范围，请从第一页重查".into());
    }
    let end = offset.saturating_add(MAX_LIST_ENTRIES).min(total);
    let entries = &entries[offset..end];
    let notes_json = entries
        .iter()
        .map(|e| {
            let stem = stem(&e.name);
            let wanted = ["R-", "P-", "A-"].iter().any(|prefix| {
                crate::presentation::glossary::starts_with_ignore_case(&stem, prefix).is_some()
            });
            let path = notes.join(&e.name);
            let content = wanted.then(|| std::fs::read_to_string(&path).ok()).flatten();
            let hint = content.as_deref().and_then(note_hint);
            let entry = note_name::is_rule(stem).then(|| {
                content
                    .as_deref()
                    .and_then(|text| entry_from_note(&path, text))
                    .map(|entry| entry_to_json(&entry))
            });
            json!({
                "name": e.name,
                "bytes": e.bytes,
                "mtime": e.mtime,
                "mtime_utc": format_utc(e.mtime),
                "priority": e.priority,
                "hint": hint,
                "entry": entry.flatten(),
            })
        })
        .collect::<Vec<_>>();
    let dictionary_entries = if offset == 0 {
        std::fs::read_to_string(notes.join("R-dictionary.md"))
            .map(|text| parse_entries(&text))
            .unwrap_or_default()
            .iter()
            .map(entry_to_json)
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let mut body = json!({
        "root": crate::short_path(notes),
        "count": entries.len(),
        "total": total,
        "next_offset": (end < total).then_some(end),
        "notes": notes_json,
    });
    if offset == 0 {
        body["dictionary_entries"] = json!(dictionary_entries);
    }
    Ok(body)
}

/// epoch 秒 → `"YYYY-MM-DD HH:MM"`（UTC，纯整数算法，不加时区依赖）。
fn format_utc(secs: i64) -> String {
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let (y, mo, d) = crate::integrations::cron::expr::civil_from_days(days);
    let (h, m) = (rem / 3_600, rem % 3_600 / 60);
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
    crate::ledger::task::rewrite_note_links(data, old, new)
}

fn missing_expected_sha256_error(notes: &Path, name: &str, old_text: &str) -> String {
    let base = "rumi_note edit 需要 expected_sha256";
    match read_note(notes, name) {
        Ok((_, content)) => format!(
            "{base}：请先 get；{}；带上该 sha256 重发即可",
            edit_diagnostics(
                &content,
                &crate::sha256_hex(content.as_bytes()),
                old_text
            )
        ),
        Err(error) => format!(
            "{base}：请先 get 并传回该次回执的 sha256（{}）",
            with_archive_hint(notes, name, error)
        ),
    }
}

fn is_cjk_char(c: char) -> bool {
    matches!(c as u32, 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF)
}

/// 查询词：空白切开的整词优先，中文长词再补相邻二字片段，兼顾“内化退化”与“内化、退化”的写法。
fn search_units(query: &str) -> Vec<String> {
    let mut units = Vec::new();
    for part in query.split_whitespace() {
        let part = part.to_lowercase();
        if part.is_empty() {
            continue;
        }
        if !units.contains(&part) {
            units.push(part.clone());
        }
        let chars: Vec<char> = part.chars().collect();
        for window in chars.windows(2) {
            if window.iter().all(|c| is_cjk_char(*c)) {
                let bigram: String = window.iter().collect();
                if !units.contains(&bigram) {
                    units.push(bigram);
                }
            }
        }
    }
    units
}

fn search_field_score(text: &str, query_lower: &str, units: &[String], weight: i64) -> (i64, bool) {
    let hay = text.to_lowercase();
    let exact = !query_lower.is_empty() && hay.contains(query_lower);
    let mut score = if exact { weight * 2 } else { 0 };
    let mut hit = exact;
    for unit in units {
        if hay.contains(unit.as_str()) {
            score += weight;
            hit = true;
        }
    }
    (score, hit)
}

fn search_field_hit(text: &str, query_lower: &str, units: &[String]) -> bool {
    search_field_score(text, query_lower, units, 1).1
}

fn search_summary(summary: &str, body: &str) -> String {
    if !summary.is_empty() {
        return crate::clip_head(summary, SEARCH_SNIPPET_CHARS);
    }
    body.lines()
        .map(str::trim)
        .find(|line| {
            !line.is_empty()
                && !line.starts_with('#')
                && !line.starts_with('|')
                && !line.starts_with("```")
        })
        .map(|line| crate::clip_head(line, SEARCH_SNIPPET_CHARS))
        .unwrap_or_default()
}

fn search_clip_around(line: &str, needle: &str, max_chars: usize) -> String {
    let chars: Vec<char> = line.chars().collect();
    if chars.len() <= max_chars {
        return line.to_string();
    }
    let lower = line.to_lowercase();
    let byte = lower.find(needle).unwrap_or(0);
    let char_pos = lower[..byte].chars().count().min(chars.len());
    let start = char_pos
        .saturating_sub(max_chars / 3)
        .min(chars.len().saturating_sub(max_chars));
    let end = (start + max_chars).min(chars.len());
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.extend(chars[start..end].iter());
    if end < chars.len() {
        out.push('…');
    }
    out
}

fn search_snippet(body: &str, query_lower: &str, units: &[String]) -> String {
    let lines: Vec<&str> = body
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let matched = lines
        .iter()
        .copied()
        .find(|line| search_field_hit(line, query_lower, units));
    let line = matched
        .or_else(|| {
            lines.iter().copied().find(|line| {
                !line.starts_with('#') && !line.starts_with('|') && !line.starts_with("```")
            })
        })
        .or_else(|| lines.first().copied());
    let Some(line) = line else {
        return String::new();
    };
    if matched.is_some() {
        let lower = line.to_lowercase();
        let needle = if !query_lower.is_empty() && lower.contains(query_lower) {
            Some(query_lower.to_string())
        } else {
            units
                .iter()
                .find(|unit| lower.contains(unit.as_str()))
                .cloned()
        };
        if let Some(needle) = needle.filter(|needle| !needle.is_empty()) {
            return search_clip_around(line, &needle, SEARCH_SNIPPET_CHARS);
        }
    }
    crate::clip_head(line, SEARCH_SNIPPET_CHARS)
}

struct SearchHit {
    name: String,
    path: String,
    summary: String,
    snippet: String,
    matched_in: Vec<&'static str>,
    score: i64,
}

/// `rumi_note search`：只读检索未归档笔记的篇名、摘要、scope 与正文，按相关度返回少量命中和片段。
fn search_action_in(notes: &Path, args: &Value) -> Result<Value, String> {
    let query = args
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|query| !query.is_empty())
        .ok_or("rumi_note search 需要非空 query")?;
    let limit = match args.get("limit") {
        None => SEARCH_DEFAULT_LIMIT,
        Some(value) => value
            .as_u64()
            .and_then(|limit| usize::try_from(limit).ok())
            .filter(|limit| (1..=SEARCH_MAX_LIMIT).contains(limit))
            .ok_or_else(|| format!("rumi_note search 的 limit 须为 1–{SEARCH_MAX_LIMIT} 的整数"))?,
    };
    let query_lower = query.to_lowercase();
    let units = search_units(query);
    let (entries, _) = list_notes_filtered(notes, false)?;
    let mut hits = Vec::new();
    for entry in entries {
        let path = notes.join(&entry.name);
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() || meta.len() > MAX_READ_BYTES as u64 {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        let (fields, body) = rule_notes::split_frontmatter(&content);
        let summary = fields
            .get("summary")
            .map(|summary| crate::one_line_ws(summary.trim()))
            .unwrap_or_default();
        let scope = fields.get("scope").cloned().unwrap_or_default();
        let (name_score, name_hit) =
            search_field_score(&entry.name, &query_lower, &units, 12);
        let (summary_score, summary_hit) =
            search_field_score(&summary, &query_lower, &units, 8);
        let (scope_score, scope_hit) =
            search_field_score(&scope, &query_lower, &units, 4);
        let (body_score, body_hit) = search_field_score(body, &query_lower, &units, 3);
        let score = name_score + summary_score + scope_score + body_score;
        if score == 0 {
            continue;
        }
        let mut matched_in = Vec::new();
        if name_hit {
            matched_in.push("name");
        }
        if summary_hit {
            matched_in.push("summary");
        }
        if scope_hit {
            matched_in.push("scope");
        }
        if body_hit {
            matched_in.push("body");
        }
        hits.push(SearchHit {
            name: entry.name.clone(),
            path: crate::short_path(&path),
            summary: search_summary(&summary, body),
            snippet: search_snippet(body, &query_lower, &units),
            matched_in,
            score,
        });
    }
    hits.sort_by(|left, right| right.score.cmp(&left.score).then_with(|| left.name.cmp(&right.name)));
    let total = hits.len();
    let results: Vec<Value> = hits
        .into_iter()
        .take(limit)
        .map(|hit| {
            json!({
                "name": hit.name,
                "path": hit.path,
                "summary": hit.summary,
                "snippet": hit.snippet,
                "matched_in": hit.matched_in,
            })
        })
        .collect();
    Ok(json!({
        "query": query,
        "count": results.len(),
        "total": total,
        "limit": limit,
        "results": results,
    }))
}

fn execute_action_in(notes: &Path, args: &Value) -> Result<Value, String> {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .ok_or("rumi_note 需要 action：write|edit|rename|merge|delete|list|get|search")?;
    // 改名和合并也会写其他笔记的引用，必须与单篇编辑共用同一把锁。
    let _lock = match action {
        "edit" | "rename" | "merge" | "delete" => {
            Some(notes_lock(notes, false).map_err(|e| format!("获取笔记写锁失败：{e}"))?)
        }
        _ => None,
    };
    match action {
        "write" => {
            let name = required_name(args, "write", "name")?;
            let content = required_text(args, "write", "content")?;
            std::fs::create_dir_all(notes).map_err(|e| format!("创建笔记目录失败：{e}"))?;
            let _lock = notes_lock(notes, false).map_err(|e| format!("获取笔记写锁失败：{e}"))?;
            let existed = notes.join(file_name(name)).is_file();
            if !existed && notes_stats(notes).count >= MAX_NOTES {
                return Err(format!(
                    "notes 已有 {MAX_NOTES} 篇，达到硬上限；请归档或删除后再新建"
                ));
            }
            let path = write_note(notes, name, content)?;
            let out = json!({
                "ok": true,
                "path": crate::short_path(&path),
                "created": !existed,
                "bytes": std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0),
            });
            Ok(out)
        }
        "edit" => {
            let name = required_name(args, "edit", "name")?;
            let old_text = required_text(args, "edit", "old_text")?;
            let new_text = required_text(args, "edit", "new_text")?;
            let expected_sha256 = args
                .get("expected_sha256")
                .and_then(Value::as_str)
                .filter(|sha| sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit()))
                .ok_or_else(|| missing_expected_sha256_error(notes, name, old_text))?;
            let (path, bytes, sha256) =
                edit_note(notes, name, old_text, new_text, expected_sha256)?;
            let out = json!({
                "ok": true,
                "path": crate::short_path(&path),
                "bytes": bytes,
                "sha256": sha256,
                "created": false,
            });
            Ok(out)
        }
        "rename" => {
            let name = required_name(args, "rename", "name")?;
            let new_name = required_name(args, "rename", "new_name")?;
            let (from, to, updated_refs) = rename_note(notes, name, new_name)?;
            let task_links = sync_task_links(stem(&file_name(name)), stem(&file_name(new_name)));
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
            let target = required_name(args, "merge", "target")?;
            let content = required_text(args, "merge", "content")?;
            let (path, deleted, updated_refs) = merge_notes(notes, &sources, target, content)?;
            let target_stem = stem(&file_name(target)).to_string();
            let task_links: usize = sources
                .iter()
                .map(|source| sync_task_links(stem(&file_name(source)), &target_stem))
                .sum();
            let out = json!({
                "ok": true,
                "path": crate::short_path(&path),
                "target": file_name(target),
                "deleted": deleted,
                "updated_refs": updated_refs,
                "updated_task_links": task_links,
            });
            Ok(out)
        }
        "delete" => {
            let name = required_name(args, "delete", "name")?;
            let (path, referenced_by) = delete_note(notes, name)?;
            Ok(json!({
                "ok": true,
                "deleted": file_name(name),
                "path": crate::short_path(&path),
                "referenced_by": referenced_by,
            }))
        }
        "get" => {
            let name = required_name(args, "get", "name")?;
            let _lock = notes_lock(notes, true).map_err(|error| match error.kind() {
                std::io::ErrorKind::NotFound => format!("笔记不存在：{}", file_name(name)),
                _ => format!("获取笔记读锁失败：{error}"),
            })?;
            if !valid_name(name) {
                return Err(name_error(name));
            }
            // 归档目录本身不是笔记：别把「目录读不了」报成读失败。
            let root = [notes.join(file_name(name)), notes.join(name)]
                .into_iter()
                .find(|path| path.is_dir());
            if let Some(root) = root {
                return Err(if is_archive_dir_name(&file_name(name)) {
                    format!(
                        "笔记不存在：{} 不是单篇笔记，而是归档目录；已归档于 {}，请用目录内的篇名 get",
                        file_name(name),
                        crate::short_path(&root)
                    )
                } else {
                    format!(
                        "笔记不存在：{} 是目录，不是单篇笔记：{}",
                        file_name(name),
                        crate::short_path(&root)
                    )
                });
            }
            match read_note(notes, name) {
                Ok((path, content)) => Ok(json!({
                    "name": file_name(name),
                    "path": crate::short_path(&path),
                    "bytes": content.len(),
                    "sha256": crate::sha256_hex(content.as_bytes()),
                    "content": content,
                })),
                // 根目录查不到先查归档目录：搬进 `Archive-*` 的笔记不再被误判成不存在。
                Err(error) => archived_note_receipt(notes, name, error),
            }
        }
        "search" => search_action_in(notes, args),
        "list" => {
            let offset = match args.get("offset") {
                None => 0,
                Some(value) => value
                    .as_u64()
                    .and_then(|offset| usize::try_from(offset).ok())
                    .ok_or("笔记列表 offset 须为非负整数")?,
            };
            list_action_in(notes, offset)
        }
        other => Err(format!(
            "未知 rumi_note action：{other}；支持 write|edit|rename|merge|delete|list|get|search"
        )),
    }
}

async fn request_remote_inner(
    host: String,
    port: u16,
    token: String,
    request: NoteToolRequest,
) -> Result<Value, String> {
    tokio::time::timeout(WAIT, async {
        let mut client = Client::connect_silent(&host, port, &token)
            .await
            .map_err(|error| format!("连接 Hub 失败：{error}"))?;
        match client.recv().await {
            Some(Ok(ServerMsg::Ok { .. })) => {}
            Some(Ok(ServerMsg::Err { message })) => return Err(message),
            Some(Ok(_)) => return Err("Hub 未确认 rumi_note 登录".into()),
            Some(Err(error)) => return Err(format!("Hub 登录读取失败：{error}")),
            None => return Err("Hub 已断开，未取得登录回执".into()),
        }
        let id = rumi_core::protocol::nid();
        client
            .send(ClientMsg::Note {
                id: id.clone(),
                action: request.action,
                args: request.args,
            })
            .await
            .map_err(|error| format!("笔记请求写出失败：{error}"))?;
        loop {
            match client.recv().await {
                Some(Ok(ServerMsg::NoteResult {
                    id: rid,
                    result,
                    error,
                })) if rid == id => {
                    if let Some(message) = error {
                        return Err(message);
                    }
                    return Ok(result.unwrap_or_else(|| json!({})));
                }
                Some(Ok(ServerMsg::Err { message })) => return Err(message),
                Some(Ok(_)) => {}
                Some(Err(error)) => return Err(format!("Hub 响应读取失败：{error}")),
                None => return Err("Hub 已断开，未取得笔记回执".into()),
            }
        }
    })
    .await
    .map_err(|_| "rumi_note 操作超时，结果未知；请稍后重试".to_string())?
}

fn request_from_args(args: &Value) -> NoteToolRequest {
    NoteToolRequest {
        action: args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        args: args.clone(),
    }
}

/// Await the Hub link directly when Rumi runs inside an async agent turn;
/// spawning a fresh OS thread and Tokio runtime per note call is needless.
pub(crate) async fn execute_routed_async(args: &Value) -> Result<Value, String> {
    let request = request_from_args(args);
    if HUB_DISPATCH.lock().unwrap().is_some() {
        return tokio::task::spawn_blocking(move || request_local(request))
            .await
            .map_err(|error| format!("rumi_note 执行任务失败：{error}"))?;
    }
    let connection = super::hub_link::current()
        .ok_or("当前进程没有 Rumi 连接，rumi_note 不可用")?;
    request_remote_inner(
        connection.host,
        connection.port,
        connection.token,
        request,
    )
    .await
}

pub(crate) fn execute_request_in(
    data: &Path,
    mut request: NoteToolRequest,
) -> Result<Value, String> {
    if request
        .args
        .get("action")
        .and_then(Value::as_str)
        .is_none_or(|action| action.is_empty())
    {
        request.args["action"] = Value::String(request.action);
    }
    if let Some(action) = request.args.get("action").and_then(Value::as_str) {
        if action.starts_with("decision_") {
            return crate::ledger::decision::execute_in(data, &request.args);
        }
    }
    execute_action_in(&data.join("notes"), &request.args)
}

impl Note {
    pub(crate) fn description() -> String {
        prompt::DESCRIPTION.into()
    }

    pub(crate) fn parameters() -> Value {
        let text = |description: &str| json!({"type": "string", "description": description});
        json!({
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["write", "edit", "rename", "merge", "delete", "list", "get", "search", "decision_list", "decision_show", "decision_propose"], "description": prompt::ACTION},
                "name": text(prompt::NAME),
                "query": text(prompt::QUERY),
                "offset": {"type": "integer", "minimum": 0, "description": "仅 list；续读使用上次的 next_offset"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 10, "description": prompt::LIMIT},
                "new_name": text(prompt::NEW_NAME),
                "sources": {"type": "array", "items": {"type": "string"}, "description": prompt::SOURCES},
                "target": text(prompt::TARGET),
                "content": text(prompt::CONTENT),
                "old_text": text(prompt::OLD_TEXT),
                "expected_sha256": text(prompt::EXPECTED_SHA256),
                "new_text": text(prompt::NEW_TEXT),
                "id": text(prompt::DECISION_ID),
                "scope": text(prompt::DECISION_SCOPE),
                "kind": {"type": "string", "enum": ["goal", "rule", "metric"], "description": prompt::DECISION_KIND},
                "title": text(prompt::DECISION_TITLE),
                "statement": text(prompt::DECISION_STATEMENT),
                "evidence": text(prompt::DECISION_EVIDENCE),
                "supersedes": text(prompt::DECISION_SUPERSEDES)
            },
            "required": ["action"]
        })
    }

}

#[cfg(test)]
mod tests {
    use super::*;
    use rumi_core::client::Client;
    use rumi_core::protocol::{ClientMsg, ServerMsg};
    use sha2::{Digest, Sha256};

    fn hex_digest(data: &[u8]) -> String {
        use std::fmt::Write;

        let digest = Sha256::digest(data);
        let mut out = String::with_capacity(digest.len() * 2);
        for byte in digest.iter() {
            let _ = write!(&mut out, "{byte:02x}");
        }
        out
    }

    fn temp_notes(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rumi-note-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    fn act(notes: &Path, args: Value) -> Result<Value, String> {
        execute_action_in(notes, &args)
    }

    fn list_names(value: &Value) -> Vec<&str> {
        value["notes"].as_array().expect("notes").iter()
            .filter_map(|item| item["name"].as_str()).collect()
    }

    #[test]
    fn note_lists_keep_archive_visibility_rule_priority_and_pagination() {
        let notes = temp_notes("filenames-and-pages");
        for name in ["aRchive-old.md", "Archive-.md", "r-guide.md"] {
            std::fs::write(notes.join(name), "---\npriority: 7\n---\nBody\n").unwrap();
        }
        let visible = list_action_in(&notes, 0).unwrap();
        assert_eq!(visible["total"], 2);
        assert_eq!((visible["notes"][0]["name"].as_str(), visible["notes"][0]["priority"].as_i64()), (Some("r-guide.md"), Some(7)));
        assert_eq!((visible["notes"][1]["name"].as_str(), visible["notes"][1]["priority"].as_i64()), (Some("Archive-.md"), Some(0)));
        let (all, total) = list_notes_with_total(&notes).unwrap();
        assert_eq!(total, 3);
        assert!(all.iter().any(|entry| entry.name == "aRchive-old.md"));
        std::fs::remove_dir_all(&notes).unwrap();

        let notes = temp_notes("list-pages");
        for i in 0..=MAX_LIST_ENTRIES {
            std::fs::write(notes.join(format!("P-{i:03}.md")), "").unwrap();
        }
        let first = act(&notes, json!({"action":"list"})).unwrap();
        assert_eq!(first["count"], MAX_LIST_ENTRIES);
        let second = act(&notes, json!({"action":"list","offset":first["next_offset"]})).unwrap();
        assert_eq!(second["count"].as_u64(), Some(1));
        assert!(second["next_offset"].is_null());
        // 同秒创建的文件按名字序；跨秒时按 mtime 序，分页只保证不重不漏，不锁死最后一条名字。
        let names: std::collections::BTreeSet<_> = first["notes"]
            .as_array()
            .unwrap()
            .iter()
            .chain(second["notes"].as_array().unwrap())
            .filter_map(|note| note["name"].as_str())
            .collect();
        assert_eq!(names.len(), MAX_LIST_ENTRIES + 1);
        std::fs::remove_dir_all(&notes).unwrap();

        let notes = temp_notes("list-meta");
        std::fs::write(notes.join("R-规则.md"), "---\nentry: true\nsummary: 规则摘要\n---\n正文").unwrap();
        std::fs::write(notes.join("P-项目.md"), "---\nsummary: 项目摘要\n---\n正文").unwrap();
        std::fs::write(notes.join("R-dictionary.md"),
            "| 词条 | 定义 | 来源 | 登记日 |\n| --- | --- | --- | --- |\n| 旧词 | 旧定义 | 手工 | 2026-01-01 |\n").unwrap();
        let value = list_action_in(&notes, 0).unwrap();
        let items = value["notes"].as_array().unwrap();
        let rule = items.iter().find(|item| item["name"] == "R-规则.md").unwrap();
        assert_eq!((&rule["hint"], &rule["entry"]["term"], &rule["entry"]["definition"]),
            (&json!("规则摘要"), &json!("规则"), &json!("规则摘要")));
        let project = items.iter().find(|item| item["name"] == "P-项目.md").unwrap();
        assert_eq!(project["hint"], "项目摘要");
        assert!(project["entry"].is_null());
        assert!(value["dictionary_entries"].as_array().unwrap().iter().any(|item| item["term"] == "旧词"));
        std::fs::remove_dir_all(&notes).unwrap();
    }

    #[test]
    fn write_edit_list_get_roundtrip_and_receipts_keep_behavior() {
        for data in [&b""[..], "你好, rumi 👋".as_bytes(), &[0, 159, 146, 150, 255, 13, 10]] {
            assert_eq!(crate::sha256_hex(data), hex_digest(data));
        }
        let notes = temp_notes("roundtrip");
        act(&notes, json!({"action":"write","name":"P-共享笔记","content":"第一版
第二行"})).unwrap();
        let first = act(&notes, json!({"action":"get","name":"P-共享笔记"})).unwrap();
        assert_eq!(first["bytes"], "第一版
第二行".len());
        assert_eq!(first["sha256"], crate::sha256_hex("第一版
第二行".as_bytes()));
        let edited = act(&notes, json!({
            "action":"edit","name":"P-共享笔记","old_text":"第一版","new_text":"第二版",
            "expected_sha256": first["sha256"],
        })).unwrap();
        assert_eq!(edited["bytes"], "第二版
第二行".len());
        let got = act(&notes, json!({"action":"get","name":"P-共享笔记"})).unwrap();
        assert_eq!(got["content"], "第二版
第二行");
        assert_eq!(got["sha256"], edited["sha256"], "回执 sha 要与盘上一致");
        assert_ne!(got["sha256"], first["sha256"]);
        assert!(list_names(&act(&notes, json!({"action":"list"})).unwrap()).contains(&"P-共享笔记.md"));
        std::fs::remove_dir_all(&notes).unwrap();
        let notes = temp_notes("archive-get");
        let archive = notes.join("Archive-2026-12-17");
        std::fs::create_dir_all(&archive).unwrap();
        std::fs::write(archive.join("P-已归档.md"), "归档正文").unwrap();
        std::fs::write(notes.join("P-在根.md"), "根正文").unwrap();
        let got = act(&notes, json!({"action":"get","name":"P-已归档"})).unwrap();
        assert_eq!((&got["content"], &got["archived"], &got["bytes"]),
            (&json!("归档正文"), &json!(true), &json!("归档正文".len())));
        assert_eq!(got["sha256"], crate::sha256_hex("归档正文".as_bytes()));
        assert!(got["archived_in"].as_str().unwrap().contains("Archive-2026-12-17"));
        assert!(got["hint"].as_str().unwrap().contains("已归档于"));
        let root = act(&notes, json!({"action":"get","name":"P-在根"})).unwrap();
        assert_eq!(root["content"], "根正文");
        assert!(root["archived"].is_null());
        let dir = act(&notes, json!({"action":"get","name":"Archive-2026-12-17"})).unwrap_err();
        assert!(dir.contains("已归档于") && dir.contains("Archive-2026-12-17"), "{dir}");
        let none = act(&notes, json!({"action":"get","name":"P-没有"})).unwrap_err();
        assert!(none.contains("笔记不存在"), "{none}");
        let other = notes.join("Archive-2026-12-18");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("P-已归档.md"), "另一份").unwrap();
        let many = act(&notes, json!({"action":"get","name":"P-已归档"})).unwrap_err();
        for want in ["已归档于", "Archive-2026-12-17", "Archive-2026-12-18"] {
            assert!(many.contains(want), "{many}");
        }
        assert_eq!(std::fs::read_to_string(archive.join("P-已归档.md")).unwrap(), "归档正文");
        std::fs::remove_dir_all(&notes).unwrap();
    }

    #[test]
    fn edit_failures_distinguish_conflict_bad_excerpt_and_target_area() {
        let notes = temp_notes("edit-errors");
        let content = "# 标题
目标行 原文
另一行 原文";
        act(&notes, json!({"action":"write","name":"P-笔记","content":content})).unwrap();
        let got = act(&notes, json!({"action":"get","name":"P-笔记"})).unwrap();
        let sha = got["sha256"].as_str().unwrap().to_string();
        let edit = |args: Value| act(&notes, args).unwrap_err();
        let with_sha = |old: &str| edit(json!({"action":"edit","name":"P-笔记","old_text":old,
            "new_text":"修改","expected_sha256":sha}));

        let multi = with_sha("原文");
        for want in ["出现 2 次", "目标区首行", "第2行「目标行 原文」", "第3行「另一行 原文」",
            &format!("bytes={}", content.len()), &sha] {
            assert!(multi.contains(want), "{multi}");
        }
        let missing = with_sha("目标行 原文中");
        assert!(missing.contains("未找到") && missing.contains("第2行「目标行 原文」"), "{missing}");
        assert!(!missing.contains("正文不应回显"));
        let stale = edit(json!({"action":"edit","name":"P-笔记","old_text":"目标行 原文",
            "new_text":"修改","expected_sha256":"0".repeat(64)}));
        assert!(stale.contains("版本冲突") && stale.contains("第2行「目标行 原文」"), "{stale}");
        let no_sha = edit(json!({"action":"edit","name":"P-笔记","old_text":"目标行","new_text":"改写"}));
        assert!(no_sha.contains("需要 expected_sha256") && no_sha.contains("带上该 sha256 重发即可"), "{no_sha}");
        let parsed = no_sha.split("sha256=").nth(1).expect("sha256=<hex>")
            .chars().take_while(|ch| ch.is_ascii_hexdigit()).collect::<String>();
        assert_eq!((parsed.len(), &parsed == &sha), (64, true), "{no_sha}");
        assert_eq!(std::fs::read_to_string(notes.join("P-笔记.md")).unwrap(), content);
        std::fs::remove_dir_all(&notes).unwrap();
    }

    #[test]
    fn concurrent_edits_from_one_version_cannot_both_commit() {
        let notes = temp_notes("concurrent");
        let get = json!({"action":"get","name":"P-并发"});
        act(&notes, json!({"action":"write","name":"P-并发","content":"left right"})).unwrap();
        let initial = act(&notes, get.clone()).unwrap();
        let start = std::sync::Barrier::new(2);
        let (left, right) = std::thread::scope(|scope| {
            let edit = |old, new| {
                start.wait();
                act(&notes, json!({"action":"edit","name":"P-并发","old_text":old,"new_text":new,
                    "expected_sha256":initial["sha256"]}))
            };
            let left = scope.spawn(move || edit("left", "LEFT"));
            let right = edit("right", "RIGHT");
            (left.join().unwrap(), right)
        });
        let actual = act(&notes, get).unwrap();
        match (left, right) {
            (Ok(_), Err(error)) => assert!(error.contains("版本冲突") && actual["content"] == "LEFT right", "{error}"),
            (Err(error), Ok(_)) => assert!(error.contains("版本冲突") && actual["content"] == "left RIGHT", "{error}"),
            other => panic!("同一版本只许提交一次：{other:?}"),
        }
        std::fs::remove_dir_all(&notes).unwrap();
    }

    async fn wait_login(client: &mut Client) {
        match client.recv().await {
            Some(Ok(ServerMsg::Ok { .. })) => {}
            other => panic!("登录回执异常: {other:?}"),
        }
    }

    async fn wait_note_result(client: &mut Client, id: &str) -> Result<Value, String> {
        loop {
            match client.recv().await {
                Some(Ok(ServerMsg::NoteResult { id: rid, result, error })) if rid == id => {
                    return match error { Some(error) => Err(error), None => Ok(result.expect("note 回执缺结果")) };
                }
                Some(Ok(_)) => {}
                Some(Err(error)) => panic!("读取 hub 回执失败: {error}"),
                None => panic!("hub 连接提前断开"),
            }
        }
    }

    async fn send_note(client: &mut Client, id: &str, action: &str, args: Value) -> Result<Value, String> {
        client.send(ClientMsg::Note { id: id.into(), action: action.into(), args }).await.unwrap();
        wait_note_result(client, id).await
    }

    #[test]
    fn note_search_matches_name_summary_body_and_skips_archived() {
        let notes = temp_notes("search");
        std::fs::write(
            notes.join("R-任务机制.md"),
            "---\nsummary: 任务卡与超限处理\nscope: global\n---\n## 收口\n超限只收口，不自动建卡。\n先查实时进程再下结论。\n",
        ).unwrap();
        std::fs::write(
            notes.join("A-通用-笔记骨架与内化退化.md"),
            "---\nsummary: 笔记骨架与分层\nscope: global\n---\n内化前先查引用，退化前先归档。\n",
        ).unwrap();
        std::fs::write(
            notes.join("P-项目.md"),
            "---\nsummary: 项目概况\n---\n这里讨论任务推进和笔记整理。\n",
        ).unwrap();
        std::fs::write(
            notes.join("Archive-old.md"),
            "---\nsummary: 任务归档\n---\n内化退化旧稿。\n",
        ).unwrap();

        let by_name = act(&notes, json!({"action":"search","query":"任务机制"})).unwrap();
        assert_eq!(by_name["results"][0]["name"], "R-任务机制.md");
        assert!(by_name["results"][0]["matched_in"].as_array().unwrap().contains(&json!("name")));

        let by_summary = act(&notes, json!({"action":"search","query":"超限处理"})).unwrap();
        assert_eq!(by_summary["results"][0]["name"], "R-任务机制.md");
        assert!(by_summary["results"][0]["matched_in"].as_array().unwrap().contains(&json!("summary")));

        let by_body = act(&notes, json!({"action":"search","query":"先查引用"})).unwrap();
        assert_eq!(by_body["results"][0]["name"], "A-通用-笔记骨架与内化退化.md");
        assert!(by_body["results"][0]["snippet"].as_str().unwrap().contains("先查引用"));
        assert!(by_body["results"][0]["matched_in"].as_array().unwrap().contains(&json!("body")));

        // 中文查询补二字片段，不要求原文写成一整串；归档篇不进入检索。
        let by_bigrams = act(&notes, json!({"action":"search","query":"内化、退化"})).unwrap();
        assert_eq!(by_bigrams["total"], 1);
        assert_eq!(by_bigrams["results"][0]["name"], "A-通用-笔记骨架与内化退化.md");

        let limited = act(&notes, json!({"action":"search","query":"任务","limit":1})).unwrap();
        assert_eq!(limited["count"], 1);
        assert_eq!(limited["results"].as_array().unwrap().len(), 1);
        assert!(limited["total"].as_u64().unwrap() >= 2);

        let before = std::fs::read_to_string(notes.join("R-任务机制.md")).unwrap();
        let _ = act(&notes, json!({"action":"search","query":"超限处理"})).unwrap();
        assert_eq!(std::fs::read_to_string(notes.join("R-任务机制.md")).unwrap(), before, "search 只读");
        std::fs::remove_dir_all(&notes).unwrap();
    }

    #[test]
    fn note_search_validates_query_limit_and_exposes_schema() {
        let notes = temp_notes("search-validation");
        assert!(act(&notes, json!({"action":"search"})).is_err());
        assert!(act(&notes, json!({"action":"search","query":"  "})).is_err());
        assert!(act(&notes, json!({"action":"search","query":"笔记","limit":0})).is_err());
        assert!(act(&notes, json!({"action":"search","query":"笔记","limit":11})).is_err());
        assert!(act(&notes, json!({"action":"search","query":"笔记","limit":"5"})).is_err());
        let none = act(&notes, json!({"action":"search","query":"不存在"})).unwrap();
        assert_eq!(none["count"], 0);
        assert_eq!(none["total"], 0);
        assert!(none["results"].as_array().unwrap().is_empty());
        let schema = Note::parameters();
        assert!(schema["properties"]["action"]["enum"].as_array().unwrap().contains(&json!("search")));
        assert!(schema["properties"]["query"].is_object());
        assert_eq!(schema["properties"]["limit"]["maximum"], 10);
        std::fs::remove_dir_all(&notes).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hub_note_roundtrip_across_two_clients() {
        let data = temp_notes("hub-roundtrip");
        let hub = crate::hub::start_hub("127.0.0.1", 0, String::new(), data.clone()).await.expect("启动 hub");
        let port = hub.addr.port();
        let mut a = Client::connect_silent("127.0.0.1", port, "").await.expect("A 连接 hub");
        wait_login(&mut a).await;
        let mut b = Client::connect_silent("127.0.0.1", port, "").await.expect("B 连接 hub");
        wait_login(&mut b).await;

        send_note(&mut a, "a-write", "write", json!({"action":"write","name":"P-共享","content":"跨端内容"})).await.unwrap();
        let listed = send_note(&mut b, "b-list", "list", json!({"action":"list"})).await.unwrap();
        assert!(list_names(&listed).contains(&"P-共享.md"), "B 端应看见 A 写入");
        let searched = send_note(&mut b, "b-search", "search", json!({"action":"search","query":"跨端"})).await.unwrap();
        assert_eq!(searched["count"], 1);
        assert_eq!(searched["results"][0]["name"], "P-共享.md");
        let got = send_note(&mut b, "b-get", "get", json!({"action":"get","name":"P-共享"})).await.unwrap();
        assert_eq!(got["content"], "跨端内容");
        send_note(&mut a, "a-update", "write", json!({"name":"P-共享","content":"跨端内容
A 的追加"})).await.unwrap();
        let error = send_note(&mut b, "b-edit", "edit", json!({
            "name":"P-共享","old_text":"跨端内容","new_text":"B 的修改","expected_sha256":got["sha256"],
        })).await.unwrap_err();
        let current = "跨端内容
A 的追加";
        assert!(error.contains("版本冲突"), "{error}");
        assert!(error.contains(&crate::sha256_hex(current.as_bytes())), "{error}");
        assert!(error.contains(&format!("bytes={}", current.len())), "{error}");
        assert_eq!(std::fs::read_to_string(data.join("notes/P-共享.md")).unwrap(), current);
        hub.shutdown().await;
        std::fs::remove_dir_all(&data).unwrap();
    }

}
