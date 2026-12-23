use crate::integrations::cron::{CronDef, CronRun, Trigger};

pub(crate) const REPORT: &str = r#"
结论这样收口：可以先用自然话（或模板／口径要求的三段结构）把结论写清楚，最后另起一行给出唯一一个完整闭合的 JSON 对象：{"kind":"checked|no_change|progress|blocked","reason":"结论","evidence":"核对依据","next_step":"下一步及负责人"}。
结算只读取末尾这个 JSON 对象（不要代码围栏， JSON 后面不要再写任何内容）；前面的自然话保留给读者。progress 和 blocked 必须有 next_step。
字段保持精简：reason 不超过 80 字，evidence 不超过 120 字，next_step 不超过 100 字；不要粘贴大段工具输出或罗列原文。
checked 是核对完但业务没推进，no_change 是无变化，blocked 是受阻。例行核对不算 progress。
"#;

pub(crate) fn render_run(def: &CronDef, run: &CronRun, dry: bool) -> String {
    let card = &def.card;
    let title = if card.title.trim().is_empty() {
        def.name.as_str()
    } else {
        card.title.trim()
    };
    let mut out = format!("{title}\n");
    if !card.goal.is_empty() {
        out.push_str(&format!("目标：{}\n", card.goal));
    }
    if !card.text.trim().is_empty() {
        out.push_str(card.text.trim());
        out.push('\n');
    }
    out.push_str(&format!(
        "来源：定时任务「{}」（{}，{}），运行 {}。\n",
        def.name, def.id, def.schedule.human, run.run_id
    ));
    out.push_str("本轮只记入 Cron，不为本轮建任务卡。没有业务变化不更新例行账本。\n");
    let budget_ms = def.round_budget_ms(run.due_at);
    if budget_ms > 0 {
        out.push_str(&format!(
            "单轮时间预算：{}；超时会强制收尾并记下已到进度，不阻塞后续轮次。\n",
            crate::integrations::cron::human_duration(budget_ms)
        ));
    }
    if dry {
        out.push_str("本次是试跑（dry-run）：只做标了 dry 的步骤，只出清单和分析，不改数据、不建分支、不开 PR。\n");
    }
    if !card.kind.is_empty() {
        out.push_str(&format!("类型：{}\n", card.kind));
    }
    if !card.scope_note.is_empty() {
        out.push_str(&format!("范围：{}\n", card.scope_note));
    }
    if !card.no_go.is_empty() {
        out.push_str(&format!("禁区：{}\n", card.no_go.join("；")));
    }
    if !card.decisions.is_empty() {
        out.push_str("已拍板：\n");
        for d in &card.decisions {
            out.push_str(&format!("- {}：{}（{}）\n", d.q, d.choice, d.why));
        }
    }
    if !card.steps.is_empty() {
        out.push_str("步骤：\n");
        let only_dry = dry && card.steps.iter().any(|s| s.dry);
        for s in card.steps.iter().filter(|s| !only_dry || s.dry) {
            out.push_str(&format!(
                "{}. {} — {}；验收：{}",
                s.n, s.title, s.target, s.check
            ));
            if !s.deps.is_empty() {
                let deps: Vec<String> = s.deps.iter().map(u32::to_string).collect();
                out.push_str(&format!("；依赖 {}", deps.join(",")));
            }
            out.push('\n');
        }
    }
    out
}

pub(crate) fn watch_triggered_notice(task_ids: &str, notes: &str) -> String {
    format!("\n普通跟进环已触发。观察任务：{task_ids}；观察笔记：{notes}。\n")
}

pub(crate) fn append_report(text: &mut String, run: &CronRun) {
    text.push_str(REPORT);
    text.push_str("本轮交付约束（优先于模板中的交付或记账要求）：\n");
    if run.trigger == Trigger::Dry {
        text.push_str("- 试跑不允许 `progress`，不要提交 `task_id` 或 `note`。\n");
        return;
    }
    text.push_str("- `progress` 必须且只能提交一项交付：`task_id`（本轮用 rumi_task.create 实际建立的后续业务卡）");
    if run.output_versions.is_empty() {
        text.push_str("。本轮没有可交付的输出笔记，不要为交付改写例行账本或提交 `note`。\n");
    } else {
        let names = run
            .output_versions
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>();
        text.push_str(&format!(
            "，或 `note`（本轮用 rumi_note 确实修改的已登记输出，只限：{}）。\n",
            names.join("、")
        ));
    }
    text.push_str("建卡成功时，在 JSON 顶层填写 `\"kind\":\"progress\",\"task_id\":\"实际新卡号\"`，不要只在 reason 或 evidence 中写卡号。\n");
    text.push_str("- 仅完成核对、未产生上述交付时，返回 `checked` 并把结论和证据留在 JSON；不要用例行账本凑交付。\n");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::integrations::cron::{CardTemplate, CronDef};

    fn def_with_text(text: &str) -> CronDef {
        let mut def = CronDef {
            id: "c-text".into(),
            name: "正文".into(),
            ..Default::default()
        };
        def.card = CardTemplate {
            title: "探针".into(),
            goal: "验证正文".into(),
            text: text.into(),
            ..Default::default()
        };
        def
    }

    #[test]
    fn render_run_includes_card_text() {
        let body = "执行说明：先核对盘上基线，再动手改。";
        let out = render_run(&def_with_text(body), &CronRun::default(), false);
        assert!(out.contains(body), "{out}");
    }

    #[test]
    fn render_run_without_text_unchanged() {
        let empty = render_run(&def_with_text(""), &CronRun::default(), false);
        let blank = render_run(&def_with_text("   "), &CronRun::default(), false);
        assert_eq!(empty, blank);
        assert!(empty.contains("目标：验证正文"));
    }
}
