//! 派发留档。
//!
//! `hist.json` 只留最近一段房间和私信。终态 Prog 没有任务原文，还在排队的 Job 也不在里面。
//! hub 另追加 `log/jobs`，一行一条快照。不改 `log/chat`，不重写 `hist.json`。
//! 查询把两边合并：同一 id 按时间叠在一起，同一时间以 `log/jobs` 为准。
//! 没有索引的旧 hist 仍能列出。
//!
//! 边界：这里只负责「派发日志落盘/查询/任务记录模型」；
//! hub 侧实时调度与执行在 `src/hub/jobs.rs`。

pub mod archive_clean;
mod cache;
pub mod context;
pub mod control;
pub mod cron;
pub mod cron_expr;
pub mod filing;
pub mod health;
mod persist;
mod plan;
mod query;
pub mod step_summary;
pub mod task;
pub mod task_fold;

pub(crate) use cache::{enable as enable_cache, TuiJobsCache};
pub use persist::persist_meta;
pub(crate) use plan::{load_plan, save_plan};
pub(crate) use query::{
    find, format_ts, is_live_phase, local_day, pending_tasks, phase_name, root, task_list, Found,
};
pub use query::{query, JobQuery, JobRecord};
