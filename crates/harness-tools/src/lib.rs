//! `harness-tools`: L3 built-in tools (`read_file`, `edit_file`, `run_command`, `code_search`, `code_outline`,
//! `code_map`), re-exporting [`Tool`], [`ToolPlan`], and [`ToolRegistry`] from `harness-core` (harness RFC M4b, M4c).
//!
//! `Execute` and `Network` tools return [`ToolPlan::Exec`] carrying an [`ExecPlan`]; the caller hands that plan to a
//! [`Sandbox`] rather than spawning a subprocess inside the tool itself (H-01).

mod beneath;
pub mod builtin;
mod outline;

use std::path::PathBuf;

pub use builtin::{
    CodeMapTool, CodeOutlineTool, CodeSearchTool, EditFileTool, ReadFileTool, RunCommandTool, builtin_tools,
    default_specs, kind_of, needs_approval, preview_edit,
};
pub use harness_context::{OffloadOutcome, OffloadStore};
pub use harness_core::{
    FileDiff, OFFLOAD_CHARS, OUTLINE_LINES, Tool, ToolCx, ToolOutput, ToolPlan, ToolRegistry, ToolSpec,
    format_sandbox_result, limit_output, run_tool,
};
pub use harness_protocol::ToolKind;
pub use harness_sandbox::{BoxFuture, Confinement, ExecPlan, Exit, Sandbox, SandboxError};

/// Returns a [`ToolRegistry`] pre-populated with the six built-in tools.
pub fn default_registry() -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    reg.extend_boxed(builtin_tools());
    reg
}

/// `$CORDATA_HOME/offloaded`, else `~/.cordata/offloaded` (B3: a relocated home keeps its offloaded outputs).
pub fn offload_dir() -> PathBuf {
    offload_dir_in(harness_security::env::var_cordata_home(), harness_security::env::var_home())
}

/// [`offload_dir`] from explicit `CORDATA_HOME` and `HOME` values (an empty one counts as unset).
pub fn offload_dir_in(cordata_home: Option<std::ffi::OsString>, home: Option<std::ffi::OsString>) -> PathBuf {
    harness_context::offload_dir_in(cordata_home, home, ".cordata")
}
