//! Model Context Protocol (MCP) stdio client: moved into `harness-mcp` (harness RFC M4b, H-15, B5).
//! Re-exported here so `acp-core` and `cordata-app` keep compiling unchanged until M4c.

pub use harness_mcp::{Held, McpManager, McpServerConfig, Startup, approval, approved, configured};
