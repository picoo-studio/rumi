//! 对话创建定时任务的槽位机（docs/plan/cron.md D 节）。
//!
//! 规则优先：计划、机器、首次确认、试跑全靠规则抽取；本地模型（可缺省）只在规则
//! 抽不出时填 goal/kind/计划，不决定是否落库。每轮只问一个缺失的必问槽位，
//! 全部齐了出确认卡片，用户说「确认」才产出 `CronDef`。

use crate::jobs::cron::{CardStep, CardTemplate, CreatedBy, CronDef, Schedule};
use crate::jobs::cron_expr;

/// 本地模型的填槽结果；任何字段可空。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelFill {
    pub goal: String,
    pub kind: String,
    pub expr: String,
}

/// 可选的本地模型钩子：输入用户原话，返回填槽结果。
pub type Model<'a> = Option<&'a dyn Fn(&str) -> Option<ModelFill>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    Goal,
    Schedule,
    Acceptance,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// 追问一个槽位。
    Ask(Slot, String),
    /// 出确认卡片，等「确认 / 改一下 / 取消」。
    Card(String),
    /// 用户确认：可以落库。
    Save(Box<CronDef>),
    Cancelled,
}

#[derive(Debug, Clone, Default)]
pub struct Wizard {
    pub goal: String,
    pub kind: String,
    pub expr: String,
    pub machine: String,
    pub acceptance: Vec<String>,
    pub confirm_first: Option<bool>,
    pub dry_run: bool,
    asking: Option<Slot>,
    carded: bool,
}

pub const DEFAULT_MACHINE: &str = "Studio";

impl Wizard {
    pub fn new() -> Self {
        Self::default()
    }

    /// 喂一轮用户输入，返回下一步。
    pub fn feed(&mut self, text: &str, model: Model) -> Step {
        let text = text.trim();
        if self.carded {
            match text {
                "确认" | "确认创建" | "是" | "好" | "ok" | "OK" | "y" | "yes" => {
                    return match self.build() {
                        Ok(def) => Step::Save(Box::new(def)),
                        Err(e) => {
                            self.carded = false;
                            self.expr.clear();
                            Step::Ask(Slot::Schedule, format!("{e}；什么时候跑？"))
                        }
                    };
                }
                "取消" | "算了" | "不要了" | "n" | "no" => return Step::Cancelled,
                _ => {}
            }
            let rest = text
                .trim_start_matches("改一下")
                .trim_start_matches(['：', ':', ' ']);
            self.carded = false;
            if rest.is_empty() {
                self.asking = None;
                return Step::Ask(
                    Slot::Goal,
                    "改哪里？直接说新的计划、要做的事或机器。".into(),
                );
            }
            self.absorb(rest, None, model, true);
            return self.next();
        }
        if matches!(text, "取消" | "算了") {
            return Step::Cancelled;
        }
        let asking = self.asking.take();
        self.absorb(text, asking, model, false);
        self.next()
    }

    fn absorb(&mut self, text: &str, asking: Option<Slot>, model: Model, edit: bool) {
        let expr = schedule(text);
        if let Some(expr) = &expr {
            self.expr = expr.clone();
        }
        if let Some(m) = machine(text) {
            self.machine = m;
        }
        if text.contains("不用确认") || text.contains("直接跑") || text.contains("直接开始")
        {
            self.confirm_first = Some(false);
        } else if text.contains("先确认") || text.contains("首次确认") {
            self.confirm_first = Some(true);
        }
        if text.contains("试跑") || text.contains("dry-run") || text.contains("dry run") {
            self.dry_run = true;
        }
        match asking {
            Some(Slot::Acceptance) => {
                if !matches!(text, "默认" | "可以" | "好" | "行") {
                    self.acceptance = split_items(text);
                } else {
                    self.acceptance = default_acceptance(&self.kind);
                }
                return;
            }
            Some(Slot::Schedule) if expr.is_some() => return,
            _ => {}
        }
        let goal = strip_schedule(text);
        if !goal.is_empty()
            && (self.goal.is_empty() || asking == Some(Slot::Goal) || (edit && expr.is_none()))
        {
            self.goal = goal;
            self.kind = kind(&self.goal).to_string();
        }
        let need_model = self.expr.is_empty() || self.goal.is_empty();
        if need_model {
            if let Some(fill) = model.and_then(|m| m(text)) {
                if self.expr.is_empty() && cron_expr::parse(&fill.expr).is_ok() {
                    self.expr = fill.expr;
                }
                if self.goal.is_empty() && !fill.goal.trim().is_empty() {
                    self.goal = fill.goal.trim().to_string();
                }
                if !fill.kind.is_empty() && self.kind.is_empty() {
                    self.kind = fill.kind;
                }
            }
        }
    }

