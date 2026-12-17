pub(crate) fn receipt_review_notice(task_id: &str) -> String {
    format!(
        "任务 {task_id} 已交付，原执行不重跑；只读复核结论仅供参考，不拦截结案。在卡片发送 /verify 可启动独立复核，或由独立验收方用 rumi_task.show 读取验收项与回执后逐项提交 rumi_task.verify。提出人核对交付后直接拍板：回答卡上的结案确认，或在卡片发送 /close，或用 rumi_task.verify 提交空结论（acceptance_result=[]）。"
    )
}
