use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::jobs::task::{self, TaskRecord, TaskStatus};
use crate::jobs::{self, JobQuery};

pub(crate) fn entry(args: &[String]) -> i32 {
    match parse(args) {
        Ok(Action::Help) => {
            print_help();
            0
        }
        Ok(Action::Stats { data, by_week }) => match collect(&data) {
            Ok(cards) => {
                print!("{}", render(&cards, by_week));
                0
            }
            Err(error) => {
                eprintln!("rumi stats: {error}");
                1
            }
        },
        Err(message) => {
            eprintln!("rumi stats: {message}");
            2
        }
    }
}

enum Action {
    Help,
    Stats { data: PathBuf, by_week: bool },
}

fn parse(args: &[String]) -> Result<Action, String> {
    let mut data = None;
    let mut by_week = false;
    let mut help = false;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-h" | "--help" => help = true,
            "--week" => by_week = true,
            "--data" => {
                data = Some(
                    it.next()
                        .map(String::as_str)
                        .filter(|value| !value.is_empty())
                        .ok_or_else(|| "缺少 --data 值".to_string())?
                        .to_string(),
                );
            }
            other => return Err(format!("未知参数 {other}")),
        }
    }
    if help {
        return Ok(Action::Help);
    }
    Ok(Action::Stats {
        data: crate::cli::data_dir(data.as_deref()),
        by_week,
    })
}

#[derive(Debug, Clone)]
struct CardMetric {
    created_ms: u64,
    completed: bool,
    rounds: u32,
    tokens: u64,
    empty_rounds: u32,
}

fn collect(data: &Path) -> std::io::Result<Vec<CardMetric>> {
    let cards = task::matching(data, |record| is_fix_card(record) && !record.deleted);
    if cards.is_empty() {
        return Ok(Vec::new());
    }
    let job_rows = jobs::query(
        data,
        &JobQuery {
            id: None,
            limit: usize::MAX,
        },
    );
    let known_jobs: HashSet<String> = job_rows.into_iter().map(|row| row.id).collect();
    let turn_files = turn_file_map(data)?;
    let mut token_cache: HashMap<String, u64> = HashMap::new();
    let mut out = Vec::with_capacity(cards.len());
    for record in cards {
        let mut ids = record.jobs.clone();
        if ids.is_empty() {
            ids.push(record.id.clone());
        }
        ids.sort();
        ids.dedup();
        let rounds = ids.iter().filter(|id| known_jobs.contains(*id)).count() as u32;
        let rounds = if rounds == 0 {
            ids.len() as u32
        } else {
            rounds
        };
        let tokens = ids
            .iter()
            .map(|id| {
                if let Some(tokens) = token_cache.get(id) {
                    return *tokens;
                }
                let tokens = turn_files
                    .get(id)
                    .and_then(|path| parse_turn_tokens(path).ok())
                    .unwrap_or(0);
                token_cache.insert(id.clone(), tokens);
                tokens
            })
            .sum();
        let empty_rounds = task::read_log(data, &record.id)
            .iter()
            .filter(|line| line.get("event") == Some(&Value::String("continue_empty".into())))
            .count() as u32;
        out.push(CardMetric {
            created_ms: record.created_ms,
            completed: record.status == TaskStatus::Done,
            rounds,
            tokens,
            empty_rounds,
        });
    }
    Ok(out)
}

fn is_fix_card(record: &TaskRecord) -> bool {
    [
        record.title.as_str(),
        record.goal.as_str(),
        record.original_request.as_str(),
    ]
    .iter()
    .any(|text| text.contains("【修复卡】"))
}

fn turn_file_map(data: &Path) -> std::io::Result<HashMap<String, PathBuf>> {
    let mut map = HashMap::new();
    let dir = data.join("log/t");
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(map),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let job_id = match name.split_once('-') {
            Some((prefix, id))
                if prefix.len() == 20 && prefix.bytes().all(|byte| byte.is_ascii_digit()) =>
            {
                id.to_string()
            }
            _ => name,
        };
        map.insert(job_id, entry.path());
    }
    Ok(map)
}

