//! Cron 表达式解析与下次运行计算（docs/plan/cron.md S2）。
//!
//! 支持 5 段（分 时 日 月 周）：`*`、`n`、`a-b`、列表、`*/n`、`a-b/n`，周 0 与 7 都是周日；
//! 日与周同时受限时按标准 cron 取「或」。简写：`@yearly` `@monthly` `@weekly` `@daily`
//! `@midnight` `@hourly` 与 `@every 1h30m`（单位 s/m/h/d，不足 1 分钟按 1 分钟）。
//! 时区只支持固定偏移（Asia/Shanghai 等无夏令时地区、UTC、`+08:00`），不涉及夏令时。

// S3 调度器接入前暂无调用方。
#![allow(dead_code)]

const MIN_MS: i64 = 60_000;
const DAY_MIN: i64 = 1440;
/// 向前/向后找匹配日期的最大天数（覆盖 2 月 29 日恰逢某周几的 28 年周期）。
const SCAN_DAYS: i64 = 366 * 30;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Spec {
    Fields(Fields),
    /// 固定间隔（ms），从 anchor 起算。
    Every(i64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fields {
    min: u64,
    hour: u32,
    dom: u32,
    month: u16,
    dow: u8,
    dom_any: bool,
    dow_any: bool,
}

fn field(src: &str, lo: u32, hi: u32) -> Result<(u64, bool), String> {
    let mut bits = 0u64;
    for part in src.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((r, s)) => (
                r,
                s.parse::<u32>().map_err(|_| format!("步长无效：{part}"))?,
            ),
            None => (part, 1),
        };
        if step == 0 {
            return Err(format!("步长不能为 0：{part}"));
        }
        let (a, b) = if range == "*" {
            (lo, hi)
        } else if let Some((a, b)) = range.split_once('-') {
            (num(a, lo, hi)?, num(b, lo, hi)?)
        } else {
            let a = num(range, lo, hi)?;
            (a, if part.contains('/') { hi } else { a })
        };
        if a > b {
            return Err(format!("范围颠倒：{part}"));
        }
        let mut v = a;
        while v <= b {
            bits |= 1 << v;
            v += step;
        }
    }
    Ok((bits, src == "*"))
}

fn num(s: &str, lo: u32, hi: u32) -> Result<u32, String> {
    match s.parse::<u32>() {
        Ok(v) if (lo..=hi).contains(&v) => Ok(v),
        _ => Err(format!("取值超出 {lo}-{hi}：{s}")),
    }
}

fn every(s: &str) -> Result<i64, String> {
    let mut total = 0i64;
    let mut n = String::new();
    for c in s.chars() {
        if c.is_ascii_digit() {
            n.push(c);
            continue;
        }
        let v: i64 = n.parse().map_err(|_| format!("间隔无效：{s}"))?;
        n.clear();
        total += v * match c {
            's' => 1_000,
            'm' => MIN_MS,
            'h' => 60 * MIN_MS,
            'd' => DAY_MIN * MIN_MS,
            _ => return Err(format!("间隔单位只支持 s/m/h/d：{s}")),
        };
    }
    if !n.is_empty() || total <= 0 {
        return Err(format!("间隔无效：{s}"));
    }
    Ok(total.max(MIN_MS))
}

