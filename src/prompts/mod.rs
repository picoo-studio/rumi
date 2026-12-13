//! 随代码发布的固定模型提示词（按用途分模块）。
//!
//! 业务模块负责触发条件和数据，只从这里引用固定的模型指令。
//! 用户文案和运行期自定义职责不在此处维护。

pub(crate) mod aide;
pub(crate) mod cron;
pub(crate) mod duty;
pub(crate) mod memory;
pub(crate) mod review;
pub(crate) mod runtime;
pub(crate) mod system;
pub(crate) mod task;
pub(crate) mod task_history;
pub(crate) mod tools;
