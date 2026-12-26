//! Shared reply presentation: output conventions and text semantics, without UI state.

pub(crate) mod glossary;
pub(crate) mod links;
pub(crate) mod markdown;
mod reply;
mod table;

pub(crate) use reply::{final_text, split_reasoning, warn_reply_style, REPLY_STYLE};
pub(crate) use table::TableIntent;
