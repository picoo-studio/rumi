//! 随代码发布的固定模型提示词（按用途分模块）。
//!
//! 业务模块负责触发条件和数据，只从这里引用固定的模型指令。
//! 用户文案和运行期自定义职责不在此处维护。
//!
//! 边界分类（详见 docs/MAINTENANCE.md）：
//! - 协议：决策 JSON 结构与机器标记（room mention 的 read/write/reply/task、
//!   验收 JSON 数组、not_executed、task_statuses、RUMI_COMMIT、cron REPORT、
//!   MULL_LINK），冻结；改动须跑全工作区测试并保持解析兼容。
//! - 内核策略与口径：路由判据、进程证据、会话追问、会话进展、工具反馈、
//!   修复指令等，由内核固定持有，不随执行器调优。
//! - 数据：执行器 duty/usage/actions、链接规则、session_options、模型钉死、
//!   联想模板与词条、规则笔记、cron 卡内容，运行期可调，不在此处。

pub(crate) mod cron;
pub(crate) mod duty;
pub(crate) mod review;
pub(crate) mod runtime;
pub(crate) mod system;
pub(crate) mod task;
pub(crate) mod task_history;
pub(crate) mod tools;