pub fn parse(expr: &str) -> Result<Spec, String> {
    let expr = expr.trim();
    let five = match expr {
        "@yearly" | "@annually" => "0 0 1 1 *",
        "@monthly" => "0 0 1 * *",
        "@weekly" => "0 0 * * 0",
        "@daily" | "@midnight" => "0 0 * * *",
        "@hourly" => "0 * * * *",
        _ => match expr.strip_prefix("@every") {
            Some(rest) => return every(rest.trim()).map(Spec::Every),
            None if expr.starts_with('@') => return Err(format!("未知简写：{expr}")),
            None => expr,
        },
    };
    let parts: Vec<&str> = five.split_whitespace().collect();
    let [mi, h, d, mo, w] = parts[..] else {
        return Err(format!("需要 5 段（分 时 日 月 周）：{expr}"));
    };
    let (min, _) = field(mi, 0, 59)?;
    let (hour, _) = field(h, 0, 23)?;
    let (dom, dom_any) = field(d, 1, 31)?;
    let (month, _) = field(mo, 1, 12)?;
    let (mut dow, dow_any) = field(w, 0, 7)?;
    if dow & (1 << 7) != 0 {
        dow = (dow | 1) & 0x7f;
    }
    Ok(Spec::Fields(Fields {
        min,
        hour: hour as u32,
        dom: dom as u32,
        month: month as u16,
        dow: dow as u8,
        dom_any,
        dow_any,
    }))
}

/// 时区 → 相对 UTC 的分钟偏移；只认固定偏移时区。
pub fn tz_offset(tz: &str) -> Result<i64, String> {
    match tz.trim() {
        "" | "UTC" | "Etc/UTC" | "Z" => Ok(0),
        "Asia/Shanghai" | "Asia/Chongqing" | "Asia/Harbin" | "PRC" | "Asia/Hong_Kong"
        | "Asia/Macau" | "Asia/Taipei" | "Asia/Singapore" => Ok(480),
        "Asia/Tokyo" | "Asia/Seoul" => Ok(540),
        s => {
            let (sign, rest) = match s.strip_prefix("UTC").unwrap_or(s).split_at_checked(1) {
                Some(("+", r)) => (1, r),
                Some(("-", r)) => (-1, r),
                _ => return Err(format!("不支持的时区：{tz}")),
            };
            let (h, m) = rest.split_once(':').unwrap_or((rest, "0"));
            match (h.parse::<i64>(), m.parse::<i64>()) {
                (Ok(h), Ok(m)) if h <= 14 && m < 60 => Ok(sign * (h * 60 + m)),
                _ => Err(format!("不支持的时区：{tz}")),
            }
        }
    }
}

/// 公历日期 → 1970-01-01 起的天数（Hinnant 算法）。
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (
        if m <= 2 {
            yoe + era * 400 + 1
        } else {
            yoe + era * 400
        },
        m,
        d,
    )
}

impl Fields {
    fn day_ok(&self, day: i64) -> bool {
        let (_, m, d) = civil_from_days(day);
        let w = (day + 4).rem_euclid(7) as u32; // 1970-01-01 是周四
        let dom = self.dom & (1 << d) != 0;
        let dow = self.dow & (1 << w) != 0;
        self.month & (1 << m) != 0
            && match (self.dom_any, self.dow_any) {
                (false, false) => dom || dow,
                _ => dom && dow,
            }
    }

    fn time_ok(&self, minute_of_day: i64) -> bool {
        let (h, m) = (minute_of_day / 60, minute_of_day % 60);
        self.hour & (1 << h) != 0 && self.min & (1 << m) != 0
    }

    /// 本地分钟数 ≥ from 的第一个匹配。
    fn first_at_or_after(&self, from: i64) -> Option<i64> {
        let day0 = from.div_euclid(DAY_MIN);
        for day in day0..day0 + SCAN_DAYS {
            if !self.day_ok(day) {
                continue;
            }
            let start = if day == day0 {
                from - day0 * DAY_MIN
            } else {
                0
            };
            if let Some(t) = (start..DAY_MIN).find(|&t| self.time_ok(t)) {
                return Some(day * DAY_MIN + t);
            }
        }
        None
    }

    /// 本地分钟数 ≤ to 的最后一个匹配。
    fn last_at_or_before(&self, to: i64) -> Option<i64> {
        let day0 = to.div_euclid(DAY_MIN);
        for day in (day0 - SCAN_DAYS..=day0).rev() {
            if !self.day_ok(day) {
                continue;
            }
            let end = if day == day0 {
                to - day0 * DAY_MIN
            } else {
                DAY_MIN - 1
            };
            if let Some(t) = (0..=end).rev().find(|&t| self.time_ok(t)) {
                return Some(day * DAY_MIN + t);
            }
        }
        None
    }
}

