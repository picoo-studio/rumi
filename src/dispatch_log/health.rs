//! 工具失败签名与按签名的确定性汇总（不调模型）。
//!
//! 签名 = 工具名 + action + 归一化报错 的 sha256 前缀。归一化去掉会随调用变化的部分
//! （含数字或路径的词、引号/书名号里的值），让同一根因的失败落到同一签名。

/// 签名取 sha256 十六进制前缀的长度。
pub const SIG_HEX_LEN: usize = 12;
/// 参与签名的归一化报错最多保留的字符数。
const SIG_TEXT_MAX_CHARS: usize = 160;

fn is_word(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.' | '/' | '~' | ':')
}

fn closing(ch: char) -> Option<char> {
    match ch {
        '「' => Some('」'),
        '『' => Some('』'),
        '“' => Some('”'),
        '‘' => Some('’'),
        '"' | '\'' | '`' => Some(ch),
        _ => None,
    }
}

/// 归一化报错：引号里的值、含数字或路径分隔的词替换成 `#`，空白折叠，截断。
pub fn normalize_error(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if let Some(close) = closing(ch) {
            let rest: String = chars.clone().collect();
            if let Some(end) = rest.find(close) {
                out.push('#');
                let skip = rest[..end].chars().count() + 1;
                for _ in 0..skip {
                    chars.next();
                }
                continue;
            }
        }
        if is_word(ch) {
            let mut word = String::from(ch);
            while let Some(&next) = chars.peek() {
                if !is_word(next) {
                    break;
                }
                word.push(next);
                chars.next();
            }
            if word.chars().any(|c| c.is_ascii_digit()) || word.contains('/') {
                out.push('#');
            } else {
                out.push_str(&word.to_lowercase());
            }
            continue;
        }
        if ch.is_whitespace() {
            if !out.ends_with(' ') {
                out.push(' ');
            }
            continue;
        }
        out.push(ch);
    }
    out.trim().chars().take(SIG_TEXT_MAX_CHARS).collect()
}

/// 工具失败签名；同一工具、同一 action、同类报错得到同一个值。
pub fn failure_sig(tool: &str, action: &str, error: &str) -> String {
    let key = format!(
        "{}\n{}\n{}",
        tool.trim(),
        action.trim(),
        normalize_error(error)
    );
    let hex = super::archive_clean::sha256_hex(key.as_bytes());
    hex.chars().take(SIG_HEX_LEN).collect()
}

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// 修复提交里标注签名的前缀；执行者提交信息另起一行写 `修复签名:<sig>`。
pub const COMMIT_MARK: &str = "修复签名:";

/// 一个失败签名在窗口内的汇总。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SigStat {
    pub sig: String,
    pub tool: String,
    pub action: String,
    pub count: u32,
    pub threads: BTreeSet<String>,
    pub arg_keys: Vec<String>,
    pub sample: String,
    pub last_ms: u64,
    pub event_times: Vec<u64>,
}

impl SigStat {
    pub fn qualifies(&self, min_count: u32, min_threads: u32) -> bool {
        self.count >= min_count || self.threads.len() as u32 >= min_threads
    }
}

/// 线程日志文件名 `<开始毫秒>-<job id>` 里的 job id。
fn job_of(name: &str) -> &str {
    name.split_once('-').map_or(name, |(_, job)| job)
}

