//! Shared reply presentation: output conventions and text semantics, without UI state.

pub(crate) mod glossary;
pub(crate) mod links;
pub(crate) mod markdown;
mod reply;
mod table;

pub(crate) use reply::{dws_preview, final_text, split_reasoning, REPLY_STYLE};
pub(crate) use table::TableIntent;
