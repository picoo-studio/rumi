//! 内置定时示例「每日归档清理+分析+PR」的数据部分。
//!
//! 选清单 → 归档（复制 + sha256 索引 + 回读校验）→ 校验通过才允许移除。
//! 只选终态且已验收（或无需验收）的任务；运行中 / 暂停 / 卡住 / 未验收一律跳过。
//! 共享日志（log/jobs、log/chat）只摘录不改；移除只删该任务自己的 t/、out/ 文件，
//! 并把记录标 deleted + archived（指向归档目录）。dry-run 只出清单，不写任何文件。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::task::{self, TaskRecord, TaskStatus};
use crate::integrations::cron::{CardStep, CardTemplate, CreatedBy, CronDef, Schedule};

pub const BUILTIN_ID: &str = "c-daily-archive";
pub const DEFAULT_LIMIT: usize = 10;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FileEntry {
    /// 相对 log/ 的源路径。
    pub src: String,
    /// 相对归档目录的路径。
    pub dst: String,
    pub sha256: String,
    pub bytes: u64,
    /// 共享日志的摘录（不移除源文件）。
    pub excerpt: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Entry {
    pub id: String,
    pub title: String,
    pub status: String,
    pub from: String,
    pub updated_ms: u64,
    pub jobs: Vec<String>,
    pub files: Vec<FileEntry>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Plan {
    pub entries: Vec<Entry>,
    /// 跳过原因 → 数量（运行中 / 暂停 / 卡住 / 未验收 …）。
    pub skipped: std::collections::BTreeMap<String, usize>,
    /// 清单异常（不足 limit 等）时的说明，由任务正文记录。
    pub anomaly: String,
}

fn log(data: &Path) -> PathBuf {
    data.join("log")
}

/// log/jobs 里每个 job 最后的 phase。
fn last_phases(data: &Path) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Ok(text) = std::fs::read_to_string(log(data).join("jobs")) else {
        return out;
    };
    for line in text.lines() {
        if let Some((id, phase)) = crate::agent::archive::job_log_id_and_phase(line) {
            out.insert(id.to_string(), phase.to_string());
        }
    }
    out
}

/// 能否清理；不能时给原因。
pub fn eligible(rec: &TaskRecord, phases: &HashMap<String, String>) -> Result<(), &'static str> {
    if rec.deleted {
        return Err("已删除");
    }
    match rec.status {
        TaskStatus::Running | TaskStatus::Queued | TaskStatus::Planned => return Err("进行中"),
        TaskStatus::Paused => return Err("已暂停"),
        TaskStatus::Done | TaskStatus::Failed | TaskStatus::Cancelled | TaskStatus::NotExecuted => {
        }
    }
    if rec.status == TaskStatus::Done && !rec.acceptance.is_empty() && !rec.owner_closed {
        let last = rec
            .jobs
            .last()
            .map(String::as_str)
            .unwrap_or(rec.id.as_str());
        if phases.get(last).map(String::as_str) != Some("accepted") {
            return Err("未验收");
        }
    }
    Ok(())
}

/// 任务自己的文件（相对 log/）：t/<ts>-<job>、out/<ts>-<job>-<n>.txt、task/<id>.*。
fn own_files(data: &Path, rec: &TaskRecord) -> Vec<String> {
    let mut jobs = rec.jobs.clone();
    if !jobs.contains(&rec.id) {
        jobs.push(rec.id.clone());
    }
    let mut out = vec![
        format!("task/{}.json", rec.id),
        format!("task/{}.log", rec.id),
        format!("task/{}.filing.jsonl", rec.id),
        format!("task/{}.lock", rec.id),
    ];
    let mut stems = Vec::new();
    if let Ok(dir) = std::fs::read_dir(log(data).join("t")) {
        let mut names: Vec<String> = dir
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        for name in names {
            if jobs
                .iter()
                .any(|j| name.ends_with(&format!("-{j}")) || name == *j)
            {
                out.push(format!("t/{name}"));
                stems.push(name);
            }
        }
    }
    if let Ok(dir) = std::fs::read_dir(log(data).join("out")) {
        let mut names: Vec<String> = dir
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        for name in names {
            if stems
                .iter()
                .chain(&jobs)
                .any(|s| name.starts_with(&format!("{s}-")))
            {
                out.push(format!("out/{name}"));
            }
        }
    }
    out
}

