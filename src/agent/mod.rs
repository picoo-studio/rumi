//! Local worker, model and tool implementations; wiring only.

pub(crate) mod archive;
pub(crate) mod backends;
pub(crate) mod cron_wizard;
pub(crate) mod followup;
mod gateway_prompt;
mod inbox;
pub(crate) mod job_loop;
pub(crate) mod llm;
pub(crate) mod local_model;
pub(crate) mod mid_compact;
pub(crate) mod plan_notice;
pub(crate) mod rig_hook;
pub(crate) mod rig_loop;
pub(crate) mod rig_memory;
pub(crate) mod rig_rmcp;
pub(crate) mod rule_notes;
pub(crate) mod shell_timeout;
pub(crate) mod task_thread;
pub(crate) mod tools;