    fn next(&mut self) -> Step {
        if self.goal.is_empty() {
            self.asking = Some(Slot::Goal);
            return Step::Ask(Slot::Goal, "要定时做什么？".into());
        }
        if self.expr.is_empty() {
            self.asking = Some(Slot::Schedule);
            return Step::Ask(
                Slot::Schedule,
                "什么时候跑？例如「每天 3 点」「每周一 9:00」「工作日 18:30」「每小时」。".into(),
            );
        }
        if self.acceptance.is_empty() {
            self.asking = Some(Slot::Acceptance);
            let draft = default_acceptance(&self.kind);
            return Step::Ask(
                Slot::Acceptance,
                format!(
                    "怎样算完成？回「默认」用：{}；或直接写，用；分隔。",
                    draft.join("；")
                ),
            );
        }
        self.asking = None;
        self.carded = true;
        Step::Card(self.card())
    }

    fn name(&self) -> String {
        crate::agent::prompt::clip_head(&self.goal, 20)
    }

    pub fn card(&self) -> String {
        let machine = if self.machine.is_empty() {
            DEFAULT_MACHINE
        } else {
            &self.machine
        };
        format!(
            "新建定时任务：{}\n计划：{}（Asia/Shanghai）  机器：{}\n做什么：{}\n失败：通知并标红，连续 3 次自动暂停    首次：{}{}\n验收：{}\n回「确认」创建 · 「改一下 …」修改 · 「取消」",
            self.name(),
            cron_expr::human(&self.expr),
            machine,
            self.goal,
            if self.confirm_first.unwrap_or(true) { "先停待确认" } else { "直接运行" },
            if self.dry_run { "  模式：试跑" } else { "" },
            self.acceptance.join("；"),
        )
    }

