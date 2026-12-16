pub(crate) const VERIFY_REPAIR_INSTRUCTION: &str =
    "修复指令：退回后先用工具补验，再按卡上 acceptance 提交 verify；未通过的验收项必须提供新证据，不能只重抄验收原文";

pub(crate) fn receipt_review_notice(task_id: &str) -> String {
    format!(
        "任务 {task_id} 已交付，原执行不重跑；在卡片发送 /verify 启动独立复核，或由独立验收方用 rumi_task.show 读取验收项与回执，再逐项提交 rumi_task.verify。提出人核对交付后可直接确认结案：在卡片发送 /close，或用 rumi_task.verify 提交空结论（acceptance_result=[]）。"
    )
}

pub(crate) fn verification_repair_instruction(has_dispatch: bool) -> &'static str {
    if has_dispatch {
        "修复指令：逐项回读补证据，提交本轮回执；由独立验收方引用当前回执提交 verify，不要只抄验收原文"
    } else {
        VERIFY_REPAIR_INSTRUCTION
    }
}

pub(crate) fn verification_repair_note(reason: &str, instruction: &str, payload: &str) -> String {
    format!("完成被退回暂停：{reason}\n{instruction}\n{payload}")
}

pub(crate) fn verification_escalation_note(reason: &str, payload: &str) -> String {
    format!(
        "验收修复仍缺失，已升级编排席：{reason}\n自动续跑已熔断（needs_orchestrator=true）；请编排席介入后再决定是否 start\n{payload}"
    )
}