/// 第 1 步：按结束时间升序取最久远的 limit 条可清理任务。只读。
pub fn plan(data: &Path, limit: usize) -> Plan {
    let phases = last_phases(data);
    let mut recs = task::list(data);
    recs.sort_by(|a, b| {
        a.updated_ms
            .cmp(&b.updated_ms)
            .then_with(|| a.id.cmp(&b.id))
    });
    let mut out = Plan::default();
    for rec in recs {
        if let Err(why) = eligible(&rec, &phases) {
            *out.skipped.entry(why.to_string()).or_default() += 1;
            continue;
        }
        if out.entries.len() >= limit {
            continue;
        }
        let mut jobs = rec.jobs.clone();
        if !jobs.contains(&rec.id) {
            jobs.insert(0, rec.id.clone());
        }
        out.entries.push(Entry {
            id: rec.id.clone(),
            title: redact(&crate::clip_head(&rec.title, 80)),
            status: rec.status.as_str().into(),
            from: rec.source.from.clone(),
            updated_ms: rec.updated_ms,
            files: own_files(data, &rec)
                .into_iter()
                .map(|src| FileEntry {
                    src,
                    ..Default::default()
                })
                .collect(),
            jobs,
        });
    }
    if out.entries.len() < limit {
        out.anomaly = format!("可清理只有 {} 条，不足 {limit} 条", out.entries.len());
    }
    out
}