    /// 生成待保存的定义（id/创建人/下次运行由 hub 填）。
    pub fn build(&self) -> Result<CronDef, String> {
        cron_expr::parse(&self.expr)?;
        let human = cron_expr::human(&self.expr);
        Ok(CronDef {
            name: self.name(),
            schedule: Schedule {
                expr: self.expr.clone(),
                human,
            },
            machine: if self.machine.is_empty() {
                DEFAULT_MACHINE.into()
            } else {
                self.machine.clone()
            },
            confirm_first: self.confirm_first.unwrap_or(true),
            dry_run: self.dry_run,
            created_by: CreatedBy {
                kind: "chat".into(),
                ..Default::default()
            },
            card: CardTemplate {
                title: self.name(),
                goal: self.goal.clone(),
                kind: if self.kind.is_empty() {
                    "general".into()
                } else {
                    self.kind.clone()
                },
                acceptance: self.acceptance.clone(),
                steps: vec![CardStep {
                    n: 1,
                    title: self.goal.clone(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            ..Default::default()
        })
    }
}

fn split_items(text: &str) -> Vec<String> {
    text.split(['；', ';', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

pub fn kind(goal: &str) -> &'static str {
    let has = |ws: &[&str]| ws.iter().any(|w| goal.contains(w));
    if has(&["归档", "清理", "备份", "同步", "部署"]) {
        "ops"
    } else if has(&["修", "bug", "报错", "失败"]) {
        "fix"
    } else if has(&["分析", "报告", "日报", "周报", "总结", "检查"]) {
        "research"
    } else {
        "general"
    }
}

pub fn default_acceptance(kind: &str) -> Vec<String> {
    match kind {
        "ops" => vec![
            "操作结果有记录且可核对".into(),
            "进行中的任务不受影响".into(),
        ],
        "fix" => vec![
            "问题可复现后已修复".into(),
            "cargo check/test/build 通过".into(),
        ],
        "research" => vec![
            "结论引用具体证据（任务 id+时间）".into(),
            "输出不含密钥".into(),
        ],
        _ => vec!["产出可见且与目标一致".into()],
    }
}

fn machine(text: &str) -> Option<String> {
    let lower = text.to_lowercase();
    if lower.contains("studio") {
        Some("Studio".into())
    } else if lower.contains("smc") || lower.contains("macbook air") {
        Some("SMC".into())
    } else {
        None
    }
}

fn cn_digit(c: char) -> Option<u32> {
    "零一二三四五六七八九"
        .chars()
        .position(|d| d == c)
        .map(|i| i as u32)
        .or(if c == '两' { Some(2) } else { None })
}

/// 读开头的数字（阿拉伯或中文，≤99），返回 (值, 消耗的字符数)。
fn number(s: &str) -> Option<(u32, usize)> {
    let chars: Vec<char> = s.chars().collect();
    let digits: String = chars.iter().take_while(|c| c.is_ascii_digit()).collect();
    if !digits.is_empty() {
        return digits.parse().ok().map(|v| (v, digits.chars().count()));
    }
    let mut i = 0;
    let mut tens = None;
    let mut val = None;
    if let Some(d) = chars.first().and_then(|c| cn_digit(*c)) {
        val = Some(d);
        i = 1;
    }
    if chars.get(i) == Some(&'十') {
        tens = Some(val.unwrap_or(1) * 10);
        val = None;
        i += 1;
        if let Some(d) = chars.get(i).and_then(|c| cn_digit(*c)) {
            val = Some(d);
            i += 1;
        }
    }
    match (tens, val) {
        (None, None) => None,
        (t, v) => Some((t.unwrap_or(0) + v.unwrap_or(0), i)),
    }
}

/// 找「H点[M分|半]」或「H:MM」，按上午/下午/晚上修正。
fn clock(text: &str) -> Option<(u32, u32)> {
    let chars: Vec<char> = text.chars().collect();
    for start in 0..chars.len() {
        let rest: String = chars[start..].iter().collect();
        let Some((h, n)) = number(&rest) else {
            continue;
        };
        let cn = |c: char| cn_digit(c).is_some() || c == '十';
        if start > 0
            && (chars[start].is_ascii_digit() && chars[start - 1].is_ascii_digit()
                || cn(chars[start]) && cn(chars[start - 1]))
        {
            continue;
        }
        let after: String = chars[start + n..].iter().collect();
        let (mut hour, minute) = if let Some(m) =
            after.strip_prefix(':').or_else(|| after.strip_prefix('：'))
        {
            let (mi, _) = number(m)?;
            (h, mi)
        } else if let Some(m) = after
            .strip_prefix('点')
            .or_else(|| after.strip_prefix("时"))
        {
            if m.starts_with('半') {
                (h, 30)
            } else if let Some((mi, k)) = number(m) {
                let tail: String = m.chars().skip(k).collect();
                if tail.starts_with('分') || tail.is_empty() || !tail.starts_with(['号', '日']) {
                    (h, mi)
                } else {
                    (h, 0)
                }
            } else {
                (h, 0)
            }
        } else {
            continue;
        };
        let before: String = chars[..start].iter().collect();
        if (before.ends_with("下午") || before.ends_with("晚上") || before.ends_with("傍晚"))
            && hour < 12
        {
            hour += 12;
        }
        if hour < 24 && minute < 60 {
            return Some((hour, minute));
        }
    }
    None
}

/// 规则：中文计划 → cron 表达式。抽不出返回 None。
pub fn schedule(text: &str) -> Option<String> {
    let t = text.trim();
    if let Some(expr) = t.strip_prefix("cron:").or_else(|| t.strip_prefix("cron ")) {
        return cron_expr::parse(expr.trim())
            .ok()
            .map(|_| expr.trim().to_string());
    }
    let squeezed: String = t.chars().filter(|c| !c.is_whitespace()).collect();
    let t = squeezed.as_str();
    if let Some(pos) = t.find("每隔").or_else(|| t.find("每")) {
        let after = &t[pos..];
        let after = after.trim_start_matches("每隔").trim_start_matches('每');
        if let Some((n, k)) = number(after) {
            let unit: String = after.chars().skip(k).collect();
            let unit = unit.trim_start_matches('个');
            if unit.starts_with("小时") && n > 0 {
                return Some(format!("@every {n}h"));
            }
            if unit.starts_with("分钟") && n > 0 {
                return Some(format!("@every {n}m"));
            }
        }
    }
    if t.contains("每小时") || t.contains("每个小时") {
        return Some("0 * * * *".into());
    }
    let (h, m) = clock(t)?;
    if t.contains("工作日") {
        return Some(format!("{m} {h} * * 1-5"));
    }
    if t.contains("周末") {
        return Some(format!("{m} {h} * * 0,6"));
    }
    for key in ["每周", "每星期", "每礼拜", "周", "星期", "礼拜"] {
        if let Some(i) = t.find(key) {
            let c = t[i + key.len()..].chars().next();
            let dow = match c {
                Some('一') => Some(1),
                Some('二') => Some(2),
                Some('三') => Some(3),
                Some('四') => Some(4),
                Some('五') => Some(5),
                Some('六') => Some(6),
                Some('日' | '天') => Some(0),
                _ => None,
            };
            if let Some(d) = dow {
                return Some(format!("{m} {h} * * {d}"));
            }
        }
    }
    if let Some(i) = t.find("每月") {
        if let Some((d, k)) = number(&t[i + "每月".len()..]) {
            let tail: String = t[i + "每月".len()..].chars().skip(k).collect();
            if (1..=31).contains(&d) && tail.starts_with(['号', '日']) {
                return Some(format!("{m} {h} {d} * *"));
            }
        }
    }
    if t.contains("每天")
        || t.contains("每日")
        || t.contains("天天")
        || t.contains("每晚")
        || t.contains("每早")
    {
        return Some(format!("{m} {h} * * *"));
    }
    None
}

/// 去掉计划/机器/控制词，剩下当「做什么」。
fn strip_schedule(text: &str) -> String {
    let mut s = text.to_string();
    for w in [
        "帮我",
        "请",
        "定时",
        "不用确认",
        "先确认",
        "直接跑",
        "试跑",
        "在 Studio",
        "在Studio",
        "Studio 上",
        "Studio上",
    ] {
        s = s.replace(w, " ");
    }
    // 计划短语以「，」「,」「 」分隔时整段丢掉。
    let parts: Vec<&str> = s
        .split(['，', ',', '。', ' '])
        .filter(|p| !p.trim().is_empty())
        .collect();
    let kept: Vec<&str> = parts
        .into_iter()
        .filter(|p| schedule(p).is_none() && clock(p).is_none())
        .collect();
    let mut out = kept.join("，");
    // 「每天3点归档」这类没分隔的：去掉开头的计划部分。
    if out.is_empty() || schedule(&out).is_some() {
        if let Some(i) = ["点半", "点", ":"]
            .iter()
            .filter_map(|k| s.find(k).map(|i| i + k.len()))
            .min()
        {
            let rest = s[i..].trim_start_matches(|c: char| {
                c.is_ascii_digit() || "分零一二三四五六七八九十".contains(c)
            });
            out = rest.trim_matches(['，', ',', ' ', '。']).to_string();
        }
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wizard_rule_fills_schedule() {
        assert_eq!(schedule("每天 3 点").as_deref(), Some("0 3 * * *"));
        assert_eq!(schedule("每天凌晨三点半").as_deref(), Some("30 3 * * *"));
        assert_eq!(schedule("每周一 9:00").as_deref(), Some("0 9 * * 1"));
        assert_eq!(
            schedule("工作日下午6点15分").as_deref(),
            Some("15 18 * * 1-5")
        );
        assert_eq!(schedule("每小时").as_deref(), Some("0 * * * *"));
        assert_eq!(schedule("每隔2小时").as_deref(), Some("@every 2h"));
        assert_eq!(schedule("每月1号 10点").as_deref(), Some("0 10 1 * *"));
        assert_eq!(schedule("晚上十点").as_deref(), None);
        assert_eq!(schedule("帮我整理日志"), None);
    }

    #[test]
    fn wizard_asks_one_missing_slot_per_turn_and_model_is_optional() {
        let mut w = Wizard::new();
        assert!(matches!(
            w.feed("帮我整理日志", None),
            Step::Ask(Slot::Schedule, _)
        ));
        assert!(matches!(w.feed("晚上", None), Step::Ask(Slot::Schedule, _)));
        let model = |_: &str| {
            Some(ModelFill {
                expr: "0 22 * * *".into(),
                ..Default::default()
            })
        };
        assert!(matches!(
            w.feed("晚上", Some(&model)),
            Step::Ask(Slot::Acceptance, _)
        ));
        assert_eq!(w.expr, "0 22 * * *");
        assert_eq!(w.goal, "整理日志");
        let Step::Card(card) = w.feed("默认", None) else {
            panic!()
        };
        assert!(card.contains("每天 22:00") && card.contains("Studio"));
    }

    #[test]
    fn wizard_confirms_before_persist() {
        let mut w = Wizard::new();
        let Step::Ask(Slot::Acceptance, _) = w.feed("每天3点归档旧任务，不用确认", None)
        else {
            panic!()
        };
        assert_eq!(w.goal, "归档旧任务");
        assert_eq!(w.kind, "ops");
        let Step::Card(_) = w.feed("日志可核对；进行中的不动", None) else {
            panic!()
        };
        // 改一下只改计划，不落库。
        let Step::Card(card) = w.feed("改一下 每周一 9:00", None) else {
            panic!()
        };
        assert!(card.contains("每周一 09:00"));
        assert_eq!(w.goal, "归档旧任务");
        let Step::Save(def) = w.feed("确认", None) else {
            panic!()
        };
        assert_eq!(def.schedule.expr, "0 9 * * 1");
        assert!(!def.confirm_first);
        assert_eq!(def.card.acceptance.len(), 2);
        assert_eq!(def.machine, "Studio");
        let mut w = Wizard::new();
        w.feed("每天3点归档", None);
        w.feed("默认", None);
        assert_eq!(w.feed("取消", None), Step::Cancelled);
    }
}
