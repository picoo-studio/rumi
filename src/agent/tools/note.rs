//! `rumi_note`：持久笔记，根固定为 `{data}/notes/`（默认 `~/.rumi/notes/`）。
//!
//! 职责单一：只管笔记（含日记）的写入、修改、改名、合并、删除、列表、读取。
//! - 不碰其他路径：任意文件读写是工作区 `read`/`write`/`edit` 的职责；本工具的名字不允许含路径分隔符，无法穿越出 notes 根。
//! - 这也是用户要求记下的规则或长期约定的入口；不要写进 执行器职责。
//! - 可复用的知识一律进这里：执行器短描述有上限，超长拒写只会提示改用本工具。
//! - 不做任务状态：那是 `rumi_task` 的地盘。
//! `write` 新建或整篇覆盖；`edit` 按原文精确替换一处；`rename` 整理名字；`merge` 多篇合成一篇；`delete` 删除不要的笔记；`get` 读全文；`list` 列目录。
//! `rename`/`merge` 会同步其他笔记里对旧名的引用；`delete` 只列出仍引用它的笔记，不自动改。

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use std::{net::IpAddr, str::FromStr};

use rumi_core::client::Client;
use rumi_core::protocol::{ClientMsg, ServerMsg};
use serde_json::{json, Value};
use crate::agent::rule_notes;
use crate::note_name::{self, stem};
use crate::prompts::tools::note as prompt;

pub struct Note;

const WAIT: Duration = Duration::from_secs(10);

struct Connection {
    host: String,
    port: u16,
    token: String,
}

pub(crate) type HubDispatch = Arc<dyn Fn(NoteToolRequest) -> Result<Value, String> + Send + Sync>;
static HUB_DISPATCH: Mutex<Option<HubDispatch>> = Mutex::new(None);
static CONNECTION: OnceLock<Connection> = OnceLock::new();

#[derive(Debug, Clone)]
pub(crate) struct NoteToolRequest {
    pub action: String,
    pub args: Value,
}

const MAX_NAME_BYTES: usize = 120;
/// 单篇硬上限：notes 是注入与召回层，不是存储层；大块文本放工作区文件。
const MAX_CONTENT_BYTES: usize = 32 * 1024;
/// 软告警阈值：写入照常成功，只在结果里提示拆分。
const WARN_CONTENT_BYTES: usize = 5 * 1024;
const MAX_READ_BYTES: usize = 128 * 1024;
const MAX_LIST_ENTRIES: usize = 200;
/// 篇数硬上限：达到后只允许覆盖已有笔记，不阻断改名与合并的内部写入。
const MAX_NOTES: usize = 500;
/// R- 规则笔记正文的软阈值：与 P- 同为 5KB（R-笔记规范 §五 的拆篇线）。
const WARN_RULE_BYTES: usize = 5 * 1024;
/// P- 项目笔记的软阈值：与通用阈值同为 5KB，超线只报 P- 一条；先删冗余，再按概念拆篇。
const WARN_PROJECT_BYTES: usize = 5 * 1024;
/// 目录总量软预算。
const WARN_DIR_BYTES: u64 = 4 * 1024 * 1024;

/// 进程数据目录；hub 未 set 时按 env/HOME 解析（与 任务与定时 工具一致）。
pub(crate) fn notes_dir() -> PathBuf {
    crate::data_dir_or_default().join("notes")
}

pub(crate) fn configure(host: &str, port: u16, token: &str) {
    CONNECTION.get_or_init(|| Connection {
        host: normalize_host(host),
        port,
        token: token.into(),
    });
}