fn parse_turn_tokens(path: &Path) -> std::io::Result<u64> {
    let text = std::fs::read_to_string(path)?;
    let mut in_timing = false;
    let mut tokens = 0u64;
    for line in text.lines() {
        if line.starts_with("--- ") {
            in_timing = line.trim() == "--- timing";
            continue;
        }
        if !in_timing {
            continue;
        }
        let line = line.trim();
        if !line.starts_with('{') {
            continue;
        }
        let Ok(json) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        tokens = tokens.saturating_add(json["input_tokens"].as_u64().unwrap_or(0));
        tokens = tokens.saturating_add(json["cache_read_tokens"].as_u64().unwrap_or(0));
    }
    Ok(tokens)
}

#[derive(Default)]
struct Aggregate {
    cards: usize,
    completed: usize,
    one_pass: usize,
    rounds_sum: u64,
    tokens_sum: u64,
    empty_sum: u64,
}

impl Aggregate {
    fn add(&mut self, card: &CardMetric) {
        self.cards += 1;
        self.rounds_sum = self.rounds_sum.saturating_add(card.rounds as u64);
        self.tokens_sum = self.tokens_sum.saturating_add(card.tokens);
        self.empty_sum = self.empty_sum.saturating_add(card.empty_rounds as u64);
        if card.completed {
            self.completed += 1;
            if card.rounds == 1 {
                self.one_pass += 1;
            }
        }
    }

    fn one_pass_rate(&self) -> f64 {
        if self.completed == 0 {
            0.0
        } else {
            (self.one_pass as f64) * 100.0 / (self.completed as f64)
        }
    }

    fn avg_rounds(&self) -> f64 {
        if self.cards == 0 {
            0.0
        } else {
            self.rounds_sum as f64 / self.cards as f64
        }
    }

    fn avg_tokens(&self) -> f64 {
        if self.cards == 0 {
            0.0
        } else {
            self.tokens_sum as f64 / self.cards as f64
        }
    }

    fn avg_empty(&self) -> f64 {
        if self.cards == 0 {
            0.0
        } else {
            self.empty_sum as f64 / self.cards as f64
        }
    }
}

fn render(cards: &[CardMetric], by_week: bool) -> String {
    if cards.is_empty() {
        return "没有修复卡统计数据。\n".into();
    }
    let mut all = Aggregate::default();
    for card in cards {
        all.add(card);
    }
    let mut out = String::new();
    out.push_str("修复卡统计（基于 log/jobs + log/task）\n");
    out.push_str(&format!("卡数  {}\n", all.cards));
    out.push_str(&format!(
        "一次通过率  {:.2}% ({}/{})\n",
        all.one_pass_rate(),
        all.one_pass,
        all.completed
    ));
    out.push_str(&format!("平均轮数  {:.2}\n", all.avg_rounds()));
    out.push_str(&format!("单卡 token（平均）  {:.2}\n", all.avg_tokens()));
    out.push_str(&format!(
        "空转轮数（总计/单卡平均）  {} / {:.2}\n",
        all.empty_sum,
        all.avg_empty()
    ));
    if by_week {
        let mut weekly: BTreeMap<i64, Aggregate> = BTreeMap::new();
        for card in cards {
            weekly
                .entry(week_start_days(card.created_ms))
                .or_default()
                .add(card);
        }
        out.push_str("\n按周（周一）\n");
        out.push_str("week_start  卡数  已完成  一次通过率  平均轮数  单卡token均值  空转总数\n");
        for (day, agg) in weekly.iter().rev() {
            out.push_str(&format!(
                "{}  {}  {}  {:.2}%  {:.2}  {:.2}  {}\n",
                format_day(*day),
                agg.cards,
                agg.completed,
                agg.one_pass_rate(),
                agg.avg_rounds(),
                agg.avg_tokens(),
                agg.empty_sum
            ));
        }
    }
    out
}

