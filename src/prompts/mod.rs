//! 模型上下文注入文案集中处（按层分文件）。
//!
//! 业务模块负责触发条件和数据，只从这里引用固定的模型指令。
//! 仅面向用户的回执、工具描述和可配置的执行器职责不在此处维护。

pub(crate) mod cron;
pub(crate) mod duty;
pub(crate) mod review;
pub(crate) mod runtime;
pub(crate) mod system;
pub(crate) mod task;