fn normalize_host(host: &str) -> String {
    let host = host.trim().trim_matches(['[', ']']).to_string();
    if IpAddr::from_str(&host).is_ok_and(|ip| ip.is_unspecified()) {
        "127.0.0.1".into()
    } else {
        host
    }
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

#[cfg(test)]
pub(crate) fn create_note_once(notes: &Path, name: &str, content: &str) -> Result<(), String> {
    if !valid_name(name) {
        return Err(name_error(name));
    }
    std::fs::create_dir_all(notes).map_err(|e| format!("创建笔记目录失败：{e}"))?;
    let _lock = notes_lock(notes, false).map_err(|e| format!("获取笔记写锁失败：{e}"))?;
    let path = notes.join(file_name(name));
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() => {
            let existing =
                std::fs::read_to_string(&path).map_err(|e| format!("读取已有笔记失败：{e}"))?;
            if existing == content {
                return Ok(());
            }
            return Err("同名笔记已有不同内容，未覆盖".into());
        }
        Ok(_) => return Err("同名路径不是普通笔记，未覆盖".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("检查笔记路径失败：{e}")),
    }
    if notes_stats(notes).count >= MAX_NOTES {
        return Err(format!("notes 已有 {MAX_NOTES} 篇，无法新建"));
    }
    write_note(notes, name, content).map(|_| ())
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
                "P- 项目笔记已 {bytes} 字节，超过 5KB（{WARN_PROJECT_BYTES} 字节）；先删冗余，把独立议题拆成自己的 P- 篇，禁开「<名>-续」"
            ));
        }
    } else if is_rule_name(&file) {
        if bytes > WARN_RULE_BYTES {
            warns.push(format!(
                "R- 规则笔记已 {bytes} 字节，超过 5KB（{WARN_RULE_BYTES} 字节）；先删冗余、再按概念拆成独立篇，禁开「<名>-续」"
            ));
        }
    } else if bytes > WARN_CONTENT_BYTES {
        warns.push(format!(
            "已 {bytes} 字节，超过 5KB（{WARN_CONTENT_BYTES} 字节）；notes 是召回层，先删冗余再按概念拆篇，大块文本请放工作区文件"
        ));
    }
    let stats = notes_stats(notes);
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
    const LIMIT: usize = 80;
    let trimmed = line.trim();
    if trimmed.chars().count() <= LIMIT {
        trimmed.to_string()
    } else {
        let head: String = trimmed.chars().take(LIMIT).collect();
        format!("{head}…")
    }
}

/// 归档目录：`notes/` 下的 `Archive-*` 子目录，整篇搬进去后根目录就查不到。
fn is_archive_dir_name(name: &str) -> bool {
    name.get(..8)
        .is_some_and(|head| head.eq_ignore_ascii_case("Archive-"))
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

/// frontmatter `links:` 的跳转登记：`<kind> <ref>`，多组用分号或逗号隔开。
///
/// kind 对齐任务外链的取值（note / task / url）；认不出的整条丢掉，
/// 不因为一行写坏就把整篇笔记的入口藏起来。
pub(crate) fn note_links(content: &str) -> Vec<(String, String)> {
    let (fields, _body) = rule_notes::split_frontmatter(content);
    let Some(raw) = fields.get("links") else {
        return Vec::new();
    };
    let mut links = Vec::new();
    for entry in raw.split(|ch: char| ch == ';' || ch == ',') {
        let mut parts = entry.split_whitespace();
        let Some(kind) = parts.next() else {
            continue;
        };
        let target = parts.collect::<Vec<_>>().join(" ");
        if target.is_empty() {
            continue;
        }
        links.push((kind.to_ascii_lowercase(), target));
    }
    links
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
    Ok(json!({
        "root": crate::short_path(notes),
        "count": entries.len(),
        "total": total,
        "next_offset": (end < total).then_some(end),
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
    }))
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

fn execute_action_in(notes: &Path, args: &Value) -> Result<Value, String> {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .ok_or("rumi_note 需要 action：write|edit|rename|merge|delete|list|get")?;
    // 改名和合并也会写其他笔记的引用，必须与单篇编辑共用同一把锁。
    let _lock = match action {
        "edit" | "rename" | "merge" | "delete" => {
            Some(notes_lock(notes, false).map_err(|e| format!("获取笔记写锁失败：{e}"))?)
        }
        _ => None,
    };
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
            std::fs::create_dir_all(notes).map_err(|e| format!("创建笔记目录失败：{e}"))?;
            let _lock = notes_lock(notes, false).map_err(|e| format!("获取笔记写锁失败：{e}"))?;
            let existed = notes.join(file_name(name)).is_file();
            if !existed && notes_stats(notes).count >= MAX_NOTES {
                return Err(format!(
                    "notes 已有 {MAX_NOTES} 篇，达到硬上限；请归档或删除后再新建"
                ));
            }
            let path = write_note(notes, name, content)?;
            let mut out = json!({
                "ok": true,
                "path": crate::short_path(&path),
                "created": !existed,
                "bytes": std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0),
            });
            attach_warnings(&mut out, notes, name, content.len());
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
            let expected_sha256 = args
                .get("expected_sha256")
                .and_then(Value::as_str)
                .filter(|sha| sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit()))
                .ok_or_else(|| missing_expected_sha256_error(notes, name, old_text))?;
            let (path, bytes, sha256) =
                edit_note(notes, name, old_text, new_text, expected_sha256)?;
            let mut out = json!({
                "ok": true,
                "path": crate::short_path(&path),
                "bytes": bytes,
                "sha256": sha256,
                "created": false,
            });
            attach_warnings(&mut out, notes, name, bytes);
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
            let target = args
                .get("target")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .ok_or("rumi_note merge 需要 target")?;
            let content = args
                .get("content")
                .and_then(Value::as_str)
                .ok_or("rumi_note merge 需要 content")?;
            let (path, deleted, updated_refs) = merge_notes(notes, &sources, target, content)?;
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
            attach_warnings(&mut out, notes, target, content.len());
            Ok(out)
        }
        "delete" => {
            let name = args
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .ok_or("rumi_note delete 需要 name")?;
            let (path, referenced_by) = delete_note(notes, name)?;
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
            "未知 rumi_note action：{other}；支持 write|edit|rename|merge|delete|list|get"
        )),
    }
}

