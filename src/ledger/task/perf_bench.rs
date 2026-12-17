//! 最短路径性能基准（环境变量门控，正常测试不运行）。
//!
//! 运行方式（临时数据目录，不写 `~/.rumi`；归档基准只读复制真实日志）：
//! ```text
//! RUMI_PERF_SHORTEST_PATH=1 cargo test --locked --lib ledger::task::perf_bench -- --nocapture --test-threads=1
//! ```
//! 口径与《P-Rumi-架构改进评审》单卡投影基线一致：rows=4000、rounds=20。

use super::*;
use crate::ledger;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Instant;

const ROWS: usize = 4000;
const ROUNDS: usize = 20;
const TARGET: &str = "card-00001";

fn enabled() -> bool {
    std::env::var_os("RUMI_PERF_SHORTEST_PATH").is_some_and(|v| v == "1")
}

/// 4000 张卡 + 每卡一条 job 行 + 目标卡一条 follow-up error 行（与投影基线同口径）。
/// 每 10 张卡一张待派（todo）且依赖前卡，覆盖依赖投影路径；其余是用户暂停回 todo 的卡。
pub(crate) fn fixture(tag: &str, rows: usize) -> PathBuf {
    let data = std::env::temp_dir().join(format!("rumi-perf-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data);
    seed(&data, rows);
    data
}

/// 向指定数据目录写入同口径样本（hub 往返基准复用）。
pub(crate) fn seed(data: &Path, rows: usize) {
    for i in 0..rows {
        let id = format!("card-{i:05}");
        let waits_dep = i % 10 == 9;
        let record = TaskRecord {
            id: id.clone(),
            goal: format!("Goal for {id}: 量化最短路径耗时样本卡 {i}"),
            status: TaskStatus::Todo,
            pause_req: !waits_dep,
            scope: "room".into(),
            runner: "runner".into(),
            depends_on: if waits_dep {
                vec![format!("card-{:05}", i - 1)]
            } else {
                Vec::new()
            },
            ..Default::default()
        };
        save(data, &record).unwrap();
        ledger::persist_meta(
            data,
            &id,
            "owner",
            "runner",
            record.status.as_str(),
            &record.goal,
            "",
            i as u64 + 1,
            "",
            "task",
            "room",
            "",
        );
    }
    ledger::persist_meta(
        data,
        "follow-up",
        "owner",
        "runner",
        "error",
        "Follow-up",
        "Failed",
        rows as u64 + 1,
        TARGET,
        "task",
        "room",
        "",
    );
}

fn timed<T>(rounds: usize, mut f: impl FnMut() -> T) -> (u128, T) {
    let start = Instant::now();
    let mut last = None;
    for _ in 0..rounds {
        last = Some(f());
    }
    (start.elapsed().as_millis(), last.unwrap())
}

/// 路径 1：matching 在列表／依赖可见性／恢复路径的耗时（rows=4000）。
#[test]
fn matching_paths_at_scale() {
    if !enabled() {
        return;
    }
    let data = fixture("matching", ROWS);
    let recovery_predicate = |record: &TaskRecord| {
        !record.deleted && record.pause_req && record.status == TaskStatus::Todo
    };
    // 冷读：matching 未启用缓存时回落 all_disk（逐文件读盘 + 解析 + 排序）。
    let (cold_matching, cold_rows) = timed(3, || matching(&data, |r| !r.deleted));
    let (cold_all_disk, _) = timed(3, || all_disk(&data));
    assert_eq!(cold_rows.len(), ROWS);
    ledger::cache::enable(&data);
    let (warm_matching, warm_rows) = timed(ROUNDS, || matching(&data, |r| !r.deleted));
    assert_eq!(warm_rows.len(), ROWS);
    let (list, list_rows) = timed(ROUNDS, || list(&data));
    assert_eq!(list_rows.len(), ROWS);
    let (list_open, _) = timed(ROUNDS, || list_open(&data));
    let (recovery, _) = timed(ROUNDS, || matching(&data, recovery_predicate));
    let ids = HashSet::from([TARGET.to_string()]);
    let (dep_visible, visible) = timed(ROUNDS, || {
        dependencies_visible(&data, "owner", &ids, true)
    });
    assert!(visible);
    println!(
        "[perf] matching rows={ROWS} rounds={ROUNDS} (cold rounds=3): \
         cold_matching={cold_matching}ms cold_all_disk={cold_all_disk}ms \
         warm_matching={warm_matching}ms list={list}ms list_open={list_open}ms \
         recovery_predicate={recovery}ms dependencies_visible={dep_visible}ms"
    );
    let _ = std::fs::remove_dir_all(&data);
}

/// 路径 3：单卡 show／任务追问入口链（rows=4000、rounds=20，与投影基线同口径）。
/// 不含网络与真实 LLM；追问量到待处理卡的需求合并落卡（continue_task 的落账段）。
#[test]
fn single_card_chains_at_scale() {
    if !enabled() {
        return;
    }
    let data = fixture("chains", ROWS);
    ledger::cache::enable(&data);
    let (projected_ms, record) = timed(ROUNDS, || projected(&data, TARGET));
    assert!(record.is_some());
    let (show_ms, shown) = timed(ROUNDS, || {
        crate::agent::tools::task::execute(
            &data,
            &serde_json::json!({"action":"show","task_id":TARGET}),
            None,
        )
    });
    assert!(shown.is_ok(), "{shown:?}");
    let (legacy_chain_ms, legacy) = timed(ROUNDS, || {
        let rows = ledger::query(
            &data,
            &ledger::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        view_one(&data, &rows, "owner", TARGET)
    });
    assert!(legacy.is_some());
    // 追问落账段：resolve + load + merge_requirement（每轮唯一文本，避免去重短路）。
    let mut round = 0usize;
    let (followup_ms, _) = timed(ROUNDS, || {
        round += 1;
        let id = crate::task_ops::resolve_task_id(&data, TARGET).unwrap();
        let _ = load(&data, &id).unwrap();
        merge_requirement(
            &data,
            &id,
            RequirementUpdate {
                source: "owner".into(),
                text: format!("补充线索 第{round}轮"),
            },
        )
        .unwrap()
    });
    println!(
        "[perf] single-card rows={ROWS} rounds={ROUNDS}: projected={projected_ms}ms \
         show_tool={show_ms}ms legacy_query_view_one={legacy_chain_ms}ms \
         followup_merge_requirement={followup_ms}ms"
    );
    let _ = std::fs::remove_dir_all(&data);
}

/// 路径 2：log/jobs 与 log/chat 回放的线性成本（真实日志量级，只读复制到临时目录）。
/// 同时量 save() 写路径成本：recent = 卡有 job 行；absent = 卡无 job 行。
/// 三态下 save 不再整读 log/jobs 做矛盾校验，两组只作对照基线。
#[test]
fn archive_replay_at_real_scale() {
    if !enabled() {
        return;
    }
    let real = PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".rumi/log");
    let data = std::env::temp_dir().join(format!("rumi-perf-archive-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data);
    std::fs::create_dir_all(data.join("log")).unwrap();
    let mut source = "synthetic";
    for name in ["jobs", "chat"] {
        let from = real.join(name);
        let to = data.join("log").join(name);
        if from.is_file() {
            std::fs::copy(&from, &to).unwrap();
            source = "copy-of-real-~/.rumi/log";
        } else {
            // 无真实日志时合成同量级文件（jobs ~98MB、chat ~5.6MB）。
            let mut text = String::new();
            let target = if name == "jobs" { 98_000_000 } else { 5_600_000 };
            let mut i = 0u64;
            while text.len() < target {
                if name == "jobs" {
                    text.push_str(&format!(
                        "{i}\tjob-{i:07}\towner\trunner\tdone\tGoal {i}\tResult {i}\t\ttask\troom\t\n"
                    ));
                } else {
                    text.push_str(&format!("{i}\troom\towner\t房间消息 {i}\n"));
                }
                i += 1;
            }
            std::fs::write(&to, text).unwrap();
        }
    }
    let jobs_bytes = std::fs::metadata(data.join("log/jobs")).unwrap().len();
    let chat_bytes = std::fs::metadata(data.join("log/chat")).unwrap().len();
    let (jobs_full_ms, rows) = timed(3, || {
        crate::agent::archive::read_job_lines(&data, None)
    });
    let jobs_text = std::fs::read_to_string(data.join("log/jobs")).unwrap();
    let last_id = jobs_text
        .lines()
        .rev()
        .filter_map(crate::agent::archive::parse_job_line)
        .map(|line| line.id)
        .find(|id| safe(id))
        .unwrap_or_else(|| "job-absent".into());
    let ids = HashSet::from([last_id.as_str()]);
    let (jobs_selected_ms, selected) = timed(3, || {
        crate::agent::archive::read_job_lines(&data, Some(&ids))
    });
    assert!(!rows.is_empty());
    assert!(!selected.is_empty());
    let (chat_tail_ms, tail) = timed(ROUNDS, || {
        crate::agent::archive::read_room_chat_tail(&data, 50)
    });
    assert_eq!(tail.len(), 50);
    // save() 写路径：recent 卡的最新 job 行就在文件尾部。
    let recent = TaskRecord {
        id: last_id.clone(),
        goal: "perf recent card".into(),
        status: TaskStatus::Todo,
        scope: "room".into(),
        ..Default::default()
    };
    save(&data, &recent).unwrap();
    let (save_recent_ms, _) = timed(ROUNDS, || save(&data, &recent));
    let absent = TaskRecord {
        id: "perf-card-no-jobs".into(),
        goal: "perf absent card".into(),
        status: TaskStatus::Todo,
        scope: "room".into(),
        ..Default::default()
    };
    save(&data, &absent).unwrap();
    let (save_absent_ms, _) = timed(ROUNDS, || save(&data, &absent));
    println!(
        "[perf] archive source={source} jobs_bytes={jobs_bytes} chat_bytes={chat_bytes} \
         job_rows={} : read_job_lines_full rounds=3 ={jobs_full_ms}ms \
         read_job_lines_selected rounds=3 ={jobs_selected_ms}ms \
         read_room_chat_tail rounds={ROUNDS} ={chat_tail_ms}ms \
         save_recent_job rounds={ROUNDS} ={save_recent_ms}ms \
         save_no_job rounds={ROUNDS} ={save_absent_ms}ms",
        rows.len()
    );
    let _ = std::fs::remove_dir_all(&data);
}

/// 供 hub 侧 list_sessions 往返基准复用的同口径夹具入口。
pub(crate) fn fixture_rows() -> usize {
    ROWS
}

pub(crate) fn perf_enabled() -> bool {
    enabled()
}
/// P0 对照：同一进程、同一份真实 log/jobs 副本上，交错计时「旧整读」与「新尾扫」，
/// 排除跨运行机器负载差异。recent = 尾部最新 id；absent = 无命中（最坏全扫）。
#[test]
fn last_job_phase_ab_at_real_scale() {
    if !enabled() {
        return;
    }
    let real = PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".rumi/log/jobs");
    let data = std::env::temp_dir().join(format!("rumi-perf-ab-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data);
    std::fs::create_dir_all(data.join("log")).unwrap();
    if real.is_file() {
        std::fs::copy(&real, data.join("log/jobs")).unwrap();
    } else {
        let mut text = String::new();
        let mut i = 0u64;
        while text.len() < 98_000_000 {
            text.push_str(&format!(
                "{i}\tjob-{i:07}\towner\trunner\tdone\tGoal {i}\tResult {i}\t\ttask\troom\t\n"
            ));
            i += 1;
        }
        std::fs::write(data.join("log/jobs"), text).unwrap();
    }
    let path = data.join("log/jobs");
    let bytes = std::fs::metadata(&path).unwrap().len();
    let text = std::fs::read_to_string(&path).unwrap();
    let recent_id = text
        .lines()
        .rev()
        .filter_map(crate::agent::archive::parse_job_line)
        .map(|l| l.id)
        .find(|id| safe(id))
        .unwrap_or_else(|| "job-absent".into());
    // 旧实现：整读 + 整文件 UTF-8 校验 + lines().rev()。
    let old = |job: &str| -> Option<(String, String)> {
        let raw = std::fs::read(&path).ok()?;
        let text = std::str::from_utf8(&raw).ok()?;
        for line in text.lines().rev() {
            if let Some((id, phase)) = crate::agent::archive::job_log_id_and_phase(line) {
                if id == job {
                    return Some((job.to_string(), phase.to_string()));
                }
            }
        }
        None
    };
    let new = |job: &str| -> Option<(String, String)> {
        let file = std::fs::File::open(&path).ok()?;
        super::store::last_job_phase_scan(file, job, 4 * 1024 * 1024)
    };
    let absent_id = "perf-card-no-jobs";
    assert_eq!(old(&recent_id), new(&recent_id));
    assert_eq!(old(absent_id), new(absent_id));
    let rounds = 10;
    let mut old_recent = 0u128;
    let mut new_recent = 0u128;
    let mut old_absent = 0u128;
    let mut new_absent = 0u128;
    for _ in 0..rounds {
        let t = Instant::now();
        let _ = old(&recent_id);
        old_recent += t.elapsed().as_millis();
        let t = Instant::now();
        let _ = new(&recent_id);
        new_recent += t.elapsed().as_millis();
        let t = Instant::now();
        let _ = old(absent_id);
        old_absent += t.elapsed().as_millis();
        let t = Instant::now();
        let _ = new(absent_id);
        new_absent += t.elapsed().as_millis();
    }
    println!(
        "[perf] last_job_phase A/B jobs_bytes={bytes} rounds={rounds} (interleaved, same process): \
         recent old={old_recent}ms new={new_recent}ms | absent old={old_absent}ms new={new_absent}ms"
    );
    let _ = std::fs::remove_dir_all(&data);
}

/// 改进 2/3/4 的同进程交错 A/B（10k 卡／100MB chat，同口径）。
/// old = 改前链路（全量 query+view / query+view_one / 顺读整文件），
/// new = 改后链路（记录投影短路 / 单卡 detail / 尾部倒扫）。同一进程同一份数据
/// 交错计时，排除跨运行负载差异。运行：
/// ```text
/// RUMI_PERF_SHORTEST_PATH=1 cargo test --locked --lib ledger::task::perf_bench::shortest_path_234_ab_at_scale -- --nocapture --test-threads=1
/// ```
#[test]
fn shortest_path_234_ab_at_scale() {
    if !enabled() {
        return;
    }
    const ROWS_234: usize = 10_000;
    const ROUNDS_234: usize = 20;
    let data = std::env::temp_dir().join(format!("rumi-perf-234-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data);
    // 现代房间卡：来源字段齐全、有 dispatch_id，命中改后快捷路径。
    for i in 0..ROWS_234 {
        let id = format!("card-{i:05}");
        let record = TaskRecord {
            id: id.clone(),
            goal: format!("Goal for {id}: 最短路径 2/3/4 样本卡 {i}"),
            status: TaskStatus::Todo,
            scope: "room".into(),
            runner: "runner".into(),
            dispatch_id: id.clone(),
            source: TaskSource { from: "owner".into(), ..Default::default() },
            depends_on: if i % 10 == 9 { vec![format!("card-{:05}", i - 1)] } else { Vec::new() },
            ..Default::default()
        };
        save(&data, &record).unwrap();
        ledger::persist_meta(
            &data, &id, "owner", "runner", record.status.as_str(), &record.goal, "",
            i as u64 + 1, "", "task", "room", "",
        );
    }
    ledger::cache::enable(&data);
    let ids = HashSet::from([TARGET.to_string()]);

    // 路径 2：dependencies_visible（needs_board=true）。
    let dep_old = || {
        let rows = ledger::query(&data, &ledger::JobQuery { id: None, limit: usize::MAX });
        let visible: HashSet<_> = view(&data, &rows, "owner").into_iter().map(|t| t.id).collect();
        ids.is_subset(&visible)
    };
    let dep_new = || dependencies_visible(&data, "owner", &ids, true);
    assert!(dep_old());
    assert!(dep_new());

    // 路径 3：Hub 单卡详情链。
    let detail_old = || {
        let rows = ledger::query(&data, &ledger::JobQuery { id: None, limit: usize::MAX });
        view_one(&data, &rows, "owner", TARGET)
    };
    let detail_new = || detail(&data, "owner", TARGET);
    assert!(detail_old().is_some());
    assert!(detail_new().is_some());

    let mut dep_old_ms = 0u128;
    let mut dep_new_ms = 0u128;
    let mut detail_old_ms = 0u128;
    let mut detail_new_ms = 0u128;
    for _ in 0..ROUNDS_234 {
        let t = Instant::now(); let _ = dep_old(); dep_old_ms += t.elapsed().as_millis();
        let t = Instant::now(); let _ = dep_new(); dep_new_ms += t.elapsed().as_millis();
        let t = Instant::now(); let _ = detail_old(); detail_old_ms += t.elapsed().as_millis();
        let t = Instant::now(); let _ = detail_new(); detail_new_ms += t.elapsed().as_millis();
    }
    println!(
        "[perf] 234 cards rows={ROWS_234} rounds={ROUNDS_234} (interleaved, same process): \
         dependencies_visible old={dep_old_ms}ms new={dep_new_ms}ms | \
         single_card_detail old={detail_old_ms}ms new={detail_new_ms}ms"
    );

    // 路径 4：read_room_chat_tail（100MB 合成 room 聊天）。
    std::fs::create_dir_all(data.join("log")).unwrap();
    let chat = data.join("log/chat");
    let mut text = String::new();
    let mut i = 0u64;
    while text.len() < 100_000_000 {
        text.push_str(&format!("{i}\troom\towner\t房间消息 {i} 甲乙丙丁\n"));
        i += 1;
    }
    std::fs::write(&chat, &text).unwrap();
    drop(text);
    let chat_bytes = std::fs::metadata(&chat).unwrap().len();
    let tail_old = || crate::agent::archive::read_room_chat_tail_forward(&data, 50);
    let tail_new = || crate::agent::archive::read_room_chat_tail(&data, 50);
    assert_eq!(tail_old().len(), 50);
    assert_eq!(tail_new().len(), 50);
    // 干净文件上改后输出须与改前逐条一致。
    let same = tail_old().iter().zip(tail_new().iter()).all(|(a, b)| {
        matches!((a, b), (rumi_core::protocol::Hist::Msg { id: ia, .. }, rumi_core::protocol::Hist::Msg { id: ib, .. }) if ia == ib)
    });
    assert!(same, "chat tail output diverged");
    let mut tail_old_ms = 0u128;
    let mut tail_new_ms = 0u128;
    for _ in 0..ROUNDS_234 {
        let t = Instant::now(); let _ = tail_old(); tail_old_ms += t.elapsed().as_millis();
        let t = Instant::now(); let _ = tail_new(); tail_new_ms += t.elapsed().as_millis();
    }
    println!(
        "[perf] 234 chat chat_bytes={chat_bytes} rounds={ROUNDS_234} (interleaved, same process): \
         read_room_chat_tail old={tail_old_ms}ms new={tail_new_ms}ms"
    );
    let _ = std::fs::remove_dir_all(&data);
}

/// 改进 5 的同进程交错 A/B（合成 log/jobs ≥100MB、约 6 万行，rounds=20）。
/// old = 改前顺读（全量整读 / ids 逐行过滤），new = 改后版本缓存索引读。
/// 同一进程同一份数据交错计时，每轮断言 old/new 输出逐行一致。运行：
/// ```text
/// RUMI_PERF_SHORTEST_PATH=1 cargo test --locked --lib ledger::task::perf_bench::shortest_path_5_ab_at_scale -- --nocapture --test-threads=1
/// ```
#[test]
fn shortest_path_5_ab_at_scale() {
    if !enabled() {
        return;
    }
    const ROUNDS_5: usize = 20;
    let data = std::env::temp_dir().join(format!("rumi-perf-5-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data);
    std::fs::create_dir_all(data.join("log")).unwrap();
    // 与 perf-1 基线同量级：100MB / ~6 万行（行均 ~1.7KB，含多字节）。
    let pad = "最短路径回放样本甲乙丙丁戊己庚辛壬癸".repeat(30);
    let mut text = String::new();
    let mut i = 0u64;
    while text.len() < 100_000_000 {
        text.push_str(&format!(
            "{i}\tjob-{i:07}\towner\trunner\tdone\tGoal {i}\tResult {i} {pad}\t\ttask\troom\t\n"
        ));
        i += 1;
    }
    std::fs::write(data.join("log/jobs"), &text).unwrap();
    drop(text);
    let bytes = std::fs::metadata(data.join("log/jobs")).unwrap().len();
    let last_id = format!("job-{:07}", i - 1);
    let ids = HashSet::from([last_id.as_str()]);
    let old_full = || crate::agent::archive::read_job_lines_full_forward(&data);
    let new_full = || crate::agent::archive::read_job_lines(&data, None);
    let old_ids = || crate::agent::archive::read_job_lines_selected_forward(&data, &ids);
    let new_ids = || crate::agent::archive::read_job_lines(&data, Some(&ids));
    let (mut full_old_ms, mut full_new_ms) = (0u128, 0u128);
    let (mut ids_old_ms, mut ids_new_ms) = (0u128, 0u128);
    let (mut full_old_cold, mut full_new_cold) = (0u128, 0u128);
    let (mut ids_old_cold, mut ids_new_cold) = (0u128, 0u128);
    for round in 0..ROUNDS_5 {
        let t = Instant::now();
        let of = old_full();
        let d = t.elapsed().as_millis();
        full_old_ms += d;
        let t = Instant::now();
        let nf = new_full();
        let e = t.elapsed().as_millis();
        full_new_ms += e;
        assert_eq!(of, nf, "full output diverged at round {round}");
        let t = Instant::now();
        let os = old_ids();
        let d = t.elapsed().as_millis();
        ids_old_ms += d;
        let t = Instant::now();
        let ns = new_ids();
        let e = t.elapsed().as_millis();
        ids_new_ms += e;
        assert_eq!(os, ns, "selected output diverged at round {round}");
        assert!(!of.is_empty());
        assert!(!os.is_empty());
        if round == 0 {
            (full_old_cold, full_new_cold, ids_old_cold, ids_new_cold) = (
                full_old_ms, full_new_ms, ids_old_ms, ids_new_ms,
            );
        }
    }
    println!(
        "[perf] 5 jobs bytes={bytes} rows={i} rounds={ROUNDS_5} (interleaved, same process): \
         full old={full_old_ms}ms new={full_new_ms}ms (cold old={full_old_cold}ms new={full_new_cold}ms) | \
         selected old={ids_old_ms}ms new={ids_new_ms}ms (cold old={ids_old_cold}ms new={ids_new_cold}ms)"
    );
    let _ = std::fs::remove_dir_all(&data);
}