/// 严格晚于 `after_ms` 的下次运行（UTC ms）。`@every` 从 `anchor_ms` 起按间隔对齐。
pub fn next_after(spec: &Spec, tz_min: i64, after_ms: i64, anchor_ms: i64) -> Option<i64> {
    match spec {
        Spec::Every(step) => {
            if after_ms < anchor_ms {
                return Some(anchor_ms);
            }
            Some(anchor_ms + ((after_ms - anchor_ms) / step + 1) * step)
        }
        Spec::Fields(f) => {
            let local = (after_ms + tz_min * MIN_MS).div_euclid(MIN_MS) + 1;
            f.first_at_or_after(local).map(|m| (m - tz_min) * MIN_MS)
        }
    }
}

/// 不晚于 `at_ms` 的最近一个应运行时刻（UTC ms）。
pub fn last_at_or_before(spec: &Spec, tz_min: i64, at_ms: i64, anchor_ms: i64) -> Option<i64> {
    match spec {
        Spec::Every(step) => {
            (at_ms >= anchor_ms).then(|| anchor_ms + (at_ms - anchor_ms) / step * step)
        }
        Spec::Fields(f) => {
            let local = (at_ms + tz_min * MIN_MS).div_euclid(MIN_MS);
            f.last_at_or_before(local).map(|m| (m - tz_min) * MIN_MS)
        }
    }
}

/// 错过补跑判定：`(last_due, now]` 内有应运行时刻则返回最近那一个（只补一次）；
/// `last_due == 0`（从未触发过）不补，等下一个周期。
pub fn missed(spec: &Spec, tz_min: i64, last_due: i64, now: i64, anchor_ms: i64) -> Option<i64> {
    if last_due <= 0 {
        return None;
    }
    last_at_or_before(spec, tz_min, now, anchor_ms).filter(|&due| due > last_due)
}

fn single(bits: u64) -> Option<u32> {
    (bits.count_ones() == 1).then(|| bits.trailing_zeros())
}

const WEEK: [&str; 7] = ["日", "一", "二", "三", "四", "五", "六"];