fn is_remote_unavailable(error: &str) -> bool {
    [
        "连接 Hub 失败：",
        "Hub 登录读取失败：",
        "Hub 已断开",
        "Hub 未确认",
        "rumi_note 操作超时",
    ]
    .iter()
    .any(|token| error.contains(token))
}

fn request_remote(request: NoteToolRequest) -> Result<Value, String> {
    let connection = CONNECTION
        .get()
        .ok_or("当前进程没有 Rumi 连接，rumi_note 不可用")?;
    let host = connection.host.clone();
    let port = connection.port;
    let token = connection.token.clone();
    super::run_async_in_new_thread(
        "rumi_note 运行时创建失败",
        "rumi_note 线程异常退出",
        move || request_remote_inner(host, port, token, request),
    )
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

fn execute_routed(args: &Value, prefer_remote: bool) -> Result<Value, String> {
    if prefer_remote {
        let request = NoteToolRequest {
            action: args
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            args: args.clone(),
        };
        if HUB_DISPATCH.lock().unwrap().is_some() {
            return request_local(request);
        }
        if CONNECTION.get().is_some() {
            let is_edit = request.action == "edit";
            match request_remote(request) {
                Ok(result) => return Ok(result),
                Err(error) if is_edit || !is_remote_unavailable(&error) => return Err(error),
                Err(_) => {}
            }
        }
    }
    execute_action_in(&notes_dir(), args)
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
    execute_action_in(&data.join("notes"), &request.args)
}

pub(crate) fn list_notes_for_ui(remote: bool) -> Result<(Vec<NoteEntry>, usize), String> {
    if !remote {
        return list_notes_with_total(&notes_dir());
    }
    let mut offset = 0;
    let mut entries = Vec::new();
    loop {
        let out = execute_routed(&json!({"action":"list","offset":offset}), true)?;
        let notes = out
            .get("notes")
            .and_then(Value::as_array)
            .ok_or("远端笔记列表缺少 notes")?;
        let total = out
            .get("total")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(notes.len());
        for item in notes {
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .ok_or("远端笔记列表字段无效：name")?;
            let bytes = item
                .get("bytes")
                .and_then(Value::as_u64)
                .ok_or("远端笔记列表字段无效：bytes")?;
            let mtime = item
                .get("mtime")
                .and_then(Value::as_i64)
                .ok_or("远端笔记列表字段无效：mtime")?;
            let priority = item.get("priority").and_then(Value::as_i64).unwrap_or(0);
            entries.push(NoteEntry {
                name: name.to_string(),
                bytes,
                mtime,
                priority,
            });
        }
        match out["next_offset"].as_u64() {
            Some(next) if next > offset => offset = next,
            Some(_) => return Err("远端笔记列表的续读位置未前进".into()),
            None => return Ok((entries, total)),
        }
    }
}

pub(crate) fn read_note_for_ui(remote: bool, name: &str) -> Result<String, String> {
    if !remote {
        return read_note(&notes_dir(), name).map(|(_, content)| content);
    }
    let out = execute_routed(&json!({"action":"get","name":name}), true)?;
    out.get("content")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| "远端笔记回执缺少 content".to_string())
}

