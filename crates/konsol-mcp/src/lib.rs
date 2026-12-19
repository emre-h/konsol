//! MCP server, protocol types and stdio bridge for Konsol.
//!
//! Transport: Streamable HTTP (JSON responses, stateless) on `/mcp`.

pub mod bridge;
pub mod dispatch;
pub mod help;
pub mod protocol;
pub mod server;
pub mod tools;

pub use protocol::ToolCallResult;
pub use server::{McpState, RunningServer, router, serve};