fn excerpt(data: &Path, name: &str, jobs: &[String]) -> String {
    let Ok(text) = std::fs::read_to_string(log(data).join(name)) else {
        return String::new();
    };
    let mut out = String::new();
    for line in text.lines() {
        if jobs.iter().any(|j| line.contains(j.as_str())) {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// 第 2 步：复制到 `log/archive/<date>/<id>/`，写 index.json，并回读校验 sha256。
/// 任何一步失败返回 Err，调用方不得进入移除。
pub fn archive(data: &Path, date: &str, plan: &Plan) -> Result<PathBuf, String> {
    if !date.chars().all(|c| c.is_ascii_digit() || c == '-') || date.is_empty() {
        return Err("日期不合法".into());
    }
    let root = log(data).join("archive").join(date);
    std::fs::create_dir_all(&root).map_err(|e| format!("建归档目录失败：{e}"))?;
    let mut index = Vec::new();
    for entry in &plan.entries {
        let mut entry = entry.clone();
        let dir = root.join(&entry.id);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let mut files = Vec::new();
        for f in &entry.files {
            let src = log(data).join(&f.src);
            let bytes = match std::fs::read(&src) {
                Ok(bytes) => bytes,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(format!("读 {} 失败：{e}", f.src)),
            };
            let dst = format!("{}/{}", entry.id, f.src.replace('/', "__"));
            std::fs::write(root.join(&dst), &bytes).map_err(|e| format!("写 {dst} 失败：{e}"))?;
            files.push(FileEntry {
                src: f.src.clone(),
                dst,
                sha256: crate::sha256_hex(&bytes),
                bytes: bytes.len() as u64,
                excerpt: false,
            });
        }
        for name in ["jobs", "chat"] {
            let text = excerpt(data, name, &entry.jobs);
            if text.is_empty() {
                continue;
            }
            let dst = format!("{}/{name}.excerpt", entry.id);
            std::fs::write(root.join(&dst), text.as_bytes()).map_err(|e| e.to_string())?;
            files.push(FileEntry {
                src: name.into(),
                dst,
                sha256: crate::sha256_hex(text.as_bytes()),
                bytes: text.len() as u64,
                excerpt: true,
            });
        }
        entry.files = files;
        index.push(entry);
    }
    let json = serde_json::to_vec_pretty(&index).map_err(|e| e.to_string())?;
    let tmp = root.join("index.json.tmp");
    std::fs::write(&tmp, json).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, root.join("index.json")).map_err(|e| e.to_string())?;
    verify(data, &root)?;
    Ok(root)
}

pub fn load_index(root: &Path) -> Result<Vec<Entry>, String> {
    let bytes =
        std::fs::read(root.join("index.json")).map_err(|e| format!("读 index.json 失败：{e}"))?;
    serde_json::from_slice(&bytes).map_err(|e| format!("index.json 损坏：{e}"))
}

/// 归档副本与索引一致，且（未移除的）源文件与副本一致。
pub fn verify(data: &Path, root: &Path) -> Result<Vec<Entry>, String> {
    let index = load_index(root)?;
    for entry in &index {
        for f in &entry.files {
            let copy = std::fs::read(root.join(&f.dst))
                .map_err(|e| format!("归档缺文件 {}：{e}", f.dst))?;
            if crate::sha256_hex(&copy) != f.sha256 {
                return Err(format!("sha256 不一致：{}", f.dst));
            }
            if f.excerpt {
                continue;
            }
            if let Ok(src) = std::fs::read(log(data).join(&f.src)) {
                if crate::sha256_hex(&src) != f.sha256 {
                    return Err(format!("源文件归档后又变了：{}", f.src));
                }
            }
        }
    }
    Ok(index)
}

/// 同 [`remove`]，但复用调用方已校验过的索引。
///
/// 调用方先经 hub 删除再落盘，hub 会改写任务记录（`deleted` / `updated_ms`），
/// 再跑一次 [`verify`] 会把这份改写当成「源文件归档后又变了」而整体失败，
/// 结果 archived 标记和 t/、out/ 清理都没做。所以删除后只认索引，不重验源文件。
pub fn remove_verified(data: &Path, root: &Path, index: &[Entry]) -> Result<usize, String> {
    let phases = last_phases(data);
    let mut n = 0;
    for entry in index {
        let Some(mut rec) = task::load(data, &entry.id) else {
            continue;
        };
        // 已被 hub 删掉的记录：updated_ms 必然变过，只补 archived 标记与本任务文件。
        // 自动收口的标记不算归档完成，仍要走到搬文件这一步。
        let already_deleted = rec.deleted && !rec.archive_moved();
        // 归档后状态变了（被续跑等）：不移除。
        if !already_deleted
            && (rec.updated_ms != entry.updated_ms || eligible(&rec, &phases).is_err())
        {
            continue;
        }
        for f in &entry.files {
            if f.excerpt {
                continue;
            }
            let _ = std::fs::remove_file(log(data).join(&f.src));
        }
        rec.deleted = true;
        rec.archived = root.join(&entry.id).to_string_lossy().into_owned();
        task::save(data, &rec).map_err(|e| e.to_string())?;
        n += 1;
    }
    Ok(n)
}

/// 脱敏：令牌 / 密钥样式与 home 路径里的用户名。
pub fn redact(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for (i, word) in text
        .split_inclusive(|c: char| c.is_whitespace() || "\"'`,;()[]{}<>".contains(c))
        .enumerate()
    {
        let _ = i;
        let core =
            word.trim_end_matches(|c: char| c.is_whitespace() || "\"'`,;()[]{}<>".contains(c));
        let tail = &word[core.len()..];
        let secret = [
            "sk-",
            "ghp_",
            "gho_",
            "github_pat_",
            "xox",
            "AKIA",
            "Bearer",
        ]
        .iter()
        .any(|p| core.starts_with(p) && core.len() > 12)
            || (core.len() >= 32
                && core
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_=+/".contains(c))
                && core.chars().any(|c| c.is_ascii_digit())
                && core.chars().any(|c| c.is_ascii_alphabetic()));
        let lower = core.to_ascii_lowercase();
        if secret
            || lower.starts_with("token=")
            || lower.starts_with("password=")
            || lower.starts_with("secret=")
        {
            out.push_str("[已脱敏]");
        } else {
            out.push_str(&home(core));
        }
        out.push_str(tail);
    }
    out
}

fn home(s: &str) -> String {
    let mut out = s.to_string();
    for prefix in ["/Users/", "/home/"] {
        let mut from = 0;
        while let Some(i) = out[from..].find(prefix) {
            let start = from + i + prefix.len();
            let end = out[start..].find('/').map_or(out.len(), |j| start + j);
            if end > start {
                out.replace_range(start..end, "<user>");
            }
            from = start;
        }
    }
    out
}

/// 内置模板。默认 03:00；machine 留空即本机；dry-run 只做标 dry 的步骤。
/// 不自动安装。建好后按计划直接运行。
pub fn builtin(from: &str, now: i64) -> CronDef {
    CronDef {
        id: BUILTIN_ID.into(),
        name: "每日归档清理+分析".into(),
        schedule: Schedule {
            expr: "0 3 * * *".into(),
            human: "每天 03:00".into(),
        },
        // 留空即本机：不写死「Studio」这类对不上的名字，免得每天到点记 failed。
        machine: String::new(),
        created_by: CreatedBy {
            kind: "builtin".into(),
            from: from.into(),
            at: now,
        },
        card: CardTemplate {
            title: "每日归档清理+分析".into(),
            goal: "把终态且已验收的任务归档到 log/archive/<日期>/ 并写索引，校验通过后再从活跃列表移除；最后给一份当日分析。".into(),
            scope_note: "只动 log/archive 与被归档任务自己的 t/、out/；共享日志 log/jobs、log/chat 只摘录不改".into(),
            no_go: vec![
                "不归档运行中、暂停、卡住或未验收的任务".into(),
                "校验不过不移除".into(),
            ],
            acceptance: vec![
                "回执写明归档目录、条目数与索引校验结果".into(),
                "移除的每一条都能在归档索引里按 sha256 复核".into(),
            ],
            steps: vec![
                CardStep {
                    n: 1,
                    title: "出清单".into(),
                    target: "用 rumi channel cron clean_plan 列出可归档任务".into(),
                    check: "清单非空或明确写「今日无可归档」".into(),
                    deps: vec![],
                    dry: true,
                },
                CardStep {
                    n: 2,
                    title: "归档".into(),
                    target: "clean_archive 复制 + 写索引 + 回读校验".into(),
                    check: "索引条目数与清单一致".into(),
                    deps: vec![1],
                    dry: false,
                },
                CardStep {
                    n: 3,
                    title: "校验".into(),
                    target: "clean_verify 逐条核对 sha256".into(),
                    check: "全部通过；不过就停在移除之前".into(),
                    deps: vec![2],
                    dry: true,
                },
                CardStep {
                    n: 4,
                    title: "分析".into(),
                    target: "汇总当日归档量与异常项".into(),
                    check: "给出结论与异常清单".into(),
                    deps: vec![3],
                    dry: true,
                },
                CardStep {
                    n: 5,
                    title: "移除".into(),
                    target: "clean_remove 按已校验索引移除活跃条目".into(),
                    check: "移除条目数与索引一致".into(),
                    deps: vec![3],
                    dry: false,
                },
            ],
            ..Default::default()
        },
        ..Default::default()
    }
}

/// 本地日期 YYYYMMDD（按定义时区）。
pub fn date_of(ms: i64, tz: &str) -> String {
    let off = crate::integrations::cron::expr::tz_offset(tz).unwrap_or(480);
    let days = (ms / 60_000 + off).div_euclid(1440);
    let (y, m, d) = crate::integrations::cron::expr::civil_from_days(days);
    format!("{y:04}{m:02}{d:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_template_defaults_to_local_machine_with_full_card() {
        let def = builtin("smc", 0);
        assert!(def.machine.is_empty(), "内置模板不写死机器名，缺省即本机");
        assert!(!def.card.title.trim().is_empty());
        assert!(!def.card.goal.trim().is_empty());
        assert!(!def.card.acceptance.is_empty());
        assert!(def.card.steps.iter().any(|step| step.dry));
        assert!(def.card.steps.iter().any(|step| !step.dry));
    }

    #[test]
    fn archive_selection_reads_the_actual_phase_after_an_escaped_tab() {
        let data = std::env::temp_dir().join(format!(
            "rumi-archive-phases-{}",
            rumi_core::protocol::nid()
        ));
        std::fs::create_dir_all(log(&data)).unwrap();
        let path = log(&data).join("jobs");
        let rec = TaskRecord {
            id: "card".into(),
            status: TaskStatus::Done,
            acceptance: vec!["核对结果".into()],
            ..Default::default()
        };
        std::fs::write(
            &path,
            "1\tcard\towner\\\talias\taccepted\terror\tgoal\tresult\n",
        )
        .unwrap();
        assert_eq!(eligible(&rec, &last_phases(&data)), Err("未验收"));

        std::fs::write(
            &path,
            "2\tcard\towner\\\talias\trunner\taccepted\tgoal\tresult\n",
        )
        .unwrap();
        assert_eq!(eligible(&rec, &last_phases(&data)), Ok(()));
        std::fs::remove_dir_all(data).unwrap();
    }
}