/// 扫描 `log/t` 里窗口内有写入的线程日志，按失败签名汇总。`skip(job)` 为真的线程不计
/// （例如复盘自己的运行和它派出的修复）。只读，不调模型。
pub fn scan(
    data: &Path,
    since_ms: u64,
    skip: impl Fn(&str) -> bool,
) -> Result<Vec<SigStat>, String> {
    let mut stats: BTreeMap<String, SigStat> = BTreeMap::new();
    let entries = match std::fs::read_dir(data.join("log").join("t")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("读取失败日志目录：{error}")),
    };
    for entry in entries {
        let entry = entry.map_err(|error| format!("列出失败日志：{error}"))?;
        let path = entry.path();
        let meta = entry
            .metadata()
            .map_err(|error| format!("读取日志元信息：{error}"))?;
        let modified = meta
            .modified()
            .map_err(|error| format!("读取日志更新时间：{error}"))?
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |time| time.as_millis() as u64);
        if modified < since_ms || !meta.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let job = job_of(name);
        if skip(job) {
            continue;
        }
        let text = std::fs::read_to_string(&path)
            .map_err(|error| format!("读取失败日志 {name}：{error}"))?;
        for line in text.lines() {
            let line = line.trim();
            if !line.starts_with('{') || !line.contains("\"rig.tool\"") || !line.contains("\"sig\"")
            {
                continue;
            }
            let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            if value["phase"] != "end" || value["success"] != false {
                continue;
            }
            let Some(sig) = value["sig"].as_str().filter(|sig| !sig.is_empty()) else {
                continue;
            };
            // Legacy events can contribute to first review, but cannot prove post-review recurrence.
            let event_ms = value["at_ms"].as_u64().unwrap_or(0);
            if event_ms != 0 && event_ms < since_ms {
                continue;
            }
            let stat = stats.entry(sig.to_string()).or_insert_with(|| SigStat {
                sig: sig.to_string(),
                tool: value["tool"].as_str().unwrap_or_default().to_string(),
                action: value["action"].as_str().unwrap_or_default().to_string(),
                ..Default::default()
            });
            stat.count += 1;
            stat.threads.insert(job.to_string());
            if event_ms != 0 {
                stat.event_times.push(event_ms);
            }
            let at = if event_ms == 0 { modified } else { event_ms };
            if at >= stat.last_ms {
                stat.last_ms = at;
                stat.sample = value["error"].as_str().unwrap_or_default().to_string();
                stat.arg_keys = value["arg_keys"]
                    .as_array()
                    .map(|keys| {
                        keys.iter()
                            .filter_map(|key| key.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
            }
        }
    }
    let mut out: Vec<SigStat> = stats.into_values().collect();
    out.sort_by(|a, b| b.count.cmp(&a.count).then(a.sig.cmp(&b.sig)));
    Ok(out)
}

/// Only fixes integrated into the running checkout qualify for post-fix recurrence.
pub fn fixes_in_git(repo: &Path) -> BTreeMap<String, (String, u64)> {
    let Ok(output) = std::process::Command::new("git")
        .args([
            "--no-pager",
            "log",
            "HEAD",
            "-F",
            "--format=%H%x00%ct%x00%B%x00",
            "--grep",
            COMMIT_MARK,
        ])
        .current_dir(repo)
        .output()
    else {
        return BTreeMap::new();
    };
    if !output.status.success() {
        return BTreeMap::new();
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut fields = text.split('\0');
    let mut fixes = BTreeMap::new();
    while let (Some(sha), Some(time), Some(body)) = (fields.next(), fields.next(), fields.next()) {
        let Ok(time) = time.parse::<u64>() else {
            continue;
        };
        for sig in body
            .lines()
            .filter_map(|line| line.trim().strip_prefix(COMMIT_MARK))
        {
            let sig = sig.trim();
            if sig.len() == SIG_HEX_LEN && sig.bytes().all(|c| c.is_ascii_hexdigit()) {
                fixes
                    .entry(sig.to_string())
                    .or_insert_with(|| (sha.trim().to_string(), time.saturating_mul(1000)));
            }
        }
    }
    fixes
}

/// 派给复盘模型的汇总正文。
pub fn digest(stats: &[SigStat], window_hours: u64) -> String {
    let mut out = format!(
        "\n## 需要复盘的工具失败签名（近 {window_hours} 小时，Hub 筛出新签名或达到升级条件的复发）\n"
    );
    for stat in stats {
        out.push_str(&format!(
            "- sig {}：{}{} · {} 次 · {} 个会话 · 参数字段 [{}]\n  报错样例：{}\n",
            stat.sig,
            stat.tool,
            if stat.action.is_empty() {
                String::new()
            } else {
                format!(" {}", stat.action)
            },
            stat.count,
            stat.threads.len(),
            stat.arg_keys.join(", "),
            stat.sample.replace('\n', " ")
        ));
    }
    out.push_str(
        "旧签名复发先查已有修复卡，优先更新原卡证据；不要为同一未解决问题重复建卡。\n\
         逐个签名归因：工具描述/schema 与实现不一致、参数或身份（from）传错、权限规则、TUI 与 Hub 版本不一致、实现缺陷。\n\
         需要改代码或文档的出 action=fix 提案并原样填 sig；属于产品取舍的标 product_decision=true；\n\
         不需要修（偶发、已被别的修复覆盖、只是版本未重装）出 action=review 并写明理由。只读排查，不在本任务里改代码。\n",
    );
    out
}
