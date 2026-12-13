pub(crate) const CREATED_STAGE: &str =
    "会话已由服务端创建，尚未发送任何提示、暂无 AI 回复；需调用 send 触发执行。";
pub(crate) const SENT_STAGE: &str =
    "服务端已受理该提示，AIDE 尚未产出最终回复；不要据此宣称已完成，需用 get 查询最新状态与正文。";
pub(crate) const ANSWERED_STAGE: &str =
    "回复已由服务端受理，AIDE 将继续执行，尚未产出最终结果，需用 get 查询。";
pub(crate) const STOPPED_STAGE: &str =
    "停止请求已发给服务端受理，尚未回读确认会话已完全停止，需用 get 确认状态。";

pub(crate) const GET_AWAITING_STAGE: &str =
    "会话正在等待人工输入或决策，请将待确认问题如实转达用户后用 answer 回复。";
pub(crate) const GET_RUNNING_STAGE: &str =
    "会话仍在运行或历史尚未同步完成，暂无最终正文，请勿编造结果。";
pub(crate) const GET_FINAL_WITH_MESSAGE_STAGE: &str =
    "会话已结束并附有最终回复正文，请仅以 last_ai_message 为准汇报。";
pub(crate) const GET_FINAL_WITHOUT_MESSAGE_STAGE: &str =
    "会话处于空闲但暂无 AI 回复正文，严禁推定或编造回复内容。";
