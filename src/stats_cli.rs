use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::jobs::task::{self, TaskRecord, TaskStatus};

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
    tokens: u64,
}

fn collect(data: &Path) -> std::io::Result<Vec<CardMetric>> {
    let cards = task::matching(data, |record| is_fix_card(record) && !record.deleted);
    if cards.is_empty() {
        return Ok(Vec::new());
    }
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
        out.push(CardMetric {
            created_ms: record.created_ms,
            completed: record.status == TaskStatus::Done,
            tokens,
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
    tokens_sum: u64,
}

impl Aggregate {
    fn add(&mut self, card: &CardMetric) {
        self.cards += 1;
        self.tokens_sum = self.tokens_sum.saturating_add(card.tokens);
        if card.completed {
            self.completed += 1;
        }
    }

    fn avg_tokens(&self) -> f64 {
        if self.cards == 0 {
            0.0
        } else {
            self.tokens_sum as f64 / self.cards as f64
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
    out.push_str(&format!("已完成  {}\n", all.completed));
    out.push_str(&format!("单卡 token（平均）  {:.2}\n", all.avg_tokens()));
    if by_week {
        let mut weekly: BTreeMap<i64, Aggregate> = BTreeMap::new();
        for card in cards {
            weekly
                .entry(week_start_days(card.created_ms))
                .or_default()
                .add(card);
        }
        out.push_str("\n按周（周一）\n");
        out.push_str("week_start  卡数  已完成  单卡token均值\n");
        for (day, agg) in weekly.iter().rev() {
            out.push_str(&format!(
                "{}  {}  {}  {:.2}\n",
                format_day(*day),
                agg.cards,
                agg.completed,
                agg.avg_tokens(),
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

  rumi stats              输出修复卡数量、完成数、单卡 token
  rumi stats --week       额外按周输出
  rumi stats --data DIR   指定数据目录（默认 ~/.rumi）
"
    );
}
