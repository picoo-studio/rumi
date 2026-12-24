//! Local worker, model and tool implementations; wiring only.

pub(crate) mod archive;
pub(crate) mod channels;
pub(crate) mod followup;
pub(crate) mod inbox;
pub(crate) mod llm;
pub(crate) mod model_gateway;
pub(crate) mod rig_hook;
mod rig_inbox;
pub(crate) mod rig_loop;
pub(crate) mod rig_memory;
pub(crate) mod repeat_guard;
pub(crate) mod rig_rmcp;
pub(crate) mod rule_notes;
pub(crate) mod shell_timeout;
pub(crate) mod skills;
pub(crate) mod task_thread;
pub(crate) mod tools;
pub(crate) mod unknown_tool;
