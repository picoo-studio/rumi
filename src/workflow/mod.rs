//! Local workflow entry: shared contracts and responsibility-owned modules.
#![allow(dead_code)] // Boundary implementations are not product-wired yet.

pub(crate) mod engine;
pub(crate) mod executor;
pub(crate) mod model;
pub(crate) mod ports;
pub(crate) mod store;
#[cfg(test)]
pub(crate) mod testing;
pub(crate) mod types;

pub(crate) use ports::*;
pub(crate) use types::*;
