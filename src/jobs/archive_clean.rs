//! 内置定时示例「每日归档清理+分析+PR」的数据部分（docs/plan/cron.md F 节）。
//!
//! 选清单 → 归档（复制 + sha256 索引 + 回读校验）→ 校验通过才允许移除。
//! 只选终态且已验收（或无需验收）的任务；运行中 / 暂停 / 卡住 / 未验收一律跳过。
//! 共享日志（log/jobs、log/chat）只摘录不改；移除只删该任务自己的 t/、out/ 文件，
//! 并把记录标 deleted + archived（指向归档目录）。dry-run 只出清单，不写任何文件。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::cron::{CardStep, CardTemplate, CreatedBy, CronDef, Decision, Schedule};
use super::task::{self, TaskRecord, TaskStatus};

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
    /// 清单异常（不足 limit 等）：应停待确认。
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
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() > 4 {
            out.insert(cols[1].to_string(), cols[4].to_string());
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
        TaskStatus::Blocked => return Err("卡住"),
        TaskStatus::Done | TaskStatus::Failed | TaskStatus::Cancelled => {}
    }
    if rec.status == TaskStatus::Done && !rec.acceptance.is_empty() {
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

/// 任务自己的文件（相对 log/）：t/<ts>-<job>、out/<ts>-<job>-<n>.txt、task/<id>.json。
fn own_files(data: &Path, rec: &TaskRecord) -> Vec<String> {
    let mut jobs = rec.jobs.clone();
    if !jobs.contains(&rec.id) {
        jobs.push(rec.id.clone());
    }
    let mut out = vec![format!("task/{}.json", rec.id)];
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
            title: redact(&crate::agent::prompt::clip_head(&rec.title, 80)),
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
            let bytes = std::fs::read(&src).map_err(|e| format!("读 {} 失败：{e}", f.src))?;
            let dst = format!("{}/{}", entry.id, f.src.replace('/', "__"));
            std::fs::write(root.join(&dst), &bytes).map_err(|e| format!("写 {dst} 失败：{e}"))?;
            files.push(FileEntry {
                src: f.src.clone(),
                dst,
                sha256: sha256_hex(&bytes),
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
                sha256: sha256_hex(text.as_bytes()),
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
            if sha256_hex(&copy) != f.sha256 {
                return Err(format!("sha256 不一致：{}", f.dst));
            }
            if f.excerpt {
                continue;
            }
            if let Ok(src) = std::fs::read(log(data).join(&f.src)) {
                if sha256_hex(&src) != f.sha256 {
                    return Err(format!("源文件归档后又变了：{}", f.src));
                }
            }
        }
    }
    Ok(index)
}

/// 第 5 步（数据部分）：校验通过后删任务自己的 t/、out/ 文件，记录标 deleted + archived。
/// 共享日志不动。调用方先经 hub 删除（cleared），这里再落盘。返回移除的任务数。
pub fn remove(data: &Path, root: &Path) -> Result<usize, String> {
    let index = verify(data, root)?;
    let phases = last_phases(data);
    let mut n = 0;
    for entry in &index {
        let Some(mut rec) = task::load(data, &entry.id) else {
            continue;
        };
        // 归档后状态变了（被续跑等）：不移除。
        if rec.updated_ms != entry.updated_ms || (!rec.deleted && eligible(&rec, &phases).is_err())
        {
            continue;
        }
        for f in &entry.files {
            if f.excerpt || f.src.starts_with("task/") {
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

/// 内置模板。默认 03:00、Studio、首次待确认；dry-run 只做 1、3、4。不自动安装。
pub fn builtin(from: &str, now: i64) -> CronDef {
    let step =
        |n: u32, title: &str, target: &str, check: &str, deps: Vec<u32>, dry: bool| CardStep {
            n,
            title: title.into(),
            target: target.into(),
            check: check.into(),
            deps,
            dry,
        };
    CronDef {
        id: BUILTIN_ID.into(),
        name: "每日归档清理+分析".into(),
        schedule: Schedule { expr: "0 3 * * *".into(), human: "每天 03:00".into() },
        machine: "Studio".into(),
        confirm_first: true,
        created_by: CreatedBy { kind: "builtin".into(), from: from.into(), at: now },
        card: CardTemplate {
            kind: "ops".into(),
            title: "每日归档最久远 10 条已结束任务并提改进".into(),
            goal: "归档并移除最久远 10 条已结束任务及会话，产出 ≤3 条有证据的改进并开 draft PR".into(),
            scope_note: "~/.rumi/log（task、t、out，jobs/chat 只摘录）；仓库 ~/Documents/GitHub/rumi".into(),
            no_go: [
                "不重启 hub/TUI",
                "不动进行中/paused/blocked/未验收任务",
                "不自动合入",
                "不 cargo fmt 全仓",
                "不在 SMC 提交",
                "不输出密钥",
            ]
            .map(String::from)
            .to_vec(),
            decisions: vec![
                Decision { q: "清理含义".into(), choice: "归档后移除".into(), why: "信息不丢".into() },
                Decision { q: "改进落地".into(), choice: "切分支 + draft PR".into(), why: "人审后合入".into() },
            ],
            acceptance: vec![
                "archive/<日期>/index.json 含 10 条且每条文件存在、sha256 一致（rumi cron clean verify <日期>）".into(),
                "Tasks 页不再出现这 10 条；进行中/paused/blocked 数量不变".into(),
                "改进 ≤3 条，每条含任务 id+时间戳证据；docs/plan/cron-proposals.jsonl 无重复".into(),
                "有代码改动时 cargo check/test/build 通过（已知 6 个失败不变），PR 为 draft".into(),
            ],
            steps: vec![
                step(1, "选清单", "rumi cron clean plan（只读，按结束时间升序取 10 条终态且已验收的任务）", "清单 10 条均为终态；不足 10 或首次 → 停下等放行", vec![], true),
                step(2, "归档", "rumi cron clean archive <日期>：复制到 log/archive/<日期>/，写 index.json（id、标题、时间、文件、sha256）并回读校验", "sha256 全一致；失败则不进入第 5 步", vec![1], false),
                step(3, "分析", "只读归档（试跑时读清单里的原始记录），按 agent 策略 / rumi 机制 / 一次性噪声分类，引用任务 id+时间戳，脱敏（令牌、密钥、路径用户名）", "analysis.md 每条结论有引用", vec![1], true),
                step(4, "去重与选题", "对比 docs/plan/cron-proposals.jsonl（提案/已合入/已拒绝），选 ≤3 条，写成任务卡（落点/改动/验收）", "无重复；每条有落点/改动/验收", vec![3], true),
                step(5, "移除", "rumi cron clean remove <日期> --from <发起人>：先校验 sha256，再经 hub 删除并删任务自己的 t/、out/ 文件，记录标 archived", "Tasks 页不再出现这些任务", vec![2], false),
                step(6, "实施", "Studio 仓库切 cron/c-daily-archive/<日期>-<slug>，改动后 cargo check/test/build；agents/*.md 只写建议进 PR 描述", "已知 6 个失败不变", vec![4], false),
                step(7, "开 PR", "gh pr create --draft，模板：证据 / 问题归类 / 改动点 / 验收 / 风险；不自动合入；PR 描述脱敏", "PR 为 draft；链接回写 cron-proposals.jsonl", vec![6], false),
            ],
        },
        ..Default::default()
    }
}

/// 极简 SHA-256（FIPS 180-4），避免为一个校验引新依赖。
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut msg = data.to_vec();
    let bits = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bits.to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[4 * i],
                chunk[4 * i + 1],
                chunk[4 * i + 2],
                chunk[4 * i + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *x = x.wrapping_add(y);
        }
    }
    h.iter().map(|x| format!("{x:08x}")).collect()
}

/// 本地日期 YYYYMMDD（按定义时区）。
pub fn date_of(ms: i64, tz: &str) -> String {
    let off = super::cron_expr::tz_offset(tz).unwrap_or(480);
    let days = (ms / 60_000 + off).div_euclid(1440);
    let (y, m, d) = super::cron_expr::civil_from_days(days);
    format!("{y:04}{m:02}{d:02}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::task::{TaskSource, TaskStatus};

    fn scratch() -> PathBuf {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rumi-ac-{}-{}-{n}",
            std::process::id(),
            crate::protocol::now_ms()
        ));
        std::fs::create_dir_all(dir.join("log/t")).unwrap();
        dir
    }

    fn rec(data: &Path, id: &str, status: TaskStatus, ms: u64) {
        let r = TaskRecord {
            id: id.into(),
            title: format!("任务 {id}"),
            status,
            jobs: vec![id.into()],
            source: TaskSource {
                from: "alice".into(),
                ..Default::default()
            },
            updated_ms: ms,
            ..Default::default()
        };
        task::save(data, &r).unwrap();
        std::fs::write(
            data.join(format!("log/t/1700-{id}")),
            format!("transcript {id}"),
        )
        .unwrap();
    }

    #[test]
    fn sha256_known_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(sha256_hex(&[b'a'; 1000]).len(), 64);
    }

    #[test]
    fn skips_running_paused_blocked_unaccepted() {
        let data = scratch();
        rec(&data, "run", TaskStatus::Running, 1);
        rec(&data, "pau", TaskStatus::Paused, 2);
        rec(&data, "blk", TaskStatus::Blocked, 3);
        rec(&data, "ok", TaskStatus::Done, 5);
        rec(&data, "fail", TaskStatus::Failed, 4);
        let mut un = task::load(&data, "ok").unwrap();
        un.id = "unacc".into();
        un.jobs = vec!["unacc".into()];
        un.acceptance = vec!["要验收".into()];
        un.updated_ms = 0;
        task::save(&data, &un).unwrap();
        let p = plan(&data, 10);
        let ids: Vec<_> = p.entries.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["fail", "ok"]);
        assert_eq!(p.skipped.get("未验收"), Some(&1));
        assert_eq!(p.skipped.get("进行中"), Some(&1));
        assert!(!p.anomaly.is_empty());
        // 验收后才可清理。
        std::fs::write(data.join("log/jobs"), "1\tunacc\tm\tr\taccepted\tx\n").unwrap();
        assert_eq!(plan(&data, 1).entries[0].id, "unacc");
    }

    #[test]
    fn dry_run_touches_no_data() {
        let data = scratch();
        rec(&data, "a", TaskStatus::Done, 1);
        let before = std::fs::read_dir(data.join("log")).unwrap().count();
        let p = plan(&data, 10);
        assert_eq!(p.entries.len(), 1);
        assert_eq!(std::fs::read_dir(data.join("log")).unwrap().count(), before);
        assert!(!data.join("log/archive").exists());
    }

    #[test]
    fn archive_index_sha256_matches_and_remove_only_after_verify() {
        let data = scratch();
        rec(&data, "a", TaskStatus::Done, 1);
        rec(&data, "b", TaskStatus::Cancelled, 2);
        std::fs::write(data.join("log/chat"), "line a\nother\n").unwrap();
        let p = plan(&data, 10);
        let root = archive(&data, "20261102", &p).unwrap();
        let index = load_index(&root).unwrap();
        assert_eq!(index.len(), 2);
        for e in &index {
            for f in &e.files {
                assert_eq!(
                    sha256_hex(&std::fs::read(root.join(&f.dst)).unwrap()),
                    f.sha256
                );
            }
        }
        // 归档副本被改坏：拒绝移除，源文件还在。
        let bad = root.join(&index[0].files[1].dst);
        std::fs::write(&bad, "tampered").unwrap();
        assert!(remove(&data, &root).is_err());
        assert!(data.join("log/t/1700-a").exists());
        std::fs::write(&bad, "transcript a").unwrap();
        assert_eq!(remove(&data, &root).unwrap(), 2);
        assert!(!data.join("log/t/1700-a").exists());
        assert!(std::fs::read_to_string(data.join("log/chat"))
            .unwrap()
            .contains("line a"));
        let r = task::load(&data, "a").unwrap();
        assert!(r.deleted && r.archived.ends_with("/a"));
        assert!(task::list(&data).is_empty());
    }

    #[test]
    fn redact_hides_tokens_and_home_user() {
        let s = redact("key sk-abcdefghijklmnop and /Users/briefguo/x token=abc ok");
        assert!(!s.contains("sk-abc") && !s.contains("briefguo") && !s.contains("token=abc"));
        assert!(s.contains("/Users/<user>/x") && s.ends_with("ok"));
    }

    #[test]
    fn builtin_has_seven_steps_and_dry_only_1_3_4() {
        let def = builtin("alice", 0);
        assert_eq!(def.card.steps.len(), 7);
        let dry: Vec<u32> = def
            .card
            .steps
            .iter()
            .filter(|s| s.dry)
            .map(|s| s.n)
            .collect();
        assert_eq!(dry, [1, 3, 4]);
        assert_eq!(def.schedule.expr, "0 3 * * *");
        assert!(def.confirm_first && def.machine == "Studio");
        assert_eq!(date_of(1_793_548_800_000, "Asia/Shanghai").len(), 8);
    }
}