/// 人话显示，如「每天 03:00」「工作日 09:30」「每 2 小时」；认不出的回落原表达式。
pub fn human(expr: &str) -> String {
    let Ok(spec) = parse(expr) else {
        return expr.trim().to_string();
    };
    let f = match spec {
        Spec::Every(ms) => {
            let mins = ms / MIN_MS;
            return match mins {
                m if m % DAY_MIN == 0 => format!("每 {} 天", m / DAY_MIN),
                m if m % 60 == 0 => format!("每 {} 小时", m / 60),
                m => format!("每 {m} 分钟"),
            };
        }
        Spec::Fields(f) => f,
    };
    let fallback = || format!("按 cron：{}", expr.trim());
    let Some(m) = single(f.min) else {
        return fallback();
    };
    let all_months = f.month == 0x1ffe;
    if f.hour == 0xff_ffff {
        return if f.dom_any && f.dow_any && all_months {
            format!("每小时第 {m} 分")
        } else {
            fallback()
        };
    }
    let Some(h) = single(f.hour as u64) else {
        return fallback();
    };
    let at = format!("{h:02}:{m:02}");
    match (f.dom_any, f.dow_any, all_months) {
        (true, true, true) => format!("每天 {at}"),
        (true, false, true) if f.dow == 0b0111110 => format!("工作日 {at}"),
        (true, false, true) if f.dow == 0b1000001 => format!("周末 {at}"),
        (true, false, true) => {
            let days: Vec<&str> = (0..7)
                .filter(|w| f.dow & (1 << w) != 0)
                .map(|w| WEEK[w])
                .collect();
            format!("每周{} {at}", days.join("、"))
        }
        (false, true, true) => match single(f.dom as u64) {
            Some(d) => format!("每月 {d} 日 {at}"),
            None => fallback(),
        },
        (false, true, false) => match (single(f.month as u64), single(f.dom as u64)) {
            (Some(mo), Some(d)) => format!("每年 {mo} 月 {d} 日 {at}"),
            _ => fallback(),
        },
        _ => fallback(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SH: i64 = 480;

    /// 上海本地时间 → UTC ms。
    fn sh(y: i64, mo: u32, d: u32, h: i64, mi: i64) -> i64 {
        ((days_from_civil(y, mo, d) * DAY_MIN + h * 60 + mi) - SH) * MIN_MS
    }

    fn next(expr: &str, after: i64) -> i64 {
        next_after(&parse(expr).unwrap(), SH, after, 0).unwrap()
    }

    #[test]
    fn civil_roundtrip() {
        for day in [-1, 0, 11_016, 19_782, 20_454, 47_541] {
            let (y, m, d) = civil_from_days(day);
            assert_eq!(days_from_civil(y, m, d), day);
        }
        assert_eq!(civil_from_days(days_from_civil(2028, 2, 29)), (2028, 2, 29));
    }

    #[test]
    fn daily_next_run_in_shanghai_and_cross_day() {
        // 11-02 20:00 上海 → 次日 03:00
        assert_eq!(
            next("0 3 * * *", sh(2026, 11, 2, 20, 0)),
            sh(2026, 11, 3, 3, 0)
        );
        // 正好在 03:00 时严格往后
        assert_eq!(
            next("0 3 * * *", sh(2026, 11, 3, 3, 0)),
            sh(2026, 11, 4, 3, 0)
        );
        // 上海 03:00 = UTC 前一天 19:00
        assert_eq!(sh(2026, 11, 3, 3, 0) % (DAY_MIN * MIN_MS), 19 * 60 * MIN_MS);
        assert_eq!(
            next("@daily", sh(2026, 12, 31, 23, 59)),
            sh(2027, 1, 1, 0, 0)
        );
    }

    #[test]
    fn month_end_and_leap_year() {
        // 31 日只落在大月
        assert_eq!(
            next("0 0 31 * *", sh(2026, 4, 1, 0, 0)),
            sh(2026, 5, 31, 0, 0)
        );
        // 2 月 29 日：2026 → 2028
        assert_eq!(
            next("0 12 29 2 *", sh(2026, 3, 1, 0, 0)),
            sh(2028, 2, 29, 12, 0)
        );
        // 2100 不是闰年，跳到 2104
        assert_eq!(
            next("0 0 29 2 *", sh(2097, 1, 1, 0, 0)),
            sh(2104, 2, 29, 0, 0)
        );
        assert_eq!(
            next("@monthly", sh(2026, 1, 31, 12, 0)),
            sh(2026, 2, 1, 0, 0)
        );
    }

    #[test]
    fn weekdays_steps_and_dom_or_dow() {
        // 2026-11-07 是周六 → 工作日下一个是 11-09 周一
        assert_eq!(
            next("30 9 * * 1-5", sh(2026, 11, 7, 0, 0)),
            sh(2026, 11, 9, 9, 30)
        );
        // 7 = 周日
        assert_eq!(
            next("0 0 * * 7", sh(2026, 11, 2, 0, 0)),
            sh(2026, 11, 8, 0, 0)
        );
        assert_eq!(
            next("*/15 * * * *", sh(2026, 11, 2, 10, 7)),
            sh(2026, 11, 2, 10, 15)
        );
        // 日与周同时受限取「或」：1 号或周一
        assert_eq!(
            next("0 0 1 * 1", sh(2026, 11, 2, 1, 0)),
            sh(2026, 11, 9, 0, 0)
        );
        assert_eq!(
            next("0 0 1 * 1", sh(2026, 11, 28, 0, 0)),
            sh(2026, 11, 30, 0, 0)
        );
    }

    #[test]
    fn every_shorthand_aligns_to_anchor() {
        let spec = parse("@every 1h30m").unwrap();
        assert_eq!(spec, Spec::Every(90 * MIN_MS));
        let a = sh(2026, 11, 2, 0, 0);
        assert_eq!(next_after(&spec, SH, a - 5, a), Some(a));
        assert_eq!(next_after(&spec, SH, a, a), Some(a + 90 * MIN_MS));
        assert_eq!(
            next_after(&spec, SH, a + 100 * MIN_MS, a),
            Some(a + 180 * MIN_MS)
        );
        assert_eq!(parse("@every 10s").unwrap(), Spec::Every(MIN_MS));
    }

    #[test]
    fn missed_catch_up_only_once() {
        let spec = parse("0 3 * * *").unwrap();
        let last = sh(2026, 10, 30, 3, 0);
        // 停机跨 3 个周期，只补最近那一次
        assert_eq!(
            missed(&spec, SH, last, sh(2026, 11, 2, 10, 0), 0),
            Some(sh(2026, 11, 2, 3, 0))
        );
        // 已触发过最近一次则不补
        assert_eq!(
            missed(&spec, SH, sh(2026, 11, 2, 3, 0), sh(2026, 11, 2, 10, 0), 0),
            None
        );
        // 从未触发不补
        assert_eq!(missed(&spec, SH, 0, sh(2026, 11, 2, 10, 0), 0), None);
        let every = parse("@every 2h").unwrap();
        let a = sh(2026, 11, 2, 0, 0);
        assert_eq!(
            missed(&every, SH, a, a + 7 * 60 * MIN_MS, a),
            Some(a + 6 * 60 * MIN_MS)
        );
    }

    #[test]
    fn invalid_expressions_rejected() {
        for bad in [
            "",
            "* * * *",
            "60 * * * *",
            "0 24 * * *",
            "0 0 0 * *",
            "0 0 * 13 *",
            "*/0 * * * *",
            "5-1 * * * *",
            "@sometimes",
            "@every",
            "@every 5x",
            "a * * * *",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn tz_fixed_offsets() {
        assert_eq!(tz_offset("Asia/Shanghai"), Ok(480));
        assert_eq!(tz_offset("UTC"), Ok(0));
        assert_eq!(tz_offset("+08:00"), Ok(480));
        assert_eq!(tz_offset("UTC-05:30"), Ok(-330));
        assert!(tz_offset("America/New_York").is_err());
        // 同一 UTC 时刻，不同偏移得到不同的本地 03:00
        let utc = parse("0 3 * * *").unwrap();
        let t = sh(2026, 11, 2, 12, 0);
        assert_eq!(
            next_after(&utc, 0, t, 0).unwrap() - next_after(&utc, SH, t, 0).unwrap(),
            8 * 60 * MIN_MS
        );
    }

    #[test]
    fn human_text() {
        assert_eq!(human("0 3 * * *"), "每天 03:00");
        assert_eq!(human("@daily"), "每天 00:00");
        assert_eq!(human("30 9 * * 1-5"), "工作日 09:30");
        assert_eq!(human("0 9 * * 1"), "每周一 09:00");
        assert_eq!(human("0 9 * * 1,3"), "每周一、三 09:00");
        assert_eq!(human("0 10 * * 0,6"), "周末 10:00");
        assert_eq!(human("0 8 1 * *"), "每月 1 日 08:00");
        assert_eq!(human("0 0 29 2 *"), "每年 2 月 29 日 00:00");
        assert_eq!(human("15 * * * *"), "每小时第 15 分");
        assert_eq!(human("@every 2h"), "每 2 小时");
        assert_eq!(human("@every 90m"), "每 90 分钟");
        assert_eq!(human("*/5 * * * *"), "按 cron：*/5 * * * *");
    }
}