impl super::Tool for Note {
    fn name(&self) -> &'static str {
        "rumi_note"
    }

    fn description(&self) -> String {
        prompt::DESCRIPTION.into()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["write", "edit", "rename", "merge", "delete", "list", "get"],
                    "description": prompt::ACTION
                },
                "name": {
                    "type": "string",
                    "description": prompt::NAME
                },
                "offset": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "仅 list；续读使用上次的 next_offset"
                },
                "new_name": {
                    "type": "string",
                    "description": prompt::NEW_NAME
                },
                "sources": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": prompt::SOURCES
                },
                "target": {
                    "type": "string",
                    "description": prompt::TARGET
                },
                "content": {
                    "type": "string",
                    "description": prompt::CONTENT
                },
                "old_text": {
                    "type": "string",
                    "description": prompt::OLD_TEXT
                },
                "expected_sha256": {
                    "type": "string",
                    "description": prompt::EXPECTED_SHA256
                },
                "new_text": {
                    "type": "string",
                    "description": prompt::NEW_TEXT
                }
            },
            "required": ["action"]
        })
    }

    fn call(&self, args: &Value) -> Result<Value, String> {
        execute_routed(args, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumi_core::client::Client;
    use rumi_core::protocol::{ClientMsg, ServerMsg};
    use sha2::{Digest, Sha256};

    fn temp_notes(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rumi-note-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    fn expected_sha256(data: &[u8]) -> String {
        format!("{:x}", Sha256::digest(data))
    }

    #[test]
    fn sha256_hex_matches_direct_digest_format() {
        let empty = b"";
        assert_eq!(crate::sha256_hex(empty), expected_sha256(empty));

        let utf8 = "你好, rumi 👋";
        assert_eq!(
            crate::sha256_hex(utf8.as_bytes()),
            expected_sha256(utf8.as_bytes())
        );

        let bytes = [0_u8, 159, 146, 150, 255, 13, 10];
        assert_eq!(crate::sha256_hex(&bytes), expected_sha256(&bytes));
    }

    /// 5KB 线：过线要在写入回执里就提示拆篇，等不到 8KB 才说话。
    #[test]
    fn note_over_five_kb_warns_about_splitting() {
        let notes = temp_notes("warn");
        let body = format!("## 1 探针\n\n{}", "填充正文。".repeat(600));
        std::fs::write(notes.join("R-探针.md"), &body).expect("写笔记");
        let bytes = body.len();
        assert!(
            bytes > 5 * 1024 && bytes < MAX_CONTENT_BYTES,
            "样本要落在两条线之间：{bytes}"
        );
        let warns = write_warnings(&notes, "R-探针", bytes);
        assert!(
            warns.iter().any(|warn| warn.contains("5KB")),
            "过 5KB 就该提示拆篇：{warns:?}"
        );
    }

    #[test]
    fn note_lists_keep_archive_visibility_and_rule_priority() {
        let notes = temp_notes("filename-prefixes");
        for name in ["aRchive-old.md", "Archive-.md", "r-guide.md"] {
            std::fs::write(notes.join(name), "---\npriority: 7\n---\nBody\n").unwrap();
        }

        let visible = list_action_in(&notes, 0).unwrap();
        assert_eq!(visible["total"], 2);
        assert_eq!(visible["notes"][0]["name"], "r-guide.md");
        assert_eq!(visible["notes"][0]["priority"], 7);
        assert_eq!(visible["notes"][1]["name"], "Archive-.md");
        assert_eq!(visible["notes"][1]["priority"], 0);

        let (all, total) = list_notes_with_total(&notes).unwrap();
        assert_eq!(total, 3);
        assert!(all.iter().any(|entry| entry.name == "aRchive-old.md"));
        std::fs::remove_dir_all(&notes).unwrap();
    }

    #[test]
    fn note_list_continues_past_the_first_page() {
        let notes = temp_notes("list-pages");
        for i in 0..=MAX_LIST_ENTRIES {
            std::fs::write(notes.join(format!("P-{i:03}.md")), "").unwrap();
        }
        let first = execute_action_in(&notes, &json!({"action":"list"})).unwrap();
        assert_eq!(first["count"], MAX_LIST_ENTRIES);
        let second = execute_action_in(
            &notes,
            &json!({"action":"list","offset":first["next_offset"]}),
        )
        .unwrap();
        assert_eq!(second["notes"][0]["name"], "P-200.md");
        assert_eq!(second["count"], 1);
        assert!(second["next_offset"].is_null());
        std::fs::remove_dir_all(&notes).unwrap();
    }

    #[test]
    fn write_edit_list_get_roundtrip_keeps_behavior() {
        let notes = temp_notes("roundtrip");
        execute_action_in(
            &notes,
            &json!({
                "action":"write",
                "name":"P-共享笔记",
                "content":"第一版"
            }),
        )
        .expect("write");
        let first = execute_action_in(&notes, &json!({"action":"get","name":"P-共享笔记"}))
            .expect("get before edit");
        assert_eq!(first["bytes"], "第一版".len());
        assert_eq!(first["sha256"], crate::sha256_hex("第一版".as_bytes()));

        execute_action_in(
            &notes,
            &json!({
                "action":"edit",
                "name":"P-共享笔记",
                "old_text":"第一版",
                "new_text":"第二版",
                "expected_sha256": first["sha256"],
            }),
        )
        .expect("edit");

        let listed = execute_action_in(&notes, &json!({"action":"list"})).expect("list");
        let names: Vec<_> = listed
            .get("notes")
            .and_then(Value::as_array)
            .expect("notes")
            .iter()
            .filter_map(|item| item.get("name").and_then(Value::as_str))
            .collect();
        assert!(names.contains(&"P-共享笔记.md"));

        let got = execute_action_in(
            &notes,
            &json!({
                "action":"get",
                "name":"P-共享笔记"
            }),
        )
        .expect("get");
        assert_eq!(got.get("content").and_then(Value::as_str), Some("第二版"));
        assert_ne!(got["sha256"], first["sha256"]);
        let _ = std::fs::remove_dir_all(&notes);
    }

    #[test]
    fn edit_diagnostics_distinguish_conflict_from_bad_excerpt() {
        let notes = temp_notes("bad-excerpt");
        let content = "正文不应回显\n重复 重复";
        execute_action_in(
            &notes,
            &json!({"action":"write","name":"P-笔记","content":content}),
        )
        .unwrap();
        let got = execute_action_in(&notes, &json!({"action":"get","name":"P-笔记"})).unwrap();
        let edit = |old_text, version: Value| {
            execute_action_in(
                &notes,
                &json!({"action":"edit","name":"P-笔记","old_text":old_text,
                       "new_text":"修改","expected_sha256":version}),
            )
            .unwrap_err()
        };
        for (old_text, reason) in [("无此段", "未找到"), ("重复", "出现 2 次")] {
            let error = edit(old_text, got["sha256"].clone());
            assert!(error.contains(reason), "{error}");
            assert!(
                error.contains(&format!("bytes={}", content.len())),
                "{error}"
            );
            assert!(error.contains(got["sha256"].as_str().unwrap()), "{error}");
            assert!(!error.contains("正文不应回显"));
        }
        let missing_sha = edit("正文", Value::Null);
        assert!(
            missing_sha.contains("需要 expected_sha256"),
            "{missing_sha}"
        );
        assert!(
            missing_sha.contains(&format!("bytes={}", content.len())),
            "{missing_sha}"
        );
        assert!(
            missing_sha.contains("带上该 sha256 重发即可"),
            "{missing_sha}"
        );
        let sha = missing_sha
            .split("sha256=")
            .nth(1)
            .expect("error should contain sha256=<hex>")
            .chars()
            .take_while(|ch| ch.is_ascii_hexdigit())
            .collect::<String>();
        assert_eq!(sha.len(), 64, "{missing_sha}");
        assert_eq!(
            std::fs::read_to_string(notes.join("P-笔记.md")).unwrap(),
            content
        );
        let _ = std::fs::remove_dir_all(&notes);
    }

    #[test]
    fn concurrent_edits_from_one_version_cannot_both_commit() {
        let notes = temp_notes("concurrent");
        let get = json!({"action":"get","name":"P-并发"});
        execute_action_in(
            &notes,
            &json!({"action":"write","name":"P-并发","content":"left right"}),
        )
        .unwrap();
        let initial = execute_action_in(&notes, &get).unwrap();
        let start = std::sync::Barrier::new(2);
        let (left, right) = std::thread::scope(|scope| {
            let edit = |old, new| {
                start.wait();
                execute_action_in(
                    &notes,
                    &json!({"action":"edit","name":"P-并发","old_text":old,"new_text":new,
                            "expected_sha256":initial["sha256"]}),
                )
            };
            let left = scope.spawn(move || edit("left", "LEFT"));
            let right = edit("right", "RIGHT");
            (left.join().unwrap(), right)
        });
        let actual = execute_action_in(&notes, &get).unwrap();
        match (left, right) {
            (Ok(_), Err(error)) => {
                assert!(error.contains("版本冲突"), "{error}");
                assert_eq!(actual["content"], "LEFT right");
            }
            (Err(error), Ok(_)) => {
                assert!(error.contains("版本冲突"), "{error}");
                assert_eq!(actual["content"], "left RIGHT");
            }
            other => panic!("同一版本只许提交一次：{other:?}"),
        }
        let _ = std::fs::remove_dir_all(&notes);
    }

    /// 成功回执要能自证「改没改、改成什么」：字节数与 sha256 都在回执里。
    #[test]
    fn edit_success_receipt_reports_bytes_and_sha256() {
        let notes = temp_notes("edit-receipt");
        execute_action_in(
            &notes,
            &json!({"action":"write","name":"P-回执","content":"第一版\n第二行"}),
        )
        .unwrap();
        let got = execute_action_in(&notes, &json!({"action":"get","name":"P-回执"})).unwrap();
        let edited = execute_action_in(
            &notes,
            &json!({
                "action":"edit","name":"P-回执","old_text":"第一版","new_text":"第二版",
                "expected_sha256": got["sha256"],
            }),
        )
        .expect("edit");
        let expected = "第二版\n第二行";
        assert_eq!(edited["bytes"], expected.len());
        assert_eq!(edited["sha256"], crate::sha256_hex(expected.as_bytes()));
        let after = execute_action_in(&notes, &json!({"action":"get","name":"P-回执"})).unwrap();
        assert_eq!(after["sha256"], edited["sha256"], "回执 sha 要与盘上一致");
        assert_eq!(after["bytes"], edited["bytes"]);
        let _ = std::fs::remove_dir_all(&notes);
    }

    /// 失败回执带字节数、sha256 与目标区首行：分得清「被别的执行器改掉」和「自己抄错原文」。
    #[test]
    fn edit_failure_receipts_carry_target_area_first_line() {
        let notes = temp_notes("edit-target-area");
        let content = "# 标题\n目标行 原文\n另一行 原文";
        execute_action_in(
            &notes,
            &json!({"action":"write","name":"P-诊断","content":content}),
        )
        .unwrap();
        let got = execute_action_in(&notes, &json!({"action":"get","name":"P-诊断"})).unwrap();
        let sha = got["sha256"].as_str().unwrap().to_string();
        let edit = |old_text: &str, expected: &str| {
            execute_action_in(
                &notes,
                &json!({"action":"edit","name":"P-诊断","old_text":old_text,
                       "new_text":"改写","expected_sha256":expected}),
            )
            .unwrap_err()
        };

        // 多处命中：目标区首行给命中处所在行，调用方能据此把原文加长到唯一。
        let multi = edit("原文", &sha);
        assert!(multi.contains("目标区首行"), "{multi}");
        assert!(multi.contains("第2行「目标行 原文」"), "{multi}");
        assert!(multi.contains("第3行「另一行 原文」"), "{multi}");
        assert!(multi.contains(&format!("bytes={}", content.len())), "{multi}");
        assert!(multi.contains(&sha), "{multi}");

        // 未命中：取最相近的一行，看得出是别人改过还是自己抄错。
        let missing = edit("目标行 原文中", &sha);
        assert!(missing.contains("目标区首行"), "{missing}");
        assert!(missing.contains("第2行「目标行 原文」"), "{missing}");
        assert!(missing.contains(&sha), "{missing}");

        // 版本冲突：同样带目标区首行。
        let stale = "0".repeat(64);
        let conflict = edit("目标行", &stale);
        assert!(conflict.contains("版本冲突"), "{conflict}");
        assert!(conflict.contains("目标区首行"), "{conflict}");
        assert!(conflict.contains("第2行「目标行 原文」"), "{conflict}");

        // 缺 expected_sha256 的回执也带诊断。
        let no_sha = execute_action_in(
            &notes,
            &json!({"action":"edit","name":"P-诊断","old_text":"目标行","new_text":"改写"}),
        )
        .unwrap_err();
        assert!(no_sha.contains("目标区首行"), "{no_sha}");
        assert!(no_sha.contains("第2行「目标行 原文」"), "{no_sha}");

        // 全部失败路径都不落盘。
        assert_eq!(
            std::fs::read_to_string(notes.join("P-诊断.md")).unwrap(),
            content
        );
        let _ = std::fs::remove_dir_all(&notes);
    }

    /// get 对搬进 `Archive-*` 目录的笔记返回正文与归档位置，不再只报「笔记不存在」。
    #[test]
    fn get_falls_back_to_archive_directory() {
        let notes = temp_notes("archive-get");
        let archive = notes.join("Archive-2026-12-17");
        std::fs::create_dir_all(&archive).unwrap();
        std::fs::write(archive.join("P-已归档.md"), "归档正文").unwrap();
        std::fs::write(notes.join("P-在根.md"), "根正文").unwrap();

        let got = execute_action_in(&notes, &json!({"action":"get","name":"P-已归档"})).unwrap();
        assert_eq!(got["content"], "归档正文");
        assert_eq!(got["archived"], true);
        assert_eq!(got["bytes"], "归档正文".len());
        assert_eq!(got["sha256"], crate::sha256_hex("归档正文".as_bytes()));
        let archived_in = got["archived_in"].as_str().unwrap();
        assert!(archived_in.contains("Archive-2026-12-17"), "{archived_in}");
        assert!(got["hint"].as_str().unwrap().contains("已归档于"));

        // 根目录的笔记不受影响，也不带归档标记。
        let root = execute_action_in(&notes, &json!({"action":"get","name":"P-在根"})).unwrap();
        assert_eq!(root["content"], "根正文");
        assert!(root["archived"].is_null());

        // 归档目录本身不是单篇笔记，但要说清它在哪。
        let dir = execute_action_in(&notes, &json!({"action":"get","name":"Archive-2026-12-17"}))
            .unwrap_err();
        assert!(dir.contains("已归档于"), "{dir}");
        assert!(dir.contains("Archive-2026-12-17"), "{dir}");

        // 真不存在的仍报不存在。
        let none = execute_action_in(&notes, &json!({"action":"get","name":"P-没有"})).unwrap_err();
        assert!(none.contains("笔记不存在"), "{none}");

        // 多份同名只报位置，不替调用方猜。
        let other = notes.join("Archive-2026-12-18");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("P-已归档.md"), "另一份").unwrap();
        let many = execute_action_in(&notes, &json!({"action":"get","name":"P-已归档"}))
            .unwrap_err();
        assert!(many.contains("已归档于"), "{many}");
        assert!(many.contains("Archive-2026-12-17"), "{many}");
        assert!(many.contains("Archive-2026-12-18"), "{many}");

        // 归档目录里的笔记只读回退，不改写、不删除任何文件。
        assert_eq!(
            std::fs::read_to_string(archive.join("P-已归档.md")).unwrap(),
            "归档正文"
        );
        let _ = std::fs::remove_dir_all(&notes);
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
                Some(Ok(ServerMsg::NoteResult {
                    id: rid,
                    result,
                    error,
                })) if rid == id => {
                    return match error {
                        Some(error) => Err(error),
                        None => Ok(result.expect("note 回执缺结果")),
                    };
                }
                Some(Ok(_)) => {}
                Some(Err(error)) => panic!("读取 hub 回执失败: {error}"),
                None => panic!("hub 连接提前断开"),
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hub_note_roundtrip_across_two_clients() {
        let data = temp_notes("hub-roundtrip");
        let hub = crate::hub::start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .expect("启动 hub");
        let port = hub.addr.port();

        let mut a = Client::connect_silent("127.0.0.1", port, "")
            .await
            .expect("A 连接 hub");
        wait_login(&mut a).await;

        let mut b = Client::connect_silent("127.0.0.1", port, "")
            .await
            .expect("B 连接 hub");
        wait_login(&mut b).await;

        a.send(ClientMsg::Note {
            id: "a-write".into(),
            action: "write".into(),
            args: json!({"action":"write","name":"P-共享","content":"跨端内容"}),
        })
        .await
        .expect("A 写 note");
        wait_note_result(&mut a, "a-write").await.unwrap();

        b.send(ClientMsg::Note {
            id: "b-list".into(),
            action: "list".into(),
            args: json!({"action":"list"}),
        })
        .await
        .expect("B list note");
        let listed = wait_note_result(&mut b, "b-list").await.unwrap();
        let names: Vec<_> = listed
            .get("notes")
            .and_then(Value::as_array)
            .expect("notes")
            .iter()
            .filter_map(|item| item.get("name").and_then(Value::as_str))
            .collect();
        assert!(names.contains(&"P-共享.md"), "B 端应看见 A 写入");

        b.send(ClientMsg::Note {
            id: "b-get".into(),
            action: "get".into(),
            args: json!({"action":"get","name":"P-共享"}),
        })
        .await
        .expect("B get note");
        let got = wait_note_result(&mut b, "b-get").await.unwrap();
        assert_eq!(got.get("content").and_then(Value::as_str), Some("跨端内容"));

        a.send(ClientMsg::Note {
            id: "a-update".into(),
            action: "write".into(),
            args: json!({"name":"P-共享","content":"跨端内容\nA 的追加"}),
        })
        .await
        .unwrap();
        wait_note_result(&mut a, "a-update").await.unwrap();
        b.send(ClientMsg::Note {
            id: "b-edit".into(),
            action: "edit".into(),
            args: json!({"name":"P-共享","old_text":"跨端内容","new_text":"B 的修改",
                         "expected_sha256":got["sha256"]}),
        })
        .await
        .unwrap();
        let error = wait_note_result(&mut b, "b-edit").await.unwrap_err();
        let current = "跨端内容\nA 的追加";
        assert!(error.contains("版本冲突"), "{error}");
        assert!(error.contains(&crate::sha256_hex(current.as_bytes())), "{error}");
        assert!(
            error.contains(&format!("bytes={}", current.len())),
            "{error}"
        );
        assert_eq!(
            std::fs::read_to_string(data.join("notes/P-共享.md")).unwrap(),
            current
        );
        hub.shutdown().await;
        let _ = std::fs::remove_dir_all(&data);
    }
}
