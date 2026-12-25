use crate::integrations::cron::{CronDef, CronRun, Trigger};

pub(crate) const CONCLUSION_PROMPT: &str = r#"你是定时任务结果归档器。只根据给定终稿抽取本轮真实结论，不要执行、推断未发生的动作，也不要把建议写成已完成的事实。
kind 语义：checked=核对完但业务没推进；no_change=无变化；progress=产生了可验证的业务交付；blocked=受阻。例行核对不算 progress。
reason 必须是结论，evidence 必须是终稿中可核对的依据，next_step 只写下一步及负责人。progress 若终稿明确出现本轮创建的 task_id 或修改的已登记 note 才填写对应字段；二者不能同时出现。dry 运行绝不能提交 progress。
不要返回 JSON 字符串或 markdown；直接提交结构化对象。"#;

pub(crate) const REPORT: &str = r#"
本轮结束时请用自然语言把结论、证据和下一步写清楚；不要追加机器 JSON。Hub 会在收口时单独抽取结构化结论。
字段语义：checked 是核对完但业务没推进，no_change 是无变化，blocked 是受阻。例行核对不算 progress。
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
    if !card.decision_pins.is_empty() {
        out.push_str("已定口径（绑定版本，按此执行；版本变更先核对）：\n");
        for pin in &card.decision_pins {
            out.push_str(&format!(
                "- [{}@v{} · {} · {}] {}：{}\n",
                pin.id,
                pin.revision,
                pin.scope,
                pin.kind.as_str(),
                pin.title.trim(),
                pin.statement.trim()
            ));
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
    text.push_str("- progress 必须且只能对应一项已由工具回执验证的交付：task_id（本轮用 rumi_task.create 实际建立的后续业务卡）");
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
    text.push_str("建卡成功时，在自然话终稿里明确写出实际新卡号；不要只写‘已建卡’。\n");
    text.push_str("- 仅完成核对、未产生上述交付时，终稿写成 checked 语义；不要用例行账本凑交付。\n");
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
    fn render_run_carries_pinned_decisions_with_versions() {
        let mut def = def_with_text("");
        def.card.decision_scope = "餐饮自助餐".into();
        def.card.decision_pins = vec![crate::ledger::decision::DecisionPin {
            id: "dc-abc".into(),
            revision: 2,
            scope: "餐饮自助餐".into(),
            kind: crate::ledger::decision::DecisionKind::Metric,
            title: "用例分母".into(),
            statement: "分母按平台在册 197 条".into(),
        }];
        let out = render_run(&def, &CronRun::default(), false);
        assert!(out.contains("已定口径（绑定版本"), "{out}");
        assert!(out.contains("dc-abc@v2"), "{out}");
        assert!(out.contains("分母按平台在册 197 条"), "{out}");
    }

    #[test]
    fn render_run_without_text_unchanged() {
        let empty = render_run(&def_with_text(""), &CronRun::default(), false);
        let blank = render_run(&def_with_text("   "), &CronRun::default(), false);
        assert_eq!(empty, blank);
        assert!(empty.contains("目标：验证正文"));
    }
}
