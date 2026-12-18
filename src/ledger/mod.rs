//! 任务账本与执行批次记录。
//!
//! `hist.json` 只留最近一段房间和私信。终态 Prog 没有任务原文，还在排队的 Job 也不在里面。
//! hub 另追加 `log/jobs`，一行一条快照。不改 `log/chat`，不重写 `hist.json`。
//! `log/jobs` 的完整终态覆盖较早的会话镜像；缺失、不完整或更新的旧历史仍可参与恢复。
//! `log/task` 是任务快照，不是第三套执行历史；需要时只补 job 链的根。
//!
//! 边界：这里只负责任务状态和执行批次的落盘、恢复与查询；
//! hub 侧实时调度与执行在 `src/hub/jobs.rs`。

pub mod archive_clean;
mod cache;
pub mod context;
pub mod control;
pub mod filing;
mod plan;
mod run;
pub mod step_summary;
pub mod task;
pub mod task_fold;

#[cfg(test)]
pub(crate) use cache::enable as enable_cache;
pub(crate) use cache::{enable_with_history, HistoryReplay, TuiJobsCache};
pub(crate) use plan::{load_plan, save_plan};
pub(crate) use run::{
    find, format_ts, is_unfinished_task_phase, job_results, job_root_sender,
    pending_tasks, phase_name, root, task_list, Found,
};
pub use run::{persist_meta, persist_progress, query, JobQuery, JobRecord};