fn week_start_days(ms: u64) -> i64 {
    let day = (ms / 86_400_000) as i64;
    let monday_based_weekday = (day + 3).rem_euclid(7);
    day - monday_based_weekday
}

fn format_day(day: i64) -> String {
    let (year, month, date) = civil_from_days(day);
    format!("{year:04}-{month:02}-{date:02}")
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    (year + i64::from(month <= 2), month, day)
}

fn print_help() {
    println!(
        "\
rumi stats — 修复卡质量指标

  rumi stats              输出修复卡一次通过率、平均轮数、单卡 token、空转轮数
  rumi stats --week       额外按周输出
  rumi stats --data DIR   指定数据目录（默认 ~/.rumi）
"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::persist;
    use crate::test_util::scratch;

    #[test]
    fn stats_render_fix_card_metrics_and_weekly_rows() {
        let data = scratch();
        std::fs::create_dir_all(data.join("log/t")).unwrap();

        persist(
            &data,
            "fiction-job-a",
            "FictionUser",
            "FictionAgent",
            "done",
            "task A",
            "result A",
            1_736_128_000_000,
        );
        persist(
            &data,
            "fiction-job-b1",
            "FictionUser",
            "FictionAgent",
            "done",
            "task B1",
            "result B1",
            1_736_214_400_000,
        );
        persist(
            &data,
            "fiction-job-b2",
            "FictionUser",
            "FictionAgent",
            "done",
            "task B2",
            "result B2",
            1_736_214_500_000,
        );

        std::fs::write(
            data.join("log/t/00000000000000000001-fiction-job-a"),
            "--- timing\n{\"input_tokens\":100,\"cache_read_tokens\":20}\n",
        )
        .unwrap();
        std::fs::write(
            data.join("log/t/00000000000000000002-fiction-job-b1"),
            "--- timing\n{\"input_tokens\":50}\n",
        )
        .unwrap();
        std::fs::write(
            data.join("log/t/00000000000000000003-fiction-job-b2"),
            "--- timing\n{\"input_tokens\":70,\"cache_read_tokens\":10}\n",
        )
        .unwrap();

        let mut card_a = TaskRecord {
            id: "fiction-card-a".into(),
            title: "【修复卡】fiction A".into(),
            goal: "fix A".into(),
            original_request: "fix A".into(),
            status: TaskStatus::Done,
            created_ms: 1_736_128_000_000,
            updated_ms: 1_736_128_000_000,
            jobs: vec!["fiction-job-a".into()],
            ..Default::default()
        };
        task::save(&data, &card_a).unwrap();
        task::append_log(
            &data,
            "fiction-card-a",
            "continue_empty",
            None,
            "fiction-job-a",
            "fiction empty",
        );

        card_a.id = "fiction-card-b".into();
        card_a.title = "【修复卡】fiction B".into();
        card_a.jobs = vec!["fiction-job-b1".into(), "fiction-job-b2".into()];
        card_a.created_ms = 1_736_214_400_000;
        card_a.updated_ms = 1_736_214_500_000;
        task::save(&data, &card_a).unwrap();

        let cards = collect(&data).unwrap();
        assert_eq!(cards.len(), 2);
        let rendered = render(&cards, true);
        assert!(rendered.contains("一次通过率  50.00% (1/2)"), "{rendered}");
        assert!(rendered.contains("平均轮数  1.50"), "{rendered}");
        assert!(
            rendered.contains("单卡 token（平均）  125.00"),
            "{rendered}"
        );
        assert!(
            rendered.contains("空转轮数（总计/单卡平均）  1 / 0.50"),
            "{rendered}"
        );
        assert!(rendered.contains("week_start"), "{rendered}");
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn stats_parse_rejects_unknown_flags() {
        assert!(parse(&["--unknown".into()]).is_err());
        assert!(parse(&["--data".into()]).is_err());
    }

    #[test]
    fn week_start_uses_monday() {
        // 2025-01-01 (Wed) should map to Monday 2024-12-30.
        let day = week_start_days(1_735_689_600_000);
        assert_eq!(format_day(day), "2024-12-30");
    }
}
