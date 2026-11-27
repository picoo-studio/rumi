//! Local worker, model and tool implementations; wiring only.

pub(crate) mod aide_poll;
pub(crate) mod archive;
pub(crate) mod backends;
pub(crate) mod brakes;
pub(crate) mod compact;
pub(crate) mod cron_wizard;
pub(crate) mod intent;
pub(crate) mod job_loop;
pub(crate) mod ledger;
pub(crate) mod llm;
pub(crate) mod local_intent;
pub(crate) mod local_model;
pub(crate) mod perm;
pub(crate) mod prompt;
pub(crate) mod rig_hook;
pub(crate) mod rig_loop;
pub(crate) mod rig_memory;
pub(crate) mod rig_rmcp;
pub(crate) mod tool_auth;
pub(crate) mod tools;
