//! Domain model, commands and shared contracts for Konsol.
//!
//! This crate is deliberately free of I/O. Both the TUI application and the
//! MCP server depend on it, which keeps the boundary between "what konsol can
//! do" and "how it is driven" explicit.

pub mod command;
pub mod encode;
pub mod ids;
pub mod model;

pub use command::*;
pub use encode::*;
pub use ids::*;
pub use model::*;
