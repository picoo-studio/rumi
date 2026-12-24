//! Rumi's Rig-native execution runtime.
//!
//! Rumi keeps its product control plane (Hub, ledger, scheduler, TUI, permissions,
//! receipts). This crate owns the model/agent execution layer underneath it and is
//! deliberately the only place that talks to Rig. The first seam is one-shot
//! completion: every non-agent model call (structured routing, compact summaries,
//! short hand-off replies, one-shot mention replies) goes through here instead of a
//! hand-written HTTP client.

pub mod model;
