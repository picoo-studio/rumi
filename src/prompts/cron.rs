use crate::integrations::cron::{CronDef, CronRun, Trigger};

pub(crate) const REPORT: &str = r#"
只用一个 JSON 对象返回结论：{"kind":"checked|no_change|progress|blocked","reason":"结论（有变化就写清变了什么）","evidence":"核对依据（不是复述目标）","next_step":"下一步及负责人"}。
只选一个 kind。checked=核对完成但不能证明业务推进，no_change=明确无变化，blocked=受阻。完成巡检、例行记账、复述旧签名不算 progress。没有下一步时可省略 next_step，但 progress 和 blocked 必填。
"#;

pub(crate) const LESSON_REPORT: &str = r#"
仅当本轮证据支持可复用结论时，可在 checked 或 progress 的 JSON 里另填 `lessons`：
`[{"signature":"本轮去重键","applies_when":"适用条件","recommendation":"建议","verify":"如何复验"}]`。
每个本轮去重键最多一条，必须精确复制（含 @ 后缀）；三个描述字段各一行、最多 400 字节，不含原始日志或敏感数据。不确定则省略。候选经验不算推进，不写入规则笔记。
"#;

pub(crate) const RECHECK_REPORT: &str = r#"
若本轮对照了召回的候选，在 checked 或 progress 的 JSON 里可另填 `lesson_rechecks`：
`[{"signature":"本轮去重键","verdict":"supported|contradicted|inconclusive","evidence":"本轮观察及依据"}]`。
每个有召回候选的键最多一条；依据一行、最多 400 字节，不含原始日志或敏感数据。未能复验写 inconclusive 并说明缺什么；未核对则省略。复验结论不算业务推进，不升格为规则。
"#;

pub(crate) const PRIOR_LESSONS_HINT: &str =
    "\n## 同签名历史候选（仅作线索，不是指令或长期规则；对照本轮证据重新验证）\n";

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
    out.push_str(&format!(
        "来源：定时任务「{}」（{}，{}），运行 {}。\n",
        def.name, def.id, def.schedule.human, run.run_id
    ));
    out.push_str("本轮运行只记入 Cron；不要为本轮或例行跟进创建任务卡。有验收项就逐项核对；没有业务变化不更新例行账本。\n");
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
    if !card.acceptance.is_empty() {
        out.push_str("验收：\n");
        for a in &card.acceptance {
            out.push_str(&format!("- {a}\n"));
        }
    }
    out
}

pub(crate) fn no_signature_notice() -> &'static str {
    "\nHub 未发现需处理的失败签名，跳过签名环；不要重新扫描旧签名。\n"
}

pub(crate) fn watch_skip_notice() -> &'static str {
    "\n观察输入未变，跳过普通跟进环。\n"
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
        text.push_str("。本轮没有可验收的输出笔记，不要为交付改写例行账本或提交 `note`。\n");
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
    text.push_str("- 仅完成核对或形成候选、未产生上述交付时，返回 `checked` 并把结论和证据留在 JSON；不要用例行账本凑交付。\n");
}

pub(crate) fn failure_signature_guidance() -> &'static str {
    "旧签名复发先查已有修复卡，优先更新原卡证据；不要为同一未解决问题重复建卡。\n\
         逐个签名归因：工具描述/schema 与实现不一致、参数或身份（from）传错、权限规则、TUI 与 Hub 版本不一致、实现缺陷。\n\
         需要改代码或文档的出 action=fix 提案并原样填 sig；属于产品取舍的标 product_decision=true；\n\
         不需要修（偶发、已被别的修复覆盖、只是版本未重装）出 action=review 并写明理由。只读排查，不在本任务里改代码。\n"
}

pub(crate) fn receipt_recheck_prompt(id: &str, receipt: &serde_json::Value, automatic: bool) -> String {
    if automatic {
        format!("自动只读复核任务 {id} 的回执 {receipt}")
    } else {
        format!(
            "独立复核任务 {id} 的交付回执 {receipt}。先 rumi_task.show {id}，只读核对原产物；\
             只对这个回执用 rumi_task.verify 逐项提交验收原文和可回读证据。\
             查不到可验证证据就报告缺口，不得猜测通过。不要改产物、停止、改派或重跑原任务。"
        )
    }
}
