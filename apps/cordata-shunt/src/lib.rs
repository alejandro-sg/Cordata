//! `cordata-shunt` (shunt plan S6, S8): one binary with three faces, each stdio for one session, no daemon.
//!
//! * `hook --host claude|agy|grok`: a PreToolUse hook. Reads the host's event on stdin, measures the files the call
//!   would read, and prints that host's allow or deny document ([`shunt_core::hook`]). It calls no model, so it stays
//!   inside the host's timeout.
//! * `mcp`: a short JSON-RPC loop serving `outline` and one tool per mode (`bulk_read`, `summarize_log`, …). A mode's
//!   answer comes from Ollama: Ollama Cloud (`ollama_cloud::`) or the local daemon, nothing else (decision 7). The
//!   command execs `cordata-shunt-mcp` from beside this binary, which links the model client the hook does without.
//! * `install`: writes the hook into a host's settings, and the MCP server into the project's `.mcp.json`, after the
//!   person approves the exact paths.
//!
//! Measured tokens go to the binary's own ledger (`<cordata home>/shunt/ledger.jsonl`), separate from the estimate of
//! subscription tokens a deny or an answer kept out of a subscription context.

pub mod config;
pub mod files;
pub mod hook;
pub mod install;
pub mod ledger;
pub mod mcp;
pub mod state;
