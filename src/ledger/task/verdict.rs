//! 交付结果判定：独立于账本三态（todo/doing/done）的一层事实判定。
//!
//! 三态只回答「这张卡现在处在哪一步」；这里回答「这一轮交付到底办成没有」。
//! 不新增状态机、不新增结案点：判定结果落在 `TaskRecord::delivery_verdict`，
//! 结案仍只走 [`super::settle_done`] 一处。
//!
//! 证据门禁：判「办成了」必须带结构化证据（提交、交付物、可复跑命令、实测通过数、
//! 写文件事件或提交文件清单）。没有证据的交付只能是「没办成待决定」，
//! 由 Hub 走已有的 owner_decision 交回路径，写明卡在谁那里。

use serde::{Deserialize, Serialize};

use super::record::{TaskRecord, TaskStatus};
use rumi_core::protocol::StepStatus;

/// 交付结果取值（不是第四个账本状态）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryVerdict {
    /// 还没有可判定的交付。
    #[default]
    Unknown,
    /// 办成了：有证据支撑的交付。
    Succeeded,
    /// 确认无需改动：带理由和依据的无改动声明。
    NoChange,
    /// 没办成待决定：受阻、失败/跳过、缺证据或没有结论。
    Unfinished,
    /// 已停止：人停的，不是执行结果。
    Stopped,
}

impl DeliveryVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Succeeded => "succeeded",
            Self::NoChange => "no_change",
            Self::Unfinished => "unfinished",
            Self::Stopped => "stopped",
        }
    }

    /// 能否按「办成了」口吻结案。
    pub fn is_closable(self) -> bool {
        matches!(self, Self::Succeeded | Self::NoChange)
    }

    pub fn is_unknown(self) -> bool {
        self == Self::Unknown
    }

    /// 给人看的一句话（不含内部术语）。
    pub fn label(self) -> &'static str {
        match self {
            Self::Unknown => "还没有交付结果",
            Self::Succeeded => "办成了",
            Self::NoChange => "确认无需改动",
            Self::Unfinished => "目前还没有可核的结论",
            Self::Stopped => "已停止",
        }
    }
}

/// 这一轮交付有没有可核的证据。结构化字段优先，不靠措辞猜。
pub fn delivery_has_evidence(rec: &TaskRecord) -> bool {
    if !rec.commit_sha.trim().is_empty() || !rec.commit_files.is_empty() {
        return true;
    }
    if rec.artifact_write.is_some() {
        return true;
    }
    rec.self_check.as_ref().is_some_and(|check| {
        !check.commit.trim().is_empty()
            || !check.artifacts.is_empty()
            || !check.command.trim().is_empty()
            || check.tests_passed > 0
    })
}

/// 缺证据时具体缺什么，写进交回提出人的说明里。
pub fn missing_evidence_gaps(rec: &TaskRecord) -> Vec<String> {
    let mut gaps = Vec::new();
    if rec.delivery_result.trim().is_empty() && rec.result.trim().is_empty() {
        gaps.push("没有交付回执，没有结论".to_string());
        return gaps;
    }
    if !delivery_has_evidence(rec) {
        gaps.push(
            "交付没有可核的证据：缺提交、交付物、可复跑命令或实测通过数（self_check）".to_string(),
        );
    }
    gaps
}

/// 按记录内容判定交付结果（不含人停的「已停止」，那由控制动作直接写）。
pub fn judge_delivery(rec: &TaskRecord) -> DeliveryVerdict {
    if rec.delivery_result.trim().is_empty() && rec.result.trim().is_empty() {
        return DeliveryVerdict::Unknown;
    }
    if super::delivery_declares_blocked(rec) {
        return DeliveryVerdict::Unfinished;
    }
    if rec
        .steps
        .iter()
        .any(|step| matches!(step.status, StepStatus::Failed | StepStatus::Skipped))
    {
        return DeliveryVerdict::Unfinished;
    }
    if super::delivery_declares_no_change(rec) {
        return DeliveryVerdict::NoChange;
    }
    if delivery_has_evidence(rec) {
        return DeliveryVerdict::Succeeded;
    }
    DeliveryVerdict::Unfinished
}

/// 当前记录上已落盘的判定；没有落过就按内容现算。
pub fn delivery_verdict(rec: &TaskRecord) -> DeliveryVerdict {
    if rec.delivery_verdict != DeliveryVerdict::Unknown {
        return rec.delivery_verdict;
    }
    judge_delivery(rec)
}

/// 把判定写回记录：人停的「已停止」不被内容判定覆盖。
pub fn refresh_delivery_verdict(rec: &mut TaskRecord) -> DeliveryVerdict {
    let verdict = if rec.delivery_verdict == DeliveryVerdict::Stopped {
        DeliveryVerdict::Stopped
    } else if rec.status == TaskStatus::Done && rec.delivery_verdict.is_closable() {
        rec.delivery_verdict
    } else {
        judge_delivery(rec)
    };
    rec.delivery_verdict = verdict;
    verdict
}
