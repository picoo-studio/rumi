//! 任务记录模块的兼容入口。
//!
//! - `log/task/<id>.json`：一条任务的当前快照，原子写（tmp + rename）。
//! - `log/task/<id>.log`：过程记录，JSONL 追加，只放事件和引用，不复制正文（正文在 `log/t`）。
//! - `log/task/job/<job_id>`：job → task 归属索引，续派/交接/评审沿 parent 找回同一条任务。
//! - `log/plan/<job_id>.json` 兼容执行端计划上报；这里只单向映射成 `steps`/`cursor`，不回写。
//! - 没有记录的旧任务由 `jobs::task_list` 从 `log/jobs` 链现场推导。
//!
//! 损坏文件只记错误日志，当作没有，不崩。
//!
//! 依赖方向：`ledger::task`（模型/持久化） <- `task_ops`（读取投影/请求编码） <-

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

pub use rumi_core::protocol::{StepStatus, TaskStep};
use rumi_core::protocol::{NoChangeNote, Todo, TodoStatus};

mod dependency;
pub(crate) use dependency::*;
mod events;
pub use events::*;
mod deferred;
pub use deferred::*;
mod finalize;
pub use finalize::*;
mod lifecycle;
pub use lifecycle::*;
mod projection;
pub use projection::*;
mod record;
pub use record::*;
mod rules;
pub use rules::*;
mod spill;
pub(crate) use spill::*;
mod store;
pub use store::*;
mod verdict;
pub use verdict::*;

#[cfg(test)]
mod tests;
